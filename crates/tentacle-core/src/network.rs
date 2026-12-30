//! 网络 allowlist 策略（Security-2）
//!
//! 单一来源：manifest `permissions.network` 的语法校验与目标判定都在这里完成；
//! HTTP 客户端与权限门共用本模块，不各自实现一套规则。
//!
//! 规则（默认拒绝）：
//! - 条目只允许：
//!   - 精确 DNS 主机名（如 `example.com`、`localhost`）；
//!   - 通配子域 `*.example.com`（匹配子域，不匹配 apex）；`*` 单独条目拒绝；
//!   - IPv4 / IPv6 字面量（IPv6 可带方括号；用于显式允许该地址）。
//!   条目拒绝 scheme、path、port、userinfo、空白/控制字符、非法 DNS 标签。
//! - URL 只允许 `http` / `https`，拒绝带 userinfo 的 URL。
//! - IP 字面量 URL：必须与 allowlist 中的精确 IP 条目一致；但链路本地与云元数据地址
//!   （`169.254.0.0/16`、`fe80::/10`、`100.100.100.200`、`168.63.129.16`、`fd00:ec2::254`）
//!   无论是否被显式列出都无条件拒绝（E0 / ADR-0006）。loopback/RFC1918/其它 ULA 私网
//!   仍可由操作者显式 IP 条目允许。
//! - 主机名 URL：必须先匹配主机名条目；其 DNS 解析结果只允许公网全局单播地址；
//!   `localhost` / `*.localhost` 显式主机条目允许解析到 loopback（仅 loopback）。
//!   普通 hostname 解析到 private/link-local/metadata 等非公网地址一律拒绝
//!   （即使 allowlist 里另有该 IP 条目），防止 hostname allowlist 被 DNS rebinding
//!   当成私有网络跳板；私有网络访问必须由操作者直接写 IP 字面量条目。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// 主机名匹配规则
#[derive(Debug, Clone, PartialEq, Eq)]
enum HostRule {
    Exact(String),
    /// `*.suffix`：匹配任意级子域，不匹配 suffix 本身
    WildcardSuffix(String),
}

/// 解析后的网络 allowlist（静态、不可变）
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetworkPolicy {
    hosts: Vec<HostRule>,
    ips: Vec<IpAddr>,
}

