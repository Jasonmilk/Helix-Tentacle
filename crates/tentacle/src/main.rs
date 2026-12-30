//! Helix-Tentacle 二进制入口
//!
//! P5-T5：STDIO 传输层实现（零配置本地使用）
//!
//! 用法：
//! - STDIO 模式（默认）：`echo '{"tool":"mock","params":{}}' | tentacle`
//! - HTTP 模式：`tentacle --transport http --port 3000`
//! - gRPC 模式：`tentacle --transport grpc --grpc-port 50051`
//! - 指定插件目录：`tentacle --plugins-dir ./plugins`

use clap::Parser;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use tentacle_core::{
    approval::{CallerIdentity, CriticalPolicy, SecurityRuntime},
    caller_auth::CallerKeyring,
    execute_authorized_with_context,
    operator_bridge::OperatorBridge,
    redact::Redactor,
    registry::ToolRegistry,
    security::install_global_runtime,
    tool::{ExecutionRequest, ToolOutput},
    ToolError,
};
use tentacle_js::JsSandbox;
use tentacle_tools::{ControlledCliTool, RuntimeLoader, TrustedProcessEntry};
use tentacle_transport_http::{router, AppState};
use tentacle_wasm::WasmSandbox;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

/// Helix-Tentacle — 工具执行引擎
#[derive(Parser, Debug)]
#[command(name = "tentacle", version, about = "Helix-Tentacle 工具执行引擎")]
struct Args {
    /// 传输模式：stdio、http 或 grpc
    #[arg(long, default_value = "stdio")]
    transport: String,

    /// HTTP 监听端口（仅 http 模式）
    #[arg(long, default_value_t = 3000)]
    port: u16,

    /// gRPC 监听端口（仅 grpc 模式）
    #[arg(long, default_value_t = 50051)]
    grpc_port: u16,

    /// 插件目录（可选，启动时自动扫描）
    #[arg(long)]
    plugins_dir: Option<String>,

    /// 已移除：历史 --consensus noop/interactive 自动同意路径（显式传入即报错退出）
    #[arg(long, value_name = "MODE")]
    consensus: Option<String>,

    /// 持久安全状态目录（freeze/审批账本/操作者 socket）；未配置时 Critical fail-closed
    #[arg(long = "security-state-dir", value_name = "DIR")]
    security_state_dir: Option<String>,

    /// 操作者本地静态 Critical 策略 JSON（只可升级 manifest Critical；需配合 --security-state-dir）
    #[arg(long = "critical-policy", value_name = "PATH")]
    critical_policy: Option<String>,

    /// 每调用方密钥表 JSON（HTTP/gRPC 必需；空表 fail-closed 503/Unavailable）
    #[arg(long = "caller-keys", value_name = "PATH")]
    caller_keys: Option<String>,

    /// Critical 待批请求 TTL（毫秒，默认 120000）
    #[arg(long = "approval-ttl-ms", default_value_t = 120_000)]
    approval_ttl_ms: u64,

    /// Critical 待批队列全局上限（默认 32）
    #[arg(long = "approval-max-pending", default_value_t = 32)]
    approval_max_pending: usize,

    /// 同一调用方待批上限（默认 4）
    #[arg(long = "approval-max-per-caller", default_value_t = 4)]
    approval_max_per_caller: usize,

    /// 显式信任层：允许指定工具走旧外部进程路径（可重复，默认无成员）
    ///
    /// 仅对静态分类为 legacy 的外部执行体生效；`.wasm`/沙箱 `.js` 永远走统一 runtime。
    /// 没有这个显式登记时，旧外部执行体一律具名拒绝（不静默回落）。
    #[arg(long = "trust-layer", value_name = "TOOL")]
    trust_layer: Vec<String>,

    /// 受控 CLI 配置（显式 opt-in，默认不启用、不暴露）
    ///
    /// 仅当显式提供该 flag 时才加载配置并注册 trust-layer 受控 CLI 工具；
    /// 不读取环境变量、不由 manifest/请求参数/loader 失败自动启用或回落。
    /// 未提供时 CLI 工具不可发现、不可执行。
    #[arg(long = "cli-config", value_name = "PATH")]
    cli_config: Option<String>,
}

