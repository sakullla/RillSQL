//! 用户自定义 SQL 片段（R4）：名称、触发前缀与正文，单独存放在 `sql-snippets.json`，
//! 与 `app-state.json` 同目录。片段是用户数据，不参与中英文翻译，也不含任何连接或行数据。
//! 读盘只在第一次访问时发生：文件不存在、损坏或版本不认识时按空列表处理，原文件不动。
//! 读不懂（损坏、版本不符、结构不对）以及有条目被丢弃（类型不符或语义非法）的原文件，
//! 在第一次被覆盖之前先另存一份备份，备份路径留在 `backup()` 里给界面显示。
//! 保存与删除先写盘再改内存：写失败时内存与文件都不变，界面可以把原因显示出来并让用户重试。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};

use super::atomic::write_atomic;

pub const SNIPPETS_FILE: &str = "sql-snippets.json";
const SNIPPETS_VERSION: u32 = 1;

/// 一条用户片段。`prefix` 是编辑器里触发补全的词，`body` 是选中后插入的正文。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snippet {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub body: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredFile {
    version: u32,
    #[serde(default)]
    snippets: Vec<Snippet>,
}

/// 保存或删除被拒绝的原因；界面按变体给出中英文说明，片段本身是用户数据不翻译。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnippetProblem {
    /// 名称为空。
    EmptyName,
    /// 触发前缀为空。
    EmptyPrefix,
    /// 正文为空。
    EmptyBody,
    /// 名称与另一条用户片段重复。
    DuplicateName(String),
    /// 触发前缀与另一条用户片段重复。
    DuplicatePrefix(String),
    /// 触发前缀与内置片段重复。
    BuiltinPrefix(String),
    /// 要编辑或删除的片段已经不存在。
    Missing(String),
    /// 进程内没有片段表（没有数据目录）；只出现在不经过应用启动的调用方。
    Unavailable,
    /// 写盘失败；内存与原文件都没有变。
    Write(String),
}

