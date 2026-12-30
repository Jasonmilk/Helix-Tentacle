# 契约卷（spec/contract.md）
> **来源**：Tentacle 工程白皮书 v3.4 第三/四/五部分提炼
> **性质**：Tentacle 对外契约——传输层契约、凭证标签流转、身份流转流程
> **更新**：v1.1（P4-T3 生态对齐：三传输层契约细化 + MCP 扩展字段 + 参数 Schema 校验）

## 一、多传输层契约（T3）

同一套工具经三种传输层平等暴露，共享同一 `ToolRegistry`，无状态冲突。

| 传输层 | 端点/协议 | 适用 | identity_labels 传递 |
|---|---|---|---|
| **HTTP**（axum） | `GET /v1/manifest`（索引）、`GET /v1/tools/{name}/manifest`、`POST /v1/tools/{name}/execute`、`POST /v1/tools/{name}/execute_stream`（SSE） | 任何语言/平台远程调用 | 请求体 `identity_labels` 字段 |
| **gRPC**（tonic） | `TentacleService`：`ListManifests`/`GetManifest`/`ExecuteTool`/`ExecuteToolStream` | Anaphase 等内部生态 | `ExecuteToolRequest.identity_labels` map |
| **MCP**（JSON-RPC 2.0） | stdio：`initialize`/`tools/list`/`tools/call` | Claude Desktop、Codex 等通用生态 | `tools/call` 的 `_meta.identityLabels` 扩展字段 |

**HTTP 细节**：Bearer Token 认证、token bucket 限流、CORS、OpenAPI/Swagger、无状态（不维持会话，不存储凭证）。

**gRPC 细节**：proto 定义在 `crates/tentacle-transport-grpc/proto/tentacle.proto`，与 HTTP 端点语义对齐。`ExecuteToolStream` 简化为一次性输出 + `done=true`，完整流式在后续优化。

**MCP 细节**：手动实现 JSON-RPC 2.0 over stdio（而非 rmcp 框架），原因：rmcp 的 `#[tool_router]` 宏是编译时静态注册，不适合 Tentacle 的动态工具注册。MCP 协议版本 `2024-11-05`，支持 `tools` capability。

### 1.1 MCP 扩展字段（_meta）

