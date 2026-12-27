use serde::{Deserialize, Serialize};

use crate::connections::error_codes;
use crate::connections::model::{SavedConnection, TlsMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKind {
    SshHostIdentity,
    SshAuthentication,
    Tunnel,
    Network,
    Tls,
    DatabaseAuthentication,
    ServerVersion,
    OpenFile,
    ReadSchema,
    ForeignKeys,
}

impl StageKind {
    pub fn tls_label(mode: TlsMode) -> &'static str {
        match mode {
            TlsMode::Verify => "加密连接并核对证书",
            TlsMode::Require | TlsMode::Off => "加密连接",
        }
    }

    pub fn tls_label_en(mode: TlsMode) -> &'static str {
        match mode {
            TlsMode::Verify => "Encrypt & verify certificate",
            TlsMode::Require | TlsMode::Off => "Encrypt connection",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            StageKind::SshHostIdentity => "确认 SSH 跳板机身份",
            StageKind::SshAuthentication => "登录 SSH 跳板机",
            StageKind::Tunnel => "通过 SSH 跳板机打通到数据库的通道",
            StageKind::Network => "连接数据库服务器",
            StageKind::Tls => "加密连接",
            StageKind::DatabaseAuthentication => "登录数据库",
            StageKind::ServerVersion => "读取数据库版本",
            StageKind::OpenFile => "打开文件",
            StageKind::ReadSchema => "读取表结构清单",
            StageKind::ForeignKeys => "检查外键设置",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            StageKind::SshHostIdentity => "Verify SSH host identity",
            StageKind::SshAuthentication => "Authenticate SSH bastion",
            StageKind::Tunnel => "Open SSH tunnel to database",
            StageKind::Network => "Connect to database server",
            StageKind::Tls => "Encrypt connection",
            StageKind::DatabaseAuthentication => "Authenticate database",
            StageKind::ServerVersion => "Read server version",
            StageKind::OpenFile => "Open database file",
            StageKind::ReadSchema => "Read schema catalog",
            StageKind::ForeignKeys => "Check foreign-key settings",
        }
    }
}

/// 按当前界面语言返回阶段标题：后端结构保持中文以兼容既有断言，英文界面在呈现层切换。
pub fn localize_stage_label(stage: &StageView, locale: crate::i18n::Locale) -> String {
    if locale != crate::i18n::Locale::En {
        return stage.label.clone();
    }
    if stage.kind == StageKind::Tls && stage.label.contains("核对证书") {
        return StageKind::tls_label_en(TlsMode::Verify).to_owned();
    }
    stage.kind.label_en().to_owned()
}

/// 按当前界面语言返回测试总结（如 SQLite 的外键状态），驱动返回的版本号保持原样。
pub fn localize_report_summary(summary: &str, locale: crate::i18n::Locale) -> String {
    let trimmed = summary.trim();
    if locale != crate::i18n::Locale::En {
        return trimmed.to_owned();
    }
    match trimmed {
        "外键检查：已开启" => "Foreign keys: enabled".to_owned(),
        "外键检查：已关闭" => "Foreign keys: disabled".to_owned(),
        "已连接" | "完成" => "Connected".to_owned(),
        other => other.to_owned(),
    }
}

/// 按当前界面语言翻译阶段错误正文；驱动附带的英文原始详情保留。
pub fn localize_stage_message(stage: &StageView, locale: crate::i18n::Locale) -> String {
    let raw = stage.message.trim();
    if locale != crate::i18n::Locale::En {
        return raw.to_owned();
    }
    if let Some(fp) = raw.strip_prefix("等待确认 SSH 服务器指纹 ") {
        return format!("Waiting to trust SSH server fingerprint {fp}");
    }
    match stage.code.as_deref() {
        Some(error_codes::CONN_PASSWORD_REQUIRED) => "Database password is required".to_owned(),
        Some(error_codes::CONN_SQLITE_FILE_MISSING) => "Database file was not found".to_owned(),
        Some(error_codes::CONN_TLS_CA_MISSING) => "CA certificate file was not found".to_owned(),
        Some(error_codes::CONN_TLS_CERT_MISSING) => "Client certificate or key file was not found".to_owned(),
        Some(error_codes::CONN_SSH_KEY_UNREADABLE) => "Could not read SSH private key file".to_owned(),
        Some(error_codes::CONN_TUNNEL_NOT_READY) => "SSH tunnel is not ready".to_owned(),
        _ => raw.to_owned(),
    }
}

