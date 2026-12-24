//! Queries for the web dashboard: a PR's page, editing and deciding on
//! drafts, and which PRs you haven't looked at since their last review.

use std::collections::HashSet;

use color_eyre::eyre::{Result, WrapErr};
use rusqlite::{OptionalExtension, Row, params};
use sanic_core::{
    config::Effort,
    pr::PrKey,
    run::{ProcedureCheck, RunKind},
    state::RequiredChecks,
};

use crate::{NOW, Store, overview::key_columns, required_checks};

const REVIEW: &str = RunKind::Review.as_str();
const REGENERATE: &str = RunKind::Regenerate.as_str();

/// A tracked PR, as last polled, for its dashboard page.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about the PR"
)]
pub struct PrPage {
    pub key: PrKey,
    pub title: String,
    /// The PR description.
    pub body: String,
    /// The PR's page on GitHub, as GitHub gave it.
    pub url: String,
    pub author: String,
    pub head_sha: String,
    /// The base branch's commit, as last polled.
    pub base_sha: String,
    pub is_draft: bool,
    pub archived: bool,
    pub open: bool,
    /// The profile it was last matched to.
    pub profile: String,
    /// The effort you chose for its reviews; `None` follows the profile's.
    pub effort: Option<Effort>,
    /// The head and base branch names, as last polled; `None` until the
    /// PR's next poll after they were first stored.
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    /// How many commits it has, on the same terms.
    pub commits: Option<u32>,
    /// The head commit's combined checks: `SUCCESS`, `PENDING`, `FAILURE`…
    pub checks: Option<String>,
    /// What its required checks say; see
    /// [`sanic_core::pr::PrSnapshot::required_checks`].
    pub required_checks: Option<RequiredChecks>,
    /// Review is requested from you, as last polled.
    pub review_requested: bool,
}

/// Someone's latest review of a PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reviewer {
    pub login: String,
    /// GitHub's name for the state: `APPROVED`, `CHANGES_REQUESTED`,
    /// `COMMENTED` or `DISMISSED`.
    pub state: String,
}

/// One review run of a PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRun {
    pub id: i64,
    pub status: String,
    pub error: Option<String>,
    pub suggested_verdict: Option<String>,
    /// The revision it reviewed; its comments are anchored to this commit.
    pub head_sha: String,
    /// When it was last queued, as the store writes timestamps.
    pub queued_at: String,
    /// When it started running, if it has.
    pub started_at: Option<String>,
    /// The profile it was queued under, which says whether manual reviews
    /// hold it.
    pub profile: String,
    /// The effort it was started at, when not its profile's.
    pub effort: Option<Effort>,
    pub finished_at: Option<String>,
    /// For a regeneration: the review it revises, and what you asked for.
    pub source_run: Option<i64>,
    pub instruction: Option<String>,
    /// For a regeneration of one draft: that draft, and the run it's of.
    pub draft_id: Option<i64>,
    pub draft_run: Option<i64>,
    /// How many comments of your pending review on GitHub its agent was
    /// shown, when it was shown the review.
    pub in_progress_comments: Option<u32>,
    /// For a resumed review that found nothing new since the run it
    /// resumed, whose drafts it carries: the agent's word on what it
    /// checked.
    pub no_update: Option<String>,
    /// For a whole review, how its procedure check came out, if one ran.
    pub procedure_check: Option<ProcedureCheck>,
}

/// Where a poll for ended runs left off: runs end in `(finished_at, id)`
/// order, which is total.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndCursor {
    pub finished_at: String,
    pub id: i64,
}

/// A run that went from running to succeeded, failed or crashed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedRun {
    pub id: i64,
    pub key: PrKey,
    /// `review` or `regenerate`.
    pub kind: String,
    /// `succeeded`, `failed` or `crashed`.
    pub status: String,
    /// The PR's title; `None` if the PR is no longer tracked.
    pub title: Option<String>,
    /// How many of the run's own drafts are still pending.
    pub pending_drafts: u32,
    /// It found nothing new since the run it resumed.
    pub no_update: bool,
    pub finished_at: String,
}

/// What ended after a cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    /// Where the next poll continues; `None` if no run has ever ended.
    pub cursor: Option<EndCursor>,
    pub runs: Vec<EndedRun>,
}

/// A stored draft with everything the dashboard shows and edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftRow {
    pub id: i64,
    pub run_id: i64,
    /// The PR the draft's run belongs to.
    pub key: PrKey,
    pub kind: String,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub side: Option<String>,
    pub severity: Option<String>,
    pub confidence: Option<String>,
    pub original_body: String,
    /// `None` until you edit it, and again if an edit restores the
    /// original.
    pub edited_body: Option<String>,
    pub status: String,
    pub unanchored: bool,
    /// For a regenerated draft: the draft of the revised run it's based on,
    /// kept as it was if unchanged ("revised from #N" otherwise).
    pub based_on: Option<i64>,
    /// For an accepted comment that overlaps an existing thread, what to
    /// post there instead of a comment of its own.
    pub choice: Option<ThreadChoice>,
    /// The agent's private note on it, for you: never posted.
    pub note: Option<String>,
    /// Why the agent dropped it when asked to revise it, until you decide
    /// on it again.
    pub drop_reason: Option<String>,
    /// Why a resumed push review dismissed it as obsolete: `dismissed`
    /// until you restore it, or, accepted or edited, flagged until you
    /// clear it.
    pub obsolete: Option<String>,
    /// The PR was polled after this last changed: for a posted draft, after
    /// it was marked posted, so what it became is among the stored comments.
    pub polled_since: bool,
}

/// What an accepted draft that overlaps an existing review thread posts,
/// instead of a comment of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadChoice {
    /// A thumbs-up on `comment`, one of `thread`'s, and not the draft.
    React { thread: String, comment: String },
    /// The draft, as a reply in `thread`.
    Reply { thread: String },
}

impl ThreadChoice {
    /// The thread it's for.
    #[must_use]
    pub fn thread(&self) -> &str {
        match self {
            Self::React { thread, .. } | Self::Reply { thread } => thread,
        }
    }

    /// As the `thread_choice`, `thread_id` and `react_to` columns hold it.
    fn columns(&self) -> (&'static str, &str, Option<&str>) {
        match self {
            Self::React { thread, comment } => ("react", thread, Some(comment)),
            Self::Reply { thread } => ("reply", thread, None),
        }
    }

