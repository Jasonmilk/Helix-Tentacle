//! tentacle-transport-http — HTTP 传输层（axum RESTful + SSE）
//!
//! 端点：
//! - GET  /v1/manifest              → 说明书索引（渐进披露）
//! - GET  /v1/tools/{name}/manifest → 完整说明书
//! - POST /v1/tools/{name}/execute  → 执行工具
//! - POST /v1/tools/{name}/execute_stream → SSE 流式执行

use axum::{
    extract::{Path, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{sse::Event, IntoResponse, Response, Sse},
    routing::{get, post},
    Extension, Json, Router,
};
use futures::stream;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use tentacle_core::{
    approval::{unix_now_secs, ApprovalChallenge, CallerIdentity, SecurityRuntime},
    caller_auth::{AuthenticatedCaller, CallerAuthOutcome, CallerKeyring},
    execute_authorized_with_context,
    metrics::{InMemoryMetrics, MetricsCollector},
    redact::Redactor,
    registry::{ScanReport, ToolRegistry},
    tool::{ExecutionRequest, Tool},
    ToolError,
};
use tower_http::cors::CorsLayer;

/// 原调用方批准后 resume 时携带的句柄头（与 HTTP 调用方认证分离）。
pub const APPROVAL_HANDLE_HEADER: &str = "x-tentacle-approval-handle";

/// 应用状态
#[derive(Clone)]
pub struct AppState {
    pub registry: Arc<Mutex<ToolRegistry>>,
    pub redactor: Arc<Redactor>,
    /// 每调用方密钥表（SD-05）：默认空表 => 所有 HTTP 请求 fail-closed 503。
    pub caller_keys: Arc<CallerKeyring>,
    /// 持久 Critical 审批/停止态运行时（可选；未配置时 Critical fail-closed）。
    pub security: Option<Arc<SecurityRuntime>>,
    /// 指标收集器（P5-T3：可观测性）
    pub metrics: Arc<InMemoryMetrics>,
}

impl AppState {
    pub fn new(registry: ToolRegistry) -> Self {
        let metrics = Arc::new(InMemoryMetrics::new());
        tentacle_core::metrics::register_standard_metrics(metrics.as_ref());
        Self {
            registry: Arc::new(Mutex::new(registry)),
            redactor: Arc::new(Redactor::default()),
            caller_keys: Arc::new(CallerKeyring::empty()),
            security: None,
            metrics,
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

    /// 扫描插件目录
    pub fn scan_plugins(&self) -> Result<ScanReport, tentacle_core::error::RegistryError> {
        self.registry.lock().unwrap().scan_plugins()
    }

    /// 注册已实例化的工具（用于内置工具或测试）
    pub fn register_tool(
        &self,
        tool: Arc<dyn Tool>,
    ) -> Result<(), tentacle_core::error::RegistryError> {
        self.registry.lock().unwrap().register_tool(tool)
    }
}

/// 构建 HTTP 路由（全部端点先经过调用方认证中间件）。
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/manifest", get(list_manifests))
        .route("/v1/tools/:name/manifest", get(get_manifest))
        .route("/v1/tools/:name/execute", post(execute_tool))
        .route("/v1/tools/:name/execute_stream", post(execute_stream))
        .route("/metrics", get(metrics_endpoint))
        .layer(CorsLayer::permissive())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

fn required_scope_for_path(path: &str) -> &'static str {
    if path.starts_with("/v1/tools/")
        && (path.ends_with("/execute") || path.ends_with("/execute_stream"))
    {
        "execute"
    } else {
        "manifest:read"
    }
}

/// 调用方认证中间件：在任何处理器/参数解析/副作用之前认证。
async fn auth_middleware(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    if state.caller_keys.is_empty() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "gate_auth_unavailable",
                "code": "GATE_AUTH_UNAVAILABLE"
            })),
        )
            .into_response();
    }
    let raw = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let authenticated = match state.caller_keys.verify_bearer(raw, unix_now_secs()) {
        CallerAuthOutcome::Missing => {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer")],
                Json(serde_json::json!({
                    "error": "auth_missing",
                    "code": "AUTH_MISSING"
                })),
            )
                .into_response();
        }
        CallerAuthOutcome::Invalid(_reason) => {
            return (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Bearer error=\"invalid_token\"")],
                Json(serde_json::json!({
                    "error": "invalid_token",
                    "code": "INVALID_TOKEN"
                })),
            )
                .into_response();
        }
        CallerAuthOutcome::Authenticated(caller) => caller,
    };
    let required_scope = required_scope_for_path(request.uri().path());
    if !authenticated.has_scope(required_scope) {
        return (
            StatusCode::FORBIDDEN,
            [(
                header::WWW_AUTHENTICATE,
                format!("Bearer error=\"insufficient_scope\", scope=\"{required_scope}\""),
            )],
            Json(serde_json::json!({
                "error": "insufficient_scope",
                "code": "INSUFFICIENT_SCOPE",
                "required_scope": required_scope
            })),
        )
            .into_response();
    }
    request.extensions_mut().insert(authenticated);
    next.run(request).await
}

