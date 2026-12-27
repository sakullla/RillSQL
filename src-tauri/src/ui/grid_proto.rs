//! Virtual DataTable prototype. A plain table is not used for these fixtures.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeMap;
use std::ops::Range;

use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, Styled as _, Window, div, px,
};

pub const READONLY_ROWS: usize = 10_000;
pub const EDITABLE_ROWS: usize = 1_000;
const COLS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridFixture {
    ReadOnly,
    Editable,
}

pub struct GridPrototype {
    table: Entity<TableState<GridDelegate>>,
    fixture: GridFixture,
}

struct GridDelegate {
    fixture: GridFixture,
    rows: usize,
    edits: BTreeMap<(usize, usize), String>,
    draft: Option<Draft>,
    anchor: (usize, usize),
    focus: (usize, usize),
    widths: [Pixels; COLS],
    deleted: BTreeMap<usize, bool>,
}

struct Draft {
    row: usize,
    col: usize,
    original: String,
    text: String,
}

impl GridPrototype {
    pub fn new(fixture: GridFixture, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let delegate = GridDelegate::new(fixture);
        let table = cx.new(|cx| {
            TableState::new(delegate, window, cx)
                .cell_selectable(true)
                .row_selectable(true)
                .col_resizable(true)
                .row_header(true)
        });
        Self { table, fixture }
    }

    pub fn rows(&self, cx: &App) -> usize {
        self.table.read(cx).delegate().rows
    }

    pub fn select(&mut self, row: usize, col: usize, extend: bool, cx: &mut App) {
        self.table.update(cx, |state, cx| {
            state.delegate_mut().select(row, col, extend);
            state.set_selected_cell(row, col, cx);
        });
    }

    pub fn selected_cell(&self, cx: &App) -> Option<(usize, usize)> {
        self.table.read(cx).selected_cell()
    }

    pub fn scroll_to(&mut self, row: usize, cx: &mut App) {
        self.table.update(cx, |state, cx| state.scroll_to_row(row, cx));
    }

    pub fn visible_rows(&self, cx: &App) -> Range<usize> {
        self.table.read(cx).visible_range().rows().clone()
    }

    pub fn copy_tsv(&mut self, cx: &mut App) -> String {
        // Clicks and arrow keys update TableState's cell only. The copy rectangle
        // stays at the delegate anchor until that cell is adopted.
        self.table.update(cx, |state, _cx| {
            if let Some((row, col)) = state.selected_cell() {
                if state.delegate().focus != (row, col) {
                    state.delegate_mut().select(row, col, false);
                }
            }
        });
        let tsv = self.table.read(cx).delegate().tsv();
        cx.write_to_clipboard(ClipboardItem::new_string(tsv.clone()));
        tsv
    }

    pub fn begin_edit(&mut self, cx: &mut App) -> bool {
        self.table.update(cx, |state, cx| {
            let editable = state.delegate().fixture == GridFixture::Editable;
            if !editable {
                return false;
            }
            let focus = state.delegate().focus;
            state.delegate_mut().begin_edit(focus.0, focus.1);
            cx.notify();
            true
        })
    }

    pub fn set_draft(&mut self, text: &str, cx: &mut App) -> bool {
        self.table.update(cx, |state, cx| {
            let changed = state.delegate_mut().set_draft(text);
            if changed {
                cx.notify();
            }
            changed
        })
    }

    pub fn commit_edit(&mut self, cx: &mut App) -> bool {
        self.table.update(cx, |state, cx| {
            let committed = state.delegate_mut().commit();
            if committed {
                cx.notify();
            }
            committed
        })
    }

    pub fn cancel_edit(&mut self, cx: &mut App) -> bool {
        self.table.update(cx, |state, cx| {
            let cancelled = state.delegate_mut().cancel();
            if cancelled {
                cx.notify();
            }
            cancelled
        })
    }

    pub fn cell(&self, row: usize, col: usize, cx: &App) -> String {
        self.table.read(cx).delegate().cell_value(row, col)
    }

    pub fn fit_column(&mut self, col: usize, window: &mut Window, cx: &mut App) -> bool {
        self.table
            .update(cx, |state, cx| state.fit_col(col, window, cx))
    }

