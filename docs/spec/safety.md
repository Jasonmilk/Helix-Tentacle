# 安全卷（spec/safety.md）
> **来源**：Tentacle 工程白皮书 v3.4 第六部分提炼
> **性质**：Tentacle 的安全设计——内建、可配置、对所有传输层生效

> **当前实现状态（2026-12-30 · Security-1 权限门 + Security-2 能力强制 [ADR-0005 Active] + SD-05 Critical 批准/调用方认证/停止态 [ADR-0007 Active]）**
>
> - 主二进制已统一走 `tentacle-tools::RuntimeLoader`：`.wasm` → `WasmTool` + `WasmSandbox`；沙箱方言 `.js` → `RuntimeJsTool` + `JsSandbox`（参数 `__tentacle_params__`，返回 JSON）；stdio/http/grpc 共用同一 registry。
> - 旧 Node/CommonJS 或外部可执行体：默认注册 `RejectedTool`，执行返回具名 `runtime_rejected` 错误（仍保留 manifest 发现/索引）；只有操作者显式 `--trust-layer <TOOL>` 登记才注册 `TrustedProcessTool`（启动/执行日志含 `route=trust-layer` / `[trust-layer]`、`permission_enforced=false`、`non_sandbox=true`；理由为 operator opt-in）。信任层不是 loader 失败后的 fallback，也不是沙箱，且**不检查/不强制 `permissions`**。
> - **单一权限门（Security-1）**：`tentacle-core::permission::PermissionGate` 是唯一权限语义实现；stdio、HTTP（`/execute` + `/execute_stream`）、gRPC（`ExecuteTool` + `ExecuteToolStream`）、MCP `tools/call`、`RuntimeLoader`、`PluginLoader`、内置工具与 WASM/JS 沙箱库入口均在副作用前调用。受支持路径上无强制点的非空能力声明一律在副作用前具名 `PermissionDenied`；空名/空 executable/非法权限声明拒绝。`PermissionDenied` 经传输层映射为可识别错误：HTTP 403 `code=PERMISSION_DENIED`（含流式）、gRPC `Code::PermissionDenied`（含流式）、MCP JSON-RPC `-32003`（`data.code=PERMISSION_DENIED`）、stdio `permission denied:`。
> - **E0 元数据 IP 字面量无条件拒绝（ADR-0006 Active，2026-12-30）**：`169.254.0.0/16`、`fe80::/10`、`100.100.100.200`、`168.63.129.16`、`fd00:ec2::254` 不能写入 `permissions.network`（编译期 `ip_literal_forbidden`），且 `check_url_parts`/`filter_resolved_ips` 的 IP 字面量分支在匹配 allowlist 前再次拒绝；loopback/RFC1918/其它 ULA 显式 IP 仍按 Security-2 规则允许。
> - **受支持能力真实强制（Security-2，ADR-0005 Active）**：`NativeHttp`（`targeted_scraper`）要求非空合法 `permissions.network` allowlist（精确 DNS 名、至少两段后缀的 `*.suffix`、IPv4/IPv6 字面量；拒绝 `*`/scheme/path/port/userinfo/非 ASCII/非法标签），所有 URL 在任何 send 前预校验，禁用环境/宿主代理，解析前复核 allowlist 并过滤 DNS 结果（普通 hostname 仅公网全局单播；`localhost`/`*.localhost` 显式条目仅 loopback；私有地址只能由显式 IP 字面量条目直连，阻断 DNS rebinding），最多 5 跳同源重定向且逐跳校验；策略错误具名 `PermissionDenied`（`network_allowlist_required`/`invalid_permission_declaration[network]`/`network_policy_denied[...]`），HTTP 403 映射 `http_status=403`；NativeHttp 的 `filesystem`/`execute`/资源仍拒绝。WASM preopen 条目校验绝对路径/无 `..`/无控制字符，运行时 canonicalize 并拒绝不存在/非目录/symlink 根，guest `path_open` 的 `..`/绝对路径/symlink/悬空链接逃逸被阻断；非 WASM `filesystem` 仍拒绝。WASM/JS 的 `max_memory_mb`/`max_cpu_time_ms` 已由运行时真实封顶（WASM StoreLimits + epoch deadline；QuickJS 任务级堆限制 + 协变中断并区分 CPU/timeout），超限具名 `ExecutionFailed(resource_limit_exceeded[resource=memory limit_mb=...]` 或 `[resource=cpu_time limit_ms=...]`）且失败后可继续执行；0/溢出等非法声明在加载期 named-reject；Library/未支持字段继续拒绝。HTTP unary 与 `/execute_stream` 非权限失败一致返回 500 JSON 且保留具名错误正文。这是运行时内封顶，不是 OS 沙箱/OS 级 CPU 记账。
> - **受控 CLI（CLI-1，2026-12-30，ADR-0004 Active）**：仅显式 `--cli-config <PATH>` 启用的 `trust-layer` `ControlledCliTool`（`route=trust-layer`、`permissions_enforced=false`、`non_sandbox=true`）；默认不构造/不注册/不可发现，不读环境变量/manifest/请求/loader 回落，配置/注册失败启动期 `exit(1)`。它只提供静态 allowlist（program 绝对路径可执行 + 拒绝 shell/代理 basename；argv 整 token 占位符、无 shell）、结构化请求（拒绝 `cwd`/`env`/`shell` 等未知字段与非法 argv）、固定工作区 cwd 与 `path_params` 逃逸/符号链接拒绝、`env_clear` + `env_allowlist`、超时与 stdout+stderr 合计上限、结构化输出和每调用一行 stderr JSON 审计（敏感参数名脱敏、不记录 env 值）。**不是沙箱，不强制 manifest permissions，也不关闭 SD-03；SD-05 的 freeze 与 Critical 批准门仍覆盖它（ADR-0007）**。
> - 统一 runtime 不可用/加载失败/执行失败/权限拒绝一律具名失败结束，**不会**回落到 ProcessTool/外部进程；权限拒绝的 sandbox/JS 以 `PermissionDeniedTool` 保留索引但不可执行。
> - **SD-03 已按选项 C 签收 FIXED（2026-12-30，受支持路径；不宣称 OS 沙箱）；SD-05 首版已交付（ADR-0007 Active）**：Security-1 完成单一权限门/默认拒绝/传输一致性/trust-layer 边界；Security-2（ADR-0005 Active）完成受支持路径的 network allowlist、WASM 路径硬化与 WASM/JS 资源上限强制子集，SD-03 已由 Accountable 于 2026-12-30 按选项 C 签收为 FIXED（受支持路径；trust-layer/CLI 为例外；仍非 OS 沙箱、非受支持能力继续拒绝）。SD-05 由 ADR-0007 关闭首版缺口：统一门顺序 freeze → 权限门 → Critical 批准门 → 执行、本机操作者 TTY 带外批准（`tentacle-operator`，真实 TTY 必需）、持久 AllowedOnce 审批账本与单次消费、持久 freeze（跨重启、撤销待批/已批、不强杀已运行工具）、HTTP/gRPC 每调用方密钥表（空表 fail-closed）与明确错误映射。诚实边界：首版人证是本地 OS 操作者控制台（同账户本机恶意自动化/物理入侵不在威胁模型；operator socket 0600 同主机、`tty`/`pid` 为本地进程自报）；stdio/MCP-stdio 是本机父进程信任边界，无网络 MCP；trust-layer 仍不强制 `permissions`；不含 Anaphase/Tuck 客户端密钥适配与 CAP/MCP 回调共识。CLI-1（ADR-0004 Active）只交付 trust-layer 受控 CLI。下文“安全策略引擎/宿主代签/旧动态共识回调”等其余能力仍属设计目标；`fs-mcp.*` 声明的 `execute:false`/只读文件系统在信任层不被强制。
> - 详见 `docs/decisions/ADR-0002-unified-plugin-runtime-and-trust-layer.md`、`docs/decisions/ADR-0003-permission-gate-default-deny-and-trust-layer-boundary.md`、`docs/decisions/ADR-0004-controlled-cli-trust-layer-boundary.md`、`docs/decisions/ADR-0005-capability-enforcement-network-filesystem-resources.md`、`docs/decisions/ADR-0006-deny-link-local-and-metadata-ip-literals.md`、`docs/decisions/ADR-0007-critical-approval-caller-auth-and-freeze.md`。

