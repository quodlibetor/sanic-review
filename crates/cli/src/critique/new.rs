//! A review of a PR for a critique's sake, in a data directory of its own: as
//! `serve` does one that you start by hand, by the same code, without the rest
//! of `serve`. See Critiques in `docs/DESIGN.md` for how it differs.

use std::{
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use sanic_core::{
    clock::SystemClock,
    config::{Config, Profile},
    hold::{HeadCheck, Shown},
    pr::{PrKey, is_login},
    run::QueuedRun,
};
use sanic_github::{ApiError, Client, Token};
use sanic_store::{MAX_BODY_TRIES, RetryAfter, Store};
use tokio::sync::mpsc;
use tracing::{info, warn};

use super::{Failure, Stop, report::Critique, review::Review};
use crate::{
    poll::{Fetched, Poller},
    references::References,
    serve::{CANCEL_LIMIT, open_to_agents},
    sync::Syncs,
    work::{Job, Worker},
};

/// GitHub, and who you are there.
pub struct Viewer {
    github: Client,
    me: String,
}

impl Viewer {
    pub async fn look(config: &Config) -> Result<Self> {
        let github = Client::new(&config.github.api_url, Token::discover()?)?;
        let me = github.viewer_login().await;
        let me = me.wrap_err("identifying the GitHub user")?;
        Ok(Self { github, me })
    }
}

/// Your `serve`, whose `.claude` holds a new review goes by.
#[derive(Clone, Copy)]
pub struct Serve<'a> {
    pub data_dir: &'a Path,
    /// Whether you said that you have none, so there's nothing to go by if it
    /// has no database there.
    pub none: bool,
}

