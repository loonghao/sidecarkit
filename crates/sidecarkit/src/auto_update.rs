//! High-level auto-update & auto-replace-latest orchestrator.
//!
//! Combines:
//! - Check-interval rate-limiting cache (`{runtime_dir}/{service}.update-check.json`)
//! - Test/CI/env suppression (`test_guard` + `SIDECARKIT_NO_AUTO_UPDATE=1`)
//! - Release resolution from a JSON [`ReleaseManifest`], HTTPS manifest URL, or
//!   GitHub Releases API (with `protocol_major` isolation by default)
//! - SHA-256 verification + cross-platform [`AtomicBinarySwap`] (`.exe -> .exe.old`)
//! - Post-swap binary health verification (e.g. running `--version`) with
//!   **automatic rollback** if the new binary fails to execute
//! - Optional detached **live takeover launch** so the newly installed higher
//!   version runs single-instance election and gracefully evicts the old daemon.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SidecarError};
use crate::guardian::spawn_detached_silent;
use crate::identity::{default_runtime_dir, now_unix_ms};
use crate::self_update::{
    AtomicBinarySwap, ReleaseArtifact, ReleaseChannel, ReleaseManifest, SwapReceipt,
};
use crate::test_guard::evaluate_suppression;

/// Environment variable that disables automatic update checks globally.
pub const ENV_NO_AUTO_UPDATE: &str = "SIDECARKIT_NO_AUTO_UPDATE";

/// Return the canonical Rust target triple for the current host platform.
pub fn current_target_triple() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "aarch64-pc-windows-msvc"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        "unknown"
    }
}

/// Source of release metadata for [`AutoUpdater`].
#[derive(Debug, Clone)]
pub enum ReleaseSource {
    /// Deterministic in-memory manifest (ideal for offline registries and unit tests).
    StaticManifest(ReleaseManifest),
    /// HTTPS URL serving a [`ReleaseManifest`] JSON document (requires `http-update`).
    ManifestUrl(String),
    /// GitHub Releases API (`https://api.github.com/repos/{owner}/{repo}/releases/latest`)
    /// matching assets containing `target` and a companion `.sha256` file (requires `http-update`).
    GitHubReleases {
        owner: String,
        repo: String,
        /// Expected protocol major version for matched GitHub Release assets.
        protocol_major: u32,
        /// Optional asset name prefix (e.g. `"dcc-buddy-"`).
        asset_prefix: Option<String>,
    },
}

/// Configuration for [`AutoUpdater`].
#[derive(Debug, Clone)]
pub struct AutoUpdateConfig {
    pub service: String,
    pub current_version: Version,
    pub current_protocol_major: u32,
    pub target: String,
    pub channel: ReleaseChannel,
    pub allow_protocol_major_upgrade: bool,
    pub check_interval: Duration,
    pub runtime_dir: PathBuf,
    /// Arguments passed to the newly swapped binary to verify it launches cleanly
    /// (e.g. `["--version"]`). Empty slice skips post-swap execution check.
    pub verify_args: Vec<String>,
    /// Optional arguments used to launch the newly swapped binary detached so it
    /// runs single-instance election and evicts the running older daemon.
    pub takeover_args: Option<Vec<String>>,
    /// When `true`, skips update checks inside CI / test runners or when
    /// `SIDECARKIT_NO_AUTO_UPDATE=1` / `{PREFIX}_NO_AUTO_UPDATE=1` is set.
    pub respect_test_guard: bool,
    pub env_prefix: Option<String>,
    pub http_timeout: Duration,
}

impl AutoUpdateConfig {
    /// Create a sensible default configuration for `(service, current_version, protocol_major)`.
    pub fn new(
        service: impl Into<String>,
        current_version: Version,
        current_protocol_major: u32,
    ) -> Self {
        let svc = service.into();
        let env_prefix = Some(svc.replace('-', "_").to_ascii_uppercase());
        Self {
            service: svc,
            current_version,
            current_protocol_major,
            target: current_target_triple().to_owned(),
            channel: ReleaseChannel::Stable,
            allow_protocol_major_upgrade: false,
            check_interval: Duration::from_secs(6 * 3600),
            runtime_dir: default_runtime_dir(),
            verify_args: vec!["--version".to_owned()],
            takeover_args: None,
            respect_test_guard: true,
            env_prefix,
            http_timeout: Duration::from_secs(30),
        }
    }

