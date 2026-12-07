//! The status tag of an index row's lead: a shape and a word, coloured by
//! how much the state asks of you, with a line under it saying why.

use maud::{Markup, html};

/// How a tag is coloured; see `--tag-*` in the stylesheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// A review is ready to open.
    Ready,
    /// Something of yours is on GitHub or waits only on you to send it.
    Post,
    /// A reply to give, or a run in progress.
    Answer,
    Fail,
    /// Held because manual reviews are on.
    HeldManual,
    /// Held for safety: the PR touches `.claude`.
    HeldClaude,
    Quiet,
    Done,
}

impl Tone {
    pub fn class(self) -> &'static str {
        match self {
            Self::Ready => "t-ready",
            Self::Post => "t-post",
            Self::Answer => "t-answer",
            Self::Fail => "t-fail",
            Self::HeldManual => "t-held-manual",
            Self::HeldClaude => "t-held-claude",
            Self::Quiet => "t-quiet",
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
    /// Held for safety.
    Diamond,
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
            Self::Dash => "s-dash",
            Self::Dot => "s-dot",
        }
    }
}

/// A status word with its shape and tone, and the muted line under it.
pub struct Tag {
    pub word: String,
    pub tone: Tone,
    pub shape: Shape,
    /// Why, and what a click does; trusted markup, so anything from a PR
    /// goes through maud's escaping.
    pub why: Option<Markup>,
}

impl Tag {
    pub fn new(word: impl Into<String>, tone: Tone, shape: Shape) -> Self {
        Self {
            word: word.into(),
            tone,
            shape,
            why: None,
        }
    }

    #[must_use]
    pub fn why(mut self, why: Markup) -> Self {
        self.why = Some(why);
        self
    }

    /// The tag alone: the shape is drawn by CSS, so nothing is announced
    /// twice.
    pub fn render_tag(&self) -> Markup {
        html! { span.stag.(self.tone.class()).(self.shape.class()) { (self.word) } }
    }
}
