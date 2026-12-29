//! The repositories agents ask for during a run, or a chat with one.
//!
//! Each is a detached worktree of its repository's mirror at
//! `extra/<run>/<owner>/<name>/<commit>`, or for a chat under
//! `runs/<run>/chat`, in a directory of its own: an agent can read all of
//! what it's let into, and `references/` holds other profiles' snapshots. Each
//! is made under `extra/.making`, which no agent is let into, and moved there
//! whole. It never changes after that, and all of a run's or a chat's go when it
//! ends.
//!
//! A run's directory has the packages its agent asks for too, unpacked in
//! `extra/<run>/crates.io/<name>-<version>`.
//!
//! A chat has its run's directory already. One beside it would have Claude Code
//! ask you, each time, whether you trust that too.
//!
//! One is a default branch, or an open PR's head. The first is merged code.
//! The second is whatever its author pushed, so what it does to `.claude` is
//! looked into in the mirror, where no agent can read, before it's checked out.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use color_eyre::eyre::{Result, WrapErr};
use sanic_core::{
    hold::{Finding, findings},
    lockfile::Crate,
    pr::PrKey,
    repo::RepoName,
};

use crate::{
    mirror::{Mirrors, move_worktree, remove_worktree},
    snapshot::{DEFAULT_REF, branch_tip, check_commit, check_name, check_out},
};

/// What packages are in, beside the owners of checkouts. GitHub has no owner with
/// a `.` in its name.
const CRATES_IO: &str = "crates.io";

/// What checkouts are made in, beside the runs' directories.
const MAKING: &str = ".making";

/// An open PR's head, as GitHub last had it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Pull {
    pub key: PrKey,
    pub head_sha: String,
    pub base_sha: String,
    /// The commit its repository's default branch is on.
    pub trunk_sha: String,
}

/// What of a PR reaches `.claude`.
#[derive(Debug)]
pub struct ClaudeReach {
    /// In its own changes.
    pub own: Vec<Finding>,
    /// From beneath it, each a [`Finding::Beneath`], or why that couldn't be
    /// told.
    pub beneath: Result<Vec<Finding>>,
}

/// Whose checkouts they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Owner {
    Run(i64),
    /// The chat with this run. It has one at a time.
    Chat(i64),
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Run(run) => write!(f, "{run}"),
            Self::Chat(run) => write!(f, "a chat with {run}"),
        }
    }
}

pub struct Extras {
    mirrors: Mirrors,
    root: PathBuf,
    runs: PathBuf,
}

impl Extras {
    /// Those a data dir keeps, under `extra/`.
    #[must_use]
    pub fn in_data_dir(data_dir: &Path) -> Self {
        Self {
            mirrors: Mirrors::in_data_dir(data_dir),
            root: data_dir.join("extra"),
            runs: data_dir.join("runs"),
        }
    }

    /// Where those of runs are, each run's in a directory of its own.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where `owner`'s are, and nothing else is.
    #[must_use]
    pub fn dir(&self, owner: Owner) -> PathBuf {
        match owner {
            Owner::Run(run) => self.root.join(run.to_string()),
            Owner::Chat(run) => self.runs.join(run.to_string()).join("chat"),
        }
    }

    /// Where `owner`'s are made, out of its agent's sight.
    fn making(&self, owner: Owner) -> PathBuf {
        let making = self.root.join(MAKING);
        match owner {
            Owner::Run(run) => making.join(run.to_string()),
            Owner::Chat(run) => making.join(format!("chat-{run}")),
        }
    }

    /// Where `owner` has, or would have, `repo` at `commit`.
    #[must_use]
    pub fn path(&self, owner: Owner, repo: &RepoName, commit: &str) -> PathBuf {
        self.dir(owner)
            .join(&repo.owner)
            .join(&repo.name)
            .join(commit)
    }

