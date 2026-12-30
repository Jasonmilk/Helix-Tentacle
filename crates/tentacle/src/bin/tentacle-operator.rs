//! 本机操作者终端客户端（SD-05）。
//!
//! 唯一的人类带外批准入口：必须由本机真实 TTY 启动（stdin/stdout 均为终端），
//! 通过 `<security-state-dir>/operator.sock` 连接 `tentacle` 进程内的操作者桥。
//! 模型/调用方无法通过 HTTP/gRPC/stdio/MCP 访问该 socket 协议来批准或解冻。
//!
//! 用法：
//! `tentacle-operator --security-state-dir <DIR>`
//! 交互命令：`status` / `approve <request_id>` / `deny <request_id>` /
//! `freeze [reason]` / `unfreeze [reason]` / `quit`

use clap::Parser;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tentacle_core::operator_socket_path;

#[derive(Parser, Debug)]
#[command(
    name = "tentacle-operator",
    about = "Helix-Tentacle 本机操作者终端（Critical 人类带外批准与执行停止开关）"
)]
struct Args {
    /// 与 tentacle 相同的持久安全状态目录（包含 operator.sock）
    #[arg(long = "security-state-dir", value_name = "DIR")]
    security_state_dir: String,
}

fn connect_with_retry(socket_path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let start = Instant::now();
    let mut last_err: Option<io::Error> = None;
    while start.elapsed() < timeout {
        match UnixStream::connect(socket_path) {
            Ok(stream) => return Ok(stream),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("无法连接 {}", socket_path.display()),
        )
    }))
}

fn print_line(text: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{}", text);
    let _ = out.flush();
}

fn main() {
    let args = Args::parse();

    // 硬门槛：必须真实 TTY（stdin 与 stdout 都是终端）。非 TTY 直接退出，不连接、不发送任何内容。
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        eprintln!(
            "[tentacle-operator] 拒绝启动：stdin/stdout 必须是本机真实 TTY（不允许管道/重定向/非交互执行）"
        );
        std::process::exit(2);
    }

    let dir = PathBuf::from(&args.security_state_dir);
    let socket_path = operator_socket_path(&dir);

    let stream = match connect_with_retry(&socket_path, Duration::from_secs(5)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "[tentacle-operator] 连接失败: {}（请确认 tentacle 已启动且 --security-state-dir 一致）",
                e
            );
            std::process::exit(1);
        }
    };

    let write_stream = match stream.try_clone() {
        Ok(s) => Arc::new(Mutex::new(s)),
        Err(e) => {
            eprintln!("[tentacle-operator] 复制连接失败: {}", e);
            std::process::exit(1);
        }
    };

    // 发送 hello（含 tty=true 与 pid；服务端仅接受 TTY 标记并生成本机操作者标签）。
    {
        let mut guard = write_stream.lock().unwrap();
        let hello = serde_json::json!({
            "op": "hello",
            "tty": true,
            "pid": std::process::id()
        });
        if let Err(e) = writeln!(guard, "{}", hello).and_then(|_| guard.flush()) {
            eprintln!("[tentacle-operator] 发送 hello 失败: {}", e);
            std::process::exit(1);
        }
    }

    // 读取线程：打印服务端推送的 approval_card / status / decision / freeze / error / bye。
    let mut reader_stream = stream;
    let _reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(&mut reader_stream);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    print_line("[tentacle-operator] 服务端已断开");
                    std::process::exit(0);
                }
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<serde_json::Value>(trimmed) {
                        Ok(value) => match value.get("type").and_then(|v| v.as_str()) {
                            Some("approval_card") => {
                                if let Some(card) = value.get("card").and_then(|c| c.as_str()) {
                                    print_line(&format!("\n{}", card));
                                }
                            }
                            Some("status") => {
                                let frozen = value
                                    .get("frozen")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(true);
                                let pending = value
                                    .get("pending_count")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0);
                                match value.get("freeze_error").and_then(|v| v.as_str()) {
                                    Some(err) => {
                                        print_line(&format!(
                                            "[operator] status: freeze 状态不可用（fail-closed）: {}",
                                            err
                                        ));
                                    }
                                    None => {
                                        print_line(&format!(
                                            "[operator] status: frozen={} pending={}",
                                            frozen, pending
                                        ));
                                    }
                                }
                            }
                            Some("decision") => {
                                let action =
                                    value.get("action").and_then(|v| v.as_str()).unwrap_or("?");
                                let request_id = value
                                    .get("request_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("?");
                                let error = value.get("error").and_then(|v| v.as_str());
                                match error {
                                        Some(err) => print_line(&format!(
                                            "[operator] decision failed action={} request_id={} error={}",
                                            action, request_id, err
                                        )),
                                        None => print_line(&format!(
                                            "[operator] decision action={} request_id={}",
                                            action, request_id
                                        )),
                                    }
                            }
                            Some("freeze") => {
                                let frozen = value
                                    .get("frozen")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(true);
                                let error = value.get("error").and_then(|v| v.as_str());
                                match error {
                                    Some(err) => print_line(&format!(
                                        "[operator] freeze failed error={}",
                                        err
                                    )),
                                    None => {
                                        print_line(&format!("[operator] freeze frozen={}", frozen))
                                    }
                                }
                            }
                            Some("error") => {
                                let err = value
                                    .get("message")
                                    .or_else(|| value.get("error"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("unknown error");
                                print_line(&format!("[operator] error: {}", err));
                            }
                            Some("bye") => {
                                print_line("[operator] 服务端关闭连接");
                                std::process::exit(0);
                            }
                            _ => {
                                print_line(&format!("[operator] {}", trimmed));
                            }
                        },
                        Err(_) => print_line(&format!("[operator] {}", trimmed)),
                    }
                }
                Err(e) => {
                    print_line(&format!("[tentacle-operator] 读取失败: {}", e));
                    std::process::exit(1);
                }
            }
        }
    });

    // 主线程：逐行读取操作者输入并发送命令。
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        {
            let mut guard = write_stream.lock().unwrap();
            let msg = serde_json::json!({ "op": "command", "line": trimmed });
            if writeln!(guard, "{}", msg)
                .and_then(|_| guard.flush())
                .is_err()
            {
                break;
            }
        }
        if trimmed == "quit" || trimmed == "exit" {
            break;
        }
    }
}
