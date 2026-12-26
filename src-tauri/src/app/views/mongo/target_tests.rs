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

/// 新增、覆盖保存成功后，键盘回到文档表，光标停在那条文档上。
#[gpui_kit::test]
fn saving_returns_the_keyboard_to_that_document(cx: &mut TestAppContext) {
    let Some(fixture) = Fixture::new() else { return };
    let (window, pane) = fixture.open(cx, LEFT);
    for (open, text, id) in [
        ("mongo-edit:2", r#"{"_id":3,"owner":"saved"}"#, "3"),
        // 排在第二页：要翻过去才看得到。
        ("mongo-insert", r#"{"_id":24.5,"owner":"new"}"#, "24.5"),
    ] {
        // 行尾图标只在当前行显示：按命令打开，与点图标同一条路。
        cx.update(|cx| pane.update(cx, |pane, cx| pane.command(open, cx)));
        draft(cx, window, &pane, text);
        click(cx, window, "mongo-save");
        click(cx, window, "mongo-confirm");
        assert!(pump(cx, window, &pane, |pane| !pane.running() && !pane.editor_open()), "{open}：没有保存完");
        cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
        let handle = cx.update(|cx| pane.read(cx).cell_focus.clone()).unwrap();
        assert!(cx.update_window(window, |_, window, _| handle.is_focused(window)).unwrap(), "{open}：焦点回到文档表");
        let at = cx.update(|cx| {
            let pane = pane.read(cx);
            pane.focused_cell().map(|(row, _)| pane.documents()[row].id_json.clone())
        });
        assert_eq!(at.as_deref(), Some(id), "{open}：光标停在那条文档上");
    }
    fixture.assert_right_untouched("保存 left");
}

/// 连着打字，每个字符都留在草稿里：重绘不会把草稿退回上一帧。
#[gpui_kit::test]
fn typing_keeps_every_character(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = std::env::temp_dir().join(format!("rillsql-mongo-typing-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
    let (window, pane) = open_pane(cx, services);
    cx.update(|cx| pane.update(cx, |pane, _| pane.plant_documents("app", "orders", vec![MongoDoc { id_json: "1".into(), json: r#"{"_id":1}"#.into() }])));
    click(cx, window, "mongo-insert");
    for text in ["1", "2", "3"] {
        cx.update_window(window, |_, window, cx| {
            window.input(text, cx);
            window.render_frame(cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
    }
    let text = cx.update(|cx| pane.read(cx).editor_text().to_owned());
    assert!(text.contains("123"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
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

/// 没有改动时不问：换集合收起面板，查看与编辑都一样；同样内容的下一篇也不会带着上一篇放弃的草稿。
#[gpui_kit::test]
fn a_clean_panel_closes_when_the_collection_changes(cx: &mut TestAppContext) {
    let Some(fixture) = Fixture::new() else { return };
    let (window, pane) = fixture.open(cx, LEFT);
    let right = collection_row(cx, &pane, RIGHT);
    let left = collection_row(cx, &pane, LEFT);
    for open in ["mongo-view:0", "mongo-edit:0", "mongo-insert"] {
        act(cx, window, &pane, open);
        assert!(shown(cx, window, "mongo-document-panel"), "{open}");
        act(cx, window, &pane, &right);
        assert!(!shown(cx, window, "mongo-document-panel"), "{open}：换集合收起面板");
        settle(cx, window, &pane);
        act(cx, window, &pane, &left);
        settle(cx, window, &pane);
    }
    act(cx, window, &pane, "mongo-edit:0");
    draft(cx, window, &pane, DRAFT);
    act(cx, window, &pane, "mongo-editor-close");
    act(cx, window, &pane, "mongo-leave-discard");
    act(cx, window, &pane, "mongo-edit:0");
    cx.update(|cx| assert!(!pane.read(cx).unsaved() && !pane.read(cx).editor_text().contains("draft"), "{}", pane.read(cx).editor_text()));
    fixture.assert_right_untouched("没有保存过");
}

/// 左栏的集合不管怎么变，保存、删除都只写确认框里写的那一个。
#[gpui_kit::test]
fn the_confirmed_target_is_the_one_written(cx: &mut TestAppContext) {
    let Some(fixture) = Fixture::new() else { return };
    for (open, save) in [("mongo-edit:0", true), ("mongo-insert", true), ("mongo-delete:0", false)] {
        let cx = &mut cx.new_app();
        fixture.reset();
        let (window, pane) = fixture.open(cx, LEFT);
        act(cx, window, &pane, open);
        // 绕过界面直接换掉当前集合：写入目标不取它。
        let move_away = |cx: &mut TestAppContext| cx.update(|cx| pane.update(cx, |pane, _| pane.collection = RIGHT.into()));
        if save {
            draft(cx, window, &pane, if open == "mongo-insert" { r#"{"_id":77,"owner":"draft"}"# } else { DRAFT });
            move_away(cx);
            act(cx, window, &pane, "mongo-save");
        } else {
            move_away(cx);
        }
        let prompt = cx.update(|cx| pane.read(cx).confirm_prompt());
        assert!(prompt.contains(LEFT) && !prompt.contains(RIGHT), "{prompt}");
        click(cx, window, "mongo-confirm");
        assert!(pump(cx, window, &pane, |pane| !pane.running() && !pane.writing()));
        fixture.assert_right_untouched(open);
        let left = fixture.all(LEFT);
        match open {
            "mongo-edit:0" => assert_eq!(left[0].get_str("owner"), Ok("draft")),
            "mongo-insert" => assert_eq!(left.len(), 26),
            _ => assert_eq!(left.len(), 24),
        }
    }
}

/// 新增的文档不满足当前过滤条件：说明看不到它，不假装停在别的行上。
#[gpui_kit::test]
fn a_saved_document_outside_the_filter_is_explained(cx: &mut TestAppContext) {
    let Some(fixture) = Fixture::new() else { return };
    let (window, pane) = fixture.open(cx, LEFT);
    cx.update(|cx| pane.update(cx, |pane, _| pane.set_filter(r#"{"n":{"$gte":100}}"#)));
    act(cx, window, &pane, "mongo-filter");
    settle(cx, window, &pane);
    act(cx, window, &pane, "mongo-insert");
    draft(cx, window, &pane, r#"{"_id":"text","n":1}"#);
    act(cx, window, &pane, "mongo-save");
    click(cx, window, "mongo-confirm");
    assert!(pump(cx, window, &pane, |pane| !pane.running() && !pane.writing() && !pane.editor_open()));
    cx.update(|cx| {
        let pane = pane.read(cx);
        assert!(pane.note().contains("看不到这篇文档"), "{}", pane.note());
        assert_eq!(pane.focused_cell(), None);
    });
}
