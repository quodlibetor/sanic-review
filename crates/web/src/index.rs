//! The index: reviews you owe and your PRs, as the TUI shows them.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use axum::{
    Form, Router,
    extract::{RawQuery, State},
    http::HeaderName,
    response::{IntoResponse, Redirect},
    routing::post,
};
use color_eyre::eyre::Result;
use maud::{Markup, html};
use sanic_core::{
    clock::{WindowChoice, window_start},
    hold::ClaudeHold,
    label::clean_title,
    manual::ManualReviews,
    pr::PrKey,
    reviewers::ClearedBy,
    run::RunKind,
    skip::{PrFacts, Skip},
    start::{ReviewNow, Why},
    state::{Approval, Block, Checks, Merge, PrState, Urgency},
};
use sanic_store::{
    Decided, Label, LabelKind, List, Member, MemberRow, MyPr, OwedReview, RowFacts, is_approved,
};
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, Shared,
    cells::{LeadPop, ReviewedBy, plural},
    filter::{self, IndexQuery, RowValues, Side, count},
    groups,
    groups::GroupRows,
    hold,
    labels::{Group, closed_tag, loose_copy},
    output,
    page::{self, Kind, countdown, csrf_field, drafts, keycap, pr_ref, row_key},
    pr_href,
    row_groups::{self, RowGroups},
    status::{Shape, Tag, Tone},
};

/// What the index shows, read from the store and `serve`'s shared state.
pub struct Overview {
    pub owed: Vec<OwedReview>,
    /// Owed reviews by an author `authors` excludes: left off the list, but
    /// their pages still work.
    pub unlisted: Vec<OwedReview>,
    pub mine: Vec<MyPr>,
    /// How long until each debounced review is queued.
    pub waiting: HashMap<PrKey, Duration>,
    /// Owed reviews that aren't reviewed automatically, and why.
    pub skipped: HashMap<PrKey, Skip>,
    /// PRs with a review you haven't looked at yet.
    pub unseen: HashSet<PrKey>,
    /// What the index shows of each listed PR beyond its list entry; see
    /// [`Overview::load_facts`].
    pub facts: HashMap<PrKey, RowFacts>,
    /// How many PRs of each list the recency window hides, as the last
    /// reconcile under it counted; also loaded by `load_facts`.
    pub hidden: Hidden,
    /// What manual reviews hold, read once so a reload midway can't split
    /// the page.
    pub manual: ManualReviews,
}

/// Open PRs the recency window leaves out of each list, if counted.
#[derive(Debug, Clone, Copy, Default)]
pub struct Hidden {
    pub owed: Option<u32>,
    pub mine: Option<u32>,
}

impl Overview {
    pub fn load(app: &App) -> Result<Self> {
        let now = Instant::now();
        let waiting = app
            .due
            .borrow()
            .iter()
            .map(|(key, due)| (key.clone(), due.saturating_duration_since(now)))
            .collect();
        let since = since(app);
        let store = app.store();
        let (skipped, owed, unlisted) =
            sort_owed(app, store.owed_reviews(&app.me, since.as_deref())?);
        Ok(Self {
            skipped,
            mine: store.my_prs(&app.me, &app.ignore_authors(), since.as_deref())?,
            unseen: store.unseen()?,
            owed,
            unlisted,
            waiting,
            facts: HashMap::new(),
            hidden: Hidden::default(),
            manual: app.manual_reviews(),
        })
    }

    /// [`Overview::load`] for `key` alone, whatever the recency window:
    /// what a PR's own page, its strip's poll and its Review now decide
    /// from. Only `owed` (or `unlisted`), `skipped`, `waiting` and
    /// `manual` are filled in, and only for `key`.
    pub fn load_pr(app: &App, key: &PrKey) -> Result<Self> {
        let waiting = app
            .due
            .borrow()
            .get(key)
            .map(|due| (key.clone(), due.saturating_duration_since(Instant::now())))
            .into_iter()
            .collect();
        let owed = app.store().owed_review(key, &app.me)?;
        let (skipped, owed, unlisted) = sort_owed(app, owed.into_iter().collect());
        Ok(Self {
            owed,
            unlisted,
            mine: Vec::new(),
            waiting,
            skipped,
            unseen: HashSet::new(),
            facts: HashMap::new(),
            hidden: Hidden::default(),
            manual: app.manual_reviews(),
        })
    }

    /// [`Overview::load`] for the `members` of a label, whatever the
    /// recency window: only `owed` (listed and unlisted alike), `mine`,
    /// `skipped`, `waiting`, `unseen`, `facts` and `manual` are filled in,
    /// and only for them.
    pub(crate) fn load_label(app: &App, members: &[MemberRow]) -> Result<Self> {
        let due = app.due.borrow();
        let now = Instant::now();
        let waiting = members
            .iter()
            .filter_map(|m| {
                let key = m.member.key();
                Some((key.clone(), due.get(key)?.saturating_duration_since(now)))
            })
            .collect();
        drop(due);
        let owed = members
            .iter()
            .filter_map(|m| match &m.member {
                Member::Owed(pr) => Some(pr.clone()),
                Member::Mine(_) => None,
            })
            .collect();
        let mine = members
            .iter()
            .filter_map(|m| match &m.member {
                Member::Mine(pr) => Some(pr.clone()),
                Member::Owed(_) => None,
            })
            .collect();
        let (skipped, owed, unlisted) = sort_owed(app, owed);
        let store = app.store();
        let mut facts = HashMap::new();
        for member in members {
            let key = member.member.key();
            facts.insert(key.clone(), store.row_facts(key, &app.me)?);
        }
        Ok(Self {
            owed: owed.into_iter().chain(unlisted).collect(),
            unlisted: Vec::new(),
            mine,
            waiting,
            skipped,
            unseen: store.unseen()?,
            facts,
            hidden: Hidden::default(),
            manual: app.manual_reviews(),
        })
    }

    /// Reads [`Overview::facts`], which only the index needs.
    pub fn load_facts(&mut self, app: &App) -> Result<()> {
        let store = app.store();
        let keys = self.owed.iter().map(|pr| &pr.key);
        for key in keys.chain(self.mine.iter().map(|pr| &pr.key)) {
            self.facts
                .insert(key.clone(), store.row_facts(key, &app.me)?);
        }
        let days = app.window.borrow().days();
        self.hidden = Hidden {
            owed: store.hidden(List::Owed, days)?,
            mine: store.hidden(List::Mine, days)?,
        };
        Ok(())
    }

    /// Whether `key` is on the reviews-you-owe list.
    pub fn is_listed(&self, key: &PrKey) -> bool {
        self.owed.iter().any(|pr| &pr.key == key)
    }

    /// The owed review of `key`, listed or not.
    pub fn owed_review(&self, key: &PrKey) -> Option<&OwedReview> {
        self.owed
            .iter()
            .chain(&self.unlisted)
            .find(|pr| &pr.key == key)
    }

    fn decided(&self, key: &PrKey) -> Option<&Decided> {
        self.facts.get(key)?.decided.as_ref()
    }

    /// Accepted drafts not yet posted.
    fn to_post(&self, key: &PrKey) -> u32 {
        self.decided(key).map_or(0, |d| d.accepted)
    }

    fn merge(&self, key: &PrKey) -> Option<Merge> {
        self.facts.get(key).map(|f| f.merge)
    }

    /// Every draft rejected and no review of yours, with no newer review
    /// on its way, queued, running or waiting out the quiet period.
    fn submit_review(&self, key: &PrKey) -> bool {
        !self.waiting.contains_key(key) && self.decided(key).is_some_and(Decided::submit_review)
    }
}

/// The reviews you owe in `owed`, as the lists sort them: why each that
/// isn't reviewed automatically isn't, and the listed apart from the
/// unlisted.
pub(crate) fn sort_owed(
    app: &App,
    owed: Vec<OwedReview>,
) -> (HashMap<PrKey, Skip>, Vec<OwedReview>, Vec<OwedReview>) {
    let skips = app.skips.borrow();
    let skipped = owed
        .iter()
        .filter_map(|pr| {
            let facts = PrFacts {
                profile: &pr.profile,
                title: &pr.title,
                author: &pr.author,
                is_draft: pr.is_draft,
                archived: pr.archived,
                head_sha: &pr.head_sha,
                head_reviewers: &pr.head_reviewers,
                me: &app.me,
                approved_by_me: pr.approved_by_me,
                review_requested: pr.review_requested,
            };
            Some((pr.key.clone(), skips.decide(&facts)?))
        })
        .collect();
    let (owed, unlisted) = owed
        .into_iter()
        .partition(|pr| !skips.unlisted(&pr.profile, &pr.author));
    (skipped, owed, unlisted)
}

/// The start of the recency window the lists are cut to.
pub(crate) fn since(app: &App) -> Option<String> {
    window_start(app.clock.now(), app.window.borrow().days())
}

/// Just the reviews you owe, listed and unlisted, as [`Overview::load`]
/// reads them.
pub fn owed_reviews(app: &App) -> Result<(Vec<OwedReview>, Vec<OwedReview>)> {
    let owed = app.store().owed_reviews(&app.me, since(app).as_deref())?;
    let skips = app.skips.borrow();
    Ok(owed
        .into_iter()
        .partition(|pr| !skips.unlisted(&pr.profile, &pr.author)))
}

/// Whether nothing is queued for `pr` because `manual` only lists its
/// author's PRs, and nothing is on its way or says to skip it.
pub fn not_queued(pr: &OwedReview, overview: &Overview) -> bool {
    pr.listed(&overview.manual)
        && !pr.archived
        && matches!(pr.latest_status(), None | Some("superseded"))
        && !overview.skipped.contains_key(&pr.key)
        && !overview.waiting.contains_key(&pr.key)
}

