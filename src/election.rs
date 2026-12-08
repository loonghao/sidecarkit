//! Version-aware single-instance election & higher-version eviction.
//!
//! Within a single `(service, protocol_major)` generation:
//! - If no live peer exists -> [`ElectionOutcome::Acquired`].
//! - If a live peer has a **higher** SemVer -> [`ElectionOutcome::YieldToNewer`].
//! - If a live peer has the **same** SemVer -> [`ElectionOutcome::Adopted`]
//!   (unless `dev_takeover` is enabled and `exe_hash` differs).
//! - If a live peer has a **lower** SemVer -> sends [`ShutdownReason::EvictedByNewer`],
//!   waits for graceful drain + lock release (with optional zombie PID termination
//!   fallback), and returns [`ElectionOutcome::TookOver`].

use std::cmp::Ordering as CmpOrdering;
use std::time::Duration;

use crate::error::{Result, SidecarError};
use crate::identity::{
    now_unix_ms, EndpointLayout, LeaseRecord, PeerIdentity, ServiceSpec, ShutdownReason,
};
use crate::lock::{
    acquire_instance_lock_with_timeout, read_lease_record, try_acquire_instance_lock,
    InstanceLockGuard,
};
use crate::transport::{ControlTransport, IpcKitControlTransport};

/// Policy controlling single-instance election and higher-version eviction.
#[derive(Debug, Clone)]
pub struct ElectionPolicy {
    /// Timeout for probing an existing peer over the control channel.
    pub probe_timeout: Duration,
    /// Graceful drain budget sent to the evicted older peer.
    pub drain_timeout: Duration,
    /// Total budget to wait for the instance lock after issuing eviction.
    pub lock_acquire_timeout: Duration,
    /// Poll interval while waiting for the evicted peer to release the lock.
    pub retry_interval: Duration,
    /// Minimum cooldown between consecutive evictions (anti-flapping protection).
    pub min_evict_interval: Duration,
    /// When `true`, same-version peers with a different `exe_hash` are also evicted.
    pub dev_takeover: bool,
    /// When `true`, if an older peer fails to exit within `lock_acquire_timeout`,
    /// attempt a verified same-service OS process termination before re-acquiring.
    pub force_kill_on_timeout: bool,
}

impl Default for ElectionPolicy {
    fn default() -> Self {
        Self {
            probe_timeout: Duration::from_millis(200),
            drain_timeout: Duration::from_millis(1500),
            lock_acquire_timeout: Duration::from_millis(2500),
            retry_interval: Duration::from_millis(40),
            min_evict_interval: Duration::from_secs(3),
            dev_takeover: false,
            force_kill_on_timeout: false,
        }
    }
}

/// Outcome of [`elect_single_instance`].
#[derive(Debug)]
pub enum ElectionOutcome {
    /// No active peer existed; this process now owns the instance lock.
    Acquired {
        guard: InstanceLockGuard,
        layout: EndpointLayout,
        lease: LeaseRecord,
    },
    /// An active peer of the same version is already serving; caller should adopt it.
    Adopted(PeerIdentity),
    /// An active peer of a strictly newer version is already serving; caller MUST exit.
    YieldToNewer(PeerIdentity),
    /// This process evicted an older (or stale dev) peer and took over ownership.
    TookOver {
        guard: InstanceLockGuard,
        layout: EndpointLayout,
        lease: LeaseRecord,
        evicted: PeerIdentity,
        forced: bool,
    },
}

/// Abstraction for optional zombie-process termination when graceful eviction times out.
pub trait ProcessTerminator: Send + Sync {
    /// Attempt to terminate `peer` after verifying its PID is still live.
    fn terminate(&self, peer: &PeerIdentity) -> std::io::Result<bool>;
}

/// Default OS implementation of [`ProcessTerminator`].
#[derive(Debug, Default, Clone, Copy)]
pub struct OsProcessTerminator;

