# 架构卷（spec/architecture.md）
> **来源**：Tentacle 工程白皮书 v3.4 第二部分提炼
> **性质**：Tentacle 的物理架构——crates 结构、架构法则与关键机制

## 一、多 Crate 解耦，极小化核心（T01）

```
crates/
├── tentacle-core          # Tool trait, Manifest, ToolRegistry, 安全等级, 脱敏管道, ConsensusHook trait
├── tentacle-http          # HTTP 客户端：TLS 指纹模拟、反检测、X-Identity-Label 出网头
├── tentacle-tools         # 内置工具集：定向爬取（渐进觅食+布隆）、文件操作、文本提取等
├── tentacle-transport-http # HTTP 传输层（axum）：RESTful + SSE
├── tentacle-transport-mcp  # MCP 传输层（rmcp）：stdio/HTTP/SSE
├── tentacle-transport-grpc # gRPC 传输层（tonic）：供 Anaphase 等
├── tentacle-wasm          # WASM 插件运行时（wasmtime），可选 feature
├── tentacle-js            # JS 协程沙箱（QuickJS + worker 池），可选 feature
└── tentacle               # 二进制入口，按需组装
```

**核心原则**：`tentacle-core` 纯逻辑层，无网络依赖，<500KB。网络具体实现经 Rust Trait 依赖注入，Core 不硬编码。

## 二、架构法则（T01-T07）

| # | 法则 | 核心 |
|---|---|---|
| T01 | 多 Crate 解耦 | 极小化核心，依赖注入 |
| T02 | 声明与执行分离 | Manifest（声明）+ wasm/js（执行体），SHA-256 绑定 |
| T03 | 按需加载，执行即焚 | 懒加载 → 执行 → 立即卸载 |
| T04 | 乐高式组装 | Atom / Chain（DAG）/ Template |
| T05 | 凭证标签流转 | `identity_labels` 出网，Tuck 边缘注入 |
| T06 | 协程沙箱安全 | worker 池 + QuickJS 协程协作终止 |
| T07 | 自适应觅食 + 已见熵 | 信息增益 + 布隆碰撞 → 增益 0 |

## 三、核心机制

### 3.1 声明与执行分离（T02）
```
plugins/
├── targeted_scraper.manifest.json    # 静态声明（说明书+权限+SHA-256）
└── targeted_scraper.wasm             # 执行体（仅被调用时加载）
```
注册时校验 SHA-256，不一致拒绝注册 + 告警。

### 3.2 按需加载，执行即焚（T03）
1. 执行请求 → 索引匹配 → 校验 Manifest → 懒加载运行时
2. 执行 → 返回 `ToolOutput` / 流式 `Stream<Item=OutputChunk>`
3. 返回后立即卸载运行时，释放所有资源

