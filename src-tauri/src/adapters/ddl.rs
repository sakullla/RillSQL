//! 类型规则与 DDL 方言（ADR-0 / R22，A3）：类型/默认值候选与校验、建表/改表/删改/视图/重建语句、
//! 引擎专属的库级动作、结构内省读取与语句执行。
//!
//! 主代码（`ddl/`、`app/views/structure`、`app/views/admin`）只经 [`ddl_of`] / [`types_of`] 取得能力组再调用；
//! 各引擎的实现写在 `adapters/<engine>/ddl.rs`（计划）、`ddl_read.rs`（内省与执行）与 `types.rs`。
//! 没有结构编辑的引擎（Redis/MongoDB）不提供这两组，门面按“没有结构编辑”处理。

use std::collections::BTreeMap;

use crate::connections::model::Engine;
use crate::connections::CatalogSession;
use crate::ddl::model::{
    Action, ColumnDraft, DefaultSpec, EnumSetDraft, ForeignKey, GeneratedColumnDraft, Index, IndexDraft, LiteralQuoting, Plan, Request, Risk, Snapshot, StepReceipt, TableOptions,
};
use crate::ddl::plan::{Change, Tok};

use super::{adapter, quote_ident, registry};

/// 完整的外键引用动作（多数引擎）。
pub const FULL_FK_ACTIONS: &[&str] = &["RESTRICT", "CASCADE", "SET NULL", "SET DEFAULT", "NO ACTION"];

/// 管理页分区门控：哪些库级对象与维护动作对这个引擎有意义。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct AdminSections {
    /// 连接级设置：库文件参数与连接上的外键开关。
    pub settings: bool,
    pub attached: bool,
    pub maintenance: bool,
    pub extensions: bool,
    pub sequences: bool,
    pub events: bool,
    pub partitions: bool,
    pub enums: bool,
    pub domains: bool,
}

/// 常用字段模板（时间戳、软删除、状态备注、UUID）使用的类型与默认值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresetTypes {
    pub timestamp: &'static str,
    pub timestamp_default: &'static str,
    pub short_text: &'static str,
    pub note: &'static str,
    pub uuid: &'static str,
}

/// 通用写法：没有专属类型系统时按 SQL 的基础类型名（文件型引擎也用这一套）。
pub const GENERIC_PRESET_TYPES: PresetTypes =
    PresetTypes { timestamp: "TEXT", timestamp_default: "CURRENT_TIMESTAMP", short_text: "TEXT", note: "TEXT", uuid: "TEXT" };

/// 带参数的类型片段：菜单里显示 `label`（如 `varchar(n)`），选中后写入 `insert`（如 `varchar(255)`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParamType {
    pub label: &'static str,
    pub insert: &'static str,
}

/// 通用的带参数类型片段。
pub const GENERIC_PARAM_TYPES: &[ParamType] = &[
    ParamType { label: "varchar(n)", insert: "varchar(255)" },
    ParamType { label: "char(n)", insert: "char(36)" },
    ParamType { label: "decimal(p,s)", insert: "decimal(10,2)" },
];

/// 通用的数值类型名（小写、去掉参数）。数值列的字面量默认值必须是数字，按原样写出。
const NUMERIC_TYPES: &[&str] = &[
    "tinyint", "smallint", "mediumint", "int", "integer", "bigint", "decimal", "numeric", "float", "double", "double precision", "real",
    "int2", "int4", "int8", "float4", "float8", "serial", "bigserial", "smallserial", "money", "smallmoney",
];

/// 数字写成字面量时仍要加引号的类型（文本、日期时间、JSON、UUID、二进制等）。
const QUOTED_FAMILIES: &[&str] = &["char", "text", "clob", "string", "json", "uuid", "uniqueidentifier", "date", "time", "enum", "set", "binary", "blob", "xml", "bytea"];

