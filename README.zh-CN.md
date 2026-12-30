# Helix-Tentacle — 通用战术武器系统（Rust 版）

> **English**: [README.md](./README.md)

> **rs 分支** ｜ **Apache 2.0** ｜ **phyt-DNA 方法论 v1.0 治理**
> **性质**：独立的、自带说明书的、多传输层的通用工具执行引擎（无状态纯净版）
> **当前阶段**：P5 ✅ 完成（性能优化 + 资源限制 + 可观测性 + STDIO 传输层），P6 ⏳ 预览中（生态全组件联调 + CI-144 v2.0 接入 + 生产部署）

## 定位

Tentacle 是一把"刀"——独立、可组合、自带说明书（Manifest）。它接收标准化的调用请求，在安全沙箱中执行工具，返回结构化结果，然后忘记一切。**Tentacle 不是 Helix 的双手，而是全 AI Agent 社区的公共武器库。**

- **通用**：不绑定任何 Agent 框架，通过 HTTP/MCP/gRPC/STDIO 平等服务所有调用者
- **极简**：启动 <2MB 内存，工具按需加载、用完即焚
- **自带说明书**：每个工具携带完整 Manifest（声明与执行体分离，SHA-256 密码学绑定）
- **身份流转**：凭证标签流转（`identity_label`），不存储任何明文凭证
- **渐进式觅食**：信息增益评估器 + 已见熵布隆过滤器，信息饱和即止
- **沙箱安全**：完整性校验/运行时隔离/自动脱敏/孤儿沙箱防御；受支持执行路径已接入单一默认拒绝权限门（Security-1），并已真实强制网络 allowlist（NativeHttp）、WASM preopen 文件系统与 WASM/JS 内存/CPU 上限（Security-2 ADR-0005 Active，2026-12-30），并由 SD-05 交付统一的 Critical 人类带外批准门、持久全局停止态与 HTTP/gRPC 每调用方认证（ADR-0007 Active，2026-12-30）。SD-03 已于 2026-12-30 按选项 C 签收为 FIXED（受支持路径；trust-layer/CLI 为例外；不宣称 OS 沙箱、不防恶意 manifest 自声明全部权限）；SD-05 首版采用本机操作者 TTY 模型并保留明确边界（无网络批准 API、不强杀已运行工具、stdio/MCP-stdio 为本机父进程信任边界）；trust-layer 为显式 opt-in 且**不强制** `permissions`）
- **Critical 人类带外批准（SD-05）**：本机操作者 TTY（`tentacle-operator`）对 Critical 工具批准/拒绝；持久全局停止态；AllowedOnce 单次批准句柄（ADR-0007 Active）；不存在自动同意路径或网络批准端点

## 分支说明

| 分支 | 内容 | 状态 |
|---|---|---|
| **`rs`**（当前） | Rust 重构版，phyt-DNA 方法论治理 | **P6 生态联调进行中（M1.5 grpc+fixture 完成；统一 runtime loader + Security-1 权限门 + CLI-1 受控 CLI + Security-2 能力强制 ADR-0005 Active 2026-12-30 + SD-05 Critical 批准/调用方认证/停止态 ADR-0007 Active 2026-12-30）**（245 tests 通过） |
| **`main`** | 早期 Python 版 | **保留为哲学历史参考**（历史永不删除，按需加载） |

## 阶段总览

| 阶段 | 内容 | 状态 | 测试 |
|---|---|---|---|
| P0 | Python 早期版本（哲学参考） | ✅ 历史 | - |
| P1 | Rust 重构：核心骨架 + HTTP 传输层 | ✅ 2026-08-28 | 37 tests |
| P2 | 觅食 + 沙箱（四修正全部兑现） | ✅ 2026-08-29 | 51 tests |
| P3 | 工具集成 + WASI 细化 + worker 池 + 首个内置工具 | ✅ 2026-08-29 | 72 tests |
| **P4** | **生态对齐 + gRPC/MCP 传输层 + 插件热插拔** | **✅ 2026-08-29** | **76+ tests** |
| **P5** | **性能优化 + 资源限制 + 可观测性 + STDIO 传输层** | **✅ 2026-08-30** | **153 tests** |
| P6 | 生态全组件联调 + CI-144 v2.0 接入 + 生产部署 | ⏳ 预览中 | - |