    /// From those columns; `None` for a draft posted on its own.
    fn from_columns(
        choice: Option<&str>,
        thread: Option<String>,
        comment: Option<String>,
    ) -> Option<Self> {
        match (choice, thread, comment) {
            (Some("react"), Some(thread), Some(comment)) => Some(Self::React { thread, comment }),
            (Some("reply"), Some(thread), _) => Some(Self::Reply { thread }),
            _ => None,
        }
    }
}

impl DraftRow {
    /// The body as it stands: your edit, or the agent's original.
    #[must_use]
    pub fn body(&self) -> &str {
        self.edited_body.as_deref().unwrap_or(&self.original_body)
    }
}

/// A review a submit sent to GitHub for a PR, until it's known to be
/// submitted or gone: the run it's from, the drafts in it, and where it
/// is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReview {
    pub run: i64,
    /// Each draft in it, with its body as posted.
    pub drafts: Vec<(i64, String)>,
    pub on_github: OnGithub,
}

/// Where a [`PendingReview`] is on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnGithub {
    /// Created pending, which nobody else sees until it's submitted.
    Pending { node_id: String, html_url: String },
    /// Sent in the one call that creates and submits it, whose answer
    /// hasn't come back: GitHub may have it or not.
    Sent(SentReview),
}

/// What a review sent in one call sent, to find it again on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentReview {
    pub commit_id: String,
    /// GitHub's name for its verdict, e.g. `APPROVE`.
    pub event: String,
    pub body: String,
    /// Its inline comments' bodies.
    pub comments: Vec<String>,
    /// An RFC 3339 time before it was sent: a review of yours submitted
    /// earlier isn't this one.
    pub after: String,
}

/// What you can decide about a draft. `stale` and `posted` are set by
/// `serve`, never directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftStatus {
    Pending,
    Accepted,
    Rejected,
}

impl DraftStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
        }
    }
}

/// A comment draft of a PR posted inline, as it went out, to tell the
/// thread it started from other threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedDraft {
    pub id: i64,
    pub run_id: i64,
    /// Its run's head, which its lines are lines of.
    pub head: String,
    pub path: String,
    pub line: u32,
    pub start_line: Option<u32>,
    pub side: Option<String>,
    /// What it was posted as: your edit, if you made one.
    pub body: String,
    /// The node id of the comment GitHub made of it, if that was recorded.
    pub comment: Option<String>,
}

/// Statuses you can still edit and decide on.
const DECIDABLE: &str = "('pending', 'accepted', 'rejected')";

const DRAFT_COLUMNS: &str = "r.repo, r.number, d.id, d.run_id, d.kind, d.path, d.line,
    d.start_line, d.side, d.severity, d.confidence, d.original_body, d.edited_body,
    d.status, d.unanchored, d.based_on, d.thread_choice, d.thread_id, d.react_to, d.note,
    d.drop_reason, d.obsolete,
    EXISTS (SELECT 1 FROM prs p WHERE p.repo = r.repo AND p.number = r.number
                                  AND p.updated_at > d.updated_at)";

fn draft_row(row: &Row<'_>) -> rusqlite::Result<DraftRow> {
    Ok(DraftRow {
        key: key_columns(row)?,
        id: row.get(2)?,
        run_id: row.get(3)?,
        kind: row.get(4)?,
        path: row.get(5)?,
        line: row.get(6)?,
        start_line: row.get(7)?,
        side: row.get(8)?,
        severity: row.get(9)?,
        confidence: row.get(10)?,
        original_body: row.get(11)?,
        edited_body: row.get(12)?,
        status: row.get(13)?,
        unanchored: row.get(14)?,
        based_on: row.get(15)?,
        choice: ThreadChoice::from_columns(
            row.get::<_, Option<String>>(16)?.as_deref(),
            row.get(17)?,
            row.get(18)?,
        ),
        note: row.get(19)?,
        drop_reason: row.get(20)?,
        obsolete: row.get(21)?,
        polled_since: row.get(22)?,
    })
}

impl Store {
    /// `None` if `key` isn't tracked.
    pub fn pr_page(&self, key: &PrKey) -> Result<Option<PrPage>> {
        Ok(self
            .conn
            .query_row(
                "SELECT title, body, url, author, head_sha, is_draft, archived, open, profile,
                        effort, head_ref, base_ref, commits, checks, review_requested, base_sha,
                        required_checks
                 FROM prs WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| {
                    Ok(PrPage {
                        key: key.clone(),
                        title: row.get(0)?,
                        body: row.get(1)?,
                        url: row.get(2)?,
                        author: row.get(3)?,
                        head_sha: row.get(4)?,
                        is_draft: row.get(5)?,
                        archived: row.get(6)?,
                        open: row.get(7)?,
                        profile: row.get(8)?,
                        effort: row
                            .get::<_, Option<String>>(9)?
                            .and_then(|e| e.parse().ok()),
                        head_ref: row.get(10)?,
                        base_ref: row.get(11)?,
                        commits: row.get(12)?,
                        checks: row.get(13)?,
                        review_requested: row.get(14)?,
                        base_sha: row.get(15)?,
                        required_checks: required_checks(row, 16)?,
                    })
                },
            )
            .optional()?)
    }

