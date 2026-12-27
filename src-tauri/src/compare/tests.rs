use std::collections::BTreeMap;
use super::data::diff_data;
use super::model::{
Category, ColumnShape, DataColumn, DataInput, DataKey, DataTable, Engine, ForeignKeyShape, IndexShape, Kind, ObjectDef, Side, TableShape,
};
use super::structure::{diff_structure, table_data_keys};
use crate::grid::{insert_sql, Cell, Column, TableSchema};

fn column(name: &str, type_name: &str, nullable: bool, primary: bool) -> ColumnShape {
    ColumnShape { name: name.to_owned(), type_name: type_name.to_owned(), nullable, default_sql: String::new(), primary, default_constraint: String::new() }
}

fn shape(columns: Vec<ColumnShape>, indexes: Vec<IndexShape>) -> TableShape {
    TableShape { columns, indexes, foreign_keys: Vec::new(), indexes_read: true, foreign_keys_read: true }
}

fn orders(type_name: &str) -> ObjectDef {
    ObjectDef::table("orders", shape(vec![column("id", "integer", false, true), column("note", type_name, true, false)], Vec::new()))
}

fn index(name: &str, unique: bool, columns: &[(&str, bool)]) -> IndexShape {
    IndexShape {
        name: name.to_owned(),
        unique,
        columns: columns.iter().map(|(name, descending)| ((*name).to_owned(), *descending)).collect(),
        protected: false,
        reason: String::new(),
        partial: false,
        expression: false,
        sql: String::new(),
    }
}

fn row(pairs: &[(&str, Option<&str>)]) -> BTreeMap<String, Cell> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), match value { Some(text) => Cell::Text((*text).to_owned()), None => Cell::Null }))
        .collect()
}

fn data_table(name: &str, columns: Vec<DataColumn>, keys: Vec<DataKey>, baseline: Vec<BTreeMap<String, Cell>>, target: Vec<BTreeMap<String, Cell>>) -> DataTable {
    DataTable { name: name.to_owned(), qualify: String::new(), columns, keys, keys_unknown: false, chosen_key: None, baseline, target, read_error: None, only_side: None }
}

fn orders_columns() -> Vec<DataColumn> {
    vec![
        DataColumn { name: "id".to_owned(), type_name: "integer".to_owned(), nullable: false },
        DataColumn { name: "note".to_owned(), type_name: "text".to_owned(), nullable: true },
    ]
}

fn primary() -> Vec<DataKey> {
    vec![DataKey { name: "orders_pkey".to_owned(), columns: vec!["id".to_owned()], primary: true }]
}

fn foreign_key(name: &str, column: &str, ref_table: &str) -> ForeignKeyShape {
    ForeignKeyShape {
        name: name.to_owned(),
        columns: vec![column.to_owned()],
        ref_schema: String::new(),
        ref_table: ref_table.to_owned(),
        ref_columns: vec!["id".to_owned()],
        on_delete: String::new(),
        on_update: String::new(),
    }
}

fn table_with_fk(name: &str, key: ForeignKeyShape) -> ObjectDef {
    let mut object = ObjectDef::table(name, shape(vec![column("id", "integer", false, true), column(&key.columns[0], "integer", true, false)], vec![]));
    object.table.as_mut().unwrap().foreign_keys.push(key);
    object
}

fn at(script: &str, needle: &str) -> usize {
    script.find(needle).unwrap_or_else(|| panic!("missing {needle} in {script}"))
}

