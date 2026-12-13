# 集成验证报告：RillSQL 日常查询与改数据短板补齐（T9，第三轮：离屏渲染核验 + 核验入口加固）

验证日期 2026-12-13；仓库 main，基线提交 a4da7ab，本轮在 `src-tauri/src/app/shell/tests.rs` 增加并加固离屏核验入口。
写入范围：`docs/verification/2026-12-11-workbench-gap-closure/` 与 `src-tauri/src/app/shell/tests.rs`。

本报告由执行 Owner 根据 T9 Worker 返回的草稿落盘。
本轮只做离屏渲染核验：真实 Windows 渲染器 + 隐藏窗口（show: false、focus: false），画面由 Window::render_to_image
画进离屏纹理后读回像素；全程没有显示窗口、没有抢焦点、没有移动真实指针、没有调用系统级输入或截屏接口。
窗口内的点击/按键/滚轮只通过 gpui-kit 的 TestWindowExt 向窗口自身派发合成事件（window.dispatch_event），
不触碰系统输入、不改变输入法。状态全部走 crate 内 API（perform、模型字段、plant_*、服务夹具）。

## 1. 环境与隔离

- Windows 11 Pro x86_64，cargo 1.99.1 / rustc 1.99.1；构建产物在 ~/.cargo/target（本机 ~/.cargo/config.toml 指向该目录，即 %CARGO_TARGET_DIR%）。
- 离屏入口：src-tauri/src/app/shell/tests.rs 的 `offscreen_verification_capture`（#[ignore]，普通 cargo test 不运行）。
  环境变量 RILLSQL_T9_OUT（输出目录）、RILLSQL_T9_DATA（隔离数据目录，缺省取 %PUBLIC%\rillsql-t9\data；
  不用系统临时目录是因为临时目录带本机账户名，会被渲染进截图里的路径）、RILLSQL_T9_ONLY（只跑名字含该子串的用例）。
- 隔离数据目录 %PUBLIC%/rillsql-t9/data-run*；夹具是自建 SQLite（demo-uat.sqlite 只读连接、shop-main.sqlite 可写连接，
  customers / orders 两张通用表，orders 500 行合成数据）与 import-orders.csv（3 行）。另存了一条未连接的 PostgreSQL 连接 pg-demo（127.0.0.1:5432/shop）。
  从未打开、复制或渲染用户真实数据目录。
- 截图里的名字只有通用夹具：连接 demo-uat / shop-main / pg-demo，表 customers / orders / orders_new，
  行数据 ada/linus/grace、berlin/oslo/york、order-1…order-500；路径只有 %PUBLIC%/rillsql-t9/…。没有真实环境的连接名、主机、账号、口令、库表列名或行数据。
  本报告文本与截图都不含本机账户名：账户目录一律写作 ~/.cargo/target，隔离目录写作 %PUBLIC%\rillsql-t9\。
- PNG 由用例内自写的编码器写出（固定霍夫曼 + LZ77 的 deflate、CRC32、Adler32，不依赖 image crate），
  写完立即用用例内解码器读回校验（CRC、Adler32、逐像素一致）；另外用 .NET System.Drawing 逐个解码了全部 157 个文件，全部成功。
- 核验入口的强度（本轮加固）：
  * 每个场景的检查失败都会 `return Err` 计入 failures；`offscreen_verification_capture` 在 app.run 返回后
    `assert!(failures.is_empty())`，所以任何场景失败都会让这条命令以非 0 退出（上一轮只打印不断言，永远退出 0）。
  * 由打印改为真实检查的项：片段保存成功后的焦点落点与随后的 Tab、保存取消后的焦点落点、表单开着时切换设置分区后的焦点、
    快捷键恢复默认被拒的原因（必须是 ConflictCommand("quick-open")）、只读连接与可写连接上只读原因非空、
    只读连接的表数据网格与导入来源表必须读到行、只读连接上的 UPDATE 必须出现拒绝说明、
    全量导出必须产出带实际发送语句的任务、导入建表确认三次尝试内必须出现 CREATE TABLE 预览。
  * 维护性：导出任务详情与导入建表确认共用的「滚到底再逐段截图」抽成 `t9_scroll_shots`；
    开头断言一次进程内唯一的片段表与快捷键表都落在 RILLSQL_T9_DATA 目录（别的用例先装表的话，
    settings-keybinding-restore-rejected 末尾的 reset_all 会抹掉别人的覆盖层）。

