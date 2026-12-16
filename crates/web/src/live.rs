//! The dashboard's live refresh: the change token the presence heartbeat
//! answers with. A page compares it with the one it holds and, when they
//! differ, fires an event, on which every part that rereads itself sends
//! its htmx request ([`TRIGGER`]). Nothing on a page rereads on a timer.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::UNIX_EPOCH,
};

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use color_eyre::eyre::{Result, WrapErr};
use sanic_store::Store;
use tracing::debug;

use crate::{App, Shared, SyncStatus, run_files};

tokio::task_local! {
    /// The token as it stood when the request came in, before its handler
    /// read anything; see [`stamp`].
    static PAGE: String;
}

/// The `hx-trigger` of every part of a page that rereads itself: the
/// event `app.js` fires on the body when the token changes, and the one it
/// fires on the part alone to ask again for a reread a skip rule held
/// back.
pub const TRIGGER: &str = "sanic-change from:body, sanic-again";

/// What the token is made of that isn't read afresh for each beat.
pub struct Changes {
    /// A connection that never writes, so its `data_version` moves for
    /// every commit to the store, the dashboard's own included.
    store: Mutex<Store>,
    /// Picked as `serve` starts, so a restart always changes the token.
    boot: u64,
    /// Bumped by changes in memory a page shows: a head diff's fetch
    /// ending, and any of the [`Watches`] moving.
    pulse: AtomicU64,
    watches: Mutex<Watches>,
}

/// Watches on state a page shows that isn't in the store (the config as
/// loaded, the scheduler's due reviews, what `serve` is fetching or a run
/// waits on), each marked seen as the token is made, so a change to any
/// moves the token once.
#[derive(Default)]
pub struct Watches(Vec<Box<dyn Seen + Send>>);

impl Watches {
    /// Watches `rx` from now on; what it holds now counts as seen.
    #[must_use]
    pub fn with<T: Send + Sync + 'static>(mut self, rx: &tokio::sync::watch::Receiver<T>) -> Self {
        let mut rx = rx.clone();
        rx.mark_unchanged();
        self.0.push(Box::new(rx));
        self
    }

    /// These and `other`'s.
    #[must_use]
    pub fn and(mut self, other: Self) -> Self {
        self.0.extend(other.0);
        self
    }

    /// Whether any changed since last asked.
    fn changed(&mut self) -> bool {
        // Every one is marked seen, not just the first that changed.
        self.0.iter_mut().fold(false, |any, rx| rx.seen() | any)
    }
}

/// A watch that says whether it changed since last asked.
trait Seen {
    fn seen(&mut self) -> bool;
}

impl<T> Seen for tokio::sync::watch::Receiver<T> {
    fn seen(&mut self) -> bool {
        // A sender gone (`serve` shutting down) changes nothing more.
        let changed = self.has_changed().unwrap_or(false);
        self.mark_unchanged();
        changed
    }
}

impl Changes {
    pub fn new(store: Store, watches: Watches) -> Result<Self> {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes)
            .map_err(|err| color_eyre::eyre::eyre!("{err}"))
            .wrap_err("picking the dashboard's process id for its change token")?;
        Ok(Self {
            store: Mutex::new(store),
            boot: u64::from_le_bytes(bytes),
            pulse: AtomicU64::new(0),
            watches: Mutex::new(watches),
        })
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Something in memory a page shows changed.
    pub fn bump(&self) {
        self.pulse.fetch_add(1, Ordering::Relaxed);
    }
}

/// Takes the token before the handler reads anything, for the page it
/// renders to start with: a change that lands while it renders then moves
/// the token past the page's, and the first beat rereads, where a token
/// taken after would already count the change the page may have missed.
/// Not for the assets, nor for the heartbeat and `/csrf`, which render
/// no page.
pub async fn stamp(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if path.starts_with("/assets/") || matches!(path, "/favicon.ico" | "/presence" | "/csrf") {
        return next.run(req).await;
    }
    let token = token(&app);
    PAGE.scope(token, next.run(req)).await
}

/// The token [`stamp`] took for the request being answered, if any. A page
/// without one rereads at its first beat.
pub fn page_token() -> Option<String> {
    PAGE.try_with(Clone::clone).ok()
}

/// The token for everything a page may show as it stands now. It's
/// opaque: a page only compares it with the one it holds.
pub fn token(app: &App) -> String {
    made(app).token
}

/// A [`token`] and the store's part of it, for the heartbeat's debug log.
pub struct Made {
    pub token: String,
    /// `None` when reading it failed.
    pub data_version: Option<i64>,
}

/// Makes a [`token`], saying the store's part of it too.
pub fn made(app: &App) -> Made {
    let changes = &app.changes;
    if changes
        .watches
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .changed()
    {
        changes.bump();
    }
    let mut hash = DefaultHasher::new();
    let mut data_version = None;
    changes.boot.hash(&mut hash);
    changes.pulse.load(Ordering::Relaxed).hash(&mut hash);
    {
        let store = changes.store();
        // A read that fails leaves its part out; the minute still moves.
        match store.data_version() {
            Ok(version) => {
                version.hash(&mut hash);
                data_version = Some(version);
            }
            Err(err) => debug!("reading the store's data_version failed: {err:?}"),
        }
        match store.running_run_ids() {
            Ok(runs) => {
                for run in runs {
                    run.hash(&mut hash);
                    for session in [run_files::Session::One, run_files::Session::Two] {
                        run_files::size(&app.data_dir, run, session.transcript()).hash(&mut hash);
                    }
                }
            }
            Err(err) => debug!("reading the running runs failed: {err:?}"),
        }
    }
    // Where syncing stands, but not how long ago: the minute below keeps
    // "synced 3m ago" true, and the heartbeat's answer carries the words.
    match app.control.sync_status() {
        SyncStatus::Never => 0u8.hash(&mut hash),
        SyncStatus::Syncing => 1u8.hash(&mut hash),
        SyncStatus::Paused(_) => 2u8.hash(&mut hash),
        SyncStatus::BudgetLow(until) => {
            3u8.hash(&mut hash);
            until.hash(&mut hash);
        }
        SyncStatus::Synced(_) => 4u8.hash(&mut hash),
        SyncStatus::Failed { why, .. } => {
            5u8.hash(&mut hash);
            why.hash(&mut hash);
        }
    }
    let minute = app
        .clock
        .now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() / 60);
    minute.hash(&mut hash);
    Made {
        token: format!("{:016x}", hash.finish()),
        data_version,
    }
}