/// 类型名的基名：小写、去掉括号参数与首尾空白。
pub fn type_base(type_name: &str) -> String {
    type_name.split('(').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// 通用的读入默认值解析：空→无默认，NULL→NULL，数字与单引号字符串→字面量，其余→表达式。
pub fn generic_parse_default(raw: &str) -> DefaultSpec {
    let text = raw.trim();
    if text.is_empty() {
        return DefaultSpec::None;
    }
    if text.eq_ignore_ascii_case("null") {
        return DefaultSpec::Null;
    }
    if crate::ddl::sql::is_number(text) {
        return DefaultSpec::Literal(text.to_owned());
    }
    if crate::ddl::sql::is_quoted(text) {
        return DefaultSpec::Literal(text[1..text.len() - 1].replace("''", "'"));
    }
    DefaultSpec::Expression(text.to_owned())
}

/// 通用的字符串字面量：单引号翻倍。
pub fn quote_text(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// 类型规则：类型候选与校验、默认值候选与校验、FK 动作、常用字段类型映射。
/// 默认实现是通用写法（未知引擎的结构页候选也按它给出）。
pub trait TypeRules: Sync {
    /// 外键引用动作。
    fn fk_actions(&self) -> &'static [&'static str] {
        FULL_FK_ACTIONS
    }

    /// 手输类型能否按该方言生成。`base` 是小写、去掉括号参数后的类型名（已通过字符与长度检查）。
    fn valid_type_base(&self, _base: &str) -> bool {
        false
    }

    /// 字面量与通用当前时间函数之外，该方言额外接受的默认值。`text` 已去掉首尾空白，`upper` 是它的大写。
    fn extra_default(&self, _text: &str, _upper: &str) -> bool {
        false
    }

    /// 已通过白名单的表达式默认值放在这个列类型上，服务端仍会拒绝的原因（如时间精度不一致）。
    /// `type_name` 是列的完整类型原文，`upper` 是表达式去掉首尾空白后的大写。
    fn expression_default_problem(&self, _type_name: &str, _upper: &str) -> Option<String> {
        None
    }

    /// 字段类型下拉候选。
    fn type_choices(&self) -> &'static [&'static str] {
        &["INTEGER", "TEXT", "REAL", "NUMERIC", "BLOB"]
    }

    /// 带参数的类型片段（类型组合框的第二组）。
    fn param_types(&self) -> &'static [ParamType] {
        GENERIC_PARAM_TYPES
    }

    /// “表达式”模式下的白名单候选（当前时间函数等）。
    fn expression_choices(&self) -> &'static [&'static str] {
        &["CURRENT_TIMESTAMP", "CURRENT_DATE", "CURRENT_TIME"]
    }

    /// 以整数存放、按惯例当作开关的类型（如 MySQL 的 `tinyint(1)`，即 BOOLEAN 的落地形式）。
    /// 网格为它画开关并写 1/0；`type_name` 是列的完整类型原文。真正的布尔类型不在这里。
    fn flag_type(&self, _type_name: &str) -> bool {
        false
    }

    /// 数值类型（`base` 是小写、去掉参数的类型名）。
    fn numeric_type(&self, base: &str) -> bool {
        NUMERIC_TYPES.contains(&base)
    }

    /// 读入列的默认值原文 → 四态。各方言去掉自己的包装（类型转换、括号、N 前缀）。
    fn parse_default(&self, raw: &str) -> DefaultSpec {
        generic_parse_default(raw)
    }

    /// 字符串字面量的写法（引号与转义）。`type_name` 是列类型，方言可按它选前缀。
    fn text_default(&self, _type_name: &str, value: &str) -> String {
        quote_text(value)
    }

    /// 字面量默认值按列类型写成 SQL：数字写在非文本列上原样写出，布尔列的 true/false 写成关键字，
    /// 其余按字符串加引号并转义。
    fn literal_default(&self, type_name: &str, value: &str) -> String {
        let base = type_base(type_name);
        let quoted_family = QUOTED_FAMILIES.iter().any(|family| base.contains(family));
        if crate::ddl::sql::is_number(value.trim()) && !quoted_family {
            return value.trim().to_owned();
        }
        if matches!(base.as_str(), "boolean" | "bool") && matches!(value.trim().to_ascii_lowercase().as_str(), "true" | "false") {
            return value.trim().to_ascii_uppercase();
        }
        self.text_default(type_name, value)
    }

    /// 新字段的默认类型。
    fn default_column_type(&self) -> &'static str {
        "TEXT"
    }

    /// 新表默认主键 id 的类型。
    fn id_column_type(&self) -> &'static str {
        "INTEGER"
    }

    /// 常用字段模板的类型。
    fn preset_types(&self) -> PresetTypes {
        GENERIC_PRESET_TYPES
    }
}

