//! 适配器层单测：各方言 SqlSyntax 的引号/保留字规则（由原 sql_ident 迁入）与注册表完整性。

use super::quote_ident;
use crate::connections::model::Engine;

const SQL_ENGINES: [Engine; 5] = [Engine::Mysql, Engine::Mariadb, Engine::Postgres, Engine::Sqlite, Engine::Sqlserver];

#[test]
fn leading_digit_special_chars_and_unicode_are_quoted() {
    assert_eq!(quote_ident(Engine::Mysql, "1st"), "`1st`");
    assert_eq!(quote_ident(Engine::Sqlserver, "2024_sales"), "[2024_sales]");
    assert_eq!(quote_ident(Engine::Postgres, "9lives"), "\"9lives\"");
    assert_eq!(quote_ident(Engine::Mysql, "order items"), "`order items`");
    assert_eq!(quote_ident(Engine::Mysql, "a-b"), "`a-b`");
    assert_eq!(quote_ident(Engine::Mysql, "we`ird"), "`we``ird`");
    assert_eq!(quote_ident(Engine::Postgres, "we\"ird"), "\"we\"\"ird\"");
    assert_eq!(quote_ident(Engine::Sqlserver, "we]ird"), "[we]]ird]");
    assert_eq!(quote_ident(Engine::Sqlite, "a.b"), "\"a.b\"");
    assert_eq!(quote_ident(Engine::Mysql, "订单"), "`订单`");
    assert_eq!(quote_ident(Engine::Postgres, "café"), "\"café\"");
    assert_eq!(quote_ident(Engine::Sqlserver, "名字"), "[名字]");
    for engine in SQL_ENGINES {
        assert_ne!(quote_ident(engine, ""), "");
    }
}

/// 会话与引擎对不上时，各目录读取给出同一句原因，不按会话类型猜引擎。
#[tokio::test]
async fn catalog_reads_refuse_a_session_of_another_engine() {
    use crate::catalog::model::ObjectKind;
    use crate::catalog::read::{read_catalog_outline, read_catalog_session, read_definition, read_object_kind_page, read_object_page};
    use crate::connections::CatalogSession;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().in_memory(true))
        .await
        .unwrap();
    let session = CatalogSession::Sqlite { pool, foreign_keys: None };
    for engine in [Engine::Mysql, Engine::Postgres, Engine::Sqlserver, Engine::Mongodb, Engine::Redis] {
        let body = read_catalog_session(engine, &session, 100, &[]).await;
        assert_eq!(body.error.as_deref(), Some("读取库表失败：连接类型和引擎不一致"), "{engine:?}");
        let page = read_object_page(&session, engine, "main", "", 0, 10).await;
        assert_eq!(page.error.as_deref(), Some("读取库表失败：连接类型和引擎不一致"), "{engine:?}");
        let kind = read_object_kind_page(&session, engine, "main", "", ObjectKind::Table, 0, 10).await;
        assert_eq!(kind.error.as_deref(), Some("读取库表失败：连接类型和引擎不一致"), "{engine:?}");
        let definition = read_definition(&session, engine, "main", "", "t", "table", "", "").await.unwrap_err();
        assert_eq!(definition, "读取定义失败：连接类型和引擎不一致", "{engine:?}");
    }
    // Redis 本来就没有库层级的概览读取：和迁移前一样按不一致报出。
    let outline = read_catalog_outline(Engine::Redis, &session).await;
    assert_eq!(outline.error.as_deref(), Some("读取库表失败：连接类型和引擎不一致"));
    let sqlite = read_catalog_outline(Engine::Sqlite, &session).await;
    assert!(sqlite.error.is_none(), "{:?}", sqlite.error);
    assert_eq!(sqlite.databases.first().map(|db| db.name.as_str()), Some("main"));
}

/// R2 统一对象与列搜索（ADR-4）：各引擎搜索 SQL 的形状、系统/跨库边界与失败类别映射。
/// 纯映射测试：不连接数据库，SQL 由通用夹具里的对象/列/库名形状直接断言。
mod object_search_backend_tests {
    use crate::catalog::model::{listed_kinds, Engine, ObjectKind};
    use crate::catalog::search::{
        assemble_search_report, search_session, CatalogHit, ConnectionSearchPart, SearchRequest, SearchStatus, UnsearchedReason,
    };
    use crate::connections::CatalogSession;

