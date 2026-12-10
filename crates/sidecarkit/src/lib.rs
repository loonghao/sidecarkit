//! # sidecarkit
//!
//! Cross-platform local sidecar/daemon lifecycle SDK built on [`ipckit`].
//!
//! Designed for local desktop daemons and tool sidecars (`dcc-buddy`,
//! `dcc-mcp-server`, `dcc-cua`, IDE language helpers, local asset indexers):
//!
//! - **Protocol-major isolation** ([`identity::EndpointLayout`]): embeds `v{major}`
//!   into IPC endpoints, lock files, and metadata so incompatible protocol
//!   generations (`v1` vs `v2`) coexist safely without colliding or evicting one another.
//! - **Version-aware single instance & higher-version eviction** ([`election`]):
//!   SemVer arbitration where lower versions yield cleanly, identical versions
//!   adopt, and strictly higher versions gracefully evict older peers (with
//!   anti-flapping cooldown and optional zombie fallback).
//! - **Guardian keepalive supervisor** ([`guardian`]): exponential backoff,
//!   crash-loop circuit breaker, `EXIT_EVICTED (42)` non-resurrection semantics,
//!   and thundering-herd-safe [`guardian::ensure_running`].
//! - **Test/CI/headless auto-suppression** ([`test_guard`]): zero-config detection
//!   of `CI`, `pytest`, `cargo test`, `playwright`, `vitest`, `jest`, and headless
//!   OS sessions, overridable via `SIDECARKIT_MODE=force` or `{PREFIX}_MODE=force`.
//! - **Safe self-update primitives** ([`self_update`]): release manifest matching,
//!   pure-Rust SHA-256 verification, cross-platform atomic binary swap
//!   (`.exe -> .exe.old` on Windows), and instant rollback.
//! - **Deterministic testkit** ([`testkit`]): in-memory transport & process
//!   terminator mocks for zero-flakiness downstream unit tests.

pub mod auto_update;
pub mod election;
pub mod error;
pub mod guardian;
pub mod identity;
pub mod lock;
pub mod process_tree;
pub mod self_update;
pub mod test_guard;
pub mod testkit;
pub mod transport;
pub mod watchdog;

#[cfg(feature = "http-update")]
pub use auto_update::HttpArtifactDownloader;
pub use auto_update::{
    apply_verify_and_takeover, apply_verify_and_takeover_with, current_target_triple,
    parse_sha256_for_asset, ArtifactDownloader, AutoUpdateConfig, AutoUpdateNotice,
    AutoUpdateOutcome, AutoUpdater, BinaryVerifier, ProcessBinaryVerifier, ReleaseSource,
    ENV_NO_AUTO_UPDATE,
};
pub use election::{
    compare_peers, elect_single_instance, elect_single_instance_with, ElectionOutcome,
    ElectionPolicy, OsProcessTerminator, PeerComparison, ProcessTerminator,
};
pub use error::{Result, SidecarError};
pub use guardian::{
    ensure_running, spawn_detached_silent, EnsureOptions, EnsureOutcome, Guardian, GuardianConfig,
    GuardianState, GuardianStopReason, RestartDecision,
};
pub use identity::{
    default_runtime_dir, AdminCommand, AdminReply, EndpointLayout, LeaseRecord, PeerIdentity,
    ServiceSpec, ShutdownReason, EXIT_CONFIG_ERROR, EXIT_EVICTED,
};
pub use lock::{
    acquire_instance_lock_with_timeout, acquire_spawn_lock, read_lease_record,
    try_acquire_instance_lock, write_lease_record, InstanceLockGuard, SpawnLockGuard,
};
pub use process_tree::{
    terminate_process_tree, GroupShutdownReport, ManagedSidecarEntry, ManagedSidecarGroup,
    ProcessTreeGuard, WINDOWS_CREATE_BREAKAWAY_FROM_JOB, WINDOWS_CREATE_NO_WINDOW,
};
#[cfg(feature = "http-update")]
pub use self_update::{download_and_apply_artifact, fetch_manifest};
pub use self_update::{
    sha256_bytes, sha256_file, AtomicBinarySwap, ReleaseArtifact, ReleaseChannel, ReleaseManifest,
    SwapReceipt,
};
pub use test_guard::{
    can_auto_spawn, clear_suppression_cache, evaluate_suppression, evaluate_suppression_with,
    is_suppressed, suppression_report, EnvSource, MapEnv, ProcessEnv, SidecarMode,
    SuppressionReason, SuppressionReport,
};
pub use transport::{
    ControlServer, ControlTransport, IpcKitControlTransport, ShutdownFuture, ShutdownSignal,
    WakeupCallback,
};
pub use watchdog::{
    current_parent_pid, is_pid_alive, watch_parent, IdleReaper, IdleTouchHandle, OwnerWatchdog,
    ParentWatch, PidLeaseTracker,
};

