//! `store.lock`: one writing process per store.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::dirs::FILE_MODE;
use crate::error::{Result, StoreError};

/// How long a second writer waits before giving up.
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_EVERY: Duration = Duration::from_millis(100);

/// An exclusive advisory lock on `store.lock`, released on drop.
///
/// Needed on top of SQLite's locking: the writer creates pack files before
/// its SQLite transaction, and gc must be able to tell a crashed writer's
/// orphan pack from a live writer's freshly sealed one.
#[derive(Debug)]
pub struct StoreLock {
    _file: File,
}

impl StoreLock {
    /// Take the lock, retrying every 100 ms until `timeout`, then fail with
    /// the holder's pid.
    pub fn acquire(path: &Path, timeout: Duration) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(FILE_MODE)
            // A symlink planted as `store.lock` must not make the lock
            // truncate and write some other file.
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if started.elapsed() < timeout => {
                    thread::sleep(RETRY_EVERY);
                }
                Err(TryLockError::WouldBlock) => {
                    let mut text = String::new();
                    let _ = file.read_to_string(&mut text);
                    return Err(StoreError::StoreBusy {
                        holder_pid: text.trim().parse().ok(),
                    });
                }
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        write!(file, "{}", std::process::id())?;
        Ok(Self { _file: file })
    }
}
