//! SQLite schema, migrations and queries.

mod bodies;
mod chats;
mod dashboard;
mod group_requests;
mod hold;
mod labels;
mod overview;
mod pinned;
mod posted;
mod references;
mod roundup;
mod runs;

use std::{collections::HashSet, path::Path, time::Duration};

use color_eyre::{
    Section,
    eyre::{Result, WrapErr, eyre},
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use sanic_core::{
    authors::TeamMembers,
    clock::WindowChoice,
    config::Effort,
    pr::{CONVERSATION_THREAD, ClosedAs, Comment, PrKey, PrSnapshot, TeamRef, is_login},
    run::Side,
    stack::StackPlace,
    state::{PrState, RequiredChecks, ReviewFact, StateFacts, approved_at},
    trigger::{Known, Trigger},
};

/// Applied in order; a database's `user_version` is how many have run.
/// Never edit a released migration, only append.
const MIGRATIONS: &[&str] = &[
    include_str!("migrations/0001_initial.sql"),
    include_str!("migrations/0002_runs_drafts.sql"),
    include_str!("migrations/0003_pr_body.sql"),
    include_str!("migrations/0004_pr_open.sql"),
    include_str!("migrations/0005_pr_archived.sql"),
    include_str!("migrations/0006_pr_github_updated_at.sql"),
    include_str!("migrations/0007_start_requests.sql"),
    include_str!("migrations/0008_views.sql"),
    include_str!("migrations/0009_closed_prs.sql"),
    include_str!("migrations/0010_review_commit.sql"),
    include_str!("migrations/0011_pr_state.sql"),
    include_str!("migrations/0012_regenerate.sql"),
    include_str!("migrations/0013_draft_based_on.sql"),
    include_str!("migrations/0014_pr_reviewer.sql"),
    include_str!("migrations/0015_thread_placement.sql"),
    include_str!("migrations/0016_draft_thread_choice.sql"),
    include_str!("migrations/0017_reactions.sql"),
    include_str!("migrations/0018_sent_reviews.sql"),
    include_str!("migrations/0019_draft_note.sql"),
    include_str!("migrations/0020_draft_revision.sql"),
    include_str!("migrations/0021_in_progress_reviews.sql"),
    include_str!("migrations/0022_draft_posted_comment.sql"),
    include_str!("migrations/0023_run_resume.sql"),
    include_str!("migrations/0024_draft_obsolete.sql"),
    include_str!("migrations/0025_run_queue.sql"),
    include_str!("migrations/0026_thread_diff_hunk.sql"),
    include_str!("migrations/0027_claude_hold.sql"),
    include_str!("migrations/0028_run_by_hand.sql"),
    include_str!("migrations/0029_run_effort.sql"),
    include_str!("migrations/0030_pr_effort.sql"),
    include_str!("migrations/0031_procedure_check.sql"),
    include_str!("migrations/0032_run_hand_started.sql"),
    include_str!("migrations/0033_pr_asked_at.sql"),
    include_str!("migrations/0034_pr_refs.sql"),
    include_str!("migrations/0035_pr_pinned.sql"),
    include_str!("migrations/0036_pr_closed_as.sql"),
    include_str!("migrations/0037_pr_stack.sql"),
    include_str!("migrations/0038_labels.sql"),
    include_str!("migrations/0039_run_start_after_check.sql"),
    include_str!("migrations/0040_pr_partial.sql"),
    include_str!("migrations/0041_label_kind.sql"),
    include_str!("migrations/0042_group_requests.sql"),
    include_str!("migrations/0043_one_group_per_pr.sql"),
    include_str!("migrations/0044_pr_last_push.sql"),
    include_str!("migrations/0045_deleted_comments.sql"),
    include_str!("migrations/0046_comment_bodies.sql"),
    include_str!("migrations/0047_body_not_found.sql"),
    include_str!("migrations/0048_edit_times_always_kept.sql"),
    include_str!("migrations/0049_run_by_hand_live.sql"),
    include_str!("migrations/0050_references.sql"),
    include_str!("migrations/0051_repo_visibility.sql"),
    include_str!("migrations/0052_run_checkouts.sql"),
    include_str!("migrations/0053_run_checkouts_pr.sql"),
    include_str!("migrations/0054_run_searches.sql"),
    include_str!("migrations/0055_run_checkouts_given_back.sql"),
    include_str!("migrations/0056_run_checkouts_landed.sql"),
    include_str!("migrations/0057_chats.sql"),
    include_str!("migrations/0058_run_context.sql"),
    include_str!("migrations/0059_claude_beneath.sql"),
    include_str!("migrations/0060_run_recheck.sql"),
    include_str!("migrations/0061_run_downloads.sql"),
    include_str!("migrations/0062_run_downloads_crate.sql"),
    include_str!("migrations/0063_run_packages.sql"),
    include_str!("migrations/0064_data_tools.sql"),
    include_str!("migrations/0065_required_checks.sql"),
    include_str!("migrations/0066_comment_published.sql"),
    include_str!("migrations/0067_pr_listed_author.sql"),
];

/// How long a write waits for another connection's write to finish.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')";

pub use bodies::{
    BodyAnswer, BodyWait, HunkAnswer, MAX_BODY_TRIES, RetryAfter, WantedBody, WantedHunk,
};
pub use chats::{Asker, OpenChat};
pub use dashboard::{
    DraftRow, DraftStatus, EndCursor, Ended, EndedRun, OnGithub, PendingReview, PostedDraft,
    PrPage, ReviewRun, Reviewer, SentReview, ThreadChoice,
};
pub use group_requests::{GROUP_REQUEST_TAKE, GroupRequest, GroupRequestState};
pub use hold::{MergesInto, Release};
pub use labels::{
    AddUndo, AddUndone, Cleared, ClosedWhy, Label, LabelId, LabelKind, LabelPin, LabelPins,
    LabelWas, MAX_LABEL_PINNED, MAX_MINE_PINNED, Member, MemberRow, Membership, Merged, MineAdd,
    MineAdded, MineImport, MovedPr, Progress, ReadPr, Removal, Renamed, Restored, Reused,
    StackLeft, StackRow, StackToAdd, UndoneAdd, is_approved, progress,
};
pub use overview::{
    Activity, ActivityKind, Decided, Described, HeadRuns, LatestRun, MyPr, OpenHead, OwedReview,
    RowFacts, RunTimes, Unqueued,
};
pub use pinned::{MAX_PINNED, Pinned};
pub use posted::{Posted, draft_span, matches_body};
pub use references::{
    Asked, CallOnRecord, DataCall, PackageAsked, RunContext, SearchAsked, SessionCheckout,
};
pub use roundup::{RoundupTag, read_roundup_tags};
pub use runs::{
    Cancelled, Direction, Draft, Moved, QueueEntry, Refusal, Regeneration, RunCounts, RunRecord,
    SessionRun, Stale,
};

/// A connection to the database. The poller and the runner each open their
/// own, so file databases use WAL and a busy timeout.
pub struct Store {
    conn: Connection,
}

/// One review, as [`Store::stored_reviews`] reads it.
struct StoredReview {
    author: String,
    state: String,
    submitted_at: String,
}

impl StoredReview {
    fn fact(&self) -> ReviewFact<'_> {
        ReviewFact {
            author: &self.author,
            state: &self.state,
            submitted_at: &self.submitted_at,
        }
    }
}

/// A tracked PR's fields that decide whether it's reviewed automatically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSummary {
    pub profile: String,
    pub title: String,
    pub author: String,
    pub is_draft: bool,
    pub archived: bool,
    pub head_sha: String,
    /// See [`Store::head_reviewers`].
    pub head_reviewers: Vec<String>,
    /// A request to you is pending now.
    pub review_requested: bool,
}

/// A logged trigger, as read back from the event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub key: PrKey,
    pub kind: String,
    pub detail: serde_json::Value,
}

