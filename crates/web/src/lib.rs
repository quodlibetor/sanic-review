//! Dashboard server; the only caller of GitHub write paths.
//!
//! Server-rendered HTML with htmx, all assets embedded. It binds to
//! `127.0.0.1` only. Every request's `Host` must name the loopback
//! interface, and every state-changing request must carry the process's
//! CSRF token and come from the dashboard's own origin; see [`guard`].
//!
//! GitHub is written to in exactly one place: the submit handler, after
//! you've seen the exact requests and pressed Confirm.

mod assets;
mod batch;
mod cells;
mod chat;
mod context;
mod diff;
mod downloads;
mod errors;
mod files;
mod filter;
mod groups;
mod guard;
mod head_diff;
mod highlight;
mod hold;
mod ignore;
mod index;
mod intake;
mod labels;
mod links;
mod live;
mod local;
mod markdown;
mod notify;
mod output;
mod page;
mod paste;
mod pr;
mod queue;
mod regenerate;
mod review_any;
mod review_now;
mod row_groups;
mod run_files;
mod settings;
mod slack;
mod status;
mod strip;
mod submit;
mod sync;
#[cfg(test)]
mod tests;
mod threads;
mod tool_outputs;
mod transcript;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Router, middleware,
    routing::{get, post},
};
use color_eyre::eyre::{self, Result, WrapErr};
use maud::Markup;
use sanic_core::{
    authors::PreferredAuthors,
    clock::{Clock, RecencyWindow, WindowChoice},
    config::{Config, SlackEmoji, Unloadable},
    hold::Shown,
    label::LabelName,
    local::Locals,
    manual::ManualReviews,
    pr::PrKey,
    repo::RepoName,
    skip::SkipRules,
};
use sanic_github::Client;
use sanic_runner::{downloads::Lines, mirror::Mirrors, outputs::Outputs, review::RunSettings};
use sanic_store::{Cancelled, Refusal, Store};
use tokio::sync::watch;
use tracing::info;

pub use crate::batch::{
    Held, INTAKE_LIMIT, Intake, IntakeRefusal, Intaken, MAX_INTAKE_PRS, Outcome, Preview,
    PreviewRow, Previewed, Sibling, other_kind_words,
};
use crate::guard::Csrf;
pub use crate::links::source_url;
pub use crate::live::Watches;
pub use crate::row_groups::added_words;

/// What a running review waits for before its agent starts, as its PR
/// is fetched first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunWait {
    /// The PR from GitHub, to see whether it moved; a rate limit's pause
    /// holds this.
    Pr,
    /// The latest text of the PR's comments.
    Comments,
    /// Which repositories are public, after GitHub couldn't be asked.
    Visibility,
    /// The repositories its agent gets beside the PR; its log shows how far
    /// each is.
    Repositories,
}

impl RunWait {
    /// What a running review's strip says while it waits.
    #[must_use]
    pub fn words(self) -> &'static str {
        match self {
            Self::Pr => "waiting for GitHub",
            Self::Comments => "waiting for comments",
            Self::Visibility => "waiting for GitHub to say which repositories are public",
            Self::Repositories => "getting the repositories its agent reads",
        }
    }
}

/// What adding a PR by URL came to; see [`Control::track`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tracked {
    /// It's stored, with its `.claude` check made or still running, and
    /// pinned unless it's your own.
    Stored,
    /// Closed, merged, gone, or not visible to the token.
    NotOpen,
    /// No profile in the config covers its repository.
    NoProfile,
    /// [`sanic_store::MAX_PINNED`] PRs are pinned already.
    Full,
    /// GitHub rate limits the token for this long.
    RateLimited(Duration),
}

/// What asking for a sync came to; see [`Control::sync`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAsk {
    /// One starts now.
    Started,
    /// Not forced, and a sync started this long ago, within
    /// `poll.min_refresh_secs`.
    Recent(Duration),
    /// One is under way or about to start. `again`: a forced ask has
    /// another run right after the one under way, since what you just did
    /// may have landed after its searches. A forced ask of one not yet
    /// started only makes that one forced.
    Running { again: bool },
    /// What's left of the token's rate limit is kept for the timed syncs
    /// until it resets, this long from now.
    Budget(Duration),
    /// A rate limit pauses polling for this long; nothing is queued.
    Paused(Duration),
}

