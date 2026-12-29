//! The page frame every dashboard page shares, and bits pages have in
//! common.

use axum::http::StatusCode;
use maud::{DOCTYPE, Markup, html};
use sanic_core::{
    label::clean_title,
    pr::PrKey,
    state::{Approval, Checks, PrState, Urgency},
};
use serde_json::json;

use crate::{
    App,
    guard::{TOKEN_FIELD, TOKEN_HEADER},
};

/// Which page it is, for the keyboard script and the top bar's counts.
#[derive(Debug, Clone, Copy)]
pub enum Kind {
    /// The index, and whether it shows archived PRs: only then does the top
    /// bar count their pending drafts. `pending` is those of the rows a
    /// filter leaves, while one is in use.
    Index {
        archived: bool,
        pending: Option<u32>,
    },
    Pr,
    Queue,
    /// A group's page, and whether it's a group of your own PRs, which
    /// has no Review all left.
    Label {
        mine: bool,
    },
    /// The table of every group.
    Groups,
    Confirm,
    Other,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Index { .. } => "index",
            Self::Pr => "pr",
            Self::Queue => "queue",
            Self::Label { .. } => "label",
            Self::Groups => "groups",
            Self::Confirm => "confirm",
            Self::Other => "other",
        }
    }
}

/// A headed set of keys for the help overlay, and what each does. The same
/// as the TUI's where the TUI has the key.
struct Group {
    name: &'static str,
    keys: &'static [(&'static str, &'static str)],
}

/// The help's two columns of groups: getting around, then doing things.
struct Columns {
    around: &'static [&'static Group],
    doing: &'static [&'static Group],
}

const EVERYWHERE: Group = Group {
    name: "Everywhere",
    keys: &[
        ("?, Esc", "show, close this help"),
        ("q", "back to the index"),
        ("Q", "the run queue"),
        (
            "/",
            "review any PR: a URL or owner/repo#N, from the top bar",
        ),
        ("b", "paste a batch of PRs from Slack"),
        ("F", "refresh now: sync with GitHub"),
    ],
};

/// A confirm page takes only these of [`EVERYWHERE`]'s keys: its `q`
/// cancels, as [`IN_DIALOG`] says.
const EVERYWHERE_ON_CONFIRM: Group = Group {
    name: "Everywhere",
    keys: &[
        ("?, Esc", "show, close this help"),
        (
            "/",
            "review any PR: a URL or owner/repo#N, from the top bar",
        ),
        ("b", "paste a batch of PRs from Slack"),
    ],
};

const MOVE_IN_LIST: Group = Group {
    name: "Move",
    keys: &[
        ("j/k, Down/Up", "next, previous row"),
        ("g/G, Home/End", "first, last row"),
        ("Enter", "open the selected PR"),
    ],
};

const MOVE_ON_INDEX: Group = Group {
    name: "Move",
    keys: &[
        ("j/k, Down/Up", "next, previous row"),
        ("g/G, Home/End", "first, last row"),
        ("Enter", "open the selected PR"),
        ("Tab, Shift-Tab", "next, previous tab"),
        ("Esc", "clear the selection, when nothing else is open"),
    ],
};

/// A group page's [`MOVE_IN_LIST`], with Esc clearing the selection.
const MOVE_ON_GROUP: Group = Group {
    name: "Move",
    keys: &[
        ("j/k, Down/Up", "next, previous row"),
        ("g/G, Home/End", "first, last row"),
        ("Enter", "open the selected PR"),
        ("Esc", "clear the selection, when nothing else is open"),
    ],
};

/// The table of groups', with Esc as on a group's page.
const MOVE_ON_GROUPS: Group = Group {
    name: "Move",
    keys: &[
        ("j/k, Down/Up", "next, previous group"),
        ("g/G, Home/End", "first, last group"),
        ("Enter", "open the selected group"),
        ("Esc", "clear the selection, when nothing else is open"),
    ],
};

