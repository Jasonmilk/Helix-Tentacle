//! 单一权限决策点（SD-03 选项 C Phase 1 / Security-1）
//!
//! 本模块是 Tentacle 权限语义的唯一来源：
//! - `validate_*`：manifest 身份与权限声明的语法/支持能力校验；
//! - `PermissionGate::authorize`：所有执行前权限判断的唯一入口；
//! - `PermissionDeniedTool`：加载期权限拒绝的占位工具（保留索引，不可执行）；
//! - `execute_authorized`：传输层统一调用入口（先过门，再调用 `Tool::execute`）。
//!
//! 三层执行语义（与架构指引一致）：
//! - `unified-runtime`：按声明强制受支持能力，默认拒绝；无法强制的非空声明具名拒绝；
//! - `trust-layer`：仅显式 opt-in；不强制 manifest `permissions`、不是沙箱；
//! - `named-reject`：不支持/未授权/无法强制 → 不执行。
//!
//! Security-2 起：NativeHttp 的 network allowlist、WASM filesystem preopen 语法/路径约束、
//! WASM/JS 的 max_memory_mb/max_cpu_time_ms 资源声明已接入真实强制点；未接入的能力仍具名拒绝。
//! SD-05 起：所有执行路径在权限门之后共享同一个持久化 Critical 人工批准门与 freeze 停止门；
//! 本模块不自行批准任何 Critical 请求，NamedReject 不创建待批。

use crate::error::ToolError;
use crate::manifest::Manifest;
use crate::network::NetworkPolicy;
use crate::tool::{ExecutionRequest, OutputChunk, Tool, ToolOutput};

/// 统一 runtime 的内部类型（用于区分各运行时能强制的宿主能力）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnifiedRuntimeKind {
    /// WASM/WASI 沙箱：仅 `filesystem` preopen 是当前可核强制点。
    Wasm,
    /// QuickJS 沙箱：无宿主文件/网络/进程能力。
    JsSandbox,
    /// 以库方式注册的通用 Tool；默认只允许无宿主能力的纯计算。
    Library,
}

impl UnifiedRuntimeKind {
    pub fn label(&self) -> &'static str {
        match self {
            UnifiedRuntimeKind::Wasm => "wasm",
            UnifiedRuntimeKind::JsSandbox => "js-sandbox",
            UnifiedRuntimeKind::Library => "library",
        }
    }
}

/// 工具执行所在的安全层/能力面（决定权限门如何裁定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionSurface {
    /// 统一 runtime（WASM/JS 沙箱/库工具），受权限声明约束。
    UnifiedRuntime(UnifiedRuntimeKind),
    /// 显式信任层：不受 manifest `permissions` 强制（不是沙箱）。
    TrustLayer,
    /// 进程内 HTTP 出网工具（targeted_scraper）；Security-2 起按 network allowlist 强制。
    NativeHttp,
    /// 具名拒绝占位工具：自身返回既有的具名拒绝错误，不执行任何副作用。
    NamedReject,
}

impl ExecutionSurface {
    /// 对外稳定层标签（与架构指引的三层语义对应）。
    pub fn layer_label(&self) -> &'static str {
        match self {
            ExecutionSurface::UnifiedRuntime(_) => "unified-runtime",
            ExecutionSurface::TrustLayer => "trust-layer",
            ExecutionSurface::NativeHttp | ExecutionSurface::NamedReject => "named-reject",
        }
    }

    pub fn runtime_label(&self) -> Option<&'static str> {
        match self {
            ExecutionSurface::UnifiedRuntime(kind) => Some(kind.label()),
            _ => None,
        }
    }
}

/// 权限门放行回执：记录本次判断所在层和是否真的强制了权限声明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionReceipt {
    pub tool: String,
    pub surface: ExecutionSurface,
    /// `true` 仅表示本次裁定走的是受支持的强制路径；
    /// `trust-layer` 永远为 `false`（不做权限声明强制/不是沙箱）。
    pub permissions_enforced: bool,
    pub boundary: String,
}

impl PermissionReceipt {
    pub fn is_trust_layer(&self) -> bool {
        matches!(self.surface, ExecutionSurface::TrustLayer)
    }
}

