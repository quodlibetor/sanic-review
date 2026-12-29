//! Agent runs and the drafts they produce.
//!
//! Only `review` runs exist so far. `reply` and `respond` runs will add
//! [`RunKind`] variants, their own triggers and their own output types.

use std::{collections::HashSet, fmt, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    config::Effort,
    lockfile::Crate,
    pr::{InProgressReview, PrKey, Thread},
    repo::RepoName,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunKind {
    /// Review someone else's PR.
    Review,
    /// Revise a review with your instructions; see [`Revision`].
    Regenerate,
}

impl RunKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Regenerate => "regenerate",
        }
    }
}

/// Why a review run was queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewTrigger {
    /// Your review was requested: a full review.
    Requested,
    /// New commits on a PR you've reviewed; `from_sha` is the head you last
    /// saw. The review resumes the session of the PR's current run, if it
    /// can; see [`Resume`].
    Push { from_sha: String },
}

impl ReviewTrigger {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Requested => "review_requested",
            Self::Push { .. } => "push",
        }
    }

    /// Combines a queued trigger with a newer one for the same PR. A pending
    /// full review stays full, and a chain of pushes keeps the oldest base.
    #[must_use]
    pub fn merge(self, newer: Self) -> Self {
        match (self, newer) {
            (Self::Requested, _) | (_, Self::Requested) => Self::Requested,
            (older @ Self::Push { .. }, Self::Push { .. }) => older,
        }
    }
}

/// A review to run on one PR revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRequest {
    pub key: PrKey,
    /// The PR's author, which decides with `profile` whether manual reviews
    /// hold it.
    pub author: String,
    pub profile: String,
    pub head_sha: String,
    pub base_sha: String,
    pub trigger: ReviewTrigger,
}

impl ReviewRequest {
    /// Reviews are idempotent per `(pr, head_sha)`.
    #[must_use]
    pub fn idempotency_key(&self) -> &str {
        &self.head_sha
    }
}

/// What the store knows about a PR, for the agent's brief. Everything here
/// is written by PR participants, so it's untrusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrContext {
    pub title: String,
    /// The PR description.
    pub body: String,
    pub url: String,
    pub author: String,
    pub threads: Vec<Thread>,
    /// Your own review pending on GitHub, as last polled.
    pub in_progress: Option<InProgressReview>,
    /// The login the review is drafted for, whose comments in `threads`
    /// the brief labels as the reviewer's own.
    pub viewer: String,
    /// The ids of the comments in `threads` that were posted from drafts
    /// of the PR's runs, which the brief labels as an earlier draft of
    /// this review: the agent's own points, not someone else's.
    pub from_drafts: HashSet<String>,
}

/// A run the store has accepted and the runner should pick up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedRun {
    pub id: i64,
    pub request: ReviewRequest,
    /// Set for a `regenerate` run.
    pub revision: Option<Revision>,
    /// Set for a push review that resumes an earlier run's session.
    pub resume: Option<Resume>,
    /// The run whose worktree path this one checks out at, when it isn't
    /// its own: Claude Code finds a session by its directory, so a run
    /// that resumes one, or chats with one, works where it lives.
    pub worktree: Option<i64>,
    /// The runs whose sessions this one's continues, latest first: its
    /// agent knows their run dirs by path, so it may read them.
    pub lineage: Vec<i64>,
    /// The effort it was started at; `None` runs at its profile's.
    pub effort: Option<Effort>,
}

impl QueuedRun {
    /// The run whose worktree path this one checks out at: see
    /// [`QueuedRun::worktree`].
    #[must_use]
    pub fn worktree_run(&self) -> i64 {
        self.worktree.unwrap_or(self.id)
    }
}

/// An earlier run whose agent session a push review resumes, to review
/// what changed since the head that run reviewed rather than the whole PR
/// again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resume {
    pub run: i64,
    pub session_id: String,
    /// The head and base it reviewed.
    pub head_sha: String,
    pub base_sha: String,
    /// Its drafts as they stand, with what you did with them.
    pub drafts: Vec<BaselineDraft>,
}

/// A repository whose default branch a run's agent may read, as it was when
/// the run started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub repo: RepoName,
    /// `None` when it couldn't be had. A commit an earlier run of the session
    /// had stays, whether or not this run could be given it again.
    pub at: Option<BranchCommit>,
    /// Why the last look for its default branch failed, or its checkout
    /// did. With `at`, that's older than the look.
    pub error: Option<String>,
}

/// The commit a default branch was on when it was last looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchCommit {
    pub branch: String,
    pub commit: String,
    /// When, as [`rfc3339`](crate::clock::rfc3339) writes it.
    pub looked_at: String,
}

/// Something a run needs from elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Needed {
    /// From GitHub: the head of the PR `pull`, or else the default branch.
    Repo { repo: RepoName, pull: Option<u32> },
    /// From crates.io.
    Crate { name: String, version: String },
}

