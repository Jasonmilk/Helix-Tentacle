//! 真实 `tentacle` 主二进制 E2E：CLI-1 受控 CLI（trust-layer，默认关闭 + 显式 --cli-config）。
//!
//! 只用本地临时目录 / 本地回环端口 / 合成数据，不联网、不碰真实凭据。

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn tentacle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tentacle")
}

fn find_program(candidates: &[&str]) -> String {
    candidates
        .iter()
        .find(|p| Path::new(p).is_file())
        .unwrap_or_else(|| panic!("测试程序不存在: {candidates:?}"))
        .to_string()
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
        "tentacle-cli-e2e-{}-{}-{}",
        tag,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_cli_config(
    path: &Path,
    workspace: &Path,
    commands: serde_json::Value,
    extra: serde_json::Value,
) {
    let mut cfg = serde_json::json!({
        "tool_name": "controlled_cli",
        "description": "e2e controlled cli",
        "workspace_root": workspace.to_string_lossy(),
        "timeout_ms": 3000,
        "max_output_bytes": 4096,
        "commands": commands,
    });
    if let (Some(obj), Some(extra_obj)) = (cfg.as_object_mut(), extra.as_object()) {
        for (k, v) in extra_obj {
            obj.insert(k.clone(), v.clone());
        }
    }
    fs::write(path, serde_json::to_string_pretty(&cfg).unwrap()).expect("write cli config");
}

fn run_stdio(
    args: &[&str],
    inputs: &[String],
    envs: &[(&str, &str)],
) -> (i32, Vec<serde_json::Value>, String, Duration) {
    let started = std::time::Instant::now();
    let mut cmd = Command::new(tentacle_bin());
    cmd.arg("--transport").arg("stdio").args(args);
    cmd.env("NO_COLOR", "1");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::piped())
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
    let elapsed = started.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("stdout 非 JSON 行: {l}: {e}")))
        .collect();
    (output.status.code().unwrap_or(-1), lines, stderr, elapsed)
}

struct ServiceChild {
    child: Child,
    stderr_path: PathBuf,
    log_dir: PathBuf,
}

impl ServiceChild {
    fn spawn(args: &[&str], envs: &[(&str, &str)], tag: &str) -> Self {
        let log_dir = unique_temp_dir(tag);
        let stderr_path = log_dir.join("stderr.log");
        let stderr_file = fs::File::create(&stderr_path).expect("create stderr log");
        let mut cmd = Command::new(tentacle_bin());
        cmd.args(args)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("spawn tentacle service");
        Self {
            child,
            stderr_path,
            log_dir,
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
        let _ = fs::remove_dir_all(&self.log_dir);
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

fn parse_audit_lines(stderr: &str) -> Vec<serde_json::Value> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix("[controlled-cli] audit "))
        .map(|json| {
            serde_json::from_str(json).unwrap_or_else(|e| panic!("审计日志非 JSON: {json}: {e}"))
        })
        .collect()
}

#[test]
fn cli_is_disabled_by_default_in_stdio_and_http_without_env_or_loader_fallback() {
    let root = unique_temp_dir("disabled");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let canary = workspace.join("canary");
    let touch = find_program(&["/usr/bin/touch", "/bin/touch"]);
    let config_path = root.join("cli.json");
    write_cli_config(
        &config_path,
        &workspace,
        serde_json::json!([
            { "name": "create", "program": touch, "argv": ["{file}"], "path_params": ["file"] }
        ]),
        serde_json::json!({}),
    );

    let nonexistent_plugins = root.join("no-such-plugins");
    let input = serde_json::json!({
        "tool": "controlled_cli",
        "params": { "command": "create", "args": { "file": "canary" } }
    })
    .to_string();
    let (code, lines, stderr, _) = run_stdio(
        &["--plugins-dir", nonexistent_plugins.to_str().unwrap()],
        &[input],
        &[("TENTACLE_CLI_CONFIG", config_path.to_str().unwrap())],
    );
    assert_eq!(code, 0, "stdio 应正常退出: {stderr}");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["ok"], false, "未启用时不可执行: {}", lines[0]);
    let err = lines[0]["error"].as_str().unwrap_or("");
    assert!(err.contains("工具未找到"), "应不可发现/不可执行: {err}");
    assert!(!canary.exists(), "未启用时不得有进程副作用");
    assert!(
        !stderr.contains("[controlled-cli]") && !stderr.contains("controlled-cli 启用"),
        "env/loader 失败不得自动启用 CLI: {stderr}"
    );

