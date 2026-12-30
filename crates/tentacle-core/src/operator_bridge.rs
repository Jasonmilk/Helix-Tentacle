//! 本机操作者终端桥（SD-05）：唯一的 Critical 批准/拒绝与 freeze/unfreeze 命令入口。
//!
//! - 监听 `security-state-dir/operator.sock`（0700 目录 + 0600 Unix socket，仅同主机本机可达）；
//! - 只接受本机操作者终端进程（`tentacle-operator`）的 hello/command；
//! - 服务器自身、HTTP、gRPC、MCP、工具参数与模型均没有批准 API；
//! - 审批卡由 `SecurityRuntime` 的确定性字段生成并在连接时/新请求时下发展示；
//! - pilot 首版是 OS 操作者控制台（本地 TTY），不是密码学人体证明；同账户恶意自动化/物理入侵
//!   不在威胁模型内。

use crate::approval::{operator_socket_path, SecurityRuntime};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct OperatorBridge {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl OperatorBridge {
    pub fn start(runtime: Arc<SecurityRuntime>) -> Result<Self, String> {
        let socket_path = operator_socket_path(runtime.state_dir());
        if socket_path.exists() {
            let meta = fs::symlink_metadata(&socket_path)
                .map_err(|e| format!("operator_socket_stat_failed: {e}"))?;
            if !meta.file_type().is_socket() {
                return Err(format!(
                    "operator_socket_path_exists_not_socket[path={}]: 拒绝覆盖非 socket 文件",
                    socket_path.display()
                ));
            }
            fs::remove_file(&socket_path)
                .map_err(|e| format!("operator_socket_stale_remove_failed: {e}"))?;
        }
        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            format!(
                "operator_socket_bind_failed[path={}]: {e}",
                socket_path.display()
            )
        })?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("operator_socket_chmod_failed: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("operator_socket_nonblocking_failed: {e}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let socket_for_thread = socket_path.clone();
        let join = thread::Builder::new()
            .name("tentacle-operator-bridge".to_string())
            .spawn(move || {
                server_loop(listener, runtime, stop_thread, socket_for_thread);
            })
            .map_err(|e| format!("operator_bridge_spawn_failed: {e}"))?;

        Ok(Self {
            socket_path,
            stop,
            join: Some(join),
        })
    }

    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket_path
    }
}

impl Drop for OperatorBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

type Clients = Arc<Mutex<HashMap<u64, mpsc::Sender<String>>>>;

fn server_loop(
    listener: UnixListener,
    runtime: Arc<SecurityRuntime>,
    stop: Arc<AtomicBool>,
    _socket_path: PathBuf,
) {
    let clients: Clients = Arc::new(Mutex::new(HashMap::new()));
    let mut next_client_id = 1u64;
    let mut seen_pending: HashSet<String> = HashSet::new();

    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                let id = next_client_id;
                next_client_id = next_client_id.wrapping_add(1);
                spawn_client(id, stream, runtime.clone(), clients.clone());
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }

        // 轮询待批列表，把新出现的审批卡确定性广播给已连接的操作者终端。
        let snapshot = runtime.operator_snapshot();
        let current_ids: HashSet<String> = snapshot
            .pending
            .iter()
            .map(|view| view.request_id.clone())
            .collect();
        for view in &snapshot.pending {
            if !seen_pending.contains(&view.request_id) {
                let line = json!({
                    "type": "approval_card",
                    "request_id": view.request_id,
                    "tool": view.tool,
                    "card": view.card,
                })
                .to_string();
                broadcast(&clients, &line);
            }
        }
        seen_pending = current_ids;
        thread::sleep(Duration::from_millis(25));
    }
}

fn spawn_client(id: u64, stream: UnixStream, runtime: Arc<SecurityRuntime>, clients: Clients) {
    let (tx, rx) = mpsc::channel::<String>();
    clients
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, tx.clone());

    let write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => {
            clients
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return;
        }
    };
    thread::spawn(move || {
        let mut writer = write_stream;
        while let Ok(line) = rx.recv() {
            if writer.write_all(line.as_bytes()).is_err() {
                break;
            }
            if writer.write_all(b"\n").is_err() {
                break;
            }
            if writer.flush().is_err() {
                break;
            }
        }
    });

    thread::spawn(move || {
        let _ = stream.set_nonblocking(false);
        let reader_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(_) => {
                clients
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                return;
            }
        };
        let mut reader = BufReader::new(reader_stream);
        let mut line = String::new();

        // 1) 强制 hello：必须是本机操作者终端进程（tty=true + pid）。
        line.clear();
        match reader.read_line(&mut line) {
            Ok(n) if n > 0 => {}
            _ => {
                clients
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                return;
            }
        }
        let hello: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => {
                let _ = tx.send(
                    json!({"type":"error","message":"invalid operator hello json"}).to_string(),
                );
                clients
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                return;
            }
        };
        let is_operator = hello.get("op").and_then(Value::as_str) == Some("hello")
            && hello.get("tty").and_then(Value::as_bool) == Some(true)
            && hello.get("pid").and_then(Value::as_u64).is_some();
        if !is_operator {
            let _ = tx.send(
                json!({"type":"error","message":"operator hello requires {op:hello,tty:true,pid}"})
                    .to_string(),
            );
            clients
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return;
        }
        let operator_pid = hello.get("pid").and_then(Value::as_u64).unwrap_or(0);
        let operator_label = format!("local-operator-tty[pid={}]", operator_pid);

        // 连接时发送当前状态与全部待批卡片。
        let snapshot = runtime.operator_snapshot();
        let _ = tx.send(status_line(&snapshot));
        for view in &snapshot.pending {
            let _ = tx.send(
                json!({
                    "type": "approval_card",
                    "request_id": view.request_id,
                    "tool": view.tool,
                    "card": view.card,
                })
                .to_string(),
            );
        }

        // 2) 命令循环。
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(_) => {
                    let _ = tx.send(
                        json!({"type":"error","message":"invalid operator message json"})
                            .to_string(),
                    );
                    continue;
                }
            };
            if msg.get("op").and_then(Value::as_str) != Some("command") {
                let _ = tx.send(
                    json!({"type":"error","message":"expected {op:command,line}"}).to_string(),
                );
                continue;
            }
            let Some(command_line) = msg.get("line").and_then(Value::as_str) else {
                let _ = tx.send(
                    json!({"type":"error","message":"command line must be a string"}).to_string(),
                );
                continue;
            };
            let outcome =
                execute_operator_command(command_line, &operator_label, &runtime, &clients, &tx);
            if outcome == CommandOutcome::Quit {
                let _ = tx.send(json!({"type":"bye"}).to_string());
                break;
            }
        }
        clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    });
}

