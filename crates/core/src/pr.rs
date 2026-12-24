//! A point-in-time view of a pull request, as fetched from GitHub.

use std::fmt;

use color_eyre::eyre::{Result, eyre};

use crate::{repo::RepoName, run::Side, stack::GitHubStack, state::RequiredChecks};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PrKey {
    pub repo: RepoName,
    /// GitHub PR numbers are GraphQL `Int`s, which are 32-bit.
    pub number: u32,
}

impl PrKey {
    /// The PR's page on github.com. Logs identify PRs by this so the link
    /// is clickable in a terminal.
    #[must_use]
    pub fn url(&self) -> String {
        format!("https://github.com/{}/pull/{}", self.repo, self.number)
    }

    /// Parses a PR page URL as [`PrKey::url`] writes it. Anything after
    /// the number, such as `/files` or a `#fragment`, is ignored.
    pub fn parse_url(url: &str) -> Result<Self> {
        let parsed = url.strip_prefix("https://github.com/").and_then(|rest| {
            let mut parts = rest.split('/');
            let (owner, name) = (parts.next()?, parts.next()?);
            (parts.next()? == "pull").then_some(())?;
            let number = parts.next()?;
            let number = number.split(['#', '?']).next()?.parse().ok()?;
            Some((RepoName::parse(&format!("{owner}/{name}")).ok()?, number))
        });
        let (repo, number) = parsed.ok_or_else(|| {
            eyre!("`{url}` is not a pull request URL like https://github.com/owner/name/pull/123")
        })?;
        Ok(Self { repo, number })
    }
}

/// The longest reference [`PrKey::parse_ref`] reads, in bytes.
const MAX_REF: usize = 512;

/// Why [`PrKey::parse_ref`] refused its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadRef {
    /// Empty, too long, or with whitespace or control characters inside.
    Unreadable,
    /// A URL that isn't on github.com over https, or has userinfo or a port.
    OtherHost,
    /// Neither a github.com pull request URL nor `owner/repo#N`.
    NotPullRequest,
    /// The owner or repository isn't a GitHub name.
    BadName,
    /// The number isn't a positive decimal that fits GraphQL's `Int`.
    BadNumber,
}

impl fmt::Display for BadRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreadable => "empty, too long, or has whitespace or control characters",
            Self::OtherHost => "not a github.com pull request over https",
            Self::NotPullRequest => "not a pull request URL or owner/repo#N",
            Self::BadName => "not a GitHub owner and repository name",
            Self::BadNumber => "not a pull request number",
        })
    }
}

impl std::error::Error for BadRef {}

/// Whether `owner` is a GitHub login: letters, digits and `-`, 1 to 39
/// of them, not starting with `-`; or an enterprise managed user's, within
/// the same length: such a name, then one `_` and the enterprise's
/// shortcode, letters and digits. GitHub never makes a managed user's name
/// with two `-` together. It doesn't say whether one may come right before
/// the `_`, so that's taken, as one at the end of any other login is. The
/// shortcode's length isn't checked: a made-up login is just one GitHub
/// doesn't find.
/// <https://docs.github.com/en/enterprise-cloud@latest/admin/managing-iam/iam-configuration-reference/username-considerations-for-external-authentication>
pub(crate) fn is_owner(owner: &str) -> bool {
    let alphanumeric = |text: &str| text.bytes().all(|b| b.is_ascii_alphanumeric());
    let (name, managed) = match owner.split_once('_') {
        Some((name, shortcode)) => (
            name,
            !name.contains("--") && !shortcode.is_empty() && alphanumeric(shortcode),
        ),
        None => (owner, true),
    };
    managed
        && owner.len() <= 39
        && !name.is_empty()
        && !name.starts_with('-')
        && name.split('-').all(alphanumeric)
}

