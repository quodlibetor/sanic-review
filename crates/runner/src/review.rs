//! `review` runs: check out the PR head, ask the agent for a review, and
//! check its inline comments against the diff.
//!
//! Each run keeps its files under `<data>/runs/<id>/`: the prompts, the diff,
//! the `stream-json` transcript and the agent's stderr. Its worktree is
//! `<data>/worktrees/<id>`, so a later resume of the session can recreate
//! the same working directory.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use sanic_core::{
    config::{DependencySource, Effort, Profile, Reach, RunnerSettings},
    data_tools::DataTool,
    lockfile::CARGO_LOCK,
    pr::PrKey,
    repo::{RepoName, Visibility},
    run::{
        BaselineDraft, Basis, Carried, Dismissal, DraftComment, DraftOutput, DraftRevision, Given,
        Lost, PrContext, ProcedureCheck, QueuedRun, Reference, Resume, ReviewOutput, ReviewResult,
        RevisedOutput, Side, Verdict,
    },
};
use serde_json::{Value, json};

use crate::{
    chat::{self, ChatTools},
    check,
    claude::{Claude, Ended, Invocation, Outcome, mcp_failure},
    data_tools::definition,
    diff::{DiffIndex, LineMap},
    downloads::{Downloads, Got, What},
    extra::{ClaudeReach, Extras, Pull},
    mirror::{Mirrors, Step, Worktree},
    outputs::Outputs,
    plugin::{self, Plugin},
    prompt::{self, Asks, MCP_SERVER, Repositories, Taught, TaughtBy},
    snapshot::{Snapshot, default_branch},
    waits::Waits,
};

/// What a run needs from its profile.
#[derive(Debug, Clone)]
pub struct AgentProfile {
    pub instructions: Vec<PathBuf>,
    pub procedure: Vec<PathBuf>,
    pub skills: Vec<PathBuf>,
    pub finders: Option<Vec<String>>,
    pub model: Option<String>,
    /// For runs started without an effort of their own.
    pub effort: Effort,
    pub tools: Vec<String>,
    /// See [`Profile::reference_repos`].
    pub reference_repos: Vec<RepoName>,
    /// See [`Profile::read_paths`].
    pub read_paths: Vec<PathBuf>,
    /// See [`Profile::reaches`].
    pub reach: Reach,
    /// See [`Profile::private_reach_from_public`].
    pub private_reach_from_public: bool,
    /// The `reference_repos` [`AgentProfile::narrow`] left out.
    pub withheld: Vec<RepoName>,
    /// Those only its session has read that go by a name out of reach now.
    pub gone: Vec<RepoName>,
    /// See [`Profile::agent_github`].
    pub agent_github: bool,
    /// See [`Profile::dependency_source`].
    pub dependency_source: DependencySource,
    /// See [`Profile::trusted_bases`].
    pub trusted_bases: Vec<String>,
    /// See [`Profile::data_tools`]. Only for a PR in a private repository, which
    /// its caller sees to.
    pub data_tools: Vec<Arc<DataTool>>,
}

/// How a run's agent asks `serve` for more while it runs.
#[derive(Debug, Clone)]
pub struct AgentTools {
    /// The `sanic-review` to start as the agent's MCP server.
    pub program: PathBuf,
    pub data_dir: PathBuf,
    /// Where what it asks for lands, empty as it starts.
    pub dir: PathBuf,
    /// Whether it may ask for other repositories.
    pub repositories: bool,
    /// Whether it may ask for the source of what the PR depends on.
    pub dependencies: bool,
    /// The data tools it may call.
    pub data: Vec<Arc<DataTool>>,
    /// Set if Claude Code didn't connect to the bridge, to the status it
    /// gave, for whoever kept a clone.
    pub failed: Arc<OnceLock<String>>,
    /// What its calls wait for that the run's timeout leaves out.
    pub waits: Arc<Waits>,
}

impl AgentTools {
    /// Writes run `run`'s `--mcp-config` in `run_dir`, for one that has the tool
    /// for `dependencies` or not. `serve` checks each call of that itself.
    async fn write_config(&self, run: i64, dependencies: bool, run_dir: &Path) -> Result<PathBuf> {
        let path = run_dir.join("mcp.json");
        let run = run.to_string();
        let args = ["--run", &run, "--dependencies"];
        let data = run_dir.join("data-tools.json");
        self.write_bridge(&args[..if dependencies { 3 } else { 2 }], &data, &path)
            .await?;
        Ok(path)
    }

    /// Writes the `--mcp-config` of chat `chat` at `path`, for one that may
    /// only search if it may edit files. `serve` holds it to that itself.
    pub async fn write_chat_config(&self, chat: i64, allow_edits: bool, path: &Path) -> Result<()> {
        let chat = chat.to_string();
        let args = ["--chat", &chat, "--search-only"];
        let data = path.with_file_name("chat-data-tools.json");
        self.write_bridge(&args[..if allow_edits { 3 } else { 2 }], &data, path)
            .await
    }

    /// The agent can read what this writes: it holds no secret. What the data
    /// tools are goes at `data`, so that the bridge can list them without
    /// `serve`.
    async fn write_bridge(&self, whose: &[&str], data: &Path, path: &Path) -> Result<()> {
        let mut args = vec![json!("mcp-bridge")];
        args.extend(whose.iter().map(|arg| json!(arg)));
        if !self.repositories {
            args.push(json!("--no-repositories"));
        }
        if !self.data.is_empty() {
            let definitions: Vec<_> = self.data.iter().map(|tool| definition(tool)).collect();
            write(data, &json!(definitions).to_string()).await?;
            args.extend([json!("--data-tools"), json!(data)]);
        }
        args.extend([json!("--data-dir"), json!(self.data_dir)]);
        let config = json!({ "mcpServers": { MCP_SERVER: {
            "type": "stdio",
            "command": self.program,
            "args": args,
        }}});
        write(path, &config.to_string()).await
    }
}

