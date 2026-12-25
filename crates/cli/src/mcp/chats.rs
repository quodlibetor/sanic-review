//! Which chats are still open.
//!
//! `sanic-review chat` is a process of its own, which `serve` may not outlive
//! or see start. So a chat is a row in the store, and two locked files beside
//! the socket, which a crash lets go of:
//! - `chat-<id>.lock`, held by `sanic-review chat` for as long as it runs. A
//!   command that was only printed has no such process: that chat is open while
//!   its worktree is there. The file goes as a chat ends, and is never made
//!   again, so one that's over stays so, whatever is at its worktree's path
//!   next.
//! - `chat-<id>.busy`, held shared by whatever uses the chat's files: its
//!   bridge, which runs as long as its `claude` does, and `serve` during a
//!   call.

use std::{
    fs::{DirBuilder, File, OpenOptions, TryLockError},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use sanic_runner::chat::worktree_path;
use sanic_store::{OpenChat, Store};
use tokio::time::Instant;

use super::socket_dir;

fn lock_path(data_dir: &Path, chat: i64) -> PathBuf {
    socket_dir(data_dir).join(format!("chat-{chat}.lock"))
}

fn busy_path(data_dir: &Path, chat: i64) -> PathBuf {
    socket_dir(data_dir).join(format!("chat-{chat}.busy"))
}

/// Opens the file at `path`, which is yours alone, making it if it's missing.
fn made(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .wrap_err_with(|| format!("opening {}", path.display()))
}

/// Makes `chat`'s files, before anyone else knows of it. Gives the lock its
/// process is to hold, unless it was only printed.
pub fn make(data_dir: &Path, chat: &OpenChat) -> Result<Option<File>> {
    let dir = socket_dir(data_dir);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .wrap_err_with(|| format!("creating {}", dir.display()))?;
    made(&busy_path(data_dir, chat.id))?;
    let lock = made(&lock_path(data_dir, chat.id))?;
    if chat.printed {
        return Ok(None);
    }
    lock.try_lock()
        .map_err(|err| eyre!("locking chat {}: {err}", chat.id))?;
    Ok(Some(lock))
}

/// Whether `chat`, which the store has as open, still is.
pub fn is_open(data_dir: &Path, chat: &OpenChat) -> bool {
    let Ok(lock) = File::open(lock_path(data_dir, chat.id)) else {
        return false;
    };
    if chat.printed {
        return worktree_path(data_dir, chat.worktree_run).exists();
    }
    matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock))
}

/// Whether chat `chat` was ended.
pub fn ended(data_dir: &Path, chat: i64) -> bool {
    !lock_path(data_dir, chat).exists()
}

/// Ends chat `chat` for good: it gets nothing more, though what it left may
/// still be there. For whoever has its worktree's [`Place`], or is the chat.
///
/// [`Place`]: sanic_runner::place::Place
pub fn end(data_dir: &Path, chat: i64) -> Result<()> {
    let path = lock_path(data_dir, chat);
    match std::fs::remove_file(&path) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).wrap_err_with(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Ends the chats on record in the worktree of `worktree_run`, whose place
/// the caller has and found empty, before it puts something there: it would
/// pass for a printed chat's.
pub fn end_before(data_dir: &Path, store: &Store, worktree_run: i64) -> Result<()> {
    let chats = store.open_chats()?.into_iter();
    for chat in chats.filter(|chat| chat.worktree_run == worktree_run) {
        end(data_dir, chat.id)?;
    }
    Ok(())
}

/// Keeps chat `chat`'s files from being removed for as long as this is held.
/// `None` if they're gone, or about to be.
pub fn in_use(data_dir: &Path, chat: i64) -> Option<File> {
    let busy = File::open(busy_path(data_dir, chat)).ok()?;
    busy.try_lock_shared().ok()?;
    Some(busy)
}

/// Waits up to `limit` for nothing to use chat `chat`'s files any more, and
/// keeps it so while this is held. `None` if something still does.
pub async fn unused(data_dir: &Path, chat: i64, limit: Duration) -> Result<Option<File>> {
    let by = Instant::now() + limit;
    let path = busy_path(data_dir, chat);
    let file = made(&path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if Instant::now() < by => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(err)) => {
                return Err(err).wrap_err_with(|| format!("locking {}", path.display()));
            }
        }
    }
}

/// Removes chat `chat`'s files.
pub fn forget(data_dir: &Path, chat: i64) {
    for path in [lock_path(data_dir, chat), busy_path(data_dir, chat)] {
        let _ = std::fs::remove_file(path);
    }
}
