//! When the poller syncs with GitHub: the searches that find the PRs to
//! refresh, then their summaries.
//!
//! - With nothing focused, a timed sync runs every `poll.reconcile_secs`.
//!   It always runs; only a rate limit's pause holds it.
//! - While a dashboard tab is in view or the TUI has the terminal's focus,
//!   a sync runs every `poll.min_refresh_secs`, counted from the last of
//!   any cause, so gaining focus syncs at once unless one ran within it.
//!   These hold back while the rate limit's budget is low (see
//!   [`Syncs::ask`]).
//! - Refresh now (`F`) asks for one past the interval and with less held
//!   back.
//!
//! Any sync restarts the timed one's interval. The extras (your teams,
//! team members, the hidden counts) keep their own deadline in the
//! poller, so syncs never postpone them.

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sanic_core::{
    clock::{Clock, SystemClock},
    config::{Config, DEFAULT_MIN_REFRESH, DEFAULT_RECONCILE},
};
use sanic_github::{Budget, Quota};
use sanic_web::{SyncAsk, SyncStatus};
use tokio::{sync::Notify, time::Instant};

/// How long a tab counts as in view after its last report: a few of the
/// heartbeats its page sends every second while it is, so a late one or
/// two don't count it gone.
pub(crate) const TAB_EXPIRY: Duration = Duration::from_secs(5);
/// How long a visible tab counts as in front after the last input in it
/// (mouse movement, pointer press, key, wheel, touch): a dashboard left visible in a
/// covered window doesn't keep syncs coming.
pub(crate) const TAB_IDLE: Duration = Duration::from_mins(15);
/// How long the TUI counts as in front after its last key, while its
/// terminal has sent no focus report: one that never does can't say it
/// lost focus.
pub(crate) const TUI_IDLE: Duration = Duration::from_mins(5);
/// The most tabs kept; reports from more are ignored until some go.
const MAX_TABS: usize = 64;
/// How many whole syncs' costs are kept; the largest is the one used.
const RECENT_COSTS: usize = 5;
/// The rate limits a sync spends: queries, and the REST calls for files.
const RESOURCES: [&str; 2] = ["graphql", "core"];

/// Why a sync runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    /// `poll.reconcile_secs` passed since the last sync.
    Timed,
    /// Something is focused and `poll.min_refresh_secs` passed.
    Focus,
    /// The dashboard or the TUI asked; `force` for Refresh now, which
    /// also runs the extras.
    Asked { force: bool },
}

impl Cause {
    /// Whether the extras run with it.
    pub(crate) fn forced(self) -> bool {
        self == Self::Asked { force: true }
    }
}

/// Who's looking, and when the poller syncs; shared between the poller,
/// the dashboard and the TUI. Clones share one state.
#[derive(Clone)]
pub struct Syncs(Arc<Inner>);

struct Inner {
    state: Mutex<State>,
    /// Wakes the poller for an ask, or as something gains focus.
    wake: Notify,
    /// What GitHub said is left of the token's rate limits.
    budget: Budget,
    /// For how long until a rate limit resets, which GitHub says as a
    /// wall-clock time.
    clock: Arc<dyn Clock>,
}

struct State {
    min_refresh: Duration,
    reconcile: Duration,
    /// Each tab that reported within [`TAB_EXPIRY`], by its id.
    tabs: HashMap<String, Tab>,
    tui: Tui,
    /// When the timed sync is due.
    timed_at: Instant,
    /// A focus sync the back-off held waits until then.
    focus_hold: Option<Instant>,
    /// When the last sync of any cause started.
    started: Option<Instant>,
    running: bool,
    /// When the last good sync finished.
    finished: Option<Instant>,
    /// The gist of the error the last sync failed with, until one finishes.
    failed: Option<String>,
    paused_until: Option<Instant>,
    /// When the rate limit that holds focus syncs back resets, as GitHub
    /// says it, a wall-clock time.
    budget_low_until: Option<SystemTime>,
    /// A sync asked for and not yet started, and whether it's forced.
    asked: Option<bool>,
    /// Refresh now was asked while one ran: one more follows it.
    again: bool,
    /// A Refresh now was asked, and the sync it asked for isn't over.
    refreshing: bool,
    /// When Refresh now was last asked, whatever came of it.
    refreshed: Option<Instant>,
    /// Each resource's quota as the running sync started.
    measuring: HashMap<&'static str, Quota>,
    /// The `used` each recent whole sync moved, by resource.
    costs: HashMap<&'static str, VecDeque<u64>>,
}

/// A tab in view, as its page last said.
#[derive(Debug, Clone, Copy)]
struct Tab {
    /// When it last reported.
    reported: Instant,
    /// Whether that report said it's visible. A hidden one is kept until
    /// it expires, for its `seq`, so a beat it overtook can't bring it
    /// back.
    visible: bool,
    /// The report's place among the tab's, if its page numbers them.
    seq: Option<u64>,
    /// When its last input was, as that report put it; `None` if longer
    /// ago than can be told, which is idle.
    active: Option<Instant>,
}

impl Tab {
    /// Still reporting, and used within [`TAB_IDLE`].
    fn in_front(self, now: Instant) -> bool {
        self.visible
            && now.saturating_duration_since(self.reported) < TAB_EXPIRY
            && self
                .active
                .is_some_and(|at| now.saturating_duration_since(at) < TAB_IDLE)
    }
}

/// What says the TUI is in front.
#[derive(Default)]
struct Tui {
    /// Its terminal has sent a focus report, so it says when it loses
    /// focus.
    reports: bool,
    /// It has the terminal's focus, as the last report or key said.
    focused: bool,
    /// When it was last known in front: it started, a chat handed the
    /// terminal back, a key, or a focus report.
    seen: Option<Instant>,
}