impl SyncAsk {
    /// What it says, as a notice.
    #[must_use]
    pub fn words(self) -> String {
        match self {
            Self::Started => "syncing with GitHub…".into(),
            Self::Recent(age) => format!("synced {} ago", span(age)),
            Self::Running { again: true } => "already syncing; another sync follows it".into(),
            Self::Running { again: false } => "already syncing".into(),
            Self::Budget(left) => format!(
                "the rate limit is kept for the timed syncs; budget low for {}",
                span(left)
            ),
            Self::Paused(left) => format!("GitHub rate limit; paused for {}", span(left)),
        }
    }
}

/// Where syncing stands, for the top bar's Refresh now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStatus {
    /// None has finished since `serve` started.
    Never,
    Syncing,
    /// A rate limit pauses polling for this long.
    Paused(Duration),
    /// The last sync failed, for `why`, the error's gist; it stands until
    /// one finishes, through the syncs that retry it. `synced` is how long
    /// ago the last good one finished, if one has.
    Failed {
        why: String,
        synced: Option<Duration>,
    },
    /// Syncs because something is in front wait for the rate limit to
    /// reset then.
    BudgetLow(SystemTime),
    /// The last one finished this long ago.
    Synced(Duration),
}

impl SyncStatus {
    /// What the top bar and the TUI's status line say of it beside their
    /// counts, not only in their details, while syncing is held back or
    /// failing: a rate limit's pause, a low budget, or a failed sync.
    #[must_use]
    pub fn beside(&self) -> Option<String> {
        match self {
            Self::Paused(left) => Some(format!("paused for {}", span(*left))),
            Self::BudgetLow(_) => Some("budget low".into()),
            Self::Failed { .. } => Some("sync failed".into()),
            Self::Never | Self::Syncing | Self::Synced(_) => None,
        }
    }

    /// Whether it's a failed sync, which is worse than syncing held back.
    #[must_use]
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    /// How long ago the last good sync finished, if one has and it's known.
    #[must_use]
    pub fn synced(&self) -> Option<Duration> {
        match self {
            Self::Synced(ago) => Some(*ago),
            Self::Failed { synced, .. } => *synced,
            _ => None,
        }
    }

    /// What it says in a terminal, where a low budget's reset is how long
    /// from `now` it is, so no time zone comes into it.
    #[must_use]
    pub fn words(&self, now: SystemTime) -> String {
        match self {
            Self::Never => "not synced yet".into(),
            Self::Syncing => "syncing…".into(),
            Self::Paused(left) => format!("paused for {}", span(*left)),
            Self::Failed { why, synced } => match synced {
                Some(ago) => format!("sync failed: {why} · {}", synced_words(*ago)),
                None => format!("sync failed: {why}"),
            },
            Self::BudgetLow(until) => format!(
                "budget low for {}",
                span(until.duration_since(now).unwrap_or_default())
            ),
            Self::Synced(ago) => synced_words(*ago),
        }
    }
}

/// "synced 3m ago", or "synced just now" within the minute.
pub(crate) fn synced_words(ago: Duration) -> String {
    if ago < Duration::from_mins(1) {
        "synced just now".into()
    } else {
        format!("synced {} ago", span(ago))
    }
}

/// `d` in its largest unit, e.g. `40s`, `12m` or `2h`.
pub(crate) fn span(d: Duration) -> String {
    let secs = d.as_secs().max(1);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h", secs / 3600),
    }
}

/// What `serve` does on the dashboard's behalf, as it does for the TUI.
/// Archiving needs no help: the dashboard writes the store itself, as
/// `sanic-review archive` does.
pub trait Control: Send + Sync {
    /// Start a review of `key` now: its held run, or a full review of its
    /// head as last polled. It isn't started if it's held for more of
    /// `.claude` than you were `shown`.
    fn review_now(&self, key: PrKey, shown: Shown);

    /// Review all left's version of [`Control::review_now`], with the same
    /// decision. A head still being checked for `.claude` changes starts
    /// once that finds nothing; a head whose check found something or failed
    /// isn't started, but stays queued and held. Never posts.
    fn review_when_checked(&self, key: PrKey);

