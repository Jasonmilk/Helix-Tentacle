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
- **沙箱安全**：完整性校验/运行时隔离/自动脱敏/孤儿沙箱防御；受支持执行路径已接入单一默认拒绝权限门（Security-1），但 `network` allowlist、资源配额硬接线与 Critical 共识/调用方认证仍未完成（SD-03 未全部关闭 / SD-05 OPEN；trust-layer 为显式 opt-in 且**不强制** `permissions`）
- **共识可选**：动态共识适配（Standalone 终端确认 / Helix CAP / MCP 回调）

## 分支说明

| 分支 | 内容 | 状态 |
|---|---|---|
| **`rs`**（当前） | Rust 重构版，phyt-DNA 方法论治理 | **P6 生态联调进行中（M1.5 grpc+fixture 完成；统一 runtime loader + Security-1 权限门 + CLI-1 受控 CLI 2026-12-30）**（199 tests 通过） |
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
| 凭证标签流转 | ✅ | `identity_labels` 三传输层统一，明文凭证永不在 Tentacle 内存（Tuck 物理边缘注入） |
| 渐进式觅食 | ✅ | `ForagingEvaluator` 纯统计信息增益评估（0 Token），多维停止条件，中文 2-Gram 分词 |
| 已见熵布隆过滤器 | ✅ | 可选 `bloom` feature，对接 Callosum，跨会话免重复采集 |
| WASM 沙箱 | ✅ | wasmtime v26 + epoch_deadline 超时 + WASI preview1（stdout 捕获 + 文件系统权限） |
| JS 协程沙箱 | ✅ | rquickjs + worker 池（与 CPU 核心数绑定）+ 协变中断 + 内存限制 |
| 插件热插拔 | ✅ | 可选 `hot-reload` feature（默认不启用），文件系统监听，索引实时更新 |
| 动态共识适配 | ✅ | Standalone 终端确认 / Helix CAP / MCP 回调三模式 |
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

- **单一权限门（Security-1，2026-12-30）**：`tentacle_core::permission::PermissionGate` 是唯一权限决策点；stdio、HTTP（`/execute` + `/execute_stream`）、gRPC（`ExecuteTool` + `ExecuteToolStream`）、MCP `tools/call`、`RuntimeLoader`、`PluginLoader`、内置工具与沙箱库入口全部调用它。受支持 `unified-runtime` 路径上，无强制点的声明在副作用前具名拒绝：`network`（allowlist 属 Security-2）、`execute:true`、`max_memory_mb`/`max_cpu_time_ms`（配额接线属 Security-2）、非 WASM 的 `filesystem`；WASM `filesystem` 保留既有 preopen 强制；空权限纯计算继续允许。非法权限条目与空名 manifest 在加载/注册时拒绝；`PermissionDenied` 映射为 HTTP 403 JSON `code=PERMISSION_DENIED`、gRPC `Code::PermissionDenied`、MCP JSON-RPC error `-32003`（`data.code=PERMISSION_DENIED`）、stdio `permission denied:`。
- **信任层边界（ADR-0002 保持不变，ADR-0003 重申）**：信任层成员是操作者静态显式 opt-in；其 manifest `permissions` **不被检查/不强制**（权限门回执显式 `permissions_enforced=false`，且成员不是沙箱）。`targeted_scraper`（`NativeHttp`）在 Security-1 阶段一律于出网前拒绝，待 Security-2 allowlist 实现后放开。
- **禁止静默回落**：统一 runtime 不可用/加载失败/执行失败均返回具名错误（`runtime_unavailable`、`runtime_load_failed`、`runtime_js_sandbox` 等）并失败结束，不尝试 ProcessTool/Node 兜底；信任层在加载前静态判定，不是 loader 失败后的 fallback。
- **当前 fixtures 处置**：`calc`/`numbers`/`rate` 已迁移为沙箱 JS（`calc` 为纯 JS 算术，无 `python3` 依赖）；`weather`/`web_search`/`fs-mcp.*` 保持 legacy Node，仍可发现/索引，默认**具名拒绝**（仅显式 `--trust-layer <name>` 才走信任层）。
- **受控 CLI（CLI-1，2026-12-30，ADR-0004 Active）**：仅操作者显式 `--cli-config <PATH>` 才注册 `trust-layer` `ControlledCliTool`（`route=trust-layer`、`permissions_enforced=false`、`non_sandbox=true`）。**默认完全关闭**：环境变量、manifest、请求参数、loader 失败都不能启用/回落；配置非法或工具名冲突启动期 fail-closed（`exit(1)`），不启动传输服务。约束包括：静态命令 allowlist（program 必须是绝对路径可执行文件，拒绝 shell/代理 basename；argv 只接受整 token 占位符，绝不经 shell）、结构化请求 `{"command":"<alias>","args":{...}}`（`cwd`/`env`/`shell` 等未知字段或非法 argv 在 spawn 前具名拒绝）、子进程 cwd 固定配置的 `workspace_root` 且 `path_params` 拒绝逃逸/符号链接、`env_clear` 后仅 `env_allowlist`、超时与 stdout+stderr 合计输出上限、结构化 `ToolOutput`（exit_code/stdout/stderr/duration/trust-layer 标记）、每次调用 stderr 单行 JSON 审计（`[controlled-cli] audit ...`，敏感参数名脱敏、不记录 env 值）。它**不是沙箱**、**不强制 manifest permissions**；不宣称完成 SD-03/SD-05。
- **SD-03 / SD-05 仍 OPEN**：Security-1（SD-03 选项 C Phase 1）只关闭单一权限门/默认拒绝/传输一致性这一刀；完整 `network` allowlist、资源配额硬接线与 WASM 文件系统路径硬化（Security-2）、Critical 共识与 Tuck 调用方认证（SD-05）均未实现。CLI-1 只交付 trust-layer 受控 CLI（已验收，ADR-0004 Active），不等于 Security-2/SD-05。信任层不强制这些声明；`fs-mcp.*` 仍声明 `execute:false`/只读文件系统，其旧 Node 桥只有显式信任时才运行。
- 详见 `docs/decisions/ADR-0002-unified-plugin-runtime-and-trust-layer.md`、`docs/decisions/ADR-0003-permission-gate-default-deny-and-trust-layer-boundary.md`、`docs/decisions/ADR-0004-controlled-cli-trust-layer-boundary.md` 与 `docs/spec/safety.md`。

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
4. **动态共识适配层**：Standalone/Helix/MCP 三模式，独立模式不返回 503 ✅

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

# HTTP 模式
./target/release/tentacle --transport http --port 3000
# 端点: GET /v1/manifest, GET /metrics, POST /v1/tools/{name}/execute

# 指定插件目录
./target/release/tentacle --transport stdio --plugins-dir ./fixtures

# 旧 Node/外部执行体 fixtures 默认具名拒绝；只有显式登记才走信任层（审计日志可查；非沙箱）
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