impl Store {
    /// Opens (creating if needed) the database at `path` and migrates it.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .wrap_err_with(|| format!("creating data directory {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .wrap_err_with(|| format!("opening database {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Self::init(conn).wrap_err_with(|| format!("initializing database {}", path.display()))
    }

    /// Opens an existing database that another connection has migrated,
    /// for reading only.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .wrap_err_with(|| format!("opening database {} read-only", path.display()))?;
        Self::migrated(conn, path)
    }

    /// [`Store::open_read_only`] for a database that isn't this process's,
    /// without leaving a file beside it either: reading one in WAL mode
    /// makes those that go with it, if they aren't there.
    pub fn open_untouched(path: &Path) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let mut wal = path.clone().into_os_string();
        wal.push("-wal");
        if Path::new(&wal).exists() {
            return Self::open_read_only(&path);
        }
        // Nobody has it open, so all of it is in the one file.
        let name = path
            .to_str()
            .ok_or_else(|| eyre!("the database's path {} isn't UTF-8", path.display()))?;
        let name = name
            .replace('%', "%25")
            .replace('?', "%3f")
            .replace('#', "%23");
        let conn = Connection::open_with_flags(
            format!("file:{name}?immutable=1"),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .wrap_err_with(|| format!("opening database {} read-only", path.display()))?;
        Self::migrated(conn, &path)
    }

    /// `conn`, to the database at `path`, unless this build has another
    /// schema.
    fn migrated(conn: Connection, path: &Path) -> Result<Self> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if usize::try_from(version)? != MIGRATIONS.len() {
            return Err(eyre!(
                "database {} is at schema version {version}, this build expects {}",
                path.display(),
                MIGRATIONS.len()
            ));
        }
        Ok(Self { conn })
    }

    /// SQLite's `data_version`: it moves whenever another connection,
    /// another process's included, commits to the database, and never for
    /// this connection's own commits. So the dashboard's change token reads
    /// it on a connection that never writes.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "data_version", |row| row.get(0))?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // Most read before they write. SQLite waits for another writer only as a
        // transaction begins: one that has read refuses at once to write after it.
        // A transaction that only reads asks for `Deferred` itself, so that it
        // waits for nobody.
        conn.set_transaction_behavior(TransactionBehavior::Immediate);
        migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// What was stored for `key` on the previous poll, if it was tracked.
    /// `None` for a PR stored only from its brief, which has no baseline.
    pub fn known(&self, key: &PrKey) -> Result<Option<Known>> {
        let repo = key.repo.to_string();
        let row = self
            .conn
            .query_row(
                "SELECT head_sha, review_requested, is_draft, listed_author FROM prs
                 WHERE repo = ?1 AND number = ?2 AND NOT partial",
                params![repo, key.number],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((head_sha, review_requested, is_draft, listed_author)) = row else {
            return Ok(None);
        };
        Ok(Some(Known {
            head_sha,
            review_requested,
            is_draft,
            listed_author,
            comment_ids: self.ids("comments", &repo, key.number)?,
            review_ids: self.ids("reviews", &repo, key.number)?,
        }))
    }

    fn ids(&self, table: &str, repo: &str, number: u32) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT id FROM {table} WHERE repo = ?1 AND number = ?2"
        ))?;
        let ids = stmt
            .query_map(params![repo, number], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Stores `snapshot`, a PR whose every comment body and hunk has been
    /// fetched, as the new baseline for its PR, as the user `me` sees it,
    /// and logs `triggers`, atomically: each body it carries is stored as
    /// current, and each hunk replaces the one held. For test fixtures and
    /// the dashboard demo only: nothing fetches a PR whole, so polling
    /// stores summaries ([`Store::record_summary`]), and a summary written
    /// here would store each missing body as a current empty one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_whole(
        &mut self,
        snapshot: &PrSnapshot,
        me: &str,
        profile: &str,
        triggers: &[Trigger],
    ) -> Result<()> {
        self.record_with(snapshot, me, profile, triggers, None, Fetched::Full)
            .map(|_| ())
    }

    /// Stores a snapshot `fetched` as it says, and with `pin_at` also pins
    /// the PR from then on unless it's `me`'s own; see
    /// [`Store::record_pinned_summary`]. Nothing is written if a pin would pass
    /// [`MAX_PINNED`].
    fn record_with(
        &mut self,
        snapshot: &PrSnapshot,
        me: &str,
        profile: &str,
        triggers: &[Trigger],
        pin_at: Option<&str>,
        fetched: Fetched,
    ) -> Result<Pinned> {
        let pin_at = pin_at.filter(|_| !is_login(&snapshot.author, me));
        let tx = self.conn.transaction()?;
        if pin_at.is_some() && pinned::is_full(&tx, &snapshot.key)? {
            return Ok(Pinned::Full);
        }
        write_snapshot(&tx, snapshot, me, profile, fetched)?;
        hold::skip_own(&tx, snapshot, me)?;
        log_triggers(&tx, snapshot, triggers)?;
        if let Some(at) = pin_at {
            pinned::pin(&tx, &snapshot.key, at)?;
        }
        tx.commit()
            .wrap_err_with(|| format!("recording {}", snapshot.key.url()))?;
        Ok(Pinned::Stored)
    }

    /// Logged triggers, oldest first.
    pub fn events(&self) -> Result<Vec<Event>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT repo, number, kind, detail FROM events ORDER BY id")?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(repo, number, kind, detail)| {
                Ok(Event {
                    key: PrKey {
                        repo: sanic_core::repo::RepoName::parse(&repo)?,
                        number,
                    },
                    kind,
                    detail: serde_json::from_str(&detail)?,
                })
            })
            .collect()
    }

    /// Remembers that a refresh at `checked_at` (as GitHub writes times)
    /// found `key` closed or not visible, tracked or not.
    pub fn remember_closed(&self, key: &PrKey, checked_at: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO closed_prs (repo, number, checked_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (repo, number) DO UPDATE SET checked_at = excluded.checked_at",
            params![key.repo.to_string(), key.number, checked_at],
        )?;
        Ok(())
    }

    /// Forgets that `key` was found closed: a refresh found it open. Clears
    /// its [`Store::closed_as`] too, which covers a PR too quiet to record.
    pub fn forget_closed(&self, key: &PrKey) -> Result<()> {
        let repo = key.repo.to_string();
        self.conn.execute(
            "DELETE FROM closed_prs WHERE repo = ?1 AND number = ?2",
            params![repo, key.number],
        )?;
        self.conn.execute(
            "UPDATE prs SET closed_as = NULL WHERE repo = ?1 AND number = ?2",
            params![repo, key.number],
        )?;
        Ok(())
    }

    /// When `key` was last found closed, unless it's been seen open since.
    pub fn closed_at(&self, key: &PrKey) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT checked_at FROM closed_prs WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// How a refresh last found `key` not open, or `None` if it's untracked,
    /// open, or was marked not open by a reconcile that didn't return it.
    pub fn closed_as(&self, key: &PrKey) -> Result<Option<ClosedAs>> {
        self.conn
            .query_row(
                "SELECT closed_as FROM prs WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .map(|how| ClosedAs::parse(&how))
            .transpose()
            .wrap_err_with(|| format!("reading how {} was closed", key.url()))
    }

    /// Marks `key` as no longer open, found `how` by a refresh, if it's
    /// tracked, and ends both its pins. Every open label that holds it and
    /// has only settled members left closes; see [`Store::close_if_settled`].
    /// `me` is your login. A later [`Store::record`] marks it open again.
    pub fn mark_closed(&mut self, key: &PrKey, how: ClosedAs, me: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE prs SET open = 0, pinned_at = NULL, label_pinned_at = NULL,
                     mine_pinned_at = NULL, closed_as = ?3
             WHERE repo = ?1 AND number = ?2",
            params![key.repo.to_string(), key.number, how.as_str()],
        )?;
        labels::close_settled(&tx, key, me)?;
        tx.commit()
            .wrap_err_with(|| format!("marking {} closed", key.url()))
    }

    /// Marks every tracked PR not in `open` as no longer open: `open` is the
    /// complete set a reconcile found, with the
    /// [`Store::unsettled_requests`] it refreshes. Pinned PRs, by URL or by
    /// a label, are left alone: no search need find them.
    pub fn keep_open(&mut self, open: &[PrKey]) -> Result<()> {
        let open: HashSet<(String, u32)> = open
            .iter()
            .map(|k| (k.repo.to_string(), k.number))
            .collect();
        let tx = self.conn.transaction()?;
        let tracked = tx
            .prepare(&format!(
                "SELECT repo, number FROM prs p WHERE p.open AND NOT {}",
                labels::PINNED
            ))?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (repo, number) in tracked {
            if !open.contains(&(repo.clone(), number)) {
                tx.execute(
                    "UPDATE prs SET open = 0 WHERE repo = ?1 AND number = ?2",
                    params![repo, number],
                )?;
            }
        }
        tx.commit().wrap_err("marking PRs closed")
    }

    /// What decides whether `key` is reviewed automatically, as last
    /// polled. `None` if it isn't tracked.
    pub fn pr_summary(&self, key: &PrKey) -> Result<Option<PrSummary>> {
        let Some(mut summary) = self
            .conn
            .query_row(
                "SELECT profile, title, is_draft, archived, head_sha, author, review_requested
                 FROM prs
                 WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| {
                    Ok(PrSummary {
                        profile: row.get(0)?,
                        title: row.get(1)?,
                        author: row.get(5)?,
                        is_draft: row.get(2)?,
                        archived: row.get(3)?,
                        head_sha: row.get(4)?,
                        head_reviewers: Vec::new(),
                        review_requested: row.get(6)?,
                    })
                },
            )
            .optional()?
        else {
            return Ok(None);
        };
        summary.head_reviewers = self.head_reviewers(key, &summary.head_sha)?;
        Ok(Some(summary))
    }

    /// Who left a submitted review (approving, requesting changes or
    /// commenting) on `head`, oldest first and each once. Bots don't count,
    /// nor does the PR's author, who can't review their own PR.
    pub fn head_reviewers(&self, key: &PrKey, head: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT author FROM reviews
             WHERE repo = ?1 AND number = ?2 AND commit_sha = ?3 AND NOT by_bot
                   AND state IN ('APPROVED', 'CHANGES_REQUESTED', 'COMMENTED')
                   AND {not_author}
             -- One row per login, as `is_login` compares them.
             GROUP BY lower(author) ORDER BY min(submitted_at), min(rowid)",
            not_author = not_pr_author("author")
        ))?;
        let reviewers = stmt
            .query_map(params![key.repo.to_string(), key.number, head], |row| {
                row.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(reviewers)
    }

    /// The GitHub stack `key` was last polled in, `None` when it wasn't in
    /// one, isn't tracked, or hasn't been polled since stacks were stored.
    pub fn stack_place(&self, key: &PrKey) -> Result<Option<StackPlace>> {
        let place = self
            .conn
            .query_row(
                "SELECT stack_number, stack_position, stack_size FROM prs
                 WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| {
                    Ok(match (row.get(0)?, row.get(1)?, row.get(2)?) {
                        (Some(number), Some(position), Some(size)) => Some(StackPlace {
                            number,
                            position,
                            size,
                        }),
                        _ => None,
                    })
                },
            )
            .optional()?;
        Ok(place.flatten())
    }

    /// Archives or unarchives `key`, for `me`. Archiving also ends both its
    /// pins, closes every open label it settles, and supersedes every run
    /// of the PR that's queued but not started, whatever its kind: an
    /// archived PR is meant to be silent. A running one finishes.
    /// Unarchiving pins a member of an open label again, under
    /// [`MAX_LABEL_PINNED`]. `false` if the PR isn't tracked.
    pub fn set_archived(&mut self, key: &PrKey, archived: bool, me: &str) -> Result<bool> {
        let repo = key.repo.to_string();
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE prs SET archived = ?3 WHERE repo = ?1 AND number = ?2",
            params![repo, key.number, archived],
        )?;
        if archived {
            pinned::unpin(&tx, key)?;
            tx.execute(
                &format!(
                    "UPDATE runs SET status = 'superseded', finished_at = {NOW}, queue_pos = NULL
                     WHERE repo = ?1 AND number = ?2 AND status = 'queued'"
                ),
                params![repo, key.number],
            )?;
            labels::close_settled(&tx, key, me)?;
        } else if changed == 1 {
            labels::pin(&tx, key, me)?;
        }
        tx.commit()
            .wrap_err_with(|| format!("archiving {}", key.url()))?;
        Ok(changed == 1)
    }

    /// Has `key`'s reviews run at `effort`, or at their profile's for
    /// `None`, unless a run has an effort of its own. Queued runs follow
    /// it too, since it's read when a run is. `false` if the PR isn't
    /// tracked.
    pub fn set_pr_effort(&self, key: &PrKey, effort: Option<Effort>) -> Result<bool> {
        let changed = self
            .conn
            .execute(
                "UPDATE prs SET effort = ?3 WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number, effort.map(Effort::name)],
            )
            .wrap_err_with(|| format!("setting the effort of {}", key.url()))?;
        Ok(changed == 1)
    }

    /// Where `key` stands, as last polled; see [`PrState`]. `mine` says
    /// it's your own PR; `ignore` is the logins whose reviews and comments
    /// aren't feedback on it (`github.ignore_authors`).
    pub fn pr_state(
        &self,
        key: &PrKey,
        me: &str,
        mine: bool,
        ignore: &[String],
    ) -> Result<PrState> {
        type Row = (
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            bool,
            Option<RequiredChecks>,
        );
        let (decision, merge, checks, author, last_push, is_draft, required_checks): Row =
            self.conn.query_row(
                "SELECT review_decision, merge_state, checks, author, last_push, is_draft,
                        required_checks
                 FROM prs
                 WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        required_checks(row, 6)?,
                    ))
                },
            )?;
        let threads = self.threads(key)?;
        let reviews = self.stored_reviews(key)?;
        let reviews: Vec<ReviewFact<'_>> = reviews.iter().map(StoredReview::fact).collect();
        Ok(PrState::new(&StateFacts {
            review_decision: decision.as_deref(),
            merge_state: merge.as_deref(),
            checks: checks.as_deref(),
            required_checks,
            threads: &threads,
            reviews: &reviews,
            me,
            mine,
            is_draft,
            author: &author,
            last_push: last_push.as_deref(),
            ignore,
        }))
    }

    /// When `me` last approved `key`, as last polled: what [`Self::pr_state`]
    /// counts unanswered threads with, for telling which they are with
    /// [`sanic_core::state::is_unanswered`].
    pub fn approved_at(&self, key: &PrKey, me: &str) -> Result<Option<String>> {
        let reviews = self.stored_reviews(key)?;
        let reviews: Vec<ReviewFact<'_>> = reviews.iter().map(StoredReview::fact).collect();
        Ok(approved_at(&reviews, me).map(str::to_owned))
    }

    /// `key`'s reviews, oldest first, bots' left out.
    fn stored_reviews(&self, key: &PrKey) -> Result<Vec<StoredReview>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT author, state, submitted_at FROM reviews
             WHERE repo = ?1 AND number = ?2 AND NOT by_bot
             ORDER BY submitted_at, rowid",
        )?;
        let reviews = stmt
            .query_map(params![key.repo.to_string(), key.number], |row| {
                Ok(StoredReview {
                    author: row.get(0)?,
                    state: row.get(1)?,
                    submitted_at: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(reviews)
    }

    pub fn tracked_prs(&self) -> Result<u32> {
        Ok(self
            .conn
            .query_row("SELECT count(*) FROM prs", [], |row| row.get(0))?)
    }

    pub fn poll_state(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM poll_state WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn set_poll_state(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO poll_state (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    /// Records the teams of `me`, your login, as last listed, for
    /// [`Store::teams`].
    pub fn set_teams<'a>(
        &self,
        me: &str,
        teams: impl IntoIterator<Item = &'a TeamRef>,
    ) -> Result<()> {
        let mut names: Vec<[&str; 2]> = teams
            .into_iter()
            .map(|t| [t.org.as_str(), t.slug.as_str()])
            .collect();
        names.sort_unstable();
        self.set_poll_state(TEAMS_KEY, &serde_json::to_string(&(me, names))?)
    }

    /// The teams of `me`, your login, as last recorded, by any run of
    /// `serve`; `None` if they never were, which isn't being in none, or if
    /// the last recorded are another login's.
    pub fn teams(&self, me: &str) -> Result<Option<Vec<TeamRef>>> {
        let Some(text) = self.poll_state(TEAMS_KEY)? else {
            return Ok(None);
        };
        let (login, names): (String, Vec<[String; 2]>) =
            serde_json::from_str(&text).wrap_err("reading your recorded teams")?;
        if !is_login(&login, me) {
            return Ok(None);
        }
        Ok(Some(
            names
                .iter()
                .map(|[org, slug]| TeamRef::new(org, slug))
                .collect(),
        ))
    }

    /// Records the members of the teams `preferred_authors` names, as last
    /// fetched, for [`Store::preferred_members`].
    pub fn set_preferred_members(&self, members: &TeamMembers) -> Result<()> {
        let mut teams: Vec<(&str, &str, Vec<&str>)> = members
            .iter()
            .map(|(team, logins)| {
                let mut logins: Vec<&str> = logins.iter().map(String::as_str).collect();
                logins.sort_unstable();
                (team.org.as_str(), team.slug.as_str(), logins)
            })
            .collect();
        teams.sort_unstable();
        self.set_poll_state(PREFERRED_MEMBERS_KEY, &serde_json::to_string(&teams)?)
    }

    /// The members of the teams `preferred_authors` names, as last recorded,
    /// by any run of `serve`. They may have changed since, so they're only
    /// for showing: never let them decide what is listed, queued, held or
    /// started.
    pub fn preferred_members(&self) -> Result<TeamMembers> {
        let Some(text) = self.poll_state(PREFERRED_MEMBERS_KEY)? else {
            return Ok(TeamMembers::new());
        };
        let teams: Vec<(String, String, HashSet<String>)> = serde_json::from_str(&text)
            .wrap_err("reading the preferred teams' recorded members")?;
        Ok(teams
            .into_iter()
            .map(|(org, slug, logins)| (TeamRef::new(&org, &slug), logins))
            .collect())
    }

    /// `key`'s `PrSnapshot::asked_at`, as last polled. `None` too if it
    /// isn't tracked.
    pub fn asked_at(&self, key: &PrKey) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT asked_at FROM prs WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    /// The recency window picked on the dashboard, if one is.
    pub fn window_choice(&self) -> Result<Option<WindowChoice>> {
        Ok(self
            .poll_state(WINDOW_CHOICE_KEY)?
            .as_deref()
            .and_then(WindowChoice::parse))
    }

    /// Picks a recency window, or with `None` goes back to
    /// `poll.updated_within_days`.
    pub fn set_window_choice(&self, choice: Option<WindowChoice>) -> Result<()> {
        if let Some(choice) = choice {
            return self.set_poll_state(WINDOW_CHOICE_KEY, &choice.as_str());
        }
        self.conn
            .execute("DELETE FROM poll_state WHERE key = ?1", [WINDOW_CHOICE_KEY])?;
        Ok(())
    }

    /// Whether the dashboard leaves your approved PRs out of Your PRs and of
    /// what it copies of them. It doesn't until told to.
    pub fn hide_approved(&self) -> Result<bool> {
        Ok(self.poll_state(HIDE_APPROVED_KEY)?.as_deref() == Some("true"))
    }

    pub fn set_hide_approved(&self, hide: bool) -> Result<()> {
        self.set_poll_state(HIDE_APPROVED_KEY, if hide { "true" } else { "false" })
    }

    /// Records how many open PRs of `list` a reconcile found quiet for
    /// longer than `window` days. Each window keeps its own count, so going
    /// back to one has its last count until a reconcile counts again.
    pub fn set_hidden(&self, list: List, window: u32, count: u32) -> Result<()> {
        self.set_poll_state(&list.hidden_key(window), &count.to_string())
    }

    /// How many PRs of `list` the recency window of `window` days hides, as
    /// the last reconcile under that window counted them. `None` if none
    /// has, or for no window.
    pub fn hidden(&self, list: List, window: Option<u32>) -> Result<Option<u32>> {
        let Some(window) = window else {
            return Ok(None);
        };
        Ok(self
            .poll_state(&list.hidden_key(window))?
            .and_then(|count| count.parse().ok()))
    }
}

const WINDOW_CHOICE_KEY: &str = "window.choice";

/// Your teams as last listed, as JSON: the login they're of, then pairs of org
/// and slug.
const TEAMS_KEY: &str = "teams";

/// The preferred teams' members as last fetched, as JSON: each team's org,
/// slug and logins.
const PREFERRED_MEMBERS_KEY: &str = "preferred_authors.members";
const HIDE_APPROVED_KEY: &str = "mine.hide_approved";

/// One of the index's lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum List {
    /// Reviews you owe.
    Owed,
    /// Your PRs.
    Mine,
}

impl List {
    /// Where its count under the window of `window` days is kept. (Before
    /// each window kept its own, `hidden.owed` and `hidden.mine` held the
    /// last count with its window; nothing reads them now.)
    fn hidden_key(self, window: u32) -> String {
        let list = match self {
            Self::Owed => "owed",
            Self::Mine => "mine",
        };
        format!("hidden.{list}.{window}")
    }
}

/// SQL that holds unless the `reviews` column `author` names the author of
/// the PR `?1` (its repo) number `?2`. The author can't review their own
/// PR, so their reviews never count as reviewing it, whoever the user is.
pub(crate) fn not_pr_author(author: &str) -> String {
    format!(
        "lower({author}) != coalesce(
             (SELECT lower(p.author) FROM prs p WHERE p.repo = ?1 AND p.number = ?2), '')"
    )
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let applied: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let applied = usize::try_from(applied)?;
    if applied > MIGRATIONS.len() {
        return Err(eyre!(
            "database schema version {applied} is newer than this build knows ({})",
            MIGRATIONS.len()
        ))
        .suggestion("run a newer sanic-review, or move the database aside");
    }
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(applied) {
        let tx = conn.transaction()?;
        // Another process may have applied it since.
        let now: u32 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if usize::try_from(now)? > i {
            continue;
        }
        tx.execute_batch(sql)
            .wrap_err_with(|| format!("applying migration {}", i + 1))?;
        tx.pragma_update(None, "user_version", u32::try_from(i + 1)?)?;
        tx.commit()?;
    }
    Ok(())
}

/// Logs `triggers` as events of `snapshot`'s PR.
pub(crate) fn log_triggers(
    tx: &Transaction<'_>,
    snapshot: &PrSnapshot,
    triggers: &[Trigger],
) -> Result<()> {
    let repo = snapshot.key.repo.to_string();
    for trigger in triggers {
        tx.execute(
            &format!(
                "INSERT INTO events (at, repo, number, kind, detail) VALUES ({NOW}, ?1, ?2, ?3, ?4)"
            ),
            params![
                repo,
                snapshot.key.number,
                trigger.kind(),
                serde_json::to_string(trigger)?
            ],
        )?;
    }
    Ok(())
}

/// How a snapshot written to the store was fetched, which says what of
/// its comments it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fetched {
    /// In full: every comment's body, and each thread's hunk.
    Full,
    /// Without comment bodies or hunks, which the store keeps as they
    /// were; see [`Store::record_summary`].
    Summary,
}

/// The `required_checks` in `row`'s column `at`.
pub(crate) fn required_checks(
    row: &rusqlite::Row<'_>,
    at: usize,
) -> rusqlite::Result<Option<RequiredChecks>> {
    let text: Option<String> = row.get(at)?;
    Ok(text.as_deref().and_then(RequiredChecks::parse))
}

fn write_snapshot(
    tx: &Transaction<'_>,
    snap: &PrSnapshot,
    me: &str,
    profile: &str,
    fetched: Fetched,
) -> Result<()> {
    let repo = snap.key.repo.to_string();
    let number = snap.key.number;
    let was = hold::merges_into(tx, &snap.key)?;
    tx.execute(
        &format!(
            "INSERT INTO prs (repo, number, title, url, author, head_sha, base_sha, is_draft,
                              review_requested, reviewer, profile, body, open,
                              github_updated_at, review_decision, merge_state, checks,
                              asked_at, head_ref, base_ref, commits,
                              stack_number, stack_position, stack_size, last_push,
                              required_checks, listed_author, first_seen_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15, ?16,
                     ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, {NOW}, {NOW})
             ON CONFLICT (repo, number) DO UPDATE SET
                 title = excluded.title, body = excluded.body, url = excluded.url,
                 author = excluded.author,
                 head_sha = excluded.head_sha, base_sha = excluded.base_sha,
                 is_draft = excluded.is_draft, review_requested = excluded.review_requested,
                 reviewer = excluded.reviewer, profile = excluded.profile, open = 1,
                 closed_as = NULL, github_updated_at = excluded.github_updated_at,
                 review_decision = excluded.review_decision,
                 merge_state = excluded.merge_state, checks = excluded.checks,
                 required_checks = excluded.required_checks,
                 asked_at = excluded.asked_at, head_ref = excluded.head_ref,
                 base_ref = excluded.base_ref, commits = excluded.commits,
                 stack_number = excluded.stack_number,
                 stack_position = excluded.stack_position,
                 stack_size = excluded.stack_size, last_push = excluded.last_push,
                 listed_author = excluded.listed_author,
                 uncovered_at = NULL,
                 partial = 0, updated_at = excluded.updated_at"
        ),
        params![
            repo,
            number,
            snap.title,
            snap.url,
            snap.author,
            snap.head_sha,
            snap.base_sha,
            snap.is_draft,
            snap.review_requested,
            snap.is_reviewer(me),
            profile,
            snap.body,
            snap.updated_at,
            snap.review_decision,
            snap.merge_state,
            snap.checks,
            snap.asked_at,
            snap.head_ref,
            snap.base_ref,
            snap.commits,
            snap.stack.as_ref().map(|s| s.place.number),
            snap.stack.as_ref().map(|s| s.place.position),
            snap.stack.as_ref().map(|s| s.place.size),
            snap.last_push,
            snap.required_checks.map(RequiredChecks::as_str),
            snap.listed_author,
        ],
    )?;
    tx.execute(
        &format!(
            "INSERT OR IGNORE INTO revisions (repo, number, head_sha, base_sha, seen_at)
             VALUES (?1, ?2, ?3, ?4, {NOW})"
        ),
        params![repo, number, snap.head_sha, snap.base_sha],
    )?;
    hold::follow_base(tx, snap, was.as_ref())?;
    write_threads(tx, snap, fetched)?;
    pinned::unpin_if_reviewed(tx, &snap.key, me)?;
    // As last polled: submitted or discarded, it's gone.
    tx.execute(
        "DELETE FROM in_progress_reviews WHERE repo = ?1 AND number = ?2",
        params![repo, number],
    )?;
    if let Some(review) = &snap.in_progress {
        tx.execute(
            "INSERT INTO in_progress_reviews (repo, number, review_id, comments)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                repo,
                number,
                review.id,
                serde_json::to_string(&review.comments)?
            ],
        )?;
    }
    Ok(())
}

