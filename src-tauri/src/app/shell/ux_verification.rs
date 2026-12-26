//! 新工作区核心状态的原生离屏验证矩阵（默认忽略，显式 `--ignored` 运行）。
//!
//! 真实 Windows 渲染器 + 隐藏窗口（`show: false`、`focus: false`）：窗口从不显示、不抢焦点，
//! 不调用系统级键盘鼠标或截屏；由 `Window::render_to_image` 画进离屏纹理后读回 RGBA 像素，
//! 再用仓库内已有的纯 Rust PNG 编码/解码核对写入文件与画面一致。状态通过 crate 内 API 与
//! 窗口内合成事件（`TestWindowExt` 的 click/press/input，只向窗口自身派发）驱动。
//!
//! 矩阵按 ADR-8 分层：
//! - 基础格：640/760/900/1360 × 中英文 = 8 格，覆盖工作区上下文、连接/密码/只读、搜索、
//!   多语句结果/消息、错误诊断、取消摘要、表数据暂存/提交失败/关闭确认、结果来源/草稿变化；
//! - 主题：四套预设 × 1360/760 × 中英文代表性单元，浅/深模式都覆盖，逐项检查五个代表面；
//! - 密度：Compact/Standard/Relaxed × 1360/760 × 中英文代表性单元；
//! - 页面基线：其余页面与接近样稿的查询、表数据，1360 中文深浅色两格，另有 760 英文与 640 中文各一格；
//! - 焦点/键盘：中英文与标准/紧凑档的四个基础格，合成事件验目标选择器、页签、搜索、错误详情、
//!   密码框陷阱、覆盖侧栏关闭、二级页返回和结果动作可达。
//!
//! 环境变量：
//!   RILLSQL_UX_OUT   必填：截图与报告输出目录
//!   RILLSQL_UX_DATA  可选：隔离数据目录（默认 %PUBLIC%\rillsql-ux-matrix\run-<uuid>）
//!   RILLSQL_UX_ONLY  可选：只跑名字里含该子串的用例
//!
//! 只使用隔离数据目录、合成 SQLite 夹具与通用名称（shop-main / demo-uat / pg-demo /
//! customers / orders 等），不读取用户配置或真实环境数据。

#[cfg(test)]
pub(super) mod matrix {
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::app::views::connections::{ConnectionFailureKind, LinkStatus};
use crate::app::views::grid::GridTarget;
use crate::application::AppServices;
use crate::i18n::Locale;
use crate::connections::model::{ConnectionDraft, Engine, SecretInput};
use crate::connections::{ConnectionRecord, Service};
use crate::error_info::{ErrorAt, ErrorCategory, ErrorInfo, FailureSource, StatementEffect, WriteOutcome};
use crate::query::desk::{ErrorMark, StatementView};
use crate::transaction::TransactionEffect;
use crate::ui::kit::ThemePreset;
use futures::FutureExt as _;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::test::TestWindowExt;

use crate::app::shell::model::WorkItemKind;
use crate::app::shell::view::Workbench;

macro_rules! ensure {
    ($cond:expr, $($arg:tt)*) => {
        if !($cond) {
            return Err(format!($($arg)*));
        }
    };
}

static UX_FILES: AtomicUsize = AtomicUsize::new(0);

const PNG_MAGIC: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

#[derive(Clone, Copy)]
struct UxCell {
    locale: &'static str,
    width: f32,
    height: f32,
    density: &'static str,
    preset: ThemePreset,
    dark: bool,
}

impl UxCell {
    fn locale_enum(self) -> Locale {
        if self.locale == "en" {
            Locale::En
        } else {
            Locale::ZhCn
        }
    }

    fn tag(self) -> String {
        format!(
            "{}_{}_{}_{}_{}x{}",
            self.locale,
            self.preset.code(),
            if self.dark { "dark" } else { "light" },
            self.density,
            self.width as i32,
            self.height as i32
        )
    }

    fn locale_command(self) -> &'static str {
        if self.locale == "en" {
            "locale-en"
        } else {
            "locale-zh"
        }
    }

    fn density_command(self) -> &'static str {
        match self.density {
            "compact" => "density-compact",
            "relaxed" => "density-relaxed",
            _ => "density-standard",
        }
    }
}

#[derive(Clone, Copy)]
enum Scenario {
    WorkspaceTabs,
    SqlSelection,
    ConnectionPassword,
    SearchPanel,
    QueryResultsMessages,
    QueryErrorDiagnostic,
    QueryCancelSummary,
    TableStagedCommitClose,
    ResultSourceDraftChange,
    Surface(&'static str),
    FocusTargetTabs,
    FocusSearchResults,
    FocusErrorDetails,
    FocusPasswordTrap,
    FocusResultActions,
    FocusSecondaryReturn,
    FocusOverlaySidebar,
    Page(&'static str),
}

struct UxFixture {
    services: Arc<AppServices>,
    rows: Vec<ConnectionRecord>,
    /// 夹具里真实打开着的连接。
    connected: &'static [&'static str],
    history_file: PathBuf,
}

fn ux_fixture(data: &Path) -> UxFixture {
    let (tx, rx) = std::sync::mpsc::channel();
    let directory = data.to_path_buf();
    crate::app::views::grid::runtime_for_views().spawn(async move {
        let fixture_dir = directory.join("fixture");
        std::fs::create_dir_all(&fixture_dir).expect("fixture dir");
        let shop_file = fixture_dir.join("shop-main.sqlite");
        let demo_file = fixture_dir.join("demo-uat.sqlite");
        for (path, statements) in [
            (
                &shop_file,
                vec![
                    "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT)".to_owned(),
                    "CREATE TABLE orders (id INTEGER PRIMARY KEY, label TEXT NOT NULL, amount INTEGER)".to_owned(),
                    "INSERT INTO customers (id, name, city) VALUES (1, 'ada', 'berlin'), (2, 'linus', 'oslo'), (3, 'grace', 'york')".to_owned(),
                    "INSERT INTO orders (id, label, amount) VALUES (1, 'order-1', 10), (2, 'order-2', 20), (3, 'order-3', 30)".to_owned(),
                ],
            ),
            (
                &demo_file,
                vec![
                    "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT)".to_owned(),
                    "INSERT INTO customers (id, name, city) VALUES (1, 'ada', 'berlin'), (2, 'linus', 'oslo'), (3, 'grace', 'york')".to_owned(),
                ],
            ),
        ] {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).create_if_missing(true))
                .await
                .expect("fixture pool");
            for sql in statements {
                sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await.expect("fixture statement");
            }
            pool.close().await;
        }
        {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&shop_file))
                .await
                .expect("orders pool");
            for index in 4..=20i64 {
                sqlx::query("INSERT INTO orders (id, label, amount) VALUES (?, ?, ?)")
                    .bind(index)
                    .bind(format!("order-{index}"))
                    .bind(index * 10)
                    .execute(&pool)
                    .await
                    .expect("order row");
            }
            pool.close().await;
        }
        let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(directory.join("connections.sqlite")))));
        services
            .connections
            .open_sqlite_for_test("shop-main", "shop-main", &shop_file)
            .await
            .expect("open shop-main");
        let mut ro = ConnectionDraft::blank(Engine::Sqlite);
        ro.id = Some("demo-uat".to_owned());
        ro.name = "demo-uat".to_owned();
        ro.file_path = demo_file.display().to_string();
        ro.read_only = true;
        services
            .connections
            .save(ro, SecretInput::default())
            .await
            .map_err(|error| error.message())
            .expect("save demo-uat");
        let outcome = services
            .connections
            .open("demo-uat", SecretInput::default())
            .await
            .expect("open demo-uat");
        assert!(outcome.connected, "demo-uat 只读连接没有打开");
        let mut pg = ConnectionDraft::blank(Engine::Postgres);
        pg.id = Some("pg-demo".to_owned());
        pg.name = "pg-demo".to_owned();
        pg.host = "127.0.0.1".to_owned();
        pg.port = "5432".to_owned();
        pg.database = "shop".to_owned();
        pg.username = "postgres".to_owned();
        services
            .connections
            .save(pg, SecretInput::default())
            .await
            .map_err(|error| error.message())
            .expect("save pg-demo");
        let mut rows = vec![
            crate::app::shell::tests::record_for("shop-main", "shop-main", Engine::Sqlite),
            crate::app::shell::tests::record_for("demo-uat", "demo-uat", Engine::Sqlite),
            crate::app::shell::tests::record_for("pg-demo", "pg-demo", Engine::Postgres),
        ];
        for row in &mut rows {
            row.saved.env = "dev".to_owned();
            if row.saved.id == "demo-uat" {
                row.saved.read_only = true;
                row.saved.file_path = Some(demo_file.display().to_string());
            }
            if row.saved.id == "shop-main" {
                row.saved.file_path = Some(shop_file.display().to_string());
            }
        }
        let _ = tx.send((services, rows));
    });
    let (services, rows) = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("ux fixture");
    UxFixture { services, rows, connected: &["shop-main", "demo-uat"], history_file: data.join("query-history.sqlite") }
}

fn base_cells() -> Vec<UxCell> {
    let mut cells = Vec::new();
    for (width, height) in [(640., 820.), (760., 860.), (900., 900.), (1360., 900.)] {
        for locale in ["zh", "en"] {
            let preset = match width as i32 {
                640 => ThemePreset::Studio,
                760 => ThemePreset::Linen,
                900 => ThemePreset::Mist,
                _ => ThemePreset::Pine,
            };
            let dark = matches!((width as i32, locale), (640, "en") | (760, "zh") | (900, "en") | (1360, "zh"));
            cells.push(UxCell { locale, width, height, density: "standard", preset, dark });
        }
    }
    cells
}

fn representative_cells(preset: ThemePreset, density: &'static str) -> [UxCell; 4] {
    [
        UxCell { locale: "zh", width: 1360., height: 900., density, preset, dark: false },
        UxCell { locale: "en", width: 1360., height: 900., density, preset, dark: true },
        UxCell { locale: "zh", width: 760., height: 860., density, preset, dark: true },
        UxCell { locale: "en", width: 760., height: 860., density, preset, dark: false },
    ]
}

fn focus_cells() -> Vec<UxCell> {
    vec![
        UxCell { locale: "zh", width: 640., height: 820., density: "compact", preset: ThemePreset::Studio, dark: false },
        UxCell { locale: "en", width: 640., height: 820., density: "compact", preset: ThemePreset::Studio, dark: true },
        UxCell { locale: "zh", width: 1360., height: 900., density: "standard", preset: ThemePreset::Linen, dark: false },
        UxCell { locale: "en", width: 1360., height: 900., density: "standard", preset: ThemePreset::Linen, dark: true },
    ]
}

fn theme_or_density_surfaces(cells: &[UxCell; 4]) -> Vec<(UxCell, &'static str)> {
    [
        (0usize, "workspace"),
        (0, "search"),
        (1, "query"),
        (1, "error"),
        (2, "table"),
        (2, "search"),
        (3, "query"),
        (3, "error"),
    ]
    .into_iter()
    .map(|(index, surface)| (cells[index], surface))
    .collect()
}

fn focus_scenarios(cell: UxCell) -> Vec<(&'static str, Scenario, u32)> {
    let mut list = vec![
        ("target-tabs", Scenario::FocusTargetTabs, 2),
        ("search-results", Scenario::FocusSearchResults, 1),
        ("error-details", Scenario::FocusErrorDetails, 1),
        ("password-trap", Scenario::FocusPasswordTrap, 1),
        ("result-actions", Scenario::FocusResultActions, 1),
        ("secondary-return", Scenario::FocusSecondaryReturn, 1),
    ];
    if cell.width <= 640. {
        list.push(("sidebar-overlay", Scenario::FocusOverlaySidebar, 1));
    }
    list
}

fn seed_model(view: &mut Workbench, fixture: &UxFixture) {
    view.model.connections.rows = fixture.rows.clone();
    view.model.connections.loaded = true;
    view.model.welcome.has_connections = true;
    view.model.connections.status.clear();
    view.model.connections.failure_kinds.clear();
    for id in fixture.connected {
        view.model.connections.status.insert((*id).to_owned(), LinkStatus::Connected);
    }
}

fn has_cjk(text: &str) -> bool {
    crate::ddl::english::has_cjk(text)
}

fn check_english_labels(window: &mut gpui_kit::Window, cell: UxCell, ids: &[&'static str], note: &str) -> Result<(), String> {
    if cell.locale != "en" {
        return Ok(());
    }
    for id in ids {
        if let Some(element) = window.try_find(*id) {
            let label = element.label().unwrap_or_default().to_string();
            let description = element.description().unwrap_or_default().to_string();
            if has_cjk(&label) {
                return Err(format!("{note}: {id} 英文界面残留中文标签：{label}"));
            }
            if has_cjk(&description) {
                return Err(format!("{note}: {id} 英文界面残留中文说明：{description}"));
            }
        }
    }
    Ok(())
}

fn inside_bounds(inner: gpui_kit::Bounds<gpui_kit::Pixels>, outer: gpui_kit::Bounds<gpui_kit::Pixels>) -> bool {
    f32::from(inner.left()) >= f32::from(outer.left()) - 0.5
        && f32::from(inner.right()) <= f32::from(outer.right()) + 0.5
        && f32::from(inner.top()) >= f32::from(outer.top()) - 0.5
        && f32::from(inner.bottom()) <= f32::from(outer.bottom()) + 0.5
}

fn bounds_overlap(a: gpui_kit::Bounds<gpui_kit::Pixels>, b: gpui_kit::Bounds<gpui_kit::Pixels>) -> bool {
    f32::from(a.left()) < f32::from(b.right()) - 0.5
        && f32::from(a.right()) > f32::from(b.left()) + 0.5
        && f32::from(a.top()) < f32::from(b.bottom()) - 0.5
        && f32::from(a.bottom()) > f32::from(b.top()) + 0.5
}

fn ux_statement(sql: &str, sent: Option<&str>, columns: &[&str], rows: Vec<Vec<&str>>) -> StatementView {
    StatementView {
        sql: sql.to_owned(),
        sent_sql: sent.map(str::to_owned),
        rewrite: None,
        rewrite_anchor: None,
        status: "ok".to_owned(),
        message: String::new(),
        columns: columns.iter().map(|name| (*name).to_owned()).collect(),
        rows: rows.into_iter().map(|row| row.into_iter().map(|cell| Some(cell.to_owned())).collect()).collect(),
        truncated: false,
        affected: None,
        elapsed_ms: Some(4),
        error_at: None,
        error_code: None,
        error: None,
        range: None,
        error_mark: None,
        result_set: None,
    }
}

fn open_query(
    view: &mut Workbench,
    cx: &mut gpui_kit::Context<Workbench>,
    connection: &str,
    name: &str,
    database: &str,
    engine: &str,
    sql: &str,
) -> String {
    view.perform("new-query", cx);
    let tab = view.model.active_tab.clone().expect("query item");
    view.model.set_query_target(
        &tab,
        Some(connection.to_owned()),
        Some(name.to_owned()),
        Some(database.to_owned()),
        Some(engine.to_owned()),
    );
    if let Some(item) = view.model.tabs.iter_mut().find(|item| item.id == tab) {
        item.draft = sql.to_owned();
    }
    view.settle(cx);
    cx.notify();
    tab
}

async fn apply_cell(
    cx: &mut gpui_kit::AsyncApp,
    view: &gpui_kit::Entity<Workbench>,
    cell: UxCell,
) -> Result<(), String> {
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.perform(cell.locale_command(), cx);
            view.perform(if cell.dark { "theme-dark" } else { "theme-light" }, cx);
            // “default” 不动密度：画的就是没有任何已保存设置时的样子。
            if cell.density != "default" {
                view.perform(cell.density_command(), cx);
            }
        });
    });
    for _ in 0..4 {
        let current = cx.update(|cx| ThemePreset::parse(&view.read(cx).model.settings.editor_theme));
        if current == cell.preset {
            break;
        }
        cx.update(|cx| view.update(cx, |view, cx| view.perform("editor-theme-next", cx)));
        crate::app::shell::tests::t9_wait(cx, 30).await;
    }
    let current = cx.update(|cx| ThemePreset::parse(&view.read(cx).model.settings.editor_theme));
    ensure!(current == cell.preset, "主题预设没有切到 {:?}，实际 {:?}", cell.preset, current);
    cx.update(|cx| view.update(cx, |view, cx| {
        view.settle(cx);
        cx.notify();
    }));
    let active = cx.update(|cx| crate::ui::kit::active_preset(cx));
    ensure!(active == cell.preset, "全局主题预设没有更新：{:?} != {:?}", active, cell.preset);
    Ok(())
}

async fn ux_render(window: gpui_kit::AnyWindowHandle, cx: &mut gpui_kit::AsyncApp, frames: usize) -> Result<(), String> {
    for _ in 0..frames {
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
            })
            .map_err(|error| error.to_string())?;
    }
    crate::app::shell::tests::t9_wait(cx, 20).await;
    Ok(())
}

async fn ux_shot(
    window: gpui_kit::AnyWindowHandle,
    cx: &mut gpui_kit::AsyncApp,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    crate::app::shell::tests::t9_wait(cx, 30).await;
    let image = window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.render_to_image()
        })
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let (width, height) = (image.width(), image.height());
    let pixels = image.as_raw();
    ensure!(
        pixels.len() == width as usize * height as usize * 4,
        "{stem}: 像素长度不对 {} != {}",
        pixels.len(),
        width as usize * height as usize * 4
    );
    ensure!(
        width > 0 && height > 0 && width as f32 >= cell.width - 1.0,
        "{stem}: 离屏画面尺寸不对 {width}x{height}，期望宽度 {}",
        cell.width
    );
    let path = out.join(format!("{stem}.png"));
    let encoded = crate::app::shell::tests::t9_png(pixels, width, height);
    ensure!(!encoded.is_empty() && encoded.starts_with(&PNG_MAGIC), "{stem}: PNG 编码为空或签名不对");
    std::fs::write(&path, &encoded).map_err(|error| format!("{stem}: 写 PNG 失败：{error}"))?;
    let (decoded_width, decoded_height, decoded) = crate::app::shell::tests::t9_png_decode(&path)?;
    ensure!(
        decoded_width == width && decoded_height == height && decoded == *pixels,
        "{stem}: 写出的 PNG 读回后与离屏画面不一致"
    );
    println!("UX SHOT {stem} {width}x{height} {} bytes", encoded.len());
    UX_FILES.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

fn seed_search(view: &mut Workbench, fixture: &UxFixture) -> Result<(), String> {
    use crate::catalog::model::ObjectKind;
    use crate::catalog::search::{
        CatalogHit, ConnectionSearchPart, EngineSearchResult, SearchFailure, SearchFailureKind, TruncatedScope, UnsearchedScope,
    };
    let mut rows = fixture.rows.clone();
    rows.push(crate::app::shell::tests::record_for("cache", "cache", Engine::Redis));
    rows.push(crate::app::shell::tests::record_for("docs", "docs", Engine::Mongodb));
    view.model.connections.rows = rows;
    view.model.connections.loaded = true;
    view.model.welcome.has_connections = true;
    view.model.connections.status.clear();
    view.model.connections.status.insert("shop-main".into(), LinkStatus::Connected);
    view.model.connections.status.insert("cache".into(), LinkStatus::Connected);
    view.model.connections.status.insert("docs".into(), LinkStatus::Connected);
    view.model.shell.sidebar_open = true;
    view.model.begin_object_search(crate::app::shell::search::SearchSlotKind::Sidebar, "ord".into());
    let dispatch = view.model.take_object_search_dispatch().ok_or_else(|| "对象搜索没有生成派发".to_owned())?;
    ensure!(view.model.pending.is_empty(), "对象搜索不能自动连接");
    let result = EngineSearchResult {
        hits: vec![
            CatalogHit::Object {
                database: "shop".into(),
                schema: "public".into(),
                name: "orders".into(),
                kind: ObjectKind::Table,
                signature: String::new(),
                relation: String::new(),
            },
            CatalogHit::Column {
                database: "shop".into(),
                schema: "public".into(),
                object: "orders".into(),
                object_kind: ObjectKind::Table,
                column: "order_id".into(),
                data_type: "bigint".into(),
            },
        ],
        truncated: vec![TruncatedScope { database: "shop".into(), fetched: 10, remaining: Some(4) }],
        failures: vec![SearchFailure::new(
            "shop_archive",
            SearchFailureKind::Permission,
            Some("SELECT command denied for table orders_archive".into()),
        )],
        databases: vec!["shop".into()],
        kinds: vec![ObjectKind::Table],
        unsearched: vec![UnsearchedScope::cross_database("other")],
    };
    ensure!(
        view.model.apply_object_search_part(
            dispatch.generation,
            ConnectionSearchPart::searched("shop-main", "shop-main", Engine::Sqlite, result)
        ),
        "应用对象搜索覆盖报告失败"
    );
    Ok(())
}

