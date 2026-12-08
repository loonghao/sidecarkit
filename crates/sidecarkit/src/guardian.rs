//! Guardian keepalive supervisor & thundering-herd-safe `ensure_running`.
//!
//! Key safety invariants:
//! - Children exiting with `0` (clean/idle stop), [`EXIT_EVICTED`] (`42`, evicted by
//!   a newer version), or [`EXIT_CONFIG_ERROR`] (`78`) are **never** restarted.
//! - Unexpected crashes trigger exponential backoff (`initial_backoff` .. `max_backoff`),
//!   resetting after `stable_reset_duration` of healthy uptime, and tripping a circuit
//!   breaker after `max_rapid_restarts` rapid crashes within `rapid_window`.
//! - [`ensure_running`] honors [`crate::test_guard`] suppression by default and uses
//!   a per-generation `spawn.lock` so concurrent clients never spawn duplicate daemons.

use std::collections::VecDeque;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::error::{Result, SidecarError};
use crate::identity::{PeerIdentity, ServiceSpec, EXIT_CONFIG_ERROR, EXIT_EVICTED};
use crate::lock::acquire_spawn_lock;
use crate::test_guard::{evaluate_suppression, SuppressionReport};
use crate::transport::{ControlTransport, IpcKitControlTransport};

/// Configuration for [`GuardianSupervisor`] restart backoff and circuit breaking.
#[derive(Debug, Clone)]
pub struct GuardianConfig {
    /// Initial delay before restarting after the first unexpected crash.
    pub initial_backoff: Duration,
    /// Upper cap for exponential restart backoff.
    pub max_backoff: Duration,
    /// Uptime threshold after which backoff & rapid-crash counters reset.
    pub stable_reset_duration: Duration,
    /// Maximum unexpected crashes allowed within `rapid_window` before tripping.
    pub max_rapid_restarts: usize,
    /// Sliding window for counting rapid consecutive crashes.
    pub rapid_window: Duration,
}

impl Default for GuardianConfig {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_millis(150),
            max_backoff: Duration::from_secs(10),
            stable_reset_duration: Duration::from_secs(60),
            max_rapid_restarts: 5,
            rapid_window: Duration::from_secs(30),
        }
    }
}

/// Decision produced by [`GuardianState::on_child_exit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartDecision {
    /// Child exited cleanly (code 0); stop supervising.
    StopClean,
    /// Child was evicted by a newer version (code `EXIT_EVICTED`); MUST NOT restart.
    StopEvicted,
    /// Child reported fatal config error (code `EXIT_CONFIG_ERROR`); stop supervising.
    StopConfigError,
    /// Rapid-crash circuit breaker tripped; stop supervising to protect host CPU.
    CircuitOpen { rapid_restarts: usize },
    /// Unexpected crash; sleep `delay` then spawn a replacement child.
    Restart { delay: Duration, attempt: u32 },
}

/// Pure, deterministic state machine backing [`GuardianSupervisor`].
#[derive(Debug, Clone)]
pub struct GuardianState {
    config: GuardianConfig,
    consecutive_crashes: u32,
    crash_timestamps: VecDeque<Instant>,
}

impl GuardianState {
    pub fn new(config: GuardianConfig) -> Self {
        Self {
            config,
            consecutive_crashes: 0,
            crash_timestamps: VecDeque::new(),
        }
    }

    /// Record a child process exit with `exit_code`, `uptime`, and wall-clock `now`.
    pub fn on_child_exit(
        &mut self,
        exit_code: Option<i32>,
        uptime: Duration,
        now: Instant,
    ) -> RestartDecision {
        match exit_code {
            Some(0) => return RestartDecision::StopClean,
            Some(EXIT_EVICTED) => return RestartDecision::StopEvicted,
            Some(EXIT_CONFIG_ERROR) => return RestartDecision::StopConfigError,
            _ => {}
        }

        if uptime >= self.config.stable_reset_duration {
            self.consecutive_crashes = 0;
            self.crash_timestamps.clear();
        }

        // Prune timestamps outside the rapid crash window.
        let window = self.config.rapid_window;
        while let Some(&front) = self.crash_timestamps.front() {
            if now.saturating_duration_since(front) > window {
                self.crash_timestamps.pop_front();
            } else {
                break;
            }
        }

        self.crash_timestamps.push_back(now);
        self.consecutive_crashes = self.consecutive_crashes.saturating_add(1);

        if self.crash_timestamps.len() >= self.config.max_rapid_restarts {
            return RestartDecision::CircuitOpen {
                rapid_restarts: self.crash_timestamps.len(),
            };
        }

        let shift = self.consecutive_crashes.saturating_sub(1).min(16);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let delay = self
            .config
            .initial_backoff
            .saturating_mul(factor)
            .min(self.config.max_backoff);

        RestartDecision::Restart {
            delay,
            attempt: self.consecutive_crashes,
        }
    }
}

