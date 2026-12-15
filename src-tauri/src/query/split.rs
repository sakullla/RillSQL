//! 按引擎切分用户 SQL。只用于决定发送范围，不判断语句是否安全。
//! 行注释切换也放在这里：同样是按行切文本的纯变换，不依赖编辑器状态。

use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitReport {
    pub pieces: Vec<Piece>,
    pub notices: Vec<String>,
    pub refusal: Option<String>,
    /// 拒绝片段的起点。光标落在这里或之后时，不能退回前面已经闭合的语句。
    pub refusal_from: Option<usize>,
}

/// 中文输入法的全角分号。
const FULLWIDTH_SEMICOLON: &str = "\u{ff1b}";

pub fn split_sql(engine: &str, sql: &str) -> SplitReport {
    let lexis = crate::adapters::query::lexis_named(engine);
    let hash = lexis.hash_comments;
    let mut notices = Vec::new();
    let mut pieces = Vec::new();
    let mut delimiter = ";".to_owned();
    let mut noticed = false;
    let mut i = 0usize;
    while i < sql.len() {
        let begin = skip_noise(sql, i, hash);
        if begin >= sql.len() {
            break;
        }
        // T-SQL 的 GO 是客户端批次分隔，不是发往服务器的语句，整行跳过。
        if lexis.transact && is_go_line(sql, begin) {
            let line_end = eol_at(sql, begin);
            i = skip_break(sql, line_end);
            continue;
        }
        if is_delimiter_command(sql, begin) {
            let line_end = eol_at(sql, begin);
            let arg = delimiter_argument(&sql[begin..line_end]);
            if !lexis.delimiter_command {
                if !noticed {
                    notices.push(format!(
                        "{} 不使用 DELIMITER 这条客户端指令，已跳过。其余语句仍按该引擎执行。",
                        crate::adapters::query::label_named(engine)
                    ));
                    noticed = true;
                }
                i = skip_break(sql, line_end);
                continue;
            }
            let Some(arg) = arg else {
                return SplitReport {
                    pieces,
                    notices,
                    refusal: Some("自定义结束符没有写明，没有发送。".to_owned()),
                    refusal_from: Some(begin),
                };
            };
            delimiter = arg;
            i = skip_break(sql, line_end);
            continue;
        }
        let scanned = scan_statement(sql, begin, &delimiter, hash, lexis);
        if let Some(piece) = scanned.piece {
            pieces.push(piece);
        }
        if let Some(refusal) = scanned.refusal {
            return SplitReport {
                pieces,
                notices,
                refusal: Some(refusal),
                refusal_from: Some(begin),
            };
        }
        if scanned.next <= begin {
            break;
        }
        i = scanned.next;
    }
    SplitReport {
        pieces,
        notices,
        refusal: None,
        refusal_from: None,
    }
}

pub fn first_keyword(sql: &str) -> String {
    let stripped = strip_comments(sql, false);
    let mut word = String::new();
    for ch in stripped.chars() {
        if ch.is_ascii_alphabetic() || ch == '_' {
            word.push(ch.to_ascii_uppercase());
        } else if word.is_empty() {
            continue;
        } else {
            break;
        }
    }
    word
}

/// 只按首个关键字判断的旧辅助函数（启动页/日志等展示用，不参与写入未知或只读守卫判定）。
/// 写入未知判定统一使用 [`statement_effect`]：同一条语句不会因为两套规则不一致而一边按只读、一边按写入。
#[cfg_attr(not(test), allow(dead_code))] // 只给展示与 live 测试日志用
pub fn is_write(sql: &str) -> bool {
    matches!(
        first_keyword(sql).as_str(),
        "INSERT"
            | "UPDATE"
            | "DELETE"
            | "CREATE"
            | "ALTER"
            | "DROP"
            | "TRUNCATE"
            | "REPLACE"
            | "MERGE"
            | "GRANT"
            | "REVOKE"
            | "CALL"
            | "DO"
            | "LOAD"
            | "COPY"
            | "VACUUM"
            | "REINDEX"
            | "ATTACH"
            | "DETACH"
    )
}

/// 事务控制语句的开头关键字。`SAVE` 是 T-SQL 的 `SAVE TRANSACTION` 保存点：
/// 它与 `SAVEPOINT` 同为保存点，归入事务控制（断连同样无法确认结局），不按只读会话语句放行。
const TRANSACTION_CONTROL_LEADS: &[&str] =
    &["BEGIN", "START", "COMMIT", "END", "ROLLBACK", "ABORT", "SAVEPOINT", "RELEASE", "SAVE"];

/// 事务控制语句。断连时这些语句的最终结果同样无法确认，不能因为它们不是数据写入
/// 就当成普通失败；`END` 是 SQLite/PostgreSQL 的提交别名，T-SQL 的 `BEGIN` 也按控制语句保守处理。
pub fn is_transaction_control(sql: &str) -> bool {
    TRANSACTION_CONTROL_LEADS.contains(&first_keyword(sql).as_str())
}

/// 只读语句允许的开头关键字。其余开头（SET、PRAGMA、EXEC、RENAME、COMMENT 等）一律按可能写入处理。
const READ_ONLY_LEADS: &[&str] = &["SELECT", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "WITH"];

/// 出现在语句任意位置（含括号内的 CTE 体）即视为可能写入的代码词。
/// INTO 覆盖 SELECT ... INTO 新表/文件；UPDATE 同时让 FOR UPDATE 锁行查询走确认。
/// 其他写入语句的开头（COMMENT/VACUUM/COPY 等）不在 READ_ONLY_LEADS 里，已经按写入处理。
pub(crate) const WRITE_WORDS: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "UPSERT", "INTO", "CREATE", "ALTER", "DROP", "TRUNCATE", "RENAME",
    "GRANT", "REVOKE", "EXEC", "EXECUTE", "CALL",
];

/// 保守的只读判定：整段 SQL 能切分且每一条语句都明显只读时才为 true。
/// 只读 = 以 SELECT/SHOW/EXPLAIN/DESCRIBE/DESC/WITH 开头，且字符串与注释以外的任何层级
/// 都没有写入类关键字（覆盖 WITH d AS (DELETE ...) SELECT、EXPLAIN ANALYZE DELETE、SELECT ... INTO）。
/// 切分被拒绝、没有语句或任何一条不确定时都返回 false：调用方应当把它当作写入。
/// 方言专有的副作用词（T-SQL 无分号相接的 KILL/DBCC/RESTORE 等）由适配器提供；
/// MySQL 家族的 `/*! ... */` 可执行注释按代码检查。
pub fn is_clearly_read_only(engine: &str, sql: &str) -> bool {
    let report = split_sql(engine, sql);
    if report.refusal.is_some() || report.pieces.is_empty() {
        return false;
    }
    let dialect = crate::adapters::query::side_effect_words_named(engine);
    let executable = crate::adapters::query::lexis_named(engine).executable_comments;
    report.pieces.iter().all(|piece| {
        let scan = scan_code_words(engine, &piece.text, false, executable);
        // 字符串里的反斜杠在其他设置或前缀下读法不同（MySQL NO_BACKSLASH_ESCAPES、PG E'…'），边界可能移位：按写入处理。
        if scan.mode_dependent {
            return false;
        }
        let words = scan.words;
        let Some((lead, _, _)) = words.first() else { return false };
        READ_ONLY_LEADS.contains(&lead.as_str())
            && !words.iter().any(|(word, _, _)| WRITE_WORDS.contains(&word.as_str()) || dialect.contains(&word.as_str()))
    })
}

/// 守卫判定里的只读查询开头：在 [`READ_ONLY_LEADS`] 之外补上 VALUES / TABLE 这两种不跟写入动作的查询写法。
const GUARDED_QUERY_LEADS: &[&str] =
    &["SELECT", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "WITH", "VALUES", "TABLE"];

/// `ANALYZE` / `ANALYSE` 之后允许的只读查询开头。故意不含 TABLE：`ANALYZE TABLE t` 是统计信息维护，不是查询。
const ANALYZE_QUERY_LEADS: &[&str] = &["SELECT", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "WITH", "VALUES"];

/// `ANALYZE` 与内层查询之间允许出现的选项词（MariaDB 的 `ANALYZE FORMAT=JSON SELECT …`）。
const ANALYZE_OPTION_WORDS: &[&str] = &["FORMAT", "JSON"];

/// 守卫判定里的控制/会话语句开头：在事务控制之外补上 T-SQL 的 `SAVE TRANSACTION`（保存点）。
const GUARDED_CONTROL_LEADS: &[&str] = &[
    "BEGIN", "START", "COMMIT", "END", "ROLLBACK", "ABORT", "SAVEPOINT", "RELEASE", "SAVE", "USE", "SET",
];

