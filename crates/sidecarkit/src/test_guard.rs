//! Zero-config test, CI, and headless environment auto-suppression guard.
//!
//! Prevents local unit tests (`cargo test`, `pytest`, `playwright`, `vitest`,
//! `jest`, CI runners) from accidentally spawning desktop sidecar daemons or
//! flashing overlays on developer machines, while allowing explicit opt-in via
//! `SIDECARKIT_MODE=force` or `{SERVICE_PREFIX}_MODE=force`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};

/// Effective execution mode resolved for a sidecar client or auto-ensure hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarMode {
    /// Automatic detection: enable on interactive desktop, suppress in tests/CI/headless.
    Auto,
    /// Force-enable even in test or CI contexts (e.g. visual regression / showcase recording).
    Force,
    /// Connect to IPC/control plane if available, but request non-visual / headless behavior.
    Headless,
    /// Completely disabled: zero-cost no-op, never connects or spawns.
    Off,
}

impl SidecarMode {
    /// Parse a mode string (`auto`, `force`, `headless`, `off`, `disable`, `silent`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Some(Self::Auto),
            "force" | "show" | "on" | "1" | "true" => Some(Self::Force),
            "headless" | "silent" | "no_ui" => Some(Self::Headless),
            "off" | "disable" | "disabled" | "0" | "false" | "none" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Specific reason a sidecar was suppressed (or allowed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuppressionReason {
    /// Explicitly forced on via `{PREFIX}_MODE=force` or `SIDECARKIT_MODE=force`.
    ExplicitForce(String),
    /// Explicitly disabled via `{PREFIX}_DISABLE=1` or `{PREFIX}_MODE=off`.
    ExplicitDisable(String),
    /// Explicitly set to headless mode.
    ExplicitHeadless(String),
    /// Detected a CI runner environment variable (e.g. `CI`, `GITHUB_ACTIONS`).
    CiEnvironment(String),
    /// Detected an automated test runner environment variable (e.g. `PYTEST_CURRENT_TEST`, `PLAYWRIGHT_TEST`).
    TestRunner(String),
    /// Detected Rust unit/integration test binary path heuristic (`target/.../deps/`).
    RustTestBinary,
    /// Detected headless OS session (Windows Session 0 or Linux missing `DISPLAY`/`WAYLAND_DISPLAY`).
    HeadlessSession(String),
    /// Interactive desktop environment; sidecar is allowed.
    InteractiveDesktop,
}

/// Detailed diagnostic report returned by [`evaluate_suppression`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuppressionReport {
    /// Resolved mode.
    pub mode: SidecarMode,
    /// Whether visual/UI presence should be shown.
    pub allow_ui: bool,
    /// Whether the client is permitted to auto-spawn (`ensure_running`) a daemon.
    pub allow_auto_spawn: bool,
    /// Whether IPC connection to an already-running daemon is allowed.
    pub allow_connect: bool,
    /// Primary reason explaining this decision.
    pub reason: SuppressionReason,
}

impl SuppressionReport {
    /// Returns `true` when the caller should behave as a pure no-op.
    #[inline]
    pub fn is_suppressed(&self) -> bool {
        !self.allow_connect && !self.allow_auto_spawn && !self.allow_ui
    }

    /// Human-readable one-line diagnostic summary for logs and `doctor` commands.
    pub fn summary(&self) -> String {
        format!(
            "mode={:?} allow_ui={} allow_auto_spawn={} allow_connect={} reason={:?}",
            self.mode, self.allow_ui, self.allow_auto_spawn, self.allow_connect, self.reason
        )
    }
}

/// Environment snapshot abstraction so suppression rules can be unit-tested
/// deterministically without mutating process-global environment variables.
pub trait EnvSource {
    fn get(&self, key: &str) -> Option<String>;
    fn current_exe_str(&self) -> Option<String>;
    fn is_headless_os_session(&self) -> Option<String>;
}

/// Real process environment implementation of [`EnvSource`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessEnv;

impl EnvSource for ProcessEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn current_exe_str(&self) -> Option<String> {
        std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn is_headless_os_session(&self) -> Option<String> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let has_display = std::env::var("DISPLAY")
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
                || std::env::var("WAYLAND_DISPLAY")
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false);
            if !has_display {
                return Some("missing DISPLAY and WAYLAND_DISPLAY".to_owned());
            }
        }
        #[cfg(windows)]
        {
            extern "system" {
                fn ProcessIdToSessionId(dwProcessId: u32, pSessionId: *mut u32) -> i32;
            }
            let mut session_id = u32::MAX;
            let ok = unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) != 0 };
            if ok && session_id == 0 {
                return Some("Windows Session 0 (non-interactive service)".to_owned());
            }
        }
        None
    }
}

