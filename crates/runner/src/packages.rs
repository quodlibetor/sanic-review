//! The source of packages on crates.io, for an agent to read.
//!
//! crates.io hears the name and version of a package that a lockfile pins there,
//! from a client that says nothing of who asks or for what. What it answers
//! counts only if it has the checksum that the lockfile gives.
//!
//! A data dir keeps the archives under `packages/`, for every run, up to a size.
//! No agent can read there: each run gets a copy of its own, unpacked beside
//! them and put in place whole. See [`unpack`] for what's left out of that.

mod registry;
mod unpack;

use std::{
    collections::HashMap,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError, Weak},
    time::{Duration, SystemTime},
};

use color_eyre::eyre::{Report, Result, WrapErr};
use sanic_core::lockfile::Crate;
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};
use tokio::{
    sync::{Mutex as Turn, Semaphore},
    time::Instant,
};
use tracing::warn;

pub use registry::{Body, CratesIo, Later, NotSent, Registry};
pub use unpack::Unpacked;

use crate::{
    downloads::{Again, Download, Downloads, TICK, What},
    progress::{Crawl, Phase, Progress},
};

/// The largest archive that's downloaded. crates.io takes less from most.
const MAX_ARCHIVE: usize = 32 * 1024 * 1024;

/// How much the archives that are kept may take, before those that weren't used
/// for longest go.
const MAX_KEPT: u64 = 512 * 1024 * 1024;

/// How long something half made is left alone: another process may be at it.
const HALF_MADE: Duration = Duration::from_hours(1);

/// What's half made starts with this.
const PARTIAL: &str = ".partial-";

/// How many are unpacked at once.
const UNPACKING: usize = 2;

/// How often a download that crawls or breaks is tried, and when it does.
#[derive(Debug, Clone, Copy)]
struct Tries {
    /// The last takes whatever speed it gets.
    most: u32,
    /// Bytes a second that are fast enough, and how long it may be slower.
    enough: u64,
    patience: Duration,
    /// Before another attempt once the connection broke.
    pause: Duration,
    /// How long each may take.
    limit: Duration,
}

const TRIES: Tries = Tries {
    most: 3,
    enough: 64 * 1024,
    patience: Duration::from_secs(10),
    pause: Duration::from_secs(2),
    limit: Duration::from_mins(3),
};

/// Why there's no source to give.
#[derive(Debug)]
pub enum NotGiven {
    /// crates.io's archive isn't the one that the lockfile pins.
    Checksum,
    /// It's over a limit, which this names.
    TooLarge(String),
    /// In words of our own.
    Failed(String),
    /// Something here went wrong, which is for the log.
    Broke(Report),
}

impl NotGiven {
    /// For the run's log and the agent, with nothing of what crates.io said.
    #[must_use]
    pub fn say(&self) -> String {
        match self {
            Self::Checksum => "what crates.io has isn't what the lockfile pins".to_owned(),
            Self::TooLarge(what) | Self::Failed(what) => what.clone(),
            Self::Broke(_) => "sanic-review couldn't store it; its log says why".to_owned(),
        }
    }
}

impl From<Report> for NotGiven {
    fn from(err: Report) -> Self {
        Self::Broke(err)
    }
}

/// See the [module](self).
#[derive(Clone)]
pub struct Packages(Arc<Inner>);

struct Inner {
    root: PathBuf,
    registry: Arc<dyn Registry>,
    downloads: Arc<Downloads>,
    /// Whose turn it is at each archive, by checksum.
    turns: Mutex<HashMap<String, Weak<Turn<()>>>>,
    unpacking: Semaphore,
    tries: Tries,
}

impl Packages {
    /// Those a data dir keeps, under `packages/`.
    #[must_use]
    pub fn in_data_dir(data_dir: &Path, registry: Arc<dyn Registry>) -> Self {
        Self::new(data_dir, registry, TRIES)
    }

    fn new(data_dir: &Path, registry: Arc<dyn Registry>, tries: Tries) -> Self {
        Self(Arc::new(Inner {
            root: data_dir.join("packages"),
            registry,
            downloads: Downloads::in_data_dir(data_dir),
            turns: Mutex::default(),
            unpacking: Semaphore::new(UNPACKING),
            tries,
        }))
    }