const MOVE_ON_PR: Group = Group {
    name: "Move",
    keys: &[
        ("j/k, Down/Up", "next, previous draft"),
        ("g/G, Home/End", "first, last draft"),
        ("t", "the PR's review threads"),
    ],
};

const VIEW_INDEX: Group = Group {
    name: "View",
    keys: &[
        (
            "z",
            "fold or unfold the selected PR's group, or unfold the last folded",
        ),
        (
            "X",
            "show or hide archived PRs, unless a group of your PRs is selected",
        ),
        ("f", "the filter"),
    ],
};

const VIEW_PR: Group = Group {
    name: "View",
    keys: &[
        ("f", "the drafts, or the files changed with them"),
        ("s", "in the files changed: one column, or old beside new"),
    ],
};

const SELECTED: Group = Group {
    name: "The selected PR",
    keys: &[
        ("r", "review now (asks first)"),
        ("x", "archive or unarchive"),
        ("i", "skip PRs with titles like it"),
        ("c", "chat with the agent that reviewed it"),
        ("v", "who reviewed it; Esc closes"),
        (
            "d",
            "its review run and drafts; Enter opens or folds a .claude hold's warning; Esc closes",
        ),
        (
            "+",
            "its group menu: add it, and its stack, to a group of its kind, or remove it from its own; Enter adds, Esc closes",
        ),
    ],
};

/// An index group row's keys.
const SELECTED_GROUP: Group = Group {
    name: "The selected group",
    keys: &[
        ("Enter", "fold or unfold it, as a click on it does"),
        (
            "h/l, Left/Right",
            "fold, unfold it; on one of its PRs, h folds it",
        ),
        ("d", "what its bar counts; Esc closes"),
        ("C", "Copy for Slack, with the ticked groups"),
        ("t/T", "tick it to copy with others, untick all"),
        ("R", "a review group: Review all left (always asks first)"),
        ("X", "a group of your PRs: Clear merged & closed"),
        ("b", "paste a batch into it"),
    ],
};

/// The keys of a row of the table of groups.
const SELECTED_IN_GROUPS: Group = Group {
    name: "The selected group",
    keys: &[
        ("d", "what its bar counts, while it's open; Esc closes"),
        ("C", "Copy for Slack"),
        ("b", "paste a batch into it, while it's open"),
    ],
};

/// A group page's rows take only these of [`SELECTED`]'s keys: they have no
/// `i` or `c`.
const SELECTED_IN_GROUP: Group = Group {
    name: "The selected PR",
    keys: &[
        ("r", "review now (asks first)"),
        ("x", "archive or unarchive"),
        ("v", "who reviewed it; Esc closes"),
        ("d", "its review run and drafts; Esc closes"),
    ],
};

const THIS_PR: Group = Group {
    name: "This PR",
    keys: &[
        ("r", "review now (asks first)"),
        ("x", "archive or unarchive"),
        ("i", "skip PRs with titles like it"),
        ("c", "chat with the agent that reviewed it"),
    ],
};

const MINE_GROUP_ACTIONS: Group = Group {
    name: "This page's actions",
    keys: &[
        ("C", "Copy for Slack"),
        ("X", "Clear merged & closed"),
        ("b", "paste a batch into this group, while it's open"),
    ],
};

const GROUP_ACTIONS: Group = Group {
    name: "This page's actions",
    keys: &[
        ("R", "Review all left (always asks first)"),
        ("C", "Copy for Slack"),
        ("b", "paste a batch into this group, while it's open"),
    ],
};

const QUEUE_ACTIONS: Group = Group {
    name: "This page's actions",
    keys: &[
        ("K/J", "move the selected queued run up, down"),
        ("c", "cancel the selected run (asks first)"),
        (
            "S",
            "drop reviews of closed, reviewed or no-longer-yours PRs (asks first)",
        ),
    ],
};

