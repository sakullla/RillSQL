//! 确认层开着时它独占操作：分屏命令、切换标签、点另一侧、拖标签都不生效，先处理完再走。

use super::query_workspace::press;
use super::split::{card, connection, workbench, Cx, Page, Two};
use super::*;
use crate::app::shell::split::PaneSide;
use crate::app::shell::transaction::GuardCause;
use crate::transaction::TransactionState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layer {
    /// 关闭有未提交修改的标签。
    Close,
    /// 退出前还有未结束的事务。
    Guard,
    /// 查询的风险确认。
    Risk,
    /// 表数据的提交预览。
    TablePreview,
    /// 查询结果的提交预览。
    ResultPreview,
    /// 结构页的变更预览。
    StructurePreview,
    /// 导入导出面板。
    Exchange,
}

const LAYERS: [Layer; 7] = [Layer::Close, Layer::Guard, Layer::Risk, Layer::TablePreview, Layer::ResultPreview, Layer::StructurePreview, Layer::Exchange];

impl Layer {
    /// 只盖住自己那一侧，其余地方仍点得到。
    fn inside_its_side(self) -> bool {
        matches!(self, Layer::Risk | Layer::TablePreview | Layer::ResultPreview)
    }
}

/// 另一侧那个查询标签的来源文件。
const REPORT: &str = "/shared/report.sql";

struct Staged {
    two: Two,
    layer: Layer,
    side: PaneSide,
    /// 弹层所在的标签、同侧的另一个标签、另一侧正在显示的标签。
    holder: String,
    beside: String,
    across: String,
}

impl Staged {
    /// 每侧两个标签，弹层开在 `side` 的当前标签上。
    fn new(cx: &mut Cx, layer: Layer, side: PaneSide) -> Self {
        let two = workbench(cx, 1360.);
        let origin = connection(side, false);
        let foreign = connection(side.other(), false);
        let kind = if matches!(layer, Layer::Risk | Layer::ResultPreview) { Page::Query } else { Page::Table };
        let mut tabs = Vec::new();
        for at in PaneSide::BOTH {
            if at == side {
                tabs.push(two.open(cx, Page::Query, origin, "note"));
                if layer == Layer::StructurePreview {
                    two.perform(cx, &format!("open-structure-for:{origin}|{origin}|main||item|sqlite|dev"));
                    two.wait(cx, "结构没有读完", |view, cx| !view.structure().read(cx).session.kept_columns.is_empty());
                    tabs.push(two.active(cx).unwrap());
                } else {
                    tabs.push(two.open(cx, kind, origin, "item"));
                }
            } else {
                tabs.push(two.open(cx, Page::Query, foreign, "note"));
                tabs.push(two.open(cx, Page::Table, foreign, "item"));
            }
        }
        for id in &tabs[2..] {
            two.act(cx, |view, cx| assert!(view.move_tab(id, cx)));
            two.frames(cx);
        }
        let at = side.index() * 2;
        let (beside, holder) = (tabs[at].clone(), tabs[at + 1].clone());
        let across = tabs[side.other().index() * 2 + 1].clone();
        // 另一侧再放一个概览和一个由文件打开的查询：各种打开方式都能指到已经在那边的标签。
        two.click_in(cx, side.other(), &format!("tab-{across}"));
        two.act(cx, |view, _| {
            // 环境与已开标签的规格一致，和真实的连接清单一样。
            view.model.connections.rows = ["west", "east"]
                .map(|name| {
                    let mut row = record_for(name, name, Engine::Sqlite);
                    row.saved.env = "dev".into();
                    row
                })
                .into();
            view.model.connections.loaded = true;
            assert!(view.model.overview_click_connection(foreign, true));
            let note = tabs[side.other().index() * 2].clone();
            view.model.tabs.iter_mut().find(|tab| tab.id == note).unwrap().path = Some(REPORT.to_owned());
        });
        two.frames(cx);
        assert_eq!(two.side(cx), side.other());
        two.click_in(cx, side.other(), &format!("tab-{across}"));
        two.click_in(cx, side, &format!("tab-{holder}"));
        let this = Self { two, layer, side, holder, beside, across };
        this.raise(cx);
        assert!(this.open(cx), "{layer:?}: 前提：弹层开着");
        this
    }

