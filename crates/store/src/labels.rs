//! Labels: local groups of PRs, of one [`LabelKind`] each. A review label
//! pins its members, as a URL does, under [`MAX_LABEL_PINNED`], and while
//! it's open its members count as being asked to review. A label of your
//! own PRs pins them under [`MAX_MINE_PINNED`] until they merge or close,
//! never queues anything, and never closes by itself.
//!
//! A PR is in at most one open label: adding it to another moves it. A
//! label that closes releases its members, whose rows stay, marked
//! `released`, only as its history.

use std::collections::HashMap;

use color_eyre::eyre::{Result, WrapErr};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use sanic_core::{
    label::{LabelName, clean_source},
    manual::ManualReviews,
    pr::{ClosedAs, PrKey, PrSnapshot},
    repo::RepoName,
    run::RunKind,
    stack::{StackPlace, Stackable},
    start::Holding,
    state::Approval,
    trigger::{Trigger, detect},
};

use crate::{
    NOW, Store,
    overview::{Decided, MyPr, OwedReview, Scope, current_run, key},
};

/// How many PRs labels can pin at once, which bounds what the poller
/// fetches for them on each reconcile.
pub const MAX_LABEL_PINNED: u32 = 60;

/// How many of your own PRs labels of [`LabelKind::Mine`] can pin at once,
/// a count of their own beside [`MAX_LABEL_PINNED`]. A backstop against a
/// runaway script calling `labels add`, not a budget: a mine pin costs one
/// PR fetch per reconcile, and only for your open PRs that have gone quiet,
/// since the `author:@me` search fetches active ones anyway and merged or
/// closed ones aren't polled. A low cap would only leave members stale as
/// "not polled".
pub const MAX_MINE_PINNED: u32 = 1000;

/// A label's id.
pub type LabelId = i64;

/// What a label groups. Set when it's created, by whose PR creates it, and
/// never changed: a PR of the other kind can't join it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LabelKind {
    /// Others' PRs, for reviewing: membership counts as being asked to.
    Review,
    /// Your own PRs, for reporting on: nothing is queued for them.
    Mine,
}

impl LabelKind {
    /// As the `kind` column holds it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::Mine => "mine",
        }
    }

    /// The kind a PR by `author` belongs in, for `me`.
    #[must_use]
    pub fn of(author: &str, me: &str) -> Self {
        if sanic_core::pr::is_login(author, me) {
            Self::Mine
        } else {
            Self::Review
        }
    }

    fn parse(text: &str) -> Self {
        if text == "mine" {
            Self::Mine
        } else {
            Self::Review
        }
    }
}

/// The PRs `p` is polled and listed whatever the window: pinned by URL, by
/// a review label, or by a label of your own PRs.
pub(crate) const PINNED: &str = "(p.pinned_at IS NOT NULL OR p.label_pinned_at IS NOT NULL
    OR p.mine_pinned_at IS NOT NULL)";

/// Whether the PR whose repo and number are the SQL `repo` and `number` is
/// in an open review label, which counts as being asked to review it.
pub(crate) fn in_open_label(repo: &str, number: &str) -> String {
    in_open_label_of(repo, number, LabelKind::Review)
}

/// Whether the PR whose repo and number are the SQL `repo` and `number` is
/// in an open label of `kind`.
fn in_open_label_of(repo: &str, number: &str, kind: LabelKind) -> String {
    format!(
        "EXISTS (SELECT 1 FROM pr_labels l JOIN labels b ON b.id = l.label_id
                 WHERE l.repo = {repo} AND l.number = {number} AND b.closed_at IS NULL
                       AND b.kind = '{}')",
        kind.as_str()
    )
}

/// A member is settled, as SQL over a `prs` row `p` with `me` as `?`: it's
/// yours, merged, closed, gone or archived, so nothing more happens to it
/// unless you act.
fn settled(me: &str) -> String {
    format!("(lower(p.author) = lower({me}) OR p.closed_as IS NOT NULL OR p.archived)")
}

/// What a label did to a PR's pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelPin {
    /// It's pinned by a label, now or already.
    Pinned,
    /// It qualifies, but its kind's cap ([`MAX_LABEL_PINNED`] or
    /// [`MAX_MINE_PINNED`]) is reached: it's left unpinned.
    OverCap,
    /// It doesn't qualify: it's archived or not open, or in no open label
    /// of its kind.
    NotPinned,
}

/// What pinning a label's members came to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LabelPins {
    /// Members pinned by a label now.
    pub pinned: u32,
    /// Members left unpinned because their kind's cap was reached.
    pub over_cap: u32,
}

/// What [`Store::create_or_reuse_label`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reused {
    /// No open label had the name: it's created. A closed one's name is
    /// free.
    New,
    /// An open label had it.
    Open,
}

/// A PR that left one label for another, so the move's Undo can put it
/// back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedPr {
    pub key: PrKey,
    /// The label it left.
    pub from: LabelId,
    /// That label's name, as stored when it left.
    pub name: String,
    /// Its place in that label's paste order.
    pub seq: i64,
}

/// The open label a PR is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Membership {
    pub label: LabelId,
    pub name: String,
    pub kind: LabelKind,
    /// Its place in the label's paste order.
    pub seq: i64,
}

/// What [`Store::rename_label`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renamed {
    Done,
    /// Another label has the name, ignoring case.
    Taken(LabelId),
    NotFound,
}

/// What [`Store::merge_label`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Merged {
    /// Its members joined the other label, `moved` of them new to it, and
    /// it's gone.
    Done { moved: u32 },
    /// The labels are of different kinds; nothing changed.
    OtherKind,
    /// One of them doesn't exist.
    NotFound,
}

/// What [`Store::remove_member`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    NotAMember,
    Removed {
        /// It left the label with only settled members, or none, so the
        /// label closed.
        label_closed: bool,
    },
}

/// What [`Store::restore_member`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restored {
    /// It's back at its place, pinned as this says.
    Back(LabelPin),
    /// It joined another open label since, named this, and stays there.
    Elsewhere(String),
    /// The label isn't open, and didn't open again, so it took nothing.
    Shut,
}

/// Why a label closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedWhy {
    /// Every member was settled.
    Done,
    /// You closed it.
    You,
}

/// What a label was before PRs were added to it, so the Undo of that add
/// can put it back: see [`Store::undo_add`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelWas {
    /// The add created it.
    New,
    Open,
}

/// What an add changed, beyond the label's new memberships, so its Undo
/// can revert exactly that: see [`Store::undo_add`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddUndo {
    /// The PRs that left another label for this one.
    pub moved: Vec<MovedPr>,
    /// The labels those moves left with only settled members, or none, so
    /// they closed.
    pub finished: Vec<LabelId>,
    /// The add closed the label itself, every member being settled.
    pub closed: bool,
}

/// What [`Store::undo_add`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddUndone {
    /// What it did to the label itself, beyond taking its new members
    /// out; `None` if the label is gone.
    pub label: Option<UndoneAdd>,
    /// The moved PRs that went back to the labels they left, in the order
    /// they moved. The rest stay where they are.
    pub back: Vec<PrKey>,
}

/// What [`Store::undo_add`] did to the label itself, beyond taking its
/// new members out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoneAdd {
    /// Nothing more.
    Members,
    /// The add created it, and nothing else is in it now: it's deleted.
    Deleted,
    /// The add closed it, every member being settled: it's open again.
    Reopened,
}

/// A PR as just read from GitHub.
#[derive(Debug, Clone, Copy)]
pub struct ReadPr<'a> {
    pub snapshot: &'a PrSnapshot,
    /// How it ended, if it has.
    pub closed: Option<ClosedAs>,
    /// The profile that covers it.
    pub profile: &'a str,
}

/// What [`Store::import_mine`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MineImport {
    /// It's in this open group, so it stays there; nothing changed.
    Grouped(String),
    /// A group of reviews has the name; nothing changed.
    OtherKind(Label),
    Added {
        /// Whether that created the group.
        created: bool,
        pinned: LabelPin,
    },
}

/// What [`Store::add_mine`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MineAdd {
    /// The store doesn't track the PR.
    NotTracked,
    /// The PR isn't yours: others' PRs join groups through intake.
    NotYours,
    /// A group of reviews has the name; nothing changed.
    OtherKind(Label),
    Added(MineAdded),
}

/// What adding your PR, and your other open PRs of its stack, to a group
/// of your PRs changed, so its Undo can revert exactly that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MineAdded {
    pub label: LabelId,
    /// The group's name as stored, whose case may differ from the one
    /// asked for.
    pub name: String,
    /// What the group was before: created or open.
    pub was: LabelWas,
    /// The memberships it made, the PR first and then its stack, bottom
    /// first; none that were members already.
    pub joined: Vec<PrKey>,
    /// Those of them that left another group, and what that changed.
    pub undo: AddUndo,
    /// The rest of the stack, left in the other groups they're in.
    pub left: Vec<StackLeft>,
    /// Members left unpinned by [`MAX_MINE_PINNED`].
    pub over_cap: u32,
}

/// What adding a PR to a group does with the rest of its GitHub stack:
/// see [`Store::stack_to_add`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackToAdd {
    /// Those that go with it, bottom first.
    pub add: Vec<PrKey>,
    pub left: Vec<StackLeft>,
}

/// A member of a PR's stack in a group of its own, which adding the PR to
/// another leaves there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackLeft {
    pub key: PrKey,
    /// The name of the open group it's in.
    pub group: String,
}

/// A label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub id: LabelId,
    pub name: String,
    pub kind: LabelKind,
    /// The suggestion it came from, e.g. a Slack post.
    pub source: Option<String>,
    pub created_at: String,
    /// `None` while it's open.
    pub closed_at: Option<String>,
    pub closed_why: Option<ClosedWhy>,
    pub members: u32,
}

impl Label {
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.closed_at.is_none()
    }
}

/// A tracked PR as stack arrangement reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackRow {
    pub key: PrKey,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    pub place: Option<StackPlace>,
    /// When GitHub last saw it change, RFC 3339.
    pub updated_at: Option<String>,
}

impl Stackable for StackRow {
    fn repo(&self) -> &RepoName {
        &self.key.repo
    }

    fn number(&self) -> u32 {
        self.key.number
    }

    fn head_ref(&self) -> Option<&str> {
        self.head_ref.as_deref()
    }

    fn base_ref(&self) -> Option<&str> {
        self.base_ref.as_deref()
    }

    fn stack(&self) -> Option<StackPlace> {
        self.place
    }
}

/// A PR's place in GitHub's stack, from the columns that hold it.
fn stack_place(
    number: Option<u32>,
    position: Option<u32>,
    size: Option<u32>,
) -> Option<StackPlace> {
    Some(StackPlace {
        number: number?,
        position: position?,
        size: size?,
    })
}

/// The `prs` column that holds a pin by a label of `kind`.
fn pin_column(kind: LabelKind) -> &'static str {
    match kind {
        LabelKind::Review => "label_pinned_at",
        LabelKind::Mine => "mine_pinned_at",
    }
}

/// How many PRs labels of `kind` pin.
fn pinned_count(tx: &Transaction<'_>, kind: LabelKind) -> Result<u32> {
    Ok(tx.query_row(
        &format!(
            "SELECT count(*) FROM prs WHERE {} IS NOT NULL",
            pin_column(kind)
        ),
        [],
        |row| row.get(0),
    )?)
}

/// Pins `key` by a label if it's in an open label of its kind (yours or
/// someone else's PR) and qualifies, unless that passes the kind's cap:
/// [`MAX_LABEL_PINNED`] or [`MAX_MINE_PINNED`]. A PR pinned already takes
/// no new slot.
pub(crate) fn pin(tx: &Transaction<'_>, key: &PrKey, me: &str) -> Result<LabelPin> {
    let author: Option<String> = tx
        .query_row(
            "SELECT author FROM prs WHERE repo = ?1 AND number = ?2",
            params![key.repo.to_string(), key.number],
            |row| row.get(0),
        )
        .optional()?;
    let Some(author) = author else {
        return Ok(LabelPin::NotPinned);
    };
    let kind = LabelKind::of(&author, me);
    let column = pin_column(kind);
    // `closed_as` is how a refresh last found it, so a PR reopened on GitHub
    // stays unpinned until a poll sees that.
    let (pinned, eligible, member): (bool, bool, bool) = tx.query_row(
        &format!(
            "SELECT p.{column} IS NOT NULL, p.closed_as IS NULL AND NOT p.archived, {member}
             FROM prs p WHERE p.repo = ?1 AND p.number = ?2",
            member = in_open_label_of("p.repo", "p.number", kind)
        ),
        params![key.repo.to_string(), key.number],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if !eligible || !member {
        return Ok(LabelPin::NotPinned);
    }
    if pinned {
        return Ok(LabelPin::Pinned);
    }
    let cap = match kind {
        LabelKind::Review => MAX_LABEL_PINNED,
        LabelKind::Mine => MAX_MINE_PINNED,
    };
    if pinned_count(tx, kind)? >= cap {
        return Ok(LabelPin::OverCap);
    }
    tx.execute(
        &format!("UPDATE prs SET {column} = {NOW} WHERE repo = ?1 AND number = ?2"),
        params![key.repo.to_string(), key.number],
    )?;
    Ok(LabelPin::Pinned)
}

/// Pins the members of `label` in `seq` order until the cap.
fn pin_members(tx: &Transaction<'_>, label: LabelId, me: &str) -> Result<LabelPins> {
    let members = members_of(tx, label)?;
    let mut pins = LabelPins::default();
    for member in members {
        match pin(tx, &member, me)? {
            LabelPin::Pinned => pins.pinned += 1,
            LabelPin::OverCap => pins.over_cap += 1,
            LabelPin::NotPinned => {}
        }
    }
    Ok(pins)
}

/// The members of `label`, in paste order.
fn members_of(tx: &Transaction<'_>, label: LabelId) -> Result<Vec<PrKey>> {
    let rows = tx
        .prepare_cached("SELECT repo, number FROM pr_labels WHERE label_id = ?1 ORDER BY seq")?
        .query_map([label], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(repo, number)| key(&repo, number))
        .collect()
}

/// Ends `key`'s label pins unless another open label of their kind holds
/// them.
fn unpin_unheld(tx: &Transaction<'_>, key: &PrKey) -> Result<()> {
    for kind in [LabelKind::Review, LabelKind::Mine] {
        let column = pin_column(kind);
        tx.execute(
            &format!(
                "UPDATE prs SET {column} = NULL
                 WHERE repo = ?1 AND number = ?2 AND {column} IS NOT NULL
                       AND NOT {}",
                in_open_label_of("prs.repo", "prs.number", kind)
            ),
            params![key.repo.to_string(), key.number],
        )?;
    }
    Ok(())
}

/// Closes `label` as `why` if it's open, releasing its members: their
/// rows stay as its history, and their label pins end, since no open label
/// holds them any more.
fn close(tx: &Transaction<'_>, label: LabelId, why: &str) -> Result<bool> {
    let changed = tx.execute(
        &format!(
            "UPDATE labels SET closed_at = {NOW}, closed_why = ?2
             WHERE id = ?1 AND closed_at IS NULL"
        ),
        params![label, why],
    )?;
    if changed == 1 {
        tx.execute(
            "UPDATE pr_labels SET released = 1 WHERE label_id = ?1",
            [label],
        )?;
        for member in members_of(tx, label)? {
            unpin_unheld(tx, &member)?;
        }
    }
    Ok(changed == 1)
}

/// [`Store::close_if_settled`], in a transaction. A label of your own PRs
/// never closes by itself: it reports on them until you close it.
fn close_if_settled(tx: &Transaction<'_>, label: LabelId, me: &str) -> Result<bool> {
    let unsettled: bool = tx.query_row(
        &format!(
            "SELECT (SELECT kind FROM labels WHERE id = ?1) = 'mine'
                    OR EXISTS (SELECT 1 FROM pr_labels m
                               JOIN prs p ON p.repo = m.repo AND p.number = m.number
                               WHERE m.label_id = ?1 AND NOT {})",
            settled("?2")
        ),
        params![label, me],
        |row| row.get(0),
    )?;
    if unsettled {
        return Ok(false);
    }
    close(tx, label, "done")
}

/// Closes every open review label that holds `key` and has only settled
/// members: the check each write that can settle a member runs.
pub(crate) fn close_settled(tx: &Transaction<'_>, key: &PrKey, me: &str) -> Result<()> {
    let open = tx
        .prepare_cached(
            "SELECT l.label_id FROM pr_labels l JOIN labels b ON b.id = l.label_id
             WHERE l.repo = ?1 AND l.number = ?2 AND b.closed_at IS NULL
                   AND b.kind = 'review'
             ORDER BY l.label_id",
        )?
        .query_map(params![key.repo.to_string(), key.number], |row| {
            row.get::<_, LabelId>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for label in open {
        close_if_settled(tx, label, me)?;
    }
    Ok(())
}

/// The open label `key` is in, if any.
fn membership(conn: &rusqlite::Connection, key: &PrKey) -> Result<Option<Membership>> {
    Ok(conn
        .query_row(
            "SELECT m.label_id, b.name, b.kind, m.seq
             FROM pr_labels m JOIN labels b ON b.id = m.label_id
             WHERE m.repo = ?1 AND m.number = ?2 AND NOT m.released",
            params![key.repo.to_string(), key.number],
            |row| {
                Ok(Membership {
                    label: row.get(0)?,
                    name: row.get(1)?,
                    kind: LabelKind::parse(&row.get::<_, String>(2)?),
                    seq: row.get(3)?,
                })
            },
        )
        .optional()?)
}

/// What [`insert_member`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Joined {
    /// It was a member already.
    Already,
    /// The label isn't open, so it took nothing: a closed label's rows are
    /// its history.
    Shut,
    /// It joined, last in paste order, leaving the label it was in, if any.
    New(Option<MovedPr>),
}

/// Adds `key` to the open `label`, last in paste order unless it's a
/// member. A PR is in one open label at most, so it leaves the one it was
/// in, whose label pin ends unless `label` holds it; the caller pins it
/// again and runs the settle check on the label it left. A label closed
/// meanwhile (between intake opening it and writing its PRs) takes
/// nothing, and the PR stays where it is.
fn insert_member(tx: &Transaction<'_>, label: LabelId, key: &PrKey) -> Result<Joined> {
    let open: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM labels WHERE id = ?1 AND closed_at IS NULL)",
        [label],
        |row| row.get(0),
    )?;
    if !open {
        return Ok(Joined::Shut);
    }
    let moved = match membership(tx, key)? {
        Some(now) if now.label == label => return Ok(Joined::Already),
        Some(now) => {
            tx.execute(
                "DELETE FROM pr_labels WHERE label_id = ?1 AND repo = ?2 AND number = ?3",
                params![now.label, key.repo.to_string(), key.number],
            )?;
            Some(MovedPr {
                key: key.clone(),
                from: now.label,
                name: now.name,
                seq: now.seq,
            })
        }
        None => None,
    };
    tx.execute(
        &format!(
            "INSERT INTO pr_labels (label_id, repo, number, added_at, seq, released)
             VALUES (?1, ?2, ?3, {NOW},
                     (SELECT coalesce(max(seq), 0) + 1 FROM pr_labels WHERE label_id = ?1), 0)
             ON CONFLICT (label_id, repo, number) DO UPDATE
             SET released = 0, added_at = excluded.added_at, seq = excluded.seq"
        ),
        params![label, key.repo.to_string(), key.number],
    )?;
    if moved.is_some() {
        unpin_unheld(tx, key)?;
    }
    Ok(Joined::New(moved))
}

