//! The one main status a PR's chip shows, and what modifies it: the shared
//! state behind the dashboard's rows, the PR page's header, a group's bar
//! and Copy for Slack.
//!
//! Your PRs and other people's have their own sets, since they answer
//! different questions: on yours, what to fix or whom to ask; on others',
//! whether you've verified it or need to. In both the first that holds wins,
//! in the order [`MineFacts::status`] and [`OwedFacts::status`] have them.

use crate::{
    hold::ClaudeHold,
    pr::ClosedAs,
    reviewers::{ClearedBy, Stance, YourReview},
    skip::Skip,
    start::Holding,
    state::{Approval, Block, Checks, Merge, PrState},
};

/// A PR's main status: exactly one per PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// It isn't open, for this reason.
    Ended(ClosedAs),
    /// It isn't polled, nothing says whether or how it ended, and nothing
    /// known without GitHub says more.
    NotPolled,
    Archived,
    /// Drafts of yours to decide on.
    Drafts(u32),
    /// Threads that wait on your answer, unless it's your PR and an approval
    /// of it stands: see [`Modifier::Answer`].
    Answer(u32),
    /// Accepted drafts to post.
    ToPost(u32),

    // Your PRs.
    /// Changes requested, and you haven't pushed since.
    ChangesRequested,
    /// Feedback you haven't pushed since, with no decision standing.
    Commented,
    /// Approved, with checks that fail.
    CiFailing,
    /// Approved, with checks under way.
    CiPending,
    /// Approved, and behind a base it has to be up to date with.
    Behind,
    /// Approved, GitHub would merge it now, and nobody waits on your answer.
    Mergeable,
    Approved {
        /// Threads wait on your answer, whether or not GitHub would merge it.
        questions: bool,
    },
    /// A draft with no feedback: nobody is to be asked yet.
    Draft,
    /// Nobody has said anything of it yet.
    NeedsReview,

    /// Pushed since the feedback on your PR, or since your review of someone
    /// else's.
    NeedsRereview {
        /// A review cleared the request to you, and nobody has approved the
        /// PR since, so it needs you.
        cleared: bool,
    },

    // Other people's PRs.
    /// A queued review is held, since the PR reaches `.claude`.
    TouchesClaude,
    /// A queued review is held, since checking for that failed.
    ClaudeUnchecked,
    /// The latest run failed or crashed.
    Failed,
    /// Every draft was rejected, so the review is yours to write.
    SubmitReview,
    /// You're asked to review it and haven't approved it, and someone else's
    /// approval stands.
    ApprovedByOthers,
    /// A queued review waits for you to start it.
    Held,
    /// A review waits out the quiet period.
    Debouncing,
    /// A queued review waits for its head's `.claude` check.
    CheckingClaude,
    Queued,
    Running,
    /// Your approval stands, pushed since or not.
    YouApproved,
    /// Approval is asked for and nobody has given it: by a request a review
    /// `cleared`, yours of the head or a teammate's where you've left none,
    /// or else by one that's pending again after you commented on the head.
    NotApproved {
        cleared: bool,
    },
    /// Your change request stands, and nothing was pushed since.
    WaitingOnAuthor,
    /// You commented on the head, and weren't asked to approve it.
    YouCommented,
    /// Someone else reviewed the head, so it isn't reviewed automatically.
    ReviewedByOthers,
    /// A rule or its being a draft keeps it from being reviewed
    /// automatically.
    Skipped,
    /// None of the above: you haven't reviewed it, and nothing is on its way.
    NotReviewed,
}

/// What holds of an open PR beside its main status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modifier {
    /// Threads that wait on your answer, on a PR of yours whose approval
    /// stands: there they don't pick the status.
    Answer(u32),
    Conflicts,
    Draft,
    /// Approved, and something other than its checks or conflicts keeps
    /// GitHub from merging it, such as another review. Before an approval,
    /// GitHub says so of any PR that needs one.
    Blocked,
}

/// A PR's main status and its modifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    pub status: Status,
    pub modifiers: Vec<Modifier>,
}

impl Standing {
    fn new(
        status: Status,
        not_polled: bool,
        is_draft: bool,
        state: PrState,
        merge: Option<Merge>,
    ) -> Self {
        let block = merge.and_then(|merge| merge.block);
        let approved = is_approved(state);
        let holds = [
            (
                Modifier::Answer(state.unanswered),
                state.mine && approved && state.unanswered > 0,
            ),
            (Modifier::Conflicts, block == Some(Block::Conflicts)),
            (Modifier::Draft, is_draft && status != Status::Draft),
            (Modifier::Blocked, block == Some(Block::Blocked) && approved),
        ];
        let current = !not_polled && !matches!(status, Status::Ended(_));
        Self {
            status,
            modifiers: holds
                .into_iter()
                .filter_map(|(modifier, holds)| (current && holds).then_some(modifier))
                .collect(),
        }
    }
}

/// Whether an approval stands, mergeable or not.
fn is_approved(state: PrState) -> bool {
    matches!(state.approval, Approval::Mergeable | Approval::Approved(_))
}

/// What one of your PRs' status is worked out from.
#[derive(Debug, Clone, Copy)]
pub struct MineFacts {
    /// How it ended, if it isn't open.
    pub closed: Option<ClosedAs>,
    /// Nothing polls it, so what GitHub said of it may no longer hold, and
    /// only what's known without GitHub counts.
    pub not_polled: bool,
    pub archived: bool,
    pub is_draft: bool,
    pub state: PrState,
    /// `None` where it wasn't read, which leaves out what only it says.
    pub merge: Option<Merge>,
    pub pending_drafts: u32,
    /// Accepted drafts not yet posted.
    pub to_post: u32,
}

