//! 用户自定义快捷键（R5）：只存「与出厂绑定不同的那几条」，单独存放在 `keybindings.json`，
//! 与 `app-state.json` 同目录。绑定是用户数据，不参与中英文翻译，也不含任何连接或行数据。
//! 读盘只在第一次访问时发生：文件不存在、损坏或版本不认识时按空覆盖层处理，原文件不动；
//! 单条非法（未知条目、只展示条目、组合键无法解析、与别的条目冲突）时只丢掉那一条。
//! 保存与恢复默认先写盘再改内存：写失败时内存与文件都不变，界面可以把原因显示出来并让用户重试。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};

use super::atomic::write_atomic;
use crate::app::keymap::{self, ChordProblem, Overrides};

pub const KEYBINDINGS_FILE: &str = "keybindings.json";
const KEYBINDINGS_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredFile {
    version: u32,
    /// macOS 上的覆盖：`条目 id → 组合键`。
    #[serde(default)]
    mac: std::collections::BTreeMap<String, String>,
    /// Windows / Linux 上的覆盖。
    #[serde(default)]
    other: std::collections::BTreeMap<String, String>,
}

/// 保存或恢复默认被拒绝的原因；界面按变体给出中英文说明，条目本身是用户数据不翻译。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeybindingProblem {
    /// 注册表里没有这个条目。
    Unknown(String),
    /// 这条只展示、不可重绑（由组件或输入框自己处理）。
    DisplayOnly(String),
    /// 组合键无法解析。
    Unparsable(String),
    /// 不含修饰键的普通字符键：会抢走文本输入。
    PlainKey(String),
    /// 与另一个可重绑命令的组合键相同。
    ConflictCommand(String),
    /// 与一个只展示条目的组合键相同。
    ConflictDisplay(String),
    /// 与输入框内建的按键相同。
    ConflictInput(String),
    /// 进程内没有绑定表（没有数据目录）；只出现在不经过应用启动的调用方。
    Unavailable,
    /// 写盘失败；内存与原文件都没有变。
    Write(String),
}

impl KeybindingProblem {
    /// 界面文案键；界面自己按 `i18n` 取中英文。
    pub fn label_key(&self) -> &'static str {
        match self {
            KeybindingProblem::Unknown(_) => "ui.settings.keyUnknown",
            KeybindingProblem::DisplayOnly(_) => "ui.settings.keyDisplayOnly",
            KeybindingProblem::Unparsable(_) => "ui.settings.keyUnparsable",
            KeybindingProblem::PlainKey(_) => "ui.settings.keyPlain",
            KeybindingProblem::ConflictCommand(_) => "ui.settings.keyConflictCommand",
            KeybindingProblem::ConflictDisplay(_) => "ui.settings.keyConflictDisplay",
            KeybindingProblem::ConflictInput(_) => "ui.settings.keyConflictInput",
            KeybindingProblem::Unavailable => "ui.settings.keyUnavailable",
            KeybindingProblem::Write(_) => "ui.settings.keyWriteFailed",
        }
    }

    /// 文案里 `{value}` 占位符要填的内容；没有占位符的变体为空串。
    /// 冲突类填的是对方条目的 id，界面按注册表把它换成条目名称。
    pub fn value(&self) -> &str {
        match self {
            KeybindingProblem::Unknown(id)
            | KeybindingProblem::DisplayOnly(id)
            | KeybindingProblem::ConflictCommand(id)
            | KeybindingProblem::ConflictDisplay(id) => id,
            KeybindingProblem::Unparsable(chord) | KeybindingProblem::PlainKey(chord) | KeybindingProblem::ConflictInput(chord) => chord,
            KeybindingProblem::Unavailable | KeybindingProblem::Write(_) => "",
        }
    }

    /// 冲突对象在注册表里的条目 id（界面按它取条目名称）；不是冲突时为 None。
    pub fn conflicting_id(&self) -> Option<&str> {
        match self {
            KeybindingProblem::ConflictCommand(id) | KeybindingProblem::ConflictDisplay(id) => Some(id),
            _ => None,
        }
    }

    /// 写盘失败的底层原因，原样显示给用户。
    pub fn detail(&self) -> &str {
        match self {
            KeybindingProblem::Write(detail) => detail,
            _ => "",
        }
    }
}

