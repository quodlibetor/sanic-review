//! Read-only summaries of tracked PRs and recent activity, for the terminal
//! UI.

use color_eyre::eyre::Result;
use rusqlite::{
    OptionalExtension, Row, params, params_from_iter,
    types::{Type, Value},
};
use sanic_core::{
    hold::ClaudeHold,
    manual::ManualReviews,
    pr::{ClosedAs, PrKey, is_login},
    repo::RepoName,
    reviewers::{
        ClearedBy, ClearedFacts, ReviewRecord, Reviewer, SeenHead, Stance, YourReview,
        approval_stands, approved_by_others, request_cleared, reviewers, your_review,
    },
    run::RunKind,
    skip::{Skip, SkipRules},
    start::{Holding, Owed, ReviewNow},
    state::{Awaiting, Merge, PrState, awaiting},
    status::MineFacts,
};

use crate::{
    Store,
    labels::{Member, PINNED, in_open_label},
    required_checks,
};

/// The run whose drafts the lists and counts count, and you're deciding on:
/// the PR's latest review or regeneration that succeeded, as
/// [`Store::review_runs`] orders them. `repo` and `number` are SQL for the
/// PR's columns. A regeneration copies drafts it keeps, and
/// a review with no update the drafts of the run it resumed, so counting
/// every run's would count them again.
pub(crate) fn current_run(repo: &str, number: &str) -> String {
    format!(
        "(SELECT c.id FROM runs c
          WHERE c.repo = {repo} AND c.number = {number} AND c.status = 'succeeded'
                AND c.kind IN ('{}', '{}')
          ORDER BY c.queued_at DESC, c.id DESC LIMIT 1)",
        RunKind::Review.as_str(),
        RunKind::Regenerate.as_str()
    )
}

/// Whether a teammate's review cleared the request that brought the `prs`
/// row `p` to you and it still needs yours: SQL for when
/// [`sanic_core::reviewers::request_cleared`] says
/// [`ClearedBy::Teammate`], for a PR by someone else. `?1` is you. Keep
/// them in step.
pub(crate) fn teammate_cleared() -> String {
    format!(
        "(p.asked_at IS NOT NULL AND NOT p.reviewer
          AND EXISTS (
              SELECT 1 FROM reviews t
              WHERE t.repo = p.repo AND t.number = p.number AND NOT t.by_bot
                    AND lower(t.author) NOT IN (lower(p.author), lower(?1))
                    AND t.state != 'PENDING' AND t.submitted_at >= p.asked_at)
          AND NOT {})",
        has_verdict()
    )
}

/// Whether someone's approval or change request stands on the `prs` row
/// `p`, by their reviews or GitHub's decision, as SQL.
pub(crate) fn has_verdict() -> &'static str {
    "(coalesce(p.review_decision, '') IN ('APPROVED', 'CHANGES_REQUESTED')
      OR EXISTS (
          SELECT 1 FROM reviews v
          WHERE v.repo = p.repo AND v.number = p.number AND NOT v.by_bot
                AND lower(v.author) != lower(p.author)
                AND v.state IN ('APPROVED', 'CHANGES_REQUESTED')
                -- A later dismissal takes a verdict back.
                AND NOT EXISTS (
                    SELECT 1 FROM reviews d
                    WHERE d.repo = v.repo AND d.number = v.number AND NOT d.by_bot
                          AND lower(d.author) = lower(v.author) AND d.state = 'DISMISSED'
                          AND (d.submitted_at, d.rowid) > (v.submitted_at, v.rowid))))"
}

/// The PRs of the reviews-you-owe list, as SQL over a `prs` row `p`: open
/// PRs by others you review, whose request a teammate's review cleared
/// ([`teammate_cleared`]), or that are pinned (by URL or by a label),
/// which GitHub saw activity on since `?2`, if it's set, or has no
/// timestamp stored for; a pinned one is listed whatever the window. `?1`
/// is you; `lower()` on both sides is `is_login`'s rule.
fn owed_terms() -> String {
    format!(
        "p.open AND (p.reviewer OR {PINNED} OR {cleared})
         AND lower(p.author) != lower(?1)
         AND (?2 IS NULL OR {PINNED} OR p.github_updated_at IS NULL
              OR p.github_updated_at >= ?2)",
        cleared = teammate_cleared()
    )
}

/// The PRs of your-PRs list, as [`owed_terms`] is for its list: a PR a
/// label of yours pins is listed whatever the window.
fn mine_terms() -> String {
    format!(
        "p.open AND lower(p.author) = lower(?1)
         AND (?2 IS NULL OR {PINNED} OR p.github_updated_at IS NULL
              OR p.github_updated_at >= ?2)"
    )
}

/// Which PRs a list is built over.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Scope<'a> {
    /// The index's list: open PRs, limited by the recency window `since`.
    Listed { since: Option<&'a str> },
    /// Just this PR, if it's in the list, whatever the window.
    One(&'a PrKey),
    /// The members of a label, open or not, whatever the window.
    Label(i64),
    /// Just this PR, open or not, whether or not a list has it.
    Tracked(&'a PrKey),
}

impl Scope<'_> {
    /// The WHERE terms over a `prs` row `p` and their parameters after
    /// `?1`, which is you. `list` is the list's own terms, and `author` the
    /// comparison of the PR's author with you that puts a label's member in
    /// this list.
    fn filter(&self, list: &str, author: &str) -> (String, Vec<Value>) {
        match self {
            Self::Listed { since } => (
                list.to_owned(),
                vec![since.map_or(Value::Null, |s| Value::Text(s.to_owned()))],
            ),
            Self::One(key) => (
                format!("({list}) AND p.repo = ?3 AND p.number = ?4"),
                vec![
                    Value::Null,
                    Value::Text(key.repo.to_string()),
                    Value::Integer(i64::from(key.number)),
                ],
            ),
            Self::Label(label) => (
                format!(
                    "lower(p.author) {author} lower(?1)
                     AND EXISTS (SELECT 1 FROM pr_labels m
                                 WHERE m.label_id = ?2 AND m.repo = p.repo AND m.number = p.number)"
                ),
                vec![Value::Integer(*label)],
            ),
            Self::Tracked(key) => (
                format!("lower(p.author) {author} lower(?1) AND p.repo = ?2 AND p.number = ?3"),
                vec![
                    Value::Text(key.repo.to_string()),
                    Value::Integer(i64::from(key.number)),
                ],
            ),
        }
    }
}

/// How many pending drafts `p`'s current run has: see [`current_run`].
fn pending_drafts() -> String {
    format!(
        "(SELECT count(*) FROM drafts d
          WHERE d.run_id = {} AND d.status = 'pending')",
        current_run("p.repo", "p.number")
    )
}

/// Someone else's PR that requests your review.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about the PR"
)]
pub struct OwedReview {
    pub key: PrKey,
    pub title: String,
    /// The PR description.
    pub body: String,
    pub author: String,
    /// The profile it matched when last polled.
    pub profile: String,
    pub is_draft: bool,
    /// Set by you; it stops automatic reviews.
    pub archived: bool,
    pub head_sha: String,
    /// See [`Store::head_reviewers`].
    pub head_reviewers: Vec<String>,
    /// The latest run with an agent session to chat with.
    pub chat_run: Option<i64>,
    /// Where it stands; see [`Store::pr_state`].
    pub state: PrState,
    /// The most recently queued review run, if any.
    pub latest_run: Option<LatestRun>,
    pub pending_drafts: u32,
    /// Why its reviews never start by themselves, if they don't.
    pub claude_hold: Option<ClaudeHold>,
    /// The runs of its current head.
    pub head_runs: HeadRuns,
    /// You've started a review of it by hand, of any head and whatever
    /// came of it: it's no longer list-only; see [`ManualReviews::lists`].
    pub hand_started: bool,
    /// Whose review cleared the request that brought it to you, if nobody
    /// has approved it, so it still needs review; see
    /// [`sanic_core::reviewers::request_cleared`].
    pub request_cleared: Option<ClearedBy>,
    /// Your approval stands; see [`sanic_core::reviewers::approval_stands`].
    pub approved_by_me: bool,
    /// A request to you is pending now.
    pub review_requested: bool,
    /// It's in an open label, which counts as being asked to review it, and
    /// as consent to queue its review, so it's never list-only.
    pub in_open_label: bool,
}

impl OwedReview {
    /// The latest run's status, e.g. `failed`, if it has run at all.
    #[must_use]
    pub fn latest_status(&self) -> Option<&str> {
        self.latest_run.as_ref().map(|run| run.status.as_str())
    }

    /// Whether its latest run is queued and held: `manual` holds it, by
    /// the profile it was queued under and its author, as the worker
    /// decides, not the PR's profile now, which a config change can have
    /// moved; or the PR has a `.claude` hold. A regeneration is started by
    /// hand, so neither holds it.
    #[must_use]
    pub fn held(&self, manual: &ManualReviews) -> bool {
        self.latest_run.as_ref().is_some_and(|run| {
            run.status == "queued"
                && run.kind == RunKind::Review
                && (manual.holds(&run.profile, &self.author) || self.claude_hold.is_some())
        })
    }

    /// Whether nothing is queued for it: `manual` lists it by its profile
    /// and author, and you haven't started a review of it by hand or put it
    /// in an open label.
    #[must_use]
    pub fn listed(&self, manual: &ManualReviews) -> bool {
        !self.hand_started && !self.in_open_label && manual.lists(&self.profile, &self.author)
    }

    /// What holds its latest run, if it's queued: see [`Holding`].
    #[must_use]
    pub fn holding(&self, manual: &ManualReviews) -> Holding {
        // As the dashboard's strip decides: a run that only waits for its
        // head's check starts by itself, unless manual reviews hold it.
        match &self.latest_run {
            _ if !self.held(manual) => Holding::Nothing,
            Some(run)
                if !manual.holds(&run.profile, &self.author)
                    && self.claude_hold.as_ref().is_some_and(ClaudeHold::waits) =>
            {
                Holding::Check
            }
            _ => Holding::Held,
        }
    }

    /// Whether its latest run succeeded on a head the PR has since moved
    /// past, and nothing has reviewed its head or is under way to: a
    /// regeneration of an older run, after its head's review, isn't that.
    #[must_use]
    pub fn behind(&self) -> bool {
        !self.head_runs.reviewed
            && self
                .latest_run
                .as_ref()
                .is_some_and(|run| run.status == "succeeded" && run.head_sha != self.head_sha)
    }

    /// Whether its latest run is a revision of the review of its current
    /// head that failed, crashed, was cancelled, or was dropped
    /// (`superseded`, as archiving does to a queued one) before it ran.
    #[must_use]
    pub fn revision_failed(&self) -> bool {
        self.latest_run.as_ref().is_some_and(|run| {
            run.kind == RunKind::Regenerate
                && run.head_sha == self.head_sha
                && matches!(
                    run.status.as_str(),
                    "failed" | "crashed" | "cancelled" | "superseded"
                )
        })
    }

    /// What `r` and Review now offer for it, given why it isn't reviewed
    /// automatically (`skip`), what `manual` reviews hold, and whether a
    /// review of it is `waiting` out the quiet period.
    #[must_use]
    pub fn review_now(
        &self,
        skip: Option<&Skip>,
        manual: &ManualReviews,
        waiting: bool,
    ) -> ReviewNow {
        ReviewNow::owed(Owed {
            skip,
            latest_run: self.latest_status(),
            holding: self.holding(manual),
            behind: self.behind(),
            waiting,
            revision_failed: self.revision_failed(),
            listed: self.listed(manual),
        })
    }
}

/// Why a review you owe has no review on its way; see
/// [`Store::unqueued_review`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unqueued {
    /// Nothing has ever run or been queued for it.
    Never,
    /// Its latest run was queued and dropped (`superseded`) before it ran.
    Dropped,
}

