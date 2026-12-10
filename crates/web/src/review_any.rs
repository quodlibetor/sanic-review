//! Review any PR by URL: reads a PR reference the user typed, adds the PR
//! if the lists don't have it, and lands on its Review now card. Nothing
//! here starts or queues a review; only that card's own post does.

use axum::{Form, extract::State, response::Redirect};
use sanic_core::pr::PrKey;
use sanic_store::MAX_PINNED;
use serde::Deserialize;
use tracing::info;

use crate::{Error, Shared, Tracked, index::since, pr_href};

#[derive(Debug, Deserialize)]
pub struct ReviewAnyForm {
    /// A github.com PR URL or `owner/repo#N`, as typed.
    #[serde(default)]
    pr: String,
}

const ONLY: &str = "only github.com PRs: https://github.com/owner/repo/pull/N or owner/repo#N";

/// Reads `pr` as untrusted text (see [`PrKey::parse_ref`]), then goes to
/// the PR's Review now card: straight there if the PR is tracked and
/// still polled, else once `serve` has fetched it, stored it, and checked
/// its head for `.claude` changes.
pub async fn review_any(
    State(app): State<Shared>,
    Form(form): Form<ReviewAnyForm>,
) -> Result<Redirect, Error> {
    let key =
        PrKey::parse_ref(&form.pr).map_err(|why| Error::BadRequest(format!("{ONLY} ({why})")))?;
    let url = key.url();
    let card = Redirect::to(&format!("{}/review-now", pr_href(&key)));
    let polled = app
        .store()
        .is_polled(&key, since(&app).as_deref())
        .map_err(Error::pr(&key))?;
    if polled {
        return Ok(card);
    }
    info!(url = %url, "tracking by URL");
    let tracked = app
        .control
        .track(key.clone())
        .await
        .map_err(Error::pr(&key))?;
    let why = match tracked {
        Tracked::Stored => return Ok(card),
        Tracked::NotOpen => format!("{url} is closed, merged, or not visible with your token"),
        Tracked::NoProfile => format!(
            "no profile in your config covers {}: add one to review {url}",
            key.repo
        ),
        Tracked::Full => {
            format!("you're tracking {MAX_PINNED} PRs by URL already: post or archive one first")
        }
        Tracked::RateLimited(wait) => format!(
            "GitHub rate limit; try again in {} s",
            wait.as_secs().max(1)
        ),
    };
    info!(url = %url, "not tracked by URL: {why}");
    Err(Error::Refused(why))
}
