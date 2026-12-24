//! Settings kept in the config file. Saving one edits the file in place,
//! as the TUI does, and `serve` applies it through the same reload as a
//! hand edit.

use std::sync::Arc;

use axum::{Form, extract::State};
use color_eyre::eyre::WrapErr;
use maud::{Markup, html};
use sanic_core::authors::{AuthorList, TeamMembers};
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, Shared,
    cells::plural,
    context,
    page::{self, Card, Kind, Tone, csrf_field, keycap},
};

/// How many reviews are queued of the profiles that follow
/// `runner.manual_reviews`: those it holds while it's on, and turning it
/// off starts. A profile's own holds its reviews, or doesn't, either way.
fn held(app: &App) -> Result<u32, Error> {
    let manual = app.manual_reviews();
    Ok(app.store().queued_review_count(|profile, author| {
        manual.follows_runner(profile) && !manual.auto_reviews(profile, author)
    })?)
}

/// `n` held reviews, in words.
fn held_reviews(n: u32) -> String {
    plural(n, "held review", "held reviews")
}

/// A form that switches manual reviews `on` or off, after you've been told
/// how many reviews that starts.
fn switch(app: &App, on: bool, held: u32, id: Option<&str>, label: &Markup) -> Markup {
    html! {
        form id=[id] method="post" action="/settings/manual-reviews" data-in-place[id.is_some()] {
            (csrf_field(app))
            input type="hidden" name="on" value=(on);
            input type="hidden" name="held" value=(held);
            button.btn.go[id.is_some()] type="submit" { (label) }
        }
    }
}

fn crumbs() -> [Markup; 1] {
    [html! { a href="/settings" { "settings" } }]
}

/// The entries of `list`, each team with how many `members` it has.
fn author_list(list: &AuthorList, members: &TeamMembers) -> Markup {
    html! {
        @for (i, login) in list.logins.iter().enumerate() {
            @if i > 0 { ", " }
            (login)
        }
        @for (i, team) in list.teams.iter().enumerate() {
            @if i > 0 || !list.logins.is_empty() { ", " }
            (team) " "
            span.dim {
                @match members.get(team) {
                    Some(members) => { "(" (members.len()) " members)" }
                    None => { "(members unknown)" }
                }
            }
        }
    }
}

/// `preferred_authors`, read-only; nothing while it's empty.
fn preferred_authors(app: &App) -> Markup {
    let preferred = app.preferred_authors();
    let list = &preferred.list;
    html! {
        @if !list.logins.is_empty() || !list.teams.is_empty() {
            h2 #preferred-authors { "Preferred authors" }
            p {
                code { "review_requests.preferred_authors" } ": these people, and the members of "
                "these teams, are in gold beside their PRs' titles and first in the Author "
                "filter. It changes nothing about what is listed or reviewed. A team counts its "
                "child teams' members too."
            }
            p { (author_list(list, &preferred.members)) }
        }
    }
}

/// `auto_review_authors`, read-only: the runner's and each profile's own.
fn auto_review_authors(manual: &sanic_core::manual::ManualReviews) -> Markup {
    html! {
        @let lists = std::iter::once(("runner", &manual.auto))
            .chain(manual.profile_auto.iter().map(|(name, auto)| (name.as_str(), auto)))
            .filter(|(_, auto)| !auto.logins.is_empty() || !auto.teams.is_empty())
            .collect::<Vec<_>>();
        @if !lists.is_empty() {
            h3 #auto-review-authors { "Reviewed without waiting" }
            p {
                code { "auto_review_authors" } ": PRs by these people, or by members of these "
                "teams, are reviewed without waiting for you, requested or not, and are never "
                "held. A team counts its child teams' members too."
            }
            ul {
                @for (table, auto) in &lists {
                    li {
                        @if *table == "runner" {
                            code { "runner" }
                        } @else {
                            code { "profile." (table) }
                        }
                        ": "
                        (author_list(auto, &manual.members))
                    }
                }
            }
        }
    }
}