/// 校验 manifest 标识（任何工具都不得无名注册/执行）。
pub fn validate_manifest_identity(manifest: &Manifest) -> Result<(), String> {
    if manifest.name.trim().is_empty() {
        return Err("manifest name is required".to_string());
    }
    if manifest.name.chars().any(|c| c.is_control()) {
        return Err("manifest name contains control characters".to_string());
    }
    Ok(())
}

/// 校验从磁盘扫描到的 manifest 基本结构（名称 + 执行体字段）。
pub fn validate_scanned_manifest(manifest: &Manifest) -> Result<(), String> {
    validate_manifest_identity(manifest)?;
    if manifest.executable.trim().is_empty() {
        return Err("manifest executable is required".to_string());
    }
    if manifest.executable.chars().any(|c| c.is_control()) {
        return Err("manifest executable contains control characters".to_string());
    }
    Ok(())
}

/// 唯一权限门。
pub struct PermissionGate;

impl PermissionGate {
    /// 执行前权限判断（不产生任何副作用；可重复调用）。
    pub fn authorize(
        manifest: &Manifest,
        surface: ExecutionSurface,
    ) -> Result<PermissionReceipt, ToolError> {
        validate_manifest_identity(manifest).map_err(|reason| {
            ToolError::PermissionDenied(format!(
                "invalid_manifest_identity[tool={}]: {}",
                manifest.name, reason
            ))
        })?;

        match surface {
            ExecutionSurface::TrustLayer => Ok(PermissionReceipt {
                tool: manifest.name.clone(),
                surface,
                permissions_enforced: false,
                boundary: "trust-layer explicit opt-in: manifest permissions are NOT enforced; \
                           this path is not a sandbox (operator accepts host capabilities)"
                    .to_string(),
            }),
            ExecutionSurface::NamedReject => Err(ToolError::PermissionDenied(format!(
                "named_reject[tool={}]: named-reject 层不执行任何能力；无副作用拒绝",
                manifest.name
            ))),
            ExecutionSurface::NativeHttp => Self::authorize_native_http(manifest),
            ExecutionSurface::UnifiedRuntime(kind) => Self::authorize_unified(manifest, kind),
        }
    }

    fn authorize_native_http(manifest: &Manifest) -> Result<PermissionReceipt, ToolError> {
        let p = &manifest.permissions;
        let deny = |reason: String| {
            ToolError::PermissionDenied(format!(
                "permission_denied[tool={} layer=native-http]: {}",
                manifest.name, reason
            ))
        };
        let policy = NetworkPolicy::from_entries(&p.network).map_err(|reason| {
            deny(format!("invalid_permission_declaration[network]: {reason}"))
        })?;
        if policy.is_empty() {
            return Err(deny(
                "network_allowlist_required: permissions.network 未声明或为空；                 NativeHttp 未获允许出网，拒绝在参数解析与出网之前"
                    .to_string(),
            ));
        }
        if !p.filesystem.is_empty() {
            return Err(deny(
                "unsupported_permission[filesystem]: NativeHttp 未强制文件系统声明；                 拒绝而不是假装生效"
                    .to_string(),
            ));
        }
        if p.execute {
            return Err(deny(
                "unsupported_permission[execute]: NativeHttp 不提供受控子进程能力".to_string(),
            ));
        }
        if p.max_memory_mb.is_some() || p.max_cpu_time_ms.is_some() {
            return Err(deny(
                "unsupported_permission[resources]: NativeHttp 未接入内存/CPU 配额强制；                 拒绝而非宣称已限制"
                    .to_string(),
            ));
        }
        Ok(PermissionReceipt {
            tool: manifest.name.clone(),
            surface: ExecutionSurface::NativeHttp,
            permissions_enforced: true,
            boundary: "native-http: permissions enforced (network allowlist via exact host/wildcard/                       IP literal entries; DNS result filtering; per-hop same-origin redirect                        validation; proxy disabled; no filesystem/process/resource claims)"
                .to_string(),
        })
    }

    /// 仅供沙箱库直接调用时做能力面裁定（保留历史 `Manifest::default()` 纯计算用法，
    /// 不检查 manifest 名称/身份；名称校验由 `authorize`、注册器与 loader 负责）。
    /// 能力声明规则仍与 `authorize` 完全共用同一个 `authorize_unified`。
    pub fn authorize_runtime_capabilities(
        manifest: &Manifest,
        kind: UnifiedRuntimeKind,
    ) -> Result<PermissionReceipt, ToolError> {
        Self::authorize_unified(manifest, kind)
    }

