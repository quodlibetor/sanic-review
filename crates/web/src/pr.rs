//! A PR's page: the agent's summary and drafts, and what you can do with
//! them and the PR.

use std::collections::HashMap;

use axum::{
    Form, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::post,
};
use maud::{Markup, html};
use sanic_core::{
    clock::parse_rfc3339,
    config::Effort,
    hold::ClaudeHold,
    label::{clean_title, visible_text},
    pr::{PrKey, Thread, is_login},
    run::ProcedureCheck,
    state::RequiredChecks,
    status::{Standing, Status},
};
use sanic_github::ReviewEvent;
use sanic_runner::diff::DiffIndex;
use sanic_store::{
    BodyWait, DraftRow, DraftStatus, OwedReview, PrPage, ReviewRun, Reviewer, ThreadChoice,
};
use serde::Deserialize;
use tracing::{info, warn};

use crate::{
    App, Error, PrPath, RunWait, Shared, chat, context, diff,
    files::{self, Layout, View},
    filter::IndexQuery,
    head_diff::{self, HeadDiff},
    hold,
    index::{self, Overview, archive_form, modifier_tags, owed_now, owed_status},
    links, local, markdown, output,
    page::{self, Kind, card_key, csrf_field, first_line, keycap},
    pr_href, regenerate,
    strip::{self, Drift},
    submit,
    threads::{self, Existing},
    tool_outputs, transcript,
};

/// What a PR page's own forms post to: the PR's settings and its drafts.
pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/pr/{owner}/{name}/{number}/archive", post(archive))
        .route("/pr/{owner}/{name}/{number}/effort", post(set_effort))
        .route("/drafts/{id}/edit", post(edit_draft))
        .route("/drafts/{id}/status", post(set_draft_status))
        .route("/drafts/{id}/obsolete", post(clear_obsolete))
        .route("/drafts/{id}/thread", post(choose_thread))
        .route("/drafts/{id}/revise", post(revise_draft))
}

#[derive(Debug, Deserialize)]
pub struct PageQuery {
    /// The run to show; the newest, whatever its status, by default.
    run: Option<i64>,
    /// `files` for the files view; see [`View`].
    view: Option<String>,
    /// `split` for the files view's side-by-side layout; see [`Layout`].
    layout: Option<String>,
    /// The ids Accept all just accepted, for the line saying so.
    accepted: Option<String>,
    /// How many drafts Accept all's Undo just put back.
    unaccepted: Option<usize>,
    /// The attempt cursor when the page first asked for the PR's
    /// comments, which the threads section's rereads carry: they don't ask
    /// again, which would start the fetches' backoff over.
    since: Option<i64>,
}

pub async fn page(
    State(app): State<Shared>,
    Path(path): Path<PrPath>,
    Query(query): Query<PageQuery>,
) -> Result<Markup, Error> {
    let key = path.key()?;
    let (pr, runs, shown, drafts, polled, reviewers) = load(&app, &key, &query)
        .map_err(Error::pr(&key))?
        .ok_or_else(|| Error::Untracked(key.clone()))?;
    let diff = shown.as_ref().and_then(|run| read_diff(&app, run.id));
    let succeeded = shown.as_ref().filter(|run| run.status == "succeeded");
    // Only Files changed fetches a head the mirror lacks.
    let on_files = View::parse(query.view.as_deref()) == View::Files;
    let (other, at_head) = match succeeded {
        Some(_) => (None, None),
        None => unfinished_diff(&app, &pr, shown.as_ref(), &runs, on_files).await?,
    };
    let chat = chat::section(&app, &key, shown.as_ref().map(|run| run.id));
    let revisable = revisable(&app, &key, succeeded)?;
    let since = threads::asked_since(&app, &key, query.since)?;
    let revise = revise_shown(&app, &key, shown.as_ref(), &runs, revisable, since)?;
    let files_head = match (succeeded, &other, &at_head) {
        (Some(run), ..) => diff.as_ref().map(|_| run.head_sha.as_str()),
        (None, Some(other), _) => Some(other.run.head_sha.as_str()),
        (None, None, Some(HeadDiff::Ready(_))) => Some(pr.head_sha.as_str()),
        _ => None,
    };
    let views = Views::new(&app, &key, &query, files_head, since).await;
    let refresh = refresh(&app, &key, &query, &views)?;
    let drift_run = succeeded.or(other.as_ref().map(|other| &other.run));
    let (drift, starts) = offers(&app, &pr, &runs, drift_run)?;
    let (standing, not_polled, overview) = header_facts(&app, &key)?;
    let header = Header {
        pr: &pr,
        standing,
        not_polled,
        owed: overview.owed_review(&key),
        overview: &overview,
        runs: &runs,
        shown: shown.as_ref(),
        chat: chat.is_some(),
        revisable,
        starts,
        refresh: refresh.as_deref(),
    };
    let existing = whole_pr(&app, &pr, shown.as_ref(), &polled, diff.as_ref());
    let ask = |thread: &Thread| ask_the_agent(&pr.key, shown.as_ref(), thread);
    // Under whichever tab is shown, after the drafts: threads are for once
    // you've read them, and so is the chat.
    let section = threads::section(existing, &drafts, &threads::Code::new(existing), ask);
    let after = html! {
        // Its reread takes the header's word along. Drafts and the run
        // strip are outside it, so a reread never takes a box you're
        // typing in.
        (page::rereading("prthreads", header.refresh, Some("#prrefresh"), &section))
        @if let Some(chat) = &chat { (chat) }
    };
    let side = Side {
        app: &app,
        header: &header,
        reviewers: &reviewers,
    };
    let content = html! {
        (pr_header(&app, &header))
        @if let Some(run) = succeeded {
            (review(&Review {
                app: &app,
                pr: &pr,
                run,
                drafts: &drafts,
                diff: diff.as_ref(),
                existing,
                views: &views,
                revise: &revise,
                drift: drift.as_ref(),
                accepted_all: views
                    .accept
                    .as_ref()
                    .is_some_and(|note| note.accepted_any(&drafts)),
            }, &side, &after))
        } @else {
            (unfinished(&Unfinished {
                app: &app,
                pr: &pr,
                runs: &runs,
                shown: shown.as_ref(),
                other: other.as_ref(),
                at_head: at_head.as_ref(),
                polled: &polled,
                views: &views,
                drift: drift.as_ref(),
            }, &side, &after))
        }
    };
    Ok(page::layout_in(
        &app,
        Kind::Pr,
        &pr.title,
        &[crumb(&pr.key)],
        &content,
    ))
}

/// Where `key` stands, whether or not a list has it.
fn standing(app: &App, key: &PrKey) -> Result<Standing, Error> {
    Ok(stand(app, key)?.0)
}

/// [`standing`], and the overview of `key` alone that it's from.
fn stand(app: &App, key: &PrKey) -> Result<(Standing, Overview), Error> {
    let load = || -> color_eyre::Result<_> {
        let (member, open, how) = {
            let store = app.store();
            let member = store.tracked(key, &app.me, &app.ignore_authors())?;
            let open = store.pr_page(key)?.is_some_and(|pr| pr.open);
            (member, open, store.closed_as(key)?)
        };
        let Some(member) = member else {
            return Ok(None);
        };
        let closed = how.filter(|_| !open);
        let overview = Overview::load_member(app, &member)?;
        Ok(Some((overview.standing(&member, closed), overview)))
    };
    load()
        .map_err(Error::pr(key))?
        .ok_or_else(|| Error::Untracked(key.clone()))
}

/// Where `key` stands, whether nothing polls it, and what the header reads of
/// it: as the lists have it, or on its own if it isn't polled, as they don't
/// have it then and its latest run may still be held.
fn header_facts(app: &App, key: &PrKey) -> Result<(Standing, bool, Overview), Error> {
    let (standing, own) = stand(app, key)?;
    if own.not_polled.contains(key) {
        return Ok((standing, true, own));
    }
    let lists = Overview::load(app).map_err(Error::pr(key))?;
    Ok((standing, false, lists))
}

/// The header's chip and its modifiers, in an element that a decision on a
/// draft replaces: `swapped` marks the copy its answer carries.
fn status_tags(standing: &Standing, swapped: bool) -> Markup {
    html! {
        span #prstatus hx-swap-oob=[swapped.then_some("true")] {
            (index::status_tag(standing.status).render_tag())
            (modifier_tags(standing))
        }
    }
}

/// Whether the shown review, `succeeded` if it did, can be revised: that
/// needs its agent session.
fn revisable(app: &App, key: &PrKey, succeeded: Option<&ReviewRun>) -> Result<bool, Error> {
    let Some(run) = succeeded else {
        return Ok(false);
    };
    Ok(app
        .store()
        .session_run(run.id)
        .map_err(Error::pr(key))?
        .is_some())
}

/// What the page reads from the store: the PR, its runs,
/// the run shown and that run's drafts, the PR's threads and who has
/// reviewed it. `None` if it isn't tracked. Opening the page marks it
/// seen.
type Loaded = (
    PrPage,
    Vec<ReviewRun>,
    Option<ReviewRun>,
    Vec<DraftRow>,
    threads::Polled,
    Vec<Reviewer>,
);

fn load(app: &App, key: &PrKey, query: &PageQuery) -> color_eyre::Result<Option<Loaded>> {
    let store = app.store();
    let Some(pr) = store.pr_page(key)? else {
        return Ok(None);
    };
    let runs = store.review_runs(key)?;
    let shown = match query.run {
        Some(id) => runs.iter().find(|run| run.id == id),
        None => runs.first(),
    }
    .cloned();
    let drafts = match &shown {
        Some(run) => store.draft_rows(run.id)?,
        None => Vec::new(),
    };
    let polled = threads::load(&store, key, &app.me)?;
    let reviewers = store.pr_reviewers(key)?;
    store.record_view(key)?;
    Ok(Some((pr, runs, shown, drafts, polled, reviewers)))
}

/// What the page offers to start, decided from this PR alone, whatever
/// the recency window: the strip's head part for `diffed`, the run whose
/// diff the page shows, if the PR has moved past it, and whether Review
/// now would start a review.
fn offers<'a>(
    app: &App,
    pr: &'a PrPage,
    runs: &'a [ReviewRun],
    diffed: Option<&'a ReviewRun>,
) -> Result<(Option<Drift<'a>>, bool), Error> {
    let one = Overview::load_pr(app, &pr.key).map_err(Error::pr(&pr.key))?;
    let drift = diffed.and_then(|run| Drift::new(app, &one, &pr.key, runs, run, &pr.head_sha));
    let starts = one
        .owed_review(&pr.key)
        .is_some_and(|o| owed_now(o, &one).starts());
    Ok((drift, starts))
}

/// A run's stored diff, parsed; `None` if it's gone.
pub fn read_diff(app: &App, run: i64) -> Option<DiffIndex> {
    let path = app
        .data_dir
        .join("runs")
        .join(run.to_string())
        .join("pr.diff");
    std::fs::read_to_string(path)
        .ok()
        .map(|text| DiffIndex::parse(&text))
}

/// Where the page's threads reread themselves from while any body that
/// isn't current is still being fetched since the page asked for them
/// (`views.since`), as the submit preview and the Agent card decide it,
/// or `None` once each has settled.
fn refresh(
    app: &App,
    key: &PrKey,
    query: &PageQuery,
    views: &Views,
) -> Result<Option<String>, Error> {
    let since = views.since;
    let loading = {
        let store = app.store();
        let stale: Vec<String> = store
            .stale_bodies(key)
            .map_err(Error::pr(key))?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let waits = store.body_waits(&stale, since).map_err(Error::pr(key))?;
        waits.values().any(|wait| *wait == BodyWait::Loading)
    };
    let refreshing = loading || app.control.detailing(key);
    Ok(refreshing.then(|| views.href(key, View::parse(query.view.as_deref()))))
}

/// What the PR page's header shows.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about the PR"
)]
struct Header<'a> {
    pr: &'a PrPage,
    /// Its chip and what modifies it, as its row has them.
    standing: Standing,
    /// What GitHub said of it may no longer hold; see [`index::is_unpolled`].
    not_polled: bool,
    owed: Option<&'a OwedReview>,
    overview: &'a Overview,
    runs: &'a [ReviewRun],
    shown: Option<&'a ReviewRun>,
    chat: bool,
    /// The shown run has an agent session to revise it with.
    revisable: bool,
    /// Review now would start a review; see [`offers`].
    starts: bool,
    /// Where its threads reread from while its comments are being
    /// fetched; see [`refresh`].
    refresh: Option<&'a str>,
}

/// An icon's inline stroke SVG: 16px grid, drawn in the text's colour.
pub(crate) fn icon(class: &str, paths: &Markup) -> Markup {
    html! {
        svg class=(class) width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"
            fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"
            stroke-linejoin="round" { (paths) }
    }
}

/// The shape before a status's words, so it reads without its colour.
#[derive(Clone, Copy)]
enum Shape {
    Check,
    Spinner,
    Ring,
    Pause,
    Dash,
    Cross,
}

