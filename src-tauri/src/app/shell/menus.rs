//! 六类右键菜单。条目 id 都进同一个 `WorkbenchModel::dispatch`。

use gpui_kit::assets::IconName;

use crate::catalog::definition::ddl_available;
use crate::catalog::model::{Engine, ObjectKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuPlace {
    ObjectTree,
    Grid,
    TabBar,
    Editor,
    ConnectionRow,
    HistoryEntry,
    /// 资源管理器里的用户分组标题：重命名、折叠、删除。
    ExplorerGroup,
    /// 查询结果区（结果页签头、消息页）：复制、全屏、收起、关闭结果。
    Results,
    /// 侧栏收起时标题栏上的应用菜单。
    App,
}

impl MenuPlace {
    pub fn label_key(self) -> &'static str {
        match self {
            Self::ObjectTree => "catalog.tree.menuLabel",
            Self::Grid => "grid.menu.copy",
            Self::TabBar => "shell.tabs.tablist",
            Self::Editor => "query.editor.area",
            Self::ConnectionRow => "connections.page.moreActions",
            Self::HistoryEntry => "history.page.tabsLabel",
            Self::ExplorerGroup => "catalog.tree.menuLabel",
            Self::Results => "ui.query.results",
            Self::App => "shell.nav.main",
        }
    }

    pub fn all() -> [MenuPlace; 6] {
        [Self::ObjectTree, Self::Grid, Self::TabBar, Self::Editor, Self::ConnectionRow, Self::HistoryEntry]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuTarget {
    Connection,
    Object,
    /// 例程/触发器/序列等没有行数据的对象：数据页入口禁用并说明原因。
    NonDataObject,
    /// 列或索引行：动作绑定这一列，不代替整张表。
    Column,
    /// 库/模式/对象种类分组等范围行：只有这一行自己支持的动作。
    Scope,
    /// MongoDB 集合：文档语义，没有关系型表/结构/关系图入口。
    DocumentObject,
    QueryTab,
    ReadonlyGrid,
    WritableGrid,
    Run,
    Saved,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuItem {
    /// 稳定的条目身份；分组名、连接名这类可变文本走 text，不进 id。
    pub id: &'static str,
    pub label_key: &'static str,
    /// 动态文案（分组名）；为空时按 label_key 取译文。
    pub text: Option<String>,
    /// 动态命令（带上目标分组/连接的 id）；为空时命令就是 id。
    pub action: Option<String>,
    pub danger: bool,
    pub enabled: bool,
    pub reason_key: Option<&'static str>,
    /// 动态的禁用原因（如会话给出的具体只读原因）；有它时优先于 reason_key。
    pub reason: Option<String>,
    pub icon: Option<IconName>,
    pub shortcut: Option<&'static str>,
    pub separator_before: bool,
    pub children: Vec<MenuItem>,
}

impl MenuItem {
    /// 这一项真正要执行的命令：动态目标优先，否则就是稳定 id。
    pub fn command(&self) -> String {
        self.action.clone().unwrap_or_else(|| self.id.to_owned())
    }
}

fn leaf(id: &'static str, label_key: &'static str, danger: bool, enabled: bool, reason_key: Option<&'static str>) -> MenuItem {
    MenuItem {
        id,
        label_key,
        text: None,
        action: None,
        danger,
        enabled,
        reason_key,
        reason: None,
        icon: None,
        shortcut: chord_for(id),
        separator_before: false,
        children: Vec::new(),
    }
}

/// 目标写在命令里的条目（分组名、连接 id 由模型现算），id 只做稳定身份。
fn dynamic(id: &'static str, label_key: &'static str, text: String, action: String) -> MenuItem {
    MenuItem { text: Some(text), action: Some(action), ..leaf(id, label_key, false, true, None) }
}

/// 已有命令或快捷键表里的按键：都来自快捷键注册表。没有登记的动作不编一个新的。
fn chord_for(id: &'static str) -> Option<&'static str> {
    command_chord(id)
}

/// 快速打开的行内快捷键：与菜单同源（快捷键注册表），不另编一份。
pub(super) fn command_chord(id: &str) -> Option<&'static str> {
    crate::app::keymap::command_chord(id).or_else(|| crate::app::keymap::shortcut(id).map(|shortcut| shortcut.chord()).filter(|chord| !chord.is_empty()))
}

/// 连接行菜单的第一项跟着连接状态走：已连接时是“断开连接”，否则是“连接”。
/// 已经连上的连接再给一个“连接”既没用，也让人以为它没连上。
pub fn connection_link_item(connected: bool) -> MenuItem {
    if connected {
        with_icon(item("conn-disconnect", "connections.page.menuDisconnect"), IconName::Unplug)
    } else {
        with_icon(item("conn-connect", "connections.page.connect"), IconName::Plug)
    }
}

/// 资源管理器里连接行的右键菜单：在基础连接操作之上，对已打开的连接补齐刷新目录、
/// 建表、关系图、对比与数据库管理（尤其 SQLite 不单独画库节点，连接行就是库级入口）。
pub fn explorer_connection_menu_items(connected: bool, relational: bool) -> Vec<MenuItem> {
    let mut items = vec![
        connection_link_item(connected),
        with_icon(item("conn-new-query", "shell.command.newQuery"), IconName::SquareTerminal),
    ];
    if connected {
        items.push(with_icon(item("tree-refresh-node", "catalog.tree.refreshNode"), IconName::RefreshCw));
        if relational {
            items.push(sep(with_icon(item("tree-create-table", "structure.action.createTable"), IconName::Plus)));
            items.push(with_icon(item("open-diagram", "catalog.tree.diagram"), IconName::ChartNetwork));
            items.push(with_icon(item("compare-object", "shell.command.compare"), IconName::GitCompare));
            items.push(with_icon(item("open-admin", "ui.tool.admin"), IconName::Gauge));
        }
    }
    items.push(sep(with_icon(item("conn-edit", "connections.page.menuEdit"), IconName::Pencil)));
    items.push(with_icon(item("conn-duplicate", "common.copy"), IconName::Copy));
    items.push(with_icon(item("conn-test", "connections.editor.test.button"), IconName::Zap));
    items.push(sep(with_icon(danger("conn-delete", "connections.page.menuDelete"), IconName::Trash)));
    items
}

/// 启动页“最近执行”行的右键菜单：在新查询中打开、复制完整 SQL、到历史页查看这一条、再次执行。
/// 再次执行对写入语句只打开不执行，由用户确认后自己运行。
pub fn welcome_run_items() -> Vec<MenuItem> {
    vec![
        with_icon(item("welcome-run-open", "ui.welcome.runOpen"), IconName::SquarePen),
        with_icon(item("welcome-run-copy", "ui.welcome.runCopy"), IconName::Copy),
        with_icon(item("welcome-run-history", "ui.welcome.runHistory"), IconName::Clock),
        sep(with_icon(item("welcome-run-again", "ui.welcome.runAgain"), IconName::Play)),
    ]
}

/// 侧栏收起时的应用菜单：侧栏里的入口在这里都能到达。
pub fn app_menu_items(dark: bool) -> Vec<MenuItem> {
    vec![
        with_icon(targeted("app-objects", "ui.sidebar.objects", "sidebar-section:objects".into()), IconName::Database),
        with_icon(targeted("app-queries", "ui.sidebar.queries", "sidebar-section:queries".into()), IconName::Bookmark),
        with_icon(targeted("app-history", "ui.sidebar.history", "sidebar-section:history".into()), IconName::Clock),
        sep(with_icon(item("new-connection", "common.newConnection"), IconName::Plus)),
        with_icon(item("activity-connections", "ui.sidebar.manageConnections"), IconName::Plug),
        sep(with_icon(
            item(if dark { "theme-light" } else { "theme-dark" }, "shell.command.toggleTheme"),
            if dark { IconName::Sun } else { IconName::Moon },
        )),
        with_icon(item("activity-settings", "shell.nav.settings"), IconName::Settings),
    ]
}

/// 固定或最近对象的右键菜单。动作都带着这个对象自己的 id。
pub fn shortcut_items(key: &str, pinned: bool, relational: bool) -> Vec<MenuItem> {
    let mut items = vec![with_icon(targeted("shortcut-open", "catalog.tree.openData", format!("shortcut-open:{key}")), IconName::Table)];
    if relational {
        items.push(with_icon(
            targeted("shortcut-structure", "catalog.tree.viewStructure", format!("shortcut-structure:{key}")),
            IconName::TableProperties,
        ));
    }
    let pin = format!("shortcut-pin:{key}");
    if pinned {
        items.push(sep(with_icon(targeted("shortcut-pin", "ui.sidebar.unpin", pin), IconName::PinOff)));
    } else {
        items.push(sep(with_icon(targeted("shortcut-pin", "ui.sidebar.pin", pin), IconName::Pin)));
        items.push(with_icon(targeted("shortcut-remove", "ui.sidebar.removeRecent", format!("shortcut-remove:{key}")), IconName::X));
    }
    items
}

/// 对象树菜单里的固定开关。
pub fn pin_item(pinned: bool) -> MenuItem {
    if pinned {
        with_icon(item("tree-pin-object", "ui.sidebar.unpin"), IconName::PinOff)
    } else {
        with_icon(item("tree-pin-object", "ui.sidebar.pin"), IconName::Pin)
    }
}

fn item(id: &'static str, label_key: &'static str) -> MenuItem {
    leaf(id, label_key, false, true, None)
}

fn danger(id: &'static str, label_key: &'static str) -> MenuItem {
    leaf(id, label_key, true, true, None)
}

fn disabled(id: &'static str, label_key: &'static str, reason_key: &'static str) -> MenuItem {
    leaf(id, label_key, false, false, Some(reason_key))
}

fn with_icon(mut entry: MenuItem, icon: IconName) -> MenuItem {
    entry.icon = Some(icon);
    entry
}

fn branch(id: &'static str, label_key: &'static str, icon: IconName, children: Vec<MenuItem>) -> MenuItem {
    let enabled = children.iter().any(|child| child.enabled);
    MenuItem {
        id,
        label_key,
        text: None,
        action: None,
        danger: false,
        enabled,
        reason_key: None,
        reason: None,
        icon: Some(icon),
        shortcut: None,
        separator_before: false,
        children,
    }
}

/// 叶子命令。子菜单标题本身不是命令，既有测试用它核对动作仍在。
pub fn flatten_items(items: &[MenuItem]) -> Vec<&MenuItem> {
    let mut out = Vec::new();
    fn walk<'a>(items: &'a [MenuItem], out: &mut Vec<&'a MenuItem>) {
        for item in items {
            if item.children.is_empty() {
                out.push(item);
            } else {
                walk(&item.children, out);
            }
        }
    }
    walk(items, &mut out);
    out
}

/// 主菜单靠近右/下边缘时向左、向上翻，避免画出视口。
pub fn place_popup(anchor_x: f32, anchor_y: f32, width: f32, height: f32, view_w: f32, view_h: f32) -> (f32, f32) {
    let margin = 8.;
    let mut x = anchor_x;
    let mut y = anchor_y;
    if x + width > view_w - margin {
        x = (anchor_x - width).max(margin);
        if x + width > view_w - margin {
            x = (view_w - width - margin).max(margin);
        }
    }
    if y + height > view_h - margin {
        y = (anchor_y - height).max(margin);
        if y + height > view_h - margin {
            y = (view_h - height - margin).max(margin);
        }
    }
    (x, y)
}

/// 子菜单默认开在父项右侧；右侧不够则翻到左侧，贴底时上提。
pub fn place_submenu(parent_x: f32, parent_y: f32, parent_w: f32, width: f32, height: f32, view_w: f32, view_h: f32) -> (f32, f32) {
    let margin = 8.;
    let mut x = parent_x + parent_w - 4.;
    if x + width > view_w - margin {
        x = (parent_x - width).max(margin);
    }
    let mut y = parent_y;
    if y + height > view_h - margin {
        y = (view_h - height - margin).max(margin);
    }
    (x, y)
}

/// 页签右键菜单的现场事实：这个标签是否固定，有几个标签可以不经确认直接关掉。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TabMenuFacts {
    pub pinned: bool,
    pub unmodified: usize,
    /// 已经分成左右两侧：移动的说法从“在右侧打开”换成“移到另一侧”。
    pub split: bool,
    /// 现在不能换侧的原因。
    pub blocked: Option<&'static str>,
}

/// 页签菜单。“固定 / 取消固定”随标签状态切换文案；“关闭全部未修改”没有可关的标签时禁用并说明原因。
pub fn tab_bar_items(facts: &TabMenuFacts) -> Vec<MenuItem> {
    let pin = if facts.pinned { with_icon(item("tab-pin", "shell.tabs.unpin"), IconName::PinOff) } else { with_icon(item("tab-pin", "shell.tabs.pin"), IconName::Pin) };
    let unmodified = if facts.unmodified > 0 {
        item("tab-close-unmodified", "shell.tabs.closeUnmodified")
    } else {
        disabled("tab-close-unmodified", "shell.tabs.closeUnmodified", "shell.tabs.noneUnmodified")
    };
    let split_key = if facts.split { "shell.split.moveOther" } else { "shell.split.openRight" };
    let split = match facts.blocked {
        Some(reason) => disabled("split-move-tab", split_key, reason),
        None => item("split-move-tab", split_key),
    };
    vec![
        with_icon(item("close-tab", "common.close"), IconName::X),
        with_icon(item("tab-close-others", "shell.tabs.closeOthers"), IconName::CircleX),
        with_icon(item("tab-close-right", "shell.tabs.closeRight"), IconName::ArrowRight),
        with_icon(unmodified, IconName::Eraser),
        with_icon(item("tab-close-all", "shell.tabs.closeAll"), IconName::Trash),
        sep(with_icon(split, IconName::PanelRight)),
        pin,
        sep(with_icon(item("history-copy", "query.editor.menu.copy"), IconName::Copy)),
    ]
}

pub fn menu_items(place: MenuPlace, target: MenuTarget) -> Vec<MenuItem> {
    match place {
        // 分组菜单的条目由模型按分组现算（名字与命令都带目标），这里没有通用项。
        MenuPlace::ExplorerGroup => Vec::new(),
        MenuPlace::Results => results_items(&ResultsMenuFacts::default()),
        MenuPlace::App => app_menu_items(false),
        MenuPlace::ObjectTree => object_tree_items(target, None, 0),
        MenuPlace::Grid => grid_items(&GridMenuFacts { table: true, writable: target == MenuTarget::WritableGrid, ..GridMenuFacts::default() }),
        MenuPlace::TabBar => tab_bar_items(&TabMenuFacts::default()),
        MenuPlace::Editor => vec![
            with_icon(item("execute-query", "query.editor.menu.run"), IconName::Play),
            with_icon(item("run-current", "query.editor.menu.runCurrent"), IconName::StepForward),
            sep(with_icon(item("format", "query.editor.menu.format"), IconName::WandSparkles)),
            with_icon(item("explain", "query.editor.menu.plan"), IconName::ChartNetwork),
            sep(with_icon(item("history-copy", "query.editor.menu.copy"), IconName::Copy)),
            with_icon(item("open-exchange", "shell.command.openExchange"), IconName::ArrowDownUp),
            with_icon(item("command-palette", "shell.shortcuts.commandPalette"), IconName::Search),
            sep(with_icon(danger("editor-clear", "query.editor.menu.clear"), IconName::Eraser)),
        ],
        // 连接页的行菜单：连接与新建查询在上，配置居中，“移动到分组”由模型插在删除之前，删除最后。
        MenuPlace::ConnectionRow => vec![
            with_icon(item("conn-connect", "connections.page.connect"), IconName::Plug),
            // 新建查询到此连接：先按需连接再打开编辑器，和对象树里的同名入口走同一条续接。
            with_icon(item("conn-new-query", "shell.command.newQuery"), IconName::SquareTerminal),
            sep(with_icon(item("conn-edit", "connections.page.menuEdit"), IconName::Pencil)),
            with_icon(item("conn-duplicate", "common.copy"), IconName::Copy),
            with_icon(item("conn-test", "connections.editor.test.button"), IconName::Zap),
            sep(with_icon(danger("conn-delete", "connections.page.menuDelete"), IconName::Trash)),
        ],
        MenuPlace::HistoryEntry => {
            if target == MenuTarget::Saved {
                vec![
                    with_icon(item("history-load", "history.page.loadToEditor"), IconName::SquarePen),
                    with_icon(item("history-copy", "history.preview.copy"), IconName::Copy),
                    with_icon(item("history-rename", "history.page.rename"), IconName::Pencil),
                    sep(with_icon(danger("saved-delete", "ui.history.delete"), IconName::Trash)),
                ]
            } else {
                vec![
                    with_icon(item("history-load", "history.page.loadToEditor"), IconName::SquarePen),
                    with_icon(item("history-copy", "history.preview.copy"), IconName::Copy),
                    with_icon(item("history-detail", "history.page.sqlPreview"), IconName::Eye),
                    sep(with_icon(item("history-filter-connection", "history.page.filterConnection"), IconName::Funnel)),
                    with_icon(item("history-save-preview", "history.preview.saveQuery"), IconName::Bookmark),
                ]
            }
        }
    }
}

pub use crate::app::views::grid::{GridMenuArea, GridMenuFacts};

fn sep(mut entry: MenuItem) -> MenuItem {
    entry.separator_before = true;
    entry
}

fn keyed(mut entry: MenuItem, chord: &'static str) -> MenuItem {
    entry.shortcut = Some(chord);
    entry
}

/// 只读网格里的写入项：留在原位但禁用，并说明为什么不能改。
/// 有会话给出的具体原因（视图、无主键、聚合……）时用它，否则用通用的只读说明。
fn writable_only(entry: MenuItem, facts: &GridMenuFacts) -> MenuItem {
    if facts.writable {
        entry
    } else {
        let reason = Some(facts.readonly_reason.clone()).filter(|reason| !reason.is_empty());
        MenuItem { enabled: false, reason_key: Some("grid.errors.viewReadonly"), reason, ..entry }
    }
}

/// “复制为”各格式要有选区；空选区时禁用并说明。
fn needs_selection(entry: MenuItem, facts: &GridMenuFacts) -> MenuItem {
    if facts.has_selection {
        entry
    } else {
        MenuItem { enabled: false, reason_key: Some("grid.copyAs.empty"), ..entry }
    }
}

/// “复制为”子菜单：行、列、各种文本格式、SQL 字面量与 INSERT。
fn grid_copy_as(facts: &GridMenuFacts, row_only: bool) -> MenuItem {
    let mut copy_as = vec![item("grid-copy-row", "grid.menu.copyRow")];
    if !row_only {
        copy_as.push(item("grid-copy-column", "grid.menu.copyColumn"));
    }
    copy_as.push(sep(needs_selection(item("grid-copy-as-tsv", "grid.copyAs.tsv"), facts)));
    copy_as.push(needs_selection(item("grid-copy-as-csv", "grid.copyAs.csv"), facts));
    copy_as.push(needs_selection(item("grid-copy-as-json", "grid.copyAs.json"), facts));
    copy_as.push(needs_selection(item("grid-copy-as-markdown", "grid.copyAs.markdown"), facts));
    copy_as.push(sep(item("copy-sql-value", "grid.copyAs.sqlLiteral")));
    copy_as.push(needs_selection(item("grid-copy-as-insert", "grid.copyAs.insert"), facts));
    branch("submenu-copy-as", "grid.menu.copyAs", IconName::ClipboardList, copy_as)
}

/// 行操作子菜单：新增、复制为新行、记录视图、撤销此行、撤销全部暂存。
fn grid_row_ops_submenu(facts: &GridMenuFacts, include_record: bool) -> MenuItem {
    let mut children = vec![
        with_icon(writable_only(item("grid-insert", "grid.action.insert"), facts), IconName::Plus),
        with_icon(writable_only(item("grid-clone-row", "grid.write.clone"), facts), IconName::CopyPlus),
    ];
    if include_record {
        children.push(sep(with_icon(item("grid-record-toggle", "grid.record.open"), IconName::PanelRight)));
    }
    if facts.row_dirty {
        children.push(sep(with_icon(item("grid-undo-row", "grid.write.undoRow"), IconName::RotateCcw)));
    }
    if facts.dirty {
        children.push(with_icon(item("grid-undo", "grid.menu.undo"), IconName::Undo2));
    }
    branch("submenu-row-ops", "grid.menu.rowOps", IconName::Rows3, children)
}

/// 设值子菜单：收拢设为 NULL、空字符串、默认值与批量选区设值，避免低频设值动作铺满一级菜单。
fn grid_set_value_submenu(facts: &GridMenuFacts) -> MenuItem {
    let chord = |id: &str| crate::app::keymap::shortcut(id).map(crate::app::keymap::Shortcut::chord);
    let valued = |entry: MenuItem, id: &str| match chord(id) {
        Some(found) => keyed(entry, found),
        None => entry,
    };
    let children = vec![
        valued(with_icon(writable_only(item("grid-set-null", "grid.menu.setNull"), facts), IconName::Eraser), "grid-set-null"),
        valued(with_icon(writable_only(item("grid-set-empty", "grid.value.setEmpty"), facts), IconName::Space), "grid-set-empty"),
        valued(with_icon(writable_only(item("grid-set-default", "grid.value.setDefault"), facts), IconName::RotateCcw), "grid-set-default"),
        sep(with_icon(writable_only(item("grid-selection-set", "grid.write.setValue"), facts), IconName::ListChecks)),
    ];
    branch("submenu-set-value", "grid.menu.setValue", IconName::SlidersHorizontal, children)
}

/// 筛选与排序子菜单：一级保留高频“按此值筛选”，排除与排序收进二级菜单保持精炼。
fn grid_filter_sort_submenu(facts: &GridMenuFacts) -> MenuItem {
    let mut children = vec![
        with_icon(item("grid-filter-exclude", "grid.menu.filterExclude"), IconName::Ban),
        sep(with_icon(item("grid-column:column-sort-asc", "grid.menu.sortAsc"), IconName::ArrowUpNarrowWide)),
        with_icon(item("grid-column:column-sort-desc", "grid.menu.sortDesc"), IconName::ArrowDownWideNarrow),
    ];
    if facts.conditions {
        children.push(sep(with_icon(item("grid-clear-conditions", "grid.menu.clearConditions"), IconName::FunnelX)));
    }
    branch("submenu-filter-sort", "grid.menu.filterSort", IconName::ListFilter, children)
}

/// 删除行条目：可写时标红并带 Delete 快捷键，只读时禁用且说明原因。
fn grid_delete_row_item(facts: &GridMenuFacts) -> MenuItem {
    let mut delete = keyed(with_icon(writable_only(item("mark-delete", "grid.menu.markDelete"), facts), IconName::Trash), "Delete");
    delete.danger = facts.writable;
    delete
}

/// 生成 SQL 子菜单：单元格菜单带按格、按列的 WHERE，行头菜单只有整行。
fn grid_sql(row_only: bool) -> MenuItem {
    let mut children = vec![item("grid-sql-select", "grid.sql.select"), item("grid-sql-update", "grid.sql.update")];
    if !row_only {
        children.push(sep(item("grid-copy-where", "grid.sql.whereCell")));
    }
    children.push(item("grid-copy-row-where", "grid.sql.whereRow"));
    if !row_only {
        children.push(item("grid-copy-column-where", "grid.sql.whereColumn"));
    }
    branch("submenu-grid-sql", "grid.menu.generateSql", IconName::Braces, children)
}

/// 网格（表数据与查询结果共用）唯一的一套右键菜单。按落点分两种：
/// - 单元格：复制 → 编辑/设值（长值/预览才显示“查看完整值”）→ 筛选/排序 → 行操作/删除 → 生成 SQL/刷新；
/// - 行头（行号列、行尾空白）：整行复制 → 记录视图 → 行操作/删除 → 生成 SQL。
///
/// 列头菜单由表头自己处理（排序、筛选、适配列宽、复制列名、冻结与隐藏）。
/// 不可写时写入项保留但禁用，并显示会话给出的具体原因。
pub fn grid_items(facts: &GridMenuFacts) -> Vec<MenuItem> {
    let row_only = facts.area == GridMenuArea::RowHeader;
    let mut items = vec![keyed(with_icon(item("copy-region", "grid.menu.copy"), IconName::Copy), "Mod+C"), grid_copy_as(facts, row_only)];
    if row_only {
        items.push(sep(with_icon(item("grid-record-toggle", "grid.record.open"), IconName::PanelRight)));
        items.push(sep(grid_row_ops_submenu(facts, false)));
        items.push(with_icon(writable_only(item("grid-selection-set", "grid.write.setValue"), facts), IconName::ListChecks));
        items.push(grid_delete_row_item(facts));
        items.push(sep(grid_sql(true)));
    } else {
        let mut first_edit = true;
        if facts.needs_full_viewer {
            items.push(sep(keyed(with_icon(item("grid-value-open", "grid.value.openFull"), IconName::Eye), "Mod+Enter")));
            first_edit = false;
        }
        let edit_cell = keyed(with_icon(writable_only(item("edit-cell", "grid.menu.editCell"), facts), IconName::SquarePen), "Enter");
        items.push(if first_edit { sep(edit_cell) } else { edit_cell });
        items.push(grid_set_value_submenu(facts));
        if facts.cell_dirty {
            items.push(with_icon(item("grid-undo-cell", "grid.write.undoCell"), IconName::Undo2));
        }
        items.push(sep(with_icon(item("grid-filter-value", "grid.menu.filterByValue"), IconName::Funnel)));
        items.push(grid_filter_sort_submenu(facts));
        if facts.foreign_key {
            items.push(sep(with_icon(item("grid-fk-jump", "grid.fk.jump"), IconName::Link)));
            items.push(with_icon(item("grid-fk-select", "grid.fk.select"), IconName::Search));
        }
        items.push(sep(grid_row_ops_submenu(facts, true)));
        items.push(grid_delete_row_item(facts));
        items.push(sep(grid_sql(false)));
    }
    if facts.unresolved {
        items.push(with_icon(item("grid-full-values", "grid.action.readFull"), IconName::Download));
    }
    if facts.table {
        items.push(with_icon(item("grid-refresh", "grid.menu.refresh"), IconName::RefreshCw));
    }
    items
}

pub use crate::app::views::query::ResultsMenuFacts;

/// 结果区菜单：复制 SQL / 消息、全屏或还原、收起或展开、关闭结果。
/// 菜单内容只与结果区有关，不再落到编辑器菜单。
pub fn results_items(facts: &ResultsMenuFacts) -> Vec<MenuItem> {
    use crate::app::views::query::ResultLayout;
    let gate = |entry: MenuItem, enabled: bool, reason: &'static str| if enabled { entry } else { MenuItem { enabled: false, reason_key: Some(reason), ..entry } };
    let maximized = facts.layout == ResultLayout::Maximized;
    let collapsed = facts.layout == ResultLayout::Collapsed;
    vec![
        with_icon(gate(item("result-copy-sql", "query.results.menu.copySql"), facts.has_sql, "query.results.menu.noSql"), IconName::Copy),
        with_icon(gate(item("result-copy-messages", "query.results.menu.copyMessages"), facts.has_messages, "query.log.empty"), IconName::ClipboardList),
        sep(with_icon(
            gate(
                item("result-maximize", if maximized { "query.results.menu.restore" } else { "query.results.menu.maximize" }),
                facts.has_result || maximized,
                "query.results.menu.noResult",
            ),
            if maximized { IconName::Minimize2 } else { IconName::Maximize2 },
        )),
        with_icon(
            item("result-collapse", if collapsed { "query.results.menu.expand" } else { "query.results.menu.collapse" }),
            if collapsed { IconName::ChevronUp } else { IconName::ChevronDown },
        ),
        sep(with_icon(
            gate(
                gate(item("result-close", "query.results.menu.close"), facts.has_result, "query.results.menu.noResult"),
                !collapsed,
                "query.results.menu.closed",
            ),
            IconName::X,
        )),
    ]
}

/// 表菜单里的对比入口：多选了两张及以上时是“对比表”（正好两张才可用，其他数量禁用并说明原因）；
/// 否则是单表的“对比表…”，打开对比并预填基准侧。
fn compare_table_item(selected_tables: usize) -> MenuItem {
    if selected_tables >= 2 {
        let entry = if selected_tables == 2 {
            item("compare-tables", "catalog.tree.compareTables")
        } else {
            disabled("compare-tables", "catalog.tree.compareTables", "catalog.tree.compareNeedsTwo")
        };
        with_icon(entry, IconName::GitCompare)
    } else {
        with_icon(item("compare-table", "catalog.tree.compareTable"), IconName::GitCompare)
    }
}

fn object_tree_items(target: MenuTarget, facts: Option<ObjectFacts>, selected_tables: usize) -> Vec<MenuItem> {
    if target == MenuTarget::Column {
        return vec![
            with_icon(item("tree-copy-column", "catalog.tree.copyColumn"), IconName::Copy),
            with_icon(item("tree-insert-column", "catalog.tree.insertColumn"), IconName::SquarePen),
        ];
    }
    if target == MenuTarget::Scope {
        let mut items = vec![
            with_icon(item("tree-new-query", "catalog.tree.newQueryHere"), IconName::SquareTerminal),
            with_icon(item("tree-copy-name", "catalog.tree.copyFullName"), IconName::Copy),
            with_icon(item("tree-refresh-node", "catalog.tree.refreshNode"), IconName::RefreshCw),
        ];
        // 没带引擎事实时仍给出管理入口；Redis / MongoDB 明确排除。
        let relational = facts.map(|facts| facts.engine.is_relational()).unwrap_or(true);
        if relational {
            items.push(with_icon(item("tree-create-table", "structure.action.createTable"), IconName::Plus));
            // 对比库留在库/范围行上；表和其它对象改用“对比表”。
            items.push(with_icon(item("compare-object", "shell.command.compare"), IconName::GitCompare));
            items.push(with_icon(item("open-admin", "ui.tool.admin"), IconName::Gauge));
        }
        return items;
    }
    if target == MenuTarget::DocumentObject {
        return vec![
            with_icon(item("tree-open-data", "catalog.tree.openData"), IconName::Table),
            disabled("open-structure", "catalog.tree.viewStructure", "catalog.tree.noStructure"),
            with_icon(item("tree-new-query", "catalog.tree.newQueryHere"), IconName::SquareTerminal),
            with_icon(item("tree-copy-name", "catalog.tree.copyFullName"), IconName::Copy),
            with_icon(item("tree-refresh-node", "catalog.tree.refreshNode"), IconName::RefreshCw),
            branch(
                "submenu-tools",
                "catalog.menu.tools",
                IconName::FolderOpen,
                vec![
                    disabled("open-diagram", "catalog.tree.diagram", "diagram.unsupported"),
                    disabled("exchange-object", "shell.command.openExchange", "catalog.tree.relationalOnly"),
                ],
            ),
        ];
    }
    if target == MenuTarget::Connection {
        // 连接节点：连接与查询在上，配置居中，删除在最下。
        return vec![
            with_icon(item("conn-connect", "connections.page.connect"), IconName::Plug),
            with_icon(item("conn-disconnect", "connections.page.menuDisconnect"), IconName::Unplug),
            sep(with_icon(item("conn-new-query", "shell.command.newQuery"), IconName::SquareTerminal)),
            with_icon(item("tree-refresh-node", "catalog.tree.refreshNode"), IconName::RefreshCw),
            with_icon(item("open-admin", "ui.tool.admin"), IconName::Gauge),
            sep(with_icon(item("conn-edit", "connections.page.menuEdit"), IconName::Pencil)),
            with_icon(item("conn-duplicate", "common.copy"), IconName::Copy),
            with_icon(item("conn-test", "connections.editor.test.button"), IconName::Zap),
            sep(with_icon(danger("conn-delete", "connections.page.menuDelete"), IconName::Trash)),
        ];
    }
    // 表/视图（以及例程等无数据对象）的菜单：常用在上、危险在下，不放低频项。
    // 打开 → 复制名称 → 生成 SQL（含建表语句）→ 工具 → 危险操作。
    // “刷新此节点”交给资源管理器的刷新按钮与连接/分组菜单；“插入到编辑器”由“复制名称”与模板覆盖。
    let data_object = target != MenuTarget::NonDataObject;
    let relational = facts.is_some_and(|facts| facts.engine.is_relational());
    let table = facts.is_some_and(|facts| facts.kind == ObjectKind::Table);
    let view = facts.is_some_and(|facts| facts.kind == ObjectKind::View);
    // 事件、例程与触发器没有结构页，但有统一对象编辑器：那一格就换成编辑入口。
    // 用方言自己声明的“事件”能力判断家族（只有 MySQL / MariaDB 声明），主代码不写死引擎变体。
    let editable_object = facts.is_some_and(|facts| {
        crate::app::views::object_editor::editable(facts.kind) && crate::app::views::admin::sections_for(facts.engine.as_str()).events
    });
    let mut items = vec![
        if data_object {
            with_icon(item("tree-open-data", "catalog.tree.openData"), IconName::Table)
        } else {
            disabled("tree-open-data", "catalog.tree.openData", "catalog.tree.noData")
        },
        if editable_object {
            with_icon(item("open-object-editor", "objectEditor.title"), IconName::SquarePen)
        } else if data_object {
            with_icon(item("open-structure", "catalog.tree.viewStructure"), IconName::TableProperties)
        } else {
            disabled("open-structure", "catalog.tree.viewStructure", "catalog.tree.noStructure")
        },
        with_icon(item("tree-new-query", "catalog.tree.newQueryHere"), IconName::SquareTerminal),
        sep(with_icon(item("tree-copy-name", "catalog.tree.copyFullName"), IconName::Copy)),
    ];

    let mut sql = Vec::new();
    if relational && target == MenuTarget::Object && (table || view) {
        sql.extend([
            item("tree-select-sql", "catalog.tree.templateSelect"),
            item("tree-template-insert", "catalog.tree.templateInsert"),
            item("tree-template-update", "catalog.tree.templateUpdate"),
            item("tree-template-delete", "catalog.tree.templateDelete"),
        ]);
    }
    if let Some(facts) = facts.filter(|facts| facts.engine.is_relational()) {
        if ddl_available(facts.engine, facts.kind) {
            let first = sql.is_empty();
            let mut view_ddl = item("tree-view-ddl", "catalog.tree.viewDdl");
            view_ddl.separator_before = !first;
            sql.push(view_ddl);
            sql.push(item("tree-copy-ddl", "catalog.tree.copyDdl"));
        }
    }
    if !sql.is_empty() {
        items.push(branch("submenu-sql", "catalog.menu.generateSql", IconName::Braces, sql));
    }
    // 名称/限定名插入编辑器：放在生成 SQL 之外的一个入口，供写查询时使用。
    items.push(with_icon(item("tree-insert-object", "catalog.menu.insertName"), IconName::SquarePen));

    // 工具：只给关系型对象，不排一行灰色项。
    if relational {
        items.push(sep(with_icon(item("exchange-object", "shell.command.openExchange"), IconName::ArrowDownUp)));
        if data_object {
            items.push(with_icon(item("open-diagram", "catalog.tree.diagram"), IconName::ChartNetwork));
        }
        if target == MenuTarget::Object && table {
            items.push(compare_table_item(selected_tables));
        }
    }

    // 危险操作平铺在最下面：红色、带省略号表示还要确认，不藏进二级菜单。
    if relational && target == MenuTarget::Object && table {
        items.push(sep(with_icon(item("tree-rename-table", "catalog.tree.renameTable"), IconName::Pencil)));
        let mut truncate = with_icon(danger("tree-truncate-table", "catalog.tree.truncateTable"), IconName::Eraser);
        truncate.danger = true;
        items.push(truncate);
        items.push(with_icon(danger("tree-drop-object", "catalog.tree.dropTable"), IconName::Trash));
    } else if relational && target == MenuTarget::Object && view {
        items.push(sep(with_icon(danger("tree-drop-object", "catalog.tree.dropView"), IconName::Trash)));
    }
    items
}

/// 对象树里一个对象行的事实：引擎与种类。DDL、模板与危险项都据此门控。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjectFacts {
    pub engine: Engine,
    pub kind: ObjectKind,
}

