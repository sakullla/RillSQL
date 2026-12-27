//! 对象树的纯规则：节点身份与对象动作规格、引擎相关的限定名、插入文本。
//! 这里不读写 GPUI，模型测试可以直接调用。

use crate::app::model::ObjectTarget;
use crate::catalog::hierarchy::{NavNode, ObjectKey};
use crate::catalog::model::Engine;

/// 节点 -> 完整对象目标。环境只用于展示，不参与身份。
pub fn target_for(node: &NavNode, environment: &str) -> Option<ObjectTarget> {
    let object = node.object()?;
    Some(ObjectTarget::new(
        object.connection_id,
        object.connection_name,
        object.database,
        object.schema,
        object.name,
        object.engine.as_str(),
        environment,
    ))
}

/// 树里某一行的对象规格；菜单动作、快速打开与工作项读同一份。
pub fn spec_for(node: &NavNode, environment: &str) -> Option<String> {
    target_for(node, environment).map(|target| target.spec())
}

/// 复制用的限定名：按引擎层级写，不带连接展示名。
pub fn qualified_name(object: &ObjectKey) -> String {
    object.qualified_name()
}

/// 按引擎层级（库或模式作容器段）与方言引号写对象名。
fn quoted(engine: Engine, database: &str, schema: &str, name: &str) -> String {
    crate::adapters::qualified_object(engine, database, schema, name)
}

/// 对象名插入文本：同一引擎的引用规则。
pub fn insert_object_text(object: &ObjectKey) -> String {
    quoted(object.engine, &object.database, &object.schema, &object.name)
}

/// 复制/插入的列名。列默认不带表前缀，插入点由用户决定。
pub fn insert_column_text(column: &str) -> String {
    column.to_owned()
}

/// 生成 SELECT 的插入文本：只写草稿，永不执行。
pub fn select_text(object: &ObjectKey) -> String {
    let name = quoted(object.engine, &object.database, &object.schema, &object.name);
    crate::adapters::sample_select(object.engine, &name, 100)
}

/// 对象树“生成 INSERT / UPDATE / DELETE 模板”的种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateKind {
    Insert,
    Update,
    Delete,
}

impl TemplateKind {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "insert" => Some(Self::Insert),
            "update" => Some(Self::Update),
            "delete" => Some(Self::Delete),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
        }
    }
}

fn quoted_column(engine: Engine, column: &str) -> String {
    crate::adapters::quote_ident(engine, column)
}

/// SQL 模板：表名与列名按引擎引用，值用 `?` 占位。只写草稿，永不执行。
/// UPDATE/DELETE 按主键写 WHERE；没有主键时留一个条件注释，不替用户猜条件。
pub fn template_text(kind: TemplateKind, object: &ObjectKey, columns: &[(String, bool)]) -> String {
    let table = quoted(object.engine, &object.database, &object.schema, &object.name);
    let names: Vec<String> = columns.iter().map(|(name, _)| quoted_column(object.engine, name)).collect();
    let keys: Vec<String> = columns
        .iter()
        .filter(|(_, primary)| *primary)
        .map(|(name, _)| quoted_column(object.engine, name))
        .collect();
    let condition = if keys.is_empty() {
        "/* condition */".to_owned()
    } else {
        keys.iter().map(|key| format!("{key} = ?")).collect::<Vec<_>>().join("\n  AND ")
    };
    match kind {
        TemplateKind::Insert => {
            let values = vec!["?"; names.len()].join(", ");
            format!("INSERT INTO {table} ({})\nVALUES ({values});", names.join(", "))
        }
        TemplateKind::Update => {
            // 主键只进 WHERE；全是主键的表仍给出全部列，模板不能没有 SET。
            let set: Vec<&String> = names
                .iter()
                .zip(columns)
                .filter(|(_, (_, primary))| !primary)
                .map(|(name, _)| name)
                .collect();
            let set: Vec<&String> = if set.is_empty() { names.iter().collect() } else { set };
            let assignments = set.iter().map(|name| format!("{name} = ?")).collect::<Vec<_>>().join(",\n    ");
            format!("UPDATE {table}\nSET {assignments}\nWHERE {condition};")
        }
        TemplateKind::Delete => format!("DELETE FROM {table}\nWHERE {condition};"),
    }
}

