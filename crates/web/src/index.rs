//! The index: reviews you owe and your PRs, as the TUI shows them.

use std::{
    borrow::Cow,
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
    pr::{ClosedAs, PrKey},
    reviewers::ClearedBy,
    skip::{PrFacts, Skip},
    start::{Holding, ReviewNow, Why},
    state::{Approval, Block, Checks, Merge, PrState, Urgency},
    status::{MineFacts, Modifier, OwedFacts, Standing, Status},
};
use sanic_store::{
    Decided, LabelId, LabelKind, List, Member, MemberRow, MyPr, OwedReview, RowFacts, is_approved,
};
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, Shared,
    cells::{self, LeadPop, ReviewedBy, plural, ring},
    filter::{self, IndexQuery, RowValues, Side, count},
    groups,
    groups::GroupRows,
    hold,
    labels::Group,
    local, output,
    page::{self, Kind, countdown, csrf_field, drafts, keycap, pr_ref, row_key},
    pr::icon,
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
    /// PRs nothing polls, with no known ending: what GitHub said of them may
    /// no longer hold. Only a group or a PR's own page has any, as the lists
    /// have only what's polled.
    pub(crate) not_polled: HashSet<PrKey>,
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
            not_polled: HashSet::new(),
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
            not_polled: HashSet::new(),
            manual: app.manual_reviews(),
        })
    }

    /// [`Overview::load`] for the `members` of a label, whatever the
    /// recency window: only `owed` (listed and unlisted alike), `mine`,
    /// `skipped`, `waiting`, `unseen`, `facts`, `not_polled` and `manual` are
    /// filled in, and only for them.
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
        let mut not_polled = HashSet::new();
        for member in members {
            let key = member.member.key();
            if is_unpolled(app, key)? {
                not_polled.insert(key.clone());
            }
        }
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
            not_polled,
            manual: app.manual_reviews(),
        })
    }

    /// The overview of `member` alone, with its facts: what its own page
    /// says of it, whether or not either list has it.
    pub(crate) fn load_member(app: &App, member: &Member) -> Result<Self> {
        let key = member.key();
        let mut one = Self::load_pr(app, key)?;
        if let Member::Owed(pr) = member {
            let (skipped, owed, unlisted) = sort_owed(app, vec![pr.clone()]);
            (one.skipped, one.owed, one.unlisted) = (skipped, owed, unlisted);
        }
        let facts = app.store().row_facts(key, &app.me)?;
        one.facts.insert(key.clone(), facts);
        if is_unpolled(app, key)? {
            one.not_polled.insert(key.clone());
        }
        Ok(one)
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

    /// What the status of `pr`, one of yours, is worked out from; `closed`
    /// is how it ended, if it isn't open.
    pub(crate) fn mine_facts(&self, pr: &MyPr, closed: Option<ClosedAs>) -> MineFacts {
        MineFacts {
            not_polled: self.not_polled.contains(&pr.key),
            ..pr.status_facts(closed, self.facts.get(&pr.key))
        }
    }

    /// [`Overview::mine_facts`] for `pr`, someone else's.
    pub(crate) fn owed_facts<'a>(
        &'a self,
        pr: &'a OwedReview,
        closed: Option<ClosedAs>,
    ) -> OwedFacts<'a> {
        let facts = self.facts.get(&pr.key);
        OwedFacts {
            closed,
            not_polled: self.not_polled.contains(&pr.key),
            archived: pr.archived,
            is_draft: pr.is_draft,
            state: pr.state,
            merge: facts.map(|f| f.merge),
            latest_run: pr.latest_status(),
            holding: pr.holding(&self.manual),
            claude_hold: pr.claude_hold.as_ref(),
            skip: self.skipped.get(&pr.key),
            waiting: self.waiting.contains_key(&pr.key),
            pending_drafts: pr.pending_drafts,
            to_post: self.to_post(&pr.key),
            submit_review: self.submit_review(&pr.key),
            review_requested: pr.review_requested,
            request_cleared: pr.request_cleared,
            approved_by_me: pr.approved_by_me,
            approved_by_others: facts.is_some_and(|f| f.approved_by_others),
            yours: facts.and_then(|f| f.yours),
        }
    }

    /// Where `member` stands; `closed` as for [`Overview::mine_facts`].
    pub(crate) fn standing(&self, member: &Member, closed: Option<ClosedAs>) -> Standing {
        match member {
            Member::Owed(pr) => self.owed_facts(pr, closed).standing(),
            Member::Mine(pr) => self.mine_facts(pr, closed).standing(),
        }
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

/// Whether nothing polls `key` and nothing says how it ended: what's stored
/// of what GitHub said of it may no longer hold. A sync that doesn't return
/// a PR says no more of it, which may have merged, or be open and quiet.
pub(crate) fn is_unpolled(app: &App, key: &PrKey) -> Result<bool> {
    let since = since(app);
    let store = app.store();
    Ok(store.closed_as(key)?.is_none() && !store.is_polled(key, since.as_deref())?)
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
    let rows = RowGroups::load(&app)?;
    let mut groups = GroupRows::load(&app, query.href())?;
    // Whatever the filter leaves: the bar and the copy are of what a tab lists.
    let loose = members_in_no_group(&groups, LabelKind::Review, &listed.owed);
    groups.load_loose(&app, LabelKind::Review, loose)?;
    let loose = members_in_no_group(&groups, LabelKind::Mine, &listed.mine);
    groups.load_loose(&app, LabelKind::Mine, loose)?;
    let content = html! {
        (row_groups::note(&app, raw.as_deref(), &query.href()))
        (tabs(&app, &overview.hidden, &listed, &query))
        (filter::toolbar(&query, &values, &app.me, &app.preferred_authors(), &window_chip(&app, &query)))
        (lists(&app, &overview, &rows, &groups, &listed, &query))
        (groups::ticks_bar())
    };
    let page = page::layout(&app, Kind::Index, "Dashboard", &content);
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
                    statuses: vec![my_status(group)],
                    author: None,
                    reviewers: reviewers(&pr.key),
                    repo: pr.key.repo.to_string(),
                    states: states(&pr.key, pr.state, pr.is_draft),
                    title: &pr.title,
                    reference: pr.key.to_string(),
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

/// What the State facet says of a row: its approval, failing CI, required
/// or only optional,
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
    let optional_ci = merge.is_some_and(|m| m.optional_failing);
    let conflicts = merge.is_some_and(|m| m.block == Some(Block::Conflicts));
    approval
        .into_iter()
        .chain(ci.then_some("ci-failing"))
        .chain(optional_ci.then_some("optional-ci-failing"))
        .chain(conflicts.then_some("conflicts"))
        .chain(is_draft.then_some("draft-pr"))
        .chain(unseen.then_some("unseen"))
        .collect()
}

/// Where an owed review sits in the index, by what it asks of you, in the
/// order its rows go in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
    /// Nothing to do now: archived, or reviewed with nothing left.
    Quiet,
    /// Its status is [`Status::Skipped`]: a rule, its title or its being a
    /// draft, keeps it from being reviewed, and nothing else is to be said of
    /// it.
    Skipped,
}