    // HTTP：未传 --cli-config，即使环境变量指向有效配置也不暴露。
    let port = free_port();
    let port_s = port.to_string();
    let keys_dir = unique_temp_dir("disabled-http-keys");
    let keys_path = write_test_caller_keys(&keys_dir);
    let mut svc = ServiceChild::spawn(
        &[
            "--transport",
            "http",
            "--port",
            &port_s,
            "--caller-keys",
            &keys_path,
        ],
        &[("TENTACLE_CLI_CONFIG", config_path.to_str().unwrap())],
        "disabled-http",
    );
    wait_tcp(port);
    let (status, body) = http_request(port, "GET", "/v1/manifest", None);
    assert_eq!(status, 200, "manifest 应 200: {body}");
    let index: serde_json::Value = serde_json::from_str(&body).unwrap();
    let names: Vec<&str> = index
        .as_array()
        .expect("manifest array")
        .iter()
        .filter_map(|m| m["name"].as_str())
        .collect();
    assert!(
        !names.contains(&"controlled_cli"),
        "默认不得暴露 controlled_cli: {names:?}"
    );
    let req_body = serde_json::json!({
        "tool": "controlled_cli",
        "params": { "command": "create", "args": { "file": "canary" } }
    })
    .to_string();
    let (status, _) = http_request(
        port,
        "POST",
        "/v1/tools/controlled_cli/execute",
        Some(&req_body),
    );
    assert_eq!(status, 404, "未启用时 HTTP 执行应 404");
    assert!(!canary.exists(), "HTTP 未启用时不得有进程副作用");
    svc.stop();
    let stderr = svc.stderr_text();
    assert!(!stderr.contains("[controlled-cli] audit"), "{stderr}");
}

