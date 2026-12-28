//! "Agent…": revise a finished review with your instruction. It's asked
//! for on a confirm card, like Review now, since it spends tokens; `serve`
//! starts it through [`Control::regenerate`](crate::Control::regenerate).

use axum::{
    Form,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use maud::{Markup, html};
use sanic_core::{hold::ClaudeHold, pr::PrKey};
use sanic_store::{BodyWait, PrPage, ReviewRun, Store};
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, Shared, hold,
    page::{self, Card, Kind, Tone, csrf_field, keycap, pr_ref},
    pr::{crumb, short},
    pr_href,
    submit::RunPath,
    threads,
};

/// What revising a review costs.
pub const COST: &str = "Spends tokens: the agent works again, with your instruction.";

/// A card's go that revises `run`, a review of `pr`, with the card's
/// instruction box, past `hold`, what the card warns of.
pub fn go(app: &App, pr: &PrKey, run: i64, hold: Option<&ClaudeHold>) -> Markup {
    go_unless(app, (pr, run), hold, false)
}

/// [`go`], its button disabled while `waiting`.
fn go_unless(
    app: &App,
    (pr, run): (&PrKey, i64),
    hold: Option<&ClaudeHold>,
    waiting: bool,
) -> Markup {
    let action = format!("{}/runs/{run}/regenerate", pr_href(pr));
    html! {
        form #confirm method="post" action=(action) data-in-place {
            (csrf_field(app))
            (hold::shown_field(hold))
            button.btn.go type="submit" disabled[waiting] { "Revise the review" (keycap("y")) }
        }
    }
}

/// What there is to warn of before `run`'s agent starts again on the commit it
/// reviewed.
pub fn run_hold(store: &Store, run: i64) -> color_eyre::Result<Option<ClaudeHold>> {
    match store.session_run(run)? {
        Some(session) => store.run_claude_hold(&session.run),
        None => Ok(None),
    }
}

/// The PR and its run at `path`, which must be one of its review runs,
/// numbered as the PR page's run list numbers it.
fn load(app: &App, path: &RunPath) -> Result<(PrPage, ReviewRun, usize), Error> {
    let key = path.pr().key()?;
    let store = app.store();
    let pr = store
        .pr_page(&key)
        .map_err(Error::pr(&key))?
        .ok_or_else(|| Error::Untracked(key.clone()))?;
    let mut runs = store.review_runs(&key).map_err(Error::pr(&key))?;
    let i = runs
        .iter()
        .position(|run| run.id == path.run)
        .ok_or_else(|| Error::NotFound(format!("{} has no run {}", key.url(), path.run)))?;
    let number = runs.len() - i;
    Ok((pr, runs.swap_remove(i), number))
}

fn card(pr: &PrPage, (run, number): (&ReviewRun, usize), extra: Markup, go: Markup) -> Markup {
    let back = format!("{}?run={}", pr_href(&pr.key), run.id);
    page::card(&Card {
        kind: "Agent",
        heading: html! { "Revise this review?" },
        title: &pr.title,
        meta: html! {
            (pr_ref(&pr.key)) " · " (pr.author) " · run " (number) ", reviewed "
            code { (short(&run.head_sha)) }
        },
        extra,
        cost: Some(html! { (COST) }),
        go,
        back: (&back, "Cancel"),
        back_to_list: false,
        tone: Tone::Ask,
    })
}

/// Which thread the card is asked about, so its box starts with it
/// quoted.
#[derive(Debug, Deserialize)]
pub struct ConfirmQuery {
    about: Option<String>,
    /// The attempt cursor when the card first asked for the thread's
    /// comments, which its rereads carry.
    since: Option<i64>,
}

