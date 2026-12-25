//! 快捷键注册表（ADR-4 / R6）：全局按键绑定、命令面板与菜单里的组合键、快捷键面板的数据都从这一张表生成，
//! 不再分别维护。表里没有绑定函数的项由组件自己处理（表格、对象树）或由输入框内建（撤销、查找），只用于展示。
//!
//! 组合键用平台无关的记法：`Mod+` 在 macOS 是 ⌘、其它平台是 Ctrl；`Control+` 在任何平台都是真正的 Control 键。
//! 多个按法用 ` / ` 分隔。
//!
//! R5：用户可以把 `bind` 非空的条目改绑到别的组合键。覆盖层（`keybindings.json`）由 `state::keybindings` 持有，
//! 这里每次读表都取当前覆盖层；运行时用 [`apply`] 只注册本轮变化的绑定：
//! 新增的生效绑定照常注册，不再生效的旧绑定用「同一按键、同一上下文谓词的空动作」遮蔽，
//! 不用 `clear_key_bindings`（那会把输入框内建绑定一起清掉），也不用 `Unbind` 标记
//! （它不比较上下文，会让同键同动作的出厂绑定在更深的上下文里永久失效，恢复默认就回不来）。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use gpui_kit::component::input;
use gpui_kit::{KeyBinding, Unbind};

gpui_kit::actions!(rillsql_keymap, [Suppressed, ShowErrorDetails]);

use super::{
    CloseTab, CommandPalette, CommitEdit, Dismiss, ExecuteCurrent, ExecuteQuery, ExecuteScript, ExplainSql, FocusExplorerSearch, FormatSql, NewQuery,
    NextTab, OpenFile, OpenSettings, PrevTab, QuickOpen, RequestCancel, RevealActiveTab, SelectTab1, SelectTab2, SelectTab3, SelectTab4, SelectTab5, SelectTab6,
    SelectTab7, SelectTab8, SelectTab9, ShowAutocomplete, ShowHelp, SwitchPaneFocus, MoveTabToOtherSide, FocusOtherSide, ToggleBlockComment, ToggleComment, ToggleResults, ToggleSidebar,
};

/// 由组合键的一个按法（gpui 记法，如 `cmd-shift-f`）生成绑定；第二个参数是“是否按 macOS 生成”。
/// 返回 `None` 表示这个平台上不由应用绑定（例如由输入框内建）。
pub type BindFn = fn(&'static str, bool) -> Option<KeyBinding>;

/// 查询编辑器的按键上下文。
pub const EDITOR_CONTEXT: &str = "Input && mode == editor";

/// 快捷键面板的分组（顺序即面板左侧导航顺序），文案键为 `ui.help.<group>`。
pub const GROUPS: [&str; 6] = ["global", "editor", "table", "structure", "explorer", "keyspace"];

pub struct Shortcut {
    pub id: &'static str,
    pub group: &'static str,
    pub label_key: &'static str,
    /// macOS 上的组合键。
    pub mac: &'static str,
    /// Windows / Linux 上的组合键。
    pub other: &'static str,
    /// 这条快捷键执行的命令；命令面板与菜单按它显示组合键。
    pub command: Option<&'static str>,
    /// 由本表注册的按键绑定。
    pub bind: &'static [BindFn],
    /// 改绑之后生成绑定用的函数：默认与 `bind` 相同；绑定与平台或固定按键绑在一起的条目
    /// （重做、替换、块注释的固定别名）单独给一组通用的，保证改到任何组合键都能产生绑定。
    pub rebind: &'static [BindFn],
}

impl Shortcut {
    const fn new(id: &'static str, group: &'static str, chord: &'static str, label_key: &'static str) -> Self {
        Self { id, group, label_key, mac: chord, other: chord, command: None, bind: &[], rebind: &[] }
    }

    /// 两个平台按法不同。
    const fn split(mut self, mac: &'static str, other: &'static str) -> Self {
        self.mac = mac;
        self.other = other;
        self
    }

    const fn command(mut self, command: &'static str) -> Self {
        self.command = Some(command);
        self
    }

    const fn binds(mut self, bind: &'static [BindFn]) -> Self {
        self.bind = bind;
        self.rebind = bind;
        self
    }

    /// 改绑之后用这组函数生成绑定（见 [`Shortcut::rebind`]）。
    const fn rebinds(mut self, rebind: &'static [BindFn]) -> Self {
        self.rebind = rebind;
        self
    }

    /// 指定平台的出厂组合键（不受用户覆盖层影响）。
    pub fn factory_chord_for(&self, mac: bool) -> &'static str {
        if mac { self.mac } else { self.other }
    }

    /// 指定平台上当前生效的组合键：用户改绑过就是新组合键，否则是出厂组合键。
    pub fn chord_for(&self, mac: bool) -> &'static str {
        chord_with(self, mac, global_overrides().as_deref())
    }

    /// 当前平台的组合键（平台无关记法）。
    pub fn chord(&self) -> &'static str {
        self.chord_for(cfg!(target_os = "macos"))
    }

    /// 这条快捷键能否改绑：只有由本表注册按键绑定的条目可以。
    pub fn rebindable(&self) -> bool {
        !self.bind.is_empty()
    }
}

/// 用户的快捷键覆盖层（R5）：两个平台各一张 `条目 id → 组合键` 表，只记录与出厂绑定不同的条目。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    pub mac: BTreeMap<String, String>,
    pub other: BTreeMap<String, String>,
}

impl Overrides {
    pub fn table(&self, mac: bool) -> &BTreeMap<String, String> {
        if mac { &self.mac } else { &self.other }
    }

    fn table_mut(&mut self, mac: bool) -> &mut BTreeMap<String, String> {
        if mac { &mut self.mac } else { &mut self.other }
    }

    pub fn chord(&self, id: &str, mac: bool) -> Option<&str> {
        self.table(mac).get(id).map(String::as_str)
    }

    pub fn set(&mut self, id: &str, chord: &str, mac: bool) {
        self.table_mut(mac).insert(id.to_owned(), chord.to_owned());
    }

    pub fn remove(&mut self, id: &str, mac: bool) {
        self.table_mut(mac).remove(id);
    }

    pub fn is_empty(&self) -> bool {
        self.mac.is_empty() && self.other.is_empty()
    }
}

/// 进程内的覆盖层；应用启动时由 `StateStore::new` 安装，纯逻辑测试里为 None（按出厂绑定）。
pub fn global_overrides() -> Option<std::sync::Arc<Overrides>> {
    crate::state::keybindings::global().map(|store| store.overrides())
}

/// 一条快捷键在指定平台、给定覆盖层下的生效组合键。覆盖的组合键做成 `&'static str`（去重后常驻），
/// 这样命令面板、菜单与面板这些读点不用跟着改返回类型。
///
/// 出厂键已经是别的命令的改绑时让出来：用户先改绑、应用后来才给新命令加上同一个出厂键也一样。
/// 让完一个按法都不剩就是空串，表示现在没有绑定。
pub fn chord_with(shortcut: &Shortcut, mac: bool, overrides: Option<&Overrides>) -> &'static str {
    let factory = shortcut.factory_chord_for(mac);
    let Some(overrides) = overrides else { return factory };
    if let Some(chord) = overrides.chord(shortcut.id, mac) {
        return intern(chord.to_owned());
    }
    let claimed = claimed_keys(shortcut.id, mac, overrides);
    let taken = |variant: &str| keystrokes(variant, mac).iter().any(|key| claimed.contains(&canonical_key(key)));
    if claimed.is_empty() || !factory.split(" / ").any(taken) {
        return factory;
    }
    intern(factory.split(" / ").filter(|variant| !taken(variant)).collect::<Vec<_>>().join(" / "))
}

/// 除 `id` 以外，各条改绑占着的按键。
fn claimed_keys(id: &str, mac: bool, overrides: &Overrides) -> BTreeSet<String> {
    overrides
        .table(mac)
        .iter()
        .filter(|(owner, _)| owner.as_str() != id)
        .filter_map(|(owner, chord)| Some((shortcut(owner)?, chord)))
        .flat_map(|(owner, chord)| {
            let bound = binding_pairs_with(owner, chord, mac, true).into_iter().map(|(key, _)| key);
            bound.chain(keystrokes(chord, mac).iter().map(|key| canonical_key(key))).collect::<Vec<_>>()
        })
        .collect()
}

/// 出厂键被改绑占走、现在一个绑定都没有的命令：返回占着它的那一条。
pub fn yielded_to(shortcut: &Shortcut, mac: bool, overrides: Option<&Overrides>) -> Option<&'static Shortcut> {
    let overrides = overrides?;
    if overrides.chord(shortcut.id, mac).is_some() || shortcut.factory_chord_for(mac).is_empty() || !chord_with(shortcut, mac, Some(overrides)).is_empty() {
        return None;
    }
    let factory: Vec<String> = keystrokes(shortcut.factory_chord_for(mac), mac).iter().map(|key| canonical_key(key)).collect();
    overrides.table(mac).iter().find_map(|(owner, chord)| {
        let holds = keystrokes(chord, mac).iter().any(|key| factory.contains(&canonical_key(key)));
        if holds { self::shortcut(owner) } else { None }
    })
}

/// 只展示条目不可重绑的原因文案键：按键由组件或输入框自己处理，改绑会抢走它们。
pub fn display_only_reason(shortcut: &Shortcut) -> &'static str {
    match shortcut.group {
        "editor" => "ui.settings.keyOnlyInput",
        "table" => "ui.settings.keyOnlyTable",
        "structure" => "ui.settings.keyOnlyStructure",
        "explorer" => "ui.settings.keyOnlyExplorer",
        "keyspace" => "ui.settings.keyOnlyKeyspace",
        _ => "ui.settings.keyOnlyShell",
    }
}

/// 归一后的组合键与条目的出厂组合键是不是同一组按键（`Ctrl+` 与 `Control+` 是同一种写法）。
pub fn is_factory_chord(id: &str, chord: &str, mac: bool) -> bool {
    let Some(shortcut) = shortcut(id) else {
        return false;
    };
    let factory = keystrokes(shortcut.factory_chord_for(mac), mac);
    let given = keystrokes(chord, mac);
    !given.is_empty() && factory.len() == given.len() && given.iter().all(|key| factory.contains(key))
}

/// 不带上下文的全局绑定。
macro_rules! global {
    ($action:expr) => {
        |key: &'static str, _: bool| Some(KeyBinding::new(key, $action, None))
    };
}