async fn render_workspace_surface(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let sql = "SELECT id, label FROM orders;";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            let first = open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", sql);
            let pane = view.query().clone();
            pane.update(cx, |pane, cx| {
                pane.plant_run(
                    vec![ux_statement(sql, None, &["id", "label"], vec![vec!["1", "order-1"], vec!["2", "order-2"]])],
                    cx,
                );
            });
            let _second = open_query(view, cx, "demo-uat", "demo-uat", "main", "sqlite", "SELECT id, name FROM customers;");
            view.model.open_item(WorkItemKind::Table, "shop-main|shop-main|main||orders|sqlite|dev".into());
            let _ = view.model.activate_item(&first);
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    let facts = window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let viewport = window.viewport_size();
            let toolbar = window.find("toolbar").bounds();
            let tabs = window.find("tabs").bounds();
            let context = window.find("context-bar").bounds();
            let status = window.find("status").bounds();
            let target = window.find("context-bar-target");
            let target_label = target.label().unwrap_or_default().to_string();
            let target_text = window.find("context-bar-target-text").label().unwrap_or_default().to_string();
            let actions = window.find("context-bar-actions").bounds();
            let layers_ok = inside_bounds(tabs, toolbar)
                && f32::from(context.top()) >= f32::from(toolbar.bottom()) - 0.5
                && f32::from(context.bottom()) <= f32::from(status.top()) + 0.5
                && f32::from(context.left()) >= -0.5
                && f32::from(context.right()) <= f32::from(viewport.width) + 0.5
                && inside_bounds(target.bounds(), context)
                && inside_bounds(actions, context)
                && !bounds_overlap(target.bounds(), actions);
            let duplicate_absent = window.try_find("status-target").is_none()
                && window.try_find("status-jobs").is_none()
                && window.try_find("top-target").is_none();
            let tabs_visible = view.read(cx).model.tabs.len() >= 3 && window.find("tab-bar").visible();
            let run_label = window.find("context-act-run").label().unwrap_or_default().to_string();
            let cjk_ok = cell.locale != "en" || (!has_cjk(&target_label) && !has_cjk(&target_text) && !has_cjk(&run_label));
            (target_label, target_text, layers_ok, duplicate_absent && tabs_visible, cjk_ok)
        })
        .map_err(|error| error.to_string())?;
    ensure!(facts.0.contains("shop-main") && facts.0.contains("main"), "{stem}: 上下文目标不完整：{}", facts.0);
    ensure!(facts.1 == "shop-main / main", "{stem}: 上下文目标文本不对：{}", facts.1);
    ensure!(facts.2, "{stem}: 标题栏（含页签）/上下文栏/状态栏分层或几何不成立");
    ensure!(facts.3, "{stem}: 多页签或动作唯一归属断言失败");
    ensure!(facts.4, "{stem}: 英文界面残留中文");
    ux_shot(window, cx, out, stem, cell).await
}

async fn sql_selection(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let sql = "SELECT id, label, '订单' AS kind\nFROM orders\nWHERE id > 0\nORDER BY id;";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", sql);
            view.query().update(cx, |pane, _| pane.request_focus());
            cx.notify();
        });
    });
    ux_render(window, cx, 3).await?;
    window
        .update(cx, |_, window, cx| {
            ensure!(view.read(cx).query_editor_focused(window, cx), "{stem}: SQL 编辑器没有焦点");
            window.press("secondary-a", cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_render(window, cx, 3).await?;
    window
        .update(cx, |_, window, cx| {
            let caret = view.read(cx).query().read(cx).active_caret(cx).ok_or_else(|| format!("{stem}: 没有光标"))?;
            ensure!(caret.lines == 4 && caret.chars == sql.chars().count(), "{stem}: 中文多行选区有误");
            let run = window.find("context-act-run");
            let label = crate::i18n::text(cell.locale_enum(), "query.run.selection");
            ensure!(run.label() == Some(label.as_str()), "{stem}: 未切换为运行选中");
            let target = window.find("context-bar-target");
            ensure!(run.bounds().left() >= target.bounds().right(), "{stem}: 执行和目标顺序不符或重叠");
            let count = window.find("status-sql-selection");
            ensure!(count.visible() && inside_bounds(count.bounds(), window.find("status").bounds()), "{stem}: 选区统计不可见");
            ensure!(view.read(cx).query_editor_text(cx) == sql, "{stem}: 选区改变了草稿");
            // 原生隐藏窗口有焦点但可能未激活。明确记录，不能把逻辑选区断言当成背景像素证据。
            println!("UX SELECTION {stem} active={} lines={} chars={}", window.is_window_active(), caret.lines, caret.chars);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await
}

async fn render_query_surface(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let sql = "SELECT id, name FROM customers;\nSELECT id, label FROM orders;";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", sql);
            let pane = view.query().clone();
            pane.update(cx, |pane, cx| {
                let first = ux_statement("SELECT id, name FROM customers;", None, &["id", "name"], vec![vec!["1", "ada"], vec!["2", "linus"]]);
                let mut second = ux_statement("SELECT id, label FROM orders;", None, &["id", "label"], vec![vec!["1", "order-1"], vec!["2", "order-2"]]);
                second.truncated = true;
                pane.plant_run(vec![first, second], cx);
            });
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    let facts = window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let quiet = window.try_find("query-context-source").is_none() && window.try_find("query-context-draft-changed").is_none();
            let statements = window.try_find("query-act-statement-0").is_some() && window.try_find("query-act-statement-1").is_some();
            let grid = window.find("query-grid").visible();
            let cell_value = view.read(cx).query_cell(0, 1, cx);
            check_english_labels(window, cell, &["query-results-more"], stem)?;
            Ok::<_, String>((quiet, statements, grid, cell_value))
        })
        .map_err(|error| error.to_string())??;
    ensure!(facts.0, "{stem}: 结果与编辑器一致时不应出现提醒");
    ensure!(facts.1, "{stem}: 多语句没有各自的结果页签");
    ensure!(facts.2, "{stem}: 查询结果网格不可见");
    ensure!(facts.3 == "ada", "{stem}: 查询结果单元格内容不对：{}", facts.3);
    ux_shot(window, cx, out, stem, cell).await
}

async fn query_results_messages(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let sql = "SELECT id, name FROM customers;\nSELECT id, label FROM orders;";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", sql);
            let pane = view.query().clone();
            pane.update(cx, |pane, cx| {
                let first = ux_statement("SELECT id, name FROM customers;", None, &["id", "name"], vec![vec!["1", "ada"], vec!["2", "linus"]]);
                let second = ux_statement("SELECT id, label FROM orders;", None, &["id", "label"], vec![vec!["1", "order-1"], vec!["2", "order-2"]]);
                pane.plant_run(vec![first, second], cx);
            });
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("query-grid").visible(), "{stem}: 结果网格不可见");
            ensure!(view.read(cx).query_cell(0, 1, cx) == "ada", "{stem}: 第一个结果集内容不对");
            check_english_labels(window, cell, &["query-results-more"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-results"), cell).await?;

    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.click("query-log-tab", cx);
            window.render_frame(cx);
            let first = window.find("query-log-0").label().unwrap_or_default().to_string();
            let second = window.find("query-log-1").label().unwrap_or_default().to_string();
            let first_sql = window.find("query-log-sql-0").label().unwrap_or_default().to_string();
            let second_sql = window.find("query-log-sql-1").label().unwrap_or_default().to_string();
            ensure!(!first.is_empty() && !second.is_empty(), "{stem}: 消息页缺少语句记录");
            ensure!(
                first_sql.contains("SELECT id, name") && second_sql.contains("SELECT id, label"),
                "{stem}: 消息页未列出语句：{first_sql} | {second_sql}"
            );
            check_english_labels(window, cell, &["query-log-0", "query-log-1", "query-log-sql-0", "query-log-sql-1"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-messages"), cell).await
}

async fn prepare_rich_error(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    stem: &str,
) -> Result<&'static str, String> {
    let draft = "SELECT id, label FROM orders;\nSELECT * FROM missing_orders;";
    let failed_sql = "SELECT * FROM missing_orders;";
    let raw = "relation \"missing_orders\" does not exist";
    let start = draft.find(failed_sql).unwrap();
    let at = failed_sql.find("missing_orders").unwrap();
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", draft);
        });
    });
    ux_render(window, cx, 2).await?;
    cx.update(|cx| view.update(cx, |view, cx| view.perform("run-script", cx)));
    let done = crate::app::shell::tests::t9_poll(cx, 15000, |cx| {
        cx.update(|cx| {
            let pane = view.read(cx).query().read(cx);
            pane.executed() && !pane.running()
        })
    })
    .await;
    ensure!(done, "{stem}: 预先执行草稿没有完成：{}", cx.update(|cx| view.read(cx).query_note(cx)));
    let first = ux_statement("SELECT id, label FROM orders;", None, &["id", "label"], vec![vec!["1", "order-1"], vec!["2", "order-2"]]);
    let mut failed = ux_statement(failed_sql, None, &[], Vec::new());
    failed.status = "error".into();
    failed.message = raw.into();
    failed.elapsed_ms = Some(5);
    failed.range = Some((start, start + failed_sql.len()));
    failed.error_mark = Some(ErrorMark::Offset(start + at));
    failed.error_at = Some(ErrorAt::Char(at));
    failed.error_code = Some("42P01".to_owned());
    failed.error = Some(ErrorInfo {
        source: FailureSource::Server,
        category: ErrorCategory::MissingObject,
        raw_message: raw.to_owned(),
        code: Some("42P01".to_owned()),
        detail: Some(format!("relation missing_orders detail\n{}", "missing_orders_".repeat(15))),
        hint: Some("verify the table name".to_owned()),
        position: Some(ErrorAt::Char(at)),
        write_outcome: WriteOutcome::Rejected,
        effect: StatementEffect::ProvenReadOnly,
        statement: Some(1),
        result_set: None,
        sent_sql: None,
        inferred: false,
    });
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            let pane = view.query().clone();
            pane.update(cx, |pane, cx| {
                pane.plant_run(vec![first, failed], cx);
                pane.command("statement:1", cx);
            });
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    Ok(raw)
}

