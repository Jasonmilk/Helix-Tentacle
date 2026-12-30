//! SD-05 真实主二进制端到端：
//! Critical 带外人类批准（真实本机 PTY 操作者终端）、调用方每密钥认证、停止态（freeze）、
//! 单次消费/重放/换参/换调用方/伪造/过期/重启失效、CLI trust-layer 受同一批准门覆盖。
//!
//! 只用本地临时目录 / 本地回环端口 / 合成密钥，不联网、不碰真实凭据。

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn tentacle_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tentacle")
}

fn operator_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tentacle-operator")
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    // macOS Unix domain socket 路径必须短于 SUN_LEN（104 字节）；使用短 /tmp 前缀。
    let dir = PathBuf::from("/tmp").join(format!(
        "tentacle-sd05-{}-{}-{}",
        tag,
        std::process::id(),
        n
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

struct Fixture {
    root: PathBuf,
    workspace: PathBuf,
    state_dir: PathBuf,
    cli_config: PathBuf,
    critical_policy: PathBuf,
}

fn write_fixture(tag: &str) -> Fixture {
    let root = unique_temp_dir(tag);
    let workspace = root.join("workspace");
    let state_dir = root.join("state");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&state_dir).unwrap();

    let cli_config = root.join("cli.json");
    let cli = serde_json::json!({
        "tool_name": "critical_cli",
        "description": "sd05 e2e controlled cli elevated by operator critical policy",
        "workspace_root": workspace.to_string_lossy(),
        "timeout_ms": 3000,
        "max_output_bytes": 4096,
        "commands": [
            { "name": "touch", "program": "/usr/bin/touch", "argv": ["{name}"], "path_params": ["name"] }
        ]
    });
    fs::write(&cli_config, serde_json::to_string_pretty(&cli).unwrap()).unwrap();

    let critical_policy = root.join("critical-policy.json");
    let policy = serde_json::json!({
        "critical_tools": [{
            "tool": "critical_cli",
            "category": "high_destruction",
            "reason": "sd05 e2e trust-layer critical policy"
        }]
    });
    fs::write(
        &critical_policy,
        serde_json::to_string_pretty(&policy).unwrap(),
    )
    .unwrap();

    Fixture {
        root,
        workspace,
        state_dir,
        cli_config,
        critical_policy,
    }
}

fn write_keys(path: &Path, entries: serde_json::Value) {
    let body = serde_json::json!({ "service": "tentacle", "keys": entries });
    fs::write(path, serde_json::to_string_pretty(&body).unwrap()).unwrap();
}

fn sha(secret: &str) -> String {
    tentacle_core::caller_auth::sha256_secret_hex(secret)
}

fn key_entry(
    key_id: &str,
    secret: &str,
    scopes: &[&str],
    revoked: bool,
    not_after: Option<&str>,
) -> serde_json::Value {
    let mut v = serde_json::json!({
        "key_id": key_id,
        "principal": format!("{key_id}@example"),
        "key_sha256": sha(secret),
        "allowed_scopes": scopes,
        "revoked": revoked
    });
    if let Some(ts) = not_after {
        v["not_after"] = serde_json::Value::String(ts.to_string());
    }
    v
}

fn touch_req(name: &str) -> serde_json::Value {
    serde_json::json!({
        "tool": "critical_cli",
        "params": { "command": "touch", "args": { "name": name } }
    })
}

fn with_handle(mut req: serde_json::Value, handle: &str) -> serde_json::Value {
    req["approval_handle"] = serde_json::Value::String(handle.to_string());
    req
}

// ---------- 真实本机 PTY 操作者终端（经系统 script 分配真实 PTY） ----------

struct OperatorPty {
    child: Child,
    stdin: ChildStdin,
    output: Arc<Mutex<String>>,
}

impl OperatorPty {
    fn start(state_dir: &Path) -> Self {
        let mut cmd = Command::new("/usr/bin/script");
        cmd.arg("-q")
            .arg("-F")
            .arg("/dev/null")
            .arg(operator_bin())
            .arg("--security-state-dir")
            .arg(state_dir)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn /usr/bin/script operator pty");
        let stdout = child.stdout.take().expect("operator stdout");
        let stderr = child.stderr.take().expect("operator stderr");
        let stdin = child.stdin.take().expect("operator stdin");
        let output = Arc::new(Mutex::new(String::new()));
        let out_clone = output.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
                out_clone.lock().unwrap().push_str(&line);
                line.clear();
            }
        });
        let out_clone = output.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
                out_clone.lock().unwrap().push_str(&line);
                line.clear();
            }
        });
        Self {
            child,
            stdin,
            output,
        }
    }

    fn output(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{}", line).expect("write operator command");
        self.stdin.flush().expect("flush operator command");
    }

    fn wait_for(&self, needle: &str, timeout: Duration) -> String {
        let start = Instant::now();
        loop {
            let out = self.output();
            if out.contains(needle) {
                return out;
            }
            if start.elapsed() > timeout {
                panic!("等待操作者输出 `{}` 超时；当前输出:\n{}", needle, out);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for_after(&self, before_len: usize, needle: &str, timeout: Duration) -> String {
        let start = Instant::now();
        loop {
            let out = self.output();
            if out.len() > before_len && out[before_len..].contains(needle) {
                return out;
            }
            if start.elapsed() > timeout {
                panic!("等待操作者新增输出 `{}` 超时；当前输出:\n{}", needle, out);
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn quit(mut self) {
        let _ = writeln!(self.stdin, "quit");
        let _ = self.stdin.flush();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for OperatorPty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------- 持久 stdio 主二进制 ----------

struct StdioProc {
    child: Child,
    stdin: ChildStdin,
    rx: std::sync::mpsc::Receiver<String>,
    stderr: Arc<Mutex<String>>,
}

impl StdioProc {
    fn spawn(fx: &Fixture, ttl_ms: u64) -> Self {
        let ttl = ttl_ms.to_string();
        let mut cmd = Command::new(tentacle_bin());
        cmd.arg("--transport")
            .arg("stdio")
            .arg("--cli-config")
            .arg(&fx.cli_config)
            .arg("--security-state-dir")
            .arg(&fx.state_dir)
            .arg("--critical-policy")
            .arg(&fx.critical_policy)
            .arg("--approval-ttl-ms")
            .arg(&ttl)
            .arg("--approval-max-pending")
            .arg("16")
            .arg("--approval-max-per-caller")
            .arg("8")
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn tentacle stdio");
        let stdout = child.stdout.take().expect("stdout");
        let stderr_pipe = child.stderr.take().expect("stderr");
        let stdin = child.stdin.take().expect("stdin");
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim().to_string()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let err_clone = stderr.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr_pipe);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => err_clone.lock().unwrap().push_str(&line),
                }
            }
        });
        Self {
            child,
            stdin,
            rx,
            stderr,
        }
    }

    fn send(&mut self, req: &serde_json::Value) -> serde_json::Value {
        writeln!(self.stdin, "{}", req).expect("write stdio request");
        self.stdin.flush().expect("flush stdio request");
        let line = self
            .rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|e| {
                panic!(
                    "stdio 响应超时/失败: {e}; stderr:\n{}",
                    self.stderr.lock().unwrap()
                )
            });
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("stdio 非 JSON: {line}: {e}"))
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        thread::sleep(Duration::from_millis(60));
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }
}