/// Best-effort one-line cleanup of any leftover `.old` self-update binary next to
/// the currently running executable.
pub fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = AtomicBinarySwap::cleanup_old(&exe);
    }
}

/// High-level bootstrap outcome for a sidecar daemon process using [`SidecarRuntime::start`].
pub enum BootstrapOutcome {
    /// This process won election (or evicted an older version) and its control plane is live.
    Running(Box<SidecarRuntime>),
    /// An identical version is already running; caller should exit `0`.
    Adopted(PeerIdentity),
    /// A strictly newer version is already running; caller MUST exit [`EXIT_EVICTED`] or `0`.
    YieldToNewer(PeerIdentity),
}

/// Active sidecar ownership handle holding both the OS exclusive instance lock
/// and the live [`ControlServer`] answering `Ping`, `Identity`, and `Shutdown`.
pub struct SidecarRuntime {
    spec: ServiceSpec,
    layout: EndpointLayout,
    lease: LeaseRecord,
    evicted_peer: Option<PeerIdentity>,
    _lock_guard: InstanceLockGuard,
    control_server: ControlServer,
}

impl SidecarRuntime {
    /// Perform single-instance election (including higher-version eviction if
    /// needed), clean up any leftover `.old` self-update binary, and start the
    /// `ipckit` control-plane server.
    pub fn start(spec: ServiceSpec, policy: &ElectionPolicy) -> Result<BootstrapOutcome> {
        Self::start_with_wakeup(spec, policy, None)
    }

    /// Perform single-instance election and start the control server with an optional
    /// [`WakeupCallback`] invoked whenever an adopted second instance sends `Wakeup`.
    pub fn start_with_wakeup(
        spec: ServiceSpec,
        policy: &ElectionPolicy,
        on_wakeup: Option<WakeupCallback>,
    ) -> Result<BootstrapOutcome> {
        if let Ok(exe) = std::env::current_exe() {
            let _ = AtomicBinarySwap::cleanup_old(&exe);
        }

        match elect_single_instance(&spec, policy)? {
            ElectionOutcome::Adopted(peer) => Ok(BootstrapOutcome::Adopted(peer)),
            ElectionOutcome::YieldToNewer(peer) => Ok(BootstrapOutcome::YieldToNewer(peer)),
            ElectionOutcome::Acquired {
                guard,
                layout,
                lease,
            } => {
                let signal = ShutdownSignal::new();
                let control_server = ControlServer::start_with_wakeup(
                    &layout.control_endpoint,
                    lease.identity.clone(),
                    signal,
                    on_wakeup,
                )?;
                Ok(BootstrapOutcome::Running(Box::new(Self {
                    spec,
                    layout,
                    lease,
                    evicted_peer: None,
                    _lock_guard: guard,
                    control_server,
                })))
            }
            ElectionOutcome::TookOver {
                guard,
                layout,
                lease,
                evicted,
                ..
            } => {
                let signal = ShutdownSignal::new();
                let control_server = ControlServer::start_with_wakeup(
                    &layout.control_endpoint,
                    lease.identity.clone(),
                    signal,
                    on_wakeup,
                )?;
                Ok(BootstrapOutcome::Running(Box::new(Self {
                    spec,
                    layout,
                    lease,
                    evicted_peer: Some(evicted),
                    _lock_guard: guard,
                    control_server,
                })))
            }
        }
    }

    /// The [`ServiceSpec`] for this running sidecar.
    pub fn spec(&self) -> &ServiceSpec {
        &self.spec
    }

    /// Active [`EndpointLayout`] (primary endpoint, control endpoint, lock/meta paths).
    pub fn layout(&self) -> &EndpointLayout {
        &self.layout
    }

