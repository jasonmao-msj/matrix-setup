use std::io::Read;
use std::process::{ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

/// 受控子进程树守卫：
/// - Windows：通过 Win32 Job Object 绑定目标子进程，支持在主动终止或对象释放时一次性回收整棵进程树，
///   避免 `child.start_kill()` 仅杀顶层父进程而残留孙进程占锁或拖住管道；
///   若在受限容器/沙箱中无法创建或绑定 Job Object，自动降级为无操作（绝不误判已成功启动的子进程失败）。
/// - Unix：保留轻量占位接口，由 `tokio::process::Child::start_kill` 协同回收。
pub struct ProcessTreeGuard {
    #[cfg(windows)]
    job_handle: usize,
}

impl ProcessTreeGuard {
    pub fn empty() -> Self {
        Self {
            #[cfg(windows)]
            job_handle: 0,
        }
    }

    /// 绑定进程树并开启 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`（适用于 AI 自愈沙箱与短命 CLI 探测：
    /// 无论正常退出、超时还是提前 Drop，句柄关闭时自动清零所有残留子孙进程）。
    pub fn attach_kill_on_close(child: &tokio::process::Child) -> Self {
        Self::attach_inner(child.id(), true)
    }

    /// 绑定进程树但不设置 `KILL_ON_JOB_CLOSE`（适用于 NSIS / MSI 桌面安装包：
    /// 正常退出关闭句柄时不误杀安装器合法启动的后台服务，仅在超时/取消显式调用 `terminate_tree()` 时清扫整棵进程树）。
    pub fn attach_terminate_only(child: &tokio::process::Child) -> Self {
        Self::attach_inner(child.id(), false)
    }

    #[cfg(windows)]
    fn attach_inner(pid_opt: Option<u32>, kill_on_close: bool) -> Self {
        use std::ffi::c_void;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        let Some(pid) = pid_opt else {
            return Self::empty();
        };

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Self::empty();
            }

            if kill_on_close {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    let _ = CloseHandle(job);
                    return Self::empty();
                }
            }

            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc_handle.is_null() {
                let _ = CloseHandle(job);
                return Self::empty();
            }

            let assigned = AssignProcessToJobObject(job, proc_handle);
            let _ = CloseHandle(proc_handle);
            if assigned == 0 {
                let _ = CloseHandle(job);
                return Self::empty();
            }

            Self {
                job_handle: job as usize,
            }
        }
    }

    #[cfg(not(windows))]
    fn attach_inner(_pid_opt: Option<u32>, _kill_on_close: bool) -> Self {
        Self::empty()
    }

    /// 主动终止整棵进程树并释放底层 Job 句柄。
    pub fn terminate_tree(&mut self) {
        #[cfg(windows)]
        if self.job_handle != 0 {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            let job = self.job_handle as HANDLE;
            self.job_handle = 0;
            unsafe {
                let _ = TerminateJobObject(job, 1);
                let _ = CloseHandle(job);
            }
        }
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.job_handle != 0 {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
            let job = self.job_handle as HANDLE;
            self.job_handle = 0;
            unsafe {
                let _ = CloseHandle(job);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum InstallerExecError {
    SpawnFailed(String),
    WaitFailed(String),
    Timeout(Duration),
}

/// 面向 NSIS / MSI 等桌面静默安装器的受控执行原语：
/// - 强制 `stdin(null) + stdout(null) + stderr(null)` 且不调用 `.output()`，
///   彻底消灭 Windows 安装器派生子进程继承管道写端导致的永久 EOF 假超时死等；
/// - 启用 `kill_on_drop(true)` 与 `ProcessTreeGuard::attach_terminate_only`：
///   正常退出时零副作用，超时时一次性清扫整棵安装器进程树防止后台半写盘与后续复验/AI 自愈竞态冲突。
pub async fn run_silent_installer(
    mut cmd: tokio::process::Command,
    timeout: Duration,
    label: &str,
) -> Result<ExitStatus, InstallerExecError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| InstallerExecError::SpawnFailed(format!("启动 {label} 失败: {e}")))?;

    let mut tree_guard = ProcessTreeGuard::attach_terminate_only(&child);

    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(e)) => Err(InstallerExecError::WaitFailed(format!(
            "等待 {label} 退出失败: {e}"
        ))),
        Err(_) => {
            tree_guard.terminate_tree();
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
            Err(InstallerExecError::Timeout(timeout))
        }
    }
}

