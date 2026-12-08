//! Stable C ABI for `sidecarkit`.
//!
//! All returned `*mut c_char` strings are heap-allocated UTF-8 NUL-terminated
//! JSON strings that MUST be freed with [`sidecarkit_free_string`].
//! All opaque [`SidecarRuntimeHandle`] pointers MUST be destroyed with
//! [`sidecarkit_runtime_destroy`].

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::Path;

use serde_json::json;
use sidecarkit::{
    evaluate_suppression, AtomicBinarySwap, BootstrapOutcome, ElectionPolicy, EnsureOptions,
    EnsureOutcome, ServiceSpec, SidecarRuntime, SwapReceipt,
};

/// Opaque handle representing a running [`SidecarRuntime`] instance.
pub struct SidecarRuntimeHandle {
    runtime: SidecarRuntime,
}

/// Return code: success (runtime acquired or took over).
pub const SIDECARKIT_OK: i32 = 0;
/// Return code: same-version peer adopted (handle is null).
pub const SIDECARKIT_ADOPTED: i32 = 1;
/// Return code: strictly newer peer exists; caller must exit (handle is null).
pub const SIDECARKIT_YIELD_TO_NEWER: i32 = 2;
/// Return code: invalid argument (null pointer or invalid UTF-8).
pub const SIDECARKIT_ERR_INVALID_ARG: i32 = -1;
/// Return code: runtime / election / I/O error.
pub const SIDECARKIT_ERR_RUNTIME: i32 = -2;

unsafe fn cstr_opt<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().ok()
}

fn into_c_string(s: String) -> *mut c_char {
    CString::new(s)
        .unwrap_or_else(|_| CString::new("{}").expect("static json"))
        .into_raw()
}

/// Free a UTF-8 string previously returned by any `sidecarkit_*` function.
///
/// # Safety
/// `ptr` must either be null or a pointer previously returned by `sidecarkit-ffi`.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        let _ = unsafe { CString::from_raw(ptr) };
    }
}

/// Evaluate CI / unit-test / headless suppression rules and return a JSON report.
///
/// # Safety
/// `env_prefix` may be null or a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_evaluate_suppression_json(
    env_prefix: *const c_char,
) -> *mut c_char {
    let prefix = unsafe { cstr_opt(env_prefix) };
    let rep = evaluate_suppression(prefix);
    let payload = json!({
        "mode": format!("{:?}", rep.mode),
        "is_suppressed": rep.is_suppressed(),
        "allow_ui": rep.allow_ui,
        "allow_auto_spawn": rep.allow_auto_spawn,
        "allow_connect": rep.allow_connect,
        "reason": format!("{:?}", rep.reason),
        "summary": rep.summary(),
    });
    into_c_string(payload.to_string())
}

/// Resolve protocol-major-isolated endpoint, control endpoint, lock, and meta paths as JSON.
///
/// # Safety
/// `service` and `version` must be valid NUL-terminated UTF-8 strings; `runtime_dir` may be null.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_resolve_layout_json(
    service: *const c_char,
    version: *const c_char,
    protocol_major: u32,
    runtime_dir: *const c_char,
) -> *mut c_char {
    unsafe {
        sidecarkit_resolve_layout_with_endpoint_json(
            service,
            version,
            protocol_major,
            runtime_dir,
            std::ptr::null(),
        )
    }
}

