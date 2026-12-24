//! 字段选择器（R4）：筛选条件的字段用 `ui::picker` 弹层，几百列的表上可以按名字或类型搜索；
//! 弹层按窗口剩余空间限高，内部滚动，不超出窗口。
//! 列面板（R3）：工具栏唯一的“列”入口。搜索、勾选显隐、拖动排序、固定、全选/全不选、恢复默认；
//! 每行的“更多”展开一排操作：升序/降序/取消排序、自适应此列/全部列宽、复制列名（与列头菜单同一组命令）。
//! 点列名跳到该列。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    anchored, deferred, div, px, Anchor, AnyElement, App, AppContext as _, Bounds, Context, Entity, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Pixels, Point, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    Window,
};

use super::GridPane;
use crate::i18n;
use crate::ui::kit::{self, ControlSize, Palette, Radius, ScrollAreaExt as _, Space, Tip as _, TypeScale};
use crate::ui::picker::{picker_popover, Picker, PickerEvent, PickerItem, PickerMode};

/// 选择器为谁打开。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ColumnPickTarget {
    /// 第 n 条筛选条件的字段。
    Filter(usize),
    /// 工具栏“列”面板（搜索、显隐、排序、固定；点列名跳到列）。
    Manage,
}

/// 列面板：搜索列、勾选显隐（至少保留一列）、拖动排序、固定与恢复默认。
pub(crate) struct ColumnManager {
    pub(crate) search: Entity<InputState>,
    pub(crate) query: String,
    /// 展开了“更多操作”的那一列（逻辑列）；同一时间只展开一行。
    pub(crate) expanded: Option<usize>,
    _subscription: Subscription,
}

/// 面板每行“更多”里的操作：与列头菜单共用 `column_command` 的同名命令。
pub(crate) const MANAGER_ROW_ACTIONS: &[(&str, &str, IconName)] = &[
    ("column-sort-asc", "grid.menu.sortAsc", IconName::ArrowUpNarrowWide),
    ("column-sort-desc", "grid.menu.sortDesc", IconName::ArrowDownWideNarrow),
    ("column-clear-sort", "grid.menu.clearSort", IconName::Ban),
    ("column-fit", "grid.column.fit", IconName::MoveHorizontal),
    ("column-fit-all", "grid.column.fitAll", IconName::UnfoldHorizontal),
    ("column-copy-name", "grid.menu.copyColumnName", IconName::Copy),
];

/// 拖动排序的插入线画在哪一边：`move_column_to` 往下拖时落在目标之后，往上拖时落在目标之前。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DropEdge {
    Top,
    Bottom,
}

/// 按当前显示顺序里源列与目标列的位置决定插入线：源在目标之上（往下拖）画在目标下沿，否则画在上沿。
pub(crate) fn drop_edge(ordered: &[usize], from: usize, to: usize) -> Option<DropEdge> {
    let from = ordered.iter().position(|index| *index == from)?;
    let to = ordered.iter().position(|index| *index == to)?;
    match from.cmp(&to) {
        std::cmp::Ordering::Less => Some(DropEdge::Bottom),
        std::cmp::Ordering::Greater => Some(DropEdge::Top),
        std::cmp::Ordering::Equal => None,
    }
}

/// 触发按钮上一帧在窗口里的位置；弹层贴着它弹出。
pub(crate) type PickerAnchors = Rc<RefCell<HashMap<ColumnPickTarget, Bounds<Pixels>>>>;

pub(crate) struct ColumnPicker {
    pub(crate) target: ColumnPickTarget,
    pub(crate) picker: Entity<Picker>,
    _subscription: Subscription,
}

/// 记下触发按钮的位置：放在按钮里、铺满按钮，不参与布局。
pub(crate) fn anchor_probe(anchors: &PickerAnchors, target: ColumnPickTarget) -> AnyElement {
    let anchors = anchors.clone();
    gpui_kit::canvas(move |area, _, _| {
        anchors.borrow_mut().insert(target, area);
    }, |_, _, _, _| {})
    .absolute()
    .top_0()
    .left_0()
    .size_full()
    .into_any_element()
}

impl GridPane {
    /// 正在打开（或等绘制阶段打开）的选择器。
    pub(crate) fn column_picker_target(&self) -> Option<ColumnPickTarget> {
        self.column_picker.as_ref().map(|open| open.target).or(self.picker_request)
    }

