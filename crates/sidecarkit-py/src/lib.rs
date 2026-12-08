//! Python native extension (`_sidecarkit`) built with PyO3 (`abi3-py38`).

use std::path::{Path, PathBuf};

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use sidecarkit::{
    evaluate_suppression, sha256_file, AtomicBinarySwap, BootstrapOutcome, ElectionPolicy,
    EnsureOptions, EnsureOutcome, ServiceSpec, SidecarRuntime, SwapReceipt, EXIT_CONFIG_ERROR,
    EXIT_EVICTED,
};

fn to_py_err(err: impl std::fmt::Display) -> PyErr {
    PyRuntimeError::new_err(err.to_string())
}

/// Evaluate CI / unit-test / headless suppression rules.
#[pyfunction]
#[pyo3(signature = (env_prefix=None))]
fn py_evaluate_suppression(py: Python<'_>, env_prefix: Option<&str>) -> PyResult<Py<PyDict>> {
    let rep = evaluate_suppression(env_prefix);
    let dict = PyDict::new(py);
    dict.set_item("mode", format!("{:?}", rep.mode))?;
    dict.set_item("is_suppressed", rep.is_suppressed())?;
    dict.set_item("allow_ui", rep.allow_ui)?;
    dict.set_item("allow_auto_spawn", rep.allow_auto_spawn)?;
    dict.set_item("allow_connect", rep.allow_connect)?;
    dict.set_item("reason", format!("{:?}", rep.reason))?;
    dict.set_item("summary", rep.summary())?;
    Ok(dict.unbind())
}

/// Resolve deterministic `v{protocol_major}` endpoint, control endpoint, and lock paths.
#[pyfunction]
#[pyo3(signature = (service, version, protocol_major, runtime_dir=None, endpoint_override=None))]
fn py_resolve_layout(
    py: Python<'_>,
    service: &str,
    version: &str,
    protocol_major: u32,
    runtime_dir: Option<&str>,
    endpoint_override: Option<&str>,
) -> PyResult<Py<PyDict>> {
    let mut spec = ServiceSpec::parse(service, version, protocol_major).map_err(to_py_err)?;
    if let Some(dir) = runtime_dir {
        spec = spec.with_runtime_dir(dir);
    }
    if let Some(ep) = endpoint_override {
        spec = spec.with_endpoint(ep);
    }
    let layout = spec.layout();
    let dict = PyDict::new(py);
    dict.set_item("runtime_dir", layout.runtime_dir.to_string_lossy().as_ref())?;
    dict.set_item("endpoint", &layout.endpoint)?;
    dict.set_item("control_endpoint", &layout.control_endpoint)?;
    dict.set_item("lock_path", layout.lock_path.to_string_lossy().as_ref())?;
    dict.set_item(
        "spawn_lock_path",
        layout.spawn_lock_path.to_string_lossy().as_ref(),
    )?;
    dict.set_item("meta_path", layout.meta_path.to_string_lossy().as_ref())?;
    Ok(dict.unbind())
}

/// Running sidecar runtime handle supporting Python context manager (`with`).
#[pyclass(name = "SidecarRuntime")]
struct PySidecarRuntime {
    outcome: String,
    runtime: Option<SidecarRuntime>,
    peer_version: Option<String>,
    peer_pid: Option<u32>,
}

#[pymethods]
impl PySidecarRuntime {
    #[staticmethod]
    #[pyo3(signature = (service, version, protocol_major, runtime_dir=None, endpoint_override=None))]
    fn start(
        service: &str,
        version: &str,
        protocol_major: u32,
        runtime_dir: Option<&str>,
        endpoint_override: Option<&str>,
    ) -> PyResult<Self> {
        let mut spec = ServiceSpec::parse(service, version, protocol_major).map_err(to_py_err)?;
        if let Some(dir) = runtime_dir {
            spec = spec.with_runtime_dir(dir);
        }
        if let Some(ep) = endpoint_override {
            spec = spec.with_endpoint(ep);
        }
        match SidecarRuntime::start(spec, &ElectionPolicy::default()).map_err(to_py_err)? {
            BootstrapOutcome::Running(rt) => {
                let evicted_ver = rt.evicted_peer().map(|p| p.version.to_string());
                let evicted_pid = rt.evicted_peer().map(|p| p.pid);
                Ok(Self {
                    outcome: "running".to_owned(),
                    runtime: Some(*rt),
                    peer_version: evicted_ver,
                    peer_pid: evicted_pid,
                })
            }
            BootstrapOutcome::Adopted(peer) => Ok(Self {
                outcome: "adopted".to_owned(),
                runtime: None,
                peer_version: Some(peer.version.to_string()),
                peer_pid: Some(peer.pid),
            }),
            BootstrapOutcome::YieldToNewer(peer) => Ok(Self {
                outcome: "yield_to_newer".to_owned(),
                runtime: None,
                peer_version: Some(peer.version.to_string()),
                peer_pid: Some(peer.pid),
            }),
        }
    }

    #[getter]
    fn outcome(&self) -> &str {
        &self.outcome
    }

