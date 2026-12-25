//! The reference repositories runs get: which commit of each default branch,
//! refreshed as runs start, and what's kept on disk.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
};

use color_eyre::eyre::Result;
use sanic_core::{
    clock::{Clock, parse_rfc3339, rfc3339},
    repo::RepoName,
    run::{BranchCommit, Reference},
};
use sanic_runner::{
    review::{ReferenceDir, SnapshotDir},
    snapshot::Snapshots,
};
use sanic_store::Store;
use tracing::{debug, info, warn};

/// How long after a default branch was looked at a run takes it as it was.
const FRESH: Duration = Duration::from_secs(300);

/// How long after a look failed runs go by that rather than look again, so
/// ones that start together don't each wait for a remote that hangs.
const FAILED: Duration = Duration::from_secs(60);

/// How long a run waits for its reference repositories, all together. A
/// first fetch that takes longer goes on without it.
const PATIENCE: Duration = Duration::from_secs(300);

pub struct References {
    snapshots: Snapshots,
    data_dir: PathBuf,
    store: Arc<Mutex<Store>>,
    clock: Arc<dyn Clock>,
    /// One look at a repository at a time: a run that needs one another is
    /// refreshing waits for it, then finds it fresh.
    turns: Mutex<HashMap<RepoName, Arc<tokio::sync::Mutex<()>>>>,
    /// When each repository's last look failed and why, until one succeeds.
    failed: Mutex<HashMap<RepoName, (SystemTime, String)>>,
    /// [`PATIENCE`], but for tests.
    patience: Duration,
}

impl References {
    pub fn new(data_dir: &Path, store: Arc<Mutex<Store>>, clock: Arc<dyn Clock>) -> Self {
        Self {
            snapshots: Snapshots::in_data_dir(data_dir),
            data_dir: data_dir.to_owned(),
            store,
            clock,
            turns: Mutex::default(),
            failed: Mutex::default(),
            patience: PATIENCE,
        }
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn turn(&self, repo: &RepoName) -> Arc<tokio::sync::Mutex<()>> {
        self.turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(repo.clone())
            .or_default()
            .clone()
    }

    /// `repos`' default branches for a run that starts now, in their order.
    /// Those not looked at lately are refreshed, at once; one that can't be,
    /// or not in time, is as it last was, or missing. The refreshes go on
    /// without this, since stopping git midway would leave a checkout half
    /// made; each ends by itself.
    pub async fn latest(self: &Arc<Self>, git_url: &str, repos: &[RepoName]) -> Vec<ReferenceDir> {
        let refreshes = repos
            .iter()
            .map(|repo| {
                let (this, git_url, repo) = (Arc::clone(self), git_url.to_owned(), repo.clone());
                tokio::spawn(async move { this.refresh(&git_url, &repo).await })
            })
            .collect();
        self.gather(refreshes, |i| {
            let repo = &repos[i];
            let at = self.last(repo);
            let dir = as_it_is(&self.snapshots, repo, at, LATE);
            if dir.dir.is_some() {
                dir
            } else {
                missing(repo, LATE)
            }
        })
        .await
    }

    /// `recorded`, which an earlier run had, at the commits it had them.
    pub async fn again(
        self: &Arc<Self>,
        git_url: &str,
        recorded: Vec<Reference>,
    ) -> Vec<ReferenceDir> {
        let checkouts = recorded
            .iter()
            .map(|reference| {
                let (this, git_url) = (Arc::clone(self), git_url.to_owned());
                let reference = reference.clone();
                tokio::spawn(async move { at_commit(&this.snapshots, &git_url, reference).await })
            })
            .collect();
        self.gather(checkouts, |i| {
            let Reference { repo, at, .. } = &recorded[i];
            as_it_is(&self.snapshots, repo, at.clone(), LATE)
        })
        .await
    }

    /// What `tasks` come to, or `otherwise`, by index, for one that isn't
    /// done in time.
    async fn gather(
        &self,
        tasks: Vec<tokio::task::JoinHandle<ReferenceDir>>,
        otherwise: impl Fn(usize) -> ReferenceDir,
    ) -> Vec<ReferenceDir> {
        let deadline = tokio::time::Instant::now() + self.patience;
        let mut dirs = Vec::with_capacity(tasks.len());
        for (i, task) in tasks.into_iter().enumerate() {
            let why = match tokio::time::timeout_at(deadline, task).await {
                Ok(Ok(dir)) => {
                    dirs.push(dir);
                    continue;
                }
                Ok(Err(crash)) => format!("preparing it crashed: {crash}"),
                Err(_) => LATE.to_owned(),
            };
            let dir = otherwise(i);
            warn!(url = %url(&dir.reference.repo), "going on without a reference repository's refresh: {why}");
            dirs.push(dir);
        }
        dirs
    }

    /// The default branch as the last look that succeeded found it.
    fn last(&self, repo: &RepoName) -> Option<BranchCommit> {
        let last = self.store().reference_repo(repo).unwrap_or_else(|err| {
            warn!(url = %url(repo), "reading a reference repository's record failed: {err:?}");
            None
        });
        last.and_then(|last| last.at)
    }

    fn failed(&self) -> MutexGuard<'_, HashMap<RepoName, (SystemTime, String)>> {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn refresh(&self, git_url: &str, repo: &RepoName) -> ReferenceDir {
        let turn = self.turn(repo);
        let _turn = turn.lock().await;
        let last = self.last(repo);
        let failed = self.failed().get(repo).cloned();
        if let Some(at) = &last
            && failed.is_none()
            && self.is_fresh(at)
            && let Ok(snapshot) = self.snapshots.get(git_url, repo, &at.commit).await
        {
            return held(repo, at.clone(), snapshot);
        }
        let why = match failed {
            Some((when, why)) if self.is_within(when, FAILED) => why,
            _ => match self.look(git_url, repo).await {
                Ok(found) => {
                    self.failed().remove(repo);
                    return found;
                }
                Err(err) => {
                    warn!(url = %url(repo), "refreshing a reference repository failed: {err:?}");
                    let why = format!("{err:#}");
                    if let Err(err) = self.store().record_reference_error(repo, &why) {
                        warn!(url = %url(repo), "recording that failed: {err:?}");
                    }
                    // As of now: the look itself may have taken a while.
                    let failure = (self.clock.now(), why.clone());
                    self.failed().insert(repo.clone(), failure);
                    why
                }
            },
        };
        let stale = Reference {
            repo: repo.clone(),
            at: last,
            error: Some(why.clone()),
        };
        let stale = at_commit(&self.snapshots, git_url, stale).await;
        if stale.dir.is_some() {
            stale
        } else {
            missing(repo, &why)
        }
    }

