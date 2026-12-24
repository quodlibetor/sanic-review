//! Intake in `serve`: what pasting a batch of PRs does to each PR.
//!
//! One decision, [`outcome`], applies the preview table's rows to a PR's
//! [`Facts`]. The preview reads those facts from the store or GitHub, and
//! intake reads them again from the store once it has written, so what it
//! reports is what happened. The poller task fetches and stores; the
//! dashboard's task then queues each review through the scheduler's
//! `queue_request`, so the skips, the stale check, idempotency and the
//! holds apply as to any trigger. Nothing here posts, starts a run or marks
//! one as started by hand.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use color_eyre::eyre::{Result, eyre};
use sanic_core::{
    clock::Clock,
    config::Config,
    label::{LabelName, clean_source},
    manual::ManualReviews,
    pr::{ClosedAs, PrKey, PrSnapshot, ReviewState, TeamRef, is_login},
    reviewers::{ReviewRecord, approval_stands, reviewers},
    run::{QueuedRun, ReviewRequest},
    skip::{PrFacts, SkipRules},
    stack::{StackPlace, arrange},
    trigger::detect,
};
use sanic_github::{ApiError, MAX_BRIEFS, PrFetch};
use sanic_store::{LabelId, LabelKind, MAX_LABEL_PINNED, MovedPr, Store};
use sanic_web::{Held, Intaken, MAX_INTAKE_PRS, Outcome, Preview, PreviewRow, Previewed, Sibling};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};

use crate::{
    poll::{GithubApi, Peeked, Poller, fill_requests, profile_for, read_briefs, window_start_in},
    schedule::{Queued, queue_request, skip_rule},
    serve::resumed_request,
};

/// The rules a batch is decided under, as the config last loaded.
#[derive(Debug, Clone, Default)]
pub(crate) struct Env {
    pub rules: SkipRules,
    pub manual: ManualReviews,
}

/// Whether a label already pins a PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinState {
    /// It's label-pinned: no slot to take.
    Held,
    /// It would take a slot.
    Wants,
}

/// A review of a PR's head that's queued or running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunOnHead {
    pub running: bool,
    pub held: Option<Held>,
}

/// What the preview table reads of one PR.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about the PR"
)]
pub(crate) struct Facts {
    pub visible: bool,
    /// The profile covering it, if one does.
    pub profile: Option<String>,
    pub closed_as: Option<ClosedAs>,
    pub yours: bool,
    pub archived: bool,
    pub pin: PinState,
    /// A review of its current head is queued or running.
    pub run: Option<RunOnHead>,
    /// A review of its current head succeeded.
    pub succeeded: bool,
    /// You left a submitted review on its current head.
    pub reviewed_by_me: bool,
    /// A skip rule or the stale check rules a review out, as the lead
    /// words it.
    pub skip: Option<String>,
    /// How a review queued now would be held.
    pub will_hold: Option<Held>,
    /// Shown, not decided on.
    pub title: Option<String>,
    pub author: Option<String>,
    pub stack: Option<StackPlace>,
}

impl Facts {
    /// A PR that's gone or not visible.
    fn gone() -> Self {
        Self {
            visible: false,
            profile: None,
            closed_as: Some(ClosedAs::Gone),
            yours: false,
            archived: false,
            pin: PinState::Wants,
            run: None,
            succeeded: false,
            reviewed_by_me: false,
            skip: None,
            will_hold: None,
            title: None,
            author: None,
            stack: None,
        }
    }
}

/// How many label pins are taken, as a batch is decided in paste order.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CapSlots(u32);

impl CapSlots {
    /// With `taken` PRs label-pinned already.
    pub(crate) fn new(taken: u32) -> Self {
        Self(taken)
    }

    /// Every slot taken: a PR that wants one is over the cap.
    pub(crate) fn full() -> Self {
        Self(MAX_LABEL_PINNED)
    }

    /// Takes a slot, if one is left.
    fn take(&mut self) -> bool {
        if self.0 >= MAX_LABEL_PINNED {
            return false;
        }
        self.0 += 1;
        true
    }
}

/// The preview table's rows, in order: the first that matches `facts`
/// decides. A PR that would take a new label pin takes a slot from `slots`.
pub(crate) fn outcome(facts: &Facts, slots: &mut CapSlots) -> Outcome {
    if !facts.visible {
        return Outcome::NotVisible;
    }
    if facts.profile.is_none() {
        return Outcome::NoProfile;
    }
    match facts.closed_as {
        Some(ClosedAs::Merged) => return Outcome::Merged,
        Some(ClosedAs::Closed | ClosedAs::Gone) => return Outcome::Closed,
        None => {}
    }
    if facts.yours {
        return Outcome::Yours;
    }
    if facts.archived {
        return Outcome::Archived;
    }
    if facts.pin == PinState::Wants && !slots.take() {
        return Outcome::OverCap;
    }
    if let Some(run) = facts.run {
        return Outcome::AlreadyQueued {
            running: run.running,
            held: run.held,
        };
    }
    if facts.succeeded || facts.reviewed_by_me {
        return Outcome::AlreadyReviewed;
    }
    if let Some(why) = &facts.skip {
        return Outcome::Skipped(why.clone());
    }
    Outcome::WillQueue {
        held: facts.will_hold,
    }
}

/// Why a review of `key` would be held once queued: manual reviews hold its
/// profile and author, or something of it reaches `.claude`. A head not checked
/// yet isn't held for it: its check may find nothing.
fn held_for(
    manual: &ManualReviews,
    store: &Store,
    key: &PrKey,
    profile: &str,
    author: &str,
) -> Result<Option<Held>> {
    if manual.holds(profile, author) {
        return Ok(Some(Held::Manual));
    }
    let hold = store.claude_hold(key)?;
    let found = hold.is_some_and(|hold| !hold.findings.is_empty());
    Ok(found.then_some(Held::Claude))
}

/// What the store says of reviews of `head`: whether one is queued or
/// running, and whether one succeeded. Regenerations aren't reviews of it.
fn runs_on(
    store: &Store,
    key: &PrKey,
    head: &str,
    why_held: impl Fn() -> Result<Option<Held>>,
) -> Result<(Option<RunOnHead>, bool)> {
    let mut on_head = None;
    let mut succeeded = false;
    for run in store.review_runs(key)? {
        if run.head_sha != head || run.source_run.is_some() {
            continue;
        }
        match run.status.as_str() {
            "queued" | "running" if on_head.is_none() => {
                on_head = Some(RunOnHead {
                    running: run.status == "running",
                    held: if run.status == "queued" {
                        why_held()?
                    } else {
                        None
                    },
                });
            }
            "succeeded" => succeeded = true,
            _ => {}
        }
    }
    Ok((on_head, succeeded))
}

/// `key`'s facts from the store, as last polled. `None` if it isn't tracked.
pub(crate) fn facts_from_store(
    store: &Store,
    key: &PrKey,
    me: &str,
    env: &Env,
) -> Result<Option<Facts>> {
    let Some(summary) = store.pr_summary(key)? else {
        return Ok(None);
    };
    let closed_as = store.closed_as(key)?;
    let held = || held_for(&env.manual, store, key, &summary.profile, &summary.author);
    let (run, succeeded) = runs_on(store, key, &summary.head_sha, held)?;
    Ok(Some(Facts {
        visible: closed_as != Some(ClosedAs::Gone),
        profile: Some(summary.profile.clone()),
        closed_as,
        yours: is_login(&summary.author, me),
        archived: summary.archived,
        pin: pin_state(store, key)?,
        run,
        succeeded,
        reviewed_by_me: summary.head_reviewers.iter().any(|l| is_login(l, me)),
        skip: batch_skip(store, &env.rules, key, me)?,
        will_hold: held()?,
        title: Some(summary.title.clone()),
        author: Some(summary.author.clone()),
        stack: store.stack_place(key)?,
    }))
}

/// Why `key` is skipped for a review: a skip rule, or it's stale. Not that
/// nobody asked you to review it, which joining a label settles.
fn batch_skip(store: &Store, rules: &SkipRules, key: &PrKey, me: &str) -> Result<Option<String>> {
    if let Some(skip) = skip_rule(store, rules, key, me)? {
        return Ok(Some(skip.to_string()));
    }
    Ok(store
        .stale_reason(key, me)?
        .filter(|stale| !stale.is_unasked())
        .map(|stale| stale.to_string()))
}

fn pin_state(store: &Store, key: &PrKey) -> Result<PinState> {
    Ok(if store.is_label_pinned(key)? {
        PinState::Held
    } else {
        PinState::Wants
    })
}

/// The people whose submitted review is on `snapshot`'s head, oldest
/// first and each once, the PR's author left out, as the store's
/// `head_reviewers` reads them.
fn head_reviewers(snapshot: &PrSnapshot) -> Vec<String> {
    let mut found: Vec<&str> = Vec::new();
    for review in &snapshot.reviews {
        let counts = matches!(
            review.state,
            ReviewState::Approved | ReviewState::ChangesRequested | ReviewState::Commented
        );
        if !review.by_bot
            && counts
            && !snapshot.is_authored_by(&review.author)
            && review.commit.as_deref() == Some(snapshot.head_sha.as_str())
            && !found.iter().any(|login| is_login(login, &review.author))
        {
            found.push(&review.author);
        }
    }
    found.into_iter().map(str::to_owned).collect()
}

/// Whether `me`'s approval stands on `snapshot`, as the store reads it.
fn approved_by(snapshot: &PrSnapshot, me: &str) -> bool {
    let mut records: Vec<ReviewRecord<'_>> = snapshot
        .reviews
        .iter()
        .filter(|r| !r.by_bot)
        .map(|r| ReviewRecord {
            author: &r.author,
            state: r.state.as_str(),
            submitted_at: &r.submitted_at,
            commit: r.commit.as_deref(),
        })
        .collect();
    records.sort_by_key(|r| r.submitted_at);
    approval_stands(&reviewers(&records, &[], &snapshot.head_sha), me)
}

/// The facts of a PR just fetched from GitHub, which the store doesn't have
/// current: `snapshot`, found `closed` or open, under `profile` if one
/// covers it. Runs and whether it's archived come from the store when the PR
/// is tracked.
pub(crate) fn facts_from_snapshot(
    store: &Store,
    snapshot: &PrSnapshot,
    closed: Option<ClosedAs>,
    profile: Option<&str>,
    me: &str,
    env: &Env,
) -> Result<Facts> {
    let key = &snapshot.key;
    let archived = store.pr_summary(key)?.is_some_and(|stored| stored.archived);
    let profile_name = profile.unwrap_or_default();
    let held = || held_for(&env.manual, store, key, profile_name, &snapshot.author);
    let (run, succeeded) = runs_on(store, key, &snapshot.head_sha, held)?;
    let head_reviewers = head_reviewers(snapshot);
    let approved_by_me = approved_by(snapshot, me);
    let skip = env
        .rules
        .decide(&PrFacts {
            profile: profile_name,
            title: &snapshot.title,
            author: &snapshot.author,
            is_draft: snapshot.is_draft,
            archived,
            head_sha: &snapshot.head_sha,
            head_reviewers: &head_reviewers,
            me,
            approved_by_me,
            review_requested: snapshot.review_requested,
        })
        .map(|skip| skip.to_string());
    Ok(Facts {
        visible: true,
        profile: profile.map(str::to_owned),
        closed_as: closed,
        yours: snapshot.is_authored_by(me),
        archived,
        pin: pin_state(store, key)?,
        run,
        succeeded,
        reviewed_by_me: head_reviewers.iter().any(|l| is_login(l, me)),
        skip,
        will_hold: held()?,
        title: Some(snapshot.title.clone()),
        author: Some(snapshot.author.clone()),
        stack: snapshot.stack.as_ref().map(|stack| stack.place),
    })
}

/// Whether a batch reads `key` from the store: it's polled, so the store
/// is current, and `fetch_stacks` doesn't ask for the stack members only
/// GitHub lists.
fn answered_by_store(
    store: &Store,
    key: &PrKey,
    since: Option<&str>,
    fetch_stacks: bool,
) -> Result<bool, ApiError> {
    if !store.is_polled(key, since)? {
        return Ok(false);
    }
    if !fetch_stacks {
        return Ok(true);
    }
    Ok(store.stack_place(key)?.is_none_or(|place| place.size <= 1))
}

/// What an Add found of a PR, in the order pasted.
enum Source {
    /// Tracked and polled: the store is current.
    Stored,
    /// Merged or closed, as its brief has it, under the profile covering
    /// its repo if one does.
    Closed {
        how: ClosedAs,
        snapshot: Box<PrSnapshot>,
        profile: Option<String>,
    },
    /// From its summary, with the profile that covers it if one does.
    Fetched(Peeked, Option<String>),
}

