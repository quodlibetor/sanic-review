//! The diff of a PR no review has a diff of, for its Files changed tab:
//! read from the runner's mirror at the PR's head, exactly as a review's
//! `pr.diff`, and kept under the data dir. When the mirror lacks the
//! head or the base, a fetch starts in the background, one per repo and
//! head, and the page polls until it lands; a page load never waits on
//! the network.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr};
use sanic_core::{pr::PrKey, repo::RepoName};
use sanic_runner::diff::DiffIndex;
use tracing::{info, warn};

use crate::{App, Shared};

/// Where the diffs are kept, under the data dir.
const DIR: &str = "head-diffs";

/// Numbers the partial diffs this process writes, so no two share a file.
static PARTIALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long a failed fetch is shown before a page load tries again.
const RETRY: Duration = Duration::from_secs(60);

/// How old a partial diff must be before it's taken for one a crashed or
/// killed writer left, and removed: far longer than any write takes.
const STALE: Duration = Duration::from_mins(10);

/// A PR's diff at its head, as far as the page can have it now.
#[derive(Debug)]
pub enum HeadDiff {
    Ready(DiffIndex),
    /// The mirror lacks the head or the base, and a fetch of them is on
    /// its way.
    Loading,
    /// Reading it, or the fetch, failed, with why.
    Failed(String),
    /// The mirror lacks the head or the base, and no fetch was started:
    /// the page isn't on Files changed.
    Unfetched,
}

/// A fetch into a mirror for a head's diff, by repo and head.
#[derive(Debug)]
pub enum Fetch {
    Running,
    Failed {
        at: std::time::SystemTime,
        error: String,
    },
}

/// The fetches started or failed, by repo and head.
pub type Fetches = std::collections::HashMap<(RepoName, String), Fetch>;

/// Where `key`'s diffs are kept.
fn pr_dir(data_dir: &Path, key: &PrKey) -> PathBuf {
    data_dir
        .join(DIR)
        .join(&key.repo.owner)
        .join(&key.repo.name)
        .join(key.number.to_string())
}

/// Where `key`'s diff at `head` on `base` is kept; `None` if either isn't
/// a plain commit name, which a path can't be built from.
fn path(data_dir: &Path, key: &PrKey, base: &str, head: &str) -> Option<PathBuf> {
    let plain = |sha: &str| !sha.is_empty() && sha.bytes().all(|b| b.is_ascii_alphanumeric());
    (plain(base) && plain(head)).then(|| pr_dir(data_dir, key).join(format!("{head}-{base}.diff")))
}

/// `key`'s kept diff at `head` on `base`, if there is one.
pub fn cached(data_dir: &Path, key: &PrKey, base: &str, head: &str) -> Option<DiffIndex> {
    let path = path(data_dir, key, base, head)?;
    std::fs::read_to_string(path)
        .ok()
        .map(|text| DiffIndex::parse(&text))
}

/// Keeps `text` as `key`'s diff at `head` on `base`, in place of any
/// other of its heads'.
fn keep(data_dir: &Path, key: &PrKey, base: &str, head: &str, text: &str) -> Result<()> {
    let Some(path) = path(data_dir, key, base, head) else {
        return Ok(());
    };
    let dir = pr_dir(data_dir, key);
    std::fs::create_dir_all(&dir).wrap_err_with(|| format!("creating {}", dir.display()))?;
    for entry in std::fs::read_dir(&dir).wrap_err_with(|| format!("listing {}", dir.display()))? {
        let entry = entry.wrap_err_with(|| format!("listing {}", dir.display()))?;
        let old = entry.path();
        let gone = match old.extension().and_then(|ext| ext.to_str()) {
            Some("diff") => old != path,
            // Another page may be writing its partial diff, so only one
            // too old for that.
            Some("partial") => stale(&entry),
            _ => false,
        };
        if gone {
            remove(&old)?;
        }
    }
    // Whole or not at all: a page reads it while another writes, and two
    // pages writing at once each write their own.
    let n = PARTIALS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let partial = path.with_extension(format!("{}-{n}.partial", std::process::id()));
    std::fs::write(&partial, text).wrap_err_with(|| format!("writing {}", partial.display()))?;
    std::fs::rename(&partial, &path).wrap_err_with(|| format!("writing {}", path.display()))
}

