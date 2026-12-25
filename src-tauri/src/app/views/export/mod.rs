//! 导入、导出、全库导出、跨库迁移和任务中心。确认前不写库，取消后不再显示运行中。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::Sizable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, Window, div, px,
};

use crate::ui::kit::{self, Palette, Radius, Space, TypeScale};

use crate::application::AppServices;
use crate::export::{
    commit_import_guarded, export_full, open_import, prefer_cancel, watch_dump, watch_migrate, CancelPoint, CreateColumn, ImportEntry, ImportPreview, LoadedExport,
    Phase, TaskLog, TaskView,
};
use crate::grid::commands::{ExportRequest, TableRef};
use crate::i18n::{self, Locale};
use crate::dump::dump::DumpRequest;
use crate::migrate::migrate::{ColumnPair, MigrateRequest, MigrateTableRef};

/// 交换面板的两种数据来源。表数据可以重新读取全量，查询结果只有本次已读取的行，
/// 两者的目标、列和能力不能混用。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExchangeSourceKind {
    #[default]
    Table,
    Query,
}

impl ExchangeSourceKind {
    /// 来源分段与文字清单里的名称（i18n 键）。
    pub fn label_key(self) -> &'static str {
        match self {
            Self::Table => "ui.exchange.kind.table",
            Self::Query => "ui.exchange.kind.query",
        }
    }

    pub fn is_query(self) -> bool {
        matches!(self, Self::Query)
    }
}

/// 来源的四态（需求 R3 / 规范 S8.5、S12.4）：运行中优先于空态，没有表与没有结果是
/// 两条原因和下一步都不同的空态，就绪时才谈导出能力。四者互斥，界面只认这一份判定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceState {
    /// 来源还在读：表数据读取中，或查询执行中。
    Running,
    /// 当前工作项没有表。
    NoTable,
    /// 有目标但还没有可用的列（查询没有结果、表的列信息未到）。
    NoResult,
    /// 可以导出已读取的行。
    Ready,
}

/// 交换面板里会被挡住的行动作。原因与下一步分开给出，界面、文字清单与测试共用这一份判定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockedAction {
    /// 导出已读取的行。
    ExportLoaded,
    /// 导出全部结果（只有当前表数据支持）。
    ExportFull,
    /// 全库导出。
    Dump,
    /// 跨库迁移。
    Migrate,
}

/// 来源当前已应用的筛选条件：结构化条件、整表关键字和直接 SQL 表达式。
/// 全表导出必须带同一份条件，否则导出的是整张表而不是界面上那一组行。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExchangeCondition {
    pub filters: Vec<crate::grid::commands::FilterArg>,
    pub search: Option<String>,
    pub expression: Option<String>,
}

impl ExchangeCondition {
    /// 有没有会缩小行集合的条件；空关键字、空表达式都不算。
    pub fn narrowing(&self) -> bool {
        !self.filters.is_empty()
            || self.search.as_deref().is_some_and(|text| !text.trim().is_empty())
            || self.expression.as_deref().is_some_and(|text| !text.trim().is_empty())
    }
}

/// 查询结果全量导出的来源：把当前结果集对应的用户原文语句交给流式导出通道，
/// 在同一业务会话上不带读取上限重新执行。多语句、多结果集与固定结果时为 None。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryExportSource {
    pub connection_id: String,
    pub engine: String,
    pub database: String,
    /// 用户原文语句（`StatementView.sql`），不是带读取上限的 `sent_sql`。
    pub sql: String,
    /// 单条语句、单结果集；多语句脚本与多结果集为 false。
    pub single: bool,
}

impl QueryExportSource {
    /// 与导出通道同一份闸门：整段恰好一条语句且守卫判定为只读才允许重新执行。
    pub fn gate(&self) -> Result<String, String> {
        if !self.single {
            return Err(crate::i18n::text(crate::i18n::interface_locale(), "ui.exchange.fullQueryGate"));
        }
        crate::grid::commands::query_export_gate(&self.engine, &self.sql)
    }
}

/// 面板当前展示的来源快照。列、已读取行、目标与全量能力全部随它切换，
/// 不再从 shell 的 table_spec 兜底，避免查询页拿到上一张表的目标。
#[derive(Debug, Default)]
pub struct ExchangeSource {
    pub kind: ExchangeSourceKind,
    /// 来源工作项 id；切换工作项时用它判断是否要重建映射。
    pub item: Option<String>,
    pub table: Option<TableRef>,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: bool,
    /// 来源仍在该工作项上执行（例如查询尚未结束）。
    pub running: bool,
    pub label: String,
    pub context: String,
    /// 这些行读出来时的大字段预览上限。导出前的信封检查按它比较；
    /// None 表示这份行没经过预览截断（例如查询结果），协议形状的普通文本仍是原值。
    pub preview_bytes: Option<usize>,
    /// 当前已应用的条件（R13）；全表导出用同一份，分页/计数/导出口径一致。
    pub condition: ExchangeCondition,
    /// 查询来源可重新执行的语句；表数据来源与不可重新执行的查询结果为 None。
    pub query: Option<QueryExportSource>,
}

impl ExchangeSource {
    pub fn full_available(&self) -> bool {
        if self.running {
            return false;
        }
        match self.kind {
            ExchangeSourceKind::Table => self.table.is_some(),
            // 查询结果要能重新执行才谈全量：单条、只读、闸门通过。
            ExchangeSourceKind::Query => self.query.as_ref().is_some_and(|query| query.gate().is_ok()),
        }
    }

    pub fn has_columns(&self) -> bool {
        !self.columns.is_empty()
    }

    fn table_key(table: &Option<TableRef>) -> Option<(&str, &str, &str, &str)> {
        table
            .as_ref()
            .map(|table| (table.connection_id.as_str(), table.database.as_str(), table.schema.as_str(), table.table.as_str()))
    }
}

/// 导入卡片里的文本框键：目标表名、各列的列名与类型、生产环境确认。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ImportField {
    Table,
    Column(usize),
    Type(usize),
    Confirm,
}

/// 目标表不存在时的建表草稿与预览。确认前可以改列名、类型与可空；预览走既有 DDL 计划。
#[derive(Clone, Debug, Default)]
struct CreateDraft {
    columns: Vec<CreateColumn>,
    plan: Option<crate::export::CreateTablePlan>,
    /// 正在读建表预览。
    loading: bool,
    /// 这条连接按生产处理：执行前必须输入新表名。
    prod: bool,
    /// 生产环境确认输入的新表名。
    typed: String,
    /// 不建表的原因（i18n 键）：文件没有可用列名等。
    problem: Option<&'static str>,
    /// 建表预览的版本；迟到的预览结果只在版本一致时写回。
    generation: u64,
    /// 正在建表并导入。
    running: bool,
    /// 后台任务被取消过：之后不能再声称「没有建表也没有写入」。
    stopped: bool,
}

pub struct ExchangePane {
    services: Arc<AppServices>,
    locale: Locale,
    pub open: bool,
    log: TaskLog,
    preview: Option<ImportPreview>,
    mapping: BTreeMap<String, String>,
    mapping_edited: bool,
    mapping_attempted: bool,
    /// 上一次导入没有返回结果，可能写入了一部分：重新选文件之前不能再确认。
    import_unverified: bool,
    confirmed: bool,
    source: ExchangeSource,
    /// 来源版本；迟到映射结果只在版本一致时写回。
    source_generation: u64,
    format_name: String,
    /// 已读取行的导出上限；None 表示整个已读取范围。
    row_limit: Option<usize>,
    export_request: Option<ExportRequest>,
    /// 查询结果全量导出：已确认「将重新执行这条语句并导出全部行」；来源变化时重置。
    full_acknowledged: bool,
    /// 正在等用户确认重新执行这条语句。
    full_confirm: bool,
    /// 正在跑的查询全量导出（任务 id、连接 id）：取消时据此向服务器发出取消。
    /// 表数据全量导出不记录，取消不会触发服务器端取消。
    full_task: Option<(String, String)>,
    loaded: Option<Arc<crate::export::LoadedExport>>,
    loaded_control: Option<(String, Arc<crate::export::ExportControl>)>,
    dump_request: Option<DumpRequest>,
    migrate_request: Option<MigrateRequest>,
    /// 导入目标表名（可改）；默认取当前表名。
    import_table: String,
    /// 导入卡片里的文本框；值的唯一来源仍是面板自己的状态。
    import_fields: kit::Fields<ImportField>,
    /// 目标表不存在时的建表草稿；目标表已存在时为 None（走字段映射）。
    create: Option<CreateDraft>,
    /// 导入目标检查的版本；表名或来源变了之后，迟到的读取结果不写回。
    import_generation: u64,
    /// 上一次成功选择的保存目录；下次导出从这里开始。
    last_dir: Option<PathBuf>,
    pub notice: String,
    /// 来源切换由外壳决定工作项与来源，面板只把请求交回 Workbench。
    owner: Option<gpui_kit::WeakEntity<crate::app::shell::Workbench>>,
}

impl Drop for ExchangePane {
    fn drop(&mut self) {
        if let Some((_, control)) = &self.loaded_control { control.cancel(); }
    }
}

impl ExchangePane {
    pub(crate) fn attach_owner(&mut self, owner: gpui_kit::WeakEntity<crate::app::shell::Workbench>) {
        self.owner = Some(owner);
    }

    /// 面板按钮的唯一样本来回外壳：切换来源必须走 Workbench::perform。
    pub(crate) fn request_source(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(owner) = self.owner.clone() else { return };
        let id = id.to_owned();
        // 面板正在更新时不能同步回头更新外壳（会重入面板）；defer 到本轮结束再切换来源。
        cx.defer(move |cx| {
            if let Some(owner) = owner.upgrade() {
                owner.update(cx, |view, cx| view.perform(&id, cx));
            }
        });
    }

    pub fn new(services: Arc<AppServices>) -> Self {
        Self {
            services,
            locale: Locale::ZhCn,
            open: false,
            log: TaskLog::default(),
            preview: None,
            mapping: BTreeMap::new(),
            mapping_edited: false,
            mapping_attempted: false,
            confirmed: false,
            import_unverified: false,
            source: ExchangeSource::default(),
            source_generation: 0,
            format_name: "csv".to_owned(),
            row_limit: None,
            export_request: None,
            full_acknowledged: false,
            full_confirm: false,
            full_task: None,
            loaded: None,
            loaded_control: None,
            dump_request: None,
            migrate_request: None,
            import_table: String::new(),
            import_fields: kit::Fields::default(),
            create: None,
            import_generation: 0,
            last_dir: None,
            notice: String::new(),
            owner: None,
        }
    }

    pub fn set_locale(&mut self, locale: Locale) {
        self.locale = locale;
    }

    pub fn running(&self) -> bool {
        self.log.running()
    }

    pub fn tasks(&self) -> &[TaskView] {
        &self.log.tasks
    }

    pub fn stage_table(&mut self, table: TableRef) {
        self.source.table = Some(table);
    }

    pub fn stage_export(&mut self, request: ExportRequest) {
        self.export_request = Some(request);
    }

    pub fn stage_loaded(&mut self, loaded: crate::export::LoadedExport) {
        self.loaded = Some(Arc::new(loaded));
    }

    pub fn stage_dump(&mut self, request: DumpRequest) {
        self.dump_request = Some(request);
    }

    pub fn stage_migrate(&mut self, request: MigrateRequest) {
        self.migrate_request = Some(request);
    }

    /// 把面板绑定到当前来源。来源类型、工作项、目标表或列发生变化时重建映射，
    /// 旧来源的映射绝不沿用到新来源。
    pub fn bind_source(&mut self, source: ExchangeSource) {
        let changed = self.source.kind != source.kind
            || self.source.item != source.item
            || ExchangeSource::table_key(&self.source.table) != ExchangeSource::table_key(&source.table)
            || self.source.columns != source.columns;
        if changed {
            self.source_generation = self.source_generation.wrapping_add(1);
            self.mapping.clear();
            self.mapping_edited = false;
            self.mapping_attempted = false;
            self.confirmed = false;
            self.row_limit = None;
            self.full_acknowledged = false;
            self.full_confirm = false;
            self.reset_import_target(source.table.as_ref().map(|table| table.table.as_str()));
        }
        self.source = source;
    }

    /// 目标表名回到来源的默认（当前表名），并作废上一次的建表草稿与读取结果。
    fn reset_import_target(&mut self, table_name: Option<&str>) {
        self.import_table = table_name.unwrap_or_default().to_owned();
        self.create = None;
        self.import_generation = self.import_generation.wrapping_add(1);
    }

    /// 导入写到哪里：表工作项取它的库与模式，查询工作项取页签目标库与引擎默认模式；表名取输入框。
    fn import_target(&self) -> Option<TableRef> {
        let name = self.import_table.trim();
        if name.is_empty() {
            return None;
        }
        match self.source.kind {
            ExchangeSourceKind::Table => self.source.table.as_ref().map(|table| TableRef { table: name.to_owned(), ..copy_table(table) }),
            ExchangeSourceKind::Query => {
                let query = self.source.query.as_ref()?;
                let engine = crate::connections::model::Engine::parse(&query.engine).ok()?;
                Some(TableRef {
                    connection_id: query.connection_id.clone(),
                    database: query.database.clone(),
                    schema: crate::adapters::catalog_of(engine).default_schema().unwrap_or_default().to_owned(),
                    table: name.to_owned(),
                    engine: query.engine.clone(),
                    include_foreign_keys: false,
                })
            }
        }
    }

    pub fn source(&self) -> &ExchangeSource {
        &self.source
    }

    pub fn source_generation(&self) -> u64 {
        self.source_generation
    }

    pub fn ensure_mapping(&mut self, cx: &mut Context<Self>) {
        if self.preview.is_some()
            && self.import_target().is_some()
            && self.mapping.is_empty()
            && !self.mapping_edited
            && !self.mapping_attempted
        {
            self.mapping_attempted = true;
            self.queue_mapping(cx);
        }
    }

    /// 表名改了之后重新检查目标：映射与建表草稿都作废，按新表名再读一次。
    fn retarget_import(&mut self, cx: &mut Context<Self>) {
        self.import_generation = self.import_generation.wrapping_add(1);
        self.mapping.clear();
        self.mapping_edited = false;
        self.mapping_attempted = false;
        self.confirmed = false;
        self.create = None;
        self.ensure_mapping(cx);
    }

