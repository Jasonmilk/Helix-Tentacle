//! Critical 人类带外批准、停止态与持久化审批账本（SD-05）。
//!
//! 边界：
//! - Critical 判定 = 操作者本地静态策略列出的工具 ∪ manifest `SecurityLevel::Critical`；
//!   manifest 只能升级，策略不能降级；策略由服务器启动时加载，请求不可修改。
//! - 批准根只有一个：本机操作者终端通过独立本地 Unix socket 发送批准命令
//!   （由 `tentacle-operator` 在真实 TTY 中操作）；服务器/HTTP/gRPC/MCP/工具参数没有批准 API。
//! - 审批状态与 freeze 状态持久化在 `security-state-dir` 下，位于模型上下文之外；
//!   状态文件损坏/不可读时 fail-closed。
//! - AllowedOnce：批准只执行一次，绑定 tool + 已认证 caller + 规范化动作指纹 + request_id + expiry；
//!   单次消费在锁内完成并持久化。

use crate::caller_auth::sha256_secret_hex;
use crate::error::ToolError;
use crate::manifest::SecurityLevel;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const FREEZE_FILE: &str = "freeze.json";
pub const LEDGER_FILE: &str = "approvals.json";
pub const AUDIT_FILE: &str = "audit.jsonl";
pub const OPERATOR_SOCKET_FILE: &str = "operator.sock";
const SCHEMA_VERSION: u32 = 1;
const MAX_FREEZE_FILE_BYTES: usize = 64 * 1024;
const MAX_LEDGER_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_POLICY_FILE_BYTES: usize = 256 * 1024;
const MAX_POLICY_ENTRIES: usize = 64;
const MAX_TERMINAL_ENTRIES: usize = 256;
const MAX_HANDLE_LEN: usize = 256;
const MAX_OPERATOR_REASON_CHARS: usize = 200;
const MIN_TTL_MS: u64 = 1;
const MAX_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_PENDING_QUEUE: usize = 1024;

static UNIQUE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Critical 工具类别：刻意保持极小，只覆盖不可逆/高破坏/权限安全边界/敏感外发/动钱。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriticalCategory {
    Irreversible,
    HighDestruction,
    PermissionOrSecurityBoundary,
    SensitiveExternal,
    Money,
}

impl CriticalCategory {
    pub fn label(&self) -> &'static str {
        match self {
            CriticalCategory::Irreversible => "irreversible",
            CriticalCategory::HighDestruction => "high_destruction",
            CriticalCategory::PermissionOrSecurityBoundary => "permission_or_security_boundary",
            CriticalCategory::SensitiveExternal => "sensitive_external",
            CriticalCategory::Money => "money",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CriticalToolEntry {
    pub tool: String,
    pub category: CriticalCategory,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CriticalPolicyFile {
    critical_tools: Vec<CriticalToolEntry>,
}

/// 操作者本地静态 Critical 策略（只可升级，不可降级 manifest Critical）。
#[derive(Debug, Clone, Default)]
pub struct CriticalPolicy {
    entries: HashMap<String, CriticalToolEntry>,
}

impl CriticalPolicy {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let meta = fs::metadata(path)
            .map_err(|e| format!("critical_policy_unreadable[path={}]: {e}", path.display()))?;
        if meta.len() as usize > MAX_POLICY_FILE_BYTES {
            return Err(format!(
                "critical_policy_too_large[path={}]: 超过 {} 字节",
                path.display(),
                MAX_POLICY_FILE_BYTES
            ));
        }
        let content = fs::read_to_string(path)
            .map_err(|e| format!("critical_policy_unreadable[path={}]: {e}", path.display()))?;
        Self::from_json_str(&content)
    }

    pub fn from_json_str(content: &str) -> Result<Self, String> {
        let file: CriticalPolicyFile = serde_json::from_str(content)
            .map_err(|e| format!("invalid_critical_policy[json]: {e}"))?;
        if file.critical_tools.len() > MAX_POLICY_ENTRIES {
            return Err(format!(
                "invalid_critical_policy[count={}]: Critical 集合必须极小，最多 {} 项",
                file.critical_tools.len(),
                MAX_POLICY_ENTRIES
            ));
        }
        let mut entries = HashMap::new();
        for entry in file.critical_tools {
            validate_policy_tool_name(&entry.tool)?;
            if entry.reason.trim().is_empty()
                || entry.reason.chars().count() > 256
                || entry.reason.chars().any(|c| c.is_control())
            {
                return Err(format!(
                    "invalid_critical_policy[tool={}]: reason 必须为 1..=256 字符且无控制字符",
                    entry.tool
                ));
            }
            if entries.insert(entry.tool.clone(), entry).is_some() {
                return Err("invalid_critical_policy[duplicate_tool]: 工具重复".to_string());
            }
        }
        Ok(Self { entries })
    }

    /// 有效 Critical 原因：manifest Critical 优先；否则查操作者静态策略。
    /// 策略永远不能把 manifest Critical 降级为普通。
    pub fn effective_reason(&self, tool: &str, manifest_level: SecurityLevel) -> Option<String> {
        if matches!(manifest_level, SecurityLevel::Critical) {
            return Some("manifest_critical".to_string());
        }
        self.entries.get(tool).map(|entry| {
            format!(
                "operator_policy[category={} reason={}]",
                entry.category.label(),
                entry.reason
            )
        })
    }
}

fn validate_policy_tool_name(tool: &str) -> Result<(), String> {
    if !(1..=64).contains(&tool.len())
        || !tool
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "invalid_critical_policy[tool={}]: 工具名必须为 1..=64 且匹配 [A-Za-z0-9._-]",
            tool
        ));
    }
    Ok(())
}

/// 已认证调用方身份（由传输层认证或本地通道产生；调用方字段不可自报）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerIdentity {
    pub channel: String,
    pub principal: String,
    pub key_id: Option<String>,
}

impl CallerIdentity {
    pub fn http(auth: &crate::caller_auth::AuthenticatedCaller) -> Self {
        Self {
            channel: "http".to_string(),
            principal: auth.principal.clone(),
            key_id: Some(auth.key_id.clone()),
        }
    }

    pub fn grpc(auth: &crate::caller_auth::AuthenticatedCaller) -> Self {
        Self {
            channel: "grpc".to_string(),
            principal: auth.principal.clone(),
            key_id: Some(auth.key_id.clone()),
        }
    }

    /// stdio 是本机父进程启动的本地通道（本地父子信任边界，不经过网络认证）。
    pub fn stdio() -> Self {
        Self {
            channel: "stdio".to_string(),
            principal: "local-parent".to_string(),
            key_id: None,
        }
    }

