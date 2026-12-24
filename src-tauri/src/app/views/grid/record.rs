//! 右侧详情：把当前行逐字段列出来，字段名在上、值在下，可切到上一行/下一行。
//! 详情始终跟着网格的当前格走：重新读取后焦点按行 id 挂回，那一行不在了就回到第一行。
//! 字段列表只构建看得见的那几条：列再多，每帧也不会把整行都取一遍。

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::InputState;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{div, list, px, AnyElement, App, Context, Entity, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window};

use crate::i18n;
use crate::ui::kit::{self, Metrics, Palette, Radius, Space, Tip as _, TypeScale};

use super::session::{is_json_value, json_type, type_abbr, CellKind, SharedGrid};
use super::GridPane;

/// 没展开的值最多显示几行，长过它就给“展开”。
const VALUE_LINES: usize = 3;
/// 字符数超过它就算长值；换行多于 `VALUE_LINES` 也算。
const LONG_CHARS: usize = 140;
/// 展开后在详情里最多铺这么多字；更长的在完整值查看器里看。
const EXPANDED_CHARS: usize = 8000;
/// 滚到当前字段后最多再核对几次。
const REVEAL_PASSES: u8 = 3;
/// 直接翻过去时，当前字段上方留几个字段。
const REVEAL_LEAD: usize = 2;
/// 字段多于它才出现字段搜索。
const SEARCH_ABOVE: usize = 8;
/// 还没量过的字段按这个高度估，滚动条一开始就大致准。
pub(super) const FIELD_HEIGHT_HINT: f32 = 48.;

/// 详情里的一个字段：逻辑列、列名、类型和显示文本（含暂存修改）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordField {
    pub column: usize,
    pub name: String,
    pub type_name: String,
    pub label: String,
    pub null: bool,
    /// 空字符串、默认值等占位说明：不是数据，用弱色。
    pub placeholder: bool,
    /// JSON 列或合法 JSON 对象/数组值，展示紧凑 `{ }` 标识并可一键在检视器展开。
    pub json: bool,
    /// 这一格显示的只是预览片段；完整值要按定位再读。
    pub preview: bool,
    /// 一眼放不下，可以就地展开。
    pub long: bool,
    /// 这一格有还没提交的修改。
    pub changed: bool,
    /// 这一列在网格里被隐藏了；详情仍列出它，只是标出来。
    pub hidden: bool,
}

/// 详情显示哪一行：有焦点就是焦点行，否则（或焦点行已不在）是第一行。
pub fn record_row(grid: &SharedGrid) -> Option<usize> {
    let count = grid.loaded_len();
    if count == 0 {
        return None;
    }
    Some(grid.focus_cell().map(|(row, _)| row).filter(|row| *row < count).unwrap_or(0))
}

/// 当前行的一个字段。
pub fn record_field(grid: &SharedGrid, row: usize, column: usize) -> RecordField {
    let shown = grid.show_cell(row, column, false);
    let type_name = grid.column_type(column).unwrap_or("").to_owned();
    let label = grid.cell_label(row, column);
    let text = matches!(shown.kind, CellKind::Text | CellKind::Large);
    let json = text && is_json_value(json_type(&type_name), &label);
    let long = shown.preview
        || (text
            && grid
                .current_text(row, column)
                .is_some_and(|value| value.chars().nth(LONG_CHARS).is_some() || value.lines().nth(VALUE_LINES).is_some()));
    RecordField {
        column,
        name: grid.column_name(column).unwrap_or_default().to_owned(),
        type_name,
        label,
        null: shown.kind == CellKind::Null,
        placeholder: matches!(shown.kind, CellKind::Empty | CellKind::Default | CellKind::Auto),
        json,
        preview: shown.preview,
        long,
        changed: grid.cell_dirty_state(row, column) != super::session::CellDirty::Clean,
        hidden: grid.column_hidden(column),
    }
}

/// 搜索命中的列（按列名，不分大小写）；没有关键字时是全部逻辑列。
pub fn record_columns(grid: &SharedGrid, query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    (0..grid.column_count()).filter(|column| query.is_empty() || grid.column_name(*column).is_some_and(|name| name.to_lowercase().contains(&query))).collect()
}