impl SnippetProblem {
    /// 界面文案键；界面自己按 `i18n` 取中英文。
    pub fn label_key(&self) -> &'static str {
        match self {
            SnippetProblem::EmptyName => "ui.settings.snippetEmptyName",
            SnippetProblem::EmptyPrefix => "ui.settings.snippetEmptyPrefix",
            SnippetProblem::EmptyBody => "ui.settings.snippetEmptyBody",
            SnippetProblem::DuplicateName(_) => "ui.settings.snippetDuplicateName",
            SnippetProblem::DuplicatePrefix(_) => "ui.settings.snippetDuplicatePrefix",
            SnippetProblem::BuiltinPrefix(_) => "ui.settings.snippetBuiltinPrefix",
            SnippetProblem::Missing(_) => "ui.settings.snippetMissing",
            SnippetProblem::Unavailable => "ui.settings.snippetUnavailable",
            SnippetProblem::Write(_) => "ui.settings.snippetWriteFailed",
        }
    }

    /// 文案里 `{value}` 占位符要填的内容；没有占位符的变体为空串。
    pub fn value(&self) -> &str {
        match self {
            SnippetProblem::DuplicateName(name) | SnippetProblem::DuplicatePrefix(name) | SnippetProblem::BuiltinPrefix(name) | SnippetProblem::Missing(name) => name,
            _ => "",
        }
    }

    /// 写盘失败的底层原因，原样显示给用户。
    pub fn detail(&self) -> &str {
        match self {
            SnippetProblem::Write(detail) => detail,
            _ => "",
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    loaded: bool,
    snippets: Vec<Snippet>,
    revision: u64,
    /// 读盘时原文件读不懂（损坏、版本不符、结构不对），或有条目被丢弃（类型不符、语义非法）：
    /// 下一次写盘前先把原文件另存一份备份。
    backup_pending: bool,
    /// 本进程已经为这样的原文件另存过的备份文件；界面把路径显示给用户。
    backup: Option<PathBuf>,
}

/// 进程内共享的用户片段表。克隆的 `StateStore` 共用同一份。
#[derive(Debug)]
pub struct SnippetStore {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl SnippetStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self { path: data_dir.as_ref().join(SNIPPETS_FILE), inner: Mutex::new(Inner::default()) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 读文件填充内存（只读一次）。文件不存在、损坏或版本不认识时按空列表处理，原文件不动。
    fn ensure_loaded(&self) {
        if self.lock().loaded {
            return;
        }
        let loaded = read_file(&self.path);
        let mut inner = self.lock();
        if !inner.loaded {
            inner.loaded = true;
            // 读不懂、或者有条目被丢掉：被丢掉的那几条只存在于原文件里，覆盖之前都要先留底。
            inner.backup_pending = match &loaded {
                Loaded::Unreadable => true,
                Loaded::Usable { dropped, .. } => *dropped > 0,
                Loaded::Missing => false,
            };
            inner.snippets = match loaded {
                Loaded::Usable { snippets, .. } => snippets,
                Loaded::Missing | Loaded::Unreadable => Vec::new(),
            };
        }
    }

    /// 当前的全部用户片段（按保存顺序）。
    pub fn list(&self) -> Vec<Snippet> {
        self.ensure_loaded();
        self.lock().snippets.clone()
    }

    /// 每次成功保存或删除加一；补全据此判断片段有没有变过。
    pub fn revision(&self) -> u64 {
        self.ensure_loaded();
        self.lock().revision
    }

    /// 原文件读不懂或有条目被丢弃、还没备份：下一次写盘（保存或删除）会先把原文件另存一份备份再覆盖。
    /// 正常文件（可解析、版本相符、没有条目被丢弃）与不存在的文件都不需要备份。
    pub fn backup_pending(&self) -> bool {
        self.ensure_loaded();
        self.lock().backup_pending
    }

    /// 本进程里为读不懂或有条目被丢弃的原文件另存的备份文件；没有备份过时为 `None`。
    pub fn backup(&self) -> Option<PathBuf> {
        self.ensure_loaded();
        self.lock().backup.clone()
    }

    /// 新增或编辑一条片段。`original` 是被编辑那条的名称（新增时为 `None`）；
    /// 校验不通过或写盘失败时不改内存也不改文件。
    pub fn upsert(&self, original: Option<&str>, name: &str, prefix: &str, body: &str) -> Result<(), SnippetProblem> {
        self.ensure_loaded();
        let mut inner = self.lock();
        let name = name.trim().to_owned();
        let prefix = prefix.trim().to_owned();
        if name.is_empty() {
            return Err(SnippetProblem::EmptyName);
        }
        if prefix.is_empty() {
            return Err(SnippetProblem::EmptyPrefix);
        }
        if body.trim().is_empty() {
            return Err(SnippetProblem::EmptyBody);
        }
        if let Some(original) = original {
            if !inner.snippets.iter().any(|have| have.name == original) {
                return Err(SnippetProblem::Missing(original.to_owned()));
            }
        }
        let others = inner.snippets.iter().filter(|have| Some(have.name.as_str()) != original);
        if others.clone().any(|have| same_key(&have.name, &name)) {
            return Err(SnippetProblem::DuplicateName(name));
        }
        if others.clone().any(|have| same_key(&have.prefix, &prefix)) {
            return Err(SnippetProblem::DuplicatePrefix(prefix));
        }
        if crate::query::complete::builtin_snippets().iter().any(|(label, _)| same_key(label, &prefix)) {
            return Err(SnippetProblem::BuiltinPrefix(prefix));
        }
        let snippet = Snippet { name, prefix, body: body.to_owned() };
        let mut next = inner.snippets.clone();
        match original.and_then(|original| next.iter().position(|have| have.name == original)) {
            Some(at) => next[at] = snippet,
            None => next.push(snippet),
        }
        self.commit(&mut inner, &next)?;
        inner.snippets = next;
        inner.revision = inner.revision.wrapping_add(1);
        Ok(())
    }

    /// 删除一条片段；不存在或写盘失败时不改内存也不改文件。
    pub fn remove(&self, name: &str) -> Result<(), SnippetProblem> {
        self.ensure_loaded();
        let mut inner = self.lock();
        let Some(at) = inner.snippets.iter().position(|have| have.name == name) else {
            return Err(SnippetProblem::Missing(name.to_owned()));
        };
        let mut next = inner.snippets.clone();
        next.remove(at);
        self.commit(&mut inner, &next)?;
        inner.snippets = next;
        inner.revision = inner.revision.wrapping_add(1);
        Ok(())
    }

    /// 写盘（保存与删除都走这里）：原文件读不懂或有条目被丢弃时，先把原文件另存一份备份再覆盖；
    /// 备份或写盘失败时原文件与内存都不变。备份成功之后原文件内容已经留底，之后的写盘不再重复备份。
    /// 删除要删的那条必须先在内存里找到才会走到这里：读不懂的文件按空列表读，删除直接报找不到，不会备份。
    fn commit(&self, inner: &mut Inner, next: &[Snippet]) -> Result<(), SnippetProblem> {
        if inner.backup_pending {
            let backup = backup_original(&self.path)?;
            inner.backup_pending = false;
            if backup.is_some() {
                inner.backup = backup;
            }
        }
        write_snippets(&self.path, next)
    }
}

/// 片段的身份比较与补全去重保持一致：都按小写比较。
fn same_key(left: &str, right: &str) -> bool {
    left.to_lowercase() == right.to_lowercase()
}

/// 读盘结果：只有「读不懂」或「有条目被丢弃」才需要在覆盖前备份原文件。
#[derive(Debug, PartialEq, Eq)]
enum Loaded {
    /// 文件不存在：没有可备份的原文件。
    Missing,
    /// 版本相符；逐条反序列化后留下的片段，以及被丢掉的条数（类型不符与语义非法的条目）。
    /// 被丢掉的条目只存在于原文件里，下一次覆盖前要先留底。
    Usable { snippets: Vec<Snippet>, dropped: usize },
    /// 解析失败、版本不符或结构不对：按空列表读，原文件不动，首次覆盖前先备份。
    Unreadable,
}

/// 读盘：解析失败、版本不符或 `snippets` 不是数组时按空列表处理，原文件不动；
/// 逐条反序列化——单条字段类型不符（例如 `name` 是数字）只丢那一条，其余合法片段照常可用；
/// 语义非法（空字段、重名、前缀撞内置）仍只丢那一条。被丢掉的条数随结果一起交回去，
/// 只要有一条被丢掉，覆盖这份文件之前就要先另存备份。
fn read_file(path: &Path) -> Loaded {
    let Ok(bytes) = std::fs::read(path) else {
        return Loaded::Missing;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Loaded::Unreadable;
    };
    let Some(file) = value.as_object() else {
        return Loaded::Unreadable;
    };
    if file.get("version").and_then(serde_json::Value::as_u64) != Some(u64::from(SNIPPETS_VERSION)) {
        return Loaded::Unreadable;
    }
    // 缺 `snippets` 键按空列表；写了却不是数组（null、字符串、数字）算读不懂，备份保住原文件。
    let entries: &[serde_json::Value] = match file.get("snippets") {
        None => &[],
        Some(value) => match value.as_array() {
            Some(entries) => entries,
            None => return Loaded::Unreadable,
        },
    };
    let mut kept: Vec<Snippet> = Vec::new();
    let mut dropped = 0usize;
    for entry in entries {
        // 类型不符的条目只丢这一条，不牵连其余片段。
        let Ok(snippet) = serde_json::from_value::<Snippet>(entry.clone()) else {
            dropped += 1;
            continue;
        };
        let name = snippet.name.trim();
        let prefix = snippet.prefix.trim();
        if name.is_empty() || prefix.is_empty() || snippet.body.trim().is_empty() {
            dropped += 1;
            continue;
        }
        if kept.iter().any(|have| same_key(&have.name, name) || same_key(&have.prefix, prefix)) {
            dropped += 1;
            continue;
        }
        if crate::query::complete::builtin_snippets().iter().any(|(label, _)| same_key(label, prefix)) {
            dropped += 1;
            continue;
        }
        kept.push(Snippet { name: name.to_owned(), prefix: prefix.to_owned(), body: snippet.body });
    }
    Loaded::Usable { snippets: kept, dropped }
}

/// 覆盖读不懂或有条目被丢弃的原文件之前把它另存一份：备份名不与已有文件重名，旧备份不会被新内容冲掉。
/// 原文件已经读不到（例如被外部删掉）时没有可留底的内容，返回 `None`。
fn backup_original(path: &Path) -> Result<Option<PathBuf>, SnippetProblem> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(None);
    };
    let backup = next_backup_path(path);
    write_atomic(&backup, &bytes).map_err(SnippetProblem::Write)?;
    Ok(Some(backup))
}