/// Puts `key` back in `label` at `seq`, the place it had. Another member may
/// have that place since, as a new one takes the first after the last left:
/// it goes to the next, with those right behind it, so no two share one and
/// the PR put back comes before what joined after it. `false`, changing
/// nothing, if the label isn't open or the PR isn't tracked, or it's in an
/// open label already.
fn put_at(tx: &Transaction<'_>, label: LabelId, key: &PrKey, seq: i64) -> Result<bool> {
    let repo = key.repo.to_string();
    let inserted = tx.execute(
        &format!(
            "INSERT OR IGNORE INTO pr_labels (label_id, repo, number, added_at, seq, released)
             SELECT ?1, ?2, ?3, {NOW}, ?4, 0
             WHERE EXISTS (SELECT 1 FROM prs WHERE repo = ?2 AND number = ?3)
                   AND EXISTS (SELECT 1 FROM labels WHERE id = ?1 AND closed_at IS NULL)"
        ),
        params![label, repo, key.number, seq],
    )?;
    if inserted == 0 {
        return Ok(false);
    }
    let behind: Vec<i64> = tx
        .prepare_cached(
            "SELECT DISTINCT seq FROM pr_labels
             WHERE label_id = ?1 AND seq >= ?2 AND NOT (repo = ?3 AND number = ?4)
             ORDER BY seq",
        )?
        .query_map(params![label, seq, repo, key.number], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let in_the_way = behind
        .iter()
        .zip(seq..)
        .take_while(|(taken, place)| *taken == place)
        .last();
    if let Some((_, last)) = in_the_way {
        tx.execute(
            "UPDATE pr_labels SET seq = seq + 1
             WHERE label_id = ?1 AND seq BETWEEN ?2 AND ?3 AND NOT (repo = ?4 AND number = ?5)",
            params![label, seq, last, repo, key.number],
        )?;
    }
    Ok(true)
}

/// Runs the settle check on each label the `moved` PRs left, returning
/// those it closed.
fn settle_left(tx: &Transaction<'_>, moved: &[MovedPr], me: &str) -> Result<Vec<LabelId>> {
    let mut finished = Vec::new();
    for from in moved.iter().map(|m| m.from) {
        if !finished.contains(&from) && close_if_settled(tx, from, me)? {
            finished.push(from);
        }
    }
    Ok(finished)
}

/// Puts `moved` back in the labels they left, at their places, where
/// those are open and the PR is in no other open label, returning those
/// put back. A label the move closed (`finished`) opens again first, if
/// it still is closed for that and a PR it lost goes back, so it isn't
/// left open with only settled members.
fn put_back_moved(
    tx: &Transaction<'_>,
    moved: &[MovedPr],
    finished: &[LabelId],
    me: &str,
) -> Result<Vec<PrKey>> {
    for label in finished {
        let mut returns = false;
        for back in moved.iter().filter(|m| m.from == *label) {
            if membership(tx, &back.key)?.is_none() {
                returns = true;
                break;
            }
        }
        if !returns {
            continue;
        }
        let done: bool = tx
            .query_row(
                "SELECT closed_why = 'done' FROM labels WHERE id = ?1",
                [label],
                |row| Ok(row.get::<_, Option<bool>>(0)?.unwrap_or(false)),
            )
            .optional()?
            .unwrap_or(false);
        if done {
            reopen(tx, *label, me)?;
        }
    }
    let mut put = Vec::new();
    for back in moved {
        if membership(tx, &back.key)?.is_some() {
            continue;
        }
        let inserted = put_at(tx, back.from, &back.key, back.seq)?;
        pin(tx, &back.key, me)?;
        if inserted {
            put.push(back.key.clone());
        }
    }
    Ok(put)
}

fn label_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Label> {
    let why: Option<String> = row.get(5)?;
    Ok(Label {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: LabelKind::parse(&row.get::<_, String>(7)?),
        source: row.get(2)?,
        created_at: row.get(3)?,
        closed_at: row.get(4)?,
        closed_why: why.as_deref().map(|why| match why {
            "done" => ClosedWhy::Done,
            _ => ClosedWhy::You,
        }),
        members: row.get(6)?,
    })
}

const LABEL_COLUMNS: &str = "b.id, b.name, b.source, b.created_at, b.closed_at, b.closed_why,
    (SELECT count(*) FROM pr_labels m WHERE m.label_id = b.id), b.kind";

impl Store {
    /// The open label named `name` ignoring case, or else a new one of
    /// `kind` from `source`: a closed label's name is free. A label found
    /// keeps its own kind, which [`Store::label`] reads.
    pub fn create_or_reuse_label(
        &mut self,
        name: &LabelName,
        source: Option<&str>,
        kind: LabelKind,
    ) -> Result<(LabelId, Reused)> {
        let tx = self.conn.transaction()?;
        let found: Option<LabelId> = tx
            .query_row(
                "SELECT id FROM labels WHERE name_key = ?1 AND closed_at IS NULL",
                [name.key()],
                |row| row.get(0),
            )
            .optional()?;
        let result = if let Some(id) = found {
            (id, Reused::Open)
        } else {
            (new_label(&tx, name, source, kind)?, Reused::New)
        };
        tx.commit()
            .wrap_err_with(|| format!("creating the label {name}"))?;
        Ok(result)
    }

    /// Renames `label`. Names are unique ignoring case among open labels,
    /// so an open label can't take another's; a closed one, history, can
    /// take any. A label can change the case of its own.
    pub fn rename_label(&mut self, label: LabelId, name: &LabelName) -> Result<Renamed> {
        let tx = self.conn.transaction()?;
        let other: Option<LabelId> = tx
            .query_row(
                "SELECT o.id FROM labels o, labels b
                 WHERE b.id = ?2 AND b.closed_at IS NULL
                       AND o.name_key = ?1 AND o.id != b.id AND o.closed_at IS NULL",
                params![name.key(), label],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(other) = other {
            return Ok(Renamed::Taken(other));
        }
        let changed = tx.execute(
            "UPDATE labels SET name = ?2, name_key = ?3 WHERE id = ?1",
            params![label, name.as_str(), name.key()],
        )?;
        tx.commit()
            .wrap_err_with(|| format!("renaming the label to {name}"))?;
        Ok(if changed == 1 {
            Renamed::Done
        } else {
            Renamed::NotFound
        })
    }

    /// Merges the open `from` into the open `into`: `from`'s members join
    /// `into` after its own, in their paste order, and `from` is deleted.
    /// Members are pinned under their kind's cap. Labels of different
    /// kinds aren't merged, and a closed label either side is
    /// [`Merged::NotFound`].
    pub fn merge_label(&mut self, from: LabelId, into: LabelId, me: &str) -> Result<Merged> {
        let tx = self.conn.transaction()?;
        let read = |id: LabelId| {
            tx.query_row(
                "SELECT kind, closed_at IS NULL FROM labels WHERE id = ?1",
                [id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()
        };
        let (Some((from_kind, true)), Some((into_kind, true))) = (read(from)?, read(into)?) else {
            return Ok(Merged::NotFound);
        };
        if from_kind != into_kind || from == into {
            return Ok(if from == into {
                Merged::Done { moved: 0 }
            } else {
                Merged::OtherKind
            });
        }
        let members = members_of(&tx, from)?;
        let mut moved = 0;
        for member in &members {
            if matches!(insert_member(&tx, into, member)?, Joined::New(_)) {
                moved += 1;
            }
        }
        tx.execute("DELETE FROM labels WHERE id = ?1", [from])?;
        for member in &members {
            unpin_unheld(&tx, member)?;
            pin(&tx, member, me)?;
        }
        tx.commit().wrap_err("merging labels")?;
        Ok(Merged::Done { moved })
    }

    /// Closes `label` by hand. Its members keep it; those no other open label
    /// holds stop being label-pinned. `false` if it isn't open.
    pub fn close_label(&mut self, label: LabelId) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let closed = close(&tx, label, "you")?;
        tx.commit().wrap_err("closing a label")?;
        Ok(closed)
    }

    /// Opens `label` again, taking back the members it released that are
    /// in no other open label now, and pins them for `me`, in paste order,
    /// until their kind's cap. `None`, changing nothing, if another open
    /// label has its name now.
    pub fn reopen_label(&mut self, label: LabelId, me: &str) -> Result<Option<LabelPins>> {
        let tx = self.conn.transaction()?;
        let pins = reopen(&tx, label, me)?;
        tx.commit().wrap_err("reopening a label")?;
        Ok(pins)
    }

    /// Drops `label` and its memberships, ending the label pins of members
    /// no other open label holds. Nothing else of the PRs changes. `false`
    /// if there's no such label.
    pub fn delete_label(&mut self, label: LabelId) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let members = members_of(&tx, label)?;
        let deleted = tx.execute("DELETE FROM labels WHERE id = ?1", [label])?;
        for member in &members {
            unpin_unheld(&tx, member)?;
        }
        tx.commit().wrap_err("deleting a label")?;
        Ok(deleted == 1)
    }

    /// `label`, if it exists.
    pub fn label(&self, label: LabelId) -> Result<Option<Label>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {LABEL_COLUMNS} FROM labels b WHERE b.id = ?1"),
                [label],
                label_row,
            )
            .optional()?)
    }

    /// The open label named `name`, ignoring case, if there is one.
    pub fn label_named(&self, name: &LabelName) -> Result<Option<Label>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {LABEL_COLUMNS} FROM labels b
                     WHERE b.name_key = ?1 AND b.closed_at IS NULL"
                ),
                [name.key()],
                label_row,
            )
            .optional()?)
    }

    /// The open label each PR in one is in, for the index's rows.
    pub fn open_memberships(&self) -> Result<HashMap<PrKey, (LabelId, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.repo, m.number, b.id, b.name
             FROM pr_labels m JOIN labels b ON b.id = m.label_id
             WHERE b.closed_at IS NULL AND NOT m.released",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, LabelId>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = HashMap::with_capacity(rows.len());
        for (repo, number, id, name) in rows {
            out.insert(key(&repo, number)?, (id, name));
        }
        Ok(out)
    }

    /// The open label `key` is in, if any.
    pub fn membership(&self, key: &PrKey) -> Result<Option<Membership>> {
        membership(&self.conn, key)
    }

    /// The other tracked PRs in `key`'s GitHub stack, as last polled, that
    /// adding `key` to the group named `name` concerns: those not found
    /// merged, closed or gone, not archived, and of `kind` for `me` (by
    /// `me` for [`LabelKind::Mine`], by others for [`LabelKind::Review`]).
    /// A member in no group, in the one `key` is in now, or in `name`
    /// already goes with it. One in another group stays there, so a stack
    /// split between groups stays split. Both are empty when `key` is in
    /// no stack.
    pub fn stack_to_add(
        &self,
        key: &PrKey,
        name: &LabelName,
        kind: LabelKind,
        me: &str,
    ) -> Result<StackToAdd> {
        let into = self.label_named(name)?.map(|label| label.id);
        stack_to_add(&self.conn, key, into, kind, me)
    }

    /// [`Store::stack_to_add`] for `key` where it is: the members that join
    /// its group, whatever that's called by now, or that are in it already.
    pub fn rest_of_stack(&self, key: &PrKey, kind: LabelKind, me: &str) -> Result<StackToAdd> {
        stack_to_add(&self.conn, key, None, kind, me)
    }

    /// Adds your PR `key`, and up to `most - 1` of your other open PRs of
    /// its GitHub stack the store tracks, to the group of your PRs named
    /// `name`, in one transaction: an open group of that name, ignoring
    /// case, is reused, and otherwise a new one is created. The PR moves
    /// from another group, with the stack members in that one or in none;
    /// the others stay, as [`Store::stack_to_add`] says, and a
    /// group of reviews it leaves closes if only settled members are left. A group of reviews of that name refuses it.
    /// Nothing is queued: `labels add` and the index's "+ group" add your
    /// PRs here, never through intake.
    pub fn add_mine(
        &mut self,
        key: &PrKey,
        name: &LabelName,
        me: &str,
        most: usize,
    ) -> Result<MineAdd> {
        let tx = self.conn.transaction()?;
        let added = add_mine(&tx, key, name, me, most)?;
        if matches!(added, MineAdd::Added(_)) {
            tx.commit()
                .wrap_err_with(|| format!("adding {} to a group of your PRs", key.url()))?;
        }
        Ok(added)
    }

    /// [`Store::add_mine`] of a PR just `read` from GitHub by a command,
    /// which records it first, as [`Store::record_labelled_summary`] does,
    /// unless the store tracks it: a `serve` may have recorded it since the
    /// command looked, with a baseline that's to stay. All in one
    /// transaction, and nothing is written unless it's added.
    pub fn record_and_add_mine(
        &mut self,
        read: &ReadPr<'_>,
        name: &LabelName,
        me: &str,
        most: usize,
    ) -> Result<MineAdd> {
        let key = &read.snapshot.key;
        // Immediate: it writes by what it reads first, and waits its turn
        // rather than fail when `serve` writes in between.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if self.pr_summary(key)?.is_none() {
            if read.closed.is_none() {
                self.forget_closed(key)?;
            }
            record(&tx, read, me, &[], crate::Fetched::Summary)?;
        }
        let added = add_mine(&tx, key, name, me, most)?;
        if matches!(added, MineAdd::Added(_)) {
            tx.commit()
                .wrap_err_with(|| format!("adding {} to a group of your PRs", key.url()))?;
        }
        Ok(added)
    }

    /// The Undo of adding `keys` to `label`: takes them out again, puts
    /// back the PRs the add moved from other labels (`undo.moved`, opening
    /// again a label the move closed, as `undo.finished` says), ends the
    /// label pins no open label holds, and puts the label back as it `was`.
    /// A label the add created is deleted unless something else is in it
    /// now, and one the add closed (`undo.closed`, every member being
    /// settled) opens again, pinning its members under their kind's cap,
    /// if it's still closed for that. Taking members out never closes it,
    /// as removing one does: it was open with them before the add. The
    /// moved PRs go back even if the label is gone.
    pub fn undo_add(
        &mut self,
        label: LabelId,
        keys: &[PrKey],
        was: LabelWas,
        undo: &AddUndo,
        me: &str,
    ) -> Result<AddUndone> {
        let tx = self.conn.transaction()?;
        let found: Option<(bool, Option<String>)> = tx
            .query_row(
                "SELECT closed_at IS NULL, closed_why FROM labels WHERE id = ?1",
                [label],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((open, why)) = found else {
            // Nothing else would put them back.
            let back = put_back_moved(&tx, &undo.moved, &undo.finished, me)?;
            tx.commit().wrap_err("undoing an add to a label")?;
            return Ok(AddUndone { label: None, back });
        };
        // The add itself finished the label: its rows were released with
        // the rest, and come out. A label closed since keeps them as its
        // history.
        let reopens = undo.closed && !open && why.as_deref() == Some("done");
        for key in keys {
            tx.execute(
                "DELETE FROM pr_labels WHERE label_id = ?1 AND repo = ?2 AND number = ?3
                   AND (?4 OR NOT released)",
                params![label, key.repo.to_string(), key.number, reopens],
            )?;
            unpin_unheld(&tx, key)?;
        }
        let back = put_back_moved(&tx, &undo.moved, &undo.finished, me)?;
        let undone = match was {
            LabelWas::New if members_of(&tx, label)?.is_empty() => {
                tx.execute("DELETE FROM labels WHERE id = ?1", [label])?;
                UndoneAdd::Deleted
            }
            // Not if another open label has its name now.
            LabelWas::Open if reopens && reopen(&tx, label, me)?.is_some() => UndoneAdd::Reopened,
            LabelWas::New | LabelWas::Open => UndoneAdd::Members,
        };
        tx.commit().wrap_err("undoing an add to a label")?;
        Ok(AddUndone {
            label: Some(undone),
            back,
        })
    }

    /// The open labels, most recently created first, or with `closed` the
    /// closed ones, most recently closed first.
    pub fn labels(&self, closed: bool) -> Result<Vec<Label>> {
        let order = if closed {
            "b.closed_at DESC, b.id DESC"
        } else {
            "b.created_at DESC, b.id DESC"
        };
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {LABEL_COLUMNS} FROM labels b
             WHERE (b.closed_at IS NOT NULL) = ?1 ORDER BY {order}"
        ))?;
        let labels = stmt
            .query_map([closed], label_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(labels)
    }

    /// Stores `snapshot`, a summary, as [`Store::record_summary`] does,
    /// adds its PR to the open `label`, if given, and pins it by a label if
    /// it's in an open one and qualifies, under [`MAX_LABEL_PINNED`], in one
    /// transaction. A PR found merged or closed (`closed`) is stored not
    /// open, with how. The PR is stored whatever the cap says;
    /// [`LabelPin::OverCap`] means only that it isn't polled. A new member
    /// goes last in paste order, leaving the label it was in, if any.
    ///
    /// A label closes when everything in it is settled only when
    /// [`Store::close_if_settled`] says so, which intake runs after its last
    /// PR, for the label and those its PRs left.
    pub fn record_labelled_summary(
        &mut self,
        snapshot: &PrSnapshot,
        closed: Option<ClosedAs>,
        me: &str,
        profile: &str,
        triggers: &[Trigger],
        label: Option<LabelId>,
    ) -> Result<LabelPin> {
        let fetched = crate::Fetched::Summary;
        self.record_labelled_with(snapshot, closed, (me, profile), triggers, label, fetched)
    }

    /// [`Store::record_labelled_summary`] of a PR whose every comment body
    /// and hunk has been fetched, stored as `Store::record_whole` stores
    /// one. For test fixtures and the dashboard demo only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_whole_labelled(
        &mut self,
        snapshot: &PrSnapshot,
        closed: Option<ClosedAs>,
        me: &str,
        profile: &str,
        triggers: &[Trigger],
        label: Option<LabelId>,
    ) -> Result<LabelPin> {
        let fetched = crate::Fetched::Full;
        self.record_labelled_with(snapshot, closed, (me, profile), triggers, label, fetched)
    }

    fn record_labelled_with(
        &mut self,
        snapshot: &PrSnapshot,
        closed: Option<ClosedAs>,
        (me, profile): (&str, &str),
        triggers: &[Trigger],
        label: Option<LabelId>,
        fetched: crate::Fetched,
    ) -> Result<LabelPin> {
        let tx = self.conn.transaction()?;
        let read = ReadPr {
            snapshot,
            closed,
            profile,
        };
        record(&tx, &read, me, triggers, fetched)?;
        if let Some(label) = label {
            insert_member(&tx, label, &snapshot.key)?;
        }
        let pinned = pin(&tx, &snapshot.key, me)?;
        tx.commit()
            .wrap_err_with(|| format!("recording {} in its labels", snapshot.key.url()))?;
        Ok(pinned)
    }

    /// Adds your PR, just `read` from GitHub, to the group of your PRs
    /// `name`, creating it if no open one has the name, unless the PR is in
    /// an open group. It's recorded as read, but one the store tracks keeps
    /// its conversation if it has ended, and if it's still polled is left
    /// for the next poll to find what's new in. All of that is decided and
    /// done in one transaction, as a running `serve` may write meanwhile.
    pub fn import_mine(
        &mut self,
        read: &ReadPr<'_>,
        name: &LabelName,
        me: &str,
    ) -> Result<MineImport> {
        let key = &read.snapshot.key;
        // Immediate: it writes by what it reads first.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if let Some(now) = membership(&tx, key)? {
            return Ok(MineImport::Grouped(now.name));
        }
        let (label, created) = match self.label_named(name)? {
            Some(label) if label.kind != LabelKind::Mine => {
                return Ok(MineImport::OtherKind(label));
            }
            Some(label) => (label.id, false),
            None => (new_label(&tx, name, None, LabelKind::Mine)?, true),
        };
        match read.closed {
            Some(how) if self.pr_summary(key)?.is_some() => end(&tx, key, how)?,
            Some(_) => record(&tx, read, me, &[], crate::Fetched::Summary)?,
            None if self.is_polled(key, None)? => {}
            None => {
                self.forget_closed(key)?;
                let triggers = detect(me, self.known(key)?.as_ref(), read.snapshot);
                record(&tx, read, me, &triggers, crate::Fetched::Summary)?;
            }
        }
        insert_member(&tx, label, key)?;
        let pinned = pin(&tx, key, me)?;
        tx.commit()
            .wrap_err_with(|| format!("importing {}", key.url()))?;
        Ok(MineImport::Added { created, pinned })
    }

    /// Adds a merged or closed PR to the open `label` from its brief, as
    /// [`Store::record_labelled_summary`] does from a summary, without the
    /// conversation: a PR already tracked keeps what's stored (its body,
    /// threads and comment baseline) and is only marked not open, how.
    /// One not tracked is stored from `brief` and marked partial, so it has
    /// no baseline for [`Store::known`] until a full write.
    pub fn record_labelled_closed(
        &mut self,
        brief: &PrSnapshot,
        how: ClosedAs,
        me: &str,
        profile: &str,
        label: LabelId,
    ) -> Result<LabelPin> {
        let key = &brief.key;
        let tx = self.conn.transaction()?;
        let tracked: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM prs WHERE repo = ?1 AND number = ?2)",
            params![key.repo.to_string(), key.number],
            |row| row.get(0),
        )?;
        if !tracked {
            crate::write_snapshot(&tx, brief, me, profile, crate::Fetched::Full)?;
            crate::hold::skip_own(&tx, brief, me)?;
            tx.execute(
                "UPDATE prs SET partial = 1 WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
            )?;
        }
        end(&tx, key, how)?;
        insert_member(&tx, label, key)?;
        let pinned = pin(&tx, key, me)?;
        tx.commit()
            .wrap_err_with(|| format!("recording {} in its labels", key.url()))?;
        Ok(pinned)
    }

    /// Adds the tracked PR `key` to the open `label` as the last in paste
    /// order, leaving the label it was in, if any, and pins it if it
    /// qualifies. `None` if the PR doesn't exist or the label isn't open.
    pub fn add_member(
        &mut self,
        label: LabelId,
        key: &PrKey,
        me: &str,
    ) -> Result<Option<LabelPin>> {
        let tx = self.conn.transaction()?;
        let both: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM labels WHERE id = ?1 AND closed_at IS NULL)
                    AND EXISTS (SELECT 1 FROM prs WHERE repo = ?2 AND number = ?3)",
            params![label, key.repo.to_string(), key.number],
            |row| row.get(0),
        )?;
        if !both {
            return Ok(None);
        }
        insert_member(&tx, label, key)?;
        let pinned = pin(&tx, key, me)?;
        tx.commit()
            .wrap_err_with(|| format!("adding {} to a label", key.url()))?;
        Ok(Some(pinned))
    }

    /// Removes `key` from `label`. Its label pin ends unless another open
    /// label holds it, and the label closes if that leaves only settled
    /// members, or none.
    pub fn remove_member(&mut self, label: LabelId, key: &PrKey, me: &str) -> Result<Removal> {
        let tx = self.conn.transaction()?;
        let removed = tx.execute(
            "DELETE FROM pr_labels
             WHERE label_id = ?1 AND repo = ?2 AND number = ?3 AND NOT released",
            params![label, key.repo.to_string(), key.number],
        )?;
        if removed == 0 {
            return Ok(Removal::NotAMember);
        }
        unpin_unheld(&tx, key)?;
        let label_closed = close_if_settled(&tx, label, me)?;
        tx.commit()
            .wrap_err_with(|| format!("removing {} from a label", key.url()))?;
        Ok(Removal::Removed { label_closed })
    }

    /// `key`'s place in `label`'s paste order, if it's a member.
    pub fn member_seq(&self, label: LabelId, key: &PrKey) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT seq FROM pr_labels WHERE label_id = ?1 AND repo = ?2 AND number = ?3",
                params![label, key.repo.to_string(), key.number],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Puts `key` back in `label` at paste order `seq`: the Undo after
    /// [`Store::remove_member`]. With `closed_by_removal`, as that call
    /// reported, and the label still closed `done`, the label opens again,
    /// taking back the members it released, under their kind's cap; then
    /// `key` is pinned as [`Store::add_member`] does. A PR that has joined
    /// another open label since stays there, and the label its removal
    /// closed stays closed rather than open with only settled members;
    /// nothing joins a closed label. `None` if the label or the PR is gone.
    pub fn restore_member(
        &mut self,
        label: LabelId,
        key: &PrKey,
        seq: i64,
        closed_by_removal: bool,
        me: &str,
    ) -> Result<Option<Restored>> {
        let tx = self.conn.transaction()?;
        let found: Option<bool> = tx
            .query_row(
                "SELECT b.closed_why = 'done' FROM labels b, prs p
                 WHERE b.id = ?1 AND p.repo = ?2 AND p.number = ?3",
                params![label, key.repo.to_string(), key.number],
                |row| Ok(row.get::<_, Option<bool>>(0)?.unwrap_or(false)),
            )
            .optional()?;
        let Some(closed_done) = found else {
            return Ok(None);
        };
        let restored = match membership(&tx, key)? {
            Some(now) if now.label == label => Restored::Back(pin(&tx, key, me)?),
            Some(now) => Restored::Elsewhere(now.name),
            None => {
                if closed_by_removal && closed_done {
                    reopen(&tx, label, me)?;
                }
                if put_at(&tx, label, key, seq)? {
                    Restored::Back(pin(&tx, key, me)?)
                } else {
                    Restored::Shut
                }
            }
        };
        tx.commit()
            .wrap_err_with(|| format!("putting {} back in its label", key.url()))?;
        Ok(Some(restored))
    }

    /// Takes every member of `label` that a refresh last found merged,
    /// closed or gone out of it at once: Clear merged & closed, on a label
    /// of your own PRs. Their pins have ended already. Returns each with
    /// its place in paste order, for [`Store::restore_cleared`]. The label
    /// stays open, even if that empties it.
    pub fn clear_finished(&mut self, label: LabelId) -> Result<Vec<(PrKey, i64)>> {
        let tx = self.conn.transaction()?;
        let cleared = take_finished(&tx, label)?;
        tx.commit().wrap_err("clearing merged and closed PRs")?;
        Ok(cleared)
    }

    /// [`Store::clear_finished`] for every open label of your PRs at once,
    /// in one transaction: each that had some, newest first, with what it
    /// lost, for [`Store::restore_cleared`].
    pub fn clear_all_finished(&mut self) -> Result<Vec<Cleared>> {
        let tx = self.conn.transaction()?;
        let labels: Vec<(LabelId, String)> = tx
            .prepare_cached(
                "SELECT id, name FROM labels WHERE closed_at IS NULL AND kind = ?1
                 ORDER BY created_at DESC, id DESC",
            )?
            .query_map([LabelKind::Mine.as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut cleared = Vec::new();
        for (label, name) in labels {
            let members = take_finished(&tx, label)?;
            if !members.is_empty() {
                cleared.push(Cleared {
                    label,
                    name,
                    members,
                });
            }
        }
        tx.commit()
            .wrap_err("clearing merged and closed PRs from your groups")?;
        Ok(cleared)
    }

    /// Puts what a clear took out back in each label, at its place in paste
    /// order, all in one transaction: the Undo after [`Store::clear_finished`]
    /// and [`Store::clear_all_finished`]. Each PR is pinned again if it
    /// qualifies, which a merged or closed one doesn't. One that has joined
    /// another open label since stays there, and nothing joins a closed
    /// label. How many went back to each of `cleared`, in order, or `None`
    /// for a label that's gone.
    pub fn restore_cleared(&mut self, cleared: &[Cleared], me: &str) -> Result<Vec<Option<usize>>> {
        let tx = self.conn.transaction()?;
        let mut restored = Vec::with_capacity(cleared.len());
        for Cleared { label, members, .. } in cleared {
            let found: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM labels WHERE id = ?1)",
                [label],
                |row| row.get(0),
            )?;
            let mut back = 0;
            for (key, seq) in members {
                if put_at(&tx, *label, key, *seq)? {
                    back += 1;
                }
                pin(&tx, key, me)?;
            }
            restored.push(found.then_some(back));
        }
        tx.commit().wrap_err("putting PRs back in their labels")?;
        Ok(restored)
    }

    /// How many queued, unstarted automatic reviews closing or deleting
    /// `label` drops: those of its members that aren't asking for you, that
    /// you haven't added by URL, and that are in no other open label, so
    /// nothing but the label made them stale.
    pub fn label_close_drops(&self, label: LabelId, me: &str) -> Result<u32> {
        Ok(self.conn.query_row(
            &format!(
                "SELECT count(*) FROM runs r
                 JOIN pr_labels m ON m.repo = r.repo AND m.number = r.number AND m.label_id = ?2
                 JOIN prs p ON p.repo = r.repo AND p.number = r.number
                 WHERE r.status = 'queued' AND r.kind = ?3 AND NOT r.by_hand
                       AND NOT p.reviewer AND NOT p.listed_author AND NOT {cleared}
                       AND p.pinned_at IS NULL
                       AND ({stale}) IS NULL
                       AND NOT EXISTS (
                           SELECT 1 FROM pr_labels o JOIN labels b ON b.id = o.label_id
                           WHERE o.repo = r.repo AND o.number = r.number
                                 AND o.label_id != ?2 AND b.closed_at IS NULL)",
                cleared = crate::overview::teammate_cleared(),
                stale = crate::runs::stale()
            ),
            params![me, label, RunKind::Review.as_str()],
            |row| row.get(0),
        )?)
    }

    /// Closes `label`, with `closed_why` `done`, if it's open and every
    /// member is settled: yours, merged, closed, gone or archived. `true` if
    /// it closed.
    pub fn close_if_settled(&mut self, label: LabelId, me: &str) -> Result<bool> {
        let tx = self.conn.transaction()?;
        let closed = close_if_settled(&tx, label, me)?;
        tx.commit().wrap_err("closing a settled label")?;
        Ok(closed)
    }

    /// Pins `key` by a label again, under [`MAX_LABEL_PINNED`], if it's in
    /// an open label and qualifies: the Poll again action, for a member whose
    /// pin ended because no profile covered it, or that was over the cap.
    pub fn label_repin(&mut self, key: &PrKey, me: &str) -> Result<LabelPin> {
        let tx = self.conn.transaction()?;
        let pinned = pin(&tx, key, me)?;
        tx.commit()
            .wrap_err_with(|| format!("pinning {} again", key.url()))?;
        Ok(pinned)
    }

    /// Whether `key` is in an open label, which counts as being asked to
    /// review it.
    pub fn in_open_label(&self, key: &PrKey) -> Result<bool> {
        Ok(self.conn.query_row(
            &format!("SELECT {}", in_open_label("?1", "?2")),
            params![key.repo.to_string(), key.number],
            |row| row.get(0),
        )?)
    }

    /// How many PRs are pinned by a review label, against
    /// [`MAX_LABEL_PINNED`].
    pub fn label_pinned_count(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM prs WHERE label_pinned_at IS NOT NULL",
            [],
            |row| row.get(0),
        )?)
    }

    /// How many of your PRs are pinned by a label of them, against
    /// [`MAX_MINE_PINNED`].
    pub fn mine_pinned_count(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM prs WHERE mine_pinned_at IS NOT NULL",
            [],
            |row| row.get(0),
        )?)
    }

    /// Whether a label, of either kind, pins `key`.
    pub fn is_label_pinned(&self, key: &PrKey) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT label_pinned_at IS NOT NULL OR mine_pinned_at IS NOT NULL
                 FROM prs WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// What stack arrangement reads of the tracked PR `key`, as last polled.
    pub fn stack_row(&self, key: &PrKey) -> Result<Option<StackRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT head_ref, base_ref, stack_number, stack_position, stack_size,
                        github_updated_at
                 FROM prs WHERE repo = ?1 AND number = ?2",
                params![key.repo.to_string(), key.number],
                |row| {
                    let place = stack_place(row.get(2)?, row.get(3)?, row.get(4)?);
                    Ok(StackRow {
                        key: key.clone(),
                        head_ref: row.get(0)?,
                        base_ref: row.get(1)?,
                        place,
                        updated_at: row.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// `label`'s members as the dashboard shows them, in paste order, with
    /// everything their rows on the index show. `ignore` is as
    /// [`Store::my_prs`] takes it.
    pub fn label_members(
        &self,
        label: LabelId,
        me: &str,
        ignore: &[String],
    ) -> Result<Vec<MemberRow>> {
        let mut owed: HashMap<PrKey, OwedReview> = self
            .owed(me, Scope::Label(label))?
            .into_iter()
            .map(|pr| (pr.key.clone(), pr))
            .collect();
        let mut mine: HashMap<PrKey, MyPr> = self
            .mine(me, ignore, Scope::Label(label))?
            .into_iter()
            .map(|pr| (pr.key.clone(), pr))
            .collect();
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, number, seq FROM pr_labels WHERE label_id = ?1 ORDER BY seq",
        )?;
        let places = stmt
            .query_map([label], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut members = Vec::with_capacity(places.len());
        for (repo, number, seq) in places {
            let pr = key(&repo, number)?;
            let member = match (owed.remove(&pr), mine.remove(&pr)) {
                (Some(pr), _) => Member::Owed(pr),
                (None, Some(pr)) => Member::Mine(pr),
                (None, None) => continue,
            };
            members.extend(self.member_row(member, seq, me)?);
        }
        Ok(members)
    }

    /// `member` as [`Store::label_members`] has it at `seq`, whether or not
    /// it's in a label. `None` if the PR isn't tracked.
    pub fn member_row(&self, member: Member, seq: i64, me: &str) -> Result<Option<MemberRow>> {
        let pr = member.key().clone();
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT p.closed_as, p.archived,
                    p.label_pinned_at IS NOT NULL OR p.mine_pinned_at IS NOT NULL,
                    p.pinned_at IS NOT NULL,
                    p.head_ref, p.base_ref, p.stack_number, p.stack_position, p.stack_size,
                    coalesce((SELECT c.head_sha = p.head_sha FROM runs c WHERE c.id = {current}), 0),
                    EXISTS (SELECT 1 FROM reviews v
                            WHERE v.repo = p.repo AND v.number = p.number
                                  AND v.commit_sha = p.head_sha AND NOT v.by_bot
                                  AND lower(v.author) = lower(?3)
                                  -- `STALE`'s rule: a thread reply is an empty COMMENTED
                                  -- review, which isn't reviewing the PR.
                                  AND (v.state IN ('APPROVED', 'CHANGES_REQUESTED')
                                       OR (v.state = 'COMMENTED'
                                           AND trim(v.body, ' ' || char(9, 10, 13)) != ''))),
                    p.uncovered_at IS NOT NULL, p.github_updated_at
             FROM prs p
             WHERE p.repo = ?1 AND p.number = ?2",
            current = current_run("p.repo", "p.number")
        ))?;
        let decided = self.decided(&pr, me)?;
        let row = stmt
            .query_row(params![pr.repo.to_string(), pr.number, me], |row| {
                let closed_as: Option<String> = row.get(0)?;
                let stack = stack_place(row.get(6)?, row.get(7)?, row.get(8)?);
                Ok((
                    closed_as,
                    MemberRow {
                        member,
                        closed_as: None,
                        archived: row.get(1)?,
                        label_pinned: row.get(2)?,
                        url_pinned: row.get(3)?,
                        head_ref: row.get(4)?,
                        base_ref: row.get(5)?,
                        stack,
                        seq,
                        decided_on_head: row.get(9)?,
                        posted_on_head: row.get(10)?,
                        uncovered: row.get(11)?,
                        updated_at: row.get(12)?,
                        decided,
                    },
                ))
            })
            .optional()?;
        let Some((closed_as, row)) = row else {
            return Ok(None);
        };
        let closed_as = closed_as
            .as_deref()
            .map(ClosedAs::parse)
            .transpose()
            .wrap_err_with(|| format!("reading how {} was closed", pr.url()))?;
        Ok(Some(MemberRow { closed_as, ..row }))
    }

    /// Records the login `serve` resolved at startup, for the commands that
    /// write the store without asking GitHub.
    pub fn set_viewer(&self, login: &str) -> Result<()> {
        self.set_poll_state(VIEWER_KEY, login)
    }

    /// The login `serve` last recorded with [`Store::set_viewer`].
    pub fn viewer(&self) -> Result<Option<String>> {
        self.poll_state(VIEWER_KEY)
    }

    /// Records `github.ignore_authors` as `serve` last loaded it, for the commands
    /// that read your PRs' states without the config.
    pub fn set_ignore_authors(&self, logins: &[String]) -> Result<()> {
        self.set_poll_state(IGNORE_AUTHORS_KEY, &serde_json::to_string(logins)?)
    }

    /// What `serve` last recorded with [`Store::set_ignore_authors`];
    /// empty if it never has.
    pub fn ignore_authors(&self) -> Result<Vec<String>> {
        match self.poll_state(IGNORE_AUTHORS_KEY)? {
            Some(text) => {
                serde_json::from_str(&text).wrap_err("reading the recorded ignore_authors")
            }
            None => Ok(Vec::new()),
        }
    }

    /// Records `poll.updated_within_days` as `serve` last loaded it, for the
    /// commands that say which PRs are polled without the config.
    pub fn set_window_default(&self, days: Option<u32>) -> Result<()> {
        self.set_poll_state(WINDOW_DEFAULT_KEY, &serde_json::to_string(&days)?)
    }

    /// The recency window in days as `serve` last had it: the one picked on
    /// the dashboard, else what [`Store::set_window_default`] recorded. No
    /// window if it never has.
    pub fn last_window(&self) -> Result<Option<u32>> {
        if let Some(choice) = self.window_choice()? {
            return Ok(choice.days());
        }
        match self.poll_state(WINDOW_DEFAULT_KEY)? {
            Some(text) => {
                serde_json::from_str(&text).wrap_err("reading the recorded recency window")
            }
            None => Ok(None),
        }
    }
}