impl OwedGroup {
    /// Its [`filter::STATUSES`] value.
    fn status(self) -> &'static str {
        match self {
            Self::NeedsYou => filter::NEEDS_YOU,
            Self::Held => "held",
            Self::InFlight => "in-flight",
            Self::NotQueued => "not-queued",
            Self::Quiet => "nothing-to-do",
            Self::Skipped => "skipped",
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
            match overview.owed_facts(pr, None).status() {
                Status::Skipped => Self::Skipped,
                // One you started by hand runs all the same.
                Status::Queued | Status::Running | Status::CheckingClaude => Self::InFlight,
                // One you reviewed, or somebody approved, says that instead.
                _ => Self::Quiet,
            }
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

/// Whether `pr`'s queued review starts only when you start it, not once its
/// head's `.claude` check is in.
pub(crate) fn held(pr: &OwedReview, overview: &Overview) -> bool {
    pr.holding(&overview.manual) == Holding::Held
}

/// Whose review cleared the request for `pr`, if nobody has approved it: it
/// still needs review. Archived, it's silent like any other.
pub(crate) fn request_cleared(pr: &OwedReview) -> Option<ClearedBy> {
    pr.request_cleared.filter(|_| !pr.archived)
}

/// Where one of your PRs sits in the index, in the order its rows go in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MyGroup {
    /// Comments to answer, changes requested or feedback you haven't
    /// pushed since, drafts to decide on or post, conflicts, or an approval
    /// held up by failing CI.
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
            Self::NeedsYou => filter::NEEDS_YOU,
            Self::Ready => "ready",
            Self::WaitingOnReviewers => "waiting",
        }
    }

    pub fn of(pr: &MyPr, overview: &Overview) -> Self {
        let merge = overview.merge(&pr.key);
        match pr.state.urgency() {
            Urgency::Act => Self::NeedsYou,
            // Yours to resolve, whether or not anyone has approved it.
            _ if merge.is_some_and(|m| m.block == Some(Block::Conflicts)) => Self::NeedsYou,
            _ if pr.pending_drafts > 0 || overview.to_post(&pr.key) > 0 => Self::NeedsYou,
            Urgency::Good => match approved_block(pr.state, merge) {
                Some(Block::Conflicts | Block::CiFailing) => Self::NeedsYou,
                Some(Block::Blocked) => Self::WaitingOnReviewers,
                Some(Block::CiPending | Block::Behind) | None => Self::Ready,
            },
            Urgency::Quiet => Self::WaitingOnReviewers,
        }
    }
}

/// The [`filter::STATUSES`] value of one of your PRs, `None` being archived.
fn my_status(group: Option<MyGroup>) -> &'static str {
    group.map_or("archived", MyGroup::status)
}

fn owed_needs_you(pr: &OwedReview, overview: &Overview) -> bool {
    OwedGroup::of(pr, overview) == OwedGroup::NeedsYou
}

fn mine_needs_you(pr: &MyPr, overview: &Overview) -> bool {
    // Archived ones are apart from the rest.
    !pr.archived && MyGroup::of(pr, overview) == MyGroup::NeedsYou
}

/// Whether a group's `member` is one of those that need you, as its tab
/// counts them and its gold ring and bold title say; never one that's merged,
/// closed or gone.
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

/// How many threads wait on your answer.
fn to_answer(n: u32) -> String {
    format!("{n} to answer")
}

/// What [`to_answer`] counts.
const TO_ANSWER: &str = "comments by others you haven't answered";