/// `other_authors`, read-only: the runner's and each profile's own.
fn other_authors(manual: &sanic_core::manual::ManualReviews) -> Markup {
    html! {
        h3 #other-authors { "Other authors' review requests" }
        p {
            code { "other_authors" } ": what manual reviews do with a review request from an "
            "author " code { "auto_review_authors" } " doesn't let through. " code { "hold" }
            " queues it and holds it; " code { "list" } " only lists the PR, as not queued, "
            "until you start a review of it. It applies only to profiles manual reviews "
            "hold, and a PR you've started a review of is held, not listed, from then on. "
            "Change it in the config editor: " kbd { "e" } " in the TUI, or "
            code { "sanic-review setup" } "."
        }
        ul {
            li { code { "runner" } ": " (manual.other_authors.name()) }
            @for (name, other) in &manual.other_overrides {
                li { code { "profile." (name) } ": " (other.name()) }
            }
        }
    }
}

/// What turns manual reviews off, given `held` reviews that starts: a link
/// to the card that says so, or, with `dashboard.confirm_local_actions`
/// off, a button saying so that posts the count.
fn turn_off(app: &App, held: u32) -> Markup {
    if held == 0 {
        return switch(app, false, 0, None, &html! { "Turn off" });
    }
    if app.confirm_local_actions() {
        return html! { a.btn href="/settings/manual-reviews" { "Turn off…" } };
    }
    let label = html! { "Turn off and start " (held_reviews(held)) };
    switch(app, false, held, None, &label)
}

/// The setting for skipping the confirm cards of local actions, and a
/// post to switch it.
fn confirmations(app: &App) -> Markup {
    let confirm = app.confirm_local_actions();
    html! {
        h2 #confirmations {
            "Confirmations: "
            @if confirm { "on" } @else { "off" }
        }
        p {
            code { "dashboard.confirm_local_actions" } ". While it's on, the dashboard asks "
            "before an action that changes only sanic-review's own state: Review now, "
            "cancelling a run, clearing stale reviews, and turning manual reviews off. "
            "Off, those act on the click or key, and say afterwards what the card would "
            "have said."
        }
        p {
            "Always asked, whatever this says: anything that posts to GitHub, the approval "
            "pick, and a review of a PR with " code { ".claude" } " changes."
        }
        form method="post" action="/settings/confirm-local-actions" {
            (csrf_field(app))
            input type="hidden" name="on" value=(!confirm);
            button.btn type="submit" {
                @if confirm { "Stop asking" } @else { "Ask first again" }
            }
        }
    }
}

/// The browser's own setting, kept in `localStorage` and not the config:
/// the script fills in the state and the choice, and asks for permission
/// only when you pick a kind of notification.
fn notifications() -> Markup {
    html! {
        h2 #notifications { "Notifications (this browser)" }
        p {
            "A desktop notification, from this browser, when a review or a revision "
            "finishes: its PR's title, and whether it's ready or failed. It needs a "
            "dashboard tab open, and runs that finish while none is open don't notify "
            "later. Nothing leaves this machine. It's kept in this browser, not the "
            "config file, and each browser has its own."
        }
        p {
            "An ephemeral one goes away by itself. A persistent one asks to stay until you "
            "click or dismiss it, but whether it does depends on your browser and OS. Going to "
            "any dashboard tab closes both kinds, and one that comes while you're on the "
            "dashboard closes after a few seconds."
        }
        p #notify-nojs.dim { "This needs the page's script, which isn't running." }
        p #notify-line hidden {
            "Notifications are " strong #notify-state {} ". "
            span.seg #notify-modes role="radiogroup" aria-label="Notifications" hidden {
                @for (value, label) in
                    [("off", "Off"), ("ephemeral", "Ephemeral"), ("persistent", "Persistent")]
                {
                    // The script says which is picked, not what the browser
                    // restores on a reload.
                    label {
                        input type="radio" name="notify-mode" value=(value) autocomplete="off";
                        (label)
                    }
                }
            }
        }
    }
}

/// Says where the settings kept in the config file go.
/// The repositories profiles name for their agents to read, as last fetched.
/// The config is where they're changed.
fn references(app: &App) -> Result<Markup, Error> {
    let repos = app.store().reference_repos().map_err(Error::internal)?;
    Ok(html! {
        h2 #references { "Reference repositories" }
        p {
            "Reviews' agents get snapshots of the default branches of the repositories that their "
            "profile's " code { "repos" } " names. Each is fetched "
            "as " code { "serve" } " starts, and before a review that gets it. The config file is "
            "where they're set."
        }
        @if repos.is_empty() {
            p.dim { "None yet." }
        } @else {
            ul.runctx { @for repo in &repos { li { (context::snapshot(repo, true)) } } }
        }
    })
}