    /// 端到端（ignored live）：PostgreSQL 通用夹具上的对象与列命中、系统模式与其他库未搜范围。
    /// 默认跳过：需要 `docker compose -f docker/compose.yaml up -d postgres`，端口可用 RILLSQL_LIVE_POSTGRES_PORT 覆盖。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "需要 docker/compose.yaml 的 PostgreSQL（5432）与 rillsql 夹具"]
    async fn postgres_live_search_returns_objects_columns_and_scopes() {
        let port = std::env::var("RILLSQL_LIVE_POSTGRES_PORT").ok().and_then(|port| port.parse().ok()).unwrap_or(5432);
        let mut config = tokio_postgres::Config::new();
        config.host("127.0.0.1").port(port).user("postgres").password("postgres").dbname("rillsql");
        let (client, connection) = config.connect(tokio_postgres::NoTls).await.expect("连不上 PostgreSQL 夹具");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let session = CatalogSession::Postgres(std::sync::Arc::new(client));

        let found = search_session(&session, Engine::Postgres, &SearchRequest::new("customer")).await;
        assert!(found.failures.is_empty(), "{:?}", found.failures);
        assert!(found.truncated.is_empty(), "{:?}", found.truncated);
        assert_eq!(found.databases, vec!["rillsql".to_owned()]);
        assert_eq!(found.kinds, listed_kinds(Engine::Postgres).to_vec(), "PG 搜索覆盖树里的全部对象种类");
        let objects: Vec<(&str, ObjectKind)> = found
            .hits
            .iter()
            .filter_map(|hit| match hit {
                CatalogHit::Object { database, name, kind, .. } if database == "rillsql" => Some((name.as_str(), *kind)),
                _ => None,
            })
            .collect();
        assert!(objects.iter().any(|(name, kind)| *name == "customers" && *kind == ObjectKind::Table), "{objects:?}");
        let columns: Vec<&str> = found
            .hits
            .iter()
            .filter_map(|hit| match hit {
                CatalogHit::Column { column, data_type, .. } if !data_type.is_empty() => Some(column.as_str()),
                _ => None,
            })
            .collect();
        assert!(columns.contains(&"customer_id"), "列按名字命中并带所属表：{columns:?}");
        assert!(
            found
                .unsearched
                .iter()
                .any(|scope| scope.reason == UnsearchedReason::SystemScope && scope.scope == "pg_catalog"),
            "{:?}",
            found.unsearched
        );
        assert!(
            found
                .unsearched
                .iter()
                .any(|scope| scope.reason == UnsearchedReason::CrossDatabase && scope.database == "postgres"),
            "其他库必须如实列为跨库未搜：{:?}",
            found.unsearched
        );

        let report = assemble_search_report("customer", vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Postgres, found)]);
        assert_eq!(report.status, SearchStatus::Partial, "其他库没搜过，覆盖不完整：{report:?}");
        assert!(!report.no_match());
        assert!(
            report.hits.iter().any(|hit| hit.path() == "Demo / rillsql / public / customers"),
            "{:?}",
            report.hits.iter().map(|hit| hit.path()).collect::<Vec<_>>()
        );

        // 其他库没搜过时覆盖不完整：查一个不存在的名字也只能是 Incomplete，不能是无匹配。
        let missing = search_session(&session, Engine::Postgres, &SearchRequest::new("no_such_object_zzz")).await;
        let report = assemble_search_report(
            "no_such_object_zzz",
            vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Postgres, missing)],
        );
        assert!(report.hits.is_empty());
        assert!(!report.coverage.complete, "{report:?}");
        assert_eq!(report.status, SearchStatus::Incomplete);
        assert!(!report.no_match());
    }

    /// 端到端（ignored live）：SQL Server 通用夹具上的对象与列命中、系统库未搜范围与完整无匹配。
    /// 默认跳过：需要 `docker compose -f docker/compose.yaml up -d mssql mssql-init`。
    #[tokio::test]
    #[ignore = "需要 docker/compose.yaml 的 SQL Server（1433）与 rillsql 夹具"]
    async fn sqlserver_live_search_returns_objects_columns_and_scopes() {
        use tokio_util::compat::TokioAsyncReadCompatExt as _;
        let port = std::env::var("RILLSQL_LIVE_MSSQL_PORT").ok().and_then(|port| port.parse::<u16>().ok()).unwrap_or(1433);
        let password = std::env::var("RILLSQL_LIVE_MSSQL_PASSWORD").unwrap_or_else(|_| "Rillsql-Passw0rd!".to_owned());
        let mut config = tiberius::Config::new();
        config.host("127.0.0.1");
        config.port(port);
        config.database("rillsql");
        config.application_name("RillSQL live");
        config.authentication(tiberius::AuthMethod::sql_server("sa", password));
        config.encryption(tiberius::EncryptionLevel::Required);
        config.trust_cert();
        let tcp = tokio::net::TcpStream::connect(config.get_addr()).await.expect("连不上 SQL Server 夹具");
        tcp.set_nodelay(true).expect("set_nodelay");
        let client = tiberius::Client::connect(config, tcp.compat()).await.expect("TDS 登录失败");
        let session = CatalogSession::Sqlserver(std::sync::Arc::new(tokio::sync::Mutex::new(client)));

        let found = search_session(&session, Engine::Sqlserver, &SearchRequest::new("customer")).await;
        assert!(found.failures.is_empty(), "{:?}", found.failures);
        assert!(found.truncated.is_empty(), "{:?}", found.truncated);
        assert_eq!(found.databases, vec!["rillsql".to_owned()]);
        assert_eq!(found.kinds, listed_kinds(Engine::Sqlserver).to_vec(), "SQL Server 搜索覆盖树里的全部对象种类");
        let objects: Vec<(&str, ObjectKind)> = found
            .hits
            .iter()
            .filter_map(|hit| match hit {
                CatalogHit::Object { database, name, kind, .. } if database == "rillsql" => Some((name.as_str(), *kind)),
                _ => None,
            })
            .collect();
        assert!(objects.iter().any(|(name, kind)| *name == "customers" && *kind == ObjectKind::Table), "{objects:?}");
        let columns: Vec<&str> = found
            .hits
            .iter()
            .filter_map(|hit| match hit {
                CatalogHit::Column { column, data_type, .. } if !data_type.is_empty() => Some(column.as_str()),
                _ => None,
            })
            .collect();
        assert!(columns.contains(&"customer_id"), "列按名字命中并带所属表：{columns:?}");
        for name in ["master", "tempdb", "model", "msdb"] {
            assert!(
                found
                    .unsearched
                    .iter()
                    .any(|scope| scope.reason == UnsearchedReason::SystemScope && scope.database == name),
                "系统库 {name} 如实报告未搜：{:?}",
                found.unsearched
            );
        }
        assert!(
            !found.unsearched.iter().any(|scope| scope.database == "rillsql"),
            "当前库已被搜索，不能再报成未搜：{:?}",
            found.unsearched
        );

        let report = assemble_search_report("customer", vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Sqlserver, found)]);
        assert_eq!(report.status, SearchStatus::Complete, "系统库按设计排除，可访问用户库都搜过：{report:?}");
        assert!(report.coverage.complete);
        assert!(
            report.hits.iter().any(|hit| hit.path() == "Demo / rillsql / dbo / customers"),
            "{:?}",
            report.hits.iter().map(|hit| hit.path()).collect::<Vec<_>>()
        );

        let missing = search_session(&session, Engine::Sqlserver, &SearchRequest::new("no_such_object_zzz")).await;
        assert!(missing.failures.is_empty(), "{:?}", missing.failures);
        let report = assemble_search_report(
            "no_such_object_zzz",
            vec![ConnectionSearchPart::searched("c1", "Demo", Engine::Sqlserver, missing)],
        );
        assert!(report.hits.is_empty());
        assert_eq!(report.status, SearchStatus::NoMatch, "{report:?}");
    }
}
