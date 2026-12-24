//! Running queued reviews, a bounded number at a time across all PRs.
//!
//! When a review of a newer head arrives while one of an older head of the
//! same PR is running, the older one is stopped: its drafts would be about
//! code that has already changed.

use std::{
    any::Any,
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use color_eyre::eyre::{Report, Result, eyre};
use sanic_core::{
    authors::TeamMembers,
    clock::SystemClock,
    config::{Config, Profile, Reach, RunnerSettings},
    hold::HeadCheck,
    manual::ManualReviews,
    pr::{ClosedAs, PrKey},
    run::{
        DraftRevision, Lost, PrContext, ProcedureCheck, QueuedRun, Resume, ReviewResult,
        ReviewTrigger, Revision,
    },
    skip::SkipRules,
};
use sanic_github::ApiError;
use sanic_runner::downloads::{Downloads, Line};
use sanic_runner::extra::ClaudeReach;
use sanic_runner::place::Place;
use sanic_runner::review::{
    AgentProfile, Moved, ReferenceDir, ReviewRunner, Reviewed, RunSettings,
};
use sanic_store::{Refusal, Store};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::{self, JoinError, JoinSet},
};
use tracing::{Instrument, Span, debug, error, info, info_span, warn};

use crate::gate::{Gate, Replace, Waiting};
use crate::mcp::{
    access::{
        Access, Terms,
        back::{NO_TOOLS, NotBack, none_given_back},
    },
    chats,
};
use crate::references::References;
use crate::visibility::{Narrowed, Visibilities, known_as, narrow};
use sanic_web::RunWait;

pub struct Worker {
    runner: ReviewRunner,
    references: Arc<References>,
    /// What each run waits for from GitHub, for its log.
    downloads: Arc<Downloads>,
    data_dir: PathBuf,
    /// The GitHub login reviews are drafted for.
    me: String,
    store: Arc<Mutex<Store>>,
    settings: RwLock<Settings>,
    limit: Arc<Semaphore>,
    /// The review each PR has running, so a newer head can stop it, and
    /// apart from those, its running regeneration.
    active: Mutex<HashMap<ActiveKey, Active>>,
    /// Each run's resumed form while it tries resuming a session, so a
    /// crash then discards the worktree at that session's path, not only
    /// the one at the run's own.
    resuming: Mutex<HashMap<i64, QueuedRun>>,
    /// Set by [`Worker::cancel_all`]: stopped runs are queued again rather
    /// than superseded, and nothing new starts.
    stopping: AtomicBool,
    /// How a run reaches the poller before it starts; see
    /// [`Worker::gated_context`]. Without one a run reads its PR as stored.
    gate: OnceLock<Gate>,
    /// What says which repositories are public.
    visibilities: OnceLock<Arc<dyn Visibilities>>,
    asking: Asking,
    /// What lets agents ask for more while they run. Without it they can't.
    access: OnceLock<Arc<Access>>,
}

/// A PR, and whether the run is a regeneration: one can run beside a
/// review of the PR, and isn't stopped by a newer head, since it's meant
/// for its source run's head.
type ActiveKey = (PrKey, bool);

fn active_key(run: &QueuedRun) -> ActiveKey {
    (run.request.key.clone(), run.revision.is_some())
}

struct Active {
    run_id: i64,
    head_sha: String,
    stop: Arc<Stopper>,
}

/// Why a running run was stopped, which decides how it's recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    NewerHead,
    /// The gate found the PR moved to another head before the run began.
    HeadMoved,
    /// Its PR is under another profile now, so intake decides afresh.
    ProfileMoved,
    /// Its head has to be checked for `.claude` again before it begins.
    Recheck,
    Shutdown,
    Cancelled,
}

/// What the run gate's summary says of a run's head.
enum Head {
    /// The run goes on: its head is the PR's, or it's a regeneration.
    Kept,
    /// The PR moved past it, so it's superseded, and this review, if
    /// any, is queued in its place.
    Moved(Option<Replace>),
}

/// The signal that stops a running run, and why.
#[derive(Default)]
struct Stopper {
    reason: Mutex<Option<Stop>>,
    notify: Notify,
}

impl Stopper {
    /// The first reason wins: a shutdown during a supersede is a supersede. Only a
    /// cancel overrides one that would have the PR's review start again.
    /// Returns whether `reason` is the one that won.
    fn stop(&self, reason: Stop) -> bool {
        let mut held = self.reason.lock().unwrap_or_else(PoisonError::into_inner);
        let again = matches!(*held, Some(Stop::Recheck | Stop::ProfileMoved));
        let won = held.is_none() || (again && reason == Stop::Cancelled);
        if won {
            *held = Some(reason);
        }
        drop(held);
        // `notify_one` keeps the wakeup if the run isn't waiting yet.
        self.notify.notify_one();
        won
    }

    fn reason(&self) -> Option<Stop> {
        *self.reason.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn stopped(&self) {
        if self.reason().is_some() {
            return;
        }
        self.notify.notified().await;
    }
}

/// Whether GitHub said what a run may be given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heard {
    Answer,
    /// It wasn't asked: nothing the run is given goes by it.
    NotAsked,
    /// It didn't, so what may be private is left out.
    Nothing,
}

/// How a run asks again which repositories are public, when it couldn't.
#[derive(Debug, Clone, Copy)]
struct Asking {
    /// The first pause, which doubles each time.
    first: Duration,
    longest: Duration,
    /// How long after the first failure it goes on without an answer.
    limit: Duration,
}

/// How long `run` has gone on asking, by [`Asking`].
struct Patience {
    asking: Asking,
    until: Option<tokio::time::Instant>,
    pause: Duration,
    /// What its strip says meanwhile, until this is dropped.
    waiting: Option<Waiting>,
}

impl Patience {
    fn new(asking: Asking) -> Self {
        Self {
            asking,
            until: None,
            pause: asking.first,
            waiting: None,
        }
    }
}

/// What to do about `run`, which failed so as to keep its session.
fn again(run: &QueuedRun) -> &'static str {
    if run.revision.is_some() {
        "regenerate again"
    } else {
        "review it again"
    }
}

/// How long a run waits for a worktree path that someone else has.
const PLACE_LIMIT: Duration = Duration::from_secs(10);

/// Outlasts a rate limit, which GitHub resets by the hour.
const ASKING: Asking = Asking {
    first: Duration::from_secs(2),
    longest: Duration::from_secs(60),
    limit: Duration::from_mins(65),
};

/// The parts of the config runs use. Replaced on reload; a run reads them
/// when it starts.
struct Settings {
    /// By profile name.
    profiles: HashMap<String, AgentProfile>,
    runner: RunnerSettings,
    manual_reviews: ManualReviews,
    git_url: String,
}

impl Settings {
    fn new(config: &Config) -> Self {
        Self {
            profiles: config
                .profiles
                .iter()
                .map(|p| (p.name.clone(), AgentProfile::from(p)))
                .collect(),
            runner: config.runner.clone(),
            manual_reviews: config.manual_reviews(),
            git_url: config.github.git_url.clone(),
        }
    }
}

/// The base of `run`'s PR as last recorded, or the run's own if that's of
/// another head by now.
fn base_now(store: &Store, run: &QueuedRun) -> Result<String> {
    let req = &run.request;
    let now = store.review_request(&req.key)?;
    let now = now.filter(|now| now.head_sha == req.head_sha);
    Ok(now.map_or_else(|| req.base_sha.clone(), |now| now.base_sha))
}

/// Whether `run`'s PR moved to another head, as the summary just
/// stored says, so it's superseded, and if so the review to queue in
/// its place, if any; see [`Worker::gated_context`]. Fails if GitHub
/// no longer shows the PR.
fn moved(store: &Store, run: &QueuedRun, pushed: bool) -> Result<Head> {
    let key = &run.request.key;
    if store.closed_as(key)? == Some(ClosedAs::Gone) {
        return Err(eyre!("the PR isn't visible to the token"));
    }
    let Some(request) = store.review_request(key)? else {
        return Ok(Head::Kept);
    };
    let head = request.head_sha;
    if head == run.request.head_sha {
        return Ok(Head::Kept);
    }
    if run.revision.is_some() {
        info!(head = %head, "the PR moved to {head}; regenerating at the run's own head");
        return Ok(Head::Kept);
    }
    let replace = if store.run_by_hand(run.id)? {
        info!(
            head = %head,
            "the PR moved to {head} while the review you started waited; reviewing {head} instead"
        );
        Some(Replace::ByHand {
            key: key.clone(),
            // Not its PR's, which the new review follows by itself, also when you
            // change that before it starts.
            effort: store.runs_own_effort(run.id)?,
        })
    } else {
        info!(head = %head, "the PR moved to {head} while it waited to start");
        (!pushed).then(|| Replace::Automatic(key.clone()))
    };
    Ok(Head::Moved(replace))
}

/// Queues `run`, which hasn't begun, where it was, to be checked again, or if its
/// PR has moved on supersedes it, as [`Worker::gated_context`] does, and returns
/// what to review in its place. A review of the new head may be queued already, or
/// nothing else be coming.
fn back_to_check(store: &mut Store, run: &QueuedRun) -> Result<Option<Replace>> {
    let base = base_now(store, run)?;
    if store.back_to_check(run.id, &base)? {
        return Ok(None);
    }
    let key = &run.request.key;
    let mut queued = store.queued_reviews()?.into_iter();
    let coming = queued.any(|other| other.request.key == *key);
    let replace = match moved(store, run, coming) {
        Ok(Head::Moved(replace)) => replace,
        Ok(Head::Kept) => None,
        Err(err) => {
            store.fail_run(run.id, &format!("{err:#}"))?;
            return Ok(None);
        }
    };
    store.supersede_run(run.id)?;
    Ok(replace)
}

/// Records what a check of `key`'s head on its base found, or why it failed, and
/// has what held the PRs it was `before` a rename hold it too.
fn record_reach(
    store: &mut Store,
    key: &PrKey,
    (base, head): (&str, &str),
    reach: Result<ClaudeReach>,
    before: Result<Vec<PrKey>>,
) {
    let failed = |what: &str, err: &Report| {
        warn!(url = %key.url(), "{what} for `.claude` changes failed: {err:?}");
        format!("{err:#}")
    };
    let mut own = Vec::new();
    let found = match reach {
        Ok(reach) => {
            own = reach.own;
            let beneath = reach.beneath.map_err(|err| {
                let err = failed("checking beneath a PR", &err);
                format!("only its own changes could be, not what's beneath it: {err}")
            });
            beneath.map(|beneath| [&*own, &*beneath].concat())
        }
        Err(err) => Err(failed("checking a PR", &err)),
    };
    let (before, found) = match before {
        Ok(before) => (before, found),
        Err(err) => {
            let err = failed("looking for a PR's earlier hold", &err);
            let why = "it couldn't be told whether it was held before its repository was renamed";
            (Vec::new(), Err(format!("{why}: {err}")))
        }
    };
    let mut record = || {
        // What was found counts, whatever else failed.
        for was in &before {
            store.take_over_claude_holds(was, key)?;
        }
        store.record_own_findings(key, base, head, &own)?;
        let found = found.as_deref().map_err(String::as_str);
        store.record_check(key, base, head, found)
    };
    match (record(), &found) {
        (Err(err), _) => {
            warn!(url = %key.url(), "recording the `.claude` check failed: {err:?}");
        }
        (Ok(()), Ok(found)) => {
            info!(head, found = found.len(), "checked for `.claude` changes");
        }
        (Ok(()), Err(_)) => {}
    }
}

/// Supersedes the queued reviews of PRs `skips` leaves unlisted, which are
/// never reviewed automatically; with `was`, only of those it listed.
/// Failing is logged, not fatal.
pub fn supersede_unlisted(store: &mut Store, skips: &SkipRules, was: Option<&SkipRules>) {
    let newly = |profile: &str, author: &str| {
        skips.unlisted(profile, author) && !was.is_some_and(|was| was.unlisted(profile, author))
    };
    match store.supersede_queued_reviews(newly) {
        Ok(keys) => {
            for key in keys {
                info!(url = %key.url(), "queued review superseded: `authors` excludes its author");
            }
        }
        Err(err) => warn!("superseding queued reviews of skipped authors failed: {err:?}"),
    }
}

/// Supersedes the queued automatic reviews that `manual` lists only, which
/// nothing queues any more; with `was`, only those it didn't. A PR you've
/// started a review of by hand keeps its runs. Logs each, then their
/// count; failing is logged, not fatal. Returns the count.
pub fn supersede_listed(
    store: &mut Store,
    manual: &ManualReviews,
    was: Option<&ManualReviews>,
) -> usize {
    let newly = |run: &QueuedRun| {
        let (profile, author) = (&run.request.profile, &run.request.author);
        manual.lists(profile, author) && !was.is_some_and(|was| was.lists(profile, author))
    };
    match store.supersede_automatic_reviews(newly) {
        Ok(dropped) => {
            for run in &dropped {
                info!(
                    url = %run.request.key.url(),
                    run = run.id,
                    "queued review superseded: {} isn't in auto_review_authors \
                     (other_authors = \"list\")",
                    run.request.author
                );
            }
            if !dropped.is_empty() {
                info!(
                    "dropped {} held reviews: other_authors = \"list\"",
                    dropped.len()
                );
            }
            dropped.len()
        }
        Err(err) => {
            warn!("superseding queued reviews of authors that are only listed failed: {err:?}");
            0
        }
    }
}

/// Supersedes the queued reviews of PRs that are
/// [`Stale`](sanic_store::Stale) for `me`, of `only` if given. Failing is
/// logged, not fatal.
pub fn supersede_stale(store: &mut Store, me: &str, only: Option<&PrKey>) {
    match store.supersede_stale_reviews(me, only) {
        Ok(dropped) => {
            for (key, why) in &dropped {
                info!(url = %key.url(), "queued review superseded: {why}");
            }
        }
        Err(err) => {
            if let Some(key) = only {
                warn!(url = %key.url(), "superseding a stale queued review failed: {err:?}");
            } else {
                warn!("superseding stale queued reviews failed: {err:?}");
            }
        }
    }
}

impl Worker {
    pub fn new(data_dir: &Path, store: Arc<Mutex<Store>>, config: &Config, me: &str) -> Self {
        Self {
            runner: ReviewRunner::new(data_dir),
            references: Arc::new(References::new(
                data_dir,
                Arc::clone(&store),
                Arc::new(SystemClock),
            )),
            downloads: Downloads::in_data_dir(data_dir),
            data_dir: data_dir.to_owned(),
            me: me.to_owned(),
            store,
            settings: RwLock::new(Settings::new(config)),
            limit: Arc::new(Semaphore::new(config.runner.max_concurrent)),
            active: Mutex::default(),
            resuming: Mutex::default(),
            stopping: AtomicBool::new(false),
            gate: OnceLock::new(),
            visibilities: OnceLock::new(),
            asking: ASKING,
            access: OnceLock::new(),
        }
    }

    /// Has every run from now on ask `visibilities` which repositories are
    /// public. Without, none is known to be. Only the first set counts.
    pub(crate) fn set_visibilities(&self, visibilities: Arc<dyn Visibilities>) {
        let _ = self.visibilities.set(visibilities);
    }

    /// Has every run from now on let its agent ask for more through `access`,
    /// if its profile does. Only the first set counts.
    pub(crate) fn set_access(&self, access: Arc<Access>) {
        let _ = self.access.set(access);
    }

    /// Has every run from now on fetch its PR, and wait for its comments,
    /// through `gate` before it starts. Only the first gate set counts.
    pub(crate) fn set_gate(&self, gate: Gate) {
        let _ = self.gate.set(gate);
    }

    /// Stops every running review for shutdown, returning their PRs. Each
    /// is queued again, so the next start runs (or holds) it; see
    /// [`Worker::wait_idle`].
    pub fn cancel_all(&self) -> Vec<PrKey> {
        self.stopping.store(true, Ordering::SeqCst);
        let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        for run in active.values() {
            run.stop.stop(Stop::Shutdown);
        }
        let mut keys: Vec<PrKey> = active.keys().map(|(key, _)| key.clone()).collect();
        keys.sort();
        keys.dedup();
        keys
    }

