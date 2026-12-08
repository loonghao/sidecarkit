# sidecarkit

Cross-platform local sidecar/daemon lifecycle SDK built on [`ipckit`](https://crates.io/crates/ipckit).

Designed as a zero-async-runtime, zero-business-coupling foundation for local desktop daemons and tool sidecars such as **dcc-buddy**, **dcc-mcp-server**, **dcc-cua**, and custom developer tools.

## Features

- **Protocol-Major Isolation (`v{major}`)**: Endpoints, exclusive locks, and lease metadata embed `protocol_major` (`\\.\pipe\{service}-v{major}` on Windows, `~/.sidecarkit/{service}-v{major}.sock` on macOS/Linux). Incompatible protocol generations (`v1` vs `v2`) coexist safely without colliding or evicting one another.
- **Version-Aware Single Instance & Higher-Version Eviction**:
  - `local < peer` → `YieldToNewer` (never downgrades a running daemon).
  - `local == peer` → `Adopted` (optional `dev_takeover` replaces on `exe_hash` mismatch).
  - `local > peer` → sends `AdminCommand::Shutdown { reason: EvictedByNewer }`, waits for graceful drain + lock release, enforces anti-flapping cooldown, and supports optional verified zombie PID fallback.
- **Guardian Keepalive Supervisor**: Exponential backoff restart, crash-loop circuit breaker, `EXIT_EVICTED (42)` non-resurrection semantics (so an old guardian never revives an evicted old daemon), and thundering-herd-safe `ensure_running()` with `spawn.lock`.
- **Test / CI / Headless Auto-Suppression (`test_guard`)**: Automatically suppresses desktop sidecars in `CI`, `pytest`, `cargo test`, `nextest`, `playwright`, `vitest`, `jest`, and headless OS sessions, with explicit override via `SIDECARKIT_MODE=force` or `{SERVICE_PREFIX}_MODE=force`.
- **Safe Self-Update Primitives (`self_update`)**: Release manifest SemVer & protocol-major filtering, pure-Rust SHA-256 verification, cross-platform atomic binary swap (`.exe -> .exe.old` on Windows), and instant rollback.
- **Deterministic Testkit (`testkit`)**: In-memory transport & process-terminator mocks for zero-flakiness downstream unit tests.

## Quick Start

```rust
use sidecarkit::{
    evaluate_suppression, BootstrapOutcome, ElectionPolicy, ServiceSpec, SidecarRuntime,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let report = evaluate_suppression(Some("DCC_BUDDY"));
    if report.is_suppressed() {
        return Ok(());
    }

    let spec = ServiceSpec::parse("dcc-buddy", "0.3.0", 2)?
        .with_protocol_minor(1)
        .with_capabilities(["overlay", "yield-overlay"]);

    match SidecarRuntime::start(spec, &ElectionPolicy::default())? {
        BootstrapOutcome::Running(rt) => {
            while !rt.shutdown_signal().is_triggered() {
                // Serve your application protocol on rt.layout().endpoint
                break;
            }
            std::process::exit(rt.recommended_exit_code());
        }
        BootstrapOutcome::Adopted(_) | BootstrapOutcome::YieldToNewer(_) => {}
    }
    Ok(())
}
```

## License

Dual-licensed under MIT or Apache-2.0, matching `ipckit`.
