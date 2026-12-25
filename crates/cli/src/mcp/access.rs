//! What each running agent may have through its tools, and giving it that.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use color_eyre::eyre::Result;
use sanic_core::{
    clock::{Clock, rfc3339},
    config::Reach,
    pr::PrKey,
    repo::{RepoName, Visibility},
    run::BranchCommit,
};
use sanic_github::{ApiError, SeenRepo};
use sanic_runner::{
    extra::Extras,
    prompt::CHECKOUT_REPO,
    review::{AgentTools, ReferenceDir},
    snapshot::Snapshots,
};
use sanic_store::Store;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{RwLock, watch};
use tracing::{info, warn};

use super::{Refusal, fetches::Fetches};
use crate::{references, visibility::Visibilities};

/// How many checkouts a run may have made for it. Asking again for one that
/// hasn't moved isn't one, whether or not it got it the last time.
const MAX_CHECKOUTS: usize = 12;

/// How many calls a run may make, whatever they come to: each asks GitHub or
/// its git server something.
const MAX_CALLS: u32 = 60;

/// How long one call waits for git, or half the run's own limit if that's
/// less. A fetch goes on after it, for the next call that asks.
const CALL_LIMIT: Duration = Duration::from_mins(10);

/// How long GitHub has to say what a repository is.
const LOOK_LIMIT: Duration = Duration::from_secs(30);

/// What a run's agent may have; see [`Access::grant`].
pub struct Terms {
    /// The PR it reviews.
    pub key: PrKey,
    /// What its profile reaches, before the PR's visibility narrows it:
    /// that's looked up again for each call.
    pub reach: Reach,
    /// The profile's `private_reach_from_public`.
    pub private_from_public: bool,
    pub git_url: String,
    /// How long the run may take.
    pub timeout: Duration,
}

/// Every running agent's grant, and what it takes to serve one.
pub struct Access {
    data_dir: PathBuf,
    /// The `sanic-review` that Claude Code starts as the bridge.
    program: PathBuf,
    extras: Arc<Extras>,
    snapshots: Snapshots,
    /// Each commit being fetched.
    fetches: Fetches<Commit, ()>,
    store: Arc<Mutex<Store>>,
    clock: Arc<dyn Clock>,
    github: Arc<dyn Visibilities>,
    runs: Mutex<HashMap<i64, Arc<Grant>>>,
}

/// A repository at a commit.
type Commit = (RepoName, String);

struct Grant {
    run: i64,
    terms: Terms,
    /// What it has already: its snapshots, then what it asked for.
    had: Mutex<Vec<Had>>,
    /// One call at a time for each repository, so two don't both make its
    /// checkout.
    turns: Mutex<HashMap<RepoName, Arc<tokio::sync::Mutex<()>>>>,
    calls: AtomicU32,
    /// What it's had checked out, or tried to.
    checkouts: Mutex<HashSet<Commit>>,
    /// Set once the run is over, which stops the calls in progress.
    over: watch::Sender<bool>,
    /// Held shared by each of those, so the end can wait for them.
    busy: RwLock<()>,
}

