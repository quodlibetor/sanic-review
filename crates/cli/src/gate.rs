//! What the run gate needs from the rest of `serve`: a summary of a run's
//! PR from the poller, its details, word of each detail write, and a way
//! to queue a review of a head the PR moved to.

use std::{collections::HashMap, sync::Arc};

use sanic_core::{config::Effort, pr::PrKey};
use sanic_web::RunWait;
use tokio::sync::{mpsc, oneshot, watch};

/// What the poller did with an asked summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Summarized {
    /// GitHub answered for the PR and it's recorded: open, closed or not
    /// visible. `false` if the fetch failed, which leaves the store as it
    /// was.
    pub(crate) fetched: bool,
    /// The summary raised a `Push`, which the scheduler reviews the new
    /// head for by the usual path.
    pub(crate) pushed: bool,
}

/// A PR to fetch a summary of now, and where to say it's done.
pub(crate) type SummaryAsk = (PrKey, oneshot::Sender<Summarized>);

/// A review of the head a PR moved to while a run of an older one waited
/// to start, queued in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Replace {
    /// For a run started or released by hand: started as Review all left
    /// starts one, at the run's effort, once the new head's `.claude`
    /// check finds nothing.
    ByHand { key: PrKey, effort: Option<Effort> },
    /// For an automatic run no `Push` replaces: queued as intake queues
    /// one, under every hold.
    Automatic(PrKey),
}

/// The worker's ends of the channels the gate uses.
#[derive(Debug, Clone)]
pub(crate) struct Gate {
    pub(crate) summaries: mpsc::UnboundedSender<SummaryAsk>,
    pub(crate) details: mpsc::UnboundedSender<PrKey>,
    /// Moves after each detail write.
    pub(crate) written: watch::Receiver<u64>,
    pub(crate) replace: mpsc::UnboundedSender<Replace>,
    /// What each run in the gate waits for, by run id, which its strip
    /// shows.
    pub(crate) waits: Arc<watch::Sender<HashMap<i64, RunWait>>>,
}

impl Gate {
    /// Says run `run` waits for `wait` until the returned guard drops.
    pub(crate) fn waiting(&self, run: i64, wait: RunWait) -> Waiting {
        self.waits.send_modify(|waits| {
            waits.insert(run, wait);
        });
        Waiting {
            waits: Arc::clone(&self.waits),
            run,
        }
    }
}

/// A run's entry in [`Gate::waits`], taken out when this drops.
#[must_use = "the wait ends when this drops"]
pub(crate) struct Waiting {
    waits: Arc<watch::Sender<HashMap<i64, RunWait>>>,
    run: i64,
}

impl Waiting {
    /// Now waits for `wait`.
    pub(crate) fn now(&self, wait: RunWait) {
        self.waits.send_modify(|waits| {
            waits.insert(self.run, wait);
        });
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.waits.send_modify(|waits| {
            waits.remove(&self.run);
        });
    }
}
