//! 设置映射到版本化的 ShellSettings。密度保留 compact / standard / relaxed 三档。

use crate::app::{Density, Locale, Shell, ThemePreference};
use crate::ddl::naming::IndexNaming;
use crate::state::ShellSettings;

pub const EDITOR_THEMES: &[&str] = &["studio", "linen", "mist", "pine"];
pub const NULL_COPIES: &[&str] = &["NULL", "empty", "N"];
pub const TIMEOUTS: &[i64] = &[0, 15, 60];
pub const FONT_RANGE: (i64, i64) = (10, 24);
pub const PAGE_SIZE_RANGE: (i64, i64) = (1, 10_000);
pub const PREVIEW_RANGE: (i64, i64) = (1, 64);
pub const OBJECT_PAGE_RANGE: (i64, i64) = (1, 10_000);

/// 会改动本机设置、因而需要写盘反馈的命令：主题、密度、语言、编辑器字号与配色、
/// 读取上限、NULL 文本、查询超时与更新开关。分区导航与设置页本身不在此列。
pub fn is_settings_command(id: &str) -> bool {
    matches!(id, "font-up" | "font-down" | "editor-theme-next" | "editor-theme-prev" | "toggle-updates")
        || id.starts_with("editor-theme-set-")
        || id.starts_with("theme-")
        || id.starts_with("density-")
        || id.starts_with("locale-")
        || id.starts_with("page-size-")
        || id.starts_with("preview-")
        || id.starts_with("object-page-")
        || id.starts_with("null-")
        || id.starts_with("timeout-")
        || id.starts_with("hints-")
        || id.starts_with("alias-")
}

/// 设置页的左侧分区导航：设计 S8.3 的三块加上「编辑器」分区，右侧只显示当前分区的表单。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsSection {
    /// 外观与编辑器：主题、密度、语言、编辑器字号与配色。
    Appearance,
    /// 数据读取：每页行数、预览上限、对象分页、NULL 文本与查询超时。
    Data,
    /// 编辑器：SQL 片段管理（R4）与快捷键管理（R5）。
    Editor,
    /// 本地数据：更新检查与本机状态说明。
    Local,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 4] = [SettingsSection::Appearance, SettingsSection::Data, SettingsSection::Editor, SettingsSection::Local];

    pub fn label_key(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "ui.settings.navAppearance",
            SettingsSection::Data => "ui.settings.navData",
            SettingsSection::Editor => "ui.settings.navEditor",
            SettingsSection::Local => "ui.settings.navLocal",
        }
    }

    /// 分区按钮的命令 id：导航、键盘与命令面板共用同一个入口。
    pub fn command(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "settings-section-appearance",
            SettingsSection::Data => "settings-section-data",
            SettingsSection::Editor => "settings-section-editor",
            SettingsSection::Local => "settings-section-local",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "settings-section-appearance" => Some(SettingsSection::Appearance),
            "settings-section-data" => Some(SettingsSection::Data),
            "settings-section-editor" => Some(SettingsSection::Editor),
            "settings-section-local" => Some(SettingsSection::Local),
            _ => None,
        }
    }
}

/// 片段表单里的三个输入框；与外壳的 `DraftField` 一一对应。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SnippetField {
    Name,
    Prefix,
    Body,
}

/// 设置页「编辑器」分区里正在新增或编辑的片段草稿。`original` 是被编辑那条的名称，新增时为 None。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnippetDraft {
    pub original: Option<String>,
    pub name: String,
    pub prefix: String,
    pub body: String,
}

impl SnippetDraft {
    pub fn editing(snippet: &crate::state::Snippet) -> Self {
        Self { original: Some(snippet.name.clone()), name: snippet.name.clone(), prefix: snippet.prefix.clone(), body: snippet.body.clone() }
    }

    pub fn value(&self, field: SnippetField) -> &str {
        match field {
            SnippetField::Name => &self.name,
            SnippetField::Prefix => &self.prefix,
            SnippetField::Body => &self.body,
        }
    }

    pub fn set(&mut self, field: SnippetField, value: String) {
        match field {
            SnippetField::Name => self.name = value,
            SnippetField::Prefix => self.prefix = value,
            SnippetField::Body => self.body = value,
        }
    }
}

