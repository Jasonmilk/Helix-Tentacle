//! tentacle-http — HTTP 客户端（凭证标签流转，四修正1；Security-2 受控出网）
//!
//! 出网请求强制添加 X-Identity-Label 头，不注入明文凭证。
//! 真实凭证由 Tuck（127.0.0.1:9000）在物理边缘识别标签并注入。
//!
//! Security-2：带 `NetworkPolicy` 构造的客户端提供真实出网边界：
//! - 禁用宿主/环境代理（`no_proxy`），避免绕过 allowlist；
//! - 自定义同源重定向策略（最多 5 跳，每跳校验 scheme/host/port 与策略）；
//! - 自定义 DNS resolver：解析前复核 host allowlist，按策略过滤非公网地址
//!   （普通 hostname 仅公网全局单播；`localhost`/`*.localhost` 仅 loopback）；
//! - 每次请求前显式校验 URL（scheme/host/IP 字面量/userinfo/port）。

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect;
use reqwest::{Client, RequestBuilder, Url};
pub use reqwest;
use std::collections::HashMap;
use std::error::Error as StdError;
use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use tentacle_core::network::NetworkPolicy;

/// X-Identity-Label 头名
pub const IDENTITY_LABEL_HEADER: &str = "X-Identity-Label";

/// 受控网络策略错误（可嵌入 reqwest 错误链，由调用方提取原因映射权限拒绝）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkPolicyError {
    pub reason: String,
}

impl NetworkPolicyError {
    pub fn new(reason: impl Into<String>) -> Self {
        Self { reason: reason.into() }
    }
}

impl fmt::Display for NetworkPolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl StdError for NetworkPolicyError {}

/// 从任意错误链中提取 `NetworkPolicyError` 原因（供传输/工具映射为 PermissionDenied）。
pub fn network_policy_reason(err: &(dyn StdError + 'static)) -> Option<String> {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(e) = current {
        if let Some(policy_error) = e.downcast_ref::<NetworkPolicyError>() {
            return Some(policy_error.reason.clone());
        }
        current = e.source();
    }
    None
}

/// DNS 解析器：解析前复核 host allowlist，解析后过滤非公网地址并绑定本次结果。
struct PolicyResolver {
    policy: NetworkPolicy,
}

impl Resolve for PolicyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self.policy.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            // 解析前复核 host allowlist；IP 字面量不应进入 DNS 路径。
            if host.parse::<IpAddr>().is_ok() {
                return Err(Box::new(NetworkPolicyError::new(format!(
                    "dns_literal_bypass[host={host}]: IP 字面量不应走 DNS 解析"
                ))) as Box<dyn StdError + Send + Sync>);
            }
            if !policy.allows_host(&host) {
                return Err(Box::new(NetworkPolicyError::new(format!(
                    "host_not_allowed[host={host}]: DNS 解析前复核主机不在 allowlist 中"
                ))) as Box<dyn StdError + Send + Sync>);
            }
            let resolved = tokio::net::lookup_host((host.as_str(), 0)).await.map_err(|e| {
                Box::new(NetworkPolicyError::new(format!(
                    "dns_resolution_failed[host={host}]: {e}"
                ))) as Box<dyn StdError + Send + Sync>
            })?;
            let addrs: Vec<std::net::SocketAddr> = resolved.collect();
            let ips: Vec<IpAddr> = addrs.iter().map(|addr| addr.ip()).collect();
            let filtered = policy
                .filter_resolved_ips(&host, &ips)
                .map_err(|reason| {
                    Box::new(NetworkPolicyError::new(reason)) as Box<dyn StdError + Send + Sync>
                })?;
            // 只返回通过策略的地址，绑定本次连接（hyper 不会二次 DNS 查询）。
            let permitted: Vec<std::net::SocketAddr> = addrs
                .into_iter()
                .filter(|addr| filtered.contains(&addr.ip()))
                .collect();
            let iter: Addrs = Box::new(permitted.into_iter());
            Ok(iter)
        })
    }
}

