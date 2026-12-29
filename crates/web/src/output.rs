//! A run's agent output: its transcript rendered on a page, followed live
//! while the run runs, and its prompt and system prompt as text.
//!
//! The page polls a fragment with the byte offset it has read up to; the
//! server answers with the complete lines after it and a new tail holding
//! the next offset. Files are only ever the run's own, by fixed name; see
//! [`run_files`].

use std::time::SystemTime;

use axum::{
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use maud::{Markup, html};
use sanic_core::{clock::parse_rfc3339, label::clean_title, pr::PrKey};
use sanic_store::ReviewRun;
use serde::Deserialize;
use tracing::warn;

use crate::{
    App, Error, PrPath, Shared, downloads,
    page::{self, Kind, first_line},
    pr::{crumb, run_class, short, when},
    pr_href,
    run_files::{self, Chunk, Opened, Session, TEXT_CAP, Text},
    submit::RunPath,
    transcript,
};

/// When the page asks for what's new: at each change it hears of, a
/// running run's transcript growing among them (see [`crate::live`]).
const POLL: &str = crate::live::TRIGGER;

/// The page's URL for run `run` of `key`.
pub fn href(key: &PrKey, run: i64) -> String {
    format!("{}/runs/{run}/output", pr_href(key))
}

#[derive(Debug, Deserialize)]
pub struct SessionPath {
    owner: String,
    name: String,
    number: u32,
    run: i64,
    session: String,
}

#[derive(Debug, Deserialize)]
pub struct TextPath {
    owner: String,
    name: String,
    number: u32,
    run: i64,
    file: String,
}

#[derive(Debug, Deserialize)]
pub struct After {
    /// The byte offset the page has read up to.
    #[serde(default)]
    at: u64,
    /// The page already has the second session's section, so the first's
    /// end doesn't bring it in again.
    #[serde(default)]
    inline: u8,
    /// The fragment is for the PR page's open run log, which flips to the
    /// results when the run ends.
    #[serde(default)]
    r#box: u8,
}

/// A run of the PR in the URL, as the store has it now.
pub(crate) struct Found {
    pub(crate) key: PrKey,
    title: String,
    pub(crate) run: ReviewRun,
    /// "run N of M", counting from the oldest.
    number: usize,
    count: usize,
}

/// Looks up the run among the PR's, which is what ties it to the PR in
/// the URL. The store is let go before any file is read.
pub(crate) fn find(app: &App, pr: &PrPath, run: i64) -> Result<Option<Found>, Error> {
    let key = pr.key()?;
    let (page, runs) = {
        let store = app.store();
        (
            store.pr_page(&key).map_err(Error::pr(&key))?,
            store.review_runs(&key).map_err(Error::pr(&key))?,
        )
    };
    let count = runs.len();
    let Some((i, run)) = runs.into_iter().enumerate().find(|(_, r)| r.id == run) else {
        return Ok(None);
    };
    Ok(page.map(|page| Found {
        key,
        title: page.title,
        run,
        number: count - i,
        count,
    }))
}

pub(crate) fn live(run: &ReviewRun) -> bool {
    matches!(run.status.as_str(), "queued" | "running")
}

/// What one read of a session's transcript found.
enum Loaded {
    Missing,
    /// The second session's file is an earlier attempt's.
    Stale,
    /// Not safe or not possible to read; why, for the log.
    Refused(String),
    Read {
        chunk: Chunk,
        /// `at` was past the end, so the file was made afresh.
        restarted: bool,
    },
}

/// Reads a piece of `session`'s transcript from `at`, and whether the
/// second session's exists. Blocks.
fn load(
    data_dir: &std::path::Path,
    run: i64,
    retry_since: Option<SystemTime>,
    session: Session,
    at: u64,
) -> (Loaded, bool) {
    let second = session == Session::One
        && retry_since.is_some_and(|since| {
            run_files::exists_since(data_dir, run, "transcript.2.jsonl", since)
        });
    let stale = session == Session::Two
        && !retry_since.is_some_and(|since| {
            run_files::exists_since(data_dir, run, session.transcript(), since)
        });
    let loaded = match run_files::open(data_dir, run, session.transcript()) {
        _ if stale => Loaded::Stale,
        Opened::Missing => Loaded::Missing,
        Opened::Refused(why) => Loaded::Refused(why),
        Opened::File(file, len) => {
            let (from, restarted) = if at > len { (0, true) } else { (at, false) };
            match run_files::read_chunk(file, from, len) {
                Ok(chunk) => Loaded::Read { chunk, restarted },
                Err(err) => Loaded::Refused(format!("reading the transcript: {err}")),
            }
        }
    };
    (loaded, second)
}

/// When this attempt of the run began: the retry files older than that
/// are an earlier attempt's. `None` before it has started.
fn attempt_start(run: &ReviewRun) -> Option<SystemTime> {
    run.started_at.as_deref().and_then(parse_rfc3339)
}

async fn load_blocking(app: &App, run: &ReviewRun, session: Session, at: u64) -> (Loaded, bool) {
    let data_dir = app.data_dir.clone();
    let (id, since) = (run.id, attempt_start(run));
    tokio::task::spawn_blocking(move || load(&data_dir, id, since, session, at))
        .await
        .unwrap_or_else(|err| {
            (
                Loaded::Refused(format!("reading the transcript: {err}")),
                false,
            )
        })
}

/// What a session's piece of transcript came to.
enum View {
    Done(Markup),
    /// Done, and the first session ended with a second after it that the
    /// page doesn't have yet.
    ThenSecond(Markup),
}

fn session_heading(session: Session) -> Markup {
    html! {
        @match session {
            Session::One => h2.session #session-1 { "Session 1" },
            Session::Two => {
                h2.session #session-2 {
                    "Session 2 " span.dim { "· the procedure check's retry" }
                }
            }
        }
    }
}

