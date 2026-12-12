use std::fs::{File, OpenOptions};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::error::UnwipeError;
use crate::storage::{ensure_private_dir, lock_path};

const DEFAULT_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// RAII exclusive OS advisory lock on `.unwipe/.lock` via `std::fs::File::try_lock()`.
pub struct UnwipeLock {
    file: File,
}

impl UnwipeLock {
    /// Acquire the exclusive lock with the default 10-second bounded wait.
    pub fn acquire(unwipe_dir: &Path) -> Result<Self> {
        Self::acquire_with_timeout(unwipe_dir, DEFAULT_LOCK_TIMEOUT)
    }

    /// Acquire the exclusive lock, polling `File::try_lock()` up to `timeout` to avoid deadlocks.
    pub fn acquire_with_timeout(unwipe_dir: &Path, timeout: Duration) -> Result<Self> {
        ensure_private_dir(unwipe_dir)?;
        let path = lock_path(unwipe_dir);

        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let file = opts
            .open(&path)
            .with_context(|| format!("failed to open lock file {}", path.display()))?;

        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(UnwipeError::LockTimeout { lock_path: path }.into());
                    }
                    thread::sleep(LOCK_POLL_INTERVAL);
                }
                Err(std::fs::TryLockError::Error(err)) => {
                    return Err(err).with_context(|| format!("failed to lock {}", path.display()));
                }
            }
        }
    }
}

impl Drop for UnwipeLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