/// Reviews `key` in `dir`, a data directory with nothing in it yet but its
/// mirrors, and gives that review, however it ended. `serve` is your own,
/// which is only read.
pub async fn review(
    key: &PrKey,
    viewer: &Viewer,
    config: &Arc<Config>,
    (dir, serve): (&Path, Serve<'_>),
    stop: &Stop,
    critique: &mut Critique,
) -> Result<Review, Failure> {
    let Viewer { github, me } = viewer;
    let db = dir.join("state.db");
    let store = Store::open(&db)?;
    store.set_viewer(me)?;
    store.set_ignore_authors(&config.github.ignore_authors)?;
    let runs = Arc::new(Mutex::new(Store::open(&db)?));
    let syncs = Syncs::new(config, github.budget().clone(), Arc::new(SystemClock));
    if let Some(wait) = syncs.held_back() {
        return Err(eyre!(
            "what's left of GitHub's rate limit is kept for `serve`; it resets in {}s",
            wait.as_secs()
        )
        .into());
    }

    let mut poller = Poller::new(github.clone(), store, Arc::clone(config), me.clone());
    let worker = Arc::new(Worker::new(dir, Arc::clone(&runs), config, me));
    worker.set_visibilities(Arc::new(github.clone()));
    let run = tokio::select! {
        run = prepare(key, &mut poller, &worker, &runs, (dir, serve), critique) => run?,
        () = stop.stopped() => return Err(Failure::Interrupted),
    };

    let asked = open_to_agents(&worker, dir, &runs, github, &syncs).await;
    info!(url = %key.url(), "reviewing");
    let (jobs, queue) = mpsc::unbounded_channel();
    jobs.send(Job {
        run: run.clone(),
        automatic: false,
    })
    .map_err(|_| eyre!("the review couldn't be started"))?;
    // It's the only one, so the work ends with it.
    drop(jobs);
    let work = Arc::clone(&worker).work(queue);
    tokio::pin!(work);
    tokio::select! {
        () = &mut work => {}
        () = stop.stopped() => {
            worker.cancel_all();
            if tokio::time::timeout(CANCEL_LIMIT, &mut work).await.is_err() {
                warn!(url = %key.url(), "the review didn't stop in {CANCEL_LIMIT:?}");
            }
        }
    }
    if let Some(asked) = asked {
        asked.abort();
        let _ = asked.await;
    }
    if stop.has() {
        return Err(Failure::Interrupted);
    }
    let store = runs.lock().unwrap_or_else(PoisonError::into_inner);
    // One that failed has none on record, and may have had one all the same.
    let session = store.session_run(run.id)?.map(|s| s.session_id);
    Ok(Review::read(&store, dir, run, session)?)
}

/// Gets everything `key`'s review needs before it starts, and queues it as one
/// started by hand. Refuses it if it's not to be reviewed.
async fn prepare(
    key: &PrKey,
    poller: &mut Poller<Client>,
    worker: &Worker,
    runs: &Arc<Mutex<Store>>,
    (dir, serve): (&Path, Serve<'_>),
    critique: &mut Critique,
) -> Result<QueuedRun, Failure> {
    let store = || runs.lock().unwrap_or_else(PoisonError::into_inner);
    let refused = |why: &str| Err(Failure::Refused(why.into()));
    let fetched = match poller.fetch_pinned(key).await? {
        Fetched::Stored(fetched) => fetched,
        Fetched::NotOpen => return refused("it's closed, merged, or not visible to the token"),
        Fetched::NoProfile => return refused("no profile covers it"),
        Fetched::Full | Fetched::RateLimited(_) => {
            return Err(eyre!("the PR couldn't be recorded").into());
        }
    };
    critique.head = Some(fetched.snapshot.head_sha.clone());
    critique.profile = Some(fetched.profile.clone());
    settle_comments(key, poller).await?;

    let request = store().review_request(key)?;
    let request = request.ok_or_else(|| eyre!("the PR wasn't recorded"))?;
    let copied = copy_holds(serve, &mut store());
    // As before any review, your own aren't held.
    let own = is_login(&request.author, poller.me());
    if own {
        if let Err(why) = copied {
            warn!(url = %key.url(), "going on without `serve`'s `.claude` holds: {why}");
        }
    } else {
        copied.map_err(Failure::Refused)?;
        let (base, head) = (&request.base_sha, &request.head_sha);
        worker.check_head(key, base, head).await;
        let (why, check) = {
            let store = store();
            let why = store.claude_holds_run(key, base, head)?;
            (why, store.head_check(key, base, head)?)
        };
        match (why, check) {
            (None, _) => {}
            (Some(why), HeadCheck::Failed(err)) => {
                return Err(look_first(&format!("{why} ({err})")));
            }
            (Some(why), _) => return Err(look_first(why)),
        }
    }

    // A review waits only so long for these, since `serve` fetched them long
    // before. Here nothing did.
    let mut profiles = poller.config().profiles.iter();
    let profile = profiles.find(|p| p.name == request.profile);
    let repos = profile.map(Profile::reference_repos);
    let references = Arc::new(References::new(
        dir,
        Arc::clone(runs),
        Arc::new(SystemClock),
    ));
    let git_url = &poller.config().github.git_url;
    references
        .prepare(git_url, &repos.unwrap_or_default())
        .await;

    let mut store = store();
    let queued = store.queue_review_by_hand(&request, None)?;
    let run = queued.ok_or_else(|| eyre!("the review couldn't be queued"))?;
    // Yours isn't held for what's known of it. Another's was held for nothing.
    let known = if own {
        Shown::of(store.claude_hold(key)?.as_ref())
    } else {
        Shown::default()
    };
    if !store.start_past(&run, &known)? {
        return Err(look_first("something in its `.claude` turned up meanwhile"));
    }
    Ok(run)
}

/// Fetches the text of `key`'s comments, as a run waits for it before it
/// starts: each that fails a few times is gone without.
async fn settle_comments(key: &PrKey, poller: &mut Poller<Client>) -> Result<()> {
    let cursor = poller.store().attempt_cursor()?;
    for round in 1..=MAX_BODY_TRIES {
        match poller.detail_round(key, cursor).await {
            Ok(false) => break,
            Ok(true) => {}
            Err(err @ (ApiError::RateLimited { .. } | ApiError::Unauthorized)) => {
                return Err(err.into());
            }
            Err(err) => warn!(url = %key.url(), "fetching comments failed: {err}"),
        }
        let wait: Duration = RetryAfter::Asked.after(round);
        tokio::time::sleep(wait).await;
    }
    let missing = poller.store().stale_bodies(key)?.len();
    if missing > 0 {
        warn!(url = %key.url(), comments = missing, "reviewing without the latest text of some comments");
    }
    Ok(())
}

fn look_first(why: &str) -> Failure {
    Failure::Refused(format!(
        "{why}, so you have to look at it first. Start its review from the dashboard, past the \
         warning, and critique that run by its id"
    ))
}

/// Has `store` hold for `.claude` what `serve`'s database does, for the PR and
/// for any its agent asks for: a finding there may be from a head that has been
/// rewritten since. The error says why there's nothing to go by.
fn copy_holds(serve: Serve<'_>, store: &mut Store) -> Result<(), String> {
    let db = serve.data_dir.join("state.db");
    let unread = |err: &dyn std::fmt::Display| {
        format!(
            "which PRs `serve` holds for `.claude` couldn't be read from {}: {err}",
            db.display()
        )
    };
    match db.try_exists() {
        Ok(true) => {}
        Ok(false) if serve.none => return Ok(()),
        Ok(false) => {
            return Err(format!(
                "there's no database of `serve`'s at {}, which would say whether it's held for \
                 `.claude`. Name its directory with `--data-dir`, or if you have no `serve`, say \
                 so with `--no-serve`",
                db.display()
            ));
        }
        Err(err) => return Err(unread(&err)),
    }
    Store::open_untouched(&db)
        .and_then(|from| store.copy_claude_holds(&from))
        .map_err(|err| unread(&format!("{err:#}")))
}
