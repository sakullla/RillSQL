//! 文档面板认的是打开时的连接、库、集合与 _id：换到别处之后，写入仍只落在那里。

use std::sync::Arc;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, Entity, TestAppContext};
use mongodb::bson::{doc, Document};

use super::live_tests::{block, fixture_unreachable, open_mongo, open_pane, pump};
use super::*;

const LEFT: &str = "left_docs";
const RIGHT: &str = "right_docs";

/// 真实 MongoDB 上的一个临时库：两个集合有相同的 _id（1–25），字段不同。结束时整库删掉。
struct Fixture {
    services: Arc<AppServices>,
    database: String,
    dir: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Option<Self> {
        let dir = std::env::temp_dir().join(format!("rillsql-mongo-target-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        if let Err(err) = block(open_mongo(Arc::clone(&services), "target")) {
            assert!(fixture_unreachable(&err), "MongoDB 夹具没有连上：{err}");
            eprintln!("跳过：MongoDB 夹具没有连上：{err}");
            return None;
        }
        let database = format!("t9a2_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let this = Self { services, database, dir };
        this.reset();
        Some(this)
    }

    fn reset(&self) {
        let (client, _) = self.services.connections.mongo_session("target").unwrap();
        let database = self.database.clone();
        block(async move {
            for name in [LEFT, RIGHT] {
                let handle = client.database(&database).collection::<Document>(name);
                handle.delete_many(doc! {}).await.unwrap();
                handle.insert_many((1..=25).map(|id| doc! { "_id": id, "owner": name, "n": id * 10 })).await.unwrap();
            }
        });
    }

    fn all(&self, collection: &str) -> Vec<Document> {
        let (client, _) = self.services.connections.mongo_session("target").unwrap();
        let (database, collection) = (self.database.clone(), collection.to_owned());
        block(async move {
            use futures::TryStreamExt as _;
            client.database(&database).collection::<Document>(&collection).find(doc! {}).sort(doc! { "_id": 1 }).await.unwrap().try_collect().await.unwrap()
        })
    }

    /// 另一个集合一个字节都没变。
    fn assert_right_untouched(&self, what: &str) {
        let expected: Vec<Document> = (1..=25).map(|id| doc! { "_id": id, "owner": RIGHT, "n": id * 10 }).collect();
        assert_eq!(self.all(RIGHT), expected, "{what}：另一个集合的文档不变");
    }

    fn open(&self, cx: &mut TestAppContext, collection: &str) -> (AnyWindowHandle, Entity<MongoPane>) {
        cx.executor().allow_parking();
        let (window, pane) = open_pane(cx, Arc::clone(&self.services));
        let spec = format!("target|夹具|{}|{collection}", self.database);
        cx.update(|cx| pane.update(cx, |pane, cx| pane.open_spec(&spec, cx)));
        assert!(pump(cx, window, &pane, |pane| !pane.running() && !pane.documents().is_empty()), "文档没有读完");
        (window, pane)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some((client, _)) = self.services.connections.mongo_session("target") {
            let database = self.database.clone();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| block(async move { client.database(&database).drop().await.ok() })));
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) {
    let id = SharedString::from(id.to_owned());
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(id, cx);
        window.render_frame(cx);
    })
    .unwrap();
}

fn shown(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> bool {
    let id = SharedString::from(id.to_owned());
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .unwrap()
}

fn draft(cx: &mut TestAppContext, window: AnyWindowHandle, pane: &Entity<MongoPane>, text: &str) {
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_editor(text);
            cx.notify();
        })
    });
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
}

fn collection_row(cx: &mut TestAppContext, pane: &Entity<MongoPane>, name: &str) -> String {
    let index = cx.update(|cx| pane.read(cx).collections().iter().position(|row| row.name == name)).expect("集合在左栏里");
    format!("mongo-collection:{index}")
}