/// Whether `entry`, a partial diff, was last written long enough ago that
/// no writer can still be at it. File times are the system's, so this
/// reads the system's clock, not the dashboard's.
fn stale(entry: &std::fs::DirEntry) -> bool {
    entry
        .metadata()
        .and_then(|meta| meta.modified())
        .is_ok_and(|at| {
            std::time::SystemTime::now()
                .duration_since(at)
                .is_ok_and(|age| age > STALE)
        })
}

/// Removes `path`, which another page may have removed first.
fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(err).wrap_err_with(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Removes the diffs kept for `key`, partial ones included, as archiving
/// it does.
pub fn prune(data_dir: &Path, key: &PrKey) -> Result<()> {
    let dir = pr_dir(data_dir, key);
    match std::fs::remove_dir_all(&dir) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(err).wrap_err_with(|| format!("removing {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// `key`'s diff at `head` on `base`: kept, or read from the mirror and
/// kept, or else, if `fetch`, on its way, with a fetch started unless one
/// is already; without `fetch`, [`HeadDiff::Unfetched`].
pub async fn load(app: &Shared, key: &PrKey, base: &str, head: &str, fetch: bool) -> HeadDiff {
    if let Some(diff) = cached(&app.data_dir, key, base, head) {
        return HeadDiff::Ready(diff);
    }
    let (sources, repo, b, h) = (
        Arc::clone(&app.sources),
        key.repo.clone(),
        base.to_owned(),
        head.to_owned(),
    );
    let read = tokio::task::spawn_blocking(move || sources.pr_diff(&repo, &b, &h))
        .await
        .wrap_err("reading the PR's diff from the mirror")
        .and_then(std::convert::identity);
    match read {
        Ok(Some(text)) => {
            if let Err(err) = keep(&app.data_dir, key, base, head, &text) {
                warn!(url = %key.url(), "keeping the PR's diff failed: {err:?}");
            }
            HeadDiff::Ready(DiffIndex::parse(&text))
        }
        Ok(None) if fetch => start_fetch(app, key, base, head),
        Ok(None) => HeadDiff::Unfetched,
        Err(err) => {
            warn!(url = %key.url(), "reading the PR's diff from the mirror failed: {err:?}");
            HeadDiff::Failed(format!("{err:#}"))
        }
    }
}

/// Starts fetching `key`'s `head` and `base` into the mirror, unless a
/// fetch of that head is on its way or failed lately.
fn start_fetch(app: &Shared, key: &PrKey, base: &str, head: &str) -> HeadDiff {
    let id = (key.repo.clone(), head.to_owned());
    {
        let mut fetches = app.fetches();
        match fetches.get(&id) {
            Some(Fetch::Running) => return HeadDiff::Loading,
            Some(Fetch::Failed { at, error })
                if app
                    .clock
                    .now()
                    .duration_since(*at)
                    .is_ok_and(|ago| ago < RETRY) =>
            {
                return HeadDiff::Failed(error.clone());
            }
            _ => {}
        }
        fetches.insert(id.clone(), Fetch::Running);
    }
    let (app, key, base, head) = (
        Arc::clone(app),
        key.clone(),
        base.to_owned(),
        head.to_owned(),
    );
    tokio::spawn(async move {
        let outcome = app.sources.fetch(&key, &head, &base).await;
        let mut fetches = app.fetches();
        match outcome {
            Ok(()) => {
                info!(url = %key.url(), head, "fetched the PR's head for its diff");
                fetches.remove(&id);
            }
            Err(err) => {
                warn!(url = %key.url(), head, "fetching the PR's head for its diff failed: {err:?}");
                fetches.insert(
                    id,
                    Fetch::Failed {
                        at: app.clock.now(),
                        error: format!("{err:#}"),
                    },
                );
            }
        }
        // The pages waiting on it reread. Bumped before the fetch is let
        // go of, so whoever sees it gone sees the token moved too.
        app.changes.bump();
    });
    HeadDiff::Loading
}

impl App {
    fn fetches(&self) -> std::sync::MutexGuard<'_, Fetches> {
        self.fetches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