    pub fn set_column_width(&mut self, col: usize, width: Pixels, cx: &mut App) {
        self.table.update(cx, |state, cx| {
            if let Some(slot) = state.delegate_mut().widths.get_mut(col) {
                *slot = width;
            }
            state.refresh(cx);
        });
    }

    pub fn column_width(&self, col: usize, cx: &App) -> Option<Pixels> {
        self.table.read(cx).col_width(col)
    }

    pub fn mark_delete(&mut self, cx: &mut App) -> bool {
        self.table.update(cx, |state, cx| {
            if state.delegate().fixture != GridFixture::Editable {
                return false;
            }
            let row = state.delegate().focus.0;
            state.delegate_mut().deleted.insert(row, true);
            cx.notify();
            true
        })
    }
}

impl Render for GridPrototype {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("data-grid")
            .h(px(280.))
            .w_full()
            .child(
                DataTable::new(&self.table).accessibility_label(match self.fixture {
                    GridFixture::ReadOnly => "只读结果",
                    GridFixture::Editable => "可编辑表格",
                }),
            )
    }
}

impl GridDelegate {
    fn new(fixture: GridFixture) -> Self {
        let rows = match fixture {
            GridFixture::ReadOnly => READONLY_ROWS,
            GridFixture::Editable => EDITABLE_ROWS,
        };
        Self {
            fixture,
            rows,
            edits: BTreeMap::new(),
            draft: None,
            anchor: (0, 0),
            focus: (0, 0),
            widths: [px(96.), px(120.), px(88.), px(140.)],
            deleted: BTreeMap::new(),
        }
    }

    fn select(&mut self, row: usize, col: usize, extend: bool) {
        let row = row.min(self.rows.saturating_sub(1));
        let col = col.min(COLS - 1);
        if !extend {
            self.anchor = (row, col);
        }
        self.focus = (row, col);
    }

    fn rect(&self) -> (Range<usize>, Range<usize>) {
        let row_start = self.anchor.0.min(self.focus.0);
        let row_end = self.anchor.0.max(self.focus.0) + 1;
        let col_start = self.anchor.1.min(self.focus.1);
        let col_end = self.anchor.1.max(self.focus.1) + 1;
        (row_start..row_end, col_start..col_end)
    }

    fn cell_value(&self, row: usize, col: usize) -> String {
        if let Some(draft) = &self.draft {
            if draft.row == row && draft.col == col {
                return draft.text.clone();
            }
        }
        self.edits
            .get(&(row, col))
            .cloned()
            .unwrap_or_else(|| format!("r{row}c{col}"))
    }

    fn begin_edit(&mut self, row: usize, col: usize) {
        let original = self.cell_value(row, col);
        self.draft = Some(Draft {
            row,
            col,
            text: original.clone(),
            original,
        });
    }

    fn set_draft(&mut self, text: &str) -> bool {
        let Some(draft) = &mut self.draft else {
            return false;
        };
        draft.text = text.to_string();
        true
    }

    fn commit(&mut self) -> bool {
        let Some(draft) = self.draft.take() else {
            return false;
        };
        self.edits.insert((draft.row, draft.col), draft.text);
        true
    }

    fn cancel(&mut self) -> bool {
        let Some(draft) = self.draft.take() else {
            return false;
        };
        let _ = draft.original;
        true
    }

    fn tsv(&self) -> String {
        let (rows, cols) = self.rect();
        let mut lines = Vec::new();
        for row in rows {
            let mut cells = Vec::new();
            for col in cols.clone() {
                cells.push(self.cell_value(row, col));
            }
            lines.push(cells.join("\t"));
        }
        lines.join("\n")
    }
}

impl TableDelegate for GridDelegate {
    fn columns_count(&self, _: &App) -> usize {
        COLS
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        Column::new(format!("c{col_ix}"), format!("列{col_ix}"))
            .width(self.widths[col_ix])
            .resizable(true)
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div().child(SharedString::from(self.cell_value(row_ix, col_ix)))
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        self.cell_value(row_ix, col_ix)
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        Some(SharedString::from(self.cell_value(row_ix, col_ix)))
    }

    fn fit_column(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> Option<Pixels> {
        Some(self.widths.get(col_ix).copied().unwrap_or(px(96.)) + px(48.))
    }
}
