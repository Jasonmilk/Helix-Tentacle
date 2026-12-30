//! Controlled CLI — 操作者显式启用的受控 trust-layer CLI 工具（CLI-1，2026-12-30）
//!
//! 边界（与 ADR-0002 / ADR-0003 / 架构指引一致）：
//! - 默认不注册、不暴露；只有主二进制显式 `--cli-config <PATH>` 才会构造并注册本工具。
//! - 属于 `trust-layer`：不是沙箱，不受 manifest `permissions` 强制（权限门回执/审计明确
//!   `permissions_enforced=false`、`non_sandbox=true`）；不宣称关闭 SD-03 或 SD-05。
//! - 不是通用 shell：操作者静态登记 program + 结构化 argv 模板；请求只能选择已登记命令别名
//!   并按占位符传入字符串参数；不使用 shell、不做 shell 拼接/展开；拒绝未登记命令/参数/越界路径。
//! - cwd 固定为配置的 workspace_root；子进程环境为 `.env_clear()` + 仅传递 `env_allowlist`
//!   中宿主存在的变量；带超时、每流输出上限、结构化 stdout/stderr/exit code 与 JSON 审计日志。
//! - 每次调用都写一行 `[controlled-cli] audit {...}` 到 stderr（含 argv/cwd/exit_code/duration_ms；
//!   敏感参数名值脱敏；不记录 env 值或完整请求 params）。

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tentacle_core::error::ToolError;
use tentacle_core::manifest::{Integrity, Manifest, Permission, PlatformSupport};
use tentacle_core::permission::{ExecutionSurface, PermissionGate, PermissionReceipt};
use tentacle_core::tool::{ExecutionRequest, Tool, ToolOutput};

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const MAX_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 65_536;
const MAX_OUTPUT_BYTES: usize = 1_048_576;
const DEFAULT_MAX_ARG_BYTES: usize = 4_096;
const MAX_ARG_BYTES: usize = 65_536;
const MAX_COMMANDS: usize = 64;
const MAX_ENV_ALLOWLIST: usize = 64;
const MAX_ARGV_TOKENS: usize = 64;
const MAX_TOOL_NAME_LEN: usize = 64;

/// 拒绝把已知 shell/代理程序登记为 CLI program，避免把受控 CLI 配成通用 shell。
const FORBIDDEN_PROGRAMS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "csh",
    "tcsh",
    "cmd",
    "cmd.exe",
    "powershell",
    "powershell.exe",
    "pwsh",
    "pwsh.exe",
    "env",
    "xargs",
    "sudo",
    "su",
    "doas",
];

const SENSITIVE_PARAM_MARKERS: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "authorization",
    "cookie",
    "credential",
    "private_key",
];

#[derive(Debug, Clone)]
enum ArgTemplate {
    Literal(String),
    Placeholder { name: String },
}

#[derive(Debug, Clone)]
struct CliCommandSpec {
    name: String,
    program: PathBuf,
    argv: Vec<ArgTemplate>,
    placeholders: Vec<String>,
    path_params: HashSet<String>,
}

/// 解析并校验后的受控 CLI 配置。
#[derive(Debug, Clone)]
pub struct ControlledCliConfig {
    tool_name: String,
    description: String,
    workspace_root: PathBuf,
    timeout_ms: u64,
    max_output_bytes: usize,
    max_arg_bytes: usize,
    env_allowlist: Vec<String>,
    commands: Vec<CliCommandSpec>,
}