/// Resolve a layout with an optional explicit endpoint, preserving the original ABI.
///
/// # Safety
/// Required arguments must be valid NUL-terminated UTF-8 strings; optional ones may be null.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_resolve_layout_with_endpoint_json(
    service: *const c_char,
    version: *const c_char,
    protocol_major: u32,
    runtime_dir: *const c_char,
    endpoint_override: *const c_char,
) -> *mut c_char {
    let Some(svc) = (unsafe { cstr_opt(service) }) else {
        return into_c_string(json!({ "error": "invalid service" }).to_string());
    };
    let Some(ver) = (unsafe { cstr_opt(version) }) else {
        return into_c_string(json!({ "error": "invalid version" }).to_string());
    };
    let mut spec = match ServiceSpec::parse(svc, ver, protocol_major) {
        Ok(s) => s,
        Err(e) => return into_c_string(json!({ "error": e.to_string() }).to_string()),
    };
    if let Some(dir) = unsafe { cstr_opt(runtime_dir) } {
        if !dir.is_empty() {
            spec = spec.with_runtime_dir(dir);
        }
    }
    if let Some(endpoint) = unsafe { cstr_opt(endpoint_override) } {
        if !endpoint.is_empty() {
            spec = spec.with_endpoint(endpoint);
        }
    }
    let layout = spec.layout();
    into_c_string(
        json!({
            "runtime_dir": layout.runtime_dir.to_string_lossy(),
            "endpoint": layout.endpoint,
            "control_endpoint": layout.control_endpoint,
            "lock_path": layout.lock_path.to_string_lossy(),
            "spawn_lock_path": layout.spawn_lock_path.to_string_lossy(),
            "meta_path": layout.meta_path.to_string_lossy(),
        })
        .to_string(),
    )
}

/// Start single-instance election + `ipckit` control plane for `(service, version, protocol_major)`.
///
/// Returns:
/// - `SIDECARKIT_OK (0)`: won election; `*out_handle` is populated.
/// - `SIDECARKIT_ADOPTED (1)`: same-version peer already running; `*out_handle` is null.
/// - `SIDECARKIT_YIELD_TO_NEWER (2)`: newer peer running; `*out_handle` is null.
/// - Negative error code on failure.
///
/// # Safety
/// `out_handle` must be a valid non-null pointer. `out_status_json` may be null.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_runtime_start(
    service: *const c_char,
    version: *const c_char,
    protocol_major: u32,
    runtime_dir: *const c_char,
    endpoint_override: *const c_char,
    out_handle: *mut *mut SidecarRuntimeHandle,
    out_status_json: *mut *mut c_char,
) -> i32 {
    if out_handle.is_null() {
        return SIDECARKIT_ERR_INVALID_ARG;
    }
    unsafe {
        *out_handle = std::ptr::null_mut();
        if !out_status_json.is_null() {
            *out_status_json = std::ptr::null_mut();
        }
    }

    let (Some(svc), Some(ver)) = (unsafe { cstr_opt(service) }, unsafe { cstr_opt(version) })
    else {
        return SIDECARKIT_ERR_INVALID_ARG;
    };

    let mut spec = match ServiceSpec::parse(svc, ver, protocol_major) {
        Ok(s) => s,
        Err(e) => {
            if !out_status_json.is_null() {
                unsafe {
                    *out_status_json = into_c_string(json!({ "error": e.to_string() }).to_string());
                }
            }
            return SIDECARKIT_ERR_INVALID_ARG;
        }
    };
    if let Some(dir) = unsafe { cstr_opt(runtime_dir) } {
        if !dir.is_empty() {
            spec = spec.with_runtime_dir(dir);
        }
    }
    if let Some(ep) = unsafe { cstr_opt(endpoint_override) } {
        if !ep.is_empty() {
            spec = spec.with_endpoint(ep);
        }
    }

    match SidecarRuntime::start(spec, &ElectionPolicy::default()) {
        Ok(BootstrapOutcome::Running(rt)) => {
            let status = json!({
                "outcome": "running",
                "endpoint": rt.layout().endpoint,
                "control_endpoint": rt.layout().control_endpoint,
                "evicted_peer": rt.evicted_peer(),
            });
            let boxed = Box::new(SidecarRuntimeHandle { runtime: *rt });
            unsafe {
                *out_handle = Box::into_raw(boxed);
                if !out_status_json.is_null() {
                    *out_status_json = into_c_string(status.to_string());
                }
            }
            SIDECARKIT_OK
        }
        Ok(BootstrapOutcome::Adopted(peer)) => {
            if !out_status_json.is_null() {
                unsafe {
                    *out_status_json =
                        into_c_string(json!({ "outcome": "adopted", "peer": peer }).to_string());
                }
            }
            SIDECARKIT_ADOPTED
        }
        Ok(BootstrapOutcome::YieldToNewer(peer)) => {
            if !out_status_json.is_null() {
                unsafe {
                    *out_status_json = into_c_string(
                        json!({ "outcome": "yield_to_newer", "peer": peer }).to_string(),
                    );
                }
            }
            SIDECARKIT_YIELD_TO_NEWER
        }
        Err(e) => {
            if !out_status_json.is_null() {
                unsafe {
                    *out_status_json = into_c_string(json!({ "error": e.to_string() }).to_string());
                }
            }
            SIDECARKIT_ERR_RUNTIME
        }
    }
}

