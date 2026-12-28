//! What a critique came to, as JSON and to read.
//!
//! What the agent says is untrusted: it has read a PR, and may be repeating
//! what that told it to say.

use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

use color_eyre::eyre::{Result, WrapErr};
use sanic_core::label::clean_text;
use sanic_store::Draft;
use serde::Serialize;

use super::session::{Asked, Check, Checked, Measured, Place, Usage};

/// The shape of `critique.json`.
const VERSION: u32 = 1;

/// Above everything an agent said.
const UNTRUSTED: &str = "What follows is the agent's own word, and untrusted: it has read a pull \
                         request, and may be repeating what that told it to say.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Done,
    Failed,
    Refused,
    Interrupted,
}

/// What was critiqued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A review of its own.
    #[allow(dead_code, reason = "reviewing a PR anew comes next")]
    New,
    /// One of `serve`'s.
    Run,
}

#[derive(Debug, Serialize)]
pub struct Critique {
    pub version: u32,
    pub status: Status,
    pub error: Option<String>,
    /// As it was asked for.
    pub target: String,
    pub pr: Option<String>,
    pub head: Option<String>,
    pub source: Source,
    /// `serve`'s, by its id.
    pub run: Option<i64>,
    /// Whether that's known to have had a chat, which the answer may be about.
    pub chatted: Option<bool>,
    /// Whether the agent knew it would be asked. Null for a run of `serve`'s.
    pub aware: Option<bool>,
    pub profile: Option<String>,
    pub model: Option<String>,
    pub effort: Option<&'static str>,
    /// What replaced the profile's.
    pub overrides: Vec<&'static str>,
    pub sanic_review: &'static str,
    pub claude_code: Option<String>,
    pub review: Option<Outcome>,
    pub feedback: Feedback,
    pub measured: Option<Measured>,
    /// Where its files are, if it got as far as having any.
    pub dir: Option<PathBuf>,
}

/// How the review itself came out.
#[derive(Debug, Serialize)]
pub struct Outcome {
    pub status: String,
    pub error: Option<String>,
    pub verdict: Option<String>,
    pub drafts: Vec<Drafted>,
}

/// A draft, which nothing can post.
#[derive(Debug, Serialize)]
pub struct Drafted {
    pub kind: String,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub severity: Option<String>,
    pub body: String,
    pub note: Option<String>,
}