    /// Turns `runner.manual_reviews` on or off in the config file, as the
    /// TUI's `m` does; `serve` picks it up by reloading, and turning it
    /// off starts the reviews it held. `false` if the file already says
    /// so. A file that doesn't load as `serve` loads it is left alone, and
    /// [`Unloadable`] says why.
    fn set_manual_reviews(&self, on: bool) -> Result<Result<bool, Unloadable>>;

    /// Turns `dashboard.confirm_local_actions` on or off in the config
    /// file, as [`Control::set_manual_reviews`] does for its key; `serve`
    /// picks it up by reloading. `false` if the file already says so. A
    /// file that doesn't load is left alone, and [`Unloadable`] says why.
    fn set_confirm_local_actions(&self, on: bool) -> Result<Result<bool, Unloadable>>;

    /// Adds a PR the lists don't have: fetches it from GitHub, stores it
    /// pinned, and checks its head for `.claude` changes, so its Review
    /// now card knows what it holds for. It queues and starts nothing. The
    /// check is bounded: if it's still running after a while this answers
    /// [`Tracked::Stored`] anyway, and the card says it's waiting.
    fn track(&self, key: PrKey) -> Pin<Box<dyn Future<Output = Result<Tracked>> + Send + '_>>;

    /// What pasting `keys` would do, one [`Outcome`] per PR, grouped by repo.
    /// A tracked, polled PR that isn't in a GitHub stack is read from the
    /// store; any other is fetched from GitHub, ahead of the reconcile's
    /// batch and paused by a rate limit. It writes nothing but the
    /// bookkeeping any fetch does, never posts, and queues and starts
    /// nothing. `keys` are deduplicated, and more than
    /// [`MAX_INTAKE_PRS`] is an error.
    fn intake_preview(
        &self,
        keys: Vec<PrKey>,
    ) -> Pin<Box<dyn Future<Output = Result<Previewed>> + Send + '_>>;

