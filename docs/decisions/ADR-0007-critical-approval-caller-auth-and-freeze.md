# ADR-0007：Critical 人类带外批准、调用方认证与停止态（SD-05）

- 状态：Active（2026-12-30，lead 验收通过）
- 日期：2026-12-30
- 范围：`helix-tentacle` / `tentacle-core::{approval,security,caller_auth,operator_bridge}`、三传输层、`tentacle` 主二进制与 `tentacle-operator`
- 关系：关闭 SD-05 首版实现缺口；不修改、不覆写 ADR-0002/0003/0004/0005/0006 正文与状态。

## 背景

Security-1 建立了单一权限门，Security-2 在受支持路径强制部分能力；CLI-1 交付了显式信任层受控 CLI。但此前仍缺三件事：

1. Critical 工具没有统一强制的人类批准门，历史 `ConsensusHook` 存在 `NoopConsensus` 自动同意路径；
2. HTTP/gRPC 网络入口没有可用的每调用方认证；密钥表为空时曾等同匿名放行；
3. 没有可持久化的全局停止态（freeze）和操作者可核验的待批查看/批准/拒绝通道。

本决策把“工具层 Critical 人类带外批准、网络调用方认证、全局停止态”落为真实执行路径上的统一门，同时明确首版威胁模型与未验证边界。

## 决策

### 1. Critical 集合极小且由服务端静态决定

- 有效 Critical = manifest `SecurityLevel::Critical` ∪ 操作者启动时加载的 `--critical-policy <PATH>` 静态列表。
- 策略文件只允许 `critical_tools` 数组（`tool`、`category`、`reason`），拒绝未知字段、重复工具、非法名/理由、超过 64 项；加载失败启动期 `exit(1)`。
- `category` 仅限五类：`irreversible`、`high_destruction`、`permission_or_security_boundary`、`sensitive_external`、`money`；日常可逆操作不纳入。
- manifest Critical 的原因永远为 `manifest_critical`；本地策略只能升级为 `operator_policy[category=... reason=...]`，不能降级 manifest Critical；请求参数不能改策略。

### 2. 所有执行路径共享同一门顺序

统一顺序固定为：**freeze 检查 → 权限门 → Critical 批准门 → 工具执行**。

- 传输层 unary/stream 与工具内部直接 `Tool::execute` 兜底共用 `tentacle-core::security`；stdio、HTTP（`/execute`、`/execute_stream`）、gRPC（`ExecuteTool`、`ExecuteToolStream`）、MCP `tools/call` 以及工具内部直接调用均覆盖。
- 权限门先于批准门：权限拒绝立即返回，不创建待批请求；批准前不产生任何工具副作用，流式入口也先门后建流。
- 已移除生产自动同意实现 `NoopConsensus`；`--consensus` 显式传任何值都在启动期报错 `exit(1)`。不提供自动批准、默认批准或测试后门 flag。

### 3. AllowedOnce：持久化、绑定、单次消费

- 状态目录 `--security-state-dir <DIR>` 按 0700 创建，文件 0600：`freeze.json`、`approvals.json`、`audit.jsonl`、`operator.sock`；位于模型上下文之外。未配置状态目录时 Critical 工具 fail-closed（`APPROVAL_UNAVAILABLE`）。
- 待批句柄格式 `apv_<request_id>.<48hex>`，只在待批响应中返回一次；账本只存句柄 SHA-256，不存明文句柄或 secret。
- 批准绑定：`tool` + 已认证调用方身份（channel/principal/key_id）+ 规范化参数动作指纹 + `request_id` + 过期时间。换工具、换 caller、换参数、伪造/未知/格式错误句柄一律拒绝。
- 默认 TTL 120000ms（可配 1ms..=24h），待批队列默认上限 32、单 caller 默认上限 4（启动参数可配并有硬上限）；同 caller+tool+参数未过期请求去重返回同一待批。
- 单次消费在锁内把状态置为 `Consumed` 并持久化成功后才允许执行；持久化失败回滚为 `Approved` 并 fail-closed。已消费/已拒绝/已过期/已撤销/重启前未消费的请求均拒绝；重启时把旧 `Pending`/`Approved` 统一标记为 `InvalidatedRestart`。
- 请求线程不挂起等待批准：首次调用返回待批 challenge，批准后由原调用方带句柄重新发起同一调用。
- `approvals.json` 或 `freeze.json` 不可读/损坏时 fail-closed。

### 4. 批准根：本机操作者终端（带外）

- 唯一批准入口是独立本地二进制 `tentacle-operator --security-state-dir <DIR>`，其 stdin/stdout 必须是真实 TTY；否则打印拒绝并 `exit(2)`。
- server 在状态目录内监听本机 Unix domain socket（`operator.sock`，0600），客户端发送 `hello {op:"hello",tty:true,pid}`；服务器据此记录操作者标签 `local-operator-tty[pid=...]`。
- 支持命令：`approve <id>`、`deny <id>`、`freeze [reason]`、`unfreeze [reason]`、`status`、`quit`；连接时下发 status 与待批审批卡。
- 审批卡由 core 确定性生成，展示 request_id、工具、caller、动作指纹、Critical 原因、过期时间、规范化参数与可操作命令，不展示 secret/句柄哈希。
- 网络传输层、工具参数、MCP/HTTP/gRPC 均没有批准或清除 freeze 的 API；HTTP 不存在 `POST /v1/freeze`（404）。
- **威胁模型边界**：首版“人证”是本地 OS 操作者控制台。同账户本机恶意自动化、物理入侵、被攻陷的操作者会话不在防护范围内；`tty`/`pid` 是本地进程自报，不是密码学远程证明。

### 5. 持久停止态（freeze）