fn shape(shape: Shape) -> Markup {
    let paths = html! {
        @match shape {
            Shape::Check => { circle cx="8" cy="8" r="6.5" {} path d="m5 8.2 2 2 4-4.4" {} }
            Shape::Spinner => { circle.track cx="8" cy="8" r="6.5" {} path d="M8 1.5a6.5 6.5 0 0 1 6.5 6.5" {} }
            Shape::Ring => { circle cx="8" cy="8" r="6.5" {} }
            Shape::Pause => { circle cx="8" cy="8" r="6.5" {} path d="M6.3 5.5v5M9.7 5.5v5" {} }
            Shape::Dash => { circle cx="8" cy="8" r="6.5" {} path d="M5 8h6" {} }
            Shape::Cross => { circle cx="8" cy="8" r="6.5" {} path d="m5.7 5.7 4.6 4.6m0-4.6-4.6 4.6" {} }
        }
    };
    icon(
        if matches!(shape, Shape::Spinner) {
            "shape spin"
        } else {
            "shape"
        },
        &paths,
    )
}

/// The PR's checks in words: its required ones, where it's known which those
/// are. `None` for a state this page has no word for, and with no checks.
fn ci_words(key: &PrKey, checks: Option<&str>, required: Option<RequiredChecks>) -> Option<Markup> {
    match (required, checks) {
        (
            Some(RequiredChecks::Passed {
                optional_failing: true,
            }),
            _,
        ) => Some(index::optional_failing(key, "CI failing")),
        (Some(RequiredChecks::Passed { .. }), _) | (None, Some("SUCCESS")) => {
            Some(html! { span.ok { "CI passing" } })
        }
        (Some(RequiredChecks::Pending), _) | (None, Some("PENDING" | "EXPECTED")) => {
            Some(html! { span.dim { "CI pending" } })
        }
        (Some(RequiredChecks::Failing), _) | (None, Some("FAILURE" | "ERROR")) => {
            Some(html! { span.bad { "CI failing" } })
        }
        _ => None,
    }
}

/// The nth run of `runs`, newest first, counted from the oldest: "run 3 of
/// 3".
fn run_number(runs: &[ReviewRun], id: i64) -> usize {
    runs.iter()
        .position(|run| run.id == id)
        .map_or(0, |i| runs.len() - i)
}

/// How long `run` took, if it started and finished.
fn took(run: &ReviewRun) -> Option<String> {
    let started = parse_rfc3339(run.started_at.as_deref()?)?;
    let finished = parse_rfc3339(run.finished_at.as_deref()?)?;
    let secs = finished.duration_since(started).ok()?.as_secs();
    Some(transcript::elapsed(secs))
}

/// The title and its number, with a link to the PR on GitHub; what it is,
/// who from, its branches, commits and checks; the status of its latest
/// run; its `.claude` hold, if it has one; then its description, folded.
fn pr_header(app: &App, h: &Header<'_>) -> Markup {
    let pr = h.pr;
    let hold = app.store().claude_hold(&pr.key).unwrap_or_else(|err| {
        tracing::warn!(url = %pr.key.url(), "reading the PR's `.claude` hold failed: {err:?}");
        None
    });
    let mut cells = vec![html! { span { "by " b { (pr.author) } } }];
    if let (Some(head), Some(base)) = (&pr.head_ref, &pr.base_ref) {
        cells.push(html! { span.mono { (visible_text(head)) " → " (visible_text(base)) } });
    }
    if let Some(n) = pr.commits {
        cells.push(html! { span { (n) @if n == 1 { " commit" } @else { " commits" } } });
    }
    // The checks of a PR that's finished or isn't polled are as they last
    // were, and an approval's chip can say them already.
    let said = matches!(h.standing.status, Status::CiFailing | Status::CiPending);
    if pr.open && !h.not_polled && !said {
        cells.extend(ci_words(&pr.key, pr.checks.as_deref(), pr.required_checks));
    }
    let status_line = run_status(h, run_wait(app, h.runs.first()));
    html! {
        div.prh {
            div.title {
                h1 { (clean_title(&pr.title)) " " span.num { "#" (pr.key.number) } }
                @if status_line.is_quiet() { (run_buttons(h)) }
                (page::outbound(Some("btn ghbtn"), &pr.url, None, &html! {
                    "View on GitHub"
                    (icon("ext", &html! { path d="M6 3H3v10h10v-3M9 2h5v5M14 2 7 9" {} }))
                }))
            }
            div.meta {
                span.prtags {
                    (status_tags(&h.standing, false))
                    @if pr.open && is_login(&pr.author, &app.me) { (local::on_page(app, &pr.key)) }
                    @if pr.archived && h.standing.status != Status::Archived { span.stag.t-done { "Archived" } }
                }
                @for (i, cell) in cells.iter().enumerate() {
                    @if i > 0 { span.sep aria-hidden="true" { "·" } }
                    (cell)
                }
                span #prrefresh {
                    @if h.refresh.is_some() { span.stag.t-run { "refreshing…" } }
                }
            }
            @if let Some(by) = h.owed.filter(|_| !h.not_polled).and_then(index::request_cleared) {
                p.note.dim { (by.note()) }
            }
            (status_line.render(h))
            (shown_notes(app, h))
            @if let Some(hold) = &hold { (hold::warning(&pr.key, hold, h.owed.is_some_and(|pr| index::held(pr, h.overview)))) }
            @if !pr.body.trim().is_empty() {
                div.subnav {
                    details.description {
                        summary { "Description" }
                        (markdown::render(&pr.body, &markdown::Context::default()))
                    }
                }
            }
        }
    }
}

/// What a succeeded run's status line says: which run, when, on what commit,
/// and how it went.
fn ready_words(h: &Header<'_>, run: &ReviewRun, why: &Markup) -> Markup {
    let n = run_number(h.runs, run.id);
    let head = run.head_sha == h.pr.head_sha;
    html! {
        @if run.no_update.is_some() {
            b { "Nothing new." }
        } @else {
            b { "Review ready." }
        }
        " Run " (n)
        @if let Some(at) = &run.finished_at { " finished " (when(at)) }
        " on " code { (short(&run.head_sha)) }
        @if head { ", the current head" } @else { ", which the PR has moved past" }
        @if let Some(effort) = run.effort { ", at " (effort.name()) " effort" }
        @if let Some(took) = took(run) {
            @if run.effort.is_some() { " in " } @else { ", in " } (took)
        }
        "." (why)
    }
}

/// Where the PR's latest run stands.
struct RunStatus {
    tone: &'static str,
    icon: Shape,
    words: Markup,
}

impl RunStatus {
    /// Nothing about the run is under way, held or wrong, so it's a line of
    /// text, not a banner that asks to be read before the drafts.
    fn is_quiet(&self) -> bool {
        matches!(self.tone, "ready" | "idle")
    }

    /// The line, or a banner with the page's [`run_buttons`], which are in
    /// the title's row otherwise.
    fn render(&self, h: &Header<'_>) -> Markup {
        html! {
            @if self.is_quiet() {
                div.runline role="status" { (shape(self.icon)) span.words { (self.words) } }
            } @else {
                div.runbanner.(self.tone) role="status" {
                    (shape(self.icon))
                    span.words { (self.words) }
                    (run_buttons(h))
                }
            }
        }
    }
}

/// What to know of the shown run before you rely on its drafts, which the
/// latest run's status doesn't say and Run details may be folded or far down
/// for: that it isn't the latest, and that its agent went without its tools.
fn shown_notes(app: &App, h: &Header<'_>) -> Markup {
    let (Some(run), Some(latest)) = (h.shown, h.runs.first()) else {
        return html! {};
    };
    html! {
        @if run.id != latest.id {
            p.runnote {
                b { "Showing run " (run_number(h.runs, run.id)) " of " (h.runs.len()) }
                ", not the latest. " a href={ (pr_href(&h.pr.key)) "?run=" (latest.id) } { "Show the latest" }
            }
        }
        @if context::had_no_tools(app, &h.pr.key, run) {
            p.runnote {
                b.bad { "The agent had no tools" }
                " to ask for repositories or data. Run details says why."
            }
        }
    }
}

/// What the page offers to do about its runs: chat with the agent, or start
/// a review again.
fn run_buttons(h: &Header<'_>) -> Markup {
    html! {
        @if h.chat {
            a.btn.sm href="#chat" { "Chat with the agent" (keycap("c")) }
        }
        @if h.starts {
            a.btn.sm href={ (pr_href(&h.pr.key)) "/review-now" } data-dialog {
                "Re-run" (keycap("r"))
            }
        }
    }
}

/// `wait` is what the latest run waits for, if it's running and its agent
/// hasn't started.
fn run_status(h: &Header<'_>, wait: Option<RunWait>) -> RunStatus {
    let pr = h.pr;
    // With nothing polling it, why no review comes may no longer hold, but
    // whether its run is held does.
    let status = h
        .owed
        .map(|o| owed_status(o, h.overview))
        .filter(|(_, class)| !h.not_polled || *class != "dim");
    // What stops the PR being reviewed again, which a finished run's words
    // don't say: skipped, waiting, archived.
    let why = status
        .as_ref()
        .filter(|(_, class)| *class == "dim")
        .map(|(label, _)| label.as_str());
    let why = html! { @if let Some(why) = why { " · " span.dim { (why) } } };
    // The run's output, which while it's going can be watched.
    let output = |run: &ReviewRun, words: &'static str| {
        html! { a href=(output::href(&pr.key, run.id)) { (words) } }
    };
    let (tone, icon, words) = match h.runs.first() {
        Some(run)
            if run.status == "queued"
                && status.as_ref().is_some_and(|(label, _)| label == "held") =>
        {
            held_words(h.owed.and_then(|o| o.claude_hold.as_ref()))
        }
        Some(run) if run.status == "queued" => (
            "run",
            Shape::Ring,
            html! {
                b { "Review queued." } " Its drafts show here once it has run. "
                (output(run, "Watch the output"))
            },
        ),
        Some(run) if run.status == "running" => (
            "run",
            Shape::Spinner,
            html! {
                b { "Review running" }
                @if let Some(at) = &run.started_at { " since " (when(at)) }
                @if let Some(wait) = wait { ", " (wait.words()) }
                ". Its drafts show here once it finishes; reload to see them. "
                (output(run, "Watch the output"))
            },
        ),
        Some(run) if run.status == "succeeded" => {
            ("ready", Shape::Check, ready_words(h, run, &why))
        }
        Some(run) if matches!(run.status.as_str(), "failed" | "crashed") => (
            "fail",
            Shape::Cross,
            html! {
                b { "Review " (run.status) "." }
                @if let Some(error) = &run.error { " " (first_line(error)) }
                " " (output(run, "Output")) (why)
            },
        ),
        Some(run) => (
            "idle",
            Shape::Dash,
            html! { b { "Latest run " (run.status) "." } " " (output(run, "Output")) },
        ),
        None => (
            "idle",
            Shape::Dash,
            html! {
                b { "Not reviewed yet." }
                @if let Some((label, _)) = &status { " " span.dim { (label) } }
            },
        ),
    };
    RunStatus { tone, icon, words }
}

/// The banner of a queued review something holds. A `.claude` hold wins over
/// manual reviews, as in the index's tag; its warning, under the banner, says
/// what it found and why that matters.
fn held_words(claude: Option<&ClaudeHold>) -> (&'static str, Shape, Markup) {
    let asks = " This review starts when you ask for it.";
    match claude {
        None => (
            "held",
            Shape::Pause,
            html! { b { "Held: manual reviews." } (asks) },
        ),
        Some(hold) if hold.warns() => (
            "safety",
            Shape::Pause,
            html! {
                b {
                    @if hold.findings.is_empty() {
                        "Held: " code { ".claude" } " unchecked."
                    } @else {
                        "Held: " code { ".claude" } " changes."
                    }
                }
                (asks)
            },
        ),
        // The line under the banner says what it waits for.
        Some(_) => ("run", Shape::Ring, html! { b { "Review queued." } }),
    }
}

/// When a run happened, for the browser to show in its own time; the
/// timestamp itself, which is UTC, without the script.
pub fn when(at: &str) -> Markup {
    let shown = at.get(..16).unwrap_or(at).replace('T', " ");
    html! { time datetime=(at) { (shown) " UTC" } }
}

