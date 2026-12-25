//! Whose code search goes next. GitHub takes few of them a minute, over
//! everything the token does, and has a limit for them apart from the rest.

use std::{
    collections::VecDeque,
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use sanic_store::Asker;
use tokio::{sync::Notify, time::Instant};

/// How long GitHub counts a search for.
const WINDOW: Duration = Duration::from_mins(1);

/// How many searches go in a window: fewer than GitHub takes, since they
/// don't reach it as evenly as they leave.
const MOST: usize = 9;

/// How many of those one run or chat may have, so there are some for the next.
const MOST_OF_A_RUN: usize = 6;

/// The longest a limit that GitHub keeps answering with holds searches back.
const LONGEST_PAUSE: Duration = Duration::from_hours(1);

#[derive(Default)]
pub struct Turns {
    state: Mutex<State>,
    /// Told when a turn is taken or given up, or a limit is hit.
    changed: Notify,
}

#[derive(Default)]
struct State {
    /// When each search of the last window went, and for whom.
    sent: VecDeque<(Instant, Asker)>,
    waiting: Vec<Waiter>,
    tickets: u64,
    /// Until when GitHub's own limit holds all of them back.
    paused: Option<Instant>,
    /// How many times in a row it answered with one.
    limits: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Waiter {
    ticket: u64,
    by: Asker,
}

/// Gives up a waiter's place however its wait ends.
struct Place<'a>(&'a Turns, Waiter);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.state().waiting.retain(|waiter| *waiter != self.1);
        self.0.changed.notify_waiters();
    }
}

impl State {
    /// When `asker` may search next, as far as the limits go.
    fn free(&self, asker: Asker, now: Instant) -> Instant {
        // When the last `most` of those are down to one fewer.
        let room = |sent: Vec<Instant>, most: usize| {
            let oldest = sent.len().checked_sub(most)?;
            Some(sent[oldest] + WINDOW)
        };
        let all = self.sent.iter().map(|(at, _)| *at).collect();
        let own = self.sent.iter().filter(|(_, by)| *by == asker);
        [
            self.paused,
            room(all, MOST),
            room(own.map(|(at, _)| *at).collect(), MOST_OF_A_RUN),
        ]
        .into_iter()
        .flatten()
        .fold(now, Instant::max)
    }

    /// Which waiter goes next of those that could now: a chat's, since you're
    /// there, then one whose run or chat has gone least lately, then the one
    /// that has waited longest.
    fn next(&self, now: Instant) -> Option<Waiter> {
        let could = |waiter: &&Waiter| self.free(waiter.by, now) <= now;
        let order = |waiter: &&Waiter| {
            let last = self.sent.iter().rposition(|(_, by)| *by == waiter.by);
            (waiter.by.chat.is_none(), last, waiter.ticket)
        };
        self.waiting.iter().filter(could).min_by_key(order).copied()
    }
}

