//! The Groups strip on the home page, and the lists of open and closed
//! groups it links to. It reads the store and posts nothing: closing goes
//! through the group page's card, reopening through its guarded post.

use axum::{Router, extract::Query, extract::State, routing::get};
use maud::{Markup, html};
use sanic_store::{Label, LabelId, LabelKind};
use serde::Deserialize;

use crate::{
    App, Error, Shared,
    cells::plural,
    labels::{Counts, Group, counts, href, segments, short_date},
    page::{self, Kind, csrf_field},
};

pub(crate) fn routes() -> Router<Shared> {
    Router::new().route("/labels", get(list))
}

/// The strip, always inside a `#groups` wrapper so the index's refresh has
/// somewhere to put it: empty and hidden while no group is open.
///
/// Every open group counts, whatever the index's filter and recency window
/// leave in the lists.
pub(crate) fn strip(app: &App) -> Result<Markup, Error> {
    let (open, closed) = {
        let store = app.store();
        (
            store.labels(false).map_err(Error::internal)?,
            store.closed_label_count().map_err(Error::internal)?,
        )
    };
    let mut lines = Vec::with_capacity(open.len());
    let mut kinds = Vec::new();
    for label in &open {
        match Group::load(app, label.id) {
            Ok(group) => {
                if !kinds.contains(&label.kind) {
                    kinds.push(label.kind);
                }
                lines.push(line(&group, &counts(&group)));
            }
            // Deleted since the list was read: the next refresh drops it.
            Err(Error::NotFound(_)) => {}
            Err(err) => return Err(err),
        }
    }
    if lines.is_empty() {
        return Ok(html! { section #groups hidden {} });
    }
    let n = u32::try_from(lines.len()).unwrap_or(u32::MAX);
    Ok(html! {
        section #groups .groups aria-labelledby="groups-h" {
            div.groups-head {
                h2 #groups-h { "Groups · " (n) " open" }
                // Each kind open has its own legend; the review one
                // first, unlabelled, as it always was.
                @for kind in [LabelKind::Review, LabelKind::Mine] {
                    @if kinds.contains(&kind) { (legend(kind, kinds.len() > 1)) }
                }
            }
            @for line in &lines { (line) }
            @if closed > 0 {
                p.groups-closed {
                    a href="/labels?closed=1" { (closed) " closed" }
                }
            }
        }
    })
}

/// `kind`'s segment colours; `named` says which kind it's for, when both
/// are open.
fn legend(kind: LabelKind, named: bool) -> Markup {
    html! {
        p.lb-legend {
            @if named && kind == LabelKind::Mine { span.lb-kind { "your PRs" } " " }
            @for segment in segments(kind) {
                span.lb-key { i.lb-sw.(format!("lb-{}", segment.class)) {} " " (segment.word) }
            }
        }
    }
}

/// What a label's counts say, spelled out for a reader who can't see the bar.
fn bar_label(kind: LabelKind, c: &Counts) -> String {
    segments(kind)
        .iter()
        .map(|s| format!("{} {}", (s.count)(c), s.word))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The bar: one segment per state with members, as wide as they are many.
/// An SVG, since the page's CSP allows no inline `style` to size a flex
/// item; every number in it is an integer.
fn bar(kind: LabelKind, c: &Counts) -> Markup {
    let mut at = 0;
    let mut rects = Vec::new();
    for segment in segments(kind) {
        let n = (segment.count)(c);
        if n > 0 {
            rects.push((segment.class, at, n));
            at += n;
        }
    }
    html! {
        div.lb-bar role="img" aria-label=(bar_label(kind, c)) {
            svg viewBox={ "0 0 " (at.max(1)) " 1" } preserveAspectRatio="none"
                aria-hidden="true" focusable="false" {
                @for (class, x, width) in rects {
                    rect.lb-bseg.(format!("lb-{class}")) x=(x) y="0" width=(width) height="1" {}
                }
            }
        }
    }
}

/// "11 PRs · Quinn · pasted Dec 9", leaving out what the label hasn't.
fn source_line(label: &Label) -> String {
    let mut parts = vec![plural(label.members, "PR", "PRs")];
    parts.extend(label.source.clone());
    parts.extend(short_date(&label.created_at).map(|date| format!("pasted {date}")));
    parts.join(" · ")
}

fn line(group: &Group, c: &Counts) -> Markup {
    let label = &group.label;
    let page = href(label.id);
    let close = format!("{page}/close");
    html! {
        div.lb-line data-label=(label.id) {
            div.lb-top {
                a.lb-name href=(page) title=(label.name) { (label.name) }
                @if group.is_mine() {
                    span.lb-kind title="A group of your own PRs" { "mine" }
                }
                details.more data-label=(label.id) {
                    summary.linkbtn { "More" }
                    div.menu {
                        a.linkbtn href=(page) { "Open" }
                        a.linkbtn href=(close) data-dialog { "Close group" }
                    }
                }
            }
            p.lb-src.dim { (source_line(label)) }
            (bar(label.kind, c))
            p.lb-words {
                @for (i, segment) in segments(label.kind).iter().enumerate() {
                    @let n = (segment.count)(c);
                    @if i > 0 { " · " }
                    span.lb-w.(format!("lb-w-{}", segment.class)).dim[n == 0] {
                        (n) " " (segment.short)
                    }
                }
                @if c.not_polled > 0 {
                    " · " a.notpolled href=(page) { (c.not_polled) " not polled" }
                }
            }
            @if !group.is_mine() && c.nothing_for_you() {
                p.lb-done {
                    "nothing left for you "
                    a.linkbtn href=(close) data-dialog { "Close" }
                }
            }
        }
    }
}

/// `?closed=` as the list takes it.
#[derive(Debug, Deserialize)]
struct ListQuery {
    closed: Option<String>,
}

/// The groups, open ones, or with `?closed=1` the closed, in a plain page.
async fn list(State(app): State<Shared>, Query(query): Query<ListQuery>) -> Result<Markup, Error> {
    let closed = match query.closed.as_deref() {
        None | Some("" | "0" | "false") => false,
        Some("1" | "true") => true,
        Some(other) => {
            return Err(Error::BadRequest(format!(
                "closed is 1 or 0, not {other:?}"
            )));
        }
    };
    let (labels, others) = {
        let store = app.store();
        (
            store.labels(closed).map_err(Error::internal)?,
            store.closed_label_count().map_err(Error::internal)?,
        )
    };
    let title = if closed { "Closed groups" } else { "Groups" };
    let content = html! {
        h1 { (title) }
        @if labels.is_empty() {
            p.dim {
                @if closed { "No group is closed." } @else { "No group is open." }
            }
        } @else {
            ul.group-list {
                @for label in &labels { (list_item(&app, label)) }
            }
        }
        p {
            @if closed {
                a href="/labels" { "Open groups" }
            } @else if others > 0 {
                a href="/labels?closed=1" { (others) " closed" }
            }
        }
    };
    let crumbs = if closed {
        vec![html! { a href="/labels" { "Groups" } }, html! { "Closed" }]
    } else {
        vec![html! { "Groups" }]
    };
    Ok(page::layout_in(&app, Kind::Other, title, &crumbs, &content))
}

fn list_item(app: &App, label: &Label) -> Markup {
    let id: LabelId = label.id;
    html! {
        li.group-item {
            a.lb-name href=(href(id)) title=(label.name) { (label.name) }
            @if label.kind == LabelKind::Mine {
                span.lb-kind title="A group of your own PRs" { "mine" }
            }
            span.dim {
                " " (source_line(label))
                @match (label.closed_at.as_deref().and_then(short_date), label.closed_why) {
                    (Some(date), Some(sanic_store::ClosedWhy::Done)) => {
                        " · closed: every PR settled, " (date)
                    }
                    (Some(date), _) => { " · closed by you, " (date) }
                    (None, _) => {}
                }
            }
            @if !label.is_open() {
                form method="post" action={ (href(id)) "/reopen" } {
                    (csrf_field(app))
                    button.linkbtn type="submit" { "Reopen" }
                }
            }
        }
    }
}
