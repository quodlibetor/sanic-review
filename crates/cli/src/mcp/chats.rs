//! Which chats are still open.
//!
//! `sanic-review chat` is a process of its own, which `serve` may not outlive
//! or see start. So a chat is a row in the store, and files beside the socket,
//! whose locks a crash lets go of:
//! - `chat-<id>.lock`, held by `sanic-review chat` for as long as it runs. A
//!   command that was only printed has no such process: that chat is open while
//!   its worktree is there. The file goes as a chat ends, and is never made
//!   again, so one that's over stays so, whatever is at its worktree's path
//!   next.
//! - `chat-<id>.busy`, held shared by whatever uses the chat's files: its
//!   bridge, which runs as long as its `claude` does, and `serve` during a
//!   call.
//! - `chat-<id>.worktree`, there for as long as whatever is at its worktree's
//!   path is the chat's own, for `serve` to remove once it's over.
//! - `chat-<id>.gone`, there once its worktree is gone and another chat or a
//!   run took the path. A chat with neither began in a version that made none
//!   of the two (see [`whose_worktree`]).

use std::{
    fs::{DirBuilder, File, OpenOptions, TryLockError},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use sanic_runner::chat::{self, ChatTools, lock_path, worktree_path};
use sanic_store::{OpenChat, Store};
use tokio::time::Instant;

use super::socket_dir;

fn busy_path(data_dir: &Path, chat: i64) -> PathBuf {
    socket_dir(data_dir).join(format!("chat-{chat}.busy"))
}

fn worktree_mark(data_dir: &Path, chat: i64) -> PathBuf {
    socket_dir(data_dir).join(format!("chat-{chat}.worktree"))
}

fn gone_mark(data_dir: &Path, chat: i64) -> PathBuf {
    socket_dir(data_dir).join(format!("chat-{chat}.gone"))
}

fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).wrap_err_with(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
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

/// Makes the directory of the chats' files.
fn make_dir(data_dir: &Path) -> Result<()> {
    let dir = socket_dir(data_dir);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .wrap_err_with(|| format!("creating {}", dir.display()))
}

/// Makes `chat`'s files, before anyone else knows of it, or there's anything
/// at its worktree's path. Gives the lock its process is to hold, unless it was
/// only printed.
pub fn make(data_dir: &Path, chat: &OpenChat) -> Result<Option<File>> {
    make_dir(data_dir)?;
    made(&busy_path(data_dir, chat.id))?;
    made(&worktree_mark(data_dir, chat.id))?;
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
    chat::is_open(data_dir, chat.id, chat.worktree_run, chat.printed)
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
    remove(&lock_path(data_dir, chat))
}

/// Whose what's at the path of a chat's worktree is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Whose {
    Own,
    /// Another chat's or a run's.
    Anothers,
    /// The chat's own, or that of another that came after it in a version that
    /// kept no record of that.
    Unknown,
}

/// Whose what's at the path of `chat`'s worktree is.
pub fn whose_worktree(data_dir: &Path, chat: &OpenChat) -> Whose {
    if gone_mark(data_dir, chat.id).exists() {
        Whose::Anothers
    } else if worktree_mark(data_dir, chat.id).exists() || checked_out_before_config(data_dir, chat)
    {
        Whose::Own
    } else {
        Whose::Unknown
    }
}

/// Whether what's at `chat`'s worktree's path was checked out before the chat's
/// config was written, which a chat does once it has its worktree. One that
/// came later would be newer than that.
fn checked_out_before_config(data_dir: &Path, chat: &OpenChat) -> bool {
    let config = ChatTools::of(data_dir, chat.run).config;
    let its_own = std::fs::read_to_string(&config)
        .is_ok_and(|text| text.contains(&format!(r#""--chat","{}""#, chat.id)));
    let modified = |path: &Path| std::fs::metadata(path).and_then(|file| file.modified());
    // Git writes that once, as it adds the worktree.
    let checkout = worktree_path(data_dir, chat.worktree_run).join(".git");
    its_own
        && matches!((modified(&checkout), modified(&config)), (Ok(made), Ok(told)) if made <= told)
}

/// Ends the chats on record in the worktree of `worktree_run`, whose place
/// the caller has and found empty, before it puts something there: that would
/// pass for theirs, to be removed with what else they left.
pub fn end_before(data_dir: &Path, store: &Store, worktree_run: i64) -> Result<()> {
    let chats = store.open_chats()?.into_iter();
    for chat in chats.filter(|chat| chat.worktree_run == worktree_run) {
        end(data_dir, chat.id)?;
        make_dir(data_dir)?;
        made(&gone_mark(data_dir, chat.id))?;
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
    let marks = [busy_path, worktree_mark, gone_mark].map(|path| path(data_dir, chat));
    for path in std::iter::once(lock_path(data_dir, chat)).chain(marks) {
        let _ = std::fs::remove_file(path);
    }
}