/// Looks at each of `keys` for an Add. The store answers for those it can;
/// the rest are read as briefs, a request for up to [`MAX_BRIEFS`], and only
/// the open ones among them then have their summaries fetched, one at a time, as
/// queueing needs. What's found merged, closed or gone is noted as such.
/// Stops at the first error.
async fn gather<G: GithubApi>(
    poller: &mut Poller<G>,
    keys: &[PrKey],
) -> Result<Vec<Source>, ApiError> {
    let since = poller.window_start()?;
    let mut answered = Vec::with_capacity(keys.len());
    for key in keys {
        answered.push(answered_by_store(
            poller.store(),
            key,
            since.as_deref(),
            false,
        )?);
    }
    let unread: Vec<PrKey> = keys
        .iter()
        .zip(&answered)
        .filter(|(_, answered)| !**answered)
        .map(|(key, _)| key.clone())
        .collect();
    let mut briefs = poller.briefs(&unread).await?;
    if briefs.len() != unread.len() {
        return Err(eyre!(
            "GitHub gave {} briefs for {} PRs",
            briefs.len(),
            unread.len()
        )
        .into());
    }
    briefs.reverse();
    let mut sources = Vec::with_capacity(keys.len());
    for (key, answered) in keys.iter().zip(answered) {
        if answered {
            sources.push(Source::Stored);
            continue;
        }
        let Some(brief) = briefs.pop() else {
            return Err(eyre!("GitHub left {} out of its briefs", key.url()).into());
        };
        sources.push(match brief {
            PrFetch::NotVisible => {
                poller.note_closed(key, ClosedAs::Gone)?;
                Source::Fetched(Peeked::Gone, None)
            }
            PrFetch::Closed { merged, snapshot } => {
                let how = closed_as(merged);
                poller.note_closed(key, how)?;
                let profile = profile_for(poller.config(), &snapshot, true);
                Source::Closed {
                    how,
                    snapshot,
                    profile,
                }
            }
            PrFetch::Open(_) => {
                let mut peeked = poller.peek(key).await.map_err(|err| match err {
                    ApiError::Other(report) => {
                        ApiError::Other(report.wrap_err(format!("fetching {} failed", key.url())))
                    }
                    other => other,
                })?;
                let profile = poller.profile_of(&mut peeked)?;
                Source::Fetched(peeked, profile)
            }
        });
    }
    Ok(sources)
}

/// How GitHub says a PR that isn't open ended.
pub(crate) fn closed_as(merged: bool) -> ClosedAs {
    if merged {
        ClosedAs::Merged
    } else {
        ClosedAs::Closed
    }
}

/// What an error from GitHub came to for a batch.
enum Stopped {
    /// A rate limit: say how long to wait, and pause polling.
    Wait(Duration),
    /// Anything else, for the dashboard.
    Failed(color_eyre::Report),
}

fn stopped(err: ApiError) -> Stopped {
    match err {
        ApiError::RateLimited { retry_after } => Stopped::Wait(retry_after),
        ApiError::Unauthorized => Stopped::Failed(eyre!("GitHub rejected the token")),
        ApiError::Other(report) => Stopped::Failed(report),
    }
}

/// What a preview reads, off the poller: GitHub, the store for reads only,
/// and what the poller last knew of the config and your teams.
pub(crate) struct Reader<'a, G> {
    pub github: &'a G,
    pub store: &'a Mutex<Store>,
    pub config: &'a Config,
    pub teams: &'a HashSet<TeamRef>,
    pub clock: &'a dyn Clock,
    pub me: &'a str,
    pub env: &'a Env,
}

/// A PR a preview looked at, in the order pasted.
enum Looked {
    /// Tracked and polled: the store is current.
    Stored,
    /// Gone, or not visible to the token.
    Gone,
    Open {
        snapshot: Box<PrSnapshot>,
        profile: Option<String>,
    },
    Closed {
        how: ClosedAs,
        snapshot: Box<PrSnapshot>,
        profile: Option<String>,
    },
}

/// Looks at each of `keys` for a preview, writing nothing. The store
/// answers for those it can; the rest are read as briefs, a request for up
/// to [`MAX_BRIEFS`]. Only an open PR in a repo with a path-scoped entry
/// costs another request, for its files. Stops at the first error.
async fn look<G: GithubApi>(
    reader: &Reader<'_, G>,
    keys: &[PrKey],
) -> Result<Vec<Looked>, ApiError> {
    let answered: Vec<bool> = {
        let store = reader.store.lock().unwrap_or_else(PoisonError::into_inner);
        let since = window_start_in(&store, reader.config, reader.clock)?;
        keys.iter()
            .map(|key| answered_by_store(&store, key, since.as_deref(), true))
            .collect::<Result<_, _>>()?
    };
    let unread: Vec<PrKey> = keys
        .iter()
        .zip(&answered)
        .filter(|(_, answered)| !**answered)
        .map(|(key, _)| key.clone())
        .collect();
    let mut briefs = read_briefs(reader.github, &unread, reader.me).await?;
    if briefs.len() != unread.len() {
        return Err(eyre!(
            "GitHub gave {} briefs for {} PRs",
            briefs.len(),
            unread.len()
        )
        .into());
    }
    briefs.reverse();
    let mut looked = Vec::with_capacity(keys.len());
    let mut file_requests = 0;
    for (key, answered) in keys.iter().zip(answered) {
        if answered {
            looked.push(Looked::Stored);
            continue;
        }
        let Some(brief) = briefs.pop() else {
            return Err(eyre!("GitHub left {} out of its briefs", key.url()).into());
        };
        looked.push(match brief {
            PrFetch::NotVisible => Looked::Gone,
            PrFetch::Closed { merged, snapshot } => {
                let profile = profile_for(reader.config, &snapshot, true);
                Looked::Closed {
                    how: closed_as(merged),
                    snapshot,
                    profile,
                }
            }
            PrFetch::Open(mut snapshot) => {
                if reader.config.needs_files(&key.repo) {
                    snapshot.files = Some(reader.github.pr_files(key).await?);
                    file_requests += 1;
                }
                fill_requests(reader.config, reader.teams, reader.me, &mut snapshot);
                let profile = profile_for(reader.config, &snapshot, false);
                Looked::Open { snapshot, profile }
            }
        });
    }
    info!(
        pasted = keys.len(),
        from_store = keys.len() - unread.len(),
        brief_requests = unread.len().div_ceil(MAX_BRIEFS),
        file_requests,
        "read a pasted batch for its preview"
    );
    Ok(looked)
}

/// The preview of `keys`: one row per PR, in paste order within each repo.
async fn preview_rows<G: GithubApi>(
    reader: &Reader<'_, G>,
    keys: &[PrKey],
) -> Result<Preview, ApiError> {
    let looked = look(reader, keys).await?;
    decide_preview(reader, keys, looked)
}

/// The rows for what `look` found. Reads the store, a few reads at a time:
/// a poll landing between them can mix old and new, which an advisory
/// preview accepts, since Add decides again.
fn decide_preview<G>(
    reader: &Reader<'_, G>,
    keys: &[PrKey],
    looked: Vec<Looked>,
) -> Result<Preview, ApiError> {
    let me = reader.me;
    let env = reader.env;
    let store = reader.store.lock().unwrap_or_else(PoisonError::into_inner);
    let store = &*store;
    let mut slots = CapSlots::new(store.label_pinned_count()?);
    let pasted: HashSet<&PrKey> = keys.iter().collect();
    let mut rows = Vec::with_capacity(keys.len());
    let mut siblings: Vec<Sibling> = Vec::new();
    for (key, looked) in keys.iter().zip(looked) {
        let facts = match looked {
            Looked::Stored => facts_from_store(store, key, me, env)?
                .ok_or_else(|| eyre!("{} isn't tracked", key.url()))?,
            Looked::Gone => Facts::gone(),
            Looked::Open { snapshot, profile } => {
                add_siblings(&mut siblings, &snapshot, &pasted);
                facts_from_snapshot(store, &snapshot, None, profile.as_deref(), me, env)?
            }
            Looked::Closed {
                how,
                snapshot,
                profile,
            } => {
                add_siblings(&mut siblings, &snapshot, &pasted);
                facts_from_snapshot(store, &snapshot, Some(how), profile.as_deref(), me, env)?
            }
        };
        let outcome = outcome(&facts, &mut slots);
        rows.push(PreviewRow {
            key: key.clone(),
            title: facts.title,
            author: facts.author,
            outcome,
            stack: facts.stack,
        });
    }
    Ok(Preview::new(by_repo(rows), siblings))
}

/// Answers a preview of `keys`, off the poller. While `paused` says polling
/// is, nothing is asked of GitHub and the answer is the wait. A rate limit
/// or rejected token that stops it goes to `hit` first, for the poller to
/// hear of.
pub(crate) async fn preview<G: GithubApi>(
    reader: &Reader<'_, G>,
    keys: &[PrKey],
    paused: Option<Duration>,
    hit: impl FnOnce(&ApiError),
) -> Result<Previewed> {
    if let Some(left) = paused {
        return Ok(Previewed::RateLimited(left));
    }
    match preview_rows(reader, keys).await {
        Ok(rows) => Ok(Previewed::Rows(rows)),
        Err(err) => {
            hit(&err);
            match stopped(err) {
                Stopped::Wait(wait) => {
                    warn!("rate limited; pausing for {}s", wait.as_secs());
                    Ok(Previewed::RateLimited(wait))
                }
                Stopped::Failed(report) => {
                    warn!("previewing a batch of PRs failed: {report:?}");
                    Err(report)
                }
            }
        }
    }
}

/// `rows` grouped by repo, repos in the order they first appear and rows in
/// order within one.
fn by_repo(rows: Vec<PreviewRow>) -> Vec<PreviewRow> {
    let mut order: Vec<&sanic_core::repo::RepoName> = Vec::new();
    for row in &rows {
        if !order.contains(&&row.key.repo) {
            order.push(&row.key.repo);
        }
    }
    let at: HashMap<_, _> = order
        .into_iter()
        .enumerate()
        .map(|(i, repo)| (repo.clone(), i))
        .collect();
    let mut rows = rows;
    rows.sort_by_key(|row| at.get(&row.key.repo).copied());
    rows
}

/// Adds the members of `snapshot`'s GitHub stack that weren't pasted.
fn add_siblings(siblings: &mut Vec<Sibling>, snapshot: &PrSnapshot, pasted: &HashSet<&PrKey>) {
    let Some(stack) = &snapshot.stack else { return };
    for member in &stack.members {
        let key = PrKey {
            repo: snapshot.key.repo.clone(),
            number: member.number,
        };
        if pasted.contains(&key) || siblings.iter().any(|s| s.key == key) {
            continue;
        }
        siblings.push(Sibling {
            key,
            position: member.position,
            of: snapshot.key.clone(),
        });
    }
}

/// The group a batch joins.
#[derive(Debug, Clone)]
pub(crate) enum Target {
    /// The open one of this name, or a new one.
    Named(LabelName),
    /// This one, whatever it's called by now, if it's still open.
    Open(LabelId),
}

/// What the store phase of an intake was asked for.
#[derive(Debug)]
pub(crate) struct StoreRequest {
    /// Deduplicated, in paste order.
    pub keys: Vec<PrKey>,
    pub into: Target,
    /// Whether the rest of the first PR's GitHub stack joins too, as far as
    /// the store answers for it, once the PR is read and its stack known.
    /// No member is read from GitHub, so nothing waits for that.
    pub stack: bool,
    pub source: Option<String>,
    /// Where the reviews are queued once the batch is written.
    pub queue: Queue,
}

/// How the store phase left one PR.
#[derive(Debug)]
pub(crate) enum Written {
    /// Not stored, for this reason: not visible, or no profile covers it.
    Hidden(Outcome),
    /// Stored, labelled, and pinned if it qualified.
    Stored,
}

/// What the store phase wrote.
#[derive(Debug)]
pub(crate) struct StoredBatch {
    pub label: LabelId,
    /// The batch left the label closed, every member being settled.
    pub closed: bool,
    /// The batch created the label.
    pub created: bool,
    /// The memberships the batch made, in paste order.
    pub joined: Vec<PrKey>,
    /// The PRs that left another label for this one.
    pub moved: Vec<MovedPr>,
    /// The labels those moves closed, every member left being settled.
    pub finished: Vec<LabelId>,
    pub entries: Vec<(PrKey, Written)>,
    /// The open PRs fetched from GitHub and stored, whose comments' bodies
    /// the summary left out.
    pub summarized: Vec<PrKey>,
}