impl MineFacts {
    /// These without what's yours alone, for what others read: your drafts,
    /// and that you archived it.
    #[must_use]
    pub fn public(self) -> Self {
        Self {
            archived: false,
            pending_drafts: 0,
            to_post: 0,
            ..self
        }
    }

    #[must_use]
    pub fn standing(&self) -> Standing {
        self.standing_as(self.status())
    }

    /// Where its reviewers stand, for a count or a report: [`Self::standing`],
    /// but comments to answer don't hide a decision, or that it needs
    /// re-review, and aren't said beside one. With neither they make it
    /// commented.
    #[must_use]
    pub fn reported(&self) -> Standing {
        if self.not_polled {
            return self.standing();
        }
        let mut quiet = *self;
        quiet.state.unanswered = 0;
        let undecided = self.state.approval == Approval::None && !self.state.needs_rereview();
        let status = match quiet.status() {
            ended @ (Status::Ended(_) | Status::Archived) => ended,
            _ if self.state.unanswered > 0 && undecided => Status::Commented,
            status => status,
        };
        // Without the questions, which wait on you alone.
        quiet.standing_as(status)
    }

    fn standing_as(&self, status: Status) -> Standing {
        Standing::new(
            status,
            self.not_polled,
            self.is_draft,
            self.state,
            self.merge,
        )
    }

    /// The first of these that holds.
    #[must_use]
    pub fn status(&self) -> Status {
        let state = self.state;
        if let Some(how) = self.closed {
            Status::Ended(how)
        } else if self.archived {
            Status::Archived
        } else if self.not_polled {
            match (self.pending_drafts, self.to_post) {
                (0, 0) => Status::NotPolled,
                (0, to_post) => Status::ToPost(to_post),
                (drafts, _) => Status::Drafts(drafts),
            }
        } else if state.unanswered > 0 && !is_approved(state) {
            Status::Answer(state.unanswered)
        } else if state.approval == Approval::ChangesRequested && !state.needs_rereview() {
            Status::ChangesRequested
        } else if self.pending_drafts > 0 {
            Status::Drafts(self.pending_drafts)
        } else if self.to_post > 0 {
            Status::ToPost(self.to_post)
        } else if state.commented() {
            Status::Commented
        } else if state.needs_rereview() {
            Status::NeedsRereview { cleared: false }
        } else if is_approved(state) {
            self.approved()
        } else if self.is_draft {
            Status::Draft
        } else {
            Status::NeedsReview
        }
    }

    /// What an approved PR waits for, if anything. Checks and the base keep it
    /// from merging, so they're said before that someone waits on an answer.
    fn approved(&self) -> Status {
        let checks = match self.state.approval {
            Approval::Approved(checks) => checks,
            _ => Checks::Other,
        };
        let block = self.merge.and_then(|merge| merge.block);
        // Conflicts are GitHub's word before the checks, which still say
        // their own.
        if checks == Checks::Failing || block == Some(Block::CiFailing) {
            Status::CiFailing
        } else if checks == Checks::Pending || block == Some(Block::CiPending) {
            Status::CiPending
        } else if block == Some(Block::Behind) {
            Status::Behind
        } else if self.state.unanswered > 0 {
            Status::Approved { questions: true }
        } else if self.state.approval == Approval::Mergeable && !self.is_draft {
            Status::Mergeable
        } else {
            Status::Approved { questions: false }
        }
    }
}

/// What someone else's PR's status is worked out from.
#[derive(Debug, Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about the PR"
)]
pub struct OwedFacts<'a> {
    /// How it ended, if it isn't open.
    pub closed: Option<ClosedAs>,
    /// As [`MineFacts::not_polled`].
    pub not_polled: bool,
    pub archived: bool,
    pub is_draft: bool,
    pub state: PrState,
    /// `None` where it wasn't read, which leaves out what only it says.
    pub merge: Option<Merge>,
    /// Its latest run's status.
    pub latest_run: Option<&'a str>,
    /// What holds that run, if it's queued.
    pub holding: Holding,
    pub claude_hold: Option<&'a ClaudeHold>,
    /// Why it isn't reviewed automatically, if it isn't.
    pub skip: Option<&'a Skip>,
    /// A review of it is waiting out the quiet period.
    pub waiting: bool,
    pub pending_drafts: u32,
    /// Accepted drafts not yet posted.
    pub to_post: u32,
    /// Every draft was rejected, and nothing of yours is on the commit.
    pub submit_review: bool,
    /// A request to you is pending now.
    pub review_requested: bool,
    /// Whose review cleared the request, if nobody has approved it. After a
    /// teammate's, `yours` is `None` unless you've reviewed it since.
    pub request_cleared: Option<ClearedBy>,
    pub approved_by_me: bool,
    /// The approval of someone other than you stands, not a bot's.
    pub approved_by_others: bool,
    pub yours: Option<YourReview>,
}