    /// Current persisted [`LeaseRecord`].
    pub fn lease(&self) -> &LeaseRecord {
        &self.lease
    }

    /// If this process took over from an older version, returns that evicted peer's identity.
    pub fn evicted_peer(&self) -> Option<&PeerIdentity> {
        self.evicted_peer.as_ref()
    }

    /// Shutdown signal that triggers when a newer version or operator sends `Shutdown`.
    pub fn shutdown_signal(&self) -> ShutdownSignal {
        self.control_server.shutdown_signal()
    }

    /// Async `Future` that resolves when a newer version evicts this sidecar or an
    /// operator sends `Shutdown`.
    pub fn shutdown(&self) -> ShutdownFuture {
        self.control_server.shutdown_signal().wait()
    }

    /// Recommended exit code after [`ShutdownSignal::is_triggered`] becomes `true`.
    ///
    /// Returns [`EXIT_EVICTED`] (`42`) when evicted by a newer version so a
    /// [`Guardian`] will NOT resurrect the older daemon.
    pub fn recommended_exit_code(&self) -> i32 {
        self.control_server
            .shutdown_signal()
            .recommended_exit_code()
    }

    /// Cloneable `'static` context handle for passing into `async move` closures.
    pub fn context(&self) -> SidecarContext {
        SidecarContext {
            spec: self.spec.clone(),
            layout: self.layout.clone(),
            lease: Some(self.lease.clone()),
            evicted_peer: self.evicted_peer.clone(),
            shutdown: self.control_server.shutdown_signal(),
        }
    }
}

/// Owned, `'static`, cheaply cloneable context passed to [`Sidecar::run`] and
/// [`Sidecar::run_async`] callbacks.
#[derive(Debug, Clone)]
pub struct SidecarContext {
    spec: ServiceSpec,
    layout: EndpointLayout,
    lease: Option<LeaseRecord>,
    evicted_peer: Option<PeerIdentity>,
    shutdown: ShutdownSignal,
}

impl SidecarContext {
    /// The [`ServiceSpec`] for this running sidecar.
    pub fn spec(&self) -> &ServiceSpec {
        &self.spec
    }

    /// Active [`EndpointLayout`] (primary endpoint, control endpoint, lock/meta paths).
    pub fn layout(&self) -> &EndpointLayout {
        &self.layout
    }

    /// Current persisted [`LeaseRecord`], if the control plane started cleanly.
    pub fn lease(&self) -> Option<&LeaseRecord> {
        self.lease.as_ref()
    }

    /// If this process evicted an older version during startup, returns that peer's identity.
    pub fn evicted_peer(&self) -> Option<&PeerIdentity> {
        self.evicted_peer.as_ref()
    }

    /// Shutdown signal that triggers when a newer version or operator sends `Shutdown`.
    pub fn shutdown_signal(&self) -> ShutdownSignal {
        self.shutdown.clone()
    }

    /// Async `Future` that resolves with [`ShutdownReason`] on eviction or admin stop.
    pub fn shutdown(&self) -> ShutdownFuture {
        self.shutdown.wait()
    }

    /// Recommended exit code (`EXIT_EVICTED = 42` if evicted, `0` otherwise).
    pub fn recommended_exit_code(&self) -> i32 {
        self.shutdown.recommended_exit_code()
    }
}

/// Return type accepted by [`Sidecar::run`] and [`Sidecar::run_async`] callbacks.
pub trait SidecarExitCode {
    fn into_exit_code(self) -> i32;
}

impl SidecarExitCode for () {
    fn into_exit_code(self) -> i32 {
        0
    }
}

impl SidecarExitCode for i32 {
    fn into_exit_code(self) -> i32 {
        self
    }
}

/// High-level two-line daemon lifecycle builder.
///
/// Handles `.old` binary cleanup, single-instance lock + SemVer higher-version
/// eviction, lower-version `YieldToNewer` (`EXIT_EVICTED = 42`), live control
/// server, and eviction exit-code propagation automatically.
///
/// ```rust,no_run
/// # async fn example() -> i32 {
/// sidecarkit::Sidecar::new("agent-buddy", env!("CARGO_PKG_VERSION"), 2)
///     .run_async(|ctx| async move {
///         // Wait for eviction or admin shutdown with zero boilerplate:
///         let _reason = ctx.shutdown().await;
///     })
///     .await
/// # }
/// ```
pub struct Sidecar {
    name: String,
    version: String,
    protocol_major: u32,
    env_prefix: Option<String>,
    runtime_dir: Option<std::path::PathBuf>,
    policy: ElectionPolicy,
    on_wakeup: Option<WakeupCallback>,
}

