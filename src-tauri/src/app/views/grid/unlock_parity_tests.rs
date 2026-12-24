//! 查询结果能不能编辑，不因 SELECT 后面的限定写法而改变：应用自己生成的取样语句，以及各引擎的 TOP、DISTINCT 与修饰词。
//! 期望值是改造前（52d4a46）的结论，这份测试原样放到那个版本上同样通过。

use super::session::{self, Gate, GridTarget, SharedGrid};
use crate::adapters::{first_rows_select, qualified_object, query::syntax_named, registry::ENGINES, sample_select};

/// 点“解锁编辑”之后，orders(id 主键, label) 的结果有哪些列能改；不能解锁时为 None。
pub(super) fn editable_after_unlock(engine: &str, sql: &str) -> Option<Vec<&'static str>> {
    let columns = vec![session::column_of("id", "integer", true), session::column_of("label", "text", false)];
    let schema = session::schema_from_parts(engine, "", "orders", "table", columns, vec!["id".to_owned()]).unwrap();
    let mut grid = SharedGrid::new();
    grid.target = GridTarget {
        connection_id: "demo".to_owned(),
        connection_name: "demo-uat".to_owned(),
        database: "shop".to_owned(),
        schema: String::new(),
        table: String::new(),
        engine: engine.to_owned(),
        environment: "dev".to_owned(),
    };
    let rows = vec![vec![Some("1".to_owned()), Some("first".to_owned())]];
    let token = grid.show_query_sheet(sql, vec!["id".into(), "label".into()], rows, false, Some(1));
    grid.begin_unlock(true).ok()?;
    if !grid.finish_locate(token, schema) || !grid.writable() {
        return None;
    }
    let names = ["id", "label"].into_iter().enumerate();
    Some(names.filter(|(column, _)| grid.stage_text(0, *column, Some("2".to_owned())) == Gate::Writable).map(|(_, name)| name).collect())
}

fn check(engine: &str, sql: &str, unlocks: bool) {
    let found = editable_after_unlock(engine, sql);
    println!("{engine} | {} | {found:?}", sql.replace('\n', " "));
    assert_eq!(found, unlocks.then(|| vec!["id", "label"]), "{engine}: {sql}");
}

#[test]
fn every_statement_the_app_writes_keeps_its_verdict() {
    let mut engines = 0;
    for engine in ENGINES {
        let id = engine.as_str();
        let Some(syntax) = syntax_named(id) else { continue };
        engines += 1;
        for schema in ["", "sales"] {
            for name in ["orders", "Order Items"] {
                let table = qualified_object(engine, "shop", schema, name);
                for limit in [1, 100] {
                    check(id, &sample_select(engine, &table, limit), true);
                    check(id, &first_rows_select(engine, &table, limit), true);
                }
            }
        }
        // 列目录的语句：条件里有括号，或根本不是 SELECT。
        for sql in syntax.editor_object_listing().map(str::to_owned).into_iter().chain(syntax.editor_column_listing("orders")) {
            check(id, &sql, false);
        }
    }
    assert_eq!(engines, 5, "新增的 SQL 引擎也要核对");
}

#[test]
fn limits_and_modifiers_after_select_keep_the_verdict() {
    for (engine, sql, unlocks) in [
        ("sqlserver", "SELECT TOP 100 * FROM dbo.orders;", true),
        ("sqlserver", "SELECT TOP 100 id, label FROM dbo.orders", true),
        ("sqlserver", "select top 5 o.* from dbo.orders o", true),
        ("sqlserver", "SELECT TOP 10 PERCENT [id], [label] FROM [dbo].[orders]", true),
        ("sqlserver", "SELECT TOP 2.5 PERCENT id, label FROM orders", true),
        ("sqlserver", "SELECT TOP 10 WITH TIES id, label FROM orders ORDER BY label", true),
        ("sqlserver", "SELECT TOP 10 PERCENT WITH TIES * FROM orders ORDER BY label", true),
        ("sqlserver", "SELECT DISTINCT TOP 10 id, label FROM orders", true),
        ("sqlserver", "SELECT ALL TOP 10 * FROM orders", true),
        ("sqlserver", "SELECT /* 前几行 */ TOP 10\n  id,\n  label\nFROM orders", true),
        // 括号一直按“可能是子查询”拒绝，不因认得 TOP 而放宽。
        ("sqlserver", "SELECT TOP (10) * FROM orders", false),
        ("sqlserver", "SELECT TOP (10) PERCENT WITH TIES id, label FROM orders ORDER BY label", false),
        ("sqlserver", "SELECT DISTINCT TOP (5 * 2) id, label FROM orders", false),
        ("mysql", "SELECT SQL_CALC_FOUND_ROWS id, label FROM orders LIMIT 10", true),
        ("mysql", "SELECT STRAIGHT_JOIN * FROM orders", true),
        ("mysql", "SELECT DISTINCTROW id, label FROM orders", true),
        ("mysql", "SELECT DISTINCT HIGH_PRIORITY SQL_SMALL_RESULT SQL_BUFFER_RESULT SQL_NO_CACHE id, label FROM orders", true),
        ("mysql", "SELECT ALL SQL_BIG_RESULT `id`, `label` FROM `orders`", true),
        ("mariadb", "SELECT SQL_CACHE SQL_CALC_FOUND_ROWS * FROM orders", true),
        ("mariadb", "SELECT STRAIGHT_JOIN id, label FROM orders", true),
        ("postgres", "SELECT ALL id, label FROM orders", true),
        ("postgres", "SELECT DISTINCT id, label FROM orders", true),
        ("postgres", "SELECT DISTINCT ON (label) id, label FROM orders ORDER BY label", false),
        ("sqlite", "SELECT DISTINCT id, label FROM orders", true),
        ("sqlite", "SELECT ALL * FROM orders", true),
    ] {
        check(engine, sql, unlocks);
    }
}
