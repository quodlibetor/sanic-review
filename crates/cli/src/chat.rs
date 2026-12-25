//! `sanic-review chat`, and the TUI's `c`: talk with the agent that did a
//! review, in a fresh copy of that review's worktree.
//!
//! Claude Code keys sessions by directory, so the worktree is checked out
//! again at the path the review used, `<data-dir>/worktrees/<run id>`. It's
//! removed when the chat ends, however it ends.
//!
//! Each step before and after the agent's session says what it's doing on
//! stderr, since checking out a large repo can take a while; stdout carries
//! only what `--print-command` and `--cleanup` print.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use color_eyre::{
    Section,
    eyre::{Report, Result, WrapErr, bail, eyre},
};
use sanic_core::{
    clock::SystemClock,
    config::{Config, default_config_path, default_data_dir},
    hold::{CLAUDE_HOLD_WHY, ClaudeHold},
    pr::PrKey,
    run::QueuedRun,
};
use sanic_github::{Client, Token};
use sanic_runner::{
    chat::ChatCommand,
    mirror::{Step, Worktree},
    review::{AgentProfile, ReferenceDir, ReviewRunner, RunSettings},
    vcs::VcsResolver,
};
use sanic_store::{SessionRun, Store};

use crate::{
    references::References,
    visibility::{Visibilities, narrow},
};

#[derive(Debug, clap::Args)]
pub struct ChatArgs {
    /// The PR, as its github.com URL (its latest run with a session), or a
    /// run id.
    target: String,

    /// Let the agent edit files (Edit, Write), in the worktree only. The
    /// worktree, edits included, is thrown away when the chat ends.
    #[arg(long)]
    allow_edits: bool,

    /// Print the command to run instead of running it. The worktree stays
    /// until `sanic-review chat --cleanup <run id>`.
    #[arg(long, conflicts_with = "cleanup")]
    print_command: bool,

    /// Remove the worktree a `--print-command` chat of this run left.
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
    let chat = Chat::prepare(&paths, &target, args.allow_edits).await?;
    if args.print_command {
        println!("{}", chat.command.shell_line());
        eprintln!(
            "the worktree stays; remove it with `sanic-review chat --cleanup {}`",
            chat.session.run.id
        );
        return Ok(());
    }
    chat.run().await
}

/// A chat ready to start: the worktree is checked out.
pub struct Chat {
    session: SessionRun,
    worktree: Worktree,
    /// Held, so they stay while the chat does.
    _references: Vec<ReferenceDir>,
    pub command: ChatCommand,
}

impl Chat {
    /// Finds `target`'s session and checks its worktree out again. Refuses
    /// while that worktree exists, since another chat has it, or a run
    /// that resumed a session there. A run gets its session when it
    /// finishes, so it's never still running itself.
    pub async fn prepare(paths: &Paths, target: &Target, allow_edits: bool) -> Result<Self> {
        let config = Config::load(&paths.config, &VcsResolver)?;
        let session = find(paths, target)?;
        let run = &session.run;
        if let Some(warning) = claude_warning(paths, &run.request.key)? {
            eprintln!("{warning}");
        }
        let runner = ReviewRunner::new(&paths.data_dir);
        let dir = runner.worktree_path(run);
        if dir.exists() {
            return Err(in_use(&dir, run.id));
        }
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
        narrow_for(paths, run, &config, &mut settings.profile).await?;
        if let Some(warning) = lost_warning(paths, run.id, &settings.profile)? {
            eprintln!("{warning}");
        }
        // Edits reach every directory a chat has, so it gets none then.
        if !allow_edits {
            // The chat goes on in the run's own session, so what it reads can
            // end up in a later run that resumes that.
            let read_paths = settings.profile.settle_read_paths();
            Store::open(&paths.data_dir.join("state.db"))?
                .add_given_read_paths(run.id, &read_paths)?;
            settings.references = references(paths, run.id, &settings).await?;
        }
        let req = &run.request;
        let worktree = runner
            .chat_worktree(run, &settings.git_url, |step| match step {
                Step::Waiting => eprintln!(
                    "waiting for the {} mirror, which a review or another chat is checking out from",
                    req.key.repo
                ),
                Step::Fetching => eprintln!("fetching {}", req.key.url()),
                Step::CheckingOut => eprintln!(
                    "checking out {} into {}",
                    req.head_sha.get(..8).unwrap_or(&req.head_sha),
                    dir.display()
                ),
            })
            .await
            .wrap_err_with(|| format!("checking out run {}'s worktree", run.id))?
            // Someone else's by now: getting this far can take a while.
            .ok_or_else(|| in_use(&dir, run.id))?;
        let command = runner.chat_command(run, &session.session_id, &settings, allow_edits);
        Ok(Self {
            session,
            worktree,
            _references: settings.references,
            command,
        })
    }

