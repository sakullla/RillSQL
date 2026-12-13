//! SQL Server 导出的真实夹具验收（T11）：逐行流式、流中途出错不吞、类型转换与列数不一致。
//!
//! 默认 #[ignore]：需要 `docker compose -f docker/compose.yaml up -d mssql mssql-init`
//! （docker/init/mssql-seed.sql 建 rillsql 库）。
//! 端口 RILLSQL_LIVE_MSSQL_PORT（默认 1433），口令 RILLSQL_LIVE_MSSQL_PASSWORD
//! （默认取 docker/compose.yaml 里的夹具口令）。连接方式与 adapters/sqlserver/connect.rs
//! 的 TlsMode::Require 分支一致：官方镜像用自签名证书，全程加密但不核对证书。

use std::sync::Arc;

use tokio_util::compat::TokioAsyncReadCompatExt;

use crate::adapters::grid::ExportSink;
use crate::grid::Cell;

use super::grid_read::{self, TdsHandle};

/// 直接拨一条 TDS 连接并包成业务句柄（`stream` 的第一个参数）。
async fn handle() -> TdsHandle {
    let port = std::env::var("RILLSQL_LIVE_MSSQL_PORT").ok().and_then(|port| port.parse::<u16>().ok()).unwrap_or(1433);
    let password = std::env::var("RILLSQL_LIVE_MSSQL_PASSWORD").unwrap_or_else(|_| "Rillsql-Passw0rd!".to_owned());
    let mut config = tiberius::Config::new();
    config.host("127.0.0.1");
    config.port(port);
    config.database("rillsql");
    config.application_name("RillSQL live");
    config.authentication(tiberius::AuthMethod::sql_server("sa", password));
    config.encryption(tiberius::EncryptionLevel::Required);
    config.trust_cert();
    let tcp = tokio::net::TcpStream::connect(config.get_addr()).await.expect("连不上 SQL Server 夹具");
    tcp.set_nodelay(true).expect("set_nodelay");
    let client = tiberius::Client::connect(config, tcp.compat()).await.expect("TDS 登录失败");
    Arc::new(tokio::sync::Mutex::new(client))
}

/// 记录导出过程的接收方：事件顺序、行、失败原因与是否 finish。
#[derive(Default)]
struct RecordingSink {
    names: Vec<String>,
    rows: Vec<Vec<Cell>>,
    events: Vec<&'static str>,
    failure: Option<String>,
    finished: bool,
    /// 写满这么多行后由 `proceed()` 停下（模拟取消）。
    stop_after: Option<usize>,
    /// 写行时探测业务句柄锁：导出还在流上时锁必须被持有。
    probe: Option<TdsHandle>,
    /// 写行时锁居然是空闲的次数（先收满再写的话会 > 0）。
    lock_free_during_row: usize,
}

impl ExportSink for RecordingSink {
    fn start(&mut self, names: &[String]) -> bool {
        self.events.push("start");
        self.names = names.to_vec();
        true
    }

    fn proceed(&mut self) -> bool {
        self.events.push("proceed");
        !matches!(self.stop_after, Some(limit) if self.rows.len() >= limit)
    }

    fn row(&mut self, cells: &[Cell]) -> bool {
        self.events.push("row");
        if let Some(handle) = self.probe.as_ref() {
            if handle.try_lock().is_ok() {
                self.lock_free_during_row += 1;
            }
        }
        self.rows.push(cells.to_vec());
        true
    }

    fn fail(&mut self, message: &str) {
        self.events.push("fail");
        self.failure = Some(message.to_owned());
    }

    fn finish(&mut self) {
        self.events.push("finish");
        self.finished = true;
    }
}

fn text(cell: Option<&Cell>) -> &str {
    match cell {
        Some(Cell::Text(text)) => text.as_str(),
        _ => "",
    }
}

const MANY_ROWS: &str = "SELECT TOP (2000) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n FROM sys.all_objects a CROSS JOIN sys.all_objects b";

