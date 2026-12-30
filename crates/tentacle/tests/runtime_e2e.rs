//! 真实 `tentacle` 主二进制端到端：统一 runtime/loader + 显式信任层 + 具名拒绝（2026-12-30）。
//!
//! 只用本地 fixtures / 本地临时目录 / 本地回环端口，不联网、不碰真实凭据。

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

fn tentacle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tentacle")
}

fn run_stdio(plugins_dir: &Path, extra_args: &[&str], inputs: &[&str]) -> (i32, Vec<serde_json::Value>, String) {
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
        "tentacle-e2e-{}-{}-{}",
        tag,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_manifest(dir: &Path, name: &str, executable: &str, content: &[u8]) {
    let exe = dir.join(executable);
    fs::write(&exe, content).expect("write executable");
    let hash = tentacle_core::manifest::compute_sha256(content);
    let manifest = serde_json::json!({
        "name": name,
        "version": "1.0.0",
        "description": "e2e test plugin",
        "executable": executable,
        "integrity": {"algorithm": "sha256", "hash": hash},
        "parameters_schema": {},
        "timeout_ms": 5000
    });
    fs::write(
        dir.join(format!("{name}.manifest.json")),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .expect("write manifest");
}

struct ServiceChild {
    child: Child,
    stderr_path: PathBuf,
    log_path: PathBuf,
}

impl ServiceChild {
    fn spawn(args: &[&str], tag: &str) -> Self {
        let log_path = unique_temp_dir(tag);
        let stderr_path = log_path.join("stderr.log");
        let stderr_file = fs::File::create(&stderr_path).expect("create stderr log");
        let child = Command::new(tentacle_bin())
            .args(args)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn tentacle service");
        Self {
            child,
            stderr_path,
            log_path,
        }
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
        let _ = fs::remove_dir_all(&self.log_path);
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
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect http");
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

#[test]
fn stdio_calc_uses_unified_js_runtime_and_legacy_fixtures_are_named_reject() {
    let dir = fixtures_dir();
    let inputs = [
        r#"{"tool":"calc","params":{"expression":"9**13"}}"#,
        r#"{"tool":"numbers","params":{}}"#,
        r#"{"tool":"rate","params":{"numerator":3,"denominator":5}}"#,
        r#"{"tool":"weather","params":{"city":"Guangzhou"}}"#,
        r#"{"tool":"fs-mcp.list_allowed_directories","params":{}}"#,
    ];
    let (code, lines, stderr) = run_stdio(&dir, &[], &inputs);
    assert_eq!(code, 0, "stdio 应正常退出: {stderr}");
    assert_eq!(lines.len(), 5, "每行一条输出: {lines:?}");

    let calc = &lines[0];
    assert_eq!(calc["ok"], true, "calc 应成功: {calc}");
    assert_eq!(calc["data"]["ok"], true, "calc 内层结果 ok: {calc}");
    assert_eq!(calc["data"]["result"], "2541865828329", "9**13 结果: {calc}");

    let numbers = &lines[1];
    assert_eq!(numbers["ok"], true, "{numbers}");
    let series = numbers["data"]["series"].as_array().expect("series array");
    assert_eq!(series.len(), 10, "{numbers}");
    assert_eq!(series.iter().map(|v| v.as_i64().unwrap_or(0)).sum::<i64>(), 55);

    let rate = &lines[2];
    assert_eq!(rate["ok"], true, "{rate}");
    assert_eq!(rate["data"]["numerator"], 3);
    assert_eq!(rate["data"]["denominator"], 5);

    for (label, out) in [("weather", &lines[3]), ("fs-mcp", &lines[4])] {
        assert_eq!(out["ok"], false, "{label} 应具名拒绝: {out}");
        let err = out["error"].as_str().unwrap_or("");
        assert!(err.contains("runtime_rejected"), "{label}: {err}");
        assert!(err.contains("legacy_node_script"), "{label}: {err}");
        assert!(!err.contains("raw_output"), "{label} 不得走旧外部进程: {err}");
    }

    assert!(
        stderr.contains("runtime-loader tool=calc route=unified-runtime runtime=js-sandbox"),
        "启动日志应显示 calc 的统一路径: {stderr}"
    );
    assert!(
        stderr.contains("[runtime] execute tool=calc route=unified-runtime runtime=js-sandbox"),
        "执行日志应显示 calc 走统一 JS 沙箱: {stderr}"
    );
    assert!(
        stderr.contains("runtime-loader tool=weather route=named-reject"),
        "weather 启动应归类 named-reject: {stderr}"
    );
    assert!(
        stderr.contains("[runtime-reject] execute tool=weather"),
        "weather 执行应留具名拒绝日志: {stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=weather"),
        "默认不应走信任层/ProcessTool: {stderr}"
    );
}

#[test]
fn http_calc_uses_unified_js_runtime_and_index_keeps_all_manifests() {
    let port = free_port();
    let dir = fixtures_dir();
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

    let (status, body) = http_request(port, "GET", "/v1/manifest", None);
    assert_eq!(status, 200, "manifest 应 200: {body}");
    let index: serde_json::Value = serde_json::from_str(&body).expect("manifest json");
    let names: Vec<String> = index
        .as_array()
        .expect("manifest array")
        .iter()
        .filter_map(|m| m["name"].as_str().map(str::to_string))
        .collect();
    assert!(names.contains(&"calc".to_string()), "索引保留 calc: {names:?}");
    assert!(names.contains(&"weather".to_string()), "索引保留 weather（具名拒绝但不删除）: {names:?}");
    assert!(
        names.contains(&"fs-mcp.list_allowed_directories".to_string()),
        "索引保留 fs-mcp: {names:?}"
    );

    let req = r#"{"tool":"calc","params":{"expression":"8**15"}}"#;
    let (status, body) = http_request(port, "POST", "/v1/tools/calc/execute", Some(req));
    assert_eq!(status, 200, "HTTP execute 应 200: {body}");
    let out: serde_json::Value = serde_json::from_str(&body).expect("execute json");
    assert_eq!(out["ok"], true, "{out}");
    assert_eq!(out["data"]["ok"], true, "{out}");
    assert_eq!(out["data"]["result"], "35184372088832", "{out}");

    let req = r#"{"tool":"weather","params":{"city":"Guangzhou"}}"#;
    let (status, body) = http_request(port, "POST", "/v1/tools/weather/execute", Some(req));
    assert_ne!(status, 200, "weather 应被拒绝而不是成功: {body}");
    let out: serde_json::Value = serde_json::from_str(&body).expect("weather json");
    let err = out["error"].as_str().unwrap_or("");
    assert!(err.contains("runtime_rejected"), "HTTP 拒绝需具名: {err}");
    assert!(err.contains("legacy_node_script"), "HTTP 拒绝需带原因: {err}");

    svc.stop();
    let stderr = svc.stderr_text();
    assert!(
        stderr.contains("[runtime] execute tool=calc route=unified-runtime runtime=js-sandbox"),
        "HTTP 执行日志应显示统一 JS 沙箱: {stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=weather"),
        "HTTP 默认不得走信任层: {stderr}"
    );
}

#[tokio::test]
async fn grpc_calc_uses_unified_js_runtime_and_manifest_index_is_preserved() {
    use tentacle_transport_grpc::proto::tentacle_service_client::TentacleServiceClient;
    use tentacle_transport_grpc::proto::{ExecuteToolRequest, ListManifestsRequest};

    let port = free_port();
    let dir = fixtures_dir();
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

    let mut list_req = tonic::Request::new(ListManifestsRequest {});
    list_req
        .metadata_mut()
        .insert("authorization", "Bearer alice.unit-secret".parse().unwrap());
    let manifests = client
        .list_manifests(list_req)
        .await
        .expect("list manifests")
        .into_inner()
        .manifests;
    let names: Vec<String> = manifests.iter().map(|m| m.name.clone()).collect();
    assert!(names.contains(&"calc".to_string()), "gRPC 索引保留 calc: {names:?}");
    assert!(names.contains(&"weather".to_string()), "gRPC 索引保留 weather: {names:?}");

    let mut exec_req = tonic::Request::new(ExecuteToolRequest {
        tool: "calc".to_string(),
        params: r#"{"expression":"8**15"}"#.to_string(),
        ..Default::default()
    });
    exec_req
        .metadata_mut()
        .insert("authorization", "Bearer alice.unit-secret".parse().unwrap());
    let resp = client
        .execute_tool(exec_req)
        .await
        .expect("execute calc")
        .into_inner();
    assert!(resp.ok, "gRPC calc ok: {resp:?}");
    let data: serde_json::Value = serde_json::from_str(&resp.data).expect("calc data json");
    assert_eq!(data["ok"], true, "{data}");
    assert_eq!(data["result"], "35184372088832", "{data}");

    let mut weather_req = tonic::Request::new(ExecuteToolRequest {
        tool: "weather".to_string(),
        params: r#"{"city":"Guangzhou"}"#.to_string(),
        ..Default::default()
    });
    weather_req
        .metadata_mut()
        .insert("authorization", "Bearer alice.unit-secret".parse().unwrap());
    let rejected = client.execute_tool(weather_req).await;
    let status = rejected.expect_err("gRPC weather 应具名失败");
    let msg = status.message();
    assert!(msg.contains("runtime_rejected"), "gRPC 拒绝需具名: {msg}");
    assert!(msg.contains("legacy_node_script"), "gRPC 拒绝需带原因: {msg}");

    svc.stop();
    let stderr = svc.stderr_text();
    assert!(
        stderr.contains("[runtime] execute tool=calc route=unified-runtime runtime=js-sandbox"),
        "gRPC 执行日志应显示统一 JS 沙箱: {stderr}"
    );
    assert!(
        stderr.contains("[runtime-reject] execute tool=weather"),
        "gRPC 拒绝应留日志: {stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=weather"),
        "gRPC 默认不得走信任层: {stderr}"
    );
}

#[test]
fn explicit_trust_layer_is_opt_in_only_and_never_a_failure_fallback() {
    let dir = unique_temp_dir("trust");
    let canary = dir.join("called.marker");
    let script = format!(
        "#!/bin/sh\nprintf '%s' \"$2\" > \"{}\"\nprintf '{{\"trusted\":true}}\\n'\n",
        canary.display()
    );
    write_manifest(&dir, "legacy_trust", "legacy_trust.sh", script.as_bytes());
    let mut perms = fs::metadata(dir.join("legacy_trust.sh"))
        .unwrap()
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(dir.join("legacy_trust.sh"), perms).expect("chmod");
    let input = [r#"{"tool":"legacy_trust","params":{"x":1}}"#];

    // 1) 默认：具名拒绝，进程不启动（canary 不存在）。
    let (code, lines, stderr) = run_stdio(&dir, &[], &input);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines[0]["ok"], false, "默认应拒绝: {lines:?}");
    let err = lines[0]["error"].as_str().unwrap_or("");
    assert!(err.contains("runtime_rejected"), "{err}");
    assert!(err.contains("unsupported_executable_extension"), "{err}");
    assert!(!canary.exists(), "默认拒绝不得启动旧外部进程（canary 被写）");
    assert!(
        stderr.contains("runtime-loader tool=legacy_trust route=named-reject"),
        "启动日志应为 named-reject: {stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=legacy_trust"),
        "默认不得走信任层: {stderr}"
    );

    // 2) 显式 --trust-layer：才允许旧外部进程，日志区分 trust-layer。
    let (code, lines, stderr) = run_stdio(&dir, &["--trust-layer", "legacy_trust"], &input);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines[0]["ok"], true, "显式信任层应可执行: {lines:?}");
    assert_eq!(lines[0]["data"]["trusted"], true, "{lines:?}");
    assert!(canary.exists(), "显式信任层应真正执行脚本并写 canary");
    assert!(
        stderr.contains("runtime-loader tool=legacy_trust route=trust-layer"),
        "启动日志应显示 trust-layer 路径: {stderr}"
    );
    assert!(
        stderr.contains("trust-layer 成员 tool=legacy_trust reason="),
        "启动日志应列出信任层成员与理由: {stderr}"
    );
    assert!(
        stderr.contains("[trust-layer] execute tool=legacy_trust route=trust-layer"),
        "执行日志应显示显式信任层: {stderr}"
    );
    assert!(
        !stderr.contains("[runtime] execute tool=legacy_trust"),
        "信任层工具不得被记成统一 runtime: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unified_js_execution_failure_is_named_and_does_not_fall_back_to_process_tool() {
    let dir = unique_temp_dir("probe");
    // 在 QuickJS 沙箱中：没有 Node 的 process，会抛错 → 统一 runtime 失败。
    // 若错误地回落到 node/ProcessTool：脚本会走到 return 并正常退出（旧路径会成功），
    // 因此“返回具名失败且无 fallback 成功”同时证明没有旁路。
    let probe = r#"(() => {
  if (typeof globalThis.process === 'undefined') {
    throw new Error('unified_js_failure_probe');
  }
  return JSON.stringify({ ok: true, fallback: true });
})()"#;
    write_manifest(&dir, "probe", "probe.js", probe.as_bytes());
    let input = [r#"{"tool":"probe","params":{}}"#];
    let (code, lines, stderr) = run_stdio(&dir, &[], &input);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines[0]["ok"], false, "统一沙箱失败必须失败结束: {lines:?}");
    let err = lines[0]["error"].as_str().unwrap_or("");
    assert!(err.contains("runtime_js_sandbox"), "错误需点名统一 JS 沙箱: {err}");
    assert!(!err.contains("raw_output"), "不得回落到 ProcessTool 输出: {err}");
    assert!(
        stderr.contains("runtime-loader tool=probe route=unified-runtime runtime=js-sandbox"),
        "启动日志应显示统一路径: {stderr}"
    );
    assert!(
        stderr.contains("[runtime] execute tool=probe route=unified-runtime runtime=js-sandbox"),
        "执行日志应显示尝试统一 JS 沙箱: {stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=probe"),
        "统一失败不得转走信任层/ProcessTool: {stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
}