/// 对象树右键菜单：在六类菜单的对象树条目上，按这一行的引擎与种类补上
/// “刷新此节点”“查看/复制 DDL”“SQL 模板”与对象级危险操作。
///
/// - 范围行（连接/库/模式/种类分组/键空间）只多一个“刷新此节点”。
/// - DDL 项只给关系型对象行；读不到定义时禁用并说明原因，不打开空查看器。
/// - 模板与危险项只给关系型引擎的表/视图；清空与重命名只给表。
///   MongoDB、Redis、例程/触发器/序列等、范围行与列行都没有这些项（R11）。
/// - 按资源树里 Ctrl/⌘ 多选的表数量决定“对比表”的可用状态。
pub fn tree_menu_items_with_selection(target: MenuTarget, facts: Option<ObjectFacts>, selected_tables: usize) -> Vec<MenuItem> {
    object_tree_items(target, facts, selected_tables)
}


/// 带动态命令、静态文案的条目：折叠/展开、重命名这类目标写在命令里的动作。
fn targeted(id: &'static str, label_key: &'static str, action: String) -> MenuItem {
    MenuItem { action: Some(action), ..leaf(id, label_key, false, true, None) }
}

/// 对象概览里一行的菜单（这一行还没读进对象树时用；读进来了就用对象树同一册菜单）。
/// 表/视图：打开数据、查看结构、新建查询、复制名称；库/模式：打开概览、新建查询、复制名称。
pub fn overview_menu_items(name: &str, object: bool, relational: bool) -> Vec<MenuItem> {
    let mut items = Vec::new();
    if object {
        items.push(with_icon(targeted("overview-open-data", "catalog.tree.openData", format!("overview-open-data:{name}")), IconName::Table));
        items.push(with_icon(
            targeted("overview-open-structure", "catalog.tree.viewStructure", format!("overview-open-structure:{name}")),
            IconName::TableProperties,
        ));
    } else {
        items.push(with_icon(targeted("overview-open-child", "catalog.overview.open", format!("overview-open-child:{name}")), IconName::LayoutDashboard));
    }
    if relational {
        items.push(sep(with_icon(
            targeted("overview-new-query", "catalog.tree.newQueryHere", format!("overview-new-query:{name}")),
            IconName::SquareTerminal,
        )));
    }
    let mut copy_name = with_icon(targeted("overview-copy-name", "catalog.tree.copyFullName", format!("overview-copy-name:{name}")), IconName::Copy);
    copy_name.shortcut = command_chord("tree-copy-name");
    items.push(copy_name);
    items
}