    fn stage(&self, cx: &mut Cx) {
        self.two.pane(cx, &self.holder).update(cx, |pane, cx| {
            pane.choose_cell(0, 1);
            assert!(pane.stage_cell(0, 1, "还没提交"));
            cx.notify();
        });
        self.two.frames(cx);
    }

    fn raise(&self, cx: &mut Cx) {
        let (two, side) = (&self.two, self.side);
        match self.layer {
            Layer::Close => {
                self.stage(cx);
                two.perform(cx, "close-tab");
            }
            Layer::Guard => {
                two.perform(cx, "tx-begin");
                two.wait(cx, "事务没有开始", |view, _| !view.transaction_busy() && view.services.connections.transaction_snapshot(connection(side, false)).is_some_and(|snapshot| snapshot.state == TransactionState::Active));
                assert!(!two.act(cx, |view, cx| view.allow_close(cx)));
                two.frames(cx);
            }
            Layer::Risk => {
                two.act(cx, |view, cx| {
                    view.model.tabs.iter_mut().find(|tab| tab.id == self.holder).unwrap().draft = "DELETE FROM item".to_owned();
                    view.settle(cx);
                });
                two.frames(cx);
                two.click_in(cx, side, "context-act-run");
            }
            Layer::TablePreview => {
                self.stage(cx);
                two.perform(cx, "commit");
            }
            Layer::ResultPreview => {
                two.click_in(cx, side, "context-act-run");
                two.wait(cx, "没有结果", |view, cx| !view.query().read(cx).busy() && !view.query().read(cx).cell(0, 1, cx).is_empty());
                two.click_in(cx, side, "grid-unlock");
                two.wait(cx, "没有解锁", |view, cx| view.query().read(cx).grid_writable(cx));
                assert!(two.act(cx, |view, cx| view.query().update(cx, |pane, cx| pane.stage_active_result_cell_for_test(0, 1, "还没提交", cx))));
                two.act(cx, |view, cx| view.settle(cx));
                two.perform(cx, "commit");
            }
            Layer::StructurePreview => {
                let pane = two.act(cx, |view, _| view.structure());
                pane.update(cx, |pane, cx| {
                    pane.session.kept_columns[1].name = "renamed".into();
                    pane.preview(cx);
                });
                two.wait(cx, "没有预览", |_, cx| pane.read(cx).preview_open());
            }
            Layer::Exchange => two.perform(cx, "open-exchange"),
        }
        // 有的弹层要等后台分析完语句或算完计划才出现：等它真的开了，不按时间猜。
        two.wait(cx, "弹层没有打开", |view, cx| self.shown(view, cx));
    }

    fn open(&self, cx: &mut Cx) -> bool {
        self.two.act(cx, |view, cx| self.shown(view, cx))
    }

    fn shown(&self, view: &super::super::view::Workbench, cx: &gpui_kit::App) -> bool {
        let side = self.side;
        match self.layer {
            Layer::Close => view.model.close_prompt.is_some(),
            Layer::Guard => view.model.transaction_guard.as_ref().is_some_and(|guard| guard.cause == GuardCause::Quit),
            Layer::Risk => view.host_at(side).query.read(cx).awaiting_risk_confirmation(),
            Layer::TablePreview => view.table_panes_for(&self.holder).is_some_and(|pane| pane.read(cx).preview_open()),
            Layer::ResultPreview => view.host_at(side).query.read(cx).awaiting_commit_confirmation(cx),
            Layer::StructurePreview => view.host_at(side).structure.read(cx).preview_open(),
            Layer::Exchange => view.model.exchange_open,
        }
    }

    fn dismiss(&self, cx: &mut Cx) {
        let two = &self.two;
        match self.layer {
            Layer::Close => two.perform(cx, "close-stay"),
            Layer::Guard => two.perform(cx, "tx-guard-cancel"),
            Layer::Risk => two.click_in(cx, self.side, "query-act-cancel-risks"),
            Layer::TablePreview | Layer::ResultPreview => two.click_in(cx, self.side, "grid-preview-cancel"),
            Layer::StructurePreview => two.act(cx, |view, cx| view.structure().update(cx, |pane, cx| {
                pane.session.cancel();
                cx.notify();
            })),
            Layer::Exchange => two.perform(cx, "open-exchange"),
        }
        two.frames(cx);
        assert!(!self.open(cx), "{:?}: 弹层关掉了", self.layer);
    }