    pub fn with_runtime_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.runtime_dir = dir.into();
        self
    }

    pub fn with_check_interval(mut self, interval: Duration) -> Self {
        self.check_interval = interval;
        self
    }

    pub fn with_verify_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.verify_args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_takeover_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.takeover_args = Some(args.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_respect_test_guard(mut self, respect: bool) -> Self {
        self.respect_test_guard = respect;
        self
    }

    pub fn check_cache_path(&self) -> PathBuf {
        self.runtime_dir
            .join(format!("{}.update-check.json", self.service))
    }
}

/// Persisted rate-limit record for update checks.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpdateCheckCache {
    last_checked_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_seen_version: Option<String>,
}

/// Outcome of [`AutoUpdater::check_and_apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoUpdateOutcome {
    /// Skipped because of `test_guard` (CI/unit tests) or `*_NO_AUTO_UPDATE=1`.
    Suppressed(String),
    /// Skipped because the last check occurred within `check_interval`.
    SkippedCooldown { next_check_in_secs: u64 },
    /// Current version is already equal to or newer than the latest compatible release.
    UpToDate { current: Version },
    /// Downloaded, verified SHA-256, swapped in place, passed post-swap health check,
    /// and optionally spawned the new binary for live takeover.
    Updated {
        previous: Version,
        installed: Version,
        receipt: SwapReceipt,
        spawned_takeover: bool,
    },
    /// New binary failed post-swap verification and was automatically rolled back.
    RolledBack { attempted: Version, reason: String },
}

/// A compatible sidecar update ready for the CLI or its owning UI to surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoUpdateNotice {
    pub service: String,
    pub current_version: String,
    pub latest_version: String,
    pub update_command: String,
}

impl std::fmt::Display for AutoUpdateNotice {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            output,
            "{} update available: v{} -> v{}. Run '{}' to update.",
            self.service, self.current_version, self.latest_version, self.update_command
        )
    }
}

/// Abstraction for downloading a [`ReleaseArtifact`] into a staged file.
pub trait ArtifactDownloader: Send + Sync {
    fn download_to(&self, artifact: &ReleaseArtifact, dest: &Path, timeout: Duration)
        -> Result<()>;
}

/// Abstraction for verifying a newly swapped binary before accepting the update.
pub trait BinaryVerifier: Send + Sync {
    fn verify(&self, binary_path: &Path, verify_args: &[String])
        -> std::result::Result<(), String>;
}

/// Default OS binary verifier that runs `binary_path` with `verify_args` and
/// requires exit status `0`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessBinaryVerifier;

impl BinaryVerifier for ProcessBinaryVerifier {
    fn verify(
        &self,
        binary_path: &Path,
        verify_args: &[String],
    ) -> std::result::Result<(), String> {
        if verify_args.is_empty() {
            return Ok(());
        }
        let status = Command::new(binary_path)
            .args(verify_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("failed to spawn new binary {}: {e}", binary_path.display()))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "new binary exited with non-zero status {status} during verification"
            ))
        }
    }
}

/// Default HTTP downloader backed by `ureq` (available when `http-update` feature is enabled).
#[cfg(feature = "http-update")]
#[derive(Debug, Default, Clone, Copy)]
pub struct HttpArtifactDownloader;

#[cfg(feature = "http-update")]
impl ArtifactDownloader for HttpArtifactDownloader {
    fn download_to(
        &self,
        artifact: &ReleaseArtifact,
        dest: &Path,
        timeout: Duration,
    ) -> Result<()> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .build();
        let agent: ureq::Agent = config.into();
        let mut resp = agent.get(&artifact.download_url).call().map_err(|e| {
            SidecarError::UpdateFailed(format!("download {}: {e}", artifact.download_url))
        })?;
        let mut file = fs::File::create(dest)?;
        std::io::copy(&mut resp.body_mut().as_reader(), &mut file)?;
        Ok(())
    }
}

/// Apply a locally staged binary with SHA-256 verification, post-swap binary
/// health check, **automatic rollback on failure**, and optional detached live
/// takeover launch.
pub fn apply_verify_and_takeover(
    active_path: &Path,
    staged_path: &Path,
    expected_sha256: &str,
    verify_args: &[String],
    takeover_args: Option<&[String]>,
) -> Result<(SwapReceipt, bool)> {
    apply_verify_and_takeover_with(
        active_path,
        staged_path,
        expected_sha256,
        verify_args,
        takeover_args,
        &ProcessBinaryVerifier,
    )
}

