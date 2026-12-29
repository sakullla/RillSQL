//! 合并后的侧栏：搜索、“对象 / 查询 / 历史”切换、列表，底部是新建连接、连接管理、明暗切换与设置。
//!
//! 对象树的行仍由 `chrome.rs` 画；这里负责侧栏骨架、固定与最近对象、查询与历史的快速列表。
//! 每一段单独成函数且不内联：合在一起时未优化构建的栈帧会撑爆 Windows 主线程。

use gpui_kit::assets::IconName;
use gpui_kit::component::Size;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, ClickEvent, Context, DragMoveEvent, FontWeight, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window, div, point, px,
};

use crate::adapters::Workbench as WorkbenchKind;
use crate::app::views::history::{local_timestamp, HistorySection, ListPhase, RunStatus};
use crate::app::{AppPage, FocusTarget};
use crate::ui::kit::{self, IconSize, Palette, Radius, ScrollAreaExt as _, Space, Tip as _, TypeScale};

use super::chrome::{act, one_line};
use super::explorer::{ExplorerItem, ExplorerRow};
use super::model::DraftField;
use super::shortcuts::{ShortcutFailure, SidebarSection};
use super::view::Workbench;

/// 侧栏宽到能放下完整的“新建连接”时才写全，窄了只写“新建”。
const FOOTER_FULL_LABEL_MIN_W: f32 = 240.;
/// 侧栏行的左右内边距。
const ROW_PAD: f32 = Space::MD;
/// 列表右侧留出滚动条的位置，滚动条不压在选中行的圆角和行尾状态上。
const LIST_PAD_R: f32 = Space::LG;

/// 快捷对象的元素 id：测试与无障碍定位用，名字放在最前。
pub(super) fn shortcut_element_id(kind: &str, key: &str) -> SharedString {
    let mut parts: Vec<&str> = key.split('\u{1}').collect();
    parts.reverse();
    SharedString::from(format!("{kind}-{}", parts.join("-")))
}

