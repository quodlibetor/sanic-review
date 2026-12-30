//! The open groups as rows of the index's tabs, review groups in Reviews
//! you owe and groups of your PRs in Your PRs, each with its member rows
//! under it, the box of each tab's PRs in no group, and the table of every
//! group, past ones too, at `/groups`. Nothing here posts: a group row's
//! actions are the group page's own routes.

use std::collections::HashMap;

use axum::{
    Router,
    extract::{Query, State},
    http::{Method, Uri},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use maud::{Markup, html};
use sanic_core::pr::PrKey;
use sanic_store::{ClosedWhy, Label, LabelId, LabelKind, Member};
use serde::Deserialize;

use crate::{
    App, Error, Shared,
    cells::plural,
    labels::{self, Counts, Group, Segment, counts, href, segments, short_date},
    page::{self, Kind, csrf_field, keycap, row_key},
    slack::{LooseCopy, SlackCopy},
};

pub(crate) fn routes() -> Router<Shared> {
    let page_or_form = || get(moved).post(moved);
    Router::new()
        .route(LIST, get(list))
        .route(OLD_LIST, get(moved))
        .route("/labels/{id}", get(moved))
        .route("/labels/{id}/{action}", page_or_form())
        .route("/labels/{id}/{action}/undo", page_or_form())
        .route(
            "/labels/{id}/pr/{owner}/{name}/{number}/{action}",
            page_or_form(),
        )
}

/// Goes from an address under `/labels`, where the groups were, to the same
/// one under `/groups`, for bookmarks and pages open since before the move.
/// A form keeps its method and body, and is checked for its token there as
/// here. A page's redirect is temporary, as [`crate::links`]' are, since a
/// browser would keep a permanent one for whatever serves on this port next.
async fn moved(method: Method, uri: Uri) -> Result<Redirect, Error> {
    let to = moved_to(&uri)
        .ok_or_else(|| Error::NotFound(format!("no group's page is at `{}`", uri.path())))?;
    Ok(if method == Method::POST {
        Redirect::permanent(&to)
    } else {
        Redirect::temporary(&to)
    })
}

/// Where `uri`, under [`OLD_LIST`], is now. Only a path of plain names
/// passes, so no dot segment, encoded or not, takes it out of [`LIST`].
fn moved_to(uri: &Uri) -> Option<String> {
    let rest = uri.path().strip_prefix(OLD_LIST)?;
    let plain = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !rest.is_empty() && !rest.strip_prefix('/')?.split('/').all(plain) {
        return None;
    }
    let query = uri
        .query()
        .map_or(String::new(), |query| format!("?{query}"));
    Some(format!("{LIST}{rest}{query}"))
}

/// The open groups the index shows as rows, by name, each with its
/// counts: all but the empty groups of your PRs, which stay open for the
/// next PR to join, and are listed at `/groups`.
pub(crate) struct GroupRows {
    groups: Vec<(Group, Counts)>,
    /// The index's URL, for the actions that come back to it.
    back: String,
    /// The PRs each tab lists in no group of its kind, if there are any.
    loose: Vec<Loose>,
}

/// What the box of PRs in no group is called.
pub(crate) const UNGROUPED: &str = "Ungrouped";

/// A tab's PRs in no group, whatever the filter leaves of them.
struct Loose {
    group: Group,
    counts: Counts,
    /// `None` when every one is archived, which the copy leaves out.
    copy: Option<LooseCopy>,
}

impl GroupRows {
    pub(crate) fn load(app: &App, back: String) -> Result<Self, Error> {
        let mut open = app.store().labels(false).map_err(Error::internal)?;
        open.sort_by_cached_key(name_order);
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
            back,
            loose: Vec::new(),
        })
    }

    /// Reads `prs`, those `kind`'s tab lists in no group of its kind, for
    /// [`GroupRows::ungrouped`].
    pub(crate) fn load_loose(
        &mut self,
        app: &App,
        kind: LabelKind,
        prs: Vec<Member>,
    ) -> Result<(), Error> {
        if prs.is_empty() {
            return Ok(());
        }
        let group = Group::loose(app, kind, prs)?;
        self.loose.push(Loose {
            counts: counts(&group),
            copy: labels::loose_copy(app, &group),
            group,
        });
        Ok(())
    }

    /// The box of the PRs in no group of `kind`'s tab, a group's but for
    /// what only a group has: a page, and the actions on it. `rows` are the
    /// `shown` of its `listed` PRs that the filter leaves.
    pub(crate) fn ungrouped(
        &self,
        kind: LabelKind,
        rows: &Markup,
        shown: usize,
        listed: usize,
    ) -> Markup {
        let loose = self.loose.iter().find(|l| l.group.label.kind == kind);
        let id = ungrouped_id(kind);
        let copy = loose.and_then(|l| l.copy.as_ref());
        html! {
            div.lgroup.gloose #(id) {
                div.ib.grow data-row data-key=(id) data-copy[copy.is_some()] {
                    (fold_button("Ungrouped PRs"))
                    span.t {
                        @if copy.is_some() {
                            (tick(match kind {
                                LabelKind::Review => "the ungrouped reviews",
                                LabelKind::Mine => "your ungrouped PRs",
                            }))
                        }
                        b { (UNGROUPED) }
                    }
                    span.gbar {
                        @if let Some(loose) = loose {
                            (bar(kind, &loose.counts, &format!("gbar-{id}"), &[]))
                        }
                    }
                    (row_count(shown, listed))
                    @if let Some(copy) = copy {
                        span.a {
                            (copy_button("Copy for Slack", None, "linkbtn"))
                            pre.slack-head-plain hidden { (copy.head_plain) }
                            pre.slack-head-html hidden { (copy.head_html) }
                            (copy_text(&copy.copy))
                        }
                    }
                }
                div.lmembers { (rows) }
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
    /// member's row out of the tab's Ungrouped box and under it.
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

/// Where an open group comes among others, on the index and in the table of
/// groups: by name, whatever its case.
fn name_order(label: &Label) -> (String, String, LabelId) {
    (label.name.to_lowercase(), label.name.clone(), label.id)
}

/// Whether `label` is a group of your PRs with none in it.
fn is_empty(label: &Label) -> bool {
    label.kind == LabelKind::Mine && label.members == 0
}

/// What a tab shows of a group.
pub(crate) struct InTab<'a> {
    /// The rows of its members, in the group page's order.
    pub(crate) rows: &'a [Markup],
    /// How many of its members the tab lists before the filter.
    pub(crate) listed: usize,
    /// Whether it starts folded.
    pub(crate) folded: bool,
}

/// The id of a group in a tab.
pub(crate) fn row_id(label: LabelId) -> String {
    format!("label-{label}")
}

/// The id of the box of the PRs in no group of `kind`'s tab, and its row's
/// key.
fn ungrouped_id(kind: LabelKind) -> &'static str {
    match kind {
        LabelKind::Review => "owed-ungrouped",
        LabelKind::Mine => "mine-ungrouped",
    }
}