const DRAFT_ACTIONS: Group = Group {
    name: "This page's actions",
    keys: &[
        ("Enter, e", "edit the selected draft; Esc leaves it"),
        ("y/n/u", "accept, reject, undo the selected draft"),
        ("Y", "accept every pending draft"),
        ("a", "revise the selected draft with the agent"),
        ("p", "preview and submit"),
    ],
};

/// Paste a batch's and confirm cards' keys, which open over any page, or
/// are the page on a confirm page.
const IN_DIALOG: Group = Group {
    name: "In a dialog",
    keys: &[
        (
            "Ctrl/Cmd-Enter",
            "paste box: preview; preview: add the PRs and queue their reviews",
        ),
        ("Esc", "paste box: close, dropping the text"),
        ("y", "confirm"),
        ("Esc, q, n", "cancel; on a result, Esc goes back"),
    ],
};

/// The groups of keys that work on a `kind` of page.
fn columns(kind: Kind) -> Columns {
    let (around, doing): (&[&Group], &[&Group]) = match kind {
        Kind::Index { .. } => (
            &[&EVERYWHERE, &MOVE_ON_INDEX, &VIEW_INDEX],
            &[&SELECTED, &SELECTED_GROUP, &IN_DIALOG],
        ),
        Kind::Label { mine: false } => (
            &[&EVERYWHERE, &MOVE_ON_GROUP],
            &[&SELECTED_IN_GROUP, &GROUP_ACTIONS, &IN_DIALOG],
        ),
        Kind::Label { mine: true } => (
            &[&EVERYWHERE, &MOVE_ON_GROUP],
            &[&SELECTED_IN_GROUP, &MINE_GROUP_ACTIONS, &IN_DIALOG],
        ),
        Kind::Groups => (
            &[&EVERYWHERE, &MOVE_ON_GROUPS],
            &[&SELECTED_IN_GROUPS, &IN_DIALOG],
        ),
        Kind::Pr => (
            &[&EVERYWHERE, &MOVE_ON_PR, &VIEW_PR],
            &[&THIS_PR, &DRAFT_ACTIONS, &IN_DIALOG],
        ),
        Kind::Queue => (&[&EVERYWHERE, &MOVE_IN_LIST], &[&QUEUE_ACTIONS, &IN_DIALOG]),
        Kind::Confirm => (&[&EVERYWHERE_ON_CONFIRM], &[&IN_DIALOG]),
        Kind::Other => (&[&EVERYWHERE], &[&IN_DIALOG]),
    };
    Columns { around, doing }
}

pub fn layout(app: &App, kind: Kind, title: &str, content: &Markup) -> Markup {
    layout_in(app, kind, title, &[], content)
}

/// [`layout`], with where the page is (e.g. the PR it's about) in the top
/// bar after the home link.
pub fn layout_in(
    app: &App,
    kind: Kind,
    title: &str,
    crumbs: &[Markup],
    content: &Markup,
) -> Markup {
    let headers = json!({ TOKEN_HEADER: app.csrf.token() }).to_string();
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                // htmx's indicator styles would need an inline style the CSP
                // forbids; eval stays off since nothing needs it. Settling
                // leaves `style` alone: htmx would copy it with
                // setAttribute, which the CSP blocks.
                meta name="htmx-config"
                    content=r#"{"includeIndicatorStyles":false,"allowEval":false,"allowScriptTags":false,"attributesToSettle":["class","width","height"]}"#;
                title { (clean_title(title)) " · sanic-review" }
                (icon_and_style())
                // The files view's highlighting, and Markdown's code blocks.
                link rel="stylesheet" href="/assets/syntax.css";
                script src="/assets/htmx.min.js" defer {}
                script src="/assets/app.js" defer {}
            }
            body data-page=(kind.as_str()) hx-headers=(headers) data-change=[crate::live::page_token()] {
                header.topbar {
                    a.home href="/" { "sanic-review" }
                    @for crumb in crumbs { span.crumb { "/ " (crumb) } }
                    (review_any(app))
                    (paste_button())
                    (crate::sync::refresh_now(app))
                    @if let Kind::Index { archived, pending } = kind {
                        (counts(app, archived, pending))
                    } @else {
                        (counts(app, false, None))
                    }
                }
                main { (content) }
                (help(app, kind))
                // Where a confirm card opens over the page; see `card`.
                div #dialog .overlay hidden { div.popup.dialog role="dialog" aria-modal="true" {} }
                div #notice hidden {}
            }
        }
    }
}