/// Final reason why [`GuardianSupervisor::run_loop`] terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardianStopReason {
    ChildExitedCleanly,
    EvictedByNewerVersion,
    ConfigError,
    CircuitBreakerTripped { rapid_restarts: usize },
}

/// Lightweight cross-platform keepalive supervisor that spawns and monitors a
/// sidecar worker executable.
pub struct GuardianSupervisor {
    config: GuardianConfig,
    executable: std::path::PathBuf,
    args: Vec<String>,
}

impl GuardianSupervisor {
    pub fn new(executable: impl Into<std::path::PathBuf>, args: Vec<String>) -> Self {
        Self {
            config: GuardianConfig::default(),
            executable: executable.into(),
            args,
        }
    }

    pub fn with_config(mut self, config: GuardianConfig) -> Self {
        self.config = config;
        self
    }

    /// Run the blocking supervision loop until the child exits cleanly, is evicted
    /// by a newer version, or trips the crash circuit breaker.
    pub fn run_loop(&self) -> Result<GuardianStopReason> {
        let mut state = GuardianState::new(self.config.clone());
        loop {
            let started = Instant::now();
            let mut cmd = Command::new(&self.executable);
            cmd.args(&self.args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            configure_silent_command(&mut cmd);

            let mut child = cmd.spawn().map_err(SidecarError::Io)?;
            let status = child.wait().map_err(SidecarError::Io)?;
            let uptime = started.elapsed();

            match state.on_child_exit(status.code(), uptime, Instant::now()) {
                RestartDecision::StopClean => return Ok(GuardianStopReason::ChildExitedCleanly),
                RestartDecision::StopEvicted => {
                    return Ok(GuardianStopReason::EvictedByNewerVersion);
                }
                RestartDecision::StopConfigError => return Ok(GuardianStopReason::ConfigError),
                RestartDecision::CircuitOpen { rapid_restarts } => {
                    return Ok(GuardianStopReason::CircuitBreakerTripped { rapid_restarts });
                }
                RestartDecision::Restart { delay, .. } => {
                    std::thread::sleep(delay);
                }
            }
        }
    }
}

/// Outcome of [`ensure_running`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureOutcome {
    /// Suppressed by [`crate::test_guard`] (CI, unit test runner, `*_DISABLE=1`, etc.).
    Suppressed(SuppressionReport),
    /// A healthy peer was already running and answered the probe.
    AlreadyRunning(PeerIdentity),
    /// Spawned a new sidecar process (with `spawn.lock` serialization) and observed it ready.
    SpawnedAndReady(PeerIdentity),
    /// Spawned a new sidecar process, but it did not answer within `ready_timeout`.
    SpawnedPending,
}

/// Options for [`ensure_running`].
#[derive(Debug, Clone)]
pub struct EnsureOptions {
    /// Arguments passed when spawning `executable` (e.g. `["--guardian"]`).
    pub args: Vec<String>,
    /// Timeout for each liveness probe.
    pub probe_timeout: Duration,
    /// Maximum time to wait for `spawn.lock`.
    pub spawn_lock_timeout: Duration,
    /// Maximum time to wait for the newly spawned sidecar to answer `Ping`/`Identity`.
    /// Set to `Duration::ZERO` for fire-and-forget non-blocking spawn.
    pub ready_timeout: Duration,
    /// When `false`, skips [`crate::test_guard`] check (only for explicit force callers).
    pub respect_test_guard: bool,
}

impl Default for EnsureOptions {
    fn default() -> Self {
        Self {
            args: Vec::new(),
            probe_timeout: Duration::from_millis(120),
            spawn_lock_timeout: Duration::from_secs(2),
            ready_timeout: Duration::from_millis(1500),
            respect_test_guard: true,
        }
    }
}

