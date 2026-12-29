//! Time an agent spends on what its run would have waited for before it
//! started, had it not been able to ask for that later.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::time::Instant;

/// How long a run's calls have waited so far, up to a limit. Calls that wait at
/// once count once. By default nothing does.
#[derive(Debug, Default)]
pub struct Waits {
    limit: Duration,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    going: u32,
    /// When the first of those going on began.
    since: Option<Instant>,
    /// What came to an end before it.
    past: Duration,
}

/// A wait that goes on until this is dropped.
#[derive(Debug)]
#[must_use]
pub struct Waiting(Arc<Waits>);

impl Waits {
    #[must_use]
    pub fn up_to(limit: Duration) -> Self {
        Self {
            limit,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn begin(self: &Arc<Self>) -> Waiting {
        let mut state = self.state();
        state.going += 1;
        state.since.get_or_insert_with(Instant::now);
        drop(state);
        Waiting(Arc::clone(self))
    }

    #[must_use]
    pub fn total(&self) -> Duration {
        let state = self.state();
        let now = state.since.map_or(Duration::ZERO, |since| since.elapsed());
        (state.past + now).min(self.limit)
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.going -= 1;
        if state.going == 0
            && let Some(since) = state.since.take()
        {
            state.past += since.elapsed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn waits_at_once_count_once_and_only_so_far() {
        let secs = Duration::from_secs;
        let waits = Arc::new(Waits::up_to(secs(10)));
        let first = waits.begin();
        tokio::time::advance(secs(2)).await;
        let second = waits.begin();
        tokio::time::advance(secs(2)).await;
        drop(first);
        tokio::time::advance(secs(2)).await;
        assert_eq!(waits.total(), secs(6));
        drop(second);
        tokio::time::advance(secs(30)).await;
        assert_eq!(waits.total(), secs(6));
        let _third = waits.begin();
        tokio::time::advance(secs(30)).await;
        assert_eq!(waits.total(), secs(10));
    }
}