impl AgentProfile {
    /// `base`, the branch a PR is to be merged into, if the user trusts it.
    #[must_use]
    pub fn trusted_base<'a>(&self, base: &'a str) -> Option<&'a str> {
        self.trusted_bases
            .iter()
            .any(|trusted| trusted == base)
            .then_some(base)
    }

    /// What a session given `given` may quote that this profile's reviews
    /// may no longer read, if anything: a repository out of its reach, or a
    /// path that none of its `read_paths` is or holds, or a data tool it
    /// doesn't have. Those paths are compared as
    /// they resolve now, so neither `..` nor a link makes one look as if it's
    /// inside another; one that doesn't resolve holds nothing.
    #[must_use]
    pub fn lost(&self, given: Option<&Given>) -> Option<Lost> {
        let Some(given) = given else {
            return Some(Lost::Unrecorded);
        };
        let out = |repo: &&RepoName| !self.reach.covers(repo) || self.gone.contains(repo);
        let repos = given.repos.iter().filter(out);
        let dirs: Vec<PathBuf> = resolved(&self.read_paths).collect();
        let paths = given
            .read_paths
            .iter()
            .filter(|path| !dirs.iter().any(|dir| path.starts_with(dir)));
        let lost: Vec<String> = repos
            .map(ToString::to_string)
            .chain(paths.map(|path| path.display().to_string()))
            .chain(
                given
                    .data_tools
                    .iter()
                    .filter(|name| !self.data_tools.iter().any(|tool| tool.name == **name))
                    .map(|name| format!("the data tool `{name}`")),
            )
            .collect();
        (!lost.is_empty()).then_some(Lost::Dirs(lost))
    }

    /// Narrows it to what an agent for a PR in `own` may be given, going by
    /// what's `known` of who can read which repository; see
    /// [`Reach::for_a_pr_in`]. Leaves nothing out if the profile lifts that.
    pub fn narrow(&mut self, own: &RepoName, known: &HashMap<RepoName, Visibility>) {
        if self.private_reach_from_public {
            self.reach = std::mem::take(&mut self.reach).trusted();
            return;
        }
        self.reach = std::mem::take(&mut self.reach).for_a_pr_in(own, known);
        let (kept, withheld) = std::mem::take(&mut self.reference_repos)
            .into_iter()
            .partition(|repo| self.reach.covers(repo));
        self.reference_repos = kept;
        self.withheld = withheld;
    }

    /// Leaves out the `read_paths` that aren't there, so one that turns up
    /// later isn't given unrecorded. Returns the rest resolved, to record.
    pub fn settle_read_paths(&mut self) -> Vec<PathBuf> {
        self.read_paths = existing_dirs(&self.read_paths)
            .into_iter()
            .map(Path::to_path_buf)
            .collect();
        resolved(&self.read_paths).collect()
    }
}

impl From<&Profile> for AgentProfile {
    fn from(profile: &Profile) -> Self {
        Self {
            instructions: profile.instructions.clone(),
            procedure: profile.procedure.clone(),
            skills: profile.skills.clone(),
            finders: profile.finders.clone(),
            model: profile.model.clone(),
            effort: profile.effort,
            tools: profile.tools.clone(),
            reference_repos: profile.reference_repos(),
            read_paths: profile.read_paths.clone(),
            reach: profile.whole_reach(),
            private_reach_from_public: profile.private_reach_from_public,
            withheld: Vec::new(),
            gone: Vec::new(),
            agent_github: profile.agent_github,
            dependency_source: profile.dependency_source,
            trusted_bases: profile.trusted_bases.clone(),
            data_tools: profile.data_tools.clone(),
        }
    }
}

/// A reference repository for an agent, and where it can read it, if
/// anywhere.
#[derive(Debug, Clone)]
pub struct ReferenceDir {
    pub reference: Reference,
    pub dir: Option<SnapshotDir>,
}

/// Where a [`ReferenceDir`] is.
#[derive(Debug, Clone)]
pub enum SnapshotDir {
    /// It stays while this does.
    Held(Snapshot),
    /// Only named, as in a command to paste: it may be gone.
    Unheld(PathBuf),
}

impl SnapshotDir {
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Held(snapshot) => snapshot.path(),
            Self::Unheld(path) => path,
        }
    }
}

/// A reference repository at another commit than the run a push review
/// resumes had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub repo: RepoName,
    pub from: String,
    pub to: String,
}

impl Moved {
    /// Those of `now` that `was` had at another commit.
    #[must_use]
    pub fn between(was: &[Reference], now: &[ReferenceDir]) -> Vec<Self> {
        now.iter()
            .filter_map(|ReferenceDir { reference, .. }| {
                let to = &reference.at.as_ref()?.commit;
                let earlier = was.iter().find(|r| r.repo == reference.repo)?;
                let from = &earlier.at.as_ref()?.commit;
                (from != to).then(|| Self {
                    repo: reference.repo.clone(),
                    from: from.clone(),
                    to: to.clone(),
                })
            })
            .collect()
    }
}

/// What a resumed session had checked out, and what its agent has of it now.
/// The paths it had are gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GivenBack {
    /// By the name the session had it by.
    pub repo: RepoName,
    /// The PR whose head it is, or `None` for the default branch.
    pub pr: Option<u32>,
    pub commit: String,
    pub path: PathBuf,
    /// A PR's diff, if what its base was is on record.
    pub diff: Option<PathBuf>,
    /// Or why it has nothing, for the agent.
    pub now: Result<BackAt, String>,
    /// Whether that's for being older than as many as are given back.
    pub over: bool,
}

/// Where a [`GivenBack`] is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackAt {
    pub repo: RepoName,
    pub commit: String,
    /// `None` if it's the head under review, in the working directory.
    pub path: Option<PathBuf>,
    pub diff: Option<PathBuf>,
    /// A PR's.
    pub author: Option<String>,
    /// Whether the one it was to get couldn't be had.
    pub stale: bool,
}

/// The config a run uses, taken when it starts so a reload applies from the
/// next run on.
#[derive(Debug, Clone)]
pub struct RunSettings {
    pub profile: AgentProfile,
    pub claude: PathBuf,
    pub timeout: Duration,
    /// See `github.git_url`.
    pub git_url: String,
    /// The reference repositories the run gets. None until its caller, who
    /// knows which commits it should have, sets them.
    pub references: Vec<ReferenceDir>,
    /// For a push review that resumes a session.
    pub moved: Vec<Moved>,
    /// For a run that resumes a session: what that had asked for.
    pub given_back: Vec<GivenBack>,
    /// Set by its caller for a run whose agent may ask for more.
    pub tools: Option<AgentTools>,
}

impl RunSettings {
    #[must_use]
    pub fn new(profile: AgentProfile, runner: &RunnerSettings, git_url: &str) -> Self {
        Self {
            profile,
            claude: runner.claude.clone(),
            timeout: runner.timeout,
            git_url: git_url.to_owned(),
            references: Vec::new(),
            moved: Vec::new(),
            given_back: Vec::new(),
            tools: None,
        }
    }

    /// The `claude` its sessions run in, each for as long as the run may take
    /// beside what its tools' calls wait for that it would have waited for
    /// before.
    fn agent(&self) -> Claude {
        let claude = Claude::new(self.claude.clone(), self.timeout);
        match &self.tools {
            Some(tools) => claude.not_counting(Arc::clone(&tools.waits)),
            None => claude,
        }
    }

    /// Where the reference repositories the run gets are.
    fn snapshot_dirs(&self) -> impl Iterator<Item = PathBuf> {
        self.references
            .iter()
            .filter_map(|r| r.dir.as_ref().map(|dir| dir.path().to_owned()))
    }
}

/// State that outlives config reloads: the mirrors, and the locks that keep
/// two runs from fetching into one mirror at once.
pub struct ReviewRunner {
    mirrors: Mirrors,
    data_dir: PathBuf,
}

