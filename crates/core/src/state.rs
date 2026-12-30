//! Where a PR stands, for the TUI and the dashboard: mergeable, approved,
//! changes requested, and how many threads wait on your answer. They
//! combine: approved with unanswered comments still needs you. On your own
//! PR with no approval standing, it's also whose turn others' feedback
//! says it is: commented, or needs re-review once you've pushed since.

use std::fmt;

use crate::{
    clock::parse_rfc3339,
    pr::{CONVERSATION_THREAD, Comment, Thread, is_login},
};

/// What a PR's state is worked out from, as last polled.
#[derive(Debug, Clone, Copy)]
pub struct StateFacts<'a> {
    /// GitHub's `reviewDecision`.
    pub review_decision: Option<&'a str>,
    /// GitHub's `mergeStateStatus`.
    pub merge_state: Option<&'a str>,
    /// The head commit's combined check state.
    pub checks: Option<&'a str>,
    /// What its required checks say, as
    /// [`crate::pr::PrSnapshot::required_checks`] has it.
    pub required_checks: Option<RequiredChecks>,
    pub threads: &'a [Thread],
    /// Submitted reviews, oldest first, bots' left out. Approval is worked
    /// out from them when GitHub gives no `reviewDecision`, as for a repo
    /// that doesn't require reviews.
    pub reviews: &'a [ReviewFact<'a>],
    /// The current user.
    pub me: &'a str,
    /// Your own PR: every thread can need your answer. On someone else's,
    /// only threads you've commented in can.
    pub mine: bool,
    /// A draft, which GitHub won't merge whatever else it says.
    pub is_draft: bool,
    /// The PR's author, whose own reviews and comments aren't feedback.
    pub author: &'a str,
    /// When its head branch last changed, as
    /// [`crate::pr::PrSnapshot::last_push`] says; `None` if not known.
    pub last_push: Option<&'a str>,
    /// Logins whose reviews and comments aren't feedback either: the
    /// config's `github.ignore_authors`.
    pub ignore: &'a [String],
}

/// One submitted review, for [`StateFacts::reviews`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewFact<'a> {
    pub author: &'a str,
    /// GitHub's name for its state, e.g. `APPROVED`.
    pub state: &'a str,
    /// When, as GitHub writes timestamps; empty if it didn't say.
    pub submitted_at: &'a str,
}

/// On your own PR with no approval standing, whose turn others' feedback
/// says it is. Feedback is a submitted review that wasn't dismissed and
/// isn't an approval, or a comment in the PR's conversation, by someone who
/// isn't a bot, the PR's author, you, or in [`StateFacts::ignore`]. An
/// approval that doesn't settle the PR, as the first of two required, asks
/// nothing of you.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Feedback {
    /// No feedback, or not your PR, or approved, or when you last pushed
    /// isn't known.
    #[default]
    None,
    /// Someone's feedback is newer than your last push: yours to answer.
    Commented,
    /// You've pushed since the latest feedback: the reviewers' turn.
    Rereview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Approval {
    /// Approved, and GitHub would merge it now.
    Mergeable,
    /// Approved, but not mergeable yet, because of `Checks` if known.
    Approved(Checks),
    ChangesRequested,
    #[default]
    None,
}

/// Why an approved PR isn't mergeable, as far as its checks go: its required
/// ones, or all of them when none is required or it isn't known which are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checks {
    Failing,
    Pending,
    /// Passing, or not what's holding it up.
    Other,
}

/// What the checks a PR's base requires say, as
/// [`crate::pr::PrSnapshot::required_checks`] has it. There's none of these
/// when no check is required, or when it isn't known which are: then every
/// check counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredChecks {
    Failing,
    /// None fails, and at least one hasn't finished or hasn't reported.
    Pending,
    /// Every one passed.
    Passed {
        /// A check that isn't required fails.
        optional_failing: bool,
    },
}

impl RequiredChecks {
    /// How the store has it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Failing => "failing",
            Self::Pending => "pending",
            Self::Passed {
                optional_failing: false,
            } => "passed",
            Self::Passed {
                optional_failing: true,
            } => "optional_failing",
        }
    }

    /// From [`Self::as_str`]; `None` for anything else, which counts as not
    /// known.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Failing,
            Self::Pending,
            Self::Passed {
                optional_failing: false,
            },
            Self::Passed {
                optional_failing: true,
            },
        ]
        .into_iter()
        .find(|checks| checks.as_str() == text)
    }

    /// Whether the required checks passed and one that isn't required fails.
    fn only_optional_failing(self) -> bool {
        matches!(
            self,
            Self::Passed {
                optional_failing: true
            }
        )
    }
}

/// Why an approved PR can't merge yet, most pressing first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    Conflicts,
    CiFailing,
    CiPending,
    /// Behind its base, where the repo requires it to be up to date.
    Behind,
    /// Something else GitHub requires, such as another review.
    Blocked,
}

impl Block {
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Conflicts => "conflicts",
            Self::CiFailing => "ci failing",
            Self::CiPending => "ci pending",
            Self::Behind => "behind",
            Self::Blocked => "blocked",
        }
    }
}

/// What the checks and GitHub's merge state say, approved or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Merge {
    pub ci: Checks,
    /// The required checks passed, and one that isn't required fails.
    pub optional_failing: bool,
    /// What would hold the PR up once approved, if anything.
    pub block: Option<Block>,
}

impl Merge {
    /// From GitHub's `mergeStateStatus`, the head's combined checks and its
    /// required ones.
    #[must_use]
    pub fn new(
        merge_state: Option<&str>,
        checks: Option<&str>,
        required: Option<RequiredChecks>,
    ) -> Self {
        let ci = checks_of(checks, required);
        let passed = matches!(required, Some(RequiredChecks::Passed { .. }));
        let block = match (merge_state, ci) {
            (Some("DIRTY"), _) => Some(Block::Conflicts),
            // `UNSTABLE` is any non-passing status, pending ones included.
            (_, Checks::Pending) => Some(Block::CiPending),
            (_, Checks::Failing) => Some(Block::CiFailing),
            // It's GitHub's word for a PR it would merge, so it holds nothing
            // up once the required checks are known to have passed.
            (Some("UNSTABLE"), _) if !passed => Some(Block::CiFailing),
            (Some("BEHIND"), _) => Some(Block::Behind),
            (Some("BLOCKED"), _) => Some(Block::Blocked),
            _ => None,
        };
        Self {
            ci,
            optional_failing: required.is_some_and(RequiredChecks::only_optional_failing),
            block,
        }
    }
}