/// 把一段文本并入当前草稿：非空草稿之间留一个换行，不碰已有内容。
pub fn append_text(draft: &str, text: &str) -> String {
    if text.is_empty() {
        return draft.to_owned();
    }
    if draft.is_empty() {
        return text.to_owned();
    }
    if draft.ends_with(char::is_whitespace) {
        format!("{draft}{text}")
    } else {
        format!("{draft}\n{text}")
    }
}

/// 把一段文本插到草稿的字节偏移 `at` 处（越界时按末尾，落在字符中间时退到字符开头）。
/// 前后有内容时补到正好一个空行作分隔，已有的换行算数；已有文本一个字也不改。
/// 返回新草稿和插入文本末尾的字节偏移。
pub fn insert_text_at(draft: &str, at: usize, text: &str) -> (String, usize) {
    let mut at = at.min(draft.len());
    while !draft.is_char_boundary(at) {
        at -= 1;
    }
    if text.is_empty() {
        return (draft.to_owned(), at);
    }
    let (before, after) = draft.split_at(at);
    let trailing = before
        .trim_end_matches([' ', '\t', '\r'])
        .chars()
        .rev()
        .take_while(|ch| *ch == '\n')
        .count();
    let leading = after
        .trim_start_matches([' ', '\t', '\r'])
        .chars()
        .take_while(|ch| *ch == '\n')
        .count();
    let lead = if before.trim().is_empty() { 0 } else { 2usize.saturating_sub(trailing) };
    let tail = if after.trim().is_empty() { 0 } else { 2usize.saturating_sub(leading) };
    let mut out = String::with_capacity(draft.len() + text.len() + lead + tail);
    out.push_str(before);
    out.push_str(&"\n".repeat(lead));
    out.push_str(text);
    let end = out.len();
    out.push_str(&"\n".repeat(tail));
    out.push_str(after);
    (out, end)
}

/// Redis 的键浏览规格：连接|名称|库号（统一去掉 db 前缀，避免 8 与 db8 打开两个重复标签）。
pub fn redis_spec(connection_id: &str, connection_name: &str, keyspace: &str) -> String {
    let db = keyspace.trim().trim_start_matches("db");
    let db = if db.is_empty() { "0" } else { db };
    format!("{connection_id}|{connection_name}|{db}")
}

/// MongoDB 的文档浏览规格：连接|名称|库|集合。
pub fn mongo_spec(connection_id: &str, connection_name: &str, database: &str, collection: &str) -> String {
    format!("{connection_id}|{connection_name}|{database}|{collection}")
}

/// 外壳需要异步完成的一次目录读取。模型只排队，由视图负责发起。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavRequest {
    /// 整个目录或某一条连接重读。
    Refresh { connection: Option<String> },
    /// 按需读取一个对象的列与索引。
    Details(String),
    /// 按库读取一个库的 schema 清单（会话当前库以外的库展开时）。
    Database(String),
    /// 继续读取一个库/模式范围的对象。
    More(String),
    /// 一次读取一个库/模式/种类范围剩余的全部对象。
    All(String),
    /// 按关键字向已打开连接检索匹配对象（突破首屏分页与未展开库限制）。
    Search(String),
    /// 清除搜索：中止进行中的检索。
    CancelSearch,
    /// 只重读一个对象种类分组（局部失败后的重试，或“刷新此节点”）。
    Group(String),
    /// 从第一页重新读一个库/模式范围（“刷新此节点”）；展开状态保留。
    Reload(String),
    /// 读一个对象的定义（查看/复制 DDL）。
    Definition(String),
}
