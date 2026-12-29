//! How your local copies of your own open PRs compare with what's pushed:
//! tags beside the status chip, and rows in its popover. They're only said:
//! no list is sorted, counted or filtered by them, and Copy for Slack leaves
//! them out.
//!
//! A PR that isn't polled has none, since what's stored of it to compare with
//! may not be what's pushed.
//!
//! What a checkout's tool says is text from outside, so all of it is shown
//! on one line, cut to a length, with nothing in it a link.

use std::{sync::Arc, time::SystemTime};

use axum::{
    Router,
    extract::{Path, State},
    routing::get,
};
use maud::{Markup, html};
use sanic_core::{
    clock::{ago, parse_rfc3339},
    label::visible_text,
    local::{Code, Edited, LocalCopy, LocalTag, Said, StoredPr, tags},
    pr::PrKey,
};

use crate::{
    App, Error, PrPath, Shared, index::is_unpolled, pr_href, status::Tone, threads::excerpt_of,
};

/// The most of a tool's words that's shown, in characters.
const MAX_WORDS: usize = 300;

/// The most of a change's or a branch's name that's shown.
const MAX_NAME: usize = 60;

pub(crate) fn routes() -> Router<Shared> {
    Router::new().route("/pr/{owner}/{name}/{number}/local", get(reread))
}

/// What to say of a PR's local copies.
#[derive(Default)]
pub(crate) struct Shown {
    pub(crate) tags: Markup,
    /// Rows for the status's popover; `None` if no checkout is asked.
    pub(crate) rows: Option<Markup>,
}

/// What to say of your local copies of `key`: nothing unless it's an open PR
/// of yours that's polled.
pub(crate) fn of(app: &App, key: &PrKey) -> Shown {
    let locals = Arc::clone(&app.local.borrow());
    if !locals
        .0
        .iter()
        .any(|a| a.checkout.repos.contains(&key.repo))
    {
        return Shown::default();
    }
    let stored = is_unpolled(app, key).and_then(|unpolled| {
        if unpolled {
            return Ok(None);
        }
        app.store().described(key, &app.me)
    });
    let stored = match stored {
        Ok(Some(stored)) => stored,
        Ok(None) => return Shown::default(),
        Err(err) => {
            tracing::warn!(url = %key.url(), "reading what a local copy is held against failed: {err:?}");
            return Shown::default();
        }
    };
    let said = locals.of(&StoredPr {
        key,
        head_sha: &stored.head_sha,
        title: &stored.title,
        body: &stored.body,
        fetched: stored.fetched_at.as_deref().and_then(parse_rfc3339),
    });
    Shown {
        tags: html! { @for tag in tags(&said) { (render_tag(tag)) } },
        rows: Some(rows(&said, &stored.head_sha, app.clock.now())),
    }
}

/// As quiet as a draft's: it's news about your machine, not the PR.
fn render_tag(tag: LocalTag) -> Markup {
    let (word, tip) = match tag {
        LocalTag::Unpushed => ("Unpushed", "your local copy has more than what's pushed"),
        LocalTag::Differs => ("Local differs", "your local copy isn't what's pushed"),
        LocalTag::Conflict => ("Local conflict", "your local copy has conflicts"),
        LocalTag::Description => (
            "Description differs",
            "your local copy's title or body isn't the PR's",
        ),
    };
    html! { span.stag.mod.(Tone::Wait.class()) title=(tip) { (word) } }
}

