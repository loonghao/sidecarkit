//! Safe self-update primitives: release manifest matching, pure-Rust SHA-256
//! verification, cross-platform atomic binary swap (`.exe -> .exe.old` on
//! Windows), rollback, and seamless takeover launch.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::error::{Result, SidecarError};

/// Release distribution channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseChannel {
    Stable,
    Beta,
    Nightly,
}

/// One downloadable binary artifact inside a [`ReleaseManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseArtifact {
    pub version: Version,
    pub channel: ReleaseChannel,
    /// Rust target triple (e.g. `"x86_64-pc-windows-msvc"`, `"aarch64-apple-darwin"`).
    pub target: String,
    /// Wire protocol major version shipped by this binary.
    pub protocol_major: u32,
    pub download_url: String,
    /// Lowercase hex-encoded SHA-256 digest.
    pub sha256: String,
}

/// Signed/checksummed release manifest published by a sidecar service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub service: String,
    pub artifacts: Vec<ReleaseArtifact>,
}

impl ReleaseManifest {
    /// Select the highest compatible upgrade artifact strictly newer than `current_version`.
    ///
    /// When `allow_protocol_major_upgrade` is `false`, only artifacts sharing
    /// `current_protocol_major` are considered so incompatible protocol bumps
    /// never silently break running clients.
    pub fn select_upgrade(
        &self,
        current_version: &Version,
        current_protocol_major: u32,
        target: &str,
        channel: ReleaseChannel,
        allow_protocol_major_upgrade: bool,
    ) -> Option<&ReleaseArtifact> {
        self.artifacts
            .iter()
            .filter(|a| a.target == target && a.channel == channel)
            .filter(|a| allow_protocol_major_upgrade || a.protocol_major == current_protocol_major)
            .filter(|a| &a.version > current_version)
            .max_by(|a, b| a.version.cmp(&b.version))
    }
}

/// Receipt produced by [`AtomicBinarySwap::apply_staged`], enabling instant
/// rollback if the newly swapped binary fails startup verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapReceipt {
    pub active_path: PathBuf,
    pub backup_path: PathBuf,
    pub verified_sha256: String,
}

/// Cross-platform atomic binary swapper that handles Windows' restriction
/// against overwriting a running `.exe` by renaming it to `*.old` first.
pub struct AtomicBinarySwap;

impl AtomicBinarySwap {
    /// Compute the canonical backup path (`<active>.old`) for `active_path`.
    pub fn backup_path_for(active_path: &Path) -> PathBuf {
        let mut os = active_path.as_os_str().to_os_string();
        os.push(".old");
        PathBuf::from(os)
    }

    /// Verify `staged_path` against `expected_sha256` (case-insensitive hex),
    /// move `active_path` to `<active_path>.old`, and move `staged_path` into
    /// `active_path`.
    ///
    /// On Unix, preserves executable permissions (`0o755`) if needed.
    pub fn apply_staged(
        active_path: &Path,
        staged_path: &Path,
        expected_sha256: &str,
    ) -> Result<SwapReceipt> {
        let actual = sha256_file(staged_path)?;
        let expected = expected_sha256.trim().to_ascii_lowercase();
        if actual != expected {
            return Err(SidecarError::ChecksumMismatch { expected, actual });
        }

        let backup_path = Self::backup_path_for(active_path);
        if backup_path.exists() {
            let _ = fs::remove_file(&backup_path);
        }

        if active_path.exists() {
            fs::rename(active_path, &backup_path).map_err(|e| {
                SidecarError::UpdateFailed(format!(
                    "failed to move active binary {} -> {}: {e}",
                    active_path.display(),
                    backup_path.display()
                ))
            })?;
        }

        if let Err(err) = move_file(staged_path, active_path) {
            // Best-effort restore of previous active binary.
            if backup_path.exists() && !active_path.exists() {
                let _ = fs::rename(&backup_path, active_path);
            }
            return Err(SidecarError::UpdateFailed(format!(
                "failed to install staged binary {} -> {}: {err}",
                staged_path.display(),
                active_path.display()
            )));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = fs::metadata(active_path) {
                let mut perms = meta.permissions();
                perms.set_mode(perms.mode() | 0o755);
                let _ = fs::set_permissions(active_path, perms);
            }
        }

        Ok(SwapReceipt {
            active_path: active_path.to_path_buf(),
            backup_path,
            verified_sha256: actual,
        })
    }

