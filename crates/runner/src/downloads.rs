//! The fetches from GitHub that go on in this process, and which runs wait for
//! which, for the runs' logs.
//!
//! A fetch belongs to no run: two that need the same one see the same. It's all
//! in memory, one [`Downloads`] for each data dir; what a run's log keeps is
//! for its caller to store.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use sanic_core::{
    repo::RepoName,
    run::{DownloadGot, Downloaded},
};
use tokio::{sync::watch, time::Instant};
use tracing::{info, warn};

use crate::progress::{Phase, Progress};

/// How often a page counts on while a download says nothing.
pub(crate) const TICK: Duration = Duration::from_secs(1);

/// How many runs' lines are kept after they're over, for a page still open.
const RUNS: usize = 64;

/// How many fetches are kept before those that are over and no run's lines need
/// are forgotten.
const FETCHES: usize = 256;

/// How long a repository may take to turn out to need no download before its
/// line says that it's being looked at.
const QUIET: Duration = Duration::from_secs(3);

/// A download that takes less isn't logged.
const NOTABLE: Duration = Duration::from_secs(5);

/// What a fetch is of: a repository's default branch, or one of its PRs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct What {
    pub repo: RepoName,
    pub pull: Option<u32>,
}

impl What {
    #[must_use]
    pub fn branch(repo: &RepoName) -> Self {
        Self {
            repo: repo.clone(),
            pull: None,
        }
    }

    #[must_use]
    pub fn url(&self) -> String {
        let repo = format!("https://github.com/{}", self.repo);
        match self.pull {
            Some(number) => format!("{repo}/pull/{number}"),
            None => repo,
        }
    }
}

/// Why an attempt was given up for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Again {
    /// It crawled, at so many bytes a second.
    Slow(Option<u64>),
    /// The connection broke.
    Broke(&'static str),
    /// You asked.
    Asked,
}

/// A fetch as it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetch {
    pub id: u64,
    pub what: What,
    pub progress: Progress,
    /// The attempt under way, or the last there was, from 1.
    pub attempt: u32,
    /// Why there was another before that.
    pub again: Option<Again>,
    /// How it ended, if it has: why it failed, in words of our own.
    pub ended: Option<Result<(), String>>,
    /// How long it took, or has so far.
    pub took: Duration,
    /// How long git has said nothing of it, which it does while nothing comes.
    pub silent: Duration,
    /// Whether [`Downloads::retry`] would do something about it.
    pub can_retry: bool,
}

/// Starts a failed fetch over.
type Restart = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

struct Known {
    fetch: Fetch,
    began: Instant,
    heard: Instant,
    /// The attempt you asked to be dropped, last.
    drop: watch::Sender<u32>,
    restart: Restart,
    /// Whether it was started over since it failed.
    restarted: bool,
    /// Whether the log says that it's a long one.
    logged: bool,
}

impl Known {
    fn can_retry(&self) -> bool {
        match &self.fetch.ended {
            // Not twice, for two clicks.
            None => *self.drop.borrow() != self.fetch.attempt,
            Some(Ok(())) => false,
            Some(Err(_)) => !self.restarted,
        }
    }
}

/// Where a run stands with something it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Got {
    /// It waits for it.
    NotYet,
    Yes,
    /// It went on without the latest, because of this, but with an `older` copy
    /// if there was one.
    Without {
        why: String,
        older: bool,
    },
    /// It was over before that was settled.
    Over,
}

/// One thing a run needs, for its log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub what: What,
    /// Its agent asked for it, rather than its profile.
    pub asked: bool,
    pub got: Got,
    /// Its download, if there was one.
    pub fetch: Option<Fetch>,
    /// It waits for its turn at the repository.
    pub waits: bool,
}

/// What a run's log says of downloads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lines {
    pub lines: Vec<Line>,
    /// How soon it goes on without those not here, while it waits for any.
    pub left: Option<Duration>,
}