/// What an owed review's current head has had run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeadRuns {
    /// A run of it is queued, running or succeeded, of any kind: a
    /// regeneration of an older run doesn't count.
    pub reviewed: bool,
    /// The newest succeeded review of it has an agent session, so
    /// revising it can resume.
    pub revisable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestRun {
    pub id: i64,
    pub status: String,
    /// The profile it was queued under.
    pub profile: String,
    /// The head it reviews.
    pub head_sha: String,
    /// A review, or a regeneration revising one.
    pub kind: RunKind,
    /// Why a failed or crashed run ended.
    pub error: Option<String>,
    /// It succeeded, resuming an earlier run's session, and found nothing
    /// new since that run.
    pub no_update: bool,
    /// Review all left queued it: it starts once its head's `.claude` check
    /// finds nothing.
    pub start_after_check: bool,
}

/// An open PR you authored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MyPr {
    pub key: PrKey,
    pub title: String,
    pub is_draft: bool,
    pub archived: bool,
    pub pending_drafts: u32,
    /// The latest run with an agent session to chat with.
    pub chat_run: Option<i64>,
    /// Where it stands; see [`Store::pr_state`].
    pub state: PrState,
}

/// An open PR of yours, by its commits and branches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenHead {
    pub key: PrKey,
    pub head_sha: String,
    pub base_sha: String,
    /// `None` until a poll has said.
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
}

/// An open PR of yours as GitHub last gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Described {
    pub head_sha: String,
    pub title: String,
    pub body: String,
    /// When that was; `None` if what's stored isn't GitHub's whole answer.
    pub fetched_at: Option<String>,
}

/// What the dashboard's index shows of a listed PR beyond its list entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowFacts {
    pub head_sha: String,
    /// See [`reviewers`].
    pub reviewers: Vec<Reviewer>,
    /// The approval of someone other than you stands; see
    /// [`approved_by_others`].
    pub approved_by_others: bool,
    /// Your own reviews of it: those GitHub has, and what was posted from
    /// here that it hasn't said yet. `None` if you never reviewed it.
    pub yours: Option<YourReview>,
    /// When the poller first saw the current head: the push, give or take
    /// a poll.
    pub head_seen_at: Option<String>,
    /// Your comments waiting on an answer; see [`awaiting`].
    pub awaiting: Vec<Awaiting>,
    pub merge: Merge,
    /// The latest run of any kind, as [`OwedReview::latest_run`] picks it.
    pub latest_run: Option<RunTimes>,
    /// The drafts of the latest review or regeneration that succeeded,
    /// which are the ones you're deciding on.
    pub decided: Option<Decided>,
}

/// A run's status, and when it was queued, started and finished, as the
/// store writes times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTimes {
    pub status: String,
    /// The profile it was queued under.
    pub profile: String,
    pub queued_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

/// One run's drafts, by status.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decided {
    pub run_id: i64,
    pub pending: u32,
    /// Accepted and not yet posted.
    pub accepted: u32,
    pub rejected: u32,
    pub posted: u32,
    /// Those of them posted from this run, not carried over as posted from
    /// the run it revised.
    pub posted_here: u32,
    /// Set aside by a push review as obsolete.
    pub dismissed: u32,
    /// When the last of them was marked posted.
    pub posted_at: Option<String>,
    /// The run reviewed the PR's head as it stands.
    pub on_head: bool,
    /// You left a submitted review on the commit the run reviewed.
    pub you_reviewed: bool,
    /// A newer review of the PR is queued or running, and will replace
    /// these drafts.
    pub newer: bool,
}

impl Decided {
    /// Every draft rejected or dismissed, nothing of yours on the commit,
    /// and no newer review on its way: the review is yours to write.
    #[must_use]
    pub fn submit_review(&self) -> bool {
        self.rejected + self.dismissed > 0
            && self.pending == 0
            && self.accepted == 0
            && self.posted == 0
            && !self.you_reviewed
            && !self.newer
    }
}

/// Something that happened to a tracked PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    /// RFC 3339 UTC.
    pub at: String,
    pub key: PrKey,
    pub kind: ActivityKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityKind {
    /// A detected trigger, by its kind (`review_requested`, `push`, ...).
    Trigger(String),
    /// A run was queued, for a PR by `author` that matched `profile`.
    RunQueued {
        profile: String,
        author: String,
    },
    RunStarted,
    /// A run ended: succeeded, failed, crashed or superseded. `error` says
    /// why a failed or crashed one did.
    RunFinished {
        status: String,
        error: Option<String>,
    },
}

/// A PR's seen heads, `(sha, seen_at)`, and its reviews, as stored, but for
/// bots' and its author's.
struct ReviewerInputs {
    heads: Vec<(String, String)>,
    reviews: Vec<StoredReview>,
}

struct StoredReview {
    author: String,
    state: String,
    submitted_at: String,
    commit: Option<String>,
    /// A comment with no text of its own: a reply in a thread, or a review
    /// that's only inline comments.
    empty: bool,
}

impl StoredReview {
    fn record(&self) -> ReviewRecord<'_> {
        ReviewRecord {
            author: &self.author,
            state: &self.state,
            submitted_at: &self.submitted_at,
            commit: self.commit.as_deref(),
        }
    }
}

impl ReviewerInputs {
    /// Everyone who reviewed, as of PR head `head`.
    fn reviewers(&self, head: &str) -> Vec<Reviewer> {
        reviewers(&self.records(), &self.seen(), head)
    }

    /// `me`'s own reviews, as of PR head `head`, less bare thread replies,
    /// which GitHub has as empty reviews. An empty one that came with a thread
    /// you `started`, by when, is a review.
    fn yours(&self, head: &str, me: &str, started: &[String]) -> Option<YourReview> {
        let mut last = "";
        let mut records = Vec::new();
        let submitted = |r: &&StoredReview| is_login(&r.author, me) && r.state != "PENDING";
        for review in self.reviews.iter().filter(submitted) {
            let at = review.submitted_at.as_str();
            let starts = started
                .iter()
                .any(|s| last < s.as_str() && s.as_str() <= at);
            if !review.empty || starts {
                records.push(review.record());
            }
            last = at;
        }
        your_review(&records, &self.seen(), head, me)
    }

    fn seen(&self) -> Vec<SeenHead<'_>> {
        self.heads
            .iter()
            .map(|(sha, seen_at)| SeenHead { sha, seen_at })
            .collect()
    }

    fn records(&self) -> Vec<ReviewRecord<'_>> {
        self.reviews.iter().map(StoredReview::record).collect()
    }
}

/// `yours`, with what `decided` says was posted from here, which GitHub's
/// reviews show only from the PR's next refresh. Until then a review posted
/// with nothing of yours on record stands as a comment. What GitHub has of
/// the head itself, a dismissal too, says more.
fn with_posted(yours: Option<YourReview>, decided: Option<&Decided>) -> Option<YourReview> {
    let Some(posted) = decided.filter(|d| d.posted_here > 0) else {
        return yours;
    };
    match yours {
        None => Some(YourReview {
            stance: Some(Stance::Commented),
            pushes_since: u32::from(!posted.on_head),
        }),
        Some(older) if posted.on_head && older.pushes_since > 0 => Some(YourReview {
            stance: older.stance.or(Some(Stance::Commented)),
            pushes_since: 0,
        }),
        yours => yours,
    }
}

impl MyPr {
    /// What its status is worked out from, with `facts` if they were read,
    /// taking it as polled.
    #[must_use]
    pub fn status_facts(&self, closed: Option<ClosedAs>, facts: Option<&RowFacts>) -> MineFacts {
        MineFacts {
            closed,
            not_polled: false,
            archived: self.archived,
            is_draft: self.is_draft,
            state: self.state,
            merge: facts.map(|f| f.merge),
            pending_drafts: self.pending_drafts,
            to_post: facts
                .and_then(|f| f.decided.as_ref())
                .map_or(0, |d| d.accepted),
        }
    }
}

impl Store {
    /// Open PRs by others that you review (`PrSnapshot::is_reviewer`), or
    /// whose request a teammate's review cleared before you did, by repo
    /// and number.
    /// With `since`, only those GitHub saw activity on from then on, or
    /// that have no GitHub timestamp stored.
    pub fn owed_reviews(&self, me: &str, since: Option<&str>) -> Result<Vec<OwedReview>> {
        self.owed(me, Scope::Listed { since })
    }

    /// `key`, if it's a review you owe, whatever the recency window: a PR
    /// you act on is one you're looking at.
    pub fn owed_review(&self, key: &PrKey, me: &str) -> Result<Option<OwedReview>> {
        Ok(self.owed(me, Scope::One(key))?.pop())
    }

