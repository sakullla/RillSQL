use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::exec::{self, classify_failure, run_batch, StatementDriver, StatementStop, StatementValue};
use super::history::{self, HistoryDraft, HistoryEntry};
use super::split::{self, Piece};

struct Scripted {
    steps: Mutex<Vec<Result<StatementValue, StatementStop>>>,
    calls: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl StatementDriver for Scripted {
    async fn run(&self, sql: &str, _limit: usize, _cancel: &Arc<AtomicBool>) -> exec::DriverReport {
        self.calls.lock().expect("calls").push(sql.to_owned());
        exec::DriverReport::unchanged(sql, self.steps.lock().expect("steps").remove(0))
    }
}

fn piece(sql: &str) -> Piece {
    Piece {
        text: sql.to_owned(),
        start: 0,
        end: sql.len(),
    }
}

fn ok_count() -> StatementValue {
    StatementValue {
        columns: Vec::new(),
        column_types: Vec::new(),
        rows: Vec::new(),
        truncated: false,
        affected: Some(1),
    }
}

#[test]
fn split_respects_quotes_and_dialect_boundaries() {
    {
        let sql = "SELECT 'a;b';\n-- c;\nUPDATE t SET n = 1;\nSELECT $$do;$$;";
        let parts = split::split_sql("postgres", sql).pieces;
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].text, "SELECT 'a;b';");
        assert_eq!(parts[1].text, "UPDATE t SET n = 1;");
        assert!(parts[2].text.contains("$$do;$$"));
        let current = split::statement_at("postgres", sql, parts[1].start + 2).expect("光标所在语句");
        assert_eq!(current.text, "UPDATE t SET n = 1;");
        assert!(split::is_write(&current.text));
        assert!(!split::is_write("SELECT 1"));
    }
    {
        let mysql = "DELIMITER $$\nCREATE PROCEDURE p()\nBEGIN\n  UPDATE t SET n = 1;\nEND$$\nDELIMITER ;\nSELECT 1;";
        let report = split::split_sql("mysql", mysql);
        assert!(report.refusal.is_none(), "{:?}", report.refusal);
        assert!(report.notices.is_empty());
        assert_eq!(report.pieces.len(), 2);
        assert!(report.pieces[0].text.contains("UPDATE t SET n = 1;"));
        assert!(report.pieces[0].text.contains("END"));
        assert!(!report.pieces.iter().any(|piece| piece.text.contains("DELIMITER")));
        assert_eq!(report.pieces[1].text, "SELECT 1;");

        let hash = "SELECT 1 # keep; this\n + 2;";
        assert_eq!(split::split_sql("mysql", hash).pieces.len(), 1);
        assert_eq!(split::split_sql("postgres", "SELECT 1;\nSELECT 2 #>;").pieces.len(), 2);
        assert!(split::split_sql("postgres", "SELECT 1 #> '{a}';").pieces[0].text.contains("#>"));

        let routine = split::split_sql("mysql", "CREATE PROCEDURE p()\nBEGIN\n  SELECT 1;\n");
        assert_eq!(routine.refusal.as_deref(), Some("例程体未闭合，没有发送。"));
        let transaction = split::split_sql("postgres", "BEGIN;\nUPDATE t SET n = 1;\n");
        assert!(transaction.refusal.is_none());
        assert_eq!(transaction.pieces.len(), 2);

        let unclosed = split::split_sql("postgres", "SELECT 'a;");
        assert_eq!(unclosed.refusal.as_deref(), Some("引号没有闭合，没有发送。"));
        let postgres_delimiter = split::split_sql("sqlite", "DELIMITER $$\nSELECT 1;");
        assert!(postgres_delimiter.refusal.is_none());
        assert_eq!(postgres_delimiter.pieces.len(), 1);
        assert_eq!(postgres_delimiter.pieces[0].text, "SELECT 1;");
        assert!(postgres_delimiter.notices[0].contains("不使用 DELIMITER"));

        let only_delimiter = split::split_sql("postgres", "DELIMITER $$");
        assert!(only_delimiter.pieces.is_empty());
        assert!(only_delimiter.notices[0].contains("不使用 DELIMITER"));
        let definer = "CREATE DEFINER=root PROCEDURE p()\nBEGIN\n  UPDATE t SET n = 1;\n  UPDATE t SET n = 2;\nEND";
        let kept = split::split_sql("mysql", definer);
        assert!(kept.refusal.is_none(), "{:?}", kept.refusal);
        assert_eq!(kept.pieces.len(), 1, "{:?}", kept.pieces.iter().map(|piece| &piece.text).collect::<Vec<_>>());
        assert!(kept.pieces[0].text.contains("UPDATE t SET n = 2;"));
        let host = "CREATE DEFINER=root@localhost FUNCTION f() BEGIN SELECT 1; SELECT 2; END";
        assert_eq!(split::split_sql("mariadb", host).pieces.len(), 1);
        let quoted = "CREATE DEFINER=`root`@`localhost` TRIGGER tr BEFORE INSERT ON t FOR EACH ROW BEGIN SET NEW.n = 1; END";
        assert_eq!(split::split_sql("mysql", quoted).pieces.len(), 1);
        let open_tail = "DELETE FROM t;\nSELECT 'open";
        assert!(split::statement_at("postgres", open_tail, open_tail.len()).is_none());
        assert_eq!(split::statement_at("postgres", open_tail, 0).expect("closed statement").text, "DELETE FROM t;");
    }
    {
        // 方括号标识符：[end]/[case]/[begin] 不参与块计数；]] 是转义的 ]。
        let brackets = split::split_sql("sqlserver", "SELECT [end], [case], [a]]b] FROM t; SELECT 1;");
        assert_eq!(brackets.pieces.len(), 2, "{brackets:?}");
        assert!(brackets.pieces[0].text.contains("[a]]b]"));
        // 未闭合的方括号整批拒绝。
        let unclosed = split::split_sql("sqlserver", "SELECT [name FROM t;");
        assert_eq!(unclosed.refusal.as_deref(), Some("方括号标识符没有闭合，没有发送。"));
        // 方括号标识符里的 -- 不是注释（与 TS 镜像同序）：标识符完整保留、正常切分。
        let dashed = split::split_sql("sqlserver", "SELECT [a--b] FROM t; SELECT 1;");
        assert_eq!(dashed.pieces.len(), 2, "{dashed:?}");
        assert!(dashed.pieces[0].text.contains("[a--b]"), "{dashed:?}");
        assert!(dashed.refusal.is_none(), "{dashed:?}");
        // 方括号里的 TOP/LIMIT 不当关键字：行数上限照常改写为 TOP。
        assert_eq!(
            exec::cap_result_sql("sqlserver", "SELECT [limit] FROM t", 10),
            "SELECT TOP (11) [limit] FROM t"
        );

        // TRY/CATCH 是一条语句：END TRY 后的分号不切分，END CATCH 才收束。
        let try_catch = split::split_sql("sqlserver", "BEGIN TRY\n  SELECT 1;\nEND TRY\nBEGIN CATCH\n  SELECT 2;\nEND CATCH\nSELECT 3;");
        assert_eq!(try_catch.pieces.len(), 2, "{try_catch:?}");
        assert!(try_catch.pieces[0].text.contains("BEGIN TRY"));
        assert!(try_catch.pieces[0].text.trim_end().ends_with("END CATCH"));
        // END TRY 后面带分号的写法同样不提前切分。
        let semicolon = split::split_sql("sqlserver", "BEGIN TRY\n  SELECT 1;\nEND TRY;\nBEGIN CATCH\n  SELECT 2;\nEND CATCH;");
        assert_eq!(semicolon.pieces.len(), 1, "{semicolon:?}");

        // GO 是批次分隔：不进语句文本，前后语句各自成条；GO n 计数形式同样跳过。
        let batches = split::split_sql("sqlserver", "SELECT 1;\nGO\nSELECT 2\nGO 5\nSELECT 3;");
        assert_eq!(batches.pieces.len(), 3, "{batches:?}");
        assert!(batches.pieces.iter().all(|piece| !piece.text.trim_start().eq_ignore_ascii_case("GO") && !piece.text.contains("GO")));
        // 行中的 GO 只是普通词（如表名前缀），不切分。
        let mid_line = split::split_sql("sqlserver", "SELECT 1 FROM gopher WHERE x = 1;");
        assert_eq!(mid_line.pieces.len(), 1, "{mid_line:?}");
        // 语句之间裸 GO 且无分号：GO 前的语句在 GO 行收束。
        let no_semi = split::split_sql("sqlserver", "UPDATE t SET n = 1\nGO\nUPDATE u SET m = 2\nGO");
        assert_eq!(no_semi.pieces.len(), 2, "{no_semi:?}");
    }
}