/// What the required checks say, or, with none known, all of them.
fn checks_of(checks: Option<&str>, required: Option<RequiredChecks>) -> Checks {
    match required {
        Some(RequiredChecks::Failing) => return Checks::Failing,
        Some(RequiredChecks::Pending) => return Checks::Pending,
        Some(RequiredChecks::Passed { .. }) => return Checks::Other,
        None => {}
    }
    match checks {
        Some("FAILURE" | "ERROR") => Checks::Failing,
        Some("PENDING" | "EXPECTED") => Checks::Pending,
        _ => Checks::Other,
    }
}

/// Nothing notable, by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrState {
    pub approval: Approval,
    /// Threads that wait on your answer; see [`is_unanswered`].
    pub unanswered: u32,
    /// Your own PR, where changes requested are yours to make.
    pub mine: bool,
    /// Whose turn others' feedback says it is, on your own PR that isn't
    /// approved.
    pub feedback: Feedback,
    /// Its required checks passed, and one that isn't required fails,
    /// approved or not.
    pub optional_failing: bool,
}

/// How much a state asks of you, for colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Urgency {
    Quiet,
    /// Good news: approved or mergeable.
    Good,
    /// You need to act: unanswered comments, or on your own PR, changes
    /// requested or feedback you haven't pushed since.
    Act,
}

impl PrState {
    #[must_use]
    pub fn new(facts: &StateFacts<'_>) -> Self {
        let approval = approval(facts);
        let feedback = match approval {
            Approval::None | Approval::ChangesRequested if facts.mine => feedback(facts),
            _ => Feedback::None,
        };
        Self {
            approval,
            unanswered: unanswered(facts),
            mine: facts.mine,
            feedback,
            optional_failing: facts
                .required_checks
                .is_some_and(RequiredChecks::only_optional_failing),
        }
    }

    #[must_use]
    pub fn urgency(&self) -> Urgency {
        match self.approval {
            _ if self.unanswered > 0 => Urgency::Act,
            // On a review you owe, the author has the changes to make,
            // whoever asked for them. Once you've pushed since, it's the
            // reviewers' turn.
            Approval::ChangesRequested if self.mine && self.feedback != Feedback::Rereview => {
                Urgency::Act
            }
            Approval::None if self.feedback == Feedback::Commented => Urgency::Act,
            Approval::Mergeable | Approval::Approved(_) => Urgency::Good,
            Approval::ChangesRequested | Approval::None => Urgency::Quiet,
        }
    }

    /// Your own PR waits on its reviewers to look again: you've pushed
    /// since their latest feedback, changes requested or not.
    #[must_use]
    pub fn needs_rereview(&self) -> bool {
        self.feedback == Feedback::Rereview
    }

    /// Your own PR has feedback you haven't pushed since, and no approval
    /// or change request standing.
    #[must_use]
    pub fn commented(&self) -> bool {
        self.approval == Approval::None && self.feedback == Feedback::Commented
    }

    /// Nothing to say, on anyone's PR: shown as `—`.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.approval == Approval::None && self.unanswered == 0 && self.feedback == Feedback::None
    }

    /// In full, e.g. `approved · ci failing · 2 unanswered`, or `—` when
    /// there's nothing to say. This is what the dashboard shows.
    #[must_use]
    pub fn status(&self) -> String {
        self.to_string()
    }

    /// At most `width` characters: the full status if it fits, else the
    /// same in short words, else the most pressing word alone.
    #[must_use]
    pub fn fitted(&self, width: usize) -> String {
        let full = self.status();
        if full.chars().count() <= width {
            return full;
        }
        let words = self.short_words();
        let short = words.join(" · ");
        if short.chars().count() <= width {
            return short;
        }
        words.into_iter().last().unwrap_or_default()
    }

    /// Short words, least pressing first.
    fn short_words(self) -> Vec<String> {
        let mut words = Vec::new();
        match self.approval {
            Approval::Mergeable => words.push("mergeable".into()),
            Approval::Approved(_) => words.push("approved".into()),
            Approval::ChangesRequested => words.push("changes".into()),
            Approval::None => {}
        }
        if self.commented() {
            words.push("commented".into());
        }
        if self.needs_rereview() {
            words.push("re-review".into());
        }
        if self.unanswered > 0 {
            words.push(format!("{} new", self.unanswered));
        }
        if words.is_empty() {
            words.push("—".into());
        }
        words
    }
}

impl fmt::Display for PrState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        match self.approval {
            Approval::Mergeable => parts.push("mergeable".into()),
            Approval::Approved(checks) => {
                parts.push("approved".into());
                match checks {
                    Checks::Failing => parts.push("ci failing".into()),
                    Checks::Pending => parts.push("ci pending".into()),
                    Checks::Other => {}
                }
            }
            Approval::ChangesRequested => parts.push("changes requested".into()),
            Approval::None => {}
        }
        if self.commented() {
            parts.push("commented".into());
        }
        if self.needs_rereview() {
            parts.push("needs re-review".into());
        }
        if self.unanswered > 0 {
            parts.push(format!("{} unanswered", self.unanswered));
        }
        if parts.is_empty() {
            return write!(f, "—");
        }
        write!(f, "{}", parts.join(" · "))
    }
}

fn approval(facts: &StateFacts<'_>) -> Approval {
    let checks = checks_of(facts.checks, facts.required_checks);
    let passed = matches!(facts.required_checks, Some(RequiredChecks::Passed { .. }));
    match facts
        .review_decision
        .or_else(|| decision_from(facts.reviews))
    {
        Some("CHANGES_REQUESTED") => Approval::ChangesRequested,
        Some("APPROVED") => {
            // GitHub's own word, when it gave one; else passing checks.
            // With `UNSTABLE` GitHub would merge it though some checks don't
            // pass, which is only good news once it's known that none of
            // those is required.
            // `UNKNOWN` is GitHub not having worked it out yet, so it hasn't
            // said that it would. Checks polled as failing or pending are
            // newer than a word that they passed.
            let mergeable = match facts.merge_state {
                None => passed || facts.checks == Some("SUCCESS"),
                Some("CLEAN" | "HAS_HOOKS") => true,
                Some("UNSTABLE") => passed,
                Some(_) => false,
            };
            if mergeable && checks == Checks::Other && !facts.is_draft {
                Approval::Mergeable
            } else {
                Approval::Approved(checks)
            }
        }
        _ => Approval::None,
    }
}

/// The `reviewDecision` GitHub would give if it gave one, from each
/// reviewer's latest word: a change request by anyone, else an approval by
/// anyone. Comments don't change where a reviewer stands, and a dismissal
/// takes their word back.
fn decision_from<'a>(reviews: &[ReviewFact<'a>]) -> Option<&'static str> {
    let mut latest: Vec<ReviewFact<'a>> = Vec::new();
    for &review in reviews {
        if !matches!(review.state, "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED") {
            continue;
        }
        match latest
            .iter_mut()
            .find(|seen| is_login(seen.author, review.author))
        {
            Some(seen) => seen.state = review.state,
            None => latest.push(review),
        }
    }
    if latest.iter().any(|r| r.state == "CHANGES_REQUESTED") {
        Some("CHANGES_REQUESTED")
    } else if latest.iter().any(|r| r.state == "APPROVED") {
        Some("APPROVED")
    } else {
        None
    }
}