#[tokio::main]
async fn main() {
    // 初始化日志（输出到 stderr，避免干扰 STDIO 模式的 JSON 输出）
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let args = Args::parse();

    if let Some(mode) = args.consensus.as_deref() {
        error!(
            "--consensus {} 已移除：生产自动批准/Noop 路径不存在；Critical 审批只能由本机操作者终端（tentacle-operator）处理",
            mode
        );
        std::process::exit(1);
    }

    info!("Helix-Tentacle v{} 启动", env!("CARGO_PKG_VERSION"));
    info!("传输模式: {}", args.transport);

    // 构建工具注册表
    let mut registry = if let Some(ref dir) = args.plugins_dir {
        info!("插件目录: {}", dir);
        ToolRegistry::with_plugin_dir(dir)
    } else {
        ToolRegistry::new()
    };

    // 统一 runtime/loader：主二进制唯一受支持的插件加载与调度路径。
    // 三种传输（stdio/http/grpc）都执行同一个 registry 里注册的 Tool trait 对象。
    if let Some(ref dir) = args.plugins_dir {
        let js_sandbox = Arc::new(JsSandbox::default());
        let wasm_sandbox = match WasmSandbox::new() {
            Ok(s) => Some(Arc::new(s)),
            Err(e) => {
                warn!("WASM 沙箱初始化失败: {}（wasm 工具将具名拒绝，不回落外部进程）", e);
                None
            }
        };
        let trusted_entries: Vec<TrustedProcessEntry> = args
            .trust_layer
            .iter()
            .map(|name| TrustedProcessEntry {
                tool: name.clone(),
                reason: "operator --trust-layer opt-in（旧外部进程；不强制 permissions、非沙箱；freeze 与 Critical 批准门仍生效）".to_string(),
            })
            .collect();
        let mut loader = RuntimeLoader::new(dir)
            .with_js_sandbox(js_sandbox)
            .with_trusted_process_tools(trusted_entries);
        if let Some(sandbox) = wasm_sandbox {
            loader = loader.with_wasm_sandbox(sandbox);
        }
        match loader.load_all(&mut registry) {
            Ok(report) => {
                info!(
                    "插件扫描完成: 扫描 {} 个, 成功注册 {} 个, 跳过 {} 个",
                    report.scan.scanned, report.scan.registered, report.scan.skipped.len()
                );
                for entry in &report.scan.skipped {
                    warn!("插件跳过 [{}]: {}", entry.manifest_path.display(), entry.reason);
                }
                for entry in &report.entries {
                    info!(
                        "runtime-loader tool={} route={} detail={}",
                        entry.tool,
                        entry.route.label(),
                        entry.detail
                    );
                }
                for request in &report.trusted_requests {
                    if report.unused_trusted_requests.contains(&request.tool) {
                        warn!(
                            "trust-layer 请求未命中任何 legacy 工具 tool={} reason={}",
                            request.tool, request.reason
                        );
                    } else {
                        info!(
                            "trust-layer 成员 tool={} reason={}",
                            request.tool, request.reason
                        );
                    }
                }
                info!("已实例化工具数: {}", report.entries.len());
            }
            Err(e) => {
                warn!("插件扫描失败: {}（继续以空注册表运行）", e);
            }
        }
    } else {
        info!("未指定插件目录：以空注册表运行");
    }

    // 受控 CLI（CLI-1）：仅操作者显式 --cli-config 才注册；解析/注册失败即退出，不启动服务、不回落。
    if let Some(ref cli_config_path) = args.cli_config {
        match ControlledCliTool::from_config_file(std::path::Path::new(cli_config_path)) {
            Ok(tool) => {
                let tool_name = tool.config().tool_name().to_string();
                let command_count = tool.config().command_count();
                info!(
                    "controlled-cli 启用 tool={} route=trust-layer permissions_enforced=false non_sandbox=true commands={} config={}",
                    tool_name, command_count, cli_config_path
                );
                if let Err(e) = registry.register_tool(Arc::new(tool)) {
                    error!(
                        "controlled-cli 注册失败: {}（不启动服务，不回落；检查工具名冲突）",
                        e
                    );
                    std::process::exit(1);
                }
            }
            Err(e) => {
                error!("controlled-cli 配置加载失败: {}（不启动服务，不回落）", e);
                std::process::exit(1);
            }
        }
    }

    info!("已注册工具数: {}", registry.len());

    // SD-05：调用方密钥表（HTTP/gRPC 入口认证；空表 fail-closed）。
    let caller_keyring = match args.caller_keys.as_deref() {
        Some(path) => match CallerKeyring::from_file(Path::new(path)) {
            Ok(ring) => {
                info!("caller-keys 已加载: key_count={} path={}", ring.len(), path);
                Arc::new(ring)
            }
            Err(e) => {
                error!("caller-keys 加载失败: {}（不启动服务，不回落匿名）", e);
                std::process::exit(1);
            }
        },
        None => {
            if matches!(args.transport.as_str(), "http" | "grpc") {
                warn!("未提供 --caller-keys：网络入口密钥表为空，所有 HTTP/gRPC 请求将 fail-closed");
            }
            Arc::new(CallerKeyring::empty())
        }
    };

    // SD-05：操作者静态 Critical 策略（只可升级，不可降级 manifest Critical）。
    let critical_policy = match args.critical_policy.as_deref() {
        Some(path) => match CriticalPolicy::from_file(Path::new(path)) {
            Ok(policy) => {
                info!(
                    "critical-policy 已加载: tool_count={} path={}",
                    policy.len(),
                    path
                );
                policy
            }
            Err(e) => {
                error!("critical-policy 加载失败: {}（不启动服务，不回落空策略以外行为）", e);
                std::process::exit(1);
            }
        },
        None => CriticalPolicy::empty(),
    };

    // SD-05：持久安全运行时 + 本机操作者终端桥。
    let mut operator_bridge: Option<OperatorBridge> = None;
    let security_runtime: Option<Arc<SecurityRuntime>> = match args.security_state_dir.as_deref() {
        Some(dir) => {
            let runtime = match SecurityRuntime::open(
                dir,
                critical_policy,
                args.approval_ttl_ms,
                args.approval_max_pending,
                args.approval_max_per_caller,
            ) {
                Ok(rt) => Arc::new(rt),
                Err(e) => {
                    error!("security-state 初始化失败: {}（不启动服务）", e);
                    std::process::exit(1);
                }
            };
            match OperatorBridge::start(runtime.clone()) {
                Ok(bridge) => {
                    info!(
                        "operator-bridge 已启动 socket={}（唯一 Critical 批准/freeze 入口；本机 TTY）",
                        bridge.socket_path().display()
                    );
                    operator_bridge = Some(bridge);
                }
                Err(e) => {
                    error!("operator-bridge 启动失败: {}（不启动服务，不开放无审批执行）", e);
                    std::process::exit(1);
                }
            }
            if let Err(e) = install_global_runtime(runtime.clone()) {
                error!("全局安全运行时安装失败: {}", e);
                std::process::exit(1);
            }
            let snapshot = runtime.operator_snapshot();
            match &snapshot.frozen {
                Ok(frozen) => info!(
                    "security-runtime 就绪 state_dir={} critical_policy_count={} approval_ttl_ms={} max_pending={} max_per_caller={} frozen={} pending={}",
                    runtime.state_dir().display(),
                    runtime.policy().len(),
                    args.approval_ttl_ms,
                    args.approval_max_pending,
                    args.approval_max_per_caller,
                    frozen,
                    snapshot.pending.len()
                ),
                Err(reason) => warn!(
                    "security-runtime freeze 状态不可用（fail-closed）: {}",
                    reason
                ),
            }
            Some(runtime)
        }
        None => {
            if args.critical_policy.is_some() {
                error!("--critical-policy 需要同时提供 --security-state-dir（Critical 审批必须持久化）");
                std::process::exit(1);
            }
            info!("未配置 --security-state-dir：Critical 工具 fail-closed（approval unavailable）；无 freeze/审批状态");
            None
        }
    };

    // 保持 operator_bridge 存活直到服务退出。
    let _operator_bridge = operator_bridge;

    // 根据传输模式启动
    match args.transport.as_str() {
        "stdio" => run_stdio(registry, security_runtime),
        "http" => run_http(registry, args.port, security_runtime, caller_keyring).await,
        "grpc" => run_grpc(registry, args.grpc_port, security_runtime, caller_keyring).await,
        other => {
            error!("不支持的传输模式: {}（请使用 stdio、http 或 grpc）", other);
            std::process::exit(1);
        }
    }
}

