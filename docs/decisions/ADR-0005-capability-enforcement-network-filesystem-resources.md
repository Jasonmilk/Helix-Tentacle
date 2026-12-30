# ADR-0005：受支持路径的网络 / 文件系统 / 资源能力真实强制（Security-2）

## 状态

**Active**（2026-12-30，db-agent 提议；lead 验收通过。仅记录 Security-2 实现，不修改 ADR-0002 / ADR-0003 / ADR-0004 已签约定；不做 OS 沙箱，不改 trust-layer 边界，不实现 SD-05；SD-03 仅关闭受支持能力子集，仍**未全部关闭**，SD-05 仍 **OPEN**）

## 背景

- Security-1 / ADR-0003 已落单一权限门：受支持路径上无法真实强制的能力声明一律具名 `PermissionDenied`，不降级为 advisory；`targeted_scraper`（`NativeHttp`）因尚无 network allowlist 被整体拒绝，WASM/JS 的资源声明与 WASM 路径硬化也处于拒绝状态。
- Security-2 补齐**受支持路径**的真实强制，使“声明已强制”与物理事实一致：`NativeHttp` 只按显式 allowlist 出网；WASM 只允许显式 preopen 且无法用 `..`/绝对路径/symlink/悬空链接逃逸；WASM/JS 的 `max_memory_mb` / `max_cpu_time_ms` 在运行时真实封顶并具名失败；未闭环字段继续具名拒绝。

## 决策

1. **权限语法与裁定仍以 `tentacle-core` 为单一来源**：
   - 新增 `tentacle_core::network::NetworkPolicy`：`permissions.network` 语法与目标判定的唯一实现；`PermissionGate` 仍是唯一裁定点，`RuntimeLoader`/传输层/真实 Tool 不另写分支。
   - 能力矩阵（Security-2 后）：

| 层 / 能力面 | 允许条件 | 拒绝条件（具名前缀） |
|---|---|---|
| `NativeHttp`（`targeted_scraper`） | `permissions.network` 非空且全部条目合法；回执 `permissions_enforced=true`（boundary 标注 native-http/DNS/per-hop/proxy disabled） | 空/缺 allowlist：`network_allowlist_required`；非法条目：`invalid_permission_declaration[network]`；`filesystem`/`execute:true`/资源字段：`unsupported_permission[...]`；一律先于参数解析与出网 |
| `unified-runtime` WASM | 空权限纯计算；`filesystem` 条目绝对路径、无 `..`/控制字符、已知前缀（`read:`/`write:`/`rw:` 或 Windows 盘符）；`max_memory_mb`/`max_cpu_time_ms` 若声明必须 `>=1` 且字节换算不溢出（运行时真实封顶） | 非空 `network`：`unsupported_permission[network]`（非法条目为 `invalid_permission_declaration[network]`）；`execute:true`：`unsupported_permission[execute]`；非法 filesystem/资源：`invalid_permission_declaration[...]` |
| `unified-runtime` JS 沙箱 | 空权限纯计算；合法的正数 `max_memory_mb` / `max_cpu_time_ms`（运行时真实封顶） | 任何 `network`/`filesystem`/`execute:true`：`unsupported_permission[...]`；非法资源（0/溢出）：`invalid_permission_declaration[resources]` |
| `unified-runtime` Library | 仅空权限纯计算 | 所有非空能力（含资源）：`unsupported_permission[...]` / 非法条目 `invalid_permission_declaration[...]` |
| `trust-layer` | 显式 `--trust-layer <TOOL>` 静态 opt-in；回执 `permissions_enforced=false`，**不检查/不强制 permissions，不是沙箱** | 未登记走既有 `runtime_rejected`；`.wasm`/沙箱 JS 即便列名也不切层 |