pub const SHORTCUTS: &[Shortcut] = &[
    Shortcut::new("command-palette", "global", "Mod+K", "shell.shortcuts.commandPalette").command("command-palette").binds(&[global!(CommandPalette)]),
    Shortcut::new("quick-open", "global", "Mod+P", "shell.shortcuts.quickOpen").command("quick-open").binds(&[global!(QuickOpen)]),
    Shortcut::new("new-query", "global", "Mod+T", "shell.shortcuts.newQuery").command("new-query").binds(&[global!(NewQuery)]),
    Shortcut::new("open-file", "global", "Mod+O", "shell.shortcuts.openFile").command("open-file").binds(&[global!(OpenFile)]),
    Shortcut::new("close-tab", "global", "Mod+W", "shell.shortcuts.closeTab").command("close-tab").binds(&[global!(CloseTab)]),
    Shortcut::new("toggle-sidebar", "global", "Mod+B", "shell.shortcuts.toggleSidebar").command("sidebar").binds(&[global!(ToggleSidebar)]),
    Shortcut::new("next-tab", "global", "Control+Tab", "shell.shortcuts.nextTab").command("next-tab").binds(&[global!(NextTab)]),
    Shortcut::new("prev-tab", "global", "Control+Shift+Tab", "shell.shortcuts.prevTab").command("prev-tab").binds(&[global!(PrevTab)]),
    Shortcut::new("nth-tab", "global", "Alt+1…9", "shell.shortcuts.nthTab"),
    // 分屏：把当前标签放到另一侧（没有分屏时就此分开），以及把键盘切到另一侧。F6 已用于编辑器与结果区。
    Shortcut::new("split-move-tab", "global", "Mod+\\", "shell.command.splitMoveTab").command("split-move-tab").binds(&[global!(MoveTabToOtherSide)]),
    Shortcut::new("split-focus-other", "global", "Shift+F6", "shell.command.splitFocusOther").command("split-focus-other").binds(&[global!(FocusOtherSide)]),
    Shortcut::new("open-settings", "global", "Mod+,", "shell.shortcuts.openSettings").command("settings").binds(&[global!(OpenSettings)]),
    // 文本框和编辑器里 ? 是要输入的字符，只在它们以外打开帮助。
    Shortcut::new("shortcut-help", "global", "?", "shell.shortcuts.shortcutHelp")
        .command("help")
        .binds(&[|key, _| Some(KeyBinding::new(key, ShowHelp, Some("Workbench && !Input")))]),
    Shortcut::new("dismiss-overlay", "global", "Esc", "shell.shortcuts.dismissOverlay").binds(&[|key, _| Some(KeyBinding::new(key, Dismiss, Some("Palette")))]),
    Shortcut::new("run-selection", "editor", "Mod+Enter", "shell.shortcuts.runSelection").command("execute-query").binds(&[global!(ExecuteQuery)]),
    Shortcut::new("run-current", "editor", "Mod+Shift+Enter", "shell.shortcuts.runCurrent").command("run-current").binds(&[global!(ExecuteCurrent)]),
    Shortcut::new("run-script", "editor", "Mod+Alt+Enter", "shell.shortcuts.runScript").command("run-script").binds(&[global!(ExecuteScript)]),
    Shortcut::new("request-cancel", "editor", "Mod+.", "shell.shortcuts.requestCancel").command("request-cancel").binds(&[global!(RequestCancel)]),
    Shortcut::new("undo", "editor", "Mod+Z", "shell.shortcuts.undo"),
    // gpui-base 只给 Windows/Linux 绑了 Ctrl+Y 重做；补上常见的 Ctrl+Shift+Z。
    // macOS 的编辑器自己绑了 ⌘⇧Z，这里用同一动作再绑一次：改绑后应用注册的遮蔽绑定才能盖住它。
    // 出厂绑定只看各平台的 Shift 形重做键；改绑之后用通用函数，任何组合键都绑到输入框的重做。
    Shortcut::new("redo", "editor", "", "shell.shortcuts.redo")
        .split("Mod+Shift+Z", "Ctrl+Y / Ctrl+Shift+Z")
        .binds(&[|key, mac| ((!mac && key == "ctrl-shift-z") || (mac && key == "cmd-shift-z"))
            .then(|| KeyBinding::new(key, input::Redo, Some("Input")))])
        .rebinds(&[|key, _| Some(KeyBinding::new(key, input::Redo, Some("Input")))]),
    Shortcut::new("find", "editor", "Mod+F", "shell.shortcuts.find"),
    // gpui-base 在 macOS 编辑器里把 ⌘⇧F 绑成“替换”，这里把替换改到 ⌥⌘F（见 format）。其它平台用内建的 Ctrl+H。
    // 出厂只在 macOS 上由应用绑替换（其它平台用内建的 Ctrl+H）；改绑之后任何平台都绑到编辑器上下文。
    Shortcut::new("replace", "editor", "", "shell.shortcuts.replace")
        .split("Mod+Alt+F", "Ctrl+H")
        .binds(&[|key, mac| mac.then(|| KeyBinding::new(key, input::Replace, Some(EDITOR_CONTEXT)))])
        .rebinds(&[|key, _| Some(KeyBinding::new(key, input::Replace, Some(EDITOR_CONTEXT)))]),
    // 补全：macOS 上 ⌃Space 切输入法、⌘Space 是聚焦搜索，都被系统占用，改用 ⌥Space。
    Shortcut::new("autocomplete", "editor", "", "shell.shortcuts.autocomplete")
        .split("Alt+Space", "Control+Space")
        .command("autocomplete")
        .binds(&[global!(ShowAutocomplete)]),
    Shortcut::new("toggle-comment", "editor", "Mod+/", "shell.shortcuts.toggleComment").command("toggle-comment").binds(&[global!(ToggleComment)]),
    // ⌘⇧/：有的键盘布局把 Shift+/ 报成 ?，两种按键串都绑上。
    // 改绑之后只保留通用的那条：固定的 ⌘? / Ctrl+? 别名不再触发这个命令（它随之被遮蔽）。
    Shortcut::new("toggle-block-comment", "editor", "Mod+Shift+/", "shell.shortcuts.toggleBlockComment")
        .command("toggle-block-comment")
        .binds(&[global!(ToggleBlockComment), |_, mac| Some(KeyBinding::new(if mac { "cmd-?" } else { "ctrl-?" }, ToggleBlockComment, None))])
        .rebinds(&[global!(ToggleBlockComment)]),
    Shortcut::new("toggle-results", "editor", "Mod+J", "shell.shortcuts.toggleResults").command("toggle-results").binds(&[global!(ToggleResults)]),
    // 同一上下文里后注册的绑定优先：macOS 编辑器里再绑一次，把 ⌘⇧F 从内建的“替换”还给格式化。
    Shortcut::new("format", "editor", "Mod+Shift+F", "shell.shortcuts.format")
        .command("format")
        .binds(&[global!(FormatSql), |key, mac| mac.then(|| KeyBinding::new(key, FormatSql, Some(EDITOR_CONTEXT)))]),
    Shortcut::new("explain", "editor", "Mod+Shift+E", "shell.shortcuts.explain").command("explain").binds(&[global!(ExplainSql)]),
    Shortcut::new("switch-pane-focus", "editor", "F6", "shell.shortcuts.switchPaneFocus")
        .command("switch-pane-focus")
        .binds(&[global!(SwitchPaneFocus)]),
    // 查询失败时打开完整错误诊断（结果语句卡/消息页）；不抢占现有组合键，可在设置里改绑。
    Shortcut::new("show-error-details", "editor", "Mod+Alt+D", "shell.shortcuts.showErrorDetails")
        .command("query-view:diagnostic")
        .binds(&[global!(ShowErrorDetails)]),
    Shortcut::new("leave-editor", "editor", "Tab", "shell.shortcuts.leaveEditor"),
    Shortcut::new("move-cells", "table", "↑ ↓ ← →", "shell.shortcuts.moveCells"),
    Shortcut::new("select-all-cells", "table", "Mod+A", "shell.shortcuts.selectAllCells"),
    Shortcut::new("edit-cell", "table", "Enter / F2", "shell.shortcuts.editCell"),
    Shortcut::new("cancel-edit", "table", "Esc", "shell.shortcuts.cancelEdit"),
    Shortcut::new("mark-delete", "table", "Delete", "shell.shortcuts.markDelete"),
    Shortcut::new("commit", "table", "Mod+S", "shell.shortcuts.commit").command("commit").binds(&[global!(CommitEdit)]),
    Shortcut::new("copy-region", "table", "Mod+C", "shell.shortcuts.copyRegion"),
    // R1：⌘C 默认不带表头；需要表头时用 ⇧⌘C。SQL 值复制让出 ⇧⌘C，改为 ⌥⇧⌘C（菜单里仍可点）。
    Shortcut::new("grid-copy-with-header", "table", "Mod+Shift+C", "shell.shortcuts.copyRegionHeader"),
    Shortcut::new("copy-sql-value", "table", "Mod+Alt+Shift+C", "shell.shortcuts.copySqlValue"),
    Shortcut::new("paste-cells", "table", "Mod+V", "shell.shortcuts.pasteCells"),
    Shortcut::new("grid-undo", "table", "Mod+Z", "shell.shortcuts.undoStage"),
    // 结果区查找（R10）：网格（含其中的输入框）有焦点时展开查找栏并聚焦，编辑器里的 ⌘F 仍是编辑器自己的查找。
    Shortcut::new("grid-find", "table", "Mod+F", "grid.find.toggle")
        .binds(&[|key, _| Some(KeyBinding::new(key, crate::app::views::grid::GridFind, Some("Grid")))]),
    // 单元格设值（R7/R20）：三者是不同的值，编辑中与选中格上都可用；由网格按本表解析按键（条目 id 即网格命令）。
    Shortcut::new("grid-set-null", "table", "Mod+Shift+N", "grid.value.setNull"),
    Shortcut::new("grid-set-empty", "table", "Mod+Shift+Backspace", "grid.value.setEmpty"),
    Shortcut::new("grid-set-default", "table", "Mod+Shift+D", "grid.value.setDefault"),
    Shortcut::new("grid-next-cell", "table", "Tab / Shift+Tab", "shell.shortcuts.nextCell"),
    // 结构页的按键由页面自己处理，这里只登记用于面板展示：原来写在页底和新建表上方的提示都在这里。
    Shortcut::new("structure-edit", "structure", "Enter / F2", "shell.shortcuts.structureEdit"),
    Shortcut::new("structure-drop", "structure", "Delete", "shell.shortcuts.structureDrop"),
    Shortcut::new("structure-preview", "structure", "Mod+Enter", "shell.shortcuts.structurePreview"),
    Shortcut::new("structure-next-field", "structure", "Enter", "shell.shortcuts.structureNextField"),
    Shortcut::new("structure-move", "structure", "Alt+↑ / Alt+↓", "shell.shortcuts.structureMove"),
    Shortcut::new("structure-primary", "structure", "Alt+P", "shell.shortcuts.structurePrimary"),
    Shortcut::new("structure-nullable", "structure", "Alt+N", "shell.shortcuts.structureNullable"),
    Shortcut::new("structure-auto", "structure", "Alt+A", "shell.shortcuts.structureAuto"),
    Shortcut::new("structure-dismiss", "structure", "Esc", "shell.shortcuts.structureDismiss"),
    Shortcut::new("explorer-move", "explorer", "↑ ↓", "shell.shortcuts.explorerMove"),
    Shortcut::new("explorer-expand", "explorer", "← →", "shell.shortcuts.explorerExpand"),
    Shortcut::new("explorer-open", "explorer", "Enter", "shell.shortcuts.explorerOpen"),
    Shortcut::new("explorer-open-structure", "explorer", "Shift+Enter", "shell.shortcuts.explorerOpenStructure"),
    Shortcut::new("explorer-search", "explorer", "Mod+Shift+L", "shell.shortcuts.explorerSearch")
        .command("explorer-search")
        .binds(&[global!(FocusExplorerSearch)]),
    // 在对象树中定位活动标签：⌥⌘L（macOS）/ Alt+Shift+L（其它平台）；⌘⇧L 已是对象树搜索。
    Shortcut::new("reveal-active-tab", "explorer", "", "shell.shortcuts.revealActiveTab")
        .split("Mod+Alt+L", "Alt+Shift+L")
        .command("reveal-active-tab")
        .binds(&[global!(RevealActiveTab)]),
    // R5：对象树与库概览里 ⌘C 复制名称（多选时每行一个），⌥⌘C 复制完整名称（库.表）；由列表自己的按键处理。
    Shortcut::new("explorer-copy-name", "explorer", "Mod+C", "shell.shortcuts.explorerCopyName").command("tree-copy-column"),
    Shortcut::new("explorer-copy-full-name", "explorer", "Mod+Alt+C", "shell.shortcuts.explorerCopyFullName").command("tree-copy-name"),
    Shortcut::new("explorer-quick-search", "explorer", "/", "shell.shortcuts.explorerQuickSearch"),
    Shortcut::new("explorer-clear-search", "explorer", "Esc", "shell.shortcuts.explorerClearSearch"),
    // 键空间工作台（R4）：由工作台自己的按键处理与输入框回车解析，这里只登记用于面板展示。
    Shortcut::new("keyspace-filter", "keyspace", "Enter", "shell.shortcuts.keyspaceFilter"),
    Shortcut::new("keyspace-exec", "keyspace", "Enter", "shell.shortcuts.keyspaceExec"),
    Shortcut::new("keyspace-complete", "keyspace", "Tab", "shell.shortcuts.keyspaceComplete"),
    Shortcut::new("keyspace-history", "keyspace", "↑ ↓", "shell.shortcuts.keyspaceHistory"),
    Shortcut::new("keyspace-dismiss", "keyspace", "Esc", "shell.shortcuts.keyspaceDismiss"),
];

