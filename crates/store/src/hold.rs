//! The `.claude` hold: what each PR's changes reach under `.claude`, and
//! how far each check of a head on a base has got. See
//! [`sanic_core::hold`].

use std::collections::BTreeSet;

use color_eyre::eyre::{Result, WrapErr};
use rusqlite::{
    Connection, OptionalExtension, Params, Row, Transaction, TransactionBehavior, params,
    params_from_iter, types::Value,
};
use sanic_core::{
    hold::{ClaudeFinding, ClaudeHold, Finding, HeadCheck, Shown},
    pr::{PrKey, PrSnapshot, is_login},
    repo::RepoName,
    run::QueuedRun,
};

use crate::{NOW, Store, overview::key_columns};

/// The branches you trust as the last `serve` had them; see
/// [`Store::trust_bases`].
const TRUSTED_BASES_KEY: &str = "claude.trusted_bases";

/// A check of the head beyond both its base and the default branch.
const DONE: &str = "done, beneath it too";
/// One from a version that checked it beyond its base only. It counts as not
/// made, but for your own PRs; see [`Store::recheck`].
const DONE_ON_BASE: &str = "done";
/// One that was made before the branches you trust changed, in a way that may
/// change what it comes to. It counts as not made, but isn't said never to have been.
const OUTDATED: &str = "done, by another trust";
const FAILED: &str = "failed";

/// Why a review is held for what's beneath its PR alone.
const BENEATH: &str = "its base branch has `.claude` changes that the default branch doesn't";

/// SQL that's true when a check of the PR in `repo` and `number`, at `head` on
/// `base`, SQL for their columns, found `.claude` changes the hold is for: in
/// the PR's own, at any head, or beneath that head.
fn claude_found(repo: &str, number: &str, base: &str, head: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM claude_holds h WHERE h.repo = {repo} AND h.number = {number})
          OR EXISTS (SELECT 1 FROM claude_beneath b
                     WHERE b.repo = {repo} AND b.number = {number}
                           AND b.base_sha = {base} AND b.head_sha = {head}))"
    )
}

/// SQL that's true when an automatic review of the PR in `repo` and
/// `number`, at `head` on `base`, SQL for their columns, is held for
/// `.claude`: something reaches it, or that check isn't done.
pub(crate) fn claude_held(repo: &str, number: &str, base: &str, head: &str) -> String {
    let found = claude_found(repo, number, base, head);
    format!(
        "({found}
          OR NOT EXISTS (SELECT 1 FROM claude_checks c
                         WHERE c.repo = {repo} AND c.number = {number}
                               AND c.base_sha = {base} AND c.head_sha = {head}
                               AND c.state = '{DONE}'))"
    )
}

/// SQL that's true when the `.claude` hold keeps an automatic review of
/// the PR in `repo` and `number`, at `head` on `base`, SQL for their
/// columns, from starting by itself: something reaches `.claude`, or that
/// check failed. Unlike [`claude_held`], a check not made yet isn't
/// enough: the review starts once it passes.
pub(crate) fn claude_blocked(repo: &str, number: &str, base: &str, head: &str) -> String {
    let found = claude_found(repo, number, base, head);
    format!(
        "({found}
          OR EXISTS (SELECT 1 FROM claude_checks c
                     WHERE c.repo = {repo} AND c.number = {number}
                           AND c.base_sha = {base} AND c.head_sha = {head}
                           AND c.state = '{FAILED}'))"
    )
}

/// Marks `snap`'s head on its base checked when it's `me`'s own PR, which
/// the hold leaves alone: it's only for reviews of other people's.
pub(crate) fn skip_own(tx: &Transaction<'_>, snap: &PrSnapshot, me: &str) -> Result<()> {
    if is_login(&snap.author, me) {
        set_check(tx, &snap.key, &snap.base_sha, &snap.head_sha, DONE, None)?;
    }
    Ok(())
}

/// What a PR is merged into, and the profile whose word on that counts, as last
/// recorded: a check goes by both.
pub(crate) fn merges_into(tx: &Connection, key: &PrKey) -> Result<Option<MergesInto>> {
    Ok(tx
        .query_row(
            "SELECT base_ref, profile FROM prs WHERE repo = ?1 AND number = ?2",
            params![key.repo.to_string(), key.number],
            |row| {
                Ok(MergesInto {
                    branch: row.get(0)?,
                    profile: row.get(1)?,
                })
            },
        )
        .optional()?)
}

/// See [`Store::merges_into`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergesInto {
    /// `None` if that's not on record.
    pub branch: Option<String>,
    pub profile: String,
}

/// Whether a check that's done lets a review go that waited for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Release {
    No,
    /// One Review all left started.
    AfterCheck,
    /// One you started, which had to be checked again.
    Started,
}

/// The branches [`Store::trust_bases`] last recorded.
fn trusted(tx: &Connection) -> Result<BTreeSet<(String, String)>> {
    let known: Option<String> = tx
        .query_row(
            "SELECT value FROM poll_state WHERE key = ?1",
            [TRUSTED_BASES_KEY],
            |row| row.get(0),
        )
        .optional()?;
    known
        .map(|known| serde_json::from_str(&known))
        .transpose()
        .wrap_err("reading the branches you trust")
        .map(Option::unwrap_or_default)
}

