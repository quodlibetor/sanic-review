//! The foreground `serve` loop.
//!
//! One task does all the polling in turn: reconcile and notification polls
//! queue PRs, then each queued PR is refreshed. Keeping it sequential means
//! a PR is never refreshed twice at once. A config file change is picked up
//! between cycles. Refreshes with triggers go to the scheduler, which
//! debounces them into queued runs for the worker.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io::IsTerminal,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use color_eyre::{
    Section,
    eyre::{Result, WrapErr, eyre},
};
use sanic_core::{
    authors::{PreferredAuthors, TeamMembers},
    clock::{RecencyWindow, SystemClock, WindowChoice},
    config::{
        Config, DEFAULT_API_URL, Effort, Keys, SlackEmoji, Unloadable, default_config_path,
        default_data_dir,
    },
    hold::{HeadCheck, Shown},
    label::LabelName,
    local::Locals,
    manual::ManualReviews,
    pr::{PrKey, TeamRef, is_login},
    run::{QueuedRun, ReviewRequest, ReviewTrigger},
    skip::SkipRules,
    trigger::Trigger,
};
use sanic_github::{ApiError, Client, MAX_SUMMARIES, Token};
use sanic_runner::{
    downloads::{Downloads, Lines},
    mirror::Mirrors,
    packages::{CratesIo, Packages},
    place::Place,
    review::RunSettings,
    vcs::VcsResolver,
};
use sanic_store::{
    Cancelled, Direction, GroupRequest, LabelKind, Moved, Refusal, Regeneration, Release,
    StackToAdd, Store,
};
use sanic_web::{
    Dashboard, INTAKE_LIMIT, Intake, IntakeRefusal, Intaken, MAX_INTAKE_PRS, Previewed, RunWait,
    SyncAsk, SyncStatus, Tracked, added_words, other_kind_words,
};
use tokio::{
    sync::{Semaphore, mpsc, oneshot, watch},
    time::{Instant, sleep_until},
};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::{
    ServeArgs, Stdout, Ui, config_edit,
    details::DetailQueue,
    ended::{again, tell},
    front,
    gate::{Gate, Replace, Summarized, SummaryAsk},
    intake::{self, Added, IntakeAsk, Queue, StoreRequest, Target},
    local, logging,
    mcp::{access::Access, endpoint::Endpoint},
    poll::{Fetched, GithubApi, Poller, Priority, Progress, RefreshQueue, Refreshed},
    schedule::{DueTimes, Update, schedule, standing_request},
    sync::{Cause, Syncs},
    tui::standalone::{self, Edited, Until},
    tui::{self, Request, Shared, Sizes, SystemBrowser, Tui},
    watch::ConfigWatcher,
    work::{self, Job, Worker},
};

/// Why `serve` can't start without a config file, and how to get one.
fn missing_config(path: &Path) -> color_eyre::Report {
    let what = match std::fs::read_link(path) {
        Ok(target) => format!(
            "no config at {}: it links to {}, which doesn't exist",
            path.display(),
            target.display()
        ),
        Err(_) => format!("no config at {}", path.display()),
    };
    eyre!(what)
        .suggestion(
            "run `sanic-review serve` in the foreground of a terminal to write one in the config editor",
        )
        .suggestion("or `sanic-review setup`, which opens the same editor without starting serve")
        .suggestion("or pass `--config PATH` to use another file")
}

/// Whether a first run can open the config editor: it takes keys from
/// stdin and draws on stdout, so both are a terminal `serve` has the
/// foreground of.
fn can_edit(stdin_is_tty: bool, stdout: Stdout) -> bool {
    stdin_is_tty && stdout == Stdout::Foreground
}

/// A first run with no config: the config editor writes one, before
/// anything logs so nothing draws over it, and `serve` carries on with
/// what it wrote. Without a terminal, or when nothing's written, it fails
/// saying how to get one.
async fn first_run(path: &Path) -> Result<String> {
    if !can_edit(std::io::stdin().is_terminal(), Stdout::detect()) {
        return Err(missing_config(path));
    }
    // There's no config for an `api_url` yet. Without a token it still
    // edits; `serve` then fails on the token as it would anyway.
    let github = match Token::discover() {
        Ok(token) => Some(Arc::new(Client::new(DEFAULT_API_URL, token)?)),
        Err(_) => None,
    };
    let edited = {
        let path = path.to_owned();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            standalone::edit(
                &path,
                Arc::new(VcsResolver),
                github,
                runtime,
                Until::Written,
            )
        })
        .await
        .wrap_err("running the config editor")??
    };
    match (edited, Config::read_text(path)?) {
        (Edited::Written, Some(text)) => Ok(text),
        _ => Err(eyre!("no config written, so `serve` can't start"))
            .suggestion(
                "run `sanic-review serve` again, and save with Ctrl-S; it starts once saved",
            )
            .suggestion("or pass `--config PATH` to use another file"),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "it starts each of serve's tasks in turn; splitting it only scatters the wiring"
)]
pub async fn run(args: ServeArgs) -> Result<()> {
    let ui_kind = Ui::resolve(args.ui, Stdout::detect())?;
    // Absolute, because runs hand these paths to `git -C <mirror>` and to
    // `claude` running in a worktree, where relative ones would resolve
    // somewhere else.
    let data_dir = std::path::absolute(match args.data_dir {
        Some(dir) => dir,
        None => default_data_dir()?,
    })
    .wrap_err("resolving the data directory")?;
    let config_path = std::path::absolute(match args.config {
        Some(path) => path,
        None => default_config_path()?,
    })
    .wrap_err("resolving the config path")?;
    let config_text = match Config::read_text(&config_path)? {
        Some(text) => text,
        None => first_run(&config_path).await?,
    };
    // Before anything logs, so the TUI's log pane and file get it all.
    let logs = match ui_kind {
        Ui::Logs => {
            logging::init_stdout();
            None
        }
        Ui::Tui => {
            std::fs::create_dir_all(&data_dir)
                .wrap_err_with(|| format!("creating data directory {}", data_dir.display()))?;
            Some(logging::init_tui(&data_dir.join("serve.log"))?)
        }
    };
    let mut config = Config::parse_file(&config_text, &config_path, &VcsResolver)?;
    // The flag only switches the setting on; from here the config decides.
    // Only a config that turns it off is written, so one serve can't write,
    // say in the Nix store, still starts with the flag.
    if args.manual_reviews && !config.runner.manual_reviews {
        config_edit::set_manual_reviews_in_file(&config_path, true, &VcsResolver)?
            .map_err(|Unloadable(err)| err)?;
        config.runner.manual_reviews = true;
        info!(config = %config_path.display(), "--manual-reviews: turned `runner.manual_reviews` on");
    }
    let db_path = data_dir.join("state.db");
    let mut store = Store::open(&db_path)?;
    // The scheduler and worker share a second connection, so the poller
    // never waits on them.
    let run_store = Arc::new(Mutex::new(Store::open(&db_path)?));
    let github = Client::new(&config.github.api_url, Token::discover()?)?;
    let me = github
        .viewer_login()
        .await
        .wrap_err("identifying the GitHub user")?;
    info!(user = %me, config = %config_path.display(), "watching GitHub");
    store.set_viewer(&me)?;
    // Before any review it would let start.
    store.recheck(&me)?;
    store.set_ignore_authors(&config.github.ignore_authors)?;
    store.set_window_default(config.poll.updated_within_days)?;

    let mut watcher = ConfigWatcher::new(&config_path)?;
    let (updates, updates_rx) = mpsc::unbounded_channel();
    // Queued reviews whose heads are left to check for `.claude` changes.
    let (checks, checks_rx) = mpsc::unbounded_channel();
    let (runs, runs_rx) = mpsc::unbounded_channel();
    // Reviews started by hand, which skip any manual reviews hold.
    let (started, started_rx) = mpsc::unbounded_channel();
    resume_queued(
        &run_store,
        &config,
        &config.manual_reviews(),
        &config.skip_rules(),
        &me,
        &runs,
    )?;
    let worker = Arc::new(Worker::new(&data_dir, Arc::clone(&run_store), &config, &me));
    worker.trust_bases(&config)?;
    // What a run asks the poller for before it starts, and the review it
    // queues in its place if the PR moved on.
    let (summaries, summaries_rx) = mpsc::unbounded_channel();
    let (details, details_rx) = mpsc::unbounded_channel();
    let (replaces, replaces_rx) = mpsc::unbounded_channel();

    let (requests, requests_rx) = mpsc::unbounded_channel();
    let (refreshes, mut refreshes_rx) = mpsc::unbounded_channel();
    let (tracks, mut tracks_rx) = mpsc::unbounded_channel();
    let (intakes, mut intakes_rx) = mpsc::unbounded_channel();
    // What a preview hits that the poller must hear of.
    let (limits, mut limits_rx) = mpsc::unbounded_channel();
    let (front, interrupts) = front::front();
    let (due_tx, due) = watch::channel(DueTimes::new());
    let config = Arc::new(config);
    warn_of_exposed(&config);
    let mut live = Live::from_store(&config, &store)?;
    // Clones of the client share its record of the rate limits.
    live.syncs = Syncs::new(&config, github.budget().clone(), Arc::new(SystemClock));
    let live = Arc::new(live);
    worker.set_visibilities(Arc::new(github.clone()));
    // Before any run starts: it removes what a `serve` that was killed left.
    let asked = open_to_agents(&worker, &data_dir, &run_store, &github, &live.syncs).await;
    worker.set_gate(Gate {
        summaries,
        details: details.clone(),
        written: live.written.subscribe(),
        replace: replaces,
        waits: Arc::clone(&live.run_waits),
    });
    let control = Arc::new(DashboardControl {
        requests: requests.clone(),
        refreshes,
        details,
        tracks,
        intakes,
        github: github.clone(),
        previews: Semaphore::new(1),
        limits,
        runs: runs.clone(),
        skips: live.skips.subscribe(),
        manual: live.manual_reviews.subscribe(),
        store: Arc::clone(&run_store),
        started: started.clone(),
        data_dir: data_dir.clone(),
        config_path: config_path.clone(),
        worker: Arc::clone(&worker),
        live: Arc::clone(&live),
    });
    let group_store = Arc::clone(&run_store);
    let group_control = Arc::clone(&control);
    // Bound before the TUI starts, so it knows the address to open.
    let opener: Option<Arc<dyn tui::Opener>> = args
        .open
        .then(|| Arc::new(SystemBrowser) as Arc<dyn tui::Opener>);
    let web = bind_dashboard(
        live.dashboard(&me, &data_dir, &github, control, &due)?,
        args.port,
        opener,
    )
    .await?;
    let mut ui = match logs {
        Some(logs) => Some(Tui::start(
            &db_path,
            Shared {
                me: me.clone(),
                manual_reviews: live.manual_reviews.subscribe(),
                keys: live.keys.subscribe(),
                ignore_authors: live.ignore_authors.subscribe(),
                guessed_keys: crate::tui::guessed_keys(),
                logs,
                due,
                skips: live.skips.subscribe(),
                window: live.window.subscribe(),
                progress: live.progress.subscribe(),
                detailing: live.detailing.subscribe(),
                paused: live.paused.subscribe(),
                github: Arc::new(github.clone()),
                clock: Arc::new(SystemClock),
                requests,
                config_path: config_path.clone(),
                resolver: Arc::new(VcsResolver),
                data_dir: data_dir.clone(),
                runtime: tokio::runtime::Handle::current(),
                front,
                dashboard: web.url(),
                opener: Arc::new(SystemBrowser),
                syncs: live.syncs.clone(),
            },
        )?),
        None => None,
    };
    let quit = async {
        match &mut ui {
            Some(ui) => ui.closed().await,
            None => std::future::pending().await,
        }
    };

    let me_for_scheduler = me.clone();
    let local_copies = local::Follow {
        me: me.clone(),
        config: live.config.subscribe(),
        store: Arc::clone(&run_store),
        syncs: live.syncs.clone(),
        asks: Arc::new(sanic_runner::local::Programs::default()),
        clock: Arc::new(SystemClock),
        said: live.local.clone(),
    };
    worker.prepare_references();
    let preferred = Arc::clone(&live.preferred_authors.borrow().members);
    let mut poller = Poller::new(github, store, config, me).with_preferred_members(preferred);
    // Kept past the `select!`, so running reviews can wind down cleanly
    // rather than be dropped midway.
    let reviews = run_reviews(
        Arc::clone(&worker),
        Inputs {
            runs: runs_rx,
            started: started_rx,
            manual: live.manual_reviews.subscribe(),
            store: Arc::clone(&run_store),
            checks: checks.clone(),
        },
    );
    tokio::pin!(reviews);
    let result = tokio::select! {
        result = quit => {
            info!("shutting down");
            result
        }
        result = poll_forever(
            &mut poller, &mut watcher, &config_path, &updates,
            Asks {
                refreshes: &mut refreshes_rx,
                tracks: &mut tracks_rx,
                intakes: &mut intakes_rx,
                previews: &mut limits_rx,
                summaries: summaries_rx,
                details: details_rx,
                gating: Gating::default(),
            }, &worker, &live,
        ) => result,
        () = check_heads(checks_rx, Arc::clone(&worker), Arc::clone(&run_store), runs.clone()) => {
            Ok(())
        }
        result = schedule(
            updates_rx, Arc::clone(&run_store), runs.clone(), due_tx, live.skips.subscribe(),
            live.manual_reviews.subscribe(), me_for_scheduler,
        ) => result,
        () = handle_requests(requests_rx, replaces_rx, run_store, Arc::clone(&worker), Starter {
            manual: live.manual_reviews.subscribe(),
            start: started,
            checks,
            runs: runs.clone(),
            skips: live.skips.subscribe(),
        }) => Ok(()),
        () = &mut reviews => Ok(()),
        () = local::follow(local_copies) => Ok(()),
        () = handle_group_requests(group_control, group_store) => Ok(()),
        result = web.serve() => result,
        () = interrupts.quit() => {
            info!("shutting down");
            Ok(())
        }
    };
    // Restores the terminal before anything is printed, however `serve`
    // stopped: the TUI only gives it back by itself when you quit it.
    drop(ui);
    cancel_running(&worker, ui_kind == Ui::Tui).await;
    if let Some(asked) = asked {
        // Waited for, so its socket is gone before this is.
        asked.abort();
        let _ = asked.await;
    }
    result
}

/// Listens for what running agents ask for, and has `worker` let them.
/// `None` if this can't, or if another `serve` on the data dir does: reviews
/// go on without it.
pub(crate) async fn open_to_agents(
    worker: &Arc<Worker>,
    data_dir: &Path,
    store: &Arc<Mutex<Store>>,
    github: &Client,
    syncs: &Syncs,
) -> Option<tokio::task::JoinHandle<()>> {
    let program = sanic_runner::program::own();
    let opened = program.and_then(|program| Ok((program, Endpoint::open(data_dir)?)));
    let (program, endpoint) = match opened {
        Ok((program, Some(endpoint))) => (program, endpoint),
        Ok((_, None)) => {
            warn!(
                data_dir = %data_dir.display(),
                "another `serve` uses this data directory, so this one's agents can't ask for \
                 more repositories"
            );
            return None;
        }
        Err(err) => {
            warn!("agents can't ask for more repositories: {err:?}");
            return None;
        }
    };
    let crates_io = match CratesIo::new() {
        Ok(crates_io) => Some(crates_io),
        Err(err) => {
            warn!("agents can't read what PRs depend on: {err:?}");
            None
        }
    };
    let mut access = Access::new(
        data_dir,
        program,
        Arc::clone(store),
        Arc::new(SystemClock),
        Arc::new(github.clone()),
        {
            let syncs = syncs.clone();
            Box::new(move || syncs.held_back())
        },
    );
    if let Some(crates_io) = crates_io {
        access = access.with_packages(Packages::in_data_dir(data_dir, Arc::new(crates_io)));
    }
    let access = Arc::new(access);
    access.sweep().await;
    access.sweep_chats().await;
    {
        // The worker holds `access`, so not the other way around too.
        let worker = Arc::downgrade(worker);
        access.let_chats_ask(Box::new(move |profile| {
            let worker = worker
                .upgrade()
                .ok_or_else(|| eyre!("`serve` is stopping"))?;
            worker.run_settings(profile)
        }));
    }
    worker.set_access(Arc::clone(&access));
    Some(tokio::spawn(async move {
        tokio::join!(endpoint.serve(Arc::clone(&access)), access.tend_chats());
    }))
}

/// Binds the dashboard on `port`, then has `opener`, if any, open it
/// (`--open`). Bound means listening: a browser that connects before
/// `serve` starts accepting waits in the backlog rather than being refused.
async fn bind_dashboard(
    dashboard: Dashboard,
    port: u16,
    opener: Option<Arc<dyn tui::Opener>>,
) -> Result<sanic_web::Bound> {
    let web = dashboard.bind(port).await?;
    if let Some(opener) = opener {
        open_dashboard(opener, &web.url());
    }
    Ok(web)
}

/// Opens the dashboard at `url` on a detached thread, since a browser can
/// take a while to start, and a text browser named by `$BROWSER` runs until
/// you quit it: a blocking task would hold the runtime's shutdown until then.
/// Failing only logs, as the dashboard works without it.
fn open_dashboard(opener: Arc<dyn tui::Opener>, url: &str) {
    let spawned = std::thread::Builder::new().name("browser".into()).spawn({
        let url = url.to_owned();
        move || {
            if let Err(err) = opener.open(&url) {
                warn!(dashboard = %url, "--open: opening the dashboard failed: {err:?}");
            }
        }
    });
    if let Err(err) = spawned {
        warn!(dashboard = %url, "--open: opening the dashboard failed: {err:?}");
    }
}

/// How long running reviews get to stop before `serve` exits anyway.
pub(crate) const CANCEL_LIMIT: Duration = Duration::from_secs(10);

/// Stops running reviews on the way out: their agents are killed, their
/// worktrees removed, and their runs queued again for the next start. A
/// second Ctrl-C or SIGTERM exits without waiting; dropping the reviews then still
/// kills the agents.
async fn cancel_running(worker: &Worker, tell_terminal: bool) {
    let cancelled = worker.cancel_all();
    if cancelled.is_empty() {
        return;
    }
    let urls: Vec<String> = cancelled.iter().map(PrKey::url).collect();
    if tell_terminal {
        tell!("cancelling running reviews: {}", urls.join(" "));
    }
    info!(
        reviews = %urls.join(" "),
        "cancelling {} running review{}; they run again on the next start",
        urls.len(),
        plural(urls.len(), "", "s")
    );
    tokio::select! {
        stopped = worker.wait_idle(CANCEL_LIMIT) => {
            if !stopped {
                warn!("reviews didn't stop in {CANCEL_LIMIT:?}; exiting anyway");
            }
        }
        () = again() => warn!("exiting without waiting for reviews to stop"),
    }
}

/// What the scheduler and the TUI follow as it changes: config across
/// reloads, and the poller's progress.
struct Live {
    skips: watch::Sender<SkipRules>,
    /// `runner.manual_reviews` and the profiles that override it: queued
    /// reviews they hold wait until you start one. Sent only when it
    /// changes.
    manual_reviews: watch::Sender<ManualReviews>,
    /// `tui.keys`, for the TUI's text fields.
    keys: watch::Sender<Option<Keys>>,
    /// `dashboard.confirm_local_actions`, which the dashboard reads on each
    /// request. Sent only when it changes.
    confirm_local_actions: watch::Sender<bool>,
    /// `dashboard.slack_emoji`, which the dashboard reads on each request.
    /// Sent only when it changes.
    slack_emoji: watch::Sender<SlackEmoji>,
    /// `github.ignore_authors`, which the dashboard and the TUI read as they list
    /// your PRs. Sent only when it changes.
    ignore_authors: watch::Sender<Vec<String>>,
    /// `review_requests.preferred_authors`, with its teams' members as last
    /// fetched, by this process or one before it, which only the dashboard
    /// reads. Sent only when it changes.
    preferred_authors: watch::Sender<PreferredAuthors>,
    /// The recency window in force, in days, for the TUI.
    window: watch::Sender<Option<u32>>,
    /// The same, with where it comes from, for the dashboard.
    recency: watch::Sender<RecencyWindow>,
    /// The refresh batch under way; `None` when the queue is empty.
    progress: watch::Sender<Option<Progress>>,
    /// Until when a rate limit pauses polling, so the config editor's
    /// counts, sharing the token, wait too.
    paused: watch::Sender<Option<Instant>>,
    /// The config as last loaded, for what reads GitHub off the poller.
    config: watch::Sender<Arc<Config>>,
    /// Your teams as the last reconcile listed them, for the same.
    teams: watch::Sender<Arc<HashSet<TeamRef>>>,
    /// The PRs an asked summary or detail fetch is queued or under way
    /// for, which their pages say are refreshing.
    detailing: watch::Sender<HashSet<PrKey>>,
    /// Moves after each round of asked detail fetches and each request
    /// of the background drain, so what waits on one rereads the store.
    written: watch::Sender<u64>,
    /// What each run the gate holds waits for, by run id.
    run_waits: Arc<watch::Sender<HashMap<i64, RunWait>>>,
    /// Who's looking, and when the poller syncs.
    syncs: Syncs,
    /// How your local copies of your PRs compare, as last asked; only the
    /// dashboard reads it, never an agent.
    local: watch::Sender<Arc<Locals>>,
}

impl Live {
    /// As `serve` starts: with the window picked on the dashboard, if one
    /// is, and the preferred teams' members as last fetched, so the first
    /// page shows them.
    fn from_store(config: &Arc<Config>, store: &Store) -> Result<Self> {
        let live = Self::new(config, store.window_choice()?);
        match store.preferred_members() {
            Ok(members) => live.set_preferred_members(&Arc::new(members)),
            Err(err) => warn!(
                "reading the preferred teams' members as last fetched failed; they show once \
                 they're fetched again: {err:?}"
            ),
        }
        Ok(live)
    }

    /// With the window picked on the dashboard, if one is.
    fn new(config: &Arc<Config>, choice: Option<WindowChoice>) -> Self {
        let recency = RecencyWindow {
            configured: config.poll.updated_within_days,
            choice,
        };
        Self {
            skips: watch::Sender::new(config.skip_rules()),
            manual_reviews: watch::Sender::new(config.manual_reviews()),
            keys: watch::Sender::new(config.tui.keys),
            confirm_local_actions: watch::Sender::new(config.dashboard.confirm_local_actions),
            slack_emoji: watch::Sender::new(config.dashboard.slack_emoji.clone()),
            ignore_authors: watch::Sender::new(config.github.ignore_authors.clone()),
            preferred_authors: watch::Sender::new(config.preferred_authors()),
            window: watch::Sender::new(recency.days()),
            recency: watch::Sender::new(recency),
            progress: watch::Sender::new(None),
            paused: watch::Sender::new(None),
            config: watch::Sender::new(Arc::clone(config)),
            teams: watch::Sender::new(Arc::default()),
            detailing: watch::Sender::new(HashSet::new()),
            written: watch::Sender::new(0),
            run_waits: Arc::new(watch::Sender::new(HashMap::new())),
            syncs: Syncs::detached(config),
            local: watch::Sender::new(Arc::default()),
        }
    }

    /// Takes your teams as last listed. Only a change is sent.
    fn set_teams(&self, teams: &HashSet<TeamRef>) {
        self.teams.send_if_modified(|was| {
            let changed = **was != *teams;
            if changed {
                *was = Arc::new(teams.clone());
            }
            changed
        });
    }

    /// How long a rate limit still pauses polling, if one does.
    fn pause_left(&self) -> Option<Duration> {
        let until = (*self.paused.borrow())?;
        until
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    /// Makes the pause last at least `wait` more, never shorter.
    fn raise_pause(&self, wait: Duration) {
        let resume = Instant::now() + wait;
        self.paused.send_if_modified(|until| {
            let later = until.is_none_or(|until| until < resume);
            if later {
                *until = Some(resume);
            }
            later
        });
    }

    fn publish(&self, config: &Config) {
        self.syncs.set_intervals(config);
        self.skips.send_replace(config.skip_rules());
        let members = Arc::clone(&self.manual_reviews.borrow().members);
        let manual = config.manual_reviews().with_members(members);
        self.manual_reviews
            .send_if_modified(|was| std::mem::replace(was, manual.clone()) != manual);
        self.keys.send_replace(config.tui.keys);
        self.confirm_local_actions.send_if_modified(|was| {
            std::mem::replace(was, config.dashboard.confirm_local_actions)
                != config.dashboard.confirm_local_actions
        });
        self.slack_emoji.send_if_modified(|was| {
            let changed = *was != config.dashboard.slack_emoji;
            if changed {
                was.clone_from(&config.dashboard.slack_emoji);
            }
            changed
        });
        self.ignore_authors.send_if_modified(|was| {
            let changed = *was != config.github.ignore_authors;
            if changed {
                was.clone_from(&config.github.ignore_authors);
            }
            changed
        });
        self.preferred_authors.send_if_modified(|was| {
            let list = config.preferred_authors().list;
            let changed = was.list != list;
            was.list = list;
            changed
        });
        self.set_recency(|w| w.configured = config.poll.updated_within_days);
    }

    /// Takes the members of the teams `preferred_authors` names as last
    /// fetched.
    fn set_preferred_members(&self, members: &Arc<TeamMembers>) {
        self.preferred_authors.send_if_modified(|preferred| {
            let changed = preferred.members != *members;
            preferred.members = Arc::clone(members);
            changed
        });
    }

    /// Takes the teams' members as last fetched.
    fn set_members(&self, members: &Arc<TeamMembers>) {
        self.manual_reviews.send_if_modified(|manual| {
            let changed = manual.members != *members;
            manual.members = Arc::clone(members);
            changed
        });
    }

    /// Picks a recency window, or with `None` goes back to the config's.
    fn choose_window(&self, choice: Option<WindowChoice>) {
        self.set_recency(|w| w.choice = choice);
    }

    /// Only a change is sent: the poller reconciles on each one.
    fn set_recency(&self, change: impl FnOnce(&mut RecencyWindow)) {
        let modified = self.recency.send_if_modified(|w| {
            let before = *w;
            change(w);
            *w != before
        });
        if modified {
            self.window.send_replace(self.recency.borrow().days());
        }
    }

    /// The dashboard, on its own store connection, seeing what the TUI
    /// sees.
    fn dashboard(
        &self,
        me: &str,
        data_dir: &Path,
        github: &Client,
        control: Arc<DashboardControl>,
        due: &watch::Receiver<DueTimes>,
    ) -> Result<Dashboard> {
        Dashboard::new(sanic_web::Context {
            me: me.to_owned(),
            manual_reviews: self.manual_reviews.subscribe(),
            confirm_local_actions: self.confirm_local_actions.subscribe(),
            slack_emoji: self.slack_emoji.subscribe(),
            ignore_authors: self.ignore_authors.subscribe(),
            preferred_authors: self.preferred_authors.subscribe(),
            data_dir: data_dir.to_owned(),
            config_path: control.config_path.clone(),
            store: Store::open(&data_dir.join("state.db"))?,
            changes: Store::open_read_only(&data_dir.join("state.db"))?,
            // What `DashboardControl` answers pages from that isn't in the
            // store: what's being fetched, what runs wait on, and the
            // config the run settings and the mirrors read.
            watches: sanic_web::Watches::default()
                .with(&self.detailing.subscribe())
                .with(&self.run_waits.subscribe())
                .with(&Downloads::in_data_dir(data_dir).changes())
                .with(&self.config.subscribe()),
            github: github.clone(),
            control,
            sources: Arc::new(sanic_web::MirrorSources::new(
                Mirrors::in_data_dir(data_dir),
                self.config.subscribe(),
            )),
            due: due.clone(),
            skips: self.skips.subscribe(),
            window: self.recency.subscribe(),
            local: self.local.subscribe(),
            clock: Arc::new(SystemClock),
        })
    }
}

/// The dashboard starts reviews the way the TUI's `r` does, adds
/// `skip_titles` patterns the way its ignore editor does, switches manual
/// reviews the way its `m` does, and reads the run settings its chat
/// commands are built from.
struct DashboardControl {
    requests: mpsc::UnboundedSender<Request>,
    /// PRs to refresh from GitHub now, for the poller.
    refreshes: mpsc::UnboundedSender<PrKey>,
    /// PRs whose details to fetch first, for the poller.
    details: mpsc::UnboundedSender<PrKey>,
    /// PRs to fetch and pin now, for the poller, each with where to say
    /// what came of it.
    tracks: mpsc::UnboundedSender<Track>,
    /// Pasted batches to store, for the poller.
    intakes: mpsc::UnboundedSender<IntakeAsk>,
    /// A preview reads GitHub in the dashboard's request, with this.
    github: Client,
    /// One preview at a time, so tabs can't multiply GitHub traffic.
    previews: Semaphore,
    /// Rate limits and a rejected token a preview hit, for the poller.
    limits: mpsc::UnboundedSender<ApiError>,
    /// Where intake's queued reviews go, to be held or started.
    runs: mpsc::UnboundedSender<QueuedRun>,
    /// The skip rules and manual reviews as the config last loaded, which
    /// intake's queued reviews are decided under.
    skips: watch::Receiver<SkipRules>,
    manual: watch::Receiver<ManualReviews>,
    /// For regenerations, which start at once and return their run.
    store: Arc<Mutex<Store>>,
    /// Straight to the worker, past any manual reviews hold.
    started: mpsc::UnboundedSender<QueuedRun>,
    data_dir: PathBuf,
    /// Edited in place; the watcher reloads it.
    config_path: PathBuf,
    /// Holds the run settings as the config last loaded.
    worker: Arc<Worker>,
    /// Where a recency window picked on the dashboard is published.
    live: Arc<Live>,
}

impl sanic_web::Control for DashboardControl {
    fn review_now(&self, key: PrKey, shown: Shown) {
        // Only fails once `serve` is stopping.
        let _ = self.requests.send(Request::Rerun(key, shown));
    }

    fn review_when_checked(&self, key: PrKey) {
        // Only fails once `serve` is stopping.
        let _ = self.requests.send(Request::RerunWhenChecked(key));
    }

    fn refresh(&self, key: PrKey) {
        info!(url = %key.url(), "refreshing after a post");
        // Only fails once `serve` is stopping.
        let _ = self.refreshes.send(key);
    }

    fn details(&self, key: PrKey) {
        // Only fails once `serve` is stopping.
        let _ = self.details.send(key);
    }

    fn detailing(&self, key: &PrKey) -> bool {
        self.live.detailing.borrow().contains(key)
    }

    fn run_wait(&self, run: i64) -> Option<RunWait> {
        self.live.run_waits.borrow().get(&run).copied()
    }

    fn downloads(&self, run: i64) -> Option<Lines> {
        Downloads::in_data_dir(&self.data_dir).lines(run)
    }

    fn retry_download(&self, id: u64, attempt: u32) -> bool {
        Downloads::in_data_dir(&self.data_dir).retry(id, attempt)
    }

    fn track(&self, key: PrKey) -> Pin<Box<dyn Future<Output = Result<Tracked>> + Send + '_>> {
        Box::pin(self.track_by_url(key))
    }

    fn intake_preview(
        &self,
        keys: Vec<PrKey>,
    ) -> Pin<Box<dyn Future<Output = Result<Previewed>> + Send + '_>> {
        Box::pin(self.preview_batch(keys))
    }

    fn intake(
        &self,
        keys: Vec<PrKey>,
        label: LabelName,
        source: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<Intake>> + Send + '_>> {
        Box::pin(self.add_batch(keys, label, source))
    }

    fn add_skip_title(&self, pattern: &str, profile: Option<&str>) -> Result<bool> {
        config_edit::add_skip_title_to_file(&self.config_path, profile, pattern)
    }

    fn set_manual_reviews(&self, on: bool) -> Result<Result<bool, Unloadable>> {
        config_edit::set_manual_reviews_in_file(&self.config_path, on, &VcsResolver)
    }

    fn set_confirm_local_actions(&self, on: bool) -> Result<Result<bool, Unloadable>> {
        config_edit::set_confirm_local_actions_in_file(&self.config_path, on, &VcsResolver)
    }

    fn run_settings(&self, profile: &str) -> Result<RunSettings> {
        self.worker.run_settings(profile)
    }

    fn sync(&self, force: bool) -> SyncAsk {
        self.live.syncs.ask(force)
    }

    fn sync_status(&self) -> SyncStatus {
        self.live.syncs.status()
    }

    fn refreshing(&self) -> bool {
        self.live.syncs.refreshing()
    }

    fn presence(&self, tab: &str, seq: Option<u64>, visible: bool, idle: Duration) {
        self.live.syncs.report(tab, seq, visible, idle);
    }

    fn set_window(&self, choice: Option<WindowChoice>) -> Result<()> {
        // Stored first: the reconcile it prompts reads it from there.
        self.store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_window_choice(choice)?;
        self.live.choose_window(choice);
        Ok(())
    }

    fn regenerate(
        &self,
        run_id: i64,
        draft: Option<i64>,
        instruction: &str,
        shown: &Shown,
    ) -> Result<Result<i64, Refusal>> {
        if let Some(why) = self.lost(run_id)? {
            info!(source_run = run_id, "not regenerated: {why}");
            return Ok(Err(why));
        }
        regenerate(
            &self.store,
            &self.data_dir,
            &self.started,
            (run_id, draft),
            instruction,
            shown,
        )
    }

    fn cancel_run(&self, run: i64) -> Result<Cancelled> {
        cancel_run(&self.store, &self.worker, run)
    }
}

