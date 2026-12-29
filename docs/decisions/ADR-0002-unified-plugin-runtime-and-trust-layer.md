# ADR-0002：主二进制统一插件 runtime/loader 与显式信任层

## 状态

**Active**（2026-12-30，db-agent 提议；lead 验收通过。仍不实现 SD-03/SD-05；权限声明/共识/调用方认证未强制）

## 问题

- 主二进制 `tentacle` 此前不依赖 `tentacle-tools` / `tentacle-wasm` / `tentacle-js`，扫描 manifest 后对每个执行体无条件实例化临时 `ProcessTool`（`.js` 直接调 `node`，其他直接执行外部程序）。
- 受支持的 `PluginLoader` / `WasmTool` / `JsTool` 只在库/测试路径可达；主二进制存在绕过 runtime/loader 的旁路，且 `ProcessTool` 不读取权限声明。
- 旧 fixtures 中 `calc.js` 依赖 `python3`，`weather.js`/`web_search.js` 依赖 `curl`，`fs-mcp.*` 经 `node` + MCP 桥执行，与 manifest 声明的 `execute:false`/只读文件系统不一致；这是现状，不是本 ADR 要补完的 SD-03 策略。
- 若保留“新 loader 失败/不支持→回落 ProcessTool”的隐式路径，统一执行与安全边界都会失效。

## 决策

1. **主二进制唯一受支持的加载路径**：`tentacle` 依赖 `tentacle-tools`（`runtime` feature）、`tentacle-wasm`、`tentacle-js`；启动时由 `tentacle_tools::RuntimeLoader` 一次扫描目录、校验完整性并注册工具。stdio / http / grpc 三种传输共享同一个 `ToolRegistry` 与 `Tool` trait 执行路径。
2. **统一 runtime 路由**：
   - `.wasm` → `WasmTool` + `WasmSandbox`（统一 runtime `wasm`）。
   - 沙箱方言 `.js`（不含 Node/CommonJS 主机 API 标记，如 `require(`、`process.argv`、`process.env`、`child_process`、`execFileSync`、`module.exports` 等）→ `RuntimeJsTool` + `JsSandbox`（统一 runtime `js-sandbox`）。请求参数注入 QuickJS 全局 `__tentacle_params__`，脚本返回 JSON 字符串作为 `ToolOutput.data`。
3. **禁止静默回落**：统一 runtime 不可用（沙箱未初始化）、读取/完整性校验失败或执行失败时，返回具名错误并失败结束（`runtime_unavailable` / `runtime_load_failed` / `runtime_js_sandbox` / `runtime_wasm` 等），**绝不**在失败后调用旧外部进程路径。
4. **显式信任层（opt-in only）**：
   - 仅静态分类为 legacy 的外部执行体（legacy Node/CommonJS `.js` 或非 `.wasm`/沙箱 `.js` 的外部可执行体）可进入信任层。
   - 只有操作者通过新 CLI 参数 `--trust-layer <TOOL>`（可重复，默认为空）显式登记的成员，才在加载阶段注册 `TrustedProcessTool`（原 ProcessTool 的唯一安放点）；未登记则注册 `RejectedTool`，执行返回 `runtime_rejected[tool=...]` 具名错误，manifest 仍保留在发现/索引中。
   - 信任层在加载决策前静态确定，不是 loader 失败后的 fallback；`.wasm`/沙箱方言 `.js` 即便列名也不会切到信任层。
   - 信任层不做沙箱、权限声明强制或网络/文件系统隔离，只把旧外部进程变成显式、具名、可审计的路径（启动日志 `runtime-loader ... route=trust-layer`、`trust-layer 成员 ... reason=...`；执行日志 `[trust-layer] execute ...`）。
5. **可验证日志**：启动日志区分 `route=unified-runtime runtime=wasm|js-sandbox`、`route=trust-layer`、`route=named-reject`；执行日志用 `[runtime]`、`[trust-layer]`、`[runtime-reject]` 标签区分。
6. **fixtures 处置**：
   - `calc` / `numbers` / `rate` 迁移为沙箱方言 `.js`（更新 manifest SHA-256）；`calc` 在沙箱内实现纯 JS 递归下降算术（整型表达式用 BigInt，支持 `^`/`**`，无 `python3` 依赖）。
   - `weather` / `web_search` / `fs-mcp.*` 保持 legacy Node 脚本，manifest 仍被发现和索引；默认 **具名拒绝**（`legacy_node_script`），可被操作者显式 `--trust-layer <name>` 才走信任层。
   - 不静默删除工具、不改工具名。
7. **契约/范围**：仅新增 CLI 参数 `--trust-layer`（附加式）与启动/执行日志标签；不改变 stdio/http/grpc proto/HTTP 契约、manifest schema、默认监听地址/CORS/认证。不实现 SD-03 权限声明强制/默认拒绝策略，不实现 SD-05 Critical 共识或 Tuck 调用方认证。

## 后果与风险

- 既有默认行为变化：未显式 `--trust-layer` 时，`weather`/`web_search`/`fs-mcp.*` 调用从“可执行外部进程”变为“具名拒绝”。这是本 ADR 的核心意图（禁止无解释旁路）；调用方会收到可读错误与提示的 opt-in 参数。
- 信任层成员以明文名单出现在进程参数，并在启动/执行日志记录理由；不构成安全沙箱，操作者需清楚其旧外部进程能力与 SD-03/SD-05 仍 OPEN。
- `calc` 从调用 `python3` 改为沙箱 JS：运算结果对常规算术（含大整数幂、`^`/`**`、浮点、括号）保持一致；具体解析器实现由 fixtures/manifest 哈希绑定。
- 编译成本：主二进制现在静态链接 wasmtime/rquickjs（由 `tentacle-tools` runtime feature 引入）；这是统一受支持 runtime 的必然依赖。
- 回滚：若统一 runtime 引入不可接受回归，可回退本提交；但不得恢复“loader 失败后静默回落 ProcessTool”的做法。

## 验证

- `crates/tentacle-tools/src/runtime_loader.rs` 单元测试：沙箱 JS 统一路径/参数注入、legacy 默认具名拒绝与显式信任层、JS/WASM 沙箱不可用具名拒绝（不回落）、分类器。
- `crates/tentacle/tests/runtime_e2e.rs` 真实主二进制：stdio/http/grpc 执行 `calc` 走统一 JS 沙箱并得正确结果、manifest 索引保留旧工具、legacy 默认拒绝且无进程调用（canary 不生成）、`--trust-layer` 才执行且日志区分、统一 JS 执行失败无 ProcessTool 回退探针。
- `cargo test --workspace` 与原始证据日志见交付报告。

## 关联

- Foundation 第 3 单 handoff（2026-12-30）
- SD-03 Step 0 只读取证/lead 复核（`helix-mind/docs/reviews/sd03-*`）
- SD-03（权限声明强制/默认拒绝策略）与 SD-05（Critical 共识/调用方认证）仍 **OPEN**；本 ADR 不改变其状态。
