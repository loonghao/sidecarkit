//! Deterministic in-memory testkit for simulating peer elections, evictions,
//! hung/zombie daemons, and protocol-major isolation without OS timing flakiness.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::election::ProcessTerminator;
use crate::error::Result;
use crate::identity::{PeerIdentity, ShutdownReason};
use crate::lock::InstanceLockGuard;
use crate::transport::ControlTransport;

/// In-memory [`ControlTransport`] that simulates a live peer and optionally
/// drops a held [`InstanceLockGuard`] when shutdown is requested.
#[derive(Default)]
pub struct MockControlTransport {
    peer: Arc<Mutex<Option<PeerIdentity>>>,
    held_lock: Arc<Mutex<Option<InstanceLockGuard>>>,
    shutdown_requests: Arc<Mutex<Vec<ShutdownReason>>>,
    wakeup_requests: Arc<Mutex<Vec<Option<String>>>>,
    ignore_shutdown: bool,
}

impl MockControlTransport {
    /// Create a mock transport representing a live `peer` holding `lock`.
    pub fn with_peer(peer: PeerIdentity, lock: Option<InstanceLockGuard>) -> Self {
        Self {
            peer: Arc::new(Mutex::new(Some(peer))),
            held_lock: Arc::new(Mutex::new(lock)),
            shutdown_requests: Arc::new(Mutex::new(Vec::new())),
            wakeup_requests: Arc::new(Mutex::new(Vec::new())),
            ignore_shutdown: false,
        }
    }

    /// Simulate a hung/zombie peer that ignores graceful shutdown requests.
    pub fn ignoring_shutdown(mut self) -> Self {
        self.ignore_shutdown = true;
        self
    }

    /// Snapshot of all [`ShutdownReason`] frames received by this mock peer.
    pub fn recorded_shutdowns(&self) -> Vec<ShutdownReason> {
        self.shutdown_requests.lock().unwrap().clone()
    }

    /// Snapshot of all wakeup payloads received by this mock peer.
    pub fn recorded_wakeups(&self) -> Vec<Option<String>> {
        self.wakeup_requests.lock().unwrap().clone()
    }

    /// Clone of the lock handle so a [`MockProcessTerminator`] can release it on forced kill.
    pub fn lock_handle(&self) -> Arc<Mutex<Option<InstanceLockGuard>>> {
        Arc::clone(&self.held_lock)
    }
}

impl ControlTransport for MockControlTransport {
    fn probe(&self, _control_endpoint: &str, _timeout: Duration) -> Option<PeerIdentity> {
        self.peer.lock().unwrap().clone()
    }

    fn request_shutdown(
        &self,
        _control_endpoint: &str,
        reason: ShutdownReason,
        _drain_timeout: Duration,
        _io_timeout: Duration,
    ) -> Result<bool> {
        self.shutdown_requests.lock().unwrap().push(reason);
        if self.ignore_shutdown {
            return Ok(false);
        }
        // Release the simulated peer's lock and clear its presence.
        *self.peer.lock().unwrap() = None;
        *self.held_lock.lock().unwrap() = None;
        Ok(true)
    }

    fn request_wakeup(
        &self,
        _control_endpoint: &str,
        payload: Option<String>,
        _io_timeout: Duration,
    ) -> Result<bool> {
        if self.peer.lock().unwrap().is_none() {
            return Ok(false);
        }
        self.wakeup_requests.lock().unwrap().push(payload);
        Ok(true)
    }
}

/// In-memory [`ProcessTerminator`] that records forced kills and releases a
/// simulated peer's lock when invoked.
#[derive(Default)]
pub struct MockProcessTerminator {
    killed_pids: Arc<Mutex<Vec<u32>>>,
    held_lock: Option<Arc<Mutex<Option<InstanceLockGuard>>>>,
}

impl MockProcessTerminator {
    pub fn with_lock_handle(held_lock: Arc<Mutex<Option<InstanceLockGuard>>>) -> Self {
        Self {
            killed_pids: Arc::new(Mutex::new(Vec::new())),
            held_lock: Some(held_lock),
        }
    }

    pub fn killed_pids(&self) -> Vec<u32> {
        self.killed_pids.lock().unwrap().clone()
    }
}

impl ProcessTerminator for MockProcessTerminator {
    fn terminate(&self, peer: &PeerIdentity) -> std::io::Result<bool> {
        self.killed_pids.lock().unwrap().push(peer.pid);
        if let Some(ref handle) = self.held_lock {
            *handle.lock().unwrap() = None;
        }
        Ok(true)
    }
}