/// Whose turn others' feedback says it is: see [`Feedback`]. Its latest
/// is compared with the last push, as UTC times; one that doesn't parse
/// is left out.
fn feedback(facts: &StateFacts<'_>) -> Feedback {
    let Some(pushed) = facts.last_push.and_then(parse_rfc3339) else {
        return Feedback::None;
    };
    let giver = |login: &str| {
        !is_login(login, facts.author)
            && !is_login(login, facts.me)
            && !facts.ignore.iter().any(|ignored| is_login(ignored, login))
    };
    // A dismissed review was taken back, often by a push that made an
    // approval stale; a pending one isn't submitted; an approval asks
    // nothing of you.
    let reviews = facts
        .reviews
        .iter()
        .filter(|r| !matches!(r.state, "DISMISSED" | "PENDING" | "APPROVED") && giver(r.author))
        .map(|r| r.submitted_at);
    let comments = facts
        .threads
        .iter()
        .filter(|t| t.id == CONVERSATION_THREAD)
        .flat_map(|t| &t.comments)
        .filter(|c| !c.by_bot && giver(&c.author))
        .map(|c| c.created_at.as_str());
    match reviews.chain(comments).filter_map(parse_rfc3339).max() {
        None => Feedback::None,
        Some(latest) if pushed > latest => Feedback::Rereview,
        Some(_) => Feedback::Commented,
    }
}

/// Whether `thread` waits on your answer: not resolved, and someone
/// else's comment (not a bot's) is newer than your latest answer, your own
/// comment or your reaction to any comment in it. `mine` is your own PR,
/// where every thread can need you; on someone else's only the threads
/// you've commented in can, as for reply triggers, and approving it, last
/// at `approved_at` (see [`approved_at`]), answers them all.
///
/// Someone else's comment counts from when you could see it, and yours from
/// when you wrote it: a reply you drafted before theirs came doesn't answer
/// it, whenever you submitted yours. Your reaction to a comment is never
/// from before you could see that, whatever time stands in for it.
#[must_use]
pub fn is_unanswered(thread: &Thread, me: &str, mine: bool, approved_at: Option<&str>) -> bool {
    let is_me = |login: &str| is_login(login, me);
    if thread.resolved {
        return false;
    }
    if !mine && !thread.comments.iter().any(|c| is_me(&c.author)) {
        return false;
    }
    let answered = thread
        .comments
        .iter()
        .filter(|c| is_me(&c.author))
        .map(|c| c.created_at.as_str())
        .chain(
            thread
                .comments
                .iter()
                .filter_map(|c| c.reacted_at.as_deref().map(|at| at.max(c.published()))),
        )
        .chain(approved_at.filter(|_| !mine))
        .max();
    match answered {
        Some(at) => others_spoke_after(&thread.comments, me, at),
        None => thread
            .comments
            .iter()
            .any(|c| !is_me(&c.author) && !c.by_bot),
    }
}

/// When you last approved the PR, for [`is_unanswered`]: your latest review
/// that still counts as an approval, which a dismissed one doesn't.
#[must_use]
pub fn approved_at<'a>(reviews: &[ReviewFact<'a>], me: &str) -> Option<&'a str> {
    reviews
        .iter()
        .filter(|r| r.state == "APPROVED" && is_login(r.author, me))
        .map(|r| r.submitted_at)
        .max()
}

/// Whether a comment in `comments` by someone else (not a bot) was
/// published after `at`: what [`is_unanswered`] asks of your latest answer.
/// So the exact time of your reaction to a comment counts only when this
/// holds from that comment's publishing; otherwise any time from then on
/// gives [`is_unanswered`] the same answer.
#[must_use]
pub fn others_spoke_after<'a>(
    comments: impl IntoIterator<Item = &'a Comment>,
    me: &str,
    at: &str,
) -> bool {
    comments
        .into_iter()
        .any(|c| !is_login(&c.author, me) && !c.by_bot && c.published() > at)
}

/// How many of `facts`' threads wait on your answer.
fn unanswered(facts: &StateFacts<'_>) -> u32 {
    let approved_at = approved_at(facts.reviews, facts.me);
    let count = facts
        .threads
        .iter()
        .filter(|thread| is_unanswered(thread, facts.me, facts.mine, approved_at))
        .count();
    // A poll fetches far fewer threads than that.
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Threads waiting on someone else's answer to you, for one person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Awaiting {
    pub login: String,
    pub threads: u32,
}

/// Unresolved threads where your latest comment has no answer yet, by who
/// it waits on, most threads first. On someone else's PR that's its
/// `author`; on your own (`author` `None`) it's whoever last spoke in the
/// thread before you, bots aside. They answer with a comment, or with a
/// reaction to one of yours, from your latest comment on.
#[must_use]
pub fn awaiting(threads: &[Thread], me: &str, author: Option<&str>) -> Vec<Awaiting> {
    let mut out: Vec<Awaiting> = Vec::new();
    for thread in threads {
        let Some(whom) = waiting_on(thread, me, author, true) else {
            continue;
        };
        match out.iter_mut().find(|a| is_login(&a.login, whom)) {
            Some(a) => a.threads += 1,
            None => out.push(Awaiting {
                login: whom.to_owned(),
                threads: 1,
            }),
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.threads));
    out
}

/// Your comments whose reactions could answer them: yours in the threads
/// [`awaiting`] would count if nobody had reacted. Only their reactions
/// need fetching to tell.
#[must_use]
pub fn reactions_wanted<'a>(threads: &'a [Thread], me: &str, author: Option<&str>) -> Vec<&'a str> {
    threads
        .iter()
        .filter(|thread| waiting_on(thread, me, author, false).is_some())
        .flat_map(|thread| &thread.comments)
        .filter(|c| is_login(&c.author, me))
        .map(|c| c.id.as_str())
        .collect()
}

