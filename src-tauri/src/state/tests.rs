use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use sqlx::Row;

use super::atomic::{stage, write_atomic_thread};
use super::document::{parse_stored, shell_from_legacy, to_bytes, AppState, SessionState, SessionTab, ShellSettings, APP_STATE_VERSION};
use super::legacy::{encode_utf16_le, Platform};
use super::{read_connection_export, read_connections, read_env_tags, read_history, read_secret, StateStore};
use crate::connections::model::{password_account, ssh_password_account};
use crate::connections::secrets::{KeyringStore, MemoryStore, SecretStore, KEYRING_SERVICE};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rillsql-state-{name}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn legacy_json() -> (Value, Value) {
    let session = json!({
        "tabs": [
            {
                "id": "tab-订单",
                "title": "订单查询",
                "kind": "query",
                "draft": "SELECT '林夏😀' AS 名称;",
                "connectionId": "keep-id",
                "connectionName": "客户库",
                "database": "订单",
                "engine": "postgres",
                "connectionStatus": "connected",
                "targetText": "客户库 / 订单",
                "targetNotice": null,
                "path": null,
                "lastExecutedSql": null,
                "titleKey": {"key": "shell.tabs.query", "params": {"name": "订单"}}
            },
            {
                "id": "tab-table",
                "title": "customers",
                "kind": "table",
                "draft": "",
                "connectionId": "keep-id",
                "connectionName": "客户库",
                "database": "订单",
                "engine": "postgres",
                "connectionStatus": "disconnected",
                "targetText": "customers",
                "targetNotice": null,
                "path": null,
                "tablePane": "structure",
                "structureSection": "indexes",
                "changes": [{"column": "name", "value": "uncommitted-secret"}]
            }
        ],
        "activeId": "tab-订单"
    });
    let shell = json!({
        "theme": "dark",
        "density": "relaxed",
        "editorFont": 16,
        "editorTheme": "warm",
        "locale": "zh-CN",
        "pageSize": 50,
        "previewKB": 4,
        "objectPage": 80,
        "nullCopy": "empty",
        "queryTimeoutSec": 30,
        "autoCheckUpdates": false,
        "password": "should-not-persist",
        "sshPassphrase": "phrase-should-not-persist"
    });
    (session, shell)
}