fn secs_since(now: SystemTime, at: Option<&str>) -> u64 {
    at.and_then(parse_rfc3339)
        .and_then(|then| now.duration_since(then).ok())
        .map_or(0, |d| d.as_secs())
}

/// What the tail says of a run still going.
fn live_words(app: &App, run: &ReviewRun) -> String {
    let now = app.clock.now();
    if run.status == "queued" {
        format!(
            "queued {}",
            transcript::elapsed(secs_since(now, Some(&run.queued_at)))
        )
    } else {
        let started = run.started_at.as_deref().or(Some(&run.queued_at));
        format!(
            "live · running {}",
            transcript::elapsed(secs_since(now, started))
        )
    }
}

/// How a run ended, for the tail that stops following it. `marked` tells
/// the PR page's log box to swap in the results.
fn ended(run: &ReviewRun, marked: bool) -> Markup {
    html! {
        div.tail.done data-run-ended[marked] {
            "run " span.(run_class(&run.status)) { (run.status) }
            @if matches!(run.status.as_str(), "failed" | "crashed")
                && let Some(error) = &run.error {
                " — " span.error { (first_line(error)) }
            }
        }
    }
}

/// The link a tail follows: this session from `next`.
fn tail_url(base: &str, session: Session, next: u64, inline: bool, boxed: bool) -> String {
    format!(
        "{base}/{}?at={next}{}{}",
        session.number(),
        if inline { "&inline=1" } else { "" },
        if boxed { "&box=1" } else { "" }
    )
}

/// What a session's piece is shown for.
#[derive(Clone, Copy)]
struct Shown<'a> {
    app: &'a App,
    key: &'a PrKey,
    run: &'a ReviewRun,
    /// The first session has a second after it.
    second: bool,
    /// The page already has the second session's section.
    inline: bool,
    /// The fragment is for the PR page's open run log.
    boxed: bool,
}

/// One session's piece of transcript: its events, then the tail that
/// carries on from where they stop.
fn session_view(shown: &Shown<'_>, session: Session, loaded: Loaded) -> View {
    let Shown {
        app,
        key,
        run,
        second,
        inline,
        boxed,
    } = *shown;
    let base = href(key, run.id);
    let live = live(run);
    let follow = |next: u64| tail_url(&base, session, next, inline, boxed);
    let (chunk, restarted) = match loaded {
        Loaded::Missing if live => {
            return View::Done(html! {
                div.tail.live hx-get=(follow(0)) hx-trigger=(POLL) hx-swap="outerHTML" {
                    "waiting for the agent to start · " (live_words(app, run))
                }
            });
        }
        Loaded::Missing => {
            return View::Done(html! { div.tail.done { "this run left no transcript" } });
        }
        Loaded::Stale => {
            return View::Done(html! {
                div.ev.dim.restart { "transcript restarted: the run began again" }
                div.tail.live hx-get=(tail_url(&base, Session::One, 0, false, boxed))
                    hx-trigger="load" hx-swap="outerHTML" { "loading session 1…" }
            });
        }
        Loaded::Refused(why) => {
            warn!(url = %key.url(), "not showing a run's transcript: {why}");
            return View::Done(html! {
                div.tail.done.bad { "this run's transcript can't be read" }
            });
        }
        Loaded::Read { chunk, restarted } => (chunk, restarted),
    };
    let events = html! {
        @if restarted { div.ev.dim.restart { "transcript restarted: the run began again" } }
        (transcript::render(&chunk.lines))
    };
    if chunk.more {
        let left = chunk.next;
        let (when, words) = if live {
            ("click, load", "loading more…")
        } else {
            ("click, revealed", "Load more")
        };
        return View::Done(html! {
            (events)
            button.tail.more type="button" hx-get=(follow(left)) hx-trigger=(when)
                hx-swap="outerHTML" { (words) }
        });
    }
    // Nothing complete is left, so what follows is a line still being
    // written, unless the session is known to be over.
    let over = !live || (session == Session::One && second);
    let partial = chunk
        .partial
        .as_ref()
        .filter(|_| over)
        .map(|p| transcript::incomplete(p.len, &p.preview));
    if session == Session::One && second {
        let events = html! { (events) @if let Some(p) = partial { (p) } };
        return if inline {
            View::Done(html! { (events) div.tail.done { "session 1 ended" } })
        } else {
            View::ThenSecond(events)
        };
    }
    if live {
        return View::Done(html! {
            (events)
            div.tail.live hx-get=(follow(chunk.next)) hx-trigger=(POLL) hx-swap="outerHTML" {
                (live_words(app, run))
            }
        });
    }
    View::Done(html! { (events) @if let Some(p) = partial { (p) } (ended(run, false)) })
}