/// Has the review queued for `snap`'s head go by its base as just recorded,
/// and be checked again if that isn't what it went by, or if the PR `was` to be
/// merged into a branch you trust, or is now, and it isn't the same one. Its
/// place in the queue and what you asked for stay.
pub(crate) fn follow_base(
    tx: &Transaction<'_>,
    snap: &PrSnapshot,
    was: Option<&MergesInto>,
) -> Result<()> {
    let now = merges_into(tx, &snap.key)?;
    let (repo, number) = (snap.key.repo.to_string(), snap.key.number);
    // Whatever a check of the same two commits comes to depends on nothing else.
    let (left, onto) = if was.is_some() && was != now.as_ref() {
        let trust = trusted(tx)?;
        let base = |into: Option<&MergesInto>| {
            let into = into.cloned()?;
            let branch = into.branch?;
            trust
                .contains(&(into.profile, branch.clone()))
                .then_some(branch)
        };
        (base(was), base(now.as_ref()))
    } else {
        (None, None)
    };
    let elsewhere = left != onto;
    for (branch, change) in [(&left, Trust::Lost), (&onto, Trust::Gained)] {
        if elsewhere && branch.is_some() {
            let its = "repo = ?1 AND number = ?2";
            outdate(tx, its, params![repo, number], change)?;
        }
    }
    let queued: Option<(i64, String)> = tx
        .query_row(
            "SELECT id, base_sha FROM runs
             WHERE repo = ?1 AND number = ?2 AND head_sha = ?3 AND kind = 'review'
                   AND status = 'queued'",
            params![repo, number, snap.head_sha],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((run, base)) = queued
        && (elsewhere || base != snap.base_sha)
    {
        // One made when it was last on that base says nothing of now.
        tx.execute(
            "DELETE FROM claude_checks
             WHERE repo = ?1 AND number = ?2 AND base_sha = ?3 AND head_sha = ?4",
            params![repo, number, snap.base_sha, snap.head_sha],
        )?;
        check_again(tx, run, &snap.base_sha)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trust {
    Gained,
    Lost,
}

/// Has the checks of the PRs `which` picks, SQL that takes `params`, count as
/// not made if they'd come to something else now that you trust what they're
/// merged into, or don't any more. One that found nothing would find no more
/// with more trust; one that failed may not fail again. What one found beneath its
/// PR goes if it may be on a branch you trust now: whatever starts next is checked
/// first.
fn outdate(tx: &Connection, which: &str, params: impl Params + Copy, change: Trust) -> Result<()> {
    let beneath = "(repo, number, base_sha, head_sha) IN
                   (SELECT repo, number, base_sha, head_sha FROM claude_beneath)";
    let changed = match change {
        Trust::Gained => beneath,
        Trust::Lost => "TRUE",
    };
    tx.execute(
        &format!(
            "UPDATE claude_checks SET state = '{OUTDATED}'
             WHERE {which} AND (state = '{FAILED}' OR state = '{DONE}' AND {changed})"
        ),
        params,
    )?;
    if change == Trust::Gained {
        tx.execute(&format!("DELETE FROM claude_beneath WHERE {which}"), params)?;
    }
    Ok(())
}

/// `runs.start_after_check` of a review that Review all left started.
pub(crate) const LEFT: i64 = 1;
/// Of one you started that has to be checked again. Unlike the former it doesn't
/// outlast `serve`: neither does a start like that.
const AGAIN: i64 = 2;

/// Has the head of review `run` checked again, on `base` from now on. One you
/// started waits for that, as Review all left's do, and then starts unless it
/// finds what you weren't shown.
pub(crate) fn check_again(tx: &Connection, run: i64, base: &str) -> Result<()> {
    tx.execute(
        "UPDATE runs SET base_sha = ?2, recheck = 1,
             start_after_check = CASE WHEN start_after_check = 0 AND by_hand_live THEN ?3
                                      ELSE start_after_check END,
             by_hand_live = 0
         WHERE id = ?1",
        params![run, base, AGAIN],
    )?;
    Ok(())
}

/// What holds `key`'s `head` on `base` for `.claude` as things stand, from its
/// own changes or not.
pub(crate) fn holds_now(tx: &Connection, key: &PrKey, base: &str, head: &str) -> Result<Shown> {
    let mut stmt = tx.prepare_cached(
        "SELECT path, link FROM claude_holds WHERE repo = ?1 AND number = ?2
         UNION SELECT path, link FROM claude_beneath
               WHERE repo = ?1 AND number = ?2 AND base_sha = ?3 AND head_sha = ?4",
    )?;
    let found = stmt
        .query_map(
            params![key.repo.to_string(), key.number, base, head],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let failed = matches!(head_check(tx, key, base, head)?, HeadCheck::Failed(_));
    Ok(Shown {
        found,
        failed,
        unchecked: false,
    })
}

/// See [`Store::head_check`].
fn head_check(tx: &Connection, key: &PrKey, base: &str, head: &str) -> Result<HeadCheck> {
    let row: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT state, error FROM claude_checks
             WHERE repo = ?1 AND number = ?2 AND base_sha = ?3 AND head_sha = ?4",
            params![key.repo.to_string(), key.number, base, head],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((state, _)) if state == DONE => HeadCheck::Done,
        Some((state, error)) if state == FAILED => HeadCheck::Failed(error.unwrap_or_default()),
        _ => HeadCheck::Pending,
    })
}

/// What `past`, a run's `started_past`, says you had been shown when you started
/// it; `None` if you haven't, or before anything could be shown.
pub(crate) fn started_past(past: Option<&str>) -> Result<Option<Shown>> {
    past.map(serde_json::from_str)
        .transpose()
        .wrap_err("reading what a review was started past")
}

impl Store {
    /// The check of `key`'s `head` on `base`; [`HeadCheck::Pending`] for
    /// one not made yet.
    pub fn head_check(&self, key: &PrKey, base: &str, head: &str) -> Result<HeadCheck> {
        head_check(&self.conn, key, base, head)
    }

    /// Has heads checked again whose check may come to something else now: those
    /// of queued reviews that something reached `.claude` from beneath, which
    /// may be on the default branch by now, and all that an older version checked
    /// beyond their base only. That's not for `me`'s own PRs, which the hold leaves alone.
    pub fn recheck(&mut self, me: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE claude_checks SET state = ?1
             WHERE state = ?2 AND (repo, number) IN
                   (SELECT repo, number FROM prs WHERE lower(author) = lower(?3))",
            [DONE, DONE_ON_BASE, me],
        )?;
        tx.execute("DELETE FROM claude_checks WHERE state = ?1", [DONE_ON_BASE])?;
        // Only a queued review has its head checked. Without one, the warning
        // on what was found stays.
        let found = "(repo, number, base_sha, head_sha) IN
                     (SELECT repo, number, base_sha, head_sha FROM claude_beneath
                      INTERSECT SELECT repo, number, base_sha, head_sha FROM runs
                                WHERE status = 'queued')";
        tx.execute(&format!("DELETE FROM claude_checks WHERE {found}"), [])?;
        tx.execute(&format!("DELETE FROM claude_beneath WHERE {found}"), [])?;
        tx.commit()?;
        Ok(())
    }

    /// Records the branches you `trust`, each with the profile that says so, and
    /// has those checks that may come to something else now count as not made, and
    /// made again for queued reviews. Not of `me`'s own PRs, which the hold leaves
    /// alone.
    pub fn trust_bases(&mut self, me: &str, trust: &BTreeSet<(String, String)>) -> Result<()> {
        let now = serde_json::to_string(trust)?;
        // Immediate: it reads before it writes, alongside other connections.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let had = trusted(&tx)?;
        for (profile, branch) in had.symmetric_difference(trust) {
            let theirs = "(repo, number) IN (SELECT repo, number FROM prs
                              WHERE profile = ?1 AND base_ref = ?2 AND lower(author) != lower(?3))";
            let change = if trust.contains(&(profile.clone(), branch.clone())) {
                Trust::Gained
            } else {
                Trust::Lost
            };
            let of = [profile.as_str(), branch.as_str(), me];
            outdate(&tx, theirs, of, change)?;
            // Those whose check still counts have nothing to wait for.
            let queued: Vec<(i64, String)> = tx
                .prepare(&format!(
                    "SELECT id, base_sha FROM runs
                     WHERE status = 'queued' AND kind = 'review' AND {theirs}
                           AND NOT EXISTS (SELECT 1 FROM claude_checks c
                                WHERE c.repo = runs.repo AND c.number = runs.number
                                      AND c.base_sha = runs.base_sha
                                      AND c.head_sha = runs.head_sha AND c.state = '{DONE}')"
                ))?
                .query_map(of, |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (run, base) in queued {
                check_again(&tx, run, &base)?;
            }
        }
        tx.execute(
            "INSERT INTO poll_state (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [TRUSTED_BASES_KEY, &now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The queued reviews whose heads have to be checked again, each once.
    pub fn take_rechecks(&mut self) -> Result<Vec<QueuedRun>> {
        // It's asked often, and mostly there are none, so only then does it
        // take a turn to write.
        let any: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM runs WHERE recheck AND status = 'queued')",
            [],
            |row| row.get(0),
        )?;
        if !any {
            return Ok(Vec::new());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids: BTreeSet<i64> = tx
            .prepare_cached("SELECT id FROM runs WHERE recheck AND status = 'queued'")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        tx.execute(
            "UPDATE runs SET recheck = 0 WHERE recheck AND status = 'queued'",
            [],
        )?;
        tx.commit()?;
        let mut runs = self.queued_reviews()?;
        runs.retain(|run| ids.contains(&run.id));
        Ok(runs)
    }

    /// Puts review `id` back in the queue where it was, to be checked again on
    /// `base`: it was taken from there, and hasn't begun. `false`, and nothing
    /// done, if its PR has moved to another head: nothing would drop it then.
    pub fn back_to_check(&mut self, id: i64, base: &str) -> Result<bool> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let moved: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM runs r
                            JOIN prs p ON p.repo = r.repo AND p.number = r.number
                            WHERE r.id = ?1 AND p.head_sha != r.head_sha)",
            [id],
            |row| row.get(0),
        )?;
        if moved {
            return Ok(false);
        }
        check_again(&tx, id, base)?;
        tx.execute(
            "UPDATE runs SET status = 'queued', started_at = NULL WHERE id = ?1",
            [id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Records that you start queued `run` now, past what you were `shown`
    /// holds it for `.claude`, so that it may go ahead of the queue. `false`,
    /// and nothing recorded, if something holds it that you weren't shown, if
    /// its head isn't checked, or if it's no longer queued as it was.
    pub fn start_past(&mut self, run: &QueuedRun, shown: &Shown) -> Result<bool> {
        let past = serde_json::to_string(shown)?;
        let req = &run.request;
        // Immediate: it reads before it writes, alongside other connections.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if head_check(&tx, &req.key, &req.base_sha, &req.head_sha)? == HeadCheck::Pending
            || !shown.covers(&holds_now(&tx, &req.key, &req.base_sha, &req.head_sha)?)
        {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE runs SET by_hand = 1, by_hand_live = 1, hand_started = 1, started_past = ?3
             WHERE id = ?1 AND status = 'queued' AND base_sha = ?2",
            params![run.id, req.base_sha, past],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Whether everything that holds `run` for `.claude` now is something you
    /// were shown when you started it. One you didn't start may have nothing.
    pub fn was_shown(&self, run: &QueuedRun) -> Result<bool> {
        let req = &run.request;
        let now = holds_now(&self.conn, &req.key, &req.base_sha, &req.head_sha)?;
        Ok(self.shown(run.id)?.unwrap_or_default().covers(&now))
    }

    /// Whether everything there is to warn of about the commit `run` reviewed is
    /// something you were `shown`: see [`Store::run_claude_hold`].
    pub fn commit_was_shown(&self, run: &QueuedRun, shown: &Shown) -> Result<bool> {
        Ok(shown.covers(&Shown::of_run(self.run_claude_hold(run)?.as_ref())))
    }

    /// Whether regeneration `run` may start its agent: as
    /// [`Store::commit_was_shown`], by what you had been shown when you
    /// had it queued.
    pub fn may_revise(&self, run: &QueuedRun) -> Result<bool> {
        self.commit_was_shown(run, &self.shown(run.id)?.unwrap_or_default())
    }

    fn shown(&self, run: i64) -> Result<Option<Shown>> {
        let past: Option<String> = self.conn.query_row(
            "SELECT started_past FROM runs WHERE id = ?1",
            [run],
            |row| row.get(0),
        )?;
        started_past(past.as_deref())
    }

    /// Whether `run`, a review sent off to start past the holds, may still: you
    /// started it, or its check let it go, nothing holds it that you weren't
    /// shown, and it's of the base it was then.
    pub fn may_start(&self, run: &QueuedRun) -> Result<bool> {
        let req = &run.request;
        let row: Option<(String, bool)> = self
            .conn
            .query_row(
                "SELECT base_sha, by_hand_live FROM runs WHERE id = ?1",
                [run.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((base, started)) = row else {
            return Ok(false);
        };
        if base != req.base_sha
            || self.head_check(&req.key, &base, &req.head_sha)? == HeadCheck::Pending
        {
            return Ok(false);
        }
        Ok((started && self.was_shown(run)?) || self.released_by_check(run)? != Release::No)
    }

    /// Whether `run` waited only for its head's `.claude` check, and that's
    /// done and found nothing: Review all left started it, or you did and it had
    /// to be checked again. Then what you started it past doesn't count.
    /// Nothing else releases a held run.
    pub fn released_by_check(&self, run: &QueuedRun) -> Result<Release> {
        let req = &run.request;
        if !self.starts_after_check(run.id)?
            || self.head_check(&req.key, &req.base_sha, &req.head_sha)? != HeadCheck::Done
            || !self.was_shown(run)?
        {
            return Ok(Release::No);
        }
        Ok(if self.shown(run.id)?.is_some() {
            Release::Started
        } else {
            Release::AfterCheck
        })
    }

    /// Records the check of `key`'s `head` on `base`: what reaches `.claude`,
    /// in its changes or from beneath them, which finishes it, or why it
    /// failed. What an earlier check of the two found beneath them goes.
    pub fn record_check(
        &mut self,
        key: &PrKey,
        base: &str,
        head: &str,
        check: Result<&[Finding], &str>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        match check {
            Ok(findings) => {
                set_check(&tx, key, base, head, DONE, None)?;
                insert_findings(&tx, key, (base, head), findings)?;
            }
            Err(why) => set_check(&tx, key, base, head, FAILED, Some(why))?,
        }
        tx.commit()?;
        Ok(())
    }

    /// Records what of `key`'s own changes reaches `.claude` at `head` on
    /// `base`, when the rest of the check failed.
    pub fn record_own_findings(
        &mut self,
        key: &PrKey,
        base: &str,
        head: &str,
        own: &[Finding],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        insert_findings(&tx, key, (base, head), own)?;
        tx.commit()?;
        Ok(())
    }

    /// Has what held the PR `was` for its own changes hold `key` too: the same
    /// PR, found by another name of its repository.
    pub fn take_over_claude_holds(&mut self, was: &PrKey, key: &PrKey) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO claude_holds
                 (repo, number, source_repo, source_number, reason, path, link, target,
                  head_sha, seen_at)
             SELECT ?1, ?2, source_repo, source_number, reason, path, link, target,
                    head_sha, seen_at
             FROM claude_holds WHERE repo = ?3 AND number = ?4",
            params![
                key.repo.to_string(),
                key.number,
                was.repo.to_string(),
                was.number
            ],
        )?;
        Ok(())
    }

    /// The branch `key` is to be merged into, and its profile. `None` for a PR
    /// that isn't on record.
    pub fn merges_into(&self, key: &PrKey) -> Result<Option<MergesInto>> {
        merges_into(&self.conn, key)
    }

    /// Why an automatic review of `key` at `head` on `base` is held for
    /// `.claude`, if it is.
    pub fn claude_holds_run(
        &self,
        key: &PrKey,
        base: &str,
        head: &str,
    ) -> Result<Option<&'static str>> {
        if self.has_claude_findings(key)? {
            return Ok(Some("its changes reach `.claude`"));
        }
        if !self.claude_beneath(key, base, head)?.is_empty() {
            return Ok(Some(BENEATH));
        }
        Ok(match self.head_check(key, base, head)? {
            HeadCheck::Done => None,
            HeadCheck::Pending => Some("its head isn't checked for `.claude` changes yet"),
            HeadCheck::Failed(_) => Some("checking its head for `.claude` changes failed"),
        })
    }

    /// Whether something found so far holds a review of `key` at `head` on
    /// `base` for `.claude`, however far that head's check has got.
    pub fn reaches_claude(&self, key: &PrKey, base: &str, head: &str) -> Result<bool> {
        Ok(self.has_claude_findings(key)? || !self.claude_beneath(key, base, head)?.is_empty())
    }

    /// Whether `key`'s changes reach `.claude`, which holds its reviews
    /// whatever their head.
    pub fn has_claude_findings(&self, key: &PrKey) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM claude_holds WHERE repo = ?1 AND number = ?2 LIMIT 1",
                params![key.repo.to_string(), key.number],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// The repositories, by the names their PRs were found by, whose PR
    /// `number` has been seen to reach `.claude`.
    pub fn repos_reaching_claude(&self, number: u32) -> Result<Vec<RepoName>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT repo FROM claude_holds WHERE number = ?1")?;
        let repos = stmt
            .query_map([number], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        repos.iter().map(|repo| RepoName::parse(repo)).collect()
    }

    /// Adds everything `from` has found reaching `.claude` to what this has,
    /// for PRs this has no record of too, which is only for a store that
    /// doesn't last. Its checks aren't taken over.
    pub fn copy_claude_holds(&mut self, from: &Self) -> Result<()> {
        const COLUMNS: &str = "repo, number, source_repo, source_number, reason, path, link, \
                               target, head_sha, seen_at";
        let mut read = from
            .conn
            .prepare(&format!("SELECT {COLUMNS} FROM claude_holds"))?;
        let rows = read
            .query_map([], |row| {
                (0..10)
                    .map(|i| row.get::<_, Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Each belongs to a PR's record. It can't be set within a transaction.
        self.conn.pragma_update(None, "foreign_keys", false)?;
        let copied = self.insert_holds(COLUMNS, rows);
        self.conn.pragma_update(None, "foreign_keys", true)?;
        copied
    }

    fn insert_holds(&mut self, columns: &str, rows: Vec<Vec<Value>>) -> Result<()> {
        let tx = self.conn.transaction()?;
        for row in rows {
            tx.execute(
                &format!(
                    "INSERT OR IGNORE INTO claude_holds ({columns})
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
                ),
                params_from_iter(row),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Why `key`'s reviews are held for `.claude`, if they are: what its
    /// changes reach, and what's beneath its queued review's head and that
    /// head's check, if it has one queued, or else those of its current head. That
    /// one's missing check counts only if it's pinned: a PR added by URL has no run
    /// to ask, and there it's a wait, never a pass. One that failed always counts. Only a queued
    /// review's check is one it waits on ([`ClaudeHold::waits`]). `None` with
    /// nothing found and no check to report.
    pub fn claude_hold(&self, key: &PrKey) -> Result<Option<ClaudeHold>> {
        let queued = self.queued_review(key)?.map(|run| run.request);
        let mut hold = ClaudeHold {
            findings: self.own_claude_findings(key)?,
            base: self.merges_into(key)?.and_then(|into| into.branch),
            head: HeadCheck::Done,
            queued: queued.is_some(),
            outdated: false,
        };
        let current = if let Some(req) = queued {
            hold.head = self.head_check(key, &req.base_sha, &req.head_sha)?;
            Some((req.base_sha, req.head_sha))
        } else if let Some((base, head)) = self.pinned_heads(key)? {
            hold.head = self.head_check(key, &base, &head)?;
            Some((base, head))
        } else {
            let current: Option<(String, String)> = self
                .conn
                .query_row(
                    "SELECT base_sha, head_sha FROM prs WHERE repo = ?1 AND number = ?2",
                    params![key.repo.to_string(), key.number],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((base, head)) = &current
                && let failed @ HeadCheck::Failed(_) = self.head_check(key, base, head)?
            {
                hold.head = failed;
            }
            current
        };
        if let Some((base, head)) = current {
            hold.findings
                .extend(self.claude_beneath(key, &base, &head)?);
        }
        Ok((!hold.findings.is_empty() || hold.head != HeadCheck::Done).then_some(hold))
    }

    /// What to warn of before an agent starts again on the commit `run`
    /// reviewed: what's found of its PR and beneath that commit, and how far
    /// that commit's check got, [`HeadCheck::Pending`] if it was never made.
    /// `None` with nothing to warn of, as for your own PRs.
    pub fn run_claude_hold(&self, run: &QueuedRun) -> Result<Option<ClaudeHold>> {
        let req = &run.request;
        let viewer = self.viewer()?;
        if viewer.is_some_and(|me| is_login(&req.author, &me)) {
            return Ok(None);
        }
        let mut findings = self.own_claude_findings(&req.key)?;
        findings.extend(self.claude_beneath(&req.key, &req.base_sha, &req.head_sha)?);
        // Now that the PR is on another base, that one's branch isn't known.
        let base = self
            .conn
            .query_row(
                "SELECT base_ref FROM prs WHERE repo = ?1 AND number = ?2 AND base_sha = ?3",
                params![req.key.repo.to_string(), req.key.number, req.base_sha],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let hold = ClaudeHold {
            findings,
            base,
            head: self.head_check(&req.key, &req.base_sha, &req.head_sha)?,
            queued: false,
            outdated: self.outdated(&req.key, &req.base_sha, &req.head_sha)?,
        };
        Ok((hold.warns() || hold.head == HeadCheck::Pending).then_some(hold))
    }

    /// Whether `key`'s `head` on `base` was checked only before the branches you
    /// trust changed.
    fn outdated(&self, key: &PrKey, base: &str, head: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM claude_checks
                 WHERE repo = ?1 AND number = ?2 AND base_sha = ?3 AND head_sha = ?4
                       AND state = ?5)",
            params![key.repo.to_string(), key.number, base, head, OUTDATED],
            |row| row.get(0),
        )?)
    }

    /// What of `key`'s own changes reaches `.claude`, at any head.
    fn own_claude_findings(&self, key: &PrKey) -> Result<Vec<ClaudeFinding>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT source_repo, source_number, reason, path, link, target, head_sha
             FROM claude_holds WHERE repo = ?1 AND number = ?2
             ORDER BY seen_at, rowid",
        )?;
        Ok(stmt
            .query_map(params![key.repo.to_string(), key.number], |row| {
                Ok(ClaudeFinding {
                    finding: finding(row, 2)?,
                    source: key_columns(row)?,
                    head_sha: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// What the last check of `key`'s `head` on `base` found beneath it.
    fn claude_beneath(&self, key: &PrKey, base: &str, head: &str) -> Result<Vec<ClaudeFinding>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT reason, path, link, target FROM claude_beneath
             WHERE repo = ?1 AND number = ?2 AND base_sha = ?3 AND head_sha = ?4
             ORDER BY rowid",
        )?;
        Ok(stmt
            .query_map(
                params![key.repo.to_string(), key.number, base, head],
                |row| {
                    Ok(ClaudeFinding {
                        finding: Finding::Beneath(Box::new(finding(row, 0)?)),
                        source: key.clone(),
                        head_sha: head.to_owned(),
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?)
    }
}

/// The finding whose `reason`, `path`, `link` and `target` are in `row` from
/// column `at` on.
fn finding(row: &Row<'_>, at: usize) -> rusqlite::Result<Finding> {
    let (reason, path): (String, _) = (row.get(at)?, row.get(at + 1)?);
    Ok(if reason == "link" {
        Finding::Link {
            path,
            link: row.get(at + 2)?,
            target: row.get(at + 3)?,
        }
    } else {
        Finding::Path(path)
    })
}

/// A finding's `reason`, `path`, `link` and `target`, wherever it's from.
fn columns(finding: &Finding) -> (&'static str, &str, &str, &str) {
    match finding {
        Finding::Path(path) => ("path", path, "", ""),
        Finding::Link { path, link, target } => ("link", path, link, target),
        Finding::Beneath(finding) => columns(finding),
    }
}

/// Adds `findings` of `key`'s `head` on `base`. Its own are first shown by
/// `head`; ones seen before keep the head that first showed them. Those from
/// beneath it are that head's and base's alone.
fn insert_findings(
    tx: &Transaction<'_>,
    key: &PrKey,
    (base, head): (&str, &str),
    findings: &[Finding],
) -> Result<()> {
    let repo = key.repo.to_string();
    for finding in findings {
        let (reason, path, link, target) = columns(finding);
        if matches!(finding, Finding::Beneath(_)) {
            tx.execute(
                "INSERT OR IGNORE INTO claude_beneath
                     (repo, number, base_sha, head_sha, reason, path, link, target)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![repo, key.number, base, head, reason, path, link, target],
            )?;
            continue;
        }
        tx.execute(
            &format!(
                "INSERT OR IGNORE INTO claude_holds
                     (repo, number, source_repo, source_number, reason, path, link, target,
                      head_sha, seen_at)
                 VALUES (?1, ?2, ?1, ?2, ?3, ?4, ?5, ?6, ?7, {NOW})"
            ),
            params![repo, key.number, reason, path, link, target, head],
        )?;
    }
    Ok(())
}

#[cfg(test)]
impl Store {
    /// Marks every head recorded so far checked on its base with nothing
    /// found, for tests of what the hold doesn't concern.
    pub(crate) fn check_all_heads(&self) {
        self.conn
            .execute(
                &format!(
                    "INSERT OR REPLACE INTO claude_checks (repo, number, base_sha, head_sha, state)
                     SELECT repo, number, base_sha, head_sha, '{DONE}' FROM revisions"
                ),
                [],
            )
            .unwrap();
    }
}

/// Sets how far the check of `key`'s `head` on `base` got, without what the one
/// before it found beneath them.
fn set_check(
    tx: &Transaction<'_>,
    key: &PrKey,
    base: &str,
    head: &str,
    state: &str,
    error: Option<&str>,
) -> Result<()> {
    tx.execute(
        "DELETE FROM claude_beneath
         WHERE repo = ?1 AND number = ?2 AND base_sha = ?3 AND head_sha = ?4",
        params![key.repo.to_string(), key.number, base, head],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO claude_checks (repo, number, base_sha, head_sha, state, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![key.repo.to_string(), key.number, base, head, state, error],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use sanic_core::{
        config::Effort,
        repo::RepoName,
        run::{ReviewRequest, ReviewTrigger},
    };

    use super::*;

    fn snapshot(head: &str, author: &str) -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: PrKey {
                repo: RepoName::new("org", "repo"),
                number: 7,
            },
            title: "t".into(),
            body: String::new(),
            url: "https://github.com/org/repo/pull/7".into(),
            author: author.into(),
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

    fn path(p: &str) -> Finding {
        Finding::Path(p.into())
    }

    /// Records `head` and checks it on `b1`, finding `found`.
    fn checked(store: &mut Store, head: &str, found: &[Finding]) {
        let key = snapshot(head, "alice").key;
        store
            .record_whole(&snapshot(head, "alice"), "me", "p", &[])
            .unwrap();
        store.record_check(&key, "b1", head, Ok(found)).unwrap();
    }

    /// A chat writes as `serve` starts, say.
    #[test]
    fn a_write_from_elsewhere_is_waited_for() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path).unwrap();
        checked(&mut store, "h1", &[]);
        let request = store.review_request(&snapshot("h1", "alice").key);
        let request = request.unwrap().unwrap();
        let run = store.queue_review(&request).unwrap().unwrap();
        let trust = BTreeSet::from([("p".to_owned(), "develop".to_owned())]);
        let mut other = Store::open(&path).unwrap();
        for act in [
            |store: &mut Store, _: &QueuedRun, trust: &BTreeSet<_>| {
                store.trust_bases("me", trust).unwrap();
            },
            |store: &mut Store, run: &QueuedRun, _: &BTreeSet<_>| {
                assert!(store.start_past(run, &Shown::default()).unwrap());
            },
            |store: &mut Store, run: &QueuedRun, _: &BTreeSet<_>| {
                store
                    .conn
                    .execute("UPDATE runs SET recheck = 1", [])
                    .unwrap();
                assert_eq!(store.take_rechecks().unwrap()[0].id, run.id);
            },
        ] {
            let (writes, writing) = std::sync::mpsc::channel();
            std::thread::scope(|threads| {
                let other = &mut other;
                threads.spawn(move || {
                    let how = TransactionBehavior::Immediate;
                    let tx = other.conn.transaction_with_behavior(how).unwrap();
                    tx.execute("UPDATE prs SET title = title || 'x'", [])
                        .unwrap();
                    writes.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    tx.commit().unwrap();
                });
                writing.recv().unwrap();
                act(&mut store, &run, &trust);
            });
        }
    }

    #[test]
    fn a_hold_sticks_through_a_push_that_reverts_it() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot("h1", "alice").key;
        checked(&mut store, "h1", &[]);
        assert_eq!(store.claude_hold(&key).unwrap(), None);
        assert_eq!(store.claude_holds_run(&key, "b1", "h1").unwrap(), None);

        checked(&mut store, "h2", &[path(".claude/skills/x/SKILL.md")]);
        checked(&mut store, "h3", &[]);
        let hold = store.claude_hold(&key).unwrap().expect("held");
        assert_eq!(
            hold.findings,
            [ClaudeFinding {
                finding: path(".claude/skills/x/SKILL.md"),
                source: key.clone(),
                head_sha: "h2".into(),
            }]
        );
        assert_eq!(hold.head, HeadCheck::Done);
        assert!(store.claude_holds_run(&key, "b1", "h3").unwrap().is_some());

        // Seen again later, a path keeps the head that first showed it.
        checked(&mut store, "h4", &[path(".claude/skills/x/SKILL.md")]);
        assert_eq!(
            store.claude_hold(&key).unwrap().unwrap().findings[0].head_sha,
            "h2"
        );
    }

    #[test]
    fn holds_are_copied_for_prs_with_no_record_too() {
        let mut from = Store::open_in_memory().unwrap();
        checked(&mut from, "h1", &[path(".claude/settings.json")]);
        let key = snapshot("h1", "alice").key;
        let mut store = Store::open_in_memory().unwrap();
        store.copy_claude_holds(&from).unwrap();
        assert!(store.has_claude_findings(&key).unwrap());
        assert_eq!(
            store.repos_reaching_claude(7).unwrap(),
            std::slice::from_ref(&key.repo)
        );
        assert_eq!(
            store.head_check(&key, "b1", "h1").unwrap(),
            HeadCheck::Pending
        );
        // From then on a hold needs its PR's record again.
        assert!(store.record_check(&key, "b1", "h2", Ok(&[])).is_err());
    }

    #[test]
    fn a_check_is_of_a_head_on_a_base_and_a_failure_is_its_own() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot("h1", "alice").key;
        store
            .record_whole(&snapshot("h1", "alice"), "me", "p", &[])
            .unwrap();
        assert!(store.claude_holds_run(&key, "b1", "h1").unwrap().is_some());
        store
            .record_check(&key, "b1", "h1", Err("no mirror"))
            .unwrap();
        assert_eq!(
            store.head_check(&key, "b1", "h1").unwrap(),
            HeadCheck::Failed("no mirror".into())
        );
        store.record_check(&key, "b1", "h1", Ok(&[])).unwrap();
        assert_eq!(store.head_check(&key, "b1", "h1").unwrap(), HeadCheck::Done);
        // A retarget, or a moved base, is checked again.
        assert_eq!(
            store.head_check(&key, "b2", "h1").unwrap(),
            HeadCheck::Pending
        );
        assert!(store.claude_holds_run(&key, "b2", "h1").unwrap().is_some());
    }

    #[test]
    fn only_a_queued_review_shows_its_check() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot("h1", "alice").key;
        store
            .record_whole(&snapshot("h1", "alice"), "me", "p", &[])
            .unwrap();
        // Nothing queued: nothing to wait on, and nothing found.
        assert_eq!(store.claude_hold(&key).unwrap(), None);
        store
            .queue_review(&ReviewRequest {
                key: key.clone(),
                author: "alice".into(),
                profile: "p".into(),
                head_sha: "h1".into(),
                base_sha: "b1".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap();
        let waiting = store.claude_hold(&key).unwrap().expect("waits");
        assert_eq!(waiting.head, HeadCheck::Pending);
        assert!(!waiting.warns() && waiting.waits());
        store.record_check(&key, "b1", "h1", Err("boom")).unwrap();
        assert!(store.claude_hold(&key).unwrap().unwrap().warns());
    }

    #[test]
    fn what_comes_from_beneath_a_pr_holds_it_and_says_so() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot("h1", "alice").key;
        let link = Finding::Link {
            path: "tools/x.md".into(),
            link: ".claude".into(),
            target: "tools".into(),
        };
        let beneath = [path(".claude/x.md"), link].map(|f| Finding::Beneath(Box::new(f)));
        checked(&mut store, "h1", &beneath);
        let hold = store.claude_hold(&key).unwrap().expect("held");
        let found: Vec<_> = hold.findings.iter().map(|f| f.finding.clone()).collect();
        assert_eq!(found, beneath);
        assert!(hold.only_beneath() && hold.warns());
        let why = store.claude_holds_run(&key, "b1", "h1").unwrap();
        assert_eq!(why, Some(BENEATH));
        // Its own too, by now.
        checked(&mut store, "h2", &[path(".claude/x.md")]);
        assert!(!store.claude_hold(&key).unwrap().unwrap().only_beneath());
        let why = store.claude_holds_run(&key, "b1", "h2").unwrap();
        assert_eq!(why, Some("its changes reach `.claude`"));
    }

    /// What was beneath a PR may be merged since, or gone with its base.
    #[test]
    fn what_was_beneath_a_pr_holds_only_the_head_and_base_it_was_beneath() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot("h1", "alice").key;
        let beneath = [Finding::Beneath(Box::new(path(".claude/x.md")))];
        checked(&mut store, "h1", &beneath);
        assert!(store.reaches_claude(&key, "b1", "h1").unwrap());
        assert!(!store.reaches_claude(&key, "b2", "h1").unwrap());
        // A new base is checked before anything starts on it, and an old head's
        // check finishing late says nothing of the new one.
        store.record_check(&key, "b2", "h1", Ok(&[])).unwrap();
        assert_eq!(store.claude_holds_run(&key, "b2", "h1").unwrap(), None);
        checked(&mut store, "h2", &beneath);
        store.record_check(&key, "b1", "h1", Ok(&[])).unwrap();
        assert_eq!(store.claude_holds_run(&key, "b1", "h1").unwrap(), None);
        let why = store.claude_holds_run(&key, "b1", "h2").unwrap();
        assert_eq!(why, Some(BENEATH));
    }

    #[test]
    fn a_queued_review_held_for_whats_beneath_it_is_checked_again() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot("h1", "alice").key;
        checked(
            &mut store,
            "h1",
            &[Finding::Beneath(Box::new(path(".claude/x.md")))],
        );
        // Nothing queued would ask for the check, and the warning stays.
        store.recheck("me").unwrap();
        assert!(store.claude_hold(&key).unwrap().unwrap().only_beneath());
        store
            .queue_review(&ReviewRequest {
                key: key.clone(),
                author: "alice".into(),
                profile: "p".into(),
                head_sha: "h1".into(),
                base_sha: "b1".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap();
        store.recheck("me").unwrap();
        assert_eq!(
            store.head_check(&key, "b1", "h1").unwrap(),
            HeadCheck::Pending
        );
        assert!(store.claude_holds_run(&key, "b1", "h1").unwrap().is_some());
        store.record_check(&key, "b1", "h1", Ok(&[])).unwrap();
        assert_eq!(store.claude_holds_run(&key, "b1", "h1").unwrap(), None);
    }

    #[test]
    fn what_was_found_holds_a_pr_whose_check_failed_otherwise() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot("h1", "alice").key;
        checked(&mut store, "h1", &[]);
        let own = [path(".claude/x.md")];
        store.record_own_findings(&key, "b1", "h1", &own).unwrap();
        store
            .record_check(&key, "b1", "h1", Err("beneath"))
            .unwrap();
        let hold = store.claude_hold(&key).unwrap().unwrap();
        assert_eq!(hold.findings[0].finding, own[0]);
        let check = store.head_check(&key, "b1", "h1").unwrap();
        assert_eq!(check, HeadCheck::Failed("beneath".into()));
    }

    #[test]
    fn a_head_an_older_version_checked_is_checked_again() {
        for (author, after) in [("alice", HeadCheck::Pending), ("Me", HeadCheck::Done)] {
            let mut store = Store::open_in_memory().unwrap();
            let key = snapshot("h1", author).key;
            let whole = snapshot("h1", author);
            store.record_whole(&whole, "me", "p", &[]).unwrap();
            store.record_check(&key, "b1", "h1", Ok(&[])).unwrap();
            let older = "UPDATE claude_checks SET state = 'done'";
            store.conn.execute(older, []).unwrap();
            assert!(store.claude_holds_run(&key, "b1", "h1").unwrap().is_some());
            store.recheck("me").unwrap();
            assert_eq!(store.head_check(&key, "b1", "h1").unwrap(), after);
            // One made since stays.
            store.record_check(&key, "b1", "h1", Ok(&[])).unwrap();
            store.recheck("me").unwrap();
            assert_eq!(store.head_check(&key, "b1", "h1").unwrap(), HeadCheck::Done);
        }
    }

    fn beneath(p: &str) -> Finding {
        Finding::Beneath(Box::new(path(p)))
    }

    /// `alice`'s PR `number`, on `base` as the branch `into` has it.
    fn onto(number: u32, base: &str, into: &str) -> PrSnapshot {
        let mut snap = snapshot("h1", "alice");
        snap.key.number = number;
        snap.base_sha = base.into();
        snap.base_ref = Some(into.into());
        snap
    }

    fn request(snap: &PrSnapshot) -> ReviewRequest {
        ReviewRequest {
            key: snap.key.clone(),
            author: snap.author.clone(),
            profile: "p".into(),
            head_sha: snap.head_sha.clone(),
            base_sha: snap.base_sha.clone(),
            trigger: ReviewTrigger::Requested,
        }
    }

    #[test]
    fn a_queued_review_goes_by_its_prs_new_base_in_its_old_place() {
        let mut store = Store::open_in_memory().unwrap();
        let mut runs = vec![];
        for number in [1, 2, 3] {
            let snap = onto(number, "b1", "lower");
            store.record_whole(&snap, "me", "p", &[]).unwrap();
            store.record_check(&snap.key, "b1", "h1", Ok(&[])).unwrap();
            runs.push(store.queue_review(&request(&snap)).unwrap().unwrap().id);
        }
        store.set_effort(runs[0], Effort::High).unwrap();
        assert!(store.mark_by_hand(runs[0]).unwrap());
        assert!(store.take_rechecks().unwrap().is_empty());

        // Its lower PR was merged, whose branch it was on.
        let moved = onto(1, "b2", "main");
        // Checked there once already, but who knows when.
        store.record_check(&moved.key, "b2", "h1", Ok(&[])).unwrap();
        for _ in 0..2 {
            store.record_whole(&moved, "me", "p", &[]).unwrap();
        }
        let queued = store.queued_reviews().unwrap();
        let ids: Vec<_> = queued.iter().map(|run| run.id).collect();
        assert_eq!(ids, runs);
        assert_eq!(queued[0].request.base_sha, "b2");
        assert_eq!(queued[0].effort, Some(Effort::High));
        assert!(store.started_by_hand(&moved.key).unwrap());
        let check = store.head_check(&moved.key, "b2", "h1").unwrap();
        assert_eq!(check, HeadCheck::Pending);
        assert_eq!(store.claim_next(|_, _| false).unwrap().unwrap().id, runs[1]);
        let again = store.take_rechecks().unwrap();
        assert_eq!(again, queued[..1]);
        assert!(store.take_rechecks().unwrap().is_empty());

        store.record_check(&moved.key, "b2", "h1", Ok(&[])).unwrap();
        let first = store.claim_next(|_, _| false).unwrap().unwrap();
        assert_eq!((first.id, &*first.request.base_sha), (runs[0], "b2"));
    }

    /// As when it waited out the quiet period meanwhile.
    #[test]
    fn a_review_is_queued_for_its_prs_base_as_it_is_now() {
        let mut store = Store::open_in_memory().unwrap();
        let asked = request(&onto(1, "b1", "lower"));
        let snap = onto(1, "b2", "main");
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        let run = store.queue_review(&asked).unwrap().unwrap();
        assert_eq!(run.request.base_sha, "b2");
        let queued = store.queued_review(&snap.key).unwrap().unwrap();
        assert_eq!(queued.request.base_sha, "b2");
        // A head that isn't the PR's any more says nothing of that.
        let mut older = asked;
        older.head_sha = "h0".into();
        let run = store.queue_review(&older).unwrap().unwrap();
        assert_eq!(run.request.base_sha, "b1");
    }

    /// The checkout is the same whatever its base, so only what you weren't
    /// told of holds it again.
    #[test]
    fn a_review_you_started_starts_on_its_new_base_unless_something_else_is_found() {
        let own = path(".claude/x.md");
        for (found, release) in [
            (vec![], Release::Started),
            (vec![beneath(".claude/x.md")], Release::Started),
            (vec![own], Release::Started),
            (vec![path(".claude/y.md")], Release::No),
            (
                vec![beneath(".claude/x.md"), beneath(".claude/y.md")],
                Release::No,
            ),
        ] {
            let mut store = Store::open_in_memory().unwrap();
            let snap = onto(1, "b1", "lower");
            store.record_whole(&snap, "me", "p", &[]).unwrap();
            store
                .record_check(&snap.key, "b1", "h1", Ok(&[beneath(".claude/x.md")]))
                .unwrap();
            let run = store
                .queue_review_by_hand(&request(&snap), None)
                .unwrap()
                .unwrap();
            assert!(!store.may_start(&run).unwrap());
            // Its card was drawn before it was checked.
            assert!(!store.start_past(&run, &Shown::default()).unwrap());
            assert!(!store.may_start(&run).unwrap());
            let shown = Shown::of(store.claude_hold(&snap.key).unwrap().as_ref());
            assert!(store.start_past(&run, &shown).unwrap());
            assert!(store.may_start(&run).unwrap());
            // Twice, before anything looks.
            for base in ["b2", "b3"] {
                let snap = onto(1, base, "main");
                store.record_whole(&snap, "me", "p", &[]).unwrap();
            }
            assert!(!store.may_start(&run).unwrap());
            let run = store.take_rechecks().unwrap().remove(0);
            assert_eq!(store.released_by_check(&run).unwrap(), Release::No);
            assert!(!store.may_start(&run).unwrap());
            let check = Err("no mirror");
            store.record_check(&snap.key, "b3", "h1", check).unwrap();
            assert_eq!(store.released_by_check(&run).unwrap(), Release::No);

            store
                .record_check(&snap.key, "b3", "h1", Ok(&found))
                .unwrap();
            assert_eq!(store.released_by_check(&run).unwrap(), release, "{found:?}");
            let may = release != Release::No;
            assert_eq!(store.may_start(&run).unwrap(), may, "{found:?}");
        }
    }

    /// Its warning said only that the check failed, and that was made again
    /// while the review waited for a slot, as adding the PR by URL does.
    #[test]
    fn a_review_started_past_a_failed_check_doesnt_start_past_what_that_missed() {
        let mut store = Store::open_in_memory().unwrap();
        let snap = onto(1, "b1", "main");
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        let failed = Err("no mirror");
        store.record_check(&snap.key, "b1", "h1", failed).unwrap();
        let run = store
            .queue_review_by_hand(&request(&snap), None)
            .unwrap()
            .unwrap();
        assert!(!store.start_past(&run, &Shown::default()).unwrap());
        let shown = Shown::of(store.claude_hold(&snap.key).unwrap().as_ref());
        assert!(store.start_past(&run, &shown).unwrap());
        assert!(store.may_start(&run).unwrap());
        let counts = |store: &Store| {
            let counts = store.run_counts(|_, _| false).unwrap();
            (counts.queued, counts.held)
        };
        assert_eq!(counts(&store), (1, 0));

        let found = [path(".claude/x.md")];
        store
            .record_check(&snap.key, "b1", "h1", Ok(&found))
            .unwrap();
        assert!(!store.may_start(&run).unwrap());
        assert!(!store.was_shown(&run).unwrap());
        assert_eq!(counts(&store), (0, 1));
        store.record_check(&snap.key, "b1", "h1", Ok(&[])).unwrap();
        assert!(!store.may_start(&run).unwrap(), "what was found sticks");
    }

    #[test]
    fn a_review_started_past_its_warning_counts_as_queued() {
        let mut store = Store::open_in_memory().unwrap();
        let counts = |store: &Store| {
            let counts = store.run_counts(|_, _| true).unwrap();
            (counts.queued, counts.held)
        };
        let start = |store: &mut Store, run: &QueuedRun| {
            let shown = Shown::of(store.claude_hold(&run.request.key).unwrap().as_ref());
            assert!(store.start_past(run, &shown).unwrap());
        };
        let snap = onto(1, "b1", "lower");
        let (x, y) = (beneath(".claude/x.md"), beneath(".claude/y.md"));
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        store
            .record_check(&snap.key, "b1", "h1", Ok(std::slice::from_ref(&x)))
            .unwrap();
        let run = store.queue_review(&request(&snap)).unwrap().unwrap();
        assert_eq!(counts(&store), (0, 1));
        start(&mut store, &run);
        assert_eq!(counts(&store), (1, 0));

        // Checked again on another base, with the same found, then with more.
        let again = |store: &mut Store, base: &str, found: &[Finding]| {
            store
                .record_whole(&onto(1, base, "lower"), "me", "p", &[])
                .unwrap();
            let run = store.take_rechecks().unwrap().remove(0);
            assert_eq!(counts(store), (1, 0), "it waits for its check");
            store
                .record_check(&snap.key, base, "h1", Ok(found))
                .unwrap();
            run
        };
        again(&mut store, "b2", std::slice::from_ref(&x));
        assert_eq!(counts(&store), (1, 0));
        let run = again(&mut store, "b3", &[x, y]);
        assert_eq!(counts(&store), (0, 1));
        start(&mut store, &run);
        assert_eq!(counts(&store), (1, 0));

        // Past a check that failed too, though it doesn't start by itself then.
        store
            .record_whole(&onto(1, "b4", "lower"), "me", "p", &[])
            .unwrap();
        let run = store.take_rechecks().unwrap().remove(0);
        store
            .record_check(&snap.key, "b4", "h1", Err("no mirror"))
            .unwrap();
        assert_eq!(counts(&store), (0, 1));
        start(&mut store, &run);
        assert_eq!(counts(&store), (1, 0));
    }

    #[test]
    fn a_check_made_for_a_trusted_base_doesnt_outlive_the_trust() {
        let trust = |bases: &[(&str, &str)]| {
            let owned = |(profile, base): &(&str, &str)| ((*profile).into(), (*base).into());
            bases.iter().map(owned).collect::<BTreeSet<_>>()
        };
        let develop = onto(1, "b1", "develop");
        // The same commits, going elsewhere or under another profile.
        for (into, profile, again) in [
            ("develop", "p", false),
            ("lower", "p", true),
            ("develop", "q", true),
            ("develop", "r", false),
        ] {
            let mut store = Store::open_in_memory().unwrap();
            store.record_whole(&develop, "me", "p", &[]).unwrap();
            store
                .trust_bases("me", &trust(&[("p", "develop"), ("r", "develop")]))
                .unwrap();
            store
                .record_check(&develop.key, "b1", "h1", Ok(&[]))
                .unwrap();
            store.queue_review(&request(&develop)).unwrap().unwrap();
            let moved = onto(1, "b1", into);
            store.record_whole(&moved, "me", profile, &[]).unwrap();
            let check = store.head_check(&develop.key, "b1", "h1").unwrap();
            let pending = check == HeadCheck::Pending;
            assert_eq!(pending, again, "{into} {profile}");
            assert_eq!(store.take_rechecks().unwrap().len(), usize::from(again));
        }

        // Nor for a PR with nothing queued, but others' and yours are let be.
        let mut store = Store::open_in_memory().unwrap();
        let (other, mut mine) = (onto(2, "b1", "main"), onto(3, "b1", "develop"));
        mine.author = "Me".into();
        for snap in [&develop, &other, &mine] {
            store.record_whole(snap, "me", "p", &[]).unwrap();
            store.record_check(&snap.key, "b1", "h1", Ok(&[])).unwrap();
        }
        store
            .trust_bases("me", &trust(&[("p", "develop")]))
            .unwrap();
        let checks = [&develop, &other, &mine]
            .map(|snap| store.head_check(&snap.key, "b1", "h1").unwrap() == HeadCheck::Done);
        assert_eq!(checks, [true, true, true]);
        store.trust_bases("me", &BTreeSet::new()).unwrap();
        let checks = [&develop, &other, &mine]
            .map(|snap| store.head_check(&snap.key, "b1", "h1").unwrap() == HeadCheck::Done);
        assert_eq!(checks, [false, true, true]);
    }

    fn trust(bases: &[&str]) -> BTreeSet<(String, String)> {
        let owned = |base: &&str| ("p".to_owned(), (*base).to_owned());
        bases.iter().map(owned).collect()
    }

    /// As once a review of it that was started past the warning is over.
    #[test]
    fn a_failed_check_of_the_current_head_warns_with_no_review_queued_too() {
        let mut store = Store::open_in_memory().unwrap();
        let snap = onto(1, "b1", "main");
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        let failed = Err("no mirror");
        store.record_check(&snap.key, "b1", "h1", failed).unwrap();
        let hold = store.claude_hold(&snap.key).unwrap().expect("warned of");
        assert!(hold.warns() && !hold.queued && !hold.waits());
        assert_eq!(hold.head, HeadCheck::Failed("no mirror".into()));

        // So the first start by hand goes past it.
        let run = store
            .queue_review_by_hand(&request(&snap), None)
            .unwrap()
            .unwrap();
        assert!(store.start_past(&run, &Shown::of(Some(&hold))).unwrap());
    }

    #[test]
    fn trusting_a_branch_clears_what_it_held_and_leaves_what_was_clean() {
        let mut store = Store::open_in_memory().unwrap();
        let (clean, held) = (onto(1, "b1", "develop"), onto(2, "b1", "develop"));
        for (snap, found) in [(&clean, vec![]), (&held, vec![beneath(".claude/x.md")])] {
            store.record_whole(snap, "me", "p", &[]).unwrap();
            store
                .record_check(&snap.key, "b1", "h1", Ok(&found))
                .unwrap();
        }
        assert!(store.claude_hold(&held.key).unwrap().unwrap().warns());
        store.trust_bases("me", &trust(&["develop"])).unwrap();
        assert_eq!(store.claude_hold(&held.key).unwrap(), None);
        let check =
            |store: &Store, snap: &PrSnapshot| store.head_check(&snap.key, "b1", "h1").unwrap();
        // It isn't checked for what else there is yet.
        assert_eq!(check(&store, &held), HeadCheck::Pending);
        assert_eq!(check(&store, &clean), HeadCheck::Done);
        let run = store.queue_review(&request(&clean)).unwrap().unwrap();
        assert!(store.take_rechecks().unwrap().is_empty());
        assert_eq!(store.claim_next(|_, _| false).unwrap().unwrap().id, run.id);

        // What was clean because of the trust isn't without it.
        store.trust_bases("me", &trust(&[])).unwrap();
        assert_eq!(check(&store, &clean), HeadCheck::Pending);
    }

    #[test]
    fn a_review_started_past_its_warning_goes_back_through_the_holds_after_a_restart() {
        let mut store = Store::open_in_memory().unwrap();
        let found = [beneath(".claude/x.md")];
        let snap = onto(1, "b1", "lower");
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        store
            .record_check(&snap.key, "b1", "h1", Ok(&found))
            .unwrap();
        let run = store.queue_review(&request(&snap)).unwrap().unwrap();
        let shown = Shown::of(store.claude_hold(&snap.key).unwrap().as_ref());
        assert!(store.start_past(&run, &shown).unwrap());
        store
            .record_whole(&onto(1, "b2", "lower"), "me", "p", &[])
            .unwrap();

        store.recover_runs().unwrap();
        store
            .record_check(&snap.key, "b2", "h1", Ok(&found))
            .unwrap();
        let run = store.queued_review(&snap.key).unwrap().unwrap();
        assert_eq!(store.released_by_check(&run).unwrap(), Release::No);
        assert!(!store.may_start(&run).unwrap());
        // Nor does Review all left start it past what that never shows.
        assert!(store.mark_start_after_check(run.id).unwrap());
        assert_eq!(store.released_by_check(&run).unwrap(), Release::No);
    }

    #[test]
    fn a_run_is_warned_of_by_the_commit_it_reviewed() {
        let mut store = Store::open_in_memory().unwrap();
        store.set_viewer("me").unwrap();
        let run = |head: &str, author: &str| QueuedRun {
            request: ReviewRequest {
                key: snapshot(head, author).key,
                author: author.into(),
                profile: "p".into(),
                head_sha: head.into(),
                base_sha: "b1".into(),
                trigger: ReviewTrigger::Requested,
            },
            id: 1,
            revision: None,
            resume: None,
            worktree: None,
            lineage: vec![],
            effort: None,
        };
        let warned = |store: &Store, head: &str| {
            let hold = store.run_claude_hold(&run(head, "alice")).unwrap();
            hold.map(|hold| (hold.findings.len(), hold.head))
        };
        checked(&mut store, "h1", &[]);
        assert_eq!(warned(&store, "h1"), None);
        // Its head moved on, and that one's check says nothing of this.
        assert_eq!(warned(&store, "h0"), Some((0, HeadCheck::Pending)));
        assert_eq!(store.run_claude_hold(&run("h0", "Me")).unwrap(), None);
        checked(
            &mut store,
            "h2",
            &[Finding::Beneath(Box::new(path(".claude/x.md")))],
        );
        assert_eq!(warned(&store, "h1"), None);
        assert_eq!(warned(&store, "h2"), Some((1, HeadCheck::Done)));
        let base = |store: &Store| {
            let hold = store.run_claude_hold(&run("h2", "alice")).unwrap();
            hold.unwrap().base
        };
        let mut snap = snapshot("h2", "alice");
        snap.base_ref = Some("lower".into());
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        assert_eq!(base(&store).as_deref(), Some("lower"));
        (snap.base_ref, snap.base_sha) = (Some("main".into()), "b2".into());
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        assert_eq!(base(&store), None);
        checked(&mut store, "h3", &[path(".claude/x.md")]);
        assert_eq!(warned(&store, "h1"), Some((1, HeadCheck::Done)));
    }

    #[test]
    fn a_run_isnt_said_to_be_unchecked_because_the_trust_changed() {
        let mut store = Store::open_in_memory().unwrap();
        store.set_viewer("me").unwrap();
        let mut said = vec![];
        let (clean, held) = (onto(1, "b1", "develop"), onto(2, "b1", "develop"));
        for (snap, found) in [(&clean, vec![]), (&held, vec![beneath(".claude/x.md")])] {
            store.record_whole(snap, "me", "p", &[]).unwrap();
            store
                .record_check(&snap.key, "b1", "h1", Ok(&found))
                .unwrap();
        }
        for bases in [&["develop"][..], &[]] {
            store.trust_bases("me", &trust(bases)).unwrap();
            for snap in [&clean, &held] {
                let run = QueuedRun {
                    request: request(snap),
                    id: 1,
                    revision: None,
                    resume: None,
                    worktree: None,
                    lineage: vec![],
                    effort: None,
                };
                let warned = store.run_claude_hold(&run).unwrap();
                said.push(warned.map(|w| (w.warns(), w.unchecked(), w.outdated)));
            }
        }
        let outdated = Some((false, true, true));
        assert_eq!(said, [None, outdated, outdated, outdated]);
    }

    #[test]
    fn your_own_prs_are_never_held() {
        let mut store = Store::open_in_memory().unwrap();
        let key = snapshot("h1", "Me").key;
        store
            .record_whole(&snapshot("h1", "Me"), "me", "p", &[])
            .unwrap();
        assert_eq!(store.claude_holds_run(&key, "b1", "h1").unwrap(), None);
    }
}