/// Whether `name` is a GitHub repository name: letters, digits, `-`, `_`
/// and `.`, 1 to 100 of them, and not `.` or `..`.
pub(crate) fn is_repo_name(name: &str) -> bool {
    (1..=100).contains(&name.len())
        && !matches!(name, "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// A positive decimal that fits GraphQL's `Int`, digits only.
fn pr_number(number: &str) -> Result<u32, BadRef> {
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(BadRef::BadNumber);
    }
    match number.parse::<i32>() {
        Ok(n) if n > 0 => Ok(n.unsigned_abs()),
        _ => Err(BadRef::BadNumber),
    }
}

impl PrKey {
    /// Reads a PR the user typed or pasted, which is untrusted: a
    /// `https://github.com/<owner>/<repo>/pull/<n>` URL, with anything
    /// after the number as `/…`, `?…` or `#…`, or `<owner>/<repo>#<n>`.
    /// The host must be exactly `github.com` (ASCII case-insensitive, no
    /// userinfo or port) and nothing is percent-decoded. The owner and
    /// repository are held to GitHub's own charsets, stricter than
    /// [`RepoName::parse`], since they end up in mirror paths and git URLs.
    pub fn parse_ref(input: &str) -> Result<Self, BadRef> {
        let input = input.trim();
        if input.is_empty()
            || input.len() > MAX_REF
            || input.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(BadRef::Unreadable);
        }
        let (owner, name, number) = if let Some((scheme, rest)) = input.split_once("://") {
            if !scheme.eq_ignore_ascii_case("https") {
                return Err(BadRef::OtherHost);
            }
            let (authority, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
            if !authority.eq_ignore_ascii_case("github.com") {
                return Err(BadRef::OtherHost);
            }
            let path = path.split(['?', '#']).next().unwrap_or_default();
            let mut parts = path.strip_prefix('/').unwrap_or_default().split('/');
            match (parts.next(), parts.next(), parts.next(), parts.next()) {
                (Some(owner), Some(name), Some("pull"), Some(number)) => (owner, name, number),
                _ => return Err(BadRef::NotPullRequest),
            }
        } else {
            let (repo, number) = input.split_once('#').ok_or(BadRef::NotPullRequest)?;
            let (owner, name) = repo.split_once('/').ok_or(BadRef::NotPullRequest)?;
            (owner, name, number)
        };
        if !is_owner(owner) || !is_repo_name(name) {
            return Err(BadRef::BadName);
        }
        Ok(Self {
            repo: RepoName::new(owner, name),
            number: pr_number(number)?,
        })
    }
}

impl fmt::Display for PrKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repo, self.number)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about the PR"
)]
pub struct PrSnapshot {
    pub key: PrKey,
    pub title: String,
    /// The PR description, as written.
    pub body: String,
    pub url: String,
    pub author: String,
    pub head_sha: String,
    pub base_sha: String,
    pub is_draft: bool,
    /// Review is requested from the current user. GitHub fills this for
    /// direct requests; the poller adds team requests that pass the config's
    /// team filter.
    pub review_requested: bool,
    /// Teams whose review is requested, whether or not you're a member.
    pub requested_teams: Vec<TeamRef>,
    /// Review requests made and withdrawn, among the newest GitHub returned,
    /// oldest first. A request a review satisfied leaves no withdrawal.
    pub request_events: Vec<RequestEvent>,
    /// When a request to you that wasn't withdrawn was last made, through
    /// you or a team of yours the config allows; the poller fills it from
    /// [`PrSnapshot::asked_at`].
    pub asked_at: Option<String>,
    /// `auto_review_authors` lets the PR's author through for its profile,
    /// whether or not you're asked; the poller fills it, keeping the stored
    /// value while that's unknown.
    pub listed_author: bool,
    pub reviews: Vec<Review>,
    /// Inline review threads, plus the PR conversation as a thread with id
    /// [`CONVERSATION_THREAD`].
    pub threads: Vec<Thread>,
    /// GitHub listed every review thread the PR has, so a stored one that
    /// `threads` doesn't list was deleted. False unless that's known, as
    /// [`Thread::complete`].
    pub threads_complete: bool,
    /// Changed file paths; only fetched when path-scoped config needs them.
    pub files: Option<Vec<String>>,
    /// GitHub's `reviewDecision`: `APPROVED`, `CHANGES_REQUESTED` or
    /// `REVIEW_REQUIRED`; `None` when no review is required.
    pub review_decision: Option<String>,
    /// GitHub's `mergeStateStatus`, e.g. `CLEAN`, `BLOCKED`, `UNSTABLE`.
    pub merge_state: Option<String>,
    /// The head commit's combined checks: `SUCCESS`, `PENDING`, `FAILURE`…
    pub checks: Option<String>,
    /// What its required checks say, those that haven't reported included.
    /// `None` when none is required, when it isn't known which are, or when
    /// it wasn't asked, as `checks` pass and `merge_state` doesn't say that
    /// one may be missing.
    pub required_checks: Option<RequiredChecks>,
    /// The head branch's name, and the base branch's. `None` if GitHub
    /// didn't say.
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    /// GitHub's stack this PR is in, `None` when it isn't in one or GitHub
    /// didn't say.
    pub stack: Option<GitHubStack>,
    /// How many commits the PR has; `None` if GitHub didn't say.
    pub commits: Option<u32>,
    /// When GitHub last saw activity on the PR, as it writes timestamps.
    /// `None` if it didn't say.
    pub updated_at: Option<String>,
    /// Your own review, pending on GitHub, if you have one.
    pub in_progress: Option<InProgressReview>,
    /// When the head branch last changed, in UTC as [`crate::clock::rfc3339`]
    /// writes it: its head commit's date, or a later force push. `None` if
    /// GitHub didn't say.
    pub last_push: Option<String>,
}