## 一、安全层总览

安全内建，不依赖任何外部系统，任何调用者均可受益。

| 层 | 机制 | 强度 |
|---|---|---|
| 完整性校验 | Manifest SHA-256 ↔ 执行体哈希 | 声明与执行密码学绑定 |
| 权限声明 | Manifest `permissions` + 单一权限门默认拒绝（Security-1 裁定；Security-2 在受支持路径强制 network allowlist / WASM preopen / WASM·JS 内存·CPU 上限，未闭环字段继续具名拒绝） | 工具级 |
| 运行时沙箱 | WASM（wasmtime）/ JS（QuickJS 协程）/ 命令（受限） | 隔离级 |
| 宿主代签（设计目标；当前未实现，SD-06） | `requires_external_signer` 验证链 | 高敏操作（当前无强制点） |
| 审计脱敏 | Schema 感知脱敏管道，默认开启不可绕过 | 日志级 |
| 孤儿沙箱防御 | Stream Drop → 强制终止 | 流式级 |
| 安全策略引擎 | 全局策略（设计目标；当前未实现，等价于按工具声明 + 权限门默认拒绝） | 策略级 |
| Critical 带外批准 / 停止态 / 调用方认证 | 统一顺序 freeze → 权限门 → 批准门 → 执行；本机操作者 TTY 单次批准 + 持久 freeze + HTTP/gRPC 每调用方密钥表（SD-05，ADR-0007 Active） | Critical 级 |