impl State {
    fn focused(&self, now: Instant) -> bool {
        self.tui_in_front(now) || self.tabs.values().any(|tab| tab.in_front(now))
    }

    /// Without focus reports, a key within [`TUI_IDLE`] says it's in
    /// front.
    fn tui_in_front(&self, now: Instant) -> bool {
        if self.tui.reports {
            self.tui.focused
        } else {
            self.tui
                .seen
                .is_some_and(|at| now.saturating_duration_since(at) < TUI_IDLE)
        }
    }

    /// When the focused cadence's next sync is due.
    fn focus_due(&self, now: Instant) -> Instant {
        let after = self.started.map_or(now, |at| at + self.min_refresh);
        self.focus_hold.map_or(after, |hold| hold.max(after))
    }

    fn cost(&self, resource: &str) -> Option<u64> {
        self.costs.get(resource)?.iter().copied().max()
    }
}

impl Syncs {
    pub(crate) fn new(config: &Config, budget: Budget, clock: Arc<dyn Clock>) -> Self {
        let syncs = Self::with(budget, clock);
        syncs.set_intervals(config);
        syncs
    }

    /// With the default intervals until [`Syncs::set_intervals`].
    fn with(budget: Budget, clock: Arc<dyn Clock>) -> Self {
        Self(Arc::new(Inner {
            state: Mutex::new(State {
                min_refresh: DEFAULT_MIN_REFRESH,
                reconcile: DEFAULT_RECONCILE,
                tabs: HashMap::new(),
                tui: Tui::default(),
                timed_at: Instant::now(),
                focus_hold: None,
                started: None,
                running: false,
                finished: None,
                failed: None,
                paused_until: None,
                budget_low_until: None,
                asked: None,
                again: false,
                refreshing: false,
                refreshed: None,
                measuring: HashMap::new(),
                costs: HashMap::new(),
            }),
            wake: Notify::new(),
            budget,
            clock,
        }))
    }

    /// With no rate limit known yet, and the system clock.
    pub(crate) fn detached(config: &Config) -> Self {
        Self::new(config, Budget::default(), Arc::new(SystemClock))
    }

    /// [`Syncs::detached`] with the default intervals.
    #[cfg(test)]
    pub(crate) fn default_for_tests() -> Self {
        Self::with(Budget::default(), Arc::new(SystemClock))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the intervals of a config just loaded.
    pub(crate) fn set_intervals(&self, config: &Config) {
        let mut state = self.state();
        state.min_refresh = config.poll.min_refresh_interval;
        state.reconcile = config.poll.reconcile_interval;
    }

    /// A rate limit pauses polling until `until`.
    pub(crate) fn set_paused(&self, until: Instant) {
        self.state().paused_until = Some(until);
    }

    /// The timed sync is due at `now`, which [`Syncs::take`] then gives it
    /// for: a picked window or a config reload can
    /// take in PRs nothing has fetched.
    pub(crate) fn due_now(&self, now: Instant) {
        self.state().timed_at = now;
    }

    /// The sync [`Syncs::take`] gave didn't start, for a rate limit: a
    /// timed one runs in its place once the pause is over, so a Refresh
    /// now it was for is over too.
    pub(crate) fn put_off(&self) {
        let mut state = self.state();
        state.timed_at = Instant::now();
        state.refreshing = state.asked == Some(true);
    }

    /// Resolves when an ask or something gaining focus may make a sync due.
    pub(crate) fn changed(&self) -> impl Future<Output = ()> + '_ {
        self.0.wake.notified()
    }

    /// When a sync is next due, if none is running: an asked one now, the
    /// timed one, and while something is focused, the focused cadence's.
    pub(crate) fn next(&self, now: Instant) -> Option<Instant> {
        let state = self.state();
        if state.running {
            return None;
        }
        if state.asked.is_some() {
            return Some(now);
        }
        let focus = state.focused(now).then(|| state.focus_due(now));
        Some(focus.map_or(state.timed_at, |due| due.min(state.timed_at)))
    }

    /// The sync to run now, if one is due; the caller keeps a rate limit's
    /// pause. A focus sync the back-off holds isn't, and is tried again
    /// after `poll.min_refresh_secs`.
    pub(crate) fn take(&self, now: Instant) -> Option<Cause> {
        let mut state = self.state();
        if state.running {
            return None;
        }
        if let Some(force) = state.asked.take() {
            return Some(Cause::Asked { force });
        }
        if now >= state.timed_at {
            return Some(Cause::Timed);
        }
        if !state.focused(now) || now < state.focus_due(now) {
            return None;
        }
        match self.over_budget(&state, false) {
            None => Some(Cause::Focus),
            Some(left) => {
                state.budget_low_until = Some(self.0.clock.now() + left);
                state.focus_hold = Some(now + state.min_refresh);
                None
            }
        }
    }

    /// A sync of `cause` starts: the timed one's interval restarts, and
    /// what it spends is measured from here.
    pub(crate) fn start(&self, now: Instant, cause: Cause) {
        let mut state = self.state();
        state.running = true;
        state.started = Some(now);
        state.timed_at = now + state.reconcile;
        state.focus_hold = None;
        if cause != Cause::Timed {
            state.budget_low_until = None;
        }
        state.measuring = RESOURCES
            .into_iter()
            .filter_map(|resource| Some((resource, self.0.budget.quota(resource)?)))
            .collect();
    }

    /// Does `work` while a sync runs without counting what it spends towards
    /// the sync's cost.
    pub(crate) async fn uncounted<T>(&self, work: impl Future<Output = T>) -> T {
        let quota = |resource| self.0.budget.quota(resource);
        let before = RESOURCES.map(quota);
        let done = work.await;
        let mut state = self.state();
        for (resource, before) in RESOURCES.into_iter().zip(before) {
            // Across a reset, `finish` leaves the sync's cost out anyway.
            if let (Some(before), Some(after)) = (before, quota(resource))
                && before.reset == after.reset
                && let Some(started) = state.measuring.get_mut(resource)
            {
                started.used += after.used.saturating_sub(before.used);
            }
        }
        done
    }

