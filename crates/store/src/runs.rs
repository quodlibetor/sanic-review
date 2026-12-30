//! Queries for agent runs and their drafts.

use std::collections::{HashMap, HashSet};

use color_eyre::eyre::{Result, WrapErr, bail};
use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use sanic_core::{
    config::Effort,
    hold::Shown,
    pr::{
        CONVERSATION_THREAD, Comment, InProgressReview, Placement, PrKey, Reaction, Thread,
        is_login,
    },
    repo::RepoName,
    run::{
        BaselineDraft, Basis, Carried, Dismissal, DraftRevision, InlineComment, Lost, PrContext,
        ProcedureCheck, QueuedRun, Resume, ReviewRequest, ReviewResult, ReviewTrigger, Revision,
        RunKind, Side,
    },
};

use crate::{
    NOW, Posted, Store,
    bodies::{BODY_STATE, body_state},
    hold::{LEFT, claude_blocked, claude_held, holds_now, started_past},
    labels::in_open_label,
    overview::{has_verdict, teammate_cleared},
    posted::matches_body,
};

const REVIEW: &str = RunKind::Review.as_str();

/// The run whose worktree path the run in `runs` row `r` checks out at, as
/// SQL: see [`QueuedRun::worktree`]. A resumed review records it; a
/// regeneration uses its source's.
pub(crate) fn worktree_run(r: &str) -> String {
    format!(
        "coalesce({r}.worktree_run,
                  (SELECT coalesce(s.worktree_run, s.id) FROM runs s WHERE s.id = {r}.source_run),
                  {r}.id)"
    )
}

/// Between one queued review's place and the next, so a reorder renumbers
/// only the rows the run moves past.
const QUEUE_GAP: i64 = 1024;

/// A queue row's fields other than the PR it belongs to and its kind, which
/// both need parsing.
struct QueueFields {
    run_id: i64,
    number: u32,
    title: String,
    author: String,
    trigger: String,
    profile: String,
    head_sha: String,
    status: String,
    queued_at: String,
    started_at: Option<String>,
    source_run: Option<i64>,
    instruction: Option<String>,
    error: Option<String>,
    archived: bool,
}

fn row_fields(row: &Row<'_>) -> rusqlite::Result<QueueFields> {
    Ok(QueueFields {
        run_id: row.get(0)?,
        number: row.get(2)?,
        title: row.get(3)?,
        author: row.get(4)?,
        trigger: row.get(6)?,
        profile: row.get(7)?,
        head_sha: row.get(8)?,
        status: row.get(9)?,
        queued_at: row.get(10)?,
        started_at: row.get(11)?,
        source_run: row.get(12)?,
        instruction: row.get(13)?,
        error: row.get(14)?,
        archived: row.get(15)?,
    })
}

/// The PR a run belongs to, from inside a transaction.
fn run_key(tx: &Transaction<'_>, id: i64) -> Result<PrKey> {
    let (repo, number): (String, u32) =
        tx.query_row("SELECT repo, number FROM runs WHERE id = ?1", [id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    Ok(PrKey {
        repo: RepoName::parse(&repo)?,
        number,
    })
}

/// The base of `req`'s PR as last recorded, since the request may have waited, or
/// the request's own if that's of another head by now.
fn base_now(tx: &Transaction, req: &ReviewRequest) -> Result<String> {
    let base = tx
        .query_row(
            "SELECT base_sha FROM prs
             WHERE repo = ?1 AND number = ?2 AND head_sha = ?3 AND base_sha != ''",
            params![req.key.repo.to_string(), req.key.number, req.head_sha],
            |row| row.get(0),
        )
        .optional()?;
    Ok(base.unwrap_or_else(|| req.base_sha.clone()))
}

/// The place at the back of the queue, for a review being queued now.
/// Past every place in use, a running run's kept one included, so nothing
/// collides with the place it comes back to when a shutdown requeues it.
fn next_queue_pos(tx: &Transaction<'_>) -> Result<i64> {
    let last: i64 = tx.query_row(
        "SELECT coalesce(max(queue_pos), 0) FROM runs WHERE queue_pos IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    Ok(last + QUEUE_GAP)
}

/// A run's current state, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub status: String,
    pub error: Option<String>,
    pub suggested_verdict: Option<String>,
    pub session_id: Option<String>,
    pub transcript_path: Option<String>,
    /// For a `regenerate` run: the review it revises, the original one
    /// when it revises a regeneration.
    pub source_run: Option<i64>,
    /// For a `regenerate` run: what you asked for.
    pub instruction: Option<String>,
}

/// A queued or running run, as the queue page and the TUI show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueEntry {
    pub run_id: i64,
    pub key: PrKey,
    pub title: String,
    pub author: String,
    pub kind: RunKind,
    pub trigger: String,
    pub profile: String,
    pub head_sha: String,
    /// `queued` or `running`.
    pub status: String,
    pub queued_at: String,
    pub started_at: Option<String>,
    /// For a regeneration: the run it revises, and what you asked for.
    pub source_run: Option<i64>,
    pub instruction: Option<String>,
    /// A previous attempt's error, when this run was queued again after one.
    pub error: Option<String>,
    pub archived: bool,
}

impl QueueEntry {
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.status == "running"
    }

    /// Whether it has a place in the queue to move. A regeneration never
    /// joins the queue, and a running run's place is behind it.
    #[must_use]
    pub fn is_movable(&self) -> bool {
        !self.is_running() && self.kind == RunKind::Review
    }
}

/// Which way [`Store::move_run`] moves a queued run. Relative, so a move
/// means the same thing however the queue changed since it was drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
}

/// What [`Store::move_run`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Moved {
    /// 1-based places, as the queue showed them.
    Moved {
        key: PrKey,
        from: u32,
        to: u32,
    },
    /// Already first, or already last.
    AlreadyThere {
        key: PrKey,
    },
    /// Running, cancelled or finished: only a queued run has a place.
    NotQueued {
        status: String,
    },
    NoSuchRun,
}

/// What [`Store::cancel_run`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cancelled {
    /// It never started, so nothing was spent.
    Queued {
        key: PrKey,
    },
    /// Recorded, but its agent is still up: the worker has to stop it.
    Running {
        key: PrKey,
    },
    Finished {
        status: String,
    },
    NoSuchRun,
}

/// Why a PR's queued review is no longer wanted; see
/// [`Store::supersede_stale_reviews`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stale {
    /// A refresh found it closed, merged or gone.
    Closed,
    /// You wrote it.
    Mine,
    /// Your review request was withdrawn and you never reviewed it, and
    /// you haven't added it by URL or put it in an open label.
    NotReviewer,
    /// Someone other than its author or a bot reviewed its current head.
    Reviewed,
    /// A teammate's review cleared your request, and someone approved the PR
    /// or requested changes, if not on its current head. As for
    /// [`Stale::NotReviewer`], nothing else asks you to review it.
    Decided,
}

impl Stale {
    /// Whether it's only that nothing asks you to review the PR, which
    /// adding it by URL or to a label settles.
    #[must_use]
    pub fn is_unasked(self) -> bool {
        matches!(self, Self::NotReviewer | Self::Decided)
    }

    fn parse(code: &str) -> Option<Self> {
        match code {
            "closed" => Some(Self::Closed),
            "mine" => Some(Self::Mine),
            "not_reviewer" => Some(Self::NotReviewer),
            "reviewed" => Some(Self::Reviewed),
            "decided" => Some(Self::Decided),
            _ => None,
        }
    }
}

impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Closed => "closed",
            Self::Mine => "authored by you",
            Self::NotReviewer => "review request withdrawn",
            Self::Reviewed => "head already reviewed",
            Self::Decided => "approved, or changes requested, by someone else",
        })
    }
}

/// [`Stale`]'s code for the `prs` row `p` when the user is `?1`, or NULL.
/// A member of an open label, a PR you added by URL while it's pinned, or one
/// by a listed author counts as asked to review, as does one whose request a
/// teammate's review cleared ([`teammate_cleared`]). Once someone's verdict ends that, it's
/// `decided`: `asked_at` still says nobody withdrew the request. One that
/// went with neither a teammate's review nor a verdict is `not_reviewer`, as
/// a withdrawn one is. An empty
/// COMMENTED review is how a thread reply is stored, so it doesn't count as reviewing.
pub(crate) fn stale() -> String {
    let unasked = format!(
        "NOT (p.reviewer OR p.listed_author OR p.pinned_at IS NOT NULL OR {member} OR {cleared})",
        member = in_open_label("p.repo", "p.number"),
        cleared = teammate_cleared()
    );
    format!(
        "CASE
    WHEN EXISTS (SELECT 1 FROM closed_prs c WHERE c.repo = p.repo AND c.number = p.number)
        THEN 'closed'
    WHEN lower(p.author) = lower(?1) THEN 'mine'
    WHEN {unasked} AND NOT (p.asked_at IS NOT NULL AND {verdict}) THEN 'not_reviewer'
    WHEN EXISTS (
        SELECT 1 FROM reviews v
        WHERE v.repo = p.repo AND v.number = p.number AND v.commit_sha = p.head_sha
              AND NOT v.by_bot AND lower(v.author) != lower(p.author)
              AND (v.state IN ('APPROVED', 'CHANGES_REQUESTED')
                   OR (v.state = 'COMMENTED' AND trim(v.body, ' ' || char(9, 10, 13)) != ''))
    ) THEN 'reviewed'
    WHEN {unasked} THEN 'decided'
END",
        verdict = has_verdict()
    )
}

/// A run whose agent session can be resumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRun {
    pub run: QueuedRun,
    pub session_id: String,
    pub status: String,
}

/// What [`Store::queue_regeneration`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Regeneration {
    Queued(Box<QueuedRun>),
    Refused(Refusal),
}

/// Why a review can't be regenerated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    NoSuchRun,
    /// Its agent session is gone, or it never had one.
    NoSession,
    /// The PR moved on since: regenerating reviews the run's own head.
    HeadMoved {
        run_head: String,
        pr_head: String,
    },
    /// The PR is under another profile now: the session may quote what only
    /// the old one's reviews may, and its drafts would be the PR's.
    ProfileMoved {
        run_profile: String,
        pr_profile: String,
    },
    /// Its session may quote what its profile no longer has.
    Lost(Lost),
    /// A regeneration of it is already queued or running.
    Underway {
        run: i64,
    },
    /// Its worktree, which the regeneration needs, is in use: most likely
    /// by a chat with its agent.
    WorktreeInUse,
    /// The draft to revise isn't one of the run's.
    NoSuchDraft,
    /// The draft to revise is already on GitHub.
    Posted,
    /// There's more to warn of about its commit's `.claude` than you were shown.
    Unseen,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let short = |sha: &str| sha.chars().take(8).collect::<String>();
        match self {
            Self::NoSuchRun => write!(f, "there's no such run"),
            Self::NoSession => write!(f, "the run has no agent session to resume"),
            Self::HeadMoved { run_head, pr_head } => write!(
                f,
                "the PR has moved from {} to {} since that review, and regenerating \
                 reviews the old head; start a fresh review instead",
                short(run_head),
                short(pr_head)
            ),
            // Not "start one": a head that's been reviewed isn't again.
            Self::ProfileMoved {
                run_profile,
                pr_profile,
            } => write!(
                f,
                "that review was under profile `{run_profile}`, whose directories it may \
                 quote, and the PR is now under `{pr_profile}`; it needs a fresh review, \
                 which its next push gets"
            ),
            Self::Lost(lost) => write!(
                f,
                "that review's session can't be resumed: {lost}; it needs a fresh review, which \
                 the PR's next push gets"
            ),
            Self::Underway { run } => write!(f, "run {run} is already regenerating it"),
            Self::WorktreeInUse => write!(
                f,
                "its worktree is in use, most likely by a chat with its agent; end that first"
            ),
            Self::NoSuchDraft => write!(f, "that draft isn't one of the run's"),
            Self::Posted => write!(f, "that draft is already posted"),
            Self::Unseen => write!(
                f,
                "there's more to warn you of about `.claude` in the commit it reviewed than when \
                 you were asked; open this again to see it"
            ),
        }
    }
}

/// A stored draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub id: i64,
    pub kind: String,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub side: Option<String>,
    pub severity: Option<String>,
    /// Your edit if you made one, else the agent's text.
    pub body: String,
    pub edited: bool,
    pub status: String,
    pub unanchored: bool,
    /// For a regenerated draft: the draft of the run it revised that it's
    /// based on.
    pub based_on: Option<i64>,
    /// The agent's private note on it, never posted.
    pub note: Option<String>,
}

/// Run counts for the status line; its pending drafts are the lists'.
/// See [`Store::run_counts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunCounts {
    /// Queued runs that start by themselves, in their turn.
    pub queued: u32,
    /// Queued runs that wait for you: held by manual reviews or by a
    /// `.claude` hold.
    pub held: u32,
    pub running: u32,
}

impl Store {
    /// Whether `req`'s head already has a queued, running or succeeded
    /// review, so [`Store::queue_review`] would skip it.
    pub fn has_review(&self, req: &ReviewRequest) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM runs
                 WHERE repo = ?1 AND number = ?2 AND kind = ?3 AND idem_key = ?4
                       AND status IN ('queued', 'running', 'succeeded')",
                params![
                    req.key.repo.to_string(),
                    req.key.number,
                    REVIEW,
                    req.idempotency_key()
                ],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Queues a review of `req`'s head, superseding any other review of the
    /// PR that hasn't started. `None` if this head is already queued,
    /// running or reviewed; a failed or superseded run of it is requeued.
    pub fn queue_review(&mut self, req: &ReviewRequest) -> Result<Option<QueuedRun>> {
        self.queue_by(req, false, None)
    }

    /// [`Store::queue_review`] for a review you started, which
    /// [`Store::supersede_stale_reviews`] leaves alone, at `effort` if
    /// given, rather than its profile's.
    pub fn queue_review_by_hand(
        &mut self,
        req: &ReviewRequest,
        effort: Option<Effort>,
    ) -> Result<Option<QueuedRun>> {
        self.queue_by(req, true, effort)
    }

