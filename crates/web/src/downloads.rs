//! What a run waits for from GitHub or crates.io, in its log: how far each download is, and
//! a button to start one over.
//!
//! Two blocks, each rereading itself: what the run starts with comes before
//! its agent's output, and what its agent asked for after.

use std::time::Duration;

use axum::{
    Form,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Redirect, Response},
};
use maud::{Markup, html};
use sanic_core::pr::PrKey;
use sanic_runner::{
    downloads::{Again, Fetch, Got, Line, Lines, What},
    progress::Phase,
};
use sanic_store::ReviewRun;
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, Shared,
    output::{self, Found},
    page::{self, countdown},
    submit::RunPath,
    transcript,
};

/// How long nothing may come before a line says so, rather than how fast it
/// came last.
const SILENT: Duration = Duration::from_secs(4);

#[derive(Debug, Deserialize)]
pub struct Which {
    /// What its agent asked for, rather than what it starts with.
    #[serde(default)]
    asked: u8,
}

#[derive(Debug, Deserialize)]
pub struct Retry {
    id: u64,
    /// The attempt the page showed, so an old page, or a second click, doesn't
    /// drop the one after.
    attempt: u32,
    #[serde(default)]
    asked: u8,
}

/// `run`'s lines, from memory or else as they were when it was over.
fn lines(app: &App, run: &ReviewRun) -> Result<Lines, Error> {
    // What an earlier attempt at it waited for says nothing of this one.
    if run.status == "queued" {
        return Ok(Lines::default());
    }
    if let Some(lines) = app.control.downloads(run.id) {
        return Ok(lines);
    }
    let kept = app.store().run_downloads(run.id).map_err(Error::internal)?;
    Ok(Lines {
        lines: kept.into_iter().map(Line::from).collect(),
        left: None,
    })
}

fn base(key: &PrKey, run: i64) -> String {
    format!("{}/runs/{run}/downloads", crate::pr_href(key))
}

/// Where a [`block`] goes, which it loads into on `trigger`.
pub fn loading(key: &PrKey, run: i64, asked: bool, trigger: &str) -> Markup {
    let part = u8::from(asked);
    html! {
        div.dls id={ "downloads-" (run) "-" (part) } hx-get={ (base(key, run)) "?asked=" (part) }
            hx-trigger=(trigger) hx-swap="outerHTML" {}
    }
}

/// One of the two blocks of `run`'s log.
pub fn block(app: &App, key: &PrKey, run: &ReviewRun, asked: bool) -> Result<Markup, Error> {
    let Lines { lines, left } = lines(app, run)?;
    let lines: Vec<_> = lines.iter().filter(|line| line.asked == asked).collect();
    let going = |line: &&Line| line.fetch.as_ref().is_some_and(|f| f.ended.is_none());
    let live = output::live(run) || lines.iter().any(going);
    let left = left.filter(|_| !asked && !lines.is_empty());
    let base = base(key, run.id);
    let part = u8::from(asked);
    Ok(html! {
        div.dls id={ "downloads-" (run.id) "-" (part) }
            hx-get=[live.then(|| format!("{base}?asked={part}"))]
            hx-trigger=[live.then_some(crate::live::TRIGGER)] hx-swap="outerHTML" {
            @for line in &lines {
                div.dl {
                    div.dl-what {
                        (page::outbound(None, &line.what.url(), None, &line.what.to_string()))
                        " " (words(line, left.is_some()))
                    }
                    @if let Some(fetch) = &line.fetch && fetch.can_retry {
                        form method="post" action={ (base) "/retry" } hx-post={ (base) "/retry" }
                            hx-target="closest .dls" hx-swap="outerHTML" {
                            (page::csrf_field(app))
                            input type="hidden" name="id" value=(fetch.id);
                            input type="hidden" name="attempt" value=(fetch.attempt);
                            input type="hidden" name="asked" value=(part);
                            button.dl-retry type="submit"
                                aria-label={ "Retry downloading " (line.what) }
                                title="Drops this attempt, if it's still going, and starts over on a new connection" {
                                "Retry"
                            }
                        }
                    }
                }
            }
            @if let Some(left) = left {
                div.dl-until {
                    "In " (countdown(left.as_secs())) " the review starts without what isn't here by then."
                }
            }
        }
    })
}

/// How far `line` is. `waits`: its run hasn't started without it yet.
fn words(line: &Line, waits: bool) -> Markup {
    let fetch = line.fetch.as_ref();
    let done = fetch.is_some_and(|fetch| fetch.ended == Some(Ok(())));
    let going = fetch.filter(|fetch| fetch.ended.is_none());
    html! {
        @match &line.got {
            Got::Yes => span.dl-ok { (downloaded(fetch)) },
            Got::NotYet => {
                @if let Some(fetch) = going { (progress(fetch)) }
                @else if line.waits { "waiting, since something else is using sanic-review's copy" }
                @else if let Some(Err(why)) = fetch.and_then(|fetch| fetch.ended.as_ref()) {
                    span.dl-bad { "failed: " (why) }
                }
                @else if done { (downloaded(fetch)) " · " (setting_up(&line.what)) }
                @else { "looking it up on " (line.what.host()) }
            },
            Got::Without { why, .. } if waits && going.is_some() => {
                @if let Some(fetch) = going { (progress(fetch)) }
                " · started over, since " (why)
            },
            Got::Without { why, older } => {
                span.dl-bad {
                    @match (waits, older) {
                        (true, false) => "failed: ",
                        (true, true) => "failed, so there's only an older copy: ",
                        (false, false) => "reviewed before this finished downloading: ",
                        (false, true) => "reviewed with an older copy, before this finished downloading: ",
                    }
                    (why)
                }
                @if done {
                    " · here now, for "
                    @if line.asked { "when its agent asks again" } @else { "later reviews" }
                    ": " (downloaded(fetch))
                }
                @else if waits { " · this review still gets it if a retry is done in time" }
                @else {
                    @if let Some(fetch) = going { " · " (progress(fetch)) }
                    @if fetch.is_some_and(|fetch| fetch.can_retry) {
                        @if line.asked { " · its agent gets a retry only if it asks again" }
                        @else { " · a retry is for later reviews, and this one only if its agent asks for it" }
                    }
                }
            },
            Got::Over => {
                "the review ended before it was here"
                @if let Some(fetch) = going { " · " (progress(fetch)) }
            },
        }
    }
}