fn run_list(key: &PrKey, runs: &[ReviewRun], shown: Option<&ReviewRun>) -> Markup {
    let href = pr_href(key);
    let number = |id: i64| run_number(runs, id);
    html! {
        details.runs #runs {
            summary { "Run history (" (runs.len()) ")" }
            ol reversed {
                @for run in runs {
                    li.current[shown.is_some_and(|s| s.id == run.id)] {
                        a href={ (href) "?run=" (run.id) } { "run " (number(run.id)) }
                        " at " code { (short(&run.head_sha)) } " · "
                        (when(run.finished_at.as_deref().unwrap_or(&run.queued_at))) " · "
                        @if run.no_update.is_some() {
                            span.dim { "no update" }
                        } @else {
                            span.(run_class(&run.status)) { (run.status) }
                        }
                        " · " a href=(output::href(key, run.id)) { "output" }
                        @if let (Some(draft), Some(of)) = (run.draft_id, run.draft_run) {
                            " · revises "
                            a href={ (href) "?run=" (of) "#draft-" (draft) } { "draft #" (draft) }
                            " of run " (number(of))
                        } @else if let Some(source) = run.source_run {
                            " · revises "
                            a href={ (href) "?run=" (source) } { "run " (number(source)) }
                        }
                        @if let Some(error) = &run.error {
                            " — " span.error { (first_line(error)) }
                        }
                        @if let Some(check) = &run.procedure_check {
                            (procedure_check(check))
                        }
                        // What the agent checked, which opens to all of it.
                        @if let Some(note) = &run.no_update {
                            details.instruction {
                                summary {
                                    (first_line(note))
                                    @if note.trim_end().contains('\n') { "…" }
                                }
                                (markdown::render(note, &markdown::Context::default()))
                            }
                        }
                        // Its first line, which opens to all of it.
                        @if let Some(instruction) = &run.instruction {
                            details.instruction {
                                summary {
                                    "“" (first_line(instruction))
                                    @if instruction.trim_end().contains('\n') { "…" }
                                    "”"
                                }
                                (markdown::render(instruction, &markdown::Context::default()))
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A run's procedure check: whether it passed, and, opened, each miss and
/// what the agent reported for each skill.
fn procedure_check(check: &ProcedureCheck) -> Markup {
    let misses = check.misses.len();
    html! {
        details.instruction {
            summary {
                @if misses == 0 {
                    span.dim { "procedure check passed" }
                } @else {
                    span.error {
                        "procedure check: " (misses) @if misses == 1 { " miss" } @else { " misses" }
                    }
                }
                @if check.attempts > 1 { " after " (check.attempts) " attempts" }
            }
            ul {
                @for miss in &check.misses {
                    li.error { (markdown::render(miss, &markdown::Context::default())) }
                }
                @for report in &check.report {
                    li {
                        code { (report.skill) } " " (report.status.as_str())
                        @if let Some(count) = report.findings_count { ", " (count) " found" }
                        @if let Some(reason) = &report.reason { ": " (reason) }
                    }
                }
            }
        }
    }
}

pub fn run_class(status: &str) -> &'static str {
    match status {
        "succeeded" => "ok",
        "failed" | "crashed" => "bad",
        "queued" | "running" => "running",
        _ => "dim",
    }
}

/// The PR, as the top bar names it, linking to its page.
pub fn crumb(key: &PrKey) -> Markup {
    html! { a href=(pr_href(key)) { (key.repo) "#" (key.number) } }
}

pub fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

/// Which view of the drafts the page shows, and the run it was asked
/// for, which the links to the other view keep.
struct Views {
    shown: View,
    run: Option<i64>,
    /// The attempt cursor when the page first asked for the PR's comments
    /// ([`threads::asked_since`]), which its links and the redirects
    /// back to it carry, so switching tabs doesn't ask again: that would
    /// start the fetches' rounds and backoff over.
    since: i64,
    layout: Layout,
    /// The files view can show the lines its diff leaves out.
    expandable: bool,
    /// What the line about Accept all says, if the page was asked for it.
    accept: Option<AcceptNote>,
}

impl Views {
    /// As `query` asks, with the files view's diff at `files_head`, if
    /// the page has one, for a page that asked for the PR's comments at
    /// `since`.
    async fn new(
        app: &Shared,
        key: &PrKey,
        query: &PageQuery,
        files_head: Option<&str>,
        since: i64,
    ) -> Self {
        let view = View::parse(query.view.as_deref());
        let expandable = match files_head {
            Some(head) if view == View::Files => files::expandable(app, key, head).await,
            _ => false,
        };
        Self {
            shown: view,
            run: query.run,
            since,
            layout: Layout::parse(query.layout.as_deref()),
            expandable,
            accept: AcceptNote::new(query),
        }
    }

    fn href(&self, key: &PrKey, view: View) -> String {
        self.href_with(key, view, self.layout)
    }

    /// The page for `view`, laid out as `layout` when that's the files
    /// view's split.
    fn href_with(&self, key: &PrKey, view: View, layout: Layout) -> String {
        let run = self.run.map_or_default(|r| format!("run={r}&"));
        let layout = match (view, layout) {
            (View::Files, Layout::Split) => "&layout=split",
            (View::Files, Layout::Unified) if self.layout == Layout::Split => "&layout=unified",
            _ => "",
        };
        format!(
            "{}?{run}view={}{layout}&since={}",
            pr_href(key),
            view.as_str(),
            self.since
        )
    }

    /// The two views, as tabs, with how many drafts the run has, if it
    /// has finished, and how many files the diff. Only a succeeded run's
    /// page has drafts to show, so only its tabs (`drafts` given) carry
    /// `data-remember`: the script opens such a page, asked for without a
    /// view, on the one this browser last picked, and remembers a pick
    /// made there. Any other page opens on Review, its status panel,
    /// where a held or queued review is started.
    fn tabs(&self, key: &PrKey, drafts: Option<usize>, files: Option<usize>) -> Markup {
        html! {
            nav.views #views role="tablist" data-remember[drafts.is_some()] {
                @for (view, label, n) in [
                    (View::Drafts, "Review", drafts),
                    (View::Files, "Files changed", files),
                ] {
                    @let on = view == self.shown;
                    a class=[on.then_some("cur")] href=(self.href(key, view))
                        data-view=(view.as_str()) role="tab" aria-selected=(on) {
                        (label) @if let Some(n) = n { " " span.cnt { (n) } }
                    }
                }
                span aria-hidden="true" { (keycap("f")) }
            }
        }
    }
}

/// How the drafts of the `shown` run, one of `key`'s `runs`, can be revised.
fn revise_shown(
    app: &App,
    key: &PrKey,
    shown: Option<&ReviewRun>,
    runs: &[ReviewRun],
    revisable: bool,
    since: i64,
) -> Result<Revise, Error> {
    let Some(run) = shown else {
        return Ok(Revise::default());
    };
    Revise::new(run, runs, revisable, Some(since))
        .warned(&app.store(), run.id)
        .map_err(Error::pr(key))
}

/// Whether a run's drafts can each be revised with the agent, and how the
/// revisions of them asked for so far went.
#[derive(Debug, Default)]
pub struct Revise {
    /// The run succeeded and has an agent session to resume.
    open: bool,
    /// The latest regeneration of each draft on its own, by draft.
    runs: HashMap<i64, ReviewRun>,
    /// When the page asked for the PR's comments, which a revision's
    /// redirect back to it carries, if the page says; see [`Views`].
    since: Option<i64>,
    /// What there is to warn of before the agent starts again on the run's commit.
    hold: Option<ClaudeHold>,
}

impl Revise {
    /// For `run`'s drafts, from its PR's `runs`; `revisable` if it has a
    /// session to resume, on a page that asked for the PR's comments at
    /// `since`, if it says.
    pub fn new(run: &ReviewRun, runs: &[ReviewRun], revisable: bool, since: Option<i64>) -> Self {
        let mut latest = HashMap::new();
        // Newest first, so the first of each draft's is its latest.
        for other in runs {
            if let Some(draft) = other.draft_id {
                latest.entry(draft).or_insert_with(|| other.clone());
            }
        }
        Self {
            open: revisable && run.status == "succeeded",
            runs: latest,
            since,
            hold: None,
        }
    }

    /// With the warning that `run`, whose drafts they are, calls for.
    fn warned(self, store: &sanic_store::Store, run: i64) -> color_eyre::Result<Self> {
        let hold = if self.open {
            regenerate::run_hold(store, run)?
        } else {
            None
        };
        Ok(Self { hold, ..self })
    }

    /// As [`Revise::new`], reading what it needs from the store.
    pub fn load(
        store: &sanic_store::Store,
        key: &PrKey,
        run: &ReviewRun,
    ) -> color_eyre::Result<Self> {
        let revisable = store.session_run(run.id)?.is_some();
        Self::new(run, &store.review_runs(key)?, revisable, None).warned(store, run.id)
    }
}

/// The PR's threads as the whole-PR section shows them: they're on it even
/// when nothing here has reviewed it, so the run and its head are the
/// shown review's only if there is one.
fn whole_pr<'a>(
    app: &'a App,
    pr: &'a PrPage,
    shown: Option<&'a ReviewRun>,
    polled: &'a threads::Polled,
    diff: Option<&'a DiffIndex>,
) -> Existing<'a> {
    Existing {
        key: &pr.key,
        threads: &polled.threads,
        head: shown.map_or(&pr.head_sha, |run| &run.head_sha),
        run: shown.map(|run| run.id),
        pr_head: &pr.head_sha,
        diff,
        me: &app.me,
        own_pr: is_login(&pr.author, &app.me),
        approved_at: polled.approved_at.as_deref(),
        posted: &polled.posted,
        pr_author: &pr.author,
        now: app.clock.now(),
    }
}

/// A thread's link to put the agent on it: revising the shown review with
/// the thread quoted, or, with no review to revise, reviewing the PR.
fn ask_the_agent(key: &PrKey, shown: Option<&ReviewRun>, thread: &Thread) -> Markup {
    let href = match shown.filter(|run| run.status == "succeeded") {
        Some(run) => {
            let about = serde_urlencoded::to_string([("about", &thread.id)]).unwrap_or_default();
            format!("{}/runs/{}/regenerate?{about}", pr_href(key), run.id)
        }
        None => format!("{}/review-now", pr_href(key)),
    };
    html! {
        p.thread-act {
            a.linkbtn data-dialog href=(href) { "Agent…" }
            span.dim { "drafts an answer you review before it's posted" }
        }
    }
}

/// What the Review and Files changed tabs draw from: the shown run, its
/// drafts and the diff they're on.
struct Review<'a> {
    app: &'a App,
    pr: &'a PrPage,
    run: &'a ReviewRun,
    drafts: &'a [DraftRow],
    diff: Option<&'a DiffIndex>,
    existing: Existing<'a>,
    views: &'a Views,
    revise: &'a Revise,
    drift: Option<&'a Drift<'a>>,
    /// Whether the page follows an Accept all that took drafts of this run.
    accepted_all: bool,
}

/// The newest of `runs`, which are newest first, that succeeded: the one
/// whose drafts there are to decide on.
fn latest_succeeded(runs: &[ReviewRun]) -> Option<&ReviewRun> {
    runs.iter().find(|run| run.status == "succeeded")
}

/// What the Files changed tab shows while the shown run hasn't succeeded:
/// a run's diff (see [`OtherDiff`]), or else, when no run has one, the
/// PR's diff at its head, read from the mirror. Only `fetch`, for a page
/// on Files changed, fetches a head the mirror lacks.
async fn unfinished_diff(
    app: &Shared,
    pr: &PrPage,
    shown: Option<&ReviewRun>,
    runs: &[ReviewRun],
    fetch: bool,
) -> Result<(Option<OtherDiff>, Option<HeadDiff>), Error> {
    let key = &pr.key;
    if let Some(other) = OtherDiff::load(app, key, shown, runs).map_err(Error::pr(key))? {
        return Ok((Some(other), None));
    }
    if pr.head_sha.is_empty() || pr.base_sha.is_empty() {
        return Ok((None, None));
    }
    Ok((
        None,
        Some(head_diff::load(app, key, &pr.base_sha, &pr.head_sha, fetch).await),
    ))
}

/// The Files changed tab for the PR's diff at its head, with the tabs:
/// the diff, with the threads on the head and no drafts, or while the
/// mirror is fetching it a line saying so, which rereads itself until
/// the diff is there.
fn head_files(u: &Unfinished<'_>, at_head: &HeadDiff, files: Option<usize>) -> Markup {
    let (key, head) = (&u.pr.key, u.pr.head_sha.as_str());
    // Unfetched only off Files changed; were it here, the reread fetches.
    let loading = matches!(at_head, HeadDiff::Loading | HeadDiff::Unfetched);
    let poll = u.views.href(key, View::Files);
    // A run of the PR that's queued or running hasn't written its diff yet.
    let coming = u
        .runs
        .iter()
        .any(|run| matches!(run.status.as_str(), "queued" | "running"));
    html! {
        div #prdiff hx-get=[loading.then_some(&poll)] hx-trigger=[loading.then_some(crate::live::TRIGGER)]
            hx-select=[loading.then_some("#prdiff")] hx-swap=[loading.then_some("outerHTML")] {
            (u.views.tabs(key, None, files))
            @match at_head {
                HeadDiff::Ready(diff) => {
                    @let existing = whole_pr(u.app, u.pr, None, u.polled, Some(diff));
                    (strip::strip(None, threads::Summary::of(existing, &[]).as_ref().map(threads::Summary::line), tool_outputs::segment(u.app, key)))
                    (files::section(&files::Files {
                        app: u.app,
                        source: files::Source::head(key, head, &u.pr.base_sha),
                        diff,
                        drafts: &[],
                        existing,
                        layout: u.views.layout,
                        layout_href: &|layout| u.views.href_with(key, View::Files, layout),
                        expandable: u.views.expandable,
                        revise: &Revise::default(),
                    }))
                }
                // Plain lines, not a run's status panel: no review runs.
                HeadDiff::Loading | HeadDiff::Unfetched => {
                    p.headnote.dim {
                        "Fetching the PR's diff at " code { (short(head)) }
                        " into the local mirror"
                        @if !coming { "; no review is running" }
                        ". It shows here once it's there."
                    }
                }
                HeadDiff::Failed(error) => {
                    p.headnote {
                        "Couldn't read the PR's diff at " code { (short(head)) } ": "
                        (first_line(error))
                    }
                }
            }
        }
    }
}

/// The diff the Files changed tab shows while the shown run hasn't
/// succeeded: that of the PR's current run, the latest that succeeded,
/// with that run's drafts in it, or else, when that has none, the shown
/// run's own `pr.diff`, if it got as far as writing one, with none.
struct OtherDiff {
    run: ReviewRun,
    /// It's the shown run's own diff, as no run that succeeded has one.
    own: bool,
    diff: DiffIndex,
    drafts: Vec<DraftRow>,
    revise: Revise,
}

impl OtherDiff {
    /// For `shown`, one of the PR's `runs`, or none; `None` if neither the
    /// current run nor it has a diff.
    fn load(
        app: &App,
        key: &PrKey,
        shown: Option<&ReviewRun>,
        runs: &[ReviewRun],
    ) -> color_eyre::Result<Option<Self>> {
        if let Some(run) = latest_succeeded(runs)
            && let Some(diff) = read_diff(app, run.id)
        {
            let store = app.store();
            return Ok(Some(Self {
                run: run.clone(),
                own: false,
                diff,
                drafts: store.draft_rows(run.id)?,
                revise: Revise::load(&store, key, run)?,
            }));
        }
        let Some(run) = shown else {
            return Ok(None);
        };
        Ok(read_diff(app, run.id).map(|diff| Self {
            run: run.clone(),
            own: true,
            diff,
            drafts: Vec::new(),
            revise: Revise::default(),
        }))
    }

    /// The Files changed tab: the strip, with `drift` and the threads, then
    /// the diff, with the run's drafts and the threads on its head.
    fn files(
        &self,
        app: &App,
        pr: &PrPage,
        runs: &[ReviewRun],
        polled: &threads::Polled,
        views: &Views,
        drift: Option<&Drift<'_>>,
    ) -> Markup {
        let key = &pr.key;
        let existing = whole_pr(app, pr, Some(&self.run), polled, Some(&self.diff));
        let n = run_number(runs, self.run.id);
        let run = html! { a href={ (pr_href(key)) "?run=" (self.run.id) } { "run " (n) } };
        let label = if self.own {
            html! { "The diff " (run) " was given, as no run that succeeded has one" }
        } else {
            html! { "The diff " (run) ", the latest that succeeded, reviewed" }
        };
        html! {
            (strip::strip(drift, threads::Summary::of(existing, &self.drafts).as_ref().map(threads::Summary::line), tool_outputs::segment(app, key)))
            (files::section(&files::Files {
                app,
                source: files::Source::run_as(key, &self.run, label),
                diff: &self.diff,
                drafts: &self.drafts,
                existing,
                layout: views.layout,
                layout_href: &|layout| views.href_with(key, View::Files, layout),
                expandable: views.expandable,
                revise: &self.revise,
            }))
        }
    }
}

/// What the page draws from while the shown run hasn't succeeded, or
/// there's none.
struct Unfinished<'a> {
    app: &'a App,
    pr: &'a PrPage,
    runs: &'a [ReviewRun],
    shown: Option<&'a ReviewRun>,
    other: Option<&'a OtherDiff>,
    /// The PR's diff at its head, when no run has one.
    at_head: Option<&'a HeadDiff>,
    polled: &'a threads::Polled,
    views: &'a Views,
    drift: Option<&'a Drift<'a>>,
}

/// The tabs, when there's a diff to show, and under the one shown: for
/// Review, the status panel beside the sidebar; for Files changed, the
/// diff at full width. `after` follows either.
fn unfinished(u: &Unfinished<'_>, side: &Side<'_>, after: &Markup) -> Markup {
    let key = &u.pr.key;
    let files = match (u.other, u.at_head) {
        (Some(other), _) => Some(Some(other.diff.files().len())),
        (None, Some(HeadDiff::Ready(diff))) => Some(Some(diff.files().len())),
        (None, Some(_)) => Some(None),
        (None, None) => None,
    };
    let actions = html! {
        // The sidebar's, which have no room beside the diff.
        details.prmore {
            summary { "PR actions and run details" }
            (side.actions())
            (side.run())
        }
    };
    html! {
        @match (u.views.shown, u.other, u.at_head) {
            (View::Files, Some(other), _) => {
                // What the head's diff polls for while it loads, as a run
                // that writes its own diff meanwhile replaces it.
                div #prdiff {
                    @if let Some(files) = files { (u.views.tabs(key, None, files)) }
                    (other.files(u.app, u.pr, u.runs, u.polled, u.views, u.drift))
                }
                (actions)
                (after)
            }
            (View::Files, None, Some(at_head)) => {
                (head_files(u, at_head, files.flatten()))
                (actions)
                (after)
            }
            _ => {
                @if let Some(files) = files { (u.views.tabs(key, None, files)) }
                div.prcols {
                    div.prmain {
                        @if let Some(run) = u.shown {
                            (run_pending(key, run, u.runs, run_wait(u.app, Some(run))))
                        } @else if u.runs.is_empty() {
                            p.dim { "No reviews yet." }
                        } @else {
                            p.dim { "No review has finished yet, so there are no drafts." }
                        }
                        (after)
                    }
                    (side.sidebar(None))
                }
            }
        }
    }
}