    /// Each person who has reviewed `key`, by their latest review that was
    /// submitted, newest first. Bots, the PR's author and pending reviews
    /// aren't counted, nor is an empty COMMENTED review, which is how a
    /// thread reply is stored.
    pub fn pr_reviewers(&self, key: &PrKey) -> Result<Vec<Reviewer>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT v.author, v.state FROM reviews v
             WHERE v.repo = ?1 AND v.number = ?2 AND NOT v.by_bot AND v.state != 'PENDING'
                   AND {not_author}
                   AND (v.state != 'COMMENTED'
                        OR trim(v.body, ' ' || char(9, 10, 13)) != '')
             ORDER BY v.submitted_at DESC, v.rowid DESC",
            not_author = crate::not_pr_author("v.author")
        ))?;
        let rows = stmt
            .query_map(params![key.repo.to_string(), key.number], |row| {
                Ok(Reviewer {
                    login: row.get(0)?,
                    state: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Newest first, so a person's first row is their latest.
        let mut seen = HashSet::new();
        Ok(rows
            .into_iter()
            .filter(|r| seen.insert(r.login.to_lowercase()))
            .collect())
    }

    /// `key`'s review runs, regenerations included, most recently queued
    /// first, as [`Store::owed_reviews`] orders them to pick the latest.
    pub fn review_runs(&self, key: &PrKey) -> Result<Vec<ReviewRun>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, status, error, suggested_verdict, head_sha, queued_at, finished_at,
                    source_run, instruction, draft_id,
                    (SELECT run_id FROM drafts WHERE drafts.id = runs.draft_id),
                    in_progress_comments, no_update, started_at, profile, procedure_check,
                    effort
             FROM runs
             WHERE repo = ?1 AND number = ?2 AND kind IN (?3, ?4)
             ORDER BY queued_at DESC, id DESC",
        )?;
        let runs = stmt
            .query_map(
                params![key.repo.to_string(), key.number, REVIEW, REGENERATE],
                |row| {
                    Ok(ReviewRun {
                        id: row.get(0)?,
                        status: row.get(1)?,
                        error: row.get(2)?,
                        suggested_verdict: row.get(3)?,
                        head_sha: row.get(4)?,
                        queued_at: row.get(5)?,
                        finished_at: row.get(6)?,
                        source_run: row.get(7)?,
                        instruction: row.get(8)?,
                        draft_id: row.get(9)?,
                        draft_run: row.get(10)?,
                        in_progress_comments: row.get(11)?,
                        no_update: row.get(12)?,
                        started_at: row.get(13)?,
                        profile: row.get(14)?,
                        // One this build can't read is shown as none.
                        procedure_check: row
                            .get::<_, Option<String>>(15)?
                            .and_then(|json| serde_json::from_str(&json).ok()),
                        effort: row
                            .get::<_, Option<String>>(16)?
                            .and_then(|e| e.parse().ok()),
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(runs)
    }

    /// Runs that ended after `after`, oldest first, at most `limit` rows
    /// scanned. Only those that ran and ended in `succeeded`, `failed` or
    /// `crashed` are returned, but the cursor passes cancelled and
    /// superseded ones too. With no `after`, nothing is returned and the
    /// cursor is the latest end of any run: a baseline to poll from.
    pub fn ended_runs(&self, after: Option<&EndCursor>, limit: u32) -> Result<Ended> {
        let Some(after) = after else {
            let cursor = self
                .conn
                .query_row(
                    "SELECT finished_at, id FROM runs WHERE finished_at IS NOT NULL
                     ORDER BY finished_at DESC, id DESC LIMIT 1",
                    [],
                    |row| {
                        Ok(EndCursor {
                            finished_at: row.get(0)?,
                            id: row.get(1)?,
                        })
                    },
                )
                .optional()?;
            return Ok(Ended {
                cursor,
                runs: Vec::new(),
            });
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT r.repo, r.number, r.id, r.kind, r.status, r.started_at IS NOT NULL,
                    r.no_update IS NOT NULL, r.finished_at,
                    (SELECT title FROM prs WHERE prs.repo = r.repo AND prs.number = r.number),
                    (SELECT count(*) FROM drafts d WHERE d.run_id = r.id AND d.status = 'pending')
             FROM runs r
             WHERE r.finished_at IS NOT NULL AND (r.finished_at, r.id) > (?1, ?2)
             ORDER BY r.finished_at, r.id
             LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![after.finished_at, after.id, limit])?;
        let mut cursor = after.clone();
        let mut runs = Vec::new();
        while let Some(row) = rows.next()? {
            let finished_at: String = row.get(7)?;
            let id = row.get(2)?;
            cursor = EndCursor {
                finished_at: finished_at.clone(),
                id,
            };
            let status: String = row.get(4)?;
            let ran: bool = row.get(5)?;
            if !ran || !matches!(status.as_str(), "succeeded" | "failed" | "crashed") {
                continue;
            }
            runs.push(EndedRun {
                id,
                key: key_columns(row)?,
                kind: row.get(3)?,
                status,
                title: row.get(8)?,
                pending_drafts: row.get(9)?,
                no_update: row.get(6)?,
                finished_at,
            });
        }
        Ok(Ended {
            cursor: Some(cursor),
            runs,
        })
    }

    /// A run's drafts, summary first, then as the agent wrote them.
    pub fn draft_rows(&self, run_id: i64) -> Result<Vec<DraftRow>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DRAFT_COLUMNS} FROM drafts d JOIN runs r ON r.id = d.run_id
             WHERE d.run_id = ?1 ORDER BY d.kind != 'summary', d.id"
        ))?;
        let drafts = stmt
            .query_map([run_id], draft_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(drafts)
    }

    pub fn draft_row(&self, id: i64) -> Result<Option<DraftRow>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {DRAFT_COLUMNS} FROM drafts d JOIN runs r ON r.id = d.run_id
                     WHERE d.id = ?1"
                ),
                [id],
                draft_row,
            )
            .optional()?)
    }

    /// Replaces a draft's body with your edit. An edit back to the original
    /// clears it. `false` if the draft doesn't exist or can no longer be
    /// edited, e.g. because it was posted.
    pub fn edit_draft(&self, id: i64, body: &str) -> Result<bool> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE drafts SET edited_body = nullif(?2, original_body), updated_at = {NOW}
                 WHERE id = ?1 AND status IN {DECIDABLE}"
            ),
            params![id, body],
        )?;
        Ok(changed == 1)
    }

    /// Accepts or rejects a draft, or puts it back to pending. Accepted
    /// this way, a comment is posted on its own, whatever thread choice it
    /// had. Either way, it forgets why the agent dropped it, if it did,
    /// and a dismissed one why the agent dismissed it. `false` if the
    /// draft doesn't exist or is stale or posted.
    pub fn set_draft_status(&self, id: i64, status: DraftStatus) -> Result<bool> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE drafts SET status = ?2, thread_choice = NULL, thread_id = NULL,
                     react_to = NULL, drop_reason = NULL,
                     obsolete = CASE WHEN status = 'dismissed' THEN NULL ELSE obsolete END,
                     updated_at = {NOW}
                 WHERE id = ?1 AND (status IN {DECIDABLE} OR status = 'dismissed')"
            ),
            params![id, status.as_str()],
        )?;
        Ok(changed == 1)
    }

    /// Accepts comment draft `id` to post as `choice` in an existing thread
    /// of its PR. `false` if the draft doesn't exist, isn't a comment,
    /// can't be decided, or `choice` names a thread of another PR, a
    /// comment of another thread, or one deleted on GitHub.
    pub fn choose_thread(&self, id: i64, choice: &ThreadChoice) -> Result<bool> {
        let (kind, thread, comment) = choice.columns();
        let changed = self.conn.execute(
            &format!(
                "UPDATE drafts SET status = 'accepted', thread_choice = ?2, thread_id = ?3,
                     react_to = ?4, drop_reason = NULL, updated_at = {NOW}
                 WHERE id = ?1 AND kind = 'comment' AND status IN {DECIDABLE}
                   AND EXISTS (
                       SELECT 1 FROM threads t JOIN runs r
                           ON r.repo = t.repo AND r.number = t.number
                       WHERE r.id = drafts.run_id AND t.thread_id = ?3
                         AND t.deleted_at IS NULL)
                   AND (?4 IS NULL OR EXISTS (
                       SELECT 1 FROM comments c JOIN runs r
                           ON r.repo = c.repo AND r.number = c.number
                       WHERE r.id = drafts.run_id AND c.thread_id = ?3 AND c.id = ?4
                         AND c.deleted_at IS NULL))"
            ),
            params![id, kind, thread, comment],
        )?;
        Ok(changed == 1)
    }

    /// Accepts every pending draft of `run` that the agent hasn't flagged
    /// obsolete, in one statement, and returns their ids. Each is accepted
    /// as its own Accept button would: a comment is posted on its own, so
    /// none gets a thread choice. Edits, notes and everything else about
    /// a draft stay as they are, and drafts in any other status are left.
    pub fn accept_pending(&self, run: i64) -> Result<Vec<i64>> {
        let mut statement = self.conn.prepare(&format!(
            "UPDATE drafts SET status = 'accepted', updated_at = {NOW}
             WHERE run_id = ?1 AND status = 'pending' AND obsolete IS NULL
             RETURNING id"
        ))?;
        let mut ids = statement
            .query_map([run], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        ids.sort_unstable();
        Ok(ids)
    }

    /// Puts back to pending those of `ids` that are drafts of `run`, still
    /// accepted, with no thread choice and not sent to GitHub, and returns
    /// the ids it changed: the way back from [`Store::accept_pending`],
    /// which can't reach a draft decided since, or posted. Edits stay.
    pub fn unaccept(&self, run: i64, ids: &[i64]) -> Result<Vec<i64>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; ids.len()].join(", ");
        let mut statement = self.conn.prepare(&format!(
            "UPDATE drafts SET status = 'pending', updated_at = {NOW}
             WHERE run_id = ?1 AND status = 'accepted' AND thread_choice IS NULL
               AND posted_comment IS NULL AND id IN ({marks})
             RETURNING id"
        ))?;
        let params = std::iter::once(run).chain(ids.iter().copied());
        let mut changed = statement
            .query_map(rusqlite::params_from_iter(params), |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        changed.sort_unstable();
        Ok(changed)
    }

    /// Clears the flag saying the agent thinks draft `id` obsolete, on
    /// one it didn't set aside as `dismissed`. `false` if it has none, or
    /// is posted.
    pub fn clear_obsolete(&self, id: i64) -> Result<bool> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE drafts SET obsolete = NULL, updated_at = {NOW}
                 WHERE id = ?1 AND obsolete IS NOT NULL AND status IN {DECIDABLE}"
            ),
            [id],
        )?;
        Ok(changed == 1)
    }

    /// Marks drafts posted, once GitHub has them: whatever their status,
    /// since one decided on again while it was being posted was still sent.
    pub fn mark_posted(&mut self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for id in ids {
            tx.execute(
                &format!(
                    "UPDATE drafts SET status = 'posted', updated_at = {NOW}
                     WHERE id = ?1 AND status <> 'posted'"
                ),
                [id],
            )?;
        }
        tx.commit().wrap_err("marking drafts posted")
    }

    /// Records the comment GitHub made of each posted draft, as `(draft,
    /// comment node id)`: whatever its status, so one GitHub took that
    /// couldn't be marked posted has it once it is.
    pub fn record_posted_comments(&mut self, comments: &[(i64, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (id, comment) in comments {
            tx.execute(
                "UPDATE drafts SET posted_comment = ?2 WHERE id = ?1",
                params![id, comment],
            )?;
        }
        tx.commit().wrap_err("recording posted comments")
    }

    /// `key`'s comment drafts posted inline, of all its runs: not those
    /// posted in the review body or in an existing thread. One that chose a
    /// thread while its request was out went inline, as its recorded
    /// comment says.
    pub fn posted_drafts(&self, key: &PrKey) -> Result<Vec<PostedDraft>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT d.id, d.run_id, r.head_sha, d.path, d.line, d.start_line, d.side,
                    coalesce(d.edited_body, d.original_body), d.posted_comment
             FROM drafts d JOIN runs r ON r.id = d.run_id
             WHERE r.repo = ?1 AND r.number = ?2 AND d.kind = 'comment'
               AND d.status = 'posted' AND NOT d.unanchored
               AND (d.thread_choice IS NULL OR d.posted_comment IS NOT NULL)
               AND d.path IS NOT NULL AND d.line IS NOT NULL
             ORDER BY d.id",
        )?;
        let drafts = stmt
            .query_map(params![key.repo.to_string(), key.number], |row| {
                Ok(PostedDraft {
                    id: row.get(0)?,
                    run_id: row.get(1)?,
                    head: row.get(2)?,
                    path: row.get(3)?,
                    line: row.get(4)?,
                    start_line: row.get(5)?,
                    side: row.get(6)?,
                    body: row.get(7)?,
                    comment: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(drafts)
    }

    /// Records that `key` has `review` pending on GitHub, replacing any
    /// earlier record.
    pub fn record_pending_review(&self, key: &PrKey, review: &PendingReview) -> Result<()> {
        let (node_id, html_url, sent) = match &review.on_github {
            OnGithub::Pending { node_id, html_url } => (node_id.as_str(), html_url.as_str(), None),
            OnGithub::Sent(sent) => {
                let json = serde_json::json!({
                    "commit_id": sent.commit_id,
                    "event": sent.event,
                    "body": sent.body,
                    "comments": sent.comments,
                    "after": sent.after,
                });
                ("", "", Some(json.to_string()))
            }
        };
        self.conn.execute(
            "INSERT INTO pending_reviews (repo, number, run_id, node_id, html_url, drafts, sent)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (repo, number) DO UPDATE SET run_id = excluded.run_id,
                 node_id = excluded.node_id, html_url = excluded.html_url,
                 drafts = excluded.drafts, sent = excluded.sent",
            params![
                key.repo.to_string(),
                key.number,
                review.run,
                node_id,
                html_url,
                serde_json::to_string(&review.drafts)?,
                sent,
            ],
        )?;
        Ok(())
    }

    /// The review recorded as pending on GitHub for `key`, if any.
    pub fn pending_review(&self, key: &PrKey) -> Result<Option<PendingReview>> {
        let row = self
            .conn
            .query_row(
                "SELECT run_id, node_id, html_url, drafts, sent FROM pending_reviews
                 WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(run, node_id, html_url, drafts, sent)| {
            let on_github = match sent {
                None => OnGithub::Pending { node_id, html_url },
                Some(sent) => OnGithub::Sent(sent_review(&sent)?),
            };
            Ok(PendingReview {
                run,
                drafts: serde_json::from_str(&drafts)
                    .wrap_err("reading a pending review's drafts")?,
                on_github,
            })
        })
        .transpose()
    }

    /// Forgets `key`'s pending review: it was submitted or deleted, or
    /// GitHub answered the call that sent it. The last poll's copy of it,
    /// if the poll saw it pending, goes too, so it isn't taken for yours.
    pub fn clear_pending_review(&self, key: &PrKey) -> Result<()> {
        let repo = key.repo.to_string();
        // First, while the pending review still says which it was.
        self.conn.execute(
            "DELETE FROM in_progress_reviews
             WHERE repo = ?1 AND number = ?2 AND review_id IN (
                 SELECT node_id FROM pending_reviews WHERE repo = ?1 AND number = ?2)",
            params![repo, key.number],
        )?;
        self.conn.execute(
            "DELETE FROM pending_reviews WHERE repo = ?1 AND number = ?2",
            params![repo, key.number],
        )?;
        Ok(())
    }

    /// Records that you opened `key`'s page just now. Does nothing if the
    /// PR isn't tracked.
    pub fn record_view(&self, key: &PrKey) -> Result<()> {
        self.conn.execute(
            &format!(
                "INSERT INTO views (repo, number, viewed_at)
                 SELECT repo, number, {NOW} FROM prs WHERE repo = ?1 AND number = ?2
                 ON CONFLICT (repo, number) DO UPDATE SET viewed_at = excluded.viewed_at"
            ),
            params![key.repo.to_string(), key.number],
        )?;
        Ok(())
    }

    /// PRs with a review that finished since you last opened their page,
    /// or that you've never opened.
    pub fn unseen(&self) -> Result<HashSet<PrKey>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT r.repo, r.number FROM runs r
             LEFT JOIN views v ON v.repo = r.repo AND v.number = r.number
             WHERE r.status = 'succeeded'
             GROUP BY r.repo, r.number
             HAVING max(r.finished_at) > coalesce(max(v.viewed_at), '')",
        )?;
        let unseen = stmt
            .query_map([], key_columns)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(unseen)
    }
}

/// Reads what a review sent in one call sent, as `record_pending_review`
/// wrote it.
fn sent_review(json: &str) -> Result<SentReview> {
    let value: serde_json::Value = serde_json::from_str(json).wrap_err("reading a sent review")?;
    let field = |name: &str| {
        value[name]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| color_eyre::eyre::eyre!("a sent review has no `{name}`"))
    };
    Ok(SentReview {
        commit_id: field("commit_id")?,
        event: field("event")?,
        body: field("body")?,
        comments: serde_json::from_value(value["comments"].clone())
            .wrap_err("reading a sent review's comments")?,
        after: field("after")?,
    })
}

