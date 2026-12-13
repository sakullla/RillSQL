# 集成验证报告：RillSQL 日常查询与改数据短板补齐（T9，第三轮收口：最终 HEAD 上的离屏渲染核验）

验证日期 2026-12-13；仓库 main，HEAD 595d2e8（基线 6a5426c）。本轮写入范围：`docs/verification/2026-12-11-workbench-gap-closure/` 与
`src-tauri/src/app/shell/tests.rs`。本报告由执行 Owner 根据 T9 Worker 返回的草稿落盘。

本轮只做离屏渲染核验：真实 Windows 渲染器 + 隐藏窗口（show: false、focus: false），画面由 Window::render_to_image
画进离屏纹理后读回像素；全程没有显示窗口、没有抢焦点、没有移动真实指针、没有调用系统级输入或截屏接口。
窗口内的点击/按键/滚轮只通过 gpui-kit 的 TestWindowExt 向窗口自身派发合成事件（window.dispatch_event），不触碰系统输入、不改变输入法。

## 1. 历史隐私核验（只读，交付阻断项）

命令与结果：

- `git grep -n -F <本机账户名> HEAD`：命中 9 个文件，全部在 `docs/verification/2026-11-21-*`（execution-risk-live.md、objects-live.md、table-live.md、
  2026-11-21-transaction.md、clippy.txt、fmt.txt、live.txt、native-build.txt、tests.txt）。这 9 个文件在基线 6a5426c 里同样命中（9 个），
  即它们在本轮之前就已在 origin/main，本轮没有改动，不在本轮范围。
- 对 `6a5426c..HEAD` 的全部 46 个提交逐个执行 `git grep -l -F -e <账户名> -e "C:\Users" -e "C:/Users" <commit>`：
  本轮报告路径 `docs/verification/2026-12-11-workbench-gap-closure/` 下**没有任何提交**命中账户名；命中的只有
  `C:/Users/Public/rillsql-t9/…`（公共目录，不是账户目录）。也就是说本轮没有任何内容把账户名带进历史。
- 被替换的两个提交：`29fd2c3` 与 `093f2a9` 分别与 `ad3193e`、`3137878` 处于同一条父链位置（29fd2c3 的父提交是 a4da7ab，
  093f2a9 的父提交是 29fd2c3；被替换的 ad3193e 父提交同为 a4da7ab，3137878 的父提交是 ad3193e），提交说明逐字相同。
  `git diff ad3193e 29fd2c3 --stat` = 只有 report.md 的 3 行（正是两处账户路径与那句自证）；`git diff 3137878 093f2a9` 为空（两棵树完全相同）。
- `git grep -n -F -e ad3193e -e 3137878 HEAD` 与对 093f2a9 之后各提交的同样检索：没有任何文件引用旧提交号（工作流目录不在仓库里）。
- **仍然存在、需要 Owner 处理的一点**：`git for-each-ref --contains=ad3193e` 显示本地分支 `refs/heads/backup/pre-rewrite-20261213`
  仍指向 3137878（其父提交就是带账户路径的 ad3193e）。它不在 main 上，origin/main 仍在基线 6a5426c，因此**尚未推送**；
  但只要这个分支被推送，账户路径就会进入远端。删除分支属于改写引用，不在 Worker 的写入范围，本轮未动。

结论：本轮历史里没有账户名残留；唯一残留是本地备份分支与基线里那 9 个既有文件。

## 2. 环境与隔离

- Windows 11 Pro x86_64，cargo 1.99.1 / rustc 1.99.1；构建产物在 ~/.cargo/target（本机 ~/.cargo/config.toml 指向该目录）。
- 离屏入口：src-tauri/src/app/shell/tests.rs 的 `offscreen_verification_capture`（#[ignore]，普通 cargo test 不运行）。
  环境变量 RILLSQL_T9_OUT（输出目录）、RILLSQL_T9_DATA（隔离数据目录，缺省取 %PUBLIC%\rillsql-t9\data；
  %PUBLIC% 不存在时直接 panic，不退到当前目录，因为当前目录路径会被渲染进截图）、RILLSQL_T9_ONLY（只跑名字含该子串的用例）。