/// What `run`, if it's running, waits for before its agent starts.
pub(crate) fn run_wait(app: &App, run: Option<&ReviewRun>) -> Option<RunWait> {
    run.filter(|run| run.status == "running")
        .and_then(|run| app.control.run_wait(run.id))
}

/// Where the drafts would be, for a run that hasn't succeeded and so has
/// none: its status, a way to its output, and the way to the drafts of the
/// latest run that did succeed.
fn run_pending(key: &PrKey, run: &ReviewRun, runs: &[ReviewRun], wait: Option<RunWait>) -> Markup {
    let n = run_number(runs, run.id);
    let output = |words: &'static str| html! { a href=(output::href(key, run.id)) { (words) } };
    let (icon, body) = match run.status.as_str() {
        "queued" => (
            Shape::Ring,
            html! {
                b { "Run " (n) " is " span.(run_class(&run.status)) { "queued" } "." }
                " Its drafts show here once it has run. " (output("Watch the output"))
            },
        ),
        "running" => (
            Shape::Spinner,
            html! {
                b { "Run " (n) " is " span.(run_class(&run.status)) { "running" } }
                @if let Some(at) = &run.started_at { " since " (when(at)) }
                @if let Some(wait) = wait { ", " (wait.words()) }
                ". Its drafts show here once it finishes. "
                (output("Watch the output"))
            },
        ),
        status => (
            if matches!(status, "failed" | "crashed") {
                Shape::Cross
            } else {
                Shape::Dash
            },
            html! {
                b { "Run " (n) " " span.(run_class(status)) { (status) } "," }
                " so it has no drafts."
                @if matches!(status, "failed" | "crashed") {
                    @if let Some(error) = &run.error { " " (first_line(error)) }
                }
                " " (output("Output"))
            },
        ),
    };
    html! {
        section #drafts.runpending {
            p.words { (shape(icon)) span { (body) } }
            (output::run_log(key, run, matches!(run.status.as_str(), "queued" | "running")))
            @if let Some(done) = latest_succeeded(runs) {
                p.dim {
                    "The drafts of run " (run_number(runs, done.id)) ", the latest that succeeded, are at "
                    a href={ (pr_href(key)) "?run=" (done.id) } { "run " (run_number(runs, done.id)) }
                    "."
                }
            }
        }
    }
}

/// What the page's sidebar draws from, besides the review itself.
struct Side<'a> {
    app: &'a App,
    header: &'a Header<'a>,
    reviewers: &'a [Reviewer],
}

/// The tabs, when the run has a diff, and under the one shown: for Review,
/// what will be posted beside the sidebar, with your review in it (the
/// review body, then the comments on the code); for Files changed, the
/// diff at full width under a compact bar. `after` follows the drafts or
/// the files.
fn review(r: &Review<'_>, side: &Side<'_>, after: &Markup) -> Markup {
    let key = &r.pr.key;
    let threads = threads::Summary::of(r.existing, r.drafts);
    // The Review view has them by its comments' heading, if it has one.
    let in_strip = (r.views.shown == View::Files && r.diff.is_some()) || r.drafts.is_empty();
    let notes = html! {
        (accept_all_after_bar(r.app, key, r.run, r.drafts, r.views))
        (strip::strip(r.drift, threads.as_ref().filter(|_| in_strip).map(threads::Summary::line), tool_outputs::segment(r.app, key)))
        @if let Some(n) = r.run.in_progress_comments.filter(|&n| n > 0) {
            p.seen {
                "The agent saw " (n) " of your pending review "
                @if n == 1 { "comment" } @else { "comments" }
                " on GitHub, and was asked to check them, not repeat them. That review is "
                "yours to submit there."
            }
        }
    };
    // The files view needs the diff.
    let tabs = r.diff.map(|diff| {
        r.views
            .tabs(key, Some(r.drafts.len()), Some(diff.files().len()))
    });
    html! {
        @match (r.views.shown, r.diff) {
            (View::Files, Some(diff)) => {
                // What the head's diff polls for while it loads, as a run
                // that succeeds meanwhile replaces it.
                div #prdiff {
                    @if let Some(tabs) = &tabs { (tabs) }
                    (review_form(r, true))
                    (notes)
                    (files::section(&files::Files {
                        app: r.app,
                        source: files::Source::run(key, r.run),
                        diff,
                        drafts: r.drafts,
                        existing: r.existing,
                        layout: r.views.layout,
                        layout_href: &|layout| r.views.href_with(key, View::Files, layout),
                        expandable: r.views.expandable,
                        revise: r.revise,
                    }))
                }
                // The sidebar's, which have no room beside the diff.
                details.prmore {
                    summary { "PR actions and run details" }
                    (side.actions())
                    (side.run())
                }
                (after)
            }
            _ => {
                @if let Some(tabs) = &tabs { (tabs) }
                div.prcols {
                    div.prmain {
                        (notes)
                        // A run still going has no diff yet; the banner says so.
                        @if r.diff.is_none() && !matches!(r.run.status.as_str(), "queued" | "running") {
                            div.banner { "This run's diff is gone, so drafts are shown without context." }
                        }
                        section #drafts {
                            @if !r.drafts.is_empty() {
                                (posting_heading())
                                @for draft in r.drafts.iter().filter(|d| d.kind == "summary") {
                                    (draft_card(r.app, draft, r.diff, r.existing, r.revise))
                                }
                                (comments_heading(r.drafts, threads.as_ref()))
                                @for draft in r.drafts.iter().filter(|d| d.kind != "summary") {
                                    (draft_card(r.app, draft, r.diff, r.existing, r.revise))
                                }
                                @if r.drafts.iter().all(|d| d.kind == "summary") {
                                    p.dim { "No comments on the code in this run." }
                                }
                            }
                        }
                        (output::run_log(key, r.run, false))
                        (after)
                    }
                    (side.sidebar(Some(r)))
                }
            }
        }
    }
}

/// The heading over the drafts. What isn't posted says so where it is, and
/// so does Preview, of when the rest is.
fn posting_heading() -> Markup {
    html! { div.posting-h { h2 { "What will be posted" } } }
}

/// The heading over the comment drafts, with how many are in each status,
/// and the PR's existing `threads`.
/// `retally` keeps the `data-ccount` numbers current as you decide. Posted
/// and dismissed show only when there are some.
fn comments_heading(drafts: &[DraftRow], threads: Option<&threads::Summary>) -> Markup {
    let count = |status: &str| {
        drafts
            .iter()
            .filter(|d| d.kind != "summary" && d.status == status)
            .count()
    };
    let tag = |status: &str, tone: &str, always: bool| {
        let n = count(status);
        html! {
            @if always || n > 0 {
                span.stag.(tone) { span data-ccount=(status) { (n) } " " (status) }
            }
        }
    };
    html! {
        div.comments-h {
            h2 { "Comments on the code" }
            (tag("pending", "t-wait", true))
            (tag("accepted", "t-good", true))
            (tag("rejected", "t-done", true))
            (tag("posted", "t-done", false))
            (tag("dismissed", "t-done", false))
            @if let Some(threads) = threads { (threads.note()) }
        }
    }
}

/// The verdict the agent suggested for `run`, as GitHub names it, and the one the
/// form starts on: the suggestion, Approve only when `accepted_all`.
fn verdicts(
    run: &ReviewRun,
    own_pr: bool,
    accepted_all: bool,
) -> (Option<&'static str>, &'static str) {
    let suggested = match run.suggested_verdict.as_deref() {
        Some("comment") => Some("COMMENT"),
        Some("request_changes") => Some("REQUEST_CHANGES"),
        // GitHub refuses an approval of your own PR.
        Some("approve") if !own_pr => Some("APPROVE"),
        _ => None,
    };
    // Approve is only labelled on load; Accept all is the user's act, so it may check it.
    let preselect = suggested
        .filter(|&s| accepted_all || s != "APPROVE")
        .unwrap_or("COMMENT");
    (suggested, preselect)
}

/// The bar of how many drafts are decided: accepted, then rejected, of
/// `total`. An image, whose label says it for those who can't see it.
fn progress(accepted: usize, rejected: usize, total: usize, label: &str) -> Markup {
    // Counts of drafts, far below what an f64 holds exactly.
    #[allow(clippy::cast_precision_loss)]
    let pct = |n: usize| {
        if total == 0 {
            0.0
        } else {
            n as f64 * 100.0 / total as f64
        }
    };
    html! {
        div.progress role="img" aria-label=(label) {
            // Attributes, not `style`: the page's CSP has no inline styles.
            svg width="100%" height="8" aria-hidden="true" {
                rect.acc x="0" y="0" width={ (format!("{:.2}", pct(accepted))) "%" } height="8" {}
                rect.rej x={ (format!("{:.2}", pct(accepted))) "%" } y="0"
                    width={ (format!("{:.2}", pct(rejected))) "%" } height="8" {}
            }
        }
    }
}

