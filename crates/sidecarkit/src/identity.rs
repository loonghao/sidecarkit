//! Service identity, protocol-major endpoint isolation, and control-plane wire types.
//!
//! Every sidecar is uniquely scoped by `(service_name, protocol_major)`:
//! - Windows endpoint: `\\.\pipe\{service}-v{major}`
//! - Unix endpoint: `{runtime_dir}/{service}-v{major}.sock`
//! - Lock file: `{runtime_dir}/{service}-v{major}.lock`
//! - Metadata file: `{runtime_dir}/{service}-v{major}.meta.json`
//!
//! Because `protocol_major` is embedded in both the IPC endpoint and lock path,
//! incompatible protocol generations (e.g. `v1` and `v2`) coexist safely without
//! ever colliding or evicting one another.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SidecarError};

/// Exit code indicating the daemon exited cleanly because a newer version
/// evicted it. Guardians MUST NOT restart a child that exits with this code.
pub const EXIT_EVICTED: i32 = 42;

/// Exit code indicating a fatal configuration error. Guardians MUST NOT restart.
pub const EXIT_CONFIG_ERROR: i32 = 78;

/// Maximum JSONL control frame size (64 KiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 64 * 1024;

/// Static specification describing a local sidecar service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    /// Canonical lowercase service identifier (e.g. `"dcc-buddy"`, `"dcc-mcp-server"`).
    pub name: String,
    /// Application semantic version (used for higher-version-wins election).
    pub version: Version,
    /// Wire protocol major version. Different majors are strictly isolated.
    pub protocol_major: u32,
    /// Wire protocol minor version (backwards-compatible additions within a major).
    pub protocol_minor: u32,
    /// Optional runtime directory override (defaults to `~/.{namespace}` or `~/.dcc-mcp` / temp).
    pub runtime_dir: Option<PathBuf>,
    /// Optional explicit IPC endpoint override (bypasses default path generation).
    pub endpoint_override: Option<String>,
    /// Optional service capabilities advertised in `PeerIdentity`.
    pub capabilities: Vec<String>,
    /// Optional environment variable prefix (e.g. `"DCC_BUDDY"` -> `DCC_BUDDY_MODE`).
    pub env_prefix: Option<String>,
}

impl ServiceSpec {
    /// Create a validated [`ServiceSpec`] for `name`, `version`, and `protocol_major`.
    pub fn new(name: impl Into<String>, version: Version, protocol_major: u32) -> Result<Self> {
        let name = name.into().trim().to_ascii_lowercase();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return Err(SidecarError::InvalidConfig(format!(
                "service name must be non-empty ASCII [a-z0-9_-], got {name:?}"
            )));
        }
        if protocol_major == 0 {
            return Err(SidecarError::InvalidConfig(
                "protocol_major must be >= 1".to_owned(),
            ));
        }
        let env_prefix = Some(name.replace('-', "_").to_ascii_uppercase());
        Ok(Self {
            name,
            version,
            protocol_major,
            protocol_minor: 0,
            runtime_dir: None,
            endpoint_override: None,
            capabilities: Vec::new(),
            env_prefix,
        })
    }

    /// Parse `version` from a SemVer string and build a [`ServiceSpec`].
    pub fn parse(name: impl Into<String>, version: &str, protocol_major: u32) -> Result<Self> {
        let ver = Version::parse(version)?;
        Self::new(name, ver, protocol_major)
    }

    /// Set backwards-compatible protocol minor version.
    pub fn with_protocol_minor(mut self, minor: u32) -> Self {
        self.protocol_minor = minor;
        self
    }

    /// Override the runtime directory used for lock, metadata, and Unix socket files.
    pub fn with_runtime_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.runtime_dir = Some(dir.into());
        self
    }

    /// Override the resolved IPC endpoint explicitly (useful for tests or custom pipes).
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint_override = Some(endpoint.into());
        self
    }

    /// Advertise optional capability strings in peer handshakes.
    pub fn with_capabilities<I, S>(mut self, caps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.capabilities = caps.into_iter().map(Into::into).collect();
        self
    }

    /// Override the environment variable prefix (e.g. `"DCC_BUDDY"`).
    pub fn with_env_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.env_prefix = Some(prefix.into());
        self
    }

    /// Compute the deterministic, protocol-major-isolated [`EndpointLayout`].
    pub fn layout(&self) -> EndpointLayout {
        EndpointLayout::resolve(self)
    }

    /// Build a live [`PeerIdentity`] snapshot for the current process.
    pub fn current_identity(&self) -> PeerIdentity {
        let exe_path = std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let exe_hash = exe_path
            .as_deref()
            .and_then(|p| compute_file_fnv1a_hex(Path::new(p)).ok());
        PeerIdentity {
            service: self.name.clone(),
            version: self.version.clone(),
            protocol_major: self.protocol_major,
            protocol_minor: self.protocol_minor,
            pid: std::process::id(),
            exe_path,
            exe_hash,
            started_at_unix_ms: now_unix_ms(),
            capabilities: self.capabilities.clone(),
            extra: BTreeMap::new(),
        }
    }
}

