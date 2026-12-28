//! Snapshots of the default branches agents read beside a PR.
//!
//! Each is a detached worktree of the repository's mirror at
//! `references/<owner>/<name>/<commit>`, never changed once made: a branch
//! that moves gets another directory, so an agent never sees its files
//! change. `<commit>.lock` beside it says it's whole, and is held, shared,
//! while anything reads it; [`Snapshots::sweep`] removes only what it can
//! lock alone. Making and sweeping happen under the mirror's own lock, so
//! neither sees the other halfway. Fetching doesn't: a PR's checkout from the
//! same mirror mustn't wait for it.

use std::{
    fs::{File, TryLockError},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use sanic_core::repo::RepoName;

use crate::downloads::What;
use crate::mirror::{
    FETCH_LIMIT, Mirrors, clear_half_made, git_command, git_within, remove_worktree, repo_url,
};

/// How long asking a remote for its default branch may take. Every run asks,
/// so one that hangs mustn't hold them up.
const LOOK_LIMIT: Duration = Duration::from_secs(30);

/// The mirror's ref for the default branch as last fetched. Git offers a
/// remote only what refs lead to, so without one it would send the whole
/// history each time the branch moved.
pub(crate) const DEFAULT_REF: &str = "refs/sanic/default";

pub struct Snapshots {
    mirrors: Mirrors,
    root: PathBuf,
}

/// A snapshot that stays while this, or a clone of it, does.
#[derive(Debug, Clone)]
pub struct Snapshot {
    path: PathBuf,
    /// Held shared.
    _lock: Arc<File>,
}

impl Snapshot {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Snapshots {
    /// Those a data dir keeps, under `references/`.
    #[must_use]
    pub fn in_data_dir(data_dir: &Path) -> Self {
        Self {
            mirrors: Mirrors::in_data_dir(data_dir),
            root: data_dir.join("references"),
        }
    }

    fn repo_dir(&self, repo: &RepoName) -> PathBuf {
        self.root.join(&repo.owner).join(&repo.name)
    }

    /// Where `repo`'s snapshot at `commit` is, or would be.
    #[must_use]
    pub fn path(&self, repo: &RepoName, commit: &str) -> PathBuf {
        self.repo_dir(repo).join(commit)
    }

    /// `repo`'s default branch and the commit it's on now, as its remote
    /// says. Reaches the network, but costs no API rate limit.
    pub async fn default_branch(&self, git_url: &str, repo: &RepoName) -> Result<(String, String)> {
        default_branch(&self.root, git_url, repo).await
    }

    /// `repo` as it is at `commit`, fetched and checked out unless it's
    /// there already, and kept there while the answer is held.
    pub async fn get(&self, git_url: &str, repo: &RepoName, commit: &str) -> Result<Snapshot> {
        check_name(repo)?;
        check_commit(commit)?;
        if let Some(snapshot) = self.existing(repo, commit) {
            return Ok(snapshot);
        }
        self.mirrors
            .fetch_commit(git_url, repo, commit, DEFAULT_REF)
            .await?;
        let (what, mirror) = (What::branch(repo), self.mirrors.mirror_path(repo));
        let _taken = self.mirrors.take_for(&what, &mirror).await?;
        let path = self.path(repo, commit);
        let lock = lock_path(&path);
        if !(path.is_dir() && lock.is_file()) {
            check_out(&self.mirrors, repo, commit, &path).await?;
            File::create(&lock).wrap_err_with(|| format!("creating {}", lock.display()))?;
        }
        let file = File::open(&lock).wrap_err_with(|| format!("opening {}", lock.display()))?;
        // Only a sweep holds one alone, under the mirror's lock, which this
        // has.
        file.try_lock_shared()
            .wrap_err_with(|| format!("locking {}", lock.display()))?;
        Ok(Snapshot {
            path,
            _lock: Arc::new(file),
        })
    }

    /// `repo`'s snapshot at `commit` if it's whole already, kept there while
    /// the answer is held. Waits for nothing, a fetch that has the mirror
    /// included.
    #[must_use]
    pub fn existing(&self, repo: &RepoName, commit: &str) -> Option<Snapshot> {
        check_name(repo).ok()?;
        let path = is_full_sha(commit).then(|| self.path(repo, commit))?;
        let lock = lock_path(&path);
        let file = File::open(&lock).ok()?;
        file.try_lock_shared().ok()?;
        // A sweep may have removed the lock between the two, which would
        // leave this holding a file nothing else looks at.
        let ours = file.metadata().ok()?.ino();
        let current = std::fs::metadata(&lock).ok()?.ino();
        (ours == current && path.is_dir()).then(|| Snapshot {
            path,
            _lock: Arc::new(file),
        })
    }

    /// Removes `repo`'s snapshots at commits `keep` doesn't pick that
    /// nothing holds, and what adds that were cut short left.
    pub async fn sweep(&self, repo: &RepoName, keep: impl Fn(&str) -> bool) -> Result<()> {
        let dir = self.repo_dir(repo);
        if !dir.is_dir() {
            return Ok(());
        }
        let _taken = self.mirrors.take(repo, &mut |_| {}).await?;
        let entries =
            std::fs::read_dir(&dir).wrap_err_with(|| format!("reading {}", dir.display()))?;
        for entry in entries {
            let entry = entry.wrap_err_with(|| format!("reading {}", dir.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let commit = name.strip_suffix(".lock").unwrap_or(&name);
            if !is_full_sha(commit) || keep(commit) {
                continue;
            }
            let path = dir.join(commit);
            let lock = lock_path(&path);
            // Its lock goes first, so one removed halfway isn't taken for
            // whole. Without one, nothing holds it.
            if lock.is_file() {
                let file =
                    File::open(&lock).wrap_err_with(|| format!("opening {}", lock.display()))?;
                match file.try_lock() {
                    Ok(()) => {}
                    Err(TryLockError::WouldBlock) => continue,
                    Err(TryLockError::Error(err)) => {
                        return Err(err).wrap_err_with(|| format!("locking {}", lock.display()));
                    }
                }
                std::fs::remove_file(&lock)
                    .wrap_err_with(|| format!("removing {}", lock.display()))?;
            }
            remove_worktree(&self.mirrors.mirror_path(repo), &path).await;
        }
        Ok(())
    }

    /// The repositories that have snapshots, or did.
    #[must_use]
    pub fn repos(&self) -> Vec<RepoName> {
        let dirs = |path: &Path| {
            std::fs::read_dir(path)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        };
        dirs(&self.root)
            .flat_map(|owner| {
                let login = owner.file_name().to_string_lossy().into_owned();
                dirs(&owner.path())
                    .map(move |repo| RepoName::new(&login, &repo.file_name().to_string_lossy()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// Checks `commit`, which `repo`'s mirror has, out at `path`, in place of what
/// one that was cut short left there. The caller has taken the mirror.
pub(crate) async fn check_out(
    mirrors: &Mirrors,
    repo: &RepoName,
    commit: &str,
    path: &Path,
) -> Result<()> {
    let mirror = mirrors.mirror_path(repo);
    // Another may have been cut short since this one's fetch cleared them.
    clear_half_made(&mirror);
    remove_worktree(&mirror, path).await;
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .wrap_err_with(|| format!("creating {}", dir.display()))?;
    }
    let dest = path.to_string_lossy();
    let args = ["worktree", "add", "--detach", "--quiet", &dest, commit];
    let mut command = git_command(&mirror, &args);
    // Files in Git LFS are left as their pointers: a mirror has no remote
    // for the filter to fetch them from, and a required one would fail the
    // checkout.
    command.env("GIT_LFS_SKIP_SMUDGE", "1");
    git_within(FETCH_LIMIT, command, &args)
        .await
        .wrap_err_with(|| format!("checking out {commit} at {}", path.display()))?;
    Ok(())
}

fn lock_path(snapshot: &Path) -> PathBuf {
    let mut path = snapshot.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

/// [`Snapshots::default_branch`], asked from `dir`, which this makes if it's
/// missing.
pub(crate) async fn default_branch(
    dir: &Path,
    git_url: &str,
    repo: &RepoName,
) -> Result<(String, String)> {
    check_name(repo)?;
    tokio::fs::create_dir_all(dir)
        .await
        .wrap_err_with(|| format!("creating {}", dir.display()))?;
    let url = repo_url(git_url, repo);
    let args = ["ls-remote", "--symref", "--", &url, "HEAD"];
    let answer = git_within(LOOK_LIMIT, git_command(dir, &args), &args)
        .await
        .wrap_err_with(|| format!("asking {url} for its default branch"))?;
    parse_head(&String::from_utf8_lossy(&answer))
        .ok_or_else(|| eyre!("{url} has no default branch"))
}

/// The commit that `branch` of `repo` is on now, asked from `dir`.
pub(crate) async fn branch_tip(
    dir: &Path,
    git_url: &str,
    repo: &RepoName,
    branch: &str,
) -> Result<String> {
    check_name(repo)?;
    let url = repo_url(git_url, repo);
    let name = format!("refs/heads/{branch}");
    let args = ["ls-remote", "--", &url, &name];
    let answer = git_within(LOOK_LIMIT, git_command(dir, &args), &args)
        .await
        .wrap_err_with(|| format!("asking {url} for its branch {branch}"))?;
    // Git lists any whose name ends that way.
    String::from_utf8_lossy(&answer)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(commit, found)| *found == name && is_full_sha(commit))
        .map(|(commit, _)| commit.to_owned())
        .ok_or_else(|| eyre!("{url} has no branch {branch}"))
}

/// Refuses a name that would lead out of the directory it's a part of: a
/// `repos` entry isn't held to GitHub's characters.
pub(crate) fn check_name(repo: &RepoName) -> Result<()> {
    let plain = |part: &str| !matches!(part, "" | "." | "..") && !part.contains('/');
    if plain(&repo.owner) && plain(&repo.name) {
        Ok(())
    } else {
        Err(eyre!("`{repo}` isn't a repository name"))
    }
}

pub(crate) fn check_commit(commit: &str) -> Result<()> {
    if is_full_sha(commit) {
        Ok(())
    } else {
        Err(eyre!("`{commit}` isn't a full commit id"))
    }
}

fn is_full_sha(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The branch and commit in `git ls-remote --symref <url> HEAD`'s answer.
fn parse_head(answer: &str) -> Option<(String, String)> {
    let mut branch = None;
    let mut commit = None;
    for line in answer.lines() {
        let Some((value, "HEAD")) = line.split_once('\t') else {
            continue;
        };
        match value.strip_prefix("ref: refs/heads/") {
            Some(name) => branch = Some(name.to_owned()),
            None if is_full_sha(value) => commit = Some(value.to_owned()),
            None => {}
        }
    }
    branch.zip(commit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heads_branch_and_commit_are_read_and_nothing_else() {
        let sha = "a".repeat(40);
        let both = format!("ref: refs/heads/feat/main\tHEAD\n{sha}\tHEAD\n");
        assert_eq!(parse_head(&both), Some(("feat/main".into(), sha.clone())));
        // An empty repository answers nothing, a detached head no branch.
        assert_eq!(parse_head(""), None);
        assert_eq!(parse_head(&format!("{sha}\tHEAD\n")), None);
        let other = format!("ref: refs/heads/main\tHEAD\n{sha}\trefs/remotes/origin/HEAD\n");
        assert_eq!(parse_head(&other), None);
    }

    #[test]
    fn names_that_lead_elsewhere_are_refused() {
        for (owner, name) in [("..", "x"), ("x", ".."), ("", "x"), ("x", "a/b")] {
            assert!(check_name(&RepoName::new(owner, name)).is_err());
        }
        assert!(check_name(&RepoName::new("quodlibetor", ".github")).is_ok());
    }
}