/// A group in a tab: its row, then the rows of its members. The script folds
/// it by the `folded` class: as you left it, which it remembers by its id, or
/// else as `data-starts-folded` says. Without the script it's open.
pub(crate) fn block(
    app: &App,
    group: &Group,
    c: &Counts,
    in_tab: &InTab<'_>,
    back: &str,
) -> Markup {
    html! {
        div.lgroup #(row_id(group.label.id)) data-starts-folded[in_tab.folded] {
            (row(app, group, c, in_tab, back))
            div.lmembers { @for row in in_tab.rows { (row) } }
        }
    }
}

/// How many of a group's PRs need you, on its page and in the table of
/// groups.
pub(crate) fn for_you(n: usize) -> Markup {
    html! { @if n > 0 { span.gyou { (n) " for you" } } }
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
            paste: paste_href(&group.label),
            review_left: (left > 0).then(|| format!("{}/review-left", href(id))),
            left,
        }
    }
}

/// Where Paste into group goes, preset to `label`, while it's open.
fn paste_href(label: &Label) -> Option<String> {
    label
        .is_open()
        .then(|| format!("/intake?group={}", label.id))
}

/// A group's actions, the same on its index row and its page: Copy for
/// Slack, then Review all left or Clear merged & closed, Paste into group,
/// and More. `look` is their class: words in a row, buttons over the page.
/// Each key works where the keys show: on the selected row, or
/// on the page. Copy for Slack reads the hidden text that comes after. The
/// clear comes back to the index at `back`, if given, or else to the page;
/// only from the index does More open the page, being on it otherwise.
pub(crate) fn actions(
    app: &App,
    group: &Group,
    targets: &Targets,
    back: Option<&str>,
    look: &str,
) -> Markup {
    let label = &group.label;
    let page = href(label.id);
    let finished = if group.is_mine() && label.is_open() {
        group.finished()
    } else {
        0
    };
    html! {
        (copy_button("Copy for Slack", None, look))
        @if finished > 0 {
            form method="post" action={ (page) "/clear-finished" } data-in-place {
                (csrf_field(app))
                @if let Some(back) = back { input type="hidden" name="back" value=(back); }
                button.gclear.(look) type="submit"
                    title="Takes every merged or closed PR out of the group" {
                    "Clear merged & closed " (finished) (row_key("X"))
                }
            }
        }
        @if let Some(review_left) = &targets.review_left {
            a.(look) href=(review_left) data-dialog {
                "Review all left " (targets.left) (row_key("R"))
            }
        }
        @if let Some(paste) = &targets.paste {
            a.(look) href=(paste) data-dialog { "Paste into group" (row_key("b")) }
        }
        details.more {
            summary.(look) { "More" }
            div.menu {
                @if back.is_some() {
                    a.linkbtn href=(page) { "Open group" }
                }
                a.linkbtn href={ (page) "/rename" } data-dialog { "Rename" }
                @if label.is_open() {
                    a.linkbtn href={ (page) "/ungroup" } data-dialog { "Ungroup" }
                }
                a.linkbtn href={ (page) "/delete" } data-dialog { "Delete" }
            }
        }
        (copy_source(app, group))
    }
}

