//! targeted_scraper — 定向爬取工具（首个内置工具）
//!
//! 白皮书 §3.4 / 附录 A：定向爬取 + 渐进式觅食 + 布隆过滤器端到端验证。
//!
//! # 核心能力
//! - HTTP 请求（IdentityHttpClient，凭证标签流转，四修正1）
//! - 渐进式觅食（ForagingEvaluator，信息增益评估，边缘价值递减时自动终止）
//! - 布隆过滤器对接（可选 bloom feature，四修正2，本地全局已见熵）
//! - HTML 解析（简单正则去除标签，提取纯文本）
//!
//! # 设计原则
//! - 统计优先，LLM 兜底：信息增益评估用纯统计方法（Jaccard/TF-IDF），0 Token
//! - 极致节能：渐进式觅食在信息增益低于阈值时自动终止，避免无效爬取
//! - 凭证标签流转：出网请求只携带 X-Identity-Label，明文凭证由 Tuck 注入

use crate::forager::{ForageDecision, ForagingEvaluator, ForageStopReason};
use tentacle_core::error::ToolError;
use tentacle_core::manifest::Manifest;
use tentacle_core::network::NetworkPolicy;
use tentacle_core::permission::{ExecutionSurface, PermissionGate};
use tentacle_core::tool::{ExecutionRequest, StopReason, Tool, ToolOutput};
use tentacle_http::{network_policy_reason, IdentityHttpClient, NetworkPolicyError};

/// 定向爬取工具
///
/// 首个内置工具，演示"HTTP 客户端 + 渐进式觅食 + 布隆过滤器"的完整链路。
pub struct TargetedScraper {
    manifest: Manifest,
    http_client: IdentityHttpClient,
}

impl TargetedScraper {
    /// 创建定向爬取工具
    pub fn new(manifest: Manifest) -> Self {
        Self {
            manifest,
            http_client: IdentityHttpClient::new(),
        }
    }

    /// 带凭证标签创建
    pub fn with_identity_labels(
        manifest: Manifest,
        labels: std::collections::HashMap<String, String>,
    ) -> Self {
        Self {
            manifest,
            http_client: IdentityHttpClient::with_identity_labels(labels),
        }
    }

    fn policy_denied(&self, reason: &str) -> ToolError {
        ToolError::PermissionDenied(format!(
            "permission_denied[tool={} layer=native-http]: network_policy_denied[{}]",
            self.manifest.name, reason
        ))
    }

    fn map_policy_error(&self, err: NetworkPolicyError) -> ToolError {
        if err.reason.starts_with("invalid_url") {
            ToolError::InvalidParams(err.reason)
        } else {
            self.policy_denied(&err.reason)
        }
    }

    /// 执行定向爬取（同步阻塞，内部创建 tokio runtime）
    fn scrape(
        &self,
        http_client: &IdentityHttpClient,
        req: &ExecutionRequest,
    ) -> Result<ToolOutput, ToolError> {
        // 解析参数
        let params = &req.params;
        let urls: Vec<String> = params
            .get("urls")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let query = params
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let threshold_delta = params
            .get("threshold_delta")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.15);

        let max_pages = params
            .get("max_pages_per_session")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .unwrap_or(50);

        if urls.is_empty() {
            return Err(ToolError::InvalidParams("urls 参数不能为空".to_string()));
        }

        // Security-2：所有初始 URL 在创建 runtime / 任何 send() 之前统一校验；
        // 任一 URL 被策略拒绝即整体拒绝，避免前序 URL 已产生网络副作用后才失败。
        for url in &urls {
            http_client
                .validate_url(url)
                .map_err(|e| self.map_policy_error(e))?;
        }

        // 创建觅食评估器
        let mut evaluator = ForagingEvaluator::new(&query, threshold_delta, max_pages);

        // 布隆过滤器对接（四修正2，可选 bloom feature）
        // 注意：布隆过滤器的序列化格式需与本地 bloom 实现对齐，P3-T4 先保留接口，
        // 完整的序列化/反序列化在 bloom feature 明确后实现。
        #[cfg(feature = "bloom")]
        {
            if req.seen_entropy_bloom.is_some() {
                eprintln!("[targeted_scraper] 收到已见熵布隆过滤器，待 bloom 序列化格式对齐后启用");
            }
        }

        // 创建 tokio runtime（同步阻塞执行异步 HTTP 请求）
        let rt = tokio::runtime::Runtime::new()
            .map_err(|e| ToolError::ExecutionFailed(format!("创建 tokio runtime 失败: {}", e)))?;