### 3.2.1 主二进制统一执行 runtime/loader（2026-12-30）
- `crates/tentacle/src/main.rs` 启动时调用 `tentacle_tools::RuntimeLoader`，一次扫描/校验/注册；stdio、HTTP、gRPC 共享同一个 `ToolRegistry` 与 `Tool` trait 执行路径。
- 路由：`.wasm` → `WasmTool`/`WasmSandbox`（`route=unified-runtime runtime=wasm`）；沙箱方言 `.js` → `RuntimeJsTool`/`JsSandbox`（`route=unified-runtime runtime=js-sandbox`，参数注入 `__tentacle_params__`）；legacy Node/外部执行体默认注册 `RejectedTool`（`route=named-reject`，错误 `runtime_rejected`），仅显式 `--trust-layer <TOOL>` 才注册 `TrustedProcessTool`（`route=trust-layer`，审计日志可查）。信任层不是 loader 失败后的 fallback。
- 统一 runtime 不可用/加载失败/执行失败返回具名错误，不回落 ProcessTool/外部进程。
- **Security-1 单一权限门（2026-12-30）**：`tentacle_core::permission::PermissionGate` 是唯一权限决策点；加载期（`RuntimeLoader`/`PluginLoader`）与执行前（stdio、HTTP `/execute` 与 `/execute_stream`、gRPC `ExecuteTool` 与 `ExecuteToolStream`、MCP `tools/call`、内置工具及 WASM/JS 沙箱库入口）统一先过门。无强制点的非空能力声明与非法/空名 manifest 具名 `PermissionDenied`/跳过；拒绝的工具以 `PermissionDeniedTool` 保留索引但不可执行，无副作用。传输层统一映射：HTTP 403（含流式）、gRPC `PermissionDenied`（含流式）、MCP `-32003`、stdio `permission denied:`。
- **E0 元数据 IP 字面量收紧（ADR-0006 Active，2026-12-30）**：`NetworkPolicy::from_entries` 拒绝 `169.254.0.0/16`、`fe80::/10`、`100.100.100.200`、`168.63.129.16`、`fd00:ec2::254`（IPv4-mapped 先归一）并报 `ip_literal_forbidden`；`check_url_parts`/`filter_resolved_ips` 的 IP 字面量分支用同一 `is_link_local_or_metadata_ip` 谓词兜底；其余私网/loopback/ULA 显式 IP 规则不变。
- **Security-2 受支持能力真实强制（2026-12-30，ADR-0005 Active）**：`NetworkPolicy` 在 `tentacle-core` 作为 `permissions.network` 语法/判定单一来源；`targeted_scraper`（NativeHttp）要求非空合法 allowlist，执行前重建带策略的受控 `IdentityHttpClient::with_policy`（`.no_proxy()` 禁用环境代理；自定义 DNS resolver 解析前复核并按策略过滤，普通 hostname 仅公网单播、`localhost`/`*.localhost` 仅 loopback、私有地址仅显式 IP 字面量；自定义 redirect 最多 5 跳且逐跳校验仅同源；所有 URL 在任何 send 前预校验；错误具名 `PermissionDenied`）。WASM `prepare_preopen` canonicalize 并拒绝不存在/非目录/symlink 根，guest `path_open` `..`/绝对路径/symlink/悬空逃逸被阻断；非 WASM `filesystem` 仍拒绝。WASM 资源上限用 `StoreLimitsBuilder::memory_size/memories(1).trap_on_grow_failure(true)` + `Store::limiter`，CPU 用 epoch deadline 取 `min(timeout_ms, max_cpu_time_ms)` 并记录来源具名区分 `cpu_time`/`Timeout`；JS worker 任务级设置 `set_memory_limit(min(sandbox 默认, manifest 字节))` 并恢复，CPU 用 10ms 分段定时器 + 协变中断区分 `cpu_time`/`Timeout`；超限均具名 `resource_limit_exceeded[...]`（`ExecutionFailed`）且失败后可复用；0/溢出声明加载期 named-reject。HTTP unary 与 `/execute_stream` 共用 `execute_authorized`，非权限失败均返回 500 JSON 保留具名文本。**不做 OS 沙箱，不改 trust-layer 边界。**
- **trust-layer 边界**：显式 `--trust-layer` 成员不检查/不强制 `permissions`（回执 `permissions_enforced=false`，日志含 `non_sandbox=true`），不是沙箱也不是 fallback；`.wasm`/沙箱 JS 即便列名也不切层。
- **受控 CLI（CLI-1，2026-12-30，ADR-0004 Active）**：仅 `--cli-config <PATH>` 显式启用；主二进制在 loader 完成后构造并注册 `ControlledCliTool`（`route=trust-layer`、`execution_surface=TrustLayer`、`permissions_enforced=false`、`non_sandbox=true`）；未传 flag 时完全不构造/注册，不读环境变量/manifest/请求，也不因 loader 失败回落。配置解析/校验/注册失败（含同名冲突）`error!` + `exit(1)`，不启动传输。静态 commands allowlist（program 绝对路径可执行并拒绝 shell/代理 basename；argv 只接受整 token 占位符、绝不经过 shell）、请求仅 `command`+`args`（未知字段/非法 argv/越界 `path_params` 在 spawn 前具名拒绝）、cwd 固定 `workspace_root`、`env_clear`+`env_allowlist`、stdin null、超时 kill 与 stdout+stderr 合计上限、结构化 `ToolOutput`、每调用一行 stderr JSON 审计（敏感参数名脱敏、不记录 env 值）。复用 Security-1 `PermissionGate`；不是沙箱、不强制 manifest permissions、不替代 SD-03；其执行同样受 SD-05 freeze 与 Critical 批准门约束（ADR-0007）。
- **SD-05 Critical 批准、调用方认证与停止态（ADR-0007 Active，2026-12-30）**：`tentacle-core::{approval,security,caller_auth,operator_bridge}` 提供单一安全运行时，所有执行路径统一顺序 `freeze → 权限门 → Critical 批准门 → 执行`；主二进制新增 `--security-state-dir`、`--critical-policy`、`--caller-keys`、`--approval-ttl-ms`（默认 120000）、`--approval-max-pending`（默认 32）、`--approval-max-per-caller`（默认 4），`--consensus` 任值启动期 `exit(1)`，生产 `NoopConsensus` 自动同意已移除。Critical = manifest Critical ∪ 操作者静态策略五类（不可降级）；批准为 0700/0600 目录下持久 AllowedOnce 账本（句柄仅存 SHA-256、绑定 tool+caller+规范化参数动作指纹+expiry、单次消费持久化成功后执行、重启将旧 Pending/Approved 置 InvalidatedRestart、队列/TTL/单 caller 上限、状态损坏 fail-closed）；请求线程不挂起等待。唯一批准根是本机真实 TTY 的独立 `tentacle-operator --security-state-dir <DIR>` 经 0600 本机 Unix socket 执行 approve/deny/freeze/unfreeze/status；无网络批准 API（`POST /v1/freeze` 404）。freeze 跨重启持久、撤销待批/已批并阻断所有新执行（含 trust-layer/受控 CLI、带有效句柄），不强杀已运行工具。HTTP/gRPC 认证用 `--caller-keys` 每调用方密钥表（`<key_id>.<secret>`，服务只存 SHA-256、常数时间比较、scope `execute`/`manifest:read`、revoked/not_after、空表 fail-closed 503/Unavailable `GATE_AUTH_UNAVAILABLE`）；HTTP 401/403/428、gRPC FailedPrecondition/PermissionDenied/Unavailable、MCP `-32004..-32008`、stdio JSON code 统一映射。**边界**：首版人证是本地 OS 操作者控制台（同账户恶意自动化/物理入侵不在威胁模型；`tty`/`pid` 自报）；stdio/MCP-stdio 是本机父进程信任边界；无网络 MCP；trust-layer 仍不强制 `permissions`；不含 Anaphase/Tuck 客户端密钥适配与 CAP/MCP 回调共识；仍非 OS 沙箱。
- 详见 `docs/decisions/ADR-0002-unified-plugin-runtime-and-trust-layer.md`、`docs/decisions/ADR-0003-permission-gate-default-deny-and-trust-layer-boundary.md`、`docs/decisions/ADR-0004-controlled-cli-trust-layer-boundary.md`、`docs/decisions/ADR-0005-capability-enforcement-network-filesystem-resources.md`、`docs/decisions/ADR-0006-deny-link-local-and-metadata-ip-literals.md` 与 `docs/decisions/ADR-0007-critical-approval-caller-auth-and-freeze.md`；SD-03 已按选项 C 签收 FIXED（受支持路径；trust-layer/CLI 例外；无 OS 沙箱；未支持能力继续具名拒绝）；SD-05 首版已交付（ADR-0007 Active，保留上述边界）；CLI-1 仅交付 trust-layer 受控 CLI（已验收，ADR-0004 Active）。