impl Sidecar {
    /// Create a new [`Sidecar`] lifecycle builder for `name` at `version` (SemVer)
    /// and `protocol_major`.
    pub fn new(name: impl Into<String>, version: impl Into<String>, protocol_major: u32) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            protocol_major,
            env_prefix: None,
            runtime_dir: None,
            policy: ElectionPolicy::default(),
            on_wakeup: None,
        }
    }

    /// Set the environment-variable prefix (e.g. `"AGENT_BUDDY"`).
    pub fn env_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.env_prefix = Some(prefix.into());
        self
    }

    /// Override the runtime directory for locks and lease metadata.
    pub fn runtime_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.runtime_dir = Some(dir.into());
        self
    }

    /// Override the [`ElectionPolicy`].
    pub fn policy(mut self, policy: ElectionPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Register a [`WakeupCallback`] invoked when an adopted second instance sends `Wakeup`.
    pub fn on_wakeup(mut self, cb: WakeupCallback) -> Self {
        self.on_wakeup = Some(cb);
        self
    }

    fn into_spec(self) -> Result<(ServiceSpec, ElectionPolicy, Option<WakeupCallback>)> {
        let ver = semver::Version::parse(&self.version).unwrap_or_else(|_| {
            tracing::warn!(
                version = %self.version,
                "invalid semver passed to Sidecar::new; falling back to 0.0.0"
            );
            semver::Version::new(0, 0, 0)
        });
        let mut spec = ServiceSpec::new(self.name, ver, self.protocol_major)?;
        if let Some(prefix) = self.env_prefix {
            spec = spec.with_env_prefix(prefix);
        }
        if let Some(dir) = self.runtime_dir {
            spec = spec.with_runtime_dir(dir);
        }
        Ok((spec, self.policy, self.on_wakeup))
    }

    fn fallback_context(spec: ServiceSpec) -> SidecarContext {
        let layout = spec.layout();
        SidecarContext {
            spec,
            layout,
            lease: None,
            evicted_peer: None,
            shutdown: ShutdownSignal::new(),
        }
    }

    /// Synchronous lifecycle entry point. Returns the process exit code (`0` on
    /// clean exit / adoption, `EXIT_EVICTED = 42` on lower-version yield or eviction,
    /// or the callback's non-zero code).
    pub fn run<F, R>(self, body: F) -> i32
    where
        F: FnOnce(SidecarContext) -> R,
        R: SidecarExitCode,
    {
        let Ok((spec, policy, on_wakeup)) = self.into_spec() else {
            tracing::error!("invalid Sidecar service name; exiting with EXIT_CONFIG_ERROR");
            return EXIT_CONFIG_ERROR;
        };
        let fallback_spec = spec.clone();
        match SidecarRuntime::start_with_wakeup(spec, &policy, on_wakeup) {
            Ok(BootstrapOutcome::Running(rt)) => {
                if let Some(peer) = rt.evicted_peer() {
                    tracing::info!(
                        evicted_version = %peer.version,
                        evicted_pid = peer.pid,
                        "evicted older sidecar instance"
                    );
                }
                let code = body(rt.context()).into_exit_code();
                let recommended = rt.recommended_exit_code();
                if recommended != 0 {
                    recommended
                } else {
                    code
                }
            }
            Ok(BootstrapOutcome::Adopted(peer)) => {
                tracing::info!(
                    peer_version = %peer.version,
                    peer_pid = peer.pid,
                    "matching sidecar already running; exiting cleanly"
                );
                0
            }
            Ok(BootstrapOutcome::YieldToNewer(peer)) => {
                tracing::info!(
                    peer_version = %peer.version,
                    peer_pid = peer.pid,
                    "newer sidecar already running; yielding with EXIT_EVICTED"
                );
                EXIT_EVICTED
            }
            Err(err) => {
                tracing::warn!(
                    "sidecarkit startup failed: {err}; proceeding without control plane"
                );
                body(Self::fallback_context(fallback_spec)).into_exit_code()
            }
        }
    }

    /// Asynchronous lifecycle entry point (works on `tokio`, `async-std`, `smol`, etc.).
    pub async fn run_async<F, Fut, R>(self, body: F) -> i32
    where
        F: FnOnce(SidecarContext) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: SidecarExitCode,
    {
        let Ok((spec, policy, on_wakeup)) = self.into_spec() else {
            tracing::error!("invalid Sidecar service name; exiting with EXIT_CONFIG_ERROR");
            return EXIT_CONFIG_ERROR;
        };
        let fallback_spec = spec.clone();
        match SidecarRuntime::start_with_wakeup(spec, &policy, on_wakeup) {
            Ok(BootstrapOutcome::Running(rt)) => {
                if let Some(peer) = rt.evicted_peer() {
                    tracing::info!(
                        evicted_version = %peer.version,
                        evicted_pid = peer.pid,
                        "evicted older sidecar instance"
                    );
                }
                let code = body(rt.context()).await.into_exit_code();
                let recommended = rt.recommended_exit_code();
                if recommended != 0 {
                    recommended
                } else {
                    code
                }
            }
            Ok(BootstrapOutcome::Adopted(peer)) => {
                tracing::info!(
                    peer_version = %peer.version,
                    peer_pid = peer.pid,
                    "matching sidecar already running; exiting cleanly"
                );
                0
            }
            Ok(BootstrapOutcome::YieldToNewer(peer)) => {
                tracing::info!(
                    peer_version = %peer.version,
                    peer_pid = peer.pid,
                    "newer sidecar already running; yielding with EXIT_EVICTED"
                );
                EXIT_EVICTED
            }
            Err(err) => {
                tracing::warn!(
                    "sidecarkit startup failed: {err}; proceeding without control plane"
                );
                body(Self::fallback_context(fallback_spec))
                    .await
                    .into_exit_code()
            }
        }
    }
}

