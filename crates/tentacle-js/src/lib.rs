//! tentacle-js — Helix-Tentacle JS 沙箱运行时
//!
//! 白皮书 §6.3 / T06：JS 工具在固定 worker 池中运行 QuickJS 沙箱，
//! 采用协变中断机制（Cooperative Interruption）实现超时控制。
//!
//! P3-T2 升级：从"每次独立线程"升级为"固定 worker 池 + 可复用 Runtime/Context"
//! - worker 池大小默认与物理核数绑定（available_parallelism），可配置
//! - 每个 worker 线程持有 1 个 Runtime + 1 个 Context（可复用，不每次创建）
//! - 任务通过 round-robin 分配给 worker，多 worker 并行利用多核
//! - 每个 worker 串行执行任务（JS 单线程模型），任务间互不影响
//! - 协变中断：每个任务独立的 AtomicBool 取消信号，任务开始时更新中断处理器
//!
//! 核心原则：沙箱即契约，安全可验证。越权即拒绝，超时即终止。
//!
//! 安全模型：
//! - worker 池执行：固定线程数，不阻塞主线程，线程级兜底超时
//! - 协变中断：`set_interrupt_handler` + `AtomicBool`，JS 执行到下一个安全点时检查取消信号
//! - 内存限制：`set_memory_limit`，防止 JS 代码耗尽内存
//! - 危险 API 移除：rquickjs 默认不提供 require/import/文件/网络 API（需显式启用 loader feature）
//!
//! 启用方式：cargo build -p tentacle-js --features runtime
//! （rquickjs 编译时间长，默认不启用，保持 workspace 轻量）

#![cfg_attr(not(feature = "runtime"), allow(dead_code, unused_imports))]

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tentacle_core::Manifest;

#[cfg(feature = "runtime")]
use rquickjs::{Context, Runtime};

/// 默认内存限制（50MB）
const DEFAULT_MEMORY_LIMIT: usize = 50 * 1024 * 1024;

/// JS 执行结果
#[derive(Debug, Clone)]
pub struct JsOutput {
    /// JS 代码最后一个表达式的字符串表示
    pub value: String,
}

/// JS 沙箱错误
#[derive(Debug, thiserror::Error)]
pub enum JsError {
    #[error("JS 运行时创建失败: {0}")]
    Runtime(String),
    #[error("JS 上下文创建失败: {0}")]
    Context(String),
    #[error("JS 执行超时（协变中断触发）")]
    Timeout,
    #[error("JS 执行失败: {0}")]
    Execute(String),
    #[error("JS 内存超限")]
    MemoryLimit,
    #[error("JS worker 线程已停止")]
    WorkerStopped,
    #[error("资源限制触发: {0}")]
    ResourceLimit(String),
    #[error("权限拒绝: {0}")]
    PermissionDenied(String),
}

/// 任务取消原因（区分调用方超时与 manifest max_cpu_time_ms）
#[cfg(feature = "runtime")]
const CANCEL_REASON_NONE: u8 = 0;
#[cfg(feature = "runtime")]
const CANCEL_REASON_TIMEOUT: u8 = 1;
#[cfg(feature = "runtime")]
const CANCEL_REASON_CPU: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsDeadlineKind {
    Timeout,
    CpuTime,
}

/// 任务级取消信号 + 原因
#[cfg(feature = "runtime")]
struct TaskCancellation {
    cancelled: AtomicBool,
    reason: AtomicU8,
}

#[cfg(feature = "runtime")]
impl TaskCancellation {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            reason: AtomicU8::new(CANCEL_REASON_NONE),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn reason(&self) -> u8 {
        self.reason.load(Ordering::Acquire)
    }

    fn mark(&self, kind: JsDeadlineKind) {
        let code = match kind {
            JsDeadlineKind::Timeout => CANCEL_REASON_TIMEOUT,
            JsDeadlineKind::CpuTime => CANCEL_REASON_CPU,
        };
        self.reason.store(code, Ordering::Release);
        self.cancelled.store(true, Ordering::Release);
    }
}

