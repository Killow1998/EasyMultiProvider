use super::{Result, UpdateError};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub fn created(pid: u32) -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let suffix = stat.rsplit_once(')')?.1;
        if matches!(suffix.split_whitespace().next(), Some("Z" | "X")) {
            return None;
        }
        let ticks = suffix.split_whitespace().nth(19)?.parse::<f64>().ok()?;
        let boot = std::fs::read_to_string("/proc/stat")
            .ok()?
            .lines()
            .find_map(|line| {
                line.strip_prefix("btime ")
                    .and_then(|value| value.parse::<f64>().ok())
            })?;
        // SAFETY: _SC_CLK_TCK is a valid sysconf selector and requires no pointer arguments.
        let frequency = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        (frequency > 0).then_some(boot + ticks / frequency as f64)
    }
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>();
        // SAFETY: info provides a writable proc_bsdinfo buffer of the advertised size.
        let read = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size as i32,
            )
        };
        if read != size as i32 {
            return None;
        }
        // SAFETY: proc_pidinfo reported that it initialized the entire proc_bsdinfo buffer.
        let info = unsafe { info.assume_init() };
        Some(info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1e6)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, FILETIME, WAIT_TIMEOUT},
            System::Threading::{
                GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, WaitForSingleObject,
            },
        };
        // SAFETY: OpenProcess takes scalar arguments and returns a handle checked before use.
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if process.is_null() {
            return None;
        }
        let mut times = [FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        }; 4];
        // SAFETY: process is live and the four FILETIME outputs occupy distinct writable storage.
        let result = unsafe {
            GetProcessTimes(
                process,
                &mut times[0],
                &mut times[1],
                &mut times[2],
                &mut times[3],
            )
        };
        // SAFETY: process is a live handle opened with PROCESS_SYNCHRONIZE access.
        let running = unsafe { WaitForSingleObject(process, 0) } == WAIT_TIMEOUT;
        // SAFETY: this function owns process and has completed all queries using it.
        unsafe { CloseHandle(process) };
        if result == 0 || !running {
            return None;
        }
        let ticks = ((times[0].dwHighDateTime as u64) << 32) | times[0].dwLowDateTime as u64;
        Some(ticks as f64 / 1e7 - 11644473600.0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = pid;
        None
    }
}
pub struct OwnedChild {
    pub child: Child,
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
}
#[cfg(windows)]
struct QuietLaunch {
    previous: u32,
}
#[cfg(windows)]
impl QuietLaunch {
    fn begin() -> Result<Self> {
        use windows_sys::Win32::System::Diagnostics::Debug::{
            GetThreadErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX,
            SEM_NOOPENFILEERRORBOX, SetThreadErrorMode,
        };
        let mut previous = 0;
        let quiet = SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX;
        // SAFETY: the flags are valid and previous is writable for this synchronous call.
        if unsafe { SetThreadErrorMode(GetThreadErrorMode() | quiet, &mut previous) } == 0 {
            return Err(UpdateError("worker_failed"));
        }
        Ok(Self { previous })
    }
}
#[cfg(windows)]
impl Drop for QuietLaunch {
    fn drop(&mut self) {
        // SAFETY: previous was obtained from SetThreadErrorMode; its optional output may be null.
        unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::SetThreadErrorMode(
                self.previous,
                std::ptr::null_mut(),
            );
        }
    }
}
#[cfg(windows)]
pub(super) fn spawn_quiet(command: &mut Command) -> Result<Child> {
    spawn_quiet_reporting(command, UpdateError::from)
}
#[cfg(windows)]
pub(super) fn spawn_quiet_reporting(
    command: &mut Command,
    report: impl FnOnce(std::io::Error) -> UpdateError,
) -> Result<Child> {
    let _quiet_launch = QuietLaunch::begin()?;
    command.spawn().map_err(report)
}
pub fn spawn(
    executable: &Path,
    args: &[String],
    environment: &[(&str, String)],
    visible: bool,
) -> Result<OwnedChild> {
    let mut command = Command::new(executable);
    command
        .args(args)
        .env("PYINSTALLER_RESET_ENVIRONMENT", "1")
        .env_remove("EMP_UPDATE_READY")
        .env_remove("EMP_UPDATE_RESULT");
    for (key, value) in environment {
        match (*key, value.as_str()) {
            ("EMP_UPDATE_READY", value) if !value.is_empty() => {
                command.env("EMP_UPDATE_READY", value);
            }
            ("EMP_UPDATE_RESULT", "rolled_back") => {
                command.env("EMP_UPDATE_RESULT", "rolled_back");
            }
            _ => return Err(UpdateError("worker_failed")),
        }
    }
    if !cfg!(windows) || !visible {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{
            CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
        };
        let console = if visible {
            CREATE_NEW_CONSOLE
        } else {
            CREATE_NO_WINDOW
        };
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | console);
    }
    #[cfg(windows)]
    let child = spawn_quiet(&mut command)?;
    #[cfg(not(windows))]
    let child = command.spawn()?;
    #[cfg(windows)]
    {
        let mut child = child;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW},
        };
        // SAFETY: null attributes and name request an unnamed job with default security.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(UpdateError("worker_failed"));
        }
        // SAFETY: job is newly owned and child retains its live process handle through the call.
        if unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) } == 0 {
            // SAFETY: job is owned here and will not be used after this failed assignment.
            unsafe { CloseHandle(job) };
            let _ = child.kill();
            let _ = child.wait();
            return Err(UpdateError("worker_failed"));
        }
        Ok(OwnedChild { child, job })
    }
    #[cfg(not(windows))]
    {
        Ok(OwnedChild { child })
    }
}
impl OwnedChild {
    pub fn stop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        #[cfg(unix)]
        // SAFETY: the child starts in its own process group; kill takes only scalar arguments.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGTERM);
        }
        #[cfg(windows)]
        if !self.job.is_null() {
            // SAFETY: self owns this job handle until drop and termination does not close it.
            unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.job, 1) };
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            #[expect(
                clippy::disallowed_methods,
                reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
            )]
            std::thread::sleep(Duration::from_millis(25));
        }
        if self.child.try_wait().ok().flatten().is_none() {
            #[cfg(unix)]
            // SAFETY: the child starts in its own process group; kill takes only scalar arguments.
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
    pub fn wait_for_exit(&mut self, timeout: Duration) -> Result<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                self.stop();
                return Err(UpdateError("worker_failed"));
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
            )]
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[cfg(windows)]
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if !self.job.is_null() {
            // SAFETY: this is the uniquely owned job handle, released exactly once on drop.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.job) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::spawn;

    #[test]
    fn updater_children_reject_environment_outside_the_marker_allowlist() {
        let executable = std::env::current_exe().unwrap();
        assert!(matches!(
            spawn(&executable, &[], &[("RUST_LOG", "trace".to_owned())], false),
            Err(super::super::UpdateError("worker_failed"))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn exited_parent_is_not_alive_while_its_process_handle_is_retained() {
        use emp_test_support::{Deadline, OwnedChild, test_timeout};
        use std::process::{Command, Stdio};
        use std::time::Duration;
        for code in [0, 259] {
            let mut command = Command::new("cmd.exe");
            command
                .args(["/D", "/C", &format!("exit {code}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = OwnedChild::spawn(command).unwrap();
            let output = child
                .wait_until(Deadline::after(test_timeout(Duration::from_secs(5))))
                .unwrap();
            assert_eq!(output.status.code(), Some(code));
            // Retain the handle, including when exit code is STILL_ACTIVE (259).
            assert_eq!(super::created(child.id()), None);
            drop(child);
        }
        assert!(super::created(std::process::id()).is_some());
    }

    #[cfg(windows)]
    #[test]
    fn invalid_update_executable_restores_thread_error_mode() {
        use windows_sys::Win32::System::Diagnostics::Debug::GetThreadErrorMode;

        let root = emp_test_support::fixture_dir().unwrap();
        let executable = root.path().join("candidate.exe");
        std::fs::write(&executable, b"deliberately invalid executable").unwrap();
        // SAFETY: GetThreadErrorMode takes no arguments and reads only this thread.
        let previous = unsafe { GetThreadErrorMode() };
        assert!(spawn(&executable, &[], &[], true).is_err());
        // SAFETY: GetThreadErrorMode takes no arguments and reads only this thread.
        assert_eq!(unsafe { GetThreadErrorMode() }, previous);
    }
}