#[test]
fn read_only_rejects_hidden_writes_across_dialects() {
    {
        for (engine, sql) in [
            ("postgres", "SELECT 1"),
            ("postgres", "select * from orders where note = 'delete me';"),
            ("postgres", "WITH a AS (SELECT 1 AS n) SELECT n FROM a"),
            ("postgres", "SELECT \"update\" FROM t -- insert later"),
            ("mysql", "SHOW TABLES; DESCRIBE t; EXPLAIN SELECT 1;"),
            ("sqlserver", "SELECT [delete] FROM t ORDER BY id DESC"),
            ("sqlserver", "SELECT TOP 10 a.id, b.[kill] FROM a LEFT JOIN b ON a.id = b.id WHERE a.n IS NOT NULL ORDER BY a.id"),
            ("mysql", "SELECT /*! SQL_NO_CACHE */ * FROM orders /* into nothing */"),
            ("mariadb", "SELECT /*M!100100 1 AS */ n FROM t"),
        ] {
            assert!(split::is_clearly_read_only(engine, sql), "{engine}: {sql} 应当是只读");
        }
        for (engine, sql) in [
            ("postgres", "WITH d AS (DELETE FROM orders WHERE id = 9 RETURNING *) SELECT * FROM d"),
            ("postgres", "WITH u AS (UPDATE t SET n = 1 RETURNING *) SELECT count(*) FROM u"),
            ("mysql", "WITH c AS (SELECT id FROM t) DELETE FROM t WHERE id IN (SELECT id FROM c)"),
            ("sqlserver", "EXEC dbo.purge_orders"),
            ("sqlserver", "EXECUTE dbo.purge_orders @days = 3"),
            ("sqlserver", "SELECT * INTO new_table FROM orders"),
            ("mysql", "RENAME TABLE a TO b"),
            ("postgres", "COMMENT ON TABLE t IS 'x'"),
            ("postgres", "EXPLAIN ANALYZE DELETE FROM t"),
            ("sqlite", "PRAGMA journal_mode = WAL"),
            ("mysql", "SET @x = 1"),
            ("postgres", "SELECT 1; DELETE FROM t;"),
            ("postgres", "SELECT * FROM t FOR UPDATE"),
            ("postgres", "SELECT 'unterminated"),
            ("postgres", "   -- only a comment"),
            // T-SQL 批次里无分号相接的写入/运维语句。
            ("sqlserver", "SELECT * FROM orders\nDBCC CHECKIDENT ('orders', RESEED, 0)"),
            ("sqlserver", "SELECT 1 KILL 53"),
            ("sqlserver", "SELECT 1 RESTORE DATABASE x FROM DISK='/tmp/x.bak'"),
            ("sqlserver", "SELECT 1\nBACKUP DATABASE x TO DISK='/tmp/x.bak'"),
            ("sqlserver", "SELECT 1 DENY SELECT ON t TO u"),
            ("sqlserver", "SELECT 1 SHUTDOWN"),
            ("sqlserver", "SELECT 1 RECONFIGURE"),
            ("sqlserver", "SELECT 1 CHECKPOINT"),
            ("sqlserver", "SELECT 1 DISABLE TRIGGER trg ON t"),
            ("sqlserver", "SELECT 1 ENABLE TRIGGER trg ON t"),
            ("sqlserver", "SELECT 1 RECEIVE TOP (1) * FROM q"),
            ("sqlserver", "SELECT 1 WAITFOR DELAY '00:00:05'"),
            // MySQL/MariaDB 会执行 /*! ... */ 里的代码。
            ("mysql", "SELECT * FROM orders /*!50000 INTO OUTFILE '/tmp/o.csv' */"),
            ("mysql", "SELECT * FROM orders /*! INTO OUTFILE '/tmp/o.csv' */"),
            ("mariadb", "SELECT * FROM orders /*!50000 INTO OUTFILE '/tmp/o.csv' */"),
            ("mariadb", "SELECT * FROM orders /*M!100100 INTO OUTFILE '/tmp/o.csv' */"),
        ] {
            assert!(!split::is_clearly_read_only(engine, sql), "{engine}: {sql} 应当按写入处理");
        }
    }
    {
        for (engine, sql) in [
            ("mysql", "SELECT \"a\\\"\", 1 INTO OUTFILE \"/tmp/f\""),
            ("mariadb", "SELECT \"a\\\"\", 1 INTO OUTFILE \"/tmp/f\""),
            ("mysql", "SELECT 'a\\' INTO OUTFILE '/tmp/x' -- '"),
            ("mysql", "SELECT 'it\\'s' FROM t"),
            ("postgres", "SELECT 'a\\', 1 INTO t FROM x -- '"),
            ("postgres", "SELECT E'a\\', 1 FROM x -- ' INTO t"),
            ("postgres", "SELECT 'C:\\tmp' FROM t"),
        ] {
            assert!(!split::is_clearly_read_only(engine, sql), "{engine}: {sql} 应当按写入处理");
        }
        // 不认反斜杠的引擎、反引号标识符与双写引号不受影响。
        for (engine, sql) in [
            ("sqlite", "SELECT 'C:\\tmp' FROM t"),
            ("sqlserver", "SELECT 'C:\\tmp' FROM t"),
            ("mysql", "SELECT `a\\b` FROM t"),
            ("mysql", "SELECT 'it''s' FROM t"),
            ("postgres", "SELECT 'it''s' FROM t"),
        ] {
            assert!(split::is_clearly_read_only(engine, sql), "{engine}: {sql} 应当是只读");
        }
        // 词法一致：MySQL 的 \" 不结束双引号字符串，INTO 在代码里可见。
        let (words, _) = split::top_level_words("mysql", "SELECT \"a\\\"\", 1 INTO OUTFILE \"/tmp/f\"");
        assert!(words.iter().any(|(word, _, _)| word == "INTO"), "{words:?}");
        let (words, _) = split::top_level_words("postgres", "SELECT 'a\\', 1 INTO t FROM x -- '");
        assert!(words.iter().any(|(word, _, _)| word == "INTO"), "{words:?}");
        assert!(split::has_mode_dependent_escape("mysql", "SELECT 'a\\'''"));
        assert!(!split::has_mode_dependent_escape("mysql", "SELECT 1 -- a\\b"));
    }
}