/// 发送给 worker 的任务
#[cfg(feature = "runtime")]
struct JsTask {
    code: String,
    params_json: String,
    /// 生效的任务内存上限（min(sandbox 默认, manifest max_memory_mb)）；None 表示无限制
    memory_limit_bytes: Option<usize>,
    /// manifest 声明的 max_memory_mb（用于具名错误标记）；None 表示未声明
    max_memory_mb: Option<u32>,
    /// manifest 声明的 max_cpu_time_ms（用于具名错误标记）；None 表示未声明
    max_cpu_time_ms: Option<u32>,
    /// 生效截止时间与来源（manifest cpu 与 timeout 取更紧者）；None 表示无截止
    deadline: Option<(u64, JsDeadlineKind)>,
    result_tx: mpsc::Sender<Result<JsOutput, JsError>>,
    cancel: Arc<TaskCancellation>,
}

/// worker 线程句柄
#[cfg(feature = "runtime")]
struct WorkerHandle {
    task_tx: mpsc::Sender<JsTask>,
    _thread_handle: thread::JoinHandle<()>,
}

/// JS 沙箱运行时（worker 池版本）
///
/// 持有固定数量的 worker 线程，每个线程持有 1 个 Runtime + 1 个 Context（可复用）。
/// 任务通过 round-robin 分配给 worker，多 worker 并行利用多核。
///
/// # 示例
/// ```no_run
/// use tentacle_js::JsSandbox;
///
/// let sandbox = JsSandbox::default();
/// let manifest = tentacle_core::Manifest::default();
/// let output = sandbox.execute("1 + 2", &manifest, 5000).unwrap();
/// assert_eq!(output.value, "3");
/// ```
pub struct JsSandbox {
    #[cfg(feature = "runtime")]
    workers: Vec<WorkerHandle>,
    #[cfg(feature = "runtime")]
    next_worker: AtomicUsize,
    /// 内存限制（字节）
    memory_limit: usize,
    /// worker 池大小
    worker_count: usize,
    /// 默认资源配额（P5-T2：统一资源限制）
    default_quota: tentacle_core::ResourceQuota,
}

impl JsSandbox {
    /// 创建 JS 沙箱（默认 worker 池大小 = 物理核数）
    ///
    /// # 参数
    /// - `memory_limit`: 内存限制（字节），0 表示无限制
    pub fn new(memory_limit: usize) -> Self {
        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let mut quota = tentacle_core::ResourceQuota::default();
        quota.memory_limit_bytes = memory_limit;
        Self::with_quota(quota, worker_count)
    }