/// 片段管理面板上一次成功的结果；界面据此显示“已保存”或“已删除”。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnippetNotice {
    Saved,
    Deleted,
}

/// 片段管理面板的状态：正在编辑的草稿与上一次保存或删除的结果。
/// 校验或写盘失败时原因留在这里，界面就地显示，原有片段不受影响。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnippetPanel {
    pub draft: Option<SnippetDraft>,
    pub problem: Option<crate::state::SnippetProblem>,
    pub notice: Option<SnippetNotice>,
    /// 等待确认删除的片段名称：点删除只是进入确认，确认后才写盘删除。
    pub pending_delete: Option<String>,
    /// 上一次保存或删除时为读不懂、或有条目被丢弃的原片段文件另存的备份路径；界面把它显示给用户。
    pub backup: Option<String>,
    /// 表单或删除确认层消失后请求把键盘焦点交给「新增片段」按钮：保存成功、确认删除（不论成败）
    /// 与取消确认都会让原来聚焦的控件消失，焦点不能跟着一起落到界外。界面在下一帧取走并交给按钮。
    pub focus_new: bool,
}

impl SnippetPanel {
    /// 开始新增一条片段。
    pub fn open_new(&mut self) {
        // 表单已经开着时是「换一个表单」：原来聚焦的输入框或正文编辑器随旧草稿一起消失，
        // 键盘焦点交给列表区的「新增片段」按钮。
        self.focus_new = self.draft.is_some();
        self.draft = Some(SnippetDraft::default());
        self.problem = None;
        self.notice = None;
    }

    /// 把已有片段放进表单编辑。
    pub fn open_edit(&mut self, snippet: &crate::state::Snippet) {
        // 同 `open_new`：替换已打开的表单时焦点交给「新增片段」按钮。
        self.focus_new = self.draft.is_some();
        self.draft = Some(SnippetDraft::editing(snippet));
        self.problem = None;
        self.notice = None;
    }

    /// 放弃草稿；已保存的片段不受影响。
    pub fn cancel(&mut self) {
        // 表单连同聚焦的输入框一起消失：键盘焦点交给列表区的「新增片段」按钮。
        self.focus_new = self.draft.is_some();
        self.draft = None;
        self.problem = None;
        self.notice = None;
    }

    pub fn set(&mut self, field: SnippetField, value: String) {
        if let Some(draft) = self.draft.as_mut() {
            draft.set(field, value);
        }
        self.problem = None;
        self.notice = None;
        self.focus_new = false;
    }

    pub fn value(&self, field: SnippetField) -> String {
        self.draft.as_ref().map(|draft| draft.value(field).to_owned()).unwrap_or_default()
    }

    /// 保存草稿：校验与写盘都通过才算成功；失败时草稿保留，用户可以改了再存。
    pub fn save(&mut self, store: &crate::state::SnippetStore) -> Result<(), crate::state::SnippetProblem> {
        let Some(draft) = self.draft.clone() else {
            return Ok(());
        };
        let result = store.upsert(draft.original.as_deref(), &draft.name, &draft.prefix, &draft.body);
        self.problem = result.clone().err();
        self.notice = result.is_ok().then_some(SnippetNotice::Saved);
        if result.is_ok() {
            // 保存成功后回到列表：新增与编辑都不留草稿，避免把已存内容再存一次。
            self.draft = None;
            // 读不懂或有条目被丢弃的原文件被覆盖之前另存了备份：位置留在这里，界面显示给用户。
            self.backup = store.backup().map(|path| path.display().to_string());
            // 表单连同「保存」按钮一起消失：键盘焦点交给列表区的「新增片段」按钮。
            self.focus_new = true;
        }
        result
    }

    /// 请求删除：只记下要删的那条，片段与文件都不变，等确认。
    pub fn ask_delete(&mut self, name: &str) {
        self.pending_delete = Some(name.to_owned());
        self.problem = None;
        self.notice = None;
        // 确认层打开时焦点先进确认层，不再等列表区接手。
        self.focus_new = false;
    }