    /// The running sync is over: `whole` if every summary it queued was
    /// fetched, so what it spent is its cost. One stopped early, or whose
    /// window crossed a reset, under-reads and is left out. A Refresh now
    /// asked meanwhile runs next.
    pub(crate) fn finish(&self, now: Instant, whole: bool) {
        let mut state = self.state();
        state.running = false;
        state.finished = Some(now);
        state.failed = None;
        let measuring = std::mem::take(&mut state.measuring);
        if whole {
            for (resource, before) in measuring {
                let Some(after) = self.0.budget.quota(resource) else {
                    continue;
                };
                if after.reset != before.reset || after.used < before.used {
                    continue;
                }
                let costs = state.costs.entry(resource).or_default();
                costs.push_back(after.used - before.used);
                if costs.len() > RECENT_COSTS {
                    costs.pop_front();
                }
            }
        }
        self.follow_up(&mut state);
    }

    /// The running sync failed with `err`: it didn't finish, so the last
    /// good one's age stands, and the status says it failed, with the
    /// error's gist, until one finishes. What it spent isn't measured. A
    /// Refresh now asked meanwhile runs next.
    pub(crate) fn fail(&self, err: &color_eyre::Report) {
        let mut state = self.state();
        state.running = false;
        state.measuring.clear();
        state.failed = Some(gist(err));
        self.follow_up(&mut state);
    }

    /// The running sync stopped short, at a rate limit, whose pause says
    /// why on its own: it didn't finish, so the last good one's age, and
    /// a failure standing, stand. What it spent isn't measured. A Refresh
    /// now asked meanwhile runs next.
    pub(crate) fn stop(&self) {
        let mut state = self.state();
        state.running = false;
        state.measuring.clear();
        self.follow_up(&mut state);
    }

    /// Starts the sync a Refresh now asked for while one ran; without
    /// one, no Refresh now is left under way.
    fn follow_up(&self, state: &mut State) {
        if std::mem::take(&mut state.again) {
            state.asked = Some(true);
            self.0.wake.notify_one();
        }
        state.refreshing = state.asked == Some(true);
    }

    /// Whether a sync Refresh now asked for is waiting to start or
    /// running; see [`sanic_web::Control::refreshing`]. One a rate limit's
    /// pause holds isn't: the pause says so itself, and it's under way
    /// again once that's over.
    pub(crate) fn refreshing(&self) -> bool {
        let state = self.state();
        state.refreshing
            && state
                .paused_until
                .is_none_or(|until| until <= Instant::now())
    }

    /// How long until the rate limit resets, if what's left of it is kept
    /// for the timed syncs. For each of `graphql` and `core`, what's left
    /// must cover this sync, the timed ones left before the reset, and a
    /// tenth of the hourly limit for what that leaves out (notifications,
    /// runs' summaries, details, intake, posting); `force`d, only this
    /// sync. A resource not yet heard of, or a sync not yet measured,
    /// holds nothing back but the reserve.
    fn over_budget(&self, state: &State, force: bool) -> Option<Duration> {
        let wall = self
            .0
            .clock
            .now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let every = state.reconcile.as_secs().max(1);
        RESOURCES
            .into_iter()
            .filter_map(|resource| {
                let quota = self.0.budget.quota(resource)?;
                let to_reset = quota.reset.saturating_sub(wall);
                if to_reset == 0 {
                    return None;
                }
                let cost = state.cost(resource).unwrap_or(0);
                let need = if force {
                    cost
                } else {
                    cost + cost * to_reset / every + quota.limit / 10
                };
                (quota.remaining < need).then_some(to_reset)
            })
            .max()
            .map(Duration::from_secs)
    }

    /// How long requests other than polling's own are held back, if they are:
    /// a rate limit pauses it, or what's left of one is what its next syncs
    /// take.
    pub(crate) fn held_back(&self) -> Option<Duration> {
        let state = self.state();
        let paused = state
            .paused_until
            .map(|until| until.saturating_duration_since(Instant::now()))
            .filter(|left| !left.is_zero());
        paused.max(self.over_budget(&state, false))
    }

