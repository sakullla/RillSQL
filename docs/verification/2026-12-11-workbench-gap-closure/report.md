# 集成验证报告：RillSQL 日常查询与改数据短板补齐（T9）

验证日期 2026-12-12；仓库 main，提交 48d1ea4；写入范围仅 `docs/verification/2026-12-11-workbench-gap-closure/`。

证据分两类逐条标注：Rust 测试证据（cargo test / clippy / live 测试输出）与原生应用证据（Windows 桌面会话启动 debug 版 rillsql.exe，隔离资料目录 + 通用夹具，实际操作并截图）。

本报告由执行 Owner 根据 T9 Worker 返回的结果落盘；第 9 节的四个问题在本次验证后仍未修复。

## 1. 环境与隐私隔离

- Windows 11 Pro x86_64，150% DPI（窗口 DPI 144），桌面 2560×1440；cargo 1.99.1 / rustc 1.99.1；下载时设 `CARGO_HTTP_CHECK_REVOKE=false`。
- 构建产物实际在用户目录 `.cargo/target/debug/rillsql.exe`，不是执行计划写的 `src-tauri/target/debug/rillsql.exe`（本机 `CARGO_TARGET_DIR` 指向用户 `.cargo/target`）。
- 隔离资料目录 `RILLSQL_DEBUG_DATA_DIR` 指向 `C:\Users\Public\rillsql-t9\data-old`（旧配置）与 `data-new`（本轮配置）。从未打开、复制、读取或截图用户真实资料目录。
- 通用夹具：`docker compose -f docker/compose.yaml up -d` 起 PostgreSQL 16(5432)、MySQL 8.4(3306)、MariaDB 11.4(3307)、SQL Server 2022(1433)、Redis 7(6379 与 7001-7003)、MongoDB 8(27017)，全部 healthy；验证后已 `docker compose down`（未删卷）。
- SQLite 演示库自建 `demo.sqlite`（customers 3 行、orders 500 行合成数据）与 `import_orders.csv`（12 行）、`import_orders.json`。
- 截图方式：PowerShell + .NET `PrintWindow(PW_RENDERFULLCONTENT)`，按 `DWMWA_EXTENDED_FRAME_BOUNDS` 裁剪，只截 RillSQL 窗口本身，不含桌面其它窗口。
- 隐私核对：截图与报告只出现通用夹具内容（连接名 demo-dev / demo-uat / demo-pg / demo-mysql / demo-mariadb、主机 127.0.0.1、账号 postgres / rillsql、库 rillsql / public、表 orders / customers / imported_orders、合成行数据）与 `C:\Users\Public\...` 自建路径；没有真实环境的连接名、主机、账号、口令、库表列名或行数据，也没有本机账户名。

## 2. 门禁结果（Rust 测试证据）

| 门禁 | 命令 | 退出码 | 结果 |
| --- | --- | --- | --- |
| 全量测试第 1 次 | `cargo test --manifest-path src-tauri/Cargo.toml --locked` | 0 | rillsql_lib 2220 passed / 0 failed / 38 ignored（共 2258 条，101.65s）；main 0 条；rillsql-package 1 passed；doc-tests 0 条 |
| 全量测试第 2 次 | 同上 | 0 | 同样 2220 passed / 0 failed / 38 ignored（106.80s），未出现 0xc0000409 崩溃 |
| Clippy | `cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets --locked` | 0 | 无告警输出。注意：cargo 判定输入未变，直接复用缓存结果（Finished in 1.32s），没有重新跑 rustc |
| 原生构建 | `cargo build --manifest-path src-tauri/Cargo.toml --bin rillsql --locked` | 0 | Finished dev profile in 3m 55s |

T13 记录过的全量测试偶发崩溃（0xc0000409）在两次运行中都没有复现。

## 3. live 测试（Rust 测试证据）

