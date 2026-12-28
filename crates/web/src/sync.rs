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
use tracing::{debug, info, trace};

use std::time::Duration;

use sanic_core::clock::rfc3339;

use crate::{
    App, Shared, SyncStatus,
    page::{csrf_field, keycap},
    pr::when,
    span, synced_words,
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

/// Says beside [`sync`]'s answer whether a Refresh now is under way, `1` or
/// `0`, for the page's script to show on the button.
const REFRESHING: &str = "x-sanic-refreshing";

/// Asks `serve` for a sync, answering what came of it as text, with
/// [`REFRESHING`], or for a plain form, going back to the index.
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
    let refreshing = if app.control.refreshing() { "1" } else { "0" };
    ([(REFRESHING, refreshing)], asked.words()).into_response()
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
    /// The change token the tab holds, for the debug log of a beat that
    /// answers a new one. Empty, or missing from a page loaded before
    /// `serve` asked, says nothing.
    #[serde(default)]
    token: Option<String>,
}

/// A tab says whether it's in view, and hears the change token and where
/// syncing stands: the top bar's words, whether a Refresh now is under way,
/// and how long ago the last sync finished, in seconds, for the page to
/// count on from while `serve` doesn't answer.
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
    let synced = app.control.sync_status().synced().map(|ago| ago.as_secs());
    let made = crate::live::made(&app);
    // Enough to rebuild a missed refresh from the log afterwards, with the
    // line's own time: which tab, which of its reports, whether it was in
    // view, what it held against what it's told. A change goes at debug,
    // and every report at trace, so a tab that stopped beating shows as
    // the reports that stop. The held token is the client's to say, so
    // it's logged quoted, its line breaks and control characters escaped,
    // unlike the checked tab.
    let visible = form.visible == "1";
    let held = form.token.as_deref().filter(|held| !held.is_empty());
    match held {
        Some(held) if held != made.token => debug!(
            tab = %form.tab,
            seq = ?form.seq,
            visible,
            held = ?held,
            token = %made.token,
            data_version = ?made.data_version,
            "a presence beat answers a new change token"
        ),
        _ => trace!(
            tab = %form.tab,
            seq = ?form.seq,
            visible,
            held = ?held,
            token = %made.token,
            "a presence beat"
        ),
    }
    Json(json!({
        "token": made.token,
        "status": status(&app).into_string(),
        "synced_secs": synced,
        "refreshing": app.control.refreshing(),
    }))
    .into_response()
}

/// The top bar's Refresh now: a post to `/sync?force=1`, which the page's
/// script sends in place and says the answer of. While one is under way
/// ([`crate::Control::refreshing`]) the form is marked `refreshing`, which
/// the script keeps true from the heartbeat; the button holds both faces,
/// one over the other, so its width is the same for either. The script says
/// each start and end in `#refresh-said`, for a screen reader.
pub fn refresh_now(app: &App) -> Markup {
    html! {
        form #refresh-now class=[app.control.refreshing().then_some("refreshing")] method="post"
            action="/sync?force=1" data-limit-ms="5000" {
            (csrf_field(app))
            input type="hidden" name="back" value="/";
            button.btn type="submit" title="sync with GitHub now" {
                span.rn-idle { "Refresh now" (keycap("F")) }
                span.rn-going { "Refreshing…" (icon_refresh()) }
            }
            span.vh #refresh-said role="status" {}
        }
    }
}

/// An arrow going round, which the stylesheet turns while a refresh runs.
fn icon_refresh() -> Markup {
    html! {
        svg.rn-arrow width="14" height="14" viewBox="0 0 24 24" aria-hidden="true" fill="none"
            stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" {
            path d="M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8" {}
            path d="M21 3v5h-5" {}
        }
    }
}

/// Where syncing stands, for the top bar's `ai` popover, which the index
/// rereads; while syncing is held back or failing, `data-beside` holds
/// what the top bar also shows outside the popover ([`trouble`]), which
/// the page's script copies there between rereads. When the budget
/// recovers is a time of day, which the page's script shows in your own
/// zone, so it stays true on a page that isn't reread.
pub fn status(app: &App) -> Markup {
    let status = app.control.sync_status();
    let beside = status.beside();
    html! {
        span.sync.trouble[beside.is_some()].failed[status.is_failure()] #sync-status
            data-beside=[beside] { (words(&status)) }
    }
}

/// The top bar's own copy of [`SyncStatus::beside`], beside its counts;
/// empty otherwise.
pub fn trouble(app: &App) -> Markup {
    let status = app.control.sync_status();
    html! {
        span.sync-trouble.failed[status.is_failure()] #sync-trouble {
            @if let Some(beside) = status.beside() { (beside) }
        }
    }
}

fn words(status: &SyncStatus) -> Markup {
    html! {
        @match status {
            SyncStatus::Never => "not synced yet",
            SyncStatus::Syncing => "syncing…",
            SyncStatus::Paused(left) => { "paused for " (span(*left)) }
            SyncStatus::Failed { why, synced } => {
                "sync failed: " (why)
                @if let Some(ago) = synced { " · " (synced_words(*ago)) }
            }
            SyncStatus::BudgetLow(until) => {
                "budget low until " (when(&rfc3339(*until)))
            }
            SyncStatus::Synced(ago) => (synced_words(*ago)),
        }
    }
}