    /// MCP stdio 同样是本机父进程启动通道；若未来暴露网络 MCP 入口必须另行认证。
    pub fn mcp_stdio() -> Self {
        Self {
            channel: "mcp-stdio".to_string(),
            principal: "local-parent".to_string(),
            key_id: None,
        }
    }

    /// 直接库调用（无传输层）；不授予任何网络准入口。
    pub fn direct() -> Self {
        Self {
            channel: "direct".to_string(),
            principal: "local-direct".to_string(),
            key_id: None,
        }
    }

    pub fn bound_string(&self) -> String {
        format!(
            "channel={};principal={};key_id={}",
            self.channel,
            self.principal,
            self.key_id.as_deref().unwrap_or("-")
        )
    }
}

/// 确定性规范化 JSON：对象键按字节序排序、紧凑输出、不插入额外空白。
/// 同一 JSON 语义树产生唯一字符串，用于审批动作指纹和审批卡展示。
pub fn canonicalize_params(value: &serde_json::Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(n) => out.push_str(&n.to_string()),
        serde_json::Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()))
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()));
                out.push(':');
                if let Some(v) = map.get(*key) {
                    write_canonical(v, out);
                }
            }
            out.push('}');
        }
    }
}

pub fn action_fingerprint(
    tool: &str,
    caller: &CallerIdentity,
    params: &serde_json::Value,
) -> String {
    let canonical = canonicalize_params(params);
    let mut hasher = Sha256::new();
    hasher.update(b"tentacle-sd05-action-v1\0");
    hasher.update(tool.as_bytes());
    hasher.update(b"\0");
    hasher.update(caller.bound_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(canonical.as_bytes());
    hex::encode(hasher.finalize())
}

/// 待批准句柄（机器可读）；仅用于原调用方在操作者批准后单次 resume。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalChallenge {
    pub request_id: String,
    pub handle: String,
    pub expires_at_ms: u64,
    pub action_fingerprint: String,
    pub tool: String,
    pub critical_reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ApprovalStatus {
    Pending,
    Approved,
    Denied,
    Consumed,
    Expired,
    Revoked,
    InvalidatedRestart,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalEntry {
    request_id: String,
    handle_sha256: String,
    tool: String,
    caller_channel: String,
    caller_principal: String,
    caller_key_id: Option<String>,
    caller_bound: String,
    action_fingerprint: String,
    canonical_params: String,
    critical_reason: String,
    created_at_ms: u64,
    expires_at_ms: u64,
    status: ApprovalStatus,
    operator: Option<String>,
    decided_at_ms: Option<u64>,
    consumed_at_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerFile {
    schema_version: u32,
    entries: Vec<ApprovalEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FreezeFile {
    schema_version: u32,
    frozen: bool,
    updated_at_ms: u64,
    reason: String,
}

/// 操作者终端展示的待批卡片（确定性代码生成，不含任何模型起草摘要）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorPendingView {
    pub request_id: String,
    pub tool: String,
    pub caller: String,
    pub action_fingerprint: String,
    pub critical_reason: String,
    pub expires_at_ms: u64,
    pub normalized_params: String,
    pub card: String,
}

#[derive(Debug, Clone)]
pub struct OperatorSnapshot {
    pub frozen: Result<bool, String>,
    pub pending: Vec<OperatorPendingView>,
}

struct RuntimeInner {
    entries: HashMap<String, ApprovalEntry>,
    live_handles: HashMap<String, String>,
    ledger_corrupt: Option<String>,
}

impl RuntimeInner {
    fn new(entries: Vec<ApprovalEntry>, ledger_corrupt: Option<String>) -> Self {
        let mut map = HashMap::new();
        for entry in entries {
            map.insert(entry.request_id.clone(), entry);
        }
        Self {
            entries: map,
            live_handles: HashMap::new(),
            ledger_corrupt,
        }
    }
}

/// 持久化 Critical 审批与停止态运行时。
pub struct SecurityRuntime {
    state_dir: PathBuf,
    policy: CriticalPolicy,
    ttl_ms: u64,
    max_pending: usize,
    max_pending_per_caller: usize,
    inner: Mutex<RuntimeInner>,
}

impl SecurityRuntime {
    pub fn open(
        state_dir: impl AsRef<Path>,
        policy: CriticalPolicy,
        ttl_ms: u64,
        max_pending: usize,
        max_pending_per_caller: usize,
    ) -> Result<Self, String> {
        if !(MIN_TTL_MS..=MAX_TTL_MS).contains(&ttl_ms) {
            return Err(format!(
                "invalid_security_config[approval_ttl_ms={}]: 必须在 {}..={}",
                ttl_ms, MIN_TTL_MS, MAX_TTL_MS
            ));
        }
        if max_pending == 0 || max_pending > MAX_PENDING_QUEUE {
            return Err(format!(
                "invalid_security_config[approval_max_pending={}]: 必须在 1..={}",
                max_pending, MAX_PENDING_QUEUE
            ));
        }
        if max_pending_per_caller == 0 || max_pending_per_caller > max_pending {
            return Err(format!(
                "invalid_security_config[approval_max_per_caller={}]: 必须在 1..={}",
                max_pending_per_caller, max_pending
            ));
        }
        let raw_dir = state_dir.as_ref();
        if raw_dir.exists() && !raw_dir.is_dir() {
            return Err(format!(
                "security_state_dir_not_directory[path={}]: 必须是目录",
                raw_dir.display()
            ));
        }
        fs::create_dir_all(raw_dir).map_err(|e| {
            format!(
                "security_state_dir_unwritable[path={}]: {e}",
                raw_dir.display()
            )
        })?;
        let dir = fs::canonicalize(raw_dir).map_err(|e| {
            format!(
                "security_state_dir_unresolvable[path={}]: {e}",
                raw_dir.display()
            )
        })?;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));

        let freeze_path = dir.join(FREEZE_FILE);
        if !freeze_path.exists() {
            let initial = FreezeFile {
                schema_version: SCHEMA_VERSION,
                frozen: false,
                updated_at_ms: unix_now_ms(),
                reason: "initialized".to_string(),
            };
            let data = serde_json::to_string_pretty(&initial)
                .map_err(|e| format!("freeze_init_failed: {e}"))?;
            write_atomic(&freeze_path, data.as_bytes(), 0o600)
                .map_err(|e| format!("freeze_init_failed[path={}]: {e}", freeze_path.display()))?;
        }

        // 读取已有 ledger；缺失则初始化；损坏则记录 fail-closed 标记但保留损坏文件。
        let ledger_path = dir.join(LEDGER_FILE);
        let (entries, ledger_corrupt, need_write) = if ledger_path.exists() {
            match read_ledger_file(&ledger_path) {
                Ok(mut entries) => {
                    let mut changed = false;
                    for entry in &mut entries {
                        if matches!(
                            entry.status,
                            ApprovalStatus::Pending | ApprovalStatus::Approved
                        ) {
                            entry.status = ApprovalStatus::InvalidatedRestart;
                            changed = true;
                        }
                    }
                    (entries, None, changed)
                }
                Err(reason) => (Vec::new(), Some(reason), false),
            }
        } else {
            (Vec::new(), None, true)
        };
        let mut inner = RuntimeInner::new(entries, ledger_corrupt);
        if need_write && inner.ledger_corrupt.is_none() {
            if let Err(reason) = write_ledger_entries(&ledger_path, &inner.entries) {
                inner.ledger_corrupt = Some(reason);
            }
        }
        Ok(Self {
            state_dir: dir,
            policy,
            ttl_ms,
            max_pending,
            max_pending_per_caller,
            inner: Mutex::new(inner),
        })
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn policy(&self) -> &CriticalPolicy {
        &self.policy
    }

    pub fn ttl_ms(&self) -> u64 {
        self.ttl_ms
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RuntimeInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 读取持久 freeze 状态；文件缺失/不可读/损坏一律 fail-closed。
    pub fn check_frozen(&self) -> Result<(), ToolError> {
        let _guard = self.lock_inner();
        match read_freeze_file(&self.state_dir.join(FREEZE_FILE)) {
            Ok(state) if state.frozen => Err(ToolError::ExecutionFrozen(format!(
                "execution_frozen[operator_freeze=true updated_at_ms={} reason={}]",
                state.updated_at_ms, state.reason
            ))),
            Ok(_) => Ok(()),
            Err(reason) => Err(ToolError::SecurityStateUnavailable(format!(
                "security_state_unavailable[reason={}]",
                reason
            ))),
        }
    }

    /// 设置/清除持久 freeze；仅应由本机操作者终端通道调用。
    pub fn set_frozen(&self, frozen: bool, reason: &str) -> Result<(), String> {
        let mut guard = self.lock_inner();
        let sanitized = sanitize_reason(
            reason,
            if frozen {
                "operator_freeze"
            } else {
                "operator_unfreeze"
            },
        );
        let state = FreezeFile {
            schema_version: SCHEMA_VERSION,
            frozen,
            updated_at_ms: unix_now_ms(),
            reason: sanitized.clone(),
        };
        let data = serde_json::to_string_pretty(&state)
            .map_err(|e| format!("freeze_serialize_failed: {e}"))?;
        write_atomic(&self.state_dir.join(FREEZE_FILE), data.as_bytes(), 0o600)
            .map_err(|e| format!("freeze_write_failed: {e}"))?;
        if frozen {
            let now = unix_now_ms();
            let mut changed = false;
            for entry in guard.entries.values_mut() {
                if matches!(
                    entry.status,
                    ApprovalStatus::Pending | ApprovalStatus::Approved
                ) {
                    entry.status = ApprovalStatus::Revoked;
                    entry.decided_at_ms = Some(now);
                    entry.operator = Some("local-operator-tty(freeze)".to_string());
                    changed = true;
                }
            }
            if changed && guard.ledger_corrupt.is_none() {
                if let Err(reason) =
                    write_ledger_entries(&self.state_dir.join(LEDGER_FILE), &guard.entries)
                {
                    guard.ledger_corrupt = Some(reason);
                }
            }
        }
        self.append_audit(
            if frozen {
                "freeze_set"
            } else {
                "freeze_cleared"
            },
            "",
            "",
            "",
            "",
            Some(&sanitized),
        );
        Ok(())
    }

    /// 清理过期条目并返回 pending 视图（供操作者终端）。
    pub fn operator_snapshot(&self) -> OperatorSnapshot {
        let mut guard = self.lock_inner();
        let now = unix_now_ms();
        let mut changed = false;
        for entry in guard.entries.values_mut() {
            if matches!(
                entry.status,
                ApprovalStatus::Pending | ApprovalStatus::Approved
            ) && now >= entry.expires_at_ms
            {
                entry.status = ApprovalStatus::Expired;
                entry.decided_at_ms = Some(now);
                changed = true;
            }
        }
        if changed {
            self.prune_and_persist_locked(&mut guard);
        }
        let pending = collect_pending_views(&guard, now);
        drop(guard);
        let frozen = read_freeze_file(&self.state_dir.join(FREEZE_FILE)).map(|f| f.frozen);
        OperatorSnapshot { frozen, pending }
    }

    pub fn pending_views(&self) -> Vec<OperatorPendingView> {
        self.operator_snapshot().pending
    }

    /// 为 Critical 调用创建（或去重返回）待批请求；不执行任何工具副作用。
    pub fn create_or_get_pending(
        &self,
        tool: &str,
        caller: &CallerIdentity,
        params: &serde_json::Value,
        critical_reason: &str,
    ) -> Result<ApprovalChallenge, ToolError> {
        let mut guard = self.lock_inner();
        self.ensure_not_frozen_for_approval_locked(&mut guard)?;
        if let Some(reason) = guard.ledger_corrupt.clone() {
            return Err(ToolError::ApprovalUnavailable(format!(
                "approval_unavailable[reason=approval_state_corrupt]: {reason}"
            )));
        }
        let now = unix_now_ms();
        self.expire_entries_locked(&mut guard, now);

        let canonical = canonicalize_params(params);
        let fingerprint = action_fingerprint(tool, caller, params);
        let caller_bound = caller.bound_string();

        // 去重：同 tool + caller + 规范化动作的未过期待批请求返回同一句柄（不新建、不重复占名额）。
        let existing = guard
            .entries
            .values()
            .find(|e| {
                e.status == ApprovalStatus::Pending
                    && e.expires_at_ms > now
                    && e.tool == tool
                    && e.caller_bound == caller_bound
                    && e.action_fingerprint == fingerprint
            })
            .and_then(|e| {
                guard
                    .live_handles
                    .get(&e.request_id)
                    .map(|h| challenge_from_entry(e, h))
            });
        if let Some(challenge) = existing {
            return Ok(challenge);
        }

        let total_pending = guard
            .entries
            .values()
            .filter(|e| e.status == ApprovalStatus::Pending && e.expires_at_ms > now)
            .count();
        if total_pending >= self.max_pending {
            return Err(ToolError::ApprovalDenied(format!(
                "approval_queue_full[max_pending={}]: 待批队列已满，拒绝新建待批请求",
                self.max_pending
            )));
        }
        let caller_pending = guard
            .entries
            .values()
            .filter(|e| {
                e.status == ApprovalStatus::Pending
                    && e.expires_at_ms > now
                    && e.caller_bound == caller_bound
            })
            .count();
        if caller_pending >= self.max_pending_per_caller {
            return Err(ToolError::ApprovalDenied(format!(
                "approval_rate_limited[caller_pending_limit={}]: 同一调用方待批请求过多",
                self.max_pending_per_caller
            )));
        }

        let request_id = self.generate_request_id(&guard)?;
        let secret_bytes = random_bytes(24).map_err(|e| {
            ToolError::ApprovalUnavailable(format!("approval_unavailable[reason=rng_failed]: {e}"))
        })?;
        let handle = format!("apv_{}.{}", request_id, hex::encode(secret_bytes));
        let handle_sha256 = sha256_secret_hex(&handle);
        let expires_at_ms = now.saturating_add(self.ttl_ms);
        let entry = ApprovalEntry {
            request_id: request_id.clone(),
            handle_sha256,
            tool: tool.to_string(),
            caller_channel: caller.channel.clone(),
            caller_principal: caller.principal.clone(),
            caller_key_id: caller.key_id.clone(),
            caller_bound: caller_bound.clone(),
            action_fingerprint: fingerprint.clone(),
            canonical_params: canonical,
            critical_reason: critical_reason.to_string(),
            created_at_ms: now,
            expires_at_ms,
            status: ApprovalStatus::Pending,
            operator: None,
            decided_at_ms: None,
            consumed_at_ms: None,
        };
        let challenge = challenge_from_entry(&entry, &handle);
        guard.entries.insert(request_id.clone(), entry);
        guard.live_handles.insert(request_id.clone(), handle);
        self.prune_terminal_entries_locked(&mut guard);
        if let Err(reason) = self.persist_ledger_locked(&mut guard) {
            guard.entries.remove(&request_id);
            guard.live_handles.remove(&request_id);
            return Err(ToolError::ApprovalUnavailable(format!(
                "approval_unavailable[reason=approval_state_write_failed]: {reason}"
            )));
        }
        self.append_audit(
            "pending_created",
            &request_id,
            tool,
            &caller_bound,
            &fingerprint,
            None,
        );
        Ok(challenge)
    }

    /// 原调用方持句柄 resume：校验绑定并单次消费已批准请求；并发安全。
    pub fn resume_and_consume(
        &self,
        tool: &str,
        caller: &CallerIdentity,
        params: &serde_json::Value,
        handle: &str,
    ) -> Result<(), ToolError> {
        let mut guard = self.lock_inner();
        self.ensure_not_frozen_for_approval_locked(&mut guard)?;
        if let Some(reason) = guard.ledger_corrupt.clone() {
            return Err(ToolError::ApprovalUnavailable(format!(
                "approval_unavailable[reason=approval_state_corrupt]: {reason}"
            )));
        }
        let now = unix_now_ms();
        self.expire_entries_locked(&mut guard, now);

        let request_id = parse_handle_request_id(handle).ok_or_else(|| {
            ToolError::ApprovalDenied("approval_invalid_handle[reason=malformed]".to_string())
        })?;
        let Some(entry_snapshot) = guard.entries.get(request_id).cloned() else {
            return Err(ToolError::ApprovalDenied(
                "approval_invalid_handle[reason=unknown_request]".to_string(),
            ));
        };
        let computed_hash = sha256_secret_hex(handle);
        if !constant_time_eq(
            computed_hash.as_bytes(),
            entry_snapshot.handle_sha256.as_bytes(),
        ) {
            return Err(ToolError::ApprovalDenied(
                "approval_invalid_handle[reason=handle_mismatch]".to_string(),
            ));
        }
        // 绑定校验：tool + 已认证 caller + 规范化动作指纹（隐含 params）都必须一致。
        let fingerprint = action_fingerprint(tool, caller, params);
        let caller_bound = caller.bound_string();
        if entry_snapshot.tool != tool {
            return Err(ToolError::ApprovalDenied(
                "approval_mismatch[reason=tool]".to_string(),
            ));
        }
        if entry_snapshot.caller_bound != caller_bound {
            return Err(ToolError::ApprovalDenied(
                "approval_mismatch[reason=caller]".to_string(),
            ));
        }
        if entry_snapshot.action_fingerprint != fingerprint {
            return Err(ToolError::ApprovalDenied(
                "approval_mismatch[reason=params]".to_string(),
            ));
        }

        match entry_snapshot.status {
            ApprovalStatus::Pending => {
                if now >= entry_snapshot.expires_at_ms {
                    if let Some(entry) = guard.entries.get_mut(request_id) {
                        entry.status = ApprovalStatus::Expired;
                        entry.decided_at_ms = Some(now);
                    }
                    let _ = self.persist_ledger_locked(&mut guard);
                    return Err(ToolError::ApprovalDenied(
                        "approval_expired[state=pending]".to_string(),
                    ));
                }
                let handle = guard
                    .live_handles
                    .get(request_id)
                    .cloned()
                    .unwrap_or_else(|| handle.to_string());
                let challenge = challenge_from_entry(&entry_snapshot, &handle);
                return Err(ToolError::ApprovalPending(challenge));
            }
            ApprovalStatus::Approved => {
                if now >= entry_snapshot.expires_at_ms {
                    if let Some(entry) = guard.entries.get_mut(request_id) {
                        entry.status = ApprovalStatus::Expired;
                        entry.decided_at_ms = Some(now);
                    }
                    let _ = self.persist_ledger_locked(&mut guard);
                    return Err(ToolError::ApprovalDenied(
                        "approval_expired[state=approved]".to_string(),
                    ));
                }
                if let Some(entry) = guard.entries.get_mut(request_id) {
                    entry.status = ApprovalStatus::Consumed;
                    entry.consumed_at_ms = Some(now);
                }
                if let Err(reason) = self.persist_ledger_locked(&mut guard) {
                    // 持久化失败则不得执行：回滚为 Approved 并 fail-closed。
                    if let Some(e) = guard.entries.get_mut(request_id) {
                        e.status = ApprovalStatus::Approved;
                        e.consumed_at_ms = None;
                    }
                    return Err(ToolError::ApprovalUnavailable(format!(
                        "approval_unavailable[reason=approval_state_write_failed]: {reason}"
                    )));
                }
                let fp = entry_snapshot.action_fingerprint.clone();
                let bound = entry_snapshot.caller_bound.clone();
                let tool_name = entry_snapshot.tool.clone();
                drop(guard);
                self.append_audit("consumed", request_id, &tool_name, &bound, &fp, None);
                Ok(())
            }
            ApprovalStatus::Denied => Err(ToolError::ApprovalDenied(
                "approval_denied_by_operator".to_string(),
            )),
            ApprovalStatus::Consumed => Err(ToolError::ApprovalDenied(
                "approval_already_consumed".to_string(),
            )),
            ApprovalStatus::Expired => {
                Err(ToolError::ApprovalDenied("approval_expired".to_string()))
            }
            ApprovalStatus::Revoked => {
                Err(ToolError::ApprovalDenied("approval_revoked".to_string()))
            }
            ApprovalStatus::InvalidatedRestart => Err(ToolError::ApprovalDenied(
                "approval_invalidated_restart".to_string(),
            )),
        }
    }

    /// 操作者批准（仅由本地操作者终端通道调用；operator 标签由服务器设置，不接受调用方字段）。
    pub fn approve_by_operator(
        &self,
        request_id: &str,
        operator_label: &str,
    ) -> Result<(), String> {
        self.decide_by_operator(request_id, operator_label, true)
    }

    /// 操作者拒绝（仅由本地操作者终端通道调用）。
    pub fn deny_by_operator(&self, request_id: &str, operator_label: &str) -> Result<(), String> {
        self.decide_by_operator(request_id, operator_label, false)
    }

    fn decide_by_operator(
        &self,
        request_id: &str,
        operator_label: &str,
        approve: bool,
    ) -> Result<(), String> {
        let mut guard = self.lock_inner();
        if let Some(reason) = guard.ledger_corrupt.clone() {
            return Err(format!("approval state corrupt: {reason}"));
        }
        match read_freeze_file(&self.state_dir.join(FREEZE_FILE)) {
            Ok(state) if state.frozen => {
                return Err("execution frozen: unfreeze by local operator before approving".into())
            }
            Ok(_) => {}
            Err(reason) => return Err(format!("security state unavailable: {reason}")),
        }
        let now = unix_now_ms();
        self.expire_entries_locked(&mut guard, now);
        let Some(entry) = guard.entries.get(request_id).cloned() else {
            return Err(format!("unknown approval request: {request_id}"));
        };
        if entry.status != ApprovalStatus::Pending {
            let reason = match entry.status {
                ApprovalStatus::Expired => "request expired",
                ApprovalStatus::Revoked => "request revoked",
                ApprovalStatus::Consumed => "request already consumed",
                ApprovalStatus::Denied => "request already denied",
                ApprovalStatus::Approved => "request already approved",
                ApprovalStatus::InvalidatedRestart => "request invalidated by restart",
                ApprovalStatus::Pending => unreachable!(),
            };
            return Err(format!("{reason}: {request_id}"));
        }
        if now >= entry.expires_at_ms {
            if let Some(e) = guard.entries.get_mut(request_id) {
                e.status = ApprovalStatus::Expired;
                e.decided_at_ms = Some(now);
            }
            let _ = self.persist_ledger_locked(&mut guard);
            return Err(format!("request expired: {request_id}"));
        }
        let entry_mut = guard.entries.get_mut(request_id).expect("entry exists");
        entry_mut.status = if approve {
            ApprovalStatus::Approved
        } else {
            ApprovalStatus::Denied
        };
        entry_mut.decided_at_ms = Some(now);
        entry_mut.operator = Some(operator_label.to_string());
        if let Err(reason) = self.persist_ledger_locked(&mut guard) {
            if let Some(e) = guard.entries.get_mut(request_id) {
                e.status = ApprovalStatus::Pending;
                e.decided_at_ms = None;
                e.operator = None;
            }
            return Err(format!("persist approval decision failed: {reason}"));
        }
        self.append_audit(
            if approve {
                "approved_by_operator"
            } else {
                "denied_by_operator"
            },
            request_id,
            &entry.tool,
            &entry.caller_bound,
            &entry.action_fingerprint,
            Some(operator_label),
        );
        Ok(())
    }

    fn ensure_not_frozen_for_approval_locked(
        &self,
        _guard: &mut RuntimeInner,
    ) -> Result<(), ToolError> {
        match read_freeze_file(&self.state_dir.join(FREEZE_FILE)) {
            Ok(state) if state.frozen => Err(ToolError::ExecutionFrozen(format!(
                "execution_frozen[operator_freeze=true updated_at_ms={} reason={}]",
                state.updated_at_ms, state.reason
            ))),
            Ok(_) => Ok(()),
            Err(reason) => Err(ToolError::SecurityStateUnavailable(format!(
                "security_state_unavailable[reason={}]",
                reason
            ))),
        }
    }

    fn expire_entries_locked(&self, guard: &mut RuntimeInner, now: u64) {
        let mut changed = false;
        for entry in guard.entries.values_mut() {
            if matches!(
                entry.status,
                ApprovalStatus::Pending | ApprovalStatus::Approved
            ) && now >= entry.expires_at_ms
            {
                entry.status = ApprovalStatus::Expired;
                entry.decided_at_ms = Some(now);
                changed = true;
            }
        }
        if changed {
            self.prune_and_persist_locked(guard);
        }
    }

    fn prune_and_persist_locked(&self, guard: &mut RuntimeInner) {
        self.prune_terminal_entries_locked(guard);
        if guard.ledger_corrupt.is_none() {
            if let Err(reason) = self.persist_ledger_locked(guard) {
                guard.ledger_corrupt = Some(reason);
            }
        }
    }

    fn prune_terminal_entries_locked(&self, guard: &mut RuntimeInner) {
        let terminal_count = guard
            .entries
            .values()
            .filter(|e| e.status != ApprovalStatus::Pending && e.status != ApprovalStatus::Approved)
            .count();
        if terminal_count <= MAX_TERMINAL_ENTRIES {
            return;
        }
        let mut terminal: Vec<(String, u64)> = guard
            .entries
            .values()
            .filter(|e| e.status != ApprovalStatus::Pending && e.status != ApprovalStatus::Approved)
            .map(|e| (e.request_id.clone(), e.created_at_ms))
            .collect();
        terminal.sort_by_key(|(_, created)| *created);
        let remove_count = terminal.len().saturating_sub(MAX_TERMINAL_ENTRIES);
        for (request_id, _) in terminal.into_iter().take(remove_count) {
            guard.entries.remove(&request_id);
            guard.live_handles.remove(&request_id);
        }
    }

    fn persist_ledger_locked(&self, guard: &mut RuntimeInner) -> Result<(), String> {
        let path = self.state_dir.join(LEDGER_FILE);
        let result = write_ledger_entries(&path, &guard.entries);
        if let Err(reason) = &result {
            guard.ledger_corrupt = Some(reason.clone());
        }
        result
    }

    fn generate_request_id(&self, guard: &RuntimeInner) -> Result<String, ToolError> {
        for _ in 0..8 {
            let bytes = random_bytes(8).map_err(|e| {
                ToolError::ApprovalUnavailable(format!(
                    "approval_unavailable[reason=rng_failed]: {e}"
                ))
            })?;
            let id = format!("req_{}", hex::encode(bytes));
            if !guard.entries.contains_key(&id) {
                return Ok(id);
            }
        }
        Err(ToolError::ApprovalUnavailable(
            "approval_unavailable[reason=request_id_exhausted]".to_string(),
        ))
    }

    fn append_audit(
        &self,
        event: &str,
        request_id: &str,
        tool: &str,
        caller_bound: &str,
        fingerprint: &str,
        operator: Option<&str>,
    ) {
        let value = serde_json::json!({
            "ts_ms": unix_now_ms(),
            "event": event,
            "request_id": request_id,
            "tool": tool,
            "caller": caller_bound,
            "action_fingerprint": fingerprint,
            "operator": operator,
        });
        let mut line = value.to_string();
        line.push('\n');
        let path = self.state_dir.join(AUDIT_FILE);
        match OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut file) => {
                let _ = file.write_all(line.as_bytes());
            }
            Err(_) => {
                eprintln!("[security-audit] failed to append audit event={event}");
            }
        }
    }
}

pub fn operator_socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join(OPERATOR_SOCKET_FILE)
}