impl Line {
    /// This, as a finished run's log keeps it.
    #[must_use]
    pub fn kept(&self) -> Downloaded {
        let fetch = self.fetch.as_ref();
        Downloaded {
            repo: self.what.repo.clone(),
            pull: self.what.pull,
            asked: self.asked,
            got: match &self.got {
                Got::Yes => DownloadGot::Had,
                Got::Without { why, older } => DownloadGot::Without {
                    why: why.clone(),
                    older: *older,
                },
                Got::NotYet | Got::Over => DownloadGot::Over,
            },
            failed: fetch.and_then(|fetch| fetch.ended.clone()?.err()),
            received: fetch.and_then(|fetch| fetch.progress.received),
            seconds: fetch.map_or(0, |fetch| fetch.took.as_secs()),
            attempts: fetch.map_or(0, |fetch| fetch.attempt),
        }
    }
}

impl From<Downloaded> for Line {
    /// What was kept of one, which nothing more can be done about.
    fn from(kept: Downloaded) -> Self {
        let what = What {
            repo: kept.repo,
            pull: kept.pull,
        };
        let progress = Progress {
            received: kept.received,
            ..Progress::default()
        };
        let fetch = (kept.attempts > 0).then(|| Fetch {
            id: 0,
            what: what.clone(),
            progress,
            attempt: kept.attempts,
            again: None,
            ended: Some(kept.failed.map_or(Ok(()), Err)),
            took: Duration::from_secs(kept.seconds),
            silent: Duration::ZERO,
            can_retry: false,
        });
        Self {
            what,
            asked: kept.asked,
            got: match kept.got {
                DownloadGot::Had => Got::Yes,
                DownloadGot::Without { why, older } => Got::Without { why, older },
                DownloadGot::Over => Got::Over,
            },
            fetch,
            waits: false,
        }
    }
}

struct Need {
    what: What,
    asked: bool,
    got: Got,
    since: Instant,
    /// The first fetch that counts for it.
    from: u64,
    /// The fetch as it was once it had it: later ones are for others.
    had: Option<Fetch>,
    /// [`Need::had`] from before it needed it again.
    before: Option<Fetch>,
}

struct Run {
    id: i64,
    needs: Vec<Need>,
    until: Option<Instant>,
}

#[derive(Default)]
struct State {
    last: u64,
    /// The latest of each, whether it goes on or not.
    fetches: HashMap<What, Known>,
    /// How many wait for a turn, by what for.
    waiting: HashMap<What, usize>,
    runs: VecDeque<Run>,
}

impl State {
    fn run(&mut self, id: i64) -> Option<&mut Run> {
        self.runs.iter_mut().find(|run| run.id == id)
    }

    fn fetch(&self, what: &What, now: Instant) -> Option<Fetch> {
        let known = self.fetches.get(what)?;
        let mut fetch = known.fetch.clone();
        if fetch.ended.is_none() {
            fetch.took = now - known.began;
            fetch.silent = now - known.heard;
        }
        fetch.can_retry = known.can_retry();
        Some(fetch)
    }

    fn by_id(&mut self, id: u64) -> Option<&mut Known> {
        self.fetches.values_mut().find(|known| known.fetch.id == id)
    }

    /// Whether a run's lines show what's fetched of `what`.
    fn shown(&self, what: &What) -> bool {
        let needs = self.runs.iter().flat_map(|run| &run.needs);
        needs
            .into_iter()
            .any(|n| n.what == *what && n.had.is_none())
    }

    fn line(&self, need: &Need, now: Instant) -> Option<Line> {
        let line = |got: &Got, fetch, waits| {
            Some(Line {
                what: need.what.clone(),
                asked: need.asked,
                got: got.clone(),
                fetch,
                waits,
            })
        };
        if let Some(had) = &need.had {
            return line(&Got::Yes, Some(had.clone()), false);
        }
        if need.got == Got::Yes {
            return None;
        }
        let fetch = self.fetch(&need.what, now);
        let fetch = fetch.filter(|fetch| fetch.id >= need.from);
        let waits = need.got == Got::NotYet && self.waiting.contains_key(&need.what);
        let slow = need.got == Got::NotYet && now - need.since >= QUIET;
        if fetch.is_some() || waits || slow || matches!(need.got, Got::Without { .. }) {
            return line(&need.got, fetch, waits);
        }
        let before = need.before.clone()?;
        line(&Got::Yes, Some(before), false)
    }
}