impl ReviewRunner {
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self {
            mirrors: Mirrors::in_data_dir(data_dir),
            data_dir: data_dir.to_owned(),
        }
    }

    /// Runs `run` to completion. The worktree is removed whether or not the
    /// review succeeds.
    ///
    /// If `cancel` completes, whatever is running, git or the agent, is
    /// killed, and this returns `None`. So it does if the agent `may_begin`, asked
    /// once everything that takes a while is done, says no.
    pub async fn review(
        &self,
        run: &QueuedRun,
        ctx: &PrContext,
        settings: &RunSettings,
        may_begin: impl Fn() -> Result<bool>,
        cancel: impl Future<Output = ()>,
    ) -> Result<Option<Reviewed>> {
        let req = &run.request;
        let run_dir = self.data_dir.join("runs").join(run.id.to_string());
        tokio::fs::create_dir_all(&run_dir)
            .await
            .wrap_err_with(|| format!("creating {}", run_dir.display()))?;
        let dest = self.worktree_path(run);
        tokio::pin!(cancel);
        // Until then, whatever is at `dest` is someone else's.
        let ours = AtomicBool::new(false);
        let downloads = Downloads::in_data_dir(&self.data_dir);
        let what = What::pull(&req.key.repo, req.key.number);
        downloads.need(run.id, &what, false);
        let waits = Mutex::new(None);
        let started = |step| {
            ours.store(step == Step::CheckingOut, Ordering::Relaxed);
            let waiting = (step == Step::Waiting).then(|| downloads.waiting(&what));
            *waits.lock().unwrap_or_else(PoisonError::into_inner) = waiting;
        };
        let (url, key, head, base) = (&settings.git_url, &req.key, &req.head_sha, &req.base_sha);
        // One that goes on in a session shares its path with that session's
        // chats, so it takes it only while it's free.
        let shared = run.revision.is_some() || run.resume.is_some();
        let checkout = async {
            if shared {
                let mirrors = &self.mirrors;
                return mirrors
                    .checkout_free(url, key, head, base, &dest, started)
                    .await;
            }
            let worktree = self
                .mirrors
                .checkout(url, key, head, base, &dest, started)
                .await?;
            Ok(Some(worktree))
        };
        let worktree = tokio::select! {
            worktree = checkout => worktree.inspect(|_| {
                downloads.got(run.id, &what, false, Got::Yes);
            })?,
            () = &mut cancel => {
                if ours.load(Ordering::Relaxed) {
                    self.discard_worktree(run).await;
                }
                return Ok(None);
            }
        };
        let Some(worktree) = worktree else {
            if run.resume.is_some() {
                let why = "the session's worktree is in use".to_owned();
                return Ok(Some(Reviewed::NotResumed { why }));
            }
            bail!(
                "{} is in use, most likely by a chat with the review's agent; end that and \
                 regenerate again",
                dest.display()
            );
        };
        let claude = settings.agent();
        // Dropping the review on cancel drops the agent's process handle,
        // which kills it.
        let review = async {
            // An earlier attempt's, as its files in the run dir are.
            Outputs::in_data_dir(&self.data_dir).clear(run.id)?;
            Self::review_in(&claude, &worktree, &run_dir, run, ctx, settings, may_begin).await
        };
        let result = tokio::select! {
            result = review => result.transpose(),
            () = &mut cancel => None,
        };
        worktree.remove().await;
        result.transpose()
    }

    /// What of `key`'s `head_sha` on `base_sha` reaches `.claude`, and what of
    /// what's beneath it does, by the default branch as it is now and
    /// `trusted`, the branch it's to be merged into if the user trusts that; see
    /// [`Extras::claude_beneath`]. Fetches what that needs into the mirror.
    pub async fn claude_findings(
        &self,
        git_url: &str,
        key: &PrKey,
        head_sha: &str,
        base_sha: &str,
        trusted: Option<&str>,
    ) -> Result<ClaudeReach> {
        let extras = Extras::in_data_dir(&self.data_dir);
        let fetch = async {
            let (_, trunk_sha) = default_branch(&self.data_dir, git_url, &key.repo).await?;
            let pull = Pull {
                key: key.clone(),
                head_sha: head_sha.to_owned(),
                base_sha: base_sha.to_owned(),
                trunk_sha,
            };
            extras.fetch_pull(git_url, &pull).await?;
            Ok(pull)
        };
        // Its own changes don't need the default branch, and are looked into
        // whatever becomes of that.
        let fetched = fetch.await;
        let own = extras
            .claude_findings(git_url, key, head_sha, base_sha)
            .await?;
        let beneath = match fetched {
            Ok(pull) => extras.claude_beneath(git_url, &pull, &own, trusted).await,
            Err(err) => Err(err),
        };
        Ok(ClaudeReach { own, beneath })
    }

    /// Removes `run`'s worktree when [`ReviewRunner::review`] didn't get to,
    /// because its task panicked.
    pub async fn discard_worktree(&self, run: &QueuedRun) {
        let path = self.worktree_path(run);
        self.mirrors
            .remove_worktree(&run.request.key.repo, &path)
            .await;
    }

    /// Where `run` checks out, for its review or a chat. A run that resumes
    /// a session uses the path of the run it lives under: Claude Code finds
    /// sessions by directory. See [`QueuedRun::worktree`].
    #[must_use]
    pub fn worktree_path(&self, run: &QueuedRun) -> PathBuf {
        chat::worktree_path(&self.data_dir, run.worktree_run())
    }

    /// Checks `run`'s head out again where the review ran, for a chat that
    /// resumes its session; see [`chat::ChatCommand`]. Tells `progress`
    /// each step of the checkout as it starts. `None` if that worktree is in
    /// use by now, by another chat or a run that goes on in the session.
    pub async fn chat_worktree(
        &self,
        run: &QueuedRun,
        git_url: &str,
        progress: impl FnMut(Step),
    ) -> Result<Option<Worktree>> {
        let req = &run.request;
        self.mirrors
            .checkout_free(
                git_url,
                &req.key,
                &req.head_sha,
                &req.base_sha,
                &self.worktree_path(run),
                progress,
            )
            .await
    }

    /// The checkouts agents ask for.
    #[must_use]
    pub fn extras(&self) -> Extras {
        Extras::in_data_dir(&self.data_dir)
    }

    /// How to resume `run`'s session `session_id` in its worktree, as
    /// `sanic-review chat` runs it and the dashboard shows it. Only names
    /// the worktree; [`ReviewRunner::chat_worktree`] checks it out.
    #[must_use]
    pub fn chat_command(
        &self,
        run: &QueuedRun,
        session_id: &str,
        settings: &RunSettings,
        allow_edits: bool,
    ) -> chat::ChatCommand {
        let profile = &settings.profile;
        // What they answer is kept from an agent that could write it into the
        // checkout.
        let data = profile.data_tools.iter().filter(|_| !allow_edits);
        let data: Vec<_> = data.map(|tool| tool.name.clone()).collect();
        let repositories = profile.agent_github;
        chat::ChatCommand {
            program: settings.claude.clone(),
            session_id: session_id.to_owned(),
            cwd: self.worktree_path(run),
            add_dirs: self.chat_dirs(run, settings),
            plugin_dir: Some(
                self.data_dir
                    .join("runs")
                    .join(run.id.to_string())
                    .join("plugin"),
            )
            .filter(|dir| dir.is_dir()),
            tools: settings.profile.tools.clone(),
            allow_edits,
            asks: (repositories || !data.is_empty()).then(|| ChatTools {
                repositories,
                data,
                ..ChatTools::of(&self.data_dir, run.id)
            }),
            reach: settings.profile.reach.clone(),
        }
    }

    /// The directories besides the worktree that `run`'s agent could read,
    /// as a chat should get them again: its run dirs, procedure and skills,
    /// the reference snapshots `settings` has and the `read_paths` that exist.
    fn chat_dirs(&self, run: &QueuedRun, settings: &RunSettings) -> Vec<PathBuf> {
        run_dirs(run, &self.data_dir.join("runs").join(run.id.to_string()))
            .into_iter()
            .chain(settings.profile.procedure.iter().cloned())
            .chain(settings.profile.skills.iter().cloned())
            .chain(settings.snapshot_dirs())
            .chain(
                existing_dirs(&settings.profile.read_paths)
                    .into_iter()
                    .map(Path::to_path_buf),
            )
            .collect()
    }

    async fn review_in(
        claude: &Claude,
        worktree: &Worktree,
        run_dir: &Path,
        run: &QueuedRun,
        ctx: &PrContext,
        settings: &RunSettings,
        may_begin: impl Fn() -> Result<bool>,
    ) -> Result<Option<Reviewed>> {
        let profile = &settings.profile;
        clear_attempt(run_dir)?;
        let diff = worktree.diff().await?;
        let diff_path = write_diff(run_dir, &diff).await?;

        let effort = run.effort.unwrap_or(profile.effort);
        let read_paths = existing_dirs(&profile.read_paths);
        let mut plugin = plugin::build(
            &run_dir.join("plugin"),
            &profile.skills,
            worktree.path().parent().unwrap_or(worktree.path()),
            &ctx.url,
        )?;
        let data = data_taught(settings, &mut plugin, &ctx.url)?;
        let asks = asks_of(settings, worktree, &data, &ctx.url).await;
        let with = (&*read_paths, &plugin, asks);
        let (system_prompt, required) =
            system_prompt(run, settings, effort, &diff_path, with).await?;
        let args = prompt::finder_args(effort, &diff_path);
        let target = target(run)?;
        let mut brief = match Self::brief(worktree, run_dir, run, ctx, settings, &diff).await? {
            Ok(brief) => brief,
            Err(not_resumed) => return Ok(Some(not_resumed)),
        };
        // A resumed session follows its old context, so it's told again.
        if target.is_none() && (run.revision.is_some() || run.resume.is_some()) {
            brief += &prompt::finder_reminder(&required, &args, run.revision.is_none());
        }
        write(&run_dir.join("system.md"), &system_prompt).await?;
        write(&run_dir.join("prompt.md"), &brief).await?;

        let add_dirs = add_dirs(run, run_dir, settings, &read_paths);
        let mcp = write_mcp(settings, run.id, asks, run_dir).await?;
        let schema = schema(run, target, &required);
        let index = DiffIndex::parse(&diff);
        let mut transcripts = vec![run_dir.join("transcript.jsonl")];
        let mut session = run
            .revision
            .as_ref()
            .map(|r| r.session_id.clone())
            .or(run.resume.as_ref().map(|r| r.session_id.clone()));
        let mut answered: Option<Reviewed> = None;
        loop {
            let attempt = transcripts.len();
            let transcript = transcripts.last().cloned().unwrap_or_default();
            // Nothing between this and the agent's start may wait. A retry goes on
            // in a session that has begun.
            if attempt == 1 && !may_begin()? {
                return Ok(None);
            }
            let outcome = claude
                .run(&Invocation {
                    cwd: worktree.path(),
                    add_dirs: &add_dirs,
                    plugin_dir: Some(&plugin.dir),
                    tools: &profile.tools,
                    prompt: &brief,
                    system_prompt: &system_prompt,
                    schema: &schema,
                    model: profile.model.as_deref(),
                    effort,
                    transcript: &transcript,
                    stderr: &run_dir.join(if attempt == 1 {
                        "stderr.log".to_owned()
                    } else {
                        format!("stderr.{attempt}.log")
                    }),
                    mcp: mcp.as_ref().map(|(config, tools)| (&**config, &**tools)),
                    resume: session.as_deref(),
                })
                .await;
            note_without_tools(settings.tools.as_ref(), &transcript, &ctx.url);
            let parse = |outcome| match target {
                Some(target) => Self::draft_revised(outcome, target, &index, &transcript),
                None => Self::reviewed(outcome, &index, run, &transcript),
            };
            let (mut reviewed, session_id) =
                match settle(outcome, answered.take(), parse, &ctx.url)? {
                    Settled::Answer(reviewed, session_id) => (reviewed, session_id),
                    Settled::First(first) => {
                        return resumed(first, run, worktree, &index).await.map(Some);
                    }
                    Settled::NoSession => {
                        return Ok(Some(Reviewed::NotResumed {
                            why: "its agent session is gone".into(),
                        }));
                    }
                };
            let misses = procedure_misses(&mut reviewed, &transcripts, &required, &diff_path);
            let retry = misses.iter().any(|m| m.retry);
            if !retry || attempt > 1 || session_id.is_none() {
                return resumed(reviewed, run, worktree, &index).await.map(Some);
            }
            let texts: Vec<String> = misses.into_iter().map(|m| m.text).collect();
            tracing::warn!(url = %ctx.url, misses = ?texts, "the review failed its procedure check; asking again");
            brief = prompt::corrective(&texts, &required, &args);
            write(&run_dir.join("prompt.2.md"), &brief).await?;
            transcripts.push(run_dir.join("transcript.2.jsonl"));
            session = session_id;
            answered = Some(reviewed);
        }
    }

    /// The prompt for `run`: its brief, or for a resumed or regenerated run,
    /// what it's asked now. `Err` when the session it resumes can't be.
    async fn brief(
        worktree: &Worktree,
        run_dir: &Path,
        run: &QueuedRun,
        ctx: &PrContext,
        settings: &RunSettings,
        diff: &str,
    ) -> Result<Result<String, Reviewed>> {
        let diff_path = &run_dir.join(DIFF);
        let mut brief = match (&run.revision, target(run)?, &run.resume) {
            (Some(revision), Some(target), _) => {
                prompt::draft_revision(&revision.instruction, target, ctx)
            }
            (Some(revision), None, _) => {
                prompt::revision(&revision.instruction, &revision.baseline, ctx)
            }
            (None, _, Some(resume)) => {
                let Some(interdiff) = worktree
                    .interdiff(&resume.head_sha, &resume.base_sha)
                    .await?
                else {
                    return Ok(Err(Reviewed::NotResumed {
                        why: format!(
                            "the mirror no longer has {} or {}",
                            resume.head_sha, resume.base_sha
                        ),
                    }));
                };
                let interdiff_path = run_dir.join("interdiff.diff");
                write(&interdiff_path, interdiff.text()).await?;
                prompt::update(
                    &run.request,
                    ctx,
                    resume,
                    &interdiff,
                    &interdiff_path,
                    diff_path,
                    &settings.moved,
                )
            }
            (None, _, None) => return Ok(Ok(prompt::brief(&run.request, ctx, diff, diff_path))),
        };
        brief += &prompt::given_back(&settings.given_back);
        Ok(Ok(brief))
    }
}