/// 关系图里的表还没读进对象树时的表级菜单：打开数据、查看结构、复制名称。
pub fn diagram_fallback_items(name: &str) -> Vec<MenuItem> {
    vec![
        with_icon(targeted("diagram-open-data", "catalog.tree.openData", format!("diagram-open-data:{name}")), IconName::Table),
        with_icon(targeted("diagram-open-structure", "catalog.tree.viewStructure", format!("diagram-open-structure:{name}")), IconName::TableProperties),
        sep(with_icon(targeted("diagram-copy-name", "catalog.tree.copyFullName", format!("diagram-copy-name:{name}")), IconName::Copy)),
    ]
}

/// 关系图自己的表级动作：高亮关联、展开/折叠列。放在菜单末尾，前面加分隔线。
pub fn diagram_extra_items(name: &str) -> Vec<MenuItem> {
    vec![
        sep(with_icon(targeted("diagram-focus", "diagram.menu.related", format!("diagram-focus:{name}")), IconName::LocateFixed)),
        with_icon(targeted("diagram-expand", "diagram.menu.toggleColumns", format!("diagram-expand:{name}")), IconName::ListCollapse),
    ]
}

/// 只读行列表（库概览、历史）的复制条目：与 `ui::read_table` 的右键菜单同一组方式与文案。
/// 命令为 `{prefix}:{kind}`，由各列表按当前多选与右键所在的列生成文本。第一项前加分隔线。
pub fn row_copy_items(prefix: &str) -> Vec<MenuItem> {
    use crate::ui::read_table::CopyKind;
    CopyKind::MENU
        .iter()
        .enumerate()
        .map(|(index, kind)| {
            let entry = with_icon(targeted(kind.id(), kind.label_key(), format!("{prefix}:{}", row_copy_kind_id(*kind))), IconName::Copy);
            if index == 0 {
                sep(entry)
            } else {
                entry
            }
        })
        .collect()
}

