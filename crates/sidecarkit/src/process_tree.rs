//! Cross-platform process-tree lifecycle guard and unified multi-sidecar shutdown group.
//!
//! Solves orphan child/grandchild leaks when a desktop host or supervisor exits:
//! - On **Windows**, [`ProcessTreeGuard`] creates an anonymous Win32 Job Object configured
//!   with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK`, optionally
//!   verifying direct parent PID and executable image before attaching a child process.
//!   All attached children and their normal descendants are guaranteed by the Windows kernel
//!   to terminate when [`ProcessTreeGuard::terminate`] is called or the guard drops (even on
//!   host crash), while independent user applications launched with
//!   [`WINDOWS_CREATE_BREAKAWAY_FROM_JOB`] break away cleanly and survive.
//! - On **Unix (macOS / Linux)**, [`ProcessTreeGuard`] tracks attached PIDs and terminates
//!   both their process groups (`-pgid`) and direct PIDs (`SIGTERM` followed by bounded
//!   `SIGKILL` fallback) on [`ProcessTreeGuard::terminate`] or [`Drop`].
//! - [`ManagedSidecarGroup`] combines `ipckit` graceful `AdminCommand::Shutdown` broadcast
//!   with [`ProcessTreeGuard`] OS-level process-tree cleanup so host applications can shut
//!   down all owned sidecars cleanly through a single call.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::{Result, SidecarError};
use crate::identity::ShutdownReason;
use crate::transport::{ControlTransport, IpcKitControlTransport};

/// Windows creation flag (`CREATE_BREAKAWAY_FROM_JOB`) allowing an intentionally independent
/// user application (such as a DCC host) to break away from a parent Job Object configured
/// with `JOB_OBJECT_LIMIT_BREAKAWAY_OK`.
pub const WINDOWS_CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