    fn is_within(&self, then: SystemTime, limit: Duration) -> bool {
        // One from the future, after the clock was set back, isn't.
        let age = self.clock.now().duration_since(then);
        age.is_ok_and(|age| age < limit)
    }

    fn is_fresh(&self, at: &BranchCommit) -> bool {
        parse_rfc3339(&at.looked_at).is_some_and(|looked_at| self.is_within(looked_at, FRESH))
    }

    /// Asks `repo`'s remote for its default branch, checks it out, and
    /// removes the snapshots that replaces.
    async fn look(&self, git_url: &str, repo: &RepoName) -> Result<ReferenceDir> {
        let looked_at = rfc3339(self.clock.now());
        let (branch, commit) = self.snapshots.default_branch(git_url, repo).await?;
        let snapshot = self.snapshots.get(git_url, repo, &commit).await?;
        let at = BranchCommit {
            branch,
            commit,
            looked_at,
        };
        self.store().record_reference(repo, &at)?;
        debug!(url = %url(repo), commit = at.commit, "reference repository refreshed");
        self.sweep(repo, Some(&at.commit)).await;
        Ok(held(repo, at, snapshot))
    }

    /// Removes `repo`'s snapshots other than `current`'s that nothing reads.
    /// A printed chat command holds no lock on those it names, so what a run
    /// with a worktree was given stays. Failing is only logged: the next
    /// sweep tries again.
    async fn sweep(&self, repo: &RepoName, current: Option<&str>) {
        let given = self
            .worktrees()
            .and_then(|worktrees| self.store().commits_given_at(repo, &worktrees));
        let swept = match given {
            Ok(given) => {
                let keep = |commit: &str| current == Some(commit) || given.contains(commit);
                self.snapshots.sweep(repo, keep).await
            }
            Err(err) => Err(err),
        };
        if let Err(err) = swept {
            warn!(url = %url(repo), "removing old snapshots failed: {err:?}");
        }
    }

