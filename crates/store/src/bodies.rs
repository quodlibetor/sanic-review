//! Comment bodies and thread hunks as a summary leaves them out and a
//! detail fetch fills them in: how current each stored body is, which are
//! wanted, and writing what a fetch answered. A body is current when the
//! version held (`body_at`) is at least its latest (`edited_at`, else
//! `created_at`).

use std::{collections::HashMap, time::Duration};

use color_eyre::eyre::Result;
use rusqlite::{OptionalExtension, Transaction, params};
use sanic_core::{
    pr::{BodyFetch, BodyState, HunkFetch, PrKey, PrSnapshot},
    trigger::Trigger,
};

use crate::{Fetched, NOW, Store, hold, log_triggers, overview::key_columns, write_snapshot};

/// How many answered attempts a comment's body gets at one version before
/// the background stops asking for it, and before a gate or a page stops
/// waiting for it.
pub const MAX_BODY_TRIES: u32 = 3;

/// The latest version of a `comments` row's body.
const WANT: &str = "coalesce(c.edited_at, c.created_at)";

/// SQL true when the body held by `comments` row `c` is its latest
/// version. A time SQLite can't read counts as current, so it's neither
/// shown as old nor waited on, since no fetch would change it.
macro_rules! current {
    () => {
        "(c.body_at IS NOT NULL
          AND coalesce(julianday(c.body_at) >= julianday(coalesce(c.edited_at, c.created_at)), 1))"
    };
}

/// [`current!`] as a constant.
const CURRENT: &str = current!();

/// SQL for `comments` row `c`'s [`BodyState`], as [`body_state`] reads it.
pub(crate) const BODY_STATE: &str = concat!(
    "CASE WHEN c.body_at IS NULL THEN 2 WHEN ",
    current!(),
    " THEN 0 ELSE 1 END"
);

/// The [`BodyState`] that [`BODY_STATE`] gave.
pub(crate) fn body_state(code: i64) -> BodyState {
    match code {
        0 => BodyState::Current,
        1 => BodyState::Old,
        _ => BodyState::Missing,
    }
}

/// The answer for comment `id`, asked for at version `want`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyAnswer {
    pub id: String,
    pub want: String,
    pub fetch: BodyFetch,
}

/// The answer for the hunk of the thread of comment `id`, which
/// [`Store::wanted_hunks`] or [`Store::missing_hunks`] named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkAnswer {
    pub id: String,
    pub fetch: HunkFetch,
}

/// How long after an answered attempt a comment's body may be tried
/// again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryAfter {
    /// The background drain's: from a minute, doubling, up to `cap`.
    Background { cap: Duration },
    /// What something asked for: 5, 15 and 45 seconds.
    Asked,
}

impl RetryAfter {
    /// The wait after the `tries`th attempt at a version.
    #[must_use]
    pub fn after(self, tries: u32) -> Duration {
        let n = tries.saturating_sub(1).min(16);
        match self {
            Self::Background { cap } => Duration::from_secs(60 << n).min(cap),
            Self::Asked => Duration::from_secs(5 * 3u64.pow(n)),
        }
    }
}

/// Where the body of a comment something waits for stands, for a wait
/// that began at a cursor; see [`Store::body_waits`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyWait {
    /// Nothing to wait for: current, deleted, not stored, or answered
    /// since the wait began (an older version, or not found).
    Settled,
    /// Still being fetched.
    Loading,
    /// [`MAX_BODY_TRIES`] fetches have failed since the wait began, the
    /// last with this error.
    Failed(String),
}

/// A comment whose body the background drain wants, at version `want`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantedBody {
    pub key: PrKey,
    pub id: String,
    pub want: String,
}

/// A review thread whose hunk is wanted, asked of its comment `id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantedHunk {
    pub key: PrKey,
    pub thread: String,
    pub id: String,
}

/// SQL true when thread `t`'s hunk is wanted: it's a review thread with
/// no hunk and no answered hunk fetch.
const HUNK_WANTED: &str = "t.path IS NOT NULL AND t.diff_hunk IS NULL AND t.hunk_at IS NULL
     AND t.deleted_at IS NULL";

/// SQL joining `c`, the comment thread `t`'s hunk is asked of: its oldest
/// that isn't deleted, as `threads()` orders them. Every comment of a
/// review thread carries the thread's hunk. A thread with none left joins
/// nothing.
const HUNK_COMMENT: &str = "JOIN comments c ON c.id = (
         SELECT f.id FROM comments f
         WHERE f.repo = t.repo AND f.number = t.number AND f.thread_id = t.thread_id
           AND f.deleted_at IS NULL
         ORDER BY f.created_at, f.rowid LIMIT 1)";

/// SQL true when comment `c`'s body may be tried in the background: its
/// backoff has passed and it hasn't had [`MAX_BODY_TRIES`] attempts at
/// `want`.
fn may_try() -> String {
    format!(
        "(c.body_retry_at IS NULL OR julianday(c.body_retry_at) <= julianday('now'))
         AND (c.body_tried IS NOT {WANT} OR c.body_tries < {MAX_BODY_TRIES})"
    )
}

/// SQL true when thread `t`'s hunk may be tried in the background: its
/// backoff has passed and it hasn't failed [`MAX_BODY_TRIES`] times.
fn may_try_hunk() -> String {
    format!(
        "(t.hunk_retry_at IS NULL OR julianday(t.hunk_retry_at) <= julianday('now'))
         AND t.hunk_tries < {MAX_BODY_TRIES}"
    )
}