| 测试 | 命令（`cargo test --manifest-path src-tauri/Cargo.toml --locked -- --ignored <filter>`） | 结果 |
| --- | --- | --- |
| T11 SQL Server 导出流式（5 条）`adapters::sqlserver::grid_read_live_tests` | `-- --ignored adapters::sqlserver::grid_read_live_tests` | 已运行：4 通过 / 1 失败，退出码 101；重跑结果相同 |
| T4 `export::tests::query_full_export_realigns_the_session_database_after_drift` | `-- --ignored query_full_export_realigns_the_session_database_after_drift` | 已运行：失败，退出码 101，两次失败点不同（见第 9 节） |
| PostgreSQL / MySQL / MariaDB 实际执行分析 live 测试 | — | 不存在，未运行：仓库里没有 `#[ignore]` 的实际执行分析用例（grep 共 47 处 `#[ignore]`，逐条核对无此类）；T8 的分析用例是离线单元测试（`query/plan.rs`、`adapters/tests.rs`），已在全量测试通过 |
| （额外）`query::risk_live_tests::execution_risk_on_real_fixtures` | `-- --ignored execution_risk_on_real_fixtures --nocapture` | 已运行：通过，退出码 0；PostgreSQL、MySQL、MariaDB、SQL Server、SQLite、Redis、MongoDB 七个引擎全部完成 |

T11 失败用例与观测值：`typed_columns_export_as_text_instead_of_null`，panicked at `src\adapters\sqlserver\grid_read_live_tests.rs:155`，datetimeoffset 按 UTC 落文本：`[Text("128.50"), Text("0f8fad5b-d9cb-469f-a165-70867728950e"), Text("<root><a>1</a></root>"), Text("2024-01-02"), Text("15:04:05"), Text("2024-01-02 15:04:05"), Text("2024-01-02T11:04:05+00:00"), Null]`。

T4 两次失败：(1) 第一次 `src\export\tests.rs:791`，`ERROR 1044 (42000): Access denied for user 'rillsql'@'%' to database 'shop'` —— 本机 MySQL 卷早于 `docker/init/mysql-ux-round3.sql`，shop / shop_archive / shop_search_a / shop_search_b 四个库不存在；处理是把该种子应用到运行中的容器（`docker exec -i ... mysql -uroot -proot < docker/init/mysql-ux-round3.sql`，只新增库与授权，不重建卷、不改仓库）。(2) 补齐后 `src\export\tests.rs:805`，导出跑通（漂移后仍在 rillsql 库执行、写出 2 行），但 CSV 中文乱码：`'1','æž—å¤'` / `'2','å‘¨è¡¡'`，即 UTF-8 字节按 Latin-1 解码。

未运行的其它 `#[ignore]` 测试：`transaction::live_tests`、`adapters::postgres::index_live_tests`、`adapters::mysql::{index,object,table}_live_tests`、`adapters::mysql::catalog_read::search_live_tests`、`adapters::mysql::routine_definition`、`app::shell::tests` 夹具用例、`app::views::grid::session` MySQL live、`connections::tests` 大目录用例 —— 属于更早轮次或需要 `scripts/verify-*.py` 另起夹具。

夹具状态：mssql-init 首次 compose up 退出码 1（建库后立刻连接、库尚未上线），重跑报 `There is already an object named 'customers'`，卷内种子完整（customers 3 行、orders 3 行）；`execution_risk_on_real_fixtures` 留下 `risk_drop_<pid>` 探测表（既有行为，未清理）；原生验证建的 `public.imported_orders` 已 DROP TABLE。

## 4. 用本轮之前的本地配置启动（原生应用证据）

构造：`connections.sqlite` 按本轮之前的建表语句建库（取自 `git show 6a5426c:src-tauri/src/connections/store.rs` 的 `migrate()`，没有 `read_only` 列），写入 5 条连接；`app-state.json` version 2，theme=light、density=standard、locale=zh-CN、editorFont=13、editorTheme=studio、pageSize=100，空会话；不写 `sql-snippets.json` 与 `keybindings.json`。