/// [`Store::add_mine`], in a transaction, which the caller commits only if
/// it's added.
fn add_mine(
    tx: &Transaction<'_>,
    key: &PrKey,
    name: &LabelName,
    me: &str,
    most: usize,
) -> Result<MineAdd> {
    let author: Option<String> = tx
        .query_row(
            "SELECT author FROM prs WHERE repo = ?1 AND number = ?2",
            params![key.repo.to_string(), key.number],
            |row| row.get(0),
        )
        .optional()?;
    let Some(author) = author else {
        return Ok(MineAdd::NotTracked);
    };
    if LabelKind::of(&author, me) != LabelKind::Mine {
        return Ok(MineAdd::NotYours);
    }
    let found = tx
        .query_row(
            &format!(
                "SELECT {LABEL_COLUMNS} FROM labels b
                 WHERE b.name_key = ?1 AND b.closed_at IS NULL"
            ),
            [name.key()],
            label_row,
        )
        .optional()?;
    let (label, was) = match found {
        Some(label) if label.kind != LabelKind::Mine => return Ok(MineAdd::OtherKind(label)),
        Some(label) => (label.id, LabelWas::Open),
        None => {
            tx.execute(
                &format!(
                    "INSERT INTO labels (name, name_key, created_at, kind)
                     VALUES (?1, ?2, {NOW}, ?3)"
                ),
                params![name.as_str(), name.key(), LabelKind::Mine.as_str()],
            )?;
            (tx.last_insert_rowid(), LabelWas::New)
        }
    };
    let stack = stack_to_add(tx, key, Some(label), LabelKind::Mine, me)?;
    let mut keys = vec![key.clone()];
    keys.extend(stack.add.into_iter().take(most.saturating_sub(1)));
    let mut joined = Vec::new();
    let mut moved = Vec::new();
    let mut over_cap = 0;
    for pr in keys {
        let fresh = insert_member(tx, label, &pr)?;
        if pin(tx, &pr, me)? == LabelPin::OverCap {
            over_cap += 1;
        }
        if let Joined::New(left) = fresh {
            joined.push(pr);
            moved.extend(left);
        }
    }
    let finished = settle_left(tx, &moved, me)?;
    let name: String = tx.query_row("SELECT name FROM labels WHERE id = ?1", [label], |row| {
        row.get(0)
    })?;
    Ok(MineAdd::Added(MineAdded {
        label,
        name,
        was,
        joined,
        undo: AddUndo {
            moved,
            finished,
            // A group of your PRs never closes by itself.
            closed: false,
        },
        left: stack.left,
        over_cap,
    }))
}