/// 索引的方言能力：新建/修改索引时可以选的类型与选项。界面按这里隐藏不支持的项，计划按这里阻断。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexFeatures {
    /// 全文索引。
    pub fulltext: bool,
    /// 空间索引。
    pub spatial: bool,
    /// 在索引页上新建或修改主键。
    pub primary: bool,
    /// 字符串列的前缀长度。
    pub prefix: bool,
    /// 索引注释。
    pub comment: bool,
}

/// 建表页表级选项的方言描述：哪些选项显示，以及可选值。空列表表示不显示该选项。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableOptionSpec {
    pub engines: &'static [&'static str],
    pub charsets: &'static [&'static str],
    pub collations: &'static [&'static str],
    /// 排序规则随字符集变化时，每个字符集可用的排序规则。空表示排序规则与字符集无关。
    pub charset_collations: &'static [(&'static str, &'static [&'static str])],
    /// 表注释。
    pub comment: bool,
    /// 字段注释。
    pub column_comments: bool,
    /// 不建 rowid 的表选项；值是界面上显示的关键字。
    pub without_rowid: Option<&'static str>,
    /// 严格类型的表选项；值是界面上显示的关键字。
    pub strict: Option<&'static str>,
}

impl TableOptionSpec {
    /// 有任何表级选项要显示。
    pub fn any(&self) -> bool {
        !self.engines.is_empty() || !self.charsets.is_empty() || !self.collations.is_empty() || self.comment || self.without_rowid.is_some() || self.strict.is_some()
    }

    /// 选了字符集 `charset` 后可选的排序规则。未选字符集或排序规则与字符集无关时给默认列表；
    /// 字符集没有登记时为空（不提供会被服务端拒绝的组合）。
    pub fn collations_for(&self, charset: &str) -> &'static [&'static str] {
        let charset = charset.trim();
        if charset.is_empty() || self.charset_collations.is_empty() {
            return self.collations;
        }
        self.charset_collations
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(charset))
            .map(|(_, collations)| *collations)
            .unwrap_or(&[])
    }

    /// 字符集与排序规则不配套时的原因（任一为空或方言没有登记配套关系时不检查）。
    pub fn collation_problem(&self, charset: &str, collation: &str) -> Option<String> {
        let (charset, collation) = (charset.trim(), collation.trim());
        if charset.is_empty() || collation.is_empty() || self.charset_collations.is_empty() {
            return None;
        }
        (!self.collations_for(charset).iter().any(|choice| choice.eq_ignore_ascii_case(collation)))
            .then(|| format!("排序规则 {collation} 不适用于字符集 {charset}。"))
    }
}

/// 未知引擎（结构页拿到的引擎字符串解析不出来）按通用写法给候选。
struct GenericTypes;

impl TypeRules for GenericTypes {}

/// 视图语句头 CREATE 与 VIEW 之间一个方言专属修饰读完后的结果（值是修饰之后的记号位置）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewModifier {
    /// 不影响替换的修饰（例如定义者、算法）。
    Skip(usize),
    /// 物化视图：不能在保留数据的前提下替换。
    Materialized(usize),
}

/// 表与列的注释：(表注释, 列名 → 注释)。
pub type Comments = (Option<String>, BTreeMap<String, String>);

/// DDL 方言。计划生成是纯函数；读取与执行在已打开的会话上进行，不新开连接。
#[async_trait::async_trait]
pub trait DdlDialect: Sync {
    // ---- 命名与执行语义 ----

    /// 结构变更目标的限定名；缺库/模式或不是当前库时说明原因（不另开连接）。
    fn qualified_table(&self, database: &str, schema: &str, table: &str) -> Result<String, String>;