pub fn format_approval_card(entry: &ApprovalEntryView) -> String {
    format!(
        "=== CRITICAL APPROVAL REQUIRED ===\n\
request_id: {request_id}\n\
tool: {tool}\n\
caller: {caller}\n\
action_fingerprint: {fp}\n\
critical_reason: {reason}\n\
expires_at_ms: {expires}\n\
normalized_params: {params}\n\
operator_commands: approve {request_id} | deny {request_id} | freeze | unfreeze | status\n\
==================================",
        request_id = entry.request_id,
        tool = entry.tool,
        caller = entry.caller_bound,
        fp = entry.action_fingerprint,
        reason = entry.critical_reason,
        expires = entry.expires_at_ms,
        params = entry.canonical_params,
    )
}

/// 卡片生成所需的只读字段视图（与持久 entry 解耦，保证输出只来自确定性字段）。
#[derive(Debug, Clone)]
pub struct ApprovalEntryView {
    pub request_id: String,
    pub tool: String,
    pub caller_bound: String,
    pub action_fingerprint: String,
    pub critical_reason: String,
    pub expires_at_ms: u64,
    pub canonical_params: String,
}

impl From<&ApprovalEntry> for ApprovalEntryView {
    fn from(e: &ApprovalEntry) -> Self {
        Self {
            request_id: e.request_id.clone(),
            tool: e.tool.clone(),
            caller_bound: e.caller_bound.clone(),
            action_fingerprint: e.action_fingerprint.clone(),
            critical_reason: e.critical_reason.clone(),
            expires_at_ms: e.expires_at_ms,
            canonical_params: e.canonical_params.clone(),
        }
    }
}