## 传输层支持

| 传输层 | 状态 | 端点 | 适用场景 |
|---|---|---|---|
| **HTTP/REST + SSE** | ✅ 完成 | `GET /v1/manifest`、`GET /v1/tools/{name}/manifest`、`POST /v1/tools/{name}/execute`、`POST /v1/tools/{name}/execute_stream` | 任何 HTTP 客户端、远程部署、云服务 |
| **gRPC** | ✅ 完成 | `ListManifests`、`GetManifest`、`ExecuteTool`、`ExecuteStream` | Anaphase-Helix 内部生态、高性能二进制通信 |
| **MCP** | ✅ 完成 | `tools/list`、`tools/call`（JSON-RPC 2.0 over stdio/HTTP/SSE） | Claude Desktop、Codex 等 MCP 客户端 |
| **STDIO** | ✅ 完成 | 零配置本地使用（`echo '{"tool":"...","params":{}}' \| tentacle`） | 调试、脚本集成、极简部署、MCP 兼容 |

## 核心能力

| 能力 | 状态 | 说明 |
|---|---|---|
| 工具说明书（Manifest） | ✅ | 声明与执行体分离，SHA-256 完整性校验，渐进披露索引 |
| 凭证标签流转 | ✅ | `identity_labels` 三传输层统一，上游业务明文凭证永不在 Tentacle 内存（Tuck 物理边缘注入）；HTTP/gRPC 另用调用方认证 key，请求时内存校验、仅保存 SHA-256（ADR-0007） |
| 渐进式觅食 | ✅ | `ForagingEvaluator` 纯统计信息增益评估（0 Token），多维停止条件，中文 2-Gram 分词 |
| 已见熵布隆过滤器 | ✅ | 可选 `bloom` feature，对接 Callosum，跨会话免重复采集 |
| WASM 沙箱 | ✅ | wasmtime v26 + epoch_deadline 超时 + WASI preview1（stdout 捕获 + preopen 规范化/校验；manifest 内存/CPU 上限真实强制） |
| JS 协程沙箱 | ✅ | rquickjs + worker 池（与 CPU 核心数绑定）+ 协变中断 + 每任务 manifest 内存/CPU 上限 |
| 插件热插拔 | ✅ | 可选 `hot-reload` feature（默认不启用），文件系统监听，索引实时更新 |
| Critical 人类带外批准（SD-05） | ✅ | 本机操作者 TTY（`tentacle-operator`）批准/拒绝；AllowedOnce 单次句柄；持久 freeze；HTTP/gRPC 每调用方密钥表（ADR-0007）；无网络批准 API 或自动同意 |
| 全传输层集成测试 | ✅ | 11 个端到端测试，HTTP/gRPC/MCP 跨传输层一致性验证 |
| 性能基准测试 | ✅ | criterion 框架，核心层/HTTP/gRPC/MCP 三传输层延迟/吞吐/并发基准 |
| 统一资源限制 | ✅ | ResourceLimiter trait，五维配额（内存/CPU/FD/超时/输出），WASM/JS 沙箱集成 |
| 可观测性 | ✅ | MetricsCollector trait + InMemoryMetrics，Prometheus /metrics 端点，工具执行自动指标记录 |

## 插件执行 runtime 与显式信任层（2026-12-30）

主二进制 `tentacle` 启动时统一接入 `tentacle-tools::RuntimeLoader`；stdio / HTTP / gRPC 三种传输执行同一个已加载的 `ToolRegistry`：