    /// Waits up to `limit` for the cancelled reviews to wind down: agents
    /// killed, worktrees removed, runs requeued. `false` if some didn't.
    pub async fn wait_idle(&self, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let idle = self
                .active
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty();
            if idle {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Supersedes the queued reviews of PRs a reload took off the reviews
    /// you owe: unlisted by `skips` but listed by `was`. A review started by
    /// hand on a PR that was already unlisted is left to run.
    pub fn supersede_newly_unlisted(&self, was: &SkipRules, skips: &SkipRules) {
        supersede_unlisted(&mut self.store(), skips, Some(was));
    }

    /// Applies a reloaded config to runs that start from now on. Lowering
    /// `max_concurrent` takes effect as running runs finish.
    pub fn configure(&self, config: &Config) {
        let mut new = Settings::new(config);
        let mut settings = self
            .settings
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        new.manual_reviews = new
            .manual_reviews
            .with_members(Arc::clone(&settings.manual_reviews.members));
        let (old_max, new_max) = (settings.runner.max_concurrent, new.runner.max_concurrent);
        *settings = new;
        if new_max > old_max {
            self.limit.add_permits(new_max - old_max);
        } else if new_max < old_max {
            let limit = Arc::clone(&self.limit);
            let excess = u32::try_from(old_max - new_max).unwrap_or(u32::MAX);
            tokio::spawn(async move {
                if let Ok(permits) = limit.acquire_many_owned(excess).await {
                    permits.forget();
                }
            });
        }
    }

    /// Checks `key`'s `head` on `base` for `.claude` changes, in the
    /// mirror: every path the PR's commits touch, and where the `.claude`
    /// symlinks in its tree lead. So are the commits beneath it that the default
    /// branch doesn't have, unless its base branch has them and is one the PR's
    /// profile trusts. Records what reaches `.claude`, and why checking failed
    /// if it did.
    pub async fn check_head(&self, key: &PrKey, base: &str, head: &str) {
        loop {
            let trusted = self.trusted_base(&self.store(), key);
            let reach = self.look_into(key, base, head, trusted.as_deref()).await;
            // Before a rename it may have been held already.
            let before = self.held_before(key).await;
            let mut store = self.store();
            // A check goes by what's trusted as it's recorded, so nothing starts
            // by one that went by another word.
            if self.trusted_base(&store, key) == trusted {
                record_reach(&mut store, key, (base, head), reach, before);
                return;
            }
        }
    }

    /// The branch `key` is to be merged into, if its profile trusts it. Any
    /// doubt is a no.
    fn trusted_base(&self, store: &Store, key: &PrKey) -> Option<String> {
        let into = store.merges_into(key).unwrap_or_else(|err| {
            warn!(url = %key.url(), "reading the PR's base branch failed: {err:?}");
            None
        })?;
        let settings = self.settings.read().unwrap_or_else(PoisonError::into_inner);
        let profile = settings.profiles.get(&into.profile)?;
        profile.trusted_base(&into.branch?).map(str::to_owned)
    }

    /// Records the branches the config trusts, and has the queued reviews that
    /// it makes a difference to checked again. For `serve`'s start and each
    /// reload, once it goes by that config.
    pub fn trust_bases(&self, config: &Config) -> Result<()> {
        let trusts = |profile: &Profile| {
            let name = profile.name.clone();
            let bases = profile.trusted_bases.clone();
            bases.into_iter().map(move |base| (name.clone(), base))
        };
        let trusted = config.profiles.iter().flat_map(trusts).collect();
        self.store().trust_bases(&self.me, &trusted)
    }

    /// What of `key`'s `head` on `base` reaches `.claude`, for
    /// [`Worker::check_head`].
    async fn look_into(
        &self,
        key: &PrKey,
        base: &str,
        head: &str,
        trusted: Option<&str>,
    ) -> Result<ClaudeReach> {
        let git_url = self
            .settings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .git_url
            .clone();
        self.runner
            .claude_findings(&git_url, key, head, base, trusted)
            .await
    }

    /// The PR `key` by its repository's other names that it's held by for
    /// `.claude`.
    async fn held_before(&self, key: &PrKey) -> Result<Vec<PrKey>> {
        let mut known = self.store().repos_reaching_claude(key.number)?;
        known.retain(|repo| *repo != key.repo);
        if known.is_empty() {
            return Ok(Vec::new());
        }
        let github = self.visibilities.get();
        let github = github.ok_or_else(|| eyre!("there's no asking GitHub"))?;
        known_as(key, known, &**github).await
    }

    pub fn run_settings(&self, profile: &str) -> Result<RunSettings> {
        let settings = self.settings.read().unwrap_or_else(PoisonError::into_inner);
        let agent = settings
            .profiles
            .get(profile)
            .ok_or_else(|| eyre!("profile `{profile}` is no longer configured"))?;
        Ok(RunSettings::new(
            agent.clone(),
            &settings.runner,
            &settings.git_url,
        ))
    }

    /// Has the reference repositories of every profile fetched, in the
    /// background, and drops what no profile names any more. For `serve`'s
    /// start and each reload.
    pub fn prepare_references(&self) {
        let (git_url, repos) = {
            let settings = self.settings.read().unwrap_or_else(PoisonError::into_inner);
            let mut repos: Vec<_> = settings
                .profiles
                .values()
                .flat_map(|profile| profile.reference_repos.iter().cloned())
                .collect();
            repos.sort();
            repos.dedup();
            (settings.git_url.clone(), repos)
        };
        let references = Arc::clone(&self.references);
        tokio::spawn(async move { references.prepare(&git_url, &repos).await });
    }

    /// What run `source`'s session may quote that its profile's reviews may
    /// no longer read, so it mustn't be resumed for drafts; `None` for a run
    /// without a session, or whose profile is gone, which are refused as
    /// themselves. Goes by the config alone: which repositories are public is
    /// looked up as a run starts.
    pub fn lost(&self, source: i64) -> Result<Option<Lost>> {
        let store = self.store();
        let Some(session) = store.session_run(source)? else {
            return Ok(None);
        };
        let Ok(settings) = self.run_settings(&session.run.request.profile) else {
            return Ok(None);
        };
        Ok(settings.profile.lost(store.session_given(source)?.as_ref()))
    }

    /// The GitHub login everything is judged relative to.
    pub fn me(&self) -> &str {
        &self.me
    }

    /// Where runs, mirrors and the dashboard keep their files.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs each queued run as it arrives. Returns when `jobs` closes and
    /// every started run has finished. A run whose task panics is recorded
    /// as crashed, and the others carry on.
    pub async fn work(self: Arc<Self>, jobs: mpsc::UnboundedReceiver<Job>) {
        dispatch(
            jobs,
            Arc::clone(&self.limit),
            Dispatch {
                noticed: |job: &Job| {
                    // A held newer head won't run, so stopping the running
                    // review would spend its work for nothing.
                    if job.automatic && self.holds_run(&job.run) {
                        debug!(run = job.run.id, "held: manual reviews or a `.claude` hold");
                    } else {
                        self.stop_older_review(&job.run);
                    }
                },
                claim: || {
                    if self.stopping.load(Ordering::SeqCst) {
                        return None;
                    }
                    match self
                        .store()
                        .claim_next(|profile, author| self.holds(profile, author))
                    {
                        Ok(run) => run,
                        Err(err) => {
                            warn!("taking the next queued run failed: {err:?}");
                            None
                        }
                    }
                },
                register: |run: &QueuedRun| self.register(run),
                execute: |run, stop, permit| Arc::clone(&self).execute(run, stop, permit),
                claim_started: |job: &Job| self.claim_started(job),
                crashed: |run, panic| self.crashed(run, panic),
            },
        )
        .await;
    }

    /// Registers a claimed run before it is spawned, so a cancel always
    /// finds it. `None` if its PR already has this run registered, which a
    /// hand start sent twice does; the claim is undone, since the run is
    /// `running` in the store by now and nothing else would record it.
    fn register(&self, run: &QueuedRun) -> Option<Arc<Stopper>> {
        let stop = self.start(run);
        if stop.is_none() {
            debug!(run = run.id, "already started; putting it back");
            if let Err(err) = self.store().requeue_run(run.id) {
                warn!(run = run.id, "putting the run back failed: {err:?}");
            }
        }
        stop
    }

    /// Claims a job that skips the queue. `false` if it was superseded or
    /// cancelled while it waited for a permit, or if, being automatic, it's
    /// held by now (see [`Self::holds_run`]), so it never starts.
    fn claim_started(&self, job: &Job) -> bool {
        if job.automatic && self.holds_run(&job.run) {
            debug!(
                run = job.run.id,
                "held: manual reviews were turned on, or its PR touched `.claude`, before it \
                 started"
            );
            return false;
        }
        let claimed = {
            let store = self.store();
            // Its base may have changed since it was sent here, so that it waits
            // to be checked again. A regeneration keeps its own.
            let may = if job.run.revision.is_some() || job.automatic {
                Ok(true)
            } else {
                store.may_start(&job.run)
            };
            may.and_then(|may| Ok(may && store.claim_run(job.run.id)?))
        };
        match claimed {
            Ok(true) => true,
            Ok(false) => {
                debug!(
                    run = job.run.id,
                    "superseded, or to be checked again, before it started"
                );
                false
            }
            Err(err) => {
                warn!(run = job.run.id, "claiming the run failed: {err:?}");
                false
            }
        }
    }

    /// Whether an automatic `run` is held: by manual reviews, or by a
    /// `.claude` hold.
    fn holds_run(&self, run: &QueuedRun) -> bool {
        if self.holds(&run.request.profile, &run.request.author) {
            return true;
        }
        match self.store().claude_holds_run(
            &run.request.key,
            &run.request.base_sha,
            &run.request.head_sha,
        ) {
            Ok(why) => why.is_some(),
            Err(err) => {
                warn!(
                    url = %run.request.key.url(),
                    "checking for a `.claude` hold failed, so holding the run: {err:?}"
                );
                true
            }
        }
    }

    /// Whether manual reviews hold automatic runs of PRs by `author`
    /// matched to `profile`, as the config last loaded with the teams'
    /// members as last fetched.
    fn holds(&self, profile: &str, author: &str) -> bool {
        self.settings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .manual_reviews
            .holds(profile, author)
    }

    /// Takes the teams' members as fetched now. Called before `serve`
    /// publishes them, so the worker never holds a run `hold()` released.
    pub fn set_members(&self, members: Arc<TeamMembers>) {
        let mut settings = self
            .settings
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        settings.manual_reviews = settings.manual_reviews.clone().with_members(members);
    }

    /// Stops the running review of `run`'s PR, if it's of another head.
    fn stop_older_review(&self, run: &QueuedRun) {
        let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(older) = active.get(&(run.request.key.clone(), false))
            && older.head_sha != run.request.head_sha
        {
            older.stop.stop(Stop::NewerHead);
        }
    }

    /// Stops run `id` because you asked: its agent is killed and its
    /// worktree removed. `false` if it isn't running here, so the caller
    /// can say so rather than claim it stopped. The dispatcher registers a
    /// run before it spawns, so a claimed run is always findable here.
    pub fn cancel(&self, id: i64) -> bool {
        let active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(run) = active.values().find(|a| a.run_id == id) else {
            return false;
        };
        run.stop.stop(Stop::Cancelled);
        true
    }

    /// Registers `run` as its PR's running review, returning the signal
    /// that stops it. `None` if this run is already registered: a review
    /// started by hand twice before the worker claimed it arrives twice.
    fn start(&self, run: &QueuedRun) -> Option<Arc<Stopper>> {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if active
            .get(&active_key(run))
            .is_some_and(|a| a.run_id == run.id)
        {
            return None;
        }
        let stop = Arc::new(Stopper::default());
        active.insert(
            active_key(run),
            Active {
                run_id: run.id,
                head_sha: run.request.head_sha.clone(),
                stop: Arc::clone(&stop),
            },
        );
        Some(stop)
    }

    fn finish(&self, run: &QueuedRun) {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        let key = active_key(run);
        if active.get(&key).is_some_and(|a| a.run_id == run.id) {
            active.remove(&key);
        }
    }

    /// Runs `run`, which the dispatcher has already claimed and registered,
    /// holding `_permit` for as long as it takes.
    async fn execute(
        self: Arc<Self>,
        run: QueuedRun,
        stop: Arc<Stopper>,
        _permit: OwnedSemaphorePermit,
    ) {
        // `cancel_all` may have run between the claim and here.
        if self.stopping.load(Ordering::SeqCst) {
            stop.stop(Stop::Shutdown);
        }
        // A hand start waits for a slot in memory, so its PR's effort may
        // have changed since it was queued.
        let effort = self.store().run_effort(run.id).unwrap_or_else(|err| {
            warn!(url = %run.request.key.url(), "reading the run's effort failed: {err:?}");
            run.effort
        });
        self.downloads.begin_run(run.id);
        let outcome = self
            .review(
                &QueuedRun {
                    effort,
                    ..run.clone()
                },
                &stop,
            )
            .await;
        let stored = match (outcome, stop.reason()) {
            (Ok(None), Some(why @ (Stop::Recheck | Stop::ProfileMoved))) => {
                self.keep_downloads(&run);
                self.send_back(&run, &stop, why)
            }
            (outcome, _) => {
                self.finish(&run);
                self.keep_downloads(&run);
                self.record(&run, &stop, outcome)
            }
        };
        if let Err(err) = stored {
            warn!(url = %run.request.key.url(), "recording the run failed: {err:?}");
        }
        self.log_counts();
    }

    /// Keeps what `run`, which is over, waited for from GitHub.
    fn keep_downloads(&self, run: &QueuedRun) {
        self.downloads.end_run(run.id);
        let Some(waited) = self.downloads.lines(run.id) else {
            return;
        };
        let kept: Vec<_> = waited.lines.iter().map(Line::kept).collect();
        if let Err(err) = self.store().record_downloads(run.id, &kept) {
            warn!(url = %run.request.key.url(), "{err:?}");
        }
    }

    /// Stores how `run` ended, as `outcome` says, and logs it.
    fn record(
        &self,
        run: &QueuedRun,
        stop: &Stopper,
        outcome: Result<Option<Reviewed>>,
    ) -> Result<()> {
        match outcome {
            Ok(None) => match stop.reason() {
                Some(Stop::Cancelled) => {
                    info!("cancelled: you stopped it");
                    self.store().cancel_running_run(run.id)
                }
                // Started by hand, so not started again unasked.
                Some(Stop::Shutdown) if run.revision.is_some() => {
                    info!("regeneration cancelled by shutdown");
                    self.store()
                        .fail_run(run.id, "cancelled when serve stopped; regenerate again")
                }
                Some(Stop::Shutdown) => {
                    info!("cancelled by shutdown; queued again for the next start");
                    self.store().requeue_run(run.id)
                }
                Some(Stop::NewerHead) | None => {
                    info!("stopped: a newer head of the PR was queued");
                    self.store().supersede_run(run.id)
                }
                Some(Stop::HeadMoved) => self.store().supersede_run(run.id),
                Some(why @ (Stop::ProfileMoved | Stop::Recheck)) => self.send_back(run, stop, why),
            },
            Ok(Some(Reviewed::Review {
                result,
                basis,
                check,
            })) => {
                let stored = match (&run.revision, &basis) {
                    (Some(revision), Some(basis)) => self
                        .store()
                        .finish_revision(run.id, &result, revision, basis),
                    _ => self.store().finish_review(run.id, &result),
                };
                if stored.is_ok() {
                    log_result(&result);
                }
                stored.and_then(|()| self.record_check(run, check.as_ref()))
            }
            Ok(Some(Reviewed::Resumed {
                result,
                basis,
                resume,
                moved,
                check,
            })) => {
                let stored = self
                    .store()
                    .finish_resumed(run.id, &result, &resume, &basis, &moved);
                if stored.is_ok() {
                    log_result(&result);
                }
                stored.and_then(|()| self.record_check(run, check.as_ref()))
            }
            Ok(Some(Reviewed::NoUpdate {
                result,
                carried,
                dismissed,
            })) => self
                .store()
                .finish_no_update(run.id, &result, &carried, &dismissed)
                .inspect(|()| log_no_update(&result)),
            Ok(Some(Reviewed::NotResumed { why })) => {
                warn!(url = %run.request.key.url(), "regeneration failed: {why}");
                self.store().fail_run(
                    run.id,
                    &format!("couldn't resume the review's session: {why}; start a fresh review"),
                )
            }
            Ok(Some(Reviewed::Draft {
                revised,
                session_id,
                transcript_path,
            })) => match &run.revision {
                Some(revision) => {
                    let stored = self.store().finish_draft_revision(
                        run.id,
                        revision,
                        &revised,
                        session_id.as_deref(),
                        &transcript_path,
                    );
                    if stored.is_ok() {
                        log_draft_revision(revision, &revised);
                    }
                    stored
                }
                None => Err(eyre!("run {} revised a draft it wasn't given", run.id)),
            },
            Err(err) => {
                warn!(url = %run.request.key.url(), "review failed: {err:?}");
                self.store().fail_run(run.id, &format!("{err:#}"))
            }
        }
    }

    /// Has `run`'s PR reviewed later, for `why` it hasn't begun, unless you
    /// cancelled it meanwhile. You can for as long as it's registered, and
    /// `serve::cancel_run` holds the store from looking up its status until it has
    /// stopped it, as this does until it's no longer registered. So a cancel is
    /// either seen here or finds what this made of the run.
    fn send_back(&self, run: &QueuedRun, stop: &Stopper, why: Stop) -> Result<()> {
        let replace = {
            let mut store = self.store();
            let replace = if stop.reason() == Some(Stop::Cancelled) {
                info!("cancelled: you stopped it");
                store.cancel_running_run(run.id).map(|()| None)
            } else if why == Stop::Recheck {
                back_to_check(&mut store, run)
            } else {
                // First: the new review is of the same head, so it reuses this run.
                store
                    .supersede_run(run.id)
                    .map(|()| Some(Replace::Automatic(run.request.key.clone())))
            };
            // Not after: it could be claimed again by then.
            self.finish(run);
            replace?
        };
        if let (Some(gate), Some(replace)) = (self.gate.get(), replace) {
            // Only fails once `serve` is stopping.
            let _ = gate.replace.send(replace);
        }
        Ok(())
    }

    /// Records `run`'s procedure check, warning when it missed.
    fn record_check(&self, run: &QueuedRun, check: Option<&ProcedureCheck>) -> Result<()> {
        let Some(check) = check else {
            return Ok(());
        };
        if !check.misses.is_empty() {
            warn!(
                url = %run.request.key.url(),
                misses = ?check.misses,
                attempts = check.attempts,
                "review failed its procedure check"
            );
        }
        self.store().record_procedure_check(run.id, check)
    }

    /// Cleans up after a run whose task panicked, as a failed run would
    /// have been.
    async fn crashed(&self, run: QueuedRun, panic: String) {
        let url = run.request.key.url();
        error!(url = %url, "review crashed: {panic}");
        self.finish(&run);
        self.keep_downloads(&run);
        let resumed = self
            .resuming
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&run.id);
        for run in resumed.iter().chain([&run]) {
            // The task had it until now. Whoever takes it since lets go once
            // they find what it left there.
            match Place::within(&self.data_dir, run.worktree_run(), PLACE_LIMIT).await {
                Ok(Some(_place)) => self.runner.discard_worktree(run).await,
                Ok(None) => warn!(
                    url = %url,
                    "{} may be left behind: something else has it. `sanic-review chat --cleanup` \
                     removes it",
                    self.runner.worktree_path(run).display()
                ),
                Err(err) => warn!(url = %url, "cleaning up after the review failed: {err:?}"),
            }
        }
        if let Some(access) = self.access.get() {
            access.end(run.id).await;
        }
        let stored = self.store().crash_run(run.id, &panic);
        if let Err(err) = stored {
            warn!(url = %url, "recording the run failed: {err:?}");
        }
        self.log_counts();
    }

    /// Queued, held and running runs. Not pending drafts: they're counted
    /// as the lists show them, which takes the recency window and who you
    /// are.
    fn log_counts(&self) {
        let counts = self
            .store()
            .run_counts(|profile, author| self.holds(profile, author));
        match counts {
            Ok(counts) => info!(
                queued = counts.queued,
                held = counts.held,
                running = counts.running,
                "runs"
            ),
            Err(err) => warn!("counting runs failed: {err:?}"),
        }
    }

    /// `None` if `stop` fired. A push review resumes the session
    /// of the PR's current run, if it has one and it can, and otherwise
    /// reviews the whole PR afresh.
    async fn review(&self, run: &QueuedRun, stop: &Stopper) -> Result<Option<Reviewed>> {
        let Some(ctx) = self.gated_context(run, stop).await? else {
            return Ok(None);
        };
        let Some(run) = &self.under_current_profile(run, stop)? else {
            return Ok(None);
        };
        if self.sent_back(run, stop)? {
            return Ok(None);
        }
        let req = &run.request;
        let mut settings = self.run_settings(&req.profile)?;
        let reach = settings.profile.reach.clone();
        let resumes = self.session_to_resume(run)?;
        let heard = tokio::select! {
            heard = self.narrow(run, resumes, &mut settings.profile) => heard?,
            () = stop.stopped() => return Ok(None),
        };
        if heard == Heard::Nothing {
            self.keep_session(run, &settings.profile)?;
        }
        if let Some(revision) = &run.revision {
            // Checked as it was queued too, but the config may have changed,
            // and which repositories are public is only looked up now.
            let given = self.store().session_given(revision.revises)?;
            if let Some(lost) = settings.profile.lost(given.as_ref()) {
                return Err(eyre!("{}", Refusal::Lost(lost)));
            }
            if let Some(draft) = revision.draft {
                info!(
                    head = %req.head_sha,
                    source_run = revision.source_run,
                    draft,
                    "revising a draft with your note"
                );
            } else {
                info!(
                    head = %req.head_sha,
                    source_run = revision.source_run,
                    "regenerating with your instruction"
                );
            }
        } else {
            info!(head = %req.head_sha, trigger = req.trigger.as_str(), "reviewing");
            // The brief shows it your pending review's comments.
            let shown = ctx.in_progress.as_ref().map_or(0, |r| r.comments.len());
            self.store().record_in_progress_shown(run.id, shown)?;
        }
        settings.references = tokio::select! {
            references = self.references_for(run, &settings, heard) => references?,
            () = stop.stopped() => return Ok(None),
        };
        self.give(run, &reach, &mut settings).await?;
        let reviewed = self.review_as(run, &ctx, settings, stop).await;
        if let Some(access) = self.access.get() {
            access.end(run.id).await;
        }
        reviewed
    }

    /// Records what `run`'s agent starts with, in place of what's on record of
    /// one before it, and lets it ask for more.
    async fn give(&self, run: &QueuedRun, reach: &Reach, settings: &mut RunSettings) -> Result<()> {
        let given: Vec<_> = settings
            .references
            .iter()
            .map(|r| r.reference.clone())
            .collect();
        let read_paths = settings.profile.settle_read_paths();
        let narrowed = settings.profile.reach.is_narrowed(&run.request.key.repo);
        {
            let mut store = self.store();
            store.record_given(run.id, &given, &read_paths)?;
            store.record_reach(run.id, narrowed, &settings.profile.withheld)?;
            let data_tools = &settings.profile.data_tools;
            let data_tools: Vec<_> = data_tools.iter().map(|tool| tool.name.clone()).collect();
            store.add_given_data_tools(run.id, &data_tools)?;
        }
        self.let_ask(run, reach.clone(), settings).await;
        Ok(())
    }

    /// Gives `run`'s agent back what the session of the run `from`, which it
    /// goes on in, had checked out: for a regeneration, the commits it had,
    /// and for a push review the latest. `Some` if it may no longer have
    /// some of that, so it can't go on in that session.
    async fn give_back(
        &self,
        run: &QueuedRun,
        from: i64,
        settings: &mut RunSettings,
    ) -> Result<Option<Lost>> {
        let had = self.store().session_checkouts(from)?;
        if had.is_empty() {
            return Ok(None);
        }
        let latest = run.revision.is_none();
        let can_ask = settings.tools.as_ref().is_some_and(|t| t.repositories);
        let access = self.access.get().filter(|_| can_ask);
        let Some(access) = access else {
            let own = &settings.profile.reference_repos;
            settings.given_back = none_given_back(&self.runner.extras(), &had, own, NO_TOOLS);
            return Ok(None);
        };
        let mut patience = Patience::new(self.asking);
        loop {
            let err = match access.give_back(run.id, &had, latest).await {
                Ok(given) => {
                    settings.given_back = given;
                    return Ok(None);
                }
                Err(NotBack::Lost(lost)) => return Ok(Some(lost)),
                Err(NotBack::Unanswered(err)) => err,
            };
            if !self.wait_for_github(run, &mut patience, &err).await {
                // As in [`Worker::keep_session`]: one more try may keep it.
                return Err(eyre!(
                    "GitHub couldn't be asked whether the session may still have the \
                     repositories it checked out; {} once it can",
                    again(run)
                ));
            }
        }
    }

    /// Waits before GitHub is asked again about `run`'s repositories, which
    /// failed for `err`, with the run's strip saying so meanwhile. `false`,
    /// there and then, if that's no use or there's no patience left for it.
    async fn wait_for_github(
        &self,
        run: &QueuedRun,
        patience: &mut Patience,
        err: &ApiError,
    ) -> bool {
        let now = tokio::time::Instant::now();
        let until = *patience.until.get_or_insert(now + patience.asking.limit);
        let wait = match err {
            ApiError::RateLimited { retry_after } => patience.pause.max(*retry_after),
            ApiError::Unauthorized | ApiError::Other(_) => patience.pause,
        };
        if matches!(err, ApiError::Unauthorized) || now + wait > until {
            return false;
        }
        warn!(
            url = %run.request.key.url(),
            "the review waits, since looking its repositories up on GitHub failed; asking again \
             in {}s: {err}",
            wait.as_secs()
        );
        if patience.waiting.is_none() {
            let gate = self.gate.get();
            patience.waiting = gate.map(|gate| gate.waiting(run.id, RunWait::Visibility));
        }
        tokio::time::sleep(wait).await;
        patience.pause = (patience.pause * 2).min(patience.asking.longest);
        true
    }

    /// Lets `run`'s agent ask for more in its profile's `reach`, as it was
    /// before it was narrowed, if its profile does, and call its data tools.
    /// Failing isn't worth the review.
    async fn let_ask(&self, run: &QueuedRun, reach: Reach, settings: &mut RunSettings) {
        if !settings.profile.agent_github && settings.profile.data_tools.is_empty() {
            return;
        }
        let unoffered = "serve couldn't offer them; its log says why";
        let Some(access) = self.access.get() else {
            self.no_tools(run, unoffered);
            return;
        };
        let url = run.request.key.url();
        let terms = Terms::of(run, reach, settings);
        match access.grant(run.id, terms, &settings.references).await {
            Ok(tools) => settings.tools = Some(tools),
            Err(err) => {
                warn!(%url, "the agent has none of sanic-review's own tools: {err:?}");
                self.no_tools(run, unoffered);
            }
        }
    }

    /// Records for the PR page `why` `run`'s agent has no tools to ask with.
    fn no_tools(&self, run: &QueuedRun, why: &str) {
        if let Err(err) = self.store().record_tools_error(run.id, why) {
            warn!(url = %run.request.key.url(), "{err:?}");
        }
    }

    /// Runs `run`'s agent with `settings`: in the session of the PR's last
    /// review if it can, and otherwise afresh.
    async fn review_as(
        &self,
        run: &QueuedRun,
        ctx: &PrContext,
        mut settings: RunSettings,
        stop: &Stopper,
    ) -> Result<Option<Reviewed>> {
        let mut place = None;
        if let Some(revision) = &run.revision {
            // Before anything slow: a chat takes the same path.
            place = self.place(run, stop).await?;
            if place.is_none() {
                return Ok(None);
            }
            let lost = tokio::select! {
                lost = self.give_back(run, revision.revises, &mut settings) => lost?,
                () = stop.stopped() => return Ok(None),
            };
            if let Some(lost) = lost {
                return Err(eyre!("{}", Refusal::Lost(lost)));
            }
        }
        let resumable = self.resumable(run, &settings, stop).await?;
        if stop.reason().is_some() {
            return Ok(None);
        }
        if let Some((resumed, theirs)) = resumable {
            match self
                .review_resumed(run, &resumed, ctx, &mut settings, stop)
                .await?
            {
                Some(Reviewed::NotResumed { why }) => {
                    info!("not resumed, reviewing afresh: {why}");
                }
                reviewed => return Ok(reviewed),
            }
            drop(theirs);
            // What it was given back is that session's, not a new one's. What it
            // starts with is settled anew: a repository may have been made
            // private since, which can be why the session can't go on.
            if let Some(access) = self.access.get() {
                access.end(run.id).await;
            }
            settings = self.run_settings(&run.request.profile)?;
            let reach = settings.profile.reach.clone();
            let settled = async {
                // What that session read is no concern of a new one.
                let heard = self.narrow(run, None, &mut settings.profile).await?;
                self.references_for(run, &settings, heard).await
            };
            settings.references = tokio::select! {
                references = settled => references?,
                () = stop.stopped() => return Ok(None),
            };
            self.give(run, &reach, &mut settings).await?;
        }
        if place.is_none() {
            place = self.place(run, stop).await?;
        }
        let Some(_place) = place else {
            return Ok(None);
        };
        self.run_agent(run, ctx, &settings, stop).await
    }

    /// Runs `run`'s agent, and records it if that went without the tools it
    /// was offered. Another attempt's [`Worker::give`] clears that.
    async fn run_agent(
        &self,
        run: &QueuedRun,
        ctx: &PrContext,
        settings: &RunSettings,
        stop: &Stopper,
    ) -> Result<Option<Reviewed>> {
        let reviewed = {
            // Fetching took a while, and what it was let go for may have changed.
            let may_begin = || Ok(!self.sent_back(run, stop)?);
            let runner = &self.runner;
            runner
                .review(run, ctx, settings, may_begin, stop.stopped())
                .await
        };
        if let Some(status) = settings.tools.as_ref().and_then(|t| t.failed.get()) {
            self.no_tools(
                run,
                &format!("Claude Code didn't connect to them ({status})"),
            );
        }
        reviewed
    }

    /// Runs `run`'s agent as `resumed`, in the session it resumes.
    async fn review_resumed(
        &self,
        run: &QueuedRun,
        resumed: &QueuedRun,
        ctx: &PrContext,
        settings: &mut RunSettings,
        stop: &Stopper,
    ) -> Result<Option<Reviewed>> {
        let from = resumed.resume.as_ref().map(|r| r.run);
        if let Some(from) = from {
            let was = self.store().run_references(from)?;
            settings.moved = Moved::between(&was, &settings.references);
            let lost = tokio::select! {
                lost = self.give_back(run, from, settings) => lost?,
                () = stop.stopped() => return Ok(None),
            };
            if let Some(lost) = lost {
                let why = format!("the last review's session can't be: {lost}");
                return Ok(Some(Reviewed::NotResumed { why }));
            }
        }
        info!(
            resumed_from = from,
            "resuming the session of the last review"
        );
        self.resuming
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(run.id, resumed.clone());
        let reviewed = self.run_agent(resumed, ctx, settings, stop).await;
        self.resuming
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&run.id);
        reviewed
    }

