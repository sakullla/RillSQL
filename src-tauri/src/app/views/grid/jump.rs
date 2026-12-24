//! 外键跳转：打开被引用的表、只留下那条记录，并留一条看得见的回路（R5）。
//!
//! 网格只算出目标和引用键，由外壳打开工作项；目标表的网格收下引用键，读回来以后停在那条记录上。
//! 每跳一次压一条回路。引用自己的表（上级、父分类）在同一个标签里跳，返回时把原来的条件、页和当前行放回去。

use super::*;

/// 回路最多记几层；更早的只能从标签条回去。
const TRAIL_LIMIT: usize = 20;

/// 外键跳转的目标：被引用的表，以及引用键的每一列和它的值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridNavigation {
    pub connection_id: String,
    pub connection_name: String,
    pub database: String,
    pub schema: String,
    pub table: String,
    pub engine: String,
    pub environment: String,
    pub keys: Vec<(String, String)>,
}

impl GridNavigation {
    /// 表数据工作项的对象规格。
    pub fn spec(&self) -> String {
        crate::app::model::ObjectTarget::new(
            self.connection_id.clone(),
            self.connection_name.clone(),
            self.database.clone(),
            self.schema.clone(),
            self.table.clone(),
            self.engine.clone(),
            self.environment.clone(),
        )
        .spec()
    }
}

/// 从哪个工作项跳过来的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JumpOrigin {
    pub tab: String,
    pub label: String,
}

/// 网格请外壳做的两件事：打开被引用的表，或者回到来处。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GridJump {
    Open(GridNavigation),
    Back(String),
}

/// 外键跳转的出口签名：外壳注入，网格只调用。
pub type NavigationSink = Arc<dyn Fn(GridJump, &mut App)>;

/// 一条回路：来处，以及这张表被借用之前是怎么读的（刚打开的表没有）。
pub(super) struct TrailStep {
    origin: JumpOrigin,
    keys: Vec<(String, String)>,
    before: Option<session::ReadView>,
}

/// 下一次整页读取落地后停在哪儿。
pub(super) enum Landing {
    /// 被引用的记录：第一行，停在引用键的第一列。
    Key(String),
    /// 跳走之前的当前格。
    Spot(session::ReadView),
}

/// 引用部分的（库、模式），写法与对象树一致：按库分的引擎把它当库，单文件引擎两者都没有。
fn reference_scope(engine: &str, database: &str, ref_schema: &str) -> (String, String) {
    let catalog = crate::adapters::catalog_of(crate::adapters::registry::grid_engine(engine));
    if catalog.qualifier_is_database() {
        let database = if ref_schema.is_empty() { database } else { ref_schema };
        return (database.to_owned(), String::new());
    }
    (database.to_owned(), catalog.name_qualifier("", ref_schema).to_owned())
}

impl GridPane {
    pub fn set_navigation_sink(&mut self, sink: NavigationSink) {
        self.navigation = Some(sink);
    }

    /// 点了某一格的箭头：先把当前格移过去，返回时回到的就是这里。
    pub(super) fn jump_from(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        self.session.select(row, column, false);
        let _ = self.command("grid-fk-jump", cx);
    }

    pub(super) fn reference_navigation(&self, reference: Reference) -> GridNavigation {
        let source = &self.session.target;
        let (database, schema) = reference_scope(&source.engine, &reference.database, &reference.schema);
        GridNavigation {
            connection_id: reference.connection_id,
            connection_name: source.connection_name.clone(),
            database,
            schema,
            table: reference.table,
            engine: source.engine.clone(),
            environment: source.environment.clone(),
            keys: reference.columns.into_iter().zip(reference.values).filter_map(|(column, value)| Some((column, value?))).collect(),
        }
    }

    pub(super) fn send_jump(&mut self, jump: GridJump, cx: &mut Context<Self>) {
        let Some(sink) = self.navigation.clone() else {
            self.set_error_notice(i18n::text(self.locale, "grid.fk.noShell"));
            cx.notify();
            return;
        };
        sink(jump, cx);
    }

    /// 打开表数据，但只看被引用的那条记录。
    pub fn open_reference(&mut self, target: GridTarget, limit: u64, keys: Vec<(String, String)>, origin: JumpOrigin, cx: &mut Context<Self>) {
        self.prepare_table(target, limit, cx);
        self.arrive(keys, origin, None, cx);
    }

    /// 已经打开的表被跳到：换成引用键条件重读；暂存的修改不动，原来的条件记在回路里。
    pub fn show_reference(&mut self, keys: Vec<(String, String)>, origin: JumpOrigin, cx: &mut Context<Self>) {
        if !self.settle_edit(cx) {
            self.abandon_edit();
        }
        let before = self.session.read_view();
        self.arrive(keys, origin, Some(before), cx);
    }

    fn arrive(&mut self, keys: Vec<(String, String)>, origin: JumpOrigin, before: Option<session::ReadView>, cx: &mut Context<Self>) {
        self.record_row_changed();
        self.session.restrict_to_key(&keys);
        self.landing = keys.first().map(|(column, _)| Landing::Key(column.clone()));
        self.trail.push(TrailStep { origin, keys, before });
        if self.trail.len() > TRAIL_LIMIT {
            self.trail.remove(0);
        }
        self.filters_collapsed = false;
        self.filter_input_reset();
        self.fetch_current(true, cx);
        self.sync_table(cx);
        cx.notify();
    }

    /// 整页读回来了：停在跳转要看的记录上，或者回到跳走之前的那一格。
    pub(super) fn settle_landing(&mut self, cx: &mut Context<Self>) {
        match self.landing.take() {
            Some(Landing::Key(column)) => {
                // 只有数据库确实没有返回行，才能说这条记录不在了。
                if self.session.source_len() == 0 {
                    self.set_error_notice(i18n::text(self.locale, "grid.fk.notFound"));
                    return;
                }
                let column = self.session.column_names().iter().position(|name| *name == column).unwrap_or(0);
                self.session.select(0, column, false);
            }
            Some(Landing::Spot(view)) => {
                self.session.select_spot(&view);
            }
            None => return,
        }
        self.sync_table(cx);
        self.scroll_focus_into_view(cx);
    }

    /// 最近一条回路的来处名；没有时不画返回入口。
    pub fn return_label(&self) -> Option<&str> {
        self.trail.last().map(|step| step.origin.label.as_str())
    }

    /// 来处的标签已经关了：那条回路走不通，不留着让人点。
    pub fn retain_trail(&mut self, open: impl Fn(&str) -> bool) -> bool {
        let before = self.trail.len();
        self.trail.retain(|step| open(&step.origin.tab));
        before != self.trail.len()
    }

    /// 返回来处。这张表原来开着、跳过来以后条件也没再改过时，把原来的条件、页和当前行放回去。
    pub(super) fn jump_back(&mut self, cx: &mut Context<Self>) {
        let Some(step) = self.trail.pop() else { return };
        if let Some(before) = step.before.filter(|_| self.session.restricted_to(&step.keys)) {
            self.record_row_changed();
            self.session.adopt_read_view(&before);
            self.filter_input_reset();
            self.landing = Some(Landing::Spot(before));
            self.fetch_current(true, cx);
            self.sync_table(cx);
        }
        cx.notify();
        self.send_jump(GridJump::Back(step.origin.tab), cx);
    }
}
