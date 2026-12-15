//! The detail queue: PRs whose comment bodies something asked for (a
//! page, the submit or revise form, a run), fetched by the poller ahead of
//! its summary queue, each retried on its own short backoff until nothing
//! it waits for is left.

use std::collections::VecDeque;

use sanic_core::pr::PrKey;
use sanic_store::RetryAfter;
use tokio::time::Instant;

/// A PR asked for, and where its wait stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetailAsk {
    pub(crate) key: PrKey,
    /// The attempt cursor when it was last asked for: attempts before it
    /// don't count toward settling it.
    pub(crate) cursor: i64,
    /// Rounds fetched since then.
    pub(crate) round: u32,
    /// When its next round may go.
    due: Instant,
}

/// PRs asked for, first asked first.
#[derive(Debug, Default)]
pub(crate) struct DetailQueue {
    asks: VecDeque<DetailAsk>,
}

impl DetailQueue {
    /// Puts `key` at the front, due now, its wait beginning at `cursor`
    /// whether or not it was already queued: an ask counts attempts from
    /// itself on, which every earlier ask's wait counts too.
    pub(crate) fn ask(&mut self, key: PrKey, cursor: i64, now: Instant) {
        self.asks.retain(|ask| ask.key != key);
        self.asks.push_front(DetailAsk {
            key,
            cursor,
            round: 0,
            due: now,
        });
    }

    /// When the soonest round is due, if any is queued.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.asks.iter().map(|ask| ask.due).min()
    }

    /// The first ask due by `now`, taken off the queue.
    pub(crate) fn take_due(&mut self, now: Instant) -> Option<DetailAsk> {
        let at = self.asks.iter().position(|ask| ask.due <= now)?;
        self.asks.remove(at)
    }

    /// Queues `ask` again after a round that left something to fetch, due
    /// once [`RetryAfter::Asked`]'s backoff has passed.
    pub(crate) fn retry(&mut self, mut ask: DetailAsk, now: Instant) {
        ask.round += 1;
        ask.due = now + RetryAfter::Asked.after(ask.round);
        self.asks.push_back(ask);
    }

    /// Puts `ask` back at the front as it was, after a rate limit stopped
    /// its round: a pause doesn't count as one.
    pub(crate) fn put_back(&mut self, ask: DetailAsk) {
        if !self.asks.iter().any(|queued| queued.key == ask.key) {
            self.asks.push_front(ask);
        }
    }

    /// The PRs queued.
    pub(crate) fn keys(&self) -> impl Iterator<Item = &PrKey> {
        self.asks.iter().map(|ask| &ask.key)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sanic_core::repo::RepoName;

    use super::*;

    fn key(number: u32) -> PrKey {
        PrKey {
            repo: RepoName::new("org", "repo"),
            number,
        }
    }

    #[test]
    fn asks_go_first_and_retries_back_off() {
        let now = Instant::now();
        let mut queue = DetailQueue::default();
        queue.ask(key(1), 10, now);
        queue.ask(key(2), 11, now);
        let first = queue.take_due(now).unwrap();
        assert_eq!((first.key.number, first.cursor), (2, 11));
        queue.retry(first, now);
        assert_eq!(queue.take_due(now).unwrap().key.number, 1);
        assert_eq!(queue.take_due(now), None);
        assert_eq!(queue.next_due(), Some(now + Duration::from_secs(5)));
        let later = now + Duration::from_secs(5);
        let again = queue.take_due(later).unwrap();
        assert_eq!(again.round, 1);
        queue.retry(again, later);
        assert_eq!(queue.next_due(), Some(later + Duration::from_secs(15)));
        // Asked again: due now, counting from the new cursor.
        queue.ask(key(2), 20, later);
        let asked = queue.take_due(later).unwrap();
        assert_eq!((asked.round, asked.cursor), (0, 20));
        assert!(queue.keys().next().is_none());
        // A rate limit puts it back as it was.
        queue.put_back(asked.clone());
        assert_eq!(queue.take_due(later), Some(asked));
    }
}
