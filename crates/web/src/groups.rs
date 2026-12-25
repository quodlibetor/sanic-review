//! The open groups as rows of the index's tabs, review groups in Reviews
//! you owe and groups of your PRs in Your PRs, each with its member rows
//! under it, and the lists of open and past groups at `/labels`. Nothing
//! here posts: a group row's actions are the group page's own routes.

use std::collections::HashMap;

use axum::{Router, extract::Query, extract::State, routing::get};
use maud::{Markup, html};
use sanic_core::pr::PrKey;
use sanic_store::{Label, LabelId, LabelKind};
use serde::Deserialize;

use crate::{
    App, Error, Shared,
    cells::plural,
    labels::{self, Counts, Group, counts, href, segments, short_date},
    page::{self, Kind, csrf_field, keycap, row_key},
    slack::{LooseCopy, SlackCopy},
};

pub(crate) fn routes() -> Router<Shared> {
    Router::new().route("/labels", get(list))
}

/// The open groups the index shows as rows, newest first, each with its
/// counts: all but the empty groups of your PRs, which stay open for the
/// next PR to join, and are listed at `/labels`.
pub(crate) struct GroupRows {
    groups: Vec<(Group, Counts)>,
    /// How many groups are finished or ungrouped.
    past: u32,
    /// The index's URL, for the actions that come back to it.
    back: String,
    /// The copy of the listed PRs of yours in no group, if there are any.
    pub(crate) loose: Option<LooseCopy>,
}