/// How the store phase ended.
#[derive(Debug)]
enum Stored {
    Batch(StoredBatch),
    /// See [`Added::Shut`].
    Shut,
    /// Nobody waits for the answer; nothing was written.
    Abandoned,
}

/// How a batch ended.
#[derive(Debug)]
pub(crate) enum Added {
    Done(Intaken),
    /// GitHub rate limits the token for this long. Nothing was written.
    RateLimited(Duration),
    /// The group to join, asked for by id, isn't open. Nothing was written.
    Shut,
}

/// Writes the batch and then queues its reviews, as one unit: once the
/// writes start nothing stops before the reviews are queued, whether or not
/// anyone still waits for the answer. `None` if nobody waited from the
/// start, and nothing was written. With what was queued come the open PRs
/// fetched and stored as summaries ([`StoredBatch::summarized`]).
async fn add_batch<G: GithubApi>(
    poller: &mut Poller<G>,
    request: &StoreRequest,
    abandoned: impl Fn() -> bool,
    decided: impl FnOnce(&Mutex<Store>),
) -> Result<Option<(Added, Vec<PrKey>)>, ApiError> {
    let mut batch = match store_batch(poller, request, abandoned).await? {
        Stored::Batch(batch) => batch,
        Stored::Shut => return Ok(Some((Added::Shut, Vec::new()))),
        Stored::Abandoned => return Ok(None),
    };
    let summarized = std::mem::take(&mut batch.summarized);
    let done = queue_batch(&request.queue, batch, decided)?;
    Ok(Some((Added::Done(done), summarized)))
}

/// Stores `peeked`, a summary Add fetched, in `label`, for `me`, as
/// `profile` covers it. Returns whether it's open, its comments' bodies
/// still to fetch.
fn record_fetched(
    store: &mut Store,
    peeked: Peeked,
    (me, profile): (&str, &str),
    label: LabelId,
) -> Result<bool> {
    let (snapshot, closed) = match peeked {
        Peeked::Open(snapshot) => (snapshot, None),
        Peeked::Closed { how, snapshot } => (snapshot, Some(how)),
        Peeked::Gone => return Ok(false),
    };
    // Triggers become the baseline, as for a PR added by URL; a closed
    // PR's are history.
    let triggers = if closed.is_some() {
        Vec::new()
    } else {
        detect(me, store.known(&snapshot.key)?.as_ref(), &snapshot)
    };
    store.record_labelled_summary(&snapshot, closed, me, profile, &triggers, Some(label))?;
    Ok(closed.is_none())
}

/// The label a batch asked for, as [`open_label`] left it.
struct Opened {
    label: LabelId,
    kind: LabelKind,
    created: bool,
}

/// Creates or reuses the open label `request` names, or finds the one it
/// has the id of, `None` if that isn't open. A new one is of the kind of
/// the first visible PR, as `kinds` has the batch's.
fn open_label(
    store: &mut Store,
    request: &StoreRequest,
    kinds: &[Option<LabelKind>],
) -> Result<Option<Opened>> {
    let name = match &request.into {
        Target::Named(name) => name,
        Target::Open(id) => {
            let label = store.label(*id)?.filter(sanic_store::Label::is_open);
            return Ok(label.map(|label| Opened {
                label: label.id,
                kind: label.kind,
                created: false,
            }));
        }
    };
    let first = kinds
        .iter()
        .flatten()
        .next()
        .copied()
        .unwrap_or(LabelKind::Review);
    let source = request.source.as_deref().and_then(clean_source);
    let kind = store.label_named(name)?.map_or(first, |label| label.kind);
    let (label, how) = store.create_or_reuse_label(name, source.as_deref(), kind)?;
    Ok(Some(Opened {
        label,
        kind,
        created: how == sanic_store::Reused::New,
    }))
}

impl Source {
    /// Whether a profile covers it: a PR the store answers for has one.
    fn profiled(&self) -> bool {
        match self {
            Self::Stored => true,
            Self::Closed { profile, .. } | Self::Fetched(_, profile) => profile.is_some(),
        }
    }
}

/// The label kind each PR `sources` found belongs in for `me`, by its
/// author; `None` for one that isn't visible.
fn kinds_of(
    store: &Store,
    keys: &[PrKey],
    sources: &[Source],
    me: &str,
) -> Result<Vec<Option<LabelKind>>> {
    let mut kinds = Vec::with_capacity(sources.len());
    for (key, source) in keys.iter().zip(sources) {
        let author = match source {
            Source::Stored => store.pr_summary(key)?.map(|pr| pr.author),
            Source::Closed { snapshot, .. }
            | Source::Fetched(Peeked::Open(snapshot) | Peeked::Closed { snapshot, .. }, _) => {
                Some(snapshot.author.clone())
            }
            Source::Fetched(Peeked::Gone, _) => None,
        };
        kinds.push(author.map(|author| LabelKind::of(&author, me)));
    }
    Ok(kinds)
}

/// Fetches what `request` needs and then writes it: the label, each PR and
/// its membership, and last the auto-close check, of the label and of those
/// its PRs left. Nothing is written if a fetch fails, or if `abandoned`
/// says nobody waits for the answer.
///
/// A label holds one [`LabelKind`]: a new one takes the kind of the first
/// visible PR in the batch, and a PR of the other kind isn't stored, and is
/// [`Outcome::OtherKind`]. A PR is in one label at most, so one in another
/// moves.
async fn store_batch<G: GithubApi>(
    poller: &mut Poller<G>,
    request: &StoreRequest,
    abandoned: impl Fn() -> bool,
) -> Result<Stored, ApiError> {
    let me = poller.me().to_owned();
    let since = poller.window_start()?;
    let sources = gather(poller, &request.keys).await?;
    // Nothing awaits between this check and the writes.
    if abandoned() {
        return Ok(Stored::Abandoned);
    }
    let store = poller.store_mut();
    let kinds = kinds_of(store, &request.keys, &sources, &me)?;
    let Some(Opened {
        label,
        kind: label_kind,
        created,
    }) = open_label(store, request, &kinds)?
    else {
        return Ok(Stored::Shut);
    };
    // The memberships this batch may make, and the labels they'd leave,
    // checked again once it's written.
    let mut fresh = Vec::new();
    for key in &request.keys {
        let now = store.membership(key)?;
        if now.as_ref().is_none_or(|now| now.label != label) {
            fresh.push((key.clone(), now));
        }
    }
    let mut entries = Vec::with_capacity(request.keys.len());
    let mut summarized = Vec::new();
    for ((key, source), kind) in request.keys.iter().zip(sources).zip(kinds) {
        // Not visible and no profile come first, as in the table.
        if kind.is_some_and(|kind| kind != label_kind) && source.profiled() {
            entries.push((key.clone(), Written::Hidden(Outcome::OtherKind(label_kind))));
            continue;
        }
        let (written, open) = write_one(store, key, source, (label, &me))?;
        if open {
            summarized.push(key.clone());
        }
        entries.push((key.clone(), written));
    }
    if request.stack
        && let [(key, Written::Stored), ..] = &entries[..]
    {
        for sibling in stored_stack(store, key, (label_kind, &me), since.as_deref())? {
            fresh.push((sibling.clone(), store.membership(&sibling)?));
            store.add_member(label, &sibling, &me)?;
            entries.push((sibling, Written::Stored));
        }
    }
    let mut joined = Vec::with_capacity(fresh.len());
    let mut moved = Vec::new();
    for (key, was) in fresh {
        if store.member_seq(label, &key)?.is_none() {
            continue;
        }
        if let Some(was) = was {
            moved.push(MovedPr {
                key: key.clone(),
                from: was.label,
                name: was.name,
                seq: was.seq,
            });
        }
        joined.push(key);
    }
    let mut finished = Vec::new();
    for from in moved.iter().map(|m| m.from) {
        if !finished.contains(&from) && store.close_if_settled(from, &me)? {
            finished.push(from);
        }
    }
    let closed = store.close_if_settled(label, &me)?;
    Ok(Stored::Batch(StoredBatch {
        label,
        closed,
        created,
        joined,
        moved,
        finished,
        entries,
        summarized,
    }))
}

/// Writes `key`, as `source` found it, in `label` for `me`. Returns how that
/// left it, and whether it's an open PR just fetched, its comments' bodies
/// still to fetch.
fn write_one(
    store: &mut Store,
    key: &PrKey,
    source: Source,
    (label, me): (LabelId, &str),
) -> Result<(Written, bool)> {
    Ok(match source {
        Source::Stored => {
            if store.add_member(label, key, me)?.is_some() {
                (Written::Stored, false)
            } else {
                (Written::Hidden(Outcome::NotVisible), false)
            }
        }
        Source::Fetched(Peeked::Gone, _) => (Written::Hidden(Outcome::NotVisible), false),
        Source::Closed { profile: None, .. } | Source::Fetched(_, None) => {
            (Written::Hidden(Outcome::NoProfile), false)
        }
        Source::Closed {
            how,
            snapshot,
            profile: Some(profile),
        } => {
            // A closed PR's triggers are history; only its brief is read.
            store.record_labelled_closed(&snapshot, how, me, &profile, label)?;
            (Written::Stored, false)
        }
        Source::Fetched(peeked, Some(profile)) => {
            let open = record_fetched(store, peeked, (me, &profile), label)?;
            (Written::Stored, open)
        }
    })
}

/// The rest of the stack of `key`, just stored in its group, that joins it
/// without a read from GitHub, as a batch naming them would find them.
fn stored_stack(
    store: &Store,
    key: &PrKey,
    (kind, me): (LabelKind, &str),
    since: Option<&str>,
) -> Result<Vec<PrKey>, ApiError> {
    let mut stack = store.rest_of_stack(key, kind, me)?.add;
    stack.truncate(MAX_INTAKE_PRS - 1);
    let mut stored = Vec::with_capacity(stack.len());
    for sibling in stack {
        if answered_by_store(store, &sibling, since, false)? {
            stored.push(sibling);
        }
    }
    Ok(stored)
}

/// What the dashboard asks the poller of an intake, with where to say
/// what came of it. A preview isn't one: it reads, and runs in the
/// dashboard's request.
pub(crate) enum IntakeAsk {
    Store {
        request: StoreRequest,
        reply: oneshot::Sender<Result<Added>>,
    },
}

impl IntakeAsk {
    /// Answers at once, without fetching: polling is paused for `left`.
    pub(crate) fn paused(self, left: Duration) {
        let Self::Store { reply, .. } = self;
        let _ = reply.send(Ok(Added::RateLimited(left)));
    }
}

/// Serves `ask` and sends the answer. Returns how long a rate limit pauses
/// polling for, if one hit, and the open PRs it fetched and stored, whose
/// details are still to fetch.
pub(crate) async fn serve<G: GithubApi>(
    poller: &mut Poller<G>,
    ask: IntakeAsk,
) -> Result<(Option<Duration>, Vec<PrKey>)> {
    match ask {
        IntakeAsk::Store { request, reply } => {
            match add_batch(poller, &request, || reply.is_closed(), |_| {}).await {
                Ok(Some((added, summarized))) => {
                    // The reviews are queued whether or not anyone is left
                    // to hear it.
                    let _ = reply.send(Ok(added));
                    Ok((None, summarized))
                }
                Ok(None) => {
                    info!("the dashboard stopped waiting for a batch: nothing was written");
                    Ok((None, Vec::new()))
                }
                Err(err) => fail(err, |answer| {
                    let _ = reply.send(answer.map(Added::RateLimited));
                })
                .map(|wait| (wait, Vec::new())),
            }
        }
    }
}

/// Answers a batch that `err` stopped: with the wait if it's a rate limit
/// (which pauses polling), else with the failure. A rejected token ends
/// `serve`.
fn fail(err: ApiError, answer: impl FnOnce(Result<Duration>)) -> Result<Option<Duration>> {
    let unauthorized = matches!(err, ApiError::Unauthorized);
    match stopped(err) {
        Stopped::Wait(wait) => {
            warn!("rate limited; pausing for {}s", wait.as_secs());
            answer(Ok(wait));
            Ok(Some(wait))
        }
        Stopped::Failed(report) => {
            warn!("a batch of PRs failed: {report:?}");
            let rejected = unauthorized.then(|| eyre!("GitHub rejected the token"));
            answer(Err(report));
            rejected.map_or(Ok(None), Err)
        }
    }
}

