use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};

use crate::adapters::profile_import::import_display_value;
use crate::connections::groups::ConnectionGroup;
use crate::connections::model::{
    CaMode, Engine, EnvTag, SavedConnection, SshAuthKind, SshSettings, TlsMode, TlsSettings,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportConflictKind {
    Duplicate,
    NameTaken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportConflict {
    pub kind: ImportConflictKind,
    pub existing_name: String,
    pub existing_target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImportInsert {
    Inserted,
    Conflict(ImportConflict),
    MissingEnvironment,
}

/// 比较已经规范化的连接，来源 ID 和本机保存密码的状态不参与判重。
pub(crate) fn import_conflict(candidate: &SavedConnection, existing: &SavedConnection) -> Option<ImportConflict> {
    let same_target = candidate.engine == existing.engine
        && candidate.host == existing.host
        && candidate.port == existing.port
        && candidate.database == existing.database
        && candidate.file_path == existing.file_path
        && candidate.username == existing.username
        && candidate.replica_set == existing.replica_set
        && candidate.ssh == existing.ssh
        && candidate.tls == existing.tls
        && candidate.env == existing.env;
    let kind = if same_target {
        ImportConflictKind::Duplicate
    } else if candidate.name.trim() == existing.name.trim() {
        ImportConflictKind::NameTaken
    } else {
        return None;
    };
    // 旧配置可能把含凭据的整串 URI 用作主机或默认名称。
    let target = match &existing.file_path {
        Some(path) => import_display_value(path),
        None => {
            let host = existing.host.as_deref().unwrap_or_default();
            let mut target = import_display_value(host);
            if let Some(port) = existing.port.filter(|_| !host.contains("://")) {
                target.push_str(&format!(":{port}"));
            }
            if let Some(database) = &existing.database {
                target.push('/');
                target.push_str(&import_display_value(database));
            }
            target
        }
    };
    Some(ImportConflict {
        kind,
        existing_name: import_display_value(&existing.name),
        existing_target: target,
    })
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

/// 只读入口等锁的时间上限：守卫的判定预算只有 2 秒，等不到锁就尽快失败，由调用方按「无法判定」拦截。
const READ_ONLY_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

impl Store {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, sqlx::Error> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(sqlx::Error::Io)?;
        }
        let options = SqliteConnectOptions::new().filename(&path).create_if_missing(true);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await?;
        let store = Self { pool };
        store.migrate().await?;
        Ok(store)
    }

    /// 只读打开一个已经存在的配置库：不建目录、不建库、不跑迁移，也不对它取写锁。
    ///
    /// 只读守卫用它读一列配置：配置库正被应用自己写入时（导入逐行保存、每次写后的 checkpoint），
    /// 重开不会和这些写入争锁。文件不存在或打不开时返回错误，磁盘上不会因此多出一个配置库。
    /// 等锁最多 [`READ_ONLY_BUSY_TIMEOUT`]：守卫的判定预算只有 2 秒，等不到就按「无法判定」拦截。
    pub async fn open_read_only(path: impl AsRef<Path>) -> Result<Self, sqlx::Error> {
        let path = path.as_ref().to_path_buf();
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .read_only(true)
            .create_if_missing(false)
            .busy_timeout(READ_ONLY_BUSY_TIMEOUT);
        let pool = SqlitePoolOptions::new().max_connections(1).connect_with(options).await?;
        Ok(Self { pool })
    }

    async fn migrate(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS connections (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                engine TEXT NOT NULL,
                env TEXT NOT NULL,
                host TEXT,
                port INTEGER,
                database_name TEXT,
                username TEXT,
                file_path TEXT,
                tls_mode TEXT,
                tls_server_name TEXT,
                ca_mode TEXT,
                ca_file TEXT,
                client_cert TEXT,
                client_key TEXT,
                ssh_host TEXT,
                ssh_port INTEGER,
                ssh_user TEXT,
                ssh_auth TEXT,
                ssh_key_path TEXT,
                password_saved INTEGER NOT NULL,
                ssh_password_saved INTEGER NOT NULL,
                replica_set TEXT,
                read_only INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&self.pool)
        .await?;
        // 旧配置库补列（MongoDB 副本集参数，R12）；列已存在时报错直接忽略。
        if let Err(err) = sqlx::query("ALTER TABLE connections ADD COLUMN replica_set TEXT").execute(&self.pool).await {
            let text = err.to_string();
            if !text.contains("duplicate column") {
                return Err(err);
            }
        }
        // R1：连接级只读开关。旧配置库没有这一列：补列后存量连接默认可写，升级前后行为一致。
        if let Err(err) = sqlx::query("ALTER TABLE connections ADD COLUMN read_only INTEGER NOT NULL DEFAULT 0").execute(&self.pool).await {
            let text = err.to_string();
            if !text.contains("duplicate column") {
                return Err(err);
            }
        }
        // R6：连接的手动顺序。旧库补列时按名称（同名按 id）初始化，保持升级前看到的顺序。
        // 同一个 position 在每个容器（某个分组或未分组）内比较，跨容器重复无妨。
        match sqlx::query("ALTER TABLE connections ADD COLUMN position INTEGER").execute(&self.pool).await {
            Ok(_) => {
                sqlx::query(
                    "UPDATE connections SET position = (
                        SELECT COUNT(*) FROM connections AS other
                        WHERE other.name < connections.name OR (other.name = connections.name AND other.id < connections.id)
                    )",
                )
                .execute(&self.pool)
                .await?;
            }
            Err(err) => {
                if !err.to_string().contains("duplicate column") {
                    return Err(err);
                }
            }
        }
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ssh_host_keys (
                ssh_host TEXT NOT NULL,
                ssh_port INTEGER NOT NULL,
                algorithm TEXT NOT NULL,
                fingerprint TEXT NOT NULL,
                PRIMARY KEY (ssh_host, ssh_port)
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS env_tags (
                id TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                tone TEXT NOT NULL,
                position INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS app_meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        // 最近成功打开时间单独一张表：连接定义（含导出/导入）不因“用过”而改变形状，
        // 存量库只多一张空表，未使用过的连接保持原排序。
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS connection_usage (
                id TEXT PRIMARY KEY,
                last_used_at INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        // 用户分组与成员关系各一张表：分组只是组织元数据，连接定义（含导出/导入形状）
        // 一个字段都不改；没有分组时两张表是空的，存量连接天然是“未分组”。
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS connection_groups (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                position INTEGER NOT NULL,
                collapsed INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS connection_group_members (
                connection_id TEXT PRIMARY KEY,
                group_id TEXT NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;
        // 按连接保存的浏览偏好（如键空间分隔符与模板规则）。只是界面偏好，不进连接定义与导出形状。
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS connection_prefs (
                id TEXT NOT NULL,
                ns TEXT NOT NULL,
                value TEXT NOT NULL,
                PRIMARY KEY (id, ns)
            )",
        )
        .execute(&self.pool)
        .await?;
        // 迁移只清理悬空引用，不删任何连接行：删过连接、导入过别的库之后仍能自洽。
        sqlx::query(
            "DELETE FROM connection_group_members
             WHERE connection_id NOT IN (SELECT id FROM connections)
                OR group_id NOT IN (SELECT id FROM connection_groups)",
        )
        .execute(&self.pool)
        .await?;
        self.seed_env_tags().await?;
        Ok(())
    }

    /// 只在第一次打开配置库时放入原来的四个标签。用户删光之后不再补回去。
    async fn seed_env_tags(&self) -> Result<(), sqlx::Error> {
        let row = sqlx::query("SELECT value FROM app_meta WHERE key = 'env_tags_seeded'")
            .fetch_optional(&self.pool)
            .await?;
        let seeded: Option<String> = row.as_ref().map(|item| item.try_get(0)).transpose()?;
        if seeded.as_deref() == Some("1") {
            return Ok(());
        }
        for (position, (id, label, tone)) in [
            ("dev", "开发", "dev"),
            ("test", "测试", "test"),
            ("prod", "生产", "prod"),
            ("local", "本地", "local"),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query("INSERT OR IGNORE INTO env_tags (id, label, tone, position) VALUES (?1, ?2, ?3, ?4)")
                .bind(id)
                .bind(label)
                .bind(tone)
                .bind(i64::try_from(position).unwrap_or(0))
                .execute(&self.pool)
                .await?;
        }
        sqlx::query(
            "INSERT INTO app_meta (key, value) VALUES ('env_tags_seeded', '1')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn upsert(&self, connection: &SavedConnection) -> Result<(), sqlx::Error> {
        write_connection(&mut *self.pool.acquire().await?, connection, true).await?;
        self.checkpoint().await?;
        Ok(())
    }

    /// 逐条在同一 SQLite 写锁下检查并新增，多个应用实例也会看到先提交的连接。
    pub(crate) async fn insert_imported(&self, candidate: &SavedConnection) -> Result<ImportInsert, sqlx::Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for existing in list_connections(&mut tx, Some(candidate)).await? {
            if let Some(conflict) = import_conflict(candidate, &existing) {
                tx.rollback().await?;
                return Ok(ImportInsert::Conflict(conflict));
            }
        }
        if candidate.env != super::model::ENV_NONE {
            let usable_tag: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM env_tags WHERE id = ?1 AND (?1 <> 'prod' OR tone = 'prod'))",
            )
                .bind(&candidate.env)
                .fetch_one(&mut *tx)
                .await?;
            if !usable_tag {
                tx.rollback().await?;
                return Ok(ImportInsert::MissingEnvironment);
            }
        }
        write_connection(&mut tx, candidate, false).await?;
        tx.commit().await?;
        Ok(ImportInsert::Inserted)
    }

    pub async fn list(&self) -> Result<Vec<SavedConnection>, sqlx::Error> {
        list_connections(&mut *self.pool.acquire().await?, None).await
    }

    pub async fn get(&self, id: &str) -> Result<Option<SavedConnection>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, name, engine, env, host, port, database_name, username, file_path,
                    tls_mode, tls_server_name, ca_mode, ca_file, client_cert, client_key,
                    ssh_host, ssh_port, ssh_user, ssh_auth, ssh_key_path,
                    password_saved, ssh_password_saved, replica_set, read_only
             FROM connections WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(row_to_connection).transpose()
    }

    /// 这条连接是否开了只读；连接不存在时为 None。只查一列，不读整行：
    /// 只读守卫每次写入前都要判定一次，不能为它把整行配置读一遍。
    pub async fn read_only(&self, id: &str) -> Result<Option<bool>, sqlx::Error> {
        let flag: Option<i64> = sqlx::query_scalar("SELECT read_only FROM connections WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(flag.map(|value| value != 0))
    }

    pub async fn delete(&self, id: &str) -> Result<Option<SavedConnection>, sqlx::Error> {
        let existing = self.get(id).await?;
        sqlx::query("DELETE FROM connections WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM connection_usage WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM connection_prefs WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        // 分组是组织元数据：连接删掉就一起清掉它的成员关系，分组本身留下。
        sqlx::query("DELETE FROM connection_group_members WHERE connection_id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.checkpoint().await?;
        Ok(existing)
    }

    /// 按连接、按命名空间读一份偏好（JSON 文本）。
    pub async fn prefs(&self, id: &str, ns: &str) -> Result<Option<String>, sqlx::Error> {
        let row = sqlx::query("SELECT value FROM connection_prefs WHERE id = ?1 AND ns = ?2")
            .bind(id)
            .bind(ns)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(|row| row.try_get::<String, _>(0)).transpose()
    }

    pub async fn save_prefs(&self, id: &str, ns: &str, value: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO connection_prefs (id, ns, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(id, ns) DO UPDATE SET value = excluded.value",
        )
        .bind(id)
        .bind(ns)
        .bind(value)
        .execute(&self.pool)
        .await?;
        self.checkpoint().await?;
        Ok(())
    }

    /// 记一次成功打开。只写使用时间，不碰连接定义；密码等机密仍只在系统凭据库。
    /// 时间戳严格递增（同一毫秒内的连续打开也能分出先后），排序不依赖 id 或插入顺序。
    pub async fn touch_last_used(&self, id: &str, at: i64) -> Result<(), sqlx::Error> {
        let row = sqlx::query("SELECT COALESCE(MAX(last_used_at), 0) FROM connection_usage")
            .fetch_one(&self.pool)
            .await?;
        let highest: i64 = row.try_get(0)?;
        let at = at.max(highest.saturating_add(1));
        sqlx::query(
            "INSERT INTO connection_usage (id, last_used_at) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET last_used_at = excluded.last_used_at",
        )
        .bind(id)
        .bind(at)
        .execute(&self.pool)
        .await?;
        self.checkpoint().await?;
        Ok(())
    }

    /// 最近使用时间，最新在前。时间相同的按 id 稳定排序，不靠 SQLite 的行序。
    pub async fn last_used(&self) -> Result<Vec<(String, i64)>, sqlx::Error> {
        let rows = sqlx::query("SELECT id, last_used_at FROM connection_usage ORDER BY last_used_at DESC, id")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| Ok((row.try_get::<String, _>(0)?, row.try_get::<i64, _>(1)?)))
            .collect()
    }

    pub async fn host_key(&self, host: &str, port: u16) -> Result<Option<String>, sqlx::Error> {
        let row = sqlx::query("SELECT fingerprint FROM ssh_host_keys WHERE ssh_host = ?1 AND ssh_port = ?2")
            .bind(host)
            .bind(i64::from(port))
            .fetch_optional(&self.pool)
            .await?;
        row.map(|row| row.try_get(0)).transpose()
    }

    pub async fn save_host_key(&self, host: &str, port: u16, algorithm: &str, fingerprint: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO ssh_host_keys (ssh_host, ssh_port, algorithm, fingerprint)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(ssh_host, ssh_port) DO UPDATE SET algorithm = excluded.algorithm, fingerprint = excluded.fingerprint",
        )
        .bind(host)
        .bind(i64::from(port))
        .bind(algorithm)
        .bind(fingerprint)
        .execute(&self.pool)
        .await?;
        self.checkpoint().await?;
        Ok(())
    }

    pub async fn delete_host_key(&self, host: &str, port: u16) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM ssh_host_keys WHERE ssh_host = ?1 AND ssh_port = ?2")
            .bind(host)
            .bind(i64::from(port))
            .execute(&self.pool)
            .await?;
        self.checkpoint().await?;
        Ok(())
    }

    pub async fn ssh_host_still_used(&self, host: &str, port: u16, except_id: &str) -> Result<bool, sqlx::Error> {
        let row = sqlx::query(
            "SELECT COUNT(*) FROM connections WHERE ssh_host = ?1 AND ssh_port = ?2 AND id <> ?3",
        )
        .bind(host)
        .bind(i64::from(port))
        .bind(except_id)
        .fetch_one(&self.pool)
        .await?;
        let count: i64 = row.try_get(0)?;
        Ok(count > 0)
    }

    pub async fn list_tags(&self) -> Result<Vec<EnvTag>, sqlx::Error> {
        let rows = sqlx::query("SELECT id, label, tone, position FROM env_tags ORDER BY position, label")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(row_to_tag).collect()
    }

    pub async fn tag(&self, id: &str) -> Result<Option<EnvTag>, sqlx::Error> {
        let row = sqlx::query("SELECT id, label, tone, position FROM env_tags WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_tag).transpose()
    }

    pub async fn label_taken(&self, label: &str, except_id: &str) -> Result<bool, sqlx::Error> {
        let row = sqlx::query("SELECT COUNT(*) FROM env_tags WHERE label = ?1 AND id <> ?2")
            .bind(label)
            .bind(except_id)
            .fetch_one(&self.pool)
            .await?;
        let count: i64 = row.try_get(0)?;
        Ok(count > 0)
    }

    pub async fn next_tag_position(&self) -> Result<i64, sqlx::Error> {
        let row = sqlx::query("SELECT COALESCE(MAX(position), -1) + 1 FROM env_tags")
            .fetch_one(&self.pool)
            .await?;
        row.try_get(0)
    }

    pub async fn upsert_tag(&self, tag: &EnvTag) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO env_tags (id, label, tone, position) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET label = excluded.label, tone = excluded.tone, position = excluded.position",
        )
        .bind(&tag.id)
        .bind(&tag.label)
        .bind(&tag.tone)
        .bind(tag.position)
        .execute(&self.pool)
        .await?;
        self.checkpoint().await?;
        Ok(())
    }

    /// 把一条连接移出它的标签：只改 env，连接配置与机密都不动。返回是否找到这条连接。
    pub async fn clear_env(&self, id: &str) -> Result<bool, sqlx::Error> {
        let done = sqlx::query("UPDATE connections SET env = 'none' WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.checkpoint().await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn delete_tag(&self, id: &str) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE connections SET env = 'none' WHERE env = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM env_tags WHERE id = ?1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.checkpoint().await?;
        Ok(())
    }

    pub async fn list_groups(&self) -> Result<Vec<ConnectionGroup>, sqlx::Error> {
        let rows = sqlx::query("SELECT id, name, position, collapsed FROM connection_groups ORDER BY position, name, id")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(row_to_group).collect()
    }

    pub async fn group(&self, id: &str) -> Result<Option<ConnectionGroup>, sqlx::Error> {
        let row = sqlx::query("SELECT id, name, position, collapsed FROM connection_groups WHERE id = ?1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(row_to_group).transpose()
    }

    pub async fn next_group_position(&self) -> Result<i64, sqlx::Error> {
        let row = sqlx::query("SELECT COALESCE(MAX(position), -1) + 1 FROM connection_groups")
            .fetch_one(&self.pool)
            .await?;
        row.try_get(0)
    }

    pub async fn upsert_group(&self, group: &ConnectionGroup) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO connection_groups (id, name, position, collapsed) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, position = excluded.position, collapsed = excluded.collapsed",
        )
        .bind(&group.id)
        .bind(&group.name)
        .bind(group.position)
        .bind(i64::from(u8::from(group.collapsed)))
        .execute(&self.pool)
        .await?;
        self.checkpoint().await?;
        Ok(())
    }

    /// 删分组只删分组和它的成员关系，连接行一个都不动：失败的删除也不会丢连接。
    pub async fn delete_group(&self, id: &str) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM connection_group_members WHERE group_id = ?1").bind(id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM connection_groups WHERE id = ?1").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        self.checkpoint().await?;
        Ok(())
    }

    pub async fn set_group_collapsed(&self, id: &str, collapsed: bool) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE connection_groups SET collapsed = ?2 WHERE id = ?1")
            .bind(id)
            .bind(i64::from(u8::from(collapsed)))
            .execute(&self.pool)
            .await?;
        self.checkpoint().await?;
        Ok(())
    }

    /// 连接 id → 分组 id。没有行的连接就是未分组，不写哨兵值。
    pub async fn memberships(&self) -> Result<Vec<(String, String)>, sqlx::Error> {
        let rows = sqlx::query("SELECT connection_id, group_id FROM connection_group_members")
            .fetch_all(&self.pool)
            .await?;
        rows.iter()
            .map(|row| Ok((row.try_get::<String, _>(0)?, row.try_get::<String, _>(1)?)))
            .collect()
    }

    /// R6：把一个容器（分组，或 None 表示未分组）里的连接按给定顺序重排。
    /// 列表里的连接一并归入这个容器：拖到别的分组某个位置也是这一条命令。
    pub async fn reorder_connections(&self, group: Option<&str>, ordered_ids: &[String]) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for (position, id) in ordered_ids.iter().enumerate() {
            sqlx::query("UPDATE connections SET position = ?2 WHERE id = ?1")
                .bind(id)
                .bind(i64::try_from(position).unwrap_or(i64::MAX))
                .execute(&mut *tx)
                .await?;
            match group {
                Some(group) => {
                    sqlx::query(
                        "INSERT INTO connection_group_members (connection_id, group_id) VALUES (?1, ?2)
                         ON CONFLICT(connection_id) DO UPDATE SET group_id = excluded.group_id",
                    )
                    .bind(id)
                    .bind(group)
                    .execute(&mut *tx)
                    .await?;
                }
                None => {
                    sqlx::query("DELETE FROM connection_group_members WHERE connection_id = ?1").bind(id).execute(&mut *tx).await?;
                }
            }
        }
        tx.commit().await?;
        self.checkpoint().await?;
        Ok(())
    }

    /// R6：分组按给定顺序重排；没列出的分组保持原位置、排在后面。
    pub async fn reorder_groups(&self, ordered_ids: &[String]) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let count = i64::try_from(ordered_ids.len()).unwrap_or(i64::MAX);
        sqlx::query("UPDATE connection_groups SET position = position + ?1").bind(count).execute(&mut *tx).await?;
        for (position, id) in ordered_ids.iter().enumerate() {
            sqlx::query("UPDATE connection_groups SET position = ?2 WHERE id = ?1")
                .bind(id)
                .bind(i64::try_from(position).unwrap_or(i64::MAX))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        self.checkpoint().await?;
        Ok(())
    }

    /// R6（导入）：按给定顺序把连接接到容器末尾；`group` 为 None 时只排序、不改成员关系。
    pub async fn append_in_order(&self, group: Option<&str>, ids: &[String]) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for id in ids {
            sqlx::query(
                "UPDATE connections SET position = (SELECT COALESCE(MAX(position), -1) + 1 FROM connections) WHERE id = ?1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            if let Some(group) = group {
                sqlx::query(
                    "INSERT INTO connection_group_members (connection_id, group_id) VALUES (?1, ?2)
                     ON CONFLICT(connection_id) DO UPDATE SET group_id = excluded.group_id",
                )
                .bind(id)
                .bind(group)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        self.checkpoint().await?;
        Ok(())
    }

    /// 移到某个容器的末尾：位置取全部连接的最大值 + 1。
    async fn move_to_end(&self, connection_id: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE connections SET position = (SELECT COALESCE(MAX(position), -1) + 1 FROM connections) WHERE id = ?1",
        )
        .bind(connection_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn assign_group(&self, connection_id: &str, group: Option<&str>) -> Result<(), sqlx::Error> {
        // 换了分组就排到新分组的末尾；没换（重复拖到同一组）位置不动。
        let current: Option<String> = sqlx::query_scalar("SELECT group_id FROM connection_group_members WHERE connection_id = ?1")
            .bind(connection_id)
            .fetch_optional(&self.pool)
            .await?;
        if current.as_deref() != group {
            self.move_to_end(connection_id).await?;
        }
        match group {
            Some(group) => {
                sqlx::query(
                    "INSERT INTO connection_group_members (connection_id, group_id) VALUES (?1, ?2)
                     ON CONFLICT(connection_id) DO UPDATE SET group_id = excluded.group_id",
                )
                .bind(connection_id)
                .bind(group)
                .execute(&self.pool)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM connection_group_members WHERE connection_id = ?1")
                    .bind(connection_id)
                    .execute(&self.pool)
                    .await?;
            }
        }
        self.checkpoint().await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn testing_insert_membership(&self, connection_id: &str, group_id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT OR REPLACE INTO connection_group_members (connection_id, group_id) VALUES (?1, ?2)")
            .bind(connection_id)
            .bind(group_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    #[cfg(test)]
    pub async fn testing_set_env(&self, id: &str, env: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE connections SET env = ?1 WHERE id = ?2")
            .bind(env)
            .bind(id)
            .execute(&self.pool)
            .await?;
        self.checkpoint().await?;
        Ok(())
    }

    async fn checkpoint(&self) -> Result<(), sqlx::Error> {
        sqlx::query(crate::adapters::sqlite::connect::LOCAL_STORE_CHECKPOINT).execute(&self.pool).await?;
        Ok(())
    }
}

async fn write_connection(
    db: &mut sqlx::SqliteConnection,
    connection: &SavedConnection,
    update_existing: bool,
) -> Result<(), sqlx::Error> {
    let tls = connection.tls.as_ref();
    let ssh = connection.ssh.as_ref();
    let mut statement = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "INSERT INTO connections (
                id, name, engine, env, host, port, database_name, username, file_path,
                tls_mode, tls_server_name, ca_mode, ca_file, client_cert, client_key,
                ssh_host, ssh_port, ssh_user, ssh_auth, ssh_key_path,
                password_saved, ssh_password_saved, replica_set, read_only, position
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24,
                (SELECT COALESCE(MAX(position), -1) + 1 FROM connections))",
    );
    if update_existing {
        statement.push(
            " ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                engine = excluded.engine,
                env = excluded.env,
                host = excluded.host,
                port = excluded.port,
                database_name = excluded.database_name,
                username = excluded.username,
                file_path = excluded.file_path,
                tls_mode = excluded.tls_mode,
                tls_server_name = excluded.tls_server_name,
                ca_mode = excluded.ca_mode,
                ca_file = excluded.ca_file,
                client_cert = excluded.client_cert,
                client_key = excluded.client_key,
                ssh_host = excluded.ssh_host,
                ssh_port = excluded.ssh_port,
                ssh_user = excluded.ssh_user,
                ssh_auth = excluded.ssh_auth,
                ssh_key_path = excluded.ssh_key_path,
                password_saved = excluded.password_saved,
                ssh_password_saved = excluded.ssh_password_saved,
                replica_set = excluded.replica_set,
                read_only = excluded.read_only",
        );
    }
    statement.build()
        .bind(&connection.id)
        .bind(&connection.name)
        .bind(connection.engine.as_str())
        .bind(&connection.env)
        .bind(&connection.host)
        .bind(connection.port.map(i64::from))
        .bind(&connection.database)
        .bind(&connection.username)
        .bind(&connection.file_path)
        .bind(tls.map(|item| item.mode.as_str()))
        .bind(tls.map(|item| item.server_name.clone()))
        .bind(tls.map(|item| item.ca_mode.as_str()))
        .bind(tls.and_then(|item| item.ca_file.clone()))
        .bind(tls.and_then(|item| item.client_cert.clone()))
        .bind(tls.and_then(|item| item.client_key.clone()))
        .bind(ssh.map(|item| item.host.clone()))
        .bind(ssh.map(|item| i64::from(item.port)))
        .bind(ssh.map(|item| item.username.clone()))
        .bind(ssh.map(|item| item.auth.as_str()))
        .bind(ssh.and_then(|item| item.key_path.clone()))
        .bind(i64::from(u8::from(connection.password_saved)))
        .bind(i64::from(u8::from(connection.ssh_password_saved)))
        .bind(&connection.replica_set)
        .bind(i64::from(u8::from(connection.read_only)))
        .execute(db)
        .await?;
    Ok(())
}

async fn list_connections(db: &mut sqlx::SqliteConnection, candidate: Option<&SavedConnection>) -> Result<Vec<SavedConnection>, sqlx::Error> {
    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT id, name, engine, env, host, port, database_name, username, file_path,
                tls_mode, tls_server_name, ca_mode, ca_file, client_cert, client_key,
                ssh_host, ssh_port, ssh_user, ssh_auth, ssh_key_path,
                password_saved, ssh_password_saved, replica_set, read_only FROM connections",
    );
    if let Some(profile) = candidate {
        // 旧名称可带 Unicode 空白；SQL 只缩小候选，最终以 Rust 的 trim 比对。
        query.push(" WHERE instr(name, ").push_bind(&profile.name)
            .push(") > 0 OR (engine = ").push_bind(profile.engine.as_str())
            .push(" AND host IS ").push_bind(&profile.host)
            .push(" AND file_path IS ").push_bind(&profile.file_path).push(")");
    }
    // R6：按手动顺序列出；位置相同（或旧数据缺位置）时按名称、id 兜底。
    query.push(" ORDER BY COALESCE(position, 0), name, id");
    let rows = query.build().fetch_all(db).await?;
    rows.iter().map(row_to_connection).collect()
}

fn row_to_tag(row: &sqlx::sqlite::SqliteRow) -> Result<EnvTag, sqlx::Error> {
    Ok(EnvTag {
        id: row.try_get(0)?,
        label: row.try_get(1)?,
        tone: row.try_get(2)?,
        position: row.try_get(3)?,
    })
}

fn row_to_group(row: &sqlx::sqlite::SqliteRow) -> Result<ConnectionGroup, sqlx::Error> {
    Ok(ConnectionGroup {
        id: row.try_get(0)?,
        name: row.try_get(1)?,
        position: row.try_get(2)?,
        collapsed: row.try_get::<i64, _>(3)? != 0,
    })
}

fn row_to_connection(row: &sqlx::sqlite::SqliteRow) -> Result<SavedConnection, sqlx::Error> {
    let engine = Engine::parse(row.try_get::<String, _>(2)?.as_str()).map_err(|_| sqlx::Error::Protocol("未知引擎".into()))?;
    let env = {
        let value: String = row.try_get(3)?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            "none".to_owned()
        } else {
            trimmed.to_owned()
        }
    };
    let tls_mode: Option<String> = row.try_get(9)?;
    let tls = match tls_mode.as_deref().and_then(TlsMode::parse) {
        Some(mode) => Some(TlsSettings {
            mode,
            server_name: row.try_get::<Option<String>, _>(10)?.unwrap_or_default(),
            ca_mode: row
                .try_get::<Option<String>, _>(11)?
                .as_deref()
                .and_then(CaMode::parse)
                .unwrap_or(CaMode::System),
            ca_file: row.try_get(12)?,
            client_cert: row.try_get(13)?,
            client_key: row.try_get(14)?,
        }),
        None => None,
    };
    let ssh_host: Option<String> = row.try_get(15)?;
    let ssh = match ssh_host {
        Some(host) => Some(SshSettings {
            host,
            port: u16::try_from(row.try_get::<Option<i64>, _>(16)?.unwrap_or(22)).unwrap_or(22),
            username: row.try_get::<Option<String>, _>(17)?.unwrap_or_default(),
            auth: row
                .try_get::<Option<String>, _>(18)?
                .as_deref()
                .and_then(SshAuthKind::parse)
                .unwrap_or(SshAuthKind::Key),
            key_path: row.try_get(19)?,
        }),
        None => None,
    };
    Ok(SavedConnection {
        id: row.try_get(0)?,
        name: row.try_get(1)?,
        engine,
        env,
        host: row.try_get(4)?,
        port: row.try_get::<Option<i64>, _>(5)?.and_then(|port| u16::try_from(port).ok()),
        database: row.try_get(6)?,
        username: row.try_get(7)?,
        file_path: row.try_get(8)?,
        replica_set: row.try_get(22)?,
        tls,
        ssh,
        password_saved: row.try_get::<i64, _>(20)? != 0,
        ssh_password_saved: row.try_get::<i64, _>(21)? != 0,
        // 列由迁移补齐；外部工具写进 NULL 时按可写处理，不让一条连接凭空变成只读。
        read_only: row.try_get::<Option<i64>, _>(23)?.unwrap_or(0) != 0,
    })
}

#[cfg(test)]
pub fn persisted_bytes(path: &Path) -> Vec<u8> {
    let mut bytes = std::fs::read(path).unwrap_or_default();
    for suffix in ["-wal", "-shm"] {
        let extra = PathBuf::from(format!("{}{suffix}", path.display()));
        if let Ok(more) = std::fs::read(extra) {
            bytes.extend(more);
        }
    }
    bytes
}