/// Windows creation flag (`CREATE_NO_WINDOW`) preventing console window flashes when spawning
/// background sidecars or helper utilities from GUI desktop applications.
pub const WINDOWS_CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Terminate `pid` AND its entire descendant process tree silently.
///
/// Refuses `pid == 0` or the current process (`std::process::id()`).
/// - On Windows: runs `taskkill /PID <pid> /T /F` with `CREATE_NO_WINDOW`.
/// - On Unix: sends `SIGTERM` to process group `-pid` and `pid`, waits up to `350ms`,
///   and escalates to `SIGKILL` if the process remains alive.
pub fn terminate_process_tree(pid: u32) -> io::Result<bool> {
    if pid == 0 || pid == std::process::id() {
        return Ok(false);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let status = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(WINDOWS_CREATE_NO_WINDOW)
            .status()?;
        Ok(status.success())
    }

    #[cfg(not(windows))]
    {
        let pid_str = pid.to_string();
        let pgid_str = format!("-{pid}");

        let _ = Command::new("kill")
            .args(["-TERM", "--", &pgid_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let term_ok = Command::new("kill")
            .args(["-TERM", &pid_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        let deadline = Instant::now() + Duration::from_millis(350);
        while Instant::now() < deadline {
            if !unix_pid_alive(pid) {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        let _ = Command::new("kill")
            .args(["-KILL", "--", &pgid_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let kill_ok = Command::new("kill")
            .args(["-KILL", &pid_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        Ok(term_ok || kill_ok || !unix_pid_alive(pid))
    }
}

#[cfg(not(windows))]
fn unix_pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Cross-platform RAII process-tree guard ensuring attached child processes (and their
/// descendants) are terminated cleanly on explicit shutdown or host exit.
pub struct ProcessTreeGuard {
    pids: Mutex<BTreeSet<u32>>,
    #[cfg(windows)]
    job: Mutex<Option<win_job::OwnedJob>>,
}

impl std::fmt::Debug for ProcessTreeGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.pids.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("ProcessTreeGuard")
            .field("attached_count", &count)
            .finish()
    }
}

impl ProcessTreeGuard {
    /// Create a new OS-backed [`ProcessTreeGuard`].
    pub fn new() -> Result<Self> {
        #[cfg(windows)]
        let job = win_job::OwnedJob::create_kill_on_close().map_err(SidecarError::Io)?;

        Ok(Self {
            pids: Mutex::new(BTreeSet::new()),
            #[cfg(windows)]
            job: Mutex::new(Some(job)),
        })
    }

    /// Attach a child `pid` directly without parent-PID or executable-image assertions.
    pub fn attach_pid(&self, pid: u32) -> Result<()> {
        if pid == 0 || pid == std::process::id() {
            return Err(SidecarError::InvalidConfig(format!(
                "cannot attach invalid or self PID {pid} to ProcessTreeGuard"
            )));
        }

        #[cfg(windows)]
        {
            let guard = self
                .job
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(ref job) = *guard else {
                return Err(SidecarError::InvalidConfig(
                    "ProcessTreeGuard has already been terminated".into(),
                ));
            };
            job.assign_pid(pid, false, None)?;
        }

        self.pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pid);
        Ok(())
    }

    /// Attach a direct child `pid` after verifying its parent PID matches the current
    /// host process (on Windows) and optionally verifying its executable path matches
    /// `expected_executable`.
    ///
    /// Never terminates an unowned process on verification mismatch.
    pub fn attach_verified(&self, pid: u32, expected_executable: Option<&Path>) -> Result<()> {
        if pid == 0 || pid == std::process::id() {
            return Err(SidecarError::InvalidConfig(format!(
                "cannot attach invalid or self PID {pid} to ProcessTreeGuard"
            )));
        }

        #[cfg(windows)]
        {
            let guard = self
                .job
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(ref job) = *guard else {
                return Err(SidecarError::InvalidConfig(
                    "ProcessTreeGuard has already been terminated".into(),
                ));
            };
            job.assign_pid(pid, true, expected_executable)?;
        }

        #[cfg(not(windows))]
        {
            let _ = expected_executable;
            if !unix_pid_alive(pid) {
                return Err(SidecarError::InvalidConfig(format!(
                    "PID {pid} exited before ProcessTreeGuard ownership could be established"
                )));
            }
        }

        self.pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pid);
        Ok(())
    }

    /// Remove a `pid` that has already exited cleanly from the tracked set.
    pub fn detach_exited_pid(&self, pid: u32) {
        self.pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&pid);
    }

    /// Snapshot of currently tracked root PIDs.
    pub fn tracked_pids(&self) -> Vec<u32> {
        self.pids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .copied()
            .collect()
    }

    /// Immediately terminate all attached process trees. Idempotent.
    pub fn terminate(&self) -> Result<()> {
        let pids: Vec<u32> = {
            let mut set = self
                .pids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let drained = set.iter().copied().collect();
            set.clear();
            drained
        };

        #[cfg(windows)]
        {
            let job_opt = self
                .job
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(job) = job_opt {
                job.terminate().map_err(SidecarError::Io)?;
            }
            // Fallback sweep for any process that broke out into a nested shell before assignment.
            for pid in pids {
                let _ = terminate_process_tree(pid);
            }
        }

        #[cfg(not(windows))]
        {
            for pid in pids {
                let _ = terminate_process_tree(pid);
            }
        }

        Ok(())
    }
}

impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

/// Entry registered in a [`ManagedSidecarGroup`].
#[derive(Debug, Clone)]
pub struct ManagedSidecarEntry {
    /// Human-readable service name (e.g. `"dcc-buddy"`, `"dcc-mcp-gateway"`).
    pub service: String,
    /// `sidecarkit` control endpoint (`\\.\pipe\{service}-v{major}-ctl` or `.ctl.sock`).
    pub control_endpoint: String,
    /// Optional known root PID of the service.
    pub pid: Option<u32>,
    /// Whether this host owns the sidecar lifecycle (`false` for adopted external services
    /// that must NOT be stopped when the host exits).
    pub owned: bool,
}

/// Summary returned by [`ManagedSidecarGroup::shutdown_all`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupShutdownReport {
    /// Services that acknowledged graceful `AdminCommand::Shutdown`.
    pub graceful_acks: Vec<String>,
    /// Services skipped because `owned == false` (external/shared daemons).
    pub skipped_external: Vec<String>,
    /// Whether the underlying [`ProcessTreeGuard`] tree sweep executed cleanly.
    pub tree_terminated: bool,
}

/// Unified multi-sidecar coordinator combining `sidecarkit` IPC graceful shutdown
/// with OS kernel [`ProcessTreeGuard`] cleanup.
#[derive(Debug)]
pub struct ManagedSidecarGroup {
    tree_guard: ProcessTreeGuard,
    entries: Mutex<Vec<ManagedSidecarEntry>>,
}

impl ManagedSidecarGroup {
    /// Create a new [`ManagedSidecarGroup`] backed by an active [`ProcessTreeGuard`].
    pub fn new() -> Result<Self> {
        Ok(Self {
            tree_guard: ProcessTreeGuard::new()?,
            entries: Mutex::new(Vec::new()),
        })
    }

    /// Access the underlying [`ProcessTreeGuard`] to attach spawned child PIDs.
    pub fn tree_guard(&self) -> &ProcessTreeGuard {
        &self.tree_guard
    }

    /// Register or update a sidecar's control endpoint and ownership flag.
    pub fn register_endpoint(
        &self,
        service: impl Into<String>,
        control_endpoint: impl Into<String>,
        pid: Option<u32>,
        owned: bool,
    ) {
        let service = service.into();
        let control_endpoint = control_endpoint.into();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = entries.iter_mut().find(|e| e.service == service) {
            existing.control_endpoint = control_endpoint;
            existing.pid = pid;
            existing.owned = owned;
        } else {
            entries.push(ManagedSidecarEntry {
                service,
                control_endpoint,
                pid,
                owned,
            });
        }
    }

    /// Remove a service registration by name.
    pub fn unregister(&self, service: &str) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|e| e.service != service);
    }

    /// Snapshot of currently registered sidecar entries.
    pub fn entries(&self) -> Vec<ManagedSidecarEntry> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Shut down all **owned** sidecars gracefully over `ipckit`, wait up to `drain_timeout`
    /// for owned endpoints to drain, and then sweep the [`ProcessTreeGuard`].
    ///
    /// Adopted/external services (`owned == false`) are intentionally left untouched.
    pub fn shutdown_all(
        &self,
        reason: ShutdownReason,
        drain_timeout: Duration,
    ) -> GroupShutdownReport {
        let transport = IpcKitControlTransport::new();
        self.shutdown_all_with(&transport, reason, drain_timeout)
    }

    /// Testable variant of [`Self::shutdown_all`] accepting a custom [`ControlTransport`].
    pub fn shutdown_all_with(
        &self,
        transport: &dyn ControlTransport,
        reason: ShutdownReason,
        drain_timeout: Duration,
    ) -> GroupShutdownReport {
        let entries: Vec<ManagedSidecarEntry> = {
            let mut guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };

        let mut report = GroupShutdownReport::default();
        let io_timeout = Duration::from_millis(300);
        let mut pending_endpoints = Vec::new();

        for entry in entries {
            if !entry.owned {
                report.skipped_external.push(entry.service);
                continue;
            }
            if !entry.control_endpoint.is_empty() {
                if let Ok(true) = transport.request_shutdown(
                    &entry.control_endpoint,
                    reason.clone(),
                    drain_timeout,
                    io_timeout,
                ) {
                    report.graceful_acks.push(entry.service.clone());
                    pending_endpoints.push(entry.control_endpoint);
                }
            }
        }

        if !pending_endpoints.is_empty() && !drain_timeout.is_zero() {
            let deadline = Instant::now() + drain_timeout;
            let probe_timeout = Duration::from_millis(80);
            while Instant::now() < deadline {
                pending_endpoints.retain(|ep| transport.probe(ep, probe_timeout).is_some());
                if pending_endpoints.is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
        }

        report.tree_terminated = self.tree_guard.terminate().is_ok();
        report
    }
}

#[cfg(windows)]
mod win_job {
    use std::ffi::{c_void, OsString};
    use std::io;
    use std::mem::{self, size_of};
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::ptr;

    use crate::error::{Result, SidecarError};

    type Handle = *mut c_void;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0000_0800;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const PROCESS_BASIC_INFORMATION_CLASS: u32 = 0;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const WAIT_TIMEOUT: u32 = 258;

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    struct ProcessBasicInformation {
        exit_status: i32,
        peb_base_address: *mut c_void,
        affinity_mask: usize,
        base_priority: i32,
        unique_process_id: usize,
        inherited_from_unique_process_id: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
        fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn QueryFullProcessImageNameW(
            process: Handle,
            flags: u32,
            executable_name: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn SetInformationJobObject(
            job: Handle,
            information_class: u32,
            information: *const c_void,
            information_length: u32,
        ) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationProcess(
            process: Handle,
            information_class: u32,
            information: *mut c_void,
            information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    struct HandleGuard(Handle);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) struct OwnedJob(HandleGuard);

    // Kernel Job Object handles are thread-safe and synchronized via `ProcessTreeGuard`'s mutex.
    unsafe impl Send for OwnedJob {}
    unsafe impl Sync for OwnedJob {}

    impl OwnedJob {
        pub(super) fn create_kill_on_close() -> io::Result<Self> {
            let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = HandleGuard(raw);

            let mut info: JobObjectExtendedLimitInformation = unsafe { mem::zeroed() };
            info.basic_limit_information.limit_flags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;

            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const JobObjectExtendedLimitInformation).cast(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(job))
        }

        pub(super) fn assign_pid(
            &self,
            pid: u32,
            verify_direct_child: bool,
            expected_executable: Option<&Path>,
        ) -> Result<()> {
            let raw_proc = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION
                        | PROCESS_SET_QUOTA
                        | PROCESS_SYNCHRONIZE
                        | PROCESS_TERMINATE,
                    0,
                    pid,
                )
            };
            if raw_proc.is_null() {
                return Err(SidecarError::Io(io::Error::last_os_error()));
            }
            let proc_handle = HandleGuard(raw_proc);

            let wait_rc = unsafe { WaitForSingleObject(proc_handle.0, 0) };
            if wait_rc != WAIT_TIMEOUT {
                return Err(SidecarError::InvalidConfig(format!(
                    "PID {pid} exited before Job Object ownership could be established"
                )));
            }

            if verify_direct_child {
                let mut basic: ProcessBasicInformation = unsafe { mem::zeroed() };
                let status = unsafe {
                    NtQueryInformationProcess(
                        proc_handle.0,
                        PROCESS_BASIC_INFORMATION_CLASS,
                        (&mut basic as *mut ProcessBasicInformation).cast(),
                        size_of::<ProcessBasicInformation>() as u32,
                        ptr::null_mut(),
                    )
                };
                if status < 0 {
                    return Err(SidecarError::InvalidConfig(format!(
                        "NtQueryInformationProcess failed for PID {pid}: NTSTATUS 0x{:08X}",
                        status as u32
                    )));
                }
                let parent_pid = basic.inherited_from_unique_process_id as u32;
                let self_pid = std::process::id();
                if parent_pid != self_pid {
                    return Err(SidecarError::InvalidConfig(format!(
                        "PID {pid} is not a direct child of host PID {self_pid} (parent PID {parent_pid}); refusing ownership"
                    )));
                }
            }

            if let Some(expected) = expected_executable {
                verify_image(proc_handle.0, pid, expected)?;
            }

            let ok = unsafe { AssignProcessToJobObject(self.0 .0, proc_handle.0) };
            if ok == 0 {
                return Err(SidecarError::Io(io::Error::last_os_error()));
            }
            Ok(())
        }

        pub(super) fn terminate(self) -> io::Result<()> {
            let ok = unsafe { TerminateJobObject(self.0 .0, 1) };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }

    fn verify_image(process: Handle, pid: u32, expected: &Path) -> Result<()> {
        let expected_canon = std::fs::canonicalize(expected).map_err(SidecarError::Io)?;
        let mut buf = vec![0u16; 32_768];
        let mut size = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut size) };
        if ok == 0 {
            return Err(SidecarError::Io(io::Error::last_os_error()));
        }
        let actual_raw = PathBuf::from(OsString::from_wide(&buf[..size as usize]));
        let actual_canon = std::fs::canonicalize(&actual_raw).map_err(SidecarError::Io)?;
        let exp_s = expected_canon.to_string_lossy();
        let act_s = actual_canon.to_string_lossy();
        if !exp_s.eq_ignore_ascii_case(&act_s) {
            return Err(SidecarError::InvalidConfig(format!(
                "PID {pid} executable image {act_s} does not match expected {exp_s}; refusing ownership"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::PeerIdentity;
    use crate::testkit::MockControlTransport;
    use semver::Version;
    use std::collections::BTreeMap;

    fn spawn_test_sleeper() -> (std::process::Child, std::path::PathBuf) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let exe = std::env::var_os("SystemRoot")
                .map(std::path::PathBuf::from)
                .expect("SystemRoot")
                .join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
            let child = Command::new(&exe)
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Start-Sleep -Seconds 60",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(WINDOWS_CREATE_NO_WINDOW)
                .spawn()
                .expect("spawn powershell sleeper");
            (child, exe)
        }
        #[cfg(not(windows))]
        {
            let exe = std::path::PathBuf::from("/bin/sleep");
            let child = Command::new(&exe)
                .arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep");
            (child, exe)
        }
    }

    #[test]
    fn process_tree_guard_terminates_attached_child_without_touching_unattached() {
        let (mut attached, exe) = spawn_test_sleeper();
        let (mut unattached, _) = spawn_test_sleeper();

        let guard = ProcessTreeGuard::new().expect("create ProcessTreeGuard");
        guard
            .attach_verified(attached.id(), Some(&exe))
            .expect("attach verified child");

        assert!(attached.try_wait().unwrap().is_none());
        assert!(unattached.try_wait().unwrap().is_none());

        guard.terminate().expect("terminate guard");

        let deadline = Instant::now() + Duration::from_secs(5);
        while attached.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "attached child survived ProcessTreeGuard::terminate"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        assert!(
            unattached.try_wait().unwrap().is_none(),
            "unattached process must remain alive"
        );
        let _ = unattached.kill();
        let _ = unattached.wait();
    }

    #[cfg(windows)]
    #[test]
    fn process_tree_guard_rejects_wrong_executable_without_killing_child() {
        let (mut child, _) = spawn_test_sleeper();
        let wrong_exe = std::env::current_exe().expect("current test exe");
        let guard = ProcessTreeGuard::new().expect("create guard");

        let err = guard
            .attach_verified(child.id(), Some(&wrong_exe))
            .expect_err("must reject mismatched executable image");
        assert!(
            err.to_string().contains("does not match expected"),
            "unexpected error: {err}"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "rejected process must not be killed"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn managed_sidecar_group_shuts_down_owned_and_skips_external() {
        let peer = PeerIdentity {
            service: "dcc-buddy".into(),
            version: Version::new(0, 2, 2),
            protocol_major: 2,
            protocol_minor: 0,
            pid: 4242,
            exe_path: None,
            exe_hash: None,
            started_at_unix_ms: 0,
            capabilities: Vec::new(),
            extra: BTreeMap::new(),
        };
        let transport = MockControlTransport::with_peer(peer, None);
        let group = ManagedSidecarGroup::new().expect("create group");
        group.register_endpoint("dcc-buddy", r"\\.\pipe\dcc-buddy-v2-ctl", Some(4242), true);
        group.register_endpoint(
            "dcc-mcp-gateway",
            r"\\.\pipe\dcc-mcp-gateway-v1-ctl",
            Some(9999),
            false,
        );

        let report = group.shutdown_all_with(
            &transport,
            ShutdownReason::AdminStop,
            Duration::from_millis(50),
        );
        assert_eq!(report.graceful_acks, vec!["dcc-buddy".to_string()]);
        assert_eq!(report.skipped_external, vec!["dcc-mcp-gateway".to_string()]);
        assert!(report.tree_terminated);
        assert_eq!(
            transport.recorded_shutdowns(),
            vec![ShutdownReason::AdminStop]
        );
    }
}