/// 复审复现：改 left 的 _id=1 不保存，点到 right 再保存，right 的 _id=1 被覆盖。
#[gpui_kit::test]
fn a_draft_never_lands_in_another_collection(cx: &mut TestAppContext) {
    let Some(fixture) = Fixture::new() else { return };
    let (window, pane) = fixture.open(cx, LEFT);
    click(cx, window, "mongo-edit:0");
    draft(cx, window, &pane, r#"{"_id":1,"owner":"draft"}"#);
    let right = collection_row(cx, &pane, RIGHT);
    click(cx, window, &right);
    assert!(pump(cx, window, &pane, |pane| !pane.running()));
    // 不管这时问不问，只要还能保存，就只能写回原来的集合。
    for id in ["mongo-save", "mongo-confirm"] {
        if shown(cx, window, id) {
            click(cx, window, id);
        }
    }
    assert!(pump(cx, window, &pane, |pane| !pane.running()));
    fixture.assert_right_untouched("换集合后保存");
}

const DRAFT: &str = r#"{"_id":1,"owner":"draft","kept":true}"#;

fn settle(cx: &mut TestAppContext, window: AnyWindowHandle, pane: &Entity<MongoPane>) {
    assert!(pump(cx, window, pane, |pane| !pane.running()), "没有读完");
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
}

fn act(cx: &mut TestAppContext, window: AnyWindowHandle, pane: &Entity<MongoPane>, command: &str) {
    cx.update(|cx| pane.update(cx, |pane, cx| pane.command(command, cx)));
    cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
}

/// 离开未保存文档的每一种动作 × 三种选择：先问，选了什么就是什么，另一个集合始终不变。
#[gpui_kit::test]
fn every_way_out_of_an_unsaved_document_asks_first(cx: &mut TestAppContext) {
    let Some(fixture) = Fixture::new() else { return };
    // (动作, 事先要到的位置)
    let ways = [
        ("collection", ""),
        ("database", ""),
        ("mongo-view:1", ""),
        ("mongo-cell:1:owner", ""),
        ("mongo-edit:1", ""),
        ("mongo-insert", ""),
        ("mongo-filter", ""),
        ("mongo-clear-filter", "filtered"),
        ("mongo-next", ""),
        ("mongo-prev", "second"),
        ("mongo-view-tree", ""),
        ("mongo-view-table", "tree"),
        ("mongo-editor-close", ""),
    ];
    for (way, from) in ways {
        for choice in ["escape", "mongo-leave-stay", "mongo-leave-discard", "mongo-leave-save"] {
            let cx = &mut cx.new_app();
            let what = format!("{way} / {choice}");
            fixture.reset();
            let (window, pane) = fixture.open(cx, LEFT);
            act(cx, window, &pane, "mongo-edit:0");
            draft(cx, window, &pane, DRAFT);
            // 草稿的目标不随列表走：先编辑，再把列表摆到要测的位置。
            cx.update(|cx| {
                pane.update(cx, |pane, cx| {
                    match from {
                        "filtered" => {
                            pane.applied_filter = r#"{"n":{"$gt":0}}"#.into();
                            pane.filter_input = pane.applied_filter.clone();
                        }
                        "second" => pane.skip = 20,
                        "tree" => pane.doc_tree = true,
                        _ => return,
                    }
                    pane.load_page(AfterFind::Stay, cx);
                })
            });
            settle(cx, window, &pane);
            if way == "mongo-filter" {
                cx.update(|cx| pane.update(cx, |pane, _| pane.set_filter(r#"{"n":{"$gte":20}}"#)));
            }
            let command = match way {
                "collection" => collection_row(cx, &pane, RIGHT),
                "database" => cx.update(|cx| pane.read(cx).databases().iter().position(|row| row.name == "rillsql").map(|index| format!("mongo-database:{index}"))).expect("夹具自带的库"),
                way => way.to_owned(),
            };
            act(cx, window, &pane, &command);
            cx.update(|cx| {
                let pane = pane.read(cx);
                assert!(pane.leaving() && pane.editor_open(), "{what}：先问");
                assert_eq!((pane.collection(), pane.editor_text()), (LEFT, DRAFT), "{what}：问的时候什么都没变");
            });
            assert!(cx.update_window(window, |_, window, _| window.find("mongo-leave").focused() == Some(true)).unwrap(), "{what}：键盘在弹窗里");
            if choice == "escape" {
                cx.update_window(window, |_, window, cx| window.press("escape", cx)).unwrap();
            } else {
                click(cx, window, choice);
            }
            let mut left: Vec<Document> = (1..=25).map(|id| doc! { "_id": id, "owner": LEFT, "n": id * 10 }).collect();
            match choice {
                "mongo-leave-save" => {
                    let prompt = cx.update(|cx| pane.read(cx).confirm_prompt());
                    assert!(prompt.contains(&format!("{}.{LEFT} (_id=1)", fixture.database)), "{what}：确认里写着原来的目标：{prompt}");
                    click(cx, window, "mongo-confirm");
                    assert!(pump(cx, window, &pane, |pane| !pane.running() && !pane.writing() && pane.after_load.is_none()), "{what}");
                    left[0] = doc! { "_id": 1, "owner": "draft", "kept": true };
                }
                "mongo-leave-discard" => settle(cx, window, &pane),
                _ => {
                    cx.update(|cx| {
                        let pane = pane.read(cx);
                        assert!(!pane.awaiting_choice() && pane.editor_open(), "{what}：留下");
                        assert_eq!((pane.collection(), pane.editor_text()), (LEFT, DRAFT), "{what}：草稿还在");
                    });
                    assert_eq!(fixture.all(LEFT), left, "{what}");
                    fixture.assert_right_untouched(&what);
                    continue;
                }
            }
            assert_eq!(fixture.all(LEFT), left, "{what}：原集合");
            fixture.assert_right_untouched(&what);
            // 选完之后，原来要做的事做到了，旧草稿不在新的内容里。
            cx.update(|cx| {
                let pane = pane.read(cx);
                assert!(!pane.awaiting_choice() && pane.error().is_empty(), "{what}：{}", pane.status_line());
                assert!(!pane.editor_text().contains("draft"), "{what}：草稿不带走");
                match way {
                    "collection" => assert_eq!((pane.collection(), pane.editor_open(), pane.view_open()), (RIGHT, false, false), "{what}"),
                    "database" => assert_eq!((pane.database(), pane.collection()), ("rillsql", ""), "{what}"),
                    "mongo-view:1" | "mongo-cell:1:owner" => assert!(pane.view_open() && !pane.editor_open() && pane.viewed.as_ref().unwrap().id_json == "2", "{what}"),
                    "mongo-edit:1" => assert!(pane.editor_open() && pane.editor_text().contains("\"_id\": 2") && pane.panel.as_ref().unwrap().id_json == "2", "{what}：{}", pane.editor_text()),
                    "mongo-insert" => assert!(pane.editor_open() && pane.panel.as_ref().unwrap().id_json.is_empty(), "{what}"),
                    "mongo-filter" => assert_eq!(pane.applied_filter(), r#"{"n":{"$gte":20}}"#, "{what}"),
                    "mongo-clear-filter" => assert_eq!(pane.applied_filter(), "", "{what}"),
                    "mongo-next" => assert_eq!(pane.skip(), 20, "{what}"),
                    "mongo-prev" => assert_eq!(pane.skip(), 0, "{what}"),
                    "mongo-view-tree" => assert!(pane.doc_tree, "{what}"),
                    "mongo-view-table" => assert!(!pane.doc_tree, "{what}"),
                    _ => assert!(!pane.editor_open(), "{what}"),
                }
            });
        }
    }
}

#[gpui_kit::test]
fn keyboard_navigation_keeps_documents_clear_of_row_actions(cx: &mut TestAppContext) {
    use gpui_kit::{Bounds, WindowBounds, WindowOptions, size};
    let dir = std::env::temp_dir().join(format!("rillsql-doc-grid-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
    cx.update(gpui_kit::init);
    let (window, pane) = cx.update(|cx| {
        let bounds = Bounds { origin: Default::default(), size: size(px(710.), px(540.)) };
        gpui_kit::open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, cx, |_, cx| {
            cx.new(|_| {
                let mut pane = MongoPane::new(services);
                let rows = (1..=20).map(|id| MongoDoc {
                    id_json: id.to_string(),
                    json: serde_json::json!({"_id":id, "a":"", "b":false, "c":null, "d":[1], "e":{}, "f":10}).to_string(),
                }).collect();
                pane.plant_documents("shop", "orders", rows);
                pane.skip = PAGE_LIMIT;
                pane.total = 40;
                pane
            })
        }).unwrap()
    });
    cx.update_window(window, |_, window, cx| {
        for _ in 0..4 {
            window.render_frame(cx);
        }
        assert!(window.find("mongo-view:0").label().unwrap().ends_with(" 21"));
        let focus = pane.read(cx).cell_focus.clone().unwrap();
        window.focus(&focus, cx);
        for key in ["end", "home", "right", "right", "right", "right", "right", "right", "left"] {
            window.press(key, cx);
            window.render_frame(cx);
            window.render_frame(cx);
            let (row, col) = pane.read(cx).focused_cell().expect("focused cell");
            let column = &pane.read(cx).columns[col];
            let cell = window.find(SharedString::from(format!("mongo-cell:{row}:{column}"))).bounds();
            let heading = window.find(SharedString::from(format!("mongo-column:{column}"))).bounds();
            assert!((f32::from(heading.left() - cell.left())).abs() <= 1.);
            let docs = window.find("mongo-docs-scroll").bounds();
            let actions = window.find("mongo-view:0").bounds();
            assert!(cell.left() >= docs.left() && cell.right() <= actions.left(), "{key} {column} {cell:?} {docs:?} {actions:?}");
        }
    }).unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn document_grid_distinguishes_json_literals_from_strings_without_changing_copy_text() {
    assert_eq!(doc_cell_display(None), "—");
    for literal in ["null", "true", "false"] {
        let value = serde_json::from_str(literal).unwrap();
        let string = serde_json::json!(literal);
        assert_eq!(doc_cell_display(Some(&value)), literal);
        assert_eq!(doc_cell_display(Some(&string)), string.to_string());
        assert_eq!(cell_text_value(Some(&string)), literal);
    }
    let empty = serde_json::json!("");
    assert_eq!(doc_cell_display(Some(&empty)), empty.to_string());
    assert_eq!(cell_text_value(Some(&empty)), "");
}
