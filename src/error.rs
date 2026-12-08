//! Error types for `sidecarkit`.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Unified error type returned by `sidecarkit` lifecycle, lock, IPC, and
/// self-update operations.
#[derive(Debug, Error)]
pub enum SidecarError {
    /// Invalid service name or configuration parameter.
    #[error("invalid sidecar configuration: {0}")]
    InvalidConfig(String),

    /// Underlying OS I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// JSON serialization/deserialization error on control frames or metadata.
    #[error("protocol serialization error: {0}")]
    Json(#[from] serde_json::Error),

    /// Semantic version parsing error.
    #[error("invalid semantic version: {0}")]
    SemVer(#[from] semver::Error),

    /// Protocol major version mismatch between peers.
    #[error("incompatible protocol major version: local v{local}, remote v{remote}")]
    ProtocolMismatch { local: u32, remote: u32 },

    /// Failed to acquire the exclusive instance lock within the deadline.
    #[error("failed to acquire instance lock at {path} within {timeout_ms}ms")]
    LockTimeout { path: PathBuf, timeout_ms: u64 },

    /// Eviction of an older peer did not complete within the allowed budget.
    #[error(
        "eviction of older peer (pid={pid}, version={version}) timed out after {timeout_ms}ms"
    )]
    EvictionTimeout {
        pid: u32,
        version: String,
        timeout_ms: u64,
    },

    /// Eviction rejected due to anti-flapping cooldown.
    #[error("eviction throttled by anti-flapping cooldown ({remaining_ms}ms remaining)")]
    EvictionThrottled { remaining_ms: u64 },

    /// Control transport communication failed or timed out.
    #[error("control transport error: {0}")]
    Transport(String),

    /// Artifact integrity / SHA-256 verification failed during self-update.
    #[error("SHA-256 mismatch: expected {expected}, actual {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    /// Binary swap or rollback failed during self-update.
    #[error("self-update failed: {0}")]
    UpdateFailed(String),
}

/// Convenience result alias for `sidecarkit`.
pub type Result<T> = std::result::Result<T, SidecarError>;