    fn archive(&self, krate: &Crate) -> PathBuf {
        self.0.root.join(format!("{}.crate", krate.checksum()))
    }

    fn turn(&self, krate: &Crate) -> Arc<Turn<()>> {
        let mut turns = self.0.turns.lock().unwrap_or_else(PoisonError::into_inner);
        turns.retain(|_, turn| turn.strong_count() > 0);
        if let Some(turn) = turns.get(krate.checksum()).and_then(Weak::upgrade) {
            return turn;
        }
        let turn = Arc::default();
        turns.insert(krate.checksum().to_owned(), Arc::downgrade(&turn));
        turn
    }

    /// Downloads `krate`'s archive unless it's kept, as a download that runs'
    /// logs show. Giving up on this partway is safe.
    pub async fn fetch(&self, krate: &Crate) -> Result<(), NotGiven> {
        let turn = self.turn(krate);
        let _turn = turn.lock().await;
        let path = self.archive(krate);
        let (kept, wanted) = (path.clone(), krate.checksum().to_owned());
        if blocking(move || Ok(read_kept(&kept, &wanted)?.is_some())).await? {
            return Ok(());
        }
        let (packages, again) = (self.clone(), krate.clone());
        let restart = move || packages.clone().refetch(again.clone());
        let what = What::from(krate);
        let mut download = self.0.downloads.begin(&what, Arc::new(restart));
        let fetched = match self.download(krate, &mut download).await {
            Ok(bytes) => {
                download.progress(Progress {
                    phase: Phase::Resolving,
                    received: Some(bytes.len() as u64),
                    ..Progress::default()
                });
                self.keep(krate, bytes).await
            }
            Err(err) => Err(err),
        };
        let ended = fetched.as_ref().copied().map_err(NotGiven::say);
        download.end(ended);
        fetched
    }