### 3.3 渐进式觅食评估器（T07）
```rust
pub struct ForagingEvaluator {
    target_tokens: HashSet<String>,
    seen_entropy: HashMap<String, u32>,        // 本次会话已见
    seen_entropy_bloom: Option<BloomFilter>,   // 全局已见熵（Callosum 导出，P2-T2 已实现，可选 bloom feature）
    threshold_delta: f64,
    pages_fetched: u32,
    max_pages_per_session: u32,
    zero_gain_streak: u32,                      // 连续零增益次数
    max_zero_gain_streak: u32,                  // 连续零增益上限（默认 3）
}
```
- 布隆碰撞 → 增益 0（全局记忆已覆盖，T2 实现）
- novel_target_tokens / total_target_tokens < threshold → `ForageDecision::Stop(LowInformationGain)`
- 连续零增益达到上限 → `ForageDecision::Stop(ZeroGainStreak)`（防止在低质量页面上浪费资源）
- 超过最大页面数 → `ForageDecision::Stop(MaxPagesReached)`
- 终止不视为错误 → 200 OK + `stop_reason` 元数据 / SSE 正常关闭
- **分词策略**：英文按非字母数字分割（长度≥2，转小写）；中文用字符级 2-Gram 滑窗（CJK 统一表意文字/平假名/片假名/韩文），不引入重型字典，保持零依赖下的足够鲁棒性

