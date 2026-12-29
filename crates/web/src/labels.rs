//! The group page: a label's PRs by repo and stack, how far along they are,
//! and what to do with them, including Review all left. A group of your own
//! PRs shows their reviewers' decisions instead, with Clear merged & closed
//! in place of Review all left. Everything here writes only the store, or
//! asks `serve` to queue or start a local run; it never reaches GitHub.

use std::collections::HashSet;

use axum::{
    Form, Router,
    extract::{Path, Query, State},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use maud::{Markup, html};
use sanic_core::{
    label::{LabelName, clean_title, visible_text},
    pr::{ClosedAs, PrKey, is_login},
    repo::RepoName,
    reviewers::Stance,
    stack::{Stack, StackPlace, Stackable, arrange},
    start::ReviewNow,
    state::Approval,
    status::{MineFacts, Standing, Status},
};
use sanic_store::{
    ClosedWhy, Label, LabelId, LabelKind, LabelPin, MAX_LABEL_PINNED, MAX_MINE_PINNED, Member,
    MemberRow, MyPr, Progress, Removal, Renamed, Restored, StackRow, is_approved, progress,
};
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, PrPath, Shared,
    cells::plural,
    groups::{self, LIST, back_to_list},
    index::{
        Overview, archive_form_in_group, closed_cells, my_cells, needs_you, owed_cells, owed_now,
    },
    page::{self, Card, Kind, Tone, csrf_field, keycap, pr_ref, row_key},
    pr_href,
    review_now::{COST, RESUME},
    row_groups::{self, BackForm, Offer, Taken},
    slack::{self, Block, CopyState, Line},
};

/// The most keys a Review all left post carries: far more than a group's
/// cap of PRs, so a bigger one is a made-up request.
const MOST_KEYS: usize = 200;

/// The group page's routes.
pub(crate) fn routes() -> Router<Shared> {
    Router::new()
        .route("/labels/{id}", get(page))
        .route("/labels/{id}/rename", get(rename_card_page).post(rename))
        .route("/labels/{id}/ungroup", get(ungroup_card_page).post(ungroup))
        .route("/labels/{id}/ungroup/undo", post(undo_ungroup))
        .route("/labels/{id}/delete", get(delete_card_page).post(delete))
        .route(
            "/labels/{id}/review-left",
            get(review_left_card).post(start_left),
        )
        .route("/labels/{id}/clear-finished", post(clear_finished))
        .route("/labels/{id}/clear-finished/undo", post(unclear_finished))
        .route(
            "/labels/{id}/pr/{owner}/{name}/{number}/remove",
            post(remove),
        )
        .route(
            "/labels/{id}/pr/{owner}/{name}/{number}/restore",
            post(restore),
        )
        .route(
            "/labels/{id}/pr/{owner}/{name}/{number}/poll-again",
            post(poll_again),
        )
}

/// The group page of `label`.
#[must_use]
pub fn href(label: LabelId) -> String {
    format!("/labels/{label}")
}

/// A label's PR as the URLs name it.
#[derive(Debug, Deserialize)]
pub struct MemberPath {
    id: LabelId,
    owner: String,
    name: String,
    number: u32,
}

impl MemberPath {
    fn key(&self) -> Result<PrKey, Error> {
        PrPath {
            owner: self.owner.clone(),
            name: self.name.clone(),
            number: self.number,
        }
        .key()
    }
}

/// Everything the page and its cards read of one label.
pub(crate) struct Group {
    pub(crate) label: Label,
    /// In paste order.
    pub(crate) members: Vec<MemberRow>,
    pub(crate) overview: Overview,
    /// The members the poller polls, by a pin or because the lists have
    /// them: none while the group is closed, which pins nothing.
    polled: HashSet<PrKey>,
    /// Your PRs hides approved PRs, so the copy of a group of them does.
    hide_approved: bool,
}

impl Group {
    pub(crate) fn load(app: &App, id: LabelId) -> Result<Self, Error> {
        let (label, members, hide_approved) = {
            let store = app.store();
            let label = store
                .label(id)
                .map_err(Error::internal)?
                .ok_or_else(|| Error::NotFound(format!("there's no group {id}")))?;
            let members = store
                .label_members(id, &app.me, &app.ignore_authors())
                .map_err(Error::internal)?;
            let hide =
                label.kind == LabelKind::Mine && store.hide_approved().map_err(Error::internal)?;
            (label, members, hide)
        };
        let overview = Overview::load_label(app, &members).map_err(Error::internal)?;
        let polled = members
            .iter()
            .filter(|m| label.is_open() && m.closed_as.is_none())
            .map(|m| m.member.key())
            .filter(|key| !overview.not_polled.contains(key))
            .cloned()
            .collect();
        Ok(Self {
            label,
            members,
            overview,
            polled,
            hide_approved,
        })
    }

    fn progress(&self, member: &MemberRow) -> Progress {
        progress(
            member,
            &self.overview.manual,
            self.overview.waiting.contains_key(member.member.key()),
        )
    }

    /// Whether it's a group of your own PRs.
    pub(crate) fn is_mine(&self) -> bool {
        self.label.kind == LabelKind::Mine
    }

    /// Whether nothing polls the member and nothing says it ended, so what
    /// GitHub said of it may no longer hold: in an ungrouped group too.
    fn stale(&self, member: &MemberRow) -> bool {
        self.overview.not_polled.contains(member.member.key())
    }

    /// Whether a refresh should be polling the member, and isn't: it's open,
    /// of the group's kind and not archived, in a label that's open, with
    /// no pin.
    pub(crate) fn not_polled(&self, member: &MemberRow) -> bool {
        let of_kind = match member.member {
            Member::Owed(_) => !self.is_mine(),
            Member::Mine(_) => self.is_mine(),
        };
        self.label.is_open() && !member.archived && of_kind && self.stale(member)
    }

    /// The cap on the pins of a group of this kind.
    fn cap(&self) -> u32 {
        cap(self.label.kind)
    }

    /// How many members a refresh last found merged, closed or gone: what
    /// Clear merged & closed takes out.
    pub(crate) fn finished(&self) -> usize {
        self.members
            .iter()
            .filter(|m| m.closed_as.is_some())
            .count()
    }

    /// The members as the page, the index and the copy show them: repos in
    /// the order their first PR joined, and in each its stacks top first.
    /// A group of reviews keeps paste order, its loose PRs after its
    /// stacks; a group of your PRs has the open work first and the latest
    /// of it on top, a loose PR among the stacks.
    pub(crate) fn arranged(&self) -> Vec<(RepoName, Vec<Stack<MemberRow>>)> {
        arrange(self.members.clone())
            .into_iter()
            .map(|repo| {
                let name = repo.repo.clone();
                let stacks = if self.is_mine() {
                    repo.by_work(|m| m.closed_as.is_some(), |m| m.updated_at.as_deref())
                } else {
                    repo.in_order()
                };
                (name, stacks)
            })
            .collect()
    }

    /// Whether the copy leaves `member` out: an open, approved PR of yours
    /// while Your PRs hides those. One that isn't polled may not be approved
    /// any more.
    pub(crate) fn left_out(&self, member: &MemberRow) -> bool {
        self.hide_approved
            && member.closed_as.is_none()
            && !self.stale(member)
            && matches!(&member.member, Member::Mine(pr) if is_approved(pr))
    }

    /// The members one after another, in [`Group::arranged`]'s order.
    pub(crate) fn in_order(&self) -> Vec<MemberRow> {
        self.arranged()
            .into_iter()
            .flat_map(|(_, stacks)| stacks)
            .flat_map(|stack| stack.members)
            .collect()
    }

    /// How many of its PRs need you, the ones whose titles are bold.
    pub(crate) fn needs_you(&self) -> usize {
        self.members
            .iter()
            .filter(|m| needs_you(m, &self.overview))
            .count()
    }

    /// How many PRs Review all left would start.
    pub(crate) fn left(&self) -> usize {
        review_left(&self.members, &self.overview, &self.polled)
            .0
            .len()
    }
}

/// The cap on the pins of a group of `kind`.
fn cap(kind: LabelKind) -> u32 {
    match kind {
        LabelKind::Mine => MAX_MINE_PINNED,
        LabelKind::Review => MAX_LABEL_PINNED,
    }
}