    /// 导出面板开着时的来源标签。
    fn source(&self, cx: &mut Cx) -> Option<Option<String>> {
        self.two.act(cx, |view, cx| view.model.exchange_open.then(|| view.exchange.read(cx).source().item.clone()))
    }

    /// 当前侧、两侧各自显示的标签、每个标签的归属与先后。
    fn arrangement(&self, cx: &mut Cx) -> String {
        self.two.act(cx, |view, _| {
            let tabs: Vec<_> = view.model.tabs.iter().map(|tab| (tab.id.clone(), tab.side)).collect();
            let shown = PaneSide::BOTH.map(|side| view.model.active_on(side).map(|tab| tab.id.clone()));
            format!("{:?} {shown:?} {tabs:?}", view.model.side())
        })
    }

    fn foreign(&self) -> &'static str {
        connection(self.side.other(), false)
    }

    /// 侧栏搜索已经有一条结果，指向另一侧打开着的表（或它的一列）。
    fn plant_hit(&self, cx: &mut Cx, column: Option<&str>) {
        use crate::catalog::model::ObjectKind;
        use crate::catalog::search::{CatalogHit, ConnectionSearchPart, EngineSearchResult};
        let foreign = self.foreign();
        let (database, name) = ("main".to_owned(), "item".to_owned());
        let hit = match column {
            Some(column) => CatalogHit::Column { database, schema: String::new(), object: name, object_kind: ObjectKind::Table, column: column.to_owned(), data_type: "TEXT".into() },
            None => CatalogHit::Object { database, schema: String::new(), name, kind: ObjectKind::Table, signature: String::new(), relation: String::new() },
        };
        self.two.act(cx, |view, _| {
            view.model.begin_object_search(crate::app::shell::search::SearchSlotKind::Sidebar, "item".into());
            let dispatch = view.model.take_object_search_dispatch().expect("搜索已派发");
            let result = EngineSearchResult { hits: vec![hit], truncated: Vec::new(), failures: Vec::new(), databases: vec!["main".into()], kinds: vec![ObjectKind::Table], unsearched: Vec::new() };
            assert!(view.model.apply_object_search_part(dispatch.generation, ConnectionSearchPart::searched(foreign, foreign, Engine::Sqlite, result)));
        });
    }

    /// 点画面上的一个位置，不管它此刻有没有被遮住：和真的鼠标一样。
    fn press_at(&self, cx: &mut Cx, side: PaneSide, id: &str) {
        let id = gpui_kit::SharedString::from(id.to_owned());
        cx.update_window(self.two.window, |_, window, cx| {
            window.render_frame(cx);
            window.within(card(side)).click(id, cx);
        })
        .unwrap();
        self.two.frames(cx);
    }

    fn drag(&self, cx: &mut Cx, from: &str, to: &str) {
        let [from, to] = [from, to].map(|id| gpui_kit::SharedString::from(format!("tab-{id}")));
        cx.update_window(self.two.window, |_, window, cx| window.drag_to(from, to, cx)).unwrap();
        self.two.frames(cx);
    }
}

