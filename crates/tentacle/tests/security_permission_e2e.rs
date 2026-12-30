//! Security-1 真实主二进制端到端：统一权限门、默认拒绝、全传输可识别拒绝、
//! 拒绝先于副作用（canary）、trust-layer 边界诚实标注。
//!
//! 只用本地临时目录 / 本地回环端口 / 合成数据，不联网、不碰真实凭据。

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn tentacle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tentacle")
}

fn write_test_caller_keys(dir: &Path) -> String {
    let path = dir.join("caller-keys.json");
    let body = serde_json::json!({
        "service": "tentacle",
        "keys": [{
            "key_id": "alice",
            "principal": "alice@example",
            "key_sha256": tentacle_core::caller_auth::sha256_secret_hex("unit-secret"),
            "allowed_scopes": ["execute", "manifest:read"]
        }]
    });
    fs::write(&path, serde_json::to_string_pretty(&body).unwrap()).unwrap();
    path.to_string_lossy().to_string()
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "tentacle-sec1-{}-{}-{}",
        tag,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_plugin(
    dir: &Path,
    name: &str,
    executable: &str,
    content: &[u8],
    extra: serde_json::Value,
) {
    let exe = dir.join(executable);
    fs::write(&exe, content).expect("write executable");
    let hash = tentacle_core::manifest::compute_sha256(content);
    let mut manifest = serde_json::json!({
        "name": name,
        "version": "1.0.0",
        "description": "security-1 e2e plugin",
        "executable": executable,
        "integrity": {"algorithm": "sha256", "hash": hash},
        "parameters_schema": {},
        "timeout_ms": 5000
    });
    if let (Some(obj), Some(extra_obj)) = (manifest.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            obj.insert(k.clone(), v.clone());
        }
    }
    fs::write(
        dir.join(format!("{name}.manifest.json")),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .expect("write manifest");
}

fn write_js_plugin(dir: &Path, name: &str, source: &str, permissions: Option<serde_json::Value>) {
    let extra = match permissions {
        Some(p) => serde_json::json!({"permissions": p}),
        None => serde_json::json!({}),
    };
    write_plugin(dir, name, &format!("{name}.js"), source.as_bytes(), extra);
}

fn run_stdio(
    plugins_dir: &Path,
    extra_args: &[&str],
    inputs: &[&str],
) -> (i32, Vec<serde_json::Value>, String) {
    let mut cmd = Command::new(tentacle_bin());
    cmd.arg("--transport")
        .arg("stdio")
        .arg("--plugins-dir")
        .arg(plugins_dir)
        .args(extra_args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn tentacle stdio");
    {
        let mut stdin = child.stdin.take().expect("stdin");
        for line in inputs {
            writeln!(stdin, "{}", line).expect("write stdin");
        }
    }
    let output = child.wait_with_output().expect("wait tentacle stdio");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("stdout 非 JSON 行: {l}: {e}")))
        .collect();
    (output.status.code().unwrap_or(-1), lines, stderr)
}

struct ServiceChild {
    child: Child,
    stderr_path: PathBuf,
}