    /// 选择器里的列：筛选列出全部列（隐藏列也能筛）；列面板的快速定位只列出界面上看得见的列。
    /// 说明栏写类型，搜索同样能按类型找。
    pub(crate) fn column_picker_items(&self, target: ColumnPickTarget) -> (Vec<PickerItem>, Vec<SharedString>) {
        let names = self.session.column_names();
        let item = |logical: usize| {
            let name = names[logical].clone();
            let item = PickerItem::new(name.clone(), name);
            match self.session.column_type(logical).filter(|kind| !kind.is_empty()) {
                Some(kind) => item.detail(kind.to_owned()),
                None => item,
            }
        };
        match target {
            ColumnPickTarget::Filter(index) => {
                let chosen = self.session.filters().get(index).map(|draft| SharedString::from(draft.column.clone())).into_iter().collect();
                ((0..names.len()).map(item).collect(), chosen)
            }
            ColumnPickTarget::Manage => {
                let chosen = self.session.focus_cell().and_then(|(_, column)| names.get(column)).map(|name| SharedString::from(name.clone())).into_iter().collect();
                (self.session.visible_columns().into_iter().filter(|logical| *logical < names.len()).map(item).collect(), chosen)
            }
        }
    }

    /// 打开或关闭（再点一次同一个按钮）选择器；搜索框拿到键盘焦点。
    pub(crate) fn toggle_column_picker(&mut self, target: ColumnPickTarget, window: &mut Window, cx: &mut Context<Self>) {
        if self.column_picker.as_ref().is_some_and(|open| open.target == target) {
            self.close_column_picker(window, cx);
            return;
        }
        self.open_column_picker(target, window, cx);
    }

    pub(crate) fn open_column_picker(&mut self, target: ColumnPickTarget, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_request = None;
        let (items, chosen) = self.column_picker_items(target);
        if items.is_empty() {
            self.column_picker = None;
            return;
        }
        let locale = self.locale;
        let picker = cx.new(|cx| Picker::new(items, PickerMode::Single, chosen, locale, window, cx));
        let subscription = cx.subscribe_in(&picker, window, move |this, _, event: &PickerEvent, window, cx| match event {
            PickerEvent::Chosen(id) => {
                this.close_column_picker(window, cx);
                this.column_picked(target, id, cx);
            }
            PickerEvent::Dismissed => this.close_column_picker(window, cx),
            PickerEvent::Toggled(_) => {}
        });
        picker.update(cx, |picker, cx| picker.focus_search(window, cx));
        self.column_picker = Some(ColumnPicker { target, picker, _subscription: subscription });
        cx.notify();
    }