/// 切到上一行/下一行：移动的是网格焦点本身，详情和网格高亮始终是同一行。
/// 已经在第一行/最后一行时不动，返回 false。
pub fn record_step(grid: &mut SharedGrid, forward: bool) -> bool {
    let Some(row) = record_row(grid) else {
        return false;
    };
    let target = if forward {
        if row + 1 >= grid.loaded_len() {
            return false;
        }
        row + 1
    } else {
        let Some(target) = row.checked_sub(1) else {
            return false;
        };
        target
    };
    let column = grid.focus_cell().map(|(_, column)| column).or_else(|| grid.visible_columns().first().copied()).unwrap_or(0);
    grid.select(target, column, false);
    true
}

fn pane_command(entity: &Entity<GridPane>, id: &'static str) -> impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static {
    let entity = entity.clone();
    move |_, _, cx| {
        entity.update(cx, |pane, cx| {
            let _ = pane.command(id, cx);
        });
    }
}

use crate::ui::kit::stack_frame;

/// 正在就地编辑的字段：输入框、报错，以及日期、布尔、枚举的选择器（与表格内编辑是同一套）。
struct FieldEditor {
    input: Entity<InputState>,
    error: Option<String>,
    can_null: bool,
    can_default: bool,
    picker: Option<AnyElement>,
}

impl GridPane {
    fn record_text(&self, key: &str) -> SharedString {
        SharedString::from(i18n::text(self.locale, key))
    }