/// Your review of a PR that's pending on GitHub: begun there and not yet
/// submitted, which only you can see. GitHub takes one per person per PR.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InProgressReview {
    /// Its node id.
    pub id: String,
    pub comments: Vec<InProgressComment>,
}

/// A comment in your [`InProgressReview`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InProgressComment {
    /// Its node id, which the PR's threads have it by too.
    pub id: String,
    pub path: String,
    /// Its lines on the PR's head, or, `outdated`, on the commit it was
    /// left on.
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    /// It's no longer on the PR's head.
    #[serde(default)]
    pub outdated: bool,
    pub body: String,
}

/// A review request made or withdrawn, from the PR's timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestEvent {
    /// When, as GitHub writes timestamps.
    pub at: String,
    pub reviewer: RequestedReviewer,
    /// The request was withdrawn rather than made.
    pub removed: bool,
}

/// Who a [`RequestEvent`] asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestedReviewer {
    User(String),
    Team(TeamRef),
}

/// A GitHub team, lowercased.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TeamRef {
    pub org: String,
    pub slug: String,
}

impl TeamRef {
    #[must_use]
    pub fn new(org: &str, slug: &str) -> Self {
        Self {
            org: org.to_ascii_lowercase(),
            slug: slug.to_ascii_lowercase(),
        }
    }
}

impl fmt::Display for TeamRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.org, self.slug)
    }
}

/// Thread id for a PR's top-level conversation comments.
pub const CONVERSATION_THREAD: &str = "conversation";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub id: String,
    pub author: String,
    pub state: ReviewState,
    pub body: String,
    pub submitted_at: String,
    /// The commit it was left on, if GitHub said.
    pub commit: Option<String>,
    /// Left by a bot account, which never counts as a reviewer.
    pub by_bot: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
    Pending,
}

impl ReviewState {
    /// GitHub's name for the state.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "APPROVED",
            Self::ChangesRequested => "CHANGES_REQUESTED",
            Self::Commented => "COMMENTED",
            Self::Dismissed => "DISMISSED",
            Self::Pending => "PENDING",
        }
    }
}

/// How a refresh last found a PR not open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedAs {
    Merged,
    Closed,
    /// Not visible with your token, or deleted.
    Gone,
}

impl ClosedAs {
    /// The name the store keeps.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Gone => "gone",
        }
    }

    /// Reads a stored name back; an unknown one is an error.
    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "merged" => Ok(Self::Merged),
            "closed" => Ok(Self::Closed),
            "gone" => Ok(Self::Gone),
            _ => Err(eyre!("`{text}` isn't a closed-as value")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thread {
    pub id: String,
    pub path: Option<String>,
    /// Its last line on [`Placement::head`]; `None` once it's outdated.
    pub line: Option<u32>,
    pub resolved: bool,
    /// The lines GitHub shows it against, as a unified diff fragment:
    /// its first comment's `diffHunk`. `None` for the conversation, which
    /// is on no lines.
    pub diff_hunk: Option<String>,
    /// Where on the diff it sits beyond `line`. The conversation's is empty.
    pub place: Placement,
    /// Oldest first, without those deleted on GitHub.
    pub comments: Vec<Comment>,
    /// Its first comment's id when that was deleted on GitHub, so
    /// `comments` leaves it out; `None` when `comments`' first is its
    /// first. See [`Thread::first_comment_id`].
    pub first_id: Option<String>,
    /// GitHub listed every comment it has, so a stored comment of it
    /// that `comments` doesn't list was deleted. False unless that's
    /// known: an answer cut short or that came with an error, or one
    /// that didn't say, proves nothing.
    pub complete: bool,
}

/// Where an inline review thread sits, as GitHub placed it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Placement {
    /// The first line of a multi-line thread, on `head`.
    pub start_line: Option<u32>,
    pub side: Option<Side>,
    /// The PR head the thread's `line` and `start_line` are lines of: the
    /// head when it was fetched.
    pub head: Option<String>,
    /// Newer commits changed its lines, so it has no `line` on `head`.
    pub outdated: bool,
    /// Its lines in `original_commit`, where it was left.
    pub original_start_line: Option<u32>,
    pub original_line: Option<u32>,
    pub original_commit: Option<String>,
}