/// Testable variant of [`apply_verify_and_takeover`] with an injectable [`BinaryVerifier`].
pub fn apply_verify_and_takeover_with(
    active_path: &Path,
    staged_path: &Path,
    expected_sha256: &str,
    verify_args: &[String],
    takeover_args: Option<&[String]>,
    verifier: &dyn BinaryVerifier,
) -> Result<(SwapReceipt, bool)> {
    let receipt = AtomicBinarySwap::apply_staged(active_path, staged_path, expected_sha256)?;
    if let Err(reason) = verifier.verify(&receipt.active_path, verify_args) {
        let _ = AtomicBinarySwap::rollback(&receipt);
        return Err(SidecarError::UpdateFailed(format!(
            "post-swap verification failed (rolled back): {reason}"
        )));
    }
    let spawned = if let Some(args) = takeover_args {
        if let Err(err) = spawn_detached_silent(&receipt.active_path, args) {
            let _ = AtomicBinarySwap::rollback(&receipt);
            return Err(err);
        }
        true
    } else {
        false
    };
    Ok((receipt, spawned))
}

/// End-to-end auto-update & auto-replace-latest orchestrator.
pub struct AutoUpdater {
    config: AutoUpdateConfig,
    source: ReleaseSource,
}

impl AutoUpdater {
    pub fn new(config: AutoUpdateConfig, source: ReleaseSource) -> Self {
        Self { config, source }
    }

    /// Check for a compatible release without downloading or replacing a binary.
    ///
    /// The result uses a separate cooldown cache, so a notice cannot delay an
    /// authorized update. Invoke on a background worker when checking from
    /// an interactive application.
    pub fn check_notice(&self, update_command: &str) -> Result<Option<AutoUpdateNotice>> {
        if self.suppression().is_some() {
            return Ok(None);
        }
        let scope = format!(
            "{}:{}:{}:{}:{:?}:{}:{:?}",
            self.config.service,
            self.config.current_version,
            self.config.current_protocol_major,
            self.config.target,
            self.config.channel,
            self.config.allow_protocol_major_upgrade,
            self.source
        );
        let cache_id = crate::self_update::sha256_bytes(scope.as_bytes());
        let path = self
            .config
            .runtime_dir
            .join(format!("{cache_id}.update-notice.json"));
        let now = now_unix_ms();
        let cache = read_check_cache(&path).filter(|entry| {
            now.checked_sub(entry.last_checked_unix_ms)
                .is_some_and(|elapsed| u128::from(elapsed) < self.config.check_interval.as_millis())
        });
        let latest = if let Some(cache) = cache {
            cache.last_seen_version
        } else {
            let latest = self
                .select_artifact()?
                .map(|artifact| artifact.version.to_string());
            let _ = write_check_cache(
                &path,
                &UpdateCheckCache {
                    last_checked_unix_ms: now,
                    last_seen_version: latest.clone(),
                },
            );
            latest
        };
        let latest = latest.filter(|version| {
            Version::parse(version).is_ok_and(|v| v > self.config.current_version)
        });
        Ok(latest.map(|version| AutoUpdateNotice {
            service: self.config.service.clone(),
            current_version: self.config.current_version.to_string(),
            latest_version: version,
            update_command: update_command.to_owned(),
        }))
    }

    fn suppression(&self) -> Option<String> {
        if !self.config.respect_test_guard {
            return None;
        }
        if is_env_truthy(ENV_NO_AUTO_UPDATE) {
            return Some(format!("{ENV_NO_AUTO_UPDATE}=1"));
        }
        if let Some(prefix) = &self.config.env_prefix {
            let key = format!("{prefix}_NO_AUTO_UPDATE");
            if is_env_truthy(&key) {
                return Some(format!("{key}=1"));
            }
        }
        let report = evaluate_suppression(self.config.env_prefix.as_deref());
        report.is_suppressed().then(|| report.summary())
    }

    fn select_artifact(&self) -> Result<Option<ReleaseArtifact>> {
        Ok(self
            .resolve_manifest()?
            .select_upgrade(
                &self.config.current_version,
                self.config.current_protocol_major,
                &self.config.target,
                self.config.channel,
                self.config.allow_protocol_major_upgrade,
            )
            .cloned())
    }

    /// Run the full check → download → SHA-256 verify → atomic swap → verify/rollback
    /// → optional live takeover pipeline using default HTTPS transport (`http-update`).
    #[cfg(feature = "http-update")]
    pub fn check_and_apply(&self, active_path: &Path) -> Result<AutoUpdateOutcome> {
        self.check_and_apply_with(active_path, &HttpArtifactDownloader, &ProcessBinaryVerifier)
    }