impl Needed {
    #[must_use]
    pub fn branch(repo: &RepoName) -> Self {
        Self::Repo {
            repo: repo.clone(),
            pull: None,
        }
    }

    #[must_use]
    pub fn pull(repo: &RepoName, number: u32) -> Self {
        Self::Repo {
            repo: repo.clone(),
            pull: Some(number),
        }
    }

    /// Its page.
    #[must_use]
    pub fn url(&self) -> String {
        match self {
            Self::Repo { repo, pull: None } => format!("https://github.com/{repo}"),
            Self::Repo {
                repo,
                pull: Some(number),
            } => format!("https://github.com/{repo}/pull/{number}"),
            Self::Crate { name, version } => {
                let version = version.replace('+', "%2B");
                format!("https://crates.io/crates/{name}/{version}")
            }
        }
    }

    /// Where it comes from.
    #[must_use]
    pub fn host(&self) -> &'static str {
        match self {
            Self::Repo { .. } => "GitHub",
            Self::Crate { .. } => "crates.io",
        }
    }
}

impl From<&Crate> for Needed {
    fn from(krate: &Crate) -> Self {
        Self::Crate {
            name: krate.name().to_owned(),
            version: krate.version().to_owned(),
        }
    }
}

impl fmt::Display for Needed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repo { repo, pull: None } => write!(f, "{repo}"),
            Self::Repo {
                repo,
                pull: Some(number),
            } => write!(f, "{repo}#{number}"),
            Self::Crate { name, version } => write!(f, "{name} {version}"),
        }
    }
}

/// Something a run waited for from elsewhere, as its log keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Downloaded {
    pub what: Needed,
    /// Its agent asked for it, rather than its profile.
    pub asked: bool,
    pub got: DownloadGot,
    /// Why its download failed, if it did.
    pub failed: Option<String>,
    /// Bytes.
    pub received: Option<u64>,
    pub seconds: u64,
    /// 0 without a download.
    pub attempts: u32,
}

/// What a run got of something it waited for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadGot {
    Had,
    /// It went on without the latest, because of this, but with an `older` copy
    /// if there was one.
    Without {
        why: String,
        older: bool,
    },
    /// It was over first.
    Over,
}

/// What a session's agent was given to read beside its PRs, over every run
/// the session continues.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Given {
    pub repos: Vec<RepoName>,
    pub read_paths: Vec<PathBuf>,
    /// By name.
    pub data_tools: Vec<String>,
}

/// Why a session may quote what its profile's reviews may no longer read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lost {
    /// Nothing says what it was given: some run of it is older than the
    /// record.
    Unrecorded,
    /// It was given these, which the profile no longer has, or may no longer
    /// give an agent for this PR.
    Dirs(Vec<String>),
}

impl fmt::Display for Lost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unrecorded => write!(
                f,
                "it's from before sanic-review recorded what a run may read, so it may quote \
                 what this PR's reviews may no longer read"
            ),
            Self::Dirs(dirs) => write!(
                f,
                "it may quote what this PR's reviews may no longer read: {}",
                dirs.join(", ")
            ),
        }
    }
}

/// A draft of the run a review resumed, carried to that review when it
/// found nothing new: on its lines at the new head, or, where those
/// changed, on the lines it had, unanchored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    pub draft: i64,
    pub start_line: Option<u32>,
    pub line: Option<u32>,
    pub unanchored: bool,
}

/// What a `regenerate` run revises: an earlier review, whose agent session
/// it resumes with your instruction. It reviews that run's head, and its
/// drafts are its own; the earlier run's stay as they were.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub source_run: i64,
    /// The run whose session this resumes and whose drafts it starts from:
    /// `source_run`, or a later revision of it.
    pub revises: i64,
    pub session_id: String,
    /// What you asked for, as you wrote it.
    pub instruction: String,
    /// `revises`' drafts as they stood, edits and choices included.
    pub baseline: Vec<BaselineDraft>,
    /// The one draft of `revises` to revise, when it's only that one: the
    /// new run's other drafts are `revises`' as they stand when it
    /// finishes.
    pub draft: Option<i64>,
}

/// A draft the revision starts from, as the agent is shown it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BaselineDraft {
    pub id: i64,
    /// `summary` or `comment`.
    pub kind: String,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    pub side: Option<String>,
    /// Your edit if you made one, else the agent's text.
    pub text: String,
    /// `pending`, `accepted`, `rejected`, `stale` or `posted`.
    pub status: String,
    pub edited: bool,
    /// The agent's private note on it, if it wrote one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Why the agent dismissed it as obsolete, if it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub obsolete: Option<String>,
}

