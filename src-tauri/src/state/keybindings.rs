//! 用户自定义快捷键（R5）：只存「与出厂绑定不同的那几条」，单独存放在 `keybindings.json`，
//! 与 `app-state.json` 同目录。绑定是用户数据，不参与中英文翻译，也不含任何连接或行数据。
//! 读盘只在第一次访问时发生：文件不存在、损坏或版本不认识时按空覆盖层处理，原文件不动；
//! 单条非法（未知条目、只展示条目、组合键无法解析、文件里两条写着同一个按键）时只丢掉那一条。
//! 与出厂键相同不算非法：改绑是用户先定下的，后来才用上这个键的命令让出来（见 `keymap::chord_with`）。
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
    /// 测试用：之后的保存与恢复只改内存、不写盘。
    memory_only: bool,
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
        // 写回出厂组合键等于没有覆盖：不留一条多余的记录（`layer_after` 与校验用的是同一份算法）。
        let next = keymap::layer_after(id, &normalized, mac, &inner.overrides);
        self.commit(&mut inner, next)
    }

    /// 单项恢复默认；本来就没有覆盖时不写盘。恢复默认随时可用，不受当前是否有冲突影响。
    /// 这条命令的出厂组合键若已被别的命令的改绑占用，就撤销占用方的改绑（它回到自己的出厂组合键）；
    /// 占用方回到出厂组合键后若又被第三条命令的改绑占着，就继续撤销那条，直到这一层不再有两条条目注册同一个按键。
    /// 返回被撤销改绑的条目 id（按撤销顺序），界面据此列出是哪几条命令的改绑被撤销。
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
        // 没有改绑、出厂键却被别的改绑占着时也要恢复：用户点的就是这一条。
        if inner.overrides.chord(id, mac).is_none() && keymap::collision(id, mac, &inner.overrides).is_none() {
            return Ok(Vec::new());
        }
        let mut next = (*inner.overrides).clone();
        next.remove(id, mac);
        let revoked = revoke_occupants(id, &mut next, mac);
        self.commit(&mut inner, next)?;
        Ok(revoked)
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
        if !inner.memory_only {
            write_overrides(&self.path, &next)?;
        }
        inner.overrides = Arc::new(next);
        inner.revision = inner.revision.wrapping_add(1);
        Ok(())
    }

    /// 测试用：换成只改内存的绑定表（之后的保存与恢复不写盘、不依赖数据目录），
    /// 并把内存里的覆盖层换成给定的一份。返回的守卫在离开作用域（含 panic 展开）时恢复原状，
    /// 用例中途失败也不会在进程内的绑定表里留下覆盖层。
    #[cfg(test)]
    pub fn use_memory_only(&self, overrides: Overrides) -> MemoryOnlyGuard<'_> {
        self.ensure_loaded();
        let mut inner = self.lock();
        let previous = (Arc::clone(&inner.overrides), inner.memory_only);
        inner.overrides = Arc::new(overrides);
        inner.memory_only = true;
        MemoryOnlyGuard { store: self, previous }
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
        let mut seen = std::collections::BTreeSet::new();
        for (id, chord) in table {
            let Ok(normalized) = keymap::stored_override(&id, &chord, mac) else { continue };
            // 只和文件里别的条目比：手改过的文件里写着同一个按键的两条只留先到的那条。
            let keys = keymap::canonical_keys(&normalized, mac);
            if keys.iter().any(|key| seen.contains(key)) {
                continue;
            }
            seen.extend(keys);
            if keymap::is_factory_chord(&id, &normalized, mac) {
                continue;
            }
            kept.set(&id, &normalized, mac);
        }
    }
    kept
}

/// `id` 回到出厂组合键：撤销占着它的改绑，被撤销的那条回到出厂键后再看它的，一路撤到头。
/// 只沿着这条链走：别处让位给改绑的命令与这次恢复无关，那些改绑不动。
/// 每一步都撤掉一条覆盖，所以一定终止（出厂层本身没有冲突）。
fn revoke_occupants(id: &str, layer: &mut Overrides, mac: bool) -> Vec<String> {
    let mut revoked = Vec::new();
    let mut restored = vec![id.to_owned()];
    while let Some(current) = restored.pop() {
        while let Some(ChordProblem::Command(occupant)) = keymap::collision(&current, mac, layer) {
            if layer.chord(&occupant, mac).is_none() {
                break;
            }
            layer.remove(&occupant, mac);
            revoked.push(occupant.clone());
            restored.push(occupant);
        }
    }
    revoked
}

fn write_overrides(path: &Path, overrides: &Overrides) -> Result<(), KeybindingProblem> {
    let file = StoredFile { version: KEYBINDINGS_VERSION, mac: overrides.mac.clone(), other: overrides.other.clone() };
    let mut bytes = serde_json::to_vec_pretty(&file).map_err(|err| KeybindingProblem::Write(err.to_string()))?;
    bytes.push(b'\n');
    write_atomic(path, &bytes).map_err(KeybindingProblem::Write)
}

