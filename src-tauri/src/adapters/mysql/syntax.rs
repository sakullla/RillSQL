//! MySQL 家族（MySQL 与 MariaDB 共用）的 SQL 语法：标识符引号、保留字、网格投影、
//! 词法、库切换、语句超时与执行计划。两者只在超时变量与计划格式上不同。

use crate::adapters::query::skip_words;
use crate::adapters::{Lexis, SqlSyntax};
use crate::query::exec::DatabaseGate;
use crate::query::functions::FunctionSig;
use crate::query::plan::PlanNode;

pub(in crate::adapters) struct MysqlSyntax {
    mariadb: bool,
}

pub(in crate::adapters) const MYSQL_SYNTAX: MysqlSyntax = MysqlSyntax { mariadb: false };
pub(in crate::adapters) const MARIADB_SYNTAX: MysqlSyntax = MysqlSyntax { mariadb: true };

/// SELECT 与列项之间允许出现的修饰词。`SQL_CACHE` 只有 MariaDB 还认得，MySQL 8 里它是普通标识符，
/// `SELECT SQL_CACHE id` 是把 `SQL_CACHE` 列命名为 id：放在最后，MySQL 取用时去掉。
const SELECT_MODIFIERS: &[&str] = &[
    "ALL", "DISTINCT", "DISTINCTROW", "HIGH_PRIORITY", "STRAIGHT_JOIN", "SQL_SMALL_RESULT", "SQL_BIG_RESULT", "SQL_BUFFER_RESULT",
    "SQL_NO_CACHE", "SQL_CALC_FOUND_ROWS", "SQL_CACHE",
];

impl SqlSyntax for MysqlSyntax {
    /// MySQL/MariaDB 用反引号，内部反引号加倍。
    fn quote_always(&self, name: &str) -> String {
        format!("`{}`", name.replace('`', "``"))
    }

    fn reserved_words(&self) -> &'static [&'static str] {
        RESERVED
    }

    fn allows_dollar(&self) -> bool {
        true
    }

    /// 除 DISTINCT 外还有一组可任意组合的优化与缓存修饰词。
    fn skip_select_modifiers<'a>(&self, list: &'a str) -> &'a str {
        skip_words(list, if self.mariadb { SELECT_MODIFIERS } else { &SELECT_MODIFIERS[..SELECT_MODIFIERS.len() - 1] })
    }

    /// MySQL 词法把 `_binary`、`_utf8mb4` 等读作字符集引导符；下划线开头一律加引号。
    fn bare_leading_underscore(&self) -> bool {
        false
    }

    fn insert_defaults(&self, table: &str) -> String {
        format!("INSERT INTO {table} () VALUES ()")
    }

    fn text_cast(&self, ident: &str) -> String {
        format!("CAST({ident} AS CHAR)")
    }

    fn text_preview(&self, plain: &str, cap: usize) -> String {
        format!("CASE WHEN LENGTH({plain}) > {cap} THEN CONCAT(CHAR(1), 't:', LENGTH({plain}), ':', LEFT({plain}, {cap})) ELSE {plain} END")
    }

    fn binary_length(&self, ident: &str) -> String {
        format!("CASE WHEN {ident} IS NULL THEN NULL ELSE CONCAT(CHAR(1), 'b:', LENGTH({ident})) END")
    }

    fn binary_hex(&self, ident: &str) -> String {
        format!("LOWER(HEX({ident}))")
    }

    fn lexis(&self) -> Lexis {
        Lexis { hash_comments: true, transact: false, delimiter_command: true, executable_comments: true, backslash_escapes: true, backslash_ambiguous: true }
    }

    /// 同一条连接上用 USE 切到目标库。
    fn database_gate(&self, _requested: &str) -> DatabaseGate {
        DatabaseGate::Switch
    }

    /// MySQL 的 MAX_EXECUTION_TIME 只对 SELECT 生效；MariaDB 的单位是秒。
    fn timeout_statements(&self, ms: u64) -> Vec<String> {
        if self.mariadb {
            vec![format!("SET SESSION max_statement_time = {}", ms as f64 / 1000.0)]
        } else {
            vec![format!("SET SESSION MAX_EXECUTION_TIME = {ms}")]
        }
    }

    fn timeout_reset_statements(&self) -> Vec<String> {
        if self.mariadb {
            vec!["SET SESSION max_statement_time = 0".to_owned()]
        } else {
            vec!["SET SESSION MAX_EXECUTION_TIME = 0".to_owned()]
        }
    }

    fn dialect_words(&self) -> &'static [&'static str] {
        &["REGEXP", "STRAIGHT_JOIN", "IFNULL", "GROUP_CONCAT", "UNSIGNED"]
    }

    /// `DESC SELECT …`、`DESCRIBE UPDATE …` 等同于 EXPLAIN；`DESC 表名` 是查看表结构。
    fn explain_synonyms(&self) -> &'static [&'static str] {
        &["DESC", "DESCRIBE"]
    }

    /// MySQL 8 用 TREE 格式；MariaDB 没有 TREE，用 JSON。
    fn explain(&self, body: &str) -> String {
        let upper = body.trim_start().to_ascii_uppercase();
        if upper.starts_with("EXPLAIN") || (self.mariadb && upper.starts_with("ANALYZE")) {
            body.to_owned()
        } else if self.mariadb {
            format!("EXPLAIN FORMAT=JSON {body}")
        } else {
            format!("EXPLAIN FORMAT=TREE {body}")
        }
    }

    /// MySQL 8.0.16 起才有 `FORMAT=TREE`；更低版本或版本未知时用传统表格格式。MariaDB 始终用 JSON。
    fn explain_for(&self, body: &str, server_version: Option<&str>) -> String {
        let upper = body.trim_start().to_ascii_uppercase();
        if self.mariadb || upper.starts_with("EXPLAIN") {
            return self.explain(body);
        }
        match server_version.and_then(version_triple) {
            Some(version) if version >= (8, 0, 16) => self.explain(body),
            _ => format!("EXPLAIN {body}"),
        }
    }

    fn allows_explain_analyze(&self, first: Option<&str>, second: Option<&str>, server_version: Option<&str>) -> bool {
        if self.serves_mariadb(server_version) {
            first == Some("ANALYZE") && second.is_some_and(|next| next != "TABLE")
        } else {
            first == Some("EXPLAIN")
                && second == Some("ANALYZE")
                && server_version.and_then(version_triple).is_some_and(|version| version >= (8, 0, 18))
        }
    }

    /// MySQL 8.0.18 起才有 `EXPLAIN ANALYZE`（TREE 格式带实际指标）；MariaDB 用 `ANALYZE FORMAT=JSON`。
    /// 版本未知时按不支持处理，不发送会真实执行却拿不到指标的语句。
    fn supports_explain_analyze(&self, server_version: Option<&str>) -> bool {
        if self.serves_mariadb(server_version) {
            true
        } else {
            server_version.and_then(version_triple).is_some_and(|version| version >= (8, 0, 18))
        }
    }

    fn explain_analyze_for(&self, body: &str, server_version: Option<&str>) -> Option<String> {
        if !self.supports_explain_analyze(server_version) {
            return None;
        }
        Some(if self.serves_mariadb(server_version) { format!("ANALYZE FORMAT=JSON {body}") } else { format!("EXPLAIN ANALYZE {body}") })
    }

    fn explain_analyze_unsupported_key(&self, _server_version: Option<&str>) -> &'static str {
        "query.plan.analyzeVersion"
    }

    fn parse_plan(&self, _sql: &str, explained: bool, columns: &[String], rows: &[Vec<Option<String>>]) -> Option<Vec<PlanNode>> {
        if !explained {
            return None;
        }
        super::plan::parse_mysql_family(columns, rows)
    }

    fn functions(&self) -> &'static [FunctionSig] {
        super::functions::MYSQL
    }
}