    /// 取消删除：片段与文件都不变。
    pub fn cancel_delete(&mut self) {
        if self.pending_delete.take().is_some() {
            // 确认层连同它聚焦的按钮一起消失：键盘焦点交给列表区的「新增片段」按钮。
            self.focus_new = true;
        }
    }

    /// 确认删除：写盘删除等待确认的那条；没有待确认的片段时什么都不做。
    pub fn confirm_delete(&mut self, store: &crate::state::SnippetStore) -> Result<(), crate::state::SnippetProblem> {
        let Some(name) = self.pending_delete.take() else {
            return Ok(());
        };
        let result = self.delete(store, &name);
        if result.is_ok() {
            // 删除也是覆盖：有条目被丢弃的原文件可能在这一步第一次被覆盖，备份位置要跟着刷新。
            // 之前保存时已经留过底的话，这里读到的还是同一份备份。
            self.backup = store.backup().map(|path| path.display().to_string());
        }
        // 确认层不论成败都会消失：键盘焦点交给列表区的「新增片段」按钮。
        self.focus_new = true;
        result
    }

    /// 删除一条已保存的片段；正在编辑的就是它时同时放弃草稿。
    /// 删除是破坏性操作，界面只在用户确认之后才调用它（见 `ask_delete` / `confirm_delete`）。
    pub fn delete(&mut self, store: &crate::state::SnippetStore, name: &str) -> Result<(), crate::state::SnippetProblem> {
        let result = store.remove(name);
        self.problem = result.clone().err();
        self.notice = result.is_ok().then_some(SnippetNotice::Deleted);
        if result.is_ok() && self.draft.as_ref().is_some_and(|draft| draft.original.as_deref() == Some(name)) {
            self.draft = None;
        }
        result
    }
}

/// 快捷键管理面板正在录入的那一条：条目 id 与草稿组合键（注册表写法）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeybindingDraft {
    pub id: String,
    pub chord: String,
}

/// 快捷键管理面板上一次成功的结果；界面据此显示“已保存”或“已恢复默认”。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeybindingNotice {
    Saved,
    Reset,
    ResetAll,
}

/// 快捷键管理面板的状态：正在录入的草稿与上一次保存或恢复默认的结果。
/// 校验或写盘失败时原因留在这里，界面就地显示，原有绑定不受影响。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeybindingPanel {
    pub draft: Option<KeybindingDraft>,
    pub problem: Option<crate::state::KeybindingProblem>,
    pub notice: Option<KeybindingNotice>,
    /// 上一次单项恢复默认时因为占用同一组合键而被撤销改绑的条目 id（按撤销顺序）。
    pub revoked: Vec<String>,
}

impl KeybindingPanel {
    /// 开始给一条可重绑的条目录入新组合键；`chord` 是它当前生效的组合键。
    pub fn open(&mut self, id: &str, chord: &str) {
        self.draft = Some(KeybindingDraft { id: id.to_owned(), chord: chord.to_owned() });
        self.problem = None;
        self.notice = None;
        self.revoked.clear();
    }

    /// 放弃草稿；已生效的绑定不受影响。
    pub fn cancel(&mut self) {
        self.draft = None;
        self.problem = None;
        self.notice = None;
        self.revoked.clear();
    }

    pub fn set_chord(&mut self, value: String) {
        if let Some(draft) = self.draft.as_mut() {
            draft.chord = value;
        }
        self.problem = None;
        self.notice = None;
        self.revoked.clear();
    }

    pub fn chord(&self) -> String {
        self.draft.as_ref().map(|draft| draft.chord.clone()).unwrap_or_default()
    }

    pub fn draft_id(&self) -> Option<&str> {
        self.draft.as_ref().map(|draft| draft.id.as_str())
    }

    /// 录入时的即时校验：不写盘，只回原因；没在录入或还没输入时为 None。
    pub fn live_problem(&self, store: &crate::state::KeybindingStore) -> Option<crate::state::KeybindingProblem> {
        let draft = self.draft.as_ref()?;
        if draft.chord.trim().is_empty() {
            return None;
        }
        let current = store.overrides();
        crate::app::keymap::validate_override(&draft.id, &draft.chord, cfg!(target_os = "macos"), &current).err().map(Into::into)
    }