/// `snap`'s threads, their comments and its reviews. A thread or comment
/// it lists is no longer deleted; see [`mark_deleted`] for one it
/// doesn't. A summary keeps each thread's stored hunk.
fn write_threads(tx: &Transaction<'_>, snap: &PrSnapshot, fetched: Fetched) -> Result<()> {
    let repo = snap.key.repo.to_string();
    let number = snap.key.number;
    for thread in &snap.threads {
        let place = &thread.place;
        tx.execute(
            "INSERT INTO threads (repo, number, thread_id, path, line, resolved, start_line,
                                  side, head_sha, outdated, original_start_line,
                                  original_line, original_commit, diff_hunk)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT (repo, number, thread_id) DO UPDATE SET
                 path = excluded.path, line = excluded.line, resolved = excluded.resolved,
                 start_line = excluded.start_line, side = excluded.side,
                 head_sha = excluded.head_sha, outdated = excluded.outdated,
                 original_start_line = excluded.original_start_line,
                 original_line = excluded.original_line,
                 original_commit = excluded.original_commit,
                 diff_hunk = CASE WHEN ?15 THEN excluded.diff_hunk ELSE diff_hunk END,
                 deleted_at = NULL",
            params![
                repo,
                number,
                thread.id,
                thread.path,
                thread.line,
                thread.resolved,
                place.start_line,
                place.side.map(Side::as_str),
                place.head,
                place.outdated,
                place.original_start_line,
                place.original_line,
                place.original_commit,
                thread.diff_hunk,
                fetched == Fetched::Full
            ],
        )?;
        for c in &thread.comments {
            write_comment(tx, (&repo, number, &thread.id), c, fetched)?;
            // As last polled: a reaction taken back is gone.
            tx.execute("DELETE FROM reactions WHERE comment_id = ?1", [&c.id])?;
            for r in &c.reactions {
                tx.execute(
                    "INSERT INTO reactions (comment_id, login, reacted_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT (comment_id, login) DO UPDATE SET
                         reacted_at = max(reacted_at, excluded.reacted_at)",
                    params![c.id, r.login, r.at],
                )?;
            }
        }
    }
    mark_deleted(tx, snap)?;
    for r in &snap.reviews {
        tx.execute(
            "INSERT INTO reviews (id, repo, number, author, state, body, submitted_at,
                                  commit_sha, by_bot)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             -- A pending review keeps its id once submitted, and has no time before.
             ON CONFLICT (id) DO UPDATE SET state = excluded.state, body = excluded.body,
                 submitted_at = excluded.submitted_at, commit_sha = excluded.commit_sha,
                 by_bot = excluded.by_bot",
            params![
                r.id,
                repo,
                number,
                r.author,
                r.state.as_str(),
                r.body,
                r.submitted_at,
                r.commit,
                r.by_bot
            ],
        )?;
    }
    Ok(())
}