impl Thread {
    /// The id of the comment that started it, deleted or not.
    #[must_use]
    pub fn first_comment_id(&self) -> Option<&str> {
        self.first_id
            .as_deref()
            .or_else(|| self.comments.first().map(|c| c.id.as_str()))
    }

    /// Whether this thread already speaks to `lines` of `path` on `side`,
    /// all lines of `head`: it's on at least one of them, and still open.
    /// Resolved threads don't count, nor do ones whose lines on `head`
    /// aren't known; see [`Placement::lines_at`].
    #[must_use]
    pub fn overlaps(&self, path: &str, side: Side, (start, end): (u32, u32), head: &str) -> bool {
        if self.resolved || self.comments.is_empty() || self.path.as_deref() != Some(path) {
            return false;
        }
        self.place
            .lines_at(self.line, head)
            .is_some_and(|(s, first, last)| s == side && first <= end && start <= last)
    }
}

impl Placement {
    /// Its side and first and last lines on `head`: GitHub's `line` (the
    /// thread's) and `start_line` when `head` is the PR head they were
    /// fetched for and the thread isn't outdated, else its original lines
    /// when `head` is the commit it was left on. `None` otherwise, since
    /// lines of another commit may not be the same lines, and for a thread
    /// on a whole file.
    #[must_use]
    pub fn lines_at(&self, line: Option<u32>, head: &str) -> Option<(Side, u32, u32)> {
        let (start, end) = match (line, self.original_line) {
            (Some(line), _) if !self.outdated && self.head.as_deref() == Some(head) => {
                (self.start_line, line)
            }
            (_, Some(line)) if self.original_commit.as_deref() == Some(head) => {
                (self.original_start_line, line)
            }
            _ => return None,
        };
        let side = self.side.unwrap_or(Side::Right);
        Some((side, start.unwrap_or(end).min(end), end))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub id: String,
    pub author: String,
    pub body: String,
    /// When it was written: for one in a review, when it was drafted, which
    /// can be before anyone else could see it.
    pub created_at: String,
    /// When others could first see it, as GitHub's `publishedAt` said: for
    /// one in a review, when that was submitted. See [`Self::published`].
    pub published_at: Option<String>,
    /// Its page on GitHub, when GitHub gave one.
    pub url: Option<String>,
    /// Left by a bot account, which never needs an answer.
    pub by_bot: bool,
    /// When you reacted to it with an emoji, which counts as answering it.
    /// The comment's own time stands in if GitHub didn't give the
    /// reaction's.
    pub reacted_at: Option<String>,
    /// Everyone's latest reaction to it, one per login, among the newest
    /// GitHub returned. The PR author's reaction to your comment answers
    /// it, as yours answers theirs.
    pub reactions: Vec<Reaction>,
    /// When it was last edited, as GitHub's `lastEditedAt` last said;
    /// `None` if never.
    pub edited_at: Option<String>,
    /// Whether `body` is its latest version, as the store has it. A
    /// snapshot's are current.
    pub body_state: BodyState,
}

impl Comment {
    /// When others could first see it: when it was written, if GitHub
    /// hasn't said.
    #[must_use]
    pub fn published(&self) -> &str {
        self.published_at.as_deref().unwrap_or(&self.created_at)
    }
}

/// What GitHub answered for one comment's body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyFetch {
    /// Its body, as of its `lastEditedAt` (`None` if never edited).
    Body {
        body: String,
        edited_at: Option<String>,
    },
    /// No such comment: deleted, or in a repo the token can't see.
    NotFound,
    /// Any other error, with GitHub's message.
    Failed(String),
}