### 3.4 协程沙箱（T06）
- WASM：wasmtime + `epoch_deadline`（**P2-T3 已实现**，纯 WASM 零外部访问）
  - **P3-T1 WASI 细化已实现**：stdout 捕获到内存（MemoryOutputPipe）+ 文件系统权限按 Manifest permissions.filesystem 配置
  - stdout：MemoryOutputPipe（可 clone，执行后 contents() 获取），不泄露到宿主终端
  - 文件系统：preopened_dir 按 Manifest permissions.filesystem 配置，支持 "read:/path"、"write:/path"、"rw:/path" 格式
  - 未声明的目录无法访问，越权即拒绝；预打开不存在的目录返回 PreopenDir 错误
  - epoch 递增线程（10ms/次）+ `set_epoch_deadline` → 超时强制终止
  - `WasmSandbox` 可复用：一个实例执行多个模块，独立 Store 内存隔离
  - **权限边界（Security-1 + Security-2）**：执行前经 `PermissionGate` 能力裁定；空权限纯计算、合法 `filesystem` preopen（Security-2 运行时 canonicalize/preopen 根校验）与合法正数 `max_memory_mb`/`max_cpu_time_ms` 允许并由运行时真实封顶（StoreLimits + epoch deadline，具名失败且可复用）；`network`/`execute:true` 与非法条目继续具名拒绝；路径逃逸（`..`/绝对路径/symlink/悬空）被阻断。
- JS：QuickJS 沙箱（**P3-T2 worker 池已实现**，rquickjs + 固定 worker 池 + 可复用 Runtime/Context + 协变中断）
  - 固定 worker 池：默认大小 = 物理核数（available_parallelism），可配置（with_workers）
  - 可复用 Runtime/Context：每个 worker 线程持有 1 个 Runtime + 1 个 Context，不每次创建
  - round-robin 任务分配：多 worker 并行利用多核，每个 worker 串行执行（JS 单线程模型）
  - 协变中断：每个任务独立 AtomicBool 取消信号，任务开始时更新中断处理器
  - 内存限制：set_memory_limit（默认 50MB）
  - 危险 API 移除：rquickjs 默认无 require/import/文件/网络
  - **权限边界（Security-1 + Security-2）**：执行前经 `PermissionGate` 能力裁定；空权限纯计算与合法正数 `max_memory_mb`/`max_cpu_time_ms` 允许并由 worker 任务级堆限制 + 协变中断真实封顶（具名失败、区分 CPU/timeout、worker 可复用）；`network`/`filesystem`/`execute:true` 与非法条目继续具名拒绝。
  - 超时优化：分段 sleep（10ms）+ done 标志，任务完成后定时器线程快速退出（不阻塞 worker）
  - 兜底超时：recv_timeout(timeout_ms + 1s)，防止 worker 卡死

