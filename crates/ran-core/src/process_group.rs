//! Process groups: everything a command started, stopped as one.
//!
//! `pnpm dev` starts `vite`, `mvn spring-boot:run` forks a JVM, and `cmd /C` or `sh -c`
//! sits in front of every script. Stopping only the process ran spawned would leave the
//! real server running and holding its port, so ran starts each command in a group of its
//! own and stops the whole group:
//!
//! - Unix: a process group (`setpgid`); `SIGTERM` to the group, then `SIGKILL`.
//! - Windows: a Job Object that kills its processes when its last handle closes, so they
//!   go with ran even if ran itself is killed; `CTRL_BREAK` to the console process group,
//!   then `TerminateJobObject`.

use std::time::Duration;
use tokio::process::{Child, Command};

/// How long a stopped group gets to exit after being asked before it is killed.
pub(crate) const STOP_GRACE: Duration = Duration::from_millis(2500);

/// The group of processes one command started.
#[derive(Clone)]
pub(crate) struct ProcessGroup {
    #[cfg(unix)]
    pgid: u32,
    #[cfg(windows)]
    job: std::sync::Arc<windows::Job>,
    #[cfg(windows)]
    leader: u32,
}

#[cfg(unix)]
impl ProcessGroup {
    /// Sets `cmd` up to start in a new group.
    pub(crate) fn prepare(cmd: &mut Command) {
        cmd.process_group(0);
    }

    /// The group of a child started from a [`prepare`](Self::prepare)d command.
    pub(crate) fn of(child: &Child) -> Option<Self> {
        let pgid = child.id()?;
        (pgid > 1).then_some(Self { pgid })
    }

    /// Whether any process is left in the group.
    pub(crate) fn is_alive(&self) -> bool {
        unix::signal_group(self.pgid, 0)
    }

    /// Asks every process in the group to exit.
    fn ask_to_stop(&self) -> bool {
        unix::signal_group(self.pgid, libc::SIGTERM)
    }

    /// Kills every process left in the group.
    fn kill(&self) {
        unix::signal_group(self.pgid, libc::SIGKILL);
    }

    /// Lets whatever the group still runs outlive ran: a build's daemons (a Gradle or
    /// sccache server) are meant to stay up after the build that started them.
    pub(crate) fn release(self) {}
}

#[cfg(windows)]
impl ProcessGroup {
    /// Sets `cmd` up to start in a new group.
    pub(crate) fn prepare(cmd: &mut Command) {
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    }

    /// The group of a child started from a [`prepare`](Self::prepare)d command.
    pub(crate) fn of(child: &Child) -> Option<Self> {
        let leader = child.id()?;
        let job = windows::Job::new().ok()?;
        job.assign(child.raw_handle()?).ok()?;
        Some(Self {
            job: std::sync::Arc::new(job),
            leader,
        })
    }

    /// Whether any process is left in the group.
    pub(crate) fn is_alive(&self) -> bool {
        self.job.active_processes() > 0
    }

    /// Asks every process in the group to exit.
    fn ask_to_stop(&self) -> bool {
        windows::ctrl_break(self.leader)
    }

    /// Kills every process left in the group.
    fn kill(&self) {
        self.job.terminate();
    }

    /// Lets whatever the group still runs outlive ran: a build's daemons (a Gradle or
    /// sccache server) are meant to stay up after the build that started them.
    pub(crate) fn release(self) {
        self.job.release();
    }
}

impl PartialEq for ProcessGroup {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(unix)]
        let same = self.pgid == other.pgid;
        #[cfg(windows)]
        let same = std::sync::Arc::ptr_eq(&self.job, &other.job);
        same
    }
}

