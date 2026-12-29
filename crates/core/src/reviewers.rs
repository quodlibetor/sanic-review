//! Who has reviewed a PR, where each stands, and whether their review is
//! on the latest push: the dashboard's "reviewed by".

use crate::pr::is_login;

/// Where a reviewer stands, as GitHub works out a review decision: their
/// latest approval or change request, else that they commented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stance {
    Approved,
    ChangesRequested,
    Commented,
}

impl Stance {
    /// In words, e.g. `changes requested`.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes requested",
            Self::Commented => "commented",
        }
    }
}

/// One person's reviews of a PR, summed up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reviewer {
    pub login: String,
    pub stance: Stance,
    /// When their latest review was submitted, as GitHub writes times.
    pub submitted_at: String,
    /// Pushes the poller has seen since the commit their latest review is
    /// on; 0 when it's on the head. Several pushes between two polls count
    /// as one.
    pub pushes_since: u32,
}

impl Reviewer {
    #[must_use]
    pub fn on_head(&self) -> bool {
        self.pushes_since == 0
    }
}

/// One submitted review, bots' left out, for [`reviewers`].
#[derive(Debug, Clone, Copy)]
pub struct ReviewRecord<'a> {
    pub author: &'a str,
    /// GitHub's name for its state, e.g. `APPROVED`.
    pub state: &'a str,
    pub submitted_at: &'a str,
    /// The commit it was left on, if GitHub said.
    pub commit: Option<&'a str>,
}

/// A head the poller saw, and when it first saw it.
#[derive(Debug, Clone, Copy)]
pub struct SeenHead<'a> {
    pub sha: &'a str,
    pub seen_at: &'a str,
}

/// Everyone with a submitted review, in the order they first reviewed.
/// `reviews` run oldest first; `heads` are every head the poller saw. A
/// dismissal takes a reviewer's approval or change request back, and
/// someone whose only reviews were dismissed isn't listed; pending reviews
/// don't count.
#[must_use]
pub fn reviewers(
    reviews: &[ReviewRecord<'_>],
    heads: &[SeenHead<'_>],
    head: &str,
) -> Vec<Reviewer> {
    struct Seen<'a> {
        login: &'a str,
        standing: Option<Stance>,
        commented: bool,
        latest: Option<ReviewRecord<'a>>,
    }
    let mut seen: Vec<Seen<'_>> = Vec::new();
    for &review in reviews {
        if review.state == "PENDING" {
            continue;
        }
        if !seen.iter().any(|s| is_login(s.login, review.author)) {
            seen.push(Seen {
                login: review.author,
                standing: None,
                commented: false,
                latest: None,
            });
        }
        let Some(person) = seen.iter_mut().find(|s| is_login(s.login, review.author)) else {
            continue;
        };
        match review.state {
            "APPROVED" => person.standing = Some(Stance::Approved),
            "CHANGES_REQUESTED" => person.standing = Some(Stance::ChangesRequested),
            "DISMISSED" => {
                person.standing = None;
                continue;
            }
            _ => person.commented = true,
        }
        person.latest = Some(review);
    }
    seen.into_iter()
        .filter_map(|person| {
            let latest = person.latest?;
            let stance = person
                .standing
                .or(person.commented.then_some(Stance::Commented))?;
            Some(Reviewer {
                login: latest.author.to_owned(),
                stance,
                submitted_at: latest.submitted_at.to_owned(),
                pushes_since: pushes_since(&latest, heads, head),
            })
        })
        .collect()
}

/// Whether `me`'s approval stands: their latest approval or change request
/// is an approval. A later comment keeps it; a later change request or a
/// dismissal, GitHub's stale-approval one included, ends it.
#[must_use]
pub fn approval_stands(reviewers: &[Reviewer], me: &str) -> bool {
    reviewers
        .iter()
        .any(|r| is_login(&r.login, me) && r.stance == Stance::Approved)
}

/// Your reviews of someone else's PR, summed up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YourReview {
    /// Where you stand; `None` when every review of yours was dismissed, as
    /// GitHub can do to an approval on a push.
    pub stance: Option<Stance>,
    /// As [`Reviewer::pushes_since`], from your latest review, dismissed or
    /// not.
    pub pushes_since: u32,
}