    pub fn command(&mut self, id: &str, cx: &mut Context<Self>) {
        match id {
            "exchange-cancel-import" => self.cancel_import(),
            "exchange-confirm" => self.confirm(cx),
            "exchange-create-cancel" => self.cancel_create(),
            "exchange-create-run" => self.start_create(cx),
            "exchange-pick" => self.pick(cx),
            "exchange-export-loaded" => self.prompt_save(SaveKind::Loaded, cx),
            "exchange-export-full" => self.prompt_save(SaveKind::Full, cx),
            "exchange-full-confirm" => {
                self.full_confirm = false;
                self.full_acknowledged = true;
                self.prompt_save(SaveKind::Full, cx);
            }
            "exchange-full-cancel" => {
                self.full_confirm = false;
                self.notice = String::new();
            }
            "exchange-dump" => self.prompt_save(SaveKind::Dump, cx),
            "exchange-migrate" => self.prompt_migrate(cx),
            "exchange-task-cancel" => self.cancel_current(),
            "exchange-clear" => self.log.clear_finished(),
            other if other.starts_with("exchange-format:") => {
                self.format_name = other.trim_start_matches("exchange-format:").to_owned();
            }
            other if other.starts_with("exchange-range:") => {
                self.apply_range(other.trim_start_matches("exchange-range:"));
            }
            other if other.starts_with("exchange-map:") => self.edit_mapping(other),
            other if other.starts_with("exchange-create-null:") => {
                if let Ok(index) = other.trim_start_matches("exchange-create-null:").parse::<usize>() {
                    self.toggle_create_nullable(index, cx);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    fn apply_range(&mut self, text: &str) {
        self.row_limit = match text {
            "all" => None,
            value => value.parse::<usize>().ok().filter(|limit| *limit > 0),
        };
    }

    /// 已读取行的导出范围。上限小于当前行数时标记为截断，任务和文件都只写这段。
    fn rows_for_export(&self) -> (Vec<Vec<Option<String>>>, bool) {
        let limit = self.row_limit.unwrap_or(self.source.rows.len()).min(self.source.rows.len());
        (self.source.rows[..limit].to_vec(), limit < self.source.rows.len())
    }

    pub fn preview_file(&mut self, path: PathBuf, entry: ImportEntry, cx: &mut Context<Self>) {
        let services_locale = self.locale;
        let view = cx.entity().downgrade();
        let path = path.display().to_string();
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = open_import(&path, entry).await;
                let _ = tx.send(result);
            });
            if let Ok(result) = rx.await {
                cx.update(|cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |this, cx| {
                            match result {
                                Ok(preview) => {
                                    this.notice = preview.notice.clone();
                                    this.mapping.clear();
                                    this.mapping_edited = false;
                                    this.mapping_attempted = false;
                                    this.confirmed = false;
                                    // 重新选了文件：用户已经看过说明，从头确认。
                                    this.import_unverified = false;
                                    let default_table = this.source.table.as_ref().map(|table| table.table.clone());
                                    this.reset_import_target(default_table.as_deref());
                                    this.preview = Some(preview);
                                    this.ensure_mapping(cx);
                                }
                                Err(message) => {
                                    this.preview = None;
                                    this.confirmed = false;
                                    this.create = None;
                                    this.notice = crate::ddl::english::localize(&message, this.locale);
                                }
                            }
                            let _ = services_locale;
                            cx.notify();
                        });
                    }
                });
            }
        })
        .detach();
    }

    fn pick(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from(i18n::text(self.locale, "export.import.choose"))),
        });
        cx.spawn(async move |this, cx| {
            let message = receiver.await;
            cx.update(|cx| {
                let _ = this.update(cx, |pane, cx| pane.finish_pick(message, cx));
            });
        })
        .detach();
    }

    fn finish_pick<E: std::fmt::Display>(
        &mut self,
        message: Result<Result<Option<Vec<PathBuf>>, E>, futures::channel::oneshot::Canceled>,
        cx: &mut Context<Self>,
    ) {
        match message {
            Ok(Ok(Some(paths))) => {
                if let Some(path) = paths.into_iter().next() {
                    match crate::app::accept_open_path(&path) {
                        Ok(path) => {
                            self.open = true;
                            self.preview_file(path, ImportEntry::Dialog, cx);
                        }
                        Err(error) => self.notice = error,
                    }
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => self.notice = error.to_string(),
            Err(error) => self.notice = error.to_string(),
        }
        cx.notify();
    }

    fn edit_mapping(&mut self, id: &str) {
        let Some(body) = id.strip_prefix("exchange-map:") else { return };
        let Some((field, source)) = body.split_once('=') else { return };
        self.mapping_edited = true;
        if source.is_empty() {
            self.mapping.remove(field);
        } else {
            self.mapping.insert(field.to_owned(), source.to_owned());
        }
    }

    fn cancel_import(&mut self) {
        self.confirmed = false;
        self.services.tasks.cancel_owner_tasks("import");
        self.notice = i18n::text(self.locale, "export.import.unconfirmed");
        self.mark_cancelled("import");
    }

    fn queue_mapping(&mut self, cx: &mut Context<Self>) {
        let (Some(preview), Some(table)) = (self.preview.clone(), self.import_target()) else { return };
        let generation = self.source_generation;
        let import_generation = self.import_generation;
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        let target = table.clone();
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = crate::application::grid::describe(&services.connections, &target).await;
                let _ = tx.send(result);
            });
            if let Ok(result) = rx.await {
                cx.update(|cx| {
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |this, cx| {
                            // 来源或目标表已经换了：旧目标的映射与建表草稿都不能写回新目标。
                            if generation != this.source_generation || import_generation != this.import_generation {
                                return;
                            }
                            match result {
                                Ok(schema) => {
                                    let fields = schema
                                        .columns
                                        .iter()
                                        .map(|column| crate::export::TableField { name: column.name.clone(), nullable: column.nullable, auto: column.auto })
                                        .collect::<Vec<_>>();
                                    let mapped = crate::export::suggest_mapping(&fields, &preview.table.columns);
                                    // 目标表存在：回到字段映射，不出现建表入口。
                                    this.create = None;
                                    let _ = this.apply_mapping(generation, mapped);
                                }
                                Err(message) => this.enter_create(&preview, &table, message, cx),
                            }
                            cx.notify();
                        });
                    }
                });
            }
        })
        .detach();
    }

    /// 目标表读不到时进入「新建表并导入」：按文件全部行推断列类型，再读一次建表预览。
    /// 没有结构编辑的引擎（Redis、MongoDB）没有建表入口；文件没有可用列名时不建表并说明原因。
    fn enter_create(&mut self, preview: &ImportPreview, table: &TableRef, reason: String, cx: &mut Context<Self>) {
        if crate::adapters::ddl::ddl_named(&table.engine).is_none() {
            self.create = None;
            self.notice = crate::ddl::english::localize(&reason, self.locale);
            return;
        }
        if let Some(problem) = crate::export::column_name_problem(&preview.table) {
            self.create = Some(CreateDraft { problem: Some(problem), ..CreateDraft::default() });
            self.notice = i18n::text(self.locale, problem);
            return;
        }
        self.create = Some(CreateDraft { columns: crate::export::create_columns(&table.engine, &preview.table), ..CreateDraft::default() });
        self.notice = i18n::text(self.locale, "export.create.notice");
        self.request_create_plan(cx);
    }

    /// 按当前草稿读一次建表预览（计划与结构页同一条通道）。迟到的预览只在草稿、来源与目标表
    /// 都还是同一代时写回，否则旧表名的语句会显示在新草稿里。
    fn request_create_plan(&mut self, cx: &mut Context<Self>) {
        let Some(table) = self.import_target() else { return };
        let Some(draft) = self.create.as_mut() else { return };
        draft.loading = true;
        draft.generation = draft.generation.wrapping_add(1);
        let generation = draft.generation;
        let import_generation = self.import_generation;
        let source_generation = self.source_generation;
        let columns = draft.columns.clone();
        let connection_id = table.connection_id.clone();
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = crate::export::preview_create_table(&services.connections, &table, &columns).await;
                let _ = tx.send(result);
            });
            if let Ok(result) = rx.await {
                cx.update(|cx| {
                    // 生产判断由外壳按连接此刻的标签现算：面板不自己猜环境。
                    let prod = view
                        .upgrade()
                        .and_then(|pane| pane.read(cx).owner.clone())
                        .and_then(|owner| owner.upgrade())
                        .is_some_and(|workbench| workbench.read(cx).model.connection_is_prod(&connection_id));
                    if let Some(view) = view.upgrade() {
                        view.update(cx, |this, cx| {
                            if this.import_generation != import_generation || this.source_generation != source_generation {
                                return;
                            }
                            if let Some(draft) = this.create.as_mut() {
                                if draft.generation != generation {
                                    return;
                                }
                                draft.loading = false;
                                draft.prod = prod;
                                match result {
                                    Ok(plan) => draft.plan = Some(plan),
                                    Err(message) => {
                                        draft.plan = None;
                                        this.notice = crate::ddl::english::localize(&message, this.locale);
                                    }
                                }
                            }
                            cx.notify();
                        });
                    }
                });
            }
        })
        .detach();
    }

    /// 建表并导入现在能不能执行：有可执行的预览、不在读取或执行中、没被取消过；生产环境还要输入新表名。
    fn create_ready(&self) -> bool {
        let Some(draft) = &self.create else { return false };
        if draft.running || draft.loading || draft.stopped || draft.problem.is_some() || draft.columns.is_empty() {
            return false;
        }
        if !draft.plan.as_ref().is_some_and(|plan| plan.executable()) {
            return false;
        }
        !draft.prod || draft.typed.trim() == self.import_table.trim()
    }

    /// 取消建表：还没开始时不发出任何语句；已经在跑时真正取消后台任务（建表与逐行写入都停），
    /// 提示如实说已完成的范围，不声称「没有建表也没有写入」。跑过之后再取消同样不能这么声称。
    fn cancel_create(&mut self) {
        let running = self.create.as_ref().is_some_and(|draft| draft.running);
        if running {
            self.services.tasks.cancel_owner_tasks("import");
            self.mark_cancelled("import");
            if let Some(draft) = self.create.as_mut() {
                draft.stopped = true;
            }
            // 运行中取消：CREATE TABLE 可能已经发出且无法撤回，提示要说清楚这一点。
            let done = self.log.tasks.iter().rev().find(|task| task.kind == "import").map(|task| task.done_rows).unwrap_or(0);
            self.notice = i18n::fill(&i18n::text(self.locale, "export.create.cancelRunning"), &[("done", &done.to_string())]);
            return;
        }
        let stopped = self.create.as_ref().is_some_and(|draft| draft.stopped);
        self.create = None;
        self.notice = i18n::text(self.locale, if stopped { "export.create.cancelledAfterRun" } else { "export.create.cancelled" });
    }

    /// 建表并导入：先经既有 DDL 执行通道建表，成功后才走既有写入。
    /// 执行前按连接此刻的标签重算一次生产状态：草稿生成之后标签可能改过。
    fn start_create(&mut self, cx: &mut Context<Self>) {
        if self.log.tasks.iter().any(|task| task.kind == "import" && task.running_now()) {
            self.notice = i18n::text(self.locale, "ui.exchange.importBusy");
            return;
        }
        if self.import_unverified {
            self.notice = i18n::text(self.locale, "ui.exchange.importUnknown");
            return;
        }
        let Some(table) = self.import_target() else {
            self.notice = i18n::text(self.locale, "export.import.unconfirmed");
            return;
        };
        if self.create.as_ref().is_none_or(|draft| draft.plan.as_ref().is_none_or(|plan| !plan.executable())) {
            self.notice = i18n::text(self.locale, "export.create.notReady");
            return;
        }
        let connection_id = table.connection_id.clone();
        let view = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            cx.update(|cx| {
                let prod = view
                    .upgrade()
                    .and_then(|pane| pane.read(cx).owner.clone())
                    .and_then(|owner| owner.upgrade())
                    .is_some_and(|workbench| workbench.read(cx).model.connection_is_prod(&connection_id));
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| this.begin_create(prod, &connection_id, cx));
                }
            });
        })
        .detach();
    }

    /// 执行前写回此刻的生产状态；生产环境没输入新表名就不执行。返回是否放行。
    fn apply_prod_before_run(&mut self, prod: bool) -> bool {
        if let Some(draft) = self.create.as_mut() {
            draft.prod = prod;
        }
        self.create_ready()
    }

    /// 此刻的导入目标是不是还算生产状态时的那个连接：这一跳之间换了连接就不能拿旧判定放行。
    fn target_connection_matches(&self, connection_id: &str) -> bool {
        self.import_target().is_some_and(|table| table.connection_id == connection_id)
    }

    /// 真正开始建表并导入：到这一步生产状态已经是此刻的，条件不满足就不发出任何语句。
    /// 生产状态是按 `connection_id` 算的：这一跳之间目标连接若换了，就不能拿旧连接的判定放行。
    fn begin_create(&mut self, prod: bool, connection_id: &str, cx: &mut Context<Self>) {
        if self.log.tasks.iter().any(|task| task.kind == "import" && task.running_now()) {
            self.notice = i18n::text(self.locale, "ui.exchange.importBusy");
            return;
        }
        if self.import_unverified {
            self.notice = i18n::text(self.locale, "ui.exchange.importUnknown");
            return;
        }
        let (Some(preview), Some(table)) = (self.preview.clone(), self.import_target()) else {
            self.notice = i18n::text(self.locale, "export.import.unconfirmed");
            return;
        };
        if !self.target_connection_matches(connection_id) {
            self.notice = i18n::text(self.locale, "export.create.targetChanged");
            cx.notify();
            return;
        }
        let Some(draft) = self.create.clone() else { return };
        let Some(plan) = draft.plan.clone().filter(|plan| plan.executable()) else {
            self.notice = i18n::text(self.locale, "export.create.notReady");
            return;
        };
        if !self.apply_prod_before_run(prod) {
            self.notice = i18n::text(self.locale, "export.create.notReady");
            cx.notify();
            return;
        }
        if let Some(running) = self.create.as_mut() {
            running.running = true;
        }
        let token = self.services.tasks.begin("import");
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        self.log.push(TaskView::running("import", "import", i18n::text(self.locale, "export.task.running")));
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = crate::export::create_table_and_import(&services.connections, &services.tasks, token, &table, &preview.table, &draft.columns, &plan.sql, true).await;
                let _ = tx.send(result);
            });
            let settled = rx.await;
            cx.update(|cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| {
                        this.finish_import(settled, cx);
                    });
                }
            });
        })
        .detach();
    }

    /// 导入任务结束：取消优先于迟到成功；建表失败与部分成功都如实报告。
    fn finish_import(&mut self, settled: Result<Result<crate::export::ImportReport, String>, tokio::sync::oneshot::error::RecvError>, cx: &mut Context<Self>) {
        if let Some(draft) = self.create.as_mut() {
            draft.running = false;
        }
        let created = matches!(settled, Ok(Ok(ref report)) if report.success) && self.create.is_some();
        let task = match settled {
            Ok(Ok(report)) if report.cancelled => TaskView::finish("import", "import", Phase::Cancelled, report.applied as u64, report.message, None),
            Ok(Ok(report)) if report.success => TaskView::finish("import", "import", Phase::Done, report.applied as u64, report.message, None),
            Ok(Ok(report)) if report.applied == 0 && !report.wrote => TaskView::finish("import", "import", Phase::Blocked, 0, report.message, None),
            Ok(Ok(report)) => TaskView::finish("import", "import", Phase::Partial, report.applied as u64, report.message, None),
            Ok(Err(message)) => TaskView::finish("import", "import", Phase::Failed, 0, message, None),
            Err(_) => {
                self.import_unverified = true;
                self.confirmed = false;
                TaskView::finish("import", "import", Phase::Failed, 0, i18n::text(self.locale, "ui.exchange.importUnknown"), None)
            }
        };
        let cancelled = self.log.tasks.iter().any(|item| item.id == "import" && item.phase == Phase::Cancelled);
        let task = prefer_cancel(task, cancelled);
        self.notice = task.detail.clone();
        self.log.push(task);
        if created {
            // 表已经建好：回到字段映射，不再留着会撞上「表已存在」的建表草稿。
            self.create = None;
            self.mapping.clear();
            self.mapping_edited = false;
            self.mapping_attempted = false;
            self.ensure_mapping(cx);
        }
        cx.notify();
    }

    /// 导入目标的引擎 id：类型下拉的候选按它取。
    fn import_engine(&self) -> String {
        match self.source.kind {
            ExchangeSourceKind::Table => self.source.table.as_ref().map(|table| table.engine.clone()).unwrap_or_default(),
            ExchangeSourceKind::Query => self.source.query.as_ref().map(|query| query.engine.clone()).unwrap_or_default(),
        }
    }

    /// 导入来源能不能给出连接与库：有当前表，或有可重新执行的查询结果。
    fn import_base_available(&self) -> bool {
        match self.source.kind {
            ExchangeSourceKind::Table => self.source.table.is_some(),
            ExchangeSourceKind::Query => self.source.query.is_some(),
        }
    }

    /// 改某一列的类型：草稿变了就要重新读一次建表预览；提示按新类型重新评估，
    /// 改回装不下的类型时提示会重新出现。
    fn set_create_type(&mut self, index: usize, value: String, cx: &mut Context<Self>) {
        if let Some(draft) = self.create.as_mut() {
            if let Some(column) = draft.columns.get_mut(index) {
                column.note = column.note_for(&value);
                column.type_name = value;
            }
        }
        self.request_create_plan(cx);
    }

    /// 改某一列的可空：同样要重新读一次建表预览。
    fn toggle_create_nullable(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(draft) = self.create.as_mut() {
            if let Some(column) = draft.columns.get_mut(index) {
                column.nullable = !column.nullable;
            }
        }
        self.request_create_plan(cx);
    }

    /// 迟到的映射结果只有在来源版本仍一致时才应用。
    fn apply_mapping(&mut self, generation: u64, mapping: BTreeMap<String, String>) -> bool {
        if generation != self.source_generation || self.mapping_edited {
            return false;
        }
        self.mapping = mapping;
        true
    }

    #[cfg(test)]
    pub fn apply_mapping_for(&mut self, generation: u64, mapping: BTreeMap<String, String>) -> bool {
        self.apply_mapping(generation, mapping)
    }

    #[cfg(test)]
    pub fn mapping(&self) -> &BTreeMap<String, String> {
        &self.mapping
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        if self.log.tasks.iter().any(|task| task.kind == "import" && task.running_now()) {
            self.notice = i18n::text(self.locale, "ui.exchange.importBusy");
            return;
        }
        if self.import_unverified {
            self.notice = i18n::text(self.locale, "ui.exchange.importUnknown");
            return;
        }
        let (Some(preview), Some(table)) = (self.preview.clone(), self.import_target()) else {
            self.notice = i18n::text(self.locale, "export.import.unconfirmed");
            return;
        };
        if let Some(key) = block_unmapped(self.mapping_edited, &self.mapping) {
            let message = i18n::text(self.locale, key);
            self.confirmed = false;
            self.notice = message.clone();
            self.log.push(TaskView::finish("import", "import", Phase::Blocked, 0, message, None));
            return;
        }
        self.confirmed = true;
        let token = self.services.tasks.begin("import");
        let mapping = self.mapping.clone();
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        self.log.push(TaskView::running("import", "import", i18n::text(self.locale, "export.task.running")));
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = commit_import_guarded(&services.connections, &services.tasks, token, &table, &preview.table, &mapping, true).await;
                let _ = tx.send(result);
            });
            let settled = rx.await;
            cx.update(|cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| this.finish_import(settled, cx));
                }
            });
        })
        .detach();
    }

    fn prompt_save(&mut self, kind: SaveKind, cx: &mut Context<Self>) {
        // 先挡住来源本身不能导出的情况，避免先弹出保存对话框再报失败。
        if self.source.kind.is_query() {
            match kind {
                SaveKind::Full => {
                    // 查询结果的全量导出会重新执行这条语句：先确认，再选保存路径。
                    // 来源还在执行时交给下面统一的「来源正在执行」说明，不在这里重复判定。
                    if !self.source.running {
                        if !self.source.full_available() {
                            self.block("full", "export", i18n::text(self.locale, "ui.exchange.fullQueryGate"));
                            return;
                        }
                        if !self.full_acknowledged {
                            self.full_confirm = true;
                            self.notice = i18n::text(self.locale, "ui.exchange.fullConfirm");
                            return;
                        }
                    }
                }
                SaveKind::Dump => {
                    self.block("dump", "dump", i18n::text(self.locale, "ui.exchange.dumpQueryOnly"));
                    return;
                }
                SaveKind::Loaded => {}
            }
        }
        // 全库导出读的是整个库（连接、引擎、库名），与当前来源已读取的行无关，读取中也可以开始；
        // 导出已读取的行与全量导出必须等这次读取结束，否则会写出半份数据。
        if self.source.running && !matches!(kind, SaveKind::Dump) {
            let (id, owner) = save_slot(kind);
            self.block(id, owner, i18n::text(self.locale, "ui.exchange.sourceRunning"));
            return;
        }
        if matches!(kind, SaveKind::Loaded) {
            if self.loaded_control.is_some() { self.notice = i18n::text(self.locale, "export.task.running"); return; }
            if let Some(loaded) = self.loaded.take() {
                self.launch_loaded(loaded, cx);
                return;
            }
        }
        if let Some(request) = self.export_request.take() {
            if matches!(kind, SaveKind::Full) {
                self.launch_full(request, cx);
                return;
            }
        }
        if let Some(request) = self.dump_request.take() {
            if matches!(kind, SaveKind::Dump) {
                self.spawn_dump(request, CancelPoint::No, cx);
                return;
            }
        }
        let suggested = suggested_file_name(&self.source, kind, &self.format_name, chrono::Local::now());
        let directory = export_dir(self.last_dir.as_deref());
        let receiver = cx.prompt_for_new_path(&directory, Some(&suggested));
        cx.spawn(async move |this, cx| {
            let message = receiver.await;
            cx.update(|cx| {
                let _ = this.update(cx, |pane, cx| pane.finish_save(kind, message, cx));
            });
        })
        .detach();
    }

    fn finish_save<E: std::fmt::Display>(
        &mut self,
        kind: SaveKind,
        message: Result<Result<Option<PathBuf>, E>, futures::channel::oneshot::Canceled>,
        cx: &mut Context<Self>,
    ) {
        let path = match message {
            Ok(Ok(Some(path))) => match crate::app::accept_save_path(&path) {
                Ok(path) => {
                    self.last_dir = path.parent().filter(|dir| dir.is_dir()).map(PathBuf::from);
                    path
                }
                Err(error) => {
                    let (id, kind) = save_slot(kind);
                    self.fail_open(id, kind, error);
                    cx.notify();
                    return;
                }
            },
            Ok(Ok(None)) => {
                // 取消了保存对话框：这次确认作废，下次还要重新确认。
                self.full_acknowledged = false;
                self.full_confirm = false;
                return;
            }
            Ok(Err(error)) => {
                let (id, kind) = save_slot(kind);
                self.fail_open(id, kind, error.to_string());
                cx.notify();
                return;
            }
            Err(error) => {
                let (id, kind) = save_slot(kind);
                self.fail_open(id, kind, error.to_string());
                cx.notify();
                return;
            }
        };
        match kind {
            SaveKind::Loaded => { if let Some(spec) = self.prepare_loaded(path) { self.launch_loaded(Arc::new(spec), cx); } },
            SaveKind::Full => self.start_full(path, cx),
            SaveKind::Dump => self.start_dump(path, cx),
        }
        cx.notify();
    }

    fn prepare_loaded(&mut self, path: PathBuf) -> Option<LoadedExport> {
        if self.loaded_control.is_some() { self.notice = i18n::text(self.locale, "export.task.running"); return None; }
        if self.source.running {
            self.block("loaded", "export", i18n::text(self.locale, "ui.exchange.queryRunningExport"));
            return None;
        }
        if !self.source.has_columns() {
            self.block("loaded", "export", self.empty_reason());
            return None;
        }
        // 预览信封不是原值：先在网格里读取完整值，导出写的是同一次定位读到的原值。
        if self
            .source
            .rows
            .iter()
            .flatten()
            .flatten()
            .any(|value| crate::grid::looks_like_preview(value, self.source.preview_bytes))
        {
            self.block("loaded", "export", i18n::text(self.locale, "grid.export.needFull").to_owned());
            return None;
        }
        let table_name = self.source.table.as_ref().map(|table| table.table.clone()).unwrap_or_else(|| "查询结果".to_owned());
        let schema = self.source.table.as_ref().map(|table| table.schema.clone()).unwrap_or_default();
        let (rows, limited) = self.rows_for_export();
        let spec = LoadedExport {
            id: format!("loaded-{}", uuid::Uuid::new_v4()),
            format: self.format_name.clone(),
            path,
            columns: self.source.columns.clone(),
            rows,
            truncated: self.source.truncated || limited,
            delimiter: ',',
            null_token: "NULL".to_owned(),
            bom: self.format_name != "json",
            table: table_name,
            schema,
            cancel_after_rows: None,
            fail_after_rows: None,
        };
        Some(spec)
    }

    fn finish_loaded(&mut self, task: TaskView) {
        self.notice = task.detail.clone();
        self.log.push(task);
    }

    #[cfg(test)]
    fn start_loaded(&mut self, path: PathBuf) {
        if let Some(spec) = self.prepare_loaded(path) { self.finish_loaded(crate::export::export_loaded(&spec)); }
    }

    fn launch_loaded(&mut self, spec: Arc<LoadedExport>, cx: &mut Context<Self>) {
        if self.loaded_control.is_some() {
            self.notice = i18n::text(self.locale, "export.task.running");
            return;
        }
        let control = Arc::new(crate::export::ExportControl::default());
        self.loaded_control = Some((spec.id.clone(), Arc::clone(&control)));
        self.log.push(TaskView::running(&spec.id, "export", i18n::text(self.locale, "export.task.running")));
        let id = spec.id.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        crate::app::views::grid::runtime_for_views().spawn(async move {
            let result = tokio::task::spawn_blocking(move || spec.write_controlled(&control)).await;
            let task = result.unwrap_or_else(|error| TaskView::finish(id, "export", Phase::Failed, 0, error.to_string(), None));
            let _ = tx.send(task);
        });
        let owner = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let Ok(task) = rx.await else { return };
            cx.update(|cx| {
                let Some(owner) = owner.upgrade() else { return };
                owner.update(cx, |pane, cx| {
                    let cancelled = pane.log.tasks.iter().any(|old| old.id == task.id && old.phase == Phase::Cancelled);
                    if pane.loaded_control.as_ref().is_some_and(|(id, _)| id == &task.id) { pane.loaded_control = None; }
                    pane.finish_loaded(prefer_cancel(task, cancelled));
                    cx.notify();
                });
            });
        }).detach();
        cx.notify();
    }

    fn start_full(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.source.running {
            self.block("full", "export", i18n::text(self.locale, "ui.exchange.fullSourceRunning"));
            return;
        }
        let request = if self.source.kind.is_query() {
            let Some(query) = self.source.query.clone() else {
                self.block("full", "export", i18n::text(self.locale, "ui.exchange.fullQueryGate"));
                return;
            };
            // 面板自己给出原因：闸门的判定与导出通道同一份，但界面文案走 i18n，中英文都有。
            if query.gate().is_err() {
                self.block("full", "export", i18n::text(self.locale, "ui.exchange.fullQueryGate"));
                return;
            }
            self.query_full_request(&query, path)
        } else {
            let Some(table) = self.source.table.as_ref().map(copy_table) else {
                self.fail_open("full", "export", i18n::text(self.locale, "ui.exchange.fullNoTable"));
                return;
            };
            self.full_request(table, path)
        };
        // 确认只对这一次导出有效：下一次全量导出还要重新确认。
        self.full_acknowledged = false;
        self.full_confirm = false;
        self.launch_full(request, cx);
    }

    /// 查询结果全量导出的请求：带用户原文语句，不追加读取上限。
    /// 表名只用于 INSERT 格式的落点，与「导出已读取的行」用同一个名字。
    fn query_full_request(&self, query: &QueryExportSource, path: std::path::PathBuf) -> ExportRequest {
        ExportRequest {
            id: format!("full-{}", uuid::Uuid::new_v4()),
            mode: "query".to_owned(),
            table: TableRef {
                connection_id: query.connection_id.clone(),
                database: query.database.clone(),
                schema: String::new(),
                table: "查询结果".to_owned(),
                engine: query.engine.clone(),
                include_foreign_keys: false,
            },
            filters: Vec::new(),
            sort: None,
            search: None,
            filter_expression: None,
            limit: 0,
            truncated: false,
            statement: query.sql.clone(),
            acknowledged: true,
            path: path.display().to_string(),
            delimiter: ",".to_owned(),
            null_token: "NULL".to_owned(),
            // 与「导出已读取的行」同一份规则：除 JSON 外都写 UTF-8 BOM，两条通道的文件逐字节一致。
            bom: self.format_name != "json",
            header: true,
            format: self.format_name.clone(),
        }
    }

    /// 全表导出的请求：带着界面上已应用的同一份条件。SQL 表达式、关键字和结构化条件
    /// 都不另算，否则导出的行会比界面上多。
    fn full_request(&self, table: TableRef, path: std::path::PathBuf) -> ExportRequest {
        ExportRequest {
            id: format!("full-{}", uuid::Uuid::new_v4()),
            mode: "table-full".to_owned(),
            table,
            filters: self.source.condition.filters.clone(),
            sort: None,
            search: self.source.condition.search.clone(),
            filter_expression: self.source.condition.expression.clone(),
            limit: 0,
            truncated: false,
            statement: String::new(),
            acknowledged: true,
            path: path.display().to_string(),
            delimiter: ",".to_owned(),
            null_token: "NULL".to_owned(),
            bom: false,
            header: true,
            format: self.format_name.clone(),
        }
    }

    fn launch_full(&mut self, request: ExportRequest, cx: &mut Context<Self>) {
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        let id = request.id.clone();
        // 只有查询结果的全量导出会重新执行语句：取消时才一并触发服务器端取消。
        // 表数据全量导出不登记，也不覆盖正在跑的查询导出的登记。
        if request.mode == "query" {
            self.full_task = Some((id.clone(), request.table.connection_id.clone()));
        }
        self.log.push(TaskView::running(id.clone(), "export", i18n::text(self.locale, "export.task.running")));
        // 导出进行中按固定间隔重绘已写行数；这条任务结束后重绘循环自己结束。
        let ticker_id = id.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
                let keep = this
                    .update(cx, |pane, cx| {
                        cx.notify();
                        pane.log.tasks.iter().any(|task| task.running_now() && task.id == ticker_id)
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = export_full(&services.connections, &services.tasks, &services.query, &request, false).await;
                let _ = tx.send(result);
            });
            let settled = rx.await;
            cx.update(|cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| {
                        match settled {
                            Ok(result) => this.store_task(&id, "export", result, cx),
                            Err(_) => this.fail_open(&id, "export", i18n::text(this.locale, "ui.exchange.noTaskResult")),
                        }
                        // 只在这条任务仍然登记时清空：新的全量导出已经在跑时不能误清它的连接号。
                        if this.full_task.as_ref().is_some_and(|(task, _)| task == &id) {
                            this.full_task = None;
                        }
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    fn start_dump(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.source.kind.is_query() {
            self.block("dump", "dump", i18n::text(self.locale, "ui.exchange.dumpQueryOnly"));
            return;
        }
        let Some(table) = self.source.table.as_ref().map(copy_table) else {
            self.fail_open("dump", "dump", i18n::text(self.locale, "ui.exchange.dumpNoConnection"));
            return;
        };
        let request = DumpRequest {
            id: format!("dump-{}", uuid::Uuid::new_v4()),
            connection_id: table.connection_id,
            engine: table.engine,
            database: if table.database.is_empty() { "main".to_owned() } else { table.database },
            schemas: Vec::new(),
            tables: Vec::new(),
            include_data: true,
            path: path.display().to_string(),
        };
        self.spawn_dump(request, CancelPoint::No, cx);
    }

    fn prompt_migrate(&mut self, cx: &mut Context<Self>) {
        if self.source.kind.is_query() {
            self.block("migrate", "migrate", i18n::text(self.locale, "ui.exchange.migrateQueryOnly"));
            return;
        }
        if self.source.running {
            self.block("migrate", "migrate", i18n::text(self.locale, "ui.exchange.migrateSourceRunning"));
            return;
        }
        if let Some(request) = self.migrate_request.take() {
            self.spawn_migrate(request, CancelPoint::No, cx);
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from(i18n::text(self.locale, "export.migrate.start"))),
        });
        cx.spawn(async move |this, cx| {
            let message = receiver.await;
            cx.update(|cx| {
                let _ = this.update(cx, |pane, cx| pane.finish_migrate_pick(message, cx));
            });
        })
        .detach();
    }

    fn finish_migrate_pick<E: std::fmt::Display>(
        &mut self,
        message: Result<Result<Option<Vec<PathBuf>>, E>, futures::channel::oneshot::Canceled>,
        cx: &mut Context<Self>,
    ) {
        let path = match message {
            Ok(Ok(Some(paths))) => paths.into_iter().next(),
            Ok(Ok(None)) => None,
            Ok(Err(error)) => {
                self.fail_open("migrate", "migrate", error.to_string());
                cx.notify();
                return;
            }
            Err(error) => {
                self.fail_open("migrate", "migrate", error.to_string());
                cx.notify();
                return;
            }
        };
        let Some(path) = path else {
            cx.notify();
            return;
        };
        let path = match crate::app::accept_open_path(&path) {
            Ok(path) => path,
            Err(error) => {
                self.fail_open("migrate", "migrate", error);
                cx.notify();
                return;
            }
        };
        let Some(source) = self.source.table.as_ref().map(copy_table) else {
            self.fail_open("migrate", "migrate", i18n::text(self.locale, "ui.exchange.migrateNoTable"));
            cx.notify();
            return;
        };
        self.launch_migrate(source, path, cx);
    }

    fn launch_migrate(&mut self, source: TableRef, path: PathBuf, cx: &mut Context<Self>) {
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        let id = format!("migrate-{}", uuid::Uuid::new_v4());
        self.log.push(TaskView::running(id.clone(), "migrate", i18n::text(self.locale, "export.task.running")));
        let fail_id = id.clone();
        let locale = self.locale;
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = async {
                    let target_id = open_sqlite_target(&services.connections, &path, locale).await?;
                    let request = MigrateRequest {
                        id: id.clone(),
                        source: migrate_ref(&source.connection_id, &source.table),
                        target: MigrateTableRef {
                            connection_id: target_id,
                            engine: file_engine_id().to_owned(),
                            database: file_engine_database().to_owned(),
                            schema: source.schema.clone(),
                            table: source.table.clone(),
                        },
                        mapping: Vec::new(),
                        options: None,
                    };
                    // 源引擎以当前表为准，避免 sqlite 辅助函数盖住已连接的引擎名。
                    let mut request = request;
                    request.source.engine = source.engine.clone();
                    request.source.database = if source.database.is_empty() { "main".to_owned() } else { source.database.clone() };
                    request.source.schema = source.schema.clone();
                    watch_migrate(&services.connections, &services.tasks, &request, CancelPoint::No).await
                }
                .await;
                let _ = tx.send(result);
            });
            let settled = rx.await;
            cx.update(|cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| {
                        match settled {
                            Ok(result) => this.store_task(&fail_id, "migrate", result, cx),
                            Err(_) => this.fail_open(&fail_id, "migrate", i18n::text(this.locale, "ui.exchange.migrateUnknown")),
                        }
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    fn spawn_dump(&mut self, request: DumpRequest, stop: CancelPoint, cx: &mut Context<Self>) {
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        let id = request.id.clone();
        self.log.push(TaskView::running(id.clone(), "dump", i18n::text(self.locale, "export.task.running")));
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = watch_dump(&services.connections, &services.tasks, &request, stop).await;
                let _ = tx.send(result);
            });
            let settled = rx.await;
            cx.update(|cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| {
                        match settled {
                            Ok(result) => this.store_task(&id, "dump", result, cx),
                            Err(_) => this.fail_open(&id, "dump", i18n::text(this.locale, "ui.exchange.noTaskResult")),
                        }
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    fn spawn_migrate(&mut self, request: MigrateRequest, stop: CancelPoint, cx: &mut Context<Self>) {
        let services = Arc::clone(&self.services);
        let view = cx.entity().downgrade();
        let id = request.id.clone();
        self.log.push(TaskView::running(id.clone(), "migrate", i18n::text(self.locale, "export.task.running")));
        cx.spawn(async move |_, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            crate::app::views::grid::runtime_for_views().spawn(async move {
                let result = watch_migrate(&services.connections, &services.tasks, &request, stop).await;
                let _ = tx.send(result);
            });
            let settled = rx.await;
            cx.update(|cx| {
                if let Some(view) = view.upgrade() {
                    view.update(cx, |this, cx| {
                        match settled {
                            Ok(result) => this.store_task(&id, "migrate", result, cx),
                            Err(_) => this.fail_open(&id, "migrate", i18n::text(this.locale, "ui.exchange.migrateUnknown")),
                        }
                        cx.notify();
                    });
                }
            });
        })
        .detach();
    }

    fn store_task(&mut self, id: &str, kind: &'static str, result: Result<TaskView, String>, cx: &mut Context<Self>) {
        match result {
            Ok(task) => {
                let cancelled = self.log.tasks.iter().any(|item| item.id == task.id && item.phase == Phase::Cancelled);
                let task = prefer_cancel(task, cancelled);
                self.notice = task.detail.clone();
                self.log.push(task);
            }
            Err(message) => self.fail_open(id, kind, message),
        }
        cx.notify();
    }

    fn fail_open(&mut self, id: &str, kind: &'static str, message: String) {
        if let Some(task) = self.log.tasks.iter_mut().find(|task| task.id == id) {
            if task.phase != Phase::Cancelled {
                let done = task.done_rows;
                let task_kind = task.kind;
                *task = TaskView::finish(id.to_owned(), task_kind, Phase::Failed, done, message.clone(), None);
            }
        } else {
            self.log.push(TaskView::finish(id.to_owned(), kind, Phase::Failed, 0, message.clone(), None));
        }
        self.notice = message;
    }

    /// 来源本身不满足导出条件时记一条“未开始”的结果，不冒充失败或成功。
    fn block(&mut self, id: &str, kind: &'static str, message: String) {
        if let Some(task) = self.log.tasks.iter_mut().find(|task| task.id == id && task.running_now()) {
            let done = task.done_rows;
            let task_kind = task.kind;
            *task = TaskView::finish(id.to_owned(), task_kind, Phase::Blocked, done, message.clone(), None);
        } else {
            self.log.push(TaskView::finish(id.to_owned(), kind, Phase::Blocked, 0, message.clone(), None));
        }
        self.notice = message;
    }

    fn empty_reason(&self) -> String {
        let key = match self.source.kind {
            ExchangeSourceKind::Query if self.source.running => "ui.exchange.queryRunning",
            ExchangeSourceKind::Query => "ui.exchange.queryEmpty",
            ExchangeSourceKind::Table if self.source.running => "ui.exchange.tableLoading",
            ExchangeSourceKind::Table => "ui.exchange.noTableData",
        };
        i18n::text(self.locale, key)
    }

    /// 来源的四态。运行中优先于空态（加载优先于空），没有表与没有结果是两条不同的空态。
    fn source_state(&self) -> SourceState {
        if self.source.running {
            return SourceState::Running;
        }
        if self.source.kind == ExchangeSourceKind::Table && self.source.table.is_none() {
            return SourceState::NoTable;
        }
        if !self.source.has_columns() {
            return SourceState::NoResult;
        }
        SourceState::Ready
    }

    /// 运行中那一行的说明：表数据在读取，还是查询在执行。
    fn running_key(&self) -> &'static str {
        match self.source.kind {
            ExchangeSourceKind::Query => "ui.exchange.queryRunning",
            ExchangeSourceKind::Table => "ui.exchange.tableLoading",
        }
    }

    /// 没有可用结果时的说明：查询还没执行，还是表的列信息还没读到。
    fn no_result_key(&self) -> &'static str {
        match self.source.kind {
            ExchangeSourceKind::Query => "ui.exchange.noResult",
            ExchangeSourceKind::Table => "ui.exchange.noTableColumns",
        }
    }

    /// 查询来源为什么不能全量导出：有可重新执行的语句但闸门不放行，还是根本没有可重新执行的语句。
    fn full_note_key(&self) -> &'static str {
        match &self.source.query {
            Some(query) if query.single => "ui.exchange.fullNote.notReadOnly",
            _ => "ui.exchange.fullNote.noStatement",
        }
    }

    /// 全量导出为什么不能用：来源还在执行、查询结果没有可重新执行的单条只读语句、没有当前表。
    fn full_block_key(&self) -> &'static str {
        if self.source.running {
            "ui.exchange.fullSourceRunning"
        } else if self.source.kind.is_query() {
            "ui.exchange.fullQueryGate"
        } else {
            "ui.exchange.fullNoTable"
        }
    }

    /// 被挡住的行动作的原因（为什么现在不能做）。与文字清单同源，不各写一份。
    fn blocked_reason(&self, action: BlockedAction) -> &'static str {
        match action {
            BlockedAction::ExportLoaded => match (self.source.running, self.source.kind) {
                (true, _) => self.running_key(),
                (false, ExchangeSourceKind::Query) => "ui.exchange.queryEmpty",
                (false, ExchangeSourceKind::Table) => "ui.exchange.noTableData",
            },
            BlockedAction::ExportFull => self.full_block_key(),
            BlockedAction::Dump => {
                if self.source.kind.is_query() {
                    "ui.exchange.dumpQueryOnly"
                } else {
                    "ui.exchange.dumpNoConnection"
                }
            }
            BlockedAction::Migrate => match (self.source.kind.is_query(), self.source.running) {
                (true, _) => "ui.exchange.migrateQueryOnly",
                (false, true) => "ui.exchange.migrateSourceRunning",
                (false, false) => "ui.exchange.migrateNoTable",
            },
        }
    }

    /// “暂不可用”那一块的共同原因：按来源状态给一句，不按动作重复。
    fn blocked_summary_key(&self) -> &'static str {
        match (self.source_state(), self.source.kind) {
            (SourceState::Running, _) => "ui.exchange.blocked.running",
            (SourceState::NoTable, _) => "ui.exchange.blocked.noTable",
            (SourceState::NoResult, ExchangeSourceKind::Query) => "ui.exchange.next.runQuery",
            (SourceState::NoResult, ExchangeSourceKind::Table) => "ui.exchange.next.refresh",
            (SourceState::Ready, ExchangeSourceKind::Query) => "ui.exchange.blocked.query",
            (SourceState::Ready, ExchangeSourceKind::Table) => "ui.exchange.blocked.running",
        }
    }
    /// 同一个行动作的下一步（然后能做什么）。原因与下一步在界面上分开呈现（S8.5）。
    fn blocked_next(&self, _action: BlockedAction) -> &'static str {
        match (self.source_state(), self.source.kind) {
            (SourceState::Running, _) => "ui.exchange.next.waitRead",
            (SourceState::NoTable, _) => "ui.exchange.next.openTable",
            (SourceState::NoResult, ExchangeSourceKind::Query) => "ui.exchange.next.runQuery",
            (SourceState::NoResult, ExchangeSourceKind::Table) => "ui.exchange.next.refresh",
            // 已经就绪却仍被挡住，只剩来源类型不允许（查询结果不能全量导出/全库导出/跨库迁移）。
            (SourceState::Ready, _) => "ui.exchange.next.switchToTable",
        }
    }

    fn mark_cancelled(&mut self, kind: &str) {
        if let Some(task) = self.log.tasks.iter_mut().rev().find(|task| task.running_now() && task.kind == kind) {
            let done = task.done_rows;
            task.phase = Phase::Cancelled;
            task.success = false;
            task.detail = i18n::fill(&i18n::text(self.locale, "ui.exchange.cancelledRange"), &[("done", &done.to_string())]);
            self.notice = task.detail.clone();
        }
    }

    fn cancel_current(&mut self) {
        if let Some(task) = self.log.tasks.iter_mut().rev().find(|task| task.running_now()) {
            let id = task.id.clone();
            if let Some((running, control)) = &self.loaded_control {
                if running == &id { control.cancel(); }
            }
            let kind = task.kind;
            let done = task.done_rows;
            task.phase = Phase::Cancelled;
            task.success = false;
            task.detail = i18n::fill(&i18n::text(self.locale, "ui.exchange.cancelledRange"), &[("done", &done.to_string())]);
            match kind {
                "dump" => crate::application::cancel_dump(&self.services.tasks, "dump", &id),
                "migrate" => crate::application::cancel_migrate(&self.services.tasks, "migrate", &id),
                "export" => {
                    crate::grid::request_grid_export_cancel(&id);
                    self.services.tasks.cancel_owner_tasks("export");
                    // 本地停止与文件清理是保证；连接有可用取消通道时一并触发服务器端取消。
                    // 只对查询结果的全量导出生效，且取消的必须是登记的那条任务。
                    if let Some((_, connection)) = self.full_task.clone().filter(|(task, _)| *task == id) {
                        let service = Arc::clone(&self.services.connections);
                        crate::app::views::grid::runtime_for_views().spawn(async move {
                            if let Some(transport) = service.cancel_transport(&connection) {
                                let _ = transport.deliver().await;
                            }
                        });
                    }
                }
                "import" => self.services.tasks.cancel_owner_tasks("import"),
                _ => self.services.tasks.cancel_owner_tasks(kind),
            }
            self.notice = task.detail.clone();
        }
    }

    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![i18n::text(self.locale, "export.task.title"), self.notice.clone()];
        lines.push(i18n::fill(&i18n::text(self.locale, "ui.exchange.line.source"), &[("kind", &i18n::text(self.locale, self.source.kind.label_key()))]));
        match (&self.source.kind, &self.source.table) {
            (ExchangeSourceKind::Table, Some(table)) => {
                lines.push(i18n::fill(&i18n::text(self.locale, "ui.exchange.line.target"), &[("target", &table.table)]));
                if !self.source.context.is_empty() {
                    lines.push(i18n::fill(&i18n::text(self.locale, "ui.exchange.line.connection"), &[("context", &self.source.context)]));
                }
            }
            (ExchangeSourceKind::Table, None) => lines.push(i18n::text(self.locale, "ui.exchange.line.noTarget")),
            (ExchangeSourceKind::Query, _) => {
                lines.push(i18n::text(self.locale, "ui.exchange.line.queryTarget"));
                if !self.source.context.is_empty() {
                    lines.push(i18n::fill(&i18n::text(self.locale, "ui.exchange.line.connection"), &[("context", &self.source.context)]));
                }
            }
        }
        lines.push(i18n::fill(&i18n::text(self.locale, "ui.exchange.loadedRows"), &[("count", &self.source.rows.len().to_string()), ("partial", "")]));
        if self.source.truncated {
            lines.push(i18n::text(self.locale, "ui.exchange.line.partial"));
        }
        // 查询结果不能重新执行时给出具体原因：多语句/多结果集/固定结果，还是这条语句不是只读。
        if self.source.kind.is_query() && !self.source.running && !self.source.full_available() {
            lines.push(i18n::text(self.locale, self.full_note_key()));
        }
        if self.source.running {
            lines.push(i18n::text(self.locale, "ui.exchange.queryRunning"));
        } else if !self.source.has_columns() {
            lines.push(self.empty_reason());
        }
        lines.push(i18n::fill(&i18n::text(self.locale, "ui.exchange.line.format"), &[("format", &self.format_name)]));
        lines.push(match self.row_limit {
            Some(limit) => i18n::fill(&i18n::text(self.locale, "ui.exchange.line.rangeFirst"), &[("limit", &limit.to_string())]),
            None => i18n::text(self.locale, "ui.exchange.line.rangeAll"),
        });
        if self.mapping.is_empty() {
            if self.preview.is_some() && self.source.table.is_some() {
                lines.push(i18n::text(self.locale, "export.map.empty"));
            }
        } else {
            lines.push(i18n::text(self.locale, "export.map.title"));
            for (field, source) in &self.mapping {
                lines.push(i18n::fill(&i18n::text(self.locale, "ui.exchange.line.mapping"), &[("field", field), ("source", source)]));
            }
        }
        if let Some(preview) = &self.preview {
            lines.push(i18n::text(self.locale, "export.preview.title"));
            lines.push(format!("{} {}", preview.format, preview.table.rows.len()));
            if preview.truncated {
                lines.push(i18n::text(self.locale, "export.preview.truncated"));
            } else {
                lines.push(i18n::text(self.locale, "export.preview.noWrite"));
            }
            // 导入目标表名可改；目标表不存在时列出推断出的列与将执行的建表语句。
            lines.push(i18n::fill(&i18n::text(self.locale, "ui.exchange.line.importTable"), &[("table", self.import_table.trim())]));
            if let Some(draft) = &self.create {
                if let Some(problem) = draft.problem {
                    lines.push(i18n::text(self.locale, problem));
                } else {
                    lines.push(i18n::fill(&i18n::text(self.locale, "ui.exchange.line.createTable"), &[("table", self.import_table.trim())]));
                }
                for column in &draft.columns {
                    let nullable = if column.nullable { i18n::text(self.locale, "ui.exchange.line.nullable") } else { String::new() };
                    lines.push(i18n::fill(
                        &i18n::text(self.locale, "ui.exchange.line.createColumn"),
                        &[("name", &column.name), ("type", &column.type_name), ("nullable", &nullable)],
                    ));
                }
                if let Some(plan) = &draft.plan {
                    for reason in &plan.blocked {
                        lines.push(crate::ddl::english::localize(reason, self.locale));
                    }
                    for sql in &plan.sql {
                        lines.push(sql.clone());
                    }
                    for (_, text) in &plan.risks {
                        lines.push(crate::ddl::english::localize(text, self.locale));
                    }
                }
            }
        }
        if self.log.tasks.is_empty() {
            lines.push(i18n::text(self.locale, "export.task.empty"));
        }
        for task in &self.log.tasks {
            lines.push(format!("{} {} {}", i18n::text(self.locale, task.label_key()), task.done_rows, task.detail));
        }
        lines
    }
}