fn has_credentials(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn origin_of(url: &Url) -> Result<(String, String, Option<u16>), String> {
    let scheme = url.scheme().to_ascii_lowercase();
    let host = url
        .host_str()
        .ok_or_else(|| "host_missing: URL 缺少主机名".to_string())?
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    Ok((scheme, host, url.port_or_known_default()))
}

fn build_controlled_client(policy: NetworkPolicy) -> Result<Client, String> {
    let redirect_policy = {
        let policy = policy.clone();
        redirect::Policy::custom(move |attempt| {
            let next = attempt.url();
            if attempt.previous().len() > 5 {
                return attempt.error(NetworkPolicyError::new(
                    "network_policy_redirect_denied[reason=redirect_limit_exceeded max_hops=5]: \
                     重定向超过最多 5 跳",
                ));
            }
            let next_check = policy.check_url_parts(
                next.scheme(),
                next.host_str().unwrap_or(""),
                next.port(),
                has_credentials(next),
            );
            if let Err(reason) = next_check {
                return attempt.error(NetworkPolicyError::new(format!(
                    "network_policy_redirect_denied[reason={reason}]: 重定向目标被策略拒绝"
                )));
            }
            let previous = match attempt.previous().last() {
                Some(prev) => prev,
                None => {
                    return attempt.error(NetworkPolicyError::new(
                        "network_policy_redirect_denied[reason=missing_previous_url]: \
                         重定向链缺少上一跳 URL",
                    ))
                }
            };
            let prev_origin = match origin_of(previous) {
                Ok(origin) => origin,
                Err(reason) => {
                    return attempt.error(NetworkPolicyError::new(format!(
                        "network_policy_redirect_denied[reason={reason}]: 上一跳 URL 非法"
                    )))
                }
            };
            let next_origin = match origin_of(next) {
                Ok(origin) => origin,
                Err(reason) => {
                    return attempt.error(NetworkPolicyError::new(format!(
                        "network_policy_redirect_denied[reason={reason}]: 重定向目标 URL 非法"
                    )))
                }
            };
            if prev_origin != next_origin {
                return attempt.error(NetworkPolicyError::new(format!(
                    "network_policy_redirect_denied[reason=cross_origin from={}://{}:{:?} \
                     to={}://{}:{:?}]: 只允许同源重定向（scheme/host/port 不变）",
                    prev_origin.0, prev_origin.1, prev_origin.2,
                    next_origin.0, next_origin.1, next_origin.2
                )));
            }
            attempt.follow()
        })
    };
    let resolver = Arc::new(PolicyResolver { policy: policy.clone() });
    Client::builder()
        // 禁用宿主/环境代理：代理会绕过 Python 侧/策略侧的目标判定。
        .no_proxy()
        .redirect(redirect_policy)
        .dns_resolver(resolver)
        .build()
        .map_err(|e| format!("构建受控 HTTP 客户端失败: {e}"))
}

/// 带凭证标签的 HTTP 客户端（可选受控网络策略）
#[derive(Clone)]
pub struct IdentityHttpClient {
    client: Client,
    identity_labels: HashMap<String, String>,
    policy: Option<NetworkPolicy>,
}

impl IdentityHttpClient {
    /// 无策略客户端（仅兼容旧调用；Security-2 出网工具必须用 `with_policy`）。
    pub fn new() -> Self {
        Self {
            client: Client::new(),
            identity_labels: HashMap::new(),
            policy: None,
        }
    }

    /// 无策略客户端（带标签；仅兼容旧调用）。
    pub fn with_identity_labels(labels: HashMap<String, String>) -> Self {
        Self {
            client: Client::new(),
            identity_labels: labels,
            policy: None,
        }
    }

    /// 受控客户端：按 `NetworkPolicy` 构建（禁用代理、同源重定向、DNS 过滤）。
    pub fn with_policy(
        policy: NetworkPolicy,
        labels: HashMap<String, String>,
    ) -> Result<Self, String> {
        let client = build_controlled_client(policy.clone())?;
        Ok(Self {
            client,
            identity_labels: labels,
            policy: Some(policy),
        })
    }

    pub fn add_label(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.identity_labels.insert(key.into(), value.into());
        self
    }

    pub fn identity_labels(&self) -> &HashMap<String, String> {
        &self.identity_labels
    }

    pub fn policy(&self) -> Option<&NetworkPolicy> {
        self.policy.as_ref()
    }

    /// 解析并校验 URL（若配置策略则执行 scheme/host/IP/userinfo/port 校验）。
    /// 任何 `send()` 之前调用；策略错误返回 `NetworkPolicyError`。
    pub fn validate_url(&self, url: &str) -> Result<Url, NetworkPolicyError> {
        let parsed = Url::parse(url).map_err(|e| {
            NetworkPolicyError::new(format!("invalid_url: 无法解析 URL: {e}"))
        })?;
        if let Some(policy) = &self.policy {
            let host = parsed.host_str().unwrap_or("");
            policy
                .check_url_parts(
                    parsed.scheme(),
                    host,
                    parsed.port(),
                    has_credentials(&parsed),
                )
                .map_err(NetworkPolicyError::new)?;
        }
        Ok(parsed)
    }

    /// 校验通过的 GET builder（策略拒绝时在构造请求前报错）。
    pub fn get_checked(&self, url: &str) -> Result<RequestBuilder, NetworkPolicyError> {
        self.validate_url(url)?;
        Ok(self.get(url))
    }

    pub fn get(&self, url: &str) -> RequestBuilder {
        self.apply_labels(self.client.get(url))
    }

    pub fn post(&self, url: &str) -> RequestBuilder {
        self.apply_labels(self.client.post(url))
    }

    pub fn put(&self, url: &str) -> RequestBuilder {
        self.apply_labels(self.client.put(url))
    }

    pub fn delete(&self, url: &str) -> RequestBuilder {
        self.apply_labels(self.client.delete(url))
    }

    pub fn patch(&self, url: &str) -> RequestBuilder {
        self.apply_labels(self.client.patch(url))
    }

    fn apply_labels(&self, builder: RequestBuilder) -> RequestBuilder {
        if self.identity_labels.is_empty() {
            return builder;
        }
        let header_value = self
            .identity_labels
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join(", ");
        builder.header(IDENTITY_LABEL_HEADER, header_value)
    }

    pub fn inner(&self) -> &Client {
        &self.client
    }
}

impl Default for IdentityHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn policy(entries: &[&str]) -> NetworkPolicy {
        NetworkPolicy::from_entries(&entries.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .unwrap()
    }

    #[test]
    fn test_new_client_no_labels() {
        let client = IdentityHttpClient::new();
        assert!(client.identity_labels().is_empty());
        assert!(client.policy().is_none());
    }

    #[test]
    fn test_with_identity_labels() {
        let mut labels = HashMap::new();
        labels.insert("weibo".to_string(), "session_1".to_string());
        let client = IdentityHttpClient::with_identity_labels(labels);
        assert_eq!(
            client.identity_labels().get("weibo"),
            Some(&"session_1".to_string())
        );
    }

    #[test]
    fn test_add_label() {
        let client = IdentityHttpClient::new().add_label("weibo", "session_1");
        assert_eq!(client.identity_labels().len(), 1);
    }

    #[test]
    fn test_get_request_includes_identity_label_header() {
        let client = IdentityHttpClient::new().add_label("weibo", "session_1");
        let req = client.get("http://example.com/test").build().unwrap();
        let header = req.headers().get("X-Identity-Label").unwrap();
        assert_eq!(header.to_str().unwrap(), "weibo=session_1");
    }

    #[test]
    fn test_no_labels_no_header() {
        let client = IdentityHttpClient::new();
        let req = client.get("http://example.com/test").build().unwrap();
        assert!(req.headers().get("X-Identity-Label").is_none());
    }

    #[test]
    fn test_multiple_labels_joined() {
        let labels = HashMap::new();
        let client = IdentityHttpClient::with_policy(policy(&["example.com"]), labels)
            .unwrap()
            .add_label("weibo", "session_1")
            .add_label("github", "token_2");
        let req = client.get("http://example.com/test").build().unwrap();
        let header = req
            .headers()
            .get("X-Identity-Label")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(header.contains("weibo=session_1"));
        assert!(header.contains("github=token_2"));
    }

    #[test]
    fn controlled_validate_url_denies_non_allowlisted_and_credentials_before_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let client =
            IdentityHttpClient::with_policy(policy(&["example.com"]), HashMap::new()).unwrap();

        let err = client
            .validate_url(&format!("http://127.0.0.1:{}/canary", addr.port()))
            .unwrap_err();
        assert!(err.reason.contains("ip_literal_not_allowed"), "{err}");

        let err = client
            .validate_url("http://user:pass@example.com/")
            .unwrap_err();
        assert!(err.reason.contains("credentials_not_allowed"), "{err}");

        let err = client.validate_url("ftp://example.com/").unwrap_err();
        assert!(err.reason.contains("scheme_not_allowed"), "{err}");

        let err = client.validate_url("http://other.example.net/").unwrap_err();
        assert!(err.reason.contains("host_not_allowed"), "{err}");

        assert!(client
            .get_checked(&format!("http://127.0.0.1:{}/canary", addr.port()))
            .is_err());

        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("受策略拒绝前不得触网: {other:?}"),
        }
    }

    async fn serve_once(body: &'static str, extra_headers: &'static str) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n{}",
                    body.len(),
                    extra_headers,
                    body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        addr
    }

    #[tokio::test]
    async fn controlled_client_reaches_explicit_ip_literal_and_ignores_env_proxy() {
        let addr = serve_once("ok", "").await;
        // 故意设置不可用代理：no_proxy() 必须忽略环境代理直接连接目标。
        let old_http = std::env::var_os("HTTP_PROXY");
        let old_all = std::env::var_os("ALL_PROXY");
        std::env::set_var("HTTP_PROXY", "http://127.0.0.1:9");
        std::env::set_var("ALL_PROXY", "http://127.0.0.1:9");

        let client = IdentityHttpClient::with_policy(
            policy(&["127.0.0.1"]),
            HashMap::new(),
        )
        .unwrap();
        let url = format!("http://127.0.0.1:{}/", addr.port());
        let response = client.get_checked(&url).unwrap().send().await;

        match old_http {
            Some(v) => std::env::set_var("HTTP_PROXY", v),
            None => std::env::remove_var("HTTP_PROXY"),
        }
        match old_all {
            Some(v) => std::env::set_var("ALL_PROXY", v),
            None => std::env::remove_var("ALL_PROXY"),
        }

        let response = response.expect("受控客户端应直连显式 IP 字面量而不是环境代理");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.text().await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn controlled_client_allows_explicit_localhost_entry_to_reach_loopback() {
        let addr = serve_once("local-ok", "").await;
        let client = IdentityHttpClient::with_policy(policy(&["localhost"]), HashMap::new()).unwrap();
        let url = format!("http://localhost:{}/", addr.port());
        let response = client
            .get_checked(&url)
            .unwrap()
            .send()
            .await
            .expect("显式 localhost 条目应允许 loopback");
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.text().await.unwrap(), "local-ok");
    }

    #[tokio::test]
    async fn controlled_client_rejects_cross_origin_redirect_per_hop() {
        let target = serve_once("secret", "").await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect_addr = listener.local_addr().unwrap();
        let target_url = format!("http://127.0.0.1:{}/secret", target.port());
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    target_url
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        let client =
            IdentityHttpClient::with_policy(policy(&["127.0.0.1"]), HashMap::new()).unwrap();
        let url = format!("http://127.0.0.1:{}/redirect", redirect_addr.port());
        let err = client
            .get_checked(&url)
            .unwrap()
            .send()
            .await
            .expect_err("跨端口重定向必须被拒绝");
        let reason = network_policy_reason(&err).expect("错误链应包含 NetworkPolicyError");
        assert!(reason.contains("cross_origin"), "{reason}");
    }

    #[tokio::test]
    async fn controlled_client_rejects_redirect_loop_beyond_five_hops() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://127.0.0.1:{}/loop", addr.port());
        let location = url.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });

        let client =
            IdentityHttpClient::with_policy(policy(&["127.0.0.1"]), HashMap::new()).unwrap();
        let err = client
            .get_checked(&url)
            .unwrap()
            .send()
            .await
            .expect_err("超过 5 跳重定向必须失败");
        let reason = network_policy_reason(&err).expect("错误链应包含 NetworkPolicyError");
        assert!(reason.contains("redirect_limit_exceeded"), "{reason}");
    }
}