pub async fn confirm(
    State(app): State<Shared>,
    Path(path): Path<RunPath>,
    Query(query): Query<ConfirmQuery>,
) -> Result<Markup, Error> {
    let (pr, run, number) = load(&app, &path)?;
    // The thread's comments first, to quote them whole: until each is in,
    // or its fetches have given up, the box waits and the card rereads.
    let mut reread = None;
    let about = match &query.about {
        Some(id) => {
            let since = threads::asked_since(&app, &pr.key, query.since)?;
            let threads = app.store().threads(&pr.key).map_err(Error::pr(&pr.key))?;
            let thread = threads
                .iter()
                .find(|t| &t.id == id)
                .ok_or_else(|| Error::NotFound(format!("{} has no thread {id}", pr.key.url())))?;
            let ids: Vec<String> = thread.comments.iter().map(|c| c.id.clone()).collect();
            let waits = app
                .store()
                .body_waits(&ids, since)
                .map_err(Error::pr(&pr.key))?;
            if waits.values().any(|wait| *wait == BodyWait::Loading) {
                let query = serde_urlencoded::to_string([
                    ("about", id.as_str()),
                    ("since", since.to_string().as_str()),
                ])
                .unwrap_or_default();
                reread = Some(format!(
                    "{}/runs/{}/regenerate?{query}",
                    pr_href(&pr.key),
                    run.id
                ));
                String::new()
            } else {
                threads::answer_prompt(thread)
            }
        }
        None => String::new(),
    };
    let waiting = reread.is_some();
    let hold = run_hold(&app.store(), run.id).map_err(Error::pr(&pr.key))?;
    let explain = html! {
        @if let Some(hold) = &hold { (hold::run_warning(&pr.key, hold)) }
        ul.explain {
            li {
                "It resumes run " (number) "'s agent session, not interactively, with your "
                "instruction."
            }
            li {
                "The result is a new run with a fresh set of drafts for the same reviewed "
                "commit, " code { (short(&run.head_sha)) } "."
            }
            li {
                "This run and its drafts, your edits included, stay as they are. The agent "
                "sees them, and keeps your accepted and edited drafts unless you ask "
                "otherwise; ones it keeps word for word stay accepted."
            }
            li {
                "It's refused if the PR has moved on since this review: start a fresh "
                "review instead."
            }
        }
        label.instruction for="instruction" { "Your instruction" }
        @if waiting {
            textarea #instruction form="confirm" name="instruction" rows="4" required disabled
                placeholder="loading the thread…" {}
        } @else {
            textarea #instruction form="confirm" name="instruction" rows="4" required autofocus
                placeholder="e.g. Drop the nits, and say more about the error handling." { (about) }
        }
    };
    let card = card(
        &pr,
        (&run, number),
        explain,
        go_unless(&app, (&pr.key, run.id), hold.as_ref(), waiting),
    );
    let content = page::rereading("revisecard", reread.as_deref(), None, &card);
    Ok(page::layout_in(
        &app,
        Kind::Confirm,
        "Revise the review",
        &[crumb(&pr.key), html! { "agent" }],
        &content,
    ))
}

#[derive(Debug, Deserialize)]
pub struct RegenerateForm {
    instruction: String,
    /// What the card warned of; see [`hold::shown_field`].
    #[serde(default)]
    shown: String,
}

pub async fn regenerate(
    State(app): State<Shared>,
    Path(path): Path<RunPath>,
    Form(form): Form<RegenerateForm>,
) -> Result<Response, Error> {
    let (pr, run, number) = load(&app, &path)?;
    let instruction = form.instruction.replace("\r\n", "\n");
    if instruction.trim().is_empty() {
        return Err(Error::Refused(
            "say what to change: the instruction is empty".into(),
        ));
    }
    let started = app
        .control
        .regenerate(run.id, None, &instruction, &hold::shown(&form.shown))
        .map_err(Error::pr(&pr.key))?;
    match started {
        Ok(new) => {
            info!(url = %pr.key.url(), source_run = run.id, run = new, "regenerate requested from the dashboard");
            Ok(Redirect::to(&format!("{}?run={new}", pr_href(&pr.key))).into_response())
        }
        Err(why) => {
            let content = card(
                &pr,
                (&run, number),
                html! { p.note.error { "Not started: " (why) "." } },
                html! {},
            );
            let page = page::layout_in(
                &app,
                Kind::Other,
                "Not revised",
                &[crumb(&pr.key), html! { "agent" }],
                &content,
            );
            Ok((StatusCode::CONFLICT, page).into_response())
        }
    }
}