/// An owed review's status, as the TUI's status column words it, and the
/// CSS class it's shown with.
pub fn owed_status(pr: &OwedReview, overview: &Overview) -> (String, &'static str) {
    let latest = pr.latest_status();
    // A skip says why nothing will happen; a review waiting out the quiet
    // period is newer news than the last run.
    match (overview.waiting.get(&pr.key), latest) {
        _ if pr.archived => ("archived".into(), "dim"),
        _ if let Some(skip) = overview.skipped.get(&pr.key) => (skip.status(), "dim"),
        (Some(left), _) => (format!("waiting {}", countdown(left.as_secs())), "dim"),
        _ if not_queued(pr, overview) => ("not queued".into(), "dim"),
        (None, None) => ("waiting".into(), "dim"),
        (None, Some("queued")) if pr.held(&overview.manual) => ("held".into(), "held"),
        (None, Some("queued")) => ("queued".into(), "running"),
        (None, Some("running")) => ("running".into(), "running"),
        (None, Some("succeeded")) if pr.latest_run.as_ref().is_some_and(|r| r.no_update) => {
            ("no update".into(), "ok")
        }
        (None, Some("succeeded")) => ("drafted".into(), "ok"),
        (None, Some(status @ ("failed" | "crashed"))) => (status.into(), "bad"),
        (None, Some(other)) => (other.into(), "dim"),
    }
}

/// What `r` and Review now offer for `pr`, a review you owe, as the
/// TUI's `r` decides.
pub fn owed_now(pr: &OwedReview, overview: &Overview) -> ReviewNow {
    pr.review_now(
        overview.skipped.get(&pr.key),
        &overview.manual,
        overview.waiting.contains_key(&pr.key),
    )
}

/// What `r` and Review now offer for `key`, which is `yours` or else a
/// review you owe if the lists have it.
pub fn review_now(key: &PrKey, overview: &Overview, yours: bool) -> ReviewNow {
    if yours {
        return ReviewNow::Yours;
    }
    overview
        .owed_review(key)
        .map_or(ReviewNow::Nothing, |pr| owed_now(pr, overview))
}

/// Tells htmx the address bar's URL once the toolbar's request swaps in.
const HX_REPLACE_URL: HeaderName = HeaderName::from_static("hx-replace-url");

/// The routes that keep a choice of what the lists show.
pub(crate) fn choices() -> Router<Shared> {
    Router::new()
        .route("/window", post(set_window))
        .route("/hide-approved", post(set_hide_approved))
}

pub async fn index(
    State(app): State<Shared>,
    RawQuery(raw): RawQuery,
) -> Result<impl IntoResponse, Error> {
    let query = IndexQuery::parse(raw.as_deref()).map_err(Error::BadRequest)?;
    let mut overview = Overview::load(&app)?;
    overview.load_facts(&app)?;
    let hide_approved = app.store().hide_approved()?;
    let listed = Listed::of(&overview, query.archived, hide_approved);
    let values: Vec<RowValues> = listed
        .owed
        .iter()
        .map(|l| l.values.clone())
        .chain(listed.mine.iter().map(|l| l.values.clone()))
        .collect();
    // The top bar counts the pending drafts of the rows the filter leaves.
    let pending = query.filter.is_active().then(|| {
        values
            .iter()
            .filter(|v| query.filter.matches(v))
            .map(|v| v.pending)
            .sum()
    });
    let rows = RowGroups::load(&app)?;
    let mut groups = GroupRows::load(&app, query.href())?;
    // Whatever the filter leaves: the copy is of what the tab lists.
    let held_by = groups.holders(LabelKind::Mine);
    let loose: Vec<&MyPr> = listed
        .mine
        .iter()
        .map(|l| l.pr)
        .filter(|pr| !pr.archived && !held_by.contains_key(&pr.key))
        .collect();
    if !loose.is_empty() {
        groups.loose = Some(loose_copy(&app, &loose)?);
    }
    let content = html! {
        (row_groups::note(&app, raw.as_deref(), &query.href()))
        (tabs(&app, &overview.hidden, &listed, &query))
        (filter::toolbar(&query, &values, &app.me, &window_chip(&app, &query)))
        (lists(&app, &overview, &rows, &groups, &listed, &query))
        (groups::ticks_bar())
    };
    let page = page::layout(
        &app,
        Kind::Index {
            archived: query.archived,
            pending,
        },
        "Dashboard",
        &content,
    );
    Ok(([(HX_REPLACE_URL, query.href())], page))
}

/// The rows the lists show before the filter, in the store's order, each
/// with its group and what the filter sees of it.
struct Listed<'a> {
    owed: Vec<Listing<'a, OwedReview, OwedGroup>>,
    /// `None` is archived.
    mine: Vec<Listing<'a, MyPr, Option<MyGroup>>>,
    /// The approved PRs `mine` leaves out, or `None` while it shows them.
    approved_hidden: Option<HashSet<&'a PrKey>>,
    /// How many archived PRs each list has, shown or not.
    archived: (usize, usize),
}

struct Listing<'a, P, G> {
    pr: &'a P,
    group: G,
    values: RowValues<'a>,
}

impl<'a> Listed<'a> {
    fn of(overview: &'a Overview, show_archived: bool, hide_approved: bool) -> Self {
        let reviewers = |key: &PrKey| -> Vec<&'a str> {
            overview.facts.get(key).map_or_else(Vec::new, |f| {
                f.reviewers.iter().map(|r| r.login.as_str()).collect()
            })
        };
        let states = |key: &PrKey, state: PrState, is_draft: bool| {
            row_states(
                state,
                overview.merge(key),
                is_draft,
                overview.unseen.contains(key),
            )
        };
        let owed = overview
            .owed
            .iter()
            .filter(|pr| show_archived || !pr.archived)
            .map(|pr| {
                let group = OwedGroup::of(pr, overview);
                let values = RowValues {
                    list: Side::Owed,
                    statuses: if pr.archived {
                        vec![group.status(), "archived"]
                    } else {
                        vec![group.status()]
                    },
                    author: Some(&pr.author),
                    reviewers: reviewers(&pr.key),
                    repo: pr.key.repo.to_string(),
                    states: states(&pr.key, pr.state, pr.is_draft),
                    title: &pr.title,
                    reference: pr.key.to_string(),
                    pending: pr.pending_drafts,
                };
                Listing { pr, group, values }
            })
            .collect();
        let (hidden, mine): (Vec<_>, Vec<_>) = overview
            .mine
            .iter()
            .filter(|pr| show_archived || !pr.archived)
            .partition(|pr| hide_approved && is_approved(pr));
        let mine = mine
            .into_iter()
            .map(|pr| {
                let group = (!pr.archived).then(|| MyGroup::of(pr, overview));
                let values = RowValues {
                    list: Side::Mine,
                    statuses: vec![group.map_or("archived", MyGroup::status)],
                    author: None,
                    reviewers: reviewers(&pr.key),
                    repo: pr.key.repo.to_string(),
                    states: states(&pr.key, pr.state, pr.is_draft),
                    title: &pr.title,
                    reference: pr.key.to_string(),
                    pending: pr.pending_drafts,
                };
                Listing { pr, group, values }
            })
            .collect();
        let archived = (
            overview.owed.iter().filter(|pr| pr.archived).count(),
            overview
                .mine
                .iter()
                .filter(|pr| pr.archived && !(hide_approved && is_approved(pr)))
                .count(),
        );
        Self {
            owed,
            mine,
            archived,
            approved_hidden: hide_approved.then(|| hidden.iter().map(|pr| &pr.key).collect()),
        }
    }
}

/// What the State facet says of a row: its approval, failing CI,
/// conflicts, whether it's a draft, and a review you haven't looked at.
fn row_states(
    state: PrState,
    merge: Option<Merge>,
    is_draft: bool,
    unseen: bool,
) -> Vec<&'static str> {
    let approval = match state.approval {
        Approval::Approved(_) => Some("approved"),
        Approval::ChangesRequested => Some("changes-requested"),
        Approval::Mergeable => Some("mergeable"),
        Approval::None => None,
    };
    let ci = merge.is_some_and(|m| m.ci == Checks::Failing);
    let conflicts = merge.is_some_and(|m| m.block == Some(Block::Conflicts));
    approval
        .into_iter()
        .chain(ci.then_some("ci-failing"))
        .chain(conflicts.then_some("conflicts"))
        .chain(is_draft.then_some("draft-pr"))
        .chain(unseen.then_some("unseen"))
        .collect()
}

/// Where an owed review sits in the index, by what it asks of you.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwedGroup {
    /// Drafts to decide on or post, a review you haven't looked at or
    /// have yet to write, comments to answer, a run that failed, or a
    /// request your commenting review cleared that nobody has approved.
    NeedsYou,
    /// A queued review that won't start until you start it: manual reviews
    /// or the `.claude` hold hold it, and Review now starts it. Nothing is
    /// wrong, so it asks nothing else of you. A run that only waits for its
    /// head's `.claude` check starts by itself and is in flight instead.
    Held,
    /// A review is on its way: waiting out the quiet period, queued or
    /// running.
    InFlight,
    /// Nothing is queued: its author isn't in `auto_review_authors` and
    /// `other_authors` is `list`, so it's only listed until you start a
    /// review. It asks nothing of you until then.
    NotQueued,
    /// Nothing to do now: skipped, archived, or reviewed with nothing left.
    Quiet,
}

