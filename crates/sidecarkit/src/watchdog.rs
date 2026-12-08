//! Child-side owner/parent PID watchdog, lock-free idle reaper, and daemon-side
//! dead-PID lease tracker.
//!
//! Complements [`crate::process_tree::ProcessTreeGuard`] (parent-side cleanup):
//! - [`OwnerWatchdog`] runs *inside* a stdio MCP server or per-DCC sidecar and
//!   triggers a [`ShutdownSignal`] the moment its parent IDE/Agent/DCC process
//!   exits — eliminating leaked orphan `mcp-server` processes even when the
//!   external launcher crashed without closing stdin or using a Job Object.
//! - [`IdleReaper`] provides a lock-free `< 2 ns` `touch()` activity tracker
//!   that triggers [`ShutdownReason::IdleTimeout`] after prolonged inactivity.
//! - [`PidLeaseTracker`] lets single-instance daemons (`dcc-cua host`,
//!   `dcc-buddy-daemon`, `dcc-mcp-server gateway`) track active client PIDs and
//!   reap ghost sessions belonging to crashed clients.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::identity::ShutdownReason;
use crate::transport::{ShutdownFuture, ShutdownSignal};

/// Check whether OS process `pid` is currently alive.
///
/// - On Windows: opens `SYNCHRONIZE` handle and checks `WaitForSingleObject(h, 0) == WAIT_TIMEOUT`.
/// - On Unix: calls POSIX `kill(pid, 0)` (alive if `0` or `EPERM`).
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }

    #[cfg(windows)]
    {
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const WAIT_TIMEOUT: u32 = 0x0000_0102;
        type Handle = *mut std::ffi::c_void;

        extern "system" {
            fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
            fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
            fn CloseHandle(handle: Handle) -> i32;
        }

        unsafe {
            let handle = OpenProcess(SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                return false;
            }
            let wait = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            wait == WAIT_TIMEOUT
        }
    }

    #[cfg(not(windows))]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        let rc = unsafe { kill(pid_i32, 0) };
        if rc == 0 {
            return true;
        }
        // EPERM (1) means the process exists but belongs to another user.
        std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
}

/// Resolve the parent process ID (PPID) of the current process.
///
/// Returns `None` if the parent PID cannot be determined or is `<= 1` (reparented to init).
pub fn current_parent_pid() -> Option<u32> {
    #[cfg(not(windows))]
    {
        extern "C" {
            fn getppid() -> i32;
        }
        let ppid = unsafe { getppid() };
        (ppid > 1).then_some(ppid as u32)
    }

    #[cfg(windows)]
    {
        windows_current_parent_pid()
    }
}

#[cfg(windows)]
fn windows_current_parent_pid() -> Option<u32> {
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const MAX_PATH: usize = 260;
    type Handle = *mut std::ffi::c_void;
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; MAX_PATH],
    }

    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    let me = std::process::id();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry = ProcessEntry32W {
            dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0u16; MAX_PATH],
        };
        let mut parent = None;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if entry.th32_process_id == me {
                    if entry.th32_parent_process_id > 0 {
                        parent = Some(entry.th32_parent_process_id);
                    }
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        parent
    }
}