impl Drop for StdioProc {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------- HTTP / gRPC 主二进制服务 ----------

struct ServiceProc {
    child: Child,
    stderr_path: PathBuf,
}

impl ServiceProc {
    fn spawn(args: &[&str], tag: &str) -> Self {
        let dir = unique_temp_dir(tag);
        let stderr_path = dir.join("stderr.log");
        let file = fs::File::create(&stderr_path).unwrap();
        let child = Command::new(tentacle_bin())
            .args(args)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(file))
            .spawn()
            .expect("spawn tentacle service");
        Self { child, stderr_path }
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        thread::sleep(Duration::from_millis(60));
    }

    fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }
}

impl Drop for ServiceProc {
    fn drop(&mut self) {
        self.stop();
    }
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind free port");
    listener.local_addr().unwrap().port()
}

fn wait_tcp(port: u16) {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    for _ in 0..100 {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("port {port} 未就绪");
}

fn wait_file(path: &Path, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    path.exists()
}

struct HttpResp {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

impl HttpResp {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| {
            panic!(
                "HTTP body 非 JSON: status={} body={} err={e}",
                self.status, self.body
            )
        })
    }
}

fn http_raw(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpResp {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect http");
    stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let body = body.unwrap_or("");
    let mut extra = String::new();
    for (k, v) in headers {
        extra.push_str(&format!("{k}: {v}\r\n"));
    }
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).expect("write http");
    stream.flush().ok();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).expect("read http");
    let (head, resp_body) = resp
        .split_once("\r\n\r\n")
        .map(|(h, b)| (h.to_string(), b.to_string()))
        .unwrap_or((resp.clone(), String::new()));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("HTTP 响应无状态行: {resp:?}"));
    let mut header_map = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            header_map.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    HttpResp {
        status,
        headers: header_map,
        body: resp_body,
    }
}

fn http_alice(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    approval_handle: Option<&str>,
) -> HttpResp {
    let mut headers: Vec<(&str, &str)> =
        vec![("Authorization", "Bearer alice.alice-secret-9f3a2b")];
    if let Some(h) = approval_handle {
        headers.push(("x-tentacle-approval-handle", h));
    }
    http_raw(port, method, path, &headers, body)
}

fn parse_audit(stderr: &str) -> Vec<serde_json::Value> {
    stderr
        .lines()
        .filter_map(|l| l.strip_prefix("[controlled-cli] audit "))
        .map(|j| serde_json::from_str(j).unwrap_or_else(|e| panic!("audit json: {j}: {e}")))
        .collect()
}

// ---------- 测试 ----------

