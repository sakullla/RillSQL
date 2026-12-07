//! 纵向记录视图：把焦点行按"列名—值"两栏列出来，可切到上一行/下一行。
//! 记录视图始终跟着网格的焦点行走：重新读取后焦点按行 id 挂回，那一行不在了就回到第一行。

use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::component::input::InputState;
use gpui_kit::component::Sizable as _;
use gpui_kit::{div, px, AnyElement, App, Entity, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, TestSupportExt as _, Window};

use crate::i18n::{self, Locale};
use crate::ui::kit::{self, Metrics, Palette, Radius, Space, Tip as _, TypeScale};
use crate::ui::kit::ScrollAreaExt as _;
use crate::ui::FormatViewer;

use super::session::{is_json_value, json_type, type_abbr, CellKind, SharedGrid};
use super::GridPane;

/// 记录面板只读字段值的最大预览高度：避免单条长/多行文本把其余字段挤出可视区。
const RECORD_VALUE_MAX_H: f32 = 72.;

/// 记录面板的就地暂存状态。非模态：值直接在字段行里改，Enter 暂存、Esc 取消。
pub struct RecordEdit {
    /// 正在编辑的逻辑列。
    pub column: Option<usize>,
    /// 面板里的文本输入；Enter 由订阅提交，Esc 由网格按键处理。
    pub input: Option<Entity<InputState>>,
    /// 正在编辑的格的本地校验错误；有错误时不关闭输入，就近提示。
    pub error: Option<String>,
    /// 正在编辑的列是否允许 NULL。
    pub can_null: bool,
    /// 正在编辑的列是否有默认值。
    pub can_default: bool,
    /// 目标格可写；不可写时点值只说明原因并打开完整值。
    pub writable: bool,
    /// 选区格子数：大于一格时在面板底部给出适用的批量动作。
    pub selected: usize,
    /// 排序/筛选状态的说明；没有条件时为空。
    pub scope: Option<String>,
}

/// 记录视图里的一格：逻辑列、列名、类型和显示文本（含暂存修改）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordField {
    pub column: usize,
    pub name: String,
    pub type_name: String,
    pub label: String,
    pub null: bool,
    /// JSON 列或合法 JSON 对象/数组值，展示紧凑 `{ }` 标识并可一键在检视器展开。
    pub json: bool,
    /// 这一格显示的只是预览片段；完整值要从查看器读取。
    pub preview: bool,
    /// 这一列在网格里被隐藏了；记录视图仍列出它，只是标出来。
    pub hidden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordView {
    /// 当前显示行号（网格里的位置）。
    pub row: usize,
    /// 行号文本：和网格行号列一致（翻页偏移已算进去，新增行是 +）。
    pub row_number: String,
    pub fields: Vec<RecordField>,
    pub can_prev: bool,
    pub can_next: bool,
}

/// 记录视图显示哪一行：有焦点就是焦点行，否则（或焦点行已不在）是第一行。
pub fn record_row(grid: &SharedGrid) -> Option<usize> {
    let count = grid.loaded_len();
    if count == 0 {
        return None;
    }
    Some(grid.focus_cell().map(|(row, _)| row).filter(|row| *row < count).unwrap_or(0))
}

/// 焦点行的全部逻辑列；没有已加载的行时为空。
pub fn record_view(grid: &SharedGrid) -> Option<RecordView> {
    let row = record_row(grid)?;
    let names = grid.column_names();
    let fields = names
        .into_iter()
        .enumerate()
        .map(|(column, name)| {
            let shown = grid.show_cell(row, column, false);
            let type_name = grid.column_type(column).unwrap_or("").to_owned();
            let label = grid.cell_label(row, column);
            let json = matches!(shown.kind, CellKind::Text | CellKind::Large) && is_json_value(json_type(&type_name), &label);
            RecordField {
                column,
                name,
                type_name,
                label,
                null: shown.kind == CellKind::Null,
                json,
                preview: shown.preview,
                hidden: grid.column_hidden(column),
            }
        })
        .collect();
    Some(RecordView {
        row,
        row_number: grid.row_number(row),
        fields,
        can_prev: row > 0,
        can_next: row + 1 < grid.loaded_len(),
    })
}

/// 切到上一行/下一行：移动的是网格焦点本身，记录视图和网格高亮始终是同一行。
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

