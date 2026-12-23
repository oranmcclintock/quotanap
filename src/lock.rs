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
        let dir = repo_root.join(".quotanap");
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create lock directory {}", dir.display()))?;

        let path = dir.join("quotanap.lock");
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