    /// Run the full pipeline with injectable downloader & verifier (usable even
    /// without `http-update` for offline registries and deterministic tests).
    pub fn check_and_apply_with(
        &self,
        active_path: &Path,
        downloader: &dyn ArtifactDownloader,
        verifier: &dyn BinaryVerifier,
    ) -> Result<AutoUpdateOutcome> {
        if let Some(reason) = self.suppression() {
            return Ok(AutoUpdateOutcome::Suppressed(reason));
        }

        // 2. Enforce check-interval rate-limit cache.
        let cache_path = self.config.check_cache_path();
        let now_ms = now_unix_ms();
        let interval_ms = self.config.check_interval.as_millis() as u64;
        if interval_ms > 0 {
            if let Some(cache) = read_check_cache(&cache_path) {
                let elapsed = now_ms.saturating_sub(cache.last_checked_unix_ms);
                if elapsed < interval_ms {
                    return Ok(AutoUpdateOutcome::SkippedCooldown {
                        next_check_in_secs: (interval_ms - elapsed).div_ceil(1000),
                    });
                }
            }
        }

        // 3. Resolve release manifest from source.
        let selected = self.select_artifact()?;

        let _ = write_check_cache(
            &cache_path,
            &UpdateCheckCache {
                last_checked_unix_ms: now_ms,
                last_seen_version: selected.as_ref().map(|a| a.version.to_string()),
            },
        );

        let Some(artifact) = selected else {
            return Ok(AutoUpdateOutcome::UpToDate {
                current: self.config.current_version.clone(),
            });
        };

        // 4. Download artifact to staging file inside runtime_dir/staging.
        let staging_dir = self.config.runtime_dir.join("staging");
        fs::create_dir_all(&staging_dir)?;
        let staged_path = staging_dir.join(format!(
            "{}-{}-{}.staged",
            self.config.service,
            artifact.version,
            std::process::id()
        ));

        if let Err(err) = downloader.download_to(&artifact, &staged_path, self.config.http_timeout)
        {
            let _ = fs::remove_file(&staged_path);
            return Err(err);
        }

        // 5. Verify SHA-256, swap atomically, verify new binary (auto-rollback on fail),
        //    and optionally spawn detached takeover!
        let receipt =
            match AtomicBinarySwap::apply_staged(active_path, &staged_path, &artifact.sha256) {
                Ok(r) => r,
                Err(err) => {
                    let _ = fs::remove_file(&staged_path);
                    return Err(err);
                }
            };

        if let Err(reason) = verifier.verify(&receipt.active_path, &self.config.verify_args) {
            let _ = AtomicBinarySwap::rollback(&receipt);
            return Ok(AutoUpdateOutcome::RolledBack {
                attempted: artifact.version,
                reason,
            });
        }

        let spawned_takeover = if let Some(ref args) = self.config.takeover_args {
            if let Err(err) = spawn_detached_silent(&receipt.active_path, args) {
                let _ = AtomicBinarySwap::rollback(&receipt);
                return Ok(AutoUpdateOutcome::RolledBack {
                    attempted: artifact.version,
                    reason: format!("takeover spawn failed: {err}"),
                });
            }
            true
        } else {
            false
        };

        Ok(AutoUpdateOutcome::Updated {
            previous: self.config.current_version.clone(),
            installed: artifact.version,
            receipt,
            spawned_takeover,
        })
    }

    fn resolve_manifest(&self) -> Result<ReleaseManifest> {
        match &self.source {
            ReleaseSource::StaticManifest(m) => Ok(m.clone()),
            #[cfg(feature = "http-update")]
            ReleaseSource::ManifestUrl(url) => {
                crate::self_update::fetch_manifest(url, self.config.http_timeout)
            }
            #[cfg(feature = "http-update")]
            ReleaseSource::GitHubReleases {
                owner,
                repo,
                protocol_major,
                asset_prefix,
            } => fetch_github_release_manifest(
                &self.config.service,
                owner,
                repo,
                *protocol_major,
                asset_prefix.as_deref(),
                &self.config.target,
                self.config.http_timeout,
            ),
            #[cfg(not(feature = "http-update"))]
            ReleaseSource::ManifestUrl(_) | ReleaseSource::GitHubReleases { .. } => {
                Err(SidecarError::UpdateFailed(
                    "HTTP release sources require enabling the `http-update` feature on sidecarkit"
                        .to_owned(),
                ))
            }
        }
    }
}