/// Every draft in the order of the page, by its status, where it is and how
/// severe, each a link to its card: which are left, not just how many.
/// `retally` keeps the statuses current as you decide.
fn outline(drafts: &[DraftRow]) -> Markup {
    let (body, comments): (Vec<_>, Vec<_>) = drafts.iter().partition(|d| d.kind == "summary");
    html! {
        @if !drafts.is_empty() {
            ol.outline {
                @for draft in body.into_iter().chain(comments) {
                    li.(draft.status) data-outline=(draft.id) {
                        span.mk { span.vh { (draft.status) } }
                        a href={ "#draft-" (draft.id) } {
                            @if draft.kind == "summary" {
                                "Review body"
                            } @else {
                                (visible_text(&anchor(draft)))
                            }
                        }
                        @if let Some(severity) = draft.severity.as_ref().filter(|_| draft.kind != "summary") {
                            span.sv.hot[severity_tone(severity) == "t-bad"] { (severity) }
                        }
                    }
                }
            }
        }
    }
}

/// Your review: how far through the drafts you are, the verdict, and
/// Preview, which is a post to the preview route: picking Approve is
/// something only this page can do (see `submit::pick`), and nothing is
/// posted until the preview is confirmed. `compact` is the one-line bar
/// the files view keeps above its diff.
///
/// The script shows the preview in the drafts' place, where the same button
/// posts it, so everything over the button keeps its room when it has
/// nothing to offer (`gone`), and the script finds each verdict's words for
/// the button in its `data-post`.
fn review_form(r: &Review<'_>, compact: bool) -> Markup {
    let (suggested, preselect) = verdicts(r.run, r.existing.own_pr, r.accepted_all);
    let preview = format!("{}/runs/{}/preview", pr_href(&r.pr.key), r.run.id);
    let count = |status: &str| r.drafts.iter().filter(|d| d.status == status).count();
    let total = r.drafts.len();
    let (pending, accepted, rejected, dismissed) = (
        count("pending"),
        count("accepted"),
        count("rejected"),
        count("dismissed"),
    );
    // Posted drafts were accepted; dismissed ones were set aside.
    let posted = count("posted");
    let acceptable = r.drafts.iter().filter(|d| acceptable(d)).count();
    let label = {
        let dismissed = (dismissed > 0).then(|| format!(", {dismissed} dismissed"));
        format!(
            "{accepted} accepted, {rejected} rejected, {pending} pending{}",
            dismissed.unwrap_or_default()
        )
    };
    html! {
        form.yourreview.compact[compact] #review-bar method="post" action=(preview) {
            (csrf_field(r.app))
            @if !compact { h3 { "Your review" } }
            div.decided {
                span {
                    b { span data-prog="decided" { (total - pending) } " of " span data-prog="total" { (total) } }
                    " decided"
                }
                span.dim { span data-prog="left" { (pending) } " left" }
            }
            @if !compact {
                (progress(accepted + posted, rejected + dismissed, total, &label))
                (outline(r.drafts))
            }
            span.tally {
                b data-count="pending" { (pending) } " pending · "
                b.ok data-count="accepted" { (accepted) } " accepted · "
                b data-count="rejected" { (rejected) } " rejected"
                @if dismissed > 0 {
                    " · " b data-count="dismissed" { (dismissed) } " dismissed by the agent"
                }
            }
            (accept_all_button(acceptable))
            fieldset.verdict {
                legend.vh { "Review verdict" }
                @for (event, about, k) in [
                    (ReviewEvent::Comment, "Feedback without approval.", "1"),
                    (ReviewEvent::Approve, "Feedback and approve merging.", "2"),
                    (ReviewEvent::RequestChanges, "Feedback that must be addressed.", "3"),
                ] {
                    @let value = event.as_str();
                    label.vcard title=(about) {
                        input type="radio" name="event" value=(value) checked[value == preselect]
                            data-post=(submit::post_label(event));
                        span.vl {
                            b { (submit::verdict_label(event)) }
                            @if suggested == Some(value) {
                                " " span.sugg title="The agent's suggestion." { "Agent suggests" }
                            }
                        }
                        span.vk aria-hidden="true" { (keycap(k)) }
                    }
                }
            }
            button.btn.primary #preview type="submit" name="accept" value="all" {
                span.w {
                    @if acceptable > 0 { "Accept " (acceptable) " and preview" } @else { "Preview" }
                }
                (page::send_key())
            }
            button.btn.gone[acceptable == 0 || accepted == 0] #preview-only type="submit" {
                span.w { "Preview only the " (accepted) " accepted" }
                (keycap("p"))
            }
            @if !compact {
                p.nopost.dim data-sent-once=(submit::SENT_ONCE) {
                    "Nothing is posted until you confirm the preview."
                }
            }
        }
    }
}

impl Side<'_> {
    /// Beside the drafts: your review, who has reviewed, the run, and what
    /// else you can do with the PR. `review` is none while no run has
    /// finished.
    fn sidebar(&self, review: Option<&Review<'_>>) -> Markup {
        let h = self.header;
        html! {
            aside.prside {
                @if let Some(r) = review {
                    section.sidesec { (review_form(r, false)) }
                }
                (self.reviewers())
                @if !h.runs.is_empty() { (self.run()) }
                section.sidesec { (self.actions()) }
            }
        }
    }

    /// The shown run, then the PR's runs and what the shown one had beyond
    /// the PR, each folded: for when you wonder how the drafts came to be.
    fn run(&self) -> Markup {
        let h = self.header;
        let key = &h.pr.key;
        html! {
            section.sidesec {
                @if let Some(run) = h.shown { (run_details(h, run)) }
                div.runmore {
                    @if !h.runs.is_empty() { (run_list(key, h.runs, h.shown)) }
                    @if let Some(run) = h.shown { (context::section(self.app, key, run)) }
                }
            }
        }
    }

    /// Each person's latest review, and your own request, if there's one.
    fn reviewers(&self) -> Markup {
        let pr = self.header.pr;
        let me = |login: &str| is_login(login, &self.app.me);
        let asked = pr.review_requested && !self.reviewers.iter().any(|r| me(&r.login));
        html! {
            @if !self.reviewers.is_empty() || asked {
                section.sidesec {
                    h3 { "Reviewers" }
                    ul.reviewers {
                        @for r in self.reviewers {
                            @let (words, class) = match r.state.as_str() {
                                "APPROVED" => ("Approved", "ok"),
                                "CHANGES_REQUESTED" => ("Changes requested", "bad"),
                                "DISMISSED" => ("Dismissed", "dim"),
                                _ => ("Commented", "dim"),
                            };
                            li {
                                b { @if me(&r.login) { "you" } @else { (r.login) } }
                                span.(class) { (words) }
                            }
                        }
                        @if asked {
                            li { b { "you" } b { "Requested" } }
                        }
                    }
                }
            }
        }
    }

    /// What the keys `r`, `x`, `i` and `c` act on, which is this element, and
    /// what `o` opens when nothing selected has a page of its own on GitHub,
    /// and the buttons for the rest: revising, ignoring, effort, archiving.
    fn actions(&self) -> Markup {
        let h = self.header;
        let pr = h.pr;
        let href = pr_href(&pr.key);
        let ignorable = h
            .owed
            .filter(|o| !h.not_polled && h.overview.is_listed(&o.key));
        html! {
            div.pract #pr-actions data-github=(pr.key.url())
                data-review-now={ (href) "/review-now" }
                data-ignore=[ignorable.map(|_| format!("{href}/ignore"))]
                data-chat=[h.chat.then_some("#chat")] {
                @if h.revisable {
                    @if let Some(run) = h.shown {
                        a.btn.sm href={ (href) "/runs/" (run.id) "/regenerate" } data-dialog
                            title="Revise this review with the agent, from your instruction" {
                            "Agent…"
                        }
                    }
                }
                @if ignorable.is_some() {
                    a.btn.sm href={ (href) "/ignore" } { "Ignore by title" (keycap("i")) }
                }
                (effort_form(self.app, pr))
                (archive_form(self.app, &pr.key, pr.archived, None))
            }
        }
    }
}

/// The shown run: which it is, when there are more, its commit, profile,
/// effort and skills, how long it took, and the way to its output.
fn run_details(h: &Header<'_>, run: &ReviewRun) -> Markup {
    let pr = h.pr;
    let skills = run
        .procedure_check
        .as_ref()
        .map_or_default(|c| &c.report[..]);
    html! {
        h3 { "Run details" }
        dl.rundl {
            @if h.runs.len() > 1 {
                dt { "Run" }
                dd {
                    (run_number(h.runs, run.id)) " of " (h.runs.len()) ", "
                    (when(run.finished_at.as_deref().unwrap_or(&run.queued_at)))
                }
            }
            dt { "Commit" }
            dd {
                code { (short(&run.head_sha)) }
                @if run.head_sha == pr.head_sha { " " span.ok { "head" } }
            }
            dt { "Profile" } dd { (run.profile) }
            dt { "Effort" }
            dd {
                @if let Some(effort) = run.effort { (effort.name()) } @else { "profile's" }
            }
            @if !skills.is_empty() {
                dt { "Skills" }
                dd {
                    @for skill in skills {
                        div { code { (skill.skill) } " " (skill.status.as_str()) }
                    }
                }
            }
            @if let Some(took) = took(run) { dt { "Took" } dd { (took) } }
        }
        p.rundl-links { a href=(output::href(&pr.key, run.id)) { "Output" } }
    }
}

/// Whether Accept all would accept `draft`: it's pending, and the agent
/// doesn't flag it obsolete.
fn acceptable(draft: &DraftRow) -> bool {
    draft.status == "pending" && draft.obsolete.is_none()
}

/// Accept all's button, for the review bar, keeping its room but unseen if
/// `n`, how many it would accept, is 0. Its form is
/// [`accept_all_after_bar`]'s: forms don't nest, and the bar is one.
fn accept_all_button(n: usize) -> Markup {
    html! {
        button.btn.gone[n == 0] #accept-all type="submit" form="accept-all-form"
            title="Accept every pending draft; nothing is posted until you submit. Undo follows." {
            "Accept all (" span data-accept-count { (n) } ")" (keycap("Y"))
        }
    }
}

/// What follows the review bar: the form Accept all's button submits,
/// and the line about an Accept all just done. The form is
/// posted with htmx when the script is here, redrawing the page's `main`
/// so every card and the tally change at once, and as a plain form
/// otherwise.
fn accept_all_after_bar(
    app: &App,
    key: &PrKey,
    run: &ReviewRun,
    drafts: &[DraftRow],
    views: &Views,
) -> Markup {
    let action = format!("{}/runs/{}/accept-all", pr_href(key), run.id);
    html! {
        form #accept-all-form method="post" action=(action) hidden
            hx-post=(action) hx-target="main" hx-select="main" hx-swap="outerHTML" {
            (csrf_field(app))
            (view_fields(views))
        }
        @if let Some(note) = &views.accept {
            (note.line(app, key, run, drafts, views))
        }
    }
}

/// Which view the page shows, and when it asked for the PR's comments,
/// for a form that comes back to it.
fn view_fields(views: &Views) -> Markup {
    html! {
        input type="hidden" name="since" value=(views.since);
        @if views.shown == View::Files {
            input type="hidden" name="view" value=(views.shown.as_str());
            input type="hidden" name="layout" value=(views.layout.as_str());
        }
    }
}

/// What the page says about an Accept all or its Undo that has just
/// happened, as the query it was redirected with has it. The query only
/// picks the words and the Undo offered; it changes nothing.
enum AcceptNote {
    /// The drafts Accept all accepted.
    Accepted(Vec<i64>),
    /// How many drafts Undo put back.
    Undone(usize),
}

impl AcceptNote {
    fn new(query: &PageQuery) -> Option<Self> {
        match (&query.accepted, query.unaccepted) {
            (Some(ids), _) => Some(Self::Accepted(parse_ids(ids).ok()?)),
            (None, Some(n)) => Some(Self::Undone(n)),
            (None, None) => None,
        }
    }

    /// The drafts of `drafts` that an Accept all named, as the run's own only:
    /// a made-up URL can't claim another run's.
    fn named<'d>(ids: &[i64], drafts: &'d [DraftRow]) -> Vec<&'d DraftRow> {
        drafts.iter().filter(|d| ids.contains(&d.id)).collect()
    }

    /// Whether this is an Accept all that took at least one of `drafts`.
    fn accepted_any(&self, drafts: &[DraftRow]) -> bool {
        matches!(self, Self::Accepted(ids) if !Self::named(ids, drafts).is_empty())
    }

    fn line(
        &self,
        app: &App,
        key: &PrKey,
        run: &ReviewRun,
        drafts: &[DraftRow],
        views: &Views,
    ) -> Markup {
        let flagged = drafts
            .iter()
            .filter(|d| d.status == "pending" && d.obsolete.is_some())
            .count();
        let (said, undo) = match self {
            Self::Undone(n) => (
                format!("Put {} back to pending.", count_drafts(*n)),
                Vec::new(),
            ),
            Self::Accepted(ids) => {
                let mine = Self::named(ids, drafts);
                let said = if mine.is_empty() {
                    String::from("Nothing to accept.")
                } else {
                    format!("Accepted {}.", count_drafts(mine.len()))
                };
                let undo = mine
                    .iter()
                    .filter(|d| d.status == "accepted" && d.choice.is_none())
                    .map(|d| d.id)
                    .collect();
                (said, undo)
            }
        };
        let action = format!("{}/runs/{}/accept-all/undo", pr_href(key), run.id);
        html! {
            div.note #accept-note role="status" {
                (said)
                @if matches!(self, Self::Accepted(_)) && flagged > 0 {
                    " " (flagged) " flagged probably obsolete left pending."
                }
                @if !undo.is_empty() {
                    " "
                    form method="post" action=(action)
                        hx-post=(action) hx-target="main" hx-select="main" hx-swap="outerHTML" {
                        (csrf_field(app))
                        (view_fields(views))
                        input type="hidden" name="ids" value=(join_ids(&undo));
                        button.btn type="submit" { "Undo" }
                    }
                }
            }
        }
    }
}