    /// Has queued run `id` run at `effort` rather than its profile's.
    /// `false` if it's no longer queued.
    pub fn set_effort(&self, id: i64, effort: Effort) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE runs SET effort = ?2 WHERE id = ?1 AND status = 'queued'",
            params![id, effort.name()],
        )?;
        Ok(changed > 0)
    }

    /// Marks queued run `id` as one you asked for, which
    /// [`Store::supersede_stale_reviews`] leaves alone. The holds still apply
    /// to it until [`Store::start_past`]. `false` if it's no longer queued.
    pub fn mark_by_hand(&self, id: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE runs SET by_hand = 1, hand_started = 1
             WHERE id = ?1 AND status = 'queued'",
            [id],
        )?;
        Ok(changed > 0)
    }

    /// Has queued run `id` start once its head's `.claude` check finds
    /// nothing; see [`Store::starts_after_check`]. `false` if it's no longer
    /// queued.
    pub fn mark_start_after_check(&self, id: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE runs SET start_after_check = ?2 WHERE id = ?1 AND status = 'queued'",
            [id, LEFT],
        )?;
        Ok(changed > 0)
    }

    /// Whether Review all left queued run `id` to start after a clean check.
    pub fn starts_after_check(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT start_after_check FROM runs WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    fn queue_by(
        &mut self,
        req: &ReviewRequest,
        by_hand: bool,
        effort: Option<Effort>,
    ) -> Result<Option<QueuedRun>> {
        let effort_name = effort.map(Effort::name);
        let repo = req.key.repo.to_string();
        let number = req.key.number;
        let key = req.idempotency_key();
        let from_sha = match &req.trigger {
            ReviewTrigger::Requested => None,
            ReviewTrigger::Push { from_sha } => Some(from_sha.as_str()),
        };
        // Immediate: this reads before it writes, and a deferred transaction
        // can't upgrade to a write after the poller's connection commits; it
        // fails at once instead of waiting out the busy timeout.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, status FROM runs
                 WHERE repo = ?1 AND number = ?2 AND kind = ?3 AND idem_key = ?4",
                params![repo, number, REVIEW, key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let base_sha = base_now(&tx, req)?;
        if let Some((_, status)) = &existing
            && matches!(status.as_str(), "queued" | "running" | "succeeded")
        {
            return Ok(None);
        }
        tx.execute(
            &format!(
                "UPDATE runs SET status = 'superseded', finished_at = {NOW}, queue_pos = NULL
                 WHERE repo = ?1 AND number = ?2 AND kind = ?3 AND status = 'queued'"
            ),
            params![repo, number, REVIEW],
        )?;
        // Taken inside the IMMEDIATE transaction, so two queuers can't pick
        // the same place.
        let pos = next_queue_pos(&tx)?;
        let id = if let Some((id, _)) = existing {
            tx.execute(
                &format!(
                    "UPDATE runs SET trigger = ?2, profile = ?3, base_sha = ?4, from_sha = ?5,
                         status = 'queued', error = NULL, suggested_verdict = NULL,
                         session_id = NULL, transcript_path = NULL, resumed_from = NULL,
                         worktree_run = NULL, no_update = NULL, queue_pos = ?6,
                         queued_at = {NOW}, started_at = NULL, finished_at = NULL, by_hand = ?7,
                         by_hand_live = 0,
                         hand_started = max(hand_started, ?7), start_after_check = 0,
                         recheck = 0, started_past = NULL,
                         effort = ?8
                     WHERE id = ?1"
                ),
                params![
                    id,
                    req.trigger.as_str(),
                    req.profile,
                    base_sha,
                    from_sha,
                    pos,
                    by_hand,
                    effort_name
                ],
            )?;
            id
        } else {
            tx.execute(
                &format!(
                    "INSERT INTO runs (repo, number, kind, trigger, idem_key, profile, head_sha,
                                       base_sha, from_sha, status, queue_pos, queued_at, by_hand,
                                       hand_started, effort)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'queued', ?10, {NOW}, ?11, ?11,
                             ?12)"
                ),
                params![
                    repo,
                    number,
                    REVIEW,
                    req.trigger.as_str(),
                    key,
                    req.profile,
                    req.head_sha,
                    base_sha,
                    from_sha,
                    pos,
                    by_hand,
                    effort_name
                ],
            )?;
            tx.last_insert_rowid()
        };
        let effort = effort_in(&tx, id)?;
        tx.commit()
            .wrap_err_with(|| format!("queueing a review of {}", req.key.url()))?;
        Ok(Some(QueuedRun {
            id,
            request: ReviewRequest {
                base_sha,
                ..req.clone()
            },
            revision: None,
            resume: None,
            worktree: None,
            lineage: Vec::new(),
            effort,
        }))
    }

    /// Queues a `regenerate` run revising run `source` with `instruction`,
    /// or says why not. It's for `source`'s head, which must still be the
    /// PR's, and it isn't held by `runner.manual_reviews`: it's started by hand.
    ///
    /// Revising a regeneration resumes its session, but the new run's
    /// source is the original review: every revision's session lives in
    /// that review's worktree path. `worktree_in_use` says whether the
    /// worktree of the run it names exists: that review's, or the one
    /// whose session that review resumed.
    pub fn queue_regeneration(
        &mut self,
        source: i64,
        instruction: &str,
        worktree_in_use: impl FnOnce(i64) -> bool,
    ) -> Result<Regeneration> {
        self.revise(
            (source, None),
            instruction,
            &Shown::default(),
            worktree_in_use,
        )
    }

    /// [`Store::queue_regeneration`] for draft `draft` of run `source`
    /// alone: the agent revises or drops just that one, with `instruction`,
    /// and the new run's other drafts are `source`'s as they stand when it
    /// finishes. Refused as a whole review's is, and also when the draft
    /// isn't `source`'s or is posted.
    pub fn queue_draft_regeneration(
        &mut self,
        source: i64,
        draft: i64,
        instruction: &str,
        worktree_in_use: impl FnOnce(i64) -> bool,
    ) -> Result<Regeneration> {
        self.revise(
            (source, Some(draft)),
            instruction,
            &Shown::default(),
            worktree_in_use,
        )
    }

    /// [`Store::queue_regeneration`] of run `source`, or of just the draft given
    /// with it, from a card that had `shown` you what holds its commit: the
    /// agent starts past that much.
    pub fn revise(
        &mut self,
        (source, draft): (i64, Option<i64>),
        instruction: &str,
        shown: &Shown,
        worktree_in_use: impl FnOnce(i64) -> bool,
    ) -> Result<Regeneration> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((repo, number, profile, head_sha, base_sha, session_id, pr_head, original, home)) =
            source_row(&tx, source)?
        else {
            return Ok(Regeneration::Refused(Refusal::NoSuchRun));
        };
        if let Some(draft) = draft
            && let Some(why) = unrevisable(&tx, source, draft)?
        {
            return Ok(Regeneration::Refused(why));
        }
        // It checks out where the review's session lives, which a chat may
        // be using.
        if worktree_in_use(home) {
            return Ok(Regeneration::Refused(Refusal::WorktreeInUse));
        }
        let Some(session_id) = session_id else {
            return Ok(Regeneration::Refused(Refusal::NoSession));
        };
        if pr_head != head_sha {
            return Ok(Regeneration::Refused(Refusal::HeadMoved {
                run_head: head_sha,
                pr_head,
            }));
        }
        if let Some(why) = profile_moved(&tx, &repo, number, &profile)? {
            return Ok(Regeneration::Refused(why));
        }
        if let Some(run) = underway(&tx, original)? {
            return Ok(Regeneration::Refused(Refusal::Underway { run }));
        }
        let earlier: u32 = tx.query_row(
            "SELECT count(*) FROM runs WHERE source_run = ?1",
            [original],
            |row| row.get(0),
        )?;
        tx.execute(
            &format!(
                "INSERT INTO runs (repo, number, kind, trigger, idem_key, profile, head_sha,
                                   base_sha, status, queued_at, source_run, instruction,
                                   draft_id, in_progress_comments, resumed_from, effort, started_past)
                 VALUES (?1, ?2, ?3, 'regenerate', ?4, ?5, ?6, ?7, 'queued', {NOW}, ?8, ?9,
                         ?10, (SELECT in_progress_comments FROM runs WHERE id = ?11), ?11,
                         (SELECT effort FROM runs WHERE id = ?11), ?12)"
            ),
            params![
                repo,
                number,
                RunKind::Regenerate.as_str(),
                format!("{original}/{}", earlier + 1),
                profile,
                head_sha,
                base_sha,
                original,
                instruction,
                draft,
                source,
                serde_json::to_string(shown)?
            ],
        )?;
        let id = tx.last_insert_rowid();
        let effort = effort_in(&tx, id)?;
        let baseline = baseline(&tx, source)?;
        let lineage = lineage(&tx, id)?;
        let author: String = tx
            .query_row(
                "SELECT author FROM prs WHERE repo = ?1 AND number = ?2",
                params![repo, number],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_default();
        tx.commit()
            .wrap_err_with(|| format!("queueing a regeneration of run {source}"))?;
        Ok(Regeneration::Queued(Box::new(QueuedRun {
            id,
            request: ReviewRequest {
                key: PrKey {
                    repo: RepoName::parse(&repo)?,
                    number,
                },
                author,
                profile,
                head_sha,
                base_sha,
                trigger: ReviewTrigger::Requested,
            },
            revision: Some(Revision {
                source_run: original,
                revises: source,
                session_id,
                instruction: instruction.to_owned(),
                baseline,
                draft,
            }),
            resume: None,
            worktree: Some(home),
            lineage,
            effort,
        })))
    }

    /// A full review of `key` at its head as last polled, for rerunning a
    /// review by hand. `None` if the PR isn't tracked.
    pub fn review_request(&self, key: &PrKey) -> Result<Option<ReviewRequest>> {
        Ok(self
            .conn
            .query_row(
                "SELECT profile, head_sha, base_sha, author FROM prs
                 WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| {
                    Ok(ReviewRequest {
                        key: key.clone(),
                        author: row.get(3)?,
                        profile: row.get(0)?,
                        head_sha: row.get(1)?,
                        base_sha: row.get(2)?,
                        trigger: ReviewTrigger::Requested,
                    })
                },
            )
            .optional()?)
    }

    /// The PR run `id` belongs to; `None` if there's no such run.
    fn run_key(&self, id: i64) -> Result<Option<PrKey>> {
        let row: Option<(String, u32)> = self
            .conn
            .query_row("SELECT repo, number FROM runs WHERE id = ?1", [id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        row.map(|(repo, number)| {
            Ok(PrKey {
                repo: RepoName::parse(&repo)?,
                number,
            })
        })
        .transpose()
    }

    /// Queued and running runs in the order they'll run: running first,
    /// then queued by their place. Both kinds, since a regeneration runs
    /// beside a review even though it never joins the queue.
    pub fn run_queue(&self) -> Result<Vec<QueueEntry>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT r.id, r.repo, r.number, p.title, p.author, r.kind, r.trigger, r.profile,
                    r.head_sha, r.status, r.queued_at, r.started_at, r.source_run,
                    r.instruction, r.error, p.archived
             FROM runs r JOIN prs p ON p.repo = r.repo AND p.number = r.number
             WHERE r.status IN ('queued', 'running')
             ORDER BY r.status = 'queued', r.queue_pos IS NULL, r.queue_pos, r.id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let repo: String = row.get(1)?;
                let kind: String = row.get(5)?;
                Ok((repo, kind, row_fields(row)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(repo, kind, fields)| {
                let key = PrKey {
                    repo: RepoName::parse(&repo)?,
                    number: fields.number,
                };
                Ok(QueueEntry {
                    key,
                    kind: if kind == REVIEW {
                        RunKind::Review
                    } else {
                        RunKind::Regenerate
                    },
                    run_id: fields.run_id,
                    title: fields.title,
                    author: fields.author,
                    trigger: fields.trigger,
                    profile: fields.profile,
                    head_sha: fields.head_sha,
                    status: fields.status,
                    queued_at: fields.queued_at,
                    started_at: fields.started_at,
                    source_run: fields.source_run,
                    instruction: fields.instruction,
                    error: fields.error,
                    archived: fields.archived,
                })
            })
            .collect()
    }

    /// Marks the first queued review running and returns it; `None` when
    /// nothing is queued. A run whose profile `held` names is skipped
    /// rather than taken, so manual reviews holding one profile don't stop
    /// the rest of the queue, as is one of a PR with a `.claude` hold. The
    /// claim is conditional, so a run another claimer took first is passed
    /// over. `held` takes a run's profile and its PR's author.
    pub fn claim_next(&self, held: impl Fn(&str, &str) -> bool) -> Result<Option<QueuedRun>> {
        let queued: Vec<(i64, String, String)> = {
            let mut stmt = self.conn.prepare_cached(&format!(
                "SELECT id, profile, {RUN_AUTHOR} FROM runs
                     WHERE status = 'queued' AND kind = ?1 AND queue_pos IS NOT NULL
                           AND NOT {held}
                     ORDER BY queue_pos, id",
                held = claude_held("runs.repo", "runs.number", "runs.base_sha", "runs.head_sha")
            ))?;
            stmt.query_map([REVIEW], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        for (id, profile, author) in queued {
            if held(&profile, &author) {
                continue;
            }
            let row = self
                .conn
                .query_row(
                    &format!(
                        "UPDATE runs SET status = 'running', started_at = {NOW}
                         WHERE id = ?1 AND status = 'queued'
                         RETURNING id, repo, number, profile, head_sha, base_sha, from_sha,
                                   {RUN_AUTHOR}, {RUN_EFFORT}"
                    ),
                    [id],
                    queued_row,
                )
                .optional()?;
            if let Some(row) = row {
                return queued_run(row).map(Some);
            }
        }
        Ok(None)
    }

    /// Moves a queued review one place earlier or later.
    pub fn move_run(&mut self, id: i64, dir: Direction) -> Result<Moved> {
        // Immediate: this reads the order before rewriting it.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let queued: Vec<(i64, i64)> = {
            let mut stmt = tx.prepare(
                "SELECT id, queue_pos FROM runs
                 WHERE status = 'queued' AND kind = ?1 AND queue_pos IS NOT NULL
                 ORDER BY queue_pos, id",
            )?;
            stmt.query_map([REVIEW], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let ids: Vec<i64> = queued.iter().map(|&(run, _)| run).collect();
        let Some(from) = ids.iter().position(|&run| run == id) else {
            let status: Option<String> = tx
                .query_row("SELECT status FROM runs WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .optional()?;
            return Ok(match status {
                Some(status) => Moved::NotQueued { status },
                None => Moved::NoSuchRun,
            });
        };
        let key = run_key(&tx, id)?;
        let to = match dir {
            Direction::Up if from == 0 => return Ok(Moved::AlreadyThere { key }),
            Direction::Down if from + 1 == ids.len() => return Ok(Moved::AlreadyThere { key }),
            Direction::Up => from - 1,
            Direction::Down => from + 1,
        };
        // They swap the places they hold: positions drift up as runs leave,
        // so a place derived from the index would land the run elsewhere.
        for (&(run, _), &(_, pos)) in [(&queued[from], &queued[to]), (&queued[to], &queued[from])] {
            tx.execute(
                "UPDATE runs SET queue_pos = ?2 WHERE id = ?1 AND status = 'queued'",
                params![run, pos],
            )?;
        }
        tx.commit()
            .wrap_err_with(|| format!("moving run {id} in the queue"))?;
        Ok(Moved::Moved {
            key,
            from: u32::try_from(from).unwrap_or(u32::MAX) + 1,
            to: u32::try_from(to).unwrap_or(u32::MAX) + 1,
        })
    }

    /// Records run `id` cancelled if it's queued. A running one is left for
    /// the worker to stop, which records it with
    /// [`Store::cancel_running_run`]. Cancelling is one-shot: a later
    /// trigger can queue the same head again.
    pub fn cancel_run(&self, id: i64) -> Result<Cancelled> {
        let Some(key) = self.run_key(id)? else {
            return Ok(Cancelled::NoSuchRun);
        };
        let changed = self.conn.execute(
            &format!(
                "UPDATE runs SET status = 'cancelled', finished_at = {NOW}, queue_pos = NULL
                 WHERE id = ?1 AND status = 'queued'"
            ),
            [id],
        )?;
        if changed == 1 {
            return Ok(Cancelled::Queued { key });
        }
        let status: String =
            self.conn
                .query_row("SELECT status FROM runs WHERE id = ?1", [id], |row| {
                    row.get(0)
                })?;
        Ok(if status == "running" {
            Cancelled::Running { key }
        } else {
            Cancelled::Finished { status }
        })
    }

    /// Records a running run the worker stopped on your say-so. It keeps no
    /// drafts: they'd be about a review you stopped.
    pub fn cancel_running_run(&self, id: i64) -> Result<()> {
        self.conn.execute(
            &format!(
                "UPDATE runs SET status = 'cancelled', finished_at = {NOW}, queue_pos = NULL
                 WHERE id = ?1"
            ),
            [id],
        )?;
        Ok(())
    }

    /// Marks a queued run as running. `false` if it was superseded while it
    /// waited.
    pub fn claim_run(&self, id: i64) -> Result<bool> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE runs SET status = 'running', started_at = {NOW}
                 WHERE id = ?1 AND status = 'queued'"
            ),
            [id],
        )?;
        Ok(changed == 1)
    }

    /// Puts run `id` under `profile`, its PR's by the time it starts.
    pub fn set_run_profile(&self, id: i64, profile: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE runs SET profile = ?2 WHERE id = ?1",
            params![id, profile],
        )?;
        Ok(())
    }

    /// The effort run `id` runs at as things stand: its own, else its PR's;
    /// `None` for its profile's.
    pub fn run_effort(&self, id: i64) -> Result<Option<Effort>> {
        effort_in(&self.conn, id)
    }

    /// The effort run `id` was itself started at or given since, whatever its
    /// PR's is; `None` if it follows that.
    pub fn runs_own_effort(&self, id: i64) -> Result<Option<Effort>> {
        let own: Option<Option<String>> = self
            .conn
            .query_row("SELECT effort FROM runs WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(known_effort(own.flatten().as_deref()))
    }

    /// Stores a finished review's drafts and marks the run succeeded.
    pub fn finish_review(&mut self, id: i64, result: &ReviewResult) -> Result<()> {
        self.finish(id, result, None)
    }

    /// Stores a finished regeneration's drafts, which start from those of
    /// the run `revision` revises as `basis` says, and marks the run
    /// succeeded.
    pub fn finish_revision(
        &mut self,
        id: i64,
        result: &ReviewResult,
        revision: &Revision,
        basis: &Basis,
    ) -> Result<()> {
        let source = Source {
            run: revision.revises,
            baseline: &revision.baseline,
            moved: &[],
            push: false,
        };
        self.finish(id, result, Some((&source, basis)))
    }

    /// Stores a finished push review that resumed `resume`'s session, and
    /// marks it succeeded. Its drafts start from that run's as `basis`
    /// says, as a regeneration's do, each compared with where its lines
    /// went at the new head, `moved`: one that's word for word what it was,
    /// there, keeps its status, edit and thread choice.
    pub fn finish_resumed(
        &mut self,
        id: i64,
        result: &ReviewResult,
        resume: &Resume,
        basis: &Basis,
        moved: &[Carried],
    ) -> Result<()> {
        let source = Source {
            run: resume.run,
            baseline: &resume.drafts,
            moved,
            push: true,
        };
        let tx = self.conn.transaction()?;
        store_review(&tx, id, result, Some((&source, basis)))?;
        // Those it dismisses and doesn't keep come along, dismissed, so an
        // accepted one isn't lost; its own summary replaces the old one.
        // One it keeps as its own draft isn't dismissed after all.
        let kept: HashSet<i64> = basis.comments.iter().flatten().copied().collect();
        let mut named = HashSet::new();
        let dismissed: Vec<Dismissal> = basis
            .dismissed
            .iter()
            .filter(|d| !kept.contains(&d.id))
            .filter(|d| {
                resume
                    .drafts
                    .iter()
                    .any(|b| b.id == d.id && b.kind == "comment")
            })
            // Named twice, it's still copied once.
            .filter(|d| named.insert(d.id))
            .cloned()
            .collect();
        for dismissal in &dismissed {
            if let Some(draft) = moved.iter().find(|m| m.draft == dismissal.id) {
                carry_draft(&tx, id, draft, "status IN ('pending', 'accepted')")?;
            }
        }
        dismiss(&tx, id, &dismissed)?;
        tx.commit()
            .wrap_err_with(|| format!("storing drafts for run {id}"))
    }

    /// Stores a finished regeneration of one draft, `revision.draft`, and
    /// marks the run succeeded. Its drafts are those of the run it revises,
    /// in order and as they stand now, each based on the one it copies,
    /// with that draft revised in its place: pending, unless it's word for
    /// word what it was, when it's kept as a whole revision keeps one. A
    /// dropped one is kept rejected, with why.
    pub fn finish_draft_revision(
        &mut self,
        id: i64,
        revision: &Revision,
        revised: &DraftRevision,
        session_id: Option<&str>,
        transcript_path: &str,
    ) -> Result<()> {
        let Some(target) = revision.draft else {
            bail!("run {id} doesn't revise a single draft");
        };
        let tx = self.conn.transaction()?;
        tx.execute(
            &format!(
                "UPDATE runs SET status = 'succeeded', session_id = ?3, transcript_path = ?4,
                     finished_at = {NOW},
                     suggested_verdict = (SELECT suggested_verdict FROM runs WHERE id = ?2)
                 WHERE id = ?1"
            ),
            params![id, revision.revises, session_id, transcript_path],
        )?;
        let ids: Vec<i64> = tx
            .prepare("SELECT id FROM drafts WHERE run_id = ?1 ORDER BY kind != 'summary', id")?
            .query_map([revision.revises], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for draft in ids {
            if draft != target {
                copy_draft(&tx, id, draft, None)?;
                continue;
            }
            let (kind, anchor, body, note, rest) = match revised {
                DraftRevision::Dropped { reason } => {
                    copy_draft(&tx, id, draft, Some(reason))?;
                    continue;
                }
                DraftRevision::Summary { body, note } => {
                    ("summary", (None, None, None, None), body, note, None)
                }
                DraftRevision::Comment(draft) => {
                    let c = &draft.comment;
                    let anchor = (
                        Some(c.path.clone()),
                        Some(c.line),
                        c.start_line,
                        Some(c.side.as_str().to_owned()),
                    );
                    (
                        "comment",
                        anchor,
                        &c.body,
                        &c.note,
                        Some((c, draft.unanchored)),
                    )
                }
            };
            let source = Source {
                run: revision.revises,
                baseline: &revision.baseline,
                moved: &[],
                push: false,
            };
            let base = Base::find(&tx, &source, Some(target))?;
            let stored = Stored::new(
                kind,
                &anchor,
                (body, note.as_deref()),
                base,
                &mut HashSet::new(),
            );
            insert_draft(&tx, (id, kind), &anchor, rest, &stored)?;
        }
        tx.commit()
            .wrap_err_with(|| format!("storing drafts for run {id}"))
    }

    fn finish(
        &mut self,
        id: i64,
        result: &ReviewResult,
        revision: Option<(&Source<'_>, &Basis)>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        store_review(&tx, id, result, revision)?;
        tx.commit()
            .wrap_err_with(|| format!("storing drafts for run {id}"))
    }

    /// Records a resumed review that found nothing new since the run it
    /// resumed, and marks it succeeded. Its summary is kept as the run's
    /// `no_update`, and its drafts are `carried`, that run's, as they stand
    /// now, on their lines at its head; any posted since are left out.
    ///
    /// The copies of those it `dismissed` are dismissed; see [`dismiss`].
    pub fn finish_no_update(
        &mut self,
        id: i64,
        result: &ReviewResult,
        carried: &[Carried],
        dismissed: &[Dismissal],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        succeed(&tx, id, result, Some(&result.summary))?;
        // Its `none` means nothing new, not no verdict: the drafts it
        // carries keep the verdict of the run they're from.
        tx.execute(
            "UPDATE runs SET suggested_verdict =
                 coalesce((SELECT f.suggested_verdict FROM runs f WHERE f.id = runs.resumed_from),
                          suggested_verdict)
             WHERE id = ?1",
            [id],
        )?;
        for draft in carried {
            carry_draft(&tx, id, draft, "status != 'posted'")?;
        }
        dismiss(&tx, id, dismissed)?;
        tx.commit().wrap_err_with(|| format!("recording run {id}"))
    }

    /// Run `id`'s drafts as they stand, as a review that resumes its
    /// session is shown them, and the runs whose sessions its continues.
    pub fn resumable(&self, id: i64) -> Result<(Vec<BaselineDraft>, Vec<i64>)> {
        Ok((baseline(&self.conn, id)?, lineage(&self.conn, id)?))
    }

    /// Whether a run other than `except` that's queued or running checks
    /// out at run `worktree`'s path: a regeneration waiting to start, say.
    pub fn worktree_busy(&self, worktree: i64, except: i64) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT 1 FROM runs r
                     WHERE r.status IN ('queued', 'running') AND r.id != ?2
                       AND {} = ?1",
                    worktree_run("r")
                ),
                params![worktree, except],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Marks a run that was stopped for a newer head as superseded.
    pub fn supersede_run(&self, id: i64) -> Result<()> {
        self.conn.execute(
            &format!("UPDATE runs SET status = 'superseded', finished_at = {NOW} WHERE id = ?1"),
            [id],
        )?;
        Ok(())
    }

    /// Run `id`, if it has a session to resume.
    pub fn session_run(&self, id: i64) -> Result<Option<SessionRun>> {
        self.session_run_where("id = ?1", params![id])
    }

    /// `key`'s most recent run that has a session to resume.
    pub fn latest_session_run(&self, key: &PrKey) -> Result<Option<SessionRun>> {
        self.session_run_where(
            "repo = ?1 AND number = ?2",
            params![key.repo.to_string(), key.number],
        )
    }

    /// `key`'s current run, its latest review or regeneration that
    /// succeeded, whose drafts you're deciding on, if it has a session to
    /// resume.
    pub fn current_session_run(&self, key: &PrKey) -> Result<Option<SessionRun>> {
        self.session_run_where(
            &format!("id = {}", crate::overview::current_run("?1", "?2")),
            params![key.repo.to_string(), key.number],
        )
    }

    fn session_run_where(
        &self,
        filter: &str,
        values: impl rusqlite::Params,
    ) -> Result<Option<SessionRun>> {
        let row = self
            .conn
            .query_row(
                &format!(
                    "SELECT id, repo, number, profile, head_sha, base_sha, from_sha, session_id,
                            status, source_run, instruction, {worktree}, {RUN_AUTHOR}, {RUN_EFFORT}
                     FROM runs WHERE {filter} AND session_id IS NOT NULL
                     ORDER BY coalesce(finished_at, queued_at) DESC, id DESC LIMIT 1",
                    worktree = worktree_run("runs")
                ),
                values,
                |row| {
                    Ok((
                        queued_row(row)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, Option<i64>>(9)?,
                        row.get::<_, Option<String>>(10)?,
                        row.get::<_, i64>(11)?,
                    ))
                },
            )
            .optional()?;
        row.map(
            |(queued, session_id, status, source_run, instruction, worktree)| {
                let mut run = queued_run(queued)?;
                run.worktree = Some(worktree).filter(|&w| w != run.id);
                run.lineage = lineage(&self.conn, run.id)?;
                // A regeneration's session lives where its source review ran.
                run.revision = source_run.map(|source_run| Revision {
                    source_run,
                    revises: run.id,
                    session_id: session_id.clone(),
                    instruction: instruction.unwrap_or_default(),
                    baseline: Vec::new(),
                    draft: None,
                });
                Ok(SessionRun {
                    run,
                    session_id,
                    status,
                })
            },
        )
        .transpose()
    }

    /// The ids of every run running, of any kind, in id order.
    pub fn running_run_ids(&self) -> Result<Vec<i64>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id FROM runs WHERE status = 'running' ORDER BY id")?;
        let ids = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// PRs with a review or regeneration running, by repo and number.
    pub fn running_reviews(&self) -> Result<Vec<PrKey>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT repo, number FROM runs
             WHERE status = 'running' AND kind IN (?1, ?2) ORDER BY repo, number",
        )?;
        let rows = stmt
            .query_map([REVIEW, RunKind::Regenerate.as_str()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(repo, number)| {
                Ok(PrKey {
                    repo: RepoName::parse(&repo)?,
                    number,
                })
            })
            .collect()
    }

    /// Puts a run that was interrupted back in the queue, for the next
    /// start to run (or hold).
    pub fn requeue_run(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE runs SET status = 'queued', started_at = NULL, finished_at = NULL
             WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    pub fn fail_run(&self, id: i64, error: &str) -> Result<()> {
        self.end_run(id, "failed", error)
    }

    /// Records a run whose task panicked. Like a failed run, it's queued
    /// again the next time its key comes up.
    pub fn crash_run(&self, id: i64, panic: &str) -> Result<()> {
        self.end_run(id, "crashed", panic)
    }

    fn end_run(&self, id: i64, status: &str, error: &str) -> Result<()> {
        self.conn.execute(
            &format!("UPDATE runs SET status = ?2, error = ?3, finished_at = {NOW} WHERE id = ?1"),
            params![id, status, error],
        )?;
        Ok(())
    }

    /// Requeues runs a previous process left running, and returns how many
    /// reviews are queued for the worker to pull. Where a PR has both, only
    /// the most recently queued survives: a queued run can only sit beside a
    /// running one if it came later, so it's for the newer head, and the rest
    /// are superseded.
    pub fn recover_runs(&mut self) -> Result<u32> {
        let tx = self.conn.transaction()?;
        tx.execute(
            &format!(
                "UPDATE runs SET status = 'superseded', finished_at = {NOW}, queue_pos = NULL
                 WHERE status IN ('queued', 'running') AND EXISTS (
                     SELECT 1 FROM runs AS newer
                     WHERE newer.repo = runs.repo AND newer.number = runs.number
                       AND newer.kind = runs.kind
                       AND newer.status IN ('queued', 'running')
                       AND (newer.queued_at, newer.id) > (runs.queued_at, runs.id))"
            ),
            [],
        )?;
        // A regeneration is started by hand, so one a previous process
        // didn't finish isn't started again unasked.
        tx.execute(
            &format!(
                "UPDATE runs SET status = 'failed', finished_at = {NOW}, queue_pos = NULL,
                     error = 'interrupted when serve stopped; regenerate again'
                 WHERE kind = ?1 AND status IN ('queued', 'running')"
            ),
            [RunKind::Regenerate.as_str()],
        )?;
        tx.execute(
            "UPDATE runs SET status = 'queued', started_at = NULL WHERE status = 'running'",
            [],
        )?;
        // Each goes back through the holds, by hand or not; see
        // [`Store::run_counts`]. One you started that had to be checked again
        // would start after that otherwise. Review all left's still do, once
        // their check finds nothing at all.
        tx.execute(
            "UPDATE runs SET by_hand_live = 0, started_past = NULL,
                 start_after_check = start_after_check = ?1
             WHERE status = 'queued'",
            [LEFT],
        )?;
        // A queued run with no place goes to the back, oldest first. Ordered
        // here, since a subquery would read places this same statement wrote.
        let placeless: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM runs
                 WHERE status = 'queued' AND kind = ?1 AND queue_pos IS NULL
                 ORDER BY queued_at, id",
            )?;
            stmt.query_map([REVIEW], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        if !placeless.is_empty() {
            let mut back: i64 = tx.query_row(
                "SELECT coalesce(max(queue_pos), 0) FROM runs WHERE queue_pos IS NOT NULL",
                [],
                |row| row.get(0),
            )?;
            for run in placeless {
                back = back.saturating_add(QUEUE_GAP);
                tx.execute(
                    "UPDATE runs SET queue_pos = ?2 WHERE id = ?1",
                    params![run, back],
                )?;
            }
        }
        let queued: u32 = tx.query_row(
            "SELECT count(*) FROM runs WHERE status = 'queued' AND kind = ?1",
            [REVIEW],
            |row| row.get(0),
        )?;
        tx.commit().wrap_err("recovering interrupted runs")?;
        Ok(queued)
    }

    /// Every review queued but not started, in the order they'll run: under
    /// `runner.manual_reviews`, the held ones.
    pub fn queued_reviews(&self) -> Result<Vec<QueuedRun>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT id, repo, number, profile, head_sha, base_sha, from_sha, {RUN_AUTHOR}, {RUN_EFFORT}
             FROM runs WHERE status = 'queued' AND kind = ?1
             ORDER BY queue_pos, id"
        ))?;
        let rows = stmt
            .query_map([REVIEW], queued_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(queued_run).collect()
    }

    /// Supersedes every review queued but not started of a PR `pick`
    /// picks by its profile and author as last polled, as archiving does.
    /// Returns their PRs.
    pub fn supersede_queued_reviews(
        &mut self,
        pick: impl Fn(&str, &str) -> bool,
    ) -> Result<Vec<PrKey>> {
        let tx = self.conn.transaction()?;
        let queued: Vec<(i64, String, u32, String, String)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT r.id, r.repo, r.number, p.profile, p.author
                 FROM runs r JOIN prs p ON p.repo = r.repo AND p.number = r.number
                 WHERE r.status = 'queued' AND r.kind = ?1",
            )?;
            stmt.query_map([REVIEW], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut keys = Vec::new();
        for (id, repo, number, profile, author) in queued {
            if !pick(&profile, &author) {
                continue;
            }
            tx.execute(
                &format!(
                    "UPDATE runs SET status = 'superseded', finished_at = {NOW}, queue_pos = NULL
                     WHERE id = ?1 AND status = 'queued'"
                ),
                [id],
            )?;
            keys.push(PrKey {
                repo: RepoName::parse(&repo)?,
                number,
            });
        }
        tx.commit()
            .wrap_err("superseding reviews of skipped authors")?;
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    /// Whether run `id` was started or released by hand: queued by hand,
    /// or a held run you started. `false` if there's no such run.
    pub fn run_by_hand(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT by_hand FROM runs WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?
            .unwrap_or(false))
    }

    /// Whether you've started a review of `key` by hand, of any head and
    /// whatever came of it. Such a PR isn't list-only: see
    /// `ManualReviews::lists`.
    pub fn started_by_hand(&self, key: &PrKey) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM runs
                 WHERE repo = ?1 AND number = ?2 AND kind = ?3 AND hand_started",
                params![key.repo.to_string(), key.number, REVIEW],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Supersedes every automatic review queued but not started that
    /// `pick` picks by the profile and author it was queued under, as
    /// [`Store::supersede_stale_reviews`] leaves by-hand ones alone. Also
    /// left alone are those of PRs you've started a review of by hand
    /// ([`Store::started_by_hand`]) and of members of an open label. Returns the runs it superseded.
    pub fn supersede_automatic_reviews(
        &mut self,
        pick: impl Fn(&QueuedRun) -> bool,
    ) -> Result<Vec<QueuedRun>> {
        // Immediate: it reads before it writes, alongside other connections.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = {
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT id, repo, number, profile, head_sha, base_sha, from_sha, {RUN_AUTHOR},
                        {RUN_EFFORT}
                 FROM runs
                 WHERE status = 'queued' AND kind = ?1 AND NOT by_hand
                       AND NOT EXISTS (SELECT 1 FROM runs h
                                       WHERE h.repo = runs.repo AND h.number = runs.number
                                             AND h.kind = ?1 AND h.hand_started)
                       AND NOT {member}
                 ORDER BY queue_pos, id",
                member = in_open_label("runs.repo", "runs.number")
            ))?;
            stmt.query_map([REVIEW], queued_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut dropped = Vec::new();
        for row in rows {
            let run = queued_run(row)?;
            if !pick(&run) {
                continue;
            }
            tx.execute(
                &format!(
                    "UPDATE runs SET status = 'superseded', finished_at = {NOW}, queue_pos = NULL
                     WHERE id = ?1 AND status = 'queued'"
                ),
                [run.id],
            )?;
            dropped.push(run);
        }
        tx.commit()
            .wrap_err("superseding reviews of authors that are only listed")?;
        Ok(dropped)
    }

    /// Supersedes every review queued but not started of a PR that's
    /// [`Stale`] for `me` as last polled, of `only` if given, except those
    /// started by hand. Returns each PR it touched, once, with why.
    pub fn supersede_stale_reviews(
        &mut self,
        me: &str,
        only: Option<&PrKey>,
    ) -> Result<Vec<(PrKey, Stale)>> {
        let (repo, number) = only.map(|k| (k.repo.to_string(), k.number)).unzip();
        // Immediate: it reads before it writes, alongside other connections.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stale: Vec<(i64, String, u32, String)> = {
            let mut stmt = tx.prepare_cached(&format!(
                "SELECT r.id, r.repo, r.number, {stale} AS why
                 FROM runs r JOIN prs p ON p.repo = r.repo AND p.number = r.number
                 WHERE r.status = 'queued' AND r.kind = ?2 AND NOT r.by_hand
                       AND (?3 IS NULL OR (r.repo = ?3 AND r.number = ?4))
                       AND why IS NOT NULL
                 ORDER BY r.repo, r.number, r.id",
                stale = stale()
            ))?;
            stmt.query_map(params![me, REVIEW, repo, number], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut dropped: Vec<(PrKey, Stale)> = Vec::new();
        for (id, repo, number, why) in stale {
            tx.execute(
                &format!(
                    "UPDATE runs SET status = 'superseded', finished_at = {NOW}, queue_pos = NULL
                     WHERE id = ?1 AND status = 'queued'"
                ),
                [id],
            )?;
            let Some(why) = Stale::parse(&why) else {
                bail!("unknown stale reason {why:?}");
            };
            let key = PrKey {
                repo: RepoName::parse(&repo)?,
                number,
            };
            if dropped.last().is_none_or(|(last, _)| *last != key) {
                dropped.push((key, why));
            }
        }
        tx.commit().wrap_err("superseding stale queued reviews")?;
        Ok(dropped)
    }

    /// The PRs that the search for listed authors found before, as last
    /// polled: open, ready, by someone else, marked as by a listed author and
    /// with activity since `since`, if set. Each with its profile and author.
    pub fn listed_prs(
        &self,
        me: &str,
        since: Option<&str>,
    ) -> Result<Vec<(PrKey, String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, number, profile, author FROM prs
             WHERE open AND listed_author AND NOT is_draft AND lower(author) != lower(?1)
                   AND (?2 IS NULL OR github_updated_at IS NULL OR github_updated_at >= ?2)
             ORDER BY repo, number",
        )?;
        let rows = stmt
            .query_map(params![me, since], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(repo, number, profile, author)| {
                let repo = RepoName::parse(&repo)?;
                Ok((PrKey { repo, number }, profile, author))
            })
            .collect()
    }

    /// Re-evaluates each PR of someone else's that's marked as by a listed
    /// author, open or not (a sync that couldn't find it while a team was
    /// unknown closed it, and its queued review still runs), with `still`,
    /// given its profile and author: `Some(false)`
    /// unmarks it, and `None`, as when a team's members aren't known, leaves
    /// it. Of a PR unmarked that nothing else asks you to review (no request,
    /// pending or cleared by a teammate's review, URL pin or open label), the
    /// queued reviews not started by hand are superseded. Returns each PR
    /// unmarked, with its author and the number of reviews superseded. Marking
    /// is left to the PR's next refresh, which raises the trigger.
    pub fn unlist_authors(
        &mut self,
        me: &str,
        still: impl Fn(&str, &str) -> Option<bool>,
    ) -> Result<Vec<(PrKey, String, usize)>> {
        // Immediate: it reads before it writes, alongside other connections.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let listed: Vec<(String, u32, String, String)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT repo, number, profile, author FROM prs
                 WHERE listed_author AND lower(author) != lower(?1)
                 ORDER BY repo, number",
            )?;
            stmt.query_map([me], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut unlisted = Vec::new();
        for (repo, number, profile, author) in listed {
            if still(&profile, &author) != Some(false) {
                continue;
            }
            tx.execute(
                "UPDATE prs SET listed_author = 0 WHERE repo = ?1 AND number = ?2",
                params![repo, number],
            )?;
            let superseded = tx.execute(
                &format!(
                    "UPDATE runs SET status = 'superseded', finished_at = {NOW}, queue_pos = NULL
                     WHERE repo = ?2 AND number = ?3 AND status = 'queued' AND kind = ?4
                           AND NOT by_hand
                           AND EXISTS (SELECT 1 FROM prs p
                                       WHERE p.repo = runs.repo AND p.number = runs.number
                                             AND NOT p.reviewer AND p.pinned_at IS NULL
                                             AND NOT {member} AND NOT {cleared})",
                    member = in_open_label("runs.repo", "runs.number"),
                    cleared = teammate_cleared()
                ),
                params![me, repo, number, REVIEW],
            )?;
            unlisted.push((
                PrKey {
                    repo: RepoName::parse(&repo)?,
                    number,
                },
                author,
                superseded,
            ));
        }
        tx.commit().wrap_err("unlisting authors")?;
        Ok(unlisted)
    }

    /// How many reviews [`Store::supersede_stale_reviews`] would supersede
    /// for `me` now.
    pub fn stale_review_count(&self, me: &str) -> Result<u32> {
        Ok(self.conn.query_row(
            &format!(
                "SELECT count(*) FROM runs r JOIN prs p ON p.repo = r.repo AND p.number = r.number
                 WHERE r.status = 'queued' AND r.kind = ?2 AND NOT r.by_hand
                       AND ({stale}) IS NOT NULL",
                stale = stale()
            ),
            params![me, REVIEW],
            |row| row.get(0),
        )?)
    }

    /// Why `key` is [`Stale`] for `me` as last polled, if it is.
    pub fn stale_reason(&self, key: &PrKey, me: &str) -> Result<Option<Stale>> {
        let code: Option<Option<String>> = self
            .conn
            .query_row(
                &format!(
                    "SELECT {} FROM prs p WHERE p.repo = ?2 AND p.number = ?3",
                    stale()
                ),
                params![me, key.repo.to_string(), key.number],
                |row| row.get(0),
            )
            .optional()?;
        Ok(code.flatten().as_deref().and_then(Stale::parse))
    }

    /// How many [`Store::queued_reviews`] there are that `counted` picks by
    /// the profile each was queued under and its PR's author, leaving out
    /// PRs with a `.claude` hold: what releasing those starts.
    pub fn queued_review_count(&self, counted: impl Fn(&str, &str) -> bool) -> Result<u32> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT profile, {RUN_AUTHOR}, count(*) FROM runs
             WHERE status = 'queued' AND kind = ?1 AND NOT {held}
             GROUP BY profile, author",
            held = claude_held("runs.repo", "runs.number", "runs.base_sha", "runs.head_sha")
        ))?;
        let rows = stmt
            .query_map([REVIEW], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter(|(profile, author, _)| counted(profile, author))
            .map(|(_, _, n)| n)
            .sum())
    }

    /// `key`'s review that's queued but not started, if any.
    pub fn queued_review(&self, key: &PrKey) -> Result<Option<QueuedRun>> {
        let row = self
            .conn
            .query_row(
                &format!(
                    "SELECT id, repo, number, profile, head_sha, base_sha, from_sha, {RUN_AUTHOR},
                            {RUN_EFFORT}
                     FROM runs WHERE status = 'queued' AND kind = ?1 AND repo = ?2 AND number = ?3
                     ORDER BY id DESC LIMIT 1"
                ),
                params![REVIEW, key.repo.to_string(), key.number],
                queued_row,
            )
            .optional()?;
        row.map(queued_run).transpose()
    }

    /// Asks the running `serve` to review `key` now, at `effort` if given
    /// rather than its profile's, past what you were `shown` holds it for
    /// `.claude`; see [`Store::take_start_requests`].
    pub fn request_start(&self, key: &PrKey, effort: Option<Effort>, shown: &Shown) -> Result<()> {
        self.conn.execute(
            &format!(
                "INSERT INTO start_requests (repo, number, requested_at, effort, shown)
                 VALUES (?1, ?2, {NOW}, ?3, ?4)"
            ),
            params![
                key.repo.to_string(),
                key.number,
                effort.map(Effort::name),
                serde_json::to_string(shown)?
            ],
        )?;
        Ok(())
    }

    /// Removes and returns the PRs `sanic-review review` asked to review
    /// now, oldest first, each with the effort it asked for and what it showed.
    pub fn take_start_requests(&mut self) -> Result<Vec<(PrKey, Option<Effort>, Shown)>> {
        let tx = self.conn.transaction()?;
        let rows = tx
            .prepare("SELECT repo, number, effort, shown FROM start_requests ORDER BY id")?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        tx.execute("DELETE FROM start_requests", [])?;
        tx.commit().wrap_err("taking start requests")?;
        rows.into_iter()
            .map(|(repo, number, effort, shown)| {
                let key = PrKey {
                    repo: RepoName::parse(&repo)?,
                    number,
                };
                let shown = started_past(shown.as_deref())?.unwrap_or_default();
                Ok((key, known_effort(effort.as_deref()), shown))
            })
            .collect()
    }

    pub fn run(&self, id: i64) -> Result<Option<RunRecord>> {
        Ok(self
            .conn
            .query_row(
                "SELECT status, error, suggested_verdict, session_id, transcript_path,
                        source_run, instruction
                 FROM runs WHERE id = ?1",
                [id],
                |row| {
                    Ok(RunRecord {
                        status: row.get(0)?,
                        error: row.get(1)?,
                        suggested_verdict: row.get(2)?,
                        session_id: row.get(3)?,
                        transcript_path: row.get(4)?,
                        source_run: row.get(5)?,
                        instruction: row.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    /// A run's drafts, summary first.
    pub fn drafts(&self, run_id: i64) -> Result<Vec<Draft>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT kind, path, line, start_line, side, severity,
                    coalesce(edited_body, original_body), status, unanchored, id,
                    edited_body IS NOT NULL, based_on, note
             FROM drafts WHERE run_id = ?1 ORDER BY kind != 'summary', id",
        )?;
        let drafts = stmt
            .query_map([run_id], |row| {
                Ok(Draft {
                    kind: row.get(0)?,
                    path: row.get(1)?,
                    line: row.get(2)?,
                    start_line: row.get(3)?,
                    side: row.get(4)?,
                    severity: row.get(5)?,
                    body: row.get(6)?,
                    status: row.get(7)?,
                    unanchored: row.get(8)?,
                    id: row.get(9)?,
                    edited: row.get(10)?,
                    based_on: row.get(11)?,
                    note: row.get(12)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(drafts)
    }

    /// Runs queued and running. A queued run is `held` rather
    /// than `queued` when it won't start by itself: an automatic review
    /// that `manual` holds, by the profile and author it was queued under,
    /// or one the `.claude` hold keeps. One whose head isn't checked for
    /// `.claude` yet is `queued`: it starts once the check passes. One you
    /// started ([`Store::start_past`]) is on its way to the worker, and held
    /// only by what you weren't shown then. One that starts after a clean
    /// check is held when the check failed or found such a thing, and manual
    /// reviews never hold it. One an earlier `serve` started
    /// ([`Store::recover_runs`]) goes back through the holds, as an automatic
    /// one does. A regeneration is never held.
    pub fn run_counts(&self, manual: impl Fn(&str, &str) -> bool) -> Result<RunCounts> {
        let mut counts = RunCounts {
            running: self.conn.query_row(
                "SELECT count(*) FROM runs WHERE status = 'running'",
                [],
                |row| row.get(0),
            )?,
            ..RunCounts::default()
        };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT kind = ?1, by_hand_live, start_after_check, {blocked},
                    NOT EXISTS (SELECT 1 FROM claude_checks c
                                WHERE c.repo = runs.repo AND c.number = runs.number
                                      AND c.base_sha = runs.base_sha
                                      AND c.head_sha = runs.head_sha),
                    profile, {RUN_AUTHOR}, repo, number, base_sha, head_sha, started_past
             FROM runs WHERE status = 'queued'",
            blocked = claude_blocked("runs.repo", "runs.number", "runs.base_sha", "runs.head_sha")
        ))?;
        let rows = stmt.query_map([REVIEW], |row| {
            Ok((
                [
                    row.get::<_, bool>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, bool>(4)?,
                ],
                (row.get::<_, String>(5)?, row.get::<_, String>(6)?),
                (
                    (row.get::<_, String>(7)?, row.get(8)?),
                    (row.get::<_, String>(9)?, row.get::<_, String>(10)?),
                    row.get::<_, Option<String>>(11)?,
                ),
            ))
        })?;
        for row in rows {
            let ([review, started, after_check, blocked, unchecked], (profile, author), of) = row?;
            // Whether you weren't shown all that blocks it, and whether its
            // check failed.
            let blocked_by = || -> Result<(bool, bool)> {
                if !blocked {
                    return Ok((false, false));
                }
                let ((repo, number), (base, head), past) = &of;
                let key = PrKey {
                    repo: RepoName::parse(repo)?,
                    number: *number,
                };
                let now = holds_now(&self.conn, &key, base, head)?;
                let shown = started_past(past.as_deref())?.unwrap_or_default();
                Ok((!shown.covers(&now), now.failed))
            };
            let held = if !review {
                false
            } else if started && !unchecked {
                blocked_by()?.0
            } else if after_check {
                let (unseen, failed) = blocked_by()?;
                unseen || failed
            } else {
                blocked || manual(&profile, &author)
            };
            if held {
                counts.held += 1;
            } else {
                counts.queued += 1;
            }
        }
        Ok(counts)
    }

    /// The PR's title, description, author and threads as last polled, for a
    /// brief drafted for `viewer`.
    pub fn pr_context(&self, key: &PrKey, viewer: &str) -> Result<Option<PrContext>> {
        // One read transaction, so every read below sees the same commit
        // (the store is in WAL mode); dropped, it ends without writing.
        let _read = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        self.context(key, viewer)
    }

    /// [`Store::pr_context`] once the bodies of comments `ids` are settled
    /// for a wait that began at `cursor` (see [`Store::detail_settled`]),
    /// both read in one transaction, so the context is what was settled.
    /// `None` while any is still waiting; `Some(None)` if the PR isn't
    /// stored.
    pub fn settled_context(
        &self,
        key: &PrKey,
        viewer: &str,
        ids: &[String],
        cursor: i64,
    ) -> Result<Option<Option<PrContext>>> {
        let _read = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        if !self.detail_settled(ids, cursor)? {
            return Ok(None);
        }
        self.context(key, viewer).map(Some)
    }

    /// [`Store::pr_context`], in whatever transaction the caller holds.
    fn context(&self, key: &PrKey, viewer: &str) -> Result<Option<PrContext>> {
        let repo = key.repo.to_string();
        let Some((title, body, url, author)) = self
            .conn
            .query_row(
                "SELECT title, body, url, author FROM prs WHERE repo = ?1 AND number = ?2",
                params![repo, key.number],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let threads = self.threads(key)?;
        let from_drafts = self.posted_from_drafts(key, &threads, viewer)?;
        Ok(Some(PrContext {
            title,
            body,
            url,
            author,
            threads,
            in_progress: self.in_progress_review(key)?,
            viewer: viewer.to_owned(),
            from_drafts,
        }))
    }

    /// The ids of `threads`' comments posted from comment drafts of
    /// `key`'s runs: the first comment of each thread a draft started, as
    /// [`Posted`] tells them for the dashboard, and each reply a draft
    /// posted in an existing thread, which is `viewer`'s in that thread and
    /// word for word the draft, the newest such when there are several. A
    /// comment goes to one reply at most.
    fn posted_from_drafts(
        &self,
        key: &PrKey,
        threads: &[Thread],
        viewer: &str,
    ) -> Result<HashSet<String>> {
        let posted = Posted::of(threads, &self.posted_drafts(key)?, viewer);
        let mut ids: HashSet<String> = threads
            .iter()
            .filter(|t| posted.draft_of(t).is_some())
            .filter_map(Thread::first_comment_id)
            .map(str::to_owned)
            .collect();
        let mut stmt = self.conn.prepare_cached(
            "SELECT d.thread_id, coalesce(d.edited_body, d.original_body)
             FROM drafts d JOIN runs r ON r.id = d.run_id
             WHERE r.repo = ?1 AND r.number = ?2 AND d.kind = 'comment'
               AND d.status = 'posted' AND d.thread_choice = 'reply'
               AND d.posted_comment IS NULL
             ORDER BY d.id",
        )?;
        let replies = stmt
            .query_map(params![key.repo.to_string(), key.number], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (thread, body) in replies {
            let reply = threads
                .iter()
                .filter(|t| t.id == thread)
                .flat_map(|t| &t.comments)
                .rev()
                .find(|c| {
                    !ids.contains(&c.id) && is_login(&c.author, viewer) && matches_body(c, &body)
                });
            if let Some(reply) = reply {
                ids.insert(reply.id.clone());
            }
        }
        Ok(ids)
    }

    /// Your own review pending on GitHub for `key`, as last polled,
    /// unless it's one a submit here left pending, which is the submit's
    /// to settle rather than yours.
    pub fn in_progress_review(&self, key: &PrKey) -> Result<Option<InProgressReview>> {
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT review_id, comments FROM in_progress_reviews i
                 WHERE repo = ?1 AND number = ?2 AND NOT EXISTS (
                     SELECT 1 FROM pending_reviews p
                     WHERE p.repo = i.repo AND p.number = i.number
                       AND p.node_id = i.review_id)",
                params![key.repo.to_string(), key.number],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(id, comments)| {
            Ok(InProgressReview {
                id,
                comments: serde_json::from_str(&comments)
                    .wrap_err("reading your pending review's comments")?,
            })
        })
        .transpose()
    }

    /// Records how run `id`'s procedure check came out.
    pub fn record_procedure_check(&self, id: i64, check: &ProcedureCheck) -> Result<()> {
        self.conn.execute(
            "UPDATE runs SET procedure_check = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(check)?],
        )?;
        Ok(())
    }

    /// Records that run `id`'s agent was shown `comments` of your pending
    /// review.
    pub fn record_in_progress_shown(&self, id: i64, comments: usize) -> Result<()> {
        self.conn.execute(
            "UPDATE runs SET in_progress_comments = ?2 WHERE id = ?1",
            params![id, i64::try_from(comments).unwrap_or(i64::MAX)],
        )?;
        Ok(())
    }

    /// `key`'s threads as last polled, each's comments oldest first,
    /// without those deleted on GitHub: a deleted comment, a deleted
    /// thread, and a review thread whose every comment was deleted. Your
    /// reaction to a deleted comment goes with it.
    pub fn threads(&self, key: &PrKey) -> Result<Vec<Thread>> {
        let repo = key.repo.to_string();
        let mut threads_stmt = self.conn.prepare_cached(
            "SELECT thread_id, path, line, resolved, start_line, side, head_sha, outdated,
                    original_start_line, original_line, original_commit, diff_hunk
             FROM threads WHERE repo = ?1 AND number = ?2 AND deleted_at IS NULL
             ORDER BY rowid",
        )?;
        let mut comments_stmt = self.conn.prepare_cached(&format!(
            "SELECT id, author, body, created_at, by_bot, reacted_at, url,
                    deleted_at IS NOT NULL, edited_at, {BODY_STATE}, published_at
             FROM comments c
             WHERE repo = ?1 AND number = ?2 AND thread_id = ?3 ORDER BY created_at, rowid"
        ))?;
        // All the PR's reactions at once, rather than a query per comment.
        let mut reactions: HashMap<String, Vec<Reaction>> = HashMap::new();
        for row in self
            .conn
            .prepare_cached(
                "SELECT x.comment_id, x.login, x.reacted_at FROM reactions x
                 JOIN comments c ON c.id = x.comment_id
                 WHERE c.repo = ?1 AND c.number = ?2
                 ORDER BY x.reacted_at, x.login",
            )?
            .query_map(params![repo, key.number], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Reaction {
                        login: row.get(1)?,
                        at: row.get(2)?,
                    },
                ))
            })?
        {
            let (comment, reaction) = row?;
            reactions.entry(comment).or_default().push(reaction);
        }
        let mut threads: Vec<Thread> = threads_stmt
            .query_map(params![repo, key.number], |row| {
                let side: Option<String> = row.get(5)?;
                Ok(Thread {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    line: row.get(2)?,
                    resolved: row.get(3)?,
                    diff_hunk: row.get(11)?,
                    place: Placement {
                        start_line: row.get(4)?,
                        side: side.map(|side| {
                            if side == "LEFT" {
                                Side::Left
                            } else {
                                Side::Right
                            }
                        }),
                        head: row.get(6)?,
                        outdated: row.get(7)?,
                        original_start_line: row.get(8)?,
                        original_line: row.get(9)?,
                        original_commit: row.get(10)?,
                    },
                    comments: Vec::new(),
                    first_id: None,
                    complete: false,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        for thread in &mut threads {
            let comments = comments_stmt
                .query_map(params![repo, key.number, thread.id], comment_row)?
                .collect::<rusqlite::Result<Vec<(Comment, bool)>>>()?;
            thread.first_id = comments
                .first()
                .filter(|(_, deleted)| *deleted)
                .map(|(c, _)| c.id.clone());
            thread.comments = comments
                .into_iter()
                .filter(|(_, deleted)| !deleted)
                .map(|(mut comment, _)| {
                    comment.reactions = reactions.remove(&comment.id).unwrap_or_default();
                    comment
                })
                .collect();
        }
        // A review thread with no comment left is gone, as on GitHub; the
        // conversation stays, as it does with none.
        threads.retain(|t| {
            t.id == CONVERSATION_THREAD || !t.comments.is_empty() || t.first_id.is_none()
        });
        Ok(threads)
    }
}

/// A comment as [`Store::threads`] selects it, and whether it's deleted.
fn comment_row(row: &Row<'_>) -> rusqlite::Result<(Comment, bool)> {
    Ok((
        Comment {
            id: row.get(0)?,
            author: row.get(1)?,
            body: row.get(2)?,
            created_at: row.get(3)?,
            published_at: row.get(10)?,
            by_bot: row.get(4)?,
            reacted_at: row.get(5)?,
            url: row.get(6)?,
            reactions: Vec::new(),
            edited_at: row.get(8)?,
            body_state: body_state(row.get(9)?),
        },
        row.get::<_, bool>(7)?,
    ))
}

/// What a regeneration of run `source` takes from it: its PR, profile,
/// head, base and session, the PR's head now, the review it's from, and
/// the run whose worktree path its session lives under.
type SourceRow = (
    String,
    u32,
    String,
    String,
    String,
    Option<String>,
    String,
    i64,
    i64,
);

fn source_row(tx: &Transaction<'_>, source: i64) -> Result<Option<SourceRow>> {
    Ok(tx
        .query_row(
            &format!(
                "SELECT r.repo, r.number, r.profile, r.head_sha, r.base_sha, r.session_id,
                        p.head_sha, coalesce(r.source_run, r.id), {}
                 FROM runs r JOIN prs p ON p.repo = r.repo AND p.number = r.number
                 WHERE r.id = ?1",
                worktree_run("r")
            ),
            [source],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )
        .optional()?)
}

/// A regeneration of `original` or its revisions that's queued or running.
fn underway(tx: &Transaction<'_>, original: i64) -> Result<Option<i64>> {
    Ok(tx
        .query_row(
            "SELECT id FROM runs WHERE source_run = ?1 AND status IN ('queued', 'running')",
            [original],
            |row| row.get(0),
        )
        .optional()?)
}

/// Why a run of PR `number` in `repo` under `profile` can't be revised, if
/// the PR is under another one now.
fn profile_moved(
    tx: &Transaction<'_>,
    repo: &str,
    number: u32,
    profile: &str,
) -> Result<Option<Refusal>> {
    let pr_profile: String = tx.query_row(
        "SELECT profile FROM prs WHERE repo = ?1 AND number = ?2",
        params![repo, number],
        |row| row.get(0),
    )?;
    Ok((pr_profile != profile).then(|| Refusal::ProfileMoved {
        run_profile: profile.to_owned(),
        pr_profile,
    }))
}

/// Why draft `draft` of run `run` can't be revised on its own, if it can't.
fn unrevisable(tx: &Transaction<'_>, run: i64, draft: i64) -> Result<Option<Refusal>> {
    let status: Option<String> = tx
        .query_row(
            "SELECT status FROM drafts WHERE id = ?1 AND run_id = ?2",
            [draft, run],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match status.as_deref() {
        None => Some(Refusal::NoSuchDraft),
        Some("posted") => Some(Refusal::Posted),
        Some(_) => None,
    })
}

/// Copies draft `id` into run `run` as it stands, based on it, why the
/// agent dropped it included: dropped now, with `dropped`'s reason, it's
/// rejected and posts nothing in a thread.
fn copy_draft(tx: &Transaction<'_>, run: i64, id: i64, dropped: Option<&str>) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO drafts (run_id, kind, path, line, start_line, side, severity,
                                 confidence, original_body, edited_body, status, unanchored,
                                 based_on, thread_choice, thread_id, react_to, note,
                                 drop_reason, obsolete, created_at, updated_at)
             SELECT ?1, kind, path, line, start_line, side, severity, confidence,
                    original_body, edited_body,
                    CASE WHEN ?3 IS NULL THEN status ELSE 'rejected' END, unanchored, id,
                    CASE WHEN ?3 IS NULL THEN thread_choice END,
                    CASE WHEN ?3 IS NULL THEN thread_id END,
                    CASE WHEN ?3 IS NULL THEN react_to END,
                    note, coalesce(?3, drop_reason), obsolete, {NOW}, {NOW}
             FROM drafts WHERE id = ?2"
        ),
        params![run, id, dropped],
    )?;
    Ok(())
}

/// Stores `result`'s drafts for run `id`, which, for a regeneration or a
/// resumed push review, start from `revision`'s as its basis says, and
/// marks the run succeeded.
fn store_review(
    tx: &Transaction<'_>,
    id: i64,
    result: &ReviewResult,
    revision: Option<(&Source<'_>, &Basis)>,
) -> Result<()> {
    succeed(tx, id, result, None)?;
    let base = |based_on: Option<i64>| -> Result<Option<Base>> {
        match revision {
            Some((source, _)) => Base::find(tx, source, based_on),
            None => Ok(None),
        }
    };
    // Base drafts already carried over whole, so a repeat is pending.
    let mut kept = HashSet::new();
    let none = (None, None, None, None);
    let summary_based_on = revision.as_ref().and_then(|(_, basis)| basis.summary);
    let summary = Stored::new(
        "summary",
        &none,
        (&result.summary, result.summary_note.as_deref()),
        base(summary_based_on)?,
        &mut kept,
    );
    insert_draft(tx, (id, "summary"), &none, None, &summary)?;
    for (i, draft) in result.comments.iter().enumerate() {
        let c = &draft.comment;
        let based_on = revision
            .as_ref()
            .and_then(|(_, basis)| basis.comments.get(i).copied().flatten());
        let anchor = (
            Some(c.path.clone()),
            Some(c.line),
            c.start_line,
            Some(c.side.as_str().to_owned()),
        );
        let stored = Stored::new(
            "comment",
            &anchor,
            (&c.body, c.note.as_deref()),
            base(based_on)?,
            &mut kept,
        );
        insert_draft(
            tx,
            (id, "comment"),
            &anchor,
            Some((c, draft.unanchored)),
            &stored,
        )?;
    }
    Ok(())
}

/// The statuses [`dismiss`] acts on.
const DISMISSABLE: &str = "('pending', 'accepted', 'dismissed')";

/// Copies `carried`, a draft of the run a review resumed, to run `run`,
/// on its lines at the new head, as it stands now, if it matches `only`,
/// an SQL condition on it.
fn carry_draft(tx: &Transaction<'_>, run: i64, carried: &Carried, only: &str) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO drafts (run_id, kind, path, line, start_line, side, severity,
                                 confidence, original_body, edited_body, status, unanchored,
                                 based_on, thread_choice, thread_id, react_to, note,
                                 drop_reason, obsolete, created_at, updated_at)
             SELECT ?1, kind, path, ?3, ?4, side, severity, confidence, original_body,
                    edited_body, status, ?5, id, thread_choice, thread_id, react_to, note,
                    drop_reason, obsolete, {NOW}, {NOW}
             FROM drafts WHERE id = ?2 AND {only}"
        ),
        params![
            run,
            carried.draft,
            carried.line,
            carried.start_line,
            carried.unanchored
        ],
    )?;
    Ok(())
}

/// Records `dismissed` on run `run`'s copies of the drafts they name: a
/// pending one you haven't edited is set aside as `dismissed`, and one you
/// accepted or edited keeps its status, flagged, since it's yours. Either
/// way the agent's reason is kept. A rejected one is left alone.
fn dismiss(tx: &Transaction<'_>, run: i64, dismissed: &[Dismissal]) -> Result<()> {
    for dismissal in dismissed {
        tx.execute(
            &format!(
                "UPDATE drafts SET obsolete = ?3,
                     status = CASE WHEN status = 'pending' AND edited_body IS NULL
                              THEN 'dismissed' ELSE status END
                 WHERE run_id = ?1 AND based_on = ?2 AND status IN {DISMISSABLE}"
            ),
            params![run, dismissal.id, dismissal.reason],
        )?;
    }
    Ok(())
}

/// Inserts `stored` as a draft of `kind` for run `run`, at `anchor`; a
/// comment also brings its severity and confidence, and whether it's off
/// the diff.
fn insert_draft(
    tx: &Transaction<'_>,
    (run, kind): (i64, &str),
    anchor: &Anchor,
    comment: Option<(&InlineComment, bool)>,
    stored: &Stored,
) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO drafts (run_id, kind, path, line, start_line, side, severity,
                                 confidence, original_body, edited_body, status, unanchored,
                                 based_on, thread_choice, thread_id, react_to, note,
                                 obsolete, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     ?17, ?18, {NOW}, {NOW})"
        ),
        params![
            run,
            kind,
            anchor.0,
            anchor.1,
            anchor.2,
            anchor.3,
            comment.map(|(c, _)| c.severity.as_str()),
            comment.map(|(c, _)| c.confidence.as_str()),
            stored.original_body,
            stored.edited_body,
            stored.status,
            comment.is_some_and(|(_, unanchored)| unanchored),
            stored.based_on,
            stored.choice.0,
            stored.choice.1,
            stored.choice.2,
            stored.note,
            stored.obsolete
        ],
    )?;
    Ok(())
}