    /// 保存草稿：校验与写盘都通过才算成功；失败时草稿保留，用户可以改了再存。
    pub fn save(&mut self, store: &crate::state::KeybindingStore) -> Result<(), crate::state::KeybindingProblem> {
        let Some(draft) = self.draft.clone() else {
            return Ok(());
        };
        let result = store.set(&draft.id, &draft.chord);
        self.problem = result.clone().err();
        self.notice = result.is_ok().then_some(KeybindingNotice::Saved);
        self.revoked.clear();
        if result.is_ok() {
            // 保存成功后回到列表：不再留草稿，避免把已生效的组合键再存一次。
            self.draft = None;
        }
        result
    }

    /// 单项恢复默认；正在录入的就是它时同时放弃草稿。恢复默认随时可用：
    /// 出厂组合键被别的命令的改绑占用时，占用方的改绑（以及由此连带的下一层）被撤销，
    /// 被撤销的条目 id 记在 `revoked` 里，界面据此列出是哪几条命令。
    pub fn reset(&mut self, store: &crate::state::KeybindingStore, id: &str) -> Result<Vec<String>, crate::state::KeybindingProblem> {
        let result = store.reset(id);
        self.problem = result.clone().err();
        self.notice = result.is_ok().then_some(KeybindingNotice::Reset);
        self.revoked = result.clone().unwrap_or_default();
        if result.is_ok() && self.draft_id() == Some(id) {
            self.draft = None;
        }
        result
    }

    /// 全部恢复默认。
    pub fn reset_all(&mut self, store: &crate::state::KeybindingStore) -> Result<(), crate::state::KeybindingProblem> {
        let result = store.reset_all();
        self.problem = result.clone().err();
        self.notice = result.is_ok().then_some(KeybindingNotice::ResetAll);
        self.revoked.clear();
        if result.is_ok() {
            self.draft = None;
        }
        result
    }
}

/// 设置写盘结果。改动立即生效，但只有写成功才在重启后仍然成立，
/// 因此失败必须让用户看得见并能就地重试，而不是静默丢掉错误。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SaveState {
    /// 本次会话还没改过设置。
    #[default]
    Idle,
    Saving,
    Saved,
    Failed {
        detail: String,
    },
}

impl SaveState {
    pub fn label_key(&self) -> Option<&'static str> {
        match self {
            SaveState::Idle => None,
            SaveState::Saving => Some("ui.settings.saving"),
            SaveState::Saved => Some("ui.settings.saved"),
            SaveState::Failed { .. } => Some("ui.settings.saveFailed"),
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            SaveState::Failed { detail } => detail.as_str(),
            _ => "",
        }
    }

    pub fn failed(&self) -> bool {
        matches!(self, SaveState::Failed { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsForm {
    pub theme: String,
    pub density: String,
    pub editor_font: i64,
    pub editor_theme: String,
    pub locale: String,
    pub page_size: i64,
    pub preview_kb: i64,
    pub object_page: i64,
    pub null_copy: String,
    pub query_timeout_sec: i64,
    pub auto_check_updates: bool,
    pub empty_display: String,
    pub index_naming: IndexNaming,
    pub transaction_manual: bool,
    pub transaction_advanced: bool,
    /// 编辑器对象提示：`compact`（默认）或 `off`。
    pub object_hints: String,
    /// 补全表名时自动添加别名。
    pub completion_alias: bool,
    /// 表格右侧记录详情的开合；在表格上改，设置页只原样带着。
    pub record_panel: Option<bool>,
}

/// 设置“编辑器 → 对象提示”：紧凑（默认）时补全附一行对象摘要、悬停显示紧凑对象卡；
/// 关闭时补全不附文档、悬停不显示对象/列卡，函数签名照常。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ObjectHints {
    #[default]
    Compact,
    Off,
}

impl ObjectHints {
    /// 设置里存的文本：`compact` / `off`；认不出的按默认紧凑。
    pub fn parse(value: &str) -> Self {
        if value == "off" { ObjectHints::Off } else { ObjectHints::Compact }
    }

    pub fn code(self) -> &'static str {
        match self {
            ObjectHints::Compact => "compact",
            ObjectHints::Off => "off",
        }
    }
}

pub fn normalize_object_hints(value: &str) -> &'static str {
    ObjectHints::parse(value).code()
}

