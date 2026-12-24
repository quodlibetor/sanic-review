//! Turning triggers into queued review runs, once a PR has gone quiet.
//!
//! A review trigger starts a per-PR timer. Any later trigger on the PR
//! restarts it, and a later review trigger also replaces the pending
//! request, so a burst of pushes produces one review of the final head.
//! When the timer runs out, the store queues the run, which is idempotent
//! per head SHA and supersedes the PR's run that hasn't started yet. A
//! review a hold will catch skips the timer: it's queued, held, at once.
//!
//! Every refresh sends an update, triggers or not, so a review you owe
//! with nothing on its way, because its queued review was dropped, is
//! queued again as intake queues one ([`heal`]).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

/// When each PR's debounced review is due to be queued. Published by the
/// scheduler for the TUI; it's only in memory, like the debounce itself.
pub type DueTimes = HashMap<PrKey, std::time::Instant>;

use color_eyre::eyre::Result;
use sanic_core::{
    manual::ManualReviews,
    pr::PrKey,
    run::{QueuedRun, ReviewRequest, ReviewTrigger},
    skip::{PrFacts, Skip, SkipRules},
    trigger::Trigger,
};
use sanic_store::{Store, Unqueued};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, sleep_until},
};
use tracing::{debug, info, warn};

use crate::poll::Refreshed;

/// A refreshed PR's triggers, as the scheduler sees them.
#[derive(Debug, Clone)]
pub struct Update {
    pub key: PrKey,
    pub author: String,
    pub profile: String,
    pub head_sha: String,
    pub base_sha: String,
    pub triggers: Vec<Trigger>,
    /// The quiet period configured when the update was sent, so a config
    /// reload applies to the next update without restarting the scheduler.
    pub quiet: Duration,
    /// You just added the PR by URL, so a review you owe that has never
    /// had a run is queued too, not only one whose queued review was
    /// dropped; see [`heal`].
    pub added: bool,
}

impl Update {
    #[must_use]
    pub fn new(refreshed: &Refreshed, quiet: Duration) -> Self {
        let snap = &refreshed.snapshot;
        Self {
            key: snap.key.clone(),
            author: snap.author.clone(),
            profile: refreshed.profile.clone(),
            head_sha: snap.head_sha.clone(),
            base_sha: snap.base_sha.clone(),
            triggers: refreshed.triggers.clone(),
            quiet,
            added: false,
        }
    }

    /// The review this update asks for, if any. `reply` and `respond`
    /// triggers will get runs of their own.
    fn review(&self) -> Option<ReviewRequest> {
        let trigger = self
            .triggers
            .iter()
            .filter_map(|t| match t {
                Trigger::ReviewRequested { .. }
                | Trigger::AuthorListed { .. }
                | Trigger::ReadyForReview { .. } => Some(ReviewTrigger::Requested),
                Trigger::Push { from_sha, .. } => Some(ReviewTrigger::Push {
                    from_sha: from_sha.clone(),
                }),
                Trigger::Reply { .. } | Trigger::Feedback { .. } | Trigger::Approved { .. } => None,
            })
            .reduce(ReviewTrigger::merge)?;
        Some(ReviewRequest {
            key: self.key.clone(),
            author: self.author.clone(),
            profile: self.profile.clone(),
            head_sha: self.head_sha.clone(),
            base_sha: self.base_sha.clone(),
            trigger,
        })
    }

    /// Whether this counts as activity on the PR. An approval is only
    /// informational, so it doesn't delay anything.
    fn is_activity(&self) -> bool {
        self.triggers
            .iter()
            .any(|t| !matches!(t, Trigger::Approved { .. }))
    }
}

/// A review request, or a listed author's open PR you haven't reviewed,
/// that was already standing when this process first refreshed the PR.
/// Detection treats it as seen, so without this one that arrived just
/// before a restart, while its review was still being debounced, would
/// never be reviewed. Heads already reviewed are skipped when the run is
/// queued.
#[must_use]
pub fn standing_request(refreshed: &Refreshed, me: &str) -> Option<Trigger> {
    let snap = &refreshed.snapshot;
    let already = refreshed.triggers.iter().any(|t| {
        matches!(
            t,
            Trigger::ReviewRequested { .. } | Trigger::AuthorListed { .. }
        )
    });
    if snap.is_authored_by(me) || already {
        return None;
    }
    let head_sha = snap.head_sha.clone();
    if snap.review_requested {
        Some(Trigger::ReviewRequested { head_sha })
    } else if snap.listed_author && !snap.is_draft && !snap.is_reviewer(me) {
        Some(Trigger::AuthorListed { head_sha })
    } else {
        None
    }
}

/// Pending reviews and when each is due.
#[derive(Debug, Default)]
pub struct Debouncer {
    pending: HashMap<PrKey, (Instant, ReviewRequest)>,
}

impl Debouncer {
    pub fn offer(&mut self, update: &Update, now: Instant) {
        let due = now + update.quiet;
        match (self.pending.remove(&update.key), update.review()) {
            (Some((_, queued)), Some(newer)) => {
                let trigger = queued.trigger.merge(newer.trigger.clone());
                let request = ReviewRequest { trigger, ..newer };
                self.pending.insert(update.key.clone(), (due, request));
            }
            (None, Some(request)) => {
                self.pending.insert(update.key.clone(), (due, request));
            }
            (Some((at, queued)), None) => {
                let at = if update.is_activity() { due } else { at };
                self.pending.insert(update.key.clone(), (at, queued));
            }
            (None, None) => {}
        }
    }

    /// Drops `key`'s pending request, if any.
    pub fn forget(&mut self, key: &PrKey) {
        self.pending.remove(key);
    }

    /// Removes and returns `key`'s pending request, if any, due or not.
    pub fn take(&mut self, key: &PrKey) -> Option<ReviewRequest> {
        self.pending.remove(key).map(|(_, request)| request)
    }

    /// `key`'s pending request, if any.
    #[must_use]
    pub fn pending(&self, key: &PrKey) -> Option<&ReviewRequest> {
        self.pending.get(key).map(|(_, request)| request)
    }

    #[must_use]
    pub fn due_times(&self) -> DueTimes {
        self.pending
            .iter()
            .map(|(key, (due, _))| (key.clone(), due.into_std()))
            .collect()
    }

    #[must_use]
    pub fn next_due(&self) -> Option<Instant> {
        self.pending.values().map(|(due, _)| *due).min()
    }

    /// Removes and returns the requests due by `now`.
    pub fn take_due(&mut self, now: Instant) -> Vec<ReviewRequest> {
        let keys: Vec<PrKey> = self
            .pending
            .iter()
            .filter(|(_, (due, _))| *due <= now)
            .map(|(key, _)| key.clone())
            .collect();
        keys.into_iter()
            .filter_map(|key| self.pending.remove(&key))
            .map(|(_, request)| request)
            .collect()
    }
}