    /// The open PRs by others whose latest known request to `me` may have
    /// gone with no search finding them any more, for the poller to refresh
    /// on each sync: ones a teammate's review cleared ([`teammate_cleared`]),
    /// and ones last seen with a request pending, whose next refresh says
    /// what became of it. Ones a reconcile marked not open count, as nothing
    /// says they closed; ones a refresh found closed, merged or gone don't.
    /// With `since`, only those GitHub saw activity on from then on, so
    /// there are never more than the window holds.
    ///
    /// Two kinds count only at the `first` sync under a config, as they'd
    /// stay on the list for good: ones a refresh found no profile covers,
    /// since refreshing them records nothing, and ones whose request went
    /// with no review or verdict stored, which a teammate may have reviewed
    /// since.
    pub fn unsettled_requests(
        &self,
        me: &str,
        since: Option<&str>,
        first: bool,
    ) -> Result<Vec<PrKey>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT p.repo, p.number FROM prs p
             WHERE p.asked_at IS NOT NULL AND (p.review_requested OR {cleared}
                                               OR (?3 AND NOT p.reviewer AND NOT {verdict}))
                   AND lower(p.author) != lower(?1)
                   AND p.closed_as IS NULL
                   AND NOT EXISTS (SELECT 1 FROM closed_prs c
                                   WHERE c.repo = p.repo AND c.number = p.number)
                   AND (?2 IS NULL OR p.github_updated_at >= ?2)
                   AND (?3 OR p.uncovered_at IS NULL)
             ORDER BY p.repo, p.number",
            cleared = teammate_cleared(),
            verdict = has_verdict()
        ))?;
        let rows = stmt
            .query_map(params![me, since, first], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(repo, number)| key(&repo, number))
            .collect()
    }

    /// `key` as a list's entry, open or not and whether or not a list has it:
    /// yours, or someone else's. `None` if it isn't tracked. `ignore` is as
    /// for [`Store::my_prs`].
    pub fn tracked(&self, key: &PrKey, me: &str, ignore: &[String]) -> Result<Option<Member>> {
        if let Some(pr) = self.mine(me, ignore, Scope::Tracked(key))?.pop() {
            return Ok(Some(Member::Mine(pr)));
        }
        let owed = self.owed(me, Scope::Tracked(key))?.pop();
        Ok(owed.map(Member::Owed))
    }

    /// Whether `key` is a review you owe, not archived, that has no review
    /// on its way: no run of it is queued or running, and its latest review
    /// or regeneration either doesn't exist or is `superseded`, so it was
    /// dropped before it ran. A dropped `reply` run doesn't count: under it
    /// may be a review that failed, which only Review now starts again.
    /// Nor does a PR you owe only because a teammate's review cleared its
    /// request: nothing asks you now, so only you start one. `None`
    /// otherwise.
    pub fn unqueued_review(&self, key: &PrKey, me: &str) -> Result<Option<Unqueued>> {
        let (filter, params) = Scope::One(key).filter(&owed_terms(), "!=");
        let latest: Option<Option<String>> = self
            .conn
            .query_row(
                &format!(
                    "SELECT (SELECT r.status FROM runs r
                             WHERE r.repo = p.repo AND r.number = p.number
                                   AND r.kind IN ('{review}', '{regenerate}')
                             ORDER BY r.queued_at DESC, r.id DESC LIMIT 1)
                     FROM prs p
                     WHERE {filter} AND (p.reviewer OR {PINNED}) AND NOT p.archived
                           AND NOT EXISTS (SELECT 1 FROM runs q
                                           WHERE q.repo = p.repo AND q.number = p.number
                                             AND q.status IN ('queued', 'running'))",
                    review = RunKind::Review.as_str(),
                    regenerate = RunKind::Regenerate.as_str(),
                ),
                params_from_iter(std::iter::once(Value::Text(me.to_owned())).chain(params)),
                |row| row.get(0),
            )
            .optional()?;
        Ok(match latest {
            Some(None) => Some(Unqueued::Never),
            Some(Some(status)) if status == "superseded" => Some(Unqueued::Dropped),
            _ => None,
        })
    }

    /// Whether `me`'s approval of `key` stands, as the stored reviews say;
    /// see [`approval_stands`].
    pub fn approval_stands(&self, key: &PrKey, me: &str) -> Result<bool> {
        let head: Option<String> = self
            .conn
            .query_row(
                "SELECT head_sha FROM prs WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| row.get(0),
            )
            .optional()?;
        let Some(head) = head else {
            return Ok(false);
        };
        Ok(approval_stands(
            &self.reviewer_inputs(key)?.reviewers(&head),
            me,
        ))
    }

    /// The reviews you owe in `scope`: [`Store::owed_reviews`] and
    /// [`Store::owed_review`], and a label's members that aren't yours.
    pub(crate) fn owed(&self, me: &str, scope: Scope<'_>) -> Result<Vec<OwedReview>> {
        let (filter, params) = scope.filter(&owed_terms(), "!=");
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT p.repo, p.number, p.title, p.author, p.profile, p.is_draft, p.archived,
                    latest.status, latest.error, {pending},
                    p.body, p.head_sha, (
                        SELECT id FROM runs s
                        WHERE s.repo = p.repo AND s.number = p.number AND s.session_id IS NOT NULL
                        ORDER BY coalesce(s.finished_at, s.queued_at) DESC, s.id DESC LIMIT 1),
                    latest.no_update IS NOT NULL, latest.profile, latest.head_sha,
                    EXISTS (SELECT 1 FROM runs h
                            WHERE h.repo = p.repo AND h.number = p.number
                              AND h.head_sha = p.head_sha
                              AND h.status IN ('queued', 'running', 'succeeded')),
                    latest.kind,
                    coalesce((SELECT v.session_id IS NOT NULL FROM runs v
                              WHERE v.repo = p.repo AND v.number = p.number
                                AND v.head_sha = p.head_sha AND v.status = 'succeeded'
                              ORDER BY v.queued_at DESC, v.id DESC LIMIT 1), 0),
                    EXISTS (SELECT 1 FROM runs b
                            WHERE b.repo = p.repo AND b.number = p.number
                              AND b.kind = '{review}' AND b.hand_started),
                    p.review_requested, p.asked_at, p.review_decision,
                    EXISTS (SELECT 1 FROM reviews a
                            WHERE a.repo = p.repo AND a.number = p.number
                              AND lower(a.author) = lower(?1) AND a.state = 'APPROVED'
                              AND NOT a.by_bot),
                    latest.id, {in_label}, latest.start_after_check, p.reviewer
             FROM prs p
             LEFT JOIN runs latest ON latest.id = (
                 SELECT id FROM runs r
                 WHERE r.repo = p.repo AND r.number = p.number
                 ORDER BY r.queued_at DESC, r.id DESC LIMIT 1)
             WHERE {filter}
             ORDER BY p.repo, p.number",
            pending = pending_drafts(),
            review = RunKind::Review.as_str(),
            in_label = in_open_label("p.repo", "p.number")
        ))?;
        let rows = stmt
            .query_map(
                params_from_iter(std::iter::once(Value::Text(me.to_owned())).chain(params)),
                |row| {
                    let review_requested: bool = row.get(20)?;
                    let asked_at: Option<String> = row.get(21)?;
                    let decision: Option<String> = row.get(22)?;
                    let has_approval: bool = row.get(23)?;
                    let reviewer: bool = row.get(27)?;
                    let pr = OwedReview {
                        key: key_columns(row)?,
                        title: row.get(2)?,
                        author: row.get(3)?,
                        profile: row.get(4)?,
                        is_draft: row.get(5)?,
                        archived: row.get(6)?,
                        latest_run: latest_run(row)?,
                        pending_drafts: row.get(9)?,
                        body: row.get(10)?,
                        head_sha: row.get(11)?,
                        head_reviewers: Vec::new(),
                        chat_run: row.get(12)?,
                        state: PrState::default(),
                        claude_hold: None,
                        head_runs: HeadRuns {
                            reviewed: row.get(16)?,
                            revisable: row.get(18)?,
                        },
                        hand_started: row.get(19)?,
                        request_cleared: None,
                        approved_by_me: false,
                        review_requested,
                        in_open_label: row.get(25)?,
                    };
                    Ok((pr, asked_at, decision, has_approval, reviewer))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(pr, asked_at, decision, has_approval, reviewer)| {
                self.finish_owed(
                    pr,
                    me,
                    (asked_at.as_deref(), reviewer),
                    decision.as_deref(),
                    has_approval,
                )
            })
            .collect()
    }

    /// Fills in what `pr` takes more than its row to say. Its reviewers are
    /// summed up only when they can matter: it has a request to you on
    /// record (`asked_at`), or an approval of yours (`has_approval`).
    /// `reviewer` is whether you review it, as last polled.
    fn finish_owed(
        &self,
        mut pr: OwedReview,
        me: &str,
        (asked_at, reviewer): (Option<&str>, bool),
        decision: Option<&str>,
        has_approval: bool,
    ) -> Result<OwedReview> {
        pr.claude_hold = self.claude_hold(&pr.key)?;
        pr.head_reviewers = self.head_reviewers(&pr.key, &pr.head_sha)?;
        pr.state = self.pr_state(&pr.key, me, false, &[])?;
        if asked_at.is_none() && !has_approval {
            return Ok(pr);
        }
        let inputs = self.reviewer_inputs(&pr.key)?;
        let reviewers = inputs.reviewers(&pr.head_sha);
        pr.approved_by_me = approval_stands(&reviewers, me);
        if asked_at.is_some() {
            pr.request_cleared = request_cleared(&ClearedFacts {
                asked_at,
                review_requested: pr.review_requested,
                reviewer,
                review_decision: decision,
                reviews: &inputs.records(),
                reviewers: &reviewers,
                me,
            });
        }
        Ok(pr)
    }

    /// Open PRs you authored, by repo and number, limited by `since` as
    /// [`Store::owed_reviews`] is. `ignore` is the logins whose reviews
    /// and comments aren't feedback (`github.ignore_authors`); see
    /// [`Store::pr_state`].
    pub fn my_prs(&self, me: &str, ignore: &[String], since: Option<&str>) -> Result<Vec<MyPr>> {
        self.mine(me, ignore, Scope::Listed { since })
    }

    /// Your PRs in `scope`: [`Store::my_prs`], and a label's members that
    /// you wrote.
    pub(crate) fn mine(&self, me: &str, ignore: &[String], scope: Scope<'_>) -> Result<Vec<MyPr>> {
        let (filter, params) = scope.filter(&mine_terms(), "=");
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT p.repo, p.number, p.title, p.is_draft, p.archived, {pending}
             FROM prs p
             WHERE {filter}
             ORDER BY p.repo, p.number",
            pending = pending_drafts()
        ))?;
        let rows = stmt
            .query_map(
                params_from_iter(std::iter::once(Value::Text(me.to_owned())).chain(params)),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(
                |(repo, number, title, is_draft, archived, pending_drafts)| {
                    let key = key(&repo, number)?;
                    Ok(MyPr {
                        chat_run: self.latest_session_run(&key)?.map(|s| s.run.id),
                        state: self.pr_state(&key, me, true, ignore)?,
                        key,
                        title,
                        is_draft,
                        archived,
                        pending_drafts,
                    })
                },
            )
            .collect()
    }

    /// The pending drafts of the PRs [`Store::owed_reviews`] and
    /// [`Store::my_prs`] list with `since`, each counted as they count it,
    /// leaving out archived ones unless `with_archived`, and owed ones
    /// `skips` leaves unlisted: what the lists show adds up to this.
    pub fn listed_pending_drafts(
        &self,
        me: &str,
        since: Option<&str>,
        with_archived: bool,
        skips: &SkipRules,
    ) -> Result<u32> {
        // Every page's top bar reads it, so it's cached as the lists are.
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT profile, author, n FROM (
                 SELECT p.profile, p.author, {pending} AS n FROM prs p
                 WHERE (({owed}) OR ({mine})) AND (?3 OR NOT p.archived))
             WHERE n > 0",
            pending = pending_drafts(),
            owed = owed_terms(),
            mine = mine_terms()
        ))?;
        let rows = stmt.query_map(params![me, since, with_archived], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, u32>(2)?,
            ))
        })?;
        let mut total = 0;
        for row in rows {
            let (profile, author, n) = row?;
            if is_login(&author, me) || !skips.unlisted(&profile, &author) {
                total += n;
            }
        }
        Ok(total)
    }

    /// Your open PRs, whatever the recency window, to find your local copies
    /// of.
    pub fn my_open_heads(&self, me: &str) -> Result<Vec<OpenHead>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, number, head_sha, base_sha, head_ref, base_ref FROM prs
             WHERE open AND lower(author) = lower(?1) ORDER BY repo, number",
        )?;
        let rows = stmt.query_map([me], |row| {
            Ok((
                row.get::<_, String>(0)?,
                OpenHead {
                    key: PrKey {
                        repo: RepoName::new("", ""),
                        number: row.get(1)?,
                    },
                    head_sha: row.get(2)?,
                    base_sha: row.get(3)?,
                    head_ref: row.get(4)?,
                    base_ref: row.get(5)?,
                },
            ))
        })?;
        rows.map(|row| {
            let (repo, mut head) = row?;
            head.key.repo = RepoName::parse(&repo)?;
            Ok(head)
        })
        .collect()
    }

    /// What a local copy of `key` is held against; `None` unless it's an open
    /// PR of yours.
    pub fn described(&self, key: &PrKey, me: &str) -> Result<Option<Described>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT head_sha, title, body, CASE WHEN partial THEN NULL ELSE updated_at END
                 FROM prs
                 WHERE repo = ?1 AND number = ?2 AND open AND lower(author) = lower(?3)",
            )?
            .query_row(params![key.repo.to_string(), key.number, me], |row| {
                Ok(Described {
                    head_sha: row.get(0)?,
                    title: row.get(1)?,
                    body: row.get(2)?,
                    fetched_at: row.get(3)?,
                })
            })
            .optional()?)
    }

    /// What the index shows of `key` beyond its list entry, for `me`.
    pub fn row_facts(&self, key: &PrKey, me: &str) -> Result<RowFacts> {
        let repo = key.repo.to_string();
        let (author, head, merge): (String, String, Merge) = self.conn.query_row(
            "SELECT author, head_sha, merge_state, checks, required_checks FROM prs
             WHERE repo = ?1 AND number = ?2",
            params![repo, key.number],
            |row| {
                let merge_state: Option<String> = row.get(2)?;
                let checks: Option<String> = row.get(3)?;
                let required = required_checks(row, 4)?;
                let merge = Merge::new(merge_state.as_deref(), checks.as_deref(), required);
                Ok((row.get(0)?, row.get(1)?, merge))
            },
        )?;
        let inputs = self.reviewer_inputs(key)?;
        let mine = is_login(&author, me);
        let latest_run = self
            .conn
            .prepare_cached(
                "SELECT queued_at, started_at, finished_at, status, profile FROM runs
                 WHERE repo = ?1 AND number = ?2
                 ORDER BY queued_at DESC, id DESC LIMIT 1",
            )?
            .query_row(params![repo, key.number], |row| {
                Ok(RunTimes {
                    queued_at: row.get(0)?,
                    started_at: row.get(1)?,
                    finished_at: row.get(2)?,
                    status: row.get(3)?,
                    profile: row.get(4)?,
                })
            })
            .optional()?;
        let reviewers = inputs.reviewers(&head);
        let decided = self.decided(key, me)?;
        let threads = self.threads(key)?;
        let started: Vec<String> = threads
            .iter()
            .filter(|t| t.path.is_some() && t.first_id.is_none())
            .filter_map(|t| t.comments.first())
            .filter(|c| is_login(&c.author, me))
            .map(|c| c.created_at.clone())
            .collect();
        Ok(RowFacts {
            approved_by_others: approved_by_others(&reviewers, me),
            yours: with_posted(inputs.yours(&head, me, &started), decided.as_ref()),
            reviewers,
            head_seen_at: inputs
                .heads
                .iter()
                .find(|(sha, _)| *sha == head)
                .map(|(_, at)| at.clone()),
            awaiting: awaiting(&threads, me, (!mine).then_some(author.as_str())),
            merge,
            latest_run,
            decided,
            head_sha: head,
        })
    }

    /// The heads the poller saw of `key` and its reviews, which
    /// [`reviewers`] sums up: bots' and the PR author's left out.
    fn reviewer_inputs(&self, key: &PrKey) -> Result<ReviewerInputs> {
        let repo = key.repo.to_string();
        let heads = self
            .conn
            .prepare_cached(
                "SELECT head_sha, seen_at FROM revisions WHERE repo = ?1 AND number = ?2
                 ORDER BY seen_at",
            )?
            .query_map(params![repo, key.number], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let reviews = self
            .conn
            .prepare_cached(&format!(
                "SELECT author, state, submitted_at, commit_sha,
                        state = 'COMMENTED' AND trim(body, ' ' || char(9, 10, 13)) = ''
                 FROM reviews
                 WHERE repo = ?1 AND number = ?2 AND NOT by_bot AND {not_author}
                 ORDER BY submitted_at, rowid",
                not_author = crate::not_pr_author("author")
            ))?
            .query_map(params![repo, key.number], |row| {
                Ok(StoredReview {
                    author: row.get(0)?,
                    state: row.get(1)?,
                    submitted_at: row.get(2)?,
                    commit: row.get(3)?,
                    empty: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ReviewerInputs { heads, reviews })
    }

    /// The drafts of `key`'s current run, by status: see [`current_run`].
    pub(crate) fn decided(&self, key: &PrKey, me: &str) -> Result<Option<Decided>> {
        let repo = key.repo.to_string();
        Ok(self
            .conn
            .prepare_cached(&format!(
                "SELECT r.id,
                        count(*) FILTER (WHERE d.status = 'pending'),
                        count(*) FILTER (WHERE d.status = 'accepted'),
                        count(*) FILTER (WHERE d.status = 'rejected'),
                        count(*) FILTER (WHERE d.status = 'posted'),
                        max(d.updated_at) FILTER (WHERE d.status = 'posted'),
                        count(*) FILTER (WHERE d.status = 'dismissed'),
                        EXISTS (SELECT 1 FROM reviews v
                                WHERE v.repo = r.repo AND v.number = r.number
                                      AND v.commit_sha = r.head_sha AND NOT v.by_bot
                                      AND lower(v.author) = lower(?3)
                                      AND v.state IN ('APPROVED', 'CHANGES_REQUESTED',
                                                      'COMMENTED')),
                        EXISTS (SELECT 1 FROM runs n
                                WHERE n.repo = r.repo AND n.number = r.number
                                      AND n.kind IN (?4, ?5)
                                      AND n.status IN ('queued', 'running')
                                      AND (n.queued_at, n.id) > (r.queued_at, r.id)),
                        EXISTS (SELECT 1 FROM prs p
                                WHERE p.repo = r.repo AND p.number = r.number
                                      AND p.head_sha = r.head_sha),
                        count(*) FILTER (WHERE d.status = 'posted' AND NOT EXISTS (
                            SELECT 1 FROM drafts b
                            WHERE b.id = d.based_on AND b.status = 'posted'))
                 FROM runs r LEFT JOIN drafts d ON d.run_id = r.id
                 WHERE r.id = {current}
                 GROUP BY r.id",
                current = current_run("?1", "?2")
            ))?
            .query_row(
                params![
                    repo,
                    key.number,
                    me,
                    RunKind::Review.as_str(),
                    RunKind::Regenerate.as_str()
                ],
                |row| {
                    Ok(Decided {
                        run_id: row.get(0)?,
                        pending: row.get(1)?,
                        accepted: row.get(2)?,
                        rejected: row.get(3)?,
                        posted: row.get(4)?,
                        posted_at: row.get(5)?,
                        dismissed: row.get(6)?,
                        you_reviewed: row.get(7)?,
                        newer: row.get(8)?,
                        on_head: row.get(9)?,
                        posted_here: row.get(10)?,
                    })
                },
            )
            .optional()?)
    }

    /// The `limit` most recent triggers and run transitions, newest first.
    /// A requeued run keeps only its latest queue, start and finish times.
    pub fn recent_activity(&self, limit: u32) -> Result<Vec<Activity>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT at, repo, number, 'trigger', kind, NULL FROM events
             UNION ALL
             SELECT queued_at, repo, number, 'queued', profile,
                    (SELECT p.author FROM prs p
                     WHERE p.repo = runs.repo AND p.number = runs.number)
             FROM runs
             UNION ALL
             SELECT started_at, repo, number, 'started', NULL, NULL FROM runs
             WHERE started_at IS NOT NULL
             UNION ALL
             SELECT finished_at, repo, number, 'finished', status, error FROM runs
             WHERE finished_at IS NOT NULL
             ORDER BY 1 DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map([limit], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(at, repo, number, what, detail, error)| {
                let detail = detail.unwrap_or_default();
                let kind = match what.as_str() {
                    "trigger" => ActivityKind::Trigger(detail),
                    // The column holds the PR's author for a queued run.
                    "queued" => ActivityKind::RunQueued {
                        profile: detail,
                        author: error.unwrap_or_default(),
                    },
                    "started" => ActivityKind::RunStarted,
                    _ => ActivityKind::RunFinished {
                        status: detail,
                        error,
                    },
                };
                Ok(Activity {
                    at,
                    key: key(&repo, number)?,
                    kind,
                })
            })
            .collect()
    }
}

/// The PR key in a row's first two columns.
pub(crate) fn key_columns(row: &Row<'_>) -> rusqlite::Result<PrKey> {
    let repo: String = row.get(0)?;
    Ok(PrKey {
        repo: RepoName::parse(&repo)
            .map_err(|err| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, err.into()))?,
        number: row.get(1)?,
    })
}

pub(crate) fn key(repo: &str, number: u32) -> Result<PrKey> {
    Ok(PrKey {
        repo: RepoName::parse(repo)?,
        number,
    })
}

/// The latest run's columns of an [`Store::owed`] row, if the PR has a run.
fn latest_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<LatestRun>> {
    let Some(status) = row.get::<_, Option<String>>(7)? else {
        return Ok(None);
    };
    let run_kind: Option<String> = row.get(17)?;
    Ok(Some(LatestRun {
        id: row.get::<_, Option<i64>>(24)?.unwrap_or_default(),
        status,
        profile: row.get::<_, Option<String>>(14)?.unwrap_or_default(),
        head_sha: row.get::<_, Option<String>>(15)?.unwrap_or_default(),
        kind: if run_kind.as_deref() == Some(RunKind::Regenerate.as_str()) {
            RunKind::Regenerate
        } else {
            RunKind::Review
        },
        error: row.get(8)?,
        no_update: row.get(13)?,
        start_after_check: row.get::<_, Option<bool>>(26)?.unwrap_or_default(),
    }))
}

#[cfg(test)]
mod tests {
    use sanic_core::pr::BodyState;
    use sanic_core::{
        pr::{
            Placement, PrSnapshot, RequestEvent, RequestedReviewer, Review,
            ReviewState as GithubState, TeamRef,
        },
        run::{
            Basis, Confidence, DraftComment, DraftRevision, InlineComment, ReviewRequest,
            ReviewResult, ReviewTrigger, Severity, Side, Verdict,
        },
        trigger::Trigger,
    };

    use super::*;
    use crate::{DraftStatus, Regeneration};

    fn snapshot(number: u32, author: &str) -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: PrKey {
                repo: RepoName::new("org", "repo"),
                number,
            },
            title: format!("PR {number}"),
            body: String::new(),
            url: format!("https://github.com/org/repo/pull/{number}"),
            author: author.into(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            is_draft: false,
            review_requested: false,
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
        }
    }

    fn review(id: &str, author: &str, state: GithubState, at: &str) -> Review {
        Review {
            id: id.into(),
            author: author.into(),
            state,
            body: String::new(),
            submitted_at: at.into(),
            commit: None,
            by_bot: false,
        }
    }

    fn request(snap: &PrSnapshot) -> ReviewRequest {
        ReviewRequest {
            key: snap.key.clone(),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: snap.head_sha.clone(),
            base_sha: snap.base_sha.clone(),
            trigger: ReviewTrigger::Requested,
        }
    }

    fn result() -> ReviewResult {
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

    #[test]
    fn owed_reviews_are_requested_prs_by_others() {
        let mut store = Store::open_in_memory().unwrap();
        let mut requested = snapshot(2, "alice");
        requested.review_requested = true;
        let mut mine = snapshot(3, "Me");
        mine.review_requested = true;
        store
            .record_whole(&requested, "me", "default", &[])
            .unwrap();
        store.record_whole(&mine, "me", "default", &[]).unwrap();
        store
            .record_whole(&snapshot(1, "bob"), "me", "default", &[])
            .unwrap();
        let mut merged = snapshot(4, "alice");
        merged.review_requested = true;
        store.record_whole(&merged, "me", "default", &[]).unwrap();
        store
            .mark_closed(&merged.key, sanic_core::pr::ClosedAs::Merged, "me")
            .unwrap();
        store.check_all_heads();

        let owed = store.owed_reviews("me", None).unwrap();
        assert_eq!(
            owed,
            [OwedReview {
                key: requested.key.clone(),
                title: "PR 2".into(),
                body: String::new(),
                author: "alice".into(),
                profile: "default".into(),
                is_draft: false,
                archived: false,
                head_sha: "h1".into(),
                head_reviewers: vec![],
                chat_run: None,
                state: PrState::default(),
                latest_run: None,
                pending_drafts: 0,
                claude_hold: None,
                head_runs: HeadRuns::default(),
                hand_started: false,
                request_cleared: None,
                approved_by_me: false,
                review_requested: true,
                in_open_label: false,
            }]
        );

        // Archived PRs are still listed, flagged, for the UI to hide.
        store.set_archived(&requested.key, true, "me").unwrap();
        assert!(store.owed_reviews("me", None).unwrap()[0].archived);
        store.set_archived(&requested.key, false, "me").unwrap();

        let run = store.queue_review(&request(&requested)).unwrap().unwrap();
        let latest = |store: &Store| {
            store.owed_reviews("me", None).unwrap()[0]
                .latest_run
                .clone()
        };
        assert_eq!(latest(&store).unwrap().status, "queued");
        store.claim_run(run.id).unwrap();
        store.finish_review(run.id, &result()).unwrap();
        let owed = &store.owed_reviews("me", None).unwrap()[0];
        assert_eq!(owed.latest_run.as_ref().unwrap().status, "succeeded");
        assert_eq!(owed.pending_drafts, 1);

        let mut pushed = request(&requested);
        pushed.head_sha = "h2".into();
        let run = store.queue_review(&pushed).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.crash_run(run.id, "index out of bounds").unwrap();
        assert_eq!(
            latest(&store),
            Some(LatestRun {
                id: run.id,
                status: "crashed".into(),
                profile: pushed.profile.clone(),
                head_sha: "h2".into(),
                kind: RunKind::Review,
                error: Some("index out of bounds".into()),
                no_update: false,
                start_after_check: false,
            })
        );
    }

    #[test]
    fn a_pr_is_behind_only_while_nothing_has_reviewed_its_head() {
        let mut store = Store::open_in_memory().unwrap();
        let mut pr = snapshot(2, "alice");
        pr.review_requested = true;
        store.record_whole(&pr, "me", "default", &[]).unwrap();
        let first = store.queue_review(&request(&pr)).unwrap().unwrap();
        store.claim_run(first.id).unwrap();
        store.finish_review(first.id, &result()).unwrap();
        let owed = |store: &Store| store.owed_review(&pr.key, "me").unwrap().unwrap();
        assert!(!owed(&store).behind());

        pr.head_sha = "h2".into();
        store.record_whole(&pr, "me", "default", &[]).unwrap();
        assert!(owed(&store).behind());
        let second = store.queue_review(&request(&pr)).unwrap().unwrap();
        assert!(!owed(&store).behind(), "a review of h2 is queued");
        store.claim_run(second.id).unwrap();
        store.finish_review(second.id, &result()).unwrap();
        // A run of the older head that's newer, as a regeneration of it
        // would be, doesn't make the PR look moved on.
        store
            .conn
            .execute(
                "UPDATE runs SET queued_at = '2999-01-01T00:00:00.000Z' WHERE id = ?1",
                [first.id],
            )
            .unwrap();
        let latest = owed(&store);
        assert_eq!(latest.latest_run.as_ref().unwrap().head_sha, "h1");
        assert!(latest.head_runs.reviewed);
        assert!(!latest.behind());
    }

    #[test]
    fn a_review_you_owe_is_found_whatever_the_window() {
        let mut store = Store::open_in_memory().unwrap();
        let mut pr = snapshot(2, "alice");
        pr.review_requested = true;
        pr.updated_at = Some("2020-01-01T00:00:00Z".into());
        store.record_whole(&pr, "me", "default", &[]).unwrap();
        assert!(
            store
                .owed_reviews("me", Some("2026-01-01T00:00:00Z"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.owed_review(&pr.key, "me").unwrap().unwrap().key,
            pr.key
        );
        // Not yours to review: none.
        let theirs = snapshot(3, "bob");
        store.record_whole(&theirs, "me", "default", &[]).unwrap();
        assert!(store.owed_review(&theirs.key, "me").unwrap().is_none());
    }

    /// `result`, with comments `bodies` on lines 1, 2, …
    fn commented(bodies: &[&str]) -> ReviewResult {
        let comments = (1..)
            .zip(bodies)
            .map(|(line, body)| DraftComment {
                comment: InlineComment {
                    path: "src/lib.rs".into(),
                    line,
                    start_line: None,
                    side: Side::Right,
                    body: (*body).into(),
                    severity: Severity::Minor,
                    confidence: Confidence::High,
                    note: None,
                },
                unanchored: false,
            })
            .collect();
        ReviewResult {
            comments,
            session_id: Some("sess".into()),
            ..result()
        }
    }

    #[test]
    fn pending_drafts_count_only_each_prs_current_run() {
        let mut store = Store::open_in_memory().unwrap();
        let mut owed = snapshot(2, "alice");
        owed.review_requested = true;
        let mine = snapshot(3, "me");
        store.record_whole(&owed, "me", "default", &[]).unwrap();
        store.record_whole(&mine, "me", "default", &[]).unwrap();
        let counts = |store: &Store| {
            let owed = store.owed_reviews("me", None).unwrap()[0].pending_drafts;
            let mine = store.my_prs("me", &[], None).unwrap()[0].pending_drafts;
            let total = store
                .listed_pending_drafts("me", None, false, &SkipRules::default())
                .unwrap();
            (owed, mine, total)
        };

        let review = store.queue_review(&request(&owed)).unwrap().unwrap();
        store.claim_run(review.id).unwrap();
        store
            .finish_review(review.id, &commented(&["A", "B"]))
            .unwrap();
        let yours = store.queue_review(&request(&mine)).unwrap().unwrap();
        store.claim_run(yours.id).unwrap();
        store.finish_review(yours.id, &result()).unwrap();
        // The summary and both comments; your PR's summary.
        assert_eq!(counts(&store), (3, 1, 4));

        // Revising one draft copies the rest into a new run, which is now
        // the current one: nothing is counted twice.
        let ids: Vec<i64> = store
            .drafts(review.id)
            .unwrap()
            .iter()
            .map(|d| d.id)
            .collect();
        let Regeneration::Queued(one) = store
            .queue_draft_regeneration(review.id, ids[2], "reword", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        store.claim_run(one.id).unwrap();
        // While it runs, the review is still the current run.
        assert_eq!(counts(&store), (3, 1, 4));
        store
            .finish_draft_revision(
                one.id,
                one.revision.as_ref().unwrap(),
                &DraftRevision::Dropped {
                    reason: "wrong".into(),
                },
                Some("sess"),
                "t",
            )
            .unwrap();
        // B dropped, so rejected: the summary and A are left.
        assert_eq!(counts(&store), (2, 1, 3));

        // A whole regeneration keeps them, and is current in its turn.
        let Regeneration::Queued(whole) = store
            .queue_regeneration(one.id, "again", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        store.claim_run(whole.id).unwrap();
        let kept: Vec<i64> = store.drafts(one.id).unwrap().iter().map(|d| d.id).collect();
        store
            .finish_revision(
                whole.id,
                &commented(&["A", "C"]),
                whole.revision.as_ref().unwrap(),
                &Basis {
                    summary: Some(kept[0]),
                    comments: vec![Some(kept[1]), None],
                    dismissed: vec![],
                },
            )
            .unwrap();
        assert_eq!(counts(&store), (3, 1, 4));
        // Deciding on the current run's drafts is what counts; the older
        // runs' are left as they were.
        let current = store.drafts(whole.id).unwrap()[1].id;
        store
            .set_draft_status(current, DraftStatus::Accepted)
            .unwrap();
        assert_eq!(counts(&store), (2, 1, 3));
        store
            .set_draft_status(ids[1], DraftStatus::Rejected)
            .unwrap();
        assert_eq!(counts(&store), (2, 1, 3));

        // A newer review that hasn't finished doesn't take over.
        let mut pushed = request(&owed);
        pushed.head_sha = "h2".into();
        let newer = store.queue_review(&pushed).unwrap().unwrap();
        store.claim_run(newer.id).unwrap();
        assert_eq!(counts(&store), (2, 1, 3));
        // Once it succeeds it does, and the older head's drafts drop out.
        store.finish_review(newer.id, &result()).unwrap();
        assert_eq!(counts(&store), (1, 1, 2));
    }

    #[test]
    fn the_total_is_of_the_prs_the_lists_show() {
        let mut store = Store::open_in_memory().unwrap();
        let mut owed = snapshot(2, "alice");
        owed.review_requested = true;
        owed.updated_at = Some("2026-09-01T00:00:00Z".into());
        let mut mine = snapshot(3, "me");
        mine.updated_at = Some("2026-09-20T00:00:00Z".into());
        // Neither yours nor one you review: never listed.
        let other = snapshot(4, "bob");
        for snap in [&owed, &mine, &other] {
            store.record_whole(snap, "me", "default", &[]).unwrap();
            let run = store.queue_review(&request(snap)).unwrap().unwrap();
            store.claim_run(run.id).unwrap();
            store.finish_review(run.id, &commented(&["A"])).unwrap();
        }
        let total = |store: &Store, since: Option<&str>, archived: bool| {
            store
                .listed_pending_drafts("me", since, archived, &SkipRules::default())
                .unwrap()
        };
        assert_eq!(total(&store, None, false), 4);
        // What the recency window leaves out of the lists.
        assert_eq!(total(&store, Some("2026-09-10T00:00:00Z"), false), 2);
        // Archived ones only when they're shown.
        store.set_archived(&mine.key, true, "me").unwrap();
        assert_eq!(total(&store, None, false), 2);
        assert_eq!(total(&store, None, true), 4);
        store.set_archived(&mine.key, false, "me").unwrap();
        // A closed PR drops out of the lists, and of the total.
        store
            .mark_closed(&owed.key, sanic_core::pr::ClosedAs::Closed, "me")
            .unwrap();
        assert!(store.owed_reviews("me", None).unwrap().is_empty());
        assert_eq!(total(&store, None, false), 2);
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
    fn the_total_leaves_out_prs_by_skipped_authors() {
        let mut store = Store::open_in_memory().unwrap();
        let prs = [
            (2, "dependabot", "default"),
            (3, "me", "default"),
            (4, "renovate", "bots"),
            (5, "renovate", "default"),
        ];
        for (number, author, profile) in prs {
            let mut snap = snapshot(number, author);
            snap.review_requested = true;
            store.record_whole(&snap, "me", profile, &[]).unwrap();
            let run = store.queue_review(&request(&snap)).unwrap().unwrap();
            store.claim_run(run.id).unwrap();
            store.finish_review(run.id, &commented(&["A"])).unwrap();
        }
        let config = sanic_core::config::Config::parse(
            r#"
            [review_requests]
            authors = ["*", "!dependabot", "!Me"]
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
        let total = |skips: &SkipRules| {
            store
                .listed_pending_drafts("me", None, false, skips)
                .unwrap()
        };
        assert_eq!(total(&SkipRules::default()), 8);
        // Your own PR is counted even when `authors` excludes you.
        assert_eq!(total(&config.skip_rules()), 4);
        // The owed list itself still has them, for their pages.
        let owed: Vec<u32> = store
            .owed_reviews("me", None)
            .unwrap()
            .iter()
            .map(|pr| pr.key.number)
            .collect();
        assert_eq!(owed, [2, 4, 5]);
    }

    #[test]
    fn pr_summary_and_owed_say_whether_your_approval_stands() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot(2, "alice");
        let mut approved = review("r1", "Me", GithubState::Approved, "2026-01-01T00:00:00Z");
        approved.commit = Some("h1".into());
        snap.reviews = vec![approved.clone()];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        snap.head_sha = "h2".into();
        let key = snap.key.clone();
        let stands = |store: &Store| {
            let owed = store.owed_review(&key, "me").unwrap().unwrap();
            let summary = store.pr_summary(&key).unwrap().unwrap();
            assert_eq!(owed.review_requested, summary.review_requested);
            assert_eq!(
                owed.approved_by_me,
                store.approval_stands(&key, "me").unwrap()
            );
            owed.approved_by_me
        };

        // A request to you is pending, and then it isn't.
        snap.review_requested = true;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(stands(&store));
        assert!(store.pr_summary(&key).unwrap().unwrap().review_requested);
        snap.review_requested = false;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(!store.pr_summary(&key).unwrap().unwrap().review_requested);

        // GitHub's stale-approval dismissal replaces the stored state.
        snap.reviews = vec![Review {
            state: GithubState::Dismissed,
            ..approved.clone()
        }];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(!stands(&store));

        // A comment after the approval keeps it; a change request ends it.
        let mut comment = review("r2", "me", GithubState::Commented, "2026-01-02T00:00:00Z");
        comment.commit = Some("h2".into());
        snap.reviews = vec![approved.clone(), comment];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(stands(&store));
        let mut changes = review(
            "r3",
            "me",
            GithubState::ChangesRequested,
            "2026-01-03T00:00:00Z",
        );
        changes.commit = Some("h2".into());
        snap.reviews.push(changes);
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(!stands(&store));

        // Someone else's approval, or an unknown PR, isn't yours.
        snap.review_requested = true;
        snap.reviews = vec![Review {
            author: "bob".into(),
            ..approved
        }];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(!stands(&store));
        assert!(
            !store
                .approval_stands(&snapshot(99, "alice").key, "me")
                .unwrap()
        );
    }

    #[test]
    fn my_prs_carry_where_reviewers_stand() {
        let mut store = Store::open_in_memory().unwrap();
        let mut waiting = snapshot(1, "me");
        waiting.is_draft = true;
        waiting.reviews = vec![
            review("r0", "bob", GithubState::Commented, "2026-01-01T00:00:00Z"),
            review("r1", "me", GithubState::Commented, "2026-01-01T00:00:00Z"),
        ];
        let mut approved = snapshot(2, "ME");
        approved.reviews = vec![
            review(
                "r2",
                "bob",
                GithubState::ChangesRequested,
                "2026-01-01T00:00:00Z",
            ),
            review("r3", "Bob", GithubState::Approved, "2026-01-02T00:00:00Z"),
            review(
                "r4",
                "carol",
                GithubState::Commented,
                "2026-01-03T00:00:00Z",
            ),
        ];
        let mut blocked = snapshot(3, "me");
        blocked.reviews = vec![
            review("r5", "bob", GithubState::Approved, "2026-01-01T00:00:00Z"),
            review(
                "r6",
                "carol",
                GithubState::ChangesRequested,
                "2026-01-02T00:00:00Z",
            ),
        ];
        let mut dismissed = snapshot(4, "me");
        dismissed.reviews = vec![
            review(
                "r7",
                "bob",
                GithubState::ChangesRequested,
                "2026-01-01T00:00:00Z",
            ),
            review("r8", "bob", GithubState::Dismissed, "2026-01-02T00:00:00Z"),
        ];
        for snap in [&waiting, &approved, &blocked, &dismissed] {
            store.record_whole(snap, "me", "default", &[]).unwrap();
        }
        store
            .record_whole(&snapshot(5, "alice"), "me", "default", &[])
            .unwrap();
        let merged = snapshot(6, "me");
        store.record_whole(&merged, "me", "default", &[]).unwrap();
        store
            .mark_closed(&merged.key, sanic_core::pr::ClosedAs::Merged, "me")
            .unwrap();

        let states: Vec<_> = store
            .my_prs("me", &[], None)
            .unwrap()
            .into_iter()
            .map(|pr| (pr.key.number, pr.is_draft, pr.state.status()))
            .collect();
        // GitHub gave no review decision, so each reviewer's latest word
        // decides.
        assert_eq!(
            states,
            [
                (1, true, "—".to_owned()),
                (2, false, "approved".to_owned()),
                (3, false, "changes requested".to_owned()),
                (4, false, "—".to_owned()),
            ]
        );
    }

    #[test]
    fn lists_can_leave_out_prs_quiet_since_a_time() {
        let mut store = Store::open_in_memory().unwrap();
        let mut old = snapshot(1, "alice");
        old.review_requested = true;
        old.updated_at = Some("2026-01-01T00:00:00Z".into());
        let mut recent = snapshot(2, "alice");
        recent.review_requested = true;
        recent.updated_at = Some("2026-09-20T00:00:00Z".into());
        let mut unknown = snapshot(3, "alice");
        unknown.review_requested = true;
        let mut mine = snapshot(4, "me");
        mine.updated_at = Some("2026-01-01T00:00:00Z".into());
        for snap in [&old, &recent, &unknown, &mine] {
            store.record_whole(snap, "me", "default", &[]).unwrap();
        }
        let since = Some("2026-09-09T00:00:00Z");
        let owed: Vec<u32> = store
            .owed_reviews("me", since)
            .unwrap()
            .iter()
            .map(|pr| pr.key.number)
            .collect();
        assert_eq!(owed, [2, 3]);
        assert_eq!(store.owed_reviews("me", None).unwrap().len(), 3);
        assert!(store.my_prs("me", &[], since).unwrap().is_empty());
        assert_eq!(store.my_prs("me", &[], None).unwrap().len(), 1);
    }

    #[test]
    fn prs_carry_their_state() {
        use sanic_core::{
            pr::{CONVERSATION_THREAD, Comment, Thread},
            state::{Approval, Feedback, PrState, Urgency},
        };
        let comment = |author: &str, at: &str| Comment {
            id: format!("{author}{at}"),
            author: author.into(),
            body: String::new(),
            created_at: at.into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        };
        let mut store = Store::open_in_memory().unwrap();
        let mut mine = snapshot(1, "me");
        mine.review_decision = Some("APPROVED".into());
        mine.merge_state = Some("CLEAN".into());
        mine.threads = vec![Thread {
            id: CONVERSATION_THREAD.into(),
            path: None,
            line: None,
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![comment("bob", "2026-01-02T00:00:00Z")],
            first_id: None,
            complete: false,
        }];
        let mut owed = snapshot(2, "alice");
        owed.review_requested = true;
        // Bob's question in a thread you haven't joined doesn't count here.
        owed.threads = mine.threads.clone();
        store.record_whole(&mine, "me", "default", &[]).unwrap();
        store.record_whole(&owed, "me", "default", &[]).unwrap();

        assert_eq!(
            store.my_prs("me", &[], None).unwrap()[0].state,
            PrState {
                approval: Approval::Mergeable,
                unanswered: 1,
                mine: true,
                feedback: Feedback::None,
                optional_failing: false,
            }
        );
        assert_eq!(
            store.owed_reviews("me", None).unwrap()[0].state,
            PrState::default()
        );

        // Your own change request on a review you owe: it says so, but the
        // changes are the author's to make.
        let mut asked = snapshot(3, "alice");
        asked.review_requested = true;
        asked.reviews = vec![review(
            "r9",
            "me",
            GithubState::ChangesRequested,
            "2026-01-03T00:00:00Z",
        )];
        store.record_whole(&asked, "me", "default", &[]).unwrap();
        let owed = store.owed_reviews("me", None).unwrap();
        let state = owed.iter().find(|pr| pr.key.number == 3).unwrap().state;
        assert_eq!(state.status(), "changes requested");
        assert_eq!(state.urgency(), Urgency::Quiet);
    }

    #[test]
    fn prs_you_have_reviewed_stay_owed_after_the_request_clears() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot(2, "alice");
        snap.review_requested = true;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let listed = |store: &Store| -> Vec<u32> {
            let owed = store.owed_reviews("me", None).unwrap();
            owed.iter().map(|pr| pr.key.number).collect()
        };
        assert_eq!(listed(&store), [2]);

        // Submitting your review clears GitHub's request.
        snap.review_requested = false;
        let mut mine = review("r1", "Me", GithubState::Commented, "2026-01-02T00:00:00Z");
        mine.commit = Some("h1".into());
        snap.reviews = vec![mine];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(listed(&store), [2]);
        let owed = &store.owed_reviews("me", None).unwrap()[0];
        assert_eq!(owed.head_reviewers, ["Me"]);

        // A push, which may dismiss your review, gets its own run and
        // drafts on the same row.
        let trigger = Trigger::Push {
            from_sha: "h1".into(),
            to_sha: "h2".into(),
        };
        snap.head_sha = "h2".into();
        snap.reviews[0].state = GithubState::Dismissed;
        store
            .record_whole(&snap, "me", "default", &[trigger])
            .unwrap();
        let mut pushed = request(&snap);
        pushed.trigger = ReviewTrigger::Push {
            from_sha: "h1".into(),
        };
        let run = store.queue_review(&pushed).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.finish_review(run.id, &result()).unwrap();
        let owed = store.owed_reviews("me", None).unwrap();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].head_reviewers, Vec::<String>::new());
        assert_eq!(owed[0].latest_run.as_ref().unwrap().status, "succeeded");
        assert_eq!(owed[0].pending_drafts, 1);
    }

    #[test]
    fn only_your_open_prs_are_held_against_local_copies() {
        let mut store = Store::open_in_memory().unwrap();
        let mut mine = snapshot(1, "Me");
        mine.head_ref = Some("spin".into());
        mine.body = "Fast.".into();
        let closed = snapshot(2, "me");
        let theirs = snapshot(3, "tails");
        for snap in [&mine, &closed, &theirs] {
            store.record_whole(snap, "me", "default", &[]).unwrap();
        }
        store
            .mark_closed(&closed.key, ClosedAs::Merged, "me")
            .unwrap();
        let heads = store.my_open_heads("me").unwrap();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0].key, mine.key);
        assert_eq!(heads[0].head_ref.as_deref(), Some("spin"));
        assert_eq!(store.described(&closed.key, "me").unwrap(), None);
        assert_eq!(store.described(&theirs.key, "me").unwrap(), None);
        let whole = store.described(&mine.key, "me").unwrap().unwrap();
        assert_eq!(whole.body, "Fast.");
        assert!(whole.fetched_at.is_some());
        store
            .conn
            .execute("UPDATE prs SET partial = 1", [])
            .unwrap();
        let part = store.described(&mine.key, "me").unwrap().unwrap();
        assert_eq!(part.fetched_at, None);
    }

    #[test]
    fn row_facts_say_who_reviewed_and_what_waits() {
        use sanic_core::{
            pr::{Comment, Placement, Reaction, Thread},
            reviewers::Stance,
            state::Block,
        };
        let comment = |id: &str, author: &str, at: &str| Comment {
            id: id.into(),
            author: author.into(),
            body: String::new(),
            created_at: at.into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        };
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot(2, "alice");
        snap.review_requested = true;
        snap.merge_state = Some("BLOCKED".into());
        snap.checks = Some("FAILURE".into());
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let facts = store.row_facts(&snap.key, "me").unwrap();
        assert!(facts.reviewers.is_empty());
        assert_eq!(facts.merge.block, Some(Block::CiFailing));
        assert_eq!(facts.latest_run, None);
        assert_eq!(facts.decided, None);
        assert!(facts.head_seen_at.is_some());

        // You review h1 and ask Alice something; she reacts to it, then a
        // push, then Bob approves h2 and you ask again.
        let mut yours = review("r1", "me", GithubState::Commented, "2026-01-01T00:00:00Z");
        yours.commit = Some("h1".into());
        yours.body = "Fast.".into();
        snap.reviews = vec![yours];
        let mut asked = comment("c1", "me", "2026-01-01T00:00:00Z");
        asked.reactions = vec![Reaction {
            login: "alice".into(),
            at: "2026-01-01T01:00:00Z".into(),
        }];
        snap.threads = vec![Thread {
            id: "t1".into(),
            path: None,
            line: None,
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![asked],
            first_id: None,
            complete: false,
        }];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(
            store
                .row_facts(&snap.key, "me")
                .unwrap()
                .awaiting
                .is_empty()
        );
        store
            .conn
            .execute(
                "UPDATE revisions SET seen_at = '2000-01-01T00:00:00.000Z'",
                [],
            )
            .unwrap();
        snap.head_sha = "h2".into();
        let mut bobs = review("r2", "bob", GithubState::Approved, "2026-01-02T00:00:00Z");
        bobs.commit = Some("h2".into());
        snap.reviews.push(bobs);
        snap.threads[0]
            .comments
            .push(comment("c2", "me", "2026-01-03T00:00:00Z"));
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let facts = store.row_facts(&snap.key, "me").unwrap();
        let who: Vec<_> = facts
            .reviewers
            .iter()
            .map(|r| (r.login.as_str(), r.stance, r.pushes_since))
            .collect();
        assert_eq!(
            who,
            [("me", Stance::Commented, 1), ("bob", Stance::Approved, 0)]
        );
        assert!(facts.approved_by_others);
        assert_eq!(
            facts.yours,
            Some(YourReview {
                stance: Some(Stance::Commented),
                pushes_since: 1
            })
        );
        assert_eq!(facts.awaiting.len(), 1);
        assert_eq!(facts.awaiting[0].login, "alice");
        // Reactions are stored as last polled.
        let threads = store.threads(&snap.key).unwrap();
        assert_eq!(threads[0].comments[0].reactions.len(), 1);
    }

    /// What was posted from here counts as your review before GitHub's own
    /// list has it.
    #[test]
    fn a_posted_review_is_yours_until_github_says_so() {
        let posted = |on_head| Decided {
            posted: 1,
            posted_here: 1,
            on_head,
            ..Decided::default()
        };
        let yours = |stance, pushes_since| {
            Some(YourReview {
                stance,
                pushes_since,
            })
        };
        let commented = Some(Stance::Commented);
        let asked = Some(Stance::ChangesRequested);
        let carried = Decided {
            posted_here: 0,
            ..posted(true)
        };
        for (stored, decided, expected) in [
            (None, None, None),
            (None, Some(Decided::default()), None),
            (None, Some(posted(true)), yours(commented, 0)),
            (None, Some(posted(false)), yours(commented, 1)),
            // GitHub's is of an older head than the one just posted on.
            (yours(asked, 2), Some(posted(true)), yours(asked, 0)),
            (yours(None, 2), Some(posted(true)), yours(commented, 0)),
            // It has one, which says more than an older run's.
            (yours(asked, 0), Some(posted(false)), yours(asked, 0)),
            // Dismissed on the head it was posted on: taken back.
            (yours(None, 0), Some(posted(true)), yours(None, 0)),
            // A push review carried a posted draft over: nothing was posted
            // on its head.
            (yours(commented, 1), Some(carried), yours(commented, 1)),
        ] {
            assert_eq!(
                with_posted(stored, decided.as_ref()),
                expected,
                "{stored:?}, {decided:?}"
            );
        }
    }

    #[test]
    fn any_tracked_pr_can_be_read_as_a_lists_entry() {
        let mut store = Store::open_in_memory().unwrap();
        let mine = snapshot(1, "me");
        // Nobody asked you for it, so no list has it.
        let theirs = snapshot(2, "alice");
        assert!(!theirs.review_requested);
        for snap in [&mine, &theirs] {
            store.record_whole(snap, "me", "default", &[]).unwrap();
        }
        let read = |store: &Store, key: &PrKey| store.tracked(key, "me", &[]).unwrap();
        assert!(matches!(read(&store, &mine.key), Some(Member::Mine(_))));
        assert!(matches!(read(&store, &theirs.key), Some(Member::Owed(_))));
        for snap in [&mine, &theirs] {
            store
                .mark_closed(&snap.key, ClosedAs::Merged, "me")
                .unwrap();
        }
        assert!(matches!(read(&store, &mine.key), Some(Member::Mine(_))));
        assert!(matches!(read(&store, &theirs.key), Some(Member::Owed(_))));
        assert!(read(&store, &snapshot(3, "me").key).is_none());
    }

    /// The author can't review their own PR, so their reviews on it count
    /// for nobody: not as yours on your PR, nor as an other's on theirs.
    #[test]
    fn the_authors_own_reviews_are_not_reviews() {
        for author in ["Me", "alice"] {
            let mut store = Store::open_in_memory().unwrap();
            let mut snap = snapshot(2, author);
            let mut own = review("r1", author, GithubState::Commented, "2026-01-01T00:00:00Z");
            own.commit = Some(snap.head_sha.clone());
            let mut bobs = review("r2", "bob", GithubState::Commented, "2026-01-02T00:00:00Z");
            bobs.commit = Some(snap.head_sha.clone());
            snap.reviews = vec![own, bobs];
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            let facts = store.row_facts(&snap.key, "me").unwrap();
            let who: Vec<_> = facts.reviewers.iter().map(|r| r.login.as_str()).collect();
            assert_eq!(who, ["bob"], "{author}");
            assert_eq!(
                store.head_reviewers(&snap.key, &snap.head_sha).unwrap(),
                ["bob"],
                "{author}"
            );
        }
    }

    #[test]
    fn row_facts_count_the_latest_reviews_drafts() {
        use crate::DraftStatus;
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot(2, "alice");
        snap.review_requested = true;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        // A review whose drafts you all rejected, with nothing of yours on
        // its commit, is yours to write.
        let run = store.queue_review(&request(&snap)).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.finish_review(run.id, &result()).unwrap();
        let facts = store.row_facts(&snap.key, "me").unwrap();
        assert!(facts.latest_run.unwrap().finished_at.is_some());
        let decided = facts.decided.unwrap();
        assert_eq!((decided.run_id, decided.pending), (run.id, 1));
        assert!(!decided.submit_review());
        let summary = store.draft_rows(run.id).unwrap()[0].id;
        store
            .set_draft_status(summary, DraftStatus::Rejected)
            .unwrap();
        let decided = store.row_facts(&snap.key, "me").unwrap().decided.unwrap();
        assert_eq!((decided.pending, decided.rejected), (0, 1));
        assert!(decided.submit_review());
        // Not while a newer review is on its way.
        let mut pushed = request(&snap);
        pushed.head_sha = "h2".into();
        let newer = store.queue_review(&pushed).unwrap().unwrap();
        let decided = store.row_facts(&snap.key, "me").unwrap().decided.unwrap();
        assert!(decided.newer);
        assert!(!decided.submit_review());
        store.supersede_run(newer.id).unwrap();
        let decided = store.row_facts(&snap.key, "me").unwrap().decided.unwrap();
        assert!(decided.submit_review());
        store
            .set_draft_status(summary, DraftStatus::Accepted)
            .unwrap();
        store.mark_posted(&[summary]).unwrap();
        let decided = store.row_facts(&snap.key, "me").unwrap().decided.unwrap();
        assert_eq!(decided.posted, 1);
        assert!(decided.posted_at.is_some());
    }

    #[test]
    fn activity_is_newest_first_and_limited() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot(7, "alice");
        snap.review_requested = true;
        let trigger = Trigger::ReviewRequested {
            head_sha: "h1".into(),
        };
        store
            .record_whole(&snap, "me", "default", &[trigger])
            .unwrap();
        let run = store.queue_review(&request(&snap)).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "boom").unwrap();
        // Everything above can land in the same millisecond; spread it out
        // so the order is the one this test means.
        store
            .conn
            .execute_batch(
                "UPDATE events SET at = '2026-01-01T00:00:00.000Z';
                 UPDATE runs SET queued_at = '2026-01-01T00:00:01.000Z',
                                 started_at = '2026-01-01T00:00:02.000Z',
                                 finished_at = '2026-01-01T00:00:03.000Z';",
            )
            .unwrap();

        let kinds: Vec<_> = store
            .recent_activity(10)
            .unwrap()
            .into_iter()
            .map(|a| a.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                ActivityKind::RunFinished {
                    status: "failed".into(),
                    error: Some("boom".into()),
                },
                ActivityKind::RunStarted,
                ActivityKind::RunQueued {
                    profile: run.request.profile.clone(),
                    author: "alice".into(),
                },
                ActivityKind::Trigger("review_requested".into()),
            ]
        );
        let latest = store.recent_activity(1).unwrap();
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].at, "2026-01-01T00:00:03.000Z");
        assert_eq!(latest[0].key, snap.key);
    }

    const ASKED: &str = "2026-01-01T00:00:00Z";
    const REVIEWED: &str = "2026-01-01T01:00:00Z";

    fn requested(who: RequestedReviewer) -> RequestEvent {
        RequestEvent {
            at: ASKED.into(),
            reviewer: who,
            removed: false,
        }
    }

    fn team() -> RequestedReviewer {
        RequestedReviewer::Team(TeamRef::new("org", "backend"))
    }

    /// A PR by alice whose request to `me` was cleared by `me`'s
    /// commenting review: the request is on record, no longer pending.
    fn cleared_by_a_comment(who: RequestedReviewer) -> PrSnapshot {
        let mut snap = snapshot(2, "alice");
        snap.request_events = vec![requested(who)];
        snap.asked_at = Some(ASKED.into());
        snap.reviews = vec![review("r1", "me", GithubState::Commented, REVIEWED)];
        snap
    }

    fn brought_back(store: &Store) -> bool {
        store
            .owed_review(&key("org/repo", 2).unwrap(), "me")
            .unwrap()
            .unwrap()
            .request_cleared
            == Some(ClearedBy::You)
    }

    fn recorded(snap: &PrSnapshot) -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store.record_whole(snap, "me", "default", &[]).unwrap();
        store
    }

    #[test]
    fn a_commenting_review_that_cleared_a_team_request_needs_you() {
        let store = recorded(&cleared_by_a_comment(team()));
        assert!(brought_back(&store));
        // It's listed like any other review you owe.
        assert_eq!(store.owed_reviews("me", None).unwrap().len(), 1);
    }

    #[test]
    fn a_commenting_review_that_cleared_a_direct_request_needs_you() {
        let store = recorded(&cleared_by_a_comment(RequestedReviewer::User("Me".into())));
        assert!(brought_back(&store));
    }

    #[test]
    fn an_approval_by_anyone_ends_a_cleared_request() {
        let mut snap = cleared_by_a_comment(team());
        snap.reviews
            .push(review("r2", "bob", GithubState::Approved, REVIEWED));
        assert!(!brought_back(&recorded(&snap)));

        // GitHub's decision alone, with no approving review in view.
        let mut decided = cleared_by_a_comment(team());
        decided.review_decision = Some("APPROVED".into());
        assert!(!brought_back(&recorded(&decided)));

        // Your own approval after the comment.
        let mut own = cleared_by_a_comment(team());
        own.reviews.push(review(
            "r2",
            "me",
            GithubState::Approved,
            "2026-01-01T02:00:00Z",
        ));
        assert!(!brought_back(&recorded(&own)));

        // A dismissed approval no longer counts.
        let mut dismissed = cleared_by_a_comment(team());
        dismissed.reviews.extend([
            review("r2", "bob", GithubState::Approved, REVIEWED),
            review("r3", "bob", GithubState::Dismissed, "2026-01-01T02:00:00Z"),
        ]);
        assert!(brought_back(&recorded(&dismissed)));
    }

    #[test]
    fn a_change_request_waits_for_a_push() {
        let mut snap = cleared_by_a_comment(team());
        snap.reviews = vec![review("r1", "me", GithubState::ChangesRequested, REVIEWED)];
        let mut store = recorded(&snap);
        assert!(!brought_back(&store));
        // The author pushes: the push review brings it back, not this rule.
        snap.head_sha = "h2".into();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(!brought_back(&store));
    }

    #[test]
    fn a_comment_without_a_request_is_unaffected() {
        let mut snap = snapshot(2, "alice");
        snap.reviews = vec![review("r1", "me", GithubState::Commented, REVIEWED)];
        let store = recorded(&snap);
        assert!(!brought_back(&store));
        // Still a review you owe, as before.
        assert_eq!(store.owed_reviews("me", None).unwrap().len(), 1);
    }

    #[test]
    fn a_pending_request_or_one_made_after_your_review_isnt_cleared() {
        let mut pending = cleared_by_a_comment(team());
        pending.review_requested = true;
        assert!(!brought_back(&recorded(&pending)));

        let mut again = cleared_by_a_comment(team());
        again.asked_at = Some("2026-01-02T00:00:00Z".into());
        assert!(!brought_back(&recorded(&again)));
    }

    #[test]
    fn a_withdrawn_request_doesnt_come_back() {
        let mut snap = cleared_by_a_comment(team());
        snap.request_events.push(RequestEvent {
            at: "2026-01-01T02:00:00Z".into(),
            reviewer: team(),
            removed: true,
        });
        // The poller works out `asked_at` from the events and the teams
        // you're in; with the request withdrawn, there is none.
        snap.asked_at = snap.asked_at("me", |_| true);
        assert_eq!(snap.asked_at, None);
        assert!(!brought_back(&recorded(&snap)));
    }

    #[test]
    fn a_cleared_request_survives_a_reopened_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sanic.db");
        {
            let mut store = Store::open(&path).unwrap();
            store
                .record_whole(&cleared_by_a_comment(team()), "me", "default", &[])
                .unwrap();
            assert!(brought_back(&store));
        }
        assert!(brought_back(&Store::open(&path).unwrap()));
    }

    /// A PR by alice whose request to a team of `me`'s went when bob, in
    /// it too, left a commenting review.
    fn cleared_by_bob() -> PrSnapshot {
        let mut snap = cleared_by_a_comment(team());
        snap.reviews = vec![review("r1", "bob", GithubState::Commented, REVIEWED)];
        snap.updated_at = Some(REVIEWED.into());
        snap
    }

    fn owed_as(store: &Store) -> Option<ClearedBy> {
        let key = key("org/repo", 2).unwrap();
        store.owed_review(&key, "me").unwrap()?.request_cleared
    }

    #[test]
    fn a_request_a_teammates_comment_cleared_is_still_owed() {
        let mut snap = cleared_by_bob();
        let mut store = recorded(&snap);
        assert_eq!(owed_as(&store), Some(ClearedBy::Teammate));
        // The window, drafts and archiving apply as to any owed PR.
        let listed = |store: &Store, since| store.owed_reviews("me", since).unwrap().len();
        assert_eq!(listed(&store, Some(ASKED)), 1);
        assert_eq!(listed(&store, Some("2026-01-02T00:00:00Z")), 0);
        store.set_archived(&snap.key, true, "me").unwrap();
        assert!(store.owed_reviews("me", None).unwrap()[0].archived);
        store.set_archived(&snap.key, false, "me").unwrap();
        snap.is_draft = true;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(store.owed_reviews("me", None).unwrap()[0].is_draft);

        // Withdrawn after all, or closed, it isn't.
        let mut withdrawn = snap.clone();
        withdrawn.asked_at = None;
        let gone = recorded(&withdrawn);
        assert!(gone.owed_reviews("me", None).unwrap().is_empty());
        store
            .mark_closed(&snap.key, sanic_core::pr::ClosedAs::Closed, "me")
            .unwrap();
        assert!(store.owed_reviews("me", None).unwrap().is_empty());
    }

    /// A request that went with nobody having reviewed since it was made
    /// wasn't cleared by a teammate; a review alone, dismissed since or not,
    /// says it was.
    #[test]
    fn only_a_teammates_review_since_the_request_clears_it() {
        let cleared = |reviews: Vec<Review>| {
            let mut snap = cleared_by_bob();
            snap.reviews = reviews;
            owed_as(&recorded(&snap))
        };
        let of = |who, state, at| review("r1", who, state, at);
        let by_bot = Review {
            by_bot: true,
            ..of("renovate", GithubState::Commented, REVIEWED)
        };
        for reviews in [
            vec![],
            vec![of("bob", GithubState::Commented, "2025-12-01T00:00:00Z")],
            vec![by_bot],
            vec![of("alice", GithubState::Commented, REVIEWED)],
        ] {
            assert_eq!(cleared(reviews.clone()), None, "{reviews:?}");
        }
        for state in [GithubState::Commented, GithubState::Dismissed] {
            let by = cleared(vec![of("bob", state, REVIEWED)]);
            assert_eq!(by, Some(ClearedBy::Teammate));
        }
    }

    /// `teammate_cleared`, in SQL, holds just when `request_cleared` says a
    /// teammate's review cleared the request.
    #[test]
    fn the_sql_for_a_teammate_cleared_request_is_the_rule() {
        use GithubState::{Approved, ChangesRequested, Commented, Dismissed};

        const BEFORE: &str = "2025-12-01T00:00:00Z";
        const LATER: &str = "2026-01-01T02:00:00Z";
        let by = |id: &str, who: &str, state, at: &str| review(id, who, state, at);
        let bot = Review {
            by_bot: true,
            ..by("b1", "renovate", Approved, REVIEWED)
        };
        let histories = [
            vec![],
            vec![by("r1", "bob", Commented, REVIEWED)],
            vec![by("r1", "bob", Approved, REVIEWED)],
            vec![by("r1", "bob", ChangesRequested, REVIEWED)],
            vec![by("r1", "bob", Dismissed, REVIEWED)],
            // In the same second as the request, or only before it.
            vec![by("r1", "bob", Commented, ASKED)],
            vec![by("r1", "bob", Commented, BEFORE)],
            vec![by("r1", "bob", Dismissed, BEFORE)],
            vec![
                by("r1", "bob", Approved, BEFORE),
                by("r2", "carol", Commented, REVIEWED),
            ],
            // A verdict, then a comment, which keeps it.
            vec![
                by("r1", "bob", ChangesRequested, REVIEWED),
                by("r2", "bob", Commented, LATER),
            ],
            // Taken back by a later dismissal, in the same second too, and
            // whatever the login's case; not by an earlier one or another's.
            vec![
                by("r1", "bob", Approved, REVIEWED),
                by("r2", "Bob", Dismissed, LATER),
            ],
            vec![
                by("r1", "bob", Approved, REVIEWED),
                by("r2", "bob", Dismissed, REVIEWED),
            ],
            vec![
                by("r1", "bob", Dismissed, REVIEWED),
                by("r2", "bob", Approved, LATER),
            ],
            vec![
                by("r1", "bob", Approved, REVIEWED),
                by("r2", "carol", Dismissed, LATER),
            ],
            // Neither a bot nor the PR's author clears it or gives a verdict.
            vec![bot.clone()],
            vec![bot, by("r1", "bob", Commented, REVIEWED)],
            vec![by("r1", "Alice", Commented, REVIEWED)],
            vec![
                by("r1", "Alice", ChangesRequested, REVIEWED),
                by("r2", "bob", Commented, REVIEWED),
            ],
            // Yours, in any state and whenever.
            vec![by("r1", "Me", Commented, REVIEWED)],
            vec![by("r1", "me", Commented, BEFORE)],
            vec![by("r1", "me", ChangesRequested, REVIEWED)],
            vec![by("r1", "me", Dismissed, REVIEWED)],
        ];
        let decisions = [
            None,
            Some("REVIEW_REQUIRED"),
            Some("APPROVED"),
            Some("CHANGES_REQUESTED"),
        ];
        let (mut held, mut not) = (false, false);
        for reviews in &histories {
            for decision in decisions {
                for asked in [None, Some(ASKED)] {
                    for pending in [false, true] {
                        let mut snap = cleared_by_bob();
                        snap.reviews.clone_from(reviews);
                        snap.review_decision = decision.map(str::to_owned);
                        snap.asked_at = asked.map(str::to_owned);
                        snap.review_requested = pending;
                        let store = recorded(&snap);
                        let sql: bool = store
                            .conn
                            .query_row(
                                &format!("SELECT {} FROM prs p", teammate_cleared()),
                                ["me"],
                                |row| row.get(0),
                            )
                            .unwrap();
                        let inputs = store.reviewer_inputs(&snap.key).unwrap();
                        let rule = request_cleared(&ClearedFacts {
                            asked_at: asked,
                            review_requested: pending,
                            reviewer: snap.is_reviewer("me"),
                            review_decision: decision,
                            reviews: &inputs.records(),
                            reviewers: &inputs.reviewers(&snap.head_sha),
                            me: "me",
                        });
                        let rule = rule == Some(ClearedBy::Teammate);
                        assert_eq!(sql, rule, "{snap:?}");
                        // And it's what lists a PR nothing else does.
                        let owed = store.owed_review(&snap.key, "me").unwrap();
                        assert_eq!(owed.is_some(), rule || snap.is_reviewer("me"));
                        held |= rule;
                        not |= !rule;
                    }
                }
            }
        }
        assert!(held && not);
    }

    #[test]
    fn unsettled_requests_are_those_nothing_says_are_over() {
        let mut store = Store::open_in_memory().unwrap();
        let mut record = |number: u32, edit: &dyn Fn(&mut PrSnapshot)| {
            let mut snap = cleared_by_bob();
            snap.key.number = number;
            for review in &mut snap.reviews {
                review.id = format!("r{number}");
            }
            edit(&mut snap);
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            snap.key
        };
        let cleared = record(1, &|_| {});
        // Last seen with the request pending.
        let pending = record(2, &|s| {
            s.review_requested = true;
            s.reviews.clear();
        });
        // Gone with nobody having reviewed.
        let unreviewed = record(10, &|s| s.reviews.clear());
        // Nor is there anything to ask about with a verdict, or once closed.
        record(11, &|s| {
            s.reviews.clear();
            s.review_decision = Some("CHANGES_REQUESTED".into());
        });
        let unreviewed_merged = record(12, &|s| s.reviews.clear());
        record(3, &|s| s.asked_at = None);
        record(4, &|s| s.reviews[0].state = GithubState::Approved);
        record(5, &|s| s.reviews[0].author = "me".into());
        record(6, &|s| s.author = "Me".into());
        let quiet = record(7, &|s| s.updated_at = Some("2025-12-01T00:00:00Z".into()));
        let (merged, checked) = (record(8, &|_| {}), record(9, &|_| {}));
        store
            .mark_closed(&merged, sanic_core::pr::ClosedAs::Merged, "me")
            .unwrap();
        store
            .mark_closed(&unreviewed_merged, sanic_core::pr::ClosedAs::Merged, "me")
            .unwrap();
        store.remember_closed(&checked, REVIEWED).unwrap();
        // Dropped by a reconcile, which says nothing of how it stands.
        store.keep_open(&[]).unwrap();
        assert_eq!(
            store.unsettled_requests("me", Some(ASKED), false).unwrap(),
            [cleared.clone(), pending.clone()]
        );
        assert_eq!(
            store.unsettled_requests("me", None, false).unwrap(),
            [cleared.clone(), pending.clone(), quiet.clone()]
        );
        store.unpin(&quiet).unwrap();
        assert_eq!(
            store.unsettled_requests("me", None, false).unwrap(),
            [cleared.clone(), pending.clone()]
        );
        assert_eq!(
            store.unsettled_requests("me", None, true).unwrap(),
            [&cleared, &pending, &quiet, &unreviewed].map(Clone::clone)
        );
        assert_eq!(
            store.unsettled_requests("me", Some(ASKED), true).unwrap(),
            [cleared, pending, unreviewed]
        );
    }

    /// Only a PR something still asks you to review has a dropped review
    /// queued again.
    #[test]
    fn a_teammate_cleared_request_queues_no_dropped_review() {
        let mut snap = cleared_by_bob();
        let mut store = recorded(&snap);
        assert_eq!(store.unqueued_review(&snap.key, "me").unwrap(), None);
        let request = store.review_request(&snap.key).unwrap().unwrap();
        let run = store.queue_review(&request).unwrap().unwrap();
        store.supersede_run(run.id).unwrap();
        assert_eq!(store.unqueued_review(&snap.key, "me").unwrap(), None);
        snap.review_requested = true;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(
            store.unqueued_review(&snap.key, "me").unwrap(),
            Some(Unqueued::Dropped)
        );
    }

    #[test]
    fn your_teams_are_kept_for_the_next_start() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.teams("me").unwrap(), None);
        let teams = [TeamRef::new("org", "backend"), TeamRef::new("org", "rings")];
        store.set_teams("me", &teams).unwrap();
        assert_eq!(store.teams("Me").unwrap().unwrap(), teams);
        // Another account's say nothing of yours.
        assert_eq!(store.teams("tails").unwrap(), None);
        // In none is known too.
        store.set_teams("me", &[]).unwrap();
        assert_eq!(store.teams("me").unwrap(), Some(vec![]));
    }
}
