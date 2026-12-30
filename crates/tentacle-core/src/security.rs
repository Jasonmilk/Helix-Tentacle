//! 安全执行上下文与统一批准/停止门（SD-05）。
//!
//! 所有执行路径（stdio/HTTP/gRPC/MCP、unary/stream、直接 Tool 调用）最终都在这里
//! 共享同一个顺序：
//!   freeze 检查 → 权限门 → Critical 批准门（允许/Apending/拒绝/不可用）→ 工具执行。
//!
//! - 调用方身份与审批句柄通过线程局部上下文传递，传输层与工具自身不能伪造；
//! - 生产主二进制把 `SecurityRuntime` 安装为全局运行时，供工具内部直接调用兜底；
//! - 权限门已拒绝的工具在到达批准门之前返回，不创建待批请求。

use crate::approval::{ApprovalChallenge, CallerIdentity, SecurityRuntime};
use crate::error::ToolError;
use crate::manifest::{Manifest, SecurityLevel};
use crate::tool::{ExecutionRequest, OutputChunk, Tool, ToolOutput};
use std::cell::{Cell, RefCell};
use std::sync::{Arc, OnceLock, RwLock};

#[derive(Clone)]
struct ExecutionContext {
    runtime: Option<Arc<SecurityRuntime>>,
    caller: CallerIdentity,
    approval_handle: Option<String>,
}

thread_local! {
    static CONTEXT: RefCell<Option<ExecutionContext>> = const { RefCell::new(None) };
    static GUARD_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

static GLOBAL_RUNTIME: OnceLock<RwLock<Option<Arc<SecurityRuntime>>>> = OnceLock::new();

fn global_runtime_slot() -> &'static RwLock<Option<Arc<SecurityRuntime>>> {
    GLOBAL_RUNTIME.get_or_init(|| RwLock::new(None))
}

/// 主二进制启动时安装全局安全运行时（仅允许安装一次）。
pub fn install_global_runtime(runtime: Arc<SecurityRuntime>) -> Result<(), String> {
    let slot = global_runtime_slot();
    let mut guard = slot.write().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return Err("global security runtime already installed".to_string());
    }
    *guard = Some(runtime);
    Ok(())
}

fn current_runtime() -> Option<Arc<SecurityRuntime>> {
    let in_context = CONTEXT.with(|ctx| ctx.borrow().clone());
    match in_context {
        Some(ctx) => ctx.runtime,
        None => global_runtime_slot()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
    }
}

fn current_caller() -> CallerIdentity {
    CONTEXT.with(|ctx| {
        ctx.borrow()
            .as_ref()
            .map(|c| c.caller.clone())
            .unwrap_or_else(CallerIdentity::direct)
    })
}

fn current_approval_handle() -> Option<String> {
    CONTEXT.with(|ctx| {
        ctx.borrow()
            .as_ref()
            .and_then(|c| c.approval_handle.clone())
    })
}

fn is_guarded() -> bool {
    GUARD_ACTIVE.with(|v| v.get())
}

struct ContextReset {
    old_context: Option<ExecutionContext>,
    old_guard_active: bool,
}

impl Drop for ContextReset {
    fn drop(&mut self) {
        CONTEXT.with(|ctx| {
            *ctx.borrow_mut() = self.old_context.take();
        });
        GUARD_ACTIVE.with(|v| v.set(self.old_guard_active));
    }
}

/// 在指定安全上下文内执行同步闭包（设置后必定恢复，包括 panic 展开）。
pub fn with_execution_context<R>(
    runtime: Option<Arc<SecurityRuntime>>,
    caller: CallerIdentity,
    approval_handle: Option<String>,
    f: impl FnOnce() -> R,
) -> R {
    let new_context = ExecutionContext {
        runtime,
        caller,
        approval_handle,
    };
    let old_context = CONTEXT.with(|ctx| ctx.replace(Some(new_context)));
    let old_guard_active = GUARD_ACTIVE.with(|v| v.replace(false));
    let reset = ContextReset {
        old_context,
        old_guard_active,
    };
    let result = f();
    drop(reset);
    result
}

struct GuardReset {
    previous: bool,
}

impl Drop for GuardReset {
    fn drop(&mut self) {
        GUARD_ACTIVE.with(|v| v.set(self.previous));
    }
}

/// 标记当前调用已经过统一批准门（工具内部直接兜底检查据此避免二次创建待批）。
pub(crate) fn with_guarded_execution<R>(f: impl FnOnce() -> R) -> R {
    let previous = GUARD_ACTIVE.with(|v| v.replace(true));
    let reset = GuardReset { previous };
    let result = f();
    drop(reset);
    result
}

/// 检查持久 freeze 状态；未配置安全状态目录时无 freeze 状态（Critical 仍 fail-closed）。
pub fn check_freeze() -> Result<(), ToolError> {
    match current_runtime() {
        Some(runtime) => runtime.check_frozen(),
        None => Ok(()),
    }
}