    /// For [`Downloads::retry`].
    fn refetch(self, krate: Crate) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            if let Err(err) = self.fetch(&krate).await {
                let url = What::from(&krate).url();
                match err {
                    NotGiven::Broke(err) => warn!(%url, "downloading it again failed: {err:#}"),
                    err => warn!(%url, "downloading it again failed: {}", err.say()),
                }
            }
        })
    }

    /// Puts an archive that was checked where [`Packages::unpack`] looks.
    async fn keep(&self, krate: &Crate, bytes: Vec<u8>) -> Result<(), NotGiven> {
        let (root, path) = (self.0.root.clone(), self.archive(krate));
        blocking(move || {
            fs::create_dir_all(&root).wrap_err_with(|| format!("creating {}", root.display()))?;
            let mut file = partial().tempfile_in(&root)?;
            file.write_all(&bytes)?;
            persist(file, &path)?;
            trim(&root, &path, MAX_KEPT);
            Ok(())
        })
        .await
    }

    /// Unpacks `krate`, which was [`Packages::fetch`]ed, as the directory
    /// `dest`, which mustn't be there. Giving up on this partway leaves nothing
    /// there.
    pub async fn unpack(&self, krate: &Crate, dest: &Path) -> Result<Unpacked, NotGiven> {
        let slot = self.0.unpacking.acquire().await;
        let _slot = slot.wrap_err("unpacking")?;
        let (root, path, krate) = (self.0.root.clone(), self.archive(krate), krate.clone());
        let made = tokio::task::spawn_blocking(move || {
            let archive = read_kept(&path, krate.checksum())?;
            let archive = archive.ok_or_else(|| {
                NotGiven::Failed("its archive went missing; ask again".to_owned())
            })?;
            let dir = partial().tempdir_in(&root).wrap_err("making a directory")?;
            let unpacked = unpack::unpack(&archive, &krate.dir(), &dir.path().join("in"))?;
            Ok::<(TempDir, Unpacked), NotGiven>((dir, unpacked))
        });
        let (dir, unpacked) = made.await.wrap_err("unpacking stopped")??;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .wrap_err_with(|| format!("creating {}", parent.display()))?;
        }
        // Not async: a caller that gives up can't miss that it's there.
        fs::rename(dir.path().join("in"), dest)
            .wrap_err_with(|| format!("putting {} in place", dest.display()))?;
        Ok(unpacked)
    }

    /// Clears up after a process that was killed.
    pub async fn sweep(&self) {
        let root = self.0.root.clone();
        let swept = tokio::task::spawn_blocking(move || trim(&root, Path::new(""), MAX_KEPT));
        if let Err(err) = swept.await {
            warn!("clearing up packages failed: {err}");
        }
    }

    async fn download(&self, krate: &Crate, download: &mut Download) -> Result<Vec<u8>, NotGiven> {
        let tries = self.0.tries;
        let (mut made, mut again) = (0, None);
        loop {
            made += 1;
            download.attempt(again);
            let last = made >= tries.most;
            let crawl = (!last).then(|| Crawl::new(tries.enough, tries.patience));
            again = Some(match self.attempt(krate, crawl, download).await {
                Attempt::Done(bytes) => return Ok(bytes),
                Attempt::Failed(err) => return Err(err),
                Attempt::Dropped(why) => {
                    if why == Again::Asked {
                        made = 0;
                    }
                    why
                }
                Attempt::Broken(why) if last => {
                    let failed = format!("downloading it from crates.io failed: {why}");
                    return Err(NotGiven::Failed(failed));
                }
                Attempt::Broken(why) => {
                    tokio::time::sleep(tries.pause).await;
                    Again::Broke(why)
                }
            });
        }
    }

    async fn attempt(
        &self,
        krate: &Crate,
        mut crawl: Option<Crawl>,
        download: &Download,
    ) -> Attempt {
        let taken = Mutex::new(Taken::default());
        let receive = self.receive(krate, &taken);
        let (up, dropped) = (tokio::time::sleep(self.0.tries.limit), download.dropped());
        let mut look = tokio::time::interval(TICK / 2);
        tokio::pin!(receive, up, dropped);
        loop {
            tokio::select! {
                done = &mut receive => return done,
                () = &mut dropped => return Attempt::Dropped(Again::Asked),
                () = &mut up => return Attempt::Broken("it took too long"),
                _ = look.tick() => {
                    download.tick();
                    let now = Instant::now();
                    let said = taken.lock().unwrap_or_else(PoisonError::into_inner).look(now);
                    let Some(said) = said else { continue };
                    download.progress(said);
                    if let Some(crawl) = &mut crawl {
                        crawl.note(said, now);
                        if crawl.is(now) {
                            return Attempt::Dropped(Again::Slow(said.speed));
                        }
                    }
                }
            }
        }
    }

    async fn receive(&self, krate: &Crate, taken: &Mutex<Taken>) -> Attempt {
        let too_large = || {
            let most = MAX_ARCHIVE / (1024 * 1024);
            Attempt::Failed(NotGiven::TooLarge(format!(
                "its archive is over {most} MiB"
            )))
        };
        let mut body = match self.0.registry.open(krate).await {
            Ok(body) => body,
            Err(err) => return err.into(),
        };
        let size = body.size();
        if size.is_some_and(|size| size > MAX_ARCHIVE as u64) {
            return too_large();
        }
        let mut bytes = Vec::new();
        loop {
            let piece = match body.next().await {
                Ok(Some(piece)) => piece,
                Ok(None) => break,
                Err(err) => return err.into(),
            };
            if bytes.len() + piece.len() > MAX_ARCHIVE {
                return too_large();
            }
            bytes.extend_from_slice(&piece);
            let mut taken = taken.lock().unwrap_or_else(PoisonError::into_inner);
            (taken.bytes, taken.size) = (bytes.len() as u64, size);
        }
        if sum(&bytes) == krate.checksum() {
            Attempt::Done(bytes)
        } else {
            Attempt::Failed(NotGiven::Checksum)
        }
    }
}