/// 控制/会话语句自身语法里的词。它们在方言副作用词表里也常见（BEGIN、COMMIT、SET、USE、
/// TRANSACTION、OFF…），不算「后面还接着别的语句」；这些词也都不能单独开始一条有后果的语句。
const CONTROL_OWN_WORDS: &[&str] = &[
    "BEGIN", "START", "COMMIT", "END", "ROLLBACK", "ABORT", "SAVEPOINT", "RELEASE", "SAVE", "USE", "SET",
    "TRANSACTION", "TRAN", "WORK", "DISTRIBUTED", "TO", "AND", "CHAIN", "NO", "NOT", "WITH", "CONSISTENT",
    "SESSION", "LOCAL", "ON", "OFF", "AS", "DEFAULT",
    "ISOLATION", "LEVEL", "READ", "WRITE", "ONLY", "COMMITTED", "UNCOMMITTED", "REPEATABLE", "SERIALIZABLE",
    "SNAPSHOT", "DEFERRABLE", "DEFERRED", "IMMEDIATE", "EXCLUSIVE", "NAMES", "CHARACTER", "CHARACTERISTICS", "AUTOCOMMIT",
];

/// 控制/会话语句里名字可以出现的位置：这些词后面允许跟一个标识符（库名、保存点名、事务名）。
const CONTROL_NAME_POSITIONS: &[&str] = &["USE", "SAVEPOINT", "RELEASE", "TO", "TRANSACTION", "TRAN"];

/// 控制/会话语句里即使不在写入词与方言词表里也按写入处理的词：
/// 服务端级设置、复制启停与账号口令都会改动服务器状态。
/// `PERSIST_ONLY` 是 `PERSIST` 的同族写法（只写配置、不改运行时值），同样改服务器配置，按一个词拦截。
const CONTROL_DENY_WORDS: &[&str] = &["GLOBAL", "PERSIST", "PERSIST_ONLY", "SLAVE", "REPLICA", "GROUP_REPLICATION", "PASSWORD"];

/// 这个开头是守卫判定里的控制/会话语句（事务控制、USE、SET）。
pub(crate) fn is_guarded_control_lead(lead: &str) -> bool {
    GUARDED_CONTROL_LEADS.contains(&lead)
}

/// 控制/会话语句里第一个不该出现的词（大写）及其字节起点；整条语句都是它自己的合法词时为 None。
/// 风险分类据此按后面那条语句的后果确认（`BEGIN … DBCC … END`、`SET NOCOUNT ON` 后面直接接 DBCC）。
pub(crate) fn control_statement_offender(engine: &str, text: &str) -> Option<(String, usize)> {
    let dialect = crate::adapters::query::side_effect_words_named(engine);
    let executable = crate::adapters::query::lexis_named(engine).executable_comments;
    control_offender(&scan_code_words(engine, text, false, executable).words, &dialect)
}

/// 控制/会话语句自身语法之外的词：写入词、服务端级设置词、复制与账号词，以及不属于控制语句语法的方言副作用词。
fn control_blocker(word: &str, dialect: &[&str]) -> bool {
    WRITE_WORDS.contains(&word)
        || CONTROL_DENY_WORDS.contains(&word)
        || (dialect.contains(&word) && !CONTROL_OWN_WORDS.contains(&word))
}

/// 控制/会话语句里第一个不该出现的词。事务控制与 USE 按语句形态判断（只有自身语法的词，
/// 标识符只允许出现在名字位置上）；SET 的选项名与取值是任意词，只能按词表拦截。
fn control_offender(words: &[(String, usize, usize)], dialect: &[&str]) -> Option<(String, usize)> {
    let lead = words.first()?.0.as_str();
    if lead == "SET" {
        return words
            .iter()
            .find(|(word, _, _)| control_blocker(word, dialect))
            .map(|(word, at, _)| (word.clone(), *at));
    }
    let mut name_position = false;
    for (word, at, _) in words {
        if CONTROL_OWN_WORDS.contains(&word.as_str()) {
            name_position = CONTROL_NAME_POSITIONS.contains(&word.as_str());
            continue;
        }
        if name_position && !control_blocker(word, dialect) {
            name_position = false;
            continue;
        }
        return Some((word.clone(), *at));
    }
    None
}

/// 共享的保守语句效果分类：只读守卫、风险判定与写入未知判定都从这里取结论（R5、R6）。
///
/// 单条/整段 SQL 逐条分类：任意一条无法证明就按 [`StatementEffect::MayWrite`]（保守）；
/// 整段里出现明确的事务控制语句且没有写入时归为 [`StatementEffect::TransactionControl`]；
/// 全部都能证明只读时才是 [`StatementEffect::ProvenReadOnly`]。
/// 切分被拒绝、没有语句、含歧义反斜杠转义同样按可能写入处理。
pub fn statement_effect(engine: &str, sql: &str) -> crate::error_info::StatementEffect {
    use crate::error_info::StatementEffect;
    // 没有 SQL 方言的工作台（键值/文档引擎）的命令不走 SQL 语句词法：
    // 由适配器按各自的命令白名单给出效果，认不出的命令一律按可能写入（R6、R8）。
    if let Some(effect) = crate::adapters::query::command_engine_effect(engine, sql) {
        return effect;
    }
    let report = split_sql(engine, sql);
    if report.refusal.is_some() || report.pieces.is_empty() {
        return StatementEffect::MayWrite;
    }
    let dialect = crate::adapters::query::side_effect_words_named(engine);
    let executable = crate::adapters::query::lexis_named(engine).executable_comments;
    let mut effect = StatementEffect::ProvenReadOnly;
    for piece in &report.pieces {
        let scan = scan_code_words(engine, &piece.text, false, executable);
        // 字符串里的反斜杠读法取决于设置或前缀时，引号边界可能移位：按写入处理。
        if scan.mode_dependent {
            return StatementEffect::MayWrite;
        }
        match piece_effect(&piece.text, &scan.words, &dialect) {
            StatementEffect::MayWrite => return StatementEffect::MayWrite,
            StatementEffect::TransactionControl => effect = StatementEffect::TransactionControl,
            StatementEffect::ProvenReadOnly => {}
        }
    }
    effect
}

/// 一条语句（全层级代码词）的保守效果。明确的事务控制语句单独归类，其余可放行的只读语句为 ProvenReadOnly。
fn piece_effect(
    text: &str,
    words: &[(String, usize, usize)],
    dialect: &[&str],
) -> crate::error_info::StatementEffect {
    use crate::error_info::StatementEffect;
    let Some((lead, _, _)) = words.first() else { return StatementEffect::MayWrite };
    let lead = lead.as_str();
    if TRANSACTION_CONTROL_LEADS.contains(&lead) && control_offender(words, dialect).is_none() {
        return StatementEffect::TransactionControl;
    }
    // 不执行内层写语句的只读入口：不带 ANALYZE 的 EXPLAIN 只取执行计划、HELP 只读帮助、
    // 已列出的只读元数据过程（`EXEC sp_help` 等）只读元数据。它们与风险判定同一结论：
    // 证明只读，写入未知判定不误报，只读守卫也按已证明只读放行。
    if plain_read_only_entry(text, lead, words, dialect) {
        return StatementEffect::ProvenReadOnly;
    }
    if guarded_piece_is_read_only(words, dialect) {
        StatementEffect::ProvenReadOnly
    } else {
        StatementEffect::MayWrite
    }
}

/// 只读入口（R5、R6）：这些语句按其形态已证明不修改数据，不套用「含写入词即可能写入」的通用规则。
fn plain_read_only_entry(text: &str, lead: &str, words: &[(String, usize, usize)], dialect: &[&str]) -> bool {
    match lead {
        // 不带 ANALYZE/ANALYSE 的 EXPLAIN 只取执行计划，不执行内层语句（`EXPLAIN ANALYZE …` 会真的执行，不在此列）。
        "EXPLAIN" => !words
            .iter()
            .any(|(word, _, _)| matches!(word.as_str(), "ANALYZE" | "ANALYSE")),
        // HELP 只返回帮助文本。
        "HELP" => true,
        // 只读元数据过程：过程名必须在只读名单里，且整条语句没有写入词或方言副作用词
        // （`EXEC sp_help; DROP …` 已按语句切分；这里防 T-SQL 批次里无分号相接的另一条语句）。
        "EXEC" | "EXECUTE" => {
            let Some((_, _, lead_end)) = words.first() else { return false };
            if words
                .iter()
                .skip(1)
                .any(|(word, _, _)| WRITE_WORDS.contains(&word.as_str()) || dialect.contains(&word.as_str()))
            {
                return false;
            }
            read_call_name(text, *lead_end).is_some_and(|(name, _)| read_only_procedure(&name))
        }
        _ => false,
    }
}