#[test]
fn stdio_critical_approval_real_pty_single_use_binding_deny_restart() {
    let fx = write_fixture("stdio-lifecycle");
    let mut proc = StdioProc::spawn(&fx, 5000);
    let mut op = OperatorPty::start(&fx.state_dir);
    op.wait_for("frozen=false", Duration::from_secs(5));

    // 1) 无批准 -> pending，且无副作用
    let first = proc.send(&touch_req("one.txt"));
    assert_eq!(first["code"], "APPROVAL_PENDING", "{first}");
    let request_id = first["request_id"].as_str().unwrap().to_string();
    let handle = first["handle"].as_str().unwrap().to_string();
    assert!(request_id.starts_with("req_"), "{first}");
    assert!(handle.starts_with("apv_"), "{first}");
    assert_eq!(
        first["action_fingerprint"].as_str().unwrap().len(),
        64,
        "{first}"
    );
    assert!(!fx.workspace.join("one.txt").exists(), "批准前不得有副作用");

    // 2) 真实 PTY 操作者终端收到审批卡并批准 -> 原参 resume 成功且只消费一次
    op.wait_for(&request_id, Duration::from_secs(5));
    let before = op.output().len();
    op.send(&format!("approve {request_id}"));
    op.wait_for_after(
        before,
        &format!("decision action=approved request_id={request_id}"),
        Duration::from_secs(5),
    );

    let ok = proc.send(&with_handle(touch_req("one.txt"), &handle));
    assert_eq!(ok["ok"], true, "批准后应执行成功: {ok}");
    assert!(fx.workspace.join("one.txt").exists(), "批准后应有副作用");

    // 重放同一句柄 -> 拒绝（单次消费）
    let replay = proc.send(&with_handle(touch_req("one.txt"), &handle));
    assert_eq!(replay["code"], "APPROVAL_DENIED", "{replay}");
    assert!(
        replay["detail"]
            .as_str()
            .unwrap_or("")
            .contains("already_consumed"),
        "{replay}"
    );

    // 伪造句柄 -> 拒绝
    let forged = proc.send(&with_handle(
        touch_req("forged.txt"),
        "apv_req_0000000000000000.000000000000000000000000000000000000000000000000",
    ));
    assert_eq!(forged["code"], "APPROVAL_DENIED", "{forged}");
    assert!(!fx.workspace.join("forged.txt").exists());

    // 3) 换参数：带原句柄换参数被拒绝；批准原参数后成功，换参文件不存在
    let two = proc.send(&touch_req("two.txt"));
    assert_eq!(two["code"], "APPROVAL_PENDING", "{two}");
    let two_id = two["request_id"].as_str().unwrap().to_string();
    let two_handle = two["handle"].as_str().unwrap().to_string();
    let swapped = proc.send(&with_handle(touch_req("swapped.txt"), &two_handle));
    assert_eq!(swapped["code"], "APPROVAL_DENIED", "{swapped}");
    assert!(
        swapped["detail"]
            .as_str()
            .unwrap_or("")
            .contains("reason=params"),
        "{swapped}"
    );
    assert!(!fx.workspace.join("swapped.txt").exists());
    op.wait_for(&two_id, Duration::from_secs(5));
    let before = op.output().len();
    op.send(&format!("approve {two_id}"));
    op.wait_for_after(
        before,
        &format!("decision action=approved request_id={two_id}"),
        Duration::from_secs(5),
    );
    let two_ok = proc.send(&with_handle(touch_req("two.txt"), &two_handle));
    assert_eq!(two_ok["ok"], true, "{two_ok}");
    assert!(fx.workspace.join("two.txt").exists());
    assert!(!fx.workspace.join("swapped.txt").exists());

    // 4) 操作者拒绝 -> 原调用方 resume 被拒绝，无副作用
    let denied = proc.send(&touch_req("denied.txt"));
    let denied_id = denied["request_id"].as_str().unwrap().to_string();
    let denied_handle = denied["handle"].as_str().unwrap().to_string();
    op.wait_for(&denied_id, Duration::from_secs(5));
    let before = op.output().len();
    op.send(&format!("deny {denied_id}"));
    op.wait_for_after(
        before,
        &format!("decision action=denied request_id={denied_id}"),
        Duration::from_secs(5),
    );
    let denied_resume = proc.send(&with_handle(touch_req("denied.txt"), &denied_handle));
    assert_eq!(denied_resume["code"], "APPROVAL_DENIED", "{denied_resume}");
    assert!(
        denied_resume["detail"]
            .as_str()
            .unwrap_or("")
            .contains("approval_denied_by_operator"),
        "{denied_resume}"
    );
    assert!(!fx.workspace.join("denied.txt").exists());

    // 5) 批准后服务重启：旧句柄失效，重启后不得执行
    let restart = proc.send(&touch_req("restart.txt"));
    let restart_id = restart["request_id"].as_str().unwrap().to_string();
    let restart_handle = restart["handle"].as_str().unwrap().to_string();
    op.wait_for(&restart_id, Duration::from_secs(5));
    let before = op.output().len();
    op.send(&format!("approve {restart_id}"));
    op.wait_for_after(
        before,
        &format!("decision action=approved request_id={restart_id}"),
        Duration::from_secs(5),
    );
    op.quit();
    proc.stop();

    let mut proc2 = StdioProc::spawn(&fx, 5000);
    let after_restart = proc2.send(&with_handle(touch_req("restart.txt"), &restart_handle));
    assert_eq!(after_restart["code"], "APPROVAL_DENIED", "{after_restart}");
    assert!(
        after_restart["detail"]
            .as_str()
            .unwrap_or("")
            .contains("invalidated_restart"),
        "{after_restart}"
    );
    assert!(
        !fx.workspace.join("restart.txt").exists(),
        "重启后旧批准句柄不得产生副作用"
    );

    // 真实执行审计只记录一次 allow（一次批准一次执行），证明单次消费与无批准/拒绝无执行。
    let stderr = {
        proc2.stop();
        let s1 = proc.stderr();
        let s2 = proc2.stderr();
        format!("{s1}\n{s2}")
    };
    let audits = parse_audit(&stderr);
    let allow_one: Vec<_> = audits
        .iter()
        .filter(|a| a["decision"] == "allow" && a["argv"].to_string().contains("one.txt"))
        .collect();
    assert_eq!(allow_one.len(), 1, "one.txt 只能真实执行一次: {audits:?}");
    let allow_two: Vec<_> = audits
        .iter()
        .filter(|a| a["decision"] == "allow" && a["argv"].to_string().contains("two.txt"))
        .collect();
    assert_eq!(allow_two.len(), 1, "{audits:?}");
    let allow_total = audits.iter().filter(|a| a["decision"] == "allow").count();
    assert_eq!(
        allow_total, 2,
        "只允许两次真实执行（one/two），其余均不得触发 CLI: {audits:?}"
    );
    for forbidden in ["denied.txt", "swapped.txt", "restart.txt"] {
        assert!(
            !audits
                .iter()
                .any(|a| a["decision"] == "allow" && a["argv"].to_string().contains(forbidden)),
            "禁止执行 {forbidden}: {audits:?}"
        );
    }

    let _ = fs::remove_dir_all(&fx.root);
}

