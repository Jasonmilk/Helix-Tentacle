//! RuntimeLoader — 主二进制唯一受支持的插件加载/执行调度层（2026-12-30）
//!
//! 设计目标（Foundation 第 3 单）：
//! 1. 统一 runtime：`.wasm` → `WasmTool` + `WasmSandbox`；沙箱方言 `.js` → `RuntimeJsTool` + `JsSandbox`。
//!    三种传输（stdio/http/grpc）共享同一个 `ToolRegistry`，执行都走同一条 `Tool` trait 路径。
//! 2. 禁止静默回落：统一 runtime 不可用/不支持/加载失败/执行失败时给出具名错误并失败结束；
//!    绝不尝试失败后再调用旧的外部进程路径。
//! 3. 显式信任层：仅静态分类为 legacy Node/外部可执行体、且名字由操作者通过
//!    `--trust-layer <TOOL>` 显式列出（`TrustedProcessEntry`）时才注册 `TrustedProcessTool`。
//!    信任层在加载决策前静态判定，不是 loader 失败后的 fallback；信任层不做权限强制
//!    （SD-03/SD-05 仍 OPEN），只把“走旧外部进程”变成可见、可审计、默认关闭的选择。
//!
//! 注意：权限声明（network/filesystem/execute）、Critical 共识、调用方认证不在本模块实现范围。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tentacle_core::error::ToolError;
use tentacle_core::manifest::{verify_file_integrity, Manifest};
use tentacle_core::registry::{ScanReport, ToolRegistry};
use tentacle_core::tool::{ExecutionRequest, OutputChunk, Tool, ToolOutput};
use tentacle_js::JsSandbox;
use tentacle_wasm::WasmSandbox;

use crate::wasm_tool::WasmTool;

/// 显式信任层登记项：工具名 + 操作者给出的理由（必须可审计）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedProcessEntry {
    pub tool: String,
    pub reason: String,
}

/// 工具加载后的显式路径（供 report/日志/测试区分三类结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeRoute {
    /// 统一 runtime/loader：`runtime` 为 `"wasm"` 或 `"js-sandbox"`。
    UnifiedRuntime(&'static str),
    /// 显式信任层：旧外部进程路径，只在显式登记时可达。
    TrustLayer,
    /// 具名拒绝：仍注册占位 Tool 以便发现/索引，执行返回带原因的失败。
    NamedReject,
}

impl RuntimeRoute {
    /// 日志用稳定标签（`route=...`）。
    pub fn label(&self) -> String {
        match self {
            RuntimeRoute::UnifiedRuntime(runtime) => format!("unified-runtime runtime={runtime}"),
            RuntimeRoute::TrustLayer => "trust-layer".to_string(),
            RuntimeRoute::NamedReject => "named-reject".to_string(),
        }
    }
}

/// 单个工具的加载路径记录。
#[derive(Debug, Clone)]
pub struct RuntimeLoadEntry {
    pub tool: String,
    pub executable: String,
    pub route: RuntimeRoute,
    pub detail: String,
}

/// 批量加载报告（扫描统计 + 每个工具的路径 + 未命中的信任层请求）。
#[derive(Debug)]
pub struct RuntimeLoadReport {
    pub scan: ScanReport,
    pub entries: Vec<RuntimeLoadEntry>,
    pub trusted_requests: Vec<TrustedProcessEntry>,
    pub unused_trusted_requests: Vec<String>,
}

/// 统一插件加载/调度器。
pub struct RuntimeLoader {
    plugin_dir: PathBuf,
    wasm_sandbox: Option<Arc<WasmSandbox>>,
    js_sandbox: Option<Arc<JsSandbox>>,
    trusted_process_tools: Vec<TrustedProcessEntry>,
}

impl RuntimeLoader {
    pub fn new(plugin_dir: impl Into<PathBuf>) -> Self {
        Self {
            plugin_dir: plugin_dir.into(),
            wasm_sandbox: None,
            js_sandbox: None,
            trusted_process_tools: Vec::new(),
        }
    }

