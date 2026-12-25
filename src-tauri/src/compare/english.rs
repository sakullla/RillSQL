//! 对比报告里给人看的文字（对象种类、差异说明、跳过与不完整的原因）的英文版。
//!
//! 报告由对比层按中文生成，还要拿来核对和拼脚本，所以不在生成端分语言；英文界面在显示时按这张表换。
//! 句型写法与 `ddl/english.rs` 相同，由它统一查找；查不到的原样返回（数据库原文不翻译）。

/// (中文句型, 英文句型)。同一前缀里更具体的句型排在前面。
pub const MESSAGES_EN: &[(&str, &str)] = &[
    // 对象种类
    ("表", "Table"),
    ("视图", "View"),
    ("函数", "Function"),
    ("过程", "Procedure"),
    ("触发器", "Trigger"),
    ("序列", "Sequence"),
    ("枚举", "Enum"),
    ("域", "Domain"),
    ("索引", "Index"),
    ("外键", "Foreign key"),
    ("主键", "Primary key"),
    ("列", "Column"),
    // 单个对象的差异
    ("仅基准拥有，属于表 {}", "Only in the baseline, on table {0}"),
    ("仅对照拥有，属于表 {}", "Only in the target, on table {0}"),
    ("仅基准拥有：{}", "Only in the baseline: {0}"),
    ("仅对照拥有：{}", "Only in the target: {0}"),
    ("仅基准拥有", "Only in the baseline"),
    ("仅对照拥有", "Only in the target"),
    ("相同", "Identical"),
    ("定义文本不同", "The definition text differs"),
    ("列的名称、类型、可否为空或默认值不同", "Column names, types, nullability or defaults differ"),
    ("主键不同", "The primary key differs"),
    ("外键不同", "The foreign key differs"),
    ("表 {} 的唯一性、列顺序或定义文本不同", "On table {0}: uniqueness, column order or definition differs"),
    ("类型 {} → {}", "Type {0} → {1}"),
    ("可为空 → 不可为空", "Nullable → not null"),
    ("不可为空 → 可为空", "Not null → nullable"),
    ("默认值 无 → {}", "Default none → {0}"),
    ("默认值 {} → 无", "Default {0} → none"),
    ("默认值 {} → {}", "Default {0} → {1}"),
    ("基准属于主键", "Part of the primary key in the baseline"),
    ("对照属于主键", "Part of the primary key in the target"),
    ("没有结构差异。", "No structure differences."),
    // 范围与不完整
    (
        "基准表 {} 与对照表 {} 按同一张表比较，同步 SQL 针对对照表 {}。",
        "Baseline table {0} and target table {1} are compared as the same table; the sync SQL applies to target table {2}.",
    ),
    (
        "基准表 {} 与对照表 {} 按键对应行，同步 SQL 针对对照表 {}。",
        "Rows of baseline table {0} and target table {1} are matched by key; the sync SQL applies to target table {2}.",
    ),
    ("没有读到这对表的结构，只做结构对比。", "The structure of these two tables was not read, so only their structure is compared."),
    (
        "表 {} 没有主键或唯一键，无法按键对应两侧的行，只做结构对比。",
        "Table {0} has no primary or unique key, so rows can't be matched; only its structure is compared.",
    ),
    ("基准的对象名单没有读完，没有找到表 {}，不生成脚本。", "The baseline object list was not fully read and table {0} was not found, so no script was generated."),
    ("对照的对象名单没有读完，没有找到表 {}，不生成脚本。", "The target object list was not fully read and table {0} was not found, so no script was generated."),
    ("基准里没有表 {}，不生成脚本。", "The baseline has no table {0}, so no script was generated."),
    ("对照里没有表 {}，不生成脚本。", "The target has no table {0}, so no script was generated."),
    ("对比已取消，未完成的结果不是完整脚本。", "The comparison was cancelled; the unfinished result is not a complete script."),
    ("对比已取消", "The comparison was cancelled"),
    ("对象名单没有读完，脚本不含创建或删除。", "The object list was not fully read, so the script contains no create or drop."),
    ("有一侧还没有打开，不生成脚本。", "One side is not open, so no script was generated."),
    ("表 {} 的外键没有读全，不生成会丢掉外键的重建。", "The foreign keys of table {0} were not fully read, so no rebuild that could lose them was generated."),
    ("没有读到表结构", "The table structure was not read"),
    ("没有读到视图定义", "The view definition was not read"),
    // 数据
    ("没有选择要对比的表，不生成脚本。", "No table was selected, so no script was generated."),
    ("表 {} 只在基准，这是结构差异，不编造行。", "Table {0} is only in the baseline. That is a structure difference, so no rows are made up."),
    ("表 {} 只在对照，这是结构差异，不编造行。", "Table {0} is only in the target. That is a structure difference, so no rows are made up."),
    ("只在基准有 {l}", "only the baseline has {0}"),
    ("只在对照有 {l}", "only the target has {0}"),
    ("只在基准", "Only in the baseline"),
    ("只在对照", "Only in the target"),
    ("表 {} 读取失败：{p}", "Table {0} could not be read: {1}"),
    ("表 {} 的索引或主键没有读到，不生成行变更。", "The indexes or primary key of table {0} were not read, so no row changes were generated."),
    ("索引或主键没有读到", "The indexes or primary key were not read"),
    ("表 {} 使用唯一键 {}。", "Table {0} is matched by unique key {1}."),
    ("表 {} 没有主键或唯一键，无法对应行，不生成行变更。", "Table {0} has no primary or unique key, so rows can't be matched and no row changes were generated."),
    ("没有主键或唯一键，无法按键对应两侧的行", "No primary or unique key, so rows can't be matched"),
    ("表 {} 有多个唯一键，选定前不生成行变更。", "Table {0} has several unique keys; no row changes are generated until one is chosen."),
    ("有多个唯一键，尚未选定用哪一个对应行", "Several unique keys; none has been chosen to match rows"),
    (
        "表 {} 的键列没有同时出现在两侧行中，无法对应行，不生成行变更。",
        "The key columns of table {0} are not present on both sides, so rows can't be matched and no row changes were generated.",
    ),
    ("键列没有同时出现在两侧行中", "The key columns are not present on both sides"),
    ("表 {} 有重复键，这些键不生成语句。", "Table {0} has duplicate keys; no statements were generated for them."),
    ("表 {} 的列集合不同：{p}。不为这些列生成赋值。", "Table {0} has different columns: {1}. No assignments are generated for them."),
    ("表 {} 键 {} 未能生成语句：{p}", "No statement for key {1} of table {0}: {2}"),
    ("键相同，其他值不同", "Same key, other values differ"),
    // 两侧的读取失败
    ("基准连接还没有打开", "The baseline connection is not open"),
    ("对照连接还没有打开", "The target connection is not open"),
    ("这一侧还没有打开", "This side is not open"),
    ("需要数据库名", "A database name is required"),
    ("引擎不一致", "The engines are different"),
    ("会话类型和目标引擎不一致", "The session type doesn't match the target engine"),
    ("不支持的数据库 {}", "Unsupported database {0}"),
    ("{} 缺少 schema 查询", "{0} has no schema query"),
    (
        "对比读取超过 {} 秒没有完成（查询超时设置），已停止。可以重试，或在设置里调大查询超时。",
        "The comparison didn't finish reading within {0} s (query timeout) and was stopped. Try again, or raise the query timeout in Settings.",
    ),
    ("{p} 不生成脚本。", "{0} (no script was generated)"),
    ("读取失败：{p}", "Read failed: {0}"),
    ("{} {} 没有读全：{p}", "{0} {1} was not fully read: {2}"),
];