    /// Adds `keys` to the open label named `label`, creating it if there's
    /// none, and decides every PR again as the preview would. It fetches the
    /// PRs that need it first and writes nothing if that fails. It stores
    /// them (merged and closed ones too), moves those in another label,
    /// pins those that qualify under [`sanic_store::MAX_LABEL_PINNED`],
    /// closes labels left with only settled members, and then queues a
    /// review of each PR that needs one, bottom of a stack first, through
    /// the scheduler's rules. `source` says where the batch came from. It
    /// never posts, never starts a run or marks one as started by hand, and
    /// reviews stay under the manual reviews and `.claude` holds. More than
    /// [`MAX_INTAKE_PRS`] PRs, or none, is [`Intake::Refused`].
    fn intake(
        &self,
        keys: Vec<PrKey>,
        label: LabelName,
        source: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Intake>> + Send + '_>>;

    /// Asks for `key`'s comment bodies and hunks: first a summary of the
    /// PR, ahead of the poller's queue, unless one was fetched within
    /// `poll.min_refresh_secs`, so an edit or a comment since is caught
    /// too; then, at the front of the detail queue, the bodies that aren't
    /// current and the hunks it lacks, again on a short backoff until each
    /// body is current or has failed enough times.
    fn details(&self, key: PrKey);

    /// Whether an asked summary or detail fetch of `key` is queued or
    /// under way, which its page says as "refreshing…".
    fn detailing(&self, key: &PrKey) -> bool;

    /// What running review `run` waits for before its agent starts, if
    /// anything; see [`RunWait`].
    fn run_wait(&self, run: i64) -> Option<RunWait>;

    /// What run `run` waited for from GitHub, and how far each download is;
    /// `None` if that isn't in memory, as after a restart.
    fn downloads(&self, run: i64) -> Option<Lines>;

    /// Drops download `id`'s `attempt` for a new one, or if it failed starts it
    /// over. Only for downloads `serve` itself made. `false` if there was
    /// nothing to do, as when it's done or the attempt isn't the last any more.
    fn retry_download(&self, id: u64, attempt: u32) -> bool;

    /// Refreshes `key` from GitHub now, ahead of anything else queued,
    /// rather than at the next reconcile, then fetches its comments as
    /// [`Control::details`] does; a rate limit's pause still holds it back.
    /// Asked after a post, so the dashboard shows what GitHub has.
    fn refresh(&self, key: PrKey);

    /// Asks for a sync now: the searches that find the PRs to refresh,
    /// then their summaries. Unless `force`d (Refresh now), one started
    /// within `poll.min_refresh_secs` answers [`SyncAsk::Recent`], and the
    /// rate limit's back-off can answer [`SyncAsk::Budget`]. A forced one
    /// also lists your teams and recounts what the window leaves out.
    /// Answered at once.
    fn sync(&self, force: bool) -> SyncAsk;

    /// Where syncing stands, for the top bar.
    fn sync_status(&self) -> SyncStatus;

    /// Whether a sync Refresh now asked for, here or in the TUI, is waiting
    /// to start or running. It isn't once that sync is over, however it
    /// ended, nor while a rate limit's pause holds it, nor for a sync that
    /// starts by itself.
    fn refreshing(&self) -> bool;

    /// A dashboard tab, by the id its page picked, is `visible` or not,
    /// and its last input (mouse movement, pointer press, key, wheel,
    /// touch) was `idle` ago, [`Duration::MAX`] if its page didn't say.
    /// While any is visible and lately used (and reports again within a
    /// timeout), syncs run every `poll.min_refresh_secs` rather than every
    /// `poll.reconcile_secs`. `seq` numbers the tab's reports in the order
    /// its page sent them: one that arrives after a later one (a beat
    /// overtaken by the report that the tab was hidden) is ignored. A page
    /// that doesn't number them (one loaded before an upgrade) sends `None`.
    fn presence(&self, tab: &str, seq: Option<u64>, visible: bool, idle: Duration);

    /// Adds `pattern` to `skip_titles` in the config file, in
    /// `[review_requests]` for `None` or else that profile's table, as the
    /// TUI's ignore editor does; `serve` picks it up by reloading. `false`
    /// if it's already there.
    fn add_skip_title(&self, pattern: &str, profile: Option<&str>) -> Result<bool>;

    /// What a run under `profile` would use now, as the config stands, for
    /// the command that chats with a review's agent.
    fn run_settings(&self, profile: &str) -> Result<RunSettings>;

    /// Revises run `run_id`'s review with `instruction`, or with `draft`
    /// only that draft of it: a new `regenerate` run resumes its agent
    /// session, and its drafts are the new run's own. It starts now, even
    /// under manual reviews, past what of the `.claude` in the commit the run
    /// reviewed you were `shown`, and nothing else. Returns the new run's id, or
    /// why it can't; [`Refusal`] says why in words.
    fn regenerate(
        &self,
        run_id: i64,
        draft: Option<i64>,
        instruction: &str,
        shown: &Shown,
    ) -> Result<Result<i64, Refusal>>;

    /// Cancels run `run`: a queued one never starts, and a running one's
    /// agent is killed, its worktree removed and its drafts dropped. The
    /// run ends `cancelled`, and nothing is posted to GitHub. Cancelling is
    /// one-shot: a later trigger can review the same head again. Returns
    /// once the store says so, so the page you land on agrees.
    fn cancel_run(&self, run: i64) -> Result<Cancelled>;

    /// Picks the recency window for the lists and the poller in place of
    /// `poll.updated_within_days`, or with `None` goes back to it. It's
    /// kept in the store, not the config file, and the next reconcile
    /// fetches what it now takes in.
    fn set_window(&self, choice: Option<WindowChoice>) -> Result<()>;
}

/// Files and diffs at a PR's commits, for the files view: its expanding
/// context, and the diff of a PR no review has a diff of. They come from
/// the mirrors the runner keeps, never from GitHub's API; the reads
/// block and never fetch, and only [`Sources::fetch`] reaches the network.
pub trait Sources: Send + Sync {
    /// Whether `commit` of `repo` can be read.
    fn has_commit(&self, repo: &RepoName, commit: &str) -> bool;

    /// `path` at `commit` of `repo`; `None` if it can't be read there.
    fn file_at(&self, repo: &RepoName, commit: &str, path: &str) -> Result<Option<Vec<u8>>>;

    /// The diff of a PR of `repo` whose head is `head` on `base`, as a
    /// review's `pr.diff` has it; `None` if either commit can't be read.
    fn pr_diff(&self, repo: &RepoName, base: &str, head: &str) -> Result<Option<String>>;