## 2. 门禁结果（Rust 测试证据）

本轮（T9-A4）改动只涉及 tests.rs 的离屏入口，重跑结果：

| 门禁 | 命令 | 退出码 | 结果 |
| --- | --- | --- | --- |
| 全量测试（本轮最终代码，1 次） | CARGO_BUILD_JOBS=4 cargo test --manifest-path src-tauri/Cargo.toml --locked -- --test-threads 4 | 0 | rillsql_lib 2233 passed / 0 failed / 39 ignored（共 2272 条，115.16s）；main 0 条；rillsql-package 1 passed；doc-tests 0 条；无 0xc0000409 |
| Clippy | CARGO_BUILD_JOBS=4 cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets --locked | 0 | 0 条告警；运行前 touch 了 src-tauri/src/app/shell/tests.rs，是真实重跑（Checking rillsql … 47.80s） |

上一轮（T9-A3，同一产品代码）已跑、本轮未重跑的门禁：

| 门禁 | 命令 | 退出码 | 结果 |
| --- | --- | --- | --- |
| 全量测试第 1 次 / 第 2 次 | 同上 | 0 / 0 | 两次都是 2233 passed / 0 failed / 39 ignored（115.21s / 115.05s），两次都没有 0xc0000409 |
| 原生构建 | CARGO_BUILD_JOBS=4 cargo build --manifest-path src-tauri/Cargo.toml --bin rillsql --locked | 0 | Finished dev profile；产物 ~/.cargo/target/debug/rillsql.exe（tests.rs 只影响测试目标，本轮未重跑） |

39 条 ignored = 原有 38 条 + 本轮新增的离屏入口 1 条。

离屏入口本身的复跑（证明加固后行为不变）：
`RILLSQL_T9_OUT=… RILLSQL_T9_DATA=… cargo test --manifest-path src-tauri/Cargo.toml --locked --lib -- --ignored offscreen_verification_capture --test-threads 1 --nocapture`
退出码 0，日志末行 `T9 DONE shots=108 failures=0`，产出 157 个 PNG。与仓库里已提交的 157 个 v3 文件逐个比对：
122 个逐字节相同；35 个不同，原因全部是渲染内容里的可变文本或指针高亮，没有内容差异（明细见第 8 节）。

## 3. live 测试（Rust 测试证据）

夹具：docker compose -f docker/compose.yaml up -d（退出码 0；postgres / mysql / mariadb / mssql / redis / redis-cluster / mongo 全部 healthy）；
验证后 docker compose -f docker/compose.yaml down（退出码 0，无容器残留）。mssql-init 容器退出码 1（sqlcmd: Cannot open database "rillsql" requested by the login），
与首轮记录一致：卷内种子已完整，live 测试全部通过。

| 测试 | 命令 | 退出码 | 结果 |
| --- | --- | --- | --- |
| T11 SQL Server 导出流式（5 条）adapters::sqlserver::grid_read_live_tests | cargo test --manifest-path src-tauri/Cargo.toml --locked -- --ignored adapters::sqlserver::grid_read_live_tests --test-threads 1 | 0 | 5 passed / 0 failed（含首轮失败的 typed_columns_export_as_text_instead_of_null） |
| T4 export::tests::query_full_export_realigns_the_session_database_after_drift | cargo test --manifest-path src-tauri/Cargo.toml --locked -- --ignored query_full_export_realigns_the_session_database_after_drift --test-threads 1 | 0 | 1 passed / 0 failed |

没有出现 0xc0000409。这两条 live 测试是上一轮（T9-A3）跑的；本轮只改了 tests.rs 的离屏入口，产品代码与这两条用例都没动，本轮未重跑。

## 4. 离屏核验矩阵（全部为「离屏渲染的应用」证据；未查的格写明原因）

列：A en/深色/标准/1360×900；B en/深色/标准/760×820；C en/深色/标准/640×800；D zh/浅色/标准/1360×900；
E zh/浅色/标准/760×820；F en/深色/紧凑/760×820；G en/深色/宽松/760×820；H en/浅色/标准/1360×900。

