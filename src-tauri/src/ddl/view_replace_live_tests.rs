//! 真实 PostgreSQL 与 SQL Server 上替换视图：只改查询，别的一样不少；新定义被拒绝时原视图还在。
//! 夹具：docker/compose.yaml 的 postgres 与 mssql。只用自己的临时模式，结束时删掉。

use std::sync::Arc;

use crate::application::{ddl, AppServices};
use crate::connections::model::{ConnectionDraft, Engine, Secret, SecretInput, TlsMode};
use crate::connections::{CatalogSession, Service};

use super::model::{Action, Plan, StepStatus};
use super::Receipt;

struct Live {
    services: Arc<AppServices>,
    engine: Engine,
    session: CatalogSession,
    schema: String,
    dir: std::path::PathBuf,
}

impl Live {
    async fn open(engine: Engine) -> Self {
        let dir = std::env::temp_dir().join(format!("rillsql-view-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(dir.join("connections.sqlite")))));
        let (port, user, password) = if engine == Engine::Postgres { ("5432", "postgres", "postgres") } else { ("1433", "sa", "Rillsql-Passw0rd!") };
        let mut draft = ConnectionDraft::blank(engine);
        draft.id = Some("live".into());
        draft.name = "live".into();
        draft.host = "127.0.0.1".into();
        draft.port = port.into();
        draft.username = user.into();
        draft.database = "rillsql".into();
        // SQL Server 夹具用自签名证书：加密但不核对。
        draft.tls_mode = if engine == Engine::Sqlserver { TlsMode::Require } else { TlsMode::Off };
        draft.save_password = false;
        services.connections.save(draft, SecretInput::default()).await.expect("保存连接");
        let opened = services.connections.open("live", SecretInput { password: Some(Secret::new(password)), ..Default::default() }).await.expect("打开连接");
        assert!(opened.connected, "{:?}", opened.report);
        let session = services.connections.catalog_session("live").expect("会话");
        let schema = format!("t9a2_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let live = Self { services, engine, session, schema, dir };
        live.sql(&format!("CREATE SCHEMA {}", live.schema)).await;
        live
    }

    async fn sql(&self, statement: &str) {
        // CREATE SCHEMA、CREATE VIEW 在 SQL Server 上必须独占一批。
        let sql = if self.engine == Engine::Sqlserver { format!("EXEC(N'{}')", statement.replace('\'', "''")) } else { statement.to_owned() };
        let steps = [super::model::Step { label: String::new(), sql }];
        let done = super::exec::run_steps(&self.session, &steps, None).await.unwrap();
        assert_eq!(done[0].status, StepStatus::Ok, "{statement}: {}", done[0].message);
    }

    async fn text(&self, sql: &str) -> String {
        let rows = self.session.text_rows(sql).await.unwrap_or_else(|err| panic!("{sql}: {err}"));
        rows.into_iter().map(|row| row.into_iter().map(|cell| cell.unwrap_or_default()).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join("\n")
    }

    fn request(&self, definition: &str) -> super::Request {
        let action = Action::ReplaceView { table: "report".into(), definition: definition.to_owned() };
        ddl::request("rillsql".into(), self.schema.clone(), self.engine.as_str(), action).expect("请求")
    }

    async fn definition(&self) -> String {
        super::load(&self.session, &self.request("SELECT 1"), "report").await.expect("读视图").table_sql
    }

    async fn run(&self, definition: &str) -> (Plan, Receipt) {
        let request = self.request(definition);
        let plan = ddl::preview_request(&self.services.connections, "live", &request).await.expect("预览");
        let sql: Vec<String> = plan.steps.iter().map(|step| step.sql.clone()).collect();
        let receipt = ddl::execute_request(&self.services.connections, "live", &request, &sql, true).await.expect("执行");
        (plan, receipt)
    }
}

fn on<F: std::future::Future<Output = ()> + Send>(engine: Engine, check: impl FnOnce(Arc<Live>) -> F + Send + 'static) {
    use futures::FutureExt as _;
    crate::app::shell::jobs::runtime().block_on(async move {
        let live = Arc::new(Live::open(engine).await);
        let outcome = std::panic::AssertUnwindSafe(check(Arc::clone(&live))).catch_unwind().await;
        if engine == Engine::Postgres {
            live.sql(&format!("DROP SCHEMA {} CASCADE", live.schema)).await;
        } else {
            live.sql(&format!("DROP VIEW IF EXISTS {}.report", live.schema)).await;
            live.sql(&format!("DROP TABLE IF EXISTS {}.orders", live.schema)).await;
            live.sql(&format!("DROP SCHEMA {}", live.schema)).await;
        }
        let _ = std::fs::remove_dir_all(&live.dir);
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
        println!("view-replace: {} 通过", engine.as_str());
    });
}

#[test]
#[ignore = "需要 docker/compose.yaml 的 PostgreSQL"]
fn postgres_views_keep_their_options() {
    on(Engine::Postgres, |live| async move {
        let schema = &live.schema;
        live.sql(&format!("CREATE TABLE {schema}.orders (id int PRIMARY KEY, n int)")).await;
        live.sql(&format!("CREATE VIEW {schema}.report WITH (security_barrier = true) AS SELECT id, n FROM {schema}.orders WHERE n > 0 WITH LOCAL CHECK OPTION")).await;
        live.sql(&format!("COMMENT ON VIEW {schema}.report IS 'keep'")).await;
        let options = format!("SELECT array_to_string(reloptions, ','), obj_description(oid) FROM pg_class WHERE oid = '{schema}.report'::regclass");
        let before = live.text(&options).await;
        assert!(before.contains("security_barrier=true") && before.contains("check_option=local"), "{before}");
        // 编辑器里的定义只改条件；只写一条查询也一样。
        let shown = live.definition().await;
        let (_, receipt) = live.run(&shown.replace("n > 0", "n > 1")).await;
        assert!(receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{receipt:?}");
        assert_eq!(live.text(&options).await, before);
        let (_, receipt) = live.run(&format!("SELECT id, n FROM {schema}.orders WHERE n > 2")).await;
        assert!(receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{receipt:?}");
        assert_eq!(live.text(&options).await, before);
        assert!(live.definition().await.contains("n > 2"));
    });
}

#[test]
#[ignore = "需要 docker/compose.yaml 的 SQL Server"]
fn sql_server_views_keep_permissions_and_survive_a_bad_definition() {
    on(Engine::Sqlserver, |live| async move {
        let schema = &live.schema;
        live.sql(&format!("CREATE TABLE {schema}.orders (id int PRIMARY KEY, n int)")).await;
        live.sql(&format!("CREATE VIEW {schema}.report WITH SCHEMABINDING AS SELECT id, n FROM {schema}.orders WHERE n > 0")).await;
        live.sql(&format!("GRANT SELECT ON {schema}.report TO public")).await;
        let grants = format!("SELECT permission_name FROM sys.database_permissions WHERE major_id = OBJECT_ID('{schema}.report')");
        assert_eq!(live.text(&grants).await, "SELECT");
        let shown = live.definition().await;
        let (plan, receipt) = live.run(&shown.replace("n > 0", "missing_column > 1")).await;
        assert!(receipt.steps.iter().any(|step| step.status == StepStatus::Failed), "{plan:?} {receipt:?}");
        assert_eq!(live.definition().await, shown, "被拒绝之后原视图还在");
        let (plan, receipt) = live.run(&shown.replace("n > 0", "n > 1")).await;
        assert!(receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{plan:?} {receipt:?}");
        assert!(live.definition().await.contains("SCHEMABINDING") && live.definition().await.contains("n > 1"));
        assert_eq!(live.text(&grants).await, "SELECT", "权限没有丢");
        // 视图上的索引会被 ALTER VIEW 一起删掉：说明原因，不发送。
        live.sql(&format!("CREATE UNIQUE CLUSTERED INDEX report_id ON {schema}.report (id)")).await;
        let shown = live.definition().await;
        let (plan, _) = live.run(&shown.replace("n > 1", "n > 3")).await;
        assert!(plan.steps.is_empty(), "{plan:?}");
        assert!(plan.blocked.iter().any(|text| text.contains("report_id")), "{:?}", plan.blocked);
    });
}