/// Writes the PR's `diff` in `run_dir`, whole or not at all: the dashboard's PR
/// page reads it while the run is still going. Returns where.
async fn write_diff(run_dir: &Path, diff: &str) -> Result<PathBuf> {
    let path = run_dir.join(DIFF);
    let partial = run_dir.join("pr.diff.partial");
    write(&partial, diff).await?;
    tokio::fs::rename(&partial, &path)
        .await
        .wrap_err_with(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// The directories besides the worktree that `run`'s agent may read. The run
/// dir holds the diff; the procedure's files, skills, reference snapshots and
/// `read_paths` are read in place; and what it asks for lands in one that's
/// empty as it starts.
fn add_dirs(
    run: &QueuedRun,
    run_dir: &Path,
    settings: &RunSettings,
    read_paths: &[&Path],
) -> Vec<PathBuf> {
    let profile = &settings.profile;
    run_dirs(run, run_dir)
        .into_iter()
        .chain(profile.procedure.iter().cloned())
        .chain(profile.skills.iter().cloned())
        .chain(settings.snapshot_dirs())
        .chain(read_paths.iter().map(|p| p.to_path_buf()))
        .chain(settings.tools.iter().map(|tools| tools.dir.clone()))
        .collect()
}

/// Warns if the agent of `url`'s review, with this `transcript`, went without
/// sanic-review's own tools, if it was told of them by `tools`, which then
/// has why.
fn note_without_tools(tools: Option<&AgentTools>, transcript: &Path, url: &str) {
    let Some(tools) = tools else {
        return;
    };
    let failed = std::fs::read_to_string(transcript)
        .ok()
        .and_then(|stream| mcp_failure(&stream, MCP_SERVER));
    if let Some(status) = failed {
        let _ = tools.failed.set(status.clone());
        tracing::warn!(
            url,
            status,
            "the agent couldn't use sanic-review's own tools: Claude Code didn't connect to \
             `sanic-review mcp-bridge`"
        );
    }
}

/// How one session of a run ended.
enum Settled {
    /// An answer to check, and the session to resume to ask again.
    Answer(Reviewed, Option<String>),
    /// A retry that failed, answered badly or answered with no update,
    /// which would drop the first answer's drafts: the first stands.
    First(Reviewed),
    /// The session to resume is gone.
    NoSession,
}

/// Settles `outcome`, a session's, parsed by `parse`; `first` is the
/// answer a retry follows, which stands if the retry's doesn't.
fn settle(
    outcome: Result<Ended>,
    first: Option<Reviewed>,
    parse: impl FnOnce(Outcome) -> Result<Reviewed>,
    url: &str,
) -> Result<Settled> {
    let outcome = match (outcome, first) {
        (Ok(Ended::Answered(outcome)), first) => (outcome, first),
        (Ok(Ended::NoSession), None) => return Ok(Settled::NoSession),
        (Err(err), None) => return Err(err),
        (failed, Some(first)) => {
            if let Err(err) = failed {
                tracing::warn!(url, "the procedure check's retry failed: {err:#}");
            }
            return Ok(Settled::First(retried(first)));
        }
    };
    let (outcome, first) = outcome;
    let session_id = outcome.session_id.clone();
    match (parse(outcome), first) {
        (Ok(reviewed), None) => Ok(Settled::Answer(reviewed, session_id)),
        (Err(err), None) => Err(err),
        (Ok(reviewed @ (Reviewed::Review { .. } | Reviewed::Resumed { .. })), Some(_)) => {
            Ok(Settled::Answer(reviewed, session_id))
        }
        (parsed, Some(first)) => {
            if let Err(err) = parsed {
                tracing::warn!(url, "the procedure check's retry answered badly: {err:#}");
            }
            Ok(Settled::First(retried(first)))
        }
    }
}

/// `reviewed`, whose procedure check's retry got no answer, counting it.
fn retried(mut reviewed: Reviewed) -> Reviewed {
    if let Reviewed::Review {
        check: Some(check), ..
    }
    | Reviewed::Resumed {
        check: Some(check), ..
    } = &mut reviewed
    {
        check.attempts = 2;
    }
    reviewed
}

/// Checks `reviewed`, a whole review answered in `transcripts`, against
/// `required` and records the result on it. Returns its misses.
fn procedure_misses(
    reviewed: &mut Reviewed,
    transcripts: &[PathBuf],
    required: &[String],
    diff: &Path,
) -> Vec<check::Miss> {
    let (Reviewed::Review { result, check, .. } | Reviewed::Resumed { result, check, .. }) =
        reviewed
    else {
        return Vec::new();
    };
    let report = check.as_ref().map_or_default(|c| c.report.clone());
    let comments: Vec<_> = result.comments.iter().map(|c| c.comment.clone()).collect();
    let answer = check::Answer {
        report: &report,
        verdict: result.verdict,
        comments: &comments,
    };
    let misses = check::misses(transcripts, &answer, required, diff);
    *check = (!required.is_empty() || !misses.is_empty()).then(|| ProcedureCheck {
        report,
        misses: misses.iter().map(|m| m.text.clone()).collect(),
        attempts: u8::try_from(transcripts.len()).unwrap_or(u8::MAX),
    });
    misses
}

/// The schema `run`'s answer must match: a whole review's, with the
/// `run_report` `required` calls for, or `target`'s, for a draft revision.
fn schema(run: &QueuedRun, target: Option<&BaselineDraft>, required: &[String]) -> Value {
    let mut schema = match (&run.revision, target) {
        (Some(_), Some(target)) => return draft_revision_schema(&target.kind),
        (Some(_), None) => revision_schema(),
        // It names the drafts it keeps, as a regeneration does.
        (None, _) if run.resume.is_some() => resume_schema(),
        (None, _) => review_schema(),
    };
    with_run_report(&mut schema, required);
    schema
}

/// Adds the required `run_report` to `schema`, a whole review's, when
/// `required` names any skills: one entry per skill.
fn with_run_report(schema: &mut Value, required: &[String]) {
    if required.is_empty() {
        return;
    }
    schema["properties"]["run_report"] = json!({
        "type": "array",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["skill", "status"],
            "properties": {
                "skill": { "enum": required },
                "status": { "enum": ["ran", "failed"] },
                "reason": { "type": ["string", "null"] },
                "findings_count": { "type": ["integer", "null"], "minimum": 0 }
            }
        }
    });
    if let Some(list) = schema["required"].as_array_mut() {
        list.push(json!("run_report"));
    }
}

/// Whether the agent gets the tool for the source of packages: if it may, and the
/// PR has a lockfile that says which those are.
async fn has_dependencies(settings: &RunSettings, worktree: &Worktree, url: &str) -> bool {
    if !settings.tools.as_ref().is_some_and(|t| t.dependencies) {
        return false;
    }
    worktree.has_named(CARGO_LOCK).await.unwrap_or_else(|err| {
        tracing::warn!(url, "looking for the PR's lockfiles failed: {err:?}");
        false
    })
}

/// What the agent can ask for, `data` tools included.
async fn asks_of<'a>(
    settings: &'a RunSettings,
    worktree: &Worktree,
    data: &'a [Taught],
    url: &str,
) -> Asks<'a> {
    let tools = settings.tools.as_ref().filter(|tools| tools.repositories);
    Asks {
        reach: tools.map(|_| &settings.profile.reach),
        dependencies: has_dependencies(settings, worktree, url).await,
        data,
    }
}