#[test]
fn foreign_key_and_view_order_preserves_dependencies() {
    {
        let notes = ObjectDef::table("notes", shape(vec![column("id", "integer", false, true)], vec![]));
        let tickets = table_with_fk("tickets", foreign_key("tickets_note", "note_id", "notes"));
        let view = ObjectDef::defined(Kind::View, "v_notes", "CREATE VIEW v_notes AS SELECT id FROM notes");
        let cases = [
            ("postgres", "app", "public", "DROP VIEW public.v_notes", "DROP TABLE public.tickets", "DROP TABLE public.notes", "DROP CONSTRAINT tickets_note"),
            ("mysql", "app", "", "DROP VIEW app.v_notes", "DROP TABLE app.tickets", "DROP TABLE app.notes", "DROP FOREIGN KEY tickets_note"),
            ("sqlite", "main", "", "DROP VIEW v_notes", "DROP TABLE tickets", "DROP TABLE notes", ""),
        ];
        for (engine, database, schema, drop_view, drop_child, drop_parent, drop_fk) in cases {
            let report = diff_structure(
                &Side::ready(engine, database, schema, vec![]),
                &Side::ready(engine, database, schema, vec![notes.clone(), tickets.clone(), view.clone()]),
            );
            let script = &report.script;
            assert!(at(script, drop_view) < at(script, drop_parent), "{engine}\n{script}");
            assert!(at(script, drop_child) < at(script, drop_parent), "{engine}\n{script}");
            if drop_fk.is_empty() {
                assert!(!script.to_ascii_uppercase().contains("DROP CONSTRAINT"), "{script}");
            } else {
                assert!(at(script, drop_fk) < at(script, drop_parent), "{engine}\n{script}");
                assert!(at(script, drop_fk) < at(script, drop_child), "{engine}\n{script}");
            }
        }
    }
    {
        let users = ObjectDef::table("users", shape(vec![column("id", "integer", false, true)], vec![]));
        let orders = table_with_fk("orders", foreign_key("orders_user", "user_id", "users"));
        let cases = [
            ("postgres", "public", "CREATE TABLE public.orders", "CREATE TABLE public.users"),
            ("mysql", "", "CREATE TABLE app.orders", "CREATE TABLE app.users"),
            ("mariadb", "", "CREATE TABLE app.orders", "CREATE TABLE app.users"),
        ];
        for (engine, schema, create_orders, create_users) in cases {
            let report = diff_structure(
                &Side::ready(engine, "app", schema, vec![users.clone(), orders.clone()]),
                &Side::ready(engine, "app", schema, vec![]),
            );
            let script = &report.script;
            let orders_at = at(script, create_orders);
            let body_end = orders_at + script[orders_at..].find(';').unwrap_or_else(|| panic!("{engine} {script}"));
            assert!(!script[orders_at..=body_end].contains("FOREIGN KEY"), "{engine}\n{script}");
            let fk_at = at(script, "FOREIGN KEY");
            assert!(orders_at < fk_at && at(script, create_users) < fk_at, "{engine}\n{script}");
            assert!(script.contains("ALTER TABLE"), "{engine}\n{script}");
        }
    }
    {
        let users = table_with_fk("users", foreign_key("users_order", "order_id", "orders"));
        let orders = table_with_fk("orders", foreign_key("orders_user", "user_id", "users"));
        let created = diff_structure(&Side::ready("postgres", "app", "public", vec![users.clone(), orders.clone()]), &Side::ready("postgres", "app", "public", vec![]));
        let script = &created.script;
        for marker in ["CREATE TABLE public.orders", "CREATE TABLE public.users"] {
            let start = at(script, marker);
            let end = start + script[start..].find(';').expect("statement");
            assert!(!script[start..=end].contains("FOREIGN KEY"), "{script}");
            assert!(start < at(script, "CONSTRAINT orders_user"), "{script}");
            assert!(start < at(script, "CONSTRAINT users_order"), "{script}");
        }
        let dropped = diff_structure(&Side::ready("postgres", "app", "public", vec![]), &Side::ready("postgres", "app", "public", vec![users, orders]));
        let script = &dropped.script;
        let first_drop = at(script, "DROP TABLE");
        assert!(at(script, "DROP CONSTRAINT orders_user") < first_drop, "{script}");
        assert!(at(script, "DROP CONSTRAINT users_order") < first_drop, "{script}");
    }
}