type Attempt = (&'static str, fn(&mut Cx, &Staged));

/// 用户离开当前侧的每一条路。
const ATTEMPTS: [Attempt; 18] = [
    ("Shift+F6", |cx, at| {
        press(cx, at.two.window, "shift-f6");
        at.two.frames(cx);
    }),
    ("命令：切到另一侧", |cx, at| at.two.perform(cx, "split-focus-other")),
    ("Mod+\\", |cx, at| {
        press(cx, at.two.window, "secondary-\\");
        at.two.frames(cx);
    }),
    ("命令：移到另一侧", |cx, at| at.two.perform(cx, "split-move-tab")),
    ("点另一侧的标签", |cx, at| at.press_at(cx, at.side.other(), &format!("tab-{}", at.across))),
    ("点另一侧的按钮", |cx, at| at.press_at(cx, at.side.other(), "context-act-refresh")),
    ("标签列表里选", |cx, at| {
        at.two.act(cx, |view, cx| view.pick_tab(&at.across, cx));
        at.two.frames(cx);
    }),
    ("把弹层所在的标签拖过去", |cx, at| at.drag(cx, &at.holder, &at.across)),
    ("把另一侧的标签拖过来", |cx, at| at.drag(cx, &at.across, &at.beside)),
    ("按对象打开", |cx, at| at.two.perform(cx, &format!("open-table:{0}|{0}|main||item|sqlite|dev", at.foreign()))),
    ("最近对象", |cx, at| {
        let foreign = at.foreign();
        let key = at.two.act(cx, |view, _| {
            let target = view.model.shortcuts.recent.iter().find(|target| target.connection_id == foreign && target.name == "item");
            crate::app::shell::shortcuts::shortcut_key(target.expect("另一侧的表在最近对象里"))
        });
        at.two.perform(cx, &format!("shortcut-open:{key}"));
        at.two.wait(cx, "最近对象没有核对完", |view, _| !view.model.shortcut_busy(&key));
    }),
    ("对象树", |cx, at| {
        let foreign = at.foreign();
        let node = |view: &super::super::view::Workbench| view.model.nav.nodes().find(|node| node.connection_id == foreign && node.name == "item" && node.object().is_some()).map(|node| node.id.clone());
        at.two.act(cx, |view, cx| {
            use crate::catalog::hierarchy::{connection_node_id, database_node_id, group_node_id};
            for id in [connection_node_id(foreign), database_node_id(foreign, "main"), group_node_id(foreign, "main", "", crate::catalog::model::ObjectKind::Table)] {
                view.model.nav.expand(&id);
            }
            view.settle(cx);
        });
        at.two.wait(cx, "对象树没有读到表", |view, _| node(view).is_some());
        let id = at.two.act(cx, |view, _| node(view)).unwrap();
        at.two.perform(cx, &format!("nav-open-data:{id}"));
    }),
    ("对象搜索", |cx, at| {
        at.plant_hit(cx, None);
        at.two.perform(cx, "object-search-open:s:0");
    }),
    ("对象搜索的列", |cx, at| {
        at.plant_hit(cx, Some("label"));
        at.two.perform(cx, "object-search-open:s:0");
        assert!(at.two.act(cx, |view, _| view.model.pending_column_focus.is_none()), "没打开就不留下待定位的列");
    }),
    ("概览：点连接", |cx, at| {
        let foreign = at.foreign();
        at.two.act(cx, |view, cx| {
            view.model.overview_click_connection(foreign, false);
            view.settle(cx);
        });
        at.two.frames(cx);
    }),
    ("打开已经在另一侧的文件", |cx, at| {
        at.two.act(cx, |view, cx| {
            let draft = |view: &super::super::view::Workbench| view.model.tabs.iter().find(|tab| tab.path.as_deref() == Some(REPORT)).unwrap().draft.clone();
            let before = draft(view);
            view.model.open_sql_file(std::path::Path::new(REPORT), "SELECT 'from disk'".to_owned());
            assert_eq!(draft(view), before, "没换过去就不改那边的草稿");
            view.settle(cx);
        });
        at.two.frames(cx);
    }),
    ("外键跳转返回", |cx, at| {
        let (from, to) = (at.holder.clone(), at.across.clone());
        at.two.act(cx, |view, cx| view.follow_jump(crate::app::shell::view::JumpSource::Tab(from), crate::app::views::grid::GridJump::Back(to), cx));
        at.two.frames(cx);
    }),
    ("关系图里打开", |cx, at| {
        let foreign = at.foreign().to_owned();
        at.two.act(cx, |view, cx| {
            view.model.open_item(super::super::model::WorkItemKind::Table, format!("{foreign}|{foreign}|main||item|sqlite|dev"));
            view.settle(cx);
        });
        at.two.frames(cx);
    }),
];

#[gpui_kit::test]
fn an_open_layer_keeps_the_side(cx: &mut gpui_kit::TestAppContext) {
    let mut escaped = Vec::new();
    for layer in LAYERS {
        for side in PaneSide::BOTH {
            let mut held: Option<(gpui_kit::TestAppContext, Staged)> = None;
            for (name, attempt) in ATTEMPTS {
                // 没有被绕过时画面原样，接着用；绕过了就重新搭一份，各条路互不影响。
                let (mut app, staged) = held.take().unwrap_or_else(|| {
                    let mut app = cx.new_app();
                    let staged = Staged::new(&mut app, layer, side);
                    (app, staged)
                });
                let cx = &mut app;
                let before = staged.arrangement(cx);
                let source = staged.source(cx);
                staged.two.act(cx, |view, _| view.model.notice_key = None);
                attempt(cx, &staged);
                let after = staged.arrangement(cx);
                let open = staged.open(cx);
                // 盖住整个窗口的弹层：点它外面等于取消，那一下到此为止，不会同时点到下面的标签。
                let cancelled = !open && !layer.inside_its_side() && (name.starts_with("点") || name.starts_with("把"));
                if after == before && cancelled {
                    staged.two.done(cx);
                    continue;
                }
                if after != before || !open || staged.source(cx) != source {
                    escaped.push(format!("{layer:?} {side:?} {name}: 弹层还开着={open}\n  前 {before}\n  后 {after}"));
                    staged.two.done(cx);
                    continue;
                }
                if layer.inside_its_side() && staged.two.act(cx, |view, _| view.model.notice_key) != Some("shell.split.layerOpen") {
                    escaped.push(format!("{layer:?} {side:?} {name}: 没有说明原因"));
                }
                held = Some((app, staged));
            }
            if let Some((mut app, staged)) = held {
                staged.two.done(&mut app);
            }
        }
    }
    assert!(escaped.is_empty(), "{} 处绕过了弹层：\n{}", escaped.len(), escaped.join("\n"));
}

/// 处理完弹层以后一切照常。
#[gpui_kit::test]
fn dismissing_the_layer_gives_the_moves_back(cx: &mut gpui_kit::TestAppContext) {
    for layer in LAYERS {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let staged = Staged::new(cx, layer, side);
            staged.dismiss(cx);
            staged.two.perform(cx, "split-focus-other");
            assert_eq!(staged.two.side(cx), side.other(), "{layer:?} {side:?}: 切到另一侧");
            staged.two.focus(cx, side);
            staged.two.perform(cx, "next-tab");
            assert_eq!(staged.two.active(cx).as_deref(), Some(staged.beside.as_str()), "{layer:?} {side:?}: 换标签");
            if layer != Layer::StructurePreview {
                staged.two.click_in(cx, side, &format!("tab-{}", staged.holder));
                staged.two.perform(cx, "split-move-tab");
                assert_eq!(staged.two.act(cx, |view, _| view.model.side_of(&staged.holder)), Some(side.other()), "{layer:?} {side:?}: 移到另一侧");
            }
            staged.two.done(cx);
        }
    }
}

