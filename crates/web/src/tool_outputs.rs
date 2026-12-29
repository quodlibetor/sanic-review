//! Tool outputs: each call of a data tool, with what its command says as it says
//! it, so that a login it waits for is seen in time.
//!
//! What it says may be anyone's text, as logs hold, so it's shown as nothing but
//! text. Only its `https:` addresses are links.

use std::sync::Arc;

use axum::{
    Router,
    extract::{Path, Query, State},
    routing::get,
};
use color_eyre::eyre::Result;
use maud::{Markup, html};
use sanic_core::{label::clean_output, pr::PrKey};
use sanic_runner::outputs::{Heard, Outputs, Said, Stage};
use sanic_store::CallOnRecord;
use serde::Deserialize;
use tracing::warn;

use crate::{
    App, Error, PrPath, Shared, context,
    page::{self, Kind},
    pr::{crumb, when},
    pr_href, transcript,
};

/// The most calls one answer lists, newest first.
const MAX_CALLS: u32 = 50;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/tool-outputs", get(page))
        .route("/tool-outputs/new", get(newer))
        .route("/tool-outputs/{call}", get(one))
        .route("/pr/{owner}/{name}/{number}/tool-calls", get(strip_part))
}

#[derive(Debug, Deserialize)]
pub struct Which {
    /// Only this run's, its chats' included.
    run: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct After {
    run: Option<i64>,
    /// The newest call the page has.
    after: i64,
}

/// Where `run`'s calls are listed.
pub fn href(run: i64) -> String {
    format!("/tool-outputs?run={run}")
}

fn outputs(app: &App) -> Arc<Outputs> {
    Outputs::in_data_dir(&app.data_dir)
}

async fn page(
    State(app): State<Shared>,
    Query(which): Query<Which>,
) -> std::result::Result<Markup, Error> {
    let calls = listed(&app, which.run, 0).map_err(Error::internal)?;
    let newest = calls.first().map_or(0, |(call, _)| call.id);
    let content = html! {
        div #toolcalls {
            h1 { "Tool outputs" }
            p.meta {
                "What your data tools' commands say, as they say it. Agents get less: no "
                "address from stderr, which may log you in."
                @if which.run.is_some() {
                    " These are one run's. " a href="/tool-outputs" { "Every run's" }
                }
            }
            (follow(which.run, newest))
            @for (call, stage) in &calls { (shown(&app, call, *stage, false).await) }
            @if calls.len() == MAX_CALLS as usize { p.dim { "Older calls aren't listed." } }
        }
    };
    let of = calls.first().filter(|_| which.run.is_some());
    let crumb = of.map_or_else(|| html! { "every PR" }, |(call, _)| crumb(&call.key));
    Ok(page::layout_in(
        &app,
        Kind::Other,
        "Tool outputs",
        &[crumb, html! { "tool outputs" }],
        &content,
    ))
}

/// What brings in the calls after `newest`, above the ones the page has.
fn follow(run: Option<i64>, newest: i64) -> Markup {
    let run = run.map_or_else(String::new, |run| format!("&run={run}"));
    html! {
        div #tool-calls-new hx-get={ "/tool-outputs/new?after=" (newest) (run) }
            hx-trigger=(crate::live::TRIGGER) hx-swap="outerHTML" {
            @if newest == 0 { p.dim { "No agent has called a data tool yet." } }
        }
    }
}

/// The calls the page doesn't have yet.
async fn newer(
    State(app): State<Shared>,
    Query(from): Query<After>,
) -> std::result::Result<Markup, Error> {
    let calls = listed(&app, from.run, from.after).map_err(Error::internal)?;
    Ok(html! {
        (follow(from.run, calls.first().map_or(from.after, |(call, _)| call.id)))
        @for (call, stage) in &calls { (shown(&app, call, *stage, true).await) }
    })
}

/// One call with its output. One that's gone, as another attempt at its run
/// removes them, answers with nothing, which ends its rereads.
async fn one(State(app): State<Shared>, Path(id): Path<i64>) -> std::result::Result<Markup, Error> {
    let call = app.store().data_call(id).map_err(Error::internal)?;
    let call = staged(&app, call.into_iter().collect()).map_err(Error::internal)?;
    Ok(html! {
        @for (call, stage) in &call { (shown(&app, call, *stage, true).await) }
    })
}