/// The top bar's Review any PR form: a plain POST to `/review-any`, which
/// parses and checks the text; the page's script only sends it in place.
/// It sits outside `#counts`, so the index's refresh can't wipe what's typed.
/// Adding a PR queues its review, as a request would. While manual reviews
/// hold any profile's reviews it has two buttons: Add, first so Enter in
/// the field presses it, and Add and review now, which also starts the
/// review by hand. Add's title says the config's rules decide whether its
/// review starts: the PR's profile and author may not be held. Otherwise one, Review now: nothing holds the review it
/// queues, which runs once its head's `.claude` check passes.
fn review_any(app: &App) -> Markup {
    let held = app.manual_reviews().holds_any();
    html! {
        form #review-any method="post" action="/review-any" data-in-place
            data-working="Looking up the PR…" {
            (csrf_field(app))
            label.vh for="review-any-pr" { "Review any PR" }
            span.field {
                svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"
                    fill="none" stroke="currentColor" stroke-width="1.5" {
                    circle cx="5" cy="4" r="2" {}
                    circle cx="5" cy="12" r="2" {}
                    circle cx="11" cy="12" r="2" {}
                    path d="M5 6v4M11 10V7c0-1.5-1-2.5-2.5-2.5H7" {}
                }
                input #review-any-pr type="text" name="pr" required maxlength="512"
                    autocomplete="off" spellcheck="false"
                    placeholder="Review any PR: URL or owner/repo#123";
                span aria-hidden="true" { (keycap("/")) }
            }
            @if held {
                button.btn type="submit"
                    title="Adds the PR; your review rules decide whether a review starts" {
                    "Add"
                }
                button.btn.primary type="submit" name="start" value="true" {
                    "Add and review now"
                }
            } @else {
                button.btn.primary type="submit" { "Review now" }
            }
        }
    }
}

/// The top bar's Paste a batch button: a link to the paste page, which the
/// page's script opens over the page instead.
fn paste_button() -> Markup {
    html! {
        a.btn.paste #paste-batch href="/intake" data-dialog { "Paste a batch" (keycap("b")) }
    }
}

/// The icon and stylesheet every page's `head` links.
pub fn icon_and_style() -> Markup {
    html! {
        link rel="icon" type="image/svg+xml" href="/assets/favicon.svg";
        link rel="stylesheet" href="/assets/style.css";
    }
}