    #[getter]
    fn is_running(&self) -> bool {
        self.runtime.is_some()
    }

    #[getter]
    fn endpoint(&self) -> Option<String> {
        self.runtime.as_ref().map(|rt| rt.layout().endpoint.clone())
    }

    #[getter]
    fn control_endpoint(&self) -> Option<String> {
        self.runtime
            .as_ref()
            .map(|rt| rt.layout().control_endpoint.clone())
    }

    #[getter]
    fn peer_version(&self) -> Option<String> {
        self.peer_version.clone()
    }

    #[getter]
    fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }

    fn is_shutdown_triggered(&self) -> bool {
        self.runtime
            .as_ref()
            .map(|rt| rt.shutdown_signal().is_triggered())
            .unwrap_or(false)
    }

    fn recommended_exit_code(&self) -> i32 {
        self.runtime
            .as_ref()
            .map(|rt| rt.recommended_exit_code())
            .unwrap_or(0)
    }

    fn close(&mut self) {
        self.runtime = None;
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &mut self,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) {
        self.close();
    }
}

/// Thundering-herd-safe `ensure_running` honoring `test_guard`.
#[pyfunction]
#[pyo3(signature = (service, version, protocol_major, executable, args=None, respect_test_guard=true))]
fn py_ensure_running(
    py: Python<'_>,
    service: &str,
    version: &str,
    protocol_major: u32,
    executable: &str,
    args: Option<Vec<String>>,
    respect_test_guard: bool,
) -> PyResult<Py<PyDict>> {
    let spec = ServiceSpec::parse(service, version, protocol_major).map_err(to_py_err)?;
    let opts = EnsureOptions {
        args: args.unwrap_or_default(),
        respect_test_guard,
        ..EnsureOptions::default()
    };
    let dict = PyDict::new(py);
    match sidecarkit::ensure_running(&spec, Path::new(executable), &opts).map_err(to_py_err)? {
        EnsureOutcome::Suppressed(rep) => {
            dict.set_item("outcome", "suppressed")?;
            dict.set_item("reason", format!("{:?}", rep.reason))?;
        }
        EnsureOutcome::AlreadyRunning(peer) => {
            dict.set_item("outcome", "already_running")?;
            dict.set_item("version", peer.version.to_string())?;
            dict.set_item("pid", peer.pid)?;
        }
        EnsureOutcome::SpawnedAndReady(peer) => {
            dict.set_item("outcome", "spawned_and_ready")?;
            dict.set_item("version", peer.version.to_string())?;
            dict.set_item("pid", peer.pid)?;
        }
        EnsureOutcome::SpawnedPending => {
            dict.set_item("outcome", "spawned_pending")?;
        }
    }
    Ok(dict.unbind())
}

/// Verify SHA-256 and atomically swap `staged_path` into `active_path`.
#[pyfunction]
fn py_apply_staged_update(
    py: Python<'_>,
    active_path: &str,
    staged_path: &str,
    expected_sha256: &str,
) -> PyResult<Py<PyDict>> {
    let receipt = AtomicBinarySwap::apply_staged(
        Path::new(active_path),
        Path::new(staged_path),
        expected_sha256,
    )
    .map_err(to_py_err)?;
    let dict = PyDict::new(py);
    dict.set_item(
        "active_path",
        receipt.active_path.to_string_lossy().as_ref(),
    )?;
    dict.set_item(
        "backup_path",
        receipt.backup_path.to_string_lossy().as_ref(),
    )?;
    dict.set_item("verified_sha256", receipt.verified_sha256)?;
    Ok(dict.unbind())
}

/// Roll back a previously swapped binary.
#[pyfunction]
fn py_rollback_update(active_path: &str, backup_path: &str) -> PyResult<()> {
    let receipt = SwapReceipt {
        active_path: PathBuf::from(active_path),
        backup_path: PathBuf::from(backup_path),
        verified_sha256: String::new(),
    };
    AtomicBinarySwap::rollback(&receipt).map_err(to_py_err)
}

/// Compute lowercase hex SHA-256 of a file.
#[pyfunction]
fn py_sha256_file(path: &str) -> PyResult<String> {
    sha256_file(Path::new(path)).map_err(to_py_err)
}

#[pymodule]
fn _sidecarkit(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("EXIT_EVICTED", EXIT_EVICTED)?;
    m.add("EXIT_CONFIG_ERROR", EXIT_CONFIG_ERROR)?;
    m.add_class::<PySidecarRuntime>()?;
    m.add_function(wrap_pyfunction!(py_evaluate_suppression, m)?)?;
    m.add_function(wrap_pyfunction!(py_resolve_layout, m)?)?;
    m.add_function(wrap_pyfunction!(py_ensure_running, m)?)?;
    m.add_function(wrap_pyfunction!(py_apply_staged_update, m)?)?;
    m.add_function(wrap_pyfunction!(py_rollback_update, m)?)?;
    m.add_function(wrap_pyfunction!(py_sha256_file, m)?)?;
    Ok(())
}
