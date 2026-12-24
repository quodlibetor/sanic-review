//! PRs added by their URL: pinned, so they stay polled and listed until
//! your review of them is seen, they're archived or closed, or no profile
//! covers them any more. A label's pin, in [`crate::labels`], keeps a PR
//! polled and listed the same way.

use color_eyre::eyre::Result;
use rusqlite::{OptionalExtension, Transaction, params};
use sanic_core::pr::{PrKey, PrSnapshot};

use crate::{Fetched, NOW, Store, labels::PINNED};

/// How many PRs can be pinned at once, which bounds what the poller
/// fetches for them on each reconcile.
pub const MAX_PINNED: u32 = 20;

/// What [`Store::record_pinned_summary`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pinned {
    /// The PR is stored, and pinned unless it's your own.
    Stored,
    /// [`MAX_PINNED`] other PRs are pinned already; nothing was written.
    Full,
}

/// Whether pinning `key` would pass [`MAX_PINNED`]: it isn't pinned
/// already, it isn't archived (which [`pin`] leaves unpinned), and the
/// cap is reached.
pub(crate) fn is_full(tx: &Transaction<'_>, key: &PrKey) -> Result<bool> {
    let row: Option<(bool, bool)> = tx
        .query_row(
            "SELECT pinned_at IS NOT NULL, archived FROM prs WHERE repo = ?1 AND number = ?2",
            params![key.repo.to_string(), key.number],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if row.is_some_and(|(pinned, archived)| pinned || archived) {
        return Ok(false);
    }
    let pinned: u32 = tx.query_row(
        "SELECT count(*) FROM prs WHERE pinned_at IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    Ok(pinned >= MAX_PINNED)
}

/// Pins `key` from `at`, keeping the time of an earlier pin. An archived
/// PR is left unpinned: archiving ends a pin, and only unarchiving it
/// would let one begin.
pub(crate) fn pin(tx: &Transaction<'_>, key: &PrKey, at: &str) -> Result<()> {
    tx.execute(
        "UPDATE prs SET pinned_at = coalesce(pinned_at, ?3)
         WHERE repo = ?1 AND number = ?2 AND NOT archived",
        params![key.repo.to_string(), key.number, at],
    )?;
    Ok(())
}

/// Ends all of `key`'s pins: by URL and by a label of either kind.
pub(crate) fn unpin(tx: &Transaction<'_>, key: &PrKey) -> Result<()> {
    tx.execute(
        "UPDATE prs SET pinned_at = NULL, label_pinned_at = NULL, mine_pinned_at = NULL
         WHERE repo = ?1 AND number = ?2",
        params![key.repo.to_string(), key.number],
    )?;
    Ok(())
}

/// Ends `key`'s pin by URL if `me` has submitted a review of it since it
/// was pinned, whether from the dashboard or on GitHub: one that's pending
/// or was dismissed, or came before the pin, doesn't count. A label's pin
/// outlives your review.
pub(crate) fn unpin_if_reviewed(tx: &Transaction<'_>, key: &PrKey, me: &str) -> Result<()> {
    tx.execute(
        "UPDATE prs SET pinned_at = NULL
         WHERE repo = ?1 AND number = ?2 AND pinned_at IS NOT NULL
               AND EXISTS (SELECT 1 FROM reviews v
                           WHERE v.repo = prs.repo AND v.number = prs.number
                                 AND lower(v.author) = lower(?3) AND NOT v.by_bot
                                 AND v.state IN ('APPROVED', 'CHANGES_REQUESTED', 'COMMENTED')
                                 AND v.submitted_at >= prs.pinned_at)",
        params![key.repo.to_string(), key.number, me],
    )?;
    Ok(())
}

impl Store {
    /// [`Store::record_pinned_summary`] of a PR whose every comment body
    /// and hunk has been fetched, stored as `Store::record_whole` stores
    /// one. For test fixtures and the dashboard demo only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_whole_pinned(
        &mut self,
        snapshot: &PrSnapshot,
        me: &str,
        profile: &str,
        triggers: &[sanic_core::trigger::Trigger],
        now: &str,
    ) -> Result<Pinned> {
        self.record_with(snapshot, me, profile, triggers, Some(now), Fetched::Full)
    }

    /// Stores `snapshot`, a summary, as [`Store::record_summary`] does, and pins
    /// its PR from `now` (as GitHub writes times), in the same
    /// transaction: a PR added by URL is never stored without its pin, nor
    /// pinned without its row. Pinning an already pinned PR keeps its
    /// time. Your own PRs are stored but never pinned, since `author:@me`
    /// finds them. With [`MAX_PINNED`] others pinned already, nothing is
    /// written.
    pub fn record_pinned_summary(
        &mut self,
        snapshot: &PrSnapshot,
        me: &str,
        profile: &str,
        triggers: &[sanic_core::trigger::Trigger],
        now: &str,
    ) -> Result<Pinned> {
        self.record_with(snapshot, me, profile, triggers, Some(now), Fetched::Summary)
    }

    /// Ends every pin of `key`: a refresh found that no profile covers it,
    /// which it records until the next snapshot.
    pub fn unpin(&mut self, key: &PrKey) -> Result<()> {
        let tx = self.conn.transaction()?;
        unpin(&tx, key)?;
        tx.execute(
            &format!("UPDATE prs SET uncovered_at = {NOW} WHERE repo = ?1 AND number = ?2"),
            params![key.repo.to_string(), key.number],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Whether `key` is pinned, by URL or by a label.
    pub fn is_pinned(&self, key: &PrKey) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {PINNED} FROM prs p WHERE p.repo = ?1 AND p.number = ?2"),
                params![key.repo.to_string(), key.number],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// Whether `key` is tracked and still polled: open, and pinned or
    /// GitHub saw activity on it since `since`, as the lists decide, or it
    /// has no timestamp stored. `None` is no recency window.
    pub fn is_polled(&self, key: &PrKey, since: Option<&str>) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT 1 FROM prs p
                     WHERE p.repo = ?1 AND p.number = ?2 AND p.open
                           AND ({PINNED} OR ?3 IS NULL
                                OR p.github_updated_at IS NULL OR p.github_updated_at >= ?3)"
                ),
                params![key.repo.to_string(), key.number, since],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// The pinned PRs, by URL or by a label, for the poller to refresh on
    /// each reconcile.
    pub fn pinned_prs(&self) -> Result<Vec<PrKey>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT p.repo, p.number FROM prs p WHERE {PINNED}
             ORDER BY coalesce(p.pinned_at, p.label_pinned_at, p.mine_pinned_at), p.repo, p.number"
        ))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(repo, number)| crate::overview::key(&repo, number))
            .collect()
    }

    /// The base and head `key`'s card reports the check of when no review
    /// of it is queued, if it's pinned: its current ones, so a head that
    /// was never checked reads as pending rather than as nothing to say.
    pub(crate) fn pinned_heads(&self, key: &PrKey) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT p.base_sha, p.head_sha FROM prs p
                     WHERE p.repo = ?1 AND p.number = ?2 AND {PINNED}"
                ),
                params![key.repo.to_string(), key.number],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use sanic_core::{
        hold::HeadCheck,
        pr::{Review, ReviewState},
        repo::RepoName,
    };

    use super::*;

    const PINNED_AT: &str = "2026-09-23T12:00:00Z";
    const WINDOW: &str = "2026-09-09T00:00:00Z";

    fn key(number: u32) -> PrKey {
        PrKey {
            repo: RepoName::new("org", "repo"),
            number,
        }
    }

    /// A PR nobody asked you to review, quiet since before the window.
    fn quiet(number: u32, author: &str) -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: key(number),
            title: format!("PR {number}"),
            body: String::new(),
            url: key(number).url(),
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
            updated_at: Some("2020-01-01T00:00:00Z".into()),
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

    fn review(id: &str, author: &str, state: ReviewState, at: &str) -> Review {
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

    fn pin(store: &mut Store, snap: &PrSnapshot) -> Pinned {
        store
            .record_whole_pinned(snap, "me", "default", &[], PINNED_AT)
            .unwrap()
    }

    fn pinned_at(store: &Store, number: u32) -> Option<String> {
        store
            .conn
            .query_row(
                "SELECT pinned_at FROM prs WHERE repo = 'org/repo' AND number = ?1",
                [number],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn by_url_pinned_prs_are_owed_outside_the_window() {
        let mut store = Store::open_in_memory().unwrap();
        let pr = quiet(1, "alice");
        assert_eq!(pin(&mut store, &pr), Pinned::Stored);
        // Quiet and not requested: just tracked, so not owed.
        let other = quiet(2, "alice");
        store.record_whole(&other, "me", "default", &[]).unwrap();

        let owed = store.owed_reviews("me", Some(WINDOW)).unwrap();
        assert_eq!(owed.iter().map(|o| &o.key).collect::<Vec<_>>(), [&pr.key]);
        assert!(store.owed_review(&other.key, "me").unwrap().is_none());
        assert_eq!(store.pinned_prs().unwrap(), [pr.key]);
    }

    #[test]
    fn by_url_pin_ends_when_your_review_is_seen() {
        let after = "2026-09-23T12:00:01Z";
        let before = "2026-09-23T11:59:59Z";
        let cases = [
            (review("r", "me", ReviewState::Pending, after), true),
            (review("r", "me", ReviewState::Dismissed, after), true),
            (review("r", "me", ReviewState::Approved, before), true),
            (review("r", "bob", ReviewState::Approved, after), true),
            (review("r", "me", ReviewState::Approved, after), false),
            (
                review("r", "ME", ReviewState::ChangesRequested, PINNED_AT),
                false,
            ),
            (review("r", "me", ReviewState::Commented, after), false),
        ];
        for (review, still_pinned) in cases {
            let mut store = Store::open_in_memory().unwrap();
            let mut pr = quiet(1, "alice");
            pin(&mut store, &pr);
            let what = format!("{review:?}");
            pr.reviews.push(review);
            // The refresh a post prompts, or a poll after posting on GitHub.
            store.record_whole(&pr, "me", "default", &[]).unwrap();
            assert_eq!(
                !store.pinned_prs().unwrap().is_empty(),
                still_pinned,
                "{what}"
            );
        }
    }

    #[test]
    fn by_url_pin_ends_when_archived() {
        let mut store = Store::open_in_memory().unwrap();
        let pr = quiet(1, "alice");
        pin(&mut store, &pr);
        assert!(store.set_archived(&pr.key, true, "me").unwrap());
        assert!(store.pinned_prs().unwrap().is_empty());
        // Unarchiving doesn't pin it again.
        assert!(store.set_archived(&pr.key, false, "me").unwrap());
        assert!(store.pinned_prs().unwrap().is_empty());
    }

    #[test]
    fn by_url_pin_ends_when_closed() {
        let mut store = Store::open_in_memory().unwrap();
        let (closed, unmatched) = (quiet(1, "alice"), quiet(2, "alice"));
        pin(&mut store, &closed);
        pin(&mut store, &unmatched);
        store
            .mark_closed(&closed.key, sanic_core::pr::ClosedAs::Closed, "me")
            .unwrap();
        assert_eq!(
            store.pinned_prs().unwrap(),
            std::slice::from_ref(&unmatched.key)
        );
        // No profile covers it now.
        store.unpin(&unmatched.key).unwrap();
        assert!(store.pinned_prs().unwrap().is_empty());
    }

    #[test]
    fn by_url_keep_open_spares_pinned_prs() {
        let mut store = Store::open_in_memory().unwrap();
        let pinned = quiet(1, "alice");
        pin(&mut store, &pinned);
        let mut listed = quiet(2, "alice");
        listed.review_requested = true;
        store.record_whole(&listed, "me", "default", &[]).unwrap();

        store.keep_open(&[]).unwrap();
        assert!(store.owed_review(&pinned.key, "me").unwrap().is_some());
        assert!(store.owed_review(&listed.key, "me").unwrap().is_none());
        assert_eq!(store.pinned_prs().unwrap(), [pinned.key]);
    }

    #[test]
    fn by_url_pins_are_capped() {
        let mut store = Store::open_in_memory().unwrap();
        for number in 1..=MAX_PINNED {
            assert_eq!(pin(&mut store, &quiet(number, "alice")), Pinned::Stored);
        }
        let over = quiet(MAX_PINNED + 1, "alice");
        assert_eq!(pin(&mut store, &over), Pinned::Full);
        // Nothing of it was written.
        assert!(store.known(&over.key).unwrap().is_none());
        assert!(store.pr_summary(&over.key).unwrap().is_none());
        assert_eq!(store.pinned_prs().unwrap().len(), MAX_PINNED as usize);

        // A PR that's pinned already can be pinned again, and keeps its time.
        let again = store
            .record_whole_pinned(
                &quiet(1, "alice"),
                "me",
                "default",
                &[],
                "2026-10-01T00:00:00Z",
            )
            .unwrap();
        assert_eq!(again, Pinned::Stored);
        assert_eq!(pinned_at(&store, 1).as_deref(), Some(PINNED_AT));

        // Room again once one ends.
        store.unpin(&key(2)).unwrap();
        assert_eq!(pin(&mut store, &over), Pinned::Stored);
    }

    #[test]
    fn by_url_archived_prs_are_stored_but_not_pinned() {
        let mut store = Store::open_in_memory().unwrap();
        let pr = quiet(1, "alice");
        pin(&mut store, &pr);
        store.set_archived(&pr.key, true, "me").unwrap();
        // Asked for again by URL, it's refreshed but stays unpinned.
        assert_eq!(pin(&mut store, &pr), Pinned::Stored);
        assert!(store.pinned_prs().unwrap().is_empty());
        // And it takes no slot, even at the cap.
        for number in 2..=MAX_PINNED + 1 {
            pin(&mut store, &quiet(number, "alice"));
        }
        assert_eq!(pin(&mut store, &pr), Pinned::Stored);
        assert_eq!(pinned_at(&store, 1), None);
    }

    #[test]
    fn by_url_own_prs_are_stored_but_not_pinned() {
        let mut store = Store::open_in_memory().unwrap();
        let mine = quiet(1, "Me");
        assert_eq!(pin(&mut store, &mine), Pinned::Stored);
        assert!(store.pr_summary(&mine.key).unwrap().is_some());
        assert!(store.pinned_prs().unwrap().is_empty());
        assert_eq!(pinned_at(&store, 1), None);
        // The cap doesn't apply to them either.
        for number in 2..=MAX_PINNED + 1 {
            pin(&mut store, &quiet(number, "alice"));
        }
        assert_eq!(
            pin(&mut store, &quiet(MAX_PINNED + 2, "Me")),
            Pinned::Stored
        );
    }

    #[test]
    fn by_url_missing_check_is_pending_on_a_pinned_pr() {
        let mut store = Store::open_in_memory().unwrap();
        let (pinned, tracked) = (quiet(1, "alice"), quiet(2, "alice"));
        pin(&mut store, &pinned);
        store.record_whole(&tracked, "me", "default", &[]).unwrap();

        let hold = store.claude_hold(&pinned.key).unwrap().unwrap();
        assert_eq!(hold.head, HeadCheck::Pending);
        assert!(hold.findings.is_empty() && !hold.warns());
        // Nothing queued waits on it.
        assert!(!hold.queued && !hold.waits());
        // An unpinned PR with nothing queued has nothing to wait on, as before.
        assert_eq!(store.claude_hold(&tracked.key).unwrap(), None);

        // The check of another head doesn't stand for the current one.
        store
            .record_check(&pinned.key, "b1", "older", Ok(&[]))
            .unwrap();
        assert_eq!(
            store.claude_hold(&pinned.key).unwrap().unwrap().head,
            HeadCheck::Pending
        );
        store
            .record_check(&pinned.key, "b1", "h1", Err("clone failed"))
            .unwrap();
        let hold = store.claude_hold(&pinned.key).unwrap().unwrap();
        assert_eq!(hold.head, HeadCheck::Failed("clone failed".into()));
        assert!(hold.warns());
        store
            .record_check(&pinned.key, "b1", "h1", Ok(&[]))
            .unwrap();
        assert_eq!(store.claude_hold(&pinned.key).unwrap(), None);
    }
}