    /// Fetches `key`'s `head` and `base` so they can be read, taking turns
    /// with the runner's checkouts.
    fn fetch<'a>(
        &'a self,
        key: &'a PrKey,
        head: &'a str,
        base: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
}

/// The runner's mirrors, fetching from `github.git_url` as the config
/// last loaded.
pub struct MirrorSources {
    mirrors: Mirrors,
    config: watch::Receiver<Arc<Config>>,
}

impl MirrorSources {
    #[must_use]
    pub fn new(mirrors: Mirrors, config: watch::Receiver<Arc<Config>>) -> Self {
        Self { mirrors, config }
    }
}

impl Sources for MirrorSources {
    fn has_commit(&self, repo: &RepoName, commit: &str) -> bool {
        self.mirrors.has_commit(repo, commit)
    }

    fn file_at(&self, repo: &RepoName, commit: &str, path: &str) -> Result<Option<Vec<u8>>> {
        self.mirrors.file_at(repo, commit, path)
    }

    fn pr_diff(&self, repo: &RepoName, base: &str, head: &str) -> Result<Option<String>> {
        self.mirrors.pr_diff(repo, base, head)
    }

    fn fetch<'a>(
        &'a self,
        key: &'a PrKey,
        head: &'a str,
        base: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        let git_url = self.config.borrow().github.git_url.clone();
        Box::pin(async move { self.mirrors.fetch_pr(&git_url, key, head, base).await })
    }
}

/// Removes what the dashboard keeps under `data_dir` for `key` alone: the
/// diffs it read from the mirror. Archiving a PR does this.
pub fn prune_pr(data_dir: &std::path::Path, key: &PrKey) -> Result<()> {
    head_diff::prune(data_dir, key)
}

/// Everything the dashboard reads and acts through.
pub struct Context {
    /// The GitHub login everything is judged relative to.
    pub me: String,
    /// `runner.manual_reviews` and the profiles that override it: queued
    /// reviews they hold wait until you start one. Follows config reloads.
    pub manual_reviews: watch::Receiver<ManualReviews>,
    /// `dashboard.confirm_local_actions`: whether the dashboard asks before
    /// an action that changes only sanic-review's own state. Follows config
    /// reloads.
    pub confirm_local_actions: watch::Receiver<bool>,
    /// `dashboard.slack_emoji`: the shortcodes Copy for Slack writes.
    /// Follows config reloads.
    pub slack_emoji: watch::Receiver<SlackEmoji>,
    /// `github.ignore_authors`: logins whose reviews and comments on your PRs
    /// aren't feedback. Follows config reloads.
    pub ignore_authors: watch::Receiver<Vec<String>>,
    /// `review_requests.preferred_authors`: whom rows show in gold and the
    /// Author filter lists first. Follows config reloads and its teams'
    /// members.
    pub preferred_authors: watch::Receiver<PreferredAuthors>,
    /// Where runs keep their files, under `runs/<id>/`.
    pub data_dir: PathBuf,
    /// `serve`'s config file, for the commands the dashboard shows.
    pub config_path: PathBuf,
    /// The dashboard's own connection; it edits drafts and records views.
    pub store: Store,
    /// A connection to the same database that never writes, for the live
    /// refresh's change token: its `data_version` moves for every other
    /// connection's commits. Open it with [`Store::open_read_only`].
    pub changes: Store,
    /// `serve`'s state a page shows that isn't in the store and that the
    /// [`Control`] answers from (what it's fetching, what runs wait on,
    /// the config as loaded): a change to any moves the change token.
    pub watches: Watches,
    /// Posts reviews, their replies and thumbs-ups, and nothing else.
    pub github: Client,
    pub control: Arc<dyn Control>,
    /// The files the diffs are of: the runner's mirrors.
    pub sources: Arc<dyn Sources>,
    /// When the scheduler will queue each debounced review.
    pub due: watch::Receiver<HashMap<PrKey, Instant>>,
    /// Which PRs aren't reviewed automatically; follows config reloads.
    pub skips: watch::Receiver<SkipRules>,
    /// The recency window: PRs quiet for longer are left out.
    pub window: watch::Receiver<RecencyWindow>,
    /// How your local copies of your PRs compare with what's pushed, as last
    /// asked. Only pages show it.
    pub local: watch::Receiver<Arc<Locals>>,
    pub clock: Arc<dyn Clock>,
}

