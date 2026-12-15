//! Review any PR by URL: reads a PR reference the user typed, adds the PR
//! if the lists don't have it as a review you owe, and lands on its Review
//! now card. A PR added is one you review, as a requested one is: `serve`
//! queues its review, which the config's rules hold or run, through the
//! `.claude` hold. Add and review now, offered while manual reviews hold
//! reviews, also starts it by hand, as the card's post would, unless the PR
//! has a `.claude` hold of any kind, whose card it lands on instead.

use axum::{Form, extract::State, response::Redirect};
use sanic_core::pr::{PrKey, is_login};
use sanic_store::MAX_PINNED;
use serde::Deserialize;
use tracing::{info, warn};

use crate::{Error, Shared, Tracked, index::since, pr_href, review_now};

#[derive(Debug, Deserialize)]
pub struct ReviewAnyForm {
    /// A github.com PR URL or `owner/repo#N`, as typed.
    #[serde(default)]
    pr: String,
    /// Sent by Add and review now: start its review once it's added,
    /// unless its card must be seen first.
    #[serde(default)]
    start: bool,
}

const ONLY: &str = "only github.com PRs: https://github.com/owner/repo/pull/N or owner/repo#N";

/// Reads `pr` as untrusted text (see [`PrKey::parse_ref`]), then goes to
/// the PR's Review now card: straight there if the PR is tracked, still
/// polled, and a review you owe, your own or archived, else once `serve`
/// has fetched it, stored it pinned, and checked its head for `.claude`
/// changes. A polled PR that's no longer a review you owe, such as one
/// whose request was withdrawn, is added like any other, so it's owed
/// again; with no pin left for it, its card opens anyway.
pub async fn review_any(
    State(app): State<Shared>,
    Form(form): Form<ReviewAnyForm>,
) -> Result<Redirect, Error> {
    let key =
        PrKey::parse_ref(&form.pr).map_err(|why| Error::BadRequest(format!("{ONLY} ({why})")))?;
    let url = key.url();
    let card = Redirect::to(&format!("{}/review-now", pr_href(&key)));
    let (polled, settled) = {
        let store = app.store();
        let read = || -> color_eyre::eyre::Result<(bool, bool)> {
            if !store.is_polled(&key, since(&app).as_deref())? {
                return Ok((false, false));
            }
            // Archived, it can't be pinned, so fetching it changes nothing.
            let settled = store.owed_review(&key, &app.me)?.is_some()
                || store
                    .pr_summary(&key)?
                    .is_some_and(|pr| pr.archived || is_login(&pr.author, &app.me));
            Ok((true, settled))
        };
        read().map_err(Error::pr(&key))?
    };
    // Where it goes once the lists have it: its card, or, from Add and
    // review now, its page with its review started.
    let added = || -> Result<Redirect, Error> {
        if form.start && review_now::start_unseen(&app, &key)? {
            return Ok(Redirect::to(&pr_href(&key)));
        }
        Ok(card.clone())
    };
    if settled {
        return added();
    }
    info!(url = %url, "tracking by URL");
    let tracked = match app.control.track(key.clone()).await {
        Ok(tracked) => tracked,
        // A polled PR's card opens as it did before the pin was asked for.
        Err(err) if polled => {
            warn!(url = %url, "adding by URL failed, so opening its card: {err:?}");
            return added();
        }
        Err(err) => return Err(Error::pr(&key)(err)),
    };
    let why = match tracked {
        Tracked::Stored => return added(),
        // So does one GitHub wouldn't let it pin now.
        Tracked::Full | Tracked::RateLimited(_) if polled => return added(),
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