/// 弹层在另一侧冒出来（等连接的执行这时才轮到）：用户走得过去处理，到了那边就要先处理完。
#[gpui_kit::test]
fn a_layer_on_the_other_side_can_be_reached(cx: &mut gpui_kit::TestAppContext) {
    let two = workbench(cx, 1360.);
    let (_, right) = two.split(cx, Page::Table, Page::Query, false, PaneSide::Left);
    two.act(cx, |view, cx| {
        view.model.tabs.iter_mut().find(|tab| tab.id == right).unwrap().draft = "DELETE FROM item".to_owned();
        view.settle(cx);
    });
    // 编辑器要画过一帧才换成新草稿。
    two.frames(cx);
    two.act(cx, |view, cx| {
        view.at_side(PaneSide::Right, |view| view.perform_command("run-script", cx));
        view.settle(cx);
    });
    two.frames(cx);
    let waiting = |cx: &mut Cx| two.act(cx, |view, cx| view.host_at(PaneSide::Right).query.read(cx).awaiting_risk_confirmation());
    two.wait(cx, "前提：右侧在等确认", |view, cx| view.host_at(PaneSide::Right).query.read(cx).awaiting_risk_confirmation());
    assert_eq!(two.side(cx), PaneSide::Left);
    // 搬动会牵动等着确认的那一侧，先不许。
    two.perform(cx, "split-move-tab");
    assert!(two.act(cx, |view, _| view.model.split_on()), "没有搬走");
    two.focus(cx, PaneSide::Right);
    two.perform(cx, "split-focus-other");
    assert_eq!(two.side(cx), PaneSide::Right, "到了右侧要先处理确认");
    two.click_in(cx, PaneSide::Right, "query-act-cancel-risks");
    assert!(!waiting(cx));
    two.focus(cx, PaneSide::Left);
    assert_eq!(two.label("east", "item", 1), "east-item-1", "没有执行");
    two.done(cx);
}