/// What GitHub answered for a review thread's hunk, asked of one of its
/// comments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkFetch {
    /// Its `diffHunk`.
    Hunk(String),
    /// No such comment.
    NotFound,
    /// Any other error, with GitHub's message; also a comment that isn't
    /// a review comment, which has no hunk.
    Failed(String),
}

/// How a stored comment's body stands against its latest version, its
/// last edit or else its creation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BodyState {
    /// The latest version.
    #[default]
    Current,
    /// An earlier version: it was edited since.
    Old,
    /// None was fetched; `body` is empty.
    Missing,
}

/// Someone's emoji reaction to a comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reaction {
    pub login: String,
    /// The comment's own time stands in if GitHub didn't give one.
    pub at: String,
}

impl PrSnapshot {
    #[must_use]
    pub fn is_authored_by(&self, login: &str) -> bool {
        is_login(&self.author, login)
    }

    /// Whether `login` reviews this PR: their review is requested, or
    /// they've left one in any state. Submitting a review clears the
    /// request, and a push can dismiss the review, so neither alone would
    /// do. Triggers and the reviews you owe share this rule; you also owe
    /// one whose request a teammate's review cleared, which triggers
    /// nothing (see [`request_cleared`](crate::reviewers::request_cleared)).
    #[must_use]
    pub fn is_reviewer(&self, login: &str) -> bool {
        self.review_requested || self.reviews.iter().any(|r| is_login(&r.author, login))
    }

    /// When a request to `me` was last made and not withdrawn, directly or
    /// through a team `mine` accepts. Each reviewer's latest event decides
    /// whether their request stands; the newest standing one's time wins.
    /// GitHub drops a request a review satisfies without an event, so this
    /// still holds after you've reviewed.
    #[must_use]
    pub fn asked_at(&self, me: &str, mine: impl Fn(&TeamRef) -> bool) -> Option<String> {
        let mut latest: Vec<(&RequestedReviewer, &RequestEvent)> = Vec::new();
        for event in &self.request_events {
            let ours = match &event.reviewer {
                RequestedReviewer::User(login) => is_login(login, me),
                RequestedReviewer::Team(team) => mine(team),
            };
            if !ours {
                continue;
            }
            match latest.iter_mut().find(|(who, _)| **who == event.reviewer) {
                Some(slot) if event.at >= slot.1.at => slot.1 = event,
                Some(_) => {}
                None => latest.push((&event.reviewer, event)),
            }
        }
        latest
            .into_iter()
            .filter(|(_, event)| !event.removed)
            .map(|(_, event)| event.at.clone())
            .max()
    }
}

/// Whether `login` and `other` name the same GitHub account: logins
/// ignore case, ASCII only. The store's queries compare logins in SQL with
/// `lower()`, which is the same rule; keep them in step.
#[must_use]
pub fn is_login(login: &str, other: &str) -> bool {
    login.eq_ignore_ascii_case(other)
}