        let mut results: Vec<serde_json::Value> = Vec::new();
        let mut stop_reason: Option<StopReason> = None;

        for url in &urls {
            // 构造请求前再次校验（防御性，与预校验共享同一策略）
            let request = http_client
                .get_checked(url)
                .map_err(|e| self.map_policy_error(e))?;
            // 发送 HTTP 请求；策略拒绝（DNS 解析/重定向等）映射为 PermissionDenied
            let response = rt.block_on(async {
                request.send().await.map_err(|e| {
                    if let Some(reason) = network_policy_reason(&e) {
                        self.policy_denied(&reason)
                    } else if e.status() == Some(tentacle_http::reqwest::StatusCode::FORBIDDEN) {
                        self.policy_denied("http_status=403: 上游返回 403，按权限拒绝处理")
                    } else {
                        ToolError::ExecutionFailed(format!("HTTP 请求失败: {}", e))
                    }
                })
            })?;

            // 最终响应 URL 复核（同源重定向策略之外的纵深防御）
            if let Err(e) = http_client.validate_url(response.url().as_str()) {
                return Err(self.policy_denied(&format!(
                    "final_url_rejected[{}]: 响应最终 URL 不在策略允许范围",
                    e.reason
                )));
            }

            let status = response.status();
            if status == tentacle_http::reqwest::StatusCode::FORBIDDEN {
                return Err(self.policy_denied(&format!(
                    "http_status=403: 上游返回 403，按权限拒绝处理（url={}）",
                    url
                )));
            }
            if !status.is_success() {
                results.push(serde_json::json!({
                    "url": url,
                    "status": status.as_u16(),
                    "error": format!("HTTP {}", status),
                }));
                continue;
            }

            let html = rt.block_on(async {
                response
                    .text()
                    .await
                    .map_err(|e| ToolError::ExecutionFailed(format!("读取响应体失败: {}", e)))
            })?;

            // HTML 解析：去除标签，提取纯文本
            let text = extract_text(&html);

            // 渐进式觅食：评估信息增益
            let decision = evaluator.evaluate_gain(&text);

            results.push(serde_json::json!({
                "url": url,
                "status": status.as_u16(),
                "content_length": text.len(),
                "content_preview": &text[..text.len().min(200)],
            }));

            match decision {
                ForageDecision::Continue => {}
                ForageDecision::Stop { reason } => {
                    stop_reason = Some(match reason {
                        ForageStopReason::LowInformationGain { last_gain, threshold } => {
                            StopReason::LowInformationGain { last_gain, threshold }
                        }
                        ForageStopReason::MaxPagesReached { pages } => {
                            StopReason::MaxPagesReached { pages }
                        }
                        ForageStopReason::ZeroGainStreak { consecutive_pages } => {
                            StopReason::ZeroGainStreak { consecutive_pages }
                        }
                    });
                    break;
                }
            }
        }

        // 构建输出
        let data = serde_json::json!({
            "query": query,
            "pages_fetched": results.len(),
            "results": results,
        });

        if let Some(reason) = stop_reason {
            Ok(ToolOutput::foraging_stopped(data, reason))
        } else {
            Ok(ToolOutput::success(data))
        }
    }
}

impl Tool for TargetedScraper {
    fn name(&self) -> &str {
        &self.manifest.name
    }

    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn execution_surface(&self) -> ExecutionSurface {
        ExecutionSurface::NativeHttp
    }

    fn execute(&self, req: ExecutionRequest) -> Result<ToolOutput, ToolError> {
        // 权限门先裁决：空 allowlist / 非法声明 / 未强制声明在参数解析与出网前拒绝。
        PermissionGate::authorize(&self.manifest, self.execution_surface())?;
        // SD-05：直接调用也共享 freeze 与 Critical 批准门（批准前不出网）。
        tentacle_core::security::guard_direct_execution(&self.manifest, &req)?;
        let policy = NetworkPolicy::from_entries(&self.manifest.permissions.network).map_err(
            |reason| {
                ToolError::PermissionDenied(format!(
                    "permission_denied[tool={} layer=native-http]: \
                     invalid_permission_declaration[network]: {reason}",
                    self.manifest.name
                ))
            },
        )?;
        // 每次 execute 重建受控客户端（禁用代理、同源重定向、DNS 过滤），
        // 仅复用凭证标签；绝不使用无策略客户端出网。
        let http_client = IdentityHttpClient::with_policy(
            policy,
            self.http_client.identity_labels().clone(),
        )
        .map_err(ToolError::ExecutionFailed)?;
        self.scrape(&http_client, &req)
    }
}