/// The top bar's counts, those of the TUI's status line in words, and the
/// keys hint: the runs running and queued, then the pending drafts. Only
/// queued runs that start by themselves count; held ones
/// ([`sanic_store::Store::run_counts`]) aren't shown. Hovering or
/// focusing the runs opens their details: where syncing stands, the manual
/// reviews badge, the counts in words and the queue. A sync status that's
/// trouble also shows beside the counts.
///
/// The pending drafts are those of the PRs the index lists, archived ones
/// only `with_archived`, as the index shows them; with `filtered`, the
/// filter's share of them is shown as `N of M`. The index refreshes it
/// with its lists. Counts the store can't read are left out, and logged,
/// rather than failing the page they head.
pub fn counts(app: &App, with_archived: bool, filtered: Option<u32>) -> Markup {
    let since = crate::index::since(app);
    let skips = app.skips.borrow().clone();
    let manual = app.manual_reviews();
    let counts = {
        let store = app.store();
        store
            .run_counts(|profile, author| manual.holds(profile, author))
            .and_then(|runs| {
                let pending = store.listed_pending_drafts(
                    &app.me,
                    since.as_deref(),
                    with_archived,
                    &skips,
                )?;
                Ok((runs, pending))
            })
    }
    .inspect_err(|err| tracing::warn!("reading the run counts failed: {err:?}"))
    .ok();
    html! {
        span.counts #counts {
            span.aip #ai-status {
                a.ai #ai-link href="/queue" aria-describedby="ai-pop" {
                    @if let Some((c, _)) = counts {
                        b { (c.running) } " running " b { (c.queued) } " queued"
                    } @else {
                        "AI reviews"
                    }
                }
                span.pop role="tooltip" id="ai-pop" {
                    span.ph { "AI reviews" }
                    span.line { (crate::sync::status(app)) }
                    @if let Some(badge) = manual.badge() {
                        span.line { a.held #ai-manual href="/settings" { (badge) } }
                    }
                    @if let Some((c, _)) = counts {
                        span.line {
                            b { (c.queued) } " queued · " b { (c.running) } " running"
                        }
                    }
                    span.line { a #ai-queue href="/queue" { "the queue" } (keycap("Q")) }
                }
            }
            (crate::sync::trouble(app))
            @if let Some((_, pending)) = counts {
                " · "
                @if let Some(shown) = filtered {
                    b.cnt { (shown) } " of " b { (pending) }
                } @else {
                    b.cnt { (pending) }
                }
                " " (if filtered.is_none() && pending == 1 { "draft" } else { "drafts" }) " to decide"
            }
            " " span.muted-sep { "|" } " "
            a href="/settings" { "settings" } " · "
            (keycap("?")) " keys"
        }
    }
}

/// A key, as buttons and hints show it.
pub fn keycap(k: &str) -> Markup {
    html! { span.k { (k) } }
}

/// A list row action's key, after its word: the space before it goes with
/// it, since only the selected row shows it.
pub fn row_key(k: &str) -> Markup {
    html! { span.rk { " " (keycap(k)) } }
}

/// A draft card's button key, which only the selected draft shows; the
/// keycap's own margin sets it off from the word.
pub fn card_key(k: &str) -> Markup {
    html! { span.rk { (keycap(k)) } }
}

/// What the help overlay says of a key. The ones that ask first, as
/// `dashboard.confirm_local_actions` has them, say so only while it's on.
fn key_help(app: &App, keys: &str, what: &'static str) -> String {
    const ASKS: &str = " (asks first)";
    let Some(plain) = what.strip_suffix(ASKS) else {
        return what.to_owned();
    };
    if app.confirm_local_actions() {
        what.to_owned()
    } else if keys == "r" {
        // A PR with `.claude` changes keeps its warning card.
        format!("{plain} (asks first only for a PR with `.claude` changes)")
    } else {
        plain.to_owned()
    }
}

/// The help overlay: the keys of the groups that work on a `kind` of page,
/// getting around beside doing things. The popup takes the focus as it
/// opens, so it scrolls with the keys; its close button and a click outside
/// it close it, as Esc does.
fn help(app: &App, kind: Kind) -> Markup {
    let Columns { around, doing } = columns(kind);
    let column = |name: &str, groups: &[&Group]| {
        html! {
            div.help-col {
                h3 { (name) }
                @for group in groups {
                    section.keys {
                        h4 { (group.name) }
                        table {
                            @for (keys, what) in group.keys {
                                tr { th { kbd { (keys) } } td { (key_help(app, keys, what)) } }
                            }
                        }
                    }
                }
            }
        }
    };
    html! {
        div #help .overlay hidden {
            div.popup role="dialog" aria-modal="true" aria-labelledby="help-title" tabindex="-1" {
                div.help-head {
                    h2 #help-title { "Keys" }
                    button.help-close type="button" aria-label="Close help" data-close-help {
                        "×"
                    }
                }
                div.help-cols {
                    (column("Getting around", around))
                    (column("Doing things", doing))
                }
            }
        }
    }
}