/// 复制方式在命令里的名字。
pub fn row_copy_kind_id(kind: crate::ui::read_table::CopyKind) -> &'static str {
    use crate::ui::read_table::CopyKind;
    match kind {
        CopyKind::Value => "value",
        CopyKind::Row => "row",
        CopyKind::Column => "column",
        CopyKind::Tsv => "tsv",
        CopyKind::Csv => "csv",
        CopyKind::Json => "json",
    }
}

pub fn parse_row_copy_kind(id: &str) -> Option<crate::ui::read_table::CopyKind> {
    crate::ui::read_table::CopyKind::MENU.into_iter().find(|kind| row_copy_kind_id(*kind) == id)
}

/// 资源管理器分组标题的菜单：新建、折叠/展开、重命名、删除（连接保留）。
pub fn group_menu_items(group_id: &str, collapsed: bool) -> Vec<MenuItem> {
    let toggle_key = if collapsed { "ui.group.expand" } else { "ui.group.collapse" };
    vec![
        with_icon(targeted("conn-new-in-group", "conn.page.newInGroup", format!("conn-new-in-group:{group_id}")), IconName::Plus),
        with_icon(item("group-new", "ui.group.new"), IconName::FolderPlus),
        with_icon(targeted("group-toggle", toggle_key, format!("group-toggle:{group_id}")), IconName::ChevronDown),
        with_icon(targeted("group-rename", "ui.group.rename", format!("group-rename:{group_id}")), IconName::SquarePen),
        sep(with_icon(targeted("group-move-up", "ui.group.moveUp", format!("group-move-up:{group_id}")), IconName::ChevronUp)),
        with_icon(targeted("group-move-down", "ui.group.moveDown", format!("group-move-down:{group_id}")), IconName::ChevronDown),
        MenuItem {
            danger: true,
            separator_before: true,
            ..targeted("group-delete", "ui.group.delete", format!("group-delete:{group_id}"))
        },
    ]
}