    pub fn with_wasm_sandbox(mut self, sandbox: Arc<WasmSandbox>) -> Self {
        self.wasm_sandbox = Some(sandbox);
        self
    }

    pub fn with_js_sandbox(mut self, sandbox: Arc<JsSandbox>) -> Self {
        self.js_sandbox = Some(sandbox);
        self
    }

    /// 显式登记信任层成员。只对静态分类为 legacy 的外部执行体生效；
    /// 对 `.wasm` / 沙箱方言 `.js` 永远走统一 runtime（即便列在信任层也不改变路径）。
    pub fn with_trusted_process_tools(mut self, entries: Vec<TrustedProcessEntry>) -> Self {
        self.trusted_process_tools = entries;
        self
    }

    /// 扫描插件目录，为每个已注册 Manifest 选择唯一路径并注册对应 Tool。
    ///
    /// 不会对任何 loader 失败/不支持工具调用外部进程：失败一律注册 `RejectedTool`。
    pub fn load_all(&self, registry: &mut ToolRegistry) -> Result<RuntimeLoadReport, ToolError> {
        let scan = registry
            .scan_plugins()
            .map_err(|e| ToolError::ExecutionFailed(format!("scan failed: {}", e)))?;

        let mut manifests: Vec<Manifest> = registry
            .index()
            .iter()
            .filter_map(|idx| registry.get_manifest(&idx.name).cloned())
            .collect();
        manifests.sort_by(|a, b| a.name.cmp(&b.name));

        let mut entries = Vec::with_capacity(manifests.len());
        for manifest in manifests {
            let (route, detail, tool) = self.load_one(&manifest);
            if registry.get_tool(&manifest.name).is_none() {
                if let Err(e) = registry.register_tool(tool) {
                    eprintln!(
                        "[runtime-loader] 工具注册失败 tool={} route={} err={}",
                        manifest.name,
                        route.label(),
                        e
                    );
                }
            }
            entries.push(RuntimeLoadEntry {
                tool: manifest.name.clone(),
                executable: manifest.executable.clone(),
                route,
                detail,
            });
        }

        let unused_trusted_requests = self
            .trusted_process_tools
            .iter()
            .filter(|req| {
                !entries
                    .iter()
                    .any(|e| e.tool == req.tool && e.route == RuntimeRoute::TrustLayer)
            })
            .map(|req| req.tool.clone())
            .collect();

        Ok(RuntimeLoadReport {
            scan,
            entries,
            trusted_requests: self.trusted_process_tools.clone(),
            unused_trusted_requests,
        })
    }

    fn load_one(&self, manifest: &Manifest) -> (RuntimeRoute, String, Arc<dyn Tool>) {
        let exe_path = self.plugin_dir.join(&manifest.executable);
        if !exe_path.exists() {
            let detail = format!("executable_missing: 执行体不存在 {:?}", exe_path);
            return self.rejected(manifest, detail);
        }

        let ext = exe_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();

        match ext.as_str() {
            "wasm" => self.load_wasm(manifest, &exe_path),
            "js" => self.load_js(manifest, &exe_path),
            other => self.load_legacy_or_reject(
                manifest,
                &exe_path,
                format!("unsupported_executable_extension: .{other}"),
            ),
        }
    }

    fn load_wasm(&self, manifest: &Manifest, exe_path: &Path) -> (RuntimeRoute, String, Arc<dyn Tool>) {
        let Some(sandbox) = &self.wasm_sandbox else {
            return self.rejected(
                manifest,
                "runtime_unavailable: wasm sandbox 未初始化（不回落外部进程）".to_string(),
            );
        };
        let bytes = match std::fs::read(exe_path) {
            Ok(b) => b,
            Err(e) => {
                return self.rejected(
                    manifest,
                    format!("runtime_load_failed: 读取 WASM 失败: {e}（不回落外部进程）"),
                )
            }
        };
        if let Err(e) = verify_file_integrity(manifest, &self.plugin_dir) {
            return self.rejected(
                manifest,
                format!("integrity_check_failed: {e}（不回落外部进程）"),
            );
        }
        let tool = WasmTool::new(manifest.clone(), bytes, sandbox.clone());
        (
            RuntimeRoute::UnifiedRuntime("wasm"),
            "统一 runtime/loader：wasmtime sandbox".to_string(),
            Arc::new(tool),
        )
    }