struct App {
    me: String,
    manual_reviews: watch::Receiver<ManualReviews>,
    confirm_local_actions: watch::Receiver<bool>,
    slack_emoji: watch::Receiver<SlackEmoji>,
    ignore_authors: watch::Receiver<Vec<String>>,
    preferred_authors: watch::Receiver<PreferredAuthors>,
    data_dir: PathBuf,
    config_path: PathBuf,
    store: Mutex<Store>,
    /// What the live refresh's change token is made of; see [`live`].
    changes: live::Changes,
    github: Client,
    control: Arc<dyn Control>,
    sources: Arc<dyn Sources>,
    due: watch::Receiver<HashMap<PrKey, Instant>>,
    skips: watch::Receiver<SkipRules>,
    window: watch::Receiver<RecencyWindow>,
    local: watch::Receiver<Arc<Locals>>,
    clock: Arc<dyn Clock>,
    csrf: Csrf,
    /// Approvals picked on the PR page's verdict form, by pick id; see
    /// [`submit::Pick`].
    picks: Mutex<HashMap<String, submit::Pick>>,
    /// The attempt cursor when a submit preview of each run last first
    /// asked for its comments, by run: a confirm counts failures from no
    /// earlier, whatever its form says.
    previewed: Mutex<HashMap<i64, i64>>,
    /// Held while a review is being posted, so two confirms can't both
    /// post before either marks its drafts posted. It holds each run's
    /// posted payloads, as `<run>:<payload>`, so a second confirm of an
    /// approval with no drafts can't post it twice.
    posting: tokio::sync::Mutex<HashSet<String>>,
    /// Drafts GitHub has that the store failed to mark posted, so they're
    /// never sent again while `serve` runs.
    taken: Mutex<HashSet<i64>>,
    /// The groups just ungrouped by hand, for their Undo.
    ungrouped: Mutex<HashSet<sanic_store::LabelId>>,
    /// What a group add, remove or clear just did, wherever it was sent
    /// from, by a number that grows and that the index's redirect names,
    /// with the Undo that goes with it: one record, so an Undo spent on the
    /// index isn't offered on the group's page, nor the other way round.
    row_notes: Mutex<BTreeMap<u64, row_groups::RowNote>>,
    /// The number the next of those gets.
    next_note: std::sync::atomic::AtomicU64,
    /// Fetches for diffs at PR heads, on their way or failed; see
    /// [`head_diff`].
    fetches: Mutex<head_diff::Fetches>,
}

impl App {
    /// What manual reviews hold, as the config last loaded.
    fn manual_reviews(&self) -> ManualReviews {
        self.manual_reviews.borrow().clone()
    }

    /// Whether the cards for actions that change only sanic-review's own
    /// state ask first, as the config last loaded.
    fn confirm_local_actions(&self) -> bool {
        *self.confirm_local_actions.borrow()
    }

    /// The Copy for Slack emoji, as the config last loaded.
    fn slack_emoji(&self) -> SlackEmoji {
        self.slack_emoji.borrow().clone()
    }

    /// `github.ignore_authors`, as the config last loaded.
    fn ignore_authors(&self) -> Vec<String> {
        self.ignore_authors.borrow().clone()
    }

    /// `review_requests.preferred_authors`, as the config last loaded and
    /// its teams' members were last fetched.
    fn preferred_authors(&self) -> PreferredAuthors {
        self.preferred_authors.borrow().clone()
    }