async fn error_surface(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let raw_message = prepare_rich_error(cx, window, view, stem).await?;
    let locale = cell.locale_enum();
    let expected_source = crate::i18n::text(locale, "query.diagnostic.source.server");
    let expected_category = crate::i18n::text(locale, "query.diagnostic.category.missingObject");
    let expected_write = crate::i18n::text(locale, "query.diagnostic.write.rejected");
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("query-diagnostic-card").visible(), "{stem}: 诊断卡不可见");
            let message = window.find("query-error-message").label().unwrap_or_default().to_string();
            ensure!(message == raw_message, "{stem}: 原始消息不是逐字呈现：{message}");
            let meta = window.find("query-diagnostic-meta").label().unwrap_or_default().to_string();
            ensure!(meta.contains("42P01"), "{stem}: 诊断元信息缺少错误码：{meta}");
            ensure!(meta.contains(&expected_source), "{stem}: 诊断元信息缺少来源：{meta}");
            ensure!(meta.contains(&expected_category), "{stem}: 诊断元信息缺少分类：{meta}");
            ensure!(meta.contains(&expected_write), "{stem}: 诊断元信息缺少写入结果：{meta}");
            ensure!(meta.contains("14"), "{stem}: 诊断元信息缺少位置：{meta}");
            let detail = window.find("query-error-detail").label().unwrap_or_default().to_string();
            ensure!(detail.contains("relation missing_orders detail"), "{stem}: 详情未呈现：{detail}");
            let hint = window.find("query-error-hint").label().unwrap_or_default().to_string();
            ensure!(hint.contains("verify the table name"), "{stem}: 提示未呈现：{hint}");
            ensure!(window.find("query-error-jump-panel").visible(), "{stem}: 定位动作不可见");
            ensure!(window.find("query-error-copy").visible(), "{stem}: 复制动作不可见");
            ensure!(window.find("query-error-retry").visible(), "{stem}: 重试动作不可见");
            let chip = window.try_find(("sql-error-lens-chip", 0usize)).ok_or_else(|| format!("{stem}: 编辑器缺少错误标记"))?;
            ensure!(chip.role() == Some(gpui_kit::Role::Button), "{stem}: 错误标记不可聚焦");
            ensure!(!chip.label().unwrap_or_default().contains(raw_message), "{stem}: 编辑器重复完整原文");
            check_english_labels(window, cell, &["query-diagnostic-meta", "query-error-message", "query-error-detail", "query-error-hint"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await
}

async fn error_diagnostic(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    error_surface(cx, window, view, out, &format!("{stem}-server"), cell).await?;
    let local_draft = "DELETE FROM orders;";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", local_draft);
        });
    });
    ux_render(window, cx, 2).await?;
    cx.update(|cx| view.update(cx, |view, cx| view.perform("run-script", cx)));
    ux_render(window, cx, 2).await?;
    let waiting = cx.update(|cx| view.read(cx).query().read(cx).awaiting_risk_confirmation());
    ensure!(waiting, "{stem}: 写语句没有进入风险确认");
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.click("query-act-cancel-risks", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_render(window, cx, 1).await?;
    let locale = cell.locale_enum();
    let expected_source = crate::i18n::text(locale, "query.diagnostic.source.risk");
    let expected_category = crate::i18n::text(locale, "query.diagnostic.category.riskBlocked");
    let expected_write = crate::i18n::text(locale, "query.diagnostic.write.notSent");
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("query-local-diagnostic").visible(), "{stem}: 本地拦截诊断卡不可见");
            let meta = window.find("query-local-meta").label().unwrap_or_default().to_string();
            ensure!(meta.contains(&expected_source), "{stem}: 本地诊断缺少来源：{meta}");
            ensure!(meta.contains(&expected_category), "{stem}: 本地诊断缺少分类：{meta}");
            ensure!(meta.contains(&expected_write), "{stem}: 本地诊断缺少写入结果：{meta}");
            let reason = window.find("query-local-reason").label().unwrap_or_default().to_string();
            ensure!(!reason.is_empty(), "{stem}: 本地诊断缺少原因");
            let sql = window.find("query-local-sql").label().unwrap_or_default().to_string();
            ensure!(sql.contains("DELETE FROM orders"), "{stem}: 本地诊断未展示被拦 SQL：{sql}");
            check_english_labels(window, cell, &["query-local-meta", "query-local-reason", "query-local-sql"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-local"), cell).await
}

async fn query_cancel_summary(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let long_sql = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100000000) SELECT COUNT(*) AS total FROM cnt;";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", long_sql);
        });
    });
    ux_render(window, cx, 2).await?;
    cx.update(|cx| view.update(cx, |view, cx| view.perform("execute-query", cx)));
    let started = crate::app::shell::tests::t9_poll(cx, 5000, |cx| cx.update(|cx| view.read(cx).query().read(cx).running())).await;
    ensure!(started, "{stem}: 取消用例的查询没有进入运行态");
    cx.update(|cx| view.update(cx, |view, cx| view.perform("request-cancel", cx)));
    let done = crate::app::shell::tests::t9_poll(cx, 20000, |cx| {
        cx.update(|cx| {
            let pane = view.read(cx).query().read(cx);
            !pane.running() && pane.executed()
        })
    })
    .await;
    ensure!(done, "{stem}: 取消没有在 20 秒内结束：{}", cx.update(|cx| view.read(cx).query_note(cx)));
    ux_render(window, cx, 2).await?;
    let locale = cell.locale_enum();
    let expected_cancelled = crate::i18n::text(locale, "query.status.cancelled");
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(
                view.read(cx).query().read(cx).result_timing() == crate::app::views::query::ResultTiming::Cancelled,
                "{stem}: 取消后结果时序不是已取消"
            );
            let summary = window
                .try_find("query-cancel-summary")
                .ok_or_else(|| format!("{stem}: 没有渲染取消摘要"))?;
            ensure!(summary.visible(), "{stem}: 取消摘要不可见");
            let label = summary.label().unwrap_or_default().to_string();
            ensure!(!label.is_empty(), "{stem}: 取消摘要为空");
            ensure!(label == expected_cancelled, "{stem}: 取消摘要不是已取消：{label}");
            check_english_labels(window, cell, &["query-cancel-summary"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await
}

async fn table_surface(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let spec = "shop-main|shop-main|main||orders|sqlite|dev";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.perform(&format!("open-table:{spec}"), cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    let pane = cx
        .update(|cx| view.read(cx).active_table_pane(cx))
        .ok_or_else(|| format!("{stem}: 表数据页没有创建网格实体"))?;
    let target = GridTarget {
        connection_id: "shop-main".into(),
        connection_name: "shop-main".into(),
        database: "main".into(),
        schema: String::new(),
        table: "orders".into(),
        engine: "sqlite".into(),
        environment: "dev".into(),
    };
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_locale(cell.locale_enum());
            pane.plant_writable(
                target,
                vec![("id", "integer"), ("label", "text"), ("amount", "integer")],
                vec![
                    vec![Some("1"), Some("order-1"), Some("10")],
                    vec![Some("2"), Some("order-2"), Some("20")],
                    vec![Some("3"), Some("order-3"), Some("30")],
                ],
                "id",
                cx,
            );
        });
    });
    let staged = cx.update(|cx| pane.update(cx, |pane, _| pane.stage_cell(0, 1, "order-1-updated")));
    ensure!(staged, "{stem}: 表数据暂存失败");
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("grid-staged-summary").visible(), "{stem}: 表数据暂存摘要不可见");
            ensure!(pane.read(cx).uncommitted(), "{stem}: 网格未标记暂存");
            ensure!(
                view.read(cx).model.active_tab().is_some_and(|tab| tab.uncommitted_cells),
                "{stem}: 页签没有标记未提交"
            );
            ensure!(inside_bounds(window.find("context-act-refresh").bounds(), window.find("context-bar").bounds()), "{stem}: 刷新不在上下文栏内");
            for id in ["grid-preview-open", "grid-discard"] {
                ensure!(inside_bounds(window.find(id).bounds(), window.find("grid-staged-summary").bounds()), "{stem}: {id} 不在改动栏内");
            }
            check_english_labels(window, cell, &["grid-preview-open", "grid-discard", "context-act-refresh"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await
}

async fn table_staged_commit_close(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let spec = "shop-main|shop-main|main||orders|sqlite|dev";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.perform(&format!("open-table:{spec}"), cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    let pane = cx
        .update(|cx| view.read(cx).active_table_pane(cx))
        .ok_or_else(|| format!("{stem}: 表数据页没有创建网格实体"))?;
    let target = GridTarget {
        connection_id: "shop-main".into(),
        connection_name: "shop-main".into(),
        database: "main".into(),
        schema: String::new(),
        table: "orders".into(),
        engine: "sqlite".into(),
        environment: "dev".into(),
    };
    cx.update(|cx| {
        pane.update(cx, |pane, cx| {
            pane.set_locale(cell.locale_enum());
            pane.plant_writable(
                target,
                vec![("id", "integer"), ("label", "text"), ("amount", "integer")],
                vec![
                    vec![Some("1"), Some("order-1"), Some("10")],
                    vec![Some("2"), Some("order-2"), Some("20")],
                    vec![Some("3"), Some("order-3"), Some("30")],
                ],
                "id",
                cx,
            );
        });
    });
    let staged = cx.update(|cx| pane.update(cx, |pane, _| pane.stage_cell(0, 1, "order-1-updated")));
    ensure!(staged, "{stem}: 表数据暂存失败");
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("grid-staged-summary").visible(), "{stem}: 表数据暂存摘要不可见");
            ensure!(pane.read(cx).uncommitted(), "{stem}: 网格未标记暂存");
            ensure!(view.read(cx).model.active_tab().is_some_and(|tab| tab.uncommitted_cells), "{stem}: 页签未标记未提交");
            check_english_labels(window, cell, &["grid-preview-open", "grid-discard", "context-act-refresh"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-staged"), cell).await?;

    let preview = cx.update(|cx| pane.update(cx, |pane, cx| pane.preview(cx)));
    let preview_sql = preview.map_err(|error| format!("{stem}: 预览失败：{error}"))?;
    ensure!(!preview_sql.is_empty(), "{stem}: 预览 SQL 为空");
    let report = crate::grid::commands::CommitDto {
        applied: Vec::new(),
        affected_rows: 0,
        failed: Some(crate::grid::commands::FailedDto {
            id: "u:1".to_owned(),
            sql: preview_sql.first().cloned().unwrap_or_default(),
            label: "orders".to_owned(),
            message: "Lock wait timeout exceeded".to_owned(),
            error: ErrorInfo {
                source: FailureSource::Server,
                category: ErrorCategory::Timeout,
                raw_message: "Lock wait timeout exceeded".to_owned(),
                code: Some("HY000".to_owned()),
                detail: Some("database is locked".to_owned()),
                hint: None,
                position: None,
                write_outcome: WriteOutcome::Unknown,
                effect: StatementEffect::MayWrite,
                statement: Some(0),
                result_set: None,
                sent_sql: None,
                inferred: false,
            },
        }),
        pending_ids: Vec::new(),
        rolled_back: false,
        rule: String::new(),
        effect: TransactionEffect::Unknown,
        transaction: None,
        applied_not_committed: false,
        committed: false,
    };
    cx.update(|cx| pane.update(cx, |pane, cx| pane.finish_commit(Ok(report), cx)));
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(pane.read(cx).commit_failure_in_preview(), "{stem}: 提交失败没有保留在预览");
            ensure!(window.find("grid-preview-error").visible(), "{stem}: 预览缺少失败说明");
            ensure!(window.find("grid-staged-summary").visible(), "{stem}: 失败后暂存行没有保留");
            ensure!(window.find("grid-preview-confirm").visible(), "{stem}: 失败后预览缺少重试确认");
            check_english_labels(window, cell, &["grid-preview-error", "grid-preview-confirm", "grid-preview-cancel"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-commit-failed"), cell).await?;

    let tab_id = cx.update(|cx| view.read(cx).model.active_tab.clone()).ok_or_else(|| format!("{stem}: 没有活动表页签"))?;
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model.request_close_tab(&tab_id);
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(view.read(cx).model.close_prompt.is_some(), "{stem}: 关闭含暂存表页签没有弹出确认");
            ensure!(window.find("cmd-close-stay").visible() && window.find("cmd-close-leave").visible(), "{stem}: 关闭确认缺少取消/离开动作");
            check_english_labels(window, cell, &["cmd-close-stay", "cmd-close-leave"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-close-confirm"), cell).await?;
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.perform("close-stay", cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 1).await?;
    let kept = cx.update(|cx| {
        let view = view.read(cx);
        view.model.close_prompt.is_none() && view.model.tabs.iter().any(|tab| tab.id == tab_id)
    });
    ensure!(kept, "{stem}: 取消关闭后表页签或确认状态异常");
    Ok(())
}

async fn result_source_draft_change(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let sql = "SELECT id, label FROM orders;";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", sql);
        });
    });
    ux_render(window, cx, 2).await?;
    cx.update(|cx| view.update(cx, |view, cx| view.perform("execute-query", cx)));
    let done = crate::app::shell::tests::t9_poll(cx, 15000, |cx| {
        cx.update(|cx| {
            let pane = view.read(cx).query().read(cx);
            pane.executed() && !pane.running()
        })
    })
    .await;
    ensure!(done, "{stem}: 准备结果来源的查询没有完成：{}", cx.update(|cx| view.read(cx).query_note(cx)));
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            let pane = view.query().clone();
            pane.update(cx, |pane, cx| {
                let mut statement = ux_statement(
                    sql,
                    Some("SELECT id, label FROM orders LIMIT 101;"),
                    &["id", "label"],
                    vec![vec!["1", "order-1"], vec!["2", "order-2"]],
                );
                statement.truncated = true;
                pane.plant_run(vec![statement], cx);
            });
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    let tab_id = cx.update(|cx| view.read(cx).model.active_tab.clone()).ok_or_else(|| format!("{stem}: 没有查询页签"))?;
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model.set_query_target(&tab_id, Some("shop-main".into()), Some("shop-main".into()), Some("archive".into()), Some("sqlite".into()));
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let source = window.find("query-context-source").label().unwrap_or_default().to_string();
            ensure!(source.contains("archive") && source.contains("shop-main"), "{stem}: 结果来源未提示当前目标变化：{source}");
            ensure!(window.try_find("query-load-more").is_none(), "{stem}: 换库后仍可在新目标上加载更多");
            let reason = window.find("query-load-more-reason").label().unwrap_or_default().to_string();
            ensure!(!reason.is_empty(), "{stem}: 换库后加载更多缺少不可用原因");
            check_english_labels(window, cell, &["query-context-source", "query-load-more-reason"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-source-changed"), cell).await?;

    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model.set_query_target(&tab_id, Some("shop-main".into()), Some("shop-main".into()), Some("main".into()), Some("sqlite".into()));
            view.settle(cx);
            view.query().update(cx, |pane, _cx| pane.request_focus());
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    let focused = window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            view.read(cx).query_editor_focused(window, cx)
        })
        .map_err(|error| error.to_string())?;
    if !focused {
        window
            .update(cx, |_, window, cx| {
                window.click("query-editor", cx);
                window.render_frame(cx);
                Ok::<_, String>(())
            })
            .map_err(|error| error.to_string())??;
    }
    window
        .update(cx, |_, window, cx| {
            window.input(" ", cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.settle(cx);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    let expected_hint = crate::i18n::text(cell.locale_enum(), "query.context.draftChanged");
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let hint = window
                .try_find("query-context-draft-changed")
                .ok_or_else(|| format!("{stem}: 草稿变化后没有显示提示"))?;
            ensure!(hint.visible(), "{stem}: 草稿变化提示不可见");
            let label = hint.label().unwrap_or_default().to_string();
            ensure!(label == expected_hint, "{stem}: 草稿变化提示文案不对：{label}");
            check_english_labels(window, cell, &["query-context-draft-changed"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-draft-changed"), cell).await
}

async fn connection_password(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model
                .connections
                .rows
                .push(crate::app::shell::tests::record_for("orders-archive", "orders-archive", Engine::Sqlite));
            view.model.connections.status.insert("orders-archive".into(), LinkStatus::Connecting);
            view.model.connections.status.insert("pg-demo".into(), LinkStatus::Failed);
            view.model
                .connections
                .failure_kinds
                .insert("pg-demo".into(), ConnectionFailureKind::MissingPassword);
            view.model.shell.sidebar_open = true;
            open_query(view, cx, "demo-uat", "demo-uat", "main", "sqlite", "SELECT id, name FROM customers;");
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    let expected_password = if cell.locale == "en" { "Password required" } else { "需要密码" };
    let expected_connecting = if cell.locale == "en" { "Connecting" } else { "正在连接" };
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("sidebar").visible(), "{stem}: 侧栏不可见");
            let state = window.find("side-state-pg-demo").label().unwrap_or_default().to_string();
            ensure!(state.contains(expected_password), "{stem}: 连接状态未区分缺密码：{state}");
            let connecting = window.find("side-state-orders-archive").label().unwrap_or_default().to_string();
            ensure!(connecting.contains(expected_connecting), "{stem}: 连接状态未显示待连接：{connecting}");
            ensure!(window.find("side-readonly-demo-uat").visible(), "{stem}: 只读连接行缺少只读标记");
            ensure!(window.find("context-readonly").visible(), "{stem}: 上下文栏缺少只读标记");
            check_english_labels(window, cell, &["side-state-pg-demo", "side-state-orders-archive", "context-readonly"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-states"), cell).await?;

    let tabs_before = cx.update(|cx| {
        view.read(cx)
            .model
            .tabs
            .iter()
            .map(|tab| (tab.id.clone(), tab.draft.clone()))
            .collect::<Vec<_>>()
    });
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model.connections.selected = Some("pg-demo".into());
            view.model.open_password_prompt("pg-demo", false);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("password-prompt").visible(), "{stem}: 密码框不可见");
            let trap = view.read(cx).dialog_focus.clone();
            ensure!(trap.contains_focused(window, cx), "{stem}: 密码框焦点不在陷阱内");
            ensure!(window.find("cmd-password-cancel").visible() && window.find("cmd-password-save").visible(), "{stem}: 密码框缺少动作");
            check_english_labels(window, cell, &["password-prompt", "cmd-password-cancel", "cmd-password-save"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-password"), cell).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    let after = cx.update(|cx| {
        let view = view.read(cx);
        (
            view.model.password_prompt.is_none(),
            view.model
                .tabs
                .iter()
                .map(|tab| (tab.id.clone(), tab.draft.clone()))
                .collect::<Vec<_>>(),
        )
    });
    ensure!(after.0, "{stem}: Esc 没有取消密码框");
    ensure!(after.1 == tabs_before, "{stem}: 取消密码框不应修改页签");
    Ok(())
}

async fn search_panel(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    fixture: &UxFixture,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let seeded = cx.update(|cx| {
        view.update(cx, |view, cx| {
            let result = seed_search(view, fixture);
            cx.notify();
            result
        })
    });
    seeded?;
    ux_render(window, cx, 2).await?;
    let expected_kind = if cell.locale == "en" { "Tables" } else { "表" };
    let expected_failure = if cell.locale == "en" { "Permission denied" } else { "权限不足" };
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let sidebar = window.find("sidebar").bounds();
            let panel = window.find("sidebar-search-panel").bounds();
            let hit0 = window.find("search-hit-s:0").bounds();
            let hit1 = window.find("search-hit-s:1").bounds();
            let viewport = window.viewport_size();
            ensure!(
                inside_bounds(panel, sidebar)
                    && f32::from(panel.right()) <= f32::from(viewport.width) + 0.5
                    && f32::from(hit1.right()) <= f32::from(sidebar.right()) + 0.5
                    && f32::from(hit0.top()) <= f32::from(hit1.bottom()) + 1.0,
                "{stem}: 搜索面板或命中行越出侧栏/窗口"
            );
            let summary = window.find("sidebar-search-summary").label().unwrap_or_default().to_string();
            let coverage = window.find("sidebar-search-coverage").label().unwrap_or_default().to_string();
            let hit_label = window.find("search-hit-s:1").label().unwrap_or_default().to_string();
            let type_label = window.find("search-hit-kind-s:0").label().unwrap_or_default().to_string();
            ensure!(!summary.is_empty() && !coverage.is_empty(), "{stem}: 搜索摘要或覆盖说明为空");
            ensure!(hit_label.contains("order_id") && hit_label.contains("shop-main / shop / public / orders / order_id"), "{stem}: 列命中缺少类型与完整路径：{hit_label}");
            ensure!(type_label == expected_kind, "{stem}: 命中类型未按语言呈现：{type_label}");
            let failure = window.find("search-failure-s:0").label().unwrap_or_default().to_string();
            ensure!(failure.contains(expected_failure), "{stem}: 失败原因未本地化：{failure}");
            ensure!(window.try_find("search-failure-raw-s:0").is_some(), "{stem}: 失败原文不可选");
            ensure!(window.try_find("search-unsearched-s:0").is_some(), "{stem}: 未覆盖范围未列出");
            check_english_labels(
                window,
                cell,
                &[
                    "sidebar-search-summary",
                    "sidebar-search-coverage",
                    "search-hit-s:1",
                    "search-hit-kind-s:0",
                    "search-failure-s:0",
                ],
                stem,
            )?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await
}

async fn focus_target_tabs(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let (first, second) = cx.update(|cx| {
        view.update(cx, |view, cx| {
            let first = open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", "SELECT id, label FROM orders;");
            let second = open_query(view, cx, "demo-uat", "demo-uat", "main", "sqlite", "SELECT id, name FROM customers;");
            view.model.activate_item(&second);
            view.settle(cx);
            cx.notify();
            (first, second)
        })
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.click("context-bar-target", cx);
            window.render_frame(cx);
            ensure!(window.find("query-target-popover").visible(), "{stem}: 点击上下文目标未打开目标选择器");
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-target"), cell).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
            window.render_frame(cx);
            ensure!(window.try_find("query-target-popover").is_none(), "{stem}: Esc 未关闭目标选择器");
            window.click(gpui_kit::SharedString::from(format!("tab-{first}")), cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    let active = cx.update(|cx| view.read(cx).model.active_tab.clone());
    ensure!(active.as_deref() == Some(first.as_str()), "{stem}: 点击页签未切换到第一页签（当前 {active:?}，第二 {second}）");
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("tab-bar").visible(), "{stem}: 页签栏不可见");
            window.press("tab", cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, &format!("{stem}-tabs"), cell).await
}

async fn focus_search_results(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    fixture: &UxFixture,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let seeded = cx.update(|cx| {
        view.update(cx, |view, cx| {
            let result = seed_search(view, fixture);
            cx.notify();
            result
        })
    });
    seeded?;
    cx.update(|cx| view.update(cx, |view, cx| view.perform("explorer-search", cx)));
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.click("field-ObjectSearch", cx);
            window.render_frame(cx);
            window.press("down", cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    let selected = cx.update(|cx| view.read(cx).model.object_search.sidebar.selected_index());
    ensure!(selected == 1, "{stem}: 方向键没有选择搜索命中：{selected}");
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("sidebar-search-panel").visible(), "{stem}: 搜索面板不可见");
            ensure!(window.find("search-hit-s:1").visible(), "{stem}: 搜索命中不可见");
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.press("enter", cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    let kind = cx.update(|cx| view.read(cx).model.active_tab().map(|tab| tab.kind));
    ensure!(kind == Some(WorkItemKind::Table), "{stem}: 列命中 Enter 没有打开表数据：{kind:?}");
    Ok(())
}

async fn focus_error_details(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let _raw = prepare_rich_error(cx, window, view, stem).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.click(("sql-error-lens-chip", 0usize), cx);
            window.render_frame(cx);
            ensure!(window.find("sql-error-detail-bar").visible(), "{stem}: 编辑器摘要条不可见");
            ensure!(window.try_find(("sql-error-detail-details", 0usize)).is_some(), "{stem}: 查看详情动作不可聚焦");
            window.click(("sql-error-detail-details", 0usize), cx);
            window.render_frame(cx);
            window.render_frame(cx);
            let focused = window.focused(cx);
            let editor = view.read(cx).query_editor_focused(window, cx);
            ensure!(focused.is_some(), "{stem}: 查看详情后焦点没有进入诊断");
            ensure!(!editor, "{stem}: 查看详情后焦点仍停在编辑器");
            Ok::<_, String>((focused,))
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let before = window.focused(cx);
            window.focus_next(cx);
            window.render_frame(cx);
            let after = window.focused(cx);
            let still_editor = view.read(cx).query_editor_focused(window, cx);
            ensure!(before.is_some() && after.is_some(), "{stem}: 诊断内 Tab 后焦点丢失");
            ensure!(before != after, "{stem}: 诊断内 Tab 没有移动焦点");
            ensure!(!still_editor, "{stem}: 诊断内 Tab 把焦点送回编辑器");
            window.press("escape", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            ensure!(view.read(cx).query_editor_focused(window, cx), "{stem}: Esc 关闭详情后焦点没有回到编辑器");
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    Ok(())
}

async fn focus_password_trap(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", "SELECT 1;");
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    let tabs_before = cx.update(|cx| {
        view.read(cx)
            .model
            .tabs
            .iter()
            .map(|tab| (tab.id.clone(), tab.kind, tab.draft.clone()))
            .collect::<Vec<_>>()
    });
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            view.model.connections.selected = Some("pg-demo".into());
            view.model.open_password_prompt("pg-demo", false);
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("password-prompt").visible(), "{stem}: 密码框没有打开");
            let trap = view.read(cx).dialog_focus.clone();
            ensure!(trap.contains_focused(window, cx), "{stem}: 打开后焦点不在密码框内");
            for round in 0..10 {
                window.press("tab", cx);
                ensure!(trap.contains_focused(window, cx), "{stem}: 第 {round} 次 Tab 逃出密码框");
                window.press("shift-tab", cx);
                ensure!(trap.contains_focused(window, cx), "{stem}: 第 {round} 次 Shift+Tab 逃出密码框");
            }
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    let facts = cx.update(|cx| {
        let view = view.read(cx);
        (
            view.model.password_prompt.is_none(),
            view.model.connect_intents.is_empty(),
            view.model.tabs.iter().map(|tab| (tab.id.clone(), tab.kind, tab.draft.clone())).collect::<Vec<_>>(),
        )
    });
    ensure!(facts.0, "{stem}: Esc 没有取消密码框");
    ensure!(facts.1, "{stem}: 取消密码框后仍排了连接");
    ensure!(facts.2 == tabs_before, "{stem}: 取消密码框修改了页签");
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(view.read(cx).query_editor_focused(window, cx), "{stem}: 取消密码框后焦点没有回到编辑器");
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    Ok(())
}

async fn focus_result_actions(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let sql = "SELECT id, label FROM orders;";
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", sql);
            let pane = view.query().clone();
            pane.update(cx, |pane, cx| {
                let mut statement = ux_statement(sql, None, &["id", "label"], vec![vec!["1", "order-1"], vec!["2", "order-2"]]);
                statement.truncated = true;
                pane.plant_run(vec![statement], cx);
            });
            view.settle(cx);
            view.query().update(cx, |pane, _cx| pane.request_focus());
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            let load_more = window
                .try_find("query-load-more")
                .ok_or_else(|| format!("{stem}: 结果区缺少加载更多动作"))?;
            let more = window
                .try_find("query-results-more")
                .ok_or_else(|| format!("{stem}: 结果区缺少更多操作"))?;
            ensure!(load_more.visible() && load_more.role() == Some(gpui_kit::Role::Button), "{stem}: 加载更多不是可达按钮");
            ensure!(more.visible() && more.role() == Some(gpui_kit::Role::Button), "{stem}: 更多结果操作不是可达按钮");
            ensure!(more.label().is_some_and(|label| !label.is_empty()), "{stem}: 更多结果操作缺少可访问名称");
            ensure!(view.read(cx).query_editor_focused(window, cx), "{stem}: 初始焦点不在编辑器");
            window.focus_next(cx);
            window.render_frame(cx);
            ensure!(window.focused(cx).is_some(), "{stem}: 结果区 Tab 后焦点丢失");
            ensure!(!view.read(cx).query_editor_focused(window, cx), "{stem}: Tab 没有从编辑器进入其它控件");
            check_english_labels(window, cell, &["query-load-more", "query-results-more"], stem)?;
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await
}

async fn focus_secondary_return(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", "SELECT 1;");
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(view.read(cx).query_editor_focused(window, cx), "{stem}: 起始焦点不在编辑器");
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    cx.update(|cx| view.update(cx, |view, cx| view.perform("settings", cx)));
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.find("settings-page").visible(), "{stem}: 设置二级页不可见");
            window.click("settings-back", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    let facts = cx.update(|cx| {
        let view = view.read(cx);
        (view.model.shell.page, view.model.tabs.len())
    });
    ensure!(facts.0 == crate::app::AppPage::Workspace, "{stem}: 没有返回工作区：{:?}", facts.0);
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(view.read(cx).query_editor_focused(window, cx), "{stem}: 从二级页返回后焦点没有回到可见控件");
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await
}

async fn focus_overlay_sidebar(
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", "SELECT 1;");
            view.model.shell.sidebar_open = true;
            cx.notify();
        });
    });
    ux_render(window, cx, 2).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(window.try_find("sidebar-overlay").is_some(), "{stem}: 640 窄窗侧栏不是覆盖层");
            let scrim = window.find("sidebar-scrim");
            ensure!(scrim.visible(), "{stem}: 覆盖侧栏遮罩不可见");
            let nav = view.read(cx).nav_focus.clone();
            window.focus(&nav, cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    ux_shot(window, cx, out, stem, cell).await?;
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            window.click("sidebar-scrim", cx);
            window.render_frame(cx);
            window.render_frame(cx);
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    let closed = cx.update(|cx| !view.read(cx).model.shell.sidebar_open);
    ensure!(closed, "{stem}: 点击遮罩没有关闭覆盖侧栏");
    window
        .update(cx, |_, window, cx| {
            window.render_frame(cx);
            ensure!(view.read(cx).query_editor_focused(window, cx), "{stem}: 关闭覆盖侧栏后焦点没有回到编辑器");
            Ok::<_, String>(())
        })
        .map_err(|error| error.to_string())??;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_scenario(
    kind: Scenario,
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    fixture: &UxFixture,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    match kind {
        Scenario::SqlSelection => sql_selection(cx, window, view, out, stem, cell).await,
        Scenario::WorkspaceTabs => render_workspace_surface(cx, window, view, out, stem, cell).await,
        Scenario::ConnectionPassword => connection_password(cx, window, view, out, stem, cell).await,
        Scenario::SearchPanel => search_panel(cx, window, view, fixture, out, stem, cell).await,
        Scenario::QueryResultsMessages => query_results_messages(cx, window, view, out, stem, cell).await,
        Scenario::QueryErrorDiagnostic => error_diagnostic(cx, window, view, out, stem, cell).await,
        Scenario::QueryCancelSummary => query_cancel_summary(cx, window, view, out, stem, cell).await,
        Scenario::TableStagedCommitClose => table_staged_commit_close(cx, window, view, out, stem, cell).await,
        Scenario::ResultSourceDraftChange => result_source_draft_change(cx, window, view, out, stem, cell).await,
        Scenario::Surface(surface) => match surface {
            "workspace" => render_workspace_surface(cx, window, view, out, stem, cell).await,
            "query" => render_query_surface(cx, window, view, out, stem, cell).await,
            "search" => search_panel(cx, window, view, fixture, out, stem, cell).await,
            "table" => table_surface(cx, window, view, out, stem, cell).await,
            "error" => error_surface(cx, window, view, out, stem, cell).await,
            other => Err(format!("未知验证表面：{other}")),
        },
        Scenario::FocusTargetTabs => focus_target_tabs(cx, window, view, out, stem, cell).await,
        Scenario::FocusSearchResults => focus_search_results(cx, window, view, fixture, out, stem, cell).await,
        Scenario::FocusErrorDetails => focus_error_details(cx, window, view, out, stem, cell).await,
        Scenario::FocusPasswordTrap => focus_password_trap(cx, window, view, out, stem, cell).await,
        Scenario::FocusResultActions => focus_result_actions(cx, window, view, out, stem, cell).await,
        Scenario::FocusSecondaryReturn => focus_secondary_return(cx, window, view, out, stem, cell).await,
        Scenario::FocusOverlaySidebar => focus_overlay_sidebar(cx, window, view, out, stem, cell).await,
        Scenario::Page(name) => pages::run(name, cx, window, view, fixture, out, stem, cell).await,
    }
}

async fn run_case(
    cx: &mut gpui_kit::AsyncApp,
    fixture: &UxFixture,
    out: &Path,
    stem: &str,
    cell: UxCell,
    kind: Scenario,
) -> Result<u32, String> {
    let before = UX_FILES.load(Ordering::Relaxed) as u32;
    let outcome = std::panic::AssertUnwindSafe(async {
        let (window, view) = cx.update(|cx| crate::app::shell::tests::t9_open_window(cx, Arc::clone(&fixture.services), cell.width, cell.height));
        cx.update(|cx| {
            view.update(cx, |view, cx| {
                seed_model(view, fixture);
                cx.notify();
            });
        });
        apply_cell(cx, &view, cell).await?;
        crate::app::shell::tests::t9_resize(window, cx, cell.width, cell.height).await;
        let rendered = window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                let metrics = view.read(cx).metrics();
                let status_h = window.find("status").bounds().size.height;
                (cx.theme().is_dark(), view.read(cx).model.viewport_width, metrics, status_h)
            })
            .map_err(|error| error.to_string())?;
        ensure!(rendered.0 == cell.dark, "{stem}: 明暗模式没有落到绘制主题");
        ensure!(
            rendered.1 == cell.width as i32,
            "{stem}: 实际视口宽度 {} 与目标宽度 {} 不符",
            rendered.1,
            cell.width
        );
        let expected_density = match cell.density {
            "compact" => crate::app::Density::Compact,
            "relaxed" => crate::app::Density::Relaxed,
            _ => crate::app::Density::Standard,
        }
        .metrics();
        ensure!(rendered.2 == expected_density, "{stem}: 渲染密度指标没有切到 {}", cell.density);
        let font = cx.update(|cx| view.read(cx).model.settings.to_settings().editor_font);
        ensure!(cell.density != "default" || font == 14, "{stem}: 新安装的编辑器字号是 {font}");
        let status_height_ok = (f32::from(rendered.3) - expected_density.status_h).abs() <= 0.75;
        ensure!(
            status_height_ok,
            "{stem}: 实际状态栏高度 {} 与 {} 密度不符（期望 {}）",
            f32::from(rendered.3),
            cell.density,
            expected_density.status_h
        );
        let result = run_scenario(kind, cx, window, &view, fixture, out, stem, cell).await;
        let _ = window.update(cx, |_, window, _| window.remove_window());
        result
    })
    .catch_unwind()
    .await;
    match outcome {
        Ok(Ok(())) => Ok(UX_FILES.load(Ordering::Relaxed) as u32 - before),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("用例 panic".to_owned()),
    }
}

fn base_scenario_list() -> [(&'static str, Scenario, u32); 9] {
    [
        ("workspace-tabs-target", Scenario::WorkspaceTabs, 1),
        ("sql-selection", Scenario::SqlSelection, 1),
        ("connection-password-readonly", Scenario::ConnectionPassword, 2),
        ("object-search-panel", Scenario::SearchPanel, 1),
        ("query-results-messages", Scenario::QueryResultsMessages, 2),
        ("query-error-diagnostic", Scenario::QueryErrorDiagnostic, 2),
        ("query-cancel-summary", Scenario::QueryCancelSummary, 1),
        ("table-staged-commit-close", Scenario::TableStagedCommitClose, 3),
        ("result-source-draft-change", Scenario::ResultSourceDraftChange, 2),
    ]
}

#[test]
#[ignore = "native UX matrix: hidden window + real renderer; run explicitly with --ignored"]
fn workspace_core_ux_offscreen_matrix() {
    let _interface_locale = crate::i18n::ThreadInterfaceLocaleGuard::new();
    let out = PathBuf::from(std::env::var("RILLSQL_UX_OUT").expect("RILLSQL_UX_OUT"));
    std::fs::create_dir_all(&out).expect("output dir");
    let data = std::env::var("RILLSQL_UX_DATA").map(PathBuf::from).unwrap_or_else(|_| {
        let public = std::env::var_os("PUBLIC").unwrap_or_else(|| {
            panic!("RILLSQL_UX_DATA 未设置，且 %PUBLIC% 不存在：隔离数据目录必须显式给出，不能退到当前目录")
        });
        PathBuf::from(public)
            .join("rillsql-ux-matrix")
            .join(format!("run-{}", uuid::Uuid::new_v4().simple()))
    });
    if data.exists() && std::fs::read_dir(&data).map(|mut entries| entries.next().is_some()).unwrap_or(false) {
        panic!("隔离数据目录必须为空：{}", data.display());
    }
    std::fs::create_dir_all(&data).expect("data dir");
    std::fs::write(data.join(".rillsql-ux-matrix-isolated"), b"isolated\n").expect("isolated marker");
    let marker = data.join(".rillsql-ux-matrix-isolated");
    let only = std::env::var("RILLSQL_UX_ONLY").ok();

    let fixture = ux_fixture(&data);
    let page_fixture = pages::fixture(&data);
    // None 表示矩阵没有跑到结尾：事件循环提前结束也算失败，不会当成零失败通过。
    let failures = Arc::new(Mutex::new(None::<Vec<String>>));
    let failures_sink = Arc::clone(&failures);
    let out_for_run = out.clone();
    let only_for_run = only.clone();
    let app = gpui_platform::application().with_assets(gpui_kit::assets::AllAssets);
    app.run(move |cx| {
        gpui_kit::init(cx);
        cx.spawn(async move |cx| {
            // 保活窗口：最后一个窗口关闭时 GPUI 事件循环会结束，用例窗口逐个关闭后仍需继续。
            let (keepalive_window, keepalive_view) =
                cx.update(|cx| crate::app::shell::tests::t9_open_window(cx, Arc::clone(&fixture.services), 320., 240.));
            let mut failures: Vec<String> = Vec::new();
            let mut report_lines: Vec<String> = Vec::new();
            let mut scenarios = 0u32;
            let mut passed = 0u32;
            let mut shots = 0u32;
            let mut record = |stem: String, expected: u32, result: Result<u32, String>, report_lines: &mut Vec<String>| -> u32 {
                scenarios += 1;
                match result {
                    Ok(count) => {
                        if expected > 0 && count != expected {
                            let message = format!("{stem}: 截图数 {count} 与期望 {expected} 不符");
                            eprintln!("UX FAIL {message}");
                            failures.push(message);
                            report_lines.push(format!("FAIL {stem} shots={count} expected={expected}"));
                            count
                        } else {
                            passed += 1;
                            shots += count;
                            println!("UX PASS {stem} shots={count}");
                            report_lines.push(format!("PASS {stem} shots={count}"));
                            count
                        }
                    }
                    Err(error) => {
                        eprintln!("UX FAIL {stem}: {error}");
                        failures.push(format!("{stem}: {error}"));
                        report_lines.push(format!("FAIL {stem}: {error}"));
                        0
                    }
                }
            };
            let skip = |stem: &str| only_for_run.as_deref().is_some_and(|filter| !filter.split('|').any(|part| stem.contains(part)));

            let cells = base_cells();
            for cell in &cells {
                for (name, kind, expected) in base_scenario_list() {
                    let stem = format!("ux-base-{name}_{}", cell.tag());
                    if skip(&stem) {
                        continue;
                    }
                    println!("UX RUN {stem}");
                    let result = run_case(cx, &fixture, &out_for_run, &stem, *cell, kind).await;
                    let _ = record(stem, expected, result, &mut report_lines);
                }
            }

            for preset in ThemePreset::ALL {
                let cells = representative_cells(preset, "standard");
                for (cell, surface) in theme_or_density_surfaces(&cells) {
                    let stem = format!("ux-theme-{surface}_{}", cell.tag());
                    if skip(&stem) {
                        continue;
                    }
                    println!("UX RUN {stem}");
                    let result = run_case(cx, &fixture, &out_for_run, &stem, cell, Scenario::Surface(surface)).await;
                    let _ = record(stem, 1, result, &mut report_lines);
                }
            }

            for density in ["compact", "standard", "relaxed"] {
                let cells = representative_cells(ThemePreset::Studio, density);
                for (cell, surface) in theme_or_density_surfaces(&cells) {
                    let stem = format!("ux-density-{surface}_{}", cell.tag());
                    if skip(&stem) {
                        continue;
                    }
                    println!("UX RUN {stem}");
                    let result = run_case(cx, &fixture, &out_for_run, &stem, cell, Scenario::Surface(surface)).await;
                    let _ = record(stem, 1, result, &mut report_lines);
                }
            }

            for cell in focus_cells() {
                for (name, kind, expected) in focus_scenarios(cell) {
                    let stem = format!("ux-focus-{name}_{}", cell.tag());
                    if skip(&stem) {
                        continue;
                    }
                    println!("UX RUN {stem}");
                    let result = run_case(cx, &fixture, &out_for_run, &stem, cell, kind).await;
                    let _ = record(stem, expected, result, &mut report_lines);
                }
            }

            for cell in pages::cells() {
                for (name, _) in pages::SCENES {
                    let stem = format!("ux-page-{name}_{}", cell.tag());
                    if skip(&stem) {
                        continue;
                    }
                    println!("UX RUN {stem}");
                    let result = run_case(cx, &page_fixture, &out_for_run, &stem, cell, Scenario::Page(name)).await;
                    let _ = record(stem, 1, result, &mut report_lines);
                }
            }

            for cell in pages::split_cells() {
                for (name, _) in pages::SPLIT_SCENES {
                    let stem = format!("ux-{name}_{}", cell.tag());
                    if skip(&stem) {
                        continue;
                    }
                    println!("UX RUN {stem}");
                    let result = run_case(cx, &page_fixture, &out_for_run, &stem, cell, Scenario::Page(name)).await;
                    let _ = record(stem, 1, result, &mut report_lines);
                }
            }

            // 全新安装：不下发密度与字号，确认默认值就是标准密度、14 号编辑器字体。
            for dark in [false, true] {
                let cell = UxCell { locale: "zh", width: 1360., height: 900., density: "default", preset: ThemePreset::Studio, dark };
                for name in pages::FRESH_SCENES {
                    let stem = format!("ux-fresh-{name}_{}", cell.tag());
                    if skip(&stem) {
                        continue;
                    }
                    println!("UX RUN {stem}");
                    let result = run_case(cx, &page_fixture, &out_for_run, &stem, cell, Scenario::Page(name)).await;
                    let _ = record(stem, 1, result, &mut report_lines);
                }
            }

            let files = UX_FILES.load(Ordering::Relaxed);
            let page_runs = (pages::cells().len() * pages::SCENES.len() + pages::split_cells().len() * pages::SPLIT_SCENES.len() + 2 * pages::FRESH_SCENES.len()) as u32;
            let base_count = base_scenario_list().len();
            let base_shots: u32 = base_scenario_list().iter().map(|(_, _, count)| count).sum();
            let expected_scenarios = (base_cells().len() * base_count) as u32 + 32 + 24 + 26 + page_runs;
            let expected_shots = base_cells().len() as u32 * base_shots + 32 + 24 + 30 + page_runs;
            if let Some(filter) = only_for_run.as_deref().filter(|_| scenarios == 0) {
                failures.push(format!("RILLSQL_UX_ONLY={filter} 没有匹配任何场景"));
            }
            if only_for_run.is_none() {
                if scenarios != expected_scenarios {
                    failures.push(format!("场景运行次数不对：{scenarios}，期望 {expected_scenarios}"));
                }
                if shots != expected_shots {
                    failures.push(format!("截图运行次数不对：{shots}，期望 {expected_shots}"));
                }
                if files != shots as usize {
                    failures.push(format!("写出的 PNG 数量不对：{files}，期望 {shots}"));
                }
                let png_count = std::fs::read_dir(&out_for_run)
                    .map(|entries| {
                        entries
                            .filter_map(|entry| entry.ok())
                            .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("png"))
                            .count()
                    })
                    .unwrap_or(0);
                if png_count != files {
                    failures.push(format!("输出目录 PNG 文件数 {png_count} 与写出计数 {files} 不一致"));
                }
            }
            println!("UX COUNT scenarios={scenarios} passed={passed} shots={shots} files={files} failures={}", failures.len());
            for failure in &failures {
                println!("UX FAILURE {failure}");
            }

            let mut report = String::new();
            report.push_str("# Native UX verification matrix report\n\n");
            report.push_str("Evidence kind: real Windows GPUI renderer, hidden window (`show: false`, `focus: false`), synthetic in-window events, offscreen `render_to_image` pixels written as PNG and read back for parity. No desktop focus, system keyboard/mouse, or real screen capture.\n\n");
            report.push_str("Fixture: isolated SQLite files + synthetic data with generic names only (`shop-main`, `demo-uat`, `pg-demo`, `customers`, `orders`, `order-1`...).\n\n");
            report.push_str(&format!("Matrix: base 4 widths (640/760/900/1360) x 2 locales (zh/en) = 8 cells x {base_count} scenarios; 4 themes x 4 representative cells (1360/760 zh/en, light/dark) x 5 representative surfaces; 3 densities x 4 representative cells x 5 representative surfaces; focus/keyboard matrix in 4 cells (zh/en, compact/standard); page baseline {} scenes x {} cells (1360 zh light/dark, 760 en dark, 640 zh light) on in-process SQLite files and loopback Redis/MongoDB stand-ins.\n\n", pages::SCENES.len(), pages::cells().len()));
            report.push_str(&format!(
                "Counts: scenarios={scenarios} passed={passed} shots={shots} files={files} failures={}\n\n",
                failures.len()
            ));
            report.push_str("## Scenarios\n");
            for line in &report_lines {
                report.push_str(&format!("- {line}\n"));
            }
            if !failures.is_empty() {
                report.push_str("\n## Failures\n");
                for failure in &failures {
                    report.push_str(&format!("- {failure}\n"));
                }
            }
            if let Err(error) = std::fs::write(out_for_run.join("report.md"), report) {
                eprintln!("UX FAIL 无法写入报告：{error}");
                failures.push(format!("无法写入报告：{error}"));
            }
            // 保活窗口一关事件循环就可能结束，结果必须先交出去。
            *failures_sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(failures);
            // 关闭合成连接与查询历史连接，让隔离数据文件的句柄释放后再清理目录；保活窗口最后关。
            for fixture in [&fixture, &page_fixture] {
                for id in fixture.connected {
                    fixture.services.connections.disconnect(id);
                }
                let old_history = {
                    let mut guard = fixture.services.query.lock_history_for_test().await;
                    guard.take()
                };
                drop(old_history);
            }
            drop(fixture);
            drop(page_fixture);
            crate::app::shell::tests::t9_wait(cx, 80).await;
            drop(keepalive_view);
            let _ = keepalive_window.update(cx, |_, window, _| window.remove_window());
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    let failures = failures
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
        .unwrap_or_else(|| vec!["矩阵没有跑到结尾，事件循环提前结束".to_owned()]);
    if marker.exists() {
        for _ in 0..40 {
            if !data.exists() {
                break;
            }
            let _ = std::fs::remove_dir_all(&data);
            if !data.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if let Some(parent) = data.parent().filter(|parent| parent.ends_with("rillsql-ux-matrix")) {
            let _ = std::fs::remove_dir(parent);
        }
    }
    assert!(
        failures.is_empty(),
        "原生离屏验证矩阵有 {} 个失败：{}",
        failures.len(),
        failures.join(" | ")
    );
}

/// 其余页面的离屏场景：欢迎、连接、概览、结构、对象编辑、关系图、对比、历史、管理、Redis、MongoDB、
/// 命令面板、快捷键面板与设置各分区，另有接近样稿的多列多行查询与表数据。
///
/// 数据全部来自隔离目录里的 SQLite 文件，以及本进程在 127.0.0.1 随机端口上应答的 Redis / MongoDB 替身，
/// 不需要真实服务器。MySQL、PostgreSQL 专有的内容（例程、事件、序列）直接装进会话状态。
pub(in crate::app::shell) mod pages {
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};

use mongodb::bson::{doc, Bson, Document};

use super::*;
use crate::app::shell::model::DraftField;
use crate::app::shell::tests::{t9_plan_statement, t9_wait};
use crate::app::views::admin::{EventChoice, SequenceChoice};
use crate::app::views::object_editor::EditorRequest;
use crate::app::views::overview::OverviewLoad;
use crate::app::views::structure::Section;
use crate::catalog::hierarchy::{connection_node_id, database_node_id, group_node_id};
use crate::catalog::model::ObjectKind;
use crate::catalog::objects::ObjectDetail;
use crate::connections::model::TlsMode;

const ORDERS_SPEC: &str = "shop-main|shop-main|main||orders|sqlite|dev";
const CUSTOMERS_SPEC: &str = "shop-main|shop-main|main||customers|sqlite|dev";
const SHOP_SCOPE: &str = "shop-main|shop-main|main||main|sqlite|dev";
const CITY_SQL: &str = "-- 近 30 天各城市的成交额\nSELECT c.city, COUNT(*) AS orders, ROUND(SUM(o.amount), 2) AS total,\n       MAX(o.note) AS last_note, MAX(o.created_at) AS last_order_at\nFROM orders o\nJOIN customers c ON c.id = o.customer_id\nWHERE o.created_at >= '2026-11-24'\nGROUP BY c.city\nORDER BY total DESC;";

/// 场景名与必须出现在画面里的控件；每个场景恰好一张图。
pub(super) const SCENES: &[(&str, &[&str])] = &[
    ("welcome-first-run", &["welcome-page", "welcome-card-new-conn"]),
    ("welcome-recent", &["welcome-page", "wide:welcome-work-tabs"]),
    ("connections-list", &["connections-page", "conn-layout-board"]),
    ("connections-board", &["connections-page", "conn-layout-board"]),
    ("connections-list-failed", &["connections-page", "launcher-list-retry"]),
    ("connections-detail", &["connections-page", "conn-detail", "conn-detail-failure", "conn-detail-copy-addr"]),
    ("connections-form", &["conn-modal"]),
    ("overview-objects", &["overview-page", "overview-header"]),
    ("structure-columns", &["structure-pane", "structure-table-head"]),
    ("structure-indexes", &["structure-pane", "structure-table-head"]),
    ("structure-foreign-keys", &["structure-pane", "structure-incoming-fks"]),
    ("structure-ddl", &["structure-pane", "structure-copy-ddl"]),
    ("structure-create", &["structure-pane"]),
    ("object-editor-procedure", &["object-editor-header", "object-editor-body"]),
    ("object-editor-event", &["object-editor-header"]),
    ("object-editor-trigger", &["object-editor-header", "object-editor-body"]),
    ("object-editor-load-failed", &["object-editor-header", "object-editor-detail-error"]),
    ("object-editor-recovery", &["object-editor-header", "object-editor-recovery", "object-editor-original-copy"]),
    ("diagram", &["diagram-board"]),
    ("compare-pick", &["compare-back", "compare-sources"]),
    ("compare-structure", &["compare-back", "compare-structure"]),
    ("compare-data", &["compare-back", "compare-data-rows-table"]),
    ("history-runs", &["history-runs", "history-saved"]),
    ("history-saved", &["history-runs", "history-saved"]),
    ("admin-sqlite", &["admin-refresh", "admin-vacuum"]),
    ("admin-postgres", &["admin-refresh", "admin-sequence"]),
    ("admin-preview", &["admin-preview-dialog", "admin-confirm"]),
    ("redis-keys", &["redis-pane", "wide:redis-keys", "redis-value"]),
    ("redis-console", &["redis-pane", "redis-console"]),
    ("redis-confirm", &["redis-pane", "redis-confirm-target"]),
    ("redis-outcome-unknown", &["redis-pane", "redis-write-outcome-unknown"]),
    ("redis-transaction", &["redis-pane", "redis-transaction", "redis-tx-queued", "redis-tx-exec", "redis-tx-discard"]),
    ("redis-transaction-lost", &["redis-pane", "redis-transaction", "redis-tx-ack"]),
    ("redis-transaction-close", &["redis-pane", "transaction-guard-dialog", "tx-guard-rollback"]),
    ("redis-slowlog", &["redis-pane", "redis-diag-slowlog"]),
    ("redis-info", &["redis-pane", "redis-diag-info"]),
    ("redis-bigkeys", &["redis-pane", "redis-diag-bigkeys"]),
    ("redis-clients", &["redis-pane", "redis-diag-clients"]),
    ("redis-pubsub", &["redis-pane", "redis-pubsub-messages"]),
    ("mongo-documents", &["mongo-pane", "mongo-doc-table"]),
    ("mongo-insert", &["mongo-pane"]),
    ("mongo-leave", &["mongo-pane", "mongo-leave"]),
    ("palette-all", &["palette", "palette-list"]),
    ("palette-objects", &["palette", "palette-list"]),
    ("palette-blocked", &["palette", "palette-list"]),
    ("shortcuts", &["palette"]),
    ("settings-appearance", &["settings-page", "settings-group-appearance"]),
    ("settings-data", &["settings-page", "settings-group-data"]),
    ("settings-editor", &["settings-page", "settings-group-snippets"]),
    ("settings-local", &["settings-page"]),
    ("query-blank", &["context-bar", "query-editor"]),
    ("query-results-rich", &["context-bar", "query-grid"]),
    ("query-error", &["context-bar", "query-diagnostic-card"]),
    ("query-plan", &["context-bar"]),
    ("query-collapsed", &["context-bar", "query-editor", "query-results-collapsed"]),
    ("query-transaction", &["context-bar", "transaction-bar", "tx-commit", "tx-rollback", "query-grid"]),
    ("table-rich", &["context-bar", "grid-footer"]),
    ("table-record", &["context-bar", "grid-footer"]),
    ("table-staged", &["context-bar", "grid-staged-summary"]),
    ("table-filtered", &["context-bar", "grid-footer"]),
    ("table-no-match", &["context-bar", "grid-search"]),
    ("exchange-export", &["exchange-export-card"]),
    ("sidebar-shortcuts", &["sidebar", "explorer-heading", "cmd-activity-settings"]),
    ("sidebar-queries", &["sidebar", "sidebar-queries", "sidebar-all-queries"]),
    ("sidebar-history", &["sidebar", "sidebar-history", "cmd-activity-history"]),
    ("sidebar-collapsed", &["top-sidebar", "top-menu", "top-search"]),
];

/// “全新安装”另拍的场景。
pub(super) const FRESH_SCENES: [&str; 2] = ["query-results-rich", "table-rich"];

/// 左右分屏：并排与合并两种画面都要拍到；760 宽放不下两侧，合并成一张卡片。
pub(super) const SPLIT_SCENES: &[(&str, &[&str])] = &[
    ("split-query-table", &["workbench-content"]),
    ("split-query-query", &["workbench-content"]),
    ("split-overview", &["workbench-content", "overview-header"]),
    ("split-transaction", &["workbench-content"]),
    ("split-redis", &["workbench-content"]),
    ("split-mongo", &["workbench-content"]),
    ("split-risk", &["workbench-content", "query-act-cancel-risks"]),
    ("split-shortcut-taken", &["settings-page", "keybinding-unbound-split-move-tab"]),
    ("split-shortcut-help", &["help-unbound-split-move-tab"]),
];

pub(super) fn split_cells() -> [UxCell; 5] {
    let preset = ThemePreset::Studio;
    let cell = |locale, width, dark| UxCell { locale, width, height: 900., density: "standard", preset, dark };
    [cell("zh", 1360., false), cell("zh", 1360., true), cell("zh", 1100., false), cell("en", 1100., true), cell("zh", 760., false)]
}

/// 页面基线格：1360 宽中文深浅色是改造前后的对照图，另两格守住窄窗与英文。
pub(super) fn cells() -> [UxCell; 4] {
    let preset = ThemePreset::Studio;
    [
        UxCell { locale: "zh", width: 1360., height: 900., density: "standard", preset, dark: false },
        UxCell { locale: "zh", width: 1360., height: 900., density: "standard", preset, dark: true },
        UxCell { locale: "en", width: 760., height: 860., density: "standard", preset, dark: true },
        UxCell { locale: "zh", width: 640., height: 820., density: "standard", preset, dark: false },
    ]
}

// ---------------------------------------------------------------- SQLite 夹具

const CITIES: [&str; 9] = ["berlin", "oslo", "york", "lisbon", "kyoto", "austin", "quito", "turin", "ghent"];
const NAMES: [&str; 12] = ["ada", "linus", "grace", "alan", "edsger", "barbara", "donald", "margaret", "ken", "radia", "tim", "frances"];
const PRODUCTS: [(&str, &str, f64); 10] = [
    ("desk lamp", "home", 39.9),
    ("notebook", "office", 6.5),
    ("water bottle", "outdoor", 18.0),
    ("headphones", "audio", 129.0),
    ("backpack", "outdoor", 74.25),
    ("keyboard", "office", 89.0),
    ("coffee mug", "home", 12.75),
    ("wall clock", "home", 45.0),
    ("speaker", "audio", 210.5),
    ("pen set", "office", 15.2),
];

/// 两个库用同一套表；`uat` 少一列、少一张表、多一张表并改了几行，供对比页显示差异。
fn shop_statements(uat: bool) -> Vec<String> {
    let mut sql = vec![
        format!(
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT NOT NULL UNIQUE, city TEXT NOT NULL{}, is_active BOOLEAN NOT NULL DEFAULT 1, created_at DATETIME NOT NULL)",
            if uat { "" } else { ", tier TEXT" }
        ),
        "CREATE TABLE products (id INTEGER PRIMARY KEY, sku TEXT NOT NULL UNIQUE, name TEXT NOT NULL, category TEXT NOT NULL, price DECIMAL(10,2) NOT NULL, stock INTEGER NOT NULL DEFAULT 0)".to_owned(),
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, order_no TEXT NOT NULL UNIQUE, customer_id INTEGER NOT NULL REFERENCES customers(id), status TEXT NOT NULL DEFAULT 'pending', channel TEXT NOT NULL, amount DECIMAL(10,2) NOT NULL, discount DECIMAL(10,2), is_paid BOOLEAN NOT NULL DEFAULT 0, note TEXT, shipped_at DATETIME, created_at DATETIME NOT NULL)".to_owned(),
        "CREATE TABLE order_items (id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL REFERENCES orders(id) ON DELETE CASCADE, product_id INTEGER NOT NULL REFERENCES products(id), quantity INTEGER NOT NULL, unit_price DECIMAL(10,2) NOT NULL)".to_owned(),
        format!("CREATE INDEX idx_orders_customer ON orders(customer_id{})", if uat { "" } else { ", created_at" }),
        "CREATE INDEX idx_orders_status ON orders(status)".to_owned(),
        "CREATE INDEX idx_items_order ON order_items(order_id)".to_owned(),
        "CREATE VIEW v_daily_sales AS SELECT date(created_at) AS day, COUNT(*) AS orders, SUM(amount) AS total FROM orders GROUP BY date(created_at)".to_owned(),
        "CREATE TRIGGER trg_orders_paid AFTER UPDATE OF is_paid ON orders WHEN NEW.is_paid = 1 BEGIN UPDATE orders SET status = 'paid' WHERE id = NEW.id; END".to_owned(),
    ];
    sql.push(if uat {
        "CREATE TABLE coupons (id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, percent INTEGER NOT NULL)".to_owned()
    } else {
        "CREATE TABLE payments (id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL REFERENCES orders(id), method TEXT NOT NULL, amount DECIMAL(10,2) NOT NULL, paid_at DATETIME)".to_owned()
    });
    for index in 0..36usize {
        let (name, city) = (NAMES[index % NAMES.len()], CITIES[index % CITIES.len()]);
        let id = index + 1;
        // uat 库里第 4、9 位客户换了城市：数据对比要有内容可看。
        let city = if uat && matches!(id, 4 | 9) { "porto" } else { city };
        let tier = match (uat, index % 4) {
            (true, _) => String::new(),
            (false, 0) => ", NULL".to_owned(),
            (false, 1) => ", 'gold'".to_owned(),
            (false, _) => ", 'basic'".to_owned(),
        };
        sql.push(format!(
            "INSERT INTO customers VALUES ({id}, '{name}', '{name}{id}@example.test', '{city}'{tier}, {}, '2026-0{}-1{} 09:{:02}:00')",
            i32::from(index % 7 != 0),
            1 + index % 9,
            index % 9,
            index % 60
        ));
    }
    for (index, (name, category, price)) in PRODUCTS.iter().enumerate() {
        sql.push(format!("INSERT INTO products VALUES ({}, 'SKU-{:04}', '{name}', '{category}', {price}, {})", index + 1, index + 1, (index * 37) % 120));
    }
    for index in 0..240usize {
        let id = index + 1;
        let day = 23 - (index / 11) % 23;
        let status = ["paid", "shipped", "pending", "refund", "paid"][index % 5];
        // 客户按非线性步长分配，城市之间的成交额才有高低。
        let customer = (index * 7 + (index % 3) * (index % 4)) % 36 + 1;
        let amount = 24.5 + ((index * 7919) % 48000) as f64 / 100.;
        let note = match index % 6 {
            0 => "'leave at the front desk'",
            3 => "''",
            _ => "NULL",
        };
        let shipped = if index % 5 == 1 { format!("'2026-12-{day:02} 18:{:02}:00'", index % 60) } else { "NULL".to_owned() };
        sql.push(format!(
            "INSERT INTO orders VALUES ({id}, 'SO-2026-{id:05}', {customer}, '{status}', '{}', {amount:.2}, {}, {}, {note}, {shipped}, '2026-12-{day:02} {:02}:{:02}:07')",
            ["web", "app", "store"][index % 3],
            if index % 4 == 0 { "5.00" } else { "NULL" },
            i32::from(index % 5 != 2),
            8 + index % 12,
            (index * 13) % 60
        ));
        sql.push(format!("INSERT INTO order_items VALUES ({id}, {id}, {}, {}, {})", index % 10 + 1, index % 3 + 1, PRODUCTS[index % 10].2));
        if !uat {
            sql.push(format!("INSERT INTO payments VALUES ({id}, {id}, '{}', {amount:.2}, NULL)", ["card", "transfer"][index % 2]));
        }
    }
    sql
}

async fn write_sqlite(path: &Path, statements: Vec<String>) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path).create_if_missing(true))
        .await
        .expect("page fixture pool");
    let mut transaction = pool.begin().await.expect("page fixture transaction");
    for sql in statements {
        // 夹具语句由用例自己拼出，不接收外部输入。
        sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&mut *transaction).await.expect("page fixture statement");
    }
    transaction.commit().await.expect("page fixture commit");
    pool.close().await;
}

pub(super) fn fixture(data: &Path) -> UxFixture {
    let redis_port = serve(serve_redis);
    let mongo_port = serve(serve_mongo);
    let (tx, rx) = std::sync::mpsc::channel();
    let directory = data.join("pages");
    crate::app::views::grid::runtime_for_views().spawn(async move {
        std::fs::create_dir_all(&directory).expect("page fixture dir");
        let shop_file = directory.join("shop-main.sqlite");
        let demo_file = directory.join("demo-uat.sqlite");
        write_sqlite(&shop_file, shop_statements(false)).await;
        write_sqlite(&demo_file, shop_statements(true)).await;
        let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(directory.join("connections.sqlite")))));
        let mut rows = Vec::new();
        for (id, engine, env) in [
            ("shop-main", Engine::Sqlite, "dev"),
            ("demo-uat", Engine::Sqlite, "test"),
            ("cache", Engine::Redis, "dev"),
            ("docs", Engine::Mongodb, "dev"),
            ("pg-demo", Engine::Postgres, "prod"),
            ("mysql-demo", Engine::Mysql, "dev"),
        ] {
            let mut draft = ConnectionDraft::blank(engine);
            draft.id = Some(id.to_owned());
            draft.name = id.to_owned();
            draft.env = env.to_owned();
            draft.save_password = false;
            draft.read_only = id == "demo-uat";
            draft.host = "127.0.0.1".to_owned();
            match engine {
                Engine::Sqlite => {
                    draft.host.clear();
                    draft.file_path = if id == "shop-main" { &shop_file } else { &demo_file }.display().to_string();
                }
                Engine::Redis | Engine::Mongodb => {
                    draft.tls_mode = TlsMode::Off;
                    draft.port = if engine == Engine::Redis { redis_port } else { mongo_port }.to_string();
                }
                _ => {
                    draft.host = format!("{id}.example.test");
                    draft.database = "shop".to_owned();
                    draft.username = "demo_user".to_owned();
                }
            }
            // 画面里的连接行不带随机端口，截图才能前后对照。
            let mut shown = draft.clone();
            shown.port = engine.default_port().map(|port| port.to_string()).unwrap_or_default();
            rows.push(ConnectionRecord {
                saved: crate::connections::model::normalize(&shown, id.to_owned()).expect("page fixture row"),
                ssh_host_key: None,
            });
            services.connections.save(draft, SecretInput::default()).await.map_err(|error| error.message()).expect("save page connection");
            if matches!(engine, Engine::Sqlite | Engine::Redis | Engine::Mongodb) {
                let outcome = services.connections.open(id, SecretInput::default()).await.expect("open page connection");
                assert!(outcome.connected, "{id} 没有连上夹具");
            }
        }
        let _ = tx.send((services, rows));
    });
    let (services, rows) = rx.recv_timeout(std::time::Duration::from_secs(120)).expect("page fixture");
    UxFixture { services, rows, connected: &["shop-main", "demo-uat", "cache", "docs"], history_file: data.join("pages").join("query-history.sqlite") }
}

/// 两个 Redis 与两个 MongoDB 替身，都已连上；分屏的同类页面用例用它读到真实回执。
pub(in crate::app::shell) fn stores(data: &Path) -> Arc<AppServices> {
    let (tx, rx) = std::sync::mpsc::channel();
    let file = data.join("connections.sqlite");
    let ports = [serve(serve_redis), serve(serve_redis), serve(serve_mongo), serve(serve_mongo)];
    crate::app::views::grid::runtime_for_views().spawn(async move {
        let services = Arc::new(AppServices::new(Arc::new(Service::new_for_test(file))));
        for (id, engine, port) in [("redis-west", Engine::Redis, ports[0]), ("redis-east", Engine::Redis, ports[1]), ("mongo-west", Engine::Mongodb, ports[2]), ("mongo-east", Engine::Mongodb, ports[3])] {
            let mut draft = ConnectionDraft::blank(engine);
            draft.id = Some(id.to_owned());
            draft.name = id.to_owned();
            draft.save_password = false;
            draft.host = "127.0.0.1".to_owned();
            draft.port = port.to_string();
            draft.tls_mode = TlsMode::Off;
            services.connections.save(draft, SecretInput::default()).await.map_err(|error| error.message()).expect("save store");
            let outcome = services.connections.open(id, SecretInput::default()).await.expect("open store");
            assert!(outcome.connected, "{id} 没有连上替身");
        }
        let _ = tx.send(services);
    });
    rx.recv_timeout(std::time::Duration::from_secs(120)).expect("stores")
}

/// 历史与已存查询每个场景重写一遍：前面场景真实执行过的语句不会混进画面，时间也固定。
async fn reset_history(fixture: &UxFixture) -> Result<(), String> {
    const RUNS: [(&str, &str, &str, i64, &str); 7] = [
        (CITY_SQL, "shop-main", "ok", 42, "9 行"),
        ("SELECT * FROM orders WHERE status = 'refund' ORDER BY created_at DESC LIMIT 100;", "shop-main", "ok", 11, "48 行"),
        ("SELECT * FROM missing_orders;", "shop-main", "error", 2, "no such table: missing_orders"),
        ("UPDATE products SET stock = stock + 10 WHERE sku = 'SKU-0004';", "shop-main", "ok", 6, "1 行受影响"),
        ("SELECT name, email FROM customers WHERE city = 'york';", "demo-uat", "ok", 5, "4 行"),
        ("SELECT COUNT(*) FROM order_items;", "demo-uat", "cancelled", 1800, "已取消"),
        ("SELECT category, AVG(price) FROM products GROUP BY category;", "shop-main", "ok", 4, "4 行"),
    ];
    const SAVED: [(&str, &str); 3] = [
        ("城市成交额", CITY_SQL),
        ("待发货订单", "SELECT order_no, amount FROM orders WHERE status = 'pending' ORDER BY created_at;"),
        ("库存预警", "SELECT sku, name, stock FROM products WHERE stock < 20;"),
    ];
    let services = Arc::clone(&fixture.services);
    let path = fixture.history_file.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    crate::app::views::grid::runtime_for_views().spawn(async move {
        let work = async {
            // 先经应用入口打开一次，表结构由产品代码建立。
            crate::app::views::history::load_runs(&services).await?;
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path).busy_timeout(std::time::Duration::from_secs(10)))
                .await
                .map_err(|error| error.to_string())?;
            for sql in ["DELETE FROM query_history", "DELETE FROM saved_queries"] {
                sqlx::query(sql).execute(&pool).await.map_err(|error| error.to_string())?;
            }
            for (index, (sql, connection, status, elapsed, summary)) in RUNS.into_iter().enumerate() {
                let started = format!("2026-12-23T{:02}:20:00Z", 18 - index);
                sqlx::query("INSERT INTO query_history (id, sql, connection_id, connection_name, database_name, engine, started_at, finished_at, status, elapsed_ms, summary) VALUES (?1, ?2, ?3, ?3, 'main', 'sqlite', ?4, ?4, ?5, ?6, ?7)")
                    .bind(format!("run-{index}"))
                    .bind(sql)
                    .bind(connection)
                    .bind(started)
                    .bind(status)
                    .bind(elapsed)
                    .bind(summary)
                    .execute(&pool)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            for (index, (name, sql)) in SAVED.into_iter().enumerate() {
                sqlx::query("INSERT INTO saved_queries (id, name, sql, connection_id, connection_name, database_name, engine, updated_at) VALUES (?1, ?2, ?3, 'shop-main', 'shop-main', 'main', 'sqlite', ?4)")
                    .bind(format!("saved-{index}"))
                    .bind(name)
                    .bind(sql)
                    .bind(format!("2026-12-2{}T09:00:00Z", 2 - index))
                    .execute(&pool)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            pool.close().await;
            Ok::<_, String>(())
        };
        let _ = tx.send(work.await);
    });
    rx.await.map_err(|error| error.to_string())?
}

// ---------------------------------------------------------------- Redis / MongoDB 替身

/// 在回环地址的随机端口上应答；线程随测试进程结束。
fn serve(handle: fn(TcpStream) -> std::io::Result<()>) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback");
    let port = listener.local_addr().expect("loopback address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                // 客户端断开时读写会报错，这个连接到此结束。
                let _ = handle(stream);
            });
        }
    });
    port
}