/// Gives `plugin` the skills of the data tools the agent has, and says how it
/// learns to use each.
fn data_taught(settings: &RunSettings, plugin: &mut Plugin, url: &str) -> Result<Vec<Taught>> {
    let Some(tools) = settings.tools.as_ref().filter(|t| !t.data.is_empty()) else {
        return Ok(Vec::new());
    };
    let skills = plugin.teach(&tools.data, &tools.data_dir, url)?;
    let invokes = settings.profile.tools.iter().any(|tool| tool == "Skill");
    let by = |skill: &String| {
        if invokes {
            TaughtBy::Skill(Plugin::invocable(skill))
        } else {
            TaughtBy::File(plugin.dir.join("skills").join(skill).join("SKILL.md"))
        }
    };
    let taught = tools.data.iter().map(|tool| Taught {
        name: tool.name.clone(),
        skill: skills.get(&tool.name).map(by),
    });
    Ok(taught.collect())
}

/// Writes the config of run `run`'s own tools, if it has any, and names them.
async fn write_mcp(
    settings: &RunSettings,
    run: i64,
    asks: Asks<'_>,
    run_dir: &Path,
) -> Result<Option<(PathBuf, Vec<String>)>> {
    let Some(tools) = &settings.tools else {
        return Ok(None);
    };
    let config = tools.write_config(run, asks.dependencies, run_dir).await?;
    Ok(Some((config, asks.tools())))
}

