use anyhow::{Context as _, Result, bail};
use std::{
    fs::{File, TryLockError},
    path::{Path, PathBuf},
};

#[derive(Debug)]
#[must_use = "the state lock lasts only as long as its guard"]
pub struct StateLock(
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        expect(dead_code, reason = "holds the kernel lease")
    )]
    pub(crate) File,
);

impl StateLock {
    /// Acquire the state directory's exclusive lease without waiting.
    ///
    /// Returns an error if another writer holds the lease or the lock cannot
    /// be created or opened.
    pub fn claim(state: &Path) -> Result<Self> {
        match Self::try_claim(&Self::path(state))? {
            Ok(lock) => Ok(lock),
            Err(_) => bail!("another process already owns the application state"),
        }
    }

    pub(crate) fn path(state: &Path) -> PathBuf {
        state.join("instance.lock")
    }

    pub(crate) fn try_claim(path: &Path) -> Result<Result<Self, File>> {
        let parent = path
            .parent()
            .context("instance lock needs a parent directory")?;
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Ok(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(Err(file)),
            Err(TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("lock {}", path.display()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_state_domain_admits_one_writer() -> Result<()> {
        let root = tempfile::tempdir()?;
        let first = StateLock::claim(root.path())?;
        assert!(StateLock::claim(root.path()).is_err());
        drop(first);
        let _successor = StateLock::claim(root.path())?;
        Ok(())
    }
}