impl DashboardControl {
    /// Why run `source`'s session can't be resumed under its profile as it
    /// is now. A PR that has moved past it is left to that refusal, which
    /// says what to do instead.
    fn lost(&self, source: i64) -> Result<Option<Refusal>> {
        let current = {
            let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
            match store.session_run(source)? {
                Some(session) => {
                    let request = &session.run.request;
                    store
                        .review_request(&request.key)?
                        .is_some_and(|now| now.head_sha == request.head_sha)
                }
                None => false,
            }
        };
        if !current {
            return Ok(None);
        }
        Ok(self.worker.lost(source)?.map(Refusal::Lost))
    }
}

/// How long adding a PR by URL waits for its fetch and head check.
const TRACK_LIMIT: Duration = Duration::from_secs(90);
/// How long the lookup of the preferred teams' members can hold up the poll
/// loop, all teams together: the GitHub client itself never gives up.
const PREFERRED_LIMIT: Duration = Duration::from_secs(20);

impl DashboardControl {
    /// Has the poller fetch and pin `key`, then checks its head for
    /// `.claude` changes, so the card that follows knows what it holds
    /// for. Past [`TRACK_LIMIT`] a check still running carries on in the
    /// background, and the card waits for it.
    async fn track_by_url(&self, key: PrKey) -> Result<Tracked> {
        let deadline = Instant::now() + TRACK_LIMIT;
        let (reply, answer) = oneshot::channel();
        self.tracks
            .send((key.clone(), reply))
            .map_err(|_| eyre!("serve is stopping"))?;
        let fetched = tokio::time::timeout_at(deadline, answer)
            .await
            .map_err(|_| eyre!("GitHub didn't answer within {}s", TRACK_LIMIT.as_secs()))?
            .map_err(|_| eyre!("serve is stopping"))??;
        let stored = match fetched {
            Fetched::Stored(stored) => stored,
            Fetched::NotOpen => return Ok(Tracked::NotOpen),
            Fetched::NoProfile => return Ok(Tracked::NoProfile),
            Fetched::Full => return Ok(Tracked::Full),
            Fetched::RateLimited(wait) => return Ok(Tracked::RateLimited(wait)),
        };
        let snap = &stored.snapshot;
        // Your own PR is left alone by the hold.
        if !is_login(&snap.author, self.worker.me()) {
            let (base, head) = (snap.base_sha.clone(), snap.head_sha.clone());
            let checked = self
                .store
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .head_check(&key, &base, &head)
                .is_ok_and(|check| check == HeadCheck::Done);
            if !checked {
                let worker = Arc::clone(&self.worker);
                let span = info_span!("check_head", url = %key.url());
                let check = tokio::spawn(
                    async move { worker.check_head(&key, &base, &head).await }.instrument(span),
                );
                if tokio::time::timeout_at(deadline, check).await.is_err() {
                    info!("its head is still being checked; the card waits for it");
                }
            }
        }
        Ok(Tracked::Stored)
    }
}

impl DashboardControl {
    /// Asks the poller for `ask`'s answer within [`INTAKE_LIMIT`].
    async fn ask_intake<T>(
        &self,
        ask: impl FnOnce(oneshot::Sender<Result<T>>) -> IntakeAsk,
    ) -> Result<T> {
        let (reply, answer) = oneshot::channel();
        self.intakes
            .send(ask(reply))
            .map_err(|_| eyre!("serve is stopping"))?;
        tokio::time::timeout(INTAKE_LIMIT, answer)
            .await
            .map_err(|_| eyre!("GitHub didn't answer within {}s", INTAKE_LIMIT.as_secs()))?
            .map_err(|_| eyre!("serve is stopping"))?
    }

    async fn preview_batch(&self, keys: Vec<PrKey>) -> Result<Previewed> {
        let keys = intake::dedupe(keys, Clone::clone);
        if keys.len() > MAX_INTAKE_PRS {
            return Err(eyre!("{}", IntakeRefusal::TooManyPrs));
        }
        // Waits its turn inside the request's future, so a request that's
        // dropped leaves the line and stops reading.
        let _turn = self
            .previews
            .acquire()
            .await
            .map_err(|_| eyre!("serve is stopping"))?;
        let config = Arc::clone(&self.live.config.borrow());
        let teams = Arc::clone(&self.live.teams.borrow());
        let env = intake::Env {
            rules: self.skips.borrow().clone(),
            manual: self.manual.borrow().clone(),
        };
        let reader = intake::Reader {
            github: &self.github,
            store: &self.store,
            config: &config,
            teams: &teams,
            clock: &SystemClock,
            me: self.worker.me(),
            env: &env,
        };
        let preview = intake::preview(&reader, &keys, self.live.pause_left(), |err| {
            self.tell_poller(err);
        });
        tokio::time::timeout(INTAKE_LIMIT, preview)
            .await
            .map_err(|_| eyre!("GitHub didn't answer within {}s", INTAKE_LIMIT.as_secs()))?
    }

    /// Tells the poller what stopped a preview, which it must act on as if
    /// it had hit it: a rate limit pauses polling, a rejected token ends
    /// `serve`. The pause also holds the next preview at once.
    fn tell_poller(&self, err: &ApiError) {
        let told = match err {
            ApiError::RateLimited { retry_after } => {
                self.live.raise_pause(*retry_after);
                ApiError::RateLimited {
                    retry_after: *retry_after,
                }
            }
            ApiError::Unauthorized => ApiError::Unauthorized,
            ApiError::Other(_) => return,
        };
        // Only fails once `serve` is stopping.
        let _ = self.limits.send(told);
    }

    /// Has the poller fetch and store the batch and queue a review of each
    /// PR that needs one. See [`sanic_web::Control::intake`].
    async fn add_batch(
        &self,
        keys: Vec<PrKey>,
        label: LabelName,
        source: Option<String>,
    ) -> Result<Intake> {
        self.add_batch_to(keys, Target::Named(label), false, source)
            .await?
            .ok_or_else(|| eyre!("the group isn't open"))
    }

    /// [`DashboardControl::add_batch`] to a group by name or id, with the
    /// first PR's `stack` or not, as [`StoreRequest`] has them. `None`,
    /// with nothing written, if the group of that id isn't open.
    async fn add_batch_to(
        &self,
        keys: Vec<PrKey>,
        into: Target,
        stack: bool,
        source: Option<String>,
    ) -> Result<Option<Intake>> {
        let keys = match intake::bounded(keys) {
            Ok(bounded) => bounded,
            Err(refused) => return Ok(Some(Intake::Refused(refused))),
        };
        let request = StoreRequest {
            keys,
            into,
            stack,
            source,
            queue: Queue {
                store: Arc::clone(&self.store),
                runs: self.runs.clone(),
                skips: self.skips.clone(),
                manual: self.manual.clone(),
                me: self.worker.me().to_owned(),
            },
        };
        // The poller queues the reviews as part of the same ask, so a
        // timeout here doesn't leave a batch written and not queued.
        let done = match self
            .ask_intake(|reply| IntakeAsk::Store { request, reply })
            .await?
        {
            Added::Done(done) => done,
            Added::RateLimited(wait) => return Ok(Some(Intake::RateLimited(wait))),
            Added::Shut => return Ok(None),
        };
        info!(
            group = done.label,
            added = done.added,
            queued = done.queued,
            held = done.held,
            "intake"
        );
        Ok(Some(Intake::Done(done)))
    }
}

/// Cancels run `run`, stopping its agent if it's running.
pub(crate) fn cancel_run(store: &Mutex<Store>, worker: &Worker, run: i64) -> Result<Cancelled> {
    // Recorded first, so a run that finishes in between reads as finished
    // rather than being lost.
    // Held until the worker knows, so a run on its way back to the queue either is
    // there or is stopped before it gets there.
    let store = store.lock().unwrap_or_else(PoisonError::into_inner);
    let outcome = store.cancel_run(run)?;
    match &outcome {
        Cancelled::Queued { key } => info!(url = %key.url(), run, "a queued run was cancelled"),
        Cancelled::Running { key } => {
            info!(url = %key.url(), run, "cancelling a running review");
            if !worker.cancel(run) {
                warn!(url = %key.url(), run, "it was already finishing");
            }
        }
        Cancelled::Finished { status } => debug!(run, "not cancelled: it's {status}"),
        Cancelled::NoSuchRun => debug!(run, "not cancelled: no such run"),
    }
    Ok(outcome)
}

/// Queues a regeneration of run `source`, or of just `draft` of it, and
/// starts it, past any manual reviews hold, or says why not.
fn regenerate(
    store: &Mutex<Store>,
    data_dir: &Path,
    started: &mpsc::UnboundedSender<QueuedRun>,
    (source, draft): (i64, Option<i64>),
    instruction: &str,
    shown: &Shown,
) -> Result<Result<i64, Refusal>> {
    // Someone who has the path may not have put anything there yet.
    let in_use = |review| {
        sanic_runner::chat::worktree_path(data_dir, review).exists()
            || !matches!(Place::take(data_dir, review), Ok(Some(_)))
    };
    let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
    let session = store.session_run(source)?;
    if let Some(session) = session
        && !store.commit_was_shown(&session.run, shown)?
    {
        info!(source_run = source, "not regenerated: {}", Refusal::Unseen);
        return Ok(Err(Refusal::Unseen));
    }
    let queued = store.revise((source, draft), instruction, shown, in_use)?;
    drop(store);
    match queued {
        Regeneration::Queued(run) => {
            let id = run.id;
            info!(url = %run.request.key.url(), run = id, source_run = source, "regenerating a review");
            // Only fails once `serve` is stopping.
            let _ = started.send(*run);
            Ok(Ok(id))
        }
        Regeneration::Refused(why) => {
            info!(source_run = source, "not regenerated: {why}");
            Ok(Err(why))
        }
    }
}

/// Counts a refresh batch and says when to log progress: only for big
/// batches, every [`ProgressLog::EVERY`] PRs or [`ProgressLog::INTERVAL`].
struct ProgressLog {
    done: usize,
    logged_at: Instant,
}

struct Step {
    progress: Progress,
    log: bool,
}

impl ProgressLog {
    /// Smaller batches finish too soon to need progress lines.
    const BIG: usize = 20;
    const EVERY: usize = 25;
    const INTERVAL: Duration = Duration::from_secs(10);

    fn new(now: Instant) -> Self {
        Self {
            done: 0,
            logged_at: now,
        }
    }

    /// One more PR is about to be refreshed, with `remaining` after it.
    fn step(&mut self, remaining: usize, now: Instant) -> Step {
        let progress = Progress {
            done: self.done,
            total: self.done + remaining + 1,
        };
        self.done += 1;
        let due = self.done.is_multiple_of(Self::EVERY) || now >= self.logged_at + Self::INTERVAL;
        let log = progress.total >= Self::BIG && progress.done > 0 && due;
        if log {
            self.logged_at = now;
        }
        Step { progress, log }
    }
}

/// Puts the runs a previous process left running back in the queue,
/// superseding those of PRs `skips` leaves unlisted, whose author `config`
/// no longer lists, that are stale for `me`, or that `manual` only lists, and
/// sends them to `runs`, which holds those `manual` holds. The
/// worker takes them from the store in the queue's order; the send is what
/// tells it they're there, and what logs each held one.
fn resume_queued(
    store: &Mutex<Store>,
    config: &Config,
    manual: &ManualReviews,
    skips: &SkipRules,
    me: &str,
    runs: &mpsc::UnboundedSender<QueuedRun>,
) -> Result<()> {
    let recovered = {
        let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
        store.recover_runs()?;
        work::supersede_unlisted(&mut store, skips, None);
        // One whose team's members `manual` doesn't have yet is left to the
        // first extras.
        crate::poll::unlist_authors(&mut store, config, me, manual)?;
        work::supersede_stale(&mut store, me, None);
        work::supersede_listed(&mut store, manual, None);
        store.queued_reviews()?
    };
    let held = {
        let store = store.lock().unwrap_or_else(PoisonError::into_inner);
        recovered
            .iter()
            .filter(|run| held_why(manual, &store, run).is_some())
            .count()
    };
    if held > 0 {
        info!(
            runs = held,
            "queued runs held: manual reviews, or a `.claude` hold"
        );
    }
    if recovered.len() > held {
        info!(runs = recovered.len() - held, "resuming queued runs");
    }
    for run in recovered {
        let _ = runs.send(run);
    }
    Ok(())
}

/// How often `serve` looks for `sanic-review review` requests.
const START_POLL: Duration = Duration::from_secs(2);

/// Where reviews started by hand go: straight to the worker, past any
/// manual reviews hold.
struct Starter {
    /// Manual reviews as the config last loaded: while they hold a PR's
    /// profile, its held review is the one to start.
    manual: watch::Receiver<ManualReviews>,
    start: mpsc::UnboundedSender<QueuedRun>,
    /// Where a review whose head isn't checked for `.claude` yet goes to
    /// be.
    checks: mpsc::UnboundedSender<QueuedRun>,
    /// Where an automatic review queued in a moved run's place goes, to be
    /// held or started, and the skip rules it's queued under.
    runs: mpsc::UnboundedSender<QueuedRun>,
    skips: watch::Receiver<SkipRules>,
}

/// Carries out what the TUI and `sanic-review review` ask for, and queues
/// the reviews runs the gate superseded ask for in their place. Never
/// returns.
async fn handle_requests(
    mut requests: mpsc::UnboundedReceiver<Request>,
    mut replaces: mpsc::UnboundedReceiver<Replace>,
    store: Arc<Mutex<Store>>,
    worker: Arc<Worker>,
    starter: Starter,
) {
    // Open while the TUI or the dashboard can still send; `review`
    // requests come either way.
    let mut open = true;
    let mut poll = tokio::time::interval(START_POLL);
    loop {
        tokio::select! {
            request = requests.recv(), if open => match request {
                Some(Request::Rerun(key, shown)) => {
                    review_now(&key, None, Start::Past(&shown), &store, &starter);
                }
                Some(Request::RerunWhenChecked(key)) => {
                    review_now(&key, None, Start::WhenChecked, &store, &starter);
                }
                Some(Request::Archive { key, archived }) => {
                    archive(&key, archived, &store, worker.me(), worker.data_dir());
                }
                Some(Request::MoveRun { run, up }) => move_run(run, up, &store),
                Some(Request::Cancel(run)) => {
                    if let Err(err) = cancel_run(&store, &worker, run) {
                        warn!(run, "cancelling failed: {err:?}");
                    }
                }
                Some(Request::ClearStale) => {
                    let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
                    work::supersede_stale(&mut store, worker.me(), None);
                }
                Some(Request::SaveLayout(sizes)) => save_layout(sizes, &store),
                None => open = false,
            },
            Some(replace) = replaces.recv() => {
                replace_moved(replace, &store, &starter, worker.me());
            }
            _ = poll.tick() => {
                send_rechecks(&store, &starter.runs);
                let taken = store
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take_start_requests();
                match taken {
                    Ok(requests) => {
                        for (key, effort, shown) in requests {
                            review_now(&key, effort, Start::Past(&shown), &store, &starter);
                        }
                    }
                    Err(err) => warn!("reading `sanic-review review` requests failed: {err:?}"),
                }
            }
        }
    }
}

/// Carries out what `sanic-review labels add` asks of `serve` for someone
/// else's PR: adds it to a group through intake, the same path a paste
/// and the index's "+ group" take, and answers with what came of it.
/// Each request taken is carried out at once, beside the others, so each
/// answers within its own intake's limit, which the command waits out.
/// Never returns.
async fn handle_group_requests(control: Arc<DashboardControl>, store: Arc<Mutex<Store>>) {
    let mut poll = tokio::time::interval(START_POLL);
    loop {
        poll.tick().await;
        let taken = store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_group_requests();
        let requests = match taken {
            Ok(requests) => requests,
            Err(err) => {
                warn!("reading `sanic-review labels add` requests failed: {err:?}");
                continue;
            }
        };
        for request in requests {
            tokio::spawn(answer_group_request(
                Arc::clone(&control),
                Arc::clone(&store),
                request,
            ));
        }
    }
}

/// Carries out one taken `request` and writes its answer.
async fn answer_group_request(
    control: Arc<DashboardControl>,
    store: Arc<Mutex<Store>>,
    request: GroupRequest,
) {
    let url = request.key.url();
    let (added, answer) = match group_add(&control, &request).await {
        Ok(answered) => answered,
        Err(err) => {
            warn!(url = %url, "adding to a group for `sanic-review labels` failed: {err:?}");
            (false, format!("adding {url} failed: {err}"))
        }
    };
    info!(url = %url, added, "answered `sanic-review labels add`");
    let answered = store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .answer_group_request(request.id, added, &answer);
    if let Err(err) = answered {
        warn!(url = %url, "answering `sanic-review labels add` failed: {err:?}");
    }
}

/// Adds `request`'s PR, and the rest of its GitHub stack the store tracks
/// of its kind, but for members in groups of their own, to its group
/// through intake, as the index's "+ group" does. Returns whether the PR is
/// in the group now, and what came of it.
async fn group_add(control: &DashboardControl, request: &GroupRequest) -> Result<(bool, String)> {
    let key = &request.key;
    let name = match LabelName::parse(&request.label) {
        Ok(name) => name,
        Err(why) => return Ok((false, why.to_string())),
    };
    let me = control.worker.me();
    let (keys, mut left, tracked) = {
        let store = control.store.lock().unwrap_or_else(PoisonError::into_inner);
        match store.pr_summary(key)? {
            Some(pr) => {
                let kind = LabelKind::of(&pr.author, me);
                if let Some(label) = store.label_named(&name)?.filter(|l| l.kind != kind) {
                    return Ok((false, other_kind_words(key, &label.name, label.kind)));
                }
                let stack = store.stack_to_add(key, &name, kind, me)?;
                let mut keys = vec![key.clone()];
                keys.extend(stack.add.into_iter().take(MAX_INTAKE_PRS - 1));
                (keys, stack.left, true)
            }
            // Intake reads it from GitHub, and decides its kind there. Only
            // then is its stack known, which intake brings.
            None => (vec![key.clone()], Vec::new(), false),
        }
    };
    let added = control
        .add_batch_to(keys, Target::Named(name.clone()), !tracked, None)
        .await?
        .ok_or_else(|| eyre!("the group isn't open"))?;
    let mut done = match added {
        Intake::Done(done) => done,
        Intake::RateLimited(wait) => {
            return Ok((
                false,
                format!(
                    "GitHub rate limits the token: nothing was added; try again in {}s",
                    wait.as_secs()
                ),
            ));
        }
        Intake::Refused(why) => return Ok((false, why.to_string())),
    };
    let mut missed = None;
    if !tracked {
        let stack = rest_of_stack(control, &done, key)?;
        left = stack.left;
        if !stack.add.is_empty() {
            (done, missed) = add_rest(control, done, key, stack.add).await;
        }
    }
    let label = done.label;
    let shown = control
        .store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .label(label)?
        .map_or_else(|| name.to_string(), |label| label.name);
    let (added, mut words) = added_words(&done, key, &shown, &left);
    if let Some(why) = missed {
        words = format!("{words} The rest of its stack wasn't added: {why}.");
    }
    Ok((added, words))
}

/// What's left of the stack of `key` once intake has read and added it as
/// `done` says: the members to read from GitHub before they can join its
/// group, and those that stay in another. None if it didn't join.
fn rest_of_stack(control: &DashboardControl, done: &Intaken, key: &PrKey) -> Result<StackToAdd> {
    let me = control.worker.me();
    let joined = done
        .outcomes
        .iter()
        .any(|(k, outcome)| k == key && outcome.labelled());
    let store = control.store.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(pr) = store.pr_summary(key)?.filter(|_| joined) else {
        return Ok(StackToAdd::default());
    };
    let mut stack = store.rest_of_stack(key, LabelKind::of(&pr.author, me), me)?;
    stack.add.truncate(MAX_INTAKE_PRS - 1);
    // Those the store answered for joined with it.
    stack
        .add
        .retain(|sibling| !done.outcomes.iter().any(|(k, _)| k == sibling));
    Ok(stack)
}

/// Adds `rest`, of the stack of `key`, to the group that `done` just added
/// `key` to, by its id: it may be renamed or ungrouped meanwhile. `key` is
/// in it whatever comes of this, so a failure is only said.
async fn add_rest(
    control: &DashboardControl,
    done: Intaken,
    key: &PrKey,
    rest: Vec<PrKey>,
) -> (Intaken, Option<String>) {
    let into = Target::Open(done.label);
    let why = match control.add_batch_to(rest, into, false, None).await {
        Ok(Some(Intake::Done(more))) => return (done.then(more), None),
        Ok(None) => "the group is no longer open".into(),
        Ok(Some(Intake::RateLimited(wait))) => format!(
            "GitHub rate limits the token; try again in {}s",
            wait.as_secs()
        ),
        Ok(Some(Intake::Refused(why))) => why.to_string(),
        Err(err) => {
            warn!(url = %key.url(), "adding the rest of the PR's stack to its group failed: {err:?}");
            err.to_string()
        }
    };
    (done, Some(why))
}

fn archive(key: &PrKey, archived: bool, store: &Mutex<Store>, me: &str, data_dir: &Path) {
    let set = store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .set_archived(key, archived, me);
    let url = key.url();
    if archived
        && matches!(set, Ok(true))
        && let Err(err) = sanic_web::prune_pr(data_dir, key)
    {
        warn!(url = %url, "pruning what the dashboard kept for the PR failed: {err:?}");
    }
    match set {
        Ok(true) if archived => info!(url = %url, "archived"),
        Ok(true) => info!(url = %url, "unarchived"),
        Ok(false) => warn!(url = %url, "not archived: the PR isn't tracked"),
        Err(err) => warn!(url = %url, "archiving failed: {err:?}"),
    }
}

/// Moves a queued run one place, as the dashboard's buttons do.
fn move_run(run: i64, up: bool, store: &Mutex<Store>) {
    let dir = if up { Direction::Up } else { Direction::Down };
    let moved = store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .move_run(run, dir);
    match moved {
        Ok(Moved::Moved { key, from, to }) => {
            info!(url = %key.url(), run, from, to, "a queued run was moved");
        }
        Ok(Moved::AlreadyThere { .. }) => {}
        Ok(Moved::NotQueued { status }) => debug!(run, "not moved: it's {status}"),
        Ok(Moved::NoSuchRun) => debug!(run, "not moved: no such run"),
        Err(err) => warn!(run, "moving the run failed: {err:?}"),
    }
}

fn save_layout(sizes: Sizes, store: &Mutex<Store>) {
    let store = store.lock().unwrap_or_else(PoisonError::into_inner);
    if let Err(err) = tui::save_layout(&store, sizes) {
        warn!("{err:?}");
    }
}

/// How a review is started by hand.
#[derive(Debug, Clone, Copy)]
enum Start<'a> {
    /// Past the `.claude` warning, which showed you this.
    Past(&'a Shown),
    /// As Review all left does, which shows no warning: also flagged to start
    /// once its head's `.claude` check finds nothing.
    WhenChecked,
}

/// Starts a review of `key` now: its queued review if manual reviews hold
/// the profile that was queued under, or its PR has a `.claude` hold;
/// otherwise a review of its current head is queued, as the scheduler
/// would, so a head that already has a queued, running or succeeded
/// review is left alone. See [`resumed_request`] for which kind. Given an
/// `effort`, the review runs at that rather than its profile's, as does a
/// queued one that isn't held.
///
/// Whatever the `.claude` hold has that `how` says you weren't shown keeps it
/// queued and held: the card that asked was drawn before that.
fn review_now(
    key: &PrKey,
    effort: Option<Effort>,
    how: Start<'_>,
    store: &Mutex<Store>,
    starter: &Starter,
) {
    let _span = info_span!("review_now", url = %key.url()).entered();
    let mut queued_at = None;
    // Held throughout, so what's decided is of the hold as it is.
    let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
    let manual = starter.manual.borrow().clone();
    let queued = store
        .queued_review(key)
        .and_then(|run| match (run, effort) {
            (Some(mut run), Some(effort)) => {
                if store.set_effort(run.id, effort)? {
                    run.effort = Some(effort);
                    queued_at = Some(effort);
                }
                Ok(Some(run))
            }
            (run, _) => Ok(run),
        });
    // Marked, so a stale sweep doesn't drop it while it waits for a slot,
    // and so it stays yours if its PR changes profile meanwhile. One that
    // nothing holds waits its turn.
    let held = queued.and_then(|queued| match queued {
        Some(run) => {
            let held = held_why(&manual, &store, &run).is_some();
            Ok((store.mark_by_hand(run.id)? && held).then_some(run))
        }
        None => Ok(None),
    });
    let run = held
        .and_then(|held| match held {
            Some(run) => Ok(Some(run)),
            None => store.review_request(key).and_then(|req| match req {
                Some(req) => {
                    let req = resumed_request(&store, req)?;
                    store.queue_review_by_hand(&req, effort)
                }
                None => Ok(None),
            }),
        })
        .and_then(|run| {
            if let (Some(run), Start::WhenChecked) = (&run, how) {
                store.mark_start_after_check(run.id)?;
            }
            Ok(run)
        });
    let nothing = Shown::default();
    let shown = match how {
        Start::Past(shown) => shown,
        Start::WhenChecked => &nothing,
    };
    match run {
        // You can't have seen what it holds for yet. A failed check can
        // be started past, under its warning.
        Ok(Some(run))
            if store
                .head_check(key, &run.request.base_sha, &run.request.head_sha)
                .is_ok_and(|check| check == HeadCheck::Pending) =>
        {
            info!(
                head = %run.request.head_sha,
                "not started yet: its head is still being checked for `.claude` changes; \
                 start it again once that's done"
            );
            let _ = starter.checks.send(run);
        }
        // Fails closed: a hold that can't be read keeps the run held.
        Ok(Some(run)) => match store.start_past(&run, shown) {
            Ok(true) => {
                info!(
                    head = %run.request.head_sha,
                    effort = run.effort.map_or("the profile's", Effort::name),
                    "review started by hand"
                );
                let _ = starter.start.send(run);
            }
            Ok(false) => info!(
                head = %run.request.head_sha,
                "not started: its `.claude` check failed or found something you hadn't been \
                 shown, so it stays held; start it from its own Review now card"
            ),
            Err(err) => warn!(url = %key.url(), "starting the review failed: {err:?}"),
        },
        Ok(None) => match (effort, queued_at) {
            (_, Some(effort)) => info!(
                effort = effort.name(),
                "not started now: its queued review waits for a slot, and will run at this effort"
            ),
            (Some(effort), None) => warn!(
                url = %key.url(),
                effort = effort.name(),
                "not started, so the effort wasn't applied: the PR isn't tracked, or its head \
                 already has a running or finished review"
            ),
            (None, None) => info!(
                "not started: the PR isn't tracked, or its head already has a queued, \
                 running or finished review"
            ),
        },
        Err(err) => warn!(url = %key.url(), "starting the review failed: {err:?}"),
    }
}

/// Queues the review a run the gate superseded asks for in its place.
/// One for a run started by hand goes through [`review_now`] as Review
/// all left's does: past the manual reviews hold you released, but
/// started only once the new head's `.claude` check finds nothing. One for
/// an automatic run goes through the scheduler's `queue_request`, as
/// intake queues one, under every skip and hold.
fn replace_moved(replace: Replace, store: &Mutex<Store>, starter: &Starter, me: &str) {
    match replace {
        Replace::ByHand { key, effort } => {
            review_now(&key, effort, Start::WhenChecked, store, starter);
        }
        Replace::Automatic(key) => {
            let _span = info_span!("replace", url = %key.url()).entered();
            let request = {
                let store = store.lock().unwrap_or_else(PoisonError::into_inner);
                store
                    .review_request(&key)
                    .and_then(|req| req.map(|req| resumed_request(&store, req)).transpose())
            };
            match request {
                Ok(Some(request)) => {
                    crate::schedule::queue_request(
                        request,
                        store,
                        &starter.runs,
                        &starter.skips,
                        &starter.manual,
                        me,
                    );
                }
                Ok(None) => {}
                Err(err) => {
                    warn!(url = %key.url(), "queueing a review of the new head failed: {err:?}");
                }
            }
        }
    }
}

/// `req`, a full review of the PR's head, or when the PR's latest run
/// succeeded on an older head a push from that head instead, so it resumes
/// that review's session if it can, as a push's review does. A run dropped
/// (`superseded`) never finished, so it says nothing of what to resume and
/// is passed over. A review started by hand, one intake queues and one the
/// scheduler queues again after a drop are built this way.
pub(crate) fn resumed_request(store: &Store, req: ReviewRequest) -> Result<ReviewRequest> {
    let latest = store
        .review_runs(&req.key)?
        .into_iter()
        .find(|run| run.status != "superseded");
    Ok(match latest {
        Some(run) if run.status == "succeeded" && run.head_sha != req.head_sha => ReviewRequest {
            trigger: ReviewTrigger::Push {
                from_sha: run.head_sha,
            },
            ..req
        },
        _ => req,
    })
}

/// What [`run_reviews`] takes runs from.
struct Inputs {
    /// Queued by the scheduler, or left queued before `serve` started.
    runs: mpsc::UnboundedReceiver<QueuedRun>,
    /// Started by hand, past any hold.
    started: mpsc::UnboundedReceiver<QueuedRun>,
    /// Manual reviews as the config last loaded.
    manual: watch::Receiver<ManualReviews>,
    /// Where the held reviews are, when manual reviews are turned off.
    store: Arc<Mutex<Store>>,
    /// Where an automatic review whose head isn't checked for `.claude`
    /// yet goes to be.
    checks: mpsc::UnboundedSender<QueuedRun>,
}

/// Runs queued reviews. Those from `runs` that manual reviews hold are
/// only logged and stay queued in the store, and of those just the ones
/// started by hand run.
async fn run_reviews(worker: Arc<Worker>, inputs: Inputs) {
    let (jobs, jobs_rx) = mpsc::unbounded_channel();
    tokio::join!(hold(inputs, jobs), worker.work(jobs_rx));
}

const START_ONE: &str = "start one with `r` in the TUI, Review now on the dashboard or \
                         `sanic-review review <PR url>`";

/// Says what manual reviews hold, if anything.
fn log_holding(manual: &ManualReviews) {
    if manual.runner {
        info!("manual reviews are on: reviews are queued and held; {START_ONE}");
        return;
    }
    let profiles: Vec<&str> = manual.holding_profiles().collect();
    if !profiles.is_empty() {
        info!(
            "manual reviews are on for profiles {}: their reviews are queued and held; \
             {START_ONE}",
            profiles.join(", ")
        );
    }
}

/// Hands runs to the worker as `jobs`, holding automatic ones of profiles
/// manual reviews hold. A switch that stops holding a profile starts its
/// held reviews, which the worker runs `runner.max_concurrent` at a time;
/// one that starts holding it holds what's queued from then on, and the
/// worker holds those that were waiting their turn. Returns once its
/// inputs close.
async fn hold(inputs: Inputs, jobs: mpsc::UnboundedSender<Job>) {
    let Inputs {
        mut runs,
        mut started,
        mut manual,
        store,
        checks,
    } = inputs;
    let mut holding = manual.borrow_and_update().clone();
    log_holding(&holding);
    // Only fails once the worker has stopped, which ends `serve` anyway.
    let send = |run, automatic| {
        let _ = jobs.send(Job { run, automatic });
    };
    loop {
        // A switch first, so runs after it are handled as it says.
        tokio::select! {
            biased;
            Ok(()) = manual.changed() => {
                let now = manual.borrow_and_update().clone();
                if holding.lists_any_new(&now) {
                    let mut store = store.lock().unwrap_or_else(PoisonError::into_inner);
                    work::supersede_listed(&mut store, &now, Some(&holding));
                }
                if holding.releases_any(&now) {
                    let released = |run: &QueuedRun| {
                        holding.releases(&now, &run.request.profile, &run.request.author)
                    };
                    for run in held_reviews(&store, released) {
                        send(run, true);
                    }
                }
                if now.badge() != holding.badge() {
                    log_holding(&now);
                }
                holding = now;
            }
            Some(run) = runs.recv() => {
                let (why, unchecked, after_check) = {
                    let store = store.lock().unwrap_or_else(PoisonError::into_inner);
                    let req = &run.request;
                    let check = store.head_check(&req.key, &req.base_sha, &req.head_sha);
                    let why = held_why(&holding, &store, &run);
                    // One you started goes first, held otherwise or not.
                    let after_check = match store.released_by_check(&run) {
                        Ok(Release::AfterCheck) => why.is_some(),
                        Ok(release) => release == Release::Started,
                        Err(err) => {
                            warn!(url = %req.key.url(), "reading its hold failed: {err:?}");
                            false
                        }
                    };
                    (why, !check.is_ok_and(|c| c == HeadCheck::Done), after_check)
                };
                if after_check {
                    info!(
                        url = %run.request.key.url(),
                        run = run.id,
                        head = %run.request.head_sha,
                        "started after its `.claude` check found nothing new, as you asked"
                    );
                    send(run, false);
                    continue;
                }
                // Checked only once a review of it is queued, so PRs that
                // only involve you cost nothing.
                if unchecked {
                    let _ = checks.send(run.clone());
                }
                if let Some(why) = why {
                    info!(
                        url = %run.request.key.url(),
                        run = run.id,
                        head = %run.request.head_sha,
                        profile = %run.request.profile,
                        "review held: {why}"
                    );
                } else {
                    if holding.holds_profile(&run.request.profile) {
                        info!(
                            url = %run.request.key.url(),
                            run = run.id,
                            author = %run.request.author,
                            "review not held: `auto_review_authors` lets its author through"
                        );
                    }
                    send(run, true);
                }
            }
            Some(run) = started.recv() => send(run, false),
            else => return,
        }
    }
}