/// Who `thread` waits on for an answer to you, as [`awaiting`] decides;
/// with `reactions` off, reactions don't count as answers.
fn waiting_on<'a>(
    thread: &'a Thread,
    me: &str,
    author: Option<&'a str>,
    reactions: bool,
) -> Option<&'a str> {
    if thread.resolved {
        return None;
    }
    let mine = |c: &&Comment| is_login(&c.author, me);
    let said = thread
        .comments
        .iter()
        .filter(mine)
        .map(|c| c.created_at.as_str())
        .max()?;
    let whom = match author {
        Some(author) => author,
        None => thread
            .comments
            .iter()
            .rev()
            .find(|c| !is_login(&c.author, me) && !c.by_bot)?
            .author
            .as_str(),
    };
    let replied = thread
        .comments
        .iter()
        .filter(|c| is_login(&c.author, whom))
        .map(|c| c.created_at.as_str());
    let reacted = thread
        .comments
        .iter()
        .filter(mine)
        .flat_map(|c| &c.reactions)
        .filter(|r| reactions && is_login(&r.login, whom))
        .map(|r| r.at.as_str());
    let mut answers = replied.chain(reacted);
    (!answers.any(|at| at >= said)).then_some(whom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pr::BodyState;
    use crate::pr::{CONVERSATION_THREAD, Comment, Placement, Reaction};

    fn comment(author: &str, at: &str) -> Comment {
        Comment {
            id: format!("{author}-{at}"),
            author: author.into(),
            body: String::new(),
            created_at: format!("2026-01-01T00:00:{at}Z"),
            url: None,
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        }
    }

    fn thread(comments: Vec<Comment>) -> Thread {
        Thread {
            id: "t".into(),
            path: None,
            line: None,
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments,
            first_id: None,
            complete: false,
        }
    }

    fn state(decision: Option<&str>, merge: Option<&str>, checks: Option<&str>) -> PrState {
        PrState::new(&StateFacts {
            review_decision: decision,
            merge_state: merge,
            checks,
            required_checks: None,
            threads: &[],
            reviews: &[],
            me: "me",
            mine: true,
            is_draft: false,
            author: "author",
            last_push: None,
            ignore: &[],
        })
    }

    fn count(threads: &[Thread], mine: bool) -> u32 {
        count_with(threads, &[], mine)
    }

    fn count_with(threads: &[Thread], reviews: &[ReviewFact<'_>], mine: bool) -> u32 {
        PrState::new(&StateFacts {
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            threads,
            reviews,
            me: "Me",
            mine,
            is_draft: false,
            author: "author",
            last_push: None,
            ignore: &[],
        })
        .unanswered
    }

    fn from_reviews(
        reviews: &[(&str, &str)],
        decision: Option<&str>,
        checks: Option<&str>,
    ) -> String {
        let reviews: Vec<ReviewFact<'_>> = reviews
            .iter()
            .map(|&(author, state)| ReviewFact {
                author,
                state,
                submitted_at: "",
            })
            .collect();
        PrState::new(&StateFacts {
            review_decision: decision,
            merge_state: None,
            checks,
            required_checks: None,
            threads: &[],
            reviews: &reviews,
            me: "me",
            mine: true,
            is_draft: false,
            author: "author",
            last_push: None,
            ignore: &[],
        })
        .status()
    }

    #[test]
    fn without_githubs_decision_each_reviewers_latest_word_counts() {
        // Changes requested by anyone outweigh approvals.
        let blocked = [("bob", "APPROVED"), ("carol", "CHANGES_REQUESTED")];
        assert_eq!(from_reviews(&blocked, None, None), "changes requested");
        // A reviewer's later approval replaces their change request, in any case.
        let turned = [("bob", "CHANGES_REQUESTED"), ("Bob", "APPROVED")];
        assert_eq!(from_reviews(&turned, None, None), "approved");
        assert_eq!(from_reviews(&turned, None, Some("SUCCESS")), "mergeable");
        assert_eq!(
            from_reviews(&turned, None, Some("FAILURE")),
            "approved · ci failing"
        );
        // Comments don't change a standing; a dismissal takes it back.
        let commented = [("bob", "APPROVED"), ("bob", "COMMENTED")];
        assert_eq!(from_reviews(&commented, None, None), "approved");
        let dismissed = [("bob", "CHANGES_REQUESTED"), ("bob", "DISMISSED")];
        assert_eq!(from_reviews(&dismissed, None, None), "—");
        assert_eq!(from_reviews(&[], None, None), "—");
        // GitHub's own word wins when it gives one.
        assert_eq!(from_reviews(&blocked, Some("REVIEW_REQUIRED"), None), "—");
        assert_eq!(from_reviews(&blocked, Some("APPROVED"), None), "approved");
    }

    #[test]
    fn approval_follows_github() {
        assert_eq!(
            state(Some("APPROVED"), Some("CLEAN"), None).status(),
            "mergeable"
        );
        assert_eq!(
            state(Some("APPROVED"), Some("UNSTABLE"), Some("FAILURE")).status(),
            "approved · ci failing"
        );
        assert_eq!(
            state(Some("APPROVED"), Some("BLOCKED"), Some("PENDING")).status(),
            "approved · ci pending"
        );
        // Without a merge state, passing checks make it mergeable; before
        // GitHub has worked it out, nothing does.
        assert_eq!(
            state(Some("APPROVED"), None, Some("SUCCESS")).status(),
            "mergeable"
        );
        assert_eq!(
            state(Some("APPROVED"), Some("UNKNOWN"), Some("SUCCESS")).status(),
            "approved"
        );
        assert_eq!(
            state(Some("CHANGES_REQUESTED"), Some("BLOCKED"), None).status(),
            "changes requested"
        );
        assert_eq!(state(Some("REVIEW_REQUIRED"), None, None).status(), "—");
        assert_eq!(state(None, None, None).urgency(), Urgency::Quiet);
    }

    #[test]
    fn mergeable_takes_no_draft_and_no_unfinished_checks() {
        let facts = StateFacts {
            review_decision: Some("APPROVED"),
            merge_state: Some("CLEAN"),
            checks: Some("SUCCESS"),
            required_checks: None,
            mine: true,
            is_draft: false,
            author: "me",
            me: "me",
            ignore: &[],
            last_push: None,
            reviews: &[],
            threads: &[],
        };
        assert_eq!(PrState::new(&facts).status(), "mergeable");
        for (merge_state, checks, is_draft, expected) in [
            (Some("CLEAN"), "SUCCESS", true, "approved"),
            (None, "SUCCESS", true, "approved"),
            // Polled apart, the checks can be newer than the merge state.
            (Some("CLEAN"), "PENDING", false, "approved · ci pending"),
            (Some("CLEAN"), "FAILURE", false, "approved · ci failing"),
        ] {
            let facts = StateFacts {
                merge_state,
                checks: Some(checks),
                is_draft,
                ..facts
            };
            assert_eq!(PrState::new(&facts).status(), expected);
        }
    }

    /// What an approved PR of yours comes to, a draft or not.
    fn approved(
        merge_state: &str,
        checks: &str,
        required_checks: Option<RequiredChecks>,
        is_draft: bool,
    ) -> (PrState, Merge) {
        let state = PrState::new(&StateFacts {
            review_decision: Some("APPROVED"),
            merge_state: Some(merge_state),
            checks: Some(checks),
            required_checks,
            threads: &[],
            reviews: &[],
            me: "me",
            mine: true,
            is_draft,
            author: "me",
            last_push: None,
            ignore: &[],
        });
        let merge = Merge::new(Some(merge_state), Some(checks), required_checks);
        (state, merge)
    }

    #[test]
    fn once_the_required_checks_pass_optional_ones_hold_nothing_up() {
        let held = Approval::Approved(Checks::Other);
        for (merge_state, approval, block) in [
            // As GitHub has it when only optional checks don't pass, or as it
            // was before they didn't.
            ("UNSTABLE", Approval::Mergeable, None),
            ("CLEAN", Approval::Mergeable, None),
            // They say nothing of what else holds it up.
            ("BLOCKED", held, Some(Block::Blocked)),
            ("BEHIND", held, Some(Block::Behind)),
            ("DIRTY", held, Some(Block::Conflicts)),
            ("UNKNOWN", held, None),
        ] {
            for (checks, optional_failing) in
                [("FAILURE", true), ("PENDING", false), ("SUCCESS", false)]
            {
                let required = Some(RequiredChecks::Passed { optional_failing });
                let what = format!("{merge_state}, {checks}");
                let (state, merge) = approved(merge_state, checks, required, false);
                assert_eq!(state.approval, approval, "{what}");
                assert_eq!(state.optional_failing, optional_failing, "{what}");
                assert_eq!(merge.ci, Checks::Other, "{what}");
                assert_eq!(merge.block, block, "{what}");
                assert_eq!(merge.optional_failing, optional_failing, "{what}");
                // No draft can be merged.
                let (draft, _) = approved(merge_state, checks, required, true);
                assert_eq!(draft.approval, held, "{what}");
            }
        }
    }

    #[test]
    fn required_checks_that_dont_pass_hold_it_up_and_with_none_known_all_do() {
        let (failing, pending) = (Checks::Failing, Checks::Pending);
        for (merge_state, checks, required, ci) in [
            // Whatever all of them come to.
            ("BLOCKED", "FAILURE", Some(RequiredChecks::Pending), pending),
            ("BLOCKED", "PENDING", Some(RequiredChecks::Failing), failing),
            // They're read after GitHub's word on merging.
            (
                "UNSTABLE",
                "SUCCESS",
                Some(RequiredChecks::Failing),
                failing,
            ),
            ("CLEAN", "FAILURE", Some(RequiredChecks::Pending), pending),
            // With none required, or none known to be, each counts.
            ("UNSTABLE", "FAILURE", None, failing),
            ("UNSTABLE", "PENDING", None, pending),
            ("CLEAN", "FAILURE", None, failing),
        ] {
            let what = format!("{merge_state}, {checks}, {required:?}");
            let (state, merge) = approved(merge_state, checks, required, false);
            assert_eq!(state.approval, Approval::Approved(ci), "{what}");
            let block = match ci {
                Checks::Failing => Block::CiFailing,
                _ => Block::CiPending,
            };
            assert_eq!((merge.ci, merge.block), (ci, Some(block)), "{what}");
            assert!(!state.optional_failing && !merge.optional_failing, "{what}");
        }
    }

    #[test]
    fn required_checks_are_stored_by_a_word_each() {
        for checks in [
            RequiredChecks::Failing,
            RequiredChecks::Pending,
            RequiredChecks::Passed {
                optional_failing: false,
            },
            RequiredChecks::Passed {
                optional_failing: true,
            },
        ] {
            assert_eq!(RequiredChecks::parse(checks.as_str()), Some(checks));
        }
        assert_eq!(RequiredChecks::parse("a later build's"), None);
    }

    #[test]
    fn a_thread_waits_on_you_until_you_comment_or_react() {
        // Nobody else spoke, or you answered last.
        assert_eq!(count(&[thread(vec![comment("me", "01")])], true), 0);
        assert_eq!(
            count(
                &[thread(vec![comment("bob", "01"), comment("me", "02")])],
                true
            ),
            0
        );
        // Bob spoke after you.
        let open = thread(vec![comment("me", "01"), comment("bob", "02")]);
        assert_eq!(count(std::slice::from_ref(&open), true), 1);

        // Your reaction answers, by the reaction's time...
        let mut reacted = open.clone();
        reacted.comments[1].reacted_at = Some("2026-01-01T00:00:03Z".into());
        assert_eq!(count(&[reacted.clone()], true), 0);
        // ...or when GitHub didn't say, the comment's.
        reacted.comments[1].reacted_at = Some(reacted.comments[1].created_at.clone());
        assert_eq!(count(&[reacted.clone()], true), 0);
        // A reaction to an older comment doesn't answer a newer one.
        let mut older = thread(vec![comment("bob", "01"), comment("carol", "05")]);
        older.comments[0].reacted_at = Some("2026-01-01T00:00:03Z".into());
        assert_eq!(count(&[older], true), 1);
    }

    /// `author`'s comment drafted at `at` in a review submitted at
    /// `published`.
    fn drafted(author: &str, at: &str, published: &str) -> Comment {
        Comment {
            published_at: Some(comment(author, published).created_at),
            ..comment(author, at)
        }
    }

    #[test]
    fn others_comments_count_from_when_you_could_see_them() {
        // Bob drafted his before you wrote yours, and submitted it after.
        let mut thread = thread(vec![drafted("bob", "01", "05"), comment("me", "03")]);
        for mine in [true, false] {
            assert_eq!(count(std::slice::from_ref(&thread), mine), 1, "{mine}");
        }
        // Submitted before, it was there for you to answer.
        thread.comments[0] = drafted("bob", "01", "02");
        assert_eq!(count(std::slice::from_ref(&thread), true), 0);

        // Your reaction to it answers it, though the comment's draft time
        // stands in for the reaction's.
        thread.comments[0] = drafted("bob", "01", "05");
        thread.comments[0].reacted_at = Some(thread.comments[0].created_at.clone());
        assert_eq!(count(std::slice::from_ref(&thread), true), 0);
        // It doesn't answer one published later.
        thread.comments.push(drafted("carol", "02", "06"));
        assert_eq!(count(&[thread], true), 1);
    }

    #[test]
    fn yours_answers_only_what_came_before_you_wrote_it() {
        // Bob replied while yours was a draft.
        let crossed = thread(vec![drafted("me", "01", "05"), comment("bob", "03")]);
        assert_eq!(count(&[crossed], true), 1);
        let after = thread(vec![comment("bob", "03"), drafted("me", "04", "05")]);
        assert_eq!(count(&[after], true), 0);
    }

    /// Who you wait on goes by when comments were written.
    #[test]
    fn awaiting_ignores_when_comments_were_published() {
        let crossed = thread(vec![drafted("bob", "01", "05"), comment("me", "03")]);
        assert_eq!(awaiting(&[crossed], "me", Some("bob")).len(), 1);
    }

    /// The dashboard marks threads with [`is_unanswered`] and the status
    /// line counts them, so a page that disagreed with its own badge
    /// would be the bug this guards.
    #[test]
    fn the_count_is_the_threads_the_predicate_picks() {
        let mut resolved = thread(vec![comment("bob", "01")]);
        resolved.resolved = true;
        let threads = [
            thread(vec![comment("me", "01"), comment("bob", "02")]),
            thread(vec![comment("bob", "01"), comment("me", "02")]),
            thread(vec![comment("bob", "01")]),
            thread(vec![comment("me", "01"), comment("bob", "04")]),
            resolved,
        ];
        let approval = [review("me", "APPROVED", "03")];
        for (mine, reviews, expected) in [
            (true, &[][..], 3),
            (true, &approval, 3),
            (false, &[], 2),
            (false, &approval, 1),
        ] {
            let at = approved_at(reviews, "Me");
            let picked = threads
                .iter()
                .filter(|t| is_unanswered(t, "Me", mine, at))
                .count();
            assert_eq!(picked, expected, "{mine}, {reviews:?}");
            assert_eq!(
                u32::try_from(picked).unwrap(),
                count_with(&threads, reviews, mine),
                "{mine}, {reviews:?}"
            );
        }
    }

    /// `author`'s review, left at the second `at` as [`comment`] has it.
    fn review<'a>(author: &'a str, state: &'a str, at: &str) -> ReviewFact<'a> {
        let submitted_at = match at {
            "01" => "2026-01-01T00:00:01Z",
            "03" => "2026-01-01T00:00:03Z",
            "05" => "2026-01-01T00:00:05Z",
            _ => panic!("no time for {at}"),
        };
        ReviewFact {
            author,
            state,
            submitted_at,
        }
    }

    #[test]
    fn your_approval_of_someones_pr_answers_what_came_before_it() {
        // Bob replied to you at :02, in a thread and in the conversation.
        let replied = thread(vec![comment("me", "01"), comment("bob", "02")]);
        let mut conversation = replied.clone();
        conversation.id = CONVERSATION_THREAD.into();
        let threads = [replied.clone(), conversation];
        let waits = |reviews: &[ReviewFact<'_>]| count_with(&threads, reviews, false);
        assert_eq!(waits(&[]), 2);
        assert_eq!(waits(&[review("ME", "APPROVED", "03")]), 0);
        // One before his reply says nothing of it, unless you approved again.
        let before = review("me", "APPROVED", "01");
        assert_eq!(waits(&[before]), 2);
        assert_eq!(waits(&[before, review("me", "APPROVED", "03")]), 0);

        // No other review of yours answers, nor someone else's approval.
        for (author, state) in [
            ("me", "COMMENTED"),
            ("me", "CHANGES_REQUESTED"),
            ("me", "DISMISSED"),
            ("me", "PENDING"),
            ("carol", "APPROVED"),
        ] {
            let other = review(author, state, "03");
            assert_eq!(waits(&[other]), 2, "{author} {state}");
        }
        // Nor does a later one take the approval's answer back.
        for state in ["COMMENTED", "CHANGES_REQUESTED"] {
            let then = [review("me", "APPROVED", "03"), review("me", state, "05")];
            assert_eq!(waits(&then), 0, "{state}");
        }
    }

    #[test]
    fn a_comment_after_your_approval_waits_on_you_unless_a_bots() {
        let approval = [review("me", "APPROVED", "03")];
        let mut later = thread(vec![
            comment("me", "01"),
            comment("bob", "02"),
            comment("bob", "04"),
        ]);
        assert_eq!(
            count_with(std::slice::from_ref(&later), &approval, false),
            1
        );
        later.comments[2].by_bot = true;
        assert_eq!(count_with(&[later], &approval, false), 0);
        // Threads you never joined still don't need you.
        let theirs = thread(vec![comment("bob", "04")]);
        assert_eq!(count_with(&[theirs], &approval, false), 0);
    }

    #[test]
    fn a_reply_drafted_before_your_approval_and_submitted_after_waits_on_you() {
        let approval = [review("me", "APPROVED", "03")];
        let submitted = |at: &str| thread(vec![comment("me", "01"), drafted("bob", "02", at)]);
        assert_eq!(count_with(&[submitted("04")], &approval, false), 1);
        assert_eq!(count_with(&[submitted("02")], &approval, false), 0);
    }

    #[test]
    fn on_your_own_pr_an_approval_answers_nothing() {
        let threads = [thread(vec![comment("me", "01"), comment("bob", "02")])];
        for author in ["me", "carol"] {
            let approval = [review(author, "APPROVED", "03")];
            assert_eq!(count_with(&threads, &approval, true), 1, "{author}");
        }
    }

    #[test]
    fn resolved_threads_and_bots_need_no_answer() {
        let mut resolved = thread(vec![comment("bob", "01")]);
        resolved.resolved = true;
        let mut bot = thread(vec![comment("codecov[bot]", "01")]);
        bot.comments[0].by_bot = true;
        assert_eq!(count(&[resolved, bot], true), 0);
    }

    #[test]
    fn on_others_prs_only_threads_you_joined_count() {
        let joined = thread(vec![comment("me", "01"), comment("bob", "02")]);
        let not_joined = thread(vec![comment("bob", "01")]);
        let mut conversation = thread(vec![comment("carol", "03")]);
        conversation.id = CONVERSATION_THREAD.into();
        assert_eq!(
            count(
                &[joined.clone(), not_joined.clone(), conversation.clone()],
                false
            ),
            1
        );
        assert_eq!(count(&[joined, not_joined, conversation], true), 3);
    }

    #[test]
    fn states_combine_and_shorten_to_fit() {
        let both = PrState {
            approval: Approval::Approved(Checks::Failing),
            unanswered: 2,
            mine: false,
            feedback: Feedback::None,
            optional_failing: false,
        };
        assert_eq!(both.status(), "approved · ci failing · 2 unanswered");
        assert_eq!(both.urgency(), Urgency::Act);
        assert_eq!(both.fitted(40), "approved · ci failing · 2 unanswered");
        assert_eq!(both.fitted(16), "approved · 2 new");
        assert_eq!(both.fitted(10), "2 new");
        let changes = PrState {
            approval: Approval::ChangesRequested,
            unanswered: 1,
            mine: false,
            feedback: Feedback::None,
            optional_failing: false,
        };
        assert_eq!(changes.status(), "changes requested · 1 unanswered");
        assert_eq!(changes.fitted(15), "changes · 1 new");
        let quiet = PrState {
            approval: Approval::None,
            unanswered: 0,
            mine: false,
            feedback: Feedback::None,
            optional_failing: false,
        };
        assert_eq!(quiet.fitted(10), "—");
        assert!(quiet.is_blank());
        assert!(
            PrState {
                mine: true,
                ..quiet
            }
            .is_blank()
        );
        assert!(!changes.is_blank());
        assert_eq!(
            PrState {
                approval: Approval::Mergeable,
                unanswered: 0,
                mine: false,
                feedback: Feedback::None,
                optional_failing: false,
            }
            .urgency(),
            Urgency::Good
        );
    }

    #[test]
    fn merge_says_why_an_approval_would_wait() {
        let block = |merge, checks| Merge::new(merge, checks, None).block;
        assert_eq!(block(Some("CLEAN"), Some("SUCCESS")), None);
        assert_eq!(
            block(Some("DIRTY"), Some("FAILURE")),
            Some(Block::Conflicts)
        );
        assert_eq!(
            block(Some("BLOCKED"), Some("FAILURE")),
            Some(Block::CiFailing)
        );
        assert_eq!(
            block(Some("UNSTABLE"), Some("SUCCESS")),
            Some(Block::CiFailing)
        );
        assert_eq!(
            block(Some("BLOCKED"), Some("PENDING")),
            Some(Block::CiPending)
        );
        assert_eq!(
            block(Some("UNSTABLE"), Some("PENDING")),
            Some(Block::CiPending)
        );
        assert_eq!(block(Some("BEHIND"), Some("SUCCESS")), Some(Block::Behind));
        assert_eq!(
            block(Some("BLOCKED"), Some("SUCCESS")),
            Some(Block::Blocked)
        );
        // CI is said whether or not anyone approved.
        assert_eq!(Merge::new(None, Some("ERROR"), None).ci, Checks::Failing);
    }

    fn reaction(login: &str, at: &str) -> Reaction {
        Reaction {
            login: login.into(),
            at: format!("2026-01-01T00:00:{at}Z"),
        }
    }

    #[test]
    fn your_comments_wait_on_the_author_until_they_answer() {
        let waits = |threads: &[Thread]| awaiting(threads, "Me", Some("alice"));
        // Your comment, then nothing from Alice; Bob's reply isn't hers.
        let asked = thread(vec![comment("me", "01"), comment("bob", "02")]);
        assert_eq!(
            waits(std::slice::from_ref(&asked)),
            [Awaiting {
                login: "alice".into(),
                threads: 1,
            }]
        );
        // She replied, or reacted to your comment.
        let replied = thread(vec![comment("me", "01"), comment("Alice", "02")]);
        let mut reacted = asked.clone();
        reacted.comments[0].reactions = vec![reaction("alice", "03")];
        assert!(waits(&[replied, reacted.clone()]).is_empty());
        // A reaction to Bob's comment, or from before your latest, doesn't.
        let mut elsewhere = asked.clone();
        elsewhere.comments[1].reactions = vec![reaction("alice", "03")];
        reacted.comments.push(comment("me", "04"));
        assert_eq!(waits(&[elsewhere, reacted])[0].threads, 2);
        // Resolved threads, and threads you're not in, wait on nobody.
        let mut resolved = asked.clone();
        resolved.resolved = true;
        let theirs = thread(vec![comment("bob", "01")]);
        assert!(waits(&[resolved, theirs]).is_empty());
    }

    #[test]
    fn only_your_comments_awaiting_an_answer_want_their_reactions() {
        let mut asked = thread(vec![comment("me", "01"), comment("me", "02")]);
        asked.id = "asked".into();
        let replied = thread(vec![comment("me", "01"), comment("alice", "02")]);
        let theirs = thread(vec![comment("bob", "01")]);
        // A reaction already fetched doesn't stop them being wanted again.
        let mut reacted = asked.clone();
        reacted.comments[1].reactions = vec![reaction("alice", "03")];
        let threads = [asked, replied, theirs, reacted];
        assert_eq!(
            reactions_wanted(&threads, "Me", Some("alice")),
            ["me-01", "me-02", "me-01", "me-02"]
        );
    }

    #[test]
    fn on_your_pr_your_replies_wait_on_whoever_you_answered() {
        let mut bot = comment("ci[bot]", "03");
        bot.by_bot = true;
        let threads = [
            thread(vec![comment("erin", "01"), comment("me", "02"), bot]),
            thread(vec![
                comment("frank", "01"),
                comment("erin", "02"),
                comment("me", "03"),
            ]),
            thread(vec![comment("frank", "01"), comment("me", "02")]),
            // Erin spoke last: that's yours to answer, not waiting.
            thread(vec![comment("me", "01"), comment("erin", "02")]),
            // Nobody to wait on.
            thread(vec![comment("me", "01")]),
        ];
        assert_eq!(
            awaiting(&threads, "me", None),
            [
                Awaiting {
                    login: "erin".into(),
                    threads: 2,
                },
                Awaiting {
                    login: "frank".into(),
                    threads: 1,
                },
            ]
        );
    }

    #[test]
    fn changes_requested_ask_you_to_act_only_on_your_own_prs() {
        let changes = |mine, unanswered| PrState {
            approval: Approval::ChangesRequested,
            unanswered,
            mine,
            feedback: Feedback::None,
            optional_failing: false,
        };
        assert_eq!(changes(true, 0).urgency(), Urgency::Act);
        assert_eq!(changes(false, 0).urgency(), Urgency::Quiet);
        // Unanswered comments ask you to act on anyone's.
        assert_eq!(changes(false, 1).urgency(), Urgency::Act);
        // As GitHub says it, or as the reviews do.
        for decision in [Some("CHANGES_REQUESTED"), None] {
            let reviews = [ReviewFact {
                author: "me",
                state: "CHANGES_REQUESTED",
                submitted_at: "",
            }];
            let owed = PrState::new(&StateFacts {
                review_decision: decision,
                merge_state: None,
                checks: None,
                required_checks: None,
                threads: &[],
                reviews: &reviews,
                me: "me",
                mine: false,
                is_draft: false,
                author: "author",
                last_push: None,
                ignore: &[],
            });
            assert_eq!(owed.status(), "changes requested");
            assert_eq!(owed.urgency(), Urgency::Quiet, "{decision:?}");
        }
    }

    /// Your PR's state as `facts` give it, with the conversation's
    /// `comments` as `(author, at)`, a bot's when its login ends `[bot]`.
    struct Fed<'a> {
        decision: Option<&'a str>,
        author: &'a str,
        reviews: Vec<(&'a str, &'a str, &'a str)>,
        comments: Vec<(&'a str, &'a str)>,
        last_push: Option<&'a str>,
        ignore: Vec<String>,
        mine: bool,
    }

    impl<'a> Fed<'a> {
        fn new(decision: Option<&'a str>) -> Self {
            Self {
                decision,
                author: "me",
                reviews: vec![],
                comments: vec![],
                last_push: Some("2026-01-01T10:00:00Z"),
                ignore: vec![],
                mine: true,
            }
        }

        fn review(mut self, author: &'a str, state: &'a str, at: &'a str) -> Self {
            self.reviews.push((author, state, at));
            self
        }

        fn comment(mut self, author: &'a str, at: &'a str) -> Self {
            self.comments.push((author, at));
            self
        }

        fn state(&self) -> PrState {
            let reviews: Vec<ReviewFact<'_>> = self
                .reviews
                .iter()
                .map(|&(author, state, submitted_at)| ReviewFact {
                    author,
                    state,
                    submitted_at,
                })
                .collect();
            let conversation = Thread {
                id: CONVERSATION_THREAD.into(),
                comments: self
                    .comments
                    .iter()
                    .map(|&(author, at)| Comment {
                        created_at: at.into(),
                        by_bot: author.ends_with("[bot]"),
                        ..comment(author, "00")
                    })
                    .collect(),
                ..thread(vec![])
            };
            PrState::new(&StateFacts {
                review_decision: self.decision,
                merge_state: None,
                checks: None,
                required_checks: None,
                threads: &[conversation],
                reviews: &reviews,
                me: "me",
                mine: self.mine,
                is_draft: false,
                author: self.author,
                last_push: self.last_push,
                ignore: &self.ignore,
            })
        }
    }

    #[test]
    fn only_someone_elses_feedback_counts_as_commented() {
        let quiet = Fed::new(Some("REVIEW_REQUIRED"))
            .review("me", "COMMENTED", "2026-01-01T11:00:00Z")
            .comment("ci[bot]", "2026-01-01T11:00:00Z")
            .review("them", "DISMISSED", "2026-01-01T11:00:00Z")
            .review("them", "PENDING", "");
        assert_eq!(quiet.state().feedback, Feedback::None);
        assert_eq!(quiet.state().status(), "—");
        assert_eq!(quiet.state().urgency(), Urgency::Quiet);

        let reviewed = quiet.review("them", "COMMENTED", "2026-01-01T11:00:00Z");
        let commented = reviewed.state();
        assert_eq!(commented.feedback, Feedback::Commented);
        assert!(commented.commented());
        assert_eq!(commented.status(), "commented");
        assert_eq!(commented.urgency(), Urgency::Act);
        // A comment in the conversation is feedback too, and a thread to
        // answer.
        let said = Fed::new(None).comment("them", "2026-01-01T11:00:00Z");
        assert_eq!(said.state().status(), "commented · 1 unanswered");
    }

    #[test]
    fn ignored_authors_are_not_feedback() {
        let mut fed = Fed::new(None).comment("Deploy-Robot", "2026-01-01T11:00:00Z");
        assert_eq!(fed.state().feedback, Feedback::Commented);
        fed.ignore = vec!["deploy-robot".into()];
        assert_eq!(fed.state().feedback, Feedback::None);
    }

    #[test]
    fn your_replies_on_a_pr_you_took_over_are_not_feedback() {
        // You pushed, then answered the reviewer on a PR "original" opened.
        let mut fed = Fed::new(None)
            .review("them", "COMMENTED", "2026-01-01T09:00:00Z")
            .review("me", "COMMENTED", "2026-01-01T11:00:00Z");
        fed.author = "original";
        let state = fed.state();
        assert!(state.needs_rereview());
        assert_eq!(state.status(), "needs re-review");
        assert_eq!(state.urgency(), Urgency::Quiet);
    }

    #[test]
    fn a_push_after_feedback_needs_rereview_instead() {
        let mut fed = Fed::new(None).review("them", "COMMENTED", "2026-01-01T11:00:00Z");
        // 12:30 in UTC: later than the review, though its clock reads 07:30.
        fed.last_push = Some("2026-01-01T07:30:00-05:00");
        assert_eq!(fed.state().feedback, Feedback::Rereview);
        // Pushed in the same second isn't after it.
        fed.last_push = Some("2026-01-01T11:00:00Z");
        assert_eq!(fed.state().feedback, Feedback::Commented);
        // Not knowing when you last pushed says nothing.
        fed.last_push = None;
        assert_eq!(fed.state().feedback, Feedback::None);
        assert_eq!(fed.state().status(), "—");
    }

    #[test]
    fn changes_requested_then_pushed_needs_rereview_too() {
        let fed = Fed::new(Some("CHANGES_REQUESTED")).review(
            "them",
            "CHANGES_REQUESTED",
            "2026-01-01T09:00:00Z",
        );
        let pushed = fed.state();
        assert_eq!(pushed.approval, Approval::ChangesRequested);
        assert!(pushed.needs_rereview());
        assert_eq!(pushed.status(), "changes requested · needs re-review");
        assert_eq!(pushed.fitted(19), "changes · re-review");
        assert_eq!(pushed.fitted(18), "re-review");
        assert_eq!(pushed.urgency(), Urgency::Quiet);

        // Their review after the push hands it back to you.
        let answered = fed
            .review("them", "COMMENTED", "2026-01-01T12:00:00Z")
            .state();
        assert_eq!(answered.feedback, Feedback::Commented);
        assert!(!answered.commented());
        assert_eq!(answered.status(), "changes requested");
        assert_eq!(answered.urgency(), Urgency::Act);
    }

    #[test]
    fn an_approval_that_doesnt_settle_the_pr_is_not_feedback() {
        // The first of two required approvals, after your last push.
        let state = Fed::new(Some("REVIEW_REQUIRED"))
            .review("them", "APPROVED", "2026-01-01T11:00:00Z")
            .state();
        assert_eq!(state.feedback, Feedback::None);
        assert_eq!(state.status(), "—");
        assert_eq!(state.urgency(), Urgency::Quiet);
    }

    #[test]
    fn an_approval_is_not_reopened_by_a_push() {
        let state = Fed::new(Some("APPROVED"))
            .review("them", "APPROVED", "2026-01-01T09:00:00Z")
            .state();
        assert_eq!(state.feedback, Feedback::None);
        assert_eq!(state.status(), "approved");
    }

    #[test]
    fn feedback_is_only_worked_out_on_your_own_prs() {
        let mut fed = Fed::new(None).comment("them", "2026-01-01T11:00:00Z");
        fed.mine = false;
        assert_eq!(fed.state().feedback, Feedback::None);
        assert_eq!(fed.state().urgency(), Urgency::Quiet);
    }
}