fn fingerprint(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    walk_files(root, &mut files);
    files.sort();
    files.into_iter().map(|path| {
        let bytes = fs::read(&path).unwrap_or_default();
        let name = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        (name, bytes)
    }).collect()
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_files(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn write_windows(root: &Path, session: &str, shell: &str) {
    let dir = root.join("EBWebView").join("Default").join("Local Storage").join("leveldb");
    fs::create_dir_all(&dir).unwrap();
    let log = super::leveldb::encode_log(&[super::leveldb::LogBatch {
        sequence: 1,
        puts: vec![
            (super::leveldb::local_storage_key("rillsql.session"), super::leveldb::encode_utf16_value(session)),
            (super::leveldb::local_storage_key("rillsql.shell"), super::leveldb::encode_utf16_value(shell)),
        ],
    }]);
    fs::write(dir.join("000003.log"), log).unwrap();
}

async fn write_webkit(path: &Path, session: &[u8], shell: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB NOT NULL ON CONFLICT FAIL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO ItemTable (key, value) VALUES (?1, ?2)").bind("rillsql.session").bind(session).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO ItemTable (key, value) VALUES (?1, ?2)").bind("rillsql.shell").bind(shell).execute(&pool).await.unwrap();
    pool.close().await;
}

async fn assert_imported(store: &StateStore) {
    let state = store.load().await.unwrap();
    assert_eq!(state.version, APP_STATE_VERSION);
    assert_eq!(state.shell.theme, "dark");
    assert_eq!(state.shell.density, "relaxed");
    assert_eq!(state.shell.editor_font, 16);
    assert_eq!(state.shell.editor_theme, "linen");
    assert_eq!(state.shell.locale, "zh-CN");
    assert_eq!(state.shell.page_size, 50);
    assert_eq!(state.shell.preview_kb, 4);
    assert_eq!(state.shell.object_page, 80);
    assert_eq!(state.shell.null_copy, "empty");
    assert_eq!(state.shell.query_timeout_sec, 30);
    assert!(!state.shell.auto_check_updates);
    assert_eq!(state.session.active_id.as_deref(), Some("tab-订单"));
    assert_eq!(state.session.tabs.len(), 2);
    assert_eq!(state.session.tabs[0].draft, "SELECT '林夏😀' AS 名称;");
    assert_eq!(state.session.tabs[0].title, "订单查询");
    assert_eq!(state.session.tabs[0].title_key.as_ref().map(|item| item.key.as_str()), Some("shell.tabs.query"));
    assert_eq!(state.session.tabs[1].kind, "table");
    assert_eq!(state.session.tabs[1].table_pane.as_deref(), Some("structure"));
    assert_eq!(state.session.tabs[1].structure_section.as_deref(), Some("indexes"));
    let text = fs::read_to_string(store.path()).unwrap();
    assert!(text.contains("林夏😀"), "{text}");
    assert!(!text.contains("should-not-persist"), "{text}");
    assert!(!text.contains("phrase-should-not-persist"), "{text}");
    assert!(!text.contains("uncommitted-secret"), "{text}");
    assert!(!text.contains("\"password\""), "{text}");
    assert!(!text.contains("sshPassphrase"), "{text}");
    let parent = store.path().parent().unwrap();
    let leftovers: Vec<_> = fs::read_dir(parent).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.contains(".tmp")).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[tokio::test]
async fn three_platform_fixtures_import_without_touching_sources() {
    let (session, shell) = legacy_json();
    let session_text = session.to_string();
    let shell_text = shell.to_string();
    let cases = [
        (Platform::Windows, "windows"),
        (Platform::Macos, "macos"),
        (Platform::Linux, "linux"),
    ];
    for (platform, name) in cases {
        let legacy = temp_dir(name);
        let data = temp_dir(&format!("{name}-data"));
        match platform {
            Platform::Windows => write_windows(&legacy, &session_text, &shell_text),
            Platform::Macos => {
                let path = legacy.join("WebKit").join("app.rillsql.desktop").join("WebsiteData").join("LocalStorage").join("https_tauri.localhost_0.localstorage");
                write_webkit(&path, &encode_utf16_le(&session_text), &encode_utf16_le(&shell_text)).await;
            }
            Platform::Linux => {
                let path = legacy.join("localstorage").join("localstorage.sqlite3");
                write_webkit(&path, session_text.as_bytes(), shell_text.as_bytes()).await;
            }
        }
        let before = fingerprint(&legacy);
        let store = StateStore::new(&data);
        let report = store.import_legacy(&legacy, platform).await;
        assert!(report.imported, "{platform:?} {}", report.warning.unwrap_or_default());
        assert!(report.wrote_state);
        assert_imported(&store).await;
        assert_eq!(fingerprint(&legacy), before, "{platform:?} 旧文件被改写");
        let _ = fs::remove_dir_all(&legacy);
        let _ = fs::remove_dir_all(&data);
    }
}

#[tokio::test]
async fn malformed_legacy_and_existing_state_are_left_in_place() {
    let (mut session, shell) = legacy_json();
    session["tabs"][0]["draft"] = json!(1);
    let legacy = temp_dir("bad");
    write_windows(&legacy, &session.to_string(), &shell.to_string());
    let before = fingerprint(&legacy);
    let data = temp_dir("bad-data");
    let store = StateStore::new(&data);
    let report = store.import_legacy(&legacy, Platform::Windows).await;
    assert!(!report.imported);
    assert!(!report.wrote_state);
    assert!(report.warning.as_deref().unwrap_or("").contains("没有写入"));
    assert!(!store.path().exists());
    assert_eq!(fingerprint(&legacy), before);

    let existing = super::document::AppState::new(super::document::ShellSettings::default(), super::document::SessionState::default());
    store.save(&existing).await.unwrap();
    let snapshot = fs::read(store.path()).unwrap();
    let unknown = data.join("unknown.json");
    fs::write(&unknown, b"{\"version\":9,\"nope\":true}\n").unwrap();
    let unknown_bytes = fs::read(&unknown).unwrap();
    assert!(super::parse_stored(&unknown_bytes).is_err());
    assert_eq!(fs::read(&unknown).unwrap(), unknown_bytes);

    let again = store.import_legacy(&legacy, Platform::Windows).await;
    assert!(!again.imported);
    assert!(!again.wrote_state);
    assert_eq!(fs::read(store.path()).unwrap(), snapshot);
    assert_eq!(fingerprint(&legacy), before);
    let _ = fs::remove_dir_all(&legacy);
    let _ = fs::remove_dir_all(&data);
}

#[tokio::test]
async fn atomic_write_uses_another_thread_and_abort_keeps_the_old_file() {
    let dir = temp_dir("atomic");
    let dest = dir.join("app-state.json");
    fs::write(&dest, b"OLD").unwrap();
    let staged = stage(&dest, b"NEW").unwrap();
    let err = staged.abort().unwrap_err();
    assert!(err.contains("未改动"), "{err}");
    assert_eq!(fs::read(&dest).unwrap(), b"OLD");
    let names: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().all(|name| !name.contains(".tmp")), "{names:?}");

    let caller = std::thread::current().id();
    let writer = write_atomic_thread(dest.clone(), b"NEW".to_vec()).await.unwrap();
    assert_ne!(caller, writer);
    assert_eq!(fs::read(&dest).unwrap(), b"NEW");
    let names: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().all(|name| !name.contains(".tmp")), "{names:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn session_work_item_spec_round_trips_and_old_state_without_it_still_parses() {
    let spec = "notes|笔记|main||customers|sqlite|dev";
    let mut state = AppState::new(ShellSettings::default(), SessionState::default());
    state.session.active_id = Some("table-1".into());
    state.session.tabs.push(SessionTab {
        id: "table-1".into(),
        title: "customers".into(),
        kind: "table".into(),
        spec: Some(spec.into()),
        draft: String::new(),
        connection_id: Some("notes".into()),
        connection_name: Some("笔记".into()),
        database: Some("main".into()),
        engine: Some("sqlite".into()),
        connection_status: None,
        target_text: None,
        target_notice: None,
        path: None,
        last_executed_sql: None,
        table_pane: None,
        structure_section: None,
        definition: None,
        diagram_schema: None,
        redis_key: None,
        doc_database: None,
        doc_collection: None,
        admin_schema: None,
        title_key: None,
        result_pane: None,
    });
    let bytes = to_bytes(&state).unwrap();
    let parsed = parse_stored(&bytes).unwrap();
    assert_eq!(parsed.session.tabs[0].spec.as_deref(), Some(spec));

    // 旧版本写出的 app-state.json 没有 spec 字段，仍应按无目标读取而不是判为损坏。
    let mut value: Value = serde_json::from_slice(&bytes).unwrap();
    for tab in value["session"]["tabs"].as_array_mut().unwrap() {
        tab.as_object_mut().unwrap().remove("spec");
    }
    let old = serde_json::to_vec(&value).unwrap();
    let parsed = parse_stored(&old).unwrap();
    assert_eq!(parsed.session.tabs[0].spec, None);
    assert_eq!(parsed.session.tabs[0].kind, "table");
}