impl OwedGroup {
    /// Its [`filter::STATUSES`] value.
    fn status(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs-you",
            Self::Held => "held",
            Self::InFlight => "in-flight",
            Self::NotQueued => "not-queued",
            Self::Quiet => "nothing-to-do",
        }
    }

    pub fn of(pr: &OwedReview, overview: &Overview) -> Self {
        let status = pr.latest_status();
        let (label, class) = owed_status(pr, overview);
        if pr.archived {
            Self::Quiet
        } else if pr.pending_drafts > 0
            || overview.unseen.contains(&pr.key)
            || pr.state.urgency() == Urgency::Act
            || run_failed(class)
            || overview.to_post(&pr.key) > 0
            || overview.submit_review(&pr.key)
            || request_cleared(pr).is_some()
        {
            Self::NeedsYou
        } else if label == "held" && owed_now(pr, overview) == ReviewNow::Start(Why::Held) {
            Self::Held
        } else if overview.skipped.contains_key(&pr.key) {
            Self::Quiet
        } else if not_queued(pr, overview) {
            Self::NotQueued
        } else if matches!(status, None | Some("queued" | "running"))
            || overview.waiting.contains_key(&pr.key)
        {
            Self::InFlight
        } else {
            Self::Quiet
        }
    }
}

/// Whose review cleared the request for `pr`, if nobody has approved it: it
/// still needs review. Archived, it's silent like any other.
pub(crate) fn request_cleared(pr: &OwedReview) -> Option<ClearedBy> {
    pr.request_cleared.filter(|_| !pr.archived)
}

/// Where one of your PRs sits in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MyGroup {
    /// Comments to answer, changes requested or feedback you haven't
    /// pushed since, drafts to decide on or post, or an approval held up
    /// by failing CI or conflicts.
    NeedsYou,
    /// Mergeable, or approved and waiting only on CI or its base.
    Ready,
    /// Not approved, needing re-review, or approved but blocked by
    /// something else GitHub requires, such as another review.
    WaitingOnReviewers,
}

impl MyGroup {
    /// Its [`filter::STATUSES`] value.
    fn status(self) -> &'static str {
        match self {
            Self::NeedsYou => "needs-you",
            Self::Ready => "ready",
            Self::WaitingOnReviewers => "waiting",
        }
    }

    pub fn of(pr: &MyPr, overview: &Overview) -> Self {
        match pr.state.urgency() {
            Urgency::Act => Self::NeedsYou,
            _ if pr.pending_drafts > 0 || overview.to_post(&pr.key) > 0 => Self::NeedsYou,
            Urgency::Good => match approved_block(pr.state, overview.merge(&pr.key)) {
                Some(Block::Conflicts | Block::CiFailing) => Self::NeedsYou,
                Some(Block::Blocked) => Self::WaitingOnReviewers,
                Some(Block::CiPending | Block::Behind) | None => Self::Ready,
            },
            Urgency::Quiet => Self::WaitingOnReviewers,
        }
    }
}

fn owed_needs_you(pr: &OwedReview, overview: &Overview) -> bool {
    OwedGroup::of(pr, overview) == OwedGroup::NeedsYou
}

fn mine_needs_you(pr: &MyPr, overview: &Overview) -> bool {
    // Archived ones are apart from the groups.
    !pr.archived && MyGroup::of(pr, overview) == MyGroup::NeedsYou
}

/// Whether a group's `member` is one of those that need you, as its tab
/// counts them and its bold title says; never one that's merged, closed or
/// gone.
pub(crate) fn needs_you(member: &MemberRow, overview: &Overview) -> bool {
    member.closed_as.is_none()
        && match &member.member {
            Member::Owed(pr) => owed_needs_you(pr, overview),
            Member::Mine(pr) => mine_needs_you(pr, overview),
        }
}

/// Why an approved PR can't merge yet; `None` if it isn't approved, or
/// can merge.
fn approved_block(state: PrState, merge: Option<Merge>) -> Option<Block> {
    match state.approval {
        Approval::Approved(_) => merge?.block,
        _ => None,
    }
}

/// Whether the status [`owed_status`] shows is a run that failed or
/// crashed. A skip or a wait out the quiet period, shown in the run's
/// place, says there's nothing to act on yet.
fn run_failed(class: &str) -> bool {
    class == "bad"
}

/// Whether the status [`owed_status`] shows is a queued run something
/// holds, whether until you start it or only until its head's `.claude`
/// check is in.
fn run_held(label: &str, class: &str) -> bool {
    class == "held" && label == "held"
}

/// A row's lead: the one thing to look at next, shown as a status tag with
/// a line saying why.
struct Lead {
    tag: Tag,
    kind: LeadKind,
}

/// What a lead says, for the cells under it to leave out what it already
/// shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeadKind {
    Drafts,
    Answer,
    ChangesRequested,
    /// Feedback on your PR you haven't pushed since.
    Commented,
    /// Your PR, pushed since its latest feedback.
    Rereview,
    ToPost,
    SubmitReview,
    RequestCleared,
    /// Conflicts or failing CI holding up an approval.
    Block(Block),
    /// Mergeable, or approved and waiting.
    Approval,
    DraftPr,
    /// A run's status, a skip, a wait or an archived PR.
    Run,
}

impl Lead {
    fn new(kind: LeadKind, tag: Tag) -> Self {
        Self { tag, kind }
    }

    fn run(tag: Tag) -> Self {
        Self::new(LeadKind::Run, tag)
    }
}

