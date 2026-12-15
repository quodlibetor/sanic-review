//! What the run gate needs from the rest of `serve`: a summary of a run's
//! PR from the poller, its details, word of each detail write, and a way
//! to queue a review of a head the PR moved to.

use sanic_core::{config::Effort, pr::PrKey};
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
}