    /// Runs the chat in the foreground, then removes the worktree. Ctrl-C
    /// belongs to the agent meanwhile.
    pub async fn run(self) -> Result<()> {
        let mut command = tokio::process::Command::from(self.command.command());
        let program = self.command.program.display().to_string();
        eprintln!("starting `{program}`");
        let ignore_interrupts =
            tokio::spawn(async { while tokio::signal::ctrl_c().await.is_ok() {} });
        let status = match command.spawn() {
            Ok(mut child) => child
                .wait()
                .await
                .wrap_err_with(|| format!("waiting for `{program}`")),
            Err(err) => Err(err).wrap_err_with(|| format!("starting `{program}`")),
        };
        ignore_interrupts.abort();
        eprintln!("removing {}", self.worktree.path().display());
        self.worktree.remove().await;
        let status = status?;
        if !status.success() {
            tracing::debug!(%status, "the chat ended");
        }
        Ok(())
    }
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
    config: &Config,
    profile: &mut AgentProfile,
) -> Result<()> {
    let db = paths.data_dir.join("state.db");
    let given = Store::open(&db)?.session_given(run.id)?.unwrap_or_default();
    let github = Token::discover().and_then(|token| Client::new(&config.github.api_url, token));
    let github = github
        .inspect_err(|err| tracing::debug!("no GitHub client: {err:?}"))
        .ok();
    let github = github.as_ref().map(|client| client as &dyn Visibilities);
    // A chat has no tool to ask with, so it's told of none.
    profile.agent_github = false;
    let narrowed = narrow(profile, &run.request.key, &given.repos, github).await;
    if let Some(err) = &narrowed.failed {
        eprintln!(
            "couldn't ask GitHub which repositories are public, so private ones can't be told \
             apart; leaving out all but the PR's own: {err}"
        );
    }
    Store::open(&db)?.record_visibilities(&narrowed.looked)
}

/// The reference repositories run `id` had, at the commits it had them, less
/// those its profile no longer reaches. One not on disk any more is checked out again, waiting only so long.
async fn references(paths: &Paths, id: i64, settings: &RunSettings) -> Result<Vec<ReferenceDir>> {
    let store = Store::open(&paths.data_dir.join("state.db"))?;
    let mut recorded = store.run_references(id)?;
    recorded.retain(|r| r.at.is_some());
    recorded.retain(|r| {
        let covered = settings.profile.reach.covers(&r.repo);
        if !covered {
            eprintln!(
                "leaving out {}, which a review of this PR may not read now",
                r.repo
            );
        }
        covered
    });
    for reference in &recorded {
        eprintln!("getting {} as the review had it", reference.repo);
    }
    let store = Arc::new(Mutex::new(store));
    let references = Arc::new(References::new(
        &paths.data_dir,
        store,
        Arc::new(SystemClock),
    ));
    let dirs = references.again(&settings.git_url, recorded).await;
    for ReferenceDir { reference, dir } in &dirs {
        if dir.is_none() {
            let why = reference.error.as_deref().unwrap_or("it couldn't be had");
            eprintln!("going on without {}: {why}", reference.repo);
        }
    }
    Ok(dirs)
}

/// What to say before a chat with run `id`, whose session may quote what
/// `profile` no longer has. It isn't refused: only you read it.
fn lost_warning(paths: &Paths, id: i64, profile: &AgentProfile) -> Result<Option<String>> {
    let given = Store::open(&paths.data_dir.join("state.db"))?.session_given(id)?;
    Ok(profile
        .lost(given.as_ref())
        .map(|lost| format!("warning: mind what you copy out of run {id}'s session: {lost}")))
}

/// What to say before a chat of `key`, if it has a `.claude` hold.
fn claude_warning(paths: &Paths, key: &PrKey) -> Result<Option<String>> {
    let store = Store::open(&paths.data_dir.join("state.db"))?;
    Ok(store
        .claude_hold(key)?
        .filter(ClaudeHold::warns)
        .map(|hold| {
            format!(
                "warning: {} is held for .claude ({}). {CLAUDE_HOLD_WHY}",
                key.url(),
                hold.paths().join("; ")
            )
        }))
}

/// Removes the worktree a printed chat command left. Returns its path.
pub async fn cleanup(paths: &Paths, target: &Target) -> Result<PathBuf> {
    let session = find(paths, target)?;
    let runner = ReviewRunner::new(&paths.data_dir);
    let dir = runner.worktree_path(&session.run);
    runner.discard_worktree(&session.run).await;
    if dir.exists() {
        bail!("couldn't remove {}", dir.display());
    }
    Ok(dir)
}