fn count_drafts(n: usize) -> String {
    if n == 1 {
        "1 draft".into()
    } else {
        format!("{n} drafts")
    }
}

fn join_ids(ids: &[i64]) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// The most ids one Undo names: far more than a run has drafts.
const MOST_IDS: usize = 5000;

/// Draft ids as a comma-separated list; nothing else is accepted.
fn parse_ids(text: &str) -> Result<Vec<i64>, Error> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let ids = text
        .split(',')
        .map(|id| id.trim().parse::<i64>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| Error::Refused("`ids` must be draft ids separated by commas".into()))?;
    if ids.len() > MOST_IDS {
        return Err(Error::Refused(format!(
            "`ids` names more than {MOST_IDS} drafts"
        )));
    }
    Ok(ids)
}

/// One draft, as a framed card: a header of its anchor and tags, the diff
/// around it, the existing threads it overlaps, and its body, which a click
/// or `e` turns into a box that saves as you leave it; then its private
/// note, and a footer to decide it, edit it, or revise it with the agent.
pub fn draft_card(
    app: &App,
    draft: &DraftRow,
    diff: Option<&DiffIndex>,
    existing: Existing<'_>,
    revise: &Revise,
) -> Markup {
    let editable = matches!(draft.status.as_str(), "pending" | "accepted" | "rejected");
    // Set aside by the agent: only to restore, or to decide on as it is.
    let dismissed = draft.status == "dismissed";
    // A rejected draft folds to one line.
    let open = draft.status != "rejected";
    let context = diff
        .filter(|_| open)
        .and_then(|diff| diff::context(diff, draft, existing));
    let overlapping = if open {
        existing.overlapping(draft)
    } else {
        Vec::new()
    };
    let accepted = accepted_label(draft, chosen(draft, existing), !overlapping.is_empty());
    let shown = shown_threads(draft, existing, &overlapping);
    // A comment still to decide sits in the thread it overlaps, as a reply.
    let nested = open && editable && draft.kind == "comment" && !shown.is_empty();
    let body = draft_body(app, draft, diff, editable);
    let dropped = draft
        .drop_reason
        .as_deref()
        .filter(|_| draft.status == "rejected");
    html! {
        article.draft.dc.(draft.status).summary[draft.kind == "summary"] #{ "draft-" (draft.id) }
            data-github=[existing.posted_link(draft)] {
            div.h {
                @if draft.kind == "summary" {
                    span.anc { "Review body" } span.tag-sum { "from you, as the top of the review" }
                } @else {
                    (icon("fileicon", &html! { path d="M4 1.8h5l3 3v9.4H4zM9 1.8v3h3" {} }))
                    @if let Some(url) = line_link(draft, existing.at()) {
                        (page::outbound(Some("anc"), &url, Some("On GitHub, at the reviewed commit"), &visible_text(&anchor(draft))))
                    } @else {
                        span.anc { (visible_text(&anchor(draft))) }
                    }
                    @if !overlapping.is_empty() {
                        a.tag-overlap href={ "#draft-" (draft.id) "-threads" }
                            title="An existing review thread is on these lines." {
                            "overlaps an existing thread"
                        }
                    }
                    @if draft.unanchored {
                        span.tag-body title="Not on a line of the diff, so GitHub won't take it inline. If you accept it, it's posted in the review body." {
                            "not in the diff → goes in the body"
                        }
                    }
                }
                @if let Some(from) = draft.based_on {
                    a.edited href={ "#draft-" (from) } { "revised from #" (from) }
                }
                @if draft.edited_body.is_some() { span.edited { "edited" } }
                @if draft.obsolete.is_some() && !dismissed && draft.status != "posted" {
                    a.tag-obsolete href={ "#draft-" (draft.id) "-obsolete" }
                        title="The agent no longer stands behind this draft; it still posts if accepted." {
                        "probably obsolete"
                    }
                }
                span.sp {
                    @if draft.kind != "summary" {
                        @if let Some(severity) = &draft.severity {
                            span.stag.sev.(severity).(severity_tone(severity)) { (severity) }
                        }
                        @if let Some(confidence) = &draft.confidence {
                            span.conf { (confidence) " confidence" }
                        }
                    }
                    (status_tag(draft, &accepted, dropped))
                    @if let Some(url) = existing.posted_as(draft.id).and_then(threads::link) {
                        (page::outbound(Some("gh"), url, Some("The thread it started on GitHub"), "Posted from here ↗"))
                    }
                }
            }
            @if let Some(context) = context { (context) }
            @if let Some(thread) = existing.posted_as(draft.id) { (posted_thread(existing, thread)) }
            @if open { (in_threads(app, draft, existing, &overlapping, &shown, nested.then_some(&body))) }
            @if !nested { (body) }
            (card_foot(draft, dropped, revise))
            // Once posted, it's settled.
            @if let Some(reason) = draft.obsolete.as_ref().filter(|_| draft.status != "posted") {
                (obsolete(app, draft, reason, dismissed, editable))
            }
            @if open { @if let Some(note) = &draft.note { (private_note(note)) } }
            (card_actions(app, draft, editable || dismissed, overlapping.is_empty(), dropped, revise))
            // Last, so no rule on the header's position shifts when it shows.
            @if draft.status == "accepted" { (one_line(app, draft, &status_tag(draft, &accepted, dropped))) }
        }
    }
}

/// An accepted draft's collapsed form for the files view: its tag, the
/// first line of what it posts as plain text, Expand and Undo. The script
/// shows it in place of the card; the stylesheet hides it elsewhere.
fn one_line(app: &App, draft: &DraftRow, tag: &Markup) -> Markup {
    let status = format!("/drafts/{}/status", draft.id);
    html! {
        div.oneline {
            (tag)
            span.first { (body_first_line(draft.body())) }
            button.btn.sm.expand type="button" data-expand-draft { "Expand" }
            form.undo-form method="post" action=(status) hx-post=(status)
                hx-target="closest article" hx-swap="outerHTML"
                hx-sync="closest article:queue all" {
                (csrf_field(app))
                button.btn.sm name="status" value="pending" { "Undo" }
            }
        }
    }
}

/// The first line of `body` with something on it, ignoring code-fence
/// markers; empty when there is none.
fn body_first_line(body: &str) -> &str {
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("```") && !l.starts_with("~~~"))
        .unwrap_or("")
}

/// How a severity's tag is toned.
fn severity_tone(severity: &str) -> &'static str {
    match severity {
        "blocker" | "major" => "t-bad",
        _ => "t-wait",
    }
}

/// A draft's status as a tag: its tone says where it stands. None while it's
/// pending, as its buttons say so.
fn status_tag(draft: &DraftRow, accepted: &str, dropped: Option<&str>) -> Markup {
    let (tone, words) = match draft.status.as_str() {
        "pending" => return html! {},
        "accepted" => ("t-good", accepted.to_owned()),
        "dismissed" => ("t-done", "dismissed by the agent".into()),
        "rejected" if dropped.is_some() => ("t-done", "dropped by the agent".into()),
        "rejected" => ("t-done", "rejected".into()),
        "posted" => ("t-done", "posted".into()),
        other => ("t-done", other.to_owned()),
    };
    html! { span.stag.st.(draft.status).(tone) { (words) } }
}

/// What can be done with a card, in a footer: Accept, Edit, Ask the agent
/// to revise and Reject for a pending draft, or Undo and the rest once it's
/// decided. A posted or stale draft has none. The decision's buttons are
/// one form, set to `display: contents` so they lay out with the rest; Edit
/// is among them, as it's only a button, so Accept, Edit, Reject read in
/// that order.
fn card_actions(
    app: &App,
    draft: &DraftRow,
    decidable: bool,
    alone: bool,
    dropped: Option<&str>,
    revise: &Revise,
) -> Markup {
    let editable = matches!(draft.status.as_str(), "pending" | "accepted" | "rejected");
    let underway = revise
        .runs
        .get(&draft.id)
        .is_some_and(|run| matches!(run.status.as_str(), "queued" | "running"));
    let revisable = revise.open && editable && !underway;
    html! {
        @if decidable {
            div.acts {
                (decide(app, draft, editable, alone, dropped))
                @if revisable { (revise_form(app, draft, revise)) }
            }
        }
    }
}

/// Accept and Reject for a pending draft, or the way back from its
/// decision: Undo, or Restore once the agent set it aside.
fn decide(
    app: &App,
    draft: &DraftRow,
    editable: bool,
    alone: bool,
    dropped: Option<&str>,
) -> Markup {
    let status = format!("/drafts/{}/status", draft.id);
    let dismissed = draft.status == "dismissed";
    html! {
        form.decide method="post" action=(status) hx-post=(status)
            hx-target="closest article" hx-swap="outerHTML"
            hx-sync="closest article:queue all" {
            (csrf_field(app))
            @if draft.status == "pending" {
                button.btn.primary.accept name="status" value="accepted"
                    title=[(!alone).then_some("As a comment of its own, not in the existing thread.")] {
                    @if alone { "Accept" } @else { "Post separately" }
                    (card_key("y"))
                }
                @if editable { (edit_button()) }
                button.btn.reject name="status" value="rejected" { "Reject" (card_key("n")) }
            } @else {
                button.btn.undo name="status" value="pending"
                    title=[(dropped.is_some() || dismissed).then_some("Put it back, pending")] {
                    @if dropped.is_some() || dismissed { "Restore" } @else { "Undo" }
                    (card_key("u"))
                }
                @if editable { (edit_button()) }
            }
        }
    }
}

/// Edit, as the e key: shown only with the script, since without it the
/// edit box already shows.
fn edit_button() -> Markup {
    html! { button.btn.editbtn type="button" data-edit-draft { "Edit" (card_key("e")) } }
}

/// Under a draft's body: why the agent dropped it, and how a revision of
/// it with the agent is going.
fn card_foot(draft: &DraftRow, dropped: Option<&str>, revise: &Revise) -> Markup {
    html! {
        @if let Some(reason) = dropped {
            div.dropped {
                b { "The agent dropped this draft" } span.dim { " (it's kept, rejected)" } ":"
                div.why { (markdown::render(reason, &markdown::Context::default())) }
            }
        }
        @if let Some(run) = revise.runs.get(&draft.id) { (revision_state(&draft.key, run)) }
    }
}

/// Why the agent thinks a draft obsolete: set aside, when it was pending,
/// or else flagged, with a way to clear the flag, since the draft is yours,
/// while it's `decidable`.
fn obsolete(app: &App, draft: &DraftRow, reason: &str, dismissed: bool, decidable: bool) -> Markup {
    let action = format!("/drafts/{}/obsolete", draft.id);
    html! {
        div.obsolete.flagged[!dismissed] #{ "draft-" (draft.id) "-obsolete" } {
            @if dismissed {
                b { "The agent dismissed this draft" }
                span.dim { " (it isn't posted unless you restore or accept it)" } ":"
            } @else {
                b { "Probably obsolete, the agent says" }
                span.dim { " (it's still yours: accepted, it's posted)" } ":"
            }
            div.why { (markdown::render(reason, &markdown::Context::default())) }
            @if decidable {
                form method="post" action=(action) hx-post=(action)
                    hx-target="closest article" hx-swap="outerHTML"
                    hx-sync="closest article:queue all" {
                    (csrf_field(app))
                    button.btn type="submit" { "Keep it: clear the flag" }
                }
            }
        }
    }
}

/// How the latest revision of a draft on its own went, linking the run
/// with the result.
fn revision_state(key: &PrKey, run: &ReviewRun) -> Markup {
    let href = format!("{}?run={}", pr_href(key), run.id);
    html! {
        div.revising.(run_class(&run.status)) {
            @match run.status.as_str() {
                "queued" | "running" => {
                    "The agent is revising this draft: " a href=(href) { "its run" } " is "
                    (run.status) ". The result is a new run; reload to see it."
                }
                "succeeded" => { "Revised with the agent in " a href=(href) { "a later run" } "." }
                status => {
                    "Revising this draft " (status) " in " a href=(href) { "its run" }
                    @if let Some(error) = &run.error { ": " span.error { (first_line(error)) } }
                    "."
                }
            }
        }
    }
}

