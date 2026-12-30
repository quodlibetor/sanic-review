//! The index row's cells that open a popover: the lead's run and draft
//! details, and who reviewed the PR.

use std::time::SystemTime;

use maud::{Markup, html};
use sanic_core::{
    clock::{ago, parse_rfc3339},
    hold::ClaudeHold,
    pr::{PrKey, is_login},
    reviewers::{ClearedBy, Reviewer, Stance},
    skip::Skip,
};
use sanic_store::{Decided, RowFacts};

use crate::status::Tag;

/// How long ago `at` was, e.g. `3h ago`, with the time itself on hover.
/// Nothing if `at` isn't a time.
pub fn since(now: SystemTime, at: &str) -> Markup {
    html! {
        @if let Some(then) = parse_rfc3339(at) {
            time.ago datetime=(at) title=(at) {
                @match ago(now, then).as_str() {
                    "now" => "just now",
                    ago => { (ago) " ago" }
                }
            }
        }
    }
}

/// An element id for `what` about `key`, as `owner/name#N`: names with
/// hyphens in them can't run together.
pub(crate) fn id(what: &str, key: &PrKey) -> String {
    format!("{what}-{key}")
}

/// The gold ring of what needs you, filled for a PR with news. `says` is its
/// accessible name and its hover, unless words beside it say so already.
pub(crate) fn ring(filled: bool, says: Option<&str>) -> Markup {
    html! {
        span.goldring.new[filled] role=[says.map(|_| "img")] aria-label=[says] title=[says]
            aria-hidden=[says.is_none().then_some("true")] {}
    }
}

/// The author `name` of a PR, in gold for a `preferred` one, which its hover
/// and a screen reader say in words.
pub(crate) fn author(name: &str, preferred: bool) -> Markup {
    html! {
        @if preferred {
            span.pref title="Preferred author" { (name) span.vh { ", preferred author" } }
        } @else {
            (name)
        }
    }
}

/// A reviewer's verdict, as a mark with its word on hover.
fn mark(stance: Stance) -> Markup {
    let (class, mark) = match stance {
        Stance::Approved => ("ap", "✓"),
        Stance::ChangesRequested => ("rc", "✗"),
        Stance::Commented => ("cm", "○"),
    };
    html! { span.vm.(class) aria-label=(stance.word()) title=(stance.word()) { (mark) } }
}

/// `n` and the word for that many, e.g. `2 pushes`.
pub fn plural(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The lead's status tag and reason, with a popover of what's behind it: the latest run, why the
/// PR is skipped, its drafts by status, and a failed run's whole error.
pub struct LeadPop<'a> {
    pub key: &'a PrKey,
    pub tag: &'a Tag,
    pub facts: Option<&'a RowFacts>,
    /// The latest run's status and error, if it has run.
    pub status: Option<&'a str>,
    pub error: Option<&'a str>,
    /// The latest run succeeded finding nothing new since the one it
    /// resumed.
    pub no_update: bool,
    pub skip: Option<&'a Skip>,
    /// The status shown for a review waiting out the quiet period.
    pub waiting: Option<&'a str>,
    /// Nothing is queued for it, as its author isn't in
    /// `auto_review_authors`: the author.
    pub not_queued: Option<&'a str>,
    /// Whose review cleared the request for it, if nobody has approved it;
    /// the note says so in place of why no review runs.
    pub request_cleared: Option<ClearedBy>,
    /// What to say of the approval of your own PR, if the chip can't.
    pub approved: Option<&'static str>,
    /// Manual reviews hold its latest run, queued, by the profile it was
    /// queued under.
    pub manual_reviews: bool,
    /// Its PR's `.claude` hold, which holds that run whatever manual
    /// reviews say: for good, or while its head is checked.
    pub claude_hold: Option<&'a ClaudeHold>,
    /// Where to watch the latest run's agent, when the lead is that run's
    /// queued or running word.
    pub output: Option<String>,
    /// The id of the folded `.claude` warning under the row, when the
    /// tag is that hold's chip: the tag is then a button that opens it.
    pub opens_hold: Option<String>,
    /// Your own PR's local copies, as rows; see [`crate::local`].
    pub local: Option<Markup>,
    pub now: SystemTime,
}

