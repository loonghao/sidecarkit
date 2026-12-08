//! Real OS + deterministic lifecycle integration tests for `sidecarkit`.

use std::time::Duration;

use sidecarkit::testkit::{MockControlTransport, MockProcessTerminator};
use sidecarkit::{
    elect_single_instance_with, ensure_running, BootstrapOutcome, ControlTransport,
    ElectionOutcome, ElectionPolicy, EnsureOptions, EnsureOutcome, IpcKitControlTransport,
    ServiceSpec, SidecarError, SidecarRuntime, EXIT_EVICTED,
};

fn unique_endpoint(tag: &str) -> String {
    let pid = std::process::id();
    if cfg!(windows) {
        format!(r"\\.\pipe\sidecarkit-it-{tag}-{pid}")
    } else {
        let dir = std::env::temp_dir();
        format!(
            "{}/sidecarkit-it-{tag}-{pid}.sock",
            dir.to_string_lossy().trim_end_matches('/')
        )
    }
}

#[test]
fn protocol_major_v1_and_v2_coexist_independently_over_real_ipckit() {
    let tmp = tempfile::tempdir().unwrap();

    let spec_v1 = ServiceSpec::parse("dcc-mcp-server", "1.4.0", 1)
        .unwrap()
        .with_runtime_dir(tmp.path())
        .with_endpoint(unique_endpoint("coexist-v1"));

    let spec_v2 = ServiceSpec::parse("dcc-mcp-server", "2.0.0", 2)
        .unwrap()
        .with_runtime_dir(tmp.path())
        .with_endpoint(unique_endpoint("coexist-v2"));

    let policy = ElectionPolicy::default();

    let rt_v1 = match SidecarRuntime::start(spec_v1, &policy).unwrap() {
        BootstrapOutcome::Running(rt) => rt,
        BootstrapOutcome::Adopted(p) => panic!("expected v1 Running, got Adopted({p:?})"),
        BootstrapOutcome::YieldToNewer(p) => panic!("expected v1 Running, got YieldToNewer({p:?})"),
    };
    let rt_v2 = match SidecarRuntime::start(spec_v2, &policy).unwrap() {
        BootstrapOutcome::Running(rt) => rt,
        BootstrapOutcome::Adopted(p) => panic!("expected v2 Running, got Adopted({p:?})"),
        BootstrapOutcome::YieldToNewer(p) => panic!("expected v2 Running, got YieldToNewer({p:?})"),
    };

    let transport = IpcKitControlTransport::new();
    let id1 = transport
        .probe(&rt_v1.layout().control_endpoint, Duration::from_millis(400))
        .expect("v1 control endpoint must respond");
    let id2 = transport
        .probe(&rt_v2.layout().control_endpoint, Duration::from_millis(400))
        .expect("v2 control endpoint must respond");

    assert_eq!(id1.protocol_major, 1);
    assert_eq!(id2.protocol_major, 2);
    assert!(!rt_v1.shutdown_signal().is_triggered());
    assert!(!rt_v2.shutdown_signal().is_triggered());
}

#[test]
fn real_ipckit_higher_version_evicts_older_version_and_old_exits_with_exit_evicted() {
    let tmp = tempfile::tempdir().unwrap();
    let ep = unique_endpoint("evict-live");

    let old_spec = ServiceSpec::parse("dcc-buddy", "0.2.2", 2)
        .unwrap()
        .with_runtime_dir(tmp.path())
        .with_endpoint(&ep);
    let new_spec = ServiceSpec::parse("dcc-buddy", "0.3.0", 2)
        .unwrap()
        .with_runtime_dir(tmp.path())
        .with_endpoint(&ep);

    let policy = ElectionPolicy {
        min_evict_interval: Duration::ZERO,
        ..ElectionPolicy::default()
    };

    let old_rt = match SidecarRuntime::start(old_spec, &policy).unwrap() {
        BootstrapOutcome::Running(rt) => rt,
        _ => panic!("old daemon should start"),
    };
    let old_sig = old_rt.shutdown_signal();

    // Simulate the old daemon's event loop dropping its runtime as soon as shutdown triggers.
    let old_thread = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !old_sig.is_triggered() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let code = old_rt.recommended_exit_code();
        drop(old_rt);
        code
    });

    // Now start the higher version -> it must evict the old daemon and take ownership!
    let new_rt = match SidecarRuntime::start(new_spec, &policy).unwrap() {
        BootstrapOutcome::Running(rt) => rt,
        _ => panic!("new daemon should take over"),
    };

    let evicted = new_rt
        .evicted_peer()
        .expect("must record evicted older peer");
    assert_eq!(evicted.version.to_string(), "0.2.2");

    let old_exit_code = old_thread.join().unwrap();
    assert_eq!(
        old_exit_code, EXIT_EVICTED,
        "evicted older daemon must exit with EXIT_EVICTED (42) so guardian does not resurrect it"
    );

    // Now if an even older version tries to start, it must yield to 0.3.0!
    let stale_spec = ServiceSpec::parse("dcc-buddy", "0.2.1", 2)
        .unwrap()
        .with_runtime_dir(tmp.path())
        .with_endpoint(&ep);
    match SidecarRuntime::start(stale_spec, &policy).unwrap() {
        BootstrapOutcome::YieldToNewer(peer) => {
            assert_eq!(peer.version.to_string(), "0.3.0");
        }
        _ => panic!("older version must yield to newer running daemon"),
    }
}