impl From<ChordProblem> for KeybindingProblem {
    fn from(problem: ChordProblem) -> Self {
        match problem {
            ChordProblem::Unknown(id) => KeybindingProblem::Unknown(id),
            ChordProblem::DisplayOnly(id) => KeybindingProblem::DisplayOnly(id),
            ChordProblem::Unparsable(chord) => KeybindingProblem::Unparsable(chord),
            ChordProblem::PlainKey(chord) => KeybindingProblem::PlainKey(chord),
            ChordProblem::Command(id) => KeybindingProblem::ConflictCommand(id),
            ChordProblem::Display(id) => KeybindingProblem::ConflictDisplay(id),
            ChordProblem::Input(key) => KeybindingProblem::ConflictInput(key),
        }
    }
}

#[derive(Debug, Default)]
struct Inner {
    loaded: bool,
    overrides: Arc<Overrides>,
    revision: u64,
}

/// 进程内共享的快捷键覆盖层。克隆的 `StateStore` 共用同一份。
#[derive(Debug)]
pub struct KeybindingStore {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl KeybindingStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self { path: data_dir.as_ref().join(KEYBINDINGS_FILE), inner: Mutex::new(Inner::default()) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 读文件填充内存（只读一次）。文件不存在、损坏或版本不认识时按空覆盖层处理，原文件不动。
    fn ensure_loaded(&self) {
        if self.lock().loaded {
            return;
        }
        let overrides = read_overrides(&self.path);
        let mut inner = self.lock();
        if !inner.loaded {
            inner.loaded = true;
            inner.overrides = Arc::new(overrides);
        }
    }

    /// 当前生效的覆盖层（进程内共享一份；注册表每次读它）。
    pub fn overrides(&self) -> Arc<Overrides> {
        self.ensure_loaded();
        Arc::clone(&self.lock().overrides)
    }

    /// 每次成功保存或恢复默认加一。
    pub fn revision(&self) -> u64 {
        self.ensure_loaded();
        self.lock().revision
    }

    /// 把一条命令改绑到当前平台的组合键；校验不通过或写盘失败时不改内存也不改文件。
    pub fn set(&self, id: &str, chord: &str) -> Result<(), KeybindingProblem> {
        self.set_for(id, chord, cfg!(target_os = "macos"))
    }

    /// 同 [`Self::set`]，指定平台。
    pub fn set_for(&self, id: &str, chord: &str, mac: bool) -> Result<(), KeybindingProblem> {
        self.ensure_loaded();
        let mut inner = self.lock();
        let normalized = keymap::validate_override(id, chord, mac, &inner.overrides)?;
        let mut next = (*inner.overrides).clone();
        // 写回出厂组合键等于没有覆盖：不留一条多余的记录。
        if keymap::is_factory_chord(id, &normalized, mac) {
            next.remove(id, mac);
        } else {
            next.set(id, &normalized, mac);
        }
        self.commit(&mut inner, next)
    }

    /// 单项恢复默认；本来就没有覆盖时不写盘。
    /// 恢复默认随时可用：出厂组合键若被另一条目的改绑占着，就撤销那条改绑（它回到自己的出厂组合键），
    /// 返回被撤销改绑的条目 id，界面据此提示。两条命令不会同键共存。
    pub fn reset(&self, id: &str) -> Result<Vec<String>, KeybindingProblem> {
        self.reset_for(id, cfg!(target_os = "macos"))
    }

    /// 同 [`Self::reset`]，指定平台。
    pub fn reset_for(&self, id: &str, mac: bool) -> Result<Vec<String>, KeybindingProblem> {
        self.ensure_loaded();
        let mut inner = self.lock();
        if keymap::shortcut(id).is_none() {
            return Err(KeybindingProblem::Unknown(id.to_owned()));
        }
        if inner.overrides.chord(id, mac).is_none() {
            return Ok(Vec::new());
        }
        let mut next = (*inner.overrides).clone();
        next.remove(id, mac);
        let factory = keymap::factory_keys(id, mac);
        let occupying: Vec<String> = next
            .table(mac)
            .iter()
            .filter(|(_, chord)| {
                let keys = keymap::keystrokes(chord, mac);
                !keys.is_empty() && keys.iter().any(|key| factory.contains(key))
            })
            .map(|(other, _)| other.clone())
            .collect();
        for other in &occupying {
            next.remove(other, mac);
        }
        self.commit(&mut inner, next)?;
        Ok(occupying)
    }

    /// 全部恢复默认：两个平台的覆盖都清空。
    pub fn reset_all(&self) -> Result<(), KeybindingProblem> {
        self.ensure_loaded();
        let mut inner = self.lock();
        if inner.overrides.is_empty() {
            return Ok(());
        }
        self.commit(&mut inner, Overrides::default())
    }