/// `EXEC`/`EXECUTE` 后的过程名（可带模式前缀；裸词、引号标识符与方括号标识符都认）。返回最后一段名字与结束位置。
fn read_call_name(text: &str, from: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let mut at = skip_noise(text, from, false);
    let mut name = read_name_segment(text, &mut at)?;
    loop {
        let after = skip_noise(text, at, false);
        if bytes.get(after) != Some(&b'.') {
            break;
        }
        at = after + 1;
        name = read_name_segment(text, &mut at)?;
    }
    Some((name, at))
}

/// 过程名的一段：裸词、引号标识符或方括号标识符；前进到这一段之后。
fn read_name_segment(text: &str, at: &mut usize) -> Option<String> {
    let bytes = text.as_bytes();
    *at = skip_noise(text, *at, false);
    let token = *bytes.get(*at)?;
    if token == b'[' || token == b'"' || token == 0x60 {
        let close = if token == b'[' { b']' } else { token };
        let start = *at + 1;
        let end = start + text[start..].find(close as char)?;
        *at = end + 1;
        return Some(text[start..end].to_owned());
    }
    if token.is_ascii_alphabetic() || token == b'_' {
        let (word, end) = read_word(text, *at);
        *at = end;
        return Some(word);
    }
    None
}

/// 只读的元数据存储过程：这些名字只读元数据，不修改数据（名字可带模式前缀或引号）。
/// 其余 EXEC 无法在客户端判断过程体后果，按可能写入处理。
pub(crate) fn read_only_procedure(name: &str) -> bool {
    let bare = name
        .rsplit('.')
        .next()
        .unwrap_or(name)
        .trim_matches(|ch| ch == '"' || ch == '\u{60}' || ch == '[' || ch == ']')
        .to_ascii_lowercase();
    matches!(
        bare.as_str(),
        "sp_help"
            | "sp_helptext"
            | "sp_helpdb"
            | "sp_helpindex"
            | "sp_helpconstraint"
            | "sp_columns"
            | "sp_tables"
            | "sp_who"
            | "sp_who2"
            | "sp_lock"
            | "sp_spaceused"
            | "sp_databases"
            | "sp_server_info"
            | "xp_msver"
            | "sp_helpfile"
            | "sp_helpuser"
            | "sp_statistics"
    )
}

/// 只读连接守卫用的只读判定（R1）。
///
/// 使用与风险判定、写入未知判定相同的保守效果分类 [`statement_effect`]：只放行已证明只读的语句
/// 与明确的事务控制语句（`BEGIN`/`COMMIT`、`USE`、不含 `GLOBAL`/`PERSIST` 的会话 `SET`、
/// `VALUES` / `TABLE` 查询、`ANALYZE` 后接只读查询），以及不执行内层写语句的只读入口
/// （不带 ANALYZE 的 EXPLAIN、`HELP`、只读元数据过程）。其余一律按「会写入或无法判定」处理：
/// `PRAGMA`、未列入只读名单的 `EXEC`、`CALL`、切分被拒、含歧义反斜杠转义、任意层级出现写入词。
/// 判定不出时调用方按拦截处理。
pub fn is_guarded_read_only(engine: &str, sql: &str) -> bool {
    !matches!(statement_effect(engine, sql), crate::error_info::StatementEffect::MayWrite)
}

/// 一条语句（全层级代码词）是否可放行。只读查询额外要求没有方言副作用词。
fn guarded_piece_is_read_only(words: &[(String, usize, usize)], dialect: &[&str]) -> bool {
    let Some((lead, _, _)) = words.first() else { return false };
    // 任意层级（含括号里的 CTE 体与可执行注释）出现写入词即按写入处理。
    if words.iter().any(|(word, _, _)| WRITE_WORDS.contains(&word.as_str())) {
        return false;
    }
    let has_dialect_word = || words.iter().any(|(word, _, _)| dialect.contains(&word.as_str()));
    let lead = lead.as_str();
    if is_guarded_control_lead(lead) {
        // 事务控制、USE、SET：整条语句只能是它自己的合法词，后面接着别的语句就不放行。
        return control_offender(words, dialect).is_none();
    }
    if lead == "ANALYZE" || lead == "ANALYSE" {
        // 跳过选项词后的第一个词就是内层语句的开头；认不出内层只读查询就不放行。
        let Some(inner) = words
            .iter()
            .skip(1)
            .map(|(word, _, _)| word.as_str())
            .find(|word| !ANALYZE_OPTION_WORDS.contains(word))
        else {
            return false;
        };
        return ANALYZE_QUERY_LEADS.contains(&inner) && !has_dialect_word();
    }
    GUARDED_QUERY_LEADS.contains(&lead) && !has_dialect_word()
}

/// 所有层级的代码词及其字节区间（含括号内与可执行注释里的内容）。
/// 判断语句里是否潜藏写入动作时用它：`WITH x AS (DELETE ...)` 的写操作在括号内。
pub(crate) fn all_code_words(engine: &str, sql: &str) -> Vec<(String, usize, usize)> {
    let executable = crate::adapters::query::lexis_named(engine).executable_comments;
    code_words(engine, sql, false, executable).0
}

/// 顶层代码词及其字节区间。字符串、注释、dollar-quote 和括号内的词不出现。
pub fn top_level_words(engine: &str, sql: &str) -> (Vec<(String, usize, usize)>, usize) {
    code_words(engine, sql, true, false)
}

/// 代码词及其字节区间：字符串、注释、dollar-quote 与方括号标识符里的词不出现；
/// top_only 时只收括号外的词。executable 时 `/*!`、`/*M!` 注释里的内容按代码扫描。
fn code_words(engine: &str, sql: &str, top_only: bool, executable: bool) -> (Vec<(String, usize, usize)>, usize) {
    let scan = scan_code_words(engine, sql, top_only, executable);
    (scan.words, scan.end_of_code)
}

/// 字符串（反引号标识符除外）里出现反斜杠，而该引擎的反斜杠读法取决于设置或前缀（`Lexis::backslash_ambiguous`）：
/// MySQL 家族开启 NO_BACKSLASH_ESCAPES 或 ANSI_QUOTES、PostgreSQL 的 E'…' 时，同一段文本的引号边界会不同，
/// 由此推出的“只读”“单表”结论不可靠。两种读法第一次分歧必然发生在这样的反斜杠上，
/// 所以按默认读法检测它就足以判定是否存在歧义。
pub fn has_mode_dependent_escape(engine: &str, sql: &str) -> bool {
    let executable = crate::adapters::query::lexis_named(engine).executable_comments;
    scan_code_words(engine, sql, false, executable).mode_dependent
}

struct CodeWords {
    words: Vec<(String, usize, usize)>,
    end_of_code: usize,
    mode_dependent: bool,
}

fn scan_code_words(engine: &str, sql: &str, top_only: bool, executable: bool) -> CodeWords {
    let bytes = sql.as_bytes();
    let lexis = crate::adapters::query::lexis_named(engine);
    let hash = lexis.hash_comments;
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut in_executable = false;
    let mut quote: Option<u8> = None;
    let mut dollar: Option<String> = None;
    let mut words = Vec::new();
    let mut end_of_code = 0usize;
    let mut mode_dependent = false;
    while i < bytes.len() {
        if let Some(tag) = dollar.clone() {
            let marker = format!("${tag}$");
            if sql[i..].starts_with(&marker) {
                end_of_code = i + marker.len();
                i += marker.len();
                dollar = None;
                continue;
            }
            i += utf8_len(bytes[i]);
            end_of_code = i;
            continue;
        }
        if let Some(q) = quote {
            // 反斜杠转义与 split_sql/scan_code 同一规则：由适配器词法决定（MySQL 家族的 '…' 与 "…"）。
            if bytes[i] == b'\\' && crate::adapters::query::backslash_ambiguous_in(lexis, q) {
                mode_dependent = true;
            }
            if crate::adapters::query::backslash_escapes_in(lexis, q) && bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1 + utf8_len(bytes[i + 1]);
                end_of_code = i;
                continue;
            }
            if bytes[i] == q {
                if q == b'\'' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    end_of_code = i;
                    continue;
                }
                quote = None;
                i += 1;
                end_of_code = i;
                continue;
            }
            i += utf8_len(bytes[i]);
            end_of_code = i;
            continue;
        }
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if in_executable && sql[i..].starts_with("*/") {
            in_executable = false;
            i += 2;
            continue;
        }
        if executable && !in_executable {
            let opener = if sql[i..].starts_with("/*!") {
                Some(3)
            } else if sql[i..].starts_with("/*M!") || sql[i..].starts_with("/*m!") {
                Some(4)
            } else {
                None
            };
            if let Some(len) = opener {
                i += len;
                // 可选的版本号：该版本及以上的服务器会执行内容。
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                in_executable = true;
                continue;
            }
        }
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if hash && bytes[i] == b'#' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if crate::adapters::query::is_quote_byte(bytes[i]) {
            quote = Some(bytes[i]);
            i += 1;
            end_of_code = i;
            continue;
        }
        // T-SQL 的 [name] 标识符：]] 转义；其中的词不参与顶层关键字判断（[top] 不是 TOP）。
        if lexis.transact && bytes[i] == b'[' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b']' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += utf8_len(bytes[i]);
            }
            end_of_code = i.min(bytes.len());
            continue;
        }
        if bytes[i] == b'$' {
            if let Some(tag) = dollar_tag(sql, i) {
                dollar = Some(tag.clone());
                i += tag.len() + 2;
                end_of_code = i;
                continue;
            }
        }
        if bytes[i] == b'(' {
            depth += 1;
            i += 1;
            end_of_code = i;
            continue;
        }
        if bytes[i] == b')' {
            depth -= 1;
            i += 1;
            end_of_code = i;
            continue;
        }
        if (depth == 0 || !top_only) && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            words.push((sql[start..i].to_ascii_uppercase(), start, i));
            end_of_code = i;
            continue;
        }
        i += utf8_len(bytes[i]);
        end_of_code = i;
    }
    CodeWords { words, end_of_code, mode_dependent }
}