/// 第一个还不存在的备份路径：`sql-snippets.json.bak`、`.bak.1`、`.bak.2`……
fn next_backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|name| name.to_os_string()).unwrap_or_default();
    name.push(".bak");
    let first = path.with_file_name(&name);
    if !first.exists() {
        return first;
    }
    for index in 1..=999 {
        let mut numbered = name.clone();
        numbered.push(format!(".{index}"));
        let candidate = path.with_file_name(&numbered);
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

fn write_snippets(path: &Path, snippets: &[Snippet]) -> Result<(), SnippetProblem> {
    let file = StoredFile { version: SNIPPETS_VERSION, snippets: snippets.to_vec() };
    let mut bytes = serde_json::to_vec_pretty(&file).map_err(|err| SnippetProblem::Write(err.to_string()))?;
    bytes.push(b'\n');
    write_atomic(path, &bytes).map_err(SnippetProblem::Write)
}

static GLOBAL: OnceLock<Arc<SnippetStore>> = OnceLock::new();

/// 安装进程内唯一的片段表（`StateStore::new` 调用）；重复调用以第一次安装的目录为准。
/// 查询层的补全不持有 `StateStore`，只从这里取片段，所以内存里只有一份片段表，
/// 不会出现「设置页存了一份、补全读另一份」的分裂。生产只有一个数据目录；测试要独立目录时直接用 `SnippetStore::new`。
pub fn install_global(data_dir: impl AsRef<Path>) -> Arc<SnippetStore> {
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(SnippetStore::new(data_dir))))
}

