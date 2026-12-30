//! What a failed request shows. A handler's [`Error`], an address or method
//! the router doesn't have, and a request axum couldn't read all come out
//! as short answers, which is what the page's script, htmx and anything
//! else that isn't a person reads. [`explain`], a layer over every route
//! and the fallback, replaces the ones a browser is about to show as a page
//! ([`Visit`]) with a page that says what happened and where to go.
//!
//! The pages need nothing that could be what failed: the store is asked
//! only for where to link, and a failure there just leaves the link out.
//! They run no script, and carry the CSRF token only in the Review this PR
//! form.

use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use maud::{DOCTYPE, Markup, html};
use sanic_core::pr::{BadRef, PrKey};
use tracing::warn;

use crate::{App, Error, PrPath, Shared, page, pr_href};

/// The most of a plain-text answer's body a page repeats.
const MAX_DETAIL: usize = 4 << 10;

/// What a handler's [`Error`] leaves on its answer for [`explain`].
#[derive(Debug, Clone)]
struct Failure {
    message: String,
    /// The PR, when what's wrong is that it isn't tracked.
    untracked: Option<PrKey>,
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut untracked = None;
        let (status, message) = match self {
            Self::NotFound(what) => (StatusCode::NOT_FOUND, what),
            Self::Untracked(key) => {
                let message = format!("{} isn't tracked", key.url());
                untracked = Some(key);
                (StatusCode::NOT_FOUND, message)
            }
            Self::BadRequest(why) => (StatusCode::BAD_REQUEST, why),
            Self::Refused(why) => (StatusCode::CONFLICT, why),
            Self::Internal { url, report } => {
                if let Some(url) = url {
                    warn!(url = %url, "dashboard request failed: {report:?}");
                } else {
                    warn!("dashboard request failed: {report:?}");
                }
                (StatusCode::INTERNAL_SERVER_ERROR, format!("{report:#}"))
            }
        };
        let mut resp = (status, page::error(status, &message)).into_response();
        resp.extensions_mut().insert(Failure { message, untracked });
        resp
    }
}

/// Replaces a visit's short error answer with a page, keeping its status
/// and headers. An error answer that's already HTML without coming from an
/// [`Error`], such as a submit's result card, is a page of its own and
/// stays, and so does a handler's own 403. The guard's refusals don't come
/// through here: it asks for [`Visit::stale_token`] itself.
pub async fn explain(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let visit = Visit::of(&req);
    let resp = next.run(req).await;
    let status = resp.status();
    let failed = status.is_client_error() || status.is_server_error();
    match visit {
        Some(visit) if failed && status != StatusCode::FORBIDDEN => visit.explain(&app, resp).await,
        _ => resp,
    }
}

/// A request whose answer the browser shows as a page: a link, a typed
/// address or a plain form.
pub struct Visit {
    method: Method,
    path: String,
    query: Option<String>,
}

impl Visit {
    /// `None` for what reads the answer itself: htmx, the page's script
    /// (`fetch` accepts anything, where a navigation asks for HTML by
    /// name), an asset, or a `HEAD`.
    pub fn of(req: &Request) -> Option<Self> {
        let headers = req.headers();
        let shown = req.method() != Method::HEAD
            && !req.uri().path().starts_with("/assets/")
            && !headers.contains_key("hx-request")
            && headers
                .get("sec-fetch-mode")
                .is_none_or(|mode| mode == "navigate")
            && accepts_html(headers);
        shown.then(|| Self {
            method: req.method().clone(),
            path: req.uri().path().to_owned(),
            query: req.uri().query().map(ToOwned::to_owned),
        })
    }

    async fn explain(&self, app: &App, resp: Response) -> Response {
        let (mut parts, body) = resp.into_parts();
        let status = parts.status;
        let page = if let Some(failure) = parts.extensions.remove::<Failure>() {
            self.failed(app, status, &failure)
        } else if is_html(&parts.headers) {
            return Response::from_parts(parts, body);
        } else {
            let body = to_bytes(body, MAX_DETAIL).await.unwrap_or_default();
            self.unhandled(app, status, String::from_utf8_lossy(&body).trim())
        };
        // `Allow` and the like stay; what described the old body goes.
        parts.headers.remove(header::CONTENT_TYPE);
        parts.headers.remove(header::CONTENT_LENGTH);
        let mut resp = page.into_response();
        for (name, value) in &parts.headers {
            resp.headers_mut().append(name, value.clone());
        }
        *resp.status_mut() = status;
        resp
    }

