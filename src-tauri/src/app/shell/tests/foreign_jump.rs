//! 外键跳转（R5）：打开被引用的表、停在那条记录上，再回到原来的位置。

use super::query_workspace::{click, frame, Shell};
use super::*;
use crate::app::views::grid::GridPane;

const WAIT: std::time::Duration = std::time::Duration::from_secs(30);

fn library(cx: &mut gpui_kit::TestAppContext) -> (std::path::PathBuf, gpui_kit::AnyWindowHandle, Shell) {
    let dir = std::env::temp_dir().join(format!("rillsql-shell-fk-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let database = dir.join("notes.sqlite");
    let services = std::thread::scope(|scope| {
        let (database, dir) = (database.clone(), dir.clone());
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                runtime.block_on(async move {
                    let pool = sqlx::sqlite::SqlitePoolOptions::new()
                        .max_connections(1)
                        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true).foreign_keys(false))
                        .await
                        .unwrap();
                    for sql in [
                        "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT)",
                        "CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER, title TEXT, shelf_id INTEGER, FOREIGN KEY (author_id) REFERENCES authors(id), FOREIGN KEY (shelf_id) REFERENCES shelves(id))",
                        "INSERT INTO authors VALUES (1, 'ann'), (2, 'ben'), (3, 'cat')",
                        "INSERT INTO books VALUES (1, 2, 'first', 9), (2, 3, 'second', 9), (3, NULL, 'third', 9), (4, 77, 'fourth', 9)",
                        "CREATE TABLE staff (id INTEGER PRIMARY KEY, name TEXT, manager_id INTEGER REFERENCES staff(id))",
                        "INSERT INTO staff VALUES (1, 'lead', NULL), (2, 'dev', 1), (3, 'ops', 2)",
                        "CREATE TABLE orders (region TEXT, id INTEGER, total INTEGER, PRIMARY KEY (region, id))",
                        "CREATE TABLE lines (id INTEGER PRIMARY KEY, region TEXT, order_id INTEGER, FOREIGN KEY (region, order_id) REFERENCES orders(region, id))",
                        "INSERT INTO orders VALUES ('eu', 1, 10), ('eu', 2, 20), ('us', 1, 30)",
                        "INSERT INTO lines VALUES (1, 'us', 1), (2, 'eu', NULL)",
                        // 相等由列的排序规则决定：大小写、尾随空格不同的值也是同一个。
                        "CREATE TABLE regions (code TEXT COLLATE NOCASE PRIMARY KEY, name TEXT COLLATE RTRIM UNIQUE)",
                        "INSERT INTO regions VALUES ('eu', 'Europe'), ('us', 'America')",
                        "CREATE TABLE shops (id INTEGER PRIMARY KEY, code TEXT REFERENCES regions(code), region_name TEXT REFERENCES regions(name))",
                        "INSERT INTO shops VALUES (1, 'EU', 'Europe  '), (2, 'zz', NULL)",
                        "CREATE TABLE items (id INTEGER PRIMARY KEY, code TEXT COLLATE NOCASE, label TEXT COLLATE RTRIM, price REAL)",
                        "INSERT INTO items VALUES (1, 'eu', 'box  ', 10), (2, 'EU', 'box', 10.5), (3, 'us', 'bag', 20), (4, NULL, NULL, NULL)",
                    ] {
                        sqlx::query(sql).execute(&pool).await.unwrap();
                    }
                    pool.close().await;
                    let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(dir.join("connections.sqlite")))));
                    services.connections.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
                    services
                })
            })
            .join()
            .unwrap()
    });
    let (window, view) = open_workbench(cx, services, false);
    (dir, window, view)
}

fn open_table(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell, table: &str) -> gpui_kit::Entity<GridPane> {
    cx.update(|cx| view.update(cx, |view, cx| view.perform(&format!("open-table:notes|笔记|main||{table}|sqlite|dev"), cx)));
    frame(cx, window);
    settle(cx, window, view)
}

/// 等当前表标签的读取落地。
fn settle(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, view: &Shell) -> gpui_kit::Entity<GridPane> {
    frame(cx, window);
    assert!(pump_for(cx, window, view, WAIT, |view, cx| view.table_pane(cx).is_some_and(|pane| !pane.read(cx).fetching())), "读取没有落地");
    frame(cx, window);
    frame(cx, window);
    cx.update(|cx| view.read(cx).table_pane(cx)).expect("表网格")
}