    fn authorize_unified(
        manifest: &Manifest,
        kind: UnifiedRuntimeKind,
    ) -> Result<PermissionReceipt, ToolError> {
        let p = &manifest.permissions;
        let boundary_suffix = format!("runtime={}", kind.label());

        // 1) network：WASM/JS/Library 仍无真实网络强制点；任何非空声明都具名拒绝（不扩面）。
        NetworkPolicy::from_entries(&p.network).map_err(|reason| {
            Self::deny(
                manifest,
                kind,
                format!("invalid_permission_declaration[network]: {reason}"),
            )
        })?;
        if !p.network.is_empty() {
            return Err(Self::deny(
                manifest,
                kind,
                "unsupported_permission[network]: 该 unified runtime 没有真实网络强制点；                 受支持路径默认拒绝，不把未强制声明当作允许"
                    .to_string(),
            ));
        }

        // 2) filesystem：仅 WASM 有 preopen 强制点（条目必须绝对路径、无 ..、无控制字符）；
        //    其它受支持路径无法强制则拒绝。
        match kind {
            UnifiedRuntimeKind::Wasm => {
                validate_filesystem_entries(&p.filesystem).map_err(|reason| {
                    Self::deny(
                        manifest,
                        kind,
                        format!("invalid_permission_declaration[filesystem]: {reason}"),
                    )
                })?
            }
            UnifiedRuntimeKind::JsSandbox | UnifiedRuntimeKind::Library => {
                if !p.filesystem.is_empty() {
                    return Err(Self::deny(
                        manifest,
                        kind,
                        "unsupported_permission[filesystem]: 该受支持路径没有可强制的文件系统边界\
                         （JS 无宿主文件 API；库工具未受沙箱约束）；拒绝而不是假装生效"
                            .to_string(),
                    ));
                }
            }
        }

        // 3) execute：受强制路径上没有受支持的子进程能力；声明为 true 即拒绝。
        if p.execute {
            return Err(Self::deny(
                manifest,
                kind,
                "unsupported_permission[execute]: 统一 runtime 不提供受控子进程能力；\
                 旧外部进程只能走显式 --trust-layer（不受 permissions 强制）"
                    .to_string(),
            ));
        }

        // 4) resources：WASM/JS 运行时已接入真实内存/CPU 封顶；
        //    Library 没有受约束运行时，资源声明继续拒绝。
        let has_resources = p.max_memory_mb.is_some() || p.max_cpu_time_ms.is_some();
        match kind {
            UnifiedRuntimeKind::Wasm | UnifiedRuntimeKind::JsSandbox => {
                validate_resource_declarations(&p.max_memory_mb, &p.max_cpu_time_ms).map_err(
                    |reason| {
                        Self::deny(
                            manifest,
                            kind,
                            format!("invalid_permission_declaration[resources]: {reason}"),
                        )
                    },
                )?;
            }
            UnifiedRuntimeKind::Library => {
                if has_resources {
                    return Err(Self::deny(
                        manifest,
                        kind,
                        "unsupported_permission[resources]: Library 工具没有受约束运行时，                         不强制 max_memory_mb/max_cpu_time_ms；拒绝而非宣称已限制"
                            .to_string(),
                    ));
                }
            }
        }

        let mut enforced_parts: Vec<&str> = Vec::new();
        if kind == UnifiedRuntimeKind::Wasm && !p.filesystem.is_empty() {
            enforced_parts.push("filesystem preopen via WASI");
        }
        if has_resources {
            enforced_parts.push("resource limits: memory + cpu_time inside runtime");
        }
        let boundary = if enforced_parts.is_empty() {
            format!(
                "unified-runtime {boundary_suffix}: permissions enforced \
                 (pure computation; no host capability claimed)"
            )
        } else {
            format!(
                "unified-runtime {boundary_suffix}: permissions enforced ({})",
                enforced_parts.join("; ")
            )
        };
        Ok(PermissionReceipt {
            tool: manifest.name.clone(),
            surface: ExecutionSurface::UnifiedRuntime(kind),
            permissions_enforced: true,
            boundary,
        })
    }

    fn deny(manifest: &Manifest, kind: UnifiedRuntimeKind, reason: String) -> ToolError {
        ToolError::PermissionDenied(format!(
            "permission_denied[tool={} layer=unified-runtime runtime={}]: {}",
            manifest.name,
            kind.label(),
            reason
        ))
    }
}

