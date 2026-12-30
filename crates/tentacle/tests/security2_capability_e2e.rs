//! Security-2 真实主二进制端到端：受支持路径的 WASM/JS 资源上限真实封顶与具名失败、
//! 非法资源声明加载期拒绝、stdio 与 HTTP（unary/stream）一致、失败后恢复、trust-layer 边界回归。
//!
//! 只用本地临时目录 / 本地回环端口 / 合成数据，不联网、不碰真实凭据。

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SIMPLE_WAT: &str = r#"
(module
  (func (export "call") (result i32)
    i32.const 42
  )
)
"#;

/// 1 页初始内存，尝试 grow 40 页（超过 1MB=16 页上限后应触发资源限制）。
const WASM_MEM_GROW_WAT: &str = r#"
(module
  (memory (export "memory") 1)
  (func (export "call") (result i32)
    i32.const 40
    memory.grow
    drop
    i32.const 42
  )
)
"#;

/// 无限循环：由 max_cpu_time_ms 的 epoch 截止时间中断。
const WASM_CPU_LOOP_WAT: &str = r#"
(module
  (func (export "call") (result i32)
    (loop $L
      br $L
    )
    i32.const 0
  )
)
"#;

const JS_MEM_SCRIPT: &str =
    "let a = []; for (let i = 0; i < 100000; i++) a.push(new Array(100).fill('x')); a.length";
const JS_CPU_SCRIPT: &str = "while (true) {}";
const JS_OK_SCRIPT: &str = "JSON.stringify({ok: true, sum: 42})";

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
        "tentacle-sec2-{}-{}-{}",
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
        "description": "security-2 e2e plugin",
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

fn write_js_plugin(dir: &Path, name: &str, source: &str, extra: serde_json::Value) {
    write_plugin(dir, name, &format!("{name}.js"), source.as_bytes(), extra);
}

