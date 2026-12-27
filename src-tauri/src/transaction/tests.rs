//! 事务核心模型的单元测试：状态与代次、控制语句分类、保存点、隔离、隐式提交与未知结果。
//!
//! 这里的方言只用于验证接口边界（引用方式、能力表、分类词汇）；真实 SQL 由各适配器在后续任务提供。

use super::dialect::{
AbortedRecovery, ControlMatch, ControlSql, ControlSyntax, DuplicateBegin,
    ImplicitCommitSupport, SettingChange, SettingOption, SettingSupport,
    TransactionCapabilities, TransactionDialect, READ_COMMITTED, READ_ONLY, READ_UNCOMMITTED,
    READ_WRITE, REPEATABLE_READ, SERIALIZABLE, SNAPSHOT,
};
use super::model::{
    ControlOutcome, ControlStatement, PendingControl, SavepointName, StatementFailure,
    StatementOutcome, TransactionEffect, TransactionError, TransactionMachine, TransactionProbe,
    TransactionState, UnknownReason, UnknownResolution,
};

const READ_UNCOMMITTED_OPTION: SettingOption = SettingOption {
    id: READ_UNCOMMITTED,
    label: "Read uncommitted",
};
const READ_COMMITTED_OPTION: SettingOption = SettingOption {
    id: READ_COMMITTED,
    label: "Read committed",
};
const REPEATABLE_READ_OPTION: SettingOption = SettingOption {
    id: REPEATABLE_READ,
    label: "Repeatable read",
};
const SERIALIZABLE_OPTION: SettingOption = SettingOption {
    id: SERIALIZABLE,
    label: "Serializable",
};
const SNAPSHOT_OPTION: SettingOption = SettingOption {
    id: SNAPSHOT,
    label: "Snapshot",
};
const READ_ONLY_OPTION: SettingOption = SettingOption {
    id: READ_ONLY,
    label: "Read only",
};
const READ_WRITE_OPTION: SettingOption = SettingOption {
    id: READ_WRITE,
    label: "Read write",
};
const DEFERRED_OPTION: SettingOption = SettingOption {
    id: "deferred",
    label: "Deferred",
};
const IMMEDIATE_OPTION: SettingOption = SettingOption {
    id: "immediate",
    label: "Immediate",
};
const EXCLUSIVE_OPTION: SettingOption = SettingOption {
    id: "exclusive",
    label: "Exclusive",
};

const NO_MODE: SettingSupport = SettingSupport {
    options: &[],
    change: SettingChange::Unsupported,
};
const STANDARD_LEVELS: SettingSupport = SettingSupport {
    options: &[
        READ_UNCOMMITTED_OPTION,
        READ_COMMITTED_OPTION,
        REPEATABLE_READ_OPTION,
        SERIALIZABLE_OPTION,
    ],
    change: SettingChange::WhileIdle,
};

/// 标识符引用方式：各引擎保存点名称的写法不同。
#[derive(Debug, Clone, Copy)]
enum Quote {
    Double,
    Backtick,
    Bracket,
}

impl Quote {
    fn apply(self, name: &str) -> String {
        match self {
            Self::Double => format!("\"{}\"", name.replace('"', "\"\"")),
            Self::Backtick => format!("`{}`", name.replace('`', "``")),
            Self::Bracket => format!("[{}]", name.replace(']', "]]")),
        }
    }
}

/// 保存点语句写法：标准 SQL 与 T-SQL 不能互相替代。
#[derive(Debug, Clone, Copy)]
enum SavepointStyle {
    Standard,
    Transact,
}

/// 测试用方言：按能力表与词汇表提供 SQL，不代表任何适配器的最终实现。
#[derive(Debug, Clone, Copy)]
struct TestDialect {
    capabilities: TransactionCapabilities,
    syntax: ControlSyntax,
    quote: Quote,
    savepoint: SavepointStyle,
}

impl TestDialect {
    fn new(
        capabilities: TransactionCapabilities,
        syntax: ControlSyntax,
        quote: Quote,
        savepoint: SavepointStyle,
    ) -> Self {
        Self {
            capabilities,
            syntax,
            quote,
            savepoint,
        }
    }
}

impl TransactionDialect for TestDialect {
    fn capabilities(&self) -> TransactionCapabilities {
        self.capabilities
    }

    fn syntax(&self) -> ControlSyntax {
        self.syntax
    }

    fn quote_identifier(&self, name: &str) -> String {
        self.quote.apply(name)
    }

    fn begin_sql(&self, mode: Option<&str>) -> String {
        match mode {
            Some(mode) => format!("BEGIN {}", mode.to_ascii_uppercase()),
            None => "BEGIN".to_owned(),
        }
    }

    fn commit_sql(&self, chain: bool) -> String {
        if chain {
            "COMMIT AND CHAIN".to_owned()
        } else {
            "COMMIT".to_owned()
        }
    }

    fn rollback_sql(&self, chain: bool) -> String {
        if chain {
            "ROLLBACK AND CHAIN".to_owned()
        } else {
            "ROLLBACK".to_owned()
        }
    }

    fn savepoint_sql(&self, name: &SavepointName) -> String {
        match self.savepoint {
            SavepointStyle::Standard => {
                format!("SAVEPOINT {}", self.quote_identifier(name.as_str()))
            }
            SavepointStyle::Transact => {
                format!("SAVE TRANSACTION {}", self.quote_identifier(name.as_str()))
            }
        }
    }

    fn rollback_to_savepoint_sql(&self, name: &SavepointName) -> String {
        match self.savepoint {
            SavepointStyle::Standard => format!(
                "ROLLBACK TO SAVEPOINT {}",
                self.quote_identifier(name.as_str())
            ),
            SavepointStyle::Transact => format!(
                "ROLLBACK TRANSACTION {}",
                self.quote_identifier(name.as_str())
            ),
        }
    }

    fn isolation_sql(&self, level: Option<&str>) -> ControlSql {
        let level = match level {
            Some(level) => level.replace('_', " ").to_ascii_uppercase(),
            None => "DEFAULT".to_owned(),
        };
        ControlSql::Statement(format!(
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL {level}"
        ))
    }

    fn mode_sql(&self, mode: Option<&str>) -> ControlSql {
        match mode {
            Some(READ_ONLY) => ControlSql::Statement("SET TRANSACTION READ ONLY".to_owned()),
            Some(READ_WRITE) => ControlSql::Statement("SET TRANSACTION READ WRITE".to_owned()),
            Some(_) => ControlSql::Unsupported,
            None => ControlSql::NoStatement,
        }
    }
}

fn postgres_dialect() -> TestDialect {
    TestDialect::new(
        TransactionCapabilities {
            explicit_control: true,
            savepoints: true,
            release_savepoint: true,
            chained_transactions: true,
            duplicate_begin: DuplicateBegin::Ignored,
            aborted: AbortedRecovery::SavepointRecovery,
            isolation: STANDARD_LEVELS,
            mode: SettingSupport {
                options: &[READ_ONLY_OPTION, READ_WRITE_OPTION],
                change: SettingChange::WhileIdle,
            },
            implicit_commit: ImplicitCommitSupport::NotApplicable,
        },
        ControlSyntax {
            bare_begin: true,
            start_transaction: true,
            end_commits: true,
            abort_rolls_back: true,
            chained: true,
            begin_modes: &[],
            rollback_transaction_name: false,
            save_transaction: false,
            hash_comments: false,
            identifier_quotes: &[('"', '"')],
        },
        Quote::Double,
        SavepointStyle::Standard,
    )
}