/// GET /metrics — Prometheus 格式指标端点（P5-T3：可观测性）
async fn metrics_endpoint(State(state): State<AppState>) -> impl IntoResponse {
    let prom = state.metrics.export_prometheus();
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        prom,
    )
}

/// GET /v1/manifest — 说明书索引（渐进披露，只暴露名称+描述+版本+安全等级）
async fn list_manifests(State(state): State<AppState>) -> impl IntoResponse {
    let registry = state.registry.lock().unwrap();
    let index = registry.index();
    Json(index)
}

/// GET /v1/tools/{name}/manifest — 完整说明书
async fn get_manifest(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> impl IntoResponse {
    let registry = state.registry.lock().unwrap();
    match registry.get_manifest(&name) {
        Some(m) => Json(m.clone()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "tool not found"})),
        )
            .into_response(),
    }
}

/// 权限拒绝的统一 HTTP 响应（403 + 可识别 code，拒绝先于任何副作用）。
fn permission_denied_response(detail: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "error": "permission denied",
            "code": "PERMISSION_DENIED",
            "detail": detail
        })),
    )
        .into_response()
}

fn approval_pending_response(challenge: &ApprovalChallenge) -> Response {
    (
        StatusCode::PRECONDITION_REQUIRED,
        Json(serde_json::json!({
            "error": "approval pending",
            "code": "APPROVAL_PENDING",
            "request_id": challenge.request_id,
            "handle": challenge.handle,
            "expires_at_ms": challenge.expires_at_ms,
            "action_fingerprint": challenge.action_fingerprint,
            "tool": challenge.tool,
            "critical_reason": challenge.critical_reason,
        })),
    )
        .into_response()
}

/// 把 SD-05 错误映射为具名 HTTP 响应；非 SD-05 错误返回 None。
fn sd05_error_response(err: &ToolError) -> Option<Response> {
    match err {
        ToolError::ApprovalPending(challenge) => Some(approval_pending_response(challenge)),
        ToolError::ApprovalDenied(detail) => Some(
            (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "approval denied",
                    "code": "APPROVAL_DENIED",
                    "detail": detail
                })),
            )
                .into_response(),
        ),
        ToolError::ExecutionFrozen(detail) => Some(
            (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "execution frozen",
                    "code": "EXECUTION_FROZEN",
                    "detail": detail
                })),
            )
                .into_response(),
        ),
        ToolError::ApprovalUnavailable(detail) => Some(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "approval unavailable",
                    "code": "APPROVAL_UNAVAILABLE",
                    "detail": detail
                })),
            )
                .into_response(),
        ),
        ToolError::SecurityStateUnavailable(detail) => Some(
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "security state unavailable",
                    "code": "SECURITY_STATE_UNAVAILABLE",
                    "detail": detail
                })),
            )
                .into_response(),
        ),
        _ => None,
    }
}

fn approval_handle_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get(APPROVAL_HANDLE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// POST /v1/tools/{name}/execute — 执行工具
async fn execute_tool(
    State(state): State<AppState>,
    Extension(caller): Extension<AuthenticatedCaller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<ExecutionRequest>,
) -> impl IntoResponse {
    // 校验工具名匹配
    if req.tool != name {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "tool name mismatch"})),
        )
            .into_response();
    }

    let registry = state.registry.lock().unwrap();
    let tool = match registry.get_tool(&name) {
        Some(t) => t.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "tool not found or not instantiated"})),
            )
                .into_response();
        }
    };
    drop(registry);

    // 指标记录（P5-T3：可观测性）
    let exec_metrics =
        tentacle_core::metrics::ToolExecutionMetrics::new(state.metrics.as_ref(), &name)
            .with_label("transport", "http");

    // 执行工具（freeze → 权限门 → Critical 批准门统一在核心入口内完成）
    let caller_identity = CallerIdentity::http(&caller);
    let approval_handle = approval_handle_from_headers(&headers);
    match execute_authorized_with_context(
        tool.as_ref(),
        req,
        state.security.clone(),
        caller_identity,
        approval_handle,
    ) {
        Ok(mut output) => {
            // 脱敏输出（默认开启不可绕过）
            if let Some(ref mut data) = output.data {
                state.redactor.redact(data);
            }
            exec_metrics.record_success();
            Json(output).into_response()
        }
        Err(ToolError::PermissionDenied(detail)) => {
            exec_metrics.record_failure(&detail);
            permission_denied_response(&detail)
        }
        Err(e) => {
            exec_metrics.record_failure(&e.to_string());
            if let Some(response) = sd05_error_response(&e) {
                response
            } else {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": e.to_string()})),
                )
                    .into_response()
            }
        }
    }
}

