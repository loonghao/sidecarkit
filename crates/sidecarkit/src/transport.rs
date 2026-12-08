//! Control-plane IPC transport backed by `ipckit` (`LocalFrameStream` / `LocalFrameListener`).

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::error::{Result, SidecarError};
use crate::identity::{
    AdminCommand, AdminReply, PeerIdentity, ShutdownReason, MAX_CONTROL_FRAME_BYTES,
};

/// Client-side control transport abstraction so election logic works over real
/// `ipckit` pipes/sockets AND deterministic in-memory mocks in `testkit`.
pub trait ControlTransport: Send + Sync {
    /// Probe a running peer at `control_endpoint` and return its [`PeerIdentity`].
    fn probe(&self, control_endpoint: &str, timeout: Duration) -> Option<PeerIdentity>;

    /// Request graceful shutdown of the peer at `control_endpoint`.
    fn request_shutdown(
        &self,
        control_endpoint: &str,
        reason: ShutdownReason,
        drain_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<bool>;

    /// Send an activation / focus [`AdminCommand::Wakeup`] to an adopted peer.
    fn request_wakeup(
        &self,
        _control_endpoint: &str,
        _payload: Option<String>,
        _io_timeout: Duration,
    ) -> Result<bool> {
        Ok(false)
    }
}

/// Callback invoked on the control listener thread when a peer sends [`AdminCommand::Wakeup`].
pub type WakeupCallback = Arc<dyn Fn(Option<String>) + Send + Sync>;

/// Real OS control transport backed by [`ipckit::LocalFrameStream`].
#[derive(Debug, Default)]
pub struct IpcKitControlTransport {
    next_token: AtomicU64,
}

impl IpcKitControlTransport {
    pub fn new() -> Self {
        Self {
            next_token: AtomicU64::new(1),
        }
    }

    fn alloc_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::Relaxed)
    }

    fn roundtrip(
        &self,
        control_endpoint: &str,
        cmd: &AdminCommand,
        timeout: Duration,
    ) -> Result<AdminReply> {
        let mut stream = ipckit::LocalFrameStream::connect(control_endpoint)
            .map_err(|e| SidecarError::Transport(e.to_string()))?;
        let frame = cmd.to_jsonl()?;
        stream
            .write_all_timeout(frame.as_bytes(), timeout.max(Duration::from_millis(50)))
            .map_err(|e| SidecarError::Transport(e.to_string()))?;
        let line = stream
            .read_line_timeout(timeout, MAX_CONTROL_FRAME_BYTES)
            .map_err(|e| SidecarError::Transport(e.to_string()))?
            .ok_or_else(|| SidecarError::Transport("control peer closed without reply".into()))?;
        AdminReply::from_jsonl(&line)
    }
}

impl ControlTransport for IpcKitControlTransport {
    fn probe(&self, control_endpoint: &str, timeout: Duration) -> Option<PeerIdentity> {
        let token = self.alloc_token();
        match self.roundtrip(control_endpoint, &AdminCommand::Identity { token }, timeout) {
            Ok(AdminReply::Identity { token: t, identity }) if t == token => Some(identity),
            _ => None,
        }
    }