use crate::ui::kit::stack_frame;

impl Render for ExchangePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some((id, control)) = &self.loaded_control {
            if let Some(task) = self.log.tasks.iter_mut().find(|task| &task.id == id) { task.done_rows = control.done_rows(); }
        }
        // 流式全量导出把已写行数写回任务状态：面板在这里读出来显示。
        for task in self.log.tasks.iter_mut() {
            if !task.running_now() || task.kind != "export" {
                continue;
            }
            if let Some(done) = crate::grid::commands::export_progress_rows(&task.id) {
                task.done_rows = done;
            }
        }
        if !self.open {
            return div().id("exchange-idle");
        }
        let p = Palette::of(cx);
        // 抽屉最窄时也要留住内容：页边距按视口钳到紧凑档，宽度由容器分配，面板自己不写死像素。
        let metrics = kit::Metrics::of(cx).for_viewport(f32::from(window.viewport_size().width));
        let state = self.source_state();
        let locale = self.locale;
        let t = |key: &str| SharedString::from(i18n::text(locale, key));
        let entity = cx.entity();
        let act = |id: &'static str| {
            let entity = entity.clone();
            move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| entity.update(cx, |pane, cx| pane.command(id, cx))
        };
        let section = |title: SharedString, body: gpui_kit::AnyElement| div().flex().flex_col().gap(px(Space::MD)).child(kit::title(title, TypeScale::MD, &p)).child(body);
        // 空态的主操作：重新读取来源。它和分段控件一样走外壳，面板不自己猜来源。
        let refresh = {
            let entity = entity.clone();
            let label = t("ui.exchange.state.refresh");
            move |id: &'static str| {
                let entity = entity.clone();
                kit::secondary_button(id, Some(IconName::RefreshCw), label.clone(), move |_, _, cx: &mut gpui_kit::App| {
                    let entity = entity.clone();
                    entity.update(cx, |pane, cx| {
                        let id = if pane.source.kind.is_query() { "exchange-source:query" } else { "exchange-source:table" };
                        pane.request_source(id, cx);
                    });
                })
            }
        };

        let mut panel = div()
            .id("exchange")
            .role(gpui_kit::Role::Dialog)
            .aria_label(t("export.task.title"))
            .flex()
            .flex_col()
            .gap(px(Space::XXL))
            .px(px(metrics.page_pad))
            .py(px(metrics.page_pad_y));
        if !self.notice.is_empty() {
            panel = panel.child(div().px(px(12.)).py(px(8.)).rounded(px(Radius::PANEL)).bg(p.hover).text_size(px(TypeScale::SM)).child(SharedString::from(self.notice.clone())));
        }

        let (kinds, source_body) = stack_frame(|| {
        // 来源选择：当前表数据或当前查询结果，两种来源的列、行与能力互不混用。
        let mut kinds = Vec::new();
        for (kind, id, label) in [
            (ExchangeSourceKind::Table, "exchange-source:table", t(ExchangeSourceKind::Table.label_key())),
            (ExchangeSourceKind::Query, "exchange-source:query", t(ExchangeSourceKind::Query.label_key())),
        ] {
            let entity = entity.clone();
            kinds.push((
                SharedString::from(format!("exchange-{id}")),
                label,
                self.source.kind == kind,
                kit::click(move |_, _, cx| {
                    let id = id.to_owned();
                    entity.update(cx, |pane, cx| pane.request_source(&id, cx));
                }),
            ));
        }
        let mut source_body = div().flex().flex_col().gap(px(6.));
        // 标题行只说明"现在在交换什么"；没有表时由下面的统一空态说明原因与下一步，不再自绘灰字。
        if let (ExchangeSourceKind::Table, Some(table)) = (self.source.kind, &self.source.table) {
            source_body = source_body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(kit::engine_badge(&table.engine, 18.))
                    .child(div().font_weight(gpui_kit::FontWeight::MEDIUM).child(SharedString::from(table.table.clone())))
                    .child(kit::muted(SharedString::from(table.database.clone()), &p)),
            );
        } else if self.source.kind == ExchangeSourceKind::Query {
            source_body = source_body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(kit::icon(IconName::SquareTerminal, 15., p.accent))
                    .child(div().font_weight(gpui_kit::FontWeight::MEDIUM).child(t("ui.exchange.queryResult")))
                    .child(kit::muted(SharedString::from(self.source.context.clone()), &p)),
            );
        }
        // 来源的四态在这里统一呈现：运行中是局部加载（不整块换掉面板），没有表与没有结果是
        // 两种文案不同的空态，各自带原因和下一步；就绪时才补已读取行数。
        match state {
            SourceState::Running => {
                source_body = source_body
                    .child(kit::inline_loading(t(self.running_key()), &metrics, &p))
                    .child(div().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(t("ui.exchange.next.waitRead")));
            }
            SourceState::NoTable => {
                // 没有表时"重新读取来源"产不出表来，所以这一步只给说明（下一步在对象树里打开一张表），
                // 不摆一个点了也没用的按钮；重新读取来源留给"有目标但没结果"那种可恢复的情况。
                source_body = source_body.child(
                    kit::empty_state(IconName::Table, t("ui.exchange.state.noTableTitle"), t("ui.exchange.noTableData"), &p).into_any_element(),
                );
            }
            SourceState::NoResult => {
                source_body = source_body.child(
                    kit::empty_state_with_action(
                        IconName::ListOrdered,
                        t("ui.exchange.state.noResultTitle"),
                        t(self.no_result_key()),
                        refresh("exchange-source-refresh-no-result"),
                        &p,
                    )
                    .into_any_element(),
                );
            }
            SourceState::Ready => {
                let partial = if self.source.truncated { i18n::text(locale, "ui.exchange.partialMark") } else { String::new() };
                source_body = source_body.child(
                    div()
                        .text_size(px(TypeScale::SM))
                        .text_color(p.text_muted)
                        .child(SharedString::from(i18n::fill(&i18n::text(locale, "ui.exchange.loadedRows"), &[("count", &self.source.rows.len().to_string()), ("partial", &partial)]))),
                );
                // “全量导出不可用”由导出区的“暂不可用”统一说明，这里不再重复。
            }
        }
        (kinds, source_body)
        });
        panel = stack_frame(|| {
        let mut panel = panel;
        let mut formats = Vec::new();
        for (format, label) in [("csv", "CSV"), ("xlsx", "Excel"), ("json", "JSON"), ("insert", "SQL"), ("markdown", "Markdown")] {
            let entity = entity.clone();
            let id = format!("exchange-format:{format}");
            formats.push((
                SharedString::from(format!("exchange-exchange-format:{format}")),
                SharedString::from(label),
                self.format_name == format,
                kit::click(move |_, _, cx| {
                    let id = id.clone();
                    entity.update(cx, |pane, cx| pane.command(&id, cx));
                }),
            ));
        }
        let mut ranges = Vec::new();
        for (id, label, limit) in [("all", t("ui.exchange.range.all"), None), ("100", t("ui.exchange.range.first100"), Some(100)), ("1000", t("ui.exchange.range.first1000"), Some(1000))] {
            let entity = entity.clone();
            let command = format!("exchange-range:{id}");
            ranges.push((
                SharedString::from(format!("exchange-exchange-range:{id}")),
                label,
                self.row_limit == limit,
                kit::click(move |_, _, cx| {
                    let command = command.clone();
                    entity.update(cx, |pane, cx| pane.command(&command, cx));
                }),
            ));
        }
        let range_enabled = self.source.rows.len() > 100 || self.row_limit.is_some();
        panel = panel.child(section(
            t("ui.exchange.source"),
            div()
                .id("exchange-source-card")
                .test_support()
                .flex()
                .flex_col()
                // 抽屉最窄时内容按面板宽收窄，不撑出横向滚动。
                .min_w(px(0.))
                .max_w_full()
                .gap(px(metrics.section_gap()))
                .child(kit::segmented_sized(kinds, &p, metrics.control_h))
                .child(source_body)
                .child(kit::form_row(t("ui.exchange.format"), kit::segmented_sized(formats, &p, metrics.control_h), &p))
                .when(range_enabled, |this| {
                    this.child(kit::form_row(
                        t("ui.exchange.range"),
                        kit::segmented_sized(ranges, &p, metrics.control_h),
                        &p,
                    ))
                })
                .into_any_element(),
        ));
        panel
        });

        // 导出：不可用的能力说明原因与下一步，而不是留一个点了没反应的入口。
        let loaded_ready = state == SourceState::Ready;
        panel = stack_frame(|| {
        let mut panel = panel;
        let mut export = div().id("exchange-export-card").test_support().flex().flex_col().gap(px(Space::XXS)).min_w(px(0.)).max_w_full();
        // 查询结果已全部读取：已读取的行就是整个结果，入口直接叫“导出结果”，也不再摆一条
        // 不可用的“导出全部结果”——那条说的限制在这里并不存在。
        let complete_query = self.source.kind.is_query() && !self.source.truncated;
        // 现在做不了的动作不再各占一行：收进下面同一块“暂不可用”，原因只说一次。
        let mut blocked: Vec<(&'static str, SharedString, BlockedAction)> = Vec::new();
        if loaded_ready {
            let (title, hint) = if complete_query {
                (t("ui.exchange.exportResult"), "ui.exchange.resultCount")
            } else {
                (t("export.export.loaded"), "ui.exchange.loadedOnlyCount")
            };
            export = export.child(action_row(
                "exchange-exchange-export-loaded",
                IconName::FileDown,
                title,
                SharedString::from(i18n::fill(&i18n::text(locale, hint), &[("count", &self.source.rows.len().to_string())])),
                &p,
                act("exchange-export-loaded"),
            ));
        } else {
            blocked.push(("exchange-exchange-export-loaded", t("export.export.loaded"), BlockedAction::ExportLoaded));
        }
        if complete_query && loaded_ready && !self.source.full_available() {
            // 完整的查询结果没有“更全”的版本可导；不能重新执行时仍要说明原因，不能静默消失。
            export = export.child(
                div()
                    .id("exchange-full-note")
                    .test_support()
                    .text_size(px(TypeScale::XS))
                    .text_color(p.text_faint)
                    .child(t(self.full_note_key())),
            );
        } else if self.source.full_available() {
            let hint = if self.source.kind.is_query() { t("ui.exchange.fullHintQuery") } else { t("ui.exchange.fullHint") };
            export = export.child(action_row(
                "exchange-exchange-export-full",
                IconName::Download,
                t("export.export.full"),
                hint,
                &p,
                act("exchange-export-full"),
            ));
        } else {
            blocked.push(("exchange-exchange-export-full", t("export.export.full"), BlockedAction::ExportFull));
        }
        if self.full_confirm {
            // 查询结果的全量导出会重新执行这条语句：先确认，再选保存路径。
            export = export.child(
                div()
                    .id("exchange-full-confirm")
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap(px(Space::SM))
                    .p(px(Space::MD))
                    .rounded(px(Radius::PANEL))
                    .bg(p.chrome)
                    .child(div().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(t("ui.exchange.fullConfirm")))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .gap(px(Space::SM))
                            .child(kit::tool_button("exchange-exchange-full-cancel", None, t("ui.exchange.fullConfirmNo"), act("exchange-full-cancel")))
                            .child(kit::primary_button("exchange-exchange-full-confirm", Some(IconName::Check), t("ui.exchange.fullConfirmYes"), act("exchange-full-confirm"))),
                    )
                    .into_any_element(),
            );
        }
        // 全库导出与跨库迁移都要有当前表；来源还在执行时迁移也要等。
        let has_table = !self.source.kind.is_query() && self.source.table.is_some();
        if has_table {
            export = export.child(action_row("exchange-exchange-dump", IconName::DatabaseBackup, t("export.dump.start"), t("ui.exchange.dumpHint"), &p, act("exchange-dump")));
        } else {
            blocked.push(("exchange-exchange-dump", t("export.dump.start"), BlockedAction::Dump));
        }
        if has_table && !self.source.running {
            export = export.child(action_row("exchange-exchange-migrate", IconName::ArrowRightLeft, t("export.migrate.start"), t("ui.exchange.migrateHint"), &p, act("exchange-migrate")));
        } else {
            blocked.push(("exchange-exchange-migrate", t("export.migrate.start"), BlockedAction::Migrate));
        }
        if !blocked.is_empty() {
            // 来源是查询结果时，切到当前表数据就能解锁：直接给这一步的按钮。
            let switch = self.source.kind.is_query().then(|| {
                let entity = entity.clone();
                kit::secondary_button("exchange-blocked-use-table", Some(IconName::Table), t("ui.exchange.useTable"), move |_, _, cx: &mut gpui_kit::App| {
                    let entity = entity.clone();
                    entity.update(cx, |pane, cx| pane.request_source("exchange-source:table", cx));
                })
                .small()
                .into_any_element()
            });
            let items = blocked
                .iter()
                .map(|(id, title, action)| {
                    let reason = i18n::text(locale, self.blocked_reason(*action));
                    let next = i18n::text(locale, self.blocked_next(*action));
                    (*id, title.clone(), format!("{reason} {next}"))
                })
                .collect::<Vec<_>>();
            let summary = i18n::text(locale, self.blocked_summary_key());
            export = export.child(blocked_group(t("ui.exchange.unavailable"), items, summary, switch, &p));
        }
        panel = panel.child(section(t("ui.exchange.export"), export.into_any_element()));
        panel
        });

        // 导入：写入目标必须来自当前表来源。查询结果不能写回，所以这里给的是
        // 一条空态（原因 + 下一步），主操作直接把来源切到当前表数据。
        panel = stack_frame(|| {
        let mut panel = panel;
        let mut import = div()
            .id("exchange-import-card")
            .test_support()
            .flex()
            .flex_col()
            .min_w(px(0.))
            .max_w_full()
            .gap(px(metrics.section_gap()));
        if !self.import_base_available() {
            let action = {
                let entity = entity.clone();
                kit::secondary_button("exchange-import-use-table", Some(IconName::Table), t("ui.exchange.useTable"), move |_, _, cx: &mut gpui_kit::App| {
                    let entity = entity.clone();
                    entity.update(cx, |pane, cx| pane.request_source("exchange-source:table", cx));
                })
            };
            // 一行说明加一个切换按钮：不用整块空态占掉半个抽屉。
            import = import.child(
                div()
                    .id("exchange-import-needs-table")
                    .test_support()
                    .aria_label(t("ui.exchange.importNeedsTableHint"))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Space::MD))
                    .child(kit::icon(IconName::FileUp, 14., p.text_faint))
                    .child(div().flex_1().min_w_0().text_size(px(TypeScale::SM)).text_color(p.text_muted).child(t("ui.exchange.importNeedsTable")))
                    .child(action.small()),
            );
        } else {
        let preview = self.preview.as_ref().map(|preview| (preview.path.clone(), preview.format.clone(), preview.table.rows.len(), preview.truncated));
        match preview {
            None => {
                import = import.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(Space::MD))
                        .child(kit::icon(IconName::FileUp, 14., p.text_muted))
                        .child(div().flex_1().min_w(px(160.)).child(kit::muted(t("ui.exchange.dropHint"), &p)))
                        .child(kit::secondary_button("exchange-exchange-pick", Some(IconName::FolderOpen), t("export.import.choose"), act("exchange-pick"))),
                );
            }
            Some((path, format, rows, truncated)) => {
                import = import
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(kit::icon(IconName::FileText, 16., p.accent))
                            .child(div().flex_1().min_w(px(0.)).truncate().font_weight(gpui_kit::FontWeight::MEDIUM).child(SharedString::from(path)))
                            .child(kit::pill(SharedString::from(format!("{} · {} {}", format, rows, i18n::text(locale, "ui.grid.rows"))), p.accent_text, p.accent_soft)),
                    )
                    .child(kit::muted(t(if truncated { "export.preview.truncated" } else { "export.preview.noWrite" }), &p));
                // 目标表名：默认当前表名，可改；改完重新检查目标表是否已存在。
                let table_state = self.import_fields.bind(
                    ImportField::Table,
                    &self.import_table,
                    kit::FieldSpec { placeholder: &i18n::text(locale, "export.import.tablePlaceholder"), masked: false },
                    window,
                    cx,
                    import_field_changed,
                );
                import = import.child(kit::form_row(t("export.import.table"), kit::text_input("exchange-import-table", &table_state, t("export.import.table")), &p));
                let draft = self.create.clone();
                let ready = self.create_ready();
                let engine = self.import_engine();
                match draft {
                    // 目标表不存在：展示推断出的列（可改）与将执行的建表语句，确认后才建表并导入。
                    Some(draft) => {
                        let mut create = div()
                            .id("exchange-create")
                            .test_support()
                            .flex()
                            .flex_col()
                            .gap(px(Space::SM))
                            .min_w_0()
                            .max_w_full();
                        if let Some(problem) = draft.problem {
                            create = create.child(kit::muted(t(problem), &p));
                        } else {
                            create = create.child(kit::muted(t("export.create.hint"), &p));
                            let mut list = div().flex().flex_col().gap(px(Space::XS));
                            for (index, column) in draft.columns.iter().enumerate() {
                                let name_state = self.import_fields.bind(
                                    ImportField::Column(index),
                                    &column.name,
                                    kit::FieldSpec { placeholder: "", masked: false },
                                    window,
                                    cx,
                                    import_field_changed,
                                );
                                // 类型既可以从候选里选，也可以直接改写：候选表装不下这一列时要能改成更宽的类型。
                                let type_state = self.import_fields.bind(
                                    ImportField::Type(index),
                                    &column.type_name,
                                    kit::FieldSpec { placeholder: "", masked: false },
                                    window,
                                    cx,
                                    import_field_changed,
                                );
                                let menu_entity = entity.clone();
                                let pick_engine = engine.clone();
                                let current = column.type_name.clone();
                                let type_menu = kit::inline_menu_button(SharedString::from(format!("exchange-create-type-{index}")))
                                    .icon(IconName::ChevronDown)
                                    .tooltip(t("export.create.pickType"))
                                    .dropdown_menu(move |menu, _, _| {
                                        let mut menu = menu;
                                        for choice in crate::adapters::ddl::types_named(&pick_engine).type_choices() {
                                            let menu_entity = menu_entity.clone();
                                            let value = (*choice).to_owned();
                                            let checked = choice.eq_ignore_ascii_case(current.trim());
                                            menu = menu.item(PopupMenuItem::new(*choice).checked(checked).on_click(move |_, _, cx| {
                                                menu_entity.update(cx, |pane, cx| pane.set_create_type(index, value.clone(), cx));
                                            }));
                                        }
                                        menu
                                    });
                                let null_entity = entity.clone();
                                let nullable = kit::interactive_states(div().id(SharedString::from(format!("exchange-create-null-{index}"))), &p, false)
                                    .test_support()
                                    .role(gpui_kit::Role::Switch)
                                    .aria_label(t("export.create.nullable"))
                                    .aria_selected(column.nullable)
                                    .flex()
                                    .items_center()
                                    .gap(px(Space::XS))
                                    .text_size(px(TypeScale::XS))
                                    .child(kit::switch_visual(column.nullable, &p))
                                    .child(t("export.create.nullable"))
                                    .on_click(move |_, _, cx| {
                                        null_entity.update(cx, |pane, cx| pane.toggle_create_nullable(index, cx));
                                    });
                                let row = div()
                                    .flex()
                                    .items_center()
                                    .gap(px(Space::SM))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(kit::text_input(SharedString::from(format!("exchange-create-name-{index}")), &name_state, SharedString::from(column.name.clone()))),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(Space::XXS))
                                            .child(kit::text_input(SharedString::from(format!("exchange-create-type-input-{index}")), &type_state, SharedString::from(column.type_name.clone())))
                                            .child(type_menu),
                                    )
                                    .child(nullable);
                                let mut cell = div().flex().flex_col().gap(px(Space::XXS)).min_w_0().child(row);
                                // 默认类型装不下文件里的值：在这里说明，让用户在确认前看到并可改。
                                if let Some(note) = column.note {
                                    cell = cell.child(div().text_size(px(TypeScale::XS)).text_color(p.warn).child(t(note)));
                                }
                                list = list.child(cell);
                            }
                            create = create.child(div().flex().flex_col().gap(px(Space::XS)).child(kit::eyebrow(t("export.create.columns"), &p)).child(list));
                            if let Some(plan) = &draft.plan {
                                // 计划文字在生成时已按界面语言给出；这里再按面板语言过一次，
                                // 语言在预览生成之后切换时也不会留着旧语言的句子。
                                if !plan.blocked.is_empty() {
                                    for reason in &plan.blocked {
                                        let text = crate::ddl::english::localize(reason, locale);
                                        create = create.child(div().text_size(px(TypeScale::XS)).text_color(p.danger).child(SharedString::from(text)));
                                    }
                                } else {
                                    create = create.child(kit::eyebrow(t("export.create.sql"), &p));
                                    for (index, statement) in plan.sql.iter().enumerate() {
                                        create = create.child(
                                            div()
                                                .id(SharedString::from(format!("exchange-create-sql-{index}")))
                                                .test_support()
                                                .text_size(px(TypeScale::XS))
                                                .text_color(p.text_faint)
                                                .child(SharedString::from(statement.clone())),
                                        );
                                    }
                                    for (_, text) in &plan.risks {
                                        let text = crate::ddl::english::localize(text, locale);
                                        create = create.child(div().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(SharedString::from(text)));
                                    }
                                }
                            }
                            if draft.prod {
                                let confirm_state = self.import_fields.bind(
                                    ImportField::Confirm,
                                    &draft.typed,
                                    kit::FieldSpec { placeholder: &i18n::text(locale, "export.create.confirmPlaceholder"), masked: false },
                                    window,
                                    cx,
                                    import_field_changed,
                                );
                                create = create.child(kit::form_row(
                                    t("export.create.confirm"),
                                    kit::text_input("exchange-create-confirm", &confirm_state, t("export.create.confirm")),
                                    &p,
                                ));
                            }
                        }
                        create = create.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .justify_end()
                                .min_w_0()
                                .gap(px(Space::SM))
                                .child(kit::tool_button("exchange-exchange-create-cancel", None, t("export.create.cancel"), act("exchange-create-cancel")))
                                .child(kit::primary_button("exchange-exchange-create-run", Some(IconName::Check), t("export.create.run"), act("exchange-create-run")).disabled(!ready)),
                        );
                        import = import.child(create);
                    }
                    // 目标表已存在：仍是字段映射流程，不出现建表入口。
                    None => {
                        let mut mapping = div().flex().flex_col().gap(px(2.));
                        if self.mapping.is_empty() {
                            mapping = mapping.child(kit::muted(t("export.map.empty"), &p));
                        }
                        for (field, source) in &self.mapping {
                            mapping = mapping.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .py(px(Space::XS))
                                    .border_b_1()
                                    .border_color(p.line_soft)
                                    .text_size(px(TypeScale::SM))
                                    .child(div().flex_1().min_w(px(0.)).truncate().child(SharedString::from(source.clone())))
                                    .child(kit::icon(IconName::ArrowRight, 12., p.text_faint))
                                    .child(div().flex_1().min_w(px(0.)).truncate().font_weight(gpui_kit::FontWeight::MEDIUM).child(SharedString::from(field.clone()))),
                            );
                        }
                        import = import
                            .child(div().flex().flex_col().gap(px(6.)).child(kit::eyebrow(t("export.map.title"), &p)).child(mapping))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .justify_end()
                                    // 窄面板里三个动作换行而不是挤出面板（R4：窄宽主操作仍可达）。
                                    .min_w(px(0.))
                                    .gap(px(8.))
                                    .child(kit::tool_button("exchange-exchange-cancel-import", None, t("export.import.cancel"), act("exchange-cancel-import")))
                                    .child(kit::secondary_button("exchange-exchange-pick", Some(IconName::FolderOpen), t("export.import.choose"), act("exchange-pick")))
                                    .child(kit::primary_button("exchange-exchange-confirm", Some(IconName::Check), t("export.import.confirm"), act("exchange-confirm"))),
                            );
                    }
                }
            }
        }
        }
        panel = panel.child(section(t("ui.exchange.import"), import.into_any_element()));
        panel
        });

        // 任务：没有任务时给空态（说明 + 下一步），不再是一行灰字。
        panel = stack_frame(|| {
        let mut panel = panel;
        let mut tasks = div().id("exchange-tasks").test_support().flex().flex_col().min_w(px(0.)).max_w_full();
        if self.log.tasks.is_empty() {
            // 没有任务时只留一行说明；导出入口就在上面，不再重复一个按钮。
            tasks = tasks.child(
                div()
                    .id("exchange-tasks-empty")
                    .test_support()
                    .text_size(px(TypeScale::SM))
                    .text_color(p.text_faint)
                    .child(t("ui.exchange.state.tasksDetail")),
            );
        }
        let count = self.log.tasks.len();
        for (index, task) in self.log.tasks.iter().rev().enumerate() {
            let row = stack_frame(|| {
            let (fg, bg) = match task.phase {
                Phase::Running => (p.accent_text, p.accent_soft),
                Phase::Done => (p.ok, p.ok_soft),
                Phase::Failed => (p.danger, p.danger_soft),
                Phase::Partial | Phase::Blocked => (p.warn, p.warn_soft),
                Phase::Cancelled => (p.text_muted, p.hover),
            };
            div()
                    .py(px(Space::MD))
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .when(index + 1 < count, |this| this.border_b_1().border_color(p.line_soft))
                    .child(if task.running_now() { Spinner::new().xsmall().color(p.accent).into_any_element() } else { kit::status_dot(fg) })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(div().truncate().font_weight(gpui_kit::FontWeight::MEDIUM).child(SharedString::from(match task.kind {
                                "export" => i18n::text(locale, "ui.exchange.export"),
                                "import" => i18n::text(locale, "ui.exchange.import"),
                                "dump" => i18n::text(locale, "export.dump.start"),
                                kind => kind.to_owned(),
                            })))
                            .child(div().min_w_0().text_size(px(TypeScale::SM)).text_color(if matches!(task.phase, Phase::Failed | Phase::Blocked | Phase::Partial) { fg } else { p.text_muted }).child(SharedString::from(if task.detail.is_empty() { task.path.clone().unwrap_or_default() } else { task.detail.clone() })))
                            // 任务详情：实际发送的语句（用户原文，不含自动追加的读取上限）。
                            .when(task.sent_sql.is_some(), |this| {
                                this.child(
                                    div()
                                        .id("exchange-task-sent-sql")
                                        .test_support()
                                        .truncate()
                                        .text_size(px(TypeScale::XS))
                                        .text_color(p.text_faint)
                                        .child(SharedString::from(i18n::fill(
                                            &i18n::text(locale, "ui.exchange.sentSql"),
                                            &[("sql", task.sent_sql.as_deref().unwrap_or_default())],
                                        ))),
                                )
                            }),
                    )
                    .child(div().font_features(kit::tabular_figures()).text_size(px(TypeScale::SM)).text_color(p.text_muted).child(SharedString::from(format!("{} {}", task.done_rows, i18n::text(locale, "ui.grid.rows")))))
                    .child(kit::pill(t(task.label_key()), fg, bg))
                    .into_any_element()
            });
            tasks = tasks.child(row);
        }
        panel = panel.child(section(
            t("export.task.title"),
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(tasks)
                // 没有任务时两个按钮都只能是禁用态，不画出来。
                .when(!self.log.tasks.is_empty(), |this| this.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_end()
                        .min_w(px(0.))
                        .gap(px(6.))
                        // 没有可取消/可清除的任务时按钮就是禁用态：不可聚焦、无 hover、点了没反应要有原因。
                        .child(
                            kit::tool_button("exchange-exchange-task-cancel", Some(IconName::CircleStop), t("export.task.cancel"), act("exchange-task-cancel"))
                                .disabled(!self.log.tasks.iter().any(|task| task.running_now())),
                        )
                        .child(
                            kit::tool_button("exchange-exchange-clear", Some(IconName::BrushCleaning), t("export.task.clear"), act("exchange-clear"))
                                .disabled(!self.log.tasks.iter().any(|task| !task.running_now())),
                        ),
                ))
                .into_any_element(),
        ));
        panel
        });
        panel
    }
}