/// 按界面语言给出报告里的一段文字；用分号连起来的几条逐条换。
pub fn localize(text: &str, locale: crate::i18n::Locale) -> String {
    if locale == crate::i18n::Locale::ZhCn || !text.contains('；') {
        return crate::ddl::english::localize(text, locale);
    }
    // 先拆再换：整段去套单条句型会把后面几条吞进第一条的可变部分。
    let parts: Vec<String> = text.split('；').map(|part| crate::ddl::english::localize(part, locale)).collect();
    if parts.iter().any(|part| crate::ddl::english::has_cjk(part)) { text.to_owned() } else { parts.join("; ") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Locale;

    #[test]
    fn report_text_reads_in_the_interface_language() {
        for (zh, en) in [
            ("表", "Table"),
            ("外键", "Foreign key"),
            ("仅基准拥有", "Only in the baseline"),
            ("仅对照拥有，属于表 orders", "Only in the target, on table orders"),
            ("类型 int → bigint；可为空 → 不可为空；默认值 无 → 0", "Type int → bigint; Nullable → not null; Default none → 0"),
            ("表 customers 的列集合不同：只在基准有 tier。不为这些列生成赋值。", "Table customers has different columns: only the baseline has tier. No assignments are generated for them."),
            ("基准连接还没有打开 不生成脚本。", "The baseline connection is not open (no script was generated)"),
        ] {
            assert_eq!(localize(zh, Locale::En), en);
            assert_eq!(localize(zh, Locale::ZhCn), zh);
        }
        assert_eq!(localize("relation \"orders\" does not exist", Locale::En), "relation \"orders\" does not exist", "数据库原文不动");
    }

    /// 占位数目两边一致，英文里不残留中文。
    #[test]
    fn every_pattern_has_a_complete_english_form() {
        for (zh, en) in MESSAGES_EN {
            assert!(!crate::ddl::english::has_cjk(en), "{en}");
            let slots = zh.matches("{}").count() + zh.matches("{l}").count() + zh.matches("{p}").count();
            for slot in 0..slots {
                assert!(en.contains(&format!("{{{slot}}}")), "{zh} -> {en}");
            }
        }
    }
}