/// The runs whose sessions run `id`'s continues, latest first: the run
/// each resumed, or for a regeneration from before that was recorded, its
/// source.
pub(crate) fn lineage(conn: &rusqlite::Connection, id: i64) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE chain(id, depth) AS (
             SELECT coalesce(resumed_from, source_run), 1 FROM runs WHERE id = ?1
             UNION
             SELECT coalesce(r.resumed_from, r.source_run), c.depth + 1
             FROM runs r JOIN chain c ON r.id = c.id
         )
         SELECT id FROM chain WHERE id IS NOT NULL ORDER BY depth",
    )?;
    let ids = stmt
        .query_map([id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(ids)
}

/// Run `run`'s drafts as a revision starts from them.
fn baseline(conn: &rusqlite::Connection, run: i64) -> Result<Vec<BaselineDraft>> {
    let mut stmt = conn.prepare(
        "SELECT id, kind, path, line, start_line, side, coalesce(edited_body, original_body),
                status, edited_body IS NOT NULL, note, obsolete
         FROM drafts WHERE run_id = ?1 ORDER BY kind != 'summary', id",
    )?;
    let drafts = stmt
        .query_map([run], |row| {
            Ok(BaselineDraft {
                id: row.get(0)?,
                kind: row.get(1)?,
                path: row.get(2)?,
                line: row.get(3)?,
                start_line: row.get(4)?,
                side: row.get(5)?,
                text: row.get(6)?,
                status: row.get(7)?,
                edited: row.get(8)?,
                note: row.get(9)?,
                obsolete: row.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(drafts)
}

/// A baseline draft a revised one names, as stored now and as the agent
/// was shown it, which differ if you changed it while the agent ran.
struct Base {
    id: i64,
    kind: String,
    anchor: Anchor,
    original_body: String,
    edited_body: Option<String>,
    status: String,
    /// Its thread choice's columns, as stored.
    choice: Choice,
    note: Option<String>,
    /// Why the agent flagged it as probably obsolete, which a regeneration
    /// keeping it keeps, and a push review keeping it drops.
    obsolete: Option<String>,
    shown: Option<String>,
}

/// A draft's `thread_choice`, `thread_id` and `react_to`.
type Choice = (Option<String>, Option<String>, Option<String>);

/// A draft's `path`, `line`, `start_line` and `side`.
type Anchor = (Option<String>, Option<u32>, Option<u32>, Option<String>);

/// The drafts a run's own start from: those of `run`, which a
/// regeneration revises or a push review resumed, as the agent was shown
/// them, and for a push review, where each one's lines went at its head.
struct Source<'a> {
    run: i64,
    baseline: &'a [BaselineDraft],
    moved: &'a [Carried],
    /// A push review's: one it drafts again word for word, it stands
    /// behind again, so its flag as probably obsolete goes.
    push: bool,
}

impl Base {
    /// `source`'s draft `id`, if it is one, on its lines as they moved.
    fn find(tx: &Transaction<'_>, source: &Source<'_>, id: Option<i64>) -> Result<Option<Self>> {
        let Some(id) = id else { return Ok(None) };
        let shown = source
            .baseline
            .iter()
            .find(|d| d.id == id)
            .map(|d| d.text.clone());
        let base = tx
            .query_row(
                "SELECT id, kind, path, line, start_line, side, original_body, edited_body, status,
                        thread_choice, thread_id, react_to, note, obsolete
                 FROM drafts WHERE id = ?1 AND run_id = ?2",
                params![id, source.run],
                |row| {
                    Ok(Self {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                        anchor: (row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?),
                        original_body: row.get(6)?,
                        edited_body: row.get(7)?,
                        status: row.get(8)?,
                        choice: (row.get(9)?, row.get(10)?, row.get(11)?),
                        note: row.get(12)?,
                        obsolete: row.get::<_, Option<String>>(13)?.filter(|_| !source.push),
                        shown,
                    })
                },
            )
            .optional()?;
        Ok(base.map(|mut base| {
            if let Some(moved) = source.moved.iter().find(|m| m.draft == base.id) {
                base.anchor.1 = moved.line;
                base.anchor.2 = moved.start_line;
            }
            base
        }))
    }

    /// Whether `body` is this draft word for word: as it stands, or as the
    /// agent was shown it.
    fn is(&self, body: &str) -> bool {
        self.edited_body.as_deref().unwrap_or(&self.original_body) == body
            || self.shown.as_deref() == Some(body)
    }
}

/// How a draft is stored: its text, your edit, its status and thread
/// choice, its note, and what it's based on. A revised draft that's word
/// for word its base (as it stands, or as the agent was shown it), at the
/// same anchor, keeps the base's edit, status and choice as they stand,
/// and its note unless it brings its own, unless an earlier draft already
/// kept them (`kept`) or the base is dismissed; any other is pending.
struct Stored {
    original_body: String,
    edited_body: Option<String>,
    status: String,
    choice: Choice,
    note: Option<String>,
    obsolete: Option<String>,
    based_on: Option<i64>,
}

impl Stored {
    fn new(
        kind: &str,
        anchor: &Anchor,
        (body, note): (&str, Option<&str>),
        base: Option<Base>,
        kept: &mut HashSet<i64>,
    ) -> Self {
        match base {
            Some(base)
                if base.kind == kind
                    && base.anchor == *anchor
                    && base.is(body)
                    // One the agent set aside and now drafts again is new.
                    && base.status != "dismissed"
                    && kept.insert(base.id) =>
            {
                Self {
                    original_body: base.original_body,
                    edited_body: base.edited_body,
                    status: base.status,
                    choice: base.choice,
                    note: note.map(str::to_owned).or(base.note),
                    obsolete: base.obsolete,
                    based_on: Some(base.id),
                }
            }
            // A summary isn't revised from a comment, or the other way.
            base => Self {
                original_body: body.to_owned(),
                edited_body: None,
                status: "pending".into(),
                choice: (None, None, None),
                note: note.map(str::to_owned),
                obsolete: None,
                based_on: base.filter(|b| b.kind == kind).map(|b| b.id),
            },
        }
    }
}

/// Marks run `id` succeeded with `result`'s verdict and session, the run
/// it resumed and, for one that found nothing new, `no_update`.
fn succeed(
    tx: &Transaction<'_>,
    id: i64,
    result: &ReviewResult,
    no_update: Option<&str>,
) -> Result<()> {
    tx.execute(
        &format!(
            "UPDATE runs SET status = 'succeeded', suggested_verdict = ?2, session_id = ?3,
                 transcript_path = ?4, resumed_from = coalesce(?5, resumed_from),
                 worktree_run = coalesce((SELECT {} FROM runs f WHERE f.id = ?5), worktree_run),
                 no_update = ?6, finished_at = {NOW}
             WHERE id = ?1",
            worktree_run("f")
        ),
        params![
            id,
            result.verdict.as_str(),
            result.session_id,
            result.transcript_path,
            result.resumed_from,
            no_update
        ],
    )?;
    Ok(())
}

type QueuedRow = (
    i64,
    String,
    u32,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
);

/// The author of the PR of the `runs` row being read, as last polled, as
/// SQL that [`queued_row`] reads.
const RUN_AUTHOR: &str = "coalesce((SELECT p.author FROM prs p
                                    WHERE p.repo = runs.repo AND p.number = runs.number),
                                   '') AS author";

fn queued_run(
    (id, repo, number, profile, head_sha, base_sha, from_sha, author, own, pr): QueuedRow,
) -> Result<QueuedRun> {
    Ok(QueuedRun {
        id,
        revision: None,
        resume: None,
        worktree: None,
        lineage: Vec::new(),
        effort: known_effort(own.as_deref()).or_else(|| known_effort(pr.as_deref())),
        request: ReviewRequest {
            key: PrKey {
                repo: RepoName::parse(&repo)?,
                number,
            },
            author,
            profile,
            head_sha,
            base_sha,
            trigger: from_sha.map_or(ReviewTrigger::Requested, |from_sha| ReviewTrigger::Push {
                from_sha,
            }),
        },
    })
}

/// The efforts of the `runs` row being read, as SQL that [`queued_row`]
/// reads: its own, and its PR's, which it runs at when it has none.
const RUN_EFFORT: &str = "runs.effort AS effort,
                          (SELECT p.effort FROM prs p
                           WHERE p.repo = runs.repo AND p.number = runs.number) AS pr_effort";

/// The effort run `id` runs at, from [`RUN_EFFORT`]; `None` for its
/// profile's.
fn effort_in(conn: &rusqlite::Connection, id: i64) -> Result<Option<Effort>> {
    let efforts: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            &format!("SELECT {RUN_EFFORT} FROM runs WHERE id = ?1"),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(efforts
        .and_then(|(own, pr)| known_effort(own.as_deref()).or_else(|| known_effort(pr.as_deref()))))
}

/// A stored effort; one this build doesn't know, as after a downgrade,
/// follows the profile's rather than failing every read of the queue.
fn known_effort(effort: Option<&str>) -> Option<Effort> {
    effort.and_then(|e| e.parse().ok())
}

/// Reads [`RUN_AUTHOR`] and [`RUN_EFFORT`] by name, so callers can add
/// columns after them.
fn queued_row(row: &Row<'_>) -> rusqlite::Result<QueuedRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get("author")?,
        row.get("effort")?,
        row.get("pr_effort")?,
    ))
}