    /// Where run `run` has, or would have, `krate`.
    #[must_use]
    pub fn package_path(&self, run: i64, krate: &Crate) -> PathBuf {
        let packages = self.dir(Owner::Run(run)).join(CRATES_IO);
        packages.join(krate.dir())
    }

    /// Where `owner` has, or would have, the diff of `repo`'s PR `pr` from
    /// `base` to `head`. One that's been given out stays as it was when the
    /// base changes.
    #[must_use]
    pub fn diff_path(
        &self,
        owner: Owner,
        repo: &RepoName,
        pr: u32,
        head: &str,
        base: &str,
    ) -> PathBuf {
        let mut path = self.path(owner, repo, head).into_os_string();
        path.push(format!(".{pr}.{base}.diff"));
        path.into()
    }

    /// Makes `owner`'s directory, empty: an agent is let into it before
    /// anything is there.
    pub async fn prepare(&self, owner: Owner) -> Result<PathBuf> {
        self.remove(owner).await;
        let dir = self.dir(owner);
        tokio::fs::create_dir_all(&dir)
            .await
            .wrap_err_with(|| format!("creating {}", dir.display()))?;
        Ok(dir)
    }

    /// Fetches `commit`, on `repo`'s default branch, into its mirror, unless
    /// it's there: what [`Extras::check_out`] needs, apart from it, since a
    /// first fetch can take longer than an agent waits.
    pub async fn fetch(&self, git_url: &str, repo: &RepoName, commit: &str) -> Result<()> {
        check_name(repo)?;
        check_commit(commit)?;
        self.mirrors
            .fetch_commit(git_url, repo, commit, DEFAULT_REF)
            .await
    }

    /// Fetches `pull` into its repository's mirror, unless it's there.
    pub async fn fetch_pull(&self, git_url: &str, pull: &Pull) -> Result<()> {
        let repo = &pull.key.repo;
        check_name(repo)?;
        for commit in [&pull.head_sha, &pull.base_sha, &pull.trunk_sha] {
            check_commit(commit)?;
        }
        // Most of it, which doesn't hold up others' checkouts from the
        // mirror as fetching a PR does.
        self.mirrors
            .fetch_commit(git_url, repo, &pull.trunk_sha, DEFAULT_REF)
            .await?;
        self.mirrors
            .fetch_pr(git_url, &pull.key, &pull.head_sha, &pull.base_sha)
            .await
    }

    /// What of `key`'s `head` reaches `.claude` beyond `base`, by the rules of
    /// the hold on reviews: on the PR's own base, what's in its own changes.
    /// Fetches both into the mirror unless they're there.
    pub async fn claude_findings(
        &self,
        git_url: &str,
        key: &PrKey,
        head: &str,
        base: &str,
    ) -> Result<Vec<Finding>> {
        check_name(&key.repo)?;
        check_commit(head)?;
        check_commit(base)?;
        let tree = self.mirrors.claude_tree(git_url, key, head, base).await?;
        Ok(findings(&tree.touched, &tree.links))
    }

    /// What reaches `.claude` from beneath `pull`, whose `own` changes reach
    /// that much: what's in its head and beyond the default branch, which the
    /// branch it's to be merged into brings. If that's one the user trusts,
    /// its name is `trusted`, and it's what's beyond that branch too, as it is
    /// now in the PR's own repository.
    pub async fn claude_beneath(
        &self,
        git_url: &str,
        pull: &Pull,
        own: &[Finding],
        trusted: Option<&str>,
    ) -> Result<Vec<Finding>> {
        let (key, head) = (&pull.key, &pull.head_sha);
        let mut found = self
            .claude_findings(git_url, key, head, &pull.trunk_sha)
            .await?;
        found.retain(|finding| !own.contains(finding));
        if !found.is_empty()
            && let Some(branch) = trusted
        {
            // The PR's fetch made it.
            let mirror = self.mirrors.mirror_path(&key.repo);
            let tip = branch_tip(&mirror, git_url, &key.repo, branch).await?;
            let beyond = self.claude_findings(git_url, key, head, &tip).await?;
            found.retain(|finding| beyond.contains(finding));
        }
        let beneath = |finding| Finding::Beneath(Box::new(finding));
        Ok(found.into_iter().map(beneath).collect())
    }