enum Reply {
    Simple(&'static str),
    Text(String),
    Int(i64),
    Nil,
    List(Vec<Reply>),
    Error(String),
}

impl Reply {
    fn texts<T: ToString>(items: impl IntoIterator<Item = T>) -> Self {
        Self::List(items.into_iter().map(|item| Self::Text(item.to_string())).collect())
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Simple(text) => out.extend(format!("+{text}\r\n").bytes()),
            Self::Text(text) => out.extend(format!("${}\r\n{text}\r\n", text.len()).bytes()),
            Self::Int(number) => out.extend(format!(":{number}\r\n").bytes()),
            Self::Nil => out.extend(b"$-1\r\n"),
            Self::Error(text) => out.extend(format!("-ERR {text}\r\n").bytes()),
            Self::List(items) => {
                out.extend(format!("*{}\r\n", items.len()).bytes());
                items.iter().for_each(|item| item.write(out));
            }
        }
    }
}

enum Stored {
    Text(String),
    Hash(Vec<(String, String)>),
    List(Vec<String>),
    Set(Vec<String>),
    Ranked(Vec<(String, i64)>),
    Stream(Vec<(String, Vec<String>)>),
}

impl Stored {
    fn type_name(&self) -> &'static str {
        match self {
            Self::Text(_) => "string",
            Self::Hash(_) => "hash",
            Self::List(_) => "list",
            Self::Set(_) => "set",
            Self::Ranked(_) => "zset",
            Self::Stream(_) => "stream",
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Hash(items) => items.len(),
            Self::List(items) | Self::Set(items) => items.len(),
            Self::Ranked(items) => items.len(),
            Self::Stream(items) => items.len(),
        }
    }
}

