//! The index: reviews you owe and your PRs, as the TUI shows them.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Form,
    extract::{RawQuery, State},
    http::HeaderName,
    response::{IntoResponse, Redirect},
};
use color_eyre::eyre::Result;
use maud::{Markup, html};
use sanic_core::{
    clock::{WindowChoice, parse_rfc3339, window_start},
    manual::ManualReviews,
    pr::PrKey,
    skip::{PrFacts, Skip},
    start::{ReviewNow, Why},
    state::{Approval, Block, Checks, Merge, PrState, Urgency},
};
use sanic_store::{Decided, List, Member, MemberRow, MyPr, OwedReview, RowFacts};
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, Shared,
    cells::{self, LeadPop, ReviewedBy, dot_since, plural},
    filter::{self, IndexQuery, RowValues, Side, count},
    groups, hold, output,
    page::{self, Kind, countdown, csrf_field, drafts, keycap, pr_ref},
    pr_href,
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
            mine: store.my_prs(&app.me, since.as_deref())?,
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
        (None, Some("queued")) => ("queued".into(), "held"),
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

pub async fn index(
    State(app): State<Shared>,
    RawQuery(raw): RawQuery,
) -> Result<impl IntoResponse, Error> {
    let query = IndexQuery::parse(raw.as_deref()).map_err(Error::BadRequest)?;
    let mut overview = Overview::load(&app)?;
    overview.load_facts(&app)?;
    let listed = Listed::of(&overview, query.archived);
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
    let groups = groups::strip(&app)?;
    let content = html! {
        (groups)
        (tabs(&listed, &query))
        (filter::toolbar(&query, &values, &app.me, &window_chip(&app, &query)))
        (lists(&app, &overview, &listed, &query))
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
}

struct Listing<'a, P, G> {
    pr: &'a P,
    group: G,
    values: RowValues<'a>,
}

