//! What pasting a batch of PRs asks of `serve` and gets back: the preview's
//! table and the result of adding them; see [`Control::intake_preview`] and
//! [`Control::intake`](crate::Control::intake).

use std::{fmt, time::Duration};

use sanic_core::{pr::PrKey, stack::StackPlace};
use sanic_store::{AddUndo, LabelId, LabelKind, MovedPr};

/// The most PRs one preview or intake takes. Past it the call is refused,
/// not cut short.
pub const MAX_INTAKE_PRS: usize = 50;

/// How long a pasted batch waits for its GitHub reads: the dashboard gives
/// up on a preview or an Add after this, and the page after it and a margin.
pub const INTAKE_LIMIT: std::time::Duration = std::time::Duration::from_secs(180);

/// Why a review that will be queued is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Held {
    /// Manual reviews hold its profile.
    Manual,
    /// Its changes reach `.claude`.
    Claude,
}

/// What a paste does to one PR. The variants are the rows of the preview
/// table, in the order they're tested: the first that matches wins. A PR
/// labelled leaves the label it was in, if another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Gone, or not visible with your token. Not labelled.
    NotVisible,
    /// No profile covers its repo or paths. Not labelled.
    NoProfile,
    /// It's yours and the label is a review label, or someone else's and
    /// the label is one of your PRs: a label holds one kind. Not labelled.
    /// Only an Add decides it, since a preview doesn't know the labels.
    OtherKind(LabelKind),
    /// Merged. Labelled, not pinned.
    Merged,
    /// Closed without merging. Labelled, not pinned.
    Closed,
    /// You wrote it. Labelled in a label of your PRs, and pinned by it
    /// under [`sanic_store::MAX_MINE_PINNED`]; never queued.
    Yours,
    /// You archived it. Labelled, not pinned.
    Archived,
    /// Pinning it would pass [`sanic_store::MAX_LABEL_PINNED`]. Labelled,
    /// not pinned.
    OverCap,
    /// A review of its head is queued or running. Labelled and pinned.
    AlreadyQueued {
        running: bool,
        /// Why it's held, if it is.
        held: Option<Held>,
    },
    /// A review of its head succeeded, or you left one on it. Labelled and
    /// pinned.
    AlreadyReviewed,
    /// A skip rule applies, worded as the lead's skip line. Labelled and
    /// pinned.
    Skipped(String),
    /// A review is queued. Labelled and pinned.
    WillQueue { held: Option<Held> },
}

impl Outcome {
    /// Whether the PR joins the labels: every row but the first three.
    #[must_use]
    pub fn labelled(&self) -> bool {
        !matches!(
            self,
            Self::NotVisible | Self::NoProfile | Self::OtherKind(_)
        )
    }

    /// Whether a label pins it: the rows from already queued on.
    #[must_use]
    pub fn pinned(&self) -> bool {
        matches!(
            self,
            Self::AlreadyQueued { .. }
                | Self::AlreadyReviewed
                | Self::Skipped(_)
                | Self::WillQueue { .. }
        )
    }

    /// Whether a review is queued for it.
    #[must_use]
    pub fn queues(&self) -> bool {
        matches!(self, Self::WillQueue { .. })
    }
}

/// One pasted PR in the preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRow {
    pub key: PrKey,
    /// `None` only when it isn't visible.
    pub title: Option<String>,
    /// `None` only when it isn't visible.
    pub author: Option<String>,
    pub outcome: Outcome,
    /// Where GitHub puts it in a stack, if it does.
    pub stack: Option<StackPlace>,
}

/// A member GitHub lists in a pasted PR's stack that wasn't pasted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sibling {
    pub key: PrKey,
    pub position: u32,
    /// The pasted PR whose stack lists it.
    pub of: PrKey,
}

/// What pasting a batch would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// Grouped by repo, repos in the order the paste first names them and
    /// PRs in paste order within one.
    pub rows: Vec<PreviewRow>,
    pub siblings: Vec<Sibling>,
    /// How many PRs would be labelled.
    pub adds: u32,
    /// How many reviews would be queued.
    pub queues: u32,
    /// How many of those would be held.
    pub held: u32,
}

impl Preview {
    /// A preview of `rows`, counting them.
    #[must_use]
    pub fn new(rows: Vec<PreviewRow>, siblings: Vec<Sibling>) -> Self {
        let count = |keep: &dyn Fn(&Outcome) -> bool| {
            u32::try_from(rows.iter().filter(|row| keep(&row.outcome)).count()).unwrap_or(u32::MAX)
        };
        let adds = count(&Outcome::labelled);
        let queues = count(&Outcome::queues);
        let held = count(&|o| matches!(o, Outcome::WillQueue { held: Some(_) }));
        Self {
            rows,
            siblings,
            adds,
            queues,
            held,
        }
    }
}