fn config_note(app: &App) -> Markup {
    html! {
        p.dim {
            "Config file settings are saved to " code { (app.config_path.display()) }
            " in place, keeping its comments and layout; serve applies a change as it "
            "reloads the config, as it does a hand edit."
        }
    }
}

pub async fn page(State(app): State<Shared>) -> Result<Markup, Error> {
    let manual = app.manual_reviews();
    let on = manual.runner;
    let held = if on { held(&app)? } else { 0 };
    let content = html! {
        h1 { "Settings" }
        (config_note(&app))
        h2 #manual-reviews {
            "Manual reviews: "
            @if on { "on" } @else { "off" }
        }
        p {
            code { "runner.manual_reviews" } ". While it's on, reviews are queued but held "
            "until you start one: Review now on its PR, " kbd { "r" } " in the TUI, or "
            code { "sanic-review review <PR url>" } ". It's on unless the config turns it "
            "off, so starting serve doesn't review everything waiting on you at once."
        }
        @if on {
            p {
                (held_reviews(held)) " now. Turning it off starts them, "
                code { "runner.max_concurrent" } " at a time."
            }
            (turn_off(&app, held))
        } @else {
            p {
                "Queued reviews run by themselves, " code { "runner.max_concurrent" }
                " at a time. Turning it on holds what's queued from then on; reviews "
                "already running carry on."
            }
            (switch(&app, true, 0, None, &html! { "Turn on" }))
        }
        @if !manual.overrides.is_empty() {
            p {
                "These profiles set their own " code { "manual_reviews" } ", which holds "
                "their reviews, or doesn't, whatever this says. Change them in the config "
                "editor: " kbd { "e" } " in the TUI, or " code { "sanic-review setup" } "."
            }
            ul {
                @for (name, own) in &manual.overrides {
                    li {
                        code { "profile." (name) } ": "
                        @if *own { "on" } @else { "off" }
                    }
                }
            }
        }
        (auto_review_authors(&manual))
        (other_authors(&manual))
        (preferred_authors(&app))
        (confirmations(&app))
        (references(&app)?)
        (notifications())
    };
    Ok(page::layout_in(
        &app,
        Kind::Other,
        "Settings",
        &crumbs(),
        &content,
    ))
}

/// Asks before turning manual reviews off, saying how many held reviews
/// that starts.
fn confirm(app: &App, held: u32) -> Markup {
    let heading = if held == 0 {
        html! { "Turn manual reviews off?" }
    } else {
        html! { (held_reviews(held)) " will start. Continue?" }
    };
    let config = app.config_path.display().to_string();
    let content = page::card(&Card {
        kind: "Settings",
        heading,
        title: "Turn manual reviews off",
        meta: html! { code { "runner.manual_reviews = false" } " in " code { (config) } },
        extra: html! {
            p.note {
                "Queued reviews then run by themselves, at most "
                code { "runner.max_concurrent" } " at a time. Turning it back on holds what's "
                "queued from then on."
            }
        },
        cost: (held > 0).then(|| html! { "Spends tokens: each held review runs." }),
        go: switch(
            app,
            false,
            held,
            Some("confirm"),
            &html! { @if held == 0 { "Turn off" } @else { "Start them" } (keycap("y")) },
        ),
        back: ("/settings", "Cancel"),
        back_to_list: false,
        tone: Tone::Ask,
    });
    let [settings] = crumbs();
    page::layout_in(
        app,
        Kind::Confirm,
        "Manual reviews",
        &[settings, html! { "manual reviews" }],
        &content,
    )
}

/// Asked for by the page's Turn off, which may have been drawn before a
/// switch elsewhere; turning them off again is harmless, so it asks
/// whether or not the last reload had them on.
pub async fn confirm_manual_reviews(State(app): State<Shared>) -> Result<Markup, Error> {
    let held = held(&app)?;
    Ok(confirm(&app, held))
}