| 界面（R1–R6） | A | B | C | D | E | F | G | H |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| R1 连接表单只读开关 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R1 只读标识（连接行/页签/状态栏，连接名 demo-uat） | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R1 表数据网格只读徽标 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R1 可写连接上不可编辑结果的同一枚徽标 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R1 写入被拒（只读连接 UPDATE） | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R2 交换面板全量导出确认 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R2 完成的任务详情与实际发送的语句 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R3 导入建表确认（推断列 + CREATE TABLE 预览 + 确认按钮） | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R4 设置页片段列表与多行正文表单 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R5 设置页快捷键列表与改绑表单 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R5 恢复默认被拒并说明占用方 | 截图未拍到拒绝横幅（见 6.3） | 同左 | 同左 | 同左 | 同左 | 同左 | 同左 | 同左 |
| R6 工具栏计划菜单两种模式 | 已查 | 已查 | 未查（菜单没有出现在窗口内，见 5.5） | 已查 | 已查 | 已查 | 已查 | 已查 |
| R6 实际分析计划视图（实际 / 预估并列） | 已查（只验证解析与渲染，见 6.9） | 已查（计划树区域为空，见 5.4） | 已查（侧栏覆盖，见 6.1） | 已查 | 已查（计划树区域为空） | 已查（计划树区域为空） | 已查（计划树区域为空） | 已查 |

专项（只在 A 列，另有说明；这些检查失败都会让命令以非 0 退出）：
- 片段保存成功后的焦点：已查（检查 window.focused 是否等于 snippet_new_focus，再按一次 Tab 检查焦点是否离开该按钮；截图 v3-focus-snippet-save_*）。
- 片段删除确认层的焦点陷阱：已查（连按 4 次 Tab，焦点始终在「取消 / 删除」之间，0 次逃出；截图 v3-focus-snippet-delete-trap_*-open / -after-tab）。
- 表单取消后的焦点：已查（检查焦点是否等于 snippet_new_focus；截图 v3-focus-snippet-form-cancel_*）。
- 表单开着时切换设置分区后键盘是否还可用：已查（切换分区后按 Tab，检查焦点仍在某个控件上；截图 v3-focus-settings-section-switch_*）。
- 四套主题扫描（Studio / Warm Linen / Slate Mist / Forest Pine，en/深色/标准/1360×900）：设置页编辑器分区与查询视图各一张，8 张全部已查。

R1–R6 里没有离屏截图的部分（关闭只读后恢复写入、Redis/MongoDB 拦截、网格提交/结构变更/导入/对象编辑器/迁移的拦截、
导出进度与取消、JSON/XLSX 导入、生产确认、片段校验与补全插入、快捷键重启后仍在等）：只有 Rust 测试证据（上面 2233 条全量测试）。

## 5. 发现的问题（产品，本轮未修，按归属在交付阶段处理）

### 5.1 全量导出的任务详情与面板通知在英文界面下是中文（8 格全部出现）。
  v3-export-task-sent-statement_* 的 -top（面板顶部通知）与 -scroll1/-scroll2（任务卡片）都显示「已导出 500 行。」，同一张卡片上的
  「Statement actually sent: …」标签是英文。位置：src-tauri/src/grid/live.rs:855 与 :857（format!("已导出 {} 行。", …) 硬编码中文），
  同类还有 src-tauri/src/grid/export.rs:155、:277 与 src-tauri/src/export/write.rs:115-116。

### 5.2 导入建表的计划风险提示在英文界面下是中文（8 格全部出现）。
  v3-import-create-table-confirm_*-scroll1/-scroll2 里 CREATE TABLE 预览下方两行是「创建一张新表。同名对象已存在时数据库会报错，不会覆盖已有表或数据。」
  与「没有主键：之后可以新增行，但不能在表格里修改或删除已有行。」。位置：src-tauri/src/ddl/plan.rs:122 与 :127 直接写中文字面量，
  没有走 src-tauri/src/ddl/english.rs:88-96 里已经存在的英文译文。同一文件同根因的还有两处：
  src-tauri/src/ddl/plan.rs:115（「表 {name} 已经存在。不会覆盖已有表或数据。」）与 :118（「至少需要一个字段。」），同样是中文字面量。
  这些字面量在本轮之前就有，但落在本轮交付的 R2/R3 界面上。