#[cfg(test)]
mod facade_tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Duration;

    struct FlagWaker(std::sync::atomic::AtomicBool);
    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn shutdown_signal_wait_future_wakes_on_trigger() {
        let sig = ShutdownSignal::new();
        let mut fut = sig.wait();

        let flag = Arc::new(FlagWaker(std::sync::atomic::AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&flag));
        let mut cx = Context::from_waker(&waker);

        assert_eq!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending);
        assert!(!flag.0.load(std::sync::atomic::Ordering::SeqCst));

        sig.trigger(ShutdownReason::AdminStop);
        assert!(flag.0.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            Pin::new(&mut fut).poll(&mut cx),
            Poll::Ready(ShutdownReason::AdminStop)
        );
    }

    #[test]
    fn shutdown_signal_wait_blocking_unblocks_on_trigger() {
        let sig = ShutdownSignal::new();
        let bg = sig.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            bg.trigger(ShutdownReason::EvictedByNewer {
                new_version: semver::Version::new(2, 0, 0),
                new_pid: 999,
            });
        });

        let reason = sig.wait_blocking();
        handle.join().unwrap();
        assert!(matches!(reason, ShutdownReason::EvictedByNewer { .. }));
        assert_eq!(sig.recommended_exit_code(), EXIT_EVICTED);
    }

    #[test]
    fn cached_is_suppressed_returns_true_inside_cargo_test() {
        clear_suppression_cache();
        assert!(is_suppressed("SIDECARKIT_FACADE_TEST"));
        assert!(!can_auto_spawn("SIDECARKIT_FACADE_TEST"));
    }

    #[test]
    fn guardian_stop_when_exits_cleanly_with_zero() {
        let code = Guardian::supervise("nonexistent-binary", ["--no-guardian"])
            .stop_when(|| true)
            .run();
        assert_eq!(code, 0);
    }

    #[test]
    fn sidecar_run_propagates_eviction_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let code = Sidecar::new("facade-test-svc", "0.3.0", 1)
            .runtime_dir(tmp.path())
            .run(|ctx| {
                ctx.shutdown_signal()
                    .trigger(ShutdownReason::EvictedByNewer {
                        new_version: semver::Version::new(0, 4, 0),
                        new_pid: 4242,
                    });
            });
        assert_eq!(code, EXIT_EVICTED);
    }
}