fn validate_filesystem_entries(entries: &[String]) -> Result<(), String> {
    for entry in entries {
        if entry.trim().is_empty() {
            return Err("filesystem entry must not be empty".to_string());
        }
        if entry.chars().any(|c| c.is_control()) {
            return Err(format!(
                "filesystem entry contains control characters: {entry:?}"
            ));
        }
        let path = if let Some(rest) = entry
            .strip_prefix("read:")
            .or_else(|| entry.strip_prefix("write:"))
            .or_else(|| entry.strip_prefix("rw:"))
        {
            rest
        } else {
            entry.as_str()
        };
        if path.trim().is_empty() {
            return Err(format!(
                "filesystem permission prefix has empty path: {entry:?}"
            ));
        }
        if let Some(colon) = entry.find(':') {
            let prefix = &entry[..colon];
            let is_known = matches!(prefix, "read" | "write" | "rw");
            let is_windows_drive =
                prefix.len() == 1 && prefix.chars().all(|c| c.is_ascii_alphabetic());
            if !is_known && !is_windows_drive {
                return Err(format!(
                    "unknown filesystem permission prefix '{prefix}:' in {entry:?}"
                ));
            }
        }
        let p = std::path::Path::new(path);
        if !p.is_absolute() {
            return Err(format!(
                "filesystem preopen path must be absolute: {path:?}"
            ));
        }
        if p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "filesystem preopen path must not contain '..': {path:?}"
            ));
        }
    }
    Ok(())
}

fn validate_resource_declarations(
    max_memory_mb: &Option<u32>,
    max_cpu_time_ms: &Option<u32>,
) -> Result<(), String> {
    if let Some(mb) = max_memory_mb {
        if *mb == 0 {
            return Err("max_memory_mb must be >= 1".to_string());
        }
        let mb_usize = usize::try_from(*mb)
            .map_err(|_| "max_memory_mb does not fit usize".to_string())?;
        mb_usize
            .checked_mul(1024 * 1024)
            .ok_or_else(|| "max_memory_mb overflows byte limit on this platform".to_string())?;
    }
    if let Some(ms) = max_cpu_time_ms {
        if *ms == 0 {
            return Err("max_cpu_time_ms must be >= 1".to_string());
        }
    }
    Ok(())
}

/// 权限拒绝占位工具：保留 manifest 索引，执行一律返回 `PermissionDenied` 且无副作用。
pub struct PermissionDeniedTool {
    manifest: Manifest,
    reason: String,
}

impl PermissionDeniedTool {
    pub fn new(manifest: Manifest, reason: impl Into<String>) -> Self {
        Self {
            manifest,
            reason: reason.into(),
        }
    }
}

impl Tool for PermissionDeniedTool {
    fn name(&self) -> &str {
        &self.manifest.name
    }

    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn execution_surface(&self) -> ExecutionSurface {
        ExecutionSurface::NamedReject
    }

    fn execute(&self, _req: ExecutionRequest) -> Result<ToolOutput, ToolError> {
        eprintln!(
            "[permission-gate] deny tool={} layer=named-reject reason=permission_denied: {}",
            self.manifest.name, self.reason
        );
        Err(ToolError::PermissionDenied(format!(
            "permission_denied[tool={}]: {}（未执行任何进程/网络/文件副作用）",
            self.manifest.name, self.reason
        )))
    }

    fn execute_stream(
        &self,
        _req: ExecutionRequest,
    ) -> Result<Box<dyn Iterator<Item = OutputChunk> + Send>, ToolError> {
        Err(ToolError::PermissionDenied(format!(
            "permission_denied[tool={}]: {}（流式入口同样在副作用前拒绝）",
            self.manifest.name, self.reason
        )))
    }
}

/// 传输层统一执行入口：先过同一个权限门，再调用工具。
///
/// `NamedReject` 占位工具自身已经返回具名拒绝（`runtime_rejected` /
/// `PermissionDenied`），直接调用以保留其更具体的错误信息。
pub fn execute_authorized(tool: &dyn Tool, req: ExecutionRequest) -> Result<ToolOutput, ToolError> {
    // 顺序：freeze → 权限门 → Critical 批准门 → 执行。
    // 权限门拒绝的工具不会创建待批请求；批准前没有任何工具副作用。
    crate::security::check_freeze()?;
    match tool.execution_surface() {
        ExecutionSurface::NamedReject => tool.execute(req),
        surface => {
            let _receipt = PermissionGate::authorize(tool.manifest(), surface)?;
            crate::security::guard_direct_execution(tool.manifest(), &req)?;
            crate::security::with_guarded_execution(|| tool.execute(req))
        }
    }
}