/// Hands the queued reviews that have to be checked again to `runs`, as if they
/// were just queued: the hold sends them on to the checker.
fn send_rechecks(store: &Mutex<Store>, runs: &mpsc::UnboundedSender<QueuedRun>) {
    let taken = store
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take_rechecks();
    match taken {
        Ok(taken) => {
            for run in taken {
                info!(url = %run.request.key.url(), run = run.id, "checking it for `.claude` again");
                let _ = runs.send(run);
            }
        }
        Err(err) => warn!("reading which reviews to check again failed: {err:?}"),
    }
}

/// Why an automatic `run` is held, if it is: `manual` holds its profile
/// and author, or a `.claude` hold does. Held if the store can't say.
pub(crate) fn held_why(
    manual: &ManualReviews,
    store: &Store,
    run: &QueuedRun,
) -> Option<&'static str> {
    if manual.holds(&run.request.profile, &run.request.author) {
        return Some("manual reviews are on");
    }
    match store.claude_holds_run(
        &run.request.key,
        &run.request.base_sha,
        &run.request.head_sha,
    ) {
        Ok(why) => why,
        Err(err) => {
            warn!(
                url = %run.request.key.url(),
                "checking for a `.claude` hold failed, so holding the review: {err:?}"
            );
            Some("checking for a `.claude` hold failed")
        }
    }
}

/// The reviews manual reviews held that `released` picks, now that they
/// no longer hold them, less those a `.claude` hold still keeps.
fn held_reviews(store: &Mutex<Store>, released: impl Fn(&QueuedRun) -> bool) -> Vec<QueuedRun> {
    let store = store.lock().unwrap_or_else(PoisonError::into_inner);
    match store.queued_reviews() {
        Ok(mut held) => {
            // Those a `.claude` hold keeps would only nudge the worker.
            held.retain(|run| {
                released(run)
                    && store
                        .claude_holds_run(
                            &run.request.key,
                            &run.request.base_sha,
                            &run.request.head_sha,
                        )
                        .is_ok_and(|why| why.is_none())
            });
            if !held.is_empty() {
                info!(
                    reviews = held.len(),
                    "manual reviews no longer hold them: starting the held reviews"
                );
            }
            held
        }
        Err(err) => {
            warn!("reading the held reviews failed; they start when serve next does: {err:?}");
            Vec::new()
        }
    }
}

/// A PR to fetch and pin now, and where to say what came of it.
type Track = (PrKey, oneshot::Sender<Result<Fetched>>);

/// What the dashboard asks the poller for, each served ahead of the queue.
struct Asks<'a> {
    /// PRs to refresh now, after a post.
    refreshes: &'a mut mpsc::UnboundedReceiver<PrKey>,
    /// PRs to add by URL.
    tracks: &'a mut mpsc::UnboundedReceiver<Track>,
    /// Batches of pasted PRs to store.
    intakes: &'a mut mpsc::UnboundedReceiver<IntakeAsk>,
    /// Rate limits and a rejected token the dashboard's previews hit.
    previews: &'a mut mpsc::UnboundedReceiver<ApiError>,
    /// PRs a run asks a summary of before it starts.
    summaries: mpsc::UnboundedReceiver<SummaryAsk>,
    /// PRs whose comment bodies a page or a run asks for.
    details: mpsc::UnboundedReceiver<PrKey>,
    /// What's owed on those two.
    gating: Gating,
}

/// The poller's asked work beyond its summary queue: who waits on an
/// asked summary, and the detail queue.
#[derive(Default)]
struct Gating {
    waiting: HashMap<PrKey, Vec<oneshot::Sender<Summarized>>>,
    details: DetailQueue,
    /// Asked details waiting for the summary asked first, each with the
    /// attempt cursor of its ask.
    after_summary: HashMap<PrKey, i64>,
    /// When GitHub last answered for each PR's summary, within
    /// `poll.min_refresh_secs`.
    summarized_at: HashMap<PrKey, Instant>,
}

impl Gating {
    /// Publishes the PRs asked for, if they changed.
    fn publish(&self, live: &Live) {
        let keys: HashSet<PrKey> = self
            .waiting
            .keys()
            .chain(self.details.keys())
            .chain(self.after_summary.keys())
            .cloned()
            .collect();
        live.detailing.send_if_modified(|held| {
            let changed = *held != keys;
            if changed {
                *held = keys;
            }
            changed
        });
    }

    /// Queues an asked summary of `key`, first, and who waits for it.
    fn summary(&mut self, (key, reply): SummaryAsk, pending: &mut RefreshQueue) {
        pending.push(key.clone(), Priority::Asked);
        self.waiting.entry(key).or_default().push(reply);
    }

    /// Queues a refresh of `key`, first, as [`Control::refresh`] asks after
    /// a post, and its details after it, counting attempts from now, so
    /// the comments the post answered show at once rather than whenever
    /// the drain gets to them.
    ///
    /// [`Control::refresh`]: sanic_web::Control::refresh
    fn refresh<G: GithubApi>(
        &mut self,
        poller: &Poller<G>,
        key: PrKey,
        pending: &mut RefreshQueue,
    ) {
        let cursor = attempt_cursor(poller, &key);
        pending.push(key.clone(), Priority::Asked);
        self.after_summary.entry(key).or_insert(cursor);
    }

    /// Asks for the details of `key`, whose summary was just fetched and
    /// stored outside the refresh queue (a PR added by URL or in a pasted
    /// batch), counting attempts from now. The summary starts `key`'s
    /// `poll.min_refresh_secs` as any answered one does.
    fn fetched<G: GithubApi>(&mut self, poller: &Poller<G>, key: PrKey) {
        let cursor = attempt_cursor(poller, &key);
        let now = Instant::now();
        let fresh = poller.config().poll.min_refresh_interval;
        self.summarized_at
            .retain(|_, at| now.saturating_duration_since(*at) < fresh);
        self.summarized_at.insert(key.clone(), now);
        self.details.ask(key, cursor, now);
    }

    /// Asks for `key`'s details, counting attempts from now: first a
    /// summary of it, unless GitHub answered one within
    /// `poll.min_refresh_secs` or one is already asked for, so an edit or a
    /// comment since is fetched too, then its details at the front of the
    /// detail queue.
    fn detail<G: GithubApi>(&mut self, poller: &Poller<G>, key: PrKey, pending: &mut RefreshQueue) {
        let cursor = attempt_cursor(poller, &key);
        let now = Instant::now();
        let fresh = poller.config().poll.min_refresh_interval;
        let recent = self
            .summarized_at
            .get(&key)
            .is_some_and(|at| now.saturating_duration_since(*at) < fresh);
        if recent {
            self.details.ask(key, cursor, now);
        } else if let Some(asked) = self.after_summary.get_mut(&key) {
            *asked = cursor;
        } else {
            pending.push(key.clone(), Priority::Asked);
            self.after_summary.insert(key, cursor);
        }
    }

    /// Tells who waits on `key`'s asked summary what came of it, and
    /// queues the details asked for after it. A summary GitHub `answered`,
    /// recorded or not, starts `key`'s `fresh` interval,
    /// `poll.min_refresh_secs`.
    fn summarized(&mut self, key: &PrKey, fresh: Duration, answered: bool, summarized: Summarized) {
        let now = Instant::now();
        if answered {
            self.summarized_at
                .retain(|_, at| now.saturating_duration_since(*at) < fresh);
            self.summarized_at.insert(key.clone(), now);
        }
        for reply in self.waiting.remove(key).unwrap_or_default() {
            let _ = reply.send(summarized);
        }
        if let Some(cursor) = self.after_summary.remove(key) {
            self.details.ask(key.clone(), cursor, now);
        }
    }
}

/// The store's attempt cursor, for an ask of `key`'s details to count
/// fetches from; 0, counting every attempt, if it can't be read.
fn attempt_cursor<G: GithubApi>(poller: &Poller<G>, key: &PrKey) -> i64 {
    poller.store().attempt_cursor().unwrap_or_else(|err| {
        warn!(url = %key.url(), "reading the attempt cursor failed: {err:?}");
        0
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "one loop that waits for the next thing to poll or answer; its steps share its state"
)]
async fn poll_forever<G: GithubApi>(
    poller: &mut Poller<G>,
    watcher: &mut ConfigWatcher,
    config_path: &Path,
    updates: &mpsc::UnboundedSender<Update>,
    mut asks: Asks<'_>,
    worker: &Worker,
    live: &Live,
) -> Result<()> {
    let syncs = &live.syncs;
    // Your teams, team members and the hidden counts: on a deadline of
    // their own, which syncs don't restart.
    let mut next_extras = Instant::now();
    let mut next_notifications = Instant::now();
    // Survives across cycles so a rate limit doesn't drop queued PRs.
    let mut pending = RefreshQueue::default();
    // PRs refreshed since startup; the first refresh of each checks for a
    // standing review request.
    let mut seen: HashSet<PrKey> = HashSet::new();
    let mut window = live.recency.subscribe();
    // Until when a rate limit pauses polling.
    let mut paused_until = Instant::now();
    // The last cycle left work for the next, so the loop wakes again at
    // once: the background drain, which sends one request a cycle, or
    // refreshes stopped for a picked window or a config change.
    let mut more = false;
    let mut preferred_due = PreferredDue::No;
    // A sync's summaries are being fetched, and so measured. It lasts into
    // the next cycle when a config change stopped them.
    let mut syncing = false;

    loop {
        // An asked detail's retry wakes the loop, but not during a pause.
        let details_due = asks
            .gating
            .details
            .next_due()
            .map_or(next_extras, |due| due.max(paused_until));
        let drain_due = if more || preferred_due != PreferredDue::No {
            Instant::now().max(paused_until)
        } else {
            next_extras
        };
        let sync_due = syncs
            .next(Instant::now())
            .map_or(next_extras, |due| due.max(paused_until));
        let wake = next_extras
            .min(sync_due)
            .min(next_notifications)
            .min(details_due)
            .min(drain_due);
        tokio::select! {
            () = sleep_until(wake) => {}
            // Asked for, or something gained focus: the wake is worked out
            // again.
            () = syncs.changed() => continue,
            Some(ask) = asks.summaries.recv() => {
                // As an asked refresh, with someone waiting for it.
                let paused = Instant::now() < paused_until;
                if paused {
                    // The run holds its slot meanwhile, showing as running.
                    info!(
                        url = %ask.0.url(),
                        "the review waits for the rate limit's pause to end before fetching its PR"
                    );
                }
                asks.gating.summary(ask, &mut pending);
                asks.gating.publish(live);
                if paused {
                    continue;
                }
            }
            Some(key) = asks.details.recv() => {
                asks.gating.detail(poller, key, &mut pending);
                asks.gating.publish(live);
                if Instant::now() < paused_until {
                    continue;
                }
            }
            Ok(()) = window.changed() => {
                // A wider window takes in PRs nothing has fetched yet,
                // once any pause is over, and needs its hidden counts.
                resync(Instant::now(), syncs, &mut syncing, &mut next_extras, paused_until);
                continue;
            }
            () = watcher.changed() => {
                if reload(poller, config_path, worker, live) {
                    // New entries may cover PRs nothing has fetched yet,
                    // and name a team whose members nobody has listed.
                    resync(Instant::now(), syncs, &mut syncing, &mut next_extras, paused_until);
                }
                continue;
            }
            Some(key) = asks.refreshes.recv() => {
                // First in the queue, and refreshed now rather than after
                // the next poll, its details after it, unless a rate limit
                // pauses polling: then it waits in the queue for the pause
                // to end.
                asks.gating.refresh(poller, key, &mut pending);
                asks.gating.publish(live);
                if Instant::now() < paused_until {
                    continue;
                }
            }
            Some(track) = asks.tracks.recv() => {
                // Answered now, whatever the queue holds. A rate limit's
                // pause is told rather than waited out: the dashboard's
                // request would only hang.
                let now = Instant::now();
                let wait = if now < paused_until {
                    let left = paused_until - now;
                    let _ = track.1.send(Ok(Fetched::RateLimited(left)));
                    None
                } else {
                    serve_track(poller, track, &mut asks.gating, updates).await?
                };
                asks.gating.publish(live);
                if let Some(wait) = wait {
                    pause(wait, &mut paused_until, [&mut next_extras, &mut next_notifications], live);
                }
                continue;
            }
            Some(err) = asks.previews.recv() => {
                // The dashboard's preview hit it, and has paused itself.
                if let Some(wait) = handle(err)? {
                    pause(wait, &mut paused_until, [&mut next_extras, &mut next_notifications], live);
                }
                continue;
            }
            Some(ask) = asks.intakes.recv() => {
                // As a track: answered now, with the wait while paused.
                let now = Instant::now();
                let wait = if now < paused_until {
                    ask.paused(paused_until - now);
                    None
                } else {
                    serve_intake(poller, ask, &mut asks.gating).await?
                };
                asks.gating.publish(live);
                if let Some(wait) = wait {
                    pause(wait, &mut paused_until, [&mut next_extras, &mut next_notifications], live);
                }
                continue;
            }
        }
        // A config edit that settled while the last cycle ran, which stopped
        // its refreshes for it, is reloaded before this one, however overdue
        // the timer that may have won the race above.
        let reloaded = watcher.take_settled() && reload(poller, config_path, worker, live);
        // A window picked meanwhile did too. The channel keeps only the
        // latest pick, so several are one.
        let picked = window.has_changed().unwrap_or(false);
        if picked {
            window.mark_unchanged();
        }
        let reconcile_every = poller.config().poll.reconcile_interval;
        let min_notification = poller.config().poll.min_notification_interval;
        let now = Instant::now();
        let mut backoff = None;
        // Either is synced first, unless a pause holds it.
        if reloaded || picked {
            resync(now, syncs, &mut syncing, &mut next_extras, paused_until);
        }

        let sync = (now >= paused_until).then(|| syncs.take(now)).flatten();
        if now >= next_extras || sync.is_some_and(Cause::forced) {
            next_extras = now + reconcile_every;
            if preferred_due == PreferredDue::No {
                preferred_due = PreferredDue::BeforeQueued;
            }
            // Not part of the cost of a sync that a config edit interrupted,
            // which is still measured.
            let extras = syncs.uncounted(poller.extras());
            match extras.instrument(info_span!("extras")).await {
                Ok(()) => {
                    live.set_teams(poller.teams());
                    let members = poller.members();
                    if live.manual_reviews.borrow().members != members {
                        // The worker first, so it never holds a run `hold()`
                        // has just released.
                        worker.set_members(Arc::clone(&members));
                        live.set_members(&members);
                    }
                }
                Err(err) => {
                    backoff = handle(err)?;
                    // Cut short by a rate limit, they're due as its pause
                    // ends, before the sync it puts off, which needs them.
                    if backoff.is_some() {
                        next_extras = now;
                    }
                }
            }
        }
        if let Some(cause) = sync.filter(|_| backoff.is_none()) {
            syncs.start(now, cause);
            match poller.sync().instrument(info_span!("sync")).await {
                Ok(found) => {
                    syncing = true;
                    let (requested, involved, listed) = (
                        found.requested.len(),
                        found.involved.len(),
                        found.listed.len(),
                    );
                    let unsettled = found.unsettled.len();
                    pending.extend(found.requested, Priority::Requested);
                    pending.extend(found.involved, Priority::Involved);
                    pending.extend(found.listed, Priority::Involved);
                    pending.extend(found.unsettled, Priority::Involved);
                    // Pinned by URL or by a label, so no search need find them; bounded by both caps.
                    let pinned = match poller.store().pinned_prs() {
                        Ok(pinned) => pinned,
                        Err(err) => {
                            warn!("listing the pinned PRs failed: {err:?}");
                            Vec::new()
                        }
                    };
                    let pinned_count = pinned.len();
                    pending.extend(pinned, Priority::Involved);
                    info!(
                        "sync ({cause:?}): {requested} review requests, {involved} involving \
                         you, {listed} by listed authors, {unsettled} whose request went, \
                         {pinned_count} pinned, {} queued",
                        pending.len()
                    );
                }
                Err(err) => {
                    // Neither is a good sync; a rate limit's pause says
                    // why on its own.
                    match &err {
                        ApiError::Other(report) => syncs.fail(report),
                        _ => syncs.stop(),
                    }
                    backoff = handle(err)?;
                }
            }
        } else if let Some(cause) = sync {
            // The extras hit a rate limit first; it runs after the pause.
            debug!("sync ({cause:?}) put off by the rate limit");
            syncs.put_off();
        }
        if backoff.is_none() && now >= next_notifications {
            match poller
                .poll_notifications()
                .instrument(info_span!("notifications"))
                .await
            {
                Ok((keys, interval)) => {
                    if !keys.is_empty() {
                        let count = keys.len();
                        pending.extend(keys, Priority::Notified);
                        info!("notifications: {count} PRs, {} queued", pending.len());
                    }
                    next_notifications = now + interval.unwrap_or_default().max(min_notification);
                }
                Err(err) => {
                    next_notifications = now + min_notification;
                    backoff = handle(err)?;
                }
            }
        }

        // Only for display, so after the sync's search, but before the PRs it
        // queued, which can take long. A config change waiting to be loaded
        // may name others, so it goes first.
        if preferred_due == PreferredDue::BeforeQueued
            && backoff.is_none()
            && now >= paused_until
            && !interrupted(&window, watcher)
        {
            backoff = refresh_preferred(poller, live, &mut preferred_due).await?;
        }

        // A rate limit already hit leaves the whole queue for after its pause.
        let queue_skipped = backoff.is_some() && !pending.is_empty();
        let triggered = if backoff.is_none() {
            let queued = refresh_queued(
                poller,
                &mut pending,
                &mut asks,
                &mut seen,
                updates,
                live,
                || interrupted(&window, watcher),
            )
            .await?;
            backoff = queued.backoff;
            more = queued.more;
            queued.triggered
        } else {
            more = false;
            0
        };
        // With no rate limit hit, what's still queued was left by a picked
        // window or a config change.
        let interrupted_queue = backoff.is_none() && !pending.is_empty();
        if syncing && queue_skipped {
            syncs.stop();
            syncing = false;
        } else if syncing && !interrupted_queue {
            // Whole only if nothing stopped the summaries it queued.
            syncs.finish(Instant::now(), backoff.is_none());
            syncing = false;
        }
        if preferred_due == PreferredDue::AfterQueued
            && backoff.is_none()
            && now >= paused_until
            && !interrupted_queue
            && !interrupted(&window, watcher)
        {
            backoff = refresh_preferred(poller, live, &mut preferred_due).await?;
        }
        if let Some(wait) = backoff {
            pause(
                wait,
                &mut paused_until,
                [&mut next_extras, &mut next_notifications],
                live,
            );
        }
        if triggered > 0 {
            info!(
                tracked = poller.store().tracked_prs()?,
                triggers = triggered,
                queued = pending.len(),
                "summary"
            );
        }
    }
}

/// Whether a picked window or a config change waits for the poll loop, and
/// so for the cycle under way to stop.
fn interrupted(window: &watch::Receiver<RecencyWindow>, watcher: &mut ConfigWatcher) -> bool {
    window.has_changed().unwrap_or(false) || watcher.is_settled()
}

/// Makes a sync and the extras due at `now`, or as a pause ends, for a
/// picked window or a reloaded config. The sync takes the place of one still
/// `syncing`, which they stopped.
fn resync(
    now: Instant,
    syncs: &Syncs,
    syncing: &mut bool,
    next_extras: &mut Instant,
    paused_until: Instant,
) {
    if std::mem::take(syncing) {
        syncs.finish(now, false);
    }
    // The `now` the cycle then gives `Syncs::take`: a later one would leave
    // the sync not due yet, to wait for the whole queue.
    syncs.due_now(now);
    *next_extras = now.max(paused_until);
}

/// When in a poll cycle to fetch the members of the teams
/// `preferred_authors` names, which are only for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreferredDue {
    No,
    /// Before the queued PRs are refreshed, so they show early.
    BeforeQueued,
    /// After them, since a rate limit cut the last try short: another that
    /// did so each time would otherwise keep the PRs from being refreshed.
    AfterQueued,
}

/// Fetches and publishes the members of the teams `preferred_authors`
/// names, which `due` then says are fetched, or due again if a rate limit
/// cut them short. Returns how long it pauses polling for, if one did. A
/// lookup that takes longer than [`PREFERRED_LIMIT`] is dropped: the last
/// known members stand until the next extras bring another.
async fn refresh_preferred<G: GithubApi>(
    poller: &mut Poller<G>,
    live: &Live,
    due: &mut PreferredDue,
) -> Result<Option<Duration>> {
    let fetched = live
        .syncs
        .uncounted(tokio::time::timeout(
            PREFERRED_LIMIT,
            poller.refresh_preferred(),
        ))
        .instrument(info_span!("preferred authors"))
        .await;
    let backoff = match fetched {
        Ok(Ok(())) => {
            live.set_preferred_members(&poller.preferred_members());
            None
        }
        Ok(Err(err)) => handle(err)?,
        Err(_) => {
            warn!("listing the preferred teams' members took too long; using the last known");
            None
        }
    };
    *due = if backoff.is_some() {
        PreferredDue::AfterQueued
    } else {
        PreferredDue::No
    };
    Ok(backoff)
}

/// Pauses polling for `wait`: none of `next` is due before it's over.
fn pause(wait: Duration, paused_until: &mut Instant, next: [&mut Instant; 2], live: &Live) {
    // A rate limit a preview hit can land in a pause already running.
    let resume = (Instant::now() + wait).max(*paused_until);
    *paused_until = resume;
    live.paused.send_replace(Some(resume));
    live.syncs.set_paused(resume);
    for next in next {
        *next = (*next).max(resume);
    }
}

/// Fetches and pins the PR of `track` and sends the answer. A PR stored
/// has its details asked for, and is sent to the scheduler, first, as
/// `added`, with its triggers left as the baseline when it's first seen,
/// and handed over as a refresh's are when it was tracked: when nothing is on its
/// way for it, the scheduler queues a review as a request would, held as
/// one is, and through the `.claude` hold. Returns how long a rate limit
/// pauses polling for, if one hit.
async fn serve_track<G: GithubApi>(
    poller: &mut Poller<G>,
    (key, reply): Track,
    gating: &mut Gating,
    updates: &mpsc::UnboundedSender<Update>,
) -> Result<Option<Duration>> {
    let url = key.url();
    // A PR already tracked has its triggers measured against its last
    // refresh, so they're real changes no later refresh sees again; only a
    // first sight's are the baseline.
    let tracked = poller
        .store()
        .known(&key)
        .is_ok_and(|known| known.is_some());
    let fetched = poller
        .fetch_pinned(&key)
        .instrument(info_span!("track", url = %url))
        .await;
    match fetched {
        Ok(fetched) => {
            match &fetched {
                Fetched::Stored(stored) => {
                    log_triggers(stored);
                    info!(url = %url, "added by URL");
                    gating.fetched(poller, key.clone());
                    let quiet = poller.config().poll.quiet_period;
                    let mut update = Update {
                        added: true,
                        ..Update::new(stored, quiet)
                    };
                    if !tracked {
                        update.triggers.clear();
                    }
                    let _ = updates.send(update);
                }
                other => info!(url = %url, "not added by URL: {other:?}"),
            }
            let _ = reply.send(Ok(fetched));
            Ok(None)
        }
        Err(err @ ApiError::RateLimited { retry_after }) => {
            let wait = handle(err)?;
            let _ = reply.send(Ok(Fetched::RateLimited(retry_after)));
            Ok(wait)
        }
        Err(ApiError::Other(report)) => {
            warn!(url = %url, "adding by URL failed: {report:?}");
            let _ = reply.send(Err(report));
            Ok(None)
        }
        Err(err @ ApiError::Unauthorized) => {
            let _ = reply.send(Err(eyre!("GitHub rejected the token")));
            handle(err)
        }
    }
}

/// Serves a pasted batch, and asks for the details of each open PR it
/// fetched. Returns how long a rate limit pauses polling for, if one hit.
async fn serve_intake<G: GithubApi>(
    poller: &mut Poller<G>,
    ask: IntakeAsk,
    gating: &mut Gating,
) -> Result<Option<Duration>> {
    let (wait, fetched) = intake::serve(poller, ask)
        .instrument(info_span!("intake"))
        .await?;
    for key in fetched {
        gating.fetched(poller, key);
    }
    Ok(wait)
}

/// Refreshes queued PRs, most urgent first, until the queue is empty, a
/// rate limit says to wait, or `interrupted`, asked before each request,
/// says that a recency window was picked or the config changed, which
/// leaves the rest queued for after that's dealt with. With the queue
/// empty, sends one request of the background drain.
/// The queue is read [`MAX_SUMMARIES`] PRs to a request. Refreshes the
/// dashboard asks for during a long batch join the queue before each
/// request, so they go next rather than after the batch; PRs it asks to
/// add by URL are fetched before it, and asked details whose round is due
/// before each request. Whoever waits on an asked summary is told once
/// its PR is refreshed or fails other than by a rate limit.
#[allow(
    clippy::too_many_lines,
    reason = "one batch loop; each step answers what's asked before the next request"
)]
async fn refresh_queued<G: GithubApi>(
    poller: &mut Poller<G>,
    pending: &mut RefreshQueue,
    asked: &mut Asks<'_>,
    seen: &mut HashSet<PrKey>,
    updates: &mpsc::UnboundedSender<Update>,
    live: &Live,
    mut interrupted: impl FnMut() -> bool,
) -> Result<Queued> {
    let mut triggered = 0;
    let mut backoff = None;
    let mut more = false;
    let mut progress = ProgressLog::new(Instant::now());
    while backoff.is_none() {
        // A window picked on the dashboard or an edited config stops the
        // batch, its PRs kept queued, so it needn't wait for the rest. They
        // go on in the next cycle, even if the config doesn't load.
        if interrupted() {
            more = true;
            break;
        }
        // What a preview hit stops the batch, as if the poller had.
        while backoff.is_none()
            && let Ok(err) = asked.previews.try_recv()
        {
            backoff = handle(err)?;
        }
        if backoff.is_some() {
            break;
        }
        while let Ok(track) = asked.tracks.try_recv() {
            backoff = serve_track(poller, track, &mut asked.gating, updates).await?;
            if backoff.is_some() {
                break;
            }
        }
        while backoff.is_none()
            && let Ok(ask) = asked.intakes.try_recv()
        {
            backoff = serve_intake(poller, ask, &mut asked.gating).await?;
        }
        if backoff.is_some() {
            break;
        }
        while let Ok(key) = asked.refreshes.try_recv() {
            asked.gating.refresh(poller, key, pending);
        }
        while let Ok(ask) = asked.summaries.try_recv() {
            asked.gating.summary(ask, pending);
        }
        while let Ok(key) = asked.details.try_recv() {
            asked.gating.detail(poller, key, pending);
        }
        backoff = serve_details(poller, &mut asked.gating, live).await?;
        if backoff.is_some() {
            break;
        }
        let batch: Vec<(PrKey, Priority)> = std::iter::from_fn(|| pending.pop())
            .take(MAX_SUMMARIES)
            .collect();
        if batch.is_empty() {
            // With nothing else to do, one request's worth of the comments
            // summaries left stale. The poll loop is woken again at once for
            // the next, so its reconcile, notifications and config reloads
            // go between them rather than after the lot.
            match poller.drain().instrument(info_span!("drain")).await {
                Ok(true) => {
                    live.written.send_modify(|n| *n = n.wrapping_add(1));
                    more = true;
                }
                Ok(false) => {}
                Err(err @ (ApiError::RateLimited { .. } | ApiError::Unauthorized)) => {
                    backoff = handle(err)?;
                }
                Err(err) => warn!("fetching comments in the background failed: {err}"),
            }
            break;
        }
        let keys: Vec<PrKey> = batch.iter().map(|(key, _)| key.clone()).collect();
        let results = poller
            .refresh_batch(&keys)
            .instrument(info_span!("refresh_batch", prs = keys.len()))
            .await;
        let mut left = batch.len();
        for ((key, priority), result) in batch.into_iter().zip(results) {
            left -= 1;
            // A rate limit or rejected token fails the PRs after it that
            // still needed GitHub too; they go back in the queue,
            // unrefreshed, and the first says how long to wait.
            let result = match result {
                Err(err @ (ApiError::RateLimited { .. } | ApiError::Unauthorized)) => {
                    pending.push(key, priority);
                    if backoff.is_none() {
                        backoff = handle(err)?;
                    }
                    continue;
                }
                other => other,
            };
            // Ok(None) is also a PR left unrecorded, outside the recency
            // window or no profile's; only one found closed or gone was.
            let recorded = match &result {
                Ok(Some(_)) => true,
                Ok(None) => poller
                    .store()
                    .closed_as(&key)
                    .is_ok_and(|how| how.is_some()),
                Err(_) => false,
            };
            asked.gating.summarized(
                &key,
                poller.config().poll.min_refresh_interval,
                result.is_ok(),
                Summarized {
                    fetched: recorded,
                    pushed: result.as_ref().is_ok_and(|refreshed| {
                        refreshed.as_ref().is_some_and(|refreshed| {
                            refreshed
                                .triggers
                                .iter()
                                .any(|t| matches!(t, Trigger::Push { .. }))
                        })
                    }),
                },
            );
            let step = progress.step(pending.len() + left, Instant::now());
            live.progress.send_replace(Some(step.progress));
            if step.log {
                info!("refreshed {}/{}", step.progress.done, step.progress.total);
            }
            // As the refresh itself was; nothing here awaits.
            let _span = info_span!("refresh", url = %key.url()).entered();
            match result {
                Ok(Some(refreshed)) => {
                    triggered += refreshed.triggers.len();
                    log_triggers(&refreshed);
                    let quiet = poller.config().poll.quiet_period;
                    let mut update = Update::new(&refreshed, quiet);
                    if seen.insert(key.clone())
                        && let Some(standing) = standing_request(&refreshed, poller.me())
                    {
                        update.triggers.push(standing);
                    }
                    // Sent with no triggers too, so the scheduler can queue
                    // a review whose queued one was dropped. Only fails once
                    // the scheduler has stopped, which ends `serve` anyway.
                    let _ = updates.send(update);
                    supersede_stale(poller, &key);
                }
                Ok(None) => supersede_stale(poller, &key),
                Err(err) => {
                    warn!(url = %key.url(), "refresh failed: {err}");
                }
            }
        }
    }
    live.progress.send_replace(None);
    asked.gating.publish(live);
    Ok(Queued {
        triggered,
        backoff,
        more,
    })
}

/// What [`refresh_queued`] did.
#[derive(Debug, Default, PartialEq, Eq)]
struct Queued {
    /// The triggers found.
    triggered: usize,
    /// How long a rate limit pauses polling for, if one hit.
    backoff: Option<Duration>,
    /// Work is left for the next cycle: the background drain sent a request
    /// and may have more to send, or the refreshes were interrupted.
    more: bool,
}