### 5.3 查询工具栏的连接 / 库面包屑在英文 760 与 640 下被省略号截断（「demo…」「m…」），中文同宽度完整。
  v3-explorer-tab-status-readonly_*、v3-grid-readonly-marker_*、v3-write-refused_* 的 B/C/F/G 列都出现；资源管理器连接行本身（demo-uat + 定宽锁形徽标）
  在三种宽度下都完整。位置（独立评审已定位）：src-tauri/src/app/views/query/mod.rs:3829-3835 按窄 / 中 / 宽选固定上限，窄屏取
  TARGET_MAX_W_NARROW = 240（常量在同文件 :3774-3777）；src-tauri/src/app/views/query/target.rs:163-165 给按钮 max_w，
  :196-217 对连接名与库名 truncate。英文环境标签「Local」比中文「本地」宽，于是英文溢出而中文不溢出；760 截图里面包屑右侧还有明显空白，
  说明是固定上限偏小而不是真实空间不足。target.rs 与这四个常量本轮都没有改动，属既有缺陷而不是本轮回归。

### 5.4 计划视图在 760 宽（标准 / 紧凑 / 宽松）下计划树与画布区域高度为 0，只剩节点详情面板：
  v3-plan-actual-vs-estimated_*_760x820-canvas.png 与 -list.png 里徽标（Cost 90 / Actual time 12.5 ms / ~1,800 rows / 1,700 actual rows / No obvious issues）
  与模式按钮都在，但节点区域是空的。1360 宽下画布与列表都正常。承载文件本轮都改过（src-tauri/src/app/views/query/mod.rs 本轮 +297、
  src-tauri/src/app/views/query/plan_canvas.rs 本轮 +52），而 src-tauri/src/app/views/query/plan_view.rs 本轮未改，列表视图同样塌陷，
  因此根因更可能在 mod.rs 里结果区的高度或最小高度计算（待修任务定位）。

### 5.5 640 宽下点击工具栏「执行计划」后菜单没有出现在窗口内（v3-plan-menu-two-modes_en_dark_standard_640x800.png），其余七格菜单都正常弹出。
  补充证据：用例用 window.click("query-act-explain") 派发点击，目标元素不存在时会 panic，而本轮 failures=0，说明按钮存在且点击已派发；
  菜单在另外七格是画在主窗口里被 render_to_image 拍到的，所以 640 下更可能是被窗口右缘裁掉或根本没有打开，而不是离屏渲染的假象。
  R6 的模式菜单在 640 窄屏因此不可达；根因未定位。

## 6. 观察与限制（不是产品缺陷，或无法从本轮证据判定）

### 6.1 640 宽下用例显式打开了资源管理器侧栏，侧栏以覆盖层盖住内容区左侧。18 个 640 文件里有 13 个确实被覆盖；
  另外 5 个没有覆盖层：conn-form-readonly-switch、plan-menu-two-modes、settings-snippets、settings-keybindings-rebind、
  settings-keybinding-restore-rejected。应用在窄窗口把侧栏变成覆盖层，关闭侧栏后内容完整；本轮没有另外拍「侧栏关闭」的 640 画面。
### 6.2 计划视图的模式偏好写进界面偏好并跨格共享：v3-plan-actual-vs-estimated_*-canvas.png 在第一格之后显示的是列表视图
  （上一格点过「List」）。文件名里的 canvas 与内容不符的只有这些 -canvas 文件，列表视图本身另有 -list 文件。
### 6.3 「恢复默认被拒」的横幅画在被拒那一行旁边，900 高度下在折叠线以下，截图只拍到设置页顶部（能看到占用方「Quick open table = Alt+Shift+L」）。
  拒绝本身由用例内检查证明：model.keybindings.problem 必须等于 ConflictCommand("quick-open")，否则该场景记为失败、命令以非 0 退出
  （8 格一致，日志 T9 keybinding problem=Some(ConflictCommand("quick-open"))）。