    /// The author `login` of a PR, as its row shows it beside the title.
    fn author(&self, login: &str) -> Markup {
        cells::author(login, self.preferred_authors.borrow().contains(login))
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn picks(&self) -> MutexGuard<'_, HashMap<String, submit::Pick>> {
        self.picks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn previewed(&self) -> MutexGuard<'_, HashMap<i64, i64>> {
        self.previewed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn taken(&self) -> MutexGuard<'_, HashSet<i64>> {
        self.taken.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ungrouped(&self) -> MutexGuard<'_, HashSet<sanic_store::LabelId>> {
        self.ungrouped
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn row_notes(&self) -> MutexGuard<'_, BTreeMap<u64, row_groups::RowNote>> {
        self.row_notes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

type Shared = Arc<App>;

/// The dashboard, ready to serve.
pub struct Dashboard {
    app: Shared,
}

impl Dashboard {
    pub fn new(ctx: Context) -> Result<Self> {
        let Context {
            me,
            manual_reviews,
            confirm_local_actions,
            slack_emoji,
            ignore_authors,
            preferred_authors,
            data_dir,
            config_path,
            store,
            changes,
            watches: control_watches,
            github,
            control,
            sources,
            due,
            skips,
            window,
            local,
            clock,
        } = ctx;
        let watches = live::Watches::default()
            .with(&manual_reviews)
            .with(&confirm_local_actions)
            .with(&slack_emoji)
            .with(&ignore_authors)
            .with(&preferred_authors)
            .with(&due)
            .with(&skips)
            .with(&window)
            .with(&local)
            .with(&Outputs::in_data_dir(&data_dir).changes())
            .and(control_watches);
        let changes = live::Changes::new(changes, watches)?;
        Ok(Self {
            app: Arc::new(App {
                me,
                manual_reviews,
                confirm_local_actions,
                slack_emoji,
                ignore_authors,
                preferred_authors,
                data_dir,
                config_path,
                store: Mutex::new(store),
                changes,
                github,
                control,
                sources,
                due,
                skips,
                window,
                local,
                clock,
                csrf: Csrf::generate()?,
                picks: Mutex::new(HashMap::new()),
                previewed: Mutex::new(HashMap::new()),
                posting: tokio::sync::Mutex::new(HashSet::new()),
                taken: Mutex::new(HashSet::new()),
                ungrouped: Mutex::new(HashSet::new()),
                row_notes: Mutex::new(BTreeMap::new()),
                next_note: std::sync::atomic::AtomicU64::new(1),
                fetches: Mutex::new(HashMap::new()),
            }),
        })
    }

    fn router(&self) -> Router {
        Router::new()
            .route("/", get(index::index))
            .route("/pr/{owner}/{name}/{number}", get(pr::page))
            .route(
                "/pr/{owner}/{name}/{number}/review-now",
                get(review_now::confirm).post(review_now::start_now),
            )
            .route("/review-any", post(review_any::review_any))
            .route("/intake", get(paste::dialog).post(paste::intake))
            .route("/intake/preview", post(paste::preview))
            .route("/intake/found", post(paste::found))
            .route(
                "/pr/{owner}/{name}/{number}/ignore",
                get(ignore::editor).post(ignore::save),
            )
            .route(
                "/pr/{owner}/{name}/{number}/ignore/preview",
                get(ignore::preview),
            )
            .route(
                "/pr/{owner}/{name}/{number}/runs/{run}/preview",
                get(submit::preview).post(submit::pick),
            )
            .route(
                "/pr/{owner}/{name}/{number}/runs/{run}/submit",
                post(submit::submit),
            )
            .route(
                "/pr/{owner}/{name}/{number}/runs/{run}/accept-all",
                post(pr::accept_all),
            )
            .route(
                "/pr/{owner}/{name}/{number}/runs/{run}/accept-all/undo",
                post(pr::undo_accept_all),
            )
            .route(
                "/pr/{owner}/{name}/{number}/runs/{run}/strip",
                get(strip::poll),
            )
            .merge(run_log())
            .route(
                "/pr/{owner}/{name}/{number}/runs/{run}/regenerate",
                get(regenerate::confirm).post(regenerate::regenerate),
            )
            .route("/runs/ended", get(notify::ended))
            .route("/queue", get(queue::page))
            .route(
                "/queue/clear-stale",
                get(queue::confirm_clear_stale).post(queue::clear_stale),
            )
            .route("/queue/{run}/move", post(queue::move_run))
            .route(
                "/queue/{run}/cancel",
                get(queue::confirm_cancel).post(queue::cancel),
            )
            .merge(links::routes())
            .merge(pr::routes())
            .merge(context::routes())
            .merge(tool_outputs::routes())
            .merge(files::routes())
            .merge(local::routes())
            .merge(labels::routes())
            .merge(groups::routes())
            .merge(row_groups::routes())
            .merge(sync::routes())
            .merge(index::choices())
            .route("/settings", get(settings::page))
            .route(
                "/settings/manual-reviews",
                get(settings::confirm_manual_reviews).post(settings::set_manual_reviews),
            )
            .route(
                "/settings/confirm-local-actions",
                post(settings::set_confirm_local_actions),
            )
            .route("/assets/{file}", get(assets::asset))
            .route("/favicon.ico", get(assets::favicon_ico))
            .layer(middleware::from_fn_with_state(
                Arc::clone(&self.app),
                live::stamp,
            ))
            .layer(middleware::from_fn_with_state(
                Arc::clone(&self.app),
                errors::explain,
            ))
            .layer(middleware::from_fn_with_state(
                Arc::clone(&self.app),
                guard::guard,
            ))
            .with_state(Arc::clone(&self.app))
    }

    /// Binds `127.0.0.1:port`, so the address is known before serving;
    /// port 0 picks a free one.
    pub async fn bind(self, port: u16) -> Result<Bound> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .wrap_err_with(|| format!("binding the dashboard to {addr}"))?;
        let addr = listener
            .local_addr()
            .wrap_err("reading the dashboard's address")?;
        Ok(Bound {
            dashboard: self,
            listener,
            addr,
        })
    }
}

/// The dashboard, bound and ready to serve.
pub struct Bound {
    dashboard: Dashboard,
    listener: tokio::net::TcpListener,
    addr: SocketAddr,
}

impl Bound {
    /// The index page's URL, with a trailing `/`.
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}/", self.addr)
    }

    /// Serves until the process ends.
    pub async fn serve(self) -> Result<()> {
        info!(url = %self.url(), "dashboard listening");
        axum::serve(self.listener, self.dashboard.router())
            .await
            .wrap_err("serving the dashboard")
    }
}

