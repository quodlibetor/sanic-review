//! Turning GitHub state into stored snapshots and detected triggers.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    future::Future,
    sync::Arc,
    time::Duration,
};

use sanic_core::pr::TeamRef;

use color_eyre::eyre::eyre;
use sanic_core::{
    authors::TeamMembers,
    clock::{Clock, SystemClock, rfc3339, window_start},
    config::Config,
    manual::ManualReviews,
    pr::{BodyFetch, ClosedAs, HunkFetch, PrKey, PrSnapshot, RequestedReviewer, is_login},
    trigger::{Trigger, detect},
};
use sanic_github::{
    ApiError, Client, CommentBodies, Halt, MAX_BODIES, MAX_BRIEFS, MAX_SUMMARIES, NotificationPoll,
    PrAsk, PrFetch,
};
use sanic_store::{BodyAnswer, BodyWait, HunkAnswer, List, Pinned, RetryAfter, Store};

const LAST_MODIFIED_KEY: &str = "notifications.last_modified";
const REVIEW_REQUESTED: &str = "review-requested:@me";
const INVOLVES: &str = "involves:@me";

/// Search `qualifiers`, limited to PRs updated from the day of `since` on
/// when there's a window. GitHub's `updated:` works in whole days, so a
/// refresh checks the exact time.
#[must_use]
pub fn recent(qualifiers: &str, since: Option<&str>) -> String {
    match since.and_then(|s| s.get(..10)) {
        Some(day) => format!("{qualifiers} updated:>={day}"),
        None => qualifiers.to_owned(),
    }
}

/// The longest search GitHub takes.
const MAX_SEARCH: usize = 256;

/// Whether a PR search for `qualifiers` fits in GitHub's longest.
#[must_use]
pub fn fits(qualifiers: &str) -> bool {
    qualifiers.len() + "is:open is:pr ".len() <= MAX_SEARCH
}

/// Searches for `qualifiers` kept to watched repos by `scope`, split so
/// each fits in GitHub's longest search. Each of `scope`'s qualifiers is
/// in one search, and they name disjoint repos, so counts of the searches
/// add up to the count over the whole scope. An empty scope is one search
/// of `qualifiers` alone.
#[must_use]
pub fn chunked(qualifiers: &str, scope: &[String]) -> Vec<String> {
    // With the `is:open is:pr ` a PR search adds.
    let room = MAX_SEARCH - "is:open is:pr ".len();
    let mut searches: Vec<String> = Vec::new();
    for qualifier in scope {
        match searches.last_mut() {
            Some(q) if q.len() + 1 + qualifier.len() <= room => {
                q.push(' ');
                q.push_str(qualifier);
            }
            // A qualifier too long to share a search goes alone.
            _ => searches.push(format!("{qualifiers} {qualifier}")),
        }
    }
    if searches.is_empty() {
        searches.push(qualifiers.to_owned());
    }
    searches
}

/// Searches for `qualifiers` kept to watched repos by `scope` and to PRs
/// by `authors`, split so each fits in GitHub's longest search. Each search
/// carries one group of `scope`'s qualifiers and one of `authors`', which
/// GitHub ORs within a group and ANDs between them. Both are split into
/// disjoint groups and every pair of groups is searched, so each PR's repo
/// and author meet in exactly one search and counts add up. A qualifier too
/// long to share goes alone.
#[must_use]
pub fn chunked_authors(qualifiers: &str, scope: &[String], authors: &[String]) -> Vec<String> {
    fn groups(terms: &[String], budget: usize) -> Vec<Vec<&str>> {
        let mut groups: Vec<(usize, Vec<&str>)> = Vec::new();
        for term in terms {
            match groups.last_mut() {
                Some((len, group)) if *len + 1 + term.len() <= budget => {
                    *len += 1 + term.len();
                    group.push(term);
                }
                _ => groups.push((term.len(), vec![term])),
            }
        }
        groups.into_iter().map(|(_, group)| group).collect()
    }
    let authors: Vec<String> = authors.iter().map(|a| format!("author:{a}")).collect();
    // With the `is:open is:pr ` a PR search adds, `qualifiers` and the two
    // spaces around the groups.
    let room = (MAX_SEARCH - "is:open is:pr ".len()).saturating_sub(qualifiers.len() + 2);
    let scopes = groups(scope, room / 2);
    let widest = scopes.iter().map(|g| g.join(" ").len()).max().unwrap_or(0);
    let by = groups(&authors, room.saturating_sub(widest));
    scopes
        .iter()
        .flat_map(|scope| by.iter().map(move |by| (scope, by)))
        .map(|(scope, by)| format!("{qualifiers} {} {}", scope.join(" "), by.join(" ")))
        .collect()
}

/// The GitHub reads the poller needs; a trait so tests can fake GitHub.
pub trait GithubApi {
    fn notifications(
        &self,
        if_modified_since: Option<&str>,
    ) -> impl Future<Output = Result<NotificationPoll, ApiError>>;
    fn search_prs(&self, qualifiers: &str) -> impl Future<Output = Result<Vec<PrKey>, ApiError>>;
    fn count_prs(&self, qualifiers: &str) -> impl Future<Output = Result<u32, ApiError>>;
    fn my_teams(&self) -> impl Future<Output = Result<Vec<TeamRef>, ApiError>>;
    fn team_members(
        &self,
        team: &TeamRef,
    ) -> impl Future<Output = Result<Option<Vec<String>>, ApiError>>;
    /// Each of `asks`' summaries (at most [`MAX_SUMMARIES`]) in one
    /// request, in order, each PR standing or failing by itself: without
    /// comment bodies or hunks, with each comment's last edit time. An
    /// error for the whole request is one GitHub's answer can't be told
    /// apart PR by PR in.
    fn summaries(
        &self,
        asks: &[PrAsk],
        me: &str,
    ) -> impl Future<Output = Result<Vec<Result<PrFetch, ApiError>>, ApiError>>;
    /// Each of `keys`' briefs (at most [`MAX_BRIEFS`]) in one request, in
    /// order: how it stands, without files, comments or reactions.
    fn pr_briefs(
        &self,
        keys: &[PrKey],
        me: &str,
    ) -> impl Future<Output = Result<Vec<PrFetch>, ApiError>>;
    /// The paths `key` changes.
    fn pr_files(&self, key: &PrKey) -> impl Future<Output = Result<Vec<String>, ApiError>>;
    /// The bodies of comments `ids` and the hunks of the threads of
    /// comments `starts` (at most [`sanic_github::MAX_BODIES`] of each),
    /// from any PRs, in one request, each id answered by itself.
    fn comment_bodies(
        &self,
        ids: &[String],
        starts: &[String],
    ) -> impl Future<Output = Result<CommentBodies, ApiError>>;
}

impl GithubApi for Client {
    fn notifications(
        &self,
        if_modified_since: Option<&str>,
    ) -> impl Future<Output = Result<NotificationPoll, ApiError>> {
        Client::notifications(self, if_modified_since)
    }

    fn search_prs(&self, qualifiers: &str) -> impl Future<Output = Result<Vec<PrKey>, ApiError>> {
        Client::search_prs(self, qualifiers)
    }

    fn count_prs(&self, qualifiers: &str) -> impl Future<Output = Result<u32, ApiError>> {
        Client::count_prs(self, qualifiers)
    }

    fn my_teams(&self) -> impl Future<Output = Result<Vec<TeamRef>, ApiError>> {
        Client::my_teams(self)
    }

    fn team_members(
        &self,
        team: &TeamRef,
    ) -> impl Future<Output = Result<Option<Vec<String>>, ApiError>> {
        Client::team_members(self, team)
    }

    fn summaries(
        &self,
        asks: &[PrAsk],
        me: &str,
    ) -> impl Future<Output = Result<Vec<Result<PrFetch, ApiError>>, ApiError>> {
        Client::summaries(self, asks, me)
    }

    fn pr_briefs(
        &self,
        keys: &[PrKey],
        me: &str,
    ) -> impl Future<Output = Result<Vec<PrFetch>, ApiError>> {
        Client::pr_briefs(self, keys, me)
    }

    fn pr_files(&self, key: &PrKey) -> impl Future<Output = Result<Vec<String>, ApiError>> {
        Client::pr_files(self, key)
    }

    fn comment_bodies(
        &self,
        ids: &[String],
        starts: &[String],
    ) -> impl Future<Output = Result<CommentBodies, ApiError>> {
        Client::comment_bodies(self, ids, starts)
    }
}

/// What a reconcile found, in watched repos.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// PRs that request your review.
    pub requested: Vec<PrKey>,
    /// The other PRs that involve you.
    pub involved: Vec<PrKey>,
    /// PRs with a request to you on record that no search found: a
    /// teammate's review cleared it, or a refresh is to say what became of
    /// it. See [`Store::unsettled_requests`].
    pub unsettled: Vec<PrKey>,
    /// The rest: open, ready PRs by authors `auto_review_authors` lets
    /// through, requested or not, and those found before whose author it
    /// can't say of now, for a refresh to say what became of them.
    pub listed: Vec<PrKey>,
}

/// How soon a queued PR is refreshed: earlier variants first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    /// The dashboard asked for it, having just posted to it.
    Asked,
    /// A reconcile found it requesting your review.
    Requested,
    /// A reconcile found it involving you.
    Involved,
    /// Only a notification pointed at it.
    Notified,
}

/// PRs waiting to be refreshed, most urgent first and each once. A PR
/// queued again keeps its more urgent priority.
#[derive(Debug, Default)]
pub struct RefreshQueue {
    order: BTreeSet<(Priority, PrKey)>,
    queued: HashMap<PrKey, Priority>,
}

impl RefreshQueue {
    pub fn push(&mut self, key: PrKey, priority: Priority) {
        match self.queued.get(&key) {
            Some(&queued) if queued <= priority => return,
            Some(&queued) => {
                self.order.remove(&(queued, key.clone()));
            }
            None => {}
        }
        self.order.insert((priority, key.clone()));
        self.queued.insert(key, priority);
    }

    pub fn extend(&mut self, keys: impl IntoIterator<Item = PrKey>, priority: Priority) {
        for key in keys {
            self.push(key, priority);
        }
    }

    pub fn pop(&mut self) -> Option<(PrKey, Priority)> {
        let (priority, key) = self.order.pop_first()?;
        self.queued.remove(&key);
        Some((key, priority))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

/// How far through its queue a refresh batch is, for the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

/// A refreshed PR that matched the config.
#[derive(Debug)]
pub struct Refreshed {
    /// Its summary: no comment has a body.
    pub snapshot: PrSnapshot,
    pub profile: String,
    pub triggers: Vec<Trigger>,
}

/// What fetching a PR added by URL came to.
#[derive(Debug)]
pub enum Fetched {
    /// It's stored, and pinned unless it's your own.
    Stored(Box<Refreshed>),
    /// Closed, merged, gone, or not visible to the token. Nothing is stored.
    NotOpen,
    /// No profile covers it. Nothing is stored.
    NoProfile,
    /// The pin cap is reached. Nothing is stored.
    Full,
    /// GitHub rate limits the token for this long.
    RateLimited(Duration),
}

/// A batch of comment bodies, each with the version asked for, and of
/// comments whose threads' hunks are asked for, as
/// [`GithubApi::comment_bodies`] takes them.
type DetailChunk = (Vec<(String, String)>, Vec<String>);

/// A PR as fetched for intake, in whatever state GitHub has it.
#[derive(Debug)]
pub(crate) enum Peeked {
    Open(Box<PrSnapshot>),
    /// Merged or closed; the snapshot has no files.
    Closed {
        how: ClosedAs,
        snapshot: Box<PrSnapshot>,
    },
    /// Gone, or not visible to the token.
    Gone,
}

/// Adds what `config` says to `snapshot`: whether a team's request is
/// yours, as a member of one of `teams`, and when you were asked.
pub(crate) fn fill_requests(
    config: &Config,
    teams: &HashSet<TeamRef>,
    me: &str,
    snapshot: &mut PrSnapshot,
) {
    let filter = &config.review_requests.teams;
    snapshot.review_requested |= snapshot
        .requested_teams
        .iter()
        .any(|t| teams.contains(t) && filter.allows(t));
    snapshot.asked_at = snapshot.asked_at(me, |t| teams.contains(t) && filter.allows(t));
}

/// The profile covering `snapshot`: for a merged or closed PR (`closed`),
/// whose files aren't known, by its repo alone.
pub(crate) fn profile_for(config: &Config, snapshot: &PrSnapshot, closed: bool) -> Option<String> {
    let matched = if closed {
        config.match_repo(&snapshot.key.repo)
    } else {
        let files = snapshot.files.as_deref().unwrap_or_default();
        config.match_pr(&snapshot.key.repo, files)
    };
    matched.map(|m| m.profile.name.clone())
}

/// Adds `one` to `fetched`, noting in `halted` the first halt it meets.
fn answer(
    fetched: &mut Vec<Result<PrFetch, ApiError>>,
    halted: &mut Option<Halt>,
    one: Result<PrFetch, ApiError>,
) {
    if let Err(err) = &one {
        *halted = halted.or(err.halt());
    }
    fetched.push(one);
}

/// `keys`' briefs from `github`, [`MAX_BRIEFS`] to a request, in order.
pub(crate) async fn read_briefs<G: GithubApi>(
    github: &G,
    keys: &[PrKey],
    me: &str,
) -> Result<Vec<PrFetch>, ApiError> {
    let mut briefs = Vec::with_capacity(keys.len());
    for chunk in keys.chunks(MAX_BRIEFS) {
        briefs.extend(github.pr_briefs(chunk, me).await?);
    }
    Ok(briefs)
}

/// GitHub's summary of each of `keys`, in order, [`MAX_SUMMARIES`] to
/// a request. A request whose answer can't be
/// told apart PR by PR (an error naming none of them, such as GitHub's
/// timeout) is asked again one PR at a time, so it costs no PR more
/// than its own failure would alone. Once a rate limit or a rejected
/// token stops one PR, every later PR that still needed GitHub fails
/// with it and nothing more is sent; a merged, closed or gone one the
/// same answer already settled stands. Writes nothing.
pub(crate) async fn read_summaries<G: GithubApi>(
    github: &G,
    config: &Config,
    me: &str,
    keys: &[PrKey],
) -> Vec<Result<PrFetch, ApiError>> {
    let asks: Vec<PrAsk> = keys
        .iter()
        .map(|key| PrAsk {
            key: key.clone(),
            with_files: config.needs_files(&key.repo),
        })
        .collect();
    let mut fetched: Vec<Result<PrFetch, ApiError>> = Vec::with_capacity(keys.len());
    let mut halted: Option<Halt> = None;
    for chunk in asks.chunks(MAX_SUMMARIES) {
        match github.summaries(chunk, me).await {
            // Answers can only be matched to PRs one for one; any
            // other count fails every PR asked, so none is credited
            // with another's answer.
            Ok(answers) if answers.len() != chunk.len() => {
                for ask in chunk {
                    let wrong = eyre!(
                        "GitHub answered {} PRs for the {} asked for with PR {}",
                        answers.len(),
                        chunk.len(),
                        ask.key.url()
                    );
                    answer(&mut fetched, &mut halted, Err(wrong.into()));
                }
            }
            Ok(answers) => {
                for one in answers {
                    answer(&mut fetched, &mut halted, one);
                }
            }
            Err(err) if err.halt().is_none() && chunk.len() > 1 => {
                tracing::info!(
                    "reading {} PRs at once failed, reading them one at a time: {err}",
                    chunk.len()
                );
                for ask in chunk {
                    let one = match halted {
                        Some(halt) => Err(halt.into()),
                        None => read_one(github, me, ask).await,
                    };
                    answer(&mut fetched, &mut halted, one);
                }
            }
            Err(err) => answer(&mut fetched, &mut halted, Err(err)),
        }
        // A halt stops the rest of its chunk, and every chunk after it.
        if let Some(halt) = halted {
            fetched.resize_with(fetched.len().max(keys.len()), || Err(halt.into()));
            break;
        }
    }
    fetched
}

/// [`read_summaries`] for `ask` alone.
async fn read_one<G: GithubApi>(github: &G, me: &str, ask: &PrAsk) -> Result<PrFetch, ApiError> {
    github
        .summaries(std::slice::from_ref(ask), me)
        .await?
        .pop()
        .ok_or_else(|| eyre!("GitHub left PR {} out of its answer", ask.key.url()))?
}

/// Where the recency window starts as of `clock`, for `store` and
/// `config`: the window picked on the dashboard, else the config's.
pub(crate) fn window_start_in(
    store: &Store,
    config: &Config,
    clock: &dyn Clock,
) -> color_eyre::eyre::Result<Option<String>> {
    let days = match store.window_choice()? {
        Some(choice) => choice.days(),
        None => config.poll.updated_within_days,
    };
    Ok(window_start(clock.now(), days))
}

/// The setting that names a team whose members are looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Naming {
    AutoReview,
    Preferred,
}

impl Naming {
    /// Its key, and what comes of a team with no members to be seen.
    fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::AutoReview => ("auto_review_authors", "it lets nobody through"),
            Self::Preferred => ("preferred_authors", "it makes nobody preferred"),
        }
    }
}

/// Whether discovery leaves `author` out whatever the lists say: `me`,
/// `github.ignore_authors`, and what `review_requests.authors` excludes.
fn leaves_out(config: &Config, me: &str, author: &str) -> bool {
    is_login(author, me)
        || config
            .github
            .ignore_authors
            .iter()
            .any(|ignored| is_login(author, ignored))
        || !matches!(
            config.review_requests.authors.last_match(author),
            Some((true, _))
        )
}

/// [`Poller::listed_author`] for `config` and `me`.
fn listed_author(
    config: &Config,
    me: &str,
    manual: &ManualReviews,
    profile: &str,
    author: &str,
) -> Option<bool> {
    if leaves_out(config, me, author) {
        return Some(false);
    }
    manual.listed_author(profile, author)
}

/// Unmarks the PRs in `store` whose author `auto_review_authors` no longer
/// lets through, and supersedes their queued automatic reviews that
/// nothing else asks for, as a hold is judged live. A team whose members
/// `manual` doesn't have leaves its PRs as they are.
pub(crate) fn unlist_authors(
    store: &mut Store,
    config: &Config,
    me: &str,
    manual: &ManualReviews,
) -> color_eyre::eyre::Result<()> {
    let unlisted = store.unlist_authors(me, |profile, author| {
        listed_author(config, me, manual, profile, author)
    })?;
    let mut dropped = 0;
    for (key, author, superseded) in &unlisted {
        if *superseded > 0 {
            dropped += superseded;
            tracing::info!(
                url = %key.url(),
                "queued review superseded: auto_review_authors no longer lets {author} \
                 through for the profile the PR was last polled under"
            );
        }
    }
    if dropped > 0 {
        tracing::info!(
            "dropped {dropped} queued reviews: auto_review_authors no longer lets their \
             authors through for the profiles they were last polled under"
        );
    }
    Ok(())
}

pub struct Poller<G> {
    github: G,
    store: Store,
    config: Arc<Config>,
    me: String,
    /// Your teams, refreshed on each reconcile. A team review request counts
    /// as yours only if you're in the team and the config's filter allows it.
    teams: HashSet<TeamRef>,
    /// `teams` were listed at some time for `me`, by this process or one
    /// before it: none then means you're in none.
    teams_known: bool,
    /// No sync has run under this config yet. The first asks about PRs
    /// that later ones don't: see [`Store::unsettled_requests`].
    new_config: bool,
    /// The members of the teams `auto_review_authors` names, refreshed on
    /// each reconcile while any list names a team.
    members: Arc<TeamMembers>,
    /// The members of the teams `preferred_authors` names, refreshed on
    /// each reconcile, and kept in the store
    /// for the next start. Apart from `members`, which never are, so they
    /// can't let anybody through.
    preferred_members: Arc<TeamMembers>,
    /// Teams last found missing or invisible, with the setting that names
    /// them, so that's said once.
    missing: HashSet<(Naming, TeamRef)>,
    /// Dates `poll.updated_within_days`.
    clock: Arc<dyn Clock>,
}