#[cfg(test)]
pub fn statement_at(engine: &str, sql: &str, cursor: usize) -> Option<Piece> {
    let report = split_sql(engine, sql);
    if let Some(found) = report.pieces.iter().find(|piece| cursor >= piece.start && cursor <= piece.end) {
        return Some(found.clone());
    }
    if report.refusal.is_some()
        && report.refusal_from.is_some_and(|from| cursor >= from) {
            return None;
        }
    if let Some(previous) = report.pieces.iter().rev().find(|piece| piece.end <= cursor) {
        return Some(previous.clone());
    }
    None
}

struct Scanned {
    piece: Option<Piece>,
    next: usize,
    refusal: Option<String>,
}

/// 字符串里的反斜杠是否转义按词法（MySQL 家族是），`'it\'s; x'` 不在分号处切开。
fn scan_statement(sql: &str, start: usize, delimiter: &str, hash: bool, lexis: crate::adapters::Lexis) -> Scanned {
    let tsql_blocks = lexis.transact;
    let bytes = sql.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    let mut dollar: Option<String> = None;
    let mut block = false;
    // T-SQL 的方括号标识符 [name]，]] 是转义的 ]。
    let mut bracket = false;
    let mut paren = 0i32;
    let mut begin_depth = 0i32;
    let mut routine = false;
    let mut opened_block = false;
    // END TRY 之后等待 BEGIN CATCH：期间分号不结束语句。
    let mut catch_pending = false;
    let mut decided = false;
    let mut words: Vec<String> = Vec::new();
    let mut closed = false;
    let mut close_at = start;
    while i < bytes.len() {
        if let Some(tag) = dollar.clone() {
            let marker = format!("${tag}$");
            if sql[i..].starts_with(&marker) {
                i += marker.len();
                dollar = None;
                continue;
            }
            i += utf8_len(bytes[i]);
            continue;
        }
        if let Some(q) = quote {
            if crate::adapters::query::backslash_escapes_in(lexis, q) && bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1 + utf8_len(bytes[i + 1]);
                continue;
            }
            if bytes[i] == q {
                if q == b'\'' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                quote = None;
            }
            i += 1;
            continue;
        }
        if block {
            if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                block = false;
                i += 2;
                continue;
            }
            i += utf8_len(bytes[i]);
            continue;
        }
        // 方括号标识符态先于注释判定：[a--b]/[a/*b] 里的 -- 与 /* 是标识符内容，
        // 与 TS 镜像（split.ts）的检查顺序同序。
        if tsql_blocks && bracket {
            if bytes[i] == b']' {
                if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                    i += 2;
                    continue;
                }
                bracket = false;
                i += 1;
                continue;
            }
            i += utf8_len(bytes[i]);
            continue;
        }
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i = eol_at(sql, i + 2);
            continue;
        }
        if hash && bytes[i] == b'#' {
            i = eol_at(sql, i + 1);
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            block = true;
            i += 2;
            continue;
        }
        if tsql_blocks && bytes[i] == b'[' {
            bracket = true;
            i += 1;
            continue;
        }
        if crate::adapters::query::is_quote_byte(bytes[i]) {
            quote = Some(bytes[i]);
            i += 1;
            continue;
        }
        if bytes[i] == b'$' {
            if paren == 0 && begin_depth == 0 && delimiter.starts_with('$') && sql[i..].starts_with(delimiter) {
                closed = true;
                close_at = i + delimiter.len();
                i = close_at;
                break;
            }
            if let Some(tag) = dollar_tag(sql, i) {
                dollar = Some(tag.clone());
                i += tag.len() + 2;
                continue;
            }
        }
        if bytes[i] == b'(' {
            paren += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b')' {
            paren = paren.saturating_sub(1);
            i += 1;
            continue;
        }
        if paren == 0 && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            let word = read_word(sql, i);
            let upper = word.0.to_ascii_uppercase();
            if !decided {
                words.push(upper.clone());
                match routine_look(&words) {
                    Look::Yes => {
                        routine = true;
                        decided = true;
                    }
                    Look::No => decided = true,
                    Look::Maybe => {}
                }
            }
            // T-SQL 的 BEGIN...END 不只出现在例程体里：顶层批处理块同样按深度计数，
            // 块内的分号不结束语句。BEGIN TRAN/TRANSACTION/DISTRIBUTED TRAN 是事务，不是块。
            // CASE 表达式同样以 END 收尾，成对计入深度，避免块内的 CASE END 提前扣减。
            let block_keyword = routine
                || (tsql_blocks && (upper == "CASE" || !begins_transaction(sql, word.1, hash)));
            // GO 独占一行时是批次分隔：当前语句在这里结束，GO 本身不进语句文本。
            if tsql_blocks && upper == "GO" && begin_depth == 0 && is_go_line(sql, i) {
                closed = true;
                close_at = i;
                i = word.1;
                break;
            }
            if upper == "CATCH" {
                catch_pending = false;
            }
            if (upper == "BEGIN" && block_keyword) || (upper == "CASE" && tsql_blocks) {
                opened_block = true;
                begin_depth += 1;
            } else if upper == "END" && block_keyword && begin_depth > 0 {
                let next = peek_word(sql, word.1, hash);
                if next.as_deref().map(|item| !is_routine_tail(item)).unwrap_or(true) {
                    begin_depth -= 1;
                    if tsql_blocks && matches!(next.as_deref(), Some("TRY") | Some("CATCH")) {
                        // END TRY / END CATCH 是复合收尾，语句边界在第二个词之后。
                        if next.as_deref() == Some("TRY") {
                            // TRY 块结束但整个 TRY/CATCH 还没完：等待 BEGIN CATCH，期间分号不切分。
                            catch_pending = true;
                        } else if begin_depth == 0 && opened_block {
                            let catch_end = end_of_peeked_word(sql, word.1, hash);
                            closed = true;
                            close_at = catch_end;
                            i = close_at;
                            break;
                        }
                    } else if begin_depth == 0 && opened_block && tsql_blocks && next.as_deref() != Some("ELSE") {
                        // 块回到顶层时语句自闭合：END 后面不是 ELSE/TRY/CATCH 就在这里结束。
                        // 例程体（CREATE PROCEDURE 等）保持原有行为，仍按分号或文末收束。
                        closed = true;
                        close_at = word.1;
                        i = close_at;
                        break;
                    }
                }
            }
            i = word.1;
            continue;
        }
        if !catch_pending && paren == 0 && begin_depth == 0 && !delimiter.is_empty() && sql[i..].starts_with(delimiter) {
            closed = true;
            close_at = i + delimiter.len();
            i = close_at;
            break;
        }
        // 中文输入法下常打出全角分号“；”：在字符串、注释与标识符之外按语句结束符处理，
        // 不让它跟着语句发给数据库（也不让自动追加的 LIMIT 接在它后面）。
        if !catch_pending && paren == 0 && begin_depth == 0 && delimiter == ";" && sql[i..].starts_with(FULLWIDTH_SEMICOLON) {
            closed = true;
            close_at = i + FULLWIDTH_SEMICOLON.len();
            i = close_at;
            break;
        }
        i += utf8_len(bytes[i]);
    }
    if quote.is_some() {
        return refuse("引号没有闭合，没有发送。");
    }
    if bracket {
        return refuse("方括号标识符没有闭合，没有发送。");
    }
    if block {
        return refuse("块注释没有闭合，没有发送。");
    }
    if dollar.is_some() {
        return refuse("dollar-quote 没有闭合，没有发送。");
    }
    if begin_depth > 0 {
        return refuse(if tsql_blocks { "BEGIN 块未闭合，没有发送。" } else { "例程体未闭合，没有发送。" });
    }
    if !closed && delimiter != ";" && meaningful(&sql[start..i], hash) {
        return refuse("自定义结束符没有闭合，没有发送。");
    }
    let end = if closed { close_at } else { i };
    Scanned {
        piece: make_piece(sql, start, end, delimiter, closed, hash),
        next: end,
        refusal: None,
    }
}