    /// What a handler answered with an [`Error`].
    fn failed(&self, app: &App, status: StatusCode, failure: &Failure) -> Markup {
        if let Some(key) = &failure.untracked {
            return untracked(app, key);
        }
        let why = said(&failure.message);
        let place = self.place(app);
        match status {
            StatusCode::NOT_FOUND => frame(status, "Not found", &why, place.as_ref()),
            StatusCode::BAD_REQUEST => frame(
                status,
                "The dashboard couldn't use that",
                &html! {
                    (why)
                    @if self.sent() { p { "Go back to change what you sent." } }
                },
                place.as_ref(),
            ),
            StatusCode::CONFLICT => {
                frame(status, "The dashboard refused that", &why, place.as_ref())
            }
            _ => self.broke(status, &failure.message, place.as_ref()),
        }
    }

    fn broke(&self, status: StatusCode, chain: &str, place: Option<&Place>) -> Markup {
        frame(
            status,
            "Something broke in the dashboard",
            &html! {
                @if self.sent() {
                    p {
                        "It may have done some or all of what you asked before it failed, "
                        "so check where things stand before you ask again."
                    }
                } @else {
                    p { "The dashboard couldn't make this page." }
                }
                (said(chain))
                @if let Some(again) = self.again() {
                    p { a.btn href=(again) { "Try again" } }
                }
            },
            place,
        )
    }

    /// What no handler answered: the router or an extractor did, with
    /// `detail` as its plain text, if any.
    fn unhandled(&self, app: &App, status: StatusCode, detail: &str) -> Markup {
        let place = self.place(app);
        let place = place.as_ref();
        let detail = html! { @if !detail.is_empty() { (said(detail)) } };
        match status {
            StatusCode::NOT_FOUND => frame(
                status,
                "No page here",
                &html! { p { "The dashboard has nothing at " code { (self.path) } "." } },
                place,
            ),
            StatusCode::METHOD_NOT_ALLOWED if self.sent() => frame(
                status,
                "This address doesn't take a form",
                &html! { p { "It only shows a page, so nothing was done." } },
                place,
            ),
            StatusCode::METHOD_NOT_ALLOWED => frame(
                status,
                "This address only takes a form",
                &html! {
                    p { "A button in the dashboard sends it one; there's no page to open here." }
                },
                place,
            ),
            // Extractors fail before the handler runs, so nothing was done.
            _ if status.is_client_error() && self.sent() => frame(
                status,
                "The dashboard couldn't read that form",
                &html! {
                    p { "Nothing was done. Go back, reload the page and try again." }
                    (detail)
                },
                place,
            ),
            StatusCode::BAD_REQUEST => frame(
                status,
                "This address is malformed",
                &html! {
                    p { code { (self.path) @if let Some(q) = &self.query { "?" (q) } } }
                    @if let Some((what, example)) = self.expected() {
                        p { (what) " looks like " code { (example) } "." }
                    } @else if self.query.is_some() {
                        p { "What follows the " code { "?" } " isn't something this page takes." }
                    }
                    (detail)
                },
                place,
            ),
            _ if status.is_client_error() => {
                frame(status, "The dashboard couldn't use that", &detail, place)
            }
            _ => self.broke(status, status.canonical_reason().unwrap_or("Error"), place),
        }
    }

    /// The page for a form whose CSRF token is missing or isn't this
    /// process's. The usual reason is a restart, but the page can't know.
    pub fn stale_token(&self, app: &App) -> Markup {
        frame(
            StatusCode::FORBIDDEN,
            "Nothing was done",
            &html! {
                p {
                    "The form came without the key this dashboard gives its own pages. "
                    "Most likely the dashboard restarted after you opened the page, "
                    "which makes a new key."
                }
                ol {
                    li { "Go back to the page you were on." }
                    li { "Copy anything you typed there, since reloading may clear it." }
                    li { "Reload the page, then do it again." }
                }
            },
            self.place(app).as_ref(),
        )
    }

    /// Whether it asked for something to be done, rather than for a page.
    fn sent(&self) -> bool {
        self.method != Method::GET
    }

    /// The address to ask again, for a page only: a failed post may have
    /// landed.
    fn again(&self) -> Option<String> {
        let target = self.target();
        (!self.sent() && page::stays_here(&target)).then_some(target)
    }

    /// The path and query asked for.
    fn target(&self) -> String {
        match &self.query {
            Some(query) => format!("{}?{query}", self.path),
            None => self.path.clone(),
        }
    }

    fn segments(&self) -> Vec<&str> {
        self.path.split('/').skip(1).collect()
    }

    /// What a path that didn't parse should have been, with an example.
    fn expected(&self) -> Option<(&'static str, &'static str)> {
        const PR: (&str, &str) = ("A PR's address", "/pr/owner/repo/123");
        let segments = self.segments();
        let number = |i: usize| segments.get(i).is_some_and(|n| n.parse::<u32>().is_ok());
        match segments.as_slice() {
            ["pr", ..] if !number(3) => Some(PR),
            ["pr", _, _, _, "runs", ..] if !number(5) => {
                Some(("A run's address", "/pr/owner/repo/123/runs/45/output"))
            }
            [_, _, "pull", ..] if !number(3) => Some(PR),
            ["groups", _, ..] if !number(1) => Some(("A group's address", "/groups/12")),
            ["queue", _, ..] if !number(1) => Some(("A queued run's address", "/queue/45/cancel")),
            _ => None,
        }
    }