/// Returns `1` if shutdown (eviction or admin stop) has been triggered, `0` otherwise.
///
/// # Safety
/// `handle` must be null or a valid [`SidecarRuntimeHandle`] returned by [`sidecarkit_runtime_start`].
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_runtime_is_shutdown_triggered(
    handle: *const SidecarRuntimeHandle,
) -> i32 {
    if handle.is_null() {
        return 0;
    }
    let h = unsafe { &*handle };
    i32::from(h.runtime.shutdown_signal().is_triggered())
}

/// Returns the recommended process exit code (`42` if evicted by newer version, `0` otherwise).
///
/// # Safety
/// `handle` must be null or a valid [`SidecarRuntimeHandle`].
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_runtime_recommended_exit_code(
    handle: *const SidecarRuntimeHandle,
) -> i32 {
    if handle.is_null() {
        return 0;
    }
    let h = unsafe { &*handle };
    h.runtime.recommended_exit_code()
}

/// Destroy a [`SidecarRuntimeHandle`], releasing its OS exclusive lock and stopping the control server.
///
/// # Safety
/// `handle` must be null or a valid pointer returned by [`sidecarkit_runtime_start`], freed at most once.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_runtime_destroy(handle: *mut SidecarRuntimeHandle) {
    if !handle.is_null() {
        let _ = unsafe { Box::from_raw(handle) };
    }
}

/// Thundering-herd-safe `ensure_running` returning a JSON outcome.
///
/// # Safety
/// `service`, `version`, and `executable` must be valid NUL-terminated UTF-8 strings.
/// `args_json` may be null or a JSON string array like `["--guardian"]`.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_ensure_running_json(
    service: *const c_char,
    version: *const c_char,
    protocol_major: u32,
    executable: *const c_char,
    args_json: *const c_char,
    respect_test_guard: i32,
) -> *mut c_char {
    let (Some(svc), Some(ver), Some(exe)) = (
        unsafe { cstr_opt(service) },
        unsafe { cstr_opt(version) },
        unsafe { cstr_opt(executable) },
    ) else {
        return into_c_string(json!({ "error": "invalid argument" }).to_string());
    };
    let spec = match ServiceSpec::parse(svc, ver, protocol_major) {
        Ok(s) => s,
        Err(e) => return into_c_string(json!({ "error": e.to_string() }).to_string()),
    };
    let args: Vec<String> = unsafe { cstr_opt(args_json) }
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    let opts = EnsureOptions {
        args,
        respect_test_guard: respect_test_guard != 0,
        ..EnsureOptions::default()
    };
    match sidecarkit::ensure_running(&spec, Path::new(exe), &opts) {
        Ok(EnsureOutcome::Suppressed(rep)) => into_c_string(
            json!({ "outcome": "suppressed", "reason": format!("{:?}", rep.reason) }).to_string(),
        ),
        Ok(EnsureOutcome::AlreadyRunning(peer)) => {
            into_c_string(json!({ "outcome": "already_running", "peer": peer }).to_string())
        }
        Ok(EnsureOutcome::SpawnedAndReady(peer)) => {
            into_c_string(json!({ "outcome": "spawned_and_ready", "peer": peer }).to_string())
        }
        Ok(EnsureOutcome::SpawnedPending) => {
            into_c_string(json!({ "outcome": "spawned_pending" }).to_string())
        }
        Err(e) => into_c_string(json!({ "error": e.to_string() }).to_string()),
    }
}