/// Deterministic paths for one `(service, protocol_major)` generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointLayout {
    /// Directory containing lock, metadata, and (on Unix) socket files.
    pub runtime_dir: PathBuf,
    /// Primary IPC endpoint (`\\.\pipe\{service}-v{major}` on Windows, `.sock` on Unix).
    pub endpoint: String,
    /// Dedicated admin/control IPC endpoint (`{endpoint}-ctl` or same endpoint if unified).
    pub control_endpoint: String,
    /// Exclusive single-instance lock file path.
    pub lock_path: PathBuf,
    /// Spawn-serialization lock file path (prevents thundering herd on `ensure_running`).
    pub spawn_lock_path: PathBuf,
    /// Peer metadata & lease file path (stores `LeaseRecord` for diagnostics & anti-flapping).
    pub meta_path: PathBuf,
}

impl EndpointLayout {
    /// Resolve deterministic paths for `spec`, honoring `SIDECARKIT_RUNTIME_DIR`
    /// and per-service `{PREFIX}_ENDPOINT` overrides.
    pub fn resolve(spec: &ServiceSpec) -> Self {
        let runtime_dir = spec
            .runtime_dir
            .clone()
            .or_else(|| {
                std::env::var("SIDECARKIT_RUNTIME_DIR")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(default_runtime_dir);

        let stem = format!("{}-v{}", spec.name, spec.protocol_major);

        let env_ep = spec
            .env_prefix
            .as_deref()
            .and_then(|p| std::env::var(format!("{p}_ENDPOINT")).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let endpoint = spec
            .endpoint_override
            .clone()
            .or(env_ep)
            .unwrap_or_else(|| default_endpoint(&runtime_dir, &stem));

        let control_endpoint = control_endpoint_for(&endpoint);

        // If the endpoint was overridden (e.g. parallel tests), hash it into the lock
        // filename so isolated endpoints never contend on the same lock file.
        let lock_stem = if spec.endpoint_override.is_some() {
            format!("{stem}-{:016x}", fnv1a_64(endpoint.as_bytes()))
        } else {
            stem
        };

        Self {
            lock_path: runtime_dir.join(format!("{lock_stem}.lock")),
            spawn_lock_path: runtime_dir.join(format!("{lock_stem}.spawn.lock")),
            meta_path: runtime_dir.join(format!("{lock_stem}.meta.json")),
            runtime_dir,
            endpoint,
            control_endpoint,
        }
    }

    /// Fallback layout in `std::env::temp_dir()` for read-only `$HOME` containers.
    pub fn fallback_in_temp(&self) -> Self {
        let tmp_dir = std::env::temp_dir().join("sidecarkit");
        let rebase = |p: &Path| -> PathBuf {
            let name = p
                .file_name()
                .map(|n| n.to_owned())
                .unwrap_or_else(|| "sidecar.lock".into());
            tmp_dir.join(name)
        };
        #[cfg(not(windows))]
        let endpoint = {
            let ep_path = Path::new(&self.endpoint);
            if ep_path.starts_with(&self.runtime_dir) {
                rebase(ep_path).to_string_lossy().into_owned()
            } else {
                self.endpoint.clone()
            }
        };
        #[cfg(windows)]
        let endpoint = self.endpoint.clone();

        Self {
            control_endpoint: control_endpoint_for(&endpoint),
            endpoint,
            lock_path: rebase(&self.lock_path),
            spawn_lock_path: rebase(&self.spawn_lock_path),
            meta_path: rebase(&self.meta_path),
            runtime_dir: tmp_dir,
        }
    }
}

/// Default runtime directory: `~/.sidecarkit` (or `temp_dir()/sidecarkit` if no HOME).
pub fn default_runtime_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        let trimmed = home.trim().trim_end_matches(['/', '\\']);
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join(".sidecarkit");
        }
    }
    std::env::temp_dir().join("sidecarkit")
}

#[cfg(windows)]
fn default_endpoint(_runtime_dir: &Path, stem: &str) -> String {
    format!(r"\\.\pipe\{stem}")
}

#[cfg(not(windows))]
fn default_endpoint(runtime_dir: &Path, stem: &str) -> String {
    runtime_dir
        .join(format!("{stem}.sock"))
        .to_string_lossy()
        .into_owned()
}

fn control_endpoint_for(endpoint: &str) -> String {
    if let Some(base) = endpoint.strip_suffix(".sock") {
        format!("{base}.ctl.sock")
    } else {
        format!("{endpoint}-ctl")
    }
}

/// Identity reported by a live sidecar daemon during probing or handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerIdentity {
    pub service: String,
    pub version: Version,
    pub protocol_major: u32,
    #[serde(default)]
    pub protocol_minor: u32,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe_hash: Option<String>,
    #[serde(default)]
    pub started_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, String>,
}