impl MysqlSyntax {
    /// 这条连接实际连的是不是 MariaDB：引擎登记为 MySQL、但服务器横幅带 MariaDB 标识时也按 MariaDB 处理，
    /// 不生成 MariaDB 不支持的 `EXPLAIN ANALYZE`（它的实际分析写法是 `ANALYZE FORMAT=JSON …`）。
    fn serves_mariadb(&self, server_version: Option<&str>) -> bool {
        self.mariadb || server_version.is_some_and(|version| version.to_ascii_lowercase().contains("mariadb"))
    }
}

/// 从版本说明（如 `8.0.36`、`5.7.44-log`、`8.0.36 · 说明`）读出主、次、修订号；读不出返回 None。
pub(in crate::adapters) fn version_triple(text: &str) -> Option<(u32, u32, u32)> {
    let start = text.find(|ch: char| ch.is_ascii_digit())?;
    let head: String = text[start..].chars().take_while(|ch| ch.is_ascii_digit() || *ch == '.').collect();
    let mut parts = head.split('.').filter(|part| !part.is_empty()).map(|part| part.parse::<u32>().ok());
    let major = parts.next()??;
    let minor = parts.next().flatten().unwrap_or(0);
    let patch = parts.next().flatten().unwrap_or(0);
    Some((major, minor, patch))
}