## 二、关键安全机制

### 2.1 完整性校验
注册工具时计算实际执行体 SHA-256，与 Manifest `integrity.hash` 比对。不一致 → 拒绝注册 + 告警。

### 2.2 权限声明（Security-1 单一门 + Security-2 受支持能力强制；SD-03 已按 C 签收 FIXED，受支持路径）
```json
{
  "permissions": {
    "network": ["outbound"],
    "filesystem": ["read:/tmp", "write:/tmp/tentacle"],
    "execute": false,
    "max_memory_mb": 50,
    "max_cpu_time_ms": 30000
  }
}
```
当前强制口径（`tentacle-core::permission::PermissionGate`，唯一决策点；Security-2 已验收，ADR-0005 Active）：
- **默认拒绝**：未声明/空权限只允许纯计算；声明了权限但没有实际强制点的路径返回具名 `PermissionDenied`，不静默放行、不降级为 advisory。
- **WASM 统一 runtime**：`filesystem` 条目必须绝对路径、无 `..`/控制字符/未知前缀；运行时 canonicalize preopen 并拒绝不存在/非目录/symlink 根，guest `path_open` 逃逸（`..`/绝对路径/symlink/悬空）被 WASI 能力边界阻断。`max_memory_mb`/`max_cpu_time_ms` 若声明必须 `>=1` 且字节换算不溢出，由 wasmtime StoreLimits/ManifestResourceLimiter 与 epoch deadline 真实封顶并具名失败（失败后可复用）；`network` 非空与 `execute:true` 仍拒绝。
- **JS 沙箱**：只放开合法正数 `max_memory_mb`/`max_cpu_time_ms`，任务级设置 QuickJS 堆限制并恢复，CPU/timeout 以更紧 deadline 区分原因具名失败、worker 可复用；`network`/`filesystem`/`execute:true` 仍拒绝。**Library**：全部非空能力（含资源）仍拒绝。
- **NativeHttp（`targeted_scraper`）**：`permissions.network` 必须非空且全部条目合法（精确 DNS 名、`*.suffix` 至少两段、IPv4/IPv6 字面量；拒绝 `*`/scheme/path/port/userinfo）；`filesystem`/`execute`/资源仍拒绝。执行前先过门，全部 URL 预校验，禁用代理，逐跳同源重定向最多 5 跳，DNS 解析结果仅公网单播（`localhost`/`*.localhost` 仅 loopback；私有地址仅显式 IP 字面量条目可达），策略错误具名 `PermissionDenied`。
- **trust-layer 例外（显式边界，不是强制）**：操作者 `--trust-layer` 登记的旧执行体与 `--cli-config` 登记的 `ControlledCliTool` 不做声明检查/强制，回执固定 `permissions_enforced=false` 并标注非沙箱；`fs-mcp.*` 的 `execute:false`/只读文件系统声明在该层不生效。
- **错误具名**：HTTP 403 JSON `code=PERMISSION_DENIED`、gRPC `Code::PermissionDenied`、MCP JSON-RPC `-32003` `data.code=PERMISSION_DENIED`、stdio `permission denied:`；拒绝发生在工具执行/参数解析/出网之前。资源超限为 `ExecutionFailed` 且错误文本带 `resource_limit_exceeded[...]`；HTTP unary 与 `/execute_stream` 非权限失败均为 500 JSON 保留该文本，stdio `执行失败: ...`，gRPC `Internal` 保留文本，MCP `tool_error` 保留文本。
- 仍属后续单：全局策略引擎、OS 沙箱/进程级隔离。SD-03 已按 C 签收 FIXED（受支持路径；trust-layer/CLI 例外）；SD-05 的 Critical 批准/调用方认证/freeze 已由 ADR-0007 实现（见 2.7）。