    /// 绘制前对齐字段列表：列或搜索变了重排，换了行重量高度，当前字段变了滚到看得见的位置。
    pub(super) fn sync_record_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.record_open {
            return;
        }
        let columns = record_columns(&self.session, self.record_search.read(cx).value().as_ref());
        if *self.record_columns != columns {
            self.record_list.reset_with_uniform_height(columns.len(), px(FIELD_HEIGHT_HINT));
            self.record_columns = Rc::new(columns);
            self.record_seen = None;
        }
        let spot = record_row(&self.session).and_then(|row| Some((self.session.row_id(row)?.to_owned(), self.session.focus_cell().map(|(_, column)| column))));
        if self.record_seen == spot {
            self.settle_record_reveal(window);
            return;
        }
        if self.record_seen.as_ref().map(|(row, _)| row) != spot.as_ref().map(|(row, _)| row) {
            self.record_list.remeasure();
        }
        // 列表还没排过版时算不出该滚多少：等它画出来再滚，只等一帧。
        if self.record_list.viewport_bounds().size.height <= gpui_kit::Pixels::ZERO && !std::mem::replace(&mut self.record_reveal_waiting, true) {
            let entity = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                let _ = entity.update(cx, |_, cx| cx.notify());
            });
            return;
        }
        self.record_reveal_waiting = false;
        if let Some(index) = spot.as_ref().and_then(|(_, column)| *column).and_then(|column| self.record_columns.iter().position(|item| *item == column)) {
            self.record_list.scroll_to_reveal_item(index);
            self.record_reveal = Some((index, REVEAL_PASSES));
            window.request_animation_frame();
        }
        self.record_seen = spot;
    }

    /// 没画过的字段只有估计高度，滚得远时会差一点：画完再核对，没整个露出来就按量到的高度再滚一次。
    fn settle_record_reveal(&mut self, window: &mut Window) {
        let Some((index, passes)) = self.record_reveal.take() else { return };
        let view = self.record_list.viewport_bounds();
        let area = self.record_list.bounds_for_item(index);
        let settled = area.is_some_and(|area| area.top() >= view.top() && area.bottom() <= view.bottom());
        if settled || passes == 0 || index >= self.record_columns.len() {
            return;
        }
        match area {
            Some(_) => self.record_list.scroll_to_reveal_item(index),
            // 离得太远还没画到：直接翻到它前面一点的位置。
            None => self.record_list.scroll_to(gpui_kit::ListOffset { item_ix: index.saturating_sub(REVEAL_LEAD), offset_in_item: gpui_kit::Pixels::ZERO }),
        }
        self.record_reveal = Some((index, passes - 1));
        window.request_animation_frame();
    }

    /// 只把当前格移到这个字段上，不进编辑。
    fn focus_record_field(&mut self, column: usize, cx: &mut Context<Self>) {
        let Some(row) = record_row(&self.session) else { return };
        if self.record_edit.is_some() {
            self.finish_record_edit(cx);
        }
        self.session.select(row, column, false);
        self.refocus = self.record_edit.is_none();
        self.sync_table(cx);
        cx.notify();
    }

    /// 展开或收起一个长值。记的是列：换了行，这一列仍然展开着。
    fn toggle_record_value(&mut self, column: usize, cx: &mut Context<Self>) {
        let Some(name) = self.session.column_name(column).map(str::to_owned) else { return };
        if !self.record_expanded.remove(&name) {
            self.record_expanded.insert(name);
            self.record_reading = None;
        }
        cx.notify();
    }

    /// 测试用：详情里这一列写着的值。
    #[cfg(test)]
    pub fn record_label(&self, column: usize) -> Option<String> {
        record_row(&self.session).map(|row| record_field(&self.session, row, column).label)
    }

    /// 展开着的字段换到新的一行后还只有预览：停稳了再去读原值，按住方向键不会逐行发读取。
    pub(super) fn follow_expanded_values(&mut self, cx: &mut Context<Self>) {
        if !self.record_open || self.record_expanded.is_empty() {
            return;
        }
        let Some(row) = record_row(&self.session) else { return };
        let Some(row_id) = self.session.row_id(row).map(str::to_owned) else { return };
        let waiting = (0..self.session.column_count()).any(|column| {
            self.session.column_name(column).is_some_and(|name| self.record_expanded.contains(name)) && self.session.needs_full(row, column) && self.session.full_text_at(row, column).is_none()
        });
        let stamp = (row_id, self.session.sheet_serial());
        if !waiting || self.record_reading.as_ref() == Some(&stamp) {
            return;
        }
        self.record_reading = Some(stamp.clone());
        cx.spawn(async move |view, cx| {
            cx.background_executor().timer(super::FOLLOW_READ_DELAY).await;
            let _ = view.update(cx, |this, cx| {
                let Some(row) = record_row(&this.session).filter(|row| this.session.row_id(*row) == Some(stamp.0.as_str()) && this.session.sheet_serial() == stamp.1) else { return };
                let cells = (0..this.session.column_count())
                    .filter(|column| this.session.column_name(*column).is_some_and(|name| this.record_expanded.contains(name)))
                    .map(|column| (row, column))
                    .collect::<Vec<_>>();
                let reads = this.session.begin_full_cells(&cells);
                this.start_full_reads(reads, None, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 在字段搜索里按 Enter：停到第一个命中的字段上，键盘回到表格。
    pub(super) fn pick_searched_field(&mut self, cx: &mut Context<Self>) {
        let Some(column) = record_columns(&self.session, self.record_search.read(cx).value().as_ref()).first().copied() else { return };
        self.clear_record_search = true;
        self.focus_record_field(column, cx);
    }

    /// 右侧详情：标题行（第几条、上一行、下一行、关闭）、字段搜索和字段列表；打开了完整值时下半截是查看器。
    #[inline(never)]
    pub(super) fn render_record(&self, p: &Palette, m: Metrics, entity: &Entity<GridPane>, width: f32) -> AnyElement {
        let t = |key: &str| self.record_text(key);
        let row = record_row(&self.session);
        let title = row.map(|row| i18n::fill(&i18n::text(self.locale, "grid.record.title"), &[("row", &self.session.row_number(row))])).unwrap_or_else(|| i18n::text(self.locale, "grid.record.open"));
        let total = self.session.full_count().filter(|_| row.is_some());
        let count = self.session.loaded_len();
        let scope = self.record_scope_text().map(SharedString::from);
        let header = div()
            .flex_none()
            .h(px(m.bar_h()))
            .pl(px(Space::LG))
            .pr(px(Space::SM))
            .flex()
            .items_center()
            .gap(px(Space::XS))
            .child(
                div()
                    .id("grid-record-title")
                    .test_support()
                    .aria_label(SharedString::from(title.clone()))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(px(Space::XS))
                    // 结果是被什么条件筛过、按什么排的，悬停标题就能看到。
                    .when_some(scope, |this, scope| this.tooltip_text(scope))
                    .child(div().min_w_0().truncate().text_size(px(TypeScale::MD)).font_weight(gpui_kit::FontWeight::SEMIBOLD).text_color(p.text).child(SharedString::from(title)))
                    .when_some(total, |this, total| this.child(div().flex_none().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(SharedString::from(format!("/ {}", super::group_digits(total)))))),
            )
            .child(kit::icon_button("grid-record-prev", IconName::ChevronUp, t("grid.record.prev"), pane_command(entity, "grid-record-prev")).xsmall().disabled(row.is_none_or(|row| row == 0)))
            .child(kit::icon_button("grid-record-next", IconName::ChevronDown, t("grid.record.next"), pane_command(entity, "grid-record-next")).xsmall().disabled(row.is_none_or(|row| row + 1 >= count)))
            .child(kit::icon_button("grid-record-close", IconName::X, t("grid.record.close"), pane_command(entity, "grid-record-close")).xsmall());
        let search = (self.session.column_count() > SEARCH_ABOVE).then(|| {
            div().flex_none().px(px(Space::MD)).pb(px(Space::SM)).child(
                kit::text_input("grid-record-search", &self.record_search, t("grid.record.search"))
                    .small()
                    .prefix(kit::input_prefix(IconName::Search, 13., p.text_faint))
                    .cleanable(true),
            )
        });
        let fields = if row.is_none() || self.record_columns.is_empty() {
            let key = if row.is_none() { "grid.record.empty" } else { "grid.record.noField" };
            div().id("grid-record-none").test_support().flex_1().p(px(Space::LG)).text_size(px(TypeScale::SM)).text_color(p.text_muted).child(t(key)).into_any_element()
        } else {
            let owner = entity.clone();
            let columns = Rc::clone(&self.record_columns);
            div()
                .id("grid-record-fields")
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    list(self.record_list.clone(), move |index, window, cx| {
                        let Some(column) = columns.get(index).copied() else { return div().into_any_element() };
                        owner.update(cx, |pane, cx| stack_frame(|| pane.render_record_field(column, window, cx)))
                    })
                    .size_full(),
                )
                .child(div().absolute().top_0().bottom_0().right_0().w(Scrollbar::width()).child(Scrollbar::vertical(&self.record_list)))
                .into_any_element()
        };
        let mut panel = div()
            .id("grid-record")
            .debug_selector(|| "grid-record".to_owned())
            .test_support()
            .role(gpui_kit::Role::Region)
            .aria_label(t("grid.record.open"))
            .flex_none()
            .w(px(width))
            .h_full()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(p.line_soft)
            .bg(p.surface)
            .child(header)
            .children(search)
            .child(fields);
        // 选区不止一格且可写时，底部给出这些格子适用的批量动作；只读态或单格时不占地方。
        let selected = self.selection_size();
        if self.session.writable() && selected > 1 {
            // 大选区只报"多格"：不必为了显示数字把整张表展开成格子。
            let count = if selected == usize::MAX {
                t("grid.record.selectionMany")
            } else {
                SharedString::from(i18n::fill(&i18n::text(self.locale, "grid.record.selection"), &[("count", &selected.to_string())]))
            };
            panel = panel.child(
                div()
                    .id("grid-record-batch")
                    .debug_selector(|| "grid-record-batch".to_owned())
                    .flex_none()
                    .px(px(Space::MD))
                    .py(px(Space::SM))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Space::XS))
                    .border_t_1()
                    .border_color(p.line_soft)
                    .child(kit::pill(count, p.accent_text, p.accent_soft))
                    .child(kit::tool_button("grid-selection-set", Some(IconName::Pencil), t("grid.write.setValue"), pane_command(entity, "grid-selection-set")))
                    .child(kit::tool_button("grid-selection-null", Some(IconName::X), t("grid.write.setNull"), pane_command(entity, "grid-selection-null")))
                    .child(kit::icon_button("grid-record-copy", IconName::Copy, t("grid.record.copySelection"), pane_command(entity, "copy-region"))),
            );
        }
        if let Some(viewer) = self.format_viewer.clone() {
            panel = panel.child(div().flex_1().min_h(px(180.)).min_w(px(0.)).bg(p.surface).border_t_1().border_color(p.line_soft).child(viewer));
        }
        panel.into_any_element()
    }

    /// 一个字段。列表只为看得见的字段调用它。
    fn render_record_field(&mut self, column: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = record_row(&self.session).filter(|_| column < self.session.column_count()) else {
            return div().into_any_element();
        };
        let p = Palette::of(cx);
        let entity = cx.entity();
        let field = record_field(&self.session, row, column);
        let current = self.session.focus_cell().is_none_or(|(_, focus)| focus == column) && self.session.focus_cell().is_some();
        let expanded = field.long && self.record_expanded.contains(&field.name);
        // 只有正在显示的那一行才是这次暂存的目标：行换了就不再摆输入框，免得把上一行留下的文字当成这一行的值。
        let editing = self.record_edit.as_ref().is_some_and(|(row_id, target)| *target == column && self.session.row_id(row) == Some(row_id.as_str()));
        let value = if editing {
            let editor = FieldEditor {
                input: self.record_input.clone(),
                error: self.record_error.clone(),
                can_null: self.session.column_nullable(column),
                can_default: self.session.column_has_default(column),
                picker: self.build_edit_panel(&p, &entity, window, cx),
            };
            self.render_field_editor(editor, &p, &entity)
        } else {
            let text = if expanded { self.expanded_text(row, column) } else { SharedString::from(field.label.clone()) };
            self.render_field_value(&field, text, expanded, &p, &entity)
        };
        let focus = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| pane.focus_record_field(column, cx));
            }
        };
        let open = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| pane.open_record_value(column, cx));
            }
        };
        let name = if field.hidden { format!("{} {}", field.name, i18n::text(self.locale, "grid.record.hidden")) } else { field.name.clone() };
        let abbr = type_abbr(&field.type_name);
        let tip = if field.type_name.trim().is_empty() { SharedString::from(name.clone()) } else { SharedString::from(format!("{name} · {}", field.type_name.trim())) };
        div()
            .px(px(Space::SM))
            .pb(px(Space::XXS))
            .child(
                div()
                    .id(("grid-record-field", column))
                    .debug_selector(move || format!("grid-record-field-{column}"))
                    .px(px(Space::MD))
                    .py(px(Space::SM))
                    .rounded(px(Radius::CONTROL))
                    .flex()
                    .flex_col()
                    .gap(px(Space::XXS))
                    .aria_selected(current)
                    .test_support()
                    .when(current, |this| this.bg(p.accent_soft))
                    .when(!current, |this| this.hover(|style| style.bg(p.hover)))
                    .child(
                        div()
                            .id(("grid-record-name", column))
                            .flex()
                            .items_center()
                            .gap(px(Space::XS))
                            .min_h(px(16.))
                            .cursor_pointer()
                            .tooltip_text(tip)
                            .text_size(px(TypeScale::XS))
                            .when(field.changed, |this| this.child(kit::status_dot(p.warn)))
                            .child(div().min_w_0().truncate().text_color(p.text_muted).child(SharedString::from(name)))
                            .when(!abbr.is_empty(), |this| {
                                this.child(
                                    div()
                                        .id(("grid-record-badge", column))
                                        .debug_selector(move || format!("grid-record-badge-{column}"))
                                        .flex_none()
                                        .text_color(p.text_faint)
                                        .child(SharedString::from(abbr.to_lowercase())),
                                )
                            })
                            // 显示的只是预览片段：直接标出来，别让截断显示被当成完整值。
                            .when(field.preview, |this| {
                                this.child(
                                    div()
                                        .id(("grid-record-preview", column))
                                        .debug_selector(move || format!("grid-record-preview-{column}"))
                                        .flex_none()
                                        .tooltip_text(self.record_text("grid.value.previewTag"))
                                        .child(kit::pill(self.record_text("grid.record.preview"), p.accent_text, p.accent_soft)),
                                )
                            })
                            .on_click(focus)
                            .child(div().flex_1())
                            .when(field.long || field.json || current, |this| {
                                this.child(kit::icon_button(("grid-record-open", column), IconName::Maximize, self.record_text("grid.record.openValue"), open).xsmall())
                            }),
                    )
                    .child(value),
            )
            .into_any_element()
    }

    /// 展开后的正文：原值照原样换行；太长时只铺前一段，剩下的在完整值查看器里。
    fn expanded_text(&self, row: usize, column: usize) -> SharedString {
        let Some(text) = self.session.current_text(row, column) else {
            return SharedString::from(self.session.cell_label(row, column));
        };
        match text.char_indices().nth(EXPANDED_CHARS) {
            Some((end, _)) => SharedString::from(format!("{}…", &text[..end])),
            None => SharedString::from(text),
        }
    }

    fn render_field_value(&self, field: &RecordField, text: SharedString, expanded: bool, p: &Palette, entity: &Entity<GridPane>) -> AnyElement {
        let column = field.column;
        let weak = field.null || field.placeholder;
        // 可写时点值就开始暂存；只读时同一处给出原因并打开完整值。
        // JSON `{ }` 徽标单独响应点击以直接打开完整值，正文保持编辑/只读语义提示。
        let press = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| pane.record_field_press(column, cx));
            }
        };
        let inspect_json = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                entity.update(cx, |pane, cx| pane.open_record_value(column, cx));
            }
        };
        let toggle = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| pane.toggle_record_value(column, cx));
            }
        };
        let body = div()
            .min_w_0()
            .flex_1()
            .when(weak, |this| this.text_size(px(TypeScale::SM)))
            .when(!weak, |this| this.text_size(px(TypeScale::MD)))
            .text_color(if weak { p.text_faint } else { p.text })
            .when(field.null, |this| this.italic())
            .when(!expanded, |this| this.line_clamp(VALUE_LINES))
            .child(text);
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(Space::XXS))
            .child(
                div()
                    .id(("grid-record-value", column))
                    .debug_selector(move || format!("grid-record-value-{column}"))
                    .test_support()
                    .aria_label(SharedString::from(field.label.clone()))
                    .w_full()
                    .min_h(px(18.))
                    .flex()
                    .items_start()
                    .gap(px(Space::XS))
                    .cursor_pointer()
                    .tooltip_text(self.record_text(if self.session.writable() { "grid.record.editValue" } else { "grid.status.readonly" }))
                    .when(field.json, |this| {
                        this.child(
                            div()
                                .id(("grid-record-json", column))
                                .flex_none()
                                .px(px(Space::XXS))
                                .rounded(px(Radius::TAG))
                                .bg(p.accent_soft)
                                .text_size(px(TypeScale::XS))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.accent_text)
                                .cursor_pointer()
                                .tooltip_text(self.record_text("grid.record.openValue"))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(inspect_json)
                                .child(SharedString::from("{ }")),
                        )
                    })
                    .child(body)
                    .on_click(press),
            )
            .when(field.long, |this| {
                let key = if expanded { "grid.record.collapse" } else { "grid.record.expand" };
                this.child(kit::tool_button(("grid-record-expand", column), None, self.record_text(key), toggle).xsmall())
            })
            .into_any_element()
    }

    /// 就地暂存：值直接变成文本输入，Enter 暂存、Esc 取消，没有弹窗。
    fn render_field_editor(&self, editor: FieldEditor, p: &Palette, entity: &Entity<GridPane>) -> AnyElement {
        let set_null = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| pane.record_set_null(cx));
            }
        };
        let set_default = {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                entity.update(cx, |pane, cx| pane.record_set_default(cx));
            }
        };
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(Space::XS))
            .child(kit::text_input("grid-record-input", &editor.input, self.record_text("grid.record.editHint")).small())
            .when(editor.can_null || editor.can_default, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(Space::XS))
                        .when(editor.can_null, |this| this.child(kit::tool_button("grid-record-set-null", None, self.record_text("grid.value.setNull"), set_null).xsmall()))
                        .when(editor.can_default, |this| this.child(kit::tool_button("grid-record-set-default", None, self.record_text("grid.value.setDefault"), set_default).xsmall())),
                )
            })
            .when_some(editor.error, |this, error| {
                this.child(
                    div()
                        .id("grid-record-error")
                        .debug_selector(|| "grid-record-error".to_owned())
                        .test_support()
                        .flex()
                        .items_center()
                        .gap(px(Space::XS))
                        .text_size(px(TypeScale::XS))
                        .text_color(p.danger)
                        .child(kit::icon(IconName::CircleAlert, 12., p.danger))
                        .child(div().min_w_0().child(SharedString::from(error))),
                )
            })
            .children(editor.picker)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::views::grid::session::{column_of, schema_from_parts, GridColumn, GridRow};

    fn grid(rows: usize) -> SharedGrid {
        let schema = schema_from_parts("sqlite", "", "people", "table", vec![column_of("id", "integer", true), column_of("name", "text", false), column_of("note", "text", false)], vec!["id".to_owned()]).unwrap();
        let columns = crate::app::views::grid::session::columns_from_schema(&schema, true);
        let rows = (0..rows)
            .map(|index| GridRow {
                id: (index + 1).to_string(),
                values: vec![Some((index + 1).to_string()), Some(format!("名{index}")), if index == 0 { None } else { Some("备注".into()) }],
                located: true,
                locator: vec![("id".to_owned(), Some((index + 1).to_string()))],
                inserted: false,
            })
            .collect::<Vec<_>>();
        let mut grid = SharedGrid::new();
        let count = rows.len() as i64;
        grid.load_local(columns, rows, Some(count), Some(schema));
        grid
    }

    /// 当前行的全部字段；没有已加载的行时为空。
    fn fields(grid: &SharedGrid) -> Vec<RecordField> {
        let row = record_row(grid).expect("有行");
        record_columns(grid, "").into_iter().map(|column| record_field(grid, row, column)).collect()
    }

    #[test]
    fn record_view_lists_every_column_and_steps_until_the_ends() {
        let mut grid = grid(3);
        assert_eq!(record_row(&grid), Some(0), "没有焦点时显示第一行");
        assert_eq!(fields(&grid).iter().map(|field| field.name.as_str()).collect::<Vec<_>>(), vec!["id", "name", "note"]);
        assert!(fields(&grid)[2].null);
        assert!(!record_step(&mut grid, false), "第一行没有上一行");
        assert!(record_step(&mut grid, true));
        assert_eq!(record_row(&grid), Some(1));
        assert_eq!(fields(&grid)[1].label, "名1");
        assert!(record_step(&mut grid, true));
        assert_eq!(record_row(&grid), Some(2));
        assert!(!record_step(&mut grid, true), "最后一行没有下一行");
        assert_eq!(record_row(&grid), Some(2));
        assert!(record_step(&mut grid, false));
        assert_eq!(record_row(&grid), Some(1));
    }

    #[test]
    fn record_view_follows_the_focused_row_and_falls_back_after_a_reload() {
        let mut grid = grid(3);
        grid.select(2, 1, false);
        assert_eq!(fields(&grid)[0].label, "3");
        // 隐藏列仍在记录视图里，只是被标出来。
        assert!(grid.hide_column(2));
        assert_eq!(fields(&grid).len(), 3);
        assert!(fields(&grid)[2].hidden);
        // 重新读取：焦点行还在，就按行 id 跟过去（即便位置变了）。
        let columns: Vec<GridColumn> = crate::app::views::grid::session::columns_from_schema(grid.schema().unwrap(), true);
        let reordered = vec![
            GridRow { id: "3".into(), values: vec![Some("3".into()), Some("名2".into()), None], located: true, locator: vec![("id".into(), Some("3".into()))], inserted: false },
            GridRow { id: "1".into(), values: vec![Some("1".into()), Some("名0".into()), None], located: true, locator: vec![("id".into(), Some("1".into()))], inserted: false },
        ];
        let schema = grid.schema().cloned();
        grid.replace_fetched(columns.clone(), reordered, 0, Some(2), false, schema.clone());
        assert_eq!(record_row(&grid), Some(0));
        assert_eq!(fields(&grid)[0].label, "3", "跟着原来的焦点行");
        // 焦点行不在新结果里：回到第一行。
        let without = vec![GridRow { id: "1".into(), values: vec![Some("1".into()), Some("名0".into()), None], located: true, locator: vec![("id".into(), Some("1".into()))], inserted: false }];
        grid.replace_fetched(columns, without, 0, Some(1), false, schema);
        assert_eq!(record_row(&grid), Some(0));
        assert_eq!(fields(&grid)[0].label, "1");
        assert!(!record_step(&mut grid, true) && !record_step(&mut grid, false), "只有一行");
    }
}
