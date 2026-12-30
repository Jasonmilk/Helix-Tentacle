//! tentacle-transport-grpc — gRPC 传输层（tonic + proto，对接 Anaphase-Helix）
//!
//! P4-T1：gRPC 传输层基础实现。
//! 端点：
//! - ListManifests  ↔ GET  /v1/manifest（说明书索引，渐进披露）
//! - GetManifest     ↔ GET  /v1/tools/{name}/manifest（完整说明书）
//! - ExecuteTool     ↔ POST /v1/tools/{name}/execute（执行工具）
//! - ExecuteToolStream ↔ POST /v1/tools/{name}/execute_stream（流式执行）
//!
//! 与 HTTP 传输层共享同一个 ToolRegistry，无状态冲突。
//! 凭证标签流转（四修正1）：identity_labels 字段传递标签，不传递明文凭证。

pub mod proto {
    tonic::include_proto!("tentacle.v1");
}

use proto::tentacle_service_server::{TentacleService, TentacleServiceServer};
use proto::*;
use std::sync::Arc;
use tentacle_core::approval::{unix_now_secs, CallerIdentity, SecurityRuntime};
use tentacle_core::caller_auth::{AuthenticatedCaller, CallerAuthOutcome, CallerKeyring};
use tentacle_core::execute_authorized_with_context;
use tentacle_core::manifest::{Manifest, ManifestIndex, SecurityLevel};
use tentacle_core::registry::ToolRegistry;
use tentacle_core::tool::{ExecutionRequest, StopReason, Tool, ToolOutput};
use tentacle_core::ToolError;
use tokio::sync::Mutex;
use tonic::{Request, Response, Status};

pub const APPROVAL_HANDLE_METADATA: &str = "x-tentacle-approval-handle";

/// gRPC 服务端状态
#[derive(Clone)]
pub struct GrpcState {
    pub registry: Arc<Mutex<ToolRegistry>>,
    /// 每调用方密钥表（SD-05）：默认空表 => 全部方法 fail-closed UNAVAILABLE。
    pub caller_keys: Arc<CallerKeyring>,
    /// 持久 Critical 审批/停止态运行时（可选；未配置时 Critical fail-closed）。
    pub security: Option<Arc<SecurityRuntime>>,
}

impl GrpcState {
    pub fn new(registry: ToolRegistry) -> Self {
        Self {
            registry: Arc::new(Mutex::new(registry)),
            caller_keys: Arc::new(CallerKeyring::empty()),
            security: None,
        }
    }

    pub fn with_caller_keys(mut self, caller_keys: Arc<CallerKeyring>) -> Self {
        self.caller_keys = caller_keys;
        self
    }

    pub fn with_security_runtime(mut self, security: Option<Arc<SecurityRuntime>>) -> Self {
        self.security = security;
        self
    }

    /// 注册已实例化的工具（用于内置工具或测试）
    pub async fn register_tool(
        &self,
        tool: Arc<dyn Tool>,
    ) -> Result<(), tentacle_core::error::RegistryError> {
        self.registry.lock().await.register_tool(tool)
    }

    fn authenticate(
        &self,
        metadata: &tonic::metadata::MetadataMap,
        required_scope: &str,
    ) -> Result<AuthenticatedCaller, Status> {
        if self.caller_keys.is_empty() {
            return Err(Status::unavailable(
                "GATE_AUTH_UNAVAILABLE: empty caller key table",
            ));
        }
        let raw = metadata.get("authorization").and_then(|v| v.to_str().ok());
        match self.caller_keys.verify_bearer(raw, unix_now_secs()) {
            CallerAuthOutcome::Missing => Err(Status::unauthenticated(
                "AUTH_MISSING: caller authentication required",
            )),
            CallerAuthOutcome::Invalid(_reason) => Err(Status::unauthenticated(
                "INVALID_TOKEN: caller authentication failed",
            )),
            CallerAuthOutcome::Authenticated(caller) => {
                if !caller.has_scope(required_scope) {
                    Err(Status::permission_denied(format!(
                        "INSUFFICIENT_SCOPE: required scope={required_scope}"
                    )))
                } else {
                    Ok(caller)
                }
            }
        }
    }
}