/// What's done with a download once it's here.
fn setting_up(what: &What) -> &'static str {
    match what {
        What::Repo { .. } => "checking it out",
        What::Crate { .. } => "unpacking it",
    }
}

/// What came of a download that's done.
fn downloaded(fetch: Option<&Fetch>) -> Markup {
    let Some(fetch) = fetch else {
        return html! { "ready" };
    };
    html! {
        "downloaded"
        @if let Some(received) = fetch.progress.received { " " (size(received)) }
        " in " (transcript::elapsed(fetch.took.as_secs()))
        @if fetch.attempt > 1 { " · " (fetch.attempt) " attempts" }
    }
}

/// How far a download under way is.
fn progress(fetch: &Fetch) -> Markup {
    let at = fetch.progress;
    html! {
        @match at.phase {
            Phase::Preparing => { (fetch.what.host()) " is preparing it" },
            Phase::Receiving => {
                "downloading "
                @if let Some(percent) = at.percent {
                    progress max="100" value=(percent) {} " " (percent) "%"
                }
                @if let Some(received) = at.received { " · " (size(received)) }
                @if fetch.silent >= SILENT {
                    " · nothing for " (transcript::elapsed(fetch.silent.as_secs()))
                } @else if let Some(speed) = at.speed { " · " (size(speed)) "/s" }
            },
            Phase::Resolving => {
                "unpacking" @if let Some(percent) = at.percent { " " (percent) "%" }
                @if let Some(received) = at.received { " · " (size(received)) }
            },
        }
        " · " (transcript::elapsed(fetch.took.as_secs()))
        @if fetch.attempt > 1 {
            " · attempt " (fetch.attempt)
            @match fetch.again {
                Some(Again::Slow(Some(speed))) => { ", since it crawled at " (size(speed)) "/s" },
                Some(Again::Slow(None)) => ", since nothing came",
                Some(Again::Broke(why)) => { ", since " (why) },
                Some(Again::Asked) => ", as you asked",
                None => {}
            }
        }
    }
}

/// `1.5 MiB`.
#[allow(clippy::cast_precision_loss, reason = "it's rounded anyway")]
fn size(bytes: u64) -> String {
    const UNITS: [&str; 3] = ["KiB", "MiB", "GiB"];
    let mut n = bytes as f64 / 1024.0;
    let mut unit = 0;
    while n >= 1000.0 && unit + 1 < UNITS.len() {
        n /= 1024.0;
        unit += 1;
    }
    if n < 10.0 {
        format!("{n:.1} {}", UNITS[unit])
    } else {
        format!("{n:.0} {}", UNITS[unit])
    }
}

/// A block again. A run or PR that's gone answers with one that stops.
pub async fn fragment(
    State(app): State<Shared>,
    Path(path): Path<RunPath>,
    Query(which): Query<Which>,
) -> Result<Markup, Error> {
    match output::find(&app, &path.pr(), path.run)? {
        Some(Found { key, run, .. }) => block(&app, &key, &run, which.asked != 0),
        None => Ok(html! { div.dls {} }),
    }
}

/// Starts one of the run's downloads over. Nothing is sent but the fetch, and a
/// page that's out of date changes nothing.
pub async fn retry(
    State(app): State<Shared>,
    Path(path): Path<RunPath>,
    headers: HeaderMap,
    Form(form): Form<Retry>,
) -> Result<Response, Error> {
    let Some(Found { key, run, .. }) = output::find(&app, &path.pr(), path.run)? else {
        return Err(Error::NotFound("no such run for this PR".into()));
    };
    let fetches = lines(&app, &run)?.lines.into_iter().filter_map(|l| l.fetch);
    let its_own = fetches.into_iter().any(|fetch| fetch.id == form.id);
    if its_own && app.control.retry_download(form.id, form.attempt) {
        info!(url = %key.url(), run = run.id, "a download is started over");
    }
    if headers.contains_key("hx-request") {
        return Ok(block(&app, &key, &run, form.asked != 0)?.into_response());
    }
    Ok(Redirect::to(&output::href(&key, run.id)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_short() {
        for (bytes, said) in [
            (0, "0.0 KiB"),
            (90 * 1024, "90 KiB"),
            (1000 * 1024, "1.0 MiB"),
            (1536 * 1024, "1.5 MiB"),
            (5000 * 1024 * 1024, "4.9 GiB"),
            (u64::MAX, "17179869184 GiB"),
        ] {
            assert_eq!(size(bytes), said);
        }
    }
}