- `freeze` 写入 `freeze.json` 并撤销所有 `Pending`/`Approved` 请求；freeze 期间所有新执行（含 trust-layer、受控 CLI、带有效句柄的请求）统一返回 `EXECUTION_FROZEN`，不新建待批、不产生副作用。
- freeze 跨服务重启持久；只能由本机操作者 TTY 通道 `unfreeze` 清除；操作者终端拒绝非 TTY 调用。
- 不会强杀已经运行中的工具；freeze 是执行入口闸，不是进程冻结器。

### 6. 调用方认证（HTTP/gRPC；每调用方密钥表）

- `--caller-keys <PATH>` 为服务端静态每调用方密钥 JSON：`service`、`keys[]`（`key_id`、`principal`、`key_sha256`、`allowed_scopes`、可选 `not_after` RFC3339 UTC、可选 `revoked`）。加载失败启动期 `exit(1)`；不回落匿名。
- 配置只保存 secret 的 SHA-256 十六进制；凭据格式 `<key_id>.<secret>`，通过 `Authorization: Bearer <credential>` 传递；支持非 hex 高熵 secret，限制最大长度；未知 key_id 也做固定 dummy 哈希比较；常数时间比较；secret 不进入日志、审计或响应。
- `principal` 与 scope 由服务端配置绑定，不能由请求扩权；`execute` 仅用于执行/流式执行，`manifest:read` 用于索引/说明书/指标查询。
- HTTP 认证错误：空密钥表 503 `GATE_AUTH_UNAVAILABLE`；缺失 401 `AUTH_MISSING` + `WWW-Authenticate: Bearer`；无效/撤销/过期 401 `INVALID_TOKEN`；scope 不足 403 `INSUFFICIENT_SCOPE`（带 `required_scope`）。认证中间件位于 CORS 外层，在处理器/参数解析/副作用之前。
- gRPC 认证错误：空表 `Unavailable GATE_AUTH_UNAVAILABLE`；缺失 `Unauthenticated AUTH_MISSING`；无效 `Unauthenticated INVALID_TOKEN`；scope 不足 `PermissionDenied INSUFFICIENT_SCOPE`。
- 调用方认证根与操作者批准根分离：调用方密钥不能批准、拒绝或解冻；批准也不能替代调用方认证。
- **信任边界**：stdio 与 stdio MCP 是本机父进程启动的本地通道，身份固定为本地父进程，不做网络认证；当前没有网络 MCP 入口，未来若增加网络 MCP 必须另行认证。网络入口不再声称“Bearer Token 即足够”。

### 7. 跨传输错误映射

- 批准恢复载体：HTTP header `x-tentacle-approval-handle`；stdio 顶层 `approval_handle`；gRPC metadata `x-tentacle-approval-handle`；MCP `_meta.approvalHandle`。
- HTTP：待批 428 `APPROVAL_PENDING`（JSON 带 request_id/handle/expires_at_ms/action_fingerprint/tool/critical_reason）；拒绝 403 `APPROVAL_DENIED`；停止 403 `EXECUTION_FROZEN`；不可用/状态损坏 503 `APPROVAL_UNAVAILABLE` / `SECURITY_STATE_UNAVAILABLE`。
- gRPC：待批 `FailedPrecondition("APPROVAL_PENDING: <challenge JSON>")`；拒绝/停止 `PermissionDenied("APPROVAL_DENIED: ..."/"EXECUTION_FROZEN: ...")`；不可用 `Unavailable`。
- MCP JSON-RPC：`-32004 APPROVAL_PENDING`（data 带 challenge 字段）、`-32005 APPROVAL_DENIED`、`-32006 EXECUTION_FROZEN`、`-32007 APPROVAL_UNAVAILABLE`、`-32008 SECURITY_STATE_UNAVAILABLE`；权限仍 `-32003`。
- stdio：待批/拒绝/停止/不可用返回机器可读 JSON（`code=APPROVAL_PENDING|APPROVAL_DENIED|EXECUTION_FROZEN|APPROVAL_UNAVAILABLE|SECURITY_STATE_UNAVAILABLE`）；权限拒绝保持 `permission denied: ...`。

## 未做与未验证边界

- 不新增 OS 沙箱；不把运行时内限制宣称为进程隔离；不改变 trust-layer 不强制 `permissions` 的边界，但 freeze 与 Critical 批准门同样覆盖 trust-layer/受控 CLI。
- 不实现 Helix CAP / MCP 回调 / 远程共识服务；旧三模式仅保留历史接口类型与文档说明。
- 不实现 Anaphase/Tuck 调用方客户端适配；不在本仓更改只读生态仓库或安全总账。
- 不同步强杀运行中工具；不提供多操作者密钥/审计签名/远程证明；不覆盖同账户本机恶意自动化与物理入侵。
- 所有 E2E 只用本地临时目录、回环端口、合成密钥与合成工具，不触真实凭据、公网或生产环境。

## 验证

- 单元测试：`tentacle-core`（caller_auth/approval/security）、HTTP/gRPC/MCP 传输层认证、审批门与映射。
- 真实主二进制 + 真实本机 TTY E2E：`crates/tentacle/tests/sd05_critical_approval_e2e.rs` 覆盖 stdio/HTTP/gRPC 待批→操作者批准→单次消费→重放/换参/换 caller/伪造拒绝、TTL 过期、拒绝、重启失效、freeze 跨重启与仅 TTY 解冻、空密钥表/缺头/坏密钥/撤销/过期/scope、并发抢同一句柄恰好一次、`--consensus` 拒绝、operator 非 TTY 拒绝。
- 全量 workspace 回归与故障注入红→绿记录见 SD-05 交付报告与本地证据目录（不随仓提交）。