pub fn shortcut(id: &str) -> Option<&'static Shortcut> {
    SHORTCUTS.iter().find(|shortcut| shortcut.id == id)
}

/// 命令的组合键（当前平台）：命令面板、菜单与快速打开都从这里取。
/// 出厂键已经让给用户改绑的命令没有组合键。
pub fn command_chord(command: &str) -> Option<&'static str> {
    SHORTCUTS.iter().find(|shortcut| shortcut.command == Some(command)).map(Shortcut::chord).filter(|chord| !chord.is_empty())
}

/// 命令此刻的组合键，按当前平台写好。没有绑定时为 None：提示里不写键，更不能写出厂键。
pub fn hint(command: &str) -> Option<String> {
    hint_with(command, global_overrides().as_deref())
}

fn hint_with(command: &str, overrides: Option<&Overrides>) -> Option<String> {
    let shortcut = SHORTCUTS.iter().find(|shortcut| shortcut.command == Some(command))?;
    Some(chord_with(shortcut, cfg!(target_os = "macos"), overrides)).filter(|chord| !chord.is_empty()).map(display_chord)
}

/// 文字后面跟上命令的组合键；没有绑定时只有文字。
pub fn with_hint(text: &str, command: &str) -> String {
    match hint(command) {
        Some(chord) => format!("{text} · {chord}"),
        None => text.to_owned(),
    }
}

/// 平台无关记法的组合键转成 gpui 的按键串（每个按法一项）。认不出的按法（如 `↑ ↓`、`Alt+1…9`）不产出。
pub fn keystrokes(chord: &str, mac: bool) -> Vec<String> {
    chord
        .split(" / ")
        .filter_map(|variant| {
            let variant = variant.trim();
            if variant.is_empty() || variant.contains(' ') || variant.contains('…') {
                return None;
            }
            // 末尾的按键本身可能是 '+'（例如 Mod++），这里没有这种组合，按 '+' 切分即可。
            let parts: Vec<&str> = variant.split('+').collect();
            let (key, modifiers) = parts.split_last()?;
            let mut out = Vec::new();
            for modifier in modifiers {
                out.push(match *modifier {
                    "Mod" => if mac { "cmd" } else { "ctrl" },
                    "Control" | "Ctrl" => "ctrl",
                    "Alt" => "alt",
                    "Shift" => "shift",
                    "Cmd" => "cmd",
                    _ => return None,
                });
            }
            let key = match *key {
                "Esc" => "escape".to_owned(),
                "Enter" => "enter".to_owned(),
                "Space" => "space".to_owned(),
                "Tab" => "tab".to_owned(),
                "Delete" => "delete".to_owned(),
                other => other.to_ascii_lowercase(),
            };
            out.push(&key);
            Some(out.join("-"))
        })
        .collect()
}

/// gpui 的绑定要求按键串活到程序结束：同一个串只留一份，重复注册（测试里多次 bind_keys）不会越积越多。
fn intern(key: String) -> &'static str {
    static KEYS: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<&'static str>>> = std::sync::OnceLock::new();
    let mut keys = KEYS.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(found) = keys.get(key.as_str()) {
        return found;
    }
    let leaked: &'static str = Box::leak(key.into_boxed_str());
    keys.insert(leaked);
    leaked
}

/// 一条快捷键在指定平台上生成的全部绑定（按当前生效的组合键）。
pub fn bindings_of(shortcut: &Shortcut, mac: bool) -> Vec<KeyBinding> {
    bindings_of_with(shortcut, mac, global_overrides().as_deref())
}

/// 同 [`bindings_of`]，指定覆盖层（测试与校验用，不读进程内的表）。
pub fn bindings_of_with(shortcut: &Shortcut, mac: bool, overrides: Option<&Overrides>) -> Vec<KeyBinding> {
    pairs_of_with(shortcut, mac, overrides).into_iter().map(|(_, binding)| binding).collect()
}

/// 一条快捷键当前生效的 `(按键串, 绑定)` 对。
pub fn pairs_of_with(shortcut: &Shortcut, mac: bool, overrides: Option<&Overrides>) -> Vec<(String, KeyBinding)> {
    let overridden = overrides.is_some_and(|overrides| overrides.chord(shortcut.id, mac).is_some());
    let mut pairs = binding_pairs_with(shortcut, chord_with(shortcut, mac, overrides), mac, overridden);
    if let Some(overrides) = overrides.filter(|_| !overridden) {
        // 有的绑定函数另带固定别名（块注释的 ⌘? / Ctrl+?），别名同样让给改绑。
        let claimed = claimed_keys(shortcut.id, mac, overrides);
        pairs.retain(|(key, _)| !claimed.contains(key));
    }
    pairs
}

/// 一条快捷键按给定组合键生成的 `(按键串, 绑定)` 对；`overridden` 为真时用改绑专用的绑定函数。
fn binding_pairs_with(shortcut: &Shortcut, chord: &str, mac: bool, overridden: bool) -> Vec<(String, KeyBinding)> {
    // Alt+1…9 由外壳按固定按键注册，条目只用于展示，不跟着组合键走。
    if shortcut.id == "nth-tab" {
        return vec![
            ("alt-1".to_owned(), KeyBinding::new("alt-1", SelectTab1, None)),
            ("alt-2".to_owned(), KeyBinding::new("alt-2", SelectTab2, None)),
            ("alt-3".to_owned(), KeyBinding::new("alt-3", SelectTab3, None)),
            ("alt-4".to_owned(), KeyBinding::new("alt-4", SelectTab4, None)),
            ("alt-5".to_owned(), KeyBinding::new("alt-5", SelectTab5, None)),
            ("alt-6".to_owned(), KeyBinding::new("alt-6", SelectTab6, None)),
            ("alt-7".to_owned(), KeyBinding::new("alt-7", SelectTab7, None)),
            ("alt-8".to_owned(), KeyBinding::new("alt-8", SelectTab8, None)),
            ("alt-9".to_owned(), KeyBinding::new("alt-9", SelectTab9, None)),
        ];
    }
    let binders = if overridden { shortcut.rebind } else { shortcut.bind };
    let mut pairs = Vec::new();
    for key in keystrokes(chord, mac) {
        let interned = intern(key.clone());
        for bind in binders {
            if let Some(binding) = bind(interned, mac) {
                // 按键串取绑定自己的：有的绑定函数不看传入的组合键（块注释的固定别名 ⌘? / Ctrl+?）。
                pairs.push((binding_keys(&binding), binding));
            }
        }
    }
    pairs
}

/// 一条绑定真正注册的按键串（gpui 记法）：绑定函数可能不按传入的组合键生成，
/// 冲突校验与遮蔽旧绑定都要按它实际占着的按键来算。
fn binding_keys(binding: &KeyBinding) -> String {
    let os = host_os();
    binding.keystrokes().iter().map(|keystroke| keystroke.inner().unparse(os)).collect::<Vec<_>>().join(" ")
}

/// 同一个按键的唯一写法：修饰键的先后不同（`shift-alt-l` 与 `alt-shift-l`）也能比出相同。
fn canonical_key(key: &str) -> String {
    gpui_kit::Keystroke::parse(intern(key.to_owned())).map_or_else(|_| key.to_owned(), |keystroke| keystroke.unparse(host_os()))
}

fn host_os() -> gpui_kit::OperatingSystem {
    if cfg!(target_os = "macos") {
        gpui_kit::OperatingSystem::Mac
    } else if cfg!(target_os = "windows") {
        gpui_kit::OperatingSystem::Windows
    } else {
        gpui_kit::OperatingSystem::Linux
    }
}

/// 指定平台上应用注册的全部按键绑定。
pub fn key_bindings_for(mac: bool) -> Vec<KeyBinding> {
    SHORTCUTS.iter().flat_map(|shortcut| bindings_of(shortcut, mac)).collect()
}

/// 当前平台的全部按键绑定：`bind_keys` 只注册这些。
pub fn key_bindings() -> Vec<KeyBinding> {
    key_bindings_for(cfg!(target_os = "macos"))
}

/// 上一轮注册过的一条生效绑定：按键串、动作名与上下文谓词（`KeyBinding` 本身不能放进进程内的静态表）。
#[derive(Clone, PartialEq, Eq)]
struct Record {
    key: String,
    action: &'static str,
    predicate: Option<String>,
}

type Applied = BTreeMap<&'static str, Vec<Record>>;

/// 每个应用自己的一份「上一次 [`apply`] 注册过的生效绑定」：下一次只注册差异。
/// 必须按应用分开记：进程内共用一份的话，另一个应用里的旧记录会让这个应用漏注册。
struct AppliedState(Mutex<Applied>);
impl gpui_kit::Global for AppliedState {}

/// 把注册表注册成进程内的按键绑定：只注册本轮变化的条目——新增的生效绑定照常注册；
/// 不再生效的旧绑定（被改绑替换掉的出厂按键、上一次生效的旧组合键）按它有没有上下文谓词停用。
/// 保存、恢复默认与启动都走这里；首次注册（没有上一轮记录）是全量。
///
/// 停用旧绑定分两种，因为 gpui 派发先按上下文深度、再按注册顺序排序：
/// - **无谓词（全局）条目**用按动作名的 [`Unbind`] 标记：它是动作专属的，只让同键同动作的旧绑定失效，
///   不会吞掉同一按键上输入框与组件的内建绑定（否则把「运行选区」从 Mod+Enter 改走后，
///   输入框里的 Ctrl/⌘+Enter 就被一起吞掉）；恢复默认时重新注册的出厂绑定与标记同深度且更晚，能盖回来。
/// - **带谓词条目**用同一按键、同一上下文谓词的空动作 [`Suppressed`] 遮蔽：标记不比较上下文，
///   深度取 `contexts.len()`，一旦留下会让同键同动作的出厂绑定在更深的上下文里永久失效；
///   同谓词的遮蔽绑定与被停用的绑定深度相同、后注册，只在同一个上下文里盖住它。
///
/// 两种情况都遵守同一条顺序：**先注册停用标记，再注册新增绑定**。否则跨条目换键
/// （A 让出的键被 B 占用）后恢复默认时，B 旧键的停用标记会晚于 A 重新注册的出厂绑定，把 A 的出厂键盖掉。
///
/// 不用 `clear_key_bindings`：它会把输入框内建绑定一起清掉。
pub fn apply(cx: &mut gpui_kit::App) {
    apply_with(cx, global_overrides().as_deref());
}