#[test]
fn incomplete_catalog_never_generates_destructive_diff() {
    {
        let mut baseline = Side::ready(
            "postgres",
            "app",
            "public",
            vec![ObjectDef::table(
                "orders",
                shape(vec![column("id", "integer", false, true), column("note", "text", true, false)], vec![index("orders_note", false, &[("note", false)])]),
            )],
        );
        baseline.category_errors.push((Category::Index, "permission denied".to_owned()));
        let target = Side::ready("postgres", "app", "public", vec![orders("varchar(20)")]);
        let report = diff_structure(&baseline, &target);
        assert!(report.changed.iter().any(|item| item.kind == "表" && item.name == "orders"));
        assert!(report.incomplete);
        assert!(report.script.contains("不完整"));
        assert!(report.script.contains("索引读取失败"));
        let upper = report.script.to_ascii_uppercase();
        assert!(!upper.contains("CREATE INDEX"));
        assert!(!upper.contains("DROP INDEX"));
        assert!(upper.contains("ALTER TABLE"));
    }
    {
        let baseline = Side::ready("postgres", "app", "public", vec![orders("integer")]);
        let mut target = Side::ready("postgres", "app", "public", vec![]);
        target.cancelled = true;
        target.listing_complete = false;
        let report = diff_structure(&baseline, &target);
        assert!(report.only_baseline.iter().any(|item| item.name == "orders"));
        assert!(report.incomplete);
        assert!(report.script.contains("不完整"));
        assert!(!report.script.contains("没有结构差异"));
        assert!(!report.script.to_ascii_uppercase().contains("CREATE"));
        assert!(!report.script.to_ascii_uppercase().contains("DROP"));
    }
}

#[test]
fn data_diff_needs_verified_keys_and_safe_literals() {
    {
        let table = data_table(
            "orders",
            orders_columns(),
            primary(),
            vec![row(&[("id", Some("1")), ("note", Some("a"))]), row(&[("id", Some("3")), ("note", None)]), row(&[("id", Some("4")), ("note", None)])],
            vec![row(&[("id", Some("1")), ("note", Some("b"))]), row(&[("id", Some("2")), ("note", Some("x"))]), row(&[("id", Some("4")), ("note", Some(""))])],
        );
        let report = diff_data(&DataInput { baseline_engine: "sqlite".to_owned(), target_engine: "sqlite".to_owned(), tables: vec![table], cancelled: false });
        assert!(report.refused.is_none());
        assert!(report.script.contains("INSERT"));
        assert!(report.script.contains("DELETE"));
        assert!(report.script.contains("UPDATE"));
        assert!(report.script.contains("NULL"));
        assert!(report.diffs.iter().any(|item| item.action == "update" && item.key == "4"));
        let schema = TableSchema {
            engine: crate::grid::Engine::Sqlite,
            schema: String::new(),
            name: "orders".to_owned(),
            kind: "table",
            columns: vec![
                Column { name: "id".to_owned(), type_name: "integer".to_owned(), nullable: false, primary: true, unique: false, auto: false, ..Default::default() },
                Column { name: "note".to_owned(), type_name: "text".to_owned(), nullable: true, primary: false, unique: false, auto: false, ..Default::default() },
            ],
            key: vec!["id".to_owned()],
        };
        let expected = insert_sql(&schema, &[("id".to_owned(), Cell::Text("3".to_owned())), ("note".to_owned(), Cell::Null)]);
        assert!(report.script.contains(&expected));
        assert!(report.script.contains("生成时没有执行"));
    }
    {
        let table = data_table("notes", vec![DataColumn { name: "label".to_owned(), type_name: "text".to_owned(), nullable: true }], Vec::new(), vec![row(&[("label", Some("a"))])], Vec::new());
        let report = diff_data(&DataInput { baseline_engine: "sqlite".to_owned(), target_engine: "sqlite".to_owned(), tables: vec![table], cancelled: false });
        assert!(report.script.contains("无法对应行"));
        assert!(!report.script.to_ascii_uppercase().contains("INSERT"));
        assert!(!report.script.to_ascii_uppercase().contains("DELETE"));
    }
    {
        let table = data_table(
            "geo",
            vec![DataColumn { name: "id".to_owned(), type_name: "integer".to_owned(), nullable: false }, DataColumn { name: "g".to_owned(), type_name: "geometry".to_owned(), nullable: true }],
            vec![DataKey { name: "PRIMARY".to_owned(), columns: vec!["id".to_owned()], primary: true }],
            vec![row(&[("id", Some("1")), ("g", Some("POINT(1 2)"))])],
            Vec::new(),
        );
        let report = diff_data(&DataInput { baseline_engine: "postgres".to_owned(), target_engine: "postgres".to_owned(), tables: vec![table], cancelled: false });
        assert!(report.diffs.iter().any(|item| item.action == "rejected" && item.key == "1"));
        assert!(report.script.contains("未能生成语句"));
        assert!(!report.script.to_ascii_uppercase().contains("INSERT"));
        assert!(!report.script.contains("POINT(1 2)"));
    }
}

