//! Node.js / TypeScript native bindings (`napi-rs`) for `sidecarkit`.

use std::path::{Path, PathBuf};

use napi::bindgen_prelude::*;
use napi_derive::napi;
use sidecarkit::{
    evaluate_suppression, sha256_file, AtomicBinarySwap, BootstrapOutcome, ElectionPolicy,
    EnsureOptions, EnsureOutcome, ServiceSpec, SidecarRuntime, SwapReceipt, EXIT_CONFIG_ERROR,
    EXIT_EVICTED,
};

/// Exit code indicating eviction by a strictly newer version (`42`).
#[napi]
pub const SIDECAR_EXIT_EVICTED: i32 = EXIT_EVICTED;

/// Exit code indicating fatal configuration error (`78`).
#[napi]
pub const SIDECAR_EXIT_CONFIG_ERROR: i32 = EXIT_CONFIG_ERROR;

#[napi(object)]
pub struct JsSuppressionReport {
    pub mode: String,
    pub is_suppressed: bool,
    pub allow_ui: bool,
    pub allow_auto_spawn: bool,
    pub allow_connect: bool,
    pub reason: String,
    pub summary: String,
}

#[napi(object)]
pub struct JsEndpointLayout {
    pub runtime_dir: String,
    pub endpoint: String,
    pub control_endpoint: String,
    pub lock_path: String,
    pub spawn_lock_path: String,
    pub meta_path: String,
}

#[napi(object)]
pub struct JsEnsureOutcome {
    pub outcome: String,
    pub reason: Option<String>,
    pub version: Option<String>,
    pub pid: Option<u32>,
}

#[napi(object)]
pub struct JsSwapReceipt {
    pub active_path: String,
    pub backup_path: String,
    pub verified_sha256: String,
}

/// Evaluate CI / Playwright / Vitest / Jest / headless auto-suppression rules.
#[napi]
pub fn evaluate_suppression_js(env_prefix: Option<String>) -> JsSuppressionReport {
    let rep = evaluate_suppression(env_prefix.as_deref());
    JsSuppressionReport {
        mode: format!("{:?}", rep.mode),
        is_suppressed: rep.is_suppressed(),
        allow_ui: rep.allow_ui,
        allow_auto_spawn: rep.allow_auto_spawn,
        allow_connect: rep.allow_connect,
        reason: format!("{:?}", rep.reason),
        summary: rep.summary(),
    }
}

/// Resolve deterministic `v{protocol_major}` endpoint, control endpoint, and lock paths.
#[napi]
pub fn resolve_layout_js(
    service: String,
    version: String,
    protocol_major: u32,
    runtime_dir: Option<String>,
) -> Result<JsEndpointLayout> {
    let mut spec = ServiceSpec::parse(&service, &version, protocol_major)
        .map_err(|e| Error::from_reason(e.to_string()))?;
    if let Some(dir) = runtime_dir {
        spec = spec.with_runtime_dir(dir);
    }
    let layout = spec.layout();
    Ok(JsEndpointLayout {
        runtime_dir: layout.runtime_dir.to_string_lossy().into_owned(),
        endpoint: layout.endpoint,
        control_endpoint: layout.control_endpoint,
        lock_path: layout.lock_path.to_string_lossy().into_owned(),
        spawn_lock_path: layout.spawn_lock_path.to_string_lossy().into_owned(),
        meta_path: layout.meta_path.to_string_lossy().into_owned(),
    })
}

#[napi]
pub struct JsSidecarRuntime {
    outcome: String,
    runtime: Option<SidecarRuntime>,
    peer_version: Option<String>,
    peer_pid: Option<u32>,
}

#[napi]
impl JsSidecarRuntime {
    #[napi(factory)]
    pub fn start(
        service: String,
        version: String,
        protocol_major: u32,
        runtime_dir: Option<String>,
        endpoint_override: Option<String>,
    ) -> Result<Self> {
        let mut spec = ServiceSpec::parse(&service, &version, protocol_major)
            .map_err(|e| Error::from_reason(e.to_string()))?;
        if let Some(dir) = runtime_dir {
            spec = spec.with_runtime_dir(dir);
        }
        if let Some(ep) = endpoint_override {
            spec = spec.with_endpoint(ep);
        }
        match SidecarRuntime::start(spec, &ElectionPolicy::default())
            .map_err(|e| Error::from_reason(e.to_string()))?
        {
            BootstrapOutcome::Running(rt) => {
                let evicted_ver = rt.evicted_peer().map(|p| p.version.to_string());
                let evicted_pid = rt.evicted_peer().map(|p| p.pid);
                Ok(Self {
                    outcome: "running".into(),
                    runtime: Some(*rt),
                    peer_version: evicted_ver,
                    peer_pid: evicted_pid,
                })
            }
            BootstrapOutcome::Adopted(peer) => Ok(Self {
                outcome: "adopted".into(),
                runtime: None,
                peer_version: Some(peer.version.to_string()),
                peer_pid: Some(peer.pid),
            }),
            BootstrapOutcome::YieldToNewer(peer) => Ok(Self {
                outcome: "yield_to_newer".into(),
                runtime: None,
                peer_version: Some(peer.version.to_string()),
                peer_pid: Some(peer.pid),
            }),
        }
    }

