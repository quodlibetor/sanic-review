//! Noticing when the config file changes.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until},
};

use crate::config_edit;

/// Editors write a file in several steps (truncate, write, rename); wait for
/// the burst to finish before reloading.
const SETTLE: Duration = Duration::from_millis(250);

pub struct ConfigWatcher {
    // Dropping the watcher stops the events. A test that sends its own has
    // none.
    _watcher: Option<RecommendedWatcher>,
    /// When each event came.
    events: mpsc::UnboundedReceiver<Instant>,
    /// When the last event of a change not yet reported came. Its settle
    /// runs from here, whether or not anything waits on it.
    unreported: Option<Instant>,
}

impl ConfigWatcher {
    /// Watches the file's directory rather than the file, so replacing the
    /// file by rename (as most editors do) is still seen. A symlinked
    /// config is watched at the link and at the file it points to when
    /// this starts, since edits go to that file.
    pub fn new(path: &Path) -> Result<Self> {
        let target = config_edit::resolve_links(path)?;
        // Each file as the watcher names it: under the watched directory,
        // which is canonical so the link's `..`s and symlinked directories
        // don't make the same file look like another.
        let mut files: Vec<PathBuf> = Vec::new();
        for path in [path, target.as_path()] {
            let dir = path
                .parent()
                .map(Path::to_path_buf)
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| PathBuf::from("."));
            let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
            let name: OsString = path
                .file_name()
                .ok_or_else(|| eyre!("config path {} has no file name", path.display()))?
                .to_owned();
            let file = dir.join(name);
            if !files.contains(&file) {
                files.push(file);
            }
        }
        let dirs: Vec<PathBuf> = files
            .iter()
            .filter_map(|file| file.parent().map(Path::to_path_buf))
            .collect();
        let (tx, events) = mpsc::unbounded_channel();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let Ok(event) = event else { return };
                let touches_config = event.paths.iter().any(|p| files.contains(p));
                if touches_config && !matches!(event.kind, EventKind::Access(_)) {
                    // A closed receiver means serve is shutting down.
                    let _ = tx.send(Instant::now());
                }
            })
            .wrap_err("starting the config file watcher")?;
        for dir in &dirs {
            watcher
                .watch(dir, RecursiveMode::NonRecursive)
                .wrap_err_with(|| format!("watching {}", dir.display()))?;
        }
        Ok(Self {
            _watcher: Some(watcher),
            events,
            unreported: None,
        })
    }

    /// One that watches no file and hears only of the events sent it, so a
    /// test can run on the paused clock, which real events don't keep to.
    #[cfg(test)]
    pub(crate) fn fake() -> (mpsc::UnboundedSender<Instant>, Self) {
        let (tx, events) = mpsc::unbounded_channel();
        let watcher = Self {
            _watcher: None,
            events,
            unreported: None,
        };
        (tx, watcher)
    }

    /// When the change not yet reported will have settled, if there is one
    /// and nothing more is written.
    fn settles_at(&mut self) -> Option<Instant> {
        while let Ok(at) = self.events.try_recv() {
            self.unreported = Some(at);
        }
        self.unreported.map(|at| at + SETTLE)
    }

    /// Whether a change has settled that nothing has reported yet. It stays
    /// unreported.
    pub fn is_settled(&mut self) -> bool {
        self.settles_at().is_some_and(|at| at <= Instant::now())
    }

    /// Reports a change that has settled, if there is one, without waiting.
    pub fn take_settled(&mut self) -> bool {
        let settled = self.is_settled();
        if settled {
            self.unreported = None;
        }
        settled
    }

    /// Resolves after the config file changes and the writes have settled.
    /// Cancel-safe: `serve` races it against its poll timer.
    pub async fn changed(&mut self) {
        while !self.take_settled() {
            if let Some(at) = self.settles_at() {
                sleep_until(at).await;
            } else if let Some(at) = self.events.recv().await {
                self.unreported = Some(at);
            } else {
                std::future::pending::<()>().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn sees_writes_and_renames_but_not_siblings() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "a").unwrap();
        let mut watcher = ConfigWatcher::new(&path).unwrap();
        let wait = Duration::from_secs(5);

        std::fs::write(dir.path().join("other.toml"), "x").unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(500), watcher.changed())
                .await
                .is_err(),
            "a sibling file is not the config"
        );

        std::fs::write(&path, "b").unwrap();
        tokio::time::timeout(wait, watcher.changed()).await.unwrap();

        let tmp = dir.path().join(".config.toml.swp");
        std::fs::write(&tmp, "c").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        tokio::time::timeout(wait, watcher.changed()).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sees_edits_to_the_file_a_symlinked_config_points_to() {
        let dir = TempDir::new().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();
        let target = dotfiles.join("sanic.toml");
        std::fs::write(&target, "a").unwrap();
        let path = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let mut watcher = ConfigWatcher::new(&path).unwrap();

        // A file of the config's name beside the target isn't the config.
        std::fs::write(dotfiles.join("config.toml"), "x").unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(500), watcher.changed())
                .await
                .is_err()
        );
        config_edit::write_atomically(&path, "b").unwrap();
        tokio::time::timeout(Duration::from_secs(5), watcher.changed())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_change_is_reported_after_a_cancelled_wait() {
        use std::io::Write as _;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "a").unwrap();
        let mut watcher = ConfigWatcher::new(&path).unwrap();

        // An append is a single event.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"b")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // `serve`'s poll timer can win the race while the change settles.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), watcher.changed())
                .await
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(5), watcher.changed())
            .await
            .unwrap();
    }

    /// `serve` is away from the watcher for a whole poll cycle at a time.
    #[tokio::test(start_paused = true)]
    async fn a_change_settles_while_nothing_waits_on_it() {
        let (events, mut watcher) = ConfigWatcher::fake();
        events.send(Instant::now()).unwrap();
        // Cancelled while it settles.
        assert!(
            tokio::time::timeout(SETTLE / 5, watcher.changed())
                .await
                .is_err()
        );
        tokio::time::sleep(SETTLE).await;
        let start = Instant::now();
        watcher.changed().await;
        assert_eq!(Instant::now(), start);
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_writes_is_one_change_once_the_last_settles() {
        let (events, mut watcher) = ConfigWatcher::fake();
        let start = Instant::now();
        let burst = async {
            for _ in 0..4 {
                events.send(Instant::now()).unwrap();
                tokio::time::sleep(SETTLE / 2).await;
            }
        };
        let changed = async {
            watcher.changed().await;
            Instant::now() - start
        };
        let ((), at) = tokio::join!(burst, changed);
        // The last write came three halves in.
        assert_eq!(at, SETTLE / 2 * 3 + SETTLE);
        assert!(
            tokio::time::timeout(SETTLE * 4, watcher.changed())
                .await
                .is_err(),
            "one burst is one change"
        );
    }
}
