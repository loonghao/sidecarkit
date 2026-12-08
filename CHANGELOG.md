# Changelog

All notable changes to `sidecarkit` will be documented in this file.

## [0.1.0] - 2026-12-08

### Features
- Protocol-major isolation (`v{major}` endpoints, exclusive locks, and lease metadata).
- Version-aware single-instance election with SemVer higher-version eviction, anti-flapping cooldown, and optional zombie PID fallback.
- `ipckit`-backed control plane (`ControlServer`, `IpcKitControlTransport`, `ShutdownSignal`).
- Guardian keepalive supervisor with exponential backoff, crash-loop circuit breaker, `EXIT_EVICTED (42)` non-resurrection semantics, and `spawn.lock`-serialized `ensure_running`.
- Zero-config `test_guard` auto-suppression for CI, `pytest`, `cargo test`, `nextest`, `playwright`, `vitest`, `jest`, and headless OS sessions.
- Pure-Rust SHA-256 self-update primitives with cross-platform atomic binary swap (`.exe -> .exe.old` on Windows) and instant rollback.
- Deterministic `testkit` mocks for downstream unit tests.
