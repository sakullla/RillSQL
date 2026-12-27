use super::sql::gate_filter_expression;

/// 表达式闸门：未闭合、多语句、分号、写入/DDL/事务关键字和顶层 SELECT 在发送前拒绝。
#[test]
fn direct_expression_gate_refuses_statements_and_unclosed_text() {
    let refusal = |text: &str| gate_filter_expression("postgres", text).unwrap_err();
    assert_eq!(refusal("name = 'oops").key, "grid.filter.sqlUnclosed");
    assert_eq!(refusal("id > 1 /* 没关上").key, "grid.filter.sqlUnclosed");
    assert_eq!(refusal("id > (1").key, "grid.filter.sqlUnbalanced");
    assert_eq!(refusal("id > 1)").key, "grid.filter.sqlUnbalanced");
    assert_eq!(refusal("id > 1;").key, "grid.filter.sqlSemicolon");
    assert_eq!(refusal("id = 1; DELETE FROM customers").key, "grid.filter.sqlSemicolon");
    assert_eq!(refusal("SELECT * FROM customers").key, "grid.filter.sqlSelect");
    assert_eq!(refusal("insert into customers values (1)").key, "grid.filter.sqlWrite");
    assert_eq!(refusal("id = 1 AND (SELECT 1 FROM t WHERE DELETE)").key, "grid.filter.sqlWrite");
    assert_eq!(refusal("id = 1 UNION DROP TABLE customers").key, "grid.filter.sqlWrite");
    assert_eq!(refusal("BEGIN").key, "grid.filter.sqlWrite");
    assert_eq!(refusal("id > 1 COMMIT").key, "grid.filter.sqlWrite");
    // \d 这类客户端指令不是条件。
    assert_eq!(refusal("\\d customers").key, "grid.filter.sqlRefused");
    // 用 GO 或结束符分开的两段同样是多条语句，一律拒绝。
    assert_eq!(gate_filter_expression("sqlserver", "id > 1\nGO\nid > 2").unwrap_err().key, "grid.filter.sqlMulti");
    assert_eq!(gate_filter_expression("postgres", "id > 1;\nid > 2").unwrap_err().key, "grid.filter.sqlSemicolon");
}