enum Attempt {
    Done(Vec<u8>),
    Dropped(Again),
    /// Another may do better.
    Broken(&'static str),
    Failed(NotGiven),
}

impl From<NotSent> for Attempt {
    fn from(err: NotSent) -> Self {
        let failed = |why: String| Self::Failed(NotGiven::Failed(why));
        match err {
            NotSent::Missing => failed("crates.io doesn't have it".to_owned()),
            NotSent::Refused(status) => failed(format!("crates.io answered with {status}")),
            NotSent::Later(Later(wait)) => failed(format!(
                "crates.io wants no more requests for {}s",
                wait.as_secs()
            )),
            NotSent::Broke(why) => Self::Broken(why),
        }
    }
}

/// How much of an archive is here.
#[derive(Default)]
struct Taken {
    bytes: u64,
    size: Option<u64>,
    /// When its speed was last taken, and of how much.
    was: Option<(Instant, u64)>,
    speed: Option<u64>,
}

impl Taken {
    /// How far it is, if it began.
    fn look(&mut self, now: Instant) -> Option<Progress> {
        if self.bytes == 0 {
            return None;
        }
        let (at, bytes) = *self.was.get_or_insert((now, 0));
        let since = u64::try_from((now - at).as_millis()).unwrap_or(u64::MAX);
        if since >= 1000 {
            self.speed = Some((self.bytes - bytes).saturating_mul(1000) / since);
            self.was = Some((now, self.bytes));
        }
        let percent = |size| u8::try_from(self.bytes * 100 / size).ok();
        Some(Progress {
            phase: Phase::Receiving,
            percent: self
                .size
                .filter(|size| *size > 0)
                .and_then(percent)
                .filter(|percent| *percent <= 100),
            received: Some(self.bytes),
            speed: self.speed,
        })
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, NotGiven> {
    let done = tokio::task::spawn_blocking(work).await;
    Ok(done.wrap_err("storing it stopped")??)
}

fn partial() -> tempfile::Builder<'static, 'static> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(PARTIAL);
    builder
}

fn persist(file: NamedTempFile, path: &Path) -> Result<()> {
    file.persist(path)
        .map(drop)
        .wrap_err_with(|| format!("putting {} in place", path.display()))
}

/// The lowercase hex SHA-256 of `bytes`.
fn sum(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The archive at `path` if it's there and still has the checksum `wanted`,
/// which from now is one that was used. One that hasn't is removed.
fn read_kept(path: &Path, wanted: &str) -> Result<Option<Vec<u8>>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).wrap_err_with(|| format!("reading {}", path.display())),
    };
    if sum(&bytes) != wanted {
        warn!("{} isn't what it was; removing it", path.display());
        fs::remove_file(path).wrap_err_with(|| format!("removing {}", path.display()))?;
        return Ok(None);
    }
    let touched = File::options()
        .append(true)
        .open(path)
        .and_then(|file| file.set_modified(SystemTime::now()));
    if let Err(err) = touched {
        warn!("noting that {} was used failed: {err}", path.display());
    }
    Ok(Some(bytes))
}

/// Removes what was half made long ago, and the archives that weren't used for
/// longest, but not `spare`, until the rest take no more than `most`.
fn trim(root: &Path, spare: &Path, most: u64) {
    let mut kept = Vec::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        // Another process may have been quicker.
        let Ok(about) = entry.metadata() else {
            continue;
        };
        let used = about.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if entry.file_name().to_string_lossy().starts_with(PARTIAL) {
            if used.elapsed().is_ok_and(|age| age >= HALF_MADE) {
                remove(&path, about.is_dir());
            }
        } else if about.is_file() && path.extension().is_some_and(|kind| kind == "crate") {
            kept.push((path == spare, used, about.len(), path));
        }
    }
    // The spared one last, and those used longest ago first.
    kept.sort();
    let mut all: u64 = kept.iter().map(|(_, _, size, _)| size).sum();
    for (spared, _, size, path) in kept {
        if all <= most || spared {
            break;
        }
        remove(&path, false);
        all -= size;
    }
}

fn remove(path: &Path, dir: bool) {
    let removed = if dir {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    if let Err(err) = removed
        && err.kind() != std::io::ErrorKind::NotFound
    {
        warn!("removing {} failed: {err}", path.display());
    }
}

#[cfg(test)]
mod tests;