fn approval_handle_from_metadata(metadata: &tonic::metadata::MetadataMap) -> Option<String> {
    metadata
        .get(APPROVAL_HANDLE_METADATA)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

fn map_tool_error(err: ToolError) -> Status {
    match err {
        ToolError::PermissionDenied(detail) => {
            Status::permission_denied(format!("permission denied: {}", detail))
        }
        ToolError::ApprovalPending(challenge) => {
            let payload = serde_json::to_string(&challenge)
                .unwrap_or_else(|_| "{\"code\":\"APPROVAL_PENDING\"}".to_string());
            Status::failed_precondition(format!("APPROVAL_PENDING: {}", payload))
        }
        ToolError::ApprovalDenied(detail) => {
            Status::permission_denied(format!("APPROVAL_DENIED: {}", detail))
        }
        ToolError::ExecutionFrozen(detail) => {
            Status::permission_denied(format!("EXECUTION_FROZEN: {}", detail))
        }
        ToolError::ApprovalUnavailable(detail) => {
            Status::unavailable(format!("APPROVAL_UNAVAILABLE: {}", detail))
        }
        ToolError::SecurityStateUnavailable(detail) => {
            Status::unavailable(format!("SECURITY_STATE_UNAVAILABLE: {}", detail))
        }
        other => Status::internal(format!("execution failed: {}", other)),
    }
}

/// Tentacle gRPC 服务实现
pub struct TentacleGrpcService {
    state: GrpcState,
}

impl TentacleGrpcService {
    pub fn new(state: GrpcState) -> Self {
        Self { state }
    }

    /// 构建 gRPC 服务（用于 Server::builder）
    pub fn into_server(self) -> TentacleServiceServer<Self> {
        TentacleServiceServer::new(self)
    }
}

#[async_trait::async_trait]
impl TentacleService for TentacleGrpcService {
    type ExecuteToolStreamStream =
        tokio_stream::Iter<std::vec::IntoIter<Result<ExecuteToolStreamResponse, Status>>>;

    async fn list_manifests(
        &self,
        request: Request<ListManifestsRequest>,
    ) -> Result<Response<ListManifestsResponse>, Status> {
        self.state
            .authenticate(request.metadata(), "manifest:read")?;
        let registry = self.state.registry.lock().await;
        let index = registry.index();
        let manifests = index
            .into_iter()
            .map(|idx| {
                // parameter_names from the full manifest schema — the tool
                // schema is the single source of truth for call shapes
                // (2026-09-09: models must not guess parameter names).
                let params = registry
                    .get_manifest(&idx.name)
                    .and_then(|m| {
                        m.parameters_schema
                            .get("properties")
                            .and_then(|p| p.as_object())
                    })
                    .map(|props| props.keys().cloned().collect())
                    .unwrap_or_default();
                let tags = registry
                    .get_manifest(&idx.name)
                    .map(|m| m.tags.clone())
                    .unwrap_or_default();
                manifest_index_to_proto_with_params(idx, params, tags)
            })
            .collect();
        Ok(Response::new(ListManifestsResponse { manifests }))
    }

    async fn get_manifest(
        &self,
        request: Request<GetManifestRequest>,
    ) -> Result<Response<GetManifestResponse>, Status> {
        self.state
            .authenticate(request.metadata(), "manifest:read")?;
        let name = request.into_inner().name;
        let registry = self.state.registry.lock().await;
        match registry.get_manifest(&name) {
            Some(m) => Ok(Response::new(GetManifestResponse {
                manifest: Some(manifest_to_proto(m)),
            })),
            None => Err(Status::not_found(format!("tool not found: {}", name))),
        }
    }

    async fn execute_tool(
        &self,
        request: Request<ExecuteToolRequest>,
    ) -> Result<Response<ExecuteToolResponse>, Status> {
        let caller = self.state.authenticate(request.metadata(), "execute")?;
        let approval_handle = approval_handle_from_metadata(request.metadata());
        let req = request.into_inner();

        // 校验工具名
        if req.tool.is_empty() {
            return Err(Status::invalid_argument("tool name is required"));
        }

        let registry = self.state.registry.lock().await;
        let tool = match registry.get_tool(&req.tool) {
            Some(t) => t.clone(),
            None => {
                return Err(Status::not_found(format!(
                    "tool not found or not instantiated: {}",
                    req.tool
                )))
            }
        };
        drop(registry);

        // 构建执行请求
        let params: serde_json::Value =
            serde_json::from_str(&req.params).unwrap_or(serde_json::json!({}));
        let execution_req = ExecutionRequest {
            tool: req.tool.clone(),
            params,
            identity_labels: req.identity_labels,
            trace_id: if req.trace_id.is_empty() {
                None
            } else {
                Some(req.trace_id)
            },
            seen_entropy_bloom: if req.seen_entropy_bloom.is_empty() {
                None
            } else {
                Some(req.seen_entropy_bloom)
            },
        };

        // 执行工具（freeze → 权限门 → Critical 批准门统一在核心入口内）
        let tool_clone = tool.clone();
        let security = self.state.security.clone();
        let caller_identity = CallerIdentity::grpc(&caller);
        let result = tokio::task::spawn_blocking(move || {
            execute_authorized_with_context(
                tool_clone.as_ref(),
                execution_req,
                security,
                caller_identity,
                approval_handle,
            )
        })
        .await
        .map_err(|e| Status::internal(format!("task join error: {}", e)))?;

        match result {
            Ok(output) => Ok(Response::new(tool_output_to_proto(output))),
            Err(e) => Err(map_tool_error(e)),
        }
    }

    /// 流式执行（简化为一次性输出，完整流式在后续优化）
    async fn execute_tool_stream(
        &self,
        request: Request<ExecuteToolRequest>,
    ) -> Result<Response<Self::ExecuteToolStreamStream>, Status> {
        let caller = self.state.authenticate(request.metadata(), "execute")?;
        let approval_handle = approval_handle_from_metadata(request.metadata());
        let req = request.into_inner();

        if req.tool.is_empty() {
            return Err(Status::invalid_argument("tool name is required"));
        }

        let registry = self.state.registry.lock().await;
        let tool = match registry.get_tool(&req.tool) {
            Some(t) => t.clone(),
            None => {
                return Err(Status::not_found(format!(
                    "tool not found or not instantiated: {}",
                    req.tool
                )))
            }
        };
        drop(registry);

        let params: serde_json::Value =
            serde_json::from_str(&req.params).unwrap_or(serde_json::json!({}));
        let execution_req = ExecutionRequest {
            tool: req.tool.clone(),
            params,
            identity_labels: req.identity_labels,
            trace_id: if req.trace_id.is_empty() {
                None
            } else {
                Some(req.trace_id)
            },
            seen_entropy_bloom: if req.seen_entropy_bloom.is_empty() {
                None
            } else {
                Some(req.seen_entropy_bloom)
            },
        };

        let tool_clone = tool.clone();
        let security = self.state.security.clone();
        let caller_identity = CallerIdentity::grpc(&caller);
        let result = tokio::task::spawn_blocking(move || {
            execute_authorized_with_context(
                tool_clone.as_ref(),
                execution_req,
                security,
                caller_identity,
                approval_handle,
            )
        })
        .await
        .map_err(|e| Status::internal(format!("task join error: {}", e)))?;

        let output = match result {
            Ok(output) => output,
            Err(e) => return Err(map_tool_error(e)),
        };
        let data = serde_json::to_string(&output).unwrap_or_default();

        // 简化：一次性输出，然后 done
        let response = ExecuteToolStreamResponse { data, done: true };
        let stream: Self::ExecuteToolStreamStream = tokio_stream::iter(vec![Ok(response)]);
        Ok(Response::new(stream))
    }
}

// === 类型转换函数 ===

fn manifest_index_to_proto(index: ManifestIndex) -> proto::ManifestIndex {
    manifest_index_to_proto_with_params(index, Vec::new(), Vec::new())
}

fn manifest_index_to_proto_with_params(
    index: ManifestIndex,
    parameter_names: Vec<String>,
    tags: Vec<String>,
) -> proto::ManifestIndex {
    proto::ManifestIndex {
        name: index.name,
        description: index.description,
        version: index.version,
        security_level: security_level_to_string(index.security_level),
        parameter_names,
        tags,
    }
}

fn manifest_to_proto(manifest: &Manifest) -> proto::Manifest {
    proto::Manifest {
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        description: manifest.description.clone(),
        executable: manifest.executable.clone(),
        integrity: Some(proto::Integrity {
            algorithm: manifest.integrity.algorithm.clone(),
            hash: manifest.integrity.hash.clone(),
        }),
        parameters_schema: serde_json::to_string(&manifest.parameters_schema).unwrap_or_default(),
        tags: manifest.tags.clone(),
        security_level: security_level_to_string(manifest.security_level.clone()),
        timeout_ms: manifest.timeout_ms,
        foraging_config: Some(proto::ForagingConfig {
            enabled: manifest.foraging_config.enabled,
            threshold_delta: manifest.foraging_config.threshold_delta,
            max_pages_per_session: manifest.foraging_config.max_pages_per_session,
        }),
    }
}

fn tool_output_to_proto(output: ToolOutput) -> ExecuteToolResponse {
    ExecuteToolResponse {
        ok: output.ok,
        data: output
            .data
            .map(|d| serde_json::to_string(&d).unwrap_or_default())
            .unwrap_or_default(),
        error: output.error.unwrap_or_default(),
        stop_reason: output.stop_reason.map(stop_reason_to_proto),
        duration_ms: output.duration_ms.unwrap_or(0),
    }
}

fn stop_reason_to_proto(reason: StopReason) -> proto::StopReason {
    match reason {
        StopReason::LowInformationGain {
            last_gain,
            threshold,
        } => proto::StopReason {
            reason: Some(proto::stop_reason::Reason::LowInformationGain(
                proto::LowInformationGain {
                    last_gain,
                    threshold,
                },
            )),
        },
        StopReason::MaxPagesReached { pages } => proto::StopReason {
            reason: Some(proto::stop_reason::Reason::MaxPagesReached(
                proto::MaxPagesReached { pages },
            )),
        },
        StopReason::ZeroGainStreak { consecutive_pages } => proto::StopReason {
            reason: Some(proto::stop_reason::Reason::ZeroGainStreak(
                proto::ZeroGainStreak { consecutive_pages },
            )),
        },
    }
}

fn security_level_to_string(level: SecurityLevel) -> String {
    match level {
        SecurityLevel::Normal => "normal".to_string(),
        SecurityLevel::Critical => "critical".to_string(),
    }
}

/// 启动 gRPC 服务端
pub async fn serve(state: GrpcState, addr: &str) -> Result<(), Box<dyn std::error::Error>> {
    let addr = addr.parse()?;
    let service = TentacleGrpcService::new(state);
    tonic::transport::Server::builder()
        .add_service(service.into_server())
        .serve(addr)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tentacle_core::caller_auth::{sha256_secret_hex, CallerKeyring};
    use tentacle_core::manifest::{Integrity, Manifest, SecurityLevel};
    use tentacle_core::tool::{ExecutionRequest, ToolOutput};
    use tentacle_core::ToolError;

    const TEST_SECRET: &str = "unit-secret";

    fn test_keyring() -> Arc<CallerKeyring> {
        Arc::new(
            CallerKeyring::from_json_str(
                &serde_json::json!({
                    "service": "tentacle",
                    "keys": [{
                        "key_id": "alice",
                        "principal": "alice@example",
                        "key_sha256": sha256_secret_hex(TEST_SECRET),
                        "allowed_scopes": ["execute", "manifest:read"]
                    }]
                })
                .to_string(),
            )
            .unwrap(),
        )
    }

    fn authed<T>(message: T) -> Request<T> {
        let mut req = Request::new(message);
        req.metadata_mut().insert(
            "authorization",
            format!("Bearer alice.{TEST_SECRET}").parse().unwrap(),
        );
        req
    }

    struct MockTool {
        manifest: Manifest,
    }

    impl Tool for MockTool {
        fn name(&self) -> &str {
            &self.manifest.name
        }
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
        fn execute(&self, _req: ExecutionRequest) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::success(serde_json::json!({"result": "ok"})))
        }
    }

    async fn test_state() -> GrpcState {
        let state = GrpcState::new(ToolRegistry::new()).with_caller_keys(test_keyring());
        let m = Manifest {
            name: "mock".into(),
            version: "1.0".into(),
            description: "test tool".into(),
            executable: "mock.wasm".into(),
            integrity: Integrity::sha256("abc"),
            security_level: SecurityLevel::Normal,
            ..Default::default()
        };
        state
            .register_tool(Arc::new(MockTool { manifest: m }))
            .await
            .unwrap();
        state
    }

    #[tokio::test]
    async fn test_list_manifests() {
        let service = TentacleGrpcService::new(test_state().await);
        let request = authed(ListManifestsRequest {});
        let response = service.list_manifests(request).await.unwrap();
        let manifests = response.into_inner().manifests;
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].name, "mock");
        assert_eq!(manifests[0].security_level, "normal");
    }

    #[tokio::test]
    async fn test_get_manifest() {
        let service = TentacleGrpcService::new(test_state().await);
        let request = authed(GetManifestRequest {
            name: "mock".into(),
        });
        let response = service.get_manifest(request).await.unwrap();
        let manifest = response.into_inner().manifest.unwrap();
        assert_eq!(manifest.name, "mock");
        assert_eq!(manifest.version, "1.0");
    }

    #[tokio::test]
    async fn test_get_manifest_not_found() {
        let service = TentacleGrpcService::new(test_state().await);
        let request = authed(GetManifestRequest {
            name: "nonexistent".into(),
        });
        let result = service.get_manifest(request).await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn test_execute_tool() {
        let service = TentacleGrpcService::new(test_state().await);
        let request = authed(ExecuteToolRequest {
            tool: "mock".into(),
            params: "{}".to_string(),
            identity_labels: HashMap::new(),
            trace_id: "trace-123".to_string(),
            seen_entropy_bloom: String::new(),
        });
        let response = service.execute_tool(request).await.unwrap();
        let output = response.into_inner();
        assert!(output.ok);
        let data: serde_json::Value = serde_json::from_str(&output.data).unwrap();
        assert_eq!(data["result"], "ok");
    }

    #[tokio::test]
    async fn test_execute_tool_not_found() {
        let service = TentacleGrpcService::new(test_state().await);
        let request = authed(ExecuteToolRequest {
            tool: "nonexistent".into(),
            params: "{}".to_string(),
            identity_labels: HashMap::new(),
            trace_id: String::new(),
            seen_entropy_bloom: String::new(),
        });
        let result = service.execute_tool(request).await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn test_execute_tool_empty_name() {
        let service = TentacleGrpcService::new(test_state().await);
        let request = authed(ExecuteToolRequest {
            tool: String::new(),
            params: "{}".to_string(),
            identity_labels: HashMap::new(),
            trace_id: String::new(),
            seen_entropy_bloom: String::new(),
        });
        let result = service.execute_tool(request).await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code(), tonic::Code::InvalidArgument);
    }

    #[tokio::test]
    async fn test_execute_tool_stream() {
        let service = TentacleGrpcService::new(test_state().await);
        let request = authed(ExecuteToolRequest {
            tool: "mock".into(),
            params: "{}".to_string(),
            identity_labels: HashMap::new(),
            trace_id: String::new(),
            seen_entropy_bloom: String::new(),
        });
        let response = service.execute_tool_stream(request).await.unwrap();
        let mut stream = response.into_inner();
        // 简化实现：一次性输出，然后 done
        use tokio_stream::StreamExt;
        if let Some(chunk) = stream.next().await {
            let chunk = chunk.unwrap();
            assert!(chunk.done);
            assert!(!chunk.data.is_empty());
        } else {
            panic!("expected at least one chunk");
        }
    }

    #[tokio::test]
    async fn test_identity_labels_passthrough() {
        // 验证凭证标签流转（四修正1）：identity_labels 字段传递，不传递明文凭证
        let service = TentacleGrpcService::new(test_state().await);
        let mut labels = HashMap::new();
        labels.insert("weibo".to_string(), "weibo_session_1".to_string());
        let request = authed(ExecuteToolRequest {
            tool: "mock".into(),
            params: "{}".to_string(),
            identity_labels: labels,
            trace_id: String::new(),
            seen_entropy_bloom: String::new(),
        });
        let response = service.execute_tool(request).await.unwrap();
        assert!(response.into_inner().ok);
    }

    async fn permission_denied_state() -> GrpcState {
        let state = GrpcState::new(ToolRegistry::new()).with_caller_keys(test_keyring());
        let m = Manifest {
            name: "denied".into(),
            version: "1.0".into(),
            description: "permission denied tool".into(),
            executable: "denied.js".into(),
            integrity: Integrity::sha256("abc"),
            security_level: SecurityLevel::Normal,
            ..Default::default()
        };
        state
            .register_tool(Arc::new(
                tentacle_core::permission::PermissionDeniedTool::new(
                    m,
                    "unsupported_permission[network]: allowlist not implemented",
                ),
            ))
            .await
            .unwrap();
        state
    }

    #[tokio::test]
    async fn test_execute_tool_permission_denied_maps_to_status() {
        let service = TentacleGrpcService::new(permission_denied_state().await);
        let request = authed(ExecuteToolRequest {
            tool: "denied".into(),
            params: "{}".to_string(),
            ..Default::default()
        });
        let err = service.execute_tool(request).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert!(
            err.message().contains("permission denied"),
            "{}",
            err.message()
        );
        assert!(
            err.message().contains("unsupported_permission[network]"),
            "{}",
            err.message()
        );
    }

    #[tokio::test]
    async fn test_execute_tool_stream_permission_denied_maps_to_status() {
        let service = TentacleGrpcService::new(permission_denied_state().await);
        let request = authed(ExecuteToolRequest {
            tool: "denied".into(),
            params: "{}".to_string(),
            ..Default::default()
        });
        let err = service.execute_tool_stream(request).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert!(
            err.message().contains("permission denied"),
            "{}",
            err.message()
        );
    }

    #[tokio::test]
    async fn test_caller_auth_required_for_all_grpc_methods() {
        // 空密钥表 -> UNAVAILABLE
        let empty_service = TentacleGrpcService::new(GrpcState::new(ToolRegistry::new()));
        let err = empty_service
            .list_manifests(Request::new(ListManifestsRequest {}))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
        assert!(
            err.message().contains("GATE_AUTH_UNAVAILABLE"),
            "{}",
            err.message()
        );

        let service = TentacleGrpcService::new(test_state().await);
        let err = service
            .list_manifests(Request::new(ListManifestsRequest {}))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert!(err.message().contains("AUTH_MISSING"), "{}", err.message());

        let mut bad = Request::new(ExecuteToolRequest {
            tool: "mock".into(),
            params: "{}".into(),
            ..Default::default()
        });
        bad.metadata_mut().insert(
            "authorization",
            "Bearer alice.wrong-secret".parse().unwrap(),
        );
        let err = service.execute_tool(bad).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        assert!(err.message().contains("INVALID_TOKEN"), "{}", err.message());
        assert!(!err.message().contains("wrong-secret"), "{}", err.message());
    }

    #[tokio::test]
    async fn test_caller_auth_rejects_revoked_expired_and_insufficient_scope() {
        use tentacle_core::caller_auth::sha256_secret_hex;

        let keyring = Arc::new(
            CallerKeyring::from_json_str(
                &serde_json::json!({
                    "service": "tentacle",
                    "keys": [
                        {
                            "key_id": "dave",
                            "principal": "dave@example",
                            "key_sha256": sha256_secret_hex("dave-secret"),
                            "allowed_scopes": ["manifest:read"]
                        },
                        {
                            "key_id": "bob",
                            "principal": "bob@example",
                            "key_sha256": sha256_secret_hex("bob-secret"),
                            "allowed_scopes": ["execute", "manifest:read"],
                            "revoked": true
                        },
                        {
                            "key_id": "carol",
                            "principal": "carol@example",
                            "key_sha256": sha256_secret_hex("carol-secret"),
                            "allowed_scopes": ["execute", "manifest:read"],
                            "not_after": "2000-01-01T00:00:00Z"
                        }
                    ]
                })
                .to_string(),
            )
            .unwrap(),
        );
        let state = GrpcState::new(ToolRegistry::new()).with_caller_keys(keyring);
        let service = TentacleGrpcService::new(state.clone());

        fn with_bearer<T>(message: T, credential: &str) -> Request<T> {
            let mut req = Request::new(message);
            req.metadata_mut()
                .insert("authorization", format!("Bearer {credential}").parse().unwrap());
            req
        }

        // 只读 scope：manifest 可读，execute 拒绝（INSUFFICIENT_SCOPE）。
        let ok = service
            .list_manifests(with_bearer(ListManifestsRequest {}, "dave.dave-secret"))
            .await;
        assert!(ok.is_ok(), "manifest:read scope should list: {ok:?}");
        let err = service
            .execute_tool(with_bearer(
                ExecuteToolRequest {
                    tool: "mock".into(),
                    params: "{}".into(),
                    ..Default::default()
                },
                "dave.dave-secret",
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        assert!(err.message().contains("INSUFFICIENT_SCOPE"), "{}", err.message());

        // 吊销/过期：统一 INVALID_TOKEN，不泄露密钥或原因。
        for (credential, secret) in [
            ("bob.bob-secret", "bob-secret"),
            ("carol.carol-secret", "carol-secret"),
        ] {
            let err = service
                .list_manifests(with_bearer(ListManifestsRequest {}, credential))
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::Unauthenticated);
            assert!(err.message().contains("INVALID_TOKEN"), "{}", err.message());
            assert!(!err.message().contains(secret), "{}", err.message());
            assert!(!err.message().contains("revoked"), "{}", err.message());
            assert!(!err.message().contains("expired"), "{}", err.message());
        }
    }
}
