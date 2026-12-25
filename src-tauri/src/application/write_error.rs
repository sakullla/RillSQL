//! 写入没有成功的两种情况：没有发出或被拒绝，与已经发出却不知道结果。

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// 没有发出，或者服务器明确拒绝。
    Failed(String),
    /// 已经发出，连接却断了：可能执行了，也可能没有。不重发。
    Unknown(String),
}

impl WriteError {
    pub fn message(&self) -> &str {
        match self {
            Self::Failed(message) | Self::Unknown(message) => message,
        }
    }
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.message())
    }
}

impl From<String> for WriteError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<WriteError> for String {
    fn from(error: WriteError) -> Self {
        match error {
            WriteError::Failed(message) | WriteError::Unknown(message) => message,
        }
    }
}