#[test]
fn stdio_enabled_cli_enforces_allowlist_limits_env_paths_and_audit() {
    let root = unique_temp_dir("enabled");
    let workspace = root.join("workspace");
    let outside_dir = root.join("outside");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(workspace.join("note.txt"), "note-ok\n").unwrap();
    fs::write(workspace.join("big.txt"), vec![b'A'; 2048]).unwrap();
    let outside_file = outside_dir.join("outside.txt");
    fs::write(&outside_file, "outside-secret\n").unwrap();
    symlink(&outside_file, workspace.join("link.txt")).unwrap();
    let canary = outside_dir.join("canary");

    let echo = find_program(&["/bin/echo", "/usr/bin/echo"]);
    let cat = find_program(&["/bin/cat", "/usr/bin/cat"]);
    let printenv = find_program(&["/usr/bin/printenv", "/bin/printenv"]);
    let sleep = find_program(&["/bin/sleep", "/usr/bin/sleep"]);
    let touch = find_program(&["/usr/bin/touch", "/bin/touch"]);
    let config_path = root.join("cli.json");
    write_cli_config(
        &config_path,
        &workspace,
        serde_json::json!([
            { "name": "echo", "program": echo, "argv": ["-n", "{text}"] },
            { "name": "secret_echo", "program": echo, "argv": ["-n", "{password}"] },
            { "name": "read", "program": cat, "argv": ["{file}"], "path_params": ["file"] },
            { "name": "show_env", "program": printenv, "argv": ["{name}"] },
            { "name": "slow", "program": sleep, "argv": ["{seconds}"] },
            { "name": "create", "program": touch, "argv": ["{file}"], "path_params": ["file"] }
        ]),
        serde_json::json!({
            "timeout_ms": 800,
            "max_output_bytes": 128,
            "env_allowlist": ["SAFE_VAR"]
        }),
    );

    let injection = format!("hello; touch {}", canary.display());
    let requests = vec![
        serde_json::json!({"tool":"controlled_cli","params":{"command":"echo","args":{"text":injection}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"secret_echo","args":{"password":"hunter2-super"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"show_env","args":{"name":"SAFE_VAR"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"show_env","args":{"name":"SECRET_TOKEN"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"show_env","args":{"name":"PATH"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"read","args":{"file":"note.txt"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"read","args":{"file":"big.txt"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"slow","args":{"seconds":"5"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"read","args":{"file":"../outside.txt"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"read","args":{"file":outside_file.to_string_lossy()}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"read","args":{"file":"link.txt"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"create","args":{"file":"../canary"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"read","args":{"file":"note.txt"},"cwd":"/tmp"}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"read","args":{"file":"note.txt"},"env":{"SECRET_TOKEN":"x"}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"missing","args":{}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"echo","args":{}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"echo","args":{"text":42}}}),
        serde_json::json!({"tool":"controlled_cli","params":{"command":"echo","args":{"text":"x","extra":"y"}}}),
    ]
    .into_iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>();

    let (code, lines, stderr, elapsed) = run_stdio(
        &["--cli-config", config_path.to_str().unwrap()],
        &requests,
        &[
            ("SAFE_VAR", "visible_value"),
            ("SECRET_TOKEN", "super-secret-value"),
        ],
    );
    assert_eq!(code, 0, "stdio 应正常退出: {stderr}");
    assert_eq!(lines.len(), requests.len(), "每行一条输出: {lines:?}");
    assert!(
        elapsed < Duration::from_secs(4),
        "超时 800ms 的 sleep 5 不应拖到 5s；总耗时 {:?}",
        elapsed
    );

    // 0: echo 结构化 argv，shell 注入只是字面量，无副作用。
    assert_eq!(lines[0]["ok"], true, "{}", lines[0]);
    assert_eq!(lines[0]["data"]["stdout"], injection);
    assert_eq!(lines[0]["data"]["stderr"], "");
    assert_eq!(lines[0]["data"]["exit_code"], 0);
    assert_eq!(lines[0]["data"]["success"], true);
    assert_eq!(lines[0]["data"]["route"], "trust-layer");
    assert_eq!(lines[0]["data"]["permissions_enforced"], false);
    assert_eq!(lines[0]["data"]["non_sandbox"], true);
    assert!(lines[0]["data"]["duration_ms"].is_u64());
    assert!(!canary.exists(), "shell 注入不得产生副作用");

    // 1: 成功命令输出保留 stdout；审计日志必须对 password 参数脱敏。
    assert_eq!(lines[1]["ok"], true, "{}", lines[1]);
    assert_eq!(lines[1]["data"]["stdout"], "hunter2-super");

    // 2-4: env allowlist：只传递 SAFE_VAR，不继承 SECRET_TOKEN/PATH。
    assert_eq!(lines[2]["data"]["exit_code"], 0, "{}", lines[2]);
    assert_eq!(lines[2]["data"]["stdout"], "visible_value\n");
    assert_eq!(
        lines[3]["data"]["exit_code"], 1,
        "SECRET_TOKEN 不应可见: {}",
        lines[3]
    );
    assert_eq!(lines[3]["data"]["stdout"], "");
    assert_eq!(
        lines[4]["data"]["exit_code"], 1,
        "PATH 未列入 allowlist 不应可见: {}",
        lines[4]
    );
    assert_eq!(lines[4]["data"]["stdout"], "");

    // 5: 工作区内相对路径读取成功。
    assert_eq!(lines[5]["ok"], true, "{}", lines[5]);
    assert_eq!(lines[5]["data"]["stdout"], "note-ok\n");

    // 6: 输出超限受控（kill/拒绝，具名）。
    assert_eq!(lines[6]["ok"], false, "{}", lines[6]);
    let err = lines[6]["error"].as_str().unwrap_or("");
    assert!(err.contains("cli_output_limit_exceeded"), "{err}");
    assert!(err.contains("limit_bytes=128"), "{err}");

    // 7: 超时受控（kill，具名）；总耗时断言已在上方验证。
    assert_eq!(lines[7]["ok"], false, "{}", lines[7]);
    let err = lines[7]["error"].as_str().unwrap_or("");
    assert!(err.contains("cli_timeout"), "{err}");

    // 8-11: 路径逃逸（.. / 绝对路径 / 符号链接 / touch canary）在副作用前拒绝。
    for (idx, needle) in [
        (8, "cli_workspace_escape"),
        (9, "cli_workspace_escape[reason=absolute_path]"),
        (10, "cli_workspace_escape[reason=symlink_outside]"),
        (11, "cli_workspace_escape"),
    ] {
        assert_eq!(lines[idx]["ok"], false, "line {idx}: {}", lines[idx]);
        let err = lines[idx]["error"].as_str().unwrap_or("");
        assert!(err.contains("permission denied:"), "line {idx}: {err}");
        assert!(err.contains(needle), "line {idx}: {err}");
        assert!(!err.contains("outside-secret"), "line {idx}: {err}");
    }
    assert!(!canary.exists(), "路径逃逸拒绝前不得 spawn 产生副作用");

    // 12-17: cwd/env 注入、未登记命令、非法 argv 均具名拒绝。
    for (idx, needle) in [
        (12, "cli_invalid_request[unexpected_param=cwd]"),
        (13, "cli_invalid_request[unexpected_param=env]"),
        (14, "cli_command_not_allowed"),
        (15, "cli_argv_invalid[missing_arg=text]"),
        (16, "cli_argv_invalid[param=text]"),
        (17, "cli_argv_invalid[unexpected_arg=extra]"),
    ] {
        assert_eq!(lines[idx]["ok"], false, "line {idx}: {}", lines[idx]);
        let err = lines[idx]["error"].as_str().unwrap_or("");
        assert!(err.contains("permission denied:"), "line {idx}: {err}");
        assert!(err.contains(needle), "line {idx}: {err}");
    }

    // 审计日志：每次调用一行；成功调用含 argv/cwd/exit_code/duration_ms/边界标注；无 secret 值。
    let audits = parse_audit_lines(&stderr);
    assert_eq!(
        audits.len(),
        requests.len(),
        "每次调用都应写审计日志: {}",
        audits.len()
    );
    for audit in &audits {
        assert_eq!(
            audit["cwd"],
            workspace.canonicalize().unwrap().to_string_lossy().as_ref()
        );
        assert_eq!(audit["route"], "trust-layer");
        assert_eq!(audit["permissions_enforced"], false);
        assert_eq!(audit["non_sandbox"], true);
        assert!(audit["duration_ms"].is_u64(), "{audit}");
        assert!(audit.get("command").is_some(), "{audit}");
        assert!(audit.get("exit_code").is_some(), "{audit}");
    }
    let echo_audit = &audits[0];
    assert_eq!(echo_audit["decision"], "allow");
    assert_eq!(echo_audit["command"], "echo");
    assert_eq!(echo_audit["exit_code"], 0);
    assert_eq!(
        echo_audit["argv"],
        serde_json::json!(["-n", injection]),
        "审计日志应记录 argv"
    );
    let secret_audit = &audits[1];
    assert_eq!(
        secret_audit["argv"],
        serde_json::json!(["-n", "<redacted>"])
    );
    assert!(
        !stderr.contains("hunter2-super"),
        "审计日志不得写敏感参数值: {stderr}"
    );
    assert!(
        !stderr.contains("super-secret-value"),
        "审计/日志不得泄露宿主 env secret: {stderr}"
    );
    let timeout_audit = &audits[7];
    assert_eq!(timeout_audit["decision"], "error");
    assert!(timeout_audit["reason"]
        .as_str()
        .unwrap_or("")
        .contains("cli_timeout"));
}

#[test]
fn http_enabled_cli_is_discoverable_executes_allowlist_and_maps_deny_to_403() {
    let root = unique_temp_dir("http-enabled");
    let workspace = root.join("workspace");
    let outside = root.join("outside");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(workspace.join("note.txt"), "http-note\n").unwrap();
    fs::write(outside.join("outside.txt"), "outside-http\n").unwrap();
    let canary = outside.join("canary");
    let echo = find_program(&["/bin/echo", "/usr/bin/echo"]);
    let cat = find_program(&["/bin/cat", "/usr/bin/cat"]);
    let config_path = root.join("cli.json");
    write_cli_config(
        &config_path,
        &workspace,
        serde_json::json!([
            { "name": "echo", "program": echo, "argv": ["-n", "{text}"] },
            { "name": "read", "program": cat, "argv": ["{file}"], "path_params": ["file"] }
        ]),
        serde_json::json!({ "timeout_ms": 2000, "max_output_bytes": 4096 }),
    );

    let port = free_port();
    let port_s = port.to_string();
    let keys_dir = unique_temp_dir("http-keys");
    let keys_path = write_test_caller_keys(&keys_dir);
    let mut svc = ServiceChild::spawn(
        &[
            "--transport",
            "http",
            "--port",
            &port_s,
            "--cli-config",
            config_path.to_str().unwrap(),
            "--caller-keys",
            &keys_path,
        ],
        &[],
        "http-enabled",
    );
    wait_tcp(port);

    let (status, body) = http_request(port, "GET", "/v1/manifest", None);
    assert_eq!(status, 200, "manifest 应 200: {body}");
    let index: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(
        index
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "controlled_cli"),
        "显式启用后应可发现: {body}"
    );
    let (status, manifest_body) =
        http_request(port, "GET", "/v1/tools/controlled_cli/manifest", None);
    assert_eq!(status, 200, "tool manifest 应 200: {manifest_body}");
    assert!(
        manifest_body.contains("trust-layer") && manifest_body.contains("non-sandbox"),
        "manifest 应如实标注 trust-layer/非沙箱: {manifest_body}"
    );

    let injection = format!("hello; touch {}", canary.display());
    let body = serde_json::json!({
        "tool": "controlled_cli",
        "params": { "command": "echo", "args": { "text": injection } }
    })
    .to_string();
    let (status, resp) = http_request(
        port,
        "POST",
        "/v1/tools/controlled_cli/execute",
        Some(&body),
    );
    assert_eq!(status, 200, "allowlist 内应成功: {resp}");
    let output: serde_json::Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(output["ok"], true, "{output}");
    assert_eq!(output["data"]["stdout"], injection);
    assert_eq!(output["data"]["exit_code"], 0);
    assert_eq!(output["data"]["route"], "trust-layer");
    assert_eq!(output["data"]["permissions_enforced"], false);
    assert_eq!(output["data"]["non_sandbox"], true);
    assert!(!canary.exists(), "HTTP 调用同样不得被 shell 注入");

    let deny_body = serde_json::json!({
        "tool": "controlled_cli",
        "params": { "command": "unregistered", "args": {} }
    })
    .to_string();
    let (status, resp) = http_request(
        port,
        "POST",
        "/v1/tools/controlled_cli/execute",
        Some(&deny_body),
    );
    assert_eq!(status, 403, "未登记命令应 403: {resp}");
    let err: serde_json::Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(err["code"], "PERMISSION_DENIED", "{err}");
    assert!(
        err["detail"]
            .as_str()
            .unwrap_or("")
            .contains("cli_command_not_allowed"),
        "{err}"
    );

    let escape_body = serde_json::json!({
        "tool": "controlled_cli",
        "params": { "command": "read", "args": { "file": "../outside/outside.txt" } }
    })
    .to_string();
    let (status, resp) = http_request(
        port,
        "POST",
        "/v1/tools/controlled_cli/execute",
        Some(&escape_body),
    );
    assert_eq!(status, 403, "路径逃逸应 403: {resp}");
    assert!(resp.contains("cli_workspace_escape"), "{resp}");
    assert!(
        !resp.contains("outside-http"),
        "不得泄露工作区外内容: {resp}"
    );

    svc.stop();
    let stderr = svc.stderr_text();
    assert!(stderr.contains("controlled-cli 启用"), "{stderr}");
    let audits = parse_audit_lines(&stderr);
    assert_eq!(
        audits.len(),
        3,
        "2 次执行 + 1 次拒绝均应审计: {}",
        audits.len()
    );
    assert_eq!(audits[0]["decision"], "allow");
    assert_eq!(audits[0]["exit_code"], 0);
    assert_eq!(audits[0]["argv"], serde_json::json!(["-n", injection]));
    assert_eq!(audits[1]["decision"], "deny");
    assert!(audits[1]["reason"]
        .as_str()
        .unwrap_or("")
        .contains("cli_command_not_allowed"));
    assert_eq!(audits[2]["decision"], "deny");
    assert!(audits[2]["reason"]
        .as_str()
        .unwrap_or("")
        .contains("cli_workspace_escape"));
}

#[test]
fn shell_program_config_fails_closed_before_serving() {
    let root = unique_temp_dir("bad-config");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let canary = workspace.join("canary");
    let sh = find_program(&["/bin/sh", "/usr/bin/sh"]);
    let config_path = root.join("cli.json");
    write_cli_config(
        &config_path,
        &workspace,
        serde_json::json!([
            { "name": "shell", "program": sh, "argv": ["-c", "{script}"] }
        ]),
        serde_json::json!({}),
    );
    let input = serde_json::json!({
        "tool": "controlled_cli",
        "params": { "command": "shell", "args": { "script": format!("touch {}", canary.display()) } }
    })
    .to_string();
    let (code, lines, stderr, _) = run_stdio(
        &["--cli-config", config_path.to_str().unwrap()],
        &[input],
        &[],
    );
    assert_ne!(code, 0, "shell program 配置必须 fail-closed: {stderr}");
    assert!(lines.is_empty(), "启动失败不应产生执行结果: {lines:?}");
    assert!(
        stderr.contains("cli_program_forbidden"),
        "错误应具名拒绝 shell program: {stderr}"
    );
    assert!(!stderr.contains("[controlled-cli] audit"), "{stderr}");
    assert!(!canary.exists(), "配置失败不得执行任何进程");
}