impl LeadPop<'_> {
    pub fn render(&self) -> Markup {
        let pid = id("lead", self.key);
        let facts = self.facts;
        let times = facts.and_then(|f| f.latest_run.as_ref());
        let time = |at: Option<&String>| {
            html! { @if let Some(at) = at { " " (since(self.now, at)) } }
        };
        let run = html! {
            @if let Some(waiting) = self.waiting {
                "waiting out the quiet period: " (waiting)
            } @else {
                @match self.status {
                    None => "none yet",
                    Some("queued") => {
                        "queued" (time(times.map(|t| &t.queued_at)))
                        @if self.claude_hold.is_some_and(|h| !h.findings.is_empty()) {
                            "; held until you start it (r), since the PR changes .claude"
                        } @else if self.claude_hold.is_some_and(ClaudeHold::warns) {
                            "; held until you start it (r), since checking it for .claude changes failed"
                        } @else if self.manual_reviews {
                            "; manual reviews hold it until you start it (r)"
                        } @else if self.claude_hold.is_some_and(ClaudeHold::waits) {
                            "; waits until its head is checked for .claude changes"
                        } @else {
                            "; it starts when a slot is free"
                        }
                    }
                    Some("running") => {
                        "started" (time(times.and_then(|t| t.started_at.as_ref())))
                    }
                    Some("succeeded") if self.no_update => {
                        "no update since the review it resumed, finished"
                        (time(times.and_then(|t| t.finished_at.as_ref())))
                    }
                    Some("succeeded") => {
                        "succeeded, finished" (time(times.and_then(|t| t.finished_at.as_ref())))
                    }
                    Some("superseded") => "superseded: replaced before it finished",
                    Some("cancelled") => "cancelled: you stopped it",
                    Some(status) => {
                        (status) (time(times.and_then(|t| t.finished_at.as_ref())))
                    }
                }
            }
        };
        let decided = facts.and_then(|f| f.decided.as_ref());
        html! {
            span.pp tabindex="0" aria-describedby=(pid) {
                @if let Some(hold) = &self.opens_hold {
                    button.holdchip type="button" aria-expanded="false" aria-controls=(hold)
                        title="Show why it's held" data-hold-toggle {
                        (self.tag.render_tag())
                    }
                } @else if let Some(output) = &self.output {
                    a href=(output) title="watch the agent's output" { (self.tag.render_tag()) }
                } @else {
                    (self.tag.render_tag())
                }
                span.pop role="tooltip" id=(pid) {
                    table {
                        @if let Some(by) = self.request_cleared {
                            tr { td.when { "status" } td { (by.note()) } }
                        } @else if let Some(note) = self.approved {
                            tr { td.when { "status" } td { (note) } }
                        } @else if let Some(skip) = self.skip {
                            tr { td.when { "status" } td { (skip_words(skip)) } }
                        } @else if let Some(author) = self.not_queued {
                            tr {
                                td.when { "status" }
                                td {
                                    "Nothing is queued: " (author) " isn't in "
                                    code { "auto_review_authors" } ". Review now starts a review."
                                }
                            }
                        }
                        tr { td.when { "review run" } td { (run) } }
                        @if let Some(decided) = decided.filter(|d| has_drafts(d)) {
                            tr { td.when { "drafts" } td { (self.drafts(decided)) } }
                        }
                        @if let Some(local) = &self.local { (local) }
                    }
                    @if let Some(error) = self.error {
                        pre.error.perr { (error) }
                    }
                }
            }
        }
    }

    fn drafts(&self, d: &Decided) -> Markup {
        let mut parts: Vec<Markup> = Vec::new();
        if d.pending > 0 {
            parts.push(html! { span.cnt { (d.pending) " pending" } });
        }
        if d.accepted > 0 {
            parts.push(html! { span.sig.post { (d.accepted) " accepted, not posted" } });
        }
        if d.dismissed > 0 {
            parts.push(html! { span.sig.decided { (d.dismissed) " dismissed by the agent" } });
        }
        if d.rejected > 0 {
            let all = d.pending + d.accepted + d.posted + d.dismissed == 0;
            parts.push(html! {
                span.sig.decided { @if all && d.rejected > 1 { "all " } (d.rejected) " rejected" }
            });
        }
        if d.posted > 0 {
            parts.push(html! {
                span.sig.decided {
                    (d.posted) " posted"
                    @if let Some(at) = &d.posted_at { " " (since(self.now, at)) }
                }
            });
        }
        html! {
            @for (i, part) in parts.iter().enumerate() {
                @if i > 0 { " · " }
                (part)
            }
        }
    }
}

fn has_drafts(d: &Decided) -> bool {
    d.pending + d.accepted + d.rejected + d.posted + d.dismissed > 0
}