/// An earlier draft a resumed push review no longer stands behind, and why,
/// for the reviewer: see [`Carried`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dismissal {
    pub id: i64,
    pub reason: String,
}

/// The structured output of a `regenerate` run: a review whose drafts may
/// each name the baseline draft they revise.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisedOutput {
    pub summary: String,
    #[serde(default)]
    pub summary_note: Option<String>,
    #[serde(default)]
    pub summary_based_on: Option<i64>,
    pub suggested_verdict: Verdict,
    #[serde(default)]
    pub comments: Vec<RevisedComment>,
    /// For a resumed push review, the earlier drafts it dismisses.
    #[serde(default)]
    pub dismiss: Vec<Dismissal>,
    #[serde(default)]
    pub run_report: Vec<SkillReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisedComment {
    pub path: String,
    pub line: u32,
    #[serde(default)]
    pub start_line: Option<u32>,
    pub side: Side,
    pub body: String,
    pub severity: Severity,
    pub confidence: Confidence,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub based_on: Option<i64>,
}

impl RevisedOutput {
    /// The review, and which baseline draft each part is based on.
    #[must_use]
    pub fn split(self) -> (ReviewOutput, Basis) {
        let (comments, based_on) = self
            .comments
            .into_iter()
            .map(|c| {
                let comment = InlineComment {
                    path: c.path,
                    line: c.line,
                    start_line: c.start_line,
                    side: c.side,
                    body: c.body,
                    severity: c.severity,
                    confidence: c.confidence,
                    note: c.note,
                };
                (comment, c.based_on)
            })
            .unzip();
        let output = ReviewOutput {
            summary: self.summary,
            summary_note: self.summary_note,
            suggested_verdict: self.suggested_verdict,
            comments,
            run_report: self.run_report,
        };
        (
            output,
            Basis {
                summary: self.summary_based_on,
                comments: based_on,
                dismissed: self.dismiss,
            },
        )
    }
}

/// The structured output of a regeneration of one draft: its
/// replacement, as `comment` for a comment or `summary` (with its
/// `summary_note`) for the summary, or else why it should be dropped.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftOutput {
    #[serde(default)]
    pub comment: Option<InlineComment>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub summary_note: Option<String>,
    #[serde(default)]
    pub drop_reason: Option<String>,
}

impl DraftOutput {
    /// What it says to do with a draft of `kind`, if it says exactly one
    /// thing that fits; `anchors` says whether a comment's anchor is on
    /// the diff. A blank `drop_reason` is none, as `null` is.
    #[must_use]
    pub fn for_kind(
        mut self,
        kind: &str,
        anchors: impl FnOnce(&InlineComment) -> bool,
    ) -> Option<DraftRevision> {
        self.drop_reason = self.drop_reason.filter(|r| !r.trim().is_empty());
        match (kind, self) {
            (
                "comment",
                Self {
                    comment: Some(comment),
                    summary: None,
                    drop_reason: None,
                    ..
                },
            ) => Some(DraftRevision::Comment(DraftComment {
                unanchored: !anchors(&comment),
                comment,
            })),
            (
                "summary",
                Self {
                    comment: None,
                    summary: Some(body),
                    summary_note: note,
                    drop_reason: None,
                },
            ) => Some(DraftRevision::Summary { body, note }),
            (
                _,
                Self {
                    comment: None,
                    summary: None,
                    drop_reason: Some(reason),
                    ..
                },
            ) => Some(DraftRevision::Dropped { reason }),
            _ => None,
        }
    }
}

/// What a regeneration of one draft answered, ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftRevision {
    /// The summary, revised.
    Summary { body: String, note: Option<String> },
    /// The comment, revised, and checked against the diff.
    Comment(DraftComment),
    /// It should go, and why, for you.
    Dropped { reason: String },
}

/// Which baseline draft a revision's summary and each comment, in order,
/// say they're based on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Basis {
    pub summary: Option<i64>,
    pub comments: Vec<Option<i64>>,
    /// For a resumed push review, the drafts it dismisses.
    pub dismissed: Vec<Dismissal>,
}

/// What the agent suggests you do with the review. You still pick the
/// verdict that's posted, and confirm it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Comment,
    RequestChanges,
    Approve,
    None,
}

impl Verdict {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::RequestChanges => "request_changes",
            Self::Approve => "approve",
            Self::None => "none",
        }
    }
}

/// Which side of the diff an inline comment is on, as GitHub names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Side {
    Left,
    Right,
}

impl Side {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Blocker,
    Major,
    Minor,
    Nit,
}

impl Severity {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocker => "blocker",
            Self::Major => "major",
            Self::Minor => "minor",
            Self::Nit => "nit",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

impl Confidence {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }
}