/// The fragment that follows a session, and carries on into the second.
async fn fragment_for(
    app: &App,
    key: &PrKey,
    run: &ReviewRun,
    session: Session,
    at: u64,
    inline: bool,
    boxed: bool,
) -> Markup {
    // The box is about to be replaced, so the transcript isn't read.
    if boxed && !live(run) {
        return ended(run, true);
    }
    let (loaded, second) = load_blocking(app, run, session, at).await;
    let shown = Shown {
        app,
        key,
        run,
        second,
        inline,
        boxed,
    };
    match session_view(&shown, session, loaded) {
        View::Done(markup) => markup,
        View::ThenSecond(events) => {
            let (loaded, _) = load_blocking(app, run, Session::Two, 0).await;
            let (View::Done(next) | View::ThenSecond(next)) = session_view(
                &Shown {
                    second: false,
                    inline: false,
                    ..shown
                },
                Session::Two,
                loaded,
            );
            html! { (events) (session_heading(Session::Two)) (next) }
        }
    }
}

/// The run's output as a box on the PR page: the shell only, which the
/// fragment route then fills and keeps current. Reads no file. `open` is a
/// run still going, loaded at once; otherwise it is folded away and loaded
/// when first opened.
pub fn run_log(key: &PrKey, run: &ReviewRun, open: bool) -> Markup {
    let base = href(key, run.id);
    let trigger = if open { "load" } else { "intersect once" };
    let chip = html! { span.chip.(run_class(&run.status)) { (run.status) } };
    let link = html! { a href=(base) { "Open on its own page" } };
    let log = html! {
        div.runlog role="log" aria-live="off" aria-label="Agent output" tabindex="0"
            data-follow-box {
            (downloads::loading(key, run.id, false, trigger))
            (session_heading(Session::One))
            div.tail.live[open] hx-get=(tail_url(&base, Session::One, 0, false, open))
                hx-trigger=(trigger) hx-swap="outerHTML" {
                "Loading the output… · " a href=(base) { "open the output page" }
            }
            (downloads::loading(key, run.id, true, trigger))
        }
    };
    html! {
        @if open {
            div.runlog-wrap {
                div.runlog-head { b { "Agent output" } (chip) (link) }
                (log)
            }
        } @else {
            details.runlog-wrap {
                summary { b { "Agent output" } (chip) }
                div.runlog-head { (link) }
                (log)
            }
        }
    }
}