impl ControlledCliConfig {
    /// 从 JSON 文件加载严格校验的配置（未知字段/非法路径/被禁止 program 均失败）。
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let content = fs::read_to_string(path).map_err(|e| {
            format!(
                "invalid_cli_config[path={}]: 无法读取配置文件: {e}",
                path.display()
            )
        })?;
        Self::from_json_str(&content)
    }

    /// 从 JSON 字符串解析（供文件加载与单元测试使用）。
    pub fn from_json_str(content: &str) -> Result<Self, String> {
        let root: Value = serde_json::from_str(content)
            .map_err(|e| format!("invalid_cli_config[json]: 解析失败: {e}"))?;
        let obj = root
            .as_object()
            .ok_or_else(|| "invalid_cli_config[json]: 顶层必须是 JSON object".to_string())?;
        reject_unknown_keys(
            obj,
            &[
                "tool_name",
                "description",
                "workspace_root",
                "timeout_ms",
                "max_output_bytes",
                "max_arg_bytes",
                "env_allowlist",
                "commands",
            ],
            "top-level",
        )?;

        let tool_name = require_string(obj, "tool_name", "top-level")?;
        if !is_valid_name(&tool_name) || tool_name.len() > MAX_TOOL_NAME_LEN {
            return Err(
                "invalid_cli_config[tool_name]: 必须匹配 [A-Za-z0-9][A-Za-z0-9._-]{0,63}"
                    .to_string(),
            );
        }

        let description = match obj.get("description") {
            None => "Operator-registered controlled CLI (trust-layer; non-sandbox)".to_string(),
            Some(Value::String(s)) => {
                if s.len() > 1_024 || s.chars().any(|c| c.is_control()) {
                    return Err(
                        "invalid_cli_config[description]: 必须是 <=1024 字节且不含控制字符的字符串"
                            .to_string(),
                    );
                }
                s.clone()
            }
            Some(_) => {
                return Err("invalid_cli_config[description]: 必须是字符串".to_string());
            }
        };

        let workspace_raw = require_string(obj, "workspace_root", "top-level")?;
        let workspace_path = Path::new(&workspace_raw);
        if !workspace_path.is_absolute() {
            return Err(
                "invalid_cli_config[workspace_root]: 必须是绝对路径（避免相对路径漂移）"
                    .to_string(),
            );
        }
        let workspace_root = fs::canonicalize(workspace_path).map_err(|e| {
            format!(
                "invalid_cli_config[workspace_root]: 无法解析工作区根 {}: {e}",
                workspace_path.display()
            )
        })?;
        if !workspace_root.is_dir() {
            return Err("invalid_cli_config[workspace_root]: 工作区根必须是已存在目录".to_string());
        }

        let timeout_ms = optional_u64(obj, "timeout_ms", DEFAULT_TIMEOUT_MS)?;
        if !(1..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
            return Err(format!(
                "invalid_cli_config[timeout_ms]: 必须在 1..={MAX_TIMEOUT_MS} 范围内"
            ));
        }
        let max_output_bytes_u64 =
            optional_u64(obj, "max_output_bytes", DEFAULT_MAX_OUTPUT_BYTES as u64)?;
        if !(1..=MAX_OUTPUT_BYTES as u64).contains(&max_output_bytes_u64) {
            return Err(format!(
                "invalid_cli_config[max_output_bytes]: 必须在 1..={MAX_OUTPUT_BYTES} 范围内"
            ));
        }
        let max_output_bytes = max_output_bytes_u64 as usize;
        let max_arg_bytes_u64 = optional_u64(obj, "max_arg_bytes", DEFAULT_MAX_ARG_BYTES as u64)?;
        if !(1..=MAX_ARG_BYTES as u64).contains(&max_arg_bytes_u64) {
            return Err(format!(
                "invalid_cli_config[max_arg_bytes]: 必须在 1..={MAX_ARG_BYTES} 范围内"
            ));
        }
        let max_arg_bytes = max_arg_bytes_u64 as usize;

        let env_allowlist = parse_env_allowlist(obj.get("env_allowlist"))?;

        let commands_value = obj
            .get("commands")
            .ok_or_else(|| "invalid_cli_config[commands]: 缺少 commands allowlist".to_string())?;
        let commands_array = commands_value
            .as_array()
            .ok_or_else(|| "invalid_cli_config[commands]: 必须是数组".to_string())?;
        if commands_array.is_empty() || commands_array.len() > MAX_COMMANDS {
            return Err(format!(
                "invalid_cli_config[commands]: 必须包含 1..={MAX_COMMANDS} 条登记命令"
            ));
        }

        let mut commands = Vec::with_capacity(commands_array.len());
        let mut seen_names = HashSet::new();
        for (idx, item) in commands_array.iter().enumerate() {
            let spec = parse_command(item, idx, max_arg_bytes)?;
            if !seen_names.insert(spec.name.clone()) {
                return Err(format!(
                    "invalid_cli_config[commands[{idx}].name]: duplicate command alias '{}'",
                    spec.name
                ));
            }
            commands.push(spec);
        }

        Ok(Self {
            tool_name,
            description,
            workspace_root,
            timeout_ms,
            max_output_bytes,
            max_arg_bytes,
            env_allowlist,
            commands,
        })
    }

    pub fn tool_name(&self) -> &str {
        &self.tool_name
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn command_names(&self) -> Vec<&str> {
        self.commands.iter().map(|c| c.name.as_str()).collect()
    }

    pub fn command_count(&self) -> usize {
        self.commands.len()
    }
}