/// 导出面板的来源在打开时就定下来：不管当前侧之后怎么变，导出的还是打开时那一侧。
#[gpui_kit::test]
fn the_exchange_source_is_fixed_when_the_panel_opens(cx: &mut gpui_kit::TestAppContext) {
    for (left, right) in [(Page::Table, Page::Table), (Page::Query, Page::Table), (Page::Query, Page::Query)] {
        for side in PaneSide::BOTH {
            let cx = &mut cx.new_app();
            let what = format!("{left:?}+{right:?} {side:?}");
            let two = workbench(cx, 1360.);
            two.split(cx, left, right, false, side);
            for at in PaneSide::BOTH {
                if (if at == PaneSide::Left { left } else { right }) == Page::Query {
                    two.click_in(cx, at, "context-act-run");
                    two.wait(cx, &what, |view, cx| !view.host_at(at).query.read(cx).busy() && !view.host_at(at).query.read(cx).cell(0, 1, cx).is_empty());
                }
            }
            two.focus(cx, side);
            two.perform(cx, "open-exchange");
            let source = |cx: &mut Cx| {
                cx.update(|cx| {
                    let source = two.view.read(cx).exchange.read(cx).source();
                    (source.item.clone(), source.context.clone(), source.rows.clone())
                })
            };
            let before = source(cx);
            assert_eq!(before.2.first().and_then(|row| row[1].clone()), Some(format!("{}-item-1", connection(side, false))), "{what}");
            // 后台的回执也可能换掉当前侧：直接改模型，不经过用户的入口。
            two.act(cx, |view, cx| {
                assert!(view.model.focus_side(side.other()));
                view.settle(cx);
                view.perform("exchange-format:json", cx);
            });
            two.frames(cx);
            assert_eq!(source(cx), before, "{what}: 来源没有换");
            two.perform(cx, "open-exchange");
            two.focus(cx, side.other());
            two.perform(cx, "open-exchange");
            assert_ne!(source(cx).0, before.0, "{what}: 重新打开时按当时的一侧");
            two.done(cx);
        }
    }
}

