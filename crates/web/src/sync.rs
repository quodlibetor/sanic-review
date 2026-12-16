//! Syncing with GitHub on the dashboard's behalf: Refresh now (`F`), and
//! each tab reporting whether it's in view, which sets how often `serve`
//! syncs and is answered with the live refresh's change token (see
//! [`crate::live`]). Both go through [`crate::guard`], as every post does.
//! So does `GET /csrf`, which a page `serve` restarted under reads its new
//! token from ([`crate::guard::token`]).

use axum::{
    Form, Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use maud::{Markup, html};
use serde::Deserialize;
use serde_json::json;
use tracing::info;

use std::time::Duration;

use sanic_core::clock::rfc3339;

use crate::{
    App, Shared, SyncStatus,
    page::{csrf_field, keycap},
    pr::when,
    span,
};

/// The longest tab id a page may pick; its script picks a UUID.
const MAX_TAB_ID: usize = 64;

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/sync", post(sync))
        .route("/presence", post(presence))
        .route("/csrf", get(crate::guard::token))
}

#[derive(Deserialize)]
pub struct SyncQuery {
    /// `1` for Refresh now, which skips the limits a focus sync keeps.
    #[serde(default)]
    force: Option<String>,
}

#[derive(Deserialize)]
pub struct SyncForm {
    /// Where a plain form goes back to; the page's script sends none and
    /// takes the answer as text.
    #[serde(default)]
    back: Option<String>,
}

/// Asks `serve` for a sync, answering what came of it as text, or for a
/// plain form, going back to the index.
pub async fn sync(
    State(app): State<Shared>,
    Query(query): Query<SyncQuery>,
    Form(form): Form<SyncForm>,
) -> Response {
    let force = query.force.as_deref() == Some("1");
    let asked = app.control.sync(force);
    if force {
        info!(answer = ?asked, "refresh now asked from the dashboard");
    }
    if form.back.is_some() {
        return Redirect::to("/").into_response();
    }
    asked.words().into_response()
}

#[derive(Deserialize)]
pub struct PresenceForm {
    tab: String,
    visible: String,
    /// How long ago the tab's last input was, in milliseconds. A page
    /// that doesn't say (one loaded before `serve` asked) counts as idle,
    /// since nothing says it's used.
    #[serde(default)]
    idle_ms: Option<u64>,
    /// The report's place among the tab's, counting up; see
    /// [`crate::Control::presence`].
    #[serde(default)]
    seq: Option<u64>,
}

/// A tab says whether it's in view, and hears the change token and where
/// syncing stands: the top bar's words, and how long ago the last sync
/// finished, in seconds, for the page to count on from while `serve`
/// doesn't answer.
pub async fn presence(State(app): State<Shared>, Form(form): Form<PresenceForm>) -> Response {
    let fits = !form.tab.is_empty()
        && form.tab.len() <= MAX_TAB_ID
        && form
            .tab
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !fits {
        return (
            StatusCode::BAD_REQUEST,
            "a tab id is letters, digits and dashes",
        )
            .into_response();
    }
    let idle = form.idle_ms.map_or(Duration::MAX, Duration::from_millis);
    app.control
        .presence(&form.tab, form.seq, form.visible == "1", idle);
    let synced = match app.control.sync_status() {
        SyncStatus::Synced(ago) => Some(ago.as_secs()),
        _ => None,
    };
    Json(json!({
        "token": crate::live::token(&app),
        "status": status(&app).into_string(),
        "synced_secs": synced,
    }))
    .into_response()
}

/// The top bar's Refresh now: a post to `/sync?force=1`, which the page's
/// script sends in place and says the answer of.
pub fn refresh_now(app: &App) -> Markup {
    html! {
        form #refresh-now method="post" action="/sync?force=1" {
            (csrf_field(app))
            input type="hidden" name="back" value="/";
            button.btn type="submit" title="sync with GitHub now" {
                "Refresh now" (keycap("F"))
            }
        }
    }
}

/// Where syncing stands, for the top bar's `ai` popover, which the index
/// rereads; marked `trouble` while syncing is held back, which the top bar
/// also shows outside the popover ([`trouble`]). When the budget recovers
/// is a time of day, which the page's script shows in your own zone, so it
/// stays true on a page that isn't reread.
pub fn status(app: &App) -> Markup {
    let status = app.control.sync_status();
    html! {
        span.sync.trouble[status.is_trouble()] #sync-status { (words(status)) }
    }
}

/// The top bar's own copy of a sync status that's trouble, beside its
/// counts; empty otherwise. The page's script keeps it in step with
/// [`status`] between rereads.
pub fn trouble(app: &App) -> Markup {
    let status = app.control.sync_status();
    html! {
        span.sync-trouble #sync-trouble {
            @if status.is_trouble() { (words(status)) }
        }
    }
}

fn words(status: SyncStatus) -> Markup {
    html! {
        @match status {
            SyncStatus::Never => "not synced yet",
            SyncStatus::Syncing => "syncing…",
            SyncStatus::Paused(left) => { "paused for " (span(left)) }
            SyncStatus::BudgetLow(until) => {
                "budget low until " (when(&rfc3339(until)))
            }
            SyncStatus::Synced(ago) if ago < Duration::from_mins(1) => "synced just now",
            SyncStatus::Synced(ago) => { "synced " (span(ago)) " ago" }
        }
    }
}