/// The tag of a status: the word of the chip, everywhere it shows. It's the
/// only place a status gets its words, so one word is one state.
pub(crate) fn status_tag(status: Status) -> Tag {
    let done = |word: &str| Tag::new(word, Tone::Done, Shape::Dash);
    let waits = |word: &str, shape| Tag::new(word, Tone::Wait, shape);
    match status {
        Status::Ended(ClosedAs::Merged) => Tag::new("Merged", Tone::Merged, Shape::Dash),
        Status::Ended(ClosedAs::Closed) => Tag::new("Closed", Tone::Closed, Shape::Dash),
        Status::Ended(ClosedAs::Gone) => done("Not visible"),
        Status::NotPolled => done("Not polled"),
        Status::Archived => done("Archived"),
        Status::Drafts(n) => Tag::new(drafts(n), Tone::Need, Shape::Check),
        Status::Answer(n) => Tag::new(to_answer(n), Tone::Need, Shape::Ring),
        Status::ToPost(n) => Tag::new(format!("{n} to post"), Tone::Need, Shape::Check),
        Status::ChangesRequested => Tag::new("Changes requested", Tone::Bad, Shape::Ring),
        Status::Commented => Tag::new("Commented", Tone::Need, Shape::Ring),
        Status::CiFailing => Tag::new("CI failing", Tone::Bad, Shape::Dot),
        Status::CiPending => Tag::new("CI pending", Tone::Run, Shape::Ring),
        Status::Behind => waits("Behind base", Shape::Ring),
        Status::Mergeable => Tag::new("Mergeable", Tone::Mergeable, Shape::Check),
        Status::Approved { questions: false } => Tag::new("Approved", Tone::Good, Shape::Check),
        // GitHub may merge it, but not a full green while someone waits.
        Status::Approved { questions: true } => Tag::new("Approved", Tone::Asked, Shape::Ring),
        Status::Draft => waits("Draft", Shape::Dash),
        Status::NeedsReview => waits("Needs review", Shape::Ring),
        // As with `NotApproved`: ink where a cleared request needs you.
        Status::NeedsRereview { cleared: true } => {
            Tag::new("Needs re-review", Tone::Need, Shape::Ring)
        }
        Status::NeedsRereview { cleared: false } => waits("Needs re-review", Shape::Ring),
        Status::TouchesClaude => Tag::new("Touches .claude", Tone::Safety, Shape::Warning),
        Status::ClaudeUnchecked => Tag::new(".claude unchecked", Tone::Safety, Shape::Warning),
        Status::Failed => Tag::new("Failed", Tone::Bad, Shape::Dot),
        Status::SubmitReview => Tag::new("Submit review", Tone::Need, Shape::Check),
        Status::ApprovedByOthers => waits("Approved by others", Shape::Check),
        Status::Held => Tag::new("Held", Tone::Held, Shape::Pause),
        Status::Debouncing => waits("Debouncing", Shape::Clock),
        Status::CheckingClaude => Tag::new("Checking .claude", Tone::Run, Shape::Diamond),
        Status::Queued => Tag::new("Queued", Tone::Run, Shape::Ring),
        Status::Running => Tag::new("Running", Tone::Run, Shape::Spinner),
        Status::YouApproved => Tag::new("You approved", Tone::Good, Shape::Check),
        // Only a cleared request makes the PR need you, which ink says.
        Status::NotApproved { cleared: true } => Tag::new("Not approved", Tone::Need, Shape::Ring),
        Status::NotApproved { cleared: false } => waits("Not approved", Shape::Ring),
        Status::WaitingOnAuthor => waits("Waiting on author", Shape::Ring),
        Status::YouCommented => done("You commented"),
        Status::ReviewedByOthers => done("Reviewed by others"),
        Status::Skipped => done("Skipped"),
        Status::NotReviewed => waits("Not reviewed", Shape::Ring),
    }
}

/// The status of a queued review, by the PR's `.claude` hold and whether
/// `manual` reviews hold it, in the order [`OwedFacts::status`] has them.
pub(crate) fn queued_status(claude: Option<&ClaudeHold>, manual: bool) -> Status {
    match claude {
        Some(hold) if !hold.findings.is_empty() => Status::TouchesClaude,
        Some(hold) if hold.warns() => Status::ClaudeUnchecked,
        _ if manual => Status::Held,
        Some(hold) if hold.waits() => Status::CheckingClaude,
        _ => Status::Queued,
    }
}

/// The tags of what holds of a PR beside its status, in `standing`'s order.
pub(crate) fn modifier_tags(standing: &Standing) -> Markup {
    html! {
        @for modifier in &standing.modifiers {
            @let (word, tone, tip) = match modifier {
                Modifier::Answer(n) => (to_answer(*n).into(), Tone::Need, Some(TO_ANSWER)),
                Modifier::Conflicts => (Cow::Borrowed("Conflicts"), Tone::Bad, None),
                Modifier::Draft => ("Draft".into(), Tone::Wait, None),
                Modifier::Blocked => ("Blocked".into(), Tone::Wait, None),
            };
            span.stag.mod.(tone.class()) title=[tip] { (word) }
        }
    }
}

/// What [`optional_failing`] means.
const OPTIONAL_FAILING: &str = "The required checks passed: only optional ones are failing";

/// `word`, for failing CI that keeps nothing from merging, apart from the
/// signal of failing CI that does, over a popover that says which it is, for
/// the PR `key`.
pub(crate) fn optional_failing(key: &PrKey, word: &str) -> Markup {
    let pid = cells::id("ciopt", key);
    html! {
        span.sig.ciopt tabindex="0" aria-describedby=(pid) {
            (word)
            (icon("info", &html! { circle cx="8" cy="8" r="6.5" {} path d="M8 7.4v3.6M8 5h.01" {} }))
            span.pop role="tooltip" id=(pid) { (OPTIONAL_FAILING) }
        }
    }
}

