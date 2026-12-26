use std::{
    io,
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus},
    sync::Mutex,
};

#[cfg(unix)]
use rustix::{
    io::Errno,
    process::{
        Pid, Signal, WaitId, WaitIdOptions, WaitIdStatus, getppid, kill_process,
        kill_process_group, waitid,
    },
};
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject},
        Threading::{
            CREATE_SUSPENDED, INFINITE, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
            WaitForSingleObject,
        },
    },
};

#[cfg(unix)]
pub fn parent_process_id() -> Option<u32> {
    getppid().map(|pid| pid.as_raw_pid() as u32)
}

#[cfg(windows)]
#[expect(
    clippy::undocumented_unsafe_blocks,
    reason = "Owned Toolhelp snapshot; each call receives a live handle and a writable, correctly sized entry"
)]
pub fn parent_process_id() -> Option<u32> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        if entry.th32ProcessID == std::process::id() {
            return (entry.th32ParentProcessID != 0).then_some(entry.th32ParentProcessID);
        }
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    None
}

pub struct ProcessTree {
    stopped: Mutex<bool>,
    #[cfg(unix)]
    leader: Pid,
    #[cfg(windows)]
    job: OwnedHandle,
}

impl ProcessTree {
    pub fn configure(command: &mut Command, #[cfg(windows)] flags: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(flags | CREATE_SUSPENDED);
        }
    }

    pub fn attach(child: &Child) -> io::Result<Self> {
        #[cfg(windows)]
        let job = {
            // SAFETY: Null security attributes and name are valid for an unnamed job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: CreateJobObjectW returned a newly owned job handle.
            let job = unsafe { OwnedHandle::from_raw_handle(handle) };
            let child_handle = child.as_raw_handle();
            // SAFETY: Both handles are live; the child is suspended until assignment succeeds.
            if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child_handle) } == 0 {
                return Err(io::Error::last_os_error());
            }
            resume_primary_thread(child.id())?;
            job
        };
        Ok(Self {
            stopped: Mutex::new(false),
            #[cfg(unix)]
            leader: Pid::from_child(child),
            #[cfg(windows)]
            job,
        })
    }

    pub fn request_graceful_stop(&self) {
        #[cfg(unix)]
        {
            {
                let stopped = self.stopped.lock().unwrap();
                if *stopped {
                    return;
                }
                let _ = kill_process_group(self.leader, Signal::TERM);
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "向进程组发送 SIGTERM 后保留既有宽限期，再发送 SIGKILL"
            )]
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        self.request_stop();
    }

    pub fn request_stop(&self) {
        #[cfg(unix)]
        {
            let stopped = self.stopped.lock().unwrap();
            if !*stopped {
                let _ = kill_process(self.leader, Signal::KILL);
            }
        }
        #[cfg(windows)]
        self.request_group_stop();
    }

    pub fn has_exited(&self, child: &mut Child) -> io::Result<bool> {
        self.try_exit_success(child).map(|status| status.is_some())
    }

    fn try_exit_success(&self, child: &mut Child) -> io::Result<Option<bool>> {
        #[cfg(unix)]
        return self
            .observe_exit(WaitIdOptions::NOHANG)
            .map(|status| status.map(|status| status.exit_status() == Some(0)))
            .map_err(|error| self.handle_observation_error(child, error));
        #[cfg(windows)]
        return child
            .try_wait()
            .map(|status| status.map(|status| status.success()));
    }

    #[cfg(unix)]
    fn observe_exit(&self, options: WaitIdOptions) -> rustix::io::Result<Option<WaitIdStatus>> {
        if let Some(error) = Self::take_observation_error() {
            return Err(error);
        }
        let options = options | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        loop {
            #[expect(
                clippy::disallowed_methods,
                reason = "只观察当前进程组的组长，并保留回收所有权"
            )]
            let observed = waitid(WaitId::Pid(self.leader), options);
            match observed {
                Err(Errno::INTR) => continue,
                result => return result,
            }
        }
    }

    #[cfg(all(unix, not(test)))]
    fn take_observation_error() -> Option<Errno> {
        None
    }

    pub fn wait(&self, child: &mut Child) -> io::Result<ExitStatus> {
        self.wait_with_group_stop(child, || self.request_group_stop())
    }

    pub fn wait_with_group_stop(
        &self,
        child: &mut Child,
        stop_group: impl FnOnce(),
    ) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        let observed = self
            .observe_exit(WaitIdOptions::empty())
            .map(|_| ())
            .map_err(io::Error::from);
        #[cfg(windows)]
        let observed = {
            drop(child.stdin.take());
            // SAFETY: child owns the live process handle throughout the wait.
            match unsafe { WaitForSingleObject(child.as_raw_handle(), INFINITE) } {
                WAIT_OBJECT_0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        };
        #[cfg(unix)]
        if observed
            .as_ref()
            .is_err_and(|error| error.raw_os_error() == Some(Errno::CHILD.raw_os_error()))
        {
            let error = self.handle_observation_error(child, Errno::CHILD);
            stop_group();
            return Err(error);
        }
        stop_group();
        let status = child.wait();
        observed.and(status)
    }

    #[cfg(unix)]
    fn handle_observation_error(&self, child: &mut Child, error: Errno) -> io::Error {
        if error == Errno::CHILD {
            *self.stopped.lock().unwrap() = true;
        } else {
            let _ = self.terminate_and_reap(child);
        }
        error.into()
    }

    fn terminate_and_reap(&self, child: &mut Child) -> io::Result<ExitStatus> {
        self.request_group_stop();
        #[cfg(unix)]
        let _ = child.kill();
        child.wait()
    }

    pub fn is_stopped(&self) -> bool {
        *self.stopped.lock().unwrap()
    }

    pub fn request_group_stop(&self) {
        let mut stopped = self.stopped.lock().unwrap();
        if *stopped {
            return;
        }
        *stopped = true;
        #[cfg(unix)]
        {
            let _ = kill_process_group(self.leader, Signal::KILL);
        }
        #[cfg(windows)]
        // SAFETY: self owns the live job handle through termination.
        unsafe {
            TerminateJobObject(self.job.as_raw_handle(), 1);
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.request_group_stop();
    }
}

