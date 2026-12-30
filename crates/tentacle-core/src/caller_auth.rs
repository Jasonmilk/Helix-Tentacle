//! 调用方认证（SD-05）：复用 SD-01 C 的每调用方密钥表语义。
//!
//! 设计约束：
//! - 配置只保存 `key_sha256`（secret 的 SHA-256 十六进制），不保存明文 secret；
//! - 凭据格式 `<key_id>.<secret>`，通过 `Authorization: Bearer <credential>` 传递；
//! - 每调用方独立 key，`principal` 与 `allowed_scopes` 由服务端配置绑定，不能由请求扩权；
//! - `key_id`、`principal`、scope 与服务 `service` 校验在编译期完成；
//! - 常数时间比较哈希；未知 key_id 也做一次固定 dummy SHA-256 比较；
//! - 认证失败只返回稳定的原因枚举（供审计/调试），secret 永不进入 Debug/日志/响应。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_CREDENTIAL_LEN: usize = 512;
const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const DUMMY_KEY_HASH: [u8; 32] = [0u8; 32];

/// 单条调用方密钥配置（服务端加载，请求不可修改）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallerKeyConfig {
    pub key_id: String,
    pub principal: String,
    pub key_sha256: String,
    pub allowed_scopes: Vec<String>,
    #[serde(default)]
    pub not_after: Option<String>,
    #[serde(default)]
    pub revoked: bool,
}

/// 调用方密钥配置文件。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallerKeysFile {
    #[serde(default)]
    pub service: Option<String>,
    pub keys: Vec<CallerKeyConfig>,
}

/// 已通过认证的调用方身份（只能由密钥表验证产生）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedCaller {
    pub key_id: String,
    pub principal: String,
    pub allowed_scopes: Vec<String>,
}

impl AuthenticatedCaller {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.allowed_scopes.iter().any(|s| s == scope)
    }
}

/// 认证失败的内部原因（只用于审计，不直接回显给客户端）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerAuthFailure {
    Malformed,
    UnknownKey,
    HashMismatch,
    Revoked,
    Expired,
}

impl CallerAuthFailure {
    pub fn audit_reason(&self) -> &'static str {
        match self {
            CallerAuthFailure::Malformed => "malformed",
            CallerAuthFailure::UnknownKey => "unknown_key",
            CallerAuthFailure::HashMismatch => "hash_mismatch",
            CallerAuthFailure::Revoked => "revoked",
            CallerAuthFailure::Expired => "expired",
        }
    }
}

/// 认证结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerAuthOutcome {
    Missing,
    Invalid(CallerAuthFailure),
    Authenticated(AuthenticatedCaller),
}

#[derive(Debug, Clone)]
struct CallerKey {
    key_id: String,
    principal: String,
    key_hash: [u8; 32],
    allowed_scopes: Vec<String>,
    not_after_epoch_secs: Option<u64>,
    revoked: bool,
}

/// 调用方密钥表（不可变，服务端加载一次）。
#[derive(Clone, Default)]
pub struct CallerKeyring {
    keys: Vec<CallerKey>,
}

impl std::fmt::Debug for CallerKeyring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallerKeyring")
            .field("key_count", &self.keys.len())
            .finish()
    }
}

impl CallerKeyring {
    pub fn empty() -> Self {
        Self { keys: Vec::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn from_file(path: &std::path::Path) -> Result<Self, String> {
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("caller_keys_unreadable[path={}]: {}", path.display(), e))?;
        if meta.len() as usize > MAX_CONFIG_BYTES {
            return Err(format!(
                "caller_keys_too_large[path={}]: 配置文件超过 {} 字节",
                path.display(),
                MAX_CONFIG_BYTES
            ));
        }
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("caller_keys_unreadable[path={}]: {}", path.display(), e))?;
        Self::from_json_str(&content)
    }

