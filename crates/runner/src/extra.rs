//! The repositories agents ask for during a run.
//!
//! Each is a detached worktree of its repository's mirror at
//! `extra/<run>/<owner>/<name>/<commit>`, in a directory of the run's own: an
//! agent can read all of what it's let into, and `references/` holds other
//! profiles' snapshots. A directory never changes once it's checked out, and
//! all of a run's go when it ends.

use std::path::{Path, PathBuf};

use color_eyre::eyre::{Result, WrapErr};
use sanic_core::repo::RepoName;

use crate::{
    mirror::{Mirrors, remove_worktree},
    snapshot::{DEFAULT_REF, check_commit, check_name, check_out},
};

pub struct Extras {
    mirrors: Mirrors,
    root: PathBuf,
}

impl Extras {
    /// Those a data dir keeps, under `extra/`.
    #[must_use]
    pub fn in_data_dir(data_dir: &Path) -> Self {
        Self {
            mirrors: Mirrors::in_data_dir(data_dir),
            root: data_dir.join("extra"),
        }
    }

    /// Where run `run`'s are, and nothing else is.
    #[must_use]
    pub fn dir(&self, run: i64) -> PathBuf {
        self.root.join(run.to_string())
    }

    /// Where run `run` has, or would have, `repo` at `commit`.
    #[must_use]
    pub fn path(&self, run: i64, repo: &RepoName, commit: &str) -> PathBuf {
        self.dir(run)
            .join(&repo.owner)
            .join(&repo.name)
            .join(commit)
    }

    /// Makes run `run`'s directory, empty: an agent is let into it before
    /// anything is there.
    pub async fn prepare(&self, run: i64) -> Result<PathBuf> {
        self.remove(run).await;
        let dir = self.dir(run);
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

    /// Checks `repo` out for run `run` as it is at `commit`, which its mirror
    /// has. Replaces what a checkout that was cut short left there, so the
    /// caller mustn't ask again for one that's whole. Giving up on this
    /// partway is safe.
    pub async fn check_out(&self, run: i64, repo: &RepoName, commit: &str) -> Result<PathBuf> {
        check_name(repo)?;
        check_commit(commit)?;
        let path = self.path(run, repo, commit);
        let _taken = self.mirrors.take(repo, &mut |_| {}).await?;
        check_out(&self.mirrors, repo, commit, &path).await?;
        Ok(path)
    }

    /// Removes run `run`'s directory, whole checkouts and cut short ones
    /// alike. What can't be removed is left for the next time.
    pub async fn remove(&self, run: i64) {
        let dir = self.dir(run);
        for owner in dirs(&dir) {
            for name in dirs(&owner) {
                let part = |path: &Path| path.file_name().map(|n| n.to_string_lossy().into_owned());
                let (Some(login), Some(repo)) = (part(&owner), part(&name)) else {
                    continue;
                };
                let mirror = self.mirrors.mirror_path(&RepoName::new(&login, &repo));
                for checkout in dirs(&name) {
                    remove_worktree(&mirror, &checkout).await;
                }
            }
        }
        match tokio::fs::remove_dir_all(&dir).await {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(run, "removing {} failed: {err}", dir.display());
            }
            _ => {}
        }
    }

    /// The runs that have a directory, which a `serve` that was killed
    /// leaves.
    #[must_use]
    pub fn runs(&self) -> Vec<i64> {
        dirs(&self.root)
            .iter()
            .filter_map(|dir| dir.file_name()?.to_str()?.parse().ok())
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
