//! tentacle-wasm — Helix-Tentacle WASM 沙箱运行时
//!
//! 白皮书 §6.3 / T05：WASM 工具在 wasmtime 沙箱中运行，
//! 通过 epoch_deadline 机制实现超时强制终止。
//!
//! P3-T1 阶段：WASI 细化——stdout 捕获到内存，文件系统权限按 Manifest 配置。
//! - stdout：自定义 CaptureStdout（Arc<Mutex<Vec<u8>>>），执行后提取内容
//! - 文件系统：preopened_dir 按 manifest.permissions.filesystem 配置
//! - 最小权限：未声明的目录无法访问，越权即拒绝
//!
//! 核心原则：沙箱即契约，安全可验证。越权即拒绝，超时即终止。
//!
//! 启用方式：cargo build -p tentacle-wasm --features runtime
//! （wasmtime 编译时间长，默认不启用，保持 workspace 轻量）

#![cfg_attr(not(feature = "runtime"), allow(dead_code, unused_imports))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tentacle_core::Manifest;

#[cfg(feature = "runtime")]
use wasmtime::{
    Engine, Linker, Module, ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder, TypedFunc,
};
#[cfg(feature = "runtime")]
use wasmtime_wasi::preview1::WasiP1Ctx;
#[cfg(feature = "runtime")]
use std::path::{Component, Path, PathBuf};

#[cfg(feature = "runtime")]
use wasmtime_wasi::{DirPerms, FilePerms, WasiCtxBuilder};
#[cfg(feature = "runtime")]
use wasmtime_wasi::pipe::{MemoryInputPipe, MemoryOutputPipe};
#[cfg(feature = "runtime")]
use wasmtime_wasi::preview1::add_to_linker_sync;

/// Epoch 递增间隔（毫秒）
///
/// wasmtime 的 epoch 中断需要外部定期递增 epoch。
/// 每 10ms 递增一次，超时时间 = epoch_ticks * 10ms。
const EPOCH_INTERVAL_MS: u64 = 10;

/// WASM 执行结果
#[derive(Debug, Clone)]
pub struct WasmOutput {
    /// 退出码（WASM 模块 `call` 函数返回值）
    pub exit_code: i32,
    /// 标准输出（WASI fd_write 捕获到内存）
    pub stdout: String,
}

/// WASM 沙箱错误
#[derive(Debug, thiserror::Error)]
pub enum WasmError {
    #[error("WASM 编译失败: {0}")]
    Compile(String),
    #[error("WASM 实例化失败: {0}")]
    Instantiate(String),
    #[error("WASM 执行超时（epoch_deadline 触发）")]
    Timeout,
    #[error("WASM 执行失败: {0}")]
    Execute(String),
    #[error("WASM 模块缺少 `call` 导出函数")]
    MissingEntry,
    #[error("WASI 预打开目录失败: {0}")]
    PreopenDir(String),
    #[error("资源限制触发: {0}")]
    ResourceLimit(String),
    #[error("权限拒绝: {0}")]
    PermissionDenied(String),
}

/// 解析 Manifest filesystem 权限配置
///
/// 支持格式：
/// - "/tmp" → 只读（DirPerms::READ | FilePerms::READ）
/// - "read:/tmp" → 只读
/// - "write:/tmp" → 读写（DirPerms::READ|MUTATE | FilePerms::READ|WRITE）
/// - "rw:/tmp" → 读写
#[cfg(feature = "runtime")]
fn parse_filesystem_perm(entry: &str) -> (String, DirPerms, FilePerms) {
    let (path, dir_perms, file_perms) = if let Some(rest) = entry.strip_prefix("write:") {
        (
            rest.to_string(),
            DirPerms::READ | DirPerms::MUTATE,
            FilePerms::READ | FilePerms::WRITE,
        )
    } else if let Some(rest) = entry.strip_prefix("rw:") {
        (
            rest.to_string(),
            DirPerms::READ | DirPerms::MUTATE,
            FilePerms::READ | FilePerms::WRITE,
        )
    } else if let Some(rest) = entry.strip_prefix("read:") {
        (rest.to_string(), DirPerms::READ, FilePerms::READ)
    } else {
        // 默认只读
        (entry.to_string(), DirPerms::READ, FilePerms::READ)
    };

    (path, dir_perms, file_perms)
}

/// 带可观测记忆上限触发的 StoreLimits 包装器
///
/// StoreLimits 拒绝 grow 时返回的 wasmtime 错误在调用侧只暴露背栈文本，
/// 因此用共享标志记录「本次执行确实触发 memory_limit_bytes」这一物理事实，
/// 用于把 trap 稳定映射为 resource_limit_exceeded[resource=memory]。
#[cfg(feature = "runtime")]
struct ManifestResourceLimiter {
    limits: StoreLimits,
    memory_limit_bytes: Option<usize>,
    memory_exceeded: Arc<AtomicBool>,
}

