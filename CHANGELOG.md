# Changelog

All notable changes to `sidecarkit` will be documented in this file.

## [0.3.1](https://github.com/loonghao/sidecarkit/compare/v0.3.0...v0.3.1) (2026-12-23)


### Features

* expose a read-only sidecar update notice ([00b70cc](https://github.com/loonghao/sidecarkit/commit/00b70cc2cabc2b22e3ba242fc10e42cc436ab6f3))
* support Python 3.7 stable ABI wheels ([44b1a11](https://github.com/loonghao/sidecarkit/commit/44b1a11315d589a2d69869db4c7d207781dc0a81))


### Bug Fixes

* keep the C library distinct from Python modules ([cf451cf](https://github.com/loonghao/sidecarkit/commit/cf451cffed513aad62bab4bd6b66d4cad3b8c3c1))
* match macOS wheel tags to native architecture ([b1ba7e0](https://github.com/loonghao/sidecarkit/commit/b1ba7e0ca50ac46847e512151d0a6f4430abb1b7))
* remove vulnerable PyO3 dependency from Python wheels ([99d72e9](https://github.com/loonghao/sidecarkit/commit/99d72e9e18712796ed2687bb47c7f681eae18681))
* replace the retired macOS CI runner ([6a1921a](https://github.com/loonghao/sidecarkit/commit/6a1921a6196cf3288c96f5128203ee23bb2d8db0))

## [0.3.0](https://github.com/loonghao/sidecarkit/compare/v0.2.3...v0.3.0) (2026-12-08)


### ⚠ BREAKING CHANGES

* introduce 1-2 line ergonomic facades (Sidecar, Guardian, watch_parent, is_suppressed, async ShutdownSignal) ([#13](https://github.com/loonghao/sidecarkit/issues/13))

### Features

* introduce 1-2 line ergonomic facades (Sidecar, Guardian, watch_parent, is_suppressed, async ShutdownSignal) ([#13](https://github.com/loonghao/sidecarkit/issues/13)) ([5aa4de4](https://github.com/loonghao/sidecarkit/commit/5aa4de4425715b22c2914fb47cc93e29f83dab8c))

## [0.2.3](https://github.com/loonghao/sidecarkit/compare/v0.2.2...v0.2.3) (2026-12-08)


### Features

* **watchdog:** add OwnerWatchdog, IdleReaper, and PidLeaseTracker to prevent orphan mcp-server leaks ([#11](https://github.com/loonghao/sidecarkit/issues/11)) ([7a8209f](https://github.com/loonghao/sidecarkit/commit/7a8209fdbbc2247d2cfe38c4c53622eee14e5fca))

## [0.2.2](https://github.com/loonghao/sidecarkit/compare/v0.2.1...v0.2.2) (2026-12-08)


### Features

* **process-tree:** add ProcessTreeGuard, ManagedSidecarGroup, silent tree termination, and Wakeup IPC ([#9](https://github.com/loonghao/sidecarkit/issues/9)) ([2a88d90](https://github.com/loonghao/sidecarkit/commit/2a88d908dc9a5f1735715d4785e4ee70fd939034))

## [0.2.1](https://github.com/loonghao/sidecarkit/compare/v0.2.0...v0.2.1) (2026-12-08)


### Features

* **self-update:** add AutoUpdater, GitHub Releases resolver, post-swap verification with rollback, and live takeover ([#7](https://github.com/loonghao/sidecarkit/issues/7)) ([263225b](https://github.com/loonghao/sidecarkit/commit/263225b7023772e6b3c079ca61296c65d7d4046b))

## [0.2.0](https://github.com/loonghao/sidecarkit/compare/v0.1.0...v0.2.0) (2026-12-08)


### ⚠ BREAKING CHANGES

* refactor into multi-language workspace (Rust + http-update, C/C++17 FFI, Python PyO3, Node napi-rs, pure Go)

### Features

* refactor into multi-language workspace (Rust + http-update, C/C++17 FFI, Python PyO3, Node napi-rs, pure Go) ([f0a803d](https://github.com/loonghao/sidecarkit/commit/f0a803ddf94f1bd045302d616b4245324fc59c35))


### Bug Fixes

* **ci:** use simple release-please strategy for Cargo workspace ([#6](https://github.com/loonghao/sidecarkit/issues/6)) ([f74ec41](https://github.com/loonghao/sidecarkit/commit/f74ec412e6aa5287b686b2d563ca787e16e1f7d1))

## [0.1.0] - 2026-12-08

### Features
- Protocol-major isolation (`v{major}` endpoints, exclusive locks, and lease metadata).
- Version-aware single-instance election with SemVer higher-version eviction, anti-flapping cooldown, and optional zombie PID fallback.
- `ipckit`-backed control plane (`ControlServer`, `IpcKitControlTransport`, `ShutdownSignal`).
- Guardian keepalive supervisor with exponential backoff, crash-loop circuit breaker, `EXIT_EVICTED (42)` non-resurrection semantics, and `spawn.lock`-serialized `ensure_running`.
- Zero-config `test_guard` auto-suppression for CI, `pytest`, `cargo test`, `nextest`, `playwright`, `vitest`, `jest`, and headless OS sessions.
- Pure-Rust SHA-256 self-update primitives with cross-platform atomic binary swap (`.exe -> .exe.old` on Windows) and instant rollback.
- Deterministic `testkit` mocks for downstream unit tests.