pub struct Downloads {
    state: Mutex<State>,
    /// Moves when what a run's lines say does.
    changed: watch::Sender<u64>,
}

impl Downloads {
    /// Those into the mirrors under `root`.
    pub(crate) fn of(root: &Path) -> Arc<Self> {
        static ALL: LazyLock<Mutex<HashMap<PathBuf, Arc<Downloads>>>> =
            LazyLock::new(Mutex::default);
        let mut all = ALL.lock().unwrap_or_else(PoisonError::into_inner);
        let new = || {
            Arc::new(Self {
                state: Mutex::default(),
                changed: watch::Sender::new(0),
            })
        };
        Arc::clone(all.entry(root.to_owned()).or_insert_with(new))
    }

    /// Those of a data dir.
    #[must_use]
    pub fn in_data_dir(data_dir: &Path) -> Arc<Self> {
        Self::of(&data_dir.join("mirrors"))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Moves whenever what [`Downloads::lines`] says of a run may have.
    #[must_use]
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Starts run `id`'s lines, in place of those of an earlier attempt.
    pub fn begin_run(&self, id: i64) {
        let mut state = self.state();
        state.runs.retain(|run| run.id != id);
        if state.runs.len() >= RUNS {
            state.runs.pop_front();
        }
        state.runs.push_back(Run {
            id,
            needs: Vec::new(),
            until: None,
        });
    }

    /// Run `id` needs `what`, which it `asked` for or its profile gives it. A
    /// download that goes on already counts. Nothing for a run that wasn't begun.
    pub fn need(&self, id: i64, what: &What, asked: bool) {
        let mut state = self.state();
        let last = state.fetches.get(what).map(|known| &known.fetch);
        let failed = last.is_some_and(|fetch| matches!(fetch.ended, Some(Err(_))));
        let from = last
            .filter(|fetch| fetch.ended.is_none())
            .map_or(state.last + 1, |fetch| fetch.id);
        let Some(run) = state.run(id) else { return };
        let need = Need {
            what: what.clone(),
            asked,
            got: Got::NotYet,
            since: Instant::now(),
            from,
            had: None,
            before: None,
        };
        let same = |need: &&mut Need| need.what == *what && need.asked == asked;
        if let Some(known) = run.needs.iter_mut().find(same) {
            // One it went without and you had downloaded since is its own.
            let from = if known.had.is_none() && !failed {
                known.from
            } else {
                need.from
            };
            let before = known.had.take().or(known.before.take());
            *known = Need {
                from,
                before,
                ..need
            };
        } else {
            run.needs.push(need);
        }
        drop(state);
        self.change();
    }

    /// Run `id` has `what`, which it [`Downloads::need`]s, now, or goes on
    /// without it. Only the first word on that counts: a wait that ran out
    /// isn't undone by what comes of it later.
    pub fn got(&self, id: i64, what: &What, asked: bool, got: Got) {
        let mut state = self.state();
        let fetch = state.fetch(what, Instant::now());
        let Some(run) = state.run(id) else { return };
        let same = |need: &&mut Need| need.what == *what && need.asked == asked;
        if let Some(need) = run.needs.iter_mut().find(same)
            && need.got == Got::NotYet
        {
            if got == Got::Yes {
                let had = fetch.filter(|fetch| fetch.id >= need.from);
                need.had = had.or(need.before.take());
            }
            need.got = got;
        }
        drop(state);
        self.change();
    }

    /// When run `id` goes on without what isn't here, or that it waits for none.
    pub fn until(&self, id: i64, until: Option<Instant>) {
        if let Some(run) = self.state().run(id) {
            run.until = until;
        }
        self.change();
    }

    /// Run `id` is over: whatever it still waited for it never got.
    pub fn end_run(&self, id: i64) {
        if let Some(run) = self.state().run(id) {
            run.until = None;
            for need in &mut run.needs {
                if need.got == Got::NotYet {
                    need.got = Got::Over;
                }
            }
        }
        self.change();
    }

    /// Has pages reread every moment until the answer drops, since what the log
    /// says of time goes on while nothing else changes.
    #[must_use = "it ends when this drops"]
    pub fn ticking(self: &Arc<Self>) -> Ticking {
        let downloads = Arc::clone(self);
        Ticking(tokio::spawn(async move {
            loop {
                tokio::time::sleep(TICK).await;
                downloads.change();
            }
        }))
    }

    /// What run `id`'s log says; `None` if it isn't known here, as after
    /// `serve` was restarted.
    #[must_use]
    pub fn lines(&self, id: i64) -> Option<Lines> {
        let state = self.state();
        let now = Instant::now();
        let run = state.runs.iter().find(|run| run.id == id)?;
        let waits = run.needs.iter().any(|need| need.got == Got::NotYet);
        Some(Lines {
            lines: run
                .needs
                .iter()
                .filter_map(|need| state.line(need, now))
                .collect(),
            left: run
                .until
                .filter(|_| waits)
                .map(|until| until.saturating_duration_since(now)),
        })
    }

    /// The latest fetch of `what`.
    #[must_use]
    pub fn latest(&self, what: &What) -> Option<Fetch> {
        self.state().fetch(what, Instant::now())
    }

    /// Drops fetch `id`'s `attempt` for a new one, or if it failed starts it
    /// over. `false` if there's nothing to do: it's done, or a page that was
    /// drawn before asks again. Call it within the runtime.
    pub fn retry(&self, id: u64, attempt: u32) -> bool {
        let restart = {
            let mut state = self.state();
            let Some(known) = state.by_id(id) else {
                return false;
            };
            if known.fetch.attempt != attempt || !known.can_retry() {
                return false;
            }
            if known.fetch.ended.is_some() {
                known.restarted = true;
                Some(Arc::clone(&known.restart))
            } else {
                known.drop.send_replace(attempt);
                None
            }
        };
        self.change();
        if let Some(restart) = restart {
            tokio::spawn(restart());
        }
        true
    }

    /// Something waits for its turn to fetch `what` until the answer drops.
    pub(crate) fn waiting(self: &Arc<Self>, what: &What) -> Waiting {
        *self.state().waiting.entry(what.clone()).or_default() += 1;
        self.change();
        Waiting {
            downloads: Arc::clone(self),
            what: what.clone(),
        }
    }

    /// A fetch of `what` starts, which `restart` starts over once it failed.
    pub(crate) fn begin(self: &Arc<Self>, what: &What, restart: Restart) -> Download {
        let mut state = self.state();
        state.last += 1;
        let id = state.last;
        let (drop, dropped) = watch::channel(0);
        let known = Known {
            fetch: Fetch {
                id,
                what: what.clone(),
                progress: Progress::default(),
                attempt: 0,
                again: None,
                ended: None,
                took: Duration::ZERO,
                silent: Duration::ZERO,
                can_retry: true,
            },
            began: Instant::now(),
            heard: Instant::now(),
            drop,
            restart,
            restarted: false,
            logged: false,
        };
        if state.fetches.len() >= FETCHES {
            let State { fetches, runs, .. } = &mut *state;
            let needed = |what: &What| {
                let mut needs = runs.iter().flat_map(|run| &run.needs);
                needs.any(|need| need.what == *what)
            };
            fetches.retain(|what, known| known.fetch.ended.is_none() || needed(what));
        }
        state.fetches.insert(what.clone(), known);
        std::mem::drop(state);
        Download {
            downloads: Arc::clone(self),
            what: what.clone(),
            id,
            attempt: 0,
            dropped,
        }
    }
}

/// See [`Downloads::ticking`].
pub struct Ticking(tokio::task::JoinHandle<()>);

impl Drop for Ticking {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) struct Waiting {
    downloads: Arc<Downloads>,
    what: What,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut state = self.downloads.state();
        if let Some(n) = state.waiting.get_mut(&self.what) {
            *n -= 1;
            if *n == 0 {
                state.waiting.remove(&self.what);
            }
        }
        drop(state);
        self.downloads.change();
    }
}

