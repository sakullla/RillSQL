//! 真实 MySQL（开启 binlog、log_bin_trust_function_creators=0）与 MariaDB 上的替换验收：
//! 特性不丢，替换不成功时原对象还在。只用自己的临时库，结束时删掉。
//!
//! 夹具：docker/compose.yaml 的 mysql 与 mariadb。端口取 RILLSQL_ROUTINE_MYSQL_PORT / RILLSQL_ROUTINE_MARIADB_PORT，默认 3306 / 3307。

use std::sync::Arc;

use mysql_async::prelude::Queryable;

use crate::application::{ddl, AppServices};
use crate::connections::model::{ConnectionDraft, Engine, Secret, SecretInput, TlsMode};
use crate::connections::{CatalogSession, Service};
use crate::ddl::model::{Action, EventDraft, Plan, RoutineDraft, RoutineKind, RoutineParamDraft, RoutineState, StepStatus, TriggerDraft};
use crate::ddl::Receipt;

use super::object_read;

struct Live {
    services: Arc<AppServices>,
    engine: Engine,
    pool: mysql_async::Pool,
    database: String,
    dir: std::path::PathBuf,
}

impl Live {
    async fn open(engine: Engine) -> Self {
        let (var, fallback) = if engine == Engine::Mariadb { ("RILLSQL_ROUTINE_MARIADB_PORT", "3307") } else { ("RILLSQL_ROUTINE_MYSQL_PORT", "3306") };
        let port = std::env::var(var).unwrap_or_else(|_| fallback.to_owned());
        let dir = std::env::temp_dir().join(format!("rillsql-replace-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(dir.join("connections.sqlite")))));
        let mut draft = ConnectionDraft::blank(engine);
        draft.id = Some("live".into());
        draft.name = "live".into();
        draft.host = "127.0.0.1".into();
        draft.port = port;
        draft.username = "root".into();
        draft.database = "rillsql".into();
        draft.tls_mode = TlsMode::Off;
        draft.save_password = false;
        services.connections.save(draft, SecretInput::default()).await.expect("保存连接");
        let opened = services.connections.open("live", SecretInput { password: Some(Secret::new("root")), ..Default::default() }).await.expect("打开连接");
        assert!(opened.connected, "{:?}", opened.report);
        let Some(CatalogSession::Mysql(pool)) = services.connections.catalog_session("live") else { panic!("不是 MySQL 家族的会话") };
        let database = format!("t9a2_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let live = Self { services, engine, pool, database, dir };
        live.sql(&[&format!("CREATE DATABASE {}", live.database)]).await;
        live
    }

    /// 在同一条连接上依次执行：前面的 SET 对后面的 CREATE 生效。
    async fn sql(&self, statements: &[&str]) {
        // 单独开一条：不把 sql_mode、字符集带回应用正在用的连接池。
        let opts = mysql_async::OptsBuilder::from_opts(self.pool.get_conn().await.expect("连接").opts().clone());
        let mut conn = mysql_async::Conn::new(opts).await.expect("连接");
        for statement in statements {
            conn.query_drop(*statement).await.unwrap_or_else(|err| panic!("{statement}: {err}"));
        }
        conn.disconnect().await.ok();
    }

    async fn preview(&self, action: &Action) -> Result<Plan, String> {
        ddl::preview_request(&self.services.connections, "live", &self.request(action)).await
    }

    fn request(&self, action: &Action) -> crate::ddl::Request {
        ddl::request(self.database.clone(), String::new(), self.engine.as_str(), action.clone()).expect("请求")
    }

    async fn run(&self, action: &Action) -> (Plan, Receipt) {
        let plan = self.preview(action).await.expect("预览");
        let sql: Vec<String> = plan.steps.iter().map(|step| step.sql.clone()).collect();
        let receipt = ddl::execute_request(&self.services.connections, "live", &self.request(action), &sql, true).await.expect("执行");
        (plan, receipt)
    }

    async fn routine(&self, kind: RoutineKind, name: &str) -> Result<RoutineState, String> {
        object_read::load_routine(&self.pool, &self.database, kind, name).await
    }

    async fn trigger_draft(&self, name: &str) -> TriggerDraft {
        let state = object_read::load_trigger(&self.pool, &self.database, name).await.expect("触发器");
        TriggerDraft { original: Some(state.name.clone()), name: state.name, table: state.table, timing: state.timing, event: state.event, body: state.body }
    }

    async fn event_draft(&self, name: &str) -> EventDraft {
        let state = object_read::load_event(&self.pool, &self.database, name).await.expect("事件");
        EventDraft {
            original: Some(state.name.clone()),
            name: state.name,
            schedule: state.schedule,
            body: state.body,
            enabled: state.enabled,
            on_completion: state.on_completion,
            comment: state.comment,
        }
    }

    async fn snapshot(&self, action: &Action) -> crate::ddl::Snapshot {
        crate::ddl::introspect::object_snapshot(&CatalogSession::Mysql(self.pool.clone()), &self.request(action)).await.expect("快照")
    }

    /// 换一个账号预览同一个函数的修改。
    async fn preview_as(&self, user: &str, name: &str) -> Result<Plan, String> {
        let mut routine = draft_of(&self.routine(RoutineKind::Function, name).await?);
        routine.body = "RETURN a + 1".into();
        // 应用的连接池很小：借一下就还，不占着去读别的。
        let base = self.pool.get_conn().await.unwrap().opts().clone();
        let opts = mysql_async::OptsBuilder::from_opts(base).user(Some(user)).pass(Some("pw")).db_name(Some(self.database.clone()));
        let pool = mysql_async::Pool::new(opts);
        // 别人的函数体读不到，用 root 读到的定义配上这个账号的环境。
        let mut snapshot = self.snapshot(&Action::ReplaceRoutine { routine: routine.clone() }).await;
        snapshot.object_env = object_read::load_env(&mut pool.get_conn().await.map_err(|err| err.to_string())?, &self.database).await;
        let plan = crate::ddl::plan::plan(&snapshot, &Action::ReplaceRoutine { routine });
        pool.disconnect().await.ok();
        Ok(plan)
    }

    /// 服务器自己给的定义与创建环境：SHOW CREATE 的整行。
    async fn show(&self, kind: &str, name: &str) -> Vec<String> {
        let mut conn = self.pool.get_conn().await.expect("连接");
        let row: mysql_async::Row = conn.query_first(format!("SHOW CREATE {kind} {}.{name}", self.database)).await.unwrap_or_else(|err| panic!("{kind} {name}: {err}")).expect("有定义");
        // 触发器最后一列是创建时间，不比较。
        let keep = if kind == "TRIGGER" { 6 } else { row.len() };
        (0..keep).map(|index| super::ddl_read::mysql_string(&row, index)).collect()
    }

    async fn close(&self) {
        self.sql(&[&format!("DROP DATABASE {}", self.database), &format!("DROP USER IF EXISTS '{}_o'@'%'", self.database)]).await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 打开编辑器看到的草稿：读回的内容原样填进去。
fn draft_of(state: &RoutineState) -> RoutineDraft {
    RoutineDraft {
        kind: state.kind,
        original: Some(state.name.clone()),
        name: state.name.clone(),
        params: state.params.iter().map(|param| RoutineParamDraft { mode: param.mode, name: param.name.clone(), type_name: param.type_name.clone() }).collect(),
        returns: state.returns.clone(),
        body: state.body.clone(),
        comment: state.comment.clone(),
    }
}

fn each_engine<F: std::future::Future<Output = ()> + Send>(check: impl Fn(Arc<Live>) -> F + Send + 'static) {
    use futures::FutureExt as _;
    crate::app::shell::jobs::runtime().block_on(async move {
        for engine in [Engine::Mysql, Engine::Mariadb] {
            let live = Arc::new(Live::open(engine).await);
            let outcome = std::panic::AssertUnwindSafe(check(Arc::clone(&live))).catch_unwind().await;
            // 断言失败也删掉临时库。
            live.close().await;
            if let Err(panic) = outcome {
                eprintln!("routine-replace: {} 失败", engine.as_str());
                std::panic::resume_unwind(panic);
            }
            println!("routine-replace: {} 通过", engine.as_str());
        }
    });
}

/// 复审复现：开启 binlog 时，打开一个 DETERMINISTIC 函数再确认替换，函数不能消失，特性不能丢。
#[test]
#[ignore = "需要 docker/compose.yaml 的 MySQL 与 MariaDB"]
fn replacing_a_function_keeps_every_characteristic() {
    each_engine(|live| async move {
        let create = format!(
            "CREATE DEFINER=root@localhost FUNCTION {}.price(amount int) RETURNS int DETERMINISTIC NO SQL SQL SECURITY INVOKER COMMENT 'it''s a \\\\ price' RETURN amount * 2",
            live.database
        );
        live.sql(&[&create]).await;
        let before = live.show("FUNCTION", "price").await;
        let mut routine = draft_of(&live.routine(RoutineKind::Function, "price").await.unwrap());
        routine.body = "RETURN amount * 3".into();
        let (_, receipt) = live.run(&Action::ReplaceRoutine { routine }).await;
        let after = live.show("FUNCTION", "price").await;
        assert_eq!(after, before.iter().map(|text| text.replace("* 2", "* 3")).collect::<Vec<_>>(), "只有主体变了：{receipt:?}");
    });
}

/// 参数与返回值自己的字符集、创建时的 sql_mode 与连接排序规则都不是默认值：替换之后一样不少。
#[test]
#[ignore = "需要 docker/compose.yaml 的 MySQL 与 MariaDB"]
fn replacing_keeps_the_creation_mode_and_character_sets() {
    each_engine(|live| async move {
        let database = &live.database;
        live.sql(&[
            "SET SESSION sql_mode = 'ANSI_QUOTES,NO_BACKSLASH_ESCAPES,PIPES_AS_CONCAT'",
            "SET NAMES utf8mb4 COLLATE utf8mb4_bin",
            &format!("CREATE FUNCTION {database}.tag(word varchar(20) CHARACTER SET latin1) RETURNS varchar(60) CHARACTER SET latin1 DETERMINISTIC READS SQL DATA COMMENT 'a\\b' RETURN 'x\\' || \"word\""),
            &format!("CREATE PROCEDURE {database}.touch(IN a int, OUT b varchar(10) CHARACTER SET latin1) MODIFIES SQL DATA SQL SECURITY INVOKER SET b = 'one\\' || a"),
        ])
        .await;
        for (kind, name, from, to) in [(RoutineKind::Function, "tag", "'x\\'", "'y\\'"), (RoutineKind::Procedure, "touch", "'one\\'", "'two\\'")] {
            let keyword = kind.keyword();
            let before = live.show(keyword, name).await;
            let mut routine = draft_of(&live.routine(kind, name).await.unwrap());
            assert!(routine.body.contains(from), "{}", routine.body);
            routine.body = routine.body.replace(from, to);
            let (plan, receipt) = live.run(&Action::ReplaceRoutine { routine }).await;
            assert!(receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{:?} {receipt:?}", plan.blocked);
            assert_eq!(live.show(keyword, name).await, before.iter().map(|text| text.replace(from, to)).collect::<Vec<_>>());
        }
        // 执行用的连接还给连接池时恢复原样。
        let mut conn = live.pool.get_conn().await.unwrap();
        let mode: String = conn.query_first("SELECT @@SESSION.sql_mode").await.unwrap().unwrap();
        assert!(!mode.contains("ANSI_QUOTES"), "{mode}");
    });
}

/// 没改内容就预览：说明没有改动，一条语句都不生成。
#[test]
#[ignore = "需要 docker/compose.yaml 的 MySQL 与 MariaDB"]
fn an_unchanged_object_generates_no_statement() {
    each_engine(|live| async move {
        let database = &live.database;
        live.sql(&[
            &format!("CREATE TABLE {database}.orders (id int PRIMARY KEY, n int)"),
            &format!("CREATE FUNCTION {database}.price(amount int) RETURNS int DETERMINISTIC RETURN amount"),
            &format!("CREATE TRIGGER {database}.audit BEFORE INSERT ON {database}.orders FOR EACH ROW SET NEW.n = 1"),
            &format!("CREATE EVENT {database}.nightly ON SCHEDULE EVERY 1 DAY STARTS '2030-01-01 00:00:00' DISABLE DO DELETE FROM {database}.orders"),
        ])
        .await;
        let routine = draft_of(&live.routine(RoutineKind::Function, "price").await.unwrap());
        for action in [
            Action::ReplaceRoutine { routine },
            Action::ReplaceTrigger { trigger: live.trigger_draft("audit").await },
            Action::AlterEvent { event: live.event_draft("nightly").await },
        ] {
            let plan = live.preview(&action).await.unwrap();
            assert!(plan.steps.is_empty(), "{:?}", plan.steps);
            assert!(plan.blocked.iter().any(|text| text.contains("没有改动")), "{:?}", plan.blocked);
        }
    });
}

/// 新主体写错：原函数、原触发器都还在，回执说明已恢复，并带着原定义。
#[test]
#[ignore = "需要 docker/compose.yaml 的 MySQL 与 MariaDB"]
fn a_rejected_definition_leaves_the_original_in_place() {
    each_engine(|live| async move {
        let database = &live.database;
        live.sql(&[
            &format!("CREATE TABLE {database}.orders (id int PRIMARY KEY, n int)"),
            "SET SESSION sql_mode = 'ANSI_QUOTES'",
            &format!("CREATE FUNCTION {database}.price(amount int) RETURNS int DETERMINISTIC NO SQL COMMENT 'keep' RETURN amount * 2"),
            &format!("CREATE TRIGGER {database}.audit BEFORE INSERT ON {database}.orders FOR EACH ROW SET NEW.n = 1"),
        ])
        .await;
        let function = live.show("FUNCTION", "price").await;
        let trigger = live.show("TRIGGER", "audit").await;
        let mut routine = draft_of(&live.routine(RoutineKind::Function, "price").await.unwrap());
        routine.body = "BEGIN RETURN ; END".into();
        let mut draft = live.trigger_draft("audit").await;
        draft.body = "SET NEW.missing_column = 1".into();
        for action in [Action::ReplaceRoutine { routine }, Action::ReplaceTrigger { trigger: draft }] {
            let (plan, receipt) = live.run(&action).await;
            assert!(plan.blocked.is_empty(), "{:?}", plan.blocked);
            assert!(receipt.steps.iter().any(|step| step.status == StepStatus::Failed), "{receipt:?}");
            assert!(receipt.original.contains("CREATE"), "原定义随回执给出：{receipt:?}");
            assert!(receipt.recovery.is_some(), "说明原对象还在不在：{receipt:?}");
        }
        assert_eq!(live.show("FUNCTION", "price").await, function);
        assert_eq!(live.show("TRIGGER", "audit").await, trigger);
    });
}

/// 开着 binlog、不信任函数创建者时，没有声明特性的函数建不回来：DROP 之前就拦下。
#[test]
#[ignore = "需要 docker/compose.yaml 的 MySQL 与 MariaDB"]
fn what_the_server_would_refuse_is_stopped_before_the_drop() {
    each_engine(|live| async move {
        let database = &live.database;
        let mut conn = live.pool.get_conn().await.unwrap();
        let (log_bin, trusted): (i64, i64) = conn.query_first("SELECT @@log_bin, @@log_bin_trust_function_creators").await.unwrap().unwrap();
        drop(conn);
        println!("routine-replace: {} log_bin={log_bin} trust={trusted}", live.engine.as_str());
        if live.engine == Engine::Mysql {
            assert_eq!((log_bin, trusted), (1, 0), "MySQL 夹具要开着 binlog、不信任函数创建者");
        }
        live.sql(&[&format!("CREATE FUNCTION {database}.risky(a int) RETURNS int DETERMINISTIC RETURN a")]).await;
        if log_bin == 1 && trusted == 0 {
            // 建好之后再去掉特性，得到一个服务器不会再收的函数。
            live.sql(&[&format!("ALTER FUNCTION {database}.risky COMMENT 'x'")]).await;
            let mut state = live.routine(RoutineKind::Function, "risky").await.unwrap();
            state.deterministic = false;
            let mut snapshot = live.snapshot(&Action::ReplaceRoutine { routine: draft_of(&state) }).await;
            snapshot.routine = Some(state.clone());
            let mut routine = draft_of(&state);
            routine.body = "RETURN a + 1".into();
            let plan = crate::ddl::plan::plan(&snapshot, &Action::ReplaceRoutine { routine });
            assert!(plan.steps.is_empty(), "{:?}", plan.steps);
            assert!(plan.blocked.iter().any(|text| text.contains("log_bin_trust_function_creators")), "{:?}", plan.blocked);
        }

        // 账号没有权限以别人的身份建对象：同样先拦下。
        let user = format!("t9a2_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        live.sql(&[&format!("CREATE USER '{user}'@'%' IDENTIFIED BY 'pw'"), &format!("GRANT ALL ON {database}.* TO '{user}'@'%'")]).await;
        let refused = live.preview_as(&user, "risky").await;
        live.sql(&[&format!("DROP USER '{user}'@'%'")]).await;
        let plan = refused.expect("预览");
        assert!(plan.steps.is_empty(), "{:?}", plan.steps);
        assert!(plan.blocked.iter().any(|text| text.contains("DEFINER")), "{:?}", plan.blocked);
        assert!(live.routine(RoutineKind::Function, "risky").await.is_ok());
    });
}

/// 触发器：定义者、创建时的 sql_mode、同类触发器里的先后次序。事件：定义者、时区、sql_mode，注释能清空。
#[test]
#[ignore = "需要 docker/compose.yaml 的 MySQL 与 MariaDB"]
fn triggers_and_events_keep_what_the_form_does_not_show() {
    each_engine(|live| async move {
        let database = &live.database;
        let owner = format!("{database}_o");
        live.sql(&[
            &format!("CREATE USER '{owner}'@'%' IDENTIFIED BY 'pw'"),
            &format!("GRANT ALL ON {database}.* TO '{owner}'@'%'"),
            &format!("CREATE TABLE {database}.orders (id int PRIMARY KEY, n int, note varchar(20))"),
            "SET SESSION sql_mode = 'ANSI_QUOTES'",
            "SET SESSION time_zone = '+05:00'",
            &format!("CREATE DEFINER='{owner}'@'%' TRIGGER {database}.first_one BEFORE INSERT ON {database}.orders FOR EACH ROW SET NEW.n = 1"),
            &format!("CREATE TRIGGER {database}.second_one BEFORE INSERT ON {database}.orders FOR EACH ROW SET NEW.n = NEW.n * 10"),
            &format!("CREATE DEFINER='{owner}'@'%' EVENT {database}.nightly ON SCHEDULE EVERY 1 DAY STARTS '2030-01-01 00:00:00' DISABLE COMMENT 'old' DO DELETE FROM {database}.orders"),
        ])
        .await;
        let before = live.show("TRIGGER", "first_one").await;
        let mut trigger = live.trigger_draft("first_one").await;
        trigger.body = "SET NEW.n = 2".into();
        let (_, receipt) = live.run(&Action::ReplaceTrigger { trigger }).await;
        assert!(receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{receipt:?}");
        let after = live.show("TRIGGER", "first_one").await;
        assert_eq!(after[1], before[1], "sql_mode");
        assert_eq!(after[3..], before[3..], "字符集");
        assert!(after[2].contains(&owner), "{}", after[2]);
        live.sql(&[&format!("INSERT INTO {database}.orders (id) VALUES (1)")]).await;
        let mut conn = live.pool.get_conn().await.unwrap();
        let n: i64 = conn.query_first(format!("SELECT n FROM {database}.orders")).await.unwrap().unwrap();
        drop(conn);
        assert_eq!(n, 20, "先后次序没有变");

        let before = live.show("EVENT", "nightly").await;
        let mut event = live.event_draft("nightly").await;
        event.comment = String::new();
        event.body = format!("DELETE FROM {database}.orders WHERE id = 1");
        let (_, receipt) = live.run(&Action::AlterEvent { event }).await;
        assert!(receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{receipt:?}");
        let after = live.show("EVENT", "nightly").await;
        assert_eq!((&after[1], &after[2]), (&before[1], &before[2]), "sql_mode 与时区");
        assert!(after[3].contains(&owner) && !after[3].contains("COMMENT"), "{}", after[3]);
        assert!(after[3].contains("2030-01-01 00:00:00"), "{}", after[3]);
        // 只启用、停用也不能顺手换掉定义者。
        let (_, receipt) = live.run(&Action::SetEventEnabled { event: "nightly".into(), enabled: true }).await;
        assert!(receipt.steps.iter().all(|step| step.status == StepStatus::Ok), "{receipt:?}");
        let enabled = live.show("EVENT", "nightly").await;
        assert_eq!((&enabled[1], &enabled[2]), (&before[1], &before[2]));
        assert!(enabled[3].contains(&owner), "{}", enabled[3]);
    });
}
