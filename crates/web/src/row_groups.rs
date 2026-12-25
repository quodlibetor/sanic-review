//! Groups from the index's rows: each row's "group" menu, whose box adds
//! the PR, and the rest of its GitHub stack the store tracks, to a group
//! by name, leaving the stack members that have another group, and whose
//! "Remove from" takes the PR out of its open group. Someone else's PR goes through
//! [`Control::intake`](crate::Control::intake), as a pasted batch does, so
//! the group cap, auto-close, and review queueing under the manual reviews
//! and `.claude` holds are decided in one place. Your own goes to a group of your PRs through
//! [`Store::add_mine`](sanic_store::Store::add_mine), as `labels add`
//! does, which queues nothing. Neither asks first; the index says what it
//! did, with an Undo.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    sync::atomic::Ordering,
};

use axum::{
    Form, Router,
    extract::{Path, State},
    response::Redirect,
    routing::post,
};
use maud::{Markup, html};
use sanic_core::{
    label::{LabelName, MAX_NAME_CHARS},
    pr::PrKey,
};
use sanic_store::{
    AddUndo, AddUndone, Cleared, Label, LabelId, LabelKind, LabelWas, MAX_MINE_PINNED, MineAdd,
    MineAdded, StackLeft, StackToAdd, UndoneAdd,
};
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, Intake, Intaken, MAX_INTAKE_PRS, Outcome, PrPath, Shared,
    cells::plural,
    filter::IndexQuery,
    labels, other_kind_words,
    page::{csrf_field, row_key},
    paste::{moved_lines, notice_lines, seconds},
    pr_href,
};

/// The most notes kept for their Undo; past it the oldest is forgotten.
const MOST_NOTES: usize = 200;

/// The id of the list of open group names a "group" menu's box of `kind`'s
/// rows completes from: groups of reviews for reviews you owe, groups of
/// your PRs for yours.
fn names_list(kind: LabelKind) -> &'static str {
    match kind {
        LabelKind::Review => "open-groups",
        LabelKind::Mine => "open-mine-groups",
    }
}

pub(crate) fn routes() -> Router<Shared> {
    Router::new()
        .route("/pr/{owner}/{name}/{number}/groups", post(add))
        .route(
            "/pr/{owner}/{name}/{number}/groups/{id}/remove",
            post(remove),
        )
        .route("/groups/undo/{note}", post(undo))
        .route("/groups/clear-finished", post(clear_finished))
}

/// What a row's group add or remove did, as the index says it.
pub(crate) struct RowNote {
    lines: Vec<String>,
    /// Taken by the Undo, so it undoes once.
    undo: Option<Undo>,
}

/// Exactly what an add or remove changed, so its Undo reverts that and no
/// more.
enum Undo {
    Added {
        label: LabelId,
        /// The memberships the add made, stack siblings included.
        keys: Vec<PrKey>,
        was: LabelWas,
        /// The PRs it moved from other labels, and whether it closed this
        /// one or those, every member left being settled.
        undo: AddUndo,
    },
    Removed {
        label: LabelId,
        key: PrKey,
        /// Its place in the label's paste order.
        seq: i64,
        /// Whether the removal closed the label.
        closed: bool,
    },
    /// What a clear took out of groups of your PRs.
    Cleared(Vec<Cleared>),
}

/// The open group each row is in, and every open group's name, by kind.
pub(crate) struct RowGroups {
    by_pr: HashMap<PrKey, (LabelId, String)>,
    review: Vec<String>,
    mine: Vec<String>,
}

impl RowGroups {
    pub(crate) fn load(app: &App) -> color_eyre::Result<Self> {
        let store = app.store();
        let by_pr = store.open_memberships()?;
        let (mine, review): (Vec<_>, Vec<_>) = store
            .labels(false)?
            .into_iter()
            .partition(|label| label.kind == LabelKind::Mine);
        let names = |labels: Vec<sanic_store::Label>| labels.into_iter().map(|l| l.name).collect();
        Ok(Self {
            by_pr,
            review: names(review),
            mine: names(mine),
        })
    }