/// gRPC 模式：启动 tonic gRPC 服务器（tentacle.v1 协议，对接 Anaphase-Helix）
async fn run_grpc(
    registry: ToolRegistry,
    port: u16,
    security: Option<Arc<SecurityRuntime>>,
    caller_keys: Arc<CallerKeyring>,
) {
    use tentacle_transport_grpc::{GrpcState, TentacleGrpcService};

    let state = GrpcState::new(registry)
        .with_security_runtime(security)
        .with_caller_keys(caller_keys);
    let service = TentacleGrpcService::new(state).into_server();

    let addr = format!("0.0.0.0:{}", port);
    let addr: std::net::SocketAddr = match addr.parse() {
        Ok(a) => a,
        Err(e) => {
            error!("无效的 gRPC 端口 {}: {}", port, e);
            std::process::exit(1);
        }
    };
    info!("gRPC 服务器监听: {}", addr);
    info!("端点:");
    info!("  ListManifests   — 工具索引");
    info!("  GetManifest     — 工具说明书");
    info!("  ExecuteTool     — 执行工具");
    info!("  ExecuteToolStream — 流式执行");

    if let Err(e) = tonic::transport::Server::builder()
        .add_service(service)
        .serve(addr)
        .await
    {
        error!("gRPC 服务器错误: {}", e);
        std::process::exit(1);
    }
}