/// 同一侧里换标签不受确认影响：确认留在原来的标签上，标签上写着“等待执行确认”，回来还能处理。
/// 单栏、分屏的一侧、窗口太窄合并成一栏时都一样。
#[gpui_kit::test]
fn switching_tabs_inside_a_side_leaves_the_confirmation_on_its_tab(cx: &mut gpui_kit::TestAppContext) {
    type Go = fn(&mut Cx, &Two, PaneSide, &str);
    let ways: [(&str, Go); 4] = [
        ("点标签", |cx, two, side, id| {
            if two.act(cx, |view, _| view.model.split_shown()) {
                two.click_in(cx, side, &format!("tab-{id}"));
            } else {
                let id = gpui_kit::SharedString::from(format!("tab-{id}"));
                cx.update_window(two.window, |_, window, cx| window.click(id, cx)).unwrap();
                two.frames(cx);
            }
        }),
        ("标签列表", |cx, two, _, id| {
            two.act(cx, |view, cx| view.pick_tab(id, cx));
            two.frames(cx);
        }),
        ("上一个标签", |cx, two, _, _| two.perform(cx, "prev-tab")),
        ("Alt+序号", |cx, two, _, id| {
            let index = two.act(cx, |view, _| view.model.tabs.iter().filter(|tab| view.model.in_strip(tab)).position(|tab| tab.id == id)).unwrap();
            two.perform(cx, &format!("select-tab-{}", index + 1));
        }),
    ];
    for layout in ["单栏", "分屏", "合并"] {
        for (name, go) in ways {
            let cx = &mut cx.new_app();
            let what = format!("{layout} {name}");
            let two = workbench(cx, if layout == "合并" { 760. } else { 1360. });
            let beside = two.open(cx, Page::Query, "west", "note");
            let holder = two.open(cx, Page::Query, "west", "item");
            if layout != "单栏" {
                let other = two.open(cx, Page::Table, "east", "item");
                two.act(cx, |view, cx| assert!(view.move_tab(&other, cx)));
                two.frames(cx);
                two.act(cx, |view, cx| view.pick_tab(&holder, cx));
                two.frames(cx);
                assert_eq!(two.act(cx, |view, _| view.model.split_shown()), layout == "分屏", "{what}");
            }
            two.act(cx, |view, cx| {
                view.model.tabs.iter_mut().find(|tab| tab.id == holder).unwrap().draft = "DELETE FROM item".to_owned();
                view.settle(cx);
            });
            two.frames(cx);
            two.perform(cx, "run-script");
            two.wait(cx, "没有等确认", |view, cx| view.query().read(cx).awaiting_risk_confirmation());
            let side = two.side(cx);
            two.act(cx, |view, _| view.model.notice_key = None);
            go(cx, &two, side, &beside);
            assert_eq!(two.active(cx).as_deref(), Some(beside.as_str()), "{what}: 换过去了");
            assert_eq!(two.act(cx, |view, _| view.model.notice_key), None, "{what}: 没有拦截说明");
            assert!(two.act(cx, |view, cx| !view.query().read(cx).awaiting_risk_confirmation()), "{what}: 确认不跟到别的标签");
            assert!(
                two.act(cx, |view, cx| {
                    let tab = view.model.tabs.iter().find(|tab| tab.id == holder).unwrap().clone();
                    view.tab_awaits_risk(&tab, cx)
                }),
                "{what}: 标签上写着等待执行确认"
            );
            two.act(cx, |view, cx| view.pick_tab(&holder, cx));
            two.frames(cx);
            assert!(two.act(cx, |view, cx| view.query().read(cx).awaiting_risk_confirmation()), "{what}: 回来还在等确认");
            assert_eq!(two.label("west", "item", 1), "west-item-1", "{what}: 没有执行");
            two.done(cx);
        }
    }
}

/// 管理页已经确认、正在执行时不算“确认未处理”：另一侧和别的标签都去得了，回来能看到结果。
#[gpui_kit::test]
fn a_running_admin_action_does_not_hold_the_side(cx: &mut gpui_kit::TestAppContext) {
    use crate::app::views::admin::AdminOp;
    let two = workbench(cx, 1360.);
    let query = two.open(cx, Page::Query, "west", "note");
    two.act(cx, |view, cx| {
        view.model.open_item(super::super::model::WorkItemKind::Admin, "east|east|main||main|sqlite|dev".into());
        view.settle(cx);
    });
    two.wait(cx, "清单没有读完", |view, cx| view.admin().read(cx).session.inventory.connected);
    two.perform(cx, "split-move-tab");
    assert_eq!(two.side(cx), PaneSide::Right);
    let admin = two.act(cx, |view, _| view.admin());
    admin.update(cx, |pane, cx| {
        pane.session.operation = AdminOp::Vacuum;
        pane.preview(cx);
    });
    two.frames(cx);
    two.wait(cx, "没有预览", |_, cx| admin.read(cx).session.preview_open());
    two.perform(cx, "split-focus-other");
    assert_eq!(two.side(cx), PaneSide::Right, "预览等确认时不换侧");
    // 确认与换侧在同一次更新里：执行的回执要等这次更新结束才送得进来，此刻一定还在执行。
    two.act(cx, |view, cx| {
        admin.update(cx, |pane, cx| pane.confirm(cx));
        assert!(admin.read(cx).executing(), "前提：正在执行");
        view.perform("split-focus-other", cx);
        assert!(admin.read(cx).executing());
        assert_eq!(view.model.active_tab.as_deref(), Some(query.as_str()), "执行中可以去另一侧");
    });
    two.wait(cx, "没有执行完", |_, cx| !admin.read(cx).executing());
    assert!(admin.update(cx, |pane, _| pane.session.receipt().is_some() && !pane.session.preview_open()), "结果落在原来的页面，成功后收起预览");
    two.done(cx);
}