impl GroupRows {
    pub(crate) fn load(app: &App, back: String) -> Result<Self, Error> {
        let (open, past) = {
            let store = app.store();
            (
                store.labels(false).map_err(Error::internal)?,
                store.closed_label_count().map_err(Error::internal)?,
            )
        };
        let mut groups = Vec::with_capacity(open.len());
        for label in open.iter().filter(|label| !is_empty(label)) {
            match Group::load(app, label.id) {
                Ok(group) => {
                    let c = counts(&group);
                    groups.push((group, c));
                }
                // Deleted since the list was read: the next refresh drops it.
                Err(Error::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(Self {
            groups,
            past,
            back,
            loose: None,
        })
    }

    /// Under the lists, the link to the past groups, while there are some.
    pub(crate) fn past_link(&self) -> Markup {
        html! {
            @if self.past > 0 {
                p.groups-past { a href="/labels?closed=1" { (plural(self.past, "past group", "past groups")) } }
            }
        }
    }

    /// The open groups of `kind`: those a tab lists.
    pub(crate) fn of(&self, kind: LabelKind) -> impl Iterator<Item = &(Group, Counts)> {
        self.groups
            .iter()
            .filter(move |(g, _)| g.label.kind == kind)
    }

    pub(crate) fn back(&self) -> &str {
        &self.back
    }

    /// The group of `kind` each of its members is in, which takes the
    /// member's row out of the tab's status sections and under it.
    pub(crate) fn holders(&self, kind: LabelKind) -> HashMap<PrKey, LabelId> {
        self.of(kind)
            .flat_map(|(g, _)| {
                g.members
                    .iter()
                    .map(|m| (m.member.key().clone(), g.label.id))
            })
            .collect()
    }
}

/// Whether `label` is a group of your PRs with none in it.
fn is_empty(label: &Label) -> bool {
    label.kind == LabelKind::Mine && label.members == 0
}

/// A group in a tab: its row, then the rows of its members the tab shows
/// (`rows`, in the group page's order). The script folds it by the
/// `folded` class, remembered by its id; without the script it's open.
/// `listed` is how many of its members the tab lists before the filter.
pub(crate) fn block(
    app: &App,
    group: &Group,
    c: &Counts,
    rows: &[Markup],
    listed: usize,
    back: &str,
) -> Markup {
    let id = group.label.id;
    html! {
        div.lgroup #(format!("label-{id}")) {
            (row(app, group, c, rows.len(), listed, back))
            div.lmembers { @for row in rows { (row) } }
        }
    }
}

/// What a group's keys act on, which the script reads from the element
/// carrying its actions: the index's group row, or the group page's.
pub(crate) struct Targets {
    /// Paste a batch, preset to the group, while it's open.
    pub(crate) paste: Option<String>,
    /// Review all left's card, while a review group has PRs left.
    pub(crate) review_left: Option<String>,
    /// How many PRs Review all left would start.
    left: usize,
}

impl Targets {
    pub(crate) fn of(group: &Group) -> Self {
        let id = group.label.id;
        let open = group.label.is_open();
        let left = if open && !group.is_mine() {
            group.left()
        } else {
            0
        };
        Self {
            paste: open.then(|| format!("/intake?group={id}")),
            review_left: (left > 0).then(|| format!("{}/review-left", href(id))),
            left,
        }
    }
}

/// A group's actions, the same on its index row and its page: Copy for
/// Slack, then Review all left or Clear merged & closed, Paste into group,
/// and More. Each key works where the keys show: on the selected row, or
/// on the page. Copy for Slack reads the hidden text that comes after. The
/// clear comes back to the index at `back`, if given, or else to the page.
pub(crate) fn actions(app: &App, group: &Group, targets: &Targets, back: Option<&str>) -> Markup {
    let label = &group.label;
    let page = href(label.id);
    let copy = labels::slack_copy(app, group);
    let finished = if group.is_mine() && label.is_open() {
        group.finished()
    } else {
        0
    };
    html! {
        (copy_button())
        @if finished > 0 {
            form method="post" action={ (page) "/clear-finished" } data-in-place {
                (csrf_field(app))
                @if let Some(back) = back { input type="hidden" name="back" value=(back); }
                button.linkbtn.gclear type="submit"
                    title="Takes every merged or closed PR out of the group" {
                    "Clear merged & closed " (finished) (row_key("X"))
                }
            }
        }
        @if let Some(review_left) = &targets.review_left {
            a.linkbtn href=(review_left) data-dialog {
                "Review all left " (targets.left) (row_key("R"))
            }
        }
        @if let Some(paste) = &targets.paste {
            a.linkbtn href=(paste) data-dialog { "Paste into group" (row_key("b")) }
        }
        details.more {
            summary.linkbtn { "More" }
            div.menu {
                a.linkbtn href={ (page) "/rename" } data-dialog { "Rename" }
                @if label.is_open() {
                    a.linkbtn href={ (page) "/ungroup" } data-dialog { "Ungroup" }
                }
                a.linkbtn href={ (page) "/delete" } data-dialog { "Delete" }
            }
        }
        @if let Some(copy) = &copy { (copy_text(copy)) }
        // Every PR is approved and hidden: the script says so by its name.
        @else { span.slack-none hidden { (label.name) } }
    }
}

/// What Copy for Slack copies, read as text by the script: never inserted
/// into the page as markup.
fn copy_text(copy: &SlackCopy) -> Markup {
    html! {
        pre.slack-plain hidden { (copy.plain) }
        pre.slack-html hidden { (copy.html) }
        @if let Some(typed) = &copy.typed { pre.slack-typed hidden { (typed) } }
    }
}

/// The box that ticks `name`'s row, so any row's Copy for Slack takes it
/// too. The script shows it, and keeps it ticked across refreshes.
fn tick(name: &str) -> Markup {
    html! {
        input.gtick type="checkbox" hidden autocomplete="off"
            title="Copy with others (t)" aria-label={ "Copy " (name) " with others" };
    }
}

/// The row of your `listed` PRs in no group, `shown` of which the filter
/// leaves, for copying them for Slack, alone or with groups. Only the
/// script can copy, so without it the row is hidden.
pub(crate) fn loose_row(copy: &LooseCopy, shown: usize, listed: usize) -> Markup {
    html! {
        div.ib.grow.gloose data-row data-key="ungrouped" data-copy {
            span.t {
                (tick("your ungrouped PRs"))
                b { "Ungrouped" }
            }
            span.m {
                (plural(u32::try_from(listed).unwrap_or(u32::MAX), "PR", "PRs"))
                @if shown < listed {
                    " · " span.gshown { (shown) " of " (listed) " shown" }
                }
            }
            span.a {
                (copy_button())
                pre.slack-head-plain hidden { (copy.head_plain) }
                pre.slack-head-html hidden { (copy.head_html) }
                (copy_text(&copy.copy))
            }
        }
    }
}

fn copy_button() -> Markup {
    html! {
        button.linkbtn type="button" data-slack-copy hidden {
            "Copy for Slack" (row_key("C"))
        }
    }
}

/// Below the lists, how many rows are ticked, while any are: the script
/// fills it in and shows it.
pub(crate) fn ticks_bar() -> Markup {
    html! {
        div #ticks hidden role="status" {
            span.say {}
            button.linkbtn type="button" data-copy-ticked { "Copy for Slack" }
            button.linkbtn type="button" data-untick { "Untick all " (keycap("T")) }
        }
    }
}

/// A group's row: its name and "(i)", how many of its PRs the tab shows
/// when that's not all, its source and its bar; then its actions.
fn row(app: &App, group: &Group, c: &Counts, shown: usize, all: usize, back: &str) -> Markup {
    let label = &group.label;
    let id = label.id;
    let page = href(id);
    let mine = group.is_mine();
    let targets = Targets::of(group);
    html! {
        // No "mine" marker: the Your PRs tab says so. The script tells X's
        // meaning by data-mine.
        div.ib.grow data-row data-key={ "group:" (id) } data-href=(page) data-group=(id) data-copy
            data-mine[mine] data-paste=[&targets.paste] data-review-left=[&targets.review_left] {
            // The script folds the group by it, as by h and l.
            button.gfold type="button" aria-expanded="true" aria-label={ "PRs of " (label.name) } {}
            span.t {
                (tick(&label.name))
                a href=(page) title=(label.name) { (label.name) }
                " " (info(label.kind, c, &format!("gpop-{id}")))
            }
            span.m {
                (source_line(label))
                @if shown < all {
                    " · " span.gshown { (shown) " of " (all) " shown" }
                }
                @if c.not_polled > 0 {
                    " · " a.notpolled href=(page) { (c.not_polled) " not polled" }
                }
            }
            span.gbar { (bar(label.kind, c, &format!("gbar-{id}"))) }
            span.a { (actions(app, group, &targets, Some(back))) }
        }
    }
}

/// The popover the bar and "(i)" open, `id` its own: each state with PRs
/// in it, by its swatch, then the group's sentence.
fn counts_pop(kind: LabelKind, c: &Counts, id: &str) -> Markup {
    html! {
        span.pop role="tooltip" id=(id) {
            table {
                @for segment in segments(kind) {
                    @let n = (segment.count)(c);
                    @if n > 0 {
                        tr {
                            td { i.lb-sw.(format!("lb-{}", segment.class)) {} }
                            td { b { (n) } " " (segment.word) }
                        }
                    }
                }
            }
            p.lb-sentence { (c.sentence(kind)) }
        }
    }
}

/// "(i)": focused, as by Tab or `d` on the selected row, or hovered, it
/// shows the counts, so they're in reach without a mouse.
pub(crate) fn info(kind: LabelKind, c: &Counts, id: &str) -> Markup {
    html! {
        span.lbi tabindex="0" aria-describedby=(id) aria-label="What the bar counts" {
            span aria-hidden="true" { "(i)" }
            (counts_pop(kind, c, id))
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
/// item; every number in it is an integer. Hovered, or tapped, which
/// focuses it, it shows the counts' popover, `id`; its `aria-label` has
/// every count, so the popover is hidden from a screen reader here.
pub(crate) fn bar(kind: LabelKind, c: &Counts, id: &str) -> Markup {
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
        span.lbb tabindex="-1" data-pop=(id) {
            span.lb-bar role="img" aria-label=(bar_label(kind, c)) {
                svg viewBox={ "0 0 " (at.max(1)) " 1" } preserveAspectRatio="none"
                    aria-hidden="true" focusable="false" {
                    @for (class, x, width) in rects {
                        rect.lb-bseg.(format!("lb-{class}")) x=(x) y="0" width=(width) height="1" {}
                    }
                }
            }
            span aria-hidden="true" { (counts_pop(kind, c, id)) }
        }
    }
}

/// "11 PRs · Quinn · pasted Dec 9", leaving out what the label hasn't. A
/// group of your PRs is never pasted, so its date is when it was created.
fn source_line(label: &Label) -> String {
    let mut parts = vec![plural(label.members, "PR", "PRs")];
    parts.extend(label.source.clone());
    let how = match label.kind {
        LabelKind::Review => "pasted",
        LabelKind::Mine => "created",
    };
    parts.extend(short_date(&label.created_at).map(|date| format!("{how} {date}")));
    parts.join(" · ")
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
    let (empty, full): (Vec<&Label>, Vec<&Label>) =
        labels.iter().partition(|label| !closed && is_empty(label));
    let title = if closed { "Past groups" } else { "Groups" };
    let here = if closed {
        "/labels?closed=1"
    } else {
        "/labels"
    };
    let content = html! {
        h1 { (title) }
        div #groups hx-get=(here) hx-trigger=(crate::live::TRIGGER) hx-select="#groups"
            hx-swap="outerHTML" {
            @if labels.is_empty() {
                p.dim {
                    @if closed { "No group is finished or ungrouped." } @else { "No group is open." }
                }
            }
            @if !full.is_empty() {
                ul.group-list { @for label in &full { (list_item(label)) } }
            }
            @if !empty.is_empty() {
                h2.group-h { "Empty" }
                p.dim { "Groups of your PRs with none in them. Each comes back to the index with the next PR you add." }
                ul.group-list { @for label in &empty { (list_item(label)) } }
            }
            p {
                @if closed {
                    a href="/labels" { "Open groups" }
                } @else if others > 0 {
                    a href="/labels?closed=1" { (others) " past" }
                }
            }
        }
    };
    let crumbs = if closed {
        vec![html! { a href="/labels" { "Groups" } }, html! { "Past" }]
    } else {
        vec![html! { "Groups" }]
    };
    Ok(page::layout_in(&app, Kind::Other, title, &crumbs, &content))
}

/// A group of a list: open, or past and history only, saying how it ended.
fn list_item(label: &Label) -> Markup {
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
                        " · finished: every PR settled, " (date)
                    }
                    (Some(date), _) => { " · ungrouped by you, " (date) }
                    (None, _) => {}
                }
            }
        }
    }
}