fn collect_pending_views(guard: &RuntimeInner, now: u64) -> Vec<OperatorPendingView> {
    let mut entries: Vec<&ApprovalEntry> = guard
        .entries
        .values()
        .filter(|e| e.status == ApprovalStatus::Pending && e.expires_at_ms > now)
        .collect();
    entries.sort_by_key(|e| (e.created_at_ms, e.request_id.clone()));
    entries
        .into_iter()
        .map(|e| {
            let view = ApprovalEntryView::from(e);
            OperatorPendingView {
                request_id: view.request_id.clone(),
                tool: view.tool.clone(),
                caller: view.caller_bound.clone(),
                action_fingerprint: view.action_fingerprint.clone(),
                critical_reason: view.critical_reason.clone(),
                expires_at_ms: view.expires_at_ms,
                normalized_params: view.canonical_params.clone(),
                card: format_approval_card(&view),
            }
        })
        .collect()
}

fn challenge_from_entry(entry: &ApprovalEntry, handle: &str) -> ApprovalChallenge {
    ApprovalChallenge {
        request_id: entry.request_id.clone(),
        handle: handle.to_string(),
        expires_at_ms: entry.expires_at_ms,
        action_fingerprint: entry.action_fingerprint.clone(),
        tool: entry.tool.clone(),
        critical_reason: entry.critical_reason.clone(),
    }
}