    pub fn from_json_str(content: &str) -> Result<Self, String> {
        let file: CallerKeysFile =
            serde_json::from_str(content).map_err(|e| format!("invalid_caller_keys[json]: {e}"))?;
        if let Some(service) = &file.service {
            if service != "tentacle" {
                return Err(format!(
                    "invalid_caller_keys[service={}]: 只接受 service=tentacle（不与 Tuck 共用密钥/服务域）",
                    service
                ));
            }
        }
        let mut keys = Vec::with_capacity(file.keys.len());
        let mut seen_ids = std::collections::HashSet::new();
        let mut seen_hashes = std::collections::HashSet::new();
        for cfg in file.keys {
            validate_key_id(&cfg.key_id)?;
            validate_principal(&cfg.principal)?;
            let hash = parse_sha256_hex(&cfg.key_sha256)?;
            if !seen_ids.insert(cfg.key_id.clone()) {
                return Err(format!(
                    "invalid_caller_keys[duplicate_key_id={}]: 重复的 key_id",
                    cfg.key_id
                ));
            }
            if !seen_hashes.insert(hash) {
                return Err(format!(
                    "invalid_caller_keys[duplicate_key_sha256={}]: 重复的 secret 哈希",
                    cfg.key_id
                ));
            }
            if cfg.allowed_scopes.is_empty() {
                return Err(format!(
                    "invalid_caller_keys[key_id={}]: allowed_scopes 不能为空",
                    cfg.key_id
                ));
            }
            let mut seen_scopes = std::collections::HashSet::new();
            for scope in &cfg.allowed_scopes {
                validate_scope(scope)?;
                if !seen_scopes.insert(scope.clone()) {
                    return Err(format!(
                        "invalid_caller_keys[key_id={} scope={}]: allowed_scopes 重复",
                        cfg.key_id, scope
                    ));
                }
            }
            let not_after_epoch_secs = match &cfg.not_after {
                Some(s) => Some(parse_rfc3339_utc_epoch_secs(s).map_err(|reason| {
                    format!(
                        "invalid_caller_keys[key_id={} not_after]: {reason}",
                        cfg.key_id
                    )
                })?),
                None => None,
            };
            keys.push(CallerKey {
                key_id: cfg.key_id,
                principal: cfg.principal,
                key_hash: hash,
                allowed_scopes: cfg.allowed_scopes,
                not_after_epoch_secs,
                revoked: cfg.revoked,
            });
        }
        Ok(Self { keys })
    }

    /// 校验 `Authorization` header 值并验证凭据。
    ///
    /// `authorization` 为完整 header 字符串（例如 `Bearer key_id.secret`）。
    /// 失败原因只返回枚举，不包含任何凭据片段。
    pub fn verify_bearer(
        &self,
        authorization: Option<&str>,
        now_epoch_secs: u64,
    ) -> CallerAuthOutcome {
        let Some(raw) = authorization else {
            return CallerAuthOutcome::Missing;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return CallerAuthOutcome::Missing;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let scheme = parts.next().unwrap_or("");
        let credential = parts.next().map(str::trim).unwrap_or("");
        if !scheme.eq_ignore_ascii_case("bearer") || credential.is_empty() {
            return CallerAuthOutcome::Invalid(CallerAuthFailure::Malformed);
        }
        if credential.len() > MAX_CREDENTIAL_LEN {
            return CallerAuthOutcome::Invalid(CallerAuthFailure::Malformed);
        }
        let Some((key_id, secret)) = credential.split_once('.') else {
            return CallerAuthOutcome::Invalid(CallerAuthFailure::Malformed);
        };
        if key_id.is_empty() || secret.is_empty() || secret.contains('.') {
            return CallerAuthOutcome::Invalid(CallerAuthFailure::Malformed);
        }
        // SD-01 语义：sha256(secret.as_bytes())；secret 为高熵文本，不要求必须是 hex。
        let computed = Sha256::digest(secret.as_bytes());
        let mut matched: Option<&CallerKey> = None;
        let mut expected_for_compare = DUMMY_KEY_HASH;
        for key in &self.keys {
            if key.key_id == key_id {
                expected_for_compare = key.key_hash;
                matched = Some(key);
                break;
            }
        }
        let hash_ok = constant_time_eq(computed.as_slice(), &expected_for_compare);
        let Some(key) = matched else {
            return CallerAuthOutcome::Invalid(CallerAuthFailure::UnknownKey);
        };
        if !hash_ok {
            return CallerAuthOutcome::Invalid(CallerAuthFailure::HashMismatch);
        }
        if key.revoked {
            return CallerAuthOutcome::Invalid(CallerAuthFailure::Revoked);
        }
        if let Some(not_after) = key.not_after_epoch_secs {
            if now_epoch_secs >= not_after {
                return CallerAuthOutcome::Invalid(CallerAuthFailure::Expired);
            }
        }
        CallerAuthOutcome::Authenticated(AuthenticatedCaller {
            key_id: key.key_id.clone(),
            principal: key.principal.clone(),
            allowed_scopes: key.allowed_scopes.clone(),
        })
    }
}

/// 计算 secret 的 SHA-256 十六进制（供配置生成与测试使用；不保存明文）。
pub fn sha256_secret_hex(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

fn parse_sha256_hex(s: &str) -> Result<[u8; 32], String> {
    if s.len() != 64
        || !s.bytes().all(|b| b.is_ascii_hexdigit())
        || s.bytes().any(|b| b.is_ascii_uppercase())
    {
        return Err(
            "invalid_caller_keys[key_sha256]: 必须是 64 位小写十六进制 SHA-256".to_string(),
        );
    }
    let bytes = hex::decode(s)
        .map_err(|_| "invalid_caller_keys[key_sha256]: 十六进制解码失败".to_string())?;
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn validate_key_id(key_id: &str) -> Result<(), String> {
    if !(1..=64).contains(&key_id.len())
        || !key_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!(
            "invalid_caller_keys[key_id={}]: key_id 必须为 1..=64 且匹配 [A-Za-z0-9_-]",
            key_id
        ));
    }
    Ok(())
}

fn validate_principal(principal: &str) -> Result<(), String> {
    if !(1..=128).contains(&principal.len())
        || !principal.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'@' | b'/' | b'-')
        })
    {
        return Err(format!(
            "invalid_caller_keys[principal={}]: principal 必须为 1..=128 且匹配 [A-Za-z0-9._:@/-]",
            principal
        ));
    }
    Ok(())
}