/// Persisted metadata record written alongside the instance lock for diagnostics
/// and anti-flapping eviction cooldown enforcement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRecord {
    pub identity: PeerIdentity,
    /// Monotonically incremented each time ownership changes via eviction.
    pub lease_epoch: u64,
    /// Timestamp (ms since Unix epoch) of the most recent takeover/eviction.
    pub last_eviction_unix_ms: Option<u64>,
}

/// Reason attached to a graceful [`AdminCommand::Shutdown`] request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShutdownReason {
    /// Evicted by a strictly newer application version.
    EvictedByNewer { new_version: Version, new_pid: u32 },
    /// Replaced during development because `exe_hash` changed.
    DevTakeover { new_pid: u32 },
    /// Operator or CLI requested stop.
    AdminStop,
    /// Service became idle past its configured TTL.
    IdleTimeout,
    /// Parent or owner process exited (triggered by `OwnerWatchdog`).
    OwnerExited { owner_pid: u32 },
}

/// Control-plane commands sent over the JSONL admin channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum AdminCommand {
    /// Lightweight liveness & identity probe.
    Ping { token: u64 },
    /// Request full [`PeerIdentity`] and current lease state.
    Identity { token: u64 },
    /// Ask the peer to gracefully drain and exit.
    Shutdown {
        token: u64,
        reason: ShutdownReason,
        drain_timeout_ms: u64,
    },
    /// Ask an already-running same-version desktop/daemon peer to focus its window or handle an activation payload.
    Wakeup {
        token: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<String>,
    },
}

impl AdminCommand {
    /// Encode as a single newline-delimited JSON line.
    pub fn to_jsonl(&self) -> Result<String> {
        let mut s = serde_json::to_string(self)?;
        s.push('\n');
        Ok(s)
    }

    /// Decode a JSONL line into an [`AdminCommand`].
    pub fn from_jsonl(line: &str) -> Result<Self> {
        Ok(serde_json::from_str(line.trim())?)
    }
}

/// Control-plane responses returned by a live sidecar daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum AdminReply {
    /// Reply to [`AdminCommand::Ping`] or [`AdminCommand::Identity`].
    Identity { token: u64, identity: PeerIdentity },
    /// Reply acknowledging a [`AdminCommand::Shutdown`] request.
    ShutdownAck {
        token: u64,
        accepted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Reply acknowledging a [`AdminCommand::Wakeup`] request.
    WakeupAck { token: u64, accepted: bool },
    /// Protocol or dispatch error.
    Error { token: u64, message: String },
}

impl AdminReply {
    /// Encode as a single newline-delimited JSON line.
    pub fn to_jsonl(&self) -> Result<String> {
        let mut s = serde_json::to_string(self)?;
        s.push('\n');
        Ok(s)
    }

    /// Decode a JSONL line into an [`AdminReply`].
    pub fn from_jsonl(line: &str) -> Result<Self> {
        Ok(serde_json::from_str(line.trim())?)
    }
}

/// Current Unix epoch time in milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Fast 64-bit FNV-1a hash (used for lock disambiguation and quick exe fingerprinting).
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Compute a fast FNV-1a hex fingerprint of a file (e.g. executable binary).
pub fn compute_file_fnv1a_hex(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    Ok(format!("{hash:016x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_major_isolates_endpoints_and_locks() {
        let dir = PathBuf::from("/tmp/sidecarkit-test");
        let v1 = ServiceSpec::parse("dcc-buddy", "1.2.0", 1)
            .unwrap()
            .with_runtime_dir(&dir)
            .layout();
        let v2 = ServiceSpec::parse("dcc-buddy", "2.0.0", 2)
            .unwrap()
            .with_runtime_dir(&dir)
            .layout();

        assert_ne!(v1.endpoint, v2.endpoint);
        assert_ne!(v1.control_endpoint, v2.control_endpoint);
        assert_ne!(v1.lock_path, v2.lock_path);
        assert_ne!(v1.meta_path, v2.meta_path);
        assert!(v1.endpoint.contains("dcc-buddy-v1"));
        assert!(v2.endpoint.contains("dcc-buddy-v2"));
    }

    #[test]
    fn rejects_invalid_service_name_or_zero_major() {
        assert!(ServiceSpec::parse("", "1.0.0", 1).is_err());
        assert!(ServiceSpec::parse("bad/name", "1.0.0", 1).is_err());
        assert!(ServiceSpec::parse("good-name", "1.0.0", 0).is_err());
    }

    #[test]
    fn admin_command_and_reply_roundtrip() {
        let cmd = AdminCommand::Shutdown {
            token: 9,
            reason: ShutdownReason::EvictedByNewer {
                new_version: Version::new(0, 3, 0),
                new_pid: 4321,
            },
            drain_timeout_ms: 1500,
        };
        let line = cmd.to_jsonl().unwrap();
        assert_eq!(AdminCommand::from_jsonl(&line).unwrap(), cmd);

        let reply = AdminReply::ShutdownAck {
            token: 9,
            accepted: true,
            message: Some("draining".into()),
        };
        let rline = reply.to_jsonl().unwrap();
        assert_eq!(AdminReply::from_jsonl(&rline).unwrap(), reply);
    }
}