| 插件类型 | 默认路径 | 说明 |
|---|---|---|
| `.wasm` | 统一 runtime：`WasmTool` + `WasmSandbox`（`route=unified-runtime runtime=wasm`） | 加载前校验完整性；沙箱不可用/加载失败 → 具名拒绝，绝不回落外部进程 |
| 沙箱方言 `.js` | 统一 runtime：`RuntimeJsTool` + `JsSandbox`（`route=unified-runtime runtime=js-sandbox`） | 参数注入 `__tentacle_params__`，脚本返回 JSON；进程内执行，无 Node |
| 旧 Node/CommonJS `.js` 或其他外部执行体 | 默认**具名拒绝**（`runtime_rejected`，原因 `legacy_node_script` / `unsupported_executable_extension`） | Manifest 仍可发现/索引；绝不启动进程 |
| 上述旧执行体由 `--trust-layer <TOOL>` 显式列名（可重复，默认空） | 显式信任层：`TrustedProcessTool`（`route=trust-layer`） | 启动日志列出成员与理由（`trust-layer 成员 tool=... reason=...`），执行日志 `[trust-layer] execute ... permission_enforced=false non_sandbox=true`；**不是沙箱**，不做权限强制 |

- **单一权限门（Security-1，2026-12-30）**：`tentacle_core::permission::PermissionGate` 是唯一权限决策点；stdio、HTTP（`/execute` + `/execute_stream`）、gRPC（`ExecuteTool` + `ExecuteToolStream`）、MCP `tools/call`、`RuntimeLoader`、`PluginLoader`、内置工具与沙箱库入口全部调用它。受支持路径上，无强制点的声明在副作用前具名拒绝；空权限纯计算继续允许。非法权限条目与空名 manifest 在加载/注册时拒绝；`PermissionDenied` 映射为 HTTP 403 JSON `code=PERMISSION_DENIED`、gRPC `Code::PermissionDenied`、MCP JSON-RPC error `-32003`（`data.code=PERMISSION_DENIED`）、stdio `permission denied:`。
- **E0 元数据 IP 字面量收紧（2026-12-30，ADR-0006 Active）**：`permissions.network` 显式 IP 条目不再允许链路本地/云元数据地址（`169.254.0.0/16`、`fe80::/10`、`100.100.100.200`、`168.63.129.16`、`fd00:ec2::254`）：策略编译期返回 `ip_literal_forbidden`，运行时入口再次兜底拒绝；loopback/RFC1918/其它 ULA 私网仍可由显式 IP 条目允许。详见 `docs/decisions/ADR-0006-deny-link-local-and-metadata-ip-literals.md`。
- **能力真实强制（Security-2，2026-12-30，ADR-0005 Active）**：受支持路径真实强制声明的能力：(1) `NativeHttp`（`targeted_scraper`）要求非空且合法的 `permissions.network` allowlist（精确 DNS 名、后缀至少两段的 `*.suffix`、IPv4/IPv6 字面量；拒绝 scheme/path/port/userinfo/`*`），任何请求前预校验全部 URL，禁用环境代理，解析前复核 allowlist 并过滤 DNS 结果（普通 hostname 仅公网全局单播；`localhost`/`*.localhost` 显式条目仅 loopback；私有地址只能由显式 IP 字面量条目直连——阻断 DNS rebinding），最多 5 跳同源重定向且逐跳校验；错误具名 `PermissionDenied`；NativeHttp 上的 `filesystem`/`execute`/资源仍拒绝。(2) WASM `filesystem` 条目校验（绝对路径、无 `..`/控制字符），preopen 根 canonicalize 并拒绝不存在/非目录/symlink；guest `path_open` 的 `..`/绝对路径/symlink/悬空链接逃逸被阻断；非 WASM `filesystem` 仍拒绝。(3) WASM/JS 的 `max_memory_mb` 与 `max_cpu_time_ms` 由运行时真实封顶（WASM StoreLimits + epoch deadline；QuickJS 任务级堆限制 + 协变中断并区分 CPU/timeout 原因），超限具名 `resource_limit_exceeded[resource=memory limit_mb=...]` / `[resource=cpu_time limit_ms=...]`（`ExecutionFailed`），失败后后续调用可恢复；0/溢出等非法声明加载期具名拒绝；Library/未支持字段继续拒绝。HTTP unary 与 `/execute_stream` 共用 `execute_authorized`，非权限失败均返回 500 JSON 且具名错误正文一致；`PermissionDenied` 映射保持不变。详见 `docs/decisions/ADR-0005-capability-enforcement-network-filesystem-resources.md`。
- **信任层边界（ADR-0002 保持不变，ADR-0003 重申）**：信任层成员是操作者静态显式 opt-in；其 manifest `permissions` **不被检查/不强制**（权限门回执显式 `permissions_enforced=false`，且成员不是沙箱）。`targeted_scraper`（`NativeHttp`）仅在合法非空 allowlist 下放开并由受控 HTTP 客户端强制（Security-2）；空/非法声明仍在任何出网前拒绝。
- **禁止静默回落**：统一 runtime 不可用/加载失败/执行失败均返回具名错误（`runtime_unavailable`、`runtime_load_failed`、`runtime_js_sandbox` 等）并失败结束，不尝试 ProcessTool/Node 兜底；信任层在加载前静态判定，不是 loader 失败后的 fallback。
- **当前 fixtures 处置**：`calc`/`numbers`/`rate` 已迁移为沙箱 JS（`calc` 为纯 JS 算术，无 `python3` 依赖）；`weather`/`web_search`/`fs-mcp.*` 保持 legacy Node，仍可发现/索引，默认**具名拒绝**（仅显式 `--trust-layer <name>` 才走信任层）。
- **受控 CLI（CLI-1，2026-12-30，ADR-0004 Active）**：仅操作者显式 `--cli-config <PATH>` 才注册 `trust-layer` `ControlledCliTool`（`route=trust-layer`、`permissions_enforced=false`、`non_sandbox=true`）。**默认完全关闭**：环境变量、manifest、请求参数、loader 失败都不能启用/回落；配置非法或工具名冲突启动期 fail-closed（`exit(1)`），不启动传输服务。约束包括：静态命令 allowlist（program 必须是绝对路径可执行文件，拒绝 shell/代理 basename；argv 只接受整 token 占位符，绝不经 shell）、结构化请求 `{"command":"<alias>","args":{...}}`（`cwd`/`env`/`shell` 等未知字段或非法 argv 在 spawn 前具名拒绝）、子进程 cwd 固定配置的 `workspace_root` 且 `path_params` 拒绝逃逸/符号链接、`env_clear` 后仅 `env_allowlist`、超时与 stdout+stderr 合计输出上限、结构化 `ToolOutput`（exit_code/stdout/stderr/duration/trust-layer 标记）、每次调用 stderr 单行 JSON 审计（`[controlled-cli] audit ...`，敏感参数名脱敏、不记录 env 值）。它**不是沙箱**、**不强制 manifest permissions**；不宣称完成 SD-03；SD-05 的 freeze 与 Critical 批准门仍覆盖它（ADR-0007）。
- **Critical 人类带外批准、调用方认证与停止态（SD-05，2026-12-30，ADR-0007 Active）**：所有执行路径统一顺序为 freeze → 权限门 → Critical 批准门 → 执行（stdio/HTTP/gRPC/MCP、unary/stream 与工具内部直接调用均覆盖）。有效 Critical = manifest `Critical` ∪ 操作者启动期 `--critical-policy` 静态列表（五类窄集合、最多 64 项，不能降级 manifest Critical）。批准采用 `--security-state-dir` 下的持久 AllowedOnce 账本（0700/0600；句柄响应返回一次、账本只存 SHA-256；绑定 tool + 已认证 caller + 规范化参数动作指纹 + 过期时间；TTL 默认 120000ms，有队列/单 caller 上限；重启将旧 Pending/Approved 置为 InvalidatedRestart；单次消费先持久化成功再执行；请求线程不挂起等待）。唯一批准根是本机真实 TTY 的 `tentacle-operator --security-state-dir <DIR>`，经 0600 本机 Unix socket 执行 `approve`/`deny`/`freeze`/`unfreeze`/`status`；无网络批准端点（`POST /v1/freeze` 为 404），`--consensus` 任值启动期 `exit(1)`，历史 `NoopConsensus` 自动同意已移除。`freeze` 跨重启持久、撤销待批/已批并阻断所有新执行（含 trust-layer/受控 CLI），但不会强杀已运行工具。HTTP/gRPC 使用 `--caller-keys <PATH>` 每调用方密钥表（`<key_id>.<secret>`，服务端只存 SHA-256；scope `execute`/`manifest:read`；支持 revoked/not_after）；空表 fail-closed（503/Unavailable `GATE_AUTH_UNAVAILABLE`）。审批句柄载体：HTTP/gRPC metadata `x-tentacle-approval-handle`、stdio 顶层 `approval_handle`、MCP `_meta.approvalHandle`。HTTP 待批 428 `APPROVAL_PENDING`、拒绝/停止 403、不可用/状态损坏 503；gRPC 待批 `FailedPrecondition`、拒绝/停止 `PermissionDenied`、不可用 `Unavailable`；MCP 映射 `-32004..-32008`；stdio 返回机器可读 JSON code。诚实边界：首版人证是本地 OS 操作者控制台（同账户本机恶意自动化/物理入侵不在威胁模型；socket 0600 同主机，`tty`/`pid` 为本地进程自报）；stdio/MCP-stdio 是本机父进程信任边界；当前无网络 MCP；trust-layer 仍不强制 `permissions`；本单不含 Anaphase/Tuck 客户端密钥适配与 CAP/MCP 回调共识；仍非 OS 沙箱。详见 `docs/decisions/ADR-0007-critical-approval-caller-auth-and-freeze.md`。
- **SD-03 已按选项 C 签收 FIXED（2026-12-30，受支持路径）；SD-05 首版已交付**：Security-1 关闭单一权限门/默认拒绝/传输一致性；Security-2（ADR-0005 Active）关闭受支持路径的 network/filesystem/resources 强制子集；SD-05（ADR-0007 Active）交付统一的 Critical 批准/调用方认证/停止态子集并保留上述边界。SD-03 **已按选项 C 签收 FIXED（受支持路径；trust-layer/CLI 例外；不宣称 OS 沙箱，未支持能力继续具名拒绝）**。本单不是 OS 沙箱；trust-layer（含 CLI-1 受控 CLI，ADR-0004 Active）仍不强制 `permissions` 且明确不是沙箱，但 freeze 与 Critical 批准门同样覆盖它。全部 E2E 只用本地临时目录/回环端口与合成数据，不触真实凭据、live 系统或公网。
- 详见 `docs/decisions/ADR-0002-unified-plugin-runtime-and-trust-layer.md`、`docs/decisions/ADR-0003-permission-gate-default-deny-and-trust-layer-boundary.md`、`docs/decisions/ADR-0004-controlled-cli-trust-layer-boundary.md`、`docs/decisions/ADR-0005-capability-enforcement-network-filesystem-resources.md`、`docs/decisions/ADR-0006-deny-link-local-and-metadata-ip-literals.md`、`docs/decisions/ADR-0007-critical-approval-caller-auth-and-freeze.md` 与 `docs/spec/safety.md`。