impl ProcessGroup {
    /// Asks the group to exit, waits up to [`STOP_GRACE`], then kills what is left.
    /// Reaps `child`, the process that leads the group, when given.
    pub(crate) async fn stop(&self, mut child: Option<&mut Child>) {
        let deadline = tokio::time::Instant::now() + STOP_GRACE;
        if self.ask_to_stop() {
            if let Some(child) = child.as_deref_mut() {
                let _ = tokio::time::timeout_at(deadline, child.wait()).await;
            }
            while self.is_alive() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        self.kill();
        // Killing is asynchronous on Windows: let the processes actually go.
        let gone_by = tokio::time::Instant::now() + Duration::from_secs(1);
        while self.is_alive() && tokio::time::Instant::now() < gone_by {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if let Some(child) = child {
            let _ = child.wait().await;
        }
    }

    /// [`stop`](Self::stop) for code that cannot await, such as `Drop`.
    pub(crate) fn stop_blocking(&self) {
        let deadline = std::time::Instant::now() + STOP_GRACE;
        if self.ask_to_stop() {
            while self.is_alive() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        self.kill();
        let gone_by = std::time::Instant::now() + Duration::from_secs(1);
        while self.is_alive() && std::time::Instant::now() < gone_by {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(unix)]
mod unix {
    /// Sends `signal` to every process in the group `pgid` (`0` only checks it exists).
    pub(super) fn signal_group(pgid: u32, signal: libc::c_int) -> bool {
        let Ok(pgid) = libc::pid_t::try_from(pgid) else {
            return false;
        };
        // Group 0 or 1 would mean ran's own group or every process: never signal those.
        if pgid <= 1 {
            return false;
        }
        // SAFETY: kill(2) takes plain integers and touches no memory; a negative pid
        // addresses the process group, which was checked above not to be 0 or -1.
        unsafe { libc::kill(-pgid, signal) == 0 }
    }
}

#[cfg(windows)]
mod windows {
    use std::os::windows::io::RawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    };

    /// A Job Object whose processes are killed when it is dropped (unless released).
    pub(super) struct Job(HANDLE);

    // SAFETY: a job handle is a kernel object handle; Win32 job functions may be called
    // with it from any thread.
    unsafe impl Send for Job {}
    // SAFETY: as above; no method mutates Rust-side state.
    unsafe impl Sync for Job {}

    impl Job {
        pub(super) fn new() -> std::io::Result<Self> {
            // SAFETY: null security attributes and name create an unnamed job with
            // default security; the returned handle is checked before use.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = Self(handle);
            job.set_limit_flags(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
            Ok(job)
        }

        fn set_limit_flags(&self, flags: u32) -> std::io::Result<()> {
            // SAFETY: zeroed is a valid JOBOBJECT_EXTENDED_LIMIT_INFORMATION (plain
            // integers and nested plain structs).
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = flags;
            // SAFETY: the pointer and size describe `info`, which outlives the call.
            let ok = unsafe {
                SetInformationJobObject(
                    self.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }

        pub(super) fn assign(&self, process: RawHandle) -> std::io::Result<()> {
            // SAFETY: both handles are open: the job is owned by `self` and the process
            // handle is borrowed from a live `Child`.
            if unsafe { AssignProcessToJobObject(self.0, process as HANDLE) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }

        pub(super) fn active_processes(&self) -> u32 {
            // SAFETY: zeroed is a valid JOBOBJECT_BASIC_ACCOUNTING_INFORMATION.
            let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: the pointer and size describe `info`, which outlives the call.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 { 0 } else { info.ActiveProcesses }
        }

        pub(super) fn terminate(&self) {
            // SAFETY: the job handle is open for the lifetime of `self`.
            unsafe { TerminateJobObject(self.0, 1) };
        }

        /// Clears kill-on-close so the job's processes outlive this handle.
        pub(super) fn release(&self) {
            let _ = self.set_limit_flags(0);
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is open and closed exactly once, here.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Sends `CTRL_BREAK` to the console process group led by `leader`.
    pub(super) fn ctrl_break(leader: u32) -> bool {
        // SAFETY: plain integer arguments; the group was created with
        // CREATE_NEW_PROCESS_GROUP, so this never reaches ran's own group.
        leader != 0 && unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, leader) } != 0
    }
}