fn capitalised(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// Whether [`pressing`] has something to lead with: comments to answer,
/// or changes requested that ask you to act.
fn is_pressing(state: PrState) -> bool {
    state.unanswered > 0
        || (state.approval == Approval::ChangesRequested && state.urgency() == Urgency::Act)
}

/// What your own PR's state asks of you, as a lead: comments to answer,
/// else the changes requested.
fn pressing(state: PrState) -> Lead {
    if state.unanswered > 0 {
        let word = format!("{} to answer", state.unanswered);
        Lead::new(LeadKind::Answer, Tag::new(word, Tone::Need, Shape::Ring))
    } else {
        Lead::new(
            LeadKind::ChangesRequested,
            Tag::new("Changes requested", Tone::Bad, Shape::Ring),
        )
    }
}

fn to_post(n: u32) -> Lead {
    Lead::new(
        LeadKind::ToPost,
        Tag::new(format!("{n} to post"), Tone::Need, Shape::Check),
    )
}

fn drafts_lead(n: u32) -> Lead {
    Lead::new(
        LeadKind::Drafts,
        Tag::new(drafts(n), Tone::Need, Shape::Check),
    )
}

fn archived_tag() -> Tag {
    Tag::new("Archived", Tone::Done, Shape::Dash)
}

fn owed_lead(pr: &OwedReview, overview: &Overview, label: &str, class: &str) -> Lead {
    let decided = overview.decided(&pr.key);
    // A newer review on its way says more than the last one's drafts.
    let done = pr.latest_status() == Some("succeeded") && !overview.waiting.contains_key(&pr.key);
    if run_failed(class) || run_held(label, class) {
        Lead::run(needs_you_tag(pr, label))
    } else if pr.pending_drafts > 0 {
        drafts_lead(pr.pending_drafts)
    } else if pr.state.urgency() == Urgency::Act {
        pressing(pr.state)
    } else if let Some(n) = decided.map(|d| d.accepted).filter(|n| *n > 0) {
        to_post(n)
    } else if overview.submit_review(&pr.key) {
        Lead::new(
            LeadKind::SubmitReview,
            Tag::new("Submit review", Tone::Need, Shape::Check),
        )
    } else if request_cleared(pr).is_some() {
        Lead::new(
            LeadKind::RequestCleared,
            Tag::new("Not approved", Tone::Need, Shape::Ring),
        )
    } else if done && decided.is_some_and(|d| d.posted > 0) {
        Lead::run(Tag::new("Posted", Tone::Good, Shape::Check))
    } else {
        Lead::run(owed_run_tag(pr, overview))
    }
}

/// A run that failed or crashed, or one something holds until you start it.
fn needs_you_tag(pr: &OwedReview, label: &str) -> Tag {
    if label != "held" {
        return Tag::new("Failed", Tone::Bad, Shape::Dot);
    }
    queued_tag(pr.claude_hold.as_ref(), true)
}

/// A queued review's tag, by the PR's `.claude` hold and whether `manual`
/// reviews hold it. The former wins, as in the popover: it's the one to know
/// of before you start it.
pub(crate) fn queued_tag(claude: Option<&ClaudeHold>, manual: bool) -> Tag {
    match claude {
        Some(hold) if !hold.findings.is_empty() => {
            Tag::new("Touches .claude", Tone::Safety, Shape::Warning)
        }
        Some(hold) if hold.warns() => Tag::new(".claude unchecked", Tone::Safety, Shape::Warning),
        Some(hold) if hold.waits() => checking_tag(),
        _ if manual => Tag::new("Held", Tone::Held, Shape::Pause),
        _ => Tag::new("Queued", Tone::Run, Shape::Ring),
    }
}

pub(crate) fn running_tag() -> Tag {
    Tag::new("Running", Tone::Run, Shape::Spinner)
}

/// A run waiting for its head's `.claude` check, held or queued to start
/// once that finds nothing.
fn checking_tag() -> Tag {
    Tag::new("Checking .claude", Tone::Run, Shape::Diamond)
}

/// Whether `pr`'s latest run is a review waiting for its head's `.claude`
/// check. A regeneration is started by hand, so the check never holds it.
fn checking(pr: &OwedReview) -> bool {
    pr.latest_run
        .as_ref()
        .is_some_and(|run| run.kind == RunKind::Review)
        && pr.claude_hold.as_ref().is_some_and(ClaudeHold::waits)
}

/// An owed review's tag when nothing of yours is pending: the arms follow
/// [`owed_status`].
fn owed_run_tag(pr: &OwedReview, overview: &Overview) -> Tag {
    let key = &pr.key;
    if pr.archived {
        return archived_tag();
    }
    if let Some(skip) = overview.skipped.get(key) {
        return skip_tag(skip);
    }
    if overview.waiting.contains_key(key) {
        return Tag::new("Debouncing", Tone::Wait, Shape::Clock);
    }
    if not_queued(pr, overview) {
        return Tag::new("Not queued", Tone::Wait, Shape::Dash);
    }
    let quiet = |word: &str, shape| Tag::new(word, Tone::Wait, shape);
    let done = |word: &str| Tag::new(word, Tone::Done, Shape::Dash);
    match pr.latest_status() {
        None => quiet("Waiting", Shape::Ring),
        Some("queued") if checking(pr) => checking_tag(),
        Some("queued") => queued_tag(None, false),
        Some("running") => running_tag(),
        Some("succeeded") if pr.latest_run.as_ref().is_some_and(|r| r.no_update) => {
            quiet("No update", Shape::Check)
        }
        Some("succeeded") => quiet("Reviewed", Shape::Check),
        Some("cancelled") => done("Cancelled"),
        Some("superseded") => done("Superseded"),
        Some(other) => Tag::new(capitalised(other), Tone::Wait, Shape::Ring),
    }
}

/// Why a PR isn't reviewed automatically, as a tag: who settled it, or
/// `Skipped` for a rule, which the popover names.
fn skip_tag(skip: &Skip) -> Tag {
    let done = |word: &str| Tag::new(word, Tone::Done, Shape::Dash);
    match skip {
        Skip::Archived => archived_tag(),
        Skip::Approved => done("You approved"),
        Skip::Reviewed { by, .. } if by.you => done("You reviewed"),
        Skip::Reviewed { .. } => done("Reviewed by others"),
        Skip::Title { .. } | Skip::Author { .. } | Skip::Draft => done("Skipped"),
    }
}

fn my_lead(pr: &MyPr, overview: &Overview) -> Lead {
    if pr.archived {
        return Lead::run(archived_tag());
    }
    let to_post_n = overview.to_post(&pr.key);
    match pr.state.urgency() {
        _ if is_pressing(pr.state) => pressing(pr.state),
        _ if pr.pending_drafts > 0 => drafts_lead(pr.pending_drafts),
        _ if to_post_n > 0 => to_post(to_post_n),
        // Neither is ever approved, so neither meets the approved arms.
        _ if pr.state.commented() => Lead::new(
            LeadKind::Commented,
            Tag::new("Commented", Tone::Need, Shape::Ring),
        ),
        _ if pr.state.needs_rereview() => Lead::new(
            LeadKind::Rereview,
            Tag::new("Needs re-review", Tone::Wait, Shape::Ring),
        ),
        Urgency::Good => {
            let block = approved_block(pr.state, overview.merge(&pr.key));
            let blocked = |word: &str, block| {
                Lead::new(
                    LeadKind::Block(block),
                    Tag::new(word, Tone::Bad, Shape::Dot),
                )
            };
            let approved = |word: &str, tone| {
                Lead::new(LeadKind::Approval, Tag::new(word, tone, Shape::Check))
            };
            match (block, pr.state.approval) {
                (Some(block @ Block::Conflicts), _) => blocked("Conflicts", block),
                (Some(block @ Block::CiFailing), _) => blocked("CI failing", block),
                (_, Approval::Mergeable) => approved("Mergeable", Tone::Mergeable),
                _ => approved("Approved", Tone::Good),
            }
        }
        // What asks you to act has led by now.
        _ if pr.is_draft => Lead::new(
            LeadKind::DraftPr,
            Tag::new("Draft PR", Tone::Wait, Shape::Dash),
        ),
        _ => Lead::run(Tag::new("Waiting", Tone::Wait, Shape::Ring)),
    }
}

/// [`owed_status`] as the index words it: a PR skipped because someone
/// reviewed its head, or you approved it, is just `skipped`, since the row
/// says who.
fn index_status(pr: &OwedReview, overview: &Overview) -> (String, &'static str) {
    match overview.skipped.get(&pr.key) {
        Some(Skip::Reviewed { .. } | Skip::Approved) if !pr.archived => ("skipped".into(), "dim"),
        _ => owed_status(pr, overview),
    }
}

/// Both lists, grouped by what they ask of you. The page rereads them, and
/// the counts, when something changes (see [`crate::live`]), as the TUI
/// rereads the store.
fn lists(
    app: &App,
    overview: &Overview,
    rows: &RowGroups,
    groups: &GroupRows,
    listed: &Listed,
    query: &IndexQuery,
) -> Markup {
    // X shows or hides archived PRs, keeping the filter.
    let toggled = query.with_archived(!query.archived).href();
    html! {
        div #panes hx-get=(query.href()) hx-trigger=(crate::live::TRIGGER) hx-select="#panes"
            hx-select-oob=(filter::REFRESHED) hx-swap="outerHTML" data-archived-href=(toggled)
            data-filtered[query.filter.is_active()] {
            (owed_list(app, overview, rows, groups, listed, query))
            (my_list(app, overview, rows, groups, listed, query))
            (groups.past_link())
            (rows.names())
        }
    }
}

/// The lists' tabs, shown only with the script, which picks one. Each
/// counts its list, and those in it that need you, as its headings do.
/// On their right, the open tab's archived PRs' link and the recency
/// window's note; without the script that one is all the line shows, and
/// each list's heading has the link.
fn tabs(app: &App, hidden: &Hidden, listed: &Listed, query: &IndexQuery) -> Markup {
    let owed = shown(&listed.owed, query);
    let mine = shown(&listed.mine, query);
    let owed_need = owed
        .iter()
        .filter(|l| l.group == OwedGroup::NeedsYou)
        .count();
    let mine_need = mine
        .iter()
        .filter(|l| l.group == Some(MyGroup::NeedsYou))
        .count();
    html! {
        div #tabs .tabs {
            (tab("owed", "Reviews you owe", owed.len(), listed.owed.len(), owed_need))
            (tab("mine", "Your PRs", mine.len(), listed.mine.len(), mine_need))
            div.tabtools {
                @for (side, archived) in [("owed", listed.archived.0), ("mine", listed.archived.1)] {
                    @if let Some(toggle) = archived_toggle(query, archived) {
                        span.atoggle data-for=(side) { (toggle) }
                    }
                }
                (window_notes(app, hidden, query))
            }
        }
    }
}

fn tab(list: &str, title: &str, shown: usize, listed: usize, need: usize) -> Markup {
    html! {
        button.tab type="button" data-tab=(list) aria-controls=(list) aria-pressed="false" {
            (title) " " span.dim { (count(shown, listed)) }
            @if need > 0 {
                " " span.chip.u-act { (need) (if need == 1 { " needs you" } else { " need you" }) }
            }
        }
    }
}

/// The listings the filter leaves.
fn shown<'l, 'a, P, G>(
    listed: &'l [Listing<'a, P, G>],
    query: &IndexQuery,
) -> Vec<&'l Listing<'a, P, G>> {
    listed
        .iter()
        .filter(|l| query.filter.matches(&l.values))
        .collect()
}

/// The link that shows a list's `hidden` archived PRs, or hides them.
/// `None` while there are none.
fn archived_toggle(query: &IndexQuery, hidden: usize) -> Option<Markup> {
    let toggled = query.with_archived(!query.archived).href();
    (query.archived || hidden > 0).then(|| {
        html! {
            a.toggle-archived href=(toggled) {
                @if query.archived { "hide archived" } @else { "show " (hidden) " archived" }
            }
            " " (keycap("X"))
        }
    })
}

fn owed_list(
    app: &App,
    overview: &Overview,
    rows: &RowGroups,
    groups: &GroupRows,
    listed: &Listed,
    query: &IndexQuery,
) -> Markup {
    let archived = listed.archived.0;
    let listed = &listed.owed[..];
    let shown = shown(listed, query);
    let back = query.href();
    let blocks = group_blocks(
        groups,
        LabelKind::Review,
        listed,
        &shown,
        |l| owed_row(app, l.pr, l.group, overview, rows, &back),
        |_, _| None,
        |l| l.group == OwedGroup::NeedsYou,
        query,
        app,
    );
    // A PR in a group shows under it, not in a status section.
    let held_by = groups.holders(LabelKind::Review);
    let loose = |l: &&Listing<OwedReview, OwedGroup>| !held_by.contains_key(&l.pr.key);
    // The section's rows the filter leaves, and how many it has without it.
    let group = |group| -> (Vec<&OwedReview>, usize) {
        let mut prs: Vec<_> = shown
            .iter()
            .filter(|l| l.group == group && loose(l))
            .map(|l| l.pr)
            .collect();
        // New reviews first; otherwise the store's order.
        prs.sort_by_key(|pr| !overview.unseen.contains(&pr.key));
        (
            prs,
            listed
                .iter()
                .filter(|l| l.group == group && loose(l))
                .count(),
        )
    };
    let (need, held, flight, unqueued, quiet) = (
        group(OwedGroup::NeedsYou),
        group(OwedGroup::Held),
        group(OwedGroup::InFlight),
        group(OwedGroup::NotQueued),
        group(OwedGroup::Quiet),
    );
    html! {
        section.list #owed {
            h2 {
                span.ttl { "Reviews you owe " span.dim { (count(shown.len(), listed.len())) } }
                span.sp { @if let Some(toggle) = archived_toggle(query, archived) { (toggle) } }
            }
            (hidden_banner(
                query,
                listed.len() - shown.len(),
                filter::not_applied(&query.filter, Side::Owed, &app.me).as_deref(),
            ))
            @if !need.0.is_empty() {
                (group_section(
                    "owed-needs-you",
                    true,
                    &html! {
                        span.group-h {
                            "Needs you · " (count(need.0.len(), need.1)) (blocks.also_need_you())
                        }
                    },
                    &html! { @for pr in &need.0 { (owed_row(app, pr, OwedGroup::NeedsYou, overview, rows, &back)) } },
                ))
            }
            (blocks.render("owed-groups"))
            @if listed.is_empty() { p.dim { "No reviews requested." } }
            @if !held.0.is_empty() {
                (group_section(
                    "owed-held",
                    true,
                    &html! { span.group-h { "Held · " (count(held.0.len(), held.1)) } },
                    &html! { @for pr in &held.0 { (owed_row(app, pr, OwedGroup::Held, overview, rows, &back)) } },
                ))
            }
            @if !flight.0.is_empty() {
                (group_section(
                    "owed-in-flight",
                    true,
                    &html! { span.group-h { "In flight · " (count(flight.0.len(), flight.1)) } },
                    &html! { @for pr in &flight.0 { (owed_row(app, pr, OwedGroup::InFlight, overview, rows, &back)) } },
                ))
            }
            @if !unqueued.0.is_empty() {
                (group_section(
                    "owed-not-queued",
                    true,
                    &html! { span.group-h { "Not queued · " (count(unqueued.0.len(), unqueued.1)) } },
                    &html! { @for pr in &unqueued.0 { (owed_row(app, pr, OwedGroup::NotQueued, overview, rows, &back)) } },
                ))
            }
            @if !quiet.0.is_empty() {
                (group_section(
                    "owed-quiet",
                    false,
                    &html! { span.group-h { "Nothing to do now · " (count(quiet.0.len(), quiet.1)) } },
                    &html! { @for pr in &quiet.0 { (owed_row(app, pr, OwedGroup::Quiet, overview, rows, &back)) } },
                ))
            }
        }
    }
}