/// A row for each checkout with something to say; with none, that there's no
/// local copy.
fn rows(said: &[Said<'_>], head: &str, now: SystemTime) -> Markup {
    let telling = |s: &&Said<'_>| s.copy.is_some() || s.asked.failed.is_some();
    let some = said.iter().any(|s| telling(&s));
    let shown = said.iter().filter(|s| !some || telling(s));
    html! {
        @for said in shown {
            tr.localrow { td.when { "local copy" } td { (row(said, head, now)) } }
        }
    }
}

fn row(said: &Said<'_>, head: &str, now: SystemTime) -> Markup {
    let asked = said.asked;
    let path = visible_text(&asked.checkout.path.to_string_lossy());
    let tool = visible_text(asked.checkout.tool.name());
    let when = |at: SystemTime| match ago(now, at).as_str() {
        "now" => "just now".to_owned(),
        ago => format!("{ago} ago"),
    };
    html! {
        @match (said.copy, &asked.answer) {
            (Some(copy), _) => (compared(copy, said, head)),
            (None, Some(_)) => "none",
            (None, None) if asked.failed.is_some() => "not known",
            (None, None) => "not checked yet",
        }
        div.dim {
            "in " code { (path) }
            @if let Some(answer) = &asked.answer {
                ", checked by " (excerpt_of(&tool, MAX_NAME)) " " (when(answer.at))
            }
        }
        @if let Some(failed) = &asked.failed {
            div.dim {
                "The last check, " (when(failed.at)) ", failed: " (words(&failed.why)) "."
                @if asked.answer.is_some() { " This is from before." }
            }
        }
    }
}

/// How `copy` compares, in a sentence or two.
fn compared(copy: &LocalCopy, said: &Said<'_>, head: &str) -> Markup {
    let how = match copy.code {
        Code::Same => "the same as what's pushed",
        Code::Rebased => "the same changes as what's pushed, on another base",
        Code::Ahead => "has all that's pushed, and more",
        Code::Behind => "what's pushed has all of it, and more",
        Code::Changed => "differs from what's pushed",
        Code::Conflict => "has conflicts",
        Code::Unknown => "couldn't be compared with what's pushed",
    };
    let name = copy.change.as_deref().filter(|name| !name.is_empty());
    html! {
        (how)
        @if let Some(reason) = &copy.reason { ": " (words(reason)) }
        // A conflict is one whatever it was compared with.
        @if said.outdated && copy.code != Code::Conflict && let Some(pushed) = &copy.pushed_head {
            div {
                "Out of date: compared with " code { (short(pushed)) } ", and the PR is at "
                code { (short(head)) } ". Fetch in the checkout, or refresh if you've just pushed."
            }
        }
        @if let Some(which) = edited(said.edited) { div { "Its " (which) " from the PR's." } }
        @if name.is_some() || copy.commit.is_some() || copy.copies.is_some_and(|n| n > 1) {
            div.dim {
                @if let Some(name) = name { code { (excerpt_of(&visible_text(name), MAX_NAME)) } " " }
                @if let Some(commit) = &copy.commit { "at " code { (short(commit)) } }
                @if let Some(copies) = copy.copies.filter(|n| *n > 1) {
                    ", one of " (copies) " local copies"
                }
            }
        }
    }
}

fn edited(edited: Edited) -> Option<&'static str> {
    match (edited.title, edited.body) {
        (true, true) => Some("title and body differ"),
        (true, false) => Some("title differs"),
        (false, true) => Some("body differs"),
        (false, false) => None,
    }
}

/// A sentence of a tool's, less the stop it may end with.
fn words(text: &str) -> String {
    let flat = excerpt_of(text, MAX_WORDS);
    visible_text(flat.trim_end_matches('.'))
}

fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The PR page's part of it, which rereads itself: the tags, or "Local copy"
/// with none, over a popover of the rows.
pub(crate) fn on_page(app: &App, key: &PrKey) -> Markup {
    let shown = of(app, key);
    let from = format!("{}/local", pr_href(key));
    html! {
        span #prlocal hx-get=(from) hx-trigger=(crate::live::TRIGGER) hx-swap="outerHTML" {
            @if let Some(rows) = &shown.rows {
                @let quiet = shown.tags.0.is_empty();
                span.pp tabindex="0" aria-describedby="prlocalpop" {
                    span.localtags {
                        @if quiet { span.dim { "Local copy" } } @else { (shown.tags) }
                    }
                    span.pop role="tooltip" id="prlocalpop" { table { (rows) } }
                }
            }
        }
    }
}

async fn reread(State(app): State<Shared>, Path(path): Path<PrPath>) -> Result<Markup, Error> {
    Ok(on_page(&app, &path.key()?))
}