    /// The run whose session `run` would continue: the one it revises, or
    /// for a push review the PR's current one.
    fn session_to_resume(&self, run: &QueuedRun) -> Result<Option<i64>> {
        if let Some(revision) = &run.revision {
            return Ok(Some(revision.revises));
        }
        if !matches!(run.request.trigger, ReviewTrigger::Push { .. }) {
            return Ok(None);
        }
        let session = self.store().current_session_run(&run.request.key)?;
        // The rest of what [`Worker::resumable`] refuses costs it nothing to
        // ask about.
        let session = session.filter(|session| {
            let (was, now) = (&session.run.request, &run.request);
            was.profile == now.profile && was.head_sha != now.head_sha
        });
        Ok(session.map(|s| s.run.id))
    }

    /// Fails if `run` couldn't resume its session only because `profile` was
    /// narrowed without an answer. Failing keeps the session: the next
    /// review resumes it, and one afresh would leave its drafts behind.
    fn keep_session(&self, run: &QueuedRun, profile: &AgentProfile) -> Result<()> {
        let Some(session) = self.session_to_resume(run)? else {
            return Ok(());
        };
        let given = self.store().session_given(session)?;
        if profile.lost(given.as_ref()).is_none() || self.lost(session)?.is_some() {
            return Ok(());
        }
        Err(eyre!(
            "GitHub couldn't be asked which repositories are public, and the session read some \
             that may not be; {} once it can",
            again(run)
        ))
    }

    /// Narrows `profile`, `run`'s, to what an agent for its PR may be given;
    /// see [`narrow`]. Goes by the repositories the profile gives it and
    /// those that the session it `resumes`, if it may, was given. A lookup that fails is
    /// made again, for as long as [`Asking`] says, holding the run's slot as
    /// the gate does, with its strip saying what it waits for, unless nothing
    /// it's given goes by the answer.
    async fn narrow(
        &self,
        run: &QueuedRun,
        resumes: Option<i64>,
        profile: &mut AgentProfile,
    ) -> Result<Heard> {
        let key = &run.request.key;
        let mut others = profile.reference_repos.clone();
        if let Some(session) = resumes {
            let given = self.store().session_given(session)?;
            others.extend(given.into_iter().flat_map(|given| given.repos));
        }
        let github = self.visibilities.get().map(AsRef::as_ref);
        let mut patience = Patience::new(self.asking);
        let (narrowed, looked, heard) = loop {
            let mut narrowed = profile.clone();
            let came_to = narrow(&mut narrowed, key, &others, github).await;
            let heard = if came_to.answered() {
                Heard::Answer
            } else {
                Heard::NotAsked
            };
            let Narrowed {
                looked,
                failed,
                at_stake,
            } = came_to;
            let Some(err) = failed else {
                break (narrowed, looked, heard);
            };
            let futile = !at_stake || github.is_none();
            if futile || !self.wait_for_github(run, &mut patience, &err).await {
                warn!(
                    url = %key.url(),
                    "looking up which repositories are public failed, so any but the PR's own may \
                     be private and are left out: {err}"
                );
                break (narrowed, looked, Heard::Nothing);
            }
        };
        *profile = narrowed;
        self.store().record_visibilities(&looked)?;
        if !profile.withheld.is_empty() {
            let names: Vec<_> = profile.withheld.iter().map(ToString::to_string).collect();
            info!(
                repositories = names.join(", "),
                "leaving out repositories that are private, or may be, since anyone may read \
                 this PR's review"
            );
        }
        Ok(heard)
    }

    /// The reference repositories `run` gets: for a regeneration, those of
    /// the run it revises, at the commits its session read them at, and
    /// otherwise its profile's, as they are now. They're waited for as long as
    /// for an agent that can't ask unless GitHub was just `heard` to answer, as
    /// it would have to for one that does.
    async fn references_for(
        &self,
        run: &QueuedRun,
        settings: &RunSettings,
        heard: Heard,
    ) -> Result<Vec<ReferenceDir>> {
        let git_url = &settings.git_url;
        let gate = self.gate.get();
        let _waiting = gate.map(|gate| gate.waiting(run.id, RunWait::Repositories));
        if let Some(revision) = &run.revision {
            let mut recorded = self.store().run_references(revision.revises)?;
            // Its session never had these: none was available.
            recorded.retain(|r| settings.profile.reach.covers(&r.repo));
            return Ok(self.references.again(run.id, git_url, recorded).await);
        }
        let repos = &settings.profile.reference_repos;
        // As `let_ask` will have it, if nothing goes wrong there.
        let can_look = self.access.get().is_some_and(|access| access.can_look());
        let can_ask = settings.profile.agent_github && can_look && heard == Heard::Answer;
        let references = &self.references;
        Ok(references.latest(run.id, git_url, repos, can_ask).await)
    }

    /// `run` under its PR's profile as last recorded, which may not be the
    /// one it was queued under: its directories and the session it resumes
    /// are its profile's. A review you started goes on under the PR's; an
    /// automatic one stops, `None`, for intake to queue again under the new
    /// profile's skips and holds. A regeneration can't change profile, since
    /// it resumes a session of its own, so it fails.
    fn under_current_profile(&self, run: &QueuedRun, stop: &Stopper) -> Result<Option<QueuedRun>> {
        let store = self.store();
        let key = &run.request.key;
        let was = &run.request.profile;
        let now = match store.review_request(key)? {
            Some(request) if request.profile != *was => request.profile,
            _ => return Ok(Some(run.clone())),
        };
        if run.revision.is_some() {
            return Err(eyre!(
                "{}",
                Refusal::ProfileMoved {
                    run_profile: was.clone(),
                    pr_profile: now,
                }
            ));
        }
        if !store.run_by_hand(run.id)? {
            info!(
                "the PR moved from profile `{was}` to `{now}` while its review waited; queueing \
                 it again under `{now}`"
            );
            stop.stop(Stop::ProfileMoved);
            return Ok(None);
        }
        info!(
            "the PR moved from profile `{was}` to `{now}` while the review you started waited; \
             reviewing it under `{now}`"
        );
        store.set_run_profile(run.id, &now)?;
        let mut run = run.clone();
        run.request.profile = now;
        Ok(Some(run))
    }

    /// Stops `run`, which hasn't begun, if its PR's base changed since its head
    /// was checked, or whether you trust that did: it's queued again where it
    /// was, to be checked. A regeneration goes on at the base it revises, and
    /// fails if there's something to warn you of that its card didn't.
    fn sent_back(&self, run: &QueuedRun, stop: &Stopper) -> Result<bool> {
        let store = self.store();
        if run.revision.is_some() {
            return if store.may_revise(run)? {
                Ok(false)
            } else {
                Err(eyre!("{}", Refusal::Unseen))
            };
        }
        let req = &run.request;
        if base_now(&store, run)? == req.base_sha
            && store.head_check(&req.key, &req.base_sha, &req.head_sha)? != HeadCheck::Pending
            && store.was_shown(run)?
        {
            return Ok(false);
        }
        info!(
            "the PR's base, or what's found of its `.claude`, changed while its review waited; \
             checking it again"
        );
        stop.stop(Stop::Recheck);
        Ok(true)
    }

    /// `run`'s PR as the brief reads it, once the gate lets it through;
    /// `None` if `stop` fired or the gate superseded it, which sets `stop`.
    ///
    /// The gate asks the poller for one summary of the PR and waits for it
    /// (through any rate limit's pause). A PR no longer visible fails the
    /// run. One moved to another head supersedes it, unless it's a
    /// regeneration, which revises drafts of its own head and goes on: one
    /// started or released by hand is replaced by a review of the new head
    /// started as Review all left starts one, and an automatic one by a
    /// review queued as intake queues one, unless the summary raised a
    /// `Push` that the scheduler reviews it for. Then it asks for the
    /// details of the comments not current after the summary, and waits
    /// until each is settled ([`Store::detail_settled`]), reading the
    /// context in the same transaction as the last check. Meanwhile the
    /// run's strip says which it waits for ([`Gate::waits`]).
    async fn gated_context(&self, run: &QueuedRun, stop: &Stopper) -> Result<Option<PrContext>> {
        let key = &run.request.key;
        let missing = || eyre!("{} is not in the database", key.url());
        let Some(gate) = self.gate.get() else {
            return self
                .store()
                .pr_context(key, &self.me)?
                .ok_or_else(missing)
                .map(Some);
        };
        let stopping = || eyre!("serve is stopping");
        let waiting = gate.waiting(run.id, RunWait::Pr);
        let (reply, summarized) = oneshot::channel();
        gate.summaries
            .send((key.clone(), reply))
            .map_err(|_| stopping())?;
        let summarized = tokio::select! {
            summarized = summarized => summarized.map_err(|_| stopping())?,
            () = stop.stopped() => return Ok(None),
        };
        if !summarized.fetched {
            warn!(
                url = %key.url(),
                "refreshing the PR before its review recorded nothing (the fetch failed, or the PR \
                 is outside the recency window or matches no profile); reviewing it as stored"
            );
        }
        let head = if summarized.fetched {
            moved(&self.store(), run, summarized.pushed)?
        } else {
            Head::Kept
        };
        if let Head::Moved(replace) = head {
            // Only a run this supersedes is replaced: one cancelled or shut
            // down first stays as that made it.
            if stop.stop(Stop::HeadMoved)
                && let Some(replace) = replace
            {
                // Only fails once `serve` is stopping.
                let _ = gate.replace.send(replace);
            }
            return Ok(None);
        }
        let (cursor, stale) = {
            let store = self.store();
            let stale: Vec<String> = store
                .stale_bodies(key)?
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            (store.attempt_cursor()?, stale)
        };
        if !stale.is_empty() {
            info!(comments = stale.len(), "waiting for comments");
            waiting.now(RunWait::Comments);
            gate.details.send(key.clone()).map_err(|_| stopping())?;
        }
        let mut written = gate.written.clone();
        loop {
            written.mark_unchanged();
            let settled = self
                .store()
                .settled_context(key, &self.me, &stale, cursor)?;
            if let Some(ctx) = settled {
                self.warn_unfetched(key, &stale)?;
                return ctx.ok_or_else(missing).map(Some);
            }
            tokio::select! {
                changed = written.changed() => changed.map_err(|_| stopping())?,
                () = stop.stopped() => return Ok(None),
            }
        }
    }

    /// Warns if any of `waiting` starts the run without its latest body,
    /// its fetches having failed.
    fn warn_unfetched(&self, key: &PrKey, waiting: &[String]) -> Result<()> {
        if waiting.is_empty() {
            return Ok(());
        }
        let stale = self.store().stale_bodies(key)?;
        let unfetched = stale.iter().filter(|(id, _)| waiting.contains(id)).count();
        if unfetched > 0 {
            warn!(
                url = %key.url(),
                comments = unfetched,
                "starting the review without the latest text of some comments: fetching them failed"
            );
        }
        Ok(())
    }

    /// For a push review, `run` resuming the session of the PR's current
    /// run, and that session's worktree path, which it has from then on:
    /// `None` if there's no such session, it reviewed under another
    /// profile, it was given what `settings`' profile no longer has, or its
    /// path is in use, by another run, one queued to start there, or a chat.
    /// Also if `stop` fired.
    async fn resumable(
        &self,
        run: &QueuedRun,
        settings: &RunSettings,
        stop: &Stopper,
    ) -> Result<Option<(QueuedRun, Place)>> {
        if run.revision.is_some() || !matches!(run.request.trigger, ReviewTrigger::Push { .. }) {
            return Ok(None);
        }
        // The latest review or regeneration that succeeded, whose drafts you've
        // been deciding on, so those are the drafts it's told of and carries.
        let Some(session) = self.store().current_session_run(&run.request.key)? else {
            return Ok(None);
        };
        if session.run.request.head_sha == run.request.head_sha {
            return Ok(None);
        }
        // The session may quote what only its own profile may read.
        let (was, now) = (&session.run.request.profile, &run.request.profile);
        if was != now {
            info!(
                url = %run.request.key.url(),
                "not resumed, reviewing afresh: the last review was under profile `{was}`, and \
                 the PR is now under `{now}`"
            );
            return Ok(None);
        }
        let given = self.store().session_given(session.run.id)?;
        if let Some(lost) = settings.profile.lost(given.as_ref()) {
            info!(
                url = %run.request.key.url(),
                "not resumed, reviewing afresh: the last review's session can't be: {lost}"
            );
            return Ok(None);
        }
        let worktree = session.run.worktree_run();
        // A regeneration queued there would find it in use, or take it
        // over.
        if self.store().worktree_busy(worktree, run.id)? {
            debug!("not resumed: another run is queued for the session's worktree");
            return Ok(None);
        }
        let (drafts, lineage) = self.store().resumable(session.run.id)?;
        let resumed = QueuedRun {
            resume: Some(Resume {
                run: session.run.id,
                session_id: session.session_id,
                head_sha: session.run.request.head_sha.clone(),
                base_sha: session.run.request.base_sha.clone(),
                drafts,
            }),
            worktree: Some(worktree),
            lineage: std::iter::once(session.run.id).chain(lineage).collect(),
            ..run.clone()
        };
        let place = self.session_place(&resumed, stop).await?;
        Ok(place.map(|place| (resumed, place)))
    }

    /// Takes the worktree path of the session `resumed` goes on in, if it's
    /// free. Cleaning up after a chat has it for a moment, so this waits that
    /// long. `None` if `stop` fired, too.
    async fn session_place(&self, resumed: &QueuedRun, stop: &Stopper) -> Result<Option<Place>> {
        let worktree = resumed.worktree_run();
        let place = tokio::select! {
            biased;
            () = stop.stopped() => return Ok(None),
            place = Place::within(&self.data_dir, worktree, PLACE_LIMIT) => place?,
        };
        let place = place.filter(|_| !self.runner.worktree_path(resumed).exists());
        if place.is_some() {
            chats::end_before(&self.data_dir, &self.store(), worktree)?;
        } else {
            debug!("not resumed: the session's worktree is in use");
        }
        Ok(place)
    }

    /// Takes the worktree path `run` checks out at. A regeneration's is its
    /// session's, where a chat can be. `None` if `stop` fired.
    async fn place(&self, run: &QueuedRun, stop: &Stopper) -> Result<Option<Place>> {
        let path = self.runner.worktree_path(run);
        // Long enough for what a chat that crashed left to be cleaned up.
        let place = tokio::select! {
            place = Place::within(&self.data_dir, run.worktree_run(), PLACE_LIMIT) => place?,
            () = stop.stopped() => return Ok(None),
        };
        let place = place
            .filter(|_| run.revision.is_none() || !path.exists())
            .ok_or_else(|| {
                eyre!(
                    "{} is in use, most likely by a chat with the review's agent; end that and \
                     {}",
                    path.display(),
                    again(run)
                )
            })?;
        chats::end_before(&self.data_dir, &self.store(), run.worktree_run())?;
        Ok(Some(place))
    }
}

/// A queued run for [`Worker::work`]. An `automatic` one, queued by the
/// scheduler or left from before, is held after all if manual reviews
/// hold its profile by the time it would start; one started by hand never
/// is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub run: QueuedRun,
    pub automatic: bool,
}

/// What [`dispatch`] calls as jobs arrive, are taken and finish.
struct Dispatch<N, C, R, E, S, CR> {
    /// Every job the scheduler sends, for the newer-head check.
    noticed: N,
    /// The next queued run, already claimed; `None` when there's none.
    claim: C,
    /// Registers a claimed run; `None` if it mustn't start after all.
    register: R,
    execute: E,
    /// Claims a job that skips the queue; `false` if it can't start.
    claim_started: S,
    crashed: CR,
}

/// Runs what `claim` hands back, `limit` at a time, preferring jobs sent
/// on `jobs` since those were asked for by hand. A run whose task panicked
/// goes to `crashed`, in that run's span. Returns once `jobs` closes and
/// the last task ends.
async fn dispatch<N, C, R, E, EF, S, CR, CF>(
    mut jobs: mpsc::UnboundedReceiver<Job>,
    limit: Arc<Semaphore>,
    handlers: Dispatch<N, C, R, E, S, CR>,
) where
    N: Fn(&Job),
    C: FnMut() -> Option<QueuedRun>,
    R: Fn(&QueuedRun) -> Option<Arc<Stopper>>,
    E: Fn(QueuedRun, Arc<Stopper>, OwnedSemaphorePermit) -> EF,
    EF: Future<Output = ()> + Send + 'static,
    S: Fn(&Job) -> bool,
    CR: Fn(QueuedRun, String) -> CF,
    CF: Future<Output = ()>,
{
    let Dispatch {
        noticed,
        mut claim,
        register,
        execute,
        claim_started,
        crashed,
    } = handlers;
    let mut tasks = JoinSet::new();
    let mut started: HashMap<task::Id, QueuedRun> = HashMap::new();
    let finished = async |done: Result<(task::Id, ()), JoinError>,
                          started: &mut HashMap<task::Id, QueuedRun>| {
        let err = match done {
            Ok((id, ())) => {
                started.remove(&id);
                return;
            }
            Err(err) => err,
        };
        let Some(run) = started.remove(&err.id()) else {
            return;
        };
        if err.is_panic() {
            let span = run_span(&run);
            crashed(run, panic_message(err.into_panic()))
                .instrument(span)
                .await;
        }
    };
    let mut jump: VecDeque<Job> = VecDeque::new();
    // Claimed, waiting only for a permit: taken from the store when `jobs`
    // has closed and the queue is being drained.
    let mut ready: VecDeque<QueuedRun> = VecDeque::new();
    // Cleared when there's nothing to take, so the permit arm doesn't spin
    // on an empty queue; set again by a job or a finish.
    let mut work = true;
    let mut open = true;
    loop {
        // Nothing more will arrive: finish what's queued, then stop.
        if !open && jump.is_empty() && ready.is_empty() && tasks.is_empty() {
            match claim() {
                Some(run) => {
                    ready.push_back(run);
                    work = true;
                }
                None => break,
            }
        }
        tokio::select! {
            biased;
            Some(done) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                finished(done, &mut started).await;
                work = true;
            }
            job = jobs.recv(), if open => match job {
                Some(job) => {
                    noticed(&job);
                    // An automatic job is only a nudge: the store holds the
                    // order, and `claim` takes it from there.
                    if !job.automatic {
                        jump.push_back(job);
                    }
                    work = true;
                }
                None => open = false,
            },
            Ok(permit) = Arc::clone(&limit).acquire_owned(), if work => {
                // A hand start that can't run, or one the registration
                // refused, leaves the store's queue still worth a look.
                let mut tried = false;
                let taken = match jump.pop_front() {
                    Some(job) => {
                        tried = true;
                        claim_started(&job).then_some(job.run)
                    }
                    None => ready.pop_front().or_else(&mut claim),
                };
                tried |= taken.is_some();
                if let Some((run, stop)) =
                    taken.and_then(|run| register(&run).map(|stop| (run, stop)))
                {
                    let task =
                        tasks.spawn(execute(run.clone(), stop, permit).instrument(run_span(&run)));
                    started.insert(task.id(), run);
                } else {
                    drop(permit);
                    work = tried;
                }
            }
        }
    }
    while let Some(done) = tasks.join_next_with_id().await {
        finished(done, &mut started).await;
    }
}

fn run_span(run: &QueuedRun) -> Span {
    info_span!("run", id = run.id, url = %run.request.key.url())
}

fn panic_message(panic: Box<dyn Any + Send>) -> String {
    match panic.downcast::<String>() {
        Ok(message) => *message,
        Err(panic) => panic
            .downcast_ref::<&str>()
            .map_or_else(|| "panicked".to_owned(), |s| (*s).to_owned()),
    }
}

fn log_draft_revision(revision: &Revision, revised: &DraftRevision) {
    let draft = revision.draft.unwrap_or_default();
    match revised {
        DraftRevision::Dropped { reason } => {
            let headline = reason.lines().next().unwrap_or_default();
            info!(draft, "draft dropped: {headline}");
        }
        DraftRevision::Summary { .. } | DraftRevision::Comment(_) => {
            info!(draft, "draft revised");
        }
    }
}

fn log_no_update(result: &ReviewResult) {
    let headline = result.summary.lines().next().unwrap_or_default();
    info!("no update since the review it resumed: {headline}");
}