impl<G: GithubApi> Poller<G> {
    pub fn new(github: G, store: Store, config: impl Into<Arc<Config>>, me: String) -> Self {
        // Before anything is refreshed: with none, a refresh would forget
        // each team request a teammate's review cleared, and with it why
        // the PR is polled at all.
        let teams = store.teams(&me).unwrap_or_else(|err| {
            tracing::warn!("reading your teams as last listed failed: {err:?}");
            None
        });
        Self {
            github,
            store,
            config: config.into(),
            me,
            teams_known: teams.is_some(),
            teams: teams.into_iter().flatten().collect(),
            new_config: true,
            members: Arc::default(),
            preferred_members: Arc::default(),
            missing: HashSet::new(),
            clock: Arc::new(SystemClock),
        }
    }

    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// With the preferred teams' members as an earlier `serve` last fetched
    /// them, which stand until a lookup answers.
    #[must_use]
    pub fn with_preferred_members(mut self, members: Arc<TeamMembers>) -> Self {
        self.preferred_members = members;
        self
    }

    /// The recency window in days: the one picked on the dashboard, else
    /// `poll.updated_within_days`. `None` for no limit.
    pub fn window(&self) -> color_eyre::eyre::Result<Option<u32>> {
        Ok(match self.store.window_choice()? {
            Some(choice) => choice.days(),
            None => self.config.poll.updated_within_days,
        })
    }

