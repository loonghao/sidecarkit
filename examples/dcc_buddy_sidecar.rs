//! Example showing how `dcc-buddy-daemon`, `dcc-mcp-server`, or `dcc-cua`
//! integrates `sidecarkit` for protocol-major isolation, version-aware single
//! instance, higher-version eviction, and test-guard diagnostics.

use std::time::Duration;

use sidecarkit::{
    evaluate_suppression, BootstrapOutcome, ElectionPolicy, ServiceSpec, SidecarRuntime,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Check whether this process is running in CI / unit tests / headless mode.
    let suppression = evaluate_suppression(Some("DCC_BUDDY"));
    println!("[test-guard] {}", suppression.summary());

    // 2. Define a protocol-major-isolated service spec.
    let spec = ServiceSpec::parse("dcc-buddy", "0.3.0", 2)?
        .with_protocol_minor(1)
        .with_capabilities(["overlay", "yield-overlay", "dynamic-island"]);

    println!("[layout] primary endpoint : {}", spec.layout().endpoint);
    println!(
        "[layout] control endpoint : {}",
        spec.layout().control_endpoint
    );

    // 3. Elect single instance (auto-evicts older v2 peers; coexists with v1 peers).
    let policy = ElectionPolicy::default();
    match SidecarRuntime::start(spec, &policy)? {
        BootstrapOutcome::Running(rt) => {
            if let Some(evicted) = rt.evicted_peer() {
                println!(
                    "[election] took over from older version {} (pid={})",
                    evicted.version, evicted.pid
                );
            } else {
                println!("[election] acquired primary lock cleanly");
            }
            // In a real daemon, your main loop polls `rt.shutdown_signal().is_triggered()`
            // and exits with `rt.recommended_exit_code()` (42 if evicted, 0 if clean stop).
            std::thread::sleep(Duration::from_millis(50));
            println!(
                "[shutdown] recommended exit code: {}",
                rt.recommended_exit_code()
            );
        }
        BootstrapOutcome::Adopted(peer) => {
            println!(
                "[election] adopting same-version peer {} (pid={})",
                peer.version, peer.pid
            );
        }
        BootstrapOutcome::YieldToNewer(peer) => {
            println!(
                "[election] yielding to newer peer {} (pid={})",
                peer.version, peer.pid
            );
        }
    }

    Ok(())
}