/// What a confirm card's form says when it may be sent without the card:
/// `Some(notice)`, `notice` being what the card said that the page should
/// keep saying afterwards, when `dashboard.confirm_local_actions` is off.
/// Only for actions that change nothing but sanic-review's own state.
pub fn direct(app: &App, notice: impl FnOnce() -> String) -> Option<String> {
    (!app.confirm_local_actions()).then(notice)
}

/// A confirm card's form: a POST of `action` with the CSRF token and
/// `fields`. With `direct`, the page's script posts it itself when a click
/// or key on the dashboard opened the card (never when the card is a page of
/// its own), and shows `direct`'s text, if any, afterwards. Without the
/// script, the card is its own page, which asks as ever.
pub fn confirm_form(app: &App, action: &str, direct: Option<&str>, fields: &Markup) -> Markup {
    html! {
        form #confirm method="post" action=(action) data-in-place
            data-direct[direct.is_some()]
            data-notice=[direct.filter(|notice| !notice.is_empty())] {
            (csrf_field(app))
            (fields)
        }
    }
}

/// The hidden field plain forms carry the CSRF token in.
pub fn csrf_field(app: &App) -> Markup {
    html! { input type="hidden" name=(TOKEN_FIELD) value=(app.csrf.token()); }
}

/// A PR's github.com URL, as a link.
pub fn github_link(key: &PrKey) -> Markup {
    let url = key.url();
    html! { a.gh href=(url) { (url) } }
}

/// A PR as `owner/name#N ↗`, linking to it on github.com; the whole URL is
/// on hover.
pub fn pr_ref(key: &PrKey) -> Markup {
    let url = key.url();
    html! { a.ref href=(url) title=(url) { (key) " ↗" } }
}

/// A failure's short answer, whose heading and `pre.error` the page's
/// script puts in a notice; see [`crate::errors`] for the page a browser
/// shows. It needs nothing from the app, so it works whatever failed.
pub fn error(status: StatusCode, message: &str) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                title { (status.as_str()) " · sanic-review" }
                (icon_and_style())
            }
            body {
                header.top { a.home href="/" { "sanic-review" } }
                main {
                    h1 { (status.canonical_reason().unwrap_or("Error")) }
                    pre.error { (message) }
                    p { a href="/" { "Back to the index" } }
                }
            }
        }
    }
}

/// The first line of `text`, for errors shown in a list.
pub fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

/// `m:ss`, or `h:mm:ss` from an hour up, as the TUI shows countdowns.
pub fn countdown(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// A pending draft count; blank when there are none.
pub fn drafts(n: u32) -> String {
    match n {
        0 => String::new(),
        1 => "1 draft".into(),
        n => format!("{n} drafts"),
    }
}

/// Whether a link to `target`, a request's own path and query, stays on
/// the dashboard. Browsers read `//host` as another host, take `\` for `/`,
/// and drop tabs and line breaks before they look. A dot segment before a
/// `//`, as in `/.//host`, doesn't matter: they've settled on the host by
/// the time they resolve it.
pub fn stays_here(target: &str) -> bool {
    target
        .strip_prefix('/')
        .is_some_and(|rest| !rest.starts_with(['/', '\\']))
        && !target.contains(|c: char| c.is_ascii_control())
}

/// What a page another site sent you to shows instead: a link to it, with
/// no keys and no forms. An address that would lead off the dashboard is
/// the other site's choice of where you go next, so the link is to the
/// index then, and the address isn't shown.
pub fn elsewhere(target: &str) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                title { "Continue · sanic-review" }
                (icon_and_style())
            }
            body {
                header.top { a.home href="/" { "sanic-review" } }
                main {
                    h1 { "Another site sent you here" }
                    p { "So nothing on this page acts until you open it yourself." }
                    @if stays_here(target) {
                        p { a href=(target) { "Continue to " code { (target) } } }
                    } @else {
                        p { a href="/" { "Continue to the index" } }
                    }
                }
            }
        }
    }
}