    /// 建表语句里的表名。默认同限定名。
    fn create_table_name(&self, database: &str, schema: &str, table: &str) -> Result<String, String> {
        self.qualified_table(database, schema, table)
    }

    /// 计划目标说明里引擎 id 之后的部分（库、模式与对象名的排列）。
    fn target_scope(&self, database: &str, schema: &str, table: &str) -> String;

    /// 逐条执行的语义说明（失败即停、是否会回滚）。
    fn rule_text(&self) -> &'static str;

    /// 按重建方式执行时的语义说明。只有会重建表的方言需要。
    fn rebuild_rule_text(&self) -> &'static str {
        self.rule_text()
    }

    /// 外键是否由连接上的开关（会话级）控制：计划要说明当前开关，执行后要恢复。
    fn session_foreign_keys(&self) -> bool {
        false
    }

    /// 给已有表新增没有非 NULL 默认值的非空字段时，方言本身就拒绝（与表里有没有数据无关）。返回阻断原因。
    fn add_not_null_without_default(&self, _column: &str) -> Option<String> {
        None
    }

    // ---- 建表与改字段 ----

    /// 单列整数主键自增时写成内联的 `PRIMARY KEY AUTOINCREMENT`（不另写主键约束）。
    fn inline_autoincrement_primary_key(&self) -> bool {
        false
    }

    /// 内联自增主键列的定义末尾补上主键与自增子句（已经写了就不重复）。
    fn finish_inline_autoincrement(&self, _sql: &mut String) {}

    /// 建表语句右括号之后的表选项。
    fn create_table_suffix(&self, _options: &TableOptions) -> String {
        String::new()
    }

    /// 建表页显示哪些表级选项。
    fn table_option_spec(&self) -> TableOptionSpec {
        TableOptionSpec::default()
    }

    /// 字段定义末尾内联的注释子句；不支持内联注释的方言返回 None（注释经 `comment_statements` 另写）。
    fn inline_column_comment(&self, _comment: &str) -> Option<String> {
        None
    }

    /// 字段定义里写在 NOT NULL 之前的自增子句。
    fn auto_clause_before_null(&self, _draft: &ColumnDraft) -> &'static str {
        ""
    }

    /// 字段定义里写在 NOT NULL 之后的自增子句。
    fn auto_clause_after_null(&self, _draft: &ColumnDraft) -> &'static str {
        ""
    }

    /// 改字段的计划：直接改写语句，或（方言不支持直接改时）重建表。
    fn alter_plan(&self, snapshot: &Snapshot, table: &str, drafts: &[ColumnDraft], changes: &[Change], target: String, risks: Vec<Risk>) -> Plan;

    // ---- 索引与外键 ----

    /// 删除索引的语句。`index` 已按方言引用。
    fn drop_index_sql(&self, snapshot: &Snapshot, index: &str) -> Result<String, String>;

    /// 这个方言能建的索引类型与选项（唯一与普通索引所有方言都有）。
    fn index_features(&self) -> IndexFeatures {
        IndexFeatures::default()
    }

    /// 键列表之后的索引注释子句。只在 `index_features().comment` 为真时调用。
    fn index_comment_clause(&self, _comment: &str) -> Option<String> {
        None
    }

    /// 一条语句修改索引（同一条 ALTER TABLE 里先删后加）。`key_parts` 是已按方言写好的键列表，
    /// `tail` 是键列表之后的子句（注释等）。None 表示方言没有这种写法：计划拆成删除再新建两条，并说明不是原子操作。
    fn alter_index_sql(&self, _snapshot: &Snapshot, _old: &Index, _new: &IndexDraft, _key_parts: &str, _tail: &str) -> Option<Result<String, String>> {
        None
    }

    /// 删除外键约束用的子句。
    fn drop_foreign_key_clause(&self) -> &'static str {
        "DROP CONSTRAINT"
    }

    /// 外键可以引用另一个模式里的表（结构页显示目标模式）。
    fn references_cross_schema(&self) -> bool {
        false
    }

    /// 索引名的长度上限（字节）。None 表示不限。默认值 64 即 MySQL/MariaDB 的标识符上限；
    /// 其他方言（PostgreSQL 63、SQL Server 128、SQLite 不限）各自覆盖。
    fn max_index_name_len(&self) -> Option<usize> {
        Some(64)
    }

    /// 读目标表与生成引用时使用的模式：None 表示与本表同一处。
    fn reference_scope<'a>(&self, _ref_schema: &'a str) -> Option<&'a str> {
        None
    }

    /// 外键 REFERENCES 之后的表名。
    fn fk_reference(&self, snapshot: &Snapshot, ref_schema: &str, ref_table: &str) -> Result<String, String> {
        match self.reference_scope(ref_schema) {
            Some(schema) => self.qualified_table(&snapshot.database, schema, ref_table),
            None => Ok(quote_ident(snapshot.engine, ref_table)),
        }
    }

    /// 没有读到目标表时，即使目标表名为空也拦下（为假时空表名交给其它校验报出）。
    fn requires_reference_read(&self) -> bool {
        true
    }

    /// 方言本身不允许给这张表加外键（例如存储引擎不支持）。返回阻断原因。
    fn foreign_key_blocker(&self, _snapshot: &Snapshot, _table: &str) -> Option<String> {
        None
    }

    /// 方言不能直接增删外键时的说明（`adding` 区分新增与删除）。
    fn foreign_key_change_risk(&self, _adding: bool) -> Option<&'static str> {
        None
    }

    /// 方言不能直接增删外键时，按新的外键清单重建表。能直接改的方言返回 None。
    fn rebuild_with_foreign_keys(&self, _snapshot: &Snapshot, _keys: &[ForeignKey], _target: &str, _risks: &[Risk]) -> Option<Plan> {
        None
    }

    // ---- 删除、清空与改名 ----

    /// 删除被外键引用的表时的说明。`live` 是连接上的外键开关（会话级外键的方言才有）。
    fn drop_referenced_note(&self, _live: Option<bool>) -> &'static str {
        "不会添加 CASCADE。被引用时数据库会拒绝删除。"
    }

    /// 清空表的语义说明。
    fn truncate_note(&self) -> &'static str;

    /// 清空被外键引用的表时的说明。
    fn truncate_referenced_note(&self, _live: Option<bool>) -> &'static str {
        "被外键引用的表，数据库可能拒绝 TRUNCATE。不会添加 CASCADE。"
    }

    /// 清空表的语句。
    fn truncate_sql(&self, qualified: &str) -> String {
        format!("TRUNCATE TABLE {qualified};")
    }

    /// 删除视图的关键字。
    fn drop_view_keyword(&self, _materialized: bool) -> &'static str {
        "DROP VIEW"
    }

    /// 方言不允许的改名（例如只改大小写）。返回阻断原因。
    fn rename_blocker(&self, _table: &str, _wanted: &str) -> Option<String> {
        None
    }

    /// 改名语句本身的额外说明。
    fn rename_note(&self) -> Option<&'static str> {
        None
    }

    /// 改表名的语句。
    fn rename_table_sql(&self, snapshot: &Snapshot, table: &str, new_name: &str) -> Result<String, String> {
        let current = self.qualified_table(&snapshot.database, &snapshot.schema, table)?;
        Ok(format!("ALTER TABLE {current} RENAME TO {};", quote_ident(snapshot.engine, new_name)))
    }

    // ---- 视图 ----

    /// 视图被其它视图或触发器依赖时不能替换（替换要先删）。
    fn replace_view_blocked_by_dependents(&self) -> bool {
        false
    }

    /// 支持就地替换视图（CREATE OR REPLACE VIEW）；否则先删后建。
    fn replaces_view_in_place(&self) -> bool {
        false
    }

    /// 就地替换视图用的动词。CREATE OR REPLACE 之外的写法（SQL Server 的 ALTER）由方言给出。
    fn replace_view_verb(&self) -> &'static str {
        "CREATE OR REPLACE"
    }

    /// 视图语句头 CREATE 与 VIEW 之间、通用写法（OR REPLACE、TEMP、RECURSIVE）之外的修饰：从 `index` 读一个。
    /// 不认识或写法不对返回 None（整段定义按不能安全替换处理）。
    fn view_modifier(&self, _tokens: &[Tok], _index: usize) -> Option<ViewModifier> {
        None
    }

    /// 视图名前面的限定段可以是哪些名字。
    fn view_qualifiers<'a>(&self, snapshot: &'a Snapshot) -> Vec<&'a str> {
        vec![snapshot.schema.as_str()]
    }

    // ---- 由元数据重建的定义 ----

    /// 重建定义里没有包含的内容（CHECK 约束与分区之外）。
    fn rebuilt_missing(&self) -> &'static [&'static str] {
        &[]
    }

    /// 有自增列时，重建定义没有包含的自增参数。
    fn rebuilt_identity_missing(&self) -> Option<&'static str> {
        None
    }

    /// 生成列的定义子句；None 表示不写出生成表达式。
    fn generated_column_clause(&self, _expression: &str) -> Option<String> {
        None
    }

    /// 草稿里的 ENUM/SET 类型写法。没有 ENUM/SET 的引擎给出原因，不生成半条定义。
    fn enum_set_type_sql(&self, _draft: &EnumSetDraft, _quoting: LiteralQuoting) -> Result<String, String> {
        Err("这个引擎没有 ENUM/SET 字段类型，不能生成。".to_owned())
    }

    /// 草稿里生成列的完整子句（GENERATED ALWAYS AS ... VIRTUAL/STORED）。不支持的引擎给出原因。
    fn generated_column_sql(&self, _draft: &GeneratedColumnDraft) -> Result<String, String> {
        Err("这个引擎在这里不支持生成列，不能生成。".to_owned())
    }

    /// 重建定义里自增列的子句。
    fn rebuilt_auto_clause(&self) -> &'static str {
        ""
    }

    /// 外键没有记录目标模式时，重建定义按哪个模式限定目标表（空串表示不限定）。
    fn implied_reference_schema<'a>(&self, _table_schema: &'a str) -> &'a str {
        ""
    }

    /// 重建定义末尾的表/列注释语句。
    fn comment_statements(&self, _snapshot: &Snapshot, _qualified: &str) -> Vec<String> {
        Vec::new()
    }

    /// 结构页表头显示的表选项标签（读自快照里方言专属的表选项）。
    fn table_option_labels(&self, _snapshot: &Snapshot) -> Vec<&'static str> {
        Vec::new()
    }

    // ---- 引擎专属的库级动作（序列、枚举、域、事件、PRAGMA、附加库、维护、外键开关） ----

    /// 这个方言提供该动作时给出计划；不提供返回 None。
    fn plan_object_action(&self, _snapshot: &Snapshot, _action: &Action) -> Option<Plan> {
        None
    }

    /// 该动作属于这个方言、却被别的引擎请求时的拒绝计划；动作不属于它返回 None。
    fn refuse_object_action(&self, _snapshot: &Snapshot, _action: &Action) -> Option<Plan> {
        None
    }

    /// 管理页分区。
    fn admin_sections(&self) -> AdminSections {
        AdminSections::default()
    }

    // ---- 会话：内省与执行 ----

    /// 会话句柄属于这个方言的引擎。
    fn matches_session(&self, session: &CatalogSession) -> bool;

    /// 读表或视图的结构快照（索引/外键失败只记在快照里）。
    async fn load_snapshot(&self, session: &CatalogSession, request: &Request, table: &str) -> Result<Snapshot, String>;

    /// 改名前查新名字是否已被同一命名空间里的对象占用（被改名的表自身不算）。
    async fn name_taken(&self, session: &CatalogSession, snapshot: &Snapshot, name: &str) -> Result<bool, String>;

    /// 执行一条计数语句，取第一行第一列。
    async fn count(&self, session: &CatalogSession, sql: &str) -> Result<i64, String>;

    /// 表与列注释（只给重建定义用）。方言没有可读的注释返回 None。
    async fn load_comments(&self, _session: &CatalogSession, _schema: &str, _table: &str) -> Option<Result<Comments, String>> {
        None
    }

    /// 补上会话级状态（外键开关、版本），没有快照对象时也要读（建表、外键开关）。
    async fn read_session_state(&self, _session: &CatalogSession, _snapshot: &mut Snapshot) -> Result<(), String> {
        Ok(())
    }

    /// 读库级动作自己的状态（序列参数、枚举取值、域、事件、PRAGMA、附加库）。不提供的动作不读。
    async fn read_object_state(&self, _session: &CatalogSession, _request: &Request, _snapshot: &mut Snapshot) -> Result<(), String> {
        Ok(())
    }

    /// 维护动作完成后的结果反馈。
    async fn maintenance_note(&self, _session: &CatalogSession, _action: &Action) -> Option<String> {
        None
    }

    /// 这条已执行成功的语句把连接上的外键开关设成了 `enabled`。
    fn sets_session_foreign_keys(&self, _sql: &str, _enabled: bool) -> bool {
        false
    }
}