#[cfg(feature = "runtime")]
impl ResourceLimiter for ManifestResourceLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if let Some(limit) = self.memory_limit_bytes {
            if desired > limit {
                self.memory_exceeded.store(true, Ordering::SeqCst);
            }
        }
        self.limits.memory_growing(current, desired, maximum)
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.limits.memory_grow_failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.limits.table_growing(current, desired, maximum)
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.limits.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.limits.instances()
    }

    fn tables(&self) -> usize {
        self.limits.tables()
    }

    fn memories(&self) -> usize {
        self.limits.memories()
    }
}

/// Store 数据：WASI 上下文 + 可观测资源限制器
#[cfg(feature = "runtime")]
struct WasmStoreState {
    wasi: WasiP1Ctx,
    limiter: ManifestResourceLimiter,
}

/// 规范化并校验单个 preopen：
/// - 绝对路径、无 `..`、无控制字符（PermissionGate 已先校验，这里纵深防御）；
/// - 拒绝悬空/不存在路径、非目录、preopen 根自身为 symlink；
/// - 以 `canonicalize` 后的宿主真实路径打开，避免依赖 cwd 或符号链接指向；
/// - guest 路径使用稳定规范化后的词法绝对路径（去尾斜杠）。
#[cfg(feature = "runtime")]
fn prepare_preopen(entry: &str) -> Result<(PathBuf, String, DirPerms, FilePerms), String> {
    let (path, dir_perms, file_perms) = parse_filesystem_perm(entry);
    if path.chars().any(|c| c.is_control()) {
        return Err(format!("{path}: preopen path contains control characters"));
    }
    let path_buf = PathBuf::from(&path);
    if !path_buf.is_absolute() {
        return Err(format!("{path}: preopen path must be absolute"));
    }
    if path_buf
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(format!("{path}: preopen path must not contain '..'"));
    }
    let link_meta = std::fs::symlink_metadata(&path_buf)
        .map_err(|e| format!("{path}: preopen path unavailable: {e}"))?;
    if link_meta.file_type().is_symlink() {
        return Err(format!(
            "{path}: refusing symlink preopen root（请显式声明规范绝对路径）"
        ));
    }
    let canonical = std::fs::canonicalize(&path_buf)
        .map_err(|e| format!("{path}: canonicalize preopen failed: {e}"))?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| format!("{path}: preopen metadata failed: {e}"))?;
    if !meta.is_dir() {
        return Err(format!("{path}: preopen path is not a directory"));
    }
    let trimmed = path.trim_end_matches('/');
    let guest_path = if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    };
    if !Path::new(&guest_path).is_absolute() {
        return Err(format!("{path}: guest preopen path is not absolute"));
    }
    Ok((canonical, guest_path, dir_perms, file_perms))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeadlineKind {
    None,
    Timeout,
    CpuTime,
}

#[cfg(feature = "runtime")]
fn memory_limit_error(max_memory_mb: u32) -> WasmError {
    WasmError::ResourceLimit(format!(
        "resource_limit_exceeded[resource=memory limit_mb={max_memory_mb}]"
    ))
}

#[cfg(feature = "runtime")]
fn cpu_limit_error(max_cpu_time_ms: u32) -> WasmError {
    WasmError::ResourceLimit(format!(
        "resource_limit_exceeded[resource=cpu_time limit_ms={max_cpu_time_ms}]"
    ))
}

#[cfg(feature = "runtime")]
fn is_memory_limiter_error(err: &wasmtime::Error) -> bool {
    let msg = err.to_string();
    msg.contains("forcing trap when growing memory")
        || msg.contains("forcing a memory growth failure")
}

/// WASM 沙箱运行时
///
/// 持有 wasmtime Engine 和 epoch 递增线程。
/// 可复用：一个 WasmSandbox 实例可执行多个 WASM 模块。
///
/// # 安全模型（P3-T1：WASI 细化）
/// - stdout 捕获到内存（自定义 CaptureStdout），不泄露到宿主终端
/// - 文件系统：preopened_dir 按 manifest.permissions.filesystem 配置
/// - 未声明的目录无法访问，越权即拒绝
/// - epoch_deadline：超时强制终止，防止无限循环
/// - 内存隔离：每个 Store 独立内存，模块间互不影响
///
/// # 示例
/// ```no_run
/// use tentacle_wasm::WasmSandbox;
///
/// let sandbox = WasmSandbox::new().unwrap();
/// let wasm_bytes = b"\0asm\x01\0\0\0"; // 替换为实际 WASM 字节
/// let manifest = tentacle_core::Manifest::default();
/// let output = sandbox.execute(wasm_bytes, &manifest, 5000).unwrap();
/// assert_eq!(output.exit_code, 42);
/// println!("stdout: {}", output.stdout);
/// ```
pub struct WasmSandbox {
    #[cfg(feature = "runtime")]
    engine: Engine,
    /// epoch 递增线程句柄
    epoch_handle: Option<JoinHandle<()>>,
    /// 停止 epoch 线程的标志
    stop_flag: Arc<AtomicBool>,
    /// 默认资源配额（P5-T2：统一资源限制）
    default_quota: tentacle_core::ResourceQuota,
}