| 检查 | 结果 | 证据 |
| --- | --- | --- |
| 应用正常启动 | 通过 | 00-：5 条连接列出，无只读标记 |
| 原有设置不变 | 通过 | 01-：设置页显示 浅色 / 标准 / 中文（简体）/ 13 px / 极简工作室；退出后 `app-state.json` 这些值原样保留，只补新字段默认值 |
| 原有连接可用 | 通过 | 02-：demo-dev 连接成功，状态栏「已连接 · demo-dev」 |
| 旧连接默认可写 | 通过 | 04-：SELECT COUNT(*) → 500；05-：INSERT → 「成功 · 影响 1 行」，服务器侧多了 id=99 |
| 默认快捷键不变 | 通过 | Ctrl+T 新建查询（03-）、Ctrl+K 命令面板（06-）、Ctrl+, 设置（01-） |
| 旧配置库升级 | 通过 | 会话后读 `connections.sqlite`：`read_only` 列已由迁移补上，5 条全部为 0 |
| 不产生新文件 | 通过 | 资料目录只有 `app-state.json`、`connections.sqlite`、`query-history.sqlite` |

## 5. R1–R6 原生验证（原生应用证据，除注明外均为 zh-CN / 浅色 / 紧凑 / 1360×900）

R1：连接表单只读开关（14-）；连接行只读徽标（10-）；页签与状态栏只读标识（11-）；网格只读徽标（15-）；写入被拒并说明原因「连接为只读：第 1 条语句会写入或无法判定是否会写入，整批没有发送。」（12-、13-），拦截后 customers 仍 4 行、无 id=98；只读连接上 SELECT 正常（15-）。未验证（原生）：关闭开关后写入恢复、Redis/MongoDB 拦截、其它写入落点（网格提交、结构变更、导入、对象编辑器、跨库迁移）——只有 Rust 测试证据。

R2（只读 SQLite 连接）：读取上限截断「100+ 行 / 再读取 100 行」（20-）；交换面板来源「当前查询结果」与「导出全部结果」，全库导出与跨库迁移在查询来源下禁用并给原因（21-）；任务「已导出 500 行 / 已完成」，「实际发送的语句：SELECT * FROM orders」无自动 LIMIT（22-）；导出文件实际 500 个数据行（id 1…500），表头与引号格式同「导出已读取的行」（含 BOM，NULL 写作 NULL）。未验证（原生）：进度、取消、报错不留文件、会话状态依赖、五种格式一致性（只做了 CSV）。环境说明：保存对话框默认目录是用户下载目录（`app/views/export/mod.rs` 的 `export_dir`），本次导出写到那里，核对内容后已删除该文件。

R3（PostgreSQL 夹具）：文件载入（30-）；填入 imported_orders 后横幅「目标表不存在：按文件全部行推断列类型，确认后建表并导入。」（31-）；推断列与类型可改、可空开关（id/customer_id bigint、status text、total bigint、created_on date、note text 可空）与 CREATE TABLE 预览（32-、33-）；确认后用 psql 核对 `public.imported_orders` 存在且 12 行、created_on 为 date（34- 显示面板回到既有表字段映射）。未验证（原生）：JSON 与 XLSX、生产确认、非法表名、取消确认、只读拦截。

R4：片段空态与新增按钮（40-）；表单与多行正文三行带行号、换行保留（41-、42-）；保存成功列表出现 demo-select / sel / 首行预览、提示「片段已保存」、`sql-snippets.json` 写出（43-）；删除确认层「删除后无法恢复。确认删除片段「demo-select」？」（44-）；删除成功回到空态、提示「片段已删除」、文件变为 `{"version":1,"snippets":[]}`（45-）。未验证（原生）：校验拒绝、补全插入、重启后仍在（本次在重启前已删除该片段，磁盘文件已核对，但没有做保存→重启→列表仍在的原生验证）、坏文件备份位置。