fn write_wasm_plugin(dir: &Path, name: &str, wat: &str, extra: serde_json::Value) {
    write_plugin(dir, name, &format!("{name}.wasm"), wat.as_bytes(), extra);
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

fn prepare_capability_plugins(dir: &Path) {
    write_js_plugin(
        dir,
        "js_mem",
        JS_MEM_SCRIPT,
        serde_json::json!({"permissions": {"max_memory_mb": 1}}),
    );
    write_js_plugin(
        dir,
        "js_cpu",
        JS_CPU_SCRIPT,
        serde_json::json!({"permissions": {"max_cpu_time_ms": 80}}),
    );
    write_js_plugin(
        dir,
        "js_ok",
        JS_OK_SCRIPT,
        serde_json::json!({"permissions": {"max_memory_mb": 8, "max_cpu_time_ms": 1000}}),
    );
    write_js_plugin(
        dir,
        "js_zero",
        "JSON.stringify({ran: true})",
        serde_json::json!({"permissions": {"max_memory_mb": 0}}),
    );
    write_js_plugin(
        dir,
        "js_fs",
        "JSON.stringify({ran: true})",
        serde_json::json!({"permissions": {"filesystem": ["read:/tmp"]}}),
    );
    write_wasm_plugin(
        dir,
        "wasm_mem",
        WASM_MEM_GROW_WAT,
        serde_json::json!({"permissions": {"max_memory_mb": 1}}),
    );
    write_wasm_plugin(
        dir,
        "wasm_cpu",
        WASM_CPU_LOOP_WAT,
        serde_json::json!({"permissions": {"max_cpu_time_ms": 80}}),
    );
    write_wasm_plugin(
        dir,
        "wasm_ok",
        SIMPLE_WAT,
        serde_json::json!({"permissions": {"max_memory_mb": 1, "max_cpu_time_ms": 500}}),
    );
    write_wasm_plugin(
        dir,
        "wasm_zero",
        SIMPLE_WAT,
        serde_json::json!({"permissions": {"max_memory_mb": 0}}),
    );
    write_wasm_plugin(
        dir,
        "wasm_bad_fs",
        SIMPLE_WAT,
        serde_json::json!({"permissions": {"filesystem": ["relative/path"]}}),
    );
}

fn error_of(line: &serde_json::Value) -> &str {
    assert_eq!(line["ok"], false, "应失败: {line}");
    line["error"]
        .as_str()
        .unwrap_or_else(|| panic!("缺少 error: {line}"))
}

#[test]
fn stdio_wasm_js_resource_limits_fail_named_and_recover() {
    let dir = unique_temp_dir("stdio");
    prepare_capability_plugins(&dir);

    // CPU 用例单独测耗时上界（timeout_ms=5000，CPU 声明 80ms 应远早于 5s 返回）。
    let cpu_start = Instant::now();
    let (code, lines, stderr) = run_stdio(&dir, &[], &[r#"{"tool":"js_cpu","params":{}}"#]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines.len(), 1, "{lines:?}");
    let err = error_of(&lines[0]);
    assert!(
        err.contains("resource_limit_exceeded[resource=cpu_time limit_ms=80]"),
        "JS CPU 应具名失败: {err}"
    );
    assert!(
        cpu_start.elapsed() < Duration::from_secs(4),
        "CPU 限制未及时中断: {:?}",
        cpu_start.elapsed()
    );

    let wasm_cpu_start = Instant::now();
    let (code, lines, stderr) = run_stdio(&dir, &[], &[r#"{"tool":"wasm_cpu","params":{}}"#]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines.len(), 1, "{lines:?}");
    let err = error_of(&lines[0]);
    assert!(
        err.contains("resource_limit_exceeded[resource=cpu_time limit_ms=80]"),
        "WASM CPU 应具名失败: {err}"
    );
    assert!(
        wasm_cpu_start.elapsed() < Duration::from_secs(4),
        "WASM CPU 限制未及时中断: {:?}",
        wasm_cpu_start.elapsed()
    );

    // 同一进程内：超限 -> 恢复成功 -> 再超限 -> 再恢复；并验证加载期非法声明拒绝。
    let inputs = [
        r#"{"tool":"js_mem","params":{}}"#,
        r#"{"tool":"js_ok","params":{}}"#,
        r#"{"tool":"wasm_mem","params":{}}"#,
        r#"{"tool":"wasm_ok","params":{}}"#,
        r#"{"tool":"js_zero","params":{}}"#,
        r#"{"tool":"wasm_zero","params":{}}"#,
        r#"{"tool":"js_fs","params":{}}"#,
        r#"{"tool":"wasm_bad_fs","params":{}}"#,
    ];
    let (code, lines, stderr) = run_stdio(&dir, &[], &inputs);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines.len(), inputs.len(), "{lines:?}");

    let js_mem_err = error_of(&lines[0]);
    assert!(
        js_mem_err.contains("resource_limit_exceeded[resource=memory limit_mb=1]"),
        "JS 内存超限应具名失败: {js_mem_err}"
    );

    assert_eq!(lines[1]["ok"], true, "JS 失败后应可恢复: {}", lines[1]);
    assert_eq!(lines[1]["data"]["sum"], 42, "{}", lines[1]);

    let wasm_mem_err = error_of(&lines[2]);
    assert!(
        wasm_mem_err.contains("resource_limit_exceeded[resource=memory limit_mb=1]"),
        "WASM 内存超限应具名失败: {wasm_mem_err}"
    );

    assert_eq!(lines[3]["ok"], true, "WASM 失败后应可恢复: {}", lines[3]);
    assert_eq!(lines[3]["data"]["exit_code"], 42, "{}", lines[3]);

    for (idx, marker) in [
        (4usize, "invalid_permission_declaration[resources]"),
        (5usize, "invalid_permission_declaration[resources]"),
        (6usize, "unsupported_permission[filesystem]"),
        (7usize, "invalid_permission_declaration[filesystem]"),
    ] {
        let e = error_of(&lines[idx]);
        assert!(e.contains("permission_denied"), "idx={idx}: {e}");
        assert!(e.contains(marker), "idx={idx}: {e}");
    }

    // 路由日志：合法声明进入 unified-runtime，非法/不支持在加载期 named-reject；
    // 被拒绝工具不得进入 runtime/trust-layer 执行。
    for needle in [
        "runtime-loader tool=js_mem route=unified-runtime runtime=js-sandbox",
        "runtime-loader tool=js_cpu route=unified-runtime runtime=js-sandbox",
        "runtime-loader tool=js_ok route=unified-runtime runtime=js-sandbox",
        "runtime-loader tool=wasm_mem route=unified-runtime runtime=wasm",
        "runtime-loader tool=wasm_cpu route=unified-runtime runtime=wasm",
        "runtime-loader tool=wasm_ok route=unified-runtime runtime=wasm",
        "runtime-loader tool=js_zero route=named-reject detail=permission_denied",
        "runtime-loader tool=wasm_zero route=named-reject detail=permission_denied",
        "runtime-loader tool=js_fs route=named-reject detail=permission_denied",
        "runtime-loader tool=wasm_bad_fs route=named-reject detail=permission_denied",
    ] {
        assert!(stderr.contains(needle), "缺少路由日志 `{needle}`: {stderr}");
    }
    assert!(
        !stderr.contains("[runtime] execute tool=js_zero"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("[runtime] execute tool=wasm_zero"),
        "{stderr}"
    );
    assert!(!stderr.contains("[runtime] execute tool=js_fs"), "{stderr}");
    assert!(
        !stderr.contains("[runtime] execute tool=wasm_bad_fs"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=js_zero"),
        "{stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn http_unary_and_stream_are_named_consistent_and_recover() {
    let dir = unique_temp_dir("http");
    prepare_capability_plugins(&dir);
    let port = free_port();
    let port_str = port.to_string();
    let plugins_str = dir.to_string_lossy().to_string();
    let keys_dir = unique_temp_dir("http-keys");
    let keys_path = write_test_caller_keys(&keys_dir);
    let mut svc = ServiceChild::spawn(
        &[
            "--transport",
            "http",
            "--port",
            &port_str,
            "--plugins-dir",
            &plugins_str,
            "--caller-keys",
            &keys_path,
        ],
        "http",
    );
    wait_tcp(port);

    let req = |tool: &str| format!(r#"{{"tool":"{tool}","params":{{}}}}"#);

    // (tool, 具名标记)
    for (tool, marker) in [
        (
            "js_mem",
            "resource_limit_exceeded[resource=memory limit_mb=1]",
        ),
        (
            "js_cpu",
            "resource_limit_exceeded[resource=cpu_time limit_ms=80]",
        ),
        (
            "wasm_mem",
            "resource_limit_exceeded[resource=memory limit_mb=1]",
        ),
        (
            "wasm_cpu",
            "resource_limit_exceeded[resource=cpu_time limit_ms=80]",
        ),
    ] {
        let body = req(tool);
        let started = Instant::now();
        let (status, unary_body) = http_request(
            port,
            "POST",
            &format!("/v1/tools/{tool}/execute"),
            Some(&body),
        );
        assert_eq!(status, 500, "unary {tool}: {unary_body}");
        assert!(
            unary_body.contains(marker),
            "unary {tool} 缺具名标记: {unary_body}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "unary {tool} 未及时失败: {:?}",
            started.elapsed()
        );

        let (status, stream_body) = http_request(
            port,
            "POST",
            &format!("/v1/tools/{tool}/execute_stream"),
            Some(&body),
        );
        assert_eq!(status, 500, "stream {tool}: {stream_body}");
        assert!(
            stream_body.contains(marker),
            "stream {tool} 缺具名标记（应与 unary 一致）: {stream_body}"
        );

        // 每次失败后立刻验证同一服务可继续处理成功请求（运行时回收、不污染后续）。
        let (status, ok_body) = {
            let ok_tool = if tool.starts_with("wasm") {
                "wasm_ok"
            } else {
                "js_ok"
            };
            http_request(
                port,
                "POST",
                &format!("/v1/tools/{ok_tool}/execute"),
                Some(&req(ok_tool)),
            )
        };
        assert_eq!(status, 200, "{tool} 失败后恢复失败: {ok_body}");
        assert!(ok_body.contains("\"ok\":true"), "{ok_body}");
    }

    // 非法 0 声明 / 非 WASM filesystem：加载期具名拒绝，unary 与 stream 均为 403 + 可识别错误。
    for (tool, marker) in [
        ("js_zero", "invalid_permission_declaration[resources]"),
        ("wasm_zero", "invalid_permission_declaration[resources]"),
        ("js_fs", "unsupported_permission[filesystem]"),
        ("wasm_bad_fs", "invalid_permission_declaration[filesystem]"),
    ] {
        for path in [
            format!("/v1/tools/{tool}/execute"),
            format!("/v1/tools/{tool}/execute_stream"),
        ] {
            let (status, body) = http_request(port, "POST", &path, Some(&req(tool)));
            assert_eq!(status, 403, "{path}: {body}");
            assert!(body.contains("PERMISSION_DENIED"), "{path}: {body}");
            assert!(body.contains(marker), "{path}: {body}");
        }
    }

    let stderr = svc.stderr_text();
    assert!(
        stderr.contains("runtime-loader tool=wasm_cpu route=unified-runtime runtime=wasm"),
        "{stderr}"
    );
    assert!(
        stderr.contains("runtime-loader tool=js_zero route=named-reject detail=permission_denied"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("[trust-layer] execute tool=js_zero"),
        "{stderr}"
    );
    svc.stop();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn trust_layer_still_ignores_resource_permissions_regression() {
    let dir = unique_temp_dir("trust");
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
                "max_memory_mb": 1,
                "max_cpu_time_ms": 1,
                "network": ["example.com"]
            }
        }),
    );
    let exe = dir.join("legacy_trust.sh");
    let mut perms = fs::metadata(&exe).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&exe, perms).unwrap();

    // 默认：legacy 不进入 trust-layer，具名拒绝且不产生副作用。
    let input = [r#"{"tool":"legacy_trust","params":{"x":1}}"#];
    let (code, lines, stderr) = run_stdio(&dir, &[], &input);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines.len(), 1, "{lines:?}");
    let err = error_of(&lines[0]);
    assert!(err.contains("runtime_rejected"), "{err}");
    assert!(!canary.exists(), "默认拒绝不得启动外部进程");

    // 显式 --trust-layer：仍按既有边界忽略 permissions，并明确标注非强制/非沙箱。
    let (code, lines, stderr) = run_stdio(&dir, &["--trust-layer", "legacy_trust"], &input);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["ok"], true, "{:?}", lines[0]);
    assert_eq!(lines[0]["data"]["trusted"], true, "{:?}", lines[0]);
    assert_eq!(fs::read_to_string(&canary).unwrap(), r#"{"x":1}"#);
    assert!(
        stderr.contains("[trust-layer] execute tool=legacy_trust route=trust-layer permission_enforced=false non_sandbox=true"),
        "trust-layer 应明确标注非强制/非沙箱: {stderr}"
    );
    assert!(
        !stderr.contains("[runtime] execute tool=legacy_trust"),
        "{stderr}"
    );
    let _ = fs::remove_dir_all(&dir);
}
