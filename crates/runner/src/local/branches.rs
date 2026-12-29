//! The built-in for the usual GitHub flow: a local branch per PR, compared
//! with the PR's head. It sees commits only, not uncommitted edits.

use std::collections::{HashMap, HashSet};

use color_eyre::eyre::{Result, bail, eyre};
use sanic_core::{
    local::{Code, LocalCopy, Report, is_full_sha},
    pr::{PrKey, is_login},
    repo::{RepoName, parse_github_url},
};

use super::{Ended, LocalPr, Question, git, run};

/// The tree with nothing in it, which git knows without having it, for SHA-1
/// and SHA-256.
const EMPTY_TREES: [&str; 2] = [
    "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
];

/// How each side's diff is written, so that the user's settings don't say, and
/// it runs nothing. [`Checkout::side`] leaves out the checkout's attributes.
const DIFF: [&str; 14] = [
    "diff-tree",
    "-r",
    "-p",
    "--full-index",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--no-renames",
    "--no-indent-heuristic",
    "--diff-algorithm=myers",
    "--submodule=short",
    "--unified=3",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

/// A local branch, and what its config says it tracks.
#[derive(Debug, Default)]
struct Branch {
    name: String,
    sha: String,
    /// `branch.<name>.remote`: a remote's name, or a URL.
    remote: Option<String>,
    /// `branch.<name>.merge`.
    merge: Option<String>,
}

/// What a checkout's refs and config say.
#[derive(Debug, Default)]
struct Refs {
    branches: Vec<Branch>,
    /// `refs/remotes/...`, each with its commit.
    tracking: HashMap<String, String>,
    /// Each remote's GitHub repository, by the remote's name.
    remotes: HashMap<String, RepoName>,
}

impl Refs {
    /// The GitHub repository that `remote`, a remote's name or a URL, is.
    fn repo(&self, remote: &str) -> Option<RepoName> {
        let known = self.remotes.get(remote).cloned();
        known.or_else(|| parse_github_url(remote))
    }

    /// The commit each remote that is `repo` last had for `branch`.
    fn fetched<'a>(&'a self, repo: &RepoName, branch: &str) -> impl Iterator<Item = &'a str> {
        self.remotes
            .iter()
            .filter(move |(_, r)| *r == repo)
            .filter_map(move |(name, _)| {
                let tracking = self.tracking.get(&format!("refs/remotes/{name}/{branch}"));
                tracking.map(String::as_str)
            })
    }
}

/// How sure it is that a branch is a PR's, before its commits are looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Claim {
    /// It tracks the PR, or its branch in a fork of yours.
    Tracks,
    /// It tracks a branch of the PR's own repository with the name of the
    /// PR's. The PR can come from a fork's branch of that name instead.
    TracksName,
    /// It's only called what the PR's branch is.
    Named,
}

/// A checkout's git, for one question.
struct Checkout<'a> {
    question: &'a Question,
    most: usize,
    refs: Refs,
    /// The commits it has, of those that PRs name.
    has: HashSet<String>,
}

/// The local copies of the question's PRs.
pub(super) async fn read(question: &Question, most: usize) -> Result<Report> {
    if !question.checkout.path.join(".git").exists() {
        bail!("it has no .git for the built-in to read; `local` in the config can name a command");
    }
    let mut checkout = Checkout {
        question,
        most,
        refs: Refs::default(),
        has: HashSet::new(),
    };
    checkout.refs = checkout.read_refs().await?;
    checkout.has = checkout.read_has().await?;
    let mut report = Report::default();
    for pr in &question.prs {
        if let Some(copy) = checkout.copy_of(pr).await? {
            report.copies.insert(pr.key.clone(), copy);
        }
    }
    Ok(report)
}