fn parse_env_allowlist(value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let arr = value
        .as_array()
        .ok_or_else(|| "invalid_cli_config[env_allowlist]: 必须是字符串数组".to_string())?;
    if arr.len() > MAX_ENV_ALLOWLIST {
        return Err(format!(
            "invalid_cli_config[env_allowlist]: 最多 {MAX_ENV_ALLOWLIST} 项"
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = HashSet::new();
    for (idx, item) in arr.iter().enumerate() {
        let name = item
            .as_str()
            .ok_or_else(|| format!("invalid_cli_config[env_allowlist[{idx}]]: 必须是字符串"))?;
        if !is_valid_env_name(name) {
            return Err(format!(
                "invalid_cli_config[env_allowlist[{idx}]]: 非法环境变量名 {name:?}（不允许通配/空名）"
            ));
        }
        if seen.insert(name.to_string()) {
            out.push(name.to_string());
        }
    }
    Ok(out)
}

fn parse_command(
    value: &Value,
    idx: usize,
    max_arg_bytes: usize,
) -> Result<CliCommandSpec, String> {
    let ctx = format!("commands[{idx}]");
    let obj = value
        .as_object()
        .ok_or_else(|| format!("invalid_cli_config[{ctx}]: 必须是 object"))?;
    reject_unknown_keys(obj, &["name", "program", "argv", "path_params"], &ctx)?;

    let name = require_string(obj, "name", &ctx)?;
    if !is_valid_name(&name) {
        return Err(format!(
            "invalid_cli_config[{ctx}.name]: 必须匹配 [A-Za-z0-9][A-Za-z0-9._-]{{0,63}}"
        ));
    }

    let program_raw = require_string(obj, "program", &ctx)?;
    if program_raw.len() > 4_096 || program_raw.chars().any(|c| c.is_control()) {
        return Err(format!("invalid_cli_config[{ctx}.program]: 程序路径非法"));
    }
    let program_path = Path::new(&program_raw);
    if !program_path.is_absolute() {
        return Err(format!(
            "invalid_cli_config[{ctx}.program]: program 必须是绝对路径（不允许 PATH 查找）"
        ));
    }
    let program = fs::canonicalize(program_path).map_err(|e| {
        format!(
            "invalid_cli_config[{ctx}.program]: 无法解析 program {}: {e}",
            program_path.display()
        )
    })?;
    if !program.is_file() {
        return Err(format!(
            "invalid_cli_config[{ctx}.program]: program 必须是普通文件"
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&program)
            .map_err(|e| format!("invalid_cli_config[{ctx}.program]: 无法读取权限: {e}"))?
            .permissions()
            .mode();
        if mode & 0o111 == 0 {
            return Err(format!(
                "invalid_cli_config[{ctx}.program]: program 不可执行"
            ));
        }
    }
    let base = program
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if FORBIDDEN_PROGRAMS.contains(&base.as_str()) {
        return Err(format!(
            "invalid_cli_config[{ctx}.program]: cli_program_forbidden[program={base}] — 受控 CLI 不接受通用 shell/代理程序"
        ));
    }

    let argv_value = obj
        .get("argv")
        .ok_or_else(|| format!("invalid_cli_config[{ctx}.argv]: 缺少 argv 模板"))?;
    let argv_array = argv_value
        .as_array()
        .ok_or_else(|| format!("invalid_cli_config[{ctx}.argv]: 必须是字符串数组"))?;
    if argv_array.len() > MAX_ARGV_TOKENS {
        return Err(format!(
            "invalid_cli_config[{ctx}.argv]: 最多 {MAX_ARGV_TOKENS} 个 argv token"
        ));
    }

    let mut argv = Vec::with_capacity(argv_array.len());
    let mut placeholders: Vec<String> = Vec::new();
    for (token_idx, token_value) in argv_array.iter().enumerate() {
        let token = token_value.as_str().ok_or_else(|| {
            format!("invalid_cli_config[{ctx}.argv[{token_idx}]]: token 必须是字符串")
        })?;
        if token.len() > max_arg_bytes {
            return Err(format!(
                "invalid_cli_config[{ctx}.argv[{token_idx}]]: token 超过 max_arg_bytes={max_arg_bytes}"
            ));
        }
        if token.contains('{') || token.contains('}') {
            let name = token
                .strip_prefix('{')
                .and_then(|s| s.strip_suffix('}'))
                .unwrap_or("");
            if !is_valid_param_name(name) {
                return Err(format!(
                    "invalid_cli_config[{ctx}.argv[{token_idx}]]: 仅支持整 token 占位符 {{name}}，禁止混合模板/非法字符"
                ));
            }
            if !placeholders.iter().any(|p| p == name) {
                placeholders.push(name.to_string());
            }
            argv.push(ArgTemplate::Placeholder {
                name: name.to_string(),
            });
        } else {
            argv.push(ArgTemplate::Literal(token.to_string()));
        }
    }

    let mut path_params = HashSet::new();
    if let Some(path_value) = obj.get("path_params") {
        let path_array = path_value
            .as_array()
            .ok_or_else(|| format!("invalid_cli_config[{ctx}.path_params]: 必须是字符串数组"))?;
        for (p_idx, p_val) in path_array.iter().enumerate() {
            let p_name = p_val.as_str().ok_or_else(|| {
                format!("invalid_cli_config[{ctx}.path_params[{p_idx}]]: 必须是字符串")
            })?;
            if !is_valid_param_name(p_name) || !placeholders.iter().any(|p| p == p_name) {
                return Err(format!(
                    "invalid_cli_config[{ctx}.path_params[{p_idx}]]: path_params 必须引用 argv 中已出现的占位符"
                ));
            }
            if !path_params.insert(p_name.to_string()) {
                return Err(format!(
                    "invalid_cli_config[{ctx}.path_params[{p_idx}]]: duplicate path param '{p_name}'"
                ));
            }
        }
    }

    Ok(CliCommandSpec {
        name,
        program,
        argv,
        placeholders,
        path_params,
    })
}

fn reject_unknown_keys(
    obj: &Map<String, Value>,
    allowed: &[&str],
    ctx: &str,
) -> Result<(), String> {
    for key in obj.keys() {
        if !allowed.iter().any(|a| a == key) {
            return Err(format!(
                "invalid_cli_config[{ctx}]: 未知字段 {key:?}（拒绝静默忽略）"
            ));
        }
    }
    Ok(())
}

fn require_string(obj: &Map<String, Value>, key: &str, ctx: &str) -> Result<String, String> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("invalid_cli_config[{ctx}.{key}]: 必须是字符串")),
        None => Err(format!("invalid_cli_config[{ctx}.{key}]: 缺少必填字段")),
    }
}

fn optional_u64(obj: &Map<String, Value>, key: &str, default: u64) -> Result<u64, String> {
    match obj.get(key) {
        None => Ok(default),
        Some(v) => v
            .as_u64()
            .ok_or_else(|| format!("invalid_cli_config[{key}]: 必须是非负整数")),
    }
}

fn is_valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    s.len() <= MAX_TOOL_NAME_LEN
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn is_valid_param_name(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    s.len() <= 64 && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_valid_env_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_sensitive_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_PARAM_MARKERS.iter().any(|m| lower.contains(m))
}

fn sanitize_label(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .take(64)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if s.chars().count() > 64 {
        format!("{cleaned}…")
    } else {
        cleaned
    }
}

/// 受控 CLI 工具（trust-layer；非沙箱、不强制 manifest permissions）。
pub struct ControlledCliTool {
    config: ControlledCliConfig,
    manifest: Manifest,
}

impl ControlledCliTool {
    pub fn from_config_file(path: &Path) -> Result<Self, String> {
        let config = ControlledCliConfig::from_file(path)?;
        Ok(Self::new(config))
    }

    pub fn new(config: ControlledCliConfig) -> Self {
        let command_names: Vec<String> = config.commands.iter().map(|c| c.name.clone()).collect();
        let parameters_schema = serde_json::json!({
            "type": "object",
            "description": "Structured controlled CLI request: select an allowlisted command alias and provide named argv template args. cwd/env/shell fields are rejected.",
            "properties": {
                "command": {"type": "string", "enum": command_names},
                "args": {"type": "object", "description": "String values bound 1:1 to argv template placeholders"}
            },
            "required": ["command"]
        });
        let manifest = Manifest {
            name: config.tool_name.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: format!(
                "{} [route=trust-layer; non-sandbox; manifest permissions NOT enforced; controlled argv allowlist]",
                config.description
            ),
            executable: "controlled-cli-config".to_string(),
            integrity: Integrity::default(),
            parameters_schema,
            security_level: tentacle_core::manifest::SecurityLevel::Normal,
            permissions: Permission {
                execute: true,
                ..Default::default()
            },
            timeout_ms: config.timeout_ms.min(u32::MAX as u64) as u32,
            platform_support: PlatformSupport::generic(),
            ..Default::default()
        };
        Self { config, manifest }
    }

    pub fn config(&self) -> &ControlledCliConfig {
        &self.config
    }

    fn deny(
        &self,
        started: Instant,
        command: &str,
        reason: String,
        receipt: &PermissionReceipt,
    ) -> ToolError {
        self.audit("deny", command, None, None, started, Some(&reason), receipt);
        ToolError::PermissionDenied(reason)
    }

    fn runtime_error(
        &self,
        started: Instant,
        command: &str,
        argv: &[String],
        exit_code: Option<i32>,
        reason: String,
        receipt: &PermissionReceipt,
    ) -> ToolError {
        self.audit(
            "error",
            command,
            Some(argv),
            exit_code,
            started,
            Some(&reason),
            receipt,
        );
        ToolError::ExecutionFailed(reason)
    }

    #[allow(clippy::too_many_arguments)]
    fn audit(
        &self,
        decision: &str,
        command: &str,
        argv: Option<&[String]>,
        exit_code: Option<i32>,
        started: Instant,
        reason: Option<&str>,
        receipt: &PermissionReceipt,
    ) {
        let value = serde_json::json!({
            "tool": self.manifest.name,
            "decision": decision,
            "command": sanitize_label(command),
            "argv": argv,
            "cwd": self.config.workspace_root.to_string_lossy(),
            "exit_code": exit_code,
            "duration_ms": started.elapsed().as_millis() as u64,
            "route": "trust-layer",
            "permissions_enforced": receipt.permissions_enforced,
            "non_sandbox": true,
            "reason": reason,
        });
        let line = serde_json::to_string(&value)
            .unwrap_or_else(|_| "{\"tool\":\"controlled-cli\",\"decision\":\"error\"}".to_string());
        eprintln!("[controlled-cli] audit {line}");
    }

    fn execute_inner(
        &self,
        req: &ExecutionRequest,
        started: Instant,
        receipt: &PermissionReceipt,
    ) -> Result<ToolOutput, ToolError> {
        let params = req.params.as_object().ok_or_else(|| {
            self.deny(
                started,
                "<invalid>",
                "cli_invalid_request[params]: params 必须是 JSON object".to_string(),
                receipt,
            )
        })?;

        let command_label = params
            .get("command")
            .and_then(Value::as_str)
            .map(sanitize_label)
            .unwrap_or_else(|| "<invalid>".to_string());

        for key in params.keys() {
            if key != "command" && key != "args" {
                let reason = match key.as_str() {
                    "cwd" => "cli_invalid_request[unexpected_param=cwd]: cwd 由操作者配置固定，不允许请求覆盖或逃逸",
                    "env" => "cli_invalid_request[unexpected_param=env]: 环境变量由操作者配置 env_allowlist 决定，不允许请求注入",
                    "shell" => "cli_invalid_request[unexpected_param=shell]: 受控 CLI 不提供 shell",
                    _ => "cli_invalid_request[unexpected_param]: 请求包含未登记的顶层字段",
                };
                let full = format!("{reason} (param={:?})", sanitize_label(key));
                return Err(self.deny(started, &command_label, full, receipt));
            }
        }

        let command = match params.get("command") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::String(_)) => {
                return Err(self.deny(
                    started,
                    "<invalid>",
                    "cli_invalid_request[command]: command 不能为空".to_string(),
                    receipt,
                ))
            }
            _ => {
                return Err(self.deny(
                    started,
                    "<invalid>",
                    "cli_invalid_request[command]: 缺少字符串 command 字段".to_string(),
                    receipt,
                ))
            }
        };
        let safe_command = sanitize_label(&command);

        let Some(spec) = self.config.commands.iter().find(|c| c.name == command) else {
            return Err(self.deny(
                started,
                &safe_command,
                format!("cli_command_not_allowed[command={safe_command}]: 命令不在操作者静态 allowlist 中"),
                receipt,
            ));
        };

        let empty_args = Map::new();
        let args_map = match params.get("args") {
            None => &empty_args,
            Some(Value::Object(map)) => map,
            Some(_) => {
                return Err(self.deny(
                    started,
                    &safe_command,
                    "cli_invalid_request[args]: args 必须是 object".to_string(),
                    receipt,
                ))
            }
        };

        for key in args_map.keys() {
            if !spec.placeholders.iter().any(|p| p == key) {
                return Err(self.deny(
                    started,
                    &safe_command,
                    format!(
                        "cli_argv_invalid[unexpected_arg={}]: 当前命令模板没有该参数",
                        sanitize_label(key)
                    ),
                    receipt,
                ));
            }
        }

        let mut values: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        for placeholder in &spec.placeholders {
            let Some(value) = args_map.get(placeholder) else {
                return Err(self.deny(
                    started,
                    &safe_command,
                    format!(
                        "cli_argv_invalid[missing_arg={}]: 缺少命令模板参数",
                        sanitize_label(placeholder)
                    ),
                    receipt,
                ));
            };
            let Some(value_str) = value.as_str() else {
                return Err(self.deny(
                    started,
                    &safe_command,
                    format!(
                        "cli_argv_invalid[param={}]: 参数值必须是字符串",
                        sanitize_label(placeholder)
                    ),
                    receipt,
                ));
            };
            if value_str.len() > self.config.max_arg_bytes {
                return Err(self.deny(
                    started,
                    &safe_command,
                    format!(
                        "cli_argv_invalid[param={}]: 参数长度超过 max_arg_bytes={}",
                        sanitize_label(placeholder),
                        self.config.max_arg_bytes
                    ),
                    receipt,
                ));
            }
            if value_str.contains('\0') {
                return Err(self.deny(
                    started,
                    &safe_command,
                    format!(
                        "cli_argv_invalid[param={}]: 参数包含 NUL 字符",
                        sanitize_label(placeholder)
                    ),
                    receipt,
                ));
            }
            values.insert(placeholder.as_str(), value_str);
        }

        let mut argv = Vec::with_capacity(spec.argv.len());
        let mut logged_argv = Vec::with_capacity(spec.argv.len());
        for template in &spec.argv {
            match template {
                ArgTemplate::Literal(lit) => {
                    argv.push(lit.clone());
                    logged_argv.push(lit.clone());
                }
                ArgTemplate::Placeholder { name } => {
                    let raw = values.get(name.as_str()).copied().unwrap_or("");
                    let value = if spec.path_params.contains(name) {
                        match self.resolve_workspace_path(raw) {
                            Ok(v) => v,
                            Err(reason) => {
                                return Err(self.deny(
                                    started,
                                    &safe_command,
                                    format!("{reason} (param={})", sanitize_label(name)),
                                    receipt,
                                ))
                            }
                        }
                    } else {
                        raw.to_string()
                    };
                    logged_argv.push(if is_sensitive_param(name) {
                        "<redacted>".to_string()
                    } else {
                        value.clone()
                    });
                    argv.push(value);
                }
            }
        }

        self.run_process(&safe_command, spec, &argv, &logged_argv, started, receipt)
    }

    /// 路径参数必须留在 workspace_root 内：拒绝绝对路径、`..` 与逃出工作区的符号链接。
    fn resolve_workspace_path(&self, raw: &str) -> Result<String, String> {
        if raw.is_empty() || raw.contains('\0') || raw.chars().any(|c| c.is_control()) {
            return Err("cli_argv_invalid[workspace_path]: 路径包含非法/空字符".to_string());
        }
        let path = Path::new(raw);
        if path.is_absolute() {
            return Err("cli_workspace_escape[reason=absolute_path]: 拒绝绝对路径".to_string());
        }
        let mut rel = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => rel.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(
                        "cli_workspace_escape[reason=parent_or_root]: 拒绝路径穿越组件".to_string(),
                    )
                }
            }
        }
        if rel.as_os_str().is_empty() {
            return Err("cli_argv_invalid[workspace_path]: 路径必须指向工作区条目".to_string());
        }
        let candidate = self.config.workspace_root.join(&rel);
        let mut probe = candidate.clone();
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        while !probe.exists() {
            if let Ok(meta) = fs::symlink_metadata(&probe) {
                if meta.file_type().is_symlink() {
                    return Err(
                        "cli_workspace_escape[reason=dangling_symlink]: 拒绝悬空/越界符号链接"
                            .to_string(),
                    );
                }
            }
            let Some(name) = probe.file_name() else {
                return Err("cli_workspace_escape[reason=unresolvable]: 无法解析路径".to_string());
            };
            suffix.push(name.to_os_string());
            let Some(parent) = probe.parent() else {
                return Err("cli_workspace_escape[reason=unresolvable]: 无法解析父目录".to_string());
            };
            probe = parent.to_path_buf();
            if !probe.starts_with(&self.config.workspace_root) {
                return Err(
                    "cli_workspace_escape[reason=parent_outside]: 父目录逃出工作区".to_string(),
                );
            }
        }
        let canonical = fs::canonicalize(&probe).map_err(|_| {
            "cli_workspace_escape[reason=canonicalize_failed]: 无法规范化路径".to_string()
        })?;
        if !canonical.starts_with(&self.config.workspace_root) {
            return Err(
                "cli_workspace_escape[reason=symlink_outside]: 符号链接目标逃出工作区".to_string(),
            );
        }
        let mut resolved = canonical;
        for part in suffix.iter().rev() {
            resolved.push(part);
        }
        if !resolved.starts_with(&self.config.workspace_root) {
            return Err(
                "cli_workspace_escape[reason=resolved_outside]: 规范化路径逃出工作区".to_string(),
            );
        }
        // 传递规范化后的工作区内绝对路径，避免校验后相对路径上的符号链接被替换。
        Ok(resolved.to_string_lossy().to_string())
    }

    fn run_process(
        &self,
        command_name: &str,
        spec: &CliCommandSpec,
        argv: &[String],
        logged_argv: &[String],
        started: Instant,
        receipt: &PermissionReceipt,
    ) -> Result<ToolOutput, ToolError> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(argv)
            .current_dir(&self.config.workspace_root)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in &self.config.env_allowlist {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                return Err(self.runtime_error(
                    started,
                    command_name,
                    logged_argv,
                    None,
                    format!("cli_spawn_failed[command={command_name}]: 无法启动进程: {e}"),
                    receipt,
                ))
            }
        };

        let limit = self.config.max_output_bytes;
        let stdout_pipe = match child.stdout.take() {
            Some(pipe) => pipe,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(self.runtime_error(
                    started,
                    command_name,
                    logged_argv,
                    None,
                    format!("cli_pipe_unavailable[command={command_name} stream=stdout]"),
                    receipt,
                ));
            }
        };
        let stderr_pipe = match child.stderr.take() {
            Some(pipe) => pipe,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(self.runtime_error(
                    started,
                    command_name,
                    logged_argv,
                    None,
                    format!("cli_pipe_unavailable[command={command_name} stream=stderr]"),
                    receipt,
                ));
            }
        };
        let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stdout_overflow = Arc::new(AtomicBool::new(false));
        let stderr_overflow = Arc::new(AtomicBool::new(false));
        let total_output_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let (stderr_tx, stderr_rx) = mpsc::channel();
        let stdout_handle = spawn_limited_reader(
            stdout_pipe,
            limit,
            stdout_buf.clone(),
            stdout_overflow.clone(),
            total_output_bytes.clone(),
            stdout_tx,
        );
        let stderr_handle = spawn_limited_reader(
            stderr_pipe,
            limit,
            stderr_buf.clone(),
            stderr_overflow.clone(),
            total_output_bytes.clone(),
            stderr_tx,
        );

        let deadline = Instant::now() + Duration::from_millis(self.config.timeout_ms);
        let mut exit_status = None;
        let mut timed_out = false;
        let mut overflow_stream: Option<&'static str> = None;
        let mut wait_error: Option<String> = None;

        loop {
            if stdout_overflow.load(Ordering::SeqCst) {
                overflow_stream = Some("stdout");
                break;
            }
            if stderr_overflow.load(Ordering::SeqCst) {
                overflow_stream = Some("stderr");
                break;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    exit_status = Some(status);
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    wait_error = Some(format!("cli_wait_failed[command={command_name}]: {e}"));
                    break;
                }
            }
            if Instant::now() >= deadline {
                timed_out = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        if timed_out || overflow_stream.is_some() || wait_error.is_some() {
            let _ = child.kill();
            if let Ok(status) = child.wait() {
                if exit_status.is_none() {
                    exit_status = Some(status);
                }
            }
        }

        // 子进程退出后管道应 EOF；给有界等待，避免孙进程持有管道导致本工具无限阻塞。
        if stdout_rx.recv_timeout(Duration::from_secs(2)).is_ok() {
            let _ = stdout_handle.join();
        }
        if stderr_rx.recv_timeout(Duration::from_secs(2)).is_ok() {
            let _ = stderr_handle.join();
        }

        let (stdout_bytes, stderr_bytes) = {
            let out = stdout_buf.lock().unwrap_or_else(|e| e.into_inner());
            let err = stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
            (out.clone(), err.clone())
        };
        let exit_code = exit_status.as_ref().and_then(|s| s.code());
        let status_success = exit_status.as_ref().map(|s| s.success()).unwrap_or(false);

        if let Some(err) = wait_error {
            return Err(self.runtime_error(
                started,
                command_name,
                logged_argv,
                exit_code,
                err,
                receipt,
            ));
        }
        if timed_out {
            return Err(self.runtime_error(
                started,
                command_name,
                logged_argv,
                exit_code,
                format!(
                    "cli_timeout[command={command_name} timeout_ms={}]: 执行超时，已终止且不回落",
                    self.config.timeout_ms
                ),
                receipt,
            ));
        }
        let overflow = overflow_stream.or_else(|| {
            if stdout_bytes.len() > limit {
                Some("stdout")
            } else if stderr_bytes.len() > limit {
                Some("stderr")
            } else if stdout_bytes.len().saturating_add(stderr_bytes.len()) > limit {
                Some("combined")
            } else {
                None
            }
        });
        if let Some(stream) = overflow {
            return Err(self.runtime_error(
                started,
                command_name,
                logged_argv,
                exit_code,
                format!(
                    "cli_output_limit_exceeded[command={command_name} stream={stream} limit_bytes={limit}]: 输出超过上限，已终止/拒绝"
                ),
                receipt,
            ));
        }

        let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
        let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();
        let duration_ms = started.elapsed().as_millis() as u64;
        let data = serde_json::json!({
            "command": command_name,
            "exit_code": exit_code,
            "success": status_success,
            "stdout": stdout,
            "stderr": stderr,
            "duration_ms": duration_ms,
            "route": "trust-layer",
            "permissions_enforced": receipt.permissions_enforced,
            "non_sandbox": true,
        });
        self.audit(
            "allow",
            command_name,
            Some(logged_argv),
            exit_code,
            started,
            None,
            receipt,
        );
        let mut output = ToolOutput::success(data);
        output.duration_ms = Some(duration_ms);
        Ok(output)
    }
}