impl WasmSandbox {
    /// 创建 WASM 沙箱运行时
    ///
    /// 启动后台 epoch 递增线程（每 10ms 递增一次），
    /// 用于 epoch_deadline 超时机制。
    pub fn new() -> Result<Self, WasmError> {
        Self::with_quota(tentacle_core::ResourceQuota::default())
    }

    /// 创建带自定义资源配额的 WASM 沙箱（P5-T2）
    pub fn with_quota(quota: tentacle_core::ResourceQuota) -> Result<Self, WasmError> {
        #[cfg(feature = "runtime")]
        {
            let mut config = wasmtime::Config::new();
            config.epoch_interruption(true);
            // 启用 WASI 支持（P3-T1：WASI 细化）
            let engine = Engine::new(&config).map_err(|e| WasmError::Compile(e.to_string()))?;

            // 启动 epoch 递增线程
            let stop_flag = Arc::new(AtomicBool::new(false));
            let engine_clone = engine.clone();
            let stop_clone = stop_flag.clone();
            let epoch_handle = thread::spawn(move || {
                while !stop_clone.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(EPOCH_INTERVAL_MS));
                    engine_clone.increment_epoch();
                }
            });

            Ok(Self {
                engine,
                epoch_handle: Some(epoch_handle),
                stop_flag,
                default_quota: quota,
            })
        }

        #[cfg(not(feature = "runtime"))]
        {
            Ok(Self {
                epoch_handle: None,
                stop_flag: Arc::new(AtomicBool::new(false)),
                default_quota: quota,
            })
        }
    }

    /// 执行 WASM 模块
    ///
    /// # 参数
    /// - `wasm_bytes`: WASM 二进制或 WAT 文本（wasmtime 自动检测）
    /// - `manifest`: 工具说明书（permissions.filesystem 控制文件系统访问）
    /// - `timeout_ms`: 超时时间（毫秒），epoch_deadline 强制终止
    ///
    /// # 流程
    /// 1. 编译 WASM 模块
    /// 2. 构建 WASI 上下文（stdout 捕获 + 文件系统权限）
    /// 3. 创建 Store（data = WasiP1Ctx，独立内存空间）
    /// 4. 设置 epoch_deadline（超时强制终止）
    /// 5. 实例化模块（链接 WASI 函数）
    /// 6. 获取 `call` 导出函数并执行
    /// 7. 提取 stdout 内容
    ///
    /// # 错误
    /// - `Timeout`: epoch_deadline 触发，执行被强制终止
    /// - `MissingEntry`: 模块缺少 `call` 导出函数
    /// - `PreopenDir`: 预打开目录失败（路径不存在或权限不足）
    /// - `Compile`/`Instantiate`/`Execute`: WASM 编译/实例化/执行失败
    pub fn execute(
        &self,
        wasm_bytes: &[u8],
        manifest: &Manifest,
        timeout_ms: u64,
    ) -> Result<WasmOutput, WasmError> {
        // 使用默认配额，超时时间由参数覆盖
        let mut quota = self.default_quota.clone();
        if timeout_ms > 0 {
            quota.timeout_ms = timeout_ms;
        }
        self.execute_with_quota(wasm_bytes, manifest, &quota)
    }

    /// 执行 WASM 模块（带自定义资源配额，P5-T2）
    pub fn execute_with_quota(
        &self,
        wasm_bytes: &[u8],
        manifest: &Manifest,
        quota: &tentacle_core::ResourceQuota,
    ) -> Result<WasmOutput, WasmError> {
        if let Err(e) = tentacle_core::permission::PermissionGate::authorize_runtime_capabilities(
            manifest,
            tentacle_core::permission::UnifiedRuntimeKind::Wasm,
        ) {
            return Err(WasmError::PermissionDenied(e.to_string()));
        }

        #[cfg(feature = "runtime")]
        {
            use tentacle_core::{AtomicResourceLimiter, ResourceLimiter};

            // 启动资源限制器
            let limiter = AtomicResourceLimiter::new(quota.clone());
            limiter.start();

            // 1. 编译模块（支持 WAT 文本自动检测）
            let module = Module::new(&self.engine, wasm_bytes)
                .map_err(|e| WasmError::Compile(e.to_string()))?;

            // 2. 构建 WASI 上下文
            // stdout：MemoryOutputPipe（可 clone，执行后通过 contents() 获取）
            let stdout_pipe = MemoryOutputPipe::new(4096);
            let stdout_handle = stdout_pipe.clone(); // 保存引用，执行后提取内容
            let mut wasi_builder = WasiCtxBuilder::new();
            wasi_builder.stdout(stdout_pipe);
            // stdin：空（WASM 工具不需要交互输入）
            wasi_builder.stdin(MemoryInputPipe::new(bytes::Bytes::new()));
            // stderr：也用 MemoryOutputPipe（暂不单独提取）
            wasi_builder.stderr(MemoryOutputPipe::new(4096));

            // 3. 配置文件系统权限（按 manifest.permissions.filesystem）
            //    Security-2：显式 preopen，规范化宿主路径，拒绝不存在/非目录/symlink 根/悬空路径。
            for entry in &manifest.permissions.filesystem {
                let (host_path, guest_path, dir_perms, file_perms) = prepare_preopen(entry)
                    .map_err(|reason| WasmError::PreopenDir(reason))?;
                wasi_builder
                    .preopened_dir(&host_path, &guest_path, dir_perms, file_perms)
                    .map_err(|e| {
                        WasmError::PreopenDir(format!("{}: {}", host_path.display(), e))
                    })?;
            }

            let wasi = wasi_builder.build_p1();

            // 4. 创建 Store（data = WasmStoreState，含 WASI + StoreLimits，独立内存空间）
            let max_memory_mb = manifest.permissions.max_memory_mb;
            let memory_limit_bytes = max_memory_mb
                .map(|mb| (mb as usize).saturating_mul(1024 * 1024));
            let limits = match memory_limit_bytes {
                Some(bytes) => StoreLimitsBuilder::new()
                    .memory_size(bytes)
                    // 限制线性内存个数为 1，使单 Store 的线性内存总上限可由 memory_size 封闭；
                    // 超限在 instantiate/grow 阶段触发 trap，由下方错误分类映射为具名资源超限。
                    .memories(1)
                    .trap_on_grow_failure(true)
                    .build(),
                None => StoreLimitsBuilder::new().build(),
            };
            let memory_exceeded = Arc::new(AtomicBool::new(false));
            let mut store = Store::new(
                &self.engine,
                WasmStoreState {
                    wasi,
                    limiter: ManifestResourceLimiter {
                        limits,
                        memory_limit_bytes,
                        memory_exceeded: memory_exceeded.clone(),
                    },
                },
            );
            store.limiter(|state| &mut state.limiter);

            // 5. 设置 epoch_deadline（每 10ms 一个 epoch）
            //    Security-2：manifest max_cpu_time_ms 与 timeout_ms 取更紧者，
            //    并记录到期来源，用于区分 resource_limit_exceeded[cpu_time] 与 Timeout。
            let timeout_limit = if quota.timeout_ms > 0 {
                Some(quota.timeout_ms)
            } else {
                None
            };
            let cpu_limit = manifest.permissions.max_cpu_time_ms.map(u64::from);
            let (deadline_kind, effective_ms) = match (timeout_limit, cpu_limit) {
                (Some(timeout), Some(cpu)) if cpu < timeout => {
                    (DeadlineKind::CpuTime, cpu)
                }
                (Some(timeout), Some(_)) => (DeadlineKind::Timeout, timeout),
                (Some(timeout), None) => (DeadlineKind::Timeout, timeout),
                (None, Some(cpu)) => (DeadlineKind::CpuTime, cpu),
                (None, None) => (DeadlineKind::None, 0),
            };
            let epoch_ticks = match deadline_kind {
                DeadlineKind::None => u64::MAX / 2,
                _ => effective_ms.div_ceil(EPOCH_INTERVAL_MS).max(1),
            };
            store.set_epoch_deadline(epoch_ticks);

            // 6. 创建 Linker，添加 WASI preview1 函数
            //    Store data = WasmStoreState，闭包取 &mut WasiP1Ctx
            let mut linker = Linker::new(&self.engine);
            add_to_linker_sync(&mut linker, |s: &mut WasmStoreState| &mut s.wasi)
                .map_err(|e| WasmError::Instantiate(format!("WASI linker: {}", e)))?;

            // 7. 实例化模块
            let instance = linker.instantiate(&mut store, &module).map_err(|e| {
                if let Some(mb) = max_memory_mb {
                    if memory_exceeded.load(Ordering::SeqCst) || is_memory_limiter_error(&e) {
                        return memory_limit_error(mb);
                    }
                }
                WasmError::Instantiate(e.to_string())
            })?;

            // 8. 获取 `call` 导出函数并执行
            let func: TypedFunc<(), i32> = instance
                .get_typed_func(&mut store, "call")
                .map_err(|_| WasmError::MissingEntry)?;

            let result = func.call(&mut store, ()).map_err(|e| {
                // 先分类内存限制器 trap（内存增长失败），再分类 epoch 中断，
                // 其它 wasmtime trap 保持 Execute，不再一律误判为 Timeout。
                if let Some(mb) = max_memory_mb {
                    if memory_exceeded.load(Ordering::SeqCst) || is_memory_limiter_error(&e) {
                        return memory_limit_error(mb);
                    }
                }
                if let Some(trap) = e.downcast_ref::<wasmtime::Trap>() {
                    if matches!(trap, wasmtime::Trap::Interrupt) {
                        return match deadline_kind {
                            DeadlineKind::CpuTime => {
                                match manifest.permissions.max_cpu_time_ms {
                                    Some(limit_ms) => cpu_limit_error(limit_ms),
                                    None => WasmError::Timeout,
                                }
                            }
                            DeadlineKind::Timeout => WasmError::Timeout,
                            DeadlineKind::None => {
                                WasmError::Execute("unexpected epoch interrupt".to_string())
                            }
                        };
                    }
                    return WasmError::Execute(format!("WASM trap: {trap}"));
                }
                WasmError::Execute(e.to_string())
            })?;

            // 9. 提取 stdout 内容（通过 clone 的 MemoryOutputPipe 引用）
            let stdout_bytes = stdout_handle.contents();
            let stdout_len = stdout_bytes.len();

            // 10. 检查输出大小限制（P5-T2）
            limiter.record_output(stdout_len);
            if let Err(e) = limiter.check_output(stdout_len) {
                return Err(WasmError::ResourceLimit(e.to_string()));
            }

            let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();

            // 11. 停止资源限制器，记录最终使用量
            let _usage = limiter.stop();

            Ok(WasmOutput {
                exit_code: result,
                stdout,
            })
        }

        #[cfg(not(feature = "runtime"))]
        {
            let _ = (wasm_bytes, manifest, quota);
            Err(WasmError::Compile(
                "runtime feature 未启用，请使用 --features runtime 编译".to_string(),
            ))
        }
    }
}