/// 键 → (剩余毫秒，-1 为不过期；值)。
fn redis_keys() -> BTreeMap<String, (i64, Stored)> {
    let mut keys = BTreeMap::new();
    for id in 1001..1009 {
        let name = NAMES[id % NAMES.len()];
        let fields = [("user_id", id.to_string()), ("name", name.to_owned()), ("city", CITIES[id % 9].to_owned()), ("items", (id % 5 + 1).to_string()), ("total", format!("{}.50", id % 90 + 10)), ("updated_at", "2026-12-23 18:20:07".to_owned())];
        keys.insert(format!("cart:{id}"), (3_600_000, Stored::Hash(fields.into_iter().map(|(field, value)| (field.to_owned(), value)).collect())));
        keys.insert(
            format!("session:{id}"),
            (1_800_000, Stored::Text(format!("{{\"user\":\"{name}\",\"role\":\"member\",\"cart\":\"cart:{id}\",\"active\":true}}"))),
        );
    }
    for (index, (name, _, _)) in PRODUCTS.iter().enumerate() {
        keys.insert(format!("product:{}:name", index + 1), (-1, Stored::Text((*name).to_owned())));
    }
    keys.insert("queue:emails".into(), (-1, Stored::List((1..=12).map(|id| format!("welcome:{}", 1000 + id)).collect())));
    keys.insert("tags:featured".into(), (-1, Stored::Set(["home", "audio", "office", "outdoor"].map(str::to_owned).to_vec())));
    keys.insert("ranking:weekly".into(), (86_400_000, Stored::Ranked(CITIES.iter().enumerate().map(|(index, city)| ((*city).to_owned(), 40 + index as i64 * 13)).collect())));
    keys.insert(
        "events:orders".into(),
        (-1, Stored::Stream((0..6).map(|index| (format!("17668{index}0000000-0"), vec!["order_no".into(), format!("SO-2026-{:05}", index + 1), "status".into(), "paid".into()])).collect())),
    );
    keys.insert("config:site".into(), (-1, Stored::Text("maintenance=off".into())));
    keys
}

