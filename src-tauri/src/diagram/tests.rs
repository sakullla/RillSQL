use crate::diagram::assemble::assemble_diagram;
use crate::adapters::mysql::diagram::empty_mysql_database;
use crate::adapters::postgres::diagram::{empty_postgres_schema, other_postgres_database};
use crate::adapters::sqlserver::diagram::empty_sqlserver_schema;
use crate::diagram::model::{OutgoingKey, RangeScope, TableAttempt};
fn key(name: &str, columns: &[&str], ref_schema: &str, ref_table: &str, ref_columns: &[&str]) -> OutgoingKey {
    OutgoingKey {
        name: name.to_owned(),
        columns: columns.iter().map(|item| (*item).to_owned()).collect(),
        ref_schema: ref_schema.to_owned(),
        ref_table: ref_table.to_owned(),
        ref_columns: ref_columns.iter().map(|item| (*item).to_owned()).collect(),
    }
}

fn ready(name: &str, columns: &[&str], keys: Vec<OutgoingKey>) -> TableAttempt {
    TableAttempt {
        name: name.to_owned(),
        columns: Ok(columns.iter().map(|item| (*item).to_owned()).collect()),
        foreign_keys: Ok(keys),
    }
}

fn failed(name: &str, reason: &str) -> TableAttempt {
    TableAttempt {
        name: name.to_owned(),
        columns: Err(reason.to_owned()),
        foreign_keys: Ok(Vec::new()),
    }
}

#[test]
fn diagram_respects_scope_and_partial_catalog() {
    {
        let scope = RangeScope {
            database: "bookstore".to_owned(),
            schema: "public".to_owned(),
            fold_names: false,
        };
        let diagram = assemble_diagram(
            &scope,
            vec![
                ready("orders", &["id", "customer_id"], vec![key("orders_customer_fkey", &["customer_id"], "public", "customers", &["id"])]),
                ready("customers", &["id", "name"], Vec::new()),
                ready("notes", &["id", "body"], Vec::new()),
            ],
        );
        assert!(diagram.notice.is_none());
        assert_eq!(
            diagram.tables.iter().map(|table| table.name.as_str()).collect::<Vec<_>>(),
            vec!["customers", "notes", "orders"]
        );
        assert_eq!(diagram.tables.iter().find(|table| table.name == "customers").unwrap().columns, vec!["id", "name"]);
        assert!(diagram.tables.iter().all(|table| table.name != "v_orders"));
        assert_eq!(diagram.edges.len(), 1);
        assert_eq!(diagram.edges[0].from_table, "orders");
        assert_eq!(diagram.edges[0].from_columns, vec!["customer_id"]);
        assert_eq!(diagram.edges[0].to_table, "customers");
        assert_eq!(diagram.edges[0].to_columns, vec!["id"]);
        assert!(diagram.omitted.is_empty());
    }
    {
        let scope = RangeScope {
            database: "bookstore".to_owned(),
            schema: "public".to_owned(),
            fold_names: false,
        };
        let diagram = assemble_diagram(
            &scope,
            vec![
                ready("orders", &["id", "customer_id"], vec![key("orders_customer_fkey", &["customer_id"], "public", "customers", &["id"])]),
                failed("customers", "permission denied"),
                ready("notes", &["id"], Vec::new()),
            ],
        );
        assert!(diagram.tables.iter().all(|table| table.name != "customers"));
        assert_eq!(diagram.tables.iter().map(|table| table.name.as_str()).collect::<Vec<_>>(), vec!["notes", "orders"]);
        assert!(diagram.edges.is_empty());
        assert_eq!(diagram.omitted.len(), 1);
        assert_eq!(diagram.omitted[0].name, "customers");
        assert!(diagram.omitted[0].message.contains("customers"));
        assert!(diagram.omitted[0].message.contains("permission denied"));
        assert!(diagram.notice.is_none());

        let empty = assemble_diagram(&scope, Vec::new());
        assert!(empty.tables.is_empty());
        assert_eq!(empty.notice.as_deref(), Some("当前范围没有表"));
    }
    {
        assert_eq!(empty_postgres_schema("").as_deref(), Some("PostgreSQL 关系图需要一个 schema。"));
        assert_eq!(empty_postgres_schema("  ").as_deref(), Some("PostgreSQL 关系图需要一个 schema。"));
        assert!(empty_postgres_schema("public").is_none());
        assert_eq!(
            other_postgres_database("bookstore", "other").as_deref(),
            Some("当前会话连在 bookstore，没有另开连接读取 other")
        );
        assert!(other_postgres_database("bookstore", "bookstore").is_none());
        assert!(empty_mysql_database("").is_some());
        assert!(empty_mysql_database("shop").is_none());
        assert_eq!(empty_sqlserver_schema("").as_deref(), Some("SQL Server 关系图需要一个 schema。"));
        assert!(empty_sqlserver_schema("dbo").is_none());
    }
}