/// A fetch's end of its record. Dropped before it ends, it was stopped.
pub(crate) struct Download {
    downloads: Arc<Downloads>,
    pub(crate) what: What,
    id: u64,
    attempt: u32,
    dropped: watch::Receiver<u32>,
}

impl Download {
    fn update(&self, change: impl FnOnce(&mut Known)) {
        let mut state = self.downloads.state();
        let known = state.fetches.get_mut(&self.what);
        let Some(known) = known.filter(|known| known.fetch.id == self.id) else {
            return;
        };
        let was = known.fetch.clone();
        change(known);
        let told = known.fetch != was && state.shown(&self.what);
        drop(state);
        if told {
            self.downloads.change();
        }
    }

    /// Another attempt starts, the last one being given up because of `again`.
    pub(crate) fn attempt(&mut self, again: Option<Again>) {
        self.attempt += 1;
        let attempt = self.attempt;
        self.update(|known| {
            known.fetch.attempt = attempt;
            known.fetch.progress = Progress::default();
            known.heard = Instant::now();
            known.fetch.again = again.or(known.fetch.again);
        });
        let url = self.what.url();
        match again {
            Some(Again::Slow(_)) => {
                warn!(%url, attempt, "the download crawled; trying again on a new connection");
            }
            Some(Again::Broke(why)) => {
                warn!(%url, attempt, "the download broke off ({why}); trying it again");
            }
            Some(Again::Asked) => info!(%url, attempt, "downloading again, as you asked"),
            None => {}
        }
    }