### 2.3 协程沙箱（四修正 3；主二进制统一 runtime 走 WASM/JS 沙箱，旧外部执行体默认具名拒绝或显式信任层）
- **JS**：固定 worker 池（绑定物理核）+ QuickJS 多 context 协程调度；`set_interrupt_handler` + `AtomicBool` + `CancellationToken` → 协程级协作终止；`set_memory_limit` 默认限内存，Security-2 起任务级应用 `min(sandbox 默认, manifest max_memory_mb)` 并在任务间恢复；CPU 上限通过与 timeout 取更紧的 10ms 分段定时器 + 协变中断封顶并区分原因；移除 require/import 和文件/网络 API。**不在端侧开 OS 线程**
- **WASM**：wasmtime，按权限配置 WASI preopen（Security-2 canonicalize 并校验根目录），`epoch_deadline` 超时/CPU 封顶强制终止；Security-2 起 manifest `max_memory_mb` 经 StoreLimits + ManifestResourceLimiter 真实封顶（初始内存/`memory.grow` 超限具名）
- **命令**：默认编译期禁用（`no-native-commands`），启用时 `nobody` 用户 + ulimit + 可选 chroot

### 2.4 宿主代签验证链（设计目标；当前未实现，SD-06）
沙箱工具 `host_sign(payload)` → Manifest `requires_external_signer` → `target_domain ∈ allowed_signing_domains` → 频率限流 → 外部 KMS/MPC 代签。**私钥永不进入进程。**

**当前实现状态（2026-12-30）**：上述链仅有 Manifest 字段/文档描述，`host_sign` 与字段消费者尚未实现；不得把它当作已生效的安全控制。跟踪见安全总账 SD-06。

### 2.5 审计日志与脱敏
记录：时间/调用者/工具名/参数（脱敏）/凭证（脱敏）/时长/结果/资源。
脱敏管道：Manifest `sensitive_fields` + 通用敏感关键词（cookie/token/api_key/authorization/private_key）。**默认开启、不可绕过。**

受控 CLI（CLI-1）每次调用额外向 stderr 写单行 JSON：`[controlled-cli] audit {"tool","decision","command","argv","cwd","exit_code","duration_ms","route":"trust-layer","permissions_enforced":false,"non_sandbox":true,"reason"}`；allow/error 记录解析后 argv，敏感参数名（secret/token/password/passwd/api_key/apikey/authorization/cookie/credential/private_key，大小写不敏感）值替换为 `<redacted>`，deny 的 argv 为 null；不记录 env 值、完整请求 params、stdout/stderr 内容。操作者不得把凭据放入 CLI 静态 config 字面量；敏感动态参数应使用符合标记的占位符名或避免进入 argv。

### 2.6 孤儿沙箱防御
客户端断开 → `SandboxStream::drop()` → `CancellationToken.cancel()` + `AtomicBool` 翻转 → 沙箱强制终止（协程/epoch/SIGKILL）→ 审计。