#[test]
fn comfortable_density_normalizes_and_unknown_shell_values_do_not_stick() {
    let shell = shell_from_legacy(&json!({"density": "comfortable", "editorTheme": "nope", "locale": "fr"})).unwrap();
    assert_eq!(shell.density, "standard");
    assert_eq!(shell.editor_font, 13, "旧数据缺字号时按旧版默认");
    assert_eq!(shell.editor_theme, "studio");
    assert_eq!(shell.locale, "zh-CN");
}

/// 新安装按新默认显示；旧版数据缺字段或认不出时仍按旧版的紧凑与 13，不跟着新默认变。
#[test]
fn new_installs_and_legacy_data_keep_their_own_defaults() {
    let fresh = ShellSettings::default();
    assert_eq!((fresh.density.as_str(), fresh.editor_font), ("standard", 14));
    for old in [json!({}), json!({"density": "nope", "editorFont": "big"}), json!({"density": 3, "editorFont": null})] {
        let shell = shell_from_legacy(&old).unwrap();
        assert_eq!((shell.density.as_str(), shell.editor_font), ("compact", 13), "{old}");
    }
    let kept = shell_from_legacy(&json!({"density": "relaxed", "editorFont": 16})).unwrap();
    assert_eq!((kept.density.as_str(), kept.editor_font), ("relaxed", 16));
}