const REDIS_INFO: &str = "# Server\r\nredis_version:7.4.1\r\nredis_mode:standalone\r\nos:Linux\r\nuptime_in_days:18\r\n\r\n# Clients\r\nconnected_clients:4\r\nmaxclients:10000\r\n\r\n# Memory\r\nused_memory_human:12.40M\r\nused_memory_peak_human:18.90M\r\nmaxmemory_human:256.00M\r\nmem_fragmentation_ratio:1.21\r\n\r\n# Stats\r\ntotal_commands_processed:184220\r\ninstantaneous_ops_per_sec:36\r\nkeyspace_hits:91200\r\nkeyspace_misses:4800\r\nexpired_keys:312\r\nevicted_keys:0\r\n\r\n# Replication\r\nrole:master\r\nconnected_slaves:0\r\n\r\n# Cluster\r\ncluster_enabled:0\r\n\r\n# Keyspace\r\ndb0:keys=31,expires=17,avg_ttl=2700000\r\ndb1:keys=4,expires=0,avg_ttl=0\r\n";

fn glob_matches(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, rest)) => text.strip_prefix(head).is_some_and(|tail| rest.is_empty() || (0..=tail.len()).any(|at| tail.is_char_boundary(at) && glob_matches(rest, &tail[at..]))),
    }
}

fn redis_reply(keys: &BTreeMap<String, (i64, Stored)>, args: &[String]) -> Reply {
    let word = args[0].to_ascii_uppercase();
    let arg = |index: usize| args.get(index).map(String::as_str).unwrap_or_default();
    let stored = keys.get(arg(1));
    let page = |items: Vec<String>| Reply::List(vec![Reply::Text("0".into()), Reply::texts(items)]);
    // ZRANGE / LRANGE 的闭区间；负数从末尾数。
    let window = |len: usize| {
        let at = |index: usize| arg(index).parse::<i64>().map(|value| if value < 0 { value + len as i64 } else { value }).unwrap_or(0).max(0) as usize;
        let start = at(2).min(len);
        start..(at(3) + 1).clamp(start, len)
    };
    match (word.as_str(), stored.map(|(_, value)| value)) {
        ("PING", _) => Reply::Simple("PONG"),
        ("SELECT" | "CLIENT", _) if word == "SELECT" || arg(1).eq_ignore_ascii_case("SETINFO") || arg(1).eq_ignore_ascii_case("SETNAME") => Reply::Simple("OK"),
        ("CLIENT", _) => Reply::Text(
            (0..4)
                .map(|index| format!("id={} addr=10.0.0.{}:5{index}120 name=shop-{} age={} idle={index} flags=N db=0 cmd={}\n", 11 + index, 21 + index, ["web", "worker", "cron", "admin"][index], 5400 - index * 700, ["get", "xadd", "scan", "client|list"][index]))
                .collect(),
        ),
        ("INFO", _) => Reply::Text(REDIS_INFO.into()),
        ("DBSIZE", _) => Reply::Int(keys.len() as i64),
        ("SCAN", _) => {
            let pattern = args.iter().position(|item| item.eq_ignore_ascii_case("MATCH")).map(|at| arg(at + 1)).unwrap_or("*");
            page(keys.keys().filter(|key| glob_matches(pattern, key)).cloned().collect())
        }
        ("SLOWLOG", _) => Reply::List(
            [("SCAN 0 MATCH cart:* COUNT 500", 48_200), ("HGETALL cart:1004", 21_700), ("XRANGE events:orders - + COUNT 200", 15_900), ("ZRANGE ranking:weekly 0 -1 WITHSCORES", 11_300)]
                .into_iter()
                .enumerate()
                .map(|(index, (command, micros))| {
                    Reply::List(vec![
                        Reply::Int(9 - index as i64),
                        Reply::Int(1_798_050_000 - index as i64 * 640),
                        Reply::Int(micros),
                        Reply::texts(command.split(' ')),
                        Reply::Text(format!("10.0.0.2{index}:50120")),
                        Reply::Text("shop-web".into()),
                    ])
                })
                .collect(),
        ),
        ("MEMORY", _) if arg(1).eq_ignore_ascii_case("USAGE") => keys.get(arg(2)).map_or(Reply::Nil, |(_, value)| Reply::Int(72 + value.len() as i64 * 24)),
        ("MEMORY", _) => Reply::List(vec![Reply::Text("keys.count".into()), Reply::Int(keys.len() as i64), Reply::Text("dataset.bytes".into()), Reply::Int(842_112)]),
        ("OBJECT", _) => keys.get(arg(2)).map_or(Reply::Nil, |(_, value)| Reply::Text(if matches!(value, Stored::Text(_)) { "embstr" } else { "listpack" }.into())),
        ("TYPE", value) => Reply::Simple(value.map_or("none", Stored::type_name)),
        ("PTTL", _) => Reply::Int(stored.map_or(-2, |(ttl, _)| *ttl)),
        ("EXISTS", value) => Reply::Int(i64::from(value.is_some())),
        ("STRLEN" | "HLEN" | "LLEN" | "SCARD" | "ZCARD" | "XLEN", value) => Reply::Int(value.map_or(0, Stored::len) as i64),
        ("GET", Some(Stored::Text(text))) => Reply::Text(text.clone()),
        ("HSCAN", Some(Stored::Hash(fields))) => page(fields.iter().flat_map(|(field, value)| [field.clone(), value.clone()]).collect()),
        ("HGETALL", Some(Stored::Hash(fields))) => Reply::texts(fields.iter().flat_map(|(field, value)| [field.clone(), value.clone()])),
        ("SSCAN", Some(Stored::Set(items))) => page(items.clone()),
        ("LRANGE", Some(Stored::List(items))) => Reply::texts(items[window(items.len())].iter().cloned()),
        ("ZRANGE", Some(Stored::Ranked(items))) => Reply::texts(items[window(items.len())].iter().flat_map(|(member, score)| [member.clone(), score.to_string()])),
        ("XRANGE", Some(Stored::Stream(items))) => Reply::List(items.iter().map(|(id, fields)| Reply::List(vec![Reply::Text(id.clone()), Reply::texts(fields)])).collect()),
        ("GET" | "HSCAN" | "SSCAN" | "LRANGE" | "ZRANGE" | "XRANGE", None) => Reply::Nil,
        _ => Reply::Error(format!("unsupported in fixture: {word}")),
    }
}

fn serve_redis(stream: TcpStream) -> std::io::Result<()> {
    let keys = redis_keys();
    let mut output = stream.try_clone()?;
    let mut input = BufReader::new(stream);
    let mut line = String::new();
    let mut queuing = false;
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let count = line.trim().trim_start_matches('*').parse::<usize>().unwrap_or(0);
        let mut args = Vec::with_capacity(count);
        for _ in 0..count {
            line.clear();
            input.read_line(&mut line)?;
            let size = line.trim().trim_start_matches('$').parse::<usize>().unwrap_or(0);
            let mut bytes = vec![0; size + 2];
            input.read_exact(&mut bytes)?;
            bytes.truncate(size);
            args.push(String::from_utf8_lossy(&bytes).into_owned());
        }
        if args.is_empty() {
            continue;
        }
        let mut out = Vec::new();
        if args[0].to_ascii_uppercase().ends_with("SUBSCRIBE") {
            for (index, channel) in args[1..].iter().enumerate() {
                Reply::List(vec![Reply::Text(args[0].to_ascii_lowercase()), Reply::Text(channel.clone()), Reply::Int(index as i64 + 1)]).write(&mut out);
            }
            for id in 1..=4 {
                Reply::List(vec![Reply::Text("message".into()), Reply::Text(args[1].clone()), Reply::Text(format!("{{\"order_no\":\"SO-2026-{id:05}\",\"status\":\"paid\"}}"))]).write(&mut out);
            }
        } else if queuing && args[0] != "DISCARD" {
            out.extend_from_slice(b"+QUEUED\r\n");
        } else if args[0] == "MULTI" || args[0] == "DISCARD" {
            queuing = args[0] == "MULTI";
            out.extend_from_slice(b"+OK\r\n");
        } else {
            redis_reply(&keys, &args).write(&mut out);
        }
        output.write_all(&out)?;
    }
}

fn mongo_collection(database: &str, name: &str) -> Vec<Document> {
    match (database, name) {
        ("shop", "customers") => (1..=24i32)
            .map(|id| {
                let at = id as usize;
                let level = ["gold", "basic"][at % 2];
                doc! { "_id": id, "name": NAMES[at % 12], "email": format!("{}{id}@example.test", NAMES[at % 12]), "address": { "city": CITIES[at % 9], "zip": format!("{:05}", 10_000 + id * 7) }, "tags": [level, "web"], "active": !at.is_multiple_of(5), "balance": f64::from(id) * 12.5 }
            })
            .collect(),
        ("shop", "orders") => (1..=30i32).map(|id| doc! { "_id": id, "order_no": format!("SO-2026-{id:05}"), "customer_id": id % 24 + 1, "status": "paid", "amount": f64::from(id) * 9.9 }).collect(),
        ("shop", "products") => PRODUCTS.iter().enumerate().map(|(index, (name, category, price))| doc! { "_id": index as i32 + 1, "name": *name, "category": *category, "price": *price }).collect(),
        ("archive", "orders_2025") => (1..=8i32).map(|id| doc! { "_id": id, "order_no": format!("SO-2025-{id:05}") }).collect(),
        _ => Vec::new(),
    }
}

fn mongo_reply(command: &Document) -> Document {
    let database = command.get_str("$db").unwrap_or("admin");
    let Some((word, target)) = command.iter().next() else { return doc! { "ok": 0.0 } };
    let target = target.as_str().unwrap_or_default();
    let number = |key: &str| match command.get(key) {
        Some(Bson::Int32(value)) => usize::try_from(*value).unwrap_or(0),
        Some(Bson::Int64(value)) => usize::try_from(*value).unwrap_or(0),
        _ => 0,
    };
    match word.as_str() {
        "hello" | "isMaster" | "ismaster" => doc! {
            "ismaster": true, "isWritablePrimary": true, "helloOk": true, "maxBsonObjectSize": 16_777_216i32, "maxMessageSizeBytes": 48_000_000i32,
            "maxWriteBatchSize": 100_000i32, "logicalSessionTimeoutMinutes": 30i32, "connectionId": 1i32, "minWireVersion": 0i32, "maxWireVersion": 21i32, "ok": 1.0,
        },
        "buildInfo" => doc! { "version": "7.0.14", "ok": 1.0 },
        "listDatabases" => {
            let databases: Vec<Document> = ["admin", "archive", "shop"].map(|name| doc! { "name": name, "sizeOnDisk": 81_920i64, "empty": false }).to_vec();
            doc! { "databases": databases, "totalSize": 245_760i64, "ok": 1.0 }
        }
        "listCollections" => {
            let names: &[&str] = match database {
                "shop" => &["customers", "orders", "products"],
                "archive" => &["orders_2025"],
                _ => &[],
            };
            let batch: Vec<Document> = names.iter().map(|name| doc! { "name": *name, "type": "collection", "options": {}, "info": { "readOnly": false } }).collect();
            doc! { "cursor": { "id": 0i64, "ns": format!("{database}.$cmd.listCollections"), "firstBatch": batch }, "ok": 1.0 }
        }
        "count" => doc! { "n": mongo_collection(database, target).len() as i32, "ok": 1.0 },
        // 带条件时用聚合计数；替身不解释条件，一律全部命中。
        "aggregate" => doc! { "cursor": { "id": 0i64, "ns": format!("{database}.{target}"), "firstBatch": [{ "_id": 1i32, "n": mongo_collection(database, target).len() as i32 }] }, "ok": 1.0 },
        "find" => {
            let limit = match number("limit") {
                0 => usize::MAX,
                limit => limit,
            };
            let batch: Vec<Document> = mongo_collection(database, target).into_iter().skip(number("skip")).take(limit).collect();
            doc! { "cursor": { "id": 0i64, "ns": format!("{database}.{target}"), "firstBatch": batch }, "ok": 1.0 }
        }
        "ping" | "endSessions" => doc! { "ok": 1.0 },
        other => doc! { "ok": 0.0, "code": 59i32, "codeName": "CommandNotFound", "errmsg": format!("unsupported in fixture: {other}") },
    }
}