/// 同 [`apply`]，指定覆盖层（测试与校验用，不读进程内的表）。
pub fn apply_with(cx: &mut gpui_kit::App, overrides: Option<&Overrides>) {
    let mac = cfg!(target_os = "macos");
    let mut live: BTreeMap<&'static str, Vec<(String, KeyBinding)>> = BTreeMap::new();
    for shortcut in SHORTCUTS {
        live.insert(shortcut.id, pairs_of_with(shortcut, mac, overrides));
    }
    let next: Applied = live
        .iter()
        .map(|(id, pairs)| {
            let records = pairs
                .iter()
                .map(|(key, binding)| Record { key: key.clone(), action: binding.action().name(), predicate: binding.predicate().map(|predicate| predicate.to_string()) })
                .collect();
            (*id, records)
        })
        .collect();
    if !cx.has_global::<AppliedState>() {
        cx.set_global(AppliedState(Mutex::new(BTreeMap::new())));
        // 遮蔽绑定派发后什么也不做，并且就此打住：不能再落到排在它后面的旧绑定上。
        cx.on_action(|_: &Suppressed, cx: &mut gpui_kit::App| cx.stop_propagation());
    }
    let previous = {
        let state = cx.global::<AppliedState>();
        let mut applied = state.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::replace(&mut *applied, next.clone())
    };

    let mut added: Vec<KeyBinding> = Vec::new();
    let mut removed: Vec<Record> = Vec::new();
    for (id, pairs) in &live {
        let old: &[Record] = previous.get(id).map(Vec::as_slice).unwrap_or(&[]);
        let current = next.get(id).map(Vec::as_slice).unwrap_or(&[]);
        for (index, (_, binding)) in pairs.iter().enumerate() {
            if !old.contains(&current[index]) {
                added.push(binding.clone());
            }
        }
        for record in old {
            if !current.contains(record) {
                removed.push(record.clone());
            }
        }
    }

    // 先停用旧绑定，再注册新增绑定：同一轮里被别的条目重新占用的按键要以后者为准。
    cx.bind_keys(removed.into_iter().map(|record| match record.predicate {
        None => KeyBinding::new(intern(record.key), Unbind(record.action.into()), None),
        Some(predicate) => KeyBinding::new(intern(record.key), Suppressed, Some(intern(predicate))),
    }));
    cx.bind_keys(added);
}

/// 条目 `shortcut` 在覆盖层 `layer` 下要占的按键串，出厂键不让位
/// （只有真正生成绑定的按键才算占用；只展示的条目如果一条绑定都不生成就不占按键）。
/// 录入与恢复默认按它判断相撞：让位只照顾已经存在的改绑，不替用户悄悄收回一条出厂绑定。
fn registered_keys(shortcut: &Shortcut, mac: bool, layer: &Overrides) -> BTreeSet<String> {
    let custom = layer.chord(shortcut.id, mac);
    binding_pairs_with(shortcut, custom.unwrap_or(shortcut.factory_chord_for(mac)), mac, custom.is_some()).into_iter().map(|(key, _)| key).collect()
}

/// 把 `id` 改绑到 `chord` 之后的覆盖层：写回出厂组合键等于移除这条覆盖，其余情况是记录新组合键。
pub fn layer_after(id: &str, chord: &str, mac: bool, current: &Overrides) -> Overrides {
    let mut next = current.clone();
    if is_factory_chord(id, chord, mac) {
        next.remove(id, mac);
    } else {
        next.set(id, chord, mac);
    }
    next
}

/// 不变式：覆盖层 `layer` 里不能有两条条目注册同一个按键（否则后注册的那条赢，另一条静默失效）。
/// 返回与 `id` 相撞的那一条与原因：可重绑的命令是 [`ChordProblem::Command`]，
/// 只展示但确实绑定按键的条目是 [`ChordProblem::Display`]；没有相撞时为 None。
/// 单项恢复默认按它找占用方；录入走 [`validate_override`]，已经让位的出厂键在那里不算占用。
pub fn collision(id: &str, mac: bool, layer: &Overrides) -> Option<ChordProblem> {
    collision_in(SHORTCUTS, id, mac, layer)
}

/// 同 [`collision`]，指定快捷键表（测试用合成条目核对只展示但确实绑定按键的条目）。
pub fn collision_in(shortcuts: &[Shortcut], id: &str, mac: bool, layer: &Overrides) -> Option<ChordProblem> {
    let target = shortcuts.iter().find(|shortcut| shortcut.id == id)?;
    let mine = registered_keys(target, mac, layer);
    if mine.is_empty() {
        return None;
    }
    shortcuts
        .iter()
        .filter(|other| other.id != id)
        .find(|other| {
            let taken = registered_keys(other, mac, layer);
            mine.iter().any(|key| taken.contains(key))
        })
        .map(taken_by)
}

/// 覆盖层 `layer` 里第一组注册了同一个按键的两条条目（按注册表顺序），没有相撞时为 None。
/// 出厂键不让位地比较，所以让位中的命令也会列出来；只用来核对恢复默认的结果。
pub fn layer_collision(mac: bool, layer: &Overrides) -> Option<(&'static str, &'static str)> {
    layer_collision_in(SHORTCUTS, mac, layer)
}

/// 同 [`layer_collision`]，指定快捷键表（测试用）。
pub fn layer_collision_in(shortcuts: &[Shortcut], mac: bool, layer: &Overrides) -> Option<(&'static str, &'static str)> {
    let registered: Vec<(&Shortcut, BTreeSet<String>)> = shortcuts.iter().map(|shortcut| (shortcut, registered_keys(shortcut, mac, layer))).collect();
    for (index, (left, left_keys)) in registered.iter().enumerate() {
        for (right, right_keys) in registered.iter().skip(index + 1) {
            if left_keys.iter().any(|key| right_keys.contains(key)) {
                return Some((left.id, right.id));
            }
        }
    }
    None
}

/// 输入框内建的按键（gpui-base 0.9.0 `src/input/base/state.rs` 的 `init`，以上下文 `"Input"` 一次注册）。
/// 改绑到这里的按键会让输入框没法正常输入或移动光标，保存时一律拒绝。两个平台的写法都列出来：
/// 覆盖层按平台存，某个平台的组合键不能撞上那个平台上输入框自己用的按键。
pub const INPUT_KEYS: &[&str] = &[
    "backspace",
    "shift-backspace",
    "ctrl-backspace",
    "delete",
    "shift-delete",
    "cmd-backspace",
    "cmd-delete",
    "alt-backspace",
    "alt-delete",
    "ctrl-delete",
    "enter",
    "shift-enter",
    "cmd-enter",
    "ctrl-enter",
    "escape",
    "up",
    "down",
    "left",
    "right",
    "pageup",
    "pagedown",
    "tab",
    "shift-tab",
    "cmd-]",
    "ctrl-]",
    "cmd-[",
    "ctrl-[",
    "shift-left",
    "shift-right",
    "shift-up",
    "shift-down",
    "shift-alt-left",
    "shift-alt-right",
    "cmd-alt-up",
    "cmd-alt-down",
    "ctrl-alt-up",
    "ctrl-alt-down",
    "shift-alt-up",
    "shift-alt-down",
    "home",
    "end",
    "ctrl-home",
    "ctrl-end",
    "ctrl-shift-home",
    "ctrl-shift-end",
    "shift-home",
    "shift-end",
    "ctrl-shift-a",
    "ctrl-shift-e",
    "shift-cmd-left",
    "shift-cmd-right",
    "alt-shift-left",
    "ctrl-shift-left",
    "alt-shift-right",
    "ctrl-shift-right",
    "ctrl-cmd-space",
    "cmd-a",
    "ctrl-a",
    "cmd-c",
    "ctrl-c",
    "cmd-x",
    "ctrl-x",
    "cmd-v",
    "ctrl-v",
    "cmd-left",
    "ctrl-e",
    "cmd-right",
    "cmd-z",
    "cmd-shift-z",
    "cmd-up",
    "cmd-down",
    "alt-left",
    "alt-right",
    "ctrl-left",
    "ctrl-right",
    "cmd-shift-up",
    "cmd-shift-down",
    "ctrl-z",
    "ctrl-y",
    "cmd-.",
    "ctrl-.",
    "cmd-f",
    "ctrl-f",
    "cmd-shift-f",
    "ctrl-h",
];

/// 改绑被拒绝的原因；`state::keybindings` 把它换成持久化层的 `KeybindingProblem`，界面按变体给中英文说明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChordProblem {
    /// 注册表里没有这个条目。
    Unknown(String),
    /// 这条只展示、不可重绑。
    DisplayOnly(String),
    /// 组合键无法解析。
    Unparsable(String),
    /// 不含修饰键的普通字符键（功能键除外）：会抢走文本输入。
    PlainKey(String),
    /// 与另一个可重绑命令的组合键相同。
    Command(String),
    /// 与一个只展示条目的组合键相同。
    Display(String),
    /// 与输入框内建的按键相同。
    Input(String),
}

/// 修饰键与按键名按注册表的写法归一：修饰键大小写无关，按键名写成 `Esc` / `Enter` / `F6` / `A` 这种形式。
fn canonical_token(token: &str) -> Option<String> {
    let lowered = token.to_ascii_lowercase();
    if let Some(modifier) = match lowered.as_str() {
        "mod" => Some("Mod"),
        "ctrl" | "control" => Some("Ctrl"),
        "alt" | "option" => Some("Alt"),
        "shift" => Some("Shift"),
        "cmd" | "command" | "super" => Some("Cmd"),
        _ => None,
    } {
        return Some(modifier.to_owned());
    }
    let named = match lowered.as_str() {
        "esc" | "escape" => "Esc",
        "enter" | "return" => "Enter",
        "space" => "Space",
        "tab" => "Tab",
        "delete" | "del" => "Delete",
        "backspace" => "Backspace",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        _ => "",
    };
    if !named.is_empty() {
        return Some(named.to_owned());
    }
    if token.chars().count() == 1 {
        // 字母键统一成大写（注册表里写 A、F6）；符号与中文按键名不能改大小写。
        return Some(token.to_ascii_uppercase());
    }
    if !token.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return None;
    }
    let mut chars = lowered.chars();
    let first = chars.next()?;
    Some(first.to_ascii_uppercase().to_string() + chars.as_str())
}