/// Where a PR stands, in full, styled by how much it asks of you: as the
/// TUI's state column, which has less room. An approval's checks are left
/// out: the header has them in their own colour, and failing ones would be
/// in the approval's here.
pub fn state_cell(state: PrState) -> Markup {
    let approval = match state.approval {
        Approval::Approved(_) => Approval::Approved(Checks::Other),
        other => other,
    };
    let status = PrState { approval, ..state }.status();
    html! { span.state.(urgency_class(state)) { (status) } }
}

fn urgency_class(state: PrState) -> &'static str {
    match state.urgency() {
        // With comments to answer, the words are theirs.
        Urgency::Act if state.unanswered == 0 && state.approval == Approval::ChangesRequested => {
            "changes"
        }
        Urgency::Act => "act",
        Urgency::Good if state.approval == Approval::Mergeable => "mergeable",
        Urgency::Good => "good",
        Urgency::Quiet => "quiet",
    }
}

/// How a [`card`] looks: asking, or saying how something went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ask,
    Done,
    Failed,
}

/// A confirm or result card: what kind of thing it is, the question (or
/// outcome), the PR it's about, anything more, what it costs, then its
/// buttons: `go` and a way back. The keyboard script also opens a confirm
/// page's card as a dialog over the page you asked from.
pub struct Card<'a> {
    pub kind: &'a str,
    pub heading: Markup,
    pub title: &'a str,
    pub meta: Markup,
    pub extra: Markup,
    pub cost: Option<Markup>,
    pub go: Markup,
    pub back: (&'a str, &'a str),
    /// Marks the back link as the way back to the list, which the script
    /// points at the group page the tab last showed, if any.
    pub back_to_list: bool,
    pub tone: Tone,
}

pub fn card(card: &Card<'_>) -> Markup {
    let (back, back_label) = card.back;
    html! {
        div.cf.ok[card.tone == Tone::Done].bad[card.tone == Tone::Failed] {
            p.kind { (card.kind) }
            h1 { (card.heading) }
            div.who {
                div.t { (clean_title(card.title)) }
                div.m { (card.meta) }
                (card.extra)
            }
            @if let Some(cost) = &card.cost { p.cost { (cost) } }
            div.btns {
                (card.go)
                a.btn #cancel href=(back) data-list[card.back_to_list] { (back_label) (keycap("Esc")) }
            }
        }
    }
}

/// `content` in an element `id` that, given `from`, rereads itself from
/// there as things change (see [`crate::live`]), as a page waiting on a
/// fetch does, taking the
/// element `oob` along when given.
pub fn rereading(id: &str, from: Option<&str>, oob: Option<&str>, content: &Markup) -> Markup {
    let on = from.is_some();
    let select = format!("#{id}");
    html! {
        div id=(id) hx-get=[from] hx-trigger=[on.then_some(crate::live::TRIGGER)]
            hx-select=[on.then_some(&select)] hx-select-oob=[oob.filter(|_| on)]
            hx-swap=[on.then_some("outerHTML")] {
            (content)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_path_on_the_dashboard_stays_here() {
        for target in [
            "/",
            "/pr/org/repo/7?run=1",
            "/?q=//evil.example",
            "/a//b",
            "/%2Fevil.example",
            "/%5Cevil.example",
            "/.//evil.example",
        ] {
            assert!(stays_here(target), "{target}");
        }
        for target in [
            "//evil.example",
            "///evil.example",
            "/\\evil.example",
            "\\/evil.example",
            "/\t/evil.example",
            "/\n\\evil.example",
            "https://evil.example",
            "evil.example",
            "",
        ] {
            assert!(!stays_here(target), "{target:?}");
        }
    }
}