### 2.7 Critical 人类带外批准、调用方认证与停止态（SD-05，ADR-0007 Active）
- **统一门顺序**：所有执行路径（stdio、HTTP `/execute` + `/execute_stream`、gRPC `ExecuteTool` + `ExecuteToolStream`、MCP `tools/call`、工具内部直接调用）共享 `freeze → 权限门 → Critical 批准门 → 工具执行`。权限拒绝不创建待批；批准前无副作用；流式入口先门后建流。
- **Critical 集合**：manifest `SecurityLevel::Critical` ∪ 操作者启动时 `--critical-policy <PATH>` 静态列表（仅 `irreversible`/`high_destruction`/`permission_or_security_boundary`/`sensitive_external`/`money` 五类，最多 64 项，理由必填）；manifest Critical 不可被策略降级；请求不可改策略。启动期加载失败 `exit(1)`。
- **AllowedOnce 持久审批**：仅 `--security-state-dir <DIR>` 下 0700/0600 状态（`freeze.json`、`approvals.json`、`audit.jsonl`、`operator.sock`）。句柄 `apv_<request_id>.<48hex>` 只在响应返回一次，账本只存 SHA-256；绑定 tool + 已认证 caller（channel/principal/key_id）+ 规范化参数动作指纹 + expiry；默认 TTL 120000ms（1ms..=24h），待批队列默认上限 32、单 caller 默认上限 4，同动作未过期去重；单次消费在锁内持久化成功后执行（写失败回滚并 fail-closed）；重放/换参/换 caller/伪造/过期/拒绝/撤销均拒绝；重启将旧 `Pending`/`Approved` 置 `InvalidatedRestart`。请求线程不挂起等待，批准后原调用方凭句柄重新发起；状态不可读/损坏 fail-closed。
- **唯一批准根**：独立本地二进制 `tentacle-operator --security-state-dir <DIR>`，stdin/stdout 必须为真实 TTY（否则拒绝并 `exit(2)`），通过 0600 本机 Unix socket 发 `hello {tty:true,pid}`，支持 `approve`/`deny`/`freeze`/`unfreeze`/`status`/`quit`；连接时返回 status 与确定性审批卡（request_id、工具、caller、动作指纹、Critical 原因、过期时间、规范化参数）。网络传输/工具参数无批准或解冻 API（`POST /v1/freeze` 为 404）；`--consensus` 任值启动期 `exit(1)`，历史 `NoopConsensus` 自动同意已移除。
- **freeze 停止态**：持久写入 `freeze.json`，撤销所有 Pending/Approved；freeze 期间所有新执行（含 trust-layer/受控 CLI/带有效句柄请求）返回 `EXECUTION_FROZEN` 且不新建待批；跨服务重启保持；仅本机操作者 TTY 可 `unfreeze`。不会强杀已经运行中的工具。
- **调用方认证**：`--caller-keys <PATH>` 每调用方密钥表（`service`、`keys[]`：`key_id`/`principal`/`key_sha256`/`allowed_scopes`/可选 `not_after` RFC3339 UTC、`revoked`）；服务端只存 secret 的 SHA-256，`Authorization: Bearer <key_id>.<secret>`，常数时间比较，未知 key_id 做 dummy 比较，revoked/expired 拒绝，secret 不进入日志/响应；scope `execute` 用于执行/流式，`manifest:read` 用于发现/只读端点。HTTP 空表 503 `GATE_AUTH_UNAVAILABLE`、缺失 401 `AUTH_MISSING`（`WWW-Authenticate: Bearer`）、无效 401 `INVALID_TOKEN`、scope 不足 403 `INSUFFICIENT_SCOPE`；gRPC 对应 `Unavailable`/`Unauthenticated`/`PermissionDenied`。认证根与批准根分离，调用方密钥不能批准/解冻。
- **审批错误映射**：句柄载体 HTTP/gRPC metadata `x-tentacle-approval-handle`、stdio 顶层 `approval_handle`、MCP `_meta.approvalHandle`。HTTP 待批 428 `APPROVAL_PENDING`（带 challenge 字段）、拒绝/停止 403 `APPROVAL_DENIED`/`EXECUTION_FROZEN`、不可用/状态损坏 503 `APPROVAL_UNAVAILABLE`/`SECURITY_STATE_UNAVAILABLE`；gRPC 待批 `FailedPrecondition("APPROVAL_PENDING: <challenge JSON>")`、拒绝/停止 `PermissionDenied`、不可用 `Unavailable`；MCP `-32004..-32008`；stdio 返回机器可读 JSON code；权限仍按 Security-1 映射。
- **职责边界与威胁模型**：与 Anaphase HITL（编排层执行闸）不重叠——HITL 管编排层，Tentacle 批准门管工具层 Critical。首版人证边界是本地 OS 操作者控制台；同账户本机恶意自动化/物理入侵不在威胁模型；operator socket 为同主机 0600，`tty`/`pid` 是本地进程自报，不是密码学远程证明。stdio/MCP-stdio 为本机父进程信任边界；当前无网络 MCP，未来网络 MCP 必须另行认证。旧 `ConsensusMode`/CAP/MCP 回调仅保留历史接口类型与设计说明，未接入生产执行路径。