/// The output page: the run's header, and its sessions' first pieces.
pub async fn page(State(app): State<Shared>, Path(path): Path<RunPath>) -> Result<Markup, Error> {
    let Some(found) = find(&app, &path.pr(), path.run)? else {
        return Err(Error::NotFound("no such run for this PR".into()));
    };
    let Found {
        key,
        title,
        run,
        number,
        count,
    } = found;
    let (loaded, second) = load_blocking(&app, &run, Session::One, 0).await;
    let shown = Shown {
        app: &app,
        key: &key,
        run: &run,
        second,
        inline: second,
        boxed: false,
    };
    let (View::Done(one) | View::ThenSecond(one)) = session_view(&shown, Session::One, loaded);
    let two = if second {
        let (loaded, _) = load_blocking(&app, &run, Session::Two, 0).await;
        let alone = Shown {
            second: false,
            inline: false,
            ..shown
        };
        let (View::Done(two) | View::ThenSecond(two)) = session_view(&alone, Session::Two, loaded);
        Some(two)
    } else {
        None
    };
    let data_dir = app.data_dir.clone();
    let run_id = run.id;
    let since = attempt_start(&run);
    let has_second_prompt = tokio::task::spawn_blocking(move || {
        since.is_some_and(|since| {
            run_files::exists_since(&data_dir, run_id, Text::PromptTwo.file(), since)
        })
    })
    .await
    .unwrap_or(false);
    let base = href(&key, run.id);
    let text = |file: Text, label: &str| {
        html! { a href={ (pr_href(&key)) "/runs/" (run.id) "/text/" (file.slug()) } { (label) } }
    };
    let content = html! {
        div.outhead {
            h1 { "Agent output" }
            p.meta {
                (crumb(&key)) " · " a href={ (pr_href(&key)) "?run=" (run.id) } { (clean_title(&title)) }
            }
            p.meta {
                "run " (number) " of " (count) " · "
                span.chip.(run_class(&run.status)) { (run.status) }
                " · reviewed " code { (short(&run.head_sha)) }
                " · queued " (when(&run.queued_at))
                @if let Some(at) = &run.started_at { " · started " (when(at)) }
                @if let Some(at) = &run.finished_at { " · finished " (when(at)) }
            }
            @if matches!(run.status.as_str(), "failed" | "crashed")
                && let Some(error) = &run.error {
                p.error { (first_line(error)) }
            }
            p.meta {
                "as text: " (text(Text::Prompt, "prompt")) " · " (text(Text::System, "system prompt"))
                @if has_second_prompt { " · " (text(Text::PromptTwo, "retry prompt")) }
            }
        }
        div #output data-follow=(base) {
            (downloads::block(&app, &key, &run, false)?)
            (session_heading(Session::One))
            (one)
            @if let Some(two) = two {
                (session_heading(Session::Two))
                (two)
            }
            (downloads::block(&app, &key, &run, true)?)
        }
    };
    Ok(page::layout_in(
        &app,
        Kind::Other,
        "Agent output",
        &[crumb(&key), html! { "run " (number) " output" }],
        &content,
    ))
}

/// The fragment that follows a session from an offset: what came after
/// it, and the tail to carry on from. A run or PR that's gone answers
/// with a tail that stops, as the strip's poll does: htmx doesn't swap an
/// error, so the poll would never end.
pub async fn fragment(
    State(app): State<Shared>,
    Path(path): Path<SessionPath>,
    Query(after): Query<After>,
) -> Result<Markup, Error> {
    let SessionPath {
        owner,
        name,
        number,
        run,
        session,
    } = path;
    let Some(session) = Session::parse(&session) else {
        return Err(Error::NotFound("a run has sessions 1 and 2".into()));
    };
    let found = find(
        &app,
        &PrPath {
            owner,
            name,
            number,
        },
        run,
    )?;
    let Some(Found { key, run, .. }) = found else {
        return Ok(html! { div.tail.done { "run not found" } });
    };
    Ok(fragment_for(
        &app,
        &key,
        &run,
        session,
        after.at,
        after.inline != 0,
        after.r#box != 0,
    )
    .await)
}

/// One of a run's text files, as plain text.
pub async fn text(
    State(app): State<Shared>,
    Path(path): Path<TextPath>,
) -> Result<Response, Error> {
    let TextPath {
        owner,
        name,
        number,
        run,
        file,
    } = path;
    let Some(file) = Text::parse(&file) else {
        return Err(Error::NotFound("no such file for a run".into()));
    };
    let Some(Found { key, run, .. }) = find(
        &app,
        &PrPath {
            owner,
            name,
            number,
        },
        run,
    )?
    else {
        return Err(Error::NotFound("no such run for this PR".into()));
    };
    let data_dir = app.data_dir.clone();
    let id = run.id;
    let read =
        tokio::task::spawn_blocking(move || match run_files::open(&data_dir, id, file.file()) {
            Opened::File(opened, len) => run_files::read_text(opened, TEXT_CAP)
                .map(|bytes| Some((bytes, len)))
                .map_err(|err| format!("reading {}: {err}", file.file())),
            Opened::Missing => Ok(None),
            Opened::Refused(why) => Err(why),
        })
        .await
        .unwrap_or_else(|err| Err(err.to_string()));
    let (bytes, len) = match read {
        Ok(Some(read)) => read,
        Ok(None) => return Err(Error::NotFound("this run has no such file".into())),
        Err(why) => {
            warn!(url = %key.url(), "not serving a run's file: {why}");
            return Err(Error::NotFound("this run's file can't be read".into()));
        }
    };
    let mut body = String::from_utf8_lossy(&bytes).into_owned();
    if len > TEXT_CAP {
        body = format!("{body}\n[cut: showing the first {TEXT_CAP} of {len} bytes]\n");
    }
    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    Ok(response)
}