/// 面向同步轻量探测（如 `orca.exe --version`）的带超时输出捕获原语：
/// 后台线程排空 `stdout` 防 64KB 管道写满死锁，主线程在 `timeout` 内轮询等待退出，超时立即强杀回收。
pub fn run_cli_capture_sync_with_timeout(
    mut cmd: std::process::Command,
    timeout: Duration,
) -> Option<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().ok()?;
    let stdout_pipe = child.stdout.take();
    let reader_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout_pipe {
            let _ = out.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let status = status?;
    // 进程已退出，短暂等待 reader 线程收完缓冲字节
    let stdout = reader_handle.join().unwrap_or_default();
    Some(Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_silent_installer_returns_immediately_even_if_child_spawns_background_grandchild() {
        let started = Instant::now();
        #[cfg(unix)]
        let cmd = {
            let mut c = tokio::process::Command::new("/bin/sh");
            // 后台派生一个 sleep 5 的孙进程（若父进程使用 .output() 管道会卡满 5s，使用 Stdio::null 必须毫秒级返回）
            c.args(["-c", "(sleep 5 >/dev/null 2>&1 &) ; exit 0"]);
            c
        };
        #[cfg(windows)]
        let cmd = {
            let mut c = tokio::process::Command::new("cmd.exe");
            c.args(["/C", "start /B ping -n 6 127.0.0.1 >NUL & exit /B 0"]);
            c
        };

        let status = run_silent_installer(cmd, Duration::from_secs(4), "mock-nsis")
            .await
            .expect("detached grandchild must not hang run_silent_installer");
        assert!(status.success());
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "run_silent_installer should finish quickly without waiting on grandchild pipe, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn run_silent_installer_enforces_timeout_and_terminates_hanging_process() {
        let started = Instant::now();
        #[cfg(unix)]
        let cmd = {
            let mut c = tokio::process::Command::new("/bin/sh");
            c.args(["-c", "sleep 10"]);
            c
        };
        #[cfg(windows)]
        let cmd = {
            let mut c = tokio::process::Command::new("cmd.exe");
            c.args(["/C", "ping -n 12 127.0.0.1 >NUL"]);
            c
        };

        let err = run_silent_installer(cmd, Duration::from_millis(350), "hang-installer")
            .await
            .unwrap_err();
        assert!(matches!(err, InstallerExecError::Timeout(_)));
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "timeout termination should complete promptly, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn sync_cli_capture_captures_stdout_and_enforces_timeout() {
        #[cfg(unix)]
        let ok_cmd = {
            let mut c = std::process::Command::new("/bin/sh");
            c.args(["-c", "printf 'orca 1.4.314\\n'"]);
            c
        };
        #[cfg(windows)]
        let ok_cmd = {
            let mut c = std::process::Command::new("cmd.exe");
            c.args(["/C", "echo orca 1.4.314"]);
            c
        };

        let out = run_cli_capture_sync_with_timeout(ok_cmd, Duration::from_secs(5))
            .expect("expected stdout output");
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("1.4.314"));

        #[cfg(unix)]
        let slow_cmd = {
            let mut c = std::process::Command::new("/bin/sh");
            c.args(["-c", "sleep 10"]);
            c
        };
        #[cfg(windows)]
        let slow_cmd = {
            let mut c = std::process::Command::new("cmd.exe");
            c.args(["/C", "ping -n 12 127.0.0.1 >NUL"]);
            c
        };
        let started = Instant::now();
        assert!(run_cli_capture_sync_with_timeout(slow_cmd, Duration::from_millis(250)).is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