/// In-memory [`EnvSource`] for deterministic unit tests.
#[derive(Debug, Default, Clone)]
pub struct MapEnv {
    pub vars: BTreeMap<String, String>,
    pub exe_path: Option<String>,
    pub headless_reason: Option<String>,
}

impl MapEnv {
    pub fn with_var(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.vars.insert(k.into(), v.into());
        self
    }

    pub fn with_exe(mut self, path: impl Into<String>) -> Self {
        self.exe_path = Some(path.into());
        self
    }

    pub fn with_headless_session(mut self, reason: impl Into<String>) -> Self {
        self.headless_reason = Some(reason.into());
        self
    }
}

impl EnvSource for MapEnv {
    fn get(&self, key: &str) -> Option<String> {
        self.vars.get(key).cloned()
    }

    fn current_exe_str(&self) -> Option<String> {
        self.exe_path.clone()
    }

    fn is_headless_os_session(&self) -> Option<String> {
        self.headless_reason.clone()
    }
}

const CI_ENV_VARS: &[&str] = &[
    "CI",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "JENKINS_URL",
    "BUILDKITE",
    "TF_BUILD",
    "CIRCLECI",
    "TRAVIS",
    "TEAMCITY_VERSION",
];

const TEST_RUNNER_ENV_VARS: &[&str] = &[
    // Python
    "PYTEST_CURRENT_TEST",
    "PYTEST_VERSION",
    "UNITTEST_RUNNING",
    // Rust
    "NEXTEST",
    "NEXTEST_RUN_ID",
    "CARGO_TEST",
    // JS / TS / Browser automation
    "PLAYWRIGHT_TEST",
    "PW_TEST",
    "PW_TEST_HTML_REPORT_OPEN",
    "CYPRESS",
    "VITEST",
    "JEST_WORKER_ID",
    "MOCHA_COLORS",
    "WEBDRIVER_SESSION_ID",
];

fn is_truthy(val: &str) -> bool {
    let t = val.trim();
    t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes")
}

fn is_non_empty_and_not_false(val: &str) -> bool {
    let t = val.trim();
    !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false") && !t.eq_ignore_ascii_case("no")
}

fn looks_like_rust_test_binary(exe_path: &str) -> bool {
    let normalized = exe_path.replace('\\', "/");
    // Cargo places unit/integration test binaries under `<target_dir>/<profile>/deps/<crate>-<16hex>[.exe]`
    // (note: `<target_dir>` may be customized via `CARGO_TARGET_DIR`, e.g. `.cargo-target`).
    if !normalized.contains("/deps/") {
        return false;
    }
    let file = normalized.rsplit('/').next().unwrap_or("");
    let stem = file.strip_suffix(".exe").unwrap_or(file);
    if let Some((_, hash)) = stem.rsplit_once('-') {
        return hash.len() == 16 && hash.chars().all(|c| c.is_ascii_hexdigit());
    }
    false
}

fn suppression_cache() -> &'static Mutex<HashMap<String, SuppressionReport>> {
    static CACHE: OnceLock<Mutex<HashMap<String, SuppressionReport>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Cached one-line check: returns `true` when the sidecar for `env_prefix`
/// (e.g. `"AGENT_BUDDY"`, `"DCC_CUA"`, or `""` for global-only) should act as a
/// zero-cost no-op (CI, unit test runner, headless session, or explicit disable).
#[inline]
pub fn is_suppressed(env_prefix: &str) -> bool {
    suppression_report(env_prefix).is_suppressed()
}

/// Cached one-line check: returns `true` when the caller is allowed to auto-spawn
/// the sidecar daemon for `env_prefix`.
#[inline]
pub fn can_auto_spawn(env_prefix: &str) -> bool {
    suppression_report(env_prefix).allow_auto_spawn
}

/// Cached [`SuppressionReport`] for `env_prefix` (`""` means global env vars only).
pub fn suppression_report(env_prefix: &str) -> SuppressionReport {
    let key = env_prefix.trim();
    if let Ok(guard) = suppression_cache().lock() {
        if let Some(report) = guard.get(key) {
            return report.clone();
        }
    }
    let prefix_opt = (!key.is_empty()).then_some(key);
    let report = evaluate_suppression(prefix_opt);
    if let Ok(mut guard) = suppression_cache().lock() {
        guard.insert(key.to_owned(), report.clone());
    }
    report
}