fn mysql_dialect() -> TestDialect {
    TestDialect::new(
        TransactionCapabilities {
            explicit_control: true,
            savepoints: true,
            release_savepoint: true,
            chained_transactions: true,
            // BEGIN/START TRANSACTION 会隐式提交旧事务。
            duplicate_begin: DuplicateBegin::EndsPrevious,
            aborted: AbortedRecovery::NotApplicable,
            isolation: STANDARD_LEVELS,
            mode: SettingSupport {
                options: &[READ_ONLY_OPTION, READ_WRITE_OPTION],
                change: SettingChange::WhileIdle,
            },
            implicit_commit: ImplicitCommitSupport::MysqlFamily,
        },
        ControlSyntax {
            bare_begin: true,
            start_transaction: true,
            end_commits: false,
            abort_rolls_back: false,
            chained: true,
            begin_modes: &[],
            rollback_transaction_name: false,
            save_transaction: false,
            hash_comments: true,
            identifier_quotes: &[('"', '"'), ('`', '`')],
        },
        Quote::Backtick,
        SavepointStyle::Standard,
    )
}

fn sqlite_dialect() -> TestDialect {
    TestDialect::new(
        TransactionCapabilities {
            explicit_control: true,
            savepoints: true,
            release_savepoint: true,
            chained_transactions: false,
            duplicate_begin: DuplicateBegin::Rejected,
            aborted: AbortedRecovery::NotApplicable,
            isolation: SettingSupport {
                options: &[READ_UNCOMMITTED_OPTION, SERIALIZABLE_OPTION],
                change: SettingChange::WhileIdle,
            },
            mode: SettingSupport {
                options: &[DEFERRED_OPTION, IMMEDIATE_OPTION, EXCLUSIVE_OPTION],
                change: SettingChange::WhileIdle,
            },
            implicit_commit: ImplicitCommitSupport::NotApplicable,
        },
        ControlSyntax {
            bare_begin: true,
            start_transaction: false,
            end_commits: true,
            abort_rolls_back: false,
            chained: false,
            begin_modes: &["deferred", "immediate", "exclusive"],
            rollback_transaction_name: false,
            save_transaction: false,
            hash_comments: false,
            identifier_quotes: &[('"', '"'), ('`', '`'), ('[', ']')],
        },
        Quote::Double,
        SavepointStyle::Standard,
    )
}

fn sqlserver_dialect() -> TestDialect {
    TestDialect::new(
        TransactionCapabilities {
            explicit_control: true,
            savepoints: true,
            release_savepoint: false,
            chained_transactions: false,
            // 嵌套 BEGIN 只增 @@TRANCOUNT。
            duplicate_begin: DuplicateBegin::Nests,
            // XACT_STATE() = -1：只能整体回滚。
            aborted: AbortedRecovery::RollbackOnly,
            isolation: SettingSupport {
                options: &[
                    READ_UNCOMMITTED_OPTION,
                    READ_COMMITTED_OPTION,
                    REPEATABLE_READ_OPTION,
                    SERIALIZABLE_OPTION,
                    SNAPSHOT_OPTION,
                ],
                change: SettingChange::AnyTime,
            },
            mode: NO_MODE,
            implicit_commit: ImplicitCommitSupport::NotApplicable,
        },
        ControlSyntax {
            bare_begin: false,
            start_transaction: false,
            end_commits: false,
            abort_rolls_back: false,
            chained: false,
            begin_modes: &[],
            rollback_transaction_name: true,
            save_transaction: true,
            hash_comments: false,
            identifier_quotes: &[('"', '"'), ('[', ']')],
        },
        Quote::Bracket,
        SavepointStyle::Transact,
    )
}

fn unsupported_dialect() -> TestDialect {
    TestDialect::new(
        TransactionCapabilities::UNSUPPORTED,
        ControlSyntax::STANDARD,
        Quote::Double,
        SavepointStyle::Standard,
    )
}

fn caps_without_savepoints() -> TransactionCapabilities {
    let mut capabilities = postgres_dialect().capabilities();
    capabilities.savepoints = false;
    capabilities.release_savepoint = false;
    capabilities
}

fn caps_without_settings() -> TransactionCapabilities {
    let mut capabilities = postgres_dialect().capabilities();
    capabilities.isolation = SettingSupport::NONE;
    capabilities
}

/// PostgreSQL 的“忽略重复开始”加上 MySQL/MariaDB 的隐式提交能力：
/// 只用于验证模型在 Ignored BEGIN 之后遇到隐式提交时的身份判断。
fn caps_with_ignored_begin_and_implicit_commit() -> TransactionCapabilities {
    let mut capabilities = mysql_dialect().capabilities();
    capabilities.duplicate_begin = DuplicateBegin::Ignored;
    capabilities
}

fn machine(capabilities: TransactionCapabilities) -> TransactionMachine {
    TransactionMachine::new("conn-1", capabilities)
}

fn machine_for(dialect: &TestDialect) -> TransactionMachine {
    machine(dialect.capabilities())
}

fn postgres_machine() -> TransactionMachine {
    machine_for(&postgres_dialect())
}

fn mysql_machine() -> TransactionMachine {
    machine_for(&mysql_dialect())
}

fn begin() -> ControlStatement {
    ControlStatement::Begin { mode: None }
}

fn begin_with(mode: &str) -> ControlStatement {
    ControlStatement::Begin {
        mode: Some(mode.to_owned()),
    }
}

fn commit() -> ControlStatement {
    ControlStatement::Commit { chain: false }
}

fn rollback() -> ControlStatement {
    ControlStatement::Rollback { chain: false }
}

fn savepoint(name: &str) -> ControlStatement {
    ControlStatement::Savepoint(SavepointName::parse(name).unwrap())
}

fn rollback_to(name: &str) -> ControlStatement {
    ControlStatement::RollbackToSavepoint(SavepointName::parse(name).unwrap())
}

fn release(name: &str) -> ControlStatement {
    ControlStatement::ReleaseSavepoint(SavepointName::parse(name).unwrap())
}

fn isolation(level: Option<&str>) -> ControlStatement {
    ControlStatement::SetIsolation {
        level: level.map(str::to_owned),
    }
}

fn control(statement: ControlStatement) -> ControlMatch {
    ControlMatch::Control(statement)
}

fn confirmed(machine: &mut TransactionMachine, statement: &ControlStatement) -> TransactionEffect {
    machine
        .acknowledge(statement, ControlOutcome::Confirmed)
        .expect("数据库确认的控制语句")
}

fn started(capabilities: TransactionCapabilities) -> TransactionMachine {
    let mut machine = machine(capabilities);
    confirmed(&mut machine, &begin());
    machine
}

/// 一条完整事务：开始、保存点、回滚到保存点、提交。用于验证代次可重复。
fn committed_scenario() -> TransactionMachine {
    let mut machine = postgres_machine();
    assert_eq!(machine.state(), TransactionState::Idle);
    confirmed(&mut machine, &begin());
    confirmed(&mut machine, &savepoint("before-update"));
    machine
        .acknowledge(&rollback_to("before-update"), ControlOutcome::Confirmed)
        .unwrap();
    confirmed(&mut machine, &commit());
    machine
}

#[test]
fn transaction_generations_and_savepoint_revisions() {
    {
        let first = committed_scenario();
        let second = committed_scenario();
        assert_eq!(
            first.snapshot(),
            second.snapshot(),
            "同一操作序列产生同一快照"
        );
        assert_eq!(first.snapshot().state, TransactionState::Idle);
        assert_eq!(first.snapshot().generation, 2, "开始与提交各推进一次代次");
        assert!(first.snapshot().revision > first.snapshot().generation);
        assert_eq!(first.snapshot().last_effect, TransactionEffect::Committed);
        assert_eq!(first.snapshot().savepoints, Vec::<SavepointName>::new());
        assert_eq!(first.snapshot().depth, Some(0));
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        let generation = machine.snapshot().generation;
        let revision = machine.snapshot().revision;
        assert_eq!(
            confirmed(&mut machine, &savepoint("sp")),
            TransactionEffect::StillActive
        );
        assert_eq!(
            machine.snapshot().generation,
            generation,
            "保存点不改变事务身份"
        );
        assert!(machine.snapshot().revision > revision);
        assert_eq!(machine.state(), TransactionState::Active);
    }
}