## 生态对齐链

```
Helix-Mind ← Anaphase-Helix ← Helix-Tentacle
（记忆/认知）  （编排/执行）    （工具/武器）
```

Tentacle 对齐 Anaphase（gRPC 契约 + 凭证标签流转 + 共识 Helix 模式），Anaphase 对齐 Mind（已完成）。对齐链是重构的硬约束。

**CI-144 v2.0（PFP-xCF14 + SAP-xCF14）**：已冻结，P6 接入（4 字节固定偏移 PFP 头部，Modality/Risk-Level/Override-Flag）。

## 四修正硬性验收（生态对齐）

1. **凭证标签流转**：对接 Tuck，内存 grep 不出明文 Cookie/Token ✅
2. **已见熵布隆过滤器**：对接 Callosum，跨会话免重复采集 ✅
3. **异步协程沙箱**：ARM 端侧 worker 池，10 并发 JS 工具不 OOM/CPU 过载 ✅
4. **Critical 人类带外批准（SD-05）**：本机操作者 TTY 批准/拒绝 + 持久 freeze + HTTP/gRPC 每调用方认证；无自动同意路径或网络批准端点 ✅

## 快速开始

```bash
# 克隆仓库
git clone https://github.com/Jasonmilk/Helix-Tentacle.git
cd Helix-Tentacle
git checkout rs

# 运行测试
cargo test --workspace

# 运行全传输层集成测试
cargo test -p tentacle-integration-tests

# 运行性能基准测试
cargo bench --package tentacle-benchmarks

# 构建主二进制（已包含 tentacle-tools RuntimeLoader 与 wasmtime/QuickJS 运行时）
cargo build --release

# 构建工具套件 crate 的可选 feature（bloom / scraper / runtime）
cargo build --release -p tentacle-tools --features runtime,scraper,bloom

# STDIO 模式（零配置本地使用）
echo '{"tool":"mock","params":{"input":"test"}}' | ./target/release/tentacle

# HTTP 模式（网络入口必须配置 --caller-keys；空密钥表 fail-closed）
./target/release/tentacle --transport http --port 3000 \
  --caller-keys ./caller-keys.json --security-state-dir ./security-state
# Critical 批准/拒绝/freeze 由真实 TTY 操作者终端带外处理：
./target/release/tentacle-operator --security-state-dir ./security-state

# 指定插件目录
./target/release/tentacle --transport stdio --plugins-dir ./fixtures

# 旧 Node/外部执行体 fixtures 默认具名拒绝；只有显式登记才走信任层（审计日志可查；非沙箱；trust-layer 属 SD-03 明确例外（受支持路径已签收 FIXED）；freeze/Critical 门仍生效）
./target/release/tentacle --transport stdio --plugins-dir ./fixtures --trust-layer weather

# 显式启用受控 CLI（trust-layer；默认关闭；不是沙箱；CLI-1）：
./target/release/tentacle --transport stdio --cli-config ./cli-config.json
```