/// 进程内片段表；没有安装过（例如只跑纯逻辑测试）时为 `None`，补全按没有用户片段处理。
pub fn global() -> Option<&'static Arc<SnippetStore>> {
    GLOBAL.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rillsql-snippets-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn snippets_round_trip_through_the_file_and_survive_a_restart() {
        let dir = temp_dir("round-trip");
        let store = SnippetStore::new(&dir);
        assert!(store.list().is_empty(), "没有文件时是空列表");
        assert_eq!(store.revision(), 0);
        store.upsert(None, "查订单", "sel", "SELECT * FROM ").unwrap();
        store.upsert(None, "连表", "jn", "JOIN  ON ").unwrap();
        assert_eq!(store.revision(), 2);
        let reopened = SnippetStore::new(&dir);
        assert_eq!(
            reopened.list(),
            vec![
                Snippet { name: "查订单".into(), prefix: "sel".into(), body: "SELECT * FROM ".into() },
                Snippet { name: "连表".into(), prefix: "jn".into(), body: "JOIN  ON ".into() },
            ],
            "重启后片段仍在，顺序不变"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn editing_keeps_the_position_and_deleting_removes_only_that_entry() {
        let dir = temp_dir("edit");
        let store = SnippetStore::new(&dir);
        store.upsert(None, "first", "a", "SELECT 1").unwrap();
        store.upsert(None, "second", "b", "SELECT 2").unwrap();
        store.upsert(Some("first"), "renamed", "aa", "SELECT 3").unwrap();
        let listed = store.list();
        assert_eq!(listed.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), ["renamed", "second"], "编辑不改变顺序");
        assert_eq!(listed[0].prefix, "aa");
        assert_eq!(listed[0].body, "SELECT 3");
        store.remove("second").unwrap();
        assert_eq!(store.list().len(), 1);
        assert!(matches!(store.remove("second"), Err(SnippetProblem::Missing(name)) if name == "second"), "删过的片段再删是找不到");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_duplicate_and_builtin_prefixes_are_rejected_without_touching_the_file() {
        let dir = temp_dir("reject");
        let store = SnippetStore::new(&dir);
        store.upsert(None, "keep", "kp", "SELECT 1").unwrap();
        let before = std::fs::read(store.path()).unwrap();
        assert_eq!(store.upsert(None, "  ", "x", "SELECT 1"), Err(SnippetProblem::EmptyName));
        assert_eq!(store.upsert(None, "n", "   ", "SELECT 1"), Err(SnippetProblem::EmptyPrefix));
        assert_eq!(store.upsert(None, "n", "x", "  \n "), Err(SnippetProblem::EmptyBody));
        assert_eq!(store.upsert(None, "KEEP", "x", "SELECT 1"), Err(SnippetProblem::DuplicateName("KEEP".into())));
        assert_eq!(store.upsert(None, "n", "KP", "SELECT 1"), Err(SnippetProblem::DuplicatePrefix("KP".into())));
        assert_eq!(store.upsert(None, "n", "select-from", "SELECT 1"), Err(SnippetProblem::BuiltinPrefix("select-from".into())));
        assert_eq!(store.upsert(Some("gone"), "n", "x", "SELECT 1"), Err(SnippetProblem::Missing("gone".into())));
        assert_eq!(std::fs::read(store.path()).unwrap(), before, "被拒绝的保存不改文件");
        assert_eq!(store.list().len(), 1, "原有片段不受影响");
        assert_eq!(store.revision(), 1, "被拒绝的保存不推进代次");
        // 编辑自己那条时，名称与前缀都不算和自己冲突。
        store.upsert(Some("keep"), "keep", "kp", "SELECT 2").unwrap();
        assert_eq!(store.list()[0].body, "SELECT 2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_or_unknown_version_file_reads_as_empty_and_is_left_alone() {
        let dir = temp_dir("corrupt");
        let path = dir.join(SNIPPETS_FILE);
        std::fs::write(&path, b"{ not json").unwrap();
        let store = SnippetStore::new(&dir);
        assert!(store.list().is_empty(), "坏文件按空列表读");
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json", "读盘不改写原文件");

        std::fs::write(&path, br#"{"version":99,"snippets":[{"name":"n","prefix":"p","body":"SELECT 1"}]}"#).unwrap();
        let newer = SnippetStore::new(&dir);
        assert!(newer.list().is_empty(), "版本不认识按空列表读");
        assert!(std::fs::read_to_string(&path).unwrap().contains("\"version\":99"), "版本不符时原文件不动");

        // 单条非法只丢那一条，其余照常可用。
        std::fs::write(
            &path,
            br#"{"version":1,"snippets":[{"name":"","prefix":"a","body":"x"},{"name":"ok","prefix":"p","body":"SELECT 1"},{"name":"dup","prefix":"P","body":"SELECT 2"},{"name":"builtin","prefix":"join-on","body":"SELECT 3"}]}"#,
        )
        .unwrap();
        let mixed = SnippetStore::new(&dir);
        assert_eq!(mixed.list(), vec![Snippet { name: "ok".into(), prefix: "p".into(), body: "SELECT 1".into() }]);
        assert!(mixed.backup_pending(), "有几条被丢掉：覆盖这份文件之前要先备份");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R4：单条字段类型不符（`name` 是数字、`body` 是数组、整条不是对象）只丢那一条，其余合法片段仍可用。
    #[test]
    fn an_entry_with_a_wrong_field_type_is_dropped_alone() {
        let dir = temp_dir("types");
        let path = dir.join(SNIPPETS_FILE);
        std::fs::write(
            &path,
            br#"{"version":1,"snippets":[
                {"name":7,"prefix":"num","body":"SELECT 1"},
                {"name":"ok","prefix":"p","body":"SELECT 2"},
                {"name":"arr","prefix":"q","body":["SELECT 3"]},
                "not-an-object",
                null,
                {"name":"second","prefix":"r","body":"SELECT 4"}
            ]}"#,
        )
        .unwrap();
        let store = SnippetStore::new(&dir);
        assert_eq!(
            store.list(),
            vec![
                Snippet { name: "ok".into(), prefix: "p".into(), body: "SELECT 2".into() },
                Snippet { name: "second".into(), prefix: "r".into(), body: "SELECT 4".into() },
            ],
            "类型不符的条目被丢掉，其余合法片段照常可用"
        );
        assert!(store.backup_pending(), "版本相符，但有条目被丢掉：覆盖前要先备份原文件");
        assert!(store.backup().is_none(), "还没覆盖，所以还没有备份");

        // 缺字段按空值处理（语义非法），与类型不符一样只丢那一条。
        std::fs::write(&path, br#"{"version":1,"snippets":[{"prefix":"a","body":"x"},{"name":"keep","prefix":"b","body":"SELECT 1"}]}"#).unwrap();
        let sparse = SnippetStore::new(&dir);
        assert_eq!(sparse.list(), vec![Snippet { name: "keep".into(), prefix: "b".into(), body: "SELECT 1".into() }]);

        // `snippets` 不是数组：整份文件读不懂，按空列表读并等备份。
        std::fs::write(&path, br#"{"version":1,"snippets":null}"#).unwrap();
        let nulled = SnippetStore::new(&dir);
        assert!(nulled.list().is_empty(), "snippets 不是数组时没有可用片段");
        assert!(nulled.backup_pending(), "覆盖前要先备份原文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R4：损坏或版本不符的原文件在第一次被覆盖之前另存一份备份，备份位置可查；
    /// 正常文件与不存在的文件不产生备份。
    #[test]
    fn an_unreadable_file_is_backed_up_before_the_first_overwrite() {
        let dir = temp_dir("backup");
        let path = dir.join(SNIPPETS_FILE);
        std::fs::write(&path, b"{ not json").unwrap();
        let store = SnippetStore::new(&dir);
        assert!(store.list().is_empty(), "坏文件按空列表读");
        assert!(store.backup_pending(), "读不懂的原文件等第一次保存时备份");
        assert!(store.backup().is_none(), "还没覆盖，所以还没有备份");
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json", "读盘不动原文件");

        store.upsert(None, "n", "p", "SELECT 1").unwrap();
        let backup = store.backup().expect("覆盖前已经另存备份");
        assert_eq!(std::fs::read(&backup).unwrap(), b"{ not json", "备份里是原文件内容");
        assert!(backup.starts_with(&dir), "备份与片段文件同目录：{}", backup.display());
        assert!(!store.backup_pending(), "备份已经留底");
        assert_eq!(store.list().len(), 1);

        // 再保存一次不再重复备份，备份也不被新内容冲掉。
        store.upsert(None, "m", "q", "SELECT 2").unwrap();
        assert_eq!(store.backup(), Some(backup.clone()));
        assert_eq!(std::fs::read(&backup).unwrap(), b"{ not json");

        // 重开：新文件正常可读，不产生备份。
        let reopened = SnippetStore::new(&dir);
        assert_eq!(reopened.list().len(), 2);
        assert!(!reopened.backup_pending());
        assert!(reopened.backup().is_none());

        // 版本不符同理：覆盖前先备份。
        std::fs::write(&path, br#"{"version":99,"snippets":[{"name":"n","prefix":"p","body":"SELECT 1"}]}"#).unwrap();
        let newer = SnippetStore::new(&dir);
        assert!(newer.list().is_empty());
        assert!(newer.backup_pending());
        newer.remove("n").expect_err("读成空列表，删除找不到");
        newer.upsert(None, "fresh", "f", "SELECT 3").unwrap();
        let version_backup = newer.backup().expect("版本不符的文件覆盖前也备份");
        assert!(std::fs::read_to_string(&version_backup).unwrap().contains("\"version\":99"));

        // 旧备份还在：新的备份另起名字，不会覆盖它。
        assert_ne!(version_backup, backup);
        assert_eq!(std::fs::read(&backup).unwrap(), b"{ not json", "旧备份没有被冲掉");

        // 删除找不到的片段：什么都不改，也不备份。
        std::fs::write(&path, b"{ still not json").unwrap();
        let missing = SnippetStore::new(&dir);
        assert!(missing.backup_pending());
        assert!(matches!(missing.remove("n"), Err(SnippetProblem::Missing(_))));
        assert!(missing.backup().is_none(), "没有覆盖就不备份");
        assert_eq!(std::fs::read(&path).unwrap(), b"{ still not json", "原文件不动");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R4：有条目被丢弃（类型不符或语义非法）的文件，第一次被覆盖之前也要先另存备份：
    /// 被丢掉的那几条只存在于原文件里，覆盖之后就没有了。保存与删除都算覆盖。
    #[test]
    fn a_file_with_dropped_entries_is_backed_up_before_the_first_overwrite() {
        let dir = temp_dir("dropped-backup");
        let path = dir.join(SNIPPETS_FILE);
        let original = br#"{"version":1,"snippets":[
            {"name":7,"prefix":"num","body":"SELECT 1"},
            {"name":"ok","prefix":"p","body":"SELECT 2"},
            {"name":"","prefix":"blank","body":"SELECT 3"}
        ]}"#;
        std::fs::write(&path, original).unwrap();
        let store = SnippetStore::new(&dir);
        assert_eq!(store.list().len(), 1, "合法的那条照常可用");
        assert!(store.backup_pending(), "有条目被丢弃：覆盖前要先备份原文件");
        assert!(store.backup().is_none(), "还没覆盖，所以还没有备份");
        assert_eq!(std::fs::read(&path).unwrap(), original, "读盘不动原文件");

        store.upsert(None, "fresh", "f", "SELECT 4").unwrap();
        let backup = store.backup().expect("覆盖前已经另存备份");
        assert_eq!(std::fs::read(&backup).unwrap(), original, "备份里是原文件内容，被丢掉的条目都还在");
        assert!(!store.backup_pending(), "备份已经留底");
        assert_eq!(store.list().len(), 2);

        // 再保存一次不再重复备份，旧备份不被新内容冲掉。
        store.upsert(None, "again", "g", "SELECT 5").unwrap();
        assert_eq!(store.backup(), Some(backup.clone()));
        assert_eq!(std::fs::read(&backup).unwrap(), original);

        // 删除也是覆盖：删掉剩下的那条之前同样先备份。
        let deleting = temp_dir("dropped-backup-delete");
        std::fs::write(deleting.join(SNIPPETS_FILE), original).unwrap();
        let store = SnippetStore::new(&deleting);
        assert!(store.backup_pending());
        store.remove("ok").unwrap();
        let backup = store.backup().expect("删除覆盖之前也先备份");
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        assert!(store.list().is_empty());
        let _ = std::fs::remove_dir_all(&deleting);

        // 没有条目被丢弃的正常文件：覆盖前不需要备份。
        let clean = temp_dir("no-dropped");
        let store = SnippetStore::new(&clean);
        store.upsert(None, "n", "p", "SELECT 1").unwrap();
        let reopened = SnippetStore::new(&clean);
        assert!(!reopened.backup_pending(), "正常文件不需要备份");
        reopened.upsert(None, "m", "q", "SELECT 2").unwrap();
        assert!(reopened.backup().is_none());
        let _ = std::fs::remove_dir_all(&clean);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R4：没有文件时第一次保存不产生备份；写盘失败时内存与数据目录都不变，也没有备份。
    #[test]
    fn a_missing_file_and_a_failed_write_leave_no_backup() {
        let dir = temp_dir("no-backup");
        let store = SnippetStore::new(&dir);
        assert!(store.list().is_empty());
        assert!(!store.backup_pending(), "文件不存在时没有可备份的原文件");
        store.upsert(None, "n", "p", "SELECT 1").unwrap();
        assert!(store.backup().is_none(), "正常保存不产生备份");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "数据目录里只有片段文件");
        let _ = std::fs::remove_dir_all(&dir);

        // 写盘失败：片段路径被一个同名目录占住，替换文件那一步过不去。
        let blocked = temp_dir("write-failure");
        std::fs::create_dir_all(blocked.join(SNIPPETS_FILE)).unwrap();
        let store = SnippetStore::new(&blocked);
        assert!(store.list().is_empty(), "读不到文件时按空列表");
        assert!(!store.backup_pending(), "没有可备份的原文件");
        let problem = store.upsert(None, "n", "p", "SELECT 1").expect_err("写盘失败");
        assert!(matches!(problem, SnippetProblem::Write(_)), "{problem:?}");
        assert!(store.list().is_empty(), "写盘失败时内存不变");
        assert_eq!(store.revision(), 0, "写盘失败不推进代次");
        assert!(store.backup().is_none(), "写盘失败不产生备份");
        assert_eq!(std::fs::read_dir(&blocked).unwrap().count(), 1, "数据目录里只有那个占位的目录，没有残留临时文件");
        let _ = std::fs::remove_dir_all(&blocked);
    }

    /// R4：多行正文逐字保留（含换行、行首缩进与结尾换行），编辑时按原样回显，重启后仍在。
    #[test]
    fn a_multi_line_body_is_kept_verbatim() {
        let dir = temp_dir("multi-line");
        let store = SnippetStore::new(&dir);
        let body = "SELECT id,\n       name\nFROM orders\nWHERE id = 1;\n";
        store.upsert(None, "多行", "ml", body).unwrap();
        assert_eq!(store.list()[0].body, body, "保存后正文逐字保留");

        // 编辑这条：换行与缩进都不动。
        store.upsert(Some("多行"), "多行", "ml", body).unwrap();
        assert_eq!(store.list()[0].body, body, "编辑后正文按原样回显");

        let reopened = SnippetStore::new(&dir);
        assert_eq!(reopened.list()[0].body, body, "重启后换行仍在");

        // 只有空白（哪怕有换行）的正文仍然被拒绝，原有片段不动。
        assert_eq!(store.upsert(None, "空白", "ws", "\n  \n\t"), Err(SnippetProblem::EmptyBody));
        assert_eq!(store.list().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_global_store_is_installed_once() {
        let first = temp_dir("global-first");
        let second = temp_dir("global-second");
        let installed = install_global(&first);
        assert!(std::ptr::eq(installed.as_ref(), global().expect("已安装").as_ref()), "重复安装以第一次为准");
        let again = install_global(&second);
        assert_eq!(again.path(), installed.path());
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
    }
}