#[cfg(feature = "http-update")]
fn fetch_github_release_manifest(
    service: &str,
    owner: &str,
    repo: &str,
    protocol_major: u32,
    asset_prefix: Option<&str>,
    target: &str,
    timeout: Duration,
) -> Result<ReleaseManifest> {
    #[derive(Deserialize)]
    struct GhAsset {
        name: String,
        browser_download_url: String,
    }
    #[derive(Deserialize)]
    struct GhRelease {
        tag_name: String,
        prerelease: bool,
        assets: Vec<GhAsset>,
    }

    let url = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .build();
    let agent: ureq::Agent = config.into();
    let body = agent
        .get(&url)
        .header(
            "User-Agent",
            format!("sidecarkit/{}", env!("CARGO_PKG_VERSION")),
        )
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| SidecarError::UpdateFailed(format!("GitHub releases query {url}: {e}")))?
        .body_mut()
        .read_to_string()
        .map_err(|e| SidecarError::UpdateFailed(format!("read GitHub release body: {e}")))?;

    let rel: GhRelease = serde_json::from_str(&body)?;
    let ver_str = rel.tag_name.trim().trim_start_matches('v');
    let version = Version::parse(ver_str)?;
    let channel = if rel.prerelease {
        ReleaseChannel::Beta
    } else {
        ReleaseChannel::Stable
    };

    let binary_asset = rel.assets.iter().find(|a| {
        let lower = a.name.to_ascii_lowercase();
        let prefix_ok = asset_prefix
            .map(|p| lower.starts_with(&p.to_ascii_lowercase()))
            .unwrap_or(true);
        prefix_ok && lower.contains(&target.to_ascii_lowercase()) && !lower.ends_with(".sha256")
    });

    let Some(bin) = binary_asset else {
        return Ok(ReleaseManifest {
            service: service.to_owned(),
            artifacts: Vec::new(),
        });
    };

    let sha_asset = rel.assets.iter().find(|a| {
        a.name == format!("{}.sha256", bin.name)
            || a.name.eq_ignore_ascii_case("SHA256SUMS")
            || a.name.eq_ignore_ascii_case("checksums.txt")
    });

    let Some(sha_a) = sha_asset else {
        return Err(SidecarError::UpdateFailed(format!(
            "no .sha256 or SHA256SUMS asset found alongside {} in {owner}/{repo}@{}",
            bin.name, rel.tag_name
        )));
    };

    let sha_text = agent
        .get(&sha_a.browser_download_url)
        .header(
            "User-Agent",
            format!("sidecarkit/{}", env!("CARGO_PKG_VERSION")),
        )
        .call()
        .map_err(|e| SidecarError::UpdateFailed(format!("fetch checksum asset: {e}")))?
        .body_mut()
        .read_to_string()
        .map_err(|e| SidecarError::UpdateFailed(format!("read checksum body: {e}")))?;

    let sha256 = parse_sha256_for_asset(&sha_text, &bin.name).ok_or_else(|| {
        SidecarError::UpdateFailed(format!(
            "could not parse SHA-256 digest for {} from {}",
            bin.name, sha_a.name
        ))
    })?;

    Ok(ReleaseManifest {
        service: service.to_owned(),
        artifacts: vec![ReleaseArtifact {
            version,
            channel,
            target: target.to_owned(),
            protocol_major,
            download_url: bin.browser_download_url.clone(),
            sha256,
        }],
    })
}