/// What the query says just happened. It only picks the words and the Undo
/// offered; it changes nothing.
#[derive(Debug, Default, Deserialize)]
pub struct Note {
    /// Review all left: how many it asked `serve` to start, and how many of
    /// those wait for their `.claude` check.
    started: Option<u32>,
    after: Option<u32>,
    /// A PR just removed.
    removed: Option<String>,
    /// A PR just put back.
    restored: Option<String>,
    /// Ungrouped by hand, which offers its Undo.
    ungrouped: Option<String>,
    /// Grouped again by that Undo, with how many members were pinned and
    /// left over the cap.
    regrouped: Option<u32>,
    over: Option<u32>,
    /// What Poll again did for `pr`: `pinned`, `over` or `none`.
    polled: Option<String>,
    pr: Option<String>,
    /// Clear merged & closed: how many it took out, or its Undo put back.
    cleared: Option<u32>,
    restored_all: Option<u32>,
    /// How many that Undo put back in other groups the same clear emptied.
    restored_elsewhere: Option<u32>,
}

pub async fn page(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
    Query(note): Query<Note>,
) -> Result<Markup, Error> {
    let group = Group::load(&app, id)?;
    let offer = offered(&app, &group, &note)?;
    let content = html! {
        (header(&app, &group))
        (note_line(&app, &group, &note, offer.as_ref()))
        (body(&app, &group))
    };
    Ok(page::layout_in(
        &app,
        Kind::Label {
            mine: group.is_mine(),
        },
        &group.label.name,
        &[
            html! { a href="/labels" { "Groups" } },
            html! { (group.label.name) },
        ],
        &content,
    ))
}

/// The label's month and day, e.g. `Dec 9`, from a time as the store writes
/// them.
pub(crate) fn short_date(at: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut parts = at.get(..10)?.split('-');
    let _year = parts.next()?;
    let month: usize = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    Some(format!("{} {day}", MONTHS.get(month.checked_sub(1)?)?))
}

/// The page's head: the name and how many need you, then the group row's actions,
/// whose keys work here, then the bar. A past group says how it ended.
fn header(app: &App, group: &Group) -> Markup {
    let label = &group.label;
    let c = counts(group);
    html! {
        div.lb-head {
            div.lb-title {
                // An id, so the refresh brings the name and how many need you.
                h1 #lb-name {
                    (label.name)
                    @if group.is_mine() { " " span.lb-kind title="A group of your own PRs" { "yours" } }
                    " " (groups::for_you(group.needs_you()))
                }
                @match (label.closed_at.as_deref().and_then(short_date), label.closed_why) {
                    (None, _) => {}
                    (Some(date), Some(ClosedWhy::Done)) => {
                        p.lb-meta { "Finished: every PR settled, " (date) }
                    }
                    (Some(date), _) => { p.lb-meta { "Ungrouped by you, " (date) } }
                }
            }
            (head_actions(app, group))
        }
        div #lb-state {
            (groups::bar_with_key(label.kind, &c, "lb-bar-pop"))
            @let left_out = group.members.iter().filter(|m| group.left_out(m)).count();
            @if left_out > 0 {
                p.lb-meta {
                    "Copy for Slack leaves out "
                    (plural(u32::try_from(left_out).unwrap_or(u32::MAX), "approved PR", "approved PRs"))
                    ": Your PRs hides them."
                }
            }
        }
    }
}

/// The page's actions, inside what the lists' refresh swaps, carrying what
/// the keys act on as an index group row does.
fn head_actions(app: &App, group: &Group) -> Markup {
    let targets = groups::Targets::of(group);
    html! {
        div #lb-acts .lb-buttons data-mine[group.is_mine()] data-paste=[&targets.paste]
            data-review-left=[&targets.review_left] {
            (groups::actions(app, group, &targets, None, "btn sm"))
        }
    }
}

/// The removal or clear whose Undo the group's page offers: what the
/// redirect says just happened, or in an emptied group, whose row is off
/// the index, the latest that can still go back, wherever it was sent from
/// and however you came to the page.
fn offered(app: &App, group: &Group, note: &Note) -> Result<Option<Offer>, Error> {
    let id = group.label.id;
    if group.is_mine() && group.label.is_open() && group.members.is_empty() {
        return row_groups::offer(app, id, &Taken::Any);
    }
    let removed = note
        .removed
        .as_deref()
        .and_then(|text| PrKey::parse_ref(text).ok());
    if let Some(key) = removed {
        return row_groups::offer(app, id, &Taken::Pr(&key));
    }
    if note.cleared.is_some_and(|n| n > 0) {
        return row_groups::offer(app, id, &Taken::Finished);
    }
    Ok(None)
}

/// The line under the header for what has just happened, with the Undo that
/// goes with it.
fn note_line(app: &App, group: &Group, note: &Note, offer: Option<&Offer>) -> Markup {
    let id = group.label.id;
    let parse = |text: &Option<String>| {
        text.as_deref()
            .and_then(|text| PrKey::parse_ref(text).ok())
            // Only a member's, so a made-up URL can't put words about any PR in the page.
            .filter(|key| group.members.iter().any(|m| m.member.key() == key))
    };
    let said: Option<Markup> = if let Some(n) = note.cleared.filter(|_| offer.is_none()) {
        Some(html! { "Cleared " (plural(n, "merged or closed PR", "merged or closed PRs")) "." })
    } else if let Some(n) = note.restored_all {
        Some(html! {
            "Put " (plural(n, "PR", "PRs")) " back in the group"
            @if let Some(others) = note.restored_elsewhere {
                ", and " (plural(others, "PR", "PRs")) " in the others it was cleared with"
            }
            "."
        })
    } else if let Some(started) = note.started {
        let after = note.after.unwrap_or(0).min(started);
        Some(html! {
            "Started " (plural(started, "review", "reviews")) "; "
            (after) " start after their .claude check."
        })
    } else if let Some(key) = parse(&note.restored) {
        Some(html! { "Put " (key) " back in the group." })
    } else if let Some(pinned) = note.regrouped {
        Some(html! {
            "Grouped again. " (polled_again(group.label.kind, pinned, note.over.unwrap_or(0)))
        })
    } else if let (Some(how), Some(key)) = (&note.polled, parse(&note.pr)) {
        Some(html! {
            @match how.as_str() {
                "pinned" => { "Polling " (key) " again: asked for a refresh now." }
                "over" => {
                    (key) " is over the " (group.cap())
                    "-PR group cap, so it isn't polled."
                }
                _ if group.is_mine() => {
                    (key) " can't be polled by this group: it's archived, not open, or in no open group."
                }
                _ => { (key) " can't be polled by this group: it's yours, archived or in no open group." }
            }
        })
    } else {
        None
    };
    let ungrouped = note.ungrouped.is_some() && can_regroup(app, &group.label);
    html! {
        @if let Some(said) = said {
            div.note.lb-note role="status" { (said) }
        }
        @if ungrouped { (ungrouped_line(app, &group.label, None)) }
        @if let Some(offer) = offer { (offer_line(app, id, offer)) }
    }
}

/// Whether Ungroup's Undo can group `label` again: only one it just did,
/// and only while it stays ungrouped.
pub(crate) fn can_regroup(app: &App, label: &Label) -> bool {
    !label.is_open() && app.ungrouped().contains(&label.id)
}

/// What Ungroup just did to `label`, with its Undo, which comes back to
/// `back`, if given, or else to the group's page.
pub(crate) fn ungrouped_line(app: &App, label: &Label, back: Option<&'static str>) -> Markup {
    html! {
        div.note.lb-note role="status" {
            "Ungrouped " (label.name) ": its PRs show as ungrouped rows now. "
            form method="post" action={ (href(label.id)) "/ungroup/undo" } data-in-place {
                (csrf_field(app))
                (back_field(back))
                button.btn type="submit" { "Undo" }
            }
        }
    }
}

/// What that Undo pinned of a group of `kind`, and left `over` its cap.
pub(crate) fn polled_again(kind: LabelKind, pinned: u32, over: u32) -> Markup {
    html! {
        (plural(pinned, "PR", "PRs")) " polled again"
        @if over > 0 {
            "; " (over) " over the " (cap(kind)) "-PR group cap aren't polled"
        }
        "."
    }
}