- 隔离数据目录 %PUBLIC%/rillsql-t9/data-a5；夹具是自建 SQLite（demo-uat.sqlite 只读连接、shop-main.sqlite 可写连接，
  customers / orders 两张通用表，orders 500 行合成数据）与 import-orders.csv（3 行）。另存了一条未连接的 PostgreSQL 连接 pg-demo（127.0.0.1:5432/shop）。
  从未打开、复制或渲染用户真实数据目录。
- 截图里的名字只有通用夹具：连接 demo-uat / shop-main / pg-demo，表 customers / orders / orders_new，行数据 ada/linus/grace、
  berlin/oslo/york、order-1…order-500；路径只有 %PUBLIC%/rillsql-t9/…。报告文本与截图都不含本机账户名。
- PNG 由用例内自写的编码器写出（固定霍夫曼 + LZ77 的 deflate、CRC32、Adler32，不依赖 image crate），写完立即用用例内解码器读回校验
  （CRC、Adler32、逐像素一致）；另外用 .NET System.Drawing 逐个解码了全部 166 个文件，全部成功。
- 本轮对核验入口的加固（tests.rs）：
  * 除 `failures.is_empty()` 之外，不带 RILLSQL_T9_ONLY 时还核对场景运行次数（108）与写出的 PNG 数量（166），中途提前退出不能靠「零失败」通过。
  * `write-refused` 场景在拒绝之后重新读一遍只读连接的库文件，比对 customers 的行数与每一行的值，服务器侧被改动即失败。
  * `focus-settings-section-switch` 改成真正的检查：焦点不能挂在已不显示的片段表单输入框上，且按 Tab 必须移动到别的控件。
  * `settings-keybinding-restore-rejected` 按 T7 的新行为改成 `settings-keybinding-restore-revokes`：恢复默认必须成功、
    被撤销的必须是 quick-open、两条命令都要回到自己的出厂组合键，并且设置页必须画出被撤销清单（`settings-keybinding-revoked`）。
  * 滚动截图抽成 `t9_wheel` + `t9_scroll_shots` 两个助手，导出任务详情与导入建表确认共用；开头仍断言进程内唯一的片段表与快捷键表落在隔离数据目录。

## 3. 门禁结果（Rust 测试证据，最终工作树）

| 门禁 | 命令 | 退出码 | 结果 |
| --- | --- | --- | --- |
| 全量测试第 1 次 | CARGO_BUILD_JOBS=4 cargo test --manifest-path src-tauri/Cargo.toml --locked -- --test-threads 4 | 0 | rillsql_lib 2248 passed / 0 failed / 40 ignored（共 2288 条，114.76s）；main 0 条；rillsql-package 1 passed；doc-tests 0 条；无 0xc0000409 |
| 全量测试第 2 次 | 同上 | 0 | 2248 passed / 0 failed / 40 ignored（115.55s）；无 0xc0000409 |
| Clippy | CARGO_BUILD_JOBS=4 cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets --locked | 0 | 0 条告警；运行前 touch 了 src-tauri/src/app/shell/tests.rs，是真实重跑 |
| 原生构建 | CARGO_BUILD_JOBS=4 cargo build --manifest-path src-tauri/Cargo.toml --bin rillsql --locked | 0 | Finished dev profile；产物 ~/.cargo/target/debug/rillsql.exe（同一最终工作树上先跑了一次真实链接 1m34s，夹在两次全量测试之后的那次复核 1.29s） |