#[test]
fn stdio_expiry_and_late_operator_approval_are_rejected() {
    let fx = write_fixture("stdio-expiry");
    let mut proc = StdioProc::spawn(&fx, 700);
    let mut op = OperatorPty::start(&fx.state_dir);
    op.wait_for("frozen=false", Duration::from_secs(5));

    let pending = proc.send(&touch_req("late.txt"));
    assert_eq!(pending["code"], "APPROVAL_PENDING", "{pending}");
    let request_id = pending["request_id"].as_str().unwrap().to_string();
    let handle = pending["handle"].as_str().unwrap().to_string();
    op.wait_for(&request_id, Duration::from_secs(5));

    // 等待 TTL 过期后：操作者批准失败；调用方 resume 返回过期拒绝；无副作用。
    thread::sleep(Duration::from_millis(1100));
    let before = op.output().len();
    op.send(&format!("approve {request_id}"));
    op.wait_for_after(before, "request expired", Duration::from_secs(5));
    let expired = proc.send(&with_handle(touch_req("late.txt"), &handle));
    assert_eq!(expired["code"], "APPROVAL_DENIED", "{expired}");
    assert!(
        expired["detail"].as_str().unwrap_or("").contains("expired"),
        "{expired}"
    );
    assert!(!fx.workspace.join("late.txt").exists());
    op.quit();
    proc.stop();
    let _ = fs::remove_dir_all(&fx.root);
}