/// Creates the open label `name`, which no open one has.
fn new_label(
    tx: &Transaction<'_>,
    name: &LabelName,
    source: Option<&str>,
    kind: LabelKind,
) -> Result<LabelId> {
    tx.execute(
        &format!(
            "INSERT INTO labels (name, name_key, source, created_at, kind)
             VALUES (?1, ?2, ?3, {NOW}, ?4)"
        ),
        params![
            name.as_str(),
            name.key(),
            source.and_then(clean_source),
            kind.as_str()
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Writes `read` as just fetched, `fetched` saying how much of it was, and
/// how it ended if it has.
fn record(
    tx: &Transaction<'_>,
    read: &ReadPr<'_>,
    me: &str,
    triggers: &[Trigger],
    fetched: crate::Fetched,
) -> Result<()> {
    let snapshot = read.snapshot;
    crate::write_snapshot(tx, snapshot, me, read.profile, fetched)?;
    crate::hold::skip_own(tx, snapshot, me)?;
    crate::log_triggers(tx, snapshot, triggers)?;
    if let Some(how) = read.closed {
        end(tx, &snapshot.key, how)?;
    }
    Ok(())
}

/// Marks `key` not open, and how it ended.
fn end(tx: &Transaction<'_>, key: &PrKey, how: ClosedAs) -> Result<()> {
    tx.execute(
        "UPDATE prs SET open = 0, pinned_at = NULL, label_pinned_at = NULL,
             mine_pinned_at = NULL, closed_as = ?3
         WHERE repo = ?1 AND number = ?2",
        params![key.repo.to_string(), key.number, how.as_str()],
    )?;
    Ok(())
}

/// [`Store::stack_to_add`], on the connection or in a transaction, `into`
/// being the group added to if it's open already.
fn stack_to_add(
    conn: &rusqlite::Connection,
    key: &PrKey,
    into: Option<LabelId>,
    kind: LabelKind,
    me: &str,
) -> Result<StackToAdd> {
    let current = membership(conn, key)?.map(|m| m.label);
    let mut stack = StackToAdd::default();
    for sibling in stack_siblings(conn, key, kind, me)? {
        match membership(conn, &sibling)? {
            Some(other) if ![into, current].contains(&Some(other.label)) => {
                stack.left.push(StackLeft {
                    key: sibling,
                    group: other.name,
                });
            }
            _ => stack.add.push(sibling),
        }
    }
    Ok(stack)
}

/// The other tracked PRs in `key`'s GitHub stack, bottom first: those not
/// found merged, closed or gone, not archived, and of `kind` for `me`.
fn stack_siblings(
    conn: &rusqlite::Connection,
    key: &PrKey,
    kind: LabelKind,
    me: &str,
) -> Result<Vec<PrKey>> {
    let author = match kind {
        LabelKind::Review => "!=",
        LabelKind::Mine => "=",
    };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT s.number FROM prs p
         JOIN prs s ON s.repo = p.repo AND s.stack_number = p.stack_number
                    AND s.number != p.number
         WHERE p.repo = ?1 AND p.number = ?2 AND p.stack_number IS NOT NULL
               AND s.closed_as IS NULL AND NOT s.archived
               AND lower(s.author) {author} lower(?3)
         ORDER BY s.stack_position, s.number"
    ))?;
    let numbers = stmt
        .query_map(params![key.repo.to_string(), key.number, me], |row| {
            row.get::<_, u32>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(numbers
        .into_iter()
        .map(|number| PrKey {
            repo: key.repo.clone(),
            number,
        })
        .collect())
}

const VIEWER_KEY: &str = "viewer_login";
const IGNORE_AUTHORS_KEY: &str = "ignore_authors";
/// `poll_state` key for the recency window the config sets.
const WINDOW_DEFAULT_KEY: &str = "updated_within_days";

/// Opens `label` again and takes back the members it released, but for
/// those in another open label now, whose rows it drops; then pins them.
/// `None`, changing nothing, if another open label has its name now.
fn reopen(tx: &Transaction<'_>, label: LabelId, me: &str) -> Result<Option<LabelPins>> {
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM labels o, labels b
                        WHERE b.id = ?1 AND o.id != b.id AND o.name_key = b.name_key
                              AND o.closed_at IS NULL)",
        [label],
        |row| row.get(0),
    )?;
    if taken {
        return Ok(None);
    }
    tx.execute(
        "UPDATE labels SET closed_at = NULL, closed_why = NULL WHERE id = ?1",
        [label],
    )?;
    tx.execute(
        "DELETE FROM pr_labels
         WHERE label_id = ?1 AND released
               AND EXISTS (SELECT 1 FROM pr_labels o
                           WHERE o.repo = pr_labels.repo AND o.number = pr_labels.number
                                 AND NOT o.released)",
        [label],
    )?;
    tx.execute(
        "UPDATE pr_labels SET released = 0 WHERE label_id = ?1",
        [label],
    )?;
    pin_members(tx, label, me).map(Some)
}

/// A member of a label: someone else's PR, or yours.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "built once per member per request, never stored in bulk"
)]
pub enum Member {
    Owed(OwedReview),
    Mine(MyPr),
}

impl Member {
    #[must_use]
    pub fn key(&self) -> &PrKey {
        match self {
            Self::Owed(pr) => &pr.key,
            Self::Mine(pr) => &pr.key,
        }
    }

    #[must_use]
    pub fn title(&self) -> &str {
        match self {
            Self::Owed(pr) => &pr.title,
            Self::Mine(pr) => &pr.title,
        }
    }
}

/// What Clear merged & closed took out of a label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    pub label: LabelId,
    pub name: String,
    /// Each PR with its place in paste order.
    pub members: Vec<(PrKey, i64)>,
}

/// Takes the members of `label` a refresh last found merged, closed or gone
/// out of it, and returns each with its place in paste order.
fn take_finished(tx: &Transaction<'_>, label: LabelId) -> Result<Vec<(PrKey, i64)>> {
    let rows = tx
        .prepare_cached(
            "SELECT m.repo, m.number, m.seq FROM pr_labels m
             JOIN prs p ON p.repo = m.repo AND p.number = m.number
             WHERE m.label_id = ?1 AND p.closed_as IS NOT NULL
             ORDER BY m.seq",
        )?
        .query_map([label], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut cleared = Vec::with_capacity(rows.len());
    for (repo, number, seq) in rows {
        let pr = key(&repo, number)?;
        tx.execute(
            "DELETE FROM pr_labels WHERE label_id = ?1 AND repo = ?2 AND number = ?3",
            params![label, repo, number],
        )?;
        unpin_unheld(tx, &pr)?;
        cleared.push((pr, seq));
    }
    Ok(cleared)
}

/// One member of a label, with what its row and its [`Progress`] need.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about the PR"
)]
pub struct MemberRow {
    /// Built as the index builds its rows, so a member's lead and counts
    /// can't disagree with its row there.
    pub member: Member,
    /// How a refresh last found it not open.
    pub closed_as: Option<ClosedAs>,
    pub archived: bool,
    /// Pinned by a label of its kind, and so polled.
    pub label_pinned: bool,
    /// Pinned by its URL.
    pub url_pinned: bool,
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
    /// GitHub's stack it was last polled in.
    pub stack: Option<StackPlace>,
    /// Its place in paste order.
    pub seq: i64,
    /// A refresh last found that no profile covers it.
    pub uncovered: bool,
    /// When GitHub last saw it change, as last polled, RFC 3339.
    pub updated_at: Option<String>,
    /// The drafts of its current run: see [`Store::row_facts`].
    pub decided: Option<Decided>,
    /// The current run reviewed the PR's head as it stands.
    pub decided_on_head: bool,
    /// You left a submitted review on the head that says something: it
    /// approves, requests changes, or comments with a body. A bare thread
    /// reply doesn't count.
    pub posted_on_head: bool,
}

impl Stackable for MemberRow {
    fn repo(&self) -> &RepoName {
        &self.member.key().repo
    }

    fn number(&self) -> u32 {
        self.member.key().number
    }

    fn head_ref(&self) -> Option<&str> {
        self.head_ref.as_deref()
    }

    fn base_ref(&self) -> Option<&str> {
        self.base_ref.as_deref()
    }

    fn stack(&self) -> Option<StackPlace> {
        self.stack
    }
}

/// Where a label's member stands, as last polled; exactly one per member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// You wrote it.
    Yours,
    Merged,
    /// Closed without merging, or gone.
    Closed,
    /// Your review of it is on GitHub, or its drafts were posted.
    Posted,
    Running,
    Queued,
    /// Queued, held by manual reviews or the `.claude` hold.
    Held,
    /// Its drafts wait for you.
    Drafted,
    /// Nothing has reviewed it, or you need to again.
    Left,
}

/// `row`'s [`Progress`]: the first of these that holds. `manual` is what
/// holds reviews, and `waiting` that a review of it is waiting out the
/// debounce's quiet period.
#[must_use]
pub fn progress(row: &MemberRow, manual: &ManualReviews, waiting: bool) -> Progress {
    let Member::Owed(pr) = &row.member else {
        return Progress::Yours;
    };
    match row.closed_as {
        Some(ClosedAs::Merged) => return Progress::Merged,
        Some(ClosedAs::Closed | ClosedAs::Gone) => return Progress::Closed,
        None => {}
    }
    let posted_drafts = row.decided_on_head && row.decided.as_ref().is_some_and(|d| d.posted > 0);
    if pr.approved_by_me || row.posted_on_head || posted_drafts {
        return Progress::Posted;
    }
    let status = pr.latest_status();
    if status == Some("running") {
        return Progress::Running;
    }
    let holding = pr.holding(manual);
    let queued = status == Some("queued");
    if waiting || (queued && holding != Holding::Held) {
        return Progress::Queued;
    }
    if queued {
        return Progress::Held;
    }
    let drafted = row.decided_on_head
        && row.decided.as_ref().is_some_and(|d| {
            d.pending + d.accepted > 0
                || d.submit_review()
                || d.pending + d.accepted + d.rejected + d.posted + d.dismissed == 0
        });
    if drafted {
        return Progress::Drafted;
    }
    Progress::Left
}

/// Whether your open PR is approved, a draft or not: what hiding approved
/// PRs hides.
#[must_use]
pub fn is_approved(pr: &MyPr) -> bool {
    matches!(
        pr.state.approval,
        Approval::Mergeable | Approval::Approved(_)
    )
}

#[cfg(test)]
mod tests {
    use sanic_core::pr::BodyState;
    use sanic_core::{
        hold::{Finding, HeadCheck},
        manual::OtherAuthors,
        pr::{Comment, Placement, Review, ReviewState, Thread},
        run::{
            Confidence, DraftComment, InlineComment, ReviewRequest, ReviewResult, ReviewTrigger,
            Severity, Side, Verdict,
        },
    };

    use super::*;
    use crate::{DraftStatus, Stale};

    const ME: &str = "me";
    const WINDOW: &str = "2026-09-09T00:00:00Z";

    fn key(number: u32) -> PrKey {
        PrKey {
            repo: RepoName::new("org", "repo"),
            number,
        }
    }