impl Default for WasmSandbox {
    fn default() -> Self {
        Self::new().expect("WasmSandbox::new 失败")
    }
}

impl Drop for WasmSandbox {
    fn drop(&mut self) {
        // 停止 epoch 递增线程
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.epoch_handle.take() {
            let _ = handle.join();
        }
    }
}

// ===== 测试（仅 runtime feature 启用时编译）=====

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use super::*;
    use std::fs;

    /// 简单 WASM 模块（WAT 文本）：返回 42
    const SIMPLE_WAT: &str = r#"
(module
  (func (export "call") (result i32)
    i32.const 42
  )
)
"#;

    /// 无限循环 WASM 模块（WAT 文本）：测试超时终止
    const INFINITE_LOOP_WAT: &str = r#"
(module
  (func (export "call") (result i32)
    (loop $loop
      (br $loop)
    )
    i32.const 0
  )
)
"#;

    /// 缺少 `call` 导出的模块
    const NO_ENTRY_WAT: &str = r#"
(module
  (func (export "other") (result i32)
    i32.const 1
  )
)
"#;

    /// WASI stdout 写入模块（WAT 文本）：调用 fd_write 写入 "hello\n"
    ///
    /// WASI preview1 fd_write(fd, iovs, iovs_len, nwritten)
    /// fd=1 是 stdout
    /// 注意：WAT 字符串中转义字符用 \0a（不是 \n）
    const WASI_STDOUT_WAT: &str = r#"
