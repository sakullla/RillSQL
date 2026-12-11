use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::forward::{Forwarder, RecordingOpener};
use super::hostkey::{self, Authenticator, HostKeyDecision};
use super::model::{self, leaked_secret, CaMode, ConnectionDraft, Engine, Secret, SecretInput, SshAuthKind, TlsMode};
use super::route::{self, Retry};
use super::secrets::{MemoryStore, UnavailableStore};
use super::service::{DatabaseProbe, Probes, Service, SshProbe};
use super::CatalogSession;
use super::stages::{self, StageError, StageKind, StageRunner, StageStatus, TestStatus};
use super::store::persisted_bytes;


/// 分组测试用的服务：本地配置库 + 内存机密。
fn group_service(path: &Path) -> Service {
    Service::new(path.to_path_buf(), Arc::new(MemoryStore::default()))
}

#[tokio::test]
async fn groups_persist_across_restart_and_leave_other_connections_ungrouped() {
    let dir = temp_workspace();
    let path = dir.join("connections.sqlite");
    let db_one = dir.join("one.sqlite");
    let db_two = dir.join("two.sqlite");
    sqlite_fixture(&db_one).await;
    sqlite_fixture(&db_two).await;
    let service = group_service(&path);
    let mut first = ConnectionDraft::blank(Engine::Sqlite);
    first.file_path = db_one.display().to_string();
    let one = service.save(first, SecretInput::default()).await.unwrap().connection.id;
    let mut second = ConnectionDraft::blank(Engine::Sqlite);
    second.file_path = db_two.display().to_string();
    let two = service.save(second, SecretInput::default()).await.unwrap().connection.id;

    let group = service.save_group(None, "  夜间巡检 ".into()).await.unwrap();
    assert_eq!(group.name, "夜间巡检", "分组名两侧空白去掉");
    assert!(!group.collapsed);
    service.assign_group(&one, Some(&group.id)).await.unwrap();
    service.set_group_collapsed(&group.id, true).await.unwrap();
    // 重新打开配置库：分组、成员关系与折叠状态都还在。
    let reopened = group_service(&path);
    let (groups, members) = reopened.groups().await.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "夜间巡检");
    assert!(groups[0].collapsed, "折叠状态持久化");
    assert_eq!(members.get(&one).map(String::as_str), Some(group.id.as_str()));
    assert_eq!(members.get(&two), None, "没归组的连接保持未分组");
    assert_eq!(reopened.list().await.unwrap().len(), 2, "分组不改变连接数量");
    let as_record = reopened.list().await.unwrap();
    let saved = as_record.iter().find(|row| row.saved.id == one).unwrap();
    assert_eq!(saved.saved.name, "one.sqlite", "连接定义与分组分开存放");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn deleting_a_group_returns_connections_to_the_top_level_without_losing_them() {
    let dir = temp_workspace();
    let path = dir.join("connections.sqlite");
    let db = dir.join("app.sqlite");
    sqlite_fixture(&db).await;
    let service = group_service(&path);
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.file_path = db.display().to_string();
    let id = service.save(draft, SecretInput::default()).await.unwrap().connection.id;
    let group = service.save_group(None, "开发".into()).await.unwrap();
    service.assign_group(&id, Some(&group.id)).await.unwrap();

    service.delete_group(&group.id).await.unwrap();
    let (groups, members) = service.groups().await.unwrap();
    assert!(groups.is_empty());
    assert!(members.is_empty(), "成员关系随分组一起删掉");
    let rows = service.list().await.unwrap();
    assert_eq!(rows.len(), 1, "删分组绝不删连接");
    assert!(rows.iter().any(|row| row.saved.id == id));
    assert!(service.delete_group(&group.id).await.is_err(), "重复删除报找不到分组");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn group_names_are_validated_and_missing_targets_are_rejected() {
    let dir = temp_workspace();
    let path = dir.join("connections.sqlite");
    let db = dir.join("app.sqlite");
    sqlite_fixture(&db).await;
    let service = group_service(&path);
    assert!(service.save_group(None, "   ".into()).await.is_err(), "空名拒绝");
    assert!(service.save_group(None, "组".repeat(25)).await.is_err(), "超长拒绝");
    let created = service.save_group(None, "临时".into()).await.unwrap();
    let renamed = service.save_group(Some(created.id.clone()), "正式".into()).await.unwrap();
    assert_eq!(renamed.name, "正式");
    assert_eq!(renamed.id.len(), 36, "重命名不换 id");
    assert!(service.save_group(Some("missing".into()), "x".into()).await.is_err());
    assert!(service.delete_group("missing").await.is_err());
    assert!(service.set_group_collapsed("missing", true).await.is_err());

    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.file_path = db.display().to_string();
    let id = service.save(draft, SecretInput::default()).await.unwrap().connection.id;
    assert!(service.assign_group(&id, Some("missing")).await.is_err(), "指向不存在的分组不落库");
    assert!(service.assign_group("missing-connection", None).await.is_err());
    assert!(service.groups().await.unwrap().1.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn unknown_group_ids_read_as_ungrouped_and_deleted_connections_drop_membership() {
    let dir = temp_workspace();
    let path = dir.join("connections.sqlite");
    let db = dir.join("app.sqlite");
    sqlite_fixture(&db).await;
    let service = group_service(&path);
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.file_path = db.display().to_string();
    let id = service.save(draft, SecretInput::default()).await.unwrap().connection.id;
    let group = service.save_group(None, "校验".into()).await.unwrap();
    service.assign_group(&id, Some(&group.id)).await.unwrap();
    // 外部改库或半途失败留下的悬空成员关系：分组行没了，成员关系还在。
    {
        let store = super::store::Store::open(&path).await.unwrap();
        store.delete_group(&group.id).await.unwrap();
        store.testing_insert_membership(&id, &group.id).await.unwrap();
        assert_eq!(store.memberships().await.unwrap().len(), 1);
    }
    // 下次打开配置库时迁移把悬空引用清掉：连接按未分组读，连接本身一条不少。
    let suspended = group_service(&path);
    let (groups, members) = suspended.groups().await.unwrap();
    assert!(groups.is_empty(), "悬空分组不会凭空出现");
    assert_eq!(members.get(&id), None, "悬空引用按未分组读");
    assert_eq!(suspended.list().await.unwrap().len(), 1, "清理悬空引用不丢连接");

    let kept = suspended.save_group(None, "留下的组".into()).await.unwrap();
    suspended.assign_group(&id, Some(&kept.id)).await.unwrap();
    let outcome = suspended.delete(&id).await.unwrap();
    assert_eq!(outcome.connection.id, id);
    assert!(suspended.groups().await.unwrap().1.is_empty(), "删连接时成员关系一起清掉");
    assert_eq!(suspended.groups().await.unwrap().0.len(), 1, "分组本身保留");
    let _ = std::fs::remove_dir_all(dir);
}

/// R6：保存三条 SQLite 连接（名称按文件名：a/b/c.sqlite），返回 id。
async fn three_connections(service: &Service, dir: &Path) -> Vec<String> {
    let mut ids = Vec::new();
    for name in ["a", "b", "c"] {
        let db = dir.join(format!("{name}.sqlite"));
        sqlite_fixture(&db).await;
        let mut draft = ConnectionDraft::blank(Engine::Sqlite);
        draft.file_path = db.display().to_string();
        ids.push(service.save(draft, SecretInput::default()).await.unwrap().connection.id);
    }
    ids
}

fn listed(rows: &[super::ConnectionRecord]) -> Vec<String> {
    rows.iter().map(|row| row.saved.id.clone()).collect()
}

#[tokio::test]
async fn reordered_connections_and_groups_keep_their_order_after_reopening() {
    let dir = temp_workspace();
    let path = dir.join("connections.sqlite");
    let service = group_service(&path);
    let ids = three_connections(&service, &dir).await;
    assert_eq!(listed(&service.list().await.unwrap()), ids, "新建的连接排在最后");
    let (a, b, c) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
    service.reorder_connections(None, &[c.clone(), a.clone(), b.clone()]).await.unwrap();
    assert_eq!(listed(&service.list().await.unwrap()), [c.clone(), a.clone(), b.clone()]);

    let first = service.save_group(None, "shop".into()).await.unwrap();
    let second = service.save_group(None, "demo-uat".into()).await.unwrap();
    // 拖到分组里的某个位置：归入该组并按给定顺序排列。
    service.reorder_connections(Some(&second.id), &[b.clone(), c.clone()]).await.unwrap();
    service.reorder_groups(&[second.id.clone(), first.id.clone()]).await.unwrap();
    // 移到另一个分组时排到它的末尾。
    service.assign_group(&a, Some(&second.id)).await.unwrap();

    let reopened = group_service(&path);
    let (groups, members) = reopened.groups().await.unwrap();
    let group_ids: Vec<&str> = groups.iter().map(|group| group.id.as_str()).collect();
    assert_eq!(group_ids, [second.id.as_str(), first.id.as_str()], "分组顺序重开后保持");
    let rows = listed(&reopened.list().await.unwrap());
    let layout = super::groups::layout_groups(&groups, &members, &rows);
    assert_eq!(layout.groups[0].1, [b.clone(), c.clone(), a.clone()], "组内顺序重开后保持");
    assert!(layout.groups[1].1.is_empty() && layout.ungrouped.is_empty());

    assert!(reopened.reorder_connections(None, &["missing".to_owned()]).await.is_err(), "未知连接整体拒绝");
    assert!(reopened.reorder_connections(Some("missing"), std::slice::from_ref(&a)).await.is_err());
    assert!(reopened.reorder_groups(&["missing".to_owned()]).await.is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn legacy_store_without_positions_is_migrated_in_name_order() {
    let dir = temp_workspace();
    let path = dir.join("connections.sqlite");
    // 旧版配置库：connections 没有 position 列，插入顺序与名称顺序不同。
    {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true))
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE connections (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, engine TEXT NOT NULL, env TEXT NOT NULL,
                host TEXT, port INTEGER, database_name TEXT, username TEXT, file_path TEXT,
                tls_mode TEXT, tls_server_name TEXT, ca_mode TEXT, ca_file TEXT, client_cert TEXT, client_key TEXT,
                ssh_host TEXT, ssh_port INTEGER, ssh_user TEXT, ssh_auth TEXT, ssh_key_path TEXT,
                password_saved INTEGER NOT NULL, ssh_password_saved INTEGER NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (id, name) in [("x1", "orders"), ("x2", "billing"), ("x3", "shop")] {
            sqlx::query("INSERT INTO connections (id, name, engine, env, file_path, password_saved, ssh_password_saved) VALUES (?1, ?2, 'sqlite', 'none', '/tmp/x.sqlite', 0, 0)")
                .bind(id)
                .bind(name)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;
    }
    let service = group_service(&path);
    assert_eq!(listed(&service.list().await.unwrap()), ["x2", "x1", "x3"], "按名称初始化顺序");
    // 再次打开不会重新初始化：手动顺序保持。
    service.reorder_connections(None, &["x3".to_owned(), "x2".to_owned(), "x1".to_owned()]).await.unwrap();
    let reopened = group_service(&path);
    assert_eq!(listed(&reopened.list().await.unwrap()), ["x3", "x2", "x1"]);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn export_then_import_restores_groups_and_order() {
    let dir = temp_workspace();
    let source_path = dir.join("source.sqlite");
    let service = group_service(&source_path);
    let ids = three_connections(&service, &dir).await;
    let (a, b, c) = (ids[0].clone(), ids[1].clone(), ids[2].clone());
    let group = service.save_group(None, "demo-uat".into()).await.unwrap();
    service.reorder_connections(Some(&group.id), &[c.clone(), a.clone()]).await.unwrap();
    service.set_group_collapsed(&group.id, true).await.unwrap();
    let export_path = dir.join("export.json");
    service.export_connections(None, None, &export_path).await.unwrap();

    let target = group_service(&dir.join("target.sqlite"));
    let parsed = target.import_file(&export_path, None).await.unwrap();
    assert_eq!(parsed.groups.len(), 1);
    let mut imported = Vec::new();
    for row in &parsed.connections {
        let outcome = target.save(redraft(row), SecretInput::default()).await.unwrap();
        imported.push(outcome.connection.id);
    }
    target.restore_import_layout(&parsed.groups, &imported).await.unwrap();
    let (groups, members) = target.groups().await.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "demo-uat");
    assert!(groups[0].collapsed);
    let layout = super::groups::layout_groups(&groups, &members, &listed(&target.list().await.unwrap()));
    assert_eq!(layout.groups[0].1, [c.clone(), a.clone()], "组内顺序保留");
    assert_eq!(layout.ungrouped, [b]);

    // 旧格式导出文件（没有分组）：仍能导入，按文件顺序排列，不改已有分组。
    let old = format!(
        "{{\"format\":\"rillsql-connections\",\"version\":1,\"connections\":[{}]}}",
        serde_json::to_string(&parsed.connections[1]).unwrap()
    );
    let old_path = dir.join("old.json");
    std::fs::write(&old_path, old).unwrap();
    let legacy = group_service(&dir.join("legacy.sqlite"));
    let parsed = legacy.import_file(&old_path, None).await.unwrap();
    assert!(parsed.groups.is_empty());
    let saved = legacy.save(redraft(&parsed.connections[0]), SecretInput::default()).await.unwrap();
    legacy.restore_import_layout(&parsed.groups, std::slice::from_ref(&saved.connection.id)).await.unwrap();
    assert_eq!(listed(&legacy.list().await.unwrap()), [saved.connection.id]);
    assert!(legacy.groups().await.unwrap().0.is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

fn temp_workspace() -> PathBuf {
    let path = std::env::temp_dir().join(format!("rillsql-conn-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    path
}


/// 真实的空 SQLite 库：随便写的字节会让 OpenFile 之后的 ReadSchema 失败。
async fn sqlite_fixture(path: &Path) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).create_if_missing(true))
        .await
        .unwrap();
    pool.close().await;
}

fn remote_draft(engine: Engine) -> ConnectionDraft {
    let mut draft = ConnectionDraft::blank(engine);
    draft.name = format!("{} 仓库", engine.label_zh());
    draft.host = "db.example.test".to_owned();
    draft.database = "app".to_owned();
    draft.username = "app_user".to_owned();
    draft.tls_mode = TlsMode::Verify;
    draft.save_password = true;
    draft
}

#[tokio::test]
async fn imported_profile_conflicts_protect_existing_route_and_credentials() {
    use super::store::{import_conflict, ImportConflictKind, ImportInsert};

    let dir = temp_workspace();
    let keyring = Arc::new(MemoryStore::default());
    let service = Service::new(dir.join("connections.sqlite"), keyring.clone());
    let mut draft = remote_draft(Engine::Postgres);
    let existing = service.save(draft.clone(), secrets("existing-secret", "", "")).await.unwrap().connection;
    let keys_before = keyring.dump();
    draft.id = Some(existing.id.clone());
    let result = service.insert_imported_connection(&draft).await.unwrap();
    assert!(matches!(result, ImportInsert::Conflict(conflict) if conflict.kind == ImportConflictKind::Duplicate));

    draft.host = "other.example.test".to_owned();
    let preview = model::normalize(&draft, String::new()).unwrap();
    let expected = import_conflict(&preview, &existing).unwrap();
    assert_eq!(expected.kind, ImportConflictKind::NameTaken);
    assert_eq!(expected.existing_target, "db.example.test:5432/app");
    assert_eq!(service.insert_imported_connection(&draft).await.unwrap(), ImportInsert::Conflict(expected));
    draft.name = "Second host".to_owned();
    assert_eq!(service.insert_imported_connection(&draft).await.unwrap(), ImportInsert::Inserted);
    let rows = service.list().await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row.saved == existing));
    let inserted = rows.iter().find(|row| row.saved.name == draft.name).unwrap();
    assert_ne!(inserted.saved.id, existing.id);
    assert_eq!(inserted.saved.host.as_deref(), Some("other.example.test"));
    assert!(!inserted.saved.password_saved);
    assert_eq!(keyring.dump(), keys_before);

    let mut legacy = existing.clone();
    legacy.host = Some("mongodb://reader:old-secret@db.internal:27017/db?x=private".to_owned());
    let conflict = import_conflict(&preview, &legacy).unwrap();
    assert_eq!(conflict.existing_target, "db.internal:27017/app");
    assert!(!format!("{conflict:?}").contains("old-secret"));

    let mut unsafe_host = draft.clone();
    unsafe_host.host = "mongodb://user:sample-secret@host/db".to_owned();
    let error = service.insert_imported_connection(&unsafe_host).await.unwrap_err();
    assert!(!error.message().contains("sample-secret"));
    assert!(!String::from_utf8_lossy(&persisted_bytes(service.config_path())).contains("sample-secret"));

    draft.name = "Other name, same profile".to_owned();
    assert!(matches!(service.insert_imported_connection(&draft).await.unwrap(), ImportInsert::Conflict(conflict) if conflict.kind == ImportConflictKind::Duplicate));
    draft.ssh_on = true;
    draft.ssh_host = "bastion.example.test".to_owned();
    draft.ssh_user = "tunnel".to_owned();
    draft.ssh_auth = SshAuthKind::Password;
    assert_eq!(service.insert_imported_connection(&draft).await.unwrap(), ImportInsert::Inserted);
}

#[test]
fn imported_profile_conflict_never_displays_legacy_uri_userinfo() {
    use super::store::import_conflict;

    let mut candidate = model::normalize(&remote_draft(Engine::Mongodb), String::new()).unwrap();
    let mut existing = candidate.clone();
    for (uri, expected) in [
        ("mongodb://reader:secret-sentinel;part@db.example.test:27017/db", "db.example.test:27017"),
        ("mongodb://reader:secret-sentinel;part@db.example.test:not-a-port/db", "（已隐藏连接参数）"),
        ("mongodb://reader:secret-sentinel/part@db.example.test/db", "（已隐藏连接参数）"),
        ("mongodb://reader:secret-sentinel?part@db.example.test/db", "（已隐藏连接参数）"),
        ("mongodb://reader:secret-sentinel;part", "（已隐藏连接参数）"),
    ] {
        candidate.name = uri.to_owned();
        existing.name = uri.to_owned();
        existing.host = Some(uri.to_owned());
        let conflict = import_conflict(&candidate, &existing).unwrap();
        assert_eq!(conflict.existing_name, expected);
        assert_eq!(conflict.existing_target, format!("{expected}/app"));
        assert!(!format!("{conflict:?}").contains("secret-sentinel"));
    }
}

#[tokio::test]
async fn imported_profiles_from_concurrent_services_commit_once() {
    use super::store::{ImportConflictKind, ImportInsert};

    let dir = temp_workspace();
    let config = dir.join("connections.sqlite");
    let first = group_service(&config);
    let second = group_service(&config);
    first.list().await.unwrap();
    second.list().await.unwrap();
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    let target = dir.join("never-opened.sqlite");
    draft.file_path = target.display().to_string();
    let (one, two) = tokio::join!(first.insert_imported_connection(&draft), second.insert_imported_connection(&draft));
    let outcomes = [one.unwrap(), two.unwrap()];
    assert_eq!(outcomes.iter().filter(|result| **result == ImportInsert::Inserted).count(), 1);
    assert!(outcomes.iter().any(|result| matches!(result, ImportInsert::Conflict(conflict) if conflict.kind == ImportConflictKind::Duplicate)));
    assert_eq!(first.list().await.unwrap().len(), 1);
    assert!(!target.exists());
}

#[tokio::test]
async fn imported_profile_write_failure_isolated_from_prior_commit_and_retry() {
    use super::store::ImportInsert;

    let dir = temp_workspace();
    let config = dir.join("connections.sqlite");
    let service = group_service(&config);
    let first = remote_draft(Engine::Postgres);
    assert_eq!(service.insert_imported_connection(&first).await.unwrap(), ImportInsert::Inserted);

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&config)).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_one BEFORE INSERT ON connections WHEN NEW.name = 'retry' BEGIN SELECT RAISE(ABORT, 'failure'); END")
        .execute(&pool).await.unwrap();
    let mut second = first.clone();
    second.name = "retry".to_owned();
    second.database = "other".to_owned();
    assert!(service.insert_imported_connection(&second).await.is_err());
    assert_eq!(service.list().await.unwrap().len(), 1);
    sqlx::query("DROP TRIGGER fail_one").execute(&pool).await.unwrap();
    assert!(matches!(service.insert_imported_connection(&first).await.unwrap(), ImportInsert::Conflict(_)));
    second.env = "missing-tag".to_owned();
    assert_eq!(service.insert_imported_connection(&second).await.unwrap(), ImportInsert::MissingEnvironment);
    second.env = "prod".to_owned();
    service.save_tag(Some("prod".to_owned()), "原生产标签".to_owned(), "info".to_owned()).await.unwrap();
    assert_eq!(service.insert_imported_connection(&second).await.unwrap(), ImportInsert::MissingEnvironment);
    service.save_tag(Some("prod".to_owned()), "生产".to_owned(), "prod".to_owned()).await.unwrap();
    assert_eq!(service.insert_imported_connection(&second).await.unwrap(), ImportInsert::Inserted);
    assert_eq!(service.list().await.unwrap().len(), 2);
}

fn secrets(password: &str, ssh_password: &str, passphrase: &str) -> SecretInput {
    SecretInput {
        password: Some(Secret::new(password)),
        ssh_password: Some(Secret::new(ssh_password)),
        ssh_passphrase: Some(Secret::new(passphrase)),
        save_password: true,
    }
}

fn assert_secret_absent(blob: &str, input: &SecretInput) {
    assert!(leaked_secret(blob, input).is_none(), "{blob}");
}

struct CountingAuth {
    calls: usize,
}

impl Authenticator for CountingAuth {
    fn authenticate(&mut self) -> Result<(), String> {
        self.calls += 1;
        Ok(())
    }
}

struct ScriptSsh {
    fingerprint: Mutex<String>,
    auth_calls: AtomicUsize,
    tunnel_host: Mutex<String>,
    tunnel_port: Mutex<u16>,
}

impl ScriptSsh {
    fn new(fingerprint: &str) -> Self {
        Self {
            fingerprint: Mutex::new(fingerprint.to_owned()),
            auth_calls: AtomicUsize::new(0),
            tunnel_host: Mutex::new(String::new()),
            tunnel_port: Mutex::new(0),
        }
    }
}

#[async_trait::async_trait]
impl SshProbe for ScriptSsh {
    async fn presented_key(&self, _ssh: &model::SshSettings) -> Result<hostkey::PresentedKey, StageError> {
        Ok(hostkey::PresentedKey {
            algorithm: "ssh-ed25519".to_owned(),
            fingerprint: self.fingerprint.lock().expect("fp").clone(),
        })
    }

    async fn authenticate(&self, _ssh: &model::SshSettings, _password: Option<&str>, _passphrase: Option<&str>) -> Result<String, StageError> {
        self.auth_calls.fetch_add(1, Ordering::SeqCst);
        Ok("密码认证成功".to_owned())
    }

    async fn open_tunnel(&self, db_host: &str, db_port: u16, tls_server_name: &str, bastion_host: &str) -> Result<String, StageError> {
        assert_ne!(db_host, "127.0.0.1");
        assert_ne!(db_host, bastion_host);
        assert_ne!(tls_server_name, "127.0.0.1");
        assert_ne!(tls_server_name, bastion_host);
        *self.tunnel_host.lock().expect("host") = db_host.to_owned();
        *self.tunnel_port.lock().expect("port") = db_port;
        Ok(format!("127.0.0.1:1 → {db_host}:{db_port}（每条本地连接单独一条 direct-tcpip）"))
    }
}

struct ScriptDb {
    fail_tls: bool,
    tls_calls: AtomicUsize,
    auth_calls: AtomicUsize,
    version_calls: AtomicUsize,
    seen_password: Mutex<Option<String>>,
    seen_transport: Mutex<Option<String>>,
    seen_tls_name: Mutex<Option<String>>,
    seen_channel: Mutex<Option<String>>,
}

impl ScriptDb {
    fn new(fail_tls: bool) -> Self {
        Self {
            fail_tls,
            tls_calls: AtomicUsize::new(0),
            auth_calls: AtomicUsize::new(0),
            version_calls: AtomicUsize::new(0),
            seen_password: Mutex::new(None),
            seen_transport: Mutex::new(None),
            seen_tls_name: Mutex::new(None),
            seen_channel: Mutex::new(None),
        }
    }
}

#[async_trait::async_trait]
impl DatabaseProbe for ScriptDb {
    async fn check_tls(&self, route: &route::Route) -> Result<String, StageError> {
        self.tls_calls.fetch_add(1, Ordering::SeqCst);
        *self.seen_transport.lock().expect("transport") = Some(route.transport_host.clone());
        *self.seen_tls_name.lock().expect("name") = route.tls_server_name.clone();
        *self.seen_channel.lock().expect("channel") = route.channel_target_host.clone();
        if self.fail_tls {
            return Err(stages::fail(
                "证书签发给 localhost, 127.0.0.1，期望 db.example.test",
                "连接已终止。没有改用 localhost 身份校验，也没有降级为不验证证书或不加密后重试。",
            ));
        }
        let _ = route::on_tls_failure(route.tls_mode);
        Ok(format!("证书主机名 {} 已验证", route.tls_server_name.clone().unwrap_or_default()))
    }

    async fn authenticate(&self, _config: &model::SavedConnection, _route: &route::Route, password: &str) -> Result<String, StageError> {
        self.auth_calls.fetch_add(1, Ordering::SeqCst);
        *self.seen_password.lock().expect("password") = Some(password.to_owned());
        Ok("用户 app_user".to_owned())
    }

    async fn server_version(&self, config: &model::SavedConnection, _route: &route::Route) -> Result<String, StageError> {
        self.version_calls.fetch_add(1, Ordering::SeqCst);
        Ok(format!("{} 8.4.3", config.engine.label_zh()))
    }
}

#[test]
fn host_key_blocks_credentials_until_the_fingerprint_is_trusted() {
    let mut auth = CountingAuth { calls: 0 };
    let unconfirmed = hostkey::decide_host_key(None, "ssh-ed25519", "SHA256:new");
    assert!(matches!(unconfirmed, HostKeyDecision::Unconfirmed { .. }));
    assert!(hostkey::authenticate_after(&unconfirmed, &mut auth).is_err());
    let changed = hostkey::decide_host_key(Some("SHA256:saved"), "ssh-ed25519", "SHA256:other");
    let error = hostkey::authenticate_after(&changed, &mut auth).unwrap_err();
    assert!(error.contains("没有发送任何凭据"));
    assert_eq!(auth.calls, 0);
    let trusted = hostkey::decide_host_key(Some("SHA256:saved"), "ssh-ed25519", "SHA256:saved");
    assert!(hostkey::credentials_allowed(&trusted));
    hostkey::authenticate_after(&trusted, &mut auth).unwrap();
    assert_eq!(auth.calls, 1);
}

#[test]
fn tls_plans_keep_the_database_name_when_tcp_uses_the_forwarder() {
    let mut draft = remote_draft(Engine::Postgres);
    draft.ssh_on = true;
    draft.ssh_host = "bastion.example.com".to_owned();
    draft.ssh_user = "jump".to_owned();
    let saved = model::normalize(&draft, "pg".to_owned()).unwrap();
    let route = route::resolve_route(&saved, Some(52814)).unwrap();
    assert_eq!(route.transport_host, "127.0.0.1");
    assert_eq!(route.transport_port, 52814);
    assert_eq!(route.tls_server_name.as_deref(), Some("db.example.test"));
    assert_eq!(route::channel_target(&route), Some(("db.example.test".to_owned(), 5432)));
    assert_eq!(route.bastion_host.as_deref(), Some("bastion.example.com"));
    let mysql = route::mysql_tls_plan(&route);
    assert_eq!(mysql.tcp_host, "127.0.0.1");
    assert_eq!(mysql.hostname_override.as_deref(), Some("db.example.test"));
    assert!(!mysql.skip_domain_validation);
    assert!(!mysql.accept_invalid_certs);
    let postgres = route::postgres_tls_plan(&route).unwrap();
    assert_eq!(postgres.host, "db.example.test");
    assert_eq!(postgres.hostaddr, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    assert!(postgres.verify_hostname);
    assert!(matches!(route::on_tls_failure(TlsMode::Verify), Retry::Stop { .. }));
    let again = route::mysql_tls_plan(&route);
    assert_eq!(again, mysql);

    let direct = route::resolve_route(&model::normalize(&remote_draft(Engine::Mysql), "my".to_owned()).unwrap(), None).unwrap();
    let direct_mysql = route::mysql_tls_plan(&direct);
    assert!(direct_mysql.hostname_override.is_none());
    assert_eq!(direct_mysql.tcp_host, "db.example.test");
    let direct_pg = route::postgres_tls_plan(&direct).unwrap();
    assert!(direct_pg.hostaddr.is_none());
    assert_eq!(direct_pg.host, "db.example.test");
}

#[test]
fn sqlite_has_no_tls_and_mysql_stays_distinct_from_mariadb() {
    let mut sqlite = ConnectionDraft::blank(Engine::Sqlite);
    sqlite.file_path = "C:/data/notes.sqlite".to_owned();
    sqlite.tls_mode = TlsMode::Verify;
    sqlite.ssh_on = true;
    let saved = model::normalize(&sqlite, "file".to_owned()).unwrap();
    assert!(saved.tls.is_none());
    assert!(saved.ssh.is_none());
    assert_eq!(saved.env, "local");
    assert!(route::resolve_route(&saved, None).unwrap().tls_server_name.is_none());
    let mysql = model::normalize(&remote_draft(Engine::Mysql), "my".to_owned()).unwrap();
    let maria = model::normalize(&remote_draft(Engine::Mariadb), "ma".to_owned()).unwrap();
    assert_ne!(mysql.engine, maria.engine);
    assert_eq!(mysql.engine, Engine::Mysql);
    assert_eq!(maria.engine, Engine::Mariadb);
    assert!(crate::adapters::mysql::connect::version_note(Engine::Mysql, "10.11.6-MariaDB").contains("仍保持为 MySQL"));
    assert!(crate::adapters::mysql::connect::version_note(Engine::Mariadb, "8.4.3").contains("仍保持为 MariaDB"));
}

#[tokio::test]
async fn stages_stop_before_later_work() {
    struct Stop {
        calls: Vec<StageKind>,
    }
    #[async_trait::async_trait]
    impl StageRunner for Stop {
        async fn run_stage(&mut self, stage: StageKind) -> Result<String, StageError> {
            self.calls.push(stage);
            if stage == StageKind::Tls {
                return Err(stages::fail("证书主机名不匹配", "不会关闭验证后重试"));
            }
            Ok("ok".to_owned())
        }
    }
    let mut draft = remote_draft(Engine::Postgres);
    draft.ssh_on = true;
    draft.ssh_host = "bastion.example.com".to_owned();
    draft.ssh_user = "jump".to_owned();
    let saved = model::normalize(&draft, "pg".to_owned()).unwrap();
    let planned = stages::planned_stages(&saved);
    let mut runner = Stop { calls: Vec::new() };
    let report = stages::execute_stages(&planned, &mut runner).await;
    assert_eq!(report.status, TestStatus::Err);
    assert_eq!(runner.calls, vec![StageKind::SshHostIdentity, StageKind::SshAuthentication, StageKind::Tunnel, StageKind::Tls]);
    assert!(report.stages.iter().any(|stage| stage.kind == StageKind::DatabaseAuthentication && stage.status == StageStatus::Skipped));
    assert!(report.stages.iter().any(|stage| stage.kind == StageKind::ServerVersion && stage.message == "未执行"));
}

#[tokio::test]
async fn each_local_accept_opens_one_channel_to_the_database() {
    let forwarder = Forwarder::bind().await.unwrap();
    let port = forwarder.local_port().unwrap();
    let opener = Arc::new(RecordingOpener::new());
    let task_opener = opener.clone();
    let serve = tokio::spawn(async move {
        forwarder
            .serve_n(task_opener, "10.1.2.3", 5432, "db.example.test", "bastion.example.com", 2)
            .await
            .unwrap();
    });
    let first = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let second = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    serve.await.unwrap();
    drop((first, second));
    let opens = opener.opens.lock().expect("opens").clone();
    assert_eq!(opens.len(), 2);
    assert_ne!(opens[0].id, opens[1].id);
    assert!(opens.iter().all(|item| item.host == "10.1.2.3" && item.port == 5432));
}

#[tokio::test]
async fn saved_config_survives_restart_and_delete_keeps_the_sqlite_file() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let database = dir.join("notes.sqlite");
    std::fs::write(&database, b"sqlite-bytes").unwrap();
    let secret_store = Arc::new(MemoryStore::default());
    let input = secrets("db-secret-alpha", "ssh-secret-beta", "key-pass-gamma");
    let service = Service::new(config_path.clone(), secret_store.clone());
    let mut draft = remote_draft(Engine::Postgres);
    draft.ssh_on = true;
    draft.ssh_host = "bastion.example.com".to_owned();
    draft.ssh_port = "22".to_owned();
    draft.ssh_user = "jump".to_owned();
    draft.ssh_auth = SshAuthKind::Password;
    let saved = service.save(draft, input.clone()).await.unwrap();
    assert!(saved.connection.password_saved);
    assert!(saved.connection.ssh_password_saved);
    let mut file = ConnectionDraft::blank(Engine::Sqlite);
    file.file_path = database.display().to_string();
    file.name = "笔记".to_owned();
    let file_saved = service.save(file, SecretInput::default()).await.unwrap();
    drop(service);

    let reopened = Service::new(config_path.clone(), secret_store.clone());
    let listed = reopened.list().await.unwrap();
    assert_eq!(listed.len(), 2);
    let blob = String::from_utf8_lossy(&persisted_bytes(&config_path)).into_owned();
    assert_secret_absent(&blob, &input);
    assert_secret_absent(&reopened.logs().join("\n"), &input);
    let dumped = secret_store.dump();
    assert!(dumped.iter().any(|(account, value)| account.ends_with(":password") && value == "db-secret-alpha"));
    assert!(dumped.iter().any(|(account, value)| account.ends_with(":ssh-password") && value == "ssh-secret-beta"));
    assert!(dumped.iter().all(|(_, value)| value != "key-pass-gamma"));

    let deleted = reopened.delete(&file_saved.connection.id).await.unwrap();
    assert!(!deleted.database_file_removed);
    assert!(database.is_file());
    assert!(std::fs::read(&database).unwrap() == b"sqlite-bytes");
    assert!(reopened.list().await.unwrap().iter().all(|item| item.saved.engine != Engine::Sqlite));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn unavailable_keyring_keeps_the_typed_password_out_of_config() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let service = Service::new(config_path.clone(), Arc::new(UnavailableStore));
    let input = secrets("typed-db-secret", "typed-ssh-secret", "typed-passphrase");
    let saved = service.save(remote_draft(Engine::Mysql), input.clone()).await.unwrap();
    assert!(!saved.connection.password_saved);
    assert!(saved.note.as_deref().unwrap_or("").contains("没有写入配置"));
    let json = serde_json::to_string(&saved.connection).unwrap();
    assert_secret_absent(&json, &input);
    assert_secret_absent(&String::from_utf8_lossy(&persisted_bytes(&config_path)), &input);
    assert_secret_absent(&service.logs().join("\n"), &input);

    let probe = Arc::new(ScriptDb::new(false));
    let ssh = Arc::new(ScriptSsh::new("SHA256:unused"));
    let probed = Service::with_probes(
        config_path,
        Arc::new(UnavailableStore),
        Probes {
            ssh: Some(ssh),
            database: Some(probe.clone()),
            sqlite: None,
            health: None,
        },
    );
    let mut draft = remote_draft(Engine::Mysql);
    draft.id = Some(saved.connection.id.clone());
    probed.save(draft, SecretInput { save_password: false, ..input.clone() }).await.unwrap();
    let report = probed.test(&saved.connection.id, input.clone()).await.unwrap();
    assert_eq!(report.status, TestStatus::Ok);
    assert_eq!(probe.seen_password.lock().expect("pw").as_deref(), Some("typed-db-secret"));
    assert_secret_absent(&probed.logs().join("\n"), &input);
    assert_eq!(probe.seen_transport.lock().expect("t").as_deref(), Some("db.example.test"));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn tls_failure_skips_authentication_and_uses_the_database_name_over_ssh() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let store = Arc::new(MemoryStore::default());
    let probe = Arc::new(ScriptDb::new(true));
    let ssh = Arc::new(ScriptSsh::new("SHA256:trusted"));
    let service = Service::with_probes(
        config_path,
        store.clone(),
        Probes {
            ssh: Some(ssh.clone()),
            database: Some(probe.clone()),
            sqlite: None,
            health: None,
        },
    );
    let mut draft = remote_draft(Engine::Postgres);
    draft.ssh_on = true;
    draft.ssh_host = "bastion.example.com".to_owned();
    draft.ssh_user = "jump".to_owned();
    draft.ssh_auth = SshAuthKind::Password;
    let input = secrets("db-secret-alpha", "ssh-secret-beta", "key-pass-gamma");
    let saved = service.save(draft, input).await.unwrap();
    service.confirm_host_key(&saved.connection.id, "SHA256:missing").await.unwrap_err();
    let waiting = service.test(&saved.connection.id, SecretInput::default()).await.unwrap();
    assert_eq!(waiting.status, TestStatus::Wait);
    assert_eq!(ssh.auth_calls.load(Ordering::SeqCst), 0);
    assert_eq!(probe.auth_calls.load(Ordering::SeqCst), 0);
    service.confirm_host_key(&saved.connection.id, &waiting.fingerprint.unwrap()).await.unwrap();
    let failed = service.test(&saved.connection.id, SecretInput::default()).await.unwrap();
    assert_eq!(failed.status, TestStatus::Err);
    assert_eq!(probe.tls_calls.load(Ordering::SeqCst), 1);
    assert_eq!(probe.auth_calls.load(Ordering::SeqCst), 0);
    assert_eq!(probe.version_calls.load(Ordering::SeqCst), 0);
    assert_eq!(probe.seen_transport.lock().expect("t").as_deref(), Some("127.0.0.1"));
    assert_eq!(probe.seen_tls_name.lock().expect("n").as_deref(), Some("db.example.test"));
    assert_eq!(probe.seen_channel.lock().expect("c").as_deref(), Some("db.example.test"));
    assert_eq!(ssh.tunnel_host.lock().expect("h").as_str(), "db.example.test");
    assert_eq!(*ssh.tunnel_port.lock().expect("p"), 5432);
    assert!(failed.stages.iter().any(|stage| stage.kind == StageKind::DatabaseAuthentication && stage.status == StageStatus::Skipped));
    *ssh.fingerprint.lock().expect("fp") = "SHA256:changed".to_owned();
    let calls = ssh.auth_calls.load(Ordering::SeqCst);
    let changed = service.test(&saved.connection.id, SecretInput::default()).await.unwrap();
    assert_eq!(changed.status, TestStatus::Err);
    assert!(changed.hint.unwrap_or_default().contains("没有发送任何凭据"));
    assert_eq!(ssh.auth_calls.load(Ordering::SeqCst), calls);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn deleting_one_connection_keeps_a_shared_host_key_and_does_not_create_a_missing_sqlite_file() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let service = Service::new(config_path, Arc::new(MemoryStore::default()));
    let mut first = remote_draft(Engine::Mysql);
    first.ssh_on = true;
    first.ssh_host = "bastion.example.com".to_owned();
    first.ssh_user = "jump".to_owned();
    first.save_password = false;
    let mut second = first.clone();
    second.name = "第二台".to_owned();
    second.host = "other.example.test".to_owned();
    let left = service.save(first, SecretInput::default()).await.unwrap();
    let right = service.save(second, SecretInput::default()).await.unwrap();
    service
        .confirm_host_key(&left.connection.id, "nope")
        .await
        .unwrap_err();
    let ssh = Arc::new(ScriptSsh::new("SHA256:shared"));
    let probed = Service::with_probes(service.config_path().to_path_buf(), Arc::new(MemoryStore::default()), Probes {
        ssh: Some(ssh),
        database: None,
        sqlite: None,
        health: None,
    });
    // 主机密钥存在另一份配置库里，这里直接写入当前库。
    let store = super::store::Store::open(service.config_path()).await.unwrap();
    store.save_host_key("bastion.example.com", 22, "ssh-ed25519", "SHA256:shared").await.unwrap();
    drop(store);
    probed.delete(&left.connection.id).await.unwrap();
    let store = super::store::Store::open(service.config_path()).await.unwrap();
    assert_eq!(store.host_key("bastion.example.com", 22).await.unwrap().as_deref(), Some("SHA256:shared"));
    probed.delete(&right.connection.id).await.unwrap();
    assert!(store.host_key("bastion.example.com", 22).await.unwrap().is_none());

    let missing = dir.join("missing.sqlite");
    let mut file = ConnectionDraft::blank(Engine::Sqlite);
    file.file_path = missing.display().to_string();
    let saved = probed.save(file, SecretInput::default()).await.unwrap();
    let report = probed.test(&saved.connection.id, SecretInput::default()).await.unwrap();
    assert_eq!(report.status, TestStatus::Err);
    assert_eq!(report.fail_stage.as_deref(), Some(StageKind::OpenFile.label_zh()));
    assert!(report.stages.iter().any(|stage| stage.kind == StageKind::ReadSchema && stage.status == StageStatus::Skipped));
    assert!(!Path::new(&missing).exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn focusing_another_postgres_database_does_not_rewrite_the_saved_config() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let probe = Arc::new(RememberDatabase::default());
    let service = Service::with_probes(
        config_path,
        Arc::new(MemoryStore::default()),
        Probes {
            ssh: None,
            database: Some(probe.clone()),
            sqlite: None,
            health: None,
        },
    );
    let saved = service.save(remote_draft(Engine::Postgres), secrets("db-secret-alpha", "", "")).await.unwrap();
    let id = saved.connection.id.clone();
    assert!(service.open(&id, SecretInput::default()).await.unwrap().connected);

    let missing = service.focus_database(&id, "missing").await.unwrap_err();
    assert!(missing.contains("数据库不存在"), "{missing}");
    assert!(missing.contains("原来的会话还在"), "{missing}");
    assert!(service.is_connected(&id));

    service.focus_database(&id, "rillsql").await.unwrap();
    assert!(service.is_connected(&id));
    let listed = service.list().await.unwrap();
    assert_eq!(listed[0].saved.database.as_deref(), Some("app"));
    assert_eq!(probe.seen.lock().expect("seen").as_slice(), ["app", "missing", "rillsql"]);
    service.disconnect(&id);
    let closed = service.focus_database(&id, "rillsql").await.unwrap_err();
    assert!(closed.contains("还没有打开"), "{closed}");

    let mysql = service.save(remote_draft(Engine::Mysql), secrets("db-secret-alpha", "", "")).await.unwrap();
    let rejected = service.focus_database(&mysql.connection.id, "other").await.unwrap_err();
    assert!(rejected.contains("只有 PostgreSQL"), "{rejected}");
    assert_eq!(service.focus_database(&id, "  ").await.unwrap_err(), "需要数据库名。");
    let idle = service.focus_database("missing-id", "rillsql").await.unwrap_err();
    assert!(idle.contains("找不到这条连接配置") || idle.contains("还没有打开"), "{idle}");
    let _ = std::fs::remove_dir_all(dir);
}

#[derive(Default)]
struct RememberDatabase {
    seen: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl DatabaseProbe for RememberDatabase {
    async fn check_tls(&self, route: &route::Route) -> Result<String, StageError> {
        Ok(format!("证书主机名 {} 已验证", route.tls_server_name.clone().unwrap_or_default()))
    }

    async fn authenticate(&self, config: &model::SavedConnection, _route: &route::Route, _password: &str) -> Result<String, StageError> {
        let database = config.database.clone().unwrap_or_default();
        self.seen.lock().expect("seen").push(database.clone());
        if database == "missing" {
            return Err(stages::fail("数据库不存在", "没有改连。"));
        }
        Ok("用户 app_user".to_owned())
    }

    async fn server_version(&self, config: &model::SavedConnection, _route: &route::Route) -> Result<String, StageError> {
        Ok(format!("{} 16", config.engine.label_zh()))
    }
}

/// 钥匙串不可用（或选择不保存密码）时，连接时手输的密码只在本次运行的内存里：
/// 切换数据库直接复用它；删除或重新保存连接后作废；始终不进配置文件。
#[tokio::test]
async fn a_typed_password_is_remembered_for_this_run_only() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let probe = Arc::new(RememberDatabase::default());
    let service = Service::with_probes(
        config_path.clone(),
        Arc::new(UnavailableStore),
        Probes { ssh: None, database: Some(probe.clone()), sqlite: None, health: None },
    );
    let typed = secrets("typed-only-secret", "", "");
    let saved = service.save(remote_draft(Engine::Postgres), SecretInput { save_password: false, ..typed.clone() }).await.unwrap();
    let id = saved.connection.id.clone();
    assert!(!saved.connection.password_saved);

    // 没有密码：在网络之前就停在认证阶段，错误码让界面直接问密码。
    let missing = service.open(&id, SecretInput::default()).await.unwrap();
    assert!(!missing.connected);
    assert_eq!(missing.report.code.as_deref(), Some(super::error_codes::CONN_PASSWORD_REQUIRED));
    assert!(!service.remembers_password(&id));

    assert!(service.open(&id, typed.clone()).await.unwrap().connected);
    assert!(service.remembers_password(&id));
    // 切换数据库不再带密码也能连上：以前这里会报“请填写数据库密码”。
    service.focus_database(&id, "rillsql").await.unwrap();
    assert_eq!(probe.seen.lock().expect("seen").as_slice(), ["app", "rillsql"]);
    assert_secret_absent(&String::from_utf8_lossy(&persisted_bytes(&config_path)), &typed);
    assert_secret_absent(&service.logs().join("\n"), &typed);

    // 重新保存（配置可能变了）后作废，下次连接重新要密码。
    let mut draft = remote_draft(Engine::Postgres);
    draft.id = Some(id.clone());
    service.save(draft, SecretInput { save_password: false, ..SecretInput::default() }).await.unwrap();
    assert!(!service.remembers_password(&id));
    assert!(service.open(&id, typed.clone()).await.unwrap().connected);
    service.delete(&id).await.unwrap();
    assert!(!service.remembers_password(&id), "删除连接一并忘掉手输的密码");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn stored_password_is_reused_without_being_copied_into_the_config() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let secret_store = Arc::new(MemoryStore::default());
    let probe = Arc::new(ScriptDb::new(false));
    let service = Service::with_probes(
        config_path.clone(),
        secret_store.clone(),
        Probes {
            ssh: None,
            database: Some(probe.clone()),
            sqlite: None,
            health: None,
        },
    );
    let input = secrets("db-secret-alpha", "", "");
    let saved = service.save(remote_draft(Engine::Mariadb), input.clone()).await.unwrap();
    assert_eq!(saved.connection.engine, Engine::Mariadb);
    assert_eq!(saved.connection.env, "dev");
    let report = service.test(&saved.connection.id, SecretInput::default()).await.unwrap();
    assert_eq!(report.status, TestStatus::Ok);
    assert_eq!(report.summary.as_deref(), Some("MariaDB 8.4.3"));
    assert_eq!(probe.seen_password.lock().expect("pw").as_deref(), Some("db-secret-alpha"));
    assert_secret_absent(&String::from_utf8_lossy(&persisted_bytes(&config_path)), &input);
    let opened = service.open(&saved.connection.id, SecretInput::default()).await.unwrap();
    assert!(opened.connected);
    assert!(service.is_connected(&saved.connection.id));
    service.disconnect(&saved.connection.id);
    assert!(!service.is_connected(&saved.connection.id));
    let _ = std::fs::remove_dir_all(dir);
}

fn assert_not_verified(message: &str) {
    assert!(!message.contains("已核对"), "{message}");
    assert!(message.contains("没有核对"), "{message}");
    assert!(message.contains("已加密"), "{message}");
}

#[tokio::test]
async fn only_verified_tls_success_says_the_certificate_was_checked() {
    let mut require = remote_draft(Engine::Mysql);
    require.tls_mode = TlsMode::Require;
    let require = model::normalize(&require, "require".to_owned()).unwrap();
    let require_ok = super::service::report_canned_remote(require.clone(), super::service::CannedRemote::Connected).await;
    assert_eq!(require_ok.status, TestStatus::Ok);
    let require_tls_ok = require_ok.stages.iter().find(|stage| stage.kind == StageKind::Tls).unwrap();
    assert_eq!(require_tls_ok.label, "加密连接");
    assert!(!require_tls_ok.label.contains("核对证书"));
    assert_eq!(require_tls_ok.message, "已加密，但没有核对证书和主机名");
    assert_not_verified(&require_tls_ok.message);

    let require_auth = super::service::report_canned_remote(require, super::service::CannedRemote::AuthenticationFailed).await;
    assert_eq!(require_auth.status, TestStatus::Err);
    assert_eq!(require_auth.fail_stage.as_deref(), Some(StageKind::DatabaseAuthentication.label_zh()));
    let require_tls = require_auth.stages.iter().find(|stage| stage.kind == StageKind::Tls).unwrap();
    assert_eq!(require_tls.status, StageStatus::Ok);
    assert_eq!(require_tls.label, "加密连接");
    assert!(!require_tls.label.contains("核对证书"));
    assert_not_verified(&require_tls.message);

    let verify = model::normalize(&remote_draft(Engine::Postgres), "verify".to_owned()).unwrap();
    let verify_ok = super::service::report_canned_remote(verify.clone(), super::service::CannedRemote::Connected).await;
    let verify_tls_ok = verify_ok.stages.iter().find(|stage| stage.kind == StageKind::Tls).unwrap();
    assert_eq!(verify_tls_ok.label, "加密连接并核对证书");
    assert_eq!(verify_tls_ok.message, "已核对证书，主机名 db.example.test 与证书一致");
    let verify_auth = super::service::report_canned_remote(verify, super::service::CannedRemote::AuthenticationFailed).await;
    let verify_tls = verify_auth.stages.iter().find(|stage| stage.kind == StageKind::Tls).unwrap();
    assert_eq!(verify_tls.status, StageStatus::Ok);
    assert_eq!(verify_tls.label, "加密连接并核对证书");
    assert_eq!(verify_tls.message, "已核对证书，主机名 db.example.test 与证书一致");
    assert_eq!(
        verify_auth
            .stages
            .iter()
            .find(|stage| stage.kind == StageKind::DatabaseAuthentication)
            .unwrap()
            .status,
        StageStatus::Err
    );
}

#[tokio::test]
async fn missing_password_does_not_mark_network_or_tls_successful() {
    let dir = temp_workspace();
    let service = Service::new(dir.join("connections.sqlite"), Arc::new(MemoryStore::default()));
    for (engine, mode) in [(Engine::Postgres, TlsMode::Verify), (Engine::Mysql, TlsMode::Require)] {
        let mut draft = remote_draft(engine);
        draft.tls_mode = mode;
        draft.save_password = false;
        let saved = service.save(draft, SecretInput::default()).await.unwrap();
        let report = service.test(&saved.connection.id, SecretInput::default()).await.unwrap();
        assert_eq!(report.status, TestStatus::Err, "{mode:?}");
        assert_eq!(report.fail_stage.as_deref(), Some(StageKind::DatabaseAuthentication.label_zh()));
        for kind in [StageKind::Network, StageKind::Tls] {
            let stage = report.stages.iter().find(|stage| stage.kind == kind).unwrap();
            assert_ne!(stage.status, StageStatus::Ok, "{mode:?} {kind:?} {}", stage.message);
            assert!(!stage.message.contains("已加密"), "{mode:?} {}", stage.message);
            assert!(!stage.message.contains("已核对"), "{mode:?} {}", stage.message);
        }
        let tls = report.stages.iter().find(|stage| stage.kind == StageKind::Tls).unwrap();
        if mode == TlsMode::Require {
            assert!(!tls.label.contains("核对证书"), "{}", tls.label);
        }
        assert_eq!(
            report
                .stages
                .iter()
                .find(|stage| stage.kind == StageKind::DatabaseAuthentication)
                .unwrap()
                .status,
            StageStatus::Err
        );
        assert_eq!(
            report.stages.iter().find(|stage| stage.kind == StageKind::ServerVersion).unwrap().status,
            StageStatus::Skipped
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn users_keep_their_own_environment_tags() {
    let dir = temp_workspace();
    let path = dir.join("connections.sqlite");
    let service = Service::new(path.clone(), Arc::new(MemoryStore::default()));
    let tags = service.list_tags().await.unwrap();
    assert_eq!(
        tags.iter().map(|tag| (tag.id.as_str(), tag.label.as_str(), tag.tone.as_str())).collect::<Vec<_>>(),
        vec![("dev", "开发", "dev"), ("test", "测试", "test"), ("prod", "生产", "prod"), ("local", "本地", "local")]
    );

    let renamed = service.save_tag(Some("dev".into()), " 开发环境 ".into(), "prod".into()).await.unwrap();
    assert_eq!(renamed.id, "dev");
    assert_eq!(renamed.label, "开发环境");
    assert_eq!(renamed.tone, "prod");
    assert!(service.save_tag(None, "开发环境".into(), "dev".into()).await.unwrap_err().message().contains("同名"));
    assert!(service.save_tag(None, "  ".into(), "dev".into()).await.unwrap_err().message().contains("请填写"));
    assert!(service.save_tag(None, "预发".into(), "purple".into()).await.unwrap_err().message().contains("颜色"));
    assert!(service.save_tag(None, "无标签".into(), "dev".into()).await.unwrap_err().message().contains("无标签"));
    assert!(service
        .save_tag(None, "标".repeat(25), "dev".into())
        .await
        .unwrap_err()
        .message()
        .contains("24"));

    let created = service.save_tag(None, " 预发 ".into(), "test".into()).await.unwrap();
    assert_eq!(created.label, "预发");
    assert_eq!(created.tone, "test");
    assert_ne!(created.id, "none");

    let mut draft = remote_draft(Engine::Postgres);
    draft.save_password = false;
    draft.env = created.id.clone();
    let saved = service.save(draft, SecretInput::default()).await.unwrap();
    assert_eq!(saved.connection.env, created.id);
    let mut missing = remote_draft(Engine::Mysql);
    missing.save_password = false;
    missing.env = "missing-tag".into();
    let coerced = service.save(missing, SecretInput::default()).await.unwrap();
    assert_eq!(coerced.connection.env, "none");

    // 标签面板“移出此标签”：只改这一条连接的 env，名称等配置不动；不存在的连接报错。
    let mut other = remote_draft(Engine::Postgres);
    other.save_password = false;
    other.name = "移出测试".into();
    other.env = created.id.clone();
    let other = service.save(other, SecretInput::default()).await.unwrap();
    service.untag_connection(&other.connection.id).await.unwrap();
    let listed = service.list().await.unwrap();
    let untagged = listed.iter().find(|item| item.saved.id == other.connection.id).unwrap();
    assert_eq!((untagged.saved.env.as_str(), untagged.saved.name.as_str()), ("none", "移出测试"));
    assert_eq!(listed.iter().find(|item| item.saved.id == saved.connection.id).unwrap().saved.env, created.id, "其他连接不受影响");
    assert!(service.untag_connection("no-such-connection").await.is_err());

    let catalogs = crate::catalog::commands::load_catalog(&service, 0, &[], None, false).await.unwrap();
    let preview = catalogs.iter().find(|item| item.id == saved.connection.id).unwrap();
    assert_eq!(preview.env_label, "预发");
    assert_eq!(preview.env_tone, "test");
    let cleared = catalogs.iter().find(|item| item.id == coerced.connection.id).unwrap();
    assert_eq!(cleared.env_label, "无标签");
    assert_eq!(cleared.env_tone, "none");

    service.delete_tag(&created.id).await.unwrap();
    let listed = service.list().await.unwrap();
    assert_eq!(listed.iter().find(|item| item.saved.id == saved.connection.id).unwrap().saved.env, "none");
    let after = crate::catalog::commands::load_catalog(&service, 0, &[], None, false).await.unwrap();
    let detached = after.iter().find(|item| item.id == saved.connection.id).unwrap();
    assert_eq!(detached.env, "none");
    assert_eq!(detached.env_label, "无标签");
    assert_eq!(detached.env_tone, "none");

    drop(service);
    {
        let store = super::store::Store::open(&path).await.unwrap();
        store.testing_set_env(&saved.connection.id, "ghost").await.unwrap();
    }
    let service = Service::new(path.clone(), Arc::new(MemoryStore::default()));
    let ghost = service.list().await.unwrap();
    assert_eq!(ghost.iter().find(|item| item.saved.id == saved.connection.id).unwrap().saved.env, "ghost");
    let shown = crate::catalog::commands::load_catalog(&service, 0, &[], None, false).await.unwrap();
    let ghost_row = shown.iter().find(|item| item.id == saved.connection.id).unwrap();
    assert_eq!(ghost_row.env_label, "无标签");
    assert_eq!(ghost_row.env_tone, "none");

    let renamed_local = service.save_tag(Some("local".into()), "本机".into(), "local".into()).await.unwrap();
    assert_eq!(renamed_local.id, "local");
    for id in ["dev", "test", "prod", "local"] {
        service.delete_tag(id).await.unwrap();
    }
    assert!(service.list_tags().await.unwrap().is_empty());
    drop(service);
    let reopened = Service::new(path, Arc::new(MemoryStore::default()));
    let kept = reopened.list_tags().await.unwrap();
    assert!(kept.is_empty(), "删光的标签不应在下次打开时被种回去");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn mysql_system_roots_come_from_the_os_store_and_ca_files_drop_them() {
    let native = rustls_native_certs::load_native_certs();
    assert!(!native.certs.is_empty(), "{:?}", native.errors);
    // macOS 的信任库经 HashMap 收集，每次加载顺序都不同：比较集合，不比较顺序。
    let mut expected: Vec<Vec<u8>> = native.certs.iter().map(|cert| cert.as_ref().to_vec()).collect();
    expected.sort();
    assert!(!mysql_async::SslOpts::default().disable_built_in_roots());

    for engine in [Engine::Mysql, Engine::Mariadb] {
        for mode in [TlsMode::Verify, TlsMode::Require] {
            let mut draft = remote_draft(engine);
            draft.tls_mode = mode;
            draft.ca_mode = CaMode::System;
            let saved = model::normalize(&draft, "system".to_owned()).unwrap();
            let route = route::resolve_route(&saved, None).unwrap();
            let ssl = crate::adapters::mysql::connect::mysql_ssl(&route::mysql_tls_plan(&route), saved.tls.as_ref()).unwrap();
            assert!(ssl.disable_built_in_roots(), "{engine:?} {mode:?} 仍会装入 webpki Mozilla 根");
            let mut actual = Vec::new();
            for cert in ssl.root_certs() {
                actual.push(cert.read().await.unwrap().into_owned());
            }
            actual.sort();
            assert_eq!(actual, expected, "{engine:?} {mode:?}");
        }
    }

    let ca = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/connections/fixtures/ca.pem");
    let mut file_draft = remote_draft(Engine::Mysql);
    file_draft.ca_mode = CaMode::File;
    file_draft.ca_file = ca.display().to_string();
    let saved = model::normalize(&file_draft, "file".to_owned()).unwrap();
    let route = route::resolve_route(&saved, None).unwrap();
    let ssl = crate::adapters::mysql::connect::mysql_ssl(&route::mysql_tls_plan(&route), saved.tls.as_ref()).unwrap();
    assert!(ssl.disable_built_in_roots());
    let roots = ssl.root_certs();
    assert_eq!(roots.len(), 1);
    let bytes = roots[0].read().await.unwrap().into_owned();
    assert_eq!(bytes, std::fs::read(&ca).unwrap());
    assert_ne!(bytes, expected.concat());
}

/// 与前端 draftFromSaved 对齐的测试助手：把导出文件里的连接变回保存草稿（不带任何机密）。
fn redraft(saved: &model::SavedConnection) -> ConnectionDraft {
    let mut draft = ConnectionDraft::blank(saved.engine);
    draft.id = Some(saved.id.clone());
    draft.name = saved.name.clone();
    draft.env = saved.env.clone();
    draft.save_password = false;
    draft.read_only = saved.read_only;
    if saved.engine == Engine::Sqlite {
        draft.file_path = saved.file_path.clone().unwrap_or_default();
        return draft;
    }
    draft.host = saved.host.clone().unwrap_or_default();
    draft.port = saved.port.map(|port| port.to_string()).unwrap_or_default();
    draft.database = saved.database.clone().unwrap_or_default();
    draft.username = saved.username.clone().unwrap_or_default();
    if let Some(tls) = &saved.tls {
        draft.tls_mode = tls.mode;
        draft.ca_mode = tls.ca_mode;
        draft.ca_file = tls.ca_file.clone().unwrap_or_default();
        draft.client_cert = tls.client_cert.clone().unwrap_or_default();
        draft.client_key = tls.client_key.clone().unwrap_or_default();
    }
    if let Some(ssh) = &saved.ssh {
        draft.ssh_on = true;
        draft.ssh_host = ssh.host.clone();
        draft.ssh_port = ssh.port.to_string();
        draft.ssh_user = ssh.username.clone();
        draft.ssh_auth = ssh.auth;
        draft.ssh_key = ssh.key_path.clone().unwrap_or_default();
    }
    draft
}

#[tokio::test]
async fn export_delete_import_roundtrip_restores_config_with_empty_password() {
    let dir = temp_workspace();
    let service = Service::new(dir.join("connections.sqlite"), Arc::new(MemoryStore::default()));

    let mut draft = remote_draft(Engine::Postgres);
    draft.env = "prod".to_owned();
    draft.tls_mode = TlsMode::Verify;
    draft.ca_mode = CaMode::File;
    draft.ca_file = "C:/certs/ca.pem".to_owned();
    draft.ssh_on = true;
    draft.ssh_host = "bastion.example.test".to_owned();
    draft.ssh_user = "jump".to_owned();
    draft.ssh_key = "C:/ssh/id_ed25519".to_owned();
    let saved = service.save(draft, secrets("db-secret-value", "ssh-secret-value", "key-secret-value")).await.unwrap();
    assert!(saved.connection.password_saved);
    let mut lite = ConnectionDraft::blank(Engine::Sqlite);
    lite.id = Some("lite-1".to_owned());
    lite.file_path = dir.join("notes.sqlite").display().to_string();
    service.save(lite, SecretInput::default()).await.unwrap();

    let export_path = dir.join("rillsql-connections.rillsqlcx");
    let count = service
        .export_connections(None, Some("导出口令"), &export_path)
        .await
        .unwrap();
    assert_eq!(count, 2);
    let file = std::fs::read(&export_path).unwrap();
    assert!(file.starts_with(super::export::MAGIC));
    assert!(!String::from_utf8_lossy(&file).contains("db-secret-value"));

    for id in [saved.connection.id.as_str(), "lite-1"] {
        let _ = service.delete(id).await;
    }
    assert!(service.list().await.unwrap().is_empty());

    // 错误口令整体拒绝：一条也不导入。
    let wrong = service.import_file(&export_path, Some("错误口令")).await.unwrap_err();
    assert!(wrong.contains("口令不正确"), "{wrong}");

    let parsed = service.import_file(&export_path, Some("导出口令")).await.unwrap();
    assert!(parsed.skipped.is_empty());
    assert_eq!(parsed.connections.len(), 2);
    for row in &parsed.connections {
        let outcome = service.save(redraft(row), SecretInput::default()).await.unwrap();
        assert!(!outcome.connection.password_saved);
        assert!(!outcome.connection.ssh_password_saved);
    }

    let restored = service.list().await.unwrap();
    let pg = restored.iter().find(|item| item.saved.name.contains("PostgreSQL")).unwrap();
    assert_eq!(pg.saved.env, "prod");
    let tls = pg.saved.tls.as_ref().unwrap();
    assert_eq!(tls.mode, TlsMode::Verify);
    assert_eq!(tls.ca_mode, CaMode::File);
    assert_eq!(tls.ca_file.as_deref(), Some("C:/certs/ca.pem"));
    let ssh = pg.saved.ssh.as_ref().unwrap();
    assert_eq!(ssh.host, "bastion.example.test");
    assert_eq!(ssh.auth, model::SshAuthKind::Key);
    assert_eq!(ssh.key_path.as_deref(), Some("C:/ssh/id_ed25519"));
    assert!(!pg.saved.password_saved);
    assert!(!pg.saved.ssh_password_saved);
    let _ = std::fs::remove_dir_all(dir);
}

struct FlakyHealth {
    fail: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl super::service::HealthProbe for FlakyHealth {
    async fn check(&self, _session: &CatalogSession) -> Result<(), String> {
        if self.fail.load(Ordering::SeqCst) {
            Err("connection reset by peer".to_owned())
        } else {
            Ok(())
        }
    }
}

/// 可切换失败的探针：认证或版本读取失败用来驱动确定性/瞬态重连分支。
struct SwitchingDb {
    fail_auth: std::sync::atomic::AtomicBool,
    fail_version: std::sync::atomic::AtomicBool,
    auth_calls: AtomicUsize,
    version_calls: AtomicUsize,
}

impl SwitchingDb {
    fn new() -> Self {
        Self {
            fail_auth: std::sync::atomic::AtomicBool::new(false),
            fail_version: std::sync::atomic::AtomicBool::new(false),
            auth_calls: AtomicUsize::new(0),
            version_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl DatabaseProbe for SwitchingDb {
    async fn check_tls(&self, _route: &route::Route) -> Result<String, StageError> {
        Ok("证书主机名已验证".to_owned())
    }

    async fn authenticate(&self, _config: &model::SavedConnection, _route: &route::Route, _password: &str) -> Result<String, StageError> {
        self.auth_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_auth.load(Ordering::SeqCst) {
            return Err(stages::fail("Access denied for user 'app_user'", "请检查数据库用户名和密码。"));
        }
        Ok("用户 app_user".to_owned())
    }

    async fn server_version(&self, _config: &model::SavedConnection, _route: &route::Route) -> Result<String, StageError> {
        self.version_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_version.load(Ordering::SeqCst) {
            return Err(stages::fail("server closed the connection unexpectedly", "没有读到版本。"));
        }
        Ok("PostgreSQL 16.2".to_owned())
    }
}

fn health_probes(database: Arc<dyn DatabaseProbe>, health: Arc<FlakyHealth>) -> Probes {
    Probes {
        database: Some(database),
        health: Some(health),
        ..Probes::default()
    }
}

#[tokio::test]
async fn idle_session_probes_marks_lost_then_reconnects_with_saved_password() {
    let dir = temp_workspace();
    let db = Arc::new(SwitchingDb::new());
    let health = Arc::new(FlakyHealth { fail: std::sync::atomic::AtomicBool::new(true) });
    let service = Arc::new(Service::with_probes(
        dir.join("conn.sqlite"),
        Arc::new(MemoryStore::default()),
        health_probes(db.clone(), health.clone()),
    ));
    let mut draft = remote_draft(Engine::Postgres);
    draft.id = Some("pg".to_owned());
    service.save(draft, secrets("pw", "", "")).await.unwrap();
    assert!(service.open("pg", SecretInput::default()).await.unwrap().connected);
    assert_eq!(db.auth_calls.load(Ordering::SeqCst), 1);

    // 空闲超过阈值 → 探活失败标记 lost；同一次轮询里按保存凭据重连成功，恢复 connected
    service.session_health("pg").unwrap().rewind_idle(std::time::Duration::from_secs(60));
    let statuses = Arc::clone(&service).session_statuses().await;
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].status, "connected", "{:?}", statuses[0]);
    // 打开一次 + 重连一次
    assert_eq!(db.auth_calls.load(Ordering::SeqCst), 2);
    assert!(service.catalog_session("pg").is_some());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn lost_session_without_saved_password_stays_lost_without_dialing() {
    let dir = temp_workspace();
    let db = Arc::new(SwitchingDb::new());
    let health = Arc::new(FlakyHealth { fail: std::sync::atomic::AtomicBool::new(true) });
    let service = Arc::new(Service::with_probes(
        dir.join("conn.sqlite"),
        Arc::new(MemoryStore::default()),
        health_probes(db.clone(), health.clone()),
    ));
    let mut draft = remote_draft(Engine::Postgres);
    draft.id = Some("pg".to_owned());
    draft.save_password = false;
    service.save(draft, SecretInput::default()).await.unwrap();
    // 打开时手输密码但不保存：会话可用，凭据库里没有可供自动重连使用的密码
    let typed = SecretInput {
        password: Some(Secret::new("typed-once")),
        ssh_password: None,
        ssh_passphrase: None,
        save_password: false,
    };
    assert!(service.open("pg", typed).await.unwrap().connected);
    // 活动事务中探活确认断线：旧事务结果无法确认，必须登记为未知而不是继续宣称活动（R10）。
    let coordinator = service.transaction_coordinator("pg").expect("事务协调器");
    coordinator
        .acknowledge(&crate::transaction::ControlStatement::Begin { mode: None }, crate::transaction::ControlOutcome::Confirmed)
        .unwrap();
    assert_eq!(service.transaction_snapshot("pg").unwrap().state, crate::transaction::TransactionState::Active);
    service.session_health("pg").unwrap().rewind_idle(std::time::Duration::from_secs(60));

    let statuses = Arc::clone(&service).session_statuses().await;
    assert_eq!(statuses[0].status, "lost");
    assert!(statuses[0].reason.as_deref().unwrap_or_default().contains("手动重连"), "{:?}", statuses[0]);
    let snapshot = service.transaction_snapshot("pg").expect("断线后仍能读到旧事务记录");
    assert_eq!(snapshot.state, crate::transaction::TransactionState::Idle, "断线后不再显示旧事务活动");
    assert!(snapshot.unresolved.is_some(), "旧事务结果保留为未知");
    // 没有保存密码：一次重连拨号都没有，等手动入口
    assert_eq!(db.auth_calls.load(Ordering::SeqCst), 1);
    // lost 会话不再提供执行句柄：重连期间不重发写语句
    assert!(service.catalog_session("pg").is_none());
    assert_eq!(service.session_condition("pg"), Some(super::service::SessionCondition::Lost { reason: statuses[0].reason.clone() }));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn deterministic_auth_failure_is_not_retried() {
    let dir = temp_workspace();
    let db = Arc::new(SwitchingDb::new());
    let health = Arc::new(FlakyHealth { fail: std::sync::atomic::AtomicBool::new(true) });
    let service = Arc::new(Service::with_probes(
        dir.join("conn.sqlite"),
        Arc::new(MemoryStore::default()),
        health_probes(db.clone(), health.clone()),
    ));
    let mut draft = remote_draft(Engine::Postgres);
    draft.id = Some("pg".to_owned());
    service.save(draft, secrets("pw", "", "")).await.unwrap();
    assert!(service.open("pg", SecretInput::default()).await.unwrap().connected);

    db.fail_auth.store(true, Ordering::SeqCst);
    service.session_health("pg").unwrap().rewind_idle(std::time::Duration::from_secs(60));
    let statuses = Arc::clone(&service).session_statuses().await;
    assert_eq!(statuses[0].status, "lost");
    let reason = statuses[0].reason.clone().unwrap_or_default();
    assert!(reason.contains("Access denied"), "{reason}");
    assert!(reason.contains("不会再自动重试"), "{reason}");
    let dialed = db.auth_calls.load(Ordering::SeqCst);

    // 再轮询也不再拨号
    let again = Arc::clone(&service).session_statuses().await;
    assert_eq!(again[0].status, "lost");
    assert_eq!(db.auth_calls.load(Ordering::SeqCst), dialed);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn transient_failures_back_off_then_give_up_after_limited_attempts() {
    let dir = temp_workspace();
    let db = Arc::new(SwitchingDb::new());
    let health = Arc::new(FlakyHealth { fail: std::sync::atomic::AtomicBool::new(true) });
    let service = Arc::new(Service::with_probes(
        dir.join("conn.sqlite"),
        Arc::new(MemoryStore::default()),
        health_probes(db.clone(), health.clone()),
    ));
    let mut draft = remote_draft(Engine::Postgres);
    draft.id = Some("pg".to_owned());
    service.save(draft, secrets("pw", "", "")).await.unwrap();
    assert!(service.open("pg", SecretInput::default()).await.unwrap().connected);
    let initial_version_calls = db.version_calls.load(Ordering::SeqCst);

    // 读版本失败是瞬态：第一次失败后处于退避等待，不是放弃
    db.fail_version.store(true, Ordering::SeqCst);
    service.session_health("pg").unwrap().rewind_idle(std::time::Duration::from_secs(60));
    let statuses = Arc::clone(&service).session_statuses().await;
    assert_eq!(statuses[0].status, "reconnecting", "{:?}", statuses[0]);
    assert_eq!(db.version_calls.load(Ordering::SeqCst), initial_version_calls + 1);

    // 退避到期后的两次重试都失败：达到上限，放弃并带出原因
    service.attempt_reconnect("pg").await;
    service.attempt_reconnect("pg").await;
    let settled = Arc::clone(&service).session_statuses().await;
    assert_eq!(settled[0].status, "lost");
    let reason = settled[0].reason.clone().unwrap_or_default();
    assert!(reason.contains("server closed"), "{reason}");
    assert!(reason.contains("停止自动重连"), "{reason}");
    assert_eq!(db.version_calls.load(Ordering::SeqCst), initial_version_calls + 3);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn sqlserver_version_banner_parsing_maps_years_to_engine_majors() {
    use crate::adapters::sqlserver::connect::{sqlserver_product_major, SQLSERVER_MIN_MAJOR};
    assert_eq!(sqlserver_product_major("Microsoft SQL Server 2022 (RTM) - 16.0.1000.6 (X64)"), Some(16));
    assert_eq!(sqlserver_product_major("Microsoft SQL Server 2019 (RTM) - 15.0.2000.5"), Some(15));
    assert_eq!(sqlserver_product_major("Microsoft SQL Server 2012 (SP4) - 11.0.7001.08"), Some(11));
    assert_eq!(sqlserver_product_major("Microsoft SQL Server 2008 (SP3) - 10.0.5512.0"), Some(10));
    assert_eq!(sqlserver_product_major("Microsoft SQL Server 2005 - 9.00.5000.00"), Some(0));
    assert_eq!(sqlserver_product_major(""), None);
    // 方言下限：2012 是 OFFSET/FETCH 与新版目录视图的边界。
    assert_eq!(SQLSERVER_MIN_MAJOR, 11);
    assert!(sqlserver_product_major("Microsoft SQL Server 2022 (RTM) - 16.0.1000.6").unwrap() >= SQLSERVER_MIN_MAJOR);
    assert!(sqlserver_product_major("Microsoft SQL Server 2008 (SP3) - 10.0.5512.0").unwrap() < SQLSERVER_MIN_MAJOR);
}

#[test]
fn mssql_fixture_seed_batches_and_sqlcmd_flags_stay_wired() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let compose = std::fs::read_to_string(root.join("../docker/compose.yaml")).unwrap();
    let seed = std::fs::read_to_string(root.join("../docker/init/mssql-seed.sql")).unwrap();

    // CREATE VIEW / CREATE PROCEDURE 必须是批次首语句（T-SQL 规则），seed 用 GO 分批。
    // 按行首定位真实语句（首行注释里也提到这两个关键字）。
    let view_at = seed.find("
CREATE VIEW").map(|at| at + 1).expect("seed 有视图");
    let proc_at = seed.find("
CREATE PROCEDURE").map(|at| at + 1).expect("seed 有存储过程");
    let before_view = seed[..view_at].trim_end();
    let before_proc = seed[..proc_at].trim_end();
    assert!(before_view.ends_with("GO"), "CREATE VIEW 前要有 GO 分批：{before_view}");
    assert!(before_proc.ends_with("GO"), "CREATE PROCEDURE 前要有 GO 分批：{before_proc}");
    assert!(seed[proc_at..].trim_end().ends_with(";"), "过程体结尾完整");

    // sqlcmd：-b 让失败退出码可见；-f 65001 按 UTF-8 读 seed（中文数据不乱码）。
    let init_command = compose.split("mssql-init:").nth(1).expect("compose 有 mssql-init");
    assert!(init_command.contains("-b"), "sqlcmd 需要 -b：{init_command}");
    assert!(init_command.contains("-f 65001"), "读 seed 需要 -f 65001：{init_command}");
    assert!(init_command.contains("-i /seed/mssql-seed.sql"), "seed 挂载执行：{init_command}");
}

#[test]
fn redis_engine_variant_is_canonical_and_relational_gated() {
    use super::model::{normalize, ConnectionDraft, Engine, SecretInput};
    // serde 正典值是 "redis"（与前端 ENGINES 的 id 一致），能力位为 kv。
    assert_eq!(serde_json::to_string(&Engine::Redis).unwrap(), "\"redis\"");
    assert_eq!(Engine::parse("redis").unwrap(), Engine::Redis);
    assert!(Engine::parse("valkey").is_err(), "只接受 redis 一种键值引擎");
    assert!(!Engine::Redis.is_relational(), "Redis 没有 SQL 面/结构编辑/对比/导出");
    assert!(Engine::Postgres.is_relational());

    // Redis 表单：用户名可留空（密码认证），database 字段是库索引。
    let mut draft = ConnectionDraft::blank(Engine::Redis);
    draft.host = "127.0.0.1".to_owned();
    draft.port = "6379".to_owned();
    draft.database = "2".to_owned();
    draft.username = String::new();
    let saved = normalize(&draft, "redis-1".to_owned()).unwrap();
    assert_eq!(saved.database.as_deref(), Some("2"));
    assert_eq!(saved.username, None, "空 ACL 用户名按匿名密码认证保存");
    // 库索引必须是数字。
    draft.database = "main".to_owned();
    let errors = normalize(&draft, "redis-2".to_owned()).unwrap_err();
    assert!(errors.iter().any(|item| item.field == "database" && item.message.contains("库索引")));

    // 无密码 Redis 直连是合法场景：保存不要求密码（凭据缺失错误只在关系引擎出现）。
    let _ = SecretInput::default();
}

#[test]
fn redis_fixture_seed_covers_all_value_types_and_tls_free_healthcheck() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let compose = std::fs::read_to_string(root.join("../docker/compose.yaml")).unwrap();
    let seed = std::fs::read_to_string(root.join("../docker/init/redis-seed.sh")).unwrap();
    let redis = compose.split("  redis:").nth(1).unwrap_or("").split("  redis-init:").next().unwrap_or("");
    // 密码夹具 + 健康检查带认证。
    assert!(redis.contains("--requirepass"), "redis 夹具要求密码：{redis}");
    assert!(redis.contains("redis-cli"), "healthcheck 用 redis-cli 探活：{redis}");
    // seed：string/hash/list/set/zset/stream 各至少一键，含中文值，TTL 有差异。
    for needle in ["rillsql:string", "rillsql:hash", "rillsql:list", "rillsql:set", "rillsql:zset", "rillsql:stream"] {
        assert!(seed.contains(needle), "seed 缺少 {needle}");
    }
    assert!(seed.contains("林夏"), "seed 含中文值");
    assert!(seed.contains("EXPIRE"), "seed 设置不同 TTL");
    assert!(!seed.contains("\nKEYS ") && !seed.starts_with("KEYS "), "seed 不使用 KEYS");
}

struct GatedVersionDb {
    pause: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl DatabaseProbe for GatedVersionDb {
    async fn check_tls(&self, _: &route::Route) -> Result<String, StageError> { Ok("verified".into()) }
    async fn authenticate(&self, _: &model::SavedConnection, _: &route::Route, _: &str) -> Result<String, StageError> { Ok("ok".into()) }
    async fn server_version(&self, _: &model::SavedConnection, _: &route::Route) -> Result<String, StageError> {
        if self.pause.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok("PostgreSQL 16.2".into())
    }
}

#[tokio::test]
async fn late_open_and_reconnect_cannot_restore_a_disconnected_session() {
    for reconnect in [false, true] {
        let dir = temp_workspace();
        let db = Arc::new(GatedVersionDb { pause: std::sync::atomic::AtomicBool::new(!reconnect), entered: tokio::sync::Notify::new(), release: tokio::sync::Notify::new() });
        let health = Arc::new(FlakyHealth { fail: std::sync::atomic::AtomicBool::new(true) });
        let service = Arc::new(Service::with_probes(dir.join("connections.sqlite"), Arc::new(MemoryStore::default()), health_probes(db.clone(), health)));
        let mut draft = remote_draft(Engine::Postgres);
        draft.id = Some("late".into());
        service.save(draft, secrets("fixture", "", "")).await.unwrap();
        if reconnect {
            assert!(service.open("late", SecretInput::default()).await.unwrap().connected);
            service.session_health("late").unwrap().rewind_idle(std::time::Duration::from_secs(60));
            db.pause.store(true, Ordering::SeqCst);
        }
        let running = Arc::clone(&service);
        let task = tokio::spawn(async move {
            if reconnect { assert!(running.session_statuses().await.is_empty()); }
            else { assert!(running.open("late", SecretInput::default()).await.is_err()); }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), db.entered.notified()).await.unwrap();
        service.disconnect("late");
        db.release.notify_one();
        task.await.unwrap();
        assert!(service.session_condition("late").is_none());
        assert!(service.session_statuses().await.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn read_activity_guard_defers_health_probes_until_the_read_finishes() {
    let dir = temp_workspace();
    let db = Arc::new(SwitchingDb::new());
    let health = Arc::new(FlakyHealth { fail: std::sync::atomic::AtomicBool::new(true) });
    let service = Arc::new(Service::with_probes(dir.join("connections.sqlite"), Arc::new(MemoryStore::default()), health_probes(db.clone(), health)));
    let mut draft = remote_draft(Engine::Postgres);
    draft.id = Some("busy".into());
    service.save(draft, secrets("fixture", "", "")).await.unwrap();
    service.open("busy", SecretInput::default()).await.unwrap();
    let health = service.session_health("busy").unwrap();
    health.rewind_idle(std::time::Duration::from_secs(60));
    let guard = service.busy_scope("busy").unwrap();
    assert_eq!(health.busy(), 1);
    assert_eq!(service.session_statuses().await[0].status, "connected");
    assert_eq!(db.auth_calls.load(Ordering::SeqCst), 1, "读数据时不探活和重连");
    drop(guard);
    assert_eq!(health.busy(), 0);
    assert_eq!(service.session_statuses().await[0].status, "connected");
    assert_eq!(db.auth_calls.load(Ordering::SeqCst), 2, "空闲时恢复正常探活和有限重连");
    let _ = std::fs::remove_dir_all(dir);
}

// ---- T2：草稿测试与最近使用持久化 ----

/// 新建草稿不保存也能测试；测试本身不写配置库，也不算“打开”。
#[tokio::test]
async fn candidate_test_needs_no_saved_id_and_writes_nothing() {
    let dir = temp_workspace();
    let service = Service::new(dir.join("connections.sqlite"), Arc::new(MemoryStore::default()));
    let file = dir.join("draft.sqlite");
    sqlite_fixture(&file).await;
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.name = "还没保存的草稿".to_owned();
    draft.file_path = file.display().to_string();
    let report = service.test_candidate(draft.clone(), SecretInput::default()).await.unwrap();
    assert_eq!(report.status, TestStatus::Ok, "{:?}", report.hint);
    assert!(draft.id.is_none(), "测试不改草稿");
    assert!(service.list().await.unwrap().is_empty(), "测试不保存连接配置");
    assert!(service.recent_ids(10).await.unwrap().is_empty(), "测试不算打开连接");
    let _ = std::fs::remove_dir_all(dir);
}

/// 编辑已有连接时，测试用的是屏幕上的草稿，不是该 id 在配置库里的旧值。
#[tokio::test]
async fn candidate_test_uses_the_edited_draft_instead_of_the_saved_row() {
    let dir = temp_workspace();
    let service = Service::new(dir.join("connections.sqlite"), Arc::new(MemoryStore::default()));
    let missing = dir.join("missing.sqlite");
    let present = dir.join("present.sqlite");
    sqlite_fixture(&present).await;
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.name = "笔记".to_owned();
    draft.file_path = missing.display().to_string();
    let saved = service.save(draft, SecretInput::default()).await.unwrap().connection;
    let stored = service.test(&saved.id, SecretInput::default()).await.unwrap();
    assert_eq!(stored.status, TestStatus::Err, "已保存配置指向不存在的文件");

    let mut edited = ConnectionDraft::blank(Engine::Sqlite);
    edited.id = Some(saved.id.clone());
    edited.name = saved.name.clone();
    edited.file_path = present.display().to_string();
    let report = service.test_candidate(edited, SecretInput::default()).await.unwrap();
    assert_eq!(report.status, TestStatus::Ok, "{:?}", report.hint);
    let after = service.list().await.unwrap();
    assert_eq!(after.len(), 1, "测试不新增连接");
    assert_eq!(
        after[0].saved.file_path.as_deref(),
        missing.to_str(),
        "测试不写回已保存配置"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// 已保存的密码在这个草稿仍要保存密码时才沿用；取消保存密码就必须重新输入。
#[tokio::test]
async fn candidate_test_reuses_a_stored_password_only_when_the_draft_still_saves_it() {
    let dir = temp_workspace();
    let probe = Arc::new(ScriptDb::new(false));
    let service = Service::with_probes(
        dir.join("connections.sqlite"),
        Arc::new(MemoryStore::default()),
        Probes {
            ssh: Some(Arc::new(ScriptSsh::new("SHA256:trusted"))),
            database: Some(probe.clone()),
            sqlite: None,
            health: None,
        },
    );
    let saved = service
        .save(remote_draft(Engine::Postgres), secrets("stored-pass", "", ""))
        .await
        .unwrap()
        .connection;
    assert!(saved.password_saved);
    let mut draft = ConnectionDraft::blank(Engine::Postgres);
    draft.id = Some(saved.id.clone());
    draft.name = saved.name.clone();
    draft.host = saved.host.clone().unwrap_or_default();
    draft.port = saved.port.map(|port| port.to_string()).unwrap_or_default();
    draft.database = saved.database.clone().unwrap_or_default();
    draft.username = saved.username.clone().unwrap_or_default();
    draft.save_password = true;

    let report = service.test_candidate(draft.clone(), SecretInput::default()).await.unwrap();
    assert_eq!(report.status, TestStatus::Ok, "{:?}", report.hint);
    assert_eq!(probe.seen_password.lock().expect("pw").as_deref(), Some("stored-pass"));

    // 改主机不动其它字段：测的仍是这份草稿。
    let mut moved = draft.clone();
    moved.host = "db2.example.test".to_owned();
    let report = service.test_candidate(moved, SecretInput::default()).await.unwrap();
    assert_eq!(report.status, TestStatus::Ok, "{:?}", report.hint);
    assert_eq!(
        probe.seen_transport.lock().expect("transport").as_deref(),
        Some("db2.example.test"),
        "探测目标是草稿里的主机"
    );

    // 不再保存密码且没有重新输入：不接受已保存的密码。
    let mut locked = draft;
    locked.save_password = false;
    let report = service.test_candidate(locked, SecretInput::default()).await.unwrap();
    assert_eq!(report.status, TestStatus::Err);
    assert_eq!(
        report.code.as_deref(),
        Some(crate::connections::error_codes::CONN_PASSWORD_REQUIRED)
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// 测试失败不写配置、不写最近使用时间，并给出可以被界面映射到字段的失败阶段。
#[tokio::test]
async fn failed_candidate_test_leaves_no_trace_in_the_store() {
    let dir = temp_workspace();
    let service = Service::with_probes(
        dir.join("connections.sqlite"),
        Arc::new(MemoryStore::default()),
        Probes {
            ssh: Some(Arc::new(ScriptSsh::new("SHA256:unused"))),
            database: Some(Arc::new(ScriptDb::new(true))),
            sqlite: None,
            health: None,
        },
    );
    let report = service
        .test_candidate(remote_draft(Engine::Postgres), secrets("typed-alpha", "", ""))
        .await
        .unwrap();
    assert_eq!(report.status, TestStatus::Err);
    assert!(report.stages.iter().any(|stage| stage.status == StageStatus::Err && stage.kind == StageKind::Tls));
    assert!(service.list().await.unwrap().is_empty());
    assert!(service.recent_ids(10).await.unwrap().is_empty());
    let logs = service.logs().join("\n");
    assert!(!logs.contains("typed-alpha"), "{logs}");
    let _ = std::fs::remove_dir_all(dir);
}

/// 只有成功打开连接才更新最近使用时间；保存不连接，断开不改变顺序，删除连接清掉用量。
#[tokio::test]
async fn recent_order_follows_successful_opens_only() {
    let dir = temp_workspace();
    let service = Service::new(dir.join("connections.sqlite"), Arc::new(MemoryStore::default()));
    let mut ids = Vec::new();
    for name in ["alpha", "beta", "gamma"] {
        let file = dir.join(format!("{name}.sqlite"));
        sqlite_fixture(&file).await;
        let mut draft = ConnectionDraft::blank(Engine::Sqlite);
        draft.name = name.to_owned();
        draft.file_path = file.display().to_string();
        ids.push(service.save(draft, SecretInput::default()).await.unwrap().connection.id);
    }
    assert!(service.recent_ids(10).await.unwrap().is_empty(), "保存本身不连接");

    service.open(&ids[0], SecretInput::default()).await.unwrap();
    service.open(&ids[1], SecretInput::default()).await.unwrap();
    assert_eq!(service.recent_ids(10).await.unwrap(), vec![ids[1].clone(), ids[0].clone()]);
    service.open(&ids[0], SecretInput::default()).await.unwrap();
    assert_eq!(
        service.recent_ids(10).await.unwrap(),
        vec![ids[0].clone(), ids[1].clone()],
        "再次成功打开回到最前"
    );
    assert_eq!(service.recent_ids(1).await.unwrap(), vec![ids[0].clone()]);
    assert!(!service.recent_ids(10).await.unwrap().contains(&ids[2]), "从未打开过的不进最近列表");

    service.disconnect(&ids[0]);
    assert_eq!(
        service.recent_ids(10).await.unwrap(),
        vec![ids[0].clone(), ids[1].clone()],
        "断开不清除历史使用时间"
    );

    service.delete(&ids[0]).await.unwrap();
    assert_eq!(service.recent_ids(10).await.unwrap(), vec![ids[1].clone()], "删除连接同时清掉用量");
    let _ = std::fs::remove_dir_all(dir);
}

/// 本轮之前的配置库没有 connection_usage 表：迁移只补一张空表，已有连接与排序语义不变。
#[tokio::test]
async fn usage_table_migrates_onto_an_existing_config_database() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let file = dir.join("notes.sqlite");
    sqlite_fixture(&file).await;
    let service = Service::new(config_path.clone(), Arc::new(MemoryStore::default()));
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.name = "笔记".to_owned();
    draft.file_path = file.display().to_string();
    let saved = service.save(draft, SecretInput::default()).await.unwrap().connection;
    drop(service);

    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&config_path))
        .await
        .unwrap();
    sqlx::query("DROP TABLE connection_usage").execute(&pool).await.unwrap();
    pool.close().await;

    let reopened = Service::new(config_path.clone(), Arc::new(MemoryStore::default()));
    let listed = reopened.list().await.unwrap();
    assert_eq!(listed.len(), 1, "迁移不能丢已有连接");
    assert_eq!(listed[0].saved.id, saved.id);
    assert!(reopened.recent_ids(10).await.unwrap().is_empty(), "从未打开过的连接不冒充最近");

    reopened.open(&saved.id, SecretInput::default()).await.unwrap();
    assert_eq!(reopened.recent_ids(10).await.unwrap(), vec![saved.id.clone()]);

    // 迁移幂等：再次打开不报错也不重复。
    drop(reopened);
    let again = Service::new(config_path, Arc::new(MemoryStore::default()));
    assert_eq!(again.recent_ids(10).await.unwrap(), vec![saved.id.clone()]);
    let _ = std::fs::remove_dir_all(dir);
}


/// Run fixture with --databases 40 --objects 6000; all queries have injected latency.
#[tokio::test]
#[ignore = "requires large MySQL latency fixture on port 33067"]
async fn mysql_large_catalog_fast_path_fixture() {
    use crate::catalog::read::{read_catalog_outline, read_navigation_kind_page, read_mysql_completion_objects};
    use crate::catalog::ObjectKind;
    use crate::connections::CatalogSession;
    use std::time::Instant;
    use crate::connections::{model::{ConnectionDraft, TlsMode}, route::resolve_route};
    let mut draft = ConnectionDraft::blank(Engine::Mysql);
    draft.name = "fixture".into();
    draft.host = "127.0.0.1".into();
    draft.port = "33067".into();
    draft.username = "fixture".into();
    draft.database = "shop".into();
    draft.tls_mode = TlsMode::Off;
    let saved = crate::connections::model::normalize(&draft, "fixture".into()).unwrap();
    let route = resolve_route(&saved, None).unwrap();
    let started = Instant::now();
    let opened = crate::adapters::mysql::connect::open_mysql(&saved, &route, "fixture").await.unwrap();
    eprintln!("connect: {:?}", started.elapsed());
    assert_eq!(opened.connection_id, 0, "取消不能误杀目录连接");
    let session = CatalogSession::Mysql(opened.meta_pool.clone());
    let started = Instant::now();
    let outline = read_catalog_outline(Engine::Mysql, &session).await;
    assert!(outline.error.is_none(), "{:?}", outline.error);
    assert_eq!(outline.databases.len(), 40);
    assert!(outline.databases.iter().flat_map(|db| &db.schemas).all(|schema| schema.objects.is_empty()));
    eprintln!("outline (40 databases, warm authenticated pool): {:?}", started.elapsed());
    for (offset, length, known) in [(0, 100, false), (100, 100, false), (5900, 100, true), (6000, 0, true)] {
        let started = Instant::now();
        let (body, total_known) = read_navigation_kind_page(&session, Engine::Mysql, "shop", "", ObjectKind::Table, offset, 100).await;
        assert!(body.error.is_none(), "{:?}", body.error);
        assert_eq!(body.objects.len(), length);
        assert_eq!(total_known, known);
        assert_eq!(body.total, offset + length + usize::from(!known));
        if length > 0 { assert_eq!(body.objects[0].name, format!("table_{offset:06}")); }
        eprintln!("page offset {offset}: {:?}", started.elapsed());
    }
    let started = Instant::now();
    let names = read_mysql_completion_objects(&opened.meta_pool, "shop").await.unwrap();
    assert_eq!(names.len(), 6000);
    assert_eq!(names.last().unwrap().name, "table_005999");
    eprintln!("completion (6000 objects): {:?}", started.elapsed());
    drop(session);
    opened.meta_pool.disconnect().await.unwrap();
    opened.pool.disconnect().await.unwrap();
}


/// 关系型业务入口同时给出用户会话与串行执行租约（ADR-1、R2）。
#[tokio::test]
async fn query_session_hands_out_one_business_lease_per_connection() {
    use std::time::Duration;

    let dir = temp_workspace();
    let database = dir.join("notes.sqlite");
    sqlite_fixture(&database).await;
    let service = Service::new_for_test(dir.join("connections.sqlite"));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();

    let first = service.query_session("notes").await.unwrap().expect("业务会话");
    assert!(first.lease.is_some(), "关系型连接必须有串行执行租约");
    let waiting = tokio::time::timeout(Duration::from_millis(40), service.query_session("notes")).await;
    assert!(waiting.is_err(), "第二个业务执行必须等待第一个租约");
    drop(first);
    let second = tokio::time::timeout(Duration::from_secs(2), service.query_session("notes")).await.unwrap().unwrap().unwrap();
    assert!(second.lease.is_some());
    assert!(!service.transaction_snapshot("notes").unwrap().state.needs_recovery());
    let _ = std::fs::remove_dir_all(dir);
}

/// 重连形成新会话：旧事务结果保留为未知，新会话不显示旧事务仍活动、不重放（R10）。
#[tokio::test]
async fn reopening_keeps_the_previous_transaction_unknown_and_starts_idle() {
    use crate::transaction::{ControlOutcome, ControlStatement, TransactionState};

    let dir = temp_workspace();
    let database = dir.join("notes.sqlite");
    sqlite_fixture(&database).await;
    let service = Service::new_for_test(dir.join("connections.sqlite"));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();

    let coordinator = service.transaction_coordinator("notes").expect("事务协调器");
    coordinator.acknowledge(&ControlStatement::Begin { mode: None }, ControlOutcome::Confirmed).unwrap();
    assert_eq!(service.transaction_snapshot("notes").unwrap().state, TransactionState::Active);

    // 重新打开同一个连接：新会话从无活动事务开始，旧事务结果保留为未知。
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
    let snapshot = service.transaction_snapshot("notes").unwrap();
    assert_eq!(snapshot.state, TransactionState::Idle, "新会话不继承旧事务活动标记");
    assert!(snapshot.unresolved.is_some(), "旧事务结果未知必须保留");

    // 断开后仍能读到旧事务的未知记录；旧协调器不随会话表一起消失。
    service.disconnect("notes");
    assert_eq!(service.transaction_snapshot("notes").unwrap().state, TransactionState::Idle);
    assert!(service.transaction_snapshot("notes").unwrap().unresolved.is_some());
    let _ = std::fs::remove_dir_all(dir);
}
/// 业务会话的物理连接在两次语句之间保留：活动事务跨操作有效，元数据会话看不到未提交结构（R2）。
#[tokio::test]
async fn sqlite_business_pool_keeps_an_open_transaction_between_statements() {
    let dir = temp_workspace();
    let database = dir.join("notes.sqlite");
    sqlite_fixture(&database).await;
    let service = Service::new_for_test(dir.join("connections.sqlite"));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();

    let query = service.query_session("notes").await.unwrap().expect("业务会话");
    let CatalogSession::Sqlite { pool, .. } = &query.session else { panic!("sqlite") };
    sqlx::query("BEGIN").execute(pool).await.unwrap();
    sqlx::query("CREATE TABLE kept (id INTEGER)").execute(pool).await.unwrap();
    let inside: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'kept'").fetch_one(pool).await.unwrap();
    assert_eq!(inside, 1, "同一业务会话能读到未提交结构");

    let catalog = service.catalog_session("notes").expect("目录会话");
    let CatalogSession::Sqlite { pool: meta, .. } = &catalog else { panic!("sqlite") };
    let outside: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'kept'").fetch_one(meta).await.unwrap();
    assert_eq!(outside, 0, "目录元数据会话不加入用户事务，看不到未提交结构");

    sqlx::query("ROLLBACK").execute(pool).await.unwrap();
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'kept'").fetch_one(pool).await.unwrap();
    assert_eq!(after, 0, "回滚撤销事务中的结构变更");
    let _ = std::fs::remove_dir_all(dir);
}
/// 编辑连接引擎后重新打开：旧方言不能驱动新会话，但旧事务的未知记录不能丢（R10）。
#[tokio::test]
async fn editing_the_engine_keeps_the_previous_unknown_transaction() {
    use crate::transaction::{ControlOutcome, ControlStatement, TransactionState, UnknownReason, UnknownResolution};

    let dir = temp_workspace();
    let db = Arc::new(SwitchingDb::new());
    let health = Arc::new(FlakyHealth { fail: std::sync::atomic::AtomicBool::new(false) });
    let service = Arc::new(Service::with_probes(
        dir.join("conn.sqlite"),
        Arc::new(MemoryStore::default()),
        health_probes(db.clone(), health.clone()),
    ));
    let mut draft = remote_draft(Engine::Mysql);
    draft.id = Some("svc".to_owned());
    service.save(draft, secrets("pw", "", "")).await.unwrap();
    assert!(service.open("svc", SecretInput::default()).await.unwrap().connected);

    let coordinator = service.transaction_coordinator("svc").expect("事务协调器");
    coordinator.acknowledge(&ControlStatement::Begin { mode: None }, ControlOutcome::Confirmed).unwrap();
    coordinator
        .acknowledge(&ControlStatement::Commit { chain: false }, ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed))
        .unwrap();
    assert_eq!(service.transaction_snapshot("svc").unwrap().state, TransactionState::Unknown);

    // 把连接引擎改成 PostgreSQL 再打开：新会话从 Idle 开始，旧事务未知记录随连接保留。
    let mut edited = remote_draft(Engine::Postgres);
    edited.id = Some("svc".to_owned());
    service.save(edited, SecretInput::default()).await.unwrap();
    assert!(service.open("svc", SecretInput::default()).await.unwrap().connected);

    let snapshot = service.transaction_snapshot("svc").expect("仍有事务快照");
    assert_eq!(snapshot.state, TransactionState::Idle, "新会话不显示旧事务仍活动");
    let record = snapshot.unresolved.expect("引擎变更不能丢掉旧事务的未知结果");
    assert_eq!(record.reason, UnknownReason::ControlUnconfirmed);

    // 新会话里开始新事务也不会清除旧未知（R10）。
    let coordinator = service.transaction_coordinator("svc").expect("事务协调器");
    let begin = coordinator.begin(None).unwrap();
    coordinator.acknowledge(&begin.statement, ControlOutcome::Confirmed).unwrap();
    let snapshot = service.transaction_snapshot("svc").unwrap();
    assert_eq!(snapshot.state, TransactionState::Active);
    assert!(snapshot.unresolved.is_some(), "新事务不清除旧事务的未知记录");

    // 独立核对可以关闭这条历史记录；当前新事务不受影响。
    let resolved = coordinator
        .resolve_unknown(UnknownResolution::RolledBack)
        .expect("旧事务记录可被核对关闭");
    assert_eq!(resolved.reason, UnknownReason::ControlUnconfirmed);
    let snapshot = service.transaction_snapshot("svc").unwrap();
    assert_eq!(snapshot.state, TransactionState::Active, "核对旧事务不结束当前事务");
    assert!(snapshot.unresolved.is_none());
    let _ = std::fs::remove_dir_all(dir);
}
/// 重开连接不能把正在执行的业务批次留在被替换的会话上：先等旧租约释放（ADR-1）。
#[tokio::test]
async fn reopening_waits_for_a_running_business_lease() {
    use std::time::Duration;

    let dir = temp_workspace();
    let database = dir.join("notes.sqlite");
    sqlite_fixture(&database).await;
    let service = Service::new_for_test(dir.join("connections.sqlite"));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();

    let held = service.query_session("notes").await.unwrap().expect("业务会话");
    let blocked = tokio::time::timeout(Duration::from_millis(60), service.open("notes", SecretInput::default())).await;
    assert!(blocked.is_err(), "旧业务执行未结束前不替换会话");
    drop(held);
    assert!(service.open("notes", SecretInput::default()).await.unwrap().connected);
    let _ = std::fs::remove_dir_all(dir);
}
/// 旧钥匙串的替身：记录访问次数，可指定某些账户读取失败。
#[derive(Default)]
struct LegacyKeychain {
    inner: MemoryStore,
    calls: AtomicUsize,
    failing: Mutex<Vec<String>>,
}

impl super::secrets::SecretStore for LegacyKeychain {
    fn put(&self, account: &str, secret: &str) -> Result<(), super::secrets::SecretError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.put(account, secret)
    }

    fn get(&self, account: &str) -> Result<Option<String>, super::secrets::SecretError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.failing.lock().unwrap().iter().any(|item| item == account) {
            return Err(super::secrets::SecretError::Unavailable("用户拒绝了钥匙串授权".to_owned()));
        }
        self.inner.get(account)
    }

    fn delete(&self, account: &str) -> Result<(), super::secrets::SecretError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(account)
    }
}

fn vault_service(config_path: &Path, master: Arc<dyn super::secrets::SecretStore>, legacy: Arc<LegacyKeychain>) -> Service {
    let vault = super::vault::VaultStore::new(super::vault::vault_path_for(config_path), master, Some(legacy));
    Service::new(config_path.to_path_buf(), Arc::new(vault))
}

#[test]
fn the_default_connections_state_keeps_secrets_in_the_vault() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let state = super::commands::ConnectionsState::with_path(config_path.clone());
    assert_eq!(state.service.secret_vault_path(), Some(dir.join(super::vault::VAULT_FILE)));
    assert!(!dir.join(super::vault::VAULT_FILE).exists(), "构造时不碰钥匙串也不建文件");
    let _ = std::fs::remove_dir_all(dir);
}

/// 修订 6：保险库首次加载只读主密钥，不读任何旧条目；某个连接第一次取密码时只读它自己的旧条目一次，
/// 迁入后删除旧条目，之后不再读钥匙串。
#[tokio::test]
async fn first_vault_load_reads_no_legacy_entry_and_each_connection_migrates_on_first_use() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let legacy = Arc::new(LegacyKeychain::default());
    // 旧版本：密码逐条存在钥匙串里。
    let old = Service::new(config_path.clone(), legacy.clone());
    let one = old.save(remote_draft(Engine::Mysql), secrets("pw-one", "", "")).await.unwrap().connection;
    let two = old.save(remote_draft(Engine::Postgres), secrets("pw-two", "", "")).await.unwrap().connection;
    let mut plain = remote_draft(Engine::Mysql);
    plain.save_password = false;
    let three = old.save(plain, SecretInput::default()).await.unwrap().connection;
    assert!(one.password_saved && two.password_saved && !three.password_saved);
    drop(old);
    legacy.failing.lock().unwrap().push(model::password_account(&two.id));
    legacy.calls.store(0, Ordering::SeqCst);

    // 主密钥和旧条目都在同一个钥匙串里：数清楚每一次访问。
    let master = Arc::new(LegacyKeychain::default());
    let service = vault_service(&config_path, master.clone(), legacy.clone());
    assert_eq!(service.pending_legacy_count(), None, "保险库没加载前不知道，也不为计数去加载");
    // 第一次加载保险库：钥匙串只读主密钥一次，旧条目一个都不读。
    assert!(service.secret_migration_failures().await.unwrap().is_empty());
    assert_eq!(master.calls.load(Ordering::SeqCst), 2, "读主密钥一次（首次运行再写一次）");
    assert_eq!(legacy.calls.load(Ordering::SeqCst), 0, "启动不读旧条目");
    assert_eq!(service.pending_legacy_count(), Some(2));
    assert_eq!(legacy.calls.load(Ordering::SeqCst), 0, "计数不访问钥匙串");

    // 连接一第一次取密码：只读它自己的旧条目一次，写进保险库后删除旧条目。
    let account = model::password_account(&one.id);
    let secret = service.resolve_secret(&account, None, true).unwrap();
    assert_eq!(secret.map(|item| item.expose().to_owned()).as_deref(), Some("pw-one"));
    assert_eq!(legacy.calls.load(Ordering::SeqCst), 2, "读一次 + 删一次");
    assert!(legacy.inner.dump().iter().all(|(item, _)| item != &account), "迁入后旧条目被删除");
    for _ in 0..3 {
        service.resolve_secret(&account, None, true).unwrap();
    }
    assert_eq!(legacy.calls.load(Ordering::SeqCst), 2, "之后不再读钥匙串");
    assert_eq!(service.pending_legacy_count(), Some(1));
    assert_eq!(master.calls.load(Ordering::SeqCst), 2, "主密钥缓存在进程内");

    // 连接二读取被拒：给出原因和恢复指引，而不是静默当成没有密码。
    let err = service.open(&two.id, SecretInput::default()).await.unwrap_err();
    assert!(err.contains("旧凭据没能迁入保险库"), "{err}");
    assert!(matches!(
        service.take_secret_notices().as_slice(),
        [super::secrets::VaultNotice::MigrationFailed { .. }]
    ));
    assert_eq!(service.pending_legacy_count(), Some(0), "失败的单独计入失败，不算待迁移");

    // 重启：不再读旧条目。
    let calls = legacy.calls.load(Ordering::SeqCst);
    let restarted = vault_service(&config_path, master.clone(), legacy.clone());
    assert_eq!(restarted.secret_migration_failures().await.unwrap().len(), 1);
    assert_eq!(legacy.calls.load(Ordering::SeqCst), calls);

    // 授权恢复后，服务层的重试入口把它迁进来。
    legacy.failing.lock().unwrap().clear();
    let report = restarted.retry_failed_migration().await.unwrap();
    assert_eq!(report.migrated, vec![model::password_account(&two.id)]);
    assert!(legacy.inner.dump().is_empty());
    assert!(restarted.secret_migration_failures().await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// 修订 6：设置页的“现在全部迁入”逐个报告失败；“不再迁移”只清除待迁移标记。
#[tokio::test]
async fn migrate_all_reports_each_failure_and_dismiss_clears_the_pending_marks() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let legacy = Arc::new(LegacyKeychain::default());
    let old = Service::new(config_path.clone(), legacy.clone());
    let one = old.save(remote_draft(Engine::Mysql), secrets("pw-one", "", "")).await.unwrap().connection;
    let two = old.save(remote_draft(Engine::Postgres), secrets("pw-two", "", "")).await.unwrap().connection;
    let three = old.save(remote_draft(Engine::Mysql), secrets("pw-three", "", "")).await.unwrap().connection;
    drop(old);
    legacy.failing.lock().unwrap().push(model::password_account(&two.id));
    legacy.failing.lock().unwrap().push(model::password_account(&three.id));
    legacy.calls.store(0, Ordering::SeqCst);

    let master: Arc<dyn super::secrets::SecretStore> = Arc::new(MemoryStore::default());
    let service = vault_service(&config_path, master.clone(), legacy.clone());
    service.secret_migration_failures().await.unwrap();
    assert_eq!(service.pending_legacy_count(), Some(3));
    let report = service.migrate_all_legacy().await.unwrap();
    assert_eq!(report.migrated, vec![model::password_account(&one.id)]);
    let mut failed: Vec<String> = report.failed.iter().map(|(account, _)| account.clone()).collect();
    failed.sort();
    let mut expected = vec![model::password_account(&two.id), model::password_account(&three.id)];
    expected.sort();
    assert_eq!(failed, expected, "失败逐个报告");
    assert_eq!(legacy.calls.load(Ordering::SeqCst), 4, "三条各读一次，迁入的一条删除一次");
    assert_eq!(service.pending_legacy_count(), Some(0));

    // 不再迁移：失败标记清掉，之后取密码不再读旧条目，改为要求重新输入。
    let calls = legacy.calls.load(Ordering::SeqCst);
    assert_eq!(service.dismiss_legacy().await.unwrap(), 2);
    assert!(service.secret_migration_failures().await.unwrap().is_empty());
    assert_eq!(service.resolve_secret(&model::password_account(&two.id), None, true).unwrap().map(|s| s.expose().to_owned()), None);
    assert_eq!(legacy.calls.load(Ordering::SeqCst), calls, "不再迁移后不访问旧钥匙串");
    // 已迁入的密码不受影响，旧条目也没被删除。
    let restarted = vault_service(&config_path, master, legacy.clone());
    assert_eq!(
        restarted.resolve_secret(&model::password_account(&one.id), None, true).unwrap().map(|s| s.expose().to_owned()).as_deref(),
        Some("pw-one")
    );
    assert_eq!(legacy.inner.dump().len(), 2, "不再迁移不删除旧条目");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn new_and_deleted_connections_without_legacy_entries_never_touch_the_old_keychain() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let legacy = Arc::new(LegacyKeychain::default());
    let master = Arc::new(LegacyKeychain::default());
    let service = vault_service(&config_path, master.clone(), legacy.clone());

    // 不保存密码的新连接：保存和删除都不访问任何钥匙串。
    let mut plain = remote_draft(Engine::Mysql);
    plain.save_password = false;
    let plain = service.save(plain, SecretInput::default()).await.unwrap().connection;
    service.delete(&plain.id).await.unwrap();
    assert_eq!(master.calls.load(Ordering::SeqCst), 0);
    assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);

    // 保存密码的新连接：只写 vault（钥匙串里只有主密钥），旧钥匙串不被访问。
    let saved = service.save(remote_draft(Engine::Mysql), secrets("fresh-pw", "", "")).await.unwrap().connection;
    assert!(saved.password_saved);
    service.delete(&saved.id).await.unwrap();
    assert_eq!(legacy.calls.load(Ordering::SeqCst), 0);
    let keys: Vec<String> = master.inner.dump().into_iter().map(|(account, _)| account).collect();
    assert_eq!(keys, vec![super::vault::MASTER_KEY_ACCOUNT.to_owned()]);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_denied_keychain_or_corrupt_vault_explains_how_to_recover_when_opening() {
    let dir = temp_workspace();
    let config_path = dir.join("connections.sqlite");
    let master = Arc::new(MemoryStore::default());
    let service = vault_service(&config_path, master.clone(), Arc::new(LegacyKeychain::default()));
    let saved = service.save(remote_draft(Engine::Mysql), secrets("vault-pw", "", "")).await.unwrap().connection;
    assert!(saved.password_saved);
    drop(service);

    // 钥匙串拒绝授权：说明密钥暂不可用，可以授权后重试或手动输入。
    let denied = vault_service(&config_path, Arc::new(UnavailableStore), Arc::new(LegacyKeychain::default()));
    let err = denied.open(&saved.id, SecretInput::default()).await.unwrap_err();
    assert!(err.contains("密钥暂不可用") && err.contains("重试") && err.contains("手动输入"), "{err}");
    assert!(!err.contains("vault-pw"));

    // 保险库损坏：原文件保留，提示重新输入密码。
    let vault_file = dir.join(super::vault::VAULT_FILE);
    std::fs::write(&vault_file, b"not a vault").unwrap();
    let broken = vault_service(&config_path, master, Arc::new(LegacyKeychain::default()));
    let err = broken.open(&saved.id, SecretInput::default()).await.unwrap_err();
    assert!(err.contains("保险库无法解密") && err.contains("手动输入密码"), "{err}");
    let kept = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_string_lossy().starts_with("secrets.vault.corrupt-"));
    assert!(kept, "损坏的文件改名保留");
    let _ = std::fs::remove_dir_all(dir);
}

/// R1：只读开关随连接保存，连接没打开时也能查到，关闭开关后恢复可写。
#[tokio::test]
async fn read_only_flag_survives_save_and_reopen_and_answers_without_an_open_session() {
    let dir = temp_workspace();
    let path = dir.join("connections.sqlite");
    let file = dir.join("notes.sqlite");
    sqlite_fixture(&file).await;
    let service = group_service(&path);

    let mut writable = ConnectionDraft::blank(Engine::Sqlite);
    writable.file_path = file.display().to_string();
    let writable_id = service.save(writable, SecretInput::default()).await.unwrap().connection.id;

    let mut guarded = ConnectionDraft::blank(Engine::Sqlite);
    guarded.name = "只读笔记".to_owned();
    guarded.file_path = file.display().to_string();
    guarded.read_only = true;
    let saved = service.save(guarded, SecretInput::default()).await.unwrap().connection;
    assert!(saved.read_only, "保存结果带着只读开关");

    // 两条连接都没有打开：只读状态仍要能回答。
    assert!(service.is_read_only(&saved.id).await.unwrap());
    assert!(!service.is_read_only(&writable_id).await.unwrap());
    assert!(!service.is_read_only("missing-connection").await.unwrap(), "不存在的连接不是只读");

    // 重新打开配置库：开关还在。
    let reopened = group_service(&path);
    let rows = reopened.list().await.unwrap();
    assert!(rows.iter().find(|row| row.saved.id == saved.id).unwrap().saved.read_only);
    assert!(!rows.iter().find(|row| row.saved.id == writable_id).unwrap().saved.read_only);

    // 关掉开关再保存：恢复可写。
    let mut draft = redraft(&rows.iter().find(|row| row.saved.id == saved.id).unwrap().saved);
    draft.read_only = false;
    let turned_off = reopened.save(draft, SecretInput::default()).await.unwrap().connection;
    assert!(!turned_off.read_only);
    assert!(!reopened.is_read_only(&saved.id).await.unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

/// 本轮之前的配置库没有 read_only 列：升级后照常打开，存量连接默认可写。
#[tokio::test]
async fn legacy_store_without_the_read_only_column_opens_with_writable_connections() {
    let dir = temp_workspace();
    let path = dir.join("connections.sqlite");
    {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true))
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE connections (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, engine TEXT NOT NULL, env TEXT NOT NULL,
                host TEXT, port INTEGER, database_name TEXT, username TEXT, file_path TEXT,
                tls_mode TEXT, tls_server_name TEXT, ca_mode TEXT, ca_file TEXT, client_cert TEXT, client_key TEXT,
                ssh_host TEXT, ssh_port INTEGER, ssh_user TEXT, ssh_auth TEXT, ssh_key_path TEXT,
                password_saved INTEGER NOT NULL, ssh_password_saved INTEGER NOT NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO connections (id, name, engine, env, file_path, password_saved, ssh_password_saved) VALUES ('legacy-1', '旧库', 'sqlite', 'none', ?1, 0, 0)")
            .bind(dir.join("old.sqlite").display().to_string())
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
    }

    let service = group_service(&path);
    let rows = service.list().await.unwrap();
    assert_eq!(rows.len(), 1, "补列不能丢已有连接");
    assert_eq!(rows[0].saved.id, "legacy-1");
    assert!(!rows[0].saved.read_only, "存量连接升级后默认可写");

    // 升级后的库可以保存只读连接；再次打开迁移幂等。
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.name = "只读笔记".to_owned();
    draft.file_path = dir.join("notes.sqlite").display().to_string();
    draft.read_only = true;
    let saved = service.save(draft, SecretInput::default()).await.unwrap().connection;
    assert!(saved.read_only);
    drop(service);

    let reopened = group_service(&path);
    assert_eq!(reopened.list().await.unwrap().len(), 2);
    assert!(reopened.is_read_only(&saved.id).await.unwrap());
    assert!(!reopened.is_read_only("legacy-1").await.unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

/// 本轮之前导出的连接文件没有 readOnly 字段：整行照常导入，连接默认可写。
#[tokio::test]
async fn an_export_file_without_the_read_only_field_imports_as_writable() {
    let dir = temp_workspace();
    let service = group_service(&dir.join("connections.sqlite"));
    let mut draft = ConnectionDraft::blank(Engine::Sqlite);
    draft.file_path = dir.join("notes.sqlite").display().to_string();
    let saved = service.save(draft, SecretInput::default()).await.unwrap().connection;

    let mut object = serde_json::to_value(&saved).unwrap().as_object().unwrap().clone();
    object.remove("readOnly");
    let old = format!(
        "{{\"format\":\"rillsql-connections\",\"version\":1,\"connections\":[{}]}}",
        serde_json::to_string(&serde_json::Value::Object(object)).unwrap()
    );
    let path = dir.join("old.json");
    std::fs::write(&path, old).unwrap();

    let target = group_service(&dir.join("target.sqlite"));
    let parsed = target.import_file(&path, None).await.unwrap();
    assert!(parsed.skipped.is_empty(), "缺 readOnly 的旧行不能被跳过：{:?}", parsed.skipped);
    assert_eq!(parsed.connections.len(), 1);
    assert!(!parsed.connections[0].read_only);
    let imported = target.save(redraft(&parsed.connections[0]), SecretInput::default()).await.unwrap().connection;
    assert!(!imported.read_only, "导入的旧连接默认可写");
    assert!(!target.is_read_only(&imported.id).await.unwrap());
    let _ = std::fs::remove_dir_all(dir);
}