fn parse_handle_request_id(handle: &str) -> Option<&str> {
    if handle.is_empty() || handle.len() > MAX_HANDLE_LEN {
        return None;
    }
    let rest = handle.strip_prefix("apv_")?;
    let (request_id, secret) = rest.split_once('.')?;
    if !request_id.starts_with("req_")
        || secret.is_empty()
        || secret.contains('.')
        || !secret.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(request_id)
}

fn read_freeze_file(path: &Path) -> Result<FreezeFile, String> {
    let meta = fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "freeze_file_missing".to_string()
        } else {
            format!("freeze_file_unreadable: {e}")
        }
    })?;
    if meta.len() as usize > MAX_FREEZE_FILE_BYTES {
        return Err("freeze_file_too_large".to_string());
    }
    let content = fs::read_to_string(path).map_err(|e| format!("freeze_file_unreadable: {e}"))?;
    let state: FreezeFile =
        serde_json::from_str(&content).map_err(|e| format!("freeze_file_corrupt: {e}"))?;
    if state.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "freeze_file_schema_unsupported[version={}]",
            state.schema_version
        ));
    }
    if state.reason.chars().count() > MAX_OPERATOR_REASON_CHARS
        || state.reason.chars().any(|c| c.is_control())
    {
        return Err("freeze_file_reason_invalid".to_string());
    }
    Ok(state)
}