fn log_result(result: &ReviewResult) {
    let unanchored = result.comments.iter().filter(|c| c.unanchored).count();
    let headline = result.summary.lines().next().unwrap_or_default();
    info!(
        verdict = result.verdict.as_str(),
        comments = result.comments.len(),
        unanchored,
        "review drafted: {headline}"
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use color_eyre::eyre::bail;
    use sanic_core::{
        config::{CheckoutResolver, Vcs},
        pr::{PrKey, PrSnapshot},
        repo::{RepoName, Visibility},
        run::{Reference, ReviewRequest, ReviewTrigger},
    };

    use std::fmt::Write as _;

    use super::*;
    use crate::visibility::tests::{Fake, Flaky};
    use sanic_runner::downloads::{Got, What};

    struct NoCheckouts;

    impl CheckoutResolver for NoCheckouts {
        fn resolve(&self, path: &Path, _: Option<&str>) -> Result<(Vcs, RepoName)> {
            bail!("unexpected checkout {}", path.display())
        }
    }

    /// Whether `worker` takes `job`, one that skips the queue.
    pub(crate) fn claimed(worker: &Worker, job: &Job) -> bool {
        worker.claim_started(job)
    }

    /// Whether `run`, which `worker` took, starts its agent once all that it
    /// reads is there. If not, it ends as it would.
    pub(crate) fn begins(worker: &Worker, run: &QueuedRun) -> bool {
        let stop = Stopper::default();
        let ended = match worker.sent_back(run, &stop) {
            Ok(false) => return true,
            Ok(true) => Ok(None),
            Err(err) => Err(err),
        };
        worker.record(run, &stop, ended).unwrap();
        false
    }

    pub(crate) fn config(max_concurrent: usize, profile: &str) -> Config {
        let text = format!(
            "[runner]\nmax_concurrent = {max_concurrent}\n\
             [profile.{profile}]\nrepos = [{{ github = \"org\" }}]\n"
        );
        Config::parse(&text, Path::new("/"), &NoCheckouts).unwrap()
    }

    pub(crate) fn queued(id: i64) -> QueuedRun {
        QueuedRun {
            id,
            request: ReviewRequest {
                key: PrKey {
                    repo: RepoName::new("org", "repo"),
                    number: 7,
                },
                author: "alice".into(),
                profile: "p".into(),
                head_sha: "h1".into(),
                base_sha: "b1".into(),
                trigger: ReviewTrigger::Requested,
            },
            revision: None,
            resume: None,
            worktree: None,
            lineage: vec![],
            effort: None,
        }
    }

    #[tokio::test]
    async fn runs_after_a_panicking_run_still_run() {
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(by_hand(&queued(1))).unwrap();
        // Run 2 is only sent once run 1's crash is handled, and closing the
        // channel then lets `dispatch` return.
        let tx = Mutex::new(Some(tx));
        let ran = Arc::new(Mutex::new(Vec::new()));
        let crashes = Mutex::new(Vec::new());
        dispatch(
            rx,
            Arc::new(Semaphore::new(1)),
            Dispatch {
                noticed: |_: &Job| {},
                claim: || None,
                register: |_: &QueuedRun| Some(Arc::new(Stopper::default())),
                execute: |run: QueuedRun, _stop, permit| {
                    let ran = Arc::clone(&ran);
                    async move {
                        let _permit = permit;
                        assert!(run.id != 1, "boom");
                        ran.lock().unwrap().push(run.id);
                    }
                },
                claim_started: |_: &Job| true,
                crashed: |run: QueuedRun, panic| {
                    crashes.lock().unwrap().push((run.id, panic));
                    if let Some(tx) = tx.lock().unwrap().take() {
                        tx.send(by_hand(&queued(2))).unwrap();
                    }
                    async {}
                },
            },
        )
        .await;
        assert_eq!(*ran.lock().unwrap(), [2]);
        assert_eq!(*crashes.lock().unwrap(), [(1, "boom".to_owned())]);
    }

    /// `run`, started by hand.
    /// Runs `dispatch` over `jobs`, taking `pending` as the store's queue,
    /// and returns the run ids it started in order. `startable` says
    /// whether a hand-started job may be claimed.
    async fn dispatched(jobs: Vec<Job>, pending: Vec<QueuedRun>, startable: bool) -> Vec<i64> {
        let (tx, rx) = mpsc::unbounded_channel();
        for job in jobs {
            tx.send(job).unwrap();
        }
        drop(tx);
        let queue = Mutex::new(VecDeque::from(pending));
        let ran = Arc::new(Mutex::new(Vec::new()));
        dispatch(
            rx,
            Arc::new(Semaphore::new(1)),
            Dispatch {
                noticed: |_: &Job| {},
                claim: || queue.lock().unwrap().pop_front(),
                register: |_: &QueuedRun| Some(Arc::new(Stopper::default())),
                execute: |run: QueuedRun, _stop, permit| {
                    let ran = Arc::clone(&ran);
                    async move {
                        let _permit = permit;
                        ran.lock().unwrap().push(run.id);
                    }
                },
                claim_started: |_: &Job| startable,
                crashed: |_: QueuedRun, _| async {},
            },
        )
        .await;
        let ran = ran.lock().unwrap();
        ran.clone()
    }

    #[tokio::test]
    async fn the_queue_is_taken_in_order() {
        let ran = dispatched(vec![], vec![queued(1), queued(2), queued(3)], true).await;
        assert_eq!(ran, [1, 2, 3]);
    }

    #[tokio::test]
    async fn a_hand_started_run_goes_before_the_queue() {
        let ran = dispatched(vec![by_hand(&queued(9))], vec![queued(1)], true).await;
        assert_eq!(ran, [9, 1]);
    }

    /// A hand start that can't be claimed must not strand the store's
    /// queue: there is a free slot and a run waiting for it.
    #[tokio::test]
    async fn a_skipped_hand_start_still_leaves_the_queue_running() {
        let ran = dispatched(vec![by_hand(&queued(9))], vec![queued(1)], false).await;
        assert_eq!(ran, [1]);
    }

    fn by_hand(run: &QueuedRun) -> Job {
        Job {
            run: run.clone(),
            automatic: false,
        }
    }

    /// A store tracking [`queued`]'s PR, with a review of it queued.
    fn store_with_queued_review() -> (Store, QueuedRun) {
        let mut store = Store::open_in_memory().unwrap();
        let snapshot = PrSnapshot {
            stack: None,
            key: queued(0).request.key,
            title: "t".into(),
            body: String::new(),
            url: String::new(),
            author: "alice".into(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            is_draft: false,
            review_requested: true,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![],
            files: None,
            updated_at: None,
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            in_progress: None,
            last_push: None,
            threads_complete: false,
            listed_author: false,
        };
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        store
            .record_check(
                &snapshot.key,
                &snapshot.base_sha,
                &snapshot.head_sha,
                Ok(&[]),
            )
            .unwrap();
        let run = store.queue_review(&queued(0).request).unwrap().unwrap();
        (store, run)
    }

    #[tokio::test]
    async fn a_crashed_run_is_recorded_as_crashed() {
        let data = tempfile::TempDir::new().unwrap();
        let (store, run) = store_with_queued_review();
        assert!(store.claim_run(run.id).unwrap());
        let store = Arc::new(Mutex::new(store));
        let worker = Worker::new(data.path(), Arc::clone(&store), &config(1, "p"), "me");

        worker.crashed(run.clone(), "boom".into()).await;
        let record = store.lock().unwrap().run(run.id).unwrap().unwrap();
        assert_eq!(record.status, "crashed");
        assert_eq!(record.error.as_deref(), Some("boom"));
    }

    /// A chat that's refused the path holds it for a moment, to see that
    /// something's there.
    #[tokio::test]
    async fn a_crashed_runs_worktree_goes_once_nobody_has_its_place() {
        let data = tempfile::TempDir::new().unwrap();
        let (store, run) = store_with_queued_review();
        assert!(store.claim_run(run.id).unwrap());
        let store = Arc::new(Mutex::new(store));
        let worker = Worker::new(data.path(), store, &config(1, "p"), "me");
        let left = worker.runner.worktree_path(&run);
        std::fs::create_dir_all(&left).unwrap();
        let place = Place::take(data.path(), run.worktree_run()).unwrap();
        let let_go = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(place);
        };
        tokio::join!(worker.crashed(run.clone(), "boom".into()), let_go);
        assert!(!left.exists());
    }

    #[tokio::test]
    async fn automatic_runs_stay_queued_while_manual_reviews_are_on() {
        let data = tempfile::TempDir::new().unwrap();
        let (store, run) = store_with_queued_review();
        let store = Arc::new(Mutex::new(store));
        // Unset in the config, so on.
        let worker = Arc::new(Worker::new(
            data.path(),
            Arc::clone(&store),
            &config(1, "p"),
            "me",
        ));
        let (jobs, jobs_rx) = mpsc::unbounded_channel();
        jobs.send(Job {
            run: run.clone(),
            automatic: true,
        })
        .unwrap();
        drop(jobs);
        worker.work(jobs_rx).await;
        let record = store.lock().unwrap().run(run.id).unwrap().unwrap();
        assert_eq!(record.status, "queued");
    }

    #[tokio::test]
    async fn a_profiles_own_manual_reviews_hold_its_runs_with_the_runners_off() {
        let data = tempfile::TempDir::new().unwrap();
        let (store, run) = store_with_queued_review();
        let store = Arc::new(Mutex::new(store));
        let text = format!(
            "[runner]\nmanual_reviews = false\n\
             [profile.{}]\nmanual_reviews = true\nrepos = [{{ github = \"org\" }}]\n",
            run.request.profile
        );
        let config = Config::parse(&text, Path::new("/"), &NoCheckouts).unwrap();
        let worker = Arc::new(Worker::new(data.path(), Arc::clone(&store), &config, "me"));
        let (jobs, jobs_rx) = mpsc::unbounded_channel();
        jobs.send(Job {
            run: run.clone(),
            automatic: true,
        })
        .unwrap();
        drop(jobs);
        worker.work(jobs_rx).await;
        let record = store.lock().unwrap().run(run.id).unwrap().unwrap();
        assert_eq!(record.status, "queued");
    }

    #[tokio::test]
    async fn reloads_apply_to_later_runs() {
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let worker = Worker::new(Path::new("/data"), store, &config(2, "old"), "me");
        assert!(worker.run_settings("old").is_ok());

        worker.configure(&config(3, "new"));
        assert_eq!(worker.limit.available_permits(), 3);
        assert!(worker.run_settings("old").is_err());
        assert!(worker.run_settings("new").is_ok());

        worker.configure(&config(1, "new"));
        tokio::task::yield_now().await;
        assert_eq!(worker.limit.available_permits(), 1);

        let with_refs = Config::parse(
            "[runner]\nread_paths = [\"/refs\"]\n[profile.new]\nrepos = [{ github = \"org\" }]\n",
            Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();
        worker.configure(&with_refs);
        assert_eq!(
            worker.run_settings("new").unwrap().profile.read_paths,
            [PathBuf::from("/refs")]
        );
    }

    #[tokio::test]
    async fn a_reload_supersedes_queued_reviews_of_skipped_authors() {
        let (store, run) = store_with_queued_review();
        let store = Arc::new(Mutex::new(store));
        let worker = Worker::new(
            Path::new("/data"),
            Arc::clone(&store),
            &config(1, "p"),
            "me",
        );
        let record = |store: &Mutex<Store>| store.lock().unwrap().run(run.id).unwrap().unwrap();

        let text = "[review_requests]\nauthors = [\"*\", \"!Alice\"]\n\
                    [profile.p]\nrepos = [{ github = \"org\" }]\n";
        let skipping = Config::parse(text, Path::new("/"), &NoCheckouts)
            .unwrap()
            .skip_rules();
        let listing = config(1, "p").skip_rules();
        worker.supersede_newly_unlisted(&listing, &listing);
        assert_eq!(record(&store).status, "queued");
        // Already unlisted, as a review started by hand from its page is.
        worker.supersede_newly_unlisted(&skipping, &skipping);
        assert_eq!(record(&store).status, "queued");
        worker.supersede_newly_unlisted(&listing, &skipping);
        assert_eq!(record(&store).status, "superseded");
        assert!(store.lock().unwrap().queued_reviews().unwrap().is_empty());
    }

    /// Runs git isolated from the user's config, returning trimmed stdout.
    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "core.excludesFile")
            .env("GIT_CONFIG_VALUE_0", "/dev/null")
            .env("GIT_CONFIG_KEY_1", "core.attributesFile")
            .env("GIT_CONFIG_VALUE_1", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// `<root>/org/repo.git` whose PR 7 was pushed twice: returns
    /// `(base, first head, second head)`.
    fn pushed_twice(root: &Path) -> (String, String, String) {
        let github_repo = root.join("org/repo.git");
        std::fs::create_dir_all(&github_repo).unwrap();
        git(&github_repo, &["init", "-q", "--bare"]);
        let work = root.join("work");
        std::fs::create_dir(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        let mut heads = Vec::new();
        for contents in ["one\n", "two\n", "three\n"] {
            std::fs::write(work.join("lib.rs"), contents).unwrap();
            git(&work, &["add", "."]);
            git(&work, &["commit", "-q", "-m", contents.trim()]);
            heads.push(git(&work, &["rev-parse", "HEAD"]));
        }
        let target = github_repo.to_string_lossy();
        git(&work, &["push", "-q", &target, "HEAD:refs/pull/7/head"]);
        let [base, first, second] = heads.try_into().unwrap();
        (base, first, second)
    }

    /// `org/repo`, whose PR 7 is to be merged into `lower`, by its last push.
    struct Stacked {
        root: tempfile::TempDir,
        snapshot: PrSnapshot,
        /// The profile's `trusted_bases`.
        trusted: Vec<&'static str>,
        github: Arc<crate::mcp::calls::GitHub>,
        checks: std::cell::Cell<u32>,
    }

    impl Stacked {
        /// The default branch has some of `.claude`, `lower` more on top of
        /// that, and the PR has `file` on top of that.
        fn new(file: &str) -> Self {
            let root = tempfile::TempDir::new().unwrap();
            let (remote, work) = (
                root.path().join("github/org/repo.git"),
                root.path().join("w"),
            );
            for dir in [&remote, &work] {
                std::fs::create_dir_all(dir).unwrap();
            }
            git(&remote, &["init", "-q", "--bare", "-b", "main"]);
            git(&work, &["init", "-q", "-b", "main"]);
            let mut stacked = Self {
                root,
                snapshot: gated_pr("h", &[]),
                trusted: vec![],
                github: Arc::default(),
                checks: std::cell::Cell::new(0),
            };
            stacked.snapshot.key.number = 7;
            stacked.commit("README");
            stacked.commit(".claude/merged.md");
            stacked.push("main");
            let base = stacked.commit(".claude/lower.md");
            stacked.push("HEAD:refs/heads/lower");
            let head = stacked.commit(file);
            stacked.push("HEAD:refs/pull/7/head");
            (stacked.snapshot.base_sha, stacked.snapshot.head_sha) = (base, head);
            stacked.snapshot.base_ref = Some("lower".into());
            stacked
        }

        fn commit(&self, file: &str) -> String {
            let work = self.root.path().join("w");
            let path = work.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file).unwrap();
            git(&work, &["add", "-f", "."]);
            git(&work, &["commit", "-q", "-m", file]);
            git(&work, &["rev-parse", "HEAD"])
        }

        fn push(&self, what: &str) {
            let remote = self.root.path().join("github/org/repo.git");
            let work = self.root.path().join("w");
            git(&work, &["push", "-q", remote.to_str().unwrap(), what]);
        }

        fn config(&self, trusted: &[&str]) -> Config {
            let github = self.root.path().join("github").display().to_string();
            let text = format!(
                "[github]\ngit_url = {github:?}\n[profile.p]\ntrusted_bases = {trusted:?}\n\
                 repos = [{{ github = \"org\" }}]\n"
            );
            Config::parse(&text, Path::new("/"), &NoCheckouts).unwrap()
        }

        /// A new store that has the PR, and a worker on it with a data dir of
        /// its own.
        fn worker(&self) -> (Worker, Arc<Mutex<Store>>) {
            let mut store = Store::open_in_memory().unwrap();
            store.record_whole(&self.snapshot, "me", "p", &[]).unwrap();
            let store = Arc::new(Mutex::new(store));
            self.checks.set(self.checks.get() + 1);
            let data = self.root.path().join(self.checks.get().to_string());
            let config = self.config(&self.trusted);
            let worker = Worker::new(&data, Arc::clone(&store), &config, "me");
            worker.set_visibilities(Arc::clone(&self.github) as Arc<dyn Visibilities>);
            worker.trust_bases(&config).unwrap();
            (worker, store)
        }

        /// Why a new store holds the PR's review once its head's checked, and
        /// what of the PR it names.
        async fn check(&self) -> (Option<&'static str>, Vec<String>) {
            self.check_after(&[]).await
        }

        /// [`Stacked::check`], in a store that holds `others` already.
        async fn check_after(&self, others: &[&PrSnapshot]) -> (Option<&'static str>, Vec<String>) {
            let PrSnapshot {
                key,
                base_sha,
                head_sha,
                ..
            } = &self.snapshot;
            let (worker, store) = self.worker();
            for other in others {
                let mut store = store.lock().unwrap();
                store.record_whole(other, "me", "p", &[]).unwrap();
                let found = [sanic_core::hold::Finding::Path(".claude/x.md".into())];
                let (key, base) = (&other.key, &other.base_sha);
                store
                    .record_check(key, base, &other.head_sha, Ok(&found))
                    .unwrap();
            }
            worker.check_head(key, base_sha, head_sha).await;
            let store = store.lock().unwrap();
            let why = store.claude_holds_run(key, base_sha, head_sha).unwrap();
            let found = store.claude_hold(key).unwrap();
            let named = found.into_iter().flat_map(|hold| hold.findings);
            (why, named.map(|f| f.finding.to_string()).collect())
        }
    }

    const BENEATH: &str = "its base branch has `.claude` changes that the default branch doesn't";
    const FAILED: &str = "checking its head for `.claude` changes failed";

    #[tokio::test]
    async fn claude_that_the_default_branch_lacks_holds_a_pr_unless_its_base_is_trusted() {
        let mut pr = Stacked::new("lib.rs");
        let lower = vec![".claude/lower.md, from its base branch".to_owned()];
        for trusted in [vec![], vec!["develop"], vec!["Lower", "low", "x/lower"]] {
            pr.trusted = trusted;
            assert_eq!(pr.check().await, (Some(BENEATH), lower.clone()));
        }
        pr.trusted = vec!["develop", "lower"];
        assert_eq!(pr.check().await, (None, vec![]));

        // On the default branch, it needs no trust.
        pr.trusted = vec![];
        pr.push(&format!("{}:refs/heads/main", pr.snapshot.base_sha));
        assert_eq!(pr.check().await, (None, vec![]));
    }

    /// Once by the branch as GitHub has it now, and never by a fork's.
    #[tokio::test]
    async fn a_trusted_base_vouches_only_for_what_it_has_now_in_the_prs_repository() {
        let mut pr = Stacked::new("lib.rs");
        pr.trusted = vec!["lower"];
        // What the PR's base had is gone from the branch.
        pr.push("+HEAD~2:refs/heads/lower");
        assert_eq!(pr.check().await.0, Some(BENEATH));

        // Its base is a branch named otherwise, stacked on the trusted one.
        pr.snapshot.base_ref = Some("middle".into());
        pr.push("HEAD~1:refs/heads/middle");
        assert_eq!(pr.check().await.0, Some(BENEATH));

        pr.snapshot.base_ref = Some("lower".into());
        pr.push(":refs/heads/lower");
        let (repo, fork) = ("github/org/repo.git", "github/tails/repo.git");
        let (repo, fork) = (pr.root.path().join(repo), pr.root.path().join(fork));
        std::fs::create_dir_all(&fork).unwrap();
        git(&fork, &["init", "-q", "--bare", "-b", "main"]);
        let work = pr.root.path().join("w");
        let theirs = "HEAD:refs/heads/lower";
        git(&work, &["push", "-q", fork.to_str().unwrap(), theirs]);
        // Nor by one whose name only ends that way.
        let other = "HEAD:refs/heads/x/refs/heads/lower";
        git(&work, &["push", "-q", repo.to_str().unwrap(), other]);
        assert_eq!(pr.check().await, (Some(FAILED), vec![]));
    }

    /// A check made while the setting changes goes by what it is at the end.
    #[tokio::test]
    async fn a_check_goes_by_the_trust_there_is_when_its_recorded() {
        let mut pr = Stacked::new("lib.rs");
        for (was, now, why) in [
            (vec!["lower"], vec![], Some(BENEATH)),
            (vec![], vec!["lower"], None),
        ] {
            pr.trusted = was;
            let (worker, store) = pr.worker();
            let (key, base, head) = (
                &pr.snapshot.key,
                &pr.snapshot.base_sha,
                &pr.snapshot.head_sha,
            );
            let change = async { worker.configure(&pr.config(&now)) };
            tokio::join!(worker.check_head(key, base, head), change);
            let store = store.lock().unwrap();
            assert_eq!(store.claude_holds_run(key, base, head).unwrap(), why);
        }
    }

    #[tokio::test]
    async fn a_queued_review_is_checked_again_once_the_trust_in_its_base_changes() {
        let pr = Stacked::new("lib.rs");
        let (worker, store) = pr.worker();
        let (key, base, head) = (
            &pr.snapshot.key,
            &pr.snapshot.base_sha,
            &pr.snapshot.head_sha,
        );
        let queued = {
            let mut store = store.lock().unwrap();
            let request = store.review_request(key).unwrap().unwrap();
            store.queue_review(&request).unwrap().unwrap()
        };
        worker.check_head(key, base, head).await;
        for (trusted, before, why) in [
            (vec!["develop"], HeadCheck::Done, Some(BENEATH)),
            (vec!["lower"], HeadCheck::Pending, None),
            (vec!["lower", "develop"], HeadCheck::Done, None),
            (vec![], HeadCheck::Pending, Some(BENEATH)),
        ] {
            let config = pr.config(&trusted);
            worker.configure(&config);
            worker.trust_bases(&config).unwrap();
            {
                let mut store = store.lock().unwrap();
                assert_eq!(store.head_check(key, base, head).unwrap(), before);
                let sent = store.take_rechecks().unwrap();
                let sent: Vec<_> = sent.iter().map(|run| run.id).collect();
                let again = before == HeadCheck::Pending;
                assert_eq!(sent, again.then_some(queued.id).as_slice(), "{trusted:?}");
                assert!(!again || store.claim_next(|_, _| false).unwrap().is_none());
                assert!(store.take_rechecks().unwrap().is_empty());
            }
            worker.check_head(key, base, head).await;
            let store = store.lock().unwrap();
            assert_eq!(store.claude_holds_run(key, base, head).unwrap(), why);
        }
    }

    /// One that waits for a slot, or for the summary of its PR, when its base
    /// changes doesn't start on the check it had.
    #[tokio::test]
    async fn a_review_whose_base_changes_before_it_begins_is_checked_again_first() {
        for by_hand in [false, true] {
            let (worker, store, run, mut poller) = gated(by_hand, &[]);
            let key = &run.request.key;
            let move_base = |base: &str| {
                let mut snapshot = gated_pr("h1", &[]);
                snapshot.base_sha = base.into();
                let mut store = store.lock().unwrap();
                store.record_summary(&snapshot, "me", "p", &[]).unwrap();
            };
            let clean = |base: &str| {
                let mut store = store.lock().unwrap();
                store.record_check(key, base, "h1", Ok(&[])).unwrap();
            };
            clean("b1");
            move_base("b2");
            let job = |automatic| Job {
                run: run.clone(),
                automatic,
            };
            if by_hand {
                assert!(!worker.claim_started(&job(false)));
                clean("b2");
                assert!(!worker.claim_started(&job(false)), "it's of the old base");
            }
            clean("b2");
            let run = store.lock().unwrap().queued_review(key).unwrap().unwrap();
            assert_eq!(run.request.base_sha, "b2");
            assert!(store.lock().unwrap().claim_run(run.id).unwrap());

            let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
            let executing =
                Arc::clone(&worker).execute(run.clone(), Arc::new(Stopper::default()), permit);
            tokio::join!(
                executing,
                summarize(&mut poller, || move_base("b3"), FETCHED)
            );
            let mut store = store.lock().unwrap();
            let again = store.take_rechecks().unwrap();
            assert_eq!(again.len(), 1);
            assert_eq!((again[0].id, &*again[0].request.base_sha), (run.id, "b3"));
            assert_eq!(store.starts_after_check(run.id).unwrap(), by_hand);
            assert!(store.claim_next(|_, _| false).unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn a_prs_own_claude_changes_are_named_when_whats_beneath_cant_be_checked() {
        for (file, why, named) in [
            ("lib.rs", FAILED, vec![]),
            (
                ".claude/own.md",
                "its changes reach `.claude`",
                vec![".claude/own.md".to_owned()],
            ),
        ] {
            let pr = Stacked::new(file);
            let remote = pr.root.path().join("github/org/repo.git");
            git(&remote, &["symbolic-ref", "HEAD", "refs/heads/gone"]);
            assert_eq!(pr.check().await, (Some(why), named));
        }
    }

    #[tokio::test]
    async fn a_pr_held_before_its_repository_was_renamed_still_is() {
        let mut pr = Stacked::new("lib.rs");
        pr.trusted = vec!["lower"];
        let own = "its changes reach `.claude`";
        let hold = |repo: &str| {
            let mut was = pr.snapshot.clone();
            was.key.repo = RepoName::parse(repo).unwrap();
            was.head_sha = "earlier".into();
            was
        };
        let found = vec![".claude/x.md".to_owned()];
        pr.github.is("org/repo", "org/repo", Visibility::Private);
        // Another repository's PR of that number says nothing of this one.
        pr.github.is("org/other", "org/other", Visibility::Private);
        let other = hold("org/other");
        assert_eq!(pr.check_after(&[&other]).await, (None, vec![]));
        pr.github.is("org/old", "org/repo", Visibility::Private);
        let old = hold("org/old");
        assert_eq!(pr.check_after(&[&other, &old]).await, (Some(own), found));
        pr.github.fails(1);
        assert_eq!(pr.check_after(&[&old]).await, (Some(FAILED), vec![]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_newer_head_stops_the_running_review_of_an_older_one() {
        newer_head_stops_older(1, 1).await;
    }

    /// Stops a running review either by cancelling it or by shutting down,
    /// and returns its status and whether its worktree survived.
    async fn stop_running_review(cancel: bool) -> (String, bool) {
        stop_review(cancel, false).await
    }

    /// [`stop_running_review`], or if it's `waiting`, one whose worktree path
    /// someone else has.
    #[allow(
        clippy::too_many_lines,
        reason = "a full PR snapshot literal, then the scenario"
    )]
    async fn stop_review(cancel: bool, waiting: bool) -> (String, bool) {
        let dir = tempfile::TempDir::new().unwrap();
        let (base, first, _) = pushed_twice(&dir.path().join("github"));
        let fake = dir.path().join("fake");
        let script = hangs_on(&fake, &first);
        let config = Config::parse(
            &format!(
                "[github]\ngit_url = \"{}\"\n\
                 [runner]\nclaude = \"{}\"\nmax_concurrent = 1\n\
                 [profile.p]\nrepos = [{{ github = \"org\" }}]\n",
                dir.path().join("github").display(),
                script.display()
            ),
            Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();
        let key = PrKey {
            repo: RepoName::new("org", "repo"),
            number: 7,
        };
        let mut store = Store::open_in_memory().unwrap();
        let mut snapshot = sanic_core::pr::PrSnapshot {
            stack: None,
            key: key.clone(),
            title: "t".into(),
            body: String::new(),
            url: key.url(),
            author: "alice".into(),
            head_sha: first.clone(),
            base_sha: base.clone(),
            is_draft: false,
            review_requested: true,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![],
            files: None,
            updated_at: None,
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            in_progress: None,
            last_push: None,
            threads_complete: false,
            listed_author: false,
        };
        snapshot.head_sha = first.clone();
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        store
            .record_check(
                &snapshot.key,
                &snapshot.base_sha,
                &snapshot.head_sha,
                Ok(&[]),
            )
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let run = store
            .lock()
            .unwrap()
            .queue_review_by_hand(
                &sanic_core::run::ReviewRequest {
                    key,
                    author: "alice".into(),
                    profile: "p".into(),
                    head_sha: first,
                    base_sha: base,
                    trigger: sanic_core::run::ReviewTrigger::Requested,
                },
                None,
            )
            .unwrap()
            .unwrap();
        let nothing = sanic_core::hold::Shown::default();
        assert!(store.lock().unwrap().start_past(&run, &nothing).unwrap());

        let data = dir.path().join("data");
        let worker = Arc::new(Worker::new(&data, Arc::clone(&store), &config, "me"));
        let (runs, runs_rx) = mpsc::unbounded_channel();
        let working = tokio::spawn(Arc::clone(&worker).work(runs_rx));
        let _place = waiting.then(|| stop_as_it_waits(&worker, run.id, run.id, cancel));
        runs.send(by_hand(&run)).unwrap();
        while !waiting && !fake.join("started").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        if waiting {
            // It's stopped meanwhile.
        } else if cancel {
            store.lock().unwrap().cancel_run(run.id).unwrap();
            assert!(worker.cancel(run.id), "the run wasn't registered");
        } else {
            worker.cancel_all();
        }
        drop(runs);
        tokio::time::timeout(std::time::Duration::from_secs(20), working)
            .await
            .expect("the review was not stopped")
            .unwrap();

        let status = store.lock().unwrap().run(run.id).unwrap().unwrap().status;
        assert!(store.lock().unwrap().drafts(run.id).unwrap().is_empty());
        (status, data.join(format!("worktrees/{}", run.id)).exists())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_a_running_review_records_it_cancelled() {
        let (status, worktree) = stop_running_review(true).await;
        assert_eq!(status, "cancelled");
        assert!(!worktree, "the worktree was left behind");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_review_stopped_as_it_waits_for_its_place_isnt_a_failure() {
        assert_eq!(stop_review(true, true).await.0, "cancelled");
        assert_eq!(stop_review(false, true).await.0, "queued");
    }

    /// The same stop by shutdown instead, so the two can't be confused: a
    /// shutdown queues the run again, a cancel ends it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_review_stopped_by_shutdown_is_queued_again() {
        let (status, _) = stop_running_review(false).await;
        assert_eq!(status, "queued");
    }

    /// A held review started by hand twice reaches the worker twice. With a
    /// free slot for the second copy, it must not take over the first's
    /// registration, or the newer head couldn't stop the first.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_sent_twice_can_still_be_stopped() {
        newer_head_stops_older(2, 2).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_regeneration_gets_drafts_of_its_own() {
        regenerate_given(Some(&[]), "succeeded").await;
    }

    /// Whatever queued it, a config edited since included, so the check at
    /// the start is what holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regeneration_of_a_session_that_lost_a_directory_never_starts() {
        regenerate_given(Some(&["/gone".into()]), "failed").await;
        regenerate_given(None, "failed").await;
    }

    /// What it learned from the tool is in its session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_that_lost_a_data_tool_isnt_gone_on_in() {
        let had = |worker: &Arc<Worker>, run| {
            let tools = ["log".to_owned()];
            worker.store().add_given_data_tools(run, &tools).unwrap();
        };
        let said = regenerate_after(Some(&[]), &[], None, "failed", |worker, run| {
            had(worker, run.revision.as_ref().unwrap().revises);
        })
        .await;
        assert!(said.contains("the data tool `log`"), "{said}");

        let answer = nothing_new();
        for lost in [false, true] {
            let pushed = review_a_push_with(
                "p",
                "p",
                Some(&answer),
                "",
                Some(&[]),
                &[],
                Arc::new(Fake(None)),
                |_, worker, source| {
                    if lost {
                        had(worker, source);
                    }
                },
            )
            .await;
            // Only a session it goes on in leaves this.
            assert_eq!(pushed.fake.join("args").exists(), !lost);
            assert!(pushed.fake.join("started").exists());
        }
    }

    /// Regenerates a run given `given` to read, or with no record of it,
    /// under a profile with no `read_paths`, and checks it ends as `status`.
    async fn regenerate_given(given: Option<&[PathBuf]>, status: &str) {
        regenerate_with(given, &[], None, status).await;
    }

    /// [`regenerate_given`], of a run given `references` too, with GitHub
    /// answering `visible`. Why it failed, if it did.
    async fn regenerate_with(
        given: Option<&[PathBuf]>,
        references: &[Reference],
        visible: Option<HashMap<RepoName, Visibility>>,
        status: &str,
    ) -> String {
        regenerate_after(given, references, visible, status, |_, _| {}).await
    }

    /// [`regenerate_with`], once `tweak` has had the worker and the
    /// regeneration.
    #[allow(
        clippy::too_many_lines,
        reason = "a full PR snapshot literal, then the scenario"
    )]
    async fn regenerate_after(
        given: Option<&[PathBuf]>,
        references: &[Reference],
        visible: Option<HashMap<RepoName, Visibility>>,
        status: &str,
        tweak: impl FnOnce(&Arc<Worker>, &QueuedRun),
    ) -> String {
        let dir = tempfile::TempDir::new().unwrap();
        let (base, first, _) = pushed_twice(&dir.path().join("github"));
        let fake = dir.path().join("fake");
        // Never hangs: nothing it's sent mentions this.
        let script = hangs_on(&fake, "no-such-head");
        let config = Config::parse(
            &format!(
                "[github]\ngit_url = \"{}\"\n[runner]\nclaude = \"{}\"\n\
                 [profile.p]\nrepos = [{{ github = \"org\" }}]\n",
                dir.path().join("github").display(),
                script.display()
            ),
            Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();
        let mut source = queued(0);
        source.request.head_sha.clone_from(&first);
        source.request.base_sha.clone_from(&base);
        let mut store = Store::open_in_memory().unwrap();
        let snapshot = sanic_core::pr::PrSnapshot {
            stack: None,
            key: source.request.key.clone(),
            title: "t".into(),
            body: String::new(),
            url: source.request.key.url(),
            author: "alice".into(),
            head_sha: first.clone(),
            base_sha: base.clone(),
            is_draft: false,
            review_requested: true,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![],
            files: None,
            updated_at: None,
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            in_progress: None,
            last_push: None,
            threads_complete: false,
            listed_author: false,
        };
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        store
            .record_check(
                &snapshot.key,
                &snapshot.base_sha,
                &snapshot.head_sha,
                Ok(&[]),
            )
            .unwrap();
        let source = store.queue_review(&source.request).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        let original = ReviewResult {
            summary: "Original.".into(),
            summary_note: None,
            verdict: sanic_core::run::Verdict::Comment,
            comments: vec![],
            session_id: Some("sess-0".into()),
            transcript_path: "t".into(),
            resumed_from: None,
        };
        store.finish_review(source.id, &original).unwrap();
        if let Some(given) = given {
            store.record_given(source.id, references, given).unwrap();
        }
        let sanic_store::Regeneration::Queued(run) = store
            .queue_regeneration(source.id, "Be terser.", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        let store = Arc::new(Mutex::new(store));

        let mut worker = Worker::new(&dir.path().join("data"), Arc::clone(&store), &config, "me");
        worker.asking = BRIEFLY;
        let worker = Arc::new(worker);
        worker.set_visibilities(Arc::new(Fake(visible)));
        tweak(&worker, &run);
        let (runs, runs_rx) = mpsc::unbounded_channel();
        runs.send(by_hand(&run)).unwrap();
        drop(runs);
        tokio::time::timeout(std::time::Duration::from_secs(20), worker.work(runs_rx))
            .await
            .unwrap();

        let store = store.lock().unwrap();
        let ended = store.run(run.id).unwrap().unwrap();
        assert_eq!(ended.status, status);
        if status != "succeeded" {
            assert_eq!(briefs(&fake), "", "the agent ran");
            return ended.error.unwrap_or_default();
        }
        assert_eq!(store.drafts(run.id).unwrap()[0].body, "fine");
        // The source run and its drafts are as they were.
        let before = store.run(source.id).unwrap().unwrap();
        assert_eq!(before.session_id.as_deref(), Some("sess-0"));
        assert_eq!(store.drafts(source.id).unwrap()[0].body, "Original.");
        let sent = briefs(&fake);
        assert!(sent.contains("Be terser."), "{sent}");
        String::new()
    }

    /// Runs `change` on the store once `run` waits for its repository, which it
    /// gets only after that.
    fn change_as_it_waits(
        worker: &Arc<Worker>,
        run: i64,
        change: impl FnOnce(&mut Store) + Send + 'static,
    ) {
        let lock = worker.data_dir().join("mirrors/org/repo.git.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        let held = std::fs::File::create(&lock).unwrap();
        held.lock().unwrap();
        let worker = Arc::clone(worker);
        std::thread::spawn(move || {
            let waits = || {
                worker
                    .downloads
                    .lines(run)
                    .is_some_and(|l| !l.lines.is_empty())
            };
            while !waits() {
                std::thread::sleep(Duration::from_millis(10));
            }
            change(&mut worker.store());
            drop(held);
        });
    }

    /// What you were shown is compared once more when all that the agent reads is
    /// there. Sent back, a run leaves nothing of what it fetched for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_review_goes_back_if_its_pr_changes_as_it_waits_for_its_repository() {
        type Change = fn(&mut Store, &sanic_core::pr::PrSnapshot);
        let changes: [(Change, bool); 5] = [
            (|_, _| {}, false),
            (
                |store, snapshot| {
                    let mut moved = snapshot.clone();
                    moved.base_sha = "elsewhere".into();
                    store.record_whole(&moved, "me", "p", &[]).unwrap();
                },
                true,
            ),
            (
                |store, _| {
                    let none = std::collections::BTreeSet::new();
                    store.trust_bases("me", &none).unwrap();
                },
                true,
            ),
            (
                |store, snapshot| {
                    let (base, head) = (&snapshot.base_sha, &snapshot.head_sha);
                    let found = [sanic_core::hold::Finding::Path(".claude/a.md".into())];
                    store
                        .record_own_findings(&snapshot.key, base, head, &found)
                        .unwrap();
                },
                true,
            ),
            (
                |store, snapshot| {
                    let (base, head) = (&snapshot.base_sha, &snapshot.head_sha);
                    store
                        .record_check(&snapshot.key, base, head, Err("no answer"))
                        .unwrap();
                },
                true,
            ),
        ];
        for (at, (change, goes_back)) in changes.into_iter().enumerate() {
            let dir = tempfile::TempDir::new().unwrap();
            let (base, first, _) = pushed_twice(&dir.path().join("github"));
            let fake = dir.path().join("fake");
            let script = hangs_on(&fake, "no-such-head");
            let text = format!(
                "[github]\ngit_url = {:?}\n[runner]\nclaude = {script:?}\n\
                 [profile.p]\nrepos = [{{ github = \"org\" }}]\n",
                dir.path().join("github"),
            );
            let config = Config::parse(&text, Path::new("/"), &NoCheckouts).unwrap();
            let mut snapshot = crate::serve::tests::pr_snapshot(&queued(0).request.key);
            snapshot.head_sha.clone_from(&first);
            snapshot.base_sha.clone_from(&base);
            snapshot.base_ref = Some("lower".into());
            let mut store = Store::open_in_memory().unwrap();
            let lower = std::collections::BTreeSet::from([("p".to_owned(), "lower".to_owned())]);
            store.trust_bases("me", &lower).unwrap();
            store.record_whole(&snapshot, "me", "p", &[]).unwrap();
            store
                .record_check(&snapshot.key, &base, &first, Ok(&[]))
                .unwrap();
            let request = store.review_request(&snapshot.key).unwrap().unwrap();
            let run = store.queue_review(&request).unwrap().unwrap();
            let nothing = sanic_core::hold::Shown::default();
            assert!(store.start_past(&run, &nothing).unwrap());
            let store = Arc::new(Mutex::new(store));
            let data = dir.path().join("data");
            let worker = Arc::new(Worker::new(&data, Arc::clone(&store), &config, "me"));
            change_as_it_waits(&worker, run.id, move |store| change(store, &snapshot));
            let (runs, runs_rx) = mpsc::unbounded_channel();
            runs.send(by_hand(&run)).unwrap();
            drop(runs);
            let working = Arc::clone(&worker).work(runs_rx);
            tokio::time::timeout(Duration::from_secs(20), working)
                .await
                .unwrap();

            let ended = store.lock().unwrap().run(run.id).unwrap().unwrap();
            assert_eq!(
                briefs(&fake).is_empty(),
                goes_back,
                "change {at}: {ended:?}"
            );
            assert!(!data.join(format!("worktrees/{}", run.id)).exists());
            let waited = store.lock().unwrap().run_downloads(run.id).unwrap();
            assert!(!waited.is_empty(), "change {at}");
            if goes_back {
                assert_eq!(ended.status, "queued", "change {at}");
                let again = store.lock().unwrap().take_rechecks().unwrap();
                assert_eq!(again.len(), 1, "change {at}");
            } else {
                assert_eq!(ended.status, "succeeded", "{:?}", ended.error);
            }
        }
    }

    /// Nothing checks its commit again, so it's for you to ask for again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regeneration_fails_if_theres_more_to_show_as_it_waits_for_its_repository() {
        let said = regenerate_after(Some(&[]), &[], None, "failed", |worker, run| {
            let req = run.request.clone();
            change_as_it_waits(worker, run.id, move |store| {
                store
                    .record_check(&req.key, &req.base_sha, &req.head_sha, Err("no answer"))
                    .unwrap();
            });
        })
        .await;
        assert_eq!(said, Refusal::Unseen.to_string());
    }

    /// Stops the only run once it waits for the place of `worktree_run`, which
    /// is had until what this gives is dropped.
    fn stop_as_it_waits(worker: &Arc<Worker>, run: i64, worktree_run: i64, cancel: bool) -> Place {
        let place = Place::take(worker.data_dir(), worktree_run).unwrap();
        let worker = Arc::clone(worker);
        std::thread::spawn(move || {
            let status = || worker.store().run(run).unwrap().unwrap().status;
            while status() != "running" {
                std::thread::sleep(Duration::from_millis(10));
            }
            // Nothing says that it has got to the place.
            std::thread::sleep(Duration::from_secs(1));
            if cancel {
                worker.store().cancel_run(run).unwrap();
                worker.cancel(run);
            } else {
                worker.cancel_all();
            }
        });
        place.unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_regeneration_stopped_as_it_waits_for_its_place_says_so() {
        let shut_down = "cancelled when serve stopped";
        for (cancel, status, why) in [(true, "cancelled", ""), (false, "failed", shut_down)] {
            let mut place = None;
            let said = regenerate_after(Some(&[]), &[], None, status, |worker, run| {
                place = Some(stop_as_it_waits(worker, run.id, run.worktree_run(), cancel));
            })
            .await;
            assert!(place.is_some() && said.starts_with(why), "{said}");
        }
    }

    /// The printed command of a chat with `run`, whose worktree has gone.
    fn printed_chat(worker: &Worker, run: i64) -> sanic_store::OpenChat {
        let made = |chat: &sanic_store::OpenChat| chats::make(worker.data_dir(), chat);
        let opened = worker.store().open_chat(run, run, false, true, made);
        opened.unwrap().0
    }

    /// What it puts at its session's worktree path isn't the chat's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_in_a_chats_old_worktree_doesnt_open_the_chat_again() {
        let data = tempfile::TempDir::new().unwrap();
        let (store, run) = store_with_queued_review();
        let worker = Worker::new(
            data.path(),
            Arc::new(Mutex::new(store)),
            &config(1, "p"),
            "me",
        );
        let chat = printed_chat(&worker, run.id);
        assert!(!chats::ended(data.path(), chat.id));
        let place = worker.place(&run, &Stopper::default()).await.unwrap();
        assert!(place.is_some() && chats::ended(data.path(), chat.id));

        let mut ended = None;
        let none = nothing_new();
        let (pushed, _) = push_after_a_checkout_with(Some(&none), "", "org/lib", 0, |_, w, run| {
            ended = Some((Arc::clone(w), printed_chat(w, run)));
        })
        .await;
        assert!(pushed.fake.join("args").exists(), "it wasn't resumed");
        let (worker, chat) = ended.unwrap();
        assert!(chats::ended(worker.data_dir(), chat.id));
    }

    /// Something has the place for a moment, as `serve` does when it cleans
    /// up after a chat.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_waits_a_moment_for_its_sessions_place() {
        let none = nothing_new();
        let briefly = |_: &crate::mcp::calls::GitHub, worker: &Arc<Worker>, source| {
            let place = Place::take(worker.data_dir(), source).unwrap().unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(1));
                drop(place);
            });
        };
        let (pushed, _) = push_after_a_checkout_with(Some(&none), "", "org/lib", 0, briefly).await;
        assert!(pushed.fake.join("args").exists(), "it wasn't resumed");
    }

    #[tokio::test]
    async fn waiting_for_a_sessions_place_ends_when_the_review_is_stopped() {
        let data = tempfile::TempDir::new().unwrap();
        let (store, run) = store_with_queued_review();
        let store = Arc::new(Mutex::new(store));
        let worker = Worker::new(data.path(), store, &config(1, "p"), "me");
        let _place = Place::take(data.path(), run.worktree_run()).unwrap();
        let begun = std::time::Instant::now();
        let stopped = Stopper::default();
        stopped.stop(Stop::Shutdown);
        let place = worker.session_place(&run, &stopped).await;
        assert!(place.unwrap().is_none());
        assert!(begun.elapsed() < PLACE_LIMIT / 2);
    }

    /// Gives up on GitHub soon enough for a test.
    const BRIEFLY: Asking = Asking {
        first: Duration::from_millis(1),
        longest: Duration::from_millis(50),
        limit: Duration::from_millis(500),
    };

    /// `org/<name>` as a run was given it.
    fn given_reference(name: &str) -> Reference {
        Reference {
            repo: RepoName::new("org", name),
            at: Some(sanic_core::run::BranchCommit {
                branch: "main".into(),
                commit: "c".repeat(40),
                looked_at: "2026-01-01T00:00:00Z".into(),
            }),
            error: None,
        }
    }

    /// GitHub's answer for the PR's repository and `org/lib`, a private one.
    fn answering(own: Visibility) -> HashMap<RepoName, Visibility> {
        HashMap::from([
            (RepoName::new("org", "repo"), own),
            (RepoName::new("org", "lib"), Visibility::Private),
        ])
    }

    /// Its session read a private repository, and anyone can now read what a
    /// review of the PR says.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_regeneration_doesnt_resume_what_a_public_prs_readers_may_not_see() {
        let lib = [given_reference("lib")];
        let private = Some(answering(Visibility::Private));
        regenerate_with(Some(&[]), &lib, private, "succeeded").await;
        let public = Some(answering(Visibility::Public));
        let why = regenerate_with(Some(&[]), &lib, public, "failed").await;
        assert!(why.contains("may no longer read: org/lib"), "{why}");
        // Not known to be gone for good, so it says to try again.
        let why = regenerate_with(Some(&[]), &lib, None, "failed").await;
        assert!(why.contains("regenerate again"), "{why}");
    }

    /// The PR's repository was private when its session read `org/lib`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_to_a_pr_thats_public_now_is_reviewed_afresh_without_private_ones() {
        for (own, resumed) in [(Visibility::Private, true), (Visibility::Public, false)] {
            let pushed = review_a_push_seen(
                "p",
                "p",
                Some(&nothing_new()),
                "",
                Some(&[]),
                &[given_reference("repo"), given_reference("lib")],
                Arc::new(Fake(Some(answering(own)))),
            )
            .await;
            assert_eq!(pushed.fake.join("args").exists(), resumed, "{own:?}");
            let store = pushed.store.lock().unwrap();
            assert_eq!(store.run(pushed.run).unwrap().unwrap().status, "succeeded");
            let given = store.run_references(pushed.run).unwrap();
            let names: Vec<_> = given.iter().map(|r| r.repo.name.as_str()).collect();
            let expected: &[&str] = if resumed { &["lib", "repo"] } else { &["repo"] };
            assert_eq!(names, expected);
            assert_eq!(store.visibilities().unwrap(), answering(own));
        }
    }

    /// Reviews a push after a review whose agent had checked out `org/lib`,
    /// which GitHub calls `named` now and which has moved since, after `older`
    /// others. What the first had, and what's there now.
    async fn push_after_a_checkout(
        resumed: Option<&serde_json::Value>,
        profile: &str,
        named: &str,
        older: usize,
    ) -> (Pushed, [String; 2]) {
        push_after_a_checkout_with(resumed, profile, named, older, |_, _, _| {}).await
    }

    /// [`push_after_a_checkout`], once `tweak` has had GitHub, the worker and
    /// the first review's run.
    async fn push_after_a_checkout_with(
        resumed: Option<&serde_json::Value>,
        profile: &str,
        named: &str,
        older: usize,
        tweak: impl FnOnce(&crate::mcp::calls::GitHub, &Arc<Worker>, i64),
    ) -> (Pushed, [String; 2]) {
        let mut commits = None;
        let before = |dir: &Path, worker: &Arc<Worker>, source| {
            let work = dir.join("lib");
            std::fs::create_dir(&work).unwrap();
            git(&work, &["init", "-q", "-b", "main"]);
            let bare = dir.join("github/org/lib.git");
            let made = ["one", "two"].map(|text| {
                std::fs::write(work.join("lib.rs"), text).unwrap();
                git(&work, &["add", "."]);
                git(&work, &["commit", "-q", "-m", text]);
                git(&work, &["rev-parse", "HEAD"]).trim().to_owned()
            });
            git(
                dir,
                &["clone", "-q", "--bare", "lib", bare.to_str().unwrap()],
            );
            let at = sanic_core::run::BranchCommit {
                branch: "main".into(),
                commit: made[0].clone(),
                looked_at: "2026-01-01T00:00:00Z".into(),
            };
            let others = (0..older).map(|n| format!("old-{n}."));
            for name in others.chain(["lib".to_owned()]) {
                let repo = RepoName::new("org", &name);
                let store = worker.store();
                let row = store.record_checkout(source, &repo, None, &at, None, false);
                store.land_checkout(row.unwrap()).unwrap();
            }
            commits = Some(made);
            let github = crate::mcp::calls::GitHub::default();
            github.is("org/repo", "org/repo", Visibility::Private);
            github.is("org/lib", named, Visibility::Private);
            tweak(&github, worker, source);
            worker.set_access(Arc::new(Access::new(
                worker.data_dir(),
                "sanic-review".into(),
                Arc::clone(&worker.store),
                Arc::new(sanic_core::clock::SystemClock),
                Arc::new(github),
                Box::new(|| None),
            )));
        };
        let visible = Arc::new(Fake(Some(answering(Visibility::Private))));
        let given: Option<&[PathBuf]> = Some(&[]);
        let pushed =
            review_a_push_with("p", "p", resumed, profile, given, &[], visible, before).await;
        (pushed, commits.unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_is_told_where_what_its_session_asked_for_is() {
        let none = nothing_new();
        let (pushed, [was, now]) = push_after_a_checkout(Some(&none), "", "org/lib", 0).await;
        let extra = pushed.dir.path().join("data/extra");
        let at = |run: i64, commit: &str| extra.join(format!("{run}/org/lib/{commit}"));
        let brief = briefs(&pushed.fake);
        for said in [
            format!("was: {}\n", at(pushed.source, &was).display()),
            format!("now: {}\n", at(pushed.run, &now).display()),
        ] {
            assert!(brief.contains(&said), "{said}{brief}");
        }
        let store = pushed.store.lock().unwrap();
        let had = store.session_checkouts(pushed.run).unwrap();
        assert_eq!(
            (had.len(), had[0].run, &had[0].at.commit),
            (1, pushed.run, &now)
        );
        assert!(!extra.join(pushed.run.to_string()).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_without_the_tools_is_told_its_checkouts_are_gone() {
        let none = nothing_new();
        let off = "agent_github = false\n";
        let (pushed, [was, _]) = push_after_a_checkout(
            Some(&none),
            off,
            "org/lib",
            crate::mcp::access::MAX_CHECKOUTS,
        )
        .await;
        let brief = briefs(&pushed.fake);
        assert!(brief.contains(&format!("org/lib, at {was}")), "{brief}");
        assert!(brief.contains("now: you don't have it"), "{brief}");
        // Only so many are listed, the latest first, and the rest named.
        assert!(
            brief.contains("org/old-1.,") && !brief.contains("org/old-0.,"),
            "{brief}"
        );
        assert!(
            brief.contains("aren't given back: org/old-0..\n"),
            "{brief}"
        );
        // It's the session's to get back once they're on again.
        let store = pushed.store.lock().unwrap();
        let had = store.session_checkouts(pushed.run).unwrap();
        assert_eq!(had[0].at.commit, was);
    }

    /// The session was gone, so its agent was the second to start.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_reviewed_afresh_says_if_that_agent_went_without_the_tools() {
        let fails = |_: &crate::mcp::calls::GitHub, worker: &Arc<Worker>, _| {
            let said = worker.data_dir().parent().unwrap();
            let said = said.join("fake/answer.jsonl");
            let init = serde_json::json!({ "type": "system", "subtype": "init",
                "mcp_servers": [{ "name": "sanic", "status": "failed" }] });
            let then = std::fs::read_to_string(&said).unwrap();
            std::fs::write(&said, format!("{init}\n{then}")).unwrap();
        };
        let (pushed, _) = push_after_a_checkout_with(None, "", "org/lib", 0, fails).await;
        let store = pushed.store.lock().unwrap();
        assert_eq!(store.run(pushed.run).unwrap().unwrap().status, "succeeded");
        let why = store.run_context(pushed.run).unwrap().tools_error;
        let expected = "Claude Code didn't connect to them (failed)";
        assert_eq!(why.as_deref(), Some(expected));
    }

    /// GitHub not saying what the session may still have is waited out, and
    /// costs the review rather than the session.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_waits_to_know_what_its_session_may_still_have() {
        let none = nothing_new();
        for (failures, status) in [(2, "succeeded"), (u32::MAX, "failed")] {
            let (pushed, _) =
                push_after_a_checkout_with(Some(&none), "", "org/lib", 0, |github, _, _| {
                    github.fails(failures);
                })
                .await;
            let store = pushed.store.lock().unwrap();
            let run = store.run(pushed.run).unwrap().unwrap();
            assert_eq!(run.status, status);
            assert_eq!(pushed.fake.join("args").exists(), status == "succeeded");
            assert!(!pushed.dir.path().join("data/extra/2").exists());
            if status == "failed" {
                let why = run.error.unwrap();
                assert!(why.contains("review it again once it can"), "{why}");
                let key = &queued(0).request.key;
                let session = store.current_session_run(key).unwrap().unwrap();
                assert_eq!(session.run.id, pushed.source);
            }
        }
    }

    /// One checkout is there, and GitHub never says what the PR is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_cancelled_as_its_checkouts_come_back_leaves_none() {
        let none = nothing_new();
        let (seen, was_there) = std::sync::mpsc::channel();
        let cancel = |github: &crate::mcp::calls::GitHub, worker: &Arc<Worker>, source: i64| {
            github.hangs_on_pulls();
            let at = sanic_core::run::BranchCommit {
                branch: "main".into(),
                commit: "d".repeat(40),
                looked_at: "2026-01-01T00:00:00Z".into(),
            };
            // Of another repository than the one that's to land meanwhile.
            let own = queued(0).request.key.repo;
            let store = worker.store();
            let row = store.record_checkout(source, &own, Some(3), &at, None, false);
            store.land_checkout(row.unwrap()).unwrap();
            drop(store);
            let (worker, run) = (Arc::clone(worker), source + 1);
            let lib = worker.data_dir().join(format!("extra/{run}/org/lib"));
            std::thread::spawn(move || {
                let whole = || {
                    std::fs::read_dir(&lib)
                        .is_ok_and(|mut at| at.any(|at| at.unwrap().path().join("lib.rs").exists()))
                };
                for _ in 0..500 {
                    if whole() {
                        worker.store().cancel_run(run).unwrap();
                        let _ = seen.send(worker.cancel(run));
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        };
        let (pushed, _) = push_after_a_checkout_with(Some(&none), "", "org/lib", 0, cancel).await;
        assert!(was_there.recv().unwrap(), "the run wasn't registered");
        let data = pushed.dir.path().join("data");
        assert!(!data.join(format!("extra/{}", pushed.run)).exists());
        assert!(!pushed.fake.join("started").exists());
        let store = pushed.store.lock().unwrap();
        assert_eq!(store.run(pushed.run).unwrap().unwrap().status, "cancelled");
        let key = &queued(0).request.key;
        let session = store.current_session_run(key).unwrap().unwrap();
        assert_eq!(session.run.id, pushed.source);
    }

    /// Its agent never had what the session that couldn't go on did.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_reviewed_afresh_is_given_nothing_back() {
        let none = nothing_new();
        // The session is gone, or what it had is out of reach by the name it
        // has now.
        for (resumed, named) in [(None, "org/lib"), (Some(&none), "chaos/lib")] {
            let (pushed, _) = push_after_a_checkout(resumed, "", named, 0).await;
            assert_eq!(pushed.fake.join("args").exists(), resumed.is_none());
            let last = std::fs::read_to_string(pushed.fake.join("started")).unwrap();
            assert!(!last.contains("--resume") && last.contains("--mcp-config"));
            let store = pushed.store.lock().unwrap();
            assert_eq!(store.run(pushed.run).unwrap().unwrap().status, "succeeded");
            assert!(store.run_checkouts(pushed.run).unwrap().is_empty());
            let given = store.session_given(pushed.run).unwrap().unwrap();
            assert!(given.repos.is_empty(), "{given:?}");
            if resumed.is_some() {
                assert!(!briefs(&pushed.fake).contains("org/lib"));
            }
        }
    }

    /// What only the session it left had read has no say in what it starts
    /// with, or in how long it waits for an answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_reviewed_afresh_asks_only_about_what_its_given() {
        struct Asked(Arc<Mutex<Vec<Vec<RepoName>>>>);
        impl Visibilities for Asked {
            fn look<'a>(&'a self, repos: &'a [RepoName]) -> crate::visibility::Looked<'a> {
                self.0.lock().unwrap().push(repos.to_vec());
                Box::pin(
                    async move { Fake(Some(answering(Visibility::Private))).look(repos).await },
                )
            }
        }
        let asked = Arc::default();
        let read_before = |_: &Path, worker: &Arc<Worker>, source| {
            let had = [given_reference("repo"), given_reference("lib")];
            worker.store().record_given(source, &had, &[]).unwrap();
        };
        let (own, lib) = (RepoName::new("org", "repo"), RepoName::new("org", "lib"));
        let pushed = review_a_push_with(
            "p",
            "p",
            None,
            "",
            Some(&[]),
            &[given_reference("repo")],
            Arc::new(Asked(Arc::clone(&asked))),
            read_before,
        )
        .await;
        assert!(pushed.fake.join("args").exists());
        let asked = asked.lock().unwrap();
        assert_eq!(*asked, [vec![own.clone(), lib], vec![own]]);
    }

    /// The PR's repository is made public while its session is tried, which
    /// turns out to be gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_reviewed_afresh_starts_with_what_it_may_have_by_then() {
        struct Published(AtomicBool);
        impl Visibilities for Published {
            fn look<'a>(&'a self, repos: &'a [RepoName]) -> crate::visibility::Looked<'a> {
                let own = if self.0.swap(true, Ordering::SeqCst) {
                    Visibility::Public
                } else {
                    Visibility::Private
                };
                Box::pin(async move { Fake(Some(answering(own))).look(repos).await })
            }
        }
        let visible = Arc::new(Published(AtomicBool::new(false)));
        let references = [given_reference("repo"), given_reference("lib")];
        let pushed = review_a_push_seen("p", "p", None, "", Some(&[]), &references, visible).await;
        assert!(pushed.fake.join("args").exists());
        let store = pushed.store.lock().unwrap();
        assert_eq!(store.run(pushed.run).unwrap().unwrap().status, "succeeded");
        let given = store.run_references(pushed.run).unwrap();
        let names: Vec<_> = given.iter().map(|r| r.repo.name.as_str()).collect();
        assert_eq!(names, ["repo"]);
    }

    /// A lookup that fails isn't a repository that went private: the run
    /// asks again, and with no answer in time it fails rather than leave
    /// the session behind.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_waits_for_github_to_say_whats_public() {
        for (failures, status) in [(2, "succeeded"), (u32::MAX, "failed")] {
            let known = Fake(Some(answering(Visibility::Private)));
            let pushed = review_a_push_seen(
                "p",
                "p",
                Some(&nothing_new()),
                "",
                Some(&[]),
                &[given_reference("repo"), given_reference("lib")],
                Arc::new(Flaky(failures.into(), known)),
            )
            .await;
            let store = pushed.store.lock().unwrap();
            let run = store.run(pushed.run).unwrap().unwrap();
            assert_eq!(run.status, status);
            let resumed = pushed.fake.join("args").exists();
            assert_eq!(resumed, status == "succeeded");
            if !resumed {
                let why = run.error.unwrap();
                assert!(why.contains("review it again once it can"), "{why}");
                let key = &queued(0).request.key;
                let session = store.current_session_run(key).unwrap().unwrap();
                assert_eq!(session.run.id, pushed.source);
            }
        }
    }

    /// The run's strip says what it waits for, until the wait is over or the
    /// run is stopped, which drops it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_waiting_to_know_whats_public_says_so() {
        let (worker, _store, run, poller) = gated(true, &[]);
        worker.set_visibilities(Arc::new(Fake(None)));
        let mut profile = worker.run_settings("p").unwrap().profile;
        profile.reference_repos = vec![RepoName::new("org", "lib")];
        let mut waits = poller.waits.subscribe();
        let narrowing = worker.narrow(&run, None, &mut profile);
        let shown = async {
            let shown = waits.wait_for(|w| w.get(&run.id) == Some(&RunWait::Visibility));
            shown.await.map(drop).unwrap();
        };
        tokio::select! {
            done = narrowing => panic!("it didn't wait: {done:?}"),
            () = shown => {}
            () = tokio::time::sleep(Duration::from_secs(10)) => panic!("its strip never said"),
        }
        assert!(poller.waits.borrow().is_empty());
    }

    /// One that takes too long can still be asked for, unless the profile or
    /// this `serve` lets no agent ask, or GitHub wouldn't answer. A revision's agent would get another
    /// commit than its session read.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_waits_longer_for_repositories_its_agent_cant_ask_for() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let git_url = format!("git://{}", silent.local_addr().unwrap());
        let own = queued(0).request.key.repo;
        let (short, long) = (Duration::from_mins(2), Duration::from_mins(5));
        // Whether GitHub answers, whether the profile has it asked at all, and
        // whether its limit is held back.
        let up = (true, true, false);
        let (silent_now, unasked, held_back) = (
            (false, true, false),
            (true, false, false),
            (true, true, true),
        );
        for (profile_lets, serve_lets, revises, (answers, asks, held), expected) in [
            (true, true, false, up, short),
            (false, true, false, up, long),
            (true, false, false, up, long),
            (true, true, true, up, long),
            (true, true, false, silent_now, long),
            (true, true, false, unasked, long),
            (true, true, false, held_back, long),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (_, store, mut run, _) = gated(true, &[]);
            let config = config(1, "p");
            let worker = Worker::new(dir.path(), Arc::clone(&store), &config, "me");
            if serve_lets {
                worker.set_access(Arc::new(Access::new(
                    worker.data_dir(),
                    "sanic-review".into(),
                    Arc::clone(&store),
                    Arc::new(sanic_core::clock::SystemClock),
                    Arc::new(crate::mcp::calls::GitHub::default()),
                    Box::new(move || held.then_some(Duration::from_secs(40))),
                )));
            }
            if revises {
                let had = given_reference("repo");
                store
                    .lock()
                    .unwrap()
                    .record_given(run.id, &[had], &[])
                    .unwrap();
                run.revision = Some(Revision {
                    revises: run.id,
                    source_run: run.id,
                    session_id: String::new(),
                    instruction: String::new(),
                    baseline: vec![],
                    draft: None,
                });
            }
            let mut settings = worker.run_settings("p").unwrap();
            settings.git_url.clone_from(&git_url);
            settings.profile.agent_github = profile_lets;
            settings.profile.reference_repos = vec![own.clone()];
            settings.profile.private_reach_from_public = !asks;
            worker.set_visibilities(Arc::new(Fake(
                answers.then(|| answering(Visibility::Private)),
            )));
            let heard = worker
                .narrow(&run, None, &mut settings.profile)
                .await
                .unwrap();
            worker.downloads.begin_run(run.id);
            let left = async {
                loop {
                    let lines = worker.downloads.lines(run.id).unwrap();
                    if let Some(left) = lines.left {
                        return left;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let left = tokio::select! {
                got = worker.references_for(&run, &settings, heard) => {
                    panic!("it didn't wait: {:?}", got.map(drop))
                }
                left = left => left,
                () = tokio::time::sleep(Duration::from_secs(20)) => panic!("its log never said"),
            };
            assert!(left <= expected && left + Duration::from_secs(30) > expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_resumes_the_last_reviews_session() {
        let pushed = review_a_push(Some(&nothing_new()), "").await;
        let store = pushed.store.lock().unwrap();
        let record = store.run(pushed.run).unwrap().unwrap();
        assert_eq!(record.status, "succeeded");
        // Nothing new: the drafts of the review it resumed, carried to the
        // new head. The line the comment was on changed.
        let drafts = store.drafts(pushed.run).unwrap();
        let bodies: Vec<&str> = drafts.iter().map(|d| d.body.as_str()).collect();
        assert_eq!(bodies, ["Original.", "On the old line."]);
        assert!(drafts[1].unanchored);
        assert_eq!(drafts[1].status, "accepted");
        assert_eq!(drafts[1].based_on, Some(pushed.source_comment));
        let runs = store.review_runs(&queued(0).request.key).unwrap();
        assert_eq!(runs[0].no_update.as_deref(), Some("fine"));
        let args = std::fs::read_to_string(pushed.fake.join("args")).unwrap();
        assert!(args.contains("--resume\nsess-0\n--fork-session"), "{args}");
        // Where the session lives.
        let cwd = std::fs::read_to_string(pushed.fake.join("cwd")).unwrap();
        assert!(
            cwd.trim()
                .ends_with(&format!("worktrees/{}", pushed.source)),
            "{cwd}"
        );
        let sent = briefs(&pushed.fake);
        assert!(sent.contains("# New commits on"), "{sent}");
        assert!(sent.contains("## What changed since"), "{sent}");
        assert!(sent.contains("## Your last review's drafts"), "{sent}");
        assert!(sent.contains("On the old line."), "{sent}");
        // A chat with it resumes its session there too.
        let chat = store
            .latest_session_run(&queued(0).request.key)
            .unwrap()
            .unwrap();
        assert_eq!(chat.run.id, pushed.run);
        assert_eq!(chat.run.worktree_run(), pushed.source);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_whose_session_is_gone_reviews_afresh() {
        let pushed = review_a_push(None, "").await;
        let store = pushed.store.lock().unwrap();
        assert_eq!(store.run(pushed.run).unwrap().unwrap().status, "succeeded");
        // A fresh review's `none` is a review, with its summary to post.
        assert_eq!(store.drafts(pushed.run).unwrap()[0].body, "fine");
        let runs = store.review_runs(&queued(0).request.key).unwrap();
        assert_eq!(runs[0].no_update, None);
        let sent = briefs(&pushed.fake);
        assert!(sent.contains("# New commits on"), "{sent}");
        assert!(
            sent.contains("Review the whole PR as it now stands"),
            "{sent}"
        );
        let cwd = std::fs::read_to_string(pushed.fake.join("cwd")).unwrap();
        assert!(
            cwd.trim().ends_with(&format!("worktrees/{}", pushed.run)),
            "{cwd}"
        );
        let chat = store
            .latest_session_run(&queued(0).request.key)
            .unwrap()
            .unwrap();
        assert_eq!(chat.run.worktree_run(), pushed.run);
    }

    /// Its session may quote a directory the profile no longer has, or one
    /// nobody recorded.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_whose_session_lost_a_directory_reviews_afresh() {
        for given in [Some(&["/gone".into()][..]), None] {
            let pushed = review_a_push_after("p", "p", Some(&nothing_new()), "", given, &[]).await;
            let store = pushed.store.lock().unwrap();
            assert_eq!(store.run(pushed.run).unwrap().unwrap().status, "succeeded");
            assert!(!pushed.fake.join("args").exists(), "{given:?}: resumed");
            // The fresh session has only what this run was given.
            let now = store.session_given(pushed.run).unwrap();
            assert_eq!(now, Some(sanic_core::run::Given::default()));
        }
    }

    /// The session it resumes read the repository elsewhere, so it's told.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_is_told_which_references_moved() {
        let reference = given_reference("repo");
        let was = reference.at.clone().unwrap().commit;
        let pushed =
            review_a_push_after("p", "p", Some(&nothing_new()), "", Some(&[]), &[reference]).await;
        assert!(pushed.fake.join("args").exists(), "it wasn't resumed");
        let store = pushed.store.lock().unwrap();
        let now = store.run_references(pushed.run).unwrap();
        let now = &now[0].at.as_ref().unwrap().commit;
        let sent = briefs(&pushed.fake);
        let line = format!("- org/repo: from {was} to {now}");
        assert!(sent.contains(&line), "{sent}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_under_another_profile_reviews_afresh() {
        let pushed =
            review_a_push_after("old", "p", Some(&nothing_new()), "", Some(&[]), &[]).await;
        let store = pushed.store.lock().unwrap();
        assert_eq!(store.run(pushed.run).unwrap().unwrap().status, "succeeded");
        // Only a resumed session writes its arguments.
        assert!(!pushed.fake.join("args").exists());
        // Nor is it told of the other profile's drafts, or given them.
        let sent = briefs(&pushed.fake);
        assert!(
            sent.contains("Review the whole PR as it now stands"),
            "{sent}"
        );
        assert!(!sent.contains("On the old line."), "{sent}");
        let drafts = store.drafts(pushed.run).unwrap();
        let bodies: Vec<&str> = drafts.iter().map(|d| d.body.as_str()).collect();
        assert_eq!(bodies, ["fine"]);
        // They stay on the run that made them, as you left them.
        let old = store.drafts(pushed.source).unwrap();
        assert_eq!(old[1].status, "accepted");
        let chat = store
            .latest_session_run(&queued(0).request.key)
            .unwrap()
            .unwrap();
        assert_eq!(chat.run.id, pushed.run);
        assert_eq!(chat.run.worktree_run(), pushed.run);
        assert!(chat.run.lineage.is_empty(), "{:?}", chat.run.lineage);
    }

    /// A review held under `old`, started once the PR is under `p`: it's
    /// `p`'s, with its directories, and `old`'s session isn't resumed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_review_started_after_its_pr_changed_profile_runs_under_the_new_one() {
        let dirs = tempfile::TempDir::new().unwrap();
        let [new, old] = ["new-notes", "old-notes"].map(|name| {
            let dir = dirs.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            dir.display().to_string()
        });
        let profiles = format!(
            "read_paths = [{new:?}]\n\
             [profile.old]\nread_paths = [{old:?}]\nrepos = [{{ github = \"elsewhere\" }}]\n"
        );
        let pushed = review_a_push_after(
            "old",
            "old",
            Some(&nothing_new()),
            &profiles,
            Some(&[]),
            &[],
        )
        .await;
        let store = pushed.store.lock().unwrap();
        let run = store.run(pushed.run).unwrap().unwrap();
        assert_eq!(run.status, "succeeded");
        let session = store.session_run(pushed.run).unwrap().unwrap();
        assert_eq!(session.run.request.profile, "p");
        let started = std::fs::read_to_string(pushed.fake.join("started")).unwrap();
        assert!(started.lines().any(|arg| arg == new), "{started}");
        assert!(!started.contains(&old), "{started}");
        // Only a resumed session writes its arguments here.
        assert!(!pushed.fake.join("args").exists());
        assert!(!briefs(&pushed.fake).contains("On the old line."));
    }

    struct Pushed {
        dir: tempfile::TempDir,
        store: Arc<Mutex<Store>>,
        fake: PathBuf,
        /// The review whose session the push review may resume.
        source: i64,
        /// The push review.
        run: i64,
        /// `source`'s comment draft.
        source_comment: i64,
    }

    /// [`review_a_push_after`] a review under the same profile.
    async fn review_a_push(resumed: Option<&serde_json::Value>, profile: &str) -> Pushed {
        review_a_push_after("p", "p", resumed, profile, Some(&[]), &[]).await
    }

    /// Reviews the first head under profile `reviewed_under`, with session
    /// `sess-0`, then a push of the second, queued under `queued_under` and
    /// started by hand with the PR under `p`, answered `none` with no
    /// comments, by a fake `claude` that says the session is gone when
    /// `resumed` is `None`. `profile` is more TOML for `[profile.p]`, and
    /// `given` the `read_paths` recorded for the first review, if any were,
    /// with `references`, repositories `[profile.p]` names too.
    async fn review_a_push_after(
        reviewed_under: &str,
        queued_under: &str,
        resumed: Option<&serde_json::Value>,
        profile: &str,
        given: Option<&[PathBuf]>,
        references: &[Reference],
    ) -> Pushed {
        let (under, queued) = (reviewed_under, queued_under);
        let visible = Arc::new(Fake(None));
        review_a_push_seen(under, queued, resumed, profile, given, references, visible).await
    }

    /// [`review_a_push_after`], with GitHub answering `visible`.
    async fn review_a_push_seen(
        reviewed_under: &str,
        queued_under: &str,
        resumed: Option<&serde_json::Value>,
        profile: &str,
        given: Option<&[PathBuf]>,
        references: &[Reference],
        visible: Arc<dyn Visibilities>,
    ) -> Pushed {
        let (under, queued) = (reviewed_under, queued_under);
        let nothing = |_: &Path, _: &Arc<Worker>, _| {};
        review_a_push_with(
            under, queued, resumed, profile, given, references, visible, nothing,
        )
        .await
    }

    /// [`review_a_push_seen`], once `before` has had the tempdir, the worker
    /// and the first review's run.
    #[allow(
        clippy::too_many_lines,
        clippy::too_many_arguments,
        reason = "a full PR snapshot literal, then the scenario"
    )]
    async fn review_a_push_with(
        reviewed_under: &str,
        queued_under: &str,
        resumed: Option<&serde_json::Value>,
        profile: &str,
        given: Option<&[PathBuf]>,
        references: &[Reference],
        visible: Arc<dyn Visibilities>,
        before: impl FnOnce(&Path, &Arc<Worker>, i64),
    ) -> Pushed {
        let dir = tempfile::TempDir::new().unwrap();
        let (base, first, second) = pushed_twice(&dir.path().join("github"));
        // The PR's repository has a default branch to snapshot.
        let remote = dir.path().join("github/org/repo.git");
        git(&remote, &["update-ref", "refs/heads/main", &second]);
        git(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let mut named = String::new();
        for reference in references {
            let _ = write!(named, ", {{ github = \"{}\" }}", reference.repo);
        }
        let fake = dir.path().join("fake");
        let script = resuming_fake(&fake, resumed);
        let config = Config::parse(
            &format!(
                "[github]\ngit_url = \"{}\"\n[runner]\nclaude = \"{}\"\n\
                 [profile.p]\nrepos = [{{ github = \"org\" }}{named}]\n{profile}",
                dir.path().join("github").display(),
                script.display()
            ),
            Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();
        let mut request = queued(0).request;
        request.head_sha.clone_from(&second);
        request.base_sha.clone_from(&base);
        let mut store = Store::open_in_memory().unwrap();
        let snapshot = sanic_core::pr::PrSnapshot {
            stack: None,
            key: request.key.clone(),
            title: "t".into(),
            body: String::new(),
            url: request.key.url(),
            author: "alice".into(),
            head_sha: second.clone(),
            base_sha: base.clone(),
            is_draft: false,
            review_requested: true,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![],
            files: None,
            updated_at: None,
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            in_progress: None,
            last_push: None,
            threads_complete: false,
            listed_author: false,
        };
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        store
            .record_check(
                &snapshot.key,
                &snapshot.base_sha,
                &snapshot.head_sha,
                Ok(&[]),
            )
            .unwrap();
        let mut earlier = request.clone();
        earlier.head_sha.clone_from(&first);
        earlier.profile = reviewed_under.into();
        let source = store.queue_review(&earlier).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        let original = ReviewResult {
            summary: "Original.".into(),
            summary_note: None,
            verdict: sanic_core::run::Verdict::Comment,
            comments: vec![sanic_core::run::DraftComment {
                comment: sanic_core::run::InlineComment {
                    path: "lib.rs".into(),
                    line: 1,
                    start_line: None,
                    side: sanic_core::run::Side::Right,
                    body: "On the old line.".into(),
                    severity: sanic_core::run::Severity::Nit,
                    confidence: sanic_core::run::Confidence::High,
                    note: None,
                },
                unanchored: false,
            }],
            session_id: Some("sess-0".into()),
            transcript_path: "t".into(),
            resumed_from: None,
        };
        store.finish_review(source.id, &original).unwrap();
        if let Some(given) = given {
            store.record_given(source.id, references, given).unwrap();
        }
        let source_comment = store.drafts(source.id).unwrap()[1].id;
        store
            .set_draft_status(source_comment, sanic_store::DraftStatus::Accepted)
            .unwrap();
        request.trigger = ReviewTrigger::Push { from_sha: first };
        request.profile = queued_under.into();
        let run = store.queue_review(&request).unwrap().unwrap();
        let nothing = sanic_core::hold::Shown::default();
        assert!(store.start_past(&run, &nothing).unwrap());
        let store = Arc::new(Mutex::new(store));

        let data = dir.path().join("data");
        let mut worker = Worker::new(&data, Arc::clone(&store), &config, "me");
        worker.asking = BRIEFLY;
        let worker = Arc::new(worker);
        worker.set_visibilities(visible);
        before(dir.path(), &worker, source.id);
        let (runs, runs_rx) = mpsc::unbounded_channel();
        runs.send(by_hand(&run)).unwrap();
        drop(runs);
        tokio::time::timeout(std::time::Duration::from_secs(20), worker.work(runs_rx))
            .await
            .unwrap();
        Pushed {
            dir,
            store,
            fake,
            source: source.id,
            run: run.id,
            source_comment,
        }
    }

    /// A fake `claude` in `fake` that answers `none` with no comments,
    /// and says the session is gone when resuming one, if `gone`.
    fn resuming_fake(fake: &Path, resumed: Option<&serde_json::Value>) -> PathBuf {
        std::fs::create_dir(fake).unwrap();
        let answering = |output: &serde_json::Value| {
            serde_json::json!({
                "type": "result", "subtype": "success", "is_error": false, "num_turns": 2,
                "session_id": "sess-1", "structured_output": output
            })
        };
        let answer = answering(&nothing_new());
        let missing = serde_json::json!({
            "type": "result", "subtype": "error_during_execution", "is_error": true,
            "num_turns": 0, "errors": ["No conversation found with session ID: sess-0"]
        });
        let resumed = resumed.map_or(missing, answering);
        std::fs::write(fake.join("answer.jsonl"), format!("{answer}\n")).unwrap();
        std::fs::write(fake.join("resumed.jsonl"), format!("{resumed}\n")).unwrap();
        let script = fake.join("claude");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nd='{}'\ncat > \"$d/stdin.$$\"\n\
                 printf '%s\\n' \"$@\" > \"$d/started\"\npwd > \"$d/cwd\"\n\
                 case \" $* \" in *\" --resume \"*) printf '%s\\n' \"$@\" > \"$d/args\"; \
                 cat \"$d/resumed.jsonl\";; *) cat \"$d/answer.jsonl\";; esac\n",
                fake.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        script
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_with_no_update_can_dismiss_a_stale_summary() {
        let answer = serde_json::json!({
            "summary": "Only a rebase.", "suggested_verdict": "none", "comments": [],
            "dismiss": [{ "id": 1, "reason": "The concern it describes was resolved." }]
        });
        let pushed = review_a_push(Some(&answer), "").await;
        let store = pushed.store.lock().unwrap();
        let drafts = store.draft_rows(pushed.run).unwrap();
        let states: Vec<(&str, &str, Option<&str>)> = drafts
            .iter()
            .map(|d| (d.body(), d.status.as_str(), d.obsolete.as_deref()))
            .collect();
        assert_eq!(
            states,
            [
                (
                    "Original.",
                    "dismissed",
                    Some("The concern it describes was resolved.")
                ),
                ("On the old line.", "accepted", None),
            ]
        );
        let runs = store.review_runs(&queued(0).request.key).unwrap();
        assert_eq!(runs[0].no_update.as_deref(), Some("Only a rebase."));
        let sent = briefs(&pushed.fake);
        assert!(sent.contains("list it in `dismiss`"), "{sent}");
    }

    /// A resumed review of a profile with a procedure check records the
    /// check. Run on its own thread and runtime, so a store deadlock fails
    /// the test instead of hanging the process.
    #[test]
    fn a_resumed_review_with_a_procedure_check_is_recorded() {
        let answer = serde_json::json!({
            "summary": "One nit.", "suggested_verdict": "comment",
            "comments": [{ "path": "lib.rs", "line": 1, "side": "RIGHT", "body": "A new nit.",
                           "severity": "nit", "confidence": "high" }],
            "run_report": [{ "skill": "code-review", "status": "failed", "reason": "no diff" }]
        });
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let seen = runtime.block_on(async {
                let pushed = review_a_push(
                    Some(&answer),
                    "tools = [\"Read\", \"Grep\", \"Glob\", \"Skill\"]\n\
                     finders = [\"code-review\"]\n",
                )
                .await;
                let store = pushed.store.lock().unwrap();
                let status = store.run(pushed.run).unwrap().unwrap().status;
                let bodies: Vec<String> = store
                    .drafts(pushed.run)
                    .unwrap()
                    .into_iter()
                    .map(|d| d.body)
                    .collect();
                let runs = store.review_runs(&queued(0).request.key).unwrap();
                let check = runs
                    .iter()
                    .find(|r| r.id == pushed.run)
                    .and_then(|r| r.procedure_check.clone());
                let args = std::fs::read_to_string(pushed.fake.join("args")).unwrap();
                (status, bodies, check, args)
            });
            // Left to leak with the runtime if the scenario never got here.
            let _ = done.send(seen);
        });
        let (status, bodies, check, args) = result
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the review didn't finish: the store lock deadlocked");
        assert_eq!(status, "succeeded");
        assert_eq!(bodies, ["One nit.", "A new nit."]);
        assert!(args.contains("--resume\nsess-0"), "{args}");
        let check = check.expect("the procedure check wasn't recorded");
        assert_eq!(check.attempts, 1);
        assert_eq!(check.misses, ["`code-review` failed: no diff"]);
        assert_eq!(check.report.len(), 1);
    }

    /// A resumed review's answer when nothing changed.
    fn nothing_new() -> serde_json::Value {
        serde_json::json!({ "summary": "fine", "suggested_verdict": "none", "comments": [] })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_review_keeps_an_accepted_draft_it_reissues_accepted() {
        let reissued = |based_on: i64| {
            serde_json::json!({
                "summary": "Still one thing.", "suggested_verdict": "comment",
                "comments": [
                    { "path": "lib.rs", "line": 1, "side": "RIGHT", "body": "On the old line.",
                      "severity": "nit", "confidence": "high", "based_on": based_on },
                    { "path": "lib.rs", "line": 1, "side": "RIGHT", "body": "Something new.",
                      "severity": "nit", "confidence": "high" }
                ]
            })
        };
        // The source's drafts are 1 and 2, the comment accepted.
        let pushed = review_a_push(Some(&reissued(2)), "").await;
        let store = pushed.store.lock().unwrap();
        assert_eq!(pushed.source_comment, 2);
        let drafts = store.drafts(pushed.run).unwrap();
        let kept: Vec<(&str, &str, Option<i64>)> = drafts
            .iter()
            .map(|d| (d.body.as_str(), d.status.as_str(), d.based_on))
            .collect();
        assert_eq!(
            kept,
            [
                ("Still one thing.", "pending", None),
                ("On the old line.", "accepted", Some(2)),
                ("Something new.", "pending", None),
            ]
        );
        let runs = store.review_runs(&queued(0).request.key).unwrap();
        assert_eq!(runs[0].no_update, None);
    }

    /// Every brief the fake `claude` in `fake` was sent.
    fn briefs(fake: &Path) -> String {
        std::fs::read_dir(fake)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().contains("stdin."))
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect()
    }

    /// A fake `claude` in `fake` that hangs until killed when briefed on
    /// `head`, and answers on any other.
    fn hangs_on(fake: &Path, head: &str) -> PathBuf {
        std::fs::create_dir(fake).unwrap();
        let answer = serde_json::json!({
            "type": "result", "subtype": "success", "is_error": false,
            "structured_output": {
                "summary": "fine", "suggested_verdict": "none", "comments": []
            }
        });
        std::fs::write(fake.join("answer.jsonl"), format!("{answer}\n")).unwrap();
        let script = fake.join("claude");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nd='{}'\ncat > \"$d/stdin.$$\"\n\
                 if grep -q {head} \"$d/stdin.$$\"; then touch \"$d/started\"; exec sleep 30; fi\n\
                 cat \"$d/answer.jsonl\"\n",
                fake.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        script
    }

    /// Sends the review of the first head `sends` times, then queues the
    /// second head once the first is under way, and checks it stopped the
    /// first.
    #[allow(
        clippy::too_many_lines,
        reason = "a full PR snapshot literal, then the scenario"
    )]
    async fn newer_head_stops_older(sends: usize, max_concurrent: usize) {
        let dir = tempfile::TempDir::new().unwrap();
        let (base, first, second) = pushed_twice(&dir.path().join("github"));
        let fake = dir.path().join("fake");
        let script = hangs_on(&fake, &first);
        let config = Config::parse(
            &format!(
                "[github]\ngit_url = \"{}\"\n\
                 [runner]\nclaude = \"{}\"\nmax_concurrent = {max_concurrent}\n\
                 [profile.p]\nrepos = [{{ github = \"org\" }}]\n",
                dir.path().join("github").display(),
                script.display()
            ),
            Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();

        let key = PrKey {
            repo: RepoName::new("org", "repo"),
            number: 7,
        };
        let mut store = Store::open_in_memory().unwrap();
        let snapshot = sanic_core::pr::PrSnapshot {
            last_push: None,
            stack: None,
            key: key.clone(),
            title: "t".into(),
            body: String::new(),
            url: key.url(),
            author: "alice".into(),
            head_sha: first.clone(),
            base_sha: base.clone(),
            is_draft: false,
            review_requested: true,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![],
            files: None,
            updated_at: None,
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            in_progress: Some(sanic_core::pr::InProgressReview {
                id: "PRR_1".into(),
                comments: vec![sanic_core::pr::InProgressComment {
                    id: "PRRC_1".into(),
                    path: "lib.rs".into(),
                    line: Some(1),
                    start_line: None,
                    outdated: false,
                    body: "My own pending comment.".into(),
                }],
            }),
            threads_complete: false,
            listed_author: false,
        };
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        for head in [&first, &second] {
            store.record_check(&key, &base, head, Ok(&[])).unwrap();
        }
        let store = Arc::new(Mutex::new(store));
        let request = |head: &str| sanic_core::run::ReviewRequest {
            key: key.clone(),
            author: "alice".into(),
            profile: "p".into(),
            head_sha: head.into(),
            base_sha: base.clone(),
            trigger: sanic_core::run::ReviewTrigger::Requested,
        };
        let queue = |head: &str| {
            let mut store = store.lock().unwrap();
            let run = store.queue_review_by_hand(&request(head), None);
            let run = run.unwrap().unwrap();
            let nothing = sanic_core::hold::Shown::default();
            assert!(store.start_past(&run, &nothing).unwrap());
            run
        };

        let data = dir.path().join("data");
        let worker = Arc::new(Worker::new(&data, Arc::clone(&store), &config, "me"));
        let (runs, runs_rx) = mpsc::unbounded_channel();
        let working = tokio::spawn(Arc::clone(&worker).work(runs_rx));
        let old = queue(&first);
        for _ in 0..sends {
            runs.send(by_hand(&old)).unwrap();
        }
        while !fake.join("started").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let new = queue(&second);
        runs.send(by_hand(&new)).unwrap();
        drop(runs);
        tokio::time::timeout(std::time::Duration::from_secs(20), working)
            .await
            .expect("the old review was not stopped")
            .unwrap();

        let store = store.lock().unwrap();
        assert_eq!(store.run(old.id).unwrap().unwrap().status, "superseded");
        assert!(store.drafts(old.id).unwrap().is_empty());
        assert!(!data.join(format!("worktrees/{}", old.id)).exists());
        assert_eq!(store.run(new.id).unwrap().unwrap().status, "succeeded");
        assert_eq!(store.drafts(new.id).unwrap()[0].body, "fine");
        // Its brief had your pending review, and the run says so.
        let runs = store.review_runs(&key).unwrap();
        assert_eq!(runs[0].id, new.id);
        assert_eq!(runs[0].in_progress_comments, Some(1));
        assert!(briefs(&fake).contains("My own pending comment."));
    }

    /// The fixture PR at `head`, with one thread of `comments`, bodies and
    /// all.
    pub(crate) fn gated_pr(head: &str, comments: &[&str]) -> PrSnapshot {
        let key = queued(0).request.key;
        PrSnapshot {
            stack: None,
            url: key.url(),
            key,
            title: "t".into(),
            body: String::new(),
            author: "alice".into(),
            head_sha: head.into(),
            base_sha: "b1".into(),
            is_draft: false,
            review_requested: true,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![sanic_core::pr::Thread {
                id: "t1".into(),
                path: None,
                line: None,
                resolved: false,
                diff_hunk: None,
                place: sanic_core::pr::Placement::default(),
                comments: comments
                    .iter()
                    .map(|&id| sanic_core::pr::Comment {
                        id: id.into(),
                        author: "bob".into(),
                        body: String::new(),
                        created_at: "2026-01-01T00:00:00Z".into(),
                        url: None,
                        by_bot: false,
                        reacted_at: None,
                        published_at: None,
                        reactions: vec![],
                        edited_at: None,
                        body_state: sanic_core::pr::BodyState::Current,
                    })
                    .collect(),
                first_id: None,
                complete: false,
            }],
            files: None,
            updated_at: None,
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            in_progress: None,
            last_push: None,
            threads_complete: false,
            listed_author: false,
        }
    }

    /// The poller's side of the gate, as the test plays it.
    struct Poller {
        summaries: mpsc::UnboundedReceiver<crate::gate::SummaryAsk>,
        details: mpsc::UnboundedReceiver<PrKey>,
        written: tokio::sync::watch::Sender<u64>,
        replaced: mpsc::UnboundedReceiver<Replace>,
        waits: Arc<tokio::sync::watch::Sender<HashMap<i64, RunWait>>>,
    }

    /// A worker on a store holding the fixture PR at `h1`, its comments
    /// `comments` known only by a summary, with a gate the returned
    /// [`Poller`] answers; and a run of it queued by hand or not.
    fn gated(
        by_hand: bool,
        comments: &[&str],
    ) -> (Arc<Worker>, Arc<Mutex<Store>>, QueuedRun, Poller) {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_summary(&gated_pr("h1", comments), "me", "p", &[])
            .unwrap();
        let request = queued(0).request;
        let run = if by_hand {
            store.queue_review_by_hand(&request, None).unwrap().unwrap()
        } else {
            store.queue_review(&request).unwrap().unwrap()
        };
        store
            .record_check(&request.key, "b1", "h1", Ok(&[]))
            .unwrap();
        if by_hand {
            let nothing = sanic_core::hold::Shown::default();
            assert!(store.start_past(&run, &nothing).unwrap());
        }
        let store = Arc::new(Mutex::new(store));
        let worker = Arc::new(Worker::new(
            Path::new("/data"),
            Arc::clone(&store),
            &config(1, "p"),
            "me",
        ));
        let (summaries, summaries_rx) = mpsc::unbounded_channel();
        let (details, details_rx) = mpsc::unbounded_channel();
        let (written, written_rx) = tokio::sync::watch::channel(0);
        let (replace, replaced) = mpsc::unbounded_channel();
        let waits = Arc::new(tokio::sync::watch::Sender::new(HashMap::new()));
        worker.set_gate(Gate {
            summaries,
            details,
            written: written_rx,
            replace,
            waits: Arc::clone(&waits),
        });
        let run = QueuedRun {
            id: run.id,
            ..queued(run.id)
        };
        let poller = Poller {
            summaries: summaries_rx,
            details: details_rx,
            written,
            replaced,
            waits,
        };
        (worker, store, run, poller)
    }

    /// Answers the next asked summary as `summarized`, having stored
    /// `then` first.
    async fn summarize(
        poller: &mut Poller,
        then: impl FnOnce(),
        summarized: crate::gate::Summarized,
    ) {
        let (_, reply) = poller.summaries.recv().await.unwrap();
        then();
        reply.send(summarized).unwrap();
    }

    const FETCHED: crate::gate::Summarized = crate::gate::Summarized {
        fetched: true,
        pushed: false,
    };

    #[test]
    fn what_a_run_downloaded_is_kept_once_its_over() {
        let (worker, store, run, _) = gated(false, &[]);
        let what = |name| What::branch(&RepoName::new("quodlibetor", name));
        worker.downloads.begin_run(run.id);
        worker.downloads.need(run.id, &what("rings"), false);
        worker.downloads.need(run.id, &what("tails"), false);
        let without = Got::Without {
            why: "it broke".into(),
            older: false,
        };
        worker
            .downloads
            .got(run.id, &what("rings"), false, without.clone());
        worker.keep_downloads(&run);
        let kept = store.lock().unwrap().run_downloads(run.id).unwrap();
        let kept: Vec<_> = kept.into_iter().map(Line::from).collect();
        assert_eq!(kept.len(), 1, "one that was never waited for says nothing");
        assert_eq!((&kept[0].what, &kept[0].got), (&what("rings"), &without));
    }

    #[tokio::test]
    async fn the_gate_goes_on_at_the_same_head_and_reads_the_pr_once_asked() {
        let (worker, _store, run, mut poller) = gated(false, &[]);
        let stop = Stopper::default();
        let (ctx, ()) = tokio::join!(
            worker.gated_context(&run, &stop),
            summarize(&mut poller, || {}, FETCHED)
        );
        assert!(ctx.unwrap().is_some());
        assert!(stop.reason().is_none());
        assert!(poller.replaced.try_recv().is_err());
        assert!(poller.details.try_recv().is_err(), "nothing to wait for");
    }

    /// Its warning said only that the check failed. Made again as the run waits
    /// for its PR, that finds what you weren't shown.
    #[tokio::test]
    async fn a_run_waiting_to_begin_goes_back_for_what_you_werent_shown() {
        let (worker, store, run, _poller) = gated(true, &[]);
        let key = &run.request.key;
        assert!(store.lock().unwrap().claim_run(run.id).unwrap());
        let stop = Stopper::default();
        assert!(!worker.sent_back(&run, &stop).unwrap());
        let found = [sanic_core::hold::Finding::Path(".claude/x.md".into())];
        let check = Ok(&found[..]);
        let recorded = store.lock().unwrap().record_check(key, "b1", "h1", check);
        recorded.unwrap();
        assert!(worker.sent_back(&run, &stop).unwrap());
        assert_eq!(stop.reason(), Some(Stop::Recheck));
    }

    /// Its checkout is removed first, which takes a while with a large one.
    #[tokio::test]
    async fn a_cancel_wins_over_sending_a_run_back() {
        for why in [Stop::Recheck, Stop::ProfileMoved] {
            let (worker, store, run, mut poller) = gated(true, &[]);
            assert!(store.lock().unwrap().claim_run(run.id).unwrap());
            let stop = worker.start(&run).unwrap();
            assert!(stop.stop(why));
            assert!(worker.cancel(run.id));
            assert!(!stop.stop(why), "nothing overrides the cancel");
            worker.send_back(&run, &stop, why).unwrap();
            let status = store.lock().unwrap().run(run.id).unwrap().unwrap().status;
            assert_eq!(status, "cancelled", "{why:?}");
            assert!(poller.replaced.try_recv().is_err(), "{why:?}");
            assert!(!worker.cancel(run.id), "it isn't registered any more");
        }
        // One that's over anyway, or stops with everything else, stays so.
        for why in [Stop::NewerHead, Stop::HeadMoved, Stop::Shutdown] {
            let stop = Stopper::default();
            stop.stop(why);
            assert!(!stop.stop(Stop::Cancelled));
            assert_eq!(stop.reason(), Some(why));
        }
    }

    /// Cancels while a run is on its way back, whichever gets to it first, always
    /// leave it cancelled.
    #[tokio::test]
    async fn a_cancel_as_a_run_is_sent_back_is_never_lost() {
        let (worker, store, run, _poller) = gated(true, &[]);
        for _ in 0..1000 {
            {
                let store = store.lock().unwrap();
                store.requeue_run(run.id).unwrap();
                assert!(store.claim_run(run.id).unwrap());
            }
            let stop = worker.start(&run).unwrap();
            stop.stop(Stop::Recheck);
            std::thread::scope(|threads| {
                threads.spawn(|| worker.send_back(&run, &stop, Stop::Recheck).unwrap());
                threads.spawn(|| crate::serve::cancel_run(&store, &worker, run.id).unwrap());
            });
            let status = store.lock().unwrap().run(run.id).unwrap().unwrap().status;
            assert_eq!(status, "cancelled");
        }
    }

    /// Queued again, it would be held beside the review of the newer head, and
    /// nothing would drop it.
    #[tokio::test]
    async fn a_run_sent_back_once_its_pr_moved_is_superseded_and_replaced() {
        for (by_hand, coming) in [(true, false), (true, true), (false, false), (false, true)] {
            let (worker, store, run, mut poller) = gated(by_hand, &[]);
            let key = &run.request.key;
            {
                let mut store = store.lock().unwrap();
                assert!(store.claim_run(run.id).unwrap());
                store
                    .record_summary(&gated_pr("h2", &[]), "me", "p", &[])
                    .unwrap();
                if coming {
                    let newer = store.review_request(key).unwrap().unwrap();
                    assert!(store.queue_review(&newer).unwrap().is_some());
                }
            }
            let stop = Stopper::default();
            stop.stop(Stop::Recheck);
            worker.record(&run, &stop, Ok(None)).unwrap();
            let runs = store.lock().unwrap().review_runs(key).unwrap();
            let ended = runs.iter().find(|r| r.id == run.id).unwrap();
            assert_eq!(ended.status, "superseded", "{by_hand} {coming}");
            let expected = match (by_hand, coming) {
                (true, _) => Some(Replace::ByHand {
                    key: key.clone(),
                    effort: None,
                }),
                (false, false) => Some(Replace::Automatic(key.clone())),
                (false, true) => None,
            };
            let replaced = poller.replaced.try_recv().ok();
            assert_eq!(replaced, expected, "{by_hand} {coming}");
        }
    }

    /// The review in its place has the effort the run was given, and none that's
    /// only its PR's, which it would then keep when you change that.
    #[tokio::test]
    async fn a_moved_runs_replacement_gets_only_its_own_effort() {
        use sanic_core::config::Effort;
        for own in [None, Some(Effort::Low)] {
            for at_the_gate in [false, true] {
                let (worker, store, run, mut poller) = gated(true, &[]);
                let key = &run.request.key;
                {
                    let store = store.lock().unwrap();
                    if let Some(own) = own {
                        assert!(store.set_effort(run.id, own).unwrap());
                    }
                    assert!(store.claim_run(run.id).unwrap());
                    store.set_pr_effort(key, Some(Effort::High)).unwrap();
                }
                let moves = || {
                    let mut store = store.lock().unwrap();
                    let moved = gated_pr("h2", &[]);
                    store.record_summary(&moved, "me", "p", &[]).unwrap();
                };
                let stop = Stopper::default();
                if at_the_gate {
                    let gated = worker.gated_context(&run, &stop);
                    let (ctx, ()) = tokio::join!(gated, summarize(&mut poller, moves, FETCHED));
                    assert!(ctx.unwrap().is_none());
                } else {
                    moves();
                    stop.stop(Stop::Recheck);
                    worker.record(&run, &stop, Ok(None)).unwrap();
                }
                let expected = Replace::ByHand {
                    key: key.clone(),
                    effort: own,
                };
                let replaced = poller.replaced.try_recv().unwrap();
                assert_eq!(replaced, expected, "at the gate: {at_the_gate}");
            }
        }
    }

    /// A run of a PR that moved while it waited is superseded; one you
    /// started is replaced at the new head through Review now, and an
    /// automatic one as intake queues it, unless a `Push` already queued
    /// the new head's review.
    #[tokio::test]
    async fn the_gate_supersedes_a_run_of_a_moved_pr_and_replaces_it() {
        for (by_hand, pushed) in [(true, false), (true, true), (false, false), (false, true)] {
            let (worker, store, run, mut poller) = gated(by_hand, &[]);
            let stop = Stopper::default();
            let moved = || {
                store
                    .lock()
                    .unwrap()
                    .record_summary(&gated_pr("h2", &[]), "me", "p", &[])
                    .unwrap();
            };
            let summarized = crate::gate::Summarized {
                fetched: true,
                pushed,
            };
            let (ctx, ()) = tokio::join!(
                worker.gated_context(&run, &stop),
                summarize(&mut poller, moved, summarized)
            );
            assert!(ctx.unwrap().is_none(), "{by_hand} {pushed}");
            assert_eq!(stop.reason(), Some(Stop::HeadMoved));
            let replaced = poller.replaced.try_recv().ok();
            let expected = match (by_hand, pushed) {
                (true, _) => Some(Replace::ByHand {
                    key: run.request.key.clone(),
                    effort: None,
                }),
                (false, false) => Some(Replace::Automatic(run.request.key.clone())),
                (false, true) => None,
            };
            assert_eq!(replaced, expected, "{by_hand} {pushed}");
        }
    }

    /// Through the whole run: a run the gate supersedes is recorded
    /// `superseded`, with no drafts, and its replacement queued.
    #[tokio::test]
    async fn a_run_of_a_moved_pr_is_recorded_superseded() {
        let (worker, store, run, mut poller) = gated(true, &[]);
        assert!(store.lock().unwrap().claim_run(run.id).unwrap());
        let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
        let moved = || {
            store
                .lock()
                .unwrap()
                .record_summary(&gated_pr("h2", &[]), "me", "p", &[])
                .unwrap();
        };
        let executing =
            Arc::clone(&worker).execute(run.clone(), Arc::new(Stopper::default()), permit);
        tokio::join!(executing, summarize(&mut poller, moved, FETCHED));
        let store = store.lock().unwrap();
        let recorded = store.review_runs(&run.request.key).unwrap();
        let ended = recorded.iter().find(|r| r.id == run.id).unwrap();
        assert_eq!(ended.status, "superseded");
        assert!(store.draft_rows(run.id).unwrap().is_empty());
        assert!(matches!(
            poller.replaced.try_recv(),
            Ok(Replace::ByHand { .. })
        ));
    }

    /// Moves the fixture PR to profile `q`, at the same head.
    fn to_q(store: &Mutex<Store>) {
        store
            .lock()
            .unwrap()
            .record_summary(&gated_pr("h1", &[]), "me", "q", &[])
            .unwrap();
    }

    /// An automatic run of a PR the gate finds under another profile goes
    /// back through intake, whose skips and holds are the new profile's,
    /// and only once it's superseded, since it's of the same head.
    #[tokio::test]
    async fn an_automatic_run_of_a_pr_under_another_profile_goes_back_to_intake() {
        let (worker, store, run, mut poller) = gated(false, &[]);
        assert!(store.lock().unwrap().claim_run(run.id).unwrap());
        let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
        let executing =
            Arc::clone(&worker).execute(run.clone(), Arc::new(Stopper::default()), permit);
        tokio::join!(executing, summarize(&mut poller, || to_q(&store), FETCHED));
        let key = &run.request.key;
        assert_eq!(
            poller.replaced.try_recv().unwrap(),
            Replace::Automatic(key.clone())
        );
        let mut store = store.lock().unwrap();
        assert_eq!(store.run(run.id).unwrap().unwrap().status, "superseded");
        let request = store.review_request(key).unwrap().unwrap();
        let again = store.queue_review(&request).unwrap().unwrap();
        assert_eq!(again.request.profile, "q");
        // Held under `q` alone, it waits.
        assert!(store.claim_next(|p, _| p == "q").unwrap().is_none());
    }

    /// An automatic run you asked for while it waited, at an effort, is yours
    /// when its PR changes profile: it goes on under the new one, at that
    /// effort.
    #[tokio::test]
    async fn a_run_asked_for_while_queued_goes_on_under_the_new_profile() {
        let (worker, store, run, mut poller) = gated(false, &[]);
        {
            let store = store.lock().unwrap();
            let high = sanic_core::config::Effort::High;
            assert!(store.set_effort(run.id, high).unwrap());
            assert!(store.mark_by_hand(run.id).unwrap());
            assert!(store.claim_run(run.id).unwrap());
        }
        to_q(&store);
        let stop = Stopper::default();
        let current = worker.under_current_profile(&run, &stop).unwrap().unwrap();
        assert_eq!(current.id, run.id);
        assert_eq!(current.request.profile, "q");
        assert_eq!(stop.reason(), None);
        assert!(poller.replaced.try_recv().is_err());
        let store = store.lock().unwrap();
        let high = sanic_core::config::Effort::High;
        assert_eq!(store.run_effort(run.id).unwrap(), Some(high));
    }

    /// A regeneration queued before its PR changed profile fails when it
    /// starts, with no drafts.
    #[tokio::test]
    async fn a_regeneration_whose_pr_changed_profile_while_queued_fails() {
        let (worker, store, run, mut poller) = gated(false, &[]);
        let regeneration = {
            let mut store = store.lock().unwrap();
            store.claim_run(run.id).unwrap();
            let result = ReviewResult {
                summary: "s".into(),
                summary_note: None,
                verdict: sanic_core::run::Verdict::None,
                comments: vec![],
                session_id: Some("sess".into()),
                transcript_path: "t".into(),
                resumed_from: None,
            };
            store.finish_review(run.id, &result).unwrap();
            let sanic_store::Regeneration::Queued(regeneration) =
                store.queue_regeneration(run.id, "x", |_| false).unwrap()
            else {
                panic!("refused");
            };
            store.claim_run(regeneration.id).unwrap();
            *regeneration
        };
        let permit = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
        let executing =
            Arc::clone(&worker).execute(regeneration.clone(), Arc::new(Stopper::default()), permit);
        tokio::join!(executing, summarize(&mut poller, || to_q(&store), FETCHED));
        let store = store.lock().unwrap();
        let ended = store.run(regeneration.id).unwrap().unwrap();
        assert_eq!(ended.status, "failed");
        let error = ended.error.unwrap_or_default();
        assert!(error.contains("the PR is now under `q`"), "{error}");
        assert!(store.draft_rows(regeneration.id).unwrap().is_empty());
        assert!(poller.replaced.try_recv().is_err());
    }

    /// A cancel that lands before the gate supersedes the run keeps it
    /// cancelled, with nothing queued in its place.
    #[tokio::test]
    async fn a_run_cancelled_as_its_pr_moves_is_not_replaced() {
        let (worker, store, run, mut poller) = gated(true, &[]);
        let stop = Stopper::default();
        let moved = || {
            store
                .lock()
                .unwrap()
                .record_summary(&gated_pr("h2", &[]), "me", "p", &[])
                .unwrap();
            stop.stop(Stop::Cancelled);
        };
        let (ctx, ()) = tokio::join!(
            worker.gated_context(&run, &stop),
            summarize(&mut poller, moved, FETCHED)
        );
        assert!(ctx.unwrap().is_none());
        assert_eq!(stop.reason(), Some(Stop::Cancelled));
        assert!(poller.replaced.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_gate_lets_a_regeneration_go_on_and_fails_a_pr_gone_from_view() {
        let (worker, store, run, mut poller) = gated(false, &[]);
        let stop = Stopper::default();
        let regeneration = QueuedRun {
            revision: Some(sanic_core::run::Revision {
                source_run: run.id,
                revises: run.id,
                session_id: "s".into(),
                instruction: "shorter".into(),
                baseline: vec![],
                draft: None,
            }),
            ..run.clone()
        };
        let moved = || {
            store
                .lock()
                .unwrap()
                .record_summary(&gated_pr("h2", &[]), "me", "p", &[])
                .unwrap();
        };
        let (ctx, ()) = tokio::join!(
            worker.gated_context(&regeneration, &stop),
            summarize(&mut poller, moved, FETCHED)
        );
        assert!(ctx.unwrap().is_some());
        assert!(poller.replaced.try_recv().is_err());

        let gone = || {
            store
                .lock()
                .unwrap()
                .mark_closed(&run.request.key, ClosedAs::Gone, "me")
                .unwrap();
        };
        let (ctx, ()) = tokio::join!(
            worker.gated_context(&run, &stop),
            summarize(&mut poller, gone, FETCHED)
        );
        assert!(
            ctx.unwrap_err()
                .to_string()
                .contains("isn't visible to the token"),
        );
        assert!(stop.reason().is_none());
    }

    /// A summary that failed leaves the store as it was: the run goes on
    /// with it rather than waiting.
    #[tokio::test]
    async fn the_gate_reviews_as_stored_when_the_summary_fails() {
        let (worker, _store, run, mut poller) = gated(false, &[]);
        let stop = Stopper::default();
        let failed = crate::gate::Summarized {
            fetched: false,
            pushed: false,
        };
        let (ctx, ()) = tokio::join!(
            worker.gated_context(&run, &stop),
            summarize(&mut poller, || {}, failed)
        );
        assert!(ctx.unwrap().is_some());
    }

    /// With bodies not current, the gate asks for them and reads the PR
    /// only once each is in or its tries since the ask ran out; a stop
    /// ends the wait.
    #[tokio::test]
    async fn the_gate_waits_for_the_details_it_asked_for() {
        use sanic_core::pr::BodyFetch;
        use sanic_store::{BodyAnswer, MAX_BODY_TRIES, RetryAfter};

        let (worker, store, run, mut poller) = gated(false, &["c1", "c2"]);
        let stop = Stopper::default();
        let answer = |id: &str, fetch: BodyFetch| BodyAnswer {
            id: id.into(),
            want: "2026-01-01T00:00:00Z".into(),
            fetch,
        };
        let failed = || answer("c2", BodyFetch::Failed("FORBIDDEN".into()));
        let gate = worker.gated_context(&run, &stop);
        tokio::pin!(gate);
        let waits = Arc::clone(&poller.waits);
        let first = async {
            let fetching = || assert_eq!(waits.borrow().get(&run.id), Some(&RunWait::Pr));
            summarize(&mut poller, fetching, FETCHED).await;
            let asked = poller.details.recv().await.unwrap();
            assert_eq!(asked, run.request.key);
            assert_eq!(
                poller.waits.borrow().get(&run.id),
                Some(&RunWait::Comments),
                "its strip says what it waits for"
            );
            let body = BodyFetch::Body {
                body: "hi".into(),
                edited_at: None,
            };
            store
                .lock()
                .unwrap()
                .record_bodies(&[answer("c1", body), failed()], &[], RetryAfter::Asked)
                .unwrap();
            poller.written.send_modify(|n| *n += 1);
        };
        tokio::select! {
            _ = &mut gate => panic!("the gate went on before the details came"),
            () = first => {}
        }
        // c2 has tries left: still waiting.
        let waiting = tokio::time::timeout(Duration::from_millis(50), &mut gate).await;
        assert!(waiting.is_err(), "c2 still had tries left");
        for _ in 1..MAX_BODY_TRIES {
            store
                .lock()
                .unwrap()
                .record_bodies(&[failed()], &[], RetryAfter::Asked)
                .unwrap();
        }
        poller.written.send_modify(|n| *n += 1);
        let ctx = gate.await;
        let ctx = ctx.unwrap().unwrap();
        assert!(poller.waits.borrow().is_empty(), "done waiting");
        let states: Vec<_> = ctx.threads[0]
            .comments
            .iter()
            .map(|c| (c.id.as_str(), c.body_state))
            .collect();
        assert_eq!(
            states,
            [
                ("c1", sanic_core::pr::BodyState::Current),
                ("c2", sanic_core::pr::BodyState::Missing)
            ]
        );

        // Asked again, nothing answers; the stop ends the wait.
        let (worker, _store, run, mut poller) = gated(false, &["c1"]);
        let stop = Stopper::default();
        let play = async {
            summarize(&mut poller, || {}, FETCHED).await;
            poller.details.recv().await.unwrap();
            stop.stop(Stop::Cancelled);
        };
        let (ctx, ()) = tokio::join!(worker.gated_context(&run, &stop), play);
        assert!(ctx.unwrap().is_none());
    }
}
