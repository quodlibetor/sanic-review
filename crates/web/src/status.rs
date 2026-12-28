//! The status tag of an index row's lead: a shape and a word, coloured by
//! how much the state asks of you.

use maud::{Markup, html};

/// How a tag is coloured; see `--tag-*` in the stylesheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// A review is ready to open.
    Ready,
    /// Something of yours is on GitHub or waits only on you to send it.
    Post,
    /// Your PR is ready to merge.
    Mergeable,
    /// A reply to give, or a run in progress.
    Answer,
    Fail,
    /// Held because manual reviews are on.
    HeldManual,
    /// Held for safety: the PR touches `.claude`, or its check failed.
    HeldClaude,
    Quiet,
    /// Merged, in GitHub's purple.
    Merged,
    /// Closed without merging: a calm red, as nothing went wrong.
    Closed,
    Done,
}

impl Tone {
    pub fn class(self) -> &'static str {
        match self {
            Self::Ready => "t-ready",
            Self::Post => "t-post",
            Self::Mergeable => "t-mergeable",
            Self::Answer => "t-answer",
            Self::Fail => "t-fail",
            Self::HeldManual => "t-held-manual",
            Self::HeldClaude => "t-held-claude",
            Self::Quiet => "t-quiet",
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