fn read_ledger_file(path: &Path) -> Result<Vec<ApprovalEntry>, String> {
    let meta = fs::metadata(path).map_err(|e| format!("ledger_unreadable: {e}"))?;
    if meta.len() as usize > MAX_LEDGER_FILE_BYTES {
        return Err("ledger_too_large".to_string());
    }
    let content = fs::read_to_string(path).map_err(|e| format!("ledger_unreadable: {e}"))?;
    let file: LedgerFile =
        serde_json::from_str(&content).map_err(|e| format!("ledger_corrupt: {e}"))?;
    if file.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "ledger_schema_unsupported[version={}]",
            file.schema_version
        ));
    }
    let mut seen = HashSet::new();
    for entry in &file.entries {
        if !entry.request_id.starts_with("req_") || !seen.insert(entry.request_id.clone()) {
            return Err("ledger_corrupt: duplicate or invalid request_id".to_string());
        }
        if entry.handle_sha256.len() != 64
            || !entry.handle_sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("ledger_corrupt: invalid handle hash".to_string());
        }
    }
    Ok(file.entries)
}

fn write_ledger_entries(
    path: &Path,
    entries: &HashMap<String, ApprovalEntry>,
) -> Result<(), String> {
    let mut all: Vec<ApprovalEntry> = entries.values().cloned().collect();
    all.sort_by_key(|e| (e.created_at_ms, e.request_id.clone()));
    let file = LedgerFile {
        schema_version: SCHEMA_VERSION,
        entries: all,
    };
    let data = serde_json::to_vec_pretty(&file).map_err(|e| format!("ledger_serialize: {e}"))?;
    write_atomic(path, &data, 0o600)
}