    /// 创建带自定义资源配额的 JS 沙箱（P5-T2）
    #[cfg(feature = "runtime")]
    pub fn with_quota(quota: tentacle_core::ResourceQuota, worker_count: usize) -> Self {
        {
            let worker_count = worker_count.max(1);
            let mut workers = Vec::with_capacity(worker_count);
            let mem_limit = quota.memory_limit_bytes;

            for _ in 0..worker_count {
                let (task_tx, task_rx) = mpsc::channel::<JsTask>();

                let thread_handle = thread::spawn(move || {
                    // worker 线程：创建 Runtime + Context（可复用）
                    let runtime = match Runtime::new() {
                        Ok(rt) => rt,
                        Err(_) => return, // Runtime 创建失败，worker 线程退出
                    };

                    // 初始恢复默认上限；每个任务开始前按任务约束重设，避免跨任务残留。
                    runtime.set_memory_limit(if mem_limit > 0 { mem_limit } else { usize::MAX });

                    let context = match Context::full(&runtime) {
                        Ok(ctx) => ctx,
                        Err(_) => return, // Context 创建失败，worker 线程退出
                    };

                    // 循环接收任务
                    while let Ok(task) = task_rx.recv() {
                        // 任务开始前设置内存上限：
                        // min(sandbox 默认, manifest max_memory_mb)；无声明时回到沙箱默认/默认无限制。
                        match task.memory_limit_bytes {
                            Some(bytes) if bytes > 0 => runtime.set_memory_limit(bytes),
                            _ => runtime.set_memory_limit(usize::MAX),
                        }

                        // 更新中断处理器（绑定当前任务的取消信号）
                        let cancel_handler = task.cancel.clone();
                        runtime.set_interrupt_handler(Some(Box::new(move || {
                            cancel_handler.is_cancelled()
                        })));

                        // 启动截止时间定时器线程（分段 sleep + done 标志，任务完成后快速退出）
                        // 说明：这是运行时内协变中断封顶执行时长（与 timeout 共用同一时钟），
                        // 不是 OS 级 CPU 时间记账；JS 单线程执行，超时即不可继续运行。
                        let cancel_timeout = task.cancel.clone();
                        let done = Arc::new(AtomicBool::new(false));
                        let done_timeout = done.clone();
                        let deadline = task.deadline;
                        let timer_handle = deadline.map(|(deadline_ms, kind)| {
                            thread::spawn(move || {
                                let step_ms = 10u64;
                                let mut elapsed_ms = 0u64;
                                while elapsed_ms < deadline_ms
                                    && !done_timeout.load(Ordering::Relaxed)
                                {
                                    let sleep_ms = step_ms.min(deadline_ms - elapsed_ms);
                                    thread::sleep(Duration::from_millis(sleep_ms));
                                    elapsed_ms += sleep_ms;
                                }
                                if !done_timeout.load(Ordering::Relaxed) {
                                    cancel_timeout.mark(kind);
                                }
                            })
                        });

                        // 执行 JS 代码（在闭包内直接通过 result_tx 发送结果）
                        let cancel = task.cancel.clone();
                        let result_tx = task.result_tx.clone();
                        let max_memory_mb = task.max_memory_mb;
                        let max_cpu_time_ms = task.max_cpu_time_ms;
                        context.with(|ctx| {
                            let describe_js_error = |ctx: &rquickjs::Ctx<'_>, err: rquickjs::Error| {
                                if matches!(err, rquickjs::Error::Exception) {
                                    let caught = ctx.catch();
                                    if let Some(s) = caught.as_string() {
                                        if let Ok(msg) = s.to_string() {
                                            return format!("{err}: {msg}");
                                        }
                                    }
                                    if let Some(obj) = caught.as_object() {
                                        if let Ok(msg) = obj.get::<_, String>("message") {
                                            return format!("{err}: {msg}");
                                        }
                                    }
                                }
                                err.to_string()
                            };
                            let eval_result = match ctx.json_parse(task.params_json.as_str()) {
                                Ok(params) => match ctx.globals().set("__tentacle_params__", params) {
                                    Ok(()) => ctx.eval::<rquickjs::Value, _>(task.code.as_str()).map_err(|e| describe_js_error(&ctx, e)),
                                    Err(e) => Err(describe_js_error(&ctx, e)),
                                },
                                Err(e) => Err(describe_js_error(&ctx, e)),
                            };
                            match eval_result {
                                Ok(value) => {
                                    let string = if let Some(s) = value.as_string() {
                                        s.to_string().unwrap_or_default()
                                    } else if let Some(b) = value.as_bool() {
                                        b.to_string()
                                    } else if let Some(i) = value.as_int() {
                                        i.to_string()
                                    } else if let Some(f) = value.as_float() {
                                        if f.fract() == 0.0 && f.abs() < 1e15 {
                                            format!("{}", f as i64)
                                        } else {
                                            f.to_string()
                                        }
                                    } else if value.is_null() {
                                        "null".to_string()
                                    } else if value.is_undefined() {
                                        "undefined".to_string()
                                    } else {
                                        "[object Object]".to_string()
                                    };
                                    let _ = result_tx.send(Ok(JsOutput { value: string }));
                                }
                                Err(err_msg) => {
                                    if cancel.is_cancelled() {
                                        match cancel.reason() {
                                            CANCEL_REASON_CPU => match max_cpu_time_ms {
                                                Some(limit_ms) => {
                                                    let _ = result_tx.send(Err(JsError::ResourceLimit(
                                                        format!("resource_limit_exceeded[resource=cpu_time limit_ms={limit_ms}]"),
                                                    )));
                                                }
                                                None => {
                                                    let _ = result_tx.send(Err(JsError::Timeout));
                                                }
                                            },
                                            _ => {
                                                let _ = result_tx.send(Err(JsError::Timeout));
                                            }
                                        }
                                    } else if err_msg.contains("memory")
                                        || err_msg.contains("Memory")
                                        || err_msg.contains("out of memory")
                                    {
                                        match max_memory_mb {
                                            Some(mb) => {
                                                let _ = result_tx.send(Err(JsError::ResourceLimit(
                                                    format!("resource_limit_exceeded[resource=memory limit_mb={mb}]"),
                                                )));
                                            }
                                            None => {
                                                let _ = result_tx.send(Err(JsError::MemoryLimit));
                                            }
                                        }
                                    } else {
                                        let _ = result_tx.send(Err(JsError::Execute(err_msg)));
                                    }
                                }
                            }
                        });

                        // JS 执行完毕，设置 done 标志（让截止定时器线程快速退出）
                        done.store(true, Ordering::Relaxed);

                        // 等待截止定时器结束（最多约 10ms，避免线程泄漏）
                        if let Some(handle) = timer_handle {
                            let _ = handle.join();
                        }
                    }
    
                    // task_rx 断开（JsSandbox 被 drop），worker 线程退出
                });

                workers.push(WorkerHandle {
                    task_tx,
                    _thread_handle: thread_handle,
                });
            }

            Self {
                workers,
                next_worker: AtomicUsize::new(0),
                memory_limit: quota.memory_limit_bytes,
                worker_count,
                default_quota: quota,
            }
        }
    }

    /// 创建 JS 沙箱（指定 worker 池大小）
    ///
    /// # 参数
    /// - `memory_limit`: 内存限制（字节），0 表示无限制
    /// - `worker_count`: worker 池大小（线程数），至少 1
    #[cfg(feature = "runtime")]
    pub fn with_workers(memory_limit: usize, worker_count: usize) -> Self {
        let mut quota = tentacle_core::ResourceQuota::default();
        quota.memory_limit_bytes = memory_limit;
        Self::with_quota(quota, worker_count)
    }

    /// 创建 JS 沙箱（指定 worker 池大小，无 runtime feature 时的占位实现）
    #[cfg(not(feature = "runtime"))]
    pub fn with_workers(memory_limit: usize, worker_count: usize) -> Self {
        let mut quota = tentacle_core::ResourceQuota::default();
        quota.memory_limit_bytes = memory_limit;
        Self {
            memory_limit,
            worker_count: worker_count.max(1),
            default_quota: quota,
        }
    }

    /// 创建带自定义资源配额的 JS 沙箱（无 runtime feature 时的占位实现，P5-T2）
    #[cfg(not(feature = "runtime"))]
    pub fn with_quota(quota: tentacle_core::ResourceQuota, worker_count: usize) -> Self {
        Self {
            memory_limit: quota.memory_limit_bytes,
            worker_count: worker_count.max(1),
            default_quota: quota,
        }
    }

    /// 执行 JS 代码（round-robin 分配给 worker）
    ///
    /// # 参数
    /// - `js_code`: JS 源代码
    /// - `_manifest`: 工具说明书（预留权限配置）
    /// - `timeout_ms`: 超时时间（毫秒），协变中断 + 线程兜底双重保障
    ///
    /// # 流程
    /// 1. round-robin 选择一个 worker
    /// 2. 创建任务（含取消信号和结果通道）
    /// 3. 发送任务给 worker
    /// 4. 等待结果（兜底超时 = timeout_ms + 1s，防止 worker 卡死）
    ///
    /// # 错误
    /// - `Timeout`: 协变中断触发
    /// - `MemoryLimit`: JS 代码耗尽内存
    /// - `Execute`: JS 语法错误或运行时错误
    /// - `WorkerStopped`: worker 线程已停止（发送失败）
    pub fn execute(
        &self,
        js_code: &str,
        _manifest: &Manifest,
        timeout_ms: u64,
    ) -> Result<JsOutput, JsError> {
        // 使用默认配额，超时时间由参数覆盖
        let mut quota = self.default_quota.clone();
        if timeout_ms > 0 {
            quota.timeout_ms = timeout_ms;
        }
        self.execute_with_quota(js_code, _manifest, &quota)
    }

    /// 执行 JS 代码并把请求参数注入沙箱全局 `__tentacle_params__`。
    ///
    /// 统一 runtime/loader 的沙箱 JS 插件通过这个入口接收 `ExecutionRequest.params`；
    /// 仍运行在同一个 QuickJS 沙箱（无 require/process/文件/网络 API）。
    pub fn execute_with_params(
        &self,
        js_code: &str,
        manifest: &Manifest,
        timeout_ms: u64,
        params: &serde_json::Value,
    ) -> Result<JsOutput, JsError> {
        let mut quota = self.default_quota.clone();
        if timeout_ms > 0 {
            quota.timeout_ms = timeout_ms;
        }
        let params_json = serde_json::to_string(params).unwrap_or_else(|_| "{}".to_string());
        self.execute_with_quota_params(js_code, manifest, &quota, &params_json)
    }

    /// 执行 JS 代码（带自定义资源配额，P5-T2）
    pub fn execute_with_quota(
        &self,
        js_code: &str,
        manifest: &Manifest,
        quota: &tentacle_core::ResourceQuota,
    ) -> Result<JsOutput, JsError> {
        self.execute_with_quota_params(js_code, manifest, quota, "{}")
    }

    fn execute_with_quota_params(
        &self,
        js_code: &str,
        manifest: &Manifest,
        quota: &tentacle_core::ResourceQuota,
        params_json: &str,
    ) -> Result<JsOutput, JsError> {
        if let Err(e) = tentacle_core::permission::PermissionGate::authorize_runtime_capabilities(
            manifest,
            tentacle_core::permission::UnifiedRuntimeKind::JsSandbox,
        ) {
            return Err(JsError::PermissionDenied(e.to_string()));
        }

        #[cfg(feature = "runtime")]
        {
            use tentacle_core::{AtomicResourceLimiter, ResourceLimiter};

            // 启动资源限制器
            let limiter = AtomicResourceLimiter::new(quota.clone());
            limiter.start();

            // round-robin 选择 worker
            let worker_idx = self.next_worker.fetch_add(1, Ordering::Relaxed) % self.workers.len();
            let worker = &self.workers[worker_idx];

            // manifest 资源声明已由 PermissionGate 校验；这里计算任务级生效上限。
            let max_memory_mb = manifest.permissions.max_memory_mb;
            let manifest_memory_bytes = max_memory_mb
                .map(|mb| (mb as usize).saturating_mul(1024 * 1024));
            let sandbox_default_limit = if self.memory_limit > 0 {
                Some(self.memory_limit)
            } else {
                None
            };
            let memory_limit_bytes = match (sandbox_default_limit, manifest_memory_bytes) {
                (Some(default_limit), Some(manifest_limit)) => {
                    Some(default_limit.min(manifest_limit))
                }
                (Some(default_limit), None) => Some(default_limit),
                (None, Some(manifest_limit)) => Some(manifest_limit),
                (None, None) => None,
            };

            let timeout_limit = if quota.timeout_ms > 0 {
                Some(quota.timeout_ms)
            } else {
                None
            };
            let cpu_limit = manifest.permissions.max_cpu_time_ms.map(u64::from);
            let deadline = match (timeout_limit, cpu_limit) {
                (Some(timeout), Some(cpu)) if cpu < timeout => {
                    Some((cpu, JsDeadlineKind::CpuTime))
                }
                (Some(timeout), Some(_)) => Some((timeout, JsDeadlineKind::Timeout)),
                (Some(timeout), None) => Some((timeout, JsDeadlineKind::Timeout)),
                (None, Some(cpu)) => Some((cpu, JsDeadlineKind::CpuTime)),
                (None, None) => None,
            };

            // 创建任务
            let (result_tx, result_rx) = mpsc::channel::<Result<JsOutput, JsError>>();
            let cancel = Arc::new(TaskCancellation::new());
            let task = JsTask {
                code: js_code.to_string(),
                params_json: params_json.to_string(),
                memory_limit_bytes,
                max_memory_mb,
                max_cpu_time_ms: manifest.permissions.max_cpu_time_ms,
                deadline,
                result_tx,
                cancel: cancel.clone(),
            };

            // 发送任务给 worker
            worker.task_tx.send(task).map_err(|_| JsError::WorkerStopped)?;

            // 等待结果：有截止时间时兜底 = 截止 + 1s；无截止时间时阻塞等待 worker 返回。
            let deadline_error = |kind: JsDeadlineKind| -> JsError {
                match kind {
                    JsDeadlineKind::CpuTime => match manifest.permissions.max_cpu_time_ms {
                        Some(limit_ms) => JsError::ResourceLimit(format!(
                            "resource_limit_exceeded[resource=cpu_time limit_ms={limit_ms}]"
                        )),
                        None => JsError::Timeout,
                    },
                    JsDeadlineKind::Timeout => JsError::Timeout,
                }
            };
            let result = match deadline {
                Some((deadline_ms, kind)) => {
                    let fallback = deadline_ms.saturating_add(1000).max(1);
                    match result_rx.recv_timeout(Duration::from_millis(fallback)) {
                        Ok(result) => result,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            // 兜底超时：设置取消信号并按截止来源返回具名错误
                            cancel.mark(kind);
                            Err(deadline_error(kind))
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            return Err(JsError::WorkerStopped);
                        }
                    }
                }
                None => match result_rx.recv() {
                    Ok(result) => result,
                    Err(_) => return Err(JsError::WorkerStopped),
                },
            };

            // 检查输出大小限制（P5-T2）
            if let Ok(ref output) = result {
                let output_len = output.value.len();
                limiter.record_output(output_len);
                if let Err(e) = limiter.check_output(output_len) {
                    return Err(JsError::ResourceLimit(e.to_string()));
                }
            }

            // 停止资源限制器
            let _usage = limiter.stop();

            result
        }

        #[cfg(not(feature = "runtime"))]
        {
            let _ = (js_code, _manifest, quota, params_json);
            Err(JsError::Runtime(
                "runtime feature 未启用，请使用 --features runtime 编译".to_string(),
            ))
        }
    }

    /// 获取 worker 池大小
    pub fn worker_count(&self) -> usize {
        self.worker_count
    }

    /// 获取内存限制（字节）
    pub fn memory_limit(&self) -> usize {
        self.memory_limit
    }
}