    fn load_js(&self, manifest: &Manifest, exe_path: &Path) -> (RuntimeRoute, String, Arc<dyn Tool>) {
        let source = match std::fs::read_to_string(exe_path) {
            Ok(s) => s,
            Err(e) => {
                return self.rejected(
                    manifest,
                    format!("runtime_load_failed: 读取 JS 失败: {e}（不回落外部进程）"),
                )
            }
        };

        if looks_like_legacy_node(&source) {
            return self.load_legacy_or_reject(
                manifest,
                exe_path,
                "legacy_node_script: 使用 Node/CommonJS 主机能力，不属于沙箱 JS 方言".to_string(),
            );
        }

        let Some(sandbox) = &self.js_sandbox else {
            return self.rejected(
                manifest,
                "runtime_unavailable: js sandbox 未初始化（不回落外部进程）".to_string(),
            );
        };
        if let Err(e) = verify_file_integrity(manifest, &self.plugin_dir) {
            return self.rejected(
                manifest,
                format!("integrity_check_failed: {e}（不回落外部进程）"),
            );
        }
        let tool = RuntimeJsTool::new(manifest.clone(), source, sandbox.clone());
        (
            RuntimeRoute::UnifiedRuntime("js-sandbox"),
            "统一 runtime/loader：QuickJS sandbox（参数注入 __tentacle_params__，结果按 JSON 解析）"
                .to_string(),
            Arc::new(tool),
        )
    }

    /// 旧外部执行体只允许“显式信任层”或“具名拒绝”两条路，且都在加载决策时静态确定。
    fn load_legacy_or_reject(
        &self,
        manifest: &Manifest,
        exe_path: &Path,
        unsupported_reason: String,
    ) -> (RuntimeRoute, String, Arc<dyn Tool>) {
        let Some(entry) = self
            .trusted_process_tools
            .iter()
            .find(|e| e.tool == manifest.name)
        else {
            return self.rejected(
                manifest,
                format!(
                    "{unsupported_reason}；不在显式信任层（如确需旧外部进程，由操作者显式 --trust-layer {}）",
                    manifest.name
                ),
            );
        };

        if let Err(e) = verify_file_integrity(manifest, &self.plugin_dir) {
            return self.rejected(
                manifest,
                format!("integrity_check_failed: {e}（不回落外部进程）"),
            );
        }
        let tool = TrustedProcessTool::new(
            manifest.clone(),
            exe_path.to_path_buf(),
            self.plugin_dir.clone(),
            entry.reason.clone(),
        );
        (
            RuntimeRoute::TrustLayer,
            format!("显式信任层：{}（{}）", entry.tool, entry.reason),
            Arc::new(tool),
        )
    }

    fn rejected(
        &self,
        manifest: &Manifest,
        detail: String,
    ) -> (RuntimeRoute, String, Arc<dyn Tool>) {
        let tool = RejectedTool {
            manifest: manifest.clone(),
            reason: detail.clone(),
        };
        (RuntimeRoute::NamedReject, detail, Arc::new(tool))
    }
}

/// 静态分类：含 Node/CommonJS 主机能力的脚本归为 legacy，不能进入无 Node API 的沙箱 JS runtime。
///
/// 这是加载路径选择（不是权限/安全边界）；新增沙箱 JS 插件时不得使用这些主机接口。
fn looks_like_legacy_node(source: &str) -> bool {
    const MARKERS: &[&str] = &[
        "require(",
        "process.argv",
        "process.env",
        "process.exit",
        "child_process",
        "execFileSync",
        "execSync",
        "spawnSync",
        "module.exports",
        "__dirname",
        "#!/usr/bin/env node",
    ];
    MARKERS.iter().any(|m| source.contains(m))
}