impl NetworkPolicy {
    /// 从 `permissions.network` 解析；任何非法条目都返回具名错误。
    pub fn from_entries(entries: &[String]) -> Result<Self, String> {
        let mut policy = Self::default();
        for entry in entries {
            let rule = parse_entry(entry)?;
            match rule {
                EntryRule::Host(host) => {
                    let rule = HostRule::Exact(host);
                    if !policy.hosts.contains(&rule) {
                        policy.hosts.push(rule);
                    }
                }
                EntryRule::Wildcard(suffix) => {
                    let rule = HostRule::WildcardSuffix(suffix);
                    if !policy.hosts.contains(&rule) {
                        policy.hosts.push(rule);
                    }
                }
                EntryRule::Ip(ip) => {
                    let ip = canonical_ip(ip);
                    if is_link_local_or_metadata_ip(ip) {
                        return Err(format!(
                            "ip_literal_forbidden[entry={}]: 链路本地/云元数据地址禁止写入 permissions.network",
                            entry
                        ));
                    }
                    if !policy.ips.contains(&ip) {
                        policy.ips.push(ip);
                    }
                }
            }
        }
        Ok(policy)
    }

    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty() && self.ips.is_empty()
    }

    pub fn host_count(&self) -> usize {
        self.hosts.len()
    }

    pub fn ip_count(&self) -> usize {
        self.ips.len()
    }

    /// 主机名是否命中 allowlist 主机模式（IP 字面量不参与主机名匹配）。
    pub fn allows_host(&self, host: &str) -> bool {
        let normalized = normalize_hostname(host);
        if normalized.is_empty() || normalized.parse::<IpAddr>().is_ok() {
            return false;
        }
        self.hosts.iter().any(|rule| match rule {
            HostRule::Exact(expected) => normalized == *expected,
            HostRule::WildcardSuffix(suffix) => {
                normalized.len() > suffix.len() + 1
                    && normalized.ends_with(suffix)
                    && normalized.as_bytes()[normalized.len() - suffix.len() - 1] == b'.'
            }
        })
    }

    /// 校验 URL 的 scheme/host/port/凭据部分（在发起任何请求前调用）。
    pub fn check_url_parts(
        &self,
        scheme: &str,
        host: &str,
        port: Option<u16>,
        has_credentials: bool,
    ) -> Result<(), String> {
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return Err(format!(
                "scheme_not_allowed[scheme={}]: 只允许 http/https",
                scheme
            ));
        }
        if has_credentials {
            return Err("credentials_not_allowed: URL 不得携带 userinfo".to_string());
        }
        if port == Some(0) {
            return Err("port_not_allowed[port=0]: 端口必须为 1..=65535".to_string());
        }
        let raw = host.trim();
        if raw.is_empty() {
            return Err("host_missing: URL 缺少主机名".to_string());
        }
        let unbracketed = raw
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw);
        if let Ok(ip) = unbracketed.parse::<IpAddr>() {
            let canonical = canonical_ip(ip);
            if is_link_local_or_metadata_ip(canonical) {
                return Err(format!(
                    "ip_literal_forbidden[host={}]: 链路本地/云元数据地址无条件拒绝",
                    raw
                ));
            }
            if self.ips.contains(&canonical) {
                return Ok(());
            }
            return Err(format!(
                "ip_literal_not_allowed[host={}]: IP 字面量未在 permissions.network 显式列出",
                raw
            ));
        }
        let normalized = normalize_hostname(raw);
        if !is_valid_domain(&normalized) {
            return Err(format!(
                "host_invalid[host={}]: 主机名不是合法 ASCII DNS 名",
                raw
            ));
        }
        if self.allows_host(&normalized) {
            Ok(())
        } else {
            Err(format!(
                "host_not_allowed[host={}]: 主机不在 permissions.network allowlist 中",
                normalized
            ))
        }
    }

    /// 校验/过滤 DNS 解析结果；返回可连接地址（只含允许地址）。
    ///
    /// - 空结果视为失败（默认拒绝）；
    /// - 普通 hostname 只过滤出公网全局单播地址；任何非公网地址被丢弃；
    /// - `localhost` / `*.localhost` 额外允许 loopback 地址；
    /// - 全部被拒绝时返回 `dns_resolved_to_disallowed_address[...]`。
    pub fn filter_resolved_ips(&self, host: &str, ips: &[IpAddr]) -> Result<Vec<IpAddr>, String> {
        if ips.is_empty() {
            return Err(format!("dns_no_addresses[host={}]: DNS 未返回地址", host));
        }
        let raw = host.trim();
        let unbracketed = raw
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw);
        if let Ok(ip) = unbracketed.parse::<IpAddr>() {
            let canonical = canonical_ip(ip);
            if is_link_local_or_metadata_ip(canonical) {
                return Err(format!(
                    "ip_literal_forbidden[host={}]: 链路本地/云元数据地址无条件拒绝",
                    raw
                ));
            }
            if self.ips.contains(&canonical) {
                return Ok(vec![ip]);
            }
            return Err(format!(
                "dns_resolved_to_disallowed_address[host={}]: IP 字面量未在 allowlist 中",
                raw
            ));
        }

        let normalized = normalize_hostname(raw);
        if !self.allows_host(&normalized) {
            return Err(format!(
                "host_not_allowed[host={}]: DNS 解析前复核主机不在 allowlist 中",
                normalized
            ));
        }
        let local_host = normalized == "localhost" || normalized.ends_with(".localhost");
        let mut allowed = Vec::new();
        let mut blocked = Vec::new();
        for ip in ips {
            let canonical = canonical_ip(*ip);
            let permitted = is_public_ip(canonical) || (local_host && is_loopback_ip(canonical));
            if permitted {
                allowed.push(*ip);
            } else {
                blocked.push(ip.to_string());
            }
        }
        if allowed.is_empty() {
            return Err(format!(
                "dns_resolved_to_disallowed_address[host={} blocked=[{}]]: \
                 解析结果不是公网全局单播地址（普通主机名禁止触达 private/link-local/metadata；本地访问需显式 IP 字面量或 localhost 主机条目）",
                normalized,
                blocked.join(",")
            ));
        }
        Ok(allowed)
    }
}

enum EntryRule {
    Host(String),
    Wildcard(String),
    Ip(IpAddr),
}