    /// Where the recency window starts, as GitHub writes times.
    pub fn window_start(&self) -> color_eyre::eyre::Result<Option<String>> {
        Ok(window_start(self.clock.now(), self.window()?))
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    /// The members of the teams `auto_review_authors` names, as last
    /// fetched.
    pub fn members(&self) -> Arc<TeamMembers> {
        Arc::clone(&self.members)
    }

    /// The members of the teams `preferred_authors` names, as last fetched,
    /// by this process or one before it.
    pub fn preferred_members(&self) -> Arc<TeamMembers> {
        Arc::clone(&self.preferred_members)
    }

    /// The GitHub login everything is judged relative to.
    pub fn me(&self) -> &str {
        &self.me
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The config, shared with whatever reads it off the poller.
    pub fn config_arc(&self) -> Arc<Config> {
        Arc::clone(&self.config)
    }

    /// Your teams as last listed.
    pub(crate) fn teams(&self) -> &HashSet<TeamRef> {
        &self.teams
    }

    pub fn set_config(&mut self, config: impl Into<Arc<Config>>) {
        self.config = config.into();
        self.new_config = true;
    }

    /// Fetches the members of the teams `auto_review_authors` names, while
    /// any list names one: they say whose PRs are let through and found.
    async fn refresh_members(&mut self) -> Result<(), ApiError> {
        let manual = self.config.manual_reviews();
        if !manual.names_teams() {
            if !self.members.is_empty() {
                self.members = Arc::default();
            }
            return Ok(());
        }
        let known = Arc::clone(&self.members);
        let members = self
            .team_members(Naming::AutoReview, manual.teams(), &known)
            .await?;
        if *self.members != members {
            self.members = Arc::new(members);
        }
        Ok(())
    }

    /// Fetches the members of the teams `preferred_authors` names, but those
    /// that the last [`Self::extras`] fetched for `auto_review_authors`, and
    /// records them unless the store has them already. Not among the extras,
    /// which a sync waits for: these are only for display.
    pub async fn refresh_preferred(&mut self) -> Result<(), ApiError> {
        let mut teams = self.config.review_requests.preferred_authors.teams.clone();
        teams.sort();
        teams.dedup();
        let (shared, own): (Vec<_>, Vec<_>) = teams
            .into_iter()
            .partition(|team| self.members.contains_key(team));
        let known = Arc::clone(&self.preferred_members);
        let mut members = self.team_members(Naming::Preferred, own, &known).await?;
        for team in shared {
            if let Some(logins) = self.members.get(&team) {
                members.insert(team, logins.clone());
            }
        }
        // Against the store rather than the last known, so a write that
        // failed is tried again though nothing has changed since.
        let recorded = self
            .store
            .preferred_members()
            .is_ok_and(|recorded| recorded == members);
        if !recorded && let Err(err) = self.store.set_preferred_members(&members) {
            tracing::warn!(
                "recording the preferred teams' members for the next start failed: {err:?}"
            );
        }
        if *self.preferred_members != members {
            self.preferred_members = Arc::new(members);
        }
        Ok(())
    }

    /// The members of `teams`, which the setting `naming` names. A team
    /// that's gone or can't be seen has nobody, which is known: it's recorded
    /// with no members. One whose lookup fails keeps its members in `known`,
    /// or is left out.
    async fn team_members(
        &mut self,
        naming: Naming,
        teams: Vec<TeamRef>,
        known: &TeamMembers,
    ) -> Result<TeamMembers, ApiError> {
        let mut members = TeamMembers::new();
        for team in teams {
            match self.github.team_members(&team).await {
                Ok(Some(logins)) => {
                    self.missing.remove(&(naming, team.clone()));
                    members.insert(team, logins.into_iter().collect());
                }
                Ok(None) => {
                    members.insert(team.clone(), HashSet::new());
                    if self.missing.insert((naming, team.clone())) {
                        let (setting, so) = naming.words();
                        tracing::warn!(
                            %team,
                            "`{setting}` names a team that doesn't exist or the token \
                             can't see (it needs `read:org`); {so}"
                        );
                    }
                }
                Err(ApiError::Other(report)) => {
                    tracing::warn!(
                        %team,
                        "listing the team's members failed; using the last known: {report:?}"
                    );
                    if let Some(known) = known.get(&team) {
                        members.insert(team, known.clone());
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Ok(members)
    }

    /// The extras a sync leaves out, on their own deadline: your teams,
    /// the members of the teams `auto_review_authors` names, and each list's
    /// count of PRs the recency window leaves out.
    pub async fn extras(&mut self) -> Result<(), ApiError> {
        // Without teams, team requests just stop counting; discovery still
        // works, so a lookup failure shouldn't stop the rest.
        match self.github.my_teams().await {
            Ok(teams) => {
                self.teams = teams.into_iter().collect();
                self.teams_known = true;
                self.store.set_teams(&self.me, &self.teams)?;
            }
            Err(ApiError::Other(report)) => tracing::warn!(
                "listing your teams failed; team review requests use the last known teams \
                 (the token needs `read:org`): {report:?}"
            ),
            Err(err) => return Err(err),
        }
        self.refresh_members().await?;
        let manual = self.manual_reviews();
        unlist_authors(&mut self.store, &self.config, &self.me, &manual)?;
        let window = self.window()?;
        let since = window_start(self.clock.now(), window);
        if let (Some(days), Some(day)) = (window, since.as_deref().and_then(|s| s.get(..10))) {
            self.count_hidden(days, day).await?;
        }
        Ok(())
    }

    /// Open PRs that request your review, involve you or are ready and by an
    /// author `auto_review_authors` lets through, and those whose request
    /// went without a search finding them, in watched repos, marking tracked
    /// PRs missing from the result as no longer open. One found before for its
    /// author stays while `auto_review_authors` can't say whether it still
    /// lets them through, as nothing searched for it.
    pub async fn sync(&mut self) -> Result<Reconciled, ApiError> {
        let since = self.window_start()?;
        let requested = self
            .github
            .search_prs(&recent(REVIEW_REQUESTED, since.as_deref()))
            .await?;
        let involved = self
            .github
            .search_prs(&recent(INVOLVES, since.as_deref()))
            .await?;
        let mut listed = self.search_listed(since.as_deref()).await?;
        listed.extend(self.undecided_listed(since.as_deref())?);
        let watched = |keys: Vec<PrKey>| -> BTreeSet<PrKey> {
            keys.into_iter()
                .filter(|k| self.config.watches(&k.repo))
                .collect()
        };
        let requested = watched(requested);
        let involved: BTreeSet<PrKey> = &watched(involved) - &requested;
        let listed: BTreeSet<PrKey> = &(&watched(listed) - &requested) - &involved;
        let mut found = &(&requested | &involved) | &listed;
        // Some are asked about only once for each config.
        let on_record =
            self.store
                .unsettled_requests(&self.me, since.as_deref(), self.new_config)?;
        let unsettled = &watched(on_record) - &found;
        found.extend(unsettled.iter().cloned());
        self.store.keep_open(&Vec::from_iter(found))?;
        self.new_config = false;
        Ok(Reconciled {
            requested: requested.into_iter().collect(),
            involved: involved.into_iter().collect(),
            unsettled: unsettled.into_iter().collect(),
            listed: listed.into_iter().collect(),
        })
    }

    /// `auto_review_authors` as the poller last knew its teams.
    fn manual_reviews(&self) -> ManualReviews {
        self.config
            .manual_reviews()
            .with_members(Arc::clone(&self.members))
    }

    /// Whether `auto_review_authors` makes the PR of `author` matched to
    /// `profile` one to review unasked, per [`ManualReviews::listed_author`];
    /// `None` while a team's members are unknown.
    fn listed_author(&self, manual: &ManualReviews, profile: &str, author: &str) -> Option<bool> {
        listed_author(&self.config, &self.me, manual, profile, author)
    }

    /// Open, ready PRs by authors `auto_review_authors` lets through, in the
    /// repos a profile watches: the runner's authors over the whole watched
    /// scope, each profile's own over that profile's alone. No authors, or
    /// no scope to keep a search to, sends nothing.
    async fn search_listed(&self, since: Option<&str>) -> Result<Vec<PrKey>, ApiError> {
        let manual = self.manual_reviews();
        let wanted = |authors: BTreeSet<String>| -> Vec<String> {
            authors
                .into_iter()
                .filter(|author| !leaves_out(&self.config, &self.me, author))
                .collect()
        };
        let mut plans = vec![(self.config.search_scope(), wanted(manual.runner_authors()))];
        for profile in &self.config.profiles {
            plans.push((
                self.config.profile_search_scope(&profile.name),
                wanted(manual.profile_authors(&profile.name)),
            ));
        }
        let prefix = recent("draft:false", since);
        let mut found = Vec::new();
        for (scope, authors) in plans {
            if scope.is_empty() || authors.is_empty() {
                continue;
            }
            for q in chunked_authors(&prefix, &scope, &authors) {
                found.extend(self.github.search_prs(&q).await?);
            }
        }
        Ok(found)
    }

    /// The PRs found before for their author that `auto_review_authors`
    /// can't say of now, as while a team's members are unknown: no search
    /// needs find them, though they may well be open.
    fn undecided_listed(&self, since: Option<&str>) -> color_eyre::eyre::Result<Vec<PrKey>> {
        let manual = self.manual_reviews();
        let listed = self.store.listed_prs(&self.me, since)?;
        Ok(listed
            .into_iter()
            .filter(|(_, profile, author)| self.listed_author(&manual, profile, author).is_none())
            .map(|(key, ..)| key)
            .collect())
    }

    /// A sync, the extras and the preferred teams, as the poller's first
    /// cycle runs them all.
    #[cfg(test)]
    pub async fn reconcile(&mut self) -> Result<Reconciled, ApiError> {
        let found = self.sync().await?;
        self.extras().await?;
        self.refresh_preferred().await?;
        Ok(found)
    }

    /// Counts each list's open PRs quiet since before `day`, which the
    /// window of `days` leaves out, for the dashboard to say so: a search
    /// per [`chunked`] part of the watched scope, added up. Only review
    /// requests count as owed here, and the count can't apply the team
    /// filter or path globs; a list whose count fails is logged and left
    /// as it was. Only a rejected token fails the reconcile: the PRs it
    /// found still get refreshed when a count is rate limited.
    async fn count_hidden(&mut self, days: u32, day: &str) -> Result<(), ApiError> {
        let scope = self.config.search_scope();
        'lists: for (list, qualifiers) in [
            (List::Owed, "review-requested:@me -author:@me"),
            (List::Mine, "author:@me"),
        ] {
            let mut total = 0;
            for q in chunked(&format!("{qualifiers} updated:<{day}"), &scope) {
                match self.github.count_prs(&q).await {
                    Ok(count) => total += count,
                    Err(ApiError::Other(report)) => {
                        tracing::warn!("counting PRs older than the window failed: {report:?}");
                        continue 'lists;
                    }
                    Err(ApiError::RateLimited { .. }) => {
                        tracing::warn!("counting PRs older than the window was rate limited");
                        break 'lists;
                    }
                    Err(err @ ApiError::Unauthorized) => return Err(err),
                }
            }
            self.store.set_hidden(list, days, total)?;
        }
        Ok(())
    }

    /// PRs in watched repos with notifications since the last poll, and
    /// GitHub's requested poll interval. Notifications last updated before
    /// `poll.updated_within_days`, or before their PR was found closed, are
    /// dropped without fetching it: on a first poll that can be most of
    /// them.
    pub async fn poll_notifications(&mut self) -> Result<(Vec<PrKey>, Option<Duration>), ApiError> {
        let since = self.store.poll_state(LAST_MODIFIED_KEY)?;
        match self.github.notifications(since.as_deref()).await? {
            NotificationPoll::NotModified { poll_interval } => Ok((Vec::new(), poll_interval)),
            NotificationPoll::Changed {
                notifications,
                last_modified,
                poll_interval,
            } => {
                if let Some(last_modified) = last_modified {
                    self.store
                        .set_poll_state(LAST_MODIFIED_KEY, &last_modified)?;
                }
                let since = self.window_start()?;
                let mut keys = Vec::new();
                for n in notifications {
                    let Some(key) = n.pr else { continue };
                    // A pinned PR is polled whatever its age.
                    let too_old = since.as_deref().is_some_and(|s| n.updated_at.as_str() < s)
                        && !self.store.is_pinned(&key)?;
                    if too_old || !self.config.watches(&key.repo) {
                        continue;
                    }
                    // Found closed after this notification's last update:
                    // it can't say anything new.
                    if self
                        .store
                        .closed_at(&key)?
                        .is_some_and(|checked| n.updated_at <= checked)
                    {
                        continue;
                    }
                    keys.push(key);
                }
                Ok((keys, poll_interval))
            }
        }
    }

    /// `key`'s summary from GitHub, open, or `None`: it's merged, closed,
    /// gone or not visible to the token, which is marked as such.
    async fn fetch(&mut self, key: &PrKey) -> Result<Option<PrSnapshot>, ApiError> {
        Ok(match self.peek(key).await? {
            Peeked::Open(snapshot) => Some(*snapshot),
            Peeked::Closed { .. } | Peeked::Gone => None,
        })
    }

    /// `key`'s summary from GitHub, keeping what GitHub has of a merged or
    /// closed PR. The bookkeeping is [`Poller::fetch`]'s: a PR found open
    /// is no longer closed, and one that isn't is marked so.
    pub(crate) async fn peek(&mut self, key: &PrKey) -> Result<Peeked, ApiError> {
        let asked_at = rfc3339(self.clock.now());
        let fetched = self
            .summaries(std::slice::from_ref(key))
            .await
            .pop()
            .ok_or_else(|| eyre!("GitHub left PR {} out of its answer", key.url()))?;
        self.settle(key, fetched?, &asked_at)
    }

    /// [`read_summaries`] with the poller's own config and login.
    async fn summaries(&self, keys: &[PrKey]) -> Vec<Result<PrFetch, ApiError>> {
        read_summaries(&self.github, &self.config, &self.me, keys).await
    }

    /// Records how `fetched`, GitHub's answer for `key`, stands, as
    /// [`Poller::peek`] says. A PR not open is marked checked at
    /// `asked_at`, when its request was sent, not now: the rest of its
    /// batch's follow-ups may have taken a while since, and a notification
    /// from then must not be taken as seen.
    fn settle(
        &mut self,
        key: &PrKey,
        fetched: PrFetch,
        asked_at: &str,
    ) -> Result<Peeked, ApiError> {
        let (how, closed) = match fetched {
            PrFetch::Open(snapshot) => {
                // Open, whether or not the checks after this skip it.
                self.store.forget_closed(key)?;
                return Ok(Peeked::Open(snapshot));
            }
            PrFetch::Closed { merged, snapshot } => (
                if merged {
                    ClosedAs::Merged
                } else {
                    ClosedAs::Closed
                },
                Some(snapshot),
            ),
            PrFetch::NotVisible => (ClosedAs::Gone, None),
        };
        tracing::debug!(
            closed_as = how.as_str(),
            "not open or not visible; skipping"
        );
        self.note_closed_at(key, how, asked_at)?;
        Ok(match closed {
            Some(snapshot) => Peeked::Closed { how, snapshot },
            None => Peeked::Gone,
        })
    }

    /// Records that `key` was found not open or not visible, `how`, as
    /// [`Poller::peek`] does.
    pub(crate) fn note_closed(&mut self, key: &PrKey, how: ClosedAs) -> Result<(), ApiError> {
        let now = rfc3339(self.clock.now());
        self.note_closed_at(key, how, &now)
    }

    /// [`Poller::note_closed`], checked at `checked_at`.
    fn note_closed_at(
        &mut self,
        key: &PrKey,
        how: ClosedAs,
        checked_at: &str,
    ) -> Result<(), ApiError> {
        self.store.mark_closed(key, how, &self.me)?;
        self.store.remember_closed(key, checked_at)?;
        Ok(())
    }

    /// The profile that covers `peeked`, with an open PR's team requests, and
    /// whether its author is listed, filled in. A merged or closed PR has no
    /// files, so only its repo matters to it. `None` if no profile covers it,
    /// or it's gone.
    pub(crate) fn profile_of(&self, peeked: &mut Peeked) -> Result<Option<String>, ApiError> {
        Ok(match peeked {
            Peeked::Open(snapshot) => {
                self.fill_requests(snapshot)?;
                let profile = profile_for(&self.config, snapshot, false);
                if let Some(profile) = &profile {
                    let known = self.store.known(&snapshot.key)?;
                    self.fill_listed_author(profile, known.as_ref(), snapshot);
                }
                profile
            }
            Peeked::Closed { snapshot, .. } => profile_for(&self.config, snapshot, true),
            Peeked::Gone => None,
        })
    }

    /// The briefs of `keys`, at most [`MAX_BRIEFS`] a request, in order.
    /// Writes nothing.
    pub(crate) async fn briefs(&self, keys: &[PrKey]) -> Result<Vec<PrFetch>, ApiError> {
        read_briefs(&self.github, keys, &self.me).await
    }

    /// Adds what the config says to `snapshot`: whether a team's request
    /// is yours, and when you were asked. While your teams have never been
    /// known, what's on record stays while a request that may be behind it
    /// stands, so not knowing them never reads as a withdrawal. It never
    /// reads as a new request either: only one to you by name does.
    fn fill_requests(&self, snapshot: &mut PrSnapshot) -> color_eyre::eyre::Result<()> {
        fill_requests(&self.config, &self.teams, &self.me, snapshot);
        if self.teams_known {
            return Ok(());
        }
        let Some(on_record) = self.store.asked_at(&snapshot.key)? else {
            return Ok(());
        };
        let maybe_yours = self.teams_asked_at(&on_record, snapshot);
        if maybe_yours.is_empty() {
            return Ok(());
        }
        let was_requested = self
            .store
            .known(&snapshot.key)?
            .is_some_and(|known| known.review_requested);
        snapshot.review_requested |= was_requested
            && snapshot
                .requested_teams
                .iter()
                .any(|team| maybe_yours.contains(team));
        snapshot.asked_at = snapshot.asked_at.take().max(Some(on_record));
        Ok(())
    }

    /// The teams the config allows that were asked at `at` and whose request
    /// wasn't withdrawn since: any may be the one of yours that a request
    /// made then was to. None if you were asked by name then, as that was
    /// the request. Requests made together share a time.
    fn teams_asked_at(&self, at: &str, snapshot: &PrSnapshot) -> HashSet<TeamRef> {
        let events = &snapshot.request_events;
        let mut teams = HashSet::new();
        for event in events.iter().filter(|e| !e.removed && e.at == at) {
            match &event.reviewer {
                RequestedReviewer::User(login) if is_login(login, &self.me) => {
                    return HashSet::new();
                }
                RequestedReviewer::User(_) => {}
                RequestedReviewer::Team(team) => {
                    let latest = events
                        .iter()
                        .filter(|e| e.reviewer == event.reviewer)
                        .max_by(|a, b| a.at.cmp(&b.at));
                    if self.config.review_requests.teams.allows(team)
                        && latest.is_some_and(|e| !e.removed)
                    {
                        teams.insert(team.clone());
                    }
                }
            }
        }
        teams
    }

    /// Sets whether `snapshot`'s author is one `auto_review_authors` lets
    /// through for `profile`, keeping what `known` has while that's
    /// unknown.
    fn fill_listed_author(
        &self,
        profile: &str,
        known: Option<&sanic_core::trigger::Known>,
        snapshot: &mut PrSnapshot,
    ) {
        let listed = self.listed_author(&self.manual_reviews(), profile, &snapshot.author);
        snapshot.listed_author = listed.unwrap_or_else(|| known.is_some_and(|k| k.listed_author));
    }

    /// Fetches `key`'s summary, detects triggers against the stored
    /// baseline, and stores the new baseline, keeping the comment bodies
    /// and hunks stored (see [`Store::record_summary`]). `None` if the PR is gone, closed, quiet for
    /// longer than `poll.updated_within_days` (unless it's pinned) or
    /// matches no profile; a gone or closed PR is marked no longer open,
    /// and one no profile covers any more is unpinned.
    pub async fn refresh(&mut self, key: &PrKey) -> Result<Option<Refreshed>, ApiError> {
        self.refresh_batch(std::slice::from_ref(key))
            .await
            .pop()
            .ok_or_else(|| eyre!("GitHub left PR {} out of its answer", key.url()))?
    }

    /// One round of an asked detail fetch of `key`, for a wait that began
    /// at `cursor`: the bodies of its comments that aren't current and are
    /// still being waited for, and the hunks its threads lack, as
    /// [`Poller::fetch_details`] fetches them, ignoring the background's
    /// backoff; attempts count and back off as [`RetryAfter::Asked`]. Only
    /// bodies are waited for: nothing reads a hunk but a page's fallback
    /// snippet, so a hunk is asked for once a round and never keeps the
    /// ask going. Returns whether a body is left to ask for in a later
    /// round.
    ///
    /// # Errors
    ///
    /// A rate limit or a rejected token, which stops the round; what was
    /// answered before it is kept.
    pub async fn detail_round(&mut self, key: &PrKey, cursor: i64) -> Result<bool, ApiError> {
        let bodies = self.waiting_bodies(key, cursor)?;
        let hunks: Vec<String> = self
            .store
            .missing_hunks(key)?
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        if bodies.is_empty() && hunks.is_empty() {
            return Ok(false);
        }
        tracing::debug!(
            url = %key.url(),
            bodies = bodies.len(),
            hunks = hunks.len(),
            "fetching comments"
        );
        self.fetch_details(bodies, hunks, RetryAfter::Asked).await?;
        Ok(!self.waiting_bodies(key, cursor)?.is_empty())
    }

    /// One request's worth of the background drain: the bodies and hunks
    /// [`Store::wanted_bodies`] and [`Store::wanted_hunks`] name, of open,
    /// unarchived PRs with the newest activity first, fetched as
    /// [`Poller::fetch_details`] does, backing off as
    /// [`RetryAfter::Background`] up to `poll.reconcile_secs`. Returns
    /// whether there was anything to fetch.
    ///
    /// # Errors
    ///
    /// A rate limit or a rejected token; what was answered before it is
    /// kept.
    pub async fn drain(&mut self) -> Result<bool, ApiError> {
        let bodies: Vec<(String, String)> = self
            .store
            .wanted_bodies(MAX_BODIES)?
            .into_iter()
            .map(|b| (b.id, b.want))
            .collect();
        let hunks: Vec<String> = self
            .store
            .wanted_hunks(MAX_BODIES)?
            .into_iter()
            .map(|h| h.id)
            .collect();
        if bodies.is_empty() && hunks.is_empty() {
            return Ok(false);
        }
        tracing::debug!(
            bodies = bodies.len(),
            hunks = hunks.len(),
            "fetching comments in the background"
        );
        let cap = self.config.poll.reconcile_interval;
        self.fetch_details(bodies, hunks, RetryAfter::Background { cap })
            .await?;
        Ok(true)
    }

    /// Fetches `bodies` (each id with the version asked for) and the hunks
    /// of the threads of comments `hunks`, [`MAX_BODIES`] of each to a
    /// request, and stores the answers, `retry` setting when each may be
    /// tried again. A request GitHub answers but fails whole, naming no
    /// id, is asked again in halves, down to one id, so only an id failing
    /// alone counts a try. A request that fails outright (a connection
    /// error, a timeout, a 5xx) singles no id out: each of its ids counts
    /// one failed try, unsplit.
    ///
    /// # Errors
    ///
    /// A rate limit or a rejected token, which stops the rest.
    async fn fetch_details(
        &mut self,
        bodies: Vec<(String, String)>,
        hunks: Vec<String>,
        retry: RetryAfter,
    ) -> Result<(), ApiError> {
        let chunks = bodies.len().max(hunks.len()).div_ceil(MAX_BODIES);
        let mut work: Vec<DetailChunk> = (0..chunks)
            .map(|i| {
                let range = |len: usize| (i * MAX_BODIES).min(len)..((i + 1) * MAX_BODIES).min(len);
                (
                    bodies[range(bodies.len())].to_vec(),
                    hunks[range(hunks.len())].to_vec(),
                )
            })
            .collect();
        work.reverse();
        while let Some((chunk, starts)) = work.pop() {
            let ids: Vec<String> = chunk.iter().map(|(id, _)| id.clone()).collect();
            let error = match self.github.comment_bodies(&ids, &starts).await {
                Ok(answer) => match answer.failed_whole {
                    Some(_) if chunk.len() + starts.len() > 1 => {
                        let (mut first, mut first_starts) = (chunk, starts);
                        let second = first.split_off(first.len().div_ceil(2));
                        let second_starts = first_starts.split_off(first_starts.len() / 2);
                        work.push((second, second_starts));
                        work.push((first, first_starts));
                        continue;
                    }
                    _ => {
                        self.record_details((&chunk, &starts), answer.bodies, answer.hunks, retry)?;
                        continue;
                    }
                },
                Err(err @ (ApiError::RateLimited { .. } | ApiError::Unauthorized)) => {
                    return Err(err);
                }
                Err(ApiError::Other(report)) => format!("{report:#}"),
            };
            let failed = ids
                .into_iter()
                .map(|id| (id, BodyFetch::Failed(error.clone())))
                .collect();
            let hunks_failed = starts
                .into_iter()
                .map(|id| (id, HunkFetch::Failed(error.clone())))
                .collect();
            self.record_details((&chunk, &[]), failed, hunks_failed, retry)?;
        }
        Ok(())
    }

    /// `key`'s comments whose bodies aren't current and a wait that began
    /// at `cursor` still waits for, each with its latest version.
    fn waiting_bodies(&self, key: &PrKey, cursor: i64) -> Result<Vec<(String, String)>, ApiError> {
        let stale = self.store.stale_bodies(key)?;
        let ids: Vec<String> = stale.iter().map(|(id, _)| id.clone()).collect();
        let waits = self.store.body_waits(&ids, cursor)?;
        Ok(stale
            .into_iter()
            .filter(|(id, _)| waits.get(id) == Some(&BodyWait::Loading))
            .collect())
    }

    /// Stores what GitHub answered for `chunk`'s bodies and its `starts`'
    /// hunks. An id the answer left out counts as failed, so nothing is
    /// asked for again and again without an answer.
    fn record_details(
        &mut self,
        (chunk, starts): (&[(String, String)], &[String]),
        bodies: Vec<(String, BodyFetch)>,
        hunks: Vec<(String, HunkFetch)>,
        retry: RetryAfter,
    ) -> Result<(), ApiError> {
        let want = |id: &str| {
            chunk
                .iter()
                .find_map(|(asked, want)| (asked == id).then(|| want.clone()))
        };
        let left_out = "GitHub left it out of its answer";
        let bodies_left_out: Vec<(String, BodyFetch)> = chunk
            .iter()
            .filter(|(id, _)| !bodies.iter().any(|(answered, _)| answered == id))
            .map(|(id, _)| (id.clone(), BodyFetch::Failed(left_out.into())))
            .collect();
        let hunks_left_out: Vec<(String, HunkFetch)> = starts
            .iter()
            .filter(|id| !hunks.iter().any(|(answered, _)| answered == *id))
            .map(|id| (id.clone(), HunkFetch::Failed(left_out.into())))
            .collect();
        let bodies: Vec<BodyAnswer> = bodies
            .into_iter()
            .chain(bodies_left_out)
            .filter_map(|(id, fetch)| {
                Some(BodyAnswer {
                    want: want(&id)?,
                    id,
                    fetch,
                })
            })
            .collect();
        let hunks: Vec<HunkAnswer> = hunks
            .into_iter()
            .chain(hunks_left_out)
            .map(|(id, fetch)| HunkAnswer { id, fetch })
            .collect();
        self.store.record_bodies(&bodies, &hunks, retry)?;
        Ok(())
    }

    /// [`Poller::refresh`] for each of `keys`, in order, fetched
    /// [`MAX_SUMMARIES`] to a request: each PR's result is what refreshing it
    /// alone would have been. A rate limit or a rejected token fails the
    /// PR it met and every later one that still needed GitHub, which are
    /// left as they were; a merged, closed or gone one GitHub had already
    /// answered is recorded as alone.
    pub async fn refresh_batch(
        &mut self,
        keys: &[PrKey],
    ) -> Vec<Result<Option<Refreshed>, ApiError>> {
        let asked_at = rfc3339(self.clock.now());
        let fetched = self.summaries(keys).await;
        keys.iter()
            .zip(fetched)
            .map(|(key, fetched)| {
                let _span = tracing::info_span!("refresh", url = %key.url()).entered();
                let peeked = self.settle(key, fetched?, &asked_at)?;
                self.refresh_peeked(key, peeked)
            })
            .collect()
    }

    /// The rest of [`Poller::refresh`], once `peeked` is settled.
    fn refresh_peeked(
        &mut self,
        key: &PrKey,
        peeked: Peeked,
    ) -> Result<Option<Refreshed>, ApiError> {
        let Peeked::Open(snapshot) = peeked else {
            return Ok(None);
        };
        let mut snapshot = *snapshot;
        if let (Some(start), Some(updated)) = (self.window_start()?, &snapshot.updated_at)
            && updated.as_str() < start.as_str()
            && !self.store.is_pinned(key)?
        {
            tracing::debug!(updated = %updated, "no activity within `poll.updated_within_days`; skipping");
            return Ok(None);
        }
        self.fill_requests(&mut snapshot)?;
        let files = snapshot.files.as_deref().unwrap_or_default();
        let Some(matched) = self.config.match_pr(&key.repo, files) else {
            tracing::debug!("matches no profile; skipping");
            self.store.unpin(key)?;
            return Ok(None);
        };
        let profile = matched.profile.name.clone();
        let known = self.store.known(key)?;
        self.fill_listed_author(&profile, known.as_ref(), &mut snapshot);
        let triggers = detect(&self.me, known.as_ref(), &snapshot);
        self.store
            .record_summary(&snapshot, &self.me, &profile, &triggers)?;
        Ok(Some(Refreshed {
            snapshot,
            profile,
            triggers,
        }))
    }

    /// Fetches a PR the user added by URL, as [`Poller::refresh`] does but
    /// whatever its age, and stores its summary pinned. Its triggers are recorded
    /// and returned, measured against what was known of it as a refresh's
    /// are; for a PR first seen they're the baseline, and the scheduler
    /// decides whether the added PR gets a review.
    pub async fn fetch_pinned(&mut self, key: &PrKey) -> Result<Fetched, ApiError> {
        let Some(mut snapshot) = self.fetch(key).await? else {
            return Ok(Fetched::NotOpen);
        };
        self.fill_requests(&mut snapshot)?;
        let files = snapshot.files.as_deref().unwrap_or_default();
        let Some(matched) = self.config.match_pr(&key.repo, files) else {
            tracing::debug!("matches no profile; not stored");
            return Ok(Fetched::NoProfile);
        };
        let profile = matched.profile.name.clone();
        let known = self.store.known(key)?;
        self.fill_listed_author(&profile, known.as_ref(), &mut snapshot);
        let triggers = detect(&self.me, known.as_ref(), &snapshot);
        let now = rfc3339(self.clock.now());
        match self
            .store
            .record_pinned_summary(&snapshot, &self.me, &profile, &triggers, &now)?
        {
            Pinned::Full => Ok(Fetched::Full),
            Pinned::Stored => Ok(Fetched::Stored(Box::new(Refreshed {
                snapshot,
                profile,
                triggers,
            }))),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use sanic_core::authors::PreferredAuthors;
    use sanic_core::pr::{BodyFetch, BodyState, HunkFetch};
    use sanic_store::MAX_BODY_TRIES;
    use std::{
        cell::{Cell, RefCell},
        collections::HashMap,
        path::Path,
    };

    use color_eyre::eyre::{Result, eyre};
    use sanic_core::label::LabelName;
    use sanic_core::{
        clock::WindowChoice,
        config::{CheckoutResolver, Vcs},
        pr::{CONVERSATION_THREAD, Comment, Placement, RequestEvent, Review, ReviewState, Thread},
        repo::RepoName,
        reviewers::ClearedBy,
        run::{ReviewRequest, ReviewTrigger},
    };
    use sanic_github::{Budget, Notification, Quota, summary_reactions};

    use super::*;

    /// A request a [`FakeGithub`] was sent, in the order sent.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Req {
        /// One request for these PRs' briefs.
        Briefs(Vec<PrKey>),
        Files(PrKey),
        /// One request for these PRs' summaries.
        Summaries(Vec<PrKey>),
        /// One request for these comments' bodies (`.0`) and the hunks of
        /// these comments' threads (`.1`).
        Bodies(Vec<String>, Vec<String>),
        Search,
        Count,
    }

    #[derive(Default)]
    pub(crate) struct FakeGithub {
        /// Every request, in order.
        pub(crate) requests: RefCell<Vec<Req>>,
        /// A brief request is rate limited for this long once this many
        /// (`.0`) have been made.
        pub(crate) brief_rate_limit: Cell<Option<(usize, Duration)>>,
        /// `pr_files` is rate limited for this long.
        pub(crate) files_rate_limit: Cell<Option<Duration>>,
        /// A brief request is answered as a rejected token.
        pub(crate) brief_unauthorized: Cell<bool>,
        /// By the exact qualifiers searched for.
        searches: HashMap<String, Vec<PrKey>>,
        /// Counts, by the exact qualifiers counted.
        counts: HashMap<String, u32>,
        /// Every search and count, in order.
        searched: RefCell<Vec<String>>,
        /// When each search and each count was made, as `.0` and `.1`:
        /// a sync searches twice, the extras count twice.
        pub(crate) searched_at: RefCell<(Vec<tokio::time::Instant>, Vec<tokio::time::Instant>)>,
        pub(crate) prs: RefCell<HashMap<PrKey, PrSnapshot>>,
        /// PRs answered as merged (`true`) or closed (`false`), ahead of
        /// `prs`; a key in neither map is not visible.
        pub(crate) closed: RefCell<HashMap<PrKey, bool>>,
        pub(crate) notifications: Vec<Notification>,
        seen_since: RefCell<Vec<Option<String>>>,
        /// Every PR `summaries` was asked for, in order, and when.
        pub(crate) fetched: RefCell<Vec<PrKey>>,
        pub(crate) fetched_at: RefCell<Vec<tokio::time::Instant>>,
        pub(crate) teams: Vec<TeamRef>,
        /// Listing your teams fails.
        teams_down: Cell<bool>,
        /// The next listing of your teams is rate limited for this long.
        pub(crate) teams_rate_limit: Cell<Option<Duration>>,
        /// Each team's members; a team missing here is one GitHub hides.
        pub(crate) members: RefCell<HashMap<TeamRef, Vec<String>>>,
        /// Each team whose members were answered, and when.
        pub(crate) looked_up: RefCell<Vec<(TeamRef, tokio::time::Instant)>>,
        /// Listing this team's members is rate limited, this many times.
        pub(crate) members_rate_limit: RefCell<Option<(TeamRef, u32)>>,
        /// How long each listing of a team's members takes, on the (paused)
        /// test clock.
        pub(crate) members_delay: Cell<Option<Duration>>,
        /// Each listing of a team's members spends one of its `core`
        /// requests, once a test has noted a quota for it.
        pub(crate) budget: Budget,
        /// Listing any team's members fails.
        pub(crate) members_down: Cell<bool>,
        /// The next search is rate limited for this long.
        pub(crate) rate_limit: Cell<Option<Duration>>,
        /// `summaries` is rate limited for this long once it has been
        /// asked for this many PRs (`.0`): a request sent after that fails
        /// whole, and the open PRs past it in a request that crosses it
        /// fail, as a rate limit on a PR's follow-ups does; merged and
        /// closed ones, which have none, are answered.
        pub(crate) pr_rate_limit: Cell<Option<(usize, Duration)>>,
        /// How long each `summaries` request takes, on the (paused)
        /// test clock.
        pub(crate) pr_delay: Cell<Option<Duration>>,
        /// PRs GitHub answers with an error of their own, which fails them
        /// alone.
        pub(crate) pr_errors: RefCell<HashMap<PrKey, String>>,
        /// A request for more than one PR fails whole, as GitHub's timeout
        /// fails a request too slow to answer.
        pub(crate) batches_fail: Cell<bool>,
        /// A request's answer leaves its last PR out, or a bodies
        /// request's its last body and last hunk, against the contract.
        pub(crate) answers_short: Cell<bool>,
        /// Comment ids GitHub answers with an error of their own, which
        /// fails them alone, by body or hunk.
        pub(crate) body_errors: RefCell<HashMap<String, String>>,
        /// A bodies request carrying more than one id fails whole,
        /// answering none, as an error naming no id does.
        pub(crate) bodies_fail_whole: Cell<bool>,
        /// `comment_bodies` is rate limited for this long.
        pub(crate) bodies_rate_limit: Cell<Option<Duration>>,
        /// `comment_bodies` fails outright, as a 502 or a dropped
        /// connection does.
        pub(crate) bodies_down: Cell<bool>,
        /// How long each `comment_bodies` request takes, on the (paused)
        /// test clock.
        pub(crate) bodies_delay: Cell<Option<Duration>>,
        /// How many more searches fail outright, as a dropped connection
        /// does.
        pub(crate) search_failures: Cell<u32>,
    }

    impl<G> Poller<G> {
        pub(crate) fn github(&self) -> &G {
            &self.github
        }
    }

    // The fake answers immediately; `async fn` keeps it readable.
    #[allow(clippy::unused_async_trait_impl)]
    impl GithubApi for FakeGithub {
        async fn notifications(
            &self,
            if_modified_since: Option<&str>,
        ) -> Result<NotificationPoll, ApiError> {
            self.seen_since
                .borrow_mut()
                .push(if_modified_since.map(String::from));
            Ok(NotificationPoll::Changed {
                notifications: self.notifications.clone(),
                last_modified: Some("lm-1".into()),
                poll_interval: Some(Duration::from_secs(60)),
            })
        }

        async fn search_prs(&self, qualifiers: &str) -> Result<Vec<PrKey>, ApiError> {
            if let Some(retry_after) = self.rate_limit.take() {
                return Err(ApiError::RateLimited { retry_after });
            }
            if let Some(left) = self.search_failures.get().checked_sub(1) {
                self.search_failures.set(left);
                return Err(eyre!("connection reset").into());
            }
            self.searched.borrow_mut().push(qualifiers.to_owned());
            self.searched_at
                .borrow_mut()
                .0
                .push(tokio::time::Instant::now());
            self.requests.borrow_mut().push(Req::Search);
            Ok(self.searches.get(qualifiers).cloned().unwrap_or_default())
        }

        async fn count_prs(&self, qualifiers: &str) -> Result<u32, ApiError> {
            self.searched.borrow_mut().push(qualifiers.to_owned());
            self.searched_at
                .borrow_mut()
                .1
                .push(tokio::time::Instant::now());
            self.requests.borrow_mut().push(Req::Count);
            Ok(self.counts.get(qualifiers).copied().unwrap_or_default())
        }

        async fn my_teams(&self) -> Result<Vec<TeamRef>, ApiError> {
            if let Some(retry_after) = self.teams_rate_limit.take() {
                return Err(ApiError::RateLimited { retry_after });
            }
            if self.teams_down.get() {
                return Err(eyre!("502 Bad Gateway").into());
            }
            Ok(self.teams.clone())
        }

        async fn team_members(&self, team: &TeamRef) -> Result<Option<Vec<String>>, ApiError> {
            if let Some((limited, left)) = &mut *self.members_rate_limit.borrow_mut()
                && limited == team
                && let Some(after) = left.checked_sub(1)
            {
                *left = after;
                let retry_after = Duration::from_secs(60);
                return Err(ApiError::RateLimited { retry_after });
            }
            if let Some(delay) = self.members_delay.get() {
                tokio::time::sleep(delay).await;
            }
            if let Some(quota) = self.budget.quota("core") {
                let spent = Quota {
                    remaining: quota.remaining - 1,
                    used: quota.used + 1,
                    ..quota
                };
                self.budget.note("core", spent);
            }
            if self.members_down.get() {
                return Err(eyre!("502 Bad Gateway").into());
            }
            let answered = (team.clone(), tokio::time::Instant::now());
            self.looked_up.borrow_mut().push(answered);
            Ok(self.members.borrow().get(team).cloned())
        }

        async fn summaries(
            &self,
            asks: &[PrAsk],
            me: &str,
        ) -> Result<Vec<Result<PrFetch, ApiError>>, ApiError> {
            if asks.len() > MAX_SUMMARIES {
                return Err(eyre!("{} PRs in one request", asks.len()).into());
            }
            let limit = self.pr_rate_limit.get();
            if let Some((after, retry_after)) = limit
                && self.fetched.borrow().len() >= after
            {
                return Err(ApiError::RateLimited { retry_after });
            }
            if let Some(delay) = self.pr_delay.get() {
                tokio::time::sleep(delay).await;
            }
            let keys: Vec<PrKey> = asks.iter().map(|a| a.key.clone()).collect();
            self.requests.borrow_mut().push(Req::Summaries(keys));
            if self.batches_fail.get() && asks.len() > 1 {
                return Err(eyre!("Something went wrong while executing your query").into());
            }
            let mut answers = Vec::with_capacity(asks.len());
            for ask in asks {
                if let Some((after, retry_after)) = limit
                    && self.fetched.borrow().len() >= after
                    && !self.closed.borrow().contains_key(&ask.key)
                {
                    answers.push(Err(ApiError::RateLimited { retry_after }));
                    continue;
                }
                self.fetched.borrow_mut().push(ask.key.clone());
                self.fetched_at
                    .borrow_mut()
                    .push(tokio::time::Instant::now());
                answers.push(self.full_of(ask).map(|fetched| summary_of(fetched, me)));
            }
            if self.answers_short.get() {
                answers.pop();
            }
            Ok(answers)
        }

        async fn pr_briefs(&self, keys: &[PrKey], _me: &str) -> Result<Vec<PrFetch>, ApiError> {
            if keys.len() > MAX_BRIEFS {
                return Err(eyre!("{} briefs in one request", keys.len()).into());
            }
            if self.brief_unauthorized.get() {
                return Err(ApiError::Unauthorized);
            }
            let asked = self
                .requests
                .borrow()
                .iter()
                .filter(|r| matches!(r, Req::Briefs(_)))
                .count();
            if let Some((after, retry_after)) = self.brief_rate_limit.get()
                && asked >= after
            {
                return Err(ApiError::RateLimited { retry_after });
            }
            self.requests.borrow_mut().push(Req::Briefs(keys.to_vec()));
            Ok(keys.iter().map(|key| self.brief_of(key)).collect())
        }

        async fn pr_files(&self, key: &PrKey) -> Result<Vec<String>, ApiError> {
            if let Some(retry_after) = self.files_rate_limit.get() {
                return Err(ApiError::RateLimited { retry_after });
            }
            self.requests.borrow_mut().push(Req::Files(key.clone()));
            Ok(self
                .prs
                .borrow()
                .get(key)
                .and_then(|s| s.files.clone())
                .unwrap_or_default())
        }

        /// Each id's body, or its thread's hunk, from the comments of
        /// `prs`; an id in none of them is not found, and one of a
        /// thread without a hunk isn't a review comment.
        async fn comment_bodies(
            &self,
            ids: &[String],
            starts: &[String],
        ) -> Result<CommentBodies, ApiError> {
            if let Some(retry_after) = self.bodies_rate_limit.get() {
                return Err(ApiError::RateLimited { retry_after });
            }
            if let Some(delay) = self.bodies_delay.get() {
                tokio::time::sleep(delay).await;
            }
            self.requests
                .borrow_mut()
                .push(Req::Bodies(ids.to_vec(), starts.to_vec()));
            if self.bodies_down.get() {
                return Err(ApiError::Other(eyre!("502 Bad Gateway")));
            }
            if self.bodies_fail_whole.get() && ids.len() + starts.len() > 1 {
                return Ok(CommentBodies {
                    bodies: Vec::new(),
                    hunks: Vec::new(),
                    failed_whole: Some("something went wrong".into()),
                });
            }
            let prs = self.prs.borrow();
            let threads = || prs.values().flat_map(|pr| &pr.threads);
            let errors = self.body_errors.borrow();
            let failed = |id: &String| errors.get(id).cloned();
            let bodies = ids
                .iter()
                .map(|id| {
                    let fetch = if let Some(message) = failed(id) {
                        BodyFetch::Failed(message)
                    } else {
                        threads()
                            .flat_map(|t| &t.comments)
                            .find(|c| &c.id == id)
                            .map_or(BodyFetch::NotFound, |c| BodyFetch::Body {
                                body: c.body.clone(),
                                edited_at: c.edited_at.clone(),
                            })
                    };
                    (id.clone(), fetch)
                })
                .collect();
            let hunks = starts
                .iter()
                .map(|id| {
                    let fetch = if let Some(message) = failed(id) {
                        HunkFetch::Failed(message)
                    } else {
                        threads()
                            .find(|t| t.comments.iter().any(|c| &c.id == id))
                            .map_or(HunkFetch::NotFound, |t| match &t.diff_hunk {
                                Some(hunk) => HunkFetch::Hunk(hunk.clone()),
                                None => HunkFetch::Failed("not a review comment".into()),
                            })
                    };
                    (id.clone(), fetch)
                })
                .collect();
            let (mut bodies, mut hunks): (Vec<_>, Vec<_>) = (bodies, hunks);
            if self.answers_short.get() {
                bodies.pop();
                hunks.pop();
            }
            Ok(CommentBodies {
                bodies,
                hunks,
                failed_whole: None,
            })
        }
    }

    impl FakeGithub {
        /// `ask` as GitHub has it, before [`summary_of`] leaves out what a
        /// summary does.
        fn full_of(&self, ask: &PrAsk) -> Result<PrFetch, ApiError> {
            let key = &ask.key;
            if let Some(message) = self.pr_errors.borrow().get(key) {
                return Err(eyre!("GraphQL errors for PR {}: {message}", key.url()).into());
            }
            let found = self.prs.borrow().get(key).cloned();
            if let Some(merged) = self.closed.borrow().get(key).copied() {
                let mut snapshot = found.unwrap_or_else(|| snapshot(key, "alice", &[]));
                snapshot.files = None;
                return Ok(PrFetch::Closed {
                    merged,
                    snapshot: Box::new(snapshot),
                });
            }
            Ok(found.map_or(PrFetch::NotVisible, |mut s| {
                if !ask.with_files {
                    s.files = None;
                }
                PrFetch::Open(Box::new(s))
            }))
        }

        /// `key` as a brief has it: without files or any conversation.
        pub(crate) fn brief_of(&self, key: &PrKey) -> PrFetch {
            let found = self.prs.borrow().get(key).cloned().map(|mut s| {
                s.files = None;
                s.request_events.clear();
                s.in_progress = None;
                // A brief has no comment connections, so nothing in it is
                // complete.
                s.threads_complete = false;
                for thread in &mut s.threads {
                    thread.comments.clear();
                    thread.complete = false;
                }
                s
            });
            if let Some(merged) = self.closed.borrow().get(key).copied() {
                let mut snapshot = found.unwrap_or_else(|| snapshot(key, "alice", &[]));
                snapshot.files = None;
                return PrFetch::Closed {
                    merged,
                    snapshot: Box::new(snapshot),
                };
            }
            found.map_or(PrFetch::NotVisible, |s| PrFetch::Open(Box::new(s)))
        }
    }

    /// `fetched` as a summary has it for `me`: no comment's body, no
    /// thread's hunk, and no reactions but those the client fetches after
    /// it ([`summary_reactions`]). Your reaction to a comment takes the
    /// comment's time, as GitHub's `viewerHasReacted` does, unless the
    /// comment is in the conversation and the client fetches its reactions.
    fn summary_of(fetched: PrFetch, me: &str) -> PrFetch {
        let strip = |mut snapshot: Box<PrSnapshot>| {
            let fetched = summary_reactions(&snapshot, me);
            for thread in &mut snapshot.threads {
                thread.diff_hunk = None;
                let conversation = thread.id == CONVERSATION_THREAD;
                for comment in &mut thread.comments {
                    comment.body.clear();
                    // The client reads when you reacted only for the
                    // conversation comments whose reactions it fetches;
                    // any other comment you reacted to carries its own
                    // time.
                    let read = fetched.contains(&comment.id);
                    if !(conversation && read) && comment.reacted_at.is_some() {
                        comment.reacted_at = Some(comment.created_at.clone());
                    }
                    if !read {
                        comment.reactions.clear();
                    }
                }
            }
            snapshot
        };
        match fetched {
            PrFetch::Open(snapshot) => PrFetch::Open(strip(snapshot)),
            PrFetch::Closed { merged, snapshot } => PrFetch::Closed {
                merged,
                snapshot: strip(snapshot),
            },
            PrFetch::NotVisible => PrFetch::NotVisible,
        }
    }

    pub struct NoCheckouts;

    impl CheckoutResolver for NoCheckouts {
        fn resolve(&self, path: &Path, _: Option<&str>) -> Result<(Vcs, RepoName)> {
            Err(eyre!("unexpected checkout {}", path.display()))
        }
    }

    pub(crate) fn config() -> Config {
        config_with("")
    }

    pub(crate) fn config_with(extra: &str) -> Config {
        Config::parse(
            &format!(
                r#"
            {extra}
            [profile.ring]
            repos = [{{ github = "org/repo", paths = ["ring/**"] }}]
            [profile.default]
            repos = [{{ github = "org" }}]
            "#
            ),
            Path::new("/"),
            &NoCheckouts,
        )
        .unwrap()
    }

    pub(crate) fn key(repo: &str, number: u32) -> PrKey {
        PrKey {
            repo: RepoName::parse(repo).unwrap(),
            number,
        }
    }

    pub(crate) fn snapshot(key: &PrKey, author: &str, files: &[&str]) -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: key.clone(),
            title: "t".into(),
            body: String::new(),
            url: key.url(),
            author: author.into(),
            head_sha: "h1".into(),
            base_sha: "b".into(),
            is_draft: false,
            review_requested: false,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![Thread {
                id: CONVERSATION_THREAD.into(),
                path: None,
                line: None,
                resolved: false,
                diff_hunk: None,
                place: Placement::default(),
                comments: vec![],
                first_id: None,
                complete: false,
            }],
            files: Some(files.iter().map(|f| (*f).into()).collect()),
            updated_at: None,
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

    /// 2026-09-23T16:33:51Z.
    pub(crate) struct FixedClock;

    impl Clock for FixedClock {
        fn now(&self) -> std::time::SystemTime {
            std::time::UNIX_EPOCH + Duration::from_secs(1_790_181_231)
        }
    }

    /// The qualifiers a reconcile at [`FixedClock`] searches for, with the
    /// default two-week window.
    fn searched(qualifiers: &str) -> String {
        format!("{qualifiers} updated:>=2026-09-09")
    }

    pub(crate) fn poller(github: FakeGithub) -> Poller<FakeGithub> {
        poller_over(github, Store::open_in_memory().unwrap(), config())
    }

    pub(crate) fn poller_over(
        github: FakeGithub,
        store: Store,
        config: Config,
    ) -> Poller<FakeGithub> {
        Poller::new(github, store, config, "me".into()).with_clock(Arc::new(FixedClock))
    }

    #[tokio::test]
    async fn reconcile_fetches_auto_review_teams_while_any_list_names_one() {
        let (backend, gone) = (TeamRef::new("org", "backend"), TeamRef::new("org", "gone"));
        let github = FakeGithub::default();
        github
            .members
            .borrow_mut()
            .insert(backend.clone(), vec!["alice".into()]);
        let mut poller = poller(github);
        let auto = "[runner]\nauto_review_authors = [\"org/backend\", \"org/gone\"]\n";
        poller.set_config(config_with(auto));
        poller.reconcile().await.unwrap();
        let members = poller.members();
        assert_eq!(
            members.get(&backend),
            Some(&HashSet::from(["alice".into()]))
        );
        // A team GitHub hides lets nobody through, which is known.
        assert_eq!(members.get(&gone), Some(&HashSet::new()));

        // Nothing holding doesn't matter: discovery needs the members.
        poller.set_config(config_with(&format!("{auto}manual_reviews = false")));
        poller.reconcile().await.unwrap();
        assert!(poller.members().contains_key(&backend));

        // No list naming a team drops what was known.
        poller.set_config(config_with("[runner]\nauto_review_authors = [\"alice\"]\n"));
        poller.reconcile().await.unwrap();
        assert!(poller.members().is_empty());
        poller.set_config(config_with(auto));
        poller.reconcile().await.unwrap();
        assert!(poller.members().contains_key(&backend));

        // Losing sight of a team drops its members at once.
        poller.github().members.borrow_mut().clear();
        poller.reconcile().await.unwrap();
        assert!(poller.members().values().all(HashSet::is_empty));
    }

    #[tokio::test]
    async fn preferred_teams_are_fetched_whatever_is_held() {
        let backend = TeamRef::new("org", "backend");
        let github = FakeGithub::default();
        github
            .members
            .borrow_mut()
            .insert(backend.clone(), vec!["alice".into()]);
        let mut poller = poller(github);
        let config = |on: bool, auto: &str| {
            config_with(&format!(
                "[review_requests]\npreferred_authors = [\"org/backend\", \"org/gone\"]\n\
                 [runner]\nmanual_reviews = {on}\nauto_review_authors = [{auto}]\n"
            ))
        };
        // Held or not, and whether or not the other setting names the team,
        // which alone decides whether anybody is let through.
        for (on, auto, lets) in [
            (false, "", false),
            (false, "\"org/backend\"", true),
            (true, "", false),
            (true, "\"org/backend\"", true),
            (false, "", false),
        ] {
            poller.set_config(config(on, auto));
            poller.reconcile().await.unwrap();
            let preferred = PreferredAuthors {
                members: poller.preferred_members(),
                ..poller.config().preferred_authors()
            };
            assert!(preferred.contains("Alice"), "{on} {auto}");
            assert!(!preferred.contains("bob"), "{on} {auto}");
            assert_eq!(!poller.members().is_empty(), lets, "{on} {auto}");
        }

        // One GitHub hides makes nobody preferred, and neither does one no
        // longer named.
        poller.github().members.borrow_mut().clear();
        poller.reconcile().await.unwrap();
        assert!(poller.preferred_members().values().all(HashSet::is_empty));
        let hidden = poller.store().preferred_members().unwrap();
        assert_eq!(hidden, *poller.preferred_members());

        // As a failed write leaves it: recorded at the next lookup, though
        // the members are the same as at the last.
        let old = TeamMembers::from([(backend, HashSet::from(["alice".to_owned()]))]);
        poller.store().set_preferred_members(&old).unwrap();
        poller.reconcile().await.unwrap();
        assert_eq!(poller.store().preferred_members().unwrap(), hidden);

        poller.set_config(config_with("[runner]\nmanual_reviews = true\n"));
        poller.reconcile().await.unwrap();
        assert!(poller.preferred_members().is_empty());
        assert!(poller.store().preferred_members().unwrap().is_empty());
    }

    /// A rate limit on a preferred team keeps nobody from being let through.
    #[tokio::test]
    async fn a_failed_preferred_team_leaves_the_auto_review_ones_be() {
        let (backend, rings) = (TeamRef::new("org", "backend"), TeamRef::new("org", "rings"));
        let github = FakeGithub::default();
        for team in [&backend, &rings] {
            let logins = vec!["alice".into()];
            github.members.borrow_mut().insert(team.clone(), logins);
        }
        *github.members_rate_limit.borrow_mut() = Some((rings.clone(), 1));
        let mut poller = poller(github);
        poller.set_config(config_with(
            "[review_requests]\npreferred_authors = [\"org/rings\"]\n\
             [runner]\nauto_review_authors = [\"org/backend\"]\n",
        ));
        assert!(poller.reconcile().await.is_err());
        assert!(poller.members().contains_key(&backend));
        assert!(poller.preferred_members().is_empty());
        poller.reconcile().await.unwrap();
        assert!(poller.preferred_members().contains_key(&rings));
        assert!(!poller.members().contains_key(&rings));
    }

    #[tokio::test]
    async fn reconcile_merges_searches_and_drops_unwatched_repos() {
        let mut github = FakeGithub::default();
        github.searches.insert(
            searched(REVIEW_REQUESTED),
            vec![key("org/repo", 1), key("elsewhere/x", 9)],
        );
        github.searches.insert(
            searched(INVOLVES),
            vec![key("org/repo", 1), key("org/other", 2)],
        );
        let found = poller(github).reconcile().await.unwrap();
        assert_eq!(
            found,
            Reconciled {
                requested: vec![key("org/repo", 1)],
                involved: vec![key("org/other", 2)],
                unsettled: vec![],
                listed: vec![],
            }
        );
    }

    const LISTED_PREFIX: &str = "draft:false updated:>=2026-09-09";

    fn listed_search(rest: &str) -> String {
        format!("{LISTED_PREFIX} {rest}")
    }

    /// The listed-author searches `github` was sent, in order.
    fn listed_searches(poller: &Poller<FakeGithub>) -> Vec<String> {
        let searched = poller.github().searched.borrow();
        let listed = searched.iter().filter(|q| q.starts_with("draft:false"));
        listed.cloned().collect()
    }

    #[tokio::test]
    async fn listed_author_searches_are_batched_and_scoped() {
        let mut poller = poller(FakeGithub::default());
        poller.set_config(
            Config::parse(
                r#"
                [github]
                ignore_authors = ["Robot"]
                [review_requests]
                authors = ["*", "!excluded"]
                [runner]
                auto_review_authors = ["Bob", "alice", "ME", "robot", "excluded", "alice"]
                [profile.ring]
                repos = [{ github = "org/repo", paths = ["ring/**"] }]
                auto_review_authors = ["Carol", "bob"]
                [profile.default]
                repos = [{ github = "org" }]
                "#,
                Path::new("/"),
                &NoCheckouts,
            )
            .unwrap(),
        );
        poller.sync().await.unwrap();
        // You, `ignore_authors` and what `authors` excludes are left out; a
        // profile's own list only adds its own authors, over its own scope.
        assert_eq!(
            listed_searches(&poller),
            [
                listed_search("user:org author:alice author:bob"),
                listed_search("repo:org/repo author:carol"),
            ]
        );
    }

    #[tokio::test]
    async fn listed_author_searches_send_nothing_without_authors() {
        let mut poller = poller(FakeGithub::default());
        poller.sync().await.unwrap();
        // The two searches that find your own PRs and requests, only.
        assert!(listed_searches(&poller).is_empty());
        assert_eq!(poller.github().searched.borrow().len(), 2);

        // A team whose members aren't known adds nobody.
        poller.set_config(config_with("[runner]\nauto_review_authors = [\"org/t\"]\n"));
        poller.sync().await.unwrap();
        assert!(listed_searches(&poller).is_empty());
    }

    #[test]
    fn listed_author_chunks_cover_each_scope_and_author_pair_once() {
        let scope: Vec<String> = (0..9)
            .map(|i| format!("repo:some-org/repo-{i:02}"))
            .collect();
        let authors: Vec<String> = (0..40).map(|i| format!("someone-else-{i:02}")).collect();
        let prefix = recent("draft:false", Some("2026-09-09T00:00:00Z"));
        let queries = chunked_authors(&prefix, &scope, &authors);
        assert!(queries.len() > 1);
        for q in &queries {
            assert!(fits(q), "{} bytes: {q}", q.len());
        }
        for repo in &scope {
            for author in &authors {
                let (repo, author) = (repo.as_str(), format!("author:{author}"));
                let covering = queries.iter().filter(|q| {
                    let terms: Vec<&str> = q.split(' ').collect();
                    terms.contains(&repo) && terms.contains(&author.as_str())
                });
                assert_eq!(covering.count(), 1, "{repo} {author}");
            }
        }
        // A term too long to share goes alone.
        let long = vec!["x".repeat(300)];
        let alone = chunked_authors(&prefix, &long, &["a".into()]);
        assert_eq!(alone, [format!("{prefix} {} author:a", long[0])]);
    }

    #[tokio::test]
    async fn listed_author_results_join_the_sync_and_keep_open() {
        let (a, b, c, d) = (
            key("org/a", 1),
            key("org/b", 2),
            key("org/c", 3),
            key("org/d", 4),
        );
        let mut github = FakeGithub::default();
        github
            .searches
            .insert(searched(REVIEW_REQUESTED), vec![a.clone()]);
        github.searches.insert(searched(INVOLVES), vec![b.clone()]);
        github.searches.insert(
            listed_search("user:org author:alice"),
            vec![
                a.clone(),
                b.clone(),
                c.clone(),
                d.clone(),
                key("elsewhere/x", 9),
            ],
        );
        for pr in [&c, &d] {
            github
                .prs
                .borrow_mut()
                .insert(pr.clone(), snapshot(pr, "alice", &[]));
        }
        let mut poller = poller(github);
        poller.set_config(config_with("[runner]\nauto_review_authors = [\"alice\"]\n"));
        let found = poller.reconcile().await.unwrap();
        assert_eq!(found.requested, [a]);
        assert_eq!(found.involved, [b]);
        // Each PR once, whatever finds it, and only in watched repos.
        assert_eq!(found.listed, [c.clone(), d.clone()]);

        for pr in [&c, &d] {
            let refreshed = poller.refresh(pr).await.unwrap().unwrap();
            assert!(refreshed.snapshot.listed_author);
            assert!(matches!(
                refreshed.triggers.as_slice(),
                [Trigger::AuthorListed { .. }]
            ));
        }
        let owed = |poller: &Poller<FakeGithub>| -> Vec<u32> {
            let owed = poller.store().owed_reviews("me", None).unwrap();
            owed.into_iter().map(|pr| pr.key.number).collect()
        };
        assert_eq!(owed(&poller), [3, 4]);

        // A sync that no longer finds one closes it, as for the others.
        poller
            .github
            .searches
            .insert(listed_search("user:org author:alice"), vec![c.clone()]);
        poller.sync().await.unwrap();
        assert_eq!(owed(&poller), [3]);
    }

    #[tokio::test]
    async fn listed_author_team_members_are_fetched_without_holds() {
        let team = TeamRef::new("org", "backend");
        let github = FakeGithub::default();
        github
            .members
            .borrow_mut()
            .insert(team.clone(), vec!["alice".into()]);
        let mut poller = poller(github);
        poller.set_config(config_with(
            "[runner]\nmanual_reviews = false\nauto_review_authors = [\"org/backend\"]\n",
        ));
        poller.extras().await.unwrap();
        assert_eq!(
            poller.members().get(&team),
            Some(&HashSet::from(["alice".to_owned()]))
        );
        // The members it knows are searched for.
        poller.github().searched.borrow_mut().clear();
        poller.sync().await.unwrap();
        assert_eq!(
            listed_searches(&poller),
            [listed_search("user:org author:alice")]
        );

        poller.set_config(config_with("[runner]\nmanual_reviews = false\n"));
        poller.extras().await.unwrap();
        assert!(poller.members().is_empty());
    }

    fn stored_flag(poller: &Poller<FakeGithub>, pr: &PrKey) -> bool {
        poller.store().known(pr).unwrap().unwrap().listed_author
    }

    #[tokio::test]
    async fn listed_author_unknown_team_keeps_the_stored_flag() {
        let team = TeamRef::new("org", "backend");
        let pr = key("org/a", 1);
        let github = FakeGithub::default();
        github
            .prs
            .borrow_mut()
            .insert(pr.clone(), snapshot(&pr, "dan", &[]));
        let mut poller = poller(github);
        poller.set_config(config_with("[runner]\nauto_review_authors = [\"dan\"]\n"));
        let first = poller.refresh(&pr).await.unwrap().unwrap();
        assert!(matches!(
            first.triggers.as_slice(),
            [Trigger::AuthorListed { .. }]
        ));
        assert!(stored_flag(&poller, &pr));

        // Now only a team lists him, and its members aren't known: it's
        // neither a yes nor a no, so nothing changes or triggers.
        poller.set_config(config_with(
            "[runner]\nauto_review_authors = [\"org/backend\"]\n",
        ));
        let refreshed = poller.refresh(&pr).await.unwrap().unwrap();
        assert!(refreshed.snapshot.listed_author);
        assert!(refreshed.triggers.is_empty());
        assert!(stored_flag(&poller, &pr));

        // The members arrive and he isn't one: now it's known.
        poller
            .github()
            .members
            .borrow_mut()
            .insert(team, vec!["alice".into()]);
        poller.extras().await.unwrap();
        assert!(!stored_flag(&poller, &pr));
        let refreshed = poller.refresh(&pr).await.unwrap().unwrap();
        assert!(!refreshed.snapshot.listed_author);
        assert!(!stored_flag(&poller, &pr));
    }

    #[tokio::test]
    async fn listed_author_unlisted_drops_queued_reviews() {
        let team = TeamRef::new("org", "backend");
        let (login, member, stranger) = (key("org/a", 1), key("org/a", 2), key("org/a", 3));
        let github = FakeGithub::default();
        for (pr, author) in [(&login, "alice"), (&member, "erin"), (&stranger, "zed")] {
            github
                .prs
                .borrow_mut()
                .insert(pr.clone(), snapshot(pr, author, &[]));
        }
        let mut poller = poller(github);
        poller.set_config(config_with(
            "[runner]\nauto_review_authors = [\"alice\", \"erin\"]\n",
        ));
        for pr in [&login, &member, &stranger] {
            let refreshed = poller.refresh(pr).await.unwrap().unwrap();
            let request = ReviewRequest {
                key: pr.clone(),
                author: refreshed.snapshot.author.clone(),
                profile: refreshed.profile.clone(),
                head_sha: "h1".into(),
                base_sha: "b".into(),
                trigger: ReviewTrigger::Requested,
            };
            if refreshed.snapshot.listed_author {
                poller.store_mut().queue_review(&request).unwrap();
            }
        }
        let queued = |poller: &Poller<FakeGithub>| -> Vec<u32> {
            let runs = poller.store().queued_reviews().unwrap();
            runs.into_iter().map(|run| run.request.key.number).collect()
        };
        assert_eq!(queued(&poller), [1, 2]);

        // Only the backend team lists now, and GitHub can't say who's in it:
        // no answer isn't a no, so both reviews stay.
        poller.set_config(config_with(
            "[runner]\nauto_review_authors = [\"org/backend\"]\n",
        ));
        poller.github().members_down.set(true);
        poller.extras().await.unwrap();
        assert_eq!(queued(&poller), [1, 2]);
        assert!(stored_flag(&poller, &login));

        // With the members: alice isn't listed any more, erin is.
        poller.github().members_down.set(false);
        poller
            .github()
            .members
            .borrow_mut()
            .insert(team.clone(), vec!["erin".into()]);
        poller.extras().await.unwrap();
        assert_eq!(queued(&poller), [2]);
        assert!(!stored_flag(&poller, &login));
        assert!(stored_flag(&poller, &member));

        // Erin leaves the team.
        poller
            .github()
            .members
            .borrow_mut()
            .insert(team.clone(), vec![]);
        poller.extras().await.unwrap();
        assert!(queued(&poller).is_empty());
        assert!(!stored_flag(&poller, &member));

        // A flip to listed waits for the PR's next refresh, which raises it.
        poller
            .github()
            .members
            .borrow_mut()
            .insert(team, vec!["zed".into()]);
        poller.extras().await.unwrap();
        assert!(!stored_flag(&poller, &stranger));
        let refreshed = poller.refresh(&stranger).await.unwrap().unwrap();
        assert!(matches!(
            refreshed.triggers.as_slice(),
            [Trigger::AuthorListed { .. }]
        ));
    }

    #[tokio::test]
    async fn listed_author_unlisted_after_the_sync_closed_it_drops_queued_reviews() {
        let team = TeamRef::new("org", "backend");
        let pr = key("org/a", 1);
        let github = FakeGithub::default();
        github
            .prs
            .borrow_mut()
            .insert(pr.clone(), snapshot(&pr, "alice", &[]));
        let mut poller = poller(github);
        poller.set_config(config_with("[runner]\nauto_review_authors = [\"alice\"]\n"));
        let refreshed = poller.refresh(&pr).await.unwrap().unwrap();
        let request = ReviewRequest {
            key: pr.clone(),
            author: "alice".into(),
            profile: refreshed.profile,
            head_sha: "h1".into(),
            base_sha: "b".into(),
            trigger: ReviewTrigger::Requested,
        };
        poller.store_mut().queue_review(&request).unwrap();

        // Only the team lists now, and its members can't be read: unknown.
        poller.set_config(config_with(
            "[runner]\nauto_review_authors = [\"org/backend\"]\n",
        ));
        poller.github().members_down.set(true);
        poller.extras().await.unwrap();
        // The sync can't search for her, so it leaves the PR open.
        poller.sync().await.unwrap();
        assert_eq!(poller.store().owed_reviews("me", None).unwrap().len(), 1);
        // Closed all the same, as by a sync before that.
        poller.store_mut().keep_open(&[]).unwrap();
        assert!(poller.store().owed_reviews("me", None).unwrap().is_empty());
        let queued = |poller: &Poller<FakeGithub>| poller.store().queued_reviews().unwrap().len();
        assert_eq!(queued(&poller), 1);

        // The members arrive without her: the answer is no, closed or not.
        poller.github().members_down.set(false);
        poller
            .github()
            .members
            .borrow_mut()
            .insert(team, vec!["erin".into()]);
        poller.extras().await.unwrap();
        assert_eq!(queued(&poller), 0);
    }

    #[tokio::test]
    async fn listed_author_of_an_unknown_team_stays_open_until_its_known() {
        let team = TeamRef::new("org", "backend");
        let (open, merged) = (key("org/a", 1), key("org/a", 2));
        let github = FakeGithub::default();
        for pr in [&open, &merged] {
            let snap = snapshot(pr, "alice", &[]);
            github.prs.borrow_mut().insert(pr.clone(), snap);
        }
        let members = HashMap::from([(team, vec!["alice".to_owned()])]);
        github.members.replace(members);
        let config = config_with("[runner]\nauto_review_authors = [\"org/backend\"]\n");
        let mut poller = poller(github);
        poller.set_config(config);
        poller.extras().await.unwrap();
        for pr in [&open, &merged] {
            poller.refresh(pr).await.unwrap().unwrap();
        }
        let owed = |poller: &Poller<FakeGithub>| -> Vec<u32> {
            let owed = poller.store().owed_reviews("me", None).unwrap();
            owed.into_iter().map(|pr| pr.key.number).collect()
        };

        // As after a restart whose first lookup fails.
        poller.members = Arc::default();
        poller.github().members_down.set(true);
        poller.extras().await.unwrap();
        let found = poller.sync().await.unwrap();
        assert_eq!(found.listed, [open.clone(), merged.clone()]);
        assert_eq!(owed(&poller), [1, 2]);

        // Their refresh closes one that did.
        poller.github().closed.borrow_mut().insert(merged, true);
        for pr in &found.listed {
            poller.refresh(pr).await.unwrap();
        }
        assert_eq!(owed(&poller), [1]);
        assert_eq!(poller.sync().await.unwrap().listed, [open]);

        // Once the members are known, the search says what's open.
        poller.github().members_down.set(false);
        poller.extras().await.unwrap();
        assert!(poller.sync().await.unwrap().listed.is_empty());
        assert!(owed(&poller).is_empty());
    }

    #[tokio::test]
    async fn listed_author_of_a_renamed_profile_is_dropped_and_raised_again() {
        let pr = key("org/repo", 1);
        let github = FakeGithub::default();
        let snap = snapshot(&pr, "alice", &[]);
        github.prs.borrow_mut().insert(pr.clone(), snap);
        let named = |name: &str| {
            let text = format!(
                "[profile.{name}]\nrepos = [{{ github = \"org\" }}]\n\
                 auto_review_authors = [\"alice\"]\n"
            );
            Config::parse(&text, Path::new("/"), &NoCheckouts).unwrap()
        };
        let mut poller = poller(github);
        poller.set_config(named("old"));
        poller.refresh(&pr).await.unwrap().unwrap();
        let request = poller.store().review_request(&pr).unwrap().unwrap();
        poller.store_mut().queue_review(&request).unwrap();

        poller.set_config(named("new"));
        poller.extras().await.unwrap();
        assert!(poller.store().queued_reviews().unwrap().is_empty());
        let refreshed = poller.refresh(&pr).await.unwrap().unwrap();
        assert!(matches!(
            refreshed.triggers.as_slice(),
            [Trigger::AuthorListed { .. }]
        ));
        let request = poller.store().review_request(&pr).unwrap().unwrap();
        assert_eq!(request.profile, "new");
    }

    #[test]
    fn review_requests_are_refreshed_first_and_each_pr_once() {
        let mut queue = RefreshQueue::default();
        queue.push(key("org/a", 1), Priority::Notified);
        queue.push(key("org/b", 2), Priority::Involved);
        queue.push(key("org/z", 3), Priority::Requested);
        // Queued again: a more urgent priority wins, a less urgent one
        // changes nothing.
        queue.push(key("org/a", 1), Priority::Requested);
        queue.push(key("org/z", 3), Priority::Notified);
        // What the dashboard asks for goes before them all.
        queue.push(key("org/c", 4), Priority::Asked);
        assert_eq!(queue.len(), 4);
        let order: Vec<_> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(
            order,
            [
                (key("org/c", 4), Priority::Asked),
                (key("org/a", 1), Priority::Requested),
                (key("org/z", 3), Priority::Requested),
                (key("org/b", 2), Priority::Involved),
            ]
        );
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn prs_leave_the_open_set_when_closed_or_no_longer_found() {
        let requested = key("org/a", 1);
        let merged = key("org/b", 2);
        let github = FakeGithub::default();
        for pr in [&requested, &merged] {
            let mut snap = snapshot(pr, "alice", &[]);
            snap.review_requested = true;
            github.prs.borrow_mut().insert(pr.clone(), snap);
        }
        let mut poller = poller(github);
        poller.refresh(&requested).await.unwrap().unwrap();
        poller.refresh(&merged).await.unwrap().unwrap();
        let owed = |poller: &Poller<FakeGithub>| -> Vec<u32> {
            let owed = poller.store().owed_reviews("me", None).unwrap();
            owed.into_iter().map(|pr| pr.key.number).collect()
        };
        assert_eq!(owed(&poller), [1, 2]);

        // GitHub stops returning the merged PR.
        poller.github.prs.borrow_mut().remove(&merged);
        assert!(poller.refresh(&merged).await.unwrap().is_none());
        assert_eq!(owed(&poller), [1]);

        // A reconcile that no longer finds a PR closes it too.
        poller
            .github
            .searches
            .insert(searched(REVIEW_REQUESTED), vec![merged.clone()]);
        poller.reconcile().await.unwrap();
        assert_eq!(owed(&poller), Vec::<u32>::new());
    }

    #[test]
    fn searches_are_limited_to_the_window_by_day() {
        assert_eq!(
            recent(REVIEW_REQUESTED, Some("2026-09-09T16:33:51Z")),
            "review-requested:@me updated:>=2026-09-09"
        );
        assert_eq!(recent(INVOLVES, None), "involves:@me");
    }

    #[tokio::test]
    async fn prs_quiet_for_longer_than_the_window_are_ignored() {
        let old = key("org/a", 1);
        let github = FakeGithub::default();
        let mut snap = snapshot(&old, "alice", &[]);
        snap.review_requested = true;
        // The window starts 2026-09-09T16:33:51Z.
        snap.updated_at = Some("2026-09-09T16:33:50Z".into());
        github.prs.borrow_mut().insert(old.clone(), snap.clone());
        let mut poller = poller(github);
        assert!(poller.refresh(&old).await.unwrap().is_none());
        assert_eq!(poller.store().known(&old).unwrap(), None);

        snap.updated_at = Some("2026-09-09T16:33:51Z".into());
        poller.github.prs.borrow_mut().insert(old.clone(), snap);
        assert!(poller.refresh(&old).await.unwrap().is_some());

        // Without a window, any age counts.
        poller.set_config(config_with("[poll]\nupdated_within_days = 0"));
        assert_eq!(poller.window_start().unwrap(), None);
    }

    #[tokio::test]
    async fn a_window_picked_on_the_dashboard_wins_until_reset() {
        let mut poller = poller(FakeGithub::default());
        poller
            .store()
            .set_window_choice(Some(WindowChoice::Days(30)))
            .unwrap();
        assert_eq!(poller.window().unwrap(), Some(30));
        poller.reconcile().await.unwrap();
        poller
            .store()
            .set_window_choice(Some(WindowChoice::All))
            .unwrap();
        assert_eq!(poller.window_start().unwrap(), None);
        poller.reconcile().await.unwrap();
        poller.store().set_window_choice(None).unwrap();
        assert_eq!(poller.window().unwrap(), Some(14));
        assert_eq!(
            poller.github.searched.borrow()[..],
            [
                "review-requested:@me updated:>=2026-08-24",
                "involves:@me updated:>=2026-08-24",
                "review-requested:@me -author:@me updated:<2026-08-24 user:org",
                "author:@me updated:<2026-08-24 user:org",
                "review-requested:@me",
                "involves:@me",
            ]
        );
    }

    #[tokio::test]
    async fn a_reconcile_counts_what_the_window_hides() {
        let github = FakeGithub {
            counts: HashMap::from([
                (
                    "review-requested:@me -author:@me updated:<2026-09-09 user:org".to_owned(),
                    9,
                ),
                ("author:@me updated:<2026-09-09 user:org".to_owned(), 3),
            ]),
            ..FakeGithub::default()
        };
        let mut poller = poller(github);
        poller.reconcile().await.unwrap();
        assert_eq!(
            poller.store().hidden(List::Owed, Some(14)).unwrap(),
            Some(9)
        );
        assert_eq!(
            poller.store().hidden(List::Mine, Some(14)).unwrap(),
            Some(3)
        );
        // No window hides nothing, so nothing is counted.
        poller
            .store()
            .set_window_choice(Some(WindowChoice::All))
            .unwrap();
        let searches = poller.github.searched.borrow().len();
        poller.reconcile().await.unwrap();
        assert_eq!(poller.github.searched.borrow().len(), searches + 2);
    }

    #[tokio::test]
    async fn hidden_counts_add_up_over_a_scope_too_long_for_one_search() {
        let repos: Vec<String> = (0..40)
            .map(|i| format!("{{ github = \"elsewhere/repo-{i}\" }}"))
            .collect();
        let config = Config::parse(
            &format!("[profile.p]\nrepos = [{}]\n", repos.join(", ")),
            Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();
        let owed = chunked(
            "review-requested:@me -author:@me updated:<2026-09-09",
            &config.search_scope(),
        );
        assert!(owed.len() > 1);
        let counts = owed.iter().zip(1..).map(|(q, n)| (q.clone(), n)).collect();
        let github = FakeGithub {
            counts,
            ..FakeGithub::default()
        };
        let mut poller = Poller::new(
            github,
            Store::open_in_memory().unwrap(),
            config,
            "me".into(),
        )
        .with_clock(Arc::new(FixedClock));
        poller.reconcile().await.unwrap();
        let expected: u32 = (1..).take(owed.len()).sum();
        assert_eq!(
            poller.store().hidden(List::Owed, Some(14)).unwrap(),
            Some(expected)
        );
    }

    #[test]
    fn chunked_searches_cover_the_whole_scope_each_once() {
        let scope: Vec<String> = (0..40).map(|i| format!("repo:org/repo-{i}")).collect();
        let searches = chunked("author:@me updated:>=2026-09-09", &scope);
        assert!(searches.len() > 1);
        let mut covered = Vec::new();
        for q in &searches {
            assert!(q.len() + "is:open is:pr ".len() <= MAX_SEARCH, "{q}");
            let rest = q.strip_prefix("author:@me updated:>=2026-09-09 ").unwrap();
            covered.extend(rest.split(' ').map(String::from));
        }
        assert_eq!(covered, scope);
        assert_eq!(chunked("author:@me", &[]), ["author:@me"]);
        assert_eq!(
            chunked("author:@me", &["user:org".into(), "repo:o/r".into()]),
            ["author:@me user:org repo:o/r"]
        );
    }

    /// Refreshes a PR that requests review from `requested`, as a member of
    /// `mine`, and reports whether that counted as a request to you.
    async fn team_request_counts(requested: &str, mine: &[&str], filter: &str) -> bool {
        let team = |t: &str| {
            let (org, slug) = t.split_once('/').unwrap();
            TeamRef::new(org, slug)
        };
        let pr = key("org/other", 2);
        let mut snap = snapshot(&pr, "alice", &[]);
        snap.requested_teams = vec![team(requested)];
        let github = FakeGithub {
            teams: mine.iter().map(|t| team(t)).collect(),
            ..FakeGithub::default()
        };
        github.prs.borrow_mut().insert(pr.clone(), snap);
        let mut poller = Poller::new(
            github,
            Store::open_in_memory().unwrap(),
            config_with(filter),
            "me".into(),
        );
        poller.reconcile().await.unwrap();
        let refreshed = poller.refresh(&pr).await.unwrap().unwrap();
        matches!(
            refreshed.triggers.as_slice(),
            [Trigger::ReviewRequested { .. }]
        )
    }

    #[tokio::test]
    async fn team_requests_count_for_member_teams_the_filter_allows() {
        assert!(team_request_counts("org/core", &["org/core"], "").await);
        assert!(!team_request_counts("org/core", &["org/other"], "").await);
        let exclude = "[review_requests]\nteams = [\"*\", \"!core\"]";
        assert!(!team_request_counts("org/core", &["org/core"], exclude).await);
    }

    /// Refreshes a PR that a team's request once reached and your comment
    /// cleared, as a member of `mine`, and reports whether the store now has
    /// it as brought back.
    async fn cleared_request_is_stored(requested: &str, mine: &[&str], filter: &str) -> bool {
        let team = |t: &str| {
            let (org, slug) = t.split_once('/').unwrap();
            TeamRef::new(org, slug)
        };
        let pr = key("org/other", 2);
        let mut snap = snapshot(&pr, "alice", &[]);
        snap.request_events = vec![RequestEvent {
            at: "2026-01-01T00:00:00Z".into(),
            reviewer: RequestedReviewer::Team(team(requested)),
            removed: false,
        }];
        snap.reviews = vec![Review {
            id: "r1".into(),
            author: "me".into(),
            state: ReviewState::Commented,
            body: String::new(),
            submitted_at: "2026-01-01T01:00:00Z".into(),
            commit: None,
            by_bot: false,
        }];
        let github = FakeGithub {
            teams: mine.iter().map(|t| team(t)).collect(),
            ..FakeGithub::default()
        };
        github.prs.borrow_mut().insert(pr.clone(), snap);
        let mut poller = Poller::new(
            github,
            Store::open_in_memory().unwrap(),
            config_with(filter),
            "me".into(),
        );
        poller.reconcile().await.unwrap();
        let refreshed = poller.refresh(&pr).await.unwrap().unwrap();
        assert_eq!(
            refreshed.snapshot.asked_at.is_some(),
            poller
                .store()
                .owed_review(&pr, "me")
                .unwrap()
                .is_some_and(|owed| owed.request_cleared == Some(ClearedBy::You))
        );
        refreshed.snapshot.asked_at.is_some()
    }

    #[tokio::test]
    async fn a_team_request_is_asked_only_through_the_team_filter() {
        assert!(cleared_request_is_stored("org/core", &["org/core"], "").await);
        assert!(!cleared_request_is_stored("org/core", &["org/other"], "").await);
        let exclude = "[review_requests]\nteams = [\"*\", \"!core\"]";
        assert!(!cleared_request_is_stored("org/core", &["org/core"], exclude).await);
    }

    /// A PR by tails that asks a team of yours for review, as last changed
    /// inside [`FixedClock`]'s window.
    pub(crate) fn asks_your_team(pr: &PrKey) -> PrSnapshot {
        let mut snap = snapshot(pr, "tails", &[]);
        snap.requested_teams = vec![TeamRef::new("org", "rings")];
        snap.request_events = vec![RequestEvent {
            at: "2026-09-20T00:00:00Z".into(),
            reviewer: RequestedReviewer::Team(TeamRef::new("org", "rings")),
            removed: false,
        }];
        snap.updated_at = Some("2026-09-20T00:00:00Z".into());
        snap
    }

    /// `snap` once `by`'s review of `state` made GitHub drop the request.
    pub(crate) fn reviewed(mut snap: PrSnapshot, by: &str, state: ReviewState) -> PrSnapshot {
        snap.requested_teams.clear();
        snap.reviews.push(Review {
            id: format!("r{}", snap.reviews.len()),
            author: by.into(),
            state,
            body: String::new(),
            submitted_at: "2026-09-21T00:00:00Z".into(),
            commit: Some(snap.head_sha.clone()),
            by_bot: false,
        });
        snap
    }

    fn in_rings() -> FakeGithub {
        FakeGithub {
            teams: vec![TeamRef::new("org", "rings")],
            ..FakeGithub::default()
        }
    }

    /// A reconcile, then a refresh of each PR it returns, as `serve` does.
    /// Returns the PRs it returned that no search found, and the triggers.
    async fn cycle(poller: &mut Poller<FakeGithub>) -> (Vec<PrKey>, Vec<Trigger>) {
        poller.extras().await.unwrap();
        let found = poller.sync().await.unwrap();
        let mut triggers = Vec::new();
        let keys = [&found.requested, &found.involved, &found.unsettled];
        for key in keys.into_iter().flatten() {
            if let Some(refreshed) = poller.refresh(key).await.unwrap() {
                triggers.extend(refreshed.triggers);
            }
        }
        (found.unsettled, triggers)
    }

    fn put(poller: &Poller<FakeGithub>, snap: &PrSnapshot) {
        let mut prs = poller.github.prs.borrow_mut();
        prs.insert(snap.key.clone(), snap.clone());
    }

    fn owes(poller: &Poller<FakeGithub>, pr: &PrKey) -> bool {
        poller.store().owed_review(pr, "me").unwrap().is_some()
    }

    /// A poller that saw a team's request, and then no search finding the
    /// PR once sonic, in the team too, commented.
    async fn teammate_commented(pr: &PrKey) -> (Poller<FakeGithub>, PrSnapshot) {
        let asked = asks_your_team(pr);
        let mut poller = poller(in_rings());
        put(&poller, &asked);
        let search = searched(REVIEW_REQUESTED);
        poller.github.searches.insert(search, vec![pr.clone()]);
        cycle(&mut poller).await;
        poller.github.searches.clear();
        let commented = reviewed(asked, "sonic", ReviewState::Commented);
        put(&poller, &commented);
        (poller, commented)
    }

    #[tokio::test]
    async fn a_request_a_teammates_comment_cleared_stays_polled_and_owed() {
        let pr = key("org/loops", 2);
        let (mut poller, mut snap) = teammate_commented(&pr).await;
        // Nothing but the sync says the request went.
        for _ in 0..2 {
            assert_eq!(cycle(&mut poller).await, (vec![pr.clone()], vec![]));
            let owed = poller.store().owed_review(&pr, "me").unwrap().unwrap();
            assert_eq!(owed.request_cleared, Some(ClearedBy::Teammate));
        }
        // A push, or leaving draft, triggers nothing.
        snap.is_draft = true;
        put(&poller, &snap);
        cycle(&mut poller).await;
        snap.is_draft = false;
        snap.head_sha = "h2".into();
        put(&poller, &snap);
        assert_eq!(cycle(&mut poller).await, (vec![pr.clone()], vec![]));
        assert!(owes(&poller, &pr));
        // Outside the window it's neither polled nor listed as open.
        poller
            .store()
            .set_window_choice(Some(WindowChoice::Days(1)))
            .unwrap();
        assert_eq!(cycle(&mut poller).await, (vec![], vec![]));
        assert!(!owes(&poller, &pr));
    }

    #[tokio::test]
    async fn a_teammate_cleared_pr_dropped_before_comes_back_by_itself() {
        let pr = key("org/loops", 2);
        let (mut poller, _) = teammate_commented(&pr).await;
        poller.refresh(&pr).await.unwrap().unwrap();
        poller.store_mut().keep_open(&[]).unwrap();
        assert!(!owes(&poller, &pr));
        assert_eq!(cycle(&mut poller).await, (vec![pr.clone()], vec![]));
        assert!(owes(&poller, &pr));

        // One that merged meanwhile doesn't, and isn't asked about again.
        poller.store_mut().keep_open(&[]).unwrap();
        poller.github.closed.borrow_mut().insert(pr.clone(), true);
        assert_eq!(cycle(&mut poller).await.0, std::slice::from_ref(&pr));
        assert!(!owes(&poller, &pr));
        assert_eq!(cycle(&mut poller).await.0, []);
    }

    #[tokio::test]
    async fn a_verdict_your_review_or_a_withdrawal_ends_a_teammate_cleared_request() {
        let pr = key("org/loops", 2);
        for state in [ReviewState::Approved, ReviewState::ChangesRequested] {
            let (mut poller, snap) = teammate_commented(&pr).await;
            cycle(&mut poller).await;
            put(&poller, &reviewed(snap, "knuckles", state));
            cycle(&mut poller).await;
            assert!(!owes(&poller, &pr));
            assert_eq!(cycle(&mut poller).await.0, []);
        }

        let (mut poller, snap) = teammate_commented(&pr).await;
        cycle(&mut poller).await;
        let mut withdrawn = snap.clone();
        withdrawn.request_events.push(RequestEvent {
            at: "2026-09-22T00:00:00Z".into(),
            removed: true,
            ..snap.request_events[0].clone()
        });
        put(&poller, &withdrawn);
        cycle(&mut poller).await;
        assert!(!owes(&poller, &pr));
        assert_eq!(cycle(&mut poller).await.0, []);

        // Yours: it's a PR you review now, which the search for PRs that
        // involve you finds.
        let (mut poller, snap) = teammate_commented(&pr).await;
        cycle(&mut poller).await;
        put(&poller, &reviewed(snap, "me", ReviewState::Commented));
        poller.refresh(&pr).await.unwrap().unwrap();
        let owed = poller.store().owed_review(&pr, "me").unwrap().unwrap();
        assert_eq!(owed.request_cleared, Some(ClearedBy::You));
        assert_eq!(cycle(&mut poller).await.0, []);
    }

    /// `poller` after a restart: only what's stored is known.
    fn restarted(poller: Poller<FakeGithub>) -> Poller<FakeGithub> {
        poller_over(poller.github, poller.store, config())
    }

    #[tokio::test]
    async fn a_failed_team_lookup_at_start_keeps_a_teammate_cleared_request() {
        let pr = key("org/loops", 2);
        let (mut poller, _) = teammate_commented(&pr).await;
        cycle(&mut poller).await;
        // The teams saved before the restart count before any lookup.
        let mut poller = restarted(poller);
        assert!(poller.teams.contains(&TeamRef::new("org", "rings")));
        poller.github.teams_down.set(true);
        cycle(&mut poller).await;
        assert!(owes(&poller, &pr));

        // Being in no team is known too, a restart later as well: leaving
        // it takes effect.
        poller.github.teams_down.set(false);
        poller.github.teams.clear();
        poller.extras().await.unwrap();
        let mut poller = restarted(poller);
        poller.refresh(&pr).await.unwrap().unwrap();
        assert!(!owes(&poller, &pr));
        assert_eq!(cycle(&mut poller).await.0, []);
    }

    /// As on the first start of a version that saves your teams, when
    /// GitHub won't list them.
    #[tokio::test]
    async fn teams_never_known_forget_no_request_on_record() {
        let pr = key("org/loops", 2);
        let asked = asks_your_team(&pr);
        let mut store = Store::open_in_memory().unwrap();
        let mut known = asked.clone();
        known.review_requested = true;
        known.asked_at = Some("2026-09-20T00:00:00Z".into());
        store.record_summary(&known, "me", "default", &[]).unwrap();
        let mut poller = poller_over(FakeGithub::default(), store, config());
        poller.github.teams_down.set(true);

        // Still pending, it's still a request to you, and no new one.
        put(&poller, &asked);
        assert_eq!(cycle(&mut poller).await, (vec![pr.clone()], vec![]));
        let owed = poller.store().owed_review(&pr, "me").unwrap().unwrap();
        assert!(owed.review_requested);
        assert_eq!(owed.request_cleared, None);

        let mut snap = reviewed(asked, "sonic", ReviewState::Commented);
        put(&poller, &snap);
        cycle(&mut poller).await;
        let owed = poller.store().owed_review(&pr, "me").unwrap().unwrap();
        assert_eq!(owed.request_cleared, Some(ClearedBy::Teammate));

        // A withdrawal is one whoever's in the team.
        snap.request_events.push(RequestEvent {
            at: "2026-09-22T00:00:00Z".into(),
            removed: true,
            ..snap.request_events[0].clone()
        });
        put(&poller, &snap);
        cycle(&mut poller).await;
        assert!(!owes(&poller, &pr));
    }

    /// GitHub gives requests made together one time, so it can't say which
    /// of the teams asked then is yours.
    #[tokio::test]
    async fn teams_never_known_take_no_team_asked_with_yours_for_a_new_request() {
        let pr = key("org/loops", 2);
        let zone = TeamRef::new("org", "zone");
        let mut both = asks_your_team(&pr);
        both.requested_teams.push(zone.clone());
        both.request_events.push(RequestEvent {
            reviewer: RequestedReviewer::Team(zone.clone()),
            ..both.request_events[0].clone()
        });
        let recorded = |snap: &PrSnapshot, review_requested: bool| {
            let mut known = snap.clone();
            known.review_requested = review_requested;
            known.asked_at = Some("2026-09-20T00:00:00Z".into());
            let mut store = Store::open_in_memory().unwrap();
            store.record_summary(&known, "me", "default", &[]).unwrap();
            let poller = poller_over(FakeGithub::default(), store, config());
            poller.github.teams_down.set(true);
            poller
        };

        // Yours was cleared, and zone's is pending: as last recorded.
        let mut cleared = reviewed(both.clone(), "sonic", ReviewState::Commented);
        cleared.requested_teams = vec![zone.clone()];
        for was_requested in [false, true] {
            let mut poller = recorded(&both, was_requested);
            put(&poller, &cleared);
            for _ in 0..2 {
                assert_eq!(cycle(&mut poller).await, (vec![pr.clone()], vec![]));
                let owed = poller.store().owed_review(&pr, "me").unwrap().unwrap();
                assert_eq!(owed.review_requested, was_requested);
                let by = (!was_requested).then_some(ClearedBy::Teammate);
                assert_eq!(owed.request_cleared, by);
            }
            // Nor is asking zone again a request to you.
            let mut again = cleared.clone();
            again.request_events.push(RequestEvent {
                at: "2026-09-22T00:00:00Z".into(),
                ..both.request_events[1].clone()
            });
            put(&poller, &again);
            let refreshed = poller.refresh(&pr).await.unwrap().unwrap();
            assert_eq!(refreshed.triggers, []);
            assert_eq!(
                refreshed.snapshot.asked_at.as_deref(),
                Some("2026-09-20T00:00:00Z")
            );
        }

        // You were asked by name with zone, and then no longer.
        let mut named = both;
        named.requested_teams = vec![zone];
        named.request_events[0].reviewer = RequestedReviewer::User("Me".into());
        let mut poller = recorded(&named, true);
        named.request_events.push(RequestEvent {
            at: "2026-09-22T00:00:00Z".into(),
            removed: true,
            ..named.request_events[0].clone()
        });
        put(&poller, &named);
        assert_eq!(cycle(&mut poller).await, (vec![pr.clone()], vec![]));
        assert!(!owes(&poller, &pr));
        assert_eq!(poller.store().asked_at(&pr).unwrap(), None);
        assert_eq!(cycle(&mut poller).await.0, []);
    }

    /// One whose request went before anyone reviewed isn't polled, so only
    /// a start or a new config finds the review a teammate left since.
    #[tokio::test]
    async fn a_teammates_review_after_the_request_went_is_found_at_the_next_start() {
        let pr = key("org/loops", 2);
        let (mut poller, commented) = teammate_commented(&pr).await;
        let mut gone = commented.clone();
        gone.reviews.clear();
        put(&poller, &gone);
        assert_eq!(cycle(&mut poller).await.0, std::slice::from_ref(&pr));
        assert!(!owes(&poller, &pr));
        assert_eq!(cycle(&mut poller).await.0, []);

        // Asked about once, with still no review.
        let mut poller = restarted(poller);
        assert_eq!(cycle(&mut poller).await.0, std::slice::from_ref(&pr));
        assert_eq!(cycle(&mut poller).await.0, []);
        put(&poller, &commented);
        assert_eq!(cycle(&mut poller).await.0, []);

        poller.set_config(config());
        assert_eq!(cycle(&mut poller).await, (vec![pr.clone()], vec![]));
        assert!(owes(&poller, &pr));
        assert_eq!(cycle(&mut poller).await.0, [pr]);
    }

    /// Its saved teams count as never known: a request to one that isn't on
    /// record isn't yours, and one on record is kept until yours are listed.
    #[tokio::test]
    async fn another_accounts_saved_teams_arent_used() {
        let pr = key("org/loops", 2);
        let (mut poller, _) = teammate_commented(&pr).await;
        cycle(&mut poller).await;
        // The next start is as another account, whose lookup fails.
        let (github, store) = (poller.github, poller.store);
        github.teams_down.set(true);
        let mut poller = Poller::new(github, store, config(), "knuckles".into())
            .with_clock(Arc::new(FixedClock));
        assert!(poller.teams.is_empty() && !poller.teams_known);
        let other = key("org/loops", 3);
        put(&poller, &asks_your_team(&other));
        let refreshed = poller.refresh(&other).await.unwrap().unwrap();
        assert_eq!(refreshed.triggers, []);
        assert_eq!(refreshed.snapshot.asked_at, None);
        let owed = |poller: &Poller<FakeGithub>| {
            let owed = poller.store().owed_review(&pr, "knuckles").unwrap();
            owed.and_then(|owed| owed.request_cleared)
        };
        assert_eq!(cycle(&mut poller).await, (vec![pr.clone()], vec![]));
        assert_eq!(owed(&poller), Some(ClearedBy::Teammate));

        // Once its own are listed, only they count, on its next start too.
        poller.github.teams_down.set(false);
        poller.github.teams.clear();
        cycle(&mut poller).await;
        assert_eq!(owed(&poller), None);
        assert_eq!(poller.store().teams("knuckles").unwrap(), Some(vec![]));
        assert_eq!(poller.store().teams("me").unwrap(), None);
    }

    /// A PR that moved out of the paths a profile covers is let go, though
    /// its refresh records nothing, and comes back once a config covers it.
    #[tokio::test]
    async fn an_unsettled_request_no_profile_covers_is_let_go() {
        let covering = |paths: &str| {
            Config::parse(
                &format!(
                    "[profile.ring]\nrepos = [{{ github = \"org/loops\", paths = [{paths}] }}]"
                ),
                Path::new("/"),
                &NoCheckouts,
            )
            .unwrap()
        };
        let pr = key("org/loops", 2);
        for pending in [false, true] {
            let (poller, mut snap) = teammate_commented(&pr).await;
            let mut poller = poller_over(poller.github, poller.store, covering("\"ring/**\""));
            snap.files = Some(vec!["ring/a.rs".into()]);
            put(&poller, &snap);
            if !pending {
                // Recorded as cleared; else it's last seen as pending.
                cycle(&mut poller).await;
            }
            snap.files = Some(vec!["docs/a.md".into()]);
            put(&poller, &snap);
            // Asked about once more, then no longer polled or listed.
            assert_eq!(cycle(&mut poller).await.0, std::slice::from_ref(&pr));
            assert_eq!(cycle(&mut poller).await.0, []);
            assert!(!owes(&poller, &pr));

            poller.set_config(covering("\"ring/**\", \"docs/**\""));
            assert_eq!(cycle(&mut poller).await.0, std::slice::from_ref(&pr));
            assert!(owes(&poller, &pr));
            assert_eq!(cycle(&mut poller).await.0, std::slice::from_ref(&pr));
        }
    }

    #[tokio::test]
    async fn refresh_uses_files_to_pick_the_profile() {
        let pr = key("org/repo", 1);
        let github = FakeGithub::default();
        github
            .prs
            .borrow_mut()
            .insert(pr.clone(), snapshot(&pr, "alice", &["ring/a.rs"]));
        let mut poller = poller(github);
        assert_eq!(poller.refresh(&pr).await.unwrap().unwrap().profile, "ring");
    }

    #[tokio::test]
    async fn second_refresh_sees_new_replies() {
        let pr = key("org/other", 3);
        let mut snap = snapshot(&pr, "alice", &[]);
        snap.threads[0].comments.push(Comment {
            id: "c1".into(),
            author: "me".into(),
            body: "q".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        });
        let github = FakeGithub::default();
        github.prs.borrow_mut().insert(pr.clone(), snap.clone());
        let mut poller = poller(github);
        assert_eq!(poller.refresh(&pr).await.unwrap().unwrap().triggers, []);

        snap.threads[0].comments.push(Comment {
            id: "c2".into(),
            author: "alice".into(),
            body: "a".into(),
            created_at: "2026-01-02T00:00:00Z".into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        });
        poller.github.prs.borrow_mut().insert(pr.clone(), snap);
        let triggers = poller.refresh(&pr).await.unwrap().unwrap().triggers;
        assert!(matches!(triggers.as_slice(), [Trigger::Reply { .. }]));
        assert_eq!(poller.store().events().unwrap().len(), 1);
    }

    fn comment(id: &str, author: &str) -> Comment {
        Comment {
            id: id.into(),
            author: author.into(),
            body: "b".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        }
    }

    /// The refresh the dashboard asks for after it posts finds only what
    /// you posted, which raises nothing.
    #[tokio::test]
    async fn what_you_post_raises_no_triggers() {
        let theirs = key("org/other", 3);
        let mut owed = snapshot(&theirs, "alice", &[]);
        owed.review_requested = true;
        owed.threads.push(Thread {
            id: "t1".into(),
            path: Some("src/lib.rs".into()),
            line: Some(3),
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![comment("c1", "bob")],
            first_id: None,
            complete: false,
        });
        let mine = key("org/mine", 4);
        let mut own = snapshot(&mine, "me", &[]);
        own.threads[0].comments.push(comment("c2", "alice"));
        let github = FakeGithub::default();
        github.prs.borrow_mut().insert(theirs.clone(), owed.clone());
        github.prs.borrow_mut().insert(mine.clone(), own.clone());
        let mut poller = poller(github);
        let first = poller.refresh(&theirs).await.unwrap().unwrap().triggers;
        assert!(matches!(
            first.as_slice(),
            [Trigger::ReviewRequested { .. }]
        ));
        assert_eq!(poller.refresh(&mine).await.unwrap().unwrap().triggers, []);

        // A review with an inline comment and a reply in bob's thread,
        // which clears the request, and a 👍 on bob's comment.
        owed.review_requested = false;
        owed.reviews.push(Review {
            id: "r1".into(),
            author: "me".into(),
            state: ReviewState::Commented,
            body: "Mostly fine.".into(),
            submitted_at: "2026-01-02T00:00:00Z".into(),
            commit: Some("h1".into()),
            by_bot: false,
        });
        owed.threads[1].comments[0].reacted_at = Some("2026-01-02T00:00:00Z".into());
        owed.threads[1].comments.push(comment("c3", "me"));
        owed.threads.push(Thread {
            id: "t2".into(),
            path: Some("src/lib.rs".into()),
            line: Some(9),
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![comment("c4", "me")],
            first_id: None,
            complete: false,
        });
        // On your own PR, a reply to alice and a 👍 on her comment.
        own.threads[0].comments[0].reacted_at = Some("2026-01-02T00:00:00Z".into());
        own.threads[0].comments.push(comment("c5", "me"));
        poller.github.prs.borrow_mut().insert(theirs.clone(), owed);
        poller.github.prs.borrow_mut().insert(mine.clone(), own);
        assert_eq!(poller.refresh(&theirs).await.unwrap().unwrap().triggers, []);
        assert_eq!(poller.refresh(&mine).await.unwrap().unwrap().triggers, []);
    }

    #[tokio::test]
    async fn notifications_outside_the_window_fetch_nothing() {
        let old = |i: u32| Notification {
            id: i.to_string(),
            reason: "comment".into(),
            // The window starts 2026-09-09T16:33:51Z.
            updated_at: "2026-09-09T16:33:50Z".into(),
            pr: Some(key("org/repo", i)),
        };
        let mut notifications: Vec<Notification> = (1..=1000).map(old).collect();
        notifications.push(Notification {
            updated_at: "2026-09-20T00:00:00Z".into(),
            ..old(1001)
        });
        let github = FakeGithub {
            notifications,
            ..FakeGithub::default()
        };
        let mut poller = poller(github);
        let (keys, _) = poller.poll_notifications().await.unwrap();
        assert_eq!(keys, [key("org/repo", 1001)]);
        for key in &keys {
            poller.refresh(key).await.unwrap();
        }
        assert_eq!(*poller.github.fetched.borrow(), keys);
        // Last-Modified still moves on, so the old ones aren't seen again.
        assert_eq!(
            poller
                .store()
                .poll_state(LAST_MODIFIED_KEY)
                .unwrap()
                .as_deref(),
            Some("lm-1")
        );
    }

    /// Quiet since before the window, which starts 2026-09-09T16:33:51Z.
    fn quiet_pr(key: &PrKey) -> PrSnapshot {
        let mut snap = snapshot(key, "alice", &[]);
        snap.updated_at = Some("2026-01-01T00:00:00Z".into());
        snap
    }

    #[tokio::test]
    async fn by_url_fetch_stores_and_pins_a_pr_outside_the_window() {
        let pr = key("org/other", 7);
        let github = FakeGithub::default();
        github.prs.borrow_mut().insert(pr.clone(), quiet_pr(&pr));
        let mut poller = poller(github);
        // A refresh leaves it alone for being quiet.
        assert!(poller.refresh(&pr).await.unwrap().is_none());
        assert!(poller.store().known(&pr).unwrap().is_none());

        let Fetched::Stored(stored) = poller.fetch_pinned(&pr).await.unwrap() else {
            panic!("not stored");
        };
        assert_eq!(stored.profile, "default");
        assert_eq!(
            poller.store().pinned_prs().unwrap(),
            std::slice::from_ref(&pr)
        );
        // It's a review you owe whatever the window, and its head is
        // pending a `.claude` check.
        assert!(poller.store().owed_review(&pr, "me").unwrap().is_some());
        let hold = poller.store().claude_hold(&pr).unwrap().unwrap();
        assert_eq!(hold.head, sanic_core::hold::HeadCheck::Pending);

        // Pinned, refreshes keep it up to date, quiet or not.
        assert!(poller.refresh(&pr).await.unwrap().is_some());
        assert_eq!(
            poller.store().pinned_prs().unwrap(),
            std::slice::from_ref(&pr)
        );

        // No profile covers it any more: it's unpinned.
        let config = Config::parse(
            "[profile.other]\nrepos = [{ github = \"other\" }]\n",
            Path::new("/"),
            &NoCheckouts,
        )
        .unwrap();
        poller.set_config(config);
        assert!(poller.refresh(&pr).await.unwrap().is_none());
        assert!(poller.store().pinned_prs().unwrap().is_empty());
    }

    #[tokio::test]
    async fn label_quiet_member_is_recorded_and_its_merge_closes_the_group() {
        let (member, stranger) = (key("org/other", 7), key("org/other", 8));
        let github = FakeGithub::default();
        for pr in [&member, &stranger] {
            github.prs.borrow_mut().insert(pr.clone(), quiet_pr(pr));
        }
        let mut poller = poller(github);
        // As intake leaves a pasted PR: stored, in a group, polled whatever its age.
        let label = {
            let store = poller.store_mut();
            let (label, _) = store
                .create_or_reuse_label(
                    &LabelName::parse("paste").unwrap(),
                    None,
                    sanic_store::LabelKind::Review,
                )
                .unwrap();
            store
                .record_whole_labelled(&quiet_pr(&member), None, "me", "default", &[], Some(label))
                .unwrap();
            label
        };
        assert!(poller.store().is_pinned(&member).unwrap());

        // A push to the quiet member is recorded; a quiet stranger is skipped.
        let mut pushed = quiet_pr(&member);
        pushed.head_sha = "h2".into();
        poller
            .github()
            .prs
            .borrow_mut()
            .insert(member.clone(), pushed);
        assert!(poller.refresh(&member).await.unwrap().is_some());
        assert!(poller.refresh(&stranger).await.unwrap().is_none());
        assert_eq!(
            poller.store().known(&member).unwrap().unwrap().head_sha,
            "h2"
        );
        assert!(poller.store().known(&stranger).unwrap().is_none());

        // Its merge is seen and recorded, and the group, now settled, closes.
        poller
            .github()
            .closed
            .borrow_mut()
            .insert(member.clone(), true);
        assert!(poller.refresh(&member).await.unwrap().is_none());
        assert_eq!(
            poller.store().closed_as(&member).unwrap(),
            Some(ClosedAs::Merged)
        );
        assert!(poller.store().pinned_prs().unwrap().is_empty());
        let group = poller.store().label(label).unwrap().unwrap();
        assert!(!group.is_open());
        assert_eq!(group.closed_why, Some(sanic_store::ClosedWhy::Done));
    }

    #[tokio::test]
    async fn by_url_fetch_refuses_closed_and_unmatched_prs() {
        let (closed, unmatched) = (key("org/other", 1), key("elsewhere/x", 2));
        let merged = key("org/other", 3);
        let github = FakeGithub::default();
        github.closed.borrow_mut().insert(merged.clone(), true);
        github
            .prs
            .borrow_mut()
            .insert(unmatched.clone(), quiet_pr(&unmatched));
        let mut poller = poller(github);
        // The fake has no such PR: closed, merged, gone or not visible.
        assert!(matches!(
            poller.fetch_pinned(&closed).await.unwrap(),
            Fetched::NotOpen
        ));
        assert!(poller.store().closed_at(&closed).unwrap().is_some());
        assert!(matches!(
            poller.fetch_pinned(&merged).await.unwrap(),
            Fetched::NotOpen
        ));
        assert!(poller.store().closed_at(&merged).unwrap().is_some());
        assert!(matches!(
            poller.fetch_pinned(&unmatched).await.unwrap(),
            Fetched::NoProfile
        ));
        for pr in [&closed, &merged, &unmatched] {
            assert!(poller.store().known(pr).unwrap().is_none(), "{pr}");
        }
        assert!(poller.store().pinned_prs().unwrap().is_empty());

        // Past the cap, nothing more is stored.
        for number in 100..100 + sanic_store::MAX_PINNED {
            let pr = key("org/other", number);
            poller
                .github()
                .prs
                .borrow_mut()
                .insert(pr.clone(), quiet_pr(&pr));
            assert!(matches!(
                poller.fetch_pinned(&pr).await.unwrap(),
                Fetched::Stored(_)
            ));
        }
        let over = key("org/other", 1000);
        poller
            .github()
            .prs
            .borrow_mut()
            .insert(over.clone(), quiet_pr(&over));
        assert!(matches!(
            poller.fetch_pinned(&over).await.unwrap(),
            Fetched::Full
        ));
        assert!(poller.store().known(&over).unwrap().is_none());
        assert_eq!(
            poller.store().pinned_prs().unwrap().len(),
            sanic_store::MAX_PINNED as usize
        );
    }

    #[tokio::test]
    async fn by_url_notifications_of_pinned_prs_are_kept_whatever_their_age() {
        let (pinned, other) = (key("org/other", 1), key("org/other", 2));
        let old = |pr: &PrKey| Notification {
            id: pr.number.to_string(),
            reason: "comment".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            pr: Some(pr.clone()),
        };
        let github = FakeGithub {
            notifications: vec![old(&pinned), old(&other)],
            ..FakeGithub::default()
        };
        github
            .prs
            .borrow_mut()
            .insert(pinned.clone(), quiet_pr(&pinned));
        let mut poller = poller(github);
        poller.fetch_pinned(&pinned).await.unwrap();
        let (keys, _) = poller.poll_notifications().await.unwrap();
        assert_eq!(keys, [pinned]);
    }

    #[tokio::test]
    async fn a_pr_found_closed_is_only_refetched_for_newer_notifications() {
        let closed = key("org/repo", 5);
        let notified = |updated_at: &str| Notification {
            id: "n".into(),
            reason: "comment".into(),
            updated_at: updated_at.into(),
            pr: Some(closed.clone()),
        };
        // The fake has no such PR, so a refresh finds it closed at the
        // clock's 2026-09-23T16:33:51Z.
        let mut poller = poller(FakeGithub {
            notifications: vec![notified("2026-09-23T16:00:00Z")],
            ..FakeGithub::default()
        });
        let (keys, _) = poller.poll_notifications().await.unwrap();
        assert_eq!(keys, std::slice::from_ref(&closed));
        assert!(poller.refresh(&closed).await.unwrap().is_none());
        assert_eq!(poller.github.fetched.borrow().len(), 1);

        // The same notification again: nothing to fetch.
        let (keys, _) = poller.poll_notifications().await.unwrap();
        assert!(keys.is_empty());
        // Newer activity (it may have been reopened) is looked at.
        poller.github.notifications = vec![notified("2026-09-23T17:00:00Z")];
        let (keys, _) = poller.poll_notifications().await.unwrap();
        assert_eq!(keys, std::slice::from_ref(&closed));

        // Found open, even too quiet to record, it's forgotten.
        let mut snap = snapshot(&closed, "alice", &[]);
        snap.updated_at = Some("2026-09-01T00:00:00Z".into());
        poller.github.prs.borrow_mut().insert(closed.clone(), snap);
        assert!(poller.refresh(&closed).await.unwrap().is_none());
        assert_eq!(poller.store().closed_at(&closed).unwrap(), None);
        // Too quiet to record, so it was never tracked.
        assert!(poller.store().known(&closed).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_refresh_records_merged_closed_and_gone_then_reopened() {
        let pr = key("org/other", 5);
        let mut snap = snapshot(&pr, "alice", &[]);
        snap.review_requested = true;
        let github = FakeGithub::default();
        github.prs.borrow_mut().insert(pr.clone(), snap);
        let mut poller = poller(github);
        assert!(poller.refresh(&pr).await.unwrap().is_some());
        assert_eq!(poller.store().owed_reviews("me", None).unwrap().len(), 1);
        assert_eq!(poller.store().closed_as(&pr).unwrap(), None);

        // The fake answers `closed` ahead of `prs`, and nothing for gone.
        let gone = poller.github.prs.borrow_mut().remove(&pr).unwrap();
        for (merged, want) in [
            (Some(true), ClosedAs::Merged),
            (Some(false), ClosedAs::Closed),
            (None, ClosedAs::Gone),
        ] {
            poller.github.closed.borrow_mut().clear();
            if let Some(merged) = merged {
                poller.github.closed.borrow_mut().insert(pr.clone(), merged);
            }
            assert!(poller.refresh(&pr).await.unwrap().is_none(), "{want:?}");
            assert!(poller.store().owed_reviews("me", None).unwrap().is_empty());
            assert_eq!(poller.store().closed_as(&pr).unwrap(), Some(want));
            assert!(poller.store().closed_at(&pr).unwrap().is_some());
        }

        // Found open again but too quiet to record: still forgotten.
        poller.github.closed.borrow_mut().clear();
        let mut quiet = gone.clone();
        quiet.updated_at = Some("2026-01-01T00:00:00Z".into());
        poller.github.prs.borrow_mut().insert(pr.clone(), quiet);
        assert!(poller.refresh(&pr).await.unwrap().is_none());
        assert_eq!(poller.store().closed_as(&pr).unwrap(), None);
        assert_eq!(poller.store().closed_at(&pr).unwrap(), None);

        // Closed again, then open and recent.
        poller.github.prs.borrow_mut().remove(&pr);
        assert!(poller.refresh(&pr).await.unwrap().is_none());
        assert_eq!(poller.store().closed_as(&pr).unwrap(), Some(ClosedAs::Gone));
        poller.github.prs.borrow_mut().insert(pr.clone(), gone);
        assert!(poller.refresh(&pr).await.unwrap().is_some());
        assert_eq!(poller.store().owed_reviews("me", None).unwrap().len(), 1);
        assert_eq!(poller.store().closed_as(&pr).unwrap(), None);
        assert_eq!(poller.store().closed_at(&pr).unwrap(), None);
    }

    #[tokio::test]
    async fn notifications_resume_from_last_modified() {
        let github = FakeGithub {
            notifications: vec![
                Notification {
                    id: "1".into(),
                    reason: "comment".into(),
                    updated_at: "2026-09-20T00:00:00Z".into(),
                    pr: Some(key("org/repo", 1)),
                },
                Notification {
                    id: "2".into(),
                    reason: "comment".into(),
                    updated_at: "2026-09-20T00:00:00Z".into(),
                    pr: Some(key("elsewhere/x", 1)),
                },
            ],
            ..FakeGithub::default()
        };
        let mut poller = poller(github);
        let (keys, _) = poller.poll_notifications().await.unwrap();
        assert_eq!(keys, [key("org/repo", 1)]);
        poller.poll_notifications().await.unwrap();
        assert_eq!(
            *poller.github.seen_since.borrow(),
            [None, Some("lm-1".into())]
        );
    }

    /// A fake answering for a mix of PRs: open ones (one with the files a
    /// path-scoped profile reads, one requesting your review), merged,
    /// closed and gone ones.
    fn mixed_github() -> (FakeGithub, Vec<PrKey>) {
        let github = FakeGithub::default();
        let mut keys = Vec::new();
        for n in 1..=4 {
            let pr = key("org/other", n);
            let mut snap = snapshot(&pr, "alice", &[]);
            snap.review_requested = n % 2 == 0;
            github.prs.borrow_mut().insert(pr.clone(), snap);
            keys.push(pr);
        }
        let ring = key("org/repo", 5);
        github
            .prs
            .borrow_mut()
            .insert(ring.clone(), snapshot(&ring, "alice", &["ring/a.rs"]));
        keys.push(ring);
        let (merged, closed, gone) = (
            key("org/other", 6),
            key("org/other", 7),
            key("org/other", 8),
        );
        github.closed.borrow_mut().insert(merged.clone(), true);
        github.closed.borrow_mut().insert(closed.clone(), false);
        keys.extend([merged, closed, gone]);
        (github, keys)
    }

    /// What a refresh left: its result, and what the store has of the PR.
    fn outcome(
        poller: &Poller<FakeGithub>,
        key: &PrKey,
        refreshed: Result<Option<Refreshed>, ApiError>,
    ) -> String {
        let refreshed = refreshed
            .unwrap()
            .map(|r| (r.snapshot, r.profile, r.triggers));
        let store = poller.store();
        format!(
            "{refreshed:?} {:?} {:?} {:?}",
            store.known(key).unwrap(),
            store.closed_as(key).unwrap(),
            store.closed_at(key).unwrap()
        )
    }

    #[tokio::test]
    async fn a_batch_refresh_is_each_pr_refreshed_alone() {
        let (github, keys) = mixed_github();
        let mut batched = poller(github);
        let results = batched.refresh_batch(&keys).await;
        assert_eq!(
            *batched.github.requests.borrow(),
            [Req::Summaries(keys.clone())]
        );
        let batched: Vec<String> = keys
            .iter()
            .zip(results)
            .map(|(key, result)| outcome(&batched, key, result))
            .collect();

        let (github, _) = mixed_github();
        let mut alone = poller(github);
        for (key, batched) in keys.iter().zip(&batched) {
            let result = alone.refresh(key).await;
            assert_eq!(&outcome(&alone, key, result), batched, "{}", key.url());
        }
        // Each refreshed alone is a request of its own.
        assert_eq!(alone.github.requests.borrow().len(), keys.len());
    }

    #[tokio::test]
    async fn one_pr_failing_in_a_batch_fails_alone() {
        let (github, keys) = mixed_github();
        github
            .pr_errors
            .borrow_mut()
            .insert(keys[1].clone(), "Resource not accessible".into());
        let mut poller = poller(github);
        let results = poller.refresh_batch(&keys).await;
        assert_eq!(results.len(), keys.len());
        for (i, result) in results.into_iter().enumerate() {
            match result {
                Err(err) if i == 1 => {
                    assert!(err.to_string().contains("not accessible"), "{err}");
                }
                Err(err) => panic!("{}: {err}", keys[i].url()),
                Ok(refreshed) => assert_eq!(refreshed.is_some(), i < 5, "{}", keys[i].url()),
            }
        }
        assert_eq!(poller.github.requests.borrow().len(), 1);
    }

    #[tokio::test]
    async fn a_batch_is_read_max_prs_to_a_request() {
        let github = FakeGithub::default();
        let count = u32::try_from(2 * MAX_SUMMARIES + 1).unwrap();
        let keys: Vec<PrKey> = (1..=count).map(|n| key("org/other", n)).collect();
        for pr in &keys {
            github
                .prs
                .borrow_mut()
                .insert(pr.clone(), snapshot(pr, "alice", &[]));
        }
        let mut poller = poller(github);
        let results = poller.refresh_batch(&keys).await;
        assert!(results.iter().all(|r| matches!(r, Ok(Some(_)))));
        let sent: Vec<Vec<PrKey>> = poller
            .github
            .requests
            .borrow()
            .iter()
            .filter_map(|r| match r {
                Req::Summaries(keys) => Some(keys.clone()),
                _ => None,
            })
            .collect();
        let want: Vec<Vec<PrKey>> = keys.chunks(MAX_SUMMARIES).map(<[PrKey]>::to_vec).collect();
        assert_eq!(sent, want);
        assert_eq!(sent.last().map(Vec::len), Some(1));

        // Exactly a request's worth is one request, and none is none.
        poller.github.requests.borrow_mut().clear();
        poller.refresh_batch(&keys[..MAX_SUMMARIES]).await;
        assert_eq!(poller.github.requests.borrow().len(), 1);
        assert!(poller.refresh_batch(&[]).await.is_empty());
        assert_eq!(poller.github.requests.borrow().len(), 1);
    }

    #[tokio::test]
    async fn a_batch_github_cant_answer_is_read_one_pr_at_a_time() {
        let (github, keys) = mixed_github();
        github.batches_fail.set(true);
        github
            .pr_errors
            .borrow_mut()
            .insert(keys[0].clone(), "Resource not accessible".into());
        let mut poller = poller(github);
        let results = poller.refresh_batch(&keys).await;
        assert!(results[0].is_err());
        assert!(results[1..].iter().all(Result::is_ok));
        let mut want = vec![Req::Summaries(keys.clone())];
        want.extend(keys.iter().map(|k| Req::Summaries(vec![k.clone()])));
        let sent: Vec<Req> = poller
            .github
            .requests
            .borrow()
            .iter()
            .filter(|r| matches!(r, Req::Summaries(_)))
            .cloned()
            .collect();
        assert_eq!(sent, want);
    }

    #[tokio::test]
    async fn a_rate_limit_in_a_batch_fails_the_rest_and_sends_nothing_more() {
        let github = FakeGithub::default();
        let count = u32::try_from(2 * MAX_SUMMARIES).unwrap();
        let keys: Vec<PrKey> = (1..=count).map(|n| key("org/other", n)).collect();
        for pr in &keys {
            github
                .prs
                .borrow_mut()
                .insert(pr.clone(), snapshot(pr, "alice", &[]));
        }
        github.pr_rate_limit.set(Some((3, Duration::from_secs(30))));
        let mut poller = poller(github);
        let results = poller.refresh_batch(&keys).await;
        assert_eq!(results.len(), keys.len());
        assert!(results[..3].iter().all(|r| matches!(r, Ok(Some(_)))));
        assert!(results[3..].iter().all(|r| matches!(
            r,
            Err(ApiError::RateLimited { retry_after }) if retry_after.as_secs() == 30
        )));
        // The second chunk was never asked for, and nothing after the
        // limit was stored.
        assert_eq!(poller.github.requests.borrow().len(), 1);
        assert!(poller.store().known(&keys[3]).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_short_answer_fails_the_prs_asked_with_it() {
        let (github, keys) = mixed_github();
        github.answers_short.set(true);
        let mut poller = poller(github);
        let count = u32::try_from(MAX_SUMMARIES + 2).unwrap();
        let mut keys = keys;
        keys.extend((10..=count).map(|n| key("org/other", n)));
        let results = poller.refresh_batch(&keys).await;
        assert_eq!(results.len(), keys.len());
        // Every request's answer is short, so every PR fails, by name.
        for (key, result) in keys.iter().zip(&results) {
            let Err(err) = result else {
                panic!("{} wasn't failed", key.url());
            };
            assert!(err.to_string().contains(&key.url()), "{err}");
        }
        // Nothing was recorded from a misaligned answer.
        assert!(poller.store().known(&keys[0]).unwrap().is_none());
    }

    /// A poller whose store has the fixture PR with a thread of comments
    /// `c1`, `c2` and `c3` known only by a summary, with no hunk, and whose
    /// GitHub has them whole; and the attempt cursor after that.
    fn unfetched() -> (Poller<FakeGithub>, PrKey, i64) {
        let mut poller = poller(FakeGithub::default());
        let key = key("org/repo", 1);
        let mut full = snapshot(&key, "alice", &[]);
        full.threads.push(Thread {
            id: "t1".into(),
            path: Some("src/lib.rs".into()),
            diff_hunk: Some("@@ h".into()),
            comments: vec![
                comment("c1", "bob"),
                comment("c2", "bob"),
                comment("c3", "bob"),
            ],
            ..full.threads[0].clone()
        });
        let mut summary = full.clone();
        for thread in &mut summary.threads {
            thread.diff_hunk = None;
            for c in &mut thread.comments {
                c.body = String::new();
            }
        }
        poller
            .store_mut()
            .record_summary(&summary, "me", "default", &[])
            .unwrap();
        poller.github.prs.borrow_mut().insert(key.clone(), full);
        let cursor = poller.store().attempt_cursor().unwrap();
        (poller, key, cursor)
    }

    /// The bodies requests sent, in order: the ids of each, and of the
    /// comments whose threads' hunks it asks for.
    fn bodies_asked(poller: &Poller<FakeGithub>) -> Vec<(Vec<String>, Vec<String>)> {
        poller
            .github
            .requests
            .borrow()
            .iter()
            .filter_map(|r| match r {
                Req::Bodies(ids, starts) => Some((ids.clone(), starts.clone())),
                _ => None,
            })
            .collect()
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|&id| id.into()).collect()
    }

    /// An asked round fetches a PR's bodies that aren't current and the
    /// hunks its threads lack; splits a request that fails whole down to
    /// the one id it can blame; and leaves the rest waiting until their
    /// tries since the ask run out. A hunk answered isn't asked for again,
    /// and keeps nothing waiting. A rate limit is no failed try.
    #[tokio::test]
    async fn a_detail_round_fetches_what_a_pr_lacks_and_blames_one_id() {
        let (mut poller, key, cursor) = unfetched();
        poller.github.bodies_fail_whole.set(true);
        poller
            .github
            .body_errors
            .borrow_mut()
            .insert("c2".into(), "FORBIDDEN".into());

        poller
            .github
            .bodies_rate_limit
            .set(Some(Duration::from_secs(30)));
        assert!(matches!(
            poller.detail_round(&key, cursor).await,
            Err(ApiError::RateLimited { .. })
        ));
        poller.github.bodies_rate_limit.set(None);

        let mut rounds = 1;
        while poller.detail_round(&key, cursor).await.unwrap() {
            rounds += 1;
            assert!(rounds <= MAX_BODY_TRIES, "it never gives up");
        }
        // c2 alone failed each round; the rate limit counted for none.
        assert_eq!(rounds, MAX_BODY_TRIES);
        let thread = &poller.store().threads(&key).unwrap()[1];
        let states: Vec<_> = thread
            .comments
            .iter()
            .map(|c| (c.id.clone(), c.body_state))
            .collect();
        assert_eq!(
            states,
            [
                ("c1".into(), BodyState::Current),
                ("c2".into(), BodyState::Missing),
                ("c3".into(), BodyState::Current)
            ]
        );
        assert_eq!(thread.diff_hunk.as_deref(), Some("@@ h"));
        assert!(
            poller
                .store()
                .detail_settled(&["c2".into()], cursor)
                .unwrap()
        );
        // Halved until one id is to blame, then only c2 again.
        let mut expected = vec![
            (ids(&["c1", "c2", "c3"]), ids(&["c1"])),
            (ids(&["c1", "c2"]), ids(&[])),
            (ids(&["c1"]), ids(&[])),
            (ids(&["c2"]), ids(&[])),
            (ids(&["c3"]), ids(&["c1"])),
            (ids(&["c3"]), ids(&[])),
            (ids(&[]), ids(&["c1"])),
        ];
        expected.extend((1..MAX_BODY_TRIES).map(|_| (ids(&["c2"]), ids(&[]))));
        assert_eq!(bodies_asked(&poller), expected);
    }

    /// A request that fails outright singles out no id: it isn't split,
    /// and each of its ids counts one failed try, so the wait ends only
    /// after as many rounds as a body is allowed.
    #[tokio::test]
    async fn a_failed_request_counts_one_try_for_each_id_without_splitting() {
        let (mut poller, key, cursor) = unfetched();
        poller.github.bodies_down.set(true);
        let mut rounds = 1;
        while poller.detail_round(&key, cursor).await.unwrap() {
            rounds += 1;
            assert!(rounds <= MAX_BODY_TRIES, "it never gives up");
        }
        assert_eq!(rounds, MAX_BODY_TRIES);
        let all = ids(&["c1", "c2", "c3"]);
        let sent = bodies_asked(&poller);
        assert_eq!(sent.len(), usize::try_from(MAX_BODY_TRIES).unwrap());
        assert!(
            sent.iter()
                .all(|asked| *asked == (all.clone(), ids(&["c1"]))),
            "{sent:?}"
        );
        assert!(poller.store().detail_settled(&all, cursor).unwrap());
    }

    /// The drain fetches what summaries left stale, of open PRs, newest
    /// first, until nothing is left that may be tried; a failure backs
    /// off, so the drain stops rather than ask again at once.
    #[tokio::test]
    async fn the_drain_fills_in_what_summaries_left_and_backs_off_failures() {
        let (mut poller, key, _) = unfetched();
        poller
            .github
            .body_errors
            .borrow_mut()
            .insert("c2".into(), "FORBIDDEN".into());
        assert!(poller.drain().await.unwrap());
        assert!(
            !poller.drain().await.unwrap(),
            "a failure is tried again at once"
        );
        assert_eq!(
            bodies_asked(&poller),
            [(ids(&["c1", "c2", "c3"]), ids(&["c1"]))]
        );
        let thread = &poller.store().threads(&key).unwrap()[1];
        assert_eq!(thread.diff_hunk.as_deref(), Some("@@ h"));
        let missing: Vec<_> = thread
            .comments
            .iter()
            .filter(|c| c.body_state != BodyState::Current)
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(missing, ["c2"]);
    }

    /// What consumers read of a PR stored as a summary whose bodies and
    /// hunks the drain filled in is what they'd read of the PR as GitHub
    /// has it, written whole: its state, its index row, its threads and
    /// the brief, reactions aside, which a summary fetches only where they
    /// count.
    #[tokio::test]
    async fn a_summary_filled_in_reads_as_the_whole_pr_does() {
        let key = key("org/other", 1);
        let mut pr = snapshot(&key, "alice", &[]);
        pr.threads[0].comments.push(Comment {
            body: "Looks close.".into(),
            edited_at: Some("2026-01-02T00:00:00Z".into()),
            ..comment("c0", "alice")
        });
        pr.threads.push(Thread {
            id: "t1".into(),
            path: Some("src/lib.rs".into()),
            diff_hunk: Some("@@ -1 +1 @@".into()),
            comments: vec![
                Comment {
                    body: "Why retry here?".into(),
                    ..comment("c1", "me")
                },
                Comment {
                    body: "Flaky network.".into(),
                    created_at: "2026-01-03T00:00:00Z".into(),
                    // GitHub says only that you reacted to a review
                    // comment, so it carries the comment's own time.
                    reacted_at: Some("2026-01-03T00:00:00Z".into()),
                    published_at: None,
                    ..comment("c2", "alice")
                },
            ],
            ..pr.threads[0].clone()
        });
        let over = |pr: &PrSnapshot| {
            let github = FakeGithub::default();
            github.prs.borrow_mut().insert(key.clone(), pr.clone());
            poller(github)
        };
        // What the store would hold had it every body and hunk: the PR as
        // GitHub has it, written whole.
        let mut full = over(&pr);
        let mut whole = pr.clone();
        full.fill_requests(&mut whole).unwrap();
        full.store_mut()
            .record_whole(&whole, "me", "default", &[])
            .unwrap();
        let mut summarized = over(&pr);
        summarized.refresh(&key).await.unwrap().unwrap();
        while summarized.drain().await.unwrap() {}

        let read = |poller: &Poller<FakeGithub>| {
            let store = poller.store();
            let mut context = store.pr_context(&key, "me").unwrap().unwrap();
            for c in context.threads.iter_mut().flat_map(|t| &mut t.comments) {
                c.reactions.clear();
            }
            let mut facts = store.row_facts(&key, "me").unwrap();
            // When each first saw the head, by the wall clock.
            facts.head_seen_at = None;
            (
                store.pr_state(&key, "me", false, &[]).unwrap(),
                facts,
                context,
            )
        };
        let (state, facts, context) = read(&summarized);
        assert_eq!(read(&full), (state, facts, context.clone()));
        assert!(
            context
                .threads
                .iter()
                .flat_map(|t| &t.comments)
                .all(|c| c.body_state == BodyState::Current && !c.body.is_empty()),
            "{context:#?}"
        );
    }

    /// An id GitHub's answer leaves out counts as failed, so the drain
    /// doesn't ask for it again and again.
    #[tokio::test]
    async fn an_id_left_out_of_an_answer_counts_as_failed() {
        let (mut poller, key, _) = unfetched();
        poller.github.answers_short.set(true);
        assert!(poller.drain().await.unwrap());
        assert!(!poller.drain().await.unwrap());
        let thread = &poller.store().threads(&key).unwrap()[1];
        assert_eq!(thread.comments[2].body_state, BodyState::Missing);
        assert_eq!(thread.diff_hunk, None);
    }

    /// The fake answers bodies and hunks from its PRs, and its knobs fail
    /// an id alone, a request whole, or rate limit it.
    #[tokio::test]
    async fn the_fake_answers_comment_bodies_by_id() {
        let github = FakeGithub::default();
        let key = key("org/repo", 1);
        let mut pr = snapshot(&key, "alice", &[]);
        pr.threads[0].comments.push(comment("c1", "bob"));
        pr.threads.push(Thread {
            id: "t1".into(),
            path: Some("src/lib.rs".into()),
            diff_hunk: Some("@@ h".into()),
            comments: vec![comment("c2", "bob")],
            ..pr.threads[0].clone()
        });
        github.prs.borrow_mut().insert(key, pr);
        github
            .body_errors
            .borrow_mut()
            .insert("c2".into(), "FORBIDDEN".into());
        let ids = |list: &[&str]| -> Vec<String> { list.iter().map(|&id| id.into()).collect() };
        let answer = github
            .comment_bodies(&ids(&["c1", "c2", "gone"]), &ids(&["c1"]))
            .await
            .unwrap();
        let body = BodyFetch::Body {
            body: "b".into(),
            edited_at: None,
        };
        assert_eq!(
            answer.bodies,
            [
                ("c1".into(), body),
                ("c2".into(), BodyFetch::Failed("FORBIDDEN".into())),
                ("gone".into(), BodyFetch::NotFound),
            ]
        );
        assert_eq!(
            answer.hunks,
            [(
                "c1".into(),
                HunkFetch::Failed("not a review comment".into())
            )]
        );
        github.body_errors.borrow_mut().clear();
        assert_eq!(
            github
                .comment_bodies(&[], &ids(&["c2"]))
                .await
                .unwrap()
                .hunks,
            [("c2".into(), HunkFetch::Hunk("@@ h".into()))]
        );

        github.bodies_fail_whole.set(true);
        let whole = github
            .comment_bodies(&ids(&["c1", "c2"]), &[])
            .await
            .unwrap();
        assert!(whole.bodies.is_empty() && whole.failed_whole.is_some());
        let alone = github.comment_bodies(&ids(&["c1"]), &[]).await.unwrap();
        assert_eq!(alone.failed_whole, None);

        github.bodies_rate_limit.set(Some(Duration::from_secs(30)));
        assert!(matches!(
            github.comment_bodies(&ids(&["c1"]), &[]).await,
            Err(ApiError::RateLimited { .. })
        ));
        assert_eq!(
            github
                .requests
                .borrow()
                .iter()
                .filter(|r| matches!(r, Req::Bodies(..)))
                .count(),
            4
        );
    }
}