    fn request_shutdown(
        &self,
        control_endpoint: &str,
        reason: ShutdownReason,
        drain_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<bool> {
        let token = self.alloc_token();
        let cmd = AdminCommand::Shutdown {
            token,
            reason,
            drain_timeout_ms: drain_timeout.as_millis() as u64,
        };
        match self.roundtrip(control_endpoint, &cmd, io_timeout)? {
            AdminReply::ShutdownAck {
                token: t, accepted, ..
            } if t == token => Ok(accepted),
            AdminReply::Error { message, .. } => Err(SidecarError::Transport(message)),
            other => Err(SidecarError::Transport(format!(
                "unexpected reply to shutdown: {other:?}"
            ))),
        }
    }

    fn request_wakeup(
        &self,
        control_endpoint: &str,
        payload: Option<String>,
        io_timeout: Duration,
    ) -> Result<bool> {
        let token = self.alloc_token();
        let cmd = AdminCommand::Wakeup { token, payload };
        match self.roundtrip(control_endpoint, &cmd, io_timeout)? {
            AdminReply::WakeupAck { token: t, accepted } if t == token => Ok(accepted),
            AdminReply::Error { message, .. } => Err(SidecarError::Transport(message)),
            other => Err(SidecarError::Transport(format!(
                "unexpected reply to wakeup: {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Default)]
struct ShutdownState {
    reason: Option<ShutdownReason>,
    wakers: Vec<Waker>,
}

#[derive(Debug)]
struct ShutdownInner {
    triggered: AtomicBool,
    state: Mutex<ShutdownState>,
    condvar: Condvar,
}

/// Shared shutdown signal observed by the host daemon loop.
///
/// Supports both zero-dependency async waiting ([`ShutdownSignal::wait`], compatible
/// with `tokio`, `async-std`, `smol`, or any Rust executor) and synchronous blocking
/// waiting ([`ShutdownSignal::wait_blocking`]).
#[derive(Debug, Clone)]
pub struct ShutdownSignal {
    inner: Arc<ShutdownInner>,
}

impl Default for ShutdownSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl ShutdownSignal {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ShutdownInner {
                triggered: AtomicBool::new(false),
                state: Mutex::new(ShutdownState::default()),
                condvar: Condvar::new(),
            }),
        }
    }

    /// Returns `true` once a shutdown request (eviction, admin stop, etc.) has arrived.
    #[inline]
    pub fn is_triggered(&self) -> bool {
        self.inner.triggered.load(Ordering::Acquire)
    }

    /// Returns the recorded [`ShutdownReason`], if triggered.
    pub fn reason(&self) -> Option<ShutdownReason> {
        self.inner.state.lock().ok().and_then(|g| g.reason.clone())
    }

    /// Recommended process exit code for the recorded shutdown reason.
    ///
    /// Returns [`crate::EXIT_EVICTED`] (`42`) when evicted by a newer version or
    /// dev takeover so the Guardian does NOT resurrect the old daemon.
    pub fn recommended_exit_code(&self) -> i32 {
        match self.reason() {
            Some(ShutdownReason::EvictedByNewer { .. } | ShutdownReason::DevTakeover { .. }) => {
                crate::identity::EXIT_EVICTED
            }
            _ => 0,
        }
    }

    /// Programmatically trigger shutdown with `reason`.
    pub fn trigger(&self, reason: ShutdownReason) {
        let wakers = if let Ok(mut guard) = self.inner.state.lock() {
            if guard.reason.is_none() {
                guard.reason = Some(reason);
            }
            std::mem::take(&mut guard.wakers)
        } else {
            Vec::new()
        };
        self.inner.triggered.store(true, Ordering::Release);
        self.inner.condvar.notify_all();
        for waker in wakers {
            waker.wake();
        }
    }

    /// Return a `Future` that resolves with the [`ShutdownReason`] once triggered.
    ///
    /// Works on any async runtime (`tokio::select!`, `async-std`, `smol`, etc.)
    /// with zero runtime dependencies.
    pub fn wait(&self) -> ShutdownFuture {
        ShutdownFuture {
            signal: self.clone(),
        }
    }

    /// Block the current OS thread until shutdown is triggered and return its reason.
    pub fn wait_blocking(&self) -> ShutdownReason {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !self.inner.triggered.load(Ordering::Acquire) {
            guard = self
                .inner
                .condvar
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        guard.reason.clone().unwrap_or(ShutdownReason::AdminStop)
    }
}

/// Future returned by [`ShutdownSignal::wait`] and [`crate::SidecarRuntime::shutdown`].
#[derive(Debug, Clone)]
pub struct ShutdownFuture {
    signal: ShutdownSignal,
}

impl Future for ShutdownFuture {
    type Output = ShutdownReason;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.signal.is_triggered() {
            return Poll::Ready(self.signal.reason().unwrap_or(ShutdownReason::AdminStop));
        }
        let mut guard = self
            .signal
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.signal.is_triggered() {
            return Poll::Ready(guard.reason.clone().unwrap_or(ShutdownReason::AdminStop));
        }
        if !guard.wakers.iter().any(|w| w.will_wake(cx.waker())) {
            guard.wakers.push(cx.waker().clone());
        }
        Poll::Pending
    }
}

/// Lightweight background control-plane server bound on `control_endpoint`
/// via [`ipckit::LocalFrameListener`].
///
/// Automatically answers `Ping`, `Identity`, and `Shutdown` commands without
/// requiring any async runtime in the host daemon.
pub struct ControlServer {
    endpoint: String,
    stop: Arc<AtomicBool>,
    shutdown_signal: ShutdownSignal,
    handle: Option<JoinHandle<()>>,
}

impl ControlServer {
    /// Bind `control_endpoint` and start serving admin frames on a background thread.
    pub fn start(
        control_endpoint: impl Into<String>,
        identity: PeerIdentity,
        shutdown_signal: ShutdownSignal,
    ) -> Result<Self> {
        Self::start_with_wakeup(control_endpoint, identity, shutdown_signal, None)
    }

    /// Bind `control_endpoint` with an optional [`WakeupCallback`] for single-instance focus/activation.
    pub fn start_with_wakeup(
        control_endpoint: impl Into<String>,
        identity: PeerIdentity,
        shutdown_signal: ShutdownSignal,
        on_wakeup: Option<WakeupCallback>,
    ) -> Result<Self> {
        let endpoint = control_endpoint.into();
        #[cfg(not(windows))]
        {
            let p = std::path::Path::new(&endpoint);
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::remove_file(p);
        }

        let listener = ipckit::LocalFrameListener::bind(&endpoint)
            .map_err(|e| SidecarError::Transport(format!("bind {endpoint}: {e}")))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let sig_bg = shutdown_signal.clone();
        let ep_bg = endpoint.clone();

        let handle = thread::Builder::new()
            .name(format!("sidecarkit-ctl-{}", identity.service))
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    let mut stream = match listener.accept_timeout(Duration::from_millis(80)) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    let Ok(Some(line)) = stream
                        .read_line_timeout(Duration::from_millis(500), MAX_CONTROL_FRAME_BYTES)
                    else {
                        continue;
                    };
                    let reply = match AdminCommand::from_jsonl(&line) {
                        Ok(AdminCommand::Ping { token } | AdminCommand::Identity { token }) => {
                            AdminReply::Identity {
                                token,
                                identity: identity.clone(),
                            }
                        }
                        Ok(AdminCommand::Shutdown { token, reason, .. }) => {
                            sig_bg.trigger(reason);
                            stop_bg.store(true, Ordering::Release);
                            AdminReply::ShutdownAck {
                                token,
                                accepted: true,
                                message: Some("shutdown accepted".into()),
                            }
                        }
                        Ok(AdminCommand::Wakeup { token, payload }) => {
                            let accepted = if let Some(ref cb) = on_wakeup {
                                cb(payload);
                                true
                            } else {
                                false
                            };
                            AdminReply::WakeupAck { token, accepted }
                        }
                        Err(err) => AdminReply::Error {
                            token: 0,
                            message: err.to_string(),
                        },
                    };
                    if let Ok(frame) = reply.to_jsonl() {
                        let _ =
                            stream.write_all_timeout(frame.as_bytes(), Duration::from_millis(250));
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = std::fs::remove_file(&ep_bg);
                }
                let _ = ep_bg;
            })
            .map_err(SidecarError::Io)?;

        Ok(Self {
            endpoint,
            stop,
            shutdown_signal,
            handle: Some(handle),
        })
    }

    /// Control endpoint string this server is bound to.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Clone of the [`ShutdownSignal`] triggered when a peer sends `Shutdown`.
    pub fn shutdown_signal(&self) -> ShutdownSignal {
        self.shutdown_signal.clone()
    }

    /// Stop the control server and join its listener thread.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::ServiceSpec;

    #[test]
    fn wakeup_callback_roundtrip_over_ipckit() {
        let tmp = tempfile::tempdir().unwrap();
        let ep = if cfg!(windows) {
            format!(r"\\.\pipe\sidecarkit-wakeup-test-{}", std::process::id())
        } else {
            tmp.path()
                .join("wakeup-test.sock")
                .to_string_lossy()
                .into_owned()
        };
        let spec = ServiceSpec::parse("dcc-mcp-desktop", "0.1.3", 1)
            .unwrap()
            .with_runtime_dir(tmp.path())
            .with_endpoint(&ep);
        let layout = spec.layout();
        let identity = spec.current_identity();
        let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let seen_cb = Arc::clone(&seen);

        let srv = ControlServer::start_with_wakeup(
            &layout.control_endpoint,
            identity,
            ShutdownSignal::new(),
            Some(Arc::new(move |payload| {
                seen_cb.lock().unwrap().push(payload);
            })),
        )
        .expect("start control server");

        let client = IpcKitControlTransport::new();
        let accepted = client
            .request_wakeup(
                &layout.control_endpoint,
                Some("show_main".to_string()),
                Duration::from_secs(1),
            )
            .expect("send wakeup");
        assert!(accepted);
        assert_eq!(*seen.lock().unwrap(), vec![Some("show_main".to_string())]);
        srv.stop();
    }
}
