use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Exclusive per-repo lockfile guard backed by `std::fs::File::try_lock()`.
///
/// Prevents concurrent `quotanap` supervisors from operating on the same repository.
#[derive(Debug)]
pub struct RepoLockGuard {
    file: File,
    path: PathBuf,
}

impl RepoLockGuard {
    /// Attempts to acquire `<repo_root>/.quotanap/quotanap.lock` without blocking.
    ///
    /// Returns `Ok(None)` if another process currently holds the lock (`WouldBlock`).
    pub fn try_acquire(repo_root: &Path) -> Result<Option<Self>> {
        Self::try_acquire_at(&repo_root.join(".quotanap").join("quotanap.lock"))
    }

    /// Attempts to acquire an exclusive lockfile at `lock_path` without blocking.
    ///
    /// Returns `Ok(None)` if another process currently holds the lock (`WouldBlock`).
    pub fn try_acquire_at(lock_path: &Path) -> Result<Option<Self>> {
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create lock directory {}", parent.display()))?;
        }

        let path = lock_path.to_path_buf();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("failed to open lockfile {}", path.display()))?;

        match file.try_lock() {
            Ok(()) => {
                file.set_len(0)
                    .with_context(|| format!("failed to truncate lockfile {}", path.display()))?;
                file.seek(SeekFrom::Start(0))
                    .with_context(|| format!("failed to seek lockfile {}", path.display()))?;
                writeln!(file, "{}", std::process::id())
                    .with_context(|| format!("failed to write PID to {}", path.display()))?;
                file.flush()
                    .with_context(|| format!("failed to flush lockfile {}", path.display()))?;
                Ok(Some(Self { file, path }))
            }
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => {
                Err(err).with_context(|| format!("failed to lock {}", path.display()))
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RepoLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn try_acquire_blocks_second_holder_and_releases_on_drop() {
        let tmp = TempDir::new().unwrap();

        let first = RepoLockGuard::try_acquire(tmp.path())
            .unwrap()
            .expect("first lock acquisition should succeed");
        assert!(first.path().exists());

        let second = RepoLockGuard::try_acquire(tmp.path()).unwrap();
        assert!(
            second.is_none(),
            "second acquisition should return Ok(None) while first guard is held"
        );

        drop(first);

        let third = RepoLockGuard::try_acquire(tmp.path()).unwrap();
        assert!(
            third.is_some(),
            "acquisition should succeed after first guard is dropped"
        );
    }
}