/// 右侧面板：标题行（行号、上一行、下一行、关闭）和"列名—值"列表。长值点开完整值查看器。
/// 尺寸跟随外壳密度：标题栏取 `bar_h`，字段行最小高度取 `row_h`，列名栏与面板宽度随行高等比伸缩。
#[allow(clippy::too_many_arguments)]
pub fn render_record(
    view: Option<RecordView>,
    locale: Locale,
    p: &Palette,
    m: Metrics,
    mono: SharedString,
    entity: &Entity<GridPane>,
    width: f32,
    edit: RecordEdit,
    viewer: Option<Entity<FormatViewer>>,
) -> AnyElement {
    let t = |key: &str| SharedString::from(i18n::text(locale, key));
    let (title, can_prev, can_next) = match &view {
        Some(view) => (SharedString::from(i18n::fill(&i18n::text(locale, "grid.record.title"), &[("row", &view.row_number)])), view.can_prev, view.can_next),
        None => (t("grid.record.open"), false, false),
    };
    let header = div()
        .flex_none()
        .h(px(m.bar_h()))
        .px(px(Space::MD))
        .flex()
        .items_center()
        .gap(px(Space::XS))
        .border_b_1()
        .border_color(p.line_soft)
        .child(div().flex_1().truncate().text_size(px(TypeScale::SM)).font_weight(gpui_kit::FontWeight::MEDIUM).text_color(p.text).child(title))
        // 排序/筛选状态写在标题旁边：记录视图逐行看数据时也清楚当前结果是被什么条件筛过的。
        .when_some(edit.scope.clone(), |this, scope| this.child(kit::pill(scope, p.accent_text, p.accent_soft)))
        .child(kit::icon_button("grid-record-prev", IconName::ChevronUp, t("grid.record.prev"), pane_command(entity, "grid-record-prev")).disabled(!can_prev))
        .child(kit::icon_button("grid-record-next", IconName::ChevronDown, t("grid.record.next"), pane_command(entity, "grid-record-next")).disabled(!can_next))
        .child(kit::icon_button("grid-record-close", IconName::X, t("grid.record.close"), pane_command(entity, "grid-record-close")));
    let mut body = div().id("grid-record-fields").flex_1().min_h(px(0.)).scroll_area_y().flex().flex_col();
    match view {
        Some(view) => {
            for field in view.fields {
                body = body.child(stack_frame(|| {
                let column = field.column;
                let open = {
                    let entity = entity.clone();
                    move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
                        entity.update(cx, |pane, cx| pane.open_record_value(column, cx));
                    }
                };
                let name = if field.hidden { format!("{} {}", field.name, i18n::text(locale, "grid.record.hidden")) } else { field.name.clone() };
                let abbr = type_abbr(&field.type_name);
                let label_w = (width * 0.38).clamp(112., 168.);
                let col_tip = if field.type_name.trim().is_empty() {
                    SharedString::from(name.clone())
                } else {
                    SharedString::from(format!("{name} · {}", field.type_name.trim()))
                };
                div()
                        .id(("grid-record-field", column))
                        .debug_selector(move || format!("grid-record-field-{column}"))
                        .flex_none()
                        .min_h(px(m.row_h))
                        .px(px(Space::MD))
                        .py(px((m.row_pad_y - 1.).max(2.)))
                        .flex()
                        .items_center()
                        .gap(px(Space::MD))
                        .border_b_1()
                        .border_color(p.line_soft)
                        .hover(|style| style.bg(p.hover))
                        .child(
                            div()
                                .id(("grid-record-name", column))
                                .w(px(label_w))
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(Space::XS))
                                .tooltip_text(col_tip)
                                .child(div().min_w(px(0.)).truncate().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(SharedString::from(name)))
                                .when(!abbr.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .id(("grid-record-badge", column))
                                            .debug_selector(move || format!("grid-record-badge-{column}"))
                                            .flex_none()
                                            .px(px(Space::XS))
                                            .rounded(px(Radius::TAG))
                                            .bg(p.badge)
                                            .text_size(px(TypeScale::XS))
                                            .text_color(p.text_faint)
                                            .child(SharedString::from(abbr.clone())),
                                    )
                                }),
                        )
                        .child(match (edit.column == Some(column), edit.input.as_ref()) {
                            // 就地暂存：值直接变成文本输入，Enter 暂存、Esc 取消，没有弹窗。
                            (true, Some(input)) => {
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
                                let mut editor = div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(Space::XS))
                                    .child(kit::text_input("grid-record-input", input, t("grid.record.editHint")).small());
                                if edit.can_null || edit.can_default {
                                    editor = editor.child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(Space::XS))
                                            .when(edit.can_null, |this| {
                                                this.child(kit::tool_button("grid-record-set-null", None, t("grid.value.setNull"), set_null).xsmall())
                                            })
                                            .when(edit.can_default, |this| {
                                                this.child(kit::tool_button("grid-record-set-default", None, t("grid.value.setDefault"), set_default).xsmall())
                                            }),
                                    );
                                }
                                if let Some(error) = edit.error.clone() {
                                    editor = editor.child(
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
                                    );
                                }
                                editor.into_any_element()
                            }
                            _ => {
                                // 可写时点值就开始暂存；只读时同一处给出原因并打开完整值。
                                // JSON `{ }` 徽标单独响应点击以直接打开 FormatViewer，正文保持编辑/只读语义提示。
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
                                div()
                                    .id(("grid-record-value", column))
                                    .debug_selector(move || format!("grid-record-value-{column}"))
                                    .flex_1()
                                    .min_w_0()
                                    .max_h(px(RECORD_VALUE_MAX_H))
                                    .overflow_hidden()
                                    .px(px(Space::XS))
                                    .py(px(Space::XXS))
                                    .rounded(px(Radius::TAG))
                                    .flex()
                                    .items_center()
                                    .gap(px(Space::XS))
                                    .font_family(mono.clone())
                                    .text_size(px(TypeScale::SM))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(p.surface))
                                    .tooltip_text(if edit.writable { t("grid.record.editValue") } else { t("grid.status.readonly") })
                                    .when(!field.null, |this| this.text_color(p.text))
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
                                                .tooltip_text(t("grid.record.openValue"))
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                                .on_click(inspect_json)
                                                .child(SharedString::from("{ }")),
                                        )
                                    })
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .when(field.null, |this| {
                                                this.px(px(Space::XS))
                                                    .rounded(px(Radius::TAG))
                                                    .bg(p.badge)
                                                    .text_size(px(TypeScale::XS))
                                                    .italic()
                                                    .text_color(p.text_faint)
                                            })
                                            .child(SharedString::from(field.label.clone())),
                                    )
                                    .on_click(press)
                                    .into_any_element()
                            }
                        })
                        // 这一格显示的只是预览片段：字段行直接标出来，别让截断显示被当成完整值。
                        // 完整值仍从右边的按钮按定位读取。
                        .when(field.preview, |this| {
                            this.child(
                                div()
                                    .id(("grid-record-preview", column))
                                    .debug_selector(move || format!("grid-record-preview-{column}"))
                                    .flex_none()
                                    .tooltip_text(t("grid.value.previewTag"))
                                    .child(kit::pill(t("grid.record.preview"), p.accent_text, p.accent_soft)),
                            )
                        })
                        .child(kit::icon_button(("grid-record-open", column), IconName::Maximize, t("grid.record.openValue"), open).xsmall())
                }));
            }
        }
        None => {
            body = body.child(div().p(px(Space::LG)).text_size(px(TypeScale::SM)).text_color(p.text_muted).child(t("grid.record.empty")));
        }
    }
    let mut panel = div()
        .id("grid-record")
        .debug_selector(|| "grid-record".to_owned())
        .role(gpui_kit::Role::Region)
        .aria_label(t("grid.record.open"))
        .flex_none()
        .w(px(width))
        .h_full()
        .flex()
        .flex_col()
        .border_l_1()
        .border_color(p.line_soft)
        .bg(p.chrome)
        .child(header)
        .child(body);
    // 选区不止一格且可写时，面板底部给出这些格子适用的批量动作；只读态或单格时不占地方。
    if edit.writable && edit.selected > 1 {
        // 大选区只报"多格"：面板不必为了显示数字把整张表展开成格子。
        let count = if edit.selected == usize::MAX {
            t("grid.record.selectionMany")
        } else {
            SharedString::from(i18n::fill(&i18n::text(locale, "grid.record.selection"), &[("count", &edit.selected.to_string())]))
        };
        panel = panel.child(
            div()
                .id("grid-record-batch")
                .debug_selector(|| "grid-record-batch".to_owned())
                .flex_none()
                .px(px(Space::MD))
                .py(px(Space::SM))
                .flex()
                .items_center()
                .gap(px(Space::XS))
                .bg(p.raised)
                .border_t_1()
                .border_color(p.line_soft)
                .child(kit::pill(count, p.accent_text, p.accent_soft))
                .child(kit::tool_button("grid-selection-set", Some(IconName::Pencil), t("grid.write.setValue"), pane_command(entity, "grid-selection-set")))
                .child(kit::tool_button("grid-selection-null", Some(IconName::X), t("grid.write.setNull"), pane_command(entity, "grid-selection-null")))
                .child(kit::icon_button("grid-record-copy", IconName::Copy, t("grid.record.copySelection"), pane_command(entity, "copy-region"))),
        );
    }
    if let Some(viewer) = viewer {
        panel = panel.child(div().flex_1().min_h(px(180.)).min_w(px(0.)).bg(p.surface).border_t_1().border_color(p.line_soft).child(viewer));
    }
    panel.into_any_element()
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

    #[test]
    fn record_view_lists_every_column_and_steps_until_the_ends() {
        let mut grid = grid(3);
        let view = record_view(&grid).expect("有行");
        assert_eq!(view.row, 0, "没有焦点时显示第一行");
        assert_eq!(view.fields.iter().map(|field| field.name.as_str()).collect::<Vec<_>>(), vec!["id", "name", "note"]);
        assert!(view.fields[2].null);
        assert!(!view.can_prev && view.can_next);
        assert!(!record_step(&mut grid, false), "第一行没有上一行");
        assert!(record_step(&mut grid, true));
        let view = record_view(&grid).unwrap();
        assert_eq!(view.row, 1);
        assert_eq!(view.fields[1].label, "名1");
        assert!(record_step(&mut grid, true));
        let view = record_view(&grid).unwrap();
        assert_eq!(view.row, 2);
        assert!(view.can_prev && !view.can_next, "最后一行的下一行禁用");
        assert!(!record_step(&mut grid, true));
        assert_eq!(record_view(&grid).unwrap().row, 2);
        assert!(record_step(&mut grid, false));
        assert_eq!(record_view(&grid).unwrap().row, 1);
    }

    #[test]
    fn record_view_follows_the_focused_row_and_falls_back_after_a_reload() {
        let mut grid = grid(3);
        grid.select(2, 1, false);
        assert_eq!(record_view(&grid).unwrap().fields[0].label, "3");
        // 隐藏列仍在记录视图里，只是被标出来。
        assert!(grid.hide_column(2));
        let view = record_view(&grid).unwrap();
        assert_eq!(view.fields.len(), 3);
        assert!(view.fields[2].hidden);
        // 重新读取：焦点行还在，就按行 id 跟过去（即便位置变了）。
        let columns: Vec<GridColumn> = crate::app::views::grid::session::columns_from_schema(grid.schema().unwrap(), true);
        let reordered = vec![
            GridRow { id: "3".into(), values: vec![Some("3".into()), Some("名2".into()), None], located: true, locator: vec![("id".into(), Some("3".into()))], inserted: false },
            GridRow { id: "1".into(), values: vec![Some("1".into()), Some("名0".into()), None], located: true, locator: vec![("id".into(), Some("1".into()))], inserted: false },
        ];
        let schema = grid.schema().cloned();
        grid.replace_fetched(columns.clone(), reordered, 0, Some(2), false, schema.clone());
        let view = record_view(&grid).unwrap();
        assert_eq!(view.row, 0);
        assert_eq!(view.fields[0].label, "3", "跟着原来的焦点行");
        // 焦点行不在新结果里：回到第一行。
        let without = vec![GridRow { id: "1".into(), values: vec![Some("1".into()), Some("名0".into()), None], located: true, locator: vec![("id".into(), Some("1".into()))], inserted: false }];
        grid.replace_fetched(columns, without, 0, Some(1), false, schema);
        let view = record_view(&grid).unwrap();
        assert_eq!(view.row, 0);
        assert_eq!(view.fields[0].label, "1");
        assert!(!view.can_prev && !view.can_next);
    }
}
