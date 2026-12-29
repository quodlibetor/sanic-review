//! `sanic-review chat`, and the TUI's `c`: talk with the agent that did a
//! review, in a fresh copy of that review's worktree.
//!
//! Claude Code keys sessions by directory, so the worktree is checked out
//! again at the path the review used, `<data-dir>/worktrees/<run id>`. It's
//! removed when the chat ends, however it ends.
//!
//! The agent asks `serve` for repositories and code searches as a review's
//! does. `serve` needn't be running for the chat to start, or to get back what
//! its session had checked out, which is done here.
//!
//! Each step before and after the agent's session says what it's doing on
//! stderr, since checking out a large repo can take a while; stdout carries
//! only what `--print-command` and `--cleanup` print.

use std::{
    fs::File,
    path::{Path, PathBuf},
    pin::Pin,
    process::ExitStatus,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use color_eyre::{
    Section,
    eyre::{Report, Result, WrapErr, bail, eyre},
};
use rustix::process::{Pid, kill_process};
use sanic_core::{
    clock::SystemClock,
    config::{Config, default_config_path, default_data_dir},
    hold::{CLAUDE_HOLD_WHY, CLAUDE_UNCHECKED_WHY, ClaudeHold, Shown},
    pr::PrKey,
    run::{Lost, QueuedRun},
};
use sanic_github::{Client, Token};
use sanic_runner::{
    chat::{ChatCommand, ChatTools},
    extra::{Extras, Owner},
    mirror::Step,
    place::Place,
    program, prompt,
    review::{AgentProfile, AgentTools, GivenBack, ReferenceDir, ReviewRunner, RunSettings},
    vcs::VcsResolver,
};
use sanic_store::{OpenChat, SessionCheckout, SessionRun, Store};
use tokio::{
    process::Child,
    signal::unix::{Signal, SignalKind, signal},
};

use crate::{
    consent,
    ended::{self, tell},
    mcp::{
        access::{Access, Terms, back::none_given_back},
        chats,
    },
    references::References,
    visibility::{Visibilities, narrow},
};

#[allow(clippy::struct_excessive_bools, reason = "each is a flag")]
#[derive(Debug, clap::Args)]
pub struct ChatArgs {
    /// The PR, as its github.com URL (its latest run with a session), or a
    /// run id.
    target: String,

    /// Let the agent edit files (Edit, Write), in the worktree only. The
    /// worktree, edits included, is thrown away when the chat ends. It can
    /// still search code on GitHub, but not check other repositories out.
    #[arg(long)]
    allow_edits: bool,

    /// Print the command to run instead of running it. The worktree, and
    /// what the agent checks out, stay until `sanic-review chat --cleanup <run id>`.
    #[arg(long, conflicts_with = "cleanup")]
    print_command: bool,

    /// If the PR is held for its `.claude` changes, or the commit the run reviewed
    /// isn't checked for any, start past the warning that this prints without
    /// asking.
    #[arg(long, conflicts_with = "cleanup")]
    past_hold: bool,

    /// Remove what a `--print-command` chat of this run left. Refuses while
    /// it's open.
    #[arg(long)]
    cleanup: bool,

    /// Config file; defaults to ~/.config/sanic-review/config.toml.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Where the database lives; defaults to ~/.local/share/sanic-review.
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

/// Where a chat finds its config and data.
#[derive(Debug, Clone)]
pub struct Paths {
    pub config: PathBuf,
    pub data_dir: PathBuf,
}

/// Which run to chat with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The PR's latest run with a session.
    Pr(PrKey),
    Run(i64),
}

impl Target {
    fn parse(text: &str) -> Result<Self> {
        match text.parse() {
            Ok(id) => Ok(Self::Run(id)),
            Err(_) => Ok(Self::Pr(
                PrKey::parse_url(text).wrap_err("not a run id either")?,
            )),
        }
    }
}

pub async fn run(args: ChatArgs) -> Result<()> {
    // Absolute, as `serve` makes them: git runs in the mirror, and the
    // worktree path has to match the review's exactly.
    let paths = Paths {
        config: std::path::absolute(match args.config {
            Some(path) => path,
            None => default_config_path()?,
        })?,
        data_dir: std::path::absolute(match args.data_dir {
            Some(dir) => dir,
            None => default_data_dir()?,
        })?,
    };
    let target = Target::parse(&args.target)?;
    if args.cleanup {
        let removed = cleanup(&paths, &target).await?;
        println!("removed {}", removed.display());
        return Ok(());
    }
    let kind = Kind {
        allow_edits: args.allow_edits,
        printed: args.print_command,
        past_hold: args.past_hold,
    };
    let mut ended = ended::Ended::listen();
    let ended = ended.recv();
    tokio::pin!(ended);
    let chat = Chat::prepare(&paths, &target, kind, ended.as_mut()).await?;
    if args.print_command {
        println!("{}", chat.command.shell_line());
        tell!(
            "the worktree stays; remove it with `sanic-review chat --cleanup {}`",
            chat.session.run.id
        );
        return Ok(());
    }
    chat.run(ended).await
}

/// What sort of chat to start.
#[derive(Debug, Clone, Copy, Default)]
pub struct Kind {
    pub allow_edits: bool,
    /// Whether it's only printed, for you to run.
    pub printed: bool,
    /// Whether to start past a `.claude` warning without asking you. One that's
    /// only printed never asks: you run it, or don't.
    pub past_hold: bool,
}

/// A chat ready to start: the worktree is checked out.
pub struct Chat {
    session: SessionRun,
    /// If its profile lets agents ask for repositories.
    asking: Option<Asking>,
    /// Held, so they stay while the chat does.
    _references: Vec<ReferenceDir>,
    pub command: ChatCommand,
    place: Placed,
}

impl Chat {
    /// Finds `target`'s session and checks its worktree out again. Refuses
    /// while someone has that path, or something is there: another chat, or a
    /// run that resumed a session there. A run gets its session when it
    /// finishes, so it's never still running itself. Interrupted, it leaves
    /// nothing behind. `ended` resolving interrupts it as Ctrl-C does.
    pub async fn prepare(
        paths: &Paths,
        target: &Target,
        kind: Kind,
        mut ended: Pin<&mut impl Future<Output = ()>>,
    ) -> Result<Self> {
        let config = Config::load(&paths.config, &VcsResolver)?;
        let session = find(paths, target)?;
        // From here on Ctrl-C is only what this makes of it: one that comes while
        // nothing waits for it counts once something does.
        let mut interrupt = signal(SignalKind::interrupt()).wrap_err("listening for Ctrl-C")?;
        let shown = warn_of_claude(paths, &session.run, None, kind.printed, async || {
            ask(kind, interrupted(&mut interrupt, ended.as_mut())).await
        })
        .await?;
        let place = Placed::take(paths, &session.run).await?;
        let mut asking = None;
        let ready = tokio::select! {
            ready = Self::ready(paths, &config, &session, kind, &mut asking) => ready,
            () = interrupted(&mut interrupt, ended.as_mut()) => Err(eyre!("interrupted")),
        };
        // That took a while, and more may have been found meanwhile.
        let ready = match ready {
            Ok(ready) => {
                warn_of_claude(paths, &session.run, Some(shown), kind.printed, async || {
                    ask(kind, interrupted(&mut interrupt, ended.as_mut())).await
                })
                .await
                .map(|_| ready)
            }
            Err(err) => Err(err),
        };
        match ready {
            Ok((command, references)) => Ok(Self {
                session,
                asking,
                _references: references,
                command,
                place,
            }),
            Err(err) => {
                tell!("removing {}", place.path.display());
                place.clear(asking).await;
                Err(err)
            }
        }
    }

    /// Everything that takes a while: the worktree, the snapshots its review
    /// had, and in `opened`, as soon as it's on record, what lets its agent
    /// ask for more. Its caller has the place, and clears that if this fails
    /// or is dropped.
    async fn ready(
        paths: &Paths,
        config: &Config,
        session: &SessionRun,
        kind: Kind,
        opened: &mut Option<Asking>,
    ) -> Result<(ChatCommand, Vec<ReferenceDir>)> {
        let allow_edits = kind.allow_edits;
        let run = &session.run;
        let runner = ReviewRunner::new(&paths.data_dir);
        let profile = config
            .profiles
            .iter()
            .find(|p| p.name == run.request.profile)
            .ok_or_else(|| {
                eyre!(
                    "profile `{}`, which ran the review, is no longer configured",
                    run.request.profile
                )
            })?;
        let mut settings = RunSettings::new(
            AgentProfile::from(profile),
            &config.runner,
            &config.github.git_url,
        );
        // `serve` narrows what the chat asks for itself, for each call.
        let terms = Terms::of(run, settings.profile.reach.clone(), &settings);
        let github = github(config);
        narrow_for(paths, run, github.as_ref(), &mut settings.profile).await?;
        let given = Store::open(&paths.data_dir.join("state.db"))?.session_given(run.id)?;
        let lost = settings.profile.lost(given.as_ref());
        if let Some(lost) = &lost {
            warn_lost(run.id, lost);
        }
        // Edits reach every directory a chat has, so it gets none then.
        if !allow_edits {
            // The chat goes on in the run's own session, so what it reads can
            // end up in a later run that resumes that.
            let read_paths = settings.profile.settle_read_paths();
            Store::open(&paths.data_dir.join("state.db"))?
                .add_given_read_paths(run.id, &read_paths)?;
            settings.references = references(paths, run.id, &settings).await?;
            let data_tools = &settings.profile.data_tools;
            let names: Vec<_> = data_tools.iter().map(|tool| tool.name.clone()).collect();
            Store::open(&paths.data_dir.join("state.db"))?.add_given_data_tools(run.id, &names)?;
        }
        let command = runner.chat_command(run, &session.session_id, &settings, allow_edits);
        if command.asks.is_some() {
            // First, so that what's checked out next is cleaned up whatever
            // becomes of this process.
            *opened = Some(
                Asking::open(paths, run, kind).wrap_err("letting the chat ask `serve` for more")?,
            );
        }
        let req = &run.request;
        let dir = runner.worktree_path(run);
        runner
            .chat_worktree(run, &settings.git_url, |step| match step {
                Step::Waiting => tell!(
                    "waiting for the {} mirror, which a review or another chat is checking out from",
                    req.key.repo
                ),
                Step::Fetching => tell!("fetching {}", req.key.url()),
                Step::CheckingOut => tell!(
                    "checking out {} into {}",
                    req.head_sha.get(..8).unwrap_or(&req.head_sha),
                    dir.display()
                ),
            })
            .await
            .wrap_err_with(|| format!("checking out run {}'s worktree", run.id))?
            .ok_or_else(|| in_use(&dir, run.id))?;
        if let (Some(tools), Some(asking)) = (&command.asks, &*opened) {
            asking
                .ready(tools, terms, github, lost.as_ref())
                .await
                .wrap_err("letting the chat ask `serve` for more")?;
        }
        Ok((command, settings.references))
    }

    /// Runs the chat in the foreground, then removes the worktree. Ctrl-C
    /// belongs to the agent meanwhile. `ended` resolving ends the agent.
    pub async fn run(self, ended: impl Future<Output = ()>) -> Result<()> {
        let mut command = tokio::process::Command::from(self.command.command());
        let program = self.command.program.display().to_string();
        tell!("starting `{program}`");
        let ignore_interrupts =
            tokio::spawn(async { while tokio::signal::ctrl_c().await.is_ok() {} });
        let status = match command.spawn() {
            Ok(child) => over(child, ended)
                .await
                .wrap_err_with(|| format!("waiting for `{program}`")),
            Err(err) => Err(err).wrap_err_with(|| format!("starting `{program}`")),
        };
        tell!("removing {}", self.place.path.display());
        self.place.clear(self.asking).await;
        ignore_interrupts.abort();
        let status = status?;
        if !status.success() {
            tracing::debug!(%status, "the chat ended");
        }
        Ok(())
    }
}

/// How long an agent gets to stop before it's killed.
const STOP_LIMIT: Duration = Duration::from_secs(3);

/// Waits for the agent to end, or ends it once `ended` resolves.
async fn over(mut child: Child, ended: impl Future<Output = ()>) -> std::io::Result<ExitStatus> {
    tokio::select! {
        status = child.wait() => return status,
        () = ended => {}
    }
    let pid = child.id().and_then(|id| Pid::from_raw(id.try_into().ok()?));
    if let Some(pid) = pid {
        // It may be gone by now.
        let _ = kill_process(pid, rustix::process::Signal::TERM);
    }
    if let Ok(status) = tokio::time::timeout(STOP_LIMIT, child.wait()).await {
        return status;
    }
    child.kill().await?;
    child.wait().await
}

/// A chat's hold on its worktree path, where nothing was when it took it, so
/// all that's there now is its own.
struct Placed {
    runner: ReviewRunner,
    run: QueuedRun,
    path: PathBuf,
    _held: Place,
}

impl Placed {
    /// Takes `run`'s worktree path, if it's free, and ends the chats on record
    /// there: whether or not this one goes on record, it isn't theirs.
    async fn take(paths: &Paths, run: &QueuedRun) -> Result<Self> {
        let runner = ReviewRunner::new(&paths.data_dir);
        let path = runner.worktree_path(run);
        // `serve` has one for a moment as it cleans up after another chat.
        let held = Place::within(&paths.data_dir, run.worktree_run(), PLACE_LIMIT).await?;
        let held = held
            .filter(|_| !path.exists())
            .ok_or_else(|| in_use(&path, run.id))?;
        let store = Store::open(&paths.data_dir.join("state.db"))?;
        chats::end_before(&paths.data_dir, &store, run.worktree_run())?;
        Ok(Self {
            runner,
            run: run.clone(),
            path,
            _held: held,
        })
    }

    /// Removes everything the chat made, and then its record, before it lets
    /// go of the path.
    async fn clear(self, asking: Option<Asking>) {
        let ended = match asking {
            Some(asking) => Some(asking.end().await),
            None => None,
        };
        self.runner.discard_worktree(&self.run).await;
        if self.path.exists() {
            tell!("couldn't remove {}", self.path.display());
        }
        if let Some(ended) = ended {
            ended.close(&self.path);
        }
    }
}

/// How long a chat waits for a worktree path that someone else has.
const PLACE_LIMIT: Duration = Duration::from_secs(2);

/// How long a chat that ended waits for `serve` to be done with its files.
const LAST_USE: Duration = Duration::from_secs(10);

/// A chat whose agent can ask `serve` for more, from its record there.
struct Asking {
    data_dir: PathBuf,
    store: Arc<Mutex<Store>>,
    chat: OpenChat,
    /// Held for as long as its agent may ask.
    _lock: Option<File>,
}

impl Asking {
    /// Records a chat with `run`, whose worktree path it has.
    fn open(paths: &Paths, run: &QueuedRun, kind: Kind) -> Result<Self> {
        let data_dir = &paths.data_dir;
        let mut store = Store::open(&data_dir.join("state.db"))?;
        let Kind {
            allow_edits,
            printed,
            past_hold: _,
        } = kind;
        let made = |chat: &OpenChat| chats::make(data_dir, chat);
        let (chat, lock) =
            store.open_chat(run.id, run.worktree_run(), allow_edits, printed, made)?;
        Ok(Self {
            data_dir: data_dir.clone(),
            store: Arc::new(Mutex::new(store)),
            chat,
            _lock: lock,
        })
    }

    /// Writes what the agent starts with, for `tools` to lead to: how to ask,
    /// and what its session had checked out, by `terms`. `warned` is what
    /// you've been told already that it may quote.
    async fn ready(
        &self,
        tools: &ChatTools,
        terms: Terms,
        github: Option<Client>,
        warned: Option<&Lost>,
    ) -> Result<()> {
        let Self {
            data_dir,
            store,
            chat,
            ..
        } = self;
        if let Some(dir) = tools.config.parent() {
            std::fs::create_dir_all(dir).wrap_err_with(|| format!("creating {}", dir.display()))?;
        }
        let data = terms.data_tools.iter();
        let data = data.filter(|tool| tools.data.contains(&tool.name));
        AgentTools {
            program: program::own()?,
            data_dir: data_dir.clone(),
            dir: tools.dir.clone(),
            repositories: tools.repositories,
            dependencies: false,
            data: data.cloned().collect(),
            failed: Arc::default(),
            waits: Arc::default(),
        }
        .write_chat_config(chat.id, chat.allow_edits, &tools.config)
        .await?;
        let extras = Extras::in_data_dir(data_dir);
        extras.prepare(Owner::Chat(chat.run)).await?;
        if chat.allow_edits || !tools.repositories {
            return Ok(());
        }
        let had = lock(store).session_checkouts(chat.run)?;
        let given = if had.is_empty() {
            Vec::new()
        } else {
            self.give_back(&extras, terms, github, &had, warned).await?
        };
        let told = if given.is_empty() {
            "You had nothing checked out with `checkout_repo` before this chat.\n".to_owned()
        } else {
            prompt::given_back(&given)
        };
        let path = tools.given_back();
        std::fs::write(&path, told).wrap_err_with(|| format!("writing {}", path.display()))
    }

    /// Checks what the session `had` out again, as far as it may be.
    async fn give_back(
        &self,
        extras: &Extras,
        terms: Terms,
        github: Option<Client>,
        had: &[SessionCheckout],
        warned: Option<&Lost>,
    ) -> Result<Vec<GivenBack>> {
        for had in had {
            let pr = had.pr.map_or_else(String::new, |pr| format!(" PR #{pr}"));
            tell!("getting {}{pr} as the session had it", had.repo);
        }
        let unknown = "GitHub couldn't be asked whether you may still have it. `checkout_repo` \
                       can try again.";
        let own = terms.references.clone();
        let Some(github) = github else {
            tell!("going on without them: there's no GitHub token to ask with");
            return Ok(none_given_back(extras, had, &own, unknown));
        };
        let access = Access::new(
            &self.data_dir,
            program::own()?,
            Arc::clone(&self.store),
            Arc::new(SystemClock),
            Arc::new(github),
            Box::new(|| None),
        );
        let (given, lost) = match access.give_chat_back(&self.chat, terms, had).await {
            Ok(back) => back,
            Err(err) => {
                tell!("going on without them: GitHub couldn't be asked about them: {err}");
                return Ok(none_given_back(extras, had, &own, unknown));
            }
        };
        for GivenBack { repo, now, .. } in &given {
            if let Err(why) = now {
                tell!("going on without {repo}: {why}");
            }
        }
        if let Some(lost) = lost
            && !told_of(&lost, warned)
        {
            warn_lost(self.chat.run, &lost);
        }
        Ok(given)
    }

    /// Ends the chat's access, and removes what it was given once `serve` is
    /// done with it. It stays on record until that's closed.
    async fn end(self) -> Ended {
        let Self {
            data_dir,
            store,
            chat,
            _lock: lock,
        } = self;
        if let Err(err) = chats::end(&data_dir, chat.id) {
            tell!("ending the chat's access failed: {err:#}");
        }
        drop(lock);
        let unused = chats::unused(&data_dir, chat.id, LAST_USE).await;
        let unused = unused.unwrap_or_else(|err| {
            tracing::debug!("waiting for the chat's last call failed: {err:?}");
            None
        });
        let extras = Extras::in_data_dir(&data_dir);
        extras.remove(Owner::Chat(chat.run)).await;
        Ended {
            extra: extras.dir(Owner::Chat(chat.run)),
            data_dir,
            store,
            chat: chat.id,
            _unused: unused,
        }
    }
}

/// A chat that's over but still on record, in case what's left of it isn't
/// removed after all: `serve` finds it there.
struct Ended {
    data_dir: PathBuf,
    store: Arc<Mutex<Store>>,
    chat: i64,
    /// Where its checkouts were.
    extra: PathBuf,
    /// Keeps its files from being used again.
    _unused: Option<File>,
}

impl Ended {
    /// Closes its record, unless there's still something in its `worktree` or
    /// of its checkouts for `serve` to remove.
    fn close(self, worktree: &Path) {
        if worktree.exists() || self.extra.exists() {
            tell!("`serve` will try again to remove what the chat left");
            return;
        }
        if let Err(err) = lock(&self.store).close_chat(self.chat) {
            tell!("closing the chat failed: {err:#}");
        }
        chats::forget(&self.data_dir, self.chat);
    }
}

/// Whether `warned` named all that's `lost`.
fn told_of(lost: &Lost, warned: Option<&Lost>) -> bool {
    match (lost, warned) {
        (Lost::Dirs(lost), Some(Lost::Dirs(warned))) => {
            lost.iter().all(|name| warned.contains(name))
        }
        _ => false,
    }
}

/// Says that run `id`'s session may quote what's `lost`. A chat isn't refused
/// for that: only you read it.
fn warn_lost(id: i64, lost: &Lost) {
    tell!("warning: mind what you copy out of run {id}'s session: {lost}");
}

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

/// GitHub as `serve` would ask it, if there's a token.
fn github(config: &Config) -> Option<Client> {
    Token::discover()
        .and_then(|token| Client::new(&config.github.api_url, token))
        .inspect_err(|err| tracing::debug!("no GitHub client: {err:?}"))
        .ok()
}

/// Why a chat with run `id` can't have its worktree, `dir`.
fn in_use(dir: &Path, id: i64) -> Report {
    eyre!(
        "{} exists: another chat of run {id} may be open, or a review or regeneration that \
         resumed its session may be running there",
        dir.display()
    )
    .suggestion(format!(
        "if neither is, `sanic-review chat --cleanup {id}` removes it"
    ))
}

fn find(paths: &Paths, target: &Target) -> Result<SessionRun> {
    let store = Store::open(&paths.data_dir.join("state.db"))?;
    match target {
        Target::Pr(key) => store
            .latest_session_run(key)?
            .ok_or_else(|| eyre!("no review of {} has a session to chat with yet", key.url())),
        Target::Run(id) => store
            .session_run(*id)?
            .ok_or_else(|| eyre!("run {id} has no session to chat with")),
    }
}

/// Narrows `profile` as a run of the PR now would be: you may paste what a
/// chat says into its review.
async fn narrow_for(
    paths: &Paths,
    run: &QueuedRun,
    github: Option<&Client>,
    profile: &mut AgentProfile,
) -> Result<()> {
    let db = paths.data_dir.join("state.db");
    let given = Store::open(&db)?.session_given(run.id)?.unwrap_or_default();
    let github = github.map(|client| client as &dyn Visibilities);
    let narrowed = narrow(profile, &run.request.key, &given.repos, github).await;
    // Otherwise all it costs the chat is the names of what it can ask for.
    if let Some(err) = narrowed.failed.as_ref().filter(|_| narrowed.at_stake) {
        tell!(
            "couldn't ask GitHub which repositories are public, so private ones can't be told \
             apart; leaving out all but the PR's own: {err}"
        );
    }
    Store::open(&db)?.record_visibilities(&narrowed.looked)
}

/// The reference repositories run `id` had, at the commits it had them, less
/// those its profile no longer reaches, by the names they go by now. One not on
/// disk any more is checked out again, waiting only so long.
async fn references(paths: &Paths, id: i64, settings: &RunSettings) -> Result<Vec<ReferenceDir>> {
    let store = Store::open(&paths.data_dir.join("state.db"))?;
    let mut recorded = store.run_references(id)?;
    recorded.retain(|r| r.at.is_some());
    recorded.retain(|r| {
        let profile = &settings.profile;
        let covered = profile.reach.covers(&r.repo) && !profile.gone.contains(&r.repo);
        if !covered {
            tell!(
                "leaving out {}, which a review of this PR may not read now",
                r.repo
            );
        }
        covered
    });
    for reference in &recorded {
        tell!("getting {} as the review had it", reference.repo);
    }
    let store = Arc::new(Mutex::new(store));
    let references = Arc::new(References::new(
        &paths.data_dir,
        store,
        Arc::new(SystemClock),
    ));
    let dirs = references.again(id, &settings.git_url, recorded).await;
    for ReferenceDir { reference, dir } in &dirs {
        if dir.is_none() {
            let why = reference.error.as_deref().unwrap_or("it couldn't be had");
            tell!("going on without {}: {why}", reference.repo);
        }
    }
    Ok(dirs)
}

/// Warns you of what holds the commit `run` reviewed for `.claude`, before a chat
/// starts on it, and unless the chat is only `printed` has `ask` ask you whether to
/// go on, which fails if not. Only of more than you were `shown` before, if you
/// were. More may be found while you decide, so it's looked at again after each
/// answer, until there's nothing you weren't shown. Returns what you were.
pub(crate) async fn warn_of_claude(
    paths: &Paths,
    run: &QueuedRun,
    mut shown: Option<Shown>,
    printed: bool,
    mut ask: impl AsyncFnMut() -> Result<()>,
) -> Result<Shown> {
    loop {
        let hold = Store::open(&paths.data_dir.join("state.db"))?.run_claude_hold(run)?;
        let now = Shown::of_run(hold.as_ref());
        if let Some(shown) = shown.take_if(|shown| shown.covers(&now)) {
            return Ok(shown);
        }
        let warnings = claude_warnings(hold.as_ref(), run);
        for warning in &warnings {
            tell!("{warning}");
        }
        if warnings.is_empty() || printed {
            return Ok(now);
        }
        ask().await?;
        shown = Some(now);
    }
}

/// Resolves at a Ctrl-C, or once something else ends the chat.
async fn interrupted(interrupt: &mut Signal, ended: impl Future<Output = ()>) {
    tokio::select! {
        _ = interrupt.recv() => {}
        () = ended => {}
    }
}

/// Asks whether to start a chat past the warning just printed.
async fn ask(kind: Kind, interrupted: impl Future<Output = ()>) -> Result<()> {
    consent::past_hold_unless(kind.past_hold, "Start the chat anyway?", interrupted).await
}

/// What to say of `hold` before a chat with `run`, which starts on the commit
/// it reviewed.
fn claude_warnings(hold: Option<&ClaudeHold>, run: &QueuedRun) -> Vec<String> {
    let Some(hold) = hold else {
        return Vec::new();
    };
    let url = run.request.key.url();
    let mut warnings = Vec::new();
    if hold.warns() {
        let found = hold.paths().join("; ");
        warnings.push(format!(
            "warning: {url} is held for .claude ({found}). {CLAUDE_HOLD_WHY}"
        ));
    }
    if hold.unchecked() {
        let was = if hold.outdated {
            "was checked for .claude changes only before the branches you trust changed"
        } else {
            "wasn't checked for .claude changes"
        };
        warnings.push(format!(
            "warning: the commit of {url} that run {} reviewed, {}, {was}, and may have some. \
             {CLAUDE_UNCHECKED_WHY}",
            run.id, run.request.head_sha
        ));
    }
    warnings
}

/// Removes what a printed chat command left: its worktree, whose path this
/// returns, and what it asked for. Refuses while the chat is open, or a run
/// has the path.
pub async fn cleanup(paths: &Paths, target: &Target) -> Result<PathBuf> {
    let session = find(paths, target)?;
    let run = session.run.worktree_run();
    let runner = ReviewRunner::new(&paths.data_dir);
    let dir = runner.worktree_path(&session.run);
    let limit = Duration::from_secs(2);
    let Some(_place) = Place::within(&paths.data_dir, run, limit).await? else {
        bail!(
            "a chat of run {} is still open, or a review or regeneration that resumed its session \
             is running; leave it first",
            session.run.id
        );
    };
    let store = Store::open(&paths.data_dir.join("state.db"))?;
    let mut over = Vec::new();
    for chat in store.open_chats()? {
        if chat.worktree_run != run {
            continue;
        }
        // Its bridge runs for as long as its `claude`.
        let Some(unused) = chats::unused(&paths.data_dir, chat.id, limit).await? else {
            bail!("a chat of run {} is still open; leave it first", chat.run);
        };
        over.push((chat, unused));
    }
    let extras = Extras::in_data_dir(&paths.data_dir);
    let mut left = vec![dir.clone()];
    for (chat, _) in &over {
        chats::end(&paths.data_dir, chat.id)?;
        extras.remove(Owner::Chat(chat.run)).await;
        left.push(extras.dir(Owner::Chat(chat.run)));
    }
    runner.discard_worktree(&session.run).await;
    // Still on record then, for the next time.
    if let Some(left) = left.iter().find(|left| left.exists()) {
        bail!("couldn't remove {}", left.display());
    }
    for (chat, _unused) in over {
        store.close_chat(chat.id)?;
        chats::forget(&paths.data_dir, chat.id);
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use sanic_core::{repo::RepoName, run::Reference};

    use super::*;
    use crate::work::tests::{gated_pr, queued};

    /// Its reach still has it by the name it had.
    #[tokio::test]
    async fn a_chat_isnt_given_what_was_renamed_out_of_reach() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = Paths {
            config: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
        };
        let at = sanic_core::run::BranchCommit {
            branch: "main".into(),
            commit: "c".repeat(40),
            looked_at: "2026-01-01T00:00:00Z".into(),
        };
        let had = ["rings", "tails"].map(|name| Reference {
            repo: RepoName::new("org", name),
            at: Some(at.clone()),
            error: None,
        });
        let run = {
            std::fs::create_dir_all(&paths.data_dir).unwrap();
            let mut store = Store::open(&paths.data_dir.join("state.db")).unwrap();
            store
                .record_whole(&gated_pr("h1", &[]), "me", "p", &[])
                .unwrap();
            let run = store.queue_review(&queued(0).request).unwrap().unwrap().id;
            store.record_given(run, &had, &[]).unwrap();
            run
        };
        let text = "[profile.p]\nrepos = [{ github = \"org\" }]\n";
        let config = Config::parse(text, Path::new("/"), &VcsResolver).unwrap();
        let nowhere = dir.path().join("github").display().to_string();
        let profile = AgentProfile::from(&config.profiles[0]);
        let mut settings = RunSettings::new(profile, &config.runner, &nowhere);
        settings.profile.gone = vec![RepoName::new("org", "tails")];
        let given = references(&paths, run, &settings).await.unwrap();
        let named: Vec<_> = given.iter().map(|g| &*g.reference.repo.name).collect();
        assert_eq!(named, ["rings"]);
    }

    #[test]
    fn a_chat_warns_of_a_commit_that_was_never_checked() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = Paths {
            config: dir.path().join("config.toml"),
            data_dir: dir.path().to_owned(),
        };
        let snapshot = gated_pr("h1", &[]);
        let (key, base) = (&snapshot.key, &snapshot.base_sha);
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        let mut run = queued(1);
        run.request.key = key.clone();
        run.request.base_sha.clone_from(base);
        run.request.head_sha = "h1".into();
        let warned = || {
            let store = Store::open(&paths.data_dir.join("state.db")).unwrap();
            claude_warnings(store.run_claude_hold(&run).unwrap().as_ref(), &run)
        };
        // The check of another head says nothing of this one.
        store.record_check(key, base, "h2", Ok(&[])).unwrap();
        let [warning] = warned().try_into().unwrap();
        assert!(
            warning.contains("h1, wasn't checked for .claude changes"),
            "{warning}"
        );
        store.record_check(key, base, "h1", Ok(&[])).unwrap();
        assert_eq!(warned(), Vec::<String>::new());
        store.record_check(key, base, "h1", Err("gone")).unwrap();
        assert!(warned()[0].contains("couldn't check the head: gone"));
    }

    #[test]
    fn a_lost_repository_is_told_of_by_its_whole_name() {
        let dirs = |names: &[&str]| Lost::Dirs(names.iter().map(ToString::to_string).collect());
        let warned = dirs(&["org/rings-internal"]);
        assert!(!told_of(&dirs(&["org/rings"]), Some(&warned)));
        assert!(told_of(&dirs(&["org/rings-internal"]), Some(&warned)));
        assert!(!told_of(&dirs(&["org/rings"]), None));
    }
}