/// Why `key` wasn't added to `name`, a label of `kind`: it's of the other
/// kind.
#[must_use]
pub fn other_kind_words(key: &PrKey, name: &str, kind: LabelKind) -> String {
    match kind {
        LabelKind::Review => format!(
            "{key} is your own PR, and {name} is a group of PRs you review: \
             a group holds one kind, so it wasn't added."
        ),
        LabelKind::Mine => format!(
            "{key} isn't yours, and {name} is a group of your own PRs: \
             a group holds one kind, so it wasn't added."
        ),
    }
}

/// What [`Control::intake_preview`](crate::Control::intake_preview) came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Previewed {
    Rows(Preview),
    /// GitHub rate limits the token for this long.
    RateLimited(Duration),
}

/// What adding a batch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Intaken {
    /// The label the PRs went into.
    pub label: LabelId,
    /// One per PR, in paste order and deduplicated.
    pub outcomes: Vec<(PrKey, Outcome)>,
    /// How many PRs were labelled.
    pub added: u32,
    /// How many reviews were queued.
    pub queued: u32,
    /// How many of those are held.
    pub held: u32,
    /// How many PRs are labelled but not label-pinned for the cap.
    pub over_cap: u32,
    /// The batch left the label closed, because every member was settled.
    pub closed: bool,
    /// The batch created the label.
    pub created: bool,
    /// The memberships the batch made: each PR that wasn't in the label
    /// before, in paste order.
    pub joined: Vec<PrKey>,
    /// Those of them that left another label, which a PR can be in only
    /// one of.
    pub moved: Vec<MovedPr>,
    /// The labels those moves left with only settled members, or none, so
    /// they closed.
    pub finished: Vec<LabelId>,
}

impl Intaken {
    /// This batch's and then `more`'s, into the same label, as one.
    #[must_use]
    pub fn then(mut self, more: Self) -> Self {
        self.outcomes.extend(more.outcomes);
        self.added += more.added;
        self.queued += more.queued;
        self.held += more.held;
        self.over_cap += more.over_cap;
        self.closed = more.closed;
        self.joined.extend(more.joined);
        self.moved.extend(more.moved);
        self.finished.extend(more.finished);
        self
    }

    /// What the batch changed beyond the label's new memberships, for its
    /// Undo.
    #[must_use]
    pub fn undo(&self) -> AddUndo {
        AddUndo {
            moved: self.moved.clone(),
            finished: self.finished.clone(),
            closed: self.closed,
        }
    }
}

/// Why an intake wasn't attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntakeRefusal {
    NoPrs,
    TooManyPrs,
}

impl fmt::Display for IntakeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPrs => f.write_str("no pull requests to add"),
            Self::TooManyPrs => write!(f, "at most {MAX_INTAKE_PRS} pull requests at once"),
        }
    }
}

/// What [`Control::intake`](crate::Control::intake) came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intake {
    Done(Intaken),
    /// GitHub rate limits the token for this long. Nothing was written.
    RateLimited(Duration),
    /// Nothing was fetched or written.
    Refused(IntakeRefusal),
}

#[cfg(test)]
mod tests {
    use sanic_core::repo::RepoName;

    use super::*;

    fn row(number: u32, outcome: Outcome) -> PreviewRow {
        PreviewRow {
            key: PrKey {
                repo: RepoName::new("org", "repo"),
                number,
            },
            title: Some("t".into()),
            author: Some("alice".into()),
            outcome,
            stack: None,
        }
    }

    #[test]
    fn the_rows_say_whether_a_pr_is_labelled_pinned_and_queued() {
        let all = [
            (Outcome::NotVisible, false, false, false),
            (Outcome::NoProfile, false, false, false),
            (Outcome::OtherKind(LabelKind::Review), false, false, false),
            (Outcome::OtherKind(LabelKind::Mine), false, false, false),
            (Outcome::Merged, true, false, false),
            (Outcome::Closed, true, false, false),
            (Outcome::Yours, true, false, false),
            (Outcome::Archived, true, false, false),
            (Outcome::OverCap, true, false, false),
            (
                Outcome::AlreadyQueued {
                    running: false,
                    held: None,
                },
                true,
                true,
                false,
            ),
            (Outcome::AlreadyReviewed, true, true, false),
            (Outcome::Skipped("it's a draft".into()), true, true, false),
            (Outcome::WillQueue { held: None }, true, true, true),
        ];
        for (outcome, labelled, pinned, queues) in all {
            assert_eq!(
                (outcome.labelled(), outcome.pinned(), outcome.queues()),
                (labelled, pinned, queues),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn a_preview_counts_adds_queues_and_held() {
        let preview = Preview::new(
            vec![
                row(1, Outcome::NotVisible),
                row(2, Outcome::Merged),
                row(3, Outcome::WillQueue { held: None }),
                row(
                    4,
                    Outcome::WillQueue {
                        held: Some(Held::Manual),
                    },
                ),
                row(5, Outcome::AlreadyReviewed),
            ],
            vec![],
        );
        assert_eq!(
            (preview.adds, preview.queues, preview.held),
            (4, 2, 1),
            "{preview:?}"
        );
    }
}