fn write_atomic(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "no parent directory".to_string())?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "invalid file name".to_string())?;
    let nonce = UNIQUE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}.tmp.{}.{}",
        file_name,
        std::process::id(),
        nonce
    ));
    let result = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .open(&tmp)
            .map_err(|e| format!("open temp failed: {e}"))?;
        file.write_all(data)
            .map_err(|e| format!("write failed: {e}"))?;
        file.sync_all().map_err(|e| format!("sync failed: {e}"))?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
        fs::rename(&tmp, path).map_err(|e| format!("rename failed: {e}"))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn random_bytes(len: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len];
    let mut file =
        fs::File::open("/dev/urandom").map_err(|e| format!("cannot open /dev/urandom: {e}"))?;
    file.read_exact(&mut buf)
        .map_err(|e| format!("cannot read /dev/urandom: {e}"))?;
    Ok(buf)
}

fn sanitize_reason(reason: &str, default: &str) -> String {
    let cleaned: String = reason
        .chars()
        .map(|c| {
            if c.is_control() || c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    let mut out: String = trimmed.chars().take(MAX_OPERATOR_REASON_CHARS).collect();
    if out.is_empty() {
        out = default.to_string();
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller_http() -> CallerIdentity {
        CallerIdentity {
            channel: "http".into(),
            principal: "alice".into(),
            key_id: Some("alice".into()),
        }
    }

    fn runtime_with(dir: &Path, ttl_ms: u64) -> SecurityRuntime {
        SecurityRuntime::open(dir, CriticalPolicy::empty(), ttl_ms, 32, 4).unwrap()
    }

    #[test]
    fn policy_is_minimal_validated_and_can_only_escalate() {
        let policy = CriticalPolicy::from_json_str(
            r#"{"critical_tools":[{"tool":"pay","category":"money","reason":"moves funds"},{"tool":"drop","category":"high_destruction","reason":"deletes data"}]}"#,
        )
        .unwrap();
        assert_eq!(policy.len(), 2);
        assert!(policy
            .effective_reason("other", SecurityLevel::Normal)
            .is_none());
        assert!(policy
            .effective_reason("pay", SecurityLevel::Normal)
            .unwrap()
            .contains("category=money"));
        // manifest Critical 不能被策略降级或伪装为普通
        assert_eq!(
            policy
                .effective_reason("anything", SecurityLevel::Critical)
                .unwrap(),
            "manifest_critical"
        );
        for bad in [
            r#"{"critical_tools":[{"tool":"pay","category":"money","reason":""}]}"#,
            r#"{"critical_tools":[{"tool":"pay","category":"money","reason":"x"},{"tool":"pay","category":"money","reason":"y"}]}"#,
            r#"{"critical_tools":[{"tool":"bad name","category":"money","reason":"x"}]}"#,
            r#"{"critical_tools":[{"tool":"pay","category":"unknown","reason":"x"}]}"#,
            r#"{"critical_tools":[],"extra":1}"#,
        ] {
            assert!(CriticalPolicy::from_json_str(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn canonical_params_and_fingerprint_are_order_independent_and_bind_caller() {
        let a: serde_json::Value =
            serde_json::from_str(r#"{"b":1,"a":{"z":true,"y":[3,2,1]}}"#).unwrap();
        let b: serde_json::Value =
            serde_json::from_str(r#"{ "a": { "y": [3, 2, 1], "z": true }, "b": 1 }"#).unwrap();
        assert_eq!(canonicalize_params(&a), canonicalize_params(&b));
        let fp1 = action_fingerprint("pay", &caller_http(), &a);
        let fp2 = action_fingerprint("pay", &caller_http(), &b);
        assert_eq!(fp1, fp2);
        assert_ne!(fp1, action_fingerprint("pay2", &caller_http(), &a));
        let other_caller = CallerIdentity {
            channel: "http".into(),
            principal: "bob".into(),
            key_id: Some("bob".into()),
        };
        assert_ne!(fp1, action_fingerprint("pay", &other_caller, &a));
        let changed = serde_json::json!({"b":2,"a":{"z":true,"y":[3,2,1]}});
        assert_ne!(fp1, action_fingerprint("pay", &caller_http(), &changed));
    }

    #[test]
    fn pending_approve_resume_once_and_replay_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime_with(dir.path(), 60_000);
        let params = serde_json::json!({"amount": 100, "to": "x"});
        let ch = rt
            .create_or_get_pending("pay", &caller_http(), &params, "operator_policy")
            .unwrap();
        assert!(ch.handle.starts_with("apv_"));
        // 未批准时 resume 返回 pending 而不是执行
        let early = rt
            .resume_and_consume("pay", &caller_http(), &params, &ch.handle)
            .unwrap_err();
        assert!(matches!(early, ToolError::ApprovalPending(_)), "{early:?}");
        // 去重：同动作返回同句柄
        let dup = rt
            .create_or_get_pending("pay", &caller_http(), &params, "operator_policy")
            .unwrap();
        assert_eq!(dup.request_id, ch.request_id);
        assert_eq!(dup.handle, ch.handle);
        rt.approve_by_operator(&ch.request_id, "local-operator-tty pid=1")
            .unwrap();
        rt.resume_and_consume("pay", &caller_http(), &params, &ch.handle)
            .unwrap();
        let replay = rt
            .resume_and_consume("pay", &caller_http(), &params, &ch.handle)
            .unwrap_err();
        assert!(
            replay.to_string().contains("approval_already_consumed"),
            "{replay}"
        );
    }

    #[test]
    fn deny_mismatch_caller_params_forged_and_unknown_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime_with(dir.path(), 60_000);
        let params = serde_json::json!({"amount": 5});
        let ch = rt
            .create_or_get_pending("pay", &caller_http(), &params, "manifest_critical")
            .unwrap();
        // 伪造句柄（同 request_id 但错误 secret）
        let forged = format!("apv_{}.{}", ch.request_id, "00".repeat(24));
        let err = rt
            .resume_and_consume("pay", &caller_http(), &params, &forged)
            .unwrap_err();
        assert!(err.to_string().contains("approval_invalid_handle"), "{err}");
        rt.approve_by_operator(&ch.request_id, "operator").unwrap();
        // 换参数
        let err = rt
            .resume_and_consume(
                "pay",
                &caller_http(),
                &serde_json::json!({"amount": 6}),
                &ch.handle,
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("approval_mismatch[reason=params]"),
            "{err}"
        );
        // 换 caller
        let bob = CallerIdentity {
            channel: "http".into(),
            principal: "bob".into(),
            key_id: Some("bob".into()),
        };
        let err = rt
            .resume_and_consume("pay", &bob, &params, &ch.handle)
            .unwrap_err();
        assert!(
            err.to_string().contains("approval_mismatch[reason=caller]"),
            "{err}"
        );
        // 被拒绝
        let ch2 = rt
            .create_or_get_pending(
                "pay",
                &caller_http(),
                &serde_json::json!({"amount": 7}),
                "manifest_critical",
            )
            .unwrap();
        rt.deny_by_operator(&ch2.request_id, "operator").unwrap();
        let err = rt
            .resume_and_consume(
                "pay",
                &caller_http(),
                &serde_json::json!({"amount": 7}),
                &ch2.handle,
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("approval_denied_by_operator"),
            "{err}"
        );
    }

    #[test]
    fn expiry_freeze_revokes_pending_and_fail_closed_on_corrupt_state() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime_with(dir.path(), 60);
        let params = serde_json::json!({"x": 1});
        let ch = rt
            .create_or_get_pending("pay", &caller_http(), &params, "manifest_critical")
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(90));
        let err = rt
            .resume_and_consume("pay", &caller_http(), &params, &ch.handle)
            .unwrap_err();
        assert!(err.to_string().contains("approval_expired"), "{err}");
        assert!(rt
            .approve_by_operator(&ch.request_id, "operator")
            .unwrap_err()
            .contains("expired"));

        let ch2 = rt
            .create_or_get_pending("pay", &caller_http(), &params, "manifest_critical")
            .unwrap();
        rt.set_frozen(true, "incident").unwrap();
        assert!(rt
            .check_frozen()
            .unwrap_err()
            .to_string()
            .contains("execution_frozen"));
        let err = rt
            .resume_and_consume("pay", &caller_http(), &params, &ch2.handle)
            .unwrap_err();
        assert!(err.to_string().contains("execution_frozen"), "{err}");
        // 待批已被撤销；解冻后旧句柄仍无效
        rt.set_frozen(false, "resolved").unwrap();
        let err = rt
            .resume_and_consume("pay", &caller_http(), &params, &ch2.handle)
            .unwrap_err();
        assert!(err.to_string().contains("approval_revoked"), "{err}");
        // 损坏 freeze 文件 -> fail-closed
        fs::write(dir.path().join(FREEZE_FILE), b"{not-json").unwrap();
        let err = rt.check_frozen().unwrap_err();
        assert!(
            err.to_string().contains("security_state_unavailable"),
            "{err}"
        );
        let err = rt
            .create_or_get_pending("pay", &caller_http(), &params, "manifest_critical")
            .unwrap_err();
        assert!(
            err.to_string().contains("security_state_unavailable"),
            "{err}"
        );
    }

    #[test]
    fn restart_invalidates_old_handles_and_freeze_persists() {
        let dir = tempfile::tempdir().unwrap();
        let params = serde_json::json!({"x": 1});
        let rt = runtime_with(dir.path(), 60_000);
        let ch = rt
            .create_or_get_pending("pay", &caller_http(), &params, "manifest_critical")
            .unwrap();
        rt.approve_by_operator(&ch.request_id, "operator").unwrap();
        let rt2 =
            SecurityRuntime::open(dir.path(), CriticalPolicy::empty(), 60_000, 32, 4).unwrap();
        let err = rt2
            .resume_and_consume("pay", &caller_http(), &params, &ch.handle)
            .unwrap_err();
        assert!(
            err.to_string().contains("approval_invalidated_restart"),
            "{err}"
        );
        rt2.set_frozen(true, "restart-freeze").unwrap();
        let rt3 =
            SecurityRuntime::open(dir.path(), CriticalPolicy::empty(), 60_000, 32, 4).unwrap();
        assert!(rt3
            .check_frozen()
            .unwrap_err()
            .to_string()
            .contains("execution_frozen"));
        // freeze 解除后，重启前的旧句柄仍不可用（已被 restart 失效）
        rt3.set_frozen(false, "resolved").unwrap();
        let err = rt3
            .resume_and_consume("pay", &caller_http(), &params, &ch.handle)
            .unwrap_err();
        assert!(
            err.to_string().contains("approval_invalidated_restart"),
            "{err}"
        );
    }

    #[test]
    fn queue_limit_and_per_caller_limit_are_enforced_and_expired_are_not_pending() {
        let dir = tempfile::tempdir().unwrap();
        let rt = SecurityRuntime::open(dir.path(), CriticalPolicy::empty(), 60_000, 2, 1).unwrap();
        let ch1 = rt
            .create_or_get_pending(
                "pay",
                &caller_http(),
                &serde_json::json!({"n":1}),
                "manifest_critical",
            )
            .unwrap();
        // 同 caller 第二件不同动作触发 per-caller 限制
        let err = rt
            .create_or_get_pending(
                "pay",
                &caller_http(),
                &serde_json::json!({"n":2}),
                "manifest_critical",
            )
            .unwrap_err();
        assert!(err.to_string().contains("approval_rate_limited"), "{err}");
        // 另一 caller 可占用全局第二格
        let bob = CallerIdentity {
            channel: "http".into(),
            principal: "bob".into(),
            key_id: Some("bob".into()),
        };
        let _ch2 = rt
            .create_or_get_pending(
                "pay",
                &bob,
                &serde_json::json!({"n":3}),
                "manifest_critical",
            )
            .unwrap();
        // 第三人触发队列满
        let carol = CallerIdentity {
            channel: "http".into(),
            principal: "carol".into(),
            key_id: Some("carol".into()),
        };
        let err = rt
            .create_or_get_pending(
                "pay",
                &carol,
                &serde_json::json!({"n":4}),
                "manifest_critical",
            )
            .unwrap_err();
        assert!(err.to_string().contains("approval_queue_full"), "{err}");
        rt.deny_by_operator(&ch1.request_id, "operator").unwrap();
        // 已拒绝的不再占 pending 名额
        let ch3 = rt
            .create_or_get_pending(
                "pay",
                &caller_http(),
                &serde_json::json!({"n":5}),
                "manifest_critical",
            )
            .unwrap();
        assert!(ch3.request_id.starts_with("req_"));
    }

    #[test]
    fn corrupt_ledger_fails_closed_without_overwriting_evidence() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(LEDGER_FILE), b"{broken").unwrap();
        let rt = runtime_with(dir.path(), 60_000);
        let err = rt
            .create_or_get_pending(
                "pay",
                &caller_http(),
                &serde_json::json!({}),
                "manifest_critical",
            )
            .unwrap_err();
        assert!(err.to_string().contains("approval_state_corrupt"), "{err}");
        assert_eq!(fs::read(dir.path().join(LEDGER_FILE)).unwrap(), b"{broken");
    }
}