/// 把用户录入的组合键归一成注册表写法（`Mod+Shift+Enter` / `Ctrl+Y / Ctrl+Shift+Z`）；
/// 任何一个按法认不出修饰键、认不出按键名，或生成不出按键串时返回 None。
pub fn normalize_chord(input: &str) -> Option<String> {
    let mut variants = Vec::new();
    for variant in input.trim().split(" / ") {
        let variant = variant.trim();
        if variant.is_empty() {
            return None;
        }
        let parts: Vec<&str> = variant.split('+').collect();
        let (key, modifiers) = parts.split_last()?;
        let mut out = Vec::new();
        for modifier in modifiers {
            let token = canonical_token(modifier.trim())?;
            if !matches!(token.as_str(), "Mod" | "Ctrl" | "Alt" | "Shift" | "Cmd") {
                return None;
            }
            out.push(token);
        }
        let key = canonical_token(key.trim())?;
        if matches!(key.as_str(), "Mod" | "Ctrl" | "Alt" | "Shift" | "Cmd") {
            return None;
        }
        out.push(key);
        variants.push(out.join("+"));
    }
    if variants.is_empty() {
        return None;
    }
    Some(variants.join(" / "))
}

/// 单个字符以外、能按得出来的命名键。gpui 的解析器对最后一个分段不做校验（`ctrl-alt-nope` 也能解析成功），
/// 但这样的按键永远按不出来，所以认不出的名字按「无法解析」拒绝。
const NAMED_KEYS: &[&str] = &[
    "escape", "enter", "tab", "space", "backspace", "delete", "insert", "up", "down", "left", "right", "home", "end", "pageup", "pagedown", "f1", "f2", "f3", "f4",
    "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
];

fn known_key(keystroke: &gpui_kit::Keystroke) -> bool {
    let key = keystroke.key.as_str();
    key.chars().count() == 1 || NAMED_KEYS.contains(&key)
}

/// 不含修饰键的普通字符键：绑上去输入框就输不出这个字符（功能键与命名键不算）。
fn is_plain_character(keystroke: &gpui_kit::Keystroke) -> bool {
    let modifiers = &keystroke.modifiers;
    if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
        return false;
    }
    let key = keystroke.key.as_str();
    key.chars().count() == 1 || key == "space"
}

/// 一条快捷键当前占着的按键串：生效组合键生成的绑定，加上组合键本身的各个按法。
fn occupied_keys(shortcut: &Shortcut, mac: bool, overrides: Option<&Overrides>) -> BTreeSet<String> {
    let chord = chord_with(shortcut, mac, overrides);
    let overridden = overrides.is_some_and(|overrides| overrides.chord(shortcut.id, mac).is_some());
    let mut keys: BTreeSet<String> = keystrokes(chord, mac).into_iter().collect();
    keys.extend(binding_pairs_with(shortcut, chord, mac, overridden).into_iter().map(|(key, _)| key));
    keys
}

/// 校验把 `id` 改绑到 `chord`（在 `mac` 平台上）；通过时返回归一后的组合键。
/// 拒绝时说明对象：另一个可重绑命令、只展示条目、输入框内建按键，或不含修饰键的普通字符键。
/// 这条条目自己的出厂按键与当前生效按键不算冲突：写回同一个组合键等于没有改动。
pub fn validate_override(id: &str, chord: &str, mac: bool, current: &Overrides) -> Result<String, ChordProblem> {
    let (normalized, keys) = parse_override(id, chord, mac)?;
    // 保存之后的覆盖层：写回出厂组合键等于移除这条覆盖。
    let next = layer_after(id, &normalized, mac, current);
    let yielded = shortcut(id).and_then(|shortcut| yielded_to(shortcut, mac, Some(current)));
    if next == *current && yielded.is_none() {
        // 写回当前生效的组合键：覆盖层没有任何变化。
        return Ok(normalized);
    }
    // 不变式：保存之后不能有两条条目注册同一个按键（单按法、多按法、写回出厂组合键都适用）。
    // 已经让位给这条命令的出厂键不算占用。
    let mine = shortcut(id).map(|shortcut| registered_keys(shortcut, mac, &next)).unwrap_or_default();
    for other in SHORTCUTS.iter().filter(|other| other.id != id) {
        if pairs_of_with(other, mac, Some(current)).iter().any(|(key, _)| mine.contains(key)) {
            return Err(taken_by(other));
        }
    }
    // 选一个新组合键时的既有规则；出厂组合键豁免（出厂绑定本来就有与输入框内建重叠的按键，
    // 例如 Mod+Enter；也有一眼看过去没有修饰键的 ?）。
    if !is_factory_chord(id, &normalized, mac) {
        reject_plain(&normalized, &keys)?;
        for other in SHORTCUTS.iter().filter(|other| other.id != id) {
            let taken = occupied_keys(other, mac, Some(current));
            if keys.iter().any(|key| taken.contains(key)) {
                return Err(taken_by(other));
            }
        }
        reject_input(&keys)?;
    }
    Ok(normalized)
}

/// 读回一条保存过的改绑：只看它自己站不站得住，不和别的条目的出厂键比。
/// 保存时已经比过；之后新增的出厂键与它相撞，让位的是出厂键。
pub fn stored_override(id: &str, chord: &str, mac: bool) -> Result<String, ChordProblem> {
    let (normalized, keys) = parse_override(id, chord, mac)?;
    if !is_factory_chord(id, &normalized, mac) {
        reject_plain(&normalized, &keys)?;
        reject_input(&keys)?;
    }
    Ok(normalized)
}

/// 归一后的组合键在这个平台上的按键，写法统一，可以直接互相比较。
pub fn canonical_keys(chord: &str, mac: bool) -> Vec<String> {
    keystrokes(chord, mac).iter().map(|key| canonical_key(key)).collect()
}

fn taken_by(other: &Shortcut) -> ChordProblem {
    if other.rebindable() { ChordProblem::Command(other.id.to_owned()) } else { ChordProblem::Display(other.id.to_owned()) }
}

fn reject_plain(normalized: &str, keys: &[String]) -> Result<(), ChordProblem> {
    let plain = keys.iter().filter_map(|key| gpui_kit::Keystroke::parse(intern(key.clone())).ok()).any(|keystroke| is_plain_character(&keystroke));
    if plain { Err(ChordProblem::PlainKey(normalized.to_owned())) } else { Ok(()) }
}

fn reject_input(keys: &[String]) -> Result<(), ChordProblem> {
    match keys.iter().find(|key| INPUT_KEYS.contains(&key.as_str())) {
        Some(key) => Err(ChordProblem::Input(key.clone())),
        None => Ok(()),
    }
}

/// 条目可以改绑、组合键认得出：返回归一后的写法与它在这个平台上的按键串。
fn parse_override(id: &str, chord: &str, mac: bool) -> Result<(String, Vec<String>), ChordProblem> {
    let Some(shortcut) = shortcut(id) else {
        return Err(ChordProblem::Unknown(id.to_owned()));
    };
    if !shortcut.rebindable() {
        return Err(ChordProblem::DisplayOnly(id.to_owned()));
    }
    let normalized = normalize_chord(chord).ok_or_else(|| ChordProblem::Unparsable(chord.trim().to_owned()))?;
    let keys = keystrokes(&normalized, mac);
    if keys.is_empty() {
        return Err(ChordProblem::Unparsable(normalized));
    }
    for key in &keys {
        let keystroke = gpui_kit::Keystroke::parse(intern(key.clone())).map_err(|_| ChordProblem::Unparsable(normalized.clone()))?;
        if !known_key(&keystroke) {
            return Err(ChordProblem::Unparsable(normalized.clone()));
        }
    }
    Ok((normalized, keys))
}

/// 组合键的显示：macOS 用 ⌃⌥⇧⌘ 符号，其它平台写 Ctrl/Alt/Shift。
pub fn display_chord_for(chord: &str, mac: bool) -> String {
    if mac {
        chord
            .replace("Control+", "⌃")
            .replace("Ctrl+", "⌃")
            .replace("Alt+", "⌥")
            .replace("Shift+", "⇧")
            .replace("Mod+", "⌘")
    } else {
        chord.replace("Control+", "Ctrl+").replace("Mod+", "Ctrl+")
    }
}

/// 当前平台的组合键显示。
pub fn display_chord(chord: &str) -> String {
    display_chord_for(chord, cfg!(target_os = "macos"))
}

/// 面板搜索：动作名（当前语言）或按键都能命中。按键可以输入符号（⌘/）、文字（cmd+/、ctrl /）或原记法（Mod+/）。
pub fn matches(shortcut: &Shortcut, label: &str, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    label.to_lowercase().contains(&query) || key_matches(shortcut, &query)
}

/// 按键比较时忽略空白与连接用的 '+'：Ctrl /、ctrl+/、Ctrl+/ 是同一个按法。
fn squeeze(text: &str) -> String {
    text.to_lowercase().chars().filter(|ch| !ch.is_whitespace() && *ch != '+').collect()
}

/// 查询词是否命中这条快捷键的按键（任一平台、任一写法）。
fn key_matches(shortcut: &Shortcut, query: &str) -> bool {
    let needle = squeeze(query);
    if needle.is_empty() {
        return false;
    }
    let mut haystacks = Vec::new();
    for mac in [true, false] {
        let chord = shortcut.chord_for(mac);
        haystacks.push(squeeze(chord));
        haystacks.push(squeeze(&display_chord_for(chord, mac)));
        // 文字写法：cmd/command、option、ctrl/control。
        let spelled = if mac {
            chord.replace("Mod+", "Cmd+").replace("Alt+", "Option+").replace("Control+", "Ctrl+")
        } else {
            chord.replace("Mod+", "Ctrl+").replace("Control+", "Ctrl+")
        };
        haystacks.push(squeeze(&spelled));
        haystacks.push(squeeze(&spelled.replace("Cmd+", "Command+").replace("Ctrl+", "Control+")));
    }
    haystacks.iter().any(|hay| hay.contains(&needle))
}

/// 动作名里命中查询词的一段（字节区间，忽略大小写）；用于面板高亮。
pub fn label_match(label: &str, query: &str) -> Option<(usize, usize)> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return None;
    }
    let bounds: Vec<usize> = label.char_indices().map(|(i, _)| i).chain(std::iter::once(label.len())).collect();
    for (n, &start) in bounds.iter().enumerate() {
        for &end in &bounds[n + 1..] {
            let lowered = label[start..end].to_lowercase();
            if lowered == query {
                return Some((start, end));
            }
            if !query.starts_with(&lowered) {
                break;
            }
        }
    }
    None
}