#[test]
fn mock_testkit_zombie_peer_falls_back_to_force_termination() {
    let tmp = tempfile::tempdir().unwrap();
    let old_spec = ServiceSpec::parse("dcc-cua", "0.1.0", 1)
        .unwrap()
        .with_runtime_dir(tmp.path());
    let new_spec = ServiceSpec::parse("dcc-cua", "0.2.0", 1)
        .unwrap()
        .with_runtime_dir(tmp.path());

    let layout = old_spec.layout();
    let (old_lock, _) = sidecarkit::try_acquire_instance_lock(&layout).unwrap();
    let mut old_id = old_spec.current_identity();
    old_id.pid = 999_999;

    let mock_transport =
        MockControlTransport::with_peer(old_id.clone(), Some(old_lock)).ignoring_shutdown();
    let mock_terminator = MockProcessTerminator::with_lock_handle(mock_transport.lock_handle());

    let policy = ElectionPolicy {
        lock_acquire_timeout: Duration::from_millis(120),
        retry_interval: Duration::from_millis(20),
        force_kill_on_timeout: true,
        min_evict_interval: Duration::ZERO,
        ..ElectionPolicy::default()
    };

    let outcome = elect_single_instance_with(&new_spec, &policy, &mock_transport, &mock_terminator)
        .expect("force kill fallback should succeed");

    match outcome {
        ElectionOutcome::TookOver {
            evicted, forced, ..
        } => {
            assert_eq!(evicted.pid, 999_999);
            assert!(forced);
            assert_eq!(mock_terminator.killed_pids(), vec![999_999]);
        }
        other => panic!("expected TookOver, got {other:?}"),
    }
}

#[test]
fn anti_flapping_throttles_rapid_back_to_back_evictions() {
    let tmp = tempfile::tempdir().unwrap();
    let ep = unique_endpoint("antiflap");

    let v1 = ServiceSpec::parse("dcc-buddy", "0.2.0", 2)
        .unwrap()
        .with_runtime_dir(tmp.path())
        .with_endpoint(&ep);
    let v2 = ServiceSpec::parse("dcc-buddy", "0.3.0", 2)
        .unwrap()
        .with_runtime_dir(tmp.path())
        .with_endpoint(&ep);
    let v3 = ServiceSpec::parse("dcc-buddy", "0.4.0", 2)
        .unwrap()
        .with_runtime_dir(tmp.path())
        .with_endpoint(&ep);

    // 1. v1 starts and is evicted by v2 (records last_eviction_unix_ms).
    let rt1 = match SidecarRuntime::start(v1, &ElectionPolicy::default()).unwrap() {
        BootstrapOutcome::Running(rt) => rt,
        _ => panic!("v1 must start"),
    };
    let sig1 = rt1.shutdown_signal();
    let t1 = std::thread::spawn(move || {
        while !sig1.is_triggered() {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(rt1);
    });

    let _rt2 = match SidecarRuntime::start(v2, &ElectionPolicy::default()).unwrap() {
        BootstrapOutcome::Running(rt) => rt,
        _ => panic!("v2 must evict v1"),
    };
    t1.join().unwrap();

    // 2. v3 immediately tries to evict v2 within min_evict_interval (3s) -> must throttle!
    let err = match SidecarRuntime::start(v3, &ElectionPolicy::default()) {
        Err(e) => e,
        Ok(_) => panic!("rapid back-to-back eviction must be throttled"),
    };
    assert!(matches!(err, SidecarError::EvictionThrottled { .. }));
}

#[test]
fn ensure_running_is_auto_suppressed_inside_cargo_test() {
    let tmp = tempfile::tempdir().unwrap();
    let spec = ServiceSpec::parse("dcc-buddy", "0.3.0", 2)
        .unwrap()
        .with_runtime_dir(tmp.path());

    // Inside `cargo test`, the Rust test binary heuristic automatically suppresses spawning!
    let outcome = ensure_running(
        &spec,
        std::path::Path::new("nonexistent-sidecar-binary"),
        &EnsureOptions::default(),
    )
    .expect("auto-suppression must not fail even for a nonexistent binary");

    match outcome {
        EnsureOutcome::Suppressed(report) => {
            assert!(report.is_suppressed());
        }
        other => panic!("expected Suppressed inside cargo test, got {other:?}"),
    }
}