impl OwedFacts<'_> {
    #[must_use]
    pub fn standing(&self) -> Standing {
        Standing::new(
            self.status(),
            self.not_polled,
            self.is_draft,
            self.state,
            self.merge,
        )
    }

    /// The first of these that holds.
    #[must_use]
    pub fn status(&self) -> Status {
        if let Some(how) = self.closed {
            return Status::Ended(how);
        }
        // A skip says nothing will come of the latest run, and a review in
        // its quiet period is newer than it.
        let run_counts = !self.archived && self.skip.is_none() && !self.waiting;
        let held = run_counts && self.holding == Holding::Held;
        if let Some(hold) = self.claude_hold.filter(|_| held) {
            if !hold.findings.is_empty() {
                return Status::TouchesClaude;
            }
            if hold.warns() {
                return Status::ClaudeUnchecked;
            }
        }
        if run_counts && matches!(self.latest_run, Some("failed" | "crashed")) {
            Status::Failed
        } else if self.pending_drafts > 0 {
            Status::Drafts(self.pending_drafts)
        } else if self.state.unanswered > 0 && !self.not_polled {
            Status::Answer(self.state.unanswered)
        } else if self.to_post > 0 {
            Status::ToPost(self.to_post)
        } else if self.submit_review {
            Status::SubmitReview
        } else if self.archived {
            // What you archived is silent, but for what you left undone.
            Status::Archived
        } else if self.not_polled {
            // The rest is GitHub's to say, but for a review on its way.
            let held = held.then_some(Status::Held);
            held.or_else(|| self.coming()).unwrap_or(Status::NotPolled)
        } else if self.review_requested && !self.approved_by_me && self.approved_by_others {
            Status::ApprovedByOthers
        } else if held {
            Status::Held
        } else if self.request_cleared == Some(ClearedBy::Teammate) && self.yours.is_none() {
            // You've never looked at it, which a review on its way doesn't
            // change, and a push doesn't either.
            Status::NotApproved { cleared: true }
        } else {
            self.coming().unwrap_or_else(|| self.settled())
        }
    }

    /// Where a review on its way is.
    fn coming(&self) -> Option<Status> {
        // Once it's due, a skip would turn it away.
        if self.waiting && self.skip.is_none() {
            return Some(Status::Debouncing);
        }
        match (self.latest_run, self.holding) {
            (Some("running"), _) => Some(Status::Running),
            (Some("queued"), Holding::Check) => Some(Status::CheckingClaude),
            (Some("queued"), Holding::Nothing) => Some(Status::Queued),
            _ => None,
        }
    }

    /// Where it stands with no review on its way: what you did, as the
    /// submitted reviews have it, else why nothing has been.
    fn settled(&self) -> Status {
        if self.approved_by_me {
            return Status::YouApproved;
        }
        if self.yours.is_some_and(|yours| yours.pushes_since > 0) {
            return Status::NeedsRereview {
                cleared: self.request_cleared.is_some(),
            };
        }
        // Also when all you did was reply in a thread, which clears a
        // request and isn't a review.
        if self.request_cleared.is_some() {
            return Status::NotApproved { cleared: true };
        }
        if let Some(yours) = self.yours {
            match yours.stance {
                Some(Stance::ChangesRequested) => return Status::WaitingOnAuthor,
                Some(Stance::Commented) if self.review_requested => {
                    return Status::NotApproved { cleared: false };
                }
                Some(Stance::Commented) => return Status::YouCommented,
                // An approval that stands was said above; one dismissed on
                // the head was taken back, as if you hadn't reviewed it.
                Some(Stance::Approved) | None => {}
            }
        }
        match self.skip {
            Some(Skip::Reviewed { by, .. }) if !by.others.is_empty() => Status::ReviewedByOthers,
            Some(Skip::Title { .. } | Skip::Author { .. } | Skip::Draft) => Status::Skipped,
            // `Reviewed` by you alone, with no review of yours above, is a
            // reply in a thread.
            Some(Skip::Reviewed { .. } | Skip::Archived | Skip::Approved) | None => {
                Status::NotReviewed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hold::{ClaudeFinding, Finding, HeadCheck},
        pr::PrKey,
        skip::ReviewedBy,
        state::{Feedback, StateFacts},
    };

    /// A status, and what makes it hold.
    type Step<F> = (Status, fn(&mut F));

    const MERGE: Merge = Merge {
        ci: Checks::Other,
        optional_failing: false,
        block: None,
    };

    /// One of your PRs with nothing to say of it.
    fn mine() -> MineFacts {
        MineFacts {
            closed: None,
            not_polled: false,
            archived: false,
            is_draft: false,
            state: PrState {
                mine: true,
                ..PrState::default()
            },
            merge: Some(MERGE),
            pending_drafts: 0,
            to_post: 0,
        }
    }

    /// Someone else's.
    fn owed<'a>() -> OwedFacts<'a> {
        OwedFacts {
            closed: None,
            not_polled: false,
            archived: false,
            is_draft: false,
            state: PrState::default(),
            merge: Some(MERGE),
            latest_run: None,
            holding: Holding::Nothing,
            claude_hold: None,
            skip: None,
            waiting: false,
            pending_drafts: 0,
            to_post: 0,
            submit_review: false,
            review_requested: false,
            request_cleared: None,
            approved_by_me: false,
            approved_by_others: false,
            yours: None,
        }
    }

    /// Checks that each of `steps` puts its status over all those after it:
    /// they're made to hold one more at a time, from the last up.
    fn each_wins_over_the_next<F: Clone>(quiet: F, steps: &[Step<F>], status: fn(&F) -> Status) {
        let mut all = quiet.clone();
        for (expected, hold) in steps.iter().rev() {
            let mut alone = quiet.clone();
            hold(&mut alone);
            assert_eq!(status(&alone), *expected, "alone");
            hold(&mut all);
            assert_eq!(status(&all), *expected, "over those after it");
        }
    }

    #[test]
    fn your_prs_status_is_the_first_that_holds() {
        let steps: [Step<MineFacts>; 9] = [
            (Status::Ended(ClosedAs::Merged), |f| {
                f.closed = Some(ClosedAs::Merged);
            }),
            (Status::Archived, |f| f.archived = true),
            (Status::Answer(2), |f| f.state.unanswered = 2),
            (Status::ChangesRequested, |f| {
                f.state.approval = Approval::ChangesRequested;
                f.state.feedback = Feedback::None;
            }),
            (Status::Drafts(3), |f| f.pending_drafts = 3),
            (Status::ToPost(1), |f| f.to_post = 1),
            (Status::Commented, |f| {
                f.state.approval = Approval::None;
                f.state.feedback = Feedback::Commented;
            }),
            (Status::NeedsRereview { cleared: false }, |f| {
                f.state.approval = Approval::ChangesRequested;
                f.state.feedback = Feedback::Rereview;
            }),
            (Status::Draft, |f| f.is_draft = true),
        ];
        each_wins_over_the_next(mine(), &steps, MineFacts::status);
        assert_eq!(mine().status(), Status::NeedsReview);
    }

    #[test]
    #[allow(clippy::too_many_lines, reason = "a table of every case")]
    fn an_approved_prs_status_is_what_it_waits_for() {
        let state = |merge_state, checks, is_draft| {
            let state = PrState::new(&StateFacts {
                review_decision: Some("APPROVED"),
                merge_state,
                checks,
                required_checks: None,
                mine: true,
                is_draft,
                author: "me",
                me: "me",
                ignore: &[],
                last_push: None,
                reviews: &[],
                threads: &[],
            });
            MineFacts {
                is_draft,
                state,
                merge: Some(Merge::new(merge_state, checks, None)),
                ..mine()
            }
            .standing()
        };
        let (pass, fail, pend) = (Some("SUCCESS"), Some("FAILURE"), Some("PENDING"));
        for (merge_state, checks, is_draft, status, modifiers) in [
            (Some("CLEAN"), pass, false, Status::Mergeable, &[][..]),
            (Some("HAS_HOOKS"), pass, false, Status::Mergeable, &[]),
            (Some("CLEAN"), None, false, Status::Mergeable, &[]),
            // GitHub wouldn't merge a draft, whatever else it says.
            (
                Some("CLEAN"),
                pass,
                true,
                Status::Approved { questions: false },
                &[Modifier::Draft],
            ),
            // GitHub hasn't said, whatever the checks do.
            (
                Some("UNKNOWN"),
                pass,
                false,
                Status::Approved { questions: false },
                &[],
            ),
            // Nothing stored of it: passing checks are all there is to go by.
            (None, pass, false, Status::Mergeable, &[]),
            (
                None,
                None,
                false,
                Status::Approved { questions: false },
                &[],
            ),
            (Some("BLOCKED"), fail, false, Status::CiFailing, &[]),
            (Some("UNSTABLE"), None, false, Status::CiFailing, &[]),
            (Some("CLEAN"), fail, false, Status::CiFailing, &[]),
            (Some("BLOCKED"), pend, false, Status::CiPending, &[]),
            (Some("CLEAN"), pend, false, Status::CiPending, &[]),
            (Some("BEHIND"), pass, false, Status::Behind, &[]),
            (
                Some("BLOCKED"),
                pass,
                false,
                Status::Approved { questions: false },
                &[Modifier::Blocked],
            ),
            (
                Some("BLOCKED"),
                pass,
                true,
                Status::Approved { questions: false },
                &[Modifier::Draft, Modifier::Blocked],
            ),
            // Conflicts don't hide what the checks say.
            (
                Some("DIRTY"),
                pass,
                false,
                Status::Approved { questions: false },
                &[Modifier::Conflicts],
            ),
            (
                Some("DIRTY"),
                fail,
                true,
                Status::CiFailing,
                &[Modifier::Conflicts, Modifier::Draft],
            ),
            (
                Some("DIRTY"),
                pend,
                false,
                Status::CiPending,
                &[Modifier::Conflicts],
            ),
        ] {
            assert_eq!(
                state(merge_state, checks, is_draft),
                Standing {
                    status,
                    modifiers: modifiers.to_vec()
                },
                "{merge_state:?}, {checks:?}, draft {is_draft}"
            );
        }
    }

    /// Only `block` holds the PR up.
    fn blocked_by(block: Block) -> Merge {
        Merge {
            block: Some(block),
            ..MERGE
        }
    }

    #[test]
    fn modifiers_go_with_any_open_status_on_either_side() {
        let statuses: [fn(&mut MineFacts); 5] = [
            |_| {},
            |f| f.state.unanswered = 1,
            |f| f.pending_drafts = 1,
            |f| f.state.approval = Approval::ChangesRequested,
            |f| f.archived = true,
        ];
        for set in statuses {
            let mut facts = mine();
            set(&mut facts);
            facts.merge = Some(blocked_by(Block::Conflicts));
            assert_eq!(facts.standing().modifiers, [Modifier::Conflicts]);
            facts.is_draft = true;
            let standing = facts.standing();
            // As the chip, `Draft` isn't said again.
            let expected: &[Modifier] = if standing.status == Status::Draft {
                &[Modifier::Conflicts]
            } else {
                &[Modifier::Conflicts, Modifier::Draft]
            };
            assert_eq!(standing.modifiers, expected, "{:?}", standing.status);
            // An unapproved PR is blocked for want of the approval.
            facts.merge = Some(blocked_by(Block::Blocked));
            assert!(!facts.standing().modifiers.contains(&Modifier::Blocked));
            facts.closed = Some(ClosedAs::Closed);
            assert_eq!(facts.standing().modifiers, []);
        }

        let mut facts = owed();
        facts.is_draft = true;
        facts.merge = Some(blocked_by(Block::Conflicts));
        assert_eq!(
            facts.standing(),
            Standing {
                status: Status::NotReviewed,
                modifiers: vec![Modifier::Conflicts, Modifier::Draft]
            }
        );
        facts.state.approval = Approval::Approved(Checks::Other);
        facts.merge = Some(blocked_by(Block::Blocked));
        facts.approved_by_me = true;
        assert_eq!(
            facts.standing(),
            Standing {
                status: Status::YouApproved,
                modifiers: vec![Modifier::Draft, Modifier::Blocked]
            }
        );
        facts.closed = Some(ClosedAs::Merged);
        assert_eq!(facts.standing().modifiers, []);
    }

    /// What GitHub said of a PR nothing polls may no longer hold; what's
    /// known without it does.
    #[test]
    fn an_unpolled_pr_says_only_whats_known_without_github() {
        let alone = |status| Standing {
            status,
            modifiers: vec![],
        };
        for approval in [
            Approval::None,
            Approval::ChangesRequested,
            Approval::Mergeable,
        ] {
            let mut facts = MineFacts {
                not_polled: true,
                is_draft: true,
                merge: Some(blocked_by(Block::Conflicts)),
                ..mine()
            };
            facts.state.approval = approval;
            facts.state.unanswered = 1;
            for (set, status) in [
                ((|_| {}) as fn(&mut MineFacts), Status::NotPolled),
                (|f| f.to_post = 2, Status::ToPost(2)),
                (|f| f.pending_drafts = 1, Status::Drafts(1)),
                (|f| f.archived = true, Status::Archived),
                (
                    |f| f.closed = Some(ClosedAs::Merged),
                    Status::Ended(ClosedAs::Merged),
                ),
            ] {
                set(&mut facts);
                assert_eq!(facts.standing(), alone(status));
                assert_eq!(facts.reported(), alone(status));
            }
            facts.closed = None;
            assert_eq!(facts.public().reported(), alone(Status::NotPolled));
        }

        let steps: [Step<OwedFacts>; 10] = [
            (Status::Failed, |f| f.latest_run = Some("failed")),
            (Status::Drafts(1), |f| f.pending_drafts = 1),
            (Status::ToPost(1), |f| f.to_post = 1),
            (Status::SubmitReview, |f| f.submit_review = true),
            (Status::Held, |f| {
                f.latest_run = Some("queued");
                f.holding = Holding::Held;
            }),
            (Status::Debouncing, |f| f.waiting = true),
            (Status::Running, |f| f.latest_run = Some("running")),
            (Status::CheckingClaude, |f| {
                f.latest_run = Some("queued");
                f.holding = Holding::Check;
            }),
            (Status::Queued, |f| f.latest_run = Some("queued")),
            (Status::NotPolled, |f| f.approved_by_me = true),
        ];
        for (status, set) in steps {
            let mut facts = OwedFacts {
                not_polled: true,
                merge: Some(blocked_by(Block::Conflicts)),
                review_requested: true,
                approved_by_others: true,
                request_cleared: Some(ClearedBy::Teammate),
                ..owed()
            };
            facts.state.unanswered = 1;
            set(&mut facts);
            assert_eq!(facts.standing(), alone(status));
        }
    }

    #[test]
    fn others_are_told_neither_your_drafts_nor_that_you_archived_it() {
        let facts = MineFacts {
            archived: true,
            pending_drafts: 2,
            to_post: 1,
            ..mine()
        };
        assert_eq!(facts.public().status(), Status::NeedsReview);
        let answers = MineFacts {
            state: PrState {
                unanswered: 1,
                ..facts.state
            },
            ..facts
        };
        assert_eq!(answers.public().status(), Status::Answer(1));
    }

    /// An approval that stands is said before the questions left on it, which
    /// go beside whatever the PR waits for.
    #[test]
    fn questions_go_beside_the_status_of_your_approved_pr() {
        type Set = fn(&mut MineFacts);
        let checks: fn(Checks) -> Approval = Approval::Approved;
        let asked = Status::Approved { questions: true };
        let cases: [(Approval, Set, Status, &[Modifier]); 12] = [
            (Approval::Mergeable, |_| {}, asked, &[]),
            (checks(Checks::Other), |_| {}, asked, &[]),
            (
                checks(Checks::Other),
                |f| f.merge = Some(blocked_by(Block::Blocked)),
                asked,
                &[Modifier::Blocked],
            ),
            (
                checks(Checks::Other),
                |f| f.merge = Some(blocked_by(Block::Conflicts)),
                asked,
                &[Modifier::Conflicts],
            ),
            (
                checks(Checks::Other),
                |f| f.is_draft = true,
                asked,
                &[Modifier::Draft],
            ),
            (checks(Checks::Failing), |_| {}, Status::CiFailing, &[]),
            (checks(Checks::Pending), |_| {}, Status::CiPending, &[]),
            (
                checks(Checks::Other),
                |f| f.merge = Some(blocked_by(Block::Behind)),
                Status::Behind,
                &[],
            ),
            (
                Approval::Mergeable,
                |f| f.to_post = 3,
                Status::ToPost(3),
                &[],
            ),
            (
                checks(Checks::Failing),
                |f| f.to_post = 3,
                Status::ToPost(3),
                &[],
            ),
            (
                Approval::Mergeable,
                |f| {
                    f.to_post = 3;
                    f.pending_drafts = 1;
                },
                Status::Drafts(1),
                &[],
            ),
            (
                Approval::Mergeable,
                |f| f.archived = true,
                Status::Archived,
                &[],
            ),
        ];
        for (n, (approval, set, status, beside)) in cases.into_iter().enumerate() {
            let mut facts = mine();
            facts.state.approval = approval;
            facts.state.unanswered = 2;
            set(&mut facts);
            let mut modifiers = vec![Modifier::Answer(2)];
            modifiers.extend(beside);
            assert_eq!(facts.standing(), Standing { status, modifiers }, "{n}");
            // A report is as if there were none.
            for facts in [facts, facts.public()] {
                let mut quiet = facts;
                quiet.state.unanswered = 0;
                assert_eq!(facts.reported(), quiet.standing(), "{n}");
            }
        }
    }

    #[test]
    fn questions_lead_or_go_unsaid_where_no_approval_stands_for_them() {
        type Set = fn(&mut MineFacts);
        for approval in [
            Approval::Mergeable,
            Approval::Approved(Checks::Other),
            Approval::Approved(Checks::Failing),
            Approval::Approved(Checks::Pending),
        ] {
            let mut facts = mine();
            facts.state.approval = approval;
            assert_eq!(facts.standing().modifiers, []);
            // Ended or unpolled, what GitHub said of them is old.
            facts.state.unanswered = 2;
            for set in [(|f| f.closed = Some(ClosedAs::Merged)) as Set, |f| {
                f.not_polled = true;
            }] {
                let mut old = facts;
                set(&mut old);
                assert_eq!(old.standing().modifiers, []);
            }
        }
        // With no approval, or on someone else's PR, they lead alone.
        for approval in [Approval::None, Approval::ChangesRequested] {
            let mut facts = mine();
            facts.state.approval = approval;
            facts.state.unanswered = 2;
            facts.pending_drafts = 1;
            assert_eq!(facts.standing(), leads_alone());
        }
        let mut facts = owed();
        facts.state.approval = Approval::Mergeable;
        facts.state.unanswered = 2;
        facts.approved_by_me = true;
        assert_eq!(facts.standing(), leads_alone());
    }

    fn leads_alone() -> Standing {
        Standing {
            status: Status::Answer(2),
            modifiers: vec![],
        }
    }

    /// Comments to answer hide no decision from a report.
    #[test]
    fn an_unanswered_comment_is_reported_only_with_no_decision() {
        type Set = fn(&mut MineFacts);
        let approved: Set = |f| f.state.approval = Approval::Approved(Checks::Other);
        let cases: [(Set, Status); 14] = [
            (|_| {}, Status::Commented),
            (|f| f.is_draft = true, Status::Commented),
            (|f| f.pending_drafts = 1, Status::Commented),
            (|f| f.to_post = 1, Status::Commented),
            (
                |f| f.state.feedback = Feedback::Commented,
                Status::Commented,
            ),
            (
                |f| f.state.approval = Approval::ChangesRequested,
                Status::ChangesRequested,
            ),
            (
                |f| {
                    f.state.approval = Approval::ChangesRequested;
                    f.state.feedback = Feedback::Rereview;
                },
                Status::NeedsRereview { cleared: false },
            ),
            (
                |f| f.state.feedback = Feedback::Rereview,
                Status::NeedsRereview { cleared: false },
            ),
            (approved, Status::Approved { questions: false }),
            (
                |f| f.state.approval = Approval::Approved(Checks::Failing),
                Status::CiFailing,
            ),
            (
                |f| f.state.approval = Approval::Approved(Checks::Pending),
                Status::CiPending,
            ),
            (
                |f| {
                    f.state.approval = Approval::Approved(Checks::Other);
                    f.merge = Some(blocked_by(Block::Behind));
                },
                Status::Behind,
            ),
            (
                |f| f.state.approval = Approval::Mergeable,
                Status::Mergeable,
            ),
            (
                |f| {
                    f.state.approval = Approval::Mergeable;
                    f.pending_drafts = 2;
                },
                Status::Drafts(2),
            ),
        ];
        for (n, (set, expected)) in cases.into_iter().enumerate() {
            let mut facts = mine();
            set(&mut facts);
            let quiet = facts.status();
            facts.state.unanswered = 1;
            let reported = facts.reported();
            assert_eq!(reported.status, expected, "{n}");
            let draft: &[Modifier] = if facts.is_draft {
                &[Modifier::Draft]
            } else {
                &[]
            };
            assert_eq!(reported.modifiers, draft, "{n}");
            // The chip says it first only where no approval stands.
            if !is_approved(facts.state) {
                assert_eq!(facts.status(), Status::Answer(1), "{n}");
            }
            // With nothing to answer, a report is the chip.
            facts.state.unanswered = 0;
            assert_eq!(facts.reported().status, quiet, "{n}");
        }
        for (set, expected) in [
            (
                (|f| f.closed = Some(ClosedAs::Merged)) as Set,
                Status::Ended(ClosedAs::Merged),
            ),
            (|f| f.archived = true, Status::Archived),
        ] {
            let mut facts = mine();
            facts.state.unanswered = 1;
            set(&mut facts);
            assert_eq!(facts.reported().status, expected);
        }
    }

    /// A cleared request needs you after a push too, which its status keeps.
    #[test]
    fn a_push_after_a_cleared_request_still_needs_you() {
        for by in [Some(ClearedBy::You), None] {
            let facts = OwedFacts {
                request_cleared: by,
                yours: Some(yours(Stance::Commented, 1)),
                ..owed()
            };
            let cleared = by.is_some();
            assert_eq!(facts.status(), Status::NeedsRereview { cleared });
        }
    }

    /// A thread reply clears a request without being a review.
    #[test]
    fn a_cleared_request_isnt_approved_whether_or_not_you_reviewed() {
        let facts = OwedFacts {
            request_cleared: Some(ClearedBy::You),
            ..owed()
        };
        assert_eq!(facts.status(), Status::NotApproved { cleared: true });
    }

    /// Nothing says what you did on a PR you haven't reviewed, and nothing on
    /// its way says more than that nobody has approved it.
    #[test]
    fn a_request_a_teammate_cleared_isnt_approved_until_you_review_it() {
        let skipped = Skip::Reviewed {
            by: ReviewedBy {
                you: false,
                others: vec!["tails".into()],
            },
            head: "h1".into(),
        };
        let isnt = Status::NotApproved { cleared: true };
        let cases: [Step<OwedFacts<'_>>; 9] = [
            (isnt, |_| {}),
            (isnt, |f| f.is_draft = true),
            (isnt, |f| f.skip = Some(&Skip::Draft)),
            (isnt, |f| f.waiting = true),
            (isnt, |f| f.latest_run = Some("queued")),
            (isnt, |f| f.latest_run = Some("running")),
            (Status::Held, |f| {
                f.latest_run = Some("queued");
                f.holding = Holding::Held;
            }),
            (Status::Drafts(1), |f| f.pending_drafts = 1),
            (Status::Archived, |f| f.archived = true),
        ];
        let teammate = || OwedFacts {
            request_cleared: Some(ClearedBy::Teammate),
            ..owed()
        };
        for (expected, set) in cases {
            let mut facts = teammate();
            set(&mut facts);
            assert_eq!(facts.status(), expected);
        }
        let facts = OwedFacts {
            skip: Some(&skipped),
            ..teammate()
        };
        assert_eq!(facts.status(), isnt);
        // Posted from here, and not refreshed since.
        for (pushes, expected) in [(0, isnt), (1, Status::NeedsRereview { cleared: true })] {
            let facts = OwedFacts {
                yours: Some(yours(Stance::Commented, pushes)),
                ..teammate()
            };
            assert_eq!(facts.status(), expected);
        }
    }

    fn hold(found: bool, head: HeadCheck) -> ClaudeHold {
        let finding = ClaudeFinding {
            finding: Finding::Path(".claude/skills/spin/SKILL.md".into()),
            source: PrKey::parse_ref("sanic/zone#1").unwrap(),
            head_sha: "h1".into(),
        };
        ClaudeHold {
            findings: if found { vec![finding] } else { vec![] },
            base: None,
            head,
            queued: true,
            outdated: false,
        }
    }

    fn yours(stance: Stance, pushes_since: u32) -> YourReview {
        YourReview {
            stance: Some(stance),
            pushes_since,
        }
    }

    #[test]
    fn others_prs_status_is_the_first_that_holds() {
        static DRAFT: Skip = Skip::Draft;
        // A step undoes what a later one set that would hide it.
        let steps: [Step<OwedFacts<'static>>; 17] = [
            (Status::Ended(ClosedAs::Closed), |f| {
                f.closed = Some(ClosedAs::Closed);
            }),
            (Status::Failed, |f| {
                f.latest_run = Some("failed");
                f.holding = Holding::Nothing;
                f.archived = false;
            }),
            (Status::Drafts(2), |f| f.pending_drafts = 2),
            (Status::Answer(1), |f| f.state.unanswered = 1),
            (Status::ToPost(4), |f| f.to_post = 4),
            (Status::SubmitReview, |f| f.submit_review = true),
            (Status::Archived, |f| f.archived = true),
            (Status::ApprovedByOthers, |f| {
                f.review_requested = true;
                f.approved_by_others = true;
                f.approved_by_me = false;
            }),
            (Status::Held, |f| {
                f.latest_run = Some("queued");
                f.holding = Holding::Held;
                f.waiting = false;
            }),
            (Status::Debouncing, |f| f.waiting = true),
            (Status::Running, |f| {
                f.latest_run = Some("running");
                f.holding = Holding::Nothing;
                f.skip = None;
            }),
            (Status::YouApproved, |f| f.approved_by_me = true),
            (Status::NeedsRereview { cleared: false }, |f| {
                f.request_cleared = None;
                f.yours = Some(yours(Stance::ChangesRequested, 1));
            }),
            (Status::NotApproved { cleared: true }, |f| {
                f.yours = Some(yours(Stance::Commented, 0));
                f.request_cleared = Some(ClearedBy::You);
            }),
            (Status::WaitingOnAuthor, |f| {
                f.yours = Some(yours(Stance::ChangesRequested, 0));
            }),
            (Status::YouCommented, |f| {
                f.yours = Some(yours(Stance::Commented, 0));
            }),
            (Status::Skipped, |f| f.skip = Some(&DRAFT)),
        ];
        each_wins_over_the_next(owed(), &steps, OwedFacts::status);
        assert_eq!(owed().status(), Status::NotReviewed);
    }

    #[test]
    fn a_claude_warning_leads_over_a_failed_run_and_drafts() {
        let found = hold(true, HeadCheck::Done);
        let failed = hold(false, HeadCheck::Failed("no network".into()));
        for (hold, expected) in [
            (&found, Status::TouchesClaude),
            (&failed, Status::ClaudeUnchecked),
        ] {
            let facts = OwedFacts {
                latest_run: Some("queued"),
                holding: Holding::Held,
                claude_hold: Some(hold),
                pending_drafts: 2,
                ..owed()
            };
            assert_eq!(facts.status(), expected);
            // Nothing is held once the review is turned away or put off.
            for quiet in [
                OwedFacts {
                    archived: true,
                    ..facts
                },
                OwedFacts {
                    waiting: true,
                    ..facts
                },
                OwedFacts {
                    skip: Some(&Skip::Draft),
                    ..facts
                },
            ] {
                assert_eq!(quiet.status(), Status::Drafts(2));
            }
        }
    }

    #[test]
    fn a_review_on_its_way_says_where_it_is() {
        for (latest_run, holding, waiting, expected) in [
            (Some("queued"), Holding::Held, false, Status::Held),
            (
                Some("queued"),
                Holding::Check,
                false,
                Status::CheckingClaude,
            ),
            (Some("queued"), Holding::Nothing, false, Status::Queued),
            (Some("running"), Holding::Nothing, false, Status::Running),
            (None, Holding::Nothing, true, Status::Debouncing),
            // A newer one replaces whatever the latest was.
            (Some("failed"), Holding::Nothing, true, Status::Debouncing),
            (Some("queued"), Holding::Held, true, Status::Debouncing),
        ] {
            let facts = OwedFacts {
                latest_run,
                holding,
                waiting,
                // It leads over your last review, but not others' approval.
                yours: Some(yours(Stance::Commented, 1)),
                ..owed()
            };
            assert_eq!(facts.status(), expected, "{latest_run:?}, {holding:?}");
            let approved = OwedFacts {
                review_requested: true,
                approved_by_others: true,
                ..facts
            };
            assert_eq!(approved.status(), Status::ApprovedByOthers);
        }
    }

    #[test]
    fn where_you_stand_follows_your_submitted_review() {
        let commented = Some(yours(Stance::Commented, 0));
        let changes = Some(yours(Stance::ChangesRequested, 0));
        for (yours, review_requested, approved_by_me, expected) in [
            // An approval stands whatever was pushed since.
            (
                Some(yours(Stance::Approved, 3)),
                false,
                true,
                Status::YouApproved,
            ),
            (
                Some(yours(Stance::Commented, 2)),
                false,
                false,
                Status::NeedsRereview { cleared: false },
            ),
            (changes, false, false, Status::WaitingOnAuthor),
            (changes, true, false, Status::WaitingOnAuthor),
            (commented, false, false, Status::YouCommented),
            (
                commented,
                true,
                false,
                Status::NotApproved { cleared: false },
            ),
            // Dismissed on the head it was of, or by a push.
            (
                Some(YourReview {
                    stance: None,
                    pushes_since: 0,
                }),
                false,
                false,
                Status::NotReviewed,
            ),
            (
                Some(YourReview {
                    stance: None,
                    pushes_since: 1,
                }),
                false,
                false,
                Status::NeedsRereview { cleared: false },
            ),
            (None, true, false, Status::NotReviewed),
        ] {
            // A finished run doesn't change it.
            for latest_run in [
                None,
                Some("succeeded"),
                Some("cancelled"),
                Some("superseded"),
            ] {
                let facts = OwedFacts {
                    latest_run,
                    review_requested,
                    approved_by_me,
                    yours,
                    ..owed()
                };
                assert_eq!(facts.status(), expected, "{yours:?}, {latest_run:?}");
            }
        }
    }

    #[test]
    fn a_skipped_pr_says_who_reviewed_it_or_that_it_was_skipped() {
        let reviewed = Skip::Reviewed {
            by: ReviewedBy::new("me", &["bob".to_owned()]).unwrap(),
            head: "h1".into(),
        };
        let replied = Skip::Reviewed {
            by: ReviewedBy::new("me", &["me".to_owned()]).unwrap(),
            head: "h1".into(),
        };
        let title = Skip::Title {
            pattern: "Bump *".into(),
        };
        let author = Skip::Author {
            login: "robotnik".into(),
            pattern: None,
        };
        for (skip, expected) in [
            (&reviewed, Status::ReviewedByOthers),
            (&replied, Status::NotReviewed),
            (&title, Status::Skipped),
            (&author, Status::Skipped),
            (&Skip::Draft, Status::Skipped),
        ] {
            let facts = OwedFacts {
                skip: Some(skip),
                latest_run: Some("failed"),
                ..owed()
            };
            assert_eq!(facts.status(), expected);
            // What you did yourself says more.
            let yours = OwedFacts {
                yours: Some(yours(Stance::Commented, 1)),
                ..facts
            };
            assert_eq!(yours.status(), Status::NeedsRereview { cleared: false });
        }
    }

    #[test]
    fn an_archived_review_says_so_unless_you_left_something_undone() {
        let archived = OwedFacts {
            archived: true,
            latest_run: Some("failed"),
            review_requested: true,
            approved_by_others: true,
            ..owed()
        };
        assert_eq!(archived.status(), Status::Archived);
        let drafts = OwedFacts {
            pending_drafts: 1,
            ..archived
        };
        assert_eq!(drafts.status(), Status::Drafts(1));
    }
}