/// What the queue phase needs to queue reviews as the scheduler does.
pub(crate) struct Queue {
    pub store: Arc<Mutex<Store>>,
    pub runs: mpsc::UnboundedSender<QueuedRun>,
    pub skips: watch::Receiver<SkipRules>,
    pub manual: watch::Receiver<ManualReviews>,
    pub me: String,
}

impl std::fmt::Debug for Queue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Queue")
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

/// Decides each stored PR again from the store, queues a review of each
/// that needs one, bottom of a stack first, and reports what each came to.
/// Queued reviews go on to `runs`, where the holds apply. `decided` runs
/// between deciding and queueing, so tests can change what's stored.
pub(crate) fn queue_batch(
    queue: &Queue,
    batch: StoredBatch,
    decided: impl FnOnce(&Mutex<Store>),
) -> Result<Intaken> {
    let env = Env {
        rules: queue.skips.borrow().clone(),
        manual: queue.manual.borrow().clone(),
    };
    let StoredBatch {
        label,
        closed,
        created,
        joined,
        moved,
        finished,
        entries,
        summarized: _,
    } = batch;
    // Each decided from what was stored, so the cap split is what the
    // writes made: a PR that wanted a pin and has none is over the cap.
    let mut outcomes: Vec<(PrKey, Outcome)> = Vec::with_capacity(entries.len());
    {
        let store = queue.store.lock().unwrap_or_else(PoisonError::into_inner);
        let mut slots = CapSlots::full();
        for (key, written) in entries {
            let outcome = match written {
                Written::Hidden(outcome) => outcome,
                Written::Stored => match facts_from_store(&store, &key, &queue.me, &env)? {
                    Some(facts) => outcome(&facts, &mut slots),
                    None => Outcome::NotVisible,
                },
            };
            outcomes.push((key, outcome));
        }
    }
    decided(&queue.store);

    let will_queue: Vec<PrKey> = outcomes
        .iter()
        .filter(|(_, outcome)| outcome.queues())
        .map(|(key, _)| key.clone())
        .collect();
    for key in in_queue_order(&queue.store, will_queue)? {
        let queued = queue_one(queue, &key, &env)?;
        if let Some((_, outcome)) = outcomes.iter_mut().find(|(k, _)| *k == key) {
            *outcome = queued;
        }
    }

    let count = |keep: &dyn Fn(&Outcome) -> bool| {
        u32::try_from(outcomes.iter().filter(|(_, o)| keep(o)).count()).unwrap_or(u32::MAX)
    };
    Ok(Intaken {
        label,
        added: count(&Outcome::labelled),
        queued: count(&Outcome::queues),
        held: count(&|o| matches!(o, Outcome::WillQueue { held: Some(_) })),
        over_cap: count(&|o| matches!(o, Outcome::OverCap)),
        outcomes,
        closed,
        created,
        joined,
        moved,
        finished,
    })
}

/// `keys` in the order their reviews are queued: repos as first seen, each
/// stack from the bottom up, then the PRs outside any stack, in order.
fn in_queue_order(store: &Mutex<Store>, keys: Vec<PrKey>) -> Result<Vec<PrKey>> {
    let store = store.lock().unwrap_or_else(PoisonError::into_inner);
    let mut rows = Vec::with_capacity(keys.len());
    for key in keys {
        if let Some(row) = store.stack_row(&key)? {
            rows.push(row);
        }
    }
    let mut ordered = Vec::with_capacity(rows.len());
    for repo in arrange(rows) {
        for stack in &repo.stacks {
            ordered.extend(stack.bottom_first().map(|row| row.key.clone()));
        }
        ordered.extend(repo.loose.into_iter().map(|row| row.key));
    }
    Ok(ordered)
}

/// Queues `key`'s review as the scheduler would for a request, and says
/// what became of it.
fn queue_one(queue: &Queue, key: &PrKey, env: &Env) -> Result<Outcome> {
    let request: Option<ReviewRequest> = {
        let store = queue.store.lock().unwrap_or_else(PoisonError::into_inner);
        store
            .review_request(key)?
            .map(|request| resumed_request(&store, request))
            .transpose()?
    };
    let Some(request) = request else {
        return Ok(Outcome::NotVisible);
    };
    let (profile, author) = (request.profile.clone(), request.author.clone());
    let queued = queue_request(
        request,
        &queue.store,
        &queue.runs,
        &queue.skips,
        &queue.manual,
        &queue.me,
    );
    Ok(match queued {
        Queued::Run { .. } => {
            let store = queue.store.lock().unwrap_or_else(PoisonError::into_inner);
            let held = held_for(&env.manual, &store, key, &profile, &author)?;
            info!(url = %key.url(), "intake queued a review");
            Outcome::WillQueue { held }
        }
        Queued::Skipped(why) => Outcome::Skipped(why),
        Queued::ListOnly => Outcome::Skipped("manual reviews only list its author".into()),
        Queued::Already => Outcome::AlreadyReviewed,
        Queued::Failed => Outcome::Skipped("queueing it failed; see the log".into()),
        Queued::Stopped => return Err(eyre!("serve is stopping")),
    })
}

/// Why an intake can't proceed, or the keys deduplicated: the bounds the
/// dashboard's call enforces before anything is fetched.
pub(crate) fn bounded(keys: Vec<PrKey>) -> Result<Vec<PrKey>, sanic_web::IntakeRefusal> {
    use sanic_web::IntakeRefusal;

    let keys = dedupe(keys, Clone::clone);
    if keys.is_empty() {
        return Err(IntakeRefusal::NoPrs);
    }
    if keys.len() > MAX_INTAKE_PRS {
        return Err(IntakeRefusal::TooManyPrs);
    }
    Ok(keys)
}