impl<'a> Listed<'a> {
    fn of(overview: &'a Overview, show_archived: bool) -> Self {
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
        let mine = overview
            .mine
            .iter()
            .filter(|pr| show_archived || !pr.archived)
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
        Self { owed, mine }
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
            || request_cleared(pr)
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

/// Whether your review cleared the request for `pr`, which nobody has
/// approved: it still needs review. Archived, it's silent like any other.
pub(crate) fn request_cleared(pr: &OwedReview) -> bool {
    pr.request_cleared && !pr.archived
}

/// Where one of your PRs sits in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MyGroup {
    /// Comments to answer, changes requested, drafts to decide on or
    /// post, or an approval held up by failing CI or conflicts.
    NeedsYou,
    /// Mergeable, or approved and waiting only on CI or its base.
    Ready,
    /// Not approved, or approved but blocked by something else GitHub
    /// requires, such as another review.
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

fn plain(words: &str) -> Markup {
    html! { (words) }
}

fn capitalised(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// What your own PR's state asks of you, as a lead: comments to answer,
/// else the changes requested. On a review you owe, the author makes the
/// changes; on your PR, you do.
fn pressing(state: PrState, owed: bool) -> Lead {
    if state.unanswered > 0 {
        let word = format!("{} to answer", state.unanswered);
        Lead::new(
            LeadKind::Answer,
            Tag::new(word, Tone::Answer, Shape::Ring).why(plain("replies waiting on you")),
        )
    } else {
        let why = if owed {
            "waiting on a push"
        } else {
            "push a fix"
        };
        Lead::new(
            LeadKind::ChangesRequested,
            Tag::new("Changes requested", Tone::Fail, Shape::Ring).why(plain(why)),
        )
    }
}

fn to_post(n: u32) -> Lead {
    Lead::new(
        LeadKind::ToPost,
        Tag::new(format!("{n} to post"), Tone::Post, Shape::Check)
            .why(plain("accepted, not submitted")),
    )
}

fn drafts_lead(n: u32, unseen: bool) -> Lead {
    let why = if unseen {
        "review ready · new"
    } else {
        "review ready"
    };
    Lead::new(
        LeadKind::Drafts,
        Tag::new(drafts(n), Tone::Ready, Shape::Check).why(plain(why)),
    )
}

fn archived_tag() -> Tag {
    Tag::new("Archived", Tone::Done, Shape::Dash).why(plain("by you · unarchive?"))
}

fn owed_lead(
    pr: &OwedReview,
    overview: &Overview,
    label: &str,
    class: &str,
    now: SystemTime,
) -> Lead {
    let decided = overview.decided(&pr.key);
    // A newer review on its way says more than the last one's drafts.
    let done = pr.latest_status() == Some("succeeded") && !overview.waiting.contains_key(&pr.key);
    if run_failed(class) || run_held(label, class) {
        Lead::run(needs_you_tag(pr, label))
    } else if pr.pending_drafts > 0 {
        drafts_lead(pr.pending_drafts, overview.unseen.contains(&pr.key))
    } else if pr.state.urgency() == Urgency::Act {
        pressing(pr.state, true)
    } else if let Some(n) = decided.map(|d| d.accepted).filter(|n| *n > 0) {
        to_post(n)
    } else if overview.submit_review(&pr.key) {
        Lead::new(
            LeadKind::SubmitReview,
            Tag::new("Submit review", Tone::Ready, Shape::Check)
                .why(plain("every draft rejected · write yours")),
        )
    } else if request_cleared(pr) {
        Lead::new(
            LeadKind::RequestCleared,
            Tag::new("Not approved", Tone::Answer, Shape::Ring)
                .why(plain("your review cleared the request")),
        )
    } else if done && decided.is_some_and(|d| d.posted > 0) {
        let at = decided.and_then(|d| d.posted_at.as_deref());
        let why = html! { "on GitHub" (dot_since(now, at)) };
        Lead::run(Tag::new("Posted", Tone::Post, Shape::Check).why(why))
    } else {
        Lead::run(owed_run_tag(pr, overview, now))
    }
}

/// A run that failed or crashed, or one something holds until you start it.
fn needs_you_tag(pr: &OwedReview, label: &str) -> Tag {
    if label != "held" {
        let why = format!("{label} · retry?");
        return Tag::new("Failed", Tone::Fail, Shape::Dot).why(plain(&why));
    }
    // A `.claude` hold wins over manual reviews, as in the popover.
    match &pr.claude_hold {
        Some(hold) => {
            if hold.findings.is_empty()
                && !hold.warns()
                && pr
                    .latest_run
                    .as_ref()
                    .is_some_and(|run| run.start_after_check)
            {
                return after_check_tag();
            }
            let why = if !hold.findings.is_empty() {
                "touches .claude · start?"
            } else if hold.warns() {
                ".claude check failed · start?"
            } else {
                "checking for .claude changes"
            };
            Tag::new("Held", Tone::HeldClaude, Shape::Diamond).why(plain(why))
        }
        None => {
            Tag::new("Held", Tone::HeldManual, Shape::Pause).why(plain("manual reviews · start?"))
        }
    }
}

/// A run Review all left queued, waiting for its head's `.claude` check: it
/// starts once that finds nothing.
fn after_check_tag() -> Tag {
    Tag::new("Queued", Tone::Quiet, Shape::Ring)
        .why(plain("checking for .claude changes · starts after"))
}

/// An owed review's tag when nothing of yours is pending: the arms follow
/// [`owed_status`].
fn owed_run_tag(pr: &OwedReview, overview: &Overview, now: SystemTime) -> Tag {
    let key = &pr.key;
    let times = overview.facts.get(key).and_then(|f| f.latest_run.as_ref());
    if pr.archived {
        return archived_tag();
    }
    if let Some(skip) = overview.skipped.get(key) {
        return skip_tag(skip);
    }
    if let Some(left) = overview.waiting.get(key) {
        let why = format!("quiet period · {} left", countdown(left.as_secs()));
        return Tag::new("Waiting", Tone::Quiet, Shape::Clock).why(plain(&why));
    }
    if not_queued(pr, overview) {
        return Tag::new("Not queued", Tone::Quiet, Shape::Dash)
            .why(plain("author not on the auto list · review?"));
    }
    let quiet = |word: &str, shape, why: &str| Tag::new(word, Tone::Quiet, shape).why(plain(why));
    let done = |word: &str, why: &str| Tag::new(word, Tone::Done, Shape::Dash).why(plain(why));
    match pr.latest_status() {
        None => quiet("Waiting", Shape::Ring, "no review queued yet"),
        Some("queued")
            if pr
                .latest_run
                .as_ref()
                .is_some_and(|run| run.start_after_check)
                && pr
                    .claude_hold
                    .as_ref()
                    .is_some_and(|hold| hold.findings.is_empty() && !hold.warns()) =>
        {
            after_check_tag()
        }
        Some("queued") => quiet("Queued", Shape::Ring, "waits for a free slot"),
        Some("running") => {
            let why = match times.and_then(|t| t.started_at.as_deref()) {
                Some(at) if parse_rfc3339(at).is_some() => {
                    html! { "started " (cells::since(now, at)) }
                }
                _ => plain("running now"),
            };
            Tag::new("Running", Tone::Answer, Shape::Spinner).why(why)
        }
        Some("succeeded") if pr.latest_run.as_ref().is_some_and(|r| r.no_update) => quiet(
            "No update",
            Shape::Check,
            "nothing new since the last review",
        ),
        Some("succeeded") => quiet("Reviewed", Shape::Check, "nothing left to decide"),
        Some("cancelled") => done("Cancelled", "you stopped it"),
        Some("superseded") => done("Superseded", "a newer push replaced it"),
        Some(other) => Tag::new(capitalised(other), Tone::Quiet, Shape::Ring),
    }
}

/// Why a PR isn't reviewed automatically, as a tag.
fn skip_tag(skip: &Skip) -> Tag {
    let skipped = |why: Markup| Tag::new("Skipped", Tone::Done, Shape::Dash).why(why);
    match skip {
        Skip::Archived => archived_tag(),
        Skip::Approved => skipped(plain("you approved it")),
        Skip::Reviewed { .. } => skipped(plain("someone reviewed this head")),
        Skip::Title { pattern } => skipped(html! { "title matches \"" code { (pattern) } "\"" }),
        Skip::Author { login, .. } => {
            skipped(html! { code { "authors" } " excludes " code { (login) } })
        }
        Skip::Draft => skipped(plain("draft PR")),
    }
}

fn my_lead(pr: &MyPr, overview: &Overview) -> Lead {
    if pr.archived {
        return Lead::run(archived_tag());
    }
    let to_post_n = overview.to_post(&pr.key);
    match pr.state.urgency() {
        Urgency::Act => pressing(pr.state, false),
        _ if pr.pending_drafts > 0 => drafts_lead(pr.pending_drafts, false),
        _ if to_post_n > 0 => to_post(to_post_n),
        Urgency::Good => {
            let block = approved_block(pr.state, overview.merge(&pr.key));
            let blocked = |word: &str, why: &str, block| {
                Lead::new(
                    LeadKind::Block(block),
                    Tag::new(word, Tone::Fail, Shape::Dot).why(plain(why)),
                )
            };
            let approved = |word: &str, why: &str| {
                Lead::new(
                    LeadKind::Approval,
                    Tag::new(word, Tone::Post, Shape::Check).why(plain(why)),
                )
            };
            match (block, pr.state.approval) {
                (Some(block @ Block::Conflicts), _) => {
                    blocked("Conflicts", "approved · resolve to merge", block)
                }
                (Some(block @ Block::CiFailing), _) => {
                    blocked("CI failing", "approved · fix CI to merge", block)
                }
                (_, Approval::Mergeable) => approved("Mergeable", "ready to merge"),
                (Some(Block::CiPending), _) => approved("Approved", "ci pending"),
                (Some(Block::Behind), _) => approved("Approved", "behind its base"),
                (Some(Block::Blocked), _) => approved("Approved", "blocked"),
                _ => approved("Approved", "waiting to merge"),
            }
        }
        Urgency::Quiet if pr.is_draft => Lead::new(
            LeadKind::DraftPr,
            Tag::new("Draft PR", Tone::Quiet, Shape::Dash).why(plain("not ready for review")),
        ),
        Urgency::Quiet => {
            Lead::run(Tag::new("Waiting", Tone::Quiet, Shape::Ring).why(plain("on reviewers")))
        }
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
/// the counts, every few seconds, as the TUI rereads the store.
fn lists(app: &App, overview: &Overview, listed: &Listed, query: &IndexQuery) -> Markup {
    // X shows or hides archived PRs, keeping the filter.
    let toggled = query.with_archived(!query.archived).href();
    html! {
        div #panes hx-get=(query.href()) hx-trigger="every 5s" hx-select="#panes"
            hx-select-oob=(filter::REFRESHED) hx-swap="outerHTML" data-archived-href=(toggled) {
            (owed_list(app, overview, &listed.owed, query))
            (my_list(app, overview, &listed.mine, query))
            p.help-foot {
                (keycap("j")) (keycap("k")) " move (a folded group is skipped) · "
                (keycap("Tab")) " other tab · " (keycap("Enter")) " open · "
                (keycap("r")) (keycap("x")) (keycap("i")) (keycap("c"))
                " act on the selected row · " (keycap("v")) " reviewers · "
                (keycap("d")) " details · " (keycap("l")) " groups · " (keycap("X")) " archived · "
                (keycap("?")) " all keys"
            }
        }
    }
}

/// The lists' tabs, shown only with the script, which picks one. Each
/// counts its list, and those in it that need you, as its headings do.
fn tabs(listed: &Listed, query: &IndexQuery) -> Markup {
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

/// The list heading's link that shows or hides archived PRs.
fn archived_toggle(query: &IndexQuery, hidden: usize) -> Markup {
    let toggled = query.with_archived(!query.archived).href();
    html! {
        span.sp {
            @if query.archived {
                a.toggle-archived href=(toggled) { "hide archived" }
                " " (keycap("X"))
            } @else if hidden > 0 {
                a.toggle-archived href=(toggled) { "show " (hidden) " archived" }
                " " (keycap("X"))
            }
        }
    }
}

fn owed_list(
    app: &App,
    overview: &Overview,
    listed: &[Listing<OwedReview, OwedGroup>],
    query: &IndexQuery,
) -> Markup {
    let shown = shown(listed, query);
    // The group's rows the filter leaves, and how many it has without it.
    let group = |group| -> (Vec<&OwedReview>, usize) {
        let mut prs: Vec<_> = shown
            .iter()
            .filter(|l| l.group == group)
            .map(|l| l.pr)
            .collect();
        // New reviews first; otherwise the store's order.
        prs.sort_by_key(|pr| !overview.unseen.contains(&pr.key));
        (prs, listed.iter().filter(|l| l.group == group).count())
    };
    let (need, held, flight, unqueued, quiet) = (
        group(OwedGroup::NeedsYou),
        group(OwedGroup::Held),
        group(OwedGroup::InFlight),
        group(OwedGroup::NotQueued),
        group(OwedGroup::Quiet),
    );
    let archived = overview.owed.iter().filter(|pr| pr.archived).count();
    let back = query.href();
    html! {
        section.list #owed {
            h2 {
                span.ttl { "Reviews you owe " span.dim { (count(shown.len(), listed.len())) } }
                (archived_toggle(query, archived))
            }
            (hidden_banner(
                app,
                query,
                listed.len() - shown.len(),
                overview.hidden.owed,
                filter::not_applied(&query.filter, Side::Owed, &app.me).as_deref(),
            ))
            @if listed.is_empty() { p.dim { "No reviews requested." } }
            @else if !shown.is_empty() { (columns()) }
            @if !need.0.is_empty() {
                (group_section(
                    "owed-needs-you",
                    true,
                    &html! { span.group-h.act { "NEEDS YOU · " (count(need.0.len(), need.1)) } },
                    &html! { @for pr in &need.0 { (owed_row(app, pr, OwedGroup::NeedsYou, overview, &back)) } },
                ))
            }
            @if !held.0.is_empty() {
                (group_section(
                    "owed-held",
                    true,
                    &html! {
                        span.group-h {
                            "HELD · " (count(held.0.len(), held.1))
                            span.dim { " — Won't start on its own. Nothing is wrong; start one when you want it." }
                        }
                    },
                    &html! { @for pr in &held.0 { (owed_row(app, pr, OwedGroup::Held, overview, &back)) } },
                ))
            }
            @if !flight.0.is_empty() {
                (group_section(
                    "owed-in-flight",
                    true,
                    &html! {
                        span.group-h {
                            "IN FLIGHT · " (count(flight.0.len(), flight.1))
                            span.dim { " — nothing to do; it shows up above when drafted" }
                        }
                    },
                    &html! { @for pr in &flight.0 { (owed_row(app, pr, OwedGroup::InFlight, overview, &back)) } },
                ))
            }
            @if !unqueued.0.is_empty() {
                (group_section(
                    "owed-not-queued",
                    true,
                    &html! {
                        span.group-h {
                            "NOT QUEUED · " (count(unqueued.0.len(), unqueued.1))
                            span.dim { " — nothing is queued; r reviews one" }
                        }
                    },
                    &html! { @for pr in &unqueued.0 { (owed_row(app, pr, OwedGroup::NotQueued, overview, &back)) } },
                ))
            }
            @if !quiet.0.is_empty() {
                (group_section(
                    "owed-quiet",
                    false,
                    &html! {
                        span.group-h {
                            "NOTHING TO DO NOW · " (count(quiet.0.len(), quiet.1))
                            span.dim { " — skipped, archived, or done; r reviews one anyway" }
                        }
                    },
                    &html! { @for pr in &quiet.0 { (owed_row(app, pr, OwedGroup::Quiet, overview, &back)) } },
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
    listed: &[Listing<MyPr, Option<MyGroup>>],
    query: &IndexQuery,
) -> Markup {
    let shown = shown(listed, query);
    let group = |group: Option<MyGroup>| -> (Vec<&MyPr>, usize) {
        let prs = shown
            .iter()
            .filter(|l| l.group == group)
            .map(|l| l.pr)
            .collect();
        (prs, listed.iter().filter(|l| l.group == group).count())
    };
    let archived = overview.mine.iter().filter(|pr| pr.archived).count();
    let note = filter::not_applied(&query.filter, Side::Mine, &app.me);
    let back = query.href();
    html! {
        section.list #mine {
            h2 {
                span.ttl { "Your PRs " span.dim { (count(shown.len(), listed.len())) } }
                (archived_toggle(query, archived))
            }
            (hidden_banner(
                app,
                query,
                listed.len() - shown.len(),
                overview.hidden.mine,
                note.as_deref(),
            ))
            @if listed.is_empty() { p.dim { "No open PRs of yours." } }
            @else if !shown.is_empty() { (columns()) }
            @for (which, id, heading, act) in [
                (Some(MyGroup::NeedsYou), "mine-needs-you", "NEEDS YOU", true),
                (Some(MyGroup::Ready), "mine-ready", "READY", false),
                (Some(MyGroup::WaitingOnReviewers), "mine-waiting", "WAITING ON REVIEWERS", false),
                (None, "mine-archived", "ARCHIVED", false),
            ] {
                @let (prs, all) = group(which);
                @if !prs.is_empty() {
                    (group_section(
                        id,
                        true,
                        &html! { span.group-h.act[act] { (heading) " · " (count(prs.len(), all)) } },
                        &html! { @for pr in &prs { (my_row(app, pr, overview, &back)) } },
                    ))
                }
            }
        }
    }
}

/// The lists' column heads, over the status and PR cells.
fn columns() -> Markup {
    html! {
        div.colh aria-hidden="true" {
            span {} span {} span { "REVIEWED BY · WAITING ON" } span { "PR" }
        }
    }
}

/// Windows the hidden-PRs banner and the window chip offer, by their words.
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

/// The toolbar's chip for the recency window: it says the window in force,
/// and opens the windows to pick instead.
fn window_chip(app: &App, query: &IndexQuery) -> Markup {
    let window = *app.window.borrow();
    // A configured window of no days is no window.
    let configured = window.configured.filter(|days| *days > 0);
    let in_force = window.days().filter(|days| *days > 0);
    let default = configured.map_or_else(|| "All time".to_owned(), |n| plural(n, "day", "days"));
    // The configured window first, then those of the fixed ones it isn't.
    let mut offered = vec![(
        "default".to_owned(),
        format!("{default} (default)"),
        configured,
    )];
    for (choice, words) in WINDOWS {
        if choice.days() != configured {
            offered.push(((*choice).as_str(), (*words).to_owned(), choice.days()));
        }
    }
    html! {
        details.fchip.fixed #fwindow {
            summary id="fwindow-open" {
                @if let Some(n) = in_force {
                    "Updated in the last " (plural(n, "day", "days"))
                } @else {
                    "Updated any time"
                }
            }
            div.fdd-panel {
                @for (choice, words, days) in &offered {
                    div.fwin aria-current=[(*days == in_force).then_some("true")] {
                        (pick_window(app, query, choice, words))
                    }
                }
            }
        }
    }
}

/// Under a list's heading: how many rows the filter hides and how many the
/// recency window does, with the ways to see them, or the way back to the
/// configured window. `note` says what of the filter this list ignores.
/// Nothing while there is nothing to say.
fn hidden_banner(
    app: &App,
    query: &IndexQuery,
    filtered: usize,
    window_hidden: Option<u32>,
    note: Option<&str>,
) -> Markup {
    let window = *app.window.borrow();
    // A window of no days is no window.
    let days = window.days().filter(|days| *days > 0);
    let by_window = window_hidden.filter(|n| *n > 0);
    let picked = window.choice.is_some();
    if filtered == 0 && by_window.is_none() && !picked && note.is_none() {
        return html! {};
    }
    let hiding = filtered > 0 || by_window.is_some();
    let wider = |choice: WindowChoice| match (choice.days(), days) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(wide), Some(now)) => wide > now,
    };
    let mut actions = Vec::new();
    if filtered > 0 {
        actions.push(html! {
            a.fclear href=(query.unfiltered().href()) { "Show them" }
        });
    }
    if by_window.is_some() || picked {
        for (choice, words) in WINDOWS.iter().filter(|(choice, _)| wider(*choice)) {
            actions.push(pick_window(app, query, &choice.as_str(), words));
        }
    }
    if picked {
        let default = match window.configured.filter(|days| *days > 0) {
            Some(days) => format!("Back to default ({})", plural(days, "day", "days")),
            None => "Back to default (any time)".to_owned(),
        };
        actions.push(pick_window(app, query, "default", &default));
    }
    let by_window_days = by_window.zip(days);
    let filtered = u32::try_from(filtered).unwrap_or(u32::MAX);
    let are_hidden = |n: u32, one: &str, many: &str| {
        format!(
            "{} {}",
            plural(n, one, many),
            if n == 1 { "is hidden" } else { "are hidden" }
        )
    };
    html! {
        // A div: the forms in it would end a paragraph.
        div.hidden-banner.quiet[!hiding] {
            @if hiding {
                svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true" fill="none"
                    stroke="currentColor" stroke-width="1.6" {
                    path d="M2 3h12l-4.5 5.5V13L6.5 14V8.5z" {}
                }
            }
            @if filtered > 0 {
                span.say {
                    strong { (are_hidden(filtered, "PR", "PRs")) }
                    " by these filters"
                    @if let Some((n, days)) = by_window_days {
                        ", " (n) " more by the " (days) "-day window"
                    }
                    "."
                }
            } @else if let Some((n, days)) = by_window_days {
                span.say {
                    strong { (are_hidden(n, "older PR", "older PRs")) }
                    " by the " (days) "-day window."
                }
            } @else if picked {
                span.say {
                    @if let Some(days) = days {
                        "Showing PRs updated in the last " (days) " days."
                    } @else {
                        "Showing PRs updated any time."
                    }
                }
            }
            @if let Some(note) = note {
                span.note { (note) }
            }
            @for (i, action) in actions.iter().enumerate() {
                @if i > 0 { span.sep aria-hidden="true" { "·" } }
                (action)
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
pub(crate) fn owed_cells(
    app: &App,
    pr: &OwedReview,
    overview: &Overview,
    archived_lead: bool,
) -> Markup {
    let (label, class) = index_status(pr, overview);
    let now = app.clock.now();
    let lead = if archived_lead && pr.archived {
        Lead::run(archived_tag())
    } else {
        owed_lead(pr, overview, &label, class, now)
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
    };
    row.cells(app, &pr.title)
}

/// `back` is the index's URL, which archiving goes back to.
fn owed_row(
    app: &App,
    pr: &OwedReview,
    group: OwedGroup,
    overview: &Overview,
    back: &str,
) -> Markup {
    let starts = owed_now(pr, overview).starts();
    let href = pr_href(&pr.key);
    let actions = html! {
        @if group == OwedGroup::Held {
            a.linkbtn.start href={ (href) "/review-now" } data-dialog { "Start " (keycap("r")) }
        } @else if starts {
            a.linkbtn href={ (href) "/review-now" } data-dialog { "review now " (keycap("r")) }
        }
        a.linkbtn href={ (href) "/ignore" } { "ignore by title " (keycap("i")) }
        @if pr.chat_run.is_some() {
            a.linkbtn href={ (href) "#chat" } { "chat " (keycap("c")) }
        }
        (archive_form(app, &pr.key, pr.archived, Some(back)))
    };
    html! {
        // Selection follows the PR across refreshes, not the row's place.
        div.ib.archived[pr.archived].held-row[group == OwedGroup::Held] data-row data-key=(pr.key) data-href=(href)
            data-review-now={ (href) "/review-now" }
            data-ignore={ (href) "/ignore" }
            data-chat=[pr.chat_run.map(|_| format!("{href}#chat"))] {
            (unseen(overview, &pr.key))
            (owed_cells(app, pr, overview, false))
            span.a { (actions) }
            @if let Some(hold) = &pr.claude_hold { (hold::warning(&pr.key, hold)) }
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
        request_cleared: false,
        manual_reviews: run.is_some_and(|run| overview.manual.holds(&run.profile, &app.me)),
        claude_hold: None,
        output: None,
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
        request_cleared: false,
        manual_reviews: false,
        claude_hold: None,
        output: None,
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
    };
    row.cells(app, title)
}

fn my_row(app: &App, pr: &MyPr, overview: &Overview, back: &str) -> Markup {
    let href = pr_href(&pr.key);
    html! {
        div.ib.archived[pr.archived] data-row data-key=(pr.key) data-href=(href)
            data-review-now={ (href) "/review-now" }
            data-chat=[pr.chat_run.map(|_| format!("{href}#chat"))] {
            (unseen(overview, &pr.key))
            (my_cells(app, pr, overview))
            span.a {
                @if pr.chat_run.is_some() {
                    a.linkbtn href={ (href) "#chat" } { "chat " (keycap("c")) }
                }
                (archive_form(app, &pr.key, pr.archived, Some(back)))
            }
        }
    }
}

/// A row's cells: the lead, the status (reviewed by, and what the PR asks
/// of you or waits on), and the PR (its title, and under it its ref,
/// author and state words). Each fact is in one of them.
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
}

impl Row<'_> {
    fn cells(&self, app: &App, title: &str) -> Markup {
        let href = pr_href(self.key);
        let reviewed_by = ReviewedBy {
            key: self.key,
            me: &app.me,
            head: self.head,
            facts: self.facts,
            now: app.clock.now(),
        };
        html! {
            span.x { (self.lead.render()) }
            span.y {
                (reviewed_by.render())
                span.needs { @for signal in self.needs() { (signal) } }
            }
            span.t { a href=(href) title=(title) { (title) } }
            span.m {
                (pr_ref(self.key))
                @if let Some(author) = self.author { " · " (author) }
                @for word in self.state_words() { " · " (word) }
            }
        }
    }

    fn merge(&self) -> Option<Merge> {
        self.facts.map(|f| f.merge)
    }

    /// What the PR asks of you, or waits on, that the lead doesn't say.
    fn needs(&self) -> Vec<Markup> {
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
        Urgency::Act => "u-act",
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

/// Picks the recency window from the hidden-PRs banner or the toolbar, then goes back to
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
                    @if archived { "unarchive " } @else { "archive " } (keycap("x"))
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
                @if archived { "unarchive " } @else { "archive " } (keycap("x"))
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
}