fn validate_scope(scope: &str) -> Result<(), String> {
    if !(1..=128).contains(&scope.len())
        || !scope
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        return Err(format!(
            "invalid_caller_keys[scope={}]: scope 必须为 1..=128 且匹配 [A-Za-z0-9._:/-]",
            scope
        ));
    }
    Ok(())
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

/// 解析严格 RFC3339 UTC 时间（`YYYY-MM-DDTHH:MM:SSZ`，可选小数秒）。
fn parse_rfc3339_utc_epoch_secs(s: &str) -> Result<u64, String> {
    if s.len() < 20 || !s.ends_with('Z') {
        return Err(format!("必须是 RFC3339 UTC（以 Z 结尾）: {s}"));
    }
    let body = &s[..s.len() - 1];
    let (main, frac) = match body.split_once('.') {
        Some((m, f)) => (m, Some(f)),
        None => (body, None),
    };
    if main.len() != 19 {
        return Err(format!("时间格式应为 YYYY-MM-DDTHH:MM:SSZ: {s}"));
    }
    let b = main.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return Err(format!("时间分隔符非法: {s}"));
    }
    if let Some(frac) = frac {
        if frac.is_empty() || frac.len() > 9 || !frac.bytes().all(|c| c.is_ascii_digit()) {
            return Err(format!("小数秒非法: {s}"));
        }
    }
    let parse_u = |range: std::ops::Range<usize>| -> Result<u32, String> {
        let part = &main[range.clone()];
        if !part.bytes().all(|c| c.is_ascii_digit()) {
            return Err(format!("时间字段非数字: {s}"));
        }
        part.parse::<u32>()
            .map_err(|_| format!("时间字段溢出: {s}"))
    };
    let year = parse_u(0..4)? as i64;
    let month = parse_u(5..7)?;
    let day = parse_u(8..10)?;
    let hour = parse_u(11..13)?;
    let minute = parse_u(14..16)?;
    let second = parse_u(17..19)?;
    if !(1..=12).contains(&month) {
        return Err(format!("月份非法: {s}"));
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => unreachable!(),
    };
    if day == 0 || day > max_day || hour > 23 || minute > 59 || second > 59 {
        return Err(format!("日期/时间越界: {s}"));
    }
    // Howard Hinnant 的 days_from_civil 算法。
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    if days < 0 {
        return Err(format!("时间早于 Unix epoch: {s}"));
    }
    let secs = days
        .checked_mul(86400)
        .and_then(|v| v.checked_add(hour as i64 * 3600 + minute as i64 * 60 + second as i64))
        .ok_or_else(|| format!("时间溢出: {s}"))?;
    Ok(secs as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn key_json(
        key_id: &str,
        principal: &str,
        secret: &str,
        scopes: &[&str],
        extra: &str,
    ) -> String {
        let scopes: Vec<String> = scopes.iter().map(|s| format!("\"{s}\"")).collect();
        format!(
            "{{\"key_id\":\"{key_id}\",\"principal\":\"{principal}\",\"key_sha256\":\"{}\",\"allowed_scopes\":[{}]{extra}}}",
            sha256_secret_hex(secret),
            scopes.join(",")
        )
    }

    #[test]
    fn compiles_sd01_c_key_semantics_and_rejects_bad_configs() {
        let good = format!(
            "{{\"service\":\"tentacle\",\"keys\":[{},{}]}}",
            key_json(
                "alice",
                "alice@example",
                "secret-a",
                &["execute", "manifest:read"],
                ""
            ),
            key_json(
                "bob",
                "bob@example",
                "secret-b",
                &["execute"],
                ",\"revoked\":true"
            ),
        );
        let keyring = CallerKeyring::from_json_str(&good).unwrap();
        assert_eq!(keyring.len(), 2);
        assert!(format!("{:?}", keyring).contains("key_count"));
        assert!(!format!("{:?}", keyring).contains("secret-a"));

        let dup_id = format!(
            "{{\"keys\":[{},{}]}}",
            key_json("alice", "a1", "s1", &["execute"], ""),
            key_json("alice", "a2", "s2", &["execute"], ""),
        );
        assert!(CallerKeyring::from_json_str(&dup_id)
            .unwrap_err()
            .contains("duplicate_key_id"));
        let dup_hash = format!(
            "{{\"keys\":[{},{}]}}",
            key_json("alice", "a1", "same", &["execute"], ""),
            key_json("bob", "a2", "same", &["execute"], ""),
        );
        assert!(CallerKeyring::from_json_str(&dup_hash)
            .unwrap_err()
            .contains("duplicate_key_sha256"));
        let bad_service = format!(
            "{{\"service\":\"tuck\",\"keys\":[{}]}}",
            key_json("alice", "alice", "s", &["execute"], "")
        );
        assert!(CallerKeyring::from_json_str(&bad_service).is_err());
        let bad_scope = format!(
            "{{\"keys\":[{}]}}",
            key_json("alice", "alice", "s", &["*"], "")
        );
        assert!(CallerKeyring::from_json_str(&bad_scope).is_err());
        let bad_time = format!(
            "{{\"keys\":[{}]}}",
            key_json(
                "alice",
                "alice",
                "s",
                &["execute"],
                ",\"not_after\":\"2026-12-30\""
            )
        );
        assert!(CallerKeyring::from_json_str(&bad_time)
            .unwrap_err()
            .contains("not_after"));
        let unknown = format!(
            "{{\"keys\":[{}],\"extra\":1}}",
            key_json("alice", "alice", "s", &["execute"], "")
        );
        assert!(CallerKeyring::from_json_str(&unknown).is_err());
        // 重复 scope / 空 scopes / 大写 hash / 非法 key_id
        let dup_scope = format!(
            "{{\"keys\":[{}]}}",
            key_json("alice", "alice", "s", &["execute", "execute"], "")
        );
        assert!(CallerKeyring::from_json_str(&dup_scope).is_err());
        let empty_scopes = format!(
            "{{\"keys\":[{}]}}",
            key_json("alice", "alice", "s", &[], "")
        );
        assert!(CallerKeyring::from_json_str(&empty_scopes).is_err());
        let upper_hash = format!(
            "{{\"keys\":[{{\"key_id\":\"alice\",\"principal\":\"alice\",\"key_sha256\":\"{}\",\"allowed_scopes\":[\"execute\"]}}]}}",
            sha256_secret_hex("s").to_uppercase()
        );
        assert!(CallerKeyring::from_json_str(&upper_hash).is_err());
        let bad_id = format!(
            "{{\"keys\":[{}]}}",
            key_json("bad.id", "alice", "s", &["execute"], "")
        );
        assert!(CallerKeyring::from_json_str(&bad_id).is_err());
    }

    #[test]
    fn verify_bearer_missing_malformed_unknown_mismatch_revoked_expired() {
        let now = 1_800_000_000u64;
        let cfg = format!(
            "{{\"service\":\"tentacle\",\"keys\":[{},{},{}]}}",
            key_json("alice", "alice", "s-alice", &["execute"], ""),
            key_json("revoked", "r", "s-r", &["execute"], ",\"revoked\":true"),
            key_json(
                "expired",
                "e",
                "s-e",
                &["execute"],
                ",\"not_after\":\"2026-12-30T00:00:00Z\""
            ),
        );
        let keyring = CallerKeyring::from_json_str(&cfg).unwrap();
        assert_eq!(keyring.verify_bearer(None, now), CallerAuthOutcome::Missing);
        assert_eq!(
            keyring.verify_bearer(Some("Basic abc"), now),
            CallerAuthOutcome::Invalid(CallerAuthFailure::Malformed)
        );
        assert_eq!(
            keyring.verify_bearer(Some("Bearer no-dot"), now),
            CallerAuthOutcome::Invalid(CallerAuthFailure::Malformed)
        );
        assert_eq!(
            keyring.verify_bearer(Some("Bearer alice.wrong"), now),
            CallerAuthOutcome::Invalid(CallerAuthFailure::HashMismatch)
        );
        assert_eq!(
            keyring.verify_bearer(Some("Bearer unknown.secret"), now),
            CallerAuthOutcome::Invalid(CallerAuthFailure::UnknownKey)
        );
        assert_eq!(
            keyring.verify_bearer(Some("Bearer revoked.s-r"), now),
            CallerAuthOutcome::Invalid(CallerAuthFailure::Revoked)
        );
        let expiry_epoch = parse_rfc3339_utc_epoch_secs("2026-12-30T00:00:00Z").unwrap();
        assert_eq!(
            keyring.verify_bearer(Some("Bearer expired.s-e"), expiry_epoch),
            CallerAuthOutcome::Invalid(CallerAuthFailure::Expired)
        );
        assert_eq!(
            keyring.verify_bearer(Some("Bearer expired.s-e"), expiry_epoch - 1),
            CallerAuthOutcome::Authenticated(AuthenticatedCaller {
                key_id: "expired".into(),
                principal: "e".into(),
                allowed_scopes: vec!["execute".into()],
            })
        );
        // bearer scheme 大小写不敏感，前后空白允许
        assert_eq!(
            keyring.verify_bearer(Some("  bearer alice.s-alice  "), now),
            CallerAuthOutcome::Authenticated(AuthenticatedCaller {
                key_id: "alice".into(),
                principal: "alice".into(),
                allowed_scopes: vec!["execute".into()],
            })
        );
        // 非 hex secret 也按 sha256(secret.as_bytes()) 处理（此处应哈希不匹配，不 panic）
        assert_eq!(
            keyring.verify_bearer(Some("Bearer alice.not-hex!"), now),
            CallerAuthOutcome::Invalid(CallerAuthFailure::HashMismatch)
        );
    }

    #[test]
    fn rfc3339_parser_handles_epoch_and_leap_year() {
        assert_eq!(
            parse_rfc3339_utc_epoch_secs("1970-01-01T00:00:00Z").unwrap(),
            0
        );
        assert_eq!(
            parse_rfc3339_utc_epoch_secs("2026-12-30T00:00:00Z").unwrap(),
            1798588800
        );
        assert!(parse_rfc3339_utc_epoch_secs("2024-02-29T00:00:00Z").is_ok());
        assert!(parse_rfc3339_utc_epoch_secs("2026-02-29T00:00:00Z").is_err());
        assert!(parse_rfc3339_utc_epoch_secs("2026-12-30T00:00:00+00:00").is_err());
        let scopes: HashSet<String> = ["execute".to_string()].into_iter().collect();
        assert!(scopes.contains("execute"));
    }
}