/// 按当前界面语言翻译失败阶段的处理建议。
pub fn localize_report_hint(report: &TestReport, locale: crate::i18n::Locale) -> Option<String> {
    let raw = report.hint.as_deref().map(str::trim).filter(|hint| !hint.is_empty())?;
    if locale != crate::i18n::Locale::En {
        return Some(raw.to_owned());
    }
    let translated = match report.code.as_deref() {
        Some(error_codes::CONN_PASSWORD_REQUIRED) => {
            "No saved password was found in the keychain and none was entered for this attempt."
        }
        Some(error_codes::CONN_AUTH_FAILED) | Some(error_codes::CONN_REDIS_AUTH_FAILED) => {
            "Verify the database username and password."
        }
        Some(error_codes::CONN_NETWORK_FAILED) => {
            "Check the host, port, firewall rules, and whether the database server is running."
        }
        Some(error_codes::CONN_SQLITE_FILE_MISSING) | Some(error_codes::CONN_SQLITE_OPEN_FAILED) => {
            "Verify the file path and local read/write permissions."
        }
        Some(error_codes::CONN_SSH_AUTH_FAILED) => {
            "Check the SSH username, private key or passphrase, and bastion password."
        }
        Some(error_codes::CONN_HOST_KEY_CHANGED) => {
            "Connection blocked before sending credentials. Verify the new host fingerprint via a trusted channel, forget the old key, and test again."
        }
        _ => raw,
    };
    Some(translated.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    Ok,
    Err,
    Skipped,
    Wait,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StageView {
    pub kind: StageKind,
    pub label: String,
    pub status: StageStatus,
    pub message: String,
    /// 稳定错误码（T6-A2/R6）：失败/等待阶段携带，前端按码取字典文案；成功/跳过为 None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    Ok,
    Err,
    Wait,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestReport {
    pub status: TestStatus,
    pub fail_stage: Option<String>,
    pub hint: Option<String>,
    pub summary: Option<String>,
    pub fingerprint: Option<String>,
    pub algorithm: Option<String>,
    pub stages: Vec<StageView>,
    /// 失败/等待阶段的稳定错误码（T6-A2/R6）：前端先查码取字典文案，未知或缺失回退原文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageError {
    Fail { code: &'static str, message: String, hint: String },
    WaitHostKey { algorithm: String, fingerprint: String },
    /// 这一阶段没有执行，流水线继续，以便失败落在后面的阶段。
    NotAttempted,
}

pub fn planned_stages(config: &SavedConnection) -> Vec<StageKind> {
    if crate::adapters::adapter(config.engine).meta().file_based() {
        return vec![StageKind::OpenFile, StageKind::ReadSchema, StageKind::ForeignKeys];
    }
    let mut stages = Vec::new();
    if config.ssh.is_some() {
        stages.extend([
            StageKind::SshHostIdentity,
            StageKind::SshAuthentication,
            StageKind::Tunnel,
        ]);
    } else {
        stages.push(StageKind::Network);
    }
    let tls_mode = config.tls.as_ref().map(|tls| tls.mode).unwrap_or(TlsMode::Off);
    if tls_mode != TlsMode::Off {
        stages.push(StageKind::Tls);
    }
    stages.push(StageKind::DatabaseAuthentication);
    stages.push(StageKind::ServerVersion);
    stages
}

#[async_trait::async_trait]
pub trait StageRunner: Send {
    async fn run_stage(&mut self, stage: StageKind) -> Result<String, StageError>;

    fn stage_label(&self, stage: StageKind) -> String {
        stage.label_zh().to_owned()
    }
}

pub async fn execute_stages(stages: &[StageKind], runner: &mut (dyn StageRunner + Send)) -> TestReport {
    let mut views = Vec::with_capacity(stages.len());
    let mut failed = false;
    let mut fail_stage = None;
    let mut hint = None;
    let mut status = TestStatus::Ok;
    let mut fingerprint = None;
    let mut algorithm = None;
    let mut summary = None;
    let mut report_code = None;
    for stage in stages {
        if failed {
            views.push(StageView {
                kind: *stage,
                label: runner.stage_label(*stage),
                status: StageStatus::Skipped,
                message: "未执行".to_owned(),
                code: None,
            });
            continue;
        }
        match runner.run_stage(*stage).await {
            Ok(message) => {
                if *stage == StageKind::ServerVersion || *stage == StageKind::ForeignKeys {
                    summary = Some(message.clone());
                }
                views.push(StageView {
                    kind: *stage,
                    label: runner.stage_label(*stage),
                    status: StageStatus::Ok,
                    message,
                    code: None,
                });
            }
            Err(StageError::NotAttempted) => {
                views.push(StageView {
                    kind: *stage,
                    label: runner.stage_label(*stage),
                    status: StageStatus::Skipped,
                    message: "未执行".to_owned(),
                    code: None,
                });
            }
            Err(StageError::WaitHostKey {
                algorithm: alg,
                fingerprint: fp,
            }) => {
                failed = true;
                status = TestStatus::Wait;
                fail_stage = Some(runner.stage_label(*stage));
                fingerprint = Some(fp.clone());
                algorithm = Some(alg);
                report_code = Some(error_codes::SSH_HOST_KEY_WAIT.to_owned());
                views.push(StageView {
                    kind: *stage,
                    label: runner.stage_label(*stage),
                    status: StageStatus::Wait,
                    message: format!("等待确认 SSH 服务器指纹 {fp}"),
                    code: Some(error_codes::SSH_HOST_KEY_WAIT.to_owned()),
                });
            }
            Err(StageError::Fail { code, message, hint: stage_hint }) => {
                failed = true;
                status = TestStatus::Err;
                fail_stage = Some(runner.stage_label(*stage));
                hint = Some(stage_hint);
                report_code = Some(code.to_owned());
                views.push(StageView {
                    kind: *stage,
                    label: runner.stage_label(*stage),
                    status: StageStatus::Err,
                    message,
                    code: Some(code.to_owned()),
                });
            }
        }
    }
    TestReport {
        status,
        fail_stage,
        hint,
        summary: if status == TestStatus::Ok { summary } else { None },
        fingerprint,
        algorithm,
        stages: views,
        code: report_code,
    }
}

/// 带稳定错误码的失败（T6-A2/R6）：code 供前端取字典文案，中文 message/hint 保持不变。
pub fn fail_code(code: &'static str, message: impl Into<String>, hint: impl Into<String>) -> StageError {
    debug_assert!(
        error_codes::is_valid_code(code),
        "错误码必须形如 domain.name：{code}"
    );
    StageError::Fail {
        code,
        message: message.into(),
        hint: hint.into(),
    }
}

/// 兜底失败（默认码 conn.stage_failed）：生产路径已全部改用 fail_code 显式赋码；
/// 该入口保留给测试桩与后续临时失败点，前端对未知码回退原文。
#[cfg_attr(not(test), allow(dead_code))]
pub fn fail(message: impl Into<String>, hint: impl Into<String>) -> StageError {
    fail_code(error_codes::CONN_STAGE_FAILED, message, hint)
}