#[test]
fn freeze_persists_across_restart_blocks_cli_and_only_real_tty_operator_can_unfreeze() {
    let fx = write_fixture("freeze");
    let mut proc = StdioProc::spawn(&fx, 5000);
    let mut op = OperatorPty::start(&fx.state_dir);
    op.wait_for("frozen=false", Duration::from_secs(5));

    // 非 TTY 的 operator 二进制必须拒绝（exit 2），不能成为绕过入口。
    let nontty = Command::new(operator_bin())
        .arg("--security-state-dir")
        .arg(&fx.state_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run operator non-tty");
    assert_eq!(
        nontty.status.code(),
        Some(2),
        "非 TTY 必须以 2 拒绝: {:?}",
        nontty
    );

    // 操作者 freeze
    let before = op.output().len();
    op.send("freeze sd05 e2e incident");
    op.wait_for_after(before, "freeze frozen=true", Duration::from_secs(5));

    // freeze 阻断 trust-layer/CLI：即使带伪造句柄或 "unfreeze" 字符串也不能解除，且不创建待批。
    for h in ["unfreeze", "apv_req_0000000000000000.00"] {
        let resp = proc.send(&with_handle(touch_req("frozen.txt"), h));
        assert_eq!(resp["code"], "EXECUTION_FROZEN", "{resp}");
        assert!(!fx.workspace.join("frozen.txt").exists());
    }
    let before = op.output().len();
    op.send("status");
    op.wait_for_after(before, "pending=0", Duration::from_secs(5));
    assert!(op.output().contains("frozen=true"), "{}", op.output());

    op.quit();
    proc.stop();

    // 重启后 freeze 必须仍然生效（模型/调用方/服务器重启都不能清除）
    let mut proc2 = StdioProc::spawn(&fx, 5000);
    let frozen_after_restart = proc2.send(&touch_req("frozen.txt"));
    assert_eq!(
        frozen_after_restart["code"], "EXECUTION_FROZEN",
        "{frozen_after_restart}"
    );
    assert!(!fx.workspace.join("frozen.txt").exists());

    // 新的真实 PTY 操作者看到 frozen=true 并可解冻；解冻后请求回到 pending 而非直接执行。
    let mut op2 = OperatorPty::start(&fx.state_dir);
    op2.wait_for("frozen=true", Duration::from_secs(5));
    let before = op2.output().len();
    op2.send("unfreeze sd05 e2e resolved");
    op2.wait_for_after(before, "freeze frozen=false", Duration::from_secs(5));

    let pending = proc2.send(&touch_req("after-unfreeze.txt"));
    assert_eq!(pending["code"], "APPROVAL_PENDING", "{pending}");
    assert!(!fx.workspace.join("after-unfreeze.txt").exists());
    op2.quit();
    proc2.stop();
    let _ = fs::remove_dir_all(&fx.root);
}

#[test]
fn http_caller_auth_freeze_and_critical_approval_matrix() {
    let fx = write_fixture("http-matrix");
    let keys_path = fx.root.join("caller-keys.json");
    write_keys(
        &keys_path,
        serde_json::json!([
            key_entry(
                "alice",
                "alice-secret-9f3a2b",
                &["execute", "manifest:read"],
                false,
                None
            ),
            key_entry(
                "eve",
                "eve-secret-4c5d6e",
                &["execute", "manifest:read"],
                false,
                None
            ),
            key_entry(
                "dave",
                "dave-secret-7a8b9c",
                &["manifest:read"],
                false,
                None
            ),
            key_entry(
                "bob",
                "bob-secret-1a2b3c",
                &["execute", "manifest:read"],
                true,
                None
            ),
            key_entry(
                "carol",
                "carol-secret-6f7e8d",
                &["execute", "manifest:read"],
                false,
                Some("2000-01-01T00:00:00Z")
            ),
        ]),
    );
    let port = free_port();
    let port_s = port.to_string();
    let keys_s = keys_path.to_string_lossy().to_string();
    let cli_s = fx.cli_config.to_string_lossy().to_string();
    let state_s = fx.state_dir.to_string_lossy().to_string();
    let policy_s = fx.critical_policy.to_string_lossy().to_string();
    let mut svc = ServiceProc::spawn(
        &[
            "--transport",
            "http",
            "--port",
            &port_s,
            "--cli-config",
            &cli_s,
            "--security-state-dir",
            &state_s,
            "--critical-policy",
            &policy_s,
            "--caller-keys",
            &keys_s,
            "--approval-ttl-ms",
            "60000",
        ],
        "http-matrix",
    );
    wait_tcp(port);

    // 1) 空密钥表 -> 503 GATE_AUTH_UNAVAILABLE（不因缺少配置回落匿名）
    let empty_port = free_port();
    let empty_port_s = empty_port.to_string();
    let mut empty_svc = ServiceProc::spawn(
        &[
            "--transport",
            "http",
            "--port",
            &empty_port_s,
            "--cli-config",
            &cli_s,
        ],
        "http-empty-keys",
    );
    wait_tcp(empty_port);
    let empty = http_raw(empty_port, "GET", "/v1/manifest", &[], None);
    assert_eq!(empty.status, 503, "{}", empty.body);
    assert_eq!(empty.json()["code"], "GATE_AUTH_UNAVAILABLE");
    let empty_exec = http_raw(
        empty_port,
        "POST",
        "/v1/tools/critical_cli/execute",
        &[],
        Some(&touch_req("empty-keys.txt").to_string()),
    );
    assert_eq!(empty_exec.status, 503);
    assert!(!fx.workspace.join("empty-keys.txt").exists());
    empty_svc.stop();

    // 2) 调用方认证矩阵：缺失/错误/未知/吊销/过期/scope 不足 全部在任何处理前拒绝且不泄密
    let missing = http_raw(port, "GET", "/v1/manifest", &[], None);
    assert_eq!(missing.status, 401, "{}", missing.body);
    assert_eq!(missing.json()["code"], "AUTH_MISSING");
    assert!(missing
        .headers
        .get("www-authenticate")
        .map(|v| v.contains("Bearer"))
        .unwrap_or(false));
    assert!(!missing.body.contains("alice-secret"), "{}", missing.body);

    for (label, secret) in [
        ("wrong", "alice.wrong-secret-value"),
        ("unknown", "mallory.mallory-secret"),
        ("revoked", "bob.bob-secret-1a2b3c"),
        ("expired", "carol.carol-secret-6f7e8d"),
        ("malformed", "not-a-bearer-token"),
    ] {
        let auth = format!("Bearer {secret}");
        let resp = http_raw(
            port,
            "GET",
            "/v1/manifest",
            &[("Authorization", &auth)],
            None,
        );
        assert_eq!(resp.status, 401, "{label}: {}", resp.body);
        assert_eq!(
            resp.json()["code"],
            "INVALID_TOKEN",
            "{label}: {}",
            resp.body
        );
        assert!(
            resp.body.contains("invalid_token"),
            "{label}: {}",
            resp.body
        );
        assert!(
            !resp.body.contains(secret),
            "{label} 泄露凭据: {}",
            resp.body
        );
        assert!(
            !resp.body.contains(&sha(secret)),
            "{label} 泄露哈希: {}",
            resp.body
        );
    }

    let dave_manifest = http_raw(
        port,
        "GET",
        "/v1/manifest",
        &[("Authorization", "Bearer dave.dave-secret-7a8b9c")],
        None,
    );
    assert_eq!(dave_manifest.status, 200, "{}", dave_manifest.body);
    let dave_exec = http_raw(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        &[("Authorization", "Bearer dave.dave-secret-7a8b9c")],
        Some(&touch_req("dave.txt").to_string()),
    );
    assert_eq!(dave_exec.status, 403, "{}", dave_exec.body);
    assert_eq!(
        dave_exec.json()["code"],
        "INSUFFICIENT_SCOPE",
        "{}",
        dave_exec.body
    );
    assert!(!fx.workspace.join("dave.txt").exists());

    // 3) Critical HTTP pending（428）-> 无副作用；伪造/换调用方/换参数均拒绝
    let req = touch_req("http-one.txt").to_string();
    let pending = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&req),
        None,
    );
    assert_eq!(pending.status, 428, "{}", pending.body);
    let pj = pending.json();
    assert_eq!(pj["code"], "APPROVAL_PENDING", "{pj}");
    let request_id = pj["request_id"].as_str().unwrap().to_string();
    let handle = pj["handle"].as_str().unwrap().to_string();
    assert!(!fx.workspace.join("http-one.txt").exists());

    let forged = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&req),
        Some("apv_req_ffffffffffffffff.deadbeef"),
    );
    assert_eq!(forged.status, 403, "{}", forged.body);
    assert_eq!(forged.json()["code"], "APPROVAL_DENIED", "{}", forged.body);

    let eve_swap = http_raw(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        &[
            ("Authorization", "Bearer eve.eve-secret-4c5d6e"),
            ("x-tentacle-approval-handle", &handle),
        ],
        Some(&req),
    );
    assert_eq!(eve_swap.status, 403, "{}", eve_swap.body);
    assert_eq!(
        eve_swap.json()["code"],
        "APPROVAL_DENIED",
        "{}",
        eve_swap.body
    );
    assert!(
        eve_swap.json()["detail"]
            .as_str()
            .unwrap_or("")
            .contains("reason=caller"),
        "{}",
        eve_swap.body
    );

    let param_swap_req = touch_req("http-swapped.txt").to_string();
    let param_swap = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&param_swap_req),
        Some(&handle),
    );
    assert_eq!(param_swap.status, 403, "{}", param_swap.body);
    assert_eq!(
        param_swap.json()["code"],
        "APPROVAL_DENIED",
        "{}",
        param_swap.body
    );
    assert!(
        param_swap.json()["detail"]
            .as_str()
            .unwrap_or("")
            .contains("reason=params"),
        "{}",
        param_swap.body
    );
    assert!(!fx.workspace.join("http-swapped.txt").exists());

    // 真实 PTY 操作者批准 -> 原调用方原参数 resume 成功，重放拒绝
    let mut op = OperatorPty::start(&fx.state_dir);
    op.wait_for(&request_id, Duration::from_secs(5));
    let before = op.output().len();
    op.send(&format!("approve {request_id}"));
    op.wait_for_after(
        before,
        &format!("decision action=approved request_id={request_id}"),
        Duration::from_secs(5),
    );

    let ok = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&req),
        Some(&handle),
    );
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(ok.json()["ok"], true, "{}", ok.body);
    assert!(fx.workspace.join("http-one.txt").exists());
    let replay = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&req),
        Some(&handle),
    );
    assert_eq!(replay.status, 403, "{}", replay.body);
    assert_eq!(replay.json()["code"], "APPROVAL_DENIED", "{}", replay.body);
    assert!(
        replay.json()["detail"]
            .as_str()
            .unwrap_or("")
            .contains("already_consumed"),
        "{}",
        replay.body
    );

    // 4) /execute_stream 也走同一批准门：pending 428 -> 批准 -> 200 -> 重放 403
    let stream_req = touch_req("http-stream.txt").to_string();
    let sp = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute_stream",
        Some(&stream_req),
        None,
    );
    assert_eq!(sp.status, 428, "{}", sp.body);
    let spj = sp.json();
    let stream_id = spj["request_id"].as_str().unwrap().to_string();
    let stream_handle = spj["handle"].as_str().unwrap().to_string();
    assert!(!fx.workspace.join("http-stream.txt").exists());
    op.wait_for(&stream_id, Duration::from_secs(5));
    let before = op.output().len();
    op.send(&format!("approve {stream_id}"));
    op.wait_for_after(
        before,
        &format!("decision action=approved request_id={stream_id}"),
        Duration::from_secs(5),
    );
    let sok = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute_stream",
        Some(&stream_req),
        Some(&stream_handle),
    );
    assert_eq!(sok.status, 200, "{}", sok.body);
    assert!(sok.body.contains("\"ok\":true"), "{}", sok.body);
    assert!(fx.workspace.join("http-stream.txt").exists());
    let sreplay = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute_stream",
        Some(&stream_req),
        Some(&stream_handle),
    );
    assert_eq!(sreplay.status, 403, "{}", sreplay.body);

    // 5) 并发抢用同一已批准句柄：恰好一个 200，其余 403；只允许一次真实执行
    let race_req = touch_req("http-race.txt").to_string();
    let race_pending = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&race_req),
        None,
    );
    assert_eq!(race_pending.status, 428, "{}", race_pending.body);
    let race_id = race_pending.json()["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let race_handle = race_pending.json()["handle"].as_str().unwrap().to_string();
    op.wait_for(&race_id, Duration::from_secs(5));
    let before = op.output().len();
    op.send(&format!("approve {race_id}"));
    op.wait_for_after(
        before,
        &format!("decision action=approved request_id={race_id}"),
        Duration::from_secs(5),
    );

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let mut joins = Vec::new();
    for _ in 0..2 {
        let barrier = barrier.clone();
        let body = race_req.clone();
        let handle = race_handle.clone();
        joins.push(thread::spawn(move || {
            barrier.wait();
            http_alice(
                port,
                "POST",
                "/v1/tools/critical_cli/execute",
                Some(&body),
                Some(&handle),
            )
        }));
    }
    let mut statuses: Vec<u16> = joins
        .into_iter()
        .map(|j| j.join().unwrap().status)
        .collect();
    statuses.sort_unstable();
    assert_eq!(
        statuses,
        vec![200, 403],
        "并发抢用必须恰好一个成功一个拒绝: {statuses:?}"
    );
    assert!(fx.workspace.join("http-race.txt").exists());

    // 6) 操作者 freeze：阻断 HTTP 调用（含带句柄/解冻字符串），无自由冻结/解冻 API
    let before = op.output().len();
    op.send("freeze http incident");
    op.wait_for_after(before, "freeze frozen=true", Duration::from_secs(5));
    let frozen = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&touch_req("http-frozen.txt").to_string()),
        Some("unfreeze"),
    );
    assert_eq!(frozen.status, 403, "{}", frozen.body);
    assert_eq!(frozen.json()["code"], "EXECUTION_FROZEN", "{}", frozen.body);
    assert!(!fx.workspace.join("http-frozen.txt").exists());
    let no_api = http_alice(port, "POST", "/v1/freeze", Some("{}"), None);
    assert_eq!(
        no_api.status, 404,
        "不得存在 HTTP freeze 端点: {}",
        no_api.body
    );
    let still_frozen = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&touch_req("http-frozen.txt").to_string()),
        None,
    );
    assert_eq!(still_frozen.status, 403, "{}", still_frozen.body);
    assert_eq!(
        still_frozen.json()["code"],
        "EXECUTION_FROZEN",
        "{}",
        still_frozen.body
    );

    let before = op.output().len();
    op.send("unfreeze http resolved");
    op.wait_for_after(before, "freeze frozen=false", Duration::from_secs(5));
    let after_unfreeze = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&touch_req("http-frozen.txt").to_string()),
        None,
    );
    assert_eq!(
        after_unfreeze.status, 428,
        "解冻后先进入待批而非直接执行: {}",
        after_unfreeze.body
    );
    assert!(!fx.workspace.join("http-frozen.txt").exists());

    op.quit();
    svc.stop();
    let audits = parse_audit(&svc.stderr());
    let race_allows: Vec<_> = audits
        .iter()
        .filter(|a| a["decision"] == "allow" && a["argv"].to_string().contains("http-race.txt"))
        .collect();
    assert_eq!(race_allows.len(), 1, "并发抢用只能真实执行一次: {audits:?}");
    let _ = fs::remove_dir_all(&fx.root);
}

