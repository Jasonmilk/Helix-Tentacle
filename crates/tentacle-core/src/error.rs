//! 错误类型

use crate::approval::ApprovalChallenge;
use std::fmt;

/// 工具执行错误
#[derive(Debug)]
pub enum ToolError {
    NotFound(String),
    PermissionDenied(String),
    IdentityRequired(String),
    Timeout,
    ExecutionFailed(String),
    StreamNotSupported,
    ConsensusDenied(String),
    InvalidParams(String),
    /// Critical 工具尚未获得本机操作者批准：返回机器可读 pending 句柄，不执行、不挂连接。
    ApprovalPending(ApprovalChallenge),
    /// 批准被拒绝/过期/重放/参数或调用方不匹配/伪造句柄等（具名原因）。
    ApprovalDenied(String),
    /// 没有持久审批机制、审批运行时不可用或队列写失败（fail-closed）。
    ApprovalUnavailable(String),
    /// 操作者已设置持久 freeze：拒绝所有新工具执行（含 trust-layer/CLI）。
    ExecutionFrozen(String),
    /// 安全状态（freeze/审批账本）损坏或不可读：fail-closed。
    SecurityStateUnavailable(String),
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolError::NotFound(n) => write!(f, "tool not found: {}", n),
            ToolError::PermissionDenied(m) => write!(f, "permission denied: {}", m),
            ToolError::IdentityRequired(m) => write!(f, "identity required: {}", m),
            ToolError::Timeout => write!(f, "execution timeout"),
            ToolError::ExecutionFailed(m) => write!(f, "execution failed: {}", m),
            ToolError::StreamNotSupported => write!(f, "stream not supported"),
            ToolError::ConsensusDenied(m) => write!(f, "consensus denied: {}", m),
            ToolError::InvalidParams(m) => write!(f, "invalid params: {}", m),
            ToolError::ApprovalPending(ch) => {
                write!(f, "approval pending: request_id={} expires_at_ms={}", ch.request_id, ch.expires_at_ms)
            }
            ToolError::ApprovalDenied(m) => write!(f, "approval denied: {}", m),
            ToolError::ApprovalUnavailable(m) => write!(f, "approval unavailable: {}", m),
            ToolError::ExecutionFrozen(m) => write!(f, "execution frozen: {}", m),
            ToolError::SecurityStateUnavailable(m) => write!(f, "security state unavailable: {}", m),
        }
    }
}

impl std::error::Error for ToolError {}

/// 注册器错误
#[derive(Debug)]
pub enum RegistryError {
    InvalidManifest(String),
    IntegrityMismatch { tool: String, expected: String, actual: String },
    Io(std::io::Error),
    Duplicate(String),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegistryError::InvalidManifest(m) => write!(f, "invalid manifest: {}", m),
            RegistryError::IntegrityMismatch { tool, expected, actual } =>
                write!(f, "integrity mismatch for {}: expected {}, got {}", tool, expected, actual),
            RegistryError::Io(e) => write!(f, "io error: {}", e),
            RegistryError::Duplicate(n) => write!(f, "duplicate registration: {}", n),
        }
    }
}

impl std::error::Error for RegistryError {}

impl From<std::io::Error> for RegistryError {
    fn from(e: std::io::Error) -> Self { RegistryError::Io(e) }
}