/// Debounces `updates` and sends each run the store accepts to `runs`,
/// publishing pending reviews' due times to `due`. A PR `skips` rules out
/// when its review comes due is logged and not queued. What `runs`
/// receives of profiles `manual` holds is held, and it says so itself;
/// one `manual` lists only isn't queued. A review a hold will catch is
/// queued without the quiet period. After each update, a PR with nothing
/// pending here is [`heal`]ed.
/// Returns when `updates` closes.
pub async fn schedule(
    mut updates: mpsc::UnboundedReceiver<Update>,
    store: Arc<Mutex<Store>>,
    runs: mpsc::UnboundedSender<QueuedRun>,
    due: watch::Sender<DueTimes>,
    skips: watch::Receiver<SkipRules>,
    manual: watch::Receiver<ManualReviews>,
    me: String,
) -> Result<()> {
    let mut debouncer = Debouncer::default();
    loop {
        due.send_replace(debouncer.due_times());
        let next = debouncer.next_due();
        tokio::select! {
            update = updates.recv() => match update {
                Some(mut update) => {
                    let mut guard = store.lock().unwrap_or_else(PoisonError::into_inner);
                    let settled = drop_settled_review(&mut update, &mut guard);
                    if settled {
                        // A request pending for an earlier head is stale:
                        // the PR is back on one that's already reviewed.
                        debouncer.forget(&update.key);
                    }
                    debouncer.offer(&update, Instant::now());
                    // One a hold will catch has nothing to wait for: it's
                    // held as soon as it's queued, until you start it.
                    let held = debouncer
                        .pending(&update.key)
                        .is_some_and(|request| will_hold(&manual.borrow(), &guard, request));
                    let now = held.then(|| debouncer.take(&update.key)).flatten();
                    drop(guard);
                    if let Some(request) = now {
                        debug!(url = %request.key.url(), "a hold would catch it: not debounced");
                        if queue_request(request, &store, &runs, &skips, &manual, &me)
                            == Queued::Stopped
                        {
                            return Ok(());
                        }
                    }
                    // A review waiting out the quiet period is on its way.
                    if debouncer.pending(&update.key).is_none()
                        && heal(&update, &store, &runs, &skips, &manual, &me)
                            == Some(Queued::Stopped)
                    {
                        return Ok(());
                    }
                }
                None => return Ok(()),
            },
            () = sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
                for request in debouncer.take_due(Instant::now()) {
                    if queue_request(request, &store, &runs, &skips, &manual, &me)
                        == Queued::Stopped
                    {
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Whether `request` queues nothing: `manual` lists its PR only, and you
/// haven't started a review of it by hand or put it in an open label. Not
/// if the store can't say, so it's queued and held.
fn list_only(manual: &ManualReviews, store: &Store, request: &ReviewRequest) -> bool {
    manual.lists(&request.profile, &request.author) && nothing_exempts(store, request)
}

/// Whether nothing of yours takes `request`'s PR off a list-only rule: you
/// haven't started a review of it by hand or put it in an open label. Not
/// if the store can't say.
fn nothing_exempts(store: &Store, request: &ReviewRequest) -> bool {
    match (
        store.started_by_hand(&request.key),
        store.in_open_label(&request.key),
    ) {
        (Ok(started), Ok(member)) => !started && !member,
        (Err(err), _) | (_, Err(err)) => {
            warn!(
                url = %request.key.url(),
                "checking for a review started by hand or a label failed, so queueing it: {err:?}"
            );
            false
        }
    }
}

/// Whether a review of `request` would be held once queued, or isn't
/// queued: `manual` holds or lists its profile and author, or something of
/// its PR is known to reach `.claude`. A head not checked yet isn't: its
/// check may find nothing, and then it starts by itself. Held if the
/// store can't say.
fn will_hold(manual: &ManualReviews, store: &Store, request: &ReviewRequest) -> bool {
    if manual.holds(&request.profile, &request.author) || list_only(manual, store, request) {
        return true;
    }
    match store.reaches_claude(&request.key, &request.base_sha, &request.head_sha) {
        Ok(found) => found,
        Err(err) => {
            warn!(
                url = %request.key.url(),
                "checking for a `.claude` hold failed, so not debouncing: {err:?}"
            );
            true
        }
    }
}

/// Queues a review of `update`'s PR as intake does, through
/// [`queue_request`] with no quiet period, when it's a review you owe with
/// nothing on its way ([`Store::unqueued_review`]): its latest review was
/// queued and dropped before it ran, or, for a PR you just `added` by URL,
/// it has never had one. That's how a PR that's owed again, re-pinned or
/// re-requested after its queued review was dropped, gets one, held as any
/// request is, and through the `.claude` hold. A PR added by URL is one
/// you review, as a requested one is: the config's rules alone decide
/// whether its review is held or runs. A PR a skip, the stale
/// check or list-only turns away is left as it is, quietly, since every
/// refresh asks again; so is one whose head already has a review. `None`
/// if nothing was queued.
fn heal(
    update: &Update,
    store: &Mutex<Store>,
    runs: &mpsc::UnboundedSender<QueuedRun>,
    skips: &watch::Receiver<SkipRules>,
    manual: &watch::Receiver<ManualReviews>,
    me: &str,
) -> Option<Queued> {
    let key = &update.key;
    let request = {
        let store = store.lock().unwrap_or_else(PoisonError::into_inner);
        let unqueued = store.unqueued_review(key, me).unwrap_or_else(|err| {
            warn!(url = %key.url(), "checking for a dropped review failed: {err:?}");
            None
        });
        match unqueued {
            Some(Unqueued::Dropped) => {}
            Some(Unqueued::Never) if update.added => {}
            _ => return None,
        }
        match skip(&store, &skips.borrow(), key, me) {
            Ok(None) => {}
            Ok(Some(skip)) => {
                debug!(url = %key.url(), "nothing queued for it, and it's skipped: {skip}");
                return None;
            }
            Err(err) => {
                warn!(url = %key.url(), "checking whether to skip it failed: {err:?}");
                return None;
            }
        }
        let request = store
            .review_request(key)
            .and_then(|req| {
                req.map(|req| crate::serve::resumed_request(&store, req))
                    .transpose()
            })
            .unwrap_or_else(|err| {
                warn!(url = %key.url(), "reading its review request failed: {err:?}");
                None
            })?;
        // Nor one that may be, while a team's members are unknown: it would
        // be queued and held, then dropped once they arrive. Except one just
        // added, which no later refresh asks for again: it's queued and held
        // as a request is until they're known.
        let manual_now = manual.borrow();
        let may_list = if update.added {
            manual_now.lists(&request.profile, &request.author)
        } else {
            manual_now.may_list(&request.profile, &request.author)
        };
        drop(manual_now);
        if may_list && nothing_exempts(&store, &request) {
            debug!(url = %key.url(), "nothing queued for it, and it's only listed");
            return None;
        }
        match store.has_review(&request) {
            Ok(false) => {}
            Ok(true) => return None,
            Err(err) => {
                warn!(url = %key.url(), "checking for an existing review failed: {err:?}");
                return None;
            }
        }
        request
    };
    info!(url = %key.url(), "no review of it is on its way: queueing one");
    Some(queue_request(request, store, runs, skips, manual, me))
}

/// What [`queue_request`] did with a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Queued {
    /// A run is queued and sent to the hold task; `held` if it will wait.
    Run { held: bool },
    /// A skip rule or the stale check rules it out, worded as the lead's
    /// skip line.
    Skipped(String),
    /// Manual reviews list its PR only.
    ListOnly,
    /// Its head already has a queued, running or succeeded review.
    Already,
    /// The store failed; it's logged.
    Failed,
    /// `runs` is closed: `serve` is stopping.
    Stopped,
}

/// Queues `request`, unless `skips` rules it out now, and sends the run
/// to `runs`.
pub(crate) fn queue_request(
    mut request: ReviewRequest,
    store: &Mutex<Store>,
    runs: &mpsc::UnboundedSender<QueuedRun>,
    skips: &watch::Receiver<SkipRules>,
    manual: &watch::Receiver<ManualReviews>,
    me: &str,
) -> Queued {
    let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
    // Checked now rather than when the trigger arrived, so a title edit
    // or config reload in the meantime counts.
    match skip(&store, &skips.borrow(), &request.key, me) {
        Ok(Some(skip)) => {
            info!(url = %request.key.url(), "review skipped: {skip}");
            return Queued::Skipped(skip);
        }
        Ok(None) => {}
        Err(err) => warn!(
            url = %request.key.url(),
            "checking whether to skip the review failed: {err:?}"
        ),
    }
    if list_only(&manual.borrow(), &store, &request) {
        info!(
            url = %request.key.url(),
            "review not queued: {} isn't in auto_review_authors (other_authors = \"list\"); \
             start it with r, Review now or sanic-review review",
            request.author
        );
        return Queued::ListOnly;
    }
    // This supersedes the PR's queued review of an older head, which a
    // hold may have kept since its trigger arrived, so it keeps what that
    // one asked for, as the debounce would have: it never ran.
    match store.queued_review(&request.key) {
        Ok(Some(queued)) if queued.request.head_sha != request.head_sha => {
            request.trigger = queued.request.trigger.merge(request.trigger);
        }
        Ok(_) => {}
        Err(err) => warn!(
            url = %request.key.url(),
            "reading the PR's queued review failed, so not merging with it: {err:?}"
        ),
    }
    match store.queue_review(&request) {
        Ok(Some(run)) => {
            // The hold logs a held one when it arrives.
            let held = crate::serve::held_why(&manual.borrow(), &store, &run).is_some();
            if held {
                debug!(url = %request.key.url(), run = run.id, "review queued");
            } else {
                info!(url = %request.key.url(), run = run.id, "review queued");
            }
            if runs.send(run).is_ok() {
                Queued::Run { held }
            } else {
                Queued::Stopped
            }
        }
        Ok(None) => {
            debug!(
                url = %request.key.url(),
                head = %request.head_sha,
                "already reviewed"
            );
            Queued::Already
        }
        Err(err) => {
            warn!(url = %request.key.url(), "queueing review failed: {err:?}");
            Queued::Failed
        }
    }
}

/// Drops `update`'s review triggers when their head already has a
/// queued, running or succeeded review: debouncing it would only end in
/// the store skipping it, and meanwhile the PR would look like it's
/// waiting. That's how a restart's standing requests arrive for reviews
/// that are already queued. Other triggers still count as activity.
/// `true` if it dropped them.
fn drop_settled_review(update: &mut Update, store: &mut Store) -> bool {
    let Some(request) = update.review() else {
        return false;
    };
    match store.has_review(&request) {
        Ok(true) => {
            debug!(
                url = %request.key.url(),
                head = %request.head_sha,
                "already has a review; not debounced"
            );
            update.triggers.retain(|t| {
                !matches!(
                    t,
                    Trigger::ReviewRequested { .. }
                        | Trigger::AuthorListed { .. }
                        | Trigger::Push { .. }
                        | Trigger::ReadyForReview { .. }
                )
            });
            true
        }
        Ok(false) => false,
        Err(err) => {
            warn!(
                url = %request.key.url(),
                "checking for an existing review failed: {err:?}"
            );
            false
        }
    }
}

/// Why `key` isn't reviewed automatically, if it isn't: a skip rule, or
/// it's [`Stale`](sanic_store::Stale) as last polled.
pub(crate) fn skip(
    store: &Store,
    rules: &SkipRules,
    key: &PrKey,
    me: &str,
) -> Result<Option<String>> {
    if let Some(skip) = skip_rule(store, rules, key, me)? {
        return Ok(Some(skip.to_string()));
    }
    Ok(store.stale_reason(key, me)?.map(|stale| stale.to_string()))
}

/// The skip rule that applies to `key` as last polled, if one does.
pub(crate) fn skip_rule(
    store: &Store,
    rules: &SkipRules,
    key: &PrKey,
    me: &str,
) -> Result<Option<Skip>> {
    let summary = store.pr_summary(key)?;
    let approved_by_me = summary.is_some() && store.approval_stands(key, me)?;
    Ok(summary.and_then(|pr| {
        rules.decide(&PrFacts {
            profile: &pr.profile,
            title: &pr.title,
            author: &pr.author,
            is_draft: pr.is_draft,
            archived: pr.archived,
            head_sha: &pr.head_sha,
            head_reviewers: &pr.head_reviewers,
            me,
            approved_by_me,
            review_requested: pr.review_requested,
        })
    }))
}

#[cfg(test)]
mod tests {
    use sanic_core::{hold::Finding, label::LabelName, pr::PrSnapshot, repo::RepoName};

    use super::*;

    const QUIET: Duration = Duration::from_mins(2);

    fn key(number: u32) -> PrKey {
        PrKey {
            repo: RepoName::new("org", "repo"),
            number,
        }
    }

    fn update(number: u32, head: &str, triggers: Vec<Trigger>) -> Update {
        Update {
            key: key(number),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: head.into(),
            base_sha: "b".into(),
            triggers,
            quiet: QUIET,
            added: false,
        }
    }

    fn requested(head: &str) -> Trigger {
        Trigger::ReviewRequested {
            head_sha: head.into(),
        }
    }

    fn push(from: &str, to: &str) -> Trigger {
        Trigger::Push {
            from_sha: from.into(),
            to_sha: to.into(),
        }
    }

    fn reply() -> Trigger {
        Trigger::Reply {
            thread_id: "t".into(),
            comment_ids: vec!["c".into()],
        }
    }

    fn approved() -> Trigger {
        Trigger::Approved {
            review_ids: vec!["r".into()],
            reviewers: vec!["bob".into()],
        }
    }

    #[test]
    fn a_newer_head_replaces_the_pending_review_but_stays_full() {
        let t0 = Instant::now();
        let mut d = Debouncer::default();
        d.offer(&update(1, "h1", vec![requested("h1")]), t0);
        d.offer(
            &update(1, "h2", vec![push("h1", "h2")]),
            t0 + Duration::from_secs(10),
        );
        assert!(d.take_due(t0 + QUIET).is_empty());
        let due = d.take_due(t0 + QUIET + Duration::from_secs(10));
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].head_sha, "h2");
        assert_eq!(due[0].trigger, ReviewTrigger::Requested);
        assert_eq!(d.next_due(), None);
    }

    #[test]
    fn replies_delay_a_pending_review_and_approvals_do_not() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(30);
        let mut d = Debouncer::default();
        d.offer(&update(1, "h1", vec![requested("h1")]), t0);
        d.offer(&update(1, "h1", vec![approved()]), later);
        assert_eq!(d.next_due(), Some(t0 + QUIET));
        d.offer(&update(1, "h1", vec![reply()]), later);
        assert_eq!(d.next_due(), Some(later + QUIET));
    }

    #[test]
    fn a_reloaded_quiet_period_applies_to_the_next_update() {
        let t0 = Instant::now();
        let mut d = Debouncer::default();
        let mut short = update(1, "h1", vec![requested("h1")]);
        short.quiet = Duration::from_secs(5);
        d.offer(&short, t0);
        assert_eq!(d.next_due(), Some(t0 + Duration::from_secs(5)));
    }

    #[test]
    fn non_review_triggers_alone_queue_nothing() {
        let mut d = Debouncer::default();
        d.offer(&update(1, "h1", vec![reply()]), Instant::now());
        assert_eq!(d.next_due(), None);
    }

    #[test]
    fn prs_are_debounced_independently() {
        let t0 = Instant::now();
        let mut d = Debouncer::default();
        d.offer(&update(1, "h1", vec![requested("h1")]), t0);
        d.offer(
            &update(2, "h9", vec![requested("h9")]),
            t0 + Duration::from_secs(60),
        );
        let first = d.take_due(t0 + QUIET);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].key, key(1));
        assert_eq!(d.next_due(), Some(t0 + Duration::from_secs(60) + QUIET));
    }

    fn refreshed(author: &str, requested: bool, triggers: Vec<Trigger>) -> Refreshed {
        Refreshed {
            snapshot: snapshot(author, requested),
            profile: "default".into(),
            triggers,
        }
    }

    #[test]
    fn standing_requests_on_others_prs_are_reviewed() {
        assert_eq!(
            standing_request(&refreshed("alice", true, vec![]), "me"),
            Some(requested("h1"))
        );
        assert_eq!(standing_request(&refreshed("Me", true, vec![]), "me"), None);
        assert_eq!(
            standing_request(&refreshed("alice", false, vec![]), "me"),
            None
        );
        // A fresh request already triggers a review.
        assert_eq!(
            standing_request(&refreshed("alice", true, vec![requested("h1")]), "me"),
            None
        );
    }

    fn snapshot(author: &str, review_requested: bool) -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: key(1),
            title: "t".into(),
            body: String::new(),
            url: "u".into(),
            author: author.into(),
            head_sha: "h1".into(),
            base_sha: "b".into(),
            is_draft: false,
            review_requested,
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

    fn store() -> Arc<Mutex<Store>> {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&snapshot("alice", true), "me", "default", &[])
            .unwrap();
        Arc::new(Mutex::new(store))
    }

    #[tokio::test(start_paused = true)]
    async fn runs_are_queued_once_the_pr_goes_quiet() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let task = tokio::spawn(schedule(
            rx,
            store(),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));
        let start = Instant::now();

        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        tokio::time::sleep(Duration::from_secs(90)).await;
        tx.send(update(1, "h2", vec![push("h1", "h2")])).unwrap();
        tokio::task::yield_now().await;
        // The push restarted the quiet period.
        assert_eq!(
            *due.borrow(),
            DueTimes::from([(key(1), (Instant::now() + QUIET).into_std())])
        );
        let run = runs.recv().await.unwrap();
        tokio::task::yield_now().await;
        assert!(due.borrow().is_empty());
        assert_eq!(start.elapsed(), Duration::from_secs(90) + QUIET);
        assert_eq!(run.request.head_sha, "h2");

        // Asking again for the same head doesn't queue a second review.
        tx.send(update(1, "h2", vec![requested("h2")])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        assert!(runs.try_recv().is_err());
    }

    /// A review a hold would catch is queued, held, at once: there's
    /// nothing to wait for. `findings` are what the PR's changes already
    /// reach of `.claude`.
    async fn queued_at_once(manual: ManualReviews, findings: &[Finding]) {
        let store = store();
        store
            .lock()
            .unwrap()
            .record_check(&key(1), "b", "h1", Ok(findings))
            .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let task = tokio::spawn(schedule(
            rx,
            store,
            runs_tx,
            due_tx,
            skips,
            watch::channel(manual).1,
            "me".into(),
        ));
        let start = Instant::now();
        tx.send(update(1, "h2", vec![push("h1", "h2")])).unwrap();
        let run = runs.recv().await.unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(run.request.head_sha, "h2");
        tokio::task::yield_now().await;
        assert!(
            due.borrow().is_empty(),
            "nothing waits out the quiet period"
        );
        drop(tx);
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn reviews_manual_reviews_hold_skip_the_quiet_period() {
        queued_at_once(ManualReviews::runner(true), &[]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn reviews_of_prs_held_for_claude_skip_the_quiet_period() {
        let found = [Finding::Path(".claude/agents/a.md".into())];
        queued_at_once(ManualReviews::default(), &found).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_review_superseded_at_once_keeps_what_it_asked_for() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let task = tokio::spawn(schedule(
            rx,
            store(),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::runner(true)).1,
            "me".into(),
        ));

        tx.send(update(1, "h2", vec![push("h1", "h2")])).unwrap();
        let first = runs.recv().await.unwrap();
        assert_eq!(
            first.request.trigger,
            ReviewTrigger::Push {
                from_sha: "h1".into()
            }
        );
        // h2 was never reviewed, so the next one still starts from h1.
        tx.send(update(1, "h3", vec![push("h2", "h3")])).unwrap();
        let second = runs.recv().await.unwrap();
        assert_eq!(second.request.head_sha, "h3");
        assert_eq!(second.request.trigger, first.request.trigger);
        // And a full review stays full.
        tx.send(update(1, "h4", vec![requested("h4")])).unwrap();
        runs.recv().await.unwrap();
        tx.send(update(1, "h5", vec![push("h4", "h5")])).unwrap();
        assert_eq!(
            runs.recv().await.unwrap().request.trigger,
            ReviewTrigger::Requested
        );
        drop(tx);
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn skipped_prs_are_not_queued_and_reloads_count() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let skipping = |pattern: &str| {
            let config = sanic_core::config::Config::parse(
                &format!(
                    "[review_requests]\nskip_titles = [\"{pattern}\"]\n\
                     [profile.default]\nrepos = [{{ github = \"org\" }}]\n"
                ),
                std::path::Path::new("/"),
                &NoCheckouts,
            )
            .unwrap();
            config.skip_rules()
        };
        let (skips_tx, skips) = watch::channel(skipping("t*"));
        let task = tokio::spawn(schedule(
            rx,
            store(),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));

        // The stored title is "t".
        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        assert!(runs.try_recv().is_err());

        skips_tx.send_replace(skipping("other*"));
        tx.send(update(1, "h2", vec![push("h1", "h2")])).unwrap();
        let run = runs.recv().await.unwrap();
        assert_eq!(run.request.head_sha, "h2");
        drop(tx);
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn prs_by_skipped_authors_are_not_queued() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let config = sanic_core::config::Config::parse(
            "[review_requests]\nauthors = [\"*\", \"!Alice\"]\n\
             [profile.default]\nrepos = [{ github = \"org\" }]\n",
            std::path::Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();
        let (skips_tx, skips) = watch::channel(config.skip_rules());
        let task = tokio::spawn(schedule(
            rx,
            store(),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));

        // The stored author is "alice".
        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        assert!(runs.try_recv().is_err());

        skips_tx.send_replace(SkipRules::default());
        tx.send(update(1, "h2", vec![push("h1", "h2")])).unwrap();
        let run = runs.recv().await.unwrap();
        assert_eq!(run.request.head_sha, "h2");
        drop(tx);
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn drafts_wait_until_ready_for_review() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let store = store();
        let mut draft = snapshot("alice", true);
        draft.is_draft = true;
        store
            .lock()
            .unwrap()
            .record_whole(&draft, "me", "default", &[])
            .unwrap();
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(&store),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));

        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        assert!(runs.try_recv().is_err());

        draft.is_draft = false;
        store
            .lock()
            .unwrap()
            .record_whole(&draft, "me", "default", &[])
            .unwrap();
        let ready = Trigger::ReadyForReview {
            head_sha: "h1".into(),
        };
        tx.send(update(1, "h1", vec![ready])).unwrap();
        let run = runs.recv().await.unwrap();
        assert_eq!(run.request.trigger, ReviewTrigger::Requested);
        drop(tx);
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn archived_prs_are_not_queued() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let store = store();
        store
            .lock()
            .unwrap()
            .set_archived(&key(1), true, "me")
            .unwrap();
        let task = tokio::spawn(schedule(
            rx,
            store,
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));
        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        assert!(runs.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn closed_or_withdrawn_prs_are_not_queued() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let store = store();
        {
            let mut store = store.lock().unwrap();
            let mut withdrawn = snapshot("alice", true);
            withdrawn.key = key(2);
            withdrawn.review_requested = false;
            store
                .record_whole(&withdrawn, "me", "default", &[])
                .unwrap();
            store
                .remember_closed(&key(1), "2026-09-01T00:00:00Z")
                .unwrap();
        }
        let task = tokio::spawn(schedule(
            rx,
            store,
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));
        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        tx.send(update(2, "h1", vec![requested("h1")])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        assert!(runs.try_recv().is_err());
    }

    /// A request withdrawn while its review was held drops the review; the
    /// PR added back by URL is owed again, and its review is queued again,
    /// held under manual reviews, as soon as `serve` hands it over, whether
    /// from the add or from a refresh. Nothing is queued while a skip or
    /// list-only turns it away, nor for a PR never queued unless it was
    /// just added.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_review_is_queued_again_once_the_pr_is_owed_again() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let manual = ManualReviews::runner(true);
        let store = store();
        let held = {
            let mut store = store.lock().unwrap();
            let request = store.review_request(&key(1)).unwrap().unwrap();
            let held = store.queue_review(&request).unwrap().unwrap();
            // A teammate's approval clears the team's request.
            store
                .record_whole(&snapshot("alice", false), "me", "default", &[])
                .unwrap();
            let dropped = store.supersede_stale_reviews("me", None).unwrap();
            assert_eq!(dropped, [(key(1), sanic_store::Stale::NotReviewer)]);
            assert_eq!(store.owed_review(&key(1), "me").unwrap(), None);
            held
        };
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(&store),
            runs_tx,
            due_tx,
            skips,
            watch::channel(manual.clone()).1,
            "me".into(),
        ));
        // Not owed: a refresh queues nothing.
        tx.send(update(1, "h1", vec![])).unwrap();
        tokio::task::yield_now().await;
        assert!(runs.try_recv().is_err());

        // Added back by URL: pinned, so owed, and no longer stale.
        store
            .lock()
            .unwrap()
            .record_whole_pinned(
                &snapshot("alice", false),
                "me",
                "default",
                &[],
                "2026-09-01T00:00:00Z",
            )
            .unwrap();
        tx.send(Update {
            added: true,
            ..update(1, "h1", vec![])
        })
        .unwrap();
        tokio::task::yield_now().await;
        // The dropped run of the head, queued again.
        let run = runs.try_recv().unwrap();
        assert_eq!(run.id, held.id);
        assert_eq!(run.request.head_sha, "h1");
        assert_eq!(
            store.lock().unwrap().run(run.id).unwrap().unwrap().status,
            "queued"
        );
        assert!(due.borrow().is_empty(), "never shown as waiting");
        {
            let store = store.lock().unwrap();
            assert_eq!(
                crate::serve::held_why(&manual, &store, &run),
                Some("manual reviews are on")
            );
            let owed = store.owed_review(&key(1), "me").unwrap().unwrap();
            assert_eq!(
                owed.review_now(None, &manual, false),
                sanic_core::start::ReviewNow::Start(sanic_core::start::Why::Held)
            );
        }
        // A refresh's stale sweep leaves it: you asked for it by URL.
        let dropped = store.lock().unwrap().supersede_stale_reviews("me", None);
        assert_eq!(dropped.unwrap(), []);
        // Queued now, so the next refresh queues nothing more.
        tx.send(update(1, "h1", vec![])).unwrap();
        tokio::task::yield_now().await;
        assert!(runs.try_recv().is_err());

        // Dropped again, by archiving: a skip keeps it from coming back.
        store
            .lock()
            .unwrap()
            .set_archived(&key(1), true, "me")
            .unwrap();
        store
            .lock()
            .unwrap()
            .supersede_queued_reviews(|_, _| true)
            .unwrap();
        tx.send(update(1, "h1", vec![])).unwrap();
        tokio::task::yield_now().await;
        assert!(runs.try_recv().is_err(), "archived");
        drop(tx);
        task.await.unwrap().unwrap();
    }

    /// A team request a teammate's review cleared leaves the PR owed with
    /// its dropped review undone: refreshes queue nothing, whether or not
    /// it was pushed to, as nothing asks for one any more.
    #[tokio::test(start_paused = true)]
    async fn a_teammate_cleared_request_queues_nothing_by_itself() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let store = store();
        {
            let mut store = store.lock().unwrap();
            let request = store.review_request(&key(1)).unwrap().unwrap();
            let run = store.queue_review(&request).unwrap().unwrap();
            store.supersede_run(run.id).unwrap();
            let mut cleared = snapshot("alice", false);
            cleared.asked_at = Some("2026-09-01T00:00:00Z".into());
            cleared.reviews = vec![sanic_core::pr::Review {
                id: "r1".into(),
                author: "bob".into(),
                state: sanic_core::pr::ReviewState::Commented,
                body: String::new(),
                submitted_at: "2026-09-02T00:00:00Z".into(),
                commit: Some("h1".into()),
                by_bot: false,
            }];
            cleared.head_sha = "h2".into();
            store.record_whole(&cleared, "me", "default", &[]).unwrap();
            assert!(store.owed_review(&key(1), "me").unwrap().is_some());
        }
        let task = tokio::spawn(schedule(
            rx,
            store,
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));
        tx.send(update(1, "h2", vec![])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        assert!(runs.try_recv().is_err());
    }

    /// A refresh never queues a review of a PR you owe that nothing has
    /// ever queued, such as one you reviewed before `serve` first saw it:
    /// first sight is a baseline. Adding it by URL does.
    #[tokio::test(start_paused = true)]
    async fn only_an_added_pr_with_no_runs_is_queued_without_a_trigger() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let task = tokio::spawn(schedule(
            rx,
            store(),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::runner(true)).1,
            "me".into(),
        ));
        tx.send(update(1, "h1", vec![])).unwrap();
        tokio::task::yield_now().await;
        assert!(runs.try_recv().is_err());
        tx.send(Update {
            added: true,
            ..update(1, "h1", vec![])
        })
        .unwrap();
        tokio::task::yield_now().await;
        assert_eq!(runs.try_recv().unwrap().request.head_sha, "h1");
        drop(tx);
        task.await.unwrap().unwrap();
    }

    /// A scheduler running over a PR you only added by URL.
    struct Added {
        tx: mpsc::UnboundedSender<Update>,
        runs: mpsc::UnboundedReceiver<QueuedRun>,
        store: Arc<Mutex<Store>>,
        task: tokio::task::JoinHandle<Result<()>>,
    }

    /// The schedule for a PR you only added by URL (pinned, never asked
    /// to review it), `draft` or not, its head checked with `found`, under
    /// `manual`.
    fn added_by_url(manual: ManualReviews, draft: bool, found: bool) -> Added {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        {
            let mut store = store.lock().unwrap();
            let snap = PrSnapshot {
                is_draft: draft,
                ..snapshot("alice", false)
            };
            store
                .record_whole_pinned(&snap, "me", "default", &[], "2026-09-01T00:00:00Z")
                .unwrap();
            let findings = [Finding::Path(".claude/settings.json".into())];
            let findings: &[Finding] = if found { &findings } else { &[] };
            store
                .record_check(&key(1), "b", "h1", Ok(findings))
                .unwrap();
        }
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(&store),
            runs_tx,
            due_tx,
            watch::channel(SkipRules::default()).1,
            watch::channel(manual).1,
            "me".into(),
        ));
        Added {
            tx,
            runs,
            store,
            task,
        }
    }

    /// A PR added by URL is one you review, as a requested one is: adding
    /// it queues a review the config's rules decide. With manual reviews
    /// off it isn't held, so it runs once its head's check passes; with
    /// them on, or a head reaching `.claude`, it's held; a skip still
    /// skips it.
    #[tokio::test(start_paused = true)]
    async fn adding_by_url_queues_a_review_as_the_config_decides() {
        let off = ManualReviews::default();
        let on = ManualReviews::runner(true);
        // (manual, draft, `.claude` findings, queued, held)
        let cases = [
            (&off, false, false, true, false),
            (&on, false, false, true, true),
            (&off, false, true, true, true),
            (&off, true, false, false, false),
        ];
        for &(manual, draft, found, queued, held) in &cases {
            let Added {
                tx,
                mut runs,
                store,
                task,
            } = added_by_url(manual.clone(), draft, found);
            tx.send(Update {
                added: true,
                ..update(1, "h1", vec![])
            })
            .unwrap();
            tokio::task::yield_now().await;
            let run = runs.try_recv().ok();
            let case = format!("manual {}, draft {draft}, found {found}", manual.runner);
            assert_eq!(run.is_some(), queued, "{case}");
            if let Some(run) = run {
                let store = store.lock().unwrap();
                let why = crate::serve::held_why(manual, &store, &run);
                assert_eq!(why.is_some(), held, "{case}: {why:?}");
            }
            assert!(runs.try_recv().is_err(), "{case}");
            drop(tx);
            task.await.unwrap().unwrap();
        }
    }

    /// A push to a PR you only added by URL queues its review as for any PR
    /// you review: unheld with manual reviews off, once the PR goes quiet.
    #[tokio::test(start_paused = true)]
    async fn a_push_to_a_pr_added_by_url_queues_as_the_config_decides() {
        let Added {
            tx,
            mut runs,
            store,
            task,
        } = added_by_url(ManualReviews::default(), false, false);
        tx.send(update(
            1,
            "h1",
            vec![Trigger::Push {
                from_sha: "h0".into(),
                to_sha: "h1".into(),
            }],
        ))
        .unwrap();
        tokio::time::sleep(QUIET * 2).await;
        let run = runs.try_recv().unwrap();
        assert_eq!(run.request.head_sha, "h1");
        assert_eq!(
            crate::serve::held_why(&ManualReviews::default(), &store.lock().unwrap(), &run),
            None
        );
        // The stale sweep leaves it: your pin asks for its review.
        assert_eq!(
            store
                .lock()
                .unwrap()
                .supersede_stale_reviews("me", None)
                .unwrap(),
            []
        );
        drop(tx);
        task.await.unwrap().unwrap();
    }

    /// A dropped review of a PR manual reviews list only stays dropped,
    /// with nothing logged per refresh: list-only queues nothing. So does
    /// one they may list once a team's members are fetched, which would
    /// only be dropped again then.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_review_of_a_list_only_pr_isnt_queued_again() {
        for auto in [&[][..], &["org/backend"][..]] {
            dropped_and_listed(list_only_manual(auto)).await;
        }
    }

    /// A dropped push review is queued again as the push it was, from the
    /// last succeeded head, not as a full review: the dropped run itself
    /// says nothing of what to resume.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_push_review_is_queued_again_as_a_push() {
        use sanic_core::run::{ReviewResult, ReviewTrigger, Verdict};
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        {
            let mut store = store.lock().unwrap();
            let first = PrSnapshot {
                head_sha: "h0".into(),
                ..snapshot("alice", true)
            };
            store.record_whole(&first, "me", "default", &[]).unwrap();
            let request = store.review_request(&key(1)).unwrap().unwrap();
            let run = store.queue_review(&request).unwrap().unwrap();
            assert!(store.claim_run(run.id).unwrap());
            let result = ReviewResult {
                summary: "Fine.".into(),
                summary_note: None,
                verdict: Verdict::Comment,
                comments: vec![],
                session_id: None,
                transcript_path: "t".into(),
                resumed_from: None,
            };
            store.finish_review(run.id, &result).unwrap();
            store
                .record_whole(&snapshot("alice", true), "me", "default", &[])
                .unwrap();
            let push = ReviewRequest {
                trigger: ReviewTrigger::Push {
                    from_sha: "h0".into(),
                },
                ..store.review_request(&key(1)).unwrap().unwrap()
            };
            store.queue_review(&push).unwrap().unwrap();
            store.supersede_queued_reviews(|_, _| true).unwrap();
            store.record_check(&key(1), "b", "h1", Ok(&[])).unwrap();
        }
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(&store),
            runs_tx,
            due_tx,
            watch::channel(SkipRules::default()).1,
            watch::channel(ManualReviews::runner(true)).1,
            "me".into(),
        ));
        tx.send(update(1, "h1", vec![])).unwrap();
        tokio::task::yield_now().await;
        let run = runs.try_recv().unwrap();
        assert_eq!(run.request.head_sha, "h1");
        assert_eq!(
            run.request.trigger,
            ReviewTrigger::Push {
                from_sha: "h0".into()
            }
        );
        drop(tx);
        task.await.unwrap().unwrap();
    }

    /// A PR added by URL whose author a team not fetched yet may let
    /// through is queued, held, as a request is: no later refresh asks
    /// for a review of a PR that never had one.
    #[tokio::test(start_paused = true)]
    async fn an_added_pr_is_queued_while_a_team_is_unknown() {
        let Added {
            tx,
            mut runs,
            store,
            task,
        } = added_by_url(list_only_manual(&["org/backend"]), false, false);
        tx.send(Update {
            added: true,
            ..update(1, "h1", vec![])
        })
        .unwrap();
        tokio::task::yield_now().await;
        let run = runs.try_recv().unwrap();
        let manual = list_only_manual(&["org/backend"]);
        assert!(crate::serve::held_why(&manual, &store.lock().unwrap(), &run).is_some());
        drop(tx);
        task.await.unwrap().unwrap();
    }

    async fn dropped_and_listed(manual: ManualReviews) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let store = store();
        {
            let mut store = store.lock().unwrap();
            let request = store.review_request(&key(1)).unwrap().unwrap();
            store.queue_review(&request).unwrap().unwrap();
            store.supersede_queued_reviews(|_, _| true).unwrap();
        }
        let task = tokio::spawn(schedule(
            rx,
            store,
            runs_tx,
            due_tx,
            skips,
            watch::channel(manual).1,
            "me".into(),
        ));
        tx.send(update(1, "h1", vec![])).unwrap();
        tokio::task::yield_now().await;
        assert!(runs.try_recv().is_err());
        drop(tx);
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_head_with_a_queued_review_isnt_debounced_again() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let store = store();
        // Held from before a restart.
        let held = store
            .lock()
            .unwrap()
            .queue_review(&ReviewRequest {
                key: key(1),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "h1".into(),
                base_sha: "b".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap();
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(&store),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));

        // The restart's standing request for the same head.
        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        tokio::task::yield_now().await;
        assert!(due.borrow().is_empty(), "the PR would show as waiting");

        // A new head is still debounced, and replaces the held one.
        tx.send(update(1, "h2", vec![push("h1", "h2")])).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(due.borrow().len(), 1);
        let run = runs.recv().await.unwrap();
        assert_eq!(run.request.head_sha, "h2");
        assert_eq!(
            store.lock().unwrap().run(held.id).unwrap().unwrap().status,
            "superseded"
        );
        drop(tx);
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn pushing_back_to_a_queued_head_drops_the_pending_one() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let store = store();
        store
            .lock()
            .unwrap()
            .queue_review(&ReviewRequest {
                key: key(1),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "h1".into(),
                base_sha: "b".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap();
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(&store),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));

        tx.send(update(1, "h2", vec![push("h1", "h2")])).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(due.borrow().len(), 1);
        // Force-pushed back before h2 was queued.
        tx.send(update(1, "h1", vec![push("h2", "h1")])).unwrap();
        tokio::task::yield_now().await;
        assert!(due.borrow().is_empty(), "h2 is no longer the head");
        tokio::time::sleep(QUIET * 2).await;
        assert!(runs.try_recv().is_err());
        drop(tx);
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_head_someone_reviewed_isnt_reviewed_again() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let store = store();
        let review = |id: &str, author: &str, commit: &str, by_bot: bool| sanic_core::pr::Review {
            id: id.into(),
            author: author.into(),
            state: sanic_core::pr::ReviewState::Approved,
            body: String::new(),
            submitted_at: "2026-01-01T00:00:00Z".into(),
            commit: Some(commit.into()),
            by_bot,
        };
        let mut snap = snapshot("alice", true);
        // A bot's review of the head, and a person's of an older commit,
        // don't count.
        snap.reviews = vec![
            review("r1", "renovate[bot]", "h1", true),
            review("r2", "bob", "h0", false),
        ];
        store
            .lock()
            .unwrap()
            .record_whole(&snap, "me", "default", &[])
            .unwrap();
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(&store),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));
        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        let run = runs.recv().await.unwrap();
        store.lock().unwrap().claim_run(run.id).unwrap();
        store.lock().unwrap().fail_run(run.id, "x").unwrap();

        // Now bob reviews the head: nothing more is queued for it.
        snap.reviews.push(review("r3", "bob", "h1", false));
        store
            .lock()
            .unwrap()
            .record_whole(&snap, "me", "default", &[])
            .unwrap();
        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        assert!(runs.try_recv().is_err());

        // A push makes it eligible again.
        snap.head_sha = "h2".into();
        store
            .lock()
            .unwrap()
            .record_whole(&snap, "me", "default", &[])
            .unwrap();
        tx.send(update(1, "h2", vec![push("h1", "h2")])).unwrap();
        assert_eq!(runs.recv().await.unwrap().request.head_sha, "h2");
        drop(tx);
        task.await.unwrap().unwrap();
    }

    /// Your review of the PR on `h1`, in `state`.
    fn my_review(id: &str, state: sanic_core::pr::ReviewState, at: &str) -> sanic_core::pr::Review {
        sanic_core::pr::Review {
            id: id.into(),
            author: "me".into(),
            state,
            body: String::new(),
            submitted_at: at.into(),
            commit: Some("h1".into()),
            by_bot: false,
        }
    }

    /// alice's PR with no request to you, recorded as it was at `h1` with
    /// `reviews`, then at `h2` with `later` as its reviews.
    fn pushed_after(
        reviews: Vec<sanic_core::pr::Review>,
        later: Vec<sanic_core::pr::Review>,
        requested: bool,
    ) -> Arc<Mutex<Store>> {
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let mut snap = snapshot("alice", false);
        snap.reviews = reviews;
        let mut guard = store.lock().unwrap();
        guard.record_whole(&snap, "me", "default", &[]).unwrap();
        snap.head_sha = "h2".into();
        snap.reviews = later;
        snap.review_requested = requested;
        guard.record_whole(&snap, "me", "default", &[]).unwrap();
        drop(guard);
        store
    }

    /// Sends `triggers` for h2 to a scheduler over `store`, lets the quiet
    /// period pass twice over, and returns the runs it queued.
    async fn queued_after(store: Arc<Mutex<Store>>, triggers: Vec<Trigger>) -> Vec<QueuedRun> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let task = tokio::spawn(schedule(
            rx,
            store,
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));
        tx.send(update(1, "h2", triggers)).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        std::iter::from_fn(|| runs.try_recv().ok()).collect()
    }

    fn approval(at: &str) -> sanic_core::pr::Review {
        my_review("r1", sanic_core::pr::ReviewState::Approved, at)
    }

    #[tokio::test(start_paused = true)]
    async fn a_push_after_your_approval_isnt_reviewed() {
        let reviews = vec![approval("2026-01-01T00:00:00Z")];
        let store = pushed_after(reviews.clone(), reviews, false);
        let runs = queued_after(Arc::clone(&store), vec![push("h1", "h2")]).await;
        assert!(runs.is_empty());
        assert_eq!(store.lock().unwrap().queued_review(&key(1)).unwrap(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_push_after_your_approval_was_dismissed_is_reviewed() {
        // GitHub's stale-approval dismissal turns the stored review into a
        // dismissed one on the poll that sees the new head.
        let dismissed = my_review(
            "r1",
            sanic_core::pr::ReviewState::Dismissed,
            "2026-01-01T00:00:00Z",
        );
        let store = pushed_after(
            vec![approval("2026-01-01T00:00:00Z")],
            vec![dismissed],
            false,
        );
        let runs = queued_after(store, vec![push("h1", "h2")]).await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].request.head_sha, "h2");
        assert_eq!(
            runs[0].request.trigger,
            ReviewTrigger::Push {
                from_sha: "h1".into()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_request_after_your_approval_brings_push_reviews_back() {
        let reviews = vec![
            approval("2026-01-01T00:00:00Z"),
            my_review(
                "r2",
                sanic_core::pr::ReviewState::ChangesRequested,
                "2026-01-02T00:00:00Z",
            ),
        ];
        let store = pushed_after(reviews.clone(), reviews, false);
        let runs = queued_after(store, vec![push("h1", "h2")]).await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].request.head_sha, "h2");
    }

    #[tokio::test(start_paused = true)]
    async fn a_comment_after_your_approval_keeps_pushes_unreviewed() {
        let reviews = vec![
            approval("2026-01-01T00:00:00Z"),
            my_review(
                "r2",
                sanic_core::pr::ReviewState::Commented,
                "2026-01-02T00:00:00Z",
            ),
        ];
        let store = pushed_after(reviews.clone(), reviews, false);
        assert!(queued_after(store, vec![push("h1", "h2")]).await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_re_request_after_your_approval_gets_a_full_review() {
        let reviews = vec![approval("2026-01-01T00:00:00Z")];
        for triggers in [
            vec![requested("h2")],
            vec![push("h1", "h2"), requested("h2")],
        ] {
            let store = pushed_after(reviews.clone(), reviews.clone(), true);
            let runs = queued_after(store, triggers).await;
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].request.head_sha, "h2");
            assert_eq!(runs[0].request.trigger, ReviewTrigger::Requested);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_restart_doesnt_replay_a_review_of_an_approved_pr() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sanic.db");
        let mut snap = snapshot("alice", false);
        snap.reviews = vec![approval("2026-01-01T00:00:00Z")];
        {
            let mut before = Store::open(&path).unwrap();
            before.record_whole(&snap, "me", "default", &[]).unwrap();
        }
        // The head moved while sanic-review was down: the first refresh
        // after the restart records it and raises the push.
        let mut after = Store::open(&path).unwrap();
        snap.head_sha = "h2".into();
        after.record_whole(&snap, "me", "default", &[]).unwrap();
        let refreshed = Refreshed {
            snapshot: snap,
            profile: "default".into(),
            triggers: vec![push("h1", "h2")],
        };
        assert_eq!(standing_request(&refreshed, "me"), None);
        let mut update = Update::new(&refreshed, QUIET);
        update.triggers.extend(standing_request(&refreshed, "me"));

        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let task = tokio::spawn(schedule(
            rx,
            Arc::new(Mutex::new(after)),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));
        tx.send(update).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        assert!(runs.try_recv().is_err());
    }

    fn author_listed(head: &str) -> Trigger {
        Trigger::AuthorListed {
            head_sha: head.into(),
        }
    }

    /// alice's PR, unrequested, as a listed author's.
    fn listed_snapshot() -> PrSnapshot {
        let mut snap = snapshot("alice", false);
        snap.listed_author = true;
        snap
    }

    #[tokio::test(start_paused = true)]
    async fn listed_author_review_is_full() {
        let mut d = Debouncer::default();
        let t0 = Instant::now();
        d.offer(&update(1, "h1", vec![author_listed("h1")]), t0);
        d.offer(&update(1, "h2", vec![push("h1", "h2")]), t0);
        let due = d.take_due(t0 + QUIET);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].trigger, ReviewTrigger::Requested);

        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        store
            .lock()
            .unwrap()
            .record_whole(&listed_snapshot(), "me", "default", &[])
            .unwrap();
        let runs = queued_with(
            &store,
            SkipRules::default(),
            "h1",
            vec![author_listed("h1")],
        )
        .await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].request.trigger, ReviewTrigger::Requested);
        assert_eq!(runs[0].request.head_sha, "h1");
    }

    /// Sends `triggers` for `head` to a scheduler over `store` with `skips`,
    /// lets the quiet period pass twice over, and returns the runs it queued.
    async fn queued_with(
        store: &Arc<Mutex<Store>>,
        skips: SkipRules,
        head: &str,
        triggers: Vec<Trigger>,
    ) -> Vec<QueuedRun> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(skips);
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(store),
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));
        tx.send(update(1, head, triggers)).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        std::iter::from_fn(|| runs.try_recv().ok()).collect()
    }

    #[test]
    fn listed_author_standing_after_restart() {
        let refreshed = |snapshot: PrSnapshot, triggers| Refreshed {
            snapshot,
            profile: "default".into(),
            triggers,
        };
        assert_eq!(
            standing_request(&refreshed(listed_snapshot(), vec![]), "me"),
            Some(author_listed("h1"))
        );
        // Already raised this time, or nothing to review.
        assert_eq!(
            standing_request(
                &refreshed(listed_snapshot(), vec![author_listed("h1")]),
                "me"
            ),
            None
        );
        let mut draft = listed_snapshot();
        draft.is_draft = true;
        assert_eq!(standing_request(&refreshed(draft, vec![]), "me"), None);
        let mut mine = listed_snapshot();
        mine.author = "Me".into();
        assert_eq!(standing_request(&refreshed(mine, vec![]), "me"), None);
        let mut reviewed = listed_snapshot();
        reviewed.reviews = vec![my_review(
            "r1",
            sanic_core::pr::ReviewState::Commented,
            "2026-01-01T00:00:00Z",
        )];
        assert_eq!(standing_request(&refreshed(reviewed, vec![]), "me"), None);
        // A request wins.
        let mut asked = listed_snapshot();
        asked.review_requested = true;
        assert_eq!(
            standing_request(&refreshed(asked, vec![]), "me"),
            Some(requested("h1"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn listed_author_standing_is_queued_once_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sanic.db");
        let snap = listed_snapshot();
        let mut store = Store::open(&path).unwrap();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        // The first refresh after the restart raises nothing: it's seen.
        let refreshed = Refreshed {
            snapshot: snap,
            profile: "default".into(),
            triggers: vec![],
        };
        let mut update = Update::new(&refreshed, QUIET);
        update.triggers.extend(standing_request(&refreshed, "me"));
        assert_eq!(update.triggers, [author_listed("h1")]);
        let store = Arc::new(Mutex::new(store));
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        let task = tokio::spawn(schedule(
            rx,
            store,
            runs_tx,
            due_tx,
            skips,
            watch::channel(ManualReviews::default()).1,
            "me".into(),
        ));
        tx.send(update.clone()).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        // A second restart's replay while it's queued adds nothing.
        tx.send(update).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        assert_eq!(runs.try_recv().unwrap().request.head_sha, "h1");
        assert!(runs.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn listed_author_skips_apply() {
        let skips = |extra: &str| crate::poll::tests::config_with(extra).skip_rules();
        let queue = |snap: PrSnapshot, skips: SkipRules| async move {
            let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
            store
                .lock()
                .unwrap()
                .record_whole(&snap, "me", "default", &[])
                .unwrap();
            queued_with(&store, skips, "h1", vec![author_listed("h1")]).await
        };
        assert_eq!(
            queue(listed_snapshot(), SkipRules::default()).await.len(),
            1
        );

        let mut wip = listed_snapshot();
        wip.title = "WIP: later".into();
        let titles = skips("[review_requests]\nskip_titles = [\"WIP*\"]\n");
        assert!(queue(wip, titles).await.is_empty());

        let authors = skips("[review_requests]\nauthors = [\"*\", \"!alice\"]\n");
        assert!(queue(listed_snapshot(), authors).await.is_empty());

        let mut draft = listed_snapshot();
        draft.is_draft = true;
        let drafts = skips("[review_requests]\nskip_drafts = true\n");
        assert!(queue(draft, drafts).await.is_empty());

        // Your approval stands over a push nobody asked you to review.
        let reviews = vec![approval("2026-01-01T00:00:00Z")];
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        {
            let mut guard = store.lock().unwrap();
            let mut snap = listed_snapshot();
            snap.reviews = reviews.clone();
            guard.record_whole(&snap, "me", "default", &[]).unwrap();
            snap.head_sha = "h2".into();
            guard.record_whole(&snap, "me", "default", &[]).unwrap();
        }
        let pushed = queued_with(&store, SkipRules::default(), "h2", vec![push("h1", "h2")]).await;
        assert!(pushed.is_empty());
    }

    /// Manual reviews on, with other authors only listed, and
    /// `auto_review_authors` as `auto`.
    fn list_only_manual(auto: &[&str]) -> ManualReviews {
        ManualReviews {
            auto: sanic_core::authors::AuthorList::new(auto.iter().map(|&a| a.into()).collect())
                .unwrap(),
            other_authors: sanic_core::manual::OtherAuthors::List,
            ..ManualReviews::runner(true)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn open_label_member_is_never_list_only() {
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let label = {
            let mut store = store.lock().unwrap();
            // Nobody asked you to review it: pasting it is the consent.
            let (label, _) = store
                .create_or_reuse_label(
                    &LabelName::parse("group").unwrap(),
                    None,
                    sanic_store::LabelKind::Review,
                )
                .unwrap();
            store
                .record_whole_labelled(
                    &snapshot("alice", false),
                    None,
                    "me",
                    "default",
                    &[],
                    Some(label),
                )
                .unwrap();
            label
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, _due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        // alice isn't listed, so manual reviews would only list her PRs.
        let manual = list_only_manual(&["bob"]);
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(&store),
            runs_tx,
            due_tx,
            skips,
            watch::channel(manual.clone()).1,
            "me".into(),
        ));

        tx.send(update(1, "h1", vec![requested("h1")])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        // Queued, for the worker to hold under manual reviews.
        let queued = runs.try_recv().unwrap();
        assert_eq!(queued.request.head_sha, "h1");
        assert!(
            store
                .lock()
                .unwrap()
                .queued_review(&key(1))
                .unwrap()
                .is_some()
        );

        // Closing the group takes the consent back: only listed again.
        store.lock().unwrap().close_label(label).unwrap();
        tx.send(update(1, "h2", vec![push("h1", "h2")])).unwrap();
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        assert!(runs.try_recv().is_err());
        let store = store.lock().unwrap();
        let request = ReviewRequest {
            key: key(1),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: "h2".into(),
            base_sha: "b".into(),
            trigger: ReviewTrigger::Requested,
        };
        assert!(list_only(&manual, &store, &request));
        assert_eq!(
            store
                .queued_review(&key(1))
                .unwrap()
                .unwrap()
                .request
                .head_sha,
            "h1"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn non_team_author_list_only_is_listed_without_a_run() {
        let store = store();
        let (tx, rx) = mpsc::unbounded_channel();
        let (runs_tx, mut runs) = mpsc::unbounded_channel();
        let (due_tx, due) = watch::channel(DueTimes::new());
        let (_skips_tx, skips) = watch::channel(SkipRules::default());
        // alice isn't listed, and nobody is on the team.
        let manual = list_only_manual(&["bob"]);
        let task = tokio::spawn(schedule(
            rx,
            Arc::clone(&store),
            runs_tx,
            due_tx,
            skips,
            watch::channel(manual.clone()).1,
            "me".into(),
        ));

        // A request, and a push: nothing is queued, and nothing waits out
        // the quiet period either.
        for trigger in [requested("h1"), push("h1", "h2")] {
            tx.send(update(1, "h2", vec![trigger])).unwrap();
            tokio::task::yield_now().await;
            assert!(due.borrow().is_empty());
        }
        tokio::time::sleep(QUIET * 2).await;
        drop(tx);
        task.await.unwrap().unwrap();
        assert!(runs.try_recv().is_err());
        let store = store.lock().unwrap();
        assert_eq!(store.queued_review(&key(1)).unwrap(), None);
        assert!(store.review_runs(&key(1)).unwrap().is_empty());

        // It's listed, and Review now starts it.
        let owed = store.owed_review(&key(1), "me").unwrap().unwrap();
        assert!(owed.listed(&manual));
        assert_eq!(
            owed.review_now(None, &manual, false),
            sanic_core::start::ReviewNow::Start(sanic_core::start::Why::NotQueued)
        );
    }

    struct NoCheckouts;

    impl sanic_core::config::CheckoutResolver for NoCheckouts {
        fn resolve(
            &self,
            path: &std::path::Path,
            _: Option<&str>,
        ) -> color_eyre::eyre::Result<(sanic_core::config::Vcs, RepoName)> {
            color_eyre::eyre::bail!("unexpected checkout {}", path.display())
        }
    }
}