/// A group of a list: its heading is the `<summary>`, so a click or the
/// keyboard folds it. `id` is fixed, never from PR data; the script
/// remembers each group's state by it. The Quiet group alone is `.quiet`.
fn group_section(id: &str, open: bool, heading: &Markup, rows: &Markup) -> Markup {
    html! {
        details.grp.quiet[id == "owed-quiet"] #(id) open[open] {
            summary { (heading) }
            (rows)
        }
    }
}

fn my_list(
    app: &App,
    overview: &Overview,
    rows: &RowGroups,
    groups: &GroupRows,
    listed: &Listed,
    query: &IndexQuery,
) -> Markup {
    let approved_hidden = listed.approved_hidden.as_ref();
    // What copies leave out of groups that no row here would show anyway.
    let unlisted = approved_hidden.map_or(0, |hidden| {
        groups
            .of(LabelKind::Mine)
            .flat_map(|(group, _)| group.members.iter().filter(|m| group.left_out(m)))
            .filter(|m| !hidden.contains(m.member.key()))
            .count()
    });
    let archived = listed.archived.1;
    let listed = &listed.mine[..];
    let shown = shown(listed, query);
    let back = query.href();
    let blocks = group_blocks(
        groups,
        LabelKind::Mine,
        listed,
        &shown,
        |l| my_row(app, l.pr, overview, rows, &back),
        |group, member| finished_row(app, group, member, rows, query),
        |l| l.group == Some(MyGroup::NeedsYou),
        query,
        app,
    );
    let held_by = groups.holders(LabelKind::Mine);
    let loose = |l: &&Listing<MyPr, Option<MyGroup>>| !held_by.contains_key(&l.pr.key);
    let group = |group: Option<MyGroup>| -> (Vec<&MyPr>, usize) {
        let prs = shown
            .iter()
            .filter(|l| l.group == group && loose(l))
            .map(|l| l.pr)
            .collect();
        (
            prs,
            listed
                .iter()
                .filter(|l| l.group == group && loose(l))
                .count(),
        )
    };
    let section = |which, id, heading, also: &Markup| {
        let (prs, all) = group(which);
        html! {
            @if !prs.is_empty() {
                (group_section(
                    id,
                    true,
                    &html! { span.group-h { (heading) " · " (count(prs.len(), all)) (also) } },
                    &html! { @for pr in &prs { (my_row(app, pr, overview, rows, &back)) } },
                ))
            }
        }
    };
    let note = filter::not_applied(&query.filter, Side::Mine, &app.me);
    html! {
        section.list #mine {
            h2 {
                span.ttl { "Your PRs " span.dim { (count(shown.len(), listed.len())) } }
                (clear_finished(app, groups, &back))
                @if approved_hidden.is_none() {
                    (hide_approved_form(app, true, "hide approved", &back))
                }
                span.sp { @if let Some(toggle) = archived_toggle(query, archived) { (toggle) } }
            }
            @if let Some(n) = approved_hidden { (approved_banner(app, n.len(), unlisted, &back)) }
            (hidden_banner(query, listed.len() - shown.len(), note.as_deref()))
            (section(MyGroup::NeedsYou.into(), "mine-needs-you", "Needs you", &blocks.also_need_you()))
            (blocks.render("mine-groups"))
            @if listed.is_empty() {
                p.dim {
                    @if approved_hidden.is_some_and(|hidden| !hidden.is_empty()) {
                        "No open PRs of yours but the approved ones."
                    } @else {
                        "No open PRs of yours."
                    }
                }
            }
            @if let Some(copy) = &groups.loose {
                @let of = |rows: &[&Listing<MyPr, Option<MyGroup>>]| {
                    rows.iter().filter(|l| !l.pr.archived && loose(l)).count()
                };
                (groups::loose_row(copy, of(&shown), of(&listed.iter().collect::<Vec<_>>())))
            }
            (section(MyGroup::Ready.into(), "mine-ready", "Ready", &html! {}))
            (section(
                MyGroup::WaitingOnReviewers.into(),
                "mine-waiting",
                "Waiting on reviewers",
                &html! {},
            ))
            (section(None, "mine-archived", "Archived", &html! {}))
        }
    }
}

/// The form that hides approved PRs from Your PRs, or shows them again.
fn hide_approved_form(app: &App, hide: bool, words: &str, back: &str) -> Markup {
    html! {
        form.happroved method="post" action="/hide-approved" data-in-place {
            (csrf_field(app))
            input type="hidden" name="hide" value=(hide);
            input type="hidden" name="back" value=(back);
            button.linkbtn type="submit" { (words) }
        }
    }
}

/// While approved PRs are hidden, a line that says so, with the way to see
/// them: there even when there are none, since the next one would be hidden.
/// `hidden` would be rows here; `unlisted` more are only left out of copies,
/// members of groups that are archived or outside the window.
fn approved_banner(app: &App, hidden: usize, unlisted: usize, back: &str) -> Markup {
    let n = u32::try_from(hidden).unwrap_or(u32::MAX);
    let more = u32::try_from(unlisted).unwrap_or(u32::MAX);
    let why = "archived or older than this list goes";
    html! {
        div.hidden-banner.quiet[hidden + unlisted == 0] {
            span.say {
                @if hidden + unlisted == 0 {
                    "Approved PRs are hidden, here and in Copy for Slack; there are none now."
                } @else if hidden == 0 {
                    "Approved PRs are hidden. None would be listed here now, but Copy for Slack leaves out "
                    strong { (plural(more, "approved PR", "approved PRs")) }
                    " from your groups, " (why) "."
                } @else {
                    strong {
                        (plural(n, "approved PR", "approved PRs"))
                        (if n == 1 { " is hidden" } else { " are hidden" })
                    }
                    ", here and in Copy for Slack"
                    @if more > 0 {
                        ", which also leaves out " (plural(more, "approved PR", "approved PRs")) " from your groups, " (why)
                    }
                    "."
                }
            }
            (hide_approved_form(app, false, "Show approved", back))
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct HideApprovedForm {
    hide: bool,
    /// The index's URL, to go back to as it was.
    back: Option<String>,
}

/// Hides approved PRs from Your PRs and its copies, or shows them, until
/// told otherwise, then goes back to the index.
pub async fn set_hide_approved(
    State(app): State<Shared>,
    Form(form): Form<HideApprovedForm>,
) -> Result<Redirect, Error> {
    app.store().set_hide_approved(form.hide)?;
    info!(
        hide = form.hide,
        "approved PRs hidden or shown from the dashboard"
    );
    Ok(Redirect::to(
        &IndexQuery::from_href(form.back.as_deref()).href(),
    ))
}

/// Clear merged & closed for every group of your PRs at once, while any has
/// some.
fn clear_finished(app: &App, groups: &GroupRows, back: &str) -> Markup {
    let finished: usize = groups
        .of(LabelKind::Mine)
        .map(|(group, _)| group.finished())
        .sum();
    html! {
        @if finished > 0 {
            form.gclear-all method="post" action="/groups/clear-finished" data-in-place {
                (csrf_field(app))
                input type="hidden" name="back" value=(back);
                button.linkbtn type="submit"
                    title="Takes every merged or closed PR out of your groups" {
                    "Clear merged & closed from all groups " (finished)
                }
            }
        }
    }
}

/// A tab's open groups, as [`group_blocks`] orders and counts them.
struct Blocks<'a> {
    rows: Vec<Markup>,
    /// The groups with PRs the tab counts as needing you.
    want: Vec<&'a Label>,
    /// How many PRs that is, each once however many groups it's in.
    need: usize,
}

impl Blocks<'_> {
    /// The groups under their heading, which `id` is; nothing without any.
    fn render(&self, id: &str) -> Markup {
        html! {
            @if !self.rows.is_empty() {
                h3.group-h.plain #(id) { "Groups " span.dim { (self.rows.len()) } }
                @for row in &self.rows { (row) }
            }
        }
    }

    /// For the end of the Needs you heading: how many more need you in the
    /// groups under it, so that it adds up to what the tab counts.
    fn also_need_you(&self) -> Markup {
        html! {
            @if let Some(first) = self.want.first() {
                " " a.more-in href={ "#" (groups::row_id(first.id)) } {
                    "and " (self.need) " in "
                    @if self.want.len() == 1 { (first.name) } @else { (self.want.len()) " groups" }
                    " below"
                }
            }
        }
    }
}

/// A tab's open groups of `kind`, those with something for you first and
/// each half newest first: each group's row, then the rows of its members the
/// filter leaves, in the group page's order. Every open group shows its row,
/// even with none of its PRs shown, so its actions stay in reach; "N of M
/// shown" counts against the members the tab lists before the filter, as the
/// section headings do, and in a group of your PRs the merged and closed ones
/// too: `finished` is such a member's row, or `None` while the filter hides
/// it. `needs` is whether a member is one of those the tab counts as needing
/// you. A group with none starts folded, unless you filter: what you asked
/// for isn't to be looked for.
#[expect(
    clippy::too_many_arguments,
    reason = "one caller a list, and each part is its own"
)]
fn group_blocks<'l, 'a, 'g, P: Keyed, G>(
    groups: &'g GroupRows,
    kind: LabelKind,
    listed: &'l [Listing<'a, P, G>],
    shown: &[&'l Listing<'a, P, G>],
    row: impl Fn(&Listing<'a, P, G>) -> Markup,
    finished: impl Fn(&Group, &MemberRow) -> Option<Markup>,
    needs: impl Fn(&Listing<'a, P, G>) -> bool,
    query: &IndexQuery,
    app: &App,
) -> Blocks<'g> {
    let shown_by: HashMap<&PrKey, &Listing<P, G>> =
        shown.iter().map(|l| (l.pr.key(), *l)).collect();
    let listed_keys: HashSet<&PrKey> = listed.iter().map(|l| l.pr.key()).collect();
    let mut need: HashSet<&PrKey> = HashSet::new();
    let (mut want, mut rest, mut wanting) = (Vec::new(), Vec::new(), Vec::new());
    for (group, c) in groups.of(kind) {
        let in_order = group.in_order();
        let ended = |m: &MemberRow| group.is_mine() && m.closed_as.is_some();
        let mut members = Vec::new();
        let mut for_you = 0;
        for m in &in_order {
            if ended(m) {
                members.extend(finished(group, m));
            } else if let Some(l) = shown_by.get(m.member.key()) {
                members.push(row(l));
                if needs(l) {
                    for_you += 1;
                    need.insert(l.pr.key());
                }
            }
        }
        let all = in_order
            .iter()
            .filter(|m| ended(m) || listed_keys.contains(m.member.key()))
            .count();
        let in_tab = groups::InTab {
            rows: &members,
            listed: all,
            for_you,
            folded: for_you == 0 && !query.filter.is_active(),
        };
        let block = groups::block(app, group, c, &in_tab, groups.back());
        if for_you > 0 {
            want.push(block);
            wanting.push(&group.label);
        } else {
            rest.push(block);
        }
    }
    want.append(&mut rest);
    Blocks {
        rows: want,
        want: wanting,
        need: need.len(),
    }
}