    /// Asks for a sync, answered at once; see [`sanic_web::Control::sync`].
    pub(crate) fn ask(&self, force: bool) -> SyncAsk {
        let now = Instant::now();
        let mut state = self.state();
        if force {
            state.refreshed = Some(now);
        }
        if let Some(left) = state
            .paused_until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|left| !left.is_zero())
        {
            return SyncAsk::Paused(left);
        }
        if state.running || state.asked.is_some() {
            // Refresh now during a sync has one more follow it; one asked
            // but not started yet is only made forced.
            let again = force && state.running;
            state.refreshing |= force;
            if again {
                state.again = true;
            } else if force {
                state.asked = Some(true);
            }
            return SyncAsk::Running { again };
        }
        if !force
            && let Some(age) = state
                .started
                .map(|at| now.saturating_duration_since(at))
                .filter(|age| *age < state.min_refresh)
        {
            return SyncAsk::Recent(age);
        }
        if let Some(left) = self.over_budget(&state, force) {
            if !force {
                state.budget_low_until = Some(self.0.clock.now() + left);
            }
            return SyncAsk::Budget(left);
        }
        state.asked = Some(force);
        state.refreshing |= force;
        self.0.wake.notify_one();
        SyncAsk::Started
    }

    /// A dashboard tab says whether it's in view, and how long ago its
    /// last input was (`idle`), unnumbered.
    #[cfg(test)]
    pub(crate) fn tab(&self, id: &str, visible: bool, idle: Duration) {
        self.report(id, None, visible, idle);
    }

    /// A dashboard tab says whether it's in view, and how long ago its
    /// last input was (`idle`). It counts as in front while it reports
    /// and has had input within [`TAB_IDLE`], judged here as time goes on.
    /// A report numbered (`seq`) no later than one already taken from the
    /// tab arrived out of order, and is ignored.
    pub(crate) fn report(&self, id: &str, seq: Option<u64>, visible: bool, idle: Duration) {
        let now = Instant::now();
        let mut state = self.state();
        let was = state.focused(now);
        state
            .tabs
            .retain(|_, tab| now.saturating_duration_since(tab.reported) < TAB_EXPIRY);
        let overtaken = state
            .tabs
            .get(id)
            .and_then(|tab| tab.seq)
            .zip(seq)
            .is_some_and(|(taken, this)| this <= taken);
        if !overtaken && state.tabs.len() >= MAX_TABS && !state.tabs.contains_key(id) {
            // Full: a hidden tab, kept only for its number, makes room,
            // the longest hidden first. With none, the report is ignored.
            let hidden = state
                .tabs
                .iter()
                .filter(|(_, tab)| !tab.visible)
                .min_by_key(|(_, tab)| tab.reported)
                .map(|(id, _)| id.clone());
            if let Some(hidden) = hidden {
                state.tabs.remove(&hidden);
            }
        }
        if !overtaken && (state.tabs.len() < MAX_TABS || state.tabs.contains_key(id)) {
            let tab = Tab {
                reported: now,
                visible,
                seq,
                // Older than the window is as good as never; a time the
                // clock can't go back to is idle too.
                active: now.checked_sub(idle.min(TAB_IDLE)),
            };
            state.tabs.insert(id.to_owned(), tab);
        }
        if !was && state.focused(now) {
            self.0.wake.notify_one();
        }
    }

    /// The TUI's terminal says it gained or lost focus.
    pub(crate) fn tui_report(&self, focused: bool) {
        self.tui_with(|state, now| {
            state.tui.reports = true;
            state.tui.focused = focused;
            if focused {
                state.tui.seen = Some(now);
            }
        });
    }

    /// The TUI is in front: it started, a chat handed the terminal back,
    /// or a key was pressed in it.
    pub(crate) fn tui_active(&self) {
        self.tui_with(|state, now| {
            state.tui.focused = true;
            state.tui.seen = Some(now);
        });
    }

    /// The TUI isn't showing: it quit, or a chat has the terminal.
    pub(crate) fn tui_gone(&self) {
        self.tui_with(|state, _| {
            state.tui.focused = false;
            state.tui.seen = None;
        });
    }

    /// Changes the TUI's state, waking the poller if that brings
    /// something to the front.
    fn tui_with(&self, change: impl FnOnce(&mut State, Instant)) {
        let now = Instant::now();
        let mut state = self.state();
        let was = state.focused(now);
        change(&mut state, now);
        if !was && state.focused(now) {
            self.0.wake.notify_one();
        }
    }

    /// What says how current your local copies should be.
    pub(crate) fn looks(&self) -> Looks {
        let now = Instant::now();
        let state = self.state();
        Looks {
            front: state.tabs.values().any(|tab| tab.in_front(now)),
            synced: state.finished,
            refreshed: state.refreshed,
        }
    }

    /// Whether anything is focused now.
    #[cfg(test)]
    pub(crate) fn focused(&self) -> bool {
        self.state().focused(Instant::now())
    }

    /// What a sync spends of `resource`, if one has been measured.
    #[cfg(test)]
    pub(crate) fn cost(&self, resource: &str) -> Option<u64> {
        self.state().cost(resource)
    }

    /// Where syncing stands, for the dashboard's top bar.
    pub(crate) fn status(&self) -> SyncStatus {
        let now = Instant::now();
        let state = self.state();
        let left = |until: Option<Instant>| {
            until
                .and_then(|until| until.checked_duration_since(now))
                .filter(|left| !left.is_zero())
        };
        if let Some(left) = left(state.paused_until) {
            SyncStatus::Paused(left)
        } else if let Some(why) = &state.failed {
            SyncStatus::Failed {
                why: why.clone(),
                synced: state.finished.map(|at| now.saturating_duration_since(at)),
            }
        } else if state.running || state.asked.is_some() {
            SyncStatus::Syncing
        } else if let Some(until) = state
            .budget_low_until
            .filter(|until| *until > self.0.clock.now())
        {
            SyncStatus::BudgetLow(until)
        } else if let Some(at) = state.finished {
            SyncStatus::Synced(now.saturating_duration_since(at))
        } else {
            SyncStatus::Never
        }
    }
}

/// Who looks at the dashboard, and what of it is new; see [`Syncs::looks`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Looks {
    /// A tab is in front.
    pub(crate) front: bool,
    /// When the last good sync finished.
    pub(crate) synced: Option<Instant>,
    /// When Refresh now was last asked.
    pub(crate) refreshed: Option<Instant>,
}

/// The longest error gist [`SyncStatus::Failed`] carries, in characters:
/// enough to say what failed, short enough for a popover line.
const GIST_CHARS: usize = 160;