/// POST /v1/tools/{name}/execute_stream — SSE 流式执行
async fn execute_stream(
    State(state): State<AppState>,
    Extension(caller): Extension<AuthenticatedCaller>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<ExecutionRequest>,
) -> impl IntoResponse {
    if req.tool != name {
        return (
            StatusCode::BAD_REQUEST,
            Sse::new(stream::empty::<Result<Event, Infallible>>()).into_response(),
        )
            .into_response();
    }

    let registry = state.registry.lock().unwrap();
    let tool = match registry.get_tool(&name) {
        Some(t) => t.clone(),
        None => {
            return (
                StatusCode::NOT_FOUND,
                Sse::new(stream::empty::<Result<Event, Infallible>>()).into_response(),
            )
                .into_response();
        }
    };
    drop(registry);

    // T4：流式执行简化为一次性输出（完整流式在 P2 工具实现后完善）；
    // 与普通执行共用同一个 freeze/权限/Critical 批准门，拒绝/待批在建立流或副作用之前返回。
    let caller_identity = CallerIdentity::http(&caller);
    let approval_handle = approval_handle_from_headers(&headers);
    match execute_authorized_with_context(
        tool.as_ref(),
        req,
        state.security.clone(),
        caller_identity,
        approval_handle,
    ) {
        Ok(output) => {
            let json = serde_json::to_string(&output).unwrap_or_default();
            let sse_stream =
                stream::once(async move { Ok::<_, Infallible>(Event::default().data(json)) });
            Sse::new(sse_stream).into_response()
        }
        Err(ToolError::PermissionDenied(detail)) => permission_denied_response(&detail),
        Err(e) => {
            // 与 unary 入口一致：非权限失败（含 SD-05 待批/拒绝/停止/冻结）返回具名 JSON，
            // 不返回空 SSE，避免 stream 客户端丢失失败原因。
            if let Some(response) = sd05_error_response(&e) {
                response
            } else {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({"error": e.to_string()})),
                )
                    .into_response()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::json;
    use tentacle_core::caller_auth::{sha256_secret_hex, CallerKeyring};
    use tentacle_core::manifest::{Integrity, Manifest, SecurityLevel};
    use tentacle_core::tool::{ExecutionRequest, Tool, ToolOutput};
    use tentacle_core::ToolError;
    use tower::ServiceExt;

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

    fn auth_value() -> String {
        format!("Bearer alice.{TEST_SECRET}")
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
            Ok(ToolOutput::success(
                json!({"result": "ok", "token": "secret"}),
            ))
        }
    }

    fn test_state() -> AppState {
        let state = AppState::new(ToolRegistry::new()).with_caller_keys(test_keyring());
        let m = Manifest {
            name: "mock".into(),
            version: "1.0".into(),
            description: "test".into(),
            executable: "mock.wasm".into(),
            integrity: Integrity::sha256("abc"),
            security_level: SecurityLevel::Normal,
            ..Default::default()
        };
        state
            .register_tool(Arc::new(MockTool { manifest: m }))
            .unwrap();
        state
    }

    #[tokio::test]
    async fn test_list_manifests() {
        let app = router(test_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .header("authorization", auth_value())
                    .uri("/v1/manifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["name"], "mock");
        // 渐进披露：不暴露 integrity/parameters_schema
        assert!(v[0].get("integrity").is_none());
    }

    #[tokio::test]
    async fn test_get_manifest() {
        let app = router(test_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .header("authorization", auth_value())
                    .uri("/v1/tools/mock/manifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let m: Manifest = serde_json::from_slice(&body).unwrap();
        assert_eq!(m.name, "mock");
    }

    #[tokio::test]
    async fn test_get_manifest_not_found() {
        let app = router(test_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .header("authorization", auth_value())
                    .uri("/v1/tools/nonexistent/manifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_execute_tool() {
        let app = router(test_state());
        let req = ExecutionRequest {
            tool: "mock".into(),
            params: json!({"input": "test"}),
            identity_labels: Default::default(),
            trace_id: None,
            seen_entropy_bloom: None,
        };
        let resp = app
            .oneshot(
                Request::builder()
                    .header("authorization", auth_value())
                    .method("POST")
                    .uri("/v1/tools/mock/execute")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&req).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let out: ToolOutput = serde_json::from_slice(&body).unwrap();
        assert!(out.ok);
        // 脱敏：token 字段被替换为 [REDACTED]
        assert_eq!(out.data.unwrap()["token"], "[REDACTED]");
    }

    #[tokio::test]
    async fn test_execute_tool_name_mismatch() {
        let app = router(test_state());
        let req = ExecutionRequest {
            tool: "other".into(),
            params: json!({}),
            identity_labels: Default::default(),
            trace_id: None,
            seen_entropy_bloom: None,
        };
        let resp = app
            .oneshot(
                Request::builder()
                    .header("authorization", auth_value())
                    .method("POST")
                    .uri("/v1/tools/mock/execute")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&req).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_execute_tool_not_found() {
        let app = router(test_state());
        let req = ExecutionRequest {
            tool: "nonexistent".into(),
            params: json!({}),
            identity_labels: Default::default(),
            trace_id: None,
            seen_entropy_bloom: None,
        };
        let resp = app
            .oneshot(
                Request::builder()
                    .header("authorization", auth_value())
                    .method("POST")
                    .uri("/v1/tools/nonexistent/execute")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_string(&req).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    fn permission_denied_state() -> AppState {
        let state = AppState::new(ToolRegistry::new()).with_caller_keys(test_keyring());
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
            .unwrap();
        state
    }

    fn execute_request(name: &str) -> String {
        serde_json::to_string(&ExecutionRequest {
            tool: name.into(),
            params: json!({}),
            identity_labels: Default::default(),
            trace_id: None,
            seen_entropy_bloom: None,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn test_execute_tool_permission_denied_is_403_with_code() {
        let app = router(permission_denied_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .header("authorization", auth_value())
                    .method("POST")
                    .uri("/v1/tools/denied/execute")
                    .header("content-type", "application/json")
                    .body(Body::from(execute_request("denied")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["code"], "PERMISSION_DENIED", "{v}");
        assert_eq!(v["error"], "permission denied", "{v}");
        assert!(v["detail"]
            .as_str()
            .unwrap_or("")
            .contains("unsupported_permission[network]"));
    }

    #[tokio::test]
    async fn test_execute_stream_permission_denied_is_403_with_code() {
        let app = router(permission_denied_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .header("authorization", auth_value())
                    .method("POST")
                    .uri("/v1/tools/denied/execute_stream")
                    .header("content-type", "application/json")
                    .body(Body::from(execute_request("denied")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["code"], "PERMISSION_DENIED", "{v}");
        assert_eq!(v["error"], "permission denied", "{v}");
    }

    #[tokio::test]
    async fn test_execute_stream_allows_permitted_tool() {
        let app = router(test_state());
        let resp = app
            .oneshot(
                Request::builder()
                    .header("authorization", auth_value())
                    .method("POST")
                    .uri("/v1/tools/mock/execute_stream")
                    .header("content-type", "application/json")
                    .body(Body::from(execute_request("mock")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("result"), "{text}");
        assert!(text.contains("\"ok\":true"), "{text}");
    }

    #[tokio::test]
    async fn test_caller_auth_missing_invalid_empty_and_scope_fail_closed() {
        // 空密钥表 -> 503 gate_auth_unavailable
        let empty_app = router(AppState::new(ToolRegistry::new()));
        let resp = empty_app
            .oneshot(
                Request::builder()
                    .uri("/v1/manifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "gate_auth_unavailable");

        // 缺失凭据 -> 401 auth_missing + WWW-Authenticate: Bearer
        let app = router(test_state());
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/manifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(resp.headers().get("www-authenticate").is_some());
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "auth_missing");

        // 无效凭据 -> 401 invalid_token，不泄密
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/tools/mock/execute")
                    .header("authorization", "Bearer alice.wrong-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(execute_request("mock")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("invalid_token"), "{text}");
        assert!(!text.contains("wrong-secret"), "{text}");

        // scope 不足 -> 403 insufficient_scope（只读 key 不能执行）
        let readonly_keys = Arc::new(
            CallerKeyring::from_json_str(
                &serde_json::json!({
                    "service": "tentacle",
                    "keys": [{
                        "key_id": "reader",
                        "principal": "reader@example",
                        "key_sha256": sha256_secret_hex("reader-secret"),
                        "allowed_scopes": ["manifest:read"]
                    }]
                })
                .to_string(),
            )
            .unwrap(),
        );
        let readonly_state = AppState::new(ToolRegistry::new()).with_caller_keys(readonly_keys);
        let readonly_app = router(readonly_state);
        let resp = readonly_app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/tools/mock/execute")
                    .header("authorization", "Bearer reader.reader-secret")
                    .header("content-type", "application/json")
                    .body(Body::from(execute_request("mock")))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], "insufficient_scope");
    }
}