/// `items` once each by `id`, in order.
pub(crate) fn dedupe<T, K: std::hash::Hash + Eq>(items: Vec<T>, id: impl Fn(&T) -> K) -> Vec<T> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(id(item)))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use sanic_core::pr::BodyState;
    use std::sync::Arc;

    use sanic_core::{
        authors::AuthorList,
        manual::OtherAuthors,
        pr::Review,
        run::{ReviewResult, Verdict},
        stack::{GitHubStack, StackMember},
    };
    use sanic_store::ClosedWhy;
    use sanic_web::{Intake, IntakeRefusal};

    use super::*;
    use crate::poll::tests::{FakeGithub, Req, config_with, key, poller_over, snapshot};

    pub(crate) const ME: &str = "me";

    /// The poller's and the run side's own connections to one store file,
    /// as `serve` has them, over a fake GitHub.
    pub(crate) struct Rig {
        pub(crate) dir: tempfile::TempDir,
        pub(crate) poller: Poller<FakeGithub>,
        pub(crate) run_store: Arc<Mutex<Store>>,
        pub(crate) runs: mpsc::UnboundedSender<QueuedRun>,
        pub(crate) skips: watch::Sender<SkipRules>,
        pub(crate) manual: watch::Sender<ManualReviews>,
    }

    impl Rig {
        /// With `extra` at the top of the config, and the receiver of what
        /// intake queues.
        pub(crate) fn new(
            github: FakeGithub,
            extra: &str,
        ) -> (Self, mpsc::UnboundedReceiver<QueuedRun>) {
            let dir = tempfile::TempDir::new().unwrap();
            let path = dir.path().join("state.db");
            let config = config_with(extra);
            let skips = watch::channel(config.skip_rules()).0;
            let poller = poller_over(github, Store::open(&path).unwrap(), config);
            let (runs, runs_rx) = mpsc::unbounded_channel();
            let rig = Self {
                run_store: Arc::new(Mutex::new(Store::open(&path).unwrap())),
                dir,
                poller,
                runs,
                skips,
                manual: watch::channel(ManualReviews::default()).0,
            };
            (rig, runs_rx)
        }

        pub(crate) fn github(&self) -> &FakeGithub {
            self.poller.github()
        }

        /// An open PR `number` of `repo` by `author`, on GitHub.
        pub(crate) fn pr(&self, repo: &str, number: u32, author: &str) -> PrKey {
            let key = key(repo, number);
            let mut snap = snapshot(&key, author, &[]);
            snap.title = format!("PR {number}");
            self.github().prs.borrow_mut().insert(key.clone(), snap);
            key
        }

        /// Changes what GitHub has for `key`.
        pub(crate) fn edit(&self, key: &PrKey, change: impl FnOnce(&mut PrSnapshot)) {
            change(self.github().prs.borrow_mut().get_mut(key).unwrap());
        }

        /// A new connection to the store, for what the tests look at.
        pub(crate) fn view(&self) -> Store {
            Store::open(&self.dir.path().join("state.db")).unwrap()
        }

        pub(crate) fn env(&self) -> Env {
            Env {
                rules: self.skips.borrow().clone(),
                manual: self.manual.borrow().clone(),
            }
        }

        /// A preview as the dashboard runs it, off the poller, with what
        /// it forwards to the poller in `hit`.
        pub(crate) async fn preview_hitting(
            &self,
            keys: &[PrKey],
            paused: Option<Duration>,
            hit: impl FnOnce(&ApiError),
        ) -> Result<Previewed> {
            let env = self.env();
            let reader = Reader {
                github: self.poller.github(),
                store: &self.run_store,
                config: self.poller.config(),
                teams: self.poller.teams(),
                clock: &crate::poll::tests::FixedClock,
                me: ME,
                env: &env,
            };
            preview(&reader, keys, paused, hit).await
        }

        pub(crate) async fn preview(&mut self, keys: &[PrKey]) -> Previewed {
            self.preview_hitting(keys, None, |_| {}).await.unwrap()
        }

        pub(crate) async fn rows(&mut self, keys: &[PrKey]) -> Preview {
            match self.preview(keys).await {
                Previewed::Rows(preview) => preview,
                other @ Previewed::RateLimited(_) => panic!("{other:?}"),
            }
        }

        /// What the run side hands the queue phase.
        pub(crate) fn queue(&self) -> Queue {
            Queue {
                store: Arc::clone(&self.run_store),
                runs: self.runs.clone(),
                skips: self.skips.subscribe(),
                manual: self.manual.subscribe(),
                me: ME.into(),
            }
        }

        pub(crate) fn request(
            &self,
            keys: &[PrKey],
            label: &str,
        ) -> Result<StoreRequest, sanic_web::IntakeRefusal> {
            Ok(StoreRequest {
                keys: bounded(keys.to_vec())?,
                into: Target::Named(name(label)),
                stack: false,
                source: Some("Quinn's Slack post".into()),
                queue: self.queue(),
            })
        }

        pub(crate) async fn intake(&mut self, keys: &[PrKey], label: &str) -> Intake {
            let request = match self.request(keys, label) {
                Ok(request) => request,
                Err(refused) => return Intake::Refused(refused),
            };
            let (reply, answer) = oneshot::channel();
            let ask = IntakeAsk::Store { request, reply };
            serve(&mut self.poller, ask).await.unwrap();
            match answer.await.unwrap().unwrap() {
                Added::Done(done) => Intake::Done(done),
                Added::RateLimited(wait) => Intake::RateLimited(wait),
                Added::Shut => panic!("the group isn't open"),
            }
        }

        /// [`Rig::intake`] without the reply, with `decided` run between
        /// the decision and the queueing.
        pub(crate) async fn intake_deciding(
            &mut self,
            keys: &[PrKey],
            label: &str,
            decided: impl FnOnce(&Mutex<Store>),
        ) -> Intake {
            let request = match self.request(keys, label) {
                Ok(request) => request,
                Err(refused) => return Intake::Refused(refused),
            };
            let (added, _) = add_batch(&mut self.poller, &request, || false, decided)
                .await
                .unwrap()
                .unwrap();
            Intake::Done(batch_of(added))
        }

        /// Everything the batch's `Intaken` says, as one value: the outcome
        /// of each PR by number.
        pub(crate) fn queue_order(&self) -> Vec<(String, u32)> {
            self.view()
                .run_queue()
                .unwrap()
                .into_iter()
                .map(|entry| (entry.key.repo.to_string(), entry.key.number))
                .collect()
        }
    }

    /// A queue phase over a store of its own, for asks that never get that far.
    pub(crate) fn idle_queue() -> Queue {
        Queue {
            store: Arc::new(Mutex::new(Store::open_in_memory().unwrap())),
            runs: mpsc::unbounded_channel().0,
            skips: watch::channel(SkipRules::default()).1,
            manual: watch::channel(ManualReviews::default()).1,
            me: ME.into(),
        }
    }

    pub(crate) fn name(text: &str) -> LabelName {
        LabelName::parse(text).unwrap()
    }

    fn batch_of(added: Added) -> Intaken {
        match added {
            Added::Done(done) => done,
            other => panic!("{other:?}"),
        }
    }

    pub(crate) fn done(intake: Intake) -> Intaken {
        match intake {
            Intake::Done(done) => done,
            other => panic!("{other:?}"),
        }
    }

    fn outcome_of(done: &Intaken, key: &PrKey) -> Outcome {
        done.outcomes
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, outcome)| outcome.clone())
            .unwrap()
    }

    fn row_outcome(preview: &Preview, key: &PrKey) -> Outcome {
        preview
            .rows
            .iter()
            .find(|row| row.key == *key)
            .map(|row| row.outcome.clone())
            .unwrap()
    }

    /// `snapshot` with `reviews`' PR number's head checked out.
    fn reviewed_by(author: &str, state: ReviewState, head: &str) -> Review {
        Review {
            id: format!("r-{author}-{head}"),
            author: author.into(),
            state,
            body: "Looks fine.".into(),
            submitted_at: "2026-09-23T12:00:00Z".into(),
            commit: Some(head.into()),
            by_bot: false,
        }
    }

    fn finished() -> ReviewResult {
        ReviewResult {
            summary: "Fine.".into(),
            summary_note: None,
            verdict: Verdict::Comment,
            comments: vec![],
            session_id: None,
            transcript_path: "t".into(),
            resumed_from: None,
        }
    }

    /// Tracks `snap` the way a poll does, under `label` if one is given,
    /// which pins it.
    fn track(rig: &mut Rig, snap: &PrSnapshot, label: Option<LabelId>) {
        rig.poller
            .store_mut()
            .record_whole_labelled(snap, None, ME, "default", &[], label)
            .unwrap();
    }

    fn open_label(rig: &mut Rig, text: &str) -> LabelId {
        rig.poller
            .store_mut()
            .create_or_reuse_label(&name(text), None, LabelKind::Review)
            .unwrap()
            .0
    }

    #[test]
    fn the_rows_are_tested_in_order_and_a_pin_takes_a_slot_only_where_it_reaches() {
        let queued = Facts {
            run: Some(RunOnHead {
                running: true,
                held: None,
            }),
            ..plain()
        };
        // Row order: each fact hides the ones after it.
        let mut slots = CapSlots::new(0);
        let all = [
            (Facts::gone(), Outcome::NotVisible),
            (
                Facts {
                    profile: None,
                    ..plain()
                },
                Outcome::NoProfile,
            ),
            (
                Facts {
                    closed_as: Some(ClosedAs::Merged),
                    yours: true,
                    ..plain()
                },
                Outcome::Merged,
            ),
            (
                Facts {
                    closed_as: Some(ClosedAs::Closed),
                    ..plain()
                },
                Outcome::Closed,
            ),
            (
                Facts {
                    yours: true,
                    archived: true,
                    ..plain()
                },
                Outcome::Yours,
            ),
            (
                Facts {
                    archived: true,
                    run: queued.run,
                    ..plain()
                },
                Outcome::Archived,
            ),
            (
                queued.clone(),
                Outcome::AlreadyQueued {
                    running: true,
                    held: None,
                },
            ),
            (
                Facts {
                    succeeded: true,
                    skip: Some("it's a draft".into()),
                    ..plain()
                },
                Outcome::AlreadyReviewed,
            ),
            (
                Facts {
                    skip: Some("it's a draft".into()),
                    ..plain()
                },
                Outcome::Skipped("it's a draft".into()),
            ),
            (plain(), Outcome::WillQueue { held: None }),
        ];
        for (facts, expected) in all {
            assert_eq!(outcome(&facts, &mut slots), expected, "{facts:?}");
        }
        // Only the four from "already queued" on took a slot.
        assert_eq!(slots.0, 4);
    }

    /// A PR that will queue a review.
    fn plain() -> Facts {
        Facts {
            visible: true,
            profile: Some("default".into()),
            closed_as: None,
            yours: false,
            archived: false,
            pin: PinState::Wants,
            run: None,
            succeeded: false,
            reviewed_by_me: false,
            skip: None,
            will_hold: None,
            title: Some("t".into()),
            author: Some("alice".into()),
            stack: None,
        }
    }

    #[tokio::test]
    async fn preview_rows_follow_the_table_order() {
        let github = FakeGithub::default();
        let (mut rig, _runs) = Rig::new(github, "[review_requests]\nskip_titles = [\"wip*\"]\n");
        rig.manual.send_replace(ManualReviews::runner(true));
        let label = open_label(&mut rig, "fill");
        let rows = rig.pr("org/other", 1, "alice");
        // 1: not visible, 2: no profile, 3: merged, 4: closed, 5: yours.
        let hidden = key("org/other", 100);
        let outside = rig.pr("elsewhere/x", 2, "alice");
        let merged = rig.pr("org/other", 3, "alice");
        rig.github()
            .closed
            .borrow_mut()
            .insert(merged.clone(), true);
        let closed = rig.pr("org/other", 4, "alice");
        rig.github()
            .closed
            .borrow_mut()
            .insert(closed.clone(), false);
        let yours = rig.pr("org/other", 5, "me");
        // 6: archived, tracked.
        let archived = rig.pr("org/other", 6, "alice");
        let snap = rig.github().prs.borrow()[&archived].clone();
        track(&mut rig, &snap, Some(label));
        // 8: already queued (held), tracked and pinned.
        let queued = rig.pr("org/other", 8, "alice");
        let snap = rig.github().prs.borrow()[&queued].clone();
        track(&mut rig, &snap, Some(label));
        {
            let mut store = rig.run_store.lock().unwrap();
            let req = store.review_request(&queued).unwrap().unwrap();
            store.queue_review(&req).unwrap().unwrap();
        }
        // 9: reviewed by you on its head, tracked and pinned.
        let reviewed = rig.pr("org/other", 9, "alice");
        rig.edit(&reviewed, |s| {
            s.reviews
                .push(reviewed_by(ME, ReviewState::Commented, "h1"));
        });
        let snap = rig.github().prs.borrow()[&reviewed].clone();
        track(&mut rig, &snap, Some(label));
        // 10: skipped by a title glob, tracked and pinned.
        let skipped = rig.pr("org/other", 10, "alice");
        rig.edit(&skipped, |s| s.title = "wip: draft of it".into());
        let snap = rig.github().prs.borrow()[&skipped].clone();
        track(&mut rig, &snap, Some(label));
        // Pins up to one short of the cap, the three above included.
        for number in 200..(200 + MAX_LABEL_PINNED - 4) {
            let other = rig.pr("org/other", number, "alice");
            let snap = rig.github().prs.borrow()[&other].clone();
            track(&mut rig, &snap, Some(label));
        }
        // Last, since archiving the only member would close the label.
        rig.poller
            .store_mut()
            .set_archived(&archived, true, ME)
            .unwrap();
        let will_queue = rig.pr("org/other", 11, "alice");
        // 7: over the cap, after the PR that takes the last slot.
        let over_cap = rig.pr("org/other", 12, "alice");
        let _ = rows;

        let pasted = [
            hidden.clone(),
            outside.clone(),
            merged.clone(),
            closed.clone(),
            yours.clone(),
            archived.clone(),
            queued.clone(),
            reviewed.clone(),
            skipped.clone(),
            will_queue.clone(),
            over_cap.clone(),
        ];
        let preview = rig.rows(&pasted).await;
        let held = Some(Held::Manual);
        let expected = [
            (&hidden, Outcome::NotVisible),
            (&outside, Outcome::NoProfile),
            (&merged, Outcome::Merged),
            (&closed, Outcome::Closed),
            (&yours, Outcome::Yours),
            (&archived, Outcome::Archived),
            (
                &queued,
                Outcome::AlreadyQueued {
                    running: false,
                    held,
                },
            ),
            (&reviewed, Outcome::AlreadyReviewed),
            (&skipped, Outcome::Skipped("title matches `wip*`".into())),
            (&will_queue, Outcome::WillQueue { held }),
            (&over_cap, Outcome::OverCap),
        ];
        for (key, outcome) in expected {
            assert_eq!(row_outcome(&preview, key), outcome, "{}", key.url());
        }
        // Labelled: from merged on, nine of the eleven; one review queued,
        // and held.
        assert_eq!((preview.adds, preview.queues, preview.held), (9, 1, 1));
        // The titles of what can be seen are there; a hidden PR has none.
        let first = &preview.rows[0];
        assert_eq!(
            (first.title.as_deref(), first.author.as_deref()),
            (None, None)
        );
    }

    #[tokio::test]
    async fn preview_writes_nothing() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let open = rig.pr("org/other", 1, "alice");
        let merged = rig.pr("org/other", 2, "alice");
        rig.github()
            .closed
            .borrow_mut()
            .insert(merged.clone(), true);
        let hidden = key("org/other", 3);
        // Tracked, open as far as the store knows, but GitHub has it merged;
        // in a stack, so the preview reads it.
        let tracked = rig.pr("org/other", 4, "alice");
        rig.edit(&tracked, |snap| {
            snap.stack = Some(GitHubStack {
                place: sanic_core::stack::StackPlace {
                    number: 1,
                    position: 1,
                    size: 2,
                },
                members: vec![],
            });
        });
        let snap = rig.github().prs.borrow()[&tracked].clone();
        track(&mut rig, &snap, None);
        rig.github()
            .closed
            .borrow_mut()
            .insert(tracked.clone(), true);
        let preview = rig
            .rows(&[
                open.clone(),
                merged.clone(),
                hidden.clone(),
                tracked.clone(),
            ])
            .await;
        assert_eq!(preview.rows.len(), 4);
        assert_eq!(row_outcome(&preview, &tracked), Outcome::Merged);
        let store = rig.view();
        assert_eq!(store.tracked_prs().unwrap(), 1);
        assert!(store.labels(false).unwrap().is_empty());
        assert!(store.labels(true).unwrap().is_empty());
        assert!(store.run_queue().unwrap().is_empty());
        assert!(store.queued_reviews().unwrap().is_empty());
        assert_eq!(store.label_pinned_count().unwrap(), 0);
        assert!(store.pinned_prs().unwrap().is_empty());
        // Nothing found closed was recorded, tracked or not.
        for key in [&open, &merged, &hidden, &tracked] {
            assert_eq!(store.closed_as(key).unwrap(), None, "{}", key.url());
            assert_eq!(store.closed_at(key).unwrap(), None, "{}", key.url());
        }
        assert!(store.is_polled(&tracked, None).unwrap());
    }

    fn merged_prs(rig: &Rig, count: u32) -> Vec<PrKey> {
        (1..=count)
            .map(|n| {
                let key = rig.pr("org/other", n, "alice");
                rig.github().closed.borrow_mut().insert(key.clone(), true);
                key
            })
            .collect()
    }

    #[tokio::test]
    async fn preview_of_8_untracked_merged_prs_is_one_request() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let pasted = merged_prs(&rig, 8);
        let preview = rig.rows(&pasted).await;
        assert_eq!(
            *rig.github().requests.borrow(),
            [Req::Briefs(pasted.clone())]
        );
        let rows: Vec<_> = preview
            .rows
            .iter()
            .map(|row| {
                (
                    row.key.clone(),
                    row.title.clone().unwrap(),
                    row.author.clone().unwrap(),
                    row.outcome.clone(),
                )
            })
            .collect();
        let expected: Vec<_> = pasted
            .iter()
            .map(|key| {
                (
                    key.clone(),
                    format!("PR {}", key.number),
                    "alice".to_owned(),
                    Outcome::Merged,
                )
            })
            .collect();
        assert_eq!(rows, expected);
        assert_eq!((preview.adds, preview.queues), (8, 0));
    }

    #[tokio::test]
    async fn preview_mix_reads_only_what_it_needs() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        // Open in a repo with a path-scoped entry: its files decide.
        let scoped = rig.pr("org/repo", 1, "alice");
        rig.edit(&scoped, |snap| snap.files = Some(vec!["ring/x.rs".into()]));
        let elsewhere = rig.pr("org/other", 2, "alice");
        let draft = rig.pr("org/other", 3, "alice");
        rig.edit(&draft, |snap| snap.is_draft = true);
        let merged = rig.pr("org/other", 4, "alice");
        let closed = rig.pr("org/other", 5, "alice");
        {
            let mut found = rig.github().closed.borrow_mut();
            found.insert(merged.clone(), true);
            found.insert(closed.clone(), false);
        }
        let hidden = key("org/other", 6);
        // Tracked and polled: the store answers.
        let stored = rig.pr("org/other", 7, "alice");
        let snap = rig.github().prs.borrow()[&stored].clone();
        track(&mut rig, &snap, None);
        // Tracked, but in a GitHub stack, whose members only GitHub lists.
        let stacked = rig.pr("org/other", 8, "alice");
        let place = |position| sanic_core::stack::StackPlace {
            number: 3,
            position,
            size: 3,
        };
        rig.edit(&stacked, |snap| {
            snap.stack = Some(GitHubStack {
                place: place(2),
                members: [(1, 9), (2, 8), (3, 10)]
                    .map(|(position, number)| StackMember { position, number })
                    .to_vec(),
            });
        });
        let snap = rig.github().prs.borrow()[&stacked].clone();
        track(&mut rig, &snap, None);

        let pasted = [
            scoped.clone(),
            elsewhere.clone(),
            draft.clone(),
            merged.clone(),
            closed.clone(),
            hidden.clone(),
            stored.clone(),
            stacked.clone(),
        ];
        let preview = rig.rows(&pasted).await;
        let skipped = row_outcome(&preview, &draft);
        assert!(
            matches!(&skipped, Outcome::Skipped(why) if why.contains("draft")),
            "{skipped:?}"
        );
        let expected = [
            (&scoped, Outcome::WillQueue { held: None }),
            (&elsewhere, Outcome::WillQueue { held: None }),
            (&merged, Outcome::Merged),
            (&closed, Outcome::Closed),
            (&hidden, Outcome::NotVisible),
            (&stored, Outcome::WillQueue { held: None }),
            (&stacked, Outcome::WillQueue { held: None }),
        ];
        for (key, outcome) in expected {
            assert_eq!(row_outcome(&preview, key), outcome, "{}", key.url());
        }
        // The stack's other members are listed, from the brief.
        let siblings: Vec<_> = preview
            .siblings
            .iter()
            .map(|s| (s.key.number, s.position, s.of.number))
            .collect();
        assert_eq!(siblings, [(9, 1, 8), (10, 3, 8)]);
        assert_eq!(
            preview
                .rows
                .iter()
                .find(|r| r.key == stacked)
                .unwrap()
                .stack,
            Some(place(2))
        );
        // One batch of everything the store couldn't answer, and the files
        // of the one open PR whose profile depends on them.
        assert_eq!(
            *rig.github().requests.borrow(),
            [
                Req::Briefs(vec![
                    scoped.clone(),
                    elsewhere,
                    draft,
                    merged,
                    closed,
                    hidden,
                    stacked
                ]),
                Req::Files(scoped),
            ]
        );
    }

    #[tokio::test]
    async fn preview_rate_limited_in_the_second_batch_writes_nothing() {
        let (rig, _runs) = Rig::new(FakeGithub::default(), "");
        let pasted: Vec<PrKey> = (1..=30).map(|n| rig.pr("org/other", n, "alice")).collect();
        rig.github()
            .brief_rate_limit
            .set(Some((1, Duration::from_secs(90))));
        let forwarded = std::cell::Cell::new(None);
        let answer = rig
            .preview_hitting(&pasted, None, |err| {
                if let ApiError::RateLimited { retry_after } = err {
                    forwarded.set(Some(*retry_after));
                }
            })
            .await
            .unwrap();
        assert_eq!(answer, Previewed::RateLimited(Duration::from_secs(90)));
        assert_eq!(forwarded.get(), Some(Duration::from_secs(90)));
        // Only the first 25 were read.
        assert_eq!(
            *rig.github().requests.borrow(),
            [Req::Briefs(pasted[..25].to_vec())]
        );
        let store = rig.view();
        assert_eq!(store.tracked_prs().unwrap(), 0);
        assert!(store.labels(false).unwrap().is_empty());
        for key in &pasted {
            assert_eq!(store.closed_at(key).unwrap(), None);
        }
    }

    #[tokio::test]
    async fn preview_while_paused_makes_no_request() {
        let (rig, _runs) = Rig::new(FakeGithub::default(), "");
        let pasted: Vec<PrKey> = (1..=3).map(|n| rig.pr("org/other", n, "alice")).collect();
        let hit = std::cell::Cell::new(false);
        let answer = rig
            .preview_hitting(&pasted, Some(Duration::from_secs(55)), |_| hit.set(true))
            .await
            .unwrap();
        assert_eq!(answer, Previewed::RateLimited(Duration::from_secs(55)));
        assert!(rig.github().requests.borrow().is_empty());
        assert!(!hit.get());
    }

    #[tokio::test]
    async fn a_rejected_token_in_a_preview_is_an_error_and_is_forwarded() {
        let (rig, _runs) = Rig::new(FakeGithub::default(), "");
        let pasted = [key("org/other", 1)];
        rig.github().brief_unauthorized.set(true);
        let forwarded = std::cell::Cell::new(false);
        let err = rig
            .preview_hitting(&pasted, None, |err| {
                forwarded.set(matches!(err, ApiError::Unauthorized));
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("rejected the token"), "{err}");
        assert!(forwarded.get());
    }

    #[tokio::test]
    async fn a_rate_limit_during_a_previews_file_fetch_answers_with_the_wait() {
        let (rig, _runs) = Rig::new(FakeGithub::default(), "");
        let scoped = rig.pr("org/repo", 1, "alice");
        rig.github()
            .files_rate_limit
            .set(Some(Duration::from_secs(40)));
        let answer = rig
            .preview_hitting(std::slice::from_ref(&scoped), None, |_| {})
            .await
            .unwrap();
        assert_eq!(answer, Previewed::RateLimited(Duration::from_secs(40)));
    }

    type Edit = Box<dyn Fn(&mut PrSnapshot)>;

    /// Everything of a PR a preview decides on is in its brief.
    #[test]
    fn brief_facts_match_full_snapshot_facts() {
        let (rig, _runs) = Rig::new(FakeGithub::default(), "");
        let backend = TeamRef::new("org", "backend");
        let teams: HashSet<TeamRef> = [backend.clone()].into();
        let comment = |id: &str| sanic_core::pr::Comment {
            id: id.into(),
            author: "bob".into(),
            body: "hm".into(),
            created_at: "2026-09-23T10:00:00Z".into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        };
        let variants: Vec<(&str, Edit)> = vec![
            ("plain", Box::new(|_| {})),
            ("asked directly", Box::new(|s| s.review_requested = true)),
            (
                "asked as a team you're in",
                Box::new(move |s| s.requested_teams = vec![TeamRef::new("org", "backend")]),
            ),
            (
                "approved by you on the head",
                Box::new(|s| s.reviews = vec![reviewed_by(ME, ReviewState::Approved, "h1")]),
            ),
            (
                "approved by you before the head moved",
                Box::new(|s| s.reviews = vec![reviewed_by(ME, ReviewState::Approved, "old")]),
            ),
            (
                "commented by someone else on the head",
                Box::new(|s| s.reviews = vec![reviewed_by("carol", ReviewState::Commented, "h1")]),
            ),
            (
                "reviewed by a bot",
                Box::new(|s| {
                    let mut review = reviewed_by("ci", ReviewState::Approved, "h1");
                    review.by_bot = true;
                    s.reviews = vec![review];
                }),
            ),
            ("a draft", Box::new(|s| s.is_draft = true)),
            ("yours", Box::new(|s| s.author = ME.into())),
            (
                "stacked",
                Box::new(|s| {
                    s.stack = Some(GitHubStack {
                        place: sanic_core::stack::StackPlace {
                            number: 1,
                            position: 2,
                            size: 2,
                        },
                        members: vec![StackMember {
                            position: 1,
                            number: 1,
                        }],
                    });
                }),
            ),
        ];
        let env = rig.env();
        for (n, (name, edit)) in (1..).zip(&variants) {
            let key = rig.pr("org/other", n, "alice");
            // A conversation and a request history, which a brief leaves out.
            rig.edit(&key, |snap| {
                edit(snap);
                snap.threads[0].comments = vec![comment("c1")];
            });
            let mut full = rig.github().prs.borrow()[&key].clone();
            let PrFetch::Open(mut brief) = rig.github().brief_of(&key) else {
                panic!("{name}: not open");
            };
            assert!(brief.threads[0].comments.is_empty(), "{name}");
            for snap in [&mut full, &mut *brief] {
                crate::poll::fill_requests(rig.poller.config(), &teams, ME, snap);
            }
            let store = rig.poller.store();
            let facts = |snap: &PrSnapshot| {
                facts_from_snapshot(store, snap, None, Some("default"), ME, &env).unwrap()
            };
            assert_eq!(facts(&brief), facts(&full), "{name}");
        }
    }

    /// A PR's author can't review it: their own review on its head neither
    /// counts as yours, on your PR, nor skips someone else's PR as
    /// reviewed, from GitHub or from the store.
    #[test]
    fn the_authors_own_review_is_not_a_review() {
        let (rig, _runs) = Rig::new(FakeGithub::default(), "");
        let env = rig.env();
        for (n, author) in (1..).zip([ME, "alice"]) {
            let key = rig.pr("org/other", n, author);
            rig.edit(&key, |snap| {
                snap.reviews = vec![reviewed_by(author, ReviewState::Commented, "h1")];
            });
            let snap = rig.github().prs.borrow()[&key].clone();
            let store = rig.poller.store();
            let fetched =
                facts_from_snapshot(store, &snap, None, Some("default"), ME, &env).unwrap();
            assert!(!fetched.reviewed_by_me, "{author}");
            assert_eq!(fetched.skip, None, "{author}");
            let mut stored = rig.view();
            stored.record_whole(&snap, ME, "default", &[]).unwrap();
            let stored = facts_from_store(&stored, &key, ME, &env).unwrap().unwrap();
            assert!(!stored.reviewed_by_me, "{author}");
            // Your own PR is skipped as yours from the store, never as reviewed.
            let skip = stored.skip.unwrap_or_default();
            assert!(!skip.contains("reviewed"), "{author}: {skip}");
        }
    }

    #[tokio::test]
    async fn add_of_8_untracked_merged_prs_is_one_request() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        let pasted = merged_prs(&rig, 8);
        let done = done(rig.intake(&pasted, "Done already").await);
        assert_eq!(
            *rig.github().requests.borrow(),
            [Req::Briefs(pasted.clone())]
        );
        assert_eq!((done.added, done.queued), (8, 0));
        assert!(
            pasted
                .iter()
                .all(|key| outcome_of(&done, key) == Outcome::Merged)
        );
        assert!(done.closed);
        let store = rig.view();
        let labels = store.labels(true).unwrap();
        assert_eq!((labels.len(), labels[0].members), (1, 8));
        assert_eq!(labels[0].closed_why, Some(ClosedWhy::Done));
        for key in &pasted {
            assert_eq!(store.closed_as(key).unwrap(), Some(ClosedAs::Merged));
            // Stored from the brief: shown, but no baseline for a reopening.
            assert_eq!(
                store.pr_summary(key).unwrap().unwrap().title,
                format!("PR {}", key.number)
            );
            assert_eq!(store.known(key).unwrap(), None);
            assert!(store.closed_at(key).unwrap().is_some());
        }
        assert_eq!(store.label_pinned_count().unwrap(), 0);
        assert!(runs.try_recv().is_err());
    }

    #[tokio::test]
    async fn add_marks_a_listed_authors_pr() {
        let auto = "[runner]\nauto_review_authors = [\"alice\"]\n";
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), auto);
        let (listed, other) = (
            rig.pr("org/other", 1, "alice"),
            rig.pr("org/other", 2, "bob"),
        );
        done(rig.intake(&[listed.clone(), other.clone()], "Rings").await);
        let flag = |key| rig.view().known(key).unwrap().unwrap().listed_author;
        assert!(flag(&listed));
        assert!(!flag(&other));
        // It's the baseline, so its next refresh raises nothing.
        let refreshed = rig.poller.refresh(&listed).await.unwrap().unwrap();
        assert!(refreshed.triggers.is_empty(), "{:?}", refreshed.triggers);
    }

    #[tokio::test]
    async fn add_fetches_summaries_of_open_prs_only() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let open: Vec<PrKey> = (1..=2).map(|n| rig.pr("org/other", n, "alice")).collect();
        let merged: Vec<PrKey> = (3..=8)
            .map(|n| {
                let key = rig.pr("org/other", n, "alice");
                rig.github().closed.borrow_mut().insert(key.clone(), true);
                key
            })
            .collect();
        // Merged first and last, so paste order isn't just open then closed.
        let pasted: Vec<PrKey> = merged[..3]
            .iter()
            .chain(&open)
            .chain(&merged[3..])
            .cloned()
            .collect();
        let done = done(rig.intake(&pasted, "Mixed").await);
        assert_eq!(
            *rig.github().requests.borrow(),
            [
                Req::Briefs(pasted.clone()),
                Req::Summaries(vec![open[0].clone()]),
                Req::Summaries(vec![open[1].clone()]),
            ]
        );
        assert_eq!((done.added, done.queued), (8, 2));
        let store = rig.view();
        assert!(store.known(&open[0]).unwrap().is_some());
        assert_eq!(store.known(&merged[0]).unwrap(), None);
    }

    #[tokio::test]
    async fn add_rate_limited_mid_batch_writes_no_labels() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        let pasted: Vec<PrKey> = (1..=30).map(|n| rig.pr("org/other", n, "alice")).collect();
        rig.github()
            .brief_rate_limit
            .set(Some((1, Duration::from_secs(90))));
        let refused = rig.intake(&pasted, "Batch").await;
        assert_eq!(refused, Intake::RateLimited(Duration::from_secs(90)));
        // And again, in the first summary of an open PR.
        rig.github().brief_rate_limit.set(None);
        rig.github()
            .pr_rate_limit
            .set(Some((1, Duration::from_secs(45))));
        let refused = rig.intake(&pasted[..3], "Batch").await;
        assert_eq!(refused, Intake::RateLimited(Duration::from_secs(45)));
        let store = rig.view();
        assert_eq!(store.tracked_prs().unwrap(), 0);
        assert!(store.labels(false).unwrap().is_empty());
        assert!(store.labels(true).unwrap().is_empty());
        assert!(store.run_queue().unwrap().is_empty());
        assert!(runs.try_recv().is_err());
    }

    #[tokio::test]
    async fn preview_lists_unpasted_stack_siblings() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let middle = rig.pr("org/other", 11, "alice");
        let place = |position| sanic_core::stack::StackPlace {
            number: 5,
            position,
            size: 3,
        };
        rig.edit(&middle, |snap| {
            snap.stack = Some(GitHubStack {
                place: place(2),
                members: [(1, 10), (2, 11), (3, 12)]
                    .map(|(position, number)| StackMember { position, number })
                    .to_vec(),
            });
        });
        let top = rig.pr("org/other", 12, "alice");
        rig.edit(&top, |snap| snap.stack = None);
        let preview = rig.rows(&[middle.clone(), top.clone()]).await;
        // #12 was pasted, so only #10 is left out.
        let siblings: Vec<_> = preview
            .siblings
            .iter()
            .map(|s| (s.key.number, s.position, s.of.number))
            .collect();
        assert_eq!(siblings, [(10, 1, 11)]);
        let row = preview.rows.iter().find(|r| r.key == middle).unwrap();
        assert_eq!(row.stack, Some(place(2)));
    }

    #[tokio::test]
    async fn intake_queues_stacks_bottom_first() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let a = |number| key("org/other", number);
        let b = key("org/third", 5);
        let place = |position| sanic_core::stack::StackPlace {
            number: 7,
            position,
            size: 3,
        };
        for (number, position) in [(12, 3), (10, 1), (11, 2)] {
            rig.pr("org/other", number, "alice");
            rig.edit(&a(number), |snap| {
                snap.stack = Some(GitHubStack {
                    place: place(position),
                    members: vec![],
                });
            });
        }
        rig.pr("org/other", 20, "alice");
        rig.pr("org/third", 5, "alice");
        // Paste order: the top of the stack first, then another repo, then a
        // loose PR, then the rest of the stack.
        let pasted = [a(12), b.clone(), a(20), a(10), a(11)];
        let done = done(rig.intake(&pasted, "Stack").await);
        assert_eq!(done.queued, 5);
        assert_eq!(
            rig.queue_order(),
            [
                ("org/other".to_owned(), 10),
                ("org/other".to_owned(), 11),
                ("org/other".to_owned(), 12),
                ("org/other".to_owned(), 20),
                ("org/third".to_owned(), 5),
            ]
        );
    }

    /// A PR nothing knew brings the members of its stack the store answers
    /// for, and their reviews are queued as a paste of them all would be:
    /// the bottom first.
    #[tokio::test]
    async fn an_unseen_prs_stack_joins_with_it_and_is_queued_bottom_first() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let prs = [10, 11, 12].map(|number| rig.pr("org/other", number, "alice"));
        for (key, position) in prs.iter().zip(1..) {
            rig.edit(key, |snap| {
                snap.stack = Some(GitHubStack {
                    place: sanic_core::stack::StackPlace {
                        number: 7,
                        position,
                        size: 3,
                    },
                    members: vec![],
                });
            });
        }
        for key in &prs[..2] {
            let snap = rig.github().prs.borrow()[key].clone();
            let mut store = rig.run_store.lock().unwrap();
            store.record_whole(&snap, ME, "p", &[]).unwrap();
        }
        let request = StoreRequest {
            stack: true,
            ..rig.request(&prs[2..], "Stack").unwrap()
        };
        let (added, _) = add_batch(&mut rig.poller, &request, || false, |_| {})
            .await
            .unwrap()
            .unwrap();
        let done = batch_of(added);
        assert_eq!((done.added, done.queued), (3, 3));
        assert_eq!(done.joined.len(), 3);
        assert_eq!(
            rig.queue_order(),
            [10, 11, 12].map(|n| ("org/other".to_owned(), n))
        );
    }

    /// A batch for a group by id joins it under the name it has now, and
    /// writes nothing once it's ungrouped, not even a group of its name.
    #[tokio::test]
    async fn a_batch_for_a_group_by_id_follows_a_rename_and_not_an_ungroup() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let [first, second, third] = [1, 2, 3].map(|number| rig.pr("org/other", number, "alice"));
        let group = done(rig.intake(std::slice::from_ref(&first), "rings").await).label;
        let by_id = |rig: &Rig, key: &PrKey| StoreRequest {
            into: Target::Open(group),
            ..rig.request(std::slice::from_ref(key), "rings").unwrap()
        };
        rig.view().rename_label(group, &name("emeralds")).unwrap();
        let request = by_id(&rig, &second);
        let (added, _) = add_batch(&mut rig.poller, &request, || false, |_| {})
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch_of(added).label, group);
        assert_eq!(
            rig.view().membership(&second).unwrap().unwrap().name,
            "emeralds"
        );

        rig.view().close_label(group).unwrap();
        let request = by_id(&rig, &third);
        let (added, _) = add_batch(&mut rig.poller, &request, || false, |_| {})
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(added, Added::Shut), "{added:?}");
        let store = rig.view();
        assert!(store.labels(false).unwrap().is_empty());
        assert!(store.pr_summary(&third).unwrap().is_none());
    }

    #[tokio::test]
    async fn intake_skips_a_head_already_reviewed() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        let first = done(rig.intake(std::slice::from_ref(&pr), "Batch").await);
        assert_eq!(first.queued, 1);
        // The review runs and succeeds.
        let id = {
            let mut store = rig.run_store.lock().unwrap();
            let run = store.queued_review(&pr).unwrap().unwrap();
            assert!(store.claim_run(run.id).unwrap());
            store.finish_review(run.id, &finished()).unwrap();
            run.id
        };
        let again = done(rig.intake(std::slice::from_ref(&pr), "Batch").await);
        assert_eq!(outcome_of(&again, &pr), Outcome::AlreadyReviewed);
        assert_eq!((again.queued, again.added), (0, 1));
        // The preview says so too, and no second run was queued.
        let preview = rig.rows(std::slice::from_ref(&pr)).await;
        assert_eq!(row_outcome(&preview, &pr), Outcome::AlreadyReviewed);
        let store = rig.view();
        assert_eq!(store.review_runs(&pr).unwrap().len(), 1);
        assert_eq!(store.review_runs(&pr).unwrap()[0].id, id);
    }

    #[tokio::test]
    async fn intake_queues_and_holds_a_list_only_authors_pr() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        rig.manual.send_replace(ManualReviews {
            auto: AuthorList::default(),
            other_authors: OtherAuthors::List,
            ..ManualReviews::runner(true)
        });
        let pr = rig.pr("org/other", 1, "stranger");
        let done = done(rig.intake(std::slice::from_ref(&pr), "Batch").await);
        assert_eq!(
            outcome_of(&done, &pr),
            Outcome::WillQueue {
                held: Some(Held::Manual)
            }
        );
        assert_eq!((done.queued, done.held), (1, 1));
        let run = runs.try_recv().unwrap();
        assert_eq!(run.request.key, pr);
    }

    #[tokio::test]
    async fn intake_drops_a_pr_merged_since_the_preview() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        // Tracked and polled, as a poll leaves it.
        let snap = rig.github().prs.borrow()[&pr].clone();
        track(&mut rig, &snap, None);
        let preview = rig.rows(std::slice::from_ref(&pr)).await;
        assert_eq!(
            row_outcome(&preview, &pr),
            Outcome::WillQueue { held: None }
        );
        // It merges, and a refresh records that.
        rig.github().closed.borrow_mut().insert(pr.clone(), true);
        assert!(rig.poller.refresh(&pr).await.unwrap().is_none());

        let done = done(rig.intake(std::slice::from_ref(&pr), "Batch").await);
        assert_eq!(outcome_of(&done, &pr), Outcome::Merged);
        assert_eq!((done.added, done.queued), (1, 0));
        let store = rig.view();
        assert_eq!(store.closed_as(&pr).unwrap(), Some(ClosedAs::Merged));
        assert!(!store.is_label_pinned(&pr).unwrap());
        assert!(store.queued_reviews().unwrap().is_empty());
        assert!(runs.try_recv().is_err());
    }

    #[tokio::test]
    async fn intake_drops_a_pr_that_closes_between_storing_and_queueing() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        let closing = pr.clone();
        let done = done(
            rig.intake_deciding(std::slice::from_ref(&pr), "Batch", |store| {
                let mut store = store.lock().unwrap();
                store.mark_closed(&closing, ClosedAs::Closed, ME).unwrap();
                store
                    .remember_closed(&closing, "2026-09-23T00:00:00Z")
                    .unwrap();
            })
            .await,
        );
        // Decided as a review to queue, then dropped by the stale check.
        assert_eq!(outcome_of(&done, &pr), Outcome::Skipped("closed".into()));
        assert_eq!(done.queued, 0);
        assert!(runs.try_recv().is_err());
        assert!(rig.view().queued_reviews().unwrap().is_empty());
    }

    #[tokio::test]
    async fn intake_label_pins_stop_at_the_cap() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        let fill = open_label(&mut rig, "fill");
        for number in 100..(100 + MAX_LABEL_PINNED - 1) {
            let key = rig.pr("org/other", number, "alice");
            let snap = rig.github().prs.borrow()[&key].clone();
            track(&mut rig, &snap, Some(fill));
        }
        assert_eq!(
            rig.view().label_pinned_count().unwrap(),
            MAX_LABEL_PINNED - 1
        );
        let pasted: Vec<PrKey> = (1..=3).map(|n| rig.pr("org/other", n, "alice")).collect();

        let preview = rig.rows(&pasted).await;
        let predicted: Vec<Outcome> = pasted.iter().map(|k| row_outcome(&preview, k)).collect();
        assert_eq!(
            predicted,
            [
                Outcome::WillQueue { held: None },
                Outcome::OverCap,
                Outcome::OverCap
            ]
        );

        let done = done(rig.intake(&pasted, "Batch").await);
        let made: Vec<Outcome> = pasted.iter().map(|k| outcome_of(&done, k)).collect();
        assert_eq!(made, predicted);
        // All three are in the label; only the first is pinned and queued.
        assert_eq!((done.added, done.queued, done.over_cap), (3, 1, 2));
        let store = rig.view();
        assert_eq!(store.label_pinned_count().unwrap(), MAX_LABEL_PINNED);
        assert!(store.is_label_pinned(&pasted[0]).unwrap());
        assert!(!store.is_label_pinned(&pasted[1]).unwrap());
        assert_eq!(store.tracked_prs().unwrap(), MAX_LABEL_PINNED + 2);
        assert_eq!(runs.try_recv().unwrap().request.key, pasted[0]);
        assert!(runs.try_recv().is_err());
    }

    #[tokio::test]
    async fn intake_of_only_merged_prs_creates_a_closed_label() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        let merged = rig.pr("org/other", 1, "alice");
        rig.github()
            .closed
            .borrow_mut()
            .insert(merged.clone(), true);
        let closed = rig.pr("org/other", 2, "alice");
        rig.github()
            .closed
            .borrow_mut()
            .insert(closed.clone(), false);
        let yours = rig.pr("org/other", 3, "me");
        let pasted = [merged.clone(), closed.clone(), yours.clone()];

        let done = done(rig.intake(&pasted, "Done already").await);
        assert_eq!(outcome_of(&done, &merged), Outcome::Merged);
        assert_eq!(outcome_of(&done, &closed), Outcome::Closed);
        // The first PR made it a review label, which yours can't join.
        assert_eq!(
            outcome_of(&done, &yours),
            Outcome::OtherKind(LabelKind::Review)
        );
        assert_eq!((done.added, done.queued), (2, 0));
        assert!(done.closed);
        let store = rig.view();
        assert!(store.labels(false).unwrap().is_empty());
        let labels = store.labels(true).unwrap();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].closed_why, Some(ClosedWhy::Done));
        assert_eq!(labels[0].kind, LabelKind::Review);
        assert_eq!(labels[0].members, 2);
        // Stored as found, and none pinned.
        assert_eq!(store.closed_as(&merged).unwrap(), Some(ClosedAs::Merged));
        assert_eq!(store.closed_as(&closed).unwrap(), Some(ClosedAs::Closed));
        assert_eq!(store.label_pinned_count().unwrap(), 0);
        assert!(runs.try_recv().is_err());
    }

    /// A new label takes the kind of the batch's first visible PR: yours
    /// make a label of your PRs, which pins them and queues nothing, and
    /// never closes by itself. Someone else's PR is refused from it, and an
    /// existing label keeps its kind whatever the batch.
    #[tokio::test]
    async fn intake_of_your_prs_makes_a_label_of_them_that_others_cant_join() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        // In neither of the fake's maps: not visible.
        let gone = PrKey {
            repo: sanic_core::repo::RepoName::new("org", "other"),
            number: 9,
        };
        let yours = rig.pr("org/other", 1, "me");
        let merged = rig.pr("org/other", 2, "Me");
        rig.github()
            .closed
            .borrow_mut()
            .insert(merged.clone(), true);
        let theirs = rig.pr("org/other", 3, "alice");
        let pasted = [gone.clone(), yours.clone(), merged.clone(), theirs.clone()];

        let added = done(rig.intake(&pasted, "sanic rings").await);
        assert_eq!(outcome_of(&added, &gone), Outcome::NotVisible);
        assert_eq!(outcome_of(&added, &yours), Outcome::Yours);
        assert_eq!(outcome_of(&added, &merged), Outcome::Merged);
        assert_eq!(
            outcome_of(&added, &theirs),
            Outcome::OtherKind(LabelKind::Mine)
        );
        assert_eq!((added.added, added.queued), (2, 0));
        assert!(!added.closed, "a label of yours never closes itself");
        let store = rig.view();
        let label = store.label(added.label).unwrap().unwrap();
        assert_eq!(label.kind, LabelKind::Mine);
        assert!(label.is_open());
        assert_eq!(label.members, 2);
        assert_eq!(store.mine_pinned_count().unwrap(), 1);
        assert_eq!(store.label_pinned_count().unwrap(), 0);
        assert!(store.pr_summary(&theirs).unwrap().is_none(), "not stored");
        assert!(runs.try_recv().is_err());

        // Pasted again, others' PR first, the label is still yours.
        let again = done(
            rig.intake(&[theirs.clone(), yours.clone()], "Sanic Rings")
                .await,
        );
        assert_eq!(
            outcome_of(&again, &theirs),
            Outcome::OtherKind(LabelKind::Mine)
        );
        assert_eq!(outcome_of(&again, &yours), Outcome::Yours);
        assert!(runs.try_recv().is_err());
    }

    #[tokio::test]
    async fn intake_refuses_with_the_wait_under_a_rate_limit() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        let pasted: Vec<PrKey> = (1..=3).map(|n| rig.pr("org/other", n, "alice")).collect();
        // The preview's brief request is rate limited, and so is the
        // second summary of an Add.
        rig.github()
            .brief_rate_limit
            .set(Some((0, Duration::from_secs(90))));
        rig.github()
            .pr_rate_limit
            .set(Some((1, Duration::from_secs(90))));

        let wait = match rig.preview(&pasted).await {
            Previewed::RateLimited(wait) => wait,
            other @ Previewed::Rows(_) => panic!("{other:?}"),
        };
        assert_eq!(wait, Duration::from_secs(90));
        rig.github().brief_rate_limit.set(None);
        let refused = rig.intake(&pasted, "Batch").await;
        assert_eq!(refused, Intake::RateLimited(Duration::from_secs(90)));
        // Nothing was written, though the first PR was fetched.
        let store = rig.view();
        assert_eq!(store.tracked_prs().unwrap(), 0);
        assert!(store.labels(false).unwrap().is_empty());
        assert!(store.run_queue().unwrap().is_empty());
        assert!(runs.try_recv().is_err());
    }

    #[test]
    fn intake_refuses_more_than_50_prs_and_none() {
        let keys =
            |count: u32| -> Vec<PrKey> { (1..=count).map(|n| key("org/other", n)).collect() };
        assert_eq!(bounded(keys(51)).unwrap_err(), IntakeRefusal::TooManyPrs);
        assert_eq!(bounded(keys(50)).unwrap().len(), 50);
        assert_eq!(bounded(vec![]).unwrap_err(), IntakeRefusal::NoPrs);
        // A PR pasted twice counts once: 51 pastes of 50 PRs are fine.
        let mut twice = keys(50);
        twice.push(key("org/other", 1));
        assert_eq!(bounded(twice).unwrap().len(), 50);
    }

    #[tokio::test]
    async fn intake_fetches_a_pr_pasted_twice_once() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        let done = done(rig.intake(&[pr.clone(), pr.clone()], "Batch").await);
        assert_eq!(done.outcomes.len(), 1);
        assert_eq!(*rig.github().fetched.borrow(), [pr]);
    }

    #[tokio::test]
    async fn intake_reuses_an_open_label_by_name_ignoring_case_and_a_closed_ones_name_afresh() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let merged = rig.pr("org/other", 1, "alice");
        rig.github()
            .closed
            .borrow_mut()
            .insert(merged.clone(), true);
        let first = done(
            rig.intake(std::slice::from_ref(&merged), "Quinn · Dec 9")
                .await,
        );
        assert!(first.closed && first.created);
        assert!(rig.view().labels(false).unwrap().is_empty());

        // The closed group keeps its PR as history; the name makes a new one.
        let fresh = rig.pr("org/other", 2, "alice");
        let second = done(
            rig.intake(std::slice::from_ref(&fresh), "QUINN · DEC 9")
                .await,
        );
        assert_ne!(second.label, first.label);
        assert!(second.created && !second.closed);
        assert_eq!(second.joined, std::slice::from_ref(&fresh));
        assert!(second.moved.is_empty());

        // Open, the name is the same group, whatever its case.
        let third_pr = rig.pr("org/other", 3, "alice");
        let third = done(
            rig.intake(std::slice::from_ref(&third_pr), "quinn · dec 9")
                .await,
        );
        assert_eq!(third.label, second.label);
        assert!(!third.created);
        let store = rig.view();
        let open = store.labels(false).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(
            (open[0].name.as_str(), open[0].members),
            ("QUINN · DEC 9", 2)
        );
        let closed = store.labels(true).unwrap();
        assert_eq!((closed.len(), closed[0].members), (1, 1));
        assert!(store.is_label_pinned(&fresh).unwrap());
    }

    /// A PR in one group moves to the group a paste names, and the group
    /// it leaves closes if what's left is settled.
    #[tokio::test]
    async fn intake_moves_a_pr_from_its_group_and_closes_what_it_leaves_settled() {
        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let open = rig.pr("org/other", 1, "alice");
        let merged = rig.pr("org/other", 2, "alice");
        let first = done(
            rig.intake(&[open.clone(), merged.clone()], "sanic-speed")
                .await,
        );
        assert!(!first.closed);
        // Merged since, as a poll would find it.
        rig.poller
            .store_mut()
            .mark_closed(&merged, ClosedAs::Merged, ME)
            .unwrap();
        rig.github()
            .closed
            .borrow_mut()
            .insert(merged.clone(), true);

        let second = done(
            rig.intake(std::slice::from_ref(&open), "gotta-go-fast")
                .await,
        );
        assert_eq!(second.joined, std::slice::from_ref(&open));
        assert_eq!(second.moved.len(), 1);
        assert_eq!(
            (&second.moved[0].key, second.moved[0].from),
            (&open, first.label)
        );
        assert_eq!(second.moved[0].name, "sanic-speed");
        assert_eq!(second.finished, [first.label]);
        let store = rig.view();
        assert_eq!(
            store.membership(&open).unwrap().map(|m| m.label),
            Some(second.label)
        );
        let left = store.label(first.label).unwrap().unwrap();
        assert_eq!(left.closed_why, Some(ClosedWhy::Done));
        assert!(store.is_label_pinned(&open).unwrap());
    }

    /// Add stores a PR it fetches as a summary, its comments' bodies left
    /// for the details it hands back to ask for; a PR the store already
    /// tracked isn't fetched, and isn't handed back.
    #[tokio::test]
    async fn intake_stores_summaries_and_hands_back_whose_details_to_fetch() {
        use sanic_core::pr::{BodyState, Comment};

        let (mut rig, _runs) = Rig::new(FakeGithub::default(), "");
        let fetched = rig.pr("org/other", 1, "alice");
        rig.edit(&fetched, |pr| {
            pr.threads[0].comments.push(Comment {
                body: "Looks close.".into(),
                created_at: "2026-01-02T00:00:00Z".into(),
                url: None,
                by_bot: false,
                reacted_at: None,
                published_at: None,
                reactions: vec![],
                edited_at: None,
                body_state: BodyState::Current,
                id: "c1".into(),
                author: "bob".into(),
            });
        });
        let (reply, answer) = oneshot::channel();
        let request = rig
            .request(std::slice::from_ref(&fetched), "Batch")
            .unwrap();
        let ask = IntakeAsk::Store { request, reply };
        let (paused, summarized) = serve(&mut rig.poller, ask).await.unwrap();
        assert_eq!(paused, None);
        assert_eq!(summarized, std::slice::from_ref(&fetched));
        assert!(matches!(answer.await.unwrap().unwrap(), Added::Done(_)));
        let comment = &rig.view().threads(&fetched).unwrap()[0].comments[0];
        assert_eq!(
            (comment.body.as_str(), comment.body_state),
            ("", BodyState::Missing)
        );

        // Added again, the store answers for it.
        let (reply, _answer) = oneshot::channel();
        let request = rig
            .request(std::slice::from_ref(&fetched), "Again")
            .unwrap();
        let ask = IntakeAsk::Store { request, reply };
        let (_, summarized) = serve(&mut rig.poller, ask).await.unwrap();
        assert!(summarized.is_empty());
    }

    #[tokio::test]
    async fn intake_never_writes_after_the_dashboard_gave_up() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        let (reply, answer) = oneshot::channel();
        drop(answer);
        let request = StoreRequest {
            keys: vec![pr.clone()],
            into: Target::Named(name("Batch")),
            stack: false,
            source: None,
            queue: rig.queue(),
        };
        let ask = IntakeAsk::Store { request, reply };
        let paused = serve(&mut rig.poller, ask).await.unwrap();
        assert_eq!(paused, (None, Vec::new()));
        let store = rig.view();
        assert_eq!(store.tracked_prs().unwrap(), 0);
        assert!(store.labels(false).unwrap().is_empty());
        assert!(runs.try_recv().is_err());
    }

    /// Once the writes start, the reviews are queued even if the dashboard
    /// has stopped waiting by then; only the reply is lost.
    #[tokio::test]
    async fn intake_queues_its_reviews_after_the_dashboard_stops_waiting() {
        let (mut rig, mut runs) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        let request = rig.request(std::slice::from_ref(&pr), "Batch").unwrap();
        let (reply, answer) = oneshot::channel::<Result<Added>>();
        let mut answer = Some(answer);
        // The reply goes away once the batch is written, as when the
        // dashboard's future is dropped or `INTAKE_LIMIT` fires.
        let (added, _) = add_batch(
            &mut rig.poller,
            &request,
            || reply.is_closed(),
            |_| drop(answer.take()),
        )
        .await
        .unwrap()
        .unwrap();
        let done = batch_of(added);
        assert!(reply.is_closed());
        assert!(reply.send(Ok(Added::Done(done.clone()))).is_err());

        assert_eq!((done.added, done.queued), (1, 1));
        assert_eq!(outcome_of(&done, &pr), Outcome::WillQueue { held: None });
        assert_eq!(runs.try_recv().unwrap().request.key, pr);
        let store = rig.view();
        assert_eq!(store.queued_reviews().unwrap().len(), 1);
        assert!(store.is_label_pinned(&pr).unwrap());
    }
}