#[derive(PartialEq, Eq)]
enum CommandOutcome {
    Continue,
    Quit,
}

fn execute_operator_command(
    command_line: &str,
    operator_label: &str,
    runtime: &Arc<SecurityRuntime>,
    clients: &Clients,
    tx: &mpsc::Sender<String>,
) -> CommandOutcome {
    let trimmed = command_line.trim();
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();
    match cmd {
        "approve" | "deny" => {
            if rest.is_empty() {
                let _ = tx.send(
                    json!({"type":"error","message":format!("usage: {cmd} <request_id>")})
                        .to_string(),
                );
                return CommandOutcome::Continue;
            }
            let result = if cmd == "approve" {
                runtime.approve_by_operator(rest, operator_label)
            } else {
                runtime.deny_by_operator(rest, operator_label)
            };
            match result {
                Ok(()) => {
                    let action = if cmd == "approve" {
                        "approved"
                    } else {
                        "denied"
                    };
                    broadcast(
                        clients,
                        &json!({
                            "type": "decision",
                            "action": action,
                            "request_id": rest,
                            "operator": operator_label,
                        })
                        .to_string(),
                    );
                    let snapshot = runtime.operator_snapshot();
                    broadcast(clients, &status_line(&snapshot));
                }
                Err(message) => {
                    let _ = tx.send(json!({"type":"error","message":message}).to_string());
                }
            }
        }
        "freeze" => {
            let reason = if rest.is_empty() {
                "operator_freeze"
            } else {
                rest
            };
            match runtime.set_frozen(true, reason) {
                Ok(()) => {
                    broadcast(
                        clients,
                        &json!({"type":"freeze","frozen":true,"operator":operator_label})
                            .to_string(),
                    );
                    let snapshot = runtime.operator_snapshot();
                    broadcast(clients, &status_line(&snapshot));
                }
                Err(message) => {
                    let _ = tx.send(json!({"type":"error","message":message}).to_string());
                }
            }
        }
        "unfreeze" => {
            let reason = if rest.is_empty() {
                "operator_unfreeze"
            } else {
                rest
            };
            match runtime.set_frozen(false, reason) {
                Ok(()) => {
                    broadcast(
                        clients,
                        &json!({"type":"freeze","frozen":false,"operator":operator_label})
                            .to_string(),
                    );
                    let snapshot = runtime.operator_snapshot();
                    broadcast(clients, &status_line(&snapshot));
                }
                Err(message) => {
                    let _ = tx.send(json!({"type":"error","message":message}).to_string());
                }
            }
        }
        "status" => {
            let snapshot = runtime.operator_snapshot();
            let _ = tx.send(status_line(&snapshot));
            for view in &snapshot.pending {
                let _ = tx.send(
                    json!({
                        "type": "approval_card",
                        "request_id": view.request_id,
                        "tool": view.tool,
                        "card": view.card,
                    })
                    .to_string(),
                );
            }
        }
        "quit" => return CommandOutcome::Quit,
        other => {
            let _ = tx.send(
                json!({
                    "type": "error",
                    "message": format!("unknown operator command: {other}"),
                })
                .to_string(),
            );
        }
    }
    CommandOutcome::Continue
}

fn status_line(snapshot: &crate::approval::OperatorSnapshot) -> String {
    match &snapshot.frozen {
        Ok(frozen) => json!({
            "type": "status",
            "frozen": frozen,
            "freeze_error": Value::Null,
            "pending_count": snapshot.pending.len(),
        })
        .to_string(),
        Err(error) => json!({
            "type": "status",
            "frozen": Value::Null,
            "freeze_error": error,
            "pending_count": snapshot.pending.len(),
        })
        .to_string(),
    }
}

fn broadcast(clients: &Clients, line: &str) {
    let senders: Vec<mpsc::Sender<String>> = clients
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect();
    for tx in senders {
        let _ = tx.send(line.to_string());
    }
}