/// 统一 Critical 批准门（由 `execute_authorized` 在权限门之后调用，或工具内部直接兜底调用）。
pub(crate) fn guard_critical(manifest: &Manifest, req: &ExecutionRequest) -> Result<(), ToolError> {
    let runtime = current_runtime();
    let reason = match &runtime {
        Some(rt) => rt
            .policy()
            .effective_reason(&manifest.name, manifest.security_level),
        None => {
            if matches!(manifest.security_level, SecurityLevel::Critical) {
                Some("manifest_critical".to_string())
            } else {
                None
            }
        }
    };
    let Some(critical_reason) = reason else {
        return Ok(());
    };
    let Some(runtime) = runtime else {
        return Err(ToolError::ApprovalUnavailable(
            "approval_unavailable[reason=state_store_not_configured]: \
             Critical 工具需要持久化人类批准；未配置 --security-state-dir 时 fail-closed"
                .to_string(),
        ));
    };
    let caller = current_caller();
    if let Some(handle) = current_approval_handle() {
        runtime.resume_and_consume(&manifest.name, &caller, &req.params, &handle)
    } else {
        let challenge: ApprovalChallenge = runtime.create_or_get_pending(
            &manifest.name,
            &caller,
            &req.params,
            &critical_reason,
        )?;
        Err(ToolError::ApprovalPending(challenge))
    }
}

/// 工具实现内部直接调用（裸 `Tool::execute`）的统一兜底门：
/// 若尚未被 `execute_authorized` 包裹，则检查 freeze 与 Critical 批准。
pub fn guard_direct_execution(
    manifest: &Manifest,
    req: &ExecutionRequest,
) -> Result<(), ToolError> {
    if is_guarded() {
        return Ok(());
    }
    check_freeze()?;
    guard_critical(manifest, req)
}

/// 传输层统一执行入口（带已认证调用方身份与可选审批句柄）。
pub fn execute_authorized_with_context(
    tool: &dyn Tool,
    req: ExecutionRequest,
    runtime: Option<Arc<SecurityRuntime>>,
    caller: CallerIdentity,
    approval_handle: Option<String>,
) -> Result<ToolOutput, ToolError> {
    with_execution_context(runtime, caller, approval_handle, || {
        crate::permission::execute_authorized(tool, req)
    })
}

/// 流式执行统一入口（带已认证调用方身份与可选审批句柄）。
pub fn execute_stream_authorized_with_context(
    tool: &dyn Tool,
    req: ExecutionRequest,
    runtime: Option<Arc<SecurityRuntime>>,
    caller: CallerIdentity,
    approval_handle: Option<String>,
) -> Result<Box<dyn Iterator<Item = OutputChunk> + Send>, ToolError> {
    with_execution_context(runtime, caller, approval_handle, || {
        crate::permission::execute_stream_authorized(tool, req)
    })
}

/// 仅用于测试或内部诊断：读取当前是否处于已过门状态（不暴露审批 API）。
pub fn context_is_guarded() -> bool {
    is_guarded()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::CriticalPolicy;
    use serde_json::json;

    fn critical_manifest() -> Manifest {
        Manifest {
            name: "direct_critical".to_string(),
            security_level: SecurityLevel::Critical,
            ..Default::default()
        }
    }

    fn critical_request() -> ExecutionRequest {
        ExecutionRequest {
            tool: "direct_critical".to_string(),
            params: json!({"action": "irreversible"}),
            identity_labels: Default::default(),
            trace_id: None,
            seen_entropy_bloom: None,
        }
    }

    #[test]
    fn direct_tool_guard_is_fail_closed_and_allowed_once() {
        let manifest = critical_manifest();
        let req = critical_request();

        // 未配置安全状态目录：Critical 直接调用必须 fail-closed，不能自动同意。
        assert!(matches!(
            guard_direct_execution(&manifest, &req),
            Err(ToolError::ApprovalUnavailable(_))
        ));

        let dir = tempfile::tempdir().unwrap();
        let runtime = Arc::new(
            SecurityRuntime::open(dir.path(), CriticalPolicy::empty(), 60_000, 4, 2).unwrap(),
        );
        let pending = with_execution_context(
            Some(runtime.clone()),
            CallerIdentity::direct(),
            None,
            || guard_direct_execution(&manifest, &req),
        )
        .unwrap_err();
        let challenge = match pending {
            ToolError::ApprovalPending(challenge) => challenge,
            other => panic!("expected ApprovalPending, got {other:?}"),
        };
        runtime
            .approve_by_operator(&challenge.request_id, "operator-test")
            .unwrap();

        // 原 caller 原参数带句柄：首次放行，重放拒绝。
        assert!(with_execution_context(
            Some(runtime.clone()),
            CallerIdentity::direct(),
            Some(challenge.handle.clone()),
            || guard_direct_execution(&manifest, &req),
        )
        .is_ok());
        assert!(matches!(
            with_execution_context(
                Some(runtime.clone()),
                CallerIdentity::direct(),
                Some(challenge.handle),
                || guard_direct_execution(&manifest, &req),
            ),
            Err(ToolError::ApprovalDenied(_))
        ));

        // freeze 后直接调用同样被停止态阻断。
        runtime.set_frozen(true, "direct-guard-test").unwrap();
        assert!(matches!(
            with_execution_context(Some(runtime), CallerIdentity::direct(), None, || {
                guard_direct_execution(&manifest, &req)
            }),
            Err(ToolError::ExecutionFrozen(_))
        ));
    }
}
