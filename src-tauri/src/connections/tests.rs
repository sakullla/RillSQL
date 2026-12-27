use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::hostkey::{self, Authenticator, HostKeyDecision};
use super::model::{self, leaked_secret, ConnectionDraft, Engine, Secret, SecretInput, SshAuthKind, TlsMode};
use super::route;
use super::secrets::{MemoryStore, UnavailableStore};
use super::service::{DatabaseProbe, Probes, Service, SshProbe};
use super::CatalogSession;
use super::stages::{self, StageError, StageKind, StageStatus, TestStatus};
use super::store::persisted_bytes;


/// 分组测试用的服务：本地配置库 + 内存机密。
fn group_service(path: &Path) -> Service {
    Service::new(path.to_path_buf(), Arc::new(MemoryStore::default()))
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
async fn profile_conflicts_preserve_credentials_and_hide_userinfo() {
    {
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
    {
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
async fn passwords_stay_out_of_connection_config() {
    {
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
    {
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
}

#[tokio::test]
async fn tls_verification_precedes_authentication() {
    {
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
    {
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
}

fn assert_not_verified(message: &str) {
    assert!(!message.contains("已核对"), "{message}");
    assert!(message.contains("没有核对"), "{message}");
    assert!(message.contains("已加密"), "{message}");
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
async fn reconnect_retries_only_transient_failures() {
    {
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
    {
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
async fn candidate_checks_respect_password_policy_and_leave_no_trace() {
    {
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
    {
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
}

#[tokio::test]
async fn unknown_transaction_survives_replacing_a_connection() {
    {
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
    {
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
}
#[tokio::test]
async fn read_only_persists_across_upgrades() {
    {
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
    {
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
}