fn refuse(reason: &str) -> Scanned {
    Scanned {
        piece: None,
        next: 0,
        refusal: Some(reason.to_owned()),
    }
}

fn make_piece(sql: &str, start: usize, end: usize, delimiter: &str, closed: bool, hash: bool) -> Option<Piece> {
    let body_end = if closed && delimiter != ";" {
        end.saturating_sub(delimiter.len())
    } else {
        end
    };
    let raw = &sql[start..body_end.max(start)];
    let lead = leading_noise(raw, hash);
    let trimmed = raw[lead..].trim_end();
    // 全角分号只是结束符，不属于语句本身。
    let body = trimmed.strip_suffix(FULLWIDTH_SEMICOLON).map(str::trim_end).unwrap_or(trimmed);
    // 只剩分号（块自闭合后残留的结束符）不算一条语句。
    if !meaningful(&body.replace(';', " "), hash) {
        return None;
    }
    let text_start = start + lead;
    Some(Piece {
        text: body.to_owned(),
        start: text_start,
        end: text_start + body.len(),
    })
}

enum Look {
    Yes,
    No,
    Maybe,
}

fn routine_look(words: &[String]) -> Look {
    if words.first().map(String::as_str) != Some("CREATE") {
        return Look::No;
    }
    let mut index = 1usize;
    if words.get(index).map(String::as_str) == Some("OR") {
        match words.get(index + 1).map(String::as_str) {
            None => return Look::Maybe,
            Some("REPLACE") => index += 2,
            Some(_) => return Look::No,
        }
    }
    if words.get(index).map(String::as_str) == Some("DEFINER") {
        index += 1;
        while let Some(word) = words.get(index).map(String::as_str) {
            if matches!(word, "PROCEDURE" | "FUNCTION" | "TRIGGER") {
                break;
            }
            if is_not_routine(word) {
                return Look::No;
            }
            index += 1;
        }
    }
    match words.get(index).map(String::as_str) {
        None => Look::Maybe,
        Some("PROCEDURE" | "FUNCTION" | "TRIGGER") => Look::Yes,
        Some(_) => Look::No,
    }
}

fn is_not_routine(word: &str) -> bool {
    matches!(
        word,
        "TABLE"
            | "VIEW"
            | "INDEX"
            | "UNIQUE"
            | "FULLTEXT"
            | "SPATIAL"
            | "DATABASE"
            | "SCHEMA"
            | "USER"
            | "ROLE"
            | "EVENT"
            | "SERVER"
            | "TABLESPACE"
            | "LOGFILE"
            | "SEQUENCE"
            | "TYPE"
            | "EXTENSION"
            | "TEMPORARY"
            | "TEMP"
            | "UNLOGGED"
            | "MATERIALIZED"
            | "RECURSIVE"
            | "POLICY"
            | "RULE"
            | "DOMAIN"
            | "CAST"
            | "OPERATOR"
            | "AGGREGATE"
            | "COLLATION"
            | "CONVERSION"
            | "LANGUAGE"
    )
}

fn is_routine_tail(word: &str) -> bool {
    matches!(word, "IF" | "LOOP" | "WHILE" | "REPEAT" | "CASE")
}

fn is_delimiter_command(sql: &str, index: usize) -> bool {
    read_word(sql, index).0.eq_ignore_ascii_case("DELIMITER")
}

fn delimiter_argument(command: &str) -> Option<String> {
    let rest = command.trim_start();
    let upper = rest.to_ascii_uppercase();
    if !upper.starts_with("DELIMITER") {
        return None;
    }
    let after = rest.get("DELIMITER".len()..)?;
    if after.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_') {
        return None;
    }
    let arg = after.trim();
    if arg.is_empty() { None } else { Some(arg.to_owned()) }
}

/// T-SQL 的 BEGIN 后面跟 TRAN/TRANSACTION/DISTRIBUTED 时是事务语句，不进入块计数。
fn begins_transaction(sql: &str, index: usize, hash: bool) -> bool {
    matches!(peek_word(sql, index, hash).as_deref(), Some("TRAN") | Some("TRANSACTION") | Some("DISTRIBUTED"))
}

/// 复合收尾（END TRY / END CATCH）第二个词的结束位置。
fn end_of_peeked_word(sql: &str, from: usize, hash: bool) -> usize {
    let at = skip_noise(sql, from, hash);
    read_word(sql, at).1
}

/// GO 批次分隔的判定：GO 独占一行（行内剩余只允许空白或纯数字的批次计数），行中出现的 GO 不算。
fn is_go_line(sql: &str, word_start: usize) -> bool {
    let bytes = sql.as_bytes();
    if !read_word(sql, word_start).0.eq_ignore_ascii_case("GO") {
        return false;
    }
    let mut back = word_start;
    while back > 0 && (bytes[back - 1] == b' ' || bytes[back - 1] == b'\t' || bytes[back - 1] == b'\r') {
        back -= 1;
    }
    if back > 0 && bytes[back - 1] != b'\n' {
        return false;
    }
    let line_end = eol_at(sql, word_start);
    // GO 后面允许：重复次数（GO 5）、行尾注释（GO -- 第二批）与一个多写的分号（GO;）。
    let rest = sql[word_start + 2..line_end].trim();
    let rest = rest.split_once("--").map(|(code, _)| code).unwrap_or(rest).trim();
    let rest = rest.strip_suffix(';').unwrap_or(rest).trim();
    rest.is_empty() || rest.bytes().all(|byte| byte.is_ascii_digit())
}

fn skip_noise(sql: &str, mut i: usize, hash: bool) -> usize {
    let bytes = sql.as_bytes();
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i = eol_at(sql, i + 2);
            continue;
        }
        if hash && bytes[i] == b'#' {
            i = eol_at(sql, i + 1);
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        break;
    }
    i
}

fn leading_noise(raw: &str, hash: bool) -> usize {
    skip_noise(raw, 0, hash)
}

fn meaningful(text: &str, hash: bool) -> bool {
    strip_comments(text, hash).chars().any(|ch| !ch.is_whitespace())
}

/// 去掉注释后的语句文本（字符串与引号标识符里的内容原样保留，注释换成一个空格）。
/// 按引擎的词法决定 `#` 是否是注释、反斜杠是否转义、`[name]` 是否是标识符；
/// dollar-quote（`$$…$$`、`$tag$…$tag$`）与语句切分同样整体当作字符串。多字节字符按字符整体保留。
#[cfg(test)]
pub fn strip_sql_comments(engine: &str, sql: &str) -> String {
    scan_code(engine, sql, false)
}

/// 只看代码的规整文本：去注释，并把引号外的连续空白折成一个空格；
/// 字符串、引号标识符与 dollar-quote 里的空白原样保留。
pub fn normalize_sql_code(engine: &str, sql: &str) -> String {
    scan_code(engine, sql, true).trim().to_owned()
}

fn scan_code(engine: &str, sql: &str, collapse: bool) -> String {
    let lexis = crate::adapters::query::lexis_named(engine);
    let hash = lexis.hash_comments;
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0usize;
    // 原样复制的起点：引号内或普通代码字符都先不复制，遇到注释或（折叠时）空白再整段写出。
    let mut copied = 0usize;
    let mut quote: Option<u8> = None;
    let mut dollar: Option<String> = None;
    let mut bracket = false;
    // 折叠模式下刚写出过一个空格：连续的空白与注释只留一个。
    let mut spaced = false;
    let flush = |out: &mut String, from: usize, to: usize, spaced: &mut bool| {
        if from < to {
            out.push_str(&sql[from..to]);
            *spaced = false;
        }
    };
    while i < bytes.len() {
        if let Some(tag) = dollar.as_deref() {
            let marker = format!("${tag}$");
            if sql[i..].starts_with(&marker) {
                i += marker.len();
                dollar = None;
                continue;
            }
            i += utf8_len(bytes[i]);
            continue;
        }
        if let Some(q) = quote {
            if crate::adapters::query::backslash_escapes_in(lexis, q) && bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1 + utf8_len(bytes[i + 1]);
                continue;
            }
            if bytes[i] == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if bracket {
            if bytes[i] == b']' {
                if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                    i += 2;
                    continue;
                }
                bracket = false;
            }
            i += utf8_len(bytes[i]);
            continue;
        }
        let comment_end = if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            Some(eol_at(sql, i + 2))
        } else if hash && bytes[i] == b'#' {
            Some(eol_at(sql, i + 1))
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let mut k = i + 2;
            while k + 1 < bytes.len() && !(bytes[k] == b'*' && bytes[k + 1] == b'/') {
                k += 1;
            }
            Some((k + 2).min(bytes.len()))
        } else {
            None
        };
        if let Some(end) = comment_end {
            flush(&mut out, copied, i, &mut spaced);
            if !(collapse && spaced) {
                out.push(' ');
                spaced = true;
            }
            i = end;
            copied = end;
            continue;
        }
        if collapse && bytes[i].is_ascii_whitespace() {
            flush(&mut out, copied, i, &mut spaced);
            if !spaced {
                out.push(' ');
                spaced = true;
            }
            i += 1;
            copied = i;
            continue;
        }
        if lexis.transact && bytes[i] == b'[' {
            bracket = true;
            i += 1;
            continue;
        }
        if crate::adapters::query::is_quote_byte(bytes[i]) {
            quote = Some(bytes[i]);
            i += 1;
            continue;
        }
        if bytes[i] == b'$' {
            if let Some(tag) = dollar_tag(sql, i) {
                i += tag.len() + 2;
                dollar = Some(tag);
                continue;
            }
        }
        i += utf8_len(bytes[i]);
    }
    flush(&mut out, copied.min(sql.len()), sql.len(), &mut spaced);
    out
}