/// Clear the process-wide cache populated by [`is_suppressed`] / [`suppression_report`].
pub fn clear_suppression_cache() {
    if let Ok(mut guard) = suppression_cache().lock() {
        guard.clear();
    }
}

/// Evaluate suppression rules against the real process environment (uncached).
pub fn evaluate_suppression(env_prefix: Option<&str>) -> SuppressionReport {
    evaluate_suppression_with(env_prefix, &ProcessEnv)
}

/// Evaluate suppression rules against a custom [`EnvSource`] (deterministic & testable).
pub fn evaluate_suppression_with(
    env_prefix: Option<&str>,
    env: &dyn EnvSource,
) -> SuppressionReport {
    // 1. Explicit per-service or global MODE override has highest priority.
    let mode_keys: Vec<String> = env_prefix
        .into_iter()
        .map(|p| format!("{p}_MODE"))
        .chain(std::iter::once("SIDECARKIT_MODE".to_owned()))
        .collect();

    for key in &mode_keys {
        if let Some(raw) = env.get(key) {
            if let Some(mode) = SidecarMode::parse(&raw) {
                return match mode {
                    SidecarMode::Force => SuppressionReport {
                        mode,
                        allow_ui: true,
                        allow_auto_spawn: true,
                        allow_connect: true,
                        reason: SuppressionReason::ExplicitForce(format!("{key}={raw}")),
                    },
                    SidecarMode::Off => SuppressionReport {
                        mode,
                        allow_ui: false,
                        allow_auto_spawn: false,
                        allow_connect: false,
                        reason: SuppressionReason::ExplicitDisable(format!("{key}={raw}")),
                    },
                    SidecarMode::Headless => SuppressionReport {
                        mode,
                        allow_ui: false,
                        allow_auto_spawn: false,
                        allow_connect: true,
                        reason: SuppressionReason::ExplicitHeadless(format!("{key}={raw}")),
                    },
                    SidecarMode::Auto => break,
                };
            }
        }
    }

    // 2. Legacy explicit disable / force-show / headless flags.
    let force_keys: Vec<String> = env_prefix
        .into_iter()
        .map(|p| format!("{p}_FORCE_SHOW"))
        .chain(std::iter::once("SIDECARKIT_FORCE_SHOW".to_owned()))
        .collect();
    for key in &force_keys {
        if let Some(raw) = env.get(key) {
            if is_truthy(&raw) {
                return SuppressionReport {
                    mode: SidecarMode::Force,
                    allow_ui: true,
                    allow_auto_spawn: true,
                    allow_connect: true,
                    reason: SuppressionReason::ExplicitForce(format!("{key}={raw}")),
                };
            }
        }
    }

    let disable_keys: Vec<String> = env_prefix
        .into_iter()
        .map(|p| format!("{p}_DISABLE"))
        .chain(std::iter::once("SIDECARKIT_DISABLE".to_owned()))
        .collect();
    for key in &disable_keys {
        if let Some(raw) = env.get(key) {
            if is_truthy(&raw) {
                return SuppressionReport {
                    mode: SidecarMode::Off,
                    allow_ui: false,
                    allow_auto_spawn: false,
                    allow_connect: false,
                    reason: SuppressionReason::ExplicitDisable(format!("{key}={raw}")),
                };
            }
        }
    }

    let headless_keys: Vec<String> = env_prefix
        .into_iter()
        .map(|p| format!("{p}_HEADLESS"))
        .chain(std::iter::once("SIDECARKIT_HEADLESS".to_owned()))
        .collect();
    for key in &headless_keys {
        if let Some(raw) = env.get(key) {
            if is_truthy(&raw) {
                return SuppressionReport {
                    mode: SidecarMode::Headless,
                    allow_ui: false,
                    allow_auto_spawn: false,
                    allow_connect: true,
                    reason: SuppressionReason::ExplicitHeadless(format!("{key}={raw}")),
                };
            }
        }
    }

    // 3. Automated test runners -> suppress completely by default.
    for &key in TEST_RUNNER_ENV_VARS {
        if let Some(raw) = env.get(key) {
            if is_non_empty_and_not_false(&raw) {
                return SuppressionReport {
                    mode: SidecarMode::Auto,
                    allow_ui: false,
                    allow_auto_spawn: false,
                    allow_connect: false,
                    reason: SuppressionReason::TestRunner(key.to_owned()),
                };
            }
        }
    }

    // 4. Rust cargo test binary heuristic.
    if let Some(exe) = env.current_exe_str() {
        if looks_like_rust_test_binary(&exe) {
            return SuppressionReport {
                mode: SidecarMode::Auto,
                allow_ui: false,
                allow_auto_spawn: false,
                allow_connect: false,
                reason: SuppressionReason::RustTestBinary,
            };
        }
    }

    // 5. CI environments -> suppress completely by default.
    for &key in CI_ENV_VARS {
        if let Some(raw) = env.get(key) {
            if is_non_empty_and_not_false(&raw) {
                return SuppressionReport {
                    mode: SidecarMode::Auto,
                    allow_ui: false,
                    allow_auto_spawn: false,
                    allow_connect: false,
                    reason: SuppressionReason::CiEnvironment(key.to_owned()),
                };
            }
        }
    }

    // 6. Headless OS session -> allow headless IPC if already running, no UI / auto-spawn.
    if let Some(why) = env.is_headless_os_session() {
        return SuppressionReport {
            mode: SidecarMode::Headless,
            allow_ui: false,
            allow_auto_spawn: false,
            allow_connect: true,
            reason: SuppressionReason::HeadlessSession(why),
        };
    }

    SuppressionReport {
        mode: SidecarMode::Auto,
        allow_ui: true,
        allow_auto_spawn: true,
        allow_connect: true,
        reason: SuppressionReason::InteractiveDesktop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_pytest_and_playwright_by_default() {
        let env = MapEnv::default().with_var("PYTEST_CURRENT_TEST", "tests/test_ui.py::test_click");
        let rep = evaluate_suppression_with(Some("DCC_BUDDY"), &env);
        assert!(rep.is_suppressed());
        assert_eq!(
            rep.reason,
            SuppressionReason::TestRunner("PYTEST_CURRENT_TEST".into())
        );

        let pw = MapEnv::default().with_var("PLAYWRIGHT_TEST", "1");
        let rep2 = evaluate_suppression_with(Some("DCC_BUDDY"), &pw);
        assert!(rep2.is_suppressed());
        assert_eq!(
            rep2.reason,
            SuppressionReason::TestRunner("PLAYWRIGHT_TEST".into())
        );
    }

    #[test]
    fn force_mode_overrides_ci_and_pytest() {
        let env = MapEnv::default()
            .with_var("CI", "true")
            .with_var("PYTEST_CURRENT_TEST", "test_demo")
            .with_var("DCC_BUDDY_MODE", "force");
        let rep = evaluate_suppression_with(Some("DCC_BUDDY"), &env);
        assert!(!rep.is_suppressed());
        assert!(rep.allow_ui);
        assert!(rep.allow_auto_spawn);
        assert_eq!(rep.mode, SidecarMode::Force);
    }

    #[test]
    fn rust_test_binary_heuristic_detects_cargo_deps_binary() {
        let env = MapEnv::default()
            .with_exe(r"C:\repo\target\debug\deps\dcc_buddy_client-a1b2c3d4e5f60789.exe");
        let rep = evaluate_suppression_with(Some("DCC_BUDDY"), &env);
        assert!(rep.is_suppressed());
        assert_eq!(rep.reason, SuppressionReason::RustTestBinary);

        // Custom CARGO_TARGET_DIR (e.g. `.cargo-target/debug/deps/...`) must also be detected.
        let custom_dir = MapEnv::default().with_exe(
            r"P:\monica\.cargo-target\debug\deps\integration_lifecycle-847a64fd512984a3.exe",
        );
        let rep_custom = evaluate_suppression_with(Some("DCC_BUDDY"), &custom_dir);
        assert!(rep_custom.is_suppressed());
        assert_eq!(rep_custom.reason, SuppressionReason::RustTestBinary);

        let prod = MapEnv::default().with_exe(r"C:\Program Files\dcc-mcp\dcc-buddy-daemon.exe");
        let rep_prod = evaluate_suppression_with(Some("DCC_BUDDY"), &prod);
        assert!(!rep_prod.is_suppressed());
        assert_eq!(rep_prod.reason, SuppressionReason::InteractiveDesktop);
    }

    #[test]
    fn headless_session_disables_ui_and_autospawn_but_allows_ipc() {
        let env = MapEnv::default().with_headless_session("Windows Session 0");
        let rep = evaluate_suppression_with(None, &env);
        assert!(!rep.allow_ui);
        assert!(!rep.allow_auto_spawn);
        assert!(rep.allow_connect);
    }
}