/// Ensure a sidecar matching `spec` is running, spawning `executable` silently
/// under a `spawn.lock` if no peer is reachable.
///
/// Automatically returns [`EnsureOutcome::Suppressed`] in unit tests, CI, or
/// headless sessions unless overridden via `SIDECARKIT_MODE=force` or
/// `{ENV_PREFIX}_MODE=force`.
pub fn ensure_running(
    spec: &ServiceSpec,
    executable: &Path,
    options: &EnsureOptions,
) -> Result<EnsureOutcome> {
    if options.respect_test_guard {
        let report = evaluate_suppression(spec.env_prefix.as_deref());
        if !report.allow_auto_spawn {
            return Ok(EnsureOutcome::Suppressed(report));
        }
    }

    let layout = spec.layout();
    let transport = IpcKitControlTransport::new();

    // Fast path: already running.
    if let Some(peer) = transport.probe(&layout.control_endpoint, options.probe_timeout) {
        return Ok(EnsureOutcome::AlreadyRunning(peer));
    }

    // Serialize concurrent client spawns with `spawn.lock`.
    let _spawn_guard = acquire_spawn_lock(&layout, options.spawn_lock_timeout)?;

    // Double-checked probe after acquiring `spawn.lock`.
    if let Some(peer) = transport.probe(&layout.control_endpoint, options.probe_timeout) {
        return Ok(EnsureOutcome::AlreadyRunning(peer));
    }

    spawn_detached_silent(executable, &options.args)?;

    if options.ready_timeout.is_zero() {
        return Ok(EnsureOutcome::SpawnedPending);
    }

    let deadline = Instant::now() + options.ready_timeout;
    while Instant::now() < deadline {
        if let Some(peer) = transport.probe(&layout.control_endpoint, options.probe_timeout) {
            return Ok(EnsureOutcome::SpawnedAndReady(peer));
        }
        std::thread::sleep(Duration::from_millis(35));
    }

    Ok(EnsureOutcome::SpawnedPending)
}

/// Spawn `executable` completely detached with no console window on Windows.
pub fn spawn_detached_silent(executable: &Path, args: &[String]) -> Result<()> {
    let mut cmd = Command::new(executable);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_detached_silent_command(&mut cmd);
    cmd.spawn().map_err(SidecarError::Io)?;
    Ok(())
}

#[cfg(windows)]
fn configure_silent_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_silent_command(_cmd: &mut Command) {}

#[cfg(windows)]
fn configure_detached_silent_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(not(windows))]
fn configure_detached_silent_command(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guardian_never_restarts_evicted_or_clean_child() {
        let mut st = GuardianState::new(GuardianConfig::default());
        let now = Instant::now();
        assert_eq!(
            st.on_child_exit(Some(EXIT_EVICTED), Duration::from_secs(5), now),
            RestartDecision::StopEvicted
        );
        assert_eq!(
            st.on_child_exit(Some(0), Duration::from_secs(5), now),
            RestartDecision::StopClean
        );
        assert_eq!(
            st.on_child_exit(Some(EXIT_CONFIG_ERROR), Duration::from_secs(1), now),
            RestartDecision::StopConfigError
        );
    }

    #[test]
    fn guardian_exponential_backoff_resets_after_stable_uptime_and_trips_circuit() {
        let cfg = GuardianConfig {
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_millis(400),
            stable_reset_duration: Duration::from_secs(60),
            max_rapid_restarts: 4,
            rapid_window: Duration::from_secs(30),
        };
        let mut st = GuardianState::new(cfg);
        let t0 = Instant::now();

        assert_eq!(
            st.on_child_exit(Some(1), Duration::from_secs(1), t0),
            RestartDecision::Restart {
                delay: Duration::from_millis(100),
                attempt: 1
            }
        );
        assert_eq!(
            st.on_child_exit(Some(1), Duration::from_secs(1), t0 + Duration::from_secs(1)),
            RestartDecision::Restart {
                delay: Duration::from_millis(200),
                attempt: 2
            }
        );
        // Stable uptime resets backoff back to initial_backoff!
        assert_eq!(
            st.on_child_exit(
                Some(1),
                Duration::from_secs(65),
                t0 + Duration::from_secs(70)
            ),
            RestartDecision::Restart {
                delay: Duration::from_millis(100),
                attempt: 1
            }
        );
        // Rapid crashes trip circuit breaker on the 4th crash inside rapid_window.
        let t1 = t0 + Duration::from_secs(71);
        assert!(matches!(
            st.on_child_exit(Some(1), Duration::from_millis(50), t1),
            RestartDecision::Restart { .. }
        ));
        assert!(matches!(
            st.on_child_exit(
                Some(1),
                Duration::from_millis(50),
                t1 + Duration::from_secs(1)
            ),
            RestartDecision::Restart { .. }
        ));
        assert_eq!(
            st.on_child_exit(
                Some(1),
                Duration::from_millis(50),
                t1 + Duration::from_secs(2)
            ),
            RestartDecision::CircuitOpen { rapid_restarts: 4 }
        );
    }
}