离屏入口本身（最终工作树）：
`RILLSQL_T9_OUT=<仓库 screenshots 目录> RILLSQL_T9_DATA=%PUBLIC%/rillsql-t9/data-a5c cargo test --manifest-path src-tauri/Cargo.toml --locked --lib -- --ignored offscreen_verification_capture --test-threads 1 --nocapture`
退出码 0（473.01s），日志 `T9 COUNT scenarios=108 files=166`、`T9 DONE shots=108 failures=0`，产出 166 个 PNG 并覆盖仓库里同名的 v3 文件。
这次运行是在最终工作树上做的：之后只改过一行字面量（去掉一个两支相同的 `if`），并重跑了上面整条门禁链与这次离屏入口。

## 4. live 测试（Rust 测试证据）

夹具：`docker compose -f docker/compose.yaml up -d`（退出码 0；postgres / mysql / mariadb / mssql / redis / redis-cluster / mongo 全部 healthy），
验证后 `docker compose -f docker/compose.yaml down`（退出码 0，无容器残留）。mssql-init 容器退出码 1（sqlcmd: Cannot open database "rillsql" requested by the login），
与前两轮记录一致：卷内种子已完整，live 测试全部通过。

| 测试 | 命令 | 退出码 | 结果 |
| --- | --- | --- | --- |
| T11 SQL Server 导出流式（5 条）adapters::sqlserver::grid_read_live_tests | cargo test --manifest-path src-tauri/Cargo.toml --locked -- --ignored adapters::sqlserver::grid_read_live_tests --test-threads 1 | 0 | 5 passed / 0 failed（含首轮失败的 typed_columns_export_as_text_instead_of_null） |
| T4 export::tests::query_full_export_realigns_the_session_database_after_drift | cargo test --manifest-path src-tauri/Cargo.toml --locked -- --ignored query_full_export_realigns_the_session_database_after_drift --test-threads 1 | 0 | 1 passed / 0 failed |
| T4 新增 postgres_query_full_export_reads_raw_column_types | cargo test --manifest-path src-tauri/Cargo.toml --locked -- --ignored postgres_query_full_export_reads_raw_column_types --test-threads 1 | 0 | 1 passed / 0 failed |

没有出现 0xc0000409。

## 5. 离屏核验矩阵（全部为「离屏渲染的应用」证据；未查或未达的格写明原因）

列：A en/深色/标准/1360×900；B en/深色/标准/760×820；C en/深色/标准/640×800；D zh/浅色/标准/1360×900；
E zh/浅色/标准/760×820；F en/深色/紧凑/760×820；G en/深色/宽松/760×820；H en/浅色/标准/1360×900。

| 界面（R1–R6） | A | B | C | D | E | F | G | H |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| R1 连接表单只读开关 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R1 只读标识（连接行/页签/状态栏，连接名 demo-uat） | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R1 表数据网格只读徽标 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R1 可写连接上不可编辑结果的同一枚徽标 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R1 写入被拒（只读连接 UPDATE，且拒绝后重读服务器数据未变） | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R2 交换面板全量导出确认 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R2 完成的任务详情与实际发送的语句 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R3 导入建表确认（推断列 + CREATE TABLE 预览 + 确认按钮） | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R4 设置页片段列表与多行正文表单 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R5 设置页快捷键列表与改绑表单 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R5 单项恢复默认成功并列出被撤销的改绑 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R6 工具栏计划菜单两种模式 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 | 已查 |
| R6 实际分析计划视图（实际 / 预估并列） | 已查（只验证解析与渲染，见 8.6） | 已查 | 已查（列表视图不可达，见 8.2） | 已查 | 已查 | 已查 | 已查 | 已查 |

专项（只在 A 列）：片段保存成功后的焦点与随后的 Tab、删除确认层连按 4 次 Tab 的焦点陷阱、表单取消后的焦点、
表单开着时切换设置分区后的焦点（切换后焦点在可见控件上且 Tab 会移动）、四套主题扫描（Studio / Warm Linen / Slate Mist / Forest Pine，
设置页编辑器分区与查询视图各一张，共 8 张）。这些检查失败都会让命令以非 0 退出。