#[test]
fn http_freeze_persists_across_restart() {
    let fx = write_fixture("http-freeze-restart");
    let keys_path = fx.root.join("caller-keys.json");
    write_keys(
        &keys_path,
        serde_json::json!([key_entry(
            "alice",
            "alice-secret-9f3a2b",
            &["execute", "manifest:read"],
            false,
            None
        )]),
    );
    let port = free_port();
    let port_s = port.to_string();
    let keys_s = keys_path.to_string_lossy().to_string();
    let cli_s = fx.cli_config.to_string_lossy().to_string();
    let state_s = fx.state_dir.to_string_lossy().to_string();
    let policy_s = fx.critical_policy.to_string_lossy().to_string();
    let args = [
        "--transport",
        "http",
        "--port",
        &port_s,
        "--cli-config",
        &cli_s,
        "--security-state-dir",
        &state_s,
        "--critical-policy",
        &policy_s,
        "--caller-keys",
        &keys_s,
    ];
    let mut svc = ServiceProc::spawn(&args, "http-freeze-1");
    wait_tcp(port);
    let mut op = OperatorPty::start(&fx.state_dir);
    op.wait_for("frozen=false", Duration::from_secs(5));
    let before = op.output().len();
    op.send("freeze persist across restart");
    op.wait_for_after(before, "freeze frozen=true", Duration::from_secs(5));
    op.quit();
    svc.stop();

    let mut svc2 = ServiceProc::spawn(&args, "http-freeze-2");
    wait_tcp(port);
    let frozen = http_alice(
        port,
        "POST",
        "/v1/tools/critical_cli/execute",
        Some(&touch_req("restart-frozen.txt").to_string()),
        None,
    );
    assert_eq!(frozen.status, 403, "{}", frozen.body);
    assert_eq!(frozen.json()["code"], "EXECUTION_FROZEN", "{}", frozen.body);
    assert!(!fx.workspace.join("restart-frozen.txt").exists());

    let mut op2 = OperatorPty::start(&fx.state_dir);
    op2.wait_for("frozen=true", Duration::from_secs(5));
    let before = op2.output().len();
    op2.send("unfreeze");
    op2.wait_for_after(before, "freeze frozen=false", Duration::from_secs(5));
    op2.quit();
    svc2.stop();
    let _ = fs::remove_dir_all(&fx.root);
}