/// Fetches each asked detail whose round is due, as
/// [`Poller::detail_round`] does, queueing it again on its backoff while
/// anything is left. Returns how long a rate limit pauses polling for, if
/// one hit; the PR it stopped stays first, its round not counted.
async fn serve_details<G: GithubApi>(
    poller: &mut Poller<G>,
    gating: &mut Gating,
    live: &Live,
) -> Result<Option<Duration>> {
    let now = Instant::now();
    let mut backoff = None;
    while let Some(ask) = gating.details.take_due(now) {
        let url = ask.key.url();
        let round = poller
            .detail_round(&ask.key, ask.cursor)
            .instrument(info_span!("details", url = %url))
            .await;
        match round {
            Ok(true) => gating.details.retry(ask, Instant::now()),
            Ok(false) => {}
            Err(err @ (ApiError::RateLimited { .. } | ApiError::Unauthorized)) => {
                gating.details.put_back(ask);
                backoff = handle(err)?;
            }
            Err(err) => {
                warn!(url = %url, "fetching comments failed: {err}");
                gating.details.retry(ask, Instant::now());
            }
        }
        live.written.send_modify(|n| *n = n.wrapping_add(1));
        if backoff.is_some() {
            break;
        }
    }
    gating.publish(live);
    Ok(backoff)
}

/// Supersedes `key`'s queued review if the refresh just recorded made it
/// stale: closed, approved, or no longer yours to review.
fn supersede_stale<G: GithubApi>(poller: &mut Poller<G>, key: &PrKey) {
    let me = poller.me().to_owned();
    work::supersede_stale(poller.store_mut(), &me, Some(key));
}

/// Checks the head of each queued review sent, on its base, for
/// `.claude` changes, one at a time, since each may fetch into a mirror,
/// then, if it got done, hands the PR's queued review, if any, to `runs`,
/// which holds it if something else still does. A failed check isn't
/// handed back, which would only ask for it again; it's tried again when
/// a review of that head is next queued or `serve` next starts. Never
/// returns while `checks` is open.
async fn check_heads(
    mut checks: mpsc::UnboundedReceiver<QueuedRun>,
    worker: Arc<Worker>,
    store: Arc<Mutex<Store>>,
    runs: mpsc::UnboundedSender<QueuedRun>,
) {
    while let Some(run) = checks.recv().await {
        let req = &run.request;
        let check = |store: &Mutex<Store>| {
            store
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .head_check(&req.key, &req.base_sha, &req.head_sha)
        };
        // An earlier request for the same head finished it.
        if check(&store).is_ok_and(|c| c == HeadCheck::Done) {
            continue;
        }
        worker
            .check_head(&req.key, &req.base_sha, &req.head_sha)
            .instrument(info_span!("check_head", url = %req.key.url()))
            .await;
        if !check(&store).is_ok_and(|c| c == HeadCheck::Done) {
            continue;
        }
        let queued = store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .queued_review(&req.key);
        if let Ok(Some(run)) = queued {
            let _ = runs.send(run);
        }
    }
}

/// Says what of its data tools' files `config` lets agents read by themselves.
fn warn_of_exposed(config: &Config) {
    for exposed in config.exposed() {
        warn!("{exposed}");
    }
}

/// Swaps in the config at `path`, keeping the current one if the new one
/// doesn't load. Returns whether it changed.
fn reload<G: GithubApi>(poller: &mut Poller<G>, path: &Path, worker: &Worker, live: &Live) -> bool {
    match Config::load(path, &VcsResolver) {
        Ok(config) => {
            if config.github.api_url != poller.config().github.api_url {
                warn!("`github.api_url` changed; restart to use it");
            }
            let was = live.skips.borrow().clone();
            let config = Arc::new(config);
            warn_of_exposed(&config);
            // The worker first: a review manual reviews held, and
            // turning them off releases, asks it whether they still hold.
            worker.configure(&config);
            if let Err(err) = worker.trust_bases(&config) {
                warn!(
                    "`trusted_bases` counts for new checks, but queued reviews couldn't be sent to \
                     be checked again: {err:?}"
                );
            }
            worker.prepare_references();
            live.publish(&config);
            live.config.send_replace(Arc::clone(&config));
            // After publishing, so a review queued under the old rules is caught.
            worker.supersede_newly_unlisted(&was, &config.skip_rules());
            if let Err(err) = poller
                .store()
                .set_ignore_authors(&config.github.ignore_authors)
            {
                warn!(
                    "recording `github.ignore_authors` for `sanic-review labels` failed: {err:?}"
                );
            }
            if let Err(err) = poller
                .store()
                .set_window_default(config.poll.updated_within_days)
            {
                warn!(
                    "recording `poll.updated_within_days` for `sanic-review labels` failed: {err:?}"
                );
            }
            poller.set_config(config);
            info!(config = %path.display(), "config reloaded");
            true
        }
        Err(err) => {
            warn!("config change not applied, keeping the previous config: {err:?}");
            false
        }
    }
}

/// Rate limits pause polling; a rejected token stops it; anything else is
/// logged and retried on the next cycle.
fn handle(err: ApiError) -> Result<Option<Duration>> {
    match err {
        ApiError::RateLimited { retry_after } => {
            warn!("rate limited; pausing for {}s", retry_after.as_secs());
            Ok(Some(retry_after))
        }
        ApiError::Unauthorized => Err(err)
            .wrap_err("GitHub rejected the token")
            .suggestion("run `gh auth login`, or update GITHUB_TOKEN"),
        ApiError::Other(report) => {
            warn!("poll failed: {report:?}");
            Ok(None)
        }
    }
}

fn log_triggers(refreshed: &Refreshed) {
    let snap = &refreshed.snapshot;
    for trigger in &refreshed.triggers {
        info!(
            url = %snap.key.url(),
            profile = %refreshed.profile,
            "{}",
            describe(trigger)
        );
    }
}