(module
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))

  (memory (export "memory") 1)

  ;; 数据段："hello\n" 在偏移 0（\0a 是换行符）
  (data (i32.const 0) "hello\0a")

  ;; iov 结构在偏移 16：{buf=0, buf_len=6}
  ;; nwritten 指针在偏移 24
  (func (export "call") (result i32)
    ;; iov.buf = 0
    (i32.store (i32.const 16) (i32.const 0))
    ;; iov.buf_len = 6
    (i32.store (i32.const 20) (i32.const 6))
    ;; fd_write(1, 16, 1, 24)
    (call $fd_write (i32.const 1) (i32.const 16) (i32.const 1) (i32.const 24))
    drop
    ;; 返回 0（成功）
    i32.const 0
  )
)
"#;

    /// WASI path_open 测试模块（WAT 文本）：尝试打开预打开目录中的文件
    ///
    /// WASI preview1 path_open(dirfd, dirflags, path, path_len, oflags, fs_rights_base, fs_rights_inheriting, fdflags, fd_out) -> errno
    /// 简化版本：只调用 path_open，不读取文件内容
    const WASI_PATH_OPEN_WAT: &str = r#"
(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))

  (memory (export "memory") 1)

  ;; 文件路径 "test.txt" 在偏移 0
  (data (i32.const 0) "test.txt")

  (func (export "call") (result i32)
    ;; path_open(dirfd=3, dirflags=0, path=0, path_len=8, oflags=0, rights_base=0, rights_inheriting=0, fdflags=0, fd_out=100)
    (call $path_open
      (i32.const 3) (i32.const 0) (i32.const 0) (i32.const 8)
      (i32.const 0) (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 100))
    ;; 返回 errno（0=成功，非0=失败）
  )
)
"#;

    #[test]
    fn test_wasm_simple_execution() {
        let sandbox = WasmSandbox::new().unwrap();
        let manifest = Manifest::default();
        let output = sandbox.execute(SIMPLE_WAT.as_bytes(), &manifest, 5000).unwrap();
        assert_eq!(output.exit_code, 42);
        assert!(output.stdout.is_empty()); // 简单模块不写 stdout
    }

    #[test]
    fn test_wasm_timeout_epoch_deadline() {
        let sandbox = WasmSandbox::new().unwrap();
        let manifest = Manifest::default();
        // 100ms 超时，无限循环应被 epoch_deadline 强制终止
        let result = sandbox.execute(INFINITE_LOOP_WAT.as_bytes(), &manifest, 100);
        match result {
            Err(WasmError::Timeout) => {}
            other => panic!("expected Timeout, got {:?}", other),
        }
    }

    #[test]
    fn test_wasm_missing_entry() {
        let sandbox = WasmSandbox::new().unwrap();
        let manifest = Manifest::default();
        let result = sandbox.execute(NO_ENTRY_WAT.as_bytes(), &manifest, 5000);
        match result {
            Err(WasmError::MissingEntry) => {}
            other => panic!("expected MissingEntry, got {:?}", other),
        }
    }

    #[test]
    fn test_wasm_sandbox_reusable() {
        // 同一个 WasmSandbox 实例可执行多个模块
        let sandbox = WasmSandbox::new().unwrap();
        let manifest = Manifest::default();

        let output1 = sandbox.execute(SIMPLE_WAT.as_bytes(), &manifest, 5000).unwrap();
        assert_eq!(output1.exit_code, 42);

        let output2 = sandbox.execute(SIMPLE_WAT.as_bytes(), &manifest, 5000).unwrap();
        assert_eq!(output2.exit_code, 42);
    }

    #[test]
    fn test_wasm_wasi_stdout_capture() {
        // P3-T1：WASI stdout 写入应被捕获到内存，不泄露到宿主终端
        let sandbox = WasmSandbox::new().unwrap();
        let manifest = Manifest::default();
        let output = sandbox
            .execute(WASI_STDOUT_WAT.as_bytes(), &manifest, 5000)
            .unwrap();
        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout, "hello\n");
    }

    #[test]
    fn test_wasm_wasi_file_read_with_permission() {
        // P3-T1：预打开目录后，模块可以打开目录中的文件
        let sandbox = WasmSandbox::new().unwrap();

        // 创建临时目录和测试文件
        let temp_dir = std::env::temp_dir().join("tentacle_wasm_test_");
        fs::create_dir_all(&temp_dir).unwrap();
        let test_file = temp_dir.join("test.txt");
        fs::write(&test_file, "file content here").unwrap();

        // 配置 Manifest：预打开 temp_dir（只读）
        let mut manifest = Manifest::default();
        manifest
            .permissions
            .filesystem
            .push(format!("read:{}", temp_dir.to_string_lossy()));

        let output = sandbox
            .execute(WASI_PATH_OPEN_WAT.as_bytes(), &manifest, 5000)
            .unwrap();

        // path_open 成功，返回 errno=0
        assert_eq!(output.exit_code, 0, "expected errno=0 (success), got {}", output.exit_code);

        // 清理
        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_wasm_wasi_file_read_without_permission() {
        // P3-T1：未预打开目录时，模块无法访问文件系统
        let sandbox = WasmSandbox::new().unwrap();

        // 创建临时目录和测试文件（但不在 Manifest 中声明权限）
        let temp_dir = std::env::temp_dir().join("tentacle_wasm_test_noperm_");
        fs::create_dir_all(&temp_dir).unwrap();
        let test_file = temp_dir.join("test.txt");
        fs::write(&test_file, "secret content").unwrap();

        // Manifest 不声明 filesystem 权限（默认无权限）
        let manifest = Manifest::default();

        let output = sandbox
            .execute(WASI_PATH_OPEN_WAT.as_bytes(), &manifest, 5000)
            .unwrap();

        // 未预打开目录，dirfd=3 不存在，path_open 应返回非 0 errno
        assert_ne!(output.exit_code, 0, "expected non-zero errno (path_open failed), got 0");

        // 清理
        fs::remove_dir_all(&temp_dir).ok();
    }

    #[test]
    fn test_wasm_wasi_preopen_nonexistent_dir() {
        // P3-T1：预打开不存在的目录应返回 PreopenDir 错误
        let sandbox = WasmSandbox::new().unwrap();
        let mut manifest = Manifest::default();
        manifest
            .permissions
            .filesystem
            .push("read:/nonexistent/path/12345".to_string());

        let result = sandbox.execute(SIMPLE_WAT.as_bytes(), &manifest, 5000);
        match result {
            Err(WasmError::PreopenDir(_)) => {}
            other => panic!("expected PreopenDir error, got {:?}", other),
        }
    }

    /// 生成 path_open WAT：path 为待打开路径，follow=true 时使用 SYMLINK_FOLLOW（dirflags=1）
    fn path_open_wat(path: &str, follow: bool) -> String {
        let escaped: String = path
            .as_bytes()
            .iter()
            .map(|b| format!("\\{:02x}", b))
            .collect();
        let dirflags = if follow { 1 } else { 0 };
        format!(
            r#"(module
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 0) "{escaped}")
  (func (export "call") (result i32)
    (call $path_open
      (i32.const 3) (i32.const {dirflags}) (i32.const 0) (i32.const {len})
      (i32.const 0) (i64.const 0) (i64.const 0) (i32.const 0) (i32.const 100))
  )
)"#,
            escaped = escaped,
            dirflags = dirflags,
            len = path.len()
        )
    }

    fn unique_temp_base(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "tentacle_wasm_sec2_{tag}_{}_{}",
            std::process::id(),
            nanos
        ))
    }

    const MEMORY_GROW_WAT: &str = r#"