R5：列表每行有组合键、改绑、恢复默认，只展示条目标「不可改绑」并给原因（50-）；改绑 Ctrl+Shift+N 被拒「与一个只展示条目的组合键相同：设为 NULL」（51-）；改绑 Ctrl+Alt+N 成功并写入 `keybindings.json`（52-）；Ctrl+Alt+N 新建了查询页签，随后按 Ctrl+T 前后截图 MD5 相同（1fada936e4fb），旧键失效（53-）；命令面板显示「新建查询 — Ctrl+Alt+N」（54-）；恢复默认后覆盖层清空、再按 Ctrl+T 截图变化（55-）。未验证（原生）：重启后仍在、与可重绑命令冲突、破坏文本输入的组合键、无法解析的组合键、应用内菜单与帮助面板同步。

R6（PostgreSQL 夹具）：工具栏菜单两项「预估执行计划（Ctrl+Shift+E）」「实际执行分析」（63-）；实际分析计划视图徽标「代价 1.03 / 实际耗时 0.022 ms / 预估 3 行 / 实际 3 行 / 未发现明显问题」，节点行与右侧详情并列显示代价、实际耗时、预估行数、实际行数、循环次数（64-）；SQLite 连接上选实际分析提示「SQLite 不支持实际执行并分析，没有发送会修改数据的语句。」（65-）。未验证（原生）：MySQL / MariaDB 实际分析、UPDATE/DELETE 风险确认与取消、只读关系型连接上的拦截文案、预估模式与本轮之前一致。

## 6. 矩阵样本（原生应用证据）

| 界面 | zh-CN/浅色/紧凑/1360×900 | en/深色/标准/1360×900 | en/深色/标准/760×820 | zh-CN/深色/标准/760×820 |
| --- | --- | --- | --- | --- |
| R1 连接表单只读开关 | 已查 14- | 已查 78- | 已查 79- | 未查 |
| R1 只读标识（连接行/页签/状态栏） | 已查 10-/11- | 已查 70- | 已查 81- | 已查 82- |
| R1 网格只读标识与写入被拒 | 已查 12-/13-/15- | 未查 | 未查 | 未查 |
| R2 交换面板与全量导出 | 已查 21-/22- | 未查 | 未查 | 未查 |
| R3 导入建表 | 已查 31- 至 34- | 未查 | 未查 | 未查 |
| R4 片段区 | 已查 40- 至 45- | 已查 77- | 已查 80- | 未查 |
| R5 快捷键区 | 已查 50- 至 55- | 已查 77- | 已查 80- | 未查 |
| R6 计划菜单与实际分析 | 已查 63-/64- | 未查 | 未查 | 未查 |

主题扫描（设置页，en/深色/1360×900）：Studio、Warm Linen、Slate Mist、Forest Pine 四套都实际应用并截图（71- 至 74-）；逐张目视复核了 Studio 与 Forest Pine，Warm Linen 与 Slate Mist 已截图但未逐张复核；四张主题卡片本身完整可见，无重叠无截断。密度扫描（设置页，en/深色/1360×900）：紧凑、标准、宽松三档都实际切换并截图（75-、71-、76-），逐张目视复核，无重叠无截断。

已查组合里没有发现新增元素重叠；发现一处截断（英文只读徽标挤掉连接名）与一处焦点丢失（见第 7、9 节）。未检查的组合：R2、R3、R6 在英文/深色/窄屏/其它密度下的表现，R1 写入拦截在英文与深色下，640 宽度极限视口，浅色主题下的四套主题，设置页以外的密度扫描。

## 7. 焦点落点专项观察（原生应用证据）

保存成功后：点击保存 → 表单消失、列表出现片段、提示「片段已保存」（43-）；紧接着按 x、按 Tab、按 Enter，三张截图与保存后截图 MD5 完全相同（3e52339e8003），界面无任何变化；之后在空白处点击一次再按 Tab，焦点移到右上角「返回工作台」并出现可见焦点框，说明页面本身支持 Tab 导航，保存成功后确实是焦点丢失。删除成功后：点击删除 → 确认层 → 点击删除 → 列表回到空态、提示「片段已删除」（45-）；紧接着按 Tab，截图与删除后 MD5 完全相同（d4f5ff1843ec）。结论：片段保存成功与删除成功后键盘焦点都不落在任何元素上，键盘输入在用户再次点击之前无效，与本轮无焦点丢失的要求不符。