/// 门面：引擎的 DDL 方言；没有结构编辑的引擎返回 None。
pub fn ddl_of(engine: Engine) -> Option<&'static dyn DdlDialect> {
    adapter(engine).ddl()
}

/// 门面：引擎的类型规则；没有结构编辑的引擎返回 None。
pub fn types_of(engine: Engine) -> Option<&'static dyn TypeRules> {
    adapter(engine).types()
}

/// 门面：结构页按引擎字符串取类型规则；解析不出或没有类型规则时按通用写法。
pub fn types_named(engine: &str) -> &'static dyn TypeRules {
    registry::parse(engine).and_then(types_of).unwrap_or(&GenericTypes)
}

/// 门面：结构页按引擎字符串取外键动作。专项引擎没有外键动作；解析不出的按通用写法。
pub fn fk_actions_named(engine: &str) -> &'static [&'static str] {
    match registry::parse(engine) {
        Some(engine) => fk_actions(engine),
        None => GenericTypes.fk_actions(),
    }
}

/// 门面：引擎的外键动作；没有结构编辑的引擎为空。
pub fn fk_actions(engine: Engine) -> &'static [&'static str] {
    types_of(engine).map(|types| types.fk_actions()).unwrap_or(&[])
}

/// 门面：结构页按引擎字符串取 DDL 方言。
pub fn ddl_named(engine: &str) -> Option<&'static dyn DdlDialect> {
    registry::parse(engine).and_then(ddl_of)
}