fn strip_comments(sql: &str, hash: bool) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        if let Some(q) = quote {
            out.push(bytes[i] as char);
            if bytes[i] == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            out.push(' ');
            i = eol_at(sql, i + 2);
            continue;
        }
        if hash && bytes[i] == b'#' {
            out.push(' ');
            i = eol_at(sql, i + 1);
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            out.push(' ');
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if crate::adapters::query::is_quote_byte(bytes[i]) {
            quote = Some(bytes[i]);
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn peek_word(sql: &str, index: usize, hash: bool) -> Option<String> {
    let at = skip_noise(sql, index, hash);
    let bytes = sql.as_bytes();
    if at >= bytes.len() || !(bytes[at].is_ascii_alphabetic() || bytes[at] == b'_') {
        return None;
    }
    Some(read_word(sql, at).0.to_ascii_uppercase())
}

fn read_word(sql: &str, index: usize) -> (String, usize) {
    let bytes = sql.as_bytes();
    // 第一个字符可能是多字节字符（如中文正文），按字符长度跳过，不切在字符中间。
    let mut end = index + sql[index..].chars().next().map_or(1, char::len_utf8);
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    (sql[index..end].to_owned(), end)
}

fn eol_at(sql: &str, index: usize) -> usize {
    let bytes = sql.as_bytes();
    let mut i = index;
    while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
        i += 1;
    }
    i
}

fn skip_break(sql: &str, index: usize) -> usize {
    let bytes = sql.as_bytes();
    if index < bytes.len() && bytes[index] == b'\r' && index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
        return index + 2;
    }
    if index < bytes.len() && (bytes[index] == b'\n' || bytes[index] == b'\r') {
        return index + 1;
    }
    index
}

fn dollar_tag(sql: &str, start: usize) -> Option<String> {
    let rest = sql.get(start + 1..)?;
    let end = rest.find('$')?;
    let tag = &rest[..end];
    if tag.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        Some(tag.to_owned())
    } else {
        None
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first < 0xE0 {
        2
    } else if first < 0xF0 {
        3
    } else {
        4
    }
}

/// 一次行注释切换带来的编辑：整段受影响的行只替换一次，撤销栈里只有一条。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentEdit {
    /// 受影响的连续行（字节范围），不含最后一行的换行符；换行本身留在原处。
    pub range: Range<usize>,
    /// 这段范围要换成的新文本。
    pub text: String,
    /// 替换之后应当恢复的选区（新文档的字节坐标）。
    pub selection: Range<usize>,
    /// 这次是加上一层注释（true）还是去掉一层（false）。
    pub commented: bool,
}

/// SQL 通用行注释标记：标记本身加一个空格。
const COMMENT: &str = "-- ";
/// 判断“已经注释”时只看标记，不要求后面有空格。
const MARK: &str = "--";

fn line_start(sql: &str, at: usize) -> usize {
    sql[..at].rfind('\n').map(|pos| pos + 1).unwrap_or(0)
}

fn line_end(sql: &str, from: usize) -> usize {
    let from = floor_boundary(sql, from);
    sql[from..].find('\n').map(|at| from + at).unwrap_or(sql.len())
}

fn floor_boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn ceil_boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while at < text.len() && !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// 拆出一行的前导空白与正文；CRLF 的行尾回车不算正文。
fn body_of(line: &str) -> (&str, &str) {
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (indent, body) = line.split_at(indent);
    (indent, body.trim_end_matches('\r'))
}

/// 去掉一层注释：标记及其后的一个可选空格。调用方保证这一行确实是注释。
fn uncomment(body: &str) -> &str {
    let rest = &body[MARK.len()..];
    rest.strip_prefix(' ').unwrap_or(rest)
}

/// 切换一段 SQL 的行注释，返回一次范围替换所需的数据。
///
/// - 没有选区时作用于光标所在行；有选区时作用到选区触及的全部行
///   （选区恰好结束在行首时不算下一行）。
/// - 只识别前导空白之后的注释标记；空行（含只有空白的行）保持原样。
/// - 所有非空行都已注释时去掉一层注释，否则给所有非空行加一层注释；
///   混合选区因此第一次统一注释、第二次统一取消。
/// - 保留缩进、CRLF 与 UTF-8；整段文本为空、或没有任何可改动的非空行时不动作。
pub fn toggle_line_comment(sql: &str, selection: Range<usize>) -> Option<CommentEdit> {
    if sql.is_empty() {
        return None;
    }
    let len = sql.len();
    let mut start = floor_boundary(sql, selection.start);
    let mut end = ceil_boundary(sql, selection.end);
    if end < start {
        std::mem::swap(&mut start, &mut end);
    }
    start = start.min(len);
    end = end.min(len);
    let region_start = line_start(sql, start);
    // 选区末字符所在的行：末字符是换行时它属于上一行，不会把下一行算进来。
    // 末字符可能落在多字节字符中间，按字符边界往回取。
    let last = if end > start { floor_boundary(sql, end - 1) } else { start };
    let region_end = line_end(sql, last.max(region_start));
    let region = &sql[region_start..region_end];

    let mut any_body = false;
    let mut all_commented = true;
    for line in region.split('\n') {
        let (_, body) = body_of(line);
        if body.is_empty() {
            continue;
        }
        any_body = true;
        if !body.starts_with(MARK) {
            all_commented = false;
        }
    }
    if !any_body {
        return None;
    }
    let commented = !all_commented;

    let mut first_delta: isize = 0;
    let mut rebuilt = String::with_capacity(region.len() + 8);
    for (index, line) in region.split('\n').enumerate() {
        if index > 0 {
            rebuilt.push('\n');
        }
        let (indent, body) = body_of(line);
        let cr = &line[indent.len() + body.len()..];
        let rewritten = if body.is_empty() {
            line.to_owned()
        } else if commented {
            format!("{indent}{COMMENT}{body}{cr}")
        } else {
            format!("{indent}{}{cr}", uncomment(body))
        };
        // 光标在第一行时按这一行的长度变化平移，仍停在同一个字符上。
        if index == 0 {
            first_delta = rewritten.len() as isize - line.len() as isize;
        }
        rebuilt.push_str(&rewritten);
    }

    let selection = if end > start {
        region_start..region_start + rebuilt.len()
    } else {
        let at = (start as isize + first_delta).clamp(region_start as isize, (region_start + rebuilt.len()) as isize) as usize;
        at..at
    };
    Some(CommentEdit { range: region_start..region_end, text: rebuilt, selection, commented })
}

/// 一行（去掉缩进后）是不是行注释。
fn is_comment_line(line: &str) -> bool {
    body_of(line).1.starts_with(MARK)
}

/// 光标所在语句覆盖的字节范围（含结束符）。光标不在任何语句里时为 None。
fn statement_span(engine: &str, sql: &str, cursor: usize) -> Option<Range<usize>> {
    let report = split_sql(engine, sql);
    let piece = report.pieces.iter().find(|piece| piece.start <= cursor && cursor <= piece.end)?;
    // 语句结束符紧跟在后面时一并算进来。
    let mut end = piece.end;
    if sql[end..].starts_with(';') {
        end += 1;
    }
    Some(piece.start..end)
}