/// Watches an owner/parent PID and triggers a [`ShutdownSignal`] (and optional
/// callback) the moment that process exits.
///
/// - On Windows: waits on the kernel process handle (`WaitForSingleObject` with
///   short bounded intervals so `Drop` cancels cleanly) — effectively 0% CPU.
/// - On Unix: polls `is_pid_alive` at `poll_interval` (default `200ms`).
pub struct OwnerWatchdog {
    owner_pid: u32,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl OwnerWatchdog {
    /// Start watching `owner_pid` and trigger `signal` with
    /// [`ShutdownReason::OwnerExited`] when `owner_pid` terminates.
    pub fn watch_pid(owner_pid: u32, signal: ShutdownSignal) -> Self {
        Self::watch_pid_with_callback(owner_pid, signal, Duration::from_millis(200), None)
    }

    /// Start watching the current process's parent PID (PPID).
    ///
    /// Returns `None` if PPID cannot be resolved (e.g. already reparented to init).
    pub fn watch_parent(signal: ShutdownSignal) -> Option<Self> {
        let ppid = current_parent_pid()?;
        Some(Self::watch_pid(ppid, signal))
    }

    /// Start watching `owner_pid` with a custom `poll_interval` and optional `on_exit` hook.
    pub fn watch_pid_with_callback(
        owner_pid: u32,
        signal: ShutdownSignal,
        poll_interval: Duration,
        on_exit: Option<Box<dyn FnOnce(u32) + Send + 'static>>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let interval = poll_interval.max(Duration::from_millis(10));

        let handle = thread::Builder::new()
            .name(format!("sidecarkit-owner-{owner_pid}"))
            .spawn(move || {
                wait_for_pid_exit(owner_pid, &stop_bg, interval);
                if !stop_bg.load(Ordering::Acquire) {
                    signal.trigger(ShutdownReason::OwnerExited { owner_pid });
                    if let Some(cb) = on_exit {
                        cb(owner_pid);
                    }
                }
            })
            .ok();

        Self {
            owner_pid,
            stop,
            handle,
        }
    }

    /// The watched owner/parent PID.
    pub fn owner_pid(&self) -> u32 {
        self.owner_pid
    }

    /// Cancel the watchdog without triggering shutdown.
    pub fn cancel(mut self) {
        self.cancel_inner();
    }

    fn cancel_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for OwnerWatchdog {
    fn drop(&mut self) {
        self.cancel_inner();
    }
}

fn env_flag_truthy(key: &str) -> bool {
    std::env::var(key)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

type ParentExitHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// High-level parent-process watchdog returned by [`watch_parent`].
///
/// Automatically resolves the current parent PID and respects
/// `{ENV_PREFIX}_DISABLE_OWNER_WATCHDOG=1` and `SIDECARKIT_DISABLE_OWNER_WATCHDOG=1`.
/// Dropping this handle cancels the background watcher thread cleanly.
pub struct ParentWatch {
    signal: ShutdownSignal,
    exit_hook: ParentExitHook,
    watchdog: Option<OwnerWatchdog>,
}

impl ParentWatch {
    /// Returns `true` if a parent PID is actively being watched.
    pub fn is_active(&self) -> bool {
        self.watchdog.is_some()
    }

    /// Returns `true` once the watched parent process has exited.
    pub fn is_exited(&self) -> bool {
        self.signal.is_triggered()
    }

    /// Underlying [`ShutdownSignal`] triggered when the parent exits.
    pub fn signal(&self) -> ShutdownSignal {
        self.signal.clone()
    }

    /// Async `Future` that resolves once the watched parent exits.
    ///
    /// If the watch is inactive (disabled via env or no parent PID), this future
    /// remains pending forever so it is safe to use unconditionally in `tokio::select!`.
    pub fn exited(&self) -> ShutdownFuture {
        self.signal.wait()
    }

    /// Register a one-shot callback invoked on the watchdog thread when the parent dies.
    pub fn on_exit<F>(self, f: F) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        if self.signal.is_triggered() {
            f();
            return self;
        }
        if let Ok(mut guard) = self.exit_hook.lock() {
            *guard = Some(Box::new(f));
        }
        self
    }

    /// Automatically call `std::process::exit(exit_code)` when the parent process dies.
    pub fn exit_on_death(self, exit_code: i32) -> Self {
        self.on_exit(move || std::process::exit(exit_code))
    }
}

/// One-line anti-orphan guard: watches the current process's parent PID and
/// fires [`ParentWatch::exited`] as soon as the parent exits.
///
/// Respects `{env_prefix}_DISABLE_OWNER_WATCHDOG=1` (when `env_prefix` is non-empty)
/// and `SIDECARKIT_DISABLE_OWNER_WATCHDOG=1`.
pub fn watch_parent(env_prefix: &str) -> ParentWatch {
    let signal = ShutdownSignal::new();
    let exit_hook: ParentExitHook = Arc::new(Mutex::new(None));

    let disabled = env_flag_truthy("SIDECARKIT_DISABLE_OWNER_WATCHDOG")
        || (!env_prefix.trim().is_empty()
            && env_flag_truthy(&format!("{}_DISABLE_OWNER_WATCHDOG", env_prefix.trim())));

    let watchdog = if disabled {
        None
    } else {
        current_parent_pid().map(|ppid| {
            let hook = Arc::clone(&exit_hook);
            OwnerWatchdog::watch_pid_with_callback(
                ppid,
                signal.clone(),
                Duration::from_millis(200),
                Some(Box::new(move |_| {
                    if let Ok(mut guard) = hook.lock() {
                        if let Some(cb) = guard.take() {
                            cb();
                        }
                    }
                })),
            )
        })
    };

    ParentWatch {
        signal,
        exit_hook,
        watchdog,
    }
}

#[cfg(windows)]
fn wait_for_pid_exit(owner_pid: u32, stop: &AtomicBool, poll_interval: Duration) {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_TIMEOUT: u32 = 0x0000_0102;
    type Handle = *mut std::ffi::c_void;

    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    let step_ms = poll_interval.as_millis().clamp(10, 500) as u32;
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, owner_pid);
        if handle.is_null() {
            return;
        }
        while !stop.load(Ordering::Acquire) {
            if WaitForSingleObject(handle, step_ms) != WAIT_TIMEOUT {
                break;
            }
        }
        CloseHandle(handle);
    }
}