impl ServiceChild {
    fn spawn(args: &[&str], tag: &str) -> Self {
        let dir = unique_temp_dir(tag);
        let stderr_path = dir.join("stderr.log");
        let stderr_file = fs::File::create(&stderr_path).expect("create stderr log");
        let child = Command::new(tentacle_bin())
            .args(args)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn tentacle service");
        Self { child, stderr_path }
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn stderr_text(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }
}

impl Drop for ServiceChild {
    fn drop(&mut self) {
        self.stop();
        if let Some(parent) = self.stderr_path.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind free port");
    listener.local_addr().expect("addr").port()
}

fn wait_tcp(port: u16) {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("addr");
    for _ in 0..80 {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("port {port} 未在 8s 内就绪");
}

fn http_request(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().expect("addr");
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect http");
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let body = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer alice.unit-secret\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).expect("write http");
    stream.flush().ok();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).expect("read http");
    let status = resp
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("HTTP 响应无状态行: {resp:?}"));
    let body = resp
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

fn prepare_permission_plugins(dir: &Path) {
    write_js_plugin(
        dir,
        "pure_js",
        "JSON.stringify({sum: (globalThis.__tentacle_params__.a || 0) + 1})",
        None,
    );
    write_js_plugin(
        dir,
        "net_js",
        "JSON.stringify({network_ran: true})",
        Some(serde_json::json!({"network": ["example.com"]})),
    );
}

#[test]
fn stdio_permission_gate_allows_pure_and_denies_declared_capability() {
    let dir = unique_temp_dir("stdio");
    prepare_permission_plugins(&dir);
    let inputs = [
        r#"{"tool":"pure_js","params":{"a":41}}"#,
        r#"{"tool":"net_js","params":{}}"#,
    ];
    let (code, lines, stderr) = run_stdio(&dir, &[], &inputs);
    assert_eq!(code, 0, "stdio 应正常退出: {stderr}");
    assert_eq!(lines.len(), 2, "{lines:?}");

    assert_eq!(lines[0]["ok"], true, "{}", lines[0]);
    assert_eq!(lines[0]["data"]["sum"], 42, "{}", lines[0]);

    assert_eq!(lines[1]["ok"], false, "{}", lines[1]);
    let err = lines[1]["error"].as_str().unwrap_or("");
    assert!(err.starts_with("permission denied:"), "{err}");
    assert!(err.contains("permission_denied[tool=net_js"), "{err}");
    assert!(err.contains("unsupported_permission[network]"), "{err}");
    assert!(!err.contains("network_ran"), "{err}");

    assert!(
        stderr.contains("runtime-loader tool=pure_js route=unified-runtime runtime=js-sandbox"),
        "{stderr}"
    );
    assert!(
        stderr.contains("runtime-loader tool=net_js route=named-reject detail=permission_denied"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("[runtime] execute tool=net_js"),
        "被权限拒绝的工具不得进入统一 runtime 执行: {stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=net_js"),
        "被权限拒绝的工具不得进入 trust layer: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn http_permission_gate_covers_execute_and_execute_stream() {
    let dir = unique_temp_dir("http");
    prepare_permission_plugins(&dir);
    let port = free_port();
    let port_s = port.to_string();
    let dir_s = dir.to_string_lossy().to_string();
    let keys_dir = unique_temp_dir("http-keys");
    let keys_path = write_test_caller_keys(&keys_dir);
    let mut svc = ServiceChild::spawn(
        &[
            "--transport",
            "http",
            "--port",
            &port_s,
            "--plugins-dir",
            &dir_s,
            "--caller-keys",
            &keys_path,
        ],
        "http",
    );
    wait_tcp(port);

    // 允许路径：纯计算沙箱工具
    let (status, body) = http_request(
        port,
        "POST",
        "/v1/tools/pure_js/execute",
        Some(r#"{"tool":"pure_js","params":{"a":41}}"#),
    );
    assert_eq!(status, 200, "{body}");
    let out: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["sum"], 42, "{out}");

    // 拒绝路径：普通执行
    let (status, body) = http_request(
        port,
        "POST",
        "/v1/tools/net_js/execute",
        Some(r#"{"tool":"net_js","params":{}}"#),
    );
    assert_eq!(status, 403, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["code"], "PERMISSION_DENIED", "{v}");
    assert_eq!(v["error"], "permission denied", "{v}");
    assert!(
        v["detail"]
            .as_str()
            .unwrap_or("")
            .contains("unsupported_permission[network]"),
        "{v}"
    );

    // 拒绝路径：流式入口同样在副作用前 403
    let (status, body) = http_request(
        port,
        "POST",
        "/v1/tools/net_js/execute_stream",
        Some(r#"{"tool":"net_js","params":{}}"#),
    );
    assert_eq!(status, 403, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["code"], "PERMISSION_DENIED", "{v}");

    // 允许路径：流式入口
    let (status, body) = http_request(
        port,
        "POST",
        "/v1/tools/pure_js/execute_stream",
        Some(r#"{"tool":"pure_js","params":{"a":41}}"#),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"sum\":42"), "{body}");
    assert!(body.contains("\"ok\":true"), "{body}");

    // 索引保留被拒绝工具，但不表示可执行。
    let (status, body) = http_request(port, "GET", "/v1/manifest", None);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("net_js"), "{body}");

    svc.stop();
    let stderr = svc.stderr_text();
    assert!(
        stderr.contains("runtime-loader tool=net_js route=named-reject detail=permission_denied"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("[runtime] execute tool=net_js"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=net_js"),
        "{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn grpc_permission_gate_covers_unary_and_stream() {
    use tentacle_transport_grpc::proto::tentacle_service_client::TentacleServiceClient;
    use tentacle_transport_grpc::proto::{ExecuteToolRequest, ListManifestsRequest};

    let dir = unique_temp_dir("grpc");
    prepare_permission_plugins(&dir);
    let port = free_port();
    let port_s = port.to_string();
    let dir_s = dir.to_string_lossy().to_string();
    let keys_dir = unique_temp_dir("grpc-keys");
    let keys_path = write_test_caller_keys(&keys_dir);
    let mut svc = ServiceChild::spawn(
        &[
            "--transport",
            "grpc",
            "--grpc-port",
            &port_s,
            "--plugins-dir",
            &dir_s,
            "--caller-keys",
            &keys_path,
        ],
        "grpc",
    );
    wait_tcp(port);

    fn authed_grpc<T>(message: T) -> tonic::Request<T> {
        let mut req = tonic::Request::new(message);
        req.metadata_mut()
            .insert("authorization", "Bearer alice.unit-secret".parse().unwrap());
        req
    }

    let endpoint = format!("http://127.0.0.1:{port}");
    let mut client = None;
    for _ in 0..50 {
        match TentacleServiceClient::connect(endpoint.clone()).await {
            Ok(c) => {
                client = Some(c);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    let mut client = client.expect("connect grpc client");

    let manifests = client
        .list_manifests(authed_grpc(ListManifestsRequest {}))
        .await
        .expect("list manifests")
        .into_inner()
        .manifests;
    let names: Vec<String> = manifests.iter().map(|m| m.name.clone()).collect();
    assert!(
        names.contains(&"net_js".to_string()),
        "gRPC 索引保留被拒绝工具: {names:?}"
    );
    assert!(names.contains(&"pure_js".to_string()), "{names:?}");

    // 允许路径（unary）
    let allowed = client
        .execute_tool(authed_grpc(ExecuteToolRequest {
            tool: "pure_js".into(),
            params: r#"{"a":41}"#.into(),
            ..Default::default()
        }))
        .await
        .expect("execute pure_js")
        .into_inner();
    assert!(allowed.ok, "{allowed:?}");
    let data: serde_json::Value = serde_json::from_str(&allowed.data).unwrap();
    assert_eq!(data["sum"], 42, "{data}");

    // 拒绝路径（unary）
    let denied = client
        .execute_tool(authed_grpc(ExecuteToolRequest {
            tool: "net_js".into(),
            params: "{}".into(),
            ..Default::default()
        }))
        .await
        .expect_err("gRPC net_js 应 PermissionDenied");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    assert!(
        denied.message().contains("permission_denied[tool=net_js"),
        "{}",
        denied.message()
    );
    assert!(
        denied.message().contains("unsupported_permission[network]"),
        "{}",
        denied.message()
    );

    // 拒绝路径（stream）
    let denied_stream = client
        .execute_tool_stream(authed_grpc(ExecuteToolRequest {
            tool: "net_js".into(),
            params: "{}".into(),
            ..Default::default()
        }))
        .await
        .expect_err("gRPC stream net_js 应 PermissionDenied");
    assert_eq!(denied_stream.code(), tonic::Code::PermissionDenied);

    // 允许路径（stream）
    let mut stream = client
        .execute_tool_stream(authed_grpc(ExecuteToolRequest {
            tool: "pure_js".into(),
            params: r#"{"a":41}"#.into(),
            ..Default::default()
        }))
        .await
        .expect("stream pure_js")
        .into_inner();
    let chunk = stream
        .message()
        .await
        .expect("stream message")
        .expect("one chunk");
    assert!(chunk.done);
    assert!(chunk.data.contains("\"sum\":42"), "{}", chunk.data);

    svc.stop();
    let stderr = svc.stderr_text();
    assert!(
        stderr.contains("runtime-loader tool=net_js route=named-reject detail=permission_denied"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("[runtime] execute tool=net_js"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=net_js"),
        "{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn trust_layer_is_explicit_boundary_ignores_permissions_and_marks_not_enforced() {
    let dir = unique_temp_dir("trust-boundary");
    let canary = dir.join("trust_called.marker");
    let script = format!(
        "#!/bin/sh\nprintf '%s' \"$2\" > \"{}\"\nprintf '{{\"trusted\":true}}'\n",
        canary.display()
    );
    write_plugin(
        &dir,
        "legacy_trust",
        "legacy_trust.sh",
        script.as_bytes(),
        serde_json::json!({
            "permissions": {
                "network": ["example.com"],
                "filesystem": ["read"],
                "execute": false,
                "max_memory_mb": 1,
                "max_cpu_time_ms": 1
            }
        }),
    );
    let exe = dir.join("legacy_trust.sh");
    let mut perms = fs::metadata(&exe).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&exe, perms).unwrap();

    // 沙箱 JS 即便被列名也不能切到 trust-layer（用于验证列表不会劫持统一 runtime）。
    write_js_plugin(
        &dir,
        "sandbox_listed",
        "JSON.stringify({sum: (globalThis.__tentacle_params__.a || 0) + 1})",
        None,
    );

    let input = [
        r#"{"tool":"legacy_trust","params":{"x":1}}"#,
        r#"{"tool":"sandbox_listed","params":{"a":41}}"#,
    ];

    // 1) 默认：legacy 具名拒绝、canary 不生成；sandbox 仍走统一 runtime。
    let (code, lines, stderr) = run_stdio(&dir, &[], &input);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["ok"], false, "{:?}", lines[0]);
    let err = lines[0]["error"].as_str().unwrap_or("");
    assert!(err.contains("runtime_rejected"), "{err}");
    assert!(!canary.exists(), "默认拒绝不得启动外部进程（canary 被写）");
    assert_eq!(lines[1]["ok"], true, "{:?}", lines[1]);
    assert_eq!(lines[1]["data"]["sum"], 42, "{:?}", lines[1]);

    // 2) 显式 --trust-layer：legacy 执行且明确标记非沙箱/非权限强制；
    //    sandbox_listed 仍走 unified-runtime（不因列名切 trust-layer）。
    let (code, lines, stderr) = run_stdio(
        &dir,
        &[
            "--trust-layer",
            "legacy_trust",
            "--trust-layer",
            "sandbox_listed",
        ],
        &input,
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["ok"], true, "{:?}", lines[0]);
    assert_eq!(lines[0]["data"]["trusted"], true, "{:?}", lines[0]);
    assert_eq!(fs::read_to_string(&canary).unwrap(), r#"{"x":1}"#);
    assert_eq!(lines[1]["ok"], true, "{:?}", lines[1]);
    assert_eq!(lines[1]["data"]["sum"], 42, "{:?}", lines[1]);

    assert!(
        stderr.contains("runtime-loader tool=legacy_trust route=trust-layer"),
        "{stderr}"
    );
    assert!(
        stderr.contains("permissions 不强制、非沙箱"),
        "trust-layer detail 应明确边界: {stderr}"
    );
    assert!(
        stderr.contains("[trust-layer] execute tool=legacy_trust route=trust-layer permission_enforced=false non_sandbox=true"),
        "trust-layer 执行日志应明确非权限强制/非沙箱: {stderr}"
    );
    assert!(
        stderr.contains(
            "runtime-loader tool=sandbox_listed route=unified-runtime runtime=js-sandbox"
        ),
        "沙箱 JS 列名后仍走统一 runtime: {stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=sandbox_listed"),
        "沙箱 JS 不得因列名切到 trust-layer: {stderr}"
    );
    assert!(
        !stderr.contains("[runtime] execute tool=legacy_trust"),
        "trust-layer 不得被记成 unified-runtime: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}