/// The hidden field that brings a form's action back to `back`.
fn back_field(back: Option<&'static str>) -> Markup {
    html! {
        @if let Some(back) = back { input type="hidden" name="back" value=(back); }
    }
}

/// What was taken out of the group `id`, with its Undo.
fn offer_line(app: &App, id: LabelId, offer: &Offer) -> Markup {
    let action = match offer {
        Offer::Removed { key, .. } => format!(
            "{}/pr/{}/{}/{}/restore",
            href(id),
            key.repo.owner,
            key.repo.name,
            key.number
        ),
        Offer::Cleared { .. } => format!("{}/clear-finished/undo", href(id)),
    };
    html! {
        div.note.lb-note role="status" {
            @match offer {
                Offer::Removed { key, closed } => {
                    "Removed " (key) " from the group."
                    @if *closed { " That finished the group: every PR left is settled." }
                }
                Offer::Cleared { here, others } => {
                    "Cleared " (plural(*here, "merged or closed PR", "merged or closed PRs")) " from the group"
                    @if others.is_empty() { "." }
                    @else {
                        ", in one clear with " (others.join(", ")) ". Undo puts back what it took out of all of them."
                    }
                }
            }
            " "
            form method="post" action=(action) data-in-place {
                (csrf_field(app))
                button.btn type="submit" { "Undo" }
            }
        }
    }
}

/// How many members are in each state, as a group's bar counts them: each
/// member once, one that's gone as closed.
pub(crate) struct Counts {
    pub(crate) posted: u32,
    pub(crate) drafted: u32,
    pub(crate) active: u32,
    pub(crate) held: u32,
    pub(crate) left: u32,
    /// Mergeable: in a review group, by others' approval of a PR that would
    /// be held or left; in a group of your PRs, apart from `approved`.
    mergeable: u32,
    merged: u32,
    closed: u32,
    pub(crate) yours: u32,
    /// Others' PRs not yet settled, and of them those you've reviewed or
    /// whose review is on the way.
    others: u32,
    on_way: u32,
    /// A group of your PRs: each by its status.
    waiting: u32,
    rereview: u32,
    commented: u32,
    changes: u32,
    /// Approved, with checks that fail.
    ci_failing: u32,
    /// Approved, but not mergeable yet.
    approved: u32,
    /// In a review group: a request to you is pending, and someone else has
    /// approved it.
    approved_by_others: u32,
    draft: u32,
    /// Open PRs of yours, and of them those approved, whatever leads.
    open: u32,
    open_approved: u32,
    /// Nothing polls it, and nothing else says where it stands.
    pub(crate) not_polled: u32,
    /// Members a refresh should be polling and isn't, but counted by what's
    /// known of them without GitHub.
    pub(crate) also_not_polled: u32,
}

impl Counts {
    /// What the group's counts come to: "1 of 2 open PRs approved", or
    /// "3 of 5 others' PRs reviewed by you or on the way".
    pub(crate) fn sentence(&self, kind: LabelKind) -> String {
        match kind {
            LabelKind::Mine => {
                format!("{} of {} open PRs approved", self.open_approved, self.open)
            }
            LabelKind::Review => format!(
                "{} of {} others' PRs reviewed by you or on the way",
                self.on_way, self.others
            ),
        }
    }
}

/// A group of your PRs' states, as [`SEGMENTS`] are a review group's. Both
/// are coloured by what a state means, as its tag is (see
/// [`crate::status::Tone`]): a segment asks for you, waits or is settled,
/// and they run in that order.
pub(crate) const MINE_SEGMENTS: [Segment; 12] = [
    Segment {
        class: "bad",
        word: "changes requested",
        count: |c| c.changes,
    },
    Segment {
        class: "failing",
        word: "ci failing",
        count: |c| c.ci_failing,
    },
    Segment {
        class: "left",
        word: "drafted",
        count: |c| c.drafted,
    },
    Segment {
        class: "need",
        word: "commented",
        count: |c| c.commented,
    },
    Segment {
        class: "wait",
        word: "needs review",
        count: |c| c.waiting,
    },
    Segment {
        class: "wait",
        word: "needs re-review",
        count: |c| c.rereview,
    },
    Segment {
        class: "good",
        word: "approved",
        count: |c| c.approved,
    },
    MERGEABLE,
    Segment {
        class: "dashed",
        word: "draft",
        count: |c| c.draft,
    },
    NOT_POLLED,
    MERGED,
    CLOSED,
];

/// Segments both kinds of group have.
const MERGEABLE: Segment = Segment {
    class: "mergeable",
    word: "mergeable",
    count: |c| c.mergeable,
};
const NOT_POLLED: Segment = Segment {
    class: "unpolled",
    word: "not polled",
    count: |c| c.not_polled,
};
const MERGED: Segment = Segment {
    class: "merged",
    word: "merged",
    count: |c| c.merged,
};
const CLOSED: Segment = Segment {
    class: "closed",
    word: "closed",
    count: |c| c.closed,
};

/// The segments a group of `kind` is counted in.
pub(crate) fn segments(kind: LabelKind) -> &'static [Segment] {
    match kind {
        LabelKind::Review => &SEGMENTS,
        LabelKind::Mine => &MINE_SEGMENTS,
    }
}

/// One state of a group's members as the page's summary and the group rows
/// show it, so the two can't differ in order or words.
pub(crate) struct Segment {
    /// Its `lb-<class>` colour.
    pub(crate) class: &'static str,
    pub(crate) word: &'static str,
    pub(crate) count: fn(&Counts) -> u32,
}

impl Segment {
    /// Whether it's a full colour, or else an outline.
    pub(crate) fn is_filled(&self) -> bool {
        !matches!(self.class, "failing" | "left" | "wait" | "dashed")
    }

    /// Whether its PRs ask something of you.
    pub(crate) fn asks(&self) -> bool {
        matches!(self.class, "need" | "bad" | "failing" | "left")
    }
}

pub(crate) const SEGMENTS: [Segment; 12] = [
    Segment {
        class: "need",
        word: "drafted",
        count: |c| c.drafted,
    },
    Segment {
        class: "left",
        word: "left",
        count: |c| c.left,
    },
    Segment {
        class: "left",
        word: "needs re-review",
        count: |c| c.rereview,
    },
    Segment {
        class: "held",
        word: "held",
        count: |c| c.held,
    },
    Segment {
        class: "run",
        word: "running or queued",
        count: |c| c.active,
    },
    Segment {
        class: "wait",
        word: "approved by others",
        count: |c| c.approved_by_others,
    },
    Segment {
        class: "good",
        word: "posted",
        count: |c| c.posted,
    },
    MERGEABLE,
    Segment {
        class: "dashed",
        word: "yours",
        count: |c| c.yours,
    },
    NOT_POLLED,
    MERGED,
    CLOSED,
];

/// Where a member of a review group stands, as its bar counts it and Copy
/// for Slack reports it: how far your review of it is, but for the
/// statuses that say more than that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reported {
    Progress(Progress),
    NeedsRereview,
    ApprovedByOthers,
    NotPolled,
}

/// `member`'s [`Reported`]: its progress, but where nothing of yours is on
/// its head or on the way, its chip's status, comments to answer aside. One
/// that isn't polled has its chip's, archived or not: a review you posted is
/// GitHub's to vouch for.
fn reported(group: &Group, member: &MemberRow) -> Reported {
    let progress = group.progress(member);
    let (Member::Owed(pr), None) = (&member.member, member.closed_as) else {
        return Reported::Progress(progress);
    };
    let mut facts = group.overview.owed_facts(pr, None);
    if group.stale(member) {
        facts.archived = false;
        return match facts.status() {
            Status::NotPolled => Reported::NotPolled,
            Status::Drafts(_) | Status::ToPost(_) | Status::SubmitReview => {
                Reported::Progress(Progress::Drafted)
            }
            Status::Running => Reported::Progress(Progress::Running),
            Status::Queued | Status::CheckingClaude | Status::Debouncing => {
                Reported::Progress(Progress::Queued)
            }
            Status::Held | Status::TouchesClaude | Status::ClaudeUnchecked => {
                Reported::Progress(Progress::Held)
            }
            _ => Reported::Progress(Progress::Left),
        };
    }
    // Its progress has it as posted by drafts a push review carried over from
    // an older head's.
    let carried = progress == Progress::Posted
        && !pr.approved_by_me
        && !member.posted_on_head
        && member.decided.as_ref().is_some_and(|d| d.posted_here == 0);
    if !carried && !matches!(progress, Progress::Held | Progress::Left) {
        return Reported::Progress(progress);
    }
    if facts
        .yours
        .is_some_and(|yours| yours.pushes_since == 0 && yours.stance.is_some())
    {
        return Reported::Progress(Progress::Posted);
    }
    let progress = if carried {
        group.progress(&less_posted(member))
    } else {
        progress
    };
    if !matches!(progress, Progress::Held | Progress::Left) {
        return Reported::Progress(progress);
    }
    facts.state.unanswered = 0;
    match facts.status() {
        Status::ApprovedByOthers => Reported::ApprovedByOthers,
        Status::NeedsRereview { .. } => Reported::NeedsRereview,
        _ => Reported::Progress(progress),
    }
}