/// `login` without a trailing `[bot]`, ignoring case: GraphQL names a
/// GitHub App `dependabot` where REST and the web say `dependabot[bot]`.
#[must_use]
pub fn without_bot_suffix(login: &str) -> &str {
    const SUFFIX: &str = "[bot]";
    let cut = login.len().saturating_sub(SUFFIX.len());
    match login.get(cut..) {
        Some(tail) if tail.eq_ignore_ascii_case(SUFFIX) => &login[..cut],
        _ => login,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_as_round_trips_and_refuses_unknown_names() {
        for how in [ClosedAs::Merged, ClosedAs::Closed, ClosedAs::Gone] {
            assert_eq!(ClosedAs::parse(how.as_str()).unwrap(), how);
        }
        assert!(ClosedAs::parse("open").is_err());
        assert!(ClosedAs::parse("").is_err());
        assert!(ClosedAs::parse("Merged").is_err());
    }

    #[test]
    fn urls_parse_back_to_keys() {
        let key = PrKey {
            repo: RepoName::new("org", "repo"),
            number: 7,
        };
        assert_eq!(PrKey::parse_url(&key.url()).unwrap(), key);
        assert_eq!(
            PrKey::parse_url("https://github.com/Org/Repo/pull/7/files#diff").unwrap(),
            key
        );
        for bad in [
            "https://github.com/org/repo/issues/7",
            "https://github.com/org/repo/pull/x",
            "https://example.com/org/repo/pull/7",
            "org/repo#7",
        ] {
            assert!(PrKey::parse_url(bad).is_err(), "{bad}");
        }
    }

    fn event(at: &str, reviewer: RequestedReviewer, removed: bool) -> RequestEvent {
        RequestEvent {
            at: at.into(),
            reviewer,
            removed,
        }
    }

    fn user(login: &str) -> RequestedReviewer {
        RequestedReviewer::User(login.into())
    }

    fn team(slug: &str) -> RequestedReviewer {
        RequestedReviewer::Team(TeamRef::new("org", slug))
    }

    fn asked(events: Vec<RequestEvent>, mine: &[&str]) -> Option<String> {
        let mut snap = bare();
        snap.request_events = events;
        snap.asked_at("Me", |t| t.org == "org" && mine.contains(&t.slug.as_str()))
    }

    fn bare() -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: PrKey {
                repo: RepoName::new("org", "repo"),
                number: 1,
            },
            title: String::new(),
            body: String::new(),
            url: String::new(),
            author: "al".into(),
            head_sha: "h".into(),
            base_sha: "b".into(),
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
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            updated_at: None,
            in_progress: None,
            last_push: None,
            threads_complete: false,
            listed_author: false,
        }
    }

    #[test]
    fn a_direct_request_is_asked_when_it_was_made() {
        let got = asked(vec![event("2026-01-01T00:00:00Z", user("me"), false)], &[]);
        assert_eq!(got.as_deref(), Some("2026-01-01T00:00:00Z"));
        // Someone else's request isn't yours.
        assert_eq!(
            asked(vec![event("2026-01-01T00:00:00Z", user("bob"), false)], &[]),
            None
        );
    }

    #[test]
    fn a_team_request_counts_only_for_teams_that_are_mine() {
        let events = vec![event("2026-01-01T00:00:00Z", team("backend"), false)];
        assert!(asked(events.clone(), &["backend"]).is_some());
        assert_eq!(asked(events, &["frontend"]), None);
    }

    #[test]
    fn a_withdrawn_request_isnt_asked_until_it_is_made_again() {
        let made = event("2026-01-01T00:00:00Z", user("me"), false);
        let withdrawn = event("2026-01-02T00:00:00Z", user("me"), true);
        assert_eq!(asked(vec![made.clone(), withdrawn.clone()], &[]), None);
        let again = event("2026-01-03T00:00:00Z", user("me"), false);
        assert_eq!(
            asked(vec![made, withdrawn, again], &[]).as_deref(),
            Some("2026-01-03T00:00:00Z")
        );
    }

    #[test]
    fn the_newest_standing_request_of_several_is_asked() {
        let events = vec![
            event("2026-01-01T00:00:00Z", team("backend"), false),
            event("2026-01-03T00:00:00Z", user("me"), false),
            // Withdrawn after: it no longer counts, whatever its time.
            event("2026-01-04T00:00:00Z", team("backend"), true),
            event("2026-01-02T00:00:00Z", team("infra"), false),
        ];
        assert_eq!(
            asked(events, &["backend", "infra"]).as_deref(),
            Some("2026-01-03T00:00:00Z")
        );
    }

    fn thread(path: &str, line: Option<u32>, place: Placement) -> Thread {
        Thread {
            id: "t".into(),
            path: Some(path.into()),
            line,
            resolved: false,
            diff_hunk: None,
            place,
            comments: vec![Comment {
                id: "c".into(),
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
        }
    }

    /// On the head it was fetched at, `start..=line` on the new side.
    fn current(start: Option<u32>) -> Placement {
        Placement {
            start_line: start,
            side: Some(Side::Right),
            head: Some("h2".into()),
            ..Placement::default()
        }
    }

    #[test]
    fn a_thread_overlaps_lines_it_shares_on_the_same_file_and_side() {
        let on = |t: &Thread, lines| t.overlaps("src/a.rs", Side::Right, lines, "h2");
        let single = thread("src/a.rs", Some(5), current(None));
        assert!(on(&single, (5, 5)));
        assert!(on(&single, (3, 5)));
        assert!(on(&single, (5, 9)));
        assert!(!on(&single, (6, 9)));
        assert!(!on(&single, (1, 4)));

        let range = thread("src/a.rs", Some(8), current(Some(4)));
        assert!(on(&range, (1, 4)));
        assert!(on(&range, (8, 12)));
        assert!(on(&range, (6, 6)));
        assert!(!on(&range, (9, 12)));
        assert!(!on(&range, (1, 3)));

        // Another file, or the other side of the same file.
        assert!(!range.overlaps("src/b.rs", Side::Right, (4, 8), "h2"));
        assert!(!range.overlaps("src/a.rs", Side::Left, (4, 8), "h2"));
        // No side from GitHub is the new file's.
        let sideless = thread(
            "src/a.rs",
            Some(5),
            Placement {
                side: None,
                ..current(None)
            },
        );
        assert!(on(&sideless, (5, 5)));
    }

    #[test]
    fn resolved_threads_and_empty_ones_dont_overlap() {
        let mut resolved = thread("src/a.rs", Some(5), current(None));
        resolved.resolved = true;
        assert!(!resolved.overlaps("src/a.rs", Side::Right, (5, 5), "h2"));
        let mut empty = thread("src/a.rs", Some(5), current(None));
        empty.comments.clear();
        assert!(!empty.overlaps("src/a.rs", Side::Right, (5, 5), "h2"));
    }

    #[test]
    fn lines_count_only_on_the_commit_they_are_lines_of() {
        let on = |t: &Thread, head| t.overlaps("src/a.rs", Side::Right, (5, 5), head);
        // Fetched for another head: its line there may not be line 5 here.
        let fresh = thread("src/a.rs", Some(5), current(None));
        assert!(!on(&fresh, "h1"));
        // Never fetched with a head, as rows from before it was recorded.
        assert!(!on(
            &thread("src/a.rs", Some(5), Placement::default()),
            "h2"
        ));

        // Outdated: its original lines hold only on the commit it was left
        // on, and its stale `line` never counts.
        let outdated = thread(
            "src/a.rs",
            None,
            Placement {
                side: Some(Side::Right),
                head: Some("h2".into()),
                outdated: true,
                original_start_line: Some(4),
                original_line: Some(6),
                original_commit: Some("h1".into()),
                ..Placement::default()
            },
        );
        assert!(on(&outdated, "h1"));
        assert!(!on(&outdated, "h2"));
        let mut stale_line = outdated.clone();
        stale_line.line = Some(5);
        assert!(!on(&stale_line, "h2"));
        // A thread on the whole file has no lines.
        assert!(!on(&thread("src/a.rs", None, current(None)), "h2"));
    }

    #[test]
    fn by_url_parses_urls_and_short_refs() {
        let want = PrKey {
            repo: RepoName::new("org", "repo"),
            number: 7,
        };
        for input in [
            "https://github.com/org/repo/pull/7",
            "https://github.com/org/repo/pull/7/files",
            "https://github.com/org/repo/pull/7?x=1",
            "https://github.com/org/repo/pull/7#issuecomment-1",
            "https://github.com/org/repo/pull/7/",
            "https://GitHub.com/Org/Repo/pull/7",
            "HTTPS://github.com/org/repo/pull/7",
            "  https://github.com/org/repo/pull/7\n",
            "org/repo#7",
            "Org/Repo#7",
            "\torg/repo#007 ",
        ] {
            assert_eq!(PrKey::parse_ref(input), Ok(want.clone()), "{input:?}");
        }
        // Enterprise managed users' logins, and the setup user's.
        for owner in [
            "jane_acme",
            "Mona-The-Cat_ACME",
            "fabrikam_admin",
            "j_2abvd19d",
            "jane-_acme",
        ] {
            let want = PrKey {
                repo: RepoName::new(owner, "my_repo"),
                number: 7,
            };
            for input in [
                format!("{owner}/my_repo#7"),
                format!("https://github.com/{owner}/my_repo/pull/7/files"),
            ] {
                assert_eq!(PrKey::parse_ref(&input), Ok(want.clone()), "{input:?}");
            }
        }
        let dotted = PrKey::parse_ref("o-1/my_repo.rs#2147483647").unwrap();
        assert_eq!(dotted.repo, RepoName::new("o-1", "my_repo.rs"));
        assert_eq!(dotted.number, i32::MAX.unsigned_abs());
    }

    #[test]
    fn by_url_refuses_other_hosts_and_junk() {
        let long = format!("org/repo#{}", "1".repeat(MAX_REF));
        let cases: [(&str, BadRef); 36] = [
            ("http://github.com/o/r/pull/1", BadRef::OtherHost),
            ("ftp://github.com/o/r/pull/1", BadRef::OtherHost),
            ("https://gitlab.com/o/r/pull/1", BadRef::OtherHost),
            (
                "https://github.com.evil.example/o/r/pull/1",
                BadRef::OtherHost,
            ),
            ("https://evilgithub.com/o/r/pull/1", BadRef::OtherHost),
            ("https://x@github.com/o/r/pull/1", BadRef::OtherHost),
            (
                "https://github.com@evil.example/o/r/pull/1",
                BadRef::OtherHost,
            ),
            (
                "https://github.com\\@evil.example/o/r/pull/1",
                BadRef::OtherHost,
            ),
            ("https://github.com:443/o/r/pull/1", BadRef::OtherHost),
            ("https://www.github.com/o/r/pull/1", BadRef::OtherHost),
            ("https://github.com", BadRef::NotPullRequest),
            ("https://github.com?x=/o/r/pull/1", BadRef::NotPullRequest),
            ("https://github.com/o/r/issues/7", BadRef::NotPullRequest),
            ("https://github.com/o/r/pull", BadRef::NotPullRequest),
            ("github.com/o/r/pull/1", BadRef::NotPullRequest),
            ("www.github.com/o/r#1", BadRef::BadName),
            ("https://github.com/o/r/pull/0", BadRef::BadNumber),
            ("https://github.com/o/r/pull/-1", BadRef::BadNumber),
            ("https://github.com/o/r/pull/+1", BadRef::BadNumber),
            ("https://github.com/o/r/pull/99999999999", BadRef::BadNumber),
            ("https://github.com/o/r/pull/2147483648", BadRef::BadNumber),
            ("../x#1", BadRef::BadName),
            ("o/..#1", BadRef::BadName),
            ("o/r%2f..#1", BadRef::BadName),
            ("_o/r#1", BadRef::BadName),
            ("o_/r#1", BadRef::BadName),
            ("o_a_b/r#1", BadRef::BadName),
            ("o_a-b/r#1", BadRef::BadName),
            ("-_a/r#1", BadRef::BadName),
            ("o--o_a/r#1", BadRef::BadName),
            ("-o/r#1", BadRef::BadName),
            ("o/r#", BadRef::BadNumber),
            ("#5", BadRef::NotPullRequest),
            ("", BadRef::Unreadable),
            ("o/r#1 x", BadRef::Unreadable),
            ("o/r#1\0", BadRef::Unreadable),
        ];
        for (input, why) in cases {
            assert_eq!(PrKey::parse_ref(input), Err(why), "{input:?}");
        }
        assert_eq!(PrKey::parse_ref(&long), Err(BadRef::Unreadable));
        let name = "r".repeat(101);
        assert_eq!(
            PrKey::parse_ref(&format!("o/{name}#1")),
            Err(BadRef::BadName)
        );
        // A managed user's shortcode counts towards the length.
        assert!(is_owner(&"o".repeat(39)));
        assert!(is_owner(&format!("{}_acme", "o".repeat(34))));
        for owner in ["o".repeat(40), format!("{}_acme", "o".repeat(35))] {
            assert_eq!(
                PrKey::parse_ref(&format!("{owner}/r#1")),
                Err(BadRef::BadName)
            );
        }
        // 513 bytes exactly is over; 512 is the limit.
        let pad = "a".repeat(MAX_REF + 1 - "o/#1".len());
        assert_eq!(
            PrKey::parse_ref(&format!("o/{pad}#1")),
            Err(BadRef::Unreadable)
        );
    }

    #[test]
    fn url_is_the_github_pull_page() {
        let key = PrKey {
            repo: RepoName::new("Org", "Repo"),
            number: 7,
        };
        assert_eq!(key.url(), "https://github.com/org/repo/pull/7");
    }

    #[test]
    fn bot_suffixes_come_off_ignoring_case() {
        assert_eq!(without_bot_suffix("Dependabot[BOT]"), "Dependabot");
        assert_eq!(without_bot_suffix("renovate"), "renovate");
        assert_eq!(without_bot_suffix("[bot]"), "");
        assert_eq!(without_bot_suffix("é[bot]"), "é");
    }
}