/// `me`'s submitted reviews among `reviews`, as [`reviewers`] sums them up,
/// but with those whose reviews were all dismissed too: they reviewed it,
/// whatever became of that. `None` if they never did.
#[must_use]
pub fn your_review(
    reviews: &[ReviewRecord<'_>],
    heads: &[SeenHead<'_>],
    head: &str,
    me: &str,
) -> Option<YourReview> {
    let latest = reviews
        .iter()
        .rfind(|r| is_login(r.author, me) && r.state != "PENDING")?;
    let stance = reviewers(reviews, heads, head)
        .iter()
        .find(|r| is_login(&r.login, me))
        .map(|r| r.stance);
    Some(YourReview {
        stance,
        pushes_since: pushes_since(latest, heads, head),
    })
}

/// Whether the approval of someone other than `me` stands.
#[must_use]
pub fn approved_by_others(reviewers: &[Reviewer], me: &str) -> bool {
    reviewers
        .iter()
        .any(|r| !is_login(&r.login, me) && r.stance == Stance::Approved)
}

/// The lead shown for a PR whose request a review cleared, yours or a
/// teammate's.
pub const REQUEST_CLEARED_LEAD: &str = "not approved";

/// The note the dashboard shows, in its popover and page, for such a PR
/// whose request your review cleared.
pub const REQUEST_CLEARED_NOTE: &str =
    "Not approved: your review cleared the request for it, and nobody has approved it yet.";

/// [`REQUEST_CLEARED_NOTE`] where the review was a teammate's.
pub const TEAMMATE_CLEARED_NOTE: &str = "Not approved: a teammate's review cleared the request \
     for yours, and nobody has approved it or requested changes yet.";

/// Whose review cleared a request that brought a PR to you.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearedBy {
    You,
    /// Someone in a team of yours that was asked. You haven't reviewed it.
    Teammate,
}

impl ClearedBy {
    /// Why the PR still needs you, for the dashboard.
    #[must_use]
    pub fn note(self) -> &'static str {
        match self {
            Self::You => REQUEST_CLEARED_NOTE,
            Self::Teammate => TEAMMATE_CLEARED_NOTE,
        }
    }
}

/// What [`request_cleared`] reads of a PR.
#[derive(Debug, Clone, Copy)]
pub struct ClearedFacts<'a> {
    /// When a request to you that wasn't withdrawn was last made; see
    /// `PrSnapshot::asked_at`.
    pub asked_at: Option<&'a str>,
    /// A request to you is pending now.
    pub review_requested: bool,
    /// You review it, as `PrSnapshot::is_reviewer` last had it.
    pub reviewer: bool,
    /// GitHub's `reviewDecision`.
    pub review_decision: Option<&'a str>,
    /// Every review but bots' and the PR author's.
    pub reviews: &'a [ReviewRecord<'a>],
    /// Everyone who left one, as [`reviewers`] sums them up.
    pub reviewers: &'a [Reviewer],
    pub me: &'a str,
}

/// Whose review cleared a request that brought the PR to you, if it still
/// needs review: a request to you was made and not withdrawn, none is
/// pending, and no one has approved.
///
/// It was yours if your latest review came after the request and stands at
/// commenting; a change request of yours waits for a push instead. It was a
/// teammate's if you've never reviewed the PR and someone else has since the
/// request, in any state: GitHub drops a team's request once anyone in it
/// reviews, an empty comment included, and a dismissal doesn't bring it
/// back. Then anyone's change request ends it too. With no such review, the
/// request went some other way, such as GitHub assigning the team's members
/// in its place. The store's `teammate_cleared` is that second rule in SQL; keep
/// them in step.
#[must_use]
pub fn request_cleared(facts: &ClearedFacts<'_>) -> Option<ClearedBy> {
    let asked_at = facts.asked_at?;
    let stands = |stance, decision| {
        facts.review_decision == Some(decision)
            || facts.reviewers.iter().any(|r| r.stance == stance)
    };
    if facts.review_requested || stands(Stance::Approved, "APPROVED") {
        return None;
    }
    let yours = facts.reviewers.iter().any(|r| {
        is_login(&r.login, facts.me)
            && r.stance == Stance::Commented
            && r.submitted_at.as_str() >= asked_at
    });
    if yours {
        return Some(ClearedBy::You);
    }
    if facts.reviewer || stands(Stance::ChangesRequested, "CHANGES_REQUESTED") {
        return None;
    }
    facts
        .reviews
        .iter()
        .any(|r| {
            !is_login(r.author, facts.me) && r.state != "PENDING" && r.submitted_at >= asked_at
        })
        .then_some(ClearedBy::Teammate)
}