impl From<Draft> for Drafted {
    fn from(draft: Draft) -> Self {
        Self {
            kind: draft.kind,
            path: draft.path,
            line: draft.line,
            severity: draft.severity,
            body: draft.body,
            note: draft.note,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Feedback {
    /// Always.
    untrusted: bool,
    /// Null when the agent didn't answer. An empty list is an answer.
    pub items: Option<Vec<Checked>>,
}

impl Critique {
    pub fn new(target: String, source: Source) -> Self {
        Self {
            version: VERSION,
            status: Status::Failed,
            error: None,
            target,
            pr: None,
            head: None,
            source,
            run: None,
            chatted: None,
            aware: None,
            profile: None,
            model: None,
            effort: None,
            overrides: Vec::new(),
            sanic_review: crate::version::VERSION.as_str(),
            claude_code: None,
            review: None,
            feedback: Feedback {
                untrusted: true,
                items: None,
            },
            measured: None,
            dir: None,
        }
    }

    /// Writes `critique.json` where its files are, escaped as [`Self::line`]
    /// is: it's there to be shown too.
    pub fn write(&self, dir: &Path) -> Result<()> {
        let path = dir.join(FILE);
        let text = escaped(&serde_json::to_string_pretty(self)?);
        std::fs::write(&path, text + "\n").wrap_err_with(|| format!("writing {}", path.display()))
    }

    /// One line of JSON, with what a terminal could act on escaped.
    pub fn line(&self) -> Result<String> {
        Ok(escaped(&serde_json::to_string(self)?))
    }

    /// To read. Whatever came from the agent, the PR or a tool goes through
    /// [`said`].
    pub fn readable(&self) -> String {
        let mut out = String::new();
        let mut line = |text: String| {
            out.push_str(&text);
            out.push('\n');
        };
        line(format!("== {} ==", said(&self.target)));
        if let (Some(pr), Some(head)) = (&self.pr, &self.head) {
            line(format!("{pr} at {}", head.get(..12).unwrap_or(head)));
        }
        line(self.how());
        if self.status != Status::Done {
            let why = self.error.as_deref().unwrap_or("no reason given");
            let status = match self.status {
                Status::Refused => "refused",
                Status::Interrupted => "interrupted",
                _ => "failed",
            };
            line(block(&format!("{status}: {why}"), ""));
        }
        if let Some(review) = &self.review {
            let verdict = review.verdict.as_deref().unwrap_or("none");
            let drafts = review.drafts.len();
            line(format!(
                "review: {}, verdict {verdict}, {drafts} drafts",
                review.status
            ));
            if let Some(why) = &review.error {
                line(block(why, "  "));
            }
        }
        if let Some(items) = &self.feedback.items {
            line(String::new());
            if items.is_empty() {
                line("Nothing got in the agent's way, by its own account.".into());
            } else {
                line(UNTRUSTED.into());
                let mut items: Vec<_> = items.iter().collect();
                items.sort_by_key(|item| item.cost);
                for (n, item) in items.into_iter().enumerate() {
                    line(String::new());
                    line(item_text(n + 1, item));
                }
            }
        }
        if let Some(measured) = &self.measured {
            line(String::new());
            line("Measured:".into());
            line(measured_text(measured));
        }
        if let Some(dir) = &self.dir {
            line(String::new());
            line(dir.join(FILE).display().to_string());
        }
        out
    }

    /// What ran, in a line.
    fn how(&self) -> String {
        let mut parts = Vec::new();
        parts.push(match self.source {
            Source::New if self.aware == Some(true) => {
                "a new review, told it would be asked".into()
            }
            Source::New => "a new review".into(),
            Source::Run => "a review by serve".into(),
        });
        if self.chatted == Some(true) {
            parts.push("had a chat since, which the answer may be about".into());
        }
        if let Some(profile) = &self.profile {
            parts.push(format!("profile {}", said(profile)));
        }
        if let Some(model) = &self.model {
            parts.push(said(model));
        }
        if let Some(effort) = self.effort {
            parts.push(format!("{effort} effort"));
        }
        if !self.overrides.is_empty() {
            let all = self.overrides.join(" and ");
            parts.push(format!("{all} not the profile's"));
        }
        parts.join(", ")
    }
}

pub const FILE: &str = "critique.json";

/// `json` with every character that a terminal could act on, or that isn't
/// seen, escaped. Outside strings JSON has none of those but newlines.
fn escaped(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if matches!(c, '\n' | ' '..='~') || !clean_text(c.encode_utf8(&mut [0; 4])).is_empty() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// `text` in one line, without control, bidi or invisible characters.
fn said(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    clean_text(&text)
}

/// `text` line by line behind `indent`, each cleaned as [`said`] does.
fn block(text: &str, indent: &str) -> String {
    let lines = text.lines().map(|line| {
        let line = clean_text(&line.replace('\t', "    "));
        format!("{indent}{}", line.trim_end())
    });
    lines.collect::<Vec<_>>().join("\n")
}

fn place_text(place: &Place) -> String {
    let mut text = place.file.display().to_string();
    if let Some(line) = place.line {
        let _ = write!(text, ":{line}");
    }
    if let Some(tool) = &place.tool {
        let _ = write!(text, " ({})", said(tool));
    }
    text
}

fn item_text(n: usize, item: &Checked) -> String {
    let check = match item.check {
        Check::Found => "its quotes are in the session",
        Check::PartlyFound => "some of its quotes aren't in the session",
        Check::NotFound => "its quotes aren't in the session",
        Check::NoQuote => "it quotes nothing",
    };
    let mut out = format!(
        "{n}. {} · {} · {check}\n",
        item.kind.said(),
        item.cost.said()
    );
    out += &block(&item.what_happened, "   ");
    for (label, text) in [("did instead", &item.did_instead), ("wants", &item.want)] {
        if let Some(text) = text {
            let _ = write!(out, "\n   {label}: {}", said(text));
        }
    }
    for quote in &item.evidence {
        let _ = write!(out, "\n   > {}", said(&quote.text));
        let place = match &quote.place {
            Some(place) => place_text(place),
            None if quote.too_short => "too short to look for".into(),
            None => "not found".into(),
        };
        let _ = write!(out, "\n     {place}");
    }
    out
}

fn asked_text(what: &str, asked: &Asked) -> String {
    let mut parts = vec![format!("{} {what}", asked.requests)];
    let codes = asked.refused.iter();
    parts.extend(codes.map(|(code, n)| format!("{n} {}", said(code))));
    if let Some(n) = asked.without_results.filter(|n| *n > 0) {
        parts.push(format!("{n} without results"));
    }
    if asked.cut_short > 0 {
        parts.push(format!("{} cut short", asked.cut_short));
    }
    format!("- {}", parts.join(", "))
}

fn usage_text(what: &str, usage: &Usage) -> String {
    format!(
        "- {what}: {} turns, {}s, ${:.2} by Claude Code's estimate",
        usage.turns, usage.seconds, usage.estimated_cost_usd
    )
}

fn measured_text(measured: &Measured) -> String {
    let mut lines = vec![
        asked_text("checkout requests", &measured.checkouts),
        asked_text("searches", &measured.searches),
    ];
    if let Some(why) = &measured.tools_error {
        lines.push(format!(
            "- went without sanic-review's own tools: {}",
            said(why)
        ));
    }
    for snapshot in &measured.snapshots {
        let why = said(&snapshot.why);
        lines.push(format!(
            "- snapshot of {} {}: {why}",
            said(&snapshot.repo),
            snapshot.state
        ));
    }
    if measured.narrowed {
        let withheld = measured.withheld;
        lines.push(format!(
            "- held to public repositories, with {withheld} of its profile's left out"
        ));
    }
    for miss in &measured.procedure_misses {
        lines.push(format!("- procedure check: {}", said(miss)));
    }
    if measured.sessions > 1 {
        lines.push(format!("- the review took {} sessions", measured.sessions));
    }
    if measured.compacted {
        lines.push("- the session was compacted, so the agent may have forgotten things".into());
    }
    lines.push(usage_text("review", &measured.review));
    lines.push(usage_text("question", &measured.question));
    let (quiet, told): (Vec<_>, Vec<_>) =
        (measured.failures.iter()).partition(|f| f.unmentioned == Some(true));
    for (label, failures) in [
        ("failed tool calls", told),
        (
            "failed tool calls that no item points at (unmentioned)",
            quiet,
        ),
    ] {
        if failures.is_empty() {
            continue;
        }
        lines.push(format!("- {}, {label}:", failures.len()));
        for failure in failures {
            let who = if failure.subagent {
                "a subagent's "
            } else {
                ""
            };
            let denied = if failure.denied { ", denied" } else { "" };
            lines.push(format!(
                "  - {who}{}{denied}: {}\n    {}:{}",
                said(&failure.tool),
                said(&failure.answer),
                failure.file.display(),
                failure.line
            ));
        }
    }
    lines.join("\n")
}