/// A default branch a run can read already.
#[derive(Clone)]
struct Had {
    repo: RepoName,
    at: BranchCommit,
    path: PathBuf,
}

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Access {
    pub fn new(
        data_dir: &Path,
        program: PathBuf,
        store: Arc<Mutex<Store>>,
        clock: Arc<dyn Clock>,
        github: Arc<dyn Visibilities>,
    ) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
            program,
            extras: Arc::new(Extras::in_data_dir(data_dir)),
            snapshots: Snapshots::in_data_dir(data_dir),
            fetches: Fetches::default(),
            store,
            clock,
            github,
            runs: Mutex::default(),
        }
    }

    /// Removes the checkouts of runs that a `serve` that's gone left. Only
    /// for the one that has the socket, before it starts any.
    pub async fn sweep(&self) {
        for run in self.extras.runs() {
            self.extras.remove(run).await;
        }
    }

    /// Lets run `run`'s agent, which starts with `references`, call the tools
    /// on `terms`, until [`Access::end`].
    pub async fn grant(
        &self,
        run: i64,
        terms: Terms,
        references: &[ReferenceDir],
    ) -> Result<AgentTools> {
        let dir = self.extras.prepare(run).await?;
        let had = references
            .iter()
            .filter_map(|ReferenceDir { reference, dir }| {
                Some(Had {
                    repo: reference.repo.clone(),
                    at: reference.at.clone()?,
                    path: dir.as_ref()?.path().to_owned(),
                })
            })
            .collect();
        let grant = Grant {
            run,
            terms,
            had: Mutex::new(had),
            turns: Mutex::default(),
            calls: AtomicU32::new(0),
            checkouts: Mutex::default(),
            over: watch::Sender::new(false),
            busy: RwLock::new(()),
        };
        lock(&self.runs).insert(run, Arc::new(grant));
        Ok(AgentTools {
            program: self.program.clone(),
            data_dir: self.data_dir.clone(),
            dir,
        })
    }

    /// Ends run `run`'s access: stops its calls and removes its checkouts.
    /// Does nothing for one that has none.
    pub async fn end(&self, run: i64) {
        let Some(grant) = lock(&self.runs).remove(&run) else {
            return;
        };
        grant.over.send_replace(true);
        let _stopped = grant.busy.write().await;
        self.extras.remove(run).await;
    }

    /// Answers run `run`'s call of `tool`.
    pub(super) async fn call(
        &self,
        run: i64,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, Refusal> {
        let over = || Refusal::new("run_over", "This review isn't running, so it gets nothing.");
        let grant = lock(&self.runs).get(&run).cloned().ok_or_else(over)?;
        let _busy = grant.busy.read().await;
        let mut ended = grant.over.subscribe();
        if *ended.borrow() {
            return Err(over());
        }
        tokio::select! {
            answer = self.answer(&grant, tool, arguments) => answer,
            () = async { drop(ended.wait_for(|over| *over).await) } => Err(over()),
        }
    }

    async fn answer(&self, grant: &Grant, tool: &str, arguments: Value) -> Result<Value, Refusal> {
        if tool != CHECKOUT_REPO {
            return Err(Refusal::new("invalid_request", "There's no such tool."));
        }
        if grant.calls.fetch_add(1, Ordering::SeqCst) >= MAX_CALLS {
            return Err(limit_reached());
        }
        let malformed = || {
            Refusal::new(
                "invalid_arguments",
                "`repo` must be a GitHub repository's `owner/name`, and is the only argument.",
            )
        };
        let CheckoutRepo { repo } = serde_json::from_value(arguments).map_err(|_| malformed())?;
        let asked = RepoName::parse_strict(&repo).ok_or_else(malformed)?;
        let asked_at = rfc3339(self.clock.now());
        let url = grant.terms.key.url();
        let answer = self.checkout_repo(grant, &asked).await;
        let error = match &answer {
            Ok(given) => {
                info!(%url, repo = %asked, commit = %given["commit"], "gave an agent a checkout");
                given["stale"].as_str().map(|_| "stale")
            }
            Err(refusal) => {
                info!(%url, repo = %asked, code = refusal.code, "refused an agent a checkout");
                Some(refusal.code.as_str())
            }
        };
        if let Some(error) = error {
            let store = lock(&self.store);
            if let Err(err) = store.record_checkout_error(grant.run, &asked, &asked_at, error) {
                warn!(%url, "recording what an agent asked for failed: {err:?}");
            }
        }
        answer
    }

    /// `asked`'s default branch as it is now, checked out where the agent can
    /// read it.
    async fn checkout_repo(&self, grant: &Grant, asked: &RepoName) -> Result<Value, Refusal> {
        let repo = &self.allowed(grant, asked).await?;
        let limit = CALL_LIMIT.min(grant.terms.timeout / 2);
        match tokio::time::timeout(limit, self.latest(grant, repo)).await {
            Ok(answer) => answer,
            Err(_) => grant.late(repo),
        }
    }

    async fn latest(&self, grant: &Grant, repo: &RepoName) -> Result<Value, Refusal> {
        let turn = lock(&grant.turns).entry(repo.clone()).or_default().clone();
        let _turn = turn.lock().await;
        let looked_at = rfc3339(self.clock.now());
        let git_url = &grant.terms.git_url;
        let latest = self.snapshots.default_branch(git_url, repo).await;
        let at = match latest {
            Ok((branch, commit)) => BranchCommit {
                branch,
                commit,
                looked_at,
            },
            Err(err) => return grant.stale(repo, &err),
        };
        if let Some(had) = grant.had_at(repo, &at.commit) {
            return Ok(had.answer());
        }
        let previous = grant.latest(repo);
        if !grant.may_have(repo, &at.commit) {
            return Err(limit_reached());
        }
        let fetch = {
            let (extras, git_url) = (Arc::clone(&self.extras), git_url.clone());
            let (repo, commit) = (repo.clone(), at.commit.clone());
            async move { extras.fetch(&git_url, &repo, &commit).await }
        };
        let key = (repo.clone(), at.commit.clone());
        if let Err(err) = self.fetches.share(key, fetch).await {
            return grant.stale(repo, &err);
        }
        // Before any of it is where the agent can read it, which it can as it
        // lands.
        let recorded = lock(&self.store).record_checkout(grant.run, repo, &at);
        if let Err(err) = recorded {
            return grant.stale(repo, &err);
        }
        let made = self.extras.check_out(grant.run, repo, &at.commit);
        let had = match made.await {
            Ok(path) => Had {
                repo: repo.clone(),
                at,
                path,
            },
            Err(err) => return grant.stale(repo, &err),
        };
        let mut answer = had.answer();
        if let Some(previous) = previous {
            answer["previous"] = json!({
                "commit": previous.at.commit,
                "path": previous.path,
                "note": "The branch moved. The files at this path stay as they were.",
            });
        }
        lock(&grant.had).push(had);
        Ok(answer)
    }

    /// The repository `asked` is, as GitHub calls it now, if `grant`'s run
    /// may have it. Its reach goes by the config, and the PR's audience by
    /// GitHub as it is now. While anyone may read the review, every refusal
    /// is the same, and comes after the same question to GitHub: it mustn't
    /// tell whoever wrote the PR's text which private repositories exist.
    async fn allowed(&self, grant: &Grant, asked: &RepoName) -> Result<RepoName, Refusal> {
        let Terms {
            key,
            reach,
            private_from_public,
            ..
        } = &grant.terms;
        let own = &key.repo;
        if asked == own {
            return Ok(own.clone());
        }
        let covered = reach.covers(asked);
        let out_of_reach = || {
            Refusal::new(
                "not_in_reach",
                "This review's profile doesn't reach that repository. Go on without it.",
            )
        };
        if *private_from_public && !covered {
            return Err(out_of_reach());
        }
        let mut repos = vec![own.clone()];
        if covered {
            repos.push(asked.clone());
        }
        let seen = self.look(grant, &repos).await?;
        let private = seen[0].as_ref().map(|seen| seen.visibility) == Some(Visibility::Private);
        let found = if covered { seen[1].as_ref() } else { None };
        // One that was renamed or transferred goes by what it's called now.
        let within = found.filter(|found| found.repo == *own || reach.covers(&found.repo));
        if private || *private_from_public {
            return match (found, within) {
                (_, Some(within)) => Ok(within.repo.clone()),
                (None, None) if covered => Err(Refusal::new(
                    "not_found",
                    "GitHub has no such repository, or sanic-review's token can't read it.",
                )),
                _ => Err(out_of_reach()),
            };
        }
        within
            .filter(|found| found.repo == *own || found.visibility == Visibility::Public)
            .map(|found| found.repo.clone())
            .ok_or_else(|| {
                Refusal::new(
                    "not_available",
                    "This review can't have that repository. Anyone may read the review, so it \
                     gets only public repositories that its profile reaches, and isn't told \
                     whether another exists. Go on without it.",
                )
            })
    }

    /// Asks GitHub what `repos` are, keeping the answer for what goes by the
    /// last one.
    async fn look(
        &self,
        grant: &Grant,
        repos: &[RepoName],
    ) -> Result<Vec<Option<SeenRepo>>, Refusal> {
        let url = grant.terms.key.url();
        let failed = match tokio::time::timeout(LOOK_LIMIT, self.github.look(repos)).await {
            Ok(Ok(seen)) if seen.len() == repos.len() => {
                let found: Vec<_> = repos
                    .iter()
                    .cloned()
                    .zip(seen.iter().map(|seen| seen.as_ref().map(|s| s.visibility)))
                    .collect();
                if let Err(err) = lock(&self.store).record_visibilities(&found) {
                    warn!(%url, "recording which repositories are public failed: {err:?}");
                }
                return Ok(seen);
            }
            Ok(Ok(_)) => "it answered for other repositories".to_owned(),
            Ok(Err(ApiError::RateLimited { retry_after })) => {
                return Err(Refusal::new(
                    "rate_limited",
                    format!(
                        "GitHub's rate limit is used up for {} seconds. Go on without it, or ask \
                         again later.",
                        retry_after.as_secs()
                    ),
                ));
            }
            Ok(Err(err)) => err.to_string(),
            Err(_) => "it didn't answer in time".to_owned(),
        };
        warn!(%url, "asking GitHub about a repository an agent wants failed: {failed}");
        Err(Refusal::new(
            "github_unavailable",
            "GitHub couldn't be asked about that repository. Ask again later, or go on without it.",
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckoutRepo {
    repo: String,
}

fn limit_reached() -> Refusal {
    Refusal::new(
        "limit_reached",
        "This review has asked for as much as it may. What it has stays readable.",
    )
}

impl Had {
    fn answer(&self) -> Value {
        json!({
            "repo": self.repo.to_string(),
            "branch": self.at.branch,
            "commit": self.at.commit,
            "path": self.path,
        })
    }
}

impl Grant {
    fn had_at(&self, repo: &RepoName, commit: &str) -> Option<Had> {
        let had = lock(&self.had);
        let same = |had: &&Had| had.repo == *repo && had.at.commit == commit;
        had.iter().find(same).cloned()
    }

    /// Whether it may have `repo` checked out at `commit` too.
    fn may_have(&self, repo: &RepoName, commit: &str) -> bool {
        let mut checkouts = lock(&self.checkouts);
        let one = (repo.clone(), commit.to_owned());
        if checkouts.len() >= MAX_CHECKOUTS && !checkouts.contains(&one) {
            return false;
        }
        checkouts.insert(one);
        true
    }

    fn latest(&self, repo: &RepoName) -> Option<Had> {
        let had = lock(&self.had);
        had.iter().rfind(|had| had.repo == *repo).cloned()
    }

    /// What the run has of `repo` already, now that `err` kept it from
    /// getting what's there now. The log says why, and the agent isn't told:
    /// git's errors name the URL, which can hold credentials.
    fn stale(&self, repo: &RepoName, err: &color_eyre::Report) -> Result<Value, Refusal> {
        warn!(
            url = %self.terms.key.url(),
            repository = references::url(repo),
            "getting a repository an agent asked for failed: {err:?}"
        );
        self.as_it_was(repo).ok_or_else(|| {
            Refusal::new(
                "fetch_failed",
                "sanic-review couldn't fetch it; its log says why. Go on without it, and say in \
                 the summary what you couldn't check.",
            )
        })
    }

    /// [`Grant::stale`] for when the call's time ran out.
    fn late(&self, repo: &RepoName) -> Result<Value, Refusal> {
        warn!(
            url = %self.terms.key.url(),
            repository = references::url(repo),
            "a repository an agent asked for took too long, so it goes on without the latest"
        );
        self.as_it_was(repo).ok_or_else(|| {
            Refusal::new(
                "still_fetching",
                "Getting it takes longer than a call may, and goes on. Go on with the rest of the \
                 review and ask again later. If it's still not there when you need it, say in the \
                 summary what you couldn't check.",
            )
        })
    }

    /// What it has of `repo`, said to be old.
    fn as_it_was(&self, repo: &RepoName) -> Option<Value> {
        let had = self.latest(repo)?;
        let mut answer = had.answer();
        answer["stale"] = json!(format!(
            "The latest couldn't be fetched, so this is what you had, from {}. It may have moved on.",
            had.at.looked_at
        ));
        Some(answer)
    }
}