impl Store {
    /// [`Store::record`] for a summary: a snapshot without comment bodies
    /// or hunks. A new comment is stored with no body, which leaves it
    /// [`BodyState::Missing`]; a stored one keeps its body and the
    /// version it is, and an edit the summary shows (`edited_at`) leaves
    /// that body [`BodyState::Old`]. Each thread keeps its hunk.
    /// Everything else is written as a full snapshot writes it.
    pub fn record_summary(
        &mut self,
        snapshot: &PrSnapshot,
        me: &str,
        profile: &str,
        triggers: &[Trigger],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        write_snapshot(&tx, snapshot, me, profile, Fetched::Summary)?;
        hold::skip_own(&tx, snapshot, me)?;
        log_triggers(&tx, snapshot, triggers)?;
        tx.commit()?;
        Ok(())
    }

    /// Writes what a detail fetch answered, `retry` setting when a body
    /// may be tried again. It only fills in rows a snapshot wrote, never
    /// inserting one or touching what a summary writes. Each body answer
    /// but not found is an attempt at its `want`; a body is stored only
    /// if it's no older than the one held, as the version GitHub sent, so
    /// one older than `want` is held as [`BodyState::Old`]. A hunk
    /// answer, not found included, is the thread's answered hunk fetch; a
    /// failed one counts toward the thread's own hunk backoff, never
    /// toward a body's.
    ///
    /// Not found marks the comment deleted only when another id of the
    /// same PR, body or hunk, was answered in the same call: GitHub also
    /// answers not found for a repo the token can no longer see, and an
    /// answer from the PR shows it still can. Otherwise a body not found
    /// settles the version asked for, without marking anything, and
    /// deletion is left to a snapshot.
    pub fn record_bodies(
        &mut self,
        bodies: &[BodyAnswer],
        hunks: &[HunkAnswer],
        retry: RetryAfter,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        let answered: Vec<&str> = bodies
            .iter()
            .filter(|a| matches!(a.fetch, BodyFetch::Body { .. }))
            .map(|a| a.id.as_str())
            .chain(
                hunks
                    .iter()
                    .filter(|a| matches!(a.fetch, HunkFetch::Hunk(_)))
                    .map(|a| a.id.as_str()),
            )
            .collect();
        for answer in bodies {
            let outcome = match &answer.fetch {
                BodyFetch::NotFound if seen(&tx, &answer.id, &answered)? => {
                    mark_deleted(&tx, &answer.id)?;
                    continue;
                }
                BodyFetch::NotFound => Outcome::NotFound,
                BodyFetch::Failed(error) => Outcome::Failed(error),
                BodyFetch::Body { .. } => Outcome::Body,
            };
            if !attempt(&tx, &answer.id, &answer.want, outcome, retry)? {
                continue;
            }
            if let BodyFetch::Body { body, edited_at } = &answer.fetch {
                tx.execute(
                    "UPDATE comments SET body = ?2, body_at = coalesce(?3, created_at)
                     WHERE id = ?1
                       AND (body_at IS NULL
                            OR julianday(body_at) <= julianday(coalesce(?3, created_at)))",
                    params![answer.id, body, edited_at],
                )?;
                tx.execute(
                    &format!(
                        "DELETE FROM body_attempts WHERE comment_id = ?1
                           AND EXISTS (SELECT 1 FROM comments c WHERE c.id = ?1 AND {CURRENT})"
                    ),
                    [&answer.id],
                )?;
            }
        }
        for answer in hunks {
            let hunk = match &answer.fetch {
                HunkFetch::Hunk(hunk) => Some(hunk.as_str()),
                HunkFetch::NotFound => {
                    if seen(&tx, &answer.id, &answered)? {
                        mark_deleted(&tx, &answer.id)?;
                    }
                    None
                }
                HunkFetch::Failed(_) => {
                    hunk_failed(&tx, &answer.id, retry)?;
                    continue;
                }
            };
            tx.execute(
                &format!(
                    "UPDATE threads SET diff_hunk = coalesce(?2, diff_hunk), hunk_at = {NOW}
                     WHERE (repo, number, thread_id) =
                         (SELECT repo, number, thread_id FROM comments WHERE id = ?1)"
                ),
                params![answer.id, hunk],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Up to `limit` bodies the background drain wants: of open,
    /// unarchived PRs, not deleted, not current, past their backoff, and
    /// with fewer than [`MAX_BODY_TRIES`] attempts at their latest
    /// version. PRs with the newest activity first.
    pub fn wanted_bodies(&self, limit: usize) -> Result<Vec<WantedBody>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT p.repo, p.number, c.id, {WANT}
             FROM comments c JOIN prs p ON p.repo = c.repo AND p.number = c.number
             WHERE p.open AND NOT p.archived AND c.deleted_at IS NULL
               AND NOT {CURRENT} AND {}
             ORDER BY p.github_updated_at DESC, p.repo, p.number, c.created_at
             LIMIT ?1",
            may_try()
        ))?;
        let wanted = stmt
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
                Ok(WantedBody {
                    key: key_columns(row)?,
                    id: row.get(2)?,
                    want: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(wanted)
    }

    /// Up to `limit` hunks the background drain wants, of the PRs
    /// [`Store::wanted_bodies`] drains, past their backoff and with fewer
    /// than [`MAX_BODY_TRIES`] failures. PRs with the newest activity
    /// first.
    pub fn wanted_hunks(&self, limit: usize) -> Result<Vec<WantedHunk>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT p.repo, p.number, t.thread_id, c.id
             FROM threads t JOIN prs p ON p.repo = t.repo AND p.number = t.number
             {HUNK_COMMENT}
             WHERE p.open AND NOT p.archived AND {HUNK_WANTED} AND {}
             ORDER BY p.github_updated_at DESC, p.repo, p.number, t.rowid
             LIMIT ?1",
            may_try_hunk()
        ))?;
        let wanted = stmt
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
                Ok(WantedHunk {
                    key: key_columns(row)?,
                    thread: row.get(2)?,
                    id: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(wanted)
    }

    /// `key`'s comments whose bodies aren't current, deleted ones aside,
    /// each with its latest version, oldest first: what something that
    /// asks for the PR fetches, whatever their backoff or attempts.
    pub fn stale_bodies(&self, key: &PrKey) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT c.id, {WANT} FROM comments c
             WHERE c.repo = ?1 AND c.number = ?2 AND c.deleted_at IS NULL AND NOT {CURRENT}
             ORDER BY c.created_at, c.rowid"
        ))?;
        let stale = stmt
            .query_map(params![key.repo.to_string(), key.number], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(stale)
    }

    /// `key`'s review threads whose hunks are wanted, each with the
    /// comment to ask it of, whatever their backoff or failures.
    pub fn missing_hunks(&self, key: &PrKey) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT t.thread_id, c.id FROM threads t {HUNK_COMMENT}
             WHERE t.repo = ?1 AND t.number = ?2 AND {HUNK_WANTED}
             ORDER BY t.rowid"
        ))?;
        let missing = stmt
            .query_map(params![key.repo.to_string(), key.number], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(missing)
    }

    /// Whether every comment of `key` but the deleted ones has its body
    /// current.
    pub fn detail_current(&self, key: &PrKey) -> Result<bool> {
        Ok(self.stale_bodies(key)?.is_empty())
    }

    /// Where body attempts stand now: something that begins waiting takes
    /// this, and [`Store::detail_settled`] counts only attempts after it.
    pub fn attempt_cursor(&self) -> Result<i64> {
        let cursor = self
            .conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'body_attempts'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(cursor.unwrap_or(0))
    }

    /// Where the body of each of `ids` stands for a wait that began at
    /// `cursor`, by id, as [`Store::detail_settled`] decides it: only
    /// [`BodyWait::Loading`] isn't settled.
    pub fn body_waits(&self, ids: &[String], cursor: i64) -> Result<HashMap<String, BodyWait>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT c.deleted_at IS NOT NULL OR {CURRENT}
                    OR EXISTS (SELECT 1 FROM body_attempts a
                               WHERE a.comment_id = c.id AND a.id > ?2
                                 AND (a.error IS NULL OR a.not_found)),
                    (SELECT count(*) FROM body_attempts a
                     WHERE a.comment_id = c.id AND a.error IS NOT NULL AND a.id > ?2),
                    (SELECT a.error FROM body_attempts a
                     WHERE a.comment_id = c.id AND a.error IS NOT NULL AND a.id > ?2
                     ORDER BY a.id DESC LIMIT 1)
             FROM comments c WHERE c.id = ?1"
        ))?;
        let mut waits = HashMap::new();
        for id in ids {
            let row: Option<(bool, u32, Option<String>)> = stmt
                .query_row(params![id, cursor], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()?;
            let wait = match row {
                None | Some((true, ..)) => BodyWait::Settled,
                Some((false, failed, error)) if failed >= MAX_BODY_TRIES => {
                    BodyWait::Failed(error.unwrap_or_default())
                }
                Some(_) => BodyWait::Loading,
            };
            waits.insert(id.clone(), wait);
        }
        Ok(waits)
    }

    /// Whether each of `ids` is settled for something that began waiting
    /// at `cursor`, from [`Store::attempt_cursor`]: deleted, current,
    /// answered with a body (an older version included) or not found
    /// since, or failed [`MAX_BODY_TRIES`] times since. An id the store
    /// doesn't have is settled, since nothing can fetch it. Attempts
    /// before `cursor`, the background's included, don't count.
    pub fn detail_settled(&self, ids: &[String], cursor: i64) -> Result<bool> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT c.deleted_at IS NOT NULL OR {CURRENT}
                 OR EXISTS (SELECT 1 FROM body_attempts a
                            WHERE a.comment_id = c.id AND a.id > ?2
                              AND (a.error IS NULL OR a.not_found))
                 OR (SELECT count(*) FROM body_attempts a
                     WHERE a.comment_id = c.id AND a.error IS NOT NULL AND a.id > ?2)
                    >= {MAX_BODY_TRIES}
             FROM comments c WHERE c.id = ?1"
        ))?;
        for id in ids {
            let settled: Option<bool> = stmt
                .query_row(params![id, cursor], |row| row.get(0))
                .optional()?;
            if settled == Some(false) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Marks comment `id` deleted, as GitHub answered it not found.
fn mark_deleted(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE comments SET deleted_at = coalesce(deleted_at, {NOW}) WHERE id = ?1"),
        [id],
    )?;
    Ok(())
}