/// 统一 runtime 的 JS 工具：QuickJS 沙箱 + 参数注入 + JSON 结果解析。
pub struct RuntimeJsTool {
    manifest: Manifest,
    js_code: String,
    sandbox: Arc<JsSandbox>,
}

impl RuntimeJsTool {
    pub fn new(manifest: Manifest, js_code: String, sandbox: Arc<JsSandbox>) -> Self {
        Self {
            manifest,
            js_code,
            sandbox,
        }
    }
}

impl Tool for RuntimeJsTool {
    fn name(&self) -> &str {
        &self.manifest.name
    }

    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn execute(&self, req: ExecutionRequest) -> Result<ToolOutput, ToolError> {
        eprintln!(
            "[runtime] execute tool={} route=unified-runtime runtime=js-sandbox",
            self.manifest.name
        );
        let timeout_ms = self.manifest.timeout_ms as u64;
        let output = self
            .sandbox
            .execute_with_params(&self.js_code, &self.manifest, timeout_ms, &req.params)
            .map_err(|e| {
                ToolError::ExecutionFailed(format!(
                    "runtime_js_sandbox[tool={}]: {}（统一 runtime 失败，不回落外部进程）",
                    self.manifest.name, e
                ))
            })?;
        // 沙箱 JS 方言约定返回 JSON 字符串（`JSON.stringify(...)`）作为 ToolOutput.data；
        // 非 JSON 字符串保留在 value 下，不改变原有 JsTool 的兼容包装。
        let data = serde_json::from_str::<serde_json::Value>(&output.value)
            .unwrap_or_else(|_| serde_json::json!({ "value": output.value }));
        Ok(ToolOutput::success(data))
    }
}

/// 具名拒绝占位工具：保留 manifest 发现/索引，执行时返回带原因的失败。
///
/// 它永远不会启动外部进程；只为让“调用变成有解释的拒绝”而不是静默消失。
pub struct RejectedTool {
    manifest: Manifest,
    reason: String,
}

impl Tool for RejectedTool {
    fn name(&self) -> &str {
        &self.manifest.name
    }

    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn execute(&self, _req: ExecutionRequest) -> Result<ToolOutput, ToolError> {
        eprintln!(
            "[runtime-reject] execute tool={} reason={}",
            self.manifest.name, self.reason
        );
        Err(ToolError::ExecutionFailed(format!(
            "runtime_rejected[tool={}]: {}（未进入统一 runtime/loader，也不在显式信任层；未调用外部进程）",
            self.manifest.name, self.reason
        )))
    }

    fn execute_stream(
        &self,
        _req: ExecutionRequest,
    ) -> Result<Box<dyn Iterator<Item = OutputChunk> + Send>, ToolError> {
        Err(ToolError::ExecutionFailed(format!(
            "runtime_rejected[tool={}]: {}（未进入统一 runtime/loader，也不在显式信任层）",
            self.manifest.name, self.reason
        )))
    }
}

/// 显式信任层的旧外部进程工具（原 ProcessTool 的唯一安放点）。
///
/// 仅在 `RuntimeLoader` 静态分类为 legacy 且工具名出现在 `TrustedProcessEntry` 时构造；
/// 不做权限声明强制（SD-03 OPEN），调用前会打印 `[trust-layer] execute ...` 审计日志。
pub struct TrustedProcessTool {
    manifest: Manifest,
    executable_path: PathBuf,
    plugin_dir: PathBuf,
    reason: String,
}

impl TrustedProcessTool {
    pub fn new(
        manifest: Manifest,
        executable_path: PathBuf,
        plugin_dir: PathBuf,
        reason: String,
    ) -> Self {
        Self {
            manifest,
            executable_path,
            plugin_dir,
            reason,
        }
    }
}