/// 只认 OP_MSG（2013）与握手用的 OP_QUERY（2004）。
fn serve_mongo(mut stream: TcpStream) -> std::io::Result<()> {
    loop {
        let mut header = [0u8; 16];
        stream.read_exact(&mut header)?;
        let word = |at: usize| i32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
        let (length, request, opcode) = (word(0), word(4), word(12));
        let mut body = vec![0; usize::try_from(length).unwrap_or(16).saturating_sub(16)];
        stream.read_exact(&mut body)?;
        // OP_MSG：4 字节标志 + 1 字节段类型；OP_QUERY：4 字节标志 + 以 0 结尾的集合名 + 8 字节分页。
        let start = if opcode == 2013 { 5 } else { 4 + body[4..].iter().position(|byte| *byte == 0).unwrap_or(0) + 1 + 8 };
        let command = Document::from_reader(&body[start..]).map_err(std::io::Error::other)?;
        let mut reply = Vec::new();
        mongo_reply(&command).to_writer(&mut reply).map_err(std::io::Error::other)?;
        let (opcode, prefix) = if opcode == 2013 {
            (2013i32, vec![0u8; 5])
        } else {
            // OP_REPLY：标志、游标、起点为 0，返回 1 份文档。
            (1i32, [0u8; 16].into_iter().chain(1i32.to_le_bytes()).collect())
        };
        let size = i32::try_from(16 + prefix.len() + reply.len()).map_err(std::io::Error::other)?;
        let mut out = Vec::new();
        for number in [size, request, request, opcode] {
            out.extend(number.to_le_bytes());
        }
        out.extend(prefix);
        out.extend(reply);
        stream.write_all(&out)?;
    }
}

// ---------------------------------------------------------------- 场景

struct Stage<'a> {
    window: gpui_kit::AnyWindowHandle,
    view: &'a gpui_kit::Entity<Workbench>,
    stem: &'a str,
}

impl Stage<'_> {
    fn act(&self, cx: &mut gpui_kit::AsyncApp, commands: &[&str]) {
        cx.update(|cx| {
            self.view.update(cx, |view, cx| {
                for command in commands {
                    view.perform(command, cx);
                }
                cx.notify();
            })
        });
    }

    fn edit<T>(&self, cx: &mut gpui_kit::AsyncApp, change: impl FnOnce(&mut Workbench, &mut gpui_kit::Context<Workbench>) -> T) -> T {
        cx.update(|cx| {
            self.view.update(cx, |view, cx| {
                let value = change(view, cx);
                view.settle(cx);
                cx.notify();
                value
            })
        })
    }

    /// 隐藏窗口不会自己出帧：等待时主动绘制，直到条件成立或超过墙钟时限。
    async fn poll(&self, cx: &mut gpui_kit::AsyncApp, seconds: u64, mut ready: impl FnMut(&mut gpui_kit::Window, &mut gpui_kit::App) -> bool) -> Result<bool, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        loop {
            let done = self
                .window
                .update(cx, |_, window, cx| {
                    window.render_frame(cx);
                    ready(window, cx)
                })
                .map_err(|error| error.to_string())?;
            if done || std::time::Instant::now() >= deadline {
                return Ok(done);
            }
            t9_wait(cx, 40).await;
        }
    }

    async fn until(&self, cx: &mut gpui_kit::AsyncApp, what: &str, ready: impl Fn(&Workbench, &gpui_kit::App) -> bool) -> Result<(), String> {
        let done = self.poll(cx, 20, |_, cx| ready(self.view.read(cx), cx)).await?;
        ensure!(done, "20 秒内没有等到{what}");
        Ok(())
    }

    async fn until_visible(&self, cx: &mut gpui_kit::AsyncApp, id: &'static str) -> Result<(), String> {
        let done = self.poll(cx, 5, |window, _| window.try_find(id).is_some_and(|element| element.visible())).await?;
        ensure!(done, "画面里没有 {id}");
        Ok(())
    }

    /// 在 `over` 上滚动，直到 `id` 露出来；`over` 与 `id` 在同一个滚动区里。
    async fn scroll_to(&self, cx: &mut gpui_kit::AsyncApp, over: &'static str, id: &'static str) -> Result<(), String> {
        ux_render(self.window, cx, 2).await?;
        self.window
            .update(cx, |_, window, cx| {
                let target = window.try_find(id).ok_or_else(|| format!("没有 {id}"))?.bounds();
                let down = f32::from(target.origin.y) - f32::from(window.viewport_size().height) * 0.4;
                window.scroll(over, gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-down))), cx);
                Ok::<_, String>(())
            })
            .map_err(|error| error.to_string())?
    }

    async fn open_table(&self, cx: &mut gpui_kit::AsyncApp, spec: &str) -> Result<gpui_kit::Entity<crate::app::views::grid::GridPane>, String> {
        self.act(cx, &[&format!("open-table:{spec}")]);
        // 只认当前页签自己的网格：已打开的另一张表有数据不算。
        self.until(cx, "表数据", |view, cx| view.active_table_pane(cx).is_some_and(|pane| pane.read(cx).loaded_len() > 0)).await?;
        cx.update(|cx| self.view.read(cx).active_table_pane(cx)).ok_or_else(|| format!("{}: 没有活动表网格", self.stem))
    }

    async fn run_query(&self, cx: &mut gpui_kit::AsyncApp, sql: &str) -> Result<(), String> {
        self.edit(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", sql);
        });
        self.until(cx, "编辑器文本", |view, cx| view.query_editor_text(cx) == sql).await?;
        self.act(cx, &["run-script"]);
        self.until(cx, "查询结束", |view, cx| view.query_executed(cx) && !view.query().read(cx).running()).await
    }

    async fn open_redis(&self, cx: &mut gpui_kit::AsyncApp, page: &str) -> Result<(), String> {
        self.act(cx, &["open-redis:cache|cache|0"]);
        self.until(cx, "键扫描结束", |view, cx| {
            let pane = view.redis().read(cx);
            pane.scan_done() && !pane.scan_running() && !pane.keys().is_empty()
        })
        .await?;
        self.act(cx, &[&format!("redis-page:{page}")]);
        Ok(())
    }

    /// MySQL 对象编辑器：连接没有打开，先等读取失败落定，再装入通用对象的定义。
    async fn object_editor(&self, cx: &mut gpui_kit::AsyncApp, kind: ObjectKind, name: &str, detail: Option<ObjectDetail>) -> Result<(), String> {
        let request = EditorRequest {
            connection_id: "mysql-demo".into(),
            database: "shop".into(),
            schema: String::new(),
            engine: "mysql".into(),
            kind,
            name: name.into(),
        };
        self.edit(cx, |view, cx| view.object_editor.update(cx, |pane, cx| pane.open_request(request, cx)));
        self.until(cx, "对象读取结束", |view, cx| !view.object_editor.read(cx).session.detail_error.is_empty()).await?;
        if let Some(detail) = detail {
            self.edit(cx, |view, cx| view.object_editor.update(cx, |pane, _| pane.session.seed(&detail)));
        }
        Ok(())
    }

    async fn structure(&self, cx: &mut gpui_kit::AsyncApp, section: Section) -> Result<(), String> {
        self.act(cx, &[&format!("open-structure-for:{ORDERS_SPEC}")]);
        self.until_visible(cx, "structure-table-head").await?;
        self.edit(cx, |view, cx| {
            view.structure().update(cx, |pane, cx| {
                pane.session.section = section;
                cx.notify();
            })
        });
        Ok(())
    }

    async fn compare(&self, cx: &mut gpui_kit::AsyncApp) -> Result<(), String> {
        self.act(cx, &["compare", "compare-refresh"]);
        self.until_visible(cx, "compare-sources").await?;
        self.until(cx, "可对比的连接", |view, cx| view.compare.read(cx).has_choices(&["shop-main", "demo-uat"])).await?;
        self.act(cx, &["compare-baseline:shop-main", "compare-target:demo-uat"]);
        self.until_visible(cx, "compare-database:target-field").await?;
        Ok(())
    }
}