/// 逐行流式：每一行都在结果流还开着、业务句柄锁还持有的时候写出去，
/// 而不是先把全部行收进内存再写（那样写行时锁已经放开）。
#[tokio::test]
#[ignore = "需要 docker/compose.yaml 的 SQL Server（1433）与 rillsql 夹具"]
async fn export_writes_each_row_while_the_stream_is_still_open() {
    let handle = handle().await;
    let mut sink = RecordingSink { probe: Some(Arc::clone(&handle)), ..RecordingSink::default() };
    grid_read::stream(&handle, MANY_ROWS, None, &mut sink).await;
    assert!(sink.failure.is_none(), "{:?}", sink.failure);
    assert!(sink.finished, "读完要 finish");
    assert_eq!(sink.rows.len(), 2000, "2000 行全部写出");
    assert_eq!(sink.lock_free_during_row, 0, "写行时业务句柄锁必须仍被持有（不是先收满再写）");
    assert_eq!(sink.names, vec!["n".to_owned()]);
    assert_eq!(sink.events.first(), Some(&"start"), "先建文件写表头：{:?}", &sink.events[..4.min(sink.events.len())]);
    assert_eq!(sink.events.last(), Some(&"finish"));
    assert_eq!(sink.events.iter().filter(|event| **event == "row").count(), 2000);
    assert_eq!(text(sink.rows.first().and_then(|row| row.first())), "1", "按到达顺序写出");
    assert_eq!(text(sink.rows.last().and_then(|row| row.first())), "2000");
}

/// 流中途出错按失败处理：tiberius 把服务器错误记到流末尾才报出来，
/// 旧写法（`while let Ok(Some(item))`）会把它吞掉并 finish，把不完整的文件改名成最终文件。
#[tokio::test]
#[ignore = "需要 docker/compose.yaml 的 SQL Server（1433）与 rillsql 夹具"]
async fn mid_stream_error_fails_the_export_instead_of_finishing() {
    let handle = handle().await;
    let mut sink = RecordingSink::default();
    // 第一条语句正常出行，第二条在执行期报「除以零」：错误排在第一批行之后。
    grid_read::stream(&handle, "SELECT 1 AS a; SELECT 1 / 0 AS b;", None, &mut sink).await;
    let message = sink.failure.clone().expect("流中途出错必须按失败处理");
    assert!(!sink.finished, "出错时不能 finish（否则会产生看似完整的文件）：{message}");
    assert!(!message.trim().is_empty());
}