/// The newest calls after the one recorded as `after`.
fn listed(app: &App, run: Option<i64>, after: i64) -> Result<Vec<Staged>> {
    let calls = app.store().data_calls(run, after, MAX_CALLS)?;
    staged(app, calls)
}

/// A call, with where it is unless it's over.
type Staged = (CallOnRecord, Option<Stage>);

/// Where each of `calls`, as just read, is.
fn staged(app: &App, calls: Vec<CallOnRecord>) -> Result<Vec<Staged>> {
    // After the store: one is going from when it's on record until its end is.
    let going = outputs(app).going();
    let mut staged = Vec::with_capacity(calls.len());
    for call in calls {
        let stage = going.iter().find(|going| going.call == call.id);
        let stage = stage.map(|going| going.stage);
        // One that ended since it was read says how now.
        let ended = stage.is_none() && call.call.error.as_deref() == Some(context::CUT_SHORT);
        let again = if ended {
            app.store().data_call(call.id)?
        } else {
            None
        };
        staged.push((again.unwrap_or(call), stage));
    }
    Ok(staged)
}

/// A call, which rereads itself while it's going. Its output is read if it's to
/// be `open`, as one that's going is, and else once it's opened.
async fn shown(app: &App, on: &CallOnRecord, stage: Option<Stage>, open: bool) -> Markup {
    let CallOnRecord { id, run, key, call } = on;
    let from = format!("/tool-outputs/{id}");
    let going = stage.is_some();
    let error = call.error.as_deref();
    let heard = if open || going {
        Some(read(app, *run, *id, key).await)
    } else {
        None
    };
    html! {
        article.toolcall #{ "call-" (id) } hx-get=[going.then_some(&from)]
            hx-trigger=[going.then_some(crate::live::TRIGGER)]
            hx-swap=[going.then_some("outerHTML")] {
            p {
                @match stage {
                    Some(Stage::Waiting) => span.stag.t-wait { "waiting its turn" },
                    Some(Stage::Running(since)) => {
                        span.stag.t-run {
                            "running " (transcript::elapsed(since.elapsed().as_secs()))
                        }
                    }
                    None => (ended(error)),
                }
                " " code { b { (context::text(&call.tool)) } }
                " for " a href={ (pr_href(key)) "?run=" (run) } { (key.repo) "#" (key.number) }
                @if call.chat.is_some() { ", in a chat" }
                " " span.dim { (when(&call.asked_at)) }
            }
            p { code { (context::text(&call.arguments)) } }
            @if let Some(heard) = heard {
                @match heard {
                    Ok(heard) if !heard.is_empty() => {
                        details open {
                            summary #{ "output-" (id) } { "Output" }
                            (said("stderr", &heard.stderr, true))
                            (said("stdout", &heard.stdout, false))
                        }
                    }
                    Ok(_) if going => p.dim { "It has said nothing yet." },
                    Ok(_) => p.dim { "It said nothing, or didn't run." },
                    Err(()) => p.error { "What it said can't be read; serve's log says why." },
                }
            } @else {
                details {
                    summary #{ "output-" (id) } { "Output" }
                    p.dim hx-get=(from) hx-trigger="intersect once" hx-target="closest article"
                        hx-swap="outerHTML" { "Loading…" }
                }
            }
        }
    }
}

/// How a call that's over ended.
fn ended(error: Option<&str>) -> Markup {
    let Some(error) = error else {
        return html! { span.stag.t-good { "done" } };
    };
    let said = match error.split_once(": ").map_or(error, |(code, _)| code) {
        "command_failed" => "failed",
        "timed_out" => "timed out",
        "cut_short" | "run_over" | "chat_over" => "cut short",
        _ => "not run",
    };
    html! {
        span.stag.(context::refusal_tone(error)) { (said) }
        " " (context::text(&context::why(error))) " ·"
    }
}