/// Why a PR isn't reviewed automatically, in a sentence.
fn skip_words(skip: &Skip) -> Markup {
    html! {
        @match skip {
            Skip::Approved => {
                "not reviewed automatically: you approved it, and your approval still stands \
                 (a re-request or a dismissed approval brings reviews back)"
            }
            Skip::Archived => "archived by you: not reviewed automatically",
            Skip::Author { login, .. } => {
                "not listed or reviewed automatically: " code { "authors" }
                " excludes " code { (login) }
            }
            Skip::Draft => "not reviewed automatically: it's a draft PR",
            Skip::Reviewed { .. } => {
                "not reviewed automatically: someone reviewed the current head (see reviewed by)"
            }
            Skip::Title { pattern } => {
                "not reviewed automatically: the title matches " code { (pattern) }
            }
        }
    }
}

/// Who reviewed the PR, each with their verdict, and a popover with each
/// one's latest review. Always shown: "no reviews" says so, as plain text
/// with no popover.
pub struct ReviewedBy<'a> {
    pub key: &'a PrKey,
    pub me: &'a str,
    pub head: &'a str,
    pub facts: Option<&'a RowFacts>,
    pub now: SystemTime,
    /// The PR is merged, closed or gone, or isn't polled, so the pushes since
    /// your review ask nothing of you, and only the popover counts them.
    pub settled: bool,
}

impl ReviewedBy<'_> {
    pub fn render(&self) -> Markup {
        let pid = id("rb", self.key);
        let reviewers = self.facts.map_or(&[][..], |f| &f.reviewers[..]);
        let you = reviewers.iter().find(|r| is_login(&r.login, self.me));
        let since_yours = you.map_or(0, |r| r.pushes_since);
        if reviewers.is_empty() {
            return html! { span.norev { "no reviews" } };
        }
        html! {
            span.rb tabindex="0" aria-describedby=(pid) {
                (self.names(reviewers))
                @if since_yours > 0 && !self.settled {
                    " " span.dim { "·" } " "
                    span.since { (plural(since_yours, "push", "pushes")) " since your review" }
                }
                span.pop role="tooltip" id=(pid) { (self.popover(reviewers)) }
            }
        }
    }

    fn who(&self, r: &Reviewer) -> Markup {
        let name = if is_login(&r.login, self.me) {
            "you".to_owned()
        } else {
            format!("@{}", r.login)
        };
        html! {
            span.who.stale[!r.on_head()]
                title=[(!r.on_head()).then_some("before the latest push")] {
                (name) (mark(r.stance))
            }
        }
    }

    /// `N others`, then one mark for each verdict among them.
    fn others(others: &[&Reviewer]) -> Markup {
        let mut stances: Vec<Stance> = others.iter().map(|r| r.stance).collect();
        stances.sort();
        stances.dedup();
        let n = u32::try_from(others.len()).unwrap_or(u32::MAX);
        html! {
            span.others { (plural(n, "other", "others")) }
            " (" @for stance in stances { (mark(stance)) } ")"
        }
    }

    /// Who reviewed it, `reviewers` being at least one.
    fn names(&self, reviewers: &[Reviewer]) -> Markup {
        let you = reviewers.iter().find(|r| is_login(&r.login, self.me));
        let others: Vec<&Reviewer> = reviewers
            .iter()
            .filter(|r| !is_login(&r.login, self.me))
            .collect();
        html! {
            span.lbl { "reviewed by " }
            @if let Some(you) = you {
                (self.who(you))
                @match others.as_slice() {
                    [] => {}
                    [other] => { " and " (self.who(other)) }
                    others => { " and " (Self::others(others)) }
                }
            } @else {
                @match others.as_slice() {
                    [] => {}
                    [one] => (self.who(one)),
                    [one, two] => { (self.who(one)) " and " (self.who(two)) }
                    [first, rest @ ..] => { (self.who(first)) " + " (Self::others(rest)) }
                }
            }
        }
    }

    fn popover(&self, reviewers: &[Reviewer]) -> Markup {
        let short: String = self.head.chars().take(7).collect();
        let seen = self.facts.and_then(|f| f.head_seen_at.as_deref());
        html! {
            div.ph {
                "head " b.mono { (short) }
                @if let Some(seen) = seen { ", first seen " (since(self.now, seen)) }
            }
            table {
                    @for r in reviewers {
                        tr {
                            td {
                                b {
                                    @if is_login(&r.login, self.me) { "you" }
                                    @else { "@" (r.login) }
                                }
                            }
                            td { (mark(r.stance)) " " (r.stance.word()) }
                            td.when {
                                time datetime=(r.submitted_at) { (r.submitted_at) }
                                " · " (since(self.now, &r.submitted_at))
                            }
                            td {
                                @if r.on_head() {
                                    span.head { "on the latest push" }
                                } @else {
                                    span.before {
                                        "before the latest push · "
                                        (plural(r.pushes_since, "push", "pushes")) " since"
                                    }
                                }
                            }
                        }
                    }
                }
        }
    }
}