/// 没有结构编辑的引擎的统一说明。
pub fn no_structure_editing(engine: Engine) -> String {
    format!("{} 没有结构编辑。", adapter(engine).meta().label())
}

/// 全部提供结构编辑的方言（英文句型与库级动作归属查找用）。
pub fn all_dialects() -> impl Iterator<Item = &'static dyn DdlDialect> {
    registry::ENGINES.into_iter().filter_map(ddl_of)
}

/// 库级动作：当前引擎提供就给计划，否则由该动作所属的方言给出拒绝计划。
pub fn plan_object_action(snapshot: &Snapshot, action: &Action) -> Option<Plan> {
    if let Some(plan) = ddl_of(snapshot.engine).and_then(|dialect| dialect.plan_object_action(snapshot, action)) {
        return Some(plan);
    }
    all_dialects().find_map(|dialect| dialect.refuse_object_action(snapshot, action))
}

/// 约束定义里括号中的列名清单（去掉各方言的引号）。
pub(crate) fn paren_list(text: &str) -> Option<Vec<String>> {
    let start = text.find('(')?;
    let end = text[start + 1..].find(')')? + start + 1;
    Some(
        text[start + 1..end]
            .split(',')
            .map(|part| part.trim().trim_matches('"').trim_matches('`').to_owned())
            .filter(|part| !part.is_empty())
            .collect(),
    )
}

/// 执行回执里的语句把连接上的外键开关设成了 `enabled`。
pub fn sets_session_foreign_keys(engine: Engine, step: &StepReceipt, enabled: bool) -> bool {
    ddl_of(engine).is_some_and(|dialect| dialect.sets_session_foreign_keys(&step.sql, enabled))
}