/// `err`'s causes, outermost first, on one line, cut to [`GIST_CHARS`].
fn gist(err: &color_eyre::Report) -> String {
    let words = err
        .chain()
        .map(|cause| {
            cause
                .to_string()
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned()
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(": ");
    if words.chars().count() <= GIST_CHARS {
        return words;
    }
    let mut cut: String = words.chars().take(GIST_CHARS - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wall clock, in seconds since the epoch.
    const WALL: u64 = 1_800_000_000;

    struct Wall;

    impl Clock for Wall {
        fn now(&self) -> SystemTime {
            UNIX_EPOCH + Duration::from_secs(WALL)
        }
    }

    fn syncs() -> (Syncs, Budget) {
        let budget = Budget::default();
        (Syncs::with(budget.clone(), Arc::new(Wall)), budget)
    }

    /// `remaining` of 5,000 `graphql` points with `used` spent, resetting
    /// in an hour.
    fn graphql(budget: &Budget, remaining: u64, used: u64) {
        budget.note(
            "graphql",
            Quota {
                limit: 5000,
                remaining,
                used,
                reset: WALL + 3600,
            },
        );
    }

    /// Runs a whole sync of `cause` that spends `cost` points.
    fn run(syncs: &Syncs, budget: &Budget, cause: Cause, cost: u64) {
        let before = budget.quota("graphql").unwrap();
        syncs.start(Instant::now(), cause);
        let after = Quota {
            remaining: before.remaining - cost,
            used: before.used + cost,
            ..before
        };
        budget.note("graphql", after);
        syncs.finish(Instant::now(), true);
    }

    /// What's spent on something else while a sync runs isn't in its cost.
    #[tokio::test(start_paused = true)]
    async fn uncounted_work_is_left_out_of_a_syncs_cost() {
        let (syncs, budget) = syncs();
        graphql(&budget, 4000, 1000);
        syncs.start(Instant::now(), Cause::Timed);
        graphql(&budget, 3990, 1010);
        syncs
            .uncounted(async { graphql(&budget, 3690, 1310) })
            .await;
        graphql(&budget, 3685, 1315);
        syncs.finish(Instant::now(), true);
        assert_eq!(syncs.cost("graphql"), Some(15));
    }

    /// The caller takes the sync for the same instant, however long ago the
    /// clock says that was.
    #[tokio::test(start_paused = true)]
    async fn a_sync_due_now_is_taken_at_that_instant() {
        let (syncs, _) = syncs();
        let now = Instant::now();
        syncs.start(now, Cause::Timed);
        syncs.finish(now, true);
        assert_eq!(syncs.take(now), None);
        tokio::time::advance(Duration::from_millis(1)).await;
        syncs.due_now(now);
        assert_eq!(syncs.take(now), Some(Cause::Timed));
    }

    /// A failed sync doesn't count as finished: the status says it failed,
    /// with the gist and the last good sync's age, through the syncs that
    /// retry it, until one finishes.
    #[tokio::test(start_paused = true)]
    async fn a_failed_sync_stands_until_one_finishes() {
        let (syncs, _) = syncs();
        let err = color_eyre::eyre::eyre!("connection refused\nmore detail")
            .wrap_err("searching review requests");
        syncs.start(Instant::now(), Cause::Timed);
        syncs.fail(&err);
        let failed = |synced| SyncStatus::Failed {
            why: "searching review requests: connection refused".into(),
            synced,
        };
        assert_eq!(syncs.status(), failed(None));

        syncs.start(Instant::now(), Cause::Timed);
        syncs.finish(Instant::now(), true);
        tokio::time::advance(Duration::from_secs(30)).await;
        syncs.start(Instant::now(), Cause::Timed);
        syncs.fail(&err);
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(syncs.status(), failed(Some(Duration::from_mins(1))));
        // Retrying, it still says so.
        syncs.start(Instant::now(), Cause::Timed);
        assert_eq!(syncs.status(), failed(Some(Duration::from_mins(1))));
        syncs.finish(Instant::now(), true);
        assert_eq!(syncs.status(), SyncStatus::Synced(Duration::ZERO));
    }

    /// A sync a rate limit stops isn't a good one: it neither clears a
    /// failure standing nor counts as synced.
    #[tokio::test(start_paused = true)]
    async fn a_sync_a_rate_limit_stops_leaves_the_status_as_it_was() {
        let (syncs, _) = syncs();
        syncs.start(Instant::now(), Cause::Timed);
        syncs.stop();
        assert_eq!(syncs.status(), SyncStatus::Never);

        let err = color_eyre::eyre::eyre!("connection refused");
        syncs.start(Instant::now(), Cause::Timed);
        syncs.fail(&err);
        syncs.start(Instant::now(), Cause::Timed);
        syncs.stop();
        assert_eq!(
            syncs.status(),
            SyncStatus::Failed {
                why: "connection refused".into(),
                synced: None,
            }
        );
    }

    #[test]
    fn a_long_error_gist_is_cut() {
        let err = color_eyre::eyre::eyre!("{}", "x".repeat(GIST_CHARS * 2));
        let words = gist(&err);
        assert_eq!(words.chars().count(), GIST_CHARS);
        assert!(words.ends_with('…'));
    }

    #[tokio::test(start_paused = true)]
    async fn a_sync_within_min_refresh_answers_recent_unless_forced() {
        let (syncs, _) = syncs();
        assert_eq!(syncs.status(), SyncStatus::Never);
        assert_eq!(syncs.ask(false), SyncAsk::Started);
        assert_eq!(syncs.status(), SyncStatus::Syncing);
        // Asked again before it starts, it's the same one, forced or not:
        // nothing more follows it.
        assert_eq!(syncs.ask(false), SyncAsk::Running { again: false });
        assert_eq!(
            syncs.take(Instant::now()),
            Some(Cause::Asked { force: false })
        );
        syncs.start(Instant::now(), Cause::Asked { force: false });
        syncs.finish(Instant::now(), true);

        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(syncs.ask(false), SyncAsk::Recent(Duration::from_secs(20)));
        assert_eq!(syncs.status(), SyncStatus::Synced(Duration::from_secs(20)));
        // Focus within it waits for the rest of it.
        syncs.tab("a", true, Duration::ZERO);
        assert_eq!(syncs.take(Instant::now()), None);
        assert_eq!(
            syncs.next(Instant::now()),
            Some(Instant::now() + Duration::from_secs(40))
        );
        assert_eq!(syncs.ask(true), SyncAsk::Started);
        assert!(syncs.take(Instant::now()).unwrap().forced());

        // Once it's over, focus syncs at once, the tab still beating.
        syncs.start(Instant::now(), Cause::Asked { force: true });
        syncs.finish(Instant::now(), true);
        tokio::time::advance(DEFAULT_MIN_REFRESH).await;
        syncs.tab("a", true, Duration::ZERO);
        assert_eq!(syncs.take(Instant::now()), Some(Cause::Focus));
    }

    /// Refresh now asked while a sync runs follows it.
    #[tokio::test(start_paused = true)]
    async fn refresh_now_during_a_sync_runs_after_it() {
        let (syncs, _) = syncs();
        syncs.start(Instant::now(), Cause::Timed);
        assert_eq!(syncs.ask(false), SyncAsk::Running { again: false });
        assert_eq!(syncs.ask(true), SyncAsk::Running { again: true });
        assert_eq!(syncs.next(Instant::now()), None);
        assert_eq!(syncs.take(Instant::now()), None);
        syncs.finish(Instant::now(), true);
        assert_eq!(
            syncs.take(Instant::now()),
            Some(Cause::Asked { force: true })
        );
    }

    /// A Refresh now is under way from the ask until the sync it asked for
    /// is over, however that ends; other syncs never are one.
    #[tokio::test(start_paused = true)]
    async fn refreshing_lasts_from_the_ask_until_its_sync_is_over() {
        let forced = Cause::Asked { force: true };
        let ends: [fn(&Syncs); 4] = [
            |syncs| syncs.finish(Instant::now(), true),
            |syncs| syncs.fail(&color_eyre::eyre::eyre!("connection refused")),
            Syncs::stop,
            Syncs::put_off,
        ];
        for end in ends {
            let (syncs, _) = syncs();
            assert!(!syncs.refreshing());
            assert_eq!(syncs.ask(true), SyncAsk::Started);
            assert!(syncs.refreshing(), "asked");
            // Taken, the extras run before it starts.
            assert_eq!(syncs.take(Instant::now()), Some(forced));
            assert!(syncs.refreshing(), "taken");
            syncs.start(Instant::now(), forced);
            assert!(syncs.refreshing(), "running");
            end(&syncs);
            assert!(!syncs.refreshing(), "over");
        }

        // A sync that starts by itself, or an unforced ask, isn't one.
        let (syncs, _) = syncs();
        syncs.start(Instant::now(), Cause::Focus);
        assert_eq!(syncs.status(), SyncStatus::Syncing);
        assert!(!syncs.refreshing());
        assert_eq!(syncs.ask(false), SyncAsk::Running { again: false });
        assert!(!syncs.refreshing());
        // Asked during it, the one that follows is.
        assert_eq!(syncs.ask(true), SyncAsk::Running { again: true });
        assert!(syncs.refreshing());
        syncs.finish(Instant::now(), true);
        assert!(syncs.refreshing(), "the one asked for hasn't run");
        assert_eq!(syncs.take(Instant::now()), Some(forced));
        syncs.start(Instant::now(), forced);
        // It retries a failure, which the status goes on saying.
        syncs.fail(&color_eyre::eyre::eyre!("connection refused"));
        assert!(!syncs.refreshing());
        assert_eq!(syncs.ask(true), SyncAsk::Started);
        assert!(matches!(syncs.status(), SyncStatus::Failed { .. }));
        assert!(syncs.refreshing());
    }

    /// A refused Refresh now starts nothing, and one a pause catches before
    /// it starts is held, not under way, until the pause is over.
    #[tokio::test(start_paused = true)]
    async fn a_refresh_refused_or_held_by_a_pause_isnt_refreshing() {
        let (low, budget) = syncs();
        graphql(&budget, 5000, 0);
        run(&low, &budget, Cause::Timed, 100);
        graphql(&budget, 99, 4901);
        assert!(matches!(low.ask(true), SyncAsk::Budget(_)));
        assert!(!low.refreshing());

        let (syncs, _) = syncs();
        assert_eq!(syncs.ask(true), SyncAsk::Started);
        syncs.set_paused(Instant::now() + Duration::from_secs(90));
        assert!(!syncs.refreshing());
        assert!(matches!(syncs.ask(true), SyncAsk::Paused(_)));
        assert!(!syncs.refreshing());
        tokio::time::advance(Duration::from_secs(90)).await;
        assert!(syncs.refreshing());
    }

    #[tokio::test(start_paused = true)]
    async fn a_rate_limit_pause_answers_paused() {
        let (syncs, _) = syncs();
        syncs.set_paused(Instant::now() + Duration::from_secs(90));
        assert_eq!(syncs.ask(true), SyncAsk::Paused(Duration::from_secs(90)));
        assert_eq!(syncs.status(), SyncStatus::Paused(Duration::from_secs(90)));
    }

    #[tokio::test(start_paused = true)]
    async fn others_requests_are_held_back_while_polling_is_or_needs_whats_left() {
        let (syncs, budget) = syncs();
        assert_eq!(syncs.held_back(), None);
        syncs.set_paused(Instant::now() + Duration::from_secs(90));
        assert_eq!(syncs.held_back(), Some(Duration::from_secs(90)));
        tokio::time::advance(Duration::from_secs(90)).await;
        assert_eq!(syncs.held_back(), None);
        // The reserve is a tenth.
        graphql(&budget, 500, 4500);
        assert_eq!(syncs.held_back(), None);
        graphql(&budget, 499, 4501);
        assert!(syncs.held_back().is_some());
    }

    /// Focus syncs hold back while what's left wouldn't cover the timed
    /// syncs until the reset and the reserve; the timed sync and Refresh
    /// now don't.
    #[tokio::test(start_paused = true)]
    async fn the_back_off_holds_focus_syncs_but_not_the_timed_one() {
        let (syncs, budget) = syncs();
        syncs.tui_report(true);
        // Before any headers, a focus sync runs.
        assert_eq!(syncs.ask(false), SyncAsk::Started);
        assert_eq!(
            syncs.take(Instant::now()),
            Some(Cause::Asked { force: false })
        );
        syncs.start(Instant::now(), Cause::Focus);
        syncs.finish(Instant::now(), true);

        // A sync costs 100; an hour to the reset is six timed syncs more,
        // and the reserve is 500: 1,200 in all.
        graphql(&budget, 5000, 0);
        run(&syncs, &budget, Cause::Timed, 100);
        tokio::time::advance(DEFAULT_MIN_REFRESH).await;
        graphql(&budget, 1200, 3800);
        assert_eq!(syncs.take(Instant::now()), Some(Cause::Focus));
        run(&syncs, &budget, Cause::Focus, 1);
        tokio::time::advance(DEFAULT_MIN_REFRESH).await;
        assert_eq!(syncs.take(Instant::now()), None);
        let hour = Duration::from_secs(3600);
        assert_eq!(
            syncs.status(),
            SyncStatus::BudgetLow(UNIX_EPOCH + Duration::from_secs(WALL) + hour)
        );
        assert_eq!(syncs.ask(false), SyncAsk::Budget(hour));
        // Held, it's tried again an interval on, not at every wake.
        assert_eq!(
            syncs.next(Instant::now()),
            Some(Instant::now() + DEFAULT_MIN_REFRESH)
        );

        // The timed sync runs all the same.
        tokio::time::advance(DEFAULT_RECONCILE).await;
        assert_eq!(syncs.take(Instant::now()), Some(Cause::Timed));
        syncs.start(Instant::now(), Cause::Timed);
        syncs.finish(Instant::now(), false);

        // Refresh now needs only its own cost.
        graphql(&budget, 100, 4900);
        assert_eq!(syncs.ask(true), SyncAsk::Started);
        assert!(syncs.take(Instant::now()).unwrap().forced());
        syncs.finish(Instant::now(), false);
        graphql(&budget, 99, 4901);
        assert_eq!(syncs.ask(true), SyncAsk::Budget(hour));
    }

    /// The cost is the largest of the last whole syncs; one stopped early
    /// or across a reset doesn't count.
    #[tokio::test(start_paused = true)]
    async fn a_sync_costs_the_most_a_recent_whole_one_spent() {
        let (syncs, budget) = syncs();
        graphql(&budget, 5000, 0);
        run(&syncs, &budget, Cause::Timed, 300);
        run(&syncs, &budget, Cause::Timed, 100);
        // Stopped early: under-reads.
        syncs.start(Instant::now(), Cause::Timed);
        graphql(&budget, 3000, 2000);
        syncs.finish(Instant::now(), false);
        // Across a reset: `used` starts again.
        syncs.start(Instant::now(), Cause::Timed);
        budget.note(
            "graphql",
            Quota {
                limit: 5000,
                remaining: 4000,
                used: 1000,
                reset: WALL + 7200,
            },
        );
        syncs.finish(Instant::now(), true);
        assert_eq!(syncs.state().cost("graphql"), Some(300));
        for _ in 0..RECENT_COSTS {
            run(&syncs, &budget, Cause::Timed, 10);
        }
        assert_eq!(syncs.state().cost("graphql"), Some(10));
    }

    /// A tab in view counts until its report is older than the timeout,
    /// and wakes the poller as it starts to.
    #[tokio::test(start_paused = true)]
    async fn a_tab_counts_until_it_hides_or_stops_reporting() {
        let (syncs, _) = syncs();
        assert!(!syncs.focused());
        syncs.tab("a", true, Duration::ZERO);
        tokio::time::timeout(Duration::from_secs(1), syncs.changed())
            .await
            .unwrap();
        assert!(syncs.focused());
        // Two tabs: one hidden leaves the other in front, and each
        // expires on its own last report.
        tokio::time::advance(TAB_EXPIRY / 2).await;
        syncs.tab("b", true, Duration::ZERO);
        syncs.tab("a", false, Duration::ZERO);
        assert!(syncs.focused());
        syncs.tab("a", true, Duration::ZERO);
        tokio::time::advance(TAB_EXPIRY / 2).await;
        syncs.tab("b", true, Duration::ZERO);
        tokio::time::advance(TAB_EXPIRY / 2 + Duration::from_secs(1)).await;
        assert!(syncs.focused(), "b reported more lately than a");
        tokio::time::advance(TAB_EXPIRY / 2).await;
        assert!(!syncs.focused());
        // The TUI and a tab together: either keeps it in front.
        syncs.tab("a", true, Duration::ZERO);
        syncs.tui_report(true);
        syncs.tab("a", false, Duration::ZERO);
        assert!(syncs.focused());
        syncs.tui_report(false);
        assert!(!syncs.focused());
    }

    /// A beat the report that the tab was hidden overtook doesn't bring
    /// it back; a later one does. Unnumbered reports are taken in the
    /// order they come.
    #[tokio::test(start_paused = true)]
    async fn a_beat_arriving_after_the_tab_hid_is_ignored() {
        let (syncs, _) = syncs();
        syncs.report("a", Some(1), true, Duration::ZERO);
        assert!(syncs.focused());
        syncs.report("a", Some(3), false, Duration::ZERO);
        assert!(!syncs.focused());
        syncs.report("a", Some(2), true, Duration::ZERO);
        assert!(!syncs.focused(), "the late beat");
        syncs.report("a", Some(3), true, Duration::ZERO);
        assert!(!syncs.focused(), "the same number again");
        syncs.report("a", Some(4), true, Duration::ZERO);
        assert!(syncs.focused(), "shown again");
        // Gone past the timeout, the tab starts over.
        syncs.report("a", Some(5), false, Duration::ZERO);
        tokio::time::advance(TAB_EXPIRY).await;
        syncs.report("a", Some(1), true, Duration::ZERO);
        assert!(syncs.focused());
        syncs.tab("b", false, Duration::ZERO);
        syncs.tab("b", true, Duration::ZERO);
        syncs.report("a", Some(6), false, Duration::ZERO);
        assert!(syncs.focused(), "b, unnumbered");
    }

    /// A full table of tabs makes room for a new one by dropping a hidden
    /// tab, the longest hidden first, and only ignores a new tab's report
    /// when every tab kept is visible.
    #[tokio::test(start_paused = true)]
    async fn hidden_tabs_make_room_for_new_ones() {
        let (syncs, _) = syncs();
        for i in 0..MAX_TABS - 2 {
            syncs.tab(&format!("shown-{i}"), true, Duration::from_secs(3600));
        }
        syncs.report("hid-first", Some(1), false, Duration::ZERO);
        tokio::time::advance(Duration::from_millis(10)).await;
        syncs.report("hid-later", Some(1), false, Duration::ZERO);
        assert!(!syncs.focused());
        syncs.tab("new", true, Duration::ZERO);
        assert!(syncs.focused(), "room made");
        let kept = |id: &str| syncs.state().tabs.contains_key(id);
        assert!(!kept("hid-first"), "the longest hidden goes");
        assert!(kept("hid-later"));
        tokio::time::advance(Duration::from_millis(10)).await;
        syncs.tab("new", false, Duration::ZERO);
        syncs.tab("newer", true, Duration::ZERO);
        assert!(syncs.focused());
        assert!(!kept("hid-later"));
        // Every tab visible: a new one is ignored.
        syncs.tab("new", true, Duration::from_secs(3600));
        syncs.tab("newer", false, Duration::ZERO);
        assert!(kept("newer"), "hidden, and kept");
        syncs.tab("newer", true, Duration::from_secs(3600));
        syncs.tab("newest", true, Duration::ZERO);
        assert!(!kept("newest"));
        assert!(!syncs.focused());
    }

    /// A visible tab still reporting leaves the front once its input is
    /// older than the idle window, and comes back, waking the poller, at
    /// its next input. The TUI's focus doesn't go idle that way.
    #[tokio::test(start_paused = true)]
    async fn a_visible_tab_left_alone_leaves_the_front() {
        let (syncs, _) = syncs();
        syncs.tab("a", true, Duration::ZERO);
        let beat = Duration::from_secs(1);
        let mut idle = Duration::ZERO;
        while idle + beat < TAB_IDLE {
            tokio::time::advance(beat).await;
            idle += beat;
            syncs.tab("a", true, idle);
            assert!(syncs.focused(), "{idle:?}");
        }
        tokio::time::advance(beat).await;
        idle += beat;
        syncs.tab("a", true, idle);
        assert!(!syncs.focused());
        // Judged as time goes on, between reports too.
        let (between, _) = super::tests::syncs();
        between.tab("b", true, TAB_IDLE.checked_sub(beat).unwrap());
        assert!(between.focused());
        tokio::time::advance(beat).await;
        assert!(!between.focused());

        // A page that doesn't say when it was used counts as idle.
        between.tab("c", true, Duration::MAX);
        assert!(!between.focused());

        // Used again: back at once, and the poller hears of it.
        // The poller's wake from the first report, long taken.
        let _ = tokio::time::timeout(Duration::ZERO, syncs.changed()).await;
        syncs.tab("a", true, Duration::from_millis(200));
        assert!(syncs.focused());
        tokio::time::timeout(Duration::from_secs(1), syncs.changed())
            .await
            .unwrap();

        // The TUI in front by its terminal's reports stays, used or not.
        syncs.tab("a", false, Duration::ZERO);
        syncs.tui_report(true);
        tokio::time::advance(TAB_IDLE * 2).await;
        assert!(syncs.focused());
    }

    /// The TUI is in front as it starts, as a chat hands the terminal
    /// back, and at each key. A terminal that reports focus says when
    /// it's gone; without reports, it's gone after a spell with no key.
    #[tokio::test(start_paused = true)]
    async fn the_tui_is_in_front_from_its_start_keys_and_reports() {
        // No reports: as it starts, then idle.
        let (syncs, _) = syncs();
        syncs.tui_active();
        assert!(syncs.focused());
        tokio::time::advance(TUI_IDLE.checked_sub(Duration::from_secs(1)).unwrap()).await;
        syncs.tui_active();
        tokio::time::advance(TUI_IDLE.checked_sub(Duration::from_secs(1)).unwrap()).await;
        assert!(syncs.focused(), "a key restarts the idle spell");
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(!syncs.focused());
        // A chat has the terminal, then hands it back.
        syncs.tui_active();
        syncs.tui_gone();
        assert!(!syncs.focused());
        syncs.tui_active();
        assert!(syncs.focused());

        // Reports: in front until it says otherwise, idle or not; a key
        // after a missed report says it's back.
        let syncs = super::tests::syncs().0;
        syncs.tui_active();
        syncs.tui_report(true);
        tokio::time::advance(TUI_IDLE * 3).await;
        assert!(syncs.focused());
        syncs.tui_report(false);
        assert!(!syncs.focused());
        syncs.tui_active();
        assert!(syncs.focused());
        // After a chat, too.
        syncs.tui_gone();
        assert!(!syncs.focused());
        syncs.tui_active();
        assert!(syncs.focused());
    }
}