/// `member` as if its review had none of its posted drafts, so that its
/// progress is what the rest of them say. With nothing left to post, the
/// review has nothing for you.
fn less_posted(member: &MemberRow) -> MemberRow {
    let mut member = member.clone();
    if let Some(decided) = &mut member.decided {
        decided.posted = 0;
        member.decided_on_head &= decided.pending + decided.accepted > 0;
    }
    member
}

/// What `member`, one of your PRs in a group, has its status worked out
/// from. `None` for someone else's.
fn mine_facts(group: &Group, member: &MemberRow) -> Option<MineFacts> {
    match &member.member {
        Member::Mine(pr) => Some(group.overview.mine_facts(pr, member.closed_as)),
        Member::Owed(_) => None,
    }
}

/// Whether others have made `member`, a held or left PR, ready to merge:
/// someone's approval stands and GitHub would merge it now. A bot's isn't
/// enough, and it can't be yours, which would make the PR posted.
fn others_made_mergeable(group: &Group, member: &MemberRow) -> bool {
    let Member::Owed(pr) = &member.member else {
        return false;
    };
    pr.state.approval == Approval::Mergeable
        && !pr.is_draft
        && group
            .overview
            .facts
            .get(&pr.key)
            .is_some_and(|facts| facts.reviewers.iter().any(|r| r.stance == Stance::Approved))
}

pub(crate) fn counts(group: &Group) -> Counts {
    let mut c = Counts {
        posted: 0,
        drafted: 0,
        active: 0,
        held: 0,
        left: 0,
        mergeable: 0,
        merged: 0,
        closed: 0,
        yours: 0,
        others: 0,
        on_way: 0,
        not_polled: 0,
        also_not_polled: 0,
        waiting: 0,
        rereview: 0,
        commented: 0,
        changes: 0,
        ci_failing: 0,
        approved: 0,
        approved_by_others: 0,
        draft: 0,
        open: 0,
        open_approved: 0,
    };
    if group.is_mine() {
        for member in &group.members {
            let before = c.not_polled;
            if let Some(facts) = mine_facts(group, member) {
                count_mine(&mut c, facts);
            }
            if group.not_polled(member) && c.not_polled == before {
                c.also_not_polled += 1;
            }
        }
        return c;
    }
    for member in &group.members {
        let state = group.progress(member);
        let reported = reported(group, member);
        match reported {
            // Only the bar says so: Review all left, holds and the copy go
            // by the member's status, and so does the sentence below.
            Reported::NeedsRereview
            | Reported::ApprovedByOthers
            | Reported::Progress(Progress::Held | Progress::Left)
                if matches!(state, Progress::Held | Progress::Left)
                    && !group.stale(member)
                    && others_made_mergeable(group, member) =>
            {
                c.mergeable += 1;
            }
            Reported::NeedsRereview => c.rereview += 1,
            Reported::ApprovedByOthers => c.approved_by_others += 1,
            Reported::NotPolled => c.not_polled += 1,
            Reported::Progress(progress) => match progress {
                Progress::Posted => c.posted += 1,
                Progress::Drafted => c.drafted += 1,
                Progress::Running | Progress::Queued => c.active += 1,
                Progress::Held => c.held += 1,
                Progress::Left => c.left += 1,
                Progress::Merged => c.merged += 1,
                Progress::Closed => c.closed += 1,
                Progress::Yours => c.yours += 1,
            },
        }
        if group.not_polled(member) && reported != Reported::NotPolled {
            c.also_not_polled += 1;
        }
        if matches!(state, Progress::Yours | Progress::Merged | Progress::Closed) || member.archived
        {
            continue;
        }
        c.others += 1;
        let on_way = matches!(
            state,
            Progress::Posted
                | Progress::Drafted
                | Progress::Running
                | Progress::Queued
                | Progress::Held
        );
        if on_way || reported == Reported::Progress(Progress::Posted) {
            c.on_way += 1;
        }
    }
    c
}

/// Counts one of your PRs in `c`, archived or not, by where its reviewers
/// stand; see [`MineFacts::reported`].
fn count_mine(c: &mut Counts, facts: MineFacts) {
    let facts = MineFacts {
        archived: false,
        ..facts
    };
    if facts.closed.is_none() {
        c.open += 1;
        if !facts.not_polled
            && matches!(
                facts.state.approval,
                Approval::Mergeable | Approval::Approved(_)
            )
        {
            c.open_approved += 1;
        }
    }
    let count = match facts.reported().status {
        Status::Ended(ClosedAs::Merged) => &mut c.merged,
        Status::Ended(ClosedAs::Closed | ClosedAs::Gone) => &mut c.closed,
        Status::Drafts(_) | Status::ToPost(_) => &mut c.drafted,
        Status::Commented => &mut c.commented,
        Status::ChangesRequested => &mut c.changes,
        Status::NeedsRereview { .. } => &mut c.rereview,
        Status::CiFailing => &mut c.ci_failing,
        Status::CiPending | Status::Behind | Status::Approved { .. } => &mut c.approved,
        Status::Mergeable => &mut c.mergeable,
        Status::Draft => &mut c.draft,
        Status::NotPolled => &mut c.not_polled,
        // The rest are someone else's PRs'.
        _ => &mut c.waiting,
    };
    *count += 1;
}

fn body(app: &App, group: &Group) -> Markup {
    let id = group.label.id;
    let arranged = group.arranged();
    html! {
        div #group hx-get=(href(id)) hx-trigger=(crate::live::TRIGGER) hx-select="#group"
            hx-select-oob="#lb-name,#lb-acts,#lb-state" hx-swap="outerHTML" {
            @if group.members.is_empty() {
                p.dim { "This group has no PRs." }
            }
            @for (repo, stacks) in &arranged {
                (repo_block(app, group, repo, stacks))
            }
        }
    }
}

/// What a repo heading says of how its PRs are arranged.
fn repo_note(stacks: &[Stack<MemberRow>]) -> String {
    let n = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let (loose, stacks): (Vec<_>, Vec<_>) = stacks.iter().partition(|s| s.is_lone());
    match (&stacks[..], loose.len()) {
        ([], loose) => plural(n(loose), "PR", "PRs"),
        ([one], 0) => format!("one stack of {}, top first", one.members.len()),
        (stacks, 0) => format!("{} stacks, top first", stacks.len()),
        ([one], loose) => format!(
            "one stack of {}, top first, and {}",
            one.members.len(),
            plural(n(loose), "loose PR", "loose PRs")
        ),
        (stacks, loose) => format!(
            "{} stacks, top first, and {}",
            stacks.len(),
            plural(n(loose), "loose PR", "loose PRs")
        ),
    }
}

fn repo_block(app: &App, group: &Group, repo: &RepoName, stacks: &[Stack<MemberRow>]) -> Markup {
    html! {
        section.lb-repo {
            h2.group-h { (repo) " " span.dim { "— " (repo_note(stacks)) } }
            @for stack in stacks {
                @if stack.is_lone() {
                    @for member in &stack.members { (row(app, group, member, Rail::None, None)) }
                } @else {
                    (stack_block(app, group, stack))
                }
            }
        }
    }
}

