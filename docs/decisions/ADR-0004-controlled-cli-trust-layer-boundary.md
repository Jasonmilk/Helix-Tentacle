# ADR-0004：受控 CLI 的 trust-layer 边界与最小约束（CLI-1）

## 状态

**Active**（2026-12-30，db-agent 提议；lead 验收通过。仅记录 CLI-1 实现；不修改 ADR-0002/ADR-0003 的已签约定，不宣称关闭 SD-03 或 SD-05）

## 背景

- Security-1 / ADR-0003 已验收合入 `rs@a47217a`：单一权限门覆盖受支持路径；`trust-layer` 保持“操作者显式 opt-in、静态、具名、可审计、无自动回落，且不是沙箱/不强制 manifest permissions”的边界。
- CLI-1 依据该边界交付一个**受控 trust-layer CLI**：不是通用 shell，不是默认 `ProcessTool`，不由 manifest、调用参数、环境变量或 loader 失败自动启用/回落。

## 决策

1. **显式启用，默认不存在**：
   - 主二进制新增唯一开关 `--cli-config <PATH>`。未提供时 `ControlledCliTool` 不构造、不注册，`/v1/manifest` 不可发现、执行返回 not found，且不读取任何环境变量作为开关。
   - 配置解析、校验或注册失败（含与插件工具同名冲突）时进程 `exit(1)`，不启动传输服务、不回落 legacy/ProcessTool。
2. **静态 allowlist 与结构化 argv**：
   - 配置 schema（严格 JSON，拒绝未知字段）：`tool_name`、`description`、`workspace_root`（绝对路径、目录、canonicalize）、`timeout_ms`（1..=60000）、`max_output_bytes`（1..=1_048_576，stdout+stderr 合计预算）、`max_arg_bytes`（1..=65536）、`env_allowlist`（环境变量名，不允许 `*`）、`commands[]`（`name` 唯一别名、`program`、`argv` 模板、`path_params`）。
   - `program` 必须是绝对路径、存在、普通文件、Unix 可执行，canonicalize 后 basename 拒绝 `sh/bash/zsh/dash/ksh/fish/csh/tcsh/cmd/powershell/pwsh/env/xargs/sudo/su/doas` 等 shell/代理程序。
   - `argv` 模板只允许字面 token 与整 token 占位符 `{name}`（不允许混合模板/隐式拆分）；请求 `params = {"command":"<alias>","args":{"<name>":"<string>"}}`，未知顶层字段（包括 `cwd`/`env`/`shell`/`timeout_ms`）与多余/缺失/非字符串/超长/NUL 参数均在 spawn 前具名拒绝（`ToolError::PermissionDenied`）。
   - 模板替换直接作为独立 argv 元素传给 `Command::args`；**不经 shell、不做引号/展开/ glob/变量替换**。带 shell 元字符的值只能作为字面 argv（如 `/bin/echo` 原样输出，不产生注入副作用），而 shell 解释器配置本身在加载期拒绝。
3. **路径与 cwd 约束**：
   - 子进程 `current_dir` 固定为配置时 canonicalize 的 `workspace_root`；请求不能传 cwd。
   - `path_params` 中的占位符按工作区相对路径校验：拒绝绝对路径、`..`/根/前缀组件、空路径、控制字符、悬空符号链接，以及 canonicalize 后逃出 workspace_root 的符号链接；通过后传递工作区内规范化绝对路径。
   - 未列入 `path_params` 的参数按普通字符串原样传递；若操作者把路径参数漏标，子进程按其宿主权限处理该路径——这是 trust-layer 配置责任，不是沙箱保证。
4. **最小运行约束**：
   - 子进程 `stdin = null`；`.env_clear()` 后仅传递 `env_allowlist` 中宿主存在的变量（不继承 `PATH`/`HOME`/凭据等全量环境）；`stdout`/`stderr` piped 有界读取；超时轮询 `try_wait`，到期 `kill`；输出合计超过 `max_output_bytes` 立即终止并具名失败。超时/超限/启动失败返回具名 `cli_timeout[...]` / `cli_output_limit_exceeded[...]` / `cli_spawn_failed[...]`（`ToolError::ExecutionFailed`）。
   - 正常完成（含非零退出码）返回结构化 `ToolOutput.success`：`command`、`exit_code`、`success`、`stdout`、`stderr`、`duration_ms`、`route:"trust-layer"`、`permissions_enforced:false`、`non_sandbox:true`。
5. **信任层与权限门诚实标注**：
   - `ControlledCliTool::execution_surface()` 为 `ExecutionSurface::TrustLayer`，`execute` 复用 `PermissionGate::authorize` 取得 `permissions_enforced=false` 回执；合成 manifest 声明 `permissions.execute = true` 仅作事实声明，**trust-layer 不检查/不强制 manifest permissions**；所有传输仍走既有 `execute_authorized` 单一门，无手写绕过分支。
   - 每次调用（allow/deny/error）向 stderr 写单行 JSON 审计：`[controlled-cli] audit {...}`，含 `tool`、`decision`、`command`、`argv`（成功/执行错误时；敏感参数名值替换为 `"<redacted>"`；拒绝时 `null`）、`cwd`、`exit_code`、`duration_ms`、`route=trust-layer`、`permissions_enforced=false`、`non_sandbox=true`、`reason`。不写 env 值或完整请求 params。
6. **范围**：不做网络/文件系统/资源配额强制，不做 OS 沙箱，不恢复默认 ProcessTool，不改 Anaphase/其它仓/默认 runtime/旧内核，不实现 SD-05，不关闭 SD-03。

## 后果与风险

- 显式 opt-in 后，被登记的 `program` 仍拥有宿主进程能力（可访问网络/文件/派生进程，除非程序自身限制）；本工具只约束入口 allowlist、argv 传递、cwd、env、超时与输出上限，**不是沙箱，也不受 manifest permissions 强制**。若 Accountable 要求 CLI 受权限强制，必须改走选项 A/OS 级沙箱。
- 超时/输出超限只保证终止并回收直接子进程；若登记程序自行 daemonize/派生孙进程，孙进程可能继续运行或持有管道（trust-layer 边界，操作者应只登记受信程序）。
- 审计脱敏按参数名敏感标记（secret/token/password/passwd/api_key/apikey/authorization/cookie/credential/private_key）；操作者不得把凭据放进静态 config 字面量，敏感动态参数应使用符合标记的占位符名或不要放入 argv。
- 模板不支持 `--flag={value}` 混合形式（只允许整 token 占位符）；操作者需在配置中拆成独立 token 或字面量。
- 既有编译 warning、SD-03 后续项（Security-2）与 SD-05 仍不在本单；本 ADR 已验收并置为 Active。

## 验证

- 单元测试：`cargo test -p tentacle-tools controlled_cli`（配置拒绝 shell/未知字段/非法模板/通配 env；无 shell 展开；拒绝路径逃逸；超时/输出上限；审计脱敏标记）。
- 真实主二进制 E2E：`cargo test -p tentacle --test controlled_cli_e2e`（默认关闭 stdio+HTTP 无发现/无 canary；显式启用 allowlist 成功；未登记/非法 argv/cwd/env/路径逃逸/超时/输出上限；env allowlist；审计字段与脱敏；shell program 配置 fail-closed）。
- 证据与红队记录：CLI-1 交付报告与本地 `evidence/cli-1/`（不随仓提交）。