    /// `key`'s "group" menu, one of a row's actions, shown on hover and
    /// selection, `+` its key: "Remove from" the PR's open group, when it's
    /// in one, then a box that adds the PR to a group of `kind`'s, the
    /// row's. Either comes back to the index at `back`. The row sits
    /// under its group's row, so the button doesn't name the group.
    pub(crate) fn group_menu(&self, app: &App, key: &PrKey, kind: LabelKind, back: &str) -> Markup {
        html! {
            details.more.gmenu {
                summary.linkbtn { "group" (row_key("+")) }
                // Focusable, so a click between its items keeps it open.
                div.menu tabindex="-1" {
                    @if let Some((id, name)) = self.by_pr.get(key) {
                        form.gremove method="post" action={ (pr_href(key)) "/groups/" (id) "/remove" }
                            data-in-place data-group-name=(name) {
                            (csrf_field(app))
                            input type="hidden" name="back" value=(back);
                            button.linkbtn type="submit" title={ "Remove from " (name) } {
                                "Remove from " span.gname { (name) }
                            }
                        }
                    }
                    (add_form(app, key, kind, back))
                }
            }
        }
    }

    /// The datalists the "group" menus' boxes complete from without the
    /// script, and the script's picker lists: one per kind, so a row is
    /// offered only the groups its PR can join.
    pub(crate) fn names(&self) -> Markup {
        html! {
            @for (kind, names) in [(LabelKind::Review, &self.review), (LabelKind::Mine, &self.mine)] {
                datalist #(names_list(kind)) {
                    @for name in names { option value=(name) {} }
                }
            }
        }
    }
}

/// A row's "group" menu's box for a group's name, which adds the PR to it
/// when sent, coming back to the index at `back`. Without the script it's
/// a plain form with the browser's completion; with it, the picker. Either
/// offers the open groups of `kind`, the row's.
fn add_form(app: &App, key: &PrKey, kind: LabelKind, back: &str) -> Markup {
    let list = names_list(kind);
    html! {
        form.gadd method="post" action={ (pr_href(key)) "/groups" } data-in-place {
            (csrf_field(app))
            input type="hidden" name="back" value=(back);
            input type="text" name="name" list=(list) data-names=(list) placeholder="Group name"
                aria-label="Add to a group: its name, new or open" autocomplete="off"
                maxlength=(MAX_NAME_CHARS) required;
            button.linkbtn.gadd-go type="submit" { "add" }
        }
    }
}

/// The note above the index for what a row's add, remove or Undo just
/// did, from the `did` its redirect named, with its Undo if it has one
/// left. A number nothing just did shows nothing.
pub(crate) fn note(app: &App, raw: Option<&str>, back: &str) -> Markup {
    let Some(id) = did(raw) else {
        return html! {};
    };
    let Some((lines, undo)) = app
        .row_notes()
        .get(&id)
        .map(|note| (note.lines.clone(), note.undo.is_some()))
    else {
        return html! {};
    };
    html! {
        div.note.lb-note.gnote role="status" {
            @for (i, line) in lines.iter().enumerate() {
                @if i > 0 { " · " }
                (line)
            }
            @if undo {
                " "
                form method="post" action={ "/groups/undo/" (id) } data-in-place {
                    (csrf_field(app))
                    input type="hidden" name="back" value=(back);
                    button.btn type="submit" { "Undo" }
                }
            }
        }
    }
}

/// The note number in the index's query, if it names one.
fn did(raw: Option<&str>) -> Option<u64> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(raw?).ok()?;
    pairs
        .into_iter()
        .find(|(key, _)| key == "did")
        .and_then(|(_, value)| value.trim().parse().ok())
}

/// Keeps `note`, with its Undo, under the number this returns.
fn keep(app: &App, note: RowNote) -> u64 {
    // Numbered under the lock, so a later note always has a higher one.
    let mut notes = app.row_notes();
    let id = app.next_note.fetch_add(1, Ordering::Relaxed);
    // Bounded: a long session forgets the oldest Undo.
    if notes.len() >= MOST_NOTES {
        notes.pop_first();
    }
    notes.insert(id, note);
    id
}

