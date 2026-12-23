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
mod matrix {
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
}

struct UxFixture {
    services: Arc<AppServices>,
    rows: Vec<ConnectionRecord>,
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
    UxFixture { services, rows }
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
    view.model.connections.status.insert("shop-main".into(), LinkStatus::Connected);
    view.model.connections.status.insert("demo-uat".into(), LinkStatus::Connected);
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
            view.perform(cell.density_command(), cx);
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
            let pane = view.query.clone();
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
            view.query.update(cx, |pane, _| pane.request_focus());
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
            let caret = view.read(cx).query.read(cx).active_caret(cx).ok_or_else(|| format!("{stem}: 没有光标"))?;
            ensure!(caret.lines == 4 && caret.chars == sql.chars().count(), "{stem}: 中文多行选区有误");
            let run = window.find("context-act-run");
            let label = crate::i18n::text(cell.locale_enum(), "query.run.selection");
            ensure!(run.label() == Some(label.as_str()), "{stem}: 未切换为运行选中");
            let target = window.find("context-bar-target");
            ensure!(run.bounds().right() <= target.bounds().left(), "{stem}: 执行和目标顺序不符或重叠");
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
            let pane = view.query.clone();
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
            check_english_labels(window, cell, &["query-act-pin"], stem)?;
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
            let pane = view.query.clone();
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
            check_english_labels(window, cell, &["query-act-pin"], stem)?;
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
            let pane = view.read(cx).query.read(cx);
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
            let pane = view.query.clone();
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
    let waiting = cx.update(|cx| view.read(cx).query.read(cx).awaiting_risk_confirmation());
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
    let started = crate::app::shell::tests::t9_poll(cx, 5000, |cx| cx.update(|cx| view.read(cx).query.read(cx).running())).await;
    ensure!(started, "{stem}: 取消用例的查询没有进入运行态");
    cx.update(|cx| view.update(cx, |view, cx| view.perform("request-cancel", cx)));
    let done = crate::app::shell::tests::t9_poll(cx, 20000, |cx| {
        cx.update(|cx| {
            let pane = view.read(cx).query.read(cx);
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
                view.read(cx).query.read(cx).result_timing() == crate::app::views::query::ResultTiming::Cancelled,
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
            for id in ["context-act-preview", "context-act-discard", "context-act-refresh"] {
                let el = window.find(id);
                ensure!(el.visible(), "{stem}: 上下文栏缺少 {id}");
                ensure!(inside_bounds(el.bounds(), window.find("context-bar").bounds()), "{stem}: {id} 不在上下文栏内");
            }
            check_english_labels(window, cell, &["context-act-preview", "context-act-discard", "context-act-refresh"], stem)?;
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
            check_english_labels(window, cell, &["context-act-preview", "context-act-discard", "context-act-refresh"], stem)?;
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
            let pane = view.read(cx).query.read(cx);
            pane.executed() && !pane.running()
        })
    })
    .await;
    ensure!(done, "{stem}: 准备结果来源的查询没有完成：{}", cx.update(|cx| view.read(cx).query_note(cx)));
    cx.update(|cx| {
        view.update(cx, |view, cx| {
            let pane = view.query.clone();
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
            view.query.update(cx, |pane, _cx| pane.request_focus());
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
            let pane = view.query.clone();
            pane.update(cx, |pane, cx| {
                let mut statement = ux_statement(sql, None, &["id", "label"], vec![vec!["1", "order-1"], vec!["2", "order-2"]]);
                statement.truncated = true;
                pane.plant_run(vec![statement], cx);
            });
            view.settle(cx);
            view.query.update(cx, |pane, _cx| pane.request_focus());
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
            let pin = window
                .try_find("query-act-pin")
                .ok_or_else(|| format!("{stem}: 结果区缺少固定动作"))?;
            ensure!(load_more.visible() && load_more.role() == Some(gpui_kit::Role::Button), "{stem}: 加载更多不是可达按钮");
            ensure!(pin.visible() && pin.role() == Some(gpui_kit::Role::Button), "{stem}: 固定动作不是可达按钮");
            ensure!(pin.label().is_some_and(|label| !label.is_empty()), "{stem}: 固定动作缺少可访问名称");
            ensure!(view.read(cx).query_editor_focused(window, cx), "{stem}: 初始焦点不在编辑器");
            window.focus_next(cx);
            window.render_frame(cx);
            ensure!(window.focused(cx).is_some(), "{stem}: 结果区 Tab 后焦点丢失");
            ensure!(!view.read(cx).query_editor_focused(window, cx), "{stem}: Tab 没有从编辑器进入其它控件");
            check_english_labels(window, cell, &["query-load-more", "query-act-pin"], stem)?;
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
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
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
            let skip = |stem: &str| only_for_run.as_deref().is_some_and(|filter| !stem.contains(filter));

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

            let files = UX_FILES.load(Ordering::Relaxed);
            let base_count = base_scenario_list().len();
            let base_shots: u32 = base_scenario_list().iter().map(|(_, _, count)| count).sum();
            let expected_scenarios = (base_cells().len() * base_count) as u32 + 32 + 24 + 26;
            let expected_shots = base_cells().len() as u32 * base_shots + 32 + 24 + 30;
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
            report.push_str(&format!("Matrix: base 4 widths (640/760/900/1360) x 2 locales (zh/en) = 8 cells x {base_count} scenarios; 4 themes x 4 representative cells (1360/760 zh/en, light/dark) x 5 representative surfaces; 3 densities x 4 representative cells x 5 representative surfaces; focus/keyboard matrix in 4 cells (zh/en, compact/standard).\n\n"));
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
            // 关闭合成连接、查询历史连接与保活窗口，让隔离数据文件的句柄释放后再清理目录。
            fixture.services.connections.disconnect("shop-main");
            fixture.services.connections.disconnect("demo-uat");
            let old_history = {
                let mut guard = fixture.services.query.lock_history_for_test().await;
                guard.take()
            };
            drop(old_history);
            let _ = keepalive_window.update(cx, |_, window, _| window.remove_window());
            drop(keepalive_view);
            drop(fixture);
            crate::app::shell::tests::t9_wait(cx, 80).await;
            failures_sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).extend(failures);
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    let failures = failures.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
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
}