/// MySQL 8.x 保留字并入 MariaDB 保留字；另含 USER（保守起见）。按字母序。
const RESERVED: &[&str] = &[
    "ACCESSIBLE", "ADD", "ALL", "ALTER", "ANALYZE", "AND", "AS", "ASC", "ASENSITIVE", "BEFORE", "BETWEEN", "BIGINT", "BINARY",
    "BLOB", "BOTH", "BY", "CALL", "CASCADE", "CASE", "CHANGE", "CHAR", "CHARACTER", "CHECK", "COLLATE", "COLUMN", "CONDITION",
    "CONSTRAINT", "CONTINUE", "CONVERT", "CREATE", "CROSS", "CUBE", "CUME_DIST", "CURRENT_DATE", "CURRENT_ROLE", "CURRENT_TIME",
    "CURRENT_TIMESTAMP", "CURRENT_USER", "CURSOR", "DATABASE", "DATABASES", "DAY_HOUR", "DAY_MICROSECOND", "DAY_MINUTE",
    "DAY_SECOND", "DEC", "DECIMAL", "DECLARE", "DEFAULT", "DELAYED", "DELETE", "DELETE_DOMAIN_ID", "DENSE_RANK", "DESC",
    "DESCRIBE", "DETERMINISTIC", "DISTINCT", "DISTINCTROW", "DIV", "DOUBLE", "DO_DOMAIN_IDS", "DROP", "DUAL", "EACH", "ELSE",
    "ELSEIF", "EMPTY", "ENCLOSED", "ESCAPED", "EXCEPT", "EXISTS", "EXIT", "EXPLAIN", "FALSE", "FETCH", "FIRST_VALUE", "FLOAT",
    "FLOAT4", "FLOAT8", "FOR", "FORCE", "FOREIGN", "FROM", "FULLTEXT", "FUNCTION", "GENERAL", "GENERATED", "GET", "GRANT",
    "GROUP", "GROUPING", "GROUPS", "HAVING", "HIGH_PRIORITY", "HOUR_MICROSECOND", "HOUR_MINUTE", "HOUR_SECOND", "IF", "IGNORE",
    "IGNORE_DOMAIN_IDS", "IGNORE_SERVER_IDS", "IN", "INDEX", "INFILE", "INNER", "INOUT", "INSENSITIVE", "INSERT", "INT", "INT1",
    "INT2", "INT3", "INT4", "INT8", "INTEGER", "INTERSECT", "INTERVAL", "INTO", "IO_AFTER_GTIDS", "IO_BEFORE_GTIDS", "IS",
    "ITERATE", "JOIN", "JSON_TABLE", "KEY", "KEYS", "KILL", "LAG", "LAST_VALUE", "LATERAL", "LEAD", "LEADING", "LEAVE", "LEFT",
    "LIKE", "LIMIT", "LINEAR", "LINES", "LOAD", "LOCALTIME", "LOCALTIMESTAMP", "LOCK", "LONG", "LONGBLOB", "LONGTEXT", "LOOP",
    "LOW_PRIORITY", "MANUAL", "MASTER_BIND", "MASTER_HEARTBEAT_PERIOD", "MASTER_SSL_VERIFY_SERVER_CERT", "MATCH", "MAXVALUE",
    "MEDIUMBLOB", "MEDIUMINT", "MEDIUMTEXT", "MIDDLEINT", "MINUTE_MICROSECOND", "MINUTE_SECOND", "MOD", "MODIFIES", "NATURAL",
    "NOT", "NO_WRITE_TO_BINLOG", "NTH_VALUE", "NTILE", "NULL", "NUMERIC", "OF", "OFFSET", "ON", "OPTIMIZE", "OPTIMIZER_COSTS",
    "OPTION", "OPTIONALLY", "OR", "ORDER", "OUT", "OUTER", "OUTFILE", "OVER", "PAGE_CHECKSUM", "PARALLEL", "PARSE_VCOL_EXPR",
    "PARTITION", "PERCENT_RANK", "POSITION", "PRECISION", "PRIMARY", "PROCEDURE", "PURGE", "QUALIFY", "RANGE", "RANK", "READ",
    "READS", "READ_WRITE", "REAL", "RECURSIVE", "REFERENCES", "REF_SYSTEM_ID", "REGEXP", "RELEASE", "RENAME", "REPEAT",
    "REPLACE", "REQUIRE", "RESIGNAL", "RESTRICT", "RETURN", "RETURNING", "REVOKE", "RIGHT", "RLIKE", "ROW", "ROWS",
    "ROW_NUMBER", "SCHEMA", "SCHEMAS", "SECOND_MICROSECOND", "SELECT", "SENSITIVE", "SEPARATOR", "SET", "SHOW", "SIGNAL",
    "SLOW", "SMALLINT", "SPATIAL", "SPECIFIC", "SQL", "SQLEXCEPTION", "SQLSTATE", "SQLWARNING", "SQL_BIG_RESULT",
    "SQL_CALC_FOUND_ROWS", "SQL_SMALL_RESULT", "SSL", "STARTING", "STATS_AUTO_RECALC", "STATS_PERSISTENT", "STATS_SAMPLE_PAGES",
    "STORED", "STRAIGHT_JOIN", "SYSTEM", "TABLE", "TABLESAMPLE", "TERMINATED", "THEN", "TINYBLOB", "TINYINT", "TINYTEXT", "TO",
    "TRAILING", "TRIGGER", "TRUE", "UNDO", "UNION", "UNIQUE", "UNLOCK", "UNSIGNED", "UPDATE", "USAGE", "USE", "USER", "USING",
    "UTC_DATE", "UTC_TIME", "UTC_TIMESTAMP", "VALUES", "VARBINARY", "VARCHAR", "VARCHARACTER", "VARYING", "VIRTUAL", "WHEN",
    "WHERE", "WHILE", "WINDOW", "WITH", "WRITE", "XOR", "YEAR_MONTH", "ZEROFILL",
];