R1–R6 里没有离屏截图的部分（关闭只读后恢复写入、Redis/MongoDB 拦截、网格提交/结构变更/导入/对象编辑器/迁移的拦截、导出进度与取消、
JSON/XLSX 导入、生产确认、片段校验与补全插入、快捷键重启后仍在等）：只有 Rust 测试证据（上面 2248 条全量测试）。

## 6. 本轮修复对先前问题的验证

| 先前报告的问题 | 现在的状态 | 证据（v3 文件） |
| --- | --- | --- |
| 5.1 英文界面下全量导出的任务详情与面板通知是中文（grid/live.rs:855、:857 等） | 已修 | v3-export-task-sent-statement_* 全部 8 格：面板通知与任务卡第二行是「Exported 500 rows.」，中文格是「已导出 500 行。」 |
| 5.2 英文界面下导入建表的计划风险提示是中文（ddl/plan.rs:115、:118、:122、:127） | 已修 | v3-import-create-table-confirm_*-scroll1/-scroll2：英文格是「Creates a new table. …」「No primary key: …」，中文格仍是中文 |
| 5.3 英文 760/640 下查询工具栏的连接/库面包屑被截断（query/mod.rs:3774-3777、:3829-3835；target.rs:163-165、:196-217） | **未修**，仍然存在 | v3-explorer-tab-status-readonly_*_760x820 / _640x800：工具栏是「demo…」「m…」，1360 完整 |
| 5.4 760 宽下计划树与画布区域高度为 0 | 已修 | v3-plan-actual-vs-estimated_*_760x820-canvas.png 与 -list.png：三档密度都画出节点（画布有 Hash Join 节点，列表有两条节点行） |
| 5.5 640 宽下点击「执行计划」后菜单不在窗口内 | 已修 | v3-plan-menu-two-modes_en_dark_standard_640x800.png：两项菜单在窗口内，覆盖式侧栏开着 |
| 评审：R5 单项恢复默认被拒与需求「恢复默认随时可用」冲突 | 已改为「恢复成功并级联撤销占用方、界面列出被撤销的命令」 | v3-settings-keybinding-restore-revokes_*-notice.png：「Defaults restored. To keep two commands from sharing one shortcut, these custom shortcuts were undone and are back to their defaults: Quick open table」；用例内检查 problem=None、revoked=["quick-open"]、reveal-active-tab=Alt+Shift+L、quick-open=Mod+P |

## 7. 截图索引

目录：docs/verification/2026-12-11-workbench-gap-closure/screenshots/，本轮共 52 张首轮文件 + 166 张 v3 文件。

- 首轮 52 张（00- 至 82-）：桌面自动化证据，本轮未改动、未复核。
- v2-* 共 92 张：被叫停的桌面自动化尝试留下的文件，已移出仓库（%PUBLIC%/rillsql-t9/v2-shots/），不作为交付证据。
- v3-* 共 166 张：离屏渲染证据（真实 Windows 渲染器 + 隐藏窗口 + render_to_image）。命名 v3-<场景>_<locale>_<theme>_<density>_<宽>x<高>[-后缀].png。
  场景：conn-form-readonly-switch、explorer-tab-status-readonly、grid-readonly-marker、grid-readonly-reason-writable、write-refused、
  exchange-full-export-confirm、export-task-sent-statement（-top/-scroll1/-scroll2）、import-create-table-confirm（-top/-scroll1/-scroll2）、
  settings-snippets、settings-keybindings-rebind、settings-keybinding-restore-revokes（-top/-notice）、plan-menu-two-modes、
  plan-actual-vs-estimated（-list/-canvas，先列表后画布）、focus-snippet-save、focus-snippet-delete-trap（-open/-after-tab）、
  focus-snippet-form-cancel、focus-settings-section-switch（与 -workspace）、theme-{studio,linen,mist,pine}-{settings-editor,query}。