impl Tool for TrustedProcessTool {
    fn name(&self) -> &str {
        &self.manifest.name
    }

    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn execute(&self, req: ExecutionRequest) -> Result<ToolOutput, ToolError> {
        use std::process::Command;

        eprintln!(
            "[trust-layer] execute tool={} route=trust-layer reason={} executable={}",
            self.manifest.name,
            self.reason,
            self.executable_path.display()
        );

        // 根据 executable 扩展名选择执行方式（沿用既有显式信任路径的行为）。
        let output = if self.executable_path.extension().and_then(|e| e.to_str()) == Some("js") {
            // MCP-Learner manifest 的 ci144 块含 mcp_server 配置；从同目录 sidecar 读出来交给 proxy。
            let sidecar = Some(self.plugin_dir.join(format!("{}.manifest.json", self.manifest.name)));
            let server_config = sidecar
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                .and_then(|v| v.get("ci144").cloned())
                .unwrap_or_else(|| serde_json::json!({}));
            Command::new("node")
                .arg(&self.executable_path)
                .arg(&req.tool)
                .arg(serde_json::to_string(&req.params).unwrap_or_default())
                .arg(serde_json::to_string(&server_config).unwrap_or_default())
                .output()
        } else {
            Command::new(&self.executable_path)
                .arg(&req.tool)
                .arg(serde_json::to_string(&req.params).unwrap_or_default())
                .output()
        };

        match output {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                if output.status.success() {
                    let data = serde_json::from_str(&stdout)
                        .unwrap_or_else(|_| serde_json::json!({ "raw_output": stdout }));
                    Ok(ToolOutput::success(data))
                } else {
                    Err(ToolError::ExecutionFailed(format!(
                        "执行失败 (exit code: {:?}): {}",
                        output.status.code(),
                        stderr
                    )))
                }
            }
            Err(e) => Err(ToolError::ExecutionFailed(format!("无法启动进程: {}", e))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::tempdir;

    fn write_plugin(dir: &Path, name: &str, executable: &str, source: &str) {
        let exe_path = dir.join(executable);
        if let Some(parent) = exe_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&exe_path, source).unwrap();
        let hash = tentacle_core::manifest::compute_sha256(source.as_bytes());
        let manifest = serde_json::json!({
            "name": name,
            "version": "1.0.0",
            "description": "test plugin",
            "executable": executable,
            "integrity": { "algorithm": "sha256", "hash": hash },
            "parameters_schema": {},
            "timeout_ms": 5000
        });
        std::fs::write(
            dir.join(format!("{name}.manifest.json")),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    fn req(name: &str, params: serde_json::Value) -> ExecutionRequest {
        ExecutionRequest {
            tool: name.to_string(),
            params,
            identity_labels: HashMap::new(),
            trace_id: None,
            seen_entropy_bloom: None,
        }
    }

    #[test]
    fn sandbox_js_plugin_runs_via_unified_runtime_with_params() {
        let dir = tempdir().unwrap();
        write_plugin(
            dir.path(),
            "double",
            "double.js",
            "JSON.stringify({doubled: (globalThis.__tentacle_params__.x || 0) * 2})",
        );
        let loader = RuntimeLoader::new(dir.path())
            .with_js_sandbox(Arc::new(JsSandbox::default()));
        let mut registry = ToolRegistry::with_plugin_dir(dir.path());
        let report = loader.load_all(&mut registry).unwrap();
        assert_eq!(report.scan.scanned, 1);
        let entry = report.entries.iter().find(|e| e.tool == "double").unwrap();
        assert_eq!(entry.route, RuntimeRoute::UnifiedRuntime("js-sandbox"));

        let tool = registry.get_tool("double").expect("tool registered");
        let out = tool.execute(req("double", serde_json::json!({"x": 21}))).unwrap();
        assert!(out.ok);
        assert_eq!(out.data.unwrap()["doubled"], 42);
    }

    #[test]
    fn legacy_node_plugin_is_named_reject_by_default_and_trust_layer_is_explicit() {
        let dir = tempdir().unwrap();
        write_plugin(
            dir.path(),
            "legacy",
            "legacy.js",
            "#!/usr/bin/env node\nconst fs = require('fs');\nconsole.log('{}');\n",
        );

        // 默认：无信任层 ⇒ 具名拒绝，不启动进程。
        let loader = RuntimeLoader::new(dir.path())
            .with_js_sandbox(Arc::new(JsSandbox::default()));
        let mut registry = ToolRegistry::with_plugin_dir(dir.path());
        let report = loader.load_all(&mut registry).unwrap();
        let entry = report.entries.iter().find(|e| e.tool == "legacy").unwrap();
        assert_eq!(entry.route, RuntimeRoute::NamedReject);
        let tool = registry.get_tool("legacy").unwrap();
        let err = tool.execute(req("legacy", serde_json::json!({}))).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("runtime_rejected"), "{msg}");
        assert!(msg.contains("legacy_node_script"), "{msg}");

        // 显式信任层：加载决策阶段就确定为 trust-layer，而不是失败后回落。
        let trusted = RuntimeLoader::new(dir.path())
            .with_js_sandbox(Arc::new(JsSandbox::default()))
            .with_trusted_process_tools(vec![TrustedProcessEntry {
                tool: "legacy".to_string(),
                reason: "unit-test explicit opt-in".to_string(),
            }]);
        let mut registry = ToolRegistry::with_plugin_dir(dir.path());
        let report = trusted.load_all(&mut registry).unwrap();
        let entry = report.entries.iter().find(|e| e.tool == "legacy").unwrap();
        assert_eq!(entry.route, RuntimeRoute::TrustLayer);
        assert!(report.unused_trusted_requests.is_empty());
    }

    #[test]
    fn unavailable_js_sandbox_is_named_reject_not_process_fallback() {
        let dir = tempdir().unwrap();
        write_plugin(
            dir.path(),
            "sandbox_only",
            "sandbox_only.js",
            "JSON.stringify({ok: true})",
        );
        // 即便操作者在信任层列了名字，沙箱方言 JS 也不会切到 ProcessTool（不是 fallback）。
        let loader = RuntimeLoader::new(dir.path()).with_trusted_process_tools(vec![
            TrustedProcessEntry {
                tool: "sandbox_only".to_string(),
                reason: "must not override unified runtime".to_string(),
            },
        ]);
        let mut registry = ToolRegistry::with_plugin_dir(dir.path());
        let report = loader.load_all(&mut registry).unwrap();
        let entry = report
            .entries
            .iter()
            .find(|e| e.tool == "sandbox_only")
            .unwrap();
        assert_eq!(entry.route, RuntimeRoute::NamedReject);
        assert!(entry.detail.contains("runtime_unavailable"), "{}", entry.detail);
        let tool = registry.get_tool("sandbox_only").unwrap();
        let err = tool.execute(req("sandbox_only", serde_json::json!({}))).unwrap_err();
        assert!(err.to_string().contains("runtime_unavailable"), "{err}");
        assert_eq!(report.unused_trusted_requests, vec!["sandbox_only"]);
    }

    #[test]
    fn unavailable_wasm_sandbox_is_named_reject() {
        let dir = tempdir().unwrap();
        write_plugin(dir.path(), "wasm_tool", "wasm_tool.wasm", "\0asm\x01\0\0\0");
        let loader = RuntimeLoader::new(dir.path());
        let mut registry = ToolRegistry::with_plugin_dir(dir.path());
        let report = loader.load_all(&mut registry).unwrap();
        let entry = report.entries.iter().find(|e| e.tool == "wasm_tool").unwrap();
        assert_eq!(entry.route, RuntimeRoute::NamedReject);
        assert!(entry.detail.contains("runtime_unavailable"), "{}", entry.detail);
        let err = registry
            .get_tool("wasm_tool")
            .unwrap()
            .execute(req("wasm_tool", serde_json::json!({})))
            .unwrap_err();
        assert!(err.to_string().contains("runtime_unavailable"), "{err}");
    }

    #[test]
    fn legacy_classifier_separates_node_host_api_from_sandbox_js() {
        assert!(looks_like_legacy_node("const fs = require('fs');"));
        assert!(looks_like_legacy_node("process.argv[2]"));
        assert!(!looks_like_legacy_node(
            "JSON.stringify({series: globalThis.__tentacle_params__.x})"
        ));
    }
}