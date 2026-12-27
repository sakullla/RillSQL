//! 索引命名模板（R8）：普通索引、唯一索引各一个模板，加列名之间的连接符。
//! 模板占位符：`{table}` 表名，`{columns}` 全部列名（按连接符连接），`{column1}` 第一列。
//! 生成的名字按方言的长度上限截断，截断时末尾加 `_` 和 6 位哈希，保证不同的长名字截断后仍然不同。

use serde::{Deserialize, Serialize};

pub const DEFAULT_NORMAL: &str = "idx_{table}_{columns}";
pub const DEFAULT_UNIQUE: &str = "uk_{table}_{columns}";
pub const DEFAULT_JOINER: &str = "_";
/// 方言没有声明上限时使用的保守长度（与旧版行为一致）。
pub const FALLBACK_LIMIT: usize = 60;
/// 截断后缀：`_` 加 6 位十六进制哈希。
const HASH_SUFFIX_LEN: usize = 7;

/// 存进 app-state 的命名模板。旧文件没有这一项，或缺某个字段时取默认值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct IndexNaming {
    pub normal: String,
    pub unique: String,
    pub joiner: String,
}

impl Default for IndexNaming {
    fn default() -> Self {
        Self { normal: DEFAULT_NORMAL.to_owned(), unique: DEFAULT_UNIQUE.to_owned(), joiner: DEFAULT_JOINER.to_owned() }
    }
}

impl IndexNaming {
    /// 模板留空时退回默认模板，连接符留空时允许（列名直接相连）。
    fn template(&self, unique: bool) -> &str {
        let (value, fallback) = if unique { (&self.unique, DEFAULT_UNIQUE) } else { (&self.normal, DEFAULT_NORMAL) };
        if value.trim().is_empty() { fallback } else { value.trim() }
    }

    /// 按模板生成，不截断。没有列（或列名都为空）时返回空串。
    pub fn render(&self, table: &str, unique: bool, columns: &[&str]) -> String {
        let columns: Vec<&str> = columns.iter().map(|name| name.trim()).filter(|name| !name.is_empty()).collect();
        let Some(first) = columns.first() else {
            return String::new();
        };
        let table = if table.trim().is_empty() { "table" } else { table.trim() };
        self.template(unique)
            .replace("{table}", table)
            .replace("{columns}", &columns.join(&self.joiner))
            .replace("{column1}", first)
    }

    /// 按模板生成并按上限截断。`limit` 为 None 表示不限长度。
    pub fn name(&self, table: &str, unique: bool, columns: &[&str], limit: Option<usize>) -> String {
        fit_identifier(&self.render(table, unique, columns), limit)
    }
}

/// 方言的索引名长度上限：MySQL/MariaDB 64，PostgreSQL 63，SQL Server 128，SQLite 不限；没有 DDL 方言的引擎按 FALLBACK_LIMIT。
pub fn index_name_limit(engine: &str) -> Option<usize> {
    crate::adapters::ddl::ddl_named(engine).map_or(Some(FALLBACK_LIMIT), |dialect| dialect.max_index_name_len())
}

/// 不超过上限时原样返回；超过时截到 `limit - 7` 字节（落在字符边界上），再接 `_` 和 6 位哈希。
pub fn fit_identifier(name: &str, limit: Option<usize>) -> String {
    let Some(limit) = limit else {
        return name.to_owned();
    };
    if name.len() <= limit {
        return name.to_owned();
    }
    if limit <= HASH_SUFFIX_LEN {
        return truncate_bytes(name, limit).to_owned();
    }
    let head = truncate_bytes(name, limit - HASH_SUFFIX_LEN);
    format!("{head}_{}", short_hash(name))
}

fn truncate_bytes(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// FNV-1a 32 位取低 24 位，写成 6 位十六进制。跨版本、跨平台稳定。
fn short_hash(text: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{:06x}", hash & 0x00ff_ffff)
}

/// 与当前表已有索引重名（大小写不敏感）。
pub fn collides(existing: &[String], name: &str) -> bool {
    let wanted = name.trim();
    !wanted.is_empty() && existing.iter().any(|item| item.eq_ignore_ascii_case(wanted))
}