/// What `call` has said so far, or that it can't be read, which is logged.
async fn read(app: &App, run: i64, call: i64, key: &PrKey) -> std::result::Result<Heard, ()> {
    let outputs = outputs(app);
    let read = tokio::task::spawn_blocking(move || outputs.read(run, call));
    let read = read.await.map_err(color_eyre::Report::from).flatten();
    match read {
        Ok(heard) => Ok(heard.unwrap_or_default()),
        Err(err) => {
            warn!(url = %key.url(), "not showing what a data tool said: {err:?}");
            Err(())
        }
    }
}

/// One of its outputs. `end`: it's the start of it that's missing if it's cut.
fn said(name: &str, said: &Said, end: bool) -> Markup {
    html! {
        @if !said.text.is_empty() {
            h3 { (name) }
            @if said.cut && end { p.dim { "It said more before this." } }
            pre { (linked(&clean_output(&said.text))) }
            @if said.cut && !end { p.dim { "It had more to say, and was stopped here." } }
        }
    }
}

/// `text` with its `https:` addresses as links, which show all of the address.
fn linked(text: &str) -> Markup {
    const SCHEME: &str = "https://";
    let in_address = |c: char| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '<' | '>' | '`');
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(SCHEME) {
        let (before, from) = rest.split_at(at);
        let end = from.find(|c| !in_address(c)).unwrap_or(from.len());
        // What a sentence or brackets around it add isn't of it.
        let address = from[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
        let (address, after) = from.split_at(address.len().max(SCHEME.len()));
        parts.push((before, address));
        rest = after;
    }
    html! {
        @for (before, address) in parts {
            (before)
            @if address.len() > SCHEME.len() {
                a href=(address) target="_blank" rel="noopener noreferrer nofollow" { (address) }
            } @else { (address) }
        }
        (rest)
    }
}

/// The strip's part about the PR's data tools: which of them is running, and
/// where its calls' outputs are. `None` for a PR whose agents had none.
pub fn segment(app: &App, key: &PrKey) -> Option<Markup> {
    let going = outputs(app).going();
    let going: Vec<_> = going.iter().filter(|going| going.key == *key).collect();
    let (given, last) = match app.store().pr_data_calls(key) {
        Ok(read) => read,
        Err(err) => {
            warn!(url = %key.url(), "reading the PR's data tool calls failed: {err:?}");
            return None;
        }
    };
    if !given && last.is_none() {
        return None;
    }
    let from = format!("{}/tool-calls", pr_href(key));
    Some(html! {
        span #tool-calls hx-get=(from) hx-trigger=(crate::live::TRIGGER) hx-swap="outerHTML" {
            @if let Some(one) = going.last() {
                span.running {
                    "⟳ " code { (context::text(&one.tool)) }
                    @match one.stage {
                        Stage::Waiting => " is waiting its turn",
                        Stage::Running(_) => " is running",
                    }
                    @if going.len() > 1 { ", and " (going.len() - 1) " more" }
                }
                " → " a href=(href(one.run)) { "its output" }
            } @else if let Some(run) = last {
                a href=(href(run)) { "Tool outputs" }
            }
        }
    })
}

async fn strip_part(
    State(app): State<Shared>,
    Path(path): Path<PrPath>,
) -> std::result::Result<Markup, Error> {
    let key = path.key()?;
    Ok(segment(&app, &key).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_addresses_are_links_and_theyre_shown_whole() {
        let link = |a: &str| {
            format!(
                "<a href=\"{a}\" target=\"_blank\" rel=\"noopener noreferrer nofollow\">{a}</a>"
            )
        };
        for (text, shown) in [
            (
                "Open https://sso.example/a?b=c.\nx",
                format!("Open {}.\nx", link("https://sso.example/a?b=c")),
            ),
            (
                "(https://a.example/) https://b.example",
                format!(
                    "({}) {}",
                    link("https://a.example/"),
                    link("https://b.example")
                ),
            ),
            (
                "https://a.example/\"onclick=x",
                format!("{}&quot;onclick=x", link("https://a.example/")),
            ),
            // One that isn't what it looks like stops where that shows.
            (
                "https://gіthub.com/",
                format!("{}іthub.com/", link("https://g")),
            ),
            (
                "<b>javascript:alert(1)</b> http://a data:x https://",
                "&lt;b&gt;javascript:alert(1)&lt;/b&gt; http://a data:x https://".into(),
            ),
        ] {
            assert_eq!(linked(text).into_string(), shown);
        }
    }
}