/// 现在做不了的动作：标题排成一行，原因与下一步只说一次。每个标题仍是禁用按钮，
/// 可访问名称里带着它自己的原因与下一步，读屏用户听到的和看到的是同一件事。
fn blocked_group(heading: SharedString, items: Vec<(&'static str, SharedString, String)>, summary: String, action: Option<gpui_kit::AnyElement>, p: &Palette) -> gpui_kit::AnyElement {
    let mut titles = div().flex().flex_wrap().items_center().gap(px(Space::SM)).min_w(px(0.));
    for (id, title, detail) in items {
        titles = titles.child(
            kit::interactive_states(div().id(id), p, true)
                .role(gpui_kit::Role::Button)
                .aria_label(SharedString::from(format!("{title}：{detail}")))
                .test_support()
                .px(px(Space::MD))
                .py(px(Space::XXS))
                .rounded(px(Radius::TAG))
                .bg(p.hover)
                .text_size(px(TypeScale::XS))
                .text_color(p.text_muted)
                .child(title),
        );
    }
    div()
        .id("exchange-blocked")
        .test_support()
        .pt(px(Space::MD))
        .flex()
        .flex_col()
        .gap(px(Space::SM))
        .min_w(px(0.))
        .child(div().flex().items_center().gap(px(Space::SM)).child(kit::icon(IconName::Lock, 12., p.text_faint)).child(kit::eyebrow(heading, p)))
        .child(titles)
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(Space::MD))
                .child(div().flex_1().min_w_0().text_size(px(TypeScale::XS)).text_color(p.text_faint).child(SharedString::from(summary)))
                .children(action),
        )
        .into_any_element()
}
fn action_row(id: &'static str, icon: IconName, title: SharedString, detail: SharedString, p: &Palette, on_click: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut gpui_kit::App) + 'static) -> gpui_kit::AnyElement {
    kit::interactive_states(div().id(id), p, false)
        .role(gpui_kit::Role::Button)
        .aria_label(title.clone())
        // 行向外让出自己的内边距：图标与上面的标题、控件左对齐，悬停底色仍有余量。
        .mx(px(-Space::MD))
        .px(px(Space::MD))
        .py(px(Space::SM))
        .flex()
        .items_center()
        .gap(px(Space::LG))
        .rounded(px(Radius::CONTROL))
        .hover(|style| style.bg(p.hover))
        .child(kit::icon(icon, 14., p.text_muted))
        .child(div().flex_1().min_w(px(0.)).flex().flex_col().child(div().font_weight(gpui_kit::FontWeight::MEDIUM).child(title)).child(div().text_size(px(TypeScale::XS)).text_color(p.text_muted).child(detail)))
        .child(kit::icon(IconName::ChevronRight, 14., p.text_faint))
        .on_click(on_click)
        .test_support()
        .into_any_element()
}