/// The system prompt for `run` with `settings` at `effort` on the diff at
/// `diff_path`, reading its instruction files and procedure, and the
/// skills that procedure requires of `plugin`'s and the built-ins.
async fn system_prompt(
    run: &QueuedRun,
    settings: &RunSettings,
    effort: Effort,
    diff_path: &Path,
    (read_paths, plugin, asks): (&[&Path], &Plugin, Asks<'_>),
) -> Result<(String, Vec<String>)> {
    let profile = &settings.profile;
    let mut instructions = Vec::new();
    for path in &profile.instructions {
        let text = tokio::fs::read_to_string(path)
            .await
            .wrap_err_with(|| format!("reading instructions {}", path.display()))?;
        instructions.push((path.display().to_string(), text));
    }
    let mut procedure = Vec::new();
    let mut named = Vec::new();
    for dir in &profile.procedure {
        let path = dir.join("SKILL.md");
        let text = tokio::fs::read_to_string(&path)
            .await
            .wrap_err_with(|| format!("reading procedure {}", path.display()))?;
        let own = dir
            .file_name()
            .map_or_default(|n| n.to_string_lossy().into_owned());
        named.push((own, text.clone()));
        procedure.push((path.display().to_string(), text));
    }
    let required = if profile.tools.iter().any(|t| t == "Skill") {
        check::required_skills(&named, &plugin.skills, profile.finders.as_deref())
    } else {
        Vec::new()
    };
    let skills: Vec<&Path> = profile.skills.iter().map(PathBuf::as_path).collect();
    let prompt = prompt::system_prompt(
        &profile.tools,
        effort,
        diff_path,
        &instructions,
        &procedure,
        &required,
        &skills,
        &Repositories {
            references: &settings.references,
            given_back: &settings.given_back,
            revises: run.revision.is_some(),
        },
        &profile.withheld,
        read_paths,
        asks,
    );
    Ok((prompt, required))
}

/// `reviewed`, `run`'s answer, with, when `run` resumed a session, where
/// the lines of that session's drafts went at the new head: carried, for
/// a review with no update, or to tell which it kept, for one with drafts
/// of its own.
async fn resumed(
    reviewed: Reviewed,
    run: &QueuedRun,
    worktree: &Worktree,
    index: &DiffIndex,
) -> Result<Reviewed> {
    let Some(resume) = &run.resume else {
        return Ok(reviewed);
    };
    let carried = carry(worktree, &run.request.head_sha, resume, index).await?;
    match reviewed {
        Reviewed::NoUpdate {
            result, dismissed, ..
        } => Ok(Reviewed::NoUpdate {
            result,
            carried,
            dismissed,
        }),
        Reviewed::Review {
            result,
            basis: Some(basis),
            check,
        } => Ok(Reviewed::Resumed {
            result,
            basis,
            resume: resume.clone(),
            moved: carried,
            check,
        }),
        reviewed => Ok(reviewed),
    }
}

impl ReviewRunner {
    /// A regeneration of one draft's answer, `target`'s revision checked
    /// against the diff, or its drop.
    fn draft_revised(
        outcome: Outcome,
        target: &BaselineDraft,
        index: &DiffIndex,
        transcript: &Path,
    ) -> Result<Reviewed> {
        let output: DraftOutput = serde_json::from_value(outcome.output)
            .wrap_err("the agent's answer doesn't match the draft revision schema")?;
        let revised = output
            .for_kind(&target.kind, |comment| index.anchors(comment))
            .ok_or_else(|| {
                eyre!(
                    "the agent's answer neither revises nor drops the {}",
                    target.kind
                )
            })?;
        Ok(Reviewed::Draft {
            revised,
            session_id: outcome.session_id,
            transcript_path: transcript.display().to_string(),
        })
    }

    /// A review's answer, or a whole regeneration's, checked against the
    /// diff.
    fn reviewed(
        outcome: Outcome,
        index: &DiffIndex,
        run: &QueuedRun,
        transcript: &Path,
    ) -> Result<Reviewed> {
        let (output, basis) = if run.revision.is_some() || run.resume.is_some() {
            let revised: RevisedOutput = serde_json::from_value(outcome.output)
                .wrap_err("the agent's answer doesn't match the revision schema")?;
            let (output, basis) = revised.split();
            (output, Some(basis))
        } else {
            let output: ReviewOutput = serde_json::from_value(outcome.output)
                .wrap_err("the agent's answer doesn't match the review schema")?;
            (output, None)
        };

        let result = ReviewResult {
            summary: output.summary,
            summary_note: output.summary_note,
            verdict: output.suggested_verdict,
            comments: output
                .comments
                .into_iter()
                .map(|comment| DraftComment {
                    unanchored: !index.anchors(&comment),
                    comment,
                })
                .collect(),
            session_id: outcome.session_id,
            transcript_path: transcript.display().to_string(),
            resumed_from: run.resume.as_ref().map(|r| r.run),
        };
        // Resumed, `none` with nothing to say is nothing new: the prompt
        // asks for that.
        if run.resume.is_some() && result.verdict == Verdict::None && result.comments.is_empty() {
            return Ok(Reviewed::NoUpdate {
                result,
                carried: Vec::new(),
                dismissed: basis.map_or_default(|b| b.dismissed),
            });
        }
        let check = ProcedureCheck {
            report: output.run_report,
            misses: Vec::new(),
            attempts: 1,
        };
        Ok(Reviewed::Review {
            result,
            basis,
            check: Some(check),
        })
    }
}

/// For a regeneration of one draft, that draft as the agent is shown it.
fn target(run: &QueuedRun) -> Result<Option<&BaselineDraft>> {
    let Some((revision, id)) = run.revision.as_ref().and_then(|r| Some((r, r.draft?))) else {
        return Ok(None);
    };
    let draft = revision
        .baseline
        .iter()
        .find(|d| d.id == id)
        .ok_or_else(|| eyre!("draft {id} isn't one of run {}'s", revision.revises))?;
    Ok(Some(draft))
}

/// What a finished run answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reviewed {
    /// A review, and for a regeneration, which of the drafts it started
    /// from each of its own is based on.
    Review {
        result: ReviewResult,
        basis: Option<Basis>,
        /// How its procedure check came out, if one ran.
        check: Option<ProcedureCheck>,
    },
    /// A regeneration of one draft: that draft revised, or dropped.
    Draft {
        revised: DraftRevision,
        session_id: Option<String>,
        transcript_path: String,
    },
    /// A resumed review that found nothing new since the run it resumed:
    /// `result` has no comments, and its summary says what it checked.
    /// `carried` are that run's drafts, but those posted, on their lines
    /// at the new head.
    NoUpdate {
        result: ReviewResult,
        carried: Vec<Carried>,
        dismissed: Vec<Dismissal>,
    },
    /// A resumed push review, and which of the drafts of the run it
    /// resumed, `resume`'s, each of its own is based on; `moved` says where
    /// their lines went at the new head.
    Resumed {
        result: ReviewResult,
        basis: Basis,
        resume: Resume,
        moved: Vec<Carried>,
        check: Option<ProcedureCheck>,
    },
    /// The session it was to resume couldn't be, and nothing ran: `why`
    /// says why. A push review can start afresh instead.
    NotResumed { why: String },
}

