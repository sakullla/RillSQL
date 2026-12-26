//! 替换例程、触发器，修改事件时保住表单里没有的东西：创建时的会话环境、特性、定义者、触发次序。
//!
//! 服务器把创建那一刻的 sql_mode、字符集、排序规则（事件还有时区）和对象存在一起。重建时先切到同样的环境，
//! 执行层结束后把连接恢复原样（见 `ddl_read::run_steps`）。会被服务器拒绝的重建在删除之前就拦下。

use crate::ddl::model::{CreationContext, LiteralQuoting, Plan, RoutineDraft, RoutineKind, RoutineState, Snapshot, Step, TriggerDraft, TriggerState};

/// 草稿与读回的定义一样。
pub(super) const UNCHANGED: &str = "定义没有改动，没有生成语句。";

/// 切换环境那一步的开头。执行层据此知道结束后要恢复连接。
pub(super) const CONTEXT_PREFIX: &str = "SET SESSION ";

/// 创建时的环境里字面量怎么转义。没读到时按会话。
pub(super) fn quoting(snapshot: &Snapshot, created: &CreationContext) -> LiteralQuoting {
    created.sql_mode.as_deref().map(LiteralQuoting::from_sql_mode).unwrap_or_else(|| snapshot.literal_quoting())
}

/// 和现在的会话不同的部分才切换；没有不同就没有这一步。
pub(super) fn context_step(snapshot: &Snapshot, created: &CreationContext, statement: &str) -> Option<Step> {
    let session = &snapshot.object_env.as_ref()?.session;
    let mut parts = Vec::new();
    if let Some(mode) = created.sql_mode.as_deref().filter(|mode| !same_mode(mode, session.sql_mode.as_deref().unwrap_or(""))) {
        parts.push(format!("sql_mode = '{mode}'"));
    }
    if named(&created.charset_client) && created.charset_client != session.charset_client && carries(&created.charset_client, statement) {
        parts.push(format!("character_set_client = {}", created.charset_client));
    }
    if named(&created.collation_connection) && created.collation_connection != session.collation_connection {
        parts.push(format!("collation_connection = {}", created.collation_connection));
    }
    if !created.time_zone.is_empty() && !created.time_zone.contains('\'') && created.time_zone != session.time_zone {
        parts.push(format!("time_zone = '{}'", created.time_zone));
    }
    (!parts.is_empty()).then(|| Step { label: "沿用创建时的会话设置".to_owned(), sql: format!("{CONTEXT_PREFIX}{};", parts.join(", ")) })
}

fn same_mode(left: &str, right: &str) -> bool {
    let set = |text: &str| text.split(',').map(|item| item.trim().to_ascii_uppercase()).filter(|item| !item.is_empty()).collect::<std::collections::BTreeSet<_>>();
    set(left) == set(right)
}

fn named(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// 语句总是按 UTF-8 发出去：创建时的客户端字符集不是 UTF-8 而语句里有别的文字时，切过去会把它们读错。
fn carries(charset: &str, statement: &str) -> bool {
    charset.starts_with("utf8") || statement.is_ascii()
}

/// 有哪些创建环境没法原样保留。只说明，不阻断。
pub(super) fn context_gaps(snapshot: &Snapshot, created: &CreationContext, statement: &str) -> Vec<String> {
    let Some(env) = &snapshot.object_env else { return Vec::new() };
    let mut gaps = Vec::new();
    if named(&created.charset_client) && created.charset_client != env.session.charset_client && !carries(&created.charset_client, statement) {
        gaps.push(format!("定义里有非 ASCII 文字，创建时的客户端字符集 {} 会改记成 {}，文字本身不变。", created.charset_client, env.session.charset_client));
    }
    let database = &env.session.database_collation;
    if !created.database_collation.is_empty() && !database.is_empty() && created.database_collation != *database {
        gaps.push(format!("创建之后库的默认排序规则从 {} 改成了 {}，重建的对象会记下新的。", created.database_collation, database));
    }
    gaps
}

/// 重建的是哪一类对象：决定要什么权限。
#[derive(Clone, Copy)]
pub(super) enum Rebuild<'a> {
    Routine(&'a RoutineState),
    Trigger,
    Event,
}

/// 服务器一定会拒绝的重建。放在 DROP 之前判断；拿不准的不在这里拦，由执行后的恢复兜底。
pub(super) fn refusals(snapshot: &Snapshot, name: &str, definer: &str, what: Rebuild) -> Vec<String> {
    let Some(env) = &snapshot.object_env else { return Vec::new() };
    let mut out = Vec::new();
    if let Rebuild::Routine(state) = what {
        let access = state.data_access.trim().to_ascii_uppercase();
        if env.binlog_guard && state.kind == RoutineKind::Function && !state.deterministic && access != "NO SQL" && access != "READS SQL DATA" {
            out.push(format!(
                "服务器开着二进制日志，而且 log_bin_trust_function_creators 是关闭的：{name} 没有声明 DETERMINISTIC、NO SQL 或 READS SQL DATA，删掉之后建不回来，所以没有生成语句。可以先用 ALTER FUNCTION 补上符合实际的特性，或者请管理员打开这个变量。"
            ));
        }
    }
    let grants = &env.grants;
    if !grants.certain {
        return out;
    }
    let global = |names: &[&str]| grants.global.contains("ALL PRIVILEGES") || names.iter().any(|name| grants.global.contains(*name));
    let (privilege, logged) = match what {
        Rebuild::Routine(state) => ("CREATE ROUTINE", state.kind == RoutineKind::Function),
        Rebuild::Trigger => ("TRIGGER", true),
        Rebuild::Event => ("EVENT", false),
    };
    if !global(&[privilege]) && !grants.database.contains("ALL PRIVILEGES") && !grants.database.contains(privilege) {
        out.push(format!("当前账号 {} 在这个库上没有 {privilege} 权限，改不了 {name}，没有生成语句。", env.current_user));
    }
    if logged && env.binlog_guard && !global(&["SUPER", "BINLOG ADMIN"]) {
        out.push(format!("服务器开着二进制日志，而且 log_bin_trust_function_creators 是关闭的：当前账号 {} 没有 SUPER 权限，{name} 删掉之后建不回来，所以没有生成语句。", env.current_user));
    }
    if !definer.trim().is_empty() && !env.current_user.is_empty() && definer != env.current_user && !global(&["SUPER", "SET_ANY_DEFINER", "SET_USER_ID", "SET USER"]) {
        out.push(format!(
            "{name} 的 DEFINER 是 {definer}，当前账号 {} 没有以别人的身份创建对象的权限（SET_ANY_DEFINER 或 SUPER），改了会丢掉原来的定义者，所以没有生成语句。",
            env.current_user
        ));
    }
    out
}

/// 事件和例程的启停、修改：定义者就是当前账号时不用写，写了反而多要一项权限。
pub(super) fn definer_to_keep<'a>(snapshot: &Snapshot, definer: &'a str) -> Option<&'a str> {
    let env = snapshot.object_env.as_ref()?;
    (!definer.trim().is_empty() && definer != env.current_user).then_some(definer)
}