#[derive(Clone, Copy)]
enum SaveKind {
    Loaded,
    Full,
    Dump,
}

fn block_unmapped(edited: bool, mapping: &BTreeMap<String, String>) -> Option<&'static str> {
    if mapping.values().any(|source| !source.is_empty()) {
        return None;
    }
    if edited {
        Some("export.import.gaps")
    } else {
        Some("ui.exchange.noMapping")
    }
}

/// 导入卡片里文本框的值写回面板状态：表名换了要重新检查目标，列名换了要重新读建表预览。
fn import_field_changed(pane: &mut ExchangePane, key: ImportField, text: String, cx: &mut Context<ExchangePane>) {
    match key {
        ImportField::Table => {
            pane.import_table = text;
            pane.retarget_import(cx);
        }
        ImportField::Column(index) => {
            if let Some(draft) = pane.create.as_mut() {
                if let Some(column) = draft.columns.get_mut(index) {
                    column.name = text;
                }
            }
            pane.request_create_plan(cx);
        }
        ImportField::Type(index) => pane.set_create_type(index, text, cx),
        ImportField::Confirm => {
            if let Some(draft) = pane.create.as_mut() {
                draft.typed = text;
            }
        }
    }
}

fn save_slot(kind: SaveKind) -> (&'static str, &'static str) {
    match kind {
        SaveKind::Loaded => ("loaded", "export"),
        SaveKind::Full => ("full", "export"),
        SaveKind::Dump => ("dump", "dump"),
    }
}