/// The PR's diff in a run dir.
const DIFF: &str = "pr.diff";

/// Removes what an earlier attempt at the run left in `run_dir`, which the
/// agent may read: that attempt may have run under another profile, and its
/// transcripts quote what its agent read. The diff stays, for the dashboard
/// to show until this attempt's replaces it.
fn clear_attempt(run_dir: &Path) -> Result<()> {
    let clear = || {
        for entry in std::fs::read_dir(run_dir)? {
            let entry = entry?;
            if entry.file_name() == DIFF {
                continue;
            }
            // Not followed when it's a link.
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(entry.path())?;
            } else {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok::<_, std::io::Error>(())
    };
    clear().wrap_err_with(|| {
        format!(
            "clearing an earlier attempt's files from {}",
            run_dir.display()
        )
    })
}

/// The run dirs `run`'s agent may read: its own, `run_dir`, and those of
/// the runs whose sessions it continues, which it knows by path.
fn run_dirs(run: &QueuedRun, run_dir: &Path) -> Vec<PathBuf> {
    std::iter::once(run_dir.to_owned())
        .chain(
            run.lineage
                .iter()
                .map(|id| run_dir.with_file_name(id.to_string())),
        )
        .collect()
}

/// `resume`'s drafts, but those posted, carried to `head`, checked out in
/// `worktree`: each comment on the lines its own are at there, found by
/// diffing its file between the heads (or, on the old side, between the
/// merge bases), and unanchored where any of its lines changed or they
/// aren't in `index`, the new diff.
async fn carry(
    worktree: &Worktree,
    head: &str,
    resume: &Resume,
    index: &DiffIndex,
) -> Result<Vec<Carried>> {
    let from_merge_base = worktree
        .merge_base_of(&resume.base_sha, &resume.head_sha)
        .await?;
    let mut maps: HashMap<(Side, String), LineMap> = HashMap::new();
    let mut carried = Vec::new();
    for draft in resume.drafts.iter().filter(|d| d.status != "posted") {
        let as_it_was = Carried {
            draft: draft.id,
            start_line: draft.start_line,
            line: draft.line,
            unanchored: false,
        };
        let side = match draft.side.as_deref() {
            Some("LEFT") => Side::Left,
            _ => Side::Right,
        };
        let (Some(path), Some(line)) = (&draft.path, draft.line) else {
            carried.push(as_it_was);
            continue;
        };
        let key = (side, path.clone());
        if !maps.contains_key(&key) {
            let map = match side {
                Side::Left => {
                    worktree
                        .line_map(&from_merge_base, worktree.merge_base(), path)
                        .await?
                }
                Side::Right => worktree.line_map(&resume.head_sha, head, path).await?,
            };
            maps.insert(key.clone(), map);
        }
        let map = &maps[&key];
        // A range is unanchored if anything in it changed, not only its ends.
        let moved = map
            .map_range(draft.start_line.unwrap_or(line), line)
            .map(|(start, line)| (draft.start_line.map(|_| start), line));
        carried.push(match moved {
            Some((start_line, line)) => Carried {
                draft: draft.id,
                start_line,
                line: Some(line),
                unanchored: !index.anchors_at(path, start_line, line, side),
            },
            None => Carried {
                unanchored: true,
                ..as_it_was
            },
        });
    }
    Ok(carried)
}

/// The directories in `dirs` that exist; a missing one is only a warning,
/// since a checkout can be moved without the config catching up.
/// Those of `paths` that exist, with links followed and no `..`.
fn resolved(paths: &[PathBuf]) -> impl Iterator<Item = PathBuf> {
    paths.iter().filter_map(|path| path.canonicalize().ok())
}

fn existing_dirs(dirs: &[PathBuf]) -> Vec<&Path> {
    dirs.iter()
        .map(PathBuf::as_path)
        .filter(|dir| {
            let exists = dir.is_dir();
            if !exists {
                tracing::warn!(dir = %dir.display(), "reference directory is missing; skipping it");
            }
            exists
        })
        .collect()
}

async fn write(path: &Path, contents: &str) -> Result<()> {
    tokio::fs::write(path, contents)
        .await
        .wrap_err_with(|| format!("writing {}", path.display()))
}

/// The JSON Schema for [`ReviewOutput`].
#[must_use]
pub fn review_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary", "suggested_verdict", "comments"],
        "properties": {
            "summary": { "type": "string" },
            "summary_note": { "type": ["string", "null"] },
            "suggested_verdict": { "enum": ["comment", "request_changes", "approve", "none"] },
            "comments": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path", "line", "side", "body", "severity", "confidence"],
                    "properties": {
                        "path": { "type": "string" },
                        "line": { "type": "integer", "minimum": 1 },
                        "start_line": { "type": ["integer", "null"], "minimum": 1 },
                        "side": { "enum": ["LEFT", "RIGHT"] },
                        "body": { "type": "string" },
                        "severity": { "enum": ["blocker", "major", "minor", "nit"] },
                        "confidence": { "enum": ["high", "medium", "low"] },
                        "note": { "type": ["string", "null"] }
                    }
                }
            }
        }
    })
}

