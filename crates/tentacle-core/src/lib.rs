//! tentacle-core — Helix-Tentacle 核心
//!
//! 纯逻辑层，无网络依赖。定义 Tool trait、Manifest、ToolRegistry、
//! 安全等级、脱敏管道、ConsensusHook。
//!
//! 四修正硬性验收：
//! - 修正1：ExecutionRequest 用 identity_labels，无明文 credentials
//! - 修正4：ConsensusHook trait（Standalone/Helix/Mcp 动态适配）

pub mod manifest;
pub mod network;
pub mod permission;
pub mod tool;
pub mod registry;
pub mod redact;
pub mod consensus;
pub mod caller_auth;
pub mod approval;
pub mod security;
#[cfg(unix)]
pub mod operator_bridge;
pub mod error;
pub mod resource;
pub mod metrics;

/// 插件热插拔监听器（可选 feature: hot-reload）
#[cfg(feature = "hot-reload")]
pub mod plugin_watcher;

pub use network::NetworkPolicy;
pub use manifest::{
    Manifest, ManifestIndex, Integrity, ForagingConfig, Permission, SecurityLevel,
    RequiresIdentity, PlatformSupport,
};
pub use permission::{
    execute_authorized, execute_stream_authorized, validate_manifest_identity,
    validate_scanned_manifest, ExecutionSurface, PermissionDeniedTool, PermissionGate,
    PermissionReceipt, UnifiedRuntimeKind,
};
pub use tool::{Tool, ToolOutput, OutputChunk, ExecutionRequest, StopReason};
pub use registry::ToolRegistry;
pub use redact::Redactor;
pub use consensus::{ConsensusHook, ConsensusMode, Approval, ConsensusError};
pub use caller_auth::{
    sha256_secret_hex, AuthenticatedCaller, CallerAuthFailure, CallerAuthOutcome, CallerKeyConfig,
    CallerKeyring, CallerKeysFile,
};
pub use approval::{
    action_fingerprint, canonicalize_params, format_approval_card, operator_socket_path,
    unix_now_ms, unix_now_secs, ApprovalChallenge, CallerIdentity, CriticalCategory, CriticalPolicy,
    CriticalToolEntry, OperatorPendingView, OperatorSnapshot, SecurityRuntime,
};
pub use security::{
    check_freeze, context_is_guarded, execute_authorized_with_context,
    execute_stream_authorized_with_context, guard_direct_execution, install_global_runtime,
    with_execution_context,
};
pub use error::{ToolError, RegistryError};
pub use resource::{
    ResourceQuota, ResourceUsage, ResourceLimiter, ResourceLimitError, AtomicResourceLimiter,
};
pub use metrics::{
    MetricType, MetricValue, Metric, MetricsCollector, InMemoryMetrics,
    register_standard_metrics, record_resource_usage, ToolExecutionMetrics,
};