/// 保存对话框的起始目录：上次导出的目录 → 下载 → 文稿/主目录。不再落到临时目录。
fn export_dir(last: Option<&std::path::Path>) -> PathBuf {
    if let Some(dir) = last.filter(|dir| dir.is_dir()) {
        return dir.to_path_buf();
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from) {
        let downloads = home.join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
    }
    crate::app::views::query::default_save_dir(None)
}

/// 文件名里不能出现的字符换成下划线，去掉首尾的点与空白。
fn file_safe(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|ch| if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { ch })
        .collect();
    cleaned.trim().trim_matches('.').trim().chars().take(80).collect()
}

/// 按来源自动生成导出文件名：表名/库名 + 时间戳，重复导出不会覆盖上一份。
fn suggested_file_name(source: &ExchangeSource, kind: SaveKind, format: &str, now: chrono::DateTime<chrono::Local>) -> String {
    let stamp = now.format("%Y%m%d_%H%M%S");
    let table = source.table.as_ref();
    let base = match kind {
        SaveKind::Dump => table.map(|table| table.database.as_str()).filter(|name| !name.is_empty()).map(file_safe).unwrap_or_default(),
        SaveKind::Full | SaveKind::Loaded if source.kind.is_query() => String::new(),
        SaveKind::Full | SaveKind::Loaded => table
            .map(|table| {
                let name = file_safe(&table.table);
                // 筛选后的导出带上标记，和整表导出区分开。
                if source.condition.narrowing() && !name.is_empty() { format!("{name}_filtered") } else { name }
            })
            .unwrap_or_default(),
    };
    let base = if base.is_empty() {
        match kind {
            SaveKind::Dump => "dump".to_owned(),
            _ if source.kind.is_query() => "query_result".to_owned(),
            _ => "export".to_owned(),
        }
    } else {
        base
    };
    let extension = if matches!(kind, SaveKind::Dump) { "sql" } else { extension_of(format) };
    format!("{base}_{stamp}.{extension}")
}

fn extension_of(format: &str) -> &'static str {
    match format {
        "json" => "json",
        "xlsx" => "xlsx",
        "markdown" => "md",
        "insert" => "sql",
        _ => "csv",
    }
}

async fn open_sqlite_target(service: &crate::connections::Service, path: &std::path::Path, locale: Locale) -> Result<String, String> {
    let engine = crate::adapters::registry::file_engine().ok_or_else(|| i18n::text(locale, "ui.exchange.migrateTargetClosed"))?;
    let mut draft = crate::app::views::connections::blank_draft(engine);
    draft.id = Some("exchange-migrate-target".to_owned());
    draft.name = i18n::text(locale, "ui.exchange.migrateTarget");
    draft.file_path = path.display().to_string();
    let saved = service.save(draft, crate::connections::model::SecretInput::default()).await.map_err(|error| error.message())?;
    let outcome = service.open(&saved.connection.id, crate::connections::model::SecretInput::default()).await?;
    if !outcome.connected {
        return Err(outcome.report.summary.unwrap_or_else(|| i18n::text(locale, "ui.exchange.migrateTargetClosed")));
    }
    Ok(saved.connection.id)
}

fn copy_table(table: &TableRef) -> TableRef {
    TableRef {
        connection_id: table.connection_id.clone(),
        database: table.database.clone(),
        schema: table.schema.clone(),
        table: table.table.clone(),
        engine: table.engine.clone(),
        include_foreign_keys: table.include_foreign_keys,
    }
}

/// 迁移到新文件时目标的引擎 id（文件型引擎）。
fn file_engine_id() -> &'static str {
    crate::adapters::registry::file_engine().map(|engine| crate::adapters::adapter(engine).meta().id()).unwrap_or_default()
}

/// 文件型引擎唯一的库名。
fn file_engine_database() -> &'static str {
    crate::adapters::fixed_database_named(file_engine_id()).unwrap_or_default()
}

pub fn migrate_ref(connection_id: &str, table: &str) -> MigrateTableRef {
    MigrateTableRef {
        connection_id: connection_id.to_owned(),
        engine: file_engine_id().to_owned(),
        database: file_engine_database().to_owned(),
        schema: String::new(),
        table: table.to_owned(),
    }
}

pub fn migrate_request(id: &str, source: MigrateTableRef, target: MigrateTableRef, mapping: &[(&str, &str)]) -> MigrateRequest {
    MigrateRequest {
        id: id.to_owned(),
        source,
        target,
        mapping: mapping.iter().map(|(source, target)| ColumnPair { source: (*source).to_owned(), target: (*target).to_owned() }).collect(),
        options: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 导出文件名按来源自动生成：表名/库名 + 时间戳，不再是固定的 full / loaded / dump。
    #[test]
    fn suggested_names_follow_the_source() {
        use chrono::TimeZone;
        let now = chrono::Local.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap();
        let mut source = ExchangeSource {
            kind: ExchangeSourceKind::Table,
            table: Some(TableRef {
                connection_id: "c".into(),
                database: "shop".into(),
                schema: String::new(),
                table: "orders".into(),
                engine: "mysql".into(),
                include_foreign_keys: false,
            }),
            ..Default::default()
        };
        assert_eq!(suggested_file_name(&source, SaveKind::Full, "csv", now), "orders_20260102_030405.csv");
        assert_eq!(suggested_file_name(&source, SaveKind::Loaded, "xlsx", now), "orders_20260102_030405.xlsx");
        assert_eq!(suggested_file_name(&source, SaveKind::Dump, "csv", now), "shop_20260102_030405.sql");
        source.condition.search = Some("x".into());
        assert_eq!(suggested_file_name(&source, SaveKind::Full, "json", now), "orders_filtered_20260102_030405.json");
        source.table.as_mut().unwrap().table = "a/b:c".into();
        source.condition = Default::default();
        assert_eq!(suggested_file_name(&source, SaveKind::Full, "markdown", now), "a_b_c_20260102_030405.md");
        let query = ExchangeSource { kind: ExchangeSourceKind::Query, ..Default::default() };
        assert_eq!(suggested_file_name(&query, SaveKind::Loaded, "csv", now), "query_result_20260102_030405.csv");
    }

    fn exchange_pane() -> ExchangePane {
        ExchangePane::new(Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(std::env::temp_dir().join(format!(
            "rillsql-exchange-source-{}",
            uuid::Uuid::new_v4()
        )))))))
    }

    fn table_source(table: &str, columns: &[&str]) -> ExchangeSource {
        ExchangeSource {
            kind: ExchangeSourceKind::Table,
            item: Some("table-1".to_owned()),
            table: Some(TableRef {
                connection_id: "notes".to_owned(),
                database: "main".to_owned(),
                schema: String::new(),
                table: table.to_owned(),
                engine: "sqlite".to_owned(),
                include_foreign_keys: false,
            }),
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
            rows: vec![vec![Some("甲".to_owned())]],
            truncated: false,
            running: false,
            label: table.to_owned(),
            context: "笔记 / main".to_owned(),
            preview_bytes: Some(crate::grid::DEFAULT_PREVIEW_BYTES),
            condition: Default::default(),
            query: None,
        }
    }

    #[test]
    fn switching_sources_clears_the_mapping_and_drops_late_results() {
        let mut pane = exchange_pane();
        pane.bind_source(table_source("customers", &["id", "name"]));
        let old = pane.source_generation();
        pane.bind_source(table_source("orders", &["id", "total"]));
        let current = pane.source_generation();
        assert!(current > old, "切换目标必须推进来源版本");
        assert!(pane.mapping().is_empty(), "旧来源映射不能保留");

        let stale: BTreeMap<String, String> = [("id".to_owned(), "id".to_owned())].into_iter().collect();
        assert!(!pane.apply_mapping_for(old, stale.clone()), "迟到的旧来源映射不能写回");
        assert!(pane.mapping().is_empty());

        let fresh: BTreeMap<String, String> = [("total".to_owned(), "total".to_owned())].into_iter().collect();
        assert!(pane.apply_mapping_for(current, fresh.clone()));
        assert_eq!(pane.mapping(), &fresh);
    }

    fn create_draft(prod: bool) -> CreateDraft {
        let parsed = crate::export::ParsedTable { columns: vec!["id".to_owned()], rows: vec![vec![Some("1".to_owned())]] };
        CreateDraft {
            columns: crate::export::create_columns("sqlite", &parsed),
            plan: Some(crate::export::CreateTablePlan { sql: vec!["CREATE TABLE orders_new (id INTEGER);".to_owned()], ..Default::default() }),
            prod,
            ..CreateDraft::default()
        }
    }

    /// 导入目标表名可改；表工作项取它的库与模式，查询工作项取页签目标库与引擎默认模式。
    #[test]
    fn import_target_follows_the_work_item_and_the_typed_table_name() {
        let mut pane = exchange_pane();
        pane.bind_source(table_source("orders", &["id"]));
        let target = pane.import_target().expect("表工作项的导入目标");
        assert_eq!((target.connection_id.as_str(), target.database.as_str(), target.schema.as_str(), target.table.as_str()), ("notes", "main", "", "orders"));
        pane.import_table = "  orders_new ".to_owned();
        assert_eq!(pane.import_target().expect("改过的表名").table, "orders_new");
        pane.import_table = String::new();
        assert!(pane.import_target().is_none(), "没有表名就没有导入目标");

        pane.bind_source(query_source_with("SELECT id FROM orders", true));
        pane.import_table = "orders_new".to_owned();
        let target = pane.import_target().expect("查询工作项的导入目标");
        assert_eq!((target.connection_id.as_str(), target.database.as_str(), target.table.as_str()), ("notes", "main", "orders_new"));
        // 没有可重新执行的语句时给不出连接与库：导入区只说明原因，不出现建表入口。
        pane.bind_source(query_source(false));
        assert!(!pane.import_base_available());
        assert!(pane.import_target().is_none());
    }

    /// 生产环境上必须输入新表名才能执行建表；取消后不建表。
    #[test]
    fn creating_a_table_on_production_needs_the_typed_new_name() {
        let mut pane = exchange_pane();
        pane.bind_source(table_source("orders", &["id"]));
        pane.import_table = "orders_new".to_owned();
        pane.create = Some(create_draft(false));
        assert!(pane.create_ready(), "非生产环境有可执行预览就能建表");

        pane.create = Some(create_draft(true));
        assert!(!pane.create_ready(), "生产环境没输入新表名不能执行");
        pane.create.as_mut().expect("建表草稿").typed = "orders".to_owned();
        assert!(!pane.create_ready(), "输入的名字必须和新表名一致");
        pane.create.as_mut().expect("建表草稿").typed = "orders_new".to_owned();
        assert!(pane.create_ready());

        // 没有可执行的预览（被拦下）时不能执行。
        let mut blocked = create_draft(false);
        blocked.plan = Some(crate::export::CreateTablePlan { blocked: vec!["表 orders_new 已经存在。".to_owned()], ..Default::default() });
        pane.create = Some(blocked);
        assert!(!pane.create_ready());

        // 取消：不留下建表草稿。
        pane.create = Some(create_draft(true));
        pane.cancel_create();
        assert!(pane.create.is_none());
    }

    /// 执行前按连接此刻的标签重算生产状态：草稿生成后标签改成生产时，没输入新表名就不执行。
    #[test]
    fn production_is_recomputed_right_before_the_run() {
        let mut pane = exchange_pane();
        pane.bind_source(table_source("orders", &["id"]));
        pane.import_table = "orders_new".to_owned();
        pane.create = Some(create_draft(false));
        assert!(pane.create_ready(), "草稿生成时按非生产处理");
        assert!(!pane.apply_prod_before_run(true), "执行前重算成生产：没输入新表名不能执行");
        assert!(pane.create.as_ref().is_some_and(|draft| draft.prod));
        assert!(pane.apply_prod_before_run(false), "标签改回非生产后可以执行");
    }

    /// 面板里的建表计划文字按面板语言显示：英文界面下不能留着中文的风险提示与阻断原因。
    #[test]
    fn create_plan_text_follows_the_panel_language() {
        let mut pane = exchange_pane();
        pane.bind_source(table_source("orders", &["id"]));
        pane.import_table = "orders_new".to_owned();
        pane.preview = Some(crate::export::ImportPreview {
            path: "orders.csv".to_owned(),
            format: "csv".to_owned(),
            table: crate::export::ParsedTable { columns: vec!["id".to_owned()], rows: vec![vec![Some("1".to_owned())]] },
            truncated: false,
            file_size: 0,
            read_bytes: 0,
            notice: String::new(),
        });
        let mut draft = create_draft(false);
        draft.plan = Some(crate::export::CreateTablePlan {
            sql: vec!["CREATE TABLE orders_new (id INTEGER);".to_owned()],
            risks: vec![("info".to_owned(), "创建一张新表。同名对象已存在时数据库会报错，不会覆盖已有表或数据。".to_owned())],
            blocked: Vec::new(),
        });
        pane.create = Some(draft);
        pane.set_locale(Locale::En);
        let english = pane.lines().join("\n");
        assert!(english.contains("Creates a new table"), "英文界面下风险提示要换成英文：{english}");
        assert!(!english.contains("创建一张新表"), "{english}");
        pane.set_locale(Locale::ZhCn);
        let chinese = pane.lines().join("\n");
        assert!(chinese.contains("创建一张新表"), "{chinese}");
    }

    /// 生产状态是按某一跳之前的连接算的：这一跳之间换了连接就不能拿旧判定放行。
    #[test]
    fn a_target_connection_change_blocks_the_run() {
        let mut pane = exchange_pane();
        pane.bind_source(table_source("orders", &["id"]));
        pane.import_table = "orders_new".to_owned();
        assert!(pane.target_connection_matches("notes"), "同一连接照常放行");
        let mut other = table_source("orders", &["id"]);
        other.table.as_mut().expect("目标表").connection_id = "other".to_owned();
        pane.bind_source(other);
        pane.import_table = "orders_new".to_owned();
        assert!(!pane.target_connection_matches("notes"), "换了连接：旧连接的生产判定不能放行新连接");
    }

    /// 用户从下拉改选类型后提示要重新评估：把装不下的类型选回来，提示要重新出现。
    #[test]
    fn re_picking_a_narrow_type_brings_the_note_back() {
        let mut pane = exchange_pane();
        pane.bind_source(table_source("orders", &["id"]));
        pane.import_table = "orders_new".to_owned();
        let parsed = crate::export::ParsedTable { columns: vec!["note".to_owned()], rows: vec![vec![Some("x".repeat(5000))]] };
        pane.create = Some(CreateDraft { columns: crate::export::create_columns("sqlserver", &parsed), ..CreateDraft::default() });
        let column = &pane.create.as_ref().expect("建表草稿").columns[0];
        assert_eq!(column.note_for("varchar(255)"), column.note, "默认类型与改回的类型同样装不下时提示一致");
        assert!(column.note_for("varchar(255)").is_some());
        assert!(column.note_for("nvarchar(max)").is_none(), "选到足够宽的类型后提示消失");
    }

    /// 建表与导入进行中点「取消建表」：真正取消后台任务，提示如实说已完成的范围，
    /// 不声称「没有建表，也没有写入任何行」。
    #[test]
    fn cancelling_while_running_stops_the_background_task_and_stays_honest() {
        let mut pane = exchange_pane();
        pane.bind_source(table_source("orders", &["id"]));
        pane.import_table = "orders_new".to_owned();
        let mut draft = create_draft(false);
        draft.running = true;
        pane.create = Some(draft);
        pane.log.push(TaskView::running("import", "import", i18n::text(Locale::ZhCn, "export.task.running")));
        let token = pane.services.tasks.begin("import");
        pane.cancel_create();
        assert!(
            matches!(pane.services.tasks.accept("import", token, ()), crate::application::TaskOutcome::Cancelled { .. }),
            "后台任务必须真的被取消"
        );
        assert!(pane.create.is_some(), "运行中的草稿留到后台结果回来再收尾");
        assert_ne!(pane.notice, i18n::text(Locale::ZhCn, "export.create.cancelled"), "运行中取消不能声称没有建表也没有写入：{}", pane.notice);
        assert!(pane.notice.contains("已取消"), "{}", pane.notice);

        // 后台结果回来之后再取消：同样不能说「没有建表也没有写入」。
        if let Some(draft) = pane.create.as_mut() {
            draft.running = false;
        }
        assert!(!pane.create_ready(), "被取消过的草稿不能直接再执行");
        pane.cancel_create();
        assert!(pane.create.is_none());
        assert_ne!(pane.notice, i18n::text(Locale::ZhCn, "export.create.cancelled"), "跑过之后再取消也不能声称没有建表也没有写入：{}", pane.notice);
    }

    /// 导入没有返回结果：说明可能写入了一部分，重新选文件之前不能再确认。
    #[gpui_kit::test]
    fn an_import_without_a_result_is_not_called_a_plain_failure(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext as _;
        let pane = cx.update(|cx| cx.new(|_| exchange_pane()));
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<crate::export::ImportReport, String>>();
        drop(tx);
        let lost = futures::executor::block_on(rx);
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.confirmed = true;
                pane.finish_import(lost, cx);
                assert!(pane.notice.contains("可能已经写入一部分"), "{}", pane.notice);
                assert!(!pane.confirmed);
                pane.notice.clear();
                pane.confirm(cx);
                assert!(pane.notice.contains("先核对目标表"), "{}", pane.notice);
                assert!(!pane.log.tasks.iter().any(|task| task.running_now()));
            })
        });
    }

    /// 全表导出必须带界面已应用的那份条件：否则导出的是整张表，而不是用户看到的那组行。
    #[test]
    fn full_export_carries_the_applied_filter_condition() {
        let mut pane = exchange_pane();
        let mut source = table_source("customers", &["id", "name"]);
        source.condition = ExchangeCondition {
            filters: Vec::new(),
            search: Some("甲".to_owned()),
            expression: Some("id > 2".to_owned()),
        };
        assert!(source.condition.narrowing());
        pane.bind_source(source);
        let request = pane.full_request(pane.source().table.clone().expect("目标表"), std::path::PathBuf::from("/tmp/full.csv"));
        assert_eq!(request.mode, "table-full");
        assert_eq!(request.search.as_deref(), Some("甲"));
        assert_eq!(request.filter_expression.as_deref(), Some("id > 2"), "SQL 条件跟着全表导出走");
        assert!(request.filters.is_empty());
        // 没有条件时不带任何筛选：全表就是全表。
        pane.bind_source(table_source("customers", &["id", "name"]));
        let plain = pane.full_request(pane.source().table.clone().expect("目标表"), std::path::PathBuf::from("/tmp/plain.csv"));
        assert!(plain.search.is_none() && plain.filter_expression.is_none() && plain.filters.is_empty());
    }

    fn query_source(running: bool) -> ExchangeSource {
        ExchangeSource {
            kind: ExchangeSourceKind::Query,
            item: Some("query-1".to_owned()),
            table: None,
            columns: vec!["label".to_owned()],
            rows: vec![vec![Some("真实".to_owned())]],
            truncated: false,
            running,
            label: "查询结果".to_owned(),
            context: "笔记 / main".to_owned(),
            preview_bytes: None,
            condition: Default::default(),
            query: None,
        }
    }

    fn query_source_with(sql: &str, single: bool) -> ExchangeSource {
        let mut source = query_source(false);
        source.query = Some(QueryExportSource {
            connection_id: "notes".to_owned(),
            engine: "sqlite".to_owned(),
            database: "main".to_owned(),
            sql: sql.to_owned(),
            single,
        });
        source
    }

    #[test]
    fn query_source_without_a_statement_has_no_full_capability_and_reports_running_not_success() {
        let mut pane = exchange_pane();
        pane.bind_source(query_source(true));
        assert!(!pane.source().full_available(), "执行中的查询结果没有全量导出能力");
        let text = pane.lines().join("\n");
        assert!(text.contains("来源 当前查询结果"), "{text}");
        assert!(text.contains("目标 查询结果"), "{text}");
        assert!(text.contains("已读取 1 行"), "{text}");
        assert!(text.contains("查询正在执行"), "{text}");
        assert!(!text.contains("已完成"), "{text}");

        pane.bind_source(query_source(false));
        assert!(!pane.source().full_available(), "没有可重新执行的语句时不能声称全量能力");
        let text = pane.lines().join("\n");
        assert!(text.contains("全量导出不可用"), "不能重新执行时要给出具体原因：{text}");
        assert!(!text.contains("查询正在执行"), "{text}");
    }

    /// 查询结果的全量导出只在「单条 + 只读」时开放；多语句与非只读语句只能导出已读取的行。
    #[test]
    fn query_full_export_needs_a_single_read_only_statement() {
        let mut pane = exchange_pane();
        pane.bind_source(query_source_with("SELECT label FROM notes", true));
        assert!(pane.source().full_available(), "单条只读语句可以重新执行并全量导出");
        pane.bind_source(query_source_with("SELECT label FROM notes", false));
        assert!(!pane.source().full_available(), "多语句或多结果集不能重新执行导出");
        pane.bind_source(query_source_with("SELECT 1; SELECT 2", true));
        assert!(!pane.source().full_available(), "多语句不能重新执行导出");
        pane.bind_source(query_source_with("DELETE FROM notes", true));
        assert!(!pane.source().full_available(), "非只读语句不能重新执行导出");
        assert_eq!(pane.blocked_reason(BlockedAction::ExportFull), "ui.exchange.fullQueryGate");
    }

    /// 查询结果的全量导出请求带用户原文语句，不追加读取上限；确认前不弹保存对话框。
    #[test]
    fn query_full_request_carries_the_user_statement_after_confirmation() {
        let mut pane = exchange_pane();
        pane.bind_source(query_source_with("SELECT label FROM notes WHERE id > 2", true));
        let query = pane.source().query.clone().expect("查询来源");
        let request = pane.query_full_request(&query, std::path::PathBuf::from("/tmp/query.csv"));
        assert_eq!(request.mode, "query");
        assert_eq!(request.statement, "SELECT label FROM notes WHERE id > 2", "发出去的是用户原文，不追加读取上限");
        assert!(request.acknowledged, "确认过的重新执行才发出");
        // 与「导出已读取的行」同一份 BOM 规则：除 JSON 外都写 UTF-8 BOM。
        assert_eq!(request.bom, pane.format_name != "json");
        assert_eq!(request.table.connection_id, "notes");
        assert!(request.filters.is_empty() && request.search.is_none() && request.filter_expression.is_none());
    }

    /// 英文界面里导入导出面板的文字（来源分段、文字清单、不可用原因、取消说明）不含中文。
    #[test]
    fn english_exchange_copy_has_no_chinese() {
        let cjk = |text: &str| text.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch) || ('\u{3000}'..='\u{303f}').contains(&ch) || ('\u{ff00}'..='\u{ffef}').contains(&ch));
        let mut pane = exchange_pane();
        pane.set_locale(Locale::En);
        let ascii = |mut source: ExchangeSource| {
            source.context = "notes / main".to_owned();
            source.rows = vec![vec![Some("a".to_owned())]];
            source.label = "result".to_owned();
            source
        };
        let mut empty_table = ascii(table_source("orders", &[]));
        empty_table.columns.clear();
        let mut loading = ascii(table_source("orders", &["id"]));
        loading.running = true;
        loading.truncated = true;
        let mut no_table = ascii(table_source("orders", &[]));
        no_table.table = None;
        no_table.columns.clear();
        let mut empty_query = ascii(query_source(false));
        empty_query.columns.clear();
        for source in [ascii(table_source("orders", &["id"])), empty_table, loading, no_table, ascii(query_source(true)), ascii(query_source(false)), empty_query] {
            pane.bind_source(source);
            for range in ["all", "100"] {
                pane.apply_range(range);
                let text = pane.lines().join("\n");
                assert!(!cjk(&text), "英文清单残留中文：{text}");
                assert!(!cjk(&pane.empty_reason()), "{}", pane.empty_reason());
            }
        }
        for kind in [ExchangeSourceKind::Table, ExchangeSourceKind::Query] {
            let label = i18n::text(Locale::En, kind.label_key());
            assert!(!cjk(&label) && i18n::text(Locale::ZhCn, kind.label_key()).starts_with("当前"), "{label}");
        }
        pane.log.push(TaskView::running("dump-1", "dump", "running"));
        pane.cancel_current();
        assert!(!cjk(&pane.notice) && pane.notice.starts_with("Cancelled"), "{}", pane.notice);
        for key in [Some("export.import.gaps"), Some("ui.exchange.noMapping")] {
            assert!(!cjk(&i18n::text(Locale::En, key.unwrap())));
        }
        assert_eq!(block_unmapped(false, &BTreeMap::new()), Some("ui.exchange.noMapping"));
    }

    #[test]
    fn export_range_limits_loaded_rows_and_resets_with_the_source() {
        let mut pane = exchange_pane();
        let mut source = table_source("customers", &["id", "name"]);
        source.rows = (0..150).map(|index| vec![Some(index.to_string()), Some("甲".to_owned())]).collect();
        pane.bind_source(source);
        pane.apply_range("100");
        let (rows, limited) = pane.rows_for_export();
        assert_eq!(rows.len(), 100);
        assert!(limited, "超过上限的已读取行必须标记截断");
        let text = pane.lines().join("\n");
        assert!(text.contains("范围 前 100 行"), "{text}");
        pane.apply_range("all");
        let (rows, limited) = pane.rows_for_export();
        assert_eq!(rows.len(), 150);
        assert!(!limited);
        pane.apply_range("1000");
        assert_eq!(pane.row_limit, Some(1000));
        pane.bind_source(table_source("orders", &["id"]));
        assert_eq!(pane.row_limit, None, "换来源后范围不能沿用");
    }

    #[test]
    fn cancelled_task_copy_is_not_the_running_label() {
        let mut pane = ExchangePane::new(Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(std::env::temp_dir().join(format!(
            "rillsql-exchange-copy-{}",
            uuid::Uuid::new_v4()
        )))))));
        pane.notice = "已取消。实际完成范围 2 行。".to_owned();
        pane.log.push(TaskView::finish("dump-1", "dump", Phase::Cancelled, 2, pane.notice.clone(), None));
        let zh = pane.lines().join("\n");
        assert!(zh.contains("已取消"), "{zh}");
        assert!(zh.contains("2"), "{zh}");
        assert!(!zh.contains("进行中"), "{zh}");
        pane.set_locale(Locale::En);
        let en = pane.lines().join("\n");
        assert!(en.contains("Cancelled"), "{en}");
        assert!(!en.contains("Running"), "{en}");
    }

    /// 已读取行里还有预览值时导出会被挡住；读到原值后写的是原值，信封不会落进文件。
    #[test]
    fn loaded_export_refuses_previews_and_writes_the_original_after_the_shared_read() {
        let mut pane = exchange_pane();
        let mut source = table_source("docs", &["id", "body"]);
        source.rows = vec![vec![Some("1".to_owned()), Some("\u{1}t:4096:预览".to_owned())]];
        pane.bind_source(source);
        let path = std::env::temp_dir().join(format!("rillsql-loaded-{}.csv", uuid::Uuid::new_v4()));
        pane.start_loaded(path.clone());
        let text = pane.lines().join("\n");
        assert!(text.contains(&i18n::text(Locale::ZhCn, "grid.export.needFull")), "{text}");
        assert!(!path.exists(), "预览值不该写出文件");

        // 网格按定位读到原值后再导出：写的是同一个原值。
        let mut source = table_source("docs", &["id", "body"]);
        source.rows = vec![vec![Some("1".to_owned()), Some("完整正文".to_owned())]];
        pane.bind_source(source);
        pane.start_loaded(path.clone());
        let written = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(written.contains("完整正文"), "{written}");
        assert!(!written.contains('\u{1}'), "文件里不能出现预览信封");
        let _ = std::fs::remove_file(&path);
    }

    /// 协议形状的普通文本：是不是信封取决于读出时的上限。1 KB 上限下 3000 字节被截断，
    /// 4 KB/64 KB 上限下它就是原值，导出必须原样写出；查询结果没有经过截断，同样不挡。
    #[test]
    fn loaded_export_compares_protocol_shaped_text_against_the_sheet_limit() {
        let shaped = format!("\u{1}t:3000:{}", "a".repeat(32));
        let mut pane = exchange_pane();
        let mut source = table_source("docs", &["id", "body"]);
        source.rows = vec![vec![Some("1".to_owned()), Some(shaped.clone())]];
        source.preview_bytes = Some(1024);
        pane.bind_source(source);
        let path = std::env::temp_dir().join(format!("rillsql-loaded-limit-{}.csv", uuid::Uuid::new_v4()));
        pane.start_loaded(path.clone());
        let text = pane.lines().join("\n");
        assert!(text.contains(&i18n::text(Locale::ZhCn, "grid.export.needFull")), "1 KB 上限下是信封：{text}");
        assert!(!path.exists(), "信封不该写出文件");

        for limit in [4 * 1024, 64 * 1024] {
            let mut source = table_source("docs", &["id", "body"]);
            source.rows = vec![vec![Some("1".to_owned()), Some(shaped.clone())]];
            source.preview_bytes = Some(limit);
            pane.bind_source(source);
            pane.start_loaded(path.clone());
            let written = std::fs::read_to_string(&path).unwrap_or_default();
            assert!(written.contains(&shaped), "{limit} 上限下这段是原值：{written}");
            let _ = std::fs::remove_file(&path);
        }

        // 查询结果没有预览截断：协议形状的文本直接导出。
        let mut source = query_source(false);
        source.rows = vec![vec![Some(shaped.clone())]];
        source.columns = vec!["label".to_owned()];
        pane.bind_source(source);
        pane.start_loaded(path.clone());
        let written = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(written.contains(&shaped), "查询结果里的协议形状文本是原值：{written}");
        let _ = std::fs::remove_file(&path);
    }
}