/// 面板上显示的组合键（指定平台，见 [`display_chord_for`]）里命中查询词的一段（字节区间）。
/// 只有按键确实命中时才返回；查询词用的是另一种写法（如 macOS 上输入 cmd+/）而对不上显示文字时，整段都算命中。
pub fn chord_match(shortcut: &Shortcut, query: &str, mac: bool) -> Option<(usize, usize)> {
    let query = query.trim().to_lowercase();
    if query.is_empty() || !key_matches(shortcut, &query) {
        return None;
    }
    let shown = display_chord_for(shortcut.chord_for(mac), mac);
    if shown.is_empty() {
        return None;
    }
    // 显示文字里参与比较的字符及其字节位置（同样忽略空白与 '+'）。
    let chars: Vec<(usize, String)> = shown
        .char_indices()
        .filter(|(_, ch)| !ch.is_whitespace() && *ch != '+')
        .map(|(i, ch)| (i, ch.to_lowercase().collect::<String>()))
        .collect();
    let flat: String = chars.iter().map(|(_, ch)| ch.as_str()).collect();
    // 把查询词换成显示用的写法再找：macOS 显示符号，其它平台显示 Ctrl/Alt/Shift。
    let words: &[(&str, &[&str])] = if mac {
        &[("command", &["⌘"]), ("cmd", &["⌘"]), ("mod", &["⌘"]), ("option", &["⌥"]), ("alt", &["⌥"]), ("shift", &["⇧"]), ("control", &["⌘", "⌃"]), ("ctrl", &["⌘", "⌃"])]
    } else {
        &[("command", &["ctrl"]), ("cmd", &["ctrl"]), ("mod", &["ctrl"]), ("control", &["ctrl"]), ("option", &["alt"]), ("⌘", &["ctrl"]), ("⌃", &["ctrl"]), ("⌥", &["alt"]), ("⇧", &["shift"])]
    };
    let mut needles = vec![squeeze(&query)];
    for (word, replacements) in words {
        let mut next = Vec::new();
        for needle in &needles {
            if needle.contains(word) {
                for replacement in *replacements {
                    next.push(needle.replace(word, replacement));
                }
            } else {
                next.push(needle.clone());
            }
        }
        needles = next;
    }
    for needle in needles.iter().filter(|needle| !needle.is_empty()) {
        let Some(at) = flat.find(needle.as_str()) else { continue };
        // flat 的字节位置换回显示文字的字符：逐个累加小写后的长度。
        let mut offset = 0;
        let mut first = None;
        let mut last = None;
        for (index, (_, ch)) in chars.iter().enumerate() {
            let end = offset + ch.len();
            if first.is_none() && end > at {
                first = Some(index);
            }
            if end >= at + needle.len() {
                last = Some(index);
                break;
            }
            offset = end;
        }
        if let (Some(first), Some(last)) = (first, last) {
            let start = chars[first].0;
            let end = chars[last].0 + shown[chars[last].0..].chars().next().map_or(0, char::len_utf8);
            return Some((start, end));
        }
    }
    Some((0, shown.len()))
}