/// "Ask the agent to revise": a box for your note to the agent about this
/// draft, e.g. why it's wrong or what to focus on, which starts a
/// regeneration of just this draft.
fn revise_form(app: &App, draft: &DraftRow, revise: &Revise) -> Markup {
    let action = format!("/drafts/{}/revise", draft.id);
    html! {
        details.revise {
            summary.btn title="Revise just this draft with the agent, from your note" {
                "Ask the agent to revise" (card_key("a"))
            }
            form method="post" action=(action) data-in-place {
                (csrf_field(app))
                (hold::shown_field(revise.hold.as_ref()))
                @if let Some(hold) = &revise.hold { (hold::run_warning(&draft.key, hold)) }
                @if let Some(since) = revise.since { input type="hidden" name="since" value=(since); }
                textarea name="instruction" rows="2" required
                    placeholder="e.g. not true because …; focus on the fix; reword" {}
                p.boxhint { (page::send_key()) " send to the agent · " (keycap("Esc")) " leave" }
                div.go {
                    button.btn.go type="submit" { "Revise with the agent" }
                    span.dim {
                        "Spends tokens. The result is a new run: this draft revised or dropped, "
                        "the others as they stand."
                    }
                }
            }
        }
    }
}

/// The agent's note on a draft, for you: a strip of its own, with a lock
/// and a label, since nothing in it is posted.
fn private_note(note: &str) -> Markup {
    html! {
        aside.pnote {
            (icon("lock", &html! {
                rect x="3" y="7" width="10" height="7" rx="1.5" {}
                path d="M5.5 7V5a2.5 2.5 0 0 1 5 0v2" {}
            }))
            div.pbody {
                div.lbl { "Private note · not posted" }
                (markdown::render(note, &markdown::Context::default()))
            }
        }
    }
}

/// The thread a draft was posted as, under its card once someone's
/// answered in it or resolved it.
fn posted_thread(existing: Existing<'_>, thread: &Thread) -> Markup {
    html! {
        @if thread.comments.len() > 1 || thread.resolved {
            div.overlaps {
                div.dim { "On GitHub:" }
                (threads::thread_box(existing.at(), existing.people(), existing.diff, thread))
            }
        }
    }
}

/// What an accepted draft says it posts: where, if it's in `chosen`, an
/// existing thread; else whether that's separately from threads it
/// `overlaps`.
fn accepted_label(draft: &DraftRow, chosen: Option<&Thread>, overlaps: bool) -> String {
    match &draft.choice {
        Some(ThreadChoice::React { comment, .. }) => {
            let by = chosen
                .and_then(|t| t.comments.iter().find(|c| c.id == *comment))
                .map_or("their", |c| c.author.as_str());
            format!("👍 on {by}'s comment instead")
        }
        Some(ThreadChoice::Reply { .. }) => {
            let by = chosen
                .and_then(|t| t.comments.first())
                .map_or("their", |c| c.author.as_str());
            format!("reply in {by}'s thread")
        }
        None if overlaps => "posts separately".into(),
        None => "accepted".into(),
    }
}

/// The thread `draft` is accepted to post in, if it's still on the PR:
/// none if it was posted as a thread of its own, as one that chose a
/// thread while the review it went inline in was out was.
fn chosen<'a>(draft: &DraftRow, existing: Existing<'a>) -> Option<&'a Thread> {
    let choice = draft.choice.as_ref()?;
    if existing.posted.thread_of(draft.id).is_some() {
        return None;
    }
    existing.with_comments().find(|t| t.id == choice.thread())
}

/// A draft's body, which a click or `e` turns into a box that saves as
/// you leave it.
fn draft_body(app: &App, draft: &DraftRow, diff: Option<&DiffIndex>, editable: bool) -> Markup {
    let edit = format!("/drafts/{}/edit", draft.id);
    html! {
        div.body data-edit[editable] title=[editable.then_some("click or e to edit")] {
            (markdown::render(draft.body(), &markdown::Context::draft(diff, draft)))
        }
        @if editable {
            // Behind each other, so an edit saved on blur lands before the
            // Accept click that caused the blur. The script keeps what
            // waits, since htmx drops it as the saved card swaps in.
            form.edit method="post" action=(edit) hx-post=(edit) hx-trigger="change"
                hx-target="closest article" hx-swap="outerHTML"
                hx-sync="closest article:queue all" {
                (csrf_field(app))
                // The text yours replaces: see `edit_draft`.
                input type="hidden" name="was" value=(draft.body());
                // Shown by the script, over text of yours it kept, once the
                // draft isn't what you typed it over.
                div.clashnote role="alert" {
                    p {
                        b { "This draft was changed elsewhere after you started editing it." }
                        " Above is the draft as it is now; below is your text, which isn't saved."
                    }
                    button.btn type="button" data-clash="mine" { "Replace it with my text" }
                    button.btn type="button" data-clash="theirs" { "Discard my text" }
                }
                textarea name="body" rows="4" { (draft.body()) }
                p.boxhint { (page::send_key()) " save and accept · " (keycap("Esc")) " save" }
                // Without the script there's no click-to-edit: the box
                // shows, with this.
                button.btn.save type="submit" { "Save" }
            }
        }
    }
}

/// The existing threads under `draft`: those it's `overlapping`, then the
/// one it's accepted to post in, if that overlaps nothing.
fn shown_threads<'a>(
    draft: &DraftRow,
    existing: Existing<'a>,
    overlapping: &[&'a Thread],
) -> Vec<&'a Thread> {
    let mut shown = overlapping.to_vec();
    if let Some(thread) = chosen(draft, existing).filter(|t| !shown.iter().any(|s| s.id == t.id)) {
        shown.push(thread);
    }
    shown
}

/// The existing threads under `draft`: those it's `overlapping`, and the
/// one it's accepted to post in, overlapping or not, marked; `shown` is
/// both. With `reply` (its body and edit box) the draft sits at the end of
/// the thread it posts in, else the first, with the choices of what to
/// post there under it; the others offer to be that one.
fn in_threads(
    app: &App,
    draft: &DraftRow,
    existing: Existing<'_>,
    overlapping: &[&Thread],
    shown: &[&Thread],
    reply: Option<&Markup>,
) -> Markup {
    let chosen = chosen(draft, existing);
    let primary = reply.and_then(|_| {
        chosen
            .and_then(|c| shown.iter().find(|t| t.id == c.id))
            .or(shown.first())
            .copied()
    });
    let ordered = shown
        .iter()
        .filter(|t| primary.is_none_or(|p| p.id != t.id))
        .chain(primary.as_ref());
    html! {
        @if !shown.is_empty() {
            div.overlaps #{ "draft-" (draft.id) "-threads" } {
                div.dim {
                    @if !overlapping.is_empty() {
                        "Already said on these lines:"
                    } @else if draft.status == "posted" {
                        "Posted in this thread:"
                    } @else {
                        "Posts in this thread:"
                    }
                }
                @for thread in ordered {
                    @let is_primary = primary.is_some_and(|p| p.id == thread.id);
                    @let around = match reply {
                        Some(body) if is_primary => threads::Around {
                            draft: draft_reply(app, draft, thread, body),
                            ..threads::Around::default()
                        },
                        Some(_) => threads::Around {
                            actions: choose_here(app, draft, thread),
                            ..threads::Around::default()
                        },
                        None => threads::Around::default(),
                    };
                    (threads::thread_box_with(
                        existing.at(),
                        existing.people(),
                        existing.diff,
                        thread,
                        existing.mine(thread),
                        threads::Marks {
                            chosen: chosen.is_some_and(|c| c.id == thread.id),
                            waiting: existing.waiting(thread),
                        },
                        &around,
                    ))
                }
            }
        }
    }
}

/// `draft`, last in `thread`'s timeline as your reply, with the choices of
/// what to post there under its `body`.
fn draft_reply(app: &App, draft: &DraftRow, thread: &Thread, body: &Markup) -> Markup {
    html! {
        li.cm.draft-reply {
            (threads::avatar(&app.me))
            div.cmb {
                div.cmh {
                    b { "you" }
                    span.stag.t-wait { "Draft reply" }
                }
                (body)
                (choose_form(app, draft, thread))
            }
        }
    }
}

/// What `draft` posts: a reply in `thread`, a comment of its own, or a
/// thumbs-up on one of `thread`'s comments instead, one radio group. A
/// pending draft has none picked; picking one accepts the draft with it.
fn choose_form(app: &App, draft: &DraftRow, thread: &Thread) -> Markup {
    let action = format!("/drafts/{}/thread", draft.id);
    let picked = match (draft.status.as_str(), &draft.choice) {
        ("accepted", Some(ThreadChoice::Reply { thread: t })) if *t == thread.id => "reply",
        ("accepted", Some(ThreadChoice::React { thread: t, .. })) if *t == thread.id => "react",
        ("accepted", None) => "separate",
        _ => "",
    };
    let reacted = match &draft.choice {
        Some(ThreadChoice::React { thread: t, comment }) if *t == thread.id => Some(comment),
        _ => None,
    };
    html! {
        form.choose method="post" action=(action) hx-post=(action) hx-trigger="change"
            hx-target="closest article" hx-swap="outerHTML"
            hx-sync="closest article:queue all" {
            (csrf_field(app))
            input type="hidden" name="thread" value=(thread.id);
            fieldset {
                legend.vh { "How to post it" }
                label.opt {
                    input type="radio" name="choice" value="reply" checked[picked == "reply"];
                    "Reply in this thread"
                }
                label.opt {
                    input type="radio" name="choice" value="separate" checked[picked == "separate"];
                    "Post separately"
                }
                label.opt {
                    input type="radio" name="choice" value="react" checked[picked == "react"];
                    @if let [only] = &thread.comments[..] {
                        input type="hidden" name="comment" value=(only.id);
                        "Thumbs-up " (only.author) " instead"
                    } @else {
                        "Thumbs-up "
                        select name="comment" title="The comment the 👍 goes on" {
                            @for (i, c) in thread.comments.iter().enumerate() {
                                option value=(c.id)
                                    selected[reacted.map_or(i == 0, |p| *p == c.id)] {
                                    (c.author) ": " (threads::comment_excerpt(c, 40))
                                }
                            }
                        }
                        " instead"
                    }
                }
            }
            // Without the script there's nothing to send a pick.
            button.btn.save type="submit" { "Save" }
        }
    }
}