/// Heads seen after the one `review` is on, and at least one if that
/// isn't the head. A commit the poller never saw as a head counts from
/// when the review was submitted.
fn pushes_since(review: &ReviewRecord<'_>, heads: &[SeenHead<'_>], head: &str) -> u32 {
    let Some(commit) = review.commit else {
        return 0;
    };
    if commit == head {
        return 0;
    }
    let from = heads
        .iter()
        .find(|h| h.sha == commit)
        .map_or(review.submitted_at, |h| h.seen_at);
    let later = heads.iter().filter(|h| h.seen_at > from).count();
    u32::try_from(later).unwrap_or(u32::MAX).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review<'a>(
        author: &'a str,
        state: &'a str,
        at: &'a str,
        commit: &'a str,
    ) -> ReviewRecord<'a> {
        ReviewRecord {
            author,
            state,
            submitted_at: at,
            commit: Some(commit),
        }
    }

    const HEADS: &[SeenHead<'static>] = &[
        SeenHead {
            sha: "h1",
            seen_at: "2026-01-01T00:00:00Z",
        },
        SeenHead {
            sha: "h2",
            seen_at: "2026-01-02T00:00:00Z",
        },
        SeenHead {
            sha: "h3",
            seen_at: "2026-01-03T00:00:00Z",
        },
    ];

    #[test]
    fn your_review_counts_the_pushes_since_it_dismissed_or_not() {
        let yours = |stance, pushes_since| {
            Some(YourReview {
                stance,
                pushes_since,
            })
        };
        let at = "2026-01-02T01:00:00Z";
        for (state, head, expected) in [
            ("COMMENTED", "h2", yours(Some(Stance::Commented), 0)),
            ("COMMENTED", "h3", yours(Some(Stance::Commented), 1)),
            (
                "CHANGES_REQUESTED",
                "h3",
                yours(Some(Stance::ChangesRequested), 1),
            ),
            // GitHub dismisses a stale approval on a push.
            ("DISMISSED", "h3", yours(None, 1)),
            ("DISMISSED", "h2", yours(None, 0)),
            ("PENDING", "h3", None),
        ] {
            let reviews = [
                review("bob", "APPROVED", at, "h2"),
                review("Me", state, at, "h2"),
            ];
            assert_eq!(
                your_review(&reviews, HEADS, head, "me"),
                expected,
                "{state} at {head}"
            );
        }
    }

    #[test]
    fn an_approval_by_others_is_neither_yours_nor_taken_back() {
        let at = "2026-01-02T01:00:00Z";
        for (reviews, expected) in [
            (vec![review("bob", "APPROVED", at, "h2")], true),
            (vec![review("me", "APPROVED", at, "h2")], false),
            (vec![review("bob", "COMMENTED", at, "h2")], false),
            (
                vec![
                    review("bob", "APPROVED", at, "h2"),
                    review("bob", "DISMISSED", at, "h2"),
                ],
                false,
            ),
        ] {
            let people = reviewers(&reviews, HEADS, "h3");
            assert_eq!(approved_by_others(&people, "Me"), expected, "{reviews:?}");
        }
    }

    #[test]
    fn each_reviewer_once_with_where_they_stand() {
        let reviews = [
            review("bob", "APPROVED", "2026-01-01T01:00:00Z", "h1"),
            review("carol", "COMMENTED", "2026-01-01T02:00:00Z", "h1"),
            // A later comment keeps Bob's approval but is his latest review.
            review("Bob", "COMMENTED", "2026-01-03T01:00:00Z", "h3"),
            review("carol", "CHANGES_REQUESTED", "2026-01-02T01:00:00Z", "h2"),
            review("dave", "PENDING", "2026-01-03T02:00:00Z", "h3"),
        ];
        let got = reviewers(&reviews, HEADS, "h3");
        assert_eq!(
            got,
            [
                Reviewer {
                    login: "Bob".into(),
                    stance: Stance::Approved,
                    submitted_at: "2026-01-03T01:00:00Z".into(),
                    pushes_since: 0,
                },
                Reviewer {
                    login: "carol".into(),
                    stance: Stance::ChangesRequested,
                    submitted_at: "2026-01-02T01:00:00Z".into(),
                    pushes_since: 1,
                },
            ]
        );
        assert!(got[0].on_head());
        assert!(!got[1].on_head());
    }

    #[test]
    fn dismissals_take_a_stance_back() {
        let reviews = [
            review("bob", "APPROVED", "2026-01-01T01:00:00Z", "h1"),
            review("bob", "DISMISSED", "2026-01-02T01:00:00Z", "h1"),
            review("carol", "COMMENTED", "2026-01-01T02:00:00Z", "h1"),
            review("carol", "CHANGES_REQUESTED", "2026-01-01T03:00:00Z", "h1"),
            review("carol", "DISMISSED", "2026-01-01T04:00:00Z", "h1"),
        ];
        let got = reviewers(&reviews, HEADS, "h3");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].login, "carol");
        assert_eq!(got[0].stance, Stance::Commented);
        assert_eq!(got[0].pushes_since, 2);
    }

    #[test]
    fn a_commit_never_seen_as_a_head_counts_from_the_review() {
        let unseen = [review("bob", "APPROVED", "2026-01-02T12:00:00Z", "gone")];
        assert_eq!(reviewers(&unseen, HEADS, "h3")[0].pushes_since, 1);
        let early = [review("bob", "APPROVED", "2025-12-31T00:00:00Z", "gone")];
        assert_eq!(reviewers(&early, HEADS, "h3")[0].pushes_since, 3);
        // Two heads seen in one poll are still a push.
        let same = [
            SeenHead {
                sha: "h1",
                seen_at: "2026-01-01T00:00:00Z",
            },
            SeenHead {
                sha: "h2",
                seen_at: "2026-01-01T00:00:00Z",
            },
        ];
        let on_h1 = [review("bob", "APPROVED", "2026-01-01T00:00:00Z", "h1")];
        assert_eq!(reviewers(&on_h1, &same, "h2")[0].pushes_since, 1);
        // Not when GitHub didn't say which commit.
        let unknown = [ReviewRecord {
            commit: None,
            ..review("bob", "APPROVED", "2026-01-03T12:00:00Z", "")
        }];
        assert!(reviewers(&unknown, HEADS, "h3")[0].on_head());
    }

    #[test]
    fn your_approval_stands_until_a_change_request_or_dismissal() {
        let stands =
            |reviews: &[ReviewRecord<'_>]| approval_stands(&reviewers(reviews, HEADS, "h3"), "Me");
        let approved = review("me", "APPROVED", "2026-01-01T01:00:00Z", "h1");
        assert!(stands(&[approved]));
        let commented = review("ME", "COMMENTED", "2026-01-02T01:00:00Z", "h2");
        assert!(stands(&[approved, commented]));
        let changes = review("me", "CHANGES_REQUESTED", "2026-01-02T01:00:00Z", "h2");
        assert!(!stands(&[approved, changes]));
        let dismissed = review("me", "DISMISSED", "2026-01-02T01:00:00Z", "h1");
        assert!(!stands(&[approved, dismissed]));
        assert!(!stands(&[review(
            "bob",
            "APPROVED",
            "2026-01-01T01:00:00Z",
            "h1"
        )]));
        assert!(!stands(&[]));
    }

    fn standing(login: &str, stance: Stance, at: &str) -> Reviewer {
        Reviewer {
            login: login.into(),
            stance,
            submitted_at: at.into(),
            pushes_since: 0,
        }
    }

    fn cleared(
        asked_at: Option<&str>,
        review_requested: bool,
        decision: Option<&str>,
        reviewers: &[Reviewer],
    ) -> bool {
        by(asked_at, review_requested, decision, reviewers) == Some(ClearedBy::You)
    }

    fn by(
        asked_at: Option<&str>,
        review_requested: bool,
        decision: Option<&str>,
        reviewers: &[Reviewer],
    ) -> Option<ClearedBy> {
        let reviews: Vec<ReviewRecord<'_>> = reviewers
            .iter()
            .map(|r| review(&r.login, "COMMENTED", &r.submitted_at, "h3"))
            .collect();
        request_cleared(&ClearedFacts {
            reviews: &reviews,
            asked_at,
            review_requested,
            reviewer: review_requested || reviewers.iter().any(|r| is_login(&r.login, "Me")),
            review_decision: decision,
            reviewers,
            me: "Me",
        })
    }

    const ASKED: Option<&str> = Some("2026-01-01T00:00:00Z");
    const AFTER: &str = "2026-01-01T01:00:00Z";

    #[test]
    fn a_comment_after_a_request_that_is_gone_clears_it() {
        let mine = [standing("me", Stance::Commented, AFTER)];
        assert!(cleared(ASKED, false, Some("REVIEW_REQUIRED"), &mine));
        assert!(cleared(ASKED, false, None, &mine));
        // Reviewed in the same second it was asked.
        let same = [standing("me", Stance::Commented, "2026-01-01T00:00:00Z")];
        assert!(cleared(ASKED, false, None, &same));
    }

    #[test]
    fn it_needs_a_request_and_none_pending() {
        let mine = [standing("me", Stance::Commented, AFTER)];
        assert!(!cleared(None, false, None, &mine));
        assert!(!cleared(ASKED, true, None, &mine));
    }

    #[test]
    fn it_needs_your_review_after_the_request() {
        let before = [standing("me", Stance::Commented, "2025-12-31T00:00:00Z")];
        assert!(!cleared(ASKED, false, None, &before));
        let someone_else = [standing("bob", Stance::Commented, AFTER)];
        assert!(!cleared(ASKED, false, None, &someone_else));
        assert!(!cleared(ASKED, false, None, &[]));
    }

    #[test]
    fn a_request_gone_without_your_review_was_cleared_by_a_teammate() {
        let bob = |stance| [standing("bob", stance, AFTER)];
        let commented = bob(Stance::Commented);
        let teammate = Some(ClearedBy::Teammate);
        assert_eq!(by(ASKED, false, None, &commented), teammate);
        let required = Some("REVIEW_REQUIRED");
        assert_eq!(by(ASKED, false, required, &commented), teammate);
        // Nobody reviewed since the request, so it went some other way.
        assert_eq!(by(ASKED, false, None, &[]), None);
        let before = [standing("bob", Stance::Commented, "2025-12-31T00:00:00Z")];
        assert_eq!(by(ASKED, false, None, &before), None);
        // Withdrawn or never made, or pending again.
        assert_eq!(by(None, false, None, &commented), None);
        assert_eq!(by(ASKED, true, None, &commented), None);
        // Anyone's verdict ends it, by their review or GitHub's decision.
        for stance in [Stance::Approved, Stance::ChangesRequested] {
            assert_eq!(by(ASKED, false, None, &bob(stance)), None);
        }
        for decision in ["APPROVED", "CHANGES_REQUESTED"] {
            assert_eq!(by(ASKED, false, Some(decision), &commented), None);
        }
        // So does any review of yours.
        let mut both = commented.to_vec();
        both.push(standing("me", Stance::Commented, AFTER));
        assert_eq!(by(ASKED, false, None, &both), Some(ClearedBy::You));
        both[1].submitted_at = "2025-12-31T00:00:00Z".into();
        assert_eq!(by(ASKED, false, None, &both), None);
        assert!(!ClearedBy::Teammate.note().contains("your review"));
    }

    #[test]
    fn only_a_standing_comment_qualifies() {
        let changes = [standing("me", Stance::ChangesRequested, AFTER)];
        assert!(!cleared(ASKED, false, None, &changes));
        let approved = [standing("me", Stance::Approved, AFTER)];
        assert!(!cleared(ASKED, false, None, &approved));
    }

    #[test]
    fn anyones_approval_ends_it() {
        let mut people = vec![
            standing("me", Stance::Commented, AFTER),
            standing("bob", Stance::Approved, AFTER),
        ];
        assert!(!cleared(ASKED, false, None, &people));
        people.pop();
        assert!(!cleared(ASKED, false, Some("APPROVED"), &people));
        assert!(cleared(ASKED, false, Some("CHANGES_REQUESTED"), &people));
    }
}