#[test]
fn duplicate_begin_follows_dialect_rules() {
    {
        // MySQL/MariaDB 的重复开始会隐式提交旧事务：允许下发，但结果必须报告隐式提交。
        let mysql = started(mysql_dialect().capabilities());
        assert_eq!(mysql.precheck(&begin()), Ok(()));
        // 其余方言的重复开始只会被忽略、拒绝或增加层数：界面先引导到保存点。
        for capabilities in [
            postgres_dialect().capabilities(),
            sqlite_dialect().capabilities(),
            sqlserver_dialect().capabilities(),
        ] {
            let machine = started(capabilities);
            assert_eq!(
                machine.precheck(&begin()),
                Err(TransactionError::AlreadyActive)
            );
            assert_eq!(machine.state(), TransactionState::Active, "预检不改变状态");
        }
    }
    {
        // MySQL/MariaDB：旧事务被隐式提交，新事务开始；旧保存点不再有效。
        let mut mysql = started(mysql_dialect().capabilities());
        confirmed(&mut mysql, &savepoint("sp"));
        let generation = mysql.snapshot().generation;
        assert_eq!(
            confirmed(&mut mysql, &begin()),
            TransactionEffect::ImplicitCommit
        );
        assert_eq!(mysql.state(), TransactionState::Active);
        assert_eq!(mysql.snapshot().generation, generation + 1);
        assert_eq!(mysql.snapshot().depth, Some(1));
        assert!(mysql.snapshot().savepoints.is_empty());

        // PostgreSQL：警告并忽略，事务身份与保存点都不变。
        let mut postgres = started(postgres_dialect().capabilities());
        confirmed(&mut postgres, &savepoint("sp"));
        let generation = postgres.snapshot().generation;
        assert_eq!(
            confirmed(&mut postgres, &begin()),
            TransactionEffect::StillActive
        );
        assert_eq!(postgres.state(), TransactionState::Active);
        assert_eq!(postgres.snapshot().generation, generation);
        assert_eq!(postgres.snapshot().savepoints.len(), 1);

        // SQL Server：层数加一，一次提交不结束外层事务。
        let mut sqlserver = started(sqlserver_dialect().capabilities());
        assert_eq!(
            confirmed(&mut sqlserver, &begin()),
            TransactionEffect::StillActive
        );
        assert_eq!(sqlserver.snapshot().depth, Some(2));
        assert_eq!(
            confirmed(&mut sqlserver, &commit()),
            TransactionEffect::StillActive
        );
        assert_eq!(
            sqlserver.state(),
            TransactionState::Active,
            "嵌套事务的第一层提交不结束事务"
        );
        assert_eq!(sqlserver.snapshot().depth, Some(1));
        assert_eq!(
            confirmed(&mut sqlserver, &commit()),
            TransactionEffect::Committed
        );
        assert_eq!(sqlserver.state(), TransactionState::Idle);
        assert_eq!(sqlserver.snapshot().depth, Some(0));

        // 方言声明拒绝重复开始，数据库却确认成功：无法解释，按未知处理。
        let mut sqlite = started(sqlite_dialect().capabilities());
        assert_eq!(confirmed(&mut sqlite, &begin()), TransactionEffect::Unknown);
        assert_eq!(sqlite.state(), TransactionState::Unknown);
        assert!(sqlite.snapshot().unresolved.is_some());
    }
}