/// A way to make `thread`, not the one the draft is nested in, the one it
/// posts a reply in.
fn choose_here(app: &App, draft: &DraftRow, thread: &Thread) -> Markup {
    let action = format!("/drafts/{}/thread", draft.id);
    html! {
        form.choose-here method="post" action=(action) hx-post=(action)
            hx-target="closest article" hx-swap="outerHTML"
            hx-sync="closest article:queue all" {
            (csrf_field(app))
            input type="hidden" name="thread" value=(thread.id);
            button.btn name="choice" value="reply" title="Post the draft as a reply in this thread" {
                "Reply in this thread instead"
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct ChoiceForm {
    choice: String,
    thread: String,
    #[serde(default)]
    comment: String,
}

/// Accepts a draft to post in an existing thread instead of on its own, or,
/// with `separate`, on its own.
pub async fn choose_thread(
    State(app): State<Shared>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(form): Form<ChoiceForm>,
) -> Result<Response, Error> {
    let ChoiceForm {
        choice,
        thread,
        comment,
    } = form;
    // `None` is the footer's Accept: a comment of its own, in no thread.
    let choice = match choice.as_str() {
        "react" if !comment.is_empty() => Some(ThreadChoice::React { thread, comment }),
        "reply" => Some(ThreadChoice::Reply { thread }),
        "separate" => None,
        other => {
            return Err(Error::Refused(format!(
                "`{other}` isn't a way to post in a thread"
            )));
        }
    };
    let _posting = app.posting.lock().await;
    decided(&app, id, &headers, |store| match &choice {
        Some(choice) => store.choose_thread(id, choice),
        None => store.set_draft_status(id, DraftStatus::Accepted),
    })
}

/// Where `draft`'s lines are on GitHub: see [`links::At::lines`]; for
/// lines the diff doesn't have, in the file at the reviewed head.
pub fn line_link(draft: &DraftRow, at: links::At<'_>) -> Option<String> {
    if draft.unanchored {
        return submit::blob_link(draft, at.reviewed);
    }
    let (path, side, lines) = threads::lines(draft)?;
    at.lines(path, side, lines)
}

/// `path:line`, or `path:start-line`, with the side when it's the old one.
pub fn anchor(draft: &DraftRow) -> String {
    let path = draft.path.as_deref().unwrap_or("?");
    let line = draft.line.map_or_default(|l| l.to_string());
    let lines = match draft.start_line {
        Some(start) if Some(start) != draft.line => format!("{start}-{line}"),
        _ => line,
    };
    let side = if draft.side.as_deref() == Some("LEFT") {
        " (old)"
    } else {
        ""
    };
    format!("{path}:{lines}{side}")
}

#[derive(Debug, Deserialize)]
pub struct EditForm {
    body: String,
    /// The draft's text when the box was opened.
    was: String,
}

/// Saves your edit of draft `id`, unless its text is no longer what you
/// edited: then nothing is saved, and htmx gets the card as it is now with
/// a 412, for the script to put your text beside it.
pub async fn edit_draft(
    State(app): State<Shared>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(form): Form<EditForm>,
) -> Result<Response, Error> {
    // Browsers send line breaks as CRLF, and read a NUL in a page as U+FFFD.
    let lines = |text: &str| {
        text.replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\0', "\u{fffd}")
    };
    let body = form.body.replace("\r\n", "\n");
    let was = lines(&form.was);
    // Not while a review is being posted: its drafts are about to be
    // marked posted, as GitHub has them.
    let _posting = app.posting.lock().await;
    let mut clashed = false;
    let answer = decided(&app, id, &headers, |store| {
        let now = store.draft_row(id)?.map(|draft| lines(draft.body()));
        // The same text sent again, as when you leave the page while it
        // saves, is no clash.
        clashed = now.is_some_and(|now| now != was && now != body);
        if clashed {
            return Ok(true);
        }
        store.edit_draft(id, &body)
    })?;
    if !clashed {
        return Ok(answer);
    }
    if headers.contains_key("hx-request") {
        return Ok((StatusCode::PRECONDITION_FAILED, answer).into_response());
    }
    Err(Error::Refused(format!(
        "draft {id} was changed elsewhere after you started editing it, so your text \
         wasn't saved: go back to copy it, then reload the page"
    )))
}

#[derive(Debug, Deserialize)]
pub struct ReviseForm {
    instruction: String,
    /// What the form warned of; see [`hold::shown_field`].
    #[serde(default)]
    shown: String,
    /// When the page asked for the PR's comments; see [`Views::since`].
    since: Option<i64>,
}

/// Revises draft `id` alone with the agent, from your note: `serve`
/// starts a regeneration of it through
/// [`Control::regenerate`](crate::Control::regenerate). Back on the
/// draft, which says it's being revised; or why it wasn't.
pub async fn revise_draft(
    State(app): State<Shared>,
    Path(id): Path<i64>,
    Form(form): Form<ReviseForm>,
) -> Result<Response, Error> {
    let instruction = form.instruction.replace("\r\n", "\n");
    if instruction.trim().is_empty() {
        return Err(Error::Refused(
            "say what to change: the note is empty".into(),
        ));
    }
    let draft = app
        .store()
        .draft_row(id)?
        .ok_or_else(|| Error::NotFound(format!("there's no draft {id}")))?;
    let key = &draft.key;
    let started = app
        .control
        .regenerate(
            draft.run_id,
            Some(id),
            &instruction,
            &hold::shown(&form.shown),
        )
        .map_err(Error::pr(key))?;
    match started {
        Ok(run) => {
            info!(url = %key.url(), source_run = draft.run_id, draft = id, run, "draft revision requested from the dashboard");
            let since = form.since.map_or_default(|since| format!("&since={since}"));
            let back = format!("{}?run={}{since}#draft-{id}", pr_href(key), draft.run_id);
            Ok(Redirect::to(&back).into_response())
        }
        Err(why) => Err(Error::Refused(format!("Draft {id} wasn't revised: {why}."))),
    }
}

#[derive(Debug, Deserialize)]
pub struct StatusForm {
    status: String,
}

pub async fn set_draft_status(
    State(app): State<Shared>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    Form(form): Form<StatusForm>,
) -> Result<Response, Error> {
    let status = match form.status.as_str() {
        "pending" => DraftStatus::Pending,
        "accepted" => DraftStatus::Accepted,
        "rejected" => DraftStatus::Rejected,
        other => return Err(Error::Refused(format!("`{other}` isn't a draft status"))),
    };
    let _posting = app.posting.lock().await;
    decided(&app, id, &headers, |store| {
        store.set_draft_status(id, status)
    })
}

#[derive(Debug, Deserialize)]
pub struct AcceptAllForm {
    /// The view the page was in; see [`View`].
    view: Option<String>,
    layout: Option<String>,
    /// When the page asked for the PR's comments; see [`Views::since`].
    since: Option<i64>,
}

/// Where Accept all and its Undo go back to: the run's page, as the form
/// was on it, with `result` for the line saying what happened.
fn back_to(key: &PrKey, run: i64, form: &AcceptAllForm, result: &str) -> Response {
    let view = match View::parse(form.view.as_deref()) {
        View::Files => format!(
            "&view=files{}",
            match Layout::parse(form.layout.as_deref()) {
                Layout::Split => "&layout=split",
                Layout::Unified => "",
            }
        ),
        View::Drafts => String::new(),
    };
    let since = form.since.map_or_default(|since| format!("&since={since}"));
    Redirect::to(&format!("{}?run={run}{view}{since}&{result}", pr_href(key))).into_response()
}

/// The PR `path` names, if it has that run.
fn run_of(app: &App, path: &submit::RunPath) -> Result<(PrKey, ReviewRun), Error> {
    let key = path.pr().key()?;
    let run = app
        .store()
        .review_runs(&key)
        .map_err(Error::pr(&key))?
        .into_iter()
        .find(|run| run.id == path.run);
    run.map(|run| (key.clone(), run))
        .ok_or_else(|| Error::NotFound(format!("{} has no run {}", key.url(), path.run)))
}

/// As [`run_of`], for a run whose drafts there are to act on: one that
/// succeeded.
fn drafted_run_of(app: &App, path: &submit::RunPath) -> Result<PrKey, Error> {
    let (key, run) = run_of(app, path)?;
    if run.status == "succeeded" {
        Ok(key)
    } else {
        Err(Error::Refused(format!(
            "run {} is {}, so it has no drafts to accept",
            path.run, run.status
        )))
    }
}

/// Accepts every pending draft of the run that the agent doesn't flag
/// obsolete, returning the PR and their ids. It only writes the store:
/// posting stays Submit's, behind its preview.
pub(crate) async fn accept_pending(
    app: &App,
    path: &submit::RunPath,
) -> Result<(PrKey, Vec<i64>), Error> {
    let key = drafted_run_of(app, path)?;
    // As a status change is: not while a submit is reading the drafts.
    let _posting = app.posting.lock().await;
    let ids = app
        .store()
        .accept_pending(path.run)
        .map_err(Error::pr(&key))?;
    info!(url = %key.url(), run = path.run, accepted = ids.len(), "all pending drafts accepted from the dashboard");
    Ok((key, ids))
}

/// Accept all, then back to the page, which says how many.
pub async fn accept_all(
    State(app): State<Shared>,
    Path(path): Path<submit::RunPath>,
    Form(form): Form<AcceptAllForm>,
) -> Result<Response, Error> {
    let (key, ids) = accept_pending(&app, &path).await?;
    Ok(back_to(
        &key,
        path.run,
        &form,
        &format!("accepted={}", join_ids(&ids)),
    ))
}

#[derive(Debug, Deserialize)]
pub struct UndoAcceptAllForm {
    ids: String,
    #[serde(flatten)]
    back: AcceptAllForm,
}

/// Puts back to pending the named drafts of the run that are still
/// accepted as they were: not posted, and with no thread chosen since.
pub async fn undo_accept_all(
    State(app): State<Shared>,
    Path(path): Path<submit::RunPath>,
    Form(form): Form<UndoAcceptAllForm>,
) -> Result<Response, Error> {
    let key = drafted_run_of(&app, &path)?;
    let ids = parse_ids(&form.ids)?;
    let _posting = app.posting.lock().await;
    let undone = app
        .store()
        .unaccept(path.run, &ids)
        .map_err(Error::pr(&key))?;
    info!(url = %key.url(), run = path.run, undone = undone.len(), "accept all undone from the dashboard");
    Ok(back_to(
        &key,
        path.run,
        &form.back,
        &format!("unaccepted={}", undone.len()),
    ))
}

/// Clears the agent's flag that draft `id` is probably obsolete.
pub async fn clear_obsolete(
    State(app): State<Shared>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    let _posting = app.posting.lock().await;
    decided(&app, id, &headers, |store| store.clear_obsolete(id))
}

/// Applies `change` to draft `id`, then answers htmx with the redrawn card
/// and a plain form post with a redirect back to the PR page.
fn decided(
    app: &App,
    id: i64,
    headers: &HeaderMap,
    change: impl FnOnce(&sanic_store::Store) -> color_eyre::Result<bool>,
) -> Result<Response, Error> {
    let (draft, polled, head, pr_head, pr_author, revise) = {
        let store = app.store();
        let Some(draft) = store.draft_row(id)? else {
            return Err(Error::NotFound(format!("there's no draft {id}")));
        };
        let key = draft.key.clone();
        if !change(&store).map_err(Error::pr(&key))? {
            return Err(Error::Refused(format!(
                "draft {id} is {} and can't be changed",
                draft.status
            )));
        }
        let load = || -> color_eyre::Result<_> {
            let draft = store.draft_row(id)?.unwrap_or(draft);
            let runs = store.review_runs(&key)?;
            let run = runs.iter().find(|run| run.id == draft.run_id).cloned();
            let revise = match &run {
                Some(run) => Revise::new(run, &runs, store.session_run(run.id)?.is_some(), None)
                    .warned(&store, run.id)?,
                None => Revise::default(),
            };
            let head = run.map_or_default(|run| run.head_sha);
            let page = store.pr_page(&key)?;
            let pr_author = page.as_ref().map_or_default(|pr| pr.author.clone());
            let pr_head = page.map_or_default(|pr| pr.head_sha);
            let polled = threads::load(&store, &key, &app.me)?;
            Ok((draft, polled, head, pr_head, pr_author, revise))
        };
        load().map_err(Error::pr(&key))?
    };
    if headers.contains_key("hx-request") {
        let diff = read_diff(app, draft.run_id);
        let existing = Existing {
            key: &draft.key,
            threads: &polled.threads,
            head: &head,
            run: Some(draft.run_id),
            pr_head: &pr_head,
            diff: diff.as_ref(),
            me: &app.me,
            own_pr: !pr_author.is_empty() && is_login(&pr_author, &app.me),
            approved_at: polled.approved_at.as_deref(),
            posted: &polled.posted,
            pr_author: &pr_author,
            now: app.clock.now(),
        };
        // The header's chip counts the drafts, so it goes with the card.
        let standing = standing(app, &draft.key)?;
        return Ok(html! {
            (draft_card(app, &draft, diff.as_ref(), existing, &revise))
            (status_tags(&standing, true))
        }
        .into_response());
    }
    let back = format!("{}?run={}#draft-{id}", pr_href(&draft.key), draft.run_id);
    Ok(Redirect::to(&back).into_response())
}

#[derive(Debug, Deserialize)]
pub struct ArchiveForm {
    archived: bool,
    /// Where to go afterwards: `index`, `label`, or else the PR's page.
    next: String,
    /// The index's URL, to go back to as it was.
    back: Option<String>,
    /// The group page to go back to, with `next` `label`.
    label: Option<i64>,
}

/// Archives or unarchives the PR straight in the store, as
/// `sanic-review archive` does, so the page you land on already agrees.
pub async fn archive(
    State(app): State<Shared>,
    Path(path): Path<PrPath>,
    Form(form): Form<ArchiveForm>,
) -> Result<Redirect, Error> {
    let key = path.key()?;
    let url = key.url();
    let changed = app
        .store()
        .set_archived(&key, form.archived, &app.me)
        .map_err(Error::pr(&key))?;
    if !changed {
        return Err(Error::Untracked(key));
    }
    if form.archived {
        if let Err(err) = crate::prune_pr(&app.data_dir, &key) {
            warn!(url = %url, "pruning what the dashboard kept for the PR failed: {err:?}");
        }
        info!(url = %url, "archived from the dashboard");
    } else {
        info!(url = %url, "unarchived from the dashboard");
    }
    Ok(match (form.next.as_str(), form.label) {
        ("index", _) => Redirect::to(&IndexQuery::from_href(form.back.as_deref()).href()),
        ("label", Some(label)) => Redirect::to(&crate::labels::href(label)),
        _ => Redirect::to(&pr_href(&key)),
    })
}

#[derive(Debug, Deserialize)]
pub struct EffortForm {
    /// A level, or empty for the profile's.
    effort: String,
}

/// Sets the effort the PR's reviews run at, its queued one included,
/// straight in the store. htmx gets nothing back: the select already
/// shows the choice.
pub async fn set_effort(
    State(app): State<Shared>,
    Path(path): Path<PrPath>,
    headers: HeaderMap,
    Form(form): Form<EffortForm>,
) -> Result<Response, Error> {
    let key = path.key()?;
    let effort = match form.effort.as_str() {
        "" => None,
        name => Some(
            name.parse::<Effort>()
                .map_err(|err| Error::BadRequest(err.to_string()))?,
        ),
    };
    let changed = app
        .store()
        .set_pr_effort(&key, effort)
        .map_err(Error::pr(&key))?;
    if !changed {
        return Err(Error::Untracked(key.clone()));
    }
    info!(
        url = %key.url(),
        effort = effort.map_or("the profile's", Effort::name),
        "effort set from the dashboard"
    );
    if headers.contains_key("hx-request") {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    Ok(Redirect::to(&pr_href(&key)).into_response())
}

/// The PR's effort, as a select that saves when it changes; the first
/// option names the profile's.
fn effort_form(app: &App, pr: &PrPage) -> Markup {
    let profile = app
        .control
        .run_settings(&pr.profile)
        .ok()
        .map(|settings| settings.profile.effort);
    let action = format!("{}/effort", pr_href(&pr.key));
    html! {
        form.effort method="post" action=(action) hx-post=(action) hx-trigger="change"
            hx-swap="none" title="How hard the agent thinks on this PR's reviews" {
            (csrf_field(app))
            select name="effort" aria-label="Review effort" {
                option value="" selected[pr.effort.is_none()] {
                    "Effort: profile's"
                    @if let Some(effort) = profile { " (" (effort.name()) ")" }
                }
                @for effort in Effort::ALL {
                    option value=(effort.name()) selected[pr.effort == Some(effort)] {
                        "Effort: " (effort.name())
                    }
                }
            }
            noscript { button.btn type="submit" { "Save" } }
        }
    }
}