    fn commit(&self, inner: &mut Inner, next: Overrides) -> Result<(), KeybindingProblem> {
        write_overrides(&self.path, &next)?;
        inner.overrides = Arc::new(next);
        inner.revision = inner.revision.wrapping_add(1);
        Ok(())
    }
}

/// 读盘：版本不符或解析失败按空覆盖层处理；单条非法时只丢掉那一条，其余照常生效。
fn read_overrides(path: &Path) -> Overrides {
    let Ok(bytes) = std::fs::read(path) else {
        return Overrides::default();
    };
    let Ok(file) = serde_json::from_slice::<StoredFile>(&bytes) else {
        return Overrides::default();
    };
    if file.version != KEYBINDINGS_VERSION {
        return Overrides::default();
    }
    let mut kept = Overrides::default();
    for (mac, table) in [(true, file.mac), (false, file.other)] {
        for (id, chord) in table {
            // 逐条按已经留下的覆盖层校验：手改过的文件里互相冲突的两条只留先到的那条。
            let Ok(normalized) = keymap::validate_override(&id, &chord, mac, &kept) else { continue };
            if keymap::is_factory_chord(&id, &normalized, mac) {
                continue;
            }
            kept.set(&id, &normalized, mac);
        }
    }
    kept
}

fn write_overrides(path: &Path, overrides: &Overrides) -> Result<(), KeybindingProblem> {
    let file = StoredFile { version: KEYBINDINGS_VERSION, mac: overrides.mac.clone(), other: overrides.other.clone() };
    let mut bytes = serde_json::to_vec_pretty(&file).map_err(|err| KeybindingProblem::Write(err.to_string()))?;
    bytes.push(b'\n');
    write_atomic(path, &bytes).map_err(KeybindingProblem::Write)
}

static GLOBAL: OnceLock<Arc<KeybindingStore>> = OnceLock::new();

/// 安装进程内唯一的绑定表（`StateStore::new` 调用）；重复调用以第一次安装的目录为准。
/// 注册表不持有 `StateStore`，只从这里取覆盖层，所以内存里只有一份绑定表，
/// 不会出现「设置页存了一份、注册表读另一份」的分裂。生产只有一个数据目录；测试要独立目录时直接用 `KeybindingStore::new`。
pub fn install_global(data_dir: impl AsRef<Path>) -> Arc<KeybindingStore> {
    Arc::clone(GLOBAL.get_or_init(|| Arc::new(KeybindingStore::new(data_dir))))
}

/// 进程内绑定表；没有安装过（例如只跑纯逻辑测试）时为 `None`，注册表按出厂绑定处理。
pub fn global() -> Option<&'static Arc<KeybindingStore>> {
    GLOBAL.get()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rillsql-keybindings-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rebinding_survives_a_restart_and_reset_restores_the_factory_chord() {
        let dir = temp_dir("round-trip");
        let store = KeybindingStore::new(&dir);
        assert!(store.overrides().is_empty(), "没有文件时是空覆盖层");
        assert_eq!(store.revision(), 0);
        store.set_for("run-selection", "Mod+Alt+R", false).unwrap();
        assert_eq!(store.overrides().chord("run-selection", false), Some("Mod+Alt+R"));
        assert_eq!(store.overrides().chord("run-selection", true), None, "另一个平台不受影响");
        let reopened = KeybindingStore::new(&dir);
        assert_eq!(reopened.overrides().chord("run-selection", false), Some("Mod+Alt+R"), "重启后仍在");

        reopened.reset("run-selection").unwrap();
        assert!(reopened.overrides().is_empty());
        assert_eq!(reopened.revision(), 1, "恢复默认推进这一份表自己的代次");
        let after_reset = KeybindingStore::new(&dir);
        assert!(after_reset.overrides().is_empty(), "恢复默认也落了盘");

        // 写回出厂组合键等于没有覆盖，文件里不留多余记录。
        reopened.set_for("command-palette", "Mod+K", false).unwrap();
        assert!(reopened.overrides().is_empty());
        assert!(KeybindingStore::new(&dir).overrides().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejected_saves_do_not_touch_the_file_or_the_overlay() {
        let dir = temp_dir("reject");
        let store = KeybindingStore::new(&dir);
        store.set_for("run-selection", "Mod+Alt+R", false).unwrap();
        let before = std::fs::read(store.path()).unwrap();
        assert_eq!(store.set_for("run-selection", "Mod+K", false), Err(KeybindingProblem::ConflictCommand("command-palette".into())));
        assert_eq!(store.set_for("undo", "Mod+Alt+U", false), Err(KeybindingProblem::DisplayOnly("undo".into())));
        assert_eq!(store.set_for("nope", "Mod+Alt+U", false), Err(KeybindingProblem::Unknown("nope".into())));
        assert_eq!(store.set_for("run-current", "Mod+Alt+Nope", false), Err(KeybindingProblem::Unparsable("Mod+Alt+Nope".into())));
        assert_eq!(store.set_for("run-current", "k", false), Err(KeybindingProblem::PlainKey("K".into())));
        assert_eq!(store.set_for("run-current", "Backspace", false), Err(KeybindingProblem::ConflictInput("backspace".into())));
        assert_eq!(std::fs::read(store.path()).unwrap(), before, "被拒绝的保存不改文件");
        assert_eq!(store.overrides().chord("run-selection", false), Some("Mod+Alt+R"), "原有覆盖不受影响");
        assert_eq!(store.revision(), 1, "被拒绝的保存不推进代次");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_or_unknown_version_file_reads_as_empty_and_is_left_alone() {
        let dir = temp_dir("corrupt");
        let path = dir.join(KEYBINDINGS_FILE);
        std::fs::write(&path, b"{ not json").unwrap();
        let store = KeybindingStore::new(&dir);
        assert!(store.overrides().is_empty(), "坏文件按空覆盖层读");
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json", "读盘不改写原文件");

        std::fs::write(&path, br#"{"version":99,"mac":{},"other":{"run-selection":"Mod+Alt+R"}}"#).unwrap();
        let newer = KeybindingStore::new(&dir);
        assert!(newer.overrides().is_empty(), "版本不认识按空覆盖层读");
        assert!(std::fs::read_to_string(&path).unwrap().contains("\"version\":99"), "版本不符时原文件不动");

        // 单条非法只丢那一条；写回出厂组合键的条目也不算覆盖。
        std::fs::write(
            &path,
            br#"{"version":1,"mac":{},"other":{"run-selection":"Mod+Alt+R","run-current":"Mod+K","command-palette":"Mod+K","format":"Mod+Alt+Nope","undo":"Mod+Alt+U"}}"#,
        )
        .unwrap();
        let mixed = KeybindingStore::new(&dir);
        assert_eq!(mixed.overrides().chord("run-selection", false), Some("Mod+Alt+R"));
        assert_eq!(mixed.overrides().table(false).len(), 1, "其余四条各因冲突、无法解析、不可重绑或等于出厂值被丢掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R5：单项恢复默认随时可用——出厂组合键被另一条目的改绑占着时，撤销那条改绑并报告是哪一条。
    #[test]
    fn single_reset_revokes_another_entry_that_occupied_the_factory_chord() {
        let dir = temp_dir("revoke");
        let store = KeybindingStore::new(&dir);
        // 命令面板让出出厂键 K，快速打开随后占用 K（校验只比对当前覆盖层，此时 K 已空出来）。
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        store.set_for("quick-open", "Mod+K", false).unwrap();
        assert_eq!(store.overrides().table(false).len(), 2);
        let revoked = store.reset_for("command-palette", false).unwrap();
        assert_eq!(revoked, ["quick-open"], "占用同一组合键的改绑被撤销");
        assert!(store.overrides().is_empty(), "被撤销的那条回到自己的出厂组合键");
        assert!(KeybindingStore::new(&dir).overrides().is_empty(), "撤销也落了盘");

        // 没有冲突时不撤销任何东西。
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        assert!(store.reset_for("command-palette", false).unwrap().is_empty());

        // 两个平台各自独立。
        store.set_for("command-palette", "Mod+Alt+K", true).unwrap();
        store.set_for("quick-open", "Mod+K", true).unwrap();
        assert_eq!(store.reset_for("command-palette", true).unwrap(), ["quick-open"]);
        assert!(store.overrides().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_all_clears_both_platforms_and_the_global_store_is_installed_once() {
        let dir = temp_dir("reset-all");
        let store = KeybindingStore::new(&dir);
        store.set_for("run-selection", "Mod+Alt+R", false).unwrap();
        store.set_for("run-selection", "Mod+Alt+E", true).unwrap();
        assert_eq!(store.overrides().table(true).len(), 1);
        store.reset_all().unwrap();
        assert!(store.overrides().is_empty());
        let reopened = KeybindingStore::new(&dir);
        assert!(reopened.overrides().is_empty(), "全部恢复默认也落了盘");

        let first = temp_dir("global-first");
        let second = temp_dir("global-second");
        let installed = install_global(&first);
        assert!(std::ptr::eq(installed.as_ref(), global().expect("已安装").as_ref()), "重复安装以第一次为准");
        assert_eq!(install_global(&second).path(), installed.path());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
    }
}