/// Upserts comment `c` of the thread its repo, number and thread id name.
/// In full it's stored as the version it is, current; a summary inserts a
/// new one with no body and never touches a stored body, only its edit
/// time, which leaves the body old if it's newer. When it was published is
/// kept if GitHub doesn't say.
fn write_comment(
    tx: &Transaction<'_>,
    (repo, number, thread): (&str, u32, &str),
    c: &Comment,
    fetched: Fetched,
) -> Result<()> {
    let sql = match fetched {
        Fetched::Full => {
            "INSERT INTO comments (id, repo, number, thread_id, author, body, created_at,
                                   by_bot, reacted_at, url, edited_at, published_at, body_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, coalesce(?11, ?7))
             ON CONFLICT (id) DO UPDATE SET body = excluded.body,
                 by_bot = excluded.by_bot, reacted_at = excluded.reacted_at,
                 url = excluded.url, edited_at = excluded.edited_at,
                 published_at = coalesce(excluded.published_at, published_at),
                 body_at = excluded.body_at, deleted_at = NULL"
        }
        Fetched::Summary => {
            "INSERT INTO comments (id, repo, number, thread_id, author, body, created_at,
                                   by_bot, reacted_at, url, edited_at, published_at)
             VALUES (?1, ?2, ?3, ?4, ?5, '', ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT (id) DO UPDATE SET
                 by_bot = excluded.by_bot, reacted_at = excluded.reacted_at,
                 url = excluded.url, deleted_at = NULL, edited_at = excluded.edited_at,
                 published_at = coalesce(excluded.published_at, published_at)"
        }
    };
    tx.execute(
        sql,
        params![
            c.id,
            repo,
            number,
            thread,
            c.author,
            c.body,
            c.created_at,
            c.by_bot,
            c.reacted_at,
            c.url,
            c.edited_at,
            c.published_at
        ],
    )?;
    if fetched == Fetched::Full {
        // Current now, so earlier attempts at it no longer count.
        tx.execute("DELETE FROM body_attempts WHERE comment_id = ?1", [&c.id])?;
    }
    Ok(())
}