## 文档导航

| 文档 | 路径 | 说明 |
|---|---|---|
| 愿景索引 | `docs/VISION.md` | 根索引（原子原则 + 导航 + 生态位置） |
| 知识本体（完整叙事） | `docs/SPEC.md` | "一粒种子的自白"，项目存在的理由 |
| 哲学 / 架构 / 契约 / 安全分卷 | `docs/spec/` | 5 个分卷详细规格 |
| 不可变原则 | `docs/DNA.md` | 8 条公理 + 自生长流程 |
| AI 协作铁律 + 三层加载协议 | `docs/RNA.md` | PLAN.md 必读声明 + 决策拦截铁律 |
| 已退役实现 | `docs/DEPRECATE.md` | Python 早期实现等退役记录 |
| 生长记录 | `docs/GROWTH.md` | 最近 3 条，超则归档 |
| 当前阶段导航 | `docs/PLAN.md` | 只含当前阶段 + 下一阶段预览 |
| 决策记录 | `docs/decisions/` | ADR-0001 起，Active 后不可覆写 |
| 工程白皮书 v3.4 | `docs/vision/tentacle-whitepaper-v3.4.md` | 完整架构设计 |

## 方法论治理

本项目遵循 **phyt-DNA 方法论 v1.0**（方法论锚点项目：https://github.com/Jasonmilk/phyt-DNA）：

- **N 层（叙事）**：VISION.md + SPEC.md + spec/ 分卷
- **D 层（决策）**：ADR 系列（Draft/Active 两态，Active 后不可覆写）
- **A 层（架构）**：代码 + 契约（crates/ + proto/）
- **文档生命周期**：PLAN ≤150 行、GROWTH ≤3 条、归档永不删除
- **提交规范**：提交信息必须包含 ADR 关联 `(ADR-NNNN §Tx)`

---

*Helix-Tentacle（rs）Rust 重构版。早期 Python 版保留于 main 分支作为哲学历史参考。Apache 2.0。*