#[cfg(windows)]
fn resume_primary_thread(pid: u32) -> io::Result<()> {
    // SAFETY: A thread snapshot ignores the PID argument and returns an owned handle.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateToolhelp32Snapshot returned a valid, newly owned handle.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    // SAFETY: The snapshot is live and entry is writable with dwSize set.
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: The ID comes from the snapshot and zero disables handle inheritance.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: OpenThread returned a valid, newly owned handle.
            let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
            // SAFETY: The live thread handle has THREAD_SUSPEND_RESUME access.
            return if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            };
        }
        // SAFETY: The snapshot remains live and entry remains writable.
        found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "suspended child thread",
    ))
}

#[cfg(all(test, unix))]
mod tests;

pub struct OwnedProcessTree {
    child: Child,
    tree: ProcessTree,
}

impl OwnedProcessTree {
    pub fn spawn(command: &mut Command, #[cfg(windows)] flags: u32) -> io::Result<Self> {
        ProcessTree::configure(
            command,
            #[cfg(windows)]
            flags,
        );
        let mut child = command.spawn()?;
        match ProcessTree::attach(&child) {
            Ok(tree) => Ok(Self { child, tree }),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn try_exit_success(&mut self) -> io::Result<Option<bool>> {
        self.tree.try_exit_success(&mut self.child)
    }
}

impl Drop for OwnedProcessTree {
    fn drop(&mut self) {
        if !self.tree.is_stopped() {
            let _ = self.tree.terminate_and_reap(&mut self.child);
        }
    }
}