MCP 协议标准的 `tools/call` 请求支持 `_meta` 扩展字段，Tentacle 利用此字段传递生态特定信息：

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "tools/call",
  "params": {
    "name": "targeted_scraper",
    "arguments": { "query": "test" },
    "_meta": {
      "identityLabels": {
        "weibo": "weibo_session_1"
      },
      "traceId": "trace-abc-123",
      "seenEntropyBloom": "<base64-encoded-bloom-filter>"
    }
  }
}
```

| 扩展字段 | 类型 | 说明 |
|---|---|---|
| `_meta.identityLabels` | map<string, string> | 凭证标签流转（四修正1），无意义标签，Tuck 物理注入明文凭证 |
| `_meta.traceId` | string | 分布式追踪 ID，透传至 ToolOutput |
| `_meta.seenEntropyBloom` | string | 已见熵布隆过滤器（四修正2），来自 Callosum，避免重复采集 |

### 1.2 参数 Schema 校验

所有传输层在执行工具前，校验 `arguments`/`params` 是否符合 Manifest 的 `parameters_schema`（JSON Schema 2020-12）。

**轻量级校验**（当前实现）：
- `required` 字段是否存在
- 字段类型是否匹配（`string`/`number`/`integer`/`boolean`/`object`/`array`）
- `integer` 是 `number` 的子类型

**校验失败**：返回 `isError: true`，错误信息包含字段名和期望类型。

**完整 JSON Schema 校验**（后续优化）：引入 `jsonschema` crate，支持 `enum`/`pattern`/`minimum`/`maximum`/`items` 等完整约束。

### 1.3 受控 CLI 工具契约（CLI-1，trust-layer，ADR-0004 Active）

仅当主二进制显式传入 `--cli-config <PATH>` 时，工具以配置的 `tool_name`（默认示例 `controlled_cli`）注册并可发现；未传时不存在，不因环境变量/manifest/请求/loader 失败出现或回落。

请求参数（严格 object，仅允许 `command` 和可选 `args`）：

```json
{ "command": "<allowlist alias>", "args": { "<placeholder>": "<string>" } }
```

- 未知顶层字段（`cwd`/`env`/`shell`/其它）→ `PermissionDenied`，具名 `cli_invalid_request[unexpected_param=...]`；未登记命令 → `cli_command_not_allowed[command=...]`；参数缺失/多余/非字符串/超过 `max_arg_bytes`/含 NUL → `cli_argv_invalid[...]`；`path_params` 绝对路径/`..`/符号链接逃逸/悬空链接 → `cli_workspace_escape[...]`。上述拒绝均在 spawn 前发生，经传输层映射为 HTTP 403 `code=PERMISSION_DENIED`、gRPC `Code::PermissionDenied`、MCP `-32003` `data.code=PERMISSION_DENIED`、stdio `permission denied:`。
- 执行成功或进程以非零退出码结束均返回 `ToolOutput.success`，`data` 字段：`command`、`exit_code`、`success`、`stdout`、`stderr`、`duration_ms`、`route="trust-layer"`、`permissions_enforced=false`、`non_sandbox=true`。超时/输出（stdout+stderr 合计）超限/启动失败返回 `ExecutionFailed` 具名 `cli_timeout[command=... timeout_ms=...]`、`cli_output_limit_exceeded[command=... stream=... limit_bytes=...]`、`cli_spawn_failed[command=...]`，按既有非权限错误语义传输（HTTP 500 等）。
- 每次调用向 stderr 写单行 JSON 审计 `[controlled-cli] audit ...`（allow/deny/error；含 tool/decision/command/argv/cwd/exit_code/duration_ms/route/permissions_enforced/non_sandbox/reason；敏感参数名值脱敏为 `<redacted>`，deny 时 argv 为 null；不写 env 值/完整请求 params/stdout/stderr 内容）。
- `ControlledCliTool` 的 `execution_surface` 为 `TrustLayer`，执行前经 `PermissionGate` 取得 `permissions_enforced=false` 回执；**不强制 manifest permissions、不是沙箱**。本契约不宣称完成 SD-03/SD-05。

### 1.4 能力强制错误契约（Security-2，ADR-0005 Active）

- **权限声明/目标拒绝**：`ToolError::PermissionDenied`，错误文本保留 `permission_denied[tool=...]` 及具名原因（`network_allowlist_required`、`invalid_permission_declaration[network]`、`unsupported_permission[...]`、`network_policy_denied[host_not_allowed|ip_literal_not_allowed|scheme_not_allowed|credentials_not_allowed|dns_resolved_to_disallowed_address|network_policy_redirect_denied[...]|http_status=403]`）；按 Security-1 四传输映射（HTTP 403 JSON `code=PERMISSION_DENIED`，gRPC `Code::PermissionDenied`，MCP `-32003`，stdio `permission denied:`）。
- **资源超限**：`ToolError::ExecutionFailed`，错误文本含 `resource_limit_exceeded[resource=memory limit_mb={mb}]` 或 `resource_limit_exceeded[resource=cpu_time limit_ms={ms}]`；非法 0/溢出声明在加载期 `NamedReject`（`invalid_permission_declaration[resources]`，执行时 `PermissionDenied`）。非权限错误传输语义：HTTP `/execute` 与 `/execute_stream` 均为 `500` JSON `{"error":"...具名文本..."}`（stream 不再返回空 SSE）；stdio `{"ok":false,"error":"执行失败: ..."}`；gRPC `Internal` 含 `execution failed: ...`；MCP `tool_error` 含具名文本。
- **适用边界**：仅 `targeted_scraper` 的 `NativeHttp` allowlist、WASM preopen 文件系统与 WASM/JS `max_memory_mb`/`max_cpu_time_ms`；trust-layer 成员仍不检查/不强制 `permissions`，不是沙箱；不做 OS 沙箱，SD-03 未全部关闭，SD-05 OPEN。

## 二、凭证标签流转契约（T05，四修正 1）

### 2.1 请求契约
```json
POST /v1/tools/execute
{
  "tool": "targeted_scraper",
  "params": { ... },
  "identity_labels": { "weibo": "weibo_user_session_1" }
}
```
**禁止**明文 `credentials` 字段。Tentacle 出网强制携带 `X-Identity-Label` 头。

> 三传输层统一流转流程见 §3.3。

### 2.2 宿主代签
沙箱内 `host_sign(payload)` → 宿主验证链：
1. `Manifest.requires_external_signer == true`
2. `payload.target_domain ∈ allowed_signing_domains`
3. 频率 < `rate_limit_per_minute`
→ 代理外部 KMS/MPC → 签名返回沙箱。**私钥永不进入 Tentacle 进程。**

## 三、Anaphase 生态适配契约

Tentacle 对齐 Anaphase（gRPC）：说明书自动转 CAP 快照；共识 Helix 模式桥接 CAP 服务。

**对齐链**：Helix-Tentacle → Anaphase-Helix → Helix-Mind。

### 3.1 gRPC 契约对齐

Tentacle 的 gRPC 服务（`TentacleService`）与 Anaphase-Helix 的 gRPC 客户端契约对齐：

| Tentacle RPC | Anaphase 调用场景 | 语义 |
|---|---|---|
| `ListManifests` | Anaphase 启动时扫描可用工具 | 渐进披露，只返回名称+描述+版本+安全等级 |
| `GetManifest` | Anaphase 决定调用某工具前获取完整说明书 | 含 parameters_schema，用于参数校验 |
| `ExecuteTool` | Anaphase 编排执行工具 | 一次性返回结果，含 stop_reason（觅食终止） |
| `ExecuteToolStream` | Anaphase 需要流式输出（如渐进式觅食） | 流式返回结果 chunk |

### 3.2 CI-144 语义对齐

Tentacle 的 gRPC 传输层语义与 CI-144（生态血液语言）对齐：

| CI-144 层 | Tentacle 对应 | 说明 |
|---|---|---|
| **INTENT-7**（意图语义） | `ExecuteToolRequest.tool` + `params` | 工具名即意图动词，params 即意图参数 |
| **CAPABILITY-13**（能力认证） | Manifest `security_level` + `permissions` | 工具能力声明，Anaphase 据此决定是否需要 HITL；Security-1（2026-12-30）起 Tentacle 在受支持执行路径按声明过单一权限门（无强制点的非空声明具名拒绝；trust-layer 成员含 CLI-1 `ControlledCliTool` 不强制 `permissions`，SD-03 未全部关闭） |
| **BIND-19**（传输绑定） | gRPC 二进制帧（生产环境）/ JSON（调试） | 双模通信，二进制极致节能，JSON 白盒可观测 |
| **INTENT-7-SECURE**（安全层） | `identity_labels` + Tuck 物理注入 | 凭证标签流转，明文凭证永不进入 Tentacle 内存 |

**CI-144 v2.0 PAL（物理锚定层）**：待冻结后自然接入，Tentacle 的 gRPC 帧头将携带 PAL 元数据（Modality/Risk-Level/Override-Flag），Anaphase 和 Tuck 可在不解析载荷的情况下读取元数据。

### 3.3 凭证标签流转（三传输层统一）

所有传输层统一使用 `identity_labels`（无意义标签），禁止明文凭证：

| 传输层 | 字段位置 | 示例 |
|---|---|---|
| HTTP | 请求体 `identity_labels` | `{"identity_labels": {"weibo": "weibo_session_1"}}` |
| gRPC | `ExecuteToolRequest.identity_labels` map | `identity_labels: {"weibo": "weibo_session_1"}` |
| MCP | `tools/call` 的 `_meta.identityLabels` | `"_meta": {"identityLabels": {"weibo": "weibo_session_1"}}` |

**统一流转流程**：
1. 调用者提供 `identity_labels`（无意义标签）
2. Tentacle 验证标签与 Manifest `requires_identity` 匹配
3. 沙箱出网请求强制 `X-Identity-Label` 头
4. **Helix 模式**：Tuck（127.0.0.1:9000）拦截标签 → 物理保密柜注入真实凭证 → 发公网
5. **独立模式**：本地沙箱注入调用者提供凭证（用户自担）
6. 审计日志脱敏敏感字段

## 四、标准错误码

| 错误码 | 含义 |
|---|---|
| `503 Consensus Unavailable` | 外部共识不可达（仅 Helix 模式拒绝 Critical） |
| `403 Identity Required` | 需要身份凭证但未提供标签 |
| `403 Permission Denied` | 越权/未声明或被拒能力（`ToolError::PermissionDenied`）；映射见下；trust-layer 显式 opt-in 成员不强制 `permissions` |
| `403 Integrity Mismatch` | Manifest 哈希不匹配 |
| `408 Execution Timeout` | 工具超时被强制终止 |
| `429 Rate Limited` | 调用超限流 |
| `400 Invalid Manifest` | Manifest 格式错误 |

> **PermissionDenied 的传输映射（Security-1，实际行为）**：
> - stdio：`{"ok":false,"error":"permission denied: ..."}`（不退化为普通执行失败）
> - HTTP `/v1/tools/{name}/execute` 与 `/execute_stream`：HTTP `403`，JSON `{"error":"permission denied","code":"PERMISSION_DENIED","detail":"..."}`（流式同样在开始前返回 403）
> - gRPC `ExecuteTool` 与 `ExecuteToolStream`：`google.rpc.Code.PERMISSION_DENIED`（`tonic::Code::PermissionDenied`），消息 `permission denied: ...`
> - MCP `tools/call`：JSON-RPC error `code=-32003`，`message="permission denied: ..."`，`data.code="PERMISSION_DENIED"`
>
> CLI-1 受控 CLI 的 allowlist/参数/路径拒绝同样返回 `PermissionDenied` 并复用上述四传输映射；其超时/输出上限/启动失败为 `ExecutionFailed`，按既有非权限错误传输语义。
>
> 其它工具错误仍按既有传输语义（HTTP `/execute` 与 `/execute_stream` 均 500 JSON 且保留 `e.to_string()` 具名文本 [Security-2 起 stream 不再空 SSE]；gRPC Internal 含具名文本；MCP `tool_error` result 含具名文本；stdio `执行失败: ...`）。SD-03 未全部关闭、SD-05 仍 OPEN；本表不表示 Critical 共识已强制。

> **觅食终止**（`LowInformationGain`/`MaxPagesReached`/`ZeroGainStreak`）不视为错误——单步 200 OK + `stop_reason` 元数据；流式正常关闭 SSE 连接。

---

*《契约卷》完。*
