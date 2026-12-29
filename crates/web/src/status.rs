//! The status tag of an index row's lead: a shape and a word, coloured by
//! what the state means.

use maud::{Markup, html};

/// What a tag's colour means, the same on every page; see `--tag-*` in the
/// stylesheet. Tones ask in their form too: solid is yours to do or settled,
/// a tint is under way or a verdict, an outline waits, and no box is nothing
/// to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Something for you to do.
    Need,
    /// Something went wrong, or changes were requested.
    Bad,
    /// Held for safety: the PR touches `.claude`, or its check failed.
    Safety,
    /// Held because manual reviews are on.
    Held,
    /// Queued, being checked or running: it goes on without you.
    Run,
    /// Posted or approved.
    Good,
    /// Your PR is approved, and someone waits on your answer: good's green in
    /// its mark alone.
    Asked,
    /// Your PR is ready to merge.
    Mergeable,
    /// Waiting on someone else, or not started.
    Wait,
    /// Merged, in GitHub's purple.
    Merged,
    /// Closed without merging: a calm red, as nothing went wrong.
    Closed,
    /// Nothing to do.
    Done,
}

impl Tone {
    pub fn class(self) -> &'static str {
        match self {
            Self::Need => "t-need",
            Self::Bad => "t-bad",
            Self::Safety => "t-safety",
            Self::Held => "t-held",
            Self::Run => "t-run",
            Self::Good => "t-good",
            Self::Asked => "t-asked",
            Self::Mergeable => "t-mergeable",
            Self::Wait => "t-wait",
            Self::Merged => "t-merged",
            Self::Closed => "t-closed",
            Self::Done => "t-done",
        }
    }
}

/// What kind of state a tag is, drawn before its word so it reads without
/// colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// A result is ready.
    Check,
    /// Waiting on someone.
    Ring,
    /// The quiet period.
    Clock,
    /// Working now.
    Spinner,
    /// Held for you.
    Pause,
    /// Waiting on the `.claude` safety check.
    Diamond,
    /// Held for safety: the check found `.claude` changes, or failed.
    Warning,
    /// Won't be reviewed on its own.
    Dash,
    /// Something went wrong.
    Dot,
}

impl Shape {
    pub fn class(self) -> &'static str {
        match self {
            Self::Check => "s-check",
            Self::Ring => "s-ring",
            Self::Clock => "s-clock",
            Self::Spinner => "s-spinner",
            Self::Pause => "s-pause",
            Self::Diamond => "s-diamond",
            Self::Warning => "s-warning",
            Self::Dash => "s-dash",
            Self::Dot => "s-dot",
        }
    }
}

/// A status word with its shape and tone.
pub struct Tag {
    pub word: String,
    pub tone: Tone,
    pub shape: Shape,
}

impl Tag {
    pub fn new(word: impl Into<String>, tone: Tone, shape: Shape) -> Self {
        Self {
            word: word.into(),
            tone,
            shape,
        }
    }

    /// The tag alone: the shape is drawn by CSS, so nothing is announced
    /// twice.
    pub fn render_tag(&self) -> Markup {
        html! { span.stag.(self.tone.class()).(self.shape.class()) { (self.word) } }
    }
}