/// 已保存的紧凑与 13 就是用户的设置：重启后原样，不因为等于旧默认值而换掉。
#[tokio::test]
async fn a_saved_compact_density_and_font_survive_a_restart() {
    let dir = temp_dir("saved-compact");
    let store = StateStore::new(&dir);
    let state = AppState::new(ShellSettings { density: "compact".into(), editor_font: 13, ..Default::default() }, SessionState::default());
    store.save(&state).await.unwrap();
    let back = StateStore::new(&dir).load().await.unwrap();
    assert_eq!((back.shell.density.as_str(), back.shell.editor_font), ("compact", 13));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn legacy_editor_themes_migrate_smoothly_on_load_without_errors() {
    let cases = [
        ("auto", "studio"),
        ("contrast", "studio"),
        ("mono", "studio"),
        ("warm", "linen"),
        ("cool", "mist"),
        ("studio", "studio"),
        ("linen", "linen"),
        ("mist", "mist"),
        ("pine", "pine"),
        ("unknown-preset", "studio"),
    ];
    for (stored_theme, expected) in cases {
        let settings = ShellSettings { editor_theme: stored_theme.to_owned(), ..Default::default() };
        let raw = json!({
            "version": APP_STATE_VERSION,
            "shell": serde_json::to_value(&settings).unwrap(),
            "session": { "tabs": [], "activeId": null }
        });
        let parsed = parse_stored(&serde_json::to_vec(&raw).unwrap())
            .unwrap_or_else(|err| panic!("stored {stored_theme} should load cleanly: {err}"));
        assert_eq!(parsed.shell.editor_theme, expected, "parse_stored migration for {stored_theme}");

        let legacy = shell_from_legacy(&json!({ "editorTheme": stored_theme }))
            .unwrap_or_else(|err| panic!("legacy {stored_theme} should migrate cleanly: {err}"));
        assert_eq!(legacy.editor_theme, expected, "shell_from_legacy migration for {stored_theme}");
    }
}

#[tokio::test]
async fn old_sqlite_keyring_and_export_fixture_are_readable() {
    let dir = temp_dir("compat");
    let external = dir.join("订单.sqlite");
    fs::write(&external, b"external-db").unwrap();
    let connections = dir.join("connections.sqlite");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&connections).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE connections (
            id TEXT PRIMARY KEY, name TEXT NOT NULL, engine TEXT NOT NULL, env TEXT NOT NULL,
            host TEXT, port INTEGER, database_name TEXT, username TEXT, file_path TEXT,
            tls_mode TEXT, tls_server_name TEXT, ca_mode TEXT, ca_file TEXT, client_cert TEXT, client_key TEXT,
            ssh_host TEXT, ssh_port INTEGER, ssh_user TEXT, ssh_auth TEXT, ssh_key_path TEXT,
            password_saved INTEGER NOT NULL, ssh_password_saved INTEGER NOT NULL
        )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO connections (
            id, name, engine, env, host, port, database_name, username, file_path,
            tls_mode, tls_server_name, ca_mode, ca_file, client_cert, client_key,
            ssh_host, ssh_port, ssh_user, ssh_auth, ssh_key_path, password_saved, ssh_password_saved
        ) VALUES (
            'keep-id', '客户😀', 'sqlite', 'local', NULL, NULL, NULL, NULL, ?1,
            NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 1, 1
        )",
    )
    .bind(external.to_string_lossy().to_string())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("CREATE TABLE env_tags (id TEXT PRIMARY KEY, label TEXT NOT NULL, tone TEXT NOT NULL, position INTEGER NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO env_tags (id, label, tone, position) VALUES ('stage', '预发', 'prod', 0)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE app_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO app_meta (key, value) VALUES ('env_tags_seeded', '1')").execute(&pool).await.unwrap();
    pool.close().await;

    let listed = read_connections(&connections).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "keep-id");
    assert_eq!(listed[0].name, "客户😀");
    assert_eq!(listed[0].file_path.as_deref(), Some(external.to_string_lossy().as_ref()));
    assert!(listed[0].password_saved);
    let tags = read_env_tags(&connections).await.unwrap();
    assert!(tags.iter().any(|tag| tag.id == "stage" && tag.label == "预发"), "{tags:?}");
    assert_eq!(fs::read(&external).unwrap(), b"external-db");

    let history_path = dir.join("query-history.sqlite");
    let history = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&history_path).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE query_history (
            id TEXT PRIMARY KEY, sql TEXT NOT NULL, connection_id TEXT NOT NULL, connection_name TEXT NOT NULL,
            database_name TEXT NOT NULL, engine TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT,
            status TEXT NOT NULL, elapsed_ms INTEGER, summary TEXT NOT NULL
        )",
    )
    .execute(&history)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO query_history (
            id, sql, connection_id, connection_name, database_name, engine, started_at, finished_at, status, elapsed_ms, summary
        ) VALUES ('h1', ?1, 'keep-id', '客户库', '订单', 'postgres', '2020-01-01T00:00:00Z', NULL, 'ok', 3, '1 行')",
    )
    .bind("SELECT '林夏😀' AS 名称;")
    .execute(&history)
    .await
    .unwrap();
    history.close().await;
    let entries = read_history(&history_path).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, "h1");
    assert_eq!(entries[0].sql, "SELECT '林夏😀' AS 名称;");
    assert_eq!(entries[0].connection_id, "keep-id");

    let secrets = Arc::new(MemoryStore::default());
    secrets.put(&password_account("keep-id"), "db-secret-不会进文件").unwrap();
    secrets.put(&ssh_password_account("keep-id"), "ssh-secret").unwrap();
    assert_eq!(KEYRING_SERVICE, "app.rillsql.desktop");
    assert_eq!(KeyringStore::new().service_name(), KEYRING_SERVICE);
    let live_vault = super::compat::vault_store();
    assert_eq!(live_vault.vault_path(), Some(crate::connections::vault::vault_path_for(&crate::connections::default_config_path()).as_path()));
    assert_eq!(super::keyring_service(), KEYRING_SERVICE);
    assert_eq!(read_secret(secrets.as_ref(), &super::password_account_for("keep-id")).unwrap().as_deref(), Some("db-secret-不会进文件"));
    assert_eq!(read_secret(secrets.as_ref(), &super::ssh_password_account_for("keep-id")).unwrap().as_deref(), Some("ssh-secret"));
    let blob = fs::read(&connections).unwrap();
    let text = String::from_utf8_lossy(&blob);
    assert!(!text.contains("db-secret-不会进文件"));
    assert!(!text.contains("ssh-secret"));

    let export = include_bytes!("fixtures/connections-export.json");
    let parsed = read_connection_export(export, None).unwrap();
    assert_eq!(parsed.connections.len(), 1);
    assert_eq!(parsed.connections[0].id, "lite-legacy");
    assert_eq!(parsed.connections[0].name, "本地笔记😀");
    assert_eq!(parsed.connections[0].file_path.as_deref(), Some("C:/data/笔记.sqlite"));
    assert!(!parsed.connections[0].password_saved);
    assert!(!parsed.connections[0].ssh_password_saved);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn history_row_count_matches_inserted_legacy_row() {
    let dir = temp_dir("history-count");
    let path = dir.join("query-history.sqlite");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE query_history (
            id TEXT PRIMARY KEY, sql TEXT NOT NULL, connection_id TEXT NOT NULL, connection_name TEXT NOT NULL,
            database_name TEXT NOT NULL, engine TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT,
            status TEXT NOT NULL, elapsed_ms INTEGER, summary TEXT NOT NULL
        )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO query_history (
            id, sql, connection_id, connection_name, database_name, engine, started_at, finished_at, status, elapsed_ms, summary
        ) VALUES ('only', 'SELECT 1', 'c', 'n', 'd', 'sqlite', '2020-01-02T00:00:00Z', '2020-01-02T00:00:01Z', 'ok', 1, 'ok')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let count: i64 = sqlx::query("SELECT COUNT(*) FROM query_history").fetch_one(&pool).await.unwrap().try_get(0).unwrap();
    pool.close().await;
    let listed = read_history(&path).await.unwrap();
    assert_eq!(count, 1);
    assert_eq!(listed.len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn load_reads_off_the_caller_thread() {
    let dir = temp_dir("load-thread");
    let store = StateStore::new(&dir);
    store.save(&super::document::AppState::new(super::document::ShellSettings::default(), super::document::SessionState::default())).await.unwrap();
    let caller = std::thread::current().id();
    let (state, reader) = super::load_on_pool(store.path().to_path_buf()).await.unwrap();
    assert_eq!(state.version, APP_STATE_VERSION);
    assert_ne!(caller, reader);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn newer_leveldb_value_wins_when_shell_is_not_the_first_json() {
    let (session, shell) = legacy_json();
    let stale_session = json!({
        "tabs": [{"id": "old", "title": "旧", "kind": "query", "draft": "STALE-DRAFT"}],
        "activeId": "old"
    });
    let legacy = temp_dir("leveldb-newer");
    let dir = legacy.join("EBWebView").join("Default").join("Local Storage").join("leveldb");
    fs::create_dir_all(&dir).unwrap();
    let session_key = super::leveldb::local_storage_key("rillsql.session");
    let shell_key = super::leveldb::local_storage_key("rillsql.shell");
    let mut log = super::leveldb::encode_log(&[
        super::leveldb::LogBatch {
            sequence: 1,
            puts: vec![(session_key.clone(), super::leveldb::encode_latin1_value(&stale_session.to_string()))],
        },
        super::leveldb::LogBatch {
            sequence: 2,
            puts: vec![(shell_key.clone(), super::leveldb::encode_latin1_value(r#"{"theme":"system"}"#))],
        },
        super::leveldb::LogBatch {
            sequence: 5,
            puts: vec![(session_key, super::leveldb::encode_utf16_value(&session.to_string()))],
        },
    ]);
    log.extend(br#"rillsql.shell{"theme":"paper"}"#);
    fs::write(dir.join("000010.log"), &log).unwrap();
    let table = super::leveldb::encode_sst(&[(shell_key, super::leveldb::encode_utf16_value(&shell.to_string()), 9)]);
    fs::write(dir.join("000011.ldb"), table).unwrap();
    let before = fingerprint(&legacy);
    let data = temp_dir("leveldb-newer-data");
    let store = StateStore::new(&data);
    let report = store.import_legacy(&legacy, Platform::Windows).await;
    assert!(report.imported, "{}", report.warning.unwrap_or_default());
    assert_imported(&store).await;
    let state = store.load().await.unwrap();
    assert!(!state.session.tabs[0].draft.contains("STALE-DRAFT"));
    assert_ne!(state.shell.theme, "system");
    assert_ne!(state.shell.theme, "paper");
    assert_eq!(fingerprint(&legacy), before);

    let snapshot = fs::read(store.path()).unwrap();
    let again = store.import_legacy(&legacy, Platform::Windows).await;
    assert!(!again.imported);
    assert!(!again.wrote_state);
    assert_eq!(fs::read(store.path()).unwrap(), snapshot);
    assert_eq!(fingerprint(&legacy), before);
    let _ = fs::remove_dir_all(&legacy);
    let _ = fs::remove_dir_all(&data);
}

#[tokio::test]
async fn installed_webview_store_is_readable_when_the_root_is_provided() {
    let Ok(root) = std::env::var("RILLSQL_WEBVIEW_ROOT") else {
        return;
    };
    let data = temp_dir("installed-webview");
    let store = StateStore::new(&data);
    let report = store.import_legacy(Path::new(&root), Platform::Windows).await;
    let imported = report.imported;
    if !imported {
        let warning = report.warning.unwrap_or_default();
        let _ = fs::remove_dir_all(&data);
        panic!("已安装的 WebView 存储没有同时导入 session 和 shell：{warning}");
    }
    let state = match store.load().await {
        Ok(state) => state,
        Err(_) => {
            let _ = fs::remove_dir_all(&data);
            panic!("导入后的状态结构不完整");
        }
    };
    let session_ok = !state.session.tabs.is_empty() && state.session.tabs.iter().all(|tab| !tab.id.is_empty() && !tab.title.is_empty());
    let shell_ok = !state.shell.theme.is_empty() && !state.shell.locale.is_empty() && !state.shell.density.is_empty();
    let _ = fs::remove_dir_all(&data);
    assert!(session_ok, "session 键缺少标签结构");
    assert!(shell_ok, "shell 键缺少主题结构");
}

/// R19：常用字段模板随应用状态保存。版本 1 的文件读入时迁移为当前版本（没有模板）；
/// 保存后重新读入（模拟重启）模板仍在。
#[tokio::test]
async fn column_templates_migrate_from_v1_and_survive_a_restart() {
    use crate::ddl::templates::{ColumnTemplate, TemplateColumn, TemplateStore};
    use crate::ddl::DefaultSpec;
    assert_eq!(APP_STATE_VERSION, 2);
    let v1 = json!({
        "version": 1,
        "shell": serde_json::to_value(ShellSettings::default()).unwrap(),
        "session": { "tabs": [], "activeId": null }
    });
    let migrated = parse_stored(&serde_json::to_vec(&v1).unwrap()).expect("版本 1 可以迁移");
    assert_eq!(migrated.version, APP_STATE_VERSION, "读入即升到当前版本");
    assert_eq!(migrated.column_templates, TemplateStore::default(), "版本 1 没有模板");
    assert!(to_bytes(&migrated).is_ok(), "迁移后的状态可以按新版本写回");
    assert!(parse_stored(br#"{"version":3,"shell":{},"session":{"tabs":[]}}"#).is_err(), "更新的未知版本仍然拒绝");

    let dir = temp_dir("templates");
    let store = StateStore::new(&dir);
    let mut templates = TemplateStore::default();
    templates.hidden.push("builtin:softDelete".into());
    templates
        .upsert(ColumnTemplate {
            id: "custom:audit".into(),
            name: "审计字段".into(),
            engines: vec!["mysql".into()],
            columns: vec![
                TemplateColumn { name: "created_user_id".into(), type_name: "bigint".into(), nullable: false, default: DefaultSpec::Literal("0".into()), comment: "创建人".into() },
                TemplateColumn { name: "modified_user_id".into(), type_name: "bigint".into(), nullable: true, default: DefaultSpec::Null, comment: String::new() },
            ],
        })
        .unwrap();
    let state = AppState::new(ShellSettings::default(), SessionState::default()).with_templates(templates.clone());
    store.save(&state).await.expect("save");
    let text = fs::read_to_string(store.path()).unwrap();
    assert!(text.contains("\"version\": 2") && text.contains("columnTemplates") && text.contains("created_user_id"), "{text}");
    let reloaded = StateStore::new(&dir).load().await.expect("重启后读入");
    assert_eq!(reloaded.column_templates, templates, "重启后模板仍在");
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------- R3 列布局记忆

fn layout_key(table: &str) -> super::ColumnLayoutKey {
    super::ColumnLayoutKey { connection_id: "demo".into(), database: "shop".into(), schema: String::new(), table: table.into() }
}

#[test]
fn column_layouts_round_trip_through_the_file_and_are_kept_per_table() {
    let dir = temp_dir("column-layouts");
    let store = StateStore::new(&dir);
    let layout = super::ColumnLayout {
        order: vec!["total".into(), "id".into()],
        hidden: vec!["note".into()],
        frozen: Some("total".into()),
        widths: [("total".to_owned(), 180.0)].into_iter().collect(),
    };
    store.column_layouts().put_and_write(layout_key("orders"), layout.clone()).unwrap();
    // 默认布局不留记录。
    store.column_layouts().put_and_write(layout_key("customers"), super::ColumnLayout::default()).unwrap();
    let reopened = StateStore::new(&dir);
    assert_eq!(reopened.column_layouts().get(&layout_key("orders")), Some(layout));
    assert_eq!(reopened.column_layouts().get(&layout_key("customers")), None);
    assert_eq!(reopened.column_layouts().count(), 1);
    // 改回默认即删除记录，文件随之更新。
    reopened.column_layouts().put_and_write(layout_key("orders"), super::ColumnLayout::default()).unwrap();
    assert_eq!(StateStore::new(&dir).column_layouts().get(&layout_key("orders")), None);
}

#[test]
fn a_corrupt_column_layout_file_reads_as_empty_and_is_left_until_the_next_change() {
    let dir = temp_dir("column-layouts-corrupt");
    let path = dir.join(super::column_layout::COLUMN_LAYOUTS_FILE);
    fs::write(&path, b"{not json").unwrap();
    let store = StateStore::new(&dir);
    assert_eq!(store.column_layouts().count(), 0);
    assert_eq!(fs::read(&path).unwrap(), b"{not json", "只读时不改动原文件");
}

#[test]
fn column_layout_aligns_with_dropped_and_added_columns() {
    let columns: Vec<String> = ["id", "name", "added_at"].iter().map(|name| name.to_string()).collect();
    let layout = super::ColumnLayout {
        order: vec!["name".into(), "legacy_code".into(), "id".into()],
        hidden: vec!["legacy_code".into(), "id".into()],
        frozen: Some("legacy_code".into()),
        widths: [("legacy_code".to_owned(), 300.0), ("name".to_owned(), 150.0)].into_iter().collect(),
    };
    let aligned = layout.aligned(&columns);
    assert_eq!(aligned.order, vec!["name", "id", "added_at"], "删除的列被忽略，新增列追加到末尾");
    assert_eq!(aligned.hidden, vec!["id"]);
    assert_eq!(aligned.frozen, None);
    assert_eq!(aligned.widths.keys().cloned().collect::<Vec<_>>(), vec!["name".to_string()]);
    // 全部隐藏时恢复全部显示；顺序与原始一致时视为默认。
    let all_hidden = super::ColumnLayout { order: columns.clone(), hidden: columns.clone(), ..Default::default() }.aligned(&columns);
    assert!(all_hidden.is_default());
}

/// 界面偏好（R11 计划视图）：写盘后重开仍在；坏文件按默认读、只读时不动原文件。
#[test]
fn ui_prefs_remember_the_plan_view_across_restarts() {
    let dir = temp_dir("ui-prefs");
    let store = StateStore::new(&dir);
    assert_eq!(store.ui_prefs().get().plan_view, None, "没选过时为空");
    store.ui_prefs().update_and_write(|prefs| prefs.plan_view = Some("list".into())).unwrap();
    assert!(store.ui_prefs().update(|prefs| prefs.plan_view = Some("list".into())).is_none(), "没有变化不写盘");
    assert_eq!(StateStore::new(&dir).ui_prefs().get().plan_view.as_deref(), Some("list"));

    let path = dir.join(super::UI_PREFS_FILE);
    fs::write(&path, b"{not json").unwrap();
    assert_eq!(StateStore::new(&dir).ui_prefs().get(), super::UiPrefs::default());
    assert_eq!(fs::read(&path).unwrap(), b"{not json");
}
