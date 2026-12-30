# ADR-0003：统一权限门、默认拒绝与 trust-layer 边界（Security-1 / SD-03 Phase 1）

## 状态

**Active**（2026-12-30，db-agent 提议；Accountable 已确认采用 SD-03 选项 C，lead 验收通过。实现选项 C 的 Phase 1，不改变 ADR-0002 的信任层约定，不改写 ADR-0002；SD-03 仍**未全部关闭**，SD-05 仍 **OPEN**）

## 问题

- SD-03 Step 0 取证表明：`permissions` 五个字段除 WASM `filesystem` preopen 外没有任何强制点，`ToolError::PermissionDenied` 零构造点；传输层/loader/内置工具各自直接执行，无法证明“越权被拒绝”。
- 现有 `RuntimeLoader` 已区分 `unified-runtime`、`trust-layer`、`named-reject`，但没有单一权限判断；如果继续让各入口各自判断，流式入口、内置工具或库路径容易绕过。
- 选项 C 的明确边界是：`trust-layer` 只做显式、静态、具名、可审计的 opt-in，**不做权限声明强制/不做沙箱**；不能把“无法强制”的声明当作允许或 advisory。

## 决策

1. **单一权限决策点**：`tentacle-core::permission` 是唯一权限语义实现：
   - `PermissionGate::authorize(&Manifest, ExecutionSurface)` 做执行前判断；
   - `PermissionGate::authorize_runtime_capabilities` 让 WASM/JS 沙箱库直接调用时复用同一能力裁定（保留既有 `Manifest::default()` 纯计算用法；名称校验仍在注册器、loader 与 `authorize`）；
   - `execute_authorized` / `execute_stream_authorized` 供 stdio、HTTP（含 `execute_stream`）、gRPC、MCP 统一先过门；
   - 真实 `Tool` 实现（`WasmTool`、`JsTool`、`RuntimeJsTool`、`TrustedProcessTool`、`TargetedScraper`）也通过 `execution_surface()` 声明所在层，保证库直接调用不绕过。
2. **三层语义与能力裁定（Security-1 范围）**：

| 层 / 能力面 | 允许条件 | 拒绝条件 |
|---|---|---|
| `unified-runtime` WASM | 空权限纯计算；`filesystem` preopen（保留既有 WASI 强制，校验条目语法） | `network` 非空；`execute:true`；`max_memory_mb`/`max_cpu_time_ms` 任意 `Some`；非法权限条目 |
| `unified-runtime` JS 沙箱 / Library | 空权限纯计算 | 任何 `network`/`filesystem`/`execute:true`/资源上限声明（当前无可核强制点） |
| `NativeHttp`（`targeted_scraper`） | 无（Security-2 实现 network allowlist 前） | 一律 `PermissionDenied`，先于参数解析与出网 |
| `trust-layer` | 仅操作者显式 `--trust-layer <TOOL>` 静态登记；回执 `permissions_enforced=false`，**不检查/不强制 permissions，不是沙箱** | 未登记走既有 `runtime_rejected`；`.wasm`/沙箱 JS 即便列名也不切层 |
| `named-reject` | 不执行（保留 manifest 索引；权限拒绝注册 `PermissionDeniedTool`） | 所有执行入口具名拒绝，无副作用 |

3. **默认拒绝与非法声明**：
   - 空名 manifest 在 `ToolRegistry::register_manifest` / `scan_plugins` 与权限门拒绝；空 `executable` 扫描跳过。
   - 权限条目的空值/控制字符/非法前缀等语法错误具名拒绝；受支持路径上无法强制的非空能力声明具名拒绝，**不降级为 advisory**。
   - `trust-layer` 的 `permissions` 声明不构成安全保证（既有 `fs-mcp.*` 的 `filesystem:["read"]` 等声明仍不被该层强制，也不阻止显式 opt-in）。
4. **传输错误映射（拒绝先于副作用且可识别）**：
   - stdio：`ok=false`，`error` 以 `permission denied:` 开头；
   - HTTP `/execute` 与 `/execute_stream`：`403`，JSON `{"error":"permission denied","code":"PERMISSION_DENIED","detail":...}`；
   - gRPC `ExecuteTool` / `ExecuteToolStream`：`tonic::Code::PermissionDenied`，消息含 `permission denied:`；
   - MCP `tools/call`：JSON-RPC error `-32003`，`data.code="PERMISSION_DENIED"`；
   - 其它错误保持原传输语义。
5. **无回落**：权限拒绝/统一 runtime 失败/trust-layer 未登记都不会触发 ProcessTool 或其他执行路径；`trust-layer` 是加载前静态决策，不是失败后的 fallback。
6. **范围**：不实现完整 `network` allowlist、资源配额硬接线（Security-2）、CLI 受控命令（CLI-1，需先验收本单并由 lead 确认 commit）、Critical 共识/调用方认证（SD-05，仍 OPEN）。不改 Anaphase 默认 runtime/旧 `run_cycle`/`pipeline`/旧 period/其他仓。

## 后果与风险

- 现有沙箱工具 `calc`/`numbers`/`rate` 无权限声明，继续以纯计算在统一 JS 沙箱可用；声明任何暂不支持能力的沙箱/库工具会在加载时具名拒绝，索引保留但不可执行。这是有意的破坏性收紧。
- `targeted_scraper` 在 Security-1 阶段一律在出网前拒绝；待 Security-2 实现 `permissions.network` allowlist 后再放开受支持路径。
- `trust-layer` 仍可拥有宿主能力（进程/网络/文件），未受权限声明强制；这是选项 C 的显式代价，不是沙箱。若 Accountable 要求其受权限强制，须改走选项 A/OS 级沙箱或移除 trust-layer。
- manifest 仍自声明权限与 hash；本单建立“声明能力必须可核/拒绝”的门，不等同于恶意 manifest 认证或外部策略根。
- 既有 Critical 共识缺口、调用方认证、传输层认证与部分流式简化不在本单，SD-05 仍 OPEN。

## 验证

- `cargo test --workspace`：权限门核心单测、RuntimeLoader/PluginLoader/TargetedScraper、HTTP/gRPC/MCP 传输拒绝映射、真实主二进制 `security_permission_e2e`（stdio/http/stream/gRPC + trust-layer canary/非强制标注）。
- 证据日志与红绿故障注入记录见交付报告 `REPORT-security-1-permission-gate-2026-12-30.md` 及 `evidence/security-1/`。

## 关联

- 架构指引 `helix-security-and-cli-architecture-guide-2026-12-30.md`
- Security-1 handoff `db-agent-handoff-security-1-permission-gate-2026-12-30.md`
- ADR-0002（保持 Active，原文不改；本 ADR 补充 Security-1 权限门语义）
- SD-03 Step 0 报告 `helix-mind/docs/reviews/sd03-tentacle-permissions-baseline-and-options-2026-12-30.md`
- SD-03 仍**未全部关闭**；SD-05 仍 **OPEN**；CLI-1 待本单验收后另起。
