//! Who has a run's worktree path.
//!
//! Claude Code finds a session by the directory it ran in, so a review, the
//! push reviews and regenerations that go on in its session, and every chat
//! with it all check out at one path. Whoever means to use that path takes
//! its [`Place`] first, before anything slow, and keeps it until what it put
//! there is gone. The same goes for the directory a chat's checkouts land in,
//! and for whatever cleans up after one that crashed.
//!
//! A place is a lock on `worktrees/<run>.lock`, which a process that dies lets
//! go of. What it left at the path still says the path is in use: only a
//! chat's cleanup, with the place, removes that. A chat whose command was only
//! printed has no process to hold one, and goes by that alone.

use std::{
    fs::{File, OpenOptions, TryLockError},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr};
use tokio::time::Instant;

use crate::chat::worktree_path;

/// How often a place someone else has is tried again.
const POLL: Duration = Duration::from_millis(50);

/// The worktree path of a run, until this is dropped.
#[derive(Debug)]
pub struct Place {
    lock: PathBuf,
    _held: File,
}

impl Place {
    /// Takes the worktree path of run `worktree_run`; `None` if someone has
    /// it, in this process or another.
    pub fn take(data_dir: &Path, worktree_run: i64) -> Result<Option<Self>> {
        let mut lock = worktree_path(data_dir, worktree_run).into_os_string();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        if let Some(dir) = lock.parent() {
            std::fs::create_dir_all(dir).wrap_err_with(|| format!("creating {}", dir.display()))?;
        }
        loop {
            let held = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock)
                .wrap_err_with(|| format!("opening {}", lock.display()))?;
            match held.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(err)) => {
                    return Err(err).wrap_err_with(|| format!("locking {}", lock.display()));
                }
            }
            // Whoever had it may have removed the file since it was opened,
            // and someone else may have the next.
            let ours = held
                .metadata()
                .wrap_err_with(|| format!("reading {}", lock.display()))?
                .ino();
            if std::fs::metadata(&lock).is_ok_and(|now| now.ino() == ours) {
                return Ok(Some(Self { lock, _held: held }));
            }
        }
    }

    /// [`Place::take`], trying for up to `limit`.
    pub async fn within(
        data_dir: &Path,
        worktree_run: i64,
        limit: Duration,
    ) -> Result<Option<Self>> {
        let by = Instant::now() + limit;
        loop {
            let place = Self::take(data_dir, worktree_run)?;
            if place.is_some() || Instant::now() >= by {
                return Ok(place);
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

impl Drop for Place {
    /// Removes the file while it's still locked, so they don't pile up.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.lock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_had_by_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let take = |run| Place::take(dir.path(), run).unwrap();
        let first = take(1).unwrap();
        assert!(take(1).is_none());
        assert!(take(2).is_some());
        drop(first);
        let again = take(1).unwrap();
        assert!(take(1).is_none());
        drop(again);
        let left = std::fs::read_dir(dir.path().join("worktrees")).unwrap();
        assert_eq!(left.count(), 0);
    }

    /// One takes the file its last holder is about to remove.
    #[test]
    fn a_place_is_never_had_twice_as_it_changes_hands() {
        let dir = tempfile::tempdir().unwrap();
        let had = std::sync::atomic::AtomicU32::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..500 {
                        if let Some(_place) = Place::take(dir.path(), 1).unwrap() {
                            assert_eq!(had.fetch_add(1, std::sync::atomic::Ordering::SeqCst), 0);
                            std::thread::yield_now();
                            had.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                });
            }
        });
    }
}