    /// The runs whose worktree paths exist: running ones, and chats'.
    fn worktrees(&self) -> Result<Vec<i64>> {
        let entries = match std::fs::read_dir(self.data_dir.join("worktrees")) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut runs = Vec::new();
        for entry in entries {
            if let Ok(run) = entry?.file_name().to_string_lossy().parse() {
                runs.push(run);
            }
        }
        Ok(runs)
    }

    /// Fetches those of `repos`, every profile's, that no run has yet, so
    /// the first that needs one doesn't wait for a clone, and forgets the
    /// repositories that aren't among them. One at a time: nothing waits
    /// for it, and a run that does need one refreshes it itself.
    pub async fn prepare(self: &Arc<Self>, git_url: &str, repos: &[RepoName]) {
        if let Err(err) = self.store().forget_references(repos) {
            warn!("forgetting old reference repositories failed: {err:?}");
        }
        for repo in self.snapshots.repos() {
            if !repos.contains(&repo) {
                self.sweep(&repo, None).await;
            }
        }
        for repo in repos {
            self.refresh(git_url, repo).await;
        }
        if !repos.is_empty() {
            info!(
                repositories = repos.len(),
                "went through the reference repositories"
            );
        }
    }
}

/// Why a run went on without a refresh.
const LATE: &str = "it was still being fetched when the wait for it ran out";

/// `reference` checked out at the commit it names, if it can be. It keeps
/// that commit either way: the session it's for read it there, and it may
/// be had again.
async fn at_commit(snapshots: &Snapshots, git_url: &str, reference: Reference) -> ReferenceDir {
    let Reference { repo, at, error } = reference;
    let Some(at) = at else {
        return ReferenceDir {
            reference: Reference { repo, at, error },
            dir: None,
        };
    };
    match snapshots.get(git_url, &repo, &at.commit).await {
        Ok(snapshot) => ReferenceDir {
            reference: Reference {
                repo,
                at: Some(at),
                error,
            },
            dir: Some(SnapshotDir::Held(snapshot)),
        },
        Err(err) => {
            warn!(
                url = %url(&repo),
                commit = at.commit,
                "checking out a reference repository failed: {err:?}"
            );
            ReferenceDir {
                reference: Reference {
                    repo,
                    at: Some(at),
                    error: Some(format!("{err:#}")),
                },
                dir: None,
            }
        }
    }
}

/// `repo` at `at`, if its snapshot is there already, without its latest
/// refresh, because of `why`.
fn as_it_is(
    snapshots: &Snapshots,
    repo: &RepoName,
    at: Option<BranchCommit>,
    why: &str,
) -> ReferenceDir {
    let snapshot = at
        .as_ref()
        .and_then(|at| snapshots.existing(repo, &at.commit));
    ReferenceDir {
        reference: Reference {
            repo: repo.clone(),
            at,
            error: Some(why.to_owned()),
        },
        dir: snapshot.map(SnapshotDir::Held),
    }
}

fn held(
    repo: &RepoName,
    at: BranchCommit,
    snapshot: sanic_runner::snapshot::Snapshot,
) -> ReferenceDir {
    ReferenceDir {
        reference: Reference {
            repo: repo.clone(),
            at: Some(at),
            error: None,
        },
        dir: Some(SnapshotDir::Held(snapshot)),
    }
}

/// One the run gets nothing of, so no commit either.
fn missing(repo: &RepoName, why: &str) -> ReferenceDir {
    ReferenceDir {
        reference: Reference {
            repo: repo.clone(),
            at: None,
            error: Some(why.to_owned()),
        },
        dir: None,
    }
}