## 四、降级策略

| 场景 | 行为 |
|---|---|
| 插件目录不可用 | 索引为空，仅内置工具 |
| WASM/JS 沙箱未初始化或加载失败 | 该工具注册为 `RejectedTool` 具名拒绝（`runtime_unavailable`/`runtime_load_failed`），不回落外部进程 |
| 旧 Node/外部执行体未列入 `--trust-layer` | `runtime_rejected` 具名拒绝，manifest 仍可发现/索引 |
| 传输层端口冲突 | 仅该传输层不可用 |
| 权限声明/非法/空名 manifest（Security-1 已接入） | 受支持路径具名 `PermissionDenied`/扫描跳过，拒绝先于副作用；HTTP 403（含流式）/gRPC PermissionDenied（含流式）/MCP -32003/stdio `permission denied:`；trust-layer 显式 opt-in 例外：不强制 `permissions`、非沙箱 |
| `--cli-config` 配置非法/注册冲突（CLI-1） | 启动期 `error!` + `exit(1)`，不启动传输服务、不回落/不自动启用；未传 flag 时 CLI 不存在（默认关闭） |
| `--security-state-dir`/`--critical-policy`/`--caller-keys` 配置非法或加载失败（SD-05） | 启动期 `error!` + `exit(1)`，不启动服务；不回落匿名/空策略；安全状态文件损坏/不可读 fail-closed；operator 非 TTY `exit(2)`；`--consensus` 任值 `exit(1)` |
| 受控 CLI 请求越界/未登记/超时/输出超限（CLI-1） | spawn 前具名 `PermissionDenied`（HTTP 403/gRPC PermissionDenied/MCP -32003/stdio permission denied）；运行期 `ExecutionFailed` 具名 `cli_timeout`/`cli_output_limit_exceeded`/`cli_spawn_failed`；不回落 |
| 权限声明（未覆盖部分：非 NativeHttp 的 network、非 WASM filesystem、未支持字段、OS 级隔离） | **SD-03 FIXED（2026-12-30 Accountable 签收；受支持路径；trust-layer/CLI 排除，不宣称 OS 沙箱）**；Security-2（ADR-0005 Active）已强制 `targeted_scraper` allowlist、WASM preopen 硬化与 WASM/JS 资源上限；其余仍具名拒绝；`NetworkPolicy` 错误/资源超限经统一错误文本传播（HTTP unary/stream 500 JSON 保留具名） |
| Critical 批准 / 调用方认证 / 停止态（SD-05，ADR-0007 Active） | 统一顺序 freeze → 权限门 → 批准门 → 执行；Critical 待批 428/`APPROVAL_PENDING`（HTTP）、`FailedPrecondition`（gRPC）、`-32004`（MCP）、stdio JSON code；拒绝/停止 403/`PermissionDenied`/`-32005`/`-32006`；不可用 503/`Unavailable`/`-32007`/`-32008`；空密钥表 503/`Unavailable` `GATE_AUTH_UNAVAILABLE`；缺认证 401/`Unauthenticated`；scope 不足 403/`PermissionDenied`。旧 `NoopConsensus`/`--consensus` 已移除；边界：本地操作者 TTY 控制台，同账户恶意自动化/物理入侵不在威胁模型，不强杀已运行工具，stdio/MCP-stdio 本机父进程信任，无网络 MCP，无 Anaphase/Tuck 客户端适配 |
| Manifest 校验失败 | 拒绝该工具，不影响已注册 |

---

*《架构卷》完。*