/// A listed PR's key.
trait Keyed {
    fn key(&self) -> &PrKey;
}

impl Keyed for OwedReview {
    fn key(&self) -> &PrKey {
        &self.key
    }
}

impl Keyed for MyPr {
    fn key(&self) -> &PrKey {
        &self.key
    }
}

/// Windows the tab line's menu and the window chip offer, by their words.
const WINDOWS: &[(WindowChoice, &str)] = &[
    (WindowChoice::Days(30), "Last month"),
    (WindowChoice::Days(180), "Last 6 months"),
    (WindowChoice::All, "All time"),
];

/// A form that picks the recency window, `choice` being a
/// [`WindowChoice`]'s text or `default`, and goes back to the index as it
/// was.
fn pick_window(app: &App, query: &IndexQuery, choice: &str, words: &str) -> Markup {
    html! {
        form.window method="post" action="/window" data-in-place {
            (csrf_field(app))
            input type="hidden" name="back" value=(query.href());
            input type="hidden" name="window" value=(choice);
            button.linkbtn type="submit" { (words) }
        }
    }
}

/// The windows to pick, each a form, the one in force marked: the
/// configured one first, called `default` by its words, then those of the
/// fixed ones it isn't.
fn window_picks(app: &App, query: &IndexQuery, default: &str) -> Markup {
    let window = *app.window.borrow();
    // A configured window of no days is no window.
    let configured = window.configured.filter(|days| *days > 0);
    let in_force = window.days().filter(|days| *days > 0);
    let mut offered = vec![("default".to_owned(), default.to_owned(), configured)];
    for (choice, words) in WINDOWS {
        if choice.days() != configured {
            offered.push(((*choice).as_str(), (*words).to_owned(), choice.days()));
        }
    }
    html! {
        @for (choice, words, days) in &offered {
            div.fwin aria-current=[(*days == in_force).then_some("true")] {
                (pick_window(app, query, choice, words))
            }
        }
    }
}

/// The configured window as the picks call it: `14 days (default)`.
fn default_words(app: &App) -> String {
    match app.window.borrow().configured.filter(|days| *days > 0) {
        Some(n) => format!("{} (default)", plural(n, "day", "days")),
        None => "All time (default)".to_owned(),
    }
}

/// The toolbar's chip for the recency window: it says the window in force,
/// and opens the windows to pick instead.
fn window_chip(app: &App, query: &IndexQuery) -> Markup {
    let in_force = app.window.borrow().days().filter(|days| *days > 0);
    let default = default_words(app);
    html! {
        details.fchip.fixed #fwindow {
            summary id="fwindow-open" {
                @if let Some(n) = in_force {
                    "Updated in the last " (plural(n, "day", "days"))
                } @else {
                    "Updated any time"
                }
            }
            div.fdd-panel { (window_picks(app, query, &default)) }
        }
    }
}

/// The tab line's notes on the recency window, one per list and one for
/// both: the style shows the open tab's, or without the script both
/// lists'. Each says how many older PRs the window hides, or else the
/// window, while one is picked in place of the configured one or the count
/// isn't known yet, with a menu of the windows; there is none while the
/// configured window is known to hide nothing.
fn window_notes(app: &App, hidden: &Hidden, query: &IndexQuery) -> Markup {
    // Known once both lists' counts are.
    let both = hidden
        .owed
        .zip(hidden.mine)
        .map(|(owed, mine)| owed.saturating_add(mine));
    html! {
        @for (side, n) in [("owed", hidden.owed), ("mine", hidden.mine), ("both", both)] {
            (window_note(app, query, side, n))
        }
    }
}

fn window_note(app: &App, query: &IndexQuery, side: &str, hidden: Option<u32>) -> Markup {
    let window = *app.window.borrow();
    // A window of no days is no window, and hides nothing.
    let days = window.days().filter(|days| *days > 0);
    let hidden = hidden.filter(|_| days.is_some());
    let picked = window.choice.is_some();
    // Under a window whose count isn't known yet, as just after switching
    // to it, the note names the window, so its menu stays.
    let unknown = days.is_some() && hidden.is_none();
    let hidden = hidden.filter(|n| *n > 0);
    if hidden.is_none() && !picked && !unknown {
        return html! {};
    }
    let default = if picked {
        match window.configured.filter(|days| *days > 0) {
            Some(n) => format!("Back to default ({})", plural(n, "day", "days")),
            None => "Back to default (any time)".to_owned(),
        }
    } else {
        default_words(app)
    };
    html! {
        // The whole note opens the menu; the ☰ says it does.
        div.wnote data-for=(side) {
            details.wmenu id={ "wmenu-" (side) } {
                // An id, so focus on it survives the refresh.
                summary id={ "wmenu-" (side) "-open" } title="Recency window" {
                    span.wsay {
                        @if let Some(n) = hidden {
                            (plural(n, "older PR", "older PRs"))
                            (if n == 1 { " is hidden" } else { " are hidden" })
                        } @else if let Some(n) = days {
                            "Last " (plural(n, "day", "days"))
                        } @else {
                            "All time"
                        }
                    }
                    span aria-hidden="true" { "☰" }
                }
                div.wpanel { (window_picks(app, query, &default)) }
            }
        }
    }
}

/// Under a list's heading: how many rows the filter hides, with the way to
/// see them. `note` says what of the filter this list ignores. Nothing
/// while there is nothing to say.
fn hidden_banner(query: &IndexQuery, filtered: usize, note: Option<&str>) -> Markup {
    if filtered == 0 && note.is_none() {
        return html! {};
    }
    let filtered = u32::try_from(filtered).unwrap_or(u32::MAX);
    html! {
        div.hidden-banner.quiet[filtered == 0] {
            @if filtered > 0 {
                svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true" fill="none"
                    stroke="currentColor" stroke-width="1.6" {
                    path d="M2 3h12l-4.5 5.5V13L6.5 14V8.5z" {}
                }
                span.say {
                    strong {
                        (plural(filtered, "PR", "PRs"))
                        (if filtered == 1 { " is hidden" } else { " are hidden" })
                    }
                    " by these filters."
                }
            }
            @if let Some(note) = note {
                span.note { (note) }
            }
            @if filtered > 0 {
                a.fclear href=(query.unfiltered().href()) { "Show them" }
            }
        }
    }
}

/// The `new` mark.
pub(crate) fn unseen(overview: &Overview, key: &PrKey) -> Markup {
    html! {
        span.n {
            @if overview.unseen.contains(key) {
                span.newdot title="a review you haven't looked at yet" {}
            }
        }
    }
}