#[cfg(test)]
mod tests {
    use sanic_core::{
        pr::{BodyState, PrSnapshot, Review, ReviewState},
        run::{Confidence, DraftComment, InlineComment, Severity, Side, Verdict},
    };

    use super::*;

    fn snapshot() -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: PrKey {
                repo: RepoName::new("org", "repo"),
                number: 7,
            },
            title: "Add thing".into(),
            body: "Adds the thing.\n\nFixes #3.".into(),
            url: "https://github.com/org/repo/pull/7".into(),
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
            threads: vec![Thread {
                id: "t1".into(),
                path: Some("src/lib.rs".into()),
                line: Some(3),
                resolved: false,
                diff_hunk: None,
                place: Placement {
                    start_line: Some(2),
                    side: Some(Side::Left),
                    head: Some("h1".into()),
                    outdated: true,
                    original_start_line: Some(1),
                    original_line: Some(2),
                    original_commit: Some("h0".into()),
                },
                comments: vec![
                    Comment {
                        id: "c2".into(),
                        author: "alice".into(),
                        body: "because".into(),
                        created_at: "2026-01-02T00:00:00Z".into(),
                        url: Some("https://github.com/org/repo/pull/7#discussion_r2".into()),
                        by_bot: false,
                        reacted_at: None,
                        published_at: None,
                        reactions: vec![],
                        edited_at: None,
                        body_state: BodyState::Current,
                    },
                    Comment {
                        id: "c1".into(),
                        author: "bob".into(),
                        body: "why?".into(),
                        created_at: "2026-01-01T00:00:00Z".into(),
                        url: None,
                        by_bot: false,
                        reacted_at: None,
                        published_at: None,
                        reactions: vec![],
                        edited_at: None,
                        body_state: BodyState::Current,
                    },
                ],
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

    fn store() -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        store.check_all_heads();
        store
    }

    fn request(head: &str) -> ReviewRequest {
        ReviewRequest {
            key: snapshot().key,
            author: "alice".into(),
            profile: "default".into(),
            head_sha: head.into(),
            base_sha: "b1".into(),
            trigger: ReviewTrigger::Requested,
        }
    }

    fn status(store: &Store, id: i64) -> String {
        store.run(id).unwrap().unwrap().status
    }

    /// Records another PR, so several reviews can be queued at once: a
    /// second review of the same PR supersedes the first.
    fn other_pr(store: &mut Store, number: u32) -> PrKey {
        let mut snap = snapshot();
        snap.key.number = number;
        snap.url = format!("https://github.com/org/repo/pull/{number}");
        snap.threads.clear();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        store.check_all_heads();
        snap.key
    }

    /// Queues a review of `number`'s PR, recording it first.
    fn queue_for(store: &mut Store, number: u32) -> QueuedRun {
        let key = other_pr(store, number);
        let mut req = request("h1");
        req.key = key;
        store.queue_review(&req).unwrap().unwrap()
    }

    /// The queued reviews, in the order the worker will take them.
    fn queued_ids(store: &Store) -> Vec<i64> {
        store
            .run_queue()
            .unwrap()
            .into_iter()
            .filter(|e| !e.is_running())
            .map(|e| e.run_id)
            .collect()
    }

    fn result() -> ReviewResult {
        ReviewResult {
            summary: "Looks reasonable.".into(),
            summary_note: None,
            verdict: Verdict::Comment,
            comments: vec![DraftComment {
                comment: InlineComment {
                    path: "src/lib.rs".into(),
                    line: 4,
                    start_line: Some(2),
                    side: Side::Right,
                    body: "off by one?".into(),
                    severity: Severity::Major,
                    confidence: Confidence::Medium,
                    note: None,
                },
                unanchored: true,
            }],
            session_id: Some("sess".into()),
            transcript_path: "/data/runs/1/transcript.jsonl".into(),
            resumed_from: None,
        }
    }

    #[test]
    fn a_head_is_reviewed_once() {
        let mut store = store();
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        assert_eq!(store.queue_review(&request("h1")).unwrap(), None);
        assert!(store.claim_run(run.id).unwrap());
        assert_eq!(store.queue_review(&request("h1")).unwrap(), None);
        store.finish_review(run.id, &result()).unwrap();
        assert_eq!(store.queue_review(&request("h1")).unwrap(), None);
    }

    /// The poller writes on its own connection while the scheduler queues.
    #[test]
    fn queueing_waits_for_another_connections_write() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path).unwrap();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let other = rusqlite::Connection::open(&path).unwrap();
        other
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO poll_state VALUES ('k', 'v');")
            .unwrap();
        let commit = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            other.execute_batch("COMMIT").unwrap();
        });
        assert!(store.queue_review(&request("h1")).unwrap().is_some());
        commit.join().unwrap();
    }

    /// A transaction that reads first waits as it begins, and one that only reads
    /// doesn't.
    #[test]
    fn only_a_transaction_that_writes_waits_for_another_connections_write() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path).unwrap();
        let snap = snapshot();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let other = rusqlite::Connection::open(&path).unwrap();
        other
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO poll_state VALUES ('k', 'v');")
            .unwrap();
        // Well short of how long a write waits.
        store.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        assert!(store.pr_context(&snap.key, "me").unwrap().is_some());
        let settled = store.settled_context(&snap.key, "me", &[], 0).unwrap();
        assert!(settled.is_some());
        assert!(store.keep_open(&[]).is_err(), "it began at once");
        store.conn.busy_timeout(crate::BUSY_TIMEOUT).unwrap();
        let commit = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            other.execute_batch("COMMIT").unwrap();
        });
        // Reads which PRs are open, then writes.
        store.keep_open(&[]).unwrap();
        commit.join().unwrap();
        assert!(store.closed_as(&snap.key).unwrap().is_none());
    }

    /// A chat and `serve`, say, just after an upgrade.
    #[test]
    fn processes_that_migrate_a_database_at_once_all_get_it() {
        for _ in 0..5 {
            let dir = tempfile::TempDir::new().unwrap();
            let path = dir.path().join("state.db");
            // In WAL mode already, as one that `serve` has made is.
            let old = rusqlite::Connection::open(&path).unwrap();
            old.pragma_update(None, "journal_mode", "WAL").unwrap();
            std::thread::scope(|threads| {
                for _ in 0..4 {
                    threads.spawn(|| Store::open(&path).unwrap());
                }
            });
        }
    }

    /// `data_version` moves for another connection's commits, a
    /// read-only one's view included, and not for the connection's own.
    #[test]
    fn data_version_moves_only_for_other_connections_commits() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path).unwrap();
        let watcher = Store::open_read_only(&path).unwrap();
        let (own, seen) = (
            store.data_version().unwrap(),
            watcher.data_version().unwrap(),
        );
        assert_eq!(watcher.data_version().unwrap(), seen, "nothing committed");
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        assert_eq!(store.data_version().unwrap(), own, "its own commit");
        let after = watcher.data_version().unwrap();
        assert_ne!(after, seen, "another connection's commit");
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        assert_ne!(watcher.data_version().unwrap(), after);
        assert!(watcher.running_run_ids().unwrap().is_empty());
        store.claim_run(run.id).unwrap();
        assert_eq!(watcher.running_run_ids().unwrap(), [run.id]);
    }

    #[test]
    fn a_head_has_a_review_while_queued_running_or_done() {
        let mut store = store();
        assert!(!store.has_review(&request("h1")).unwrap());
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        assert!(store.has_review(&request("h1")).unwrap());
        assert!(!store.has_review(&request("h2")).unwrap());
        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "boom").unwrap();
        assert!(!store.has_review(&request("h1")).unwrap());
    }

    #[test]
    fn a_newer_head_supersedes_a_queued_run() {
        let mut store = store();
        let old = store.queue_review(&request("h1")).unwrap().unwrap();
        let new = store.queue_review(&request("h2")).unwrap().unwrap();
        assert_eq!(status(&store, old.id), "superseded");
        assert!(!store.claim_run(old.id).unwrap());
        assert!(store.claim_run(new.id).unwrap());

        // Returning to a superseded head queues it again under the same id.
        let again = store.queue_review(&request("h1")).unwrap().unwrap();
        assert_eq!(again.id, old.id);
        assert_eq!(status(&store, again.id), "queued");
        // A running run isn't superseded.
        assert_eq!(status(&store, new.id), "running");
    }

    #[test]
    fn failed_runs_are_retried() {
        let mut store = store();
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "boom").unwrap();
        assert_eq!(
            store.run(run.id).unwrap().unwrap().error.as_deref(),
            Some("boom")
        );
        let retry = store.queue_review(&request("h1")).unwrap().unwrap();
        assert_eq!(retry.id, run.id);
        assert_eq!(store.run(run.id).unwrap().unwrap().error, None);

        store.claim_run(run.id).unwrap();
        store.crash_run(run.id, "index out of bounds").unwrap();
        let record = store.run(run.id).unwrap().unwrap();
        assert_eq!(record.status, "crashed");
        assert_eq!(record.error.as_deref(), Some("index out of bounds"));
        let retry = store.queue_review(&request("h1")).unwrap().unwrap();
        assert_eq!(retry.id, run.id);
    }

    #[test]
    fn finished_reviews_store_summary_then_comments() {
        let mut store = store();
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.finish_review(run.id, &result()).unwrap();

        let record = store.run(run.id).unwrap().unwrap();
        assert_eq!(record.status, "succeeded");
        assert_eq!(record.suggested_verdict.as_deref(), Some("comment"));
        assert_eq!(record.session_id.as_deref(), Some("sess"));

        let drafts = store.drafts(run.id).unwrap();
        assert_eq!(drafts.len(), 2);
        assert_eq!(drafts[0].kind, "summary");
        assert_eq!(drafts[0].body, "Looks reasonable.");
        assert_eq!(drafts[1].kind, "comment");
        assert_eq!(drafts[1].start_line, Some(2));
        assert_eq!(drafts[1].side.as_deref(), Some("RIGHT"));
        assert!(drafts[1].unanchored);
        assert_eq!(
            store.run_counts(|_, _| false).unwrap(),
            RunCounts::default()
        );
        assert_eq!(store.owed_reviews("me", None).unwrap()[0].pending_drafts, 2);
    }

    #[test]
    fn a_rerun_is_a_full_review_of_the_polled_head() {
        let store = store();
        assert_eq!(
            store.review_request(&snapshot().key).unwrap(),
            Some(request("h1"))
        );
        let mut other = snapshot().key;
        other.number = 8;
        assert_eq!(store.review_request(&other).unwrap(), None);
    }

    #[test]
    fn a_prs_queued_review_can_be_found() {
        let mut store = store();
        assert_eq!(store.queued_review(&snapshot().key).unwrap(), None);
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        assert_eq!(
            store.queued_review(&snapshot().key).unwrap(),
            Some(run.clone())
        );
        store.claim_run(run.id).unwrap();
        assert_eq!(store.queued_review(&snapshot().key).unwrap(), None);
    }

    #[test]
    fn start_requests_are_taken_once() {
        let mut store = store();
        let key = snapshot().key;
        store.request_start(&key, None, &Shown::default()).unwrap();
        let shown = Shown {
            found: [(".claude/x.md".into(), String::new())].into(),
            failed: true,
            unchecked: false,
        };
        store
            .request_start(&key, Some(Effort::High), &shown)
            .unwrap();
        assert_eq!(
            store.take_start_requests().unwrap(),
            [
                (key.clone(), None, Shown::default()),
                (key, Some(Effort::High), shown)
            ]
        );
        assert!(store.take_start_requests().unwrap().is_empty());
    }

    #[test]
    fn a_runs_own_effort_is_kept_until_it_runs() {
        let mut store = store();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let run = store
            .queue_review_by_hand(&request("h1"), Some(Effort::Max))
            .unwrap()
            .unwrap();
        assert_eq!(run.effort, Some(Effort::Max));
        let queued = store.queued_review(&snapshot().key).unwrap().unwrap();
        assert_eq!(queued.effort, Some(Effort::Max));

        assert!(store.set_effort(run.id, Effort::Low).unwrap());
        let claimed = store.claim_next(|_, _| false).unwrap().unwrap();
        assert_eq!(claimed.effort, Some(Effort::Low));
        assert!(
            !store.set_effort(run.id, Effort::High).unwrap(),
            "only a queued run's effort changes"
        );

        let automatic = store.queue_review(&request("h2")).unwrap().unwrap();
        assert_eq!(automatic.effort, None);
        // The PR's effort, set after it was queued, is what it's claimed at.
        let base = &automatic.request.base_sha;
        store
            .record_check(&snapshot().key, base, "h2", Ok(&[]))
            .unwrap();
        assert!(
            store
                .set_pr_effort(&snapshot().key, Some(Effort::High))
                .unwrap()
        );
        let claimed = store.claim_next(|_, _| false).unwrap();
        assert_eq!(claimed.map(|run| run.effort), Some(Some(Effort::High)));
    }

    #[test]
    fn requeueing_a_failed_run_replaces_its_effort() {
        let mut store = store();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let req = request("h1");
        let run = store
            .queue_review_by_hand(&req, Some(Effort::Max))
            .unwrap()
            .unwrap();
        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "boom").unwrap();
        let again = store.queue_review(&req).unwrap().unwrap();
        assert_eq!(again.id, run.id);
        assert_eq!(again.effort, None);
        assert_eq!(
            store
                .queued_review(&snapshot().key)
                .unwrap()
                .unwrap()
                .effort,
            None
        );
    }

    #[test]
    fn an_unknown_stored_effort_follows_the_profile() {
        let mut store = store();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET effort = 'ludicrous' WHERE id = ?1",
                [run.id],
            )
            .unwrap();
        let queued = store.queued_review(&snapshot().key).unwrap().unwrap();
        assert_eq!(queued.effort, None);
    }

    #[test]
    fn sessions_are_found_by_run_or_by_prs_latest() {
        let mut store = store();
        let key = snapshot().key;
        assert_eq!(store.latest_session_run(&key).unwrap(), None);
        let first = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(first.id).unwrap();
        store.finish_review(first.id, &result()).unwrap();
        // A newer run with no session yet doesn't hide the older one.
        let second = store.queue_review(&request("h2")).unwrap().unwrap();
        let found = store.latest_session_run(&key).unwrap().unwrap();
        assert_eq!(found.run, first);
        assert_eq!(found.session_id, "sess");
        assert_eq!(found.status, "succeeded");
        assert_eq!(store.session_run(first.id).unwrap().unwrap().run, first);
        assert_eq!(store.session_run(second.id).unwrap(), None);
    }

    #[test]
    fn a_regeneration_runs_at_its_sources_effort() {
        let mut store = store();
        let source = store
            .queue_review_by_hand(&request("h1"), Some(Effort::High))
            .unwrap()
            .unwrap();
        store.claim_run(source.id).unwrap();
        store.finish_review(source.id, &result()).unwrap();
        let Regeneration::Queued(run) = store
            .queue_regeneration(source.id, "be terser", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        assert_eq!(run.effort, Some(Effort::High));
    }

    #[test]
    fn a_runs_effort_is_read_as_things_stand_when_it_starts() {
        let mut store = store();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let run = store
            .queue_review_by_hand(&request("h1"), None)
            .unwrap()
            .unwrap();
        assert_eq!(run.effort, None);
        store.claim_run(run.id).unwrap();
        assert!(
            store
                .set_pr_effort(&snapshot().key, Some(Effort::Max))
                .unwrap()
        );
        assert_eq!(store.run_effort(run.id).unwrap(), Some(Effort::Max));

        // A run's own effort this build doesn't know falls through to the PR's.
        store
            .conn
            .execute(
                "UPDATE runs SET effort = 'ludicrous' WHERE id = ?1",
                [run.id],
            )
            .unwrap();
        assert_eq!(store.run_effort(run.id).unwrap(), Some(Effort::Max));
        assert_eq!(store.run_effort(999).unwrap(), None);
        assert_eq!(store.runs_own_effort(run.id).unwrap(), None);
        assert_eq!(store.runs_own_effort(999).unwrap(), None);
    }

    #[test]
    fn a_regeneration_without_an_effort_of_its_own_runs_at_its_prs() {
        let mut store = store();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        store.finish_review(source.id, &result()).unwrap();
        assert!(
            store
                .set_pr_effort(&snapshot().key, Some(Effort::Xhigh))
                .unwrap()
        );
        let Regeneration::Queued(run) = store
            .queue_regeneration(source.id, "be terser", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        assert_eq!(run.effort, Some(Effort::Xhigh));
    }

    #[test]
    fn a_review_is_regenerated_as_a_new_run_of_the_same_head() {
        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        // No session until it has run.
        assert_eq!(
            store.queue_regeneration(source.id, "x", |_| false).unwrap(),
            Regeneration::Refused(Refusal::NoSession)
        );
        store.claim_run(source.id).unwrap();
        store.finish_review(source.id, &result()).unwrap();

        let Regeneration::Queued(run) = store
            .queue_regeneration(source.id, "be terser", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        assert_ne!(run.id, source.id);
        assert_eq!(run.request.head_sha, "h1");
        let revision = run.revision.clone().unwrap();
        assert_eq!(revision.source_run, source.id);
        assert_eq!(revision.revises, source.id);
        assert_eq!(revision.session_id, "sess");
        assert_eq!(revision.instruction, "be terser");
        // The baseline is the source's drafts as they stand.
        let kinds: Vec<&str> = revision.baseline.iter().map(|d| d.kind.as_str()).collect();
        assert_eq!(kinds, ["summary", "comment"]);
        assert_eq!(revision.baseline[1].text, "off by one?");
        assert_eq!(revision.baseline[1].status, "pending");
        let record = store.run(run.id).unwrap().unwrap();
        assert_eq!(record.source_run, Some(source.id));
        assert_eq!(record.instruction.as_deref(), Some("be terser"));
        // One at a time.
        assert_eq!(
            store
                .queue_regeneration(source.id, "again", |_| false)
                .unwrap(),
            Regeneration::Refused(Refusal::Underway { run: run.id })
        );
        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "x").unwrap();
        assert!(matches!(
            store
                .queue_regeneration(source.id, "again", |_| false)
                .unwrap(),
            Regeneration::Queued(_)
        ));

        // Under another profile, its session may quote what that one's
        // reviews may not, whole review or one draft.
        store.record_whole(&snapshot(), "me", "other", &[]).unwrap();
        let summary = store.drafts(source.id).unwrap()[0].id;
        for refused in [
            store.queue_regeneration(source.id, "x", |_| false),
            store.queue_draft_regeneration(source.id, summary, "x", |_| false),
        ] {
            let Regeneration::Refused(why) = refused.unwrap() else {
                panic!("queued");
            };
            assert_eq!(
                why,
                Refusal::ProfileMoved {
                    run_profile: "default".into(),
                    pr_profile: "other".into(),
                }
            );
            assert!(why.to_string().contains("needs a fresh review"), "{why}");
        }

        // The PR moved on: regenerate reviews the old head, so it's refused.
        let mut moved = snapshot();
        moved.head_sha = "h2".into();
        store.record_whole(&moved, "me", "default", &[]).unwrap();
        let refused = store.queue_regeneration(source.id, "x", |_| false).unwrap();
        assert_eq!(
            refused,
            Regeneration::Refused(Refusal::HeadMoved {
                run_head: "h1".into(),
                pr_head: "h2".into(),
            })
        );
        let Regeneration::Refused(why) = refused else {
            unreachable!()
        };
        assert!(
            why.to_string().contains("start a fresh review instead"),
            "{why}"
        );
        assert_eq!(
            store.queue_regeneration(999, "x", |_| false).unwrap(),
            Regeneration::Refused(Refusal::NoSuchRun)
        );
    }

    #[test]
    fn a_regeneration_is_revised_in_its_reviews_worktree() {
        let mut store = store();
        let review = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(review.id).unwrap();
        store.finish_review(review.id, &result()).unwrap();
        let Regeneration::Queued(first) =
            store.queue_regeneration(review.id, "x", |_| false).unwrap()
        else {
            panic!("refused");
        };
        store.claim_run(first.id).unwrap();
        let revised = ReviewResult {
            session_id: Some("sess-2".into()),
            ..result()
        };
        store.finish_review(first.id, &revised).unwrap();
        // A chat with it resumes where the review ran.
        let session = store.session_run(first.id).unwrap().unwrap();
        assert_eq!(session.run.revision.unwrap().source_run, review.id);

        let mut checked = None;
        let Regeneration::Queued(second) = store
            .queue_regeneration(first.id, "y", |id| {
                checked = Some(id);
                false
            })
            .unwrap()
        else {
            panic!("refused");
        };
        assert_eq!(checked, Some(review.id));
        let revision = second.revision.unwrap();
        assert_eq!(revision.source_run, review.id);
        assert_eq!(revision.session_id, "sess-2");
        assert_eq!(
            store.queue_regeneration(review.id, "z", |_| true).unwrap(),
            Regeneration::Refused(Refusal::WorktreeInUse)
        );
    }

    #[test]
    fn revising_a_regeneration_starts_from_its_drafts() {
        use crate::DraftStatus;

        let mut store = store();
        let review = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(review.id).unwrap();
        store.finish_review(review.id, &result()).unwrap();
        // Regenerates `source`, as the agent answering with `comments`, each
        // based on nothing, in session `session`.
        let mut regenerate = |source: i64, comments: Vec<DraftComment>, session: &str| {
            let Regeneration::Queued(run) =
                store.queue_regeneration(source, "x", |_| false).unwrap()
            else {
                panic!("refused");
            };
            store.claim_run(run.id).unwrap();
            let basis = Basis {
                summary: None,
                comments: vec![None; comments.len()],
                dismissed: vec![],
            };
            let revised = ReviewResult {
                session_id: Some(session.into()),
                comments,
                ..result()
            };
            store
                .finish_revision(run.id, &revised, run.revision.as_ref().unwrap(), &basis)
                .unwrap();
            run.id
        };
        let first = regenerate(review.id, vec![comment("A", 1)], "sess-1");
        let second = regenerate(first, vec![comment("B", 2), comment("C", 3)], "sess-2");
        let ids: Vec<i64> = store.drafts(second).unwrap().iter().map(|d| d.id).collect();
        let [summary, b, c] = ids[..] else {
            panic!("{ids:?}")
        };
        store.edit_draft(b, "B, as you put it").unwrap();
        store.set_draft_status(b, DraftStatus::Accepted).unwrap();
        store.set_draft_status(c, DraftStatus::Rejected).unwrap();

        let Regeneration::Queued(third) = store.queue_regeneration(second, "y", |_| false).unwrap()
        else {
            panic!("refused");
        };
        let revision = third.revision.clone().unwrap();
        assert_eq!(revision.source_run, review.id);
        assert_eq!(revision.revises, second);
        assert_eq!(revision.session_id, "sess-2");
        let baseline: Vec<(i64, &str, &str, bool)> = revision
            .baseline
            .iter()
            .map(|d| (d.id, d.text.as_str(), d.status.as_str(), d.edited))
            .collect();
        assert_eq!(
            baseline,
            [
                (summary, "Looks reasonable.", "pending", false),
                (b, "B, as you put it", "accepted", true),
                (c, "C", "rejected", false),
            ]
        );

        store.claim_run(third.id).unwrap();
        let revised = ReviewResult {
            comments: vec![comment("B, as you put it", 2), comment("C, reworded", 3)],
            ..result()
        };
        let basis = Basis {
            summary: Some(summary),
            comments: vec![Some(b), Some(c)],
            dismissed: vec![],
        };
        store
            .finish_revision(third.id, &revised, &revision, &basis)
            .unwrap();
        let got: Vec<(String, String, Option<i64>)> = store
            .drafts(third.id)
            .unwrap()
            .into_iter()
            .map(|d| (d.body, d.status, d.based_on))
            .collect();
        let row = |body: &str, status: &str, based_on: i64| {
            (body.to_owned(), status.to_owned(), Some(based_on))
        };
        assert_eq!(
            got,
            [
                row("Looks reasonable.", "pending", summary),
                row("B, as you put it", "accepted", b),
                row("C, reworded", "pending", c),
            ]
        );
    }

    /// An anchored comment on `src/lib.rs`.
    fn comment(body: &str, line: u32) -> DraftComment {
        DraftComment {
            comment: InlineComment {
                path: "src/lib.rs".into(),
                line,
                start_line: None,
                side: Side::Right,
                body: body.into(),
                severity: Severity::Minor,
                confidence: Confidence::High,
                note: None,
            },
            unanchored: false,
        }
    }

    #[test]
    fn a_revision_keeps_your_choices_on_drafts_it_leaves_alone() {
        use crate::DraftStatus;

        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        let original = ReviewResult {
            summary: "S".into(),
            comments: vec![
                comment("A", 1),
                comment("B", 2),
                comment("C", 3),
                comment("D", 4),
            ],
            ..result()
        };
        store.finish_review(source.id, &original).unwrap();
        let ids: Vec<i64> = store
            .drafts(source.id)
            .unwrap()
            .iter()
            .map(|d| d.id)
            .collect();
        let [summary, a, b, c, d] = ids[..] else {
            panic!("{ids:?}")
        };
        store.set_draft_status(a, DraftStatus::Accepted).unwrap();
        store.edit_draft(b, "B, as you put it").unwrap();
        store.set_draft_status(b, DraftStatus::Accepted).unwrap();
        store.set_draft_status(c, DraftStatus::Rejected).unwrap();

        let Regeneration::Queued(run) =
            store.queue_regeneration(source.id, "x", |_| false).unwrap()
        else {
            panic!("refused");
        };
        let revised = ReviewResult {
            summary: "S".into(),
            comments: vec![
                comment("A", 1),                // unchanged: still accepted
                comment("B, as you put it", 2), // your edit, unchanged
                comment("C", 3),                // rejected; shouldn't be back
                comment("D, reworded", 4),      // changed: pending, from d
                comment("A", 9),                // moved: pending, from a
                comment("E", 5),                // new
                comment("F", 6),                // names a draft it wasn't shown
                comment("A", 1),                // a repeat of a: pending
                comment("G", 7),                // names the summary: new
            ],
            ..result()
        };
        let basis = Basis {
            summary: Some(summary),
            comments: vec![
                Some(a),
                Some(b),
                Some(c),
                Some(d),
                Some(a),
                None,
                Some(9999),
                Some(a),
                Some(summary),
            ],
            dismissed: vec![],
        };
        store
            .finish_revision(run.id, &revised, run.revision.as_ref().unwrap(), &basis)
            .unwrap();

        let got: Vec<(String, bool, String, Option<i64>)> = store
            .drafts(run.id)
            .unwrap()
            .into_iter()
            .map(|d| (d.body, d.edited, d.status, d.based_on))
            .collect();
        let row = |body: &str, edited: bool, status: &str, based_on: Option<i64>| {
            (body.to_owned(), edited, status.to_owned(), based_on)
        };
        assert_eq!(
            got,
            [
                row("S", false, "pending", Some(summary)),
                row("A", false, "accepted", Some(a)),
                row("B, as you put it", true, "accepted", Some(b)),
                row("C", false, "rejected", Some(c)),
                row("D, reworded", false, "pending", Some(d)),
                row("A", false, "pending", Some(a)),
                row("E", false, "pending", None),
                row("F", false, "pending", None),
                row("A", false, "pending", Some(a)),
                row("G", false, "pending", None),
            ]
        );
        // The source run's drafts are as you left them.
        let before: Vec<String> = store
            .drafts(source.id)
            .unwrap()
            .into_iter()
            .map(|d| d.status)
            .collect();
        assert_eq!(
            before,
            ["pending", "accepted", "accepted", "rejected", "pending"]
        );
    }

    #[test]
    fn notes_are_stored_and_kept_with_the_text_they_explain() {
        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        let with_note = |body: &str, line: u32, note: Option<&str>| {
            let mut c = comment(body, line);
            c.comment.note = note.map(Into::into);
            c
        };
        let original = ReviewResult {
            summary: "S".into(),
            summary_note: Some("Checked the callers.".into()),
            comments: vec![
                with_note("A", 1, Some("Verified in the test.")),
                with_note("B", 2, Some("Couldn't build it.")),
                with_note("C", 3, Some("Old reason.")),
            ],
            ..result()
        };
        store.finish_review(source.id, &original).unwrap();
        let drafts = store.drafts(source.id).unwrap();
        let notes: Vec<Option<&str>> = drafts.iter().map(|d| d.note.as_deref()).collect();
        assert_eq!(
            notes,
            [
                Some("Checked the callers."),
                Some("Verified in the test."),
                Some("Couldn't build it."),
                Some("Old reason."),
            ]
        );
        let ids: Vec<i64> = drafts.iter().map(|d| d.id).collect();
        let Regeneration::Queued(run) =
            store.queue_regeneration(source.id, "x", |_| false).unwrap()
        else {
            panic!("refused");
        };
        // The agent is shown its notes.
        let shown: Vec<Option<&str>> = run
            .revision
            .as_ref()
            .unwrap()
            .baseline
            .iter()
            .map(|d| d.note.as_deref())
            .collect();
        assert_eq!(shown, notes);
        let revised = ReviewResult {
            summary: "S".into(),
            summary_note: None,
            comments: vec![
                with_note("A", 1, None), // kept whole, no note: keeps its note
                with_note("B, reworded", 2, Some("Built.")), // changed: its own note
                with_note("C", 3, Some("New reason.")), // kept whole, new note
            ],
            ..result()
        };
        let basis = Basis {
            summary: Some(ids[0]),
            comments: vec![Some(ids[1]), Some(ids[2]), Some(ids[3])],
            dismissed: vec![],
        };
        store
            .finish_revision(run.id, &revised, run.revision.as_ref().unwrap(), &basis)
            .unwrap();
        let notes: Vec<Option<String>> = store
            .drafts(run.id)
            .unwrap()
            .into_iter()
            .map(|d| d.note)
            .collect();
        assert_eq!(
            notes,
            [
                Some("Checked the callers.".to_owned()),
                Some("Verified in the test.".to_owned()),
                Some("Built.".to_owned()),
                Some("New reason.".to_owned()),
            ]
        );
    }

    #[test]
    fn a_revision_keeps_the_thread_choice_of_a_draft_it_keeps() {
        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        let original = ReviewResult {
            comments: vec![comment("A", 1), comment("B", 2)],
            ..result()
        };
        store.finish_review(source.id, &original).unwrap();
        let ids: Vec<i64> = store
            .drafts(source.id)
            .unwrap()
            .iter()
            .map(|d| d.id)
            .collect();
        // Both are thumbs-ups on the snapshot's thread.
        let react = crate::ThreadChoice::React {
            thread: "t1".into(),
            comment: "c1".into(),
        };
        for id in &ids[1..] {
            assert!(store.choose_thread(*id, &react).unwrap());
        }
        let Regeneration::Queued(run) =
            store.queue_regeneration(source.id, "x", |_| false).unwrap()
        else {
            panic!("refused");
        };
        let revised = ReviewResult {
            comments: vec![comment("A", 1), comment("B, reworded", 2)],
            ..result()
        };
        let basis = Basis {
            summary: None,
            comments: vec![Some(ids[1]), Some(ids[2])],
            dismissed: vec![],
        };
        store
            .finish_revision(run.id, &revised, run.revision.as_ref().unwrap(), &basis)
            .unwrap();
        let choices: Vec<_> = store
            .draft_rows(run.id)
            .unwrap()
            .into_iter()
            .map(|d| d.choice)
            .collect();
        // Kept whole, A keeps it; B changed, so it's pending with none.
        assert_eq!(choices, [None, Some(react), None]);
    }

    #[test]
    fn an_edit_made_while_a_revision_runs_is_kept() {
        use crate::DraftStatus;

        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        let original = ReviewResult {
            comments: vec![comment("A", 1)],
            ..result()
        };
        store.finish_review(source.id, &original).unwrap();
        let a = store.drafts(source.id).unwrap()[1].id;
        store.set_draft_status(a, DraftStatus::Accepted).unwrap();
        let Regeneration::Queued(run) =
            store.queue_regeneration(source.id, "x", |_| false).unwrap()
        else {
            panic!("refused");
        };
        // You edit it after the agent was shown "A".
        store.edit_draft(a, "A, as you put it").unwrap();
        let revised = ReviewResult {
            comments: vec![comment("A", 1)],
            ..result()
        };
        let basis = Basis {
            summary: None,
            comments: vec![Some(a)],
            dismissed: vec![],
        };
        store
            .finish_revision(run.id, &revised, run.revision.as_ref().unwrap(), &basis)
            .unwrap();
        let got = &store.drafts(run.id).unwrap()[1];
        assert_eq!(
            (
                got.body.as_str(),
                got.edited,
                got.status.as_str(),
                got.based_on
            ),
            ("A, as you put it", true, "accepted", Some(a))
        );
    }

    /// Regenerates draft `draft` of run `source` alone, as the agent
    /// answering `revised` does.
    fn revise_draft(store: &mut Store, source: i64, draft: i64, revised: &DraftRevision) -> i64 {
        let Regeneration::Queued(run) = store
            .queue_draft_regeneration(source, draft, "not true because X", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        store.claim_run(run.id).unwrap();
        let revision = run.revision.as_ref().unwrap();
        assert_eq!(revision.draft, Some(draft));
        store
            .finish_draft_revision(run.id, revision, revised, Some("sess-d"), "t")
            .unwrap();
        run.id
    }

    #[test]
    fn a_revised_draft_replaces_it_and_the_rest_are_copied_as_they_stand() {
        use crate::DraftStatus;
        type Row = (String, bool, String, Option<i64>, Option<String>);

        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        let original = ReviewResult {
            comments: vec![comment("A", 1), comment("B", 2)],
            ..result()
        };
        store.finish_review(source.id, &original).unwrap();
        let ids: Vec<i64> = store
            .drafts(source.id)
            .unwrap()
            .iter()
            .map(|d| d.id)
            .collect();
        let [summary, a, b] = ids[..] else {
            panic!("{ids:?}")
        };
        store.set_draft_status(a, DraftStatus::Accepted).unwrap();
        let Regeneration::Queued(run) = store
            .queue_draft_regeneration(source.id, b, "focus on the fix", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        // One at a time, as a whole review's.
        assert_eq!(
            store
                .queue_draft_regeneration(source.id, a, "x", |_| false)
                .unwrap(),
            Regeneration::Refused(Refusal::Underway { run: run.id })
        );
        // You edit another draft while it runs; the edit is kept.
        store.edit_draft(a, "A, as you put it").unwrap();
        store.claim_run(run.id).unwrap();
        let mut fixed = comment("B, with the fix", 2);
        fixed.comment.note = Some("Reworded around the fix.".into());
        store
            .finish_draft_revision(
                run.id,
                run.revision.as_ref().unwrap(),
                &DraftRevision::Comment(fixed),
                Some("sess-d"),
                "t",
            )
            .unwrap();

        let record = store.run(run.id).unwrap().unwrap();
        assert_eq!(record.status, "succeeded");
        assert_eq!(record.suggested_verdict.as_deref(), Some("comment"));
        assert_eq!(record.session_id.as_deref(), Some("sess-d"));
        let got: Vec<Row> = store
            .drafts(run.id)
            .unwrap()
            .into_iter()
            .map(|d| (d.body, d.edited, d.status, d.based_on, d.note))
            .collect();
        assert_eq!(
            got,
            [
                (
                    "Looks reasonable.".into(),
                    false,
                    "pending".into(),
                    Some(summary),
                    None
                ),
                (
                    "A, as you put it".into(),
                    true,
                    "accepted".into(),
                    Some(a),
                    None
                ),
                (
                    "B, with the fix".into(),
                    false,
                    "pending".into(),
                    Some(b),
                    Some("Reworded around the fix.".into())
                ),
            ]
        );
        // The source run's drafts are as they were.
        assert_eq!(store.drafts(source.id).unwrap()[2].body, "B");
    }

    #[test]
    fn a_dropped_draft_is_kept_rejected_with_why_until_restored() {
        use crate::DraftStatus;

        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        store.finish_review(source.id, &result()).unwrap();
        let target = store.drafts(source.id).unwrap()[1].id;
        store
            .set_draft_status(target, DraftStatus::Accepted)
            .unwrap();
        let run = revise_draft(
            &mut store,
            source.id,
            target,
            &DraftRevision::Dropped {
                reason: "The caller already checks it.".into(),
            },
        );
        let dropped = store.draft_rows(run).unwrap().swap_remove(1);
        assert_eq!(dropped.status, "rejected");
        assert_eq!(dropped.based_on, Some(target));
        assert_eq!(dropped.body(), "off by one?");
        assert_eq!(
            dropped.drop_reason.as_deref(),
            Some("The caller already checks it.")
        );
        // Restoring it forgets why.
        assert!(
            store
                .set_draft_status(dropped.id, DraftStatus::Pending)
                .unwrap()
        );
        let restored = store.draft_row(dropped.id).unwrap().unwrap();
        assert_eq!(restored.status, "pending");
        assert_eq!(restored.drop_reason, None);

        let runs = store.review_runs(&snapshot().key).unwrap();
        let listed = runs.iter().find(|r| r.id == run).unwrap();
        assert_eq!(
            (listed.draft_id, listed.draft_run),
            (Some(target), Some(source.id))
        );

        // Dropped again, then copied by revising another draft: its
        // reason comes along until you decide on it.
        store
            .set_draft_status(dropped.id, DraftStatus::Accepted)
            .unwrap();
        let again = revise_draft(
            &mut store,
            run,
            dropped.id,
            &DraftRevision::Dropped {
                reason: "Still checked.".into(),
            },
        );
        let summary = store.draft_rows(again).unwrap()[0].id;
        let later = revise_draft(
            &mut store,
            again,
            summary,
            &DraftRevision::Summary {
                body: "Reworded.".into(),
                note: None,
            },
        );
        let copied = store.draft_rows(later).unwrap().swap_remove(1);
        assert_eq!(copied.status, "rejected");
        assert_eq!(copied.drop_reason.as_deref(), Some("Still checked."));
    }

    #[test]
    fn a_draft_revised_word_for_word_keeps_your_decision() {
        use crate::DraftStatus;

        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        store.finish_review(source.id, &result()).unwrap();
        let summary = store.drafts(source.id).unwrap()[0].id;
        store
            .set_draft_status(summary, DraftStatus::Accepted)
            .unwrap();
        let run = revise_draft(
            &mut store,
            source.id,
            summary,
            &DraftRevision::Summary {
                body: "Looks reasonable.".into(),
                note: None,
            },
        );
        let kept = &store.drafts(run).unwrap()[0];
        assert_eq!(
            (kept.kind.as_str(), kept.status.as_str(), kept.based_on),
            ("summary", "accepted", Some(summary))
        );
    }

    #[test]
    fn a_draft_is_revised_only_if_its_the_runs_and_not_posted() {
        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        store.finish_review(source.id, &result()).unwrap();
        let comment = store.drafts(source.id).unwrap()[1].id;
        assert_eq!(
            store
                .queue_draft_regeneration(source.id, 9999, "x", |_| false)
                .unwrap(),
            Regeneration::Refused(Refusal::NoSuchDraft)
        );
        store.mark_posted(&[comment]).unwrap();
        assert_eq!(
            store
                .queue_draft_regeneration(source.id, comment, "x", |_| false)
                .unwrap(),
            Regeneration::Refused(Refusal::Posted)
        );
    }

    #[test]
    fn unfinished_regenerations_fail_on_restart() {
        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        store.finish_review(source.id, &result()).unwrap();
        let Regeneration::Queued(run) =
            store.queue_regeneration(source.id, "x", |_| false).unwrap()
        else {
            panic!("refused");
        };
        store.claim_run(run.id).unwrap();
        assert_eq!(store.recover_runs().unwrap(), 0);
        assert_eq!(status(&store, run.id), "failed");
    }

    #[test]
    fn queued_reviews_leave_out_started_runs_and_regenerations() {
        let mut store = store();
        let source = store.queue_review(&request("h1")).unwrap().unwrap();
        assert_eq!(
            store.queued_reviews().unwrap(),
            std::slice::from_ref(&source)
        );
        assert_eq!(store.queued_review_count(|_, _| true).unwrap(), 1);
        let profile = &source.request.profile;
        assert_eq!(store.queued_review_count(|p, _| p != profile).unwrap(), 0);
        assert_eq!(store.queued_review_count(|_, a| a == "alice").unwrap(), 1);
        store.claim_run(source.id).unwrap();
        store.finish_review(source.id, &result()).unwrap();
        let Regeneration::Queued(_) = store.queue_regeneration(source.id, "x", |_| false).unwrap()
        else {
            panic!("refused");
        };
        assert!(store.queued_reviews().unwrap().is_empty());
        assert_eq!(store.queued_review_count(|_, _| true).unwrap(), 0);
    }

    struct NoCheckouts;

    impl sanic_core::config::CheckoutResolver for NoCheckouts {
        fn resolve(
            &self,
            path: &std::path::Path,
            _: Option<&str>,
        ) -> Result<(sanic_core::config::Vcs, RepoName)> {
            color_eyre::eyre::bail!("unexpected checkout {}", path.display())
        }
    }

    #[test]
    fn queued_reviews_of_skipped_authors_are_superseded() {
        let mut store = store();
        let kept = store.queue_review(&request("h1")).unwrap().unwrap();
        let mut by = |number: u32, author: &str, profile: &str| {
            let mut snap = snapshot();
            snap.key.number = number;
            snap.author = author.into();
            snap.threads.clear();
            store.record_whole(&snap, "me", profile, &[]).unwrap();
            let mut req = request("h1");
            req.key = snap.key;
            store.queue_review(&req).unwrap().unwrap()
        };
        let dependabot = by(11, "dependabot", "default");
        let running = by(12, "dependabot", "default");
        let renovate = by(13, "renovate", "bots");
        let elsewhere = by(14, "renovate", "default");
        store.claim_run(running.id).unwrap();
        let config = sanic_core::config::Config::parse(
            r#"
            [review_requests]
            authors = ["*", "!dependabot"]
            [profile.default]
            repos = [{ github = "org" }]
            [profile.bots]
            authors = ["!renovate"]
            repos = [{ github = "bots" }]
            "#,
            std::path::Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();

        let rules = config.skip_rules();
        let unlisted = |profile: &str, author: &str| rules.unlisted(profile, author);
        let superseded = store.supersede_queued_reviews(unlisted).unwrap();
        assert_eq!(superseded, [dependabot.request.key, renovate.request.key]);
        assert_eq!(status(&store, dependabot.id), "superseded");
        assert_eq!(status(&store, renovate.id), "superseded");
        // Started runs finish as they are.
        assert_eq!(status(&store, running.id), "running");
        assert_eq!(queued_ids(&store), [kept.id, elsewhere.id]);
        assert!(store.supersede_queued_reviews(unlisted).unwrap().is_empty());
    }

    fn head_review(id: &str, author: &str, state: ReviewState, body: &str) -> Review {
        Review {
            id: id.into(),
            author: author.into(),
            state,
            body: body.into(),
            submitted_at: "2026-01-03T00:00:00Z".into(),
            commit: Some("h1".into()),
            by_bot: false,
        }
    }

    #[test]
    fn stale_queued_reviews_are_superseded() {
        let mut store = Store::open_in_memory().unwrap();
        let mut queue = |number: u32, edit: &dyn Fn(&mut PrSnapshot)| {
            let mut snap = snapshot();
            snap.key.number = number;
            snap.threads.clear();
            edit(&mut snap);
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            let mut req = request("h1");
            req.key = snap.key;
            store.queue_review(&req).unwrap().unwrap()
        };
        let kept = queue(1, &|_| {});
        let closed = queue(2, &|_| {});
        let out_of_window = queue(3, &|_| {});
        let withdrawn = queue(4, &|_| {});
        let mine = queue(5, &|s| s.author = "Me".into());
        let approved = queue(6, &|s| {
            s.reviews = vec![head_review("r6", "bob", ReviewState::Approved, "")];
        });
        let commented = queue(7, &|s| {
            s.reviews = vec![head_review(
                "r7",
                "bob",
                ReviewState::Commented,
                "nit: naming",
            )];
        });
        let not_reviews = queue(8, &|s| {
            let mut bot = head_review("r8a", "renovate", ReviewState::Approved, "");
            bot.by_bot = true;
            let mut older = head_review("r8b", "bob", ReviewState::Approved, "");
            older.commit = Some("h0".into());
            s.reviews = vec![
                bot,
                older,
                head_review("r8c", "alice", ReviewState::Commented, "done"),
                head_review("r8d", "carol", ReviewState::Commented, " \n"),
            ];
        });
        let running = queue(9, &|_| {});
        store.claim_run(running.id).unwrap();

        store
            .remember_closed(&closed.request.key, "2026-09-01T00:00:00Z")
            .unwrap();
        store
            .mark_closed(&closed.request.key, sanic_core::pr::ClosedAs::Closed, "me")
            .unwrap();
        // Not open either, but never remembered in `closed_prs`.
        store
            .mark_closed(
                &out_of_window.request.key,
                sanic_core::pr::ClosedAs::Closed,
                "me",
            )
            .unwrap();
        let mut snap = snapshot();
        snap.key = withdrawn.request.key.clone();
        snap.threads.clear();
        snap.review_requested = false;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let mut gone = snap.clone();
        gone.key = running.request.key.clone();
        store.record_whole(&gone, "me", "default", &[]).unwrap();

        assert_eq!(store.stale_review_count("me").unwrap(), 5);
        assert_eq!(
            store
                .supersede_stale_reviews("me", Some(&closed.request.key))
                .unwrap(),
            [(closed.request.key.clone(), Stale::Closed)]
        );
        assert_eq!(
            store.supersede_stale_reviews("me", None).unwrap(),
            [
                (withdrawn.request.key.clone(), Stale::NotReviewer),
                (mine.request.key.clone(), Stale::Mine),
                (approved.request.key.clone(), Stale::Reviewed),
                (commented.request.key.clone(), Stale::Reviewed),
            ]
        );
        for run in [&closed, &withdrawn, &mine, &approved, &commented] {
            assert_eq!(status(&store, run.id), "superseded");
        }
        // Started runs finish as they are.
        assert_eq!(status(&store, running.id), "running");
        assert_eq!(
            queued_ids(&store),
            [kept.id, out_of_window.id, not_reviews.id]
        );
        assert_eq!(store.stale_review_count("me").unwrap(), 0);
        assert_eq!(
            store.stale_reason(&approved.request.key, "me").unwrap(),
            Some(Stale::Reviewed)
        );
        assert_eq!(store.stale_reason(&kept.request.key, "me").unwrap(), None);
    }

    /// A request a teammate's review cleared wasn't withdrawn: the queued
    /// review stays until someone's verdict, on whatever head, or until
    /// it's withdrawn after all.
    #[test]
    fn a_review_outlives_its_request_only_while_a_teammate_cleared_it() {
        use sanic_core::pr::{Review, ReviewState};

        let mut store = Store::open_in_memory().unwrap();
        let mut cleared = snapshot();
        cleared.threads.clear();
        cleared.review_requested = false;
        cleared.asked_at = Some("2026-01-01T00:00:00Z".into());
        let of = |state: ReviewState, commit: &str| Review {
            id: "r1".into(),
            author: "bob".into(),
            state,
            body: String::new(),
            submitted_at: "2026-01-01T01:00:00Z".into(),
            commit: Some(commit.into()),
            by_bot: false,
        };
        cleared.reviews = vec![of(ReviewState::Commented, "h1")];
        store.record_whole(&cleared, "me", "default", &[]).unwrap();
        let mut req = request("h1");
        req.key = cleared.key.clone();
        let run = store.queue_review(&req).unwrap().unwrap();
        assert_eq!(store.supersede_stale_reviews("me", None).unwrap(), []);
        assert_eq!(queued_ids(&store), [run.id]);

        let mut why = |snap: &PrSnapshot| {
            store.record_whole(snap, "me", "default", &[]).unwrap();
            store.stale_reason(&snap.key, "me").unwrap()
        };
        let mut withdrawn = cleared.clone();
        withdrawn.asked_at = None;
        assert_eq!(why(&withdrawn), Some(Stale::NotReviewer));
        // Nobody reviewed, so nobody cleared it.
        let mut fresh = cleared.clone();
        fresh.key.number += 1;
        fresh.reviews.clear();
        assert_eq!(why(&fresh), Some(Stale::NotReviewer));
        for state in [ReviewState::Approved, ReviewState::ChangesRequested] {
            let mut decided = cleared.clone();
            decided.reviews = vec![of(state, "h1")];
            assert_eq!(why(&decided), Some(Stale::Reviewed));
            decided.reviews = vec![of(state, "h0")];
            let stale = why(&decided).unwrap();
            assert_eq!(stale, Stale::Decided);
            assert!(!stale.to_string().contains("withdrawn"));
        }
        assert_eq!(why(&cleared), None);
    }

    #[test]
    fn reviews_started_by_hand_are_never_dropped_as_stale() {
        let mut store = Store::open_in_memory().unwrap();
        let mut queue_mine = |number: u32| {
            let mut snap = snapshot();
            snap.key.number = number;
            snap.author = "me".into();
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            let mut req = request("h1");
            req.key = snap.key;
            req
        };
        let (fresh, held) = (queue_mine(1), queue_mine(2));
        let fresh = store.queue_review_by_hand(&fresh, None).unwrap().unwrap();
        let held = store.queue_review(&held).unwrap().unwrap();
        assert!(store.mark_by_hand(held.id).unwrap());

        assert_eq!(store.stale_review_count("me").unwrap(), 0);
        assert!(
            store
                .supersede_stale_reviews("me", None)
                .unwrap()
                .is_empty()
        );
        assert_eq!(queued_ids(&store), [fresh.id, held.id]);
        // Only a queued run can be marked.
        store.claim_run(fresh.id).unwrap();
        assert!(!store.mark_by_hand(fresh.id).unwrap());
    }

    #[test]
    fn start_after_check_is_set_only_on_a_queued_run() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        assert!(!store.starts_after_check(run.id).unwrap());
        assert!(store.mark_start_after_check(run.id).unwrap());
        assert!(store.starts_after_check(run.id).unwrap());
        assert_eq!(
            store
                .owed_review(&run.request.key, "me")
                .unwrap()
                .and_then(|pr| pr.latest_run)
                .map(|run| run.start_after_check),
            Some(true)
        );

        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "boom").unwrap();
        assert!(!store.mark_start_after_check(run.id).unwrap());
        // Queued again, the row starts without the flag.
        let again = store.queue_review(&request("h1")).unwrap().unwrap();
        assert_eq!(again.id, run.id);
        assert!(!store.starts_after_check(run.id).unwrap());
        assert!(!store.starts_after_check(9999).unwrap());
    }

    #[test]
    fn list_only_hand_start_survives_an_automatic_requeue_of_the_same_head() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let req = request("h1");
        assert!(!store.started_by_hand(&req.key).unwrap());
        let run = store.queue_review_by_hand(&req, None).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "boom").unwrap();
        assert!(store.started_by_hand(&req.key).unwrap());

        // The same head queued automatically reuses the failed run's row,
        // which is no longer by hand, but the PR still was started by hand.
        let again = store.queue_review(&req).unwrap().unwrap();
        assert_eq!(again.id, run.id);
        assert!(store.started_by_hand(&req.key).unwrap());
        assert!(
            store
                .supersede_automatic_reviews(|_| true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(queued_ids(&store), [again.id]);
    }

    #[test]
    fn a_run_stopped_by_shutdown_is_queued_again() {
        let mut store = store();
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        assert!(store.running_reviews().unwrap().is_empty());
        store.claim_run(run.id).unwrap();
        assert_eq!(store.running_reviews().unwrap(), [snapshot().key]);
        store.requeue_run(run.id).unwrap();
        assert_eq!(status(&store, run.id), "queued");
        assert_eq!(store.recover_runs().unwrap(), 1);
        assert_eq!(queued_ids(&store), [run.id]);
    }

    #[test]
    fn interrupted_runs_are_requeued() {
        let mut store = store();
        let running = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(running.id).unwrap();
        assert_eq!(store.recover_runs().unwrap(), 1);
        assert_eq!(queued_ids(&store), [running.id]);
        assert_eq!(store.run_counts(|_, _| false).unwrap().queued, 1);
    }

    #[test]
    fn an_interrupted_run_on_an_older_head_is_superseded() {
        let mut store = store();
        let running = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(running.id).unwrap();
        let mut push = request("h2");
        push.trigger = ReviewTrigger::Push {
            from_sha: "h1".into(),
        };
        let queued = store.queue_review(&push).unwrap().unwrap();
        assert_eq!(store.recover_runs().unwrap(), 1);
        assert_eq!(queued_ids(&store), [queued.id]);
        assert_eq!(status(&store, running.id), "superseded");
        assert_eq!(store.run_counts(|_, _| false).unwrap().queued, 1);
    }

    #[test]
    fn the_queued_count_leaves_out_runs_that_wait_for_you() {
        let mut store = store();
        let counts = |store: &Store, manual: bool| store.run_counts(|_, _| manual).unwrap();
        let of = |queued, held, running| RunCounts {
            queued,
            held,
            running,
        };
        // Checked, with nothing found: only manual reviews hold it.
        let plain = queue_for(&mut store, 11);
        assert_eq!(counts(&store, false), of(1, 0, 0));
        assert_eq!(counts(&store, true), of(0, 1, 0));
        // Started by hand, nothing holds it.
        assert!(store.start_past(&plain, &Shown::default()).unwrap());
        assert_eq!(counts(&store, true), of(1, 0, 0));
        // Unless its head isn't checked yet: it waits for the check, then
        // goes as an automatic one does.
        let mut unchecked = request("h8");
        unchecked.key = other_pr(&mut store, 15);
        let unchecked = store.queue_review(&unchecked).unwrap().unwrap();
        assert!(store.mark_by_hand(unchecked.id).unwrap());
        assert_eq!(counts(&store, false), of(2, 0, 0));
        assert_eq!(counts(&store, true), of(1, 1, 0));
        assert!(matches!(
            store.cancel_run(unchecked.id).unwrap(),
            Cancelled::Queued { .. }
        ));
        assert_eq!(counts(&store, false), of(1, 0, 0));
        // One `serve` didn't start for its pending check stays held once the
        // check passes, until it's started again.
        let mut later = request("h7");
        later.key = other_pr(&mut store, 16);
        let later = store.queue_review(&later).unwrap().unwrap();
        assert!(store.mark_by_hand(later.id).unwrap());
        store
            .record_check(&later.request.key, "b1", "h7", Ok(&[]))
            .unwrap();
        assert_eq!(counts(&store, true), of(1, 1, 0));
        assert!(store.start_past(&later, &Shown::default()).unwrap());
        assert_eq!(counts(&store, true), of(2, 0, 0));
        assert!(matches!(
            store.cancel_run(later.id).unwrap(),
            Cancelled::Queued { .. }
        ));
        assert_eq!(counts(&store, false), of(1, 0, 0));

        // A head not checked yet starts once the check passes.
        let mut req = request("h9");
        req.key = other_pr(&mut store, 12);
        store.queue_review(&req).unwrap().unwrap();
        assert_eq!(counts(&store, false), of(2, 0, 0));
        // A check that failed holds it, manual reviews or not.
        store
            .record_check(&req.key, "b1", "h9", Err("no diff"))
            .unwrap();
        assert_eq!(counts(&store, false), of(1, 1, 0));

        // Changes that reach `.claude` hold it, even left by Review all,
        // which marks it started by hand, to start after a clean check.
        let found = queue_for(&mut store, 13);
        assert!(store.mark_by_hand(found.id).unwrap());
        assert!(store.mark_start_after_check(found.id).unwrap());
        let reach = [sanic_core::hold::Finding::Path(
            ".claude/agents/a.md".into(),
        )];
        store
            .record_check(&found.request.key, "b1", "h1", Ok(&reach))
            .unwrap();
        assert_eq!(counts(&store, false), of(1, 2, 0));
        // Left to start after a clean check, manual reviews don't hold it.
        let after = queue_for(&mut store, 14);
        assert!(store.mark_by_hand(after.id).unwrap());
        assert!(store.mark_start_after_check(after.id).unwrap());
        assert_eq!(counts(&store, true), of(2, 2, 0));

        assert!(store.claim_run(plain.id).unwrap());
        assert_eq!(counts(&store, true), of(1, 2, 1));
    }

    /// A run started by hand that an earlier `serve` left goes back
    /// through the holds when the next starts, so manual reviews hold it
    /// until it's started again.
    #[test]
    fn a_run_started_by_hand_before_a_restart_counts_as_held_again() {
        let mut store = store();
        let counts = |store: &Store| store.run_counts(|_, _| true).unwrap();
        let queued = queue_for(&mut store, 11);
        let running = queue_for(&mut store, 12);
        for run in [&queued, &running] {
            assert!(store.mark_by_hand(run.id).unwrap());
            assert!(store.start_past(run, &Shown::default()).unwrap());
        }
        assert!(store.claim_run(running.id).unwrap());
        assert_eq!((counts(&store).queued, counts(&store).held), (1, 0));

        store.recover_runs().unwrap();
        let after = counts(&store);
        assert_eq!((after.queued, after.held, after.running), (0, 2, 0));
        // Still marked, so a stale sweep leaves it alone.
        assert!(store.run_by_hand(queued.id).unwrap());

        // Started again, it's on its way.
        assert!(store.start_past(&queued, &Shown::default()).unwrap());
        let started = counts(&store);
        assert_eq!((started.queued, started.held), (1, 1));
    }

    #[test]
    fn your_pending_review_is_kept_as_last_polled_and_counted_per_run() {
        use sanic_core::pr::{InProgressComment, InProgressReview};

        let mut store = store();
        let key = snapshot().key;
        assert_eq!(
            store.pr_context(&key, "me").unwrap().unwrap().in_progress,
            None
        );
        let yours = InProgressReview {
            id: "PRR_1".into(),
            comments: vec![InProgressComment {
                id: "PRRC_1".into(),
                path: "src/lib.rs".into(),
                line: Some(3),
                start_line: None,
                outdated: false,
                body: "Can this be null?".into(),
            }],
        };
        let with = PrSnapshot {
            in_progress: Some(yours.clone()),
            ..snapshot()
        };
        store.record_whole(&with, "me", "default", &[]).unwrap();
        assert_eq!(
            store.pr_context(&key, "me").unwrap().unwrap().in_progress,
            Some(yours)
        );

        // A review is shown it; a regeneration's session saw what it did.
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.record_in_progress_shown(run.id, 1).unwrap();
        store.finish_review(run.id, &result()).unwrap();
        let Regeneration::Queued(regeneration) =
            store.queue_regeneration(run.id, "x", |_| false).unwrap()
        else {
            panic!("refused");
        };
        let counts: Vec<(i64, Option<u32>)> = store
            .review_runs(&key)
            .unwrap()
            .into_iter()
            .map(|r| (r.id, r.in_progress_comments))
            .collect();
        assert_eq!(counts, [(regeneration.id, Some(1)), (run.id, Some(1))]);

        // Submitted or discarded on GitHub, it's gone at the next poll.
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        assert_eq!(store.in_progress_review(&key).unwrap(), None);
    }

    #[test]
    fn a_review_a_submit_here_left_pending_isnt_yours() {
        use sanic_core::pr::InProgressReview;

        use crate::{OnGithub, PendingReview};

        let mut store = store();
        let key = snapshot().key;
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        let polled = |id: &str| PrSnapshot {
            in_progress: Some(InProgressReview {
                id: id.into(),
                comments: vec![],
            }),
            ..snapshot()
        };
        store
            .record_pending_review(
                &key,
                &PendingReview {
                    run: run.id,
                    drafts: vec![],
                    on_github: OnGithub::Pending {
                        node_id: "PRR_ours".into(),
                        html_url: "https://github.com/org/repo/pull/7".into(),
                    },
                },
            )
            .unwrap();
        store
            .record_whole(&polled("PRR_ours"), "me", "default", &[])
            .unwrap();
        assert_eq!(store.in_progress_review(&key).unwrap(), None);
        assert_eq!(
            store.pr_context(&key, "me").unwrap().unwrap().in_progress,
            None
        );
        // Settled, its copy from the last poll goes with it.
        store.clear_pending_review(&key).unwrap();
        assert_eq!(store.in_progress_review(&key).unwrap(), None);

        // Yours is yours.
        store
            .record_whole(&polled("PRR_yours"), "me", "default", &[])
            .unwrap();
        assert!(store.in_progress_review(&key).unwrap().is_some());
    }

    #[test]
    fn a_resumed_review_lives_where_the_session_it_resumed_does() {
        let mut store = store();
        let first = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(first.id).unwrap();
        store.finish_review(first.id, &result()).unwrap();
        // Two pushes, each resuming the run before.
        let mut previous = first.id;
        let mut last = first.clone();
        for head in ["h2", "h3"] {
            let run = store.queue_review(&request(head)).unwrap().unwrap();
            store.claim_run(run.id).unwrap();
            let resumed = ReviewResult {
                resumed_from: Some(previous),
                ..result()
            };
            store.finish_review(run.id, &resumed).unwrap();
            previous = run.id;
            last = run;
        }
        let session = store.session_run(last.id).unwrap().unwrap();
        assert_eq!(session.run.worktree_run(), first.id);
        // Its whole chain of sessions, whose run dirs its agent may read.
        assert_eq!(session.run.lineage, [last.id - 1, first.id]);
        // Its regenerations check out there too.
        let mut moved = snapshot();
        moved.head_sha = "h3".into();
        store.record_whole(&moved, "me", "default", &[]).unwrap();
        let mut asked = None;
        let Regeneration::Queued(regen) = store
            .queue_regeneration(last.id, "Terser.", |id| {
                asked = Some(id);
                false
            })
            .unwrap()
        else {
            panic!("refused");
        };
        assert_eq!(asked, Some(first.id));
        assert_eq!(regen.worktree_run(), first.id);
        assert_eq!(regen.lineage, [last.id, last.id - 1, first.id]);
    }

    /// A review of `h1` with a summary and two comments, the first
    /// accepted and the second edited, and a push review of `h2` that
    /// resumed it, claimed; and the first run's drafts.
    fn reviewed_then_pushed(store: &mut Store) -> (i64, i64, Vec<Draft>) {
        let first = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(first.id).unwrap();
        let mut two = result();
        let mut other = two.comments[0].clone();
        other.comment.body = "and here?".into();
        two.comments.push(other);
        store.finish_review(first.id, &two).unwrap();
        let drafts = store.drafts(first.id).unwrap();
        store
            .set_draft_status(drafts[1].id, crate::DraftStatus::Accepted)
            .unwrap();
        store.edit_draft(drafts[2].id, "and here, too?").unwrap();
        let run = store.queue_review(&request("h2")).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        (first.id, run.id, store.drafts(first.id).unwrap())
    }

    fn carried(drafts: &[Draft]) -> Vec<Carried> {
        drafts
            .iter()
            .map(|d| Carried {
                draft: d.id,
                start_line: d.start_line,
                line: d.line,
                unanchored: d.unanchored,
            })
            .collect()
    }

    fn dismissal(id: i64, reason: &str) -> Dismissal {
        Dismissal {
            id,
            reason: reason.into(),
        }
    }

    #[test]
    fn a_dismissed_draft_is_set_aside_if_pending_and_flagged_if_yours() {
        let mut store = store();
        let (first, run, drafts) = reviewed_then_pushed(&mut store);
        let nothing = ReviewResult {
            summary: "Only a rebase.".into(),
            verdict: Verdict::None,
            comments: vec![],
            resumed_from: Some(first),
            ..result()
        };
        let dismissed: Vec<Dismissal> = drafts
            .iter()
            .map(|d| dismissal(d.id, "Resolved in the thread."))
            .collect();
        store
            .finish_no_update(run, &nothing, &carried(&drafts), &dismissed)
            .unwrap();
        let now = store.draft_rows(run).unwrap();
        let states: Vec<(&str, Option<&str>)> = now
            .iter()
            .map(|d| (d.status.as_str(), d.obsolete.as_deref()))
            .collect();
        let why = Some("Resolved in the thread.");
        // The pending summary set aside; your accepted and edited ones kept,
        // flagged.
        assert_eq!(
            states,
            [("dismissed", why), ("accepted", why), ("pending", why)]
        );
        // You can clear the flag on yours, and restore a dismissed one.
        assert!(store.clear_obsolete(now[1].id).unwrap());
        assert!(!store.clear_obsolete(now[0].id).unwrap());
        assert!(
            store
                .set_draft_status(now[0].id, crate::DraftStatus::Pending)
                .unwrap()
        );
        let now = store.draft_rows(run).unwrap();
        assert_eq!(
            (now[0].status.as_str(), now[0].obsolete.as_deref()),
            ("pending", None)
        );
        assert_eq!(now[1].obsolete, None);
    }

    #[test]
    fn a_dismissed_draft_stays_dismissed_on_later_runs() {
        let mut store = store();
        let (first, run, drafts) = reviewed_then_pushed(&mut store);
        let nothing = ReviewResult {
            summary: "Only a rebase.".into(),
            verdict: Verdict::None,
            comments: vec![],
            resumed_from: Some(first),
            ..result()
        };
        store
            .finish_no_update(
                run,
                &nothing,
                &carried(&drafts),
                &[dismissal(drafts[0].id, "Stale.")],
            )
            .unwrap();
        let later = store.queue_review(&request("h3")).unwrap().unwrap();
        store.claim_run(later.id).unwrap();
        let second = store.drafts(run).unwrap();
        let again = ReviewResult {
            resumed_from: Some(run),
            ..nothing.clone()
        };
        store
            .finish_no_update(later.id, &again, &carried(&second), &[])
            .unwrap();
        let now = store.draft_rows(later.id).unwrap();
        assert_eq!(
            (now[0].status.as_str(), now[0].obsolete.as_deref()),
            ("dismissed", Some("Stale."))
        );
        assert_eq!(now[0].based_on, Some(second[0].id));
    }

    #[test]
    fn a_regeneration_keeps_the_flag_and_a_push_review_reissuing_it_clears_it() {
        let mut store = store();
        let (first, run, drafts) = reviewed_then_pushed(&mut store);
        let nothing = ReviewResult {
            summary: "Only a rebase.".into(),
            verdict: Verdict::None,
            comments: vec![],
            resumed_from: Some(first),
            ..result()
        };
        store
            .finish_no_update(
                run,
                &nothing,
                &carried(&drafts),
                &[dismissal(drafts[1].id, "Renamed.")],
            )
            .unwrap();
        let flagged = store.drafts(run).unwrap();
        // The accepted comment, as the agent answers it word for word.
        let reissue = ReviewResult {
            comments: vec![result().comments[0].clone()],
            ..result()
        };
        let basis = Basis {
            summary: None,
            comments: vec![Some(flagged[1].id)],
            dismissed: vec![],
        };
        // The PR is at the head the run reviewed, as regenerating needs.
        let mut moved = snapshot();
        moved.head_sha = "h2".into();
        store.record_whole(&moved, "me", "default", &[]).unwrap();
        let Regeneration::Queued(regen) =
            store.queue_regeneration(run, "Terser.", |_| false).unwrap()
        else {
            panic!("refused");
        };
        store.claim_run(regen.id).unwrap();
        store
            .finish_revision(regen.id, &reissue, regen.revision.as_ref().unwrap(), &basis)
            .unwrap();
        let kept = &store.draft_rows(regen.id).unwrap()[1];
        assert_eq!(
            (kept.status.as_str(), kept.obsolete.as_deref()),
            ("accepted", Some("Renamed."))
        );
        // A push review drafting it again stands behind it.
        let later = store.queue_review(&request("h3")).unwrap().unwrap();
        store.claim_run(later.id).unwrap();
        let resume = Resume {
            run,
            session_id: "sess".into(),
            head_sha: "h2".into(),
            base_sha: "b1".into(),
            drafts: store.resumable(run).unwrap().0,
        };
        store
            .finish_resumed(later.id, &reissue, &resume, &basis, &carried(&flagged))
            .unwrap();
        let kept = &store.draft_rows(later.id).unwrap()[1];
        assert_eq!(
            (kept.status.as_str(), kept.obsolete.as_deref()),
            ("accepted", None)
        );
    }

    #[test]
    fn a_push_review_with_drafts_drops_an_earlier_dismissed_one() {
        let mut store = store();
        let (first, run, drafts) = reviewed_then_pushed(&mut store);
        let nothing = ReviewResult {
            summary: "Only a rebase.".into(),
            verdict: Verdict::None,
            comments: vec![],
            resumed_from: Some(first),
            ..result()
        };
        store
            .finish_no_update(
                run,
                &nothing,
                &carried(&drafts),
                &[dismissal(drafts[0].id, "Stale.")],
            )
            .unwrap();
        let second = store.drafts(run).unwrap();
        assert_eq!(second[0].status, "dismissed");
        let later = store.queue_review(&request("h3")).unwrap().unwrap();
        store.claim_run(later.id).unwrap();
        let resume = Resume {
            run,
            session_id: "sess".into(),
            head_sha: "h2".into(),
            base_sha: "b1".into(),
            drafts: store.resumable(run).unwrap().0,
        };
        let review = ReviewResult {
            summary: "New.".into(),
            comments: vec![],
            resumed_from: Some(run),
            ..result()
        };
        // Dismissed again, it isn't brought along: it's gone, as a rejected
        // one is.
        let basis = Basis {
            summary: None,
            comments: vec![],
            dismissed: vec![dismissal(second[0].id, "Still stale.")],
        };
        store
            .finish_resumed(later.id, &review, &resume, &basis, &carried(&second))
            .unwrap();
        let bodies: Vec<String> = store
            .draft_rows(later.id)
            .unwrap()
            .iter()
            .map(|d| d.body().to_owned())
            .collect();
        assert_eq!(bodies, ["New."]);
    }

    #[test]
    fn a_resumed_review_brings_along_the_comments_it_dismisses() {
        let mut store = store();
        let (first, run, drafts) = reviewed_then_pushed(&mut store);
        let resume = Resume {
            run: first,
            session_id: "sess".into(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            drafts: store.resumable(first).unwrap().0,
        };
        // Its own summary, and the edited comment kept as its own.
        let review = ReviewResult {
            summary: "A new summary.".into(),
            comments: vec![DraftComment {
                comment: InlineComment {
                    body: "and here, too?".into(),
                    ..result().comments[0].comment.clone()
                },
                unanchored: true,
            }],
            resumed_from: Some(first),
            ..result()
        };
        let basis = Basis {
            summary: None,
            comments: vec![Some(drafts[2].id)],
            dismissed: vec![
                // Replaced by its new summary instead.
                dismissal(drafts[0].id, "Old."),
                dismissal(drafts[1].id, "Fixed."),
                // It keeps this one, so it isn't dismissed.
                dismissal(drafts[2].id, "Contradicts itself."),
            ],
        };
        store
            .finish_resumed(run, &review, &resume, &basis, &carried(&drafts))
            .unwrap();
        let now = store.draft_rows(run).unwrap();
        let states: Vec<(&str, &str, Option<&str>)> = now
            .iter()
            .map(|d| (d.body(), d.status.as_str(), d.obsolete.as_deref()))
            .collect();
        assert_eq!(
            states,
            [
                ("A new summary.", "pending", None),
                ("and here, too?", "pending", None),
                ("off by one?", "accepted", Some("Fixed.")),
            ]
        );
    }

    #[test]
    fn a_resumed_review_copies_a_dismissed_comment_once_and_not_a_rejected_one() {
        let mut store = store();
        let (first, run, drafts) = reviewed_then_pushed(&mut store);
        store
            .set_draft_status(drafts[2].id, crate::DraftStatus::Rejected)
            .unwrap();
        let resume = Resume {
            run: first,
            session_id: "sess".into(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            drafts: store.resumable(first).unwrap().0,
        };
        let review = ReviewResult {
            summary: "A new summary.".into(),
            comments: vec![],
            resumed_from: Some(first),
            ..result()
        };
        let basis = Basis {
            summary: None,
            comments: vec![],
            dismissed: vec![
                dismissal(drafts[1].id, "Fixed."),
                dismissal(drafts[1].id, "Fixed, again."),
                dismissal(drafts[2].id, "Wrong."),
            ],
        };
        store
            .finish_resumed(
                run,
                &review,
                &resume,
                &basis,
                &carried(&store.drafts(first).unwrap()),
            )
            .unwrap();
        let now = store.draft_rows(run).unwrap();
        let states: Vec<(&str, &str)> = now.iter().map(|d| (d.body(), d.status.as_str())).collect();
        assert_eq!(
            states,
            [("A new summary.", "pending"), ("off by one?", "accepted")]
        );
    }

    #[test]
    fn a_runs_procedure_check_is_kept_with_it() {
        let mut store = store();
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.finish_review(run.id, &result()).unwrap();
        let key = snapshot().key;
        assert_eq!(store.review_runs(&key).unwrap()[0].procedure_check, None);
        let check = ProcedureCheck {
            report: vec![sanic_core::run::SkillReport {
                skill: "code-review".into(),
                status: sanic_core::run::SkillStatus::Ran,
                reason: None,
                findings_count: Some(2),
            }],
            misses: vec!["`sanic:lint` is missing from `run_report`.".into()],
            attempts: 2,
        };
        store.record_procedure_check(run.id, &check).unwrap();
        assert_eq!(
            store.review_runs(&key).unwrap()[0].procedure_check,
            Some(check)
        );
    }

    #[test]
    fn a_review_with_no_update_carries_the_last_ones_drafts() {
        let mut store = store();
        let first = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(first.id).unwrap();
        store.finish_review(first.id, &result()).unwrap();
        let drafts = store.drafts(first.id).unwrap();
        let (summary, comment) = (drafts[0].id, drafts[1].id);
        store.edit_draft(comment, "off by two?").unwrap();
        let run = store.queue_review(&request("h2")).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        let nothing = ReviewResult {
            summary: "Only a rebase.".into(),
            verdict: Verdict::None,
            comments: vec![],
            resumed_from: Some(first.id),
            ..result()
        };
        let carried = [
            Carried {
                draft: summary,
                start_line: None,
                line: None,
                unanchored: false,
            },
            Carried {
                draft: comment,
                start_line: Some(5),
                line: Some(7),
                unanchored: false,
            },
        ];
        // Posted while it ran: left out.
        store.mark_posted(&[summary]).unwrap();
        store
            .finish_no_update(run.id, &nothing, &carried, &[])
            .unwrap();
        assert_eq!(status(&store, run.id), "succeeded");
        let now = store.drafts(run.id).unwrap();
        assert_eq!(now.len(), 1, "{now:?}");
        assert_eq!((now[0].start_line, now[0].line), (Some(5), Some(7)));
        assert!(!now[0].unanchored);
        // Your edit, as it stood, and what it's based on.
        assert_eq!(now[0].body, "off by two?");
        assert!(now[0].edited);
        assert_eq!(now[0].based_on, Some(comment));
        let runs = store.review_runs(&snapshot().key).unwrap();
        assert_eq!(runs[0].no_update.as_deref(), Some("Only a rebase."));
        assert_eq!(runs[1].no_update, None);
        // The verdict of the drafts it carries, not its `none`.
        assert_eq!(runs[0].suggested_verdict.as_deref(), Some("comment"));
        let owed = &store.owed_reviews("me", None).unwrap()[0];
        assert!(owed.latest_run.as_ref().unwrap().no_update);
        // Counted once, from the run that carries it.
        assert_eq!(owed.pending_drafts, 1);
        // A head reviewed with no update is reviewed.
        assert_eq!(store.queue_review(&request("h2")).unwrap(), None);
    }

    #[test]
    fn the_current_session_run_is_the_one_the_page_shows() {
        let mut store = store();
        let first = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(first.id).unwrap();
        store.finish_review(first.id, &result()).unwrap();
        // A regeneration of the first head, then a review of a push, which
        // finishes first.
        let Regeneration::Queued(regen) = store
            .queue_regeneration(first.id, "Terser.", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        let pushed = store.queue_review(&request("h2")).unwrap().unwrap();
        store.claim_run(pushed.id).unwrap();
        store.finish_review(pushed.id, &result()).unwrap();
        store.claim_run(regen.id).unwrap();
        store.finish_review(regen.id, &result()).unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET finished_at = '9999-01-01T00:00:00.000Z' WHERE id = ?1",
                [regen.id],
            )
            .unwrap();
        let key = snapshot().key;
        let latest = store.latest_session_run(&key).unwrap().unwrap();
        assert_eq!(latest.run.id, regen.id);
        let current = store.current_session_run(&key).unwrap().unwrap();
        assert_eq!(current.run.id, pushed.id);
    }

    #[test]
    fn a_queued_regeneration_keeps_its_worktree_busy() {
        let mut store = store();
        let first = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(first.id).unwrap();
        store.finish_review(first.id, &result()).unwrap();
        assert!(!store.worktree_busy(first.id, 0).unwrap());
        let Regeneration::Queued(regen) = store
            .queue_regeneration(first.id, "Terser.", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        assert!(store.worktree_busy(first.id, 0).unwrap());
        assert!(!store.worktree_busy(first.id, regen.id).unwrap());
        // Its session continues the review's, whose dir it may read.
        assert_eq!(regen.lineage, [first.id]);
    }

    #[test]
    fn context_knows_which_comments_were_posted_from_drafts() {
        let comment = |id: &str, author: &str, body: &str| Comment {
            id: id.into(),
            author: author.into(),
            body: body.into(),
            created_at: "2026-01-03T00:00:00Z".into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        };
        let thread = |id: &str, start: u32, comments: Vec<Comment>| Thread {
            id: id.into(),
            path: Some("src/lib.rs".into()),
            line: Some(4),
            resolved: false,
            diff_hunk: None,
            place: Placement {
                start_line: Some(start),
                side: Some(Side::Right),
                head: Some("h1".into()),
                ..Placement::default()
            },
            comments,
            first_id: None,
            complete: false,
        };
        let mut snap = snapshot();
        snap.threads = vec![
            // Recorded as the comment GitHub made of the first draft.
            thread("t1", 1, vec![comment("PRRC_1", "Me", "reworded on GitHub")]),
            // Yours, word for word the second draft, on its lines; your
            // reply in it isn't what the draft started.
            thread(
                "t2",
                2,
                vec![
                    comment("c3", "me", "off by one?"),
                    comment("c4", "me", "off by one?"),
                ],
            ),
            // Word for word, on its lines, but someone else's.
            thread("t3", 2, vec![comment("c5", "carol", "off by one?")]),
            // Yours, word for word, but on other lines.
            thread("t4", 3, vec![comment("c6", "me", "off by one?")]),
            // Someone else's thread the third draft replied in, as yours
            // word for word; your other comment in it isn't the draft.
            thread(
                "t5",
                3,
                vec![
                    comment("c7", "alice", "Is this right?"),
                    comment("c8", "me", "No, it's off by one."),
                    comment("c9", "me", "Fixed now?"),
                    // The same words again, later, as GitHub may send them:
                    // the newest is the draft's.
                    comment("c10", "me", "No, it's off by one.\r\n"),
                ],
            ),
        ];
        let mut store = Store::open_in_memory().unwrap();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        let inline = |start: u32, body: &str| DraftComment {
            comment: InlineComment {
                path: "src/lib.rs".into(),
                line: 4,
                start_line: Some(start),
                side: Side::Right,
                body: body.into(),
                severity: Severity::Minor,
                confidence: Confidence::High,
                note: None,
            },
            unanchored: false,
        };
        let posted = ReviewResult {
            comments: vec![
                inline(1, "recorded"),
                inline(2, "off by one?"),
                inline(3, "No, it's off by one."),
            ],
            ..result()
        };
        store.finish_review(run.id, &posted).unwrap();
        let drafts = store.drafts(run.id).unwrap();
        let reply = crate::ThreadChoice::Reply {
            thread: "t5".into(),
        };
        assert!(store.choose_thread(drafts[3].id, &reply).unwrap());
        let ids: Vec<i64> = drafts.iter().map(|d| d.id).collect();
        store.mark_posted(&ids).unwrap();
        store
            .record_posted_comments(&[(drafts[1].id, "PRRC_1".into())])
            .unwrap();
        let ctx = store.pr_context(&snap.key, "me").unwrap().unwrap();
        let mut from_drafts: Vec<_> = ctx.from_drafts.iter().map(String::as_str).collect();
        from_drafts.sort_unstable();
        assert_eq!(from_drafts, ["PRRC_1", "c10", "c3"]);
    }

    #[test]
    fn context_has_threads_oldest_comment_first() {
        let store = store();
        let ctx = store.pr_context(&snapshot().key, "me").unwrap().unwrap();
        assert_eq!(ctx.viewer, "me");
        assert_eq!(ctx.title, "Add thing");
        assert_eq!(ctx.body, "Adds the thing.\n\nFixes #3.");
        assert_eq!(ctx.threads.len(), 1);
        let ids: Vec<_> = ctx.threads[0].comments.iter().map(|c| &c.id).collect();
        assert_eq!(ids, ["c1", "c2"]);
        assert_eq!(ctx.threads[0].place, snapshot().threads[0].place);
        assert_eq!(
            ctx.threads[0].comments[1].url,
            snapshot().threads[0].comments[0].url
        );
    }

    #[test]
    fn the_queue_runs_in_the_order_it_was_filled() {
        let mut store = store();
        let first = queue_for(&mut store, 11);
        let second = queue_for(&mut store, 12);
        let third = queue_for(&mut store, 13);
        assert_eq!(queued_ids(&store), [first.id, second.id, third.id]);
        assert_eq!(
            store.claim_next(|_, _| false).unwrap().unwrap().id,
            first.id
        );
        assert_eq!(status(&store, first.id), "running");
        assert_eq!(
            store.claim_next(|_, _| false).unwrap().unwrap().id,
            second.id
        );
    }

    #[test]
    fn claim_next_is_none_when_nothing_is_queued() {
        let store = store();
        assert!(store.claim_next(|_, _| false).unwrap().is_none());
    }

    #[test]
    fn a_held_profile_is_skipped_rather_than_blocking_the_queue() {
        let mut store = store();
        let held = queue_for(&mut store, 11);
        let mut req = request("h1");
        req.key = other_pr(&mut store, 12);
        req.profile = "quick".into();
        let quick = store.queue_review(&req).unwrap().unwrap();

        // 11 is first in line, but `default` is held, so `quick` goes now.
        let taken = store.claim_next(|p, _| p == "default").unwrap().unwrap();
        assert_eq!(taken.id, quick.id);
        assert_eq!(status(&store, held.id), "queued");
        // Nothing left that isn't held.
        assert!(store.claim_next(|p, _| p == "default").unwrap().is_none());
        // Its author goes by the PR's, as last polled.
        let by_author = store.claim_next(|_, author| author == "alice");
        assert!(by_author.unwrap().is_none());
        // Once it isn't held, it's taken, and it kept its place.
        assert_eq!(store.claim_next(|_, _| false).unwrap().unwrap().id, held.id);
    }

    #[test]
    fn a_claude_hold_is_skipped_rather_than_blocking_the_queue() {
        let mut store = store();
        let held = queue_for(&mut store, 11);
        let found = [sanic_core::hold::Finding::Path(
            "sub/.claude/agents/a.md".into(),
        )];
        store
            .record_check(&held.request.key, "b1", "h1", Ok(&found))
            .unwrap();
        let next = queue_for(&mut store, 12);

        // 11 is first in line, but its PR is held, whatever `held` says.
        let taken = store.claim_next(|_, _| false).unwrap().unwrap();
        assert_eq!(taken.id, next.id);
        assert_eq!(status(&store, held.id), "queued");
        assert!(store.claim_next(|_, _| false).unwrap().is_none());
        // Turning manual reviews off wouldn't start it either.
        assert_eq!(store.queued_review_count(|_, _| true).unwrap(), 0);
        // Started by hand, it runs.
        assert!(store.claim_run(held.id).unwrap());
    }

    #[test]
    fn claim_next_never_takes_a_regeneration() {
        let mut store = store();
        let review = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(review.id).unwrap();
        store.finish_review(review.id, &result()).unwrap();
        let Regeneration::Queued(regen) = store
            .queue_regeneration(review.id, "again", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        assert!(store.claim_next(|_, _| false).unwrap().is_none());
        assert_eq!(status(&store, regen.id), "queued");
        // Still listed, so the queue page can show what's about to run.
        assert!(
            store
                .run_queue()
                .unwrap()
                .iter()
                .any(|e| e.run_id == regen.id)
        );
    }

    #[test]
    fn moving_a_run_changes_what_runs_next() {
        let mut store = store();
        let first = queue_for(&mut store, 11);
        let second = queue_for(&mut store, 12);
        let third = queue_for(&mut store, 13);

        let moved = store.move_run(third.id, Direction::Up).unwrap();
        assert!(
            matches!(moved, Moved::Moved { from: 3, to: 2, .. }),
            "{moved:?}"
        );
        assert_eq!(queued_ids(&store), [first.id, third.id, second.id]);

        store.move_run(third.id, Direction::Up).unwrap();
        assert_eq!(queued_ids(&store), [third.id, first.id, second.id]);
        assert_eq!(
            store.claim_next(|_, _| false).unwrap().unwrap().id,
            third.id
        );
    }

    /// Places drift up as runs leave the queue, so a move that renumbered
    /// from the row's index would land it ahead of runs it never passed.
    #[test]
    fn moving_one_place_passes_exactly_one_run() {
        let mut store = store();
        let gone = queue_for(&mut store, 11);
        let also_gone = queue_for(&mut store, 12);
        let head = queue_for(&mut store, 13);
        store.cancel_run(gone.id).unwrap();
        store.cancel_run(also_gone.id).unwrap();
        let middle = queue_for(&mut store, 14);
        let last = queue_for(&mut store, 15);
        assert_eq!(queued_ids(&store), [head.id, middle.id, last.id]);

        store.move_run(last.id, Direction::Up).unwrap();
        assert_eq!(queued_ids(&store), [head.id, last.id, middle.id]);
        assert_eq!(store.claim_next(|_, _| false).unwrap().unwrap().id, head.id);
    }

    #[test]
    fn moving_down_swaps_with_the_next_run() {
        let mut store = store();
        let first = queue_for(&mut store, 11);
        let second = queue_for(&mut store, 12);
        store.move_run(first.id, Direction::Down).unwrap();
        assert_eq!(queued_ids(&store), [second.id, first.id]);
    }

    #[test]
    fn moving_past_either_end_is_not_an_error() {
        let mut store = store();
        let first = queue_for(&mut store, 11);
        let second = queue_for(&mut store, 12);
        assert!(matches!(
            store.move_run(first.id, Direction::Up).unwrap(),
            Moved::AlreadyThere { .. }
        ));
        assert!(matches!(
            store.move_run(second.id, Direction::Down).unwrap(),
            Moved::AlreadyThere { .. }
        ));
        assert_eq!(queued_ids(&store), [first.id, second.id]);
    }

    #[test]
    fn only_a_queued_run_has_a_place() {
        let mut store = store();
        let run = queue_for(&mut store, 11);
        queue_for(&mut store, 12);
        store.claim_run(run.id).unwrap();
        assert_eq!(
            store.move_run(run.id, Direction::Down).unwrap(),
            Moved::NotQueued {
                status: "running".into()
            }
        );
        assert_eq!(
            store.move_run(9999, Direction::Up).unwrap(),
            Moved::NoSuchRun
        );
    }

    #[test]
    fn a_run_queued_during_a_reorder_goes_to_the_back() {
        let mut store = store();
        let first = queue_for(&mut store, 11);
        let second = queue_for(&mut store, 12);
        store.move_run(second.id, Direction::Up).unwrap();
        let late = queue_for(&mut store, 13);
        assert_eq!(queued_ids(&store), [second.id, first.id, late.id]);
    }

    #[test]
    fn cancelling_a_queued_run_takes_it_out_of_the_queue() {
        let mut store = store();
        let first = queue_for(&mut store, 11);
        let second = queue_for(&mut store, 12);
        assert!(matches!(
            store.cancel_run(first.id).unwrap(),
            Cancelled::Queued { .. }
        ));
        assert_eq!(status(&store, first.id), "cancelled");
        assert_eq!(queued_ids(&store), [second.id]);
        assert_eq!(
            store.claim_next(|_, _| false).unwrap().unwrap().id,
            second.id
        );
    }

    #[test]
    fn cancelling_a_running_run_is_left_for_the_worker() {
        let mut store = store();
        let run = queue_for(&mut store, 11);
        store.claim_run(run.id).unwrap();
        assert!(matches!(
            store.cancel_run(run.id).unwrap(),
            Cancelled::Running { .. }
        ));
        // Still running: the agent has to be stopped before it's recorded.
        assert_eq!(status(&store, run.id), "running");
        store.cancel_running_run(run.id).unwrap();
        assert_eq!(status(&store, run.id), "cancelled");
    }

    #[test]
    fn cancelling_a_finished_run_says_so() {
        let mut store = store();
        let run = queue_for(&mut store, 11);
        store.claim_run(run.id).unwrap();
        store.finish_review(run.id, &result()).unwrap();
        assert_eq!(
            store.cancel_run(run.id).unwrap(),
            Cancelled::Finished {
                status: "succeeded".into()
            }
        );
        assert_eq!(store.cancel_run(9999).unwrap(), Cancelled::NoSuchRun);
    }

    #[test]
    fn cancelling_is_one_shot_so_a_later_trigger_reviews_the_head_again() {
        let mut store = store();
        let run = store.queue_review(&request("h1")).unwrap().unwrap();
        store.cancel_run(run.id).unwrap();
        assert_eq!(status(&store, run.id), "cancelled");
        let again = store.queue_review(&request("h1")).unwrap().unwrap();
        assert_eq!(again.id, run.id);
        assert_eq!(status(&store, run.id), "queued");
        assert_eq!(queued_ids(&store), [run.id]);
    }

    #[test]
    fn a_run_requeued_by_shutdown_keeps_its_place() {
        let mut store = store();
        let first = queue_for(&mut store, 11);
        let second = queue_for(&mut store, 12);
        assert_eq!(
            store.claim_next(|_, _| false).unwrap().unwrap().id,
            first.id
        );
        store.requeue_run(first.id).unwrap();
        assert_eq!(queued_ids(&store), [first.id, second.id]);
    }

    /// A run interrupted while running has no place once it's queued
    /// again, and gets one in the order it was queued, not the order the
    /// rows happen to be scanned in.
    #[test]
    fn recovered_runs_without_a_place_go_to_the_back_oldest_first() {
        let mut store = store();
        let first = queue_for(&mut store, 11);
        let second = queue_for(&mut store, 12);
        for run in [first.id, second.id] {
            store.claim_run(run).unwrap();
            store
                .conn
                .execute("UPDATE runs SET queue_pos = NULL WHERE id = ?1", [run])
                .unwrap();
        }
        // The younger row is queued first, so a scan in rowid order would
        // put the older one last.
        store
            .conn
            .execute(
                "UPDATE runs SET queued_at = '2026-01-02T00:00:00Z' WHERE id = ?1",
                [first.id],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET queued_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
                [second.id],
            )
            .unwrap();
        assert_eq!(store.recover_runs().unwrap(), 2);
        assert_eq!(queued_ids(&store), [second.id, first.id]);
    }

    #[test]
    fn a_queued_regeneration_has_no_place_to_move() {
        let mut store = store();
        let review = store.queue_review(&request("h1")).unwrap().unwrap();
        store.claim_run(review.id).unwrap();
        store.finish_review(review.id, &result()).unwrap();
        let Regeneration::Queued(regen) = store
            .queue_regeneration(review.id, "again", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        let shown = store.run_queue().unwrap();
        let entry = shown.iter().find(|e| e.run_id == regen.id).unwrap();
        assert!(!entry.is_movable(), "a regeneration isn't in the queue");
        assert_eq!(
            store.move_run(regen.id, Direction::Up).unwrap(),
            Moved::NotQueued {
                status: "queued".into()
            }
        );
    }

    #[test]
    fn the_queue_shows_running_runs_first() {
        let mut store = store();
        let first = queue_for(&mut store, 11);
        let second = queue_for(&mut store, 12);
        store.claim_run(second.id).unwrap();
        let queue = store.run_queue().unwrap();
        assert_eq!(
            queue.iter().map(|e| e.run_id).collect::<Vec<_>>(),
            [second.id, first.id]
        );
        assert!(queue[0].is_running());
        assert_eq!(queue[1].status, "queued");
        assert_eq!(queue[1].key.number, 11);
        assert_eq!(queue[1].title, "Add thing");
        assert_eq!(queue[1].author, "alice");
    }
}