fn pk_index(columns: &[(&str, bool)]) -> IndexShape {
    let mut index = index("orders_pkey", true, columns);
    index.reason = "由主键约束维护".to_owned();
    index
}

#[test]
fn sqlite_rebuild_requires_complete_foreign_key_metadata() {
    {
        let columns = vec![column("id", "integer", false, true), column("customer_id", "integer", true, false)];
        let mut with_fk = shape(columns.clone(), vec![pk_index(&[("id", false)])]);
        with_fk.foreign_keys.push(ForeignKeyShape {
            name: "orders_customer".to_owned(),
            columns: vec!["customer_id".to_owned()],
            ref_schema: String::new(),
            ref_table: "customers".to_owned(),
            ref_columns: vec!["id".to_owned()],
            on_delete: String::new(),
            on_update: String::new(),
        });
        let without_fk = shape(columns, vec![pk_index(&[("id", false)])]);
        let report = diff_structure(
            &Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", with_fk)]),
            &Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", without_fk)]),
        );
        assert!(report.changed.iter().any(|item| item.kind == "外键"));
        assert!(report.script.contains("CREATE TABLE"));
        assert!(report.script.contains("FOREIGN KEY"));
        assert!(report.script.contains("orders_customer"));
        assert!(!report.script.contains("没有结构差异"));
    }
    {
        let columns = |note: &str| vec![column("id", "integer", false, true), column("customer_id", "integer", true, false), column("note", note, true, false)];
        let mut baseline = shape(columns("text"), vec![pk_index(&[("id", false)])]);
        baseline.foreign_keys.push(customer_fk());
        let mut target = shape(columns("varchar(20)"), vec![pk_index(&[("id", false)])]);
        target.foreign_keys.push(customer_fk());
        let kept = diff_structure(
            &Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", baseline.clone())]),
            &Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", target.clone())]),
        );
        assert!(kept.script.contains("DROP TABLE"));
        assert!(kept.script.contains("FOREIGN KEY"));
        assert!(kept.script.contains("orders_customer"));

        baseline.foreign_keys_read = false;
        target.foreign_keys_read = false;
        let mut unread = Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", baseline.clone())]);
        unread.category_errors.push((Category::ForeignKey, "fk denied".to_owned()));
        let withheld = diff_structure(&unread, &Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", target.clone())]));
        assert!(withheld.changed.iter().any(|item| item.kind == "表" && item.name == "orders"));
        assert!(withheld.incomplete);
        assert!(withheld.script.contains("不完整"));
        assert!(withheld.script.contains("外键没有读全"));
        let upper = withheld.script.to_ascii_uppercase();
        assert!(!upper.contains("DROP TABLE"));
        assert!(!upper.contains("CREATE TABLE"));
        assert!(!upper.contains("FOREIGN KEY"));
        assert!(!withheld.script.contains("没有结构差异"));

        let mut blocked = Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", {
            let mut known = baseline.clone();
            known.foreign_keys_read = true;
            known
        })]);
        blocked.category_errors.push((Category::ForeignKey, "fk denied".to_owned()));
        let mut blocked_target = target.clone();
        blocked_target.foreign_keys_read = true;
        let category_blocked = diff_structure(&blocked, &Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", blocked_target)]));
        assert!(category_blocked.changed.iter().any(|item| item.kind == "表"));
        assert!(category_blocked.incomplete);
        assert!(!category_blocked.script.to_ascii_uppercase().contains("DROP TABLE"));
        assert!(!category_blocked.script.to_ascii_uppercase().contains("FOREIGN KEY"));
    }
}