/// 类型转换：decimal/numeric、uniqueidentifier、xml、date/time/datetime/datetimeoffset
/// 导出成与查询窗口一致的文本，不再落 NULL；NULL 仍是 NULL。
#[tokio::test]
#[ignore = "需要 docker/compose.yaml 的 SQL Server（1433）与 rillsql 夹具"]
async fn typed_columns_export_as_text_instead_of_null() {
    let handle = handle().await;
    let sql = "SELECT CAST(128.50 AS decimal(10, 2)) AS amount, \
               CAST('0f8fad5b-d9cb-469f-a165-70867728950e' AS uniqueidentifier) AS id, \
               CAST(N'<root><a>1</a></root>' AS xml) AS doc, \
               CAST('2024-01-02' AS date) AS d, \
               CAST('15:04:05' AS time) AS t, \
               CAST('2024-01-02 15:04:05' AS datetime2) AS dt, \
               CAST('2024-01-02 15:04:05 +02:00' AS datetimeoffset) AS dto, \
               CAST('2024-01-02 15:04:05 +00:00' AS datetimeoffset) AS dto_zero, \
               CAST('2024-01-02 15:04:05 -05:00' AS datetimeoffset) AS dto_minus, \
               CAST(NULL AS decimal(10, 2)) AS missing";
    let mut sink = RecordingSink::default();
    grid_read::stream(&handle, sql, None, &mut sink).await;
    assert!(sink.failure.is_none(), "{:?}", sink.failure);
    assert!(sink.finished);
    let row = sink.rows.first().expect("至少一行");
    assert_eq!(row.len(), 10, "{row:?}");
    assert!(text(row.first()).contains("128.50"), "decimal 不能落 NULL：{row:?}");
    assert_eq!(text(row.get(1)), "0f8fad5b-d9cb-469f-a165-70867728950e", "uniqueidentifier：{row:?}");
    assert!(text(row.get(2)).contains("<a>1</a>"), "xml：{row:?}");
    assert_eq!(text(row.get(3)), "2024-01-02", "date：{row:?}");
    assert!(text(row.get(4)).starts_with("15:04:05"), "time：{row:?}");
    assert!(text(row.get(5)).starts_with("2024-01-02 15:04:05"), "datetime2：{row:?}");
    // datetimeoffset 落真实瞬间（UTC 文本），与服务器 CONVERT(..., 127) 一致：
    // +02:00 → 13:04:05Z，零偏移 → 15:04:05Z，-05:00 → 20:04:05Z。
    assert_eq!(text(row.get(6)), "2024-01-02T13:04:05+00:00", "datetimeoffset +02:00：{row:?}");
    assert_eq!(text(row.get(7)), "2024-01-02T15:04:05+00:00", "datetimeoffset 零偏移：{row:?}");
    assert_eq!(text(row.get(8)), "2024-01-02T20:04:05+00:00", "datetimeoffset -05:00：{row:?}");
    assert_eq!(row.get(9), Some(&Cell::Null), "NULL 仍导出为 NULL：{row:?}");
}

/// 取消：只停本地写入并丢流，不 finish；连接仍可继续用（残留数据由下一条语句前的 flush_stream 排空）。
#[tokio::test]
#[ignore = "需要 docker/compose.yaml 的 SQL Server（1433）与 rillsql 夹具"]
async fn cancel_stops_writing_and_leaves_the_connection_usable() {
    let handle = handle().await;
    let mut sink = RecordingSink { stop_after: Some(5), probe: Some(Arc::clone(&handle)), ..RecordingSink::default() };
    grid_read::stream(&handle, MANY_ROWS, None, &mut sink).await;
    assert!(!sink.finished, "取消后不能 finish");
    assert!(sink.failure.is_none(), "取消不是失败：{:?}", sink.failure);
    assert_eq!(sink.rows.len(), 5, "停在第 5 行");
    assert_eq!(sink.lock_free_during_row, 0);
    let (names, rows) = grid_read::sqlserver_rows(&handle, "SELECT 1 AS one").await.expect("取消后连接仍可用");
    assert_eq!(names, vec!["one".to_owned()]);
    assert_eq!(rows.len(), 1);
}

/// 列下标越界防护：列名数与实际列数不一致时给出明确错误，不崩溃，也不写出表头与数据对不上的文件。
#[tokio::test]
#[ignore = "需要 docker/compose.yaml 的 SQL Server（1433）与 rillsql 夹具"]
async fn column_count_mismatch_fails_with_a_clear_message() {
    let handle = handle().await;
    let mut sink = RecordingSink::default();
    grid_read::stream(&handle, "SELECT 1 AS a", Some(vec!["a".to_owned(), "b".to_owned()]), &mut sink).await;
    assert!(!sink.finished, "列数不一致不能当成功");
    let message = sink.failure.expect("列数不一致要报失败");
    // 这条原因现在经 i18n 产出（中英双语）：按当前界面语言取同一条文案比对，不写死某一种语言。
    let expected = crate::i18n::fill(&crate::i18n::text(crate::i18n::interface_locale(), "export.sink.columnCountMismatch"), &[("actual", "1"), ("width", "2")]);
    assert_eq!(message, expected);
    assert!(sink.rows.is_empty(), "对不上的行不写出去");
}