/// R6：连接菜单里的“上移 / 下移”：在所在分组（或未分组）里移动一格；已在两端的那一项禁用。
pub fn move_step_items(connection_id: &str, first: bool, last: bool) -> Vec<MenuItem> {
    let mut up = with_icon(targeted("group-conn-up", "ui.group.moveUp", format!("group-conn-up:{connection_id}")), IconName::ChevronUp);
    up.enabled = !first;
    up.separator_before = true;
    let mut down = with_icon(targeted("group-conn-down", "ui.group.moveDown", format!("group-conn-down:{connection_id}")), IconName::ChevronDown);
    down.enabled = !last;
    vec![up, down]
}

/// 连接菜单里的“移动到分组”子菜单。拖拽与这条菜单落同一个 Store 命令。
pub fn move_to_group_branch(
    connection_id: &str,
    groups: &[crate::connections::groups::ConnectionGroup],
    current: Option<&str>,
) -> MenuItem {
    let mut children = Vec::new();
    for group in groups {
        let mut entry = dynamic(
            "group-assign",
            "ui.group.moveTo",
            group.name.clone(),
            format!("group-assign:{connection_id}\u{1}{}", group.id),
        );
        // 已经在这个分组里：标出来，不给重复动作。
        if current == Some(group.id.as_str()) {
            entry.enabled = false;
            entry.reason_key = Some("ui.group.alreadyHere");
        }
        children.push(with_icon(entry, IconName::Folder));
    }
    if children.is_empty() {
        children.push(disabled("group-assign", "ui.group.none", "ui.group.noneHint"));
    }
    if current.is_some() {
        let out = MenuItem {
            separator_before: true,
            ..targeted("group-assign", "ui.group.moveOut", format!("group-assign:{connection_id}\u{1}"))
        };
        children.push(out);
    }
    let mut branch = branch("submenu-move-group", "ui.group.moveTo", IconName::Folder, children);
    branch.separator_before = true;
    branch
}