impl Workbench {
    /// 侧栏整体。停靠与覆盖共用同一份内容，只有外面的容器不同。
    pub(super) fn sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = Palette::of(cx);
        let width = self.model.layout().sidebar_width as f32;
        let dragging = self.model.sidebar_dragging;
        let search = self.sidebar_search_row(&p, window, cx);
        let sections = self.sidebar_sections(&p, cx);
        let body = self.sidebar_body(&p, window, cx);
        let footer = self.sidebar_footer(width, &p, cx);
        let column = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(search)
            .child(sections)
            .child(body)
            .child(footer);
        let entity = cx.entity().downgrade();
        let handle = kit::resize_handle_plain("sidebar-resize", self.t("shell.sidebar.explorer"), dragging, &p, move |_, _, cx| {
            if let Some(entity) = entity.upgrade() {
                entity.update(cx, |this, cx| {
                    this.model.reset_sidebar_width();
                    this.persist_if_needed(cx);
                    cx.notify();
                });
            }
        });
        div()
            .id("sidebar")
            .test_support()
            .role(Role::Navigation)
            .aria_label(self.t("shell.sidebar.explorer"))
            .aria_expanded(self.model.shell.sidebar_open)
            .flex_none()
            .w(px(width))
            .h_full()
            .flex()
            .bg(p.chrome)
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<kit::ResizeDrag>, _, cx| {
                if event.drag(cx).key.as_ref() != "sidebar-resize" {
                    return;
                }
                let width = f32::from(event.event.position.x - event.bounds.left());
                this.model.set_sidebar_width(width);
                this.model.sidebar_dragging = true;
                cx.notify();
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, cx| this.finish_sidebar_drag(cx)))
            // 拖到最窄或最宽之后指针已经离开侧栏，在外面松手也要收尾并记下宽度。
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, _, cx| this.finish_sidebar_drag(cx)))
            .capture_key_down(cx.listener(Self::sidebar_search_key))
            .child(column)
            .child(handle)
            .into_any_element()
    }

    fn finish_sidebar_drag(&mut self, cx: &mut Context<Self>) {
        if self.model.sidebar_dragging {
            self.model.sidebar_dragging = false;
            self.persist_if_needed(cx);
            cx.notify();
        }
    }

    /// 侧栏对象搜索的键盘归属：输入框聚焦或结果面板打开时，方向键/Enter/Shift+Enter/Esc 直接操作结果，
    /// 不让输入框先吞掉 Enter 或让方向键落到对象树上。
    fn sidebar_search_key(&mut self, event: &gpui_kit::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.shell.palette_open || self.model.menu.is_some() || self.model.conn_modal.open || self.model.password_prompt.is_some() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let section = self.model.shortcuts.section;
        let field = section.search_field();
        let focused = self.fields.is_focused(field, window, cx);
        if section != SidebarSection::Objects {
            if !focused {
                return;
            }
            match key {
                "escape" => {
                    self.model.set_field(field, String::new());
                    self.model.shell.focus = FocusTarget::Sidebar;
                    window.focus(&self.nav_focus, cx);
                }
                "up" | "down" | "enter" if !event.keystroke.modifiers.modified() => {
                    use super::menus::NavKey;
                    if key == "enter" && self.model.shortcuts.list_cursor.is_none() {
                        self.sidebar_quick_key(NavKey::Home, cx);
                    }
                    self.sidebar_quick_key(match key {
                        "up" => NavKey::ArrowUp,
                        "down" => NavKey::ArrowDown,
                        _ => NavKey::Enter,
                    }, cx);
                }
                _ => return,
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if !self.model.sidebar_search_active() && !focused {
            return;
        }
        let hits = self.model.object_search.sidebar.hits().len();
        match key {
            "escape" => {
                cx.stop_propagation();
                if !self.model.object_search.sidebar.query.trim().is_empty() {
                    self.perform("object-search-clear", cx);
                }
                self.model.shell.focus = FocusTarget::Sidebar;
                window.focus(&self.nav_focus, cx);
                cx.notify();
            }
            "up" | "down" => {
                if hits > 0 || focused {
                    cx.stop_propagation();
                }
                if hits > 0 {
                    let delta = if key == "up" { -1 } else { 1 };
                    self.model.move_object_search_selection(super::search::SearchSlotKind::Sidebar, delta);
                }
                cx.notify();
            }
            "enter" if focused || hits > 0 => {
                cx.stop_propagation();
                if hits > 0 {
                    let index = self.model.object_search.sidebar.selected_index();
                    let command = if event.keystroke.modifiers.shift {
                        format!("object-search-secondary:s:{index}")
                    } else {
                        format!("object-search-open:s:{index}")
                    };
                    self.perform(&command, cx);
                }
                cx.notify();
            }
            _ => {}
        }
    }

    /// 搜索框跟随当前分区，右侧保留命令面板入口。
    #[inline(never)]
    fn sidebar_search_row(&mut self, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let section = self.model.shortcuts.section;
        let field = section.search_field();
        let placeholder = self.model.text(match section {
            SidebarSection::Objects => "ui.objectSearch.placeholder",
            SidebarSection::Queries => "ui.sidebar.searchQueries",
            SidebarSection::History => "ui.sidebar.searchHistory",
        });
        let (search, _) = self.field_input(field, &placeholder, false, window, cx);
        if self.focus_explorer_filter {
            self.focus_explorer_filter = false;
            self.fields.focus(field, window, cx);
        }
        let mut search = search.prefix(kit::input_prefix(IconName::Search, IconSize::INLINE, p.text_faint)).cleanable(true);
        // 有输入时右端是清除按钮，两者不同时出现。
        if self.model.field_value(field).is_empty() {
            let chord = crate::app::keymap::hint("command-palette");
            let label = self.t("shell.palette.title");
            search = search.suffix(
                kit::interactive_states(div().id("sidebar-palette"), p, false)
                    .test_support()
                    .role(Role::Button)
                    .aria_label(label.clone())
                    .tooltip_text(label)
                    .flex_none()
                    .rounded(px(Radius::TAG))
                    .hover(|style| style.bg(p.hover))
                    // 没有绑定时仍要能点开命令面板，换成图标。
                    .child(match chord {
                        Some(chord) => kit::kbd(chord, p),
                        None => kit::icon(IconName::SquareTerminal, IconSize::INLINE, p.text_muted).into_any_element(),
                    })
                    .on_click(act("command-palette", cx)),
            );
        }
        div()
            .id("sidebar-search")
            .flex_none()
            .px(px(ROW_PAD))
            .pt(px(Space::XXS))
            .pb(px(Space::MD))
            .child(search)
            .into_any_element()
    }

    /// “对象 / 查询 / 历史”切换条。在连接、历史、设置页上点“对象”就回到工作台。
    #[inline(never)]
    fn sidebar_sections(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let m = self.metrics();
        let current = self.model.shortcuts.section;
        let show_icons = self.model.layout().sidebar_width >= 236;
        let mut track = div()
            .id("sidebar-sections")
            .test_support()
            .role(Role::TabList)
            .aria_label(self.t("ui.sidebar.sections"))
            .w_full()
            .flex()
            .p(px(Space::XXS))
            .gap(px(Space::XXS))
            .rounded(px(Radius::CONTROL))
            .bg(p.badge);
        for section in SidebarSection::ALL {
            let selected = section == current;
            let glyph = match section {
                SidebarSection::Objects => IconName::Database,
                SidebarSection::Queries => IconName::SquareTerminal,
                SidebarSection::History => IconName::Clock,
            };
            let label = self.t(section.label_key());
            track = track.child(
                kit::interactive_states(div().id(SharedString::from(format!("sidebar-tab-{}", section.as_str()))), p, false)
                    .test_support()
                    .role(Role::Tab)
                    .aria_label(label.clone())
                    .aria_selected(selected)
                    .flex_1()
                    .min_w_0()
                    .h(px(m.control_h - Space::XXS))
                    .gap(px(Space::XS))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(Radius::TAG))
                    .text_size(px(TypeScale::SM))
                    .when(selected, |this| this.bg(kit::segment_selected_bg(p)).shadow_xs().text_color(p.accent_text).font_weight(FontWeight::SEMIBOLD))
                    .when(!selected, |this| this.text_color(p.text_muted).hover(|style| style.bg(p.active).text_color(p.text)))
                    .when(show_icons, |el| el.child(kit::icon(glyph, IconSize::INLINE, if selected { p.accent_text } else { p.text_muted })))
                    .child(div().min_w_0().truncate().child(label))
                    .on_click(act(format!("sidebar-section:{}", section.as_str()), cx)),
            );
        }
        div().flex_none().px(px(ROW_PAD)).pb(px(Space::SM)).child(track).into_any_element()
    }

    #[inline(never)]
    fn sidebar_body(&mut self, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.model.shortcuts.section == SidebarSection::Objects && self.model.sidebar_search_active() {
            return self.sidebar_search_panel(p, cx);
        }
        match self.model.shortcuts.section {
            SidebarSection::Objects => self.sidebar_objects(p, window, cx),
            section => self.sidebar_quick_list(section, p, cx),
        }
    }

    // ------------------------------------------------------------ 对象

    #[inline(never)]
    fn sidebar_objects(&mut self, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let filter = self.sidebar_tree_filter(p, window, cx);
        // 连接页自己有分组输入面板，同一个输入框不在两处同时画。
        let group_prompt = if self.model.shell.page == AppPage::Connections { None } else { self.group_prompt_panel(window, cx) };
        let list = self.sidebar_object_list(p, cx);
        // 工具栏独立于虚拟列表，浏览到很深的节点仍能筛选、定位或刷新。
        let heading = div().id("explorer-heading").test_support().flex_none()
            .h(px(self.metrics().control_h + Space::XS))
            .pl(px(Space::LG)).pr(px(ROW_PAD)).pb(px(Space::XS))
            .flex().items_center().gap(px(Space::XS))
            .child(
                div().flex_1().min_w_0().truncate().text_size(px(TypeScale::XS))
                    .font_weight(FontWeight::SEMIBOLD).text_color(p.text_muted)
                    .child(self.t("shell.sidebar.explorer")),
            )
            .child(self.sidebar_tree_tools(cx));
        div().flex_1().min_h_0().flex().flex_col()
            .child(heading).children(filter).children(group_prompt).child(list).into_any_element()
    }

    fn sidebar_tree_filter(&mut self, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.model.tree_filter_open {
            self.focus_tree_filter = false;
            return None;
        }
        let placeholder = self.model.text("ui.explorer.filterObjects");
        let (filter, state) = self.field_input(DraftField::ObjectFilter, &placeholder, false, window, cx);
        state.update(cx, |state, _| state.set_clean_on_escape(true));
        if self.focus_tree_filter {
            self.focus_tree_filter = false;
            self.fields.focus(DraftField::ObjectFilter, window, cx);
        }
        Some(
            div()
                .id("explorer-tree-filter")
                .test_support()
                .flex_none()
                .px(px(ROW_PAD))
                .pb(px(Space::XS))
                .child(filter.prefix(kit::input_prefix(IconName::ListFilter, IconSize::INLINE, p.text_faint)).cleanable(true))
                .into_any_element(),
        )
    }

    /// 固定、最近与对象树合成的一条列表。可见行先拍成扁平序列，渲染只创建视口窗口里的行。
    #[inline(never)]
    fn sidebar_object_list(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div()
            .id("explorer-list")
            .test_support()
            .track_focus(&self.nav_focus)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .scroll_area_y()
            .scroll_handle(&self.explorer_scroll)
            .pl(px(Space::SM))
            .pr(px(LIST_PAD_R))
            .pb(px(Space::MD));
        let mut items = self.model.sidebar_rows();
        let no_connections = self.model.connections.rows.is_empty();
        if no_connections {
            // 没有连接时下面画空态，不留上一次目录里的行。
            items.retain(|item| matches!(item, ExplorerItem::Section { .. } | ExplorerItem::Shortcut { .. } | ExplorerItem::ShortcutFailed { .. }));
        }
        let heights = self.model.explorer_heights(&items);
        let viewport = f32::from(self.explorer_scroll.bounds().size.height);
        // 跳转定义与键盘定位：把目标行滚进视口一次，滚过就清掉。
        let reveal = self.model.reveal_row.take().or_else(|| self.model.reveal_node.take().map(|id| format!("nav:{id}")));
        if let Some(index) = reveal.and_then(|reveal| items.iter().position(|item| item.id() == reveal)) {
            let offset = super::explorer::scroll_offset_for(&heights, index, viewport);
            self.explorer_scroll.set_offset(point(px(Space::ZERO), px(-offset)));
        }
        let scroll_top = -f32::from(self.explorer_scroll.offset().y);
        let window = super::explorer::window_rows(&heights, scroll_top, viewport, super::explorer::OVERSCAN_ROWS);
        if window.pad_top > 0. {
            list = list.child(div().id("explorer-pad-top").flex_none().h(px(window.pad_top)));
        }
        for item in &items[window.range.clone()] {
            let row = self.explorer_row(item, p, cx);
            // 定位命中的行短暂描边高亮；不改行高，不挡点击。
            if self.model.reveal_flash_active(&item.id()) {
                list = list.child(
                    div().relative().flex_none().child(row).child(
                        div()
                            .id("explorer-reveal-flash")
                            .test_support()
                            .absolute()
                            .inset_0()
                            .rounded(px(Radius::CONTROL))
                            .border_1()
                            .border_color(p.accent)
                            .bg(p.accent_soft.opacity(0.5)),
                    ),
                );
            } else {
                list = list.child(row);
            }
        }
        if window.pad_bottom > 0. {
            list = list.child(div().id("explorer-pad-bottom").flex_none().h(px(window.pad_bottom)));
        }
        if no_connections {
            list = list.child(self.sidebar_empty(p, cx));
        }
        list.into_any_element()
    }

    #[inline(never)]
    fn sidebar_empty(&mut self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        use crate::app::views::connections::ListState;
        match self.model.connections.list_state() {
            ListState::Loading => {
                let spinner = self.spinners.element("explorer-list-loading", gpui_kit::component::Size::Small, Some(p.accent), cx);
                return div()
                    .id("explorer-list-loading")
                    .test_support()
                    .p(px(Space::SM))
                    .child(crate::ui::loading::inline_loading(spinner, self.t("connections.list.loading"), &self.metrics(), p))
                    .into_any_element();
            }
            ListState::Failed => {
                let reason = SharedString::from(self.model.connections.list_failure.clone().unwrap_or_default());
                return div()
                    .id("explorer-list-failed")
                    .test_support()
                    .role(Role::Alert)
                    .aria_label(self.t("connections.list.failed"))
                    .p(px(Space::SM))
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(Space::SM))
                    .tooltip_text(reason)
                    .child(div().text_size(px(TypeScale::SM)).text_color(p.danger).child(self.t("connections.list.failed")))
                    .child(kit::secondary_button("explorer-list-retry", Some(IconName::RefreshCw), self.t("common.retry"), act("conn-refresh", cx)))
                    .into_any_element();
            }
            ListState::Empty | ListState::Rows => {}
        }
        // 底栏始终有新建连接，这里只补充本地文件入口。
        div()
            .id("explorer-empty")
            .test_support()
            .role(Role::Status)
            .aria_label(self.t("ui.explorer.empty"))
            .p(px(Space::SM))
            .flex()
            .flex_col()
            .items_start()
            .gap(px(Space::XS))
            .child(kit::muted(self.t("ui.explorer.empty"), p))
            .child(kit::tool_button("explorer-open-file", Some(IconName::FolderOpen), self.t("shell.command.openFile"), act("open-file", cx)))
            .into_any_element()
    }

    /// 列表内的小节标题只参与滚动，工具栏留在视口顶部。
    fn sidebar_section_row(&self, key: &'static str, p: &Palette) -> AnyElement {
        let glyph = match key {
            "ui.sidebar.pinned" => IconName::Pin,
            "ui.sidebar.recent" => IconName::Clock,
            _ => IconName::Plug,
        };
        div().id(key).test_support().flex_none()
            .h(px(self.metrics().tree_row_h)).pl(px(Space::SM))
            .flex().items_center().gap(px(Space::SM))
            .child(kit::icon(glyph, IconSize::INLINE, p.text_faint))
            .child(kit::eyebrow(self.t(key), p))
            .child(div().flex_1().h_px().bg(p.line))
            .into_any_element()
    }

    fn sidebar_tree_tools(&self, cx: &mut Context<Self>) -> AnyElement {
        let can_locate = self.model.can_reveal_active_tab();
        let locate_tip = if can_locate { "ui.explorer.locate" } else { "ui.explorer.locateNone" };
        div()
            .id("explorer-actions")
            .test_support()
            .role(Role::Toolbar)
            .aria_label(self.t("shell.sidebar.explorer"))
            .flex_none()
            .flex()
            .items_center()
            .child(kit::icon_button("explorer-group-add", IconName::FolderPlus, self.t("ui.group.new"), act("group-new", cx)).xsmall())
            .child(
                kit::icon_button("explorer-filter-toggle", IconName::ListFilter, self.t("ui.explorer.treeFilter"), act("explorer-tree-filter-toggle", cx))
                    .xsmall()
                    .selected(self.model.tree_filter_open),
            )
            .child(
                kit::icon_button("explorer-locate", IconName::LocateFixed, self.t("ui.explorer.locateShort"), act("reveal-active-tab", cx))
                    .xsmall()
                    .disabled(!can_locate)
                    .tooltip(self.t(locate_tip)),
            )
            .child(
                kit::icon_button("explorer-refresh", IconName::RefreshCw, self.t("query.tree.refresh"), act("refresh-tree", cx))
                    .xsmall()
                    .disabled(!self.model.has_connected()),
            )
            .child(
                kit::icon_button("explorer-collapse", IconName::ChevronsUp, self.t("ui.explorer.collapseAll"), act("collapse-tree", cx))
                    .xsmall()
                    .disabled(!self.model.nav.has_expanded()),
            )
            .into_any_element()
    }

    /// 固定或最近的一个对象。单击就打开；同名对象靠行尾的连接名区分，完整路径在提示里。
    #[inline(never)]
    pub(super) fn shortcut_row(&self, key: &str, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let m = self.metrics();
        let Some(target) = self.model.shortcut_target(key) else {
            return div().flex_none().h(px(m.tree_row_h)).into_any_element();
        };
        let selected = matches!(&self.model.explorer_current, Some(ExplorerRow::Shortcut(current)) if current == key);
        let failure = self.model.shortcut_failure(key);
        let busy = self.model.shortcut_busy(key);
        let name = SharedString::from(target.name.clone());
        let path = SharedString::from(target.path());
        let document = crate::adapters::query::workbench_named(&target.engine) == Some(WorkbenchKind::Mongo);
        let icon = if document { IconName::Braces } else { IconName::Table };
        let state = match &failure {
            Some(failure) => self.t(failure.label_key()),
            None if busy => self.t("ui.sidebar.checking"),
            None => path.clone(),
        };
        let (open, menu) = (format!("shortcut-open:{key}"), key.to_owned());
        kit::row_states(div().id(shortcut_element_id("shortcut", key)), p)
            .test_support()
            .role(Role::TreeItem)
            .aria_label(name.clone())
            .aria_selected(selected)
            .aria_description(state)
            .when(self.model.menu.is_none(), |this| this.tooltip_text(path))
            .flex_none()
            .h(px(m.tree_row_h))
            .px(px(Space::SM))
            .flex()
            .items_center()
            .gap(px(Space::SM))
            .rounded(px(Radius::CONTROL))
            .when(selected, |this| this.bg(p.selection))
            .when(!selected, |this| this.hover(|style| style.bg(p.hover)))
            .child(kit::icon(icon, IconSize::INLINE, p.text_muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::SM))
                    .when(failure.is_some(), |this| this.text_color(p.text_muted))
                    .child(name),
            )
            .child(
                div()
                    .flex_initial()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .child(SharedString::from(target.connection_name.clone())),
            )
            .when(busy, |this| this.child(self.spinners.element(format!("shortcut-{key}"), Size::XSmall, Some(p.text_muted), cx)))
            .when(failure.is_some() && !busy, |this| this.child(kit::icon(IconName::CircleAlert, IconSize::INLINE, p.danger)))
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.menu_at = event.position;
                this.model.open_shortcut_menu(&menu);
                cx.notify();
            }))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.model.shell.focus = FocusTarget::Sidebar;
                window.focus(&this.nav_focus, cx);
                // 双击的第二下不再打开一次。
                if event.click_count() < 2 {
                    this.perform(&open, cx);
                }
                cx.notify();
            }))
            .into_any_element()
    }

    /// 打不开的原因，写在这个对象下面。连接已删除时只剩移除，其余还可以重试。
    #[inline(never)]
    pub(super) fn shortcut_failed_row(&self, key: &str, failure: &ShortcutFailure, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let m = self.metrics();
        let label = self.t(failure.label_key());
        let detail = self.model.text(failure.detail());
        let full = if detail.trim().is_empty() { label.clone() } else { SharedString::from(format!("{label}: {detail}")) };
        let shown = SharedString::from(full.lines().next().unwrap_or_default().to_owned());
        div()
            .id(shortcut_element_id("shortcut-failed", key))
            .test_support()
            .aria_label(full.clone())
            .flex_none()
            .h(px(m.tree_row_h))
            .pl(px(Space::SM + IconSize::INLINE + Space::SM))
            .pr(px(Space::XXS))
            .flex()
            .items_center()
            .gap(px(Space::XXS))
            .child(
                div()
                    .id(shortcut_element_id("shortcut-reason", key))
                    .tooltip_text(full)
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::XS))
                    .text_color(p.danger)
                    .child(shown),
            )
            .when(failure.can_retry(), |this| {
                this.child(
                    kit::icon_button(shortcut_element_id("shortcut-retry", key), IconName::RefreshCw, self.t("common.retry"), act(format!("shortcut-open:{key}"), cx))
                        .xsmall(),
                )
            })
            .child(
                kit::icon_button(shortcut_element_id("shortcut-remove", key), IconName::X, self.t("ui.sidebar.remove"), act(format!("shortcut-remove:{key}"), cx))
                    .xsmall(),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------ 查询与历史

    /// 已存查询或最近执行的快速列表：单击载入编辑器，不执行。完整的筛选、预览与清理在历史页。
    #[inline(never)]
    fn sidebar_quick_list(&mut self, section: SidebarSection, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let queries = section == SidebarSection::Queries;
        let scroll = if queries { &self.saved_scroll } else { &self.runs_scroll };
        let mut list = div()
            .id(if queries { "sidebar-queries" } else { "sidebar-history" })
            .test_support()
            .role(Role::List)
            .aria_label(self.t(section.label_key()))
            .track_focus(&self.nav_focus)
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .scroll_area_y()
            .scroll_handle(scroll)
            .pl(px(Space::SM))
            .pr(px(LIST_PAD_R))
            .pb(px(Space::MD));
        // 侧栏不跟历史页的筛选走：只看有没有读到、有没有内容。
        let phase = self.model.history.phase_for(if queries { HistorySection::Saved } else { HistorySection::Runs });
        let empty = if queries { self.model.history.saved.is_empty() } else { self.model.history.runs.is_empty() };
        if empty {
            list = list.child(self.sidebar_quick_state(queries, phase, p, cx));
        } else {
            let rows = self.model.quick_list_rows();
            if rows.is_empty() {
                list = list.child(div().id("sidebar-quick-empty").test_support().role(Role::Status)
                    .p(px(Space::MD)).text_size(px(TypeScale::SM)).text_color(p.text_muted)
                    .child(self.t(if queries { "ui.sidebar.noMatchingQueries" } else { "history.page.noMatch" })));
            }
            for (index, _) in rows {
                list = list.child(if queries { self.sidebar_saved_row(index, p, cx) } else { self.sidebar_run_row(index, p, cx) });
            }
        }
        let (id, label, command) = if queries {
            ("sidebar-all-queries", "ui.sidebar.allQueries", "saved-queries")
        } else {
            ("cmd-activity-history", "ui.sidebar.allHistory", "history")
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(list)
            .child(
                div()
                    .flex_none()
                    .px(px(ROW_PAD))
                    .py(px(Space::XS))
                    .flex()
                    .child(kit::tool_button(id, Some(IconName::ArrowRight), self.t(label), cx.listener(move |this, _: &ClickEvent, window, cx| this.leave_sidebar(command, window, cx)))),
            )
            .into_any_element()
    }

    fn sidebar_quick_state(&self, queries: bool, phase: ListPhase, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let key = match phase {
            ListPhase::Failed => "history.page.failed",
            ListPhase::Loading if queries => "history.page.loadingSaved",
            ListPhase::Loading => "history.page.loading",
            _ if queries => "ui.sidebar.noQueries",
            _ => "ui.sidebar.noHistory",
        };
        div()
            .id("sidebar-list-state")
            .test_support()
            .role(Role::Status)
            .aria_label(self.t(key))
            .px(px(Space::SM))
            .py(px(Space::MD))
            .flex()
            .flex_col()
            .items_start()
            .gap(px(Space::SM))
            .text_size(px(TypeScale::SM))
            .text_color(p.text_faint)
            .child(self.t(key))
            .when(phase == ListPhase::Failed, |this| {
                this.child(kit::secondary_button("sidebar-list-retry", Some(IconName::RefreshCw), self.t("common.retry"), act("history-refresh", cx)))
            })
            .into_any_element()
    }

    #[inline(never)]
    fn sidebar_saved_row(&self, index: usize, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let item = &self.model.history.saved[index];
        let title = if item.name.trim().is_empty() { one_line(&item.sql) } else { item.name.clone() };
        let meta = join_scope(&[&item.connection_name, &item.database_name]);
        self.sidebar_quick_row("sidebar-saved", &item.id, kit::icon(IconName::Bookmark, IconSize::INLINE, p.text_muted).into_any_element(), title, meta, String::new(), p, cx)
    }

    #[inline(never)]
    fn sidebar_run_row(&self, index: usize, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let entry = &self.model.history.runs[index];
        let status = RunStatus::from_wire(&entry.status);
        let (icon, tint, _) = status.style(p);
        let note = join_scope(&[&self.model.text(status.label_key()), &entry.summary]);
        let local = local_timestamp(&entry.started_at);
        let when = local.get(5..).filter(|_| local.len() == 16).unwrap_or(&local);
        let meta = join_scope(&[when, &entry.connection_name, &entry.database_name]);
        self.sidebar_quick_row("sidebar-run", &entry.id, kit::icon(icon, IconSize::INLINE, tint).into_any_element(), one_line(&entry.sql), meta, note, p, cx)
    }

    #[allow(clippy::too_many_arguments)]
    fn sidebar_quick_row(
        &self,
        kind: &'static str,
        id: &str,
        icon: AnyElement,
        title: String,
        meta: String,
        note: String,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let m = self.metrics();
        let selected = self.model.shortcuts.list_cursor.as_deref() == Some(id);
        let tip = [title.as_str(), meta.as_str(), note.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n");
        let (command, cursor) = (format!("{kind}:{id}"), id.to_owned());
        kit::row_states(div().id(SharedString::from(format!("{kind}-{id}"))), p)
            .test_support()
            .role(Role::ListItem)
            .aria_label(SharedString::from(title.clone()))
            .aria_selected(selected)
            .aria_description(SharedString::from(join_scope(&[&meta, &note])))
            .tooltip_text(SharedString::from(tip))
            .flex_none()
            .px(px(Space::SM))
            .py(px(m.row_pad_y - Space::XXS))
            .flex()
            .items_start()
            .gap(px(Space::SM))
            .rounded(px(Radius::CONTROL))
            .when(selected, |this| this.bg(p.selection))
            .when(!selected, |this| this.hover(|style| style.bg(p.hover)))
            .child(div().flex_none().pt(px(Space::XXS)).child(icon))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().text_size(px(TypeScale::SM)).child(SharedString::from(title)))
                    .child(div().truncate().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(SharedString::from(meta))),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if event.click_count() < 2 {
                    this.model.shortcuts.list_cursor = Some(cursor.clone());
                    this.perform(&command, cx);
                }
            }))
            .into_any_element()
    }

    // ------------------------------------------------------------ 底部

    #[inline(never)]
    fn sidebar_footer(&mut self, width: f32, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let m = self.metrics();
        let page = self.model.shell.page;
        let full = width >= FOOTER_FULL_LABEL_MIN_W;
        let new_connection = kit::secondary_button(
            "explorer-add",
            Some(IconName::Plus),
            self.t(if full { "common.newConnection" } else { "ui.sidebar.newShort" }),
            act("conn-new-sidebar", cx),
        )
        .accessibility_label(self.t("common.newConnection"))
        .tooltip(self.t("common.newConnection"))
        .focus_handle(&self.conn_sidebar_focus);
        let mut footer = div()
            .id("sidebar-footer")
            .test_support()
            .role(Role::Toolbar)
            .aria_label(self.t("shell.nav.footerNav"))
            .flex_none()
            .h(px(m.control_h + Space::LG))
            .border_t_1().border_color(p.line)
            .px(px(Space::SM))
            .flex()
            .items_center()
            .gap(px(Space::XXS))
            .text_color(p.text_muted)
            .child(new_connection)
            .child(div().flex_1());
        for id in crate::app::model::SIDEBAR_FOOTER {
            let (icon, key, active) = match id {
                "activity-connections" => (IconName::Plug, "ui.sidebar.manageConnections", page == AppPage::Connections),
                _ => (IconName::Settings, "shell.nav.settings", page == AppPage::Settings),
            };
            if id == "activity-settings" {
                footer = footer.child(self.theme_toggle(cx));
            }
            footer = footer.child(
                kit::icon_button(SharedString::from(format!("cmd-{id}")), icon, self.t(key), cx.listener(move |this, _: &ClickEvent, window, cx| this.leave_sidebar(id, window, cx)))
                    .selected(active),
            );
        }
        footer.into_any_element()
    }

    fn theme_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let dark = matches!(self.model.shell.resolved_theme(), crate::app::ResolvedTheme::Dark);
        kit::icon_button(
            "top-theme",
            if dark { IconName::Sun } else { IconName::Moon },
            // 名称固定、不随当前主题变：悬停提示在点击后的那一帧之前就已生成，
            // “切换到浅色主题”这类随状态变的文案会在切换后还挂着旧说法。图标本身表明去向。
            self.t("shell.command.toggleTheme"),
            act(if dark { "theme-light" } else { "theme-dark" }, cx),
        )
        .into_any_element()
    }

    /// 从侧栏进入一个整页：覆盖式侧栏收起，键盘跟到那一页。
    fn leave_sidebar(&mut self, command: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.perform(command, cx);
        self.model.close_overlay_sidebar();
        self.model.leave_sidebar_focus();
        self.restore_focus(window, cx);
        cx.notify();
    }

    /// 收起覆盖式侧栏并把焦点还给下面的内容。点遮罩与按 Esc 走同一条路。
    pub(super) fn dismiss_overlay_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model.shell.sidebar_open = false;
        self.restore_visible_focus(window, cx);
        self.persist_if_needed(cx);
        cx.notify();
    }

    /// 侧栏“查询 / 历史”列表的方向键：移动后把当前行滚进视口。
    pub(super) fn sidebar_quick_key(&mut self, key: super::menus::NavKey, cx: &mut Context<Self>) {
        if let Some(command) = self.model.quick_list_key(key) {
            self.perform(&command, cx);
            return;
        }
        let index = self.model.shortcuts.list_cursor.as_deref().and_then(|cursor| self.model.quick_list_rows().iter().position(|(_, id)| *id == cursor));
        if let Some(index) = index {
            let scroll = if self.model.shortcuts.section == SidebarSection::Queries { &self.saved_scroll } else { &self.runs_scroll };
            scroll.scroll_to_item(index);
        }
    }

    /// 扁平序列里属于侧栏自己的行；其余行由 `explorer_row` 画。
    pub(super) fn sidebar_item(&self, item: &ExplorerItem, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        match item {
            ExplorerItem::Section { key } => Some(self.sidebar_section_row(key, p)),
            ExplorerItem::Shortcut { key } => Some(self.shortcut_row(key, p, cx)),
            ExplorerItem::ShortcutFailed { key, failure } => Some(self.shortcut_failed_row(key, failure, p, cx)),
            _ => None,
        }
    }
}

fn join_scope(parts: &[&str]) -> String {
    parts.iter().filter(|part| !part.trim().is_empty()).copied().collect::<Vec<_>>().join(" · ")
}
