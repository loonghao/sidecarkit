# sidecarkit

Cross-platform local sidecar/daemon lifecycle SDK built on [`ipckit`](https://crates.io/crates/ipckit), with official bindings for **Rust, C/C++17, Python, Node.js/TypeScript, and Go**.

Designed as a zero-async-runtime, zero-business-coupling foundation for local desktop daemons and tool sidecars such as **dcc-buddy**, **dcc-mcp-server**, **cuemesh / dcc-cua**, **rft**, and custom developer tools.

## Features

- **Protocol-Major Isolation (`v{major}`)**: Endpoints, exclusive locks, and lease metadata embed `protocol_major` (`\\.\pipe\{service}-v{major}` on Windows, `~/.sidecarkit/{service}-v{major}.sock` on macOS/Linux). Incompatible protocol generations (`v1` vs `v2`) coexist safely without colliding or evicting one another.
- **Version-Aware Single Instance & Higher-Version Eviction**:
  - `local < peer` → `YieldToNewer` (never downgrades a running daemon).
  - `local == peer` → `Adopted` (optional `dev_takeover` replaces on `exe_hash` mismatch).
  - `local > peer` → sends `AdminCommand::Shutdown { reason: EvictedByNewer }`, waits for graceful drain + lock release, enforces anti-flapping cooldown, and supports optional verified zombie PID fallback.
- **Guardian Keepalive Supervisor**: Exponential backoff restart, crash-loop circuit breaker, `EXIT_EVICTED (42)` non-resurrection semantics, and thundering-herd-safe `ensure_running()` with `spawn.lock`.
- **Test / CI / Headless Auto-Suppression (`test_guard`)**: Automatically suppresses desktop sidecars in `CI`, `pytest`, `cargo test`, `nextest`, `playwright`, `vitest`, `jest`, and headless OS sessions, overridable via `SIDECARKIT_MODE=force` or `{SERVICE_PREFIX}_MODE=force`.
- **Safe Self-Update (`self_update` + optional `http-update`)**: Release manifest SemVer & protocol-major filtering, pure-Rust SHA-256 verification, cross-platform atomic binary swap (`.exe -> .exe.old` on Windows), instant rollback, and optional `ureq`-based download + takeover launch.
- **Deterministic Testkit (`testkit`)**: In-memory transport & process-terminator mocks for zero-flakiness downstream unit tests.

## Surface an update without restarting a sidecar

Call `AutoUpdater::check_notice(update_command)` from a background worker in the
owning CLI or UI. The optional report carries the installed version, compatible
release version and the explicit command to show the user. The metadata check
uses its own cooldown, so the user can authorize an update immediately. The
daemon and any active sessions stay in place until the owning tool applies the
update and separately requests takeover.


## Multi-Language Bindings

| Language | Location | Tech Stack |
| :--- | :--- | :--- |
| **Rust (Core)** | `crates/sidecarkit` | Pure Rust + `ipckit` (`crates.io/crates/sidecarkit`) |
| **C / C++17** | `crates/sidecarkit-ffi` + `bindings/cpp` | Stable C ABI (`sidecarkit.h`) + header-only RAII `sidecarkit.hpp` |
| **Python** | `crates/sidecarkit-ffi` + `python/sidecarkit` | Python 3.7+; standard-library `ctypes` over the shared C ABI |
| **Node.js / TS** | `crates/sidecarkit-node` | `napi-rs` native addon (`@loonghao/sidecarkit`) |
| **Go** | `bindings/go` | Zero-cgo pure-Go wire-compatible SDK (`go get github.com/loonghao/sidecarkit/bindings/go`) |

## Python compatibility

Python wheels bundle the shared C ABI library and use standard-library `ctypes`,
including in Maya's Python 3.7 environment. They do not link to CPython or depend
on PyO3. Wheels use the `py3-none-<platform>` tag with `Requires-Python: >=3.7`.
CI installs and tests built wheels on Python 3.7 and modern CPython;
the interpreter floor is checked in wheel metadata as well as source syntax.
Building from source requires Rust and `vx`; installed wheels have no Python
runtime dependencies. Existing Python function signatures and result shapes
are preserved. Runtime queries and `close()` serialize access to native handles;
context exit and garbage collection both release the lease.
Host SDK operations still belong on the application's owner thread: sidecar
supervision does not change Maya or Unreal thread affinity.

## Quick Start (Rust — 1–3 Line Ergonomic API)

```rust
use std::time::Duration;

// 1. Test / CI / headless auto-suppression (cached)
if sidecarkit::is_suppressed("AGENT_BUDDY") {
    return;
}

// 2. Anti-orphan parent watchdog (e.g. stdio MCP servers)
let parent = sidecarkit::watch_parent("DCC_CUA"); // use `parent.exited().await` or `.exit_on_death(0)`

// 3. Full daemon lifecycle: .old cleanup + lock + SemVer eviction + async shutdown + exit code
let exit_code = sidecarkit::Sidecar::new("agent-buddy", env!("CARGO_PKG_VERSION"), 2)
    .run_async(|ctx| async move {
        tokio::select! {
            _ = serve_app() => {}
            _ = ctx.shutdown() => {}
        }
    })
    .await;

// 4. Guardian keepalive supervisor: backoff + circuit breaker + health probe + EXIT_EVICTED (42)
let exit_code = sidecarkit::Guardian::supervise(&daemon_bin, ["--no-guardian"])
    .health_check(Duration::from_secs(2), 3, || ping_ok())
    .run();
```

## License

Dual-licensed under MIT or Apache-2.0, matching `ipckit`.