/// 只读连接守卫的判定（R1）：在 `is_clearly_read_only` 之外放行不改变服务器数据的语句，
/// 其余（含无法判定的）一律按拦截处理。
#[test]
fn guarded_read_only_allows_session_statements_and_blocks_everything_undetermined() {
    for (engine, sql) in [
        // 只读查询（含 VALUES / TABLE 与 MariaDB 的实际执行分析）。
        ("postgres", "SELECT 1"),
        ("postgres", "EXPLAIN SELECT 1"),
        ("postgres", "EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1"),
        ("mysql", "SHOW TABLES; DESCRIBE t"),
        ("postgres", "VALUES (1)"),
        ("mysql", "VALUES ROW(1)"),
        ("postgres", "TABLE orders"),
        ("mariadb", "ANALYZE FORMAT=JSON SELECT 1"),
        ("mariadb", "ANALYZE SELECT * FROM orders"),
        // 不执行内层写语句的只读入口：不带 ANALYZE 的 EXPLAIN、HELP 与只读元数据过程。
        ("postgres", "EXPLAIN DELETE FROM orders"),
        ("postgres", "EXPLAIN (FORMAT JSON) UPDATE orders SET total = 0"),
        ("mysql", "HELP SELECT"),
        ("sqlserver", "EXEC sp_help"),
        ("sqlserver", "EXEC dbo.sp_help"),
        ("sqlserver", "EXEC [dbo].[sp_help]"),
        // 事务控制、会话设置与切换库不改变服务器数据：整条语句只能由它自己的合法词构成。
        ("postgres", "BEGIN"),
        ("postgres", "START TRANSACTION"),
        ("sqlserver", "BEGIN TRANSACTION"),
        ("sqlserver", "BEGIN DISTRIBUTED TRANSACTION"),
        ("sqlserver", "COMMIT TRANSACTION"),
        ("sqlserver", "ROLLBACK TRANSACTION"),
        ("sqlserver", "SAVE TRANSACTION [before_import]"),
        ("postgres", "COMMIT"),
        ("postgres", "END"),
        ("postgres", "ABORT"),
        ("postgres", "ROLLBACK"),
        ("postgres", "ROLLBACK TO SAVEPOINT before_import"),
        ("postgres", "ROLLBACK TO before_import"),
        ("postgres", "SAVEPOINT before_import"),
        ("postgres", "RELEASE SAVEPOINT before_import"),
        ("mysql", "START TRANSACTION READ ONLY"),
        ("mysql", "START TRANSACTION WITH CONSISTENT SNAPSHOT"),
        ("mysql", "COMMIT AND NO CHAIN"),
        ("mysql", "USE shop"),
        ("postgres", "SET search_path = public"),
        ("postgres", "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        ("postgres", "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY"),
        ("mysql", "SET @x = 1"),
        ("mysql", "SET SESSION sql_mode = ''"),
        ("sqlserver", "SET NOCOUNT ON"),
        ("sqlserver", "SET TRANSACTION ISOLATION LEVEL SNAPSHOT"),
        ("sqlserver", "SET SHOWPLAN_ALL ON"),
        ("sqlserver", "SET SHOWPLAN_ALL OFF"),
        // 整段都只读才放行。
        ("postgres", "SELECT 1; BEGIN; SELECT 2"),
    ] {
        assert!(split::is_guarded_read_only(engine, sql), "{engine}: {sql} 应当放行");
    }
    for (engine, sql) in [
        // 无法判定：PRAGMA、EXEC、CALL 与切分被拒。
        ("sqlite", "PRAGMA journal_mode = WAL"),
        ("sqlite", "PRAGMA table_info(t)"),
        ("sqlserver", "EXEC dbo.purge_orders"),
        // 只读元数据过程后面还接着别的语句（T-SQL 批次可以无分号相接）：按拦截处理。
        ("sqlserver", "EXEC sp_help KILL 53"),
        ("sqlserver", "EXEC sp_help; DROP TABLE orders"),
        ("postgres", "CALL refresh_rollups()"),
        ("postgres", "SELECT 'unterminated"),
        ("postgres", "   -- only a comment"),
        // 任意层级含写入词。
        ("postgres", "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d"),
        ("postgres", "EXPLAIN ANALYZE DELETE FROM orders"),
        ("postgres", "EXPLAIN (ANALYZE, FORMAT JSON) UPDATE orders SET total = 0"),
        ("mariadb", "ANALYZE FORMAT=JSON DELETE FROM orders"),
        ("postgres", "SELECT * INTO new_table FROM orders"),
        ("mysql", "SELECT * FROM orders /*!50000 INTO OUTFILE '/tmp/o.csv' */"),
        // 控制/会话语句后面还接着别的语句：T-SQL 批次可以首尾相接。
        ("sqlserver", "BEGIN\nUPDATE orders SET total = 0\nEND"),
        ("sqlserver", "BEGIN\nDBCC CHECKIDENT ('orders', RESEED, 0)\nEND"),
        ("sqlserver", "BEGIN\nRESTORE DATABASE shop FROM DISK='/tmp/shop.bak'\nEND"),
        ("sqlserver", "BEGIN\nUPDATETEXT orders.note 0 0 'x'\nEND"),
        ("sqlserver", "SET NOCOUNT ON\nDBCC CHECKIDENT ('orders', RESEED, 0)"),
        ("sqlserver", "USE shop\nKILL 53"),
        // 复制启停不是事务控制。
        ("mysql", "START SLAVE"),
        ("mysql", "START REPLICA"),
        ("mariadb", "START GROUP_REPLICATION"),
        // ANALYZE 后面不是只读查询：统计信息维护不是查询。
        ("mariadb", "ANALYZE TABLE orders"),
        ("postgres", "ANALYZE orders"),
        // 服务端级设置与账号口令会改动服务器状态。
        ("mysql", "SET GLOBAL max_connections = 50"),
        ("mysql", "SET PERSIST max_connections = 50"),
        ("mysql", "SET PERSIST_ONLY max_connections = 50"),
        ("mysql", "SET @@PERSIST_ONLY.max_connections = 50"),
        ("mysql", "SET @@GLOBAL.max_connections = 50"),
        ("mysql", "SET PASSWORD FOR app = 'x'"),
        // 其它写入与整段里混进一条写入。
        ("postgres", "CREATE TABLE orders (id int)"),
        ("mysql", "RENAME TABLE a TO b"),
        ("postgres", "COMMENT ON TABLE t IS 'x'"),
        ("postgres", "SELECT 1; DELETE FROM orders;"),
        // 引号边界读法取决于设置：按拦截处理。
        ("mysql", "SELECT 'a\\' INTO OUTFILE '/tmp/x' -- '"),
    ] {
        assert!(!split::is_guarded_read_only(engine, sql), "{engine}: {sql} 应当按拦截处理");
    }
    // 守卫判定比 is_clearly_read_only 宽，但后者语义不变。
    assert!(!split::is_clearly_read_only("postgres", "BEGIN"));
    assert!(split::is_guarded_read_only("postgres", "BEGIN"));
    assert!(!split::is_clearly_read_only("mariadb", "ANALYZE FORMAT=JSON SELECT 1"));
    assert!(split::is_guarded_read_only("mariadb", "ANALYZE FORMAT=JSON SELECT 1"));
}

#[test]
fn timeout_and_unknown_outcome_follow_statement_effect() {
    {
        let unknown = classify_failure("UPDATE t SET n = 1", "connection reset by peer".to_owned(), false);
        assert!(matches!(unknown, StatementStop::Unknown { .. }));
        let read = classify_failure("SELECT 1", "connection reset by peer".to_owned(), false);
        assert!(matches!(read, StatementStop::Error { .. }));
        let cancelled = classify_failure("SELECT 1", "canceling statement due to user request".to_owned(), true);
        assert!(matches!(cancelled, StatementStop::Cancelled { .. }));
    }
    {
        for message in [
            "canceling statement due to statement timeout",
            "Query execution was interrupted, maximum statement execution time exceeded",
            "Query execution was interrupted (max_statement_time exceeded)",
            "max_execution_time exceeded",
        ] {
            let unknown = classify_failure("UPDATE t SET n = 1", message.to_owned(), false);
            match unknown {
                StatementStop::Unknown { message: text } => assert_eq!(text, message, "原文保持逐字不变：{text}"),
                other => panic!("可能写入的语句超时不能落到 {other:?}：{message}"),
            }
            let read = classify_failure("SELECT 1", message.to_owned(), false);
            match read {
                StatementStop::Error { message: text, .. } => assert_eq!(text, message, "本地说明不拼入服务器原文"),
                other => panic!("已证明只读的语句超时不能落到 {other:?}：{message}"),
            }
        }
        let unknown = classify_failure("UPDATE t SET n = 1", "connection reset by peer".to_owned(), false);
        assert!(matches!(unknown, StatementStop::Unknown { .. }));
    }
    {
        use crate::error_info::StatementEffect;
        for (engine, sql, expected) in [
            ("postgres", "SELECT 1", StatementEffect::ProvenReadOnly),
            ("postgres", "SHOW TABLES", StatementEffect::ProvenReadOnly),
            ("mysql", "USE shop", StatementEffect::ProvenReadOnly),
            ("mysql", "SET SESSION max_connections = 50", StatementEffect::ProvenReadOnly),
            ("postgres", "BEGIN", StatementEffect::TransactionControl),
            ("postgres", "COMMIT", StatementEffect::TransactionControl),
            // 保存点（T-SQL 的 SAVE TRANSACTION 与其它方言的 SAVEPOINT）同为事务控制，断连同样无法确认结局。
            ("sqlserver", "SAVE TRANSACTION [before_import]", StatementEffect::TransactionControl),
            ("postgres", "SAVEPOINT before_import", StatementEffect::TransactionControl),
            // 不执行内层写语句的只读入口与风险判定同一结论：证明只读，断连不误报写入未知。
            ("postgres", "EXPLAIN DELETE FROM t", StatementEffect::ProvenReadOnly),
            ("postgres", "EXPLAIN ANALYZE DELETE FROM t", StatementEffect::MayWrite),
            ("mysql", "HELP SELECT", StatementEffect::ProvenReadOnly),
            ("sqlserver", "EXEC sp_help", StatementEffect::ProvenReadOnly),
            ("sqlserver", "EXEC dbo.sp_help", StatementEffect::ProvenReadOnly),
            ("postgres", "UPDATE t SET n = 1", StatementEffect::MayWrite),
            ("postgres", "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d", StatementEffect::MayWrite),
            ("sqlserver", "SELECT * INTO new_table FROM orders", StatementEffect::MayWrite),
            ("sqlserver", "EXEC dbo.purge_orders", StatementEffect::MayWrite),
            ("mysql", "SET GLOBAL max_connections = 50", StatementEffect::MayWrite),
            ("sqlite", "PRAGMA journal_mode = WAL", StatementEffect::MayWrite),
            ("postgres", "SELECT 'unterminated", StatementEffect::MayWrite),
        ] {
            assert_eq!(split::statement_effect(engine, sql), expected, "{engine}: {sql}");
            // 只读守卫的放行集合 = 已证明只读 + 事务控制（与效果分类同一结论）。
            let guarded = !matches!(split::statement_effect(engine, sql), StatementEffect::MayWrite);
            assert_eq!(split::is_guarded_read_only(engine, sql), guarded, "{engine}: {sql}");
        }
        // 风险判定：与效果分类同一只读判定——只读与会话级 SET 直通，写入/服务端级设置要确认。
        assert!(super::risk::assess("postgres", "SELECT 1").statements.is_empty());
        assert!(super::risk::assess("mysql", "SET SESSION max_connections = 50").statements.is_empty());
        assert!(!super::risk::assess("postgres", "DELETE FROM t").statements.is_empty());
        assert!(!super::risk::assess("postgres", "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d").statements.is_empty());
        assert!(!super::risk::assess("mysql", "SET GLOBAL max_connections = 50").statements.is_empty());
        assert!(super::risk::assess("postgres", "UPDATE t SET n = 1 WHERE id = 1").statements.is_empty(), "有 WHERE 的普通写入不命中具体后果，直通行为不变");
        // 写入未知：同一批语句里只读语句为普通错误，可能写入/事务控制为未知。
        for sql in [
            "UPDATE t SET n = 1",
            "INSERT INTO t VALUES (1)",
            "DELETE FROM t",
            "COMMIT",
            "BEGIN\nUPDATE t SET n = 1\nEND",
            "EXPLAIN ANALYZE DELETE FROM t",
            "SAVE TRANSACTION sp1",
        ] {
            let stop = classify_failure(sql, "connection reset by peer".to_owned(), false);
            assert!(matches!(stop, StatementStop::Unknown { .. }), "{sql} 断连应为未知，实际 {stop:?}");
        }
        for sql in [
            "SELECT 1",
            "SHOW TABLES",
            "VALUES (1)",
            "EXPLAIN DELETE FROM t",
            "HELP SELECT",
            "EXEC sp_help",
        ] {
            let stop = classify_failure(sql, "connection reset by peer".to_owned(), false);
            assert!(matches!(stop, StatementStop::Error { .. }), "{sql} 断连不应误报写入未知，实际 {stop:?}");
        }
        // 风险判定与效果分类同一结论：这些只读入口直通，不需要确认。
        for (engine, sql) in [
            ("postgres", "EXPLAIN DELETE FROM t"),
            ("postgres", "EXPLAIN (FORMAT JSON) UPDATE t SET n = 1"),
            ("mysql", "HELP SELECT"),
            ("sqlserver", "EXEC sp_help"),
        ] {
            assert!(!super::risk::assess(engine, sql).needs_confirmation(), "{engine}: {sql} 已证明只读，不应要求确认");
        }
    }
}

/// 关系型连接的协调器：方言来自适配器，测试不伪造事务语义。
fn coordinator(engine: crate::connections::model::Engine) -> crate::connections::transaction::TransactionCoordinator {
    use crate::connections::transaction::TransactionCoordinator;
    TransactionCoordinator::new("notes", crate::adapters::adapter(engine).transaction())
}

fn scripted(steps: Vec<Result<StatementValue, StatementStop>>) -> Scripted {
    Scripted {
        steps: Mutex::new(steps),
        calls: Mutex::new(Vec::new()),
    }
}

#[tokio::test]
async fn batch_stops_before_refused_or_aborted_work() {
    {
        use crate::connections::model::Engine;
        struct Continue(Vec<usize>);
        #[async_trait::async_trait]
        impl exec::BatchObserver for Continue {
            async fn finished(&mut self, index: usize, _: &exec::StatementReport, recoverable: bool) -> bool {
                if recoverable {
                    self.0.push(index);
                }
                true
            }
        }
        let missing = || StatementStop::Error { message: "relation missing does not exist".into(), at: None, code: Some("42P01".into()) };
        for (prefix, failure, expected, can_continue) in [
            ("INSERT INTO item VALUES (1)", missing(), "error", true),
            ("BEGIN", missing(), "error", false),
            ("INSERT INTO item VALUES (1)", StatementStop::Unknown { message: "connection reset".into() }, "unknown", false),
            ("SELECT 1", StatementStop::Cancelled { message: "cancelled".into() }, "cancelled", false),
        ] {
            let transactions = coordinator(Engine::Postgres);
            let driver = scripted(vec![Ok(ok_count()), Err(failure), Ok(ok_count())]);
            let parts = [piece(prefix), piece("UPDATE missing SET n = 1"), piece("SELECT 2")];
            let mut observer = Continue(Vec::new());
            let report = exec::run_batch_observed(&parts, 10, &Arc::new(AtomicBool::new(false)), false, &driver, Some(&transactions), Some(&mut observer)).await;
            assert_eq!(report.status, expected);
            assert_eq!(report.statements[2].status, if can_continue { "ok" } else { "skipped" });
            let calls = driver.calls.lock().unwrap();
            assert_eq!(calls.len(), if can_continue { 3 } else { 2 });
            assert_eq!(calls.iter().filter(|sql| *sql == prefix).count(), 1);
            assert_eq!(observer.0, if can_continue { vec![1] } else { vec![] });
        }
    }
    {
        use crate::connections::model::Engine;

        let flag = Arc::new(AtomicBool::new(false));
        // 没有活动事务时提交：明确失败，不伪造成功结果（R3）。
        let transactions = coordinator(Engine::Mysql);
        let driver = scripted(vec![Ok(ok_count())]);
        let report = run_batch(&[piece("COMMIT")], 100, &flag, false, &driver, Some(&transactions)).await;
        assert_eq!(report.status, "error");
        assert_eq!(report.calls, 0);
        assert_eq!(report.statements[0].status, "error");
        assert!(report.statements[0].message.contains("没有活动事务"), "{}", report.statements[0].message);
        assert!(report.statements[0].sent_sql.is_empty());
        assert!(driver.calls.lock().expect("calls").is_empty(), "预检拒绝的控制语句不能下发");

        // 活动事务里再次开始：PostgreSQL 只会忽略，界面必须引导到保存点（R3）。
        let transactions = coordinator(Engine::Postgres);
        transactions
            .acknowledge(
                &crate::transaction::ControlStatement::Begin { mode: None },
                crate::transaction::ControlOutcome::Confirmed,
            )
            .unwrap();
        let driver = scripted(vec![Ok(ok_count())]);
        let report = run_batch(&[piece("BEGIN")], 100, &flag, false, &driver, Some(&transactions)).await;
        assert_eq!(report.statements[0].status, "error");
        assert!(report.statements[0].message.contains("保存点"), "{}", report.statements[0].message);
        assert!(driver.calls.lock().expect("calls").is_empty());
    }
    {
        use crate::connections::model::Engine;
        use crate::transaction::{ControlOutcome, ControlStatement, TransactionEffect, TransactionState};

        let transactions = coordinator(Engine::Postgres);
        transactions.acknowledge(&ControlStatement::Begin { mode: None }, ControlOutcome::Confirmed).unwrap();
        let driver = scripted(vec![
            Ok(ok_count()),
            Err(StatementStop::Error { message: "relation \"missing\" does not exist".to_owned(), at: None, code: Some("42P01".to_owned()) }),
            Ok(ok_count()),
        ]);
        let flag = Arc::new(AtomicBool::new(false));
        let parts = vec![piece("UPDATE item SET n = 1"), piece("UPDATE missing SET n = 1"), piece("SELECT 1")];
        let report = run_batch(&parts, 100, &flag, false, &driver, Some(&transactions)).await;
        assert_eq!(report.status, "error");
        assert_eq!(report.statements[1].status, "error");
        assert_eq!(report.statements[1].transaction, Some(TransactionEffect::Aborted));
        assert!(report.statements[1].message.contains("只能回滚"), "{}", report.statements[1].message);
        assert_eq!(report.statements[2].status, "skipped");
        assert_eq!(report.statements[2].message, "事务已中止，未执行");
        assert_eq!(report.calls, 2, "中止之后不再发送");
        assert_eq!(transactions.snapshot().unwrap().state, TransactionState::Aborted);
    }
}

#[tokio::test]
async fn implicit_and_unknown_mysql_transaction_effects() {
    {
        use crate::connections::model::Engine;
        use crate::transaction::{ControlOutcome, ControlStatement, TransactionEffect, TransactionState};

        for engine in [Engine::Mysql, Engine::Mariadb] {
            let transactions = coordinator(engine);
            transactions.acknowledge(&ControlStatement::Begin { mode: None }, ControlOutcome::Confirmed).unwrap();
            let driver = scripted(vec![Ok(ok_count()), Ok(ok_count())]);
            let flag = Arc::new(AtomicBool::new(false));
            let parts = vec![piece("ALTER TABLE item ADD COLUMN note TEXT"), piece("INSERT INTO item (n) VALUES (1)")];
            let report = run_batch(&parts, 100, &flag, false, &driver, Some(&transactions)).await;
            assert_eq!(report.status, "done", "隐式提交不阻断这一批的后续语句");
            assert_eq!(report.statements[0].status, "ok");
            assert_eq!(report.statements[0].transaction, Some(TransactionEffect::ImplicitCommit), "{engine:?}");
            assert!(report.statements[0].message.contains("隐式提交"), "{}", report.statements[0].message);
            // 隐式提交之后这条语句又回到自动提交：不再宣称事务仍然活动。
            assert_eq!(report.statements[1].transaction, Some(TransactionEffect::Unchanged));
            assert_eq!(report.transaction_effect, Some(TransactionEffect::ImplicitCommit));
            assert_eq!(transactions.snapshot().unwrap().state, TransactionState::Idle);
        }
    }
    {
        use crate::connections::model::Engine;
        use crate::transaction::{ControlOutcome, ControlStatement, TransactionEffect, TransactionState};

        let transactions = coordinator(Engine::Mysql);
        transactions.acknowledge(&ControlStatement::Begin { mode: None }, ControlOutcome::Confirmed).unwrap();
        let driver = scripted(vec![Ok(ok_count()), Ok(ok_count())]);
        let flag = Arc::new(AtomicBool::new(false));
        let report = run_batch(&[piece("CALL rotate_notes()"), piece("SELECT 1")], 100, &flag, false, &driver, Some(&transactions)).await;
        assert_eq!(report.statements[0].status, "ok", "语句本身成功");
        assert_eq!(report.statements[0].transaction, Some(TransactionEffect::Unknown));
        assert!(report.statements[0].message.contains("无法确认"), "{}", report.statements[0].message);
        assert_eq!(report.statements[1].status, "skipped");
        assert_eq!(report.status, "unknown");
        assert_eq!(report.calls, 1);
        assert_eq!(transactions.snapshot().unwrap().state, TransactionState::Unknown);
    }
}

#[tokio::test]
async fn lost_commit_is_never_replayed_or_assumed_successful() {
    {
        use crate::connections::model::Engine;
        use crate::transaction::{ControlOutcome, ControlStatement, TransactionEffect, TransactionState, UnknownReason};

        let transactions = coordinator(Engine::Postgres);
        transactions.acknowledge(&ControlStatement::Begin { mode: None }, ControlOutcome::Confirmed).unwrap();
        let driver = scripted(vec![Err(StatementStop::Unknown {
            message: "连接中断，无法确认写入是否完成。不会自动重放。connection reset by peer".to_owned(),
        })]);
        let flag = Arc::new(AtomicBool::new(false));
        let report = run_batch(&[piece("UPDATE item SET n = 1"), piece("SELECT 1")], 100, &flag, false, &driver, Some(&transactions)).await;
        assert_eq!(report.status, "unknown");
        assert_eq!(report.statements[0].transaction, Some(TransactionEffect::Unknown));
        assert_eq!(report.statements[1].status, "skipped");
        assert_eq!(report.calls, 1);
        let snapshot = transactions.snapshot().unwrap();
        assert_eq!(snapshot.state, TransactionState::Unknown);
        assert_eq!(snapshot.unresolved.expect("旧事务未知记录").reason, UnknownReason::ConnectionLost);
    }
    {
        use crate::connections::model::Engine;
        use crate::transaction::{ControlOutcome, ControlStatement, TransactionEffect, TransactionState};

        let transactions = coordinator(Engine::Mysql);
        transactions.acknowledge(&ControlStatement::Begin { mode: None }, ControlOutcome::Confirmed).unwrap();
        let driver = scripted(vec![Err(StatementStop::Unknown { message: "连接中断，无法确认写入是否完成。".to_owned() })]);
        let flag = Arc::new(AtomicBool::new(false));
        let report = run_batch(&[piece("COMMIT"), piece("SELECT 1")], 100, &flag, false, &driver, Some(&transactions)).await;
        assert_eq!(report.statements[0].status, "unknown");
        assert_eq!(report.statements[0].transaction, Some(TransactionEffect::Unknown));
        assert!(report.statements[0].message.contains("没有重放"), "{}", report.statements[0].message);
        assert_eq!(report.statements[1].status, "skipped");
        assert_eq!(driver.calls.lock().expect("calls").len(), 1, "控制语句没有重放");
        assert_eq!(transactions.snapshot().unwrap().state, TransactionState::Unknown);
    }
    {
        use crate::connections::model::Engine;
        use crate::transaction::{ControlOutcome, ControlStatement, TransactionEffect, TransactionState, UnknownReason};

        let transactions = coordinator(Engine::Mysql);
        transactions.acknowledge(&ControlStatement::Begin { mode: None }, ControlOutcome::Confirmed).unwrap();
        // 丢失结果的 COMMIT：旧事务结局无法确认。
        transactions
            .acknowledge(
                &ControlStatement::Commit { chain: false },
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        let driver = scripted(vec![Ok(ok_count())]);
        let flag = Arc::new(AtomicBool::new(false));
        let report = run_batch(&[piece("ROLLBACK"), piece("SELECT 1")], 100, &flag, false, &driver, Some(&transactions)).await;
        assert_eq!(report.statements[0].status, "unknown", "回滚确实执行了，但旧事务结局仍不能宣称");
        assert_eq!(report.statements[0].transaction, Some(TransactionEffect::Unknown));
        assert!(report.statements[0].message.contains("仍无法确认"), "{}", report.statements[0].message);
        assert_eq!(report.statements[1].status, "skipped");
        assert_eq!(transactions.snapshot().unwrap().state, TransactionState::Idle, "回滚之后新会话没有活动事务");
    }
}

#[tokio::test]
async fn history_records_execution_without_a_password_column_and_restore_does_not_execute() {
    let dir = std::env::temp_dir().join(format!("rillsql-history-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = history::HistoryStore::open(&dir.join("query-history.sqlite")).await.unwrap();
    let columns = store.column_names().await.unwrap();
    assert!(!columns.iter().any(|name| name.to_ascii_lowercase().contains("password")));
    store
        .insert(&HistoryDraft {
            id: "h1".to_owned(),
            sql: "DELETE FROM customers WHERE id = 1".to_owned(),
            connection_id: "gone".to_owned(),
            connection_name: "旧连接".to_owned(),
            database_name: "app".to_owned(),
            engine: "postgres".to_owned(),
            started_at: "2026-10-14T00:00:00Z".to_owned(),
            summary: "执行中".to_owned(),
        })
        .await
        .unwrap();
    store.finish("h1", "2026-10-14T00:00:01Z", "ok", 12, "1 条语句完成").await.unwrap();
    let listed = store.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].sql, "DELETE FROM customers WHERE id = 1");
    let restored = history::restored_draft(&listed[0], false);
    assert!(restored.needs_target);
    assert!(!restored.execute);
    assert!(restored.connection_id.is_none());
    let kept = history::restored_draft(&listed[0], true);
    assert!(!kept.needs_target);
    assert!(!kept.execute);
    assert_eq!(kept.connection_id.as_deref(), Some("gone"));
    store.clear().await.unwrap();
    assert!(store.list().await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    let _typed = HistoryEntry {
        id: "x".to_owned(),
        sql: String::new(),
        connection_id: String::new(),
        connection_name: String::new(),
        database_name: String::new(),
        engine: String::new(),
        started_at: String::new(),
        finished_at: None,
        status: "ok".to_owned(),
        elapsed_ms: None,
        summary: String::new(),
    };
    let _ = _typed;
}

#[tokio::test]
async fn open_session_runs_sql_stops_and_can_cancel_without_a_second_execution_connection() {
    use crate::connections::Service;
    use super::commands::{request_cancel, start_run, QueryState, StartRequest};

    let dir = std::env::temp_dir().join(format!("rillsql-query-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let database = dir.join("notes.sqlite");
    let setup = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
        .execute(&setup)
        .await
        .unwrap();
    setup.close().await;

    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
    assert!(service.catalog_session("notes").is_some());
    let state = QueryState::new(dir.join("query-history.sqlite"));
    let started = start_run(
        &service,
        &state,
        StartRequest {
            connection_id: "notes".to_owned(),
            connection_name: "笔记".to_owned(),
            database: "main".to_owned(),
            engine: "sqlite".to_owned(),
            sql: "INSERT INTO t (id, name) VALUES (1, '');\nSELECT id, name FROM missing;\nINSERT INTO t (id, name) VALUES (2, 'x');".to_owned(),
            limit: 50,
            timeout_ms: None,
        },
    )
    .await
    .unwrap();
    let finished = wait_done(&state, &started.id).await;
    assert_eq!(finished.status, "error");
    assert_eq!(finished.statements[0].status, "ok");
    assert_eq!(finished.statements[1].status, "error");
    assert_eq!(finished.statements[2].status, "skipped");
    assert_eq!(finished.statements[0].affected, Some(1));
    let session = service.catalog_session("notes").unwrap();
    let check = exec::LiveDriver::attach(session, "sqlite", "main", service.cancel_transport("notes").unwrap(), None)
        .await
        .unwrap();
    let rows = check.run("SELECT id, name FROM t", 10, &Arc::new(AtomicBool::new(false))).await.outcome.unwrap();
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0][1], Some(String::new()));
    let history = state.history().await.unwrap().list().await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, "error");
    assert!(!history[0].sql.contains("password"));

    let slow = start_run(
        &service,
        &state,
        StartRequest {
            connection_id: "notes".to_owned(),
            connection_name: "笔记".to_owned(),
            database: "main".to_owned(),
            engine: "sqlite".to_owned(),
            sql: "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 5000000) SELECT sum(x) FROM c".to_owned(),
            limit: 10,
            timeout_ms: None,
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let cancelling = request_cancel(&service, &state, &slow.id).await.unwrap();
    assert_eq!(cancelling.cancel, "requested");
    let ended = wait_done(&state, &slow.id).await;
    assert_eq!(ended.cancel, "confirmed");
    assert_eq!(ended.status, "cancelled");
    assert!(service.catalog_session("notes").is_some());
    let _ = std::fs::remove_dir_all(&dir);
    let _calls = AtomicUsize::new(0);
}

/// 手写事务、跨批次保留与共享快照：真实 SQLite 文件上的完整流程检查（R2、R3、R5）。
#[tokio::test]
async fn a_handwritten_transaction_survives_batches_and_reports_the_shared_snapshot() {
    use crate::connections::Service;
    use crate::transaction::{TransactionEffect, TransactionState};
    use super::commands::{start_run, QueryState, StartRequest};

    let dir = std::env::temp_dir().join(format!("rillsql-query-tx-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let database = dir.join("notes.sqlite");
    let setup = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY)").execute(&setup).await.unwrap();
    setup.close().await;

    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    service.open_sqlite_for_test("notes", "笔记", &database).await.unwrap();
    let state = QueryState::new(dir.join("query-history.sqlite"));
    let request = |sql: &str| StartRequest {
        connection_id: "notes".to_owned(),
        connection_name: "笔记".to_owned(),
        database: "main".to_owned(),
        engine: "sqlite".to_owned(),
        sql: sql.to_owned(),
        limit: 50,
        timeout_ms: None,
    };
    let count = |service: Arc<Service>| async move {
        let session = service.catalog_session("notes").unwrap();
        let check = exec::LiveDriver::attach(session, "sqlite", "main", service.cancel_transport("notes").unwrap(), None)
            .await
            .unwrap();
        let rows = check.run("SELECT count(*) FROM t", 10, &Arc::new(AtomicBool::new(false))).await.outcome.unwrap();
        rows.rows[0][0].clone()
    };

    let started = start_run(&service, &state, request("BEGIN;\nINSERT INTO t (id) VALUES (7);")).await.unwrap();
    let opened = wait_done(&state, &started.id).await;
    assert_eq!(opened.status, "done", "{:?}", opened.statements);
    assert_eq!(opened.statements[0].transaction, Some(TransactionEffect::Began));
    assert_eq!(opened.statements[1].transaction, Some(TransactionEffect::StillActive));
    let report = opened.transaction.expect("关系型查询要带事务快照");
    assert_eq!(report.snapshot.state, TransactionState::Active);
    assert_eq!(report.effect, Some(TransactionEffect::StillActive));
    // 同一连接的业务标签与查询标签看到的是同一份快照。
    assert_eq!(service.transaction_snapshot("notes"), Some(report.snapshot.clone()));
    assert_eq!(count(Arc::clone(&service)).await.as_deref(), Some("0"), "未提交的写入在元数据连接上不可见");

    // 新批次沿用同一个活动事务：手写 ROLLBACK 在同一会话里结束它。
    let started = start_run(&service, &state, request("ROLLBACK;")).await.unwrap();
    let rolled = wait_done(&state, &started.id).await;
    assert_eq!(rolled.statements[0].transaction, Some(TransactionEffect::RolledBack));
    let snapshot = rolled.transaction.expect("回滚后的快照").snapshot;
    assert_eq!(snapshot.state, TransactionState::Idle);
    assert_eq!(count(Arc::clone(&service)).await.as_deref(), Some("0"), "回滚撤销了此前未提交的修改");
    let _ = std::fs::remove_dir_all(&dir);
}

async fn wait_done(state: &super::commands::QueryState, id: &str) -> super::commands::RunDto {
    for _ in 0..200 {
        let snap = super::commands::poll_run(state, id, false).await.unwrap();
        if !matches!(snap.status.as_str(), "running" | "cancel-requested") {
            return snap;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("执行没有结束");
}

/// 回归：SQLite 的浮点结果（avg()、带小数的表达式、REAL 列）在查询结果里是数字，不是 NULL；
/// TEXT 列里存的数字也按实际值读出来。
#[tokio::test]
async fn sqlite_query_results_keep_real_values() {
    use crate::connections::Service;

    let dir = std::env::temp_dir().join(format!("rillsql-query-real-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let database = dir.join("numbers.sqlite");
    let setup = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&database).create_if_missing(true))
        .await
        .unwrap();
    sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY, price REAL, label TEXT)").execute(&setup).await.unwrap();
    sqlx::query("INSERT INTO t VALUES (1, 1.5, 'a'), (2, 2.5, 42)").execute(&setup).await.unwrap();
    setup.close().await;

    let service = Arc::new(Service::new_for_test(dir.join("connections.sqlite")));
    service.open_sqlite_for_test("numbers", "数字", &database).await.unwrap();
    let session = service.catalog_session("numbers").unwrap();
    let driver = exec::LiveDriver::attach(session, "sqlite", "main", service.cancel_transport("numbers").unwrap(), None).await.unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let rows = driver.run("SELECT avg(price), price * 2, price, label FROM t ORDER BY id", 10, &cancel).await.outcome.unwrap();
    assert_eq!(rows.rows[0][0], Some("2".to_owned()), "avg() 是浮点结果：{:?}", rows.rows);
    let rows = driver.run("SELECT price * 2, price, label FROM t ORDER BY id", 10, &cancel).await.outcome.unwrap();
    assert_eq!(rows.rows[0][0], Some("3".to_owned()));
    assert_eq!(rows.rows[1][1], Some("2.5".to_owned()));
    assert_eq!(rows.rows[1][2], Some("42".to_owned()), "TEXT 列里的数字按实际值读出");
    let _ = std::fs::remove_dir_all(&dir);
}