/// Verify SHA-256 and atomically swap `staged_path` into `active_path`, returning JSON receipt.
///
/// # Safety
/// All three pointers must be valid NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_apply_staged_update_json(
    active_path: *const c_char,
    staged_path: *const c_char,
    expected_sha256: *const c_char,
) -> *mut c_char {
    let (Some(active), Some(staged), Some(sha)) = (
        unsafe { cstr_opt(active_path) },
        unsafe { cstr_opt(staged_path) },
        unsafe { cstr_opt(expected_sha256) },
    ) else {
        return into_c_string(json!({ "error": "invalid argument" }).to_string());
    };
    match AtomicBinarySwap::apply_staged(Path::new(active), Path::new(staged), sha) {
        Ok(receipt) => into_c_string(
            json!({
                "ok": true,
                "active_path": receipt.active_path.to_string_lossy(),
                "backup_path": receipt.backup_path.to_string_lossy(),
                "verified_sha256": receipt.verified_sha256,
            })
            .to_string(),
        ),
        Err(e) => into_c_string(json!({ "ok": false, "error": e.to_string() }).to_string()),
    }
}

/// Roll back a previously swapped binary from `backup_path` to `active_path`.
///
/// # Safety
/// Both pointers must be valid NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_rollback_update(
    active_path: *const c_char,
    backup_path: *const c_char,
) -> i32 {
    let (Some(active), Some(backup)) = (unsafe { cstr_opt(active_path) }, unsafe {
        cstr_opt(backup_path)
    }) else {
        return SIDECARKIT_ERR_INVALID_ARG;
    };
    let receipt = SwapReceipt {
        active_path: Path::new(active).to_path_buf(),
        backup_path: Path::new(backup).to_path_buf(),
        verified_sha256: String::new(),
    };
    match AtomicBinarySwap::rollback(&receipt) {
        Ok(()) => SIDECARKIT_OK,
        Err(_) => SIDECARKIT_ERR_RUNTIME,
    }
}

/// Compute a file's lowercase SHA-256 digest, returning JSON or a structured error.
///
/// # Safety
/// `path` must be a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn sidecarkit_sha256_file_json(path: *const c_char) -> *mut c_char {
    let Some(path) = (unsafe { cstr_opt(path) }) else {
        return into_c_string(json!({"error": "invalid path"}).to_string());
    };
    let result = match sidecarkit::sha256_file(Path::new(path)) {
        Ok(digest) => json!({"sha256": digest}),
        Err(error) => json!({"error": error.to_string()}),
    };
    into_c_string(result.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_layout_and_runtime_lifecycle_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let svc = CString::new("ffi-test").unwrap();
        let ver = CString::new("0.2.0").unwrap();
        let dir = CString::new(tmp.path().to_string_lossy().as_ref()).unwrap();
        let ep = CString::new(if cfg!(windows) {
            format!(r"\\.\pipe\sidecarkit-ffi-test-{}", std::process::id())
        } else {
            format!(
                "{}/sidecarkit-ffi-test-{}.sock",
                tmp.path().to_string_lossy(),
                std::process::id()
            )
        })
        .unwrap();

        unsafe {
            let layout_ptr =
                sidecarkit_resolve_layout_json(svc.as_ptr(), ver.as_ptr(), 2, dir.as_ptr());
            let layout_str = CStr::from_ptr(layout_ptr).to_str().unwrap().to_owned();
            sidecarkit_free_string(layout_ptr);
            assert!(layout_str.contains("ffi-test-v2"));

            let mut handle: *mut SidecarRuntimeHandle = std::ptr::null_mut();
            let mut status_ptr: *mut c_char = std::ptr::null_mut();
            let rc = sidecarkit_runtime_start(
                svc.as_ptr(),
                ver.as_ptr(),
                2,
                dir.as_ptr(),
                ep.as_ptr(),
                &mut handle,
                &mut status_ptr,
            );
            assert_eq!(rc, SIDECARKIT_OK);
            assert!(!handle.is_null());
            assert_eq!(sidecarkit_runtime_is_shutdown_triggered(handle), 0);
            assert_eq!(sidecarkit_runtime_recommended_exit_code(handle), 0);
            sidecarkit_free_string(status_ptr);
            sidecarkit_runtime_destroy(handle);
        }
    }
}