#[cfg(not(windows))]
fn wait_for_pid_exit(owner_pid: u32, stop: &AtomicBool, poll_interval: Duration) {
    while !stop.load(Ordering::Acquire) {
        if !is_pid_alive(owner_pid) {
            return;
        }
        thread::sleep(poll_interval);
    }
}

/// Lock-free activity handle cloned onto hot request paths (`< 2 ns` `touch()`).
#[derive(Debug, Clone)]
pub struct IdleTouchHandle {
    origin: Instant,
    last_activity_ms: Arc<AtomicU64>,
}

impl IdleTouchHandle {
    /// Record activity now (lock-free relaxed atomic store).
    #[inline]
    pub fn touch(&self) {
        let elapsed_ms = self.origin.elapsed().as_millis() as u64;
        self.last_activity_ms.store(elapsed_ms, Ordering::Relaxed);
    }

    /// Elapsed duration since the most recent [`Self::touch`] (or creation).
    #[inline]
    pub fn idle_duration(&self) -> Duration {
        let now_ms = self.origin.elapsed().as_millis() as u64;
        let last_ms = self.last_activity_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }
}

/// Background idle monitor that triggers [`ShutdownReason::IdleTimeout`] on a
/// [`ShutdownSignal`] when no [`IdleTouchHandle::touch`] occurs for `idle_timeout`.
pub struct IdleReaper {
    touch: IdleTouchHandle,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl IdleReaper {
    /// Start an idle reaper that triggers `signal` after `idle_timeout` of inactivity.
    pub fn start(idle_timeout: Duration, signal: ShutdownSignal) -> Self {
        let check_interval =
            (idle_timeout / 4).clamp(Duration::from_millis(20), Duration::from_secs(1));
        Self::start_with_interval(idle_timeout, check_interval, signal)
    }

    /// Start an idle reaper with an explicit `check_interval`.
    pub fn start_with_interval(
        idle_timeout: Duration,
        check_interval: Duration,
        signal: ShutdownSignal,
    ) -> Self {
        let touch = IdleTouchHandle {
            origin: Instant::now(),
            last_activity_ms: Arc::new(AtomicU64::new(0)),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let touch_bg = touch.clone();
        let stop_bg = Arc::clone(&stop);
        let step = check_interval.max(Duration::from_millis(10));

        let handle = thread::Builder::new()
            .name("sidecarkit-idle-reaper".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    if touch_bg.idle_duration() >= idle_timeout {
                        signal.trigger(ShutdownReason::IdleTimeout);
                        break;
                    }
                    thread::sleep(step);
                }
            })
            .ok();

        Self {
            touch,
            stop,
            handle,
        }
    }

    /// Record activity now.
    #[inline]
    pub fn touch(&self) {
        self.touch.touch();
    }

    /// Obtain a cheap cloneable [`IdleTouchHandle`] to pass into RPC handlers.
    pub fn touch_handle(&self) -> IdleTouchHandle {
        self.touch.clone()
    }

    /// Stop the idle reaper without triggering shutdown.
    pub fn cancel(mut self) {
        self.cancel_inner();
    }

    fn cancel_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for IdleReaper {
    fn drop(&mut self) {
        self.cancel_inner();
    }
}

/// Daemon-side registry mapping client OS PIDs to their owned session/agent IDs,
/// allowing single-instance daemons to reap ghost sessions when a client crashes.
#[derive(Debug, Default)]
pub struct PidLeaseTracker {
    leases: Mutex<BTreeMap<u32, BTreeSet<String>>>,
}

impl PidLeaseTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Associate `session_id` with `client_pid`.
    pub fn register(&self, client_pid: u32, session_id: impl Into<String>) {
        if client_pid == 0 {
            return;
        }
        if let Ok(mut map) = self.leases.lock() {
            map.entry(client_pid).or_default().insert(session_id.into());
        }
    }