    /// Done once you ask for the current attempt to be dropped.
    pub(crate) fn dropped(&self) -> impl Future<Output = ()> + Send + 'static {
        let (mut dropped, attempt) = (self.dropped.clone(), self.attempt);
        async move {
            if dropped.wait_for(|n| *n == attempt).await.is_err() {
                // Another fetch of the same took its place on record.
                std::future::pending::<()>().await;
            }
        }
    }

    /// Has pages that show it reread, since it has been going for longer.
    pub(crate) fn tick(&self) {
        if self.downloads.state().shown(&self.what) {
            self.downloads.change();
        }
    }

    pub(crate) fn progress(&self, progress: Progress) {
        let mut long = false;
        self.update(|known| {
            let was = known.fetch.progress;
            known.heard = Instant::now();
            known.fetch.progress = Progress {
                // Git leaves it out once everything's here.
                received: progress.received.or(was.received),
                ..progress
            };
            if progress.phase == Phase::Preparing {
                known.fetch.progress.received = None;
            }
            long = progress.speed.is_some() && !known.logged && known.began.elapsed() >= NOTABLE;
            known.logged |= long;
        });
        if long {
            let Progress { percent, speed, .. } = progress;
            info!(
                url = self.what.url(),
                percent, speed, "downloading, which takes a while"
            );
        }
    }

    pub(crate) fn end(&self, ended: Result<(), String>) {
        let mut size = None;
        self.update(|known| {
            if known.fetch.ended.is_none() {
                known.fetch.took = known.began.elapsed();
                size = ended
                    .is_ok()
                    .then_some((known.fetch.took, known.fetch.progress.received));
                known.fetch.ended = Some(ended);
            }
        });
        if let Some((took, Some(bytes))) = size
            && took >= NOTABLE
        {
            info!(
                url = self.what.url(),
                bytes,
                seconds = took.as_secs(),
                "downloaded"
            );
        }
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        self.end(Err("it was stopped".to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn what(name: &str) -> What {
        What::branch(&RepoName::new("chaos", name))
    }

    fn downloads() -> Arc<Downloads> {
        Arc::new(Downloads {
            state: Mutex::default(),
            changed: watch::Sender::new(0),
        })
    }

    fn nothing() -> Restart {
        Arc::new(|| Box::pin(async {}))
    }

    fn receiving(percent: u8) -> Progress {
        Progress {
            phase: Phase::Receiving,
            percent: Some(percent),
            received: Some(5),
            speed: Some(1),
        }
    }

    fn line(all: &Downloads, run: i64) -> Option<Line> {
        all.lines(run).unwrap().lines.into_iter().next()
    }

    #[tokio::test]
    async fn runs_that_wait_for_one_fetch_both_see_it() {
        let all = downloads();
        let rings = what("rings");
        all.begin_run(1);
        all.need(1, &rings, false);
        assert_eq!(line(&all, 1), None, "it may need no download");
        let mut fetch = all.begin(&rings, nothing());
        fetch.attempt(None);
        all.begin_run(2);
        all.need(2, &rings, true);
        let mut changes = all.changes();
        changes.mark_unchanged();
        fetch.progress(receiving(40));
        assert!(changes.has_changed().unwrap());
        for run in [1, 2] {
            let line = line(&all, run).unwrap();
            assert_eq!(line.fetch.unwrap().progress, receiving(40));
        }
        // One had enough of waiting, and still sees it.
        let late = Got::Without {
            why: "late".into(),
            older: false,
        };
        all.got(1, &rings, false, late.clone());
        fetch.end(Ok(()));
        all.got(2, &rings, true, Got::Yes);
        all.got(1, &rings, false, Got::Yes);
        assert_eq!(line(&all, 1).unwrap().got, late, "it's too late for that");
        let done = |run| line(&all, run).unwrap().fetch.unwrap().ended;
        assert_eq!((done(1), done(2)), (Some(Ok(())), Some(Ok(()))));

        // A later one is nothing to the run that had this one, or to a new run
        // that needs none.
        let mut later = all.begin(&rings, nothing());
        later.attempt(None);
        assert_eq!(line(&all, 2).unwrap().fetch.unwrap().id, 1);
        all.need(2, &rings, true);
        assert_eq!(line(&all, 2).unwrap().fetch.unwrap().id, 2);
        later.end(Ok(()));
        all.got(2, &rings, true, Got::Yes);
        // Asked for once more, there's nothing new to download.
        all.need(2, &rings, true);
        assert_eq!(line(&all, 2).unwrap().got, Got::Yes);
        all.begin_run(3);
        all.need(3, &rings, false);
        all.got(3, &rings, false, Got::Yes);
        assert_eq!(line(&all, 3), None);
        assert_eq!(all.lines(4), None);
    }

    #[tokio::test]
    async fn a_retry_is_of_the_attempt_it_was_asked_for() {
        let all = downloads();
        let rings = what("rings");
        let (ran, mut runs) = tokio::sync::mpsc::unbounded_channel();
        let restart: Restart = Arc::new(move || {
            let ran = ran.clone();
            Box::pin(async move { ran.send(()).unwrap() })
        });
        let mut fetch = all.begin(&rings, restart);
        fetch.attempt(None);
        let id = all.latest(&rings).unwrap().id;
        assert!(!all.retry(id, 2) && !all.retry(id + 1, 1));
        assert!(all.latest(&rings).unwrap().can_retry);
        assert!(all.retry(id, 1));
        assert!(!all.retry(id, 1), "clicked twice");
        assert!(!all.latest(&rings).unwrap().can_retry);
        fetch.dropped().await;
        fetch.attempt(Some(Again::Asked));
        assert!(!all.retry(id, 1), "an old page");
        assert!(all.latest(&rings).unwrap().can_retry);

        // Failed, it's started over once.
        drop(fetch);
        assert!(all.latest(&rings).unwrap().ended.unwrap().is_err());
        assert!(all.retry(id, 2) && !all.retry(id, 2));
        runs.recv().await.unwrap();
        assert!(runs.try_recv().is_err());
    }
}