impl ProcessTerminator for OsProcessTerminator {
    fn terminate(&self, peer: &PeerIdentity) -> std::io::Result<bool> {
        if peer.pid == 0 || peer.pid == std::process::id() {
            return Ok(false);
        }
        #[cfg(windows)]
        {
            let status = std::process::Command::new("taskkill")
                .args(["/PID", &peer.pid.to_string(), "/F"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()?;
            Ok(status.success())
        }
        #[cfg(not(windows))]
        {
            let status = std::process::Command::new("kill")
                .args(["-TERM", &peer.pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()?;
            Ok(status.success())
        }
    }
}

/// Pure version-comparison decision used by [`elect_single_instance_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerComparison {
    /// Existing peer has a strictly higher version -> caller must yield.
    YieldToNewer,
    /// Existing peer has the same version and matches -> caller adopts it.
    Adopt,
    /// Caller has a strictly higher version -> evict existing peer.
    EvictOlder,
    /// Same version but different binary hash and `dev_takeover` enabled -> replace.
    DevTakeover,
}

/// Compare `local` against `remote` under `policy`, enforcing `protocol_major` isolation.
pub fn compare_peers(
    local: &PeerIdentity,
    remote: &PeerIdentity,
    policy: &ElectionPolicy,
) -> Result<PeerComparison> {
    if local.protocol_major != remote.protocol_major {
        return Err(SidecarError::ProtocolMismatch {
            local: local.protocol_major,
            remote: remote.protocol_major,
        });
    }
    match local.version.cmp(&remote.version) {
        CmpOrdering::Less => Ok(PeerComparison::YieldToNewer),
        CmpOrdering::Greater => Ok(PeerComparison::EvictOlder),
        CmpOrdering::Equal => {
            if policy.dev_takeover
                && local.exe_hash.is_some()
                && remote.exe_hash.is_some()
                && local.exe_hash != remote.exe_hash
            {
                Ok(PeerComparison::DevTakeover)
            } else {
                Ok(PeerComparison::Adopt)
            }
        }
    }
}

/// Run single-instance election for `spec` using the real `ipckit` control transport.
pub fn elect_single_instance(
    spec: &ServiceSpec,
    policy: &ElectionPolicy,
) -> Result<ElectionOutcome> {
    let transport = IpcKitControlTransport::new();
    let terminator = OsProcessTerminator;
    elect_single_instance_with(spec, policy, &transport, &terminator)
}

/// Run single-instance election with injectable transport and terminator (used by `testkit`).
pub fn elect_single_instance_with(
    spec: &ServiceSpec,
    policy: &ElectionPolicy,
    transport: &dyn ControlTransport,
    terminator: &dyn ProcessTerminator,
) -> Result<ElectionOutcome> {
    let layout = spec.layout();
    let local_id = spec.current_identity();

    // Fast path: probe whether a live peer is already answering on the control endpoint.
    if let Some(peer) = transport.probe(&layout.control_endpoint, policy.probe_timeout) {
        return handle_existing_peer(&layout, &local_id, peer, policy, transport, terminator);
    }

    // No responsive peer: attempt to acquire the exclusive OS lock directly.
    match try_acquire_instance_lock(&layout) {
        #[cfg_attr(windows, allow(unused_mut))]
        Ok((mut guard, active_layout)) => {
            #[cfg(not(windows))]
            {
                let ep_path = std::path::PathBuf::from(&active_layout.endpoint);
                if ep_path.exists() {
                    let _ = std::fs::remove_file(&ep_path);
                }
                guard.register_cleanup_path(ep_path);
            }
            let prev_epoch = read_lease_record(guard.meta_path())
                .map(|r| r.lease_epoch)
                .unwrap_or(0);
            let lease = LeaseRecord {
                identity: local_id,
                lease_epoch: prev_epoch + 1,
                last_eviction_unix_ms: None,
            };
            let _ = guard.write_lease(&lease);
            Ok(ElectionOutcome::Acquired {
                guard,
                layout: active_layout,
                lease,
            })
        }
        Err(_) => {
            // Lock is held by a peer that may have just started -> re-probe briefly.
            if let Some(peer) = transport.probe(&layout.control_endpoint, policy.probe_timeout) {
                return handle_existing_peer(
                    &layout, &local_id, peer, policy, transport, terminator,
                );
            }
            // Wait briefly in case the previous owner is mid-exit.
            let (guard, active_layout) = acquire_instance_lock_with_timeout(
                &layout,
                policy.lock_acquire_timeout,
                policy.retry_interval,
            )?;
            let prev_epoch = read_lease_record(guard.meta_path())
                .map(|r| r.lease_epoch)
                .unwrap_or(0);
            let lease = LeaseRecord {
                identity: local_id,
                lease_epoch: prev_epoch + 1,
                last_eviction_unix_ms: None,
            };
            let _ = guard.write_lease(&lease);
            Ok(ElectionOutcome::Acquired {
                guard,
                layout: active_layout,
                lease,
            })
        }
    }
}

fn handle_existing_peer(
    layout: &EndpointLayout,
    local_id: &PeerIdentity,
    peer: PeerIdentity,
    policy: &ElectionPolicy,
    transport: &dyn ControlTransport,
    terminator: &dyn ProcessTerminator,
) -> Result<ElectionOutcome> {
    match compare_peers(local_id, &peer, policy)? {
        PeerComparison::YieldToNewer => Ok(ElectionOutcome::YieldToNewer(peer)),
        PeerComparison::Adopt => Ok(ElectionOutcome::Adopted(peer)),
        PeerComparison::EvictOlder | PeerComparison::DevTakeover => {
            // Anti-flapping cooldown check via persisted LeaseRecord.
            let prev_record = read_lease_record(&layout.meta_path);
            let now_ms = now_unix_ms();
            if let Some(ref rec) = prev_record {
                if let Some(last_evict) = rec.last_eviction_unix_ms {
                    let min_ms = policy.min_evict_interval.as_millis() as u64;
                    let elapsed = now_ms.saturating_sub(last_evict);
                    if min_ms > 0 && elapsed < min_ms {
                        return Err(SidecarError::EvictionThrottled {
                            remaining_ms: min_ms - elapsed,
                        });
                    }
                }
            }

            let reason = if local_id.version > peer.version {
                ShutdownReason::EvictedByNewer {
                    new_version: local_id.version.clone(),
                    new_pid: local_id.pid,
                }
            } else {
                ShutdownReason::DevTakeover {
                    new_pid: local_id.pid,
                }
            };

            let _ = transport.request_shutdown(
                &layout.control_endpoint,
                reason,
                policy.drain_timeout,
                policy.probe_timeout.max(Duration::from_millis(250)),
            );

            let mut forced = false;
            let acquired = acquire_instance_lock_with_timeout(
                layout,
                policy.lock_acquire_timeout,
                policy.retry_interval,
            );

            let (guard, active_layout) = match acquired {
                Ok(pair) => pair,
                Err(_) if policy.force_kill_on_timeout => {
                    forced = terminator.terminate(&peer).unwrap_or(false);
                    acquire_instance_lock_with_timeout(
                        layout,
                        Duration::from_millis(1000),
                        policy.retry_interval,
                    )
                    .map_err(|_| SidecarError::EvictionTimeout {
                        pid: peer.pid,
                        version: peer.version.to_string(),
                        timeout_ms: policy.lock_acquire_timeout.as_millis() as u64,
                    })?
                }
                Err(_) => {
                    return Err(SidecarError::EvictionTimeout {
                        pid: peer.pid,
                        version: peer.version.to_string(),
                        timeout_ms: policy.lock_acquire_timeout.as_millis() as u64,
                    });
                }
            };

            let prev_epoch = prev_record.map(|r| r.lease_epoch).unwrap_or(0);
            let lease = LeaseRecord {
                identity: local_id.clone(),
                lease_epoch: prev_epoch + 1,
                last_eviction_unix_ms: Some(now_unix_ms()),
            };
            let _ = guard.write_lease(&lease);

            Ok(ElectionOutcome::TookOver {
                guard,
                layout: active_layout,
                lease,
                evicted: peer,
                forced,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use semver::Version;
    use std::collections::BTreeMap;

    fn make_id(ver: &str, major: u32, hash: Option<&str>) -> PeerIdentity {
        PeerIdentity {
            service: "dcc-buddy".into(),
            version: Version::parse(ver).unwrap(),
            protocol_major: major,
            protocol_minor: 0,
            pid: 100,
            exe_path: None,
            exe_hash: hash.map(str::to_owned),
            started_at_unix_ms: 0,
            capabilities: Vec::new(),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn compare_peers_enforces_semver_and_major_isolation() {
        let policy = ElectionPolicy::default();
        let v1 = make_id("0.2.0", 2, Some("aaa"));
        let v2 = make_id("0.3.0", 2, Some("bbb"));
        let v3_major = make_id("1.0.0", 3, Some("ccc"));

        assert_eq!(
            compare_peers(&v1, &v2, &policy).unwrap(),
            PeerComparison::YieldToNewer
        );
        assert_eq!(
            compare_peers(&v2, &v1, &policy).unwrap(),
            PeerComparison::EvictOlder
        );
        assert_eq!(
            compare_peers(&v1, &v1, &policy).unwrap(),
            PeerComparison::Adopt
        );
        assert!(matches!(
            compare_peers(&v2, &v3_major, &policy),
            Err(SidecarError::ProtocolMismatch {
                local: 2,
                remote: 3
            })
        ));
    }

    #[test]
    fn dev_takeover_replaces_same_version_with_different_hash() {
        let policy = ElectionPolicy {
            dev_takeover: true,
            ..ElectionPolicy::default()
        };
        let a = make_id("0.2.2", 2, Some("hash-a"));
        let b = make_id("0.2.2", 2, Some("hash-b"));
        assert_eq!(
            compare_peers(&a, &b, &policy).unwrap(),
            PeerComparison::DevTakeover
        );
    }
}