impl Tool for ControlledCliTool {
    fn name(&self) -> &str {
        &self.manifest.name
    }

    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn execution_surface(&self) -> ExecutionSurface {
        ExecutionSurface::TrustLayer
    }

    fn execute(&self, req: ExecutionRequest) -> Result<ToolOutput, ToolError> {
        let started = Instant::now();
        // 显式复用一个权限门：trust-layer 放行回执明确 permissions_enforced=false / 非沙箱。
        let receipt = PermissionGate::authorize(&self.manifest, self.execution_surface())?;
        // SD-05：freeze 与 Critical 批准门覆盖受控 CLI；批准前不解析/不启动进程。
        if let Err(e) = tentacle_core::security::guard_direct_execution(&self.manifest, &req) {
            let command = req
                .params
                .get("command")
                .and_then(Value::as_str)
                .map(sanitize_label)
                .unwrap_or_else(|| "<invalid>".to_string());
            self.audit(
                "deny",
                &command,
                None,
                None,
                started,
                Some(&e.to_string()),
                &receipt,
            );
            return Err(e);
        }
        self.execute_inner(&req, started, &receipt)
    }
}

fn spawn_limited_reader<R: Read + Send + 'static>(
    mut reader: R,
    limit: usize,
    buf: Arc<Mutex<Vec<u8>>>,
    overflow: Arc<AtomicBool>,
    total_output_bytes: Arc<std::sync::atomic::AtomicUsize>,
    done: mpsc::Sender<()>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let stored = {
                        let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.len() <= limit {
                            let remaining = limit.saturating_add(1).saturating_sub(guard.len());
                            let take = n.min(remaining);
                            guard.extend_from_slice(&chunk[..take]);
                            take
                        } else {
                            0
                        }
                    };
                    let combined = total_output_bytes
                        .fetch_add(stored, Ordering::SeqCst)
                        .saturating_add(stored);
                    let local_over = buf.lock().map(|g| g.len() > limit).unwrap_or(true);
                    if combined > limit || local_over {
                        overflow.store(true, Ordering::SeqCst);
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = done.send(());
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn existing_program(candidates: &[&str]) -> String {
        candidates
            .iter()
            .find(|p| Path::new(p).is_file())
            .unwrap_or_else(|| panic!("no test program found in {candidates:?}"))
            .to_string()
    }

    fn config_with(dir: &Path, commands: Value, extra: Value) -> String {
        let mut root = serde_json::json!({
            "tool_name": "controlled_cli",
            "description": "unit test controlled cli",
            "workspace_root": dir.to_string_lossy(),
            "timeout_ms": 3000,
            "max_output_bytes": 4096,
            "commands": commands,
        });
        if let (Some(root_obj), Some(extra_obj)) = (root.as_object_mut(), extra.as_object()) {
            for (k, v) in extra_obj {
                root_obj.insert(k.clone(), v.clone());
            }
        }
        root.to_string()
    }

    fn req(command: &str, args: Value) -> ExecutionRequest {
        ExecutionRequest {
            tool: "controlled_cli".to_string(),
            params: serde_json::json!({ "command": command, "args": args }),
            identity_labels: std::collections::HashMap::new(),
            trace_id: None,
            seen_entropy_bloom: None,
        }
    }

    #[test]
    fn config_rejects_shell_unknown_fields_bad_templates_and_wildcards() {
        let dir = tempfile::tempdir().unwrap();
        let sh = existing_program(&["/bin/sh", "/usr/bin/sh"]);
        let bad_shell = config_with(
            dir.path(),
            serde_json::json!([{ "name": "shell", "program": sh, "argv": ["-c", "{cmd}"] }]),
            serde_json::json!({}),
        );
        let err = ControlledCliConfig::from_json_str(&bad_shell).unwrap_err();
        assert!(err.contains("cli_program_forbidden"), "{err}");

        let echo = existing_program(&["/bin/echo", "/usr/bin/echo"]);
        let unknown = format!(
            "{{\"tool_name\":\"controlled_cli\",\"workspace_root\":{}, \"commands\":[{{\"name\":\"echo\",\"program\":\"{}\",\"argv\":[]}}],\"unexpected\":true}}",
            serde_json::json!(dir.path().to_string_lossy()),
            echo
        );
        let err = ControlledCliConfig::from_json_str(&unknown).unwrap_err();
        assert!(err.contains("未知字段"), "{err}");

        let mixed = config_with(
            dir.path(),
            serde_json::json!([{ "name": "echo", "program": echo, "argv": ["--text={text}"] }]),
            serde_json::json!({}),
        );
        let err = ControlledCliConfig::from_json_str(&mixed).unwrap_err();
        assert!(err.contains("整 token 占位符"), "{err}");

        let bad_path_param = config_with(
            dir.path(),
            serde_json::json!([{ "name": "echo", "program": echo, "argv": ["{text}"], "path_params": ["missing"] }]),
            serde_json::json!({}),
        );
        let err = ControlledCliConfig::from_json_str(&bad_path_param).unwrap_err();
        assert!(err.contains("path_params"), "{err}");

        let wildcard = config_with(
            dir.path(),
            serde_json::json!([{ "name": "echo", "program": echo, "argv": [] }]),
            serde_json::json!({ "env_allowlist": ["*"] }),
        );
        let err = ControlledCliConfig::from_json_str(&wildcard).unwrap_err();
        assert!(err.contains("env_allowlist"), "{err}");
    }

    #[test]
    fn structured_argv_executes_without_shell_expansion_and_marks_trust_layer() {
        let dir = tempfile::tempdir().unwrap();
        let canary = dir.path().join("canary");
        let echo = existing_program(&["/bin/echo", "/usr/bin/echo"]);
        let cfg = config_with(
            dir.path(),
            serde_json::json!([{ "name": "echo", "program": echo, "argv": ["-n", "{text}"] }]),
            serde_json::json!({}),
        );
        let tool = ControlledCliTool::new(ControlledCliConfig::from_json_str(&cfg).unwrap());
        assert_eq!(tool.execution_surface(), ExecutionSurface::TrustLayer);
        assert!(
            tool.manifest().permissions.execute,
            "manifest 声明 execute:true"
        );
        assert_eq!(tool.execution_surface().layer_label(), "trust-layer");

        let injection = format!("hello; touch {}", canary.display());
        let out = tool
            .execute(req("echo", serde_json::json!({ "text": injection })))
            .unwrap();
        assert!(out.ok);
        let data = out.data.unwrap();
        assert_eq!(data["exit_code"], 0);
        assert_eq!(data["success"], true);
        assert_eq!(data["stdout"], injection, "必须作为单个 argv 字面量传递");
        assert_eq!(data["stderr"], "");
        assert_eq!(data["route"], "trust-layer");
        assert_eq!(data["permissions_enforced"], false);
        assert_eq!(data["non_sandbox"], true);
        assert!(data["duration_ms"].is_u64());
        assert!(!canary.exists(), "shell 注入不得产生副作用");
    }

    #[test]
    fn unregistered_invalid_args_cwd_env_and_path_escape_are_denied_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let outside_parent = tempfile::tempdir().unwrap();
        let outside_file = outside_parent.path().join("outside.txt");
        fs::write(&outside_file, b"outside-secret").unwrap();
        symlink(&outside_file, dir.path().join("link.txt")).unwrap();
        let canary = outside_parent.path().join("canary");
        let echo = existing_program(&["/bin/echo", "/usr/bin/echo"]);
        let cat = existing_program(&["/bin/cat", "/usr/bin/cat"]);
        let touch = existing_program(&["/usr/bin/touch", "/bin/touch"]);
        let cfg = config_with(
            dir.path(),
            serde_json::json!([
                { "name": "echo", "program": echo, "argv": ["-n", "{text}"] },
                { "name": "create", "program": touch, "argv": ["{file}"], "path_params": ["file"] },
                { "name": "read", "program": cat, "argv": ["{file}"], "path_params": ["file"] }
            ]),
            serde_json::json!({}),
        );
        let tool = ControlledCliTool::new(ControlledCliConfig::from_json_str(&cfg).unwrap());

        let cases = [
            (
                req("missing", serde_json::json!({})),
                "cli_command_not_allowed",
            ),
            (
                req("echo", serde_json::json!({})),
                "cli_argv_invalid[missing_arg=text]",
            ),
            (
                req("echo", serde_json::json!({ "text": 42 })),
                "cli_argv_invalid[param=text]",
            ),
            (
                req("echo", serde_json::json!({ "text": "x", "extra": "y" })),
                "cli_argv_invalid[unexpected_arg=extra]",
            ),
            (
                req("create", serde_json::json!({ "file": "../canary" })),
                "cli_workspace_escape",
            ),
            (
                req(
                    "create",
                    serde_json::json!({ "file": canary.to_string_lossy() }),
                ),
                "cli_workspace_escape",
            ),
            (
                req("read", serde_json::json!({ "file": "link.txt" })),
                "cli_workspace_escape[reason=symlink_outside]",
            ),
        ];
        for (request, expected) in cases {
            let err = tool.execute(request).unwrap_err();
            assert!(matches!(err, ToolError::PermissionDenied(_)), "{err}");
            let msg = err.to_string();
            assert!(msg.contains("permission denied:"), "{msg}");
            assert!(msg.contains(expected), "expected {expected}: {msg}");
        }
        assert!(!canary.exists(), "路径逃逸拒绝前不得 spawn 产生副作用");

        let cwd_injection = ExecutionRequest {
            tool: "controlled_cli".to_string(),
            params: serde_json::json!({ "command": "echo", "args": { "text": "x" }, "cwd": "/tmp" }),
            identity_labels: std::collections::HashMap::new(),
            trace_id: None,
            seen_entropy_bloom: None,
        };
        let err = tool.execute(cwd_injection).unwrap_err();
        assert!(
            err.to_string()
                .contains("cli_invalid_request[unexpected_param=cwd]"),
            "{err}"
        );

        let env_injection = ExecutionRequest {
            tool: "controlled_cli".to_string(),
            params: serde_json::json!({ "command": "echo", "args": { "text": "x" }, "env": { "SECRET_TOKEN": "x" } }),
            identity_labels: std::collections::HashMap::new(),
            trace_id: None,
            seen_entropy_bloom: None,
        };
        let err = tool.execute(env_injection).unwrap_err();
        assert!(
            err.to_string()
                .contains("cli_invalid_request[unexpected_param=env]"),
            "{err}"
        );
    }

    #[test]
    fn timeout_and_output_limit_are_named_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("big.txt"), vec![b'A'; 2048]).unwrap();
        let echo = existing_program(&["/bin/echo", "/usr/bin/echo"]);
        let cat = existing_program(&["/bin/cat", "/usr/bin/cat"]);
        let sleep = existing_program(&["/bin/sleep", "/usr/bin/sleep"]);
        let cfg = config_with(
            dir.path(),
            serde_json::json!([
                { "name": "echo", "program": echo, "argv": ["-n", "{text}"] },
                { "name": "read", "program": cat, "argv": ["{file}"], "path_params": ["file"] },
                { "name": "sleep", "program": sleep, "argv": ["{seconds}"] }
            ]),
            serde_json::json!({ "timeout_ms": 200, "max_output_bytes": 32 }),
        );
        let tool = ControlledCliTool::new(ControlledCliConfig::from_json_str(&cfg).unwrap());

        let ok = tool
            .execute(req("echo", serde_json::json!({ "text": "tiny" })))
            .unwrap();
        assert_eq!(ok.data.as_ref().unwrap()["stdout"], "tiny");

        let started = Instant::now();
        let err = tool
            .execute(req("sleep", serde_json::json!({ "seconds": "5" })))
            .unwrap_err();
        assert!(err.to_string().contains("cli_timeout"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timeout 未及时终止: {:?}",
            started.elapsed()
        );

        let err = tool
            .execute(req("read", serde_json::json!({ "file": "big.txt" })))
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("cli_output_limit_exceeded"), "{msg}");
        assert!(msg.contains("limit_bytes=32"), "{msg}");

        let err = tool
            .execute(req("echo", serde_json::json!({ "text": "x".repeat(64) })))
            .unwrap_err();
        assert!(
            err.to_string().contains("cli_output_limit_exceeded"),
            "{err}"
        );
    }

    #[test]
    fn sensitive_param_marker_is_redacted_ready() {
        assert!(is_sensitive_param("api_token"));
        assert!(is_sensitive_param("Password"));
        assert!(is_sensitive_param("private_key"));
        assert!(!is_sensitive_param("text"));
        assert!(!is_sensitive_param("file"));
    }
}