fn stack_block(app: &App, group: &Group, stack: &Stack<MemberRow>) -> Markup {
    let last = stack.members.len().saturating_sub(1);
    // GitHub's stack can have members this group doesn't.
    let outside = stack
        .members
        .iter()
        .find_map(|m| m.stack)
        .map(|place| place.size)
        .filter(|size| (*size as usize) > stack.members.len())
        .map(|size| (size, size as usize - stack.members.len()));
    html! {
        div.lb-stack {
            @for (i, member) in stack.members.iter().enumerate() {
                @let rail = match (stack.members.len(), i) {
                    (1, _) => Rail::Only,
                    (_, 0) => Rail::Top,
                    (_, i) if i == last => Rail::Bottom,
                    _ => Rail::Middle,
                };
                // Members run top first, so the one under it is next.
                @let below = stack.members.get(i + 1);
                (row(app, group, member, rail, Some(base_note(member, below))))
            }
            @if let Some((size, out)) = outside {
                p.lb-stack-note.dim {
                    "stack of " (size) " on GitHub; " (out)
                    @if out == 1 { " isn't" } @else { " aren't" }
                    " in this group"
                }
            }
        }
    }
}

/// What a stacked PR sits on: the PR under it when its base is that PR's
/// head, else its base branch.
fn base_note(member: &MemberRow, below: Option<&MemberRow>) -> String {
    match (&member.base_ref, below) {
        (Some(base), Some(below)) if below.head_ref.as_ref() == Some(base) => {
            format!("on #{}", below.member.key().number)
        }
        (Some(base), _) => format!("on {}", visible_text(base)),
        (None, Some(below)) => format!("on #{}", below.member.key().number),
        (None, None) => String::new(),
    }
}

/// A stacked row's place on its rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rail {
    None,
    Top,
    Middle,
    Bottom,
    Only,
}

impl Rail {
    fn class(self) -> &'static str {
        match self {
            Self::None => "rail-none",
            Self::Top => "rail-top",
            Self::Middle => "rail-mid",
            Self::Bottom => "rail-bottom",
            Self::Only => "rail-only",
        }
    }
}

/// Your latest stance on a member, as the reviewers GitHub lists say.
fn my_stance(app: &App, group: &Group, member: &MemberRow) -> Option<Stance> {
    group
        .overview
        .facts
        .get(member.member.key())
        .and_then(|facts| facts.reviewers.iter().find(|r| is_login(&r.login, &app.me)))
        .map(|you| you.stance)
}

fn row(app: &App, group: &Group, member: &MemberRow, rail: Rail, base: Option<String>) -> Markup {
    let id = group.label.id;
    let key = member.member.key();
    let pr_page = pr_href(key);
    let overview = &group.overview;
    let owed = match &member.member {
        Member::Owed(pr) => Some(pr),
        Member::Mine(_) => None,
    };
    let starts =
        member.closed_as.is_none() && owed.is_some_and(|pr| owed_now(pr, overview).starts());
    let held = owed.is_some_and(|pr| pr.held(&overview.manual));
    let cells = match (member.closed_as, &member.member) {
        (Some(how), m) => closed_cells(app, m, overview, how),
        (None, Member::Owed(pr)) => owed_cells(app, pr, overview, true, false),
        (None, Member::Mine(pr)) => my_cells(app, pr, overview),
    };
    let polled = !group.not_polled(member);
    let action = |what: &str| {
        format!(
            "{}/pr/{}/{}/{}/{what}",
            href(id),
            key.repo.owner,
            key.repo.name,
            key.number
        )
    };
    let base = base.filter(|base| !base.is_empty());
    html! {
        div.ib.gm.archived[member.archived] data-row data-key=(key) data-href=(pr_page)
            data-review-now=[starts.then(|| format!("{pr_page}/review-now"))] {
            span.n.rail.(rail.class()) { span.dot {} }
            (cells)
            span.g {
                @if let Some(base) = &base { span.dim { (base) } }
                @if !polled {
                    span.notpolled {
                        " not polled: "
                        @if member.uncovered {
                            "no profile covers " (key.repo)
                        } @else {
                            "over the " (group.cap()) "-PR group cap"
                        }
                    }
                }
            }
            span.a {
                @if starts {
                    a.linkbtn.start[held] href={ (pr_page) "/review-now" } data-dialog {
                        @if held { "Start" } @else { "review now" } (row_key("r"))
                    }
                }
                @if member.closed_as.is_none() {
                    (archive_form_in_group(app, key, member.archived, id))
                }
                // A closed group's rows are its history: nothing leaves it.
                @if group.label.is_open() {
                    form method="post" action=(action("remove")) data-in-place {
                        (csrf_field(app))
                        button.linkbtn type="submit" { "remove from group" }
                    }
                }
                @if !polled {
                    form method="post" action=(action("poll-again")) data-in-place {
                        (csrf_field(app))
                        button.linkbtn type="submit" { "poll again" }
                    }
                }
            }
        }
    }
}

// Copy for Slack.

/// What a member's emoji say in the copy, the first of `marks` but for a
/// change request's its `state`, which the heading counts it as.
struct Copied {
    state: CopyState,
    marks: Vec<CopyState>,
}

/// How a member reads in the copy: yours, in a group of your PRs, by its
/// status; someone else's by how far your review of it is.
fn copied(app: &App, group: &Group, member: &MemberRow) -> Copied {
    match &member.member {
        Member::Mine(_) if !group.is_mine() => Copied {
            state: CopyState::Yours,
            marks: vec![CopyState::Yours],
        },
        Member::Mine(pr) => copied_mine(group.overview.mine_facts(pr, member.closed_as)),
        Member::Owed(pr) => {
            let state = owed_copy_state(app, group, member);
            let standing = group.overview.owed_facts(pr, member.closed_as).standing();
            Copied {
                state,
                marks: with_modifiers(vec![state], &standing),
            }
        }
    }
}

fn owed_copy_state(app: &App, group: &Group, member: &MemberRow) -> CopyState {
    let progress = match reported(group, member) {
        Reported::ApprovedByOthers => return CopyState::ApprovedByOthers,
        Reported::NeedsRereview => return CopyState::NeedsRereview,
        Reported::NotPolled => return CopyState::NotPolled,
        Reported::Progress(progress) => progress,
    };
    match progress {
        Progress::Yours => CopyState::Yours,
        Progress::Posted => {
            let approved = matches!(&member.member, Member::Owed(pr) if pr.approved_by_me)
                || my_stance(app, group, member) == Some(Stance::Approved);
            if approved {
                CopyState::Approved
            } else {
                CopyState::Commented
            }
        }
        Progress::Drafted => CopyState::Drafted,
        Progress::Running | Progress::Queued | Progress::Held => CopyState::InReview,
        Progress::Left => CopyState::Left,
        Progress::Merged => CopyState::Merged,
        Progress::Closed => CopyState::Closed,
    }
}

/// How one of your PRs reads in the copy: where its reviewers stand (see
/// [`MineFacts::reported`]), less what's yours alone. One
/// pushed since changes were requested says both, as that verdict stands
/// until its reviewer looks again.
fn copied_mine(facts: MineFacts) -> Copied {
    let standing = facts.public().reported();
    let state = standing.status.into();
    let refused = matches!(standing.status, Status::NeedsRereview { .. })
        && facts.state.approval == Approval::ChangesRequested;
    let marks = if refused {
        vec![CopyState::ChangesRequested, state]
    } else {
        vec![state]
    };
    Copied {
        state,
        marks: with_modifiers(marks, &standing),
    }
}

fn with_modifiers(mut marks: Vec<CopyState>, standing: &Standing) -> Vec<CopyState> {
    let beside = standing.modifiers.iter().copied();
    marks.extend(beside.filter_map(CopyState::of_modifier));
    marks
}

/// The group as Copy for Slack writes it, with the emoji as configured,
/// less the approved PRs while Your PRs hides them. `None` when that leaves
/// out every PR it has, which would copy as a bare heading.
pub(crate) fn slack_copy(app: &App, group: &Group) -> Option<slack::SlackCopy> {
    if !group.members.is_empty() && group.members.iter().all(|m| group.left_out(m)) {
        return None;
    }
    let line = |member: &MemberRow| {
        let Copied { state, marks } = copied(app, group, member);
        Line {
            key: member.member.key().clone(),
            title: match &member.member {
                Member::Owed(pr) => pr.title.clone(),
                Member::Mine(pr) => pr.title.clone(),
            },
            state,
            marks,
        }
    };
    let blocks: Vec<Block> = group
        .arranged()
        .into_iter()
        .map(|(repo, stacks)| Block {
            repo,
            stacks: stacks
                .iter()
                .map(|stack| {
                    let copied = stack.members.iter().filter(|m| !group.left_out(m));
                    copied.map(line).collect::<Vec<_>>()
                })
                .filter(|stack| !stack.is_empty())
                .collect(),
        })
        .filter(|block: &Block| !block.stacks.is_empty())
        .collect();
    Some(slack::render(
        &group.label.name,
        group.label.kind,
        &blocks,
        &app.slack_emoji(),
    ))
}