    pub(crate) fn close_column_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.column_picker.take().is_some() {
            // 键盘回到网格，Esc 之后方向键仍然可用。
            window.focus(&self.grid_focus, cx);
            cx.notify();
        }
    }

    fn column_picked(&mut self, target: ColumnPickTarget, column: &str, cx: &mut Context<Self>) {
        match target {
            ColumnPickTarget::Filter(index) => self.pick_filter_column(index, column, cx),
            ColumnPickTarget::Manage => {
                self.jump_to_column(column, cx);
            }
        }
    }

    /// 跳到列：选中整列（与点列头相同的矩形），并把它横向滚进视野。冻结列本来就在视野里，不滚动。
    pub fn jump_to_column(&mut self, column: &str, cx: &mut Context<Self>) -> bool {
        let Some(logical) = self.session.column_names().iter().position(|name| name == column) else {
            return false;
        };
        let Some(display) = self.session.logical_to_display(logical) else {
            return false;
        };
        let last = self.session.loaded_len().saturating_sub(1);
        if self.session.selection_bounds() != Some((0, logical, last, logical)) {
            self.record_row_changed();
            self.session.select(0, logical, false);
            self.session.select(last, logical, true);
        }
        self.clear_notice();
        self.sync_table(cx);
        if display >= self.session.frozen_count() {
            // 表格列号含最左边的行号列。
            self.table.update(cx, |state, cx| state.scroll_to_col(display + 1, cx));
        }
        self.refocus = true;
        cx.notify();
        true
    }

    /// 绘制阶段：落地等着打开的选择器，并把弹层（连同点击即关闭的遮罩）挂在触发按钮旁。
    pub(crate) fn render_column_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        // 条件所在的那一行已经不在了（筛选条收起、条件删掉）：选择器跟着关，否则它看不见却仍接着按键。
        if let Some(target @ ColumnPickTarget::Filter(index)) = self.column_picker_target() {
            if !self.filters_shown() || index >= self.session.filters().len() {
                self.picker_request = None;
                if self.column_picker.as_ref().is_some_and(|open| open.target == target) {
                    self.close_column_picker(window, cx);
                }
            }
        }
        if let Some(target) = self.picker_request.take() {
            // 新条件这一帧才第一次画出来：旧位置作废，用回退锚点先弹出，下一帧贴回按钮。
            self.picker_anchors.borrow_mut().remove(&target);
            self.open_column_picker(target, window, cx);
        }
        let open = self.column_picker.as_ref()?;
        let target = open.target;
        let picker = open.picker.clone();
        let anchors = self.picker_anchors.borrow();
        let anchor = match anchors.get(&target) {
            Some(area) => *area,
            None => {
                window.request_animation_frame();
                anchors
                    .get(&ColumnPickTarget::Manage)
                    .copied()
                    .unwrap_or_default()
            }
        };
        drop(anchors);
        let viewport = window.viewport_size();
        let entity = cx.entity();
        // 遮罩铺满窗口、画在弹层下面：点弹层以外的任何地方都只是关闭它，不会顺手点到网格。
        let backdrop = deferred(
            anchored().position(Point::default()).child(
                div()
                    .id("grid-column-picker-backdrop")
                    .w(viewport.width)
                    .h(viewport.height)
                    .occlude()
                    .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx: &mut App| {
                        entity.update(cx, |pane, cx| pane.close_column_picker(window, cx));
                    }),
            ),
        )
        .with_priority(2);
        let popover = picker_popover(&picker, anchor, window, cx);
        Some(div().child(backdrop).child(popover).into_any_element())
    }

    pub(crate) fn toggle_column_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.column_manager.is_some() {
            self.close_column_manager(window, cx);
        } else {
            self.close_column_picker(window, cx);
            self.open_column_manager(window, cx);
        }
    }

    pub(crate) fn open_column_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.manager_request = false;
        let placeholder = SharedString::from(i18n::text(self.locale, "grid.column.search"));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe_in(&search, window, |this, state, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                if let Some(manager) = this.column_manager.as_mut() {
                    manager.query = state.read(cx).value().to_string();
                    cx.notify();
                }
            }
        });
        search.update(cx, |input, cx| input.focus(window, cx));
        self.column_manager = Some(ColumnManager { search, query: String::new(), expanded: None, _subscription: subscription });
        cx.notify();
    }

    pub(crate) fn close_column_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.column_manager.take().is_some() {
            window.focus(&self.grid_focus, cx);
            cx.notify();
        }
    }

    /// 列面板里点列名：关掉面板，整列选中并滚进视野（原“跳到列”）。
    pub(crate) fn column_manager_jump(&mut self, logical: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.session.column_names().get(logical).cloned() else {
            return;
        };
        self.close_column_manager(window, cx);
        self.jump_to_column(&name, cx);
    }

    /// 拖动排序落下：把 `column` 放到 `target` 的位置。
    pub(crate) fn column_move_to(&mut self, column: usize, target: usize, cx: &mut Context<Self>) {
        if self.session.move_column_to(column, target) {
            self.sync_table(cx);
            cx.notify();
        }
    }

    /// 面板某一行的“更多”：展开或收起这一行的操作条。
    pub(crate) fn toggle_manager_row(&mut self, logical: usize, cx: &mut Context<Self>) {
        if let Some(manager) = self.column_manager.as_mut() {
            manager.expanded = if manager.expanded == Some(logical) { None } else { Some(logical) };
            cx.notify();
        }
    }

    pub(crate) fn render_column_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if std::mem::take(&mut self.manager_request) && self.column_manager.is_none() {
            // 表头菜单的“列设置…”：菜单回调里拿不到窗口，到绘制阶段再打开。
            self.close_column_picker(window, cx);
            self.open_column_manager(window, cx);
        }
        let (search, query, expanded) = {
            let manager = self.column_manager.as_ref()?;
            (manager.search.clone(), manager.query.clone(), manager.expanded)
        };
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let p = Palette::of(cx);
        let entity = cx.entity();
        let viewport = window.viewport_size();
        let anchors = self.picker_anchors.borrow();
        let anchor = anchors.get(&ColumnPickTarget::Manage).copied().unwrap_or_default();
        drop(anchors);
        const MANAGER_W: f32 = 312.;
        const MANAGER_LIST_MAX_H: f32 = 300.;
        const MANAGER_ROW_H: f32 = 26.;
        const MANAGER_TYPE_MAX_W: f32 = 72.;
        let pos = Point::new(anchor.origin.x, anchor.bottom() + px(Space::XS));

        let ordered = self.session.ordered_columns();
        let order = Rc::new(ordered.clone());
        let sorted = self.session.sort_index();
        let names = self.session.column_names();
        let needle = query.trim().to_lowercase();
        let hidden_count = self.session.hidden_columns().len();
        let total = ordered.len();
        let visible_count = total.saturating_sub(hidden_count);
        let customized = !self.session.column_layout().is_default();

        let mut list = div()
            .id("grid-column-manager-list")
            .debug_selector(|| "grid-column-manager-list".to_owned())
            .test_support()
            .max_h(px(MANAGER_LIST_MAX_H))
            .scroll_area_y()
            .flex()
            .flex_col()
            .gap(px(Space::XXS));
        let mut matched = 0usize;
        for logical in ordered {
            let Some(name) = names.get(logical) else { continue };
            let type_name = self.session.column_type(logical).unwrap_or("");
            if !needle.is_empty() && !name.to_lowercase().contains(&needle) && !type_name.to_lowercase().contains(&needle) {
                continue;
            }
            matched += 1;
            let hidden = self.session.column_hidden(logical);
            let can_hide = self.session.can_hide(logical);
            let pinned = self.session.column_pinned(logical);
            let toggle_disabled = !hidden && !can_hide;
            let toggle_owner = entity.clone();
            let toggle_cmd = if hidden { "column-show" } else { "column-hide" };
            let pin_owner = entity.clone();
            let jump_owner = entity.clone();
            let drop_owner = entity.clone();
            let more_owner = entity.clone();
            let row_expanded = expanded == Some(logical);
            let edge_order = Rc::clone(&order);
            let toggle_tip = if toggle_disabled {
                t("grid.column.lastVisible")
            } else if hidden {
                SharedString::from(i18n::fill(&i18n::text(locale, "grid.column.show"), &[("name", name)]))
            } else {
                t("grid.column.hide")
            };
            let drag = ColumnMoveDrag { logical, label: SharedString::from(name.clone()) };
            let drop_line = p.accent;
            list = list.child(
                div()
                    .id(("grid-col-mgr-row", logical))
                    .debug_selector(move || format!("grid-col-mgr-row-{logical}"))
                    .test_support()
                    .h(px(MANAGER_ROW_H))
                    .flex_none()
                    .px(px(Space::XS))
                    .rounded(px(Radius::CONTROL))
                    .hover(|style| style.bg(p.hover))
                    .flex()
                    .items_center()
                    .gap(px(Space::SM))
                    // 插入线画在列实际落下的位置：往上拖画在目标行上沿，往下拖画在下沿。
                    .drag_over::<ColumnMoveDrag>(move |style, drag: &ColumnMoveDrag, _, _| match drop_edge(&edge_order, drag.logical, logical) {
                        Some(DropEdge::Top) => style.border_t_2().border_color(drop_line),
                        Some(DropEdge::Bottom) => style.border_b_2().border_color(drop_line),
                        None => style,
                    })
                    .on_drop(move |drag: &ColumnMoveDrag, _, cx: &mut App| {
                        let from = drag.logical;
                        drop_owner.update(cx, |pane, cx| pane.column_move_to(from, logical, cx));
                    })
                    .child(
                        div()
                            .id(("grid-col-mgr-grip", logical))
                            .debug_selector(move || format!("grid-col-mgr-grip-{logical}"))
                            .test_support()
                            .flex_none()
                            .cursor_grab()
                            .tooltip_text(t("grid.column.dragHint"))
                            .on_drag(drag, |drag, _, _, cx| cx.new(|_| ColumnMoveGhost { label: drag.label.clone() }))
                            .child(kit::icon(IconName::GripVertical, 12., p.text_faint)),
                    )
                    .child(
                        div()
                            .id(("grid-col-mgr-toggle", logical))
                            .debug_selector(move || format!("grid-col-mgr-toggle-{logical}"))
                            .test_support()
                            .flex_none()
                            .size(px(Space::XL))
                            .rounded(px(Radius::TAG))
                            .border_1()
                            .border_color(if hidden { p.line_strong } else { p.accent })
                            .bg(if hidden { p.surface } else { p.accent })
                            .flex()
                            .items_center()
                            .justify_center()
                            .tooltip_text(toggle_tip)
                            .when(toggle_disabled, |this| this.opacity(0.45))
                            .when(!toggle_disabled, |this| {
                                this.cursor_pointer().on_click(move |_, _, cx| {
                                    toggle_owner.update(cx, |pane, cx| pane.column_command(logical, toggle_cmd, cx));
                                })
                            })
                            .when(!hidden, |this| this.child(kit::icon(IconName::Check, 11., p.on_accent))),
                    )
                    .child(
                        div()
                            .id(("grid-col-mgr-name", logical))
                            .debug_selector(move || format!("grid-col-mgr-name-{logical}"))
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(TypeScale::SM))
                            .text_color(if hidden { p.text_faint } else { p.text })
                            .when(!hidden, |this| {
                                this.cursor_pointer().tooltip_text(t("grid.column.jumpHint")).on_click(move |_, window, cx| {
                                    jump_owner.update(cx, |pane, cx| pane.column_manager_jump(logical, window, cx));
                                })
                            })
                            .child(SharedString::from(name.clone())),
                    )
                    .when(!type_name.is_empty(), |this| {
                        this.child(
                            div()
                                .flex_none()
                                .max_w(px(MANAGER_TYPE_MAX_W))
                                .truncate()
                                .text_size(px(TypeScale::XS))
                                .text_color(p.text_faint)
                                .child(SharedString::from(type_name.to_owned())),
                        )
                    })
                    .child(
                        kit::icon_button(
                            ("grid-col-mgr-pin", logical),
                            if pinned { IconName::PinOff } else { IconName::Pin },
                            if pinned { t("grid.column.unpin") } else { t("grid.column.pin") },
                            move |_, _, cx| {
                                pin_owner.update(cx, |pane, cx| pane.column_command(logical, "column-pin-toggle", cx));
                            },
                        )
                        .xsmall()
                        .selected(pinned)
                        .disabled(hidden),
                    )
                    .child(
                        kit::icon_button(("grid-col-mgr-more", logical), IconName::Ellipsis, t("grid.column.moreActions"), move |_, _, cx| {
                            more_owner.update(cx, |pane, cx| pane.toggle_manager_row(logical, cx));
                        })
                        .xsmall()
                        .selected(row_expanded),
                    ),
            );
            if row_expanded {
                let mut strip = div()
                    .id(("grid-col-mgr-actions", logical))
                    .debug_selector(move || format!("grid-col-mgr-actions-{logical}"))
                    .test_support()
                    .flex_none()
                    .pl(px(Space::XL + Space::SM))
                    .flex()
                    .items_center()
                    .gap(px(Space::XXS));
                for (command, key, icon) in MANAGER_ROW_ACTIONS.iter().copied() {
                    let current = match (command, sorted) {
                        ("column-sort-asc", Some((column, false))) | ("column-sort-desc", Some((column, true))) => column == logical,
                        _ => false,
                    };
                    let disabled = match command {
                        "column-clear-sort" => sorted.is_none(),
                        // 隐藏列不在表格里，量不了宽度。
                        "column-fit" => hidden,
                        _ => false,
                    };
                    let action_owner = entity.clone();
                    strip = strip.child(
                        kit::icon_button((command, logical), icon, t(key), move |_, _, cx| {
                            action_owner.update(cx, |pane, cx| pane.column_command(logical, command, cx));
                        })
                        .xsmall()
                        .selected(current)
                        .disabled(disabled),
                    );
                }
                list = list.child(strip);
            }
        }
        if matched == 0 {
            list = list.child(div().p(px(Space::MD)).text_size(px(TypeScale::SM)).text_color(p.text_faint).child(t("grid.column.emptySearch")));
        }

        let show_all_owner = entity.clone();
        let hide_all_owner = entity.clone();
        let reset_owner = entity.clone();
        let key_owner = entity.clone();
        let backdrop_owner = entity.clone();

        let backdrop = deferred(
            anchored().position(Point::default()).child(
                div()
                    .id("grid-column-manager-backdrop")
                    .test_support()
                    .w(viewport.width)
                    .h(viewport.height)
                    .occlude()
                    .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx: &mut App| {
                        backdrop_owner.update(cx, |pane, cx| pane.close_column_manager(window, cx));
                    }),
            ),
        )
        .with_priority(2);

        let popover = deferred(
            anchored()
                .position(pos)
                .anchor(Anchor::TopLeft)
                .snap_to_window_with_margin(px(ControlSize::POPOVER_MARGIN))
                .child(
                    div()
                        .id("grid-column-manager")
                        .debug_selector(|| "grid-column-manager".to_owned())
                        .test_support()
                        .occlude()
                        .w(px(MANAGER_W))
                        .p(px(Space::MD))
                        .flex()
                        .flex_col()
                        .gap(px(Space::SM))
                        .bg(p.raised)
                        .border_1()
                        .border_color(p.line_soft)
                        .rounded(px(Radius::PANEL))
                        .shadow_lg()
                        .on_key_down(move |event: &KeyDownEvent, window, cx| {
                            if event.keystroke.key.as_str() == "escape" {
                                cx.stop_propagation();
                                key_owner.update(cx, |pane, cx| pane.close_column_manager(window, cx));
                            }
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(Space::SM))
                                .child(
                                    div()
                                        .text_size(px(TypeScale::SM))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .child(t("grid.column.manage")),
                                )
                                .child(kit::pill(
                                    SharedString::from(format!("{visible_count}/{total}")),
                                    if hidden_count > 0 { p.accent_text } else { p.text_muted },
                                    if hidden_count > 0 { p.accent_soft } else { p.badge },
                                )),
                        )
                        .child(
                            kit::text_input("grid-column-manager-search", &search, t("grid.column.search"))
                                .small()
                                .prefix(kit::input_prefix(IconName::Search, 13., p.text_faint))
                                .cleanable(true),
                        )
                        .child(div().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(t("grid.column.panelHint")))
                        .child(list)
                        .child(
                            div()
                                .pt(px(Space::XS))
                                .border_t_1()
                                .border_color(p.line_soft)
                                .flex()
                                .items_center()
                                .gap(px(Space::XS))
                                .child(
                                    kit::tool_button("grid-col-mgr-show-all", None, t("grid.column.selectAll"), move |_, _, cx| {
                                        show_all_owner.update(cx, |pane, cx| pane.column_command(0, "column-show-all", cx));
                                    })
                                    .xsmall()
                                    .disabled(hidden_count == 0),
                                )
                                .child(
                                    kit::tool_button("grid-col-mgr-hide-all", None, t("grid.column.selectNone"), move |_, _, cx| {
                                        hide_all_owner.update(cx, |pane, cx| pane.column_command(0, "column-hide-all", cx));
                                    })
                                    .xsmall()
                                    .disabled(visible_count <= 1),
                                )
                                .child(div().flex_1())
                                .child(
                                    kit::tool_button("grid-col-mgr-reset", Some(IconName::RotateCcw), t("grid.column.resetLayout"), move |_, _, cx| {
                                        reset_owner.update(cx, |pane, cx| pane.column_command(0, "column-reset-layout", cx));
                                    })
                                    .xsmall()
                                    .disabled(!customized),
                                ),
                        ),
                ),
        )
        .with_priority(3);

        Some(div().child(backdrop).child(popover).into_any_element())
    }
}

/// 列面板拖动排序时携带的源列。
#[derive(Clone, Debug)]
pub(crate) struct ColumnMoveDrag {
    pub(crate) logical: usize,
    pub(crate) label: SharedString,
}

/// 拖动时跟随指针的列名标签。
pub(crate) struct ColumnMoveGhost {
    label: SharedString,
}

impl Render for ColumnMoveGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::of(cx);
        div()
            .px(px(Space::SM))
            .py(px(Space::XXS))
            .rounded(px(Radius::TAG))
            .bg(p.raised)
            .border_1()
            .border_color(p.accent)
            .text_size(px(TypeScale::SM))
            .text_color(p.text)
            .child(self.label.clone())
    }
}