#[derive(Clone, Debug)]
pub struct OpenMenu {
    pub place: MenuPlace,
    pub items: Vec<MenuItem>,
    pub index: usize,
    /// 打开的子菜单：(父下标, 子下标)。
    pub submenu: Option<(usize, usize)>,
}

impl OpenMenu {
    pub fn new(place: MenuPlace, target: MenuTarget) -> Self {
        Self::with_items(place, menu_items(place, target))
    }

    pub fn with_items(place: MenuPlace, items: Vec<MenuItem>) -> Self {
        let index = items.iter().position(|item| item.enabled).unwrap_or(0);
        Self { place, items, index, submenu: None }
    }

    pub fn move_by(&mut self, step: isize) {
        if let Some((parent, child)) = self.submenu {
            let Some(children) = self.items.get(parent).map(|item| &item.children) else {
                self.submenu = None;
                return;
            };
            let enabled: Vec<usize> = children.iter().enumerate().filter(|(_, item)| item.enabled).map(|(index, _)| index).collect();
            if enabled.is_empty() {
                return;
            }
            let current = enabled.iter().position(|index| *index == child).unwrap_or(0);
            let next = if step >= 0 {
                enabled[(current + 1) % enabled.len()]
            } else {
                enabled[(current + enabled.len() - 1) % enabled.len()]
            };
            self.submenu = Some((parent, next));
            return;
        }
        if self.items.is_empty() {
            return;
        }
        let enabled: Vec<usize> = self.items.iter().enumerate().filter(|(_, item)| item.enabled).map(|(index, _)| index).collect();
        if enabled.is_empty() {
            return;
        }
        let current = enabled.iter().position(|index| *index == self.index).unwrap_or(0);
        let next = if step >= 0 {
            enabled[(current + 1) % enabled.len()]
        } else {
            enabled[(current + enabled.len() - 1) % enabled.len()]
        };
        self.index = next;
    }