/// What Copy for Slack reads of `group`.
fn copy_source(app: &App, group: &Group) -> Markup {
    html! {
        @if let Some(copy) = labels::slack_copy(app, group) { (copy_text(&copy)) }
        // Every PR is approved and hidden: the script says so by its name.
        @else { span.slack-none hidden { (group.label.name) } }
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

/// Copy for Slack, reading `words`; `named` is its accessible name when
/// they don't say enough, and `look` its class.
fn copy_button(words: &str, named: Option<&str>, look: &str) -> Markup {
    html! {
        button.(look) type="button" data-slack-copy hidden aria-label=[named] {
            (words) (row_key("C"))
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

/// The button the script folds a box by, as by h, l and Enter, and by a click
/// anywhere on its row but the actions.
fn fold_button(of: &str) -> Markup {
    html! { button.gfold type="button" aria-expanded="true" aria-label=(of) {} }
}

/// How many PRs a box has: the rows in it, of those the tab lists there.
fn row_count(shown: usize, listed: usize) -> Markup {
    html! {
        span.gcount {
            @if shown < listed { (shown) " of " }
            (plural(u32::try_from(listed).unwrap_or(u32::MAX), "PR", "PRs"))
        }
    }
}

/// A group's row, one line: its name, its bar, and how many PRs it has here;
/// then its actions, over the bar and the count.
fn row(app: &App, group: &Group, c: &Counts, in_tab: &InTab<'_>, back: &str) -> Markup {
    let label = &group.label;
    let id = label.id;
    let page = href(id);
    let mine = group.is_mine();
    let targets = Targets::of(group);
    html! {
        // No "yours" marker: the Your PRs tab says so. The script tells X's
        // meaning by data-mine.
        div.ib.grow data-row data-key={ "group:" (id) } data-href=(page) data-group=(id) data-copy
            data-mine[mine] data-paste=[&targets.paste] data-review-left=[&targets.review_left] {
            (fold_button(&format!("PRs of {}", label.name)))
            span.t {
                (tick(&label.name))
                // A link for a new tab, and without the script.
                a href=(page) title=(label.name) { (label.name) }
            }
            span.gbar { (bar(label.kind, c, &format!("gbar-{id}"), &about(label, c))) }
            (row_count(in_tab.rows.len(), in_tab.listed))
            span.a { (actions(app, group, &targets, Some(back), "linkbtn")) }
        }
    }
}

/// What a group's row leaves to its bar's popover: where it came from, and
/// how many of its PRs a refresh should poll and doesn't.
fn about(label: &Label, c: &Counts) -> Vec<String> {
    let mut lines = Vec::new();
    let source: Vec<String> = label
        .source
        .clone()
        .into_iter()
        .chain(dated(label))
        .collect();
    if !source.is_empty() {
        lines.push(source.join(" · "));
    }
    if c.also_not_polled > 0 {
        let more = if c.not_polled > 0 { " more" } else { "" };
        lines.push(format!("{}{more} not polled", c.also_not_polled));
    }
    lines
}

/// The popover the bar opens, `id` its own: each state with PRs in it, by
/// its swatch, then the group's sentence and the lines of `about`.
fn counts_pop(kind: LabelKind, c: &Counts, id: &str, about: &[String]) -> Markup {
    html! {
        span.pop role="tooltip" id=(id) {
            table {
                @for segment in segments(kind) {
                    @let n = (segment.count)(c);
                    @if n > 0 {
                        tr {
                            td { (swatch(segment)) }
                            td { b { (n) } " " (segment.word) }
                        }
                    }
                }
            }
            p.lb-sentence { (c.sentence(kind)) }
            @for line in about { p.lb-about { (line) } }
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

/// How wide one PR is in a bar's own units, so that a gap can be a whole
/// number of them.
const PR_UNITS: u32 = 100;

/// How many insets would fill a bar.
const INSETS: u32 = 224;

/// The bar: one segment per state with members, as wide as they are many.
/// An SVG, since the page's CSP allows no inline `style` to size a flex
/// item; every number in it is an integer. Hovered or focused, as by Tab or
/// `d` on the selected row, it shows the counts' popover, `id`, which ends
/// with the lines of `about` and describes it to a screen reader; the
/// picture's own `aria-label` has every count, zeroes too.
pub(crate) fn bar(kind: LabelKind, c: &Counts, id: &str, about: &[String]) -> Markup {
    let total: u32 = segments(kind).iter().map(|s| (s.count)(c)).sum();
    // How far a part stands in from each end, so the gap between two is twice
    // it: a pixel or so at the widths bars have, and never most of a single
    // PR's part.
    let inset = (total * PR_UNITS).div_ceil(INSETS).min(PR_UNITS / 4);
    let mut at = 0;
    let mut rects = Vec::new();
    for segment in segments(kind) {
        let n = (segment.count)(c);
        if n > 0 {
            // An outline is drawn half outside its edge, so it stands in.
            let (y, height) = if segment.is_filled() { (0, 10) } else { (1, 8) };
            rects.push((
                segment.class,
                at + inset,
                n * PR_UNITS - 2 * inset,
                y,
                height,
            ));
            at += n * PR_UNITS;
        }
    }
    html! {
        span.lbb tabindex="0" role="group" aria-label="What the bar counts" aria-describedby=(id) {
            span.lb-bar role="img" aria-label=(bar_label(kind, c)) {
                svg viewBox={ "0 0 " (at.max(1)) " 10" } preserveAspectRatio="none"
                    aria-hidden="true" focusable="false" {
                    @for (class, x, width, y, height) in rects {
                        rect.lb-bseg.(format!("lb-{class}")) x=(x) y=(y) width=(width) height=(height) {}
                    }
                }
            }
            // Its opener is described by it, so it isn't read twice.
            span aria-hidden="true" { (counts_pop(kind, c, id, about)) }
        }
    }
}

/// The bar, and beside it what each of its segments counts, in the bar's
/// order: the popover's rows, in reach without opening it. The bar's
/// `aria-label` says as much, so the key is hidden from a screen reader.
pub(crate) fn bar_with_key(kind: LabelKind, c: &Counts, id: &str) -> Markup {
    html! {
        span.barline {
            (bar(kind, c, id, &[]))
            span.lb-key aria-hidden="true" {
                @for segment in segments(kind) {
                    @let n = (segment.count)(c);
                    @if n > 0 {
                        span.lk.you[segment.asks()] {
                            (swatch(segment)) b { (n) } " " (segment.word)
                        }
                    }
                }
            }
        }
    }
}

fn swatch(segment: &Segment) -> Markup {
    html! { i.lb-sw.(format!("lb-{}", segment.class)) {} }
}

/// "pasted Dec 9", or of a group of your PRs, which nothing pasted,
/// "created Dec 9".
fn dated(label: &Label) -> Option<String> {
    let how = match label.kind {
        LabelKind::Review => "pasted",
        LabelKind::Mine => "created",
    };
    short_date(&label.created_at).map(|date| format!("{how} {date}"))
}

/// The page of every group, where the actions started from it come back to.
pub(crate) const LIST: &str = "/groups";

/// Where that page was, and the groups' own under it.
const OLD_LIST: &str = "/labels";

/// Its past groups.
const PAST: &str = "/groups#past";

/// The way back to the page of groups, if the `back` an action's link or
/// form carried is that, or its old address, which a page open since before
/// the move has. Nothing else is taken, so the redirect it makes never leaves
/// the page.
pub(crate) fn back_to_list(back: Option<&str>) -> Option<&'static str> {
    matches!(back, Some(LIST | OLD_LIST)).then_some(LIST)
}

/// `?closed=` as the list takes it, and what the query says just happened.
/// That only picks the words and the Undo offered; it changes nothing.
#[derive(Debug, Deserialize)]
struct ListQuery {
    closed: Option<String>,
    /// The group just ungrouped, which offers its Undo.
    ungrouped: Option<LabelId>,
    /// The group that Undo grouped again, with how many members were pinned
    /// and left over the cap.
    regrouped: Option<LabelId>,
    pinned: Option<u32>,
    over: Option<u32>,
}

/// The open groups of `labels`, by name, each with
/// what its bar and copy read of it, unless it has no PRs to read. One deleted
/// or closed since they were read is left out: the next refresh has it right.
fn load_open(app: &App, mut labels: Vec<Label>) -> Result<Vec<(Label, Option<Loaded>)>, Error> {
    labels.sort_by_cached_key(name_order);
    let mut open = Vec::with_capacity(labels.len());
    for label in labels {
        if label.members == 0 {
            open.push((label, None));
            continue;
        }
        match Group::load(app, label.id) {
            Ok(group) if group.label.is_open() => {
                let label = group.label.clone();
                let loaded = (!group.members.is_empty()).then(|| {
                    let c = counts(&group);
                    (group, c)
                });
                open.push((label, loaded));
            }
            Ok(_) | Err(Error::NotFound(_)) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(open)
}

/// A group's members and their counts.
type Loaded = (Group, Counts);

/// Every group, open, empty and past, as one table with each group's
/// actions. `?closed=1`, which was a page of the past ones, goes to them.
async fn list(
    State(app): State<Shared>,
    Query(query): Query<ListQuery>,
) -> Result<Response, Error> {
    match query.closed.as_deref() {
        None | Some("" | "0" | "false") => {}
        Some("1" | "true") => return Ok(Redirect::to(PAST).into_response()),
        Some(other) => {
            return Err(Error::BadRequest(format!(
                "closed is 1 or 0, not {other:?}"
            )));
        }
    }
    // The past ones only ever grow in number, so they're drawn from this one
    // read, with nothing of their members.
    let (open, past) = {
        let store = app.store();
        (
            store.labels(false).map_err(Error::internal)?,
            store.labels(true).map_err(Error::internal)?,
        )
    };
    let open = load_open(&app, open)?;
    let content = html! {
        h1 { "Groups" }
        (list_note(&app, &query)?)
        div #groups hx-get=(LIST) hx-trigger=(crate::live::TRIGGER) hx-select="#groups"
            hx-swap="outerHTML" {
            @if open.is_empty() { p.dim { "No group is open." } }
            @if !(open.is_empty() && past.is_empty()) { (table(&app, &open, &past)) }
        }
    };
    let crumbs = [html! { "Groups" }];
    Ok(page::layout_in(&app, Kind::Groups, "Groups", &crumbs, &content).into_response())
}

/// The line over the table for an Ungroup or its Undo that came back to it.
fn list_note(app: &App, query: &ListQuery) -> Result<Markup, Error> {
    let find = |id: Option<LabelId>| match id {
        Some(id) => app.store().label(id).map_err(Error::internal),
        None => Ok(None),
    };
    let ungrouped = find(query.ungrouped)?.filter(|label| labels::can_regroup(app, label));
    let regrouped = find(query.regrouped)?.filter(Label::is_open);
    Ok(html! {
        @if let Some(label) = &ungrouped { (labels::ungrouped_line(app, label, Some(LIST))) }
        @if let Some(label) = &regrouped {
            div.note.lb-note role="status" {
                "Grouped " (label.name) " again. "
                (labels::polled_again(label.kind, query.pinned.unwrap_or(0), query.over.unwrap_or(0)))
            }
        }
    })
}

/// The table's column heads.
const COLUMNS: [(&str, &str); 12] = [
    ("Group", "gname"),
    ("Kind", "gkind"),
    ("PRs", "gnum"),
    ("Source", "gsource"),
    ("Date", "gdate"),
    ("Ended", "gended"),
    ("Progress", "gprogress"),
    ("Copy for Slack", "gcopy"),
    ("Paste into group", "gpaste"),
    ("Rename", "grename"),
    ("Ungroup", "gungroup"),
    ("Delete", "gdelete"),
];

/// The open groups, then the empty and the `past` under headings of their
/// own, in one table, so their columns line up.
fn table(app: &App, open: &[(Label, Option<Loaded>)], past: &[Label]) -> Markup {
    let (empty, full): (Vec<_>, Vec<_>) = open.iter().partition(|(label, _)| is_empty(label));
    html! {
        div.gtable-wrap {
            table.gtable {
                thead {
                    tr { @for (words, class) in COLUMNS { th.(class) scope="col" { (words) } } }
                }
                @if !full.is_empty() {
                    tbody {
                        @for (label, loaded) in &full { (table_row(app, label, loaded.as_ref())) }
                    }
                }
                @if !empty.is_empty() {
                    tbody {
                        (section_head("Empty", "Groups of your PRs with none in them. Each comes back to the index with the next PR you add."))
                        @for (label, _) in &empty { (table_row(app, label, None)) }
                    }
                }
                @if !past.is_empty() {
                    tbody #past {
                        (section_head("Finished & ungrouped", "Kept as history, the latest first."))
                        @for label in past { (table_row(app, label, None)) }
                    }
                }
            }
        }
    }
}

/// The heading of a part of the table, and what's in it.
fn section_head(name: &str, what: &str) -> Markup {
    html! {
        tr.gsection {
            th scope="rowgroup" colspan=(COLUMNS.len()) { span { b { (name) } " " (what) } }
        }
    }
}

/// A group's row: a cell for each column, empty where the column has
/// nothing to say of it or its action doesn't apply. The keys act on the
/// selected one, as on an index row. An open group is `loaded` if it has
/// PRs; a past one never is, so its Copy for Slack has the script read the
/// text from the group's page.
fn table_row(app: &App, label: &Label, loaded: Option<&Loaded>) -> Markup {
    let id = label.id;
    let page = href(id);
    let name = &label.name;
    let paste = paste_href(label);
    let elsewhere = !label.is_open() && label.members > 0;
    let ended = ended(label);
    html! {
        tr data-row data-key={ "group:" (id) } data-href=(page) data-group=(id)
            data-copy[loaded.is_some() || elsewhere] data-copy-from=[elsewhere.then_some(&page)]
            data-paste=[&paste] {
            td.gname {
                div.gn {
                    a.lb-name href=(page) title=(name) { (name) }
                    " " (for_you(loaded.map_or(0, |(group, _)| group.needs_you())))
                }
            }
            td {
                @match label.kind {
                    LabelKind::Mine => { span.lb-kind title="A group of your own PRs" { "yours" } }
                    LabelKind::Review => { "review" }
                }
            }
            td.gnum { (label.members) }
            td.gsource title=[&label.source] { @if let Some(source) = &label.source { (source) } }
            td { @if let Some(dated) = dated(label) { (dated) } }
            td title=[ended.as_ref().map(|(_, why)| why)] {
                @if let Some((ended, _)) = &ended { (ended) }
            }
            td.gprogress {
                @if let Some((_, c)) = loaded {
                    div.gbar {
                        (bar(label.kind, c, &format!("gbar-{id}"), &[]))
                    }
                }
            }
            td.a.gcopy {
                @if loaded.is_some() || elsewhere {
                    (copy_button("Copy", Some(&format!("Copy {name} for Slack")), "linkbtn"))
                }
                @if let Some((group, _)) = loaded { (copy_source(app, group)) }
            }
            td.a {
                @if let Some(paste) = &paste {
                    a.linkbtn href=(paste) data-dialog aria-label={ "Paste into group " (name) } {
                        "Paste" (row_key("b"))
                    }
                }
            }
            td.a { (card_link(&page, "rename", "Rename", name)) }
            td.a {
                @if label.is_open() { (card_link(&page, "ungroup", "Ungroup", name)) }
            }
            td.a { (card_link(&page, "delete", "Delete", name)) }
        }
    }
}

/// The link to a card of the group page's More menu, for the group `name`
/// at `page`, coming back to the table.
fn card_link(page: &str, action: &str, word: &str, name: &str) -> Markup {
    let back = serde_urlencoded::to_string([("back", LIST)]).unwrap_or_default();
    html! {
        a.linkbtn href={ (page) "/" (action) "?" (back) } data-dialog
            aria-label={ (word) " " (name) } { (word) }
    }
}

/// How and when a past group ended, and that in full.
fn ended(label: &Label) -> Option<(String, &'static str)> {
    let date = label.closed_at.as_deref().and_then(short_date)?;
    Some(match label.closed_why {
        Some(ClosedWhy::Done) => (format!("finished {date}"), "Every PR settled"),
        _ => (format!("ungrouped {date}"), "Ungrouped by you"),
    })
}