### 2.8 安全策略引擎（设计目标，当前未实现）
> 下列 TOML 是目标配置形态；当前没有通用 TOML 全局策略引擎、`allowed_network_domains` 或 `allow_file_write` 的执行点。当前实际边界是 Security-1 单一权限门（见 2.2）、trust-layer 显式 opt-in 与 SD-05 的静态 `--critical-policy` JSON（仅 Critical 列表，见 2.7，ADR-0007）。
```toml
[security]
default_policy = "deny_all"
allowed_network_domains = ["api.weibo.com", "www.zhihu.com"]
allow_file_write = false
require_consensus_for = ["critical"]
```

### 2.9 受控 CLI（CLI-1，trust-layer，ADR-0004 Active）
- **默认关闭**：仅主二进制 `--cli-config <PATH>` 显式加载；无环境变量开关、无 manifest/请求/loader 回落；配置非法或同名冲突启动期 `exit(1)`，不启动传输服务。
- **静态 allowlist**：commands 为 `name/program/argv/path_params`；program 必须绝对路径、存在、普通文件、Unix 可执行，canonicalize 后 basename 拒绝 shell/代理（sh/bash/zsh/dash/ksh/fish/csh/tcsh/cmd/powershell/pwsh/env/xargs/sudo/su/doas）；argv 模板只允许字面量与整 token `{param}`，混合模板/未知字段/通配 env 名拒绝。
- **执行约束**：请求仅允许 `command` + 可选 `args`；未知顶层字段（含 `cwd`/`env`/`shell`）与非法/缺失/多余/超长/NUL argv 均在 spawn 前 `PermissionDenied` 具名拒绝；子进程 cwd 固定 canonical `workspace_root`，`path_params` 拒绝绝对路径、`..`/根、控制字符、悬空符号链接与 canonicalize 后越界链接；`env_clear` 后仅传 `env_allowlist` 中变量；stdin null；超时 `kill`；stdout+stderr 合计超过 `max_output_bytes` 终止并具名失败。
- **边界**：`Tool::execution_surface() = TrustLayer`，`execute` 复用 `PermissionGate::authorize`，回执 `permissions_enforced=false`；合成 manifest 的 `permissions.execute=true` 仅为声明，trust-layer 不强制。**不是沙箱**；被登记的 program 仍拥有宿主进程能力；超时/超限只回收直接子进程，daemonize 的孙进程属操作者信任范围。
- **测试与证据**：`tentacle-tools` 5 个单元测试 + `tentacle` 4 个真实主二进制 E2E（stdio + HTTP，默认关闭 canary、显式 allowlist、未登记/非法 argv/路径逃逸/env/超时/输出上限/审计脱敏/shell program fail-closed）；故障注入 F1–F4 均先红后恢复绿；测试与故障注入记录见 CLI-1 交付报告与本地证据目录（不随仓提交）。

## 三、零信任凭证（安全红线）

Tentacle 内存中**永无上游业务明文 Cookie/Token**（SD-05 的 HTTP/gRPC 调用方 key 是独立认证机制：服务端只保存 SHA-256，请求时在内存验证，不落明文；见 ADR-0007）：
- 请求契约只接受 `identity_labels`（拒绝明文 credentials 字段）
- 出网强制 `X-Identity-Label` 头
- 真实凭证由 Tuck 在物理边缘注入（Helix 模式）
- 独立模式本地自担（用户知情）

**验收**：`grep -r "cookie\|token\|api_key" tentacle-core/` 源码审计 + 运行时内存扫描，均不得出现明文凭证值。

---

*《安全卷》完。*