    pub fn home(&mut self) {
        if let Some((parent, _)) = self.submenu {
            if let Some(child) = self.items.get(parent).and_then(|item| item.children.iter().position(|child| child.enabled)) {
                self.submenu = Some((parent, child));
            }
            return;
        }
        if let Some(index) = self.items.iter().position(|item| item.enabled) {
            self.index = index;
        }
    }

    pub fn end(&mut self) {
        if let Some((parent, _)) = self.submenu {
            if let Some(child) = self.items.get(parent).and_then(|item| item.children.iter().rposition(|child| child.enabled)) {
                self.submenu = Some((parent, child));
            }
            return;
        }
        if let Some(index) = self.items.iter().rposition(|item| item.enabled) {
            self.index = index;
        }
    }

    /// 有子菜单的当前项展开，并落在第一个可用子项。
    pub fn open_submenu(&mut self) -> bool {
        let Some(parent) = self.items.get(self.index) else { return false };
        if parent.children.is_empty() || !parent.enabled {
            return false;
        }
        let child = parent.children.iter().position(|item| item.enabled).unwrap_or(0);
        self.submenu = Some((self.index, child));
        true
    }

    pub fn close_submenu(&mut self) -> bool {
        self.submenu.take().is_some()
    }

    /// 悬停父项：切到这一项；有子菜单就换开它，没有就收起。
    pub fn hover(&mut self, index: usize) {
        if self.items.get(index).is_none() {
            return;
        }
        self.index = index;
        if self.items[index].children.is_empty() || !self.items[index].enabled {
            self.submenu = None;
            return;
        }
        let child = self.items[index].children.iter().position(|item| item.enabled).unwrap_or(0);
        self.submenu = Some((index, child));
    }

    pub fn current(&self) -> Option<&MenuItem> {
        if let Some((parent, child)) = self.submenu {
            return self.items.get(parent).and_then(|item| item.children.get(child)).filter(|item| item.enabled);
        }
        self.items.get(self.index).filter(|item| item.enabled && item.children.is_empty())
    }

    pub fn active_parent(&self) -> Option<&MenuItem> {
        self.items.get(self.index)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavKey {
    Escape,
    ArrowDown,
    ArrowUp,
    ArrowLeft,
    ArrowRight,
    Enter,
    Home,
    End,
}