(module
  (memory (export "memory") 1)
  (func (export "call") (result i32)
    (drop (memory.grow (i32.const 40)))
    i32.const 7
  )
)
"#;

    const MEMORY_TOO_LARGE_INITIAL_WAT: &str = r#"
(module
  (memory (export "memory") 32)
  (func (export "call") (result i32)
    i32.const 1
  )
)
"#;

    #[test]
    fn test_wasm_manifest_memory_limit_enforced_for_grow_and_initial_and_sandbox_reusable() {
        let sandbox = WasmSandbox::new().unwrap();
        let mut manifest = Manifest::default();
        manifest.permissions.max_memory_mb = Some(1);

        let err = sandbox
            .execute(MEMORY_GROW_WAT.as_bytes(), &manifest, 5000)
            .unwrap_err();
        match &err {
            WasmError::ResourceLimit(msg) => {
                assert!(
                    msg.contains("resource_limit_exceeded[resource=memory limit_mb=1]"),
                    "{msg}"
                );
            }
            other => panic!("expected memory ResourceLimit, got {other:?}"),
        }

        let err = sandbox
            .execute(MEMORY_TOO_LARGE_INITIAL_WAT.as_bytes(), &manifest, 5000)
            .unwrap_err();
        match &err {
            WasmError::ResourceLimit(msg) => {
                assert!(
                    msg.contains("resource_limit_exceeded[resource=memory limit_mb=1]"),
                    "{msg}"
                );
            }
            other => panic!("expected initial memory ResourceLimit, got {other:?}"),
        }

        // 失败后同一沙箱仍可继续执行纯计算模块（无状态残留）
        let out = sandbox
            .execute(SIMPLE_WAT.as_bytes(), &Manifest::default(), 5000)
            .unwrap();
        assert_eq!(out.exit_code, 42);
    }

    #[test]
    fn test_wasm_cpu_time_manifest_dominates_timeout_and_is_named() {
        let sandbox = WasmSandbox::new().unwrap();
        let mut manifest = Manifest::default();
        manifest.permissions.max_cpu_time_ms = Some(80);
        let err = sandbox
            .execute(INFINITE_LOOP_WAT.as_bytes(), &manifest, 5000)
            .unwrap_err();
        match &err {
            WasmError::ResourceLimit(msg) => {
                assert!(
                    msg.contains("resource_limit_exceeded[resource=cpu_time limit_ms=80]"),
                    "{msg}"
                );
            }
            other => panic!("expected cpu_time ResourceLimit, got {other:?}"),
        }

        // 调用方 timeout 更紧时保持 Timeout 语义
        let mut manifest = Manifest::default();
        manifest.permissions.max_cpu_time_ms = Some(5000);
        let err = sandbox
            .execute(INFINITE_LOOP_WAT.as_bytes(), &manifest, 80)
            .unwrap_err();
        assert!(matches!(err, WasmError::Timeout), "{err:?}");
    }

    #[test]
    fn test_wasm_preopen_rejects_relative_parent_symlink_root_and_non_dir() {
        let sandbox = WasmSandbox::new().unwrap();
        let base = unique_temp_base("preopen");
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("test.txt"), "ok").unwrap();

        // 相对路径/.. 在权限门即拒绝（invalid filesystem declaration）
        for bad in ["relative/path", "read:../escape", "read:/tmp/a/../b"] {
            let mut manifest = Manifest::default();
            manifest.permissions.filesystem.push(bad.to_string());
            let err = sandbox
                .execute(SIMPLE_WAT.as_bytes(), &manifest, 5000)
                .unwrap_err();
            assert!(
                matches!(err, WasmError::PermissionDenied(_)),
                "{bad}: {err:?}"
            );
        }

        // 非目录 preopen 拒绝
        let mut manifest = Manifest::default();
        manifest
            .permissions
            .filesystem
            .push(format!("read:{}", root.join("test.txt").display()));
        let err = sandbox
            .execute(SIMPLE_WAT.as_bytes(), &manifest, 5000)
            .unwrap_err();
        assert!(
            matches!(&err, WasmError::PreopenDir(msg) if msg.contains("not a directory")),
            "{err:?}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // preopen 根自身是 symlink：拒绝
            let root_link = base.join("root_link");
            symlink(&root, &root_link).unwrap();
            let mut manifest = Manifest::default();
            manifest
                .permissions
                .filesystem
                .push(format!("read:{}", root_link.display()));
            let err = sandbox
                .execute(SIMPLE_WAT.as_bytes(), &manifest, 5000)
                .unwrap_err();
            assert!(
                matches!(&err, WasmError::PreopenDir(msg) if msg.contains("symlink")),
                "{err:?}"
            );

            // 悬空 preopen 根（symlink 指向不存在）拒绝
            let dangling_root = base.join("dangling_root");
            symlink(base.join("missing"), &dangling_root).unwrap();
            let mut manifest = Manifest::default();
            manifest
                .permissions
                .filesystem
                .push(format!("read:{}", dangling_root.display()));
            let err = sandbox
                .execute(SIMPLE_WAT.as_bytes(), &manifest, 5000)
                .unwrap_err();
            assert!(matches!(err, WasmError::PreopenDir(_)), "{err:?}");
        }

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn test_wasm_path_open_blocks_dotdot_absolute_and_symlink_escape() {
        let sandbox = WasmSandbox::new().unwrap();
        let base = unique_temp_base("escape");
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("test.txt"), "inside").unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();

        let mut manifest = Manifest::default();
        manifest
            .permissions
            .filesystem
            .push(format!("read:{}", root.display()));

        let run = |path: &str, follow: bool| {
            let wat = path_open_wat(path, follow);
            sandbox
                .execute(wat.as_bytes(), &manifest, 5000)
                .map(|out| out.exit_code)
        };

        // 正常相对路径允许
        assert_eq!(run("test.txt", false).unwrap(), 0);

        // .. 逃逸拒绝
        let errno = run("../outside/secret.txt", false).unwrap();
        assert_ne!(errno, 0, ".. escape must fail");

        // guest 绝对路径拒绝（包括 preopen 外与宿主绝对路径）
        let abs_outside = outside.join("secret.txt").to_string_lossy().to_string();
        assert_ne!(
            run(&abs_outside, false).unwrap(),
            0,
            "absolute outside path must fail"
        );
        let abs_inside = root.join("test.txt").to_string_lossy().to_string();
        assert_ne!(
            run(&abs_inside, false).unwrap(),
            0,
            "absolute guest path must fail (WASI path_open only relative to dirfd)"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // 预打开目录内的 symlink 指向外部文件：跟随 symlink 必须拒绝
            symlink(outside.join("secret.txt"), root.join("escape_file.txt")).unwrap();
            assert_ne!(
                run("escape_file.txt", true).unwrap(),
                0,
                "symlink file escape must fail"
            );
            // symlink 指向外部目录：经 symlink 目录访问外部文件必须拒绝
            symlink(&outside, root.join("escape_dir")).unwrap();
            assert_ne!(
                run("escape_dir/secret.txt", true).unwrap(),
                0,
                "symlink dir escape must fail"
            );
            // 悬空 symlink 指向外部不存在路径：拒绝
            symlink(outside.join("missing"), root.join("dangling")).unwrap();
            assert_ne!(
                run("dangling", true).unwrap(),
                0,
                "dangling symlink must fail"
            );
            // 对照：指向 preopen 内文件的 symlink 仍可正常打开（不误伤目录内合法链接）
            symlink("test.txt", root.join("inside_link.txt")).unwrap();
            assert_eq!(
                run("inside_link.txt", true).unwrap(),
                0,
                "in-tree symlink should remain usable"
            );
        }

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn test_wasm_parse_filesystem_perm() {
        // 测试权限解析函数
        let (path, dir_perms, file_perms) = parse_filesystem_perm("/tmp");
        assert_eq!(path, "/tmp");
        assert!(dir_perms.contains(DirPerms::READ));
        assert!(!dir_perms.contains(DirPerms::MUTATE));
        assert!(file_perms.contains(FilePerms::READ));
        assert!(!file_perms.contains(FilePerms::WRITE));

        let (path, dir_perms, file_perms) = parse_filesystem_perm("write:/tmp");
        assert_eq!(path, "/tmp");
        assert!(dir_perms.contains(DirPerms::READ));
        assert!(dir_perms.contains(DirPerms::MUTATE));
        assert!(file_perms.contains(FilePerms::READ));
        assert!(file_perms.contains(FilePerms::WRITE));

        let (path, dir_perms, file_perms) = parse_filesystem_perm("rw:/tmp");
        assert_eq!(path, "/tmp");
        assert!(dir_perms.contains(DirPerms::MUTATE));
        assert!(file_perms.contains(FilePerms::WRITE));

        let (path, _, _) = parse_filesystem_perm("read:/data");
        assert_eq!(path, "/data");
    }
}
