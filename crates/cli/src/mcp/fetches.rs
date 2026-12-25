//! Fetches that go on after the call that started them.
//!
//! The first one of a large repository can take longer than a call may. If it
//! stopped with the call, every later one would start from nothing.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex, PoisonError},
};

use color_eyre::eyre::{Result, eyre};
use tokio::sync::watch;

/// What a fetch came to: `None` while it goes on, and otherwise its result,
/// or why it failed, for the log.
type Outcome<T> = Option<Result<T, String>>;

/// The fetches going on, each by what it's for.
pub struct Fetches<K, T> {
    running: Arc<Mutex<HashMap<K, watch::Receiver<Outcome<T>>>>>,
}

impl<K, T> Default for Fetches<K, T> {
    fn default() -> Self {
        Self {
            running: Arc::default(),
        }
    }
}

/// Takes a fetch off the list when it's over, a panic included.
struct Listed<K: Eq + Hash, T> {
    running: Arc<Mutex<HashMap<K, watch::Receiver<Outcome<T>>>>>,
    key: K,
}

impl<K: Eq + Hash, T> Drop for Listed<K, T> {
    fn drop(&mut self) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        running.remove(&self.key);
    }
}

impl<K, T> Fetches<K, T>
where
    K: Clone + Eq + Hash + Send + 'static,
    T: Clone + Send + Sync + 'static,
{
    /// What `fetch` comes to, or the one for `key` that's going on already.
    /// Giving up on this leaves it going, for the next that asks, so `fetch`
    /// has to end by itself. Stopping the runtime, as `serve` does when it
    /// ends, stops it too.
    pub async fn share(
        &self,
        key: K,
        fetch: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let mut outcome = {
            let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(outcome) = running.get(&key) {
                outcome.clone()
            } else {
                let (tell, outcome) = watch::channel(None);
                running.insert(key.clone(), outcome.clone());
                let listed = Listed {
                    running: Arc::clone(&self.running),
                    key,
                };
                tokio::spawn(async move {
                    let result = fetch.await.map_err(|err| format!("{err:?}"));
                    drop(listed);
                    tell.send_replace(Some(result));
                });
                outcome
            }
        };
        let done = outcome.wait_for(Option::is_some).await;
        match done.ok().and_then(|done| done.clone()) {
            Some(Ok(fetched)) => Ok(fetched),
            Some(Err(why)) => Err(eyre!(why)),
            None => Err(eyre!("the fetch crashed")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use tokio::sync::oneshot;

    use super::*;

    #[tokio::test]
    async fn one_fetch_answers_all_who_ask_and_outlives_those_who_give_up() {
        let fetches = Fetches::<&str, u32>::default();
        let begun = Arc::new(AtomicU32::new(0));
        let (go, wait) = oneshot::channel();
        let fetch = |wait: Option<oneshot::Receiver<()>>| {
            let begun = Arc::clone(&begun);
            async move {
                begun.fetch_add(1, Ordering::SeqCst);
                if let Some(wait) = wait {
                    wait.await?;
                }
                Ok(7)
            }
        };
        let short = std::time::Duration::from_millis(50);
        let first = tokio::time::timeout(short, fetches.share("rings", fetch(Some(wait))));
        assert!(first.await.is_err());
        let go = async {
            tokio::task::yield_now().await;
            go.send(()).unwrap();
        };
        let again = fetches.share("rings", fetch(None));
        let (again, ()) = tokio::join!(again, go);
        assert_eq!(again.unwrap(), 7);
        assert_eq!(begun.load(Ordering::SeqCst), 1);
        // Once it's over, the next one asks again.
        fetches.share("rings", fetch(None)).await.unwrap();
        assert_eq!(begun.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn one_that_fails_or_crashes_can_be_made_again() {
        let fetches = Fetches::<&str, u32>::default();
        let failed = fetches.share("rings", async { Err(eyre!("boom")) }).await;
        assert!(failed.unwrap_err().to_string().contains("boom"));
        let crash = async { panic!("a crash on purpose") };
        assert!(fetches.share("rings", crash).await.is_err());
        assert_eq!(fetches.share("rings", async { Ok(1) }).await.unwrap(), 1);
    }
}