/// 跑一个页面场景；失败时把当时的画面留在 `failed/` 子目录，不计入截图数量。
#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    name: &str,
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    fixture: &UxFixture,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let result = scene(name, cx, window, view, fixture, out, stem, cell).await;
    if result.is_err() {
        let image = window.update(cx, |_, window, _| window.render_to_image());
        if let Ok(Ok(image)) = image {
            let folder = out.join("failed");
            let png = crate::app::shell::tests::t9_png(image.as_raw(), image.width(), image.height());
            let _ = std::fs::create_dir_all(&folder).and_then(|()| std::fs::write(folder.join(format!("{stem}.png")), png));
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn scene(
    name: &str,
    cx: &mut gpui_kit::AsyncApp,
    window: gpui_kit::AnyWindowHandle,
    view: &gpui_kit::Entity<Workbench>,
    fixture: &UxFixture,
    out: &Path,
    stem: &str,
    cell: UxCell,
) -> Result<(), String> {
    let stage = Stage { window, view, stem };
    reset_history(fixture).await?;
    // 宽窗显示对象树：展开到表清单，与用户平时看到的一致；窄窗里侧栏是覆盖层，收起。
    let wide = cell.width > 960.;
    stage.edit(cx, |view, _| view.model.shell.sidebar_open = wide);
    if wide && name != "welcome-first-run" {
        let tables = group_node_id("shop-main", "main", "", ObjectKind::Table);
        stage
            .until(cx, "对象树", |view, _| view.model.nav.node(&database_node_id("shop-main", "main")).is_some() || view.model.nav.node(&tables).is_some())
            .await?;
        stage.edit(cx, |view, _| {
            for node in [connection_node_id("shop-main"), database_node_id("shop-main", "main"), tables] {
                view.model.nav.expand(&node);
            }
        });
    }
    let taken = name.starts_with("split-shortcut").then(|| {
        let mut taken = crate::app::keymap::Overrides::default();
        for mac in [true, false] {
            taken.set("toggle-results", "Mod+\\", mac);
        }
        crate::state::keybindings::global().map(|store| store.use_memory_only(taken))
    });
    ensure!(!matches!(taken, Some(None)), "{stem}: 快捷键表没有安装");
    match name {
        "welcome-first-run" => stage.edit(cx, |view, _| {
            view.model.connections.rows.clear();
            view.model.connections.status.clear();
            // 目录快照一起清掉，否则对象树会从它长回来，画面里就多出一条不存在的连接。
            view.model.nav_source.clear();
            view.model.nav = Default::default();
            view.model.welcome.has_connections = false;
        }),
        "welcome-recent" => {
            // 历史页与欢迎页共用一份清单：进出一次历史页即读到。
            stage.act(cx, &["history"]);
            stage.until(cx, "历史清单", |view, _| view.model.history.runs.len() == 7).await?;
            stage.act(cx, &["back-workspace"]);
        }
        "connections-list" => stage.act(cx, &["connections"]),
        "connections-list-failed" => {
            stage.act(cx, &["connections"]);
            stage.edit(cx, |view, _| {
                view.model.connections.rows.clear();
                view.model.nav_source.clear();
                view.model.nav = Default::default();
                view.model.connections.list_failure = Some("database disk image is malformed".into());
            });
        }
        "connections-board" => stage.act(cx, &["connections", "conn-layout-board"]),
        "connections-detail" => {
            stage.act(cx, &["connections"]);
            stage.edit(cx, |view, _| {
                view.model.connections.selected = Some("pg-demo".into());
                view.model.connections.status.insert("pg-demo".into(), LinkStatus::Failed);
                view.model.connections.failures.insert(
                    "pg-demo".into(),
                    "connection refused: pg-demo.example.test:5432\nIs the server running on that host and accepting TCP/IP connections?".into(),
                );
                // 760 宽停靠侧栏后放不下右侧栏：详情展开在列表下方，内容相同。
                view.model.conn_detail_open = true;
                view.model.shell.sidebar_open = view.model.viewport_width > 720;
            });
        }
        "connections-form" => {
            stage.act(cx, &["connections"]);
            stage.edit(cx, |view, _| view.model.connections.selected = Some("pg-demo".into()));
            stage.act(cx, &["conn-edit"]);
        }
        "overview-objects" => {
            stage.edit(cx, |view, _| view.model.overview_click_connection("shop-main", true));
            stage.until(cx, "概览读取", |view, _| view.model.active_overview().is_some_and(|state| state.load == OverviewLoad::Ready && !state.visible().is_empty())).await?;
        }
        "structure-columns" => stage.structure(cx, Section::Columns).await?,
        "structure-indexes" => stage.structure(cx, Section::Indexes).await?,
        "structure-foreign-keys" => stage.structure(cx, Section::ForeignKeys).await?,
        "structure-ddl" => stage.structure(cx, Section::Ddl).await?,
        "structure-create" => {
            stage.structure(cx, Section::Columns).await?;
            stage.edit(cx, |view, cx| {
                view.structure().update(cx, |pane, cx| {
                    let target = GridTarget { table: String::new(), ..pane.session.target.clone() };
                    pane.begin_create(target);
                    pane.session.table_name = "coupons".into();
                    cx.notify();
                })
            });
        }
        "object-editor-procedure" | "object-editor-recovery" => {
            use crate::ddl::model::{ParamMode, RoutineKind, RoutineParamState, RoutineState};
            let param = |position, mode, name: &str, type_name: &str| RoutineParamState { position, mode, name: name.into(), type_name: type_name.into() };
            let state = RoutineState {
                kind: RoutineKind::Procedure,
                name: "close_order".into(),
                params: vec![param(1, ParamMode::In, "p_order_id", "bigint"), param(2, ParamMode::Out, "p_total", "decimal(10,2)")],
                body: "BEGIN\n  UPDATE orders SET status = 'closed' WHERE id = p_order_id;\n  SELECT SUM(quantity * unit_price) INTO p_total\n  FROM order_items\n  WHERE order_id = p_order_id;\nEND".into(),
                definer: "demo_user@%".into(),
                comment: "close one order".into(),
                create_sql: "CREATE PROCEDURE close_order".into(),
                ..RoutineState::default()
            };
            stage.object_editor(cx, ObjectKind::Procedure, "close_order", Some(ObjectDetail::Routine(state))).await?;
            if name == "object-editor-recovery" {
                use crate::ddl::model::{Recovery, StepReceipt};
                use crate::ddl::{Receipt, StepStatus};
                let step = |label: &str, sql: &str, status, message: &str| StepReceipt { label: label.into(), sql: sql.into(), status, message: message.into() };
                let original = "CREATE DEFINER=demo_user@`%` PROCEDURE shop.close_order(IN p_order_id bigint, OUT p_total decimal(10,2))\n    MODIFIES SQL DATA\nUPDATE orders SET status = 'closed' WHERE id = p_order_id";
                let receipt = Receipt {
                    steps: vec![
                        step("删除旧存储过程 close_order", "DROP PROCEDURE shop.close_order;", StepStatus::Ok, ""),
                        step("创建新存储过程", "CREATE PROCEDURE shop.close_order(IN p_order_id bigint)\nUPDTE orders", StepStatus::Failed, "ERROR 1064 (42000): You have an error in your SQL syntax near 'UPDTE orders'"),
                        step("按原定义重新创建", original, StepStatus::Ok, ""),
                    ],
                    target: "mysql / shop.close_order".into(),
                    original: original.into(),
                    recovery: Some(Recovery::Restored),
                    ..Default::default()
                };
                stage.edit(cx, |view, cx| view.object_editor.update(cx, |pane, _| pane.session.receipt = Some(receipt)));
                stage.scroll_to(cx, "object-editor-field-name", "object-editor-original-copy").await?;
            }
        }
        "object-editor-event" => {
            use crate::ddl::model::{EventSchedule, EventState};
            let state = EventState {
                name: "purge_carts".into(),
                enabled: true,
                schedule: EventSchedule::Recurring { every: "1".into(), unit: "DAY".into(), starts: "2026-12-01 03:00:00".into(), ends: String::new() },
                body: "DELETE FROM carts WHERE updated_at < NOW() - INTERVAL 30 DAY".into(),
                comment: "nightly cleanup".into(),
                scheduler_running: Some(false),
                ..EventState::default()
            };
            stage.object_editor(cx, ObjectKind::Event, "purge_carts", Some(ObjectDetail::Event(state))).await?;
        }
        "object-editor-trigger" => {
            use crate::ddl::model::{TriggerEvent, TriggerState, TriggerTiming};
            let state = TriggerState {
                name: "trg_orders_paid".into(),
                table: "orders".into(),
                timing: TriggerTiming::After,
                event: TriggerEvent::Update,
                body: "BEGIN\n  INSERT INTO order_events (order_id, status) VALUES (NEW.id, NEW.status);\nEND".into(),
                definer: "demo_user@%".into(),
                create_sql: "CREATE TRIGGER trg_orders_paid".into(),
                ..Default::default()
            };
            stage.object_editor(cx, ObjectKind::Trigger, "trg_orders_paid", Some(ObjectDetail::Trigger(state))).await?;
        }
        "object-editor-load-failed" => stage.object_editor(cx, ObjectKind::Function, "order_total", None).await?,
        "diagram" => {
            stage.act(cx, &["open-diagram:shop-main|main||shop-main"]);
            stage.until(cx, "关系图", |view, cx| view.diagram_text(cx).contains("order_items")).await?;
        }
        "compare-pick" => stage.compare(cx).await?,
        "compare-structure" | "compare-data" => {
            stage.compare(cx).await?;
            stage.act(cx, &["compare-structure"]);
            stage.until(cx, "结构对比", |view, cx| view.compare_structure_ready(cx)).await?;
            if name == "compare-data" {
                stage.act(cx, &["compare-data"]);
                stage.until(cx, "数据对比", |view, cx| view.compare_data_ready(cx)).await?;
                stage.act(cx, &["compare-data-table:customers"]);
                stage.scroll_to(cx, "compare-sources", "compare-data-rows-table").await?;
            }
        }
        "history-runs" | "history-saved" => {
            stage.act(cx, &[if name == "history-runs" { "history" } else { "saved-queries" }]);
            stage.until(cx, "历史清单", |view, _| view.model.history.runs.len() == 7 && view.model.history.saved.len() == 3).await?;
        }
        "admin-sqlite" | "admin-preview" => {
            stage.edit(cx, |view, _| view.model.open_item(WorkItemKind::Admin, SHOP_SCOPE.into()));
            stage.until(cx, "管理清单", |view, cx| view.admin().read(cx).session.inventory.connected).await?;
            if name == "admin-preview" {
                stage.until_visible(cx, "admin-vacuum").await?;
                window.update(cx, |_, window, cx| window.click("admin-vacuum", cx)).map_err(|error| error.to_string())?;
                stage.until_visible(cx, "admin-preview-dialog").await?;
            }
        }
        "admin-postgres" => {
            stage.edit(cx, |view, _| view.model.open_item(WorkItemKind::Admin, "pg-demo|pg-demo|shop|public|shop|postgres|prod".into()));
            stage.until(cx, "离线清单", |view, cx| view.admin().read(cx).session.inventory.probed).await?;
            stage.edit(cx, |view, cx| {
                view.admin().update(cx, |pane, cx| {
                    let sequence = |name: &str| SequenceChoice { name: name.into(), start: 1, increment: 1, min_value: 1, max_value: 9_999_999, cycle: false };
                    let inventory = &mut pane.session.inventory;
                    inventory.connected = true;
                    inventory.note_key = None;
                    inventory.sequence_choices = vec![sequence("orders_id_seq"), sequence("customers_id_seq")];
                    inventory.sequences = vec!["orders_id_seq".into(), "customers_id_seq".into()];
                    inventory.event_choices = Vec::<EventChoice>::new();
                    inventory.extensions = vec!["pg_trgm 1.6".into(), "pgcrypto 1.3".into()];
                    inventory.partitions = vec!["orders_2026_12".into()];
                    inventory.enums = vec!["order_status".into()];
                    inventory.domains = vec!["email_address".into()];
                    cx.notify();
                })
            });
        }
        "redis-keys" => {
            stage.open_redis(cx, "keys").await?;
            let index = cx.update(|cx| view.read(cx).redis().read(cx).keys().iter().position(|key| key.name == "cart:1003")).ok_or_else(|| format!("{stem}: 没有扫描到 cart:1003"))?;
            stage.act(cx, &[&format!("redis-select:{index}")]);
            stage.until(cx, "键值", |view, cx| view.redis().read(cx).detail_text().contains("updated_at")).await?;
        }
        "redis-console" => {
            stage.open_redis(cx, "console").await?;
            for line in ["PING", "HGETALL cart:1003", "GET config:site"] {
                stage.edit(cx, |view, cx| view.redis().update(cx, |pane, _| pane.set_command(line)));
                let before = cx.update(|cx| view.read(cx).redis().read(cx).console_log().len());
                stage.act(cx, &["redis-exec"]);
                stage.until(cx, "控制台回复", |view, cx| view.redis().read(cx).console_log().len() > before && !view.redis().read(cx).running()).await?;
            }
        }
        "redis-confirm" | "redis-outcome-unknown" => {
            stage.open_redis(cx, "keys").await?;
            stage.act(cx, &["redis-select:0"]);
            stage.until(cx, "键值", |view, cx| !view.redis().read(cx).running() && !view.redis().read(cx).detail_text().is_empty()).await?;
            stage.act(cx, &["redis-delete"]);
            if name == "redis-outcome-unknown" {
                // 发出之后没有回执：丢掉放行信号，命令不会真的执行。
                stage.edit(cx, |view, cx| {
                    view.redis().update(cx, |pane, cx| {
                        drop(pane.runs().hold());
                        pane.command("redis-confirm", cx);
                    })
                });
                stage.until(cx, "结果未知", |view, cx| view.redis().read(cx).outcome_unverified()).await?;
            }
        }
        "redis-transaction" | "redis-transaction-lost" | "redis-transaction-close" => {
            stage.open_redis(cx, "console").await?;
            // 前面场景留下的事务不混进来。
            let owner = cx.update(|cx| view.read(cx).redis().read(cx).item().to_owned());
            fixture.services.connections.redis_transactions().take("cache", &owner);
            for line in ["MULTI", "SET cart:1003:note paid", "INCR stats:orders"] {
                stage.edit(cx, |view, cx| view.redis().update(cx, |pane, _| pane.set_command(line)));
                let before = cx.update(|cx| view.read(cx).redis().read(cx).console_log().len());
                stage.act(cx, &["redis-exec"]);
                if cx.update(|cx| view.read(cx).redis().read(cx).confirm_open()) {
                    stage.act(cx, &["redis-confirm"]);
                }
                stage.until(cx, "控制台回复", |view, cx| view.redis().read(cx).console_log().len() > before && !view.redis().read(cx).running()).await?;
            }
            match name {
                "redis-transaction-lost" => stage.edit(cx, |view, cx| {
                    view.services.connections.redis_transactions().lose_all("cache");
                    view.redis().update(cx, |_, cx| cx.notify());
                }),
                "redis-transaction-close" => stage.act(cx, &["close-tab"]),
                _ => {}
            }
        }
        "redis-slowlog" | "redis-info" | "redis-clients" => {
            stage.open_redis(cx, &name["redis-".len()..]).await?;
            stage.until(cx, "诊断页数据", |view, cx| view.redis().read(cx).diag_ready()).await?;
        }
        "redis-bigkeys" => {
            stage.open_redis(cx, "bigkeys").await?;
            stage.act(cx, &["redis-big-memory", "redis-big-start"]);
            stage.until(cx, "大键扫描结果", |view, cx| view.redis().read(cx).diag_ready()).await?;
        }
        "redis-pubsub" => {
            stage.open_redis(cx, "pubsub").await?;
            stage.until_visible(cx, "redis-sub-channels").await?;
            window
                .update(cx, |_, window, cx| {
                    window.click("redis-sub-channels", cx);
                    window.render_frame(cx);
                    window.input("orders", cx);
                    window.render_frame(cx);
                })
                .map_err(|error| error.to_string())?;
            // 刚打开时面板还会重置一次诊断页状态：输入没留住就再填一次，直到面板自己记下频道。
            stage
                .poll(cx, 5, |_, cx| {
                    view.read(cx).redis().clone().update(cx, |pane, cx| {
                        let kept = pane.sub_channels() == "orders";
                        if !kept {
                            pane.set_sub_channels("orders", cx);
                        }
                        kept
                    })
                })
                .await?;
            stage.act(cx, &["redis-sub-start"]);
            // 复制按钮悬停才显示，认消息行上的频道按钮。
            stage.until_visible(cx, "redis-pubsub-fill-channel:3").await?;
        }
        "mongo-documents" | "mongo-insert" | "mongo-leave" => {
            stage.act(cx, &["open-mongo:docs|docs|shop|customers"]);
            stage.until(cx, "集合清单", |view, cx| view.mongo().read(cx).collections().len() == 3 && !view.mongo().read(cx).running()).await?;
            if cx.update(|cx| view.read(cx).mongo().read(cx).documents().is_empty()) {
                stage.act(cx, &["mongo-refresh"]);
            }
            stage.until(cx, "文档", |view, cx| view.mongo().read(cx).documents().len() == 20).await?;
            if name != "mongo-documents" {
                stage.act(cx, &["mongo-insert"]);
            }
            if name == "mongo-leave" {
                ux_render(stage.window, cx, 2).await?;
                window.update(cx, |_, window, cx| window.input("{ \"name\": \"Demo\" }", cx)).map_err(|error| error.to_string())?;
                ux_render(stage.window, cx, 2).await?;
                stage.act(cx, &["mongo-collection:1"]);
            }
        }
        "palette-all" => {
            stage.act(cx, &["command-palette"]);
            stage.until(cx, "已存查询", |view, _| view.model.history.saved.len() == 3).await?;
        }
        "palette-objects" => {
            stage.act(cx, &["command-palette", "palette-scope:objects"]);
            stage.edit(cx, |view, _| view.model.set_field(DraftField::PaletteQuery, "ord".into()));
            stage.until(cx, "对象搜索", |view, _| view.model.object_search.palette.report().is_some_and(|report| !report.hits.is_empty())).await?;
        }
        "palette-blocked" => {
            stage.act(cx, &["command-palette"]);
            // 没有打开任何标签：依赖标签的命令排在最后并写明原因。
            stage.edit(cx, |view, _| {
                view.model.set_field(DraftField::PaletteQuery, ">".into());
            });
            // 搜索框先跟上这段文字，再按 ↑ 从首项绕到末项：真的走按键这条路，列表自己滚过去。
            ux_render(stage.window, cx, 2).await?;
            stage.window.update(cx, |_, window, cx| window.press("up", cx)).map_err(|error| error.to_string())?;
            let last = stage.edit(cx, |view, _| view.model.palette_entries().len() - 1);
            stage.until(cx, "当前行到末项", |view, _| view.model.palette_index == last).await?;
        }
        "shortcuts" => stage.act(cx, &["help"]),
        "settings-appearance" | "settings-data" | "settings-local" => {
            stage.act(cx, &["settings", &name.replace("settings-", "settings-section-")]);
        }
        "settings-editor" => {
            let store = crate::state::snippets::global().ok_or_else(|| "片段表没有安装".to_owned())?;
            for (label, prefix, body) in [("demo-orders", "dord", "SELECT id, order_no\nFROM orders\nORDER BY id;"), ("demo-customers", "dcus", "SELECT id, name FROM customers;")] {
                store.remove(label).ok();
                store.upsert(None, label, prefix, body).map_err(|error| format!("{stem}: 片段写入失败：{error:?}"))?;
            }
            stage.act(cx, &["settings", "settings-section-editor"]);
        }
        "query-blank" => stage.edit(cx, |view, cx| {
            open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", "");
        }),
        "query-results-rich" => {
            stage.open_table(cx, ORDERS_SPEC).await?;
            stage.open_table(cx, CUSTOMERS_SPEC).await?;
            stage.run_query(cx, CITY_SQL).await?;
            stage.edit(cx, |view, cx| {
                view.query().update(cx, |pane, cx| {
                    pane.place_caret(CITY_SQL.len(), cx);
                    pane.select_grid_cell(2, 2, cx);
                });
            });
            let mut cities = cx.update(|cx| (0..9).map(|row| view.read(cx).query_cell(row, 0, cx)).collect::<Vec<_>>());
            cities.sort();
            let mut expected = CITIES.to_vec();
            expected.sort_unstable();
            ensure!(cities == expected, "结果应有 9 个城市，实际 {cities:?}");
        }
        "query-collapsed" | "query-transaction" => {
            stage.run_query(cx, "SELECT id, name, city FROM customers ORDER BY id;\n\nSELECT id, order_no, amount FROM orders WHERE status = 'paid';").await?;
            stage.edit(cx, |view, cx| view.query().update(cx, |pane, cx| pane.place_caret(60, cx)));
            if name == "query-collapsed" {
                stage.act(cx, &["result-collapse"]);
            } else {
                stage.act(cx, &["tx-begin"]);
                stage.until_visible(cx, "tx-commit").await?;
            }
        }
        "query-error" => stage.run_query(cx, "SELECT order_no, amount\nFROM missing_orders\nWHERE amount > 100;").await?,
        "query-plan" => stage.edit(cx, |view, cx| {
            open_query(view, cx, "pg-demo", "pg-demo", "shop", "postgres", "EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id");
            view.query().update(cx, |pane, cx| pane.plant_run(vec![t9_plan_statement()], cx));
        }),
        "table-rich" | "table-record" | "table-staged" | "table-filtered" | "table-no-match" => {
            stage.open_table(cx, CUSTOMERS_SPEC).await?;
            let pane = stage.open_table(cx, ORDERS_SPEC).await?;
            let staged = stage.edit(cx, |_, cx| {
                pane.update(cx, |pane, cx| {
                    pane.choose_cell(2, 5);
                    cx.notify();
                    name != "table-staged" || (pane.stage_cell(2, 3, "refund") && pane.stage_cell(4, 8, "call before delivery"))
                })
            });
            ensure!(staged, "{stem}: 表数据暂存失败");
            // 宽窗口里详情默认就开着，窄窗口要用户自己打开。
            if name == "table-record" && !cx.update(|cx| pane.read(cx).record_shown()) {
                stage.act(cx, &["grid-record-toggle"]);
            }
            if name == "table-filtered" {
                let before = cx.update(|cx| view.read(cx).table_cell(2, 3, cx));
                stage.edit(cx, |_, cx| pane.update(cx, |pane, _| pane.choose_cell(2, 3)));
                stage.act(cx, &["grid-filter-value"]);
                stage.until(cx, "筛选结果", |_, cx| {
                    let pane = pane.read(cx);
                    pane.loaded_len() > 0 && (0..5).all(|row| pane.cell(row, 3) == before)
                })
                .await?;
            }
            if name == "table-no-match" {
                stage.act(cx, &["grid-find-toggle"]);
                stage.until_visible(cx, "grid-search").await?;
                t9_wait(cx, 400).await;
                window
                    .update(cx, |_, window, cx| {
                        window.click("grid-search", cx);
                        window.render_frame(cx);
                        window.input("no-such-order", cx);
                        window.render_frame(cx);
                    })
                    .map_err(|error| error.to_string())?;
                // 已读取的行里没有命中，再扩大到整表：结果为空。
                stage.until_visible(cx, "grid-find-count").await?;
                stage.act(cx, &["grid-find-scope"]);
                stage.until(cx, "无匹配", |_, cx| pane.read(cx).loaded_len() == 0).await?;
            }
        }
        "exchange-export" => {
            stage.open_table(cx, ORDERS_SPEC).await?;
            stage.act(cx, &["open-exchange"]);
        }
        "sidebar-shortcuts" => {
            stage.open_table(cx, CUSTOMERS_SPEC).await?;
            stage.open_table(cx, ORDERS_SPEC).await?;
            stage.edit(cx, |view, _| {
                let target = |connection: &str, name: &str| crate::app::model::ObjectTarget::new(connection, connection, "main", "", name, "sqlite", "dev");
                for pinned in [target("shop-main", "orders"), target("demo-uat", "orders"), target("old-demo", "invoices")] {
                    view.model.toggle_object_pin(pinned);
                }
            });
            stage.act(cx, &["sidebar-section:objects", "reveal-active-tab"]);
            // 定位高亮淡出后再拍，留下平时的选中样式。
            t9_wait(cx, 2500).await;
        }
        "sidebar-queries" | "sidebar-history" => {
            stage.open_table(cx, ORDERS_SPEC).await?;
            stage.act(cx, &["history"]);
            stage.until(cx, "历史清单", |view, _| view.model.history.runs.len() == 7 && view.model.history.saved.len() == 3).await?;
            stage.act(cx, &["back-workspace", &name.replace("sidebar-", "sidebar-section:")]);
        }
        "sidebar-collapsed" => {
            stage.open_table(cx, ORDERS_SPEC).await?;
            stage.edit(cx, |view, _| view.model.shell.sidebar_open = false);
        }
        "split-redis" | "split-mongo" => {
            let redis = name == "split-redis";
            let commands = if redis { ["open-redis:cache|cache|0", "open-redis:cache|cache|1"] } else { ["open-mongo:docs|docs|shop|customers", "open-mongo:docs|docs|shop|orders"] };
            for command in commands {
                stage.act(cx, &[command]);
                stage.until(cx, "这一侧读完", |view, cx| if redis { view.redis().read(cx).scan_done() && !view.redis().read(cx).running() } else { view.mongo().read(cx).collections().len() == 3 && !view.mongo().read(cx).running() }).await?;
                if redis {
                    stage.act(cx, &["redis-select:0"]);
                    stage.until(cx, "键的内容", |view, cx| !view.redis().read(cx).selected().is_empty() && !view.redis().read(cx).running()).await?;
                } else {
                    stage.act(cx, &["mongo-refresh"]);
                    stage.until(cx, "文档", |view, cx| view.mongo().read(cx).documents().len() == 20 && !view.mongo().read(cx).running()).await?;
                }
            }
            stage.act(cx, &["split-move-tab"]);
            let both = cell.width >= 1000.;
            let placed = stage.poll(cx, 20, |window, _| (window.try_find("pane-left").is_some() && window.try_find("pane-right").is_some()) == both).await?;
            ensure!(placed, "{stem}: 没有按宽度并排或合并");
        }
        "split-query-table" | "split-query-query" | "split-transaction" => {
            stage.run_query(cx, CITY_SQL).await?;
            if name == "split-query-table" {
                stage.open_table(cx, ORDERS_SPEC).await?;
                stage.edit(cx, |view, cx| {
                    let pane = view.table_pane(cx).expect("表网格");
                    pane.update(cx, |pane, _| pane.choose_cell(2, 5));
                });
            } else {
                stage.run_query(cx, "SELECT id, order_no, status, amount, created_at\nFROM orders\nWHERE status = 'paid'\nORDER BY id;").await?;
            }
            stage.act(cx, &["split-move-tab"]);
            if name == "split-transaction" {
                stage.act(cx, &["tx-begin"]);
            }
            let both = cell.width >= 1000.;
            stage
                .poll(cx, 20, |window, _| {
                    let cards = window.try_find("pane-left").is_some() && window.try_find("pane-right").is_some();
                    let bars = window.find_all("transaction-bar").len();
                    cards == both && (name != "split-transaction" || bars == if both { 2 } else { 1 })
                })
                .await?
                .then_some(())
                .ok_or_else(|| format!("{stem}: 没有按宽度并排或合并"))?;
        }
        // 概览放在一侧：页边距、搜索框与列按这一侧的宽度排。
        "split-overview" => {
            stage.run_query(cx, CITY_SQL).await?;
            stage.edit(cx, |view, _| view.model.overview_click_connection("shop-main", true));
            stage.until(cx, "概览读取", |view, _| view.model.active_overview().is_some_and(|state| state.load == OverviewLoad::Ready && !state.visible().is_empty())).await?;
            stage.act(cx, &["split-move-tab"]);
            let both = cell.width >= 1000.;
            stage
                .poll(cx, 20, |window, _| (window.try_find("pane-left").is_some() && window.try_find("pane-right").is_some()) == both)
                .await?
                .then_some(())
                .ok_or_else(|| format!("{stem}: 没有按宽度并排或合并"))?;
        }
        // 一侧在等风险确认时想切到另一侧：留在原处，状态栏说明原因。
        "split-risk" => {
            stage.open_table(cx, ORDERS_SPEC).await?;
            stage.edit(cx, |view, cx| open_query(view, cx, "shop-main", "shop-main", "main", "sqlite", "DELETE FROM orders;"));
            stage.until(cx, "编辑器文本", |view, cx| view.query_editor_text(cx) == "DELETE FROM orders;").await?;
            stage.act(cx, &["split-move-tab", "run-script"]);
            stage.until(cx, "风险确认", |view, cx| view.query().read(cx).awaiting_risk_confirmation()).await?;
            stage.act(cx, &["split-focus-other"]);
            if cell.width >= 1000. {
                let held = cx.update(|cx| view.read(cx).model.notice_key == Some("shell.split.layerOpen") && view.read(cx).query().read(cx).awaiting_risk_confirmation());
                ensure!(held, "{stem}: 确认开着时换了侧");
            } else {
                // 合并成一栏时只是换标签：去得了，回来确认还在。
                stage.until(cx, "换到另一个标签", |view, cx| !view.query().read(cx).awaiting_risk_confirmation()).await?;
                stage.act(cx, &["split-focus-other"]);
                stage.until(cx, "确认还在原来的标签上", |view, cx| view.query().read(cx).awaiting_risk_confirmation()).await?;
            }
        }
        // 用户早先把新命令的出厂键改绑给了别的命令。
        "split-shortcut-taken" => {
            stage.act(cx, &["settings", "settings-section-editor"]);
            stage.scroll_to(cx, "settings-page", "keybinding-unbound-split-move-tab").await?;
        }
        "split-shortcut-help" => stage.act(cx, &["help", "help-group:global"]),
        other => return Err(format!("未知页面场景：{other}")),
    }
    let ids = SCENES.iter().chain(SPLIT_SCENES).find(|(scene, _)| *scene == name).map(|(_, ids)| *ids).unwrap_or_default();
    for id in ids {
        // `wide:` 的区域在窄窗里按设计收起或排到首屏之外，只在宽窗核对。
        match id.strip_prefix("wide:") {
            Some(id) if wide => stage.until_visible(cx, id).await?,
            Some(_) => {}
            None => stage.until_visible(cx, id).await?,
        }
    }
    t9_wait(cx, 300).await;
    ux_render(window, cx, 2).await?;
    // 新窗口沿用真实指针的位置，悬停高亮会随机落在某一行：把窗口内的指针停到左上角，前后截图才可比。
    window
        .update(cx, |_, window, cx| {
            let corner = gpui_kit::MouseMoveEvent { position: gpui_kit::point(gpui_kit::px(1.), gpui_kit::px(1.)), pressed_button: None, modifiers: Default::default() };
            window.dispatch_event(gpui_kit::InputEvent::to_platform_input(corner), cx);
        })
        .map_err(|error| error.to_string())?;
    let shot = ux_shot(window, cx, out, stem, cell).await;
    if name == "redis-pubsub" {
        // 订阅线程握着连接服务：拍完就停，隔离目录才删得掉。
        stage.act(cx, &["redis-sub-stop"]);
    }
    if name == "query-transaction" || name == "split-transaction" {
        // 各场景共用一条连接：拍完就回滚，不把事务带进下一张图。
        stage.act(cx, &["tx-rollback"]);
        stage.poll(cx, 20, |window, _| window.find_all("transaction-bar").is_empty()).await?.then_some(()).ok_or("事务没有回滚")?;
    }
    shot
}
}
}