- 本轮相对上一轮的文件变化：settings-keybinding-restore-rejected_*（8 个）已删除，替换为 settings-keybinding-restore-revokes_*（16 个）；
  focus-settings-section-switch 多了 -workspace 一张。其余场景文件名不变，内容按最终代码重新渲染。
- **落盘提醒**：`docs/verification/*` 在 .gitignore 第 12 行，所以工作树里这批文件的状态是：82 个已跟踪文件被改写（M）、8 个已跟踪的
  restore-rejected 文件被删除（D）、17 个新文件（16 个 restore-revokes 与 1 个 focus-settings-section-switch-workspace）**被忽略、未跟踪**。
  提交时需要 `git add -f` 这 17 个新文件，否则它们不会进交付。

## 8. 仍然存在的限制与未关闭项（含评审提出但未阻断的）

8.1 **查询工具栏面包屑在英文 760/640 仍被截断**（5.3）。位置：app/views/query/mod.rs:3774-3777（TARGET_MAX_W_NARROW = 240）与 :3829-3835，
app/views/query/target.rs:163-165 与 :196-217；target.rs 与这四个常量本轮未改动，属既有缺陷。资源管理器连接行本身（demo-uat + 定宽锁形徽标）
在三种宽度下都完整，只读标识（页签、状态栏）也完整。

8.2 **640 宽下计划视图的「画布 / 列表 / 原始」切换按钮被覆盖式侧栏盖住**：v3-plan-actual-vs-estimated_en_dark_standard_640x800-list.png
实际拍到的仍是画布（用例的点击落在遮罩上，视图没有切过去）。侧栏是用例显式打开的；关闭侧栏后按钮可达，本轮没有另拍「侧栏关闭」的 640 画面。

8.3 **760 宽下画布右上角的浮动「Fit / 100% / − / +」控件与 Hash Join 节点胶囊有重叠**（三档密度都出现），节点文字仍可读。

8.4 **节点胶囊上的循环次数文案是「1 loops」**（src-tauri/src/app/views/query/plan_canvas.rs 的节点卡文案），单数没有单独处理。

8.5 **导入文件的解析错误没有英文**（评审提出，本轮没有触发该路径，未复核）。

8.6 **R6 的真实执行路径仍缺端到端证据**：离屏用例的计划视图那一行用的是 t9_plan_statement() 植入的手写 EXPLAIN (ANALYZE, FORMAT JSON) 结果，
连接 pg-demo 从未连接，只验证了计划的解析与渲染。仓库里没有实际执行分析的 #[ignore] live 用例；本轮三条 live 测试（SQL Server 导出 5 条、
MySQL 漂移、PostgreSQL 按列类型解码）都不覆盖 R6。首轮桌面自动化在真实 PostgreSQL 夹具上拍的 63-/64- 仍是 R6 唯一的真实服务器证据，本轮未复核。

8.7 **表单开着时离开设置页，键盘焦点落在界外**：用例内观察（不作为失败条件）显示，切到另一个设置分区后焦点在可见控件上且 Tab 会移动，
但再执行 `activity-workspace` 离开设置页后 `window.focused(cx)` 为空、按 Tab 也不恢复（v3-focus-settings-section-switch_*-workspace.png）。

8.8 **恢复默认的级联语义**：单项恢复默认会撤销占用同一组合键的改绑并逐层继续；这满足「恢复默认随时可用」，但会改动别的命令的改绑，
界面上以清单说明。需求 R5 的失败边界没有写这种级联，交付时需要 Owner 确认这一语义可接受。

8.9 **备份触发器比计划文本宽**（评审提出，本轮的画面里没有出现该元素，未复核）。

8.10 **全量测试偶发崩溃（0xc0000409）的根因未确定**；本轮两次全量测试与离屏入口都没有复现。