    /// Writes `pull`'s diff, as a review's own is, beside its checkout for
    /// `owner`. Its mirror has it.
    pub async fn write_diff(&self, owner: Owner, pull: &Pull) -> Result<PathBuf> {
        let repo = &pull.key.repo;
        let diff = self
            .mirrors
            .diff(repo, &pull.base_sha, &pull.head_sha)
            .await?;
        let path = self.diff_path(owner, repo, pull.key.number, &pull.head_sha, &pull.base_sha);
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir)
                .await
                .wrap_err_with(|| format!("creating {}", dir.display()))?;
        }
        tokio::fs::write(&path, diff)
            .await
            .wrap_err_with(|| format!("writing {}", path.display()))?;
        Ok(path)
    }

    /// Checks `repo` out for `owner` as it is at `commit`, which its mirror
    /// has, and moves it to where its agent can read it once it's whole. The
    /// caller mustn't ask again for one that's there: this replaces it. What
    /// giving up on this partway leaves goes with the rest of `owner`'s, or as
    /// it's asked for again.
    pub async fn check_out(&self, owner: Owner, repo: &RepoName, commit: &str) -> Result<PathBuf> {
        check_name(repo)?;
        check_commit(commit)?;
        let path = self.path(owner, repo, commit);
        let within = path.strip_prefix(self.dir(owner))?;
        let making = self.making(owner).join(within);
        let _taken = self.mirrors.take(repo, &mut |_| {}).await?;
        check_out(&self.mirrors, repo, commit, &making).await?;
        let mirror = self.mirrors.mirror_path(repo);
        let moved = move_worktree(&mirror, &making, &path).await;
        if moved.is_err() {
            remove_worktree(&mirror, &making).await;
        }
        moved.map(|()| path)
    }

    /// Removes `owner`'s directory, whole checkouts and cut short ones
    /// alike. What can't be removed is left for the next time.
    pub async fn remove(&self, owner: Owner) {
        // Its own directory last: it's what a later sweep finds it by.
        for dir in [self.making(owner), self.dir(owner)] {
            self.remove_all(owner, &dir).await;
        }
    }

    /// Removes `dir`, one of `owner`'s, with the checkouts in it.
    async fn remove_all(&self, owner: Owner, dir: &Path) {
        let packages = dir.join(CRATES_IO);
        for login in dirs(dir).into_iter().filter(|dir| *dir != packages) {
            for name in dirs(&login) {
                let part = |path: &Path| path.file_name().map(|n| n.to_string_lossy().into_owned());
                let (Some(login), Some(repo)) = (part(&login), part(&name)) else {
                    continue;
                };
                let mirror = self.mirrors.mirror_path(&RepoName::new(&login, &repo));
                for checkout in dirs(&name) {
                    remove_worktree(&mirror, &checkout).await;
                }
            }
        }
        match tokio::fs::remove_dir_all(dir).await {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(%owner, "removing {} failed: {err}", dir.display());
            }
            _ => {}
        }
    }

    /// Whose directories there are: a `serve` or a chat that was killed leaves
    /// its own.
    #[must_use]
    pub fn owners(&self) -> Vec<Owner> {
        let numbered = |root| {
            let id = |dir: &PathBuf| dir.file_name()?.to_str()?.parse().ok();
            dirs(root).iter().filter_map(id).collect::<Vec<i64>>()
        };
        let chats = numbered(&self.runs).into_iter().map(Owner::Chat);
        numbered(&self.root)
            .into_iter()
            .map(Owner::Run)
            .chain(chats.filter(|chat| self.dir(*chat).is_dir()))
            .collect()
    }
}

/// The directories in `path`, none if it isn't there. Links aren't followed.
fn dirs(path: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}