fn parse_entry(entry: &str) -> Result<EntryRule, String> {
    if entry.trim().is_empty() {
        return Err("network entry must not be empty".to_string());
    }
    if entry.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(format!(
            "network entry contains whitespace/control characters: {entry:?}"
        ));
    }
    if entry.contains('/') || entry.contains('@') || entry.contains('?') || entry.contains('#') {
        return Err(format!(
            "network entry must be a host pattern or IP literal, not URL/path: {entry:?}"
        ));
    }
    let unbracketed = entry.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
    if let Some(inner) = unbracketed {
        let ip = inner.parse::<IpAddr>().map_err(|_| {
            format!("invalid_network_entry[entry={entry}]: 方括号内不是合法 IP 字面量")
        })?;
        return Ok(EntryRule::Ip(ip));
    }
    if let Ok(ip) = entry.parse::<IpAddr>() {
        return Ok(EntryRule::Ip(ip));
    }
    if entry == "*" {
        return Err("invalid_network_entry[entry=*]: 禁止全量通配符，至少写明确主机/子域".into());
    }
    if let Some(suffix) = entry.strip_prefix("*.") {
        let suffix = normalize_hostname(suffix);
        if suffix.is_empty() || !suffix.contains('.') {
            return Err(format!(
                "invalid_network_entry[entry={entry}]: 通配子域后缀至少需要两段（拒绝 *.com 这类过宽模式）"
            ));
        }
        if !is_valid_domain(&suffix) || suffix.parse::<IpAddr>().is_ok() {
            return Err(format!(
                "invalid_network_entry[entry={entry}]: 通配子域后缀不是合法 DNS 名"
            ));
        }
        return Ok(EntryRule::Wildcard(suffix));
    }
    if entry.contains('*') {
        return Err(format!(
            "invalid_network_entry[entry={entry}]: 通配符只支持前缀 '*.' 形式"
        ));
    }
    let normalized = normalize_hostname(entry);
    if !is_valid_domain(&normalized) || normalized.parse::<IpAddr>().is_ok() {
        return Err(format!(
            "invalid_network_entry[entry={entry}]: 不是合法 DNS 主机名或 IP 字面量"
        ));
    }
    Ok(EntryRule::Host(normalized))
}

fn normalize_hostname(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn is_valid_domain(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 253 || !domain.is_ascii() {
        return false;
    }
    domain.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// 规范化 IP：IPv4-mapped IPv6 视为对应 IPv4（用于公网/本地分类与 allowlist 匹配）。
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

/// 链路本地或云元数据地址：显式 IP 字面量允许规则也永远不能放行。
pub fn is_link_local_or_metadata_ip(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let link_local = o[0] == 169 && o[1] == 254;
            let alibaba_metadata = v4 == Ipv4Addr::new(100, 100, 100, 200);
            let azure_wireserver = v4 == Ipv4Addr::new(168, 63, 129, 16);
            link_local || alibaba_metadata || azure_wireserver
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            let link_local = (seg[0] & 0xffc0) == 0xfe80;
            let aws_imds_v6 = v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
            link_local || aws_imds_v6
        }
    }
}