    /// Remove a single `session_id` from `client_pid`.
    pub fn unregister(&self, client_pid: u32, session_id: &str) {
        if let Ok(mut map) = self.leases.lock() {
            if let Some(set) = map.get_mut(&client_pid) {
                set.remove(session_id);
                if set.is_empty() {
                    map.remove(&client_pid);
                }
            }
        }
    }

    /// Reap all tracked PIDs that are no longer alive according to [`is_pid_alive`],
    /// returning the list of `(dead_pid, orphaned_session_ids)`.
    pub fn reap_dead_pids(&self) -> Vec<(u32, Vec<String>)> {
        self.reap_with(is_pid_alive)
    }

    /// Deterministic testable variant of [`Self::reap_dead_pids`].
    pub fn reap_with<F>(&self, mut alive: F) -> Vec<(u32, Vec<String>)>
    where
        F: FnMut(u32) -> bool,
    {
        let Ok(mut map) = self.leases.lock() else {
            return Vec::new();
        };
        let dead_pids: Vec<u32> = map.keys().copied().filter(|&pid| !alive(pid)).collect();
        let mut reaped = Vec::with_capacity(dead_pids.len());
        for pid in dead_pids {
            if let Some(sessions) = map.remove(&pid) {
                reaped.push((pid, sessions.into_iter().collect()));
            }
        }
        reaped
    }

    /// Count of currently tracked live client PIDs.
    pub fn tracked_pid_count(&self) -> usize {
        self.leases.lock().map(|m| m.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn current_process_is_alive_and_parent_pid_resolves() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
        // Inside cargo test, our parent is cargo / test runner (pid > 1).
        assert!(current_parent_pid().is_some());
    }

    #[test]
    fn owner_watchdog_triggers_shutdown_when_watched_process_exits() {
        let mut child = if cfg!(windows) {
            Command::new("cmd")
                .args(["/C", "ping -n 2 127.0.0.1 > nul"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn short-lived windows child")
        } else {
            Command::new("sh")
                .args(["-c", "sleep 0.15"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn short-lived unix child")
        };

        let child_pid = child.id();
        let sig = ShutdownSignal::new();
        let _dog = OwnerWatchdog::watch_pid_with_callback(
            child_pid,
            sig.clone(),
            Duration::from_millis(20),
            None,
        );

        let _ = child.wait();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !sig.is_triggered() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }

        assert!(
            sig.is_triggered(),
            "OwnerWatchdog must trigger after owner exits"
        );
        assert_eq!(
            sig.reason(),
            Some(ShutdownReason::OwnerExited {
                owner_pid: child_pid
            })
        );
    }

    #[test]
    fn idle_reaper_resets_on_touch_and_triggers_after_timeout() {
        let sig = ShutdownSignal::new();
        let reaper = IdleReaper::start_with_interval(
            Duration::from_millis(120),
            Duration::from_millis(15),
            sig.clone(),
        );
        let handle = reaper.touch_handle();

        // Keep touching for ~100ms; must NOT trigger yet.
        for _ in 0..3 {
            thread::sleep(Duration::from_millis(35));
            handle.touch();
            assert!(!sig.is_triggered());
        }

        // Stop touching -> must trigger IdleTimeout within ~300ms.
        let deadline = Instant::now() + Duration::from_secs(1);
        while !sig.is_triggered() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(sig.is_triggered());
        assert_eq!(sig.reason(), Some(ShutdownReason::IdleTimeout));
    }

    #[test]
    fn pid_lease_tracker_reaps_only_dead_pids() {
        let tracker = PidLeaseTracker::new();
        tracker.register(1001, "agent-maya");
        tracker.register(1001, "agent-rig");
        tracker.register(2002, "agent-chrome");
        assert_eq!(tracker.tracked_pid_count(), 2);

        let reaped = tracker.reap_with(|pid| pid == 2002);
        assert_eq!(
            reaped,
            vec![(1001, vec!["agent-maya".into(), "agent-rig".into()])]
        );
        assert_eq!(tracker.tracked_pid_count(), 1);
    }
}