pub fn url(repo: &RepoName) -> String {
    format!("https://github.com/{repo}")
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use tempfile::TempDir;

    use super::*;

    /// A clock tests move by hand.
    struct Hand(Mutex<SystemTime>);

    impl Clock for Hand {
        fn now(&self) -> SystemTime {
            *self.0.lock().unwrap()
        }
    }

    struct World {
        dir: TempDir,
        clock: Arc<Hand>,
        store: Arc<Mutex<Store>>,
        references: Arc<References>,
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn tornado() -> RepoName {
        RepoName::new("quodlibetor", "tornado")
    }

    impl World {
        /// One whose runs wait long enough for a slow machine.
        fn new() -> Self {
            Self::waiting(Duration::from_secs(60))
        }

        fn waiting(patience: Duration) -> Self {
            let dir = TempDir::new().unwrap();
            let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
            let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_181_231);
            let clock = Arc::new(Hand(Mutex::new(start)));
            let mut references = References::new(
                &dir.path().join("data"),
                Arc::clone(&store),
                Arc::clone(&clock) as Arc<dyn Clock>,
            );
            references.patience = patience;
            let references = Arc::new(references);
            Self {
                dir,
                clock,
                store,
                references,
            }
        }

        fn git_url(&self) -> String {
            self.dir.path().join("github").display().to_string()
        }

        fn bare(&self) -> PathBuf {
            self.dir.path().join("github/quodlibetor/tornado.git")
        }

        /// Moves the default branch on, making the repository at first.
        fn push(&self, contents: &str) -> String {
            let (work, bare) = (self.dir.path().join("work"), self.bare());
            if !work.exists() {
                std::fs::create_dir_all(&bare).unwrap();
                std::fs::create_dir(&work).unwrap();
                git(&bare, &["init", "-q", "--bare", "-b", "main"]);
                git(&work, &["init", "-q", "-b", "main"]);
            }
            std::fs::write(work.join("lib.rs"), contents).unwrap();
            git(&work, &["add", "."]);
            git(&work, &["commit", "-q", "-m", contents]);
            git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);
            git(&work, &["rev-parse", "HEAD"])
        }

        fn wait(&self, time: Duration) {
            *self.clock.0.lock().unwrap() += time;
        }

        async fn latest(&self) -> ReferenceDir {
            let mut dirs = self.references.latest(&self.git_url(), &[tornado()]).await;
            assert_eq!(dirs.len(), 1);
            dirs.remove(0)
        }
    }

    fn commit(dir: &ReferenceDir) -> &str {
        &dir.reference.at.as_ref().unwrap().commit
    }

    #[tokio::test]
    async fn a_branch_is_looked_at_again_only_once_its_last_look_is_old() {
        let w = World::new();
        let first = w.push("one");
        assert_eq!(commit(&w.latest().await), first);
        let second = w.push("two");
        w.wait(FRESH / 2);
        assert_eq!(commit(&w.latest().await), first);
        w.wait(FRESH / 2);
        let now = w.latest().await;
        assert_eq!(commit(&now), second);
        assert_eq!(now.reference.error, None);
        // Nothing read the first any more.
        assert!(!w.references.snapshots.path(&tornado(), &first).exists());
        // A clock set back doesn't make it fresh for longer.
        let third = w.push("three");
        *w.clock.0.lock().unwrap() -= FRESH * 2;
        assert_eq!(commit(&w.latest().await), third);
    }

    #[tokio::test]
    async fn a_branch_that_cant_be_looked_at_is_stale_then_fresh_again() {
        let w = World::new();
        let first = w.push("one");
        let looked_at = w.latest().await.reference.at.unwrap().looked_at;
        let away = w.dir.path().join("away");
        std::fs::rename(w.bare(), &away).unwrap();
        w.wait(FRESH);
        let stale = w.latest().await;
        assert_eq!(commit(&stale), first);
        assert!(stale.reference.error.is_some());
        assert_eq!(stale.reference.at.as_ref().unwrap().looked_at, looked_at);
        let lib = stale.dir.as_ref().unwrap().path().join("lib.rs");
        assert_eq!(std::fs::read_to_string(lib).unwrap(), "one");

        // Runs that start soon after go by that failure; later ones try.
        std::fs::rename(&away, w.bare()).unwrap();
        let second = w.push("two");
        let soon = w.latest().await;
        assert_eq!(commit(&soon), first);
        assert_eq!(soon.reference.error, stale.reference.error);
        w.wait(FAILED);
        let back = w.latest().await;
        assert_eq!(commit(&back), second);
        assert_eq!(back.reference.error, None);
    }

    #[tokio::test]
    async fn a_repository_never_had_is_unavailable_and_doesnt_hold_up_others() {
        let w = World::new();
        let first = w.push("one");
        let gone = RepoName::new("quodlibetor", "emeralds");
        let dirs = w
            .references
            .latest(&w.git_url(), &[gone.clone(), tornado()])
            .await;
        assert_eq!(dirs[0].reference.repo, gone);
        assert!(dirs[0].dir.is_none() && dirs[0].reference.at.is_none());
        assert!(dirs[0].reference.error.is_some());
        assert_eq!(commit(&dirs[1]), first);
    }

    /// Whatever holds the mirror up, a run goes on with what there is.
    #[tokio::test]
    async fn a_run_doesnt_wait_for_ever_for_a_fetch() {
        let patience = Duration::from_millis(500);
        let w = World::waiting(patience);
        // Fails rather than hang if a run would wait on.
        let soon = async || {
            let latest = tokio::time::timeout(patience * 10, w.latest()).await;
            latest.expect("the run waited on")
        };
        let first = w.push("one");
        let lock = w
            .dir
            .path()
            .join("data/mirrors/quodlibetor/tornado.git.lock");
        let hold = async || sanic_runner::mirror::lock_file(&lock, || {}).await.unwrap();
        let fetching = hold().await;
        let none = soon().await;
        assert!(none.dir.is_none() && none.reference.at.is_none());
        assert_eq!(none.reference.error.as_deref(), Some(LATE));
        drop(fetching);
        // The refresh goes on by itself, however long it takes.
        let had = loop {
            let had = soon().await;
            if had.dir.is_some() {
                break had;
            }
        };
        assert_eq!(commit(&had), first);

        w.push("two");
        w.wait(FRESH);
        let fetching = hold().await;
        let stale = soon().await;
        assert_eq!(commit(&stale), first);
        assert_eq!(stale.reference.error.as_deref(), Some(LATE));
        assert!(stale.dir.unwrap().path().join("lib.rs").is_file());
        // One that's there needs no turn at the mirror.
        let again = w
            .references
            .again(&w.git_url(), vec![had.reference.clone()])
            .await;
        assert_eq!(again[0].reference, had.reference);
        assert!(again[0].dir.is_some());
        drop(fetching);
    }

    /// Checking a recorded commit out can fail for now, so it's kept.
    #[tokio::test]
    async fn a_recorded_commit_that_cant_be_had_stays_recorded() {
        let w = World::new();
        w.push("one");
        let mut recorded = w.latest().await.reference;
        recorded.at.as_mut().unwrap().commit = "b".repeat(40);
        let again = w
            .references
            .again(&w.git_url(), vec![recorded.clone()])
            .await;
        assert!(again[0].dir.is_none());
        assert_eq!(again[0].reference.at, recorded.at);
        assert!(again[0].reference.error.is_some());
    }

    /// Runs that start together share one look, and a regeneration gets the
    /// commits its source had, not the latest.
    #[tokio::test]
    async fn recorded_commits_are_given_again() {
        let w = World::new();
        let first = w.push("one");
        let url = w.git_url();
        let repos = [tornado()];
        let (a, b) = tokio::join!(
            w.references.latest(&url, &repos),
            w.references.latest(&url, &repos)
        );
        assert_eq!(a[0].reference, b[0].reference);
        let recorded = vec![a[0].reference.clone()];
        drop((a, b));
        w.push("two");
        w.wait(FRESH);
        assert_ne!(commit(&w.latest().await), first);
        assert!(!w.references.snapshots.path(&tornado(), &first).exists());
        let again = w.references.again(&url, recorded.clone()).await;
        assert_eq!(again[0].reference, recorded[0]);
        let lib = again[0].dir.as_ref().unwrap().path().join("lib.rs");
        assert_eq!(std::fs::read_to_string(lib).unwrap(), "one");
    }

    #[tokio::test]
    async fn preparing_fetches_what_profiles_name_and_drops_the_rest() {
        let w = World::new();
        let first = w.push("one");
        let path = w.references.snapshots.path(&tornado(), &first);
        w.references.prepare(&w.git_url(), &[tornado()]).await;
        assert!(path.join("lib.rs").is_file());
        w.references.prepare(&w.git_url(), &[]).await;
        assert!(!path.exists());
        let known = w.store.lock().unwrap().reference_repo(&tornado()).unwrap();
        assert!(known.is_none());
    }
}
