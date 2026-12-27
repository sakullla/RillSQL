//! Shell state shared by the GPUI window and headless tests.
//! Command ids and dictionary keys follow the existing Vue shell.

#![cfg_attr(not(test), allow(dead_code))]

use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locale {
    ZhCn,
    En,
}

impl Locale {
    pub fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::En => "en",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemePreference {
    Light,
    Dark,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedTheme {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Density {
    Compact,
    Standard,
    Relaxed,
}

impl Density {
    /// 三档密度的唯一尺寸来源：模型布局与实际绘制都读这一份。
    pub fn metrics(self) -> crate::ui::kit::Metrics {
        match self {
            Self::Compact => crate::ui::kit::Metrics::compact(),
            Self::Standard => crate::ui::kit::Metrics::standard(),
            Self::Relaxed => crate::ui::kit::Metrics::relaxed(),
        }
    }

    pub fn row_height(self) -> i32 {
        self.metrics().row_h as i32
    }

    pub fn control_padding(self) -> i32 {
        self.metrics().pad as i32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusTarget {
    Editor,
    Grid,
    Palette,
    Sidebar,
    Settings,
    /// 连接启动台（连接页）自己的区域：模态关闭后无处可还时落在这里。
    Connections,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppPage {
    Workspace,
    Connections,
    History,
    Settings,
    Structure,
    Compare,
    Diagram,
}

/// 一个对象的完整目标身份：连接、库、模式、对象名与引擎。
/// 显示名只用于展示；工作项去重、对象动作以及对比/交换入口都从这一份值取目标，
/// 同连接同名或跨连接同名对象因此不会串到别处。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectTarget {
    pub connection_id: String,
    pub connection_name: String,
    pub database: String,
    pub schema: String,
    pub name: String,
    pub engine: String,
    pub environment: String,
}

impl ObjectTarget {
    pub fn new(
        connection_id: impl Into<String>,
        connection_name: impl Into<String>,
        database: impl Into<String>,
        schema: impl Into<String>,
        name: impl Into<String>,
        engine: impl Into<String>,
        environment: impl Into<String>,
    ) -> Self {
        Self {
            connection_id: connection_id.into(),
            connection_name: connection_name.into(),
            database: database.into(),
            schema: schema.into(),
            name: name.into(),
            engine: engine.into(),
            environment: environment.into(),
        }
    }

    /// 工作项与命令串共用的稳定格式，字段顺序为
    /// connection | name | database | schema | object | engine | env。
    pub fn spec(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            self.connection_id,
            self.connection_name,
            self.database,
            self.schema,
            self.name,
            self.engine,
            self.environment
        )
    }

    /// 解析规格；连接与对象名缺失时不是有效目标，不能拿来当“当前对象”。
    pub fn parse(spec: &str) -> Option<Self> {
        let parts: Vec<&str> = spec.split('|').collect();
        if parts.len() < 6 {
            return None;
        }
        let part = |index: usize| parts.get(index).map(|text| text.trim()).unwrap_or_default();
        let connection_id = part(0);
        let name = part(4);
        if connection_id.is_empty() || name.is_empty() {
            return None;
        }
        Some(Self {
            connection_id: connection_id.to_owned(),
            connection_name: part(1).to_owned(),
            database: part(2).to_owned(),
            schema: part(3).to_owned(),
            name: name.to_owned(),
            engine: part(5).to_owned(),
            environment: part(6).to_owned(),
        })
    }

    /// 身份段决定“是不是同一个对象”；连接名与环境只用于展示。
    pub fn same_target(&self, other: &Self) -> bool {
        self.connection_id == other.connection_id
            && self.database == other.database
            && self.schema == other.schema
            && self.name == other.name
    }

    /// 目录里的一条对象是否就是这个目标。规格里空的 schema 段视为通配，
    /// 因为 MySQL/MariaDB 的目标规格不带 schema。
    pub fn matches_parts(&self, connection_id: &str, database: &str, schema: &str, name: &str) -> bool {
        self.connection_id == connection_id
            && self.database == database
            && self.name == name
            && (self.schema.is_empty() || schema.is_empty() || self.schema == schema)
    }

    pub fn is_relational(&self) -> bool {
        crate::adapters::is_relational_named(&self.engine)
    }

    /// 库.模式.对象 · 连接：菜单、命令面板和对比入口共用同一段展示文本。
    pub fn path(&self) -> String {
        let mut scope = self.database.clone();
        if !self.schema.is_empty() {
            if !scope.is_empty() {
                scope.push('.');
            }
            scope.push_str(&self.schema);
        }
        // 只有连接/库范围（没有具体对象）时不留一个悬空的点：显示 "shop · Atlas" 而不是 "shop. · Atlas"。
        let mut path = match (scope.is_empty(), self.name.is_empty()) {
            (true, _) => self.name.clone(),
            (false, true) => scope,
            (false, false) => format!("{scope}.{}", self.name),
        };
        let owner = if self.connection_name.is_empty() { &self.connection_id } else { &self.connection_name };
        if !owner.is_empty() {
            path.push_str(" · ");
            path.push_str(owner);
        }
        path
    }
}

/// 侧栏底部固定的全局入口。对象、查询、历史在侧栏的切换条上；低频能力走命令面板与上下文菜单。
pub const SIDEBAR_FOOTER: [&str; 2] = ["activity-connections", "activity-settings"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilePrompt {
    Open,
    Save { suggested_name: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    ApplyTheme,
    RefreshMenus,
    PromptOpen,
    PromptSave,
    FocusEditor,
    ShowCompletions,
    ToggleComment,
    FormatSql,
    ExplainSql,
    ExecuteSelection,
    ExecuteCurrent,
    CopyRegion,
    CopySqlValue,
    EditCell,
    CancelEdit,
    CommitEdit,
    MarkDelete,
    SelectAllCells,
}

pub struct CommandSpec {
    pub id: &'static str,
    pub label_key: &'static str,
    pub icon: &'static str,
}

impl CommandSpec {
    /// 组合键来自快捷键注册表，命令表不另写。
    pub fn chord(&self) -> Option<&'static str> {
        super::keymap::command_chord(self.id)
    }
}

pub use super::keymap::{Shortcut, SHORTCUTS};

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec { id: "new-query", label_key: "shell.command.newQuery", icon: "code" },
    CommandSpec { id: "open-file", label_key: "shell.command.openFile", icon: "file" },
    CommandSpec { id: "execute-query", label_key: "shell.command.execute", icon: "play" },
    CommandSpec { id: "open-structure", label_key: "shell.command.newStructure", icon: "table" },
    CommandSpec { id: "compare", label_key: "shell.command.compare", icon: "table" },
    CommandSpec { id: "open-admin", label_key: "ui.tool.admin", icon: "database" },
    CommandSpec { id: "open-exchange", label_key: "shell.command.openExchange", icon: "arrow-down-up" },
    CommandSpec { id: "new-connection", label_key: "shell.command.newConnection", icon: "plus" },
    CommandSpec { id: "history", label_key: "shell.command.history", icon: "history" },
    CommandSpec { id: "save-query", label_key: "shell.command.saveQuery", icon: "file" },
    CommandSpec { id: "saved-queries", label_key: "shell.command.savedQueries", icon: "code" },
    CommandSpec { id: "connections", label_key: "shell.command.connections", icon: "database" },
    CommandSpec { id: "settings", label_key: "shell.command.settings", icon: "sliders" },
    CommandSpec { id: "sidebar", label_key: "shell.command.toggleSidebar", icon: "sidebar" },
    CommandSpec { id: "split-move-tab", label_key: "shell.command.splitMoveTab", icon: "sidebar" },
    CommandSpec { id: "split-focus-other", label_key: "shell.command.splitFocusOther", icon: "sidebar" },
    CommandSpec { id: "reveal-active-tab", label_key: "shell.command.revealActiveTab", icon: "sidebar" },
    CommandSpec { id: "toggle-pin-object", label_key: "shell.command.togglePinObject", icon: "sidebar" },
    CommandSpec { id: "theme-light", label_key: "shell.command.themeLight", icon: "sun" },
    CommandSpec { id: "theme-dark", label_key: "shell.command.themeDark", icon: "moon" },
    CommandSpec { id: "theme-system", label_key: "shell.command.themeSystem", icon: "monitor" },
    CommandSpec { id: "help", label_key: "shell.command.help", icon: "keyboard" },
    CommandSpec { id: "check-updates-show", label_key: "shell.command.checkUpdates", icon: "download" },
    CommandSpec { id: "query-view:diagnostic", label_key: "shell.command.showErrorDetails", icon: "code" },
];

pub struct ControlSpec {
    pub id: &'static str,
    pub role: &'static str,
    pub label_key: &'static str,
}

pub fn shared_controls() -> Vec<ControlSpec> {
    let mut controls: Vec<_> = COMMANDS
        .iter()
        .map(|command| ControlSpec {
            id: command.id,
            role: "Button",
            label_key: command.label_key,
        })
        .collect();
    controls.extend([
        ControlSpec { id: "editor", role: "TextArea", label_key: "shell.command.newQuery" },
        ControlSpec { id: "grid", role: "Grid", label_key: "shell.shortcuts.groupGrid" },
        ControlSpec { id: "palette", role: "Dialog", label_key: "shell.shortcuts.commandPalette" },
        ControlSpec { id: "density-compact", role: "Button", label_key: "shell.settings.densityCompact" },
        ControlSpec { id: "density-standard", role: "Button", label_key: "shell.settings.densityStandard" },
        ControlSpec { id: "density-relaxed", role: "Button", label_key: "shell.settings.densityRelaxed" },
    ]);
    controls
}

#[derive(Clone)]
pub struct Shell {
    pub locale: Locale,
    pub theme: ThemePreference,
    pub prefers_dark: bool,
    pub density: Density,
    pub focus: FocusTarget,
    focus_before_overlay: Option<FocusTarget>,
    pub palette_open: bool,
    pub palette_tables_only: bool,
    pub sidebar_open: bool,
    pub help_open: bool,
    pub page: AppPage,
    pub tab_index: usize,
    pub close_requests: u32,
    pub cancel_requests: u32,
    pub marked_delete: u32,
    pub pending_file: Option<FilePrompt>,
    pub opened_path: Option<PathBuf>,
    pub saved_path: Option<PathBuf>,
    pub dropped_paths: Vec<PathBuf>,
    pub rejected_drops: Vec<String>,
    pub last_command: Option<&'static str>,
}

impl Default for Shell {
    fn default() -> Self {
        Self {
            locale: Locale::ZhCn,
            theme: ThemePreference::System,
            prefers_dark: false,
            density: Density::Standard,
            focus: FocusTarget::Editor,
            focus_before_overlay: None,
            palette_open: false,
            palette_tables_only: false,
            sidebar_open: true,
            help_open: false,
            page: AppPage::Workspace,
            tab_index: 0,
            close_requests: 0,
            cancel_requests: 0,
            marked_delete: 0,
            pending_file: None,
            opened_path: None,
            saved_path: None,
            dropped_paths: Vec::new(),
            rejected_drops: Vec::new(),
            last_command: None,
        }
    }
}

impl Shell {
    pub fn resolved_theme(&self) -> ResolvedTheme {
        match self.theme {
            ThemePreference::Light => ResolvedTheme::Light,
            ThemePreference::Dark => ResolvedTheme::Dark,
            ThemePreference::System => {
                if self.prefers_dark {
                    ResolvedTheme::Dark
                } else {
                    ResolvedTheme::Light
                }
            }
        }
    }

    pub fn text(&self, key: &'static str) -> &'static str {
        translate(self.locale, key)
    }

    pub fn set_locale(&mut self, locale: Locale) -> Effect {
        self.locale = locale;
        Effect::RefreshMenus
    }

    pub fn set_density(&mut self, density: Density) {
        self.density = density;
    }

    pub fn set_prefers_dark(&mut self, prefers_dark: bool) -> Effect {
        self.prefers_dark = prefers_dark;
        Effect::ApplyTheme
    }

    /// 打开浮层之前的焦点区域；没有浮层时为 None。
    pub fn focus_before_overlay(&self) -> Option<FocusTarget> {
        self.focus_before_overlay
    }

    pub fn close_overlay(&mut self) {
        if self.palette_open || self.help_open {
            self.palette_open = false;
            self.palette_tables_only = false;
            self.help_open = false;
            if let Some(previous) = self.focus_before_overlay.take() {
                self.focus = previous;
            }
        }
    }

    pub fn command(id: &str) -> Option<&'static CommandSpec> {
        COMMANDS.iter().find(|command| command.id == id)
    }

    pub fn shortcut(id: &str) -> Option<&'static Shortcut> {
        SHORTCUTS.iter().find(|shortcut| shortcut.id == id)
    }

    pub fn dispatch(&mut self, id: &str) -> Option<Effect> {
        if let Some(command) = Self::command(id) {
            self.last_command = Some(command.id);
        } else if SHORTCUTS.iter().any(|shortcut| shortcut.id == id) {
            self.last_command = Some(shortcut_static_id(id)?);
        } else if id == "run-current" {
            self.last_command = Some("run-current");
        } else if id.starts_with("select-tab-") && id["select-tab-".len()..].parse::<usize>().is_ok_and(|n| (1..=9).contains(&n)) {
            self.last_command = Some("nth-tab");
        } else {
            return None;
        }
        Some(self.apply(id))
    }

    fn apply(&mut self, id: &str) -> Effect {
        match id {
            "command-palette" => self.open_palette(false),
            "quick-open" => self.open_palette(true),
            "new-query" => {
                self.page = AppPage::Workspace;
                self.focus = FocusTarget::Editor;
                Effect::FocusEditor
            }
            "execute-query" | "run-selection" => Effect::ExecuteSelection,
            "run-current" => Effect::ExecuteCurrent,
            "open-structure" => {
                self.page = AppPage::Structure;
                Effect::None
            }
            "compare" => {
                self.page = AppPage::Compare;
                Effect::None
            }
            "new-connection" | "connections" => {
                self.page = AppPage::Connections;
                self.focus = FocusTarget::Connections;
                Effect::None
            }
            "open-file" => {
                self.pending_file = Some(FilePrompt::Open);
                Effect::PromptOpen
            }
            "history" => {
                self.page = AppPage::History;
                Effect::None
            }
            "save-query" => {
                self.pending_file = Some(FilePrompt::Save {
                    suggested_name: "query.sql".into(),
                });
                Effect::PromptSave
            }
            "saved-queries" => {
                self.page = AppPage::History;
                Effect::None
            }
            "settings" | "open-settings" | "check-updates-show" => {
                self.page = AppPage::Settings;
                self.focus = FocusTarget::Settings;
                Effect::None
            }
            "sidebar" | "toggle-sidebar" => {
                self.sidebar_open = !self.sidebar_open;
                self.focus = FocusTarget::Sidebar;
                Effect::None
            }
            "theme-light" => {
                self.theme = ThemePreference::Light;
                Effect::ApplyTheme
            }
            "theme-dark" => {
                self.theme = ThemePreference::Dark;
                Effect::ApplyTheme
            }
            "theme-system" => {
                self.theme = ThemePreference::System;
                Effect::ApplyTheme
            }
            "help" | "shortcut-help" => {
                self.open_help();
                Effect::None
            }
            "close-tab" => {
                self.close_requests += 1;
                Effect::None
            }
            "next-tab" => {
                self.tab_index = self.tab_index.wrapping_add(1);
                Effect::None
            }
            "prev-tab" => Effect::None,
            "nth-tab" => Effect::None,
            id if id.starts_with("select-tab-") => {
                if let Some(n) = id["select-tab-".len()..].parse::<usize>().ok().filter(|n| (1..=9).contains(n)) {
                    self.tab_index = n - 1;
                }
                Effect::None
            }
            "explorer-search" => {
                self.sidebar_open = true;
                self.focus = FocusTarget::Sidebar;
                Effect::None
            }
            "request-cancel" => {
                self.cancel_requests += 1;
                Effect::None
            }
            "autocomplete" => Effect::ShowCompletions,
            "toggle-comment" | "toggle-block-comment" => Effect::ToggleComment,
            "format" => Effect::FormatSql,
            "explain" => Effect::ExplainSql,
            "leave-editor" => {
                self.focus = FocusTarget::Grid;
                Effect::None
            }
            "move-cells" => {
                self.focus = FocusTarget::Grid;
                Effect::None
            }
            "select-all-cells" => Effect::SelectAllCells,
            "edit-cell" => Effect::EditCell,
            "cancel-edit" => Effect::CancelEdit,
            "mark-delete" => {
                self.marked_delete += 1;
                Effect::MarkDelete
            }
            "commit" => Effect::CommitEdit,
            "copy-region" => Effect::CopyRegion,
            "copy-sql-value" => Effect::CopySqlValue,
            _ => Effect::None,
        }
    }

    fn open_palette(&mut self, tables_only: bool) -> Effect {
        if !self.palette_open && !self.help_open {
            self.focus_before_overlay = Some(self.focus);
        }
        self.help_open = false;
        self.palette_open = true;
        self.palette_tables_only = tables_only;
        self.focus = FocusTarget::Palette;
        Effect::None
    }

    fn open_help(&mut self) {
        if !self.palette_open && !self.help_open {
            self.focus_before_overlay = Some(self.focus);
        }
        self.palette_open = false;
        self.help_open = true;
        self.focus = FocusTarget::Palette;
    }

    pub fn note_opened(&mut self, path: PathBuf) {
        self.pending_file = None;
        self.opened_path = Some(path);
    }

    pub fn note_saved(&mut self, path: PathBuf) {
        self.pending_file = None;
        self.saved_path = Some(path);
    }

    pub fn note_drop(&mut self, path: PathBuf) {
        self.dropped_paths.push(path);
    }

    pub fn note_rejected_drop(&mut self, reason: String) {
        self.rejected_drops.push(reason);
    }
}

fn shortcut_static_id(id: &str) -> Option<&'static str> {
    SHORTCUTS.iter().find(|shortcut| shortcut.id == id).map(|shortcut| shortcut.id)
}

pub fn translate(locale: Locale, key: &'static str) -> &'static str {
    match locale {
        Locale::ZhCn => zh(key),
        Locale::En => en(key),
    }
    // 外壳表里没有的键（如“打开 SQLite 文件”）沿用共用字典。
    .or_else(|| {
        let locale = match locale {
            Locale::ZhCn => crate::i18n::Locale::ZhCn,
            Locale::En => crate::i18n::Locale::En,
        };
        crate::i18n::static_text(locale, key)
    })
    .unwrap_or(key)
}

fn zh(key: &str) -> Option<&'static str> {
    Some(match key {
        "shell.command.newQuery" => "新建查询",
        "shell.command.execute" => "执行",
        "shell.command.newStructure" => "新建表结构",
        "shell.command.compare" => "对比库",
        "ui.tool.admin" => "数据库管理",
        "shell.command.openExchange" => "导入 / 导出",
        "shell.command.newConnection" => "新建连接",
        "shell.command.history" => "查询历史",
        "shell.command.saveQuery" => "保存当前查询",
        "shell.command.savedQueries" => "保存的查询",
        "shell.command.connections" => "连接管理",
        "shell.command.settings" => "设置",
        "shell.command.toggleSidebar" => "显示 / 隐藏资源管理器",
        "shell.command.themeLight" => "切换到浅色主题",
        "shell.command.themeDark" => "切换到深色主题",
        "shell.command.themeSystem" => "主题跟随系统",
        "shell.command.help" => "键盘快捷键",
        "shell.command.checkUpdates" => "检查更新",
        "shell.command.quit" => "退出",
        "shell.menu.file" => "文件",
        "shell.menu.edit" => "编辑",
        "shell.menu.view" => "视图",
        "shell.menu.query" => "查询",
        "shell.theme.light" => "浅色",
        "shell.theme.dark" => "深色",
        "shell.theme.system" => "跟随系统",
        "shell.settings.densityCompact" => "紧凑",
        "shell.settings.densityStandard" => "标准",
        "shell.settings.densityRelaxed" => "宽松",
        "shell.shortcuts.groupGrid" => "表格",
        "shell.shortcuts.commandPalette" => "命令面板（表、连接、命令）",
        "shell.shortcuts.quickOpen" => "快速打开表",
        "shell.shortcuts.newQuery" => "新建查询",
        "shell.shortcuts.closeTab" => "关闭当前标签",
        "shell.shortcuts.toggleSidebar" => "显示 / 隐藏资源管理器",
        "shell.shortcuts.nextTab" => "切换到下一个标签",
        "shell.shortcuts.prevTab" => "切换到上一个标签",
        "shell.shortcuts.nthTab" => "切换到第 N 个标签",
        "shell.shortcuts.openSettings" => "设置",
        "shell.shortcuts.shortcutHelp" => "快捷键帮助",
        "shell.shortcuts.runSelection" => "执行选中内容；无选中时执行光标所在语句",
        "shell.shortcuts.runCurrent" => "只执行光标所在语句",
        "shell.shortcuts.runScript" => "执行整个脚本（全部语句）",
        "shell.shortcuts.requestCancel" => "请求取消执行",
        "shell.shortcuts.autocomplete" => "补全",
        "shell.shortcuts.toggleComment" => "注释 / 取消注释",
        "shell.shortcuts.toggleBlockComment" => "块注释 / 取消块注释",
        "shell.shortcuts.toggleResults" => "显示 / 隐藏查询结果区",
        "shell.shortcuts.format" => "格式化选中的 SQL；无选中时格式化全部",
        "shell.shortcuts.explain" => "查看当前语句的执行计划",
        "shell.shortcuts.leaveEditor" => "离开编辑器（不会插入缩进）",
        "shell.shortcuts.moveCells" => "移动单元格；按住 Shift 扩展选择",
        "shell.shortcuts.selectAllCells" => "选中已读取的全部单元格",
        "shell.shortcuts.editCell" => "编辑单元格",
        "shell.shortcuts.cancelEdit" => "取消编辑；未编辑时离开表格",
        "shell.shortcuts.markDelete" => "标记删除选中的行（暂存）",
        "shell.shortcuts.commit" => "预览并提交变更",
        "shell.shortcuts.copyRegion" => "复制选中区域（TSV，不含表头）",
        "shell.shortcuts.copySqlValue" => "复制为 SQL 值（区分 NULL）",
        "shell.shortcuts.pasteCells" => "从焦点格粘贴 TSV（整批暂存；选中整行或超出已加载行时作为新增行，只读整批拒绝）",
        "shell.shortcuts.undo" => "撤销",
        "shell.shortcuts.redo" => "重做",
        "shell.shortcuts.find" => "查找",
        "shell.shortcuts.replace" => "替换",
        "shell.shortcuts.undoStage" => "撤销最近一次暂存的修改",
        "shell.command.cut" => "剪切",
        "shell.command.copy" => "复制",
        "shell.command.paste" => "粘贴",
        "shell.command.selectAll" => "全选",
        "common.save" => "保存",
        "common.cancel" => "取消",
        "query.fileIo.open" => "打开 SQL 文件",
        _ => return None,
    })
}

fn en(key: &str) -> Option<&'static str> {
    Some(match key {
        "shell.command.newQuery" => "New query",
        "shell.command.execute" => "Execute",
        "shell.command.newStructure" => "New table structure",
        "shell.command.compare" => "Compare databases",
        "ui.tool.admin" => "Database admin",
        "shell.command.openExchange" => "Import / export",
        "shell.command.newConnection" => "New connection",
        "shell.command.history" => "Query history",
        "shell.command.saveQuery" => "Save current query",
        "shell.command.savedQueries" => "Saved queries",
        "shell.command.connections" => "Manage connections",
        "shell.command.settings" => "Settings",
        "shell.command.toggleSidebar" => "Show / hide the explorer",
        "shell.command.themeLight" => "Switch to light theme",
        "shell.command.themeDark" => "Switch to dark theme",
        "shell.command.themeSystem" => "Theme follows system",
        "shell.command.help" => "Keyboard shortcuts",
        "shell.command.checkUpdates" => "Check for updates",
        "shell.command.quit" => "Quit",
        "shell.menu.file" => "File",
        "shell.menu.edit" => "Edit",
        "shell.menu.view" => "View",
        "shell.menu.query" => "Query",
        "shell.theme.light" => "Light",
        "shell.theme.dark" => "Dark",
        "shell.theme.system" => "Follow system",
        "shell.settings.densityCompact" => "Compact",
        "shell.settings.densityStandard" => "Standard",
        "shell.settings.densityRelaxed" => "Relaxed",
        "shell.shortcuts.groupGrid" => "Grid",
        "shell.shortcuts.commandPalette" => "Command palette (tables, connections, commands)",
        "shell.shortcuts.quickOpen" => "Quick open table",
        "shell.shortcuts.newQuery" => "New query",
        "shell.shortcuts.closeTab" => "Close current tab",
        "shell.shortcuts.toggleSidebar" => "Show / hide the explorer",
        "shell.shortcuts.nextTab" => "Switch to next tab",
        "shell.shortcuts.prevTab" => "Switch to previous tab",
        "shell.shortcuts.nthTab" => "Switch to tab N",
        "shell.shortcuts.openSettings" => "Settings",
        "shell.shortcuts.shortcutHelp" => "Shortcut help",
        "shell.shortcuts.runSelection" => "Run selection; with nothing selected, run the statement at the cursor",
        "shell.shortcuts.runCurrent" => "Run only the statement at the cursor",
        "shell.shortcuts.runScript" => "Run the whole script (every statement)",
        "shell.shortcuts.requestCancel" => "Request cancellation",
        "shell.shortcuts.autocomplete" => "Autocomplete",
        "shell.shortcuts.toggleComment" => "Comment / uncomment",
        "shell.shortcuts.toggleBlockComment" => "Block comment / uncomment",
        "shell.shortcuts.toggleResults" => "Show / hide the query results pane",
        "shell.shortcuts.format" => "Format selected SQL; with nothing selected, format everything",
        "shell.shortcuts.explain" => "Show the execution plan of the current statement",
        "shell.shortcuts.leaveEditor" => "Leave the editor (no indentation inserted)",
        "shell.shortcuts.moveCells" => "Move between cells; hold Shift to extend the selection",
        "shell.shortcuts.selectAllCells" => "Select every loaded cell",
        "shell.shortcuts.editCell" => "Edit cell",
        "shell.shortcuts.cancelEdit" => "Cancel editing; leave the grid when not editing",
        "shell.shortcuts.markDelete" => "Mark selected rows for deletion (staged)",
        "shell.shortcuts.commit" => "Preview and commit changes",
        "shell.shortcuts.copyRegion" => "Copy the selection (TSV, no header)",
        "shell.shortcuts.copySqlValue" => "Copy as SQL values (NULL-aware)",
        "shell.shortcuts.pasteCells" => "Paste TSV from the focused cell (staged as one batch; whole-row selections and rows past the end become new rows; rejected whole if read-only)",
        "shell.shortcuts.undo" => "Undo",
        "shell.shortcuts.redo" => "Redo",
        "shell.shortcuts.find" => "Find",
        "shell.shortcuts.replace" => "Replace",
        "shell.shortcuts.undoStage" => "Undo the last staged change",
        "shell.command.cut" => "Cut",
        "shell.command.copy" => "Copy",
        "shell.command.paste" => "Paste",
        "shell.command.selectAll" => "Select all",
        "common.save" => "Save",
        "common.cancel" => "Cancel",
        "query.fileIo.open" => "Open SQL file",
        _ => return None,
    })
}

pub fn dictionary_keys() -> Vec<&'static str> {
    let mut keys = Vec::new();
    for command in COMMANDS {
        keys.push(command.label_key);
    }
    for shortcut in SHORTCUTS {
        keys.push(shortcut.label_key);
    }
    keys.extend([
        "shell.command.quit",
        "shell.menu.file",
        "shell.menu.edit",
        "shell.shortcuts.replace",
        "shell.command.cut",
        "shell.command.copy",
        "shell.command.paste",
        "shell.command.selectAll",
        "shell.menu.view",
        "shell.menu.query",
        "shell.theme.light",
        "shell.theme.dark",
        "shell.theme.system",
        "shell.settings.densityCompact",
        "shell.settings.densityStandard",
        "shell.settings.densityRelaxed",
        "shell.settings.themePreset",
        "shell.settings.themePresetStudio",
        "shell.settings.themePresetLinen",
        "shell.settings.themePresetMist",
        "shell.settings.themePresetPine",
        "shell.nav.backToWorkspace",
        "shell.nav.footerNav",
        "common.save",
        "common.cancel",
    ]);
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// A late completion or lint applies only when it still names the current document.
pub fn accept_versioned(current: u64, response: u64) -> bool {
    current == response
}