/// An owed review's row cells, as the index shows them: its lead, who
/// reviewed it, and its title and ref. `archived_lead` shows the
/// `Archived` tag in the lead's place, whatever else it has to say.
///
/// `folds_hold` says the row folds its `.claude` warning under the lead's
/// chip (see [`folds_hold`]), so the chip opens it.
pub(crate) fn owed_cells(
    app: &App,
    pr: &OwedReview,
    overview: &Overview,
    archived_lead: bool,
    folds_hold: bool,
) -> Markup {
    let (label, class) = index_status(pr, overview);
    let now = app.clock.now();
    let lead = if archived_lead && pr.archived {
        Lead::run(archived_tag())
    } else {
        owed_lead(pr, overview, &label, class)
    };
    let facts = overview.facts.get(&pr.key);
    let waiting = overview
        .waiting
        .get(&pr.key)
        .map(|left| format!("queued in {}", countdown(left.as_secs())));
    let lead_pop = LeadPop {
        key: &pr.key,
        tag: &lead.tag,
        facts,
        status: pr.latest_status(),
        // Only the latest run's error: an older failure a later run
        // replaced doesn't need attention.
        error: pr.latest_run.as_ref().and_then(|run| run.error.as_deref()),
        no_update: pr.latest_run.as_ref().is_some_and(|run| run.no_update),
        skip: overview.skipped.get(&pr.key),
        waiting: waiting.as_deref(),
        not_queued: not_queued(pr, overview).then_some(pr.author.as_str()),
        request_cleared: request_cleared(pr),
        manual_reviews: pr.held(&overview.manual),
        claude_hold: pr.claude_hold.as_ref(),
        output: pr
            .latest_run
            .as_ref()
            .filter(|run| matches!(run.status.as_str(), "queued" | "running"))
            .filter(|run| lead.tag.word.eq_ignore_ascii_case(&run.status))
            .map(|run| output::href(&pr.key, run.id)),
        opens_hold: folds_hold.then(|| hold::fold_id(&pr.key)),
        now,
    };
    let row = Row {
        key: &pr.key,
        lead: &lead_pop,
        lead_kind: lead.kind,
        head: &pr.head_sha,
        state: pr.state,
        pending: pr.pending_drafts,
        facts,
        submit_review: overview.submit_review(&pr.key),
        author: Some(&pr.author),
        is_draft: pr.is_draft,
        needs_you: owed_needs_you(pr, overview),
        finished: false,
    };
    row.cells(app, &pr.title)
}

/// Whether `pr`'s index row folds its `.claude` warning under its lead:
/// only when the lead is the hold's chip (`Touches .claude` or `.claude
/// unchecked`), which opens it. Under any other lead the
/// warning shows open, as nothing else on the row would open it.
fn folds_hold(pr: &OwedReview, overview: &Overview) -> bool {
    let (label, class) = index_status(pr, overview);
    owed_lead(pr, overview, &label, class).tag.tone == Tone::Safety
}

/// `back` is the index's URL, which archiving goes back to.
fn owed_row(
    app: &App,
    pr: &OwedReview,
    group: OwedGroup,
    overview: &Overview,
    rows: &RowGroups,
    back: &str,
) -> Markup {
    let starts = owed_now(pr, overview).starts();
    let folds = folds_hold(pr, overview);
    let href = pr_href(&pr.key);
    let actions = html! {
        @if group == OwedGroup::Held {
            a.linkbtn.start href={ (href) "/review-now" } data-dialog { "Start" (row_key("r")) }
        } @else if starts {
            a.linkbtn href={ (href) "/review-now" } data-dialog { "review now" (row_key("r")) }
        }
        a.linkbtn href={ (href) "/ignore" } { "ignore by title" (row_key("i")) }
        @if pr.chat_run.is_some() {
            a.linkbtn href={ (href) "#chat" } { "chat" (row_key("c")) }
        }
        (archive_form(app, &pr.key, pr.archived, Some(back)))
        (rows.group_menu(app, &pr.key, LabelKind::Review, back))
    };
    html! {
        // Selection follows the PR across refreshes, not the row's place.
        div.ib.archived[pr.archived].held-row[group == OwedGroup::Held] data-row data-key=(pr.key) data-href=(href)
            data-review-now={ (href) "/review-now" }
            data-ignore={ (href) "/ignore" }
            data-chat=[pr.chat_run.map(|_| format!("{href}#chat"))] {
            (unseen(overview, &pr.key))
            (owed_cells(app, pr, overview, false, folds))
            span.a { (actions) }
            @if let Some(hold) = &pr.claude_hold {
                @if folds { (hold::folded_warning(&pr.key, hold)) } @else { (hold::warning(&pr.key, hold)) }
            }
        }
    }
}

/// Your own PR's row cells, as the index shows them.
pub(crate) fn my_cells(app: &App, pr: &MyPr, overview: &Overview) -> Markup {
    let lead = my_lead(pr, overview);
    let facts = overview.facts.get(&pr.key);
    let run = facts.and_then(|f| f.latest_run.as_ref());
    let lead_pop = LeadPop {
        key: &pr.key,
        tag: &lead.tag,
        facts,
        status: run.map(|run| run.status.as_str()),
        error: None,
        no_update: false,
        skip: None,
        waiting: None,
        not_queued: None,
        request_cleared: None,
        manual_reviews: run.is_some_and(|run| overview.manual.holds(&run.profile, &app.me)),
        claude_hold: None,
        output: None,
        opens_hold: None,
        now: app.clock.now(),
    };
    let row = Row {
        key: &pr.key,
        lead: &lead_pop,
        lead_kind: lead.kind,
        head: facts.map_or("", |f| f.head_sha.as_str()),
        state: pr.state,
        pending: pr.pending_drafts,
        facts,
        submit_review: overview.submit_review(&pr.key),
        author: None,
        is_draft: pr.is_draft,
        needs_you: mine_needs_you(pr, overview),
        finished: false,
    };
    row.cells(app, &pr.title)
}

/// The row cells of a member a refresh found merged, closed or gone: its
/// lead is the fixed `tag`, as the home leads assume an open PR.
pub(crate) fn closed_cells(app: &App, member: &Member, overview: &Overview, tag: &Tag) -> Markup {
    let key = member.key();
    let facts = overview.facts.get(key);
    let lead_pop = LeadPop {
        key,
        tag,
        facts,
        status: None,
        error: None,
        no_update: false,
        skip: None,
        waiting: None,
        not_queued: None,
        request_cleared: None,
        manual_reviews: false,
        claude_hold: None,
        output: None,
        opens_hold: None,
        now: app.clock.now(),
    };
    let (title, state, is_draft, author, head) = match member {
        Member::Owed(pr) => (
            &pr.title,
            pr.state,
            pr.is_draft,
            Some(pr.author.as_str()),
            pr.head_sha.as_str(),
        ),
        Member::Mine(pr) => (
            &pr.title,
            pr.state,
            pr.is_draft,
            None,
            facts.map_or("", |f| f.head_sha.as_str()),
        ),
    };
    let row = Row {
        key,
        lead: &lead_pop,
        lead_kind: LeadKind::Run,
        head,
        state,
        pending: 0,
        facts,
        submit_review: false,
        author,
        is_draft,
        needs_you: false,
        finished: true,
    };
    row.cells(app, title)
}

fn my_row(app: &App, pr: &MyPr, overview: &Overview, rows: &RowGroups, back: &str) -> Markup {
    let href = pr_href(&pr.key);
    html! {
        div.ib.archived[pr.archived] data-row data-key=(pr.key) data-href=(href)
            data-review-now={ (href) "/review-now" }
            data-chat=[pr.chat_run.map(|_| format!("{href}#chat"))] {
            (unseen(overview, &pr.key))
            (my_cells(app, pr, overview))
            span.a {
                @if pr.chat_run.is_some() {
                    a.linkbtn href={ (href) "#chat" } { "chat" (row_key("c")) }
                }
                (archive_form(app, &pr.key, pr.archived, Some(back)))
                (rows.group_menu(app, &pr.key, LabelKind::Mine, back))
            }
        }
    }
}

/// The row of a merged or closed member of a group of your PRs, or one
/// GitHub no longer shows: how it ended, and its "group" menu. `None` while
/// `query`'s filter hides it. It has no status or state to pick by, only
/// its repo, its reviewers and its words.
fn finished_row(
    app: &App,
    group: &Group,
    member: &MemberRow,
    rows: &RowGroups,
    query: &IndexQuery,
) -> Option<Markup> {
    let how = member.closed_as?;
    let key = member.member.key();
    let overview = &group.overview;
    let values = RowValues {
        list: Side::Mine,
        statuses: Vec::new(),
        author: None,
        reviewers: overview.facts.get(key).map_or_else(Vec::new, |f| {
            f.reviewers.iter().map(|r| r.login.as_str()).collect()
        }),
        repo: key.repo.to_string(),
        states: Vec::new(),
        title: member.member.title(),
        reference: key.to_string(),
        pending: 0,
    };
    query.filter.matches(&values).then(|| {
        html! {
            div.ib data-row data-key=(key) data-href=(pr_href(key)) {
                (unseen(overview, key))
                (closed_cells(app, &member.member, overview, &closed_tag(how)))
                span.a { (rows.group_menu(app, key, LabelKind::Mine, &query.href())) }
            }
        }
    })
}

/// A row's cells: the lead, the status (reviewed by, and what the PR asks
/// of you or waits on), and the PR (its title, and under it its ref,
/// author and state words). Each fact is in one of them.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about the PR"
)]
struct Row<'a> {
    key: &'a PrKey,
    lead: &'a LeadPop<'a>,
    lead_kind: LeadKind,
    head: &'a str,
    state: PrState,
    pending: u32,
    facts: Option<&'a RowFacts>,
    /// [`Overview::submit_review`].
    submit_review: bool,
    /// Someone else's PR's author; `None` for yours.
    author: Option<&'a str>,
    is_draft: bool,
    /// Whether it's counted among those that need you, which makes its title
    /// bold.
    needs_you: bool,
    /// Merged, closed or gone: nothing polls it any more, so what's stored of
    /// its approval, checks and comments is as it last was, and the row
    /// leaves it out.
    finished: bool,
}