/// 没有选区时行注释的作用范围：
/// - 光标所在行已是注释：向上下扩展到连续的注释行（空行为界），第二次按下就能整段恢复；
/// - 否则是光标所在完整语句的全部逻辑行；光标不在语句里时就是光标所在行。
fn caret_region(engine: &str, sql: &str, cursor: usize) -> Range<usize> {
    let cursor = floor_boundary(sql, cursor);
    let first = line_start(sql, cursor);
    let last = line_end(sql, cursor);
    let blank = |range: Range<usize>| body_of(&sql[range]).1.is_empty();
    if is_comment_line(&sql[first..last]) {
        // 连续注释行；夹在注释行之间的空行不断开（语句中间的空行注释时保持原样）。
        let mut start = first;
        let mut probe = first;
        while probe > 0 {
            let above = line_start(sql, probe - 1);
            let line = above..probe - 1;
            if is_comment_line(&sql[line.clone()]) {
                start = above;
            } else if !blank(line) {
                break;
            }
            probe = above;
        }
        let mut end = last;
        let mut probe = last;
        while probe < sql.len() {
            let below = line_end(sql, probe + 1);
            let line = probe + 1..below;
            if is_comment_line(&sql[line.clone()]) {
                end = below;
            } else if !blank(line) {
                break;
            }
            probe = below;
        }
        return start..end;
    }
    match statement_span(engine, sql, cursor) {
        Some(span) => {
            // 语句正上方紧贴的注释行属于这条语句：一起加一层，去掉时也能整段原样恢复。
            let mut start = line_start(sql, span.start);
            while start > 0 {
                let above = line_start(sql, start - 1);
                if !is_comment_line(&sql[above..start - 1]) {
                    break;
                }
                start = above;
            }
            start..line_end(sql, span.end.saturating_sub(1).max(span.start))
        }
        None => first..last,
    }
}

/// ⌘/ 的语句级行注释：有选区时作用于选区触及的逻辑行；没有选区时作用于光标所在语句的全部逻辑行
/// （光标在注释行上时作用于连续的注释行）。判断“全部已注释”忽略空行；`-- ` 直接加在每个逻辑行行首，
/// 不引入换行，软换行显示时注释前缀与内容在同一视觉行起始。整段只替换一次，一次撤销即可还原。
pub fn toggle_statement_comment(engine: &str, sql: &str, selection: Range<usize>) -> Option<CommentEdit> {
    if !selection.is_empty() || sql.is_empty() {
        return toggle_line_comment(sql, selection);
    }
    let cursor = floor_boundary(sql, selection.start);
    let region = caret_region(engine, sql, cursor);
    let mut edit = toggle_line_comment(sql, region.start..region.end.max(region.start))?;
    // 光标跟着原字符移动：算出它在第几行、行内第几字节，再映射到改写后的同一行。
    let old = &sql[edit.range.clone()];
    let mut old_at = 0usize;
    let mut new_at = 0usize;
    let mut new_lines = edit.text.split('\n');
    let mut caret = edit.range.start + edit.text.len();
    for line in old.split('\n') {
        let rewritten = new_lines.next().unwrap_or(line);
        let rel = cursor.saturating_sub(edit.range.start);
        if rel <= old_at + line.len() {
            let col = rel.saturating_sub(old_at);
            let indent = body_of(line).0.len();
            // 光标在缩进里时不动；在正文里时随正文平移，且不落在去掉的标记里。
            let moved = if col <= indent {
                col
            } else {
                (col as isize + rewritten.len() as isize - line.len() as isize).max(indent as isize) as usize
            };
            caret = edit.range.start + new_at + moved.min(rewritten.len());
            break;
        }
        old_at += line.len() + 1;
        new_at += rewritten.len() + 1;
    }
    edit.selection = caret..caret;
    Some(edit)
}

/// 一次块注释切换带来的编辑。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockEdit {
    pub range: Range<usize>,
    pub text: String,
    pub selection: Range<usize>,
    /// 加上块注释（true）还是去掉（false）。
    pub commented: bool,
}

/// 光标所在的块注释 `/* … */`（含定界符）。字符串与行注释里的 `/*` 不算。
fn enclosing_block(sql: &str, cursor: usize) -> Option<Range<usize>> {
    let bytes = sql.as_bytes();
    let mut at = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'\'' | b'"' => {
                let quote = bytes[at];
                at += 1;
                while at < bytes.len() && bytes[at] != quote {
                    at += 1;
                }
                at += 1;
            }
            b'-' if bytes.get(at + 1) == Some(&b'-') => {
                at = sql[at..].find('\n').map(|found| at + found + 1).unwrap_or(bytes.len());
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => {
                let end = sql[at + 2..].find("*/").map(|found| at + 2 + found + 2).unwrap_or(bytes.len());
                if at <= cursor && cursor <= end {
                    return (end <= bytes.len() && sql[..end].ends_with("*/")).then_some(at..end);
                }
                at = end;
            }
            _ => at += 1,
        }
        if at > cursor {
            return None;
        }
    }
    None
}

/// ⌘⇧/ 块注释切换。有选区时作用于选区；没有选区时作用于光标所在的块注释（去掉）或光标所在语句（加上）。
/// 选区本身就是一段 `/* … */` 时去掉一层；正文里已有 `*/` 时无法安全包裹，不动作。
pub fn toggle_block_comment(engine: &str, sql: &str, selection: Range<usize>) -> Option<BlockEdit> {
    let mut start = floor_boundary(sql, selection.start.min(selection.end));
    let mut end = ceil_boundary(sql, selection.start.max(selection.end));
    if start == end {
        if let Some(block) = enclosing_block(sql, start) {
            start = block.start;
            end = block.end;
        } else {
            let span = statement_span(engine, sql, start)?;
            start = span.start;
            end = span.end;
        }
    }
    let picked = &sql[start..end];
    let lead = picked.len() - picked.trim_start().len();
    let trail = picked.len() - picked.trim_end().len();
    let inner_start = start + lead;
    let inner_end = end - trail;
    if inner_start >= inner_end {
        return None;
    }
    let inner = &sql[inner_start..inner_end];
    if inner.len() >= 4 && inner.starts_with("/*") && inner.ends_with("*/") && !inner[2..inner.len() - 2].contains("*/") {
        let body = &inner[2..inner.len() - 2];
        let body = body.strip_prefix(' ').unwrap_or(body);
        let body = body.strip_suffix(' ').unwrap_or(body);
        let text = body.to_owned();
        let selection = inner_start..inner_start + text.len();
        return Some(BlockEdit { range: inner_start..inner_end, text, selection, commented: false });
    }
    if inner.contains("*/") {
        return None;
    }
    let text = format!("/* {inner} */");
    let selection = inner_start..inner_start + text.len();
    Some(BlockEdit { range: inner_start..inner_end, text, selection, commented: true })
}

#[cfg(test)]
mod comment_tests {
    use super::*;

    /// 把一次编辑作用回文本，得到切换后的完整 SQL。
    fn apply(sql: &str, selection: Range<usize>) -> (String, Range<usize>, bool) {
        let edit = toggle_line_comment(sql, selection).expect("应当发生的行注释切换");
        let mut next = String::with_capacity(sql.len() + edit.text.len());
        next.push_str(&sql[..edit.range.start]);
        next.push_str(&edit.text);
        next.push_str(&sql[edit.range.end..]);
        (next, edit.selection, edit.commented)
    }

    fn apply_statement(sql: &str, selection: Range<usize>) -> (String, Range<usize>, bool) {
        let edit = toggle_statement_comment("mysql", sql, selection).expect("应当发生的注释切换");
        let mut next = sql.to_owned();
        next.replace_range(edit.range.clone(), &edit.text);
        (next, edit.selection, edit.commented)
    }

    fn apply_block(sql: &str, selection: Range<usize>) -> (String, Range<usize>, bool) {
        let edit = toggle_block_comment("mysql", sql, selection).expect("应当发生的块注释切换");
        let mut next = sql.to_owned();
        next.replace_range(edit.range.clone(), &edit.text);
        (next, edit.selection, edit.commented)
    }

    /// 附图类脚本：多个逻辑行、长行（编辑器里会软换行）、无空格逗号与中文字符串。
    const LONG_INSERT: &str = "-- 同步车辆轨迹\nINSERT INTO track_daily(vehicle_id,begin_time,end_time,mileage,remark,created_at,updated_at,driver_name,plate_no)\nSELECT vehicle_id,min(gps_time),max(gps_time),sum(mileage),'自动汇总，不含停车段的里程数据',now(),now(),driver_name,plate_no\n  FROM track_point\n\n  WHERE gps_time >= '2026-01-01' GROUP BY vehicle_id,driver_name,plate_no;\nSELECT 1;";

    #[test]
    fn a_selected_multi_line_insert_round_trips_line_by_line() {
        let sql = LONG_INSERT;
        let start = sql.find("INSERT").unwrap();
        let end = sql.find("plate_no;").unwrap() + "plate_no;".len();
        let (commented, selection, added) = apply_statement(sql, start..end);
        assert!(added);
        for line in commented[selection.clone()].split('\n') {
            assert!(line.trim().is_empty() || line.trim_start().starts_with("-- "), "每个逻辑行都加上前缀：{line:?}");
            assert!(!line.trim_start().starts_with("-- \n"), "前缀与内容之间不引入换行");
        }
        assert_eq!(commented.matches('\n').count(), sql.matches('\n').count(), "不引入换行");
        let (restored, _, added) = apply_statement(&commented, selection);
        assert!(!added);
        assert_eq!(restored, sql, "再按一次全部移除，恢复原样");
    }