#[test]
fn lost_control_results_need_explicit_confirmation() {
    {
        let mut machine = started(postgres_dialect().capabilities());
        assert_eq!(
            machine.acknowledge(
                &rollback(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed)
            ),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Unknown);
        assert_eq!(
            machine
                .snapshot()
                .unresolved
                .as_ref()
                .map(|record| record.pending),
            Some(PendingControl::Rollback)
        );

        // 若 ROLLBACK 实际已在服务器成功，这条 COMMIT 只是 warning / no-op：不能报告已提交。
        assert_eq!(
            machine.acknowledge(&commit(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Idle, "事务确实结束了");
        let unresolved = machine.snapshot().unresolved.as_ref().expect("结局仍未知");
        assert_eq!(unresolved.pending, PendingControl::Rollback);
        // 独立核对给出结论后才关闭。
        assert!(machine
            .resolve_unknown(UnknownResolution::RolledBack)
            .is_some());
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        machine
            .acknowledge(
                &commit(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        assert_eq!(
            machine
                .snapshot()
                .unresolved
                .as_ref()
                .map(|record| record.pending),
            Some(PendingControl::Commit)
        );
        // 方向一致（丢失的也是一次提交）：这次成功可以确认事务已提交。
        assert_eq!(
            machine.acknowledge(&commit(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Committed)
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        assert!(machine.snapshot().unresolved.is_none());
    }
    {
        let mut machine = started(mysql_dialect().capabilities());
        machine
            .acknowledge(
                &rollback(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        // 若回滚已在服务器成功，这条 DDL 没有可隐式提交的事务。
        assert_eq!(
            machine.observe_implicit_commit(),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        assert!(machine.snapshot().unresolved.is_some());

        // 丢失的是提交时，隐式提交可以确认结局。
        let mut machine = started(mysql_dialect().capabilities());
        machine
            .acknowledge(
                &commit(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        assert_eq!(
            machine.observe_implicit_commit(),
            Ok(TransactionEffect::ImplicitCommit)
        );
        assert!(machine.snapshot().unresolved.is_none());
    }
}

#[test]
fn nested_transaction_depth_needs_verified_control() {
    {
        let mut machine = started(sqlserver_dialect().capabilities());
        confirmed(&mut machine, &begin());
        assert_eq!(machine.snapshot().depth, Some(2));
        assert_eq!(
            confirmed(&mut machine, &rollback()),
            TransactionEffect::RolledBack
        );
        assert_eq!(
            machine.state(),
            TransactionState::Idle,
            "T-SQL 的回滚结束所有嵌套层"
        );
        assert_eq!(machine.snapshot().depth, Some(0));
    }
    {
        // @@TRANCOUNT = 2，随后丢失一次语句结果进入未知。
        let mut machine = started(sqlserver_dialect().capabilities());
        confirmed(&mut machine, &begin());
        assert_eq!(machine.snapshot().depth, Some(2));
        machine.observe_statement(StatementOutcome::Failed(StatementFailure::ConnectionLost));
        assert_eq!(machine.state(), TransactionState::Unknown);
        assert_eq!(
            machine.snapshot().depth,
            Some(2),
            "普通语句丢失不改变已知层数"
        );
        assert!(machine.snapshot().unresolved.is_some());

        // 这次 COMMIT 只把 @@TRANCOUNT 从 2 降到 1：事务仍活动，不得报告提交成功。
        assert_eq!(
            machine.acknowledge(&commit(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::StillActive)
        );
        assert_eq!(
            machine.state(),
            TransactionState::Unknown,
            "外层事务仍未结束，未知记录不能关闭"
        );
        assert_eq!(machine.snapshot().depth, Some(1));
        assert!(
            machine.snapshot().unresolved.is_some(),
            "事务未结束时未知记录保留"
        );

        // 第二次提交确实结束了事务，但丢失的是普通语句结果（方向不明）：结局仍无法确认。
        assert_eq!(
            machine.acknowledge(&commit(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        assert_eq!(machine.snapshot().depth, Some(0));
        assert!(
            machine.snapshot().unresolved.is_some(),
            "方向不明的未知仍须独立核对"
        );
        assert!(machine
            .resolve_unknown(UnknownResolution::Committed)
            .is_some());
    }
    {
        let mut machine = started(sqlserver_dialect().capabilities());
        machine.observe_statement(StatementOutcome::Failed(StatementFailure::ConnectionLost));
        assert_eq!(machine.state(), TransactionState::Unknown);
        assert_eq!(machine.snapshot().depth, Some(1));

        // 确认执行的嵌套 BEGIN 让 @@TRANCOUNT 无法核实：保持未知，不重置为单一层。
        assert_eq!(
            confirmed(&mut machine, &begin()),
            TransactionEffect::Unknown
        );
        assert_eq!(machine.state(), TransactionState::Unknown);
        assert_eq!(
            machine.snapshot().depth,
            None,
            "层数无法确认，必须由探针核对"
        );
        assert!(machine.snapshot().unresolved.is_some());

        // 层数不明时一次 COMMIT 不足以宣称事务结束。
        assert_eq!(
            machine.acknowledge(&commit(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Unknown);
        assert!(machine.snapshot().unresolved.is_some());

        // 探针确认没有事务后才回到 Idle，且未知记录仍需独立核对。
        assert_eq!(
            machine.observe_probe(TransactionProbe::Idle),
            TransactionEffect::Unknown
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        assert!(machine.snapshot().unresolved.is_some());
    }
}

#[test]
fn ambiguous_begin_survives_a_later_probe_and_never_fakes_a_commit() {
    // PostgreSQL：Ignored BEGIN 之后，探针只能证明“有活动事务”，不能证明它就是旧未知事务。
    let mut machine = started(postgres_dialect().capabilities());
    machine
        .acknowledge(
            &rollback(),
            ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
        )
        .unwrap();
    assert_eq!(
        confirmed(&mut machine, &begin()),
        TransactionEffect::StillActive
    );
    assert_eq!(
        machine.observe_probe(TransactionProbe::Active { depth: 1 }),
        TransactionEffect::StillActive
    );
    assert_eq!(machine.state(), TransactionState::Active);
    let record = machine
        .snapshot()
        .unresolved
        .as_ref()
        .expect("旧事务未知记录仍在");
    assert!(record.identity_ambiguous, "重复 BEGIN 留下身份歧义");
    assert!(!record.identity_confirmed, "歧义不能被普通探针消除");

    assert_eq!(
        machine.acknowledge(&commit(), ControlOutcome::Confirmed),
        Ok(TransactionEffect::Unknown)
    );
    assert_eq!(machine.state(), TransactionState::Idle);
    assert!(
        machine.snapshot().unresolved.is_some(),
        "只有独立核对能关闭"
    );
    assert!(machine
        .resolve_unknown(UnknownResolution::RolledBack)
        .is_some());

    // 隐式提交同样不得清记录。
    let mut machine =
        TransactionMachine::new("conn-1", caps_with_ignored_begin_and_implicit_commit());
    confirmed(&mut machine, &begin());
    machine
        .acknowledge(
            &rollback(),
            ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
        )
        .unwrap();
    assert_eq!(
        confirmed(&mut machine, &begin()),
        TransactionEffect::StillActive
    );
    assert_eq!(
        machine.observe_probe(TransactionProbe::Active { depth: 1 }),
        TransactionEffect::StillActive
    );
    assert_eq!(
        machine.observe_implicit_commit(),
        Ok(TransactionEffect::Unknown)
    );
    assert_eq!(machine.state(), TransactionState::Idle);
    assert!(machine.snapshot().unresolved.is_some());

    // SQL Server 的 Nests 重复 BEGIN 同样留下身份歧义。
    let mut machine = started(sqlserver_dialect().capabilities());
    machine
        .acknowledge(
            &rollback(),
            ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
        )
        .unwrap();
    assert_eq!(
        confirmed(&mut machine, &begin()),
        TransactionEffect::Unknown
    );
    assert_eq!(
        machine.observe_probe(TransactionProbe::Active { depth: 1 }),
        TransactionEffect::StillActive
    );
    assert!(machine
        .snapshot()
        .unresolved
        .as_ref()
        .is_some_and(|record| record.identity_ambiguous));
    assert_eq!(
        machine.acknowledge(&commit(), ControlOutcome::Confirmed),
        Ok(TransactionEffect::Unknown)
    );
    assert_eq!(machine.state(), TransactionState::Idle);
    assert!(machine.snapshot().unresolved.is_some());

    // 歧义记录进入 Aborted 后仍不能被状态探针确认。
    let mut machine = started(postgres_dialect().capabilities());
    machine
        .acknowledge(
            &rollback(),
            ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
        )
        .unwrap();
    confirmed(&mut machine, &begin());
    machine.observe_statement(StatementOutcome::Failed(
        StatementFailure::TransactionAborted,
    ));
    assert_eq!(machine.state(), TransactionState::Aborted);
    assert!(machine
        .snapshot()
        .unresolved
        .as_ref()
        .is_some_and(|record| record.identity_ambiguous));
    assert_eq!(
        machine.observe_probe(TransactionProbe::Aborted),
        TransactionEffect::Aborted
    );
    assert!(!machine
        .snapshot()
        .unresolved
        .as_ref()
        .is_some_and(|record| record.identity_confirmed));
    assert_eq!(
        machine.acknowledge(&rollback(), ControlOutcome::Confirmed),
        Ok(TransactionEffect::Unknown)
    );
    assert_eq!(machine.state(), TransactionState::Idle);
    assert!(machine.snapshot().unresolved.is_some());
}

#[test]
fn ambiguous_controls_never_infer_a_commit() {
    {
        // MySQL/MariaDB：丢失 ROLLBACK → BEGIN 开了新事务（旧记录保留为歧义）→ 再次丢失提交。
        let mut machine = started(mysql_dialect().capabilities());
        machine
            .acknowledge(
                &rollback(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        assert_eq!(
            confirmed(&mut machine, &begin()),
            TransactionEffect::Unknown
        );
        assert_eq!(machine.state(), TransactionState::Active);
        assert!(machine
            .snapshot()
            .unresolved
            .as_ref()
            .is_some_and(|record| record.identity_ambiguous));
        machine
            .acknowledge(
                &commit(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        assert!(machine
            .snapshot()
            .unresolved
            .as_ref()
            .is_some_and(|record| record.identity_ambiguous));
        assert_eq!(
            machine.acknowledge(&commit(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        assert!(machine.snapshot().unresolved.is_some());
        assert!(machine
            .resolve_unknown(UnknownResolution::RolledBack)
            .is_some());

        // 未知状态下方向虽一致（pending = Commit），歧义未解除时再次 BEGIN 也不能关闭记录。
        let mut machine = started(mysql_dialect().capabilities());
        machine
            .acknowledge(
                &rollback(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        confirmed(&mut machine, &begin());
        machine
            .acknowledge(
                &commit(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        assert_eq!(
            machine
                .snapshot()
                .unresolved
                .as_ref()
                .map(|record| record.pending),
            Some(PendingControl::Commit)
        );
        assert_eq!(
            confirmed(&mut machine, &begin()),
            TransactionEffect::Unknown
        );
        assert_eq!(machine.state(), TransactionState::Active);
        assert!(machine.snapshot().unresolved.is_some());
    }
    {
        // 丢失 COMMIT 后又丢失 ROLLBACK：方向不再唯一，任何同向确认都不能宣称结局。
        let mut machine = started(postgres_dialect().capabilities());
        machine
            .acknowledge(
                &commit(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        assert_eq!(
            machine
                .snapshot()
                .unresolved
                .as_ref()
                .map(|record| record.pending),
            Some(PendingControl::Commit)
        );
        machine
            .acknowledge(
                &rollback(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        assert_eq!(
            machine
                .snapshot()
                .unresolved
                .as_ref()
                .map(|record| record.pending),
            Some(PendingControl::Other),
            "相反方向的丢失让方向无法确定"
        );
        assert_eq!(
            machine.acknowledge(&commit(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        assert!(machine.snapshot().unresolved.is_some());

        // 镜像序列不会误报回滚。
        let mut machine = started(postgres_dialect().capabilities());
        machine
            .acknowledge(
                &rollback(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        machine
            .acknowledge(
                &commit(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        assert_eq!(
            machine
                .snapshot()
                .unresolved
                .as_ref()
                .map(|record| record.pending),
            Some(PendingControl::Other)
        );
        assert_eq!(
            machine.acknowledge(&rollback(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unknown)
        );
        assert!(machine.snapshot().unresolved.is_some());

        // 未知期间再丢失一条普通语句（方向不明）也降级方向。
        let mut machine = started(postgres_dialect().capabilities());
        machine
            .acknowledge(
                &commit(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        machine.observe_statement(StatementOutcome::Failed(StatementFailure::ConnectionLost));
        assert_eq!(
            machine
                .snapshot()
                .unresolved
                .as_ref()
                .map(|record| record.pending),
            Some(PendingControl::Other)
        );
        assert!(machine
            .snapshot()
            .unresolved
            .as_ref()
            .is_some_and(|record| !record.identity_confirmed));
        assert_eq!(
            machine.acknowledge(&commit(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unknown)
        );
    }
}

#[test]
fn manual_and_button_controls_follow_dialect_syntax() {
    {
        let dialect = postgres_dialect();
        let mut machine = machine(dialect.capabilities());
        // 手写 BEGIN：先分类，再按数据库确认结果推进。
        let ControlMatch::Control(statement) = dialect.classify_control("BEGIN") else {
            panic!("BEGIN 应识别为开始事务")
        };
        assert_eq!(statement, begin());
        assert_eq!(
            confirmed(&mut machine, &statement),
            TransactionEffect::Began
        );
        // 按钮提交与手写提交使用同一入口与同一状态。
        assert_eq!(
            confirmed(&mut machine, &commit()),
            TransactionEffect::Committed
        );
        let ControlMatch::Control(statement) = dialect.classify_control("ROLLBACK") else {
            panic!("ROLLBACK 应识别为回滚")
        };
        assert_eq!(statement, rollback());
        assert_eq!(
            machine.acknowledge(&statement, ControlOutcome::Confirmed),
            Err(TransactionError::NoActiveTransaction)
        );
    }
    {
        let postgres = postgres_dialect();
        // 多条语句：调用方应先切分，这里必须明确拒绝而不是把整段当成一条控制语句。
        assert_eq!(
            postgres.classify_control("COMMIT;SELECT 1"),
            ControlMatch::Ambiguous
        );
        assert_eq!(
            postgres.classify_control("BEGIN; COMMIT"),
            ControlMatch::Ambiguous
        );
        assert_eq!(
            postgres.classify_control("SAVEPOINT sp; COMMIT"),
            ControlMatch::Ambiguous
        );
        // 空语句与重复结尾分号仍是同一条语句。
        assert_eq!(postgres.classify_control("COMMIT;;"), control(commit()));
        assert_eq!(postgres.classify_control("COMMIT ; ; "), control(commit()));
        assert_eq!(postgres.classify_control("; COMMIT"), control(commit()));
        assert_eq!(postgres.classify_control(";; ;"), ControlMatch::Ordinary);
        assert_eq!(postgres.classify_control(""), ControlMatch::Ordinary);
        // dollar-quote 里的分号不是语句分隔符（PostgreSQL）。
        assert_eq!(
            postgres.classify_control("SELECT $$a;b$$"),
            ControlMatch::Ordinary
        );
        assert_eq!(
            postgres.classify_control("DO $$BEGIN COMMIT; END$$"),
            ControlMatch::Ordinary
        );
        assert_eq!(
            postgres.classify_control("SELECT 1; COMMIT"),
            ControlMatch::Ambiguous,
            "真正的多条语句仍按未知处理"
        );
        // 多条语句同样不会推进状态。
        let machine = started(postgres_dialect().capabilities());
        let before = machine.snapshot().clone();
        assert_eq!(
            postgres.classify_control("COMMIT;SELECT 1"),
            ControlMatch::Ambiguous
        );
        assert_eq!(machine.snapshot(), &before);
    }
}

#[test]
fn manual_control_is_classified_by_dialect_syntax() {
    let postgres = postgres_dialect();
    assert_eq!(postgres.classify_control("BEGIN"), control(begin()));
    assert_eq!(
        postgres.classify_control("  begin work  "),
        control(begin())
    );
    assert_eq!(
        postgres.classify_control("START TRANSACTION"),
        control(begin())
    );
    assert_eq!(postgres.classify_control("END"), control(commit()));
    assert_eq!(postgres.classify_control("ABORT"), control(rollback()));
    assert_eq!(
        postgres.classify_control("COMMIT AND CHAIN"),
        control(ControlStatement::Commit { chain: true })
    );
    assert_eq!(
        postgres.classify_control("-- 提交\nCOMMIT;"),
        control(commit())
    );
    assert_eq!(
        postgres.classify_control("COMMIT /* done */"),
        control(commit())
    );
    assert_eq!(
        postgres.classify_control("SAVEPOINT \"sp one\""),
        control(savepoint("sp one"))
    );
    assert_eq!(
        postgres.classify_control("ROLLBACK TO SAVEPOINT sp"),
        control(rollback_to("sp"))
    );
    assert_eq!(
        postgres.classify_control("RELEASE SAVEPOINT sp"),
        control(release("sp"))
    );
    assert_eq!(
        postgres.classify_control("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"),
        control(isolation(Some(REPEATABLE_READ)))
    );
    assert_eq!(
        postgres
            .classify_control("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL DEFAULT"),
        control(isolation(None))
    );
    // 工作单元选项超出可确认范围：执行后只能按未知处理。
    assert_eq!(
        postgres.classify_control("BEGIN ISOLATION LEVEL SERIALIZABLE"),
        ControlMatch::Ambiguous
    );
    assert_eq!(
        postgres.classify_control("SELECT 1"),
        ControlMatch::Ordinary
    );

    let mysql = mysql_dialect();
    assert_eq!(
        mysql.classify_control("START TRANSACTION"),
        control(begin())
    );
    assert_eq!(mysql.classify_control("# 注释\nBEGIN"), control(begin()));
    assert_eq!(
        mysql.classify_control("END"),
        ControlMatch::Ordinary,
        "MySQL 的 END 不是提交"
    );
    assert_eq!(
        mysql.classify_control("SAVEPOINT `sp`"),
        control(savepoint("sp"))
    );
    assert_eq!(
        mysql.classify_control("ROLLBACK TO sp"),
        control(rollback_to("sp"))
    );
    assert_eq!(
        mysql.classify_control("COMMIT AND NO CHAIN"),
        control(commit())
    );
    assert_eq!(
        mysql.classify_control("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"),
        control(isolation(Some(READ_COMMITTED)))
    );
    assert_eq!(
        mysql.classify_control("SET TRANSACTION READ ONLY"),
        control(ControlStatement::SetMode {
            mode: Some(READ_ONLY.to_owned())
        })
    );
    // 改变事务边界的设置不在控制模型内。
    assert_eq!(
        mysql.classify_control("SET autocommit = 0"),
        ControlMatch::Ambiguous
    );
    assert_eq!(
        mysql.classify_control("SET @@autocommit = 1"),
        ControlMatch::Ambiguous
    );

    let sqlite = sqlite_dialect();
    assert_eq!(
        sqlite.classify_control("BEGIN IMMEDIATE"),
        control(begin_with("immediate"))
    );
    assert_eq!(
        sqlite.classify_control("BEGIN TRANSACTION"),
        control(begin())
    );
    assert_eq!(
        sqlite.classify_control("END TRANSACTION"),
        control(commit())
    );
    assert_eq!(
        sqlite.classify_control("START TRANSACTION"),
        ControlMatch::Ordinary,
        "SQLite 只认 BEGIN"
    );
    assert_eq!(
        sqlite.classify_control("COMMIT AND CHAIN"),
        ControlMatch::Ambiguous,
        "SQLite 不支持链式事务"
    );
    assert_eq!(
        sqlite.classify_control("SAVEPOINT 'sp'"),
        control(savepoint("sp"))
    );
    // `BEGIN` 后带多个模式词超出可确认范围：由调用方按未知登记。
    assert_eq!(
        sqlite.classify_control("BEGIN EXCLUSIVE TRANSACTION"),
        ControlMatch::Ambiguous
    );

    let sqlserver = sqlserver_dialect();
    assert_eq!(
        sqlserver.classify_control("BEGIN"),
        ControlMatch::Ordinary,
        "T-SQL 的 BEGIN 是块开始"
    );
    assert_eq!(
        sqlserver.classify_control("BEGIN TRY"),
        ControlMatch::Ordinary
    );
    assert_eq!(sqlserver.classify_control("BEGIN TRAN"), control(begin()));
    assert_eq!(
        sqlserver.classify_control("BEGIN TRANSACTION"),
        control(begin())
    );
    assert_eq!(sqlserver.classify_control("COMMIT TRAN"), control(commit()));
    assert_eq!(
        sqlserver.classify_control("COMMIT TRANSACTION"),
        control(commit())
    );
    assert_eq!(
        sqlserver.classify_control("ROLLBACK TRAN"),
        control(rollback())
    );
    assert_eq!(
        sqlserver.classify_control("ROLLBACK TRANSACTION"),
        control(rollback())
    );
    assert_eq!(
        sqlserver.classify_control("ROLLBACK TRANSACTION sp1"),
        control(rollback_to("sp1"))
    );
    // T-SQL 的保存点是 SAVE TRAN[SACTION] <name>，不是 SAVEPOINT。
    assert_eq!(
        sqlserver.classify_control("SAVE TRAN sp"),
        control(savepoint("sp"))
    );
    assert_eq!(
        sqlserver.classify_control("SAVE TRANSACTION [sp one]"),
        control(savepoint("sp one"))
    );
    assert_eq!(
        sqlserver.classify_control("ROLLBACK TRAN sp"),
        control(rollback_to("sp"))
    );
    assert_eq!(
        sqlserver.sql_for(&savepoint("sp")),
        ControlSql::Statement("SAVE TRANSACTION [sp]".to_owned()),
        "手写 SAVE TRAN 与按钮使用同一套 T-SQL 写法"
    );
    assert_eq!(
        sqlserver.sql_for(&rollback_to("sp")),
        ControlSql::Statement("ROLLBACK TRANSACTION [sp]".to_owned())
    );
    // @name 是变量、真实保存点名要到运行时才知道：不能登记成固定名字，更不能当成整体回滚。
    assert_eq!(
        sqlserver.classify_control("SAVE TRAN @sp"),
        ControlMatch::Ambiguous
    );
    assert_eq!(
        sqlserver.classify_control("ROLLBACK TRAN @sp"),
        ControlMatch::Ambiguous
    );
    assert_eq!(
        sqlserver.classify_control("ROLLBACK TRANSACTION sp1 extra"),
        ControlMatch::Ambiguous
    );
    assert_eq!(
        sqlserver.classify_control("SAVEPOINT [sp one]"),
        control(savepoint("sp one"))
    );
    assert_eq!(
        sqlserver.classify_control("SET TRANSACTION ISOLATION LEVEL SNAPSHOT"),
        control(isolation(Some(SNAPSHOT)))
    );
    assert_eq!(sqlserver.classify_control("END"), ControlMatch::Ordinary);
    assert_eq!(
        sqlserver.classify_control("COMMIT AND CHAIN"),
        ControlMatch::Ambiguous
    );
    // 改变事务边界的会话设置不在控制模型内：执行后由调用方按未知登记。
    assert_eq!(
        sqlserver.classify_control("SET IMPLICIT_TRANSACTIONS ON"),
        ControlMatch::Ambiguous
    );
    // SAVE TRAN 只属于 T-SQL：其他方言仍是普通语句，不会被登记成保存点。
    assert_eq!(
        postgres.classify_control("SAVE TRAN sp"),
        ControlMatch::Ordinary
    );
    assert_eq!(
        mysql.classify_control("SAVE TRAN sp"),
        ControlMatch::Ordinary
    );
}

#[test]
fn savepoint_names_and_rollback_boundaries() {
    {
        assert_eq!(SavepointName::parse("  sp  ").unwrap().as_str(), "sp");
        assert!(SavepointName::parse("   ").is_err());
        assert!(SavepointName::parse("bad\nname").is_err());
        assert_eq!(
            SavepointName::parse("   "),
            Err(TransactionError::InvalidSavepointName("   ".to_owned()))
        );

        let name = SavepointName::parse("sp one").unwrap();
        assert_eq!(
            postgres_dialect().savepoint_sql(&name),
            "SAVEPOINT \"sp one\""
        );
        assert_eq!(mysql_dialect().savepoint_sql(&name), "SAVEPOINT `sp one`");
        assert_eq!(
            sqlserver_dialect().savepoint_sql(&name),
            "SAVE TRANSACTION [sp one]",
            "T-SQL 没有 SAVEPOINT 语句"
        );
        assert_eq!(
            postgres_dialect().rollback_to_savepoint_sql(&name),
            "ROLLBACK TO SAVEPOINT \"sp one\""
        );
        assert_eq!(
            sqlserver_dialect().rollback_to_savepoint_sql(&name),
            "ROLLBACK TRANSACTION [sp one]"
        );
        let quote = SavepointName::parse("a\"b").unwrap();
        assert_eq!(
            postgres_dialect().savepoint_sql(&quote),
            "SAVEPOINT \"a\"\"b\""
        );
        assert_eq!(
            mysql_dialect().release_savepoint_sql(&name),
            ControlSql::Statement("RELEASE SAVEPOINT `sp one`".to_owned())
        );
        assert_eq!(
            sqlserver_dialect().release_savepoint_sql(&name),
            ControlSql::Unsupported,
            "SQL Server 没有释放保存点"
        );
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        confirmed(&mut machine, &savepoint("Keep"));
        assert_eq!(
            machine.acknowledge(&rollback_to("keep"), ControlOutcome::Confirmed),
            Ok(TransactionEffect::StillActive)
        );
        assert_eq!(
            machine.state(),
            TransactionState::Active,
            "大小写不同不是未知保存点"
        );
        assert_eq!(machine.snapshot().savepoints.len(), 1);
        assert_eq!(
            machine.acknowledge(&release("KEEP"), ControlOutcome::Confirmed),
            Ok(TransactionEffect::StillActive)
        );
        assert!(machine.snapshot().savepoints.is_empty());
        assert_eq!(machine.state(), TransactionState::Active);
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        confirmed(&mut machine, &savepoint("a"));
        confirmed(&mut machine, &savepoint("b"));
        assert_eq!(machine.snapshot().savepoints.len(), 2);
        let generation = machine.snapshot().generation;

        assert_eq!(
            machine.acknowledge(&rollback_to("a"), ControlOutcome::Confirmed),
            Ok(TransactionEffect::StillActive)
        );
        assert_eq!(
            machine.state(),
            TransactionState::Active,
            "回滚到保存点不结束外层事务"
        );
        assert_eq!(
            machine
                .snapshot()
                .savepoints
                .iter()
                .map(SavepointName::as_str)
                .collect::<Vec<_>>(),
            vec!["a"]
        );
        assert_eq!(
            machine.snapshot().generation,
            generation,
            "保存点回滚不改变事务代次"
        );

        // 保存点本身保留，可以再次回滚到它。
        assert_eq!(
            machine.acknowledge(&rollback_to("a"), ControlOutcome::Confirmed),
            Ok(TransactionEffect::StillActive)
        );
        assert_eq!(
            machine.acknowledge(&release("a"), ControlOutcome::Confirmed),
            Ok(TransactionEffect::StillActive)
        );
        assert!(machine.snapshot().savepoints.is_empty());
        assert_eq!(machine.state(), TransactionState::Active);

        assert_eq!(
            confirmed(&mut machine, &commit()),
            TransactionEffect::Committed
        );
        assert_eq!(machine.state(), TransactionState::Idle);
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        confirmed(&mut machine, &savepoint("a"));
        let before = machine.snapshot().clone();
        assert_eq!(
            machine.acknowledge(&rollback_to("missing"), ControlOutcome::Rejected),
            Err(TransactionError::UnknownSavepoint("missing".to_owned()))
        );
        assert_eq!(
            machine.precheck(&rollback_to("missing")),
            Err(TransactionError::UnknownSavepoint("missing".to_owned()))
        );
        assert_eq!(machine.snapshot(), &before, "不伪造部分回滚结果");
        assert_eq!(
            machine.acknowledge(&rollback_to("a"), ControlOutcome::Rejected),
            Err(TransactionError::ControlRejected)
        );
        assert_eq!(machine.snapshot(), &before);

        // 数据库确认了一个没有登记的保存点：保存点位置不可知。
        assert_eq!(
            machine.acknowledge(&rollback_to("ghost"), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Unknown);
    }
}

#[test]
fn unsupported_controls_are_refused() {
    {
        let mut machine = machine(caps_without_savepoints());
        confirmed(&mut machine, &begin());
        assert_eq!(
            machine.precheck(&savepoint("sp")),
            Err(TransactionError::SavepointsUnsupported)
        );
        assert_eq!(
            machine.acknowledge(&savepoint("sp"), ControlOutcome::Confirmed),
            Err(TransactionError::SavepointsUnsupported)
        );
        assert_eq!(
            machine.acknowledge(&rollback_to("sp"), ControlOutcome::Confirmed),
            Err(TransactionError::SavepointsUnsupported)
        );
        assert_eq!(
            machine.acknowledge(&release("sp"), ControlOutcome::Confirmed),
            Err(TransactionError::SavepointsUnsupported)
        );
        assert_eq!(machine.state(), TransactionState::Active);
    }
    {
        let mut machine = machine(TransactionCapabilities::UNSUPPORTED);
        assert_eq!(
            machine.precheck(&begin()),
            Err(TransactionError::TransactionsUnsupported)
        );
        assert_eq!(
            machine.acknowledge(&begin(), ControlOutcome::Confirmed),
            Err(TransactionError::TransactionsUnsupported)
        );
        assert_eq!(
            machine.state(),
            TransactionState::Idle,
            "不支持事务的方言不会进入活动状态"
        );
        assert_eq!(
            unsupported_dialect().sql_for(&begin()),
            ControlSql::Unsupported
        );
        assert_eq!(
            unsupported_dialect().sql_for(&commit()),
            ControlSql::Unsupported
        );
        assert_eq!(
            unsupported_dialect().sql_for(&rollback()),
            ControlSql::Unsupported
        );
    }
    {
        let mut machine = machine(sqlserver_dialect().capabilities());
        confirmed(&mut machine, &begin());
        confirmed(&mut machine, &savepoint("sp"));
        assert_eq!(
            machine.precheck(&release("sp")),
            Err(TransactionError::ReleaseSavepointUnsupported)
        );
        assert_eq!(
            machine.acknowledge(&release("sp"), ControlOutcome::Confirmed),
            Err(TransactionError::ReleaseSavepointUnsupported)
        );
        assert_eq!(
            machine
                .snapshot()
                .savepoints
                .iter()
                .map(SavepointName::as_str)
                .collect::<Vec<_>>(),
            vec!["sp"]
        );
        assert_eq!(machine.state(), TransactionState::Active);
    }
}

#[test]
fn aborted_transaction_recovery_never_fakes_success() {
    {
        let mut machine = started(postgres_dialect().capabilities());
        confirmed(&mut machine, &savepoint("keep"));
        assert_eq!(
            machine.observe_statement(StatementOutcome::Failed(
                StatementFailure::TransactionAborted
            )),
            TransactionEffect::Aborted
        );
        assert_eq!(machine.state(), TransactionState::Aborted);
        assert!(
            !machine.state().allows_statements(),
            "中止事务不能继续执行普通语句"
        );
        assert!(machine.state().needs_recovery());
        assert_eq!(
            machine.snapshot().savepoints.len(),
            1,
            "中止状态不丢弃保存点"
        );

        // 回滚到保存点后恢复使用。
        assert_eq!(machine.precheck(&rollback_to("keep")), Ok(()));
        assert_eq!(
            machine.acknowledge(&rollback_to("keep"), ControlOutcome::Confirmed),
            Ok(TransactionEffect::StillActive)
        );
        assert_eq!(machine.state(), TransactionState::Active);
        assert_eq!(
            machine.observe_statement(StatementOutcome::Succeeded),
            TransactionEffect::StillActive
        );

        // 普通失败不会自动回滚事务。
        assert_eq!(
            machine.observe_statement(StatementOutcome::Failed(
                StatementFailure::TransactionUsable
            )),
            TransactionEffect::StillActive
        );
        assert_eq!(machine.state(), TransactionState::Active);
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        assert_eq!(
            machine.observe_statement(StatementOutcome::Failed(
                StatementFailure::TransactionAborted
            )),
            TransactionEffect::Aborted
        );
        assert_eq!(
            machine.observe_statement(StatementOutcome::Succeeded),
            TransactionEffect::Unknown
        );
        assert_eq!(
            machine.state(),
            TransactionState::Unknown,
            "与数据库规则矛盾的观测不能推出可用状态"
        );
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        machine.observe_statement(StatementOutcome::Failed(
            StatementFailure::TransactionAborted,
        ));
        // PostgreSQL 中止事务里的 COMMIT 实际执行成 ROLLBACK。
        assert_eq!(
            machine.acknowledge(&commit(), ControlOutcome::RolledBack),
            Ok(TransactionEffect::RolledBack)
        );
        assert_eq!(machine.state(), TransactionState::Idle);

        let mut contradicted = started(postgres_dialect().capabilities());
        contradicted.observe_statement(StatementOutcome::Failed(
            StatementFailure::TransactionAborted,
        ));
        assert_eq!(
            contradicted.acknowledge(&commit(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(contradicted.state(), TransactionState::Unknown);
    }
}

#[test]
fn unconfirmed_transactions_survive_until_resolved() {
    {
        let mut machine = started(mysql_dialect().capabilities());
        let generation = machine.snapshot().generation;
        confirmed(&mut machine, &savepoint("sp"));
        assert_eq!(
            machine.acknowledge(
                &commit(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed)
            ),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Unknown);
        let unresolved = machine.snapshot().unresolved.clone().expect("记录旧事务");
        assert_eq!(unresolved.reason, UnknownReason::ControlUnconfirmed);
        assert_eq!(unresolved.state, TransactionState::Active);
        assert_eq!(unresolved.generation, generation);
        assert!(!machine.state().allows_statements());
        assert!(
            !TransactionEffect::Unknown.ends_transaction(),
            "未知不能显示为已提交或已回滚"
        );

        // 后续语句无法据此推进。
        assert_eq!(
            machine.observe_statement(StatementOutcome::Succeeded),
            TransactionEffect::Unknown
        );
        assert_eq!(machine.state(), TransactionState::Unknown);

        // 重连形成新会话：从 Idle 开始，旧事务信息保留。
        assert_eq!(
            machine.reconnect(UnknownReason::ConnectionLost),
            TransactionEffect::Unknown
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        assert!(machine.snapshot().savepoints.is_empty());
        assert_eq!(machine.snapshot().settings.isolation, None);
        assert_eq!(machine.snapshot().depth, Some(0));
        let unresolved = machine
            .snapshot()
            .unresolved
            .clone()
            .expect("重连后仍保留旧事务未知信息");
        assert_eq!(unresolved.state, TransactionState::Active);
        assert_eq!(unresolved.generation, generation);

        // 新事务的提交不得清除旧事务的未知信息（R10）。
        confirmed(&mut machine, &begin());
        assert_eq!(
            confirmed(&mut machine, &commit()),
            TransactionEffect::Committed
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        let unresolved = machine
            .snapshot()
            .unresolved
            .clone()
            .expect("新事务结束不清除旧未知");
        assert_eq!(unresolved.generation, generation);

        // 只有独立核对（用户确认或另一条连接的结果）能关闭未知记录。
        let resolved = machine
            .resolve_unknown(UnknownResolution::Committed)
            .expect("核对旧事务");
        assert_eq!(resolved.reason, UnknownReason::ControlUnconfirmed);
        assert_eq!(resolved.state, TransactionState::Active);
        assert!(machine.snapshot().unresolved.is_none());
        assert_eq!(
            machine.state(),
            TransactionState::Idle,
            "核对不改变已确认的会话状态"
        );
        assert_eq!(machine.snapshot().last_effect, TransactionEffect::Committed);
        assert!(
            machine
                .resolve_unknown(UnknownResolution::RolledBack)
                .is_none(),
            "没有未知记录时不做任何事"
        );
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        assert_eq!(
            machine.acknowledge(
                &rollback(),
                ControlOutcome::Unconfirmed(UnknownReason::ConnectionLost)
            ),
            Ok(TransactionEffect::Unknown)
        );
        assert_eq!(machine.state(), TransactionState::Unknown);
        assert!(machine.snapshot().unresolved.is_some());
        // 未知结果仍允许明确的回滚/提交核对路径。
        assert_eq!(machine.precheck(&rollback()), Ok(()));
        // 再次回滚并得到确认：这是对当前未知事务结局的直接观测。
        assert_eq!(
            machine.acknowledge(&rollback(), ControlOutcome::Confirmed),
            Ok(TransactionEffect::RolledBack)
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        assert!(machine.snapshot().unresolved.is_none());
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        assert_eq!(
            machine.observe_statement(StatementOutcome::Failed(StatementFailure::ConnectionLost)),
            TransactionEffect::Unknown
        );
        assert_eq!(machine.state(), TransactionState::Unknown);
        assert_eq!(
            machine
                .snapshot()
                .unresolved
                .as_ref()
                .map(|unresolved| unresolved.reason),
            Some(UnknownReason::ConnectionLost)
        );
    }
}

#[test]
fn isolation_changes_require_dialect_and_confirmation() {
    {
        let mut machine = postgres_machine();
        assert_eq!(
            machine.acknowledge(&isolation(Some(SNAPSHOT)), ControlOutcome::Confirmed),
            Err(TransactionError::IsolationUnsupported(SNAPSHOT.to_owned()))
        );
        assert_eq!(
            machine.snapshot().settings.isolation,
            None,
            "不支持的级别不静默替换"
        );

        assert_eq!(machine.precheck(&isolation(Some(READ_COMMITTED))), Ok(()));
        assert_eq!(
            machine.acknowledge(&isolation(Some(READ_COMMITTED)), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unchanged)
        );
        assert_eq!(
            machine.snapshot().settings.isolation.as_deref(),
            Some(READ_COMMITTED)
        );

        assert_eq!(
            machine.acknowledge(&isolation(None), ControlOutcome::Confirmed),
            Ok(TransactionEffect::Unchanged)
        );
        assert_eq!(
            machine.snapshot().settings.isolation,
            None,
            "恢复服务器默认"
        );

        // 方言没有这类设置时明确拒绝。
        let mut bare = TransactionMachine::new("conn-1", caps_without_settings());
        assert_eq!(
            bare.precheck(&isolation(Some(READ_COMMITTED))),
            Err(TransactionError::IsolationUnsupported(
                READ_COMMITTED.to_owned()
            ))
        );
        assert_eq!(
            bare.acknowledge(&isolation(Some(READ_COMMITTED)), ControlOutcome::Confirmed),
            Err(TransactionError::IsolationUnsupported(
                READ_COMMITTED.to_owned()
            ))
        );
        // 完全没有显式事务控制的方言：任何控制语句都按“不支持事务”拒绝。
        let mut unsupported = TransactionMachine::new("conn-1", TransactionCapabilities::UNSUPPORTED);
        assert_eq!(
            unsupported.acknowledge(&isolation(Some(READ_COMMITTED)), ControlOutcome::Confirmed),
            Err(TransactionError::TransactionsUnsupported)
        );
        assert_eq!(unsupported.state(), TransactionState::Idle);
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        let before = machine.snapshot().clone();
        assert_eq!(
            machine.precheck(&isolation(Some(SERIALIZABLE))),
            Err(TransactionError::SettingLocked("隔离级别"))
        );
        assert_eq!(
            machine.acknowledge(&isolation(Some(SERIALIZABLE)), ControlOutcome::Confirmed),
            Err(TransactionError::SettingLocked("隔离级别"))
        );
        assert_eq!(machine.snapshot(), &before, "设置失败不提交、不结束原事务");
        assert_eq!(machine.state(), TransactionState::Active);

        // 允许事务中调整的方言仍然保持事务活动。
        let mut anytime = started(sqlserver_dialect().capabilities());
        assert_eq!(
            anytime.acknowledge(&isolation(Some(SNAPSHOT)), ControlOutcome::Confirmed),
            Ok(TransactionEffect::StillActive)
        );
        assert_eq!(
            anytime.snapshot().settings.isolation.as_deref(),
            Some(SNAPSHOT)
        );
        assert_eq!(anytime.state(), TransactionState::Active);
    }
    {
        let mut machine = mysql_machine();
        assert_eq!(
            machine.acknowledge(
                &isolation(Some(READ_COMMITTED)),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed)
            ),
            Err(TransactionError::ControlUnconfirmed)
        );
        assert_eq!(machine.snapshot().settings.isolation, None);
        assert_eq!(machine.state(), TransactionState::Idle);

        assert_eq!(
            machine.acknowledge(&isolation(Some(READ_COMMITTED)), ControlOutcome::Rejected),
            Err(TransactionError::ControlRejected)
        );
        assert_eq!(machine.snapshot().settings.isolation, None);
    }
}

#[test]
fn implicit_commit_and_chaining_follow_capabilities() {
    {
        let mut machine = mysql_machine();
        confirmed(&mut machine, &begin());
        confirmed(&mut machine, &savepoint("sp"));
        assert_eq!(
            machine.observe_implicit_commit(),
            Ok(TransactionEffect::ImplicitCommit)
        );
        assert_eq!(machine.state(), TransactionState::Idle);
        assert!(
            machine.snapshot().savepoints.is_empty(),
            "隐式提交后保存点不再存在"
        );
        assert!(machine.snapshot().last_effect.ends_transaction());

        // 自动提交下没有可被隐式提交的事务，不报告隐式提交。
        assert_eq!(
            machine.observe_implicit_commit(),
            Ok(TransactionEffect::Unchanged)
        );
        assert_eq!(machine.state(), TransactionState::Idle);

        // 旧事务的未知记录不因新事务的隐式提交消失。
        let mut machine = mysql_machine();
        machine
            .acknowledge(
                &commit(),
                ControlOutcome::Unconfirmed(UnknownReason::ControlUnconfirmed),
            )
            .unwrap();
        machine.reconnect(UnknownReason::ConnectionLost);
        confirmed(&mut machine, &begin());
        confirmed(&mut machine, &savepoint("sp"));
        assert_eq!(
            machine.observe_implicit_commit(),
            Ok(TransactionEffect::ImplicitCommit)
        );
        assert!(
            machine.snapshot().unresolved.is_some(),
            "旧未知只由核对关闭"
        );
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        let before = machine.snapshot().clone();
        assert_eq!(
            machine.observe_implicit_commit(),
            Err(TransactionError::ImplicitCommitUnsupported)
        );
        assert_eq!(machine.snapshot(), &before);
        assert_eq!(machine.state(), TransactionState::Active);
    }
    {
        let mut machine = started(postgres_dialect().capabilities());
        confirmed(&mut machine, &savepoint("sp"));
        assert_eq!(
            confirmed(&mut machine, &ControlStatement::Commit { chain: true }),
            TransactionEffect::Committed
        );
        assert_eq!(
            machine.state(),
            TransactionState::Active,
            "AND CHAIN 立即开始新事务"
        );
        assert!(machine.snapshot().savepoints.is_empty());
        assert_eq!(
            machine.snapshot().generation,
            2,
            "提交加链式开始只推进一次代次"
        );
        assert_eq!(machine.snapshot().depth, Some(1));

        let mut sqlite = started(sqlite_dialect().capabilities());
        let before = sqlite.snapshot().clone();
        assert_eq!(
            sqlite.acknowledge(
                &ControlStatement::Rollback { chain: true },
                ControlOutcome::Confirmed
            ),
            Err(TransactionError::ChainedTransactionUnsupported)
        );
        assert_eq!(sqlite.snapshot(), &before);
    }
}