/// 是否公网全局单播（默认拒绝所有特殊/私有/元数据/保留段）。
pub fn is_public_ip(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback(),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    // Azure WireServer/metadata special address（常见元数据端点，显式封禁）
    if ip == Ipv4Addr::new(168, 63, 129, 16) {
        return false;
    }
    let o = ip.octets();
    if o[0] == 0 || o[0] == 10 || o[0] == 127 {
        return false; // 0.0.0.0/8, 10/8, 127/8
    }
    if o[0] == 100 && (64..=127).contains(&o[1]) {
        return false; // 100.64/10 CGNAT（含 100.100.100.200 元数据地址）
    }
    if o[0] == 169 && o[1] == 254 {
        return false; // 169.254/16 link-local（含 169.254.169.254 元数据）
    }
    if o[0] == 172 && (16..=31).contains(&o[1]) {
        return false; // 172.16/12
    }
    if o[0] == 192 && o[1] == 168 {
        return false; // 192.168/16
    }
    if o[0] == 192 && o[1] == 0 && (o[2] == 0 || o[2] == 2) {
        return false; // 192.0.0/24 IETF（含 192.0.0.192 元数据）、192.0.2/24 文档
    }
    if o[0] == 192 && o[1] == 88 && o[2] == 99 {
        return false; // 192.88.99/24 6to4 relay
    }
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return false; // 198.18/15 benchmarking
    }
    if o[0] == 198 && o[1] == 51 && o[2] == 100 {
        return false; // 198.51.100/24 文档
    }
    if o[0] == 203 && o[1] == 0 && o[2] == 113 {
        return false; // 203.0.113/24 文档
    }
    if o[0] >= 224 {
        return false; // multicast 224/4、保留 240/4、broadcast
    }
    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    // 只允许 2000::/3 全局单播；其余（::, ::1, fc00::/7, fe80::/10, ff00::/8 等）默认拒绝
    if (seg[0] & 0xe000) != 0x2000 {
        return false;
    }
    // 2001:db8::/32 文档
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return false;
    }
    // 2001::/32 Teredo
    if seg[0] == 0x2001 && seg[1] == 0 {
        return false;
    }
    // 2001:10::/28 ORCHID / 2001:20::/28 ORCHIDv2
    if seg[0] == 0x2001 && ((seg[1] & 0xfff0) == 0x0010 || (seg[1] & 0xfff0) == 0x0020) {
        return false;
    }
    // 2001:2::/48 benchmarking
    if seg[0] == 0x2001 && seg[1] == 0x0002 {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(entries: &[&str]) -> NetworkPolicy {
        NetworkPolicy::from_entries(&entries.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .expect("valid policy")
    }

    #[test]
    fn grammar_rejects_broad_wildcards_urls_paths_ports_and_bad_labels() {
        for bad in [
            "",
            " ",
            "*",
            "*.",
            "*.com",
            "http://example.com",
            "example.com/path",
            "example.com:443",
            "user@example.com",
            "bad host",
            "bad_host",
            "-bad.example.com",
            "bad-.example.com",
            "a..b",
            "例え.テスト",
            "[not-ip]",
        ] {
            assert!(
                NetworkPolicy::from_entries(&[bad.to_string()]).is_err(),
                "entry should be rejected: {bad:?}"
            );
        }
        let ok = policy(&["example.com.", "*.api.example.com", "127.0.0.1", "[::1]"]);
        assert_eq!(ok.host_count(), 2);
        assert_eq!(ok.ip_count(), 2);
    }

    #[test]
    fn host_matching_is_exact_or_wildcard_subdomain_only() {
        let p = policy(&["example.com", "*.wild.test"]);
        assert!(p.allows_host("example.com"));
        assert!(p.allows_host("EXAMPLE.COM."));
        assert!(!p.allows_host("www.example.com"));
        assert!(!p.allows_host("badexample.com"));
        assert!(p.allows_host("a.wild.test"));
        assert!(p.allows_host("a.b.wild.test"));
        assert!(!p.allows_host("wild.test"));
        assert!(!p.allows_host("127.0.0.1"));
    }

    #[test]
    fn check_url_parts_enforces_scheme_credentials_host_and_ip_literals() {
        let p = policy(&["example.com", "127.0.0.1", "::1", "10.0.0.5"]);
        assert!(p
            .check_url_parts("http", "example.com", Some(80), false)
            .is_ok());
        assert!(p
            .check_url_parts("https", "EXAMPLE.com.", None, false)
            .is_ok());
        assert!(p
            .check_url_parts("http", "example.com", Some(80), true)
            .unwrap_err()
            .contains("credentials_not_allowed"));
        assert!(p
            .check_url_parts("ftp", "example.com", None, false)
            .unwrap_err()
            .contains("scheme_not_allowed"));
        assert!(p
            .check_url_parts("http", "other.example.com", None, false)
            .unwrap_err()
            .contains("host_not_allowed"));
        // IP 字面量需精确条目（含括号 IPv6）
        assert!(p
            .check_url_parts("http", "127.0.0.1", Some(8080), false)
            .is_ok());
        assert!(p
            .check_url_parts("http", "[::1]", Some(8080), false)
            .is_ok());
        assert!(p
            .check_url_parts("http", "10.0.0.5", Some(80), false)
            .is_ok());
        assert!(p
            .check_url_parts("http", "10.0.0.6", Some(80), false)
            .unwrap_err()
            .contains("ip_literal_not_allowed"));
        // 带 IPv4-mapped 视作 IPv4 精确匹配
        assert!(p
            .check_url_parts("http", "[::ffff:127.0.0.1]", Some(80), false)
            .is_ok());
    }

    #[test]
    fn public_ip_classification_blocks_private_loopback_link_local_metadata_and_special() {
        for non_public in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "100.100.100.200",
            "127.0.0.1",
            "169.254.1.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "192.0.0.192",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "168.63.129.16",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
        ] {
            let ip: IpAddr = non_public.parse().unwrap();
            assert!(!is_public_ip(ip), "must be non-public: {non_public}");
        }
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(is_public_ip(ip), "must be public: {public}");
        }
    }

    #[test]
    fn dns_filter_allows_public_for_allowed_host_and_blocks_private_rebinding() {
        let p = policy(&["example.com", "localhost", "127.0.0.9"]);
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        let private: IpAddr = "10.0.0.1".parse().unwrap();
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let metadata: IpAddr = "169.254.169.254".parse().unwrap();

        // 公网地址允许；混合结果时只保留公网地址
        assert_eq!(
            p.filter_resolved_ips("example.com", &[public]).unwrap(),
            vec![public]
        );
        assert_eq!(
            p.filter_resolved_ips("example.com", &[public, private])
                .unwrap(),
            vec![public]
        );

        // 普通 hostname 解析到 loopback/private/metadata 一律拒绝（即使 IP 在 allowlist 中）
        for ip in [loopback, private, metadata] {
            let err = p.filter_resolved_ips("example.com", &[ip]).unwrap_err();
            assert!(err.contains("dns_resolved_to_disallowed_address"), "{err}");
        }

        // localhost 显式条目允许 loopback（仍拒绝非 loopback）
        assert_eq!(
            p.filter_resolved_ips("localhost", &[loopback]).unwrap(),
            vec![loopback]
        );
        let err = p.filter_resolved_ips("localhost", &[private]).unwrap_err();
        assert!(err.contains("dns_resolved_to_disallowed_address"), "{err}");
        assert!(p.filter_resolved_ips("localhost", &[]).is_err());
        // 未在 allowlist 的主机 DNS 前复核拒绝
        let err = p.filter_resolved_ips("evil.test", &[public]).unwrap_err();
        assert!(err.contains("host_not_allowed"), "{err}");
    }

    #[test]
    fn explicit_ip_literal_allows_private_loopback_ula_but_unconditionally_rejects_link_local_and_metadata() {
        // 私网、loopback、其它 ULA 私网仍由显式 IP 条目允许
        let p = policy(&[
            "10.1.2.3", "172.16.0.9", "192.168.1.20", "127.0.0.1", "[::1]", "fd12::1",
        ]);
        for host in [
            "10.1.2.3", "172.16.0.9", "192.168.1.20", "127.0.0.1", "[::1]", "fd12::1",
        ] {
            assert!(
                p.check_url_parts("http", host, Some(8080), false).is_ok(),
                "private explicit ip should remain allowed: {host}"
            );
        }
        // 即使有 IP 条目，普通主机名解析到私网 IP 也不允许
        let err = p
            .filter_resolved_ips("metadata.test", &["10.1.2.3".parse().unwrap()])
            .unwrap_err();
        assert!(err.contains("host_not_allowed"), "{err}");

        // E0：链路本地/云元数据地址无论是否显式列出都必须拒绝
        let forbidden = [
            "169.254.169.254",
            "169.254.1.1",
            "100.100.100.200",
            "168.63.129.16",
            "fe80::1",
            "[fe80::1]",
            "febf::1",
            "fd00:ec2::254",
            "::ffff:169.254.169.254",
        ];
        for host in forbidden {
            let err = NetworkPolicy::from_entries(&[host.to_string()])
                .expect_err(&format!("allowlist must reject forbidden entry: {host}"));
            assert!(err.contains("ip_literal_forbidden"), "{host}: {err}");
            let ip: IpAddr = host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse()
                .unwrap();
            assert!(
                is_link_local_or_metadata_ip(ip),
                "predicate must classify forbidden address: {host}"
            );
        }
        // 运行时入口同样兜底拒绝（即便未来出现绕过编译的路径）
        let p_for_private = policy(&["10.1.2.3"]);
        for host in forbidden {
            let err = p_for_private
                .check_url_parts("http", host, None, false)
                .unwrap_err();
            assert!(
                err.contains("ip_literal_forbidden") || err.contains("ip_literal_not_allowed"),
                "{host}: {err}"
            );
            let ip: IpAddr = host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse()
                .unwrap();
            if is_link_local_or_metadata_ip(ip) {
                let err = p_for_private
                    .filter_resolved_ips(host, &[ip])
                    .unwrap_err();
                assert!(err.contains("ip_literal_forbidden"), "{host}: {err}");
            }
        }
    }
}