## 8. 截图索引

共 52 张，全部位于 `docs/verification/2026-12-11-workbench-gap-closure/screenshots/`，均为本机实际采集的 RillSQL 窗口图像。

- 00–06 旧配置启动：00-old-config-launch、01-old-config-settings、02-old-config-connected、03-old-config-new-query、04-old-config-select、05-old-config-insert-writable、06-old-config-palette（均 zh-CN_light_standard_1360x900）。
- 10–15 R1：10-r1-explorer-readonly-badge、11-r1-readonly-markers、12-r1-write-refused、13-r1-refusal-message、14-r1-connection-form-readonly-switch、15-r1-select-on-readonly（均 zh-CN_light_compact_1360x900）。
- 20–22 R2：20-r2-read-limit-truncated、21-r2-exchange-panel-full-export、22-r2-full-export-task-500-rows。
- 30–34 R3：30-r3-import-file-loaded、31-r3-target-table-name、32-r3-inferred-columns、33-r3-create-table-confirm、34-r3-after-create-import。
- 40–45 R4：40-r4-snippets-empty、41-r4-snippet-form、42-r4-snippet-multiline-body、43-r4-after-save-focus、44-r4-delete-confirm、45-r4-after-delete-focus。
- 50–55 R5：50-r5-rebind-form、51-r5-conflict-rejected、52-r5-rebound-ctrl-alt-n、53-r5-new-chord-opens-tab、54-r5-palette-shows-new-chord、55-r5-restored-default。
- 60–65 R6：60-r6-password-prompt、61-r6-postgres-connected、62-r6-postgres-query-tab、63-r6-plan-menu-two-modes、64-r6-analyze-actual-vs-estimated（均 zh-CN_light_compact_1360x900）、65-r6-analyze-unsupported-sqlite（zh-CN_dark_standard_1360x900）。
- 70–82 矩阵：70-matrix-workbench_en_dark_standard_1360x900、71-matrix-settings-appearance-studio_en_dark_standard_1360x900、72-matrix-settings-theme-warm-linen、73-matrix-settings-theme-slate-mist、74-matrix-settings-theme-forest-pine、75-matrix-settings-density-compact_en_dark_1360x900、76-matrix-settings-density-relaxed_en_dark_1360x900、77-matrix-settings-editor_en_dark_standard_1360x900、78-matrix-connection-form_en_dark_standard_1360x900、79-matrix-connection-form_en_dark_standard_760x820、80-matrix-settings-editor_en_dark_standard_760x820、81-matrix-workbench_en_dark_standard_760x820、82-matrix-workbench_zh-CN_dark_standard_760x820。

## 9. 发现的问题

1) SQL Server datetimeoffset 导出文本比 UTC 早一个偏移量（产品问题）。位置 `src-tauri/src/adapters/sqlserver/exec.rs:180`（`tds_string_cell`）与 :265（`tds_datetime_offset_text`），断言在 `grid_read_live_tests.rs:155`。输入 `CAST('2024-01-02 15:04:05 +02:00' AS datetimeoffset)` 导出为 `2024-01-02T11:04:05+00:00`，而 sqlcmd 直接查服务器（`CONVERT(...,127)`）得到 `2024-01-02T13:04:05Z`，少 2 小时。查询窗口与导出共用同一转换，推测窗口显示同样值，但未做原生确认。未修复。

