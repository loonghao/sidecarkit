//! Cross-platform exclusive instance lock, spawn serialization lock, and lease metadata.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::{Result, SidecarError};
use crate::identity::{EndpointLayout, LeaseRecord};

/// RAII guard holding the OS-level exclusive single-instance lock for one
/// `(service, protocol_major)` generation.
///
/// Releasing (dropping) this guard automatically releases the OS file lock and
/// cleans up any Unix socket file owned by this instance.
#[derive(Debug)]
pub struct InstanceLockGuard {
    _file: File,
    lock_path: PathBuf,
    meta_path: PathBuf,
    cleanup_paths: Vec<PathBuf>,
}

impl InstanceLockGuard {
    /// Path of the held lock file.
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// Path of the associated lease metadata JSON file.
    pub fn meta_path(&self) -> &Path {
        &self.meta_path
    }

    /// Register an additional path (such as a Unix socket) to remove when the guard drops.
    pub fn register_cleanup_path(&mut self, path: PathBuf) {
        if !self.cleanup_paths.contains(&path) {
            self.cleanup_paths.push(path);
        }
    }

    /// Persist a [`LeaseRecord`] beside the lock file for diagnostics and anti-flapping.
    pub fn write_lease(&self, record: &LeaseRecord) -> Result<()> {
        write_lease_record(&self.meta_path, record)
    }
}

impl Drop for InstanceLockGuard {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        {
            // Explicitly unlock the kernel open file description (`flock(LOCK_UN)`)
            // immediately so a concurrent thread mid-`fork()` before `execve` (`O_CLOEXEC`)
            // never prolongs the advisory lock.
            let _ = self._file.unlock();
        }
        for path in &self.cleanup_paths {
            let _ = fs::remove_file(path);
        }
    }
}

/// RAII guard for short-lived spawn serialization (`*.spawn.lock`) used by
/// `ensure_running` to prevent thundering-herd daemon launches.
#[derive(Debug)]
pub struct SpawnLockGuard {
    _file: File,
    pub path: PathBuf,
}

impl Drop for SpawnLockGuard {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        {
            let _ = self._file.unlock();
        }
    }
}

/// Attempt to open and exclusively lock `path` without blocking.
pub fn try_open_exclusive_lock(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()?;
        Ok(file)
    }
}

fn is_readonly_fs_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(30)
}

/// Try to acquire the exclusive instance lock once, automatically falling back
/// to `temp_dir()/sidecarkit` if `$HOME` is on a read-only filesystem (e.g. hardened Docker).
pub fn try_acquire_instance_lock(
    layout: &EndpointLayout,
) -> io::Result<(InstanceLockGuard, EndpointLayout)> {
    match try_open_exclusive_lock(&layout.lock_path) {
        Ok(file) => Ok((
            InstanceLockGuard {
                _file: file,
                lock_path: layout.lock_path.clone(),
                meta_path: layout.meta_path.clone(),
                cleanup_paths: Vec::new(),
            },
            layout.clone(),
        )),
        Err(err) if is_readonly_fs_error(&err) => {
            let fallback = layout.fallback_in_temp();
            if fallback.lock_path == layout.lock_path {
                return Err(err);
            }
            let file = try_open_exclusive_lock(&fallback.lock_path)?;
            Ok((
                InstanceLockGuard {
                    _file: file,
                    lock_path: fallback.lock_path.clone(),
                    meta_path: fallback.meta_path.clone(),
                    cleanup_paths: Vec::new(),
                },
                fallback,
            ))
        }
        Err(err) => Err(err),
    }
}

/// Poll with `retry_interval` until the instance lock is acquired or `timeout` elapses.
pub fn acquire_instance_lock_with_timeout(
    layout: &EndpointLayout,
    timeout: Duration,
    retry_interval: Duration,
) -> Result<(InstanceLockGuard, EndpointLayout)> {
    let deadline = Instant::now() + timeout;
    loop {
        match try_acquire_instance_lock(layout) {
            Ok(acquired) => return Ok(acquired),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(retry_interval.min(Duration::from_millis(50)));
            }
            Err(_) => {
                return Err(SidecarError::LockTimeout {
                    path: layout.lock_path.clone(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
        }
    }
}

/// Acquire the short-lived spawn serialization lock with a bounded wait.
pub fn acquire_spawn_lock(layout: &EndpointLayout, timeout: Duration) -> Result<SpawnLockGuard> {
    let deadline = Instant::now() + timeout;
    let mut path = layout.spawn_lock_path.clone();
    loop {
        match try_open_exclusive_lock(&path) {
            Ok(file) => return Ok(SpawnLockGuard { _file: file, path }),
            Err(err) if is_readonly_fs_error(&err) => {
                let fallback = layout.fallback_in_temp().spawn_lock_path;
                if fallback != path {
                    path = fallback;
                    continue;
                }
                return Err(SidecarError::Io(err));
            }
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                return Err(SidecarError::LockTimeout {
                    path,
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
        }
    }
}

/// Read a previously persisted [`LeaseRecord`] if present and valid JSON.
pub fn read_lease_record(meta_path: &Path) -> Option<LeaseRecord> {
    let raw = fs::read_to_string(meta_path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Atomically persist a [`LeaseRecord`] to `meta_path`.
pub fn write_lease_record(meta_path: &Path, record: &LeaseRecord) -> Result<()> {
    if let Some(parent) = meta_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(record)?;
    let tmp = meta_path.with_extension(format!("meta.{}.tmp", std::process::id()));
    fs::write(&tmp, json)?;
    // On Windows, fs::rename fails if target exists; remove-then-rename or fallback write.
    if fs::rename(&tmp, meta_path).is_err() {
        let _ = fs::remove_file(meta_path);
        if fs::rename(&tmp, meta_path).is_err() {
            fs::write(meta_path, fs::read(&tmp)?)?;
            let _ = fs::remove_file(&tmp);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::ServiceSpec;

    #[test]
    fn exclusive_lock_blocks_second_holder_until_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = ServiceSpec::parse("lock-test", "0.1.0", 1)
            .unwrap()
            .with_runtime_dir(tmp.path())
            .layout();

        let (guard, _) = try_acquire_instance_lock(&layout).expect("first lock succeeds");
        assert!(
            try_acquire_instance_lock(&layout).is_err(),
            "second lock must fail while first guard is held"
        );
        drop(guard);
        let (_guard2, _) =
            try_acquire_instance_lock(&layout).expect("lock succeeds after first guard drops");
    }
}