fn customer_fk() -> ForeignKeyShape {
    ForeignKeyShape {
        name: "orders_customer".to_owned(),
        columns: vec!["customer_id".to_owned()],
        ref_schema: String::new(),
        ref_table: "customers".to_owned(),
        ref_columns: vec!["id".to_owned()],
        on_delete: String::new(),
        on_update: String::new(),
    }
}

#[test]
fn missing_key_metadata_never_implies_dropped_data() {
    {
        let mut unread = shape(vec![column("id", "integer", false, false), column("note", "text", true, false)], Vec::new());
        unread.indexes_read = false;
        assert!(table_data_keys(Engine::Postgres, Some(&unread), Some(&unread)).is_err());
        assert!(table_data_keys(Engine::Mysql, Some(&unread), Some(&unread)).is_err());
        let known = shape(vec![column("id", "integer", false, true)], vec![pk_index(&[("id", false)])]);
        assert!(table_data_keys(Engine::Postgres, Some(&known), Some(&unread)).is_err());

        let mut sqlite_unread = shape(vec![column("id", "integer", false, true), column("note", "text", true, false)], Vec::new());
        sqlite_unread.indexes_read = false;
        let sqlite_keys = table_data_keys(Engine::Sqlite, Some(&sqlite_unread), Some(&sqlite_unread)).expect("sqlite primary key comes from columns");
        assert!(sqlite_keys.iter().any(|key| key.primary && key.columns == ["id".to_owned()]));

        let mut table = data_table("orders", orders_columns(), Vec::new(), vec![row(&[("id", Some("1")), ("note", Some("a"))])], Vec::new());
        table.keys_unknown = true;
        let report = diff_data(&DataInput { baseline_engine: "postgres".to_owned(), target_engine: "postgres".to_owned(), tables: vec![table], cancelled: false });
        assert!(report.script.contains("索引或主键没有读到"));
        assert!(!report.script.contains("没有主键或唯一键"));
        assert!(!report.script.contains("没有数据差异"));
        assert!(!report.script.to_ascii_uppercase().contains("INSERT"));
        assert!(!report.script.to_ascii_uppercase().contains("UPDATE"));
        assert!(!report.script.to_ascii_uppercase().contains("DELETE"));

        let mut left = Side::ready("postgres", "app", "public", vec![ObjectDef::table("orders", unread.clone())]);
        left.category_errors.push((Category::Index, "permission denied".to_owned()));
        let listed = diff_structure(&left, &Side::ready("postgres", "app", "public", vec![ObjectDef::table("orders", unread)]));
        let choice = listed.tables.iter().find(|item| item.name == "orders").expect("orders");
        assert!(choice.keys.is_empty());
        assert!(!choice.needs_key_choice);

        let sqlite_report = diff_structure(
            &Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", sqlite_unread.clone())]),
            &Side::ready("sqlite", "main", "", vec![ObjectDef::table("orders", sqlite_unread.clone())]),
        );
        let sqlite_choice = sqlite_report.tables.iter().find(|item| item.name == "orders").expect("orders");
        assert!(sqlite_choice.keys.iter().any(|key| key.primary));
        assert!(!sqlite_choice.needs_key_choice);

        let mut sqlite_no_pk = shape(vec![column("code", "text", false, false)], vec![index("code_key", true, &[("code", false)])]);
        sqlite_no_pk.indexes_read = false;
        assert!(table_data_keys(Engine::Sqlite, Some(&sqlite_no_pk), Some(&sqlite_no_pk)).is_err());
        assert!(table_data_keys(Engine::Sqlite, Some(&sqlite_unread), Some(&sqlite_no_pk)).is_err());
        let mut pg_column_flag = shape(vec![column("id", "integer", false, true)], Vec::new());
        pg_column_flag.indexes_read = false;
        assert!(table_data_keys(Engine::Postgres, Some(&pg_column_flag), Some(&pg_column_flag)).is_err());
        let readable_unique = shape(vec![column("code", "text", false, false)], vec![index("code_key", true, &[("code", false)])]);
        let unique_keys = table_data_keys(Engine::Sqlite, Some(&readable_unique), Some(&readable_unique)).expect("unique key was read");
        assert!(unique_keys.iter().any(|key| !key.primary && key.columns == ["code".to_owned()]));

        let codes = diff_structure(
            &Side::ready("sqlite", "main", "", vec![ObjectDef::table("codes", sqlite_no_pk.clone())]),
            &Side::ready("sqlite", "main", "", vec![ObjectDef::table("codes", sqlite_no_pk)]),
        );
        let codes_choice = codes.tables.iter().find(|item| item.name == "codes").expect("codes");
        assert!(codes_choice.keys.is_empty());
        assert!(!codes_choice.needs_key_choice);
    }
    {
        let missing_on_baseline = data_table(
            "orders",
            orders_columns(),
            primary(),
            vec![row(&[("note", Some("a"))])],
            vec![row(&[("id", Some("2")), ("note", Some("x"))])],
        );
        let dropped = diff_data(&DataInput { baseline_engine: "postgres".to_owned(), target_engine: "postgres".to_owned(), tables: vec![missing_on_baseline], cancelled: false });
        assert!(dropped.script.contains("键列"));
        assert!(dropped.script.contains("无法对应"));
        assert!(!dropped.script.contains("没有数据差异"));
        let upper = dropped.script.to_ascii_uppercase();
        assert!(!upper.contains("INSERT"));
        assert!(!upper.contains("UPDATE"));
        assert!(!upper.contains("DELETE"));

        let empty_target = data_table("orders", orders_columns(), primary(), vec![row(&[("note", Some("a"))])], Vec::new());
        let quiet = diff_data(&DataInput { baseline_engine: "postgres".to_owned(), target_engine: "postgres".to_owned(), tables: vec![empty_target], cancelled: false });
        assert!(quiet.script.contains("键列"));
        assert!(!quiet.script.contains("没有数据差异"));
        assert!(!quiet.script.to_ascii_uppercase().contains("INSERT"));

        let mut noted = data_table("orders", orders_columns(), primary(), vec![row(&[("note", Some("a"))])], vec![row(&[("id", Some("2")), ("note", Some("x"))])]);
        noted.read_error = Some("page failed".to_owned());
        let kept = diff_data(&DataInput { baseline_engine: "postgres".to_owned(), target_engine: "postgres".to_owned(), tables: vec![noted], cancelled: false });
        assert!(kept.script.contains("读取失败"));
        assert!(kept.script.contains("page failed"));
        assert!(kept.script.contains("键列"));
        assert!(!kept.script.to_ascii_uppercase().contains("DELETE"));
        assert!(!kept.script.contains("没有数据差异"));
    }
}