    /// A PR nobody asked you to review, quiet since before the window.
    fn snap(number: u32, author: &str) -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: key(number),
            title: format!("PR {number}"),
            body: String::new(),
            url: key(number).url(),
            author: author.into(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            is_draft: false,
            review_requested: false,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![],
            files: None,
            updated_at: Some("2020-01-01T00:00:00Z".into()),
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            in_progress: None,
            last_push: None,
            threads_complete: false,
            listed_author: false,
        }
    }

    #[test]
    fn partial_row_has_no_baseline_until_a_full_write() {
        let mut store = Store::open_in_memory().unwrap();
        let label = store
            .create_or_reuse_label(&LabelName::parse("Done").unwrap(), None, LabelKind::Review)
            .unwrap()
            .0;
        let mut brief = snap(1, "alice");
        brief.reviews = vec![review("bob", ReviewState::Approved, "ok", "h1")];
        store
            .record_labelled_closed(&brief, ClosedAs::Merged, ME, "default", label)
            .unwrap();
        // Stored: its title, reviews and how it closed are there.
        let summary = store.pr_summary(&key(1)).unwrap().unwrap();
        assert_eq!(summary.title, "PR 1");
        assert_eq!(summary.head_reviewers, ["bob"]);
        assert_eq!(store.closed_as(&key(1)).unwrap(), Some(ClosedAs::Merged));
        assert!(store.member_seq(label, &key(1)).unwrap().is_some());
        assert!(!store.is_label_pinned(&key(1)).unwrap());
        // But it's no baseline: reopened, it's first seen.
        assert_eq!(store.known(&key(1)).unwrap(), None);

        let mut full = snap(1, "alice");
        full.review_requested = true;
        store.record_whole(&full, ME, "default", &[]).unwrap();
        let known = store.known(&key(1)).unwrap().unwrap();
        assert!(known.review_requested);
    }

    #[test]
    fn record_labelled_closed_keeps_a_tracked_prs_threads() {
        let mut store = Store::open_in_memory().unwrap();
        let label = store
            .create_or_reuse_label(&LabelName::parse("Done").unwrap(), None, LabelKind::Review)
            .unwrap()
            .0;
        let mut full = snap(1, "alice");
        full.body = "The long description.".into();
        full.threads = vec![Thread {
            id: "t1".into(),
            path: Some("src/lib.rs".into()),
            line: Some(3),
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![Comment {
                id: "c1".into(),
                author: "bob".into(),
                body: "why?".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                url: None,
                by_bot: false,
                reacted_at: None,
                published_at: None,
                reactions: vec![],
                edited_at: None,
                body_state: BodyState::Current,
            }],
            first_id: None,
            complete: false,
        }];
        store.record_whole(&full, ME, "default", &[]).unwrap();

        let mut brief = snap(1, "alice");
        brief.title = "A newer title".into();
        store
            .record_labelled_closed(&brief, ClosedAs::Closed, ME, "default", label)
            .unwrap();

        assert_eq!(store.closed_as(&key(1)).unwrap(), Some(ClosedAs::Closed));
        assert!(store.member_seq(label, &key(1)).unwrap().is_some());
        // What's stored is what the full snapshot wrote, baseline included.
        let threads = store.threads(&key(1)).unwrap();
        assert_eq!(threads.iter().map(|t| t.comments.len()).sum::<usize>(), 1);
        let known = store.known(&key(1)).unwrap().unwrap();
        assert!(known.comment_ids.contains("c1"));
        assert_eq!(store.pr_summary(&key(1)).unwrap().unwrap().title, "PR 1");
    }

    fn review(author: &str, state: ReviewState, body: &str, commit: &str) -> Review {
        // GitHub's review ids are unique across PRs.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        Review {
            id: format!(
                "r{}",
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
            author: author.into(),
            state,
            body: body.into(),
            submitted_at: "2026-09-23T12:00:00Z".into(),
            commit: Some(commit.into()),
            by_bot: false,
        }
    }

    fn request(snap: &PrSnapshot) -> ReviewRequest {
        ReviewRequest {
            key: snap.key.clone(),
            author: snap.author.clone(),
            profile: "default".into(),
            head_sha: snap.head_sha.clone(),
            base_sha: snap.base_sha.clone(),
            trigger: ReviewTrigger::Requested,
        }
    }

    fn result(bodies: &[&str]) -> ReviewResult {
        ReviewResult {
            summary: "Fine.".into(),
            summary_note: None,
            verdict: Verdict::Comment,
            comments: (1..)
                .zip(bodies)
                .map(|(line, body)| DraftComment {
                    comment: InlineComment {
                        path: "src/lib.rs".into(),
                        line,
                        start_line: None,
                        side: Side::Right,
                        body: (*body).into(),
                        severity: Severity::Minor,
                        confidence: Confidence::High,
                        note: None,
                    },
                    unanchored: false,
                })
                .collect(),
            session_id: None,
            transcript_path: "t".into(),
            resumed_from: None,
        }
    }

    fn name(text: &str) -> LabelName {
        LabelName::parse(text).unwrap()
    }

    fn open(store: &mut Store, text: &str) -> LabelId {
        store
            .create_or_reuse_label(&name(text), None, LabelKind::Review)
            .unwrap()
            .0
    }

    /// Stores `snap` in the one of `labels` there is, if any, as intake
    /// does.
    fn add(store: &mut Store, snap: &PrSnapshot, labels: &[LabelId]) -> LabelPin {
        assert!(labels.len() <= 1, "a PR is in one label at most");
        store
            .record_whole_labelled(snap, None, ME, "default", &[], labels.first().copied())
            .unwrap()
    }

    fn label_pinned(store: &Store, number: u32) -> bool {
        store
            .conn
            .query_row(
                "SELECT label_pinned_at IS NOT NULL FROM prs
                 WHERE repo = 'org/repo' AND number = ?1",
                [number],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn pin_count(store: &Store) -> usize {
        store.pinned_prs().unwrap().len()
    }

    /// `snap` as a PR in a fresh label's first slot, queued, claimed and
    /// reviewed, with drafts for `bodies`.
    fn reviewed(store: &mut Store, snap: &PrSnapshot, bodies: &[&str]) -> i64 {
        let run = store.queue_review(&request(snap)).unwrap().unwrap();
        store.claim_run(run.id).unwrap();
        store.finish_review(run.id, &result(bodies)).unwrap();
        run.id
    }

    fn row(store: &Store, label: LabelId, number: u32) -> MemberRow {
        store
            .label_members(label, ME, &[])
            .unwrap()
            .into_iter()
            .find(|row| row.member.key() == &key(number))
            .unwrap()
    }

    fn progress_of(store: &Store, label: LabelId, number: u32) -> Progress {
        progress(&row(store, label, number), &ManualReviews::default(), false)
    }

    /// One label holding `snap`, for the progress tests.
    fn one(snap: &PrSnapshot) -> (Store, LabelId) {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "group");
        add(&mut store, snap, &[label]);
        (store, label)
    }

    #[test]
    fn progress_yours() {
        let (store, label) = one(&snap(1, "Me"));
        assert_eq!(progress_of(&store, label, 1), Progress::Yours);
        assert!(matches!(row(&store, label, 1).member, Member::Mine(_)));
    }

    #[test]
    fn progress_merged() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "group");
        add(&mut store, &snap(1, "alice"), &[label]);
        // Merged wins over a review of yours.
        add(&mut store, &snap(2, "alice"), &[label]);
        reviewed(&mut store, &snap(2, "alice"), &[]);
        // In before the merges finish the label, which then takes nothing.
        add(&mut store, &snap(3, "me"), &[label]);
        for n in [1, 2] {
            store.mark_closed(&key(n), ClosedAs::Merged, ME).unwrap();
            assert_eq!(progress_of(&store, label, n), Progress::Merged);
        }
        // Yours, merged, is still yours.
        store.mark_closed(&key(3), ClosedAs::Merged, ME).unwrap();
        assert_eq!(progress_of(&store, label, 3), Progress::Yours);
    }

    #[test]
    fn progress_closed() {
        let (mut store, label) = one(&snap(1, "alice"));
        store.mark_closed(&key(1), ClosedAs::Closed, ME).unwrap();
        let closed = row(&store, label, 1);
        assert_eq!(closed.closed_as, Some(ClosedAs::Closed));
        assert_eq!(
            progress(&closed, &ManualReviews::default(), false),
            Progress::Closed
        );
    }

    #[test]
    fn progress_gone() {
        let (mut store, label) = one(&snap(1, "alice"));
        store.mark_closed(&key(1), ClosedAs::Gone, ME).unwrap();
        assert_eq!(row(&store, label, 1).closed_as, Some(ClosedAs::Gone));
        assert_eq!(progress_of(&store, label, 1), Progress::Closed);
    }

    #[test]
    fn progress_posted_approval_stands() {
        let mut pr = snap(1, "alice");
        pr.reviews.push(review(ME, ReviewState::Approved, "", "h1"));
        let (store, label) = one(&pr);
        assert_eq!(progress_of(&store, label, 1), Progress::Posted);
    }

    #[test]
    fn progress_posted_review_on_head() {
        for (state, body, posted) in [
            (ReviewState::ChangesRequested, "", true),
            (ReviewState::Commented, "Looks odd.", true),
            (ReviewState::Commented, " \n\t", false),
            (ReviewState::Pending, "Looks odd.", false),
            (ReviewState::Dismissed, "Looks odd.", false),
        ] {
            let mut pr = snap(1, "alice");
            pr.reviews.push(review(ME, state, body, "h1"));
            let (store, label) = one(&pr);
            assert_eq!(
                row(&store, label, 1).posted_on_head,
                posted,
                "{state:?} {body:?}"
            );
            assert_eq!(
                progress_of(&store, label, 1) == Progress::Posted,
                posted,
                "{state:?} {body:?}"
            );
        }
        // Someone else's review isn't yours, and a bot's doesn't count.
        let mut pr = snap(1, "alice");
        pr.reviews
            .push(review("bob", ReviewState::Approved, "", "h1"));
        let mut bot = review(ME, ReviewState::Approved, "", "h1");
        bot.by_bot = true;
        pr.reviews.push(bot);
        let (store, label) = one(&pr);
        assert_eq!(progress_of(&store, label, 1), Progress::Left);
    }

    #[test]
    fn progress_posted_from_dashboard() {
        let (mut store, label) = one(&snap(1, "alice"));
        let run = reviewed(&mut store, &snap(1, "alice"), &["A"]);
        assert_eq!(progress_of(&store, label, 1), Progress::Drafted);
        let ids: Vec<i64> = store.drafts(run).unwrap().iter().map(|d| d.id).collect();
        store.mark_posted(&ids).unwrap();
        assert_eq!(progress_of(&store, label, 1), Progress::Posted);
        // Posted on an older head isn't posted on this one.
        let mut pushed = snap(1, "alice");
        pushed.head_sha = "h2".into();
        store.record_whole(&pushed, ME, "default", &[]).unwrap();
        assert_eq!(progress_of(&store, label, 1), Progress::Left);
    }

    #[test]
    fn progress_running() {
        let (mut store, label) = one(&snap(1, "alice"));
        let run = store
            .queue_review(&request(&snap(1, "alice")))
            .unwrap()
            .unwrap();
        store.claim_run(run.id).unwrap();
        assert_eq!(progress_of(&store, label, 1), Progress::Running);
    }

    #[test]
    fn progress_queued() {
        let (mut store, label) = one(&snap(1, "alice"));
        store.queue_review(&request(&snap(1, "alice"))).unwrap();
        store.check_all_heads();
        assert_eq!(progress_of(&store, label, 1), Progress::Queued);
    }

    #[test]
    fn progress_queued_waiting() {
        let (store, label) = one(&snap(1, "alice"));
        let waiting = row(&store, label, 1);
        assert_eq!(
            progress(&waiting, &ManualReviews::default(), false),
            Progress::Left
        );
        assert_eq!(
            progress(&waiting, &ManualReviews::default(), true),
            Progress::Queued
        );
    }

    #[test]
    fn progress_queued_check_only() {
        let (mut store, label) = one(&snap(1, "alice"));
        store.queue_review(&request(&snap(1, "alice"))).unwrap();
        // Its head isn't checked: that alone holds it, and it starts by
        // itself once the check is clean.
        let unchecked = row(&store, label, 1);
        assert_eq!(
            progress(&unchecked, &ManualReviews::default(), false),
            Progress::Queued
        );
        // Manual reviews hold it whatever its check says.
        assert_eq!(
            progress(&unchecked, &ManualReviews::runner(true), false),
            Progress::Held
        );
    }

    #[test]
    fn progress_held_manual() {
        let (mut store, label) = one(&snap(1, "alice"));
        store.queue_review(&request(&snap(1, "alice"))).unwrap();
        store.check_all_heads();
        let queued = row(&store, label, 1);
        assert_eq!(
            progress(&queued, &ManualReviews::runner(true), false),
            Progress::Held
        );
        assert_eq!(
            progress(&queued, &ManualReviews::runner(false), false),
            Progress::Queued
        );
    }

    #[test]
    fn progress_held_claude() {
        let (mut store, label) = one(&snap(1, "alice"));
        store.queue_review(&request(&snap(1, "alice"))).unwrap();
        let findings = [Finding::Path(".claude/skills/x.md".into())];
        store
            .record_check(&key(1), "b1", "h1", Ok(&findings))
            .unwrap();
        assert_eq!(progress_of(&store, label, 1), Progress::Held);
        // A failed check holds it too.
        let (mut store, label) = one(&snap(1, "alice"));
        store.queue_review(&request(&snap(1, "alice"))).unwrap();
        store
            .record_check(&key(1), "b1", "h1", Err("clone failed"))
            .unwrap();
        assert_eq!(progress_of(&store, label, 1), Progress::Held);
    }

    #[test]
    fn progress_drafted() {
        let (mut store, label) = one(&snap(1, "alice"));
        reviewed(&mut store, &snap(1, "alice"), &["A", "B"]);
        assert_eq!(progress_of(&store, label, 1), Progress::Drafted);
        let drafted = row(&store, label, 1);
        assert!(drafted.decided_on_head);
        assert_eq!(drafted.decided.unwrap().pending, 3);
    }

    #[test]
    fn progress_drafted_all_rejected() {
        let (mut store, label) = one(&snap(1, "alice"));
        let run = reviewed(&mut store, &snap(1, "alice"), &["A"]);
        for draft in store.drafts(run).unwrap() {
            store
                .set_draft_status(draft.id, DraftStatus::Rejected)
                .unwrap();
        }
        // The review is yours to write.
        assert_eq!(progress_of(&store, label, 1), Progress::Drafted);
        // Unless you already wrote one: then nothing is waiting.
        let mut pr = snap(1, "alice");
        pr.reviews
            .push(review(ME, ReviewState::Commented, "", "h1"));
        store.record_whole(&pr, ME, "default", &[]).unwrap();
        assert_eq!(progress_of(&store, label, 1), Progress::Left);
    }

    #[test]
    fn progress_drafted_summary_only() {
        let (mut store, label) = one(&snap(1, "alice"));
        let run = reviewed(&mut store, &snap(1, "alice"), &[]);
        assert_eq!(progress_of(&store, label, 1), Progress::Drafted);
        // With no drafts at all the summary still awaits your verdict.
        store
            .conn
            .execute("DELETE FROM drafts WHERE run_id = ?1", [run])
            .unwrap();
        assert_eq!(progress_of(&store, label, 1), Progress::Drafted);
    }

    #[test]
    fn progress_left() {
        let (mut store, label) = one(&snap(1, "alice"));
        assert_eq!(progress_of(&store, label, 1), Progress::Left);
        // A failed run, a cancelled one and drafts on an older head all leave it.
        let run = store
            .queue_review(&request(&snap(1, "alice")))
            .unwrap()
            .unwrap();
        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "boom").unwrap();
        assert_eq!(progress_of(&store, label, 1), Progress::Left);

        let (mut store, label) = one(&snap(2, "alice"));
        reviewed(&mut store, &snap(2, "alice"), &["A"]);
        let mut pushed = snap(2, "alice");
        pushed.head_sha = "h2".into();
        store.record_whole(&pushed, ME, "default", &[]).unwrap();
        assert_eq!(progress_of(&store, label, 2), Progress::Left);
    }

    #[test]
    fn progress_archived_member() {
        let mut approved = snap(2, "alice");
        approved
            .reviews
            .push(review(ME, ReviewState::Approved, "", "h1"));
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "group");
        add(&mut store, &snap(1, "alice"), &[label]);
        add(&mut store, &approved, &[label]);
        for n in [1, 2] {
            store.set_archived(&key(n), true, ME).unwrap();
        }
        // Archived is a flag on the row; the state is read as for any other.
        let left = row(&store, label, 1);
        assert!(left.archived && !left.label_pinned);
        assert_eq!(progress_of(&store, label, 1), Progress::Left);
        assert_eq!(progress_of(&store, label, 2), Progress::Posted);
    }

    #[test]
    fn progress_out_of_window_member() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "group");
        let pr = snap(1, "alice");
        store.record_whole(&pr, ME, "default", &[]).unwrap();
        // Tracked, never requested, and quiet: not on any list.
        assert_eq!(
            store.add_member(label, &pr.key, ME).unwrap(),
            Some(LabelPin::Pinned)
        );
        store.unpin(&pr.key).unwrap();
        assert!(store.owed_reviews(ME, Some(WINDOW)).unwrap().is_empty());
        assert!(store.owed_review(&pr.key, ME).unwrap().is_none());

        let member = row(&store, label, 1);
        assert!(!member.label_pinned && !member.url_pinned);
        assert_eq!(
            progress(&member, &ManualReviews::default(), false),
            Progress::Left
        );
    }

    /// A review of yours at `commit`, on a PR with the head `head`.
    fn pushed_after(state: ReviewState, body: &str) -> (Store, LabelId) {
        let mut pr = snap(1, "alice");
        pr.reviews.push(review(ME, state, body, "h1"));
        let (mut store, label) = one(&pr);
        assert_eq!(progress_of(&store, label, 1), Progress::Posted);
        pr.head_sha = "h2".into();
        store.record_whole(&pr, ME, "default", &[]).unwrap();
        (store, label)
    }

    #[test]
    fn push_after_approval_stays_posted() {
        let (store, label) = pushed_after(ReviewState::Approved, "");
        let moved = row(&store, label, 1);
        assert!(!moved.posted_on_head);
        assert_eq!(progress_of(&store, label, 1), Progress::Posted);
    }

    #[test]
    fn push_after_comment_is_left() {
        for state in [ReviewState::Commented, ReviewState::ChangesRequested] {
            let (store, label) = pushed_after(state, "Please look again.");
            assert_eq!(progress_of(&store, label, 1), Progress::Left, "{state:?}");
        }
    }

    #[test]
    fn bare_thread_reply_is_not_posted() {
        let mut pr = snap(1, "alice");
        pr.reviews
            .push(review(ME, ReviewState::Commented, "", "h1"));
        let (store, label) = one(&pr);
        assert!(!row(&store, label, 1).posted_on_head);
        assert_eq!(progress_of(&store, label, 1), Progress::Left);
    }

    /// Labels `numbers` of `alice`'s, in order.
    fn fill(store: &mut Store, label: LabelId, numbers: std::ops::RangeInclusive<u32>) {
        for n in numbers {
            add(store, &snap(n, "alice"), &[label]);
        }
    }

    #[test]
    fn label_cap_holds_at_intake() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "big");
        let cap = MAX_LABEL_PINNED;
        for n in 1..=cap + 2 {
            let expected = if n <= cap {
                LabelPin::Pinned
            } else {
                LabelPin::OverCap
            };
            assert_eq!(
                add(&mut store, &snap(n, "alice"), &[label]),
                expected,
                "{n}"
            );
        }
        assert_eq!(pin_count(&store), cap as usize);
        // Over the cap is labelled and stored, just not polled.
        assert_eq!(
            store.label_members(label, ME, &[]).unwrap().len(),
            cap as usize + 2
        );
        assert!(!label_pinned(&store, cap + 1));
        // A PR already pinned takes no new slot.
        assert_eq!(
            add(&mut store, &snap(1, "alice"), &[label]),
            LabelPin::Pinned
        );
        // Yours and archived ones take none either.
        assert_eq!(
            add(&mut store, &snap(cap + 3, "me"), &[label]),
            LabelPin::NotPinned
        );
        // The URL pins have a cap of their own.
        let pinned = store
            .record_whole_pinned(
                &snap(500, "alice"),
                ME,
                "default",
                &[],
                "2026-10-01T00:00:00Z",
            )
            .unwrap();
        assert_eq!(pinned, crate::Pinned::Stored);
        assert_eq!(pin_count(&store), cap as usize + 1);
    }

    #[test]
    fn label_cap_holds_on_reopen() {
        let mut store = Store::open_in_memory().unwrap();
        let (a, b) = (open(&mut store, "a"), open(&mut store, "b"));
        let cap = MAX_LABEL_PINNED;
        fill(&mut store, b, 1000..=1002);
        assert_eq!(pin_count(&store), 3);
        assert!(store.close_label(b).unwrap());
        fill(&mut store, a, 1..=cap);
        assert_eq!(pin_count(&store), cap as usize);
        // Full: reopening pins none of b's.
        assert_eq!(
            store.reopen_label(b, ME).unwrap(),
            Some(LabelPins {
                pinned: 0,
                over_cap: 3
            })
        );
        assert_eq!(pin_count(&store), cap as usize);

        // Room for two: they go in paste order.
        store.unpin(&key(1)).unwrap();
        store.unpin(&key(2)).unwrap();
        assert!(store.close_label(b).unwrap());
        assert_eq!(
            store.reopen_label(b, ME).unwrap(),
            Some(LabelPins {
                pinned: 2,
                over_cap: 1
            })
        );
        assert!(label_pinned(&store, 1000) && label_pinned(&store, 1001));
        assert!(!label_pinned(&store, 1002));
        assert_eq!(pin_count(&store), cap as usize);
    }

    #[test]
    fn label_cap_holds_on_unarchive() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "a");
        let cap = MAX_LABEL_PINNED;
        fill(&mut store, label, 1..=cap);
        store.set_archived(&key(1), true, ME).unwrap();
        assert!(!label_pinned(&store, 1));
        // Another PR takes the slot.
        add(&mut store, &snap(900, "alice"), &[label]);
        assert!(label_pinned(&store, 900));
        // Unarchived with no room, it stays unpinned; a refresh finds room later.
        assert!(store.set_archived(&key(1), false, ME).unwrap());
        assert!(!label_pinned(&store, 1));
        assert_eq!(pin_count(&store), cap as usize);

        store.unpin(&key(2)).unwrap();
        store.set_archived(&key(3), true, ME).unwrap();
        assert!(store.set_archived(&key(3), false, ME).unwrap());
        assert!(label_pinned(&store, 3));
        // A PR in no open label isn't pinned by unarchiving.
        store
            .record_whole(&snap(901, "alice"), ME, "default", &[])
            .unwrap();
        store.set_archived(&key(901), true, ME).unwrap();
        store.set_archived(&key(901), false, ME).unwrap();
        assert!(!label_pinned(&store, 901));
    }

    #[test]
    fn label_cap_holds_on_repin() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "a");
        let cap = MAX_LABEL_PINNED;
        fill(&mut store, label, 1..=cap + 1);
        assert!(!label_pinned(&store, cap + 1));
        assert_eq!(
            store.label_repin(&key(cap + 1), ME).unwrap(),
            LabelPin::OverCap
        );
        // Pinned already: no new slot.
        assert_eq!(store.label_repin(&key(1), ME).unwrap(), LabelPin::Pinned);
        // No profile covers it, so its pin ended; Poll again takes it back.
        store.unpin(&key(1)).unwrap();
        assert_eq!(
            store.label_repin(&key(cap + 1), ME).unwrap(),
            LabelPin::Pinned
        );
        assert_eq!(store.label_repin(&key(1), ME).unwrap(), LabelPin::OverCap);
        assert_eq!(pin_count(&store), cap as usize);
        // Not in an open label, or yours: nothing to pin.
        store
            .record_whole(&snap(900, "alice"), ME, "default", &[])
            .unwrap();
        assert_eq!(
            store.label_repin(&key(900), ME).unwrap(),
            LabelPin::NotPinned
        );
        add(&mut store, &snap(901, "me"), &[label]);
        assert_eq!(
            store.label_repin(&key(901), ME).unwrap(),
            LabelPin::NotPinned
        );
        assert_eq!(
            store.label_repin(&key(9999), ME).unwrap(),
            LabelPin::NotPinned
        );
    }

    #[test]
    fn label_pin_ends_on_close_remove_closed_archive_and_no_profile() {
        let mut store = Store::open_in_memory().unwrap();
        let (first, second) = (open(&mut store, "a"), open(&mut store, "b"));
        // 1..=2 are in a only; 3 is in both; the rest of a keeps it unsettled.
        fill(&mut store, first, 1..=6);
        add(&mut store, &snap(3, "alice"), &[second]);
        assert_eq!(pin_count(&store), 6);

        // Removed from its only open label.
        store.remove_member(first, &key(1), ME).unwrap();
        assert!(!label_pinned(&store, 1));
        // Removed from one of two: the other still holds it.
        store.remove_member(first, &key(3), ME).unwrap();
        assert!(label_pinned(&store, 3));
        store.remove_member(second, &key(3), ME).unwrap();
        assert!(!label_pinned(&store, 3));

        // A refresh finds it merged, closed or gone.
        for (n, how) in [
            (2, ClosedAs::Merged),
            (4, ClosedAs::Closed),
            (5, ClosedAs::Gone),
        ] {
            store.mark_closed(&key(n), how, ME).unwrap();
            assert!(!label_pinned(&store, n), "{n}");
        }
        // Archived, and with no profile.
        store.set_archived(&key(6), true, ME).unwrap();
        assert!(!label_pinned(&store, 6));
        assert!(store.pinned_prs().unwrap().is_empty());

        // Closing the label ends the pins of members no other open label holds.
        let (closing, kept) = (open(&mut store, "c"), open(&mut store, "d"));
        fill(&mut store, closing, 10..=12);
        add(&mut store, &snap(11, "alice"), &[kept]);
        assert!(store.close_label(closing).unwrap());
        assert!(!label_pinned(&store, 10) && !label_pinned(&store, 12));
        assert!(label_pinned(&store, 11), "d still holds it");
        // Deleting a label does the same, and leaves the PRs be.
        assert!(store.delete_label(kept).unwrap());
        assert!(!label_pinned(&store, 11));
        assert!(store.known(&key(11)).unwrap().is_some());
        assert!(store.label(kept).unwrap().is_none());

        // No profile covers it.
        let unmatched = open(&mut store, "e");
        fill(&mut store, unmatched, 20..=20);
        store.unpin(&key(20)).unwrap();
        assert!(!label_pinned(&store, 20));
    }

    #[test]
    fn label_pin_outlives_your_review() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "a");
        let mut by_label = snap(1, "alice");
        add(&mut store, &by_label, &[label]);
        let mut by_url = snap(2, "alice");
        store
            .record_whole_pinned(&by_url, ME, "default", &[], "2026-09-23T11:00:00Z")
            .unwrap();
        add(&mut store, &by_url, &[label]);
        assert_eq!(pin_count(&store), 2);

        for pr in [&mut by_label, &mut by_url] {
            pr.reviews.push(review(ME, ReviewState::Approved, "", "h1"));
            store.record_whole(pr, ME, "default", &[]).unwrap();
        }
        // The URL pin ended with your review, the label's didn't.
        assert_eq!(store.pinned_prs().unwrap(), [key(1), key(2)]);
        assert!(label_pinned(&store, 1) && label_pinned(&store, 2));
        let by_url_pinned: Option<String> = store
            .conn
            .query_row("SELECT pinned_at FROM prs WHERE number = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(by_url_pinned, None);
    }

    fn state(store: &Store, label: LabelId) -> (bool, Option<ClosedWhy>) {
        let label = store.label(label).unwrap().unwrap();
        (label.is_open(), label.closed_why)
    }

    #[test]
    fn settling_writes_auto_close_the_group() {
        let mut store = Store::open_in_memory().unwrap();
        // A refresh finds the last unsettled member merged.
        let merged = open(&mut store, "merged");
        fill(&mut store, merged, 1..=2);
        add(&mut store, &snap(3, "me"), &[merged]);
        store.mark_closed(&key(1), ClosedAs::Merged, ME).unwrap();
        assert_eq!(state(&store, merged), (true, None));
        store.mark_closed(&key(2), ClosedAs::Gone, ME).unwrap();
        assert_eq!(state(&store, merged), (false, Some(ClosedWhy::Done)));
        // Closing cleared nothing it shouldn't: all are unpinned now.
        assert!(store.pinned_prs().unwrap().is_empty());

        // Archiving the last one.
        let archived = open(&mut store, "archived");
        fill(&mut store, archived, 10..=11);
        store.set_archived(&key(10), true, ME).unwrap();
        assert_eq!(state(&store, archived), (true, None));
        store.set_archived(&key(11), true, ME).unwrap();
        assert_eq!(state(&store, archived), (false, Some(ClosedWhy::Done)));

        // Removing the last unsettled one, and removing the last one at all.
        let removed = open(&mut store, "removed");
        fill(&mut store, removed, 20..=21);
        store.mark_closed(&key(20), ClosedAs::Closed, ME).unwrap();
        assert_eq!(
            store.remove_member(removed, &key(21), ME).unwrap(),
            Removal::Removed { label_closed: true }
        );
        assert_eq!(state(&store, removed), (false, Some(ClosedWhy::Done)));
        let emptied = open(&mut store, "emptied");
        fill(&mut store, emptied, 30..=30);
        assert_eq!(
            store.remove_member(emptied, &key(30), ME).unwrap(),
            Removal::Removed { label_closed: true }
        );
        assert_eq!(
            store.remove_member(emptied, &key(30), ME).unwrap(),
            Removal::NotAMember
        );

        // Only labels holding the PR are checked, and only open ones.
        let other = open(&mut store, "other");
        fill(&mut store, other, 40..=41);
        let held = open(&mut store, "held");
        add(&mut store, &snap(40, "alice"), &[held]);
        store.mark_closed(&key(40), ClosedAs::Merged, ME).unwrap();
        assert_eq!(state(&store, other), (true, None));
        assert_eq!(state(&store, held), (false, Some(ClosedWhy::Done)));
        assert!(store.close_label(other).unwrap());
        assert_eq!(state(&store, other), (false, Some(ClosedWhy::You)));

        // Intake closes the group once, after its last PR, when all are settled.
        let label = open(&mut store, "paste");
        for (n, author, closed) in [
            (60, "alice", Some(ClosedAs::Merged)),
            (61, "me", None),
            (62, "alice", Some(ClosedAs::Closed)),
        ] {
            store
                .record_whole_labelled(&snap(n, author), closed, ME, "default", &[], Some(label))
                .unwrap();
            // Intake closes the group only after its last PR.
            assert_eq!(state(&store, label), (true, None), "{n}");
        }
        assert!(!label_pinned(&store, 60) && !label_pinned(&store, 62));
        assert!(store.close_if_settled(label, ME).unwrap());
        assert_eq!(state(&store, label), (false, Some(ClosedWhy::Done)));
        assert!(!store.close_if_settled(label, ME).unwrap());

        let unsettled = open(&mut store, "unsettled");
        fill(&mut store, unsettled, 70..=70);
        assert!(!store.close_if_settled(unsettled, ME).unwrap());
    }

    fn status_of(store: &Store, id: i64) -> String {
        store
            .conn
            .query_row("SELECT status FROM runs WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn closing_a_group_supersedes_unrequested_members_on_next_sweep() {
        let mut store = Store::open_in_memory().unwrap();
        let (group, other) = (open(&mut store, "group"), open(&mut store, "other"));
        let mut requested = snap(2, "alice");
        requested.review_requested = true;
        add(&mut store, &snap(1, "alice"), &[group]);
        add(&mut store, &requested, &[group]);
        add(&mut store, &snap(3, "alice"), &[other]);
        add(&mut store, &snap(4, "alice"), &[group]);
        let queue = |store: &mut Store, snap: &PrSnapshot, by_hand: bool| {
            let req = request(snap);
            let run = if by_hand {
                store.queue_review_by_hand(&req, None)
            } else {
                store.queue_review(&req)
            };
            run.unwrap().unwrap().id
        };
        let runs: Vec<i64> = [1, 2, 3]
            .iter()
            .map(|n| {
                let pr = if *n == 2 {
                    &requested
                } else {
                    &snap(*n, "alice")
                };
                queue(&mut store, pr, false)
            })
            .collect();
        let by_hand = queue(&mut store, &snap(4, "alice"), true);

        // Membership counts as asked: nothing is stale while the group is open.
        assert!(store.supersede_stale_reviews(ME, None).unwrap().is_empty());
        assert_eq!(store.stale_review_count(ME).unwrap(), 0);

        assert!(store.close_label(group).unwrap());
        assert_eq!(store.stale_review_count(ME).unwrap(), 1);
        let dropped = store.supersede_stale_reviews(ME, None).unwrap();
        assert_eq!(dropped, [(key(1), Stale::NotReviewer)]);
        assert_eq!(status_of(&store, runs[0]), "superseded");
        // A request to you, another open group and a start by hand each keep theirs.
        assert_eq!(status_of(&store, runs[1]), "queued");
        assert_eq!(status_of(&store, runs[2]), "queued");
        assert_eq!(status_of(&store, by_hand), "queued");

        // Removing a PR from the last group that holds it ends it too.
        store.remove_member(other, &key(3), ME).unwrap();
        let dropped = store.supersede_stale_reviews(ME, None).unwrap();
        assert_eq!(dropped, [(key(3), Stale::NotReviewer)]);
    }

    #[test]
    fn listed_author_is_owed_and_not_stale() {
        let mut store = Store::open_in_memory().unwrap();
        let mut listed = snap(1, "alice");
        listed.listed_author = true;
        let plain = snap(2, "alice");
        store.record_whole(&listed, ME, "default", &[]).unwrap();
        store.record_whole(&plain, ME, "default", &[]).unwrap();

        let owed = store.owed_review(&key(1), ME).unwrap().unwrap();
        assert!(owed.listed_author && !owed.review_requested);
        assert!(store.owed_review(&key(2), ME).unwrap().is_none());
        assert_eq!(
            store
                .owed_reviews(ME, None)
                .unwrap()
                .iter()
                .map(|pr| pr.key.number)
                .collect::<Vec<_>>(),
            [1]
        );

        assert_eq!(store.stale_reason(&key(1), ME).unwrap(), None);
        assert_eq!(
            store.stale_reason(&key(2), ME).unwrap(),
            Some(Stale::NotReviewer)
        );
        let kept = store.queue_review(&request(&listed)).unwrap().unwrap();
        store.queue_review(&request(&plain)).unwrap().unwrap();
        let dropped = store.supersede_stale_reviews(ME, None).unwrap();
        assert_eq!(dropped, [(key(2), Stale::NotReviewer)]);
        assert_eq!(status_of(&store, kept.id), "queued");
    }

    #[test]
    fn listed_author_unlisted_drops_queued_reviews() {
        let mut store = Store::open_in_memory().unwrap();
        let group = open(&mut store, "group");
        let listed = |number: u32, author: &str| {
            let mut snap = snap(number, author);
            snap.listed_author = true;
            snap
        };
        let queue = |store: &mut Store, snap: &PrSnapshot, by_hand: bool| {
            let req = request(snap);
            let run = if by_hand {
                store.queue_review_by_hand(&req, None)
            } else {
                store.queue_review(&req)
            };
            run.unwrap().unwrap().id
        };
        let mut requested = listed(4, "gone");
        requested.review_requested = true;
        let prs = [
            listed(1, "gone"),
            listed(2, "gone"),
            listed(3, "gone"),
            requested,
            listed(5, "gone"),
            listed(6, "gone"),
            listed(7, "unknown"),
            listed(8, "stays"),
        ];
        for pr in &prs {
            match pr.key.number {
                5 => {
                    add(&mut store, pr, &[group]);
                }
                6 => {
                    let now = "2026-09-10T00:00:00Z";
                    store
                        .record_pinned_summary(pr, ME, "default", &[], now)
                        .unwrap();
                }
                _ => store.record_whole(pr, ME, "default", &[]).unwrap(),
            }
        }
        // A PR nothing lists, whose flag must stay down.
        let plain = snap(9, "gone");
        store.record_whole(&plain, ME, "default", &[]).unwrap();
        let runs: Vec<i64> = prs
            .iter()
            .map(|pr| queue(&mut store, pr, pr.key.number == 2))
            .collect();
        store.claim_run(runs[2]).unwrap();

        let called = std::cell::RefCell::new(Vec::new());
        let unlisted = store
            .unlist_authors(ME, |profile, author| {
                called
                    .borrow_mut()
                    .push((profile.to_owned(), author.to_owned()));
                match author {
                    "unknown" => None,
                    "stays" => Some(true),
                    _ => Some(false),
                }
            })
            .unwrap();

        let flipped: Vec<(u32, usize)> = unlisted
            .iter()
            .map(|(key, _, superseded)| (key.number, *superseded))
            .collect();
        // Only the PR nothing else asks for loses its queued review.
        assert_eq!(flipped, [(1, 1), (2, 0), (3, 0), (4, 0), (5, 0), (6, 0)]);
        let status: Vec<String> = runs.iter().map(|&run| status_of(&store, run)).collect();
        assert_eq!(
            status,
            [
                "superseded",
                "queued",
                "running",
                "queued",
                "queued",
                "queued",
                "queued",
                "queued"
            ]
        );
        let flag = |n: u32| store.known(&key(n)).unwrap().unwrap().listed_author;
        assert_eq!(
            (1..=9).map(flag).collect::<Vec<_>>(),
            [false, false, false, false, false, false, true, true, false]
        );
        // Only the flagged PRs were asked about, under their profile.
        assert_eq!(called.borrow().len(), 8);
        assert!(
            called
                .borrow()
                .iter()
                .all(|(profile, _)| profile == "default")
        );
        // A definite no later unlists the two left, and no more.
        assert_eq!(
            store.unlist_authors(ME, |_, _| Some(false)).unwrap().len(),
            2
        );
    }

    #[test]
    fn listed_author_unlisted_keeps_what_a_cleared_request_covers() {
        let mut store = Store::open_in_memory().unwrap();
        let mut cleared = snap(1, "alice");
        cleared.listed_author = true;
        cleared.asked_at = Some("2026-09-01T00:00:00Z".into());
        cleared.reviews = vec![Review {
            id: "r1".into(),
            author: "bob".into(),
            state: ReviewState::Commented,
            body: String::new(),
            submitted_at: "2026-09-02T00:00:00Z".into(),
            commit: None,
            by_bot: false,
        }];
        store.record_whole(&cleared, ME, "default", &[]).unwrap();
        let run = store.queue_review(&request(&cleared)).unwrap().unwrap();
        let unlisted = store.unlist_authors(ME, |_, _| Some(false)).unwrap();
        assert_eq!(unlisted, [(key(1), "alice".into(), 0)]);
        assert_eq!(status_of(&store, run.id), "queued");
        assert_eq!(store.stale_reason(&key(1), ME).unwrap(), None);
    }

    #[test]
    fn listed_author_dropped_review_is_queued_again() {
        let mut store = Store::open_in_memory().unwrap();
        let mut listed = snap(1, "alice");
        listed.listed_author = true;
        store.record_whole(&listed, ME, "default", &[]).unwrap();
        let run = store.queue_review(&request(&listed)).unwrap().unwrap();
        store.supersede_run(run.id).unwrap();
        assert_eq!(
            store.unqueued_review(&key(1), ME).unwrap(),
            Some(crate::Unqueued::Dropped)
        );
        store.unlist_authors(ME, |_, _| Some(false)).unwrap();
        assert_eq!(store.unqueued_review(&key(1), ME).unwrap(), None);
    }

    #[test]
    fn open_label_member_is_not_stale_or_listed() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "group");
        let mut other = snap(2, "alice");
        other.review_requested = false;
        add(&mut store, &snap(1, "alice"), &[label]);
        store.record_whole(&other, ME, "default", &[]).unwrap();
        let manual = ManualReviews {
            runner: true,
            other_authors: OtherAuthors::List,
            ..ManualReviews::default()
        };
        let owed = |store: &Store| store.owed_review(&key(1), ME).unwrap().unwrap();

        assert_eq!(store.stale_reason(&key(1), ME).unwrap(), None);
        assert!(!owed(&store).listed(&manual));
        assert!(owed(&store).in_open_label);
        // Not a member and not requested: stale, and only listed.
        assert_eq!(
            store.stale_reason(&key(2), ME).unwrap(),
            Some(Stale::NotReviewer)
        );

        let queued = store
            .queue_review(&request(&snap(1, "alice")))
            .unwrap()
            .unwrap();
        let spared = store.queue_review(&request(&other)).unwrap().unwrap();
        let dropped = store.supersede_automatic_reviews(|_| true).unwrap();
        assert_eq!(
            dropped.iter().map(|run| run.id).collect::<Vec<_>>(),
            [spared.id]
        );
        assert_eq!(status_of(&store, queued.id), "queued");

        // Closed, it's list-only and stale again, and the sweep takes it.
        store.close_label(label).unwrap();
        assert_eq!(
            store.stale_reason(&key(1), ME).unwrap(),
            Some(Stale::NotReviewer)
        );
        assert!(store.owed_review(&key(1), ME).unwrap().is_none());
        let dropped = store.supersede_automatic_reviews(|_| true).unwrap();
        assert_eq!(
            dropped.iter().map(|run| run.id).collect::<Vec<_>>(),
            [queued.id]
        );
    }

    #[test]
    fn open_names_reuse_ignoring_case_and_a_closed_ones_name_is_fresh() {
        let mut store = Store::open_in_memory().unwrap();
        let (id, reused) = store
            .create_or_reuse_label(
                &name(" SANIC-3368 "),
                Some("Quinn\u{202e}'s post"),
                LabelKind::Review,
            )
            .unwrap();
        assert_eq!(reused, Reused::New);
        let label = store.label(id).unwrap().unwrap();
        assert_eq!(label.name, "SANIC-3368");
        assert_eq!(label.source.as_deref(), Some("Quinn's post"));
        assert!(label.is_open() && label.members == 0);

        let (again, reused) = store
            .create_or_reuse_label(&name("sanic-3368"), None, LabelKind::Review)
            .unwrap();
        assert_eq!((again, reused), (id, Reused::Open));
        assert_eq!(store.labels(false).unwrap().len(), 1);

        add(&mut store, &snap(1, "alice"), &[id]);
        assert!(label_pinned(&store, 1));
        assert!(store.close_label(id).unwrap());
        assert!(!store.close_label(id).unwrap());
        assert!(!label_pinned(&store, 1));
        let closed = store.labels(true).unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].closed_why, Some(ClosedWhy::You));
        assert_eq!(closed[0].members, 1);
        assert!(store.labels(false).unwrap().is_empty());

        // Its PR left it: in no group now.
        assert!(store.membership(&key(1)).unwrap().is_none());

        // The name makes a fresh group, and the closed one stays history.
        let (fresh, reused) = store
            .create_or_reuse_label(&name("Sanic-3368"), None, LabelKind::Review)
            .unwrap();
        assert_ne!(fresh, id);
        assert_eq!(reused, Reused::New);
        assert!(!label_pinned(&store, 1));
        assert_eq!(
            store.label(id).unwrap().unwrap().closed_why,
            Some(ClosedWhy::You)
        );
        // Its name is taken while the fresh group is open: no reopening.
        assert_eq!(store.reopen_label(id, ME).unwrap(), None);
        assert!(!store.label(id).unwrap().unwrap().is_open());

        // A label can be added to twice, and a PR the store doesn't have
        // can't, nor can a closed label be added to.
        assert_eq!(
            store.add_member(fresh, &key(1), ME).unwrap(),
            Some(LabelPin::Pinned)
        );
        assert_eq!(
            store.add_member(fresh, &key(1), ME).unwrap(),
            Some(LabelPin::Pinned)
        );
        assert_eq!(store.add_member(fresh, &key(77), ME).unwrap(), None);
        assert_eq!(store.add_member(999, &key(1), ME).unwrap(), None);
        assert_eq!(store.add_member(id, &key(1), ME).unwrap(), None);
        assert_eq!(store.label(fresh).unwrap().unwrap().members, 1);
    }

    #[test]
    fn rename_refuses_a_taken_name() {
        let mut store = Store::open_in_memory().unwrap();
        let (one, two) = (open(&mut store, "one"), open(&mut store, "two"));
        assert_eq!(
            store.rename_label(two, &name("ONE")).unwrap(),
            Renamed::Taken(one)
        );
        assert_eq!(store.label(two).unwrap().unwrap().name, "two");
        assert_eq!(
            store.rename_label(two, &name(" Two, again ")).unwrap(),
            Renamed::Done
        );
        assert_eq!(store.label(two).unwrap().unwrap().name, "Two, again");
        // Its own name in another case is fine, and frees the old spelling's key.
        assert_eq!(
            store.rename_label(one, &name("ONE")).unwrap(),
            Renamed::Done
        );
        assert_eq!(
            store.rename_label(999, &name("x")).unwrap(),
            Renamed::NotFound
        );
        let (id, reused) = store
            .create_or_reuse_label(&name("one"), None, LabelKind::Review)
            .unwrap();
        assert_eq!((id, reused), (one, Reused::Open));
        // Open labels list newest first.
        let names: Vec<String> = store
            .labels(false)
            .unwrap()
            .into_iter()
            .map(|l| l.name)
            .collect();
        assert_eq!(names, ["Two, again", "ONE"]);
    }

    #[test]
    fn label_pinned_prs_are_polled_listed_and_kept_open() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "group");
        add(&mut store, &snap(1, "alice"), &[label]);
        // Quiet, tracked and not requested: just tracked.
        store
            .record_whole(&snap(2, "alice"), ME, "default", &[])
            .unwrap();

        assert!(store.is_pinned(&key(1)).unwrap());
        assert!(!store.is_pinned(&key(2)).unwrap());
        assert!(store.is_polled(&key(1), Some(WINDOW)).unwrap());
        assert!(!store.is_polled(&key(2), Some(WINDOW)).unwrap());
        let owed = store.owed_reviews(ME, Some(WINDOW)).unwrap();
        assert_eq!(owed.iter().map(|o| &o.key).collect::<Vec<_>>(), [&key(1)]);
        assert_eq!(store.pinned_prs().unwrap(), [key(1)]);
        let hold = store.claude_hold(&key(1)).unwrap().unwrap();
        assert_eq!(hold.head, HeadCheck::Pending);
        assert_eq!(store.claude_hold(&key(2)).unwrap(), None);

        store.keep_open(&[]).unwrap();
        assert!(store.owed_review(&key(1), ME).unwrap().is_some());
        assert!(store.is_polled(&key(1), None).unwrap());
        assert!(
            !store.is_polled(&key(2), None).unwrap(),
            "keep_open closed it"
        );

        // Closed, it falls back to the window and a search's say-so.
        store.close_label(label).unwrap();
        assert!(!store.is_pinned(&key(1)).unwrap());
        assert!(!store.is_polled(&key(1), Some(WINDOW)).unwrap());
        assert!(store.owed_reviews(ME, Some(WINDOW)).unwrap().is_empty());
        store.keep_open(&[]).unwrap();
        assert!(!store.is_polled(&key(1), None).unwrap());
    }

    fn uncovered(store: &Store, number: u32) -> bool {
        row(store, store.labels(false).unwrap()[0].id, number).uncovered
    }

    #[test]
    fn uncovered_at_is_set_by_unpin_and_cleared_by_a_refresh() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "group");
        add(&mut store, &snap(1, "alice"), &[label]);
        assert!(!uncovered(&store, 1));

        store.unpin(&key(1)).unwrap();
        assert!(uncovered(&store, 1));
        assert!(!label_pinned(&store, 1));

        // Archiving ends a pin too, but says nothing about coverage.
        add(&mut store, &snap(2, "alice"), &[label]);
        store.set_archived(&key(2), true, ME).unwrap();
        assert!(!uncovered(&store, 2));

        // A profile matched on the next refresh.
        store
            .record_whole(&snap(1, "alice"), ME, "default", &[])
            .unwrap();
        assert!(!uncovered(&store, 1));
    }

    #[test]
    fn label_close_drops_counts_only_reviews_nothing_else_covers() {
        let mut store = Store::open_in_memory().unwrap();
        let (group, other) = (open(&mut store, "group"), open(&mut store, "other"));
        let mut requested = snap(2, "alice");
        requested.review_requested = true;
        add(&mut store, &snap(1, "alice"), &[group]);
        add(&mut store, &requested, &[group]);
        add(&mut store, &snap(3, "alice"), &[other]);
        add(&mut store, &snap(4, "alice"), &[group]);
        add(&mut store, &snap(5, "alice"), &[group]);
        for pr in [
            snap(1, "alice"),
            requested,
            snap(3, "alice"),
            snap(5, "alice"),
        ] {
            store.queue_review(&request(&pr)).unwrap().unwrap();
        }
        // Started by hand: never dropped.
        store
            .queue_review_by_hand(&request(&snap(4, "alice")), None)
            .unwrap()
            .unwrap();

        // A request and a hand start each keep theirs.
        assert_eq!(store.label_close_drops(group, ME).unwrap(), 2);
        assert_eq!(store.label_close_drops(other, ME).unwrap(), 1);
        // So does a pin by URL.
        store
            .record_whole_pinned(
                &snap(5, "alice"),
                ME,
                "default",
                &[],
                "2026-09-01T00:00:00Z",
            )
            .unwrap();
        assert_eq!(store.label_close_drops(group, ME).unwrap(), 1);
        // And a request a teammate's review cleared, with no verdict yet.
        let mut cleared = snap(6, "alice");
        cleared.asked_at = Some("2026-09-01T00:00:00Z".into());
        cleared.reviews = vec![Review {
            id: "r6".into(),
            author: "bob".into(),
            state: ReviewState::Commented,
            body: String::new(),
            submitted_at: "2026-09-02T00:00:00Z".into(),
            commit: None,
            by_bot: false,
        }];
        add(&mut store, &cleared, &[group]);
        store.queue_review(&request(&cleared)).unwrap().unwrap();
        assert_eq!(store.label_close_drops(group, ME).unwrap(), 1);
        // The count is what the next sweep supersedes once it closes.
        store.close_label(group).unwrap();
        assert_eq!(store.supersede_stale_reviews(ME, None).unwrap().len(), 1);
        assert_eq!(store.label_close_drops(group, ME).unwrap(), 0);
    }

    /// `snap` in GitHub's stack `stack` at `position`.
    fn stacked(number: u32, stack: u32, position: u32) -> PrSnapshot {
        PrSnapshot {
            stack: Some(sanic_core::stack::GitHubStack {
                place: StackPlace {
                    number: stack,
                    position,
                    size: 4,
                },
                members: vec![],
            }),
            ..snap(number, "alice")
        }
    }

    #[test]
    fn stack_siblings_are_others_open_unarchived_tracked_members_bottom_first() {
        let mut store = Store::open_in_memory().unwrap();
        for (number, position) in [(13, 3), (11, 1), (12, 2), (14, 4)] {
            store
                .record_whole(&stacked(number, 7, position), ME, "default", &[])
                .unwrap();
        }
        // Yours, in the same stack.
        let mine = PrSnapshot {
            author: "ME".into(),
            ..stacked(15, 7, 5)
        };
        store.record_whole(&mine, ME, "default", &[]).unwrap();
        // Another stack, and a PR in none.
        store
            .record_whole(&stacked(20, 8, 1), ME, "default", &[])
            .unwrap();
        store
            .record_whole(&snap(30, "alice"), ME, "default", &[])
            .unwrap();
        store.mark_closed(&key(14), ClosedAs::Merged, ME).unwrap();
        store.set_archived(&key(13), true, ME).unwrap();

        let numbers = |of| -> Vec<u32> {
            stack_siblings(&store.conn, &key(of), LabelKind::Review, ME)
                .unwrap()
                .iter()
                .map(|k| k.number)
                .collect()
        };
        assert_eq!(numbers(12), [11]);
        assert_eq!(numbers(11), [12]);
        assert!(numbers(20).is_empty());
        assert!(numbers(30).is_empty());
        assert!(numbers(99).is_empty());
    }

    #[test]
    fn open_memberships_list_each_prs_open_label_by_name() {
        let mut store = Store::open_in_memory().unwrap();
        let zeta = open(&mut store, "zeta");
        let alpha = open(&mut store, "Alpha");
        let shut = open(&mut store, "shut");
        add(&mut store, &snap(1, "alice"), &[alpha]);
        add(&mut store, &snap(2, "alice"), &[zeta]);
        add(&mut store, &snap(3, "alice"), &[shut]);
        store.close_label(shut).unwrap();
        let groups = store.open_memberships().unwrap();
        assert_eq!(groups[&key(1)], (alpha, "Alpha".to_owned()));
        assert_eq!(groups[&key(2)], (zeta, "zeta".to_owned()));
        assert!(!groups.contains_key(&key(3)), "a closed label let it go");
        assert_eq!(
            store.label_named(&name("ALPHA")).unwrap().map(|l| l.id),
            Some(alpha)
        );
        assert!(store.label_named(&name("beta")).unwrap().is_none());
        assert!(store.label_named(&name("shut")).unwrap().is_none());
    }

    /// Joining a label takes a PR out of the one it was in, its place
    /// there kept for an Undo; the label it leaves closes if only settled
    /// members are left, as Remove from group does.
    #[test]
    fn adding_moves_a_pr_out_of_its_label() {
        let mut store = Store::open_in_memory().unwrap();
        let from = open(&mut store, "sanic-speed");
        let to = open(&mut store, "gotta-go-fast");
        add(&mut store, &snap(1, "alice"), &[from]);
        add(&mut store, &snap(2, "alice"), &[from]);
        add(&mut store, &snap(1, "alice"), &[to]);
        assert_eq!(
            store
                .membership(&key(1))
                .unwrap()
                .map(|m| (m.label, m.name)),
            Some((to, "gotta-go-fast".to_owned()))
        );
        assert!(store.member_seq(from, &key(1)).unwrap().is_none());
        assert!(label_pinned(&store, 1));
        assert_eq!(store.label(from).unwrap().unwrap().members, 1);
        // A label closed meanwhile takes nothing, and the PR keeps its own.
        let shut = open(&mut store, "shut");
        assert!(store.close_label(shut).unwrap());
        add(&mut store, &snap(1, "alice"), &[shut]);
        assert_eq!(
            store.membership(&key(1)).unwrap().map(|m| m.label),
            Some(to)
        );
        assert!(store.member_seq(shut, &key(1)).unwrap().is_none());
        // The schema holds to it whatever writes.
        let twice = store.conn.execute(
            "INSERT INTO pr_labels (label_id, repo, number, added_at, seq)
             VALUES (?1, 'org/repo', 2, '2026-01-01T00:00:00Z', 9)",
            [to],
        );
        assert!(twice.is_err(), "{twice:?}");
        // Nor does a PR's row in its history come back.
        assert!(store.close_label(from).unwrap());
        add(&mut store, &snap(2, "alice"), &[from]);
        assert!(store.membership(&key(2)).unwrap().is_none());
    }

    #[test]
    fn undo_add_takes_out_only_what_was_added_and_puts_the_label_back() {
        let mut store = Store::open_in_memory().unwrap();
        let none = AddUndo::default();
        // Created by the add: deleted again.
        let made = open(&mut store, "made");
        add(&mut store, &snap(1, "alice"), &[made]);
        assert_eq!(
            store
                .undo_add(made, &[key(1)], LabelWas::New, &none, ME)
                .unwrap()
                .label,
            Some(UndoneAdd::Deleted)
        );
        assert!(store.label(made).unwrap().is_none());
        assert!(!label_pinned(&store, 1));
        // Unless something else joined it since.
        let shared = open(&mut store, "shared");
        add(&mut store, &snap(2, "alice"), &[shared]);
        add(&mut store, &snap(3, "alice"), &[shared]);
        assert_eq!(
            store
                .undo_add(shared, &[key(2)], LabelWas::New, &none, ME)
                .unwrap()
                .label,
            Some(UndoneAdd::Members)
        );
        assert!(store.member_seq(shared, &key(3)).unwrap().is_some());
        assert!(store.member_seq(shared, &key(2)).unwrap().is_none());

        // An open label keeps its other members, and stays open though
        // only settled ones are left: it was open with them before.
        let group = open(&mut store, "group");
        add(&mut store, &snap(4, "me"), &[group]);
        add(&mut store, &snap(5, "alice"), &[group]);
        assert_eq!(
            store
                .undo_add(group, &[key(5)], LabelWas::Open, &none, ME)
                .unwrap()
                .label,
            Some(UndoneAdd::Members)
        );
        assert!(store.label(group).unwrap().unwrap().is_open());

        // One the add closed, every member being settled, opens again.
        let settled = open(&mut store, "settled");
        add(&mut store, &snap(7, "alice"), &[settled]);
        add(&mut store, &snap(8, "me"), &[settled]);
        // Merging the last that wasn't settled closes it, as an add of a
        // settled PR can.
        store.mark_closed(&key(7), ClosedAs::Merged, ME).unwrap();
        assert!(!store.label(settled).unwrap().unwrap().is_open());
        let closed = AddUndo {
            closed: true,
            ..AddUndo::default()
        };
        assert_eq!(
            store
                .undo_add(settled, &[key(8)], LabelWas::Open, &closed, ME)
                .unwrap()
                .label,
            Some(UndoneAdd::Reopened)
        );
        let label = store.label(settled).unwrap().unwrap();
        assert!(label.is_open());
        assert_eq!(
            store.membership(&key(7)).unwrap().map(|m| m.label),
            Some(settled)
        );
        assert!(store.membership(&key(8)).unwrap().is_none());
        assert_eq!(members(&store, settled), vec![key(7)]);

        // One closed by hand since keeps the PR as its history.
        let past = open(&mut store, "past");
        add(&mut store, &snap(11, "alice"), &[past]);
        add(&mut store, &snap(12, "alice"), &[past]);
        assert!(store.close_label(past).unwrap());
        assert_eq!(
            store
                .undo_add(past, &[key(12)], LabelWas::Open, &none, ME)
                .unwrap()
                .label,
            Some(UndoneAdd::Members)
        );
        assert_eq!(members(&store, past), vec![key(11), key(12)]);
        assert!(!store.label(past).unwrap().unwrap().is_open());

        // Gone: nothing to undo.
        assert_eq!(
            store
                .undo_add(999, &[key(1)], LabelWas::Open, &none, ME)
                .unwrap(),
            AddUndone {
                label: None,
                back: Vec::new()
            }
        );
    }

    /// Every row of `label`, released or not, by place.
    fn members(store: &Store, label: LabelId) -> Vec<PrKey> {
        store
            .conn
            .prepare("SELECT repo, number FROM pr_labels WHERE label_id = ?1 ORDER BY seq")
            .unwrap()
            .query_map([label], |row| {
                assert_eq!(row.get::<_, String>(0)?, "org/repo");
                Ok(key(row.get(1)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// An Undo of an add that moved PRs puts them back where they were,
    /// and opens a label the move closed.
    #[test]
    fn undo_add_puts_moved_prs_back_and_reopens_what_the_move_closed() {
        let mut store = Store::open_in_memory().unwrap();
        let from = open(&mut store, "sanic-speed");
        add(&mut store, &snap(1, "alice"), &[from]);
        add(&mut store, &snap(2, "alice"), &[from]);
        add(&mut store, &snap(3, "me"), &[from]);
        store.mark_closed(&key(2), ClosedAs::Merged, ME).unwrap();
        let to = open(&mut store, "gotta-go-fast");
        let store_add = |store: &mut Store, to: LabelId| {
            let tx = store.conn.transaction().unwrap();
            let Joined::New(moved) = insert_member(&tx, to, &key(1)).unwrap() else {
                panic!("not new");
            };
            let moved: Vec<MovedPr> = moved.into_iter().collect();
            let finished = settle_left(&tx, &moved, ME).unwrap();
            tx.commit().unwrap();
            AddUndo {
                moved,
                finished,
                closed: false,
            }
        };
        let undo = store_add(&mut store, to);
        assert_eq!(undo.moved.len(), 1);
        assert_eq!((undo.moved[0].from, undo.moved[0].seq), (from, 1));
        assert_eq!(undo.finished, [from]);
        assert!(!store.label(from).unwrap().unwrap().is_open());

        assert_eq!(
            store
                .undo_add(to, &[key(1)], LabelWas::Open, &undo, ME)
                .unwrap()
                .label,
            Some(UndoneAdd::Members)
        );
        let back = store.label(from).unwrap().unwrap();
        assert!(back.is_open());
        assert_eq!(store.member_seq(from, &key(1)).unwrap(), Some(1));
        assert_eq!(
            store.membership(&key(2)).unwrap().map(|m| m.label),
            Some(from)
        );
        assert!(label_pinned(&store, 1));

        // With the label gone, the moved PRs still go back.
        let undo = store_add(&mut store, to);
        assert!(store.delete_label(to).unwrap());
        assert_eq!(
            store
                .undo_add(to, &[key(1)], LabelWas::Open, &undo, ME)
                .unwrap(),
            AddUndone {
                label: None,
                back: vec![key(1)]
            }
        );
        assert_eq!(
            store.membership(&key(1)).unwrap().map(|m| m.label),
            Some(from)
        );
        let to = open(&mut store, "gotta-go-fast");

        // A PR that joined another label since stays where it is now, and
        // the label the move finished, getting nothing back, stays
        // finished rather than open with only settled members.
        let undo = store_add(&mut store, to);
        assert_eq!(undo.finished, [from]);
        let other = open(&mut store, "other");
        add(&mut store, &snap(1, "alice"), &[other]);
        assert_eq!(
            store
                .undo_add(to, &[key(1)], LabelWas::Open, &undo, ME)
                .unwrap()
                .back,
            Vec::<PrKey>::new()
        );
        assert_eq!(
            store.membership(&key(1)).unwrap().map(|m| m.label),
            Some(other)
        );
        assert!(!store.label(from).unwrap().unwrap().is_open());
    }

    #[test]
    fn restore_member_puts_back_seq_and_reopens_under_the_cap() {
        let mut store = Store::open_in_memory().unwrap();
        let label = open(&mut store, "group");
        fill(&mut store, label, 1..=3);
        assert_eq!(store.member_seq(label, &key(2)).unwrap(), Some(2));
        assert_eq!(
            store.remove_member(label, &key(2), ME).unwrap(),
            Removal::Removed {
                label_closed: false
            }
        );
        assert!(!label_pinned(&store, 2));
        assert_eq!(
            store.restore_member(label, &key(2), 2, false, ME).unwrap(),
            Some(Restored::Back(LabelPin::Pinned))
        );
        assert!(label_pinned(&store, 2));
        let order: Vec<u32> = store
            .label_members(label, ME, &[])
            .unwrap()
            .iter()
            .map(|row| row.member.key().number)
            .collect();
        assert_eq!(order, [1, 2, 3]);

        // A removal that closed the group is undone by reopening it.
        store.close_label(label).unwrap();
        store.reopen_label(label, ME).unwrap();
        let solo = open(&mut store, "solo");
        add(&mut store, &snap(10, "alice"), &[solo]);
        add(&mut store, &snap(11, "me"), &[solo]);
        assert_eq!(
            store.remove_member(solo, &key(10), ME).unwrap(),
            Removal::Removed { label_closed: true }
        );
        assert_eq!(
            store.restore_member(solo, &key(10), 1, true, ME).unwrap(),
            Some(Restored::Back(LabelPin::Pinned))
        );
        assert!(store.label(solo).unwrap().unwrap().is_open());

        // Not when this removal wasn't what closed it.
        let quiet = open(&mut store, "quiet");
        add(&mut store, &snap(20, "alice"), &[quiet]);
        add(&mut store, &snap(21, "me"), &[quiet]);
        store.remove_member(quiet, &key(20), ME).unwrap();
        assert_eq!(
            store.restore_member(quiet, &key(20), 1, false, ME).unwrap(),
            Some(Restored::Shut)
        );
        assert!(!store.label(quiet).unwrap().unwrap().is_open());

        // Nor when the PR joined another group since: it stays there, and
        // the group its removal finished stays finished.
        let left = open(&mut store, "left");
        add(&mut store, &snap(30, "alice"), &[left]);
        add(&mut store, &snap(31, "me"), &[left]);
        assert_eq!(
            store.remove_member(left, &key(30), ME).unwrap(),
            Removal::Removed { label_closed: true }
        );
        let since = open(&mut store, "since");
        add(&mut store, &snap(30, "alice"), &[since]);
        assert_eq!(
            store.restore_member(left, &key(30), 1, true, ME).unwrap(),
            Some(Restored::Elsewhere("since".into()))
        );
        assert!(!store.label(left).unwrap().unwrap().is_open());
        assert_eq!(
            store.membership(&key(30)).unwrap().map(|m| m.label),
            Some(since)
        );

        // A group you closed stays closed.
        store.close_label(solo).unwrap();
        store.remove_member(solo, &key(10), ME).unwrap();
        assert_eq!(
            store.restore_member(solo, &key(10), 1, false, ME).unwrap(),
            Some(Restored::Shut)
        );
        assert!(!store.label(solo).unwrap().unwrap().is_open());

        // The cap holds on this path too.
        let big = open(&mut store, "big");
        fill(&mut store, big, 100..=99 + MAX_LABEL_PINNED);
        let extra = open(&mut store, "extra");
        add(&mut store, &snap(900, "alice"), &[extra]);
        store.remove_member(extra, &key(900), ME).unwrap();
        assert_eq!(
            store.restore_member(extra, &key(900), 1, true, ME).unwrap(),
            Some(Restored::Back(LabelPin::OverCap))
        );
        assert!(!label_pinned(&store, 900));
        assert_eq!(pin_count(&store), MAX_LABEL_PINNED as usize);

        // Gone: no label, or no PR.
        assert_eq!(
            store.restore_member(999, &key(1), 1, true, ME).unwrap(),
            None
        );
        assert_eq!(
            store.restore_member(big, &key(4000), 1, true, ME).unwrap(),
            None
        );
    }

    fn open_mine(store: &mut Store, text: &str) -> LabelId {
        store
            .create_or_reuse_label(&name(text), None, LabelKind::Mine)
            .unwrap()
            .0
    }

    fn mine_pinned(store: &Store, number: u32) -> bool {
        store
            .conn
            .query_row(
                "SELECT mine_pinned_at IS NOT NULL FROM prs
                 WHERE repo = 'org/repo' AND number = ?1",
                [number],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn a_label_keeps_the_kind_it_was_created_with() {
        let mut store = Store::open_in_memory().unwrap();
        let mine = open_mine(&mut store, "sanic rings");
        assert_eq!(store.label(mine).unwrap().unwrap().kind, LabelKind::Mine);
        // Reusing it by name doesn't change it.
        let (again, reused) = store
            .create_or_reuse_label(&name("Sanic Rings"), None, LabelKind::Review)
            .unwrap();
        assert_eq!((again, reused), (mine, Reused::Open));
        assert_eq!(store.label(mine).unwrap().unwrap().kind, LabelKind::Mine);
        let review = open(&mut store, "chili dogs");
        assert_eq!(
            store
                .label_named(&name("chili dogs"))
                .unwrap()
                .unwrap()
                .kind,
            LabelKind::Review
        );
        assert_eq!(LabelKind::of("Me", ME), LabelKind::Mine);
        assert_eq!(LabelKind::of("tails", ME), LabelKind::Review);
        assert_ne!(mine, review);
    }

    /// A label of your PRs pins them whatever the window, under its own cap
    /// and not the review cap, and lists them; a refresh that finds one
    /// merged ends its pin but keeps it in the label, which stays open.
    #[test]
    fn a_label_of_your_prs_pins_them_until_they_merge_and_never_closes_itself() {
        let mut store = Store::open_in_memory().unwrap();
        let mine = open_mine(&mut store, "sanic rings");
        assert_eq!(add(&mut store, &snap(1, ME), &[mine]), LabelPin::Pinned);
        assert!(mine_pinned(&store, 1));
        assert!(!label_pinned(&store, 1));
        assert_eq!(store.mine_pinned_count().unwrap(), 1);
        assert_eq!(store.label_pinned_count().unwrap(), 0);
        assert!(store.is_pinned(&key(1)).unwrap());
        assert_eq!(store.pinned_prs().unwrap(), [key(1)]);
        // Quiet since before the window, and listed anyway.
        let listed = store.my_prs(ME, &[], Some(WINDOW)).unwrap();
        assert_eq!(
            listed.iter().map(|pr| pr.key.number).collect::<Vec<_>>(),
            [1]
        );
        // Membership in it isn't being asked to review.
        assert!(!store.in_open_label(&key(1)).unwrap());

        store.mark_closed(&key(1), ClosedAs::Merged, ME).unwrap();
        assert!(!mine_pinned(&store, 1));
        assert!(store.member_seq(mine, &key(1)).unwrap().is_some());
        assert!(store.label(mine).unwrap().unwrap().is_open());
        assert!(!store.close_if_settled(mine, ME).unwrap());
        assert!(store.label(mine).unwrap().unwrap().is_open());
    }

    /// Copies PR 1, a pinned member of `label`, to each of `numbers`, which
    /// fills a cap far faster than going through `add` for each.
    fn seed_mine_pins(store: &mut Store, label: LabelId, numbers: std::ops::RangeInclusive<u32>) {
        let tx = store.conn.transaction().unwrap();
        tx.execute_batch(
            "CREATE TEMP TABLE seed AS SELECT * FROM prs WHERE repo = 'org/repo' AND number = 1",
        )
        .unwrap();
        for number in numbers {
            tx.execute("UPDATE seed SET number = ?1", [number]).unwrap();
            tx.execute("INSERT INTO prs SELECT * FROM seed", [])
                .unwrap();
            tx.execute(
                "INSERT INTO pr_labels (label_id, repo, number, added_at, seq)
                 SELECT ?1, repo, ?2, added_at, ?2 FROM pr_labels
                 WHERE label_id = ?1 AND repo = 'org/repo' AND number = 1",
                params![label, number],
            )
            .unwrap();
        }
        tx.execute_batch("DROP TABLE seed").unwrap();
        tx.commit().unwrap();
    }

    #[test]
    fn mine_pins_stop_at_their_own_cap() {
        let mut store = Store::open_in_memory().unwrap();
        let mine = open_mine(&mut store, "sanic rings");
        for number in 1..=3 {
            assert_eq!(
                add(&mut store, &snap(number, ME), &[mine]),
                LabelPin::Pinned
            );
        }
        seed_mine_pins(&mut store, mine, 4..=MAX_MINE_PINNED);
        assert_eq!(store.mine_pinned_count().unwrap(), MAX_MINE_PINNED);
        assert_eq!(
            add(&mut store, &snap(MAX_MINE_PINNED + 1, ME), &[mine]),
            LabelPin::OverCap
        );
        // The review cap is untouched.
        let review = open(&mut store, "chili dogs");
        assert_eq!(
            add(&mut store, &snap(5000, "tails"), &[review]),
            LabelPin::Pinned
        );
        // Removing one frees its slot for the next pin.
        store.remove_member(mine, &key(1), ME).unwrap();
        assert!(!mine_pinned(&store, 1));
        assert_eq!(
            store.label_repin(&key(MAX_MINE_PINNED + 1), ME).unwrap(),
            LabelPin::Pinned
        );
        // Closing the label ends its pins; reopening pins them again.
        assert!(store.close_label(mine).unwrap());
        assert_eq!(store.mine_pinned_count().unwrap(), 0);
        let pins = store.reopen_label(mine, ME).unwrap().unwrap();
        assert_eq!(pins.pinned, MAX_MINE_PINNED);
    }

    #[test]
    fn clear_finished_takes_out_merged_and_closed_members_and_its_undo_puts_them_back() {
        let mut store = Store::open_in_memory().unwrap();
        let mine = open_mine(&mut store, "sanic rings");
        for number in 1..=4 {
            add(&mut store, &snap(number, ME), &[mine]);
        }
        store.mark_closed(&key(2), ClosedAs::Merged, ME).unwrap();
        store.mark_closed(&key(3), ClosedAs::Closed, ME).unwrap();
        let cleared = store.clear_finished(mine).unwrap();
        assert_eq!(cleared, [(key(2), 2), (key(3), 3)]);
        assert_eq!(store.label(mine).unwrap().unwrap().members, 2);
        assert!(store.label(mine).unwrap().unwrap().is_open());
        assert!(mine_pinned(&store, 1));

        let undo = [Cleared {
            label: mine,
            name: "mine".into(),
            members: cleared,
        }];
        assert_eq!(store.restore_cleared(&undo, ME).unwrap(), [Some(2)]);
        assert_eq!(store.member_seq(mine, &key(2)).unwrap(), Some(2));
        assert_eq!(store.member_seq(mine, &key(3)).unwrap(), Some(3));
        // Merged and closed: back, but not polled.
        assert!(!mine_pinned(&store, 2));
        assert_eq!(store.clear_finished(mine).unwrap().len(), 2);
        store.delete_label(mine).unwrap();
        assert_eq!(store.restore_cleared(&undo, ME).unwrap(), [None]);
    }

    /// What `serve` recorded since the command looked stays, and a name taken
    /// by a group of the other kind since leaves nothing written.
    #[test]
    fn record_and_add_mine_decides_by_what_the_store_has_when_it_writes() {
        let mut store = Store::open_in_memory().unwrap();
        let stale = PrSnapshot {
            title: "As the command read it".into(),
            head_sha: "old".into(),
            ..snap(1, ME)
        };
        let read = ReadPr {
            snapshot: &stale,
            closed: None,
            profile: "default",
        };
        open(&mut store, "chaos");
        let refused = store
            .record_and_add_mine(&read, &name("chaos"), ME, 9)
            .unwrap();
        assert!(matches!(refused, MineAdd::OtherKind(_)), "{refused:?}");
        assert!(store.pr_summary(&key(1)).unwrap().is_none());

        store.record_whole(&snap(1, ME), ME, "serve", &[]).unwrap();
        let before = store.known(&key(1)).unwrap();
        let added = store
            .record_and_add_mine(&read, &name("rings"), ME, 9)
            .unwrap();
        assert!(matches!(added, MineAdd::Added(_)), "{added:?}");
        assert_eq!(store.known(&key(1)).unwrap(), before);
        let now = store.pr_summary(&key(1)).unwrap().unwrap();
        assert_eq!(
            (now.profile.as_str(), now.title),
            ("serve", snap(1, ME).title)
        );

        // One nothing recorded is.
        let fresh = snap(2, ME);
        let read = ReadPr {
            snapshot: &fresh,
            closed: Some(ClosedAs::Merged),
            profile: "default",
        };
        store
            .record_and_add_mine(&read, &name("rings"), ME, 9)
            .unwrap();
        assert_eq!(store.closed_as(&key(2)).unwrap(), Some(ClosedAs::Merged));
        assert!(store.membership(&key(2)).unwrap().is_some());
    }

    /// A PR grouped since the import looked stays, as does a baseline
    /// recorded since, and a name a review group took leaves nothing behind.
    #[test]
    fn import_mine_decides_by_what_the_store_has_when_it_writes() {
        let mut store = Store::open_in_memory().unwrap();
        let stale = PrSnapshot {
            head_sha: "old".into(),
            ..snap(1, ME)
        };
        let read = ReadPr {
            snapshot: &stale,
            closed: None,
            profile: "default",
        };
        open(&mut store, "chaos");
        let refused = store.import_mine(&read, &name("chaos"), ME).unwrap();
        assert!(matches!(refused, MineImport::OtherKind(_)), "{refused:?}");
        assert!(store.pr_summary(&key(1)).unwrap().is_none());

        store.record_whole(&snap(1, ME), ME, "serve", &[]).unwrap();
        let before = store.known(&key(1)).unwrap();
        store.add_mine(&key(1), &name("rings"), ME, 1).unwrap();
        assert_eq!(
            store.import_mine(&read, &name("emeralds"), ME).unwrap(),
            MineImport::Grouped("rings".into())
        );
        assert!(store.label_named(&name("emeralds")).unwrap().is_none());

        let rings = store.membership(&key(1)).unwrap().unwrap().label;
        store.remove_member(rings, &key(1), ME).unwrap();
        assert_eq!(
            store.import_mine(&read, &name("emeralds"), ME).unwrap(),
            MineImport::Added {
                created: true,
                pinned: LabelPin::Pinned
            }
        );
        assert_eq!(store.known(&key(1)).unwrap(), before);
    }

    /// The place a cleared or removed last member had goes to the next one
    /// that joins. Put back, it's ahead of that one, and no two share it.
    #[test]
    fn members_put_back_share_no_place_with_ones_that_joined_since() {
        let mut store = Store::open_in_memory().unwrap();
        let rings = open_mine(&mut store, "rings");
        for number in 1..=6 {
            store
                .record_whole(&snap(number, ME), ME, "default", &[])
                .unwrap();
        }
        let order = |store: &Store| -> Vec<(u32, i64)> {
            store
                .label_members(rings, ME, &[])
                .unwrap()
                .iter()
                .map(|m| (m.member.key().number, m.seq))
                .collect()
        };
        for number in 1..=3 {
            store.add_member(rings, &key(number), ME).unwrap();
        }
        for number in [2, 3] {
            store
                .mark_closed(&key(number), ClosedAs::Merged, ME)
                .unwrap();
        }
        let undo = store.clear_all_finished().unwrap();
        store.add_member(rings, &key(4), ME).unwrap();
        assert_eq!(order(&store), [(1, 1), (4, 2)]);
        assert_eq!(store.restore_cleared(&undo, ME).unwrap(), [Some(2)]);
        assert_eq!(order(&store), [(1, 1), (2, 2), (3, 3), (4, 4)]);
        // Again, it changes nothing.
        assert_eq!(store.restore_cleared(&undo, ME).unwrap(), [Some(0)]);
        assert_eq!(order(&store), [(1, 1), (2, 2), (3, 3), (4, 4)]);

        // As for one removed by hand, and one a move took out.
        store.remove_member(rings, &key(4), ME).unwrap();
        store.add_member(rings, &key(5), ME).unwrap();
        store.restore_member(rings, &key(4), 4, false, ME).unwrap();
        assert_eq!(order(&store), [(1, 1), (2, 2), (3, 3), (4, 4), (5, 5)]);
        let MineAdd::Added(added) = store.add_mine(&key(5), &name("chaos"), ME, 1).unwrap() else {
            panic!("not added");
        };
        store.add_member(rings, &key(6), ME).unwrap();
        store
            .undo_add(added.label, &added.joined, added.was, &added.undo, ME)
            .unwrap();
        assert_eq!(
            order(&store),
            [(1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, 6)]
        );
    }

    /// Every group goes back, or none does.
    #[test]
    fn an_undo_of_a_clear_that_fails_puts_nothing_back() {
        let mut store = Store::open_in_memory().unwrap();
        let mut labels = Vec::new();
        for (number, group) in [(1, "rings"), (2, "emeralds")] {
            let label = open_mine(&mut store, group);
            store
                .record_whole(&snap(number, ME), ME, "default", &[])
                .unwrap();
            store.add_member(label, &key(number), ME).unwrap();
            store
                .mark_closed(&key(number), ClosedAs::Merged, ME)
                .unwrap();
            labels.push(label);
        }
        let undo = store.clear_all_finished().unwrap();
        assert_eq!(undo.len(), 2);
        let last = undo[1].label;
        store
            .conn
            .execute_batch(&format!(
                "CREATE TRIGGER full BEFORE INSERT ON pr_labels WHEN NEW.label_id = {last}
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END"
            ))
            .unwrap();
        assert!(store.restore_cleared(&undo, ME).is_err());
        for label in &labels {
            assert_eq!(store.label(*label).unwrap().unwrap().members, 0);
        }
        store.conn.execute_batch("DROP TRIGGER full").unwrap();
        assert_eq!(
            store.restore_cleared(&undo, ME).unwrap(),
            [Some(1), Some(1)]
        );
    }

    #[test]
    fn stack_siblings_are_of_the_kind_asked_for() {
        let mut store = Store::open_in_memory().unwrap();
        let in_stack = |number: u32, position: u32, author: &str| PrSnapshot {
            stack: Some(sanic_core::stack::GitHubStack {
                place: StackPlace {
                    number: 9,
                    position,
                    size: 3,
                },
                members: vec![],
            }),
            ..snap(number, author)
        };
        store
            .record_whole(&in_stack(1, 1, ME), ME, "default", &[])
            .unwrap();
        store
            .record_whole(&in_stack(2, 2, "tails"), ME, "default", &[])
            .unwrap();
        store
            .record_whole(&in_stack(3, 3, ME), ME, "default", &[])
            .unwrap();
        assert_eq!(
            stack_siblings(&store.conn, &key(1), LabelKind::Mine, ME).unwrap(),
            [key(3)]
        );
        assert_eq!(
            stack_siblings(&store.conn, &key(1), LabelKind::Review, ME).unwrap(),
            [key(2)]
        );
    }

    #[test]
    fn a_stack_split_between_groups_stays_split() {
        let mut store = Store::open_in_memory().unwrap();
        for number in 1..=4 {
            let snap = PrSnapshot {
                author: ME.into(),
                ..stacked(number, 7, number)
            };
            store.record_whole(&snap, ME, "default", &[]).unwrap();
        }
        let rings = open_mine(&mut store, "rings");
        let emeralds = open_mine(&mut store, "emeralds");
        store.add_member(rings, &key(1), ME).unwrap();
        store.add_member(rings, &key(2), ME).unwrap();
        store.add_member(emeralds, &key(3), ME).unwrap();

        // 2 shares 1's group and 4 is in none, so both go; 3 has its own.
        let MineAdd::Added(added) = store.add_mine(&key(1), &name("chaos"), ME, 10).unwrap() else {
            panic!("not added");
        };
        assert_eq!(added.joined, [key(1), key(2), key(4)]);
        let left = StackLeft {
            key: key(3),
            group: "emeralds".into(),
        };
        assert_eq!(added.left, [left]);
        assert!(store.member_seq(emeralds, &key(3)).unwrap().is_some());

        // The ones in the group added to aren't left behind.
        let stack = store
            .stack_to_add(&key(3), &name("Chaos"), LabelKind::Mine, ME)
            .unwrap();
        assert_eq!(stack.add, [key(1), key(2), key(4)]);
        assert!(stack.left.is_empty());
    }

    #[test]
    fn add_mine_adds_your_pr_and_your_stack_and_refuses_the_other_kind() {
        let mut store = Store::open_in_memory().unwrap();
        let in_stack = |number: u32, position: u32, author: &str| PrSnapshot {
            stack: Some(sanic_core::stack::GitHubStack {
                place: StackPlace {
                    number: 9,
                    position,
                    size: 4,
                },
                members: vec![],
            }),
            ..snap(number, author)
        };
        for (number, author) in [(1, ME), (2, "tails"), (3, ME), (4, ME)] {
            store
                .record_whole(&in_stack(number, number, author), ME, "default", &[])
                .unwrap();
        }
        // At most two: the PR and the first sibling of yours.
        let MineAdd::Added(added) = store.add_mine(&key(1), &name("Rings"), ME, 2).unwrap() else {
            panic!("not added");
        };
        assert_eq!(added.name, "Rings");
        assert_eq!(added.was, LabelWas::New);
        assert_eq!(added.joined, [key(1), key(3)]);
        assert_eq!(added.over_cap, 0);
        let label = store.label(added.label).unwrap().unwrap();
        assert_eq!(label.kind, LabelKind::Mine);
        assert!(mine_pinned(&store, 1) && mine_pinned(&store, 3));

        // Again, from the top: only what's new joins.
        let MineAdd::Added(again) = store.add_mine(&key(4), &name("rings"), ME, 10).unwrap() else {
            panic!("not added");
        };
        assert_eq!(again.was, LabelWas::Open);
        assert_eq!(again.joined, [key(4)]);

        // Closed: the name makes a fresh group, which the PRs join.
        assert!(store.close_label(added.label).unwrap());
        let MineAdd::Added(fresh) = store.add_mine(&key(1), &name("rings"), ME, 10).unwrap() else {
            panic!("not added");
        };
        assert_eq!(fresh.was, LabelWas::New);
        assert_ne!(fresh.label, added.label);
        assert_eq!(fresh.joined, [key(1), key(3), key(4)]);
        assert!(fresh.undo.moved.is_empty());
        assert!(!store.label(added.label).unwrap().unwrap().is_open());

        // In another group of yours: moved with its stack, each place
        // kept for an Undo.
        let MineAdd::Added(moved) = store.add_mine(&key(4), &name("emeralds"), ME, 10).unwrap()
        else {
            panic!("not added");
        };
        assert_eq!(moved.joined, [key(4), key(1), key(3)]);
        let from: Vec<(u32, LabelId, i64)> = moved
            .undo
            .moved
            .iter()
            .map(|m| (m.key.number, m.from, m.seq))
            .collect();
        assert_eq!(
            from,
            [
                (4, fresh.label, 3),
                (1, fresh.label, 1),
                (3, fresh.label, 2)
            ]
        );
        assert!(
            moved.undo.finished.is_empty(),
            "groups of yours never close"
        );
        assert!(mine_pinned(&store, 4));

        // Refused, with nothing written: a group of reviews, someone
        // else's PR, a PR not tracked.
        let speed = open(&mut store, "sanic-speed");
        assert!(matches!(
            store.add_mine(&key(1), &name("SANIC-SPEED"), ME, 10).unwrap(),
            MineAdd::OtherKind(label) if label.id == speed
        ));
        assert!(store.member_seq(speed, &key(1)).unwrap().is_none());
        assert_eq!(
            store.add_mine(&key(2), &name("rings"), ME, 10).unwrap(),
            MineAdd::NotYours
        );
        assert_eq!(
            store.add_mine(&key(99), &name("fresh"), ME, 10).unwrap(),
            MineAdd::NotTracked
        );
        assert!(store.label_named(&name("fresh")).unwrap().is_none());
    }

    #[test]
    fn merging_moves_members_but_never_across_kinds_or_from_or_into_a_closed_label() {
        let mut store = Store::open_in_memory().unwrap();
        let rings = open_mine(&mut store, "rings");
        let emeralds = open_mine(&mut store, "emeralds");
        add(&mut store, &snap(1, ME), &[rings]);
        add(&mut store, &snap(2, ME), &[emeralds]);
        add(&mut store, &snap(3, ME), &[emeralds]);

        assert_eq!(
            store.merge_label(emeralds, rings, ME).unwrap(),
            Merged::Done { moved: 2 }
        );
        assert!(store.label(emeralds).unwrap().is_none());
        let merged = store.label(rings).unwrap().unwrap();
        assert_eq!(merged.members, 3);
        assert_eq!(store.member_seq(rings, &key(3)).unwrap(), Some(3));
        assert!(mine_pinned(&store, 2) && mine_pinned(&store, 3));

        let review = open(&mut store, "chili dogs");
        assert_eq!(
            store.merge_label(review, rings, ME).unwrap(),
            Merged::OtherKind
        );
        assert_eq!(store.merge_label(999, rings, ME).unwrap(), Merged::NotFound);
        let shut = open_mine(&mut store, "shut");
        store.close_label(shut).unwrap();
        assert_eq!(
            store.merge_label(shut, rings, ME).unwrap(),
            Merged::NotFound
        );
        assert_eq!(
            store.merge_label(rings, shut, ME).unwrap(),
            Merged::NotFound
        );
        // Renaming a closed label to an open one's name merges nothing.
        assert_eq!(
            store.rename_label(shut, &name("RINGS")).unwrap(),
            Renamed::Done
        );
        assert_eq!(
            store.rename_label(rings, &name("x")).unwrap(),
            Renamed::Done
        );
    }

    /// A database from before one group per PR keeps each PR's newest open
    /// membership, lets closed groups' members go, and ends the pins no
    /// open group holds any more.
    #[test]
    fn the_one_group_migration_keeps_each_prs_newest_open_group() {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        let before = crate::MIGRATIONS
            .iter()
            .position(|sql| sql.contains("A PR is in at most one group"))
            .unwrap();
        for sql in &crate::MIGRATIONS[..before] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", u32::try_from(before).unwrap())
            .unwrap();
        // Every column a row needs, filled with nothing in particular.
        let needed: Vec<(String, String)> = conn
            .prepare("SELECT name, type FROM pragma_table_info('prs') WHERE \"notnull\" AND dflt_value IS NULL")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for number in 1..=4 {
            let (names, values): (Vec<String>, Vec<String>) = needed
                .iter()
                .map(|(name, ty)| {
                    let value = match name.as_str() {
                        "repo" => "'org/repo'".to_owned(),
                        "number" => number.to_string(),
                        _ if ty.eq_ignore_ascii_case("INTEGER") => "0".to_owned(),
                        _ => "''".to_owned(),
                    };
                    (name.clone(), value)
                })
                .unzip();
            conn.execute(
                &format!(
                    "INSERT INTO prs ({}) VALUES ({})",
                    names.join(", "),
                    values.join(", ")
                ),
                [],
            )
            .unwrap();
        }
        conn.execute_batch(
            "UPDATE prs SET label_pinned_at = '2026-01-01T00:00:00Z';
             INSERT INTO labels (id, name, name_key, created_at, closed_at, closed_why) VALUES
                 (1, 'old', 'old', '2026-01-01T00:00:00Z', NULL, NULL),
                 (2, 'new', 'new', '2026-01-02T00:00:00Z', NULL, NULL),
                 (3, 'shut', 'shut', '2026-01-03T00:00:00Z', '2026-01-04T00:00:00Z', 'you');
             -- 1: joined old last. 2: joined both at once, new created last.
             -- 3: in a closed group only. 4: in old and the closed group.
             INSERT INTO pr_labels (label_id, repo, number, added_at, seq) VALUES
                 (2, 'org/repo', 1, '2026-01-05T00:00:00Z', 1),
                 (1, 'org/repo', 1, '2026-01-06T00:00:00Z', 1),
                 (1, 'org/repo', 2, '2026-01-05T00:00:00Z', 2),
                 (2, 'org/repo', 2, '2026-01-05T00:00:00Z', 2),
                 (3, 'org/repo', 3, '2026-01-03T00:00:00Z', 1),
                 (3, 'org/repo', 4, '2026-01-03T00:00:00Z', 2),
                 (1, 'org/repo', 4, '2026-01-02T00:00:00Z', 3);",
        )
        .unwrap();
        crate::migrate(&mut conn).unwrap();

        let rows: Vec<(LabelId, u32, bool)> = conn
            .prepare("SELECT label_id, number, released FROM pr_labels ORDER BY number, label_id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                (1, 1, false),
                (2, 2, false),
                (3, 3, true),
                (1, 4, false),
                (3, 4, true)
            ]
        );
        let pinned: Vec<u32> = conn
            .prepare("SELECT number FROM prs WHERE label_pinned_at IS NOT NULL ORDER BY number")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(pinned, [1, 2, 4]);
        // The closed group's name is free for a new one.
        let mut store = Store { conn };
        let (fresh, reused) = store
            .create_or_reuse_label(&name("SHUT"), None, LabelKind::Review)
            .unwrap();
        assert_eq!(reused, Reused::New);
        assert_ne!(fresh, 3);
    }
}