/// STDIO 模式：从 stdin 读取 JSON 请求，执行工具，输出 JSON 结果到 stdout
///
/// 支持两种输入方式：
/// 1. 单行模式：每行一个 JSON 请求（适合管道和脚本）
/// 2. 批量模式：一次性输入多个 JSON 请求（用换行分隔）
///
/// SD-05：stdio 是本机父进程启动通道（本地父子信任边界）；Critical 工具同样经过
/// 持久化人类批准门，批准前返回机器可读 pending 句柄，resume 时在请求顶层回传
/// `approval_handle`。
fn run_stdio(registry: ToolRegistry, security: Option<Arc<SecurityRuntime>>) {
    info!("STDIO 模式启动（每行一个 JSON 请求，Ctrl+D 结束）");

    let redactor = Arc::new(Redactor::default());
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for (line_num, line) in stdin.lock().lines().enumerate() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                error!("读取 stdin 失败: {}", e);
                break;
            }
        };

        // 跳过空行和注释行
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        // 解析请求（先取可选顶层 approval_handle，再反序列化 ExecutionRequest）
        let value: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_output = ToolOutput::failure(format!("JSON 解析失败(行{}): {}", line_num + 1, e));
                writeln!(stdout, "{}", serde_json::to_string(&err_output).unwrap()).ok();
                continue;
            }
        };
        let approval_handle = match value.get("approval_handle") {
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(serde_json::Value::Null) | None => None,
            Some(_) => {
                write_json_line(
                    &mut stdout,
                    serde_json::json!({
                        "ok": false,
                        "error": "invalid approval_handle: 必须是字符串",
                        "code": "INVALID_APPROVAL_HANDLE"
                    }),
                );
                continue;
            }
        };
        let req: ExecutionRequest = match serde_json::from_value(value) {
            Ok(r) => r,
            Err(e) => {
                let err_output = ToolOutput::failure(format!("JSON 解析失败(行{}): {}", line_num + 1, e));
                writeln!(stdout, "{}", serde_json::to_string(&err_output).unwrap()).ok();
                continue;
            }
        };

        // 查找工具
        let tool = match registry.get_tool(&req.tool) {
            Some(t) => t.clone(),
            None => {
                let err_output = ToolOutput::failure(format!("工具未找到: {}", req.tool));
                writeln!(stdout, "{}", serde_json::to_string(&err_output).unwrap()).ok();
                continue;
            }
        };

        // 执行工具（freeze → 权限门 → Critical 批准门统一在核心入口内）
        match execute_authorized_with_context(
            tool.as_ref(),
            req,
            security.clone(),
            CallerIdentity::stdio(),
            approval_handle,
        ) {
            Ok(mut output) => {
                // 脱敏输出（默认开启不可绕过）
                if let Some(ref mut data) = output.data {
                    redactor.redact(data);
                }
                writeln!(stdout, "{}", serde_json::to_string(&output).unwrap()).ok();
            }
            Err(e) => {
                let value = stdio_error_json(e);
                write_json_line(&mut stdout, value);
            }
        }

        // 刷新 stdout，确保输出立即可见
        stdout.flush().ok();
    }

    info!("STDIO 模式结束");
}