/// 特性：SHOW CREATE 不写默认值，这里也不写。
pub(super) fn characteristics(state: &RoutineState) -> Vec<String> {
    let mut out = Vec::new();
    if state.deterministic {
        out.push("DETERMINISTIC".to_owned());
    }
    let access = state.data_access.trim().replace('_', " ").to_ascii_uppercase();
    if !access.is_empty() && access != "CONTAINS SQL" {
        out.push(access);
    }
    if state.security.trim().eq_ignore_ascii_case("INVOKER") {
        out.push("SQL SECURITY INVOKER".to_owned());
    }
    out
}

pub(super) fn routine_unchanged(state: &RoutineState, draft: &RoutineDraft) -> bool {
    state.name == draft.name.trim()
        && state.body.trim() == draft.body.trim()
        && state.comment == draft.comment
        && (state.kind == RoutineKind::Procedure || state.returns.trim() == draft.returns.trim())
        && same_params(state, draft)
}

pub(super) fn same_params(state: &RoutineState, draft: &RoutineDraft) -> bool {
    state.params.len() == draft.params.len()
        && state.params.iter().zip(&draft.params).all(|(old, new)| old.mode == new.mode && old.name == new.name.trim() && old.type_name.trim() == new.type_name.trim())
}

pub(super) fn trigger_unchanged(state: &TriggerState, draft: &TriggerDraft) -> bool {
    state.name == draft.name.trim() && state.table == draft.table.trim() && state.timing == draft.timing && state.event == draft.event && state.body.trim() == draft.body.trim()
}

/// 读回的例程写成草稿：原定义和新定义用同一套语句生成，差别只在用户改的地方。
pub(super) fn routine_as_draft(state: &RoutineState) -> RoutineDraft {
    RoutineDraft {
        kind: state.kind,
        original: Some(state.name.clone()),
        name: state.name.clone(),
        params: state
            .params
            .iter()
            .map(|param| crate::ddl::model::RoutineParamDraft { mode: param.mode, name: param.name.clone(), type_name: param.type_name.clone() })
            .collect(),
        returns: state.returns.clone(),
        body: state.body.clone(),
        comment: state.comment.clone(),
    }
}

pub(super) fn trigger_as_draft(state: &TriggerState) -> TriggerDraft {
    TriggerDraft { original: Some(state.name.clone()), name: state.name.clone(), table: state.table.clone(), timing: state.timing, event: state.event, body: state.body.clone() }
}

/// 给替换计划补上原定义：可以整段复制，也是新定义没建成时的恢复语句。
pub(super) fn with_original(mut plan: Plan, snapshot: &Snapshot, created: &CreationContext, create: String) -> Plan {
    let mut restore: Vec<Step> = context_step(snapshot, created, &create).into_iter().collect();
    restore.push(Step { label: "按原定义重新创建".to_owned(), sql: create });
    plan.original = restore.iter().map(|step| step.sql.as_str()).collect::<Vec<_>>().join("\n");
    plan.restore = restore;
    plan
}