#[cfg(test)]
mod tests {
    use sanic_core::pr::BodyState;
    use sanic_core::{
        pr::{Comment, Placement, PrSnapshot, Thread},
        repo::RepoName,
        run::{
            Confidence, DraftComment, InlineComment, ReviewRequest, ReviewResult, ReviewTrigger,
            Severity, Side, Verdict,
        },
    };

    use super::*;

    fn key() -> PrKey {
        PrKey {
            repo: RepoName::new("org", "repo"),
            number: 7,
        }
    }

    fn snapshot() -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: key(),
            title: "Add thing".into(),
            body: "Adds the thing.".into(),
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
        }
    }

    fn result() -> ReviewResult {
        ReviewResult {
            summary: "Looks fine.".into(),
            summary_note: None,
            verdict: Verdict::RequestChanges,
            comments: vec![DraftComment {
                comment: InlineComment {
                    path: "src/lib.rs".into(),
                    line: 4,
                    start_line: None,
                    side: Side::Right,
                    body: "off by one?".into(),
                    severity: Severity::Major,
                    confidence: Confidence::High,
                    note: None,
                },
                unanchored: false,
            }],
            session_id: None,
            transcript_path: "t".into(),
            resumed_from: None,
        }
    }

    /// A store with one tracked PR and one finished review of it.
    fn reviewed() -> (Store, i64) {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let run = store
            .queue_review(&ReviewRequest {
                key: key(),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "h1".into(),
                base_sha: "b1".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap();
        store.claim_run(run.id).unwrap();
        store.finish_review(run.id, &result()).unwrap();
        (store, run.id)
    }

    #[test]
    fn a_pr_page_has_its_runs_and_drafts() {
        let (store, run) = reviewed();
        let page = store.pr_page(&key()).unwrap().unwrap();
        assert_eq!(page.title, "Add thing");
        assert_eq!(page.head_sha, "h1");
        let mut other = key();
        other.number = 8;
        assert_eq!(store.pr_page(&other).unwrap(), None);

        let runs = store.review_runs(&key()).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, run);
        assert_eq!(
            runs[0].suggested_verdict.as_deref(),
            Some("request_changes")
        );

        let drafts = store.draft_rows(run).unwrap();
        let kinds: Vec<_> = drafts.iter().map(|d| d.kind.as_str()).collect();
        assert_eq!(kinds, ["summary", "comment"]);
        assert_eq!(drafts[1].key, key());
        assert_eq!(drafts[1].confidence.as_deref(), Some("high"));
        assert_eq!(
            store.draft_row(drafts[1].id).unwrap().as_ref(),
            Some(&drafts[1])
        );
    }

    #[test]
    fn edits_keep_the_original_and_can_restore_it() {
        let (store, run) = reviewed();
        let id = store.draft_rows(run).unwrap()[1].id;
        assert!(store.edit_draft(id, "off by one").unwrap());
        let draft = store.draft_row(id).unwrap().unwrap();
        assert_eq!(draft.body(), "off by one");
        assert_eq!(draft.original_body, "off by one?");

        assert!(store.edit_draft(id, "off by one?").unwrap());
        assert_eq!(store.draft_row(id).unwrap().unwrap().edited_body, None);
        assert!(!store.edit_draft(9999, "x").unwrap());
    }

    #[test]
    fn posted_drafts_are_final() {
        let (mut store, run) = reviewed();
        let [summary, comment] = [0, 1].map(|i| store.draft_rows(run).unwrap()[i].id);
        assert!(
            store
                .set_draft_status(comment, DraftStatus::Accepted)
                .unwrap()
        );
        assert!(
            store
                .set_draft_status(summary, DraftStatus::Rejected)
                .unwrap()
        );
        store.mark_posted(&[comment]).unwrap();

        let status = |id| store.draft_row(id).unwrap().unwrap().status;
        assert_eq!(status(summary), "rejected");
        assert_eq!(status(comment), "posted");
        assert!(
            !store
                .set_draft_status(comment, DraftStatus::Pending)
                .unwrap()
        );
        assert!(!store.edit_draft(comment, "changed").unwrap());
        assert!(
            store
                .set_draft_status(summary, DraftStatus::Pending)
                .unwrap()
        );
    }

    #[test]
    fn posted_drafts_are_the_inline_ones_with_their_comments() {
        let (mut store, run) = reviewed();
        let mut snap = snapshot();
        snap.threads = vec![Thread {
            id: "t1".into(),
            path: Some("src/lib.rs".into()),
            line: Some(4),
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![Comment {
                id: "c1".into(),
                author: "bob".into(),
                body: "hm".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                url: None,
                by_bot: false,
                reacted_at: None,
                published_at: None,
                reactions: vec![],
                edited_at: None,
                body_state: BodyState::Current,
            }],
            first_id: None,
            complete: false,
        }];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let id = store.draft_rows(run).unwrap()[1].id;
        let posted = |store: &Store| {
            store
                .posted_drafts(&key())
                .unwrap()
                .into_iter()
                .map(|d| (d.id, d.head, d.body, d.comment))
                .collect::<Vec<_>>()
        };
        // Recorded before it's marked, as when marking failed.
        store
            .record_posted_comments(&[(id, "PRRC_1".into())])
            .unwrap();
        assert!(posted(&store).is_empty());
        // A thread chosen while its request was out: it went inline.
        let reply = ThreadChoice::Reply {
            thread: "t1".into(),
        };
        assert!(store.choose_thread(id, &reply).unwrap());
        store.mark_posted(&[id]).unwrap();
        let expected = (
            id,
            String::from("h1"),
            String::from("off by one?"),
            Some(String::from("PRRC_1")),
        );
        assert_eq!(posted(&store), [expected]);
    }

    #[test]
    fn a_draft_decided_on_again_while_it_was_posted_is_marked_posted() {
        let (mut store, run) = reviewed();
        let id = store.draft_rows(run).unwrap()[1].id;
        assert!(store.set_draft_status(id, DraftStatus::Accepted).unwrap());
        // Rejected after GitHub took it, as while a submit awaits GitHub.
        assert!(store.set_draft_status(id, DraftStatus::Rejected).unwrap());
        store.mark_posted(&[id]).unwrap();
        assert_eq!(store.draft_row(id).unwrap().unwrap().status, "posted");
    }

    #[test]
    fn a_thread_choice_accepts_the_draft_for_a_thread_of_its_pr() {
        let (mut store, run) = reviewed();
        let comment = |id: &str| Comment {
            id: id.into(),
            author: "bob".into(),
            body: "hm".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        };
        let thread = |id: &str, comments| Thread {
            id: id.into(),
            path: Some("src/lib.rs".into()),
            line: Some(4),
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments,
            first_id: None,
            complete: false,
        };
        let mut snap = snapshot();
        snap.threads = vec![
            thread("t1", vec![comment("c1"), comment("c2")]),
            thread("t2", vec![comment("c3")]),
        ];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let [summary, id] = [0, 1].map(|i| store.draft_rows(run).unwrap()[i].id);
        let choice = |id| store.draft_row(id).unwrap().unwrap().choice;

        let react = ThreadChoice::React {
            thread: "t1".into(),
            comment: "c2".into(),
        };
        assert!(store.choose_thread(id, &react).unwrap());
        assert_eq!(store.draft_row(id).unwrap().unwrap().status, "accepted");
        assert_eq!(choice(id), Some(react.clone()));
        let reply = ThreadChoice::Reply {
            thread: "t2".into(),
        };
        assert!(store.choose_thread(id, &reply).unwrap());
        assert_eq!(choice(id), Some(reply.clone()));

        // A comment of another thread, a thread of no PR's, a summary.
        for wrong in [
            ThreadChoice::React {
                thread: "t2".into(),
                comment: "c1".into(),
            },
            ThreadChoice::Reply {
                thread: "elsewhere".into(),
            },
        ] {
            assert!(!store.choose_thread(id, &wrong).unwrap(), "{wrong:?}");
        }
        assert!(!store.choose_thread(summary, &reply).unwrap());
        assert_eq!(choice(id), Some(reply.clone()));

        // Accepting it plainly posts it on its own; undoing forgets.
        assert!(store.set_draft_status(id, DraftStatus::Accepted).unwrap());
        assert_eq!(choice(id), None);
        assert!(store.choose_thread(id, &reply).unwrap());
        assert!(store.set_draft_status(id, DraftStatus::Pending).unwrap());
        assert_eq!(choice(id), None);

        // Deleted on GitHub since the page was drawn: t2, and c2 of t1.
        snap.threads = vec![thread("t1", vec![comment("c1")])];
        snap.threads[0].complete = true;
        snap.threads_complete = true;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(!store.choose_thread(id, &reply).unwrap());
        assert!(!store.choose_thread(id, &react).unwrap());
        let still = ThreadChoice::React {
            thread: "t1".into(),
            comment: "c1".into(),
        };
        assert!(store.choose_thread(id, &still).unwrap());
        let reply = ThreadChoice::Reply {
            thread: "t1".into(),
        };
        assert!(store.choose_thread(id, &reply).unwrap());

        // Posted, it's final.
        store.mark_posted(&[id]).unwrap();
        assert!(!store.choose_thread(id, &reply).unwrap());
    }

    fn second_run(store: &mut Store) -> i64 {
        let run = store
            .queue_review(&ReviewRequest {
                key: key(),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "h2".into(),
                base_sha: "b1".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap();
        store.claim_run(run.id).unwrap();
        store.finish_review(run.id, &result()).unwrap();
        run.id
    }

    fn status(store: &Store, id: i64) -> String {
        store.draft_row(id).unwrap().unwrap().status
    }

    #[test]
    fn accept_pending_accepts_only_the_runs_pending_unflagged_drafts() {
        let (mut store, run) = reviewed();
        let other = second_run(&mut store);
        let [summary, comment] = [0, 1].map(|i| store.draft_rows(run).unwrap()[i].id);
        let elsewhere = store.draft_rows(other).unwrap()[1].id;
        assert!(store.edit_draft(comment, "my wording").unwrap());

        assert_eq!(store.accept_pending(run).unwrap(), [summary, comment]);
        assert_eq!(status(&store, summary), "accepted");
        let accepted = store.draft_row(comment).unwrap().unwrap();
        assert_eq!(accepted.status, "accepted");
        assert_eq!(accepted.edited_body.as_deref(), Some("my wording"));
        assert_eq!(accepted.choice, None);
        assert_eq!(status(&store, elsewhere), "pending");

        // Nothing is pending now, and a rejected draft stays rejected.
        assert!(store.accept_pending(run).unwrap().is_empty());
        assert!(
            store
                .set_draft_status(comment, DraftStatus::Rejected)
                .unwrap()
        );
        assert!(store.accept_pending(run).unwrap().is_empty());
        assert_eq!(status(&store, comment), "rejected");
    }

    #[test]
    fn accept_pending_leaves_a_draft_the_agent_flagged_obsolete() {
        let (store, run) = reviewed();
        let [summary, comment] = [0, 1].map(|i| store.draft_rows(run).unwrap()[i].id);
        store
            .conn
            .execute(
                "UPDATE drafts SET obsolete = 'fixed upstream' WHERE id = ?1",
                [comment],
            )
            .unwrap();
        assert_eq!(store.accept_pending(run).unwrap(), [summary]);
        assert_eq!(status(&store, comment), "pending");
    }

    #[test]
    fn unaccept_puts_back_only_what_accept_pending_could_have_accepted() {
        let (mut store, run) = reviewed();
        let other = second_run(&mut store);
        let [summary, comment] = [0, 1].map(|i| store.draft_rows(run).unwrap()[i].id);
        let elsewhere = store.draft_rows(other).unwrap()[1].id;
        assert!(store.unaccept(run, &[]).unwrap().is_empty());
        let ids = store.accept_pending(run).unwrap();
        assert!(store.accept_pending(other).unwrap().contains(&elsewhere));

        // Another run's draft is ignored; so is one given a thread choice.
        let reply = ThreadChoice::Reply {
            thread: "t1".into(),
        };
        let mut snap = snapshot();
        snap.threads = vec![Thread {
            id: "t1".into(),
            path: Some("src/lib.rs".into()),
            line: Some(4),
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![],
            first_id: None,
            complete: false,
        }];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(store.choose_thread(comment, &reply).unwrap());
        assert_eq!(
            store.unaccept(run, &[summary, comment, elsewhere]).unwrap(),
            [summary]
        );
        assert_eq!(status(&store, elsewhere), "accepted");
        assert_eq!(status(&store, comment), "accepted");

        // A posted draft stays posted.
        store.mark_posted(&[comment]).unwrap();
        assert!(store.unaccept(run, &ids).unwrap().is_empty());
        assert_eq!(status(&store, comment), "posted");
    }

    #[test]
    fn unaccept_keeps_a_draft_that_is_on_its_way_to_github() {
        let (mut store, run) = reviewed();
        let comment = store.draft_rows(run).unwrap()[1].id;
        store.accept_pending(run).unwrap();
        store
            .record_posted_comments(&[(comment, "PRRC_1".into())])
            .unwrap();
        assert!(store.unaccept(run, &[comment]).unwrap().is_empty());
        assert_eq!(status(&store, comment), "accepted");
    }

    #[test]
    fn a_pending_review_is_recorded_for_its_pr_until_cleared() {
        let (store, run) = reviewed();
        assert_eq!(store.pending_review(&key()).unwrap(), None);
        let pending = PendingReview {
            run,
            drafts: vec![(3, "Looks fine.".into()), (4, "off by one?".into())],
            on_github: OnGithub::Pending {
                node_id: "PRR_1".into(),
                html_url: "https://github.com/org/repo/pull/7#pullrequestreview-1".into(),
            },
        };
        store.record_pending_review(&key(), &pending).unwrap();
        assert_eq!(store.pending_review(&key()).unwrap(), Some(pending));
        let mut other = key();
        other.number = 8;
        assert_eq!(store.pending_review(&other).unwrap(), None);
        store.clear_pending_review(&key()).unwrap();
        assert_eq!(store.pending_review(&key()).unwrap(), None);

        // One sent in a single call is recorded by what it sent, in place
        // of an earlier record.
        let sent = PendingReview {
            run,
            drafts: vec![(3, "Looks fine.".into())],
            on_github: OnGithub::Sent(SentReview {
                commit_id: "head7".into(),
                event: "APPROVE".into(),
                body: "Looks fine.".into(),
                comments: vec!["off by one?".into()],
                after: "2026-09-24T16:00:00Z".into(),
            }),
        };
        store.record_pending_review(&key(), &sent).unwrap();
        assert_eq!(store.pending_review(&key()).unwrap(), Some(sent));
    }

    #[test]
    fn a_pr_is_unseen_until_viewed_after_its_latest_review() {
        let (store, run) = reviewed();
        assert_eq!(store.unseen().unwrap(), HashSet::from([key()]));
        store.record_view(&key()).unwrap();
        assert!(store.unseen().unwrap().is_empty());

        // A later review makes it unseen again.
        store
            .conn
            .execute(
                "UPDATE runs SET finished_at = '9999-01-01T00:00:00.000Z' WHERE id = ?1",
                [run],
            )
            .unwrap();
        assert_eq!(store.unseen().unwrap(), HashSet::from([key()]));

        // Viewing an untracked PR records nothing.
        let mut other = key();
        other.number = 8;
        store.record_view(&other).unwrap();
    }

    /// Queues a review of the PR at `head` and puts it in the state a run
    /// of that status is left in, ending at `finished_at`.
    fn run_ended(
        store: &mut Store,
        head: &str,
        status: &str,
        started: bool,
        finished_at: Option<&str>,
    ) -> i64 {
        let run = store
            .queue_review(&ReviewRequest {
                key: key(),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: head.into(),
                base_sha: "b1".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE runs SET status = ?2, finished_at = ?4,
                     started_at = CASE WHEN ?3 THEN '2019-12-31T00:00:00.000Z' END
                 WHERE id = ?1",
                params![run.id, status, started, finished_at],
            )
            .unwrap();
        run.id
    }

    fn at(finished_at: &str, id: i64) -> EndCursor {
        EndCursor {
            finished_at: finished_at.into(),
            id,
        }
    }

    const START: &str = "2020-01-01T00:00:00.000Z";

    fn set_end(store: &Store, run: i64, finished_at: &str) {
        store
            .conn
            .execute(
                "UPDATE runs SET finished_at = ?2 WHERE id = ?1",
                params![run, finished_at],
            )
            .unwrap();
    }

    #[test]
    fn ended_runs_baseline_is_the_latest_end_of_any_status() {
        let mut store = Store::open_in_memory().unwrap();
        assert_eq!(
            store.ended_runs(None, 10).unwrap(),
            Ended {
                cursor: None,
                runs: vec![]
            }
        );
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let first = run_ended(&mut store, "h1", "succeeded", true, Some(START));
        let cancelled = run_ended(
            &mut store,
            "h2",
            "cancelled",
            false,
            Some("2020-01-02T00:00:00.000Z"),
        );
        // Queued and running runs have no end.
        run_ended(&mut store, "h3", "queued", false, None);
        let ended = store.ended_runs(None, 10).unwrap();
        assert!(ended.runs.is_empty());
        assert_eq!(
            ended.cursor,
            Some(at("2020-01-02T00:00:00.000Z", cancelled))
        );
        assert_ne!(ended.cursor, Some(at(START, first)));
    }

    #[test]
    fn ended_runs_reports_only_runs_that_ran_and_ended() {
        let (mut store, reviewed) = reviewed();
        set_end(&store, reviewed, "2020-01-01T00:00:01.000Z");
        store
            .conn
            .execute(
                "UPDATE runs SET no_update = 'Only a rebase.' WHERE id = ?1",
                [reviewed],
            )
            .unwrap();
        let failed = run_ended(
            &mut store,
            "h2",
            "failed",
            true,
            Some("2020-01-01T00:00:02.000Z"),
        );
        let crashed = run_ended(
            &mut store,
            "h3",
            "crashed",
            true,
            Some("2020-01-01T00:00:03.000Z"),
        );
        run_ended(
            &mut store,
            "h4",
            "cancelled",
            true,
            Some("2020-01-01T00:00:04.000Z"),
        );
        run_ended(
            &mut store,
            "h5",
            "superseded",
            false,
            Some("2020-01-01T00:00:05.000Z"),
        );
        // Failed while still queued, as `recover_runs` fails a regeneration.
        run_ended(
            &mut store,
            "h6",
            "failed",
            false,
            Some("2020-01-01T00:00:06.000Z"),
        );
        let last = run_ended(
            &mut store,
            "h7",
            "cancelled",
            false,
            Some("2020-01-01T00:00:07.000Z"),
        );
        run_ended(&mut store, "h8", "running", true, None);
        run_ended(&mut store, "h9", "queued", false, None);

        let ended = store.ended_runs(Some(&at(START, 0)), 100).unwrap();
        let seen: Vec<_> = ended
            .runs
            .iter()
            .map(|r| (r.id, r.status.as_str(), r.pending_drafts, r.no_update))
            .collect();
        assert_eq!(
            seen,
            [
                (reviewed, "succeeded", 2, true),
                (failed, "failed", 0, false),
                (crashed, "crashed", 0, false)
            ]
        );
        assert_eq!(ended.runs[0].key, key());
        assert_eq!(ended.runs[0].kind, "review");
        assert_eq!(ended.runs[0].title.as_deref(), Some("Add thing"));
        assert_eq!(ended.cursor, Some(at("2020-01-01T00:00:07.000Z", last)));
        // The cursor is past everything, so there's nothing more.
        let again = store.ended_runs(ended.cursor.as_ref(), 100).unwrap();
        assert_eq!(
            again,
            Ended {
                cursor: ended.cursor,
                runs: vec![]
            }
        );
    }

    #[test]
    fn ended_runs_pages_by_limit_without_gaps_or_repeats() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        let mut expected = Vec::new();
        for (i, (status, finished_at)) in [
            ("succeeded", "2020-01-01T00:00:01.000Z"),
            ("succeeded", "2020-01-01T00:00:02.000Z"),
            // The same instant as the one before: the id breaks the tie.
            ("failed", "2020-01-01T00:00:02.000Z"),
            ("cancelled", "2020-01-01T00:00:03.000Z"),
            ("cancelled", "2020-01-01T00:00:03.500Z"),
            ("crashed", "2020-01-01T00:00:04.000Z"),
            ("succeeded", "2020-01-01T00:00:05.000Z"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = run_ended(
                &mut store,
                &format!("h{i}"),
                status,
                true,
                Some(finished_at),
            );
            if status != "cancelled" {
                expected.push(id);
            }
        }
        let mut cursor = at(START, 0);
        let mut got = Vec::new();
        let mut polls = 0;
        loop {
            let ended = store.ended_runs(Some(&cursor), 2).unwrap();
            let next = ended.cursor.unwrap();
            got.extend(ended.runs.iter().map(|r| r.id));
            polls += 1;
            if next == cursor {
                break;
            }
            cursor = next;
        }
        assert_eq!(got, expected);
        // Seven rows at two a poll, and the poll that finds nothing.
        assert_eq!(polls, 5);
    }

    #[test]
    fn ended_runs_reports_a_requeued_run_again_when_it_ends_again() {
        let (store, run) = reviewed();
        set_end(&store, run, START);
        let first = store.ended_runs(Some(&at(START, 0)), 10).unwrap();
        assert_eq!(first.runs.len(), 1);
        let cursor = first.cursor.unwrap();
        assert!(store.ended_runs(Some(&cursor), 10).unwrap().runs.is_empty());

        // Interrupted and run again: it ends again, later.
        store.requeue_run(run).unwrap();
        assert!(store.ended_runs(Some(&cursor), 10).unwrap().runs.is_empty());
        store.claim_run(run).unwrap();
        store.fail_run(run, "boom").unwrap();
        let second = store.ended_runs(Some(&cursor), 10).unwrap();
        let seen: Vec<_> = second
            .runs
            .iter()
            .map(|r| (r.id, r.status.as_str()))
            .collect();
        assert_eq!(seen, [(run, "failed")]);
        assert!(second.runs[0].finished_at > first.runs[0].finished_at);
        let cursor = second.cursor.unwrap();
        assert!(store.ended_runs(Some(&cursor), 10).unwrap().runs.is_empty());
    }
}