#[tokio::test]
async fn grpc_caller_auth_and_critical_approval_mapping_end_to_end() {
    use tentacle_transport_grpc::proto::tentacle_service_client::TentacleServiceClient;
    use tentacle_transport_grpc::proto::{ExecuteToolRequest, ListManifestsRequest};

    let fx = write_fixture("grpc-matrix");
    let keys_path = fx.root.join("caller-keys.json");
    write_keys(
        &keys_path,
        serde_json::json!([key_entry(
            "alice",
            "alice-secret-9f3a2b",
            &["execute", "manifest:read"],
            false,
            None
        )]),
    );
    let port = free_port();
    let port_s = port.to_string();
    let keys_s = keys_path.to_string_lossy().to_string();
    let cli_s = fx.cli_config.to_string_lossy().to_string();
    let state_s = fx.state_dir.to_string_lossy().to_string();
    let policy_s = fx.critical_policy.to_string_lossy().to_string();
    let mut svc = ServiceProc::spawn(
        &[
            "--transport",
            "grpc",
            "--grpc-port",
            &port_s,
            "--cli-config",
            &cli_s,
            "--security-state-dir",
            &state_s,
            "--critical-policy",
            &policy_s,
            "--caller-keys",
            &keys_s,
            "--approval-ttl-ms",
            "60000",
        ],
        "grpc-matrix",
    );
    wait_tcp(port);
    let endpoint = format!("http://127.0.0.1:{port}");
    let mut client = None;
    for _ in 0..60 {
        if let Ok(c) = TentacleServiceClient::connect(endpoint.clone()).await {
            client = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut client = client.expect("connect grpc");

    let missing = client
        .list_manifests(tonic::Request::new(ListManifestsRequest {}))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), tonic::Code::Unauthenticated);
    assert!(
        missing.message().contains("AUTH_MISSING"),
        "{}",
        missing.message()
    );

    let mut bad = tonic::Request::new(ListManifestsRequest {});
    bad.metadata_mut().insert(
        "authorization",
        "Bearer alice.wrong-secret".parse().unwrap(),
    );
    let bad = client.list_manifests(bad).await.unwrap_err();
    assert_eq!(bad.code(), tonic::Code::Unauthenticated);
    assert!(bad.message().contains("INVALID_TOKEN"), "{}", bad.message());
    assert!(!bad.message().contains("wrong-secret"), "{}", bad.message());

    let body = touch_req("grpc-one.txt").to_string();
    let req = ExecuteToolRequest {
        tool: "critical_cli".into(),
        params: r#"{"command":"touch","args":{"name":"grpc-one.txt"}}"#.into(),
        ..Default::default()
    };
    let _ = body;
    let mut pending_req = tonic::Request::new(req.clone());
    pending_req.metadata_mut().insert(
        "authorization",
        "Bearer alice.alice-secret-9f3a2b".parse().unwrap(),
    );
    let pending = client.execute_tool(pending_req).await.unwrap_err();
    assert_eq!(
        pending.code(),
        tonic::Code::FailedPrecondition,
        "{}",
        pending.message()
    );
    let msg = pending.message().to_string();
    let json_part = msg.strip_prefix("APPROVAL_PENDING: ").expect(&msg);
    let challenge: serde_json::Value = serde_json::from_str(json_part).expect(json_part);
    let request_id = challenge["request_id"].as_str().unwrap().to_string();
    let handle = challenge["handle"].as_str().unwrap().to_string();
    assert!(!fx.workspace.join("grpc-one.txt").exists());

    let mut op = OperatorPty::start(&fx.state_dir);
    op.wait_for(&request_id, Duration::from_secs(5));
    let before = op.output().len();
    op.send(&format!("approve {request_id}"));
    op.wait_for_after(
        before,
        &format!("decision action=approved request_id={request_id}"),
        Duration::from_secs(5),
    );

    let mut ok_req = tonic::Request::new(req.clone());
    ok_req.metadata_mut().insert(
        "authorization",
        "Bearer alice.alice-secret-9f3a2b".parse().unwrap(),
    );
    ok_req
        .metadata_mut()
        .insert("x-tentacle-approval-handle", handle.parse().unwrap());
    let ok = client
        .execute_tool(ok_req)
        .await
        .expect("approved grpc execute")
        .into_inner();
    assert!(ok.ok, "{ok:?}");
    assert!(fx.workspace.join("grpc-one.txt").exists());

    let mut replay_req = tonic::Request::new(req);
    replay_req.metadata_mut().insert(
        "authorization",
        "Bearer alice.alice-secret-9f3a2b".parse().unwrap(),
    );
    replay_req
        .metadata_mut()
        .insert("x-tentacle-approval-handle", handle.parse().unwrap());
    let replay = client.execute_tool(replay_req).await.unwrap_err();
    assert_eq!(
        replay.code(),
        tonic::Code::PermissionDenied,
        "{}",
        replay.message()
    );
    assert!(
        replay.message().contains("APPROVAL_DENIED"),
        "{}",
        replay.message()
    );
    assert!(
        replay.message().contains("already_consumed"),
        "{}",
        replay.message()
    );

    op.quit();
    svc.stop();
    let _ = fs::remove_dir_all(&fx.root);
}