fn describe(trigger: &Trigger) -> String {
    let short = |sha: &str| sha.chars().take(8).collect::<String>();
    match trigger {
        Trigger::ReviewRequested { head_sha } => {
            format!("review requested at {}", short(head_sha))
        }
        Trigger::AuthorListed { head_sha } => {
            format!("by a listed author at {}", short(head_sha))
        }
        Trigger::ReadyForReview { head_sha } => {
            format!("ready for review at {}", short(head_sha))
        }
        Trigger::Push { from_sha, to_sha } => {
            format!("new commits {}..{}", short(from_sha), short(to_sha))
        }
        Trigger::Reply { comment_ids, .. } => {
            format!(
                "{} new repl{} to you",
                comment_ids.len(),
                plural(comment_ids.len(), "y", "ies")
            )
        }
        Trigger::Feedback {
            comment_ids,
            review_ids,
        } => format!(
            "feedback on your PR: {} comment{}, {} review{}",
            comment_ids.len(),
            plural(comment_ids.len(), "", "s"),
            review_ids.len(),
            plural(review_ids.len(), "", "s"),
        ),
        Trigger::Approved { reviewers, .. } => format!("approved by {}", reviewers.join(", ")),
    }
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

#[cfg(test)]
mod starts;

#[cfg(test)]
pub(crate) mod tests {
    use sanic_core::{pr::PrSnapshot, repo::RepoName, run::ReviewTrigger};

    use sanic_core::hold::Finding;

    use super::*;

    /// A client for a dashboard whose previews never read GitHub here.
    fn idle_github() -> Client {
        Client::new("http://127.0.0.1:9", Token::new("t".into())).unwrap()
    }

    /// A control whose every channel goes nowhere, over `store` and
    /// `config`, which `limits` hears a preview's rate limits on.
    fn idle_control(
        dir: &Path,
        store: &Arc<Mutex<Store>>,
        config: &Arc<Config>,
        limits: mpsc::UnboundedSender<ApiError>,
    ) -> DashboardControl {
        DashboardControl {
            requests: mpsc::unbounded_channel().0,
            refreshes: mpsc::unbounded_channel().0,
            details: mpsc::unbounded_channel().0,
            tracks: mpsc::unbounded_channel().0,
            intakes: mpsc::unbounded_channel().0,
            github: idle_github(),
            previews: Semaphore::new(1),
            limits,
            runs: mpsc::unbounded_channel().0,
            skips: watch::channel(SkipRules::default()).1,
            manual: watch::channel(ManualReviews::default()).1,
            store: Arc::clone(store),
            started: mpsc::unbounded_channel().0,
            data_dir: dir.to_owned(),
            config_path: dir.join("config.toml"),
            worker: Arc::new(Worker::new(dir, Arc::clone(store), config, "me")),
            live: Arc::new(Live::new(config, None)),
        }
    }

    /// Records each URL it's asked to open, after checking the dashboard
    /// already takes connections there, then fails if told to.
    struct Browser {
        urls: std::sync::Mutex<Vec<String>>,
        fail: bool,
    }

    impl tui::Opener for Browser {
        fn open(&self, url: &str) -> Result<()> {
            let addr = url
                .strip_prefix("http://")
                .and_then(|rest| rest.strip_suffix('/'))
                .unwrap();
            std::net::TcpStream::connect(addr).unwrap();
            self.urls.lock().unwrap().push(url.to_owned());
            if self.fail {
                Err(eyre!("no browser"))
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn open_opens_the_dashboard_once_it_is_listening_and_survives_no_browser() {
        for fail in [false, true] {
            let dir = tempfile::TempDir::new().unwrap();
            let config = Arc::new(test_config());
            let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
            let control = idle_control(dir.path(), &store, &config, mpsc::unbounded_channel().0);
            let live = Live::new(&config, None);
            let due = watch::channel(DueTimes::new()).1;
            let dashboard = live
                .dashboard("me", dir.path(), &idle_github(), Arc::new(control), &due)
                .unwrap();
            let browser = Arc::new(Browser {
                urls: std::sync::Mutex::new(Vec::new()),
                fail,
            });
            let opener: Arc<dyn tui::Opener> = browser.clone();
            let web = bind_dashboard(dashboard, 0, Some(opener)).await.unwrap();
            // It opens off the runtime; wait for it as `serve` wouldn't.
            while browser.urls.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            assert_eq!(*browser.urls.lock().unwrap(), [web.url()]);
            assert!(web.url().starts_with("http://127.0.0.1:"), "{}", web.url());
        }
    }

    /// Enough config for a [`Worker`] that never runs anything here.
    fn test_config() -> Config {
        Config::parse(
            "[profile.default]\nrepos = [{ github = \"org\" }]\n",
            Path::new("/"),
            &VcsResolver,
        )
        .unwrap()
    }

    /// A store with `key` tracked, its head checked for `.claude` with
    /// nothing found.
    fn store_with_pr(key: &PrKey) -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&pr_snapshot(key), "me", "p", &[])
            .unwrap();
        store.record_check(key, "b1", "h1", Ok(&[])).unwrap();
        store
    }

    pub(crate) fn pr_snapshot(key: &PrKey) -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: key.clone(),
            title: "t".into(),
            body: String::new(),
            url: key.url(),
            author: "alice".into(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            is_draft: false,
            review_requested: true,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![],
            files: None,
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

    pub(super) fn key() -> PrKey {
        PrKey {
            repo: RepoName::new("org", "repo"),
            number: 7,
        }
    }

    /// Runs `handle_requests` until it has handled everything sent, and
    /// returns the runs it started.
    async fn handle(
        store: &Arc<Mutex<Store>>,
        manual: ManualReviews,
        sent: Vec<Request>,
    ) -> Vec<QueuedRun> {
        let (requests, requests_rx) = mpsc::unbounded_channel();
        for request in sent {
            requests.send(request).unwrap();
        }
        let (start, mut started) = mpsc::unbounded_channel();
        let data = tempfile::TempDir::new().unwrap();
        let worker = Arc::new(Worker::new(
            data.path(),
            Arc::clone(store),
            &test_config(),
            "me",
        ));
        let handled = tokio::time::timeout(
            Duration::from_secs(1),
            handle_requests(
                requests_rx,
                mpsc::unbounded_channel().1,
                Arc::clone(store),
                worker,
                Starter {
                    manual: watch::channel(manual).1,
                    start,
                    checks: mpsc::unbounded_channel().0,
                    runs: mpsc::unbounded_channel().0,
                    skips: watch::channel(SkipRules::default()).1,
                },
            ),
        );
        assert!(handled.await.is_err(), "handle_requests never returns");
        std::iter::from_fn(|| started.try_recv().ok()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn requests_rerun_once_and_archive() {
        let key = key();
        let mut store = store_with_pr(&key);
        let failed = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        store.claim_run(failed.id).unwrap();
        store.fail_run(failed.id, "boom").unwrap();
        let store = Arc::new(Mutex::new(store));

        // The second request finds the first one's run queued.
        let archive = Request::Archive {
            key: key.clone(),
            archived: true,
        };
        let sent = vec![
            Request::Rerun(key.clone(), Shown::default()),
            Request::Rerun(key.clone(), Shown::default()),
            archive,
        ];
        assert_eq!(
            handle(&store, ManualReviews::default(), sent).await,
            std::slice::from_ref(&failed)
        );
        // Archiving then superseded the requeued run.
        let store = store.lock().unwrap();
        assert_eq!(store.run(failed.id).unwrap().unwrap().status, "superseded");
        assert!(store.pr_summary(&key).unwrap().unwrap().archived);
    }

    #[tokio::test(start_paused = true)]
    async fn a_review_the_pr_moved_past_is_started_again_as_a_push() {
        let key = key();
        let mut store = store_with_pr(&key);
        let reviewed = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        store.claim_run(reviewed.id).unwrap();
        store
            .finish_review(
                reviewed.id,
                &sanic_core::run::ReviewResult {
                    summary: "Fine.".into(),
                    summary_note: None,
                    verdict: sanic_core::run::Verdict::Comment,
                    comments: vec![],
                    session_id: Some("sess".into()),
                    transcript_path: "t".into(),
                    resumed_from: None,
                },
            )
            .unwrap();
        let pushed = PrSnapshot {
            head_sha: "h2".into(),
            ..pr_snapshot(&key)
        };
        store.record_whole(&pushed, "me", "p", &[]).unwrap();
        // Checked, and it doesn't change `.claude`.
        store
            .record_check(&key, &pushed.base_sha, "h2", Ok(&[]))
            .unwrap();
        let store = Arc::new(Mutex::new(store));

        let started = handle(
            &store,
            ManualReviews::default(),
            vec![Request::Rerun(key, Shown::default())],
        )
        .await;
        let [run] = &started[..] else {
            panic!("{started:?}")
        };
        assert_eq!(run.request.head_sha, "h2");
        assert_eq!(
            run.request.trigger,
            ReviewTrigger::Push {
                from_sha: "h1".into()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn requests_save_the_tui_layout() {
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        handle(
            &store,
            ManualReviews::default(),
            vec![Request::SaveLayout(Sizes::default())],
        )
        .await;
        let store = store.lock().unwrap();
        assert!(store.poll_state("tui.layout").unwrap().is_some());
        assert_eq!(tui::load_layout(&store), Sizes::default());
    }

    #[tokio::test(start_paused = true)]
    async fn manual_reviews_start_the_held_run_including_from_the_cli() {
        let key = key();
        let mut store = store_with_pr(&key);
        let held = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        // What `sanic-review review --effort high <url>` writes.
        store
            .request_start(&key, Some(Effort::High), &Shown::default())
            .unwrap();
        let store = Arc::new(Mutex::new(store));

        // The CLI's request starts the held run, at its effort; `r` then
        // finds nothing left to start, since that head's review is under way.
        let started = handle(&store, ManualReviews::runner(true), vec![]).await;
        let held = QueuedRun {
            effort: Some(Effort::High),
            ..held
        };
        assert_eq!(started, std::slice::from_ref(&held));
        assert_eq!(
            store.lock().unwrap().queued_review(&key).unwrap(),
            Some(held.clone())
        );
        store.lock().unwrap().claim_run(held.id).unwrap();
        assert!(
            handle(
                &store,
                ManualReviews::runner(true),
                vec![Request::Rerun(key, Shown::default())]
            )
            .await
            .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_requested_effort_reaches_a_new_run_and_an_unheld_queued_one() {
        let key = key();
        let store = store_with_pr(&key);
        store
            .request_start(&key, Some(Effort::Max), &Shown::default())
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let started = handle(&store, ManualReviews::runner(false), vec![]).await;
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].effort, Some(Effort::Max));

        // Queued and waiting for a slot, not held: it isn't started again,
        // but runs at the effort asked for.
        let other = PrKey { number: 8, ..key };
        let queued = {
            let mut store = store.lock().unwrap();
            store
                .record_whole(&pr_snapshot(&other), "me", "p", &[])
                .unwrap();
            let req = store.review_request(&other).unwrap().unwrap();
            let queued = store.queue_review(&req).unwrap().unwrap();
            store
                .request_start(&other, Some(Effort::Low), &Shown::default())
                .unwrap();
            queued
        };
        assert!(
            handle(&store, ManualReviews::runner(false), vec![])
                .await
                .is_empty()
        );
        let claimed = store
            .lock()
            .unwrap()
            .queued_review(&other)
            .unwrap()
            .unwrap();
        assert_eq!(claimed.id, queued.id);
        assert_eq!(claimed.effort, Some(Effort::Low));
        // You asked for it, but it's still the holds' to stop.
        let mut store = store.lock().unwrap();
        assert!(store.run_by_hand(queued.id).unwrap());
        assert_eq!(store.run_counts(|_, _| true).unwrap().held, 1);
        assert!(store.claim_next(|_, _| true).unwrap().is_none());
        // A `.claude` finding you haven't been shown stops it too.
        let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
        let req = &queued.request;
        store
            .record_check(&other, &req.base_sha, &req.head_sha, Ok(&found))
            .unwrap();
        // Only the first is claimed.
        let next = store.claim_next(|_, _| false).unwrap().unwrap();
        assert_eq!(next.id, started[0].id);
        assert!(store.claim_next(|_, _| false).unwrap().is_none());
    }

    #[test]
    fn resuming_supersedes_reviews_of_skipped_authors() {
        let kept = key();
        let skipped = PrKey { number: 8, ..key() };
        let mut store = store_with_pr(&kept);
        let mut snap = pr_snapshot(&skipped);
        snap.author = "dependabot".into();
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        let mut queue = |key: &PrKey| {
            store
                .queue_review(&store.review_request(key).unwrap().unwrap())
                .unwrap()
                .unwrap()
        };
        let resumed = queue(&kept);
        let interrupted = queue(&skipped);
        store.claim_run(interrupted.id).unwrap();
        let config = Config::parse(
            "[review_requests]\nauthors = [\"*\", \"!dependabot\"]\n\
             [profile.p]\nrepos = [{ github = \"org\" }]\n",
            Path::new("/"),
            &VcsResolver,
        )
        .unwrap();
        let store = Mutex::new(store);
        let (runs, mut sent) = mpsc::unbounded_channel();

        resume_queued(
            &store,
            &config,
            &ManualReviews::default(),
            &config.skip_rules(),
            "me",
            &runs,
        )
        .unwrap();
        let sent: Vec<QueuedRun> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
        assert_eq!(sent, [resumed]);
        let store = store.lock().unwrap();
        assert_eq!(
            store.run(interrupted.id).unwrap().unwrap().status,
            "superseded"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn r_starts_the_held_run_only_where_its_profile_is_held() {
        let key = key();
        let mut store = store_with_pr(&key);
        let queued = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        // Its profile's own holds it, with the runner's off.
        let held = ManualReviews {
            runner: false,
            overrides: vec![("p".into(), true)],
            ..ManualReviews::default()
        };
        let started = handle(
            &store,
            held,
            vec![Request::Rerun(key.clone(), Shown::default())],
        )
        .await;
        assert_eq!(started, std::slice::from_ref(&queued));
        // Its profile's own lets it run by itself, with the runner's on:
        // it's waiting for a slot, and its head's review is already queued.
        let runs = ManualReviews {
            runner: true,
            overrides: vec![("p".into(), false)],
            ..ManualReviews::default()
        };
        assert!(
            handle(&store, runs, vec![Request::Rerun(key, Shown::default())])
                .await
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn r_goes_by_the_profile_the_run_was_queued_under_not_the_prs() {
        let key = key();
        let mut store = store_with_pr(&key);
        // Queued under `p`, then the PR's repo moves to `q`.
        let queued = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        store
            .record_whole(&pr_snapshot(&key), "me", "q", &[])
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let holding = |profile: &str| ManualReviews {
            runner: false,
            overrides: vec![(profile.into(), true)],
            ..ManualReviews::default()
        };
        // Only `q` holds: the run isn't held, so there's nothing to start.
        assert!(
            handle(
                &store,
                holding("q"),
                vec![Request::Rerun(key.clone(), Shown::default())]
            )
            .await
            .is_empty()
        );
        // Only `p` holds: it's held, and `r` starts it.
        let started = handle(
            &store,
            holding("p"),
            vec![Request::Rerun(key, Shown::default())],
        )
        .await;
        assert_eq!(started, std::slice::from_ref(&queued));
    }

    #[tokio::test]
    async fn manual_reviews_hold_until_turned_off_then_start_what_they_held() {
        let key = key();
        let mut store = store_with_pr(&key);
        let held = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        let (runs, runs_rx) = mpsc::unbounded_channel();
        let (started, started_rx) = mpsc::unbounded_channel();
        let (manual, manual_rx) = watch::channel(ManualReviews::runner(true));
        let (jobs, mut jobs_rx) = mpsc::unbounded_channel();
        let gate = tokio::spawn(hold(
            Inputs {
                runs: runs_rx,
                started: started_rx,
                manual: manual_rx,
                store: Arc::new(Mutex::new(store)),
                checks: mpsc::unbounded_channel().0,
            },
            jobs,
        ));
        let job = |run: &QueuedRun, automatic| Job {
            run: run.clone(),
            automatic,
        };
        let other = |id| QueuedRun { id, ..held.clone() };

        // The scheduler's run is only logged; one started by hand, taken
        // after it, goes through.
        runs.send(held.clone()).unwrap();
        started.send(other(100)).unwrap();
        assert_eq!(jobs_rx.recv().await, Some(job(&other(100), false)));

        // Turning them off starts the held review, from the store, and
        // what's queued after it.
        manual.send_replace(ManualReviews::runner(false));
        runs.send(other(101)).unwrap();
        assert_eq!(jobs_rx.recv().await, Some(job(&held, true)));
        assert_eq!(jobs_rx.recv().await, Some(job(&other(101), true)));

        // Turned on again, what's queued is held once more.
        manual.send_replace(ManualReviews::runner(true));
        runs.send(other(102)).unwrap();
        drop((runs, started, manual));
        gate.await.unwrap();
        assert_eq!(jobs_rx.recv().await, None);
    }

    #[tokio::test]
    async fn a_teams_members_arriving_start_their_held_reviews() {
        use sanic_core::{authors::AuthorList, pr::TeamRef};

        let key = key();
        let mut store = store_with_pr(&key);
        let held = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        let team = TeamRef::new("org", "backend");
        let before = ManualReviews {
            auto: AuthorList {
                teams: vec![team.clone()],
                ..AuthorList::default()
            },
            ..ManualReviews::runner(true)
        };
        let (runs, runs_rx) = mpsc::unbounded_channel();
        let (_started, started_rx) = mpsc::unbounded_channel();
        let (manual, manual_rx) = watch::channel(before.clone());
        let (jobs, mut jobs_rx) = mpsc::unbounded_channel();
        let gate = tokio::spawn(hold(
            Inputs {
                runs: runs_rx,
                started: started_rx,
                manual: manual_rx,
                store: Arc::new(Mutex::new(store)),
                checks: mpsc::unbounded_channel().0,
            },
            jobs,
        ));
        // Its members aren't known yet, so alice's review is held.
        runs.send(held.clone()).unwrap();
        let alice = std::collections::HashSet::from(["alice".to_owned()]);
        let members = std::collections::HashMap::from([(team, alice)]);
        manual.send_replace(before.with_members(Arc::new(members)));
        let job = |run: &QueuedRun| Job {
            run: run.clone(),
            automatic: true,
        };
        assert_eq!(jobs_rx.recv().await, Some(job(&held)));
        // From then on hers go straight through.
        let next = QueuedRun { id: 100, ..held };
        runs.send(next.clone()).unwrap();
        assert_eq!(jobs_rx.recv().await, Some(job(&next)));
        drop((runs, manual));
        gate.abort();
    }

    #[tokio::test]
    async fn a_profiles_own_manual_reviews_hold_its_runs_whatever_the_runners_say() {
        let key = key();
        let mut store = store_with_pr(&key);
        // Of profile `p`.
        let held = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        let manual_with = |runner, p: Option<bool>| ManualReviews {
            runner,
            overrides: p.map(|on| ("p".to_owned(), on)).into_iter().collect(),
            ..ManualReviews::default()
        };
        let (runs, runs_rx) = mpsc::unbounded_channel();
        let (started, started_rx) = mpsc::unbounded_channel::<QueuedRun>();
        let (manual, manual_rx) = watch::channel(manual_with(false, Some(true)));
        let (jobs, mut jobs_rx) = mpsc::unbounded_channel();
        let gate = tokio::spawn(hold(
            Inputs {
                runs: runs_rx,
                started: started_rx,
                manual: manual_rx,
                store: Arc::new(Mutex::new(store)),
                checks: mpsc::unbounded_channel().0,
            },
            jobs,
        ));
        let job = |run: &QueuedRun| Job {
            run: run.clone(),
            automatic: true,
        };
        let mut other = QueuedRun {
            id: 100,
            ..held.clone()
        };
        other.request.profile = "q".into();

        // `p`'s own holds its run; `q` follows the runner's, which is off.
        runs.send(held.clone()).unwrap();
        runs.send(other.clone()).unwrap();
        assert_eq!(jobs_rx.recv().await, Some(job(&other)));

        // Switching the runner's either way leaves `p`'s run held. Each
        // switch is yielded to, so `hold` sees it rather than just the
        // last: a run it wrongly released would be sent a second time.
        for runner in [true, false] {
            manual.send_replace(manual_with(runner, Some(true)));
            tokio::task::yield_now().await;
        }
        // Its own turned off, it starts, from the store.
        manual.send_replace(manual_with(false, Some(false)));
        assert_eq!(jobs_rx.recv().await, Some(job(&held)));
        drop((runs, started, manual));
        gate.await.unwrap();
        assert_eq!(jobs_rx.recv().await, None);
    }

    /// A store with `key` tracked, and a `.claude` hold on it.
    fn store_with_claude_hold(key: &PrKey) -> Store {
        let mut store = store_with_pr(key);
        let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
        store.record_check(key, "b1", "h1", Ok(&found)).unwrap();
        store
    }

    #[tokio::test(start_paused = true)]
    async fn r_doesnt_start_a_head_still_being_checked_but_does_one_that_failed() {
        let key = key();
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&pr_snapshot(&key), "me", "p", &[])
            .unwrap();
        let queued = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let failed = Shown {
            failed: true,
            ..Shown::default()
        };
        let rerun = |shown: &Shown| vec![Request::Rerun(key.clone(), shown.clone())];
        let nothing = Shown::default();
        assert!(
            handle(&store, ManualReviews::default(), rerun(&failed))
                .await
                .is_empty()
        );
        store
            .lock()
            .unwrap()
            .record_check(&key, "b1", "h1", Err("boom"))
            .unwrap();
        // Its card said only that it was being checked.
        assert!(
            handle(&store, ManualReviews::default(), rerun(&nothing))
                .await
                .is_empty()
        );
        assert_eq!(
            handle(&store, ManualReviews::default(), rerun(&failed)).await,
            [queued]
        );
    }

    #[tokio::test]
    async fn a_claude_hold_keeps_every_automatic_review_whatever_manual_reviews_say() {
        let key = key();
        let mut store = store_with_claude_hold(&key);
        let requested = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        let mut push = store.review_request(&key).unwrap().unwrap();
        push.head_sha = "h2".into();
        push.trigger = ReviewTrigger::Push {
            from_sha: "h1".into(),
        };
        let pushed = store.queue_review(&push).unwrap().unwrap();
        let store = Arc::new(Mutex::new(store));
        let (runs, runs_rx) = mpsc::unbounded_channel();
        let (started, started_rx) = mpsc::unbounded_channel();
        let (manual, manual_rx) = watch::channel(ManualReviews::runner(true));
        let (jobs, mut jobs_rx) = mpsc::unbounded_channel();
        let (checks, mut checks_rx) = mpsc::unbounded_channel();
        let gate = tokio::spawn(hold(
            Inputs {
                runs: runs_rx,
                started: started_rx,
                manual: manual_rx,
                store: Arc::clone(&store),
                checks,
            },
            jobs,
        ));

        // Turning manual reviews off releases neither, and neither a
        // request's review nor a push's goes through.
        manual.send_replace(ManualReviews::runner(false));
        tokio::task::yield_now().await;
        runs.send(requested.clone()).unwrap();
        runs.send(pushed.clone()).unwrap();
        // Started by hand, it goes through.
        started.send(pushed.clone()).unwrap();
        assert_eq!(
            jobs_rx.recv().await,
            Some(Job {
                run: pushed.clone(),
                automatic: false
            })
        );
        drop((runs, started, manual));
        gate.await.unwrap();
        assert_eq!(jobs_rx.recv().await, None);
        // Only the push's head, which isn't checked yet, is left to check.
        assert_eq!(checks_rx.recv().await, Some(pushed));
        assert_eq!(checks_rx.recv().await, None);
        // Nor does the worker take it from the queue.
        assert!(
            store
                .lock()
                .unwrap()
                .claim_next(|_, _| false)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn listed_author_claude_hold_holds() {
        let key = key();
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = pr_snapshot(&key);
        // Nobody asked you: only the author's listing brought it here.
        snap.review_requested = false;
        snap.listed_author = true;
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
        store.record_check(&key, "b1", "h1", Ok(&found)).unwrap();
        let queued = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let (runs, runs_rx) = mpsc::unbounded_channel();
        let (started, started_rx) = mpsc::unbounded_channel();
        // Manual reviews are off, and the author is let through.
        let (manual, manual_rx) = watch::channel(ManualReviews::runner(false));
        let (jobs, mut jobs_rx) = mpsc::unbounded_channel();
        let (checks, mut checks_rx) = mpsc::unbounded_channel();
        let gate = tokio::spawn(hold(
            Inputs {
                runs: runs_rx,
                started: started_rx,
                manual: manual_rx,
                store: Arc::clone(&store),
                checks,
            },
            jobs,
        ));
        runs.send(queued).unwrap();
        tokio::task::yield_now().await;
        drop((runs, started, manual));
        gate.await.unwrap();
        assert_eq!(jobs_rx.recv().await, None);
        assert_eq!(checks_rx.recv().await, None);
        assert!(
            store
                .lock()
                .unwrap()
                .claim_next(|_, _| false)
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn r_starts_a_claude_held_run_with_manual_reviews_off() {
        let key = key();
        let mut store = store_with_claude_hold(&key);
        let queued = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        let shown = Shown::of(store.claude_hold(&key).unwrap().as_ref());
        let store = Arc::new(Mutex::new(store));
        // Not from a card drawn before what's found was.
        for (shown, starts) in [(Shown::default(), false), (shown, true)] {
            let rerun = vec![Request::Rerun(key.clone(), shown)];
            let started = handle(&store, ManualReviews::default(), rerun).await;
            assert_eq!(!started.is_empty(), starts);
            assert!(started.iter().all(|run| run.id == queued.id));
        }
    }

    #[test]
    fn a_first_run_edits_only_with_a_terminal_in_the_foreground() {
        assert!(can_edit(true, Stdout::Foreground));
        assert!(!can_edit(false, Stdout::Foreground));
        assert!(!can_edit(true, Stdout::Background));
        assert!(!can_edit(true, Stdout::NotTerminal));
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_config_behind_a_link_names_the_target() {
        let dir = tempfile::TempDir::new().unwrap();
        let link = dir.path().join("config.toml");
        let target = dir.path().join("dotfiles/sanic.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(Config::read_text(&link).unwrap(), None);
        let err = missing_config(&link).to_string();
        assert!(
            err.contains(&format!("links to {}", target.display())),
            "{err}"
        );
    }

    #[test]
    fn big_batches_log_progress_now_and_then() {
        let start = Instant::now();
        let mut log = ProgressLog::new(start);
        let logged: Vec<usize> = (0..60)
            .filter_map(|i| {
                let step = log.step(59 - i, start);
                assert_eq!(step.progress.total, 60);
                step.log.then_some(step.progress.done)
            })
            .collect();
        assert_eq!(logged, [24, 49]);

        // A slow batch logs on time as well.
        let mut log = ProgressLog::new(start);
        let _ = log.step(29, start);
        assert!(log.step(28, start + ProgressLog::INTERVAL).log);

        // A small one never does.
        let mut log = ProgressLog::new(start);
        let later = start + ProgressLog::INTERVAL * 2;
        assert!((0..5).all(|i| !log.step(4 - i, later).log));
    }

    /// A refresh the dashboard asks for goes ahead of the next poll, but
    /// not through a rate limit's pause.
    #[tokio::test(start_paused = true)]
    async fn asked_refreshes_go_now_unless_a_rate_limit_pauses_polling() {
        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let pr = key("org/repo", 7);
        // Without a pause it's fetched when asked; the first reconcile's
        // rate limit holds it until the pause ends.
        for (limit, fetched_after) in [(None, 5), (Some(60), 60)] {
            let github = FakeGithub::default();
            github.rate_limit.set(limit.map(Duration::from_secs));
            github
                .prs
                .borrow_mut()
                .insert(pr.clone(), snapshot(&pr, "alice", &[]));
            let mut poller = poller(github);
            let dir = tempfile::TempDir::new().unwrap();
            let config_path = dir.path().join("config.toml");
            std::fs::write(&config_path, "").unwrap();
            let mut watcher = ConfigWatcher::new(&config_path).unwrap();
            let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
            let worker = Worker::new(dir.path(), store, poller.config(), "me");
            let live = Live::new(&poller.config_arc(), None);
            let (updates, _updates) = mpsc::unbounded_channel();
            let (refreshes, mut asked) = mpsc::unbounded_channel();
            let (_tracks, mut tracked) = mpsc::unbounded_channel();
            let (_intakes, mut intakes) = mpsc::unbounded_channel();
            let (_limits, mut limits) = mpsc::unbounded_channel();
            let start = Instant::now();
            let polling = tokio::time::timeout(
                Duration::from_secs(90),
                poll_forever(
                    &mut poller,
                    &mut watcher,
                    &config_path,
                    &updates,
                    Asks {
                        refreshes: &mut asked,
                        tracks: &mut tracked,
                        intakes: &mut intakes,
                        previews: &mut limits,
                        summaries: mpsc::unbounded_channel().1,
                        details: mpsc::unbounded_channel().1,
                        gating: Gating::default(),
                    },
                    &worker,
                    &live,
                ),
            );
            let ask = async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                refreshes.send(pr.clone()).unwrap();
            };
            let (stopped, ()) = tokio::join!(polling, ask);
            assert!(stopped.is_err(), "poll_forever never returns");
            // Nothing else fetches it: it's in no search or notification.
            let github = poller.github();
            assert_eq!(*github.fetched.borrow(), std::slice::from_ref(&pr));
            let at = github.fetched_at.borrow()[0] - start;
            assert_eq!(at.as_secs(), fetched_after, "{limit:?}");
        }
    }

    /// What `poll_forever` needs around a poller, with the paths and
    /// channels a test drives it through.
    struct Polling {
        dir: tempfile::TempDir,
        watcher: ConfigWatcher,
        worker: Worker,
        live: Live,
    }

    impl Polling {
        fn new(poller: &Poller<crate::poll::tests::FakeGithub>) -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            std::fs::write(dir.path().join("config.toml"), "").unwrap();
            let watcher = ConfigWatcher::new(&dir.path().join("config.toml")).unwrap();
            let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
            Self {
                worker: Worker::new(dir.path(), store, poller.config(), "me"),
                live: Live::new(&poller.config_arc(), None),
                dir,
                watcher,
            }
        }

        /// With the sender of its config watcher's events, and the config
        /// file's path.
        fn with_edits(
            poller: &Poller<crate::poll::tests::FakeGithub>,
        ) -> (Self, mpsc::UnboundedSender<Instant>, PathBuf) {
            let (events, watcher) = ConfigWatcher::fake();
            let polling = Self {
                watcher,
                ..Self::new(poller)
            };
            let path = polling.dir.path().join("config.toml");
            (polling, events, path)
        }
    }

    /// A window picked mid-batch is reconciled before the rest of the
    /// batch, which then goes on with nothing dropped; picks made close
    /// together are one reconcile.
    #[tokio::test(start_paused = true)]
    async fn a_window_picked_mid_batch_is_reconciled_before_the_rest() {
        use crate::poll::tests::{FakeGithub, Req, key, poller, snapshot};

        // Four requests' worth, each taking a second.
        let count = u32::try_from(4 * MAX_SUMMARIES).unwrap();
        let prs: Vec<PrKey> = (1..=count).map(|n| key("org/repo", n)).collect();
        let github = FakeGithub::default();
        github.pr_delay.set(Some(Duration::from_secs(1)));
        for pr in &prs {
            github
                .prs
                .borrow_mut()
                .insert(pr.clone(), snapshot(pr, "alice", &[]));
        }
        let mut poller = poller(github);
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        for pr in &prs {
            refreshes.send(pr.clone()).unwrap();
        }
        let config_path = polling.dir.path().join("config.toml");
        let live = &polling.live;
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(30),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                live,
            ),
        );
        let pick = async {
            tokio::time::sleep(Duration::from_millis(2500)).await;
            live.choose_window(Some(WindowChoice::Days(180)));
            tokio::time::sleep(Duration::from_millis(100)).await;
            live.choose_window(Some(WindowChoice::All));
        };
        let (stopped, ()) = tokio::join!(polling_forever, pick);
        assert!(stopped.is_err(), "poll_forever never returns");
        // What GitHub was asked, in order: a reconcile's searches, then a
        // request for a batch of PRs, as `S` and `P`.
        let asked: String = poller
            .github()
            .requests
            .borrow()
            .iter()
            .map(|req| match req {
                Req::Search | Req::Count => 'S',
                Req::Summaries(_) => 'P',
                _ => '?',
            })
            .collect();
        // The startup reconcile (two searches and the two lists' counts),
        // the requests sent before the picks, one reconcile for both
        // picks, then the rest of the queue.
        assert_eq!(asked, "SSSSPPPSSSSP", "{asked}");
        let mut fetched = poller.github().fetched.borrow().clone();
        fetched.sort();
        assert_eq!(fetched, prs);
    }

    /// A loop whose next cycle is always overdue still reloads an edited
    /// config, as the cycle the edit came in ends.
    #[tokio::test(start_paused = true)]
    async fn a_config_edit_is_reloaded_though_the_next_cycle_is_overdue() {
        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let pr = key("org/other", 1);
        let snap = snapshot(&pr, "alice", &[]);
        let github = FakeGithub::default();
        github.prs.borrow_mut().insert(pr.clone(), snap.clone());
        let mut poller = poller(github);
        let every = poller.config().poll.reconcile_interval;
        // Pinned, so each sync refreshes it, which takes as long as the
        // time between syncs.
        poller.github().pr_delay.set(Some(every));
        poller
            .store_mut()
            .record_pinned_summary(&snap, "me", "default", &[], "2026-01-01T00:00:00Z")
            .unwrap();
        let start = Instant::now();
        // Enough that a reload left to chance would miss a cycle.
        let edits = 12;
        let secs = every.as_secs() * (edits + 2);
        let (mut polling, events, path) = Polling::with_edits(&poller);
        poll_for(&mut poller, &mut polling, secs, &[], async |live| {
            let mut config = live.config.subscribe();
            for n in 1..=u32::try_from(edits).unwrap() {
                tokio::time::sleep_until(start + every * n - every / 2).await;
                std::fs::write(
                    &path,
                    format!(
                        "[poll]\nupdated_within_days = {n}\n\
                         [profile.p]\nrepos = [{{ github = \"org\" }}]\n"
                    ),
                )
                .unwrap();
                events.send(Instant::now()).unwrap();
                let reloaded = tokio::time::timeout(every, config.changed()).await;
                assert!(reloaded.is_ok(), "edit {n} isn't reloaded");
                assert_eq!(config.borrow_and_update().poll.updated_within_days, Some(n));
                assert_eq!(Instant::now() - start, every * n, "edit {n}");
            }
        })
        .await;
        // No cycle started between an edit's settling and its reload: each
        // began with its one sync, of two searches.
        let (searches, _) = &*poller.github().searched_at.borrow();
        let cycles: Vec<Instant> = searches.iter().step_by(2).copied().collect();
        assert!(cycles.is_sorted_by(|a, b| a < b), "{cycles:?}");
    }

    /// A config edited mid-batch is reloaded before the rest of the batch,
    /// which then goes on at once with nothing dropped, after a sync if the
    /// config loaded and without one if it didn't.
    #[tokio::test(start_paused = true)]
    async fn a_config_edited_mid_batch_is_reloaded_before_the_rest() {
        use crate::poll::tests::{Req, key};

        let good = "[profile.p]\nrepos = [{ github = \"org\" }]\n";
        for (text, want) in [(good, "SSSSPPPSSSSP"), ("not a config", "SSSSPPPP")] {
            // Four requests' worth, notified rather than asked for on the
            // dashboard: that would ask for their details too, whose
            // retries wake the loop.
            let mut poller = notified(4, "");
            let prs: Vec<PrKey> = (1..=u32::try_from(4 * MAX_SUMMARIES).unwrap())
                .map(|n| key("org/repo", n))
                .collect();
            let start = Instant::now();
            let mut reloaded = None;
            let (mut polling, events, path) = Polling::with_edits(&poller);
            poll_for(&mut poller, &mut polling, 30, &[], async |live| {
                tokio::time::sleep(Duration::from_millis(2500)).await;
                std::fs::write(&path, text).unwrap();
                events.send(Instant::now()).unwrap();
                let mut config = live.config.subscribe();
                let wait = Duration::from_secs(20);
                if tokio::time::timeout(wait, config.changed()).await.is_ok() {
                    reloaded = Some(Instant::now() - start);
                }
            })
            .await;
            let loads = text == good;
            assert_eq!(reloaded, loads.then_some(Duration::from_secs(3)));
            // A sync's searches and the extras' counts as `S`, a request
            // for a batch of PRs as `P`.
            let github = poller.github();
            let asked: String = github
                .requests
                .borrow()
                .iter()
                .map(|req| match req {
                    Req::Search | Req::Count => 'S',
                    Req::Summaries(_) => 'P',
                    _ => '?',
                })
                .collect();
            assert_eq!(asked, want);
            let mut fetched = github.fetched.borrow().clone();
            fetched.sort();
            assert_eq!(fetched, prs);
            // The rest waited for nothing but the reload.
            let last = *github.fetched_at.borrow().last().unwrap() - start;
            assert!(last <= Duration::from_secs(4), "{last:?}");
        }
    }

    /// A long background drain doesn't hold up the reconcile: the poll
    /// loop runs one of its requests a cycle, so a reconcile that falls
    /// due goes between two of them.
    #[tokio::test(start_paused = true)]
    async fn a_long_drain_leaves_room_for_the_reconcile() {
        use sanic_core::pr::{BodyState, Comment, Thread};

        use crate::poll::tests::{FakeGithub, Req, key, poller, snapshot};

        let pr = key("org/other", 1);
        let mut full = snapshot(&pr, "alice", &[]);
        // Three requests' worth of comments summaries left without bodies.
        full.threads.push(Thread {
            id: "t1".into(),
            comments: (0..3 * sanic_github::MAX_BODIES)
                .map(|n| Comment {
                    id: format!("c{n}"),
                    author: "bob".into(),
                    body: format!("body {n}"),
                    created_at: "2026-01-01T00:00:00Z".into(),
                    url: None,
                    by_bot: false,
                    reacted_at: None,
                    published_at: None,
                    reactions: vec![],
                    edited_at: None,
                    body_state: BodyState::Current,
                })
                .collect(),
            ..full.threads[0].clone()
        });
        let mut summary = full.clone();
        for c in summary.threads.iter_mut().flat_map(|t| &mut t.comments) {
            c.body = String::new();
        }
        let github = FakeGithub::default();
        github.prs.borrow_mut().insert(pr.clone(), full);
        let mut poller = poller(github);
        let every = poller.config().poll.reconcile_interval;
        // Each request takes as long as a reconcile cycle.
        poller.github().bodies_delay.set(Some(every));
        // Pinned, so the reconcile keeps it open.
        poller
            .store_mut()
            .record_pinned_summary(&summary, "me", "default", &[], "2026-01-01T00:00:00Z")
            .unwrap();
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let stopped = tokio::time::timeout(
            every * 7 / 2,
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        )
        .await;
        assert!(stopped.is_err(), "poll_forever never returns");
        // A reconcile's searches as `S`, a bodies request as `B`; the
        // pinned PR's summaries aside.
        let asked: String = poller
            .github()
            .requests
            .borrow()
            .iter()
            .filter_map(|req| match req {
                Req::Search | Req::Count => Some('S'),
                Req::Bodies(..) => Some('B'),
                _ => None,
            })
            .collect();
        assert_eq!(asked, "SSSSBSSSSBSSSSBSSSS", "{asked}");
    }

    /// A PR added by URL is fetched and stored pinned, and its triggers
    /// are recorded as the baseline: the scheduler is told it was added,
    /// with none of them, and the poller queues nothing itself.
    #[tokio::test(start_paused = true)]
    async fn by_url_fetch_hands_the_scheduler_no_triggers() {
        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let pr = key("org/other", 7);
        let github = FakeGithub::default();
        let mut snap = snapshot(&pr, "alice", &[]);
        snap.review_requested = true;
        snap.updated_at = Some("2026-01-01T00:00:00Z".into());
        github.prs.borrow_mut().insert(pr.clone(), snap);
        let mut poller = poller(github);
        let mut polling = Polling::new(&poller);
        let (updates, mut updates_rx) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let (reply, answer) = oneshot::channel();
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(30),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let ask = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            tracks.send((pr.clone(), reply)).unwrap();
            answer.await.unwrap()
        };
        let (stopped, answer) = tokio::join!(polling_forever, ask);
        assert!(stopped.is_err(), "poll_forever never returns");
        let Ok(Fetched::Stored(stored)) = answer else {
            panic!("not stored: {answer:?}");
        };
        // It does request a review, which is on record as the baseline.
        assert!(!stored.triggers.is_empty());
        assert!(!poller.store().events().unwrap().is_empty());
        let added = updates_rx.try_recv().unwrap();
        assert_eq!(added.key, pr);
        assert!(added.added && added.triggers.is_empty(), "{added:?}");
        assert!(poller.store().review_runs(&pr).unwrap().is_empty());
        assert!(poller.store().queued_reviews().unwrap().is_empty());
        assert_eq!(poller.store().pinned_prs().unwrap(), [pr]);
    }

    /// A PR already tracked hands the scheduler what changed since its
    /// last refresh, as a refresh would: the fetch records it as known, so
    /// no later refresh sees it again.
    #[tokio::test(start_paused = true)]
    async fn by_url_fetch_of_a_tracked_pr_hands_over_its_triggers() {
        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let pr = key("org/other", 7);
        let github = FakeGithub::default();
        github.prs.borrow_mut().insert(
            pr.clone(),
            PrSnapshot {
                review_requested: true,
                head_sha: "h2".into(),
                ..snapshot(&pr, "alice", &[])
            },
        );
        let mut poller = poller(github);
        poller
            .store_mut()
            .record_whole(&snapshot(&pr, "alice", &[]), "me", "default", &[])
            .unwrap();
        let mut gating = Gating::default();
        let (reply, answer) = oneshot::channel();
        let (updates, mut updates_rx) = mpsc::unbounded_channel();
        serve_track(&mut poller, (pr.clone(), reply), &mut gating, &updates)
            .await
            .unwrap();
        assert!(matches!(answer.await.unwrap(), Ok(Fetched::Stored(_))));
        let added = updates_rx.try_recv().unwrap();
        assert!(added.added, "{added:?}");
        assert!(
            added
                .triggers
                .iter()
                .any(|t| matches!(t, Trigger::ReviewRequested { .. })),
            "{added:?}"
        );
    }

    /// A sync whose searches fail isn't recorded as finished: the status
    /// says it failed, with the error's gist, until a sync finishes.
    #[tokio::test(start_paused = true)]
    async fn a_failed_sync_stands_in_the_status_until_one_finishes() {
        use crate::poll::tests::{FakeGithub, poller};

        let github = FakeGithub::default();
        github.search_failures.set(1);
        let mut poller = poller(github);
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let syncs = polling.live.syncs.clone();
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(30),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let watch = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let failed = syncs.status();
            syncs.ask(true);
            tokio::time::sleep(Duration::from_secs(5)).await;
            (failed, syncs.status())
        };
        let (stopped, (failed, after)) = tokio::join!(polling_forever, watch);
        assert!(stopped.is_err(), "poll_forever never returns");
        let SyncStatus::Failed { why, synced: None } = &failed else {
            panic!("not failed: {failed:?}");
        };
        assert!(why.contains("connection reset"), "{why}");
        assert!(matches!(after, SyncStatus::Synced(_)), "{after:?}");
    }

    /// A rate limit on the listing of your teams puts the first sync off
    /// until they've been listed, as the pause ends, and loses no request a
    /// teammate's review cleared, though no teams were ever saved.
    #[tokio::test(start_paused = true)]
    async fn rate_limited_teams_are_listed_before_the_sync_they_put_off() {
        use sanic_core::pr::{ReviewState, TeamRef};
        use sanic_core::reviewers::ClearedBy;

        use crate::poll::tests::{FakeGithub, asks_your_team, key, poller, reviewed};

        let pr = key("org/loops", 2);
        let cleared = reviewed(asks_your_team(&pr), "sonic", ReviewState::Commented);
        let mut github = FakeGithub::default();
        github.teams = vec![TeamRef::new("org", "rings")];
        github.teams_rate_limit.set(Some(Duration::from_secs(60)));
        github.prs.borrow_mut().insert(pr.clone(), cleared.clone());
        let mut poller = poller(github);
        let mut stored = cleared.clone();
        stored.asked_at = Some(cleared.request_events[0].at.clone());
        poller
            .store_mut()
            .record_summary(&stored, "me", "default", &[])
            .unwrap();
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let syncs = polling.live.syncs.clone();
        let start = Instant::now();
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(90),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let ask = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            // Unforced, a sync brings no extras of its own; both wait.
            syncs.ask(false);
            refreshes.send(pr.clone()).unwrap();
        };
        let (stopped, ()) = tokio::join!(polling_forever, ask);
        assert!(stopped.is_err(), "poll_forever never returns");
        let github = poller.github();
        let (searches, counts) = &*github.searched_at.borrow();
        let first = |at: &[Instant]| at.first().map(|at| (*at - start).as_secs());
        assert_eq!(first(counts), Some(60), "the extras");
        assert_eq!(first(searches), Some(60), "the sync");
        assert!(poller.teams().contains(&TeamRef::new("org", "rings")));
        let owed = poller.store().owed_review(&pr, "me").unwrap().unwrap();
        assert_eq!(owed.request_cleared, Some(ClearedBy::Teammate));
    }

    /// The preferred teams come after the first sync's search, so a rate
    /// limit on them delays neither it nor the reviews that
    /// `auto_review_authors` lets through, and only they run again once it's
    /// over.
    #[tokio::test(start_paused = true)]
    async fn rate_limited_preferred_teams_hold_back_nothing_else() {
        use crate::poll::tests::{FakeGithub, config_with, poller};

        let (backend, rings) = (TeamRef::new("org", "backend"), TeamRef::new("org", "rings"));
        let github = FakeGithub::default();
        for (team, login) in [(&backend, "sonic"), (&rings, "tails")] {
            let logins = vec![login.to_owned()];
            github.members.borrow_mut().insert(team.clone(), logins);
        }
        *github.members_rate_limit.borrow_mut() = Some((rings.clone(), 1));
        let mut poller = poller(github);
        poller.set_config(config_with(
            "[review_requests]\npreferred_authors = [\"org/rings\"]\n\
             [runner]\nauto_review_authors = [\"org/backend\"]\n",
        ));
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let start = Instant::now();
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(90),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let watch = async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            assert!(polling.live.pause_left().is_some());
            let manual = polling.live.manual_reviews.borrow();
            let preferred = polling.live.preferred_authors.borrow();
            (manual.members.clone(), preferred.members.clone())
        };
        let (stopped, (members, preferred)) = tokio::join!(polling_forever, watch);
        assert!(stopped.is_err(), "poll_forever never returns");
        assert!(members.contains_key(&backend), "{members:?}");
        assert!(preferred.is_empty(), "{preferred:?}");

        let preferred = polling.live.preferred_authors.borrow();
        assert!(preferred.members.contains_key(&rings), "{preferred:?}");
        let github = poller.github();
        let (searches, counts) = &*github.searched_at.borrow();
        let all_at_first = |at: &[Instant]| !at.is_empty() && at.iter().all(|at| *at == start);
        assert!(all_at_first(searches), "the sync: {searches:?}");
        assert!(all_at_first(counts), "the extras: {counts:?}");
    }

    /// Runs `poll_forever` on `poller` for `secs`, with refreshes of `prs`
    /// asked for as it starts, and `watch` beside it.
    async fn poll_for<T>(
        poller: &mut Poller<crate::poll::tests::FakeGithub>,
        polling: &mut Polling,
        secs: u64,
        prs: &[PrKey],
        watch: impl AsyncFnOnce(&Live) -> T,
    ) -> T {
        let (updates, _updates) = mpsc::unbounded_channel();
        let (refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        for pr in prs {
            refreshes.send(pr.clone()).unwrap();
        }
        let config_path = polling.dir.path().join("config.toml");
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(secs),
            poll_forever(
                poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let (stopped, watched) = tokio::join!(polling_forever, watch(&polling.live));
        assert!(stopped.is_err(), "poll_forever never returns");
        watched
    }

    /// The preferred teams' members show before the queued PRs, which can
    /// take long, are refreshed.
    #[tokio::test(start_paused = true)]
    async fn preferred_teams_are_fetched_before_the_queued_prs() {
        use crate::poll::tests::{FakeGithub, config_with, key, poller, snapshot};

        let pr = key("org/loops", 1);
        let github = FakeGithub::default();
        github.pr_delay.set(Some(Duration::from_secs(20)));
        let logins = vec!["tails".to_owned()];
        let rings = TeamRef::new("org", "rings");
        github.members.borrow_mut().insert(rings, logins);
        let asked = snapshot(&pr, "tails", &[]);
        github.prs.borrow_mut().insert(pr.clone(), asked);
        let mut poller = poller(github);
        poller.set_config(config_with(
            "[review_requests]\npreferred_authors = [\"org/rings\"]\n",
        ));
        let mut polling = Polling::new(&poller);
        let start = Instant::now();
        let prs = std::slice::from_ref(&pr);
        let early = poll_for(&mut poller, &mut polling, 30, prs, async |live| {
            tokio::time::sleep(Duration::from_secs(5)).await;
            live.preferred_authors.borrow().contains("tails")
        })
        .await;
        assert!(early, "not until the PR was refreshed");
        let fetched = poller.github().fetched_at.borrow()[0] - start;
        assert_eq!(fetched.as_secs(), 20);
    }

    /// A preferred team that's rate limited at every try leaves the queued
    /// PRs to be refreshed as the first pause ends.
    #[tokio::test(start_paused = true)]
    async fn a_preferred_team_always_rate_limited_does_not_starve_the_queue() {
        use crate::poll::tests::{FakeGithub, config_with, key, poller, snapshot};

        let pr = key("org/loops", 1);
        let github = FakeGithub::default();
        let rings = TeamRef::new("org", "rings");
        *github.members_rate_limit.borrow_mut() = Some((rings, u32::MAX));
        let asked = snapshot(&pr, "tails", &[]);
        github.prs.borrow_mut().insert(pr.clone(), asked);
        let mut poller = poller(github);
        poller.set_config(config_with(
            "[review_requests]\npreferred_authors = [\"org/rings\"]\n",
        ));
        let mut polling = Polling::new(&poller);
        let start = Instant::now();
        poll_for(&mut poller, &mut polling, 150, &[pr], async |_| ()).await;
        let github = poller.github();
        let fetched = github.fetched_at.borrow().first().map(|at| *at - start);
        assert_eq!(fetched, Some(Duration::from_mins(1)));
    }

    /// A lookup of a preferred team that never answers doesn't keep the
    /// queued PRs from being refreshed, and leaves the known members.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_preferred_team_does_not_hold_up_the_queue() {
        use crate::poll::tests::{FakeGithub, config_with, key, poller, snapshot};

        let pr = key("org/loops", 1);
        let github = FakeGithub::default();
        github.members_delay.set(Some(Duration::from_hours(1)));
        let asked = snapshot(&pr, "tails", &[]);
        github.prs.borrow_mut().insert(pr.clone(), asked);
        let rings = TeamRef::new("org", "rings");
        let known = HashMap::from([(rings, HashSet::from(["tails".to_owned()]))]);
        let known = Arc::new(known);
        let mut poller = poller(github).with_preferred_members(Arc::clone(&known));
        poller.set_config(config_with(
            "[review_requests]\npreferred_authors = [\"org/rings\"]\n",
        ));
        let mut polling = Polling::new(&poller);
        polling.live.set_preferred_members(&known);
        let start = Instant::now();
        poll_for(&mut poller, &mut polling, 60, &[pr], async |_| ()).await;
        let fetched = poller.github().fetched_at.borrow();
        let fetched = fetched.first().map(|at| *at - start);
        assert_eq!(fetched, Some(PREFERRED_LIMIT));
        assert!(polling.live.preferred_authors.borrow().contains("tails"));
    }

    /// A sync whose queued PRs wait for the pause of a rate limit that a
    /// preferred team hit isn't a finished one.
    #[tokio::test(start_paused = true)]
    async fn a_sync_a_preferred_teams_rate_limit_stops_is_not_done() {
        use crate::poll::tests::{FakeGithub, config_with, key, poller, snapshot};

        // With no PR for the limit to hold up, the sync is done.
        for (queued, done) in [(true, false), (false, true)] {
            let pr = key("org/loops", 1);
            let github = FakeGithub::default();
            let rings = TeamRef::new("org", "rings");
            *github.members_rate_limit.borrow_mut() = Some((rings, 1));
            let pinned = snapshot(&pr, "tails", &[]);
            github.prs.borrow_mut().insert(pr.clone(), pinned.clone());
            let mut poller = poller(github);
            poller.set_config(config_with(
                "[review_requests]\npreferred_authors = [\"org/rings\"]\n",
            ));
            if queued {
                poller
                    .store_mut()
                    .record_pinned_summary(&pinned, "me", "default", &[], "2026-01-01T00:00:00Z")
                    .unwrap();
            }
            let mut polling = Polling::new(&poller);
            let status = poll_for(&mut poller, &mut polling, 70, &[], async |live| {
                tokio::time::sleep(Duration::from_secs(65)).await;
                live.syncs.status()
            })
            .await;
            assert_eq!(matches!(status, SyncStatus::Synced(_)), done, "{status:?}");
            assert_eq!(
                poller.github().fetched_at.borrow().len(),
                usize::from(queued)
            );
        }
    }

    /// What the preferred teams' lookup spends isn't in the cost of the sync
    /// it runs in.
    #[tokio::test(start_paused = true)]
    async fn preferred_teams_are_left_out_of_a_syncs_cost() {
        use crate::poll::tests::{FakeGithub, config_with, poller};

        let github = FakeGithub::default();
        let quota = sanic_github::Quota {
            limit: 5000,
            remaining: 4000,
            used: 1000,
            reset: 4_000_000_000,
        };
        github.budget.note("core", quota);
        let budget = github.budget.clone();
        let mut poller = poller(github);
        poller.set_config(config_with(
            "[review_requests]\npreferred_authors = [\"org/rings\"]\n",
        ));
        let mut polling = Polling::new(&poller);
        polling.live.syncs = Syncs::new(poller.config(), budget.clone(), Arc::new(SystemClock));
        poll_for(&mut poller, &mut polling, 5, &[], async |_| ()).await;
        assert!(budget.quota("core").unwrap().used > quota.used);
        assert_eq!(polling.live.syncs.cost("core"), Some(0));
    }

    /// The members an earlier `serve` fetched show from the start, stay
    /// through a failed lookup, and go once GitHub hides the team. They let
    /// nobody's PR through, even in a team `auto_review_authors` names too.
    #[tokio::test(start_paused = true)]
    async fn stored_preferred_members_show_at_once_and_let_nobody_through() {
        use crate::poll::tests::{FakeGithub, config_with, poller_over};

        let rings = TeamRef::new("org", "rings");
        let store = Store::open_in_memory().unwrap();
        let members = HashMap::from([(rings.clone(), HashSet::from(["tails".to_owned()]))]);
        store.set_preferred_members(&members).unwrap();
        let config = config_with(
            "[review_requests]\npreferred_authors = [\"org/rings\"]\n\
             [runner]\nauto_review_authors = [\"org/rings\"]\n",
        );
        // Both settings' lookups fail.
        let github = FakeGithub::default();
        github.members_down.set(true);
        let poller = poller_over(github, store, config);
        let live = Live::from_store(&poller.config_arc(), poller.store()).unwrap();
        assert!(live.preferred_authors.borrow().contains("tails"));
        assert!(live.manual_reviews.borrow().members.is_empty());

        let preferred = Arc::clone(&live.preferred_authors.borrow().members);
        let mut poller = poller.with_preferred_members(preferred);
        assert!(poller.members().is_empty());
        let mut polling = Polling::new(&poller);
        polling.live = live;
        poll_for(&mut poller, &mut polling, 5, &[], async |_| ()).await;
        let live = &polling.live;
        assert!(live.preferred_authors.borrow().contains("tails"));
        assert!(live.manual_reviews.borrow().members.is_empty());
        assert!(poller.members().is_empty());
        assert_eq!(poller.store().preferred_members().unwrap(), members);

        poller.github().members_down.set(false);
        poll_for(&mut poller, &mut polling, 5, &[], async |_| ()).await;
        assert!(!polling.live.preferred_authors.borrow().contains("tails"));
        let hidden = HashMap::from([(rings, HashSet::new())]);
        assert_eq!(poller.store().preferred_members().unwrap(), hidden);
    }

    #[test]
    fn unreadable_stored_preferred_members_do_not_keep_serve_from_starting() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_poll_state("preferred_authors.members", "{")
            .unwrap();
        assert!(store.preferred_members().is_err());
        let live = Live::from_store(&Arc::new(test_config()), &store).unwrap();
        assert!(live.preferred_authors.borrow().members.is_empty());
    }

    const PREFERS_RINGS: &str = "[review_requests]\npreferred_authors = [\"org/rings\"]\n";
    const PREFERS_LOOPS: &str = "[review_requests]\npreferred_authors = [\"org/loops\"]\n\
                                 [profile.default]\nrepos = [{ github = \"org\" }]\n";

    /// A poller with `count` requests' worth of PRs notified, each request
    /// taking a second, two teams and `extra` in its config.
    fn notified(count: usize, extra: &str) -> Poller<crate::poll::tests::FakeGithub> {
        use sanic_github::Notification;

        use crate::poll::tests::{FakeGithub, config_with, key, poller, snapshot};

        let mut github = FakeGithub::default();
        github.pr_delay.set(Some(Duration::from_secs(1)));
        for n in 1..=u32::try_from(count * MAX_SUMMARIES).unwrap() {
            let pr = key("org/repo", n);
            let snap = snapshot(&pr, "alice", &[]);
            github.prs.borrow_mut().insert(pr.clone(), snap);
            github.notifications.push(Notification {
                id: n.to_string(),
                reason: "comment".into(),
                updated_at: "2026-09-20T00:00:00Z".into(),
                pr: Some(pr),
            });
        }
        for (team, login) in [("rings", "tails"), ("loops", "sonic")] {
            let logins = vec![login.to_owned()];
            let team = TeamRef::new("org", team);
            github.members.borrow_mut().insert(team, logins);
        }
        let mut poller = poller(github);
        poller.set_config(config_with(extra));
        poller
    }

    /// The names of the teams looked up, and the seconds after `start`.
    fn lookups(
        poller: &Poller<crate::poll::tests::FakeGithub>,
        start: Instant,
    ) -> Vec<(String, u64)> {
        let looked_up = poller.github().looked_up.borrow();
        let since = |at: &Instant| (*at - start).as_secs();
        looked_up
            .iter()
            .map(|(team, at)| (team.to_string(), since(at)))
            .collect()
    }

    /// A team an edit names mid-batch is looked up as the config reloads,
    /// before the rest of the batch.
    #[tokio::test(start_paused = true)]
    async fn a_newly_preferred_team_is_fetched_right_after_the_reload() {
        let mut poller = notified(4, PREFERS_RINGS);
        let (mut polling, events, path) = Polling::with_edits(&poller);
        let start = Instant::now();
        let shown = poll_for(&mut poller, &mut polling, 30, &[], async |live| {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            std::fs::write(&path, PREFERS_LOOPS).unwrap();
            events.send(Instant::now()).unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            live.preferred_authors.borrow().contains("sonic")
        })
        .await;
        assert!(shown, "not until the batch was over");
        assert_eq!(
            lookups(&poller, start),
            [("org/rings".into(), 0), ("org/loops".into(), 2)]
        );
        let last = *poller.github().fetched_at.borrow().last().unwrap() - start;
        assert!(last > Duration::from_secs(2), "{last:?}");
    }

    /// An edit that settles while the extras run is loaded before the
    /// preferred teams are looked up, so the old ones never are.
    #[tokio::test(start_paused = true)]
    async fn a_config_edit_before_the_preferred_lookup_leaves_one_lookup() {
        let auto = "[runner]\nauto_review_authors = [\"org/backend\"]\n";
        let mut poller = notified(1, &format!("{PREFERS_RINGS}{auto}"));
        // The extras look up `org/backend`.
        poller
            .github()
            .members_delay
            .set(Some(Duration::from_secs(5)));
        let (mut polling, events, path) = Polling::with_edits(&poller);
        let start = Instant::now();
        poll_for(&mut poller, &mut polling, 30, &[], async |_| {
            tokio::time::sleep(Duration::from_secs(1)).await;
            std::fs::write(&path, PREFERS_LOOPS).unwrap();
            events.send(Instant::now()).unwrap();
        })
        .await;
        assert_eq!(
            lookups(&poller, start),
            [("org/backend".into(), 5), ("org/loops".into(), 10)]
        );
        assert_eq!(poller.github().fetched.borrow().len(), MAX_SUMMARIES);
    }

    /// A lookup that a rate limit put after the queued PRs stays after them
    /// when an edit that doesn't load stops the batch.
    #[tokio::test(start_paused = true)]
    async fn an_interrupted_batch_still_goes_before_a_put_off_lookup() {
        let mut poller = notified(4, PREFERS_RINGS);
        let rings = TeamRef::new("org", "rings");
        // Its pause lasts a minute.
        *poller.github().members_rate_limit.borrow_mut() = Some((rings, 1));
        let (mut polling, events, path) = Polling::with_edits(&poller);
        let start = Instant::now();
        poll_for(&mut poller, &mut polling, 90, &[], async |_| {
            tokio::time::sleep(Duration::from_millis(61_500)).await;
            std::fs::write(&path, "not a config").unwrap();
            events.send(Instant::now()).unwrap();
        })
        .await;
        let last = *poller.github().fetched_at.borrow().last().unwrap() - start;
        assert_eq!(
            lookups(&poller, start),
            [("org/rings".into(), last.as_secs())]
        );
    }

    /// A sync whose PRs an edit that doesn't load leaves queued goes on
    /// until they're refreshed; one that loads begins another.
    #[tokio::test(start_paused = true)]
    async fn a_sync_a_config_edit_stops_is_not_done_until_its_prs_are() {
        for (text, done_at) in [("not a config", 4), (PREFERS_LOOPS, 4)] {
            let mut poller = notified(4, "");
            let (mut polling, events, path) = Polling::with_edits(&poller);
            let start = Instant::now();
            let done = poll_for(&mut poller, &mut polling, 30, &[], async |live| {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                std::fs::write(&path, text).unwrap();
                events.send(Instant::now()).unwrap();
                while !matches!(live.syncs.status(), SyncStatus::Synced(_)) {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Instant::now() - start
            })
            .await;
            assert_eq!(done.as_secs(), done_at, "{text}");
        }
    }

    /// While a rate limit pauses polling, adding a PR is refused at once,
    /// with the wait, rather than held.
    #[tokio::test(start_paused = true)]
    async fn by_url_track_is_refused_at_once_while_a_rate_limit_pauses_polling() {
        use crate::poll::tests::{FakeGithub, key, poller};

        let github = FakeGithub::default();
        github.rate_limit.set(Some(Duration::from_secs(60)));
        let mut poller = poller(github);
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let (reply, answer) = oneshot::channel();
        let start = Instant::now();
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(30),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let ask = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            tracks.send((key("org/other", 7), reply)).unwrap();
            let answer = answer.await.unwrap();
            (answer, Instant::now() - start)
        };
        let (_, (answer, at)) = tokio::join!(polling_forever, ask);
        let Ok(Fetched::RateLimited(wait)) = answer else {
            panic!("not refused: {answer:?}");
        };
        assert_eq!(at.as_secs(), 5);
        assert_eq!(wait.as_secs(), 55);
        assert!(poller.github().fetched.borrow().is_empty());
        assert!(poller.store().pinned_prs().unwrap().is_empty());
    }

    /// Every reconcile refreshes the pinned PRs, whatever their age and
    /// though no search finds them, and they stay pinned and open.
    #[tokio::test(start_paused = true)]
    async fn by_url_reconcile_refreshes_pinned_prs() {
        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let pr = key("org/other", 7);
        let github = FakeGithub::default();
        let mut snap = snapshot(&pr, "alice", &[]);
        snap.updated_at = Some("2026-01-01T00:00:00Z".into());
        github.prs.borrow_mut().insert(pr.clone(), snap.clone());
        let mut poller = poller(github);
        poller
            .store_mut()
            .record_whole_pinned(&snap, "me", "default", &[], "2026-09-20T00:00:00Z")
            .unwrap();
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let stopped = tokio::time::timeout(
            Duration::from_secs(5),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        )
        .await;
        assert!(stopped.is_err(), "poll_forever never returns");
        assert_eq!(*poller.github().fetched.borrow(), std::slice::from_ref(&pr));
        assert_eq!(
            poller.store().pinned_prs().unwrap(),
            std::slice::from_ref(&pr)
        );
        assert!(poller.store().owed_review(&pr, "me").unwrap().is_some());
    }

    /// A review started by hand on a PR added by URL, whose head nothing
    /// has checked yet, goes to the checker, not the worker; once checked
    /// it starts.
    #[tokio::test]
    async fn by_url_review_now_waits_for_a_pending_head_check() {
        let (unchecked, checked) = (key(), PrKey { number: 8, ..key() });
        let mut store = Store::open_in_memory().unwrap();
        for pr in [&unchecked, &checked] {
            let mut snap = pr_snapshot(pr);
            snap.review_requested = false;
            store
                .record_whole_pinned(&snap, "me", "default", &[], "2026-09-20T00:00:00Z")
                .unwrap();
        }
        store.record_check(&checked, "b1", "h1", Ok(&[])).unwrap();
        let store = Mutex::new(store);
        let (start, mut begun) = mpsc::unbounded_channel();
        let (checks, mut checking) = mpsc::unbounded_channel();
        let starter = Starter {
            manual: watch::channel(ManualReviews::default()).1,
            start,
            checks,
            runs: mpsc::unbounded_channel().0,
            skips: watch::channel(SkipRules::default()).1,
        };

        review_now(
            &unchecked,
            None,
            Start::Past(&Shown::default()),
            &store,
            &starter,
        );
        assert!(begun.try_recv().is_err(), "started before its check");
        let sent = checking.try_recv().expect("sent to the checker");
        assert_eq!(sent.request.key, unchecked);

        review_now(
            &checked,
            None,
            Start::Past(&Shown::default()),
            &store,
            &starter,
        );
        assert_eq!(begun.try_recv().unwrap().request.key, checked);
        assert!(checking.try_recv().is_err());
    }

    /// A rate limit part way through a request's PRs keeps the PRs it
    /// stopped queued, at their priority, and sends nothing more. A merged
    /// PR past it needed nothing more from GitHub, so it isn't.
    #[tokio::test]
    async fn a_rate_limit_mid_request_keeps_the_rest_queued() {
        use crate::poll::tests::{FakeGithub, Req, key, poller, snapshot};

        let count = u32::try_from(MAX_SUMMARIES + 5).unwrap();
        let prs: Vec<PrKey> = (1..=count).map(|n| key("org/repo", n)).collect();
        let github = FakeGithub::default();
        for pr in &prs {
            github
                .prs
                .borrow_mut()
                .insert(pr.clone(), snapshot(pr, "alice", &[]));
        }
        github.pr_rate_limit.set(Some((3, Duration::from_secs(30))));
        let merged = prs[5].clone();
        github.closed.borrow_mut().insert(merged.clone(), true);
        let mut poller = poller(github);
        let mut pending = RefreshQueue::default();
        pending.extend(prs[..2].to_vec(), Priority::Requested);
        pending.extend(prs[2..].to_vec(), Priority::Involved);
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let (updates, _updates) = mpsc::unbounded_channel();
        let live = Live::new(&poller.config_arc(), None);
        let Queued { backoff, .. } = refresh_queued(
            &mut poller,
            &mut pending,
            &mut Asks {
                refreshes: &mut asked,
                tracks: &mut tracked,
                intakes: &mut intakes,
                previews: &mut limits,
                summaries: mpsc::unbounded_channel().1,
                details: mpsc::unbounded_channel().1,
                gating: Gating::default(),
            },
            &mut HashSet::new(),
            &updates,
            &live,
            || false,
        )
        .await
        .unwrap();
        assert_eq!(backoff, Some(Duration::from_secs(30)));
        assert_eq!(
            *poller.github().requests.borrow(),
            [Req::Summaries(prs[..MAX_SUMMARIES].to_vec())]
        );
        let mut left: Vec<(PrKey, Priority)> = std::iter::from_fn(|| pending.pop()).collect();
        left.sort();
        let mut want: Vec<(PrKey, Priority)> = prs[3..]
            .iter()
            .filter(|pr| **pr != merged)
            .map(|pr| (pr.clone(), Priority::Involved))
            .collect();
        want.sort();
        assert_eq!(left, want);
        // Remembered as found closed, as it would be alone.
        assert!(poller.store().closed_at(&merged).unwrap().is_some());
    }

    /// A refresh asked for while a batch is queued goes next, not after it.
    #[tokio::test]
    async fn asked_refreshes_jump_a_queued_batch() {
        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let (batch, asked_for) = ([key("org/a", 1), key("org/b", 2)], key("org/c", 3));
        let github = FakeGithub::default();
        for pr in batch.iter().chain([&asked_for]) {
            github
                .prs
                .borrow_mut()
                .insert(pr.clone(), snapshot(pr, "alice", &[]));
        }
        let mut poller = poller(github);
        let mut pending = RefreshQueue::default();
        pending.extend(batch.clone(), Priority::Involved);
        let (refreshes, mut asked) = mpsc::unbounded_channel();
        refreshes.send(asked_for.clone()).unwrap();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let (updates, _updates) = mpsc::unbounded_channel();
        let live = Live::new(&poller.config_arc(), None);
        refresh_queued(
            &mut poller,
            &mut pending,
            &mut Asks {
                refreshes: &mut asked,
                tracks: &mut tracked,
                intakes: &mut intakes,
                previews: &mut limits,
                summaries: mpsc::unbounded_channel().1,
                details: mpsc::unbounded_channel().1,
                gating: Gating::default(),
            },
            &mut HashSet::new(),
            &updates,
            &live,
            || false,
        )
        .await
        .unwrap();
        let fetched = poller.github().fetched.borrow();
        assert_eq!(fetched.first(), Some(&asked_for), "{fetched:?}");
        assert_eq!(fetched.len(), 3);
    }

    /// A refresh that finds a PR merged or its head approved drops its
    /// queued review.
    #[tokio::test]
    async fn refreshes_supersede_reviews_gone_stale() {
        use sanic_core::pr::{Review, ReviewState};

        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let prs = [key("org/a", 1), key("org/b", 2), key("org/c", 3)];
        let github = FakeGithub::default();
        for pr in &prs {
            let mut snap = snapshot(pr, "alice", &[]);
            snap.review_requested = true;
            github.prs.borrow_mut().insert(pr.clone(), snap);
        }
        let mut poller = poller(github);
        let (updates, _updates) = mpsc::unbounded_channel();
        let live = Live::new(&poller.config_arc(), None);
        let refresh = async |poller: &mut Poller<_>| {
            let mut pending = RefreshQueue::default();
            pending.extend(prs.clone(), Priority::Involved);
            let (mut asked, mut tracked, mut intakes, mut limits) = (
                mpsc::unbounded_channel().1,
                mpsc::unbounded_channel().1,
                mpsc::unbounded_channel().1,
                mpsc::unbounded_channel().1,
            );
            refresh_queued(
                poller,
                &mut pending,
                &mut Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &mut HashSet::new(),
                &updates,
                &live,
                || false,
            )
            .await
            .unwrap();
        };
        refresh(&mut poller).await;
        let runs: Vec<QueuedRun> = prs
            .iter()
            .map(|pr| {
                let store = poller.store_mut();
                let req = store.review_request(pr).unwrap().unwrap();
                store.queue_review(&req).unwrap().unwrap()
            })
            .collect();

        poller.github().prs.borrow_mut().remove(&prs[0]);
        poller
            .github()
            .prs
            .borrow_mut()
            .get_mut(&prs[1])
            .unwrap()
            .reviews
            .push(Review {
                id: "r1".into(),
                author: "bob".into(),
                state: ReviewState::Approved,
                body: String::new(),
                submitted_at: "2026-01-02T00:00:00Z".into(),
                commit: Some("h1".into()),
                by_bot: false,
            });
        refresh(&mut poller).await;
        let status = |run: &QueuedRun| poller.store().run(run.id).unwrap().unwrap().status;
        assert_eq!(status(&runs[0]), "superseded");
        assert_eq!(status(&runs[1]), "superseded");
        assert_eq!(status(&runs[2]), "queued");
    }

    #[test]
    fn the_dashboard_adds_skip_titles_and_picks_windows_and_local_actions() {
        use sanic_web::Control as _;

        let dir = tempfile::TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        let text = "# Mine.\n[profile.default] # the org\nrepos = [{ github = \"org\" }]\n";
        std::fs::write(&config_path, text).unwrap();
        let config = Arc::new(Config::parse(text, dir.path(), &VcsResolver).unwrap());
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let control = idle_control(dir.path(), &store, &config, mpsc::unbounded_channel().0);
        assert!(control.add_skip_title("build(deps)*", None).unwrap());
        assert!(!control.add_skip_title("build(deps)*", None).unwrap());
        assert!(control.add_skip_title("wip*", Some("default")).unwrap());
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "# Mine.\n[profile.default] # the org\nrepos = [{ github = \"org\" }]\n\
             skip_titles = [\"wip*\"]\n\n[review_requests]\nskip_titles = [\"build(deps)*\"]\n"
        );
        assert!(control.add_skip_title("x*", Some("nope")).is_err());

        // Manual reviews are switched in `[runner]`, for the reload to
        // pick up.
        assert!(control.set_manual_reviews(false).unwrap().unwrap());
        assert!(!control.set_manual_reviews(false).unwrap().unwrap());
        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            text.ends_with("\n[runner]\nmanual_reviews = false\n"),
            "{text}"
        );
        // A config that doesn't load, as the reload would find it, is left
        // alone, with why.
        for (from, to, why) in [
            (
                "manual_reviews = false",
                "manual_reviews = \"no\"",
                "manual_reviews",
            ),
            (
                "[runner]",
                "[poll]\nreconcile_secs = 0\n[runner]",
                "reconcile_secs",
            ),
        ] {
            let broken = text.replace(from, to);
            std::fs::write(&config_path, &broken).unwrap();
            let refused = control.set_manual_reviews(true).unwrap().unwrap_err();
            assert!(refused.to_string().contains(why), "{refused}");
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), broken);
        }
        std::fs::write(&config_path, &text).unwrap();
        let reloaded = Config::parse(&text, dir.path(), &VcsResolver).unwrap();
        let mut manual = control.live.manual_reviews.subscribe();
        control.live.publish(&reloaded);
        assert!(manual.has_changed().unwrap());
        assert!(!manual.borrow_and_update().runner);
        // A reload that leaves it as it was doesn't say it changed.
        control.live.publish(&reloaded);
        assert!(!manual.has_changed().unwrap());

        // The confirmation setting is switched in `[dashboard]`, and the
        // reload publishes it, once.
        assert!(control.set_confirm_local_actions(false).unwrap().unwrap());
        assert!(!control.set_confirm_local_actions(false).unwrap().unwrap());
        let edited = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            edited.ends_with("\n[dashboard]\nconfirm_local_actions = false\n"),
            "{edited}"
        );
        let mut confirm = control.live.confirm_local_actions.subscribe();
        assert!(*confirm.borrow_and_update());
        let reloaded = Config::parse(&edited, dir.path(), &VcsResolver).unwrap();
        control.live.publish(&reloaded);
        assert!(confirm.has_changed().unwrap());
        assert!(!*confirm.borrow_and_update());
        control.live.publish(&reloaded);
        assert!(!confirm.has_changed().unwrap());
        std::fs::write(&config_path, &text).unwrap();

        // A recency window picked there is stored, and followed by the
        // lists and the poller, until it's reset; the config is untouched.
        let before = std::fs::read_to_string(&config_path).unwrap();
        let mut window = control.live.recency.subscribe();
        control.set_window(Some(WindowChoice::Days(180))).unwrap();
        assert!(window.has_changed().unwrap());
        assert_eq!(window.borrow_and_update().days(), Some(180));
        assert_eq!(*control.live.window.borrow(), Some(180));
        assert_eq!(
            store.lock().unwrap().window_choice().unwrap(),
            Some(WindowChoice::Days(180))
        );
        control.set_window(None).unwrap();
        assert_eq!(*control.live.window.borrow(), Some(14));
        assert_eq!(store.lock().unwrap().window_choice().unwrap(), None);
        // Only a change prompts a reconcile: not the same pick again, nor
        // a config reload that leaves the window as it was.
        window.mark_unchanged();
        control.set_window(None).unwrap();
        control.live.publish(&config);
        assert!(!window.has_changed().unwrap());
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);
    }

    #[test]
    fn regenerating_starts_the_new_run_past_any_hold() {
        let dir = tempfile::TempDir::new().unwrap();
        let key = key();
        let mut store = store_with_pr(&key);
        let source = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        store.claim_run(source.id).unwrap();
        let result = sanic_core::run::ReviewResult {
            summary: "s".into(),
            summary_note: None,
            verdict: sanic_core::run::Verdict::None,
            comments: vec![],
            session_id: Some("sess".into()),
            transcript_path: "t".into(),
            resumed_from: None,
        };
        store.finish_review(source.id, &result).unwrap();
        let store = Mutex::new(store);
        let (started, mut started_rx) = mpsc::unbounded_channel();

        let id = regenerate(
            &store,
            dir.path(),
            &started,
            (source.id, None),
            "be terser",
            &Shown::default(),
        )
        .unwrap()
        .unwrap();
        let run = started_rx.try_recv().unwrap();
        assert_eq!(run.id, id);
        assert_eq!(run.revision.unwrap().instruction, "be terser");
        // Refusals come back as such, with nothing started.
        assert_eq!(
            regenerate(
                &store,
                dir.path(),
                &started,
                (source.id, None),
                "again",
                &Shown::default()
            )
            .unwrap(),
            Err(Refusal::Underway { run: id })
        );
        std::fs::create_dir_all(sanic_runner::chat::worktree_path(dir.path(), source.id)).unwrap();
        assert_eq!(
            regenerate(
                &store,
                dir.path(),
                &started,
                (source.id, None),
                "again",
                &Shown::default()
            )
            .unwrap(),
            Err(Refusal::WorktreeInUse)
        );
        assert!(started_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_reload_fetches_the_reference_repositories_it_adds() {
        use crate::poll::tests::{FakeGithub, poller};

        let dir = tempfile::TempDir::new().unwrap();
        let bare = dir.path().join("github/quodlibetor/tornado.git");
        std::fs::create_dir_all(&bare).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(&bare)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "--bare", "-b", "main"]);
        // The empty tree, which git always has.
        let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        git(&["hash-object", "-t", "tree", "-w", "/dev/null"]);
        let commit = git(&["commit-tree", "-m", "one", tree]);
        git(&["update-ref", "refs/heads/main", &commit]);

        let mut poller = poller(FakeGithub::default());
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let worker = Worker::new(dir.path(), Arc::clone(&store), poller.config(), "me");
        let live = Live::new(&poller.config_arc(), None);
        let config_path = dir.path().join("config.toml");
        let github = dir.path().join("github").display().to_string();
        std::fs::write(
            &config_path,
            format!(
                "[github]\ngit_url = {github:?}\n\
                 [profile.p]\nrepos = [{{ github = \"quodlibetor/tornado\" }}]\n"
            ),
        )
        .unwrap();
        assert!(reload(&mut poller, &config_path, &worker, &live));
        let tornado = RepoName::new("quodlibetor", "tornado");
        let fetched = async {
            loop {
                let known = store.lock().unwrap().reference_repo(&tornado).unwrap();
                if let Some(at) = known.and_then(|known| known.at) {
                    return at.commit;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let fetched = tokio::time::timeout(Duration::from_secs(20), fetched).await;
        assert_eq!(fetched.unwrap(), commit);
    }

    #[tokio::test]
    async fn a_reload_has_queued_reviews_onto_a_newly_trusted_branch_checked_again() {
        use crate::poll::tests::{FakeGithub, poller};

        let dir = tempfile::TempDir::new().unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = pr_snapshot(&key());
        snap.author = "alice".into();
        snap.base_ref = Some("develop".into());
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        let request = store.review_request(&snap.key).unwrap().unwrap();
        let run = store.queue_review(&request).unwrap().unwrap();
        let store = Arc::new(Mutex::new(store));
        let mut poller = poller(FakeGithub::default());
        let worker = Worker::new(dir.path(), Arc::clone(&store), poller.config(), "me");
        let live = Live::new(&poller.config_arc(), None);
        let config_path = dir.path().join("config.toml");
        let mut reloads = |trusted: &str| {
            let text = format!(
                "[profile.p]\nrepos = [{{ github = \"org\" }}]\ntrusted_bases = [{trusted}]\n"
            );
            std::fs::write(&config_path, text).unwrap();
            assert!(reload(&mut poller, &config_path, &worker, &live));
            let again = store.lock().unwrap().take_rechecks().unwrap();
            again.iter().map(|run| run.id).collect::<Vec<_>>()
        };
        assert!(reloads("").is_empty());
        assert!(reloads("\"next\"").is_empty());
        assert_eq!(reloads("\"develop\""), [run.id]);
        assert!(reloads("\"develop\"").is_empty());
        assert_eq!(reloads(""), [run.id]);
    }

    /// A reload changes whom the list names at once, and keeps its teams'
    /// members as last fetched; none of it reaches what manual reviews hold.
    #[test]
    fn a_reload_publishes_preferred_authors_and_keeps_their_members() {
        let config = |list: &str| {
            Arc::new(crate::poll::tests::config_with(&format!(
                "[review_requests]\npreferred_authors = [{list}]\n"
            )))
        };
        let live = Live::new(&config("\"sonic\", \"org/rings\""), None);
        let manual = live.manual_reviews.borrow().clone();
        let mut seen = live.preferred_authors.subscribe();
        assert!(seen.borrow().contains("Sonic") && !seen.borrow().contains("tails"));
        let rings = TeamRef::new("org", "rings");
        let members = Arc::new(HashMap::from([(
            rings,
            HashSet::from(["tails".to_owned()]),
        )]));
        live.set_preferred_members(&members);
        assert!(seen.has_changed().unwrap());
        assert!(seen.borrow_and_update().contains("tails"));
        live.set_preferred_members(&members);
        live.publish(&config("\"sonic\", \"org/rings\""));
        assert!(!seen.has_changed().unwrap(), "nothing changed");
        live.publish(&config("\"org/rings\""));
        assert!(!seen.borrow().contains("sonic") && seen.borrow().contains("tails"));
        live.publish(&config(""));
        assert!(!seen.borrow().contains("tails"));
        assert_eq!(*live.manual_reviews.borrow(), manual);
    }

    /// The dashboard's regenerations are refused for a session the profile
    /// may no longer resume, unless the PR has moved on, which has its own
    /// refusal.
    #[test]
    fn regenerating_a_session_that_lost_a_directory_is_refused() {
        use sanic_core::run::Lost;
        use sanic_web::Control as _;

        let dir = tempfile::TempDir::new().unwrap();
        let key = key();
        let mut store = store_with_pr(&key);
        let mut request = store.review_request(&key).unwrap().unwrap();
        request.profile = "default".into();
        store
            .record_whole(&pr_snapshot(&key), "me", "default", &[])
            .unwrap();
        let source = store.queue_review(&request).unwrap().unwrap();
        store.claim_run(source.id).unwrap();
        let result = sanic_core::run::ReviewResult {
            summary: "s".into(),
            summary_note: None,
            verdict: sanic_core::run::Verdict::None,
            comments: vec![],
            session_id: Some("sess".into()),
            transcript_path: "t".into(),
            resumed_from: None,
        };
        store.finish_review(source.id, &result).unwrap();
        let store = Arc::new(Mutex::new(store));
        let config = Arc::new(test_config());
        let control = idle_control(dir.path(), &store, &config, mpsc::unbounded_channel().0);
        let ask = || {
            control
                .regenerate(source.id, None, "be terser", &Shown::default())
                .unwrap()
        };
        let given = |read_paths: &[PathBuf]| {
            let mut store = store.lock().unwrap();
            store.record_given(source.id, &[], read_paths).unwrap();
        };

        assert_eq!(ask(), Err(Refusal::Lost(Lost::Unrecorded)));
        given(&["/gone".into()]);
        let lost = Lost::Dirs(vec!["/gone".into()]);
        assert_eq!(ask(), Err(Refusal::Lost(lost)));

        let mut moved = pr_snapshot(&key);
        moved.head_sha = "h2".into();
        let record = |snapshot: &PrSnapshot| {
            let mut store = store.lock().unwrap();
            store.record_whole(snapshot, "me", "default", &[]).unwrap();
        };
        record(&moved);
        assert!(
            matches!(ask(), Err(Refusal::HeadMoved { .. })),
            "{:?}",
            ask()
        );

        record(&pr_snapshot(&key));
        given(&[]);
        assert!(ask().is_ok());
    }

    #[test]
    fn revising_one_draft_starts_a_regeneration_of_just_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let key = key();
        let mut store = store_with_pr(&key);
        let source = store
            .queue_review(&store.review_request(&key).unwrap().unwrap())
            .unwrap()
            .unwrap();
        store.claim_run(source.id).unwrap();
        let result = sanic_core::run::ReviewResult {
            summary: "s".into(),
            summary_note: None,
            verdict: sanic_core::run::Verdict::None,
            comments: vec![],
            session_id: Some("sess".into()),
            transcript_path: "t".into(),
            resumed_from: None,
        };
        store.finish_review(source.id, &result).unwrap();
        let summary = store.drafts(source.id).unwrap()[0].id;
        let store = Mutex::new(store);
        let (started, mut started_rx) = mpsc::unbounded_channel();

        let id = regenerate(
            &store,
            dir.path(),
            &started,
            (source.id, Some(summary)),
            "reword",
            &Shown::default(),
        )
        .unwrap()
        .unwrap();
        let run = started_rx.try_recv().unwrap();
        assert_eq!(run.id, id);
        let revision = run.revision.unwrap();
        assert_eq!(revision.draft, Some(summary));
        assert_eq!(revision.instruction, "reword");
        assert_eq!(
            regenerate(
                &store,
                dir.path(),
                &started,
                (source.id, Some(9999)),
                "x",
                &Shown::default()
            )
            .unwrap(),
            Err(Refusal::NoSuchDraft)
        );
    }

    #[test]
    fn describes_triggers_for_humans() {
        assert_eq!(
            describe(&Trigger::Push {
                from_sha: "0123456789".into(),
                to_sha: "abcdef0123".into()
            }),
            "new commits 01234567..abcdef01"
        );
        assert_eq!(
            describe(&Trigger::Reply {
                thread_id: "t".into(),
                comment_ids: vec!["a".into(), "b".into()]
            }),
            "2 new replies to you"
        );
        assert_eq!(
            describe(&Trigger::Feedback {
                comment_ids: vec!["a".into()],
                review_ids: vec![]
            }),
            "feedback on your PR: 1 comment, 0 reviews"
        );
        assert_eq!(
            describe(&Trigger::Approved {
                review_ids: vec!["r".into(), "s".into()],
                reviewers: vec!["bob".into(), "carol".into()]
            }),
            "approved by bob, carol"
        );
    }

    /// Manual reviews on, with other authors only listed, and
    /// `auto_review_authors` as `auto`: logins, or teams as `org/slug`.
    fn list_only_manual(auto: &[&str]) -> ManualReviews {
        use sanic_core::{authors::AuthorList, manual::OtherAuthors};

        ManualReviews {
            auto: AuthorList::new(auto.iter().map(|&a| a.into()).collect()).unwrap(),
            other_authors: OtherAuthors::List,
            ..ManualReviews::runner(true)
        }
    }

    /// `manual` knowing the members of `org/backend`.
    fn backend_members(manual: ManualReviews, members: &[&str]) -> ManualReviews {
        use sanic_core::pr::TeamRef;

        let members = members.iter().map(|&m| m.to_owned()).collect();
        let known = std::collections::HashMap::from([(TeamRef::new("org", "backend"), members)]);
        manual.with_members(Arc::new(known))
    }

    /// A tracked PR `number` of `author`, head `h1`, in `store`.
    fn track(store: &mut Store, number: u32, author: &str) -> PrKey {
        let key = PrKey { number, ..key() };
        let mut snap = pr_snapshot(&key);
        snap.author = author.into();
        store.record_whole(&snap, "me", "p", &[]).unwrap();
        store.record_check(&key, "b1", "h1", Ok(&[])).unwrap();
        key
    }

    fn queue(store: &mut Store, key: &PrKey) -> QueuedRun {
        let req = store.review_request(key).unwrap().unwrap();
        store.queue_review(&req).unwrap().unwrap()
    }

    fn status(store: &Mutex<Store>, id: i64) -> String {
        store.lock().unwrap().run(id).unwrap().unwrap().status
    }

    /// The scheduler and the hold task, as `serve` runs them, over `store`.
    struct Pipeline {
        updates: mpsc::UnboundedSender<crate::schedule::Update>,
        jobs: mpsc::UnboundedReceiver<Job>,
        manual: watch::Sender<ManualReviews>,
        store: Arc<Mutex<Store>>,
    }

    impl Pipeline {
        fn start(store: Store, manual: ManualReviews) -> Self {
            let store = Arc::new(Mutex::new(store));
            let (updates, updates_rx) = mpsc::unbounded_channel();
            let (runs, runs_rx) = mpsc::unbounded_channel();
            let (jobs, jobs_rx) = mpsc::unbounded_channel();
            let (manual, manual_rx) = watch::channel(manual);
            tokio::spawn(crate::schedule::schedule(
                updates_rx,
                Arc::clone(&store),
                runs,
                watch::channel(crate::schedule::DueTimes::new()).0,
                watch::channel(SkipRules::default()).1,
                manual_rx.clone(),
                "me".into(),
            ));
            tokio::spawn(hold(
                Inputs {
                    runs: runs_rx,
                    started: mpsc::unbounded_channel().1,
                    manual: manual_rx,
                    store: Arc::clone(&store),
                    checks: mpsc::unbounded_channel().0,
                },
                jobs,
            ));
            Self {
                updates,
                jobs: jobs_rx,
                manual,
                store,
            }
        }

        /// A request for `key`'s review, or a push to `head` from `h1`.
        fn trigger(&self, key: &PrKey, author: &str, head: Option<&str>) {
            let trigger = match head {
                None => Trigger::ReviewRequested {
                    head_sha: "h1".into(),
                },
                Some(head) => Trigger::Push {
                    from_sha: "h1".into(),
                    to_sha: head.into(),
                },
            };
            self.updates
                .send(crate::schedule::Update {
                    key: key.clone(),
                    author: author.into(),
                    profile: "p".into(),
                    head_sha: head.unwrap_or("h1").into(),
                    base_sha: "b1".into(),
                    triggers: vec![trigger],
                    quiet: Duration::from_secs(120),
                    added: false,
                })
                .unwrap();
        }

        /// Lets the tasks run until `done` holds of the store.
        async fn until(&self, done: impl Fn(&Store) -> bool) {
            let wait = async {
                while !done(&self.store.lock().unwrap()) {
                    // Sleeping, not yielding: with time paused, it's what
                    // lets the scheduler's quiet period elapse.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .expect("the store never got there");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn team_author_list_only_off_is_queued_and_runs() {
        let mut store = Store::open_in_memory().unwrap();
        let key = track(&mut store, 7, "alice");
        let manual = backend_members(list_only_manual(&["org/backend"]), &["alice"]);
        let mut pipeline = Pipeline::start(store, manual);

        pipeline.trigger(&key, "alice", None);
        let job = pipeline.jobs.recv().await.unwrap();
        // Not held: it goes to the worker as an automatic run.
        assert!(job.automatic);
        assert_eq!(job.run.request.key, key);
        let store = pipeline.store.lock().unwrap();
        assert_eq!(store.queued_review(&key).unwrap().unwrap().id, job.run.id);
        assert!(!store.started_by_hand(&key).unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn switching_to_list_only_drops_held_runs() {
        use sanic_core::manual::OtherAuthors;

        let mut store = Store::open_in_memory().unwrap();
        let outsider = track(&mut store, 7, "alice");
        let by_hand = track(&mut store, 8, "bob");
        let engaged = track(&mut store, 9, "carol");
        let member = track(&mut store, 10, "dave");
        let held = queue(&mut store, &outsider);
        let started = {
            let req = store.review_request(&by_hand).unwrap().unwrap();
            store.queue_review_by_hand(&req, None).unwrap().unwrap()
        };
        // Carol's earlier review was started by hand; this push re-review
        // is held.
        let earlier = {
            let req = store.review_request(&engaged).unwrap().unwrap();
            store.queue_review_by_hand(&req, None).unwrap().unwrap()
        };
        store.claim_run(earlier.id).unwrap();
        store.fail_run(earlier.id, "boom").unwrap();
        let mut req = store.review_request(&engaged).unwrap().unwrap();
        req.head_sha = "h2".into();
        let push = store.queue_review(&req).unwrap().unwrap();
        let teammate = queue(&mut store, &member);

        let manual = backend_members(
            ManualReviews {
                auto: sanic_core::authors::AuthorList::new(vec!["org/backend".into()]).unwrap(),
                ..ManualReviews::runner(true)
            },
            &["dave"],
        );
        let pipeline = Pipeline::start(store, manual.clone());
        // The hold task reads what it starts from first.
        tokio::task::yield_now().await;
        let list = ManualReviews {
            other_authors: OtherAuthors::List,
            ..manual.clone()
        };
        pipeline.manual.send_replace(list);
        pipeline
            .until(|store| store.run(held.id).unwrap().unwrap().status == "superseded")
            .await;
        // Only the held automatic run of an outsider with no review of her
        // own started by hand was dropped.
        for run in [&started, &push, &teammate] {
            assert_eq!(status(&pipeline.store, run.id), "queued", "{}", run.id);
        }

        // Switching back queues nothing by itself.
        pipeline.manual.send_replace(manual);
        tokio::time::sleep(Duration::from_secs(300)).await;
        let store = pipeline.store.lock().unwrap();
        assert_eq!(store.queued_review(&outsider).unwrap(), None);
        assert_eq!(store.run(held.id).unwrap().unwrap().status, "superseded");
    }

    #[tokio::test(start_paused = true)]
    async fn review_now_on_list_only_pr_starts_a_run() {
        let mut store = Store::open_in_memory().unwrap();
        let key = track(&mut store, 7, "alice");
        let manual = list_only_manual(&[]);
        let mut pipeline = Pipeline::start(store, manual.clone());
        let (start, mut started) = mpsc::unbounded_channel();
        let hand = Starter {
            manual: pipeline.manual.subscribe(),
            start,
            checks: mpsc::unbounded_channel().0,
            runs: mpsc::unbounded_channel().0,
            skips: watch::channel(SkipRules::default()).1,
        };

        // Nothing is queued, but it can be started.
        pipeline.trigger(&key, "alice", None);
        let owed = |store: &Mutex<Store>| {
            store
                .lock()
                .unwrap()
                .owed_review(&key, "me")
                .unwrap()
                .unwrap()
        };
        assert!(owed(&pipeline.store).listed(&manual));
        assert_eq!(
            owed(&pipeline.store).review_now(None, &manual, false),
            sanic_core::start::ReviewNow::Start(sanic_core::start::Why::NotQueued)
        );
        assert_eq!(
            pipeline.store.lock().unwrap().queued_review(&key).unwrap(),
            None
        );

        review_now(
            &key,
            None,
            Start::Past(&Shown::default()),
            &pipeline.store,
            &hand,
        );
        let run = started.try_recv().expect("a run was started");
        {
            let store = pipeline.store.lock().unwrap();
            assert_eq!(store.queued_review(&key).unwrap().unwrap().id, run.id);
            assert!(store.started_by_hand(&key).unwrap());
        }
        // The PR isn't list-only any more.
        let after = owed(&pipeline.store);
        assert!(!after.listed(&manual));

        // Once it's running, a push is queued and held, not run.
        pipeline.store.lock().unwrap().claim_run(run.id).unwrap();
        pipeline.trigger(&key, "alice", Some("h2"));
        pipeline
            .until(|store| {
                store
                    .queued_review(&key)
                    .unwrap()
                    .is_some_and(|run| run.request.head_sha == "h2")
            })
            .await;
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert!(pipeline.jobs.try_recv().is_err(), "the push review is held");
    }

    #[tokio::test(start_paused = true)]
    async fn list_only_waits_for_unknown_team_members() {
        let mut store = Store::open_in_memory().unwrap();
        let member = track(&mut store, 7, "alice");
        let outsider = track(&mut store, 8, "bob");
        let manual = list_only_manual(&["org/backend"]);
        let mut pipeline = Pipeline::start(store, manual.clone());

        // Whether the team has them isn't known, so both are queued, and
        // held.
        pipeline.trigger(&member, "alice", None);
        pipeline.trigger(&outsider, "bob", None);
        pipeline
            .until(|store| {
                store.queued_review(&member).unwrap().is_some()
                    && store.queued_review(&outsider).unwrap().is_some()
            })
            .await;
        let outsider_run = pipeline
            .store
            .lock()
            .unwrap()
            .queued_review(&outsider)
            .unwrap()
            .unwrap();
        assert!(pipeline.jobs.try_recv().is_err());

        // Its members arrive: hers starts, his is dropped.
        pipeline
            .manual
            .send_replace(backend_members(manual, &["alice"]));
        let job = pipeline.jobs.recv().await.unwrap();
        assert_eq!(job.run.request.key, member);
        pipeline
            .until(|store| store.run(outsider_run.id).unwrap().unwrap().status == "superseded")
            .await;
    }

    #[test]
    fn listed_author_delisted_while_down_is_dropped_before_anything_resumes() {
        let mut store = Store::open_in_memory().unwrap();
        let mut queued = |number: u32, author: &str| {
            let mut snap = pr_snapshot(&PrKey { number, ..key() });
            snap.author = author.into();
            snap.review_requested = false;
            snap.listed_author = true;
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            queue(&mut store, &snap.key)
        };
        let (gone, stays) = (queued(7, "alice"), queued(8, "bob"));
        // Its agent was up when the last `serve` was killed.
        let interrupted = queued(9, "alice");
        store.claim_run(interrupted.id).unwrap();
        let store = Mutex::new(store);
        let resumed = |auto: &str| -> Vec<i64> {
            let text = format!(
                "[runner]\nmanual_reviews = false\nauto_review_authors = [{auto}]\n\
                 [profile.default]\nrepos = [{{ github = \"org\" }}]\n"
            );
            let config = Config::parse(&text, Path::new("/"), &VcsResolver).unwrap();
            let (runs, mut sent) = mpsc::unbounded_channel();
            let (manual, skips) = (config.manual_reviews(), config.skip_rules());
            resume_queued(&store, &config, &manual, &skips, "me", &runs).unwrap();
            std::iter::from_fn(|| sent.try_recv().ok())
                .map(|run| run.id)
                .collect()
        };
        // Whether alice is in the team isn't known yet, which isn't a no.
        let mut all = resumed("\"bob\", \"org/backend\"");
        all.sort_unstable();
        assert_eq!(all, [gone.id, stays.id, interrupted.id]);
        assert_eq!(resumed("\"bob\""), [stays.id]);
        for run in [gone, interrupted] {
            assert_eq!(status(&store, run.id), "superseded");
        }
    }

    /// Another profile that covers part of the repo and lists the author says
    /// nothing for a PR last polled under one that doesn't any more.
    #[test]
    fn listed_author_dropped_by_the_prs_profile_doesnt_resume_for_another() {
        let pr = key();
        let mut store = Store::open_in_memory().unwrap();
        let mut snap = pr_snapshot(&pr);
        snap.author = "alice".into();
        snap.review_requested = false;
        snap.listed_author = true;
        store.record_whole(&snap, "me", "whole", &[]).unwrap();
        let run = queue(&mut store, &pr);
        let store = Mutex::new(store);
        let config = Config::parse(
            &format!(
                "[runner]\nmanual_reviews = false\n\
                 [profile.whole]\nrepos = [{{ github = \"{repo}\" }}]\n\
                 [profile.ring]\nrepos = [{{ github = \"{repo}\", paths = [\"ring/**\"] }}]\n\
                 auto_review_authors = [\"alice\"]\n",
                repo = pr.repo
            ),
            Path::new("/"),
            &VcsResolver,
        )
        .unwrap();
        let (runs, mut sent) = mpsc::unbounded_channel();
        let (manual, skips) = (config.manual_reviews(), config.skip_rules());
        resume_queued(&store, &config, &manual, &skips, "me", &runs).unwrap();
        assert!(sent.try_recv().is_err());
        assert_eq!(status(&store, run.id), "superseded");
    }

    #[test]
    fn list_only_startup_drops_held_runs() {
        let mut store = Store::open_in_memory().unwrap();
        let outsider = track(&mut store, 7, "alice");
        let by_hand = track(&mut store, 8, "bob");
        let unknown = track(&mut store, 9, "carol");
        let outsiders = queue(&mut store, &outsider);
        let started = {
            let req = store.review_request(&by_hand).unwrap().unwrap();
            store.queue_review_by_hand(&req, None).unwrap().unwrap()
        };
        let waiting = queue(&mut store, &unknown);
        let store = Mutex::new(store);
        let (runs, mut sent) = mpsc::unbounded_channel();

        // Her team's members aren't known yet, so hers stays held.
        let mut manual = list_only_manual(&["org/backend"]);
        manual.auto.logins.push("carol".into());
        resume_queued(
            &store,
            &test_config(),
            &manual,
            &SkipRules::default(),
            "me",
            &runs,
        )
        .unwrap();
        let sent: Vec<i64> = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|run| run.id)
            .collect();
        // Carol is listed by login, so hers runs; bob's was started by
        // hand; alice's depends on the team, whose members aren't known.
        assert_eq!(sent, [outsiders.id, started.id, waiting.id]);

        // With no team to wait for, alice's is dropped.
        let manual = list_only_manual(&["carol"]);
        let (runs, mut sent) = mpsc::unbounded_channel();
        resume_queued(
            &store,
            &test_config(),
            &manual,
            &SkipRules::default(),
            "me",
            &runs,
        )
        .unwrap();
        let sent: Vec<i64> = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|run| run.id)
            .collect();
        assert_eq!(sent, [started.id, waiting.id]);
        assert_eq!(status(&store, outsiders.id), "superseded");
    }

    /// A pasted PR no request asked you to review is queued, and neither a
    /// refresh nor a restart drops it.
    #[tokio::test]
    async fn intake_queues_an_unrequested_pr_and_keeps_it_across_refresh_and_restart() {
        use crate::intake::tests::{Rig, done};
        use crate::poll::tests::FakeGithub;

        let (mut rig, mut runs_rx) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        let intaken = done(rig.intake(std::slice::from_ref(&pr), "Batch").await);
        assert_eq!((intaken.added, intaken.queued), (1, 1));
        let run = runs_rx.try_recv().unwrap();

        // A refresh, and the sweep that follows each, leave it queued.
        assert!(rig.poller.refresh(&pr).await.unwrap().is_some());
        supersede_stale(&mut rig.poller, &pr);
        assert_eq!(status(&rig.run_store, run.id), "queued");

        // So does a restart, which sends it on again rather than
        // superseding it.
        let (manual, skips) = (rig.manual.borrow().clone(), rig.skips.borrow().clone());
        resume_queued(
            &rig.run_store,
            rig.poller.config(),
            &manual,
            &skips,
            "me",
            &rig.runs,
        )
        .unwrap();
        assert_eq!(status(&rig.run_store, run.id), "queued");
        assert_eq!(runs_rx.try_recv().unwrap().id, run.id);
        assert!(runs_rx.try_recv().is_err());
    }

    /// The hold task, over `rig`'s store, as `serve` runs it: what it hands
    /// the worker, and the reviews sent off to have their head checked.
    struct Holding {
        jobs: mpsc::UnboundedReceiver<Job>,
        checks: mpsc::UnboundedReceiver<QueuedRun>,
        _started: mpsc::UnboundedSender<QueuedRun>,
        gate: tokio::task::JoinHandle<()>,
    }

    impl Holding {
        fn start(
            rig: &crate::intake::tests::Rig,
            runs: mpsc::UnboundedReceiver<QueuedRun>,
        ) -> Self {
            let (jobs, jobs_rx) = mpsc::unbounded_channel();
            let (checks, checks_rx) = mpsc::unbounded_channel();
            let (started, started_rx) = mpsc::unbounded_channel();
            let gate = tokio::spawn(hold(
                Inputs {
                    runs,
                    started: started_rx,
                    manual: rig.manual.subscribe(),
                    store: Arc::clone(&rig.run_store),
                    checks,
                },
                jobs,
            ));
            Self {
                jobs: jobs_rx,
                checks: checks_rx,
                _started: started,
                gate,
            }
        }

        /// Whether the worker is handed nothing, after the hold has had its
        /// say.
        async fn hands_nothing_on(&mut self) -> bool {
            tokio::time::timeout(Duration::from_secs(1), self.jobs.recv())
                .await
                .is_err()
        }
    }

    /// A pasted PR whose head reaches `.claude` is queued and sent for its
    /// head check, and once the check records findings it's held: the worker
    /// never gets it, and nothing marks it as started by hand.
    #[tokio::test(start_paused = true)]
    async fn intake_holds_a_pr_whose_head_reaches_claude() {
        use crate::intake::tests::{Rig, done};
        use crate::poll::tests::FakeGithub;

        let (mut rig, runs_rx) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        let mut holding = Holding::start(&rig, runs_rx);
        let intaken = done(rig.intake(std::slice::from_ref(&pr), "Batch").await);
        assert_eq!((intaken.queued, intaken.held), (1, 0));

        // Unchecked, it goes to the checker and not to the worker.
        let run = holding.checks.recv().await.unwrap();
        assert_eq!(run.request.key, pr);
        assert!(holding.hands_nothing_on().await);
        // The checker finds `.claude` in it, and hands it back.
        let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
        rig.run_store
            .lock()
            .unwrap()
            .record_check(
                &pr,
                &run.request.base_sha,
                &run.request.head_sha,
                Ok(&found),
            )
            .unwrap();
        rig.runs.send(run.clone()).unwrap();
        assert!(holding.hands_nothing_on().await);

        let store = rig.run_store.lock().unwrap();
        assert_eq!(store.queued_reviews().unwrap().len(), 1);
        assert!(!store.started_by_hand(&pr).unwrap());
        assert!(store.claim_next(|_, _| false).unwrap().is_none());
        drop(store);
        assert_eq!(status(&rig.run_store, run.id), "queued");
        holding.gate.abort();
    }

    /// An index row's "+ group" adds the PR and its stack through intake
    /// in one call (see `sanic_web`'s `row_groups`). With manual reviews
    /// off, a member whose head reaches `.claude` is still held once its
    /// check finds that, while a clean one starts: the hold, not the path,
    /// decides.
    #[tokio::test(start_paused = true)]
    async fn a_stack_added_from_an_index_row_holds_the_member_that_reaches_claude() {
        use crate::intake::tests::{Rig, done};
        use crate::poll::tests::FakeGithub;

        let (mut rig, runs_rx) = Rig::new(FakeGithub::default(), "");
        rig.manual.send_replace(ManualReviews::runner(false));
        let clean = rig.pr("org/other", 1, "alice");
        let reaches = rig.pr("org/other", 2, "alice");
        let mut holding = Holding::start(&rig, runs_rx);
        let intaken = done(
            rig.intake(&[clean.clone(), reaches.clone()], "sanic-speed")
                .await,
        );
        assert_eq!(intaken.queued, 2);

        // Both go to the checker first, and neither to the worker.
        let mut sent = Vec::new();
        for _ in 0..2 {
            sent.push(holding.checks.recv().await.unwrap());
        }
        assert!(holding.hands_nothing_on().await);
        for run in &sent {
            let found = if run.request.key == reaches {
                vec![Finding::Path(".claude/agents/x.md".into())]
            } else {
                vec![]
            };
            rig.run_store
                .lock()
                .unwrap()
                .record_check(
                    &run.request.key,
                    &run.request.base_sha,
                    &run.request.head_sha,
                    Ok(&found),
                )
                .unwrap();
            rig.runs.send(run.clone()).unwrap();
        }
        let job = holding.jobs.recv().await.unwrap();
        assert_eq!(job.run.request.key, clean);
        assert!(job.automatic);
        assert!(holding.hands_nothing_on().await);
        let store = rig.run_store.lock().unwrap();
        assert!(!store.started_by_hand(&reaches).unwrap());
        drop(store);
        let held = sent.iter().find(|run| run.request.key == reaches).unwrap();
        assert_eq!(status(&rig.run_store, held.id), "queued");
        holding.gate.abort();
    }

    /// Manual reviews hold what intake queues, and the counts say so.
    #[tokio::test(start_paused = true)]
    async fn intake_reviews_are_held_under_manual_reviews() {
        use crate::intake::tests::{Rig, done};
        use crate::poll::tests::FakeGithub;
        use sanic_web::{Held, Outcome};

        let (mut rig, runs_rx) = Rig::new(FakeGithub::default(), "");
        rig.manual.send_replace(ManualReviews::runner(true));
        let prs = [
            rig.pr("org/other", 1, "alice"),
            rig.pr("org/other", 2, "bob"),
        ];
        let mut holding = Holding::start(&rig, runs_rx);

        let intaken = done(rig.intake(&prs, "Batch").await);
        assert_eq!((intaken.queued, intaken.held), (2, 2));
        for (key, outcome) in &intaken.outcomes {
            assert_eq!(
                *outcome,
                Outcome::WillQueue {
                    held: Some(Held::Manual)
                },
                "{}",
                key.url()
            );
        }
        // Both are sent for their head checks, and neither reaches the worker.
        for _ in 0..2 {
            holding.checks.recv().await.unwrap();
        }
        assert!(holding.hands_nothing_on().await);
        let queued = rig.run_store.lock().unwrap().queued_reviews().unwrap();
        assert_eq!(queued.len(), 2);
        holding.gate.abort();
    }

    /// A PR pasted under manual reviews, whose queued review is held and
    /// sent for its head check; then `review_now` on it, flagged to start
    /// after the check or not. Returns the run the check was asked for, and
    /// what `review_now` started.
    async fn asked_while_unchecked(
        when_checked: bool,
        replaced: bool,
    ) -> (
        crate::intake::tests::Rig,
        Holding,
        QueuedRun,
        mpsc::UnboundedReceiver<QueuedRun>,
    ) {
        use crate::intake::tests::{Rig, done};
        use crate::poll::tests::FakeGithub;

        let (mut rig, runs_rx) = Rig::new(FakeGithub::default(), "");
        rig.manual.send_replace(ManualReviews::runner(true));
        let pr = rig.pr("org/other", 1, "alice");
        let mut holding = Holding::start(&rig, runs_rx);
        done(rig.intake(std::slice::from_ref(&pr), "Batch").await);
        // Unchecked, so the hold sends it to the checker and nowhere else.
        let queued = holding.checks.recv().await.unwrap();
        assert!(holding.hands_nothing_on().await);

        let (start, begun) = mpsc::unbounded_channel();
        let (checks, mut checking) = mpsc::unbounded_channel();
        let starter = Starter {
            manual: rig.manual.subscribe(),
            start,
            checks,
            runs: mpsc::unbounded_channel().0,
            skips: watch::channel(SkipRules::default()).1,
        };
        if replaced {
            // As the run gate replaces a run you started of a head the PR
            // moved past.
            assert!(when_checked, "a replacement always waits for its check");
            let replace = Replace::ByHand {
                key: pr.clone(),
                effort: None,
            };
            replace_moved(replace, &rig.run_store, &starter, "me");
        } else {
            let nothing = Shown::default();
            let how = if when_checked {
                Start::WhenChecked
            } else {
                Start::Past(&nothing)
            };
            review_now(&pr, None, how, &rig.run_store, &starter);
        }
        let sent = checking.try_recv().expect("sent to the checker");
        assert_eq!(sent.id, queued.id);
        {
            let store = rig.run_store.lock().unwrap();
            assert!(store.started_by_hand(&pr).unwrap());
            assert_eq!(store.starts_after_check(sent.id).unwrap(), when_checked);
        }
        (rig, holding, sent, begun)
    }

    /// What the checker does: records `check` for the run's head, and hands
    /// the PR's queued review back to the hold.
    fn checked(rig: &crate::intake::tests::Rig, run: &QueuedRun, check: Result<&[Finding], &str>) {
        let req = &run.request;
        rig.run_store
            .lock()
            .unwrap()
            .record_check(&req.key, &req.base_sha, &req.head_sha, check)
            .unwrap();
        let queued = rig
            .run_store
            .lock()
            .unwrap()
            .queued_review(&req.key)
            .unwrap()
            .unwrap();
        rig.runs.send(queued).unwrap();
    }

    /// A review you started that waits for a slot when its PR's base changes is
    /// checked on that by itself, and then starts first, though manual reviews
    /// hold reviews.
    #[tokio::test(start_paused = true)]
    async fn a_started_review_whose_base_changes_starts_once_checked_again() {
        use crate::intake::tests::{Rig, done};
        use crate::poll::tests::FakeGithub;

        let (mut rig, runs_rx) = Rig::new(FakeGithub::default(), "");
        rig.manual.send_replace(ManualReviews::runner(true));
        let pr = rig.pr("org/other", 1, "alice");
        let mut holding = Holding::start(&rig, runs_rx);
        done(rig.intake(std::slice::from_ref(&pr), "Batch").await);
        let run = holding.checks.recv().await.unwrap();
        checked(&rig, &run, Ok(&[]));
        assert!(holding.hands_nothing_on().await);
        {
            let mut store = rig.run_store.lock().unwrap();
            assert!(store.start_past(&run, &Shown::default()).unwrap());
            assert!(store.back_to_check(run.id, "b9").unwrap());
        }

        send_rechecks(&rig.run_store, &rig.runs);
        let again = holding.checks.recv().await.unwrap();
        assert_eq!((again.id, &*again.request.base_sha), (run.id, "b9"));
        assert!(holding.hands_nothing_on().await);
        checked(&rig, &again, Ok(&[]));
        let job = holding.jobs.recv().await.unwrap();
        assert_eq!((job.run.id, job.automatic), (run.id, false));
        assert!(rig.run_store.lock().unwrap().may_start(&job.run).unwrap());
        holding.gate.abort();
    }

    /// A review Review all left flagged starts, past manual reviews, once
    /// its head's check finds nothing.
    #[tokio::test(start_paused = true)]
    async fn flagged_run_starts_after_a_clean_check() {
        let (rig, mut holding, run, _begun) = asked_while_unchecked(true, false).await;
        assert!(holding.hands_nothing_on().await);

        checked(&rig, &run, Ok(&[]));
        let job = holding.jobs.recv().await.unwrap();
        assert_eq!(job.run.id, run.id);
        assert!(!job.automatic, "a hand start, past the manual hold");
        holding.gate.abort();
    }

    /// The run gate's replacement of a run you started is held as Review
    /// all left's is: past manual reviews only once its head is checked
    /// and clean.
    #[tokio::test(start_paused = true)]
    async fn a_replacement_starts_after_a_clean_check_and_not_on_findings() {
        let (rig, mut holding, run, _begun) = asked_while_unchecked(true, true).await;
        assert!(holding.hands_nothing_on().await);
        checked(&rig, &run, Ok(&[]));
        let job = holding.jobs.recv().await.unwrap();
        assert_eq!(job.run.id, run.id);
        assert!(!job.automatic, "a hand start, past the manual hold");
        holding.gate.abort();

        let (rig, mut holding, run, _begun) = asked_while_unchecked(true, true).await;
        let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
        checked(&rig, &run, Ok(&found));
        assert!(holding.hands_nothing_on().await);
        assert_eq!(status(&rig.run_store, run.id), "queued");
        holding.gate.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn flagged_run_stays_held_on_findings() {
        let (rig, mut holding, run, _begun) = asked_while_unchecked(true, false).await;
        let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
        checked(&rig, &run, Ok(&found));
        assert!(holding.hands_nothing_on().await);
        assert_eq!(status(&rig.run_store, run.id), "queued");
        holding.gate.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn flagged_run_stays_held_when_the_check_fails() {
        let (rig, mut holding, run, _begun) = asked_while_unchecked(true, false).await;
        // A failed check isn't handed back by the checker; sent anyway, the
        // hold still doesn't let it through.
        let req = &run.request;
        rig.run_store
            .lock()
            .unwrap()
            .record_check(&req.key, &req.base_sha, &req.head_sha, Err("fetch failed"))
            .unwrap();
        rig.runs.send(run.clone()).unwrap();
        assert!(holding.hands_nothing_on().await);
        assert_eq!(status(&rig.run_store, run.id), "queued");
        holding.gate.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn unflagged_held_run_is_unaffected_by_a_clean_check() {
        let (rig, mut holding, run, _begun) = asked_while_unchecked(false, false).await;
        checked(&rig, &run, Ok(&[]));
        assert!(holding.hands_nothing_on().await, "manual reviews hold it");
        assert_eq!(status(&rig.run_store, run.id), "queued");
        holding.gate.abort();
    }

    /// A check that finished while `serve` was down starts the flagged run
    /// when it comes back up.
    #[tokio::test(start_paused = true)]
    async fn flagged_run_starts_on_resume_once_checked() {
        let (rig, mut holding, run, _begun) = asked_while_unchecked(true, false).await;
        let req = &run.request;
        rig.run_store
            .lock()
            .unwrap()
            .record_check(&req.key, &req.base_sha, &req.head_sha, Ok(&[]))
            .unwrap();
        assert!(
            holding.hands_nothing_on().await,
            "nothing hands it back yet"
        );

        let (manual, skips) = (rig.manual.borrow().clone(), rig.skips.borrow().clone());
        resume_queued(
            &rig.run_store,
            rig.poller.config(),
            &manual,
            &skips,
            "me",
            &rig.runs,
        )
        .unwrap();
        let job = holding.jobs.recv().await.unwrap();
        assert_eq!(job.run.id, run.id);
        assert!(!job.automatic);
        holding.gate.abort();
    }

    /// Unlike `review_now`, which starts past a failed check under its
    /// warning, Review all left never does.
    #[tokio::test]
    async fn review_when_checked_does_not_start_past_a_failed_check() {
        let (unflagged, flagged) = (key(), PrKey { number: 8, ..key() });
        let mut store = Store::open_in_memory().unwrap();
        for pr in [&unflagged, &flagged] {
            store
                .record_whole(&pr_snapshot(pr), "me", "p", &[])
                .unwrap();
            store.record_check(pr, "b1", "h1", Err("boom")).unwrap();
        }
        let store = Mutex::new(store);
        let (start, mut begun) = mpsc::unbounded_channel();
        let (checks, mut checking) = mpsc::unbounded_channel();
        let starter = Starter {
            manual: watch::channel(ManualReviews::default()).1,
            start,
            checks,
            runs: mpsc::unbounded_channel().0,
            skips: watch::channel(SkipRules::default()).1,
        };

        let failed = Shown {
            failed: true,
            ..Shown::default()
        };
        review_now(&unflagged, None, Start::Past(&failed), &store, &starter);
        assert_eq!(begun.try_recv().unwrap().request.key, unflagged);

        review_now(&flagged, None, Start::WhenChecked, &store, &starter);
        assert!(begun.try_recv().is_err(), "started past a failed check");
        assert!(checking.try_recv().is_err());
        let store = store.lock().unwrap();
        let run = store.queued_review(&flagged).unwrap().unwrap();
        assert!(store.starts_after_check(run.id).unwrap());
        assert!(
            store
                .claude_holds_run(&flagged, "b1", "h1")
                .unwrap()
                .is_some()
        );
    }

    /// Neither shows you what a check has found by the time it's asked for, so
    /// a check made again lets the run go only if it finds nothing.
    #[tokio::test]
    async fn what_a_flagged_run_was_withheld_for_still_holds_it_once_checked_again() {
        let reach = Finding::Path(".claude/skills/x/SKILL.md".into());
        let beneath = Finding::Beneath(Box::new(reach));
        for (replaced, rebased, found) in [
            (false, false, true),
            (false, true, true),
            (true, false, true),
            (true, true, true),
            (false, true, false),
        ] {
            let pr = key();
            let mut snap = pr_snapshot(&pr);
            snap.base_ref = Some("lower".into());
            let mut store = Store::open_in_memory().unwrap();
            store.record_whole(&snap, "me", "p", &[]).unwrap();
            let check = Ok(std::slice::from_ref(&beneath));
            store.record_check(&pr, "b1", "h1", check).unwrap();
            let store = Mutex::new(store);
            let (start, mut begun) = mpsc::unbounded_channel();
            let starter = Starter {
                manual: watch::channel(ManualReviews::default()).1,
                start,
                checks: mpsc::unbounded_channel().0,
                runs: mpsc::unbounded_channel().0,
                skips: watch::channel(SkipRules::default()).1,
            };
            if replaced {
                let replace = Replace::ByHand {
                    key: pr.clone(),
                    effort: None,
                };
                replace_moved(replace, &store, &starter, "me");
            } else {
                review_now(&pr, None, Start::WhenChecked, &store, &starter);
            }
            assert!(begun.try_recv().is_err());

            let mut store = store.lock().unwrap();
            if rebased {
                snap.base_sha = "b2".into();
                store.record_whole(&snap, "me", "p", &[]).unwrap();
            } else {
                let trust = [("p".to_owned(), "lower".to_owned())].into();
                store.trust_bases("me", &trust).unwrap();
            }
            let run = store.take_rechecks().unwrap().remove(0);
            let again = if found { check } else { Ok(&[][..]) };
            let base = &run.request.base_sha;
            store.record_check(&pr, base, "h1", again).unwrap();
            let may = store.may_start(&run).unwrap();
            assert_eq!(may, !found, "replaced: {replaced}, rebased: {rebased}");
        }
    }

    /// A hold the store can't read keeps a flagged run held, as `held_why`
    /// does, rather than starting it.
    #[tokio::test]
    async fn review_when_checked_does_not_start_when_the_hold_cannot_be_read() {
        let pr = key();
        let dir = tempfile::TempDir::new().unwrap();
        let db = dir.path().join("state.db");
        {
            let mut store = Store::open(&db).unwrap();
            store
                .record_whole(&pr_snapshot(&pr), "me", "p", &[])
                .unwrap();
            store.record_check(&pr, "b1", "h1", Ok(&[])).unwrap();
        }
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("DROP TABLE claude_holds")
            .unwrap();
        let store = Mutex::new(Store::open(&db).unwrap());
        assert!(
            store
                .lock()
                .unwrap()
                .claude_holds_run(&pr, "b1", "h1")
                .is_err()
        );
        let (start, mut begun) = mpsc::unbounded_channel();
        let starter = Starter {
            manual: watch::channel(ManualReviews::default()).1,
            start,
            checks: mpsc::unbounded_channel().0,
            runs: mpsc::unbounded_channel().0,
            skips: watch::channel(SkipRules::default()).1,
        };
        review_now(&pr, None, Start::WhenChecked, &store, &starter);
        assert!(begun.try_recv().is_err(), "started with an unreadable hold");
    }

    /// A head that's checked and clean starts at once, flagged or not.
    #[tokio::test]
    async fn review_when_checked_starts_a_clean_checked_head_at_once() {
        let pr = key();
        let store = Mutex::new(store_with_pr(&pr));
        let (start, mut begun) = mpsc::unbounded_channel();
        let starter = Starter {
            manual: watch::channel(ManualReviews::default()).1,
            start,
            checks: mpsc::unbounded_channel().0,
            runs: mpsc::unbounded_channel().0,
            skips: watch::channel(SkipRules::default()).1,
        };
        review_now(&pr, None, Start::WhenChecked, &store, &starter);
        let run = begun.try_recv().unwrap();
        assert!(store.lock().unwrap().starts_after_check(run.id).unwrap());
    }

    /// While a rate limit pauses polling, an intake is answered at once
    /// with the wait.
    #[tokio::test(start_paused = true)]
    async fn intake_refuses_with_the_wait_under_a_rate_limit_while_polling_is_paused() {
        use crate::poll::tests::{FakeGithub, key, poller};

        let github = FakeGithub::default();
        github.rate_limit.set(Some(Duration::from_secs(60)));
        let mut poller = poller(github);
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (intakes, mut intakes_rx) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let start = Instant::now();
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(30),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes_rx,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let ask = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let pr = key("org/other", 7);
            let (reply, stored) = oneshot::channel();
            let request = StoreRequest {
                keys: vec![pr],
                into: Target::Named(LabelName::parse("Batch").unwrap()),
                stack: false,
                source: None,
                queue: crate::intake::tests::idle_queue(),
            };
            intakes.send(IntakeAsk::Store { request, reply }).unwrap();
            (stored.await.unwrap(), Instant::now() - start)
        };
        let (_, (stored, at)) = tokio::join!(polling_forever, ask);
        assert_eq!(at.as_secs(), 5);
        let Ok(Added::RateLimited(wait)) = stored else {
            panic!("not refused: {stored:?}");
        };
        assert_eq!(wait.as_secs(), 55);
        assert!(poller.github().fetched.borrow().is_empty());
        assert_eq!(poller.store().tracked_prs().unwrap(), 0);
    }

    /// A rate limit a dashboard preview hit pauses polling as one the
    /// poller hit: a refresh asked for after it waits out the pause.
    #[tokio::test(start_paused = true)]
    async fn a_preview_rate_limit_pauses_polling() {
        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let pr = key("org/repo", 7);
        let github = FakeGithub::default();
        github
            .prs
            .borrow_mut()
            .insert(pr.clone(), snapshot(&pr, "alice", &[]));
        let mut poller = poller(github);
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (limits, mut limits_rx) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let start = Instant::now();
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(120),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits_rx,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let ask = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            limits
                .send(ApiError::RateLimited {
                    retry_after: Duration::from_secs(60),
                })
                .unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            refreshes.send(pr.clone()).unwrap();
        };
        let (stopped, ()) = tokio::join!(polling_forever, ask);
        assert!(stopped.is_err(), "poll_forever never returns");
        // Asked for at 10 s, fetched when the pause that began at 5 s ended.
        let github = poller.github();
        assert_eq!(*github.fetched.borrow(), std::slice::from_ref(&pr));
        let at = github.fetched_at.borrow()[0] - start;
        assert_eq!(at.as_secs(), 65);
        assert_eq!(polling.live.pause_left(), None);
    }

    /// A batch of refreshes stops where a preview's rate limit reaches it,
    /// and what's left stays queued.
    #[tokio::test(start_paused = true)]
    async fn a_preview_rate_limit_stops_a_refresh_batch() {
        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let batch = [key("org/a", 1), key("org/b", 2), key("org/c", 3)];
        let github = FakeGithub::default();
        for pr in &batch {
            github
                .prs
                .borrow_mut()
                .insert(pr.clone(), snapshot(pr, "alice", &[]));
        }
        let mut poller = poller(github);
        let mut pending = RefreshQueue::default();
        pending.extend(batch, Priority::Involved);
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (limits, mut limits_rx) = mpsc::unbounded_channel();
        limits
            .send(ApiError::RateLimited {
                retry_after: Duration::from_secs(30),
            })
            .unwrap();
        let (updates, _updates) = mpsc::unbounded_channel();
        let live = Live::new(&poller.config_arc(), None);
        let Queued {
            triggered, backoff, ..
        } = refresh_queued(
            &mut poller,
            &mut pending,
            &mut Asks {
                refreshes: &mut asked,
                tracks: &mut tracked,
                intakes: &mut intakes,
                previews: &mut limits_rx,
                summaries: mpsc::unbounded_channel().1,
                details: mpsc::unbounded_channel().1,
                gating: Gating::default(),
            },
            &mut HashSet::new(),
            &updates,
            &live,
            || false,
        )
        .await
        .unwrap();
        assert_eq!((triggered, backoff), (0, Some(Duration::from_secs(30))));
        assert!(poller.github().fetched.borrow().is_empty());
        assert_eq!(pending.len(), 3);

        // A rejected token ends `serve`.
        limits.send(ApiError::Unauthorized).unwrap();
        let ended = refresh_queued(
            &mut poller,
            &mut pending,
            &mut Asks {
                refreshes: &mut asked,
                tracks: &mut tracked,
                intakes: &mut intakes,
                previews: &mut limits_rx,
                summaries: mpsc::unbounded_channel().1,
                details: mpsc::unbounded_channel().1,
                gating: Gating::default(),
            },
            &mut HashSet::new(),
            &updates,
            &live,
            || false,
        )
        .await;
        assert!(ended.is_err());
    }

    /// A summary the run gate asks for is refreshed first and answered
    /// with what came of it; asked details are fetched in the same pass,
    /// each round a write the gate hears of.
    #[tokio::test]
    async fn the_poller_answers_the_gates_summaries_and_details() {
        use sanic_core::pr::{BodyState, Comment, Thread};

        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let (moved, detailed) = (key("org/a", 1), key("org/b", 2));
        // No profile covers it, so its refresh records nothing.
        let uncovered = key("elsewhere/x", 3);
        let github = FakeGithub::default();
        github
            .prs
            .borrow_mut()
            .insert(uncovered.clone(), snapshot(&uncovered, "alice", &[]));
        let mut pushed = snapshot(&moved, "alice", &[]);
        pushed.head_sha = "h2".into();
        github.prs.borrow_mut().insert(moved.clone(), pushed);
        let mut full = snapshot(&detailed, "alice", &[]);
        full.threads.push(Thread {
            id: "t1".into(),
            comments: vec![Comment {
                id: "c1".into(),
                author: "bob".into(),
                body: "hi".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                url: None,
                by_bot: false,
                reacted_at: None,
                published_at: None,
                reactions: vec![],
                edited_at: None,
                body_state: BodyState::Current,
            }],
            ..full.threads[0].clone()
        });
        let mut summary = full.clone();
        summary.threads[1].comments[0].body = String::new();
        github.prs.borrow_mut().insert(detailed.clone(), full);
        let mut poller = poller(github);
        let store = poller.store_mut();
        store
            .record_whole(&snapshot(&moved, "alice", &[]), "me", "default", &[])
            .unwrap();
        store
            .record_summary(&summary, "me", "default", &[])
            .unwrap();

        let (summaries, summaries_rx) = mpsc::unbounded_channel();
        let (details, details_rx) = mpsc::unbounded_channel();
        let (reply, summarized) = oneshot::channel();
        summaries.send((moved.clone(), reply)).unwrap();
        let (reply, unrecorded) = oneshot::channel();
        summaries.send((uncovered, reply)).unwrap();
        details.send(detailed.clone()).unwrap();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let (updates, _updates) = mpsc::unbounded_channel();
        let live = Live::new(&poller.config_arc(), None);
        let written = live.written.subscribe();
        let mut asks = Asks {
            refreshes: &mut asked,
            tracks: &mut tracked,
            intakes: &mut intakes,
            previews: &mut limits,
            summaries: summaries_rx,
            details: details_rx,
            gating: Gating::default(),
        };
        let Queued { backoff, .. } = refresh_queued(
            &mut poller,
            &mut RefreshQueue::default(),
            &mut asks,
            &mut HashSet::new(),
            &updates,
            &live,
            || false,
        )
        .await
        .unwrap();
        assert_eq!(backoff, None);
        let summarized = summarized.await.unwrap();
        assert!(summarized.fetched);
        assert!(!unrecorded.await.unwrap().fetched, "nothing was recorded");
        assert_eq!(
            poller
                .store()
                .review_request(&moved)
                .unwrap()
                .unwrap()
                .head_sha,
            "h2"
        );
        let states: Vec<_> = poller.store().threads(&detailed).unwrap()[1]
            .comments
            .iter()
            .map(|c| c.body_state)
            .collect();
        assert_eq!(states, [BodyState::Current]);
        assert!(written.has_changed().unwrap());
        assert!(
            asks.gating.details.next_due().is_none(),
            "nothing left to fetch"
        );
        assert!(live.detailing.borrow().is_empty());
    }

    /// A page's ask for a PR's comments refreshes the PR first, so an edit
    /// since is fetched too, then its details; asked again within
    /// `poll.min_refresh_secs`, it fetches no summary. With nothing asked,
    /// the poller drains what summaries left stale elsewhere.
    #[tokio::test]
    async fn a_pages_ask_refreshes_its_pr_first_then_the_drain_fills_in_the_rest() {
        use sanic_core::pr::{BodyState, Comment, Thread};

        use crate::poll::tests::{FakeGithub, Req, key, poller, snapshot};

        let comment = |id: &str, body: &str, edited_at: Option<&str>| Comment {
            id: id.into(),
            author: "bob".into(),
            body: body.into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            url: None,
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: edited_at.map(Into::into),
            body_state: BodyState::Current,
        };
        let with = |key: &PrKey, c: Comment| {
            let mut pr = snapshot(key, "alice", &[]);
            pr.threads.push(Thread {
                id: format!("t-{}", c.id),
                comments: vec![c],
                ..pr.threads[0].clone()
            });
            pr
        };
        let (asked, stale) = (key("org/a", 1), key("org/b", 2));
        let github = FakeGithub::default();
        let edited = comment("c1", "new", Some("2026-01-02T00:00:00Z"));
        github
            .prs
            .borrow_mut()
            .insert(asked.clone(), with(&asked, edited));
        github
            .prs
            .borrow_mut()
            .insert(stale.clone(), with(&stale, comment("s1", "hi", None)));
        let mut poller = poller(github);
        let store = poller.store_mut();
        store
            .record_whole(
                &with(&asked, comment("c1", "old", None)),
                "me",
                "default",
                &[],
            )
            .unwrap();
        store
            .record_summary(&with(&stale, comment("s1", "", None)), "me", "default", &[])
            .unwrap();

        let (details, details_rx) = mpsc::unbounded_channel();
        let (_refreshes, mut refreshes) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let (updates, _updates) = mpsc::unbounded_channel();
        let live = Live::new(&poller.config_arc(), None);
        let mut asks = Asks {
            refreshes: &mut refreshes,
            tracks: &mut tracked,
            intakes: &mut intakes,
            previews: &mut limits,
            summaries: mpsc::unbounded_channel().1,
            details: details_rx,
            gating: Gating::default(),
        };
        let mut pending = RefreshQueue::default();
        for _ in 0..2 {
            details.send(asked.clone()).unwrap();
            let Queued { backoff, .. } = refresh_queued(
                &mut poller,
                &mut pending,
                &mut asks,
                &mut HashSet::new(),
                &updates,
                &live,
                || false,
            )
            .await
            .unwrap();
            assert_eq!(backoff, None);
        }
        let ids = |list: &[&str]| -> Vec<String> { list.iter().map(|&id| id.into()).collect() };
        assert_eq!(
            *poller.github().requests.borrow(),
            [
                Req::Summaries(vec![asked.clone()]),
                Req::Bodies(ids(&["c1"]), vec![]),
                Req::Bodies(ids(&["s1"]), vec![]),
            ]
        );
        for (key, body) in [(&asked, "new"), (&stale, "hi")] {
            let c = &poller.store().threads(key).unwrap()[1].comments[0];
            assert_eq!((c.body.as_str(), c.body_state), (body, BodyState::Current));
        }
        assert!(live.detailing.borrow().is_empty());
    }

    /// A refresh the dashboard asks for after a post asks for the PR's
    /// details once its summary is in, and a PR added by URL has its
    /// details asked for once it's stored, starting its
    /// `poll.min_refresh_secs`.
    #[tokio::test]
    async fn a_refresh_and_a_pr_added_by_url_ask_for_their_details() {
        use crate::poll::tests::{FakeGithub, key, poller, snapshot};

        let (refreshed, tracked) = (key("org/a", 1), key("org/b", 2));
        let github = FakeGithub::default();
        for key in [&refreshed, &tracked] {
            github
                .prs
                .borrow_mut()
                .insert(key.clone(), snapshot(key, "alice", &[]));
        }
        let mut poller = poller(github);
        let mut gating = Gating::default();
        let mut pending = RefreshQueue::default();
        let asked = |gating: &Gating| -> Vec<PrKey> { gating.details.keys().cloned().collect() };

        gating.refresh(&poller, refreshed.clone(), &mut pending);
        assert_eq!(pending.pop(), Some((refreshed.clone(), Priority::Asked)));
        assert!(asked(&gating).is_empty(), "not before its summary");
        let summarized = Summarized {
            fetched: true,
            pushed: false,
        };
        gating.summarized(&refreshed, Duration::from_mins(1), true, summarized);
        assert_eq!(asked(&gating), std::slice::from_ref(&refreshed));

        let (reply, answer) = oneshot::channel();
        let (updates, mut updates_rx) = mpsc::unbounded_channel();
        let wait = serve_track(&mut poller, (tracked.clone(), reply), &mut gating, &updates)
            .await
            .unwrap();
        let added = updates_rx.try_recv().unwrap();
        assert!(added.added && added.triggers.is_empty(), "{added:?}");
        assert_eq!(wait, None);
        assert!(matches!(answer.await.unwrap(), Ok(Fetched::Stored(_))));
        let mut asked = asked(&gating);
        asked.sort();
        assert_eq!(asked, [refreshed, tracked.clone()]);
        assert!(gating.summarized_at.contains_key(&tracked));
    }

    /// The review that replaces a run you started of a head the PR moved
    /// past goes through Review now, flagged to start once its head's check
    /// finds nothing; findings on the PR from its old head hold it.
    #[tokio::test]
    async fn a_hand_started_runs_replacement_waits_for_a_clean_check() {
        let pr = key();
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&pr_snapshot(&pr), "me", "p", &[])
            .unwrap();
        let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
        store.record_check(&pr, "b1", "h1", Ok(&found)).unwrap();
        let moved = PrSnapshot {
            head_sha: "h2".into(),
            ..pr_snapshot(&pr)
        };
        store.record_whole(&moved, "me", "p", &[]).unwrap();
        store.record_check(&pr, "b1", "h2", Ok(&[])).unwrap();
        let store = Mutex::new(store);
        let (start, mut begun) = mpsc::unbounded_channel();
        let (checks, mut checking) = mpsc::unbounded_channel();
        let starter = Starter {
            manual: watch::channel(ManualReviews::default()).1,
            start,
            checks,
            runs: mpsc::unbounded_channel().0,
            skips: watch::channel(SkipRules::default()).1,
        };
        let replace = Replace::ByHand {
            key: pr.clone(),
            effort: Some(Effort::High),
        };
        replace_moved(replace, &store, &starter, "me");
        assert!(
            begun.try_recv().is_err(),
            "started past the old head's findings"
        );
        assert!(checking.try_recv().is_err());
        let store = store.lock().unwrap();
        let run = store.queued_review(&pr).unwrap().unwrap();
        assert_eq!(run.request.head_sha, "h2");
        assert_eq!(run.effort, Some(Effort::High));
        assert!(store.run_by_hand(run.id).unwrap());
        assert!(store.starts_after_check(run.id).unwrap());
    }

    /// With no effort of its own, the replacement goes by its PR's, also as that
    /// changes while it waits; one of its own stays.
    #[tokio::test]
    async fn a_replacement_follows_its_prs_effort_unless_it_has_its_own() {
        for own in [None, Some(Effort::Max)] {
            let pr = key();
            let mut store = Store::open_in_memory().unwrap();
            store
                .record_whole(&pr_snapshot(&pr), "me", "p", &[])
                .unwrap();
            store.set_pr_effort(&pr, Some(Effort::High)).unwrap();
            let store = Mutex::new(store);
            let starter = Starter {
                manual: watch::channel(ManualReviews::default()).1,
                start: mpsc::unbounded_channel().0,
                checks: mpsc::unbounded_channel().0,
                runs: mpsc::unbounded_channel().0,
                skips: watch::channel(SkipRules::default()).1,
            };
            let replace = Replace::ByHand {
                key: pr.clone(),
                effort: own,
            };
            replace_moved(replace, &store, &starter, "me");
            let store = store.lock().unwrap();
            let run = store.queued_review(&pr).unwrap().unwrap();
            assert_eq!(run.effort, own.or(Some(Effort::High)));
            store.set_pr_effort(&pr, Some(Effort::Low)).unwrap();
            let now = store.run_effort(run.id).unwrap();
            assert_eq!(now, own.or(Some(Effort::Low)));
        }
    }

    /// An automatic run's replacement is queued as intake queues one, and
    /// handed to the hold.
    #[tokio::test]
    async fn an_automatic_runs_replacement_is_queued_under_the_hold() {
        let pr = key();
        let mut store = Store::open_in_memory().unwrap();
        let moved = PrSnapshot {
            head_sha: "h2".into(),
            ..pr_snapshot(&pr)
        };
        store.record_whole(&moved, "me", "p", &[]).unwrap();
        let store = Mutex::new(store);
        let (start, mut begun) = mpsc::unbounded_channel();
        let (runs, mut held) = mpsc::unbounded_channel();
        let starter = Starter {
            manual: watch::channel(ManualReviews::default()).1,
            start,
            checks: mpsc::unbounded_channel().0,
            runs,
            skips: watch::channel(SkipRules::default()).1,
        };
        replace_moved(Replace::Automatic(pr.clone()), &store, &starter, "me");
        assert!(begun.try_recv().is_err(), "never started past the hold");
        let run = held.try_recv().unwrap();
        assert_eq!(run.request.head_sha, "h2");
        assert!(!store.lock().unwrap().run_by_hand(run.id).unwrap());
    }

    /// What stops a preview reaches the poller, and the pause holds the
    /// next preview at once, without reading GitHub.
    #[tokio::test(start_paused = true)]
    async fn a_preview_that_hits_a_rate_limit_tells_the_poller_and_pauses_the_next() {
        use sanic_web::Control as _;

        let dir = tempfile::TempDir::new().unwrap();
        let config = Arc::new(test_config());
        let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let (limits, mut limits_rx) = mpsc::unbounded_channel();
        let control = idle_control(dir.path(), &store, &config, limits);
        let live = Arc::clone(&control.live);
        control.tell_poller(&ApiError::RateLimited {
            retry_after: Duration::from_secs(60),
        });
        assert!(matches!(
            limits_rx.try_recv(),
            Ok(ApiError::RateLimited { retry_after }) if retry_after == Duration::from_secs(60)
        ));
        assert_eq!(live.pause_left(), Some(Duration::from_secs(60)));
        // A shorter limit doesn't shorten the pause.
        control.tell_poller(&ApiError::RateLimited {
            retry_after: Duration::from_secs(10),
        });
        assert_eq!(live.pause_left(), Some(Duration::from_secs(60)));
        // Another failure isn't the poller's to hear.
        control.tell_poller(&ApiError::Other(eyre!("boom")));
        let _ = limits_rx.try_recv();
        assert!(limits_rx.try_recv().is_err());

        tokio::time::sleep(Duration::from_secs(20)).await;
        let previewed = control.intake_preview(vec![key()]).await.unwrap();
        assert_eq!(previewed, Previewed::RateLimited(Duration::from_secs(40)));
        tokio::time::sleep(Duration::from_secs(41)).await;
        assert_eq!(live.pause_left(), None);
    }

    /// `sanic-review labels add`'s requests go through intake on the poll
    /// loop, which decides the kind: someone else's PR joins a review
    /// group and has its review queued, and yours is refused from it.
    #[tokio::test(start_paused = true)]
    async fn labels_add_requests_go_through_intake() {
        use crate::intake::tests::Rig;
        use crate::poll::tests::FakeGithub;

        let (mut rig, mut runs_rx) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        let mut polling = Polling::new(&rig.poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (intakes, mut intakes_rx) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let control = DashboardControl {
            requests: mpsc::unbounded_channel().0,
            refreshes: mpsc::unbounded_channel().0,
            details: mpsc::unbounded_channel().0,
            tracks: mpsc::unbounded_channel().0,
            intakes,
            github: idle_github(),
            previews: Semaphore::new(1),
            limits: mpsc::unbounded_channel().0,
            runs: rig.runs.clone(),
            skips: rig.skips.subscribe(),
            manual: rig.manual.subscribe(),
            store: Arc::clone(&rig.run_store),
            started: mpsc::unbounded_channel().0,
            data_dir: polling.dir.path().to_owned(),
            config_path: config_path.clone(),
            worker: Arc::new(Worker::new(
                polling.dir.path(),
                Arc::clone(&rig.run_store),
                rig.poller.config(),
                "me",
            )),
            live: Arc::new(Live::new(&rig.poller.config_arc(), None)),
        };
        let yours = rig.pr("org/other", 2, "me");
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(30),
            poll_forever(
                &mut rig.poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes_rx,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let ask = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let request = |key: &PrKey, label: &str| GroupRequest {
                id: 0,
                key: key.clone(),
                label: label.into(),
            };
            let theirs = group_add(&control, &request(&pr, "chili dogs"))
                .await
                .unwrap();
            let mine = group_add(&control, &request(&yours, "Chili Dogs"))
                .await
                .unwrap();
            let unnamed = group_add(&control, &request(&pr, " ")).await.unwrap();
            (theirs, mine, unnamed)
        };
        let (_, (theirs, mine, unnamed)) = tokio::join!(polling_forever, ask);
        assert_eq!(
            theirs,
            (
                true,
                "Added org/other#1 to chili dogs and queued 1 review.".into()
            )
        );
        assert_eq!(runs_rx.try_recv().unwrap().request.key, pr);
        assert!(!mine.0, "{mine:?}");
        assert!(
            mine.1.starts_with(
                "org/other#2 is your own PR, and chili dogs is a group of PRs you review"
            ),
            "{mine:?}"
        );
        assert_eq!(unnamed, (false, "a label needs a name".into()));
        let labels = rig.view().labels(false).unwrap();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].members, 1);
    }

    /// A PR the store doesn't track brings its stack too, once intake has
    /// read which it's in: yours, or someone else's. A member in a group of
    /// its own stays there, and the answer says so.
    #[tokio::test(start_paused = true)]
    async fn labels_add_of_an_unseen_pr_brings_its_stack() {
        use sanic_core::stack::{GitHubStack, StackPlace};

        use crate::intake::tests::Rig;
        use crate::poll::tests::FakeGithub;

        let (mut rig, _runs_rx) = Rig::new(FakeGithub::default(), "");
        let member = |number: u32, author: &str, stack: u32, position: u32| {
            let key = rig.pr("org/other", number, author);
            rig.edit(&key, |snap| {
                snap.stack = Some(GitHubStack {
                    place: StackPlace {
                        number: stack,
                        position,
                        size: 3,
                    },
                    members: Vec::new(),
                });
            });
            let snap = rig.github().prs.borrow()[&key].clone();
            (key, snap)
        };
        let [stays, mut joins, yours] = [1, 2, 3].map(|n| member(n, "me", 7, n));
        // Outside the recency window, so it's read from GitHub again.
        joins.1.updated_at = Some("2001-06-23T00:00:00Z".into());
        let [below, theirs] = [4, 5].map(|n| member(n, "alice", 8, n));
        {
            let mut store = rig.run_store.lock().unwrap();
            for (_, snap) in [&stays, &joins, &below] {
                store.record_whole(snap, "me", "p", &[]).unwrap();
            }
            let rings = LabelName::parse("rings").unwrap();
            store.add_mine(&stays.0, &rings, "me", 1).unwrap();
        }
        let mut polling = Polling::new(&rig.poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (intakes, mut intakes_rx) = mpsc::unbounded_channel();
        let (limits, mut limits_rx) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let config = rig.poller.config_arc();
        let control = DashboardControl {
            intakes,
            runs: rig.runs.clone(),
            skips: rig.skips.subscribe(),
            manual: rig.manual.subscribe(),
            ..idle_control(polling.dir.path(), &rig.run_store, &config, limits)
        };
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(30),
            poll_forever(
                &mut rig.poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes_rx,
                    previews: &mut limits_rx,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let ask = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let request = |key: &PrKey, label: &str| GroupRequest {
                id: 0,
                key: key.clone(),
                label: label.into(),
            };
            let mine = group_add(&control, &request(&yours.0, "spin dash")).await;
            let others = group_add(&control, &request(&theirs.0, "chili dogs")).await;
            (mine.unwrap(), others.unwrap())
        };
        let (_, (mine, others)) = tokio::join!(polling_forever, ask);
        assert!(mine.0 && others.0, "{mine:?} {others:?}");
        assert!(
            mine.1
                .contains("org/other#3 and its stack (org/other#2) to spin dash"),
            "{mine:?}"
        );
        assert!(
            mine.1.contains("Left org/other#1 of its stack in rings."),
            "{mine:?}"
        );
        assert!(
            others
                .1
                .contains("org/other#5 and its stack (org/other#4) to chili dogs"),
            "{others:?}"
        );
        let store = rig.view();
        let group = |key: &PrKey| store.membership(key).unwrap().unwrap().name;
        assert_eq!(group(&stays.0), "rings");
        assert_eq!(group(&joins.0), "spin dash");
        assert_eq!(group(&yours.0), "spin dash");
        assert_eq!(group(&below.0), "chili dogs");
    }

    /// The dashboard's calls reach the poll loop, which serves them, and
    /// what's refused for its size never gets there.
    #[tokio::test(start_paused = true)]
    async fn the_dashboard_adds_a_batch_through_the_poll_loop() {
        use sanic_web::Control as _;

        use crate::intake::tests::{Rig, name};
        use crate::poll::tests::{FakeGithub, key};

        let (mut rig, mut runs_rx) = Rig::new(FakeGithub::default(), "");
        let pr = rig.pr("org/other", 1, "alice");
        let mut polling = Polling::new(&rig.poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (intakes, mut intakes_rx) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let control = DashboardControl {
            requests: mpsc::unbounded_channel().0,
            refreshes: mpsc::unbounded_channel().0,
            details: mpsc::unbounded_channel().0,
            tracks: mpsc::unbounded_channel().0,
            intakes,
            github: idle_github(),
            previews: Semaphore::new(1),
            limits: mpsc::unbounded_channel().0,
            runs: rig.runs.clone(),
            skips: rig.skips.subscribe(),
            manual: rig.manual.subscribe(),
            store: Arc::clone(&rig.run_store),
            started: mpsc::unbounded_channel().0,
            data_dir: polling.dir.path().to_owned(),
            config_path: config_path.clone(),
            worker: Arc::new(Worker::new(
                polling.dir.path(),
                Arc::clone(&rig.run_store),
                rig.poller.config(),
                "me",
            )),
            live: Arc::new(Live::new(&rig.poller.config_arc(), None)),
        };
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(30),
            poll_forever(
                &mut rig.poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes_rx,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let ask = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let many: Vec<PrKey> = (1..=51).map(|n| key("org/other", n)).collect();
            let refused = control
                .intake(many.clone(), name("Batch"), None)
                .await
                .unwrap();
            let preview = control.intake_preview(many).await;
            let none = control.intake(vec![], name("Batch"), None).await.unwrap();
            let added = control
                .intake(vec![pr.clone()], name("Batch"), Some("a post".into()))
                .await
                .unwrap();
            (refused, preview, none, added)
        };
        let (_, (refused, preview, none, added)) = tokio::join!(polling_forever, ask);
        assert_eq!(refused, Intake::Refused(IntakeRefusal::TooManyPrs));
        assert!(preview.is_err());
        assert_eq!(none, Intake::Refused(IntakeRefusal::NoPrs));
        let Intake::Done(added) = added else {
            panic!("not added: {added:?}");
        };
        assert_eq!((added.added, added.queued), (1, 1));
        assert_eq!(runs_rx.try_recv().unwrap().request.key, pr);
        // Only the accepted batch was fetched.
        assert_eq!(*rig.github().fetched.borrow(), std::slice::from_ref(&pr));
        let labels = rig.view().labels(false).unwrap();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0].source.as_deref(), Some("a post"));
    }

    /// The seconds after the start at which `poll_forever` synced and ran
    /// the extras, over `secs` of the paused clock, beside `driver`, which
    /// reports presence through the poller's `Syncs`.
    async fn syncs_over<F: Future<Output = ()>>(
        secs: u64,
        driver: impl FnOnce(Syncs) -> F,
    ) -> (Vec<u64>, Vec<u64>) {
        use crate::poll::tests::{FakeGithub, poller};

        let mut poller = poller(FakeGithub::default());
        let mut polling = Polling::new(&poller);
        let (updates, _updates) = mpsc::unbounded_channel();
        let (_refreshes, mut asked) = mpsc::unbounded_channel();
        let (_tracks, mut tracked) = mpsc::unbounded_channel();
        let (_intakes, mut intakes) = mpsc::unbounded_channel();
        let (_limits, mut limits) = mpsc::unbounded_channel();
        let config_path = polling.dir.path().join("config.toml");
        let syncs = polling.live.syncs.clone();
        let start = Instant::now();
        let polling_forever = tokio::time::timeout(
            Duration::from_secs(secs),
            poll_forever(
                &mut poller,
                &mut polling.watcher,
                &config_path,
                &updates,
                Asks {
                    refreshes: &mut asked,
                    tracks: &mut tracked,
                    intakes: &mut intakes,
                    previews: &mut limits,
                    summaries: mpsc::unbounded_channel().1,
                    details: mpsc::unbounded_channel().1,
                    gating: Gating::default(),
                },
                &polling.worker,
                &polling.live,
            ),
        );
        let (stopped, ()) = tokio::join!(polling_forever, driver(syncs));
        assert!(stopped.is_err(), "poll_forever never returns");
        let (searched, counted) = &*poller.github().searched_at.borrow();
        // Two searches to a sync, two counts to the extras.
        let at = |times: &Vec<Instant>| -> Vec<u64> {
            times
                .iter()
                .step_by(2)
                .map(|at| (*at - start).as_secs())
                .collect()
        };
        (at(searched), at(counted))
    }

    /// With nothing in front, a sync runs every `poll.reconcile_secs`, and
    /// the extras with it.
    #[tokio::test(start_paused = true)]
    async fn unfocused_syncs_run_on_the_reconcile_interval() {
        let (syncs, extras) = syncs_over(1500, |_| async {}).await;
        assert_eq!(syncs, [0, 600, 1200]);
        assert_eq!(extras, [0, 600, 1200]);
    }

    /// While a tab is in view, a sync runs every `poll.min_refresh_secs`:
    /// from when it says so, until it says it's hidden or stops saying
    /// it's in view for longer than the timeout. Then the timed sync is
    /// due `poll.reconcile_secs` after the last sync. The extras keep
    /// their own interval throughout.
    #[tokio::test(start_paused = true)]
    async fn the_focused_cadence_follows_presence() {
        // In view from 100 s, beating every second, then hidden at 250 s:
        // syncs once on focus, then every minute while it's in view.
        let (syncs, extras) = syncs_over(1000, |syncs| async move {
            tokio::time::sleep(Duration::from_secs(100)).await;
            for _ in 0..150 {
                syncs.tab("a", true, Duration::ZERO);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            syncs.tab("a", false, Duration::ZERO);
        })
        .await;
        assert_eq!(syncs, [0, 100, 160, 220, 820]);
        assert_eq!(extras, [0, 600]);

        // Beating up to 330 s, then silent: it counts as gone once its
        // last report is older than the timeout, a few seconds later, so
        // the next focused sync, at 360 s, doesn't run.
        let (syncs, _) = syncs_over(1000, |syncs| async move {
            for _ in 0..=330 {
                syncs.tab("a", true, Duration::ZERO);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await;
        assert!(crate::sync::TAB_EXPIRY < Duration::from_secs(30));
        assert_eq!(syncs, [0, 60, 120, 180, 240, 300, 900]);
    }

    /// Coming to the front within `poll.min_refresh_secs` of the last
    /// sync waits out the rest of it rather than syncing at once.
    #[tokio::test(start_paused = true)]
    async fn focus_soon_after_a_sync_waits_out_the_interval() {
        // In view from 30 s, beating every second, then hidden at 105 s.
        let (syncs, _) = syncs_over(1000, |syncs| async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            for _ in 0..75 {
                syncs.tab("a", true, Duration::ZERO);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            syncs.tab("a", false, Duration::ZERO);
        })
        .await;
        assert_eq!(syncs, [0, 60, 660]);
    }

    /// A visible tab nobody uses leaves the focused cadence once its last
    /// input is older than the idle window, though it still reports, and
    /// comes back at its next input.
    #[tokio::test(start_paused = true)]
    async fn a_visible_tab_left_alone_drops_to_the_timed_sync() {
        let idle_secs = crate::sync::TAB_IDLE.as_secs();
        let (syncs, _) = syncs_over(idle_secs + 670, |syncs| async move {
            let mut at = 0;
            while at < idle_secs + 600 {
                syncs.tab("a", true, Duration::from_secs(at));
                tokio::time::sleep(Duration::from_secs(1)).await;
                at += 1;
            }
            // Used again, and still beating.
            for idle in 0..70 {
                syncs.tab("a", true, Duration::from_secs(idle));
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await;
        // Every minute while it was used lately; then the timed sync, a
        // whole interval after the last; then every minute again.
        let last_focused = (idle_secs - 1) / 60 * 60;
        let mut expected: Vec<u64> = (0..=last_focused).step_by(60).collect();
        let timed = last_focused + 600;
        expected.extend([timed, idle_secs + 600, idle_secs + 660]);
        assert_eq!(syncs, expected);
    }

    /// Syncs every minute while something is in front never put the
    /// extras off.
    #[tokio::test(start_paused = true)]
    async fn focus_syncs_never_postpone_the_extras() {
        let (syncs, extras) = syncs_over(1300, |syncs| async move {
            syncs.tui_report(true);
        })
        .await;
        assert_eq!(syncs.len(), 22, "{syncs:?}");
        assert_eq!(extras, [0, 600, 1200]);
    }

    /// Refresh now syncs at once, past the interval, and runs the extras
    /// too.
    #[tokio::test(start_paused = true)]
    async fn refresh_now_syncs_and_runs_the_extras_at_once() {
        let (syncs, extras) = syncs_over(400, |syncs| async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            assert_eq!(syncs.ask(false), SyncAsk::Recent(Duration::from_secs(10)));
            assert!(!syncs.refreshing());
            assert_eq!(syncs.ask(true), SyncAsk::Started);
            assert!(syncs.refreshing());
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(!syncs.refreshing(), "its sync is over");
        })
        .await;
        assert_eq!(syncs, [0, 10]);
        assert_eq!(extras, [0, 10]);
    }
}