/// Whether a comment of the PR comment `id` is in, other than `id`, is
/// among `answered`: proof the token can still see the PR.
fn seen(tx: &Transaction<'_>, id: &str, answered: &[&str]) -> Result<bool> {
    let mut stmt = tx.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM comments c JOIN comments o
                        ON (o.repo, o.number) = (c.repo, c.number)
                        WHERE c.id = ?1 AND o.id = ?2)",
    )?;
    for other in answered.iter().filter(|&&other| other != id) {
        if stmt.query_row(params![id, other], |row| row.get(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// How an answered attempt at a body went.
#[derive(Clone, Copy)]
enum Outcome<'a> {
    Body,
    /// Not found, with nothing to show the comment is deleted rather than
    /// out of the token's sight: it settles the version.
    NotFound,
    Failed(&'a str),
}

/// Records an answered attempt at comment `id`'s body at version `want`,
/// and when it may be tried again. A not found uses up the version's
/// tries, so the background stops asking for it. `false`, writing
/// nothing, if the store doesn't have the comment.
fn attempt(
    tx: &Transaction<'_>,
    id: &str,
    want: &str,
    outcome: Outcome<'_>,
    retry: RetryAfter,
) -> Result<bool> {
    let row: Option<(Option<String>, u32)> = tx
        .query_row(
            "SELECT body_tried, body_tries FROM comments WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((last_want, so_far)) = row else {
        return Ok(false);
    };
    let tries = match outcome {
        Outcome::NotFound => MAX_BODY_TRIES,
        _ if last_want.as_deref() == Some(want) => so_far.saturating_add(1),
        _ => 1,
    };
    let (error, not_found) = match outcome {
        Outcome::Body => (None, false),
        Outcome::NotFound => (Some("not found"), true),
        Outcome::Failed(error) => (Some(error), false),
    };
    let delay = format!("+{} seconds", retry.after(tries).as_secs());
    tx.execute(
        "UPDATE comments SET body_tried = ?2, body_tries = ?3,
             body_retry_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?4)
         WHERE id = ?1",
        params![id, want, tries, delay],
    )?;
    tx.execute(
        "INSERT INTO body_attempts (comment_id, want, error, not_found)
         VALUES (?1, ?2, ?3, ?4)",
        params![id, want, error, not_found],
    )?;
    Ok(true)
}

/// Records a failed fetch of the hunk of comment `id`'s thread, and when
/// it may be tried again.
fn hunk_failed(tx: &Transaction<'_>, id: &str, retry: RetryAfter) -> Result<()> {
    let row: Option<(String, u32, String, u32)> = tx
        .query_row(
            "SELECT t.repo, t.number, t.thread_id, t.hunk_tries FROM threads t
             JOIN comments c ON (c.repo, c.number, c.thread_id) = (t.repo, t.number, t.thread_id)
             WHERE c.id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((repo, number, thread, failed)) = row else {
        return Ok(());
    };
    let tries = failed.saturating_add(1);
    let delay = format!("+{} seconds", retry.after(tries).as_secs());
    tx.execute(
        "UPDATE threads SET hunk_tries = ?4,
             hunk_retry_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?5)
         WHERE repo = ?1 AND number = ?2 AND thread_id = ?3",
        params![repo, number, thread, tries, delay],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use sanic_core::pr::{Comment, Placement, Thread};

    use super::*;
    use crate::{MIGRATIONS, tests::snapshot};

    const T0: &str = "2026-01-01T00:00:00Z";
    const T1: &str = "2026-01-01T00:01:00Z";
    const T2: &str = "2026-01-01T00:02:00Z";

    fn comment(id: &str, body: &str, edited_at: Option<&str>) -> Comment {
        Comment {
            id: id.into(),
            author: "bob".into(),
            body: body.into(),
            created_at: T0.into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            reactions: vec![],
            edited_at: edited_at.map(Into::into),
            body_state: BodyState::Current,
        }
    }

    /// The fixture PR with review thread `t1`, of `comments`, its hunk
    /// `hunk`.
    fn with(comments: Vec<Comment>, hunk: Option<&str>) -> PrSnapshot {
        PrSnapshot {
            threads: vec![Thread {
                id: "t1".into(),
                path: Some("src/lib.rs".into()),
                line: Some(3),
                resolved: false,
                diff_hunk: hunk.map(Into::into),
                place: Placement::default(),
                comments,
                first_id: None,
                complete: false,
            }],
            ..snapshot()
        }
    }

    /// `with` as a summary has it: no bodies or hunk.
    fn summary(comments: Vec<Comment>) -> PrSnapshot {
        let blank = comments
            .into_iter()
            .map(|c| Comment {
                body: String::new(),
                ..c
            })
            .collect();
        with(blank, None)
    }

    /// Each comment's body and state, as `threads()` reads them.
    fn bodies(store: &Store) -> Vec<(String, String, BodyState)> {
        store
            .threads(&snapshot().key)
            .unwrap()
            .into_iter()
            .flat_map(|t| t.comments)
            .map(|c| (c.id, c.body, c.body_state))
            .collect()
    }

    fn body(id: &str, want: &str, body: &str, edited_at: Option<&str>) -> BodyAnswer {
        BodyAnswer {
            id: id.into(),
            want: want.into(),
            fetch: BodyFetch::Body {
                body: body.into(),
                edited_at: edited_at.map(Into::into),
            },
        }
    }

    fn failed(id: &str, want: &str) -> BodyAnswer {
        BodyAnswer {
            id: id.into(),
            want: want.into(),
            fetch: BodyFetch::Failed("FORBIDDEN".into()),
        }
    }

    fn wanted(store: &Store) -> Vec<(String, String)> {
        store
            .wanted_bodies(10)
            .unwrap()
            .into_iter()
            .map(|w| (w.id, w.want))
            .collect()
    }

    /// Lets every comment be tried again now.
    fn backoff_passes(store: &Store) {
        store
            .conn
            .execute_batch(
                "UPDATE comments SET body_retry_at = '2000-01-01T00:00:00Z';
                 UPDATE threads SET hunk_retry_at = '2000-01-01T00:00:00Z';",
            )
            .unwrap();
    }

    fn state(id: &str, body: &str, state: BodyState) -> (String, String, BodyState) {
        (id.into(), body.into(), state)
    }

    #[test]
    fn retries_back_off() {
        let cap = Duration::from_secs(300);
        let background = RetryAfter::Background { cap };
        assert_eq!(
            (1..=4)
                .map(|n| background.after(n).as_secs())
                .collect::<Vec<_>>(),
            [60, 120, 240, 300]
        );
        assert_eq!(
            (1..=3)
                .map(|n| RetryAfter::Asked.after(n).as_secs())
                .collect::<Vec<_>>(),
            [5, 15, 45]
        );
    }

    /// How many migrations come before the one that tracks bodies.
    fn before_bodies() -> usize {
        MIGRATIONS
            .iter()
            .position(|sql| sql.contains("CREATE TABLE body_attempts"))
            .unwrap()
    }

    #[test]
    fn the_migration_leaves_every_body_current() {
        let conn = Connection::open_in_memory().unwrap();
        let before = before_bodies();
        for sql in &MIGRATIONS[..before] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", u32::try_from(before).unwrap())
            .unwrap();
        conn.execute_batch(
            "INSERT INTO prs (repo, number, title, url, author, head_sha, base_sha, is_draft,
                              review_requested, profile, first_seen_at, updated_at)
             VALUES ('org/repo', 7, 't', 'u', 'alice', 'h1', 'b1', 0, 0, 'default', 'x', 'x');
             INSERT INTO threads (repo, number, thread_id, resolved)
             VALUES ('org/repo', 7, 't1', 0);
             INSERT INTO comments (id, repo, number, thread_id, author, body, created_at)
             VALUES ('c1', 'org/repo', 7, 't1', 'bob', 'why?', '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        let store = Store::init(conn).unwrap();
        assert_eq!(bodies(&store), [state("c1", "why?", BodyState::Current)]);
        assert!(store.detail_current(&snapshot().key).unwrap());
        assert!(wanted(&store).is_empty());
    }

    #[test]
    fn a_full_snapshot_stores_every_body_current() {
        let mut store = Store::open_in_memory().unwrap();
        let snap = with(
            vec![comment("c1", "why?", None), comment("c2", "how?", Some(T1))],
            None,
        );
        store.record(&snap, "me", "default", &[]).unwrap();
        let current = [
            state("c1", "why?", BodyState::Current),
            state("c2", "how?", BodyState::Current),
        ];
        assert_eq!(bodies(&store), current);
        // An edit fetched in full is current too.
        let snap = with(
            vec![
                comment("c1", "why?", None),
                comment("c2", "how so?", Some(T2)),
            ],
            None,
        );
        store.record(&snap, "me", "default", &[]).unwrap();
        assert_eq!(
            bodies(&store)[1],
            state("c2", "how so?", BodyState::Current)
        );
        assert_eq!(
            store.threads(&snap.key).unwrap()[0].comments[1]
                .edited_at
                .as_deref(),
            Some(T2)
        );
    }

    #[test]
    fn a_summary_never_touches_a_body_or_hunk() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot().key;
        store
            .record(
                &with(vec![comment("c1", "why?", None)], Some("@@ hunk")),
                "me",
                "default",
                &[],
            )
            .unwrap();
        // Unchanged, a new comment, and then an edit.
        store
            .record_summary(
                &summary(vec![comment("c1", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        assert_eq!(bodies(&store), [state("c1", "why?", BodyState::Current)]);
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some(T1)), comment("c2", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        assert_eq!(
            bodies(&store),
            [
                state("c1", "why?", BodyState::Old),
                state("c2", "", BodyState::Missing)
            ]
        );
        assert_eq!(
            store.threads(&key).unwrap()[0].diff_hunk.as_deref(),
            Some("@@ hunk")
        );
        assert_eq!(
            store.stale_bodies(&key).unwrap(),
            [("c1".into(), T1.into()), ("c2".into(), T0.into())]
        );
        assert!(!store.detail_current(&key).unwrap());
        // The new comment's id is seen, as from a full snapshot.
        assert!(
            store
                .known(&key)
                .unwrap()
                .unwrap()
                .comment_ids
                .contains("c2")
        );
    }

    #[test]
    fn a_detail_fills_in_bodies_forward_only_and_never_inserts() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot().key;
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some(T2)), comment("c2", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        store
            .record_bodies(
                &[
                    body("c1", T2, "edited", Some(T2)),
                    body("c2", T0, "first", None),
                    body("unknown", T0, "nowhere", None),
                ],
                &[],
                RetryAfter::Asked,
            )
            .unwrap();
        assert_eq!(
            bodies(&store),
            [
                state("c1", "edited", BodyState::Current),
                state("c2", "first", BodyState::Current)
            ]
        );
        assert!(store.detail_current(&key).unwrap());
        let count: u32 = store
            .conn
            .query_row("SELECT count(*) FROM comments", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
        // An answer older than the body held, as a lagging replica's.
        store
            .record_bodies(&[body("c1", T2, "older", Some(T1))], &[], RetryAfter::Asked)
            .unwrap();
        assert_eq!(bodies(&store)[0], state("c1", "edited", BodyState::Current));
    }

    #[test]
    fn an_answer_older_than_asked_is_held_as_old_and_counts_an_attempt() {
        let mut store = Store::open_in_memory().unwrap();
        let cap = Duration::from_secs(600);
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some(T2))]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        assert_eq!(wanted(&store), [("c1".into(), T2.into())]);
        for n in 1..=MAX_BODY_TRIES {
            store
                .record_bodies(
                    &[body("c1", T2, "earlier", Some(T1))],
                    &[],
                    RetryAfter::Background { cap },
                )
                .unwrap();
            assert_eq!(bodies(&store), [state("c1", "earlier", BodyState::Old)]);
            // Backing off, then wanted until it's had its tries.
            assert!(wanted(&store).is_empty(), "try {n}");
            backoff_passes(&store);
            assert_eq!(wanted(&store).is_empty(), n == MAX_BODY_TRIES, "try {n}");
        }
        // Something that asks still gets it.
        assert_eq!(
            store.stale_bodies(&snapshot().key).unwrap(),
            [("c1".into(), T2.into())]
        );
        // An edit is a new version, with tries of its own.
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some("2026-01-01T00:03:00Z"))]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        assert_eq!(
            wanted(&store),
            [("c1".into(), "2026-01-01T00:03:00Z".into())]
        );
    }

    fn not_found(id: &str, want: &str) -> BodyAnswer {
        BodyAnswer {
            id: id.into(),
            want: want.into(),
            fetch: BodyFetch::NotFound,
        }
    }

    #[test]
    fn a_failed_id_backs_off_and_not_found_beside_an_answer_marks_it_deleted() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_summary(
                &summary(vec![
                    comment("c1", "", None),
                    comment("c2", "", None),
                    comment("c3", "", None),
                ]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        store
            .record_bodies(
                &[
                    failed("c1", T0),
                    not_found("c2", T0),
                    body("c3", T0, "hi", None),
                ],
                &[],
                RetryAfter::Asked,
            )
            .unwrap();
        assert!(wanted(&store).is_empty());
        backoff_passes(&store);
        assert_eq!(wanted(&store), [("c1".into(), T0.into())]);
        assert_eq!(
            bodies(&store),
            [
                state("c1", "", BodyState::Missing),
                state("c3", "hi", BodyState::Current)
            ]
        );
        assert_eq!(
            store.stale_bodies(&snapshot().key).unwrap(),
            [("c1".into(), T0.into())]
        );
    }

    #[test]
    fn not_found_with_nothing_else_answered_settles_without_deleting() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot().key;
        store
            .record_summary(
                &summary(vec![comment("c1", "", None), comment("c2", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        // An answer from another PR proves nothing about this one.
        let other = PrKey {
            number: 8,
            ..key.clone()
        };
        let mut elsewhere = summary(vec![comment("x1", "", None)]);
        elsewhere.key = other;
        store
            .record_summary(&elsewhere, "me", "default", &[])
            .unwrap();
        let cursor = store.attempt_cursor().unwrap();
        store
            .record_bodies(
                &[
                    not_found("c1", T0),
                    failed("c2", T0),
                    body("x1", T0, "elsewhere", None),
                ],
                &[HunkAnswer {
                    id: "c1".into(),
                    fetch: HunkFetch::NotFound,
                }],
                RetryAfter::Asked,
            )
            .unwrap();
        assert_eq!(
            bodies(&store),
            [
                state("c1", "", BodyState::Missing),
                state("c2", "", BodyState::Missing)
            ]
        );
        // c1's version is settled: neither drained nor waited on.
        backoff_passes(&store);
        assert_eq!(wanted(&store), [("c2".into(), T0.into())]);
        assert!(store.detail_settled(&["c1".to_owned()], cursor).unwrap());
        assert!(!store.detail_settled(&["c2".to_owned()], cursor).unwrap());
        // The hunk is answered, its thread kept.
        assert!(store.missing_hunks(&key).unwrap().is_empty());
        // An edit is a new version, asked for again.
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some(T1)), comment("c2", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        backoff_passes(&store);
        assert!(wanted(&store).contains(&("c1".into(), T1.into())));
    }

    #[test]
    fn the_drain_leaves_out_closed_and_archived_prs() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot().key;
        store
            .record_summary(
                &summary(vec![comment("c1", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        store
            .conn
            .execute("UPDATE threads SET diff_hunk = NULL, hunk_at = NULL", [])
            .unwrap();
        assert_eq!(wanted(&store).len(), 1);
        assert_eq!(store.wanted_hunks(10).unwrap().len(), 1);
        store.set_archived(&key, true, "me").unwrap();
        assert!(wanted(&store).is_empty());
        assert!(store.wanted_hunks(10).unwrap().is_empty());
        store.set_archived(&key, false, "me").unwrap();
        store.keep_open(&[]).unwrap();
        assert!(wanted(&store).is_empty());
        assert!(store.wanted_hunks(10).unwrap().is_empty());
        // Asked for, a closed PR's are fetched.
        assert_eq!(store.stale_bodies(&key).unwrap().len(), 1);
        assert_eq!(store.missing_hunks(&key).unwrap().len(), 1);
    }

    #[test]
    fn a_hunk_answer_null_included_isnt_asked_again() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot().key;
        store
            .record_summary(
                &summary(vec![comment("c1", "", None), comment("c2", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        let hunks = |store: &Store| -> Vec<(String, String)> {
            store
                .wanted_hunks(10)
                .unwrap()
                .into_iter()
                .map(|w| (w.thread, w.id))
                .collect()
        };
        assert_eq!(hunks(&store), [("t1".into(), "c1".into())]);
        assert_eq!(
            store.missing_hunks(&key).unwrap(),
            [("t1".into(), "c1".into())]
        );
        // A failure backs off on the thread's own count, and isn't an
        // attempt at c1's body.
        let fail = || HunkAnswer {
            id: "c1".into(),
            fetch: HunkFetch::Failed("FORBIDDEN".into()),
        };
        let cursor = store.attempt_cursor().unwrap();
        for n in 1..=MAX_BODY_TRIES {
            store
                .record_bodies(&[], &[fail()], RetryAfter::Asked)
                .unwrap();
            assert!(hunks(&store).is_empty(), "try {n}");
            backoff_passes(&store);
            assert_eq!(hunks(&store).is_empty(), n == MAX_BODY_TRIES, "try {n}");
        }
        assert_eq!(store.attempt_cursor().unwrap(), cursor);
        assert_eq!(wanted(&store).len(), 2);
        // Something that asks still gets it.
        assert_eq!(store.missing_hunks(&key).unwrap().len(), 1);
        let not_found = HunkAnswer {
            id: "c1".into(),
            fetch: HunkFetch::NotFound,
        };
        store
            .record_bodies(&[], &[not_found], RetryAfter::Asked)
            .unwrap();
        assert!(hunks(&store).is_empty());
        assert!(store.missing_hunks(&key).unwrap().is_empty());
        assert_eq!(store.threads(&key).unwrap()[0].diff_hunk, None);

        // A full snapshot's hunk is kept by the summaries after it.
        store
            .record(
                &with(vec![comment("c1", "a", None)], Some("@@ h")),
                "me",
                "default",
                &[],
            )
            .unwrap();
        store
            .record_summary(
                &summary(vec![comment("c1", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        assert_eq!(
            store.threads(&key).unwrap()[0].diff_hunk.as_deref(),
            Some("@@ h")
        );
    }

    #[test]
    fn settled_counts_only_answers_since_the_wait_began() {
        let mut store = Store::open_in_memory().unwrap();
        let cap = Duration::from_secs(600);
        store
            .record_summary(
                &summary(vec![comment("c1", "", None), comment("c2", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        let ids = ["c1".to_owned(), "c2".to_owned()];
        let before = store.attempt_cursor().unwrap();
        // The background used up c1's tries before anything asked.
        for _ in 0..MAX_BODY_TRIES {
            store
                .record_bodies(&[failed("c1", T0)], &[], RetryAfter::Background { cap })
                .unwrap();
        }
        let asked = store.attempt_cursor().unwrap();
        // A wait from before those tries counts them; one from after
        // doesn't.
        store
            .record_bodies(&[body("c2", T0, "there", None)], &[], RetryAfter::Asked)
            .unwrap();
        assert!(store.detail_settled(&ids, before).unwrap());
        assert!(!store.detail_settled(&ids, asked).unwrap());
        for n in 1..=MAX_BODY_TRIES {
            assert!(!store.detail_settled(&ids, asked).unwrap(), "try {n}");
            store
                .record_bodies(&[failed("c1", T0)], &[], RetryAfter::Asked)
                .unwrap();
        }
        assert!(store.detail_settled(&ids, asked).unwrap());
    }

    #[test]
    fn an_older_body_since_the_wait_began_settles_it() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some(T2))]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        let ids = ["c1".to_owned()];
        let cursor = store.attempt_cursor().unwrap();
        assert!(!store.detail_settled(&ids, cursor).unwrap());
        store
            .record_bodies(
                &[body("c1", T2, "earlier", Some(T1))],
                &[],
                RetryAfter::Asked,
            )
            .unwrap();
        assert_eq!(bodies(&store), [state("c1", "earlier", BodyState::Old)]);
        assert!(store.detail_settled(&ids, cursor).unwrap());
        // A wait that began after it waits for a newer answer.
        let later = store.attempt_cursor().unwrap();
        assert!(!store.detail_settled(&ids, later).unwrap());
    }

    #[test]
    fn a_wait_settles_on_an_answer_or_enough_failures_since_it_began() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot().key;
        store
            .record_summary(
                &summary(vec![
                    comment("c1", "", None),
                    comment("c2", "", None),
                    comment("c3", "", None),
                ]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        // Failures before the wait began don't count toward it.
        for _ in 0..MAX_BODY_TRIES {
            store
                .record_bodies(&[failed("c2", T0)], &[], RetryAfter::Asked)
                .unwrap();
        }
        let cursor = store.attempt_cursor().unwrap();
        let ids: Vec<String> = ["c1", "c2", "c3", "gone"].map(String::from).to_vec();
        let waits = |store: &Store| {
            let waits = store.body_waits(&ids, cursor).unwrap();
            ids.iter().map(|id| waits[id].clone()).collect::<Vec<_>>()
        };
        assert_eq!(
            waits(&store),
            [
                BodyWait::Loading,
                BodyWait::Loading,
                BodyWait::Loading,
                BodyWait::Settled
            ]
        );
        assert_eq!(
            store.settled_context(&key, "me", &ids, cursor).unwrap(),
            None
        );
        store
            .record_bodies(
                &[body("c1", T0, "old", None), failed("c2", T0)],
                &[],
                RetryAfter::Asked,
            )
            .unwrap();
        for _ in 1..MAX_BODY_TRIES {
            store
                .record_bodies(&[failed("c2", T0)], &[], RetryAfter::Asked)
                .unwrap();
        }
        let mut answered = waits(&store);
        answered.truncate(3);
        assert_eq!(
            answered,
            [
                BodyWait::Settled,
                BodyWait::Failed("FORBIDDEN".into()),
                BodyWait::Loading
            ]
        );
        assert!(!store.detail_settled(&ids, cursor).unwrap());
        // c3 answered not found alone: settled too, and the context is read.
        store
            .record_bodies(&[not_found("c3", T0)], &[], RetryAfter::Asked)
            .unwrap();
        let ctx = store
            .settled_context(&key, "me", &ids, cursor)
            .unwrap()
            .expect("settled")
            .expect("stored");
        let states: Vec<_> = ctx.threads[0]
            .comments
            .iter()
            .map(|c| (c.id.as_str(), c.body_state))
            .collect();
        assert_eq!(
            states,
            [
                ("c1", BodyState::Current),
                ("c2", BodyState::Missing),
                ("c3", BodyState::Missing)
            ]
        );
        // A PR not stored is settled and has no context.
        let other = PrKey {
            number: 99,
            ..key.clone()
        };
        assert_eq!(
            store.settled_context(&other, "me", &[], cursor).unwrap(),
            Some(None)
        );
    }

    #[test]
    fn deleted_and_unknown_ids_are_settled() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_summary(
                &summary(vec![comment("c1", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        let cursor = store.attempt_cursor().unwrap();
        let ids = ["c1".to_owned(), "gone".to_owned()];
        assert!(!store.detail_settled(&ids, cursor).unwrap());
        store
            .record_bodies(&[not_found("c1", T0)], &[], RetryAfter::Asked)
            .unwrap();
        assert!(store.detail_settled(&ids, cursor).unwrap());
    }

    #[test]
    fn a_full_snapshot_clears_the_attempts_at_its_bodies() {
        let mut store = Store::open_in_memory().unwrap();
        let cap = Duration::from_secs(600);
        store
            .record_summary(
                &summary(vec![comment("c1", "", None)]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        let cursor = store.attempt_cursor().unwrap();
        for _ in 0..MAX_BODY_TRIES {
            store
                .record_bodies(&[failed("c1", T0)], &[], RetryAfter::Background { cap })
                .unwrap();
        }
        let count = |store: &Store| -> u32 {
            store
                .conn
                .query_row("SELECT count(*) FROM body_attempts", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(count(&store), MAX_BODY_TRIES);
        store
            .record(
                &with(vec![comment("c1", "why?", Some(T1))], None),
                "me",
                "default",
                &[],
            )
            .unwrap();
        assert_eq!(count(&store), 0);
        assert!(store.detail_settled(&["c1".to_owned()], cursor).unwrap());
        // An edit after it gets fresh tries.
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some(T2))]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        backoff_passes(&store);
        assert_eq!(wanted(&store), [("c1".into(), T2.into())]);
        assert!(!store.detail_settled(&["c1".to_owned()], cursor).unwrap());
    }

    #[test]
    fn a_hunk_is_asked_of_the_oldest_comment_left() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot().key;
        let mut later = comment("c2", "", None);
        later.created_at = T1.into();
        store
            .record_summary(
                &summary(vec![comment("c1", "", None), later]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        store
            .record_bodies(
                &[not_found("c1", T0), body("c2", T1, "", None)],
                &[],
                RetryAfter::Asked,
            )
            .unwrap();
        assert_eq!(
            store.missing_hunks(&key).unwrap(),
            [("t1".into(), "c2".into())]
        );
        assert_eq!(store.wanted_hunks(10).unwrap()[0].id, "c2");
    }

    #[test]
    fn a_time_sqlite_cant_read_counts_as_current() {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some("not a time"))]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE comments SET body = 'why?', body_at = 'not a time either'",
                [],
            )
            .unwrap();
        assert_eq!(bodies(&store), [state("c1", "why?", BodyState::Current)]);
        assert!(wanted(&store).is_empty());
        assert!(store.detail_current(&snapshot().key).unwrap());
    }

    #[test]
    fn a_summary_leaves_edit_times_alone_until_a_full_snapshot_since_they_were_kept() {
        let conn = Connection::open_in_memory().unwrap();
        let before = before_bodies();
        for sql in &MIGRATIONS[..before] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", u32::try_from(before).unwrap())
            .unwrap();
        conn.execute_batch(
            "INSERT INTO prs (repo, number, title, url, author, head_sha, base_sha, is_draft,
                              review_requested, profile, first_seen_at, updated_at)
             VALUES ('org/repo', 7, 't', 'u', 'alice', 'h1', 'b1', 0, 0, 'default', 'x', 'x');
             INSERT INTO threads (repo, number, thread_id, path, resolved)
             VALUES ('org/repo', 7, 't1', 'src/lib.rs', 0);
             INSERT INTO comments (id, repo, number, thread_id, author, body, created_at)
             VALUES ('c1', 'org/repo', 7, 't1', 'bob', 'edited', '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        let mut store = Store::init(conn).unwrap();
        // c1 was edited before the upgrade, and fetched since in full.
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some(T1))]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        assert_eq!(bodies(&store), [state("c1", "edited", BodyState::Current)]);
        // A full snapshot records its edit time; summaries track edits from
        // then on.
        store
            .record(
                &with(vec![comment("c1", "edited", Some(T1))], None),
                "me",
                "default",
                &[],
            )
            .unwrap();
        store
            .record_summary(
                &summary(vec![comment("c1", "", Some(T2))]),
                "me",
                "default",
                &[],
            )
            .unwrap();
        assert_eq!(bodies(&store), [state("c1", "edited", BodyState::Old)]);
    }
}