/// The JSON Schema for [`DraftOutput`], answering a regeneration of one
/// draft of `kind`: a comment's replacement as `comment`, in
/// [`review_schema`]'s form, or the summary's as `summary` and
/// `summary_note`; or else `drop_reason`.
#[must_use]
pub fn draft_revision_schema(kind: &str) -> Value {
    let review = review_schema();
    let mut properties = json!({ "drop_reason": { "type": ["string", "null"] } });
    if kind == "summary" {
        properties["summary"] = json!({ "type": ["string", "null"] });
        properties["summary_note"] = review["properties"]["summary_note"].clone();
    } else {
        let mut comment = review["properties"]["comments"]["items"].clone();
        comment["type"] = json!(["object", "null"]);
        properties["comment"] = comment;
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": properties
    })
}

/// [`review_schema`], plus what a regeneration adds: the baseline draft
/// the summary and each comment are based on, if any.
#[must_use]
pub fn revision_schema() -> Value {
    let mut schema = review_schema();
    schema["properties"]["summary_based_on"] = json!({ "type": ["integer", "null"] });
    schema["properties"]["comments"]["items"]["properties"]["based_on"] =
        json!({ "type": ["integer", "null"] });
    schema
}

/// [`revision_schema`], plus what a resumed push review adds: the earlier
/// drafts it dismisses, each with why.
#[must_use]
pub fn resume_schema() -> Value {
    let mut schema = revision_schema();
    schema["properties"]["dismiss"] = json!({
        "type": "array",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "reason"],
            "properties": {
                "id": { "type": "integer" },
                "reason": { "type": "string" }
            }
        }
    });
    schema
}

#[cfg(test)]
mod tests {
    use sanic_core::{
        config::Config,
        pr::PrKey,
        run::{ReviewRequest, ReviewTrigger, Revision},
    };

    use super::*;

    /// A run whose agent has the tools and went on without `sanic/rings`.
    fn without_rings() -> (QueuedRun, RunSettings) {
        let toml = "[runner]\ntimeout_secs = 10\n[profile.p]\nrepos = [{ github = \"sanic\" }]\n";
        let config = Config::parse(toml, Path::new("/"), &crate::vcs::VcsResolver).unwrap();
        let profile = AgentProfile::from(&config.profiles[0]);
        let mut settings = RunSettings::new(profile, &config.runner, "https://github.com");
        settings.references = vec![ReferenceDir {
            reference: Reference {
                repo: RepoName::new("sanic", "rings"),
                at: None,
                error: Some("it was late".into()),
            },
            dir: None,
        }];
        settings.tools = Some(AgentTools {
            program: "sanic-review".into(),
            data_dir: "/data".into(),
            dir: "/data/extra/1".into(),
            repositories: true,
            dependencies: false,
            data: vec![],
            failed: Arc::default(),
            waits: Arc::new(Waits::up_to(Duration::from_secs(5))),
        });
        let run = QueuedRun {
            id: 1,
            request: ReviewRequest {
                key: PrKey {
                    repo: RepoName::new("sanic", "zone"),
                    number: 7,
                },
                author: "tails".into(),
                profile: "p".into(),
                head_sha: "h1".into(),
                base_sha: "b1".into(),
                trigger: ReviewTrigger::Requested,
            },
            revision: None,
            resume: None,
            worktree: None,
            lineage: vec![],
            effort: None,
        };
        (run, settings)
    }

    #[tokio::test(start_paused = true)]
    async fn an_agents_time_leaves_out_what_its_tools_wait_for() {
        let (_, settings) = without_rings();
        let waits = Arc::clone(&settings.tools.as_ref().unwrap().waits);
        let session = async {
            let waiting = waits.begin();
            tokio::time::sleep(Duration::from_secs(4)).await;
            drop(waiting);
            tokio::time::sleep(Duration::from_secs(9)).await;
        };
        assert!(settings.agent().in_time(session).await.is_some());
    }

    #[tokio::test]
    async fn only_a_review_is_told_to_ask_for_what_isnt_here() {
        let (mut run, settings) = without_rings();
        let plugin = Plugin {
            dir: "/plugin".into(),
            skills: std::collections::BTreeMap::new(),
        };
        let told = async |run: &QueuedRun| {
            let diff = Path::new("/pr.diff");
            let asks = Asks {
                reach: Some(&settings.profile.reach),
                ..Asks::default()
            };
            let told =
                system_prompt(run, &settings, Effort::High, diff, (&[], &plugin, asks)).await;
            told.unwrap().0
        };
        assert!(told(&run).await.contains("sanic/rings: not here yet"));
        run.revision = Some(Revision {
            revises: 1,
            source_run: 1,
            session_id: "s".into(),
            instruction: "Shorter.".into(),
            baseline: vec![],
            draft: None,
        });
        assert!(told(&run).await.contains("sanic/rings: unavailable"));
    }

    #[test]
    fn revision_schema_example_parses() {
        let example = json!({
            "summary": "s", "summary_based_on": 4, "summary_note": "why",
            "suggested_verdict": "comment",
            "comments": [{
                "path": "a.rs", "line": 3, "side": "RIGHT", "body": "b",
                "severity": "nit", "confidence": "high", "based_on": 5, "note": "checked"
            }, {
                "path": "a.rs", "line": 9, "side": "RIGHT", "body": "new",
                "severity": "nit", "confidence": "high"
            }]
        });
        let schema = revision_schema();
        assert_eq!(
            schema["properties"]["comments"]["items"]["properties"]["based_on"]["type"][0],
            "integer"
        );
        let revised: RevisedOutput = serde_json::from_value(example).unwrap();
        let (output, basis) = revised.split();
        assert_eq!(output.comments.len(), 2);
        assert_eq!(basis.summary, Some(4));
        assert_eq!(basis.comments, [Some(5), None]);
        assert_eq!(output.summary_note.as_deref(), Some("why"));
        assert_eq!(output.comments[0].note.as_deref(), Some("checked"));
        assert_eq!(output.comments[1].note, None);
    }

    #[test]
    fn resume_schema_example_parses() {
        let example = json!({
            "summary": "s", "suggested_verdict": "none", "comments": [],
            "dismiss": [{ "id": 4, "reason": "Resolved." }]
        });
        let schema = resume_schema();
        assert_eq!(
            schema["properties"]["dismiss"]["items"]["required"],
            json!(["id", "reason"])
        );
        let (_, basis) = serde_json::from_value::<RevisedOutput>(example)
            .unwrap()
            .split();
        assert_eq!(
            basis.dismissed,
            [Dismissal {
                id: 4,
                reason: "Resolved.".into()
            }]
        );
    }

    /// The schema and the serde types must accept the same shapes.
    #[test]
    fn schema_example_parses() {
        let example = json!({
            "summary": "s",
            "suggested_verdict": "request_changes",
            "comments": [{
                "path": "a.rs", "line": 3, "start_line": null, "side": "RIGHT",
                "body": "b", "severity": "nit", "confidence": "low", "note": null
            }]
        });
        let parsed: ReviewOutput = serde_json::from_value(example.clone()).unwrap();
        assert_eq!(parsed.comments[0].line, 3);
        let schema = review_schema();
        let required = schema["properties"]["comments"]["items"]["required"]
            .as_array()
            .unwrap();
        for field in required {
            let field = field.as_str().unwrap();
            assert!(!example["comments"][0][field].is_null(), "{field}");
        }
    }
}