fn sheet(cx: &mut gpui_kit::TestAppContext, pane: &gpui_kit::Entity<GridPane>) -> (String, Vec<String>, Option<(usize, usize)>) {
    cx.update(|cx| {
        let pane = pane.read(cx);
        let first = (0..pane.loaded_len()).map(|row| pane.cell(row, 0)).collect();
        (pane.session_target().table, first, pane.focus_cell())
    })
}

fn on_screen(cx: &mut gpui_kit::TestAppContext, window: gpui_kit::AnyWindowHandle, selector: &'static str) -> bool {
    cx.update_window(window, |_, window, _| window.try_find(selector).is_some()).unwrap()
}

#[gpui_kit::test]
fn the_arrow_opens_the_referenced_record_and_the_way_back_restores_the_spot(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let books = open_table(cx, window, &view, "books");
    cx.update(|cx| {
        books.update(cx, |pane, cx| {
            pane.choose_cell(1, 1);
            assert!(pane.stage_cell(0, 2, "改名"), "标题列可写");
            let _ = pane.command("grid-value-open", cx);
        });
    });
    frame(cx, window);
    let before = cx.update(|cx| books.read(cx).state_snapshot());
    // 有值的外键格才有箭头：NULL 与普通列没有。
    assert!(on_screen(cx, window, "grid-cell-jump-1-2"));
    assert!(!on_screen(cx, window, "grid-cell-jump-2-2"), "NULL 没有可去的地方");
    assert!(!on_screen(cx, window, "grid-cell-jump-1-3"), "普通列没有箭头");
    assert!(!on_screen(cx, window, "grid-fk-return"));

    click(cx, window, "grid-cell-jump-1-2");
    let authors = settle(cx, window, &view);
    assert_eq!(sheet(cx, &authors), ("authors".to_owned(), vec!["3".to_owned()], Some((0, 0))), "只剩被引用的那条记录并选中它");
    cx.update(|cx| assert_eq!(authors.read(cx).active_conditions(), 1, "引用键作为可见条件"));
    assert_eq!(cx.update(|cx| books.read(cx).state_snapshot()), before, "来处的选择、暂存和查看目标都不动");

    // 返回入口画在工具条上，点一下回到原来那一格。
    click(cx, window, "grid-fk-return");
    let back = settle(cx, window, &view);
    assert_eq!(back.entity_id(), books.entity_id());
    assert_eq!(cx.update(|cx| books.read(cx).state_snapshot()), before);
    assert!(!on_screen(cx, window, "grid-fk-return"), "来处自己没有回路");
    // 走过的回路用掉了：再去看那张表时没有多余的入口。
    let _ = open_table(cx, window, &view, "authors");
    assert!(!on_screen(cx, window, "grid-fk-return"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn a_borrowed_table_gets_its_own_conditions_back(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let authors = open_table(cx, window, &view, "authors");
    cx.update(|cx| {
        authors.update(cx, |pane, cx| {
            pane.with_session(|grid| grid.set_filter("name", "ne", "ann"));
            pane.apply_filters(cx).unwrap();
        });
    });
    settle(cx, window, &view);
    cx.update(|cx| authors.update(cx, |pane, _| pane.choose_cell(1, 1)));
    assert_eq!(sheet(cx, &authors).1, ["2", "3"]);

    let books = open_table(cx, window, &view, "books");
    cx.update(|cx| books.update(cx, |pane, _| pane.choose_cell(0, 1)));
    frame(cx, window);
    click(cx, window, "grid-cell-jump-0-2");
    let shown = settle(cx, window, &view);
    assert_eq!(shown.entity_id(), authors.entity_id(), "同一张表不开第二个标签");
    assert_eq!(sheet(cx, &shown).1, ["2"]);
    click(cx, window, "grid-fk-return");
    settle(cx, window, &view);
    assert!(pump_for(cx, window, &view, WAIT, |_, cx| !authors.read(cx).fetching()));
    assert_eq!(sheet(cx, &authors), ("authors".to_owned(), vec!["2".to_owned(), "3".to_owned()], Some((1, 1))), "原来的条件和当前格都回来了");
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn a_table_that_references_itself_steps_in_and_out_in_place(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let staff = open_table(cx, window, &view, "staff");
    click(cx, window, "grid-cell-jump-2-3");
    settle(cx, window, &view);
    assert_eq!(sheet(cx, &staff), ("staff".to_owned(), vec!["2".to_owned()], Some((0, 0))));
    click(cx, window, "grid-cell-jump-0-3");
    settle(cx, window, &view);
    assert_eq!(sheet(cx, &staff).1, ["1"], "逐级往上");
    click(cx, window, "grid-fk-return");
    settle(cx, window, &view);
    assert_eq!(sheet(cx, &staff), ("staff".to_owned(), vec!["2".to_owned()], Some((0, 2))));
    click(cx, window, "grid-fk-return");
    settle(cx, window, &view);
    assert_eq!(sheet(cx, &staff), ("staff".to_owned(), vec!["1".to_owned(), "2".to_owned(), "3".to_owned()], Some((2, 2))));
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn composite_keys_missing_records_and_missing_tables_each_end_somewhere_clear(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let _lines = open_table(cx, window, &view, "lines");
    assert!(!on_screen(cx, window, "grid-cell-jump-1-2"), "复合键缺一半：两列都没有箭头");
    click(cx, window, "grid-cell-jump-0-3");
    let orders = settle(cx, window, &view);
    assert_eq!(sheet(cx, &orders).1, ["us"], "复合键两列都参与定位");
    cx.update(|cx| {
        assert_eq!(orders.read(cx).cell(0, 2), "30");
        assert_eq!(orders.read(cx).active_conditions(), 2);
    });

    let _books = open_table(cx, window, &view, "books");
    click(cx, window, "grid-cell-jump-3-2");
    let authors = settle(cx, window, &view);
    assert_eq!(sheet(cx, &authors).1, Vec::<String>::new());
    let missing = i18n::text(cx.update(|cx| view.read(cx).model.locale()), "grid.fk.notFound");
    assert!(cx.update(|cx| authors.read(cx).notice_text().contains(&missing)), "说明记录不在");
    assert!(on_screen(cx, window, "grid-fk-return"), "仍能回去");
    click(cx, window, "grid-fk-return");
    settle(cx, window, &view);

    // 被引用的表不存在：说明读取失败，入口仍在。
    click(cx, window, "grid-cell-jump-0-4");
    settle(cx, window, &view);
    assert!(on_screen(cx, window, "grid-fk-return"));
    assert!(on_screen(cx, window, "grid-retry") || on_screen(cx, window, "grid-read-error"), "失败有下一步");
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn a_closed_source_tab_takes_its_way_back_with_it(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let _books = open_table(cx, window, &view, "books");
    let source = cx.update(|cx| view.read(cx).model.active_tab.clone()).unwrap();
    click(cx, window, "grid-cell-jump-0-2");
    settle(cx, window, &view);
    assert!(on_screen(cx, window, "grid-fk-return"));
    cx.update(|cx| view.update(cx, |view, cx| {
        view.model.request_close_tab(&source);
        view.settle(cx);
    }));
    frame(cx, window);
    frame(cx, window);
    assert!(!cx.update(|cx| view.read(cx).model.tabs.iter().any(|tab| tab.id == source)), "来处已关");
    assert!(!on_screen(cx, window, "grid-fk-return"), "回不去的入口不留着");
    let _ = std::fs::remove_dir_all(&dir);
}

/// “生成外键查询”是另一条路：只复制 SQL，不开标签，也不动状态。
#[gpui_kit::test]
fn copying_the_reference_query_opens_nothing(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let books = open_table(cx, window, &view, "books");
    cx.update(|cx| books.update(cx, |pane, _| pane.choose_cell(0, 1)));
    let before = cx.update(|cx| (view.read(cx).model.tabs.len(), books.read(cx).state_snapshot()));
    let copied = cx.update(|cx| books.update(cx, |pane, cx| pane.command("grid-fk-select", cx)));
    assert_eq!(copied.as_deref(), Some("SELECT id FROM main.authors WHERE id = 2"));
    assert_eq!(cx.update(|cx| (view.read(cx).model.tabs.len(), books.read(cx).state_snapshot())), before);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 查询结果：来源读得出来的外键列有箭头，返回时回到那条查询；算出来的、来源不明的列没有箭头。
#[gpui_kit::test]
fn query_results_jump_only_when_the_source_is_known(cx: &mut gpui_kit::TestAppContext) {
    for (sql, offered) in [
        ("SELECT id, author_id FROM books", true),
        ("SELECT id, author_id + 0 AS author_id FROM books", false),
        ("SELECT books.id, books.author_id FROM books JOIN authors ON authors.id = books.author_id", false),
    ] {
        let cx = &mut cx.new_app();
        let (dir, window, view) = library(cx);
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                view.model.open_bound_query(sql.into(), Some("notes".into()), Some("笔记".into()), Some("main".into()), Some("sqlite".into()));
                view.settle(cx);
            })
        });
        frame(cx, window);
        cx.update(|cx| view.update(cx, |view, cx| view.perform("run-current", cx)));
        assert!(pump_for(cx, window, &view, WAIT, |view, cx| view.query().read(cx).run_count() > 0 && !view.query().read(cx).busy()));
        let arrow = |cx: &mut gpui_kit::TestAppContext| on_screen(cx, window, "grid-cell-jump-0-2");
        for _ in 0..40 {
            if arrow(cx) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
            cx.run_until_parked();
            frame(cx, window);
        }
        assert_eq!(arrow(cx), offered, "{sql}");
        if offered {
            let home = cx.update(|cx| view.read(cx).model.active_tab.clone());
            click(cx, window, "grid-cell-jump-0-2");
            let authors = settle(cx, window, &view);
            assert_eq!(sheet(cx, &authors).1, ["2"]);
            click(cx, window, "grid-fk-return");
            frame(cx, window);
            assert_eq!(cx.update(|cx| view.read(cx).model.active_tab.clone()), home, "回到那条查询");
        }
        super::close_window(cx, window);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 连接断开后再跳：说明原因并给出下一步，回路还在。
#[gpui_kit::test]
fn a_closed_connection_leaves_a_next_step(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let _books = open_table(cx, window, &view, "books");
    cx.update(|cx| view.read(cx).services.connections.disconnect("notes"));
    click(cx, window, "grid-cell-jump-0-2");
    settle(cx, window, &view);
    assert!(on_screen(cx, window, "grid-fk-return"), "仍能回去");
    assert!(on_screen(cx, window, "grid-retry") || on_screen(cx, window, "grid-read-error"), "失败有下一步");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 数据库按列的排序规则认定的引用，本地不能再逐字节比一遍，把读回来的记录滤掉。
#[gpui_kit::test]
fn a_reference_the_database_accepts_is_found_whatever_its_spelling(cx: &mut gpui_kit::TestAppContext) {
    for (arrow, landed) in [("grid-cell-jump-0-2", (0, 0)), ("grid-cell-jump-0-3", (0, 1))] {
        let cx = &mut cx.new_app();
        let (dir, window, view) = library(cx);
        let _shops = open_table(cx, window, &view, "shops");
        click(cx, window, arrow);
        let regions = settle(cx, window, &view);
        assert_eq!(sheet(cx, &regions), ("regions".to_owned(), vec!["eu".to_owned()], Some(landed)), "{arrow}");
        let missing = i18n::text(cx.update(|cx| view.read(cx).model.locale()), "grid.fk.notFound");
        assert!(!cx.update(|cx| regions.read(cx).notice_text().contains(&missing)), "{arrow}: 记录在，不能说它没了");
        click(cx, window, "grid-fk-return");
        settle(cx, window, &view);
        // 服务器真的没有这条记录时才这么说。
        click(cx, window, "grid-cell-jump-1-2");
        let regions = settle(cx, window, &view);
        assert!(sheet(cx, &regions).1.is_empty());
        assert!(cx.update(|cx| regions.read(cx).notice_text().contains(&missing)));
        super::close_window(cx, window);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn ids(cx: &mut gpui_kit::TestAppContext, pane: &gpui_kit::Entity<GridPane>) -> Vec<String> {
    sheet(cx, pane).1
}

/// 表数据的条件由数据库执行：读回来的行原样显示，之后的重排、暂存也不再按字节重筛。
#[gpui_kit::test]
fn conditions_the_database_ran_are_not_run_again_on_the_rows(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let items = open_table(cx, window, &view, "items");
    for (column, op, value, second, values, expected) in [
        ("code", "eq", "Eu", "", "", vec!["1", "2"]),
        ("code", "ne", "EU", "", "", vec!["3"]),
        ("code", "in", "", "", "Eu", vec!["1", "2"]),
        ("code", "gt", "EU", "", "", vec!["3"]),
        ("code", "between", "EA", "EZ", "", vec!["1", "2"]),
        ("label", "eq", "box", "", "", vec!["1", "2"]),
        ("price", "eq", "10", "", "", vec!["1"]),
        ("price", "in", "", "", "10, 20", vec!["1", "3"]),
    ] {
        let what = format!("{column} {op} {value}{values}");
        cx.update(|cx| {
            items.update(cx, |pane, cx| {
                pane.with_session(|grid| {
                    grid.clear_filters();
                    grid.set_filter_full(column, op, value, second, values);
                });
                pane.apply_filters(cx).unwrap();
            });
        });
        settle(cx, window, &view);
        assert_eq!(ids(cx, &items), expected, "{what}");
        cx.update(|cx| items.update(cx, |pane, _| pane.with_session(|grid| grid.set_sort("id", false))));
        assert_eq!(ids(cx, &items), expected, "{what}: 本地重排之后");
        cx.update(|cx| items.update(cx, |pane, _| pane.with_session(|grid| grid.clear_sort())));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 条件写成 SQL 应用，再换回等价的可视化条件：行还是数据库筛出来的那些。
#[gpui_kit::test]
fn the_same_condition_as_sql_and_back_keeps_the_rows(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let items = open_table(cx, window, &view, "items");
    filter(cx, &items, "code", "Eu");
    settle(cx, window, &view);
    click(cx, window, "grid-filter-mode-sql");
    cx.update(|cx| items.update(cx, |pane, cx| pane.apply_filters(cx).unwrap()));
    settle(cx, window, &view);
    assert_eq!(ids(cx, &items), ["1", "2"]);
    click(cx, window, "grid-filter-mode-visual");
    cx.update(|cx| items.update(cx, |pane, _| pane.with_session(|grid| grid.set_sort("id", false))));
    assert_eq!(ids(cx, &items), ["1", "2"]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 筛选与重读都不丢未提交的修改和新增行；连接断开后新加的条件只能在本地筛，数据库筛过的那条不重来。
#[gpui_kit::test]
fn staged_work_survives_filtered_reads_and_offline_conditions_stay_local(cx: &mut gpui_kit::TestAppContext) {
    let (dir, window, view) = library(cx);
    let items = open_table(cx, window, &view, "items");
    cx.update(|cx| {
        items.update(cx, |pane, cx| {
            assert!(pane.stage_cell(2, 2, "改名"), "us 那一行随后被筛掉");
            let _ = pane.command("grid-insert", cx);
        });
    });
    let staged = |cx: &mut gpui_kit::TestAppContext| cx.update(|cx| items.update(cx, |pane, _| pane.with_session(|grid| grid.staged_count())));
    assert_eq!(staged(cx), 2);
    filter(cx, &items, "code", "Eu");
    settle(cx, window, &view);
    assert_eq!((ids(cx, &items), staged(cx)), (vec!["1".to_owned(), "2".to_owned()], 2));
    cx.update(|cx| items.update(cx, |pane, cx| {
        assert!(pane.stage_cell(0, 1, "uk"), "改成不再符合条件的值");
        let _ = pane.command("grid-refresh", cx);
    }));
    settle(cx, window, &view);
    assert_eq!((ids(cx, &items), staged(cx)), (vec!["1".to_owned(), "2".to_owned()], 3));

    cx.update(|cx| view.read(cx).services.connections.disconnect("notes"));
    filter(cx, &items, "label", "box");
    frame(cx, window);
    assert_eq!((ids(cx, &items), staged(cx)), (vec!["2".to_owned()], 3), "新条件按已读到的文字筛，原来那条不重筛");
    let _ = std::fs::remove_dir_all(&dir);
}

fn filter(cx: &mut gpui_kit::TestAppContext, pane: &gpui_kit::Entity<GridPane>, column: &str, value: &str) {
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.with_session(|grid| grid.set_filter(column, "eq", value));
            pane.apply_filters(cx).unwrap();
        });
    });
}