impl Turns {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for `asker`'s turn to search, until `by` at most, and takes it.
    /// `spent` says how long GitHub's limit is used up for, if it is. Gives
    /// when it was taken, for [`Turns::limited`] and [`Turns::answered`].
    ///
    /// # Errors
    ///
    /// How long until it may be worth asking again, if there's none by then.
    pub async fn take(
        &self,
        asker: impl Into<Asker>,
        by: Instant,
        spent: impl Fn() -> Option<Duration>,
    ) -> Result<Instant, Duration> {
        let asker = asker.into();
        let place = {
            let mut state = self.state();
            state.tickets += 1;
            let ticket = state.tickets;
            let waiter = Waiter { ticket, by: asker };
            state.waiting.push(waiter);
            Place(self, waiter)
        };
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Before looking, so nothing between that and the wait is missed.
            changed.as_mut().enable();
            let now = Instant::now();
            let free = {
                let mut state = self.state();
                while state
                    .sent
                    .front()
                    .is_some_and(|(at, _)| *at + WINDOW <= now)
                {
                    state.sent.pop_front();
                }
                let spent = spent().map_or(now, |left| now + left.min(WINDOW));
                let free = state.free(asker, now).max(spent);
                if free <= now && state.next(now) == Some(place.1) {
                    state.sent.push_back((now, asker));
                    return Ok(now);
                }
                free
            };
            // One another goes before is told when that has gone.
            let until = if free > now { free } else { by };
            if free > by || now >= by {
                return Err((free - now).max(Duration::from_secs(1)));
            }
            tokio::select! {
                () = changed => {}
                () = tokio::time::sleep_until(until.min(by)) => {}
            }
        }
    }

    /// GitHub answered the search that went at `sent` with a limit that ends
    /// in `retry_after`. Each that's still limited after the pause for the
    /// last holds them back for longer. One that went before that pause was
    /// over only tells of the same limit again.
    pub fn limited(&self, sent: Instant, retry_after: Duration) {
        let mut state = self.state();
        if state.paused.is_some_and(|until| sent < until) {
            let until = Instant::now() + retry_after.min(LONGEST_PAUSE);
            state.paused = state.paused.max(Some(until));
            drop(state);
            self.changed.notify_waiters();
            return;
        }
        let longer = WINDOW.saturating_mul(1 << state.limits.min(6));
        let pause = if state.limits == 0 {
            retry_after
        } else {
            retry_after.max(longer)
        };
        state.limits += 1;
        let until = Instant::now() + pause.min(LONGEST_PAUSE);
        state.paused = state.paused.max(Some(until));
        drop(state);
        self.changed.notify_waiters();
    }

    /// GitHub answered the search that went at `sent`. One that went before
    /// the last limit's pause was over says nothing of that limit.
    pub fn answered(&self, sent: Instant) {
        let mut state = self.state();
        if state.paused.is_none_or(|until| sent >= until) {
            state.limits = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    const SOON: Duration = Duration::from_secs(5);

    async fn take(
        turns: &Turns,
        run: impl Into<Asker>,
        wait: Duration,
    ) -> Result<Instant, Duration> {
        turns.take(run, Instant::now() + wait, || None).await
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_has_room_for_so_many_and_no_run_gets_them_all() {
        let turns = Turns::default();
        for _ in 0..MOST_OF_A_RUN {
            take(&turns, 1, SOON).await.unwrap();
        }
        assert_eq!(take(&turns, 1, SOON).await, Err(WINDOW));
        for _ in MOST_OF_A_RUN..MOST {
            take(&turns, 2, SOON).await.unwrap();
        }
        assert_eq!(take(&turns, 3, SOON).await, Err(WINDOW));
        // One that can wait gets its turn when the first is a window old.
        let began = Instant::now();
        take(&turns, 3, WINDOW).await.unwrap();
        assert_eq!(began.elapsed(), WINDOW);
    }

    #[tokio::test(start_paused = true)]
    async fn runs_that_wait_take_turns() {
        let turns = Arc::new(Turns::default());
        for run in [1, 1, 1, 1, 1, 2, 2, 2, 2] {
            take(&turns, run, SOON).await.unwrap();
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut waiting = Vec::new();
        for run in [2, 2, 1, 3] {
            let (turns, order) = (Arc::clone(&turns), Arc::clone(&order));
            waiting.push(tokio::spawn(async move {
                take(&turns, run, WINDOW * 2).await.unwrap();
                order.lock().unwrap().push(run);
            }));
            tokio::task::yield_now().await;
        }
        for waited in waiting {
            waited.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [3, 1, 2, 2]);
    }

    /// Its run's own searches don't count as its, and it waits for no run.
    #[tokio::test(start_paused = true)]
    async fn a_chat_goes_ahead_of_runs() {
        let turns = Arc::new(Turns::default());
        let chat = Asker {
            run: 1,
            chat: Some(1),
        };
        for run in [1, 1, 1, 1, 1, 1, 2, 2] {
            take(&turns, run, SOON).await.unwrap();
        }
        take(&turns, chat, SOON).await.unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut waiting = Vec::new();
        for asker in [3.into(), chat] {
            let (turns, order) = (Arc::clone(&turns), Arc::clone(&order));
            waiting.push(tokio::spawn(async move {
                take(&turns, asker, WINDOW * 2).await.unwrap();
                order.lock().unwrap().push(asker);
            }));
            tokio::task::yield_now().await;
        }
        for waited in waiting {
            waited.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [chat, 3.into()]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_thats_given_up_leaves_its_place() {
        let turns = Turns::default();
        for _ in 0..MOST {
            turns.state().sent.push_back((Instant::now(), 9.into()));
        }
        let gone = tokio::time::timeout(SOON, take(&turns, 1, WINDOW * 2)).await;
        assert!(gone.is_err());
        assert!(turns.state().waiting.is_empty());
        take(&turns, 2, WINDOW).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn githubs_own_limits_hold_every_run_back_and_for_longer_each_time() {
        let turns = Turns::default();
        let left = Duration::from_secs(20);
        let by = Instant::now() + SOON;
        assert_eq!(turns.take(1, by, || Some(left)).await, Err(left));

        turns.limited(take(&turns, 1, SOON).await.unwrap(), left);
        assert_eq!(take(&turns, 1, SOON).await, Err(left));
        assert_eq!(take(&turns, 2, SOON).await, Err(left));
        tokio::time::advance(left).await;
        turns.limited(take(&turns, 1, SOON).await.unwrap(), left);
        assert_eq!(take(&turns, 1, SOON).await, Err(WINDOW * 2));
        tokio::time::advance(WINDOW * 2).await;
        turns.answered(take(&turns, 1, SOON).await.unwrap());
        turns.limited(take(&turns, 1, SOON).await.unwrap(), left);
        assert_eq!(take(&turns, 1, SOON).await, Err(left));
    }

    /// Searches that go at once meet the same limit, which is one limit.
    #[tokio::test(start_paused = true)]
    async fn searches_already_on_their_way_dont_make_a_limit_longer() {
        let turns = Turns::default();
        let left = Duration::from_secs(20);
        let mut sent = Vec::new();
        for run in [1, 1, 1, 2, 2, 2, 3] {
            sent.push(take(&turns, run, SOON).await.unwrap());
        }
        let answered = sent.pop().unwrap();
        for sent in sent {
            turns.limited(sent, left);
        }
        assert_eq!(take(&turns, 4, SOON).await, Err(left));
        tokio::time::advance(left).await;
        let again = take(&turns, 4, SOON).await.unwrap();
        // Nor does one say that the limit is over.
        turns.answered(answered);
        turns.limited(again, left);
        assert_eq!(take(&turns, 4, SOON).await, Err(WINDOW * 2));
    }
}