#[derive(Debug, Deserialize)]
pub struct SwitchForm {
    on: bool,
    /// How many held reviews you were told turning them off starts.
    #[serde(default)]
    held: u32,
}

pub async fn set_manual_reviews(
    State(app): State<Shared>,
    Form(form): Form<SwitchForm>,
) -> Result<Markup, Error> {
    // Whatever the reload last said: the TUI may have just turned them on,
    // so reviews queued now may be held. More than you were told, say
    // after a reconcile, and it asks again with the count as it is.
    let mut starts = 0;
    if !form.on {
        starts = held(&app)?;
        if starts > form.held {
            return Ok(confirm(&app, starts));
        }
    }
    // The control edits the config file.
    let changed = {
        let control = Arc::clone(&app.control);
        tokio::task::spawn_blocking(move || control.set_manual_reviews(form.on))
            .await
            .wrap_err("switching manual reviews")??
            .map_err(|why| {
                Error::Refused(format!(
                    "Manual reviews weren't switched: the config doesn't load, so it's left as \
                     it is. {why}"
                ))
            })?
    };
    if changed {
        info!(on = form.on, "manual reviews switched from the dashboard");
    }
    let content = page::card(&Card {
        kind: "Settings",
        heading: html! { "Manual reviews " @if form.on { "on" } @else { "off" } },
        title: "runner.manual_reviews",
        meta: html! { code { (app.config_path.display()) } },
        extra: html! {
            p {
                @if !changed {
                    "The config already said so."
                } @else if form.on {
                    "serve holds what's queued from the moment it reloads the config; "
                    "reviews already running carry on."
                } @else if starts == 0 {
                    "No reviews were held. Reviews queued from now on run by themselves."
                } @else {
                    "serve starts the " (held_reviews(starts)) " as it reloads the config, "
                    code { "runner.max_concurrent" } " at a time."
                }
            }
        },
        cost: None,
        go: html! { a.btn.go href="/" { "The index" } },
        back: ("/settings", "Back to settings"),
        back_to_list: false,
        tone: Tone::Done,
    });
    Ok(page::layout_in(
        &app,
        Kind::Other,
        "Manual reviews",
        &crumbs(),
        &content,
    ))
}

#[derive(Debug, Deserialize)]
pub struct ConfirmForm {
    on: bool,
}

/// Switches `dashboard.confirm_local_actions`. Only a post, as every
/// change is: no link turns it on or off.
pub async fn set_confirm_local_actions(
    State(app): State<Shared>,
    Form(form): Form<ConfirmForm>,
) -> Result<Markup, Error> {
    // The control edits the config file.
    let changed = {
        let control = Arc::clone(&app.control);
        tokio::task::spawn_blocking(move || control.set_confirm_local_actions(form.on))
            .await
            .wrap_err("switching the confirmation setting")??
            .map_err(|why| {
                Error::Refused(format!(
                    "Confirmations weren't switched: the config doesn't load, so it's left as \
                     it is. {why}"
                ))
            })?
    };
    if changed {
        info!(
            on = form.on,
            "confirming local actions switched from the dashboard"
        );
    }
    let content = page::card(&Card {
        kind: "Settings",
        heading: html! { "Confirmations " @if form.on { "on" } @else { "off" } },
        title: "dashboard.confirm_local_actions",
        meta: html! { code { (app.config_path.display()) } },
        extra: html! {
            p {
                @if !changed {
                    "The config already said so. "
                }
                "It applies once serve reloads the config. "
                @if form.on {
                    "Review now, cancelling a run, clearing stale reviews and turning "
                    "manual reviews off ask first."
                } @else {
                    "Review now, cancelling a run, clearing stale reviews and turning "
                    "manual reviews off act on the click or key. Anything that posts to "
                    "GitHub still asks."
                }
            }
        },
        cost: None,
        go: html! { a.btn.go href="/settings" { "Back to settings" } },
        back: ("/", "The index"),
        back_to_list: false,
        tone: Tone::Done,
    });
    Ok(page::layout_in(
        &app,
        Kind::Other,
        "Confirmations",
        &crumbs(),
        &content,
    ))
}