/// [`KeybindingStore::use_memory_only`] 的守卫：离开作用域时把覆盖层与「只改内存」开关恢复原状。
#[cfg(test)]
pub struct MemoryOnlyGuard<'a> {
    store: &'a KeybindingStore,
    previous: (Arc<Overrides>, bool),
}

#[cfg(test)]
impl Drop for MemoryOnlyGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.store.lock();
        inner.overrides = Arc::clone(&self.previous.0);
        inner.memory_only = self.previous.1;
    }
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

        // 这条覆盖写在非当前平台的表里（上一行用 mac=false 写入），恢复默认要按同一平台取，才能清掉它。
        reopened.reset_for("run-selection", false).unwrap();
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

    /// R5：单项恢复默认——出厂组合键空着时照常恢复；被另一条命令的改绑占用时拒绝并说明是哪一条，
    /// 两条覆盖都不变；占用方恢复默认之后再恢复这一条就能成功。
    #[test]
    fn single_reset_always_restores_and_revokes_the_occupying_rebinds() {
        let dir = temp_dir("restore");
        let store = KeybindingStore::new(&dir);
        // 出厂组合键空着：照常恢复，没有撤销任何改绑。
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        assert!(store.reset_for("command-palette", false).unwrap().is_empty());
        assert!(store.overrides().is_empty());

        // 命令面板让出出厂键 K，快速打开随后占用 K；恢复命令面板随时可用：
        // 它回到出厂键 K，快速打开的改绑被撤销、回到自己的出厂组合键。
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        store.set_for("quick-open", "Mod+K", false).unwrap();
        let revoked = store.reset_for("command-palette", false).expect("恢复默认随时可用");
        assert_eq!(revoked, ["quick-open"], "占用方被撤销并报告");
        assert!(store.overrides().is_empty(), "两条都回到各自的出厂组合键");
        assert_eq!(keymap::layer_collision(false, &store.overrides()), None, "恢复之后没有两条条目同键");
        assert!(KeybindingStore::new(&dir).overrides().is_empty(), "恢复结果落了盘");

        // 级联：命令面板让出 K，快速打开占用 K；快速打开的出厂键 P 又被「新建查询」占用。
        // 恢复命令面板要撤销快速打开的改绑，快速打开回到 P 时又要撤销新建查询的改绑。
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        store.set_for("quick-open", "Mod+K", false).unwrap();
        store.set_for("new-query", "Mod+P", false).unwrap();
        let revoked = store.reset_for("command-palette", false).expect("恢复默认随时可用");
        assert_eq!(revoked, ["quick-open", "new-query"], "逐层撤销占用方");
        assert!(store.overrides().is_empty(), "三条都回到各自的出厂组合键");
        assert_eq!(keymap::layer_collision(false, &store.overrides()), None, "级联之后没有两条条目同键");

        // 改绑表单仍然拒绝同键：写回被占用的出厂组合键是改绑，不是恢复。
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        store.set_for("quick-open", "Mod+K", false).unwrap();
        let before = std::fs::read(store.path()).unwrap();
        let problem = store.set_for("command-palette", "Mod+K", false).expect_err("改绑表单拒绝同键");
        assert_eq!(problem, KeybindingProblem::ConflictCommand("quick-open".into()));
        assert_eq!(std::fs::read(store.path()).unwrap(), before, "被拒绝的保存不改文件");

        // 全部恢复默认：清空整张覆盖层。
        store.reset_all().unwrap();
        assert!(store.overrides().is_empty());
        assert_eq!(keymap::layer_collision(false, &store.overrides()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R5：把组合键写回出厂值（改绑表单里的保存）与单项恢复默认走同一判定——
    /// 出厂组合键空着时写回成功并移除覆盖；被另一条命令的改绑占用时拒绝，两条覆盖与文件都不变。
    #[test]
    fn saving_the_factory_chord_back_is_rejected_when_another_command_occupies_it() {
        let dir = temp_dir("factory-save");
        let store = KeybindingStore::new(&dir);
        // 出厂组合键空着：写回出厂值成功，覆盖被移除。
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        store.set_for("command-palette", "Mod+K", false).unwrap();
        assert!(store.overrides().is_empty(), "写回出厂组合键会移除覆盖");

        // 命令面板让出 Mod+K，快速打开占用 Mod+K，再把命令面板写回 Mod+K。
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        store.set_for("quick-open", "Mod+K", false).unwrap();
        let before = std::fs::read(store.path()).unwrap();
        let problem = store.set_for("command-palette", "Mod+K", false).expect_err("出厂组合键已被占用");
        assert_eq!(problem, KeybindingProblem::ConflictCommand("quick-open".into()));
        assert_eq!(store.overrides().chord("command-palette", false), Some("Mod+Alt+K"), "被拒绝的保存不改这一条");
        assert_eq!(store.overrides().chord("quick-open", false), Some("Mod+K"), "被拒绝的保存也不动占用方");
        assert_eq!(std::fs::read(store.path()).unwrap(), before, "被拒绝的保存不改文件");

        // 占用方恢复默认之后，写回出厂值成功。
        assert!(store.reset_for("quick-open", false).unwrap().is_empty());
        store.set_for("command-palette", "Mod+K", false).unwrap();
        assert!(store.overrides().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// R5：多按法写回（`Mod+K / Mod+Alt+K`）与读盘都受同一个不变式约束。
    #[test]
    fn multi_stroke_write_back_and_the_load_path_reject_a_colliding_entry() {
        let dir = temp_dir("multi-stroke");
        let store = KeybindingStore::new(&dir);
        // 没有别的条目占着这两个按键：多按法可以保存。
        store.set_for("command-palette", "Mod+K / Mod+Alt+K", false).unwrap();
        assert_eq!(store.overrides().chord("command-palette", false), Some("Mod+K / Mod+Alt+K"));
        assert!(store.reset_for("command-palette", false).unwrap().is_empty(), "没有占用方时什么都不撤销");

        // 审查方场景：命令面板让出 Mod+K，快速打开占用 Mod+K，再写多按法——拒绝，两条覆盖与文件都不变。
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        store.set_for("quick-open", "Mod+K", false).unwrap();
        let before = std::fs::read(store.path()).unwrap();
        let problem = store.set_for("command-palette", "Mod+K / Mod+Alt+K", false).expect_err("多按法写回与别的条目同键");
        assert_eq!(problem, KeybindingProblem::ConflictCommand("quick-open".into()));
        assert_eq!(store.overrides().chord("command-palette", false), Some("Mod+Alt+K"));
        assert_eq!(store.overrides().chord("quick-open", false), Some("Mod+K"));
        assert_eq!(std::fs::read(store.path()).unwrap(), before, "被拒绝的保存不改文件");

        // 读盘：手写的文件里两条同键，只保留先到的那条。
        let path = dir.join(KEYBINDINGS_FILE);
        std::fs::write(&path, br#"{"version":1,"mac":{},"other":{"command-palette":"Mod+K / Mod+Alt+K","quick-open":"Mod+K"}}"#).unwrap();
        let loaded = KeybindingStore::new(&dir);
        let table = loaded.overrides();
        let kept: Vec<&str> = table.table(false).keys().map(String::as_str).collect();
        assert_eq!(kept, ["command-palette"], "同键的两条只留一条");
        assert_eq!(keymap::collision("command-palette", false, &table), None, "保留下来的那条不与别的条目同键");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 与 `id` 的绑定在给定覆盖层下真正占着的按键。
    fn bound(id: &str, mac: bool, overrides: &Overrides) -> Vec<String> {
        keymap::pairs_of_with(keymap::shortcut(id).unwrap(), mac, Some(overrides)).into_iter().map(|(key, _)| key).collect()
    }

    /// v0.14.0 写下的文件：那时没有分屏命令，`Mod+\` 与 `Shift+F6` 都可以改绑。
    /// 升级后读取、再保存别的命令、重启，两个平台的改绑都在；新命令让出出厂键，不和它们抢。
    #[test]
    fn rebinds_saved_before_the_split_commands_survive_the_upgrade() {
        let dir = temp_dir("v0-14-0");
        let old = r#"{
  "version": 1,
  "mac": {
    "format": "Shift+F6",
    "run-current": "Mod+\\"
  },
  "other": {
    "explain": "Mod+Alt+9",
    "format": "Shift+F6",
    "run-current": "Mod+\\"
  }
}
"#;
        let path = dir.join(KEYBINDINGS_FILE);
        std::fs::write(&path, old).unwrap();
        let store = KeybindingStore::new(&dir);
        let check = |store: &KeybindingStore, when: &str| {
            let layer = store.overrides();
            for mac in [true, false] {
                let modifier = if mac { "cmd" } else { "ctrl" };
                assert_eq!(layer.chord("run-current", mac), Some("Mod+\\"), "{when} mac={mac}");
                assert_eq!(layer.chord("format", mac), Some("Shift+F6"), "{when} mac={mac}");
                assert!(bound("run-current", mac, &layer).iter().any(|key| key.ends_with('\\')), "{when}: {modifier}-\\ 仍是执行当前语句");
                assert!(bound("format", mac, &layer).iter().any(|key| key == "shift-f6"), "{when} mac={mac}");
                for id in ["split-move-tab", "split-focus-other"] {
                    assert_eq!(keymap::chord_with(keymap::shortcut(id).unwrap(), mac, Some(&layer)), "", "{when}: {id} 让出出厂键 mac={mac}");
                    assert!(bound(id, mac, &layer).is_empty(), "{when}: {id} 不注册绑定 mac={mac}");
                }
            }
            assert_eq!(layer.chord("explain", false), Some("Mod+Alt+9"), "{when}");
        };
        check(&store, "升级后");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old, "读取不改写用户的文件");

        store.set_for("quick-open", "Mod+Alt+8", false).unwrap();
        check(&store, "再保存一条以后");
        let reopened = KeybindingStore::new(&dir);
        check(&reopened, "重启以后");
        assert_eq!(reopened.overrides().chord("quick-open", false), Some("Mod+Alt+8"));

        // 恢复不相干的命令时，也不顺手撤销用户的改绑。
        assert!(reopened.reset_for("quick-open", false).unwrap().is_empty());
        check(&reopened, "恢复别的命令以后");
        // 用户明确要恢复让出了键的那条：占用方的改绑撤销并报告，与别的命令一样。
        assert_eq!(reopened.reset_for("split-focus-other", true).unwrap(), ["format"]);
        assert_eq!(keymap::chord_with(keymap::shortcut("split-focus-other").unwrap(), true, Some(&reopened.overrides())), "Shift+F6");
        assert_eq!(reopened.overrides().chord("run-current", true), Some("Mod+\\"), "不相干的改绑不动");
        // 用户让出这个键以后，新命令自动拿回出厂键。
        reopened.reset_for("run-current", false).unwrap();
        let layer = reopened.overrides();
        assert_eq!(keymap::chord_with(keymap::shortcut("split-move-tab").unwrap(), false, Some(&layer)), "Mod+\\");
        assert_eq!(bound("split-move-tab", false, &layer).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 今后再加出厂键也一样：任何一条命令的出厂键若是用户早就改绑走的，用户的改绑都留着。
    #[test]
    fn any_factory_chord_gives_way_to_an_existing_rebind() {
        let mut checked = 0;
        for newcomer in keymap::SHORTCUTS {
            for mac in [true, false] {
                let chord = newcomer.factory_chord_for(mac);
                // 当时就不允许改绑的按键（普通字符、输入框内建、按不出来的写法）不会出现在旧文件里。
                let keys = keymap::keystrokes(chord, mac);
                if keys.is_empty() || keys.iter().any(|key| !key.contains('-') && !key.starts_with('f') || keymap::INPUT_KEYS.contains(&key.as_str())) {
                    continue;
                }
                let dir = temp_dir("newcomer");
                let owner = if newcomer.id == "toggle-results" { "quick-open" } else { "toggle-results" };
                let table = serde_json::json!({ owner: chord });
                let empty = serde_json::json!({});
                let (on_mac, elsewhere) = if mac { (&table, &empty) } else { (&empty, &table) };
                std::fs::write(dir.join(KEYBINDINGS_FILE), serde_json::json!({ "version": 1, "mac": on_mac, "other": elsewhere }).to_string()).unwrap();
                let what = format!("{} 的 {chord} mac={mac}", newcomer.id);
                let store = KeybindingStore::new(&dir);
                store.set_for("show-error-details", "Mod+Alt+7", mac).unwrap();
                let layer = KeybindingStore::new(&dir).overrides();
                let kept = layer.chord(owner, mac).unwrap_or_else(|| panic!("{what}: 改绑丢了"));
                assert_eq!(keymap::keystrokes(kept, mac), keys, "{what}");
                let mine = bound(owner, mac, &layer);
                assert!(!mine.is_empty(), "{what}");
                for other in keymap::SHORTCUTS.iter().filter(|other| other.id != owner) {
                    let theirs = bound(other.id, mac, &layer);
                    assert!(!theirs.iter().any(|key| mine.contains(key)), "{what}: {} 还占着同一个键", other.id);
                }
                checked += 1;
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
        assert!(checked > 40, "真的核对了大多数条目：{checked}");
    }

    /// 两条改绑互换位置写进文件：读取不看先后，两条都留下。
    #[test]
    fn a_key_handed_over_between_two_rebinds_is_read_in_any_order() {
        let dir = temp_dir("handover");
        let store = KeybindingStore::new(&dir);
        store.set_for("command-palette", "Mod+Alt+K", false).unwrap();
        // `autocomplete` 排在 `command-palette` 之前读到，占的却是后者让出来的键。
        store.set_for("autocomplete", "Mod+K", false).unwrap();
        let layer = KeybindingStore::new(&dir).overrides();
        assert_eq!(layer.chord("autocomplete", false), Some("Mod+K"));
        assert_eq!(layer.chord("command-palette", false), Some("Mod+Alt+K"));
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