/// Both lists, each in boxes: its groups, and its PRs in none. The page
/// rereads them, and the counts, when something changes (see
/// [`crate::live`]), as the TUI rereads the store.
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
/// counts the PRs of its list that don't need you, and beside it a chip
/// those that do.
/// On their right, the open tab's archived PRs' link and the recency
/// window's note; without the script that one is all the line shows, and
/// each list's heading has the link.
fn tabs(app: &App, hidden: &Hidden, listed: &Listed, query: &IndexQuery) -> Markup {
    let owed = Tally::of(&listed.owed, query, |l| l.group == OwedGroup::NeedsYou);
    let mine = Tally::of(&listed.mine, query, |l| l.group == Some(MyGroup::NeedsYou));
    html! {
        div #tabs .tabs {
            (tab("owed", "Reviews you owe", owed, query))
            (tab("mine", "Your PRs", mine, query))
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

/// How many PRs a list has, and how many of them need you: each as the
/// filter leaves it, of how many without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tally {
    all: (usize, usize),
    need: (usize, usize),
}

impl Tally {
    fn of<P, G>(
        listed: &[Listing<P, G>],
        query: &IndexQuery,
        needs: impl Fn(&Listing<P, G>) -> bool,
    ) -> Self {
        let shown = shown(listed, query);
        Self {
            all: (shown.len(), listed.len()),
            need: (
                shown.iter().filter(|l| needs(l)).count(),
                listed.iter().filter(|l| needs(l)).count(),
            ),
        }
    }

    /// The tab's count and its chip's, which add up to the list's. With no
    /// PR that needs you to show there's no chip, and the count is the list's.
    fn split(self) -> (String, Option<String>) {
        let ((all, all_of), (need, need_of)) = (self.all, self.need);
        if need == 0 {
            (count(all, all_of), None)
        } else {
            (
                count(all - need, all_of - need_of),
                Some(count(need, need_of)),
            )
        }
    }

    /// The list's own heading, which shows without the script: all of it, and
    /// how many need you, if any do.
    fn heading(self) -> Markup {
        let ((all, all_of), (need, need_of)) = (self.all, self.need);
        html! {
            (count(all, all_of)) " total"
            @if need > 0 {
                ", " (count(need, need_of)) (if need == 1 { " needs you" } else { " need you" })
            }
        }
    }
}

fn tab(list: &str, title: &str, tally: Tally, query: &IndexQuery) -> Markup {
    let (rest, need) = tally.split();
    html! {
        // The chip is beside the button: neither may hold the other.
        span.tabw data-for=(list) {
            button.tab type="button" data-tab=(list) aria-controls=(list) aria-pressed="false" {
                (title) " " span.dim { (rest) }
            }
            @if let Some(need) = need { (need_chip(list, title, tally.need.0, &need, query)) }
        }
    }
}

/// What a click on a chip does once only what needs you shows: on the open
/// tab, and on the other, which stays filtered.
const SHOW_ALL: &str = "Click to show all again.";
const SWITCH_TAB: &str = "Click to switch to this tab, still showing only these.";

/// The chip of how many of a list's PRs need you, `words`: a link to the
/// index with only those, or with all again once it's so. The script picks
/// the list's tab too, and from the other tab keeps a filter that's on.
fn need_chip(list: &str, title: &str, need: usize, words: &str, query: &IndexQuery) -> Markup {
    let on = query.only_needs_you();
    let toggle = query.toggling_needs_you().href();
    let says = format!(
        "{} {} you: something in {} waits on you, such as drafts to decide on or comments to answer.",
        plural(u32::try_from(need).unwrap_or(u32::MAX), "PR", "PRs"),
        if need == 1 { "needs" } else { "need" },
        if need == 1 { "it" } else { "them" },
    );
    let click = if on {
        SHOW_ALL
    } else {
        "Click to show only these."
    };
    html! {
        // An id, so focus on it survives the refresh.
        a.goldchip.on[on] id={ "needs-" (list) } data-needs=(list)
            href=(toggle)
            // Only the script knows which tab is open, and picks between these.
            data-here=[on.then_some(SHOW_ALL)] data-there=[on.then_some(SWITCH_TAB)]
            data-here-href=[on.then_some(&toggle)] data-there-href=[on.then(|| query.href())]
            title={ (says) " " (click) }
            aria-label={ (title) ": " (words) ". " (says) " " (click) } {
            (ring(false, None)) (words)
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
    let tally = Tally::of(listed, query, |l| l.group == OwedGroup::NeedsYou);
    let shown = shown(listed, query);
    let back = query.href();
    let mut blocks = group_blocks(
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
    let held_by = groups.holders(LabelKind::Review);
    let mut loose = in_no_group(&held_by, shown.iter().copied());
    // By what they ask of you, new reviews first; otherwise the store's order.
    loose.sort_by_key(|l| (l.group, !overview.unseen.contains(&l.pr.key)));
    let ungrouped = ungrouped(
        groups,
        LabelKind::Review,
        &loose,
        &in_no_group(&held_by, listed),
        |l| owed_row(app, l.pr, l.group, overview, rows, &back),
        &[
            Tail {
                group: OwedGroup::Quiet,
                id: "owed-quiet",
                heading: "Nothing to do now",
                open: false,
            },
            Tail {
                group: OwedGroup::Skipped,
                id: "owed-skipped",
                heading: "Skipped",
                open: false,
            },
        ],
    );
    blocks.add(
        ungrouped,
        loose.iter().any(|l| l.group == OwedGroup::NeedsYou),
    );
    html! {
        section.list #owed {
            h2 {
                span.ttl { "Reviews you owe " span.dim { (tally.heading()) } }
                span.sp { @if let Some(toggle) = archived_toggle(query, archived) { (toggle) } }
            }
            (hidden_banner(
                query,
                listed.len() - shown.len(),
                filter::not_applied(&query.filter, Side::Owed, &app.me).as_deref(),
            ))
            (blocks.render())
            @if listed.is_empty() { p.dim { "No reviews requested." } }
        }
    }
}

/// The PRs of `kind`'s tab, `listed`, in no group of its kind.
fn members_in_no_group<P: Keyed, G>(
    groups: &GroupRows,
    kind: LabelKind,
    listed: &[Listing<P, G>],
) -> Vec<Member> {
    in_no_group(&groups.holders(kind), listed)
        .iter()
        .map(|l| l.pr.member())
        .collect()
}

/// The listings `held_by` has in no group.
fn in_no_group<'l, 'a: 'l, P: Keyed, G>(
    held_by: &HashMap<PrKey, LabelId>,
    listings: impl IntoIterator<Item = &'l Listing<'a, P, G>>,
) -> Vec<&'l Listing<'a, P, G>> {
    listings
        .into_iter()
        .filter(|l| !held_by.contains_key(l.pr.key()))
        .collect()
}

/// Rows at the end of an Ungrouped box that fold by themselves: those of
/// `group`.
struct Tail<G> {
    group: G,
    /// Fixed, never from PR data; the script remembers its fold by it.
    id: &'static str,
    heading: &'static str,
    open: bool,
}

/// A tab's Ungrouped box: the `shown` of its `listed` PRs in no group, in
/// the order given, those of `tails` last, part by part. `None` when it lists none: one the
/// filter empties keeps its header, as a group does, and so its tick.
fn ungrouped<'a, P, G: PartialEq>(
    groups: &GroupRows,
    kind: LabelKind,
    shown: &[&Listing<'a, P, G>],
    listed: &[&Listing<'a, P, G>],
    row: impl Fn(&Listing<'a, P, G>) -> Markup,
    tails: &[Tail<G>],
) -> Option<Markup> {
    if listed.is_empty() {
        return None;
    }
    let folds = |l: &Listing<P, G>| tails.iter().any(|tail| l.group == tail.group);
    let rows = html! {
        @for l in shown.iter().filter(|l| !folds(l)) { (row(l)) }
        @for tail in tails {
            @let part: Vec<_> = shown.iter().filter(|l| l.group == tail.group).collect();
            @if !part.is_empty() {
                @let all = listed.iter().filter(|l| l.group == tail.group).count();
                (fold_section(
                    tail,
                    &count(part.len(), all),
                    &html! { @for l in &part { (row(l)) } },
                ))
            }
        }
    };
    Some(groups.ungrouped(kind, &rows, shown.len(), listed.len()))
}

/// A part at the end of an Ungrouped box: its heading is the `<summary>`, so a click
/// or the keyboard folds it. One that starts folded is `.quiet`.
fn fold_section<G>(tail: &Tail<G>, count: &str, rows: &Markup) -> Markup {
    html! {
        details.grp.quiet[!tail.open] #(tail.id) open[tail.open] {
            summary { span.group-h { (tail.heading) " · " (count) } }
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
    let tally = Tally::of(listed, query, |l| l.group == Some(MyGroup::NeedsYou));
    let shown = shown(listed, query);
    let back = query.href();
    let mut blocks = group_blocks(
        groups,
        LabelKind::Mine,
        listed,
        &shown,
        |l| my_row(app, l.pr, l.group, overview, rows, &back),
        |group, member| finished_row(app, group, member, rows, query),
        |l| l.group == Some(MyGroup::NeedsYou),
        query,
        app,
    );
    let held_by = groups.holders(LabelKind::Mine);
    let mut loose = in_no_group(&held_by, shown.iter().copied());
    // By what they ask of you, the archived last; otherwise the store's order.
    loose.sort_by_key(|l| (l.group.is_none(), l.group));
    let ungrouped = ungrouped(
        groups,
        LabelKind::Mine,
        &loose,
        &in_no_group(&held_by, listed),
        |l| my_row(app, l.pr, l.group, overview, rows, &back),
        &[Tail {
            group: None,
            id: "mine-archived",
            heading: "Archived",
            open: true,
        }],
    );
    blocks.add(
        ungrouped,
        loose.iter().any(|l| l.group == Some(MyGroup::NeedsYou)),
    );
    let note = filter::not_applied(&query.filter, Side::Mine, &app.me);
    html! {
        section.list #mine {
            h2 {
                span.ttl { "Your PRs " span.dim { (tally.heading()) } }
                (clear_finished(app, groups, &back))
                @if approved_hidden.is_none() {
                    (hide_approved_form(app, true, "hide approved", &back))
                }
                span.sp { @if let Some(toggle) = archived_toggle(query, archived) { (toggle) } }
            }
            @if let Some(n) = approved_hidden { (approved_banner(app, n.len(), unlisted, &back)) }
            (hidden_banner(query, listed.len() - shown.len(), note.as_deref()))
            (blocks.render())
            @if listed.is_empty() {
                p.dim {
                    @if approved_hidden.is_some_and(|hidden| !hidden.is_empty()) {
                        "No open PRs of yours but the approved ones."
                    } @else {
                        "No open PRs of yours."
                    }
                }
            }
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

/// A tab's boxes: those with PRs the tab counts as needing you, which come
/// first, and the rest.
struct Blocks {
    want: Vec<Markup>,
    rest: Vec<Markup>,
}

impl Blocks {
    /// Puts `block`, if any, after those like it.
    fn add(&mut self, block: Option<Markup>, needs_you: bool) {
        if needs_you {
            self.want.extend(block);
        } else {
            self.rest.extend(block);
        }
    }

    fn render(&self) -> Markup {
        html! { @for block in self.want.iter().chain(&self.rest) { (block) } }
    }
}

/// A tab's open groups of `kind`, those with something for you first and
/// each half newest first: each group's row, then the rows of its members the
/// filter leaves, in the group page's order. Every open group shows its row,
/// even with none of its PRs shown, so its actions stay in reach; "N of M
/// PRs" counts against the members the tab lists before the filter, and in a
/// group of your PRs the merged and closed ones too: `finished` is such a member's row, or `None` while the filter hides
/// it. `needs` is whether a member is one of those the tab counts as needing
/// you. A group with none starts folded, unless you filter: what you asked
/// for isn't to be looked for.
#[expect(
    clippy::too_many_arguments,
    reason = "one caller a list, and each part is its own"
)]
fn group_blocks<'l, 'a, P: Keyed, G>(
    groups: &GroupRows,
    kind: LabelKind,
    listed: &'l [Listing<'a, P, G>],
    shown: &[&'l Listing<'a, P, G>],
    row: impl Fn(&Listing<'a, P, G>) -> Markup,
    finished: impl Fn(&Group, &MemberRow) -> Option<Markup>,
    needs: impl Fn(&Listing<'a, P, G>) -> bool,
    query: &IndexQuery,
    app: &App,
) -> Blocks {
    let shown_by: HashMap<&PrKey, &Listing<P, G>> =
        shown.iter().map(|l| (l.pr.key(), *l)).collect();
    let listed_keys: HashSet<&PrKey> = listed.iter().map(|l| l.pr.key()).collect();
    let mut blocks = Blocks {
        want: Vec::new(),
        rest: Vec::new(),
    };
    for (group, c) in groups.of(kind) {
        let in_order = group.in_order();
        let ended = |m: &MemberRow| group.is_mine() && m.closed_as.is_some();
        let mut members = Vec::new();
        let mut for_you = false;
        for m in &in_order {
            if ended(m) {
                members.extend(finished(group, m));
            } else if let Some(l) = shown_by.get(m.member.key()) {
                members.push(row(l));
                for_you |= needs(l);
            }
        }
        let all = in_order
            .iter()
            .filter(|m| ended(m) || listed_keys.contains(m.member.key()))
            .count();
        let in_tab = groups::InTab {
            rows: &members,
            listed: all,
            folded: !for_you && !query.filter.is_active(),
        };
        let block = groups::block(app, group, c, &in_tab, groups.back());
        blocks.add(Some(block), for_you);
    }
    blocks
}

/// A listed PR, of either list.
trait Keyed {
    fn key(&self) -> &PrKey;
    fn member(&self) -> Member;
}

impl Keyed for OwedReview {
    fn key(&self) -> &PrKey {
        &self.key
    }

    fn member(&self) -> Member {
        Member::Owed(self.clone())
    }
}

impl Keyed for MyPr {
    fn key(&self) -> &PrKey {
        &self.key
    }

    fn member(&self) -> Member {
        Member::Mine(self.clone())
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

/// A row's first cell: a gold ring if its PR needs you, filled while it has
/// a review you haven't looked at yet, or a dot for such a review of one that
/// doesn't.
fn mark(needs_you: bool, overview: &Overview, key: &PrKey) -> Markup {
    let new = overview.unseen.contains(key);
    html! {
        span.n {
            @if needs_you {
                (ring(new, Some(if new {
                    "needs you: new, a review you haven't looked at yet"
                } else {
                    "needs you"
                })))
            } @else if new {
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
    let now = app.clock.now();
    let mut standing = overview.owed_facts(pr, None).standing();
    if archived_lead && pr.archived {
        standing.status = Status::Archived;
    }
    let tag = status_tag(standing.status);
    let facts = overview.facts.get(&pr.key);
    let waiting = overview
        .waiting
        .get(&pr.key)
        .map(|left| format!("queued in {}", countdown(left.as_secs())));
    let not_polled = overview.not_polled.contains(&pr.key);
    let lead_pop = LeadPop {
        key: &pr.key,
        tag: &tag,
        facts,
        status: pr.latest_status(),
        // Only the latest run's error: an older failure a later run
        // replaced doesn't need attention.
        error: pr.latest_run.as_ref().and_then(|run| run.error.as_deref()),
        no_update: pr.latest_run.as_ref().is_some_and(|run| run.no_update),
        skip: overview
            .skipped
            .get(&pr.key)
            .filter(|skip| !not_polled || rests_on_you(skip)),
        waiting: waiting.as_deref(),
        not_queued: not_queued(pr, overview).then_some(pr.author.as_str()),
        request_cleared: request_cleared(pr).filter(|_| !not_polled),
        approved: None,
        // A `.claude` warning holds it too, and is said before this.
        manual_reviews: held(pr, overview),
        claude_hold: pr.claude_hold.as_ref(),
        output: pr
            .latest_run
            .as_ref()
            .filter(|run| matches!(run.status.as_str(), "queued" | "running"))
            .filter(|run| tag.word.eq_ignore_ascii_case(&run.status))
            .map(|run| output::href(&pr.key, run.id)),
        opens_hold: folds_hold.then(|| hold::fold_id(&pr.key)),
        local: None,
        now,
    };
    let row = Row {
        key: &pr.key,
        lead: &lead_pop,
        local: html! {},
        standing: &standing,
        head: &pr.head_sha,
        state: pr.state,
        pending: pr.pending_drafts,
        facts,
        submit_review: overview.submit_review(&pr.key),
        not_polled,
        author: Some(&pr.author),
        needs_you: owed_needs_you(pr, overview),
    };
    row.cells(app, &pr.title)
}

/// Whether `skip` is by your word or your config, not by what GitHub said.
fn rests_on_you(skip: &Skip) -> bool {
    matches!(
        skip,
        Skip::Archived | Skip::Author { .. } | Skip::Title { .. }
    )
}

/// Whether `pr`'s index row folds its `.claude` warning under its lead:
/// only when the lead is the hold's chip (`Touches .claude` or `.claude
/// unchecked`), which opens it. Under any other lead the
/// warning shows open, as nothing else on the row would open it.
fn folds_hold(pr: &OwedReview, overview: &Overview) -> bool {
    let status = overview.owed_facts(pr, None).status();
    status_tag(status).tone == Tone::Safety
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
        div.ib.archived[pr.archived] data-row data-key=(pr.key) data-href=(href)
            data-status=(group.status())
            data-review-now={ (href) "/review-now" }
            data-ignore={ (href) "/ignore" }
            data-chat=[pr.chat_run.map(|_| format!("{href}#chat"))] {
            (mark(group == OwedGroup::NeedsYou, overview, &pr.key))
            (owed_cells(app, pr, overview, false, folds))
            span.a { (actions) }
            @if let Some(hold) = &pr.claude_hold {
                @if folds { (hold::folded_warning(&pr.key, hold)) } @else { (hold::warning(&pr.key, hold, held(pr, overview))) }
            }
        }
    }
}

/// What the popover of an approved PR's chip says while someone waits on your
/// answer: the ring alone would leave out whether it can merge.
fn approved_note(status: Status, state: PrState) -> Option<&'static str> {
    (status == Status::Approved { questions: true }).then(|| {
        if state.approval == Approval::Mergeable {
            "approved, and GitHub would merge it now, but someone waits on your answer"
        } else {
            "approved, but someone waits on your answer"
        }
    })
}

/// Your own PR's row cells, as the index shows them.
pub(crate) fn my_cells(app: &App, pr: &MyPr, overview: &Overview) -> Markup {
    let standing = overview.mine_facts(pr, None).standing();
    let tag = status_tag(standing.status);
    let facts = overview.facts.get(&pr.key);
    let run = facts.and_then(|f| f.latest_run.as_ref());
    let local = local::of(app, &pr.key);
    let lead_pop = LeadPop {
        key: &pr.key,
        tag: &tag,
        facts,
        status: run.map(|run| run.status.as_str()),
        error: None,
        no_update: false,
        skip: None,
        waiting: None,
        not_queued: None,
        request_cleared: None,
        approved: approved_note(standing.status, pr.state),
        manual_reviews: run.is_some_and(|run| overview.manual.holds(&run.profile, &app.me)),
        claude_hold: None,
        output: None,
        opens_hold: None,
        local: local.rows,
        now: app.clock.now(),
    };
    let row = Row {
        key: &pr.key,
        lead: &lead_pop,
        local: local.tags,
        standing: &standing,
        head: facts.map_or("", |f| f.head_sha.as_str()),
        state: pr.state,
        pending: pr.pending_drafts,
        facts,
        submit_review: overview.submit_review(&pr.key),
        not_polled: overview.not_polled.contains(&pr.key),
        author: None,
        needs_you: mine_needs_you(pr, overview),
    };
    row.cells(app, &pr.title)
}

/// The row cells of a member a refresh found merged, closed or gone: its
/// chip says `how`, and it has nothing else to say but who reviewed it.
pub(crate) fn closed_cells(
    app: &App,
    member: &Member,
    overview: &Overview,
    how: ClosedAs,
) -> Markup {
    let standing = overview.standing(member, Some(how));
    let key = member.key();
    let facts = overview.facts.get(key);
    let tag = status_tag(standing.status);
    let lead_pop = LeadPop {
        key,
        tag: &tag,
        facts,
        status: None,
        error: None,
        no_update: false,
        skip: None,
        waiting: None,
        not_queued: None,
        request_cleared: None,
        approved: None,
        manual_reviews: false,
        claude_hold: None,
        output: None,
        opens_hold: None,
        local: None,
        now: app.clock.now(),
    };
    let (title, state, author, head) = match member {
        Member::Owed(pr) => (
            &pr.title,
            pr.state,
            Some(pr.author.as_str()),
            pr.head_sha.as_str(),
        ),
        Member::Mine(pr) => (
            &pr.title,
            pr.state,
            None,
            facts.map_or("", |f| f.head_sha.as_str()),
        ),
    };
    let row = Row {
        key,
        lead: &lead_pop,
        local: html! {},
        standing: &standing,
        head,
        state,
        pending: 0,
        facts,
        submit_review: false,
        not_polled: false,
        author,
        needs_you: false,
    };
    row.cells(app, title)
}

/// `group` is `None` for an archived one, as in [`Listed`].
fn my_row(
    app: &App,
    pr: &MyPr,
    group: Option<MyGroup>,
    overview: &Overview,
    rows: &RowGroups,
    back: &str,
) -> Markup {
    let href = pr_href(&pr.key);
    html! {
        div.ib.archived[pr.archived] data-row data-key=(pr.key) data-href=(href)
            data-status=(my_status(group))
            data-review-now={ (href) "/review-now" }
            data-chat=[pr.chat_run.map(|_| format!("{href}#chat"))] {
            (mark(group == Some(MyGroup::NeedsYou), overview, &pr.key))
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
    };
    query.filter.matches(&values).then(|| {
        html! {
            div.ib data-row data-key=(key) data-href=(pr_href(key)) {
                (mark(false, overview, key))
                (closed_cells(app, &member.member, overview, how))
                span.a { (rows.group_menu(app, key, LabelKind::Mine, &query.href())) }
            }
        }
    })
}

/// A row's cells: the lead, the status (reviewed by, and what the PR asks
/// of you or waits on), and the PR (its title, and under it its ref and
/// author). Each fact is in one of them.
struct Row<'a> {
    key: &'a PrKey,
    lead: &'a LeadPop<'a>,
    /// The tags of your local copies.
    local: Markup,
    standing: &'a Standing,
    head: &'a str,
    state: PrState,
    pending: u32,
    facts: Option<&'a RowFacts>,
    /// [`Overview::submit_review`].
    submit_review: bool,
    /// [`Overview::not_polled`]'s.
    not_polled: bool,
    /// Someone else's PR's author; `None` for yours.
    author: Option<&'a str>,
    /// Whether it's counted among those that need you, which makes its title
    /// bold; the index's rows have the gold ring too.
    needs_you: bool,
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
            settled: self.finished() || self.not_polled,
        };
        html! {
            span.x {
                (self.lead.render())
                (modifier_tags(self.standing))
                @if self.optional_ci_failing() { (optional_failing(self.key, "ci failing")) }
                (self.local)
            }
            span.t.wants[self.needs_you] { a href=(href) title=(title) { (title) } }
            span.m {
                (pr_ref(self.key))
                @if let Some(author) = self.author { " · " (app.author(author)) }
            }
            span.y {
                (reviewed_by.render())
                span.needs { @for signal in self.needs() { (signal) } }
            }
        }
    }

    /// Merged, closed or gone: nothing polls it any more, so what's stored of
    /// its approval, checks and comments is as it last was, and the row
    /// leaves it out.
    fn finished(&self) -> bool {
        matches!(self.standing.status, Status::Ended(_))
    }

    /// Whether only optional checks fail, as far as GitHub still says.
    fn optional_ci_failing(&self) -> bool {
        !self.finished() && !self.not_polled && self.facts.is_some_and(|f| f.merge.optional_failing)
    }

    /// What the PR asks of you, or waits on, that the tags beside its status
    /// don't say.
    fn needs(&self) -> Vec<Markup> {
        if self.finished() {
            return Vec::new();
        }
        let status = self.standing.status;
        let decided = self.facts.and_then(|f| f.decided.as_ref());
        let mut out = Vec::new();
        if self.pending > 0 && !matches!(status, Status::Drafts(_)) {
            out.push(html! { span.cnt { (drafts(self.pending)) } });
        }
        let unanswered = self.state.unanswered;
        let said = matches!(status, Status::Answer(_))
            || self
                .standing
                .modifiers
                .iter()
                .any(|m| matches!(m, Modifier::Answer(_)));
        if unanswered > 0 && !self.not_polled && !said {
            out.push(html! { span.sig.you title=(TO_ANSWER) { (to_answer(unanswered)) } });
        }
        let to_post = decided.map_or(0, |d| d.accepted);
        if to_post > 0 && !matches!(status, Status::ToPost(_)) {
            out.push(html! { span.sig.post { (to_post) " to post" } });
        }
        if self.submit_review && status != Status::SubmitReview {
            out.push(html! { span.sig.post { "submit review" } });
        }
        // The rest is as GitHub last said.
        if self.not_polled {
            return out;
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
        if let Some(merge) = self.facts.map(|f| f.merge) {
            // Someone else's PR says only that its checks fail. What else an
            // approval of yours waits for shows while the chip says something
            // more pressing.
            let block = approved_block(self.state, Some(merge)).filter(|_| self.author.is_none());
            for (word, class, shows) in [
                (
                    "ci failing",
                    "cifail",
                    (merge.ci == Checks::Failing || block == Some(Block::CiFailing))
                        && status != Status::CiFailing,
                ),
                (
                    "ci pending",
                    "cipend",
                    block == Some(Block::CiPending) && status != Status::CiPending,
                ),
                (
                    "behind",
                    "cipend",
                    block == Some(Block::Behind) && status != Status::Behind,
                ),
            ] {
                if shows {
                    out.push(html! { span.sig.(class) { (word) } });
                }
            }
        }
        out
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
            OwedGroup::Skipped,
        ] {
            match group {
                OwedGroup::NeedsYou
                | OwedGroup::Held
                | OwedGroup::InFlight
                | OwedGroup::NotQueued
                | OwedGroup::Quiet
                | OwedGroup::Skipped => {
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
