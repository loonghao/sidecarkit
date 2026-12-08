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
    parse_sha256_for_asset, ArtifactDownloader, AutoUpdateConfig, AutoUpdateOutcome, AutoUpdater,
    BinaryVerifier, ProcessBinaryVerifier, ReleaseSource, ENV_NO_AUTO_UPDATE,
};
pub use election::{
    compare_peers, elect_single_instance, elect_single_instance_with, ElectionOutcome,
    ElectionPolicy, OsProcessTerminator, PeerComparison, ProcessTerminator,
};
pub use error::{Result, SidecarError};
pub use guardian::{
    ensure_running, spawn_detached_silent, EnsureOptions, EnsureOutcome, GuardianConfig,
    GuardianState, GuardianStopReason, GuardianSupervisor, RestartDecision,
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
    evaluate_suppression, evaluate_suppression_with, EnvSource, MapEnv, ProcessEnv, SidecarMode,
    SuppressionReason, SuppressionReport,
};
pub use transport::{
    ControlServer, ControlTransport, IpcKitControlTransport, ShutdownSignal, WakeupCallback,
};
pub use watchdog::{
    current_parent_pid, is_pid_alive, IdleReaper, IdleTouchHandle, OwnerWatchdog, PidLeaseTracker,
};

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

    /// Recommended exit code after [`ShutdownSignal::is_triggered`] becomes `true`.
    ///
    /// Returns [`EXIT_EVICTED`] (`42`) when evicted by a newer version so a
    /// [`GuardianSupervisor`] will NOT resurrect the older daemon.
    pub fn recommended_exit_code(&self) -> i32 {
        self.control_server
            .shutdown_signal()
            .recommended_exit_code()
    }
}