impl Row<'_> {
    fn cells(&self, app: &App, title: &str) -> Markup {
        let href = pr_href(self.key);
        let title = clean_title(title);
        let reviewed_by = ReviewedBy {
            key: self.key,
            me: &app.me,
            head: self.head,
            facts: self.facts,
            now: app.clock.now(),
            finished: self.finished,
        };
        html! {
            span.x { (self.lead.render()) }
            span.t.wants[self.needs_you] { a href=(href) title=(title) { (title) } }
            span.m {
                (pr_ref(self.key))
                @if let Some(author) = self.author { " · " (author) }
                @for word in self.state_words() { " · " (word) }
            }
            span.y {
                (reviewed_by.render())
                span.needs { @for signal in self.needs() { (signal) } }
            }
        }
    }

    fn merge(&self) -> Option<Merge> {
        self.facts.map(|f| f.merge)
    }

    /// What the PR asks of you, or waits on, that the lead doesn't say.
    fn needs(&self) -> Vec<Markup> {
        if self.finished {
            return Vec::new();
        }
        let lead = self.lead_kind;
        let decided = self.facts.and_then(|f| f.decided.as_ref());
        let mut out = Vec::new();
        if self.pending > 0 && lead != LeadKind::Drafts {
            out.push(html! { span.cnt { (drafts(self.pending)) } });
        }
        let unanswered = self.state.unanswered;
        if unanswered > 0 && lead != LeadKind::Answer {
            out.push(html! {
                span.sig.you title="comments by others you haven't answered" {
                    (unanswered) " to answer"
                }
            });
        }
        let to_post = decided.map_or(0, |d| d.accepted);
        if to_post > 0 && lead != LeadKind::ToPost {
            out.push(html! { span.sig.post { (to_post) " to post" } });
        }
        if self.submit_review && lead != LeadKind::SubmitReview {
            out.push(html! { span.sig.post { "submit review" } });
        }
        let tip = if self.author.is_some() {
            "your comments the author hasn't answered"
        } else {
            "your replies the reviewer hasn't answered"
        };
        for waits in self.facts.map_or(&[][..], |f| &f.awaiting[..]) {
            out.push(html! {
                span.sig.them title=(tip) { (waits.threads) " awaiting " b { "@" (waits.login) } }
            });
        }
        // On your own PR, failing CI and what holds up its approval are
        // yours to see to.
        if self.author.is_none()
            && let Some(merge) = self.merge()
        {
            let block = approved_block(self.state, Some(merge));
            let ci = (merge.ci == Checks::Failing && block != Some(Block::CiFailing))
                .then_some(Block::CiFailing);
            for block in ci.into_iter().chain(block) {
                if lead != LeadKind::Block(block) {
                    out.push(html! { span.sig.(block_class(block)) { (block.word()) } });
                }
            }
        }
        out
    }

    /// Where the PR stands for the PR cell: its approval, and on someone
    /// else's PR, CI and what holds up the approval; then whether it's a
    /// draft.
    fn state_words(&self) -> Vec<Markup> {
        if self.finished {
            return Vec::new();
        }
        let lead = self.lead_kind;
        let mut out = Vec::new();
        let (approval, shown) = match self.state.approval {
            Approval::Mergeable => (Some("mergeable"), LeadKind::Approval),
            Approval::Approved(_) => (Some("approved"), LeadKind::Approval),
            Approval::ChangesRequested => (Some("changes requested"), LeadKind::ChangesRequested),
            Approval::None => (None, LeadKind::Run),
        };
        if let Some(word) = approval.filter(|_| lead != shown) {
            out.push(html! { span.(approval_class(self.state)) { (word) } });
        }
        if self.state.commented() && lead != LeadKind::Commented {
            out.push(html! { span."u-act" { "commented" } });
        }
        if self.state.needs_rereview() && lead != LeadKind::Rereview {
            out.push(html! { span."u-quiet" { "needs re-review" } });
        }
        let merge = self.merge();
        let block = approved_block(self.state, merge);
        let ci = merge.map_or(Checks::Other, |m| m.ci);
        if self.author.is_some() {
            if let Some(block) = block {
                out.push(html! { span.sig.(block_class(block)) { (block.word()) } });
            }
            for (checks, word) in [
                (Checks::Failing, "ci failing"),
                (Checks::Pending, "ci pending"),
            ] {
                if ci == checks && block.map(Block::word) != Some(word) {
                    out.push(html! { span.sig.(block_class_of(word)) { (word) } });
                }
            }
        } else if ci == Checks::Pending && block.is_none() {
            out.push(html! { span.sig.cipend { "ci pending" } });
        }
        if self.is_draft && lead != LeadKind::DraftPr {
            out.push(html! { span.tagpr { "draft PR" } });
        }
        out
    }
}

/// How a block's word is shown: what needs fixing stands out.
fn block_class(block: Block) -> &'static str {
    block_class_of(block.word())
}

fn block_class_of(word: &str) -> &'static str {
    match word {
        "ci failing" | "conflicts" => "cifail",
        _ => "cipend",
    }
}

/// The CSS class an approval's word takes, by the state's urgency without
/// its unanswered comments, which the status cell says.
fn approval_class(state: PrState) -> &'static str {
    let approval = PrState {
        unanswered: 0,
        ..state
    };
    match approval.urgency() {
        Urgency::Act if approval.approval == Approval::ChangesRequested => "u-changes",
        Urgency::Act => "u-act",
        Urgency::Good if state.approval == Approval::Mergeable => "u-mergeable",
        Urgency::Good => "u-good",
        Urgency::Quiet => "u-quiet",
    }
}

#[derive(Debug, Deserialize)]
pub struct WindowForm {
    /// A [`WindowChoice`], or `default` for `poll.updated_within_days`.
    window: String,
    /// The index's URL, to go back to as it was.
    back: Option<String>,
}

/// Picks the recency window from the tab line's menu or the toolbar, then goes back to
/// the index. `serve` stores it and reconciles with it.
pub async fn set_window(
    State(app): State<Shared>,
    Form(form): Form<WindowForm>,
) -> Result<Redirect, Error> {
    let choice = match form.window.as_str() {
        "default" => None,
        text => Some(
            WindowChoice::parse(text)
                .ok_or_else(|| Error::Refused(format!("`{text}` isn't a recency window")))?,
        ),
    };
    app.control.set_window(choice)?;
    if let Some(choice) = choice {
        info!(window = %choice.as_str(), "recency window picked from the dashboard");
    } else {
        info!("recency window back to `poll.updated_within_days`");
    }
    Ok(Redirect::to(
        &IndexQuery::from_href(form.back.as_deref()).href(),
    ))
}

/// A button that archives the PR, or unarchives it, then goes back to the
/// index at `back`, or else to the PR's page.
pub fn archive_form(app: &App, key: &PrKey, archived: bool, back: Option<&str>) -> Markup {
    html! {
        form.archive method="post" action={ (pr_href(key)) "/archive" } data-in-place {
            (csrf_field(app))
            input type="hidden" name="archived" value=(!archived);
            input type="hidden" name="next" value=(if back.is_some() { "index" } else { "pr" });
            @if let Some(back) = back { input type="hidden" name="back" value=(back); }
            @if back.is_some() {
                button.linkbtn type="submit" {
                    @if archived { "unarchive" } @else { "archive" } (row_key("x"))
                }
            } @else {
                button.btn type="submit" {
                    @if archived { "Unarchive" } @else { "Archive" } (keycap("x"))
                }
            }
        }
    }
}

/// [`archive_form`] for a row of the group page `label`, which archiving
/// comes back to.
pub(crate) fn archive_form_in_group(app: &App, key: &PrKey, archived: bool, label: i64) -> Markup {
    html! {
        form.archive method="post" action={ (pr_href(key)) "/archive" } data-in-place {
            (csrf_field(app))
            input type="hidden" name="archived" value=(!archived);
            input type="hidden" name="next" value="label";
            input type="hidden" name="label" value=(label);
            button.linkbtn type="submit" {
                @if archived { "unarchive" } @else { "archive" } (row_key("x"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_group_is_a_status_its_list_has() {
        // A match, so a new group fails to build until it has a status.
        for group in [
            OwedGroup::NeedsYou,
            OwedGroup::Held,
            OwedGroup::InFlight,
            OwedGroup::NotQueued,
            OwedGroup::Quiet,
        ] {
            match group {
                OwedGroup::NeedsYou
                | OwedGroup::Held
                | OwedGroup::InFlight
                | OwedGroup::NotQueued
                | OwedGroup::Quiet => {
                    assert!(filter::OWED_STATUSES.contains(&group.status()));
                }
            }
        }
        for group in [
            MyGroup::NeedsYou,
            MyGroup::Ready,
            MyGroup::WaitingOnReviewers,
        ] {
            match group {
                MyGroup::NeedsYou | MyGroup::Ready | MyGroup::WaitingOnReviewers => {
                    assert!(filter::MY_STATUSES.contains(&group.status()));
                }
            }
        }
    }

    #[test]
    fn changes_requested_of_you_are_apart_from_the_rest_that_asks() {
        let yours = PrState {
            approval: Approval::ChangesRequested,
            mine: true,
            ..PrState::default()
        };
        assert_eq!(approval_class(yours), "u-changes");
        assert!(
            crate::page::state_cell(yours)
                .into_string()
                .contains("state changes")
        );
        // To answer comes first in the PR page's words, which it colours.
        let asked = PrState {
            unanswered: 1,
            ..yours
        };
        assert_eq!(approval_class(asked), "u-changes");
        assert!(
            crate::page::state_cell(asked)
                .into_string()
                .contains("state act")
        );
        // On someone else's PR they're the author's to make.
        let theirs = PrState {
            mine: false,
            ..yours
        };
        assert_eq!(approval_class(theirs), "u-quiet");
    }
}