    #[test]
    fn a_caret_comments_its_whole_statement_and_the_next_press_restores_it() {
        let sql = LONG_INSERT;
        let caret = sql.find("FROM track_point").unwrap() + 3;
        let (commented, selection, added) = apply_statement(sql, caret..caret);
        assert!(added);
        assert!(commented.starts_with("-- -- 同步车辆轨迹\n-- INSERT INTO"), "紧贴语句的注释行一起加一层：{commented}");
        assert!(commented.contains("\n  -- FROM track_point\n\n  -- WHERE"), "空行保持原样：{commented}");
        assert!(commented.ends_with("\nSELECT 1;"), "下一条语句不动：{commented}");
        assert!(commented[selection.start..].starts_with(&sql[caret..caret + 8]), "光标跟着原字符");
        let (restored, back, added) = apply_statement(&commented, selection);
        assert!(!added);
        assert_eq!(restored, sql, "光标在注释行上时整段连续注释行一起恢复");
        assert_eq!(back, caret..caret);

        // 只有一条语句占一行时与行注释一致。
        let (single, _, _) = apply_statement("SELECT 1;\nSELECT 2;", 12..12);
        assert_eq!(single, "SELECT 1;\n-- SELECT 2;");
    }

    #[test]
    fn block_comments_toggle_for_a_selection_and_for_the_caret_statement() {
        let sql = "SELECT 1;\nSELECT a,\n  b FROM t;";
        let start = sql.find("SELECT a").unwrap();
        let (wrapped, selection, added) = apply_block(sql, start..sql.len());
        assert!(added);
        assert_eq!(wrapped, "SELECT 1;\n/* SELECT a,\n  b FROM t; */");
        let (restored, _, added) = apply_block(&wrapped, selection);
        assert!(!added);
        assert_eq!(restored, sql);

        // 无选区：光标所在语句加块注释，光标在块注释里时去掉。
        let caret = sql.find("b FROM").unwrap();
        let (wrapped, _, added) = apply_block(sql, caret..caret);
        assert!(added);
        assert_eq!(wrapped, "SELECT 1;\n/* SELECT a,\n  b FROM t; */");
        let inside = wrapped.find("b FROM").unwrap();
        let (restored, _, added) = apply_block(&wrapped, inside..inside);
        assert!(!added);
        assert_eq!(restored, sql);

        // 正文里已有 */ 时不能安全包裹。
        assert!(toggle_block_comment("mysql", "SELECT '*/' x;", 0..14).is_none());
    }

    #[test]
    fn a_caret_without_a_selection_comments_and_restores_its_own_line() {
        let sql = "SELECT 1;";
        let (commented, selection, added) = apply(sql, 0..0);
        assert_eq!(commented, "-- SELECT 1;");
        assert!(added, "第一次是加注释");
        assert_eq!(selection, 3..3, "光标跟着原字符移动，不落在标记中间");
        let (restored, _, added) = apply(&commented, selection);
        assert_eq!(restored, sql, "第二次切换回到原 SQL");
        assert!(!added, "第二次是去掉注释");
        // 光标在行尾时同样只动这一行。
        let (commented, selection, _) = apply(sql, sql.len()..sql.len());
        assert_eq!(commented, "-- SELECT 1;");
        assert_eq!(selection, sql.len() + 3..sql.len() + 3);
    }

    #[test]
    fn a_multi_line_selection_comments_every_non_empty_line_and_leaves_blank_lines_alone() {
        let sql = "SELECT 1;\n\nSELECT 2;";
        let (commented, selection, added) = apply(sql, 0..sql.len());
        assert_eq!(commented, "-- SELECT 1;\n\n-- SELECT 2;");
        assert!(added);
        assert_eq!(selection, 0..commented.len(), "多行切换后整段仍在选区里");
        let (restored, _, added) = apply(&commented, 0..commented.len());
        assert_eq!(restored, sql, "只去掉这一层标记，空行与文本不变");
        assert!(!added);
    }

    #[test]
    fn a_selection_ending_at_a_line_start_does_not_touch_the_next_line() {
        let sql = "SELECT 1;\nSELECT 2;";
        // 选区包含第一行行尾的换行符：仍然只算第一行。
        let (commented, _, _) = apply(sql, 0.."SELECT 1;\n".len());
        assert_eq!(commented, "-- SELECT 1;\nSELECT 2;");
        // 从第二行行首开始：只算这一行。
        let (commented, _, _) = apply(sql, 10..sql.len());
        assert_eq!(commented, "SELECT 1;\n-- SELECT 2;");
    }

    #[test]
    fn indentation_is_preserved_on_both_directions() {
        let sql = "    SELECT 1;\n  SELECT 2;";
        let (commented, _, _) = apply(sql, 0..sql.len());
        assert_eq!(commented, "    -- SELECT 1;\n  -- SELECT 2;");
        let (restored, _, _) = apply(&commented, 0..commented.len());
        assert_eq!(restored, sql);
        // 只去掉一个可选空格：标记后有两个空格时留一个。
        let spaced = "  --  SELECT 1;";
        let (stripped, _, _) = apply(spaced, 0..spaced.len());
        assert_eq!(stripped, "   SELECT 1;");
    }

    #[test]
    fn a_mixed_selection_comments_everything_first_and_uncomments_on_the_second_pass() {
        let sql = "SELECT 1;\n-- SELECT 2;\n  --SELECT 3;";
        let (commented, _, added) = apply(sql, 0..sql.len());
        assert!(added, "混合选区第一次统一注释");
        assert_eq!(commented, "-- SELECT 1;\n-- -- SELECT 2;\n  -- --SELECT 3;");
        let (restored, _, added) = apply(&commented, 0..commented.len());
        assert!(!added, "第二次统一取消一层");
        assert_eq!(restored, sql);
    }

    #[test]
    fn comments_without_a_space_and_with_extra_spaces_still_count() {
        let sql = "--SELECT 1;";
        let (stripped, _, added) = apply(sql, 0..0);
        assert!(!added);
        assert_eq!(stripped, "SELECT 1;");
        let sql = "---- SELECT 1;";
        let (stripped, _, _) = apply(sql, 0..sql.len());
        assert_eq!(stripped, "-- SELECT 1;", "只去掉一层");
    }

    #[test]
    fn utf8_and_crlf_text_keeps_its_bytes_and_line_endings() {
        let sql = "SELECT '中文' AS 名称;\r\nSELECT 2;";
        let (commented, selection, _) = apply(sql, 0..sql.len());
        assert_eq!(commented, "-- SELECT '中文' AS 名称;\r\n-- SELECT 2;");
        assert!(commented.contains("\r\n"), "CRLF 不被改成 LF");
        assert_eq!(selection, 0..commented.len());
        let (restored, _, _) = apply(&commented, 0..commented.len());
        assert_eq!(restored, sql, "还原后 UTF-8 与 CRLF 都和原文一致");
        // 光标落在中文里：切换不切在字符中间。
        let at = sql.find('名').expect("中文位置");
        let (commented, selection, _) = apply(sql, at..at);
        assert_eq!(commented, "-- SELECT '中文' AS 名称;\r\nSELECT 2;");
        assert!(commented.is_char_boundary(selection.start), "光标仍在字符边界上");
        assert_eq!(selection.start, at + 3);
        // 选区边界落在多字节字符中间时，按最近的字符边界处理。
        let (commented, _, _) = apply(sql, at + 1..at + 2);
        assert_eq!(commented, "-- SELECT '中文' AS 名称;\r\nSELECT 2;");
    }

    #[test]
    fn blank_only_and_empty_documents_do_not_move() {
        assert_eq!(toggle_line_comment("", 0..0), None);
        assert_eq!(toggle_line_comment("\n\n", 0..2), None);
        assert_eq!(toggle_line_comment("   \n \t", 0..7), None);
        // 空行夹在选区里不算“已全部注释”，加注释时也保持原样。
        let sql = "SELECT 1;\n\n\nSELECT 2;";
        let (commented, _, _) = apply(sql, 0..sql.len());
        assert_eq!(commented, "-- SELECT 1;\n\n\n-- SELECT 2;");
    }

    #[test]
    fn the_replaced_range_covers_exactly_the_touched_lines() {
        let sql = "SELECT 1;\nSELECT 2;\nSELECT 3;";
        let edit = toggle_line_comment(sql, 12..12).expect("第二行内的光标");
        assert_eq!(edit.range, 10..19, "只覆盖光标所在行，不含换行");
        assert_eq!(edit.text, "-- SELECT 2;");
        let edit = toggle_line_comment(sql, 0..sql.len()).expect("全选");
        assert_eq!(edit.range, 0..sql.len(), "整段连续行一次替换，没有行尾换行时覆盖到末字符");
    }
}