2) MySQL 全量导出中文乱码（产品或环境问题，根因未确定）。位置 `src-tauri/src/export/tests.rs:805`。导出确实在来源库上重新执行并写出 2 行，但 CSV 中 林夏 / 周衡 变成 æž—å¤ / å‘¨è¡¡。可能原因（均未验证）：应用 MySQL 连接未显式设置客户端字符集（`adapters/mysql/connect.rs` 用 `OptsBuilder::default()`），或导出写盘路径；夹具侧库与列都是 utf8mb4。未修复、未定性。

3) 片段保存 / 删除成功后键盘焦点丢失（产品问题）。位置：设置页片段表单（`app/shell/chrome.rs` 的 `snippet_settings`，命令处理在 `app/shell/model.rs:1265` 起）。观测见第 7 节。未修复。

4) 英文界面下只读徽标挤掉连接名（产品问题）。位置：资源管理器连接行只读徽标（`app/views/connections/mod.rs` 一带）。英文 Read-only 比中文「只读」宽，连接名被省略号截断（70-、81-）；中文 760 宽下名称完整（82-）。功能不受影响。未修复。

5) 环境问题（非产品）：本机 MySQL 卷早于 `mysql-ux-round3.sql`，已把种子应用到运行中的容器；远程连接必须同时有 `tls_mode` 与 `tls_server_name`（`connections/route.rs:62`），自建连接行缺这两列会被拒——这是构造夹具数据的问题。

## 10. 未验证项与限制

- Clippy 的本轮实跑：cargo 复用缓存结果（退出码 0、无告警），未重新检查。
- 实际执行分析的 live 测试：仓库不存在此类 `#[ignore]` 用例。
- MySQL / MariaDB 实际分析（原生）、UPDATE/DELETE 风险确认与取消、只读关系型连接上的拦截文案、预估模式对照：未操作。
- 关闭只读开关后写入恢复、只读拦截的其它落点（网格提交、结构变更、导入、对象编辑器、迁移、Redis、MongoDB）：只有 Rust 测试证据。
- 全量导出的进度、取消、报错不留文件、会话状态依赖、五种格式一致性（原生只做 CSV）：只有 Rust 测试证据。
- JSON / XLSX 建表导入、生产确认、非法表名、取消确认、只读拦截（原生）：只有 Rust 测试证据。
- 片段校验拒绝、补全插入、重启后仍在（原生）：未操作。
- 快捷键重启后仍在、与可重绑命令冲突、破坏文本输入的组合键、无法解析的组合键、菜单与帮助面板同步（原生）：未操作。
- R2 / R3 / R6 在英文、深色、窄屏、其它密度下的表现；640 宽度极限视口；浅色主题下的四套主题；设置页以外的密度扫描：未做。
- Warm Linen / Slate Mist 两张主题截图的逐张目视复核：已截图未复核。
- 旧配置启动只覆盖 SQLite 连接，远程连接需口令提示未在旧配置下验证。
- 截图只含 RillSQL 窗口；自动化输入期间把窗口输入法临时切到 US，结束后已恢复并复验（0x8040804）。
- 验证过程中在用户下载目录产生过一个导出文件（已删除）、在 PostgreSQL 夹具建过一张表（已删除）；`execution_risk_on_real_fixtures` 留下的 `risk_drop_*` 探测表未清理。
- 夹具容器已 `docker compose down`（卷保留）；无 RillSQL 进程残留。

## 11. 结论

门禁：全量测试两次通过（2220 passed / 0 failed / 38 ignored，退出码 0，无崩溃）；Clippy 退出码 0 无告警（缓存回放）；原生构建成功。live 测试：T11 五条中四条通过、一条失败（datetimeoffset）；T4 漂移用例失败（先因夹具缺库，补齐后因导出乱码）；风险 live 测试七个引擎全过；实际执行分析没有 live 用例可跑。原生验证：R1–R6 的核心验收点都在通用夹具上观察到并留有截图；旧配置启动正常，原有设置、连接（默认可写）与默认快捷键不变。发现的四个问题（9.1–9.4）均未修复，其中焦点丢失与英文截断直接对应本轮无重叠、截断或焦点丢失的验收要求。