impl Default for JsSandbox {
    fn default() -> Self {
        Self::new(DEFAULT_MEMORY_LIMIT)
    }
}

// ===== 测试（仅 runtime feature 启用时编译）=====

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use super::*;

    #[test]
    fn test_js_simple_execution() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        let output = sandbox.execute("1 + 2", &manifest, 5000).unwrap();
        assert_eq!(output.value, "3");
    }

    #[test]
    fn test_js_execute_with_params() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        let output = sandbox
            .execute_with_params(
                "globalThis.__tentacle_params__.x + globalThis.__tentacle_params__.y",
                &manifest,
                5000,
                &serde_json::json!({"x": 2, "y": 3}),
            )
            .unwrap();
        assert_eq!(output.value, "5");
    }

    #[test]
    fn test_js_string_result() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        let output = sandbox.execute("'hello' + ' ' + 'world'", &manifest, 5000).unwrap();
        assert_eq!(output.value, "hello world");
    }

    #[test]
    fn test_js_object_result() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        let output = sandbox.execute("({a: 1})", &manifest, 5000).unwrap();
        assert_eq!(output.value, "[object Object]");
    }

    #[test]
    fn test_js_timeout_infinite_loop() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        // 100ms 超时，无限循环应被协变中断终止
        let result = sandbox.execute("while(true) {}", &manifest, 100);
        match result {
            Err(JsError::Timeout) => {}
            other => panic!("expected Timeout, got {:?}", other),
        }
    }

    #[test]
    fn test_js_syntax_error() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        let result = sandbox.execute("function {", &manifest, 5000);
        match result {
            Err(JsError::Execute(_)) => {}
            other => panic!("expected Execute error, got {:?}", other),
        }
    }

    #[test]
    fn test_js_no_require_api() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        // require 未定义，调用应报错
        let result = sandbox.execute("require('fs')", &manifest, 5000);
        match result {
            Err(JsError::Execute(_)) => {}
            other => panic!("expected Execute error (require not defined), got {:?}", other),
        }
    }

    #[test]
    fn test_js_no_file_api() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        // readFile 未定义，typeof 返回 "undefined"（不报错）
        let output = sandbox.execute("typeof readFile", &manifest, 5000).unwrap();
        assert_eq!(output.value, "undefined");
    }

    #[test]
    fn test_js_memory_limit() {
        // 1MB 内存限制，大数组分配应触发 MemoryLimit 或 Execute
        let sandbox = JsSandbox::new(1 * 1024 * 1024);
        let manifest = Manifest::default();
        let result = sandbox.execute(
            "let a = []; for(let i=0; i<1000000; i++) a.push(new Array(1000).fill('x')); a.length",
            &manifest,
            5000,
        );
        match result {
            Err(JsError::MemoryLimit) | Err(JsError::Execute(_)) => {}
            other => panic!("expected MemoryLimit or Execute error, got {:?}", other),
        }
    }

    #[test]
    fn test_js_sandbox_reusable() {
        // 同一个 JsSandbox 实例可执行多次（worker 池可复用）
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();

        let output1 = sandbox.execute("1 + 1", &manifest, 5000).unwrap();
        assert_eq!(output1.value, "2");

        let output2 = sandbox.execute("2 + 2", &manifest, 5000).unwrap();
        assert_eq!(output2.value, "4");

        let output3 = sandbox.execute("3 + 3", &manifest, 5000).unwrap();
        assert_eq!(output3.value, "6");
    }

    #[test]
    fn test_js_worker_pool_size() {
        // worker 池大小应 >= 1
        let sandbox = JsSandbox::default();
        assert!(sandbox.worker_count() >= 1);
        assert_eq!(sandbox.memory_limit(), DEFAULT_MEMORY_LIMIT);
    }

    #[test]
    fn test_js_custom_worker_count() {
        // 指定 worker 池大小
        let sandbox = JsSandbox::with_workers(DEFAULT_MEMORY_LIMIT, 4);
        assert_eq!(sandbox.worker_count(), 4);
    }

    #[test]
    fn test_js_concurrent_execution() {
        // 多任务并发执行（worker 池并行处理）
        let sandbox = Arc::new(JsSandbox::with_workers(DEFAULT_MEMORY_LIMIT, 4));
        let manifest = Arc::new(Manifest::default());
        let mut handles = Vec::new();

        for i in 0..10 {
            let sandbox = sandbox.clone();
            let manifest = manifest.clone();
            handles.push(thread::spawn(move || {
                let code = format!("{} * {}", i, i);
                let output = sandbox.execute(&code, &manifest, 5000).unwrap();
                let expected = (i * i).to_string();
                assert_eq!(output.value, expected);
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn test_js_manifest_memory_limit_enforced_named_and_reusable() {
        let sandbox = JsSandbox::with_workers(50 * 1024 * 1024, 1);
        let mut manifest = Manifest::default();
        manifest.permissions.max_memory_mb = Some(1);
        let code = "let a = []; for (let i = 0; i < 100000; i++) a.push(new Array(100).fill('x')); a.length";
        let err = sandbox.execute(code, &manifest, 5000).unwrap_err();
        match &err {
            JsError::ResourceLimit(msg) => {
                assert!(
                    msg.contains("resource_limit_exceeded[resource=memory limit_mb=1]"),
                    "{msg}"
                );
            }
            other => panic!("expected memory ResourceLimit, got {other:?}"),
        }

        // 同一 worker 复用：无 manifest 限制时回到沙箱默认上限（50MB），可分配超过 1MB 的数组
        let out = sandbox
            .execute(
                "let b = new Array(500000).fill(1); b.length",
                &Manifest::default(),
                5000,
            )
            .unwrap();
        assert_eq!(out.value, "500000");
    }

    #[test]
    fn test_js_cpu_time_manifest_dominates_timeout_named_and_reusable() {
        let sandbox = JsSandbox::with_workers(50 * 1024 * 1024, 1);
        let mut manifest = Manifest::default();
        manifest.permissions.max_cpu_time_ms = Some(80);
        let err = sandbox.execute("while(true) {}", &manifest, 5000).unwrap_err();
        match &err {
            JsError::ResourceLimit(msg) => {
                assert!(
                    msg.contains("resource_limit_exceeded[resource=cpu_time limit_ms=80]"),
                    "{msg}"
                );
            }
            other => panic!("expected cpu_time ResourceLimit, got {other:?}"),
        }

        // 超时后同一 worker 可复用
        let out = sandbox
            .execute("1 + 2", &Manifest::default(), 5000)
            .unwrap();
        assert_eq!(out.value, "3");

        // 调用方 timeout 更紧时保持 Timeout 语义
        let mut manifest = Manifest::default();
        manifest.permissions.max_cpu_time_ms = Some(5000);
        let err = sandbox
            .execute("while(true) {}", &manifest, 80)
            .unwrap_err();
        assert!(matches!(err, JsError::Timeout), "{err:?}");
        let out = sandbox
            .execute("2 + 3", &Manifest::default(), 5000)
            .unwrap();
        assert_eq!(out.value, "5");
    }

    #[test]
    fn test_js_boolean_result() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        let output = sandbox.execute("true", &manifest, 5000).unwrap();
        assert_eq!(output.value, "true");
    }

    #[test]
    fn test_js_null_result() {
        let sandbox = JsSandbox::default();
        let manifest = Manifest::default();
        let output = sandbox.execute("null", &manifest, 5000).unwrap();
        assert_eq!(output.value, "null");
    }
}