fn write_json_line(stdout: &mut io::Stdout, value: serde_json::Value) {
    writeln!(stdout, "{}", serde_json::to_string(&value).unwrap()).ok();
    stdout.flush().ok();
}

fn stdio_error_json(e: ToolError) -> serde_json::Value {
    match e {
        ToolError::PermissionDenied(detail) => serde_json::json!({
            "ok": false,
            "data": null,
            "error": format!("permission denied: {}", detail),
            "stop_reason": null,
            "duration_ms": null
        }),
        ToolError::ApprovalPending(challenge) => serde_json::json!({
            "ok": false,
            "error": "approval pending",
            "code": "APPROVAL_PENDING",
            "request_id": challenge.request_id,
            "handle": challenge.handle,
            "expires_at_ms": challenge.expires_at_ms,
            "action_fingerprint": challenge.action_fingerprint,
            "tool": challenge.tool,
            "critical_reason": challenge.critical_reason
        }),
        ToolError::ApprovalDenied(detail) => serde_json::json!({
            "ok": false,
            "error": format!("approval denied: {}", detail),
            "code": "APPROVAL_DENIED",
            "detail": detail
        }),
        ToolError::ExecutionFrozen(detail) => serde_json::json!({
            "ok": false,
            "error": format!("execution frozen: {}", detail),
            "code": "EXECUTION_FROZEN",
            "detail": detail
        }),
        ToolError::ApprovalUnavailable(detail) => serde_json::json!({
            "ok": false,
            "error": format!("approval unavailable: {}", detail),
            "code": "APPROVAL_UNAVAILABLE",
            "detail": detail
        }),
        ToolError::SecurityStateUnavailable(detail) => serde_json::json!({
            "ok": false,
            "error": format!("security state unavailable: {}", detail),
            "code": "SECURITY_STATE_UNAVAILABLE",
            "detail": detail
        }),
        other => serde_json::json!({
            "ok": false,
            "data": null,
            "error": format!("执行失败: {}", other),
            "stop_reason": null,
            "duration_ms": null
        }),
    }
}

/// HTTP 模式：启动 axum RESTful 服务器
async fn run_http(
    registry: ToolRegistry,
    port: u16,
    security: Option<Arc<SecurityRuntime>>,
    caller_keys: Arc<CallerKeyring>,
) {
    // 插件扫描与统一 runtime 加载已在 main 启动阶段完成；这里不再二次扫描，
    // 三种传输共享同一个已加载的 ToolRegistry。
    let state = AppState::new(registry)
        .with_security_runtime(security)
        .with_caller_keys(caller_keys);
    let app = router(state);
    let addr = format!("0.0.0.0:{}", port);
    info!("HTTP 服务器监听: http://{}", addr);
    info!("端点:");
    info!("  GET  /v1/manifest              — 工具索引");
    info!("  GET  /v1/tools/{{name}}/manifest — 工具说明书");
    info!("  POST /v1/tools/{{name}}/execute  — 执行工具");
    info!("  GET  /metrics                    — Prometheus 指标");

    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            error!("无法绑定端口 {}: {}", port, e);
            std::process::exit(1);
        }
    };

    if let Err(e) = axum::serve(listener, app).await {
        error!("HTTP 服务器错误: {}", e);
        std::process::exit(1);
    }
}