8.11 **图像复核范围**：本轮重新打开并逐张看过的联系表是 sheet-000/002/004/006/008/010/012/018/021/023/024/025/027/028/029（共 15 张表、60 张图），
覆盖了本轮所有行为变化的场景（导出任务、导入建表、恢复默认、计划视图与计划菜单、焦点专项）以及连接表单、交换面板确认、只读标识这几类。
其余 106 张（未变化的场景在其它格）本轮没有重新打开；它们在上一轮已逐张看过，本轮只是按最终代码重新渲染。

8.12 截图里的滚动只用于把抽屉滚到任务详情或建表确认；没有用悬停，因此只读徽标的原因文案没有出现在画面里，
原因文案由用例读出的 menu_facts().readonly_reason 给出（只读连接：This connection is read-only: changes to this table cannot be committed.；
可写连接上的聚合结果：This is an aggregate result and one row stands for many, so the grid is read-only.）。

## 9. 对前两轮报告的更正（仍然有效）

9.1 R2 证据：首轮 22- 是桌面自动化在中文界面下截的，面板底部被截断，只拍到「已导出 500 行」，没有「实际发送的语句」那一行；
同一张图的编辑器文本被导出路径污染。本轮 v3-export-task-sent-statement_*-scroll1/-scroll2 拍到「Statement actually sent: SELECT id, label FROM orders」
（无自动 LIMIT），用例检查 editor_text 与 sent_sql 都等于用户原文。

9.2 R1 网格只读徽标：徽标文字是通用的「Read-only / 只读」，具体原因只在悬停提示里；本轮用两条不同原因各拍一张（见 8.12）。
首轮 15- 只证明了「徽标存在」。

9.3 首轮 9.2（MySQL 导出中文乱码）是夹具数据问题，产品测试已改为与编码无关；本轮 live 测试通过。

9.4 视口尺寸：首轮截图实际是 1348×894（2022×1341 像素）与 748×814（1122×1221 像素）的窗口，不是报告写的 1360×900 / 760×820。
本轮 v3 是 1360×900（2040×1350）、760×820（1140×1230）、640×800（960×1200），150% DPI。

9.5 首轮英文样本处于错误状态：70-matrix-workbench_en_dark_standard_1360x900.png 是「Could not load the overview」+ demo-pg 的密码框，
连接行显示的是修复前的文字徽标与被截断的连接名「demo…」，不能作为「R1 只读标识已核验」的证据。

## 10. 本轮发现的产品问题（未修）

- 查询工具栏面包屑在英文 760/640 的截断（8.1），位置 app/views/query/mod.rs:3774-3777、:3829-3835 与 app/views/query/target.rs:163-165、:196-217。
- 640 宽下计划视图的视图切换按钮被覆盖式侧栏盖住（8.2）。
- 760 宽下画布浮动缩放控件与节点胶囊重叠（8.3）。
- 节点胶囊的「1 loops」单数文案（8.4），位置 app/views/query/plan_canvas.rs。
- 离开设置页时键盘焦点落在界外（8.7）。

## 11. 结论

- 历史：本轮 46 个提交里没有任何账户名或账户目录路径；唯一残留是本地备份分支 refs/heads/backup/pre-rewrite-20261213（未推送）与基线里 9 个既有文件。
- 门禁：全量测试两次通过（2248 passed / 0 failed / 40 ignored，退出码 0，无 0xc0000409）；Clippy 退出码 0、0 告警、真实重跑；原生构建退出码 0。
- live：SQL Server 5 条、MySQL 漂移 1 条、PostgreSQL 按列类型解码 1 条全部通过。
- 离屏核验：13 个界面 × 8 格 = 104 次场景运行 + 4 个焦点专项 + 8 张主题扫描，166 张 PNG，0 次场景失败，命令退出码 0；
  先前的 5.1、5.2、5.4、5.5 与 R5 恢复默认语义都已在画面上确认修好，5.3 仍在。
- 未关闭：8.1–8.12，其中 8.1、8.2、8.3、8.4、8.7 是本轮画面上仍能看到的缺陷，8.6 是证据缺口，其余是未复核或未触发的项。
