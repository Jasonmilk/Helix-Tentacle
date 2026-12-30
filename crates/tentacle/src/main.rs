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
use std::sync::Arc;
use tentacle_core::{
    consensus::{ConsensusHook, NoopConsensus},
    permission::execute_authorized,
    redact::Redactor,
    registry::ToolRegistry,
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

    /// 共识模式：noop 或 interactive（默认 noop）
    #[arg(long, default_value = "noop")]
    consensus: String,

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
                reason: "operator --trust-layer opt-in（旧外部进程；无权限/沙箱强制，SD-03/SD-05 OPEN）".to_string(),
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

    // 根据传输模式启动
    match args.transport.as_str() {
        "stdio" => run_stdio(registry),
        "http" => run_http(registry, args.port).await,
        "grpc" => run_grpc(registry, args.grpc_port).await,
        other => {
            error!("不支持的传输模式: {}（请使用 stdio、http 或 grpc）", other);
            std::process::exit(1);
        }
    }
}

/// gRPC 模式：启动 tonic gRPC 服务器（tentacle.v1 协议，对接 Anaphase-Helix）
async fn run_grpc(registry: ToolRegistry, port: u16) {
    use tentacle_transport_grpc::{GrpcState, TentacleGrpcService};

    let state = GrpcState::new(registry);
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
/// 示例：
/// ```bash
/// echo '{"tool":"mock","params":{"input":"test"}}' | tentacle
/// ```
fn run_stdio(registry: ToolRegistry) {
    info!("STDIO 模式启动（每行一个 JSON 请求，Ctrl+D 结束）");

    let redactor = Arc::new(Redactor::default());
    let consensus = Arc::new(NoopConsensus);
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

        // 解析请求
        let req: ExecutionRequest = match serde_json::from_str(trimmed) {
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

        // Critical 级工具需共识审批（四修正4）
        let manifest = tool.manifest().clone();
        if matches!(manifest.security_level, tentacle_core::manifest::SecurityLevel::Critical) {
            match consensus.request_approval(&req.tool, &req.params) {
                Ok(approval) if !approval.approved => {
                    let err_output = ToolOutput::failure(format!("共识被拒绝: {}", approval.reason.unwrap_or_default()));
                    writeln!(stdout, "{}", serde_json::to_string(&err_output).unwrap()).ok();
                    continue;
                }
                Err(e) => {
                    let err_output = ToolOutput::failure(format!("共识不可用: {}", e));
                    writeln!(stdout, "{}", serde_json::to_string(&err_output).unwrap()).ok();
                    continue;
                }
                _ => {}
            }
        }

        // 执行工具（统一先过权限门）
        match execute_authorized(tool.as_ref(), req) {
            Ok(mut output) => {
                // 脱敏输出（默认开启不可绕过）
                if let Some(ref mut data) = output.data {
                    redactor.redact(data);
                }
                writeln!(stdout, "{}", serde_json::to_string(&output).unwrap()).ok();
            }
            Err(ToolError::PermissionDenied(detail)) => {
                // 权限拒绝：保留可识别的 permission denied 前缀，不压成普通执行失败。
                let err_output = ToolOutput::failure(format!("permission denied: {}", detail));
                writeln!(stdout, "{}", serde_json::to_string(&err_output).unwrap()).ok();
            }
            Err(e) => {
                let err_output = ToolOutput::failure(format!("执行失败: {}", e));
                writeln!(stdout, "{}", serde_json::to_string(&err_output).unwrap()).ok();
            }
        }

        // 刷新 stdout，确保输出立即可见
        stdout.flush().ok();
    }

    info!("STDIO 模式结束");
}

/// HTTP 模式：启动 axum RESTful 服务器
async fn run_http(registry: ToolRegistry, port: u16) {
    // 插件扫描与统一 runtime 加载已在 main 启动阶段完成；这里不再二次扫描，
    // 三种传输共享同一个已加载的 ToolRegistry。
    let state = AppState::new(registry);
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