/// One of your open PRs in no group, as stacks are arranged.
struct Loose<'a> {
    pr: &'a MyPr,
    row: StackRow,
}

impl Stackable for Loose<'_> {
    fn repo(&self) -> &RepoName {
        self.row.repo()
    }

    fn number(&self) -> u32 {
        self.row.number()
    }

    fn head_ref(&self) -> Option<&str> {
        self.row.head_ref()
    }

    fn base_ref(&self) -> Option<&str> {
        self.row.base_ref()
    }

    fn stack(&self) -> Option<StackPlace> {
        self.row.stack()
    }
}

/// `prs`, your open PRs in no group, as Copy for Slack writes them: each
/// repo's in the order of a group of your PRs.
pub(crate) fn loose_copy(
    app: &App,
    overview: &Overview,
    prs: &[&MyPr],
) -> Result<slack::LooseCopy, Error> {
    let mut loose = Vec::with_capacity(prs.len());
    {
        let store = app.store();
        for pr in prs {
            if let Some(row) = store.stack_row(&pr.key).map_err(Error::pr(&pr.key))? {
                loose.push(Loose { pr, row });
            }
        }
    }
    let line = |loose: &Loose| {
        let Copied { state, marks } = copied_mine(overview.mine_facts(loose.pr, None));
        Line {
            key: loose.pr.key.clone(),
            title: loose.pr.title.clone(),
            state,
            marks,
        }
    };
    let blocks: Vec<Block> = arrange(loose)
        .into_iter()
        .map(|repo| Block {
            repo: repo.repo.clone(),
            stacks: repo
                .by_work(|_| false, |loose| loose.row.updated_at.as_deref())
                .iter()
                .map(|stack| stack.members.iter().map(line).collect())
                .collect(),
        })
        .collect();
    Ok(slack::render_loose(&blocks, &app.slack_emoji()))
}

// Review all left.

/// A PR Review all left would start.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Included {
    key: PrKey,
    title: String,
    /// It resumes its last review's session; see [`RESUME`].
    resume: bool,
    /// Its head is checked and clean, so it starts at once, rather than
    /// once its `.claude` check finds nothing.
    now: bool,
}

/// Why a PR the group has left isn't started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// Its changes reach `.claude`: only its own Review now card starts it.
    Findings,
    /// Checking its head for `.claude` changes failed.
    CheckFailed,
    /// Nothing polls it, so its head may be stale.
    NotPolled,
    /// A review is on its way already.
    Coming(sanic_core::start::Coming),
    /// Its review stands; a revision is its own card.
    Revise,
    Nothing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Excluded {
    key: PrKey,
    title: String,
    why: Why,
}

/// The PRs Review all left starts, in the order the queue goes in, and
/// those it leaves for the PR's own card. It covers members that are *left*,
/// or *held* by manual reviews alone, and that nothing is already doing.
/// Yours, merged, closed and archived members are settled, so they're in
/// neither.
fn review_left(
    members: &[MemberRow],
    overview: &Overview,
    polled: &HashSet<PrKey>,
) -> (Vec<Included>, Vec<Excluded>) {
    let mut included = Vec::new();
    let mut excluded = Vec::new();
    for repo in arrange(members.to_vec()) {
        let stacked = repo.stacks.iter().flat_map(Stack::bottom_first);
        for member in stacked.chain(&repo.loose) {
            let Member::Owed(pr) = &member.member else {
                continue;
            };
            let state = progress(
                member,
                &overview.manual,
                overview.waiting.contains_key(&pr.key),
            );
            if !matches!(state, Progress::Left | Progress::Held) || member.archived {
                continue;
            }
            let hold = pr.claude_hold.as_ref();
            let now = owed_now(pr, overview);
            let why = if hold.is_some_and(|h| !h.findings.is_empty()) {
                Some(Why::Findings)
            } else if hold.is_some_and(sanic_core::hold::ClaudeHold::warns) {
                Some(Why::CheckFailed)
            } else if !polled.contains(&pr.key) {
                Some(Why::NotPolled)
            } else {
                match now {
                    ReviewNow::Start(_) => None,
                    ReviewNow::Coming(coming) => Some(Why::Coming(coming)),
                    ReviewNow::Revise => Some(Why::Revise),
                    ReviewNow::Yours | ReviewNow::Nothing => Some(Why::Nothing),
                }
            };
            match why {
                Some(why) => excluded.push(Excluded {
                    key: pr.key.clone(),
                    title: pr.title.clone(),
                    why,
                }),
                None => included.push(Included {
                    key: pr.key.clone(),
                    title: pr.title.clone(),
                    resume: pr.behind(),
                    now: hold.is_none(),
                }),
            }
        }
    }
    (included, excluded)
}

fn why_words(why: Why, open: bool) -> Markup {
    html! {
        @match why {
            Why::Findings => { "touches .claude: only its own Review now card starts it" }
            Why::CheckFailed => { "its .claude check failed: only its own Review now card starts it" }
            Why::NotPolled if open => { "not polled: Poll again first" }
            Why::NotPolled => { "the group isn't open: add the PR to an open group to start this" }
            Why::Coming(coming) => { "a review is already " (coming.as_str()) }
            Why::Revise => { "its review stands: revise it from its own card" }
            Why::Nothing => { "nothing to start" }
        }
    }
}