/// Marks deleted what a complete connection of `snap` no longer lists: a
/// thread's comments, and the review threads, with their comments. An
/// incomplete connection marks nothing.
fn mark_deleted(tx: &Transaction<'_>, snap: &PrSnapshot) -> Result<()> {
    let repo = snap.key.repo.to_string();
    let number = snap.key.number;
    for thread in &snap.threads {
        if thread.complete {
            let listed: Vec<&str> = thread.comments.iter().map(|c| c.id.as_str()).collect();
            tx.execute(
                &format!(
                    "UPDATE comments SET deleted_at = {NOW}
                     WHERE repo = ?1 AND number = ?2 AND thread_id = ?3 AND deleted_at IS NULL
                       AND id NOT IN (SELECT value FROM json_each(?4))"
                ),
                params![repo, number, thread.id, serde_json::to_string(&listed)?],
            )?;
        }
    }
    if snap.threads_complete {
        let listed: Vec<&str> = snap
            .threads
            .iter()
            .filter(|t| t.id != CONVERSATION_THREAD)
            .map(|t| t.id.as_str())
            .collect();
        let listed = serde_json::to_string(&listed)?;
        tx.execute(
            &format!(
                "UPDATE comments SET deleted_at = {NOW}
                 WHERE repo = ?1 AND number = ?2 AND deleted_at IS NULL
                   AND thread_id != ?3
                   AND thread_id NOT IN (SELECT value FROM json_each(?4))"
            ),
            params![repo, number, CONVERSATION_THREAD, listed],
        )?;
        tx.execute(
            &format!(
                "UPDATE threads SET deleted_at = {NOW}
                 WHERE repo = ?1 AND number = ?2 AND deleted_at IS NULL
                   AND thread_id != ?3
                   AND thread_id NOT IN (SELECT value FROM json_each(?4))"
            ),
            params![repo, number, CONVERSATION_THREAD, listed],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sanic_core::pr::BodyState;
    use sanic_core::{
        pr::{CONVERSATION_THREAD, Comment, Placement, Review, ReviewState, Thread},
        repo::RepoName,
        stack::GitHubStack,
        state::{Approval, Checks},
    };

    use super::*;

    pub(crate) fn snapshot() -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: PrKey {
                repo: RepoName::new("org", "repo"),
                number: 7,
            },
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
            reviews: vec![Review {
                id: "r1".into(),
                author: "bob".into(),
                state: ReviewState::Commented,
                body: "hm".into(),
                submitted_at: "2026-01-01T00:00:00Z".into(),
                commit: Some("h1".into()),
                by_bot: false,
            }],
            threads: vec![Thread {
                id: "t1".into(),
                path: Some("src/lib.rs".into()),
                line: Some(3),
                resolved: false,
                diff_hunk: None,
                place: Placement::default(),
                comments: vec![Comment {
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
                }],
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

    #[test]
    fn listed_author_migration_defaults_to_unlisted() {
        let conn = Connection::open_in_memory().unwrap();
        let before = MIGRATIONS
            .iter()
            .position(|sql| sql.contains("listed_author"))
            .unwrap();
        for sql in &MIGRATIONS[..before] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", u32::try_from(before).unwrap())
            .unwrap();
        conn.execute_batch(
            "INSERT INTO prs (repo, number, title, url, author, head_sha, base_sha, is_draft,
                              review_requested, profile, first_seen_at, updated_at)
             VALUES ('org/repo', 7, 't', 'u', 'alice', 'h1', 'b1', 0, 0, 'default', 'x', 'x');",
        )
        .unwrap();
        let store = Store::init(conn).unwrap();
        let key = PrKey {
            repo: RepoName::new("org", "repo"),
            number: 7,
        };
        assert!(!store.known(&key).unwrap().unwrap().listed_author);
    }

    #[test]
    fn unknown_pr_has_no_baseline() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.known(&snapshot().key).unwrap(), None);
    }

    #[test]
    fn recorded_snapshot_becomes_the_baseline() {
        let mut store = Store::open_in_memory().unwrap();
        let snap = snapshot();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let known = store.known(&snap.key).unwrap().unwrap();
        assert_eq!(known.head_sha, "h1");
        assert!(known.review_requested);
        assert_eq!(known.comment_ids, HashSet::from(["c1".into()]));
        assert_eq!(known.review_ids, HashSet::from(["r1".into()]));
    }

    #[test]
    fn recording_again_updates_in_place() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        snap.head_sha = "h2".into();
        snap.review_requested = false;
        snap.threads[0].comments[0].body = "edited".into();
        store.record_whole(&snap, "me", "default", &[]).unwrap();

        let known = store.known(&snap.key).unwrap().unwrap();
        assert_eq!(known.head_sha, "h2");
        assert!(!known.review_requested);
        assert_eq!(store.tracked_prs().unwrap(), 1);
    }

    #[test]
    fn triggers_are_logged_with_their_detail() {
        let mut store = Store::open_in_memory().unwrap();
        let snap = snapshot();
        let trigger = Trigger::ReviewRequested {
            head_sha: "h1".into(),
        };
        store
            .record_whole(&snap, "me", "default", &[trigger])
            .unwrap();
        let events = store.events().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].key, snap.key);
        assert_eq!(events[0].kind, "review_requested");
        assert_eq!(events[0].detail["head_sha"], "h1");
    }

    #[test]
    fn prs_close_and_reopen() {
        let mut store = Store::open_in_memory().unwrap();
        let snap = snapshot();
        let mut other = snapshot();
        other.key.number = 8;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        store.record_whole(&other, "me", "default", &[]).unwrap();
        let open = |store: &Store| -> Vec<u32> {
            store
                .conn
                .prepare("SELECT number FROM prs WHERE open ORDER BY number")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(open(&store), [7, 8]);

        store.keep_open(std::slice::from_ref(&other.key)).unwrap();
        assert_eq!(open(&store), [8]);
        store
            .mark_closed(&other.key, sanic_core::pr::ClosedAs::Closed, "me")
            .unwrap();
        assert_eq!(open(&store), Vec::<u32>::new());
        // Seen open again.
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(open(&store), [7]);
    }

    #[test]
    fn summaries_are_as_last_polled() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot();
        assert_eq!(store.pr_summary(&snap.key).unwrap(), None);
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        snap.title = "build(deps): bump".into();
        store.record_whole(&snap, "me", "other", &[]).unwrap();
        assert_eq!(
            store.pr_summary(&snap.key).unwrap(),
            Some(PrSummary {
                profile: "other".into(),
                title: "build(deps): bump".into(),
                author: "alice".into(),
                is_draft: false,
                archived: false,
                head_sha: "h1".into(),
                // The fixture's review is on the head.
                head_reviewers: vec!["bob".into()],
                review_requested: true,
            })
        );
    }

    #[test]
    fn archiving_sticks_through_polls_and_supersedes_queued_reviews() {
        let mut store = Store::open_in_memory().unwrap();
        let snap = snapshot();
        let mut other = snapshot();
        other.key.number = 8;
        assert!(!store.set_archived(&snap.key, true, "me").unwrap());
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let run = store
            .queue_review(&store.review_request(&snap.key).unwrap().unwrap())
            .unwrap()
            .unwrap();

        assert!(store.set_archived(&snap.key, true, "me").unwrap());
        assert_eq!(store.run(run.id).unwrap().unwrap().status, "superseded");
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(store.pr_summary(&snap.key).unwrap().unwrap().archived);
        assert!(store.set_archived(&snap.key, false, "me").unwrap());
        assert!(!store.pr_summary(&snap.key).unwrap().unwrap().archived);
    }

    #[test]
    fn a_prs_effort_sticks_through_polls_and_reaches_its_runs() {
        let mut store = Store::open_in_memory().unwrap();
        let snap = snapshot();
        assert!(!store.set_pr_effort(&snap.key, Some(Effort::High)).unwrap());
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let req = store.review_request(&snap.key).unwrap().unwrap();
        let run = store.queue_review(&req).unwrap().unwrap();
        assert_eq!(run.effort, None);

        // Set after it was queued, it still reaches the queued run.
        assert!(store.set_pr_effort(&snap.key, Some(Effort::High)).unwrap());
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let page = store.pr_page(&snap.key).unwrap().unwrap();
        assert_eq!(page.effort, Some(Effort::High));
        assert_eq!(page.profile, "default");
        let queued = store.queued_review(&snap.key).unwrap().unwrap();
        assert_eq!(queued.effort, Some(Effort::High));
        assert_eq!(
            store.queued_reviews().unwrap()[0].effort,
            Some(Effort::High)
        );
        store.claim_run(run.id).unwrap();

        // A run's own effort wins over the PR's.
        let mut newer = req.clone();
        newer.head_sha = "h2".into();
        let own = store
            .queue_review_by_hand(&newer, Some(Effort::Low))
            .unwrap()
            .unwrap();
        assert_eq!(own.effort, Some(Effort::Low));
        // The run gate tells the by-hand one from the automatic one.
        assert!(store.run_by_hand(own.id).unwrap());
        assert!(!store.run_by_hand(run.id).unwrap());
        assert!(!store.run_by_hand(-1).unwrap());
        assert_eq!(
            store.queued_review(&snap.key).unwrap().unwrap().effort,
            Some(Effort::Low)
        );

        assert!(store.set_pr_effort(&snap.key, None).unwrap());
        assert_eq!(store.pr_page(&snap.key).unwrap().unwrap().effort, None);
        let mut newest = req;
        newest.head_sha = "h3".into();
        assert_eq!(store.queue_review(&newest).unwrap().unwrap().effort, None);
    }

    #[test]
    fn closed_prs_are_remembered_until_forgotten() {
        let store = Store::open_in_memory().unwrap();
        let snap = snapshot();
        assert_eq!(store.closed_at(&snap.key).unwrap(), None);
        store
            .remember_closed(&snap.key, "2026-09-01T00:00:00Z")
            .unwrap();
        store
            .remember_closed(&snap.key, "2026-09-02T00:00:00Z")
            .unwrap();
        assert_eq!(
            store.closed_at(&snap.key).unwrap().as_deref(),
            Some("2026-09-02T00:00:00Z")
        );
        store.forget_closed(&snap.key).unwrap();
        assert_eq!(store.closed_at(&snap.key).unwrap(), None);
    }

    #[test]
    fn closed_as_is_recorded_and_cleared() {
        use sanic_core::pr::ClosedAs;
        let mut store = Store::open_in_memory().unwrap();
        let snap = snapshot();
        let is_open = |store: &Store| -> bool {
            store
                .conn
                .query_row("SELECT open FROM prs WHERE number = 7", [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        assert_eq!(store.closed_as(&snap.key).unwrap(), None);
        store
            .record_whole_pinned(&snap, "me", "default", &[], "2026-09-01T00:00:00Z")
            .unwrap();
        assert!(store.is_pinned(&snap.key).unwrap());

        for how in [ClosedAs::Merged, ClosedAs::Closed, ClosedAs::Gone] {
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            assert!(is_open(&store));
            assert_eq!(store.closed_as(&snap.key).unwrap(), None);
            store.mark_closed(&snap.key, how, "me").unwrap();
            assert!(!is_open(&store));
            assert_eq!(store.closed_as(&snap.key).unwrap(), Some(how));
            assert!(!store.is_pinned(&snap.key).unwrap());
        }

        // Found open again but too quiet to record.
        store.forget_closed(&snap.key).unwrap();
        assert_eq!(store.closed_as(&snap.key).unwrap(), None);

        // A reconcile that didn't return it is not "found closed".
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        store.keep_open(&[]).unwrap();
        assert!(!is_open(&store));
        assert_eq!(store.closed_as(&snap.key).unwrap(), None);

        // Untracked: nothing is stored.
        let mut stranger = snapshot();
        stranger.key.number = 99;
        store
            .mark_closed(&stranger.key, ClosedAs::Merged, "me")
            .unwrap();
        assert_eq!(store.closed_as(&stranger.key).unwrap(), None);
        assert_eq!(store.tracked_prs().unwrap(), 1);
    }

    #[test]
    fn head_reviewers_are_people_with_a_submitted_review_on_the_head() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot();
        let review =
            |id: &str, author: &str, state: ReviewState, commit: &str, by_bot: bool| Review {
                id: id.into(),
                author: author.into(),
                state,
                body: String::new(),
                submitted_at: format!("2026-01-01T00:00:0{}Z", id.len()),
                commit: Some(commit.into()),
                by_bot,
            };
        snap.reviews = vec![
            review("r1", "carol", ReviewState::Approved, "h1", false),
            review("r22", "Bob", ReviewState::Commented, "h1", false),
            review("r333", "bob", ReviewState::ChangesRequested, "h1", false),
            review("r4", "dave", ReviewState::Approved, "old", false),
            review("r5", "erin", ReviewState::Pending, "h1", false),
            review("r6", "fred", ReviewState::Dismissed, "h1", false),
            review("r7", "renovate[bot]", ReviewState::Approved, "h1", true),
        ];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(
            store.head_reviewers(&snap.key, "h1").unwrap(),
            ["carol", "Bob"]
        );
        assert!(store.head_reviewers(&snap.key, "h2").unwrap().is_empty());
    }

    #[test]
    fn what_the_required_checks_say_is_as_last_polled() {
        let mut store = Store::open_in_memory().unwrap();
        let optional = RequiredChecks::Passed {
            optional_failing: true,
        };
        let mut snap = snapshot();
        snap.author = "me".into();
        snap.review_decision = Some("APPROVED".into());
        snap.merge_state = Some("UNSTABLE".into());
        snap.checks = Some("FAILURE".into());
        // As before the PR's next poll after the migration, `None` counts
        // every check.
        for (required, failing) in [(None, true), (Some(optional), false), (None, true)] {
            snap.required_checks = required;
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            let page = store.pr_page(&snap.key).unwrap().unwrap();
            assert_eq!(page.required_checks, required);
            let state = store.pr_state(&snap.key, "me", true, &[]).unwrap();
            assert_eq!(state.approval == Approval::Mergeable, !failing);
            assert_eq!(state.optional_failing, !failing);
            let merge = store.row_facts(&snap.key, "me").unwrap().merge;
            assert_eq!(merge.ci == Checks::Failing, failing);
            assert_eq!(merge.optional_failing, !failing);
        }
        // A word this build doesn't know is as good as none.
        store
            .conn
            .execute("UPDATE prs SET required_checks = 'later'", [])
            .unwrap();
        let page = store.pr_page(&snap.key).unwrap().unwrap();
        assert_eq!(page.required_checks, None);
    }

    #[test]
    fn the_prs_branches_and_commit_count_round_trip_and_clear() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        // Before the PR's next poll after the migration: all unknown.
        let page = store.pr_page(&snap.key).unwrap().unwrap();
        assert_eq!(
            (page.head_ref, page.base_ref, page.commits),
            (None, None, None)
        );

        snap.head_ref = Some("count-past-three".into());
        snap.base_ref = Some("main".into());
        snap.commits = Some(3);
        snap.checks = Some("SUCCESS".into());
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let page = store.pr_page(&snap.key).unwrap().unwrap();
        assert_eq!(page.head_ref.as_deref(), Some("count-past-three"));
        assert_eq!(page.base_ref.as_deref(), Some("main"));
        assert_eq!(page.commits, Some(3));
        assert_eq!(page.checks.as_deref(), Some("SUCCESS"));
        assert!(page.review_requested);

        // A poll where GitHub says nothing leaves nothing stale behind.
        snap.head_ref = None;
        snap.commits = None;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let page = store.pr_page(&snap.key).unwrap().unwrap();
        assert_eq!((page.head_ref, page.commits), (None, None));
    }

    #[test]
    fn the_prs_stack_round_trips_and_clears() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot();
        assert_eq!(store.stack_place(&snap.key).unwrap(), None);
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(store.stack_place(&snap.key).unwrap(), None);

        let place = StackPlace {
            number: 7,
            position: 2,
            size: 3,
        };
        snap.stack = Some(GitHubStack {
            place,
            members: vec![],
        });
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(store.stack_place(&snap.key).unwrap(), Some(place));

        // A poll where GitHub reports no stack leaves nothing stale behind.
        snap.stack = None;
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(store.stack_place(&snap.key).unwrap(), None);
    }

    #[test]
    fn reviewers_are_each_persons_latest_submitted_review_newest_first() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = snapshot();
        let review = |id: &str, author: &str, state: ReviewState, at: &str, by_bot: bool| Review {
            id: id.into(),
            author: author.into(),
            state,
            body: "A body.".into(),
            submitted_at: format!("2026-01-0{at}T00:00:00Z"),
            commit: None,
            by_bot,
        };
        snap.reviews = vec![
            review("r1", "carol", ReviewState::Approved, "1", false),
            review("r2", "Bob", ReviewState::Commented, "2", false),
            review("r3", "bob", ReviewState::ChangesRequested, "3", false),
            review("r4", "erin", ReviewState::Pending, "4", false),
            review("r5", "fred", ReviewState::Dismissed, "5", false),
            review("r6", "renovate[bot]", ReviewState::Approved, "6", true),
            // The author's own comment, and thread replies, which GitHub
            // stores as empty COMMENTED reviews.
            review("r7", "Alice", ReviewState::Commented, "7", false),
            Review {
                body: String::new(),
                ..review("r8", "carol", ReviewState::Commented, "8", false)
            },
            Review {
                body: "  \n".into(),
                ..review("r9", "me", ReviewState::Commented, "9", false)
            },
        ];
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let reviewers: Vec<_> = store
            .pr_reviewers(&snap.key)
            .unwrap()
            .into_iter()
            .map(|r| (r.login, r.state))
            .collect();
        assert_eq!(
            reviewers,
            [
                ("fred".to_owned(), "DISMISSED".to_owned()),
                ("bob".to_owned(), "CHANGES_REQUESTED".to_owned()),
                ("carol".to_owned(), "APPROVED".to_owned()),
            ]
        );
    }

    #[test]
    fn a_window_choice_sticks_until_reset() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.window_choice().unwrap(), None);
        store
            .set_window_choice(Some(WindowChoice::Days(180)))
            .unwrap();
        assert_eq!(
            store.window_choice().unwrap(),
            Some(WindowChoice::Days(180))
        );
        store.set_window_choice(Some(WindowChoice::All)).unwrap();
        assert_eq!(store.window_choice().unwrap(), Some(WindowChoice::All));
        store.set_window_choice(None).unwrap();
        assert_eq!(store.window_choice().unwrap(), None);
    }

    #[test]
    fn approved_prs_are_shown_until_hidden() {
        let store = Store::open_in_memory().unwrap();
        assert!(!store.hide_approved().unwrap());
        store.set_hide_approved(true).unwrap();
        assert!(store.hide_approved().unwrap());
        store.set_hide_approved(false).unwrap();
        assert!(!store.hide_approved().unwrap());
    }

    #[test]
    fn hidden_counts_are_for_the_window_they_were_counted_in() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.hidden(List::Owed, Some(14)).unwrap(), None);
        store.set_hidden(List::Owed, 14, 9).unwrap();
        store.set_hidden(List::Mine, 14, 3).unwrap();
        assert_eq!(store.hidden(List::Owed, Some(14)).unwrap(), Some(9));
        assert_eq!(store.hidden(List::Mine, Some(14)).unwrap(), Some(3));
        // Widened since, and not counted again yet.
        assert_eq!(store.hidden(List::Owed, Some(30)).unwrap(), None);
        assert_eq!(store.hidden(List::Owed, None).unwrap(), None);
        // Counted under the wider window, the narrower one keeps its count
        // for going back to.
        store.set_hidden(List::Owed, 30, 2).unwrap();
        assert_eq!(store.hidden(List::Owed, Some(30)).unwrap(), Some(2));
        assert_eq!(store.hidden(List::Owed, Some(14)).unwrap(), Some(9));
        store.set_hidden(List::Owed, 14, 8).unwrap();
        assert_eq!(store.hidden(List::Owed, Some(14)).unwrap(), Some(8));
    }

    #[test]
    fn preferred_members_are_kept_for_the_next_start() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.preferred_members().unwrap(), TeamMembers::new());
        let logins = ["tails", "sonic"].map(str::to_owned);
        let members = TeamMembers::from([
            (TeamRef::new("org", "rings"), HashSet::from(logins)),
            (TeamRef::new("org", "gone"), HashSet::new()),
        ]);
        store.set_preferred_members(&members).unwrap();
        assert_eq!(store.preferred_members().unwrap(), members);
        // A team left out is forgotten, rather than kept from before.
        store.set_preferred_members(&TeamMembers::new()).unwrap();
        assert_eq!(store.preferred_members().unwrap(), TeamMembers::new());
    }

    #[test]
    fn poll_state_round_trips() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.poll_state("k").unwrap(), None);
        store.set_poll_state("k", "a").unwrap();
        store.set_poll_state("k", "b").unwrap();
        assert_eq!(store.poll_state("k").unwrap().as_deref(), Some("b"));
    }

    /// A comment of `author` at second `at` of 2026-01-01.
    fn said(id: &str, author: &str, at: u32) -> Comment {
        Comment {
            id: id.into(),
            author: author.into(),
            body: format!("{id} by {author}"),
            created_at: format!("2026-01-01T00:00:{at:02}Z"),
            url: None,
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        }
    }

    /// Review thread `id` on `src/lib.rs`, GitHub having listed every
    /// comment it has if `complete`.
    fn inline(id: &str, comments: Vec<Comment>, complete: bool) -> Thread {
        Thread {
            id: id.into(),
            path: Some("src/lib.rs".into()),
            line: Some(3),
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments,
            first_id: None,
            complete,
        }
    }

    fn conversation(comments: Vec<Comment>, complete: bool) -> Thread {
        Thread {
            id: CONVERSATION_THREAD.into(),
            path: None,
            ..inline("", comments, complete)
        }
    }

    /// The PR's comment ids as `threads()` has them, by thread.
    fn listed(store: &Store, key: &PrKey) -> Vec<(String, Vec<String>)> {
        store
            .threads(key)
            .unwrap()
            .into_iter()
            .map(|t| (t.id, t.comments.into_iter().map(|c| c.id).collect()))
            .collect()
    }

    fn ids(thread: &str, comments: &[&str]) -> (String, Vec<String>) {
        (
            thread.into(),
            comments.iter().map(|&c| c.to_owned()).collect(),
        )
    }

    /// Alice's PR, with the conversation and review threads `t1` and
    /// `t2`, as a complete answer lists them.
    fn with_threads() -> PrSnapshot {
        PrSnapshot {
            threads: vec![
                conversation(vec![said("k1", "bob", 1), said("k2", "me", 2)], true),
                inline("t1", vec![said("c1", "bob", 1), said("c2", "me", 2)], true),
                inline("t2", vec![said("d1", "me", 3), said("d2", "bob", 4)], true),
            ],
            threads_complete: true,
            listed_author: false,
            ..snapshot()
        }
    }

    #[test]
    fn a_complete_answer_marks_what_it_no_longer_lists_deleted_until_it_does() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = with_threads();
        let key = snap.key.clone();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let all = listed(&store, &key);

        snap.threads[0].comments.remove(0);
        snap.threads[1].comments.remove(1);
        snap.threads.remove(2);
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(
            listed(&store, &key),
            [ids(CONVERSATION_THREAD, &["k2"]), ids("t1", &["c1"])]
        );
        // Still seen, so nothing it said triggers again.
        let known = store.known(&key).unwrap().unwrap();
        assert!(
            ["k1", "c2", "d1", "d2"]
                .iter()
                .all(|id| known.comment_ids.contains(*id))
        );

        // Listed again: back.
        store
            .record_whole(&with_threads(), "me", "default", &[])
            .unwrap();
        assert_eq!(listed(&store, &key), all);
    }

    #[test]
    fn an_answer_not_known_whole_marks_nothing_deleted() {
        let mut store = Store::open_in_memory().unwrap();
        let key = with_threads().key;
        store
            .record_whole(&with_threads(), "me", "default", &[])
            .unwrap();
        let all = listed(&store, &key);

        // Cut short, without `pageInfo`, or answered with an error under
        // the PR: each reads as not complete, listing only some.
        let mut partial = with_threads();
        partial.threads_complete = false;
        partial.threads.remove(2);
        for t in &mut partial.threads {
            t.complete = false;
            t.comments.remove(0);
        }
        store.record_whole(&partial, "me", "default", &[]).unwrap();
        assert_eq!(listed(&store, &key), all);

        // A brief: the conversation empty and nothing complete.
        let brief = PrSnapshot {
            threads: vec![conversation(vec![], false)],
            ..snapshot()
        };
        store.record_whole(&brief, "me", "default", &[]).unwrap();
        assert_eq!(listed(&store, &key), all);

        // The fixtures, demo seed and mocks build snapshots this way.
        let mut built = snapshot();
        built.threads.clear();
        store.record_whole(&built, "me", "default", &[]).unwrap();
        assert_eq!(listed(&store, &key), all);
    }

    #[test]
    fn a_complete_thread_under_cut_review_threads_marks_only_its_own() {
        let mut store = Store::open_in_memory().unwrap();
        let key = with_threads().key;
        store
            .record_whole(&with_threads(), "me", "default", &[])
            .unwrap();

        // Older threads cut off, so t2 isn't listed; t1 came whole
        // without c2.
        let mut cut = with_threads();
        cut.threads_complete = false;
        cut.threads.remove(2);
        cut.threads[1].comments.remove(1);
        store.record_whole(&cut, "me", "default", &[]).unwrap();
        assert_eq!(
            listed(&store, &key),
            [
                ids(CONVERSATION_THREAD, &["k1", "k2"]),
                ids("t1", &["c1"]),
                ids("t2", &["d1", "d2"])
            ]
        );
    }

    #[test]
    fn a_thread_whose_comments_were_all_deleted_is_gone() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = with_threads();
        let key = snap.key.clone();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        snap.threads[2].comments.clear();
        snap.threads[0].comments.clear();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        // The conversation stays, as it does with no comments.
        assert_eq!(
            listed(&store, &key),
            [ids(CONVERSATION_THREAD, &[]), ids("t1", &["c1", "c2"])]
        );
    }

    #[test]
    fn a_thread_keeps_its_first_comments_id_once_that_is_deleted() {
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = with_threads();
        let key = snap.key.clone();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let first = |store: &Store| -> Vec<(Option<String>, Option<String>)> {
            store
                .threads(&key)
                .unwrap()
                .into_iter()
                .map(|t| (t.first_id.clone(), t.first_comment_id().map(str::to_owned)))
                .collect()
        };
        assert!(first(&store).iter().all(|(deleted, _)| deleted.is_none()));
        snap.threads[2].comments.remove(0);
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(
            first(&store)[2],
            (Some("d1".to_owned()), Some("d1".to_owned()))
        );
    }

    #[test]
    fn deleted_comments_neither_wait_on_you_nor_on_anyone() {
        use sanic_core::state::{awaiting, is_unanswered};

        let mut store = Store::open_in_memory().unwrap();
        // Alice's PR. In t1 you answered Bob; in t2 Bob answered you; in
        // t3 you answered Alice. Each waits on her answer to you.
        let mut snap = PrSnapshot {
            threads: vec![
                conversation(vec![], true),
                inline("t1", vec![said("c1", "bob", 1), said("c2", "me", 2)], true),
                inline("t2", vec![said("d1", "me", 3), said("d2", "bob", 4)], true),
                inline(
                    "t3",
                    vec![said("e1", "alice", 5), said("e2", "me", 6)],
                    true,
                ),
            ],
            threads_complete: true,
            listed_author: false,
            ..snapshot()
        };
        let key = snap.key.clone();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let stands = |store: &Store| {
            let threads = store.threads(&key).unwrap();
            let unanswered: Vec<String> = threads
                .iter()
                .filter(|t| is_unanswered(t, "me", false, None))
                .map(|t| t.id.clone())
                .collect();
            let awaiting: Vec<(String, u32)> = awaiting(&threads, "me", Some("alice"))
                .into_iter()
                .map(|a| (a.login, a.threads))
                .collect();
            (unanswered, awaiting)
        };
        assert_eq!(
            stands(&store),
            (vec!["t2".into()], vec![("alice".into(), 3)])
        );

        // Bob's answer in t2 deleted, and your answer to Alice in t3.
        snap.threads[2].comments.remove(1);
        snap.threads[3].comments.remove(1);
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert_eq!(stands(&store), (vec![], vec![("alice".into(), 2)]));
    }

    /// The PR page marks threads with [`Store::approved_at`] and the list
    /// counts them with [`Store::pr_state`].
    #[test]
    fn your_approval_answers_threads_in_the_count_and_one_by_one() {
        use sanic_core::state::is_unanswered;

        let mut store = Store::open_in_memory().unwrap();
        let mut snap = PrSnapshot {
            threads: vec![
                conversation(vec![], true),
                inline(
                    "t1",
                    vec![said("c1", "me", 1), said("c2", "alice", 2)],
                    true,
                ),
                inline(
                    "t2",
                    vec![said("d1", "me", 1), said("d2", "alice", 5)],
                    true,
                ),
            ],
            threads_complete: true,
            reviews: vec![],
            ..snapshot()
        };
        let key = snap.key.clone();
        let mut polled = |snap: &PrSnapshot| {
            store.record_whole(snap, "me", "default", &[]).unwrap();
            let approved_at = store.approved_at(&key, "me").unwrap();
            let marked: Vec<String> = store
                .threads(&key)
                .unwrap()
                .into_iter()
                .filter(|t| is_unanswered(t, "me", false, approved_at.as_deref()))
                .map(|t| t.id)
                .collect();
            let counted = store.pr_state(&key, "me", false, &[]).unwrap().unanswered;
            assert_eq!(usize::try_from(counted).unwrap(), marked.len());
            marked
        };
        assert_eq!(polled(&snap), ["t1", "t2"]);

        // Begun on GitHub and not submitted, it has no time.
        snap.reviews = vec![Review {
            id: "yours".into(),
            author: "Me".into(),
            state: ReviewState::Pending,
            body: String::new(),
            submitted_at: String::new(),
            commit: Some("h1".into()),
            by_bot: false,
        }];
        assert_eq!(polled(&snap), ["t1", "t2"]);
        // Submitted, it's the same review, with one.
        snap.reviews[0].state = ReviewState::Approved;
        snap.reviews[0].submitted_at = "2026-01-01T00:00:03Z".into();
        assert_eq!(polled(&snap), ["t2"]);
        // Alice drafted a reply before it, and submits that after.
        let mut drafted = said("c3", "alice", 2);
        drafted.published_at = Some("2026-01-01T00:00:04Z".into());
        snap.threads[1].comments.push(drafted);
        assert_eq!(polled(&snap), ["t1", "t2"]);
        snap.threads[1].comments.pop();
        assert_eq!(polled(&snap), ["t2"]);
        // Dismissed, it's no approval any more.
        snap.reviews[0].state = ReviewState::Dismissed;
        assert_eq!(polled(&snap), ["t1", "t2"]);
    }

    #[test]
    fn a_comments_publishing_is_stored_once_known_and_kept() {
        use sanic_core::state::is_unanswered;

        // Alice drafted her reply before your comment and submitted it after.
        let mut snap = PrSnapshot {
            threads: vec![
                conversation(vec![], true),
                inline(
                    "t1",
                    vec![said("c1", "alice", 1), said("c2", "me", 3)],
                    true,
                ),
            ],
            threads_complete: true,
            ..snapshot()
        };
        let key = snap.key.clone();
        let published = "2026-01-01T00:00:05Z";
        for fetched in [Fetched::Full, Fetched::Summary] {
            let mut store = Store::open_in_memory().unwrap();
            let mut polled = |snap: &PrSnapshot| {
                match fetched {
                    Fetched::Full => store.record_whole(snap, "me", "default", &[]),
                    Fetched::Summary => store.record_summary(snap, "me", "default", &[]),
                }
                .unwrap();
                let thread = store.threads(&key).unwrap().remove(1);
                let at = thread.comments[0].published_at.clone();
                (at, is_unanswered(&thread, "me", false, None))
            };
            // Not known, as in a row from before it was asked for.
            snap.threads[1].comments[0].published_at = None;
            assert_eq!(polled(&snap), (None, false));
            snap.threads[1].comments[0].published_at = Some(published.into());
            assert_eq!(polled(&snap), (Some(published.into()), true));
            // An answer without it doesn't take it back.
            snap.threads[1].comments[0].published_at = None;
            assert_eq!(polled(&snap), (Some(published.into()), true));
        }
    }

    #[test]
    fn your_reaction_goes_with_the_comment_it_was_on() {
        use sanic_core::state::is_unanswered;

        let mut store = Store::open_in_memory().unwrap();
        // On your PR, you reacted at 0:05 to Bob's comment of 0:01, which
        // answers Carol's of 0:02 too.
        let mut reacted = said("k1", "bob", 1);
        reacted.reacted_at = Some("2026-01-01T00:00:05Z".into());
        let mut snap = PrSnapshot {
            author: "me".into(),
            threads: vec![conversation(vec![reacted, said("k2", "carol", 2)], true)],
            threads_complete: true,
            listed_author: false,
            ..snapshot()
        };
        let key = snap.key.clone();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let unanswered =
            |store: &Store| is_unanswered(&store.threads(&key).unwrap()[0], "me", true, None);
        assert!(!unanswered(&store));

        // Bob's comment deleted: Carol's waits on you again.
        snap.threads[0].comments.remove(0);
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        assert!(unanswered(&store));
    }
}