/// 空字符串的两种画法：弱化提示（默认）或留空。
pub const EMPTY_DISPLAYS: &[&str] = &["hint", "blank"];

pub fn normalize_empty_display(value: &str) -> &'static str {
    if value == "blank" { "blank" } else { "hint" }
}

impl Default for SettingsForm {
    fn default() -> Self {
        let settings = ShellSettings::default();
        Self::from_settings(&settings)
    }
}

impl SettingsForm {
    pub fn from_settings(settings: &ShellSettings) -> Self {
        Self {
            theme: normalize_theme(&settings.theme).to_owned(),
            density: normalize_density(&settings.density).to_owned(),
            editor_font: clamp(settings.editor_font, FONT_RANGE),
            editor_theme: normalize_editor_theme(&settings.editor_theme).to_owned(),
            locale: normalize_locale(&settings.locale).to_owned(),
            page_size: clamp(settings.page_size, PAGE_SIZE_RANGE),
            preview_kb: clamp(settings.preview_kb, PREVIEW_RANGE),
            object_page: clamp(settings.object_page, OBJECT_PAGE_RANGE),
            null_copy: normalize_null(&settings.null_copy).to_owned(),
            query_timeout_sec: settings.query_timeout_sec.max(0),
            auto_check_updates: settings.auto_check_updates,
            empty_display: normalize_empty_display(&settings.empty_display).to_owned(),
            index_naming: settings.index_naming.clone(),
            transaction_manual: settings.transaction_manual,
            transaction_advanced: settings.transaction_advanced,
            object_hints: normalize_object_hints(&settings.object_hints).to_owned(),
            completion_alias: settings.completion_alias,
            record_panel: settings.record_panel,
        }
    }

    /// 存盘前再归一一次，直接改字段的调用方也不会写出非法值。
    pub fn normalized(&self) -> Self {
        Self {
            theme: normalize_theme(&self.theme).to_owned(),
            density: normalize_density(&self.density).to_owned(),
            editor_font: clamp(self.editor_font, FONT_RANGE),
            editor_theme: normalize_editor_theme(&self.editor_theme).to_owned(),
            locale: normalize_locale(&self.locale).to_owned(),
            page_size: clamp(self.page_size, PAGE_SIZE_RANGE),
            preview_kb: clamp(self.preview_kb, PREVIEW_RANGE),
            object_page: clamp(self.object_page, OBJECT_PAGE_RANGE),
            null_copy: normalize_null(&self.null_copy).to_owned(),
            query_timeout_sec: self.query_timeout_sec.max(0),
            auto_check_updates: self.auto_check_updates,
            empty_display: normalize_empty_display(&self.empty_display).to_owned(),
            index_naming: self.index_naming.clone(),
            transaction_manual: self.transaction_manual,
            transaction_advanced: self.transaction_advanced,
            object_hints: normalize_object_hints(&self.object_hints).to_owned(),
            completion_alias: self.completion_alias,
            record_panel: self.record_panel,
        }
    }

    pub fn to_settings(&self) -> ShellSettings {
        let form = self.normalized();
        ShellSettings {
            theme: form.theme,
            density: form.density,
            editor_font: form.editor_font,
            editor_theme: form.editor_theme,
            locale: form.locale,
            page_size: form.page_size,
            preview_kb: form.preview_kb,
            object_page: form.object_page,
            null_copy: form.null_copy,
            query_timeout_sec: form.query_timeout_sec,
            auto_check_updates: form.auto_check_updates,
            empty_display: form.empty_display,
            index_naming: form.index_naming,
            transaction_manual: form.transaction_manual,
            transaction_advanced: form.transaction_advanced,
            object_hints: form.object_hints,
            completion_alias: form.completion_alias,
            record_panel: form.record_panel,
        }
    }