fn card_text(app: &App, group: &Group, included: &[Included], excluded: &[Excluded]) -> Markup {
    let id = group.label.id;
    let n = u32::try_from(included.len()).unwrap_or(u32::MAX);
    let now = u32::try_from(included.iter().filter(|i| i.now).count()).unwrap_or(u32::MAX);
    let after = n - now;
    let keys_of = |keep: &dyn Fn(&Included) -> bool| {
        included
            .iter()
            .filter(|i| keep(i))
            .map(|i| i.key.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let keys = keys_of(&|_| true);
    let later = keys_of(&|i| !i.now);
    let go = if included.is_empty() {
        html! {}
    } else {
        page::confirm_form(
            app,
            &format!("{}/review-left", href(id)),
            // Never sent without the card: it starts many runs.
            None,
            &html! {
                input type="hidden" name="keys" value=(keys);
                input type="hidden" name="later" value=(later);
                button.btn.go type="submit" { "Start " (plural(n, "review", "reviews")) " " (keycap("y")) }
            },
        )
    };
    let card = Card {
        kind: "Review all left",
        heading: if included.is_empty() {
            html! { "Nothing to start" }
        } else {
            html! { "Start " (n) " " @if n == 1 { "review" } @else { "reviews" } "?" }
        },
        title: &group.label.name,
        meta: html! {
            @if included.is_empty() {
                "No PR in this group is left, or none that can start from here."
            } @else {
                (now) " start now, " (after) " once their .claude check finds nothing"
            }
        },
        extra: html! {
            @if !included.is_empty() {
                ol.extra.lb-order {
                    @for i in included {
                        li {
                            a href=(pr_href(&i.key)) { (clean_title(&i.title)) } " " (pr_ref(&i.key)) " "
                            span.dim {
                                (if i.resume { RESUME } else { COST })
                                " " (if i.now { "Starts now." } else { "Starts after its .claude check." })
                            }
                        }
                    }
                }
            }
            @if !excluded.is_empty() {
                p.extra { "Not started:" }
                ul.extra.lb-left-out {
                    @for e in excluded {
                        li {
                            a href=(pr_href(&e.key)) { (clean_title(&e.title)) } " " (pr_ref(&e.key)) " · "
                            (why_words(e.why, group.label.is_open()))
                            @if matches!(e.why, Why::Findings | Why::CheckFailed | Why::Revise) {
                                " " a.linkbtn href={ (pr_href(&e.key)) "/review-now" } { "Start" }
                            }
                        }
                    }
                }
            }
        },
        cost: (!included.is_empty()).then(|| {
            html! {
                "Spends tokens on each review above, in this order. A review whose head isn't \
                 checked yet starts only once that check finds nothing. Nothing is posted to GitHub."
            }
        }),
        go,
        back: (&href(id), "Not now"),
        back_to_list: false,
        tone: Tone::Ask,
    };
    page::layout(app, Kind::Confirm, "Review all left", &page::card(&card))
}

pub async fn review_left_card(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
) -> Result<Markup, Error> {
    let group = Group::load(&app, id)?;
    let (included, excluded) = review_left(&group.members, &group.overview, &group.polled);
    Ok(card_text(&app, &group, &included, &excluded))
}

#[derive(Debug, Deserialize)]
pub struct ReviewLeftForm {
    /// The PRs the card listed, as `owner/name#N`, separated by spaces.
    keys: String,
    /// Those of them it said start once their `.claude` check finds nothing.
    later: String,
}

/// Asks `serve` to start each PR the card listed, in its order, once the
/// set is decided again: if anything differs, the new set is asked about
/// instead of started.
pub async fn start_left(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
    Form(form): Form<ReviewLeftForm>,
) -> Result<Response, Error> {
    let group = Group::load(&app, id)?;
    let words: Vec<&str> = form.keys.split_whitespace().collect();
    if words.len() > MOST_KEYS {
        return Err(Error::Refused(format!(
            "that names more than {MOST_KEYS} PRs"
        )));
    }
    let parse = |text: &str| {
        text.split_whitespace()
            .map(PrKey::parse_ref)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| Error::BadRequest("PRs must be written as owner/name#N".into()))
    };
    let asked = parse(&form.keys)?;
    let asked_later = parse(&form.later)?;
    let (included, excluded) = review_left(&group.members, &group.overview, &group.polled);
    let now = u32::try_from(included.iter().filter(|i| i.now).count()).unwrap_or(u32::MAX);
    let later: Vec<&PrKey> = included.iter().filter(|i| !i.now).map(|i| &i.key).collect();
    // The same PRs, in the same order, each starting as the card said.
    let same = included.len() == asked.len()
        && included.iter().zip(&asked).all(|(i, key)| &i.key == key)
        && later.len() == asked_later.len()
        && later.iter().zip(&asked_later).all(|(a, b)| *a == b);
    if !same {
        return Ok(card_text(&app, &group, &included, &excluded).into_response());
    }
    for i in &included {
        info!(url = %i.key.url(), group = id, "review requested from the dashboard by Review all left");
        app.control.review_when_checked(i.key.clone());
    }
    let total = u32::try_from(included.len()).unwrap_or(u32::MAX);
    Ok(redirect(
        id,
        &[
            ("started", total.to_string()),
            ("after", (total - now).to_string()),
        ],
    )
    .into_response())
}

/// Where a card of the group's cancels to: the page of groups it was started
/// from, or else the group page.
fn card_back(id: LabelId, back: Option<&'static str>) -> String {
    back.map_or_else(|| href(id), str::to_owned)
}

/// A redirect to the group page with `query`.
fn redirect(id: LabelId, query: &[(&str, String)]) -> Redirect {
    landing(&href(id), query)
}

/// A redirect to `path` with `query`.
fn landing(path: &str, query: &[(&str, String)]) -> Redirect {
    let query = serde_urlencoded::to_string(query).unwrap_or_default();
    if query.is_empty() {
        Redirect::to(path)
    } else {
        Redirect::to(&format!("{path}?{query}"))
    }
}

// The More menu, whose cards come back to `/labels` when started from there,
// by their `back`, or else to the group page.

#[derive(Debug, Deserialize)]
pub struct RenameForm {
    name: String,
    back: Option<String>,
}

fn rename_card(
    app: &App,
    group: &Group,
    typed: &str,
    problem: Option<Markup>,
    back: Option<&'static str>,
) -> Markup {
    let id = group.label.id;
    let card = Card {
        kind: "Rename group",
        heading: html! { "Rename " (group.label.name) "?" },
        title: &group.label.name,
        meta: html! { "Names are unique, ignoring case." },
        extra: html! {
            @if let Some(problem) = problem { p.extra.error { (problem) } }
            label.vh for="rename-name" { "New name" }
            input #rename-name type="text" name="name" form="confirm" value=(typed)
                maxlength="80" required autocomplete="off" spellcheck="false";
        },
        cost: None,
        go: page::confirm_form(
            app,
            &format!("{}/rename", href(id)),
            None,
            &html! {
                (back_field(back))
                button.btn.go type="submit" { "Rename" }
            },
        ),
        back: (&card_back(id, back), "Keep it"),
        back_to_list: false,
        tone: Tone::Ask,
    };
    page::layout(app, Kind::Confirm, "Rename group", &page::card(&card))
}

pub async fn rename_card_page(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
    Query(query): Query<BackForm>,
) -> Result<Markup, Error> {
    let group = Group::load(&app, id)?;
    let back = back_to_list(query.back.as_deref());
    Ok(rename_card(&app, &group, &group.label.name, None, back))
}

pub async fn rename(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
    Form(form): Form<RenameForm>,
) -> Result<Response, Error> {
    let group = Group::load(&app, id)?;
    let back = back_to_list(form.back.as_deref());
    let name = match LabelName::parse(&form.name) {
        Ok(name) => name,
        Err(why) => {
            let problem = html! { (why) };
            return Ok(rename_card(&app, &group, &form.name, Some(problem), back).into_response());
        }
    };
    let renamed = app
        .store()
        .rename_label(id, &name)
        .map_err(Error::internal)?;
    match renamed {
        Renamed::Done => {
            info!(group = id, "group renamed from the dashboard");
            Ok(Redirect::to(&card_back(id, back)).into_response())
        }
        Renamed::Taken(other) => {
            let problem = html! {
                "Another group is already called " a href=(href(other)) { (name) } "."
            };
            Ok(rename_card(&app, &group, &form.name, Some(problem), back).into_response())
        }
        Renamed::NotFound => Err(Error::NotFound(format!("there's no group {id}"))),
    }
}

fn drops(n: u32) -> String {
    match n {
        0 => "It drops no queued reviews.".into(),
        n => format!("It drops {}.", plural(n, "queued review", "queued reviews")),
    }
}

fn ungroup_card(
    app: &App,
    group: &Group,
    delete: bool,
    back: Option<&'static str>,
) -> Result<Markup, Error> {
    let id = group.label.id;
    let n = app
        .store()
        .label_close_drops(id, &app.me)
        .map_err(Error::internal)?;
    let members = u32::try_from(group.members.len()).unwrap_or(u32::MAX);
    let (kind, verb, action, go_word) = if delete {
        ("Delete group", "Delete", "delete", "Delete it")
    } else {
        ("Ungroup", "Ungroup", "ungroup", "Ungroup it")
    };
    let card = Card {
        kind,
        heading: html! { (verb) " " (group.label.name) "?" },
        title: &group.label.name,
        meta: html! { (plural(members, "PR", "PRs")) },
        extra: html! {
            p.extra {
                (drops(n))
                " Those PRs' queued reviews that nothing else asks for are dropped, as any \
                 stale review is; reviews you started by hand are left alone."
                @if delete {
                    " The PRs themselves stay tracked, and nothing is changed on GitHub."
                } @else {
                    " Its PRs leave it, stay tracked and show as ungrouped rows; the \
                     group stays as history."
                }
            }
        },
        cost: Some(html! { "Nothing is posted to GitHub." }),
        go: page::confirm_form(
            app,
            &format!("{}/{action}", href(id)),
            None,
            &html! {
                (back_field(back))
                button.btn.go type="submit" { (go_word) " " (keycap("y")) }
            },
        ),
        back: (&card_back(id, back), "Keep it"),
        back_to_list: false,
        tone: Tone::Ask,
    };
    Ok(page::layout(app, Kind::Confirm, kind, &page::card(&card)))
}

pub async fn ungroup_card_page(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
    Query(query): Query<BackForm>,
) -> Result<Markup, Error> {
    let group = Group::load(&app, id)?;
    ungroup_card(&app, &group, false, back_to_list(query.back.as_deref()))
}

/// `POST /labels/<id>/ungroup`: releases the group's PRs and keeps the
/// group as history, remembering it for the Undo.
pub async fn ungroup(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
    Form(form): Form<BackForm>,
) -> Result<Redirect, Error> {
    Group::load(&app, id)?;
    if !app.store().close_label(id).map_err(Error::internal)? {
        return Err(Error::Refused("the group is ungrouped already".into()));
    }
    info!(group = id, "group ungrouped from the dashboard");
    let mut kept = app.ungrouped();
    // Bounded: a long session forgets the oldest Undo.
    if kept.len() >= MOST_KEYS {
        kept.clear();
    }
    kept.insert(id);
    drop(kept);
    Ok(match back_to_list(form.back.as_deref()) {
        Some(list) => landing(list, &[("ungrouped", id.to_string())]),
        None => redirect(id, &[("ungrouped", "1".into())]),
    })
}

/// `POST /labels/<id>/ungroup/undo`: groups again what the last Ungroup of
/// the group released, once: the PRs that haven't joined another group
/// since, pinned under the cap.
pub async fn undo_ungroup(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
    Form(form): Form<BackForm>,
) -> Result<Redirect, Error> {
    Group::load(&app, id)?;
    // Held across the reopen, so two posts can't both undo; spent only by
    // an Undo that happens, so one refused for the name can be tried again.
    let mut kept = app.ungrouped();
    if !kept.contains(&id) {
        return Err(Error::Refused("there's nothing to undo".into()));
    }
    let pins = app
        .store()
        .reopen_label(id, &app.me)
        .map_err(Error::internal)?
        .ok_or_else(|| {
            Error::Refused("another open group has its name now, so it can't be undone".into())
        })?;
    kept.remove(&id);
    drop(kept);
    info!(
        group = id,
        pinned = pins.pinned,
        "ungroup undone from the dashboard"
    );
    let over = ("over", pins.over_cap.to_string());
    let pinned = pins.pinned.to_string();
    Ok(match back_to_list(form.back.as_deref()) {
        Some(list) => landing(
            list,
            &[("regrouped", id.to_string()), ("pinned", pinned), over],
        ),
        None => redirect(id, &[("regrouped", pinned), over]),
    })
}

pub async fn delete_card_page(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
    Query(query): Query<BackForm>,
) -> Result<Markup, Error> {
    let group = Group::load(&app, id)?;
    ungroup_card(&app, &group, true, back_to_list(query.back.as_deref()))
}

pub async fn delete(State(app): State<Shared>, Path(id): Path<LabelId>) -> Result<Redirect, Error> {
    Group::load(&app, id)?;
    app.store().delete_label(id).map_err(Error::internal)?;
    info!(group = id, "group deleted from the dashboard");
    Ok(Redirect::to(LIST))
}

// A member.

/// Takes `key` out of group `id`, as Remove from group does from here or
/// an index row's ×. Returns its place in the group and whether that
/// closed it, which is what an Undo needs.
pub(crate) fn take_out(app: &App, id: LabelId, key: &PrKey) -> Result<(i64, bool), Error> {
    let removed = {
        let mut store = app.store();
        let seq = store.member_seq(id, key).map_err(Error::pr(key))?;
        let removal = store
            .remove_member(id, key, &app.me)
            .map_err(Error::pr(key))?;
        seq.map(|seq| (seq, removal))
    };
    match removed {
        Some((seq, Removal::Removed { label_closed })) => {
            info!(url = %key.url(), group = id, "removed from a group from the dashboard");
            Ok((seq, label_closed))
        }
        _ => Err(Error::NotFound(format!(
            "{} isn't in group {id}",
            key.url()
        ))),
    }
}

/// Puts `key` back in group `id` at `seq`, reopening it if the removal
/// closed it: the Undo of [`take_out`].
pub(crate) fn put_back(
    app: &App,
    id: LabelId,
    key: &PrKey,
    seq: i64,
    closed: bool,
) -> Result<(), Error> {
    let restored = app
        .store()
        .restore_member(id, key, seq, closed, &app.me)
        .map_err(Error::pr(key))?;
    match restored {
        Some(Restored::Back(_)) => {}
        None => {
            return Err(Error::NotFound(format!(
                "group {id} or {} is gone",
                key.url()
            )));
        }
        Some(Restored::Elsewhere(name)) => {
            return Err(Error::Refused(format!(
                "{} is in {name} now, so it stays there",
                key.url()
            )));
        }
        Some(Restored::Shut) => {
            return Err(Error::Refused(format!(
                "{} can't go back: group {id} isn't open",
                key.url()
            )));
        }
    }
    info!(url = %key.url(), group = id, "put back in a group from the dashboard");
    Ok(())
}

pub async fn remove(
    State(app): State<Shared>,
    Path(path): Path<MemberPath>,
) -> Result<Redirect, Error> {
    let key = path.key()?;
    let id = path.id;
    let (seq, label_closed) = take_out(&app, id, &key)?;
    let name = row_groups::label_name(&app, id)?;
    row_groups::removed(&app, id, name, key.clone(), (seq, label_closed));
    Ok(redirect(id, &[("removed", key.to_string())]))
}

pub async fn restore(
    State(app): State<Shared>,
    Path(path): Path<MemberPath>,
) -> Result<Redirect, Error> {
    let key = path.key()?;
    let id = path.id;
    Group::load(&app, id)?;
    // Only what a removal just took out, at the place it had.
    row_groups::undo_taken(&app, id, &Taken::Pr(&key))?.ok_or_else(|| {
        Error::Refused(format!("{} wasn't just removed from group {id}", key.url()))
    })?;
    Ok(redirect(id, &[("restored", key.to_string())]))
}

/// `POST /labels/<id>/clear-finished`: takes every member a refresh last
/// found merged, closed or gone out of a group of your PRs at once, and
/// keeps them for the Undo. From the group's row on the index, it comes
/// back there, to a note with the Undo, as the row may be gone.
pub async fn clear_finished(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
    Form(form): Form<BackForm>,
) -> Result<Redirect, Error> {
    let group = Group::load(&app, id)?;
    if !group.is_mine() {
        return Err(Error::Refused(
            "only a group of your own PRs is cleared of merged and closed PRs".into(),
        ));
    }
    let cleared = app.store().clear_finished(id).map_err(Error::internal)?;
    for (key, _) in &cleared {
        info!(url = %key.url(), group = id, "cleared from a group as merged or closed");
    }
    if let Some(back) = &form.back {
        return Ok(row_groups::cleared(&app, back, &group.label, cleared));
    }
    let n = u32::try_from(cleared.len()).unwrap_or(u32::MAX);
    row_groups::keep_cleared(&app, &group.label, cleared);
    Ok(redirect(id, &[("cleared", n.to_string())]))
}

/// `POST /labels/<id>/clear-finished/undo`: puts back what the latest clear
/// of the group took out, once: of every group, when it cleared them all.
pub async fn unclear_finished(
    State(app): State<Shared>,
    Path(id): Path<LabelId>,
) -> Result<Redirect, Error> {
    Group::load(&app, id)?;
    let back = row_groups::undo_taken(&app, id, &Taken::Finished)?
        .ok_or_else(|| Error::Refused("there's nothing to undo".into()))?;
    let mut query = vec![("restored_all", back.here.to_string())];
    if back.elsewhere > 0 {
        query.push(("restored_elsewhere", back.elsewhere.to_string()));
    }
    Ok(redirect(id, &query))
}

pub async fn poll_again(
    State(app): State<Shared>,
    Path(path): Path<MemberPath>,
) -> Result<Redirect, Error> {
    let key = path.key()?;
    let id = path.id;
    let pin = {
        let mut store = app.store();
        if store
            .member_seq(id, &key)
            .map_err(Error::pr(&key))?
            .is_none()
        {
            return Err(Error::NotFound(format!(
                "{} isn't in group {id}",
                key.url()
            )));
        }
        store.label_repin(&key, &app.me).map_err(Error::pr(&key))?
    };
    info!(url = %key.url(), group = id, "polling again from the dashboard");
    // The poller checks again that a profile covers it, and ends the pin if not.
    app.control.refresh(key.clone());
    let how = match pin {
        LabelPin::Pinned => "pinned",
        LabelPin::OverCap => "over",
        LabelPin::NotPinned => "none",
    };
    Ok(redirect(
        id,
        &[("polled", how.into()), ("pr", key.to_string())],
    ))
}