### 6.4 760 紧凑档下片段表单的「保存 / 取消」落在视口底边（页面可滚动，v3-settings-snippets_en_dark_compact_760x820.png）。
### 6.5 640 宽的计划菜单（见 5.5）。
### 6.6 本轮没有覆盖 SQL Server 查询窗口的 datetimeoffset 单元格：离屏夹具只用了 SQLite 与一条未连接的 PostgreSQL 连接，
  没有连 docker 的 SQL Server。转换本身的证据是 5 条 SQL Server live 测试全部通过（含 typed_columns_export_as_text_instead_of_null）。
### 6.7 图像复核方式：157 张全部看过，方式是 40 张 2×2 联系表（1360 宽的图约 49% 缩放、760 约 87%、640 约 100%），另有约 15 张关键图按原尺寸逐张看。
  小字号文字（例如徽标里的具体数字）以联系表为准可能看不全，判定重叠 / 截断 / 裁切 / 错误态以联系表与原尺寸两处一致为准。
### 6.8 截图里的滚动只用于把抽屉滚到任务详情或建表确认；没有用悬停，因此只读徽标的原因文案没有出现在画面里，
  原因文案由用例读出的 menu_facts().readonly_reason 给出（见 7.2）。
### 6.9 R6 行的证据性质：计划视图那一行用的是用例 t9_plan_statement() 植入的一段手写 EXPLAIN (ANALYZE, FORMAT JSON) 结果，
  连接 pg-demo 从未连接，所以该行只验证了计划的解析与渲染（徽标、画布 / 列表、节点详情），没有触达「实际执行分析」的执行路径。
  R6 真实执行路径的证据只有 Rust 单元测试（query/plan.rs、adapters/tests.rs 等离线用例，含在 2233 条全量测试里）；
  仓库里没有实际执行分析的 #[ignore] live 用例，本轮两条 live 测试（SQL Server 导出 5 条、MySQL 漂移 1 条）都不覆盖 R6。

## 7. 对首轮报告的更正

### 7.1 R2 证据：首轮 22- 是桌面自动化在中文界面下截的，面板底部被截断，只拍到「已导出 500 行」，没有「实际发送的语句」那一行；
  同一张图的编辑器文本是 `SELECT * FROM orders<隔离数据目录>\export\orders-full.csv`（导出路径串进了编辑器，是自动化操作痕迹）。
  本轮 v3-export-task-sent-statement_*-scroll1/-scroll2 拍到「Statement actually sent: SELECT id, label FROM orders」（无自动 LIMIT），
  并且用例检查 editor_text 与 sent_sql 都等于用户原文（8 格一致，日志 T9 export finished=true sent=["SELECT id, label FROM orders"] editor="SELECT id, label FROM orders"）。

### 7.2 R1 网格只读徽标：徽标文字是通用的「Read-only / 只读」，具体原因只在悬停提示里。本轮用 menu_facts().readonly_reason 取到两条不同原因并各拍一张：
  只读连接上「This connection is read-only: changes to this table cannot be committed.」（v3-grid-readonly-marker_*），
  可写连接上的聚合结果「This is an aggregate result and one row stands for many, so the grid is read-only.」（v3-grid-readonly-reason-writable_*）。
  首轮 15- 只证明了「徽标存在」，没有区分这两种来源。

### 7.3 首轮 9.2（MySQL 导出中文乱码）是夹具数据问题（种子脚本字符集），产品测试已改为与编码无关；本轮 live 测试通过。

### 7.4 视口尺寸：首轮截图实际是 1348×894（2022×1341 像素）与 748×814（1122×1221 像素）的窗口，不是报告写的 1360×900 / 760×820。
  本轮 v3 是 1360×900（2040×1350）、760×820（1140×1230）、640×800（960×1200），150% DPI。

### 7.5 首轮英文样本处于错误状态：70-matrix-workbench_en_dark_standard_1360x900.png 里是「Could not load the overview」+ demo-pg 的密码框
  （连接没有保存密码），并且连接行显示的是修复前的文字徽标与被截断的连接名「demo…」。它不能作为「R1 只读标识已核验」的证据；
  本轮 v3-explorer-tab-status-readonly_* 在 8 格里用真实只读连接重新核对了连接行 / 页签 / 状态栏三处标识。