/// 流式执行统一入口（语义同 `execute_authorized`）。
/// 批准门与副作用检查先于建立/返回任何流。
pub fn execute_stream_authorized(
    tool: &dyn Tool,
    req: ExecutionRequest,
) -> Result<Box<dyn Iterator<Item = OutputChunk> + Send>, ToolError> {
    crate::security::check_freeze()?;
    match tool.execution_surface() {
        ExecutionSurface::NamedReject => tool.execute_stream(req),
        surface => {
            let _receipt = PermissionGate::authorize(tool.manifest(), surface)?;
            crate::security::guard_direct_execution(tool.manifest(), &req)?;
            crate::security::with_guarded_execution(|| tool.execute_stream(req))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Permission;
    use std::collections::HashMap;

    fn manifest_with(name: &str, permissions: Permission) -> Manifest {
        Manifest {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            description: "permission test".to_string(),
            executable: "tool.bin".to_string(),
            permissions,
            ..Default::default()
        }
    }

    fn req(name: &str) -> ExecutionRequest {
        ExecutionRequest {
            tool: name.to_string(),
            params: serde_json::json!({}),
            identity_labels: HashMap::new(),
            trace_id: None,
            seen_entropy_bloom: None,
        }
    }

    #[test]
    fn default_pure_computation_is_allowed_in_unified_runtimes() {
        let m = manifest_with("pure", Permission::default());
        for kind in [
            UnifiedRuntimeKind::Wasm,
            UnifiedRuntimeKind::JsSandbox,
            UnifiedRuntimeKind::Library,
        ] {
            let receipt = PermissionGate::authorize(&m, ExecutionSurface::UnifiedRuntime(kind))
                .expect("empty permissions = pure computation allowed");
            assert!(receipt.permissions_enforced, "{kind:?}");
            assert!(!receipt.is_trust_layer());
        }
    }

    #[test]
    fn empty_name_is_always_denied() {
        let m = manifest_with("", Permission::default());
        let err = PermissionGate::authorize(
            &m,
            ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::JsSandbox),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::PermissionDenied(_)));
        assert!(err.to_string().contains("invalid_manifest_identity"));
        // trust-layer 也不能放行无名工具
        let err = PermissionGate::authorize(&m, ExecutionSurface::TrustLayer).unwrap_err();
        assert!(matches!(err, ToolError::PermissionDenied(_)));
    }

    #[test]
    fn network_declaration_is_denied_on_supported_paths() {
        let m = manifest_with(
            "net_tool",
            Permission {
                network: vec!["example.com".to_string()],
                ..Default::default()
            },
        );
        for kind in [
            UnifiedRuntimeKind::Wasm,
            UnifiedRuntimeKind::JsSandbox,
            UnifiedRuntimeKind::Library,
        ] {
            let err =
                PermissionGate::authorize(&m, ExecutionSurface::UnifiedRuntime(kind)).unwrap_err();
            assert!(matches!(err, ToolError::PermissionDenied(_)));
            assert!(
                err.to_string().contains("unsupported_permission[network]"),
                "{err}"
            );
        }
    }

    #[test]
    fn malformed_permission_declarations_are_denied() {
        let bad_network = manifest_with(
            "bad_net",
            Permission {
                network: vec!["bad host".to_string()],
                ..Default::default()
            },
        );
        let err = PermissionGate::authorize(
            &bad_network,
            ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::JsSandbox),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid_permission_declaration[network]"),
            "{err}"
        );

        let bad_fs = manifest_with(
            "bad_fs",
            Permission {
                filesystem: vec!["read:".to_string()],
                ..Default::default()
            },
        );
        let err = PermissionGate::authorize(
            &bad_fs,
            ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::Wasm),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid_permission_declaration[filesystem]"),
            "{err}"
        );

        for bad_path in ["relative/path", "read:../escape", "read:/tmp/a/../b"] {
            let bad_fs = manifest_with(
                "bad_fs_path",
                Permission {
                    filesystem: vec![bad_path.to_string()],
                    ..Default::default()
                },
            );
            let err = PermissionGate::authorize(
                &bad_fs,
                ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::Wasm),
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("invalid_permission_declaration[filesystem]"),
                "{bad_path}: {err}"
            );
        }
    }

    #[test]
    fn wasm_filesystem_declaration_is_allowed_but_other_capabilities_are_denied() {
        let fs_only = manifest_with(
            "wasm_fs",
            Permission {
                filesystem: vec!["read:/tmp/example".to_string()],
                ..Default::default()
            },
        );
        let receipt = PermissionGate::authorize(
            &fs_only,
            ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::Wasm),
        )
        .expect("WASM preopen is an existing enforcement point");
        assert!(receipt.permissions_enforced);
        assert!(receipt.boundary.contains("filesystem preopen"));

        let execute_denied = manifest_with(
            "wasm_bad",
            Permission {
                execute: true,
                ..Default::default()
            },
        );
        let err = PermissionGate::authorize(
            &execute_denied,
            ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::Wasm),
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::PermissionDenied(_)));
        assert!(
            err.to_string().contains("unsupported_permission[execute]"),
            "{err}"
        );

        // Security-2：合法正数资源声明由 WASM 运行时真实封顶，门放行并标明强制。
        for (perm, marker) in [
            (
                Permission {
                    max_memory_mb: Some(64),
                    ..Default::default()
                },
                "memory",
            ),
            (
                Permission {
                    max_cpu_time_ms: Some(1000),
                    ..Default::default()
                },
                "cpu_time",
            ),
            (
                Permission {
                    max_memory_mb: Some(16),
                    max_cpu_time_ms: Some(200),
                    ..Default::default()
                },
                "resource limits",
            ),
        ] {
            let m = manifest_with("wasm_res", perm);
            let receipt = PermissionGate::authorize(
                &m,
                ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::Wasm),
            )
            .expect("WASM resources are enforced in runtime");
            assert!(receipt.permissions_enforced);
            assert!(receipt.boundary.contains("resource limits"), "{}", receipt.boundary);
            assert!(receipt.boundary.contains(marker), "{}", receipt.boundary);
        }

        // 0 声明非法，必须拒绝而不是当作无限制/已强制
        for perm in [
            Permission {
                max_memory_mb: Some(0),
                ..Default::default()
            },
            Permission {
                max_cpu_time_ms: Some(0),
                ..Default::default()
            },
        ] {
            let m = manifest_with("wasm_zero_res", perm);
            let err = PermissionGate::authorize(
                &m,
                ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::Wasm),
            )
            .unwrap_err();
            assert!(matches!(err, ToolError::PermissionDenied(_)));
            assert!(
                err.to_string()
                    .contains("invalid_permission_declaration[resources]"),
                "{err}"
            );
        }
    }

    #[test]
    fn js_and_library_cannot_claim_filesystem_or_execute() {
        for perm in [
            Permission {
                filesystem: vec!["read:/tmp".to_string()],
                ..Default::default()
            },
            Permission {
                execute: true,
                ..Default::default()
            },
        ] {
            for kind in [UnifiedRuntimeKind::JsSandbox, UnifiedRuntimeKind::Library] {
                let m = manifest_with("limited", perm.clone());
                let err = PermissionGate::authorize(&m, ExecutionSurface::UnifiedRuntime(kind))
                    .unwrap_err();
                assert!(matches!(err, ToolError::PermissionDenied(_)));
                assert!(err.to_string().contains("unsupported_permission"), "{err}");
            }
        }
    }

    #[test]
    fn js_resources_are_enforced_but_library_resources_remain_denied() {
        for perm in [
            Permission {
                max_memory_mb: Some(16),
                ..Default::default()
            },
            Permission {
                max_cpu_time_ms: Some(200),
                ..Default::default()
            },
        ] {
            let m = manifest_with("js_res", perm.clone());
            let receipt = PermissionGate::authorize(
                &m,
                ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::JsSandbox),
            )
            .expect("JS runtime enforces resource limits");
            assert!(receipt.permissions_enforced);
            assert!(receipt.boundary.contains("resource limits"), "{}", receipt.boundary);

            let m = manifest_with("lib_res", perm.clone());
            let err = PermissionGate::authorize(
                &m,
                ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::Library),
            )
            .unwrap_err();
            assert!(matches!(err, ToolError::PermissionDenied(_)));
            assert!(
                err.to_string().contains("unsupported_permission[resources]"),
                "{err}"
            );
        }

        for perm in [
            Permission {
                max_memory_mb: Some(0),
                ..Default::default()
            },
            Permission {
                max_cpu_time_ms: Some(0),
                ..Default::default()
            },
        ] {
            let m = manifest_with("js_zero_res", perm);
            let err = PermissionGate::authorize(
                &m,
                ExecutionSurface::UnifiedRuntime(UnifiedRuntimeKind::JsSandbox),
            )
            .unwrap_err();
            assert!(matches!(err, ToolError::PermissionDenied(_)));
            assert!(
                err.to_string()
                    .contains("invalid_permission_declaration[resources]"),
                "{err}"
            );
        }
    }

    #[test]
    fn trust_layer_is_explicitly_not_permission_enforced() {
        let m = manifest_with(
            "legacy",
            Permission {
                network: vec!["example.com".to_string()],
                filesystem: vec!["read".to_string()],
                execute: false,
                max_memory_mb: Some(1),
                max_cpu_time_ms: Some(1),
            },
        );
        let receipt = PermissionGate::authorize(&m, ExecutionSurface::TrustLayer).unwrap();
        assert!(!receipt.permissions_enforced);
        assert!(receipt.is_trust_layer());
        assert!(receipt.boundary.contains("NOT enforced"));
        assert!(receipt.boundary.contains("not a sandbox"));
    }

    #[test]
    fn native_http_requires_allowlist_and_rejects_unenforced_claims() {
        let empty = manifest_with("targeted_scraper", Permission::default());
        let err = PermissionGate::authorize(&empty, ExecutionSurface::NativeHttp).unwrap_err();
        assert!(matches!(err, ToolError::PermissionDenied(_)));
        assert!(
            err.to_string().contains("network_allowlist_required"),
            "{err}"
        );

        let allowed = manifest_with(
            "targeted_scraper",
            Permission {
                network: vec![
                    "example.com".into(),
                    "*.api.example.com".into(),
                    "127.0.0.1".into(),
                ],
                ..Default::default()
            },
        );
        let receipt = PermissionGate::authorize(&allowed, ExecutionSurface::NativeHttp)
            .expect("valid non-empty allowlist is enforced by NativeHttp");
        assert!(receipt.permissions_enforced);
        assert!(receipt.boundary.contains("native-http"), "{}", receipt.boundary);

        let invalid = manifest_with(
            "targeted_scraper",
            Permission {
                network: vec!["http://example.com/path".into()],
                ..Default::default()
            },
        );
        let err = PermissionGate::authorize(&invalid, ExecutionSurface::NativeHttp).unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid_permission_declaration[network]"),
            "{err}"
        );

        for (perm, marker) in [
            (
                Permission {
                    network: vec!["example.com".into()],
                    filesystem: vec!["read:/tmp".into()],
                    ..Default::default()
                },
                "unsupported_permission[filesystem]",
            ),
            (
                Permission {
                    network: vec!["example.com".into()],
                    execute: true,
                    ..Default::default()
                },
                "unsupported_permission[execute]",
            ),
            (
                Permission {
                    network: vec!["example.com".into()],
                    max_memory_mb: Some(8),
                    ..Default::default()
                },
                "unsupported_permission[resources]",
            ),
        ] {
            let m = manifest_with("targeted_scraper", perm);
            let err = PermissionGate::authorize(&m, ExecutionSurface::NativeHttp).unwrap_err();
            assert!(matches!(err, ToolError::PermissionDenied(_)));
            assert!(err.to_string().contains(marker), "{err}");
        }
    }

    #[test]
    fn permission_denied_tool_returns_named_error_without_side_effects() {
        let m = manifest_with("denied", Permission::default());
        let tool = PermissionDeniedTool::new(m, "unsupported_permission[execute]");
        let err = execute_authorized(&tool, req("denied")).unwrap_err();
        assert!(matches!(err, ToolError::PermissionDenied(_)));
        let msg = err.to_string();
        assert!(msg.contains("permission denied"), "{msg}");
        assert!(msg.contains("permission_denied[tool=denied]"), "{msg}");
        assert!(msg.contains("未执行任何进程/网络/文件副作用"), "{msg}");
    }
}