#[cfg(test)]
mod background_export_tests {
    use super::*;
    use gpui_kit::AppContext as _;

    #[gpui_kit::test]
    fn loaded_file_write_runs_in_background_and_releases_its_snapshot(cx: &mut gpui_kit::TestAppContext) {
        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("rillsql-background-export-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("large.csv");
        let services = Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))));
        let pane = cx.update(|cx| cx.new(|_| ExchangePane::new(services)));
        let spec = Arc::new(crate::export::LoadedExport {
            id: "background".into(), format: "csv".into(), path: path.clone(), columns: vec!["body".into()],
            rows: (0..10_000).map(|_| vec![Some("x".repeat(1024))]).collect(), truncated: false,
            delimiter: ',', null_token: "NULL".into(), bom: false, table: "items".into(), schema: String::new(), cancel_after_rows: None, fail_after_rows: None,
        });
        let snapshot = Arc::downgrade(&spec);
        cx.update(|cx| pane.update(cx, |pane, cx| {
            pane.launch_loaded(spec, cx);
            assert!(pane.running());
            pane.command("exchange-format:json", cx);
            assert_eq!(pane.format_name, "json", "写文件期间仍能操作界面状态");
        }));
        let start = std::time::Instant::now();
        loop {
            cx.run_until_parked();
            if cx.update(|cx| !pane.read(cx).running()) { break; }
            assert!(start.elapsed() < std::time::Duration::from_secs(30));
            std::thread::park_timeout(std::time::Duration::from_millis(5));
        }
        cx.update(|cx| {
            assert_eq!(pane.read(cx).tasks()[0].phase, Phase::Done);
            assert_eq!(pane.read(cx).tasks()[0].done_rows, 10_000);
        });
        assert!(std::fs::metadata(&path).unwrap().len() > 10_000_000);
        assert!(snapshot.upgrade().is_none(), "完成后不得继续持有导出数据快照");
        let _ = std::fs::remove_dir_all(dir);
    }
}
#[cfg(test)]
mod unified_state_tests {
    use super::*;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Point, TestAppContext, WindowBounds, WindowOptions, px, size};

    fn services() -> Arc<AppServices> {
        let dir = std::env::temp_dir().join(format!("rillsql-exchange-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Arc::new(AppServices::new(Arc::new(crate::connections::Service::new_for_test(dir.join("connections.sqlite")))))
    }

    fn pane() -> ExchangePane {
        ExchangePane::new(services())
    }

    fn rows(columns: &[&str]) -> Vec<Vec<Option<String>>> {
        if columns.is_empty() {
            Vec::new()
        } else {
            vec![columns.iter().map(|name| Some((*name).to_owned())).collect()]
        }
    }

    /// 表来源：table 为 None 就是“当前没有表”，列清空就是“没有可用结果”。
    fn table_source(table: Option<&str>, columns: &[&str], running: bool) -> ExchangeSource {
        ExchangeSource {
            kind: ExchangeSourceKind::Table,
            item: Some("table-1".to_owned()),
            table: table.map(|name| TableRef {
                connection_id: "notes".to_owned(),
                database: "main".to_owned(),
                schema: String::new(),
                table: name.to_owned(),
                engine: "sqlite".to_owned(),
                include_foreign_keys: false,
            }),
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
            rows: rows(columns),
            truncated: false,
            running,
            label: "orders".to_owned(),
            context: "笔记 / main".to_owned(),
            preview_bytes: None,
            condition: Default::default(),
            query: None,
        }
    }

    fn query_source(columns: &[&str], running: bool) -> ExchangeSource {
        ExchangeSource {
            kind: ExchangeSourceKind::Query,
            item: Some("query-1".to_owned()),
            table: None,
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
            rows: rows(columns),
            truncated: false,
            running,
            label: "结果".to_owned(),
            context: "笔记 / main".to_owned(),
            preview_bytes: None,
            condition: Default::default(),
            query: None,
        }
    }

    /// 四态互斥且顺序固定：运行中优先于空态，没有表与没有结果各自成立，就绪才谈导出。
    #[test]
    fn source_state_separates_running_no_table_no_result_and_ready() {
        let mut pane = pane();
        for (source, expected) in [
            (table_source(Some("orders"), &["id"], false), SourceState::Ready),
            (table_source(Some("orders"), &["id"], true), SourceState::Running),
            (table_source(None, &[], false), SourceState::NoTable),
            (table_source(Some("orders"), &[], false), SourceState::NoResult),
            (query_source(&["label"], false), SourceState::Ready),
            (query_source(&[], false), SourceState::NoResult),
            (query_source(&["label"], true), SourceState::Running),
        ] {
            pane.bind_source(source);
            assert_eq!(pane.source_state(), expected);
        }
        // 运行中压过其它判定：即使查询一项的列已经清空，也先报“读取中”。
        pane.bind_source(query_source(&[], true));
        assert_eq!(pane.source_state(), SourceState::Running);
    }

    /// 每条被挡住的行动作都给出自己的原因，并补一个与原因不同的下一步。
    #[test]
    fn blocked_actions_name_the_reason_and_the_next_step() {
        let mut pane = pane();

        pane.bind_source(query_source(&["label"], true));
        assert_eq!(pane.blocked_reason(BlockedAction::ExportLoaded), "ui.exchange.queryRunning");
        assert_eq!(pane.blocked_next(BlockedAction::ExportLoaded), "ui.exchange.next.waitRead");
        assert_eq!(pane.blocked_reason(BlockedAction::ExportFull), "ui.exchange.fullSourceRunning");
        assert_eq!(pane.blocked_reason(BlockedAction::Dump), "ui.exchange.dumpQueryOnly");
        assert_eq!(pane.blocked_reason(BlockedAction::Migrate), "ui.exchange.migrateQueryOnly");

        pane.bind_source(table_source(None, &[], false));
        assert_eq!(pane.blocked_reason(BlockedAction::ExportLoaded), "ui.exchange.noTableData");
        assert_eq!(pane.blocked_next(BlockedAction::ExportLoaded), "ui.exchange.next.openTable");
        assert_eq!(pane.blocked_reason(BlockedAction::ExportFull), "ui.exchange.fullNoTable");
        assert_eq!(pane.blocked_reason(BlockedAction::Dump), "ui.exchange.dumpNoConnection");
        assert_eq!(pane.blocked_reason(BlockedAction::Migrate), "ui.exchange.migrateNoTable");

        pane.bind_source(query_source(&[], false));
        assert_eq!(pane.blocked_reason(BlockedAction::ExportLoaded), "ui.exchange.queryEmpty");
        assert_eq!(pane.blocked_next(BlockedAction::ExportLoaded), "ui.exchange.next.runQuery");

        pane.bind_source(table_source(Some("orders"), &["id"], true));
        assert_eq!(pane.blocked_reason(BlockedAction::Migrate), "ui.exchange.migrateSourceRunning");
        assert_eq!(pane.blocked_next(BlockedAction::Migrate), "ui.exchange.next.waitRead");

        // 就绪却仍被挡住：只剩来源类型不允许，下一步是切到当前表数据。
        pane.bind_source(query_source(&["label"], false));
        assert_eq!(pane.blocked_next(BlockedAction::ExportFull), "ui.exchange.next.switchToTable");

        // 原因与下一步是两句不同的话，不能把状态说明当下一步用。
        for source in [table_source(None, &[], false), query_source(&[], false), query_source(&["label"], false)] {
            pane.bind_source(source);
            for action in [BlockedAction::ExportLoaded, BlockedAction::ExportFull, BlockedAction::Dump, BlockedAction::Migrate] {
                let reason = i18n::text(Locale::ZhCn, pane.blocked_reason(action));
                let next = i18n::text(Locale::ZhCn, pane.blocked_next(action));
                assert!(!reason.is_empty(), "{action:?}");
                assert!(next.starts_with("下一步"), "{next}");
                assert_ne!(reason, next);
            }
        }
    }

    /// 无表、无结果、任务空态的文案各不相同；英文里不夹中文。
    #[test]
    fn state_copy_differs_per_case_and_english_has_no_chinese() {
        let keys = [
            "ui.exchange.state.noTableTitle",
            "ui.exchange.noTableData",
            "ui.exchange.state.noResultTitle",
            "ui.exchange.noResult",
            "ui.exchange.noTableColumns",
            "ui.exchange.state.tasksTitle",
            "ui.exchange.state.tasksDetail",
            "ui.exchange.state.refresh",
            "ui.exchange.useTable",
            "ui.exchange.next.waitRead",
            "ui.exchange.next.openTable",
            "ui.exchange.next.runQuery",
            "ui.exchange.next.refresh",
            "ui.exchange.next.switchToTable",
        ];
        let cjk = |text: &str| text.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch) || ('\u{3000}'..='\u{303f}').contains(&ch) || ('\u{ff00}'..='\u{ffef}').contains(&ch));
        let mut zh: Vec<String> = Vec::new();
        for key in keys {
            let zh_text = i18n::text(Locale::ZhCn, key);
            let en_text = i18n::text(Locale::En, key);
            assert!(!zh_text.is_empty() && !en_text.is_empty(), "{key}");
            assert!(!cjk(&en_text), "{key} 英文里夹了中文：{en_text}");
            zh.push(zh_text);
        }
        // “没有表”与“没有结果”必须是两句不同的话（R9：无数据与无命中不共用文案）。
        assert_ne!(i18n::text(Locale::ZhCn, "ui.exchange.noTableData"), i18n::text(Locale::ZhCn, "ui.exchange.noResult"));
        assert_ne!(i18n::text(Locale::ZhCn, "ui.exchange.state.noTableTitle"), i18n::text(Locale::ZhCn, "ui.exchange.state.noResultTitle"));
        for (index, text) in zh.iter().enumerate() {
            for other in zh.iter().skip(index + 1) {
                assert_ne!(text, other, "两条状态文案重复：{text}");
            }
        }
    }

    struct PaneHost {
        pane: gpui_kit::Entity<ExchangePane>,
    }

    impl Render for PaneHost {
        fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            use crate::ui::kit::ScrollAreaExt as _;
            // 与外壳的交换层同一套几何：宽 520，窗口更窄时右端留 60px。
            let drawer = 520.0_f32.min(f32::from(window.viewport_size().width) - 60.);
            div()
                .id("pane-host")
                .size_full()
                .flex()
                .justify_end()
                .child(
                    div()
                        .id("exchange-drawer-frame")
                        .test_support()
                        .w(px(drawer))
                        .h_full()
                        .scroll_area_y()
                        .child(self.pane.clone()),
                )
        }
    }

    fn open_pane(cx: &mut TestAppContext, width: f32) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<ExchangePane>) {
        let services = services();
        cx.update(|cx| {
            let pane = cx.new(|_| {
                let mut pane = ExchangePane::new(services);
                pane.open = true;
                pane
            });
            let host = cx.new(|_| PaneHost { pane: pane.clone() });
            let bounds = gpui_kit::Bounds { origin: Point::default(), size: size(px(width), px(900.)) };
            let (window, _view) = gpui_kit::open_window(
                WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
                cx,
                |_, _cx| host,
            )
            .expect("交换面板窗口");
            (window, pane)
        })
    }

    fn bind(cx: &mut TestAppContext, pane: &gpui_kit::Entity<ExchangePane>, source: ExchangeSource) {
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.bind_source(source);
                cx.notify();
            })
        });
    }

    fn frame(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle) {
        cx.update_window(window, |_, window, cx| window.render_frame(cx)).unwrap();
    }

    /// 抽屉宽度按外壳的钳制取值，面板里的动作不越过它的右边缘（R4：窄宽主操作可达）。
    fn assert_inside_drawer(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle, ids: &[&'static str], tag: &str) {
        cx.update_window(window, |_, window, _cx| {
            let drawer = window.try_find("exchange-drawer-frame").expect("抽屉框").bounds();
            let right = drawer.origin.x + drawer.size.width;
            let expected = 520.0_f32.min(f32::from(window.viewport_size().width) - 60.);
            assert!((drawer.size.width.as_f32() - expected).abs() < 0.5, "{tag}：抽屉宽度必须钳到 min(520, 视口-60)");
            for id in ids {
                if let Some(snapshot) = window.try_find(*id) {
                    let bounds = snapshot.bounds();
                    assert!(bounds.origin.x >= drawer.origin.x - px(0.5), "{tag}：{id} 越过左边缘");
                    assert!(bounds.origin.x + bounds.size.width <= right + px(0.5), "{tag}：{id} 越过右边缘");
                }
            }
        })
        .unwrap();
    }

    fn pane_states_hold_at(cx: &mut TestAppContext, width: f32) {
        cx.update(gpui_kit::init);
        let (window, pane) = open_pane(cx, width);
        for (dark, compact) in [(false, true), (false, false), (true, true), (true, false)] {
            cx.update(|cx| {
                kit::apply_theme(dark, cx);
                let metrics = if compact { kit::Metrics::compact() } else { kit::Metrics::standard() };
                metrics.publish(cx);
            });
            let tag = format!("{width}/{}/{}", if dark { "dark" } else { "light" }, if compact { "compact" } else { "standard" });
            let action_ids = [
                "exchange-exchange-export-loaded",
                "exchange-exchange-export-full",
                "exchange-exchange-dump",
                "exchange-exchange-migrate",
                "exchange-exchange-task-cancel",
                "exchange-exchange-clear",
            ];

            // 就绪：来源卡没有空态，第一行是可点的导出动作，任务空态给出“导出已读取的行”。
            bind(cx, &pane, table_source(Some("orders"), &["id", "total"], false));
            frame(cx, window);
            cx.update_window(window, |_, window, _cx| {
                {
                    let source = window.within("exchange-source-card");
                    assert!(source.try_find("empty-state").is_none(), "{tag}：就绪时不该有空态");
                    assert!(source.try_find("inline-loading").is_none(), "{tag}：就绪时不该有加载态");
                }
                {
                    let export = window.within("exchange-export-card");
                    let loaded = export.try_find("exchange-exchange-export-loaded").expect("导出已读取的行");
                    assert_eq!(loaded.role(), Some(gpui_kit::Role::Button), "{tag}");
                    assert!(export.try_find("exchange-exchange-migrate").is_some(), "{tag}：有表时可迁移");
                }
                {
                    let tasks = window.within("exchange-tasks");
                    // 没有任务时只留一行说明；导出入口就在上面，不再重复按钮。
                    assert!(tasks.try_find("exchange-tasks-empty").is_some(), "{tag}：没有任务时给一行说明");
                    assert!(tasks.try_find("exchange-tasks-export").is_none(), "{tag}：任务区不重复导出按钮");
                }
                // 没有任务时取消与清除只能是禁用态，干脆不画。
                assert!(window.try_find("exchange-exchange-task-cancel").is_none(), "{tag}：没有任务时不显示取消");
                assert!(window.try_find("exchange-exchange-clear").is_none(), "{tag}：没有任务时不显示清除");
            })
            .unwrap();
            assert_inside_drawer(cx, window, &action_ids, &tag);

            // 运行中：来源卡是局部加载，不是空态；被挡住的导出动作分开说原因与下一步。
            bind(cx, &pane, table_source(Some("orders"), &["id"], true));
            frame(cx, window);
            cx.update_window(window, |_, window, _cx| {
                assert!(window.within("exchange-source-card").try_find("inline-loading").is_some(), "{tag}：运行中是局部加载");
                assert!(window.within("exchange-source-card").try_find("empty-state").is_none(), "{tag}：运行中不画空态");
                let blocked = window.within("exchange-export-card").try_find("exchange-exchange-export-loaded").expect("被挡住的导出");
                let label = blocked.label().unwrap_or_default().to_owned();
                assert!(label.contains("读取"), "{tag}：原因要说在读取：{label}");
                assert!(label.contains("下一步"), "{tag}：要给下一步：{label}");
            })
            .unwrap();
            assert_inside_drawer(cx, window, &action_ids, &tag);

            // 没有表：空态 + 重新读取来源，导出、全库导出与迁移都说明原因。
            bind(cx, &pane, table_source(None, &[], false));
            frame(cx, window);
            cx.update_window(window, |_, window, _cx| {
                {
                    let source = window.within("exchange-source-card");
                    assert!(source.try_find("empty-state").is_some(), "{tag}：没有表要有空态");
                    assert!(source.try_find("empty-state-detail").is_some(), "{tag}：空态要说明原因与下一步");
                    // 重新读取来源在"没有表"这种状态里产不出表来，所以不摆动作——和下一步的说法一致。
                    assert!(source.try_find("state-action").is_none(), "{tag}：没有表时不提供点了没用的动作");
                    assert!(source.try_find("exchange-source-refresh-no-table").is_none(), "{tag}：没有表时没有重新读取按钮");
                }
                let dump = window.within("exchange-export-card").try_find("exchange-exchange-dump").expect("被挡住的全库导出");
                let label = dump.label().unwrap_or_default().to_owned();
                assert!(label.contains("没有当前连接"), "{tag}：全库导出要说明没有连接目标：{label}");
                assert!(label.contains("下一步"), "{tag}：全库导出要给下一步：{label}");
                assert!(window.within("exchange-import-card").try_find("empty-state").is_none(), "{tag}：表数据来源不挂查询提示");
            })
            .unwrap();
            assert_inside_drawer(cx, window, &action_ids, &tag);

            // 没有结果：空态说明与下一步都不是“没有表”那一句；查询来源的导入区给出切换动作。
            bind(cx, &pane, query_source(&[], false));
            frame(cx, window);
            cx.update_window(window, |_, window, _cx| {
                {
                    let source = window.within("exchange-source-card");
                    assert!(source.try_find("empty-state").is_some(), "{tag}：没有结果要有空态");
                    assert!(source.try_find("exchange-source-refresh-no-result").is_some(), "{tag}：没有结果的下一步");
                }
                {
                    let import = window.within("exchange-import-card");
                    assert!(import.try_find("exchange-import-needs-table").is_some(), "{tag}：查询来源的导入要说明原因");
                    assert!(import.try_find("exchange-import-use-table").is_some(), "{tag}：查询来源的导入要给出切换动作");
                }
                let blocked = window.within("exchange-export-card").try_find("exchange-exchange-export-loaded").expect("被挡住的导出");
                let label = blocked.label().unwrap_or_default().to_owned();
                assert!(label.contains("没有结果"), "{tag}：原因要是没有结果：{label}");
            })
            .unwrap();
            assert_inside_drawer(cx, window, &action_ids, &tag);
        }
    }

    /// 任务失败后，来源、格式与范围都保持原样，改掉原因就能再来一次。
    #[gpui_kit::test]
    fn a_failed_export_keeps_the_choices(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, pane) = open_pane(cx, 1360.);
        bind(cx, &pane, table_source(Some("orders"), &["id", "total"], false));
        cx.update(|cx| {
            pane.update(cx, |pane, cx| {
                pane.command("exchange-format:json", cx);
                pane.command("exchange-range:100", cx);
                pane.fail_open("export-1", "export", "disk full".into());
                cx.notify();
            })
        });
        frame(cx, window);
        cx.update(|cx| {
            let pane = pane.read(cx);
            assert_eq!((pane.format_name.as_str(), pane.row_limit), ("json", Some(100)));
            assert_eq!(pane.source.table.as_ref().map(|table| table.table.as_str()), Some("orders"));
            assert_eq!(pane.log.tasks.last().map(|task| task.phase), Some(Phase::Failed));
        });
        cx.update_window(window, |_, window, _| assert!(window.try_find("exchange-exchange-export-loaded").is_some(), "失败后仍可再次导出")).unwrap();
    }

    #[gpui_kit::test]
    fn exchange_states_hold_at_1360(cx: &mut TestAppContext) {
        pane_states_hold_at(cx, 1360.);
    }

    #[gpui_kit::test]
    fn exchange_states_hold_at_900(cx: &mut TestAppContext) {
        pane_states_hold_at(cx, 900.);
    }

    #[gpui_kit::test]
    fn exchange_states_hold_at_640(cx: &mut TestAppContext) {
        pane_states_hold_at(cx, 640.);
    }

    /// 来源没就绪时不摆一个点了没用的导出动作：任务空态回到只说明。
    #[gpui_kit::test]
    fn tasks_empty_state_drops_the_export_action_when_the_source_is_not_ready(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, pane) = open_pane(cx, 900.);
        bind(cx, &pane, table_source(None, &[], false));
        frame(cx, window);
        cx.update_window(window, |_, window, _cx| {
            let tasks = window.within("exchange-tasks");
            assert!(tasks.try_find("exchange-tasks-empty").is_some());
            assert!(tasks.try_find("exchange-tasks-export").is_none(), "来源没就绪时任务空态不提供导出动作");
        })
        .unwrap();
    }

    /// 面板上「全库导出」与「跨库迁移」读的是同一个来源，但执行守卫不同：全库导出只依赖连接/引擎/库名，
    /// 读取中可以开始；跨库迁移要读当前来源的行，必须等读取结束。这条用例把"画出来的动作"与
    /// "真的能做"钉在一起，避免再出现能点却一定失败的入口。
    #[gpui_kit::test]
    fn dump_action_matches_its_execution_guard_while_the_source_is_running(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(gpui_kit::init);
        let (window, pane) = open_pane(cx, 900.);
        bind(cx, &pane, table_source(Some("orders"), &["id"], true));
        frame(cx, window);

        // 1) 呈现：读取中「全库导出」是可点动作（可访问名称只有标题），「跨库迁移」是带原因与下一步的被挡住的行。
        cx.update_window(window, |_, window, _cx| {
            let dump = window.try_find("exchange-exchange-dump").expect("全库导出");
            assert_eq!(dump.label(), Some("开始全库导出"), "读取中「全库导出」必须是可点动作");
            let migrate = window.try_find("exchange-exchange-migrate").expect("跨库迁移");
            assert!(migrate.label().unwrap_or_default().contains("下一步"), "相邻的「跨库迁移」在读取中仍被挡住");
        })
        .unwrap();

        // 2) 执行守卫：读取中的「导出已读取的行」被挡下来，而且不会先弹保存对话框。
        cx.update(|cx| pane.update(cx, |pane, cx| pane.prompt_save(SaveKind::Loaded, cx)));
        let blocked = cx.update(|cx| pane.read(cx).tasks().iter().filter(|task| task.phase == Phase::Blocked).count());
        assert_eq!(blocked, 1, "读取中「导出已读取的行」必须被挡下");
        assert!(!cx.did_prompt_for_new_path(), "被挡下的动作不能先弹保存对话框");

        // 3) 同一时刻「全库导出」真的能开始：守卫放行、弹出保存对话框、不产生被挡住的记录。
        cx.update(|cx| pane.update(cx, |pane, cx| pane.prompt_save(SaveKind::Dump, cx)));
        assert!(cx.did_prompt_for_new_path(), "读取中的「全库导出」必须真的打开保存对话框");
        let blocked_after_dump = cx.update(|cx| pane.read(cx).tasks().iter().filter(|task| task.phase == Phase::Blocked).count());
        assert_eq!(blocked_after_dump, blocked, "全库导出不应在读取中被挡下");
    }

    /// 查询结果已全部读取时，已读取的行就是整个结果：入口叫“导出结果”，不再摆一条
    /// 不可用的“导出全部结果”；结果被截断时仍如实说明只能导出已读取部分。
    #[gpui_kit::test]
    fn a_complete_query_result_exports_as_the_whole_result(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, pane) = open_pane(cx, 900.);
        bind(cx, &pane, query_source(&["city", "total"], false));
        frame(cx, window);
        cx.update_window(window, |_, window, _cx| {
            let export = window.within("exchange-export-card");
            let loaded = export.try_find("exchange-exchange-export-loaded").expect("导出结果");
            assert_eq!(loaded.role(), Some(gpui_kit::Role::Button));
            assert!(export.try_find("exchange-exchange-export-full").is_none(), "没有可重新执行的语句时，完整结果不再列出不可用的全量导出");
        })
        .unwrap();
        // 没有可重新执行的语句时，完整的查询结果也要给出说明，不能静默消失。
        cx.update_window(window, |_, window, _cx| {
            let export = window.within("exchange-export-card");
            assert!(export.try_find("exchange-full-note").is_some(), "完整结果不支持全量导出时仍要说明原因");
        })
        .unwrap();
        let mut partial = query_source(&["city", "total"], false);
        partial.truncated = true;
        bind(cx, &pane, partial);
        frame(cx, window);
        cx.update_window(window, |_, window, _cx| {
            let export = window.within("exchange-export-card");
            assert!(export.try_find("exchange-exchange-export-full").is_some(), "截断的结果仍说明全量导出不可用");
        })
        .unwrap();
    }

    /// 单条只读语句的查询结果列出可用的全量导出；点它先确认「将重新执行这条语句并导出全部行」，
    /// 确认之后才弹保存路径对话框。
    #[gpui_kit::test]
    fn query_full_export_asks_for_confirmation_before_the_save_dialog(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, pane) = open_pane(cx, 900.);
        let mut source = query_source(&["city", "total"], false);
        source.truncated = true;
        source.query = Some(QueryExportSource {
            connection_id: "notes".to_owned(),
            engine: "sqlite".to_owned(),
            database: "main".to_owned(),
            sql: "SELECT city, total FROM orders".to_owned(),
            single: true,
        });
        bind(cx, &pane, source);
        frame(cx, window);
        cx.update_window(window, |_, window, _cx| {
            let export = window.within("exchange-export-card");
            assert!(export.try_find("exchange-exchange-export-full").is_some(), "单条只读语句的查询结果可以全量导出");
        })
        .unwrap();

        cx.update(|cx| pane.update(cx, |pane, cx| pane.command("exchange-export-full", cx)));
        assert!(!cx.did_prompt_for_new_path(), "确认之前不弹保存对话框");
        cx.update_window(window, |_, window, _cx| {
            let export = window.within("exchange-export-card");
            assert!(export.try_find("exchange-full-confirm").is_some(), "先给出重新执行的确认");
        })
        .unwrap();

        cx.update(|cx| pane.update(cx, |pane, cx| pane.command("exchange-full-confirm", cx)));
        assert!(cx.did_prompt_for_new_path(), "确认之后才选保存路径");
    }
}