/// 从 HTML 中提取纯文本（简单正则去除标签）
fn extract_text(html: &str) -> String {
    // 去除 script 和 style 标签及其内容（两个独立正则，避免反向引用）
    let re_script = regex::Regex::new(r"(?is)<script[^>]*>.*?</script>").unwrap();
    let re_style = regex::Regex::new(r"(?is)<style[^>]*>.*?</style>").unwrap();
    let without_script = re_script.replace_all(html, " ");
    let without_style = re_style.replace_all(&without_script, " ");

    // 去除 HTML 标签
    let re_tags = regex::Regex::new(r"<[^>]+>").unwrap();
    let without_tags = re_tags.replace_all(&without_style, " ");

    // 解码常见 HTML 实体
    let decoded = without_tags
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");

    // 压缩空白
    let re_whitespace = regex::Regex::new(r"\s+").unwrap();
    re_whitespace.replace_all(&decoded, " ").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn test_manifest() -> Manifest {
        Manifest {
            name: "targeted_scraper".into(),
            version: "1.0.0".into(),
            description: "定向爬取工具".into(),
            executable: "targeted_scraper".into(),
            timeout_ms: 30000,
            ..Default::default()
        }
    }

    #[test]
    fn test_extract_text_basic() {
        let html = "<html><body><h1>Hello</h1><p>World</p></body></html>";
        let text = extract_text(html);
        assert!(text.contains("Hello"));
        assert!(text.contains("World"));
        assert!(!text.contains("<h1>"));
        assert!(!text.contains("<p>"));
    }

    #[test]
    fn test_extract_text_removes_script() {
        let html = "<html><body><script>var x = 1;</script><p>Content</p></body></html>";
        let text = extract_text(html);
        assert!(text.contains("Content"));
        assert!(!text.contains("var x"));
    }

    #[test]
    fn test_extract_text_decodes_entities() {
        let html = "<p>Tom &amp; Jerry</p>";
        let text = extract_text(html);
        assert!(text.contains("Tom & Jerry"));
    }

    #[test]
    fn test_scraper_name_and_manifest() {
        let scraper = TargetedScraper::new(test_manifest());
        assert_eq!(scraper.name(), "targeted_scraper");
        assert_eq!(scraper.manifest().version, "1.0.0");
    }

    #[test]
    fn test_scraper_trait_object() {
        let scraper = TargetedScraper::new(test_manifest());
        let tool: Box<dyn Tool> = Box::new(scraper);
        assert_eq!(tool.name(), "targeted_scraper");
    }

    #[test]
    fn test_scraper_empty_urls_returns_error() {
        let scraper = TargetedScraper::new(test_manifest());
        let req = ExecutionRequest {
            tool: "targeted_scraper".into(),
            params: serde_json::json!({"urls": [], "query": "test"}),
            identity_labels: HashMap::new(),
            trace_id: None,
            seen_entropy_bloom: None,
        };
        let result = scraper.execute(req);
        assert!(result.is_err());
    }

    #[test]
    fn test_scraper_with_identity_labels() {
        let mut labels = HashMap::new();
        labels.insert("weibo".to_string(), "weibo_session_1".to_string());
        let scraper = TargetedScraper::with_identity_labels(test_manifest(), labels);
        assert_eq!(scraper.http_client.identity_labels().get("weibo"), Some(&"weibo_session_1".to_string()));
    }

    #[test]
    fn test_scraper_permission_denied_before_network_side_effect() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let scraper = TargetedScraper::new(test_manifest());
        let req = ExecutionRequest {
            tool: "targeted_scraper".into(),
            params: serde_json::json!({
                "urls": [format!("http://{}/canary", addr)],
                "query": "canary"
            }),
            identity_labels: HashMap::new(),
            trace_id: None,
            seen_entropy_bloom: None,
        };
        let err = scraper.execute(req).unwrap_err();
        assert!(matches!(err, ToolError::PermissionDenied(_)), "{err}");
        assert!(err.to_string().contains("network_allowlist_required"), "{err}");
        // Security-2：空 allowlist 必须发生在任何连接/网络副作用之前。
        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("targeted_scraper 不得在权限拒绝前触网: {other:?}"),
        }
    }

    fn manifest_with_network(entries: &[&str]) -> Manifest {
        let mut m = test_manifest();
        m.permissions.network = entries.iter().map(|s| s.to_string()).collect();
        m
    }

    fn req_for_urls(urls: Vec<String>) -> ExecutionRequest {
        ExecutionRequest {
            tool: "targeted_scraper".into(),
            params: serde_json::json!({"urls": urls, "query": "q"}),
            identity_labels: HashMap::new(),
            trace_id: None,
            seen_entropy_bloom: None,
        }
    }

    fn spawn_http_server(
        status_line: &'static str,
        body: &'static str,
        location: Option<String>,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let location_header = location
                    .map(|l| format!("Location: {l}\r\n"))
                    .unwrap_or_default();
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n{location_header}\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (addr, handle)
    }

    #[test]
    fn scraper_allows_explicit_ip_literal_and_fetches_html() {
        let (addr, handle) = spawn_http_server("200 OK", "<html><body><h1>Hello</h1></body></html>", None);
        let scraper = TargetedScraper::new(manifest_with_network(&["127.0.0.1"]));
        let out = scraper
            .execute(req_for_urls(vec![format!("http://127.0.0.1:{}/", addr.port())]))
            .expect("allowlisted literal succeeds");
        handle.join().unwrap();
        assert!(out.ok);
        let data = out.data.as_ref().unwrap();
        assert_eq!(data["pages_fetched"], 1);
        assert_eq!(data["results"][0]["status"], 200);
        assert!(data["results"][0]["content_preview"]
            .as_str()
            .unwrap()
            .contains("Hello"));
    }

    #[test]
    fn scraper_denies_non_allowlisted_target_before_network_side_effect() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let scraper = TargetedScraper::new(manifest_with_network(&["example.com"]));
        let err = scraper
            .execute(req_for_urls(vec![format!("http://127.0.0.1:{}/", addr.port())]))
            .unwrap_err();
        assert!(matches!(err, ToolError::PermissionDenied(_)), "{err}");
        assert!(err.to_string().contains("ip_literal_not_allowed"), "{err}");
        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("拒绝必须发生在触网前: {other:?}"),
        }
    }

    #[test]
    fn scraper_prevalidates_all_urls_before_any_send() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let scraper = TargetedScraper::new(manifest_with_network(&["127.0.0.1"]));
        let urls = vec![
            format!("http://127.0.0.1:{}/first", addr.port()),
            "http://example.net/denied".to_string(),
        ];
        let err = scraper.execute(req_for_urls(urls)).unwrap_err();
        assert!(matches!(err, ToolError::PermissionDenied(_)), "{err}");
        assert!(err.to_string().contains("host_not_allowed"), "{err}");
        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("后续 URL 非法时首个 URL 也不得触网: {other:?}"),
        }
    }

    #[test]
    fn scraper_maps_http_403_to_permission_denied() {
        let (addr, handle) = spawn_http_server("403 Forbidden", "forbidden", None);
        let scraper = TargetedScraper::new(manifest_with_network(&["127.0.0.1"]));
        let err = scraper
            .execute(req_for_urls(vec![format!("http://127.0.0.1:{}/", addr.port())]))
            .unwrap_err();
        handle.join().unwrap();
        assert!(matches!(err, ToolError::PermissionDenied(_)), "{err}");
        assert!(err.to_string().contains("http_status=403"), "{err}");
    }

    #[test]
    fn scraper_rejects_cross_origin_redirect() {
        let target_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        target_listener.set_nonblocking(true).unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let location = format!("http://127.0.0.1:{}/secret", target_addr.port());
        let (redirect_addr, redirect_handle) =
            spawn_http_server("302 Found", "", Some(location));
        let scraper = TargetedScraper::new(manifest_with_network(&["127.0.0.1"]));
        let err = scraper
            .execute(req_for_urls(vec![format!(
                "http://127.0.0.1:{}/",
                redirect_addr.port()
            )]))
            .unwrap_err();
        redirect_handle.join().unwrap();
        // 目标服务器不应收到请求（跨端口被同源策略在下一跳前拒绝）
        match target_listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            other => panic!("跨源重定向目标不得被触达: {other:?}"),
        }
        assert!(matches!(err, ToolError::PermissionDenied(_)), "{err}");
        assert!(err.to_string().contains("cross_origin"), "{err}");
    }

    #[test]
    fn scraper_follows_same_origin_redirect() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = 0;
            while requests < 2 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                requests += 1;
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = if req.starts_with("GET /start ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfinal".to_string()
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let scraper = TargetedScraper::new(manifest_with_network(&["127.0.0.1"]));
        let out = scraper
            .execute(req_for_urls(vec![format!(
                "http://127.0.0.1:{}/start",
                addr.port()
            )]))
            .expect("same-origin redirect succeeds");
        handle.join().unwrap();
        assert!(out.ok);
        assert_eq!(out.data.as_ref().unwrap()["results"][0]["status"], 200);
    }
}