/// An inline comment the agent drafted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InlineComment {
    pub path: String,
    pub line: u32,
    /// First line of a multi-line comment.
    #[serde(default)]
    pub start_line: Option<u32>,
    pub side: Side,
    pub body: String,
    pub severity: Severity,
    pub confidence: Confidence,
    /// The agent's private note for you, which is never posted: why it
    /// matters, how sure it is, what it checked and what it couldn't.
    #[serde(default)]
    pub note: Option<String>,
}

/// The structured output of a `review` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewOutput {
    pub summary: String,
    /// The private note on the summary; see [`InlineComment::note`].
    #[serde(default)]
    pub summary_note: Option<String>,
    pub suggested_verdict: Verdict,
    #[serde(default)]
    pub comments: Vec<InlineComment>,
    /// What the agent says it did with each skill its procedure requires.
    #[serde(default)]
    pub run_report: Vec<SkillReport>,
}

/// What the agent says it did with one skill its procedure requires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillReport {
    /// As the Skill tool invokes it: `code-review`, `sanic:lakehouse-review`.
    pub skill: String,
    pub status: SkillStatus,
    /// Why it failed, or what it found.
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub findings_count: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillStatus {
    Ran,
    Failed,
}

impl SkillStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ran => "ran",
            Self::Failed => "failed",
        }
    }
}

/// How a review's procedure check came out: the agent's report, what the
/// transcript contradicts or leaves out, and how many sessions it took.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcedureCheck {
    pub report: Vec<SkillReport>,
    /// Empty when the check passed.
    pub misses: Vec<String>,
    /// 1, or 2 when a corrective retry ran.
    pub attempts: u8,
}

/// An inline comment plus whether its anchor is outside the PR's diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftComment {
    pub comment: InlineComment,
    /// GitHub would reject this anchor; it can be re-anchored or posted as a
    /// top-level comment instead.
    pub unanchored: bool,
}

/// A finished review, ready to store as drafts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewResult {
    pub summary: String,
    /// See [`InlineComment::note`].
    pub summary_note: Option<String>,
    pub verdict: Verdict,
    pub comments: Vec<DraftComment>,
    /// Lets "regenerate with instruction" resume the conversation.
    pub session_id: Option<String>,
    pub transcript_path: String,
    /// The run whose session it resumed, for a push review that did.
    pub resumed_from: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_review_wins_when_merging_triggers() {
        let push = |from: &str| ReviewTrigger::Push {
            from_sha: from.into(),
        };
        assert_eq!(
            push("a").merge(ReviewTrigger::Requested),
            ReviewTrigger::Requested
        );
        assert_eq!(
            ReviewTrigger::Requested.merge(push("a")),
            ReviewTrigger::Requested
        );
        assert_eq!(push("a").merge(push("b")), push("a"));
    }

    #[test]
    fn a_draft_revision_says_exactly_one_thing_that_fits_the_draft() {
        let parse = |json: &str| serde_json::from_str::<DraftOutput>(json).unwrap();
        let comment = r#"{"comment": {"path": "a.rs", "line": 3, "side": "RIGHT",
            "body": "b", "severity": "nit", "confidence": "high", "note": "n"}}"#;
        let Some(DraftRevision::Comment(revised)) = parse(comment).for_kind("comment", |_| false)
        else {
            panic!("not a comment");
        };
        assert!(revised.unanchored);
        assert_eq!(revised.comment.note.as_deref(), Some("n"));
        assert_eq!(parse(comment).for_kind("summary", |_| true), None);
        assert_eq!(
            parse(r#"{"summary": "s", "summary_note": "why"}"#).for_kind("summary", |_| true),
            Some(DraftRevision::Summary {
                body: "s".into(),
                note: Some("why".into())
            })
        );
        assert_eq!(
            parse(r#"{"drop_reason": "wrong", "comment": null}"#).for_kind("comment", |_| true),
            Some(DraftRevision::Dropped {
                reason: "wrong".into()
            })
        );
        // A blank reason is no reason.
        assert_eq!(
            parse(r#"{"summary": "s", "drop_reason": " "}"#).for_kind("summary", |_| true),
            Some(DraftRevision::Summary {
                body: "s".into(),
                note: None
            })
        );
        assert_eq!(
            parse(r#"{"drop_reason": ""}"#).for_kind("comment", |_| true),
            None
        );
        // Both, or neither, is no answer.
        let both = r#"{"summary": "s", "drop_reason": "wrong"}"#;
        assert_eq!(parse(both).for_kind("summary", |_| true), None);
        assert_eq!(parse("{}").for_kind("comment", |_| true), None);
    }

    #[test]
    fn approve_is_a_verdict() {
        let parsed: Verdict = serde_json::from_str(r#""approve""#).unwrap();
        assert_eq!(parsed, Verdict::Approve);
        assert!(serde_json::from_str::<Verdict>(r#""lgtm""#).is_err());
    }
}