## 8. 截图索引

目录：docs/verification/2026-12-11-workbench-gap-closure/screenshots/，共 209 个文件（首轮 52 张 + v3 157 张）。

- 首轮 52 张（00- 至 82-，文件名带 zh-CN/en 与 1360x900 / 760x820）：桌面自动化证据（PowerShell + PrintWindow + 模拟输入），本轮未改动、未复核。
- v2-* 共 92 张：被叫停的桌面自动化尝试留下的文件，未经复核；已移出仓库，保存在 %PUBLIC%/rillsql-t9/v2-shots/，不作为交付证据。
- v3-* 共 157 张：离屏渲染证据（真实 Windows 渲染器 + 隐藏窗口 + render_to_image），本轮全部复核。命名规则
  v3-<场景>_<locale>_<theme>_<density>_<宽>x<高>[-后缀].png。场景：conn-form-readonly-switch、explorer-tab-status-readonly、
  grid-readonly-marker、grid-readonly-reason-writable、write-refused、exchange-full-export-confirm、export-task-sent-statement（-top/-scroll1/-scroll2）、
  import-create-table-confirm（-top/-scroll1/-scroll2）、settings-snippets、settings-keybindings-rebind、settings-keybinding-restore-rejected、
  plan-menu-two-modes、plan-actual-vs-estimated（-canvas/-list）、focus-snippet-save、focus-snippet-delete-trap（-open/-after-tab）、
  focus-snippet-form-cancel、focus-settings-section-switch（这四个只在 en/深色/标准/1360×900）、
  theme-{studio,linen,mist,pine}-{settings-editor,query}（只 en/深色/标准/1360×900）。

加固后复跑的比对：把同一套用例重跑到另一个输出目录，产出同样的 157 个文件名，其中 122 个与仓库里的文件逐字节相同，
35 个不同且都是渲染内容里的可变文本或指针高亮，没有内容差异：
- v3-import-create-table-confirm_* 全部 24 个：抽屉里显示的导入文件路径带数据目录名（复跑用了另一个隔离目录）。
- v3-focus-snippet-save_* 与 v3-focus-snippet-delete-trap_*-open / -after-tab 共 3 个：片段名带随机 uuid。
- v3-exchange-full-export-confirm_* 4 个、v3-export-task-sent-statement_*-top 2 个、v3-plan-menu-two-modes_en_dark_standard_640x800.png、
  v3-plan-actual-vs-estimated_en_dark_standard_1360x900-canvas.png 共 8 个：只有指针悬停 / 选中高亮不同
  （例如结果网格里高亮的是第 1 行还是第 2 行、「导出全部结果」卡片是否处于悬停态），逐像素比对确认其余区域完全一致。
  仓库里保留的是上一轮已复核的那一套文件。

## 9. 结论

- 门禁（本轮最终代码）：全量测试 1 次通过（2233 passed / 0 failed / 39 ignored，退出码 0，无 0xc0000409）；Clippy 退出码 0、0 告警、真实重跑；
  原生构建与两次全量测试是上一轮在同一产品代码上跑的（退出码 0）。
- live 测试（上一轮）：SQL Server 5 条全过（含 datetimeoffset 那条）；MySQL 漂移 1 条通过。
- 离屏核验：R1–R6 的 13 个界面 × 8 个视口/语言/主题/密度格共 104 次场景运行全部产出截图并复核，另加 4 个焦点专项与 8 张主题扫描；
  0 次场景失败（复跑日志 T9 DONE shots=108 failures=0，命令退出码 0）；加固后任何场景失败都会让这条命令以非 0 退出。
- 发现的 5 个问题（5.1–5.5）都在 src-tauri 源码里，本轮未修；其中 5.1、5.2 属于「英文界面残留中文」的验收要求违反，
  5.4 属于窄屏下本轮新增的 R6 元素不可见，5.3 是既有缺陷，5.5 根因未定位。
- 未覆盖：SQL Server 查询窗口的 datetimeoffset 画面、640 宽的计划菜单、R5 拒绝横幅的画面位置、R6 真实执行分析的 live 路径。