/// Parse a SHA-256 hex digest from either a single-digest `.sha256` file or a
/// multi-line `SHA256SUMS` / `checksums.txt` file for `asset_name`.
pub fn parse_sha256_for_asset(text: &str, asset_name: &str) -> Option<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() == 1 {
        let token = lines[0].split_whitespace().next()?;
        if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(token.to_ascii_lowercase());
        }
    }
    for line in lines {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let clean_name = name
            .trim_start_matches('*')
            .rsplit('/')
            .next()
            .unwrap_or(name);
        if clean_name == asset_name
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn is_env_truthy(key: &str) -> bool {
    std::env::var(key)
        .map(|v| {
            let t = v.trim();
            t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}

fn read_check_cache(path: &Path) -> Option<UpdateCheckCache> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_check_cache(path: &Path, cache: &UpdateCheckCache) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(cache)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::self_update::sha256_bytes;

    struct CopyDownloader(Vec<u8>);
    impl ArtifactDownloader for CopyDownloader {
        fn download_to(&self, _: &ReleaseArtifact, dest: &Path, _: Duration) -> Result<()> {
            fs::write(dest, &self.0)?;
            Ok(())
        }
    }

    struct FixedVerifier(std::result::Result<(), String>);
    impl BinaryVerifier for FixedVerifier {
        fn verify(&self, _: &Path, _: &[String]) -> std::result::Result<(), String> {
            self.0.clone()
        }
    }

    #[test]
    fn parse_sha256_supports_single_and_multi_line_checksum_files() {
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        assert_eq!(
            parse_sha256_for_asset(&format!("{h1}  foo.exe\n"), "foo.exe"),
            Some(h1.clone())
        );
        let sums = format!("{h1}  other.exe\n{h2} *target.exe\n");
        assert_eq!(parse_sha256_for_asset(&sums, "target.exe"), Some(h2));
    }

    #[test]
    fn auto_updater_updates_caches_cooldown_and_rolls_back_on_failed_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("dcc-mcp-server.exe");
        fs::write(&active, b"old-binary-0.2.0").unwrap();

        let new_bytes = b"new-binary-0.3.0".to_vec();
        let manifest = ReleaseManifest {
            service: "dcc-mcp-server".into(),
            artifacts: vec![ReleaseArtifact {
                version: Version::parse("0.3.0").unwrap(),
                channel: ReleaseChannel::Stable,
                target: current_target_triple().into(),
                protocol_major: 2,
                download_url: "https://example.invalid/new".into(),
                sha256: sha256_bytes(&new_bytes),
            }],
        };

        // 1. Failed verification must automatically roll back to old-binary-0.2.0!
        let cfg_fail = AutoUpdateConfig::new("dcc-mcp-server", Version::parse("0.2.0").unwrap(), 2)
            .with_runtime_dir(tmp.path())
            .with_check_interval(Duration::ZERO)
            .with_respect_test_guard(false);
        let updater_fail =
            AutoUpdater::new(cfg_fail, ReleaseSource::StaticManifest(manifest.clone()));
        let res_fail = updater_fail
            .check_and_apply_with(
                &active,
                &CopyDownloader(new_bytes.clone()),
                &FixedVerifier(Err("exit status 1".into())),
            )
            .unwrap();
        assert!(matches!(res_fail, AutoUpdateOutcome::RolledBack { .. }));
        assert_eq!(fs::read(&active).unwrap(), b"old-binary-0.2.0");

        // 2. Passing verification swaps cleanly and subsequent check hits cooldown!
        let cfg_ok = AutoUpdateConfig::new("dcc-mcp-server", Version::parse("0.2.0").unwrap(), 2)
            .with_runtime_dir(tmp.path())
            .with_check_interval(Duration::from_secs(3600))
            .with_respect_test_guard(false);
        // Clear cache from previous test run.
        let _ = fs::remove_file(cfg_ok.check_cache_path());
        let updater_ok = AutoUpdater::new(cfg_ok, ReleaseSource::StaticManifest(manifest));
        for _ in 0..2 {
            let notice = updater_ok
                .check_notice("dccmcp components ensure dcc-buddy --yes")
                .unwrap()
                .unwrap();
            assert_eq!(notice.latest_version, "0.3.0");
            assert_eq!(notice.current_version, "0.2.0");
            assert!(notice
                .to_string()
                .contains("dccmcp components ensure dcc-buddy --yes"));
            assert_eq!(fs::read(&active).unwrap(), b"old-binary-0.2.0");
        }
        let res_ok = updater_ok
            .check_and_apply_with(
                &active,
                &CopyDownloader(new_bytes.clone()),
                &FixedVerifier(Ok(())),
            )
            .unwrap();
        assert!(matches!(
            res_ok,
            AutoUpdateOutcome::Updated {
                ref installed,
                spawned_takeover: false,
                ..
            } if installed == &Version::parse("0.3.0").unwrap()
        ));
        assert_eq!(fs::read(&active).unwrap(), b"new-binary-0.3.0");

        let res_cool = updater_ok
            .check_and_apply_with(&active, &CopyDownloader(new_bytes), &FixedVerifier(Ok(())))
            .unwrap();
        assert!(matches!(
            res_cool,
            AutoUpdateOutcome::SkippedCooldown { .. }
        ));
    }
}