    /// Roll back a previously applied swap by restoring `backup_path` to `active_path`.
    pub fn rollback(receipt: &SwapReceipt) -> Result<()> {
        if !receipt.backup_path.exists() {
            return Err(SidecarError::UpdateFailed(format!(
                "backup binary {} not found for rollback",
                receipt.backup_path.display()
            )));
        }
        let failed_path = {
            let mut os = receipt.active_path.as_os_str().to_os_string();
            os.push(".failed");
            PathBuf::from(os)
        };
        if receipt.active_path.exists() {
            let _ = fs::remove_file(&failed_path);
            fs::rename(&receipt.active_path, &failed_path).map_err(|e| {
                SidecarError::UpdateFailed(format!("failed to park bad binary: {e}"))
            })?;
        }
        fs::rename(&receipt.backup_path, &receipt.active_path).map_err(|e| {
            SidecarError::UpdateFailed(format!("failed to restore backup binary: {e}"))
        })?;
        let _ = fs::remove_file(&failed_path);
        Ok(())
    }

    /// Clean up any leftover `<active>.old` backup on the next healthy startup.
    pub fn cleanup_old(active_path: &Path) -> bool {
        let backup = Self::backup_path_for(active_path);
        if backup.exists() {
            fs::remove_file(backup).is_ok()
        } else {
            false
        }
    }

    /// Apply a verified staged binary and immediately spawn it detached so the
    /// newly installed higher version runs single-instance election and evicts
    /// the older running daemon cleanly.
    pub fn apply_and_spawn_takeover(
        active_path: &Path,
        staged_path: &Path,
        expected_sha256: &str,
        takeover_args: &[String],
    ) -> Result<SwapReceipt> {
        let receipt = Self::apply_staged(active_path, staged_path, expected_sha256)?;
        if let Err(err) =
            crate::guardian::spawn_detached_silent(&receipt.active_path, takeover_args)
        {
            let _ = Self::rollback(&receipt);
            return Err(err);
        }
        Ok(receipt)
    }
}

/// Fetch a [`ReleaseManifest`] JSON document over HTTPS using blocking `ureq`
/// (requires the optional `http-update` feature).
#[cfg(feature = "http-update")]
pub fn fetch_manifest(manifest_url: &str, timeout: std::time::Duration) -> Result<ReleaseManifest> {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .build();
    let agent: ureq::Agent = config.into();
    let body = agent
        .get(manifest_url)
        .call()
        .map_err(|e| SidecarError::UpdateFailed(format!("fetch manifest {manifest_url}: {e}")))?
        .body_mut()
        .read_to_string()
        .map_err(|e| SidecarError::UpdateFailed(format!("read manifest body: {e}")))?;
    Ok(serde_json::from_str(&body)?)
}

/// Download a [`ReleaseArtifact`] to `staged_path`, verify its SHA-256 checksum,
/// atomically swap it into `active_path`, and optionally spawn it for live takeover
/// (requires the optional `http-update` feature).
#[cfg(feature = "http-update")]
pub fn download_and_apply_artifact(
    artifact: &ReleaseArtifact,
    active_path: &Path,
    staging_dir: &Path,
    timeout: std::time::Duration,
    takeover_args: Option<&[String]>,
) -> Result<SwapReceipt> {
    fs::create_dir_all(staging_dir)?;
    let staged_path = staging_dir.join(format!(
        "update-{}-{}.staged",
        artifact.version,
        std::process::id()
    ));

    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .build();
    let agent: ureq::Agent = config.into();
    let mut response = agent.get(&artifact.download_url).call().map_err(|e| {
        SidecarError::UpdateFailed(format!("download {}: {e}", artifact.download_url))
    })?;

    let mut out = fs::File::create(&staged_path)?;
    std::io::copy(&mut response.body_mut().as_reader(), &mut out)?;
    drop(out);

    let res = match takeover_args {
        Some(args) => AtomicBinarySwap::apply_and_spawn_takeover(
            active_path,
            &staged_path,
            &artifact.sha256,
            args,
        ),
        None => AtomicBinarySwap::apply_staged(active_path, &staged_path, &artifact.sha256),
    };
    if res.is_err() {
        let _ = fs::remove_file(&staged_path);
    }
    res
}

fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Cross-device fallback (e.g. /tmp -> /usr/local/bin or C: -> G:).
            fs::copy(from, to)?;
            let _ = fs::remove_file(from);
            Ok(())
        }
    }
}

/// Compute lowercase hex SHA-256 of a file using a zero-dependency pure-Rust
/// FIPS 180-4 implementation.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize_hex())
}

/// Compute lowercase hex SHA-256 of an in-memory byte slice.
pub fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

// Minimal, zero-dependency FIPS 180-4 SHA-256 implementation.
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    fn finalize_hex(mut self) -> String {
        let total_bits = self.total_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut out, "{word:08x}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn atomic_swap_verifies_checksum_swaps_rolls_back_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let active = tmp.path().join("dcc-buddy-daemon.exe");
        let staged = tmp.path().join("dcc-buddy-daemon.new.exe");
        fs::write(&active, b"old-binary-v0.2.0").unwrap();
        fs::write(&staged, b"new-binary-v0.3.0").unwrap();

        // Wrong checksum must reject without touching active binary.
        let err = AtomicBinarySwap::apply_staged(&active, &staged, "0000").unwrap_err();
        assert!(matches!(err, SidecarError::ChecksumMismatch { .. }));
        assert_eq!(fs::read(&active).unwrap(), b"old-binary-v0.2.0");

        // Correct checksum swaps cleanly and creates `.old` backup.
        let digest = sha256_bytes(b"new-binary-v0.3.0");
        let receipt = AtomicBinarySwap::apply_staged(&active, &staged, &digest).unwrap();
        assert_eq!(fs::read(&active).unwrap(), b"new-binary-v0.3.0");
        assert_eq!(
            fs::read(&receipt.backup_path).unwrap(),
            b"old-binary-v0.2.0"
        );

        // Rollback restores original binary.
        AtomicBinarySwap::rollback(&receipt).unwrap();
        assert_eq!(fs::read(&active).unwrap(), b"old-binary-v0.2.0");
        assert!(!receipt.backup_path.exists());
    }

    #[test]
    fn manifest_respects_protocol_major_isolation_by_default() {
        let manifest = ReleaseManifest {
            service: "dcc-buddy".into(),
            artifacts: vec![
                ReleaseArtifact {
                    version: Version::parse("0.2.5").unwrap(),
                    channel: ReleaseChannel::Stable,
                    target: "x86_64-pc-windows-msvc".into(),
                    protocol_major: 2,
                    download_url: "https://example.invalid/0.2.5".into(),
                    sha256: "abc".into(),
                },
                ReleaseArtifact {
                    version: Version::parse("1.0.0").unwrap(),
                    channel: ReleaseChannel::Stable,
                    target: "x86_64-pc-windows-msvc".into(),
                    protocol_major: 3,
                    download_url: "https://example.invalid/1.0.0".into(),
                    sha256: "def".into(),
                },
            ],
        };

        let cur = Version::parse("0.2.2").unwrap();
        let same_major = manifest
            .select_upgrade(
                &cur,
                2,
                "x86_64-pc-windows-msvc",
                ReleaseChannel::Stable,
                false,
            )
            .unwrap();
        assert_eq!(same_major.version, Version::parse("0.2.5").unwrap());

        let any_major = manifest
            .select_upgrade(
                &cur,
                2,
                "x86_64-pc-windows-msvc",
                ReleaseChannel::Stable,
                true,
            )
            .unwrap();
        assert_eq!(any_major.version, Version::parse("1.0.0").unwrap());
    }
}