#[test]
fn consensus_flag_is_rejected_and_operator_requires_tty() {
    let fx = write_fixture("consensus-rejected");
    let output = Command::new(tentacle_bin())
        .args([
            "--transport",
            "stdio",
            "--consensus",
            "noop",
            "--security-state-dir",
            fx.state_dir.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("run tentacle with --consensus");
    assert_eq!(output.status.code(), Some(1), "--consensus 必须报错退出");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--consensus noop 已移除"), "{stderr}");
    assert!(!fx.workspace.join("anything").exists());

    let op = Command::new(operator_bin())
        .arg("--security-state-dir")
        .arg(&fx.state_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run operator without tty");
    assert_eq!(op.status.code(), Some(2), "operator 非 TTY 必须拒绝");
    let _ = fs::remove_dir_all(&fx.root);
}

#[test]
fn wait_file_helper_is_used_for_async_side_effect_checks() {
    // 保留给 E2E 的异步副作用轮询工具自检，避免未使用告警。
    let dir = unique_temp_dir("wait-file");
    let p = dir.join("x");
    assert!(!wait_file(&p, Duration::from_millis(30)));
    fs::write(&p, b"x").unwrap();
    assert!(wait_file(&p, Duration::from_millis(30)));
    let _ = fs::remove_dir_all(dir);
}