    pub fn apply_shell(&self, shell: &mut Shell) {
        let form = self.normalized();
        shell.theme = match form.theme.as_str() {
            "light" => ThemePreference::Light,
            "dark" => ThemePreference::Dark,
            _ => ThemePreference::System,
        };
        shell.density = match form.density.as_str() {
            "standard" => Density::Standard,
            "relaxed" => Density::Relaxed,
            _ => Density::Compact,
        };
        shell.locale = if form.locale == "en" { Locale::En } else { Locale::ZhCn };
    }

    pub fn capture_shell(&mut self, shell: &Shell) {
        self.theme = match shell.theme {
            ThemePreference::Light => "light",
            ThemePreference::Dark => "dark",
            ThemePreference::System => "system",
        }
        .to_owned();
        self.density = match shell.density {
            Density::Compact => "compact",
            Density::Standard => "standard",
            Density::Relaxed => "relaxed",
        }
        .to_owned();
        self.locale = shell.locale.code().to_owned();
    }

    pub fn cycle_density(&mut self) {
        self.cycle_density_step(1);
    }

    pub fn cycle_density_step(&mut self, step: isize) {
        self.density = cycle_value(&["compact", "standard", "relaxed"], &self.density, step);
    }

    pub fn set_editor_font(&mut self, size: i64) {
        self.editor_font = clamp(size, FONT_RANGE);
    }

    pub fn step_editor_font(&mut self, delta: i64) {
        self.set_editor_font(self.editor_font.saturating_add(delta));
    }

    pub fn cycle_editor_theme(&mut self) {
        self.cycle_editor_theme_step(1);
    }

    pub fn cycle_editor_theme_step(&mut self, step: isize) {
        self.editor_theme = cycle_value(EDITOR_THEMES, &self.editor_theme, step);
    }

    pub fn set_page_size(&mut self, size: i64) {
        self.page_size = clamp(size, PAGE_SIZE_RANGE);
    }

    pub fn step_page_size(&mut self, delta: i64) {
        self.set_page_size(self.page_size.saturating_add(delta));
    }

    pub fn set_preview_kb(&mut self, size: i64) {
        self.preview_kb = clamp(size, PREVIEW_RANGE);
    }

    pub fn step_preview_kb(&mut self, delta: i64) {
        self.set_preview_kb(self.preview_kb.saturating_add(delta));
    }

    pub fn set_object_page(&mut self, size: i64) {
        self.object_page = clamp(size, OBJECT_PAGE_RANGE);
    }

    pub fn step_object_page(&mut self, delta: i64) {
        self.set_object_page(self.object_page.saturating_add(delta));
    }

    pub fn cycle_timeout(&mut self) {
        self.cycle_timeout_step(1);
    }

    pub fn cycle_timeout_step(&mut self, step: isize) {
        let current = TIMEOUTS.iter().position(|value| *value == self.query_timeout_sec).unwrap_or(0);
        let next = (current as isize + step).rem_euclid(TIMEOUTS.len() as isize) as usize;
        self.query_timeout_sec = TIMEOUTS[next];
    }

    pub fn cycle_null(&mut self) {
        self.cycle_null_step(1);
    }

    pub fn cycle_null_step(&mut self, step: isize) {
        self.null_copy = cycle_value(NULL_COPIES, &self.null_copy, step);
    }

    pub fn toggle_updates(&mut self) {
        self.auto_check_updates = !self.auto_check_updates;
    }
}

fn clamp(value: i64, (min, max): (i64, i64)) -> i64 {
    value.clamp(min, max)
}

fn cycle_value(values: &[&str], current: &str, step: isize) -> String {
    let index = values.iter().position(|item| *item == current).unwrap_or(0);
    let next = (index as isize + step).rem_euclid(values.len() as isize) as usize;
    values[next].to_owned()
}

pub fn normalize_density(value: &str) -> &'static str {
    match value {
        "compact" => "compact",
        "standard" | "comfortable" => "standard",
        "relaxed" => "relaxed",
        _ => "compact",
    }
}

pub fn normalize_theme(value: &str) -> &'static str {
    match value {
        "light" => "light",
        "dark" => "dark",
        "system" => "system",
        _ => "system",
    }
}

pub fn normalize_editor_theme(value: &str) -> &'static str {
    crate::ui::kit::ThemePreset::parse(value).code()
}