/// Which removal or clear of a group's an Undo on its page is of.
pub(crate) enum Taken<'a> {
    Any,
    /// This PR's removal.
    Pr(&'a PrKey),
    /// A clear of its merged and closed PRs.
    Finished,
}

/// An Undo a group's page offers.
pub(crate) enum Offer {
    Removed {
        key: PrKey,
        closed: bool,
    },
    Cleared {
        /// How many PRs the clear took out of the group.
        here: u32,
        /// The other groups it cleared, which the Undo puts back too.
        others: Vec<String>,
    },
}

/// How many PRs an Undo on a group's page put back in it, and in others.
pub(crate) struct Back {
    pub(crate) here: usize,
    pub(crate) elsewhere: usize,
}

impl Undo {
    /// The PRs this took out of `label`, when it's the kind `which` asks for.
    fn took<'a>(&'a self, label: LabelId, which: &Taken<'_>) -> Vec<&'a PrKey> {
        match (self, which) {
            (
                Self::Removed {
                    label: from, key, ..
                },
                Taken::Any,
            ) if *from == label => vec![key],
            (
                Self::Removed {
                    label: from, key, ..
                },
                Taken::Pr(pr),
            ) if *from == label && key == *pr => {
                vec![key]
            }
            (Self::Cleared(cleared), Taken::Any | Taken::Finished) => cleared
                .iter()
                .filter(|group| group.label == label)
                .flat_map(|group| group.members.iter().map(|(key, _)| key))
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// The latest removal or clear of `label` that `which` asks for and that
/// still has its Undo, among `notes`, and whether that can put anything
/// back: not a PR that's in an open group now. One that can goes before a
/// later one that can't.
fn latest_taken(
    app: &App,
    notes: &BTreeMap<u64, RowNote>,
    label: LabelId,
    which: &Taken<'_>,
) -> Result<Option<(u64, bool)>, Error> {
    let taken: Vec<(u64, Vec<&PrKey>)> = notes
        .iter()
        .rev()
        .filter_map(|(id, note)| Some((*id, note.undo.as_ref()?.took(label, which))))
        .filter(|(_, keys)| !keys.is_empty())
        .collect();
    let Some((latest, _)) = taken.first() else {
        return Ok(None);
    };
    let grouped = app.store().open_memberships().map_err(Error::internal)?;
    let applies = taken
        .iter()
        .find(|(_, keys)| keys.iter().any(|key| !grouped.contains_key(key)));
    Ok(Some(
        applies.map_or((*latest, false), |(id, _)| (*id, true)),
    ))
}

/// The Undo `label`'s page can offer of what `which` asks for, if one can
/// still put something back.
pub(crate) fn offer(app: &App, label: LabelId, which: &Taken<'_>) -> Result<Option<Offer>, Error> {
    let notes = app.row_notes();
    let Some((id, true)) = latest_taken(app, &notes, label, which)? else {
        return Ok(None);
    };
    Ok(match notes.get(&id).and_then(|note| note.undo.as_ref()) {
        Some(Undo::Removed { key, closed, .. }) => Some(Offer::Removed {
            key: key.clone(),
            closed: *closed,
        }),
        Some(Undo::Cleared(cleared)) => {
            let (here, others): (Vec<_>, Vec<_>) =
                cleared.iter().partition(|group| group.label == label);
            let here = here.iter().map(|group| group.members.len()).sum::<usize>();
            Some(Offer::Cleared {
                here: u32::try_from(here).unwrap_or(u32::MAX),
                others: others.iter().map(|group| group.name.clone()).collect(),
            })
        }
        _ => None,
    })
}

/// Undoes the latest removal or clear of `label` that `which` asks for, as
/// its page offers, and spends that Undo there and on the index. `None` if
/// there's none left. One that fails, or is refused, isn't spent.
pub(crate) fn undo_taken(
    app: &App,
    label: LabelId,
    which: &Taken<'_>,
) -> Result<Option<Back>, Error> {
    let mut notes = app.row_notes();
    let Some((id, _)) = latest_taken(app, &notes, label, which)? else {
        return Ok(None);
    };
    let Some(undo) = notes.get_mut(&id).map(|note| &mut note.undo) else {
        return Ok(None);
    };
    let back = match undo {
        Some(Undo::Removed {
            label,
            key,
            seq,
            closed,
        }) => {
            labels::put_back(app, *label, key, *seq, *closed)?;
            Back {
                here: 1,
                elsewhere: 0,
            }
        }
        Some(Undo::Cleared(cleared)) => {
            let restored = restore(app, cleared)?;
            let (here, elsewhere): (Vec<_>, Vec<_>) = cleared
                .iter()
                .zip(restored)
                .partition(|(group, _)| group.label == label);
            let sum = |groups: Vec<(&Cleared, usize)>| groups.iter().map(|(_, n)| n).sum();
            Back {
                here: sum(here),
                elsewhere: sum(elsewhere),
            }
        }
        _ => return Ok(None),
    };
    *undo = None;
    Ok(Some(back))
}

/// Keeps `note` for the index to show, and returns the index's URL at
/// `back` (or unfiltered) that shows it.
fn landing(app: &App, back: Option<&str>, note: RowNote) -> Redirect {
    shown(back, keep(app, note))
}

/// The index's URL at `back` (or unfiltered) that shows the note `id`.
fn shown(back: Option<&str>, id: u64) -> Redirect {
    let href = IndexQuery::from_href(back).href();
    let sep = if href.contains('?') { '&' } else { '?' };
    Redirect::to(&format!("{href}{sep}did={id}"))
}

/// The name `label` has now, for words about it.
pub(crate) fn label_name(app: &App, label: LabelId) -> Result<Option<String>, Error> {
    Ok(app
        .store()
        .label(label)
        .map_err(Error::internal)?
        .map(|label| label.name))
}

/// `keys`, as words: `org/repo#1, org/repo#2`.
fn listed(keys: &[PrKey]) -> String {
    keys.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Debug, Deserialize)]
pub struct AddForm {
    name: String,
    back: Option<String>,
}

/// `POST /pr/<owner>/<name>/<number>/groups`: adds the PR, and the other
/// open members of its GitHub stack the store tracks, to the group named
/// `name`: someone else's through intake, your own straight to the store
/// (see [`add_mine`]). Only a PR the store tracks: a made-up key isn't
/// fetched. A group holds one kind, set by whose PR creates it: a PR of
/// the other kind than the group's is refused with a note, and its stack
/// siblings are only those of its own kind.
pub async fn add(
    State(app): State<Shared>,
    Path(path): Path<PrPath>,
    Form(form): Form<AddForm>,
) -> Result<Redirect, Error> {
    let key = path.key()?;
    let name = LabelName::parse(&form.name).map_err(|why| Error::BadRequest(why.to_string()))?;
    let StackToAdd { add, left } = {
        let store = app.store();
        let Some(pr) = store.pr_summary(&key).map_err(Error::pr(&key))? else {
            return Err(Error::NotFound(format!("{} isn't tracked", key.url())));
        };
        let kind = LabelKind::of(&pr.author, &app.me);
        if kind == LabelKind::Mine {
            drop(store);
            return add_mine(&app, &key, &name, form.back.as_deref());
        }
        if let Some(label) = store
            .label_named(&name)
            .map_err(Error::internal)?
            .filter(|label| label.kind != kind)
        {
            drop(store);
            info!(url = %key.url(), group = label.id, "not added to a group: it's of the other kind");
            let note = RowNote {
                lines: vec![other_kind_words(&key, &label.name, label.kind)],
                undo: None,
            };
            return Ok(landing(&app, form.back.as_deref(), note));
        }
        store
            .stack_to_add(&key, &name, kind, &app.me)
            .map_err(Error::pr(&key))?
    };
    let mut keys = vec![key.clone()];
    keys.extend(add.into_iter().take(MAX_INTAKE_PRS - 1));
    info!(
        url = %key.url(),
        stack = keys.len() - 1,
        "adding to a group from the index"
    );
    let done = match app.control.intake(keys, name.clone(), None).await? {
        Intake::Done(done) => done,
        Intake::RateLimited(wait) => {
            return Err(Error::Refused(format!(
                "GitHub rate limit; nothing was added; try again in {}",
                seconds(wait)
            )));
        }
        Intake::Refused(why) => return Err(Error::Refused(why.to_string())),
    };
    let label = done.label;
    let shown = label_name(&app, label)?.unwrap_or_else(|| name.to_string());
    let note = added_note(&done, label, &key, &shown, &left);
    Ok(landing(&app, form.back.as_deref(), note))
}

/// Adds your PR `key`, and your other open PRs of its stack the store
/// tracks, to the group of your PRs `name`, as `labels add` does: no
/// intake, so nothing is queued. A group of reviews of that name refuses
/// it with a note.
fn add_mine(
    app: &App,
    key: &PrKey,
    name: &LabelName,
    back: Option<&str>,
) -> Result<Redirect, Error> {
    let added = app
        .store()
        .add_mine(key, name, &app.me, MAX_INTAKE_PRS)
        .map_err(Error::pr(key))?;
    let note = match added {
        MineAdd::Added(added) => {
            info!(
                url = %key.url(),
                group = added.label,
                joined = added.joined.len(),
                "added to a group of your PRs from the index"
            );
            mine_note(key, added)
        }
        MineAdd::OtherKind(label) => {
            info!(url = %key.url(), group = label.id, "not added to a group: it's of the other kind");
            RowNote {
                lines: vec![other_kind_words(key, &label.name, label.kind)],
                undo: None,
            }
        }
        // Gone, or no longer yours, since the handler read it.
        MineAdd::NotTracked => {
            return Err(Error::NotFound(format!("{} isn't tracked", key.url())));
        }
        MineAdd::NotYours => {
            return Err(Error::Refused(format!(
                "{} changed hands; nothing was added",
                key.url()
            )));
        }
    };
    Ok(landing(app, back, note))
}

/// What adding your PR `key` to a group of your PRs did, and its Undo if
/// it changed anything.
fn mine_note(key: &PrKey, added: MineAdded) -> RowNote {
    let MineAdded {
        label,
        name,
        was,
        joined,
        undo,
        left,
        over_cap,
    } = added;
    if joined.is_empty() && was == LabelWas::Open {
        let mut lines = vec![format!("{key} is already in {name}.")];
        lines.extend(left_lines(&left));
        return RowNote { lines, undo: None };
    }
    let stack: Vec<PrKey> = joined.iter().filter(|k| *k != key).cloned().collect();
    let what = match (joined.contains(key), stack.is_empty()) {
        (true, true) => Some(key.to_string()),
        (true, false) => Some(format!("{key} and its stack ({})", listed(&stack))),
        (false, false) => Some(format!("the rest of {key}'s stack ({})", listed(&stack))),
        (false, true) => None,
    };
    let mut lines = vec![match (what, was) {
        (Some(what), LabelWas::New) => {
            format!("Added {what} to {name}, a new group of your PRs.")
        }
        (Some(what), _) => format!("Added {what} to {name}."),
        (None, _) => format!("{key} is already in {name}."),
    }];
    lines.extend(moved_lines(&undo.moved, &undo.finished));
    lines.extend(left_lines(&left));
    if over_cap > 0 {
        lines.push(format!(
            "{over_cap} not polled: over the {MAX_MINE_PINNED}-PR cap of groups of your PRs"
        ));
    }
    RowNote {
        lines,
        undo: Some(Undo::Added {
            label,
            keys: joined,
            was,
            undo,
        }),
    }
}

/// The stack members an add left in groups of their own, a line a group.
fn left_lines(left: &[StackLeft]) -> Vec<String> {
    let mut groups: Vec<(&str, Vec<PrKey>)> = Vec::new();
    for StackLeft { key, group } in left {
        match groups.iter_mut().find(|(name, _)| name == group) {
            Some((_, keys)) => keys.push(key.clone()),
            None => groups.push((group, vec![key.clone()])),
        }
    }
    groups
        .into_iter()
        .map(|(name, keys)| format!("Left {} of its stack in {name}.", listed(&keys)))
        .collect()
}

/// What adding `key` to `label` did, and its Undo if it changed anything.
fn added_note(
    done: &Intaken,
    label: LabelId,
    key: &PrKey,
    name: &str,
    left: &[StackLeft],
) -> RowNote {
    let added = Added::of(done);
    let mut lines = added.lines(done, key, name);
    lines.extend(left_lines(left));
    if !added.changed() {
        return RowNote { lines, undo: None };
    }
    RowNote {
        lines,
        undo: Some(Undo::Added {
            label,
            keys: added.joined,
            was: added.was,
            undo: done.undo(),
        }),
    }
}

/// What an intake did to its label for one PR.
struct Added {
    /// The memberships it made, stack siblings included.
    joined: Vec<PrKey>,
    was: LabelWas,
    /// Whether it closed the label, every member being settled.
    closed: bool,
}

impl Added {
    fn of(done: &Intaken) -> Self {
        Self {
            joined: done.joined.clone(),
            was: if done.created {
                LabelWas::New
            } else {
                LabelWas::Open
            },
            closed: done.closed,
        }
    }

    /// Whether it changed anything an Undo would revert.
    fn changed(&self) -> bool {
        !self.joined.is_empty() || self.was != LabelWas::Open || self.closed
    }

    fn lines(&self, done: &Intaken, key: &PrKey, name: &str) -> Vec<String> {
        if !self.changed() {
            return vec![format!("{key} is already in {name}.")];
        }
        let stack: Vec<PrKey> = self.joined.iter().filter(|k| *k != key).cloned().collect();
        let what = match (self.joined.contains(key), stack.is_empty()) {
            (true, true) => key.to_string(),
            (true, false) => format!("{key} and its stack ({})", listed(&stack)),
            (false, false) => format!("the rest of {key}'s stack ({})", listed(&stack)),
            (false, true) => "nothing new".to_owned(),
        };
        notice_lines(done, name, &what)
    }
}

/// What adding `key`, and the rest of its stack, to the group named
/// `name`, came to in words, from intake's answer and the members `left`
/// in groups of their own; and whether `key` is in the group now. For
/// `sanic-review labels add`, which has no Undo.
#[must_use]
pub fn added_words(done: &Intaken, key: &PrKey, name: &str, left: &[StackLeft]) -> (bool, String) {
    let outcome = done
        .outcomes
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, outcome)| outcome);
    match outcome {
        Some(Outcome::OtherKind(kind)) => (false, other_kind_words(key, name, *kind)),
        Some(Outcome::NotVisible) => (
            false,
            format!(
                "{} is gone, or not visible with your token: it wasn't added.",
                key.url()
            ),
        ),
        Some(Outcome::NoProfile) => (
            false,
            format!(
                "No profile covers {}: {} wasn't added.",
                key.repo,
                key.url()
            ),
        ),
        _ => {
            let mut lines = Added::of(done).lines(done, key, name);
            lines.extend(left_lines(left));
            (true, lines.join(" "))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RowGroupPath {
    owner: String,
    name: String,
    number: u32,
    id: LabelId,
}

#[derive(Debug, Deserialize)]
pub struct BackForm {
    pub(crate) back: Option<String>,
}

/// `POST /pr/<owner>/<name>/<number>/groups/<id>/remove`: takes the PR,
/// and only it, out of the group, as the group page's Remove from group
/// does.
pub async fn remove(
    State(app): State<Shared>,
    Path(path): Path<RowGroupPath>,
    Form(form): Form<BackForm>,
) -> Result<Redirect, Error> {
    let key = PrPath {
        owner: path.owner,
        name: path.name,
        number: path.number,
    }
    .key()?;
    let label = path.id;
    let (seq, closed) = labels::take_out(&app, label, &key)?;
    let name = label_name(&app, label)?;
    let id = removed(&app, label, name, key, (seq, closed));
    Ok(shown(form.back.as_deref(), id))
}

/// Keeps the Undo of `key`'s removal from `label`, called `name`, by what
/// [`labels::take_out`] returned, for the index and the group's page.
pub(crate) fn removed(
    app: &App,
    label: LabelId,
    name: Option<String>,
    key: PrKey,
    (seq, closed): (i64, bool),
) -> u64 {
    let name = name.unwrap_or_else(|| "the group".into());
    let mut line = format!("Removed {key} from {name}.");
    if closed {
        line.push_str(" That finished it: every PR left in it is settled.");
    }
    let undo = Undo::Removed {
        label,
        key,
        seq,
        closed,
    };
    keep(
        app,
        RowNote {
            lines: vec![line],
            undo: Some(undo),
        },
    )
}

/// `POST /groups/clear-finished`: Clear merged & closed in every open group
/// of your PRs at once.
pub async fn clear_finished(
    State(app): State<Shared>,
    Form(form): Form<BackForm>,
) -> Result<Redirect, Error> {
    let cleared = app.store().clear_all_finished().map_err(Error::internal)?;
    for group in &cleared {
        for (key, _) in &group.members {
            info!(url = %key.url(), group = group.label, "cleared from a group as merged or closed");
        }
    }
    Ok(landing(&app, form.back.as_deref(), cleared_note(cleared)))
}

/// Comes back to the index at `back` from Clear merged & closed on a
/// group's row there, with a note that says what it took out.
pub(crate) fn cleared(
    app: &App,
    back: &str,
    label: &Label,
    members: Vec<(PrKey, i64)>,
) -> Redirect {
    shown(Some(back), keep_cleared(app, label, members))
}

/// Keeps the Undo of a clear that took `members` out of `label`, for the
/// index and the group's page.
pub(crate) fn keep_cleared(app: &App, label: &Label, members: Vec<(PrKey, i64)>) -> u64 {
    let groups = if members.is_empty() {
        Vec::new()
    } else {
        vec![Cleared {
            label: label.id,
            name: label.name.clone(),
            members,
        }]
    };
    keep(app, cleared_note(groups))
}

/// What a clear took out of which groups, and its Undo.
fn cleared_note(cleared: Vec<Cleared>) -> RowNote {
    if cleared.is_empty() {
        return RowNote {
            lines: vec!["No merged or closed PRs to clear.".into()],
            undo: None,
        };
    }
    let prs = cleared.iter().map(|group| group.members.len()).sum();
    let names: Vec<&str> = cleared.iter().map(|group| group.name.as_str()).collect();
    RowNote {
        lines: vec![format!(
            "Cleared {} from {}.",
            finished_prs(prs),
            names.join(", ")
        )],
        undo: Some(Undo::Cleared(cleared)),
    }
}

/// "2 merged or closed PRs".
fn finished_prs(n: usize) -> String {
    plural(
        u32::try_from(n).unwrap_or(u32::MAX),
        "merged or closed PR",
        "merged or closed PRs",
    )
}

/// Puts back what a clear took out of each group, all of them or none, and
/// returns how many PRs went back to each.
fn restore(app: &App, cleared: &[Cleared]) -> Result<Vec<usize>, Error> {
    let restored = app
        .store()
        .restore_cleared(cleared, &app.me)
        .map_err(Error::internal)?;
    Ok(cleared
        .iter()
        .zip(restored)
        .map(|(group, back)| {
            let prs = back.unwrap_or(0);
            info!(group = group.label, prs, "put back in a group by an Undo");
            prs
        })
        .collect())
}

/// Puts back what a clear took out of each group, and says how much of it:
/// a PR in another group since stays there, as does all of a group that's
/// gone or closed.
fn unclear(app: &App, cleared: &[Cleared]) -> Result<String, Error> {
    let restored = restore(app, cleared)?;
    let prs = restored.iter().sum();
    let names: Vec<&str> = cleared
        .iter()
        .zip(&restored)
        .filter(|(_, back)| **back > 0)
        .map(|(group, _)| group.name.as_str())
        .collect();
    let all: usize = cleared.iter().map(|group| group.members.len()).sum();
    let mut line = if prs > 0 {
        format!("Put {} back in {}.", finished_prs(prs), names.join(", "))
    } else {
        String::new()
    };
    if prs < all {
        let _ = write!(
            line,
            " Didn't put {} back: in another group since, or the group isn't open.",
            finished_prs(all - prs)
        );
    }
    Ok(line.trim().to_owned())
}

/// `POST /groups/undo/<note>`: reverts what that note's add, remove or clear did,
/// once. A note with no Undo left, or one nothing just did, is refused.
pub async fn undo(
    State(app): State<Shared>,
    Path(id): Path<u64>,
    Form(form): Form<BackForm>,
) -> Result<Redirect, Error> {
    // Held across the write, so two posts can't both undo, and spent only by
    // an Undo that happens, so one that fails can be tried again.
    let mut notes = app.row_notes();
    let undo = notes
        .get_mut(&id)
        .map(|note| &mut note.undo)
        .filter(|undo| undo.is_some())
        .ok_or_else(|| Error::Refused("there's nothing to undo".into()))?;
    let line = match undo {
        Some(what) => revert(&app, what)?,
        None => String::new(),
    };
    *undo = None;
    drop(notes);
    let note = RowNote {
        lines: vec![line],
        undo: None,
    };
    Ok(landing(&app, form.back.as_deref(), note))
}

/// Reverts what `undo` says, and says what that did.
fn revert(app: &App, undo: &Undo) -> Result<String, Error> {
    let line = match undo {
        Undo::Added {
            label,
            keys,
            was,
            undo,
        } => {
            let name = label_name(app, *label)?.unwrap_or_else(|| "the group".into());
            let AddUndone {
                label: undone,
                back,
            } = app
                .store()
                .undo_add(*label, keys, *was, undo, &app.me)
                .map_err(Error::internal)?;
            let mut line = match undone {
                // The PRs it moved went back all the same.
                None if !back.is_empty() => format!("Group {label} is gone."),
                None => return Err(Error::NotFound(format!("group {label} is gone"))),
                Some(_) if keys.is_empty() => String::new(),
                Some(_) => {
                    for key in keys {
                        info!(url = %key.url(), group = label, "taken out of a group by an Undo");
                    }
                    format!("Took {} back out of {name}.", listed(keys))
                }
            };
            if !back.is_empty() {
                let was = if back.len() == 1 {
                    "it was"
                } else {
                    "they were"
                };
                let _ = write!(line, " Put {} back where {was}.", listed(&back));
            }
            let stayed: Vec<PrKey> = undo
                .moved
                .iter()
                .map(|m| m.key.clone())
                .filter(|key| !back.contains(key))
                .collect();
            if !stayed.is_empty() {
                let _ = write!(
                    line,
                    " Didn't put {} back: in another group since, or the group it left isn't open.",
                    listed(&stayed)
                );
            }
            let more = match undone {
                Some(UndoneAdd::Members) | None => "",
                Some(UndoneAdd::Deleted) => " Deleted the group, which that add created.",
                Some(UndoneAdd::Reopened) => " Opened it again.",
            };
            line.push_str(more);
            line.trim().to_owned()
        }
        Undo::Removed {
            label,
            key,
            seq,
            closed,
        } => {
            labels::put_back(app, *label, key, *seq, *closed)?;
            let name = label_name(app, *label)?.unwrap_or_else(|| "the group".into());
            format!("Put {key} back in {name}.")
        }
        Undo::Cleared(cleared) => unclear(app, cleared)?,
    };
    Ok(line)
}