impl Checkout<'_> {
    async fn try_git(&self, args: &[&str]) -> Result<Ended> {
        run(git(&self.question.checkout.path, args), self.most).await
    }

    async fn git(&self, args: &[&str]) -> Result<String> {
        let ended = self.try_git(args).await?;
        if !ended.status.success() {
            let name = args.first().copied().unwrap_or_default();
            bail!("`git {name}` ended with {}: {}", ended.status, ended.said());
        }
        Ok(String::from_utf8_lossy(&ended.stdout).into_owned())
    }

    async fn read_refs(&self) -> Result<Refs> {
        let mut refs = Refs::default();
        let format = "--format=%(refname)%00%(objectname)";
        let listed = self
            .git(&["for-each-ref", format, "refs/heads", "refs/remotes"])
            .await?;
        for line in listed.lines() {
            let Some((name, sha)) = line.split_once('\0').filter(|(_, sha)| is_full_sha(sha))
            else {
                continue;
            };
            if let Some(branch) = name.strip_prefix("refs/heads/") {
                refs.branches.push(Branch {
                    name: branch.into(),
                    sha: sha.into(),
                    ..Branch::default()
                });
            } else {
                refs.tracking.insert(name.into(), sha.into());
            }
        }
        // With `url.<base>.insteadOf` applied, which the config alone isn't.
        for line in self.git(&["remote", "--verbose"]).await?.lines() {
            let mut fields = line.split_whitespace();
            if let (Some(name), Some(url)) = (fields.next(), fields.next())
                && let Some(repo) = parse_github_url(url)
            {
                refs.remotes.entry(name.into()).or_insert(repo);
            }
        }
        let wanted = r"^branch\..*\.(remote|merge)$";
        let config = self
            .try_git(&["config", "--null", "--get-regexp", wanted])
            .await?;
        // With none of them set, it says so by its status and prints nothing.
        for entry in String::from_utf8_lossy(&config.stdout).split('\0') {
            let Some((key, value)) = entry.split_once('\n') else {
                continue;
            };
            let Some((section, key)) = key.rsplit_once('.') else {
                continue;
            };
            if let Some(name) = section.strip_prefix("branch.")
                && let Some(branch) = refs.branches.iter_mut().find(|b| b.name == name)
            {
                let slot = match key {
                    "remote" => &mut branch.remote,
                    _ => &mut branch.merge,
                };
                *slot = Some(value.into());
            }
        }
        Ok(refs)
    }

    /// Which of the commits the PRs name are here, from one git.
    async fn read_has(&self) -> Result<HashSet<String>> {
        let named = self.question.prs.iter();
        let named: Vec<&str> = named
            .flat_map(|pr| [pr.head_sha.as_str(), pr.base_sha.as_str()])
            .filter(|sha| is_full_sha(sha))
            .collect();
        if named.is_empty() {
            return Ok(HashSet::new());
        }
        let args = ["rev-list", "--no-walk=unsorted", "--ignore-missing"];
        let found = self.git(&[&args[..], &named].concat()).await?;
        Ok(found.lines().map(String::from).collect())
    }

    /// The local copy of `pr`, if a branch is one.
    async fn copy_of(&self, pr: &LocalPr) -> Result<Option<LocalCopy>> {
        let mut claims: Vec<(Claim, &Branch)> = self
            .refs
            .branches
            .iter()
            .filter_map(|branch| Some((self.claim(pr, branch)?, branch)))
            .collect();
        // The PR's own name first, then as git lists them.
        claims.sort_by_key(|(_, branch)| Some(&branch.name) != pr.head_ref.as_ref());
        let mut found = Vec::new();
        let mut unsure = None;
        for (claim, branch) in &claims {
            if *claim == Claim::Tracks {
                found.push((*claim, *branch));
                continue;
            }
            match self.is_backed(pr, *claim, branch).await {
                Ok(true) => found.push((*claim, *branch)),
                Ok(false) => {}
                // Such as a file that a partial clone lacks: that's about this
                // PR, so the others are still told.
                Err(err) => {
                    unsure.get_or_insert((*branch, err));
                }
            }
        }
        let sure = found.iter().any(|(claim, _)| *claim == Claim::Tracks);
        found.retain(|(claim, _)| !sure || *claim == Claim::Tracks);
        let Some((_, branch)) = found.first() else {
            return Ok(unsure.map(|(branch, err)| LocalCopy {
                commit: Some(branch.sha.clone()),
                change: Some(branch.name.clone()),
                reason: Some(format!("{err:#}")),
                ..LocalCopy::new(Code::Unknown)
            }));
        };
        let compared = if self.has.contains(&pr.head_sha) {
            self.compare(pr, &branch.sha).await
        } else {
            Err(eyre!("the PR's head isn't in this checkout: fetch it"))
        };
        let mut pushed_head = self.has.contains(&pr.head_sha).then(|| pr.head_sha.clone());
        let (code, reason) = match compared {
            Ok(Code::Ahead | Code::Changed) if self.is_pushed(pr, branch) => {
                pushed_head = Some(branch.sha.clone());
                (Code::Same, None)
            }
            Ok(code) => (code, None),
            Err(err) => (Code::Unknown, Some(format!("{err:#}"))),
        };
        Ok(Some(LocalCopy {
            pushed_head,
            commit: Some(branch.sha.clone()),
            change: Some(branch.name.clone()),
            copies: u32::try_from(found.len()).ok().filter(|n| *n > 1),
            reason,
            ..LocalCopy::new(code)
        }))
    }

    /// Whether `branch` is where the PR's branch was last seen, though that
    /// isn't the head that's stored: it was pushed since the last sync.
    fn is_pushed(&self, pr: &LocalPr, branch: &Branch) -> bool {
        self.last_fetched(pr).contains(&branch.sha.as_str())
    }

    /// Where `pr`'s branch was last seen, in its own repository or your fork.
    /// One with its base's name is a fork's.
    fn last_fetched(&self, pr: &LocalPr) -> Vec<&str> {
        let Some(name) = &pr.head_ref else {
            return Vec::new();
        };
        let own = (pr.base_ref.as_ref() != Some(name)).then_some(&pr.key.repo);
        let fork = RepoName::new(&self.question.me, &pr.key.repo.name);
        let repos = own.into_iter().chain([&fork]);
        repos
            .flat_map(|repo| self.refs.fetched(repo, name))
            .collect()
    }

    /// What `branch`'s config and name say of its being `pr`'s.
    fn claim(&self, pr: &LocalPr, branch: &Branch) -> Option<Claim> {
        let PrKey { repo, number } = &pr.key;
        let tracks = branch.remote.as_deref().and_then(|r| self.refs.repo(r));
        let merge = branch.merge.as_deref().unwrap_or_default();
        if tracks.as_ref() == Some(repo) && merge == format!("refs/pull/{number}/head") {
            return Some(Claim::Tracks);
        }
        let name = pr.head_ref.as_deref()?;
        if let Some(tracks) = tracks.filter(|_| merge.strip_prefix("refs/heads/") == Some(name)) {
            if tracks != *repo
                && is_login(&tracks.owner, &self.question.me)
                && tracks.name == repo.name
            {
                return Some(Claim::Tracks);
            }
            // A branch isn't merged into itself, so the PR is a fork's.
            if tracks == *repo && pr.base_ref.as_deref() != Some(name) {
                return Some(Claim::TracksName);
            }
        }
        (branch.name == name).then_some(Claim::Named)
    }

    /// Whether `branch`'s commits, or where it was, say it's `pr`'s, as
    /// its `claim` leaves open.
    async fn is_backed(&self, pr: &LocalPr, claim: Claim, branch: &Branch) -> Result<bool> {
        let name = pr.head_ref.as_deref().unwrap_or_default();
        if self.has.contains(&pr.head_sha) {
            let head = pr.head_sha.as_str();
            let mut fetched = self.refs.fetched(&pr.key.repo, name);
            return Ok(
                (claim == Claim::TracksName && fetched.any(|sha| sha == head))
                    || self.shares(pr, branch, head).await?,
            );
        }
        if claim == Claim::TracksName {
            return Ok(true);
        }
        // Without the head, by what was last fetched of the PR's branch.
        for sha in self.last_fetched(pr) {
            if self.shares(pr, branch, sha).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether `branch` has something of the PR's branch as it was at `sha`:
    /// it's there or was, has a commit of it that the base hasn't, or has its
    /// diff.
    async fn shares(&self, pr: &LocalPr, branch: &Branch, sha: &str) -> Result<bool> {
        if branch.sha == sha {
            return Ok(true);
        }
        let full = format!("refs/heads/{}", branch.name);
        // It fails for a branch with no log.
        let log = self.try_git(&["rev-list", "--walk-reflogs", &full]).await?;
        if String::from_utf8_lossy(&log.stdout)
            .lines()
            .any(|was| was == sha)
        {
            return Ok(true);
        }
        let bases = self.bases(pr, false);
        if bases.is_empty() {
            return Ok(false);
        }
        if let Some(common) = self.fork_point(&branch.sha, &[sha]).await? {
            let args = ["rev-list", "--count", &common, "--not"];
            let own = self.git(&[&args[..], &bases].concat()).await?;
            if own.trim() != "0" {
                return Ok(true);
            }
        }
        let [local, pushed] = self.sides(pr, &branch.sha, sha).await?;
        Ok(local
            .zip(pushed)
            .is_some_and(|(local, pushed)| !local.diff.is_empty() && local.diff == pushed.diff))
    }

    /// Where `pr`'s base branch is, as far as the checkout knows: as stored,
    /// as last fetched and, with `local`, as its local branch, which a
    /// stack's next branch can be on before it's pushed.
    fn bases<'a>(&'a self, pr: &'a LocalPr, local: bool) -> Vec<&'a str> {
        let mut bases = Vec::new();
        if self.has.contains(&pr.base_sha) {
            bases.push(pr.base_sha.as_str());
        }
        if let Some(name) = &pr.base_ref {
            bases.extend(self.refs.fetched(&pr.key.repo, name));
            let own = self.refs.branches.iter().find(|b| b.name == *name);
            bases.extend(own.filter(|_| local).map(|b| b.sha.as_str()));
        }
        bases
    }

    /// The best common ancestor of `commit` and any of `others`.
    async fn fork_point(&self, commit: &str, others: &[&str]) -> Result<Option<String>> {
        let found = self
            .try_git(&[&["merge-base", commit][..], others].concat())
            .await?;
        let found = String::from_utf8_lossy(&found.stdout).trim().to_owned();
        Ok(Some(found).filter(|sha| is_full_sha(sha)))
    }

    /// How `local` compares with `pr`'s head, which is here.
    async fn compare(&self, pr: &LocalPr, local: &str) -> Result<Code> {
        let head = pr.head_sha.as_str();
        if local == head {
            return Ok(Code::Same);
        }
        let range = format!("{local}...{head}");
        let counts = self
            .git(&["rev-list", "--left-right", "--count", &range])
            .await?;
        match counts.trim().split_once('\t') {
            Some((_, "0")) => return Ok(Code::Ahead),
            Some(("0", _)) => return Ok(Code::Behind),
            _ => {}
        }
        // Without its base, a rebase can't be told from a change.
        if self.bases(pr, false).is_empty() {
            bail!("the PR's base isn't in this checkout: fetch it");
        }
        let parted = self.fork_point(local, &[head]).await?;
        let (Some(_), [Some(local), Some(pushed)]) = (parted, self.sides(pr, local, head).await?)
        else {
            let shallow = self.git(&["rev-parse", "--is-shallow-repository"]).await?;
            if shallow.trim() == "true" {
                bail!("this checkout's history is cut short before where they part");
            }
            return Ok(Code::Changed);
        };
        Ok(if local.diff != pushed.diff {
            Code::Changed
        } else if local.base == pushed.base {
            Code::Same
        } else {
            Code::Rebased
        })
    }

    /// `local`'s and `pushed`'s diffs from the PR's base; `None` for one
    /// whose base isn't known here.
    async fn sides(&self, pr: &LocalPr, local: &str, pushed: &str) -> Result<[Option<Side>; 2]> {
        Ok([
            self.side(local, &self.bases(pr, true)).await?,
            self.side(pushed, &self.bases(pr, false)).await?,
        ])
    }

    async fn side(&self, commit: &str, bases: &[&str]) -> Result<Option<Side>> {
        if bases.is_empty() {
            return Ok(None);
        }
        let Some(base) = self.fork_point(commit, bases).await? else {
            return Ok(None);
        };
        let [sha1, sha256] = EMPTY_TREES;
        let no_attributes = if commit.len() == sha1.len() {
            sha1
        } else {
            sha256
        };
        let args = [&DIFF[..], &[&base, commit]].concat();
        let mut command = git(&self.question.checkout.path, &args);
        // A file set to have no diff would be told by its blobs, which a rebase
        // changes. A git from before this variable does that.
        command.env("GIT_ATTR_SOURCE", no_attributes);
        let ended = run(command, self.most).await?;
        if !ended.status.success() {
            bail!(
                "`git diff-tree` ended with {}: {}",
                ended.status,
                ended.said()
            );
        }
        Ok(Some(Side {
            diff: placeless(&ended.stdout),
            base,
        }))
    }
}

/// One side's diff, less where it is, and what it's from.
struct Side {
    base: String,
    diff: Vec<u8>,
}

/// `diff` without what changes as it moves to another base: hunks' line
/// numbers and the blobs' ids, but for a binary file's, which are all that's
/// said of it.
fn placeless(diff: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(diff.len());
    let mut lines = diff.split_inclusive(|b| *b == b'\n').peekable();
    // How many lines are left of a hunk's old and new side: only outside of
    // hunks is a line a header.
    let (mut old, mut new) = (0u64, 0u64);
    while let Some(line) = lines.next() {
        if old > 0 || new > 0 {
            match line.first() {
                Some(b'-') => old = old.saturating_sub(1),
                Some(b'+') => new = new.saturating_sub(1),
                Some(b'\\') => {}
                _ => {
                    old = old.saturating_sub(1);
                    new = new.saturating_sub(1);
                }
            }
            out.extend_from_slice(line);
        } else if let Some(sizes) = hunk(line) {
            (old, new) = sizes;
            out.extend_from_slice(b"@@\n");
        } else if line.starts_with(b"index ") {
            if lines
                .peek()
                .is_some_and(|l| l.starts_with(b"Binary files "))
            {
                out.extend_from_slice(line);
            } else if let Some(mode) = line.rsplit(|b| *b == b' ').next() {
                // `index a..b 100644`: the mode is the file's own.
                if !mode.contains(&b'.') {
                    out.extend_from_slice(mode);
                }
            }
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

/// How many lines of each side the hunk that `line` heads has, if it heads
/// one: `@@ -1,2 +3,4 @@`, where a count of one is left out.
fn hunk(line: &[u8]) -> Option<(u64, u64)> {
    let line = std::str::from_utf8(line.get(..line.len().min(100))?)
        .or_else(|err| std::str::from_utf8(&line[..err.valid_up_to()]))
        .ok()?;
    let mut parts = line.strip_prefix("@@ -")?.split(' ');
    let count = |range: &str| match range.split_once(',') {
        Some((_, count)) => count.parse().ok(),
        None => Some(1),
    };
    let old = count(parts.next()?)?;
    let new = count(parts.next()?.strip_prefix('+')?)?;
    Some((old, new))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(at: u32, index: &str, line: &str) -> Vec<u8> {
        placeless(
            format!(
                "diff --git a/ring b/ring\nindex {index} 100644\n--- a/ring\n+++ b/ring\n\
                 @@ -{at},2 +{at},2 @@ fn near_{at}()\n a\n-index 1..2\n+{line}\n"
            )
            .as_bytes(),
        )
    }

    #[test]
    fn a_diff_is_the_same_wherever_it_applies() {
        assert_eq!(placed(1, "a..b", "@@ x"), placed(90, "c..d", "@@ x"));
        assert_ne!(placed(1, "a..b", "@@ x"), placed(1, "a..b", "@@ y"));
        // What looks like a header in a hunk is content.
        assert_ne!(
            placed(1, "a..b", "index 1..2"),
            placed(1, "a..b", "index 1..3")
        );
    }

    #[test]
    fn a_binary_file_is_told_by_its_blobs() {
        let binary = |blob: &str| {
            placeless(
                format!(
                    "diff --git a/r b/r\nindex 1..{blob} 100644\nBinary files a/r and b/r differ\n"
                )
                .as_bytes(),
            )
        };
        assert_eq!(binary("2"), binary("2"));
        assert_ne!(binary("2"), binary("3"));
    }
}