pub fn normalize_locale(value: &str) -> &'static str {
    if value == "en" { "en" } else { "zh-CN" }
}

pub fn normalize_null(value: &str) -> &'static str {
    match value {
        "empty" => "empty",
        "N" => "N",
        _ => "NULL",
    }
}

pub fn density_label_key(density: &str) -> &'static str {
    match density {
        "standard" => "shell.settings.densityStandard",
        "relaxed" => "shell.settings.densityRelaxed",
        _ => "shell.settings.densityCompact",
    }
}

pub fn editor_theme_key(theme: &str) -> &'static str {
    crate::ui::kit::ThemePreset::parse(theme).label_key()
}

/// 主题预设映射：编辑器背景与前景直接取自对应 `ThemePreset` 的工作区色板，确保画布与行号栏浑然一体。
pub fn editor_theme_colors(theme: &str, dark: bool) -> (u32, u32) {
    crate::ui::kit::ThemePreset::parse(theme).surface_and_text_hex(dark)
}

/// TSV 里数据库 NULL 的显示文本；SQL 字面量仍由 sql_values 固定写成 NULL。
pub fn null_display(value: &str) -> &'static str {
    match normalize_null(value) {
        "empty" => "",
        "N" => "\\N",
        _ => "NULL",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R5：快捷键面板录入时即时校验；保存被拒绝时草稿与原因都留着，保存成功后回到列表；
    /// 单项与全部恢复默认随时可用。
    #[test]
    fn keybinding_panel_validates_live_and_keeps_the_reason_when_saving_is_rejected() {
        let dir = std::env::temp_dir().join(format!("rillsql-keybinding-panel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::state::KeybindingStore::new(&dir);
        let mac = cfg!(target_os = "macos");

        let mut panel = KeybindingPanel::default();
        assert!(panel.draft.is_none(), "没有打开表单时不带草稿");
        assert!(panel.live_problem(&store).is_none());
        panel.open("run-selection", "Mod+Enter");
        assert_eq!(panel.chord(), "Mod+Enter");
        assert_eq!(panel.draft_id(), Some("run-selection"));
        assert!(panel.live_problem(&store).is_none(), "写回当前组合键不报错");

        panel.set_chord("Mod+K".into());
        let problem = panel.live_problem(&store).expect("与命令面板冲突");
        assert_eq!(problem, crate::state::KeybindingProblem::ConflictCommand("command-palette".into()));
        assert_eq!(problem.conflicting_id(), Some("command-palette"));
        let rejected = panel.save(&store).expect_err("保存被拒绝");
        assert_eq!(rejected, problem);
        assert_eq!(panel.problem.as_ref(), Some(&rejected), "原因留在这里给界面显示");
        assert!(panel.notice.is_none());
        assert!(panel.draft.is_some(), "被拒绝时草稿保留，可以改了再存");
        assert!(store.overrides().is_empty(), "被拒绝的保存不改覆盖层");

        panel.set_chord("mod+alt+r".into());
        assert!(panel.live_problem(&store).is_none());
        panel.save(&store).expect("未被占用的组合键可以保存");
        assert_eq!(panel.notice, Some(KeybindingNotice::Saved));
        assert!(panel.draft.is_none(), "保存成功后回到列表");
        assert_eq!(store.overrides().chord("run-selection", mac), Some("Mod+Alt+R"));

        // 单项恢复默认；正在录入的就是它时草稿一并放弃。
        panel.open("run-selection", "Mod+Alt+R");
        panel.reset(&store, "run-selection").unwrap();
        assert_eq!(panel.notice, Some(KeybindingNotice::Reset));
        assert!(panel.draft.is_none());
        assert!(store.overrides().is_empty());

        // 全部恢复默认。
        panel.open("run-selection", "Mod+Enter");
        panel.set_chord("Mod+Alt+R".into());
        panel.save(&store).unwrap();
        assert_eq!(store.overrides().chord("run-selection", mac), Some("Mod+Alt+R"));
        panel.reset_all(&store).unwrap();
        assert_eq!(panel.notice, Some(KeybindingNotice::ResetAll));
        assert!(store.overrides().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

}