2. **`NativeHttp` 网络强制（`tentacle-http` + `targeted_scraper`）**：
   - **allowlist 语法**：精确 DNS 名（如 `example.com`、`localhost`）、`*.suffix` 子域通配（后缀至少两段，拒绝 `*`/`*.com`）、IPv4/IPv6 字面量（可带方括号）；拒绝夹带 scheme/path/port/userinfo/空白/控制字符/非 ASCII/非法 DNS 标签的条目。
   - **目标判定**：只允许 `http`/`https`，拒绝 URL userinfo；IP 字面量必须与 allowlist 中精确 IP 条目一致；主机名 URL 必须先匹配 host 条目。
   - **DNS 与 rebinding**：自定义 `reqwest::dns::Resolve`（`PolicyResolver`）解析前复核 host allowlist，解析结果交 `NetworkPolicy::filter_resolved_ips` 过滤；普通 hostname 只允许公网全局单播地址（封禁私网/回环/链路本地/CGNAT/元数据/文档/组播/保留及 IPv6 ULA/link-local/IPv4-mapped 等），即使 allowlist 有该 IP 也不允许普通 hostname 解析触达私有地址；私有地址仅能由操作者显式 IP 字面量条目直接访问；`localhost`/`*.localhost` 显式条目额外允许且仅允许 loopback。resolver 只向 hyper 返回过滤后的 SocketAddr，连接不再做二次系统 DNS 查询。空解析结果拒绝。
   - **逐跳重定向**：自定义 redirect policy，最多 5 跳，每跳校验 scheme/host/port/无 userinfo 与策略，且只允许与上一跳**同源**（scheme+host+port 完全相同）；跨主机/跨端口/降级/非 http(s) 在发出下一跳前具名拒绝（`network_policy_redirect_denied[...]`，超限为 `redirect_limit_exceeded max_hops=5`）。
   - **代理禁用**：受控客户端构造固定 `.no_proxy()`，忽略宿主/环境 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` 等代理设置，避免绕过 allowlist。
   - **预校验与错误映射**：`TargetedScraper::execute` 先 `PermissionGate::authorize`，再按 manifest 重建带策略的 `IdentityHttpClient::with_policy`（复用凭证标签，不复用无策略客户端出网）；`scrape` 在创建 runtime/任何 `send()` 前校验全部 URL，后续 URL 非法时不触达首个 URL；错误链中的策略原因映射 `ToolError::PermissionDenied`（`permission_denied[tool=... layer=native-http]: network_policy_denied[...]`），非法 URL 语法为 `InvalidParams`；HTTP 403 映射 `PermissionDenied(http_status=403)`。
   - **不受支持的使用方式**：`IdentityHttpClient::new()`/`with_identity_labels()` 保留兼容但不是受控业务出网路径；`targeted_scraper` 是唯一受支持 `NativeHttp` 路径。

3. **WASM 文件系统硬化（`tentacle-wasm`）**：
   - 权限门先拒绝相对路径/`..`/控制字符/空路径/未知前缀；运行时 `prepare_preopen` 纵深校验，拒绝不存在、非目录、preopen 根自身为 symlink（含悬空根），`canonicalize` 宿主真实路径后作为 preopen，不依赖 cwd；guest 路径为去尾斜杠的词法绝对路径。
   - 用真实 WAT `path_open` 验证：preopen 内相对路径成功；`../outside`、guest 绝对路径（外部/内部）、preopen 内指向外部文件/目录的 symlink、悬空 symlink 均失败且不泄漏外部内容；preopen 内相对 symlink 对照可成功（宿主规范化路径处理）。
   - 非 WASM（JS/Library）`filesystem` 继续具名拒绝；WASM 仍拒绝 `network`/`execute`。

4. **WASM 资源封顶（`tentacle-wasm`）**：
   - `max_memory_mb`：`StoreLimitsBuilder::memory_size(bytes).memories(1).trap_on_grow_failure(true)` + `Store::limiter`（`ManifestResourceLimiter` 包装 `StoreLimits` 并以原子标志记录拒绝）；初始内存超限或 guest `memory.grow` 超限均映射 `WasmError::ResourceLimit("resource_limit_exceeded[resource=memory limit_mb={mb}]")` → `ToolError::ExecutionFailed`；失败后 store/实例回收，同 `WasmSandbox` 后续执行成功。
   - `max_cpu_time_ms`：与 `timeout_ms` 取更紧期限（CPU 严格小于 timeout 时由 CPU 主导），通过 wasmtime epoch deadline + 10ms epoch 递增线程中断；记录到期来源，`Trap::Interrupt` 在 CPU 来源映射 `resource_limit_exceeded[resource=cpu_time limit_ms={ms}]`，超时来源仍 `Timeout`，非 Interrupt trap 映射一般 `Execute`（不再一律误判 Timeout）；失败后可复用。
   - 语义边界：这是运行时内时钟/epoch 封顶执行时长，**不是 OS 级 CPU 记账**。

5. **JS 资源封顶（`tentacle-js`）**：
   - `max_memory_mb`：任务开始前按 `min(sandbox 默认限制, manifest 字节)` 调 QuickJS `set_memory_limit`；任务结束/下一任务恢复默认或重新设置，避免跨任务残留；QuickJS OOM（经 `ctx.catch()` 取实际错误文本识别）映射 `resource_limit_exceeded[resource=memory limit_mb={mb}]`，无 manifest 声明时保持 `JsError::MemoryLimit`；失败后同 worker 可复用。
   - `max_cpu_time_ms`：与 `timeout_ms` 取更紧 deadline，10ms 分段定时器以独立取消原因标记 timeout vs CPU；到 CPU 期限触发 QuickJS 协变中断并映射 `resource_limit_exceeded[resource=cpu_time limit_ms={ms}]`，不冒充普通 `Timeout`；无声明保留原 `Timeout` 语义；失败后 worker 可复用、无残留任务。
   - 语义边界：JS 单线程运行时内协变中断封顶执行时长（与 timeout 共用时钟），**不是 OS 级 CPU 计量**，不放宽到进程 timeout/输出上限。

6. **加载期与执行期一致、unary/stream 一致**：
   - 非法资源声明（0/溢出）与非法 filesystem 在 `RuntimeLoader` 加载期即 `NamedReject`（`PermissionDeniedTool`，`invalid_permission_declaration[...]`），不进入 runtime；合法资源声明进入 `unified-runtime`（`runtime=wasm` / `runtime=js-sandbox`）。
   - `WasmTool`/`JsTool`/`RuntimeJsTool` 保留 `PermissionDenied`，资源超限为具名 `ExecutionFailed(resource_limit_exceeded[...])`。
   - stdio、HTTP `/execute` 与 `/execute_stream`、gRPC `ExecuteTool`/`ExecuteToolStream`、MCP 均走 `execute_authorized` → 同一 `Tool::execute`；HTTP stream 非权限失败与 unary 一致返回 500 JSON `{"error": e.to_string()}`（保留具名标记，不再返回空 SSE）；`PermissionDenied` 保持 HTTP 403 `code=PERMISSION_DENIED`、gRPC `Code::PermissionDenied`、MCP `-32003`、stdio `permission denied:`。
   - trust-layer 不变：显式 opt-in 成员仍不改路径、不强制 `permissions`、日志/回执诚实标注 `permissions_enforced=false` 与 `non_sandbox=true`；`.wasm`/沙箱 JS 列名不切层。

7. **范围**：不做 OS 沙箱/进程级隔离，不改 trust-layer（`--trust-layer` / `--cli-config`）边界，不新增默认 `ProcessTool`/通用 shell，不实现 SD-05，不修改其它仓；`targeted_scraper` 之外的 NativeHttp 工具/全部网络能力与任意 OS 文件访问仍不在受支持范围。

## 后果与风险

- 现有对 `targeted_scraper` 的旧行为改变：无/空/非法 allowlist 从“一律拒绝”细化为具名 `network_allowlist_required` / `invalid_permission_declaration[network]`，合法非空 allowlist 才真正出网；其它工具/层仍拒绝未强制能力。
- 公网 DNS 仍是信任起点（未做 DoH/DNSSEC）；普通 hostname 解析结果被限制为公网单播，allowlist 内公网主机合法控制者变更 DNS 仍受此限；私有地址仅显式 IP 字面量条目可达。
- 本单只用本地回环/合成数据验证，未做真实外网端到端；`localhost`/rebind 的正向与拒绝由本地 TCP + core 分类单测覆盖。
- WASM/JS 资源上限是在进程内运行时强制：WASM 用 wasmtime StoreLimits + epoch deadline，JS 用 QuickJS 堆限制 + 协变中断；不提供 OS 级内存/CPU 隔离，JS/WASM 运行时自身的宿主进程资源不由本单接管；trust-layer 不受 `permissions` 强制，仍具宿主能力。
- `max_cpu_time_ms`/JS CPU 是与 timeout 共用时钟的运行时内封顶，不是精确 CPU 时间会计；具名错误已区分 `cpu_time` 与 `timeout`，不得宣称 OS 级 CPU 配额。
- 既有 Critical 共识/调用方认证（SD-05）与 SD-03 未覆盖部分仍 OPEN；本单不改变信任层“非沙箱、可选 opt-in”的代价。

## 验证

- `cargo test --workspace`：222 passed / 0 failed（基线 199 + 新增 23；退出码 0）。
- `cargo test -p tentacle-tools --features scraper`：32 passed / 0 failed（含 `targeted_scraper` 14 项：未声明/未允许/预校验/403/跨源 redirect/同源 redirect/显式 IP 成功）。
- 真实主二进制 E2E：`cargo test -p tentacle --test security2_capability_e2e`（3 项：stdio 资源超限/恢复/加载期拒绝、HTTP unary+stream 具名一致与恢复、trust-layer 边界回归）；既有 `security_permission_e2e` 4 项回归通过。
- 故障注入 F1–F7（F5 分内存 limiter/preopen 根 symlink，F7 分 JS 内存/CPU）：逐项备份+sha256、注入后对应测试红、恢复后 sha 一致、复跑绿；日志见本地 `evidence/security-2/fault-injection-summary.txt` 与 `fault-injection-*.log`。
- 红队自查 18 项（未声明出网、host/IP/userinfo、跨源 redirect、DNS rebinding/localhost、环境代理、WASM preopen/path_open 逃逸、非 WASM fs、内存/CPU 超限、非法 0 声明、stream 一致性、trust-layer 边界）与未验证边界见 `evidence/security-2/red-team-self-review.md`；证据日志同目录 `00`–`05h`（不随仓提交）。
- `git diff --check` 通过；新增文件 `network.rs` / `security2_capability_e2e.rs` rustfmt clean；既有修改文件存在基线既有的 rustfmt 风格漂移，未顺手全仓格式化。

## 关联

- Security-2 handoff：`db-agent-handoff-security-2-capability-enforcement-2026-12-30.md`
- 架构指引：`helix-security-and-cli-architecture-guide-2026-12-30.md`
- 工程哲学：`JW-Zen 工程哲学-v4.md`
- ADR-0002（统一 runtime 与显式信任层，Active，原文不改）
- ADR-0003（权限门默认拒绝与 trust-layer 边界，Active，原文不改；本 ADR 扩展其受支持能力子集）
- ADR-0004（受控 CLI trust-layer 边界，Active，原文不改）
- SD-03 仍**未全部关闭**；SD-05 仍 **OPEN**。