    #[napi(getter)]
    pub fn outcome(&self) -> String {
        self.outcome.clone()
    }

    #[napi(getter)]
    pub fn is_running(&self) -> bool {
        self.runtime.is_some()
    }

    #[napi(getter)]
    pub fn endpoint(&self) -> Option<String> {
        self.runtime.as_ref().map(|rt| rt.layout().endpoint.clone())
    }

    #[napi(getter)]
    pub fn control_endpoint(&self) -> Option<String> {
        self.runtime
            .as_ref()
            .map(|rt| rt.layout().control_endpoint.clone())
    }

    #[napi(getter)]
    pub fn peer_version(&self) -> Option<String> {
        self.peer_version.clone()
    }

    #[napi(getter)]
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }

    #[napi]
    pub fn is_shutdown_triggered(&self) -> bool {
        self.runtime
            .as_ref()
            .map(|rt| rt.shutdown_signal().is_triggered())
            .unwrap_or(false)
    }

    #[napi]
    pub fn recommended_exit_code(&self) -> i32 {
        self.runtime
            .as_ref()
            .map(|rt| rt.recommended_exit_code())
            .unwrap_or(0)
    }

    #[napi]
    pub fn close(&mut self) {
        self.runtime = None;
    }
}

/// Thundering-herd-safe `ensure_running` honoring `test_guard`.
#[napi]
pub fn ensure_running_js(
    service: String,
    version: String,
    protocol_major: u32,
    executable: String,
    args: Option<Vec<String>>,
    respect_test_guard: Option<bool>,
) -> Result<JsEnsureOutcome> {
    let spec = ServiceSpec::parse(&service, &version, protocol_major)
        .map_err(|e| Error::from_reason(e.to_string()))?;
    let opts = EnsureOptions {
        args: args.unwrap_or_default(),
        respect_test_guard: respect_test_guard.unwrap_or(true),
        ..EnsureOptions::default()
    };
    match sidecarkit::ensure_running(&spec, Path::new(&executable), &opts)
        .map_err(|e| Error::from_reason(e.to_string()))?
    {
        EnsureOutcome::Suppressed(rep) => Ok(JsEnsureOutcome {
            outcome: "suppressed".into(),
            reason: Some(format!("{:?}", rep.reason)),
            version: None,
            pid: None,
        }),
        EnsureOutcome::AlreadyRunning(peer) => Ok(JsEnsureOutcome {
            outcome: "already_running".into(),
            reason: None,
            version: Some(peer.version.to_string()),
            pid: Some(peer.pid),
        }),
        EnsureOutcome::SpawnedAndReady(peer) => Ok(JsEnsureOutcome {
            outcome: "spawned_and_ready".into(),
            reason: None,
            version: Some(peer.version.to_string()),
            pid: Some(peer.pid),
        }),
        EnsureOutcome::SpawnedPending => Ok(JsEnsureOutcome {
            outcome: "spawned_pending".into(),
            reason: None,
            version: None,
            pid: None,
        }),
    }
}

#[napi]
pub fn apply_staged_update_js(
    active_path: String,
    staged_path: String,
    expected_sha256: String,
) -> Result<JsSwapReceipt> {
    let receipt = AtomicBinarySwap::apply_staged(
        Path::new(&active_path),
        Path::new(&staged_path),
        &expected_sha256,
    )
    .map_err(|e| Error::from_reason(e.to_string()))?;
    Ok(JsSwapReceipt {
        active_path: receipt.active_path.to_string_lossy().into_owned(),
        backup_path: receipt.backup_path.to_string_lossy().into_owned(),
        verified_sha256: receipt.verified_sha256,
    })
}

#[napi]
pub fn rollback_update_js(active_path: String, backup_path: String) -> Result<()> {
    let receipt = SwapReceipt {
        active_path: PathBuf::from(active_path),
        backup_path: PathBuf::from(backup_path),
        verified_sha256: String::new(),
    };
    AtomicBinarySwap::rollback(&receipt).map_err(|e| Error::from_reason(e.to_string()))
}

#[napi]
pub fn sha256_file_js(path: String) -> Result<String> {
    sha256_file(Path::new(&path)).map_err(|e| Error::from_reason(e.to_string()))
}
