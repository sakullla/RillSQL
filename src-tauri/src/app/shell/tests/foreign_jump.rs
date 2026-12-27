//! 外键跳转（R5）：打开被引用的表、停在那条记录上，再回到原来的位置。

use super::query_workspace::{frame, Shell};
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

fn ids(cx: &mut gpui_kit::TestAppContext, pane: &gpui_kit::Entity<GridPane>) -> Vec<String> {
    sheet(cx, pane).1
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