/// A PR as the dashboard's URLs name it.
#[derive(Debug, serde::Deserialize)]
struct PrPath {
    owner: String,
    name: String,
    number: u32,
}

impl PrPath {
    /// The PR, if the path could name one: GitHub owners and repo names
    /// are letters, digits, `-`, `_` and `.`, so nothing else ever reaches
    /// a URL or header this builds.
    fn key(&self) -> Result<PrKey, Error> {
        let valid = |part: &str| {
            !matches!(part, "" | "." | "..")
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        if !valid(&self.owner) || !valid(&self.name) {
            return Err(Error::NotFound(format!(
                "`{}/{}` isn't a GitHub repository name",
                self.owner, self.name
            )));
        }
        Ok(PrKey {
            repo: RepoName::new(&self.owner, &self.name),
            number: self.number,
        })
    }
}

/// The dashboard page for `key`, as a path from the dashboard's root.
#[must_use]
pub fn pr_href(key: &PrKey) -> String {
    format!("/pr/{}/{}/{}", key.repo.owner, key.repo.name, key.number)
}

/// Where a run's agent output is read, with what it downloads.
fn run_log() -> Router<Shared> {
    Router::new()
        .route(
            "/pr/{owner}/{name}/{number}/runs/{run}/output",
            get(output::page),
        )
        .route(
            "/pr/{owner}/{name}/{number}/runs/{run}/output/{session}",
            get(output::fragment),
        )
        .route(
            "/pr/{owner}/{name}/{number}/runs/{run}/downloads",
            get(downloads::fragment),
        )
        .route(
            "/pr/{owner}/{name}/{number}/runs/{run}/downloads/retry",
            post(downloads::retry),
        )
        .route(
            "/pr/{owner}/{name}/{number}/runs/{run}/text/{file}",
            get(output::text),
        )
}

/// A handler failure; [`errors`] shows it.
enum Error {
    NotFound(String),
    /// The lists don't have this PR.
    Untracked(PrKey),
    /// A request that doesn't parse, with why.
    BadRequest(String),
    /// A request the dashboard won't carry out, with why.
    Refused(String),
    /// Something broke; logged with the PR's URL when there is one.
    Internal {
        url: Option<String>,
        report: eyre::Report,
    },
}

impl Error {
    /// Wraps a failure with no one PR behind it.
    fn internal(report: eyre::Report) -> Self {
        Self::Internal { url: None, report }
    }

    /// Wraps a failure while handling `key`.
    fn pr(key: &PrKey) -> impl FnOnce(eyre::Report) -> Self {
        let url = key.url();
        move |report| Self::Internal {
            url: Some(url),
            report,
        }
    }
}

impl From<eyre::Report> for Error {
    fn from(report: eyre::Report) -> Self {
        Self::Internal { url: None, report }
    }
}