/// 有自己分组的工作台（键空间、结构）打开时预选它：编辑器、表格、对象树的焦点仍归各自的分组。
pub fn group_for_workbench(focus: super::FocusTarget, workbench: Option<&'static str>) -> &'static str {
    match (group_for_focus(focus), workbench) {
        ("global", Some(group)) => group,
        (group, _) => group,
    }
}

/// 打开快捷键面板时按焦点所在区域预选的分组。
pub fn group_for_focus(focus: super::FocusTarget) -> &'static str {
    match focus {
        super::FocusTarget::Editor => "editor",
        super::FocusTarget::Grid => "table",
        super::FocusTarget::Sidebar => "explorer",
        _ => "global",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 出厂键让给别的命令以后，各处提示都不写键。写死的回退键会让人按下去执行另一条命令。
    #[test]
    fn an_unbound_command_shows_no_chord_anywhere() {
        let mac = cfg!(target_os = "macos");
        let mut taken = Overrides::default();
        for (owner, chord) in [("toggle-results", "Mod+K"), ("next-tab", "Mod+Shift+F"), ("prev-tab", "Mod+B")] {
            taken.set(owner, chord, mac);
        }
        // 只用纯函数：进程内的绑定表由并行的用例共用，不在这里改。
        for command in ["command-palette", "format", "sidebar"] {
            assert_eq!(hint_with(command, Some(&taken)), None, "{command}");
        }
        assert_eq!(hint_with("toggle-results", Some(&taken)).as_deref(), Some(display_chord("Mod+K").as_str()));
        assert_eq!(hint_with("command-palette", None).as_deref(), Some(display_chord("Mod+K").as_str()));

        fn visit(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    visit(&path, found);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") || path.ends_with("keymap.rs") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (at, line) in text.lines().enumerate() {
                    if line.contains("command_chord(") && (line.contains("unwrap_or(") || line.contains(".or(")) {
                        found.push(format!("{}:{}", path.display(), at + 1));
                    }
                }
            }
        }
        let mut found = Vec::new();
        visit(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/app"), &mut found);
        assert!(found.is_empty(), "没有绑定时回退到写死的键：{found:?}");
    }

    #[test]
    fn every_registered_binding_parses_and_belongs_to_a_listed_shortcut() {
        for mac in [true, false] {
            let mut seen = std::collections::BTreeSet::new();
            for shortcut in SHORTCUTS {
                assert!(GROUPS.contains(&shortcut.group), "{} 的分组不在面板导航里", shortcut.id);
                for key in keystrokes(shortcut.chord_for(mac), mac) {
                    let key = intern(key);
                    assert!(gpui_kit::Keystroke::parse(key).is_ok(), "{} 的按键 {key} 解析失败", shortcut.id);
                }
                let bindings = bindings_of(shortcut, mac);
                if !shortcut.bind.is_empty() && !matches!(shortcut.id, "redo" | "replace") {
                    assert!(!bindings.is_empty(), "{} 声明了绑定却没生成（mac={mac}）", shortcut.id);
                }
                for binding in &bindings {
                    // 同一按键与上下文不重复绑定到不同动作（格式化在编辑器里重绑同一动作除外）。
                    let key = format!("{:?}", binding.keystrokes());
                    let context = binding.predicate().map(|p| format!("{p:?}")).unwrap_or_default();
                    assert!(seen.insert((key.clone(), context.clone())), "{key} 在 {context:?} 里重复绑定（{}）", shortcut.id);
                }
            }
            // 生成的全部绑定 = 各项生成的绑定之和：bind_keys 不另外手写绑定。
            assert_eq!(key_bindings_for(mac).len(), SHORTCUTS.iter().map(|s| bindings_of(s, mac).len()).sum::<usize>());
        }
    }

    #[test]
    fn keyspace_workbench_has_its_own_group_and_is_preselected() {
        let items: Vec<_> = SHORTCUTS.iter().filter(|shortcut| shortcut.group == "keyspace").map(|shortcut| shortcut.id).collect();
        assert_eq!(items, ["keyspace-filter", "keyspace-exec", "keyspace-complete", "keyspace-history", "keyspace-dismiss"]);
        for shortcut in SHORTCUTS.iter().filter(|shortcut| shortcut.group == "keyspace") {
            for locale in [crate::i18n::Locale::ZhCn, crate::i18n::Locale::En] {
                assert!(crate::i18n::static_text(locale, shortcut.label_key).is_some(), "{} 缺文案", shortcut.id);
            }
        }
        assert!(crate::i18n::static_text(crate::i18n::Locale::En, "ui.help.keyspace").is_some());
        assert_eq!(group_for_workbench(super::super::FocusTarget::Editor, Some("keyspace")), "editor", "编辑器焦点仍预选编辑器");
        assert_eq!(group_for_workbench(super::super::FocusTarget::Sidebar, Some("structure")), "explorer");
        assert_ne!(group_for_workbench(super::super::FocusTarget::Editor, None), "keyspace");
        assert_eq!(group_for_workbench(super::super::FocusTarget::Palette, Some("keyspace")), "keyspace", "键空间工作台预选键空间分组");
        assert_eq!(group_for_workbench(super::super::FocusTarget::Palette, None), "global");
    }

    #[test]
    fn keystrokes_follow_the_platform_modifier() {
        assert_eq!(keystrokes("Mod+Shift+Enter", true), ["cmd-shift-enter"]);
        assert_eq!(keystrokes("Mod+Shift+Enter", false), ["ctrl-shift-enter"]);
        assert_eq!(keystrokes("Control+Tab", true), ["ctrl-tab"]);
        assert_eq!(keystrokes("Ctrl+Y / Ctrl+Shift+Z", false), ["ctrl-y", "ctrl-shift-z"]);
        assert_eq!(keystrokes("Esc", true), ["escape"]);
        assert_eq!(keystrokes("?", true), ["?"]);
        assert!(keystrokes("↑ ↓ ← →", true).is_empty());
        assert!(keystrokes("Alt+1…9", false).is_empty());
    }

    #[test]
    fn mac_shows_symbols_and_other_platforms_spell_modifiers() {
        assert_eq!(display_chord_for("Mod+Alt+Shift+F", true), "⌘⌥⇧F");
        assert_eq!(display_chord_for("Mod+Shift+Enter", true), "⌘⇧Enter");
        assert_eq!(display_chord_for("Control+Tab", true), "⌃Tab");
        assert_eq!(display_chord_for("Mod+/", true), "⌘/");
        assert_eq!(display_chord_for("Mod+Shift+Enter", false), "Ctrl+Shift+Enter");
        assert_eq!(display_chord_for("Mod+Alt+Enter", false), "Ctrl+Alt+Enter");
        assert_eq!(display_chord_for("Control+Shift+Tab", false), "Ctrl+Shift+Tab");
        for shortcut in SHORTCUTS {
            let mac = display_chord_for(shortcut.chord_for(true), true);
            assert!(!mac.contains("Mod") && !mac.contains("Ctrl+") && !mac.contains("Alt+") && !mac.contains("Shift+"), "{}: {mac}", shortcut.id);
            let other = display_chord_for(shortcut.chord_for(false), false);
            assert!(!other.contains("Mod") && !other.contains('⌘') && !other.contains('⌥') && !other.contains('⇧'), "{}: {other}", shortcut.id);
        }
    }

    #[test]
    fn search_matches_action_names_and_keys_in_any_spelling() {
        let comment = shortcut("toggle-comment").unwrap();
        assert!(matches(comment, "注释 / 取消注释", "注释"));
        assert!(matches(comment, "Comment / uncomment", "COMMENT"));
        for query in ["⌘/", "Mod+/", "ctrl+/", "Ctrl /", "cmd+/", "command+/"] {
            assert!(matches(comment, "", query), "{query}");
        }
        let format = shortcut("format").unwrap();
        assert!(matches(format, "", "⌘⇧F"));
        assert!(matches(format, "", "ctrl+shift+f"));
        assert!(!matches(format, "格式化", "注释"));
        assert!(matches(format, "格式化", "  "), "空查询列出全部");
    }

    #[test]
    fn search_hits_are_located_for_highlighting() {
        let label = "注释 / 取消注释";
        assert_eq!(label_match(label, "注释"), Some((0, "注释".len())));
        assert_eq!(label_match("Comment / uncomment", "UNCOMMENT"), Some((10, 19)));
        assert_eq!(label_match(label, "  "), None);
        assert_eq!(label_match("格式化", "注释"), None);

        let comment = shortcut("toggle-comment").unwrap();
        assert_eq!(chord_match(comment, "注释", true), None, "按动作名命中时按键不高亮");
        // macOS 显示 ⌘/：符号、文字写法都定位到同一段。
        for query in ["⌘/", "cmd+/", "Mod+/", "ctrl /", "command+/"] {
            assert_eq!(chord_match(comment, query, true), Some((0, "⌘/".len())), "{query}");
        }
        assert_eq!(chord_match(comment, "/", true), Some(("⌘".len(), "⌘/".len())));
        // 其它平台显示 Ctrl+/。
        assert_eq!(chord_match(comment, "ctrl+/", false), Some((0, 6)));
        assert_eq!(chord_match(comment, "⌘/", false), Some((0, 6)));
        let format = shortcut("format").unwrap();
        assert_eq!(chord_match(format, "shift+f", false), Some((5, 12)), "Ctrl+Shift+F 里的 Shift+F");
        assert_eq!(chord_match(format, "⇧F", true), Some(("⌘".len(), "⌘⇧F".len())));
    }

    #[test]
    fn command_chords_come_from_the_registry() {
        assert_eq!(command_chord("open-file"), Some("Mod+O"));
        assert_eq!(command_chord("execute-query"), Some("Mod+Enter"));
        assert_eq!(command_chord("sidebar"), Some("Mod+B"));
        assert_eq!(command_chord("settings"), Some("Mod+,"));
        assert_eq!(command_chord("help"), Some("?"));
        assert_eq!(command_chord("history"), None);
    }

    /// R5：覆盖层只改写生效组合键与它生成的绑定；出厂组合键与只展示条目不受影响。
    #[test]
    fn overrides_replace_the_effective_chord_and_leave_the_factory_one_alone() {
        let mut overrides = Overrides::default();
        overrides.set("run-selection", "Mod+Alt+R", false);
        let run = shortcut("run-selection").unwrap();
        assert_eq!(chord_with(run, false, Some(&overrides)), "Mod+Alt+R");
        assert_eq!(chord_with(run, true, Some(&overrides)), "Mod+Enter", "另一个平台仍是出厂组合键");
        assert_eq!(run.factory_chord_for(false), "Mod+Enter");
        assert_eq!(keystrokes(chord_with(run, false, Some(&overrides)), false), ["ctrl-alt-r"]);
        assert_eq!(bindings_of_with(run, false, Some(&overrides)).len(), 1, "覆盖后的组合键照常生成绑定");
        assert_eq!(bindings_of_with(run, false, None).len(), 1);
        // 只展示条目与面板里的条目 id 不变。
        let undo = shortcut("undo").unwrap();
        assert_eq!(chord_with(undo, false, Some(&overrides)), "Mod+Z");
        assert!(!undo.rebindable());
        assert!(run.rebindable());
    }

    /// R5：每一条可重绑条目改到某个空闲组合键后都真的产生绑定，并且绑的是新组合键；
    /// 原组合键（以及块注释的固定别名）不再有绑定。
    #[test]
    fn every_rebindable_entry_binds_the_new_chord_after_a_rebind() {
        for mac in [true, false] {
            let new_key = if mac { "cmd-alt-q" } else { "ctrl-alt-q" };
            let typed = gpui_kit::Keystroke::parse(new_key).expect("新组合键可解析");
            for shortcut in SHORTCUTS.iter().filter(|shortcut| shortcut.rebindable()) {
                let mut overrides = Overrides::default();
                overrides.set(shortcut.id, "Mod+Alt+Q", mac);
                let bound = bindings_of_with(shortcut, mac, Some(&overrides));
                assert!(!bound.is_empty(), "{} 改绑后没有生成绑定（mac={mac}）", shortcut.id);
                for binding in &bound {
                    assert_eq!(binding.match_keystrokes(std::slice::from_ref(&typed)), Some(false), "{} 改绑后的绑定不认新组合键", shortcut.id);
                }
                // 原组合键与固定别名都不再有绑定（运行时由 apply 注册遮蔽绑定盖住它们）。
                for (key, _) in binding_pairs_with(shortcut, shortcut.factory_chord_for(mac), mac, false) {
                    let factory = gpui_kit::Keystroke::parse(intern(key.clone())).expect("出厂按键可解析");
                    assert!(
                        !bound.iter().any(|binding| binding.match_keystrokes(std::slice::from_ref(&factory)) == Some(false)),
                        "{} 改绑后出厂按键 {key} 仍有绑定",
                        shortcut.id
                    );
                }
            }
        }
        // 块注释的固定别名：出厂时存在，改绑后不再绑定这个动作。
        let block = shortcut("toggle-block-comment").unwrap();
        for mac in [true, false] {
            let alias = if mac { "cmd-?" } else { "ctrl-?" };
            let mut overrides = Overrides::default();
            overrides.set("toggle-block-comment", "Mod+Alt+Q", mac);
            let alias_keystroke = gpui_kit::Keystroke::parse(intern(alias.to_owned())).unwrap();
            assert!(bindings_of_with(block, mac, None).iter().any(|binding| binding.match_keystrokes(std::slice::from_ref(&alias_keystroke)) == Some(false)), "出厂时别名在（mac={mac}）");
            assert!(
                !bindings_of_with(block, mac, Some(&overrides)).iter().any(|binding| binding.match_keystrokes(std::slice::from_ref(&alias_keystroke)) == Some(false)),
                "改绑后别名仍触发块注释（mac={mac}）"
            );
        }
        // 重做与替换：出厂绑定与平台和具体按键绑定，改绑后用通用函数，任何平台都有绑定。
        for id in ["redo", "replace"] {
            let shortcut = shortcut(id).unwrap();
            for mac in [true, false] {
                let mut overrides = Overrides::default();
                overrides.set(id, "Mod+Alt+Q", mac);
                let bound = bindings_of_with(shortcut, mac, Some(&overrides));
                assert_eq!(bound.len(), 1, "{id} 改绑后应当正好一条绑定（mac={mac}）");
                let expected = if id == "redo" { "Input" } else { EDITOR_CONTEXT };
                assert_eq!(bound[0].predicate().map(|predicate| predicate.to_string()).as_deref(), Some(expected), "{id} 保留自己的上下文");
            }
        }
    }

    /// R5：遮蔽绑定沿用被停用绑定的上下文谓词；谓词文本往返后与原来等价。
    #[test]
    fn shadow_bindings_keep_the_predicate_of_the_binding_they_cover() {
        for mac in [true, false] {
            for shortcut in SHORTCUTS {
                for (key, binding) in binding_pairs_with(shortcut, shortcut.factory_chord_for(mac), mac, false) {
                    let text = binding.predicate().map(|predicate| predicate.to_string());
                    let shadow = KeyBinding::new(intern(key.clone()), Suppressed, text.as_deref().map(|text| intern(text.to_owned())));
                    assert_eq!(shadow.predicate(), binding.predicate(), "{} 的遮蔽绑定谓词不一致", shortcut.id);
                    assert_eq!(shadow.action().name(), "rillsql_keymap::Suppressed");
                }
            }
        }
    }

    /// R5：遮蔽绑定与 Unbind 标记注册在正确的按键上：记录下来的按键串重新解析后与原绑定是同一组按键。
    /// 两个平台的写法都核对（含 macOS 的 cmd-?），按各自的宿主系统往返。
    #[test]
    fn recorded_key_strings_round_trip_on_both_platforms() {
        for (mac, os) in [(true, gpui_kit::OperatingSystem::Mac), (false, gpui_kit::OperatingSystem::Windows)] {
            // 注册表在这个平台上生成的每一条绑定：记录下来的按键串重新解析后与绑定本身一致。
            for shortcut in SHORTCUTS {
                for (key, binding) in binding_pairs_with(shortcut, shortcut.factory_chord_for(mac), mac, false) {
                    let reparsed = gpui_kit::Keystroke::parse(intern(key.clone())).unwrap_or_else(|err| panic!("{} 的按键串 {key} 重新解析失败：{err}", shortcut.id));
                    assert_eq!(reparsed, *binding.keystrokes()[0].inner(), "{} 的按键串 {key} 往返后不是同一个按键", shortcut.id);
                }
            }
            // 常见写法：unparse 之后再 parse 得到同一个按键（修饰键的书写顺序会变，按键本身不会变），
            // 遮蔽绑定与 Unbind 标记因此不会落到别的按键上。
            for spelling in ["ctrl-?", "cmd-?", "ctrl-shift-/", "cmd-shift-/", "?", "ctrl-alt-q", "cmd-alt-q", "alt-1", "escape", "ctrl-enter", "cmd-enter", "ctrl-.", "cmd-."] {
                let parsed = gpui_kit::Keystroke::parse(intern(spelling.to_owned())).unwrap_or_else(|err| panic!("{spelling} 解析失败：{err}"));
                let back = parsed.unparse(os);
                let again = gpui_kit::Keystroke::parse(intern(back.clone())).unwrap_or_else(|err| panic!("{back} 重新解析失败：{err}"));
                assert_eq!(again, parsed, "{spelling} 往返成 {back} 后不是同一个按键");
            }
        }
    }

    /// R5：不变式「保存之后不能有两条条目注册同一个按键」只看真正注册出去的绑定：
    /// 只展示且不绑定任何按键的条目不算占用（它们的组合键只是面板上的展示）；
    /// 占用方是可重绑命令时归为命令冲突，是只展示但确实绑定按键的条目时归为只展示冲突。
    #[test]
    fn collision_counts_only_bindings_that_are_actually_registered() {
        let empty = Overrides::default();
        // 出厂状态下任何可重绑条目写回出厂组合键都不会相撞：注册表里没有两条绑定占着同一个按键。
        for shortcut in SHORTCUTS.iter().filter(|shortcut| shortcut.rebindable()) {
            for mac in [true, false] {
                let factory = shortcut.factory_chord_for(mac);
                assert_eq!(collision(shortcut.id, mac, &layer_after(shortcut.id, factory, mac, &empty)), None, "{} 的出厂组合键在出厂状态下与别的条目同键（mac={mac}）", shortcut.id);
            }
        }
        // 另一条命令的改绑占着出厂键：冲突并说明是哪一条命令。
        let mut taken = Overrides::default();
        taken.set("quick-open", "Mod+K", false);
        assert_eq!(collision("command-palette", false, &taken), Some(ChordProblem::Command("quick-open".into())));
        // 占用方恢复默认之后不再冲突。
        taken.remove("quick-open", false);
        assert_eq!(collision("command-palette", false, &taken), None);
        // 合成表：只展示但确实绑定按键的条目（nth-tab 的固定 Alt+1…9）占着出厂键时同样冲突，归类为只展示。
        let synthetic = [
            Shortcut::new("probe", "global", "Alt+1", "shell.shortcuts.nthTab").binds(&[|key: &'static str, _: bool| Some(KeyBinding::new(key, CommandPalette, None))]),
            Shortcut::new("nth-tab", "global", "Alt+1…9", "shell.shortcuts.nthTab"),
        ];
        assert_eq!(collision_in(&synthetic, "probe", false, &empty), Some(ChordProblem::Display("nth-tab".into())));
    }

    /// R5：保存之后不能有两条条目注册同一个按键——多按法、写回出厂组合键、单项恢复默认都走这一个不变式。
    /// 审查方场景：命令面板让出 Mod+K，快速打开占用 Mod+K，再在命令面板的表单里填 `Mod+K / Mod+Alt+K`
    /// （两个按法都落在自己的出厂键与当前生效键之内，整串又不是出厂组合键）——必须拒绝并说明占用方。
    #[test]
    fn multi_stroke_write_back_is_rejected_when_another_command_occupies_a_key() {
        let mut taken = Overrides::default();
        taken.set("command-palette", "Mod+Alt+K", false);
        taken.set("quick-open", "Mod+K", false);
        assert_eq!(
            validate_override("command-palette", "Mod+K / Mod+Alt+K", false, &taken),
            Err(ChordProblem::Command("quick-open".into())),
            "多按法写回没有被拒绝"
        );
        // 写回当前生效的组合键没有任何变化，不算冲突。
        assert_eq!(validate_override("command-palette", "Mod+Alt+K", false, &taken), Ok("Mod+Alt+K".to_owned()));
        // 没有别的条目占着这两个按键时，多按法可以保存。
        let mut alone = Overrides::default();
        alone.set("command-palette", "Mod+Alt+K", false);
        assert_eq!(validate_override("command-palette", "Mod+K / Mod+Alt+K", false, &alone), Ok("Mod+K / Mod+Alt+K".to_owned()));
    }

    /// R5：性质式检查——对注册表里每一条可重绑条目与一组候选组合键（出厂、当前生效、出厂 ∪ 当前生效的多按法），
    /// 校验一旦接受，保存之后的覆盖层里就不能有别的条目注册同一个按键。
    #[test]
    fn validation_never_accepts_a_candidate_that_would_collide_after_the_save() {
        for mac in [true, false] {
            for shortcut in SHORTCUTS.iter().filter(|shortcut| shortcut.rebindable()) {
                let factory = shortcut.factory_chord_for(mac);
                let mut own_layer = Overrides::default();
                own_layer.set(shortcut.id, "Mod+Alt+Q", mac);
                let own = "Mod+Alt+Q";
                let multi = format!("{factory} / {own}");
                for (chord, layer) in [(factory, &Overrides::default()), (own, &own_layer), (multi.as_str(), &own_layer)] {
                    let Ok(normalized) = validate_override(shortcut.id, chord, mac, layer) else { continue };
                    let next = layer_after(shortcut.id, &normalized, mac, layer);
                    assert_eq!(collision(shortcut.id, mac, &next), None, "{} 接受了 {chord}，保存后与别的条目同键", shortcut.id);
                }
            }
        }
    }

    /// R5：把组合键写回出厂值（改绑表单里的保存）与单项恢复默认走同一判定：
    /// 表单的即时校验同样拒绝被占用的出厂组合键，并说明是哪一条命令。
    #[test]
    fn writing_the_factory_chord_back_is_validated_like_a_restore() {
        let empty = Overrides::default();
        for mac in [true, false] {
            for shortcut in SHORTCUTS.iter().filter(|shortcut| shortcut.rebindable()) {
                let factory = shortcut.factory_chord_for(mac);
                let normalized = validate_override(shortcut.id, factory, mac, &empty)
                    .unwrap_or_else(|problem| panic!("{} 的出厂组合键 {factory} 在出厂状态下被拒：{problem:?}", shortcut.id));
                assert!(is_factory_chord(shortcut.id, &normalized, mac), "{} 归一成 {normalized}，与出厂 {factory} 不是同一组按键", shortcut.id);
            }
        }
        // 命令面板让出 Mod+K，快速打开占用 Mod+K，再把命令面板写回 Mod+K。
        let mut taken = Overrides::default();
        taken.set("command-palette", "Mod+Alt+K", false);
        taken.set("quick-open", "Mod+K", false);
        assert_eq!(validate_override("command-palette", "Mod+K", false, &taken), Err(ChordProblem::Command("quick-open".into())));
        // 写回当前生效的组合键没有任何变化，不算冲突。
        assert_eq!(validate_override("command-palette", "Mod+Alt+K", false, &taken), Ok("Mod+Alt+K".to_owned()));
        // 占用方恢复默认之后可以写回出厂组合键。
        taken.remove("quick-open", false);
        assert_eq!(validate_override("command-palette", "Mod+K", false, &taken), Ok("Mod+K".to_owned()));
    }

    /// R5：录入的组合键先归一成注册表写法；认不出的修饰键、按键名与空串都算无法解析。
    #[test]
    fn typed_chords_are_normalized_before_they_are_stored() {
        assert_eq!(normalize_chord("ctrl+alt+r").as_deref(), Some("Ctrl+Alt+R"));
        assert_eq!(normalize_chord("  mod + shift + enter ").as_deref(), Some("Mod+Shift+Enter"));
        assert_eq!(normalize_chord("esc").as_deref(), Some("Esc"));
        assert_eq!(normalize_chord("f6").as_deref(), Some("F6"));
        assert_eq!(normalize_chord("mod+/").as_deref(), Some("Mod+/"));
        assert_eq!(normalize_chord("ctrl+y / ctrl+shift+z").as_deref(), Some("Ctrl+Y / Ctrl+Shift+Z"));
        assert_eq!(normalize_chord(""), None);
        assert_eq!(normalize_chord("Hyper+R"), None);
        assert_eq!(normalize_chord("Ctrl+"), None);
        assert_eq!(normalize_chord("Ctrl+Shift"), None, "修饰键自己不能当按键");
    }

    /// R5：三类冲突与无修饰键的普通字符键都被拒绝并说明对象；条目自己的出厂组合键不算冲突。
    #[test]
    fn conflicts_are_rejected_and_name_the_other_entry() {
        let empty = Overrides::default();
        for mac in [true, false] {
            // 与另一个可重绑命令相同。
            assert_eq!(validate_override("run-current", "Mod+K", mac, &empty), Err(ChordProblem::Command("command-palette".into())));
            // 与只展示条目相同。
            assert_eq!(validate_override("run-current", "Mod+Z", mac, &empty), Err(ChordProblem::Display("undo".into())));
            assert_eq!(validate_override("run-current", "Mod+A", mac, &empty), Err(ChordProblem::Display("select-all-cells".into())));
            // 与输入框内建按键相同。
            assert_eq!(validate_override("run-current", "Backspace", mac, &empty), Err(ChordProblem::Input("backspace".into())));
            assert_eq!(validate_override("run-current", "Mod+.", mac, &empty), Err(ChordProblem::Command("request-cancel".into())), "与其它命令的冲突先于输入框内建报告");
            // 不含修饰键的普通字符键（功能键除外）。
            assert_eq!(validate_override("run-current", "k", mac, &empty), Err(ChordProblem::PlainKey("K".into())));
            assert_eq!(validate_override("run-current", "Shift+/", mac, &empty), Err(ChordProblem::PlainKey("Shift+/".into())), "只带 Shift 仍然会抢走输入");
            assert_eq!(validate_override("run-current", "Space", mac, &empty), Err(ChordProblem::PlainKey("Space".into())));
            // 无法解析、未知条目、只展示条目。
            assert_eq!(validate_override("run-current", "Hyper+R", mac, &empty), Err(ChordProblem::Unparsable("Hyper+R".into())));
            assert_eq!(validate_override("nope", "Mod+Alt+R", mac, &empty), Err(ChordProblem::Unknown("nope".into())));
            assert_eq!(validate_override("undo", "Mod+Alt+R", mac, &empty), Err(ChordProblem::DisplayOnly("undo".into())));
            // 未被占用的组合键通过，并按注册表写法存。
            assert_eq!(validate_override("run-current", "ctrl+alt+r", mac, &empty), Ok("Ctrl+Alt+R".to_owned()));
            assert_eq!(validate_override("run-current", "F8", mac, &empty), Ok("F8".to_owned()), "功能键不算普通字符键");
            // 写回自己的出厂组合键不是冲突（出厂绑定本来就与输入框内建重叠）。
            assert_eq!(validate_override("run-selection", "Mod+Enter", mac, &empty), Ok("Mod+Enter".to_owned()));
        }
        // 已经改绑过的条目：别的命令不能再占用它的新按键，写回它当前的组合键不算冲突。
        let mut used = Overrides::default();
        used.set("run-selection", "Mod+Alt+R", false);
        assert_eq!(validate_override("run-current", "Mod+Alt+R", false, &used), Err(ChordProblem::Command("run-selection".into())));
        assert_eq!(validate_override("run-selection", "mod+alt+r", false, &used), Ok("Mod+Alt+R".to_owned()));
    }

    /// R5：每条可重绑条目都接受自己的出厂组合键——恢复默认永远走得通，不会被自己的历史绑定卡住；
    /// 归一后的写法与出厂组合键是同一组按键（`Ctrl+` 与 `Control+` 等价），不留下多余的覆盖。
    #[test]
    fn every_rebindable_entry_accepts_its_own_factory_chord() {
        for mac in [true, false] {
            for shortcut in SHORTCUTS.iter().filter(|shortcut| shortcut.rebindable()) {
                let factory = shortcut.factory_chord_for(mac);
                let normalized = validate_override(shortcut.id, factory, mac, &Overrides::default())
                    .unwrap_or_else(|problem| panic!("{} 的出厂组合键 {factory} 被拒：{problem:?}", shortcut.id));
                assert!(is_factory_chord(shortcut.id, &normalized, mac), "{} 归一成 {normalized}，与出厂 {factory} 不是同一组按键", shortcut.id);
            }
        }
    }

    /// 出厂键让位只让撞上的那一个按法：其余按法照常；固定别名也让；修饰键写法的先后不影响比较。
    #[test]
    fn a_factory_chord_yields_only_the_variant_that_is_taken() {
        let keys = |id: &str, mac: bool, layer: &Overrides| pairs_of_with(shortcut(id).unwrap(), mac, Some(layer)).into_iter().map(|(key, _)| key).collect::<Vec<_>>();
        let mut layer = Overrides::default();
        layer.set("explain", "Ctrl+Shift+Z", false);
        assert_eq!(chord_with(shortcut("redo").unwrap(), false, Some(&layer)), "Ctrl+Y");
        assert!(yielded_to(shortcut("redo").unwrap(), false, Some(&layer)).is_none(), "还有一个按法，不算没有绑定");
        assert_eq!(chord_with(shortcut("redo").unwrap(), true, Some(&layer)), "Mod+Shift+Z", "另一个平台不受影响");

        let mut layer = Overrides::default();
        layer.set("explain", "Ctrl+?", false);
        assert_eq!(chord_with(shortcut("toggle-block-comment").unwrap(), false, Some(&layer)), "Mod+Shift+/");
        assert_eq!(keys("toggle-block-comment", false, &layer).len(), 1, "别名让出去，主键还在");

        let mut layer = Overrides::default();
        layer.set("explain", "Shift+Alt+L", false);
        assert_eq!(chord_with(shortcut("reveal-active-tab").unwrap(), false, Some(&layer)), "");
        assert!(keys("reveal-active-tab", false, &layer).is_empty());
        assert_eq!(yielded_to(shortcut("reveal-active-tab").unwrap(), false, Some(&layer)).map(|owner| owner.id), Some("explain"));
        // 自己改绑到别处以后不再是“没有绑定”。
        layer.set("reveal-active-tab", "Mod+Alt+6", false);
        assert_eq!(chord_with(shortcut("reveal-active-tab").unwrap(), false, Some(&layer)), "Mod+Alt+6");
        assert!(yielded_to(shortcut("reveal-active-tab").unwrap(), false, Some(&layer)).is_none());
    }

    /// R5：只展示条目都有原因文案，四个分组与外壳各有一条。
    #[test]
    fn every_display_only_entry_has_a_reason() {
        for shortcut in SHORTCUTS.iter().filter(|shortcut| !shortcut.rebindable()) {
            let reason = display_only_reason(shortcut);
            for locale in [crate::i18n::Locale::ZhCn, crate::i18n::Locale::En] {
                assert!(crate::i18n::static_text(locale, reason).is_some(), "{} 缺原因文案", shortcut.id);
            }
            assert_eq!(display_only_reason(shortcut), display_only_reason(shortcut));
        }
        assert_eq!(display_only_reason(shortcut("undo").unwrap()), "ui.settings.keyOnlyInput");
        assert_eq!(display_only_reason(shortcut("move-cells").unwrap()), "ui.settings.keyOnlyTable");
        assert_eq!(display_only_reason(shortcut("explorer-move").unwrap()), "ui.settings.keyOnlyExplorer");
        assert_eq!(display_only_reason(shortcut("keyspace-filter").unwrap()), "ui.settings.keyOnlyKeyspace");
        assert_eq!(display_only_reason(shortcut("nth-tab").unwrap()), "ui.settings.keyOnlyShell");
    }
}