    /// The page its address belongs under, unless that's the page asked
    /// for or one that isn't there.
    fn place(&self, app: &App) -> Option<Place> {
        let place = match self.segments().as_slice() {
            ["pr", owner, name, number, ..] => {
                let path = PrPath {
                    owner: (*owner).to_owned(),
                    name: (*name).to_owned(),
                    number: number.parse().ok()?,
                };
                Place::pr(&path.key().ok()?)
            }
            ["drafts", id, ..] => {
                let id = id.parse().ok()?;
                let draft = app.store().draft_row(id).ok().flatten()?;
                Place {
                    href: format!("{}?run={}#draft-{id}", pr_href(&draft.key), draft.run_id),
                    name: draft.key.to_string(),
                }
            }
            ["groups" | "labels", id, ..] => {
                let id = id.parse().ok()?;
                let label = app.store().label(id).ok().flatten()?;
                Place {
                    href: crate::labels::href(id),
                    name: format!("the group {}", label.name),
                }
            }
            ["intake", _, ..] => Place::new("/intake", "Paste a batch"),
            ["settings", _, ..] => Place::new("/settings", "the settings"),
            _ => return None,
        };
        // A post to a page's own address leaves the page to go back to.
        (self.sent() || place.href != self.target()).then_some(place)
    }
}

/// Somewhere to go back to.
struct Place {
    href: String,
    name: String,
}

impl Place {
    fn new(href: &str, name: &str) -> Self {
        Self {
            href: href.to_owned(),
            name: name.to_owned(),
        }
    }

    fn pr(key: &PrKey) -> Self {
        Self {
            href: pr_href(key),
            name: key.to_string(),
        }
    }
}

/// Whether HTML is asked for by name, as browsers do for a page they're
/// about to show.
fn accepts_html(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|accept| accept.to_str().ok())
        .any(|accept| accept.to_ascii_lowercase().contains("text/html"))
}

fn is_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/html"))
}

/// A PR no list has: what the top bar's Review any PR box would do with it,
/// through the same post, so opening the page fetches and starts nothing.
fn untracked(app: &App, key: &PrKey) -> Markup {
    let url = key.url();
    // What the box would answer, so there's no button for what it refuses.
    let taken = PrKey::parse_ref(&url);
    frame(
        StatusCode::NOT_FOUND,
        "This PR isn't on your lists",
        &html! {
            p { "sanic-review has nothing for " (page::pr_ref(key)) " yet." }
            @if taken.is_ok() {
                form method="post" action="/review-any" {
                    (page::csrf_field(app))
                    input type="hidden" name="pr" value=(url);
                    button.btn.primary type="submit" { "Review this PR" }
                }
                p.dim {
                    "Looks it up on GitHub, adds it, and opens its Review now card. "
                    "Your review rules decide whether a review starts by itself."
                }
            } @else if taken == Err(BadRef::BadName) {
                // Not that GitHub has no such name: its rules may have changed.
                p.dim {
                    "It can't be added from here: Review any PR doesn't take "
                    "an owner or repository with a name like this one."
                }
            }
        },
        None,
    )
}

/// What was said to be wrong, as text to select and copy.
fn said(message: &str) -> Markup {
    html! { pre.error { (message) } }
}

/// The page around an error: the status, what happened, and ways on.
fn frame(status: StatusCode, heading: &str, content: &Markup, place: Option<&Place>) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (heading) " · sanic-review" }
                (page::icon_and_style())
            }
            body {
                header.top { a.home href="/" { "sanic-review" } }
                main {
                    div.failure {
                        p.kind {
                            (status.as_str())
                            @if let Some(reason) = status.canonical_reason() { " " (reason) }
                        }
                        h1 { (heading) }
                        (content)
                        @if let Some(place) = place {
                            p { a href=(place.href) { "Back to " (place.name) } }
                        }
                    }
                    nav.failure-nav aria-label="Dashboard" {
                        a href="/" { "Index" }
                        a href="/queue" { "Queue" }
                        a href=(crate::groups::LIST) { "Groups" }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;

    use super::*;

    #[test]
    fn trying_again_stays_on_the_dashboard() {
        let again = |uri: &str| {
            let req = Request::get(uri).header(header::ACCEPT, "text/html");
            let visit = Visit::of(&req.body(Body::empty()).unwrap()).unwrap();
            visit.again()
        };
        assert_eq!(again("/queue?a=b").as_deref(), Some("/queue?a=b"));
        assert_eq!(again("//evil.example/x"), None);
        assert_eq!(again("/\\evil.example/x"), None);
    }
}
