//! Bare mirrors of GitHub repositories, and throwaway worktrees of PR heads.
//!
//! Review runs never touch your own checkouts. Each repository gets one
//! bare mirror under the data directory; a run fetches the PR into it and
//! checks the head out as a detached worktree, which it removes afterwards.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs::TryLockError,
    os::unix::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    pin::Pin,
    process::{Output, Stdio},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use color_eyre::{
    Section,
    eyre::{Report, Result, WrapErr, eyre},
};
use sanic_core::{
    hold::{ClaudeLink, is_claude_path},
    pr::PrKey,
    repo::RepoName,
};
use tokio::{io::AsyncReadExt, process::Command, time::Instant};
use tracing::warn;

use crate::{
    claude::KillGroup,
    diff::{CONTEXT, LineMap},
    downloads::{Again, Download, Downloads, TICK, What},
    progress::{Crawl, Phase, Progress, Said},
};

/// How long fetching, or checking a commit out, may take. Long, for the
/// first fetch of a large repository: it only keeps one that hangs from
/// holding a lock for ever. [`STALLED`] ends most of those sooner.
pub(crate) const FETCH_LIMIT: Duration = Duration::from_hours(1);

/// Has git give up on an HTTP remote that sends next to nothing for a long
/// while. Long, since one says nothing while it prepares a large pack.
const STALLED: [&str; 4] = [
    "-c",
    "http.lowSpeedLimit=1000",
    "-c",
    "http.lowSpeedTime=900",
];

/// How often a lock another process holds is tried again.
const LOCK_POLL: Duration = Duration::from_millis(100);

/// How long ago a pack that was never finished must have been written to for
/// [`clear_packs`] to take it for abandoned.
const SETTLED: Duration = Duration::from_mins(5);

/// How a fetch is tried again. A transfer can crawl for as long as its
/// connection lasts, where a new one doesn't.
#[derive(Debug, Clone, Copy)]
struct Tries {
    /// The last takes whatever speed it gets, for a link that's simply slow.
    most: u32,
    /// Bytes a second that are fast enough, and how long it may be slower.
    enough: u64,
    patience: Duration,
    /// Before another attempt once the connection broke.
    pause: Duration,
    /// How long each may take. Another is only begun, by itself, in the first
    /// half of that since the first or the one you asked for, so that whoever
    /// else wants the mirror doesn't wait for all of them in full.
    limit: Duration,
}

const TRIES: Tries = Tries {
    most: 3,
    enough: 256 * 1024,
    patience: Duration::from_secs(15),
    pause: Duration::from_secs(2),
    limit: FETCH_LIMIT,
};

/// What a fetch that failed is made again from.
#[derive(Debug, Clone)]
enum Refetch {
    Commit {
        git_url: String,
        repo: RepoName,
        commit: String,
        keep: String,
    },
    Pull {
        git_url: String,
        key: PrKey,
        head: String,
        base: String,
    },
}

/// How many files of one name are read at a commit, how many bytes each may
/// have, and how many all may: a PR can put any number there.
const MOST_NAMED: usize = 32;
const MOST_LARGE: u64 = 4 * 1024 * 1024;
const MOST_READ: u64 = 16 * 1024 * 1024;

/// How long git gets to list or read those.
const READ_LIMIT: Duration = Duration::from_mins(1);

/// The files of one name at a commit, as far as they were read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Named {
    /// Those that are text, the ones nearest the root first.
    pub texts: Vec<String>,
    /// How many others there are: too large or too many, not text, or symlinks,
    /// which are never followed.
    pub unread: usize,
}

#[derive(Debug, Clone)]
pub struct Mirrors {
    root: PathBuf,
}

/// Checkouts (the fetch and `worktree add`) into one mirror run one at a
/// time, by mirror path. Process-wide rather than per [`Mirrors`], since
/// the TUI's chats check out with their own alongside `serve`'s reviews;
/// [`lock_file`] does the same across processes, for `sanic-review chat`.
/// Fetches of a default branch take turns apart from those, by
/// [`branch_lock`], so a slow one never holds up a PR's checkout.
/// [`Worktree::remove`] doesn't take this lock, so a removal can run
/// alongside another run's checkout; `worktree add` locks its new entry
/// while creating it, so the removal's `worktree prune` skips it.
static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

/// Where the file lock for `mirror` lives: beside it, as `<name>.git.lock`.
fn lock_path(mirror: &Path) -> PathBuf {
    let mut path = mirror.as_os_str().to_owned();
    path.push(".lock");
    PathBuf::from(path)
}

/// What fetches of `mirror`'s default branch take turns on, in place of the
/// mirror itself.
fn branch_lock(mirror: &Path) -> PathBuf {
    let mut path = mirror.as_os_str().to_owned();
    path.push(".branch");
    PathBuf::from(path)
}

/// Takes an exclusive advisory lock (`flock`) on `path`, creating it and its
/// directory as needed, and waits for any other holder, in this process or
/// another, calling `on_wait` first if there is one. The lock is released
/// when the file is dropped. It tries again now and then rather than block a
/// thread, which `serve` couldn't stop without.
pub async fn lock_file(path: &Path, on_wait: impl FnOnce()) -> Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .wrap_err_with(|| format!("creating {}", dir.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .wrap_err_with(|| format!("opening {}", path.display()))?;
    let mut on_wait = Some(on_wait);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if let Some(on_wait) = on_wait.take() {
                    on_wait();
                }
            }
            Err(TryLockError::Error(err)) => {
                return Err(err).wrap_err_with(|| format!("locking {}", path.display()));
            }
        }
        tokio::time::sleep(LOCK_POLL).await;
    }
}

/// What [`Mirrors::checkout`] is doing, for a caller that shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Another checkout from the mirror, in this process or another, has
    /// it; this one waits for that to finish. Only reported when it does
    /// have to wait.
    Waiting,
    /// Fetching the PR, because the mirror lacks its head or base.
    Fetching,
    /// Adding the worktree.
    CheckingOut,
}

/// What changed in a PR since an earlier head: see
/// [`Worktree::interdiff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Interdiff {
    /// The earlier head is an ancestor of the new one, on the same merge
    /// base: the diff between them.
    Diff(String),
    /// It isn't, as after a rebase or a merge of the base: a `git
    /// range-diff` of the PR's commits then against its commits now.
    RangeDiff(String),
}

impl Interdiff {
    #[must_use]
    pub fn text(&self) -> &str {
        let (Self::Diff(text) | Self::RangeDiff(text)) = self;
        text
    }
}

/// A PR head checked out for one run.
#[derive(Debug)]
pub struct Worktree {
    mirror: PathBuf,
    path: PathBuf,
    /// Where the PR branched from its base; GitHub diffs against this.
    merge_base: String,
    head_sha: String,
}

impl Mirrors {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn downloads(&self) -> Arc<Downloads> {
        Downloads::of(&self.root)
    }

    /// Puts a fetch of `what` on record, which is made `again` if it fails and
    /// you ask.
    fn download(&self, what: &What, again: Refetch) -> Download {
        let mirrors = self.clone();
        let restart = move || mirrors.clone().refetch(again.clone());
        self.downloads().begin(what, Arc::new(restart))
    }

    fn refetch(self, again: Refetch) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            let fetched = match &again {
                Refetch::Commit {
                    git_url,
                    repo,
                    commit,
                    keep,
                } => self.fetch_commit(git_url, repo, commit, keep).await,
                Refetch::Pull {
                    git_url,
                    key,
                    head,
                    base,
                } => self.fetch_pr(git_url, key, head, base).await,
            };
            if let Err(err) = fetched {
                warn!("downloading a repository again failed: {err:?}");
            }
        })
    }

    pub(crate) fn mirror_path(&self, repo: &RepoName) -> PathBuf {
        self.root
            .join(&repo.owner)
            .join(format!("{}.git", repo.name))
    }

    /// The mirrors a data dir keeps, under `mirrors/`.
    #[must_use]
    pub fn in_data_dir(data_dir: &Path) -> Self {
        Self::new(data_dir.join("mirrors"))
    }

    /// Whether `repo`'s mirror has `commit`, a full or short SHA. Blocks
    /// on `git`, and never fetches.
    #[must_use]
    pub fn has_commit(&self, repo: &RepoName, commit: &str) -> bool {
        let mirror = self.mirror_path(repo);
        is_sha(commit)
            && mirror.is_dir()
            && git_blocking(
                &mirror,
                &["cat-file", "-e", &format!("{commit}^{{commit}}")],
            )
            .is_ok()
    }

    /// `path` as it is at `commit` in `repo`'s mirror, or `None` if the
    /// mirror doesn't have that commit, or that commit doesn't have that
    /// file (a submodule's entry isn't one). Blocks on `git`, and never
    /// fetches.
    pub fn file_at(&self, repo: &RepoName, commit: &str, path: &str) -> Result<Option<Vec<u8>>> {
        let mirror = self.mirror_path(repo);
        if !is_sha(commit) || !mirror.is_dir() {
            return Ok(None);
        }
        // One argument, so a path can't pass for an option. Asking its
        // type fails too if the mirror doesn't have the commit.
        let spec = format!("{commit}:{path}");
        let is_blob = git_blocking(&mirror, &["cat-file", "-t", &spec])
            .is_ok_and(|kind| kind.trim_ascii() == b"blob");
        if !is_blob {
            return Ok(None);
        }
        git_blocking(&mirror, &["cat-file", "blob", &spec])
            .map(Some)
            .wrap_err_with(|| format!("reading {path} at {commit} from {}", mirror.display()))
    }

    /// The diff of a PR whose head is `head` on `base`, from where it
    /// left the base, exactly as a review's `pr.diff` (see
    /// [`Worktree::diff`]), or `None` if the mirror doesn't have both
    /// commits. Needs no worktree. Blocks on `git`, and never fetches.
    pub fn pr_diff(&self, repo: &RepoName, base: &str, head: &str) -> Result<Option<String>> {
        if !(self.has_commit(repo, base) && self.has_commit(repo, head)) {
            return Ok(None);
        }
        let mirror = self.mirror_path(repo);
        let merge_base = git_blocking(&mirror, &["merge-base", base, head])
            .wrap_err_with(|| format!("finding where {head} left {base}"))?;
        let merge_base = String::from_utf8_lossy(&merge_base).trim().to_owned();
        let diff = git_blocking(&mirror, &DiffArgs::new(&merge_base, head).args())
            .wrap_err_with(|| format!("diffing {head} from {merge_base}"))?;
        Ok(Some(String::from_utf8_lossy(&diff).into_owned()))
    }

    /// [`Mirrors::pr_diff`] for commits the mirror has.
    pub(crate) async fn diff(&self, repo: &RepoName, base: &str, head: &str) -> Result<String> {
        let mirror = self.mirror_path(repo);
        let merge_base = git(&mirror, &["merge-base", base, head])
            .await
            .wrap_err_with(|| format!("finding where {head} left {base}"))?;
        git(&mirror, &DiffArgs::new(merge_base.trim(), head).args())
            .await
            .wrap_err_with(|| format!("diffing {head} from {base}"))
    }

    /// The files called `name` in `repo` at a PR's `head`, and where that left
    /// `base`, which the mirror has. Read by commit, never from a worktree. Never
    /// fetches.
    pub async fn files_named(
        &self,
        repo: &RepoName,
        head: &str,
        base: &str,
        name: &str,
    ) -> Result<[Named; 2]> {
        if !is_sha(head) || !is_sha(base) {
            return Err(eyre!("`{head}` or `{base}` isn't a commit"));
        }
        let mirror = self.mirror_path(repo);
        let left = merge_base(&mirror, base, head).await?;
        let left = left.unwrap_or_else(|| base.to_owned());
        Ok([
            files_named(&mirror, head, name).await?,
            files_named(&mirror, &left, name).await?,
        ])
    }

    /// Fetches `key`'s head and base into the mirror, as a checkout does
    /// and taking turns with checkouts as they do, unless it has both
    /// already. Reaches the network.
    pub async fn fetch_pr(
        &self,
        git_url: &str,
        key: &PrKey,
        head_sha: &str,
        base_sha: &str,
    ) -> Result<()> {
        let what = What::pull(&key.repo, key.number);
        let _taken = self.take_for(&what, &self.mirror_path(&key.repo)).await?;
        self.fetch(git_url, key, head_sha, base_sha, &mut |_| {})
            .await?;
        Ok(())
    }

    /// Removes a worktree of `repo`'s mirror whose [`Worktree`] was lost,
    /// e.g. to a panic. Does nothing if there isn't one at `path`.
    pub async fn remove_worktree(&self, repo: &RepoName, path: &Path) {
        remove_worktree(&self.mirror_path(repo), path).await;
    }

    /// Takes `repo`'s mirror for a checkout, in this process and across
    /// processes, telling `progress` once if it has to wait. Giving up on
    /// this while it waits leaves nothing behind.
    pub(crate) async fn take(
        &self,
        repo: &RepoName,
        progress: &mut impl FnMut(Step),
    ) -> Result<Taken> {
        take(&self.mirror_path(repo), progress).await
    }

    /// Takes the locks for `path`, on record as a wait for `what` meanwhile.
    pub(crate) async fn take_for(&self, what: &What, path: &Path) -> Result<Taken> {
        let downloads = self.downloads();
        let mut waits = None;
        let waiting = &mut |_| waits = Some(downloads.waiting(what));
        take(path, waiting).await
    }

    /// Makes `repo`'s mirror, if it's not there, and fetches `commit` into
    /// it as `keep`, a ref fetches after it start from, unless it has all of
    /// it. Checkouts from the mirror go on meanwhile.
    pub(crate) async fn fetch_commit(
        &self,
        git_url: &str,
        repo: &RepoName,
        commit: &str,
        keep: &str,
    ) -> Result<()> {
        let mirror = self.mirror_path(repo);
        let what = What::branch(repo);
        let _turn = self.take_for(&what, &branch_lock(&mirror)).await?;
        if mirror.is_dir() && has_all(&mirror, commit).await {
            return Ok(());
        }
        {
            let _taken = self.take_for(&what, &mirror).await?;
            init(&mirror).await?;
            clear_packs(&mirror);
        }
        let url = repo_url(git_url, repo);
        let refspec = format!("+{commit}:{keep}");
        let again = Refetch::Commit {
            git_url: git_url.to_owned(),
            repo: repo.clone(),
            commit: commit.to_owned(),
            keep: keep.to_owned(),
        };
        let mut download = self.download(&what, again);
        // The one of its two locks that this hasn't taken.
        let beside = &mirror;
        let mut fetched = fetch_refs(&mirror, &url, &[&refspec], beside, &mut download).await;
        // Git ends a fetch by reading every worktree's entry, and gives up on
        // one that a checkout beside this is halfway through making. All of
        // the commit is here by then, so fetching again only moves the ref.
        if fetched.is_err() && self.has_all_settled(repo, commit).await? {
            fetched = fetch_refs(&mirror, &url, &[&refspec], beside, &mut download).await;
        }
        download.end(fetched.as_ref().map_err(NotFetched::why).copied());
        fetched
            .map_err(|failed| failed.err)
            .wrap_err_with(|| format!("fetching {commit} from {url}"))
    }

    /// [`has_all`], while no checkout from `repo`'s mirror is being made.
    async fn has_all_settled(&self, repo: &RepoName, commit: &str) -> Result<bool> {
        let mirror = self.mirror_path(repo);
        let _taken = self.take(repo, &mut |_| {}).await?;
        clear_half_made(&mirror);
        Ok(has_all(&mirror, commit).await)
    }

    /// Fetches `key`'s head and base into the mirror, which the caller has
    /// taken, unless it has both already.
    async fn fetch(
        &self,
        git_url: &str,
        key: &PrKey,
        head_sha: &str,
        base_sha: &str,
        progress: &mut impl FnMut(Step),
    ) -> Result<PathBuf> {
        let mirror = self.mirror_path(&key.repo);
        init(&mirror).await?;

        // A SHA names the same commit forever, so a mirror that has both
        // has everything the checkout and the merge base need; nothing
        // reads the `refs/pull/N/head` a fetch updates.
        if !(has_all(&mirror, head_sha).await && has_all(&mirror, base_sha).await) {
            progress(Step::Fetching);
            // Only while no branch is being fetched either.
            if let Some(_turn) = try_take(&branch_lock(&mirror)) {
                clear_packs(&mirror);
            }
            let url = repo_url(git_url, &key.repo);
            let pull_ref = format!("+refs/pull/{0}/head:refs/pull/{0}/head", key.number);
            let what = What::pull(&key.repo, key.number);
            let again = Refetch::Pull {
                git_url: git_url.to_owned(),
                key: key.clone(),
                head: head_sha.to_owned(),
                base: base_sha.to_owned(),
            };
            let mut download = self.download(&what, again);
            let refs = [&*pull_ref, base_sha];
            let beside = &branch_lock(&mirror);
            let fetched = fetch_refs(&mirror, &url, &refs, beside, &mut download).await;
            download.end(fetched.as_ref().map_err(NotFetched::why).copied());
            fetched
                .map_err(|failed| failed.err)
                .wrap_err_with(|| format!("fetching {} from {url}", key.url()))?;
            if !has_commit(&mirror, head_sha).await {
                return Err(eyre!(
                    "{} head {head_sha} is gone; it was probably force-pushed away",
                    key.url()
                ));
            }
        }
        Ok(mirror)
    }

    /// What `key`'s `head_sha` on `base_sha` needs for its `.claude`
    /// check, from the mirror, fetching the head and base as a checkout
    /// does: every path any of the PR's commits touches, and the symlinks
    /// with a `.claude` component in the head's tree. With no commit in common
    /// there's no telling which commits are the PR's, so it's each path that a
    /// checkout of the head has and the base doesn't, or has otherwise.
    pub async fn claude_tree(
        &self,
        git_url: &str,
        key: &PrKey,
        head_sha: &str,
        base_sha: &str,
    ) -> Result<ClaudeTree> {
        let mut progress = |_| {};
        let _taken = self.take(&key.repo, &mut progress).await?;
        let mirror = self
            .fetch(git_url, key, head_sha, base_sha, &mut progress)
            .await?;
        let touched = match merge_base(&mirror, base_sha, head_sha).await? {
            Some(merge_base) => touched(&mirror, &merge_base, head_sha).await,
            None => differing(&mirror, base_sha, head_sha).await,
        };
        Ok(ClaudeTree {
            touched: touched.wrap_err_with(|| format!("listing what {} touches", key.url()))?,
            links: claude_links(&mirror, head_sha)
                .await
                .wrap_err_with(|| format!("reading the symlinks of {} at {head_sha}", key.url()))?,
        })
    }

    /// Fetches `key`'s head and base into the mirror from
    /// `<git_url>/<owner>/<name>.git`, unless it has both already, then
    /// checks `head_sha` out at `dest`, replacing anything a previous
    /// attempt left there. Tells `progress` each [`Step`] as it starts.
    pub async fn checkout(
        &self,
        git_url: &str,
        key: &PrKey,
        head_sha: &str,
        base_sha: &str,
        dest: &Path,
        mut progress: impl FnMut(Step),
    ) -> Result<Worktree> {
        let _taken = self.take(&key.repo, &mut progress).await?;
        self.check_out(git_url, key, head_sha, base_sha, dest, &mut progress)
            .await
    }

    /// [`Mirrors::checkout`], but `None` if anything is at `dest` once its
    /// turn comes, since it's another's: a chat and a review that go on in
    /// one session share a path, and whichever gets here first has it.
    pub async fn checkout_free(
        &self,
        git_url: &str,
        key: &PrKey,
        head_sha: &str,
        base_sha: &str,
        dest: &Path,
        mut progress: impl FnMut(Step),
    ) -> Result<Option<Worktree>> {
        let _taken = self.take(&key.repo, &mut progress).await?;
        if dest.exists() {
            return Ok(None);
        }
        self.check_out(git_url, key, head_sha, base_sha, dest, &mut progress)
            .await
            .map(Some)
    }

    /// Checks out for [`Mirrors::checkout`], which has taken the mirror.
    async fn check_out(
        &self,
        git_url: &str,
        key: &PrKey,
        head_sha: &str,
        base_sha: &str,
        dest: &Path,
        progress: &mut impl FnMut(Step),
    ) -> Result<Worktree> {
        let mirror = self
            .fetch(git_url, key, head_sha, base_sha, progress)
            .await?;
        let merge_base = git(&mirror, &["merge-base", base_sha, head_sha])
            .await?
            .trim()
            .to_owned();

        remove_worktree(&mirror, dest).await;
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .wrap_err_with(|| format!("creating {}", parent.display()))?;
        }
        progress(Step::CheckingOut);
        let dest_arg = dest.to_string_lossy();
        let add = [
            "worktree", "add", "--detach", "--quiet", &dest_arg, head_sha,
        ];
        git_within(FETCH_LIMIT, git_command(&mirror, &add), &add)
            .await
            .wrap_err_with(|| format!("checking out {} at {head_sha}", key.url()))?;
        Ok(Worktree {
            mirror,
            path: dest.to_owned(),
            merge_base,
            head_sha: head_sha.to_owned(),
        })
    }
}

/// A lock held in this process and across processes.
type Taken = (tokio::sync::OwnedMutexGuard<()>, std::fs::File);

/// Takes the locks for `path`, telling `progress` once if it has to wait.
async fn take(path: &Path, progress: &mut impl FnMut(Step)) -> Result<Taken> {
    let lock = Arc::clone(
        LOCKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.to_owned())
            .or_default(),
    );
    let mut waited = false;
    let guard = if let Ok(guard) = Arc::clone(&lock).try_lock_owned() {
        guard
    } else {
        waited = true;
        progress(Step::Waiting);
        lock.lock_owned().await
    };
    let file = lock_file(&lock_path(path), || {
        if !waited {
            progress(Step::Waiting);
        }
    })
    .await?;
    Ok((guard, file))
}

/// Takes the locks for `path` if nothing has them.
fn try_take(path: &Path) -> Option<Taken> {
    let lock = Arc::clone(
        LOCKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.to_owned())
            .or_default(),
    );
    let guard = lock.try_lock_owned().ok()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(path))
        .ok()?;
    file.try_lock().ok()?;
    Some((guard, file))
}

/// Removes the packs that fetches into `mirror` left when they were killed,
/// which git keeps until it next cleans up. The caller has both of the
/// mirror's locks, so no fetch is writing one; git's own upkeep may be, and
/// says so with a lock, taken a moment before it starts to.
fn clear_packs(mirror: &Path) {
    clear_packs_if(mirror, |at| at.elapsed().is_ok_and(|age| age > SETTLED));
}

/// [`clear_packs`], of those whose last write `goes`.
fn clear_packs_if(mirror: &Path, goes: impl Fn(SystemTime) -> bool) {
    let upkeep = ["gc.pid", "objects/maintenance.lock"];
    if upkeep.iter().any(|lock| mirror.join(lock).exists()) {
        return;
    }
    let packs = std::fs::read_dir(mirror.join("objects/pack"));
    for entry in packs.into_iter().flatten().flatten() {
        let old = entry
            .metadata()
            .and_then(|file| file.modified())
            .is_ok_and(&goes);
        if old && entry.file_name().to_string_lossy().starts_with("tmp_") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Removes `mirror`'s entries for worktrees whose `git worktree add` was
/// killed partway. One of them can fail every git command there. The caller
/// has taken the mirror, so no add is running, and a whole entry has all of
/// these files.
pub(crate) fn clear_half_made(mirror: &Path) {
    let entries = std::fs::read_dir(mirror.join("worktrees"));
    for entry in entries.into_iter().flatten().flatten() {
        let entry = entry.path();
        let whole = ["gitdir", "commondir", "HEAD"].iter().all(|file| {
            // One that can't be read may be whole.
            match std::fs::metadata(entry.join(file)) {
                Ok(file) => file.len() > 0,
                Err(err) => err.kind() != std::io::ErrorKind::NotFound,
            }
        });
        if !whole {
            let _ = std::fs::remove_dir_all(&entry);
        }
    }
}

/// Removes `mirror`'s entry for the worktree at `path`, by hand: git refuses
/// to while part of either is missing.
fn remove_entry(mirror: &Path, path: &Path) {
    // Git writes it with links resolved, and `path` itself may be gone.
    let resolved = path
        .parent()
        .and_then(|dir| dir.canonicalize().ok())
        .zip(path.file_name())
        .map(|(dir, name)| dir.join(name).join(".git"));
    let given = path.join(".git");
    let entries = std::fs::read_dir(mirror.join("worktrees"));
    for entry in entries.into_iter().flatten().flatten() {
        let Ok(gitdir) = std::fs::read(entry.path().join("gitdir")) else {
            continue;
        };
        let gitdir = Path::new(OsStr::from_bytes(gitdir.trim_ascii_end()));
        if gitdir == given || Some(gitdir) == resolved.as_deref() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Makes the bare repository `mirror`. The caller has taken it. Every time,
/// not just when the directory is new: `init` is a no-op on a repo, and if
/// an earlier one failed, `git -C` in a non-repo directory would find and
/// fetch into an enclosing repository.
async fn init(mirror: &Path) -> Result<()> {
    clear_half_made(mirror);
    tokio::fs::create_dir_all(mirror)
        .await
        .wrap_err_with(|| format!("creating {}", mirror.display()))?;
    git(mirror, &["init", "--bare", "--quiet"]).await?;
    Ok(())
}

/// Fetches `refspecs` from `url`, whole or not at all: a small fetch would
/// otherwise be unpacked object by object, and one cut short leave a commit
/// without its files. Only one fetch of each ref may run at once. Goes on record
/// as `download`, which the caller ends, and is tried again as [`TRIES`] says.
/// `beside` is the lock of the mirror's two that the caller hasn't taken.
async fn fetch_refs(
    mirror: &Path,
    url: &str,
    refspecs: &[&str],
    beside: &Path,
    download: &mut Download,
) -> Result<(), NotFetched> {
    let args = [
        &STALLED[..],
        // Without `--quiet`, which would leave out how much is received.
        &[
            "-c",
            "fetch.unpackLimit=1",
            "fetch",
            "--progress",
            "--no-tags",
        ],
        // Two at once would write it over each other; nothing reads it.
        &["--no-write-fetch-head", url],
        refspecs,
    ]
    .concat();
    let command = || {
        for refspec in refspecs {
            // Git killed as it moved a ref leaves this, which would refuse
            // every fetch of it from then on.
            if let Some((_, to)) = refspec.split_once(':') {
                let _ = std::fs::remove_file(mirror.join(format!("{to}.lock")));
            }
        }
        let mut command = git_command(mirror, &args);
        // Its progress is read, so it has to be in English.
        command.env("LC_ALL", "C");
        command
    };
    // What a dropped attempt left is as large as what it had received, and no
    // use to the next. Another fetch into the mirror may be writing its own.
    let clear = |since: SystemTime| {
        if let Some(_beside) = try_take(beside) {
            // The clock files are dated by may be a tick behind.
            let since = since - Duration::from_secs(1);
            clear_packs_if(mirror, |at| at >= since);
        }
    };
    // Large, and kept in every future that fetches.
    Box::pin(try_fetch(TRIES, command, &args, clear, download)).await
}

/// How an attempt at a fetch ended.
enum Attempt {
    Done,
    /// It's worth another, because of this.
    Dropped(Again),
    Failed(NotFetched),
}

/// What git says once [`STALLED`] ends a fetch.
const SILENT: &str = "Operation too slow";

/// Why git didn't fetch something.
struct NotFetched {
    err: Report,
    /// What it said, the remote's words among it.
    said: String,
}

impl NotFetched {
    fn new(err: Report) -> Self {
        Self {
            err,
            said: String::new(),
        }
    }

    /// What broke off the connection, if that's why and trying again may help.
    /// Git waited long for a remote that says nothing, and whoever wants the
    /// mirror waited with it, so that isn't done over.
    fn worth_another(&self) -> Option<&'static str> {
        self.broke().filter(|_| !self.said.contains(SILENT))
    }

    /// What broke off the connection, in our own words, if that's why.
    fn broke(&self) -> Option<&'static str> {
        [
            (
                "Could not resolve host",
                "GitHub's address couldn't be looked up",
            ),
            ("Failed to connect", "GitHub couldn't be reached"),
            ("Couldn't connect", "GitHub couldn't be reached"),
            ("timed out", "the connection timed out"),
            (SILENT, "nothing came for too long"),
            ("returned error: 5", "GitHub had an error"),
            ("SSL", "the connection broke"),
            ("RPC failed", "the connection broke"),
            ("Connection reset", "the connection broke"),
            ("early EOF", "the connection broke"),
            ("hung up unexpectedly", "the connection broke"),
            ("unexpected disconnect", "the connection broke"),
        ]
        .into_iter()
        .find_map(|(said, why)| self.said.contains(said).then_some(why))
    }

    /// Why, for a page: only in our own words, since git's are the remote's in
    /// part. Those are in the log.
    fn why(&self) -> String {
        let any = |of: &[&str]| of.iter().any(|words| self.said.contains(words));
        if any(&[
            "not found",
            "could not read Username",
            "Authentication failed",
        ]) {
            "it isn't there, or your token can't see it"
        } else if any(&["not our ref", "couldn't find remote ref"]) {
            "the commit isn't there any more"
        } else {
            self.broke()
                .unwrap_or("git failed; the log of `serve` says why")
        }
        .to_owned()
    }
}

/// Runs git as `command` makes it, with `args`, until one attempt is done or
/// there have been enough. What each that wasn't left is `clear`ed, by when it
/// began.
async fn try_fetch(
    tries: Tries,
    command: impl Fn() -> std::process::Command,
    args: &[&str],
    clear: impl Fn(SystemTime),
    download: &mut Download,
) -> Result<(), NotFetched> {
    let (mut made, mut again) = (0, None);
    let mut again_until = Instant::now() + tries.limit / 2;
    loop {
        made += 1;
        download.attempt(again);
        let last = made >= tries.most;
        let began = SystemTime::now();
        let crawl = (!last).then(|| (Crawl::new(tries.enough, tries.patience), again_until));
        let attempt = attempt(command(), args, crawl, tries.limit, download).await;
        if !matches!(attempt, Attempt::Done) {
            clear(began);
        }
        let why = match attempt {
            Attempt::Done => return Ok(()),
            Attempt::Failed(failed) => {
                let over = last || Instant::now() + tries.pause >= again_until;
                let Some(why) = failed.worth_another().filter(|_| !over) else {
                    return Err(failed);
                };
                tokio::time::sleep(tries.pause).await;
                Again::Broke(why)
            }
            Attempt::Dropped(why) => why,
        };
        if why == Again::Asked {
            made = 0;
            again_until = Instant::now() + tries.limit / 2;
        }
        again = Some(why);
    }
}

/// Runs git once, telling `download` how far it gets, for as long as it doesn't
/// `crawl` before the time given with that, you don't ask for another, and the
/// `limit` isn't up.
async fn attempt(
    command: std::process::Command,
    args: &[&str],
    mut crawl: Option<(Crawl, Instant)>,
    limit: Duration,
    download: &Download,
) -> Attempt {
    let mut command = Command::from(command);
    command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            return match git_stdout(args, Err(err)) {
                Ok(_) => Attempt::Done,
                Err(err) => Attempt::Failed(NotFetched::new(err)),
            };
        }
    };
    let _group = child.id().map(KillGroup);
    let Some(mut stderr) = child.stderr.take() else {
        return Attempt::Failed(NotFetched::new(eyre!("git has no stderr")));
    };
    let mut said = Said::default();
    let (mut last, mut speed) = (Phase::default(), None);
    let mut piece = [0; 4096];
    let up = tokio::time::sleep(limit);
    let dropped = download.dropped();
    let mut look = tokio::time::interval(Duration::from_millis(500));
    let mut tick = tokio::time::interval(TICK);
    tokio::pin!(up, dropped);
    let mut note = |progress: Progress, crawl: &mut Option<(Crawl, Instant)>| {
        // The remote may still talk once it sends.
        if progress.phase == Phase::Preparing && last != Phase::Preparing {
            return;
        }
        (last, speed) = (progress.phase, progress.speed.or(speed));
        if let Some((crawl, _)) = crawl {
            crawl.note(progress, Instant::now());
        }
        download.progress(progress);
    };
    loop {
        tokio::select! {
            read = stderr.read(&mut piece) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => said.take(&piece[..n], |progress| note(progress, &mut crawl)),
            },
            () = &mut dropped => return Attempt::Dropped(Again::Asked),
            _ = tick.tick() => download.tick(),
            _ = look.tick() => {
                let now = Instant::now();
                if crawl.as_ref().is_some_and(|(crawl, until)| now < *until && crawl.is(now)) {
                    return Attempt::Dropped(Again::Slow(speed));
                }
            }
            () = &mut up => {
                let secs = limit.as_secs();
                let err = eyre!("git didn't finish within {secs}s");
                return Attempt::Failed(NotFetched::new(err));
            }
        }
    }
    said.end(&mut |progress| note(progress, &mut crawl));
    let output = child.wait().await.map(|status| Output {
        status,
        stdout: Vec::new(),
        stderr: said.rest.clone().into_bytes(),
    });
    match git_stdout(args, output) {
        Ok(_) => Attempt::Done,
        Err(err) => Attempt::Failed(NotFetched {
            err,
            said: said.rest,
        }),
    }
}

impl Worktree {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The PR's diff as GitHub shows it: from the merge base to the head.
    pub async fn diff(&self) -> Result<String> {
        git(
            &self.mirror,
            &DiffArgs::new(&self.merge_base, &self.head_sha).args(),
        )
        .await
        .wrap_err("diffing the PR")
    }

    /// Whether there's a regular file called `name` at the PR's head, or where it
    /// branched from its base.
    pub async fn has_named(&self, name: &str) -> Result<bool> {
        for commit in [&self.head_sha, &self.merge_base] {
            if !named(&self.mirror, commit, name).await?.0.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Where the PR branched from its base: the old side of its diff.
    #[must_use]
    pub fn merge_base(&self) -> &str {
        &self.merge_base
    }

    /// Where a PR whose head was `head`, on `base`, branched from it: the
    /// old side of its diff then.
    pub async fn merge_base_of(&self, base: &str, head: &str) -> Result<String> {
        Ok(git(&self.mirror, &["merge-base", base, head])
            .await
            .wrap_err_with(|| format!("finding where {head} left {base}"))?
            .trim()
            .to_owned())
    }

    /// Where `path`'s lines at `from` are at `to`.
    pub async fn line_map(&self, from: &str, to: &str, path: &str) -> Result<LineMap> {
        let diff = git(
            &self.mirror,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-renames",
                "--unified=0",
                from,
                to,
                "--",
                path,
            ],
        )
        .await
        .wrap_err_with(|| format!("diffing {path} from {from} to {to}"))?;
        Ok(LineMap::parse(&diff))
    }

    /// What changed in the PR since its head was `from_head`, on
    /// `from_base`, for a review that resumes the session of one of that
    /// head: the diff between the heads when the PR only gained commits on
    /// the same merge base, and otherwise a range-diff. `None` if the
    /// mirror no longer has both.
    pub async fn interdiff(&self, from_head: &str, from_base: &str) -> Result<Option<Interdiff>> {
        if !(has_commit(&self.mirror, from_head).await && has_commit(&self.mirror, from_base).await)
        {
            return Ok(None);
        }
        let from_merge_base = self.merge_base_of(from_base, from_head).await?;
        // A merge of the base into the PR moves its merge base, and the
        // diff between the heads would show the base's changes as the PR's.
        let ancestor = from_merge_base == self.merge_base
            && git(
                &self.mirror,
                &["merge-base", "--is-ancestor", from_head, &self.head_sha],
            )
            .await
            .is_ok();
        if ancestor {
            let diff = git(
                &self.mirror,
                &DiffArgs::new(from_head, &self.head_sha).args(),
            )
            .await
            .wrap_err("diffing the PR since its last review")?;
            return Ok(Some(Interdiff::Diff(diff)));
        }
        let range_diff = git(
            &self.mirror,
            &[
                "-c",
                "core.quotePath=false",
                "range-diff",
                "--no-color",
                &format!("{from_merge_base}..{from_head}"),
                &format!("{}..{}", self.merge_base, self.head_sha),
            ],
        )
        .await
        .wrap_err("comparing the PR's commits with those of its last review")?;
        Ok(Some(Interdiff::RangeDiff(range_diff)))
    }

    /// Removes the worktree, best effort: a later checkout at the same path
    /// clears whatever is left. Doesn't take the mirror's checkout lock.
    pub async fn remove(self) {
        remove_worktree(&self.mirror, &self.path).await;
    }
}

/// `git diff`'s arguments for a diff from `from` to `to` as a review's
/// `pr.diff` has it, and as GitHub shows one: its context, whatever
/// `diff.context` says, `a/` and `b/` prefixes and paths unquoted.
struct DiffArgs<'a> {
    from: &'a str,
    to: &'a str,
    unified: String,
}

impl<'a> DiffArgs<'a> {
    fn new(from: &'a str, to: &'a str) -> Self {
        Self {
            from,
            to,
            unified: format!("--unified={CONTEXT}"),
        }
    }

    fn args(&self) -> [&str; 10] {
        [
            "-c",
            "core.quotePath=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            &self.unified,
            "--src-prefix=a/",
            "--dst-prefix=b/",
            self.from,
            self.to,
        ]
    }
}

/// Makes `dir`, which whoever gives up on the caller removes. Not async: Tokio
/// goes on with what it was asked to do to a file when the caller is dropped,
/// so `dir` could be made again after that.
pub(crate) fn make_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).wrap_err_with(|| format!("creating {}", dir.display()))
}

/// Removes the worktree at `path`, whole or not, and `mirror`'s entry for it.
pub(crate) async fn remove_worktree(mirror: &Path, path: &Path) {
    let path_arg = path.to_string_lossy();
    // Even with nothing at `path`: git killed while adding a worktree leaves
    // its entry locked, which `prune` skips and which refuses another there.
    // Forced twice, it takes a locked one.
    let removed = git(
        mirror,
        &["worktree", "remove", "--force", "--force", &path_arg],
    )
    .await;
    if removed.is_err() {
        let _ = tokio::fs::remove_dir_all(path).await;
        remove_entry(mirror, path);
    }
    let _ = git(mirror, &["worktree", "prune"]).await;
}

/// Moves `mirror`'s worktree at `from` to `to`, in place of what's there.
pub(crate) async fn move_worktree(mirror: &Path, from: &Path, to: &Path) -> Result<()> {
    remove_worktree(mirror, to).await;
    if let Some(dir) = to.parent() {
        make_dir(dir)?;
    }
    let (from_arg, to_arg) = (from.to_string_lossy(), to.to_string_lossy());
    git(mirror, &["worktree", "move", &from_arg, &to_arg])
        .await
        .wrap_err_with(|| format!("moving {} to {}", from.display(), to.display()))?;
    Ok(())
}

/// What a head's `.claude` check reads from the mirror.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeTree {
    /// Every path a commit from the merge base to the head touches, each
    /// once: a file changed and changed back still counts, as do both
    /// sides of a rename, and a merge's own resolutions.
    pub touched: Vec<String>,
    /// The symlinks with a `.claude` component in the head's tree.
    pub links: Vec<ClaudeLink>,
}

/// Every path a commit in `merge_base..head` touches. A merge counts
/// only for what it changes beyond its parents, so merging the base in
/// brings none of the base's paths.
async fn touched(mirror: &Path, merge_base: &str, head: &str) -> Result<Vec<String>> {
    let range = format!("{merge_base}..{head}");
    let out = git_bytes(
        mirror,
        &[
            "-c",
            "core.quotePath=false",
            "log",
            "--no-renames",
            "--cc",
            "--name-only",
            "--format=",
            "-z",
            &range,
        ],
    )
    .await?;
    Ok(paths(&out))
}

/// Each path in `head`'s tree that `base`'s doesn't have, or has otherwise.
async fn differing(mirror: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let args = [
        "diff",
        "--no-renames",
        "--name-only",
        "--diff-filter=d",
        "-z",
        base,
        head,
    ];
    Ok(paths(&git_bytes(mirror, &args).await?))
}

/// The paths git listed, each once.
fn paths(out: &[u8]) -> Vec<String> {
    let mut seen = HashSet::new();
    out.split(|&b| b == 0 || b == b'\n')
        .filter(|path| !path.is_empty() && seen.insert(*path))
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

/// The merge base of `base` and `head`, `None` if they have no commit in common.
async fn merge_base(mirror: &Path, base: &str, head: &str) -> Result<Option<String>> {
    let args = ["merge-base", base, head];
    let output = Command::from(git_command(mirror, &args)).output().await;
    // Any other failure has another status.
    if output
        .as_ref()
        .is_ok_and(|out| out.status.code() == Some(1))
    {
        return Ok(None);
    }
    let stdout = git_stdout(&args, output)?;
    Ok(Some(String::from_utf8_lossy(&stdout).trim().to_owned()))
}

/// The symlinks in `head`'s tree with a `.claude` component, the directory
/// itself included, at any depth, each with where it leads in the
/// repository, following links to links. One that leads outside the
/// repository, or round in a loop, is left out: the PR can't change what
/// it leads to.
async fn claude_links(mirror: &Path, head: &str) -> Result<Vec<ClaudeLink>> {
    let tree = git_bytes(mirror, &["ls-tree", "-r", "-z", "--full-tree", head]).await?;
    // Each entry is `<mode> <type> <object>\t<path>`, NUL-terminated.
    let links: HashMap<String, String> = tree
        .split(|&b| b == 0)
        .filter_map(|entry| {
            // Lossily, as `touched` reads paths, so a link at a path
            // that isn't UTF-8 is still found.
            let entry = String::from_utf8_lossy(entry);
            let (meta, path) = entry.split_once('\t')?;
            let mut meta = meta.split(' ');
            (meta.next()? == "120000").then_some(())?;
            Some((path.to_owned(), meta.nth(1)?.to_owned()))
        })
        .collect();
    let mut found = Vec::new();
    for link in links.keys().filter(|path| is_claude_path(path)) {
        if let Some(target) = resolve(mirror, &links, link).await? {
            found.push(ClaudeLink {
                link: link.clone(),
                target,
            });
        }
    }
    found.sort_by(|a, b| a.link.cmp(&b.link));
    Ok(found)
}

/// How many links a chain may pass through before it's taken for a loop:
/// Linux's own limit, so no chain a checkout would follow is left out.
const MAX_HOPS: usize = 40;

/// Where `link` leads in the repository, given every symlink in the tree
/// (`links`, path to blob), following links to links, including ones in
/// the middle of the path; `None` if it leads outside the repository or
/// loops.
async fn resolve(
    mirror: &Path,
    links: &HashMap<String, String>,
    link: &str,
) -> Result<Option<String>> {
    let mut path = link.to_owned();
    for _ in 0..MAX_HOPS {
        // The first component of `path` that's itself a link, if any.
        let parts: Vec<&str> = path.split('/').collect();
        let hop = (1..=parts.len()).find_map(|n| {
            let prefix = parts[..n].join("/");
            links.get(&prefix).map(|blob| (prefix, n, blob))
        });
        let Some((prefix, n, blob)) = hop else {
            return Ok(Some(path));
        };
        let target = git(mirror, &["cat-file", "blob", blob])
            .await
            .wrap_err_with(|| format!("reading the link {prefix}"))?;
        let parent = prefix.rsplit_once('/').map_or("", |(dir, _)| dir);
        let Some(resolved) = join_in_repo(parent, &target) else {
            return Ok(None);
        };
        let rest = parts[n..].join("/");
        path = [resolved, rest]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("/");
    }
    Ok(None)
}

/// `target`, a link's contents, from `dir`, as a path in the repository;
/// `None` if it's absolute or climbs out of the repository.
fn join_in_repo(dir: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// Where `repo` is fetched from.
pub(crate) fn repo_url(git_url: &str, repo: &RepoName) -> String {
    format!(
        "{}/{}/{}.git",
        git_url.trim_end_matches('/'),
        repo.owner,
        repo.name
    )
}

/// Whether `mirror` has `commit` as a commit.
pub(crate) async fn has_commit(mirror: &Path, commit: &str) -> bool {
    git(mirror, &["cat-file", "-e", &format!("{commit}^{{commit}}")])
        .await
        .is_ok()
}

/// Whether `mirror` has `commit` with all its files and history, which one
/// from a fetch that was cut short may lack. What refs lead to is whole.
pub(crate) async fn has_all(mirror: &Path, commit: &str) -> bool {
    let walk = ["rev-list", "--objects", "--quiet", commit, "--not", "--all"];
    is_sha(commit) && git(mirror, &walk).await.is_ok()
}

/// Whether `commit` looks like a SHA, so it can only ever name one.
fn is_sha(commit: &str) -> bool {
    (4..=64).contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `git` in `repo`. Never prompts for credentials. In its own process
/// group, so a Ctrl-C meant for a TUI chat doesn't reach a review's
/// checkout or the dashboard's reads. Starts no file watcher, whatever your
/// config says: it's one for each worktree, and outlives it.
pub(crate) fn git_command(repo: &Path, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command
        .args(["-c", "core.fsmonitor=false", "-C"])
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .process_group(0);
    command
}

/// `git args`' stdout, as it is, if it ran and succeeded.
pub(crate) fn git_stdout(args: &[&str], output: std::io::Result<Output>) -> Result<Vec<u8>> {
    let output = output
        .wrap_err("running `git`")
        .suggestion("is `git` installed and on PATH?")?;
    if !output.status.success() {
        return Err(eyre!(
            "`git {}` exited with {}",
            args.join(" "),
            output.status
        ))
        .section(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(output.stdout)
}

/// Runs `command`, git with `args`, for at most `limit`, returning stdout.
/// When that runs out, or the caller goes away, git is killed with whatever
/// it started.
pub(crate) async fn git_within(
    limit: Duration,
    command: std::process::Command,
    args: &[&str],
) -> Result<Vec<u8>> {
    let mut command = Command::from(command);
    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return git_stdout(args, Err(err)),
    };
    let _group = child.id().map(KillGroup);
    let output = tokio::time::timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| eyre!("git didn't finish within {}s", limit.as_secs()))?;
    git_stdout(args, output)
}

/// Runs git in `repo` and waits, returning stdout as it is.
fn git_blocking(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    git_stdout(args, git_command(repo, args).output())
}

/// The regular files called `name` at `commit`, those nearest the root first: the
/// blob and size of each. Also how many symlinks are called that.
async fn named(mirror: &Path, commit: &str, name: &str) -> Result<(Vec<(String, u64)>, usize)> {
    let args = ["ls-tree", "-r", "-l", "-z", commit];
    let tree = git_within(READ_LIMIT, git_command(mirror, &args), &args).await?;
    let mut links = 0;
    // "100644 blob <sha> <size>\t<path>"
    let mut found: Vec<(usize, &[u8], String, u64)> = tree
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let tab = entry.iter().position(|byte| *byte == b'\t')?;
            let (about, path) = (&entry[..tab], &entry[tab + 1..]);
            let last = path.rsplit(|byte| *byte == b'/').next()?;
            if last != name.as_bytes() {
                return None;
            }
            let about = std::str::from_utf8(about).ok()?;
            let [mode, "blob", sha, size] = about.split_whitespace().collect::<Vec<_>>()[..] else {
                return None;
            };
            // A symlink is a blob too.
            if !mode.starts_with("100") {
                links += 1;
                return None;
            }
            let depth = path.split(|byte| *byte == b'/').count();
            Some((depth, path, sha.to_owned(), size.parse().ok()?))
        })
        .collect();
    found.sort();
    let blob = |(_, _, sha, size)| (sha, size);
    Ok((found.into_iter().map(blob).collect(), links))
}

/// [`Mirrors::files_named`] at one `commit`.
async fn files_named(mirror: &Path, commit: &str, name: &str) -> Result<Named> {
    let (found, links) = named(mirror, commit, name).await?;
    let all = found.len() + links;
    let mut left = MOST_READ;
    // Each that's read counts, whatever turns out to be in it.
    let wanted: Vec<_> = found
        .into_iter()
        .filter(|(_, size)| *size <= MOST_LARGE)
        .take(MOST_NAMED)
        .filter(|(_, size)| {
            let fits = left.checked_sub(*size);
            left = fits.unwrap_or(left);
            fits.is_some()
        })
        .map(|(sha, _)| sha)
        .collect();
    let read = blobs(mirror, &wanted).await?;
    let texts: Vec<_> = read
        .into_iter()
        .filter_map(|bytes| String::from_utf8(bytes).ok())
        .collect();
    Ok(Named {
        unread: all - texts.len(),
        texts,
    })
}

/// What's in each of `blobs`, which are few, from one `git`.
async fn blobs(mirror: &Path, blobs: &[String]) -> Result<Vec<Vec<u8>>> {
    if blobs.is_empty() {
        return Ok(Vec::new());
    }
    let args = ["cat-file", "--batch"];
    let mut asked = tempfile::tempfile().wrap_err("making a file for git")?;
    std::io::Write::write_all(&mut asked, blobs.join("\n").as_bytes())?;
    std::io::Seek::rewind(&mut asked)?;
    let mut command = git_command(mirror, &args);
    command.stdin(asked);
    let said = git_within(READ_LIMIT, command, &args).await?;
    let mut rest = &*said;
    let mut next = || {
        // "<sha> blob <size>\n<contents>\n"
        let end = rest.iter().position(|byte| *byte == b'\n')?;
        let about = std::str::from_utf8(&rest[..end]).ok()?;
        let size: usize = about.split_once(" blob ")?.1.parse().ok()?;
        let contents = rest.get(end + 1..)?.get(..size)?;
        rest = rest.get(end + 1 + size + 1..)?;
        Some(contents.to_vec())
    };
    let each = blobs
        .iter()
        .map(|sha| next().ok_or_else(|| eyre!("git didn't give {sha}")));
    each.collect()
}

/// Runs git in `repo`, returning stdout as it is.
async fn git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::from(git_command(repo, args)).output().await;
    git_stdout(args, output)
}

/// Runs git in `repo`, returning stdout, which is decoded lossily because
/// diffs can hold any bytes.
pub(crate) async fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::from(git_command(repo, args)).output().await;
    let stdout = git_stdout(args, output)?;
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::downloads::Fetch;

    const QUICK: Tries = Tries {
        most: 3,
        enough: 256 * 1024,
        patience: Duration::from_millis(300),
        pause: Duration::from_millis(1),
        limit: Duration::from_secs(60),
    };
    const CRAWLS: &str = "printf 'remote: Counting objects: 1%% (1/100)\\rReceiving objects:  1%% \
                          (1/100), 1.00 MiB | 90.00 KiB/s\\r' >&2; sleep 60";
    const BREAKS: &str =
        "printf 'Receiving objects:  1%% (1/100)\\rfatal: early EOF\\n' >&2; exit 128";
    const REFUSED: &str = "echo 'fatal: repository not found' >&2; exit 128";
    const DONE: &str =
        "printf 'Receiving objects: 100%% (9/9), 2.00 MiB | 9.00 MiB/s, done.\\n' >&2";

    /// What a fetch came to whose attempts run `scripts` in turn, the last for
    /// all that follow, with why each after the first was made.
    async fn fetched(tries: Tries, scripts: &[&str]) -> (Fetch, Vec<Again>) {
        static ROOTS: LazyLock<Mutex<usize>> = LazyLock::new(Mutex::default);
        let root = {
            let mut roots = ROOTS.lock().unwrap();
            *roots += 1;
            PathBuf::from(format!("/nowhere/{roots}"))
        };
        let downloads = Downloads::of(&root);
        let what = What::branch(&RepoName::new("chaos", "rings"));
        let mut download = downloads.begin(&what, Arc::new(|| Box::pin(async {})));
        let made = RefCell::new(0);
        let (cleared, again) = (RefCell::new(0), RefCell::new(vec![]));
        let command = || {
            let mut made = made.borrow_mut();
            again
                .borrow_mut()
                .extend(downloads.latest(&what).unwrap().again);
            let script = scripts[scripts.len().min(*made + 1) - 1];
            *made += 1;
            let mut command = std::process::Command::new("sh");
            command.args(["-c", script]).process_group(0);
            command
        };
        let clear = |_| *cleared.borrow_mut() += 1;
        let done = try_fetch(tries, command, &["fetch"], clear, &mut download).await;
        download.end(done.as_ref().map_err(NotFetched::why).copied());
        assert_eq!(
            *cleared.borrow(),
            *made.borrow() - usize::from(done.is_ok()),
            "what each attempt left is cleared"
        );
        (downloads.latest(&what).unwrap(), again.into_inner())
    }

    const SLOW: Again = Again::Slow(Some(90 * 1024));
    const BROKE: Again = Again::Broke("the connection broke");

    #[tokio::test]
    async fn a_fetch_that_crawls_or_breaks_is_made_again() {
        let (fetch, again) = fetched(QUICK, &[CRAWLS, BREAKS, DONE]).await;
        assert_eq!((fetch.ended, fetch.attempt), (Some(Ok(())), 3));
        assert_eq!(again, [SLOW, BROKE]);
        assert_eq!(fetch.progress.received, Some(2 * 1024 * 1024));

        // Slow is better than nothing.
        let crawls_home = format!("{}; {DONE}", CRAWLS.replace("sleep 60", "sleep 1"));
        let (fetch, again) = fetched(QUICK, &[CRAWLS, CRAWLS, &crawls_home]).await;
        assert_eq!((fetch.ended, fetch.attempt), (Some(Ok(())), 3));
        assert_eq!(again, [SLOW, SLOW]);
    }

    #[tokio::test]
    async fn a_fetch_isnt_made_again_for_ever_or_for_nothing() {
        let (fetch, _) = fetched(QUICK, &[BREAKS]).await;
        let why = |fetch: &Fetch| fetch.ended.clone().unwrap().unwrap_err();
        assert_eq!(
            (why(&fetch), fetch.attempt),
            ("the connection broke".into(), 3)
        );
        let (fetch, _) = fetched(QUICK, &[REFUSED]).await;
        assert!(why(&fetch).contains("can't see it"));
        assert_eq!(fetch.attempt, 1);
    }

    /// Whoever else wants the mirror waits as long.
    #[tokio::test]
    async fn a_remote_that_says_nothing_is_waited_for_only_once() {
        let silent = "echo 'fatal: Operation too slow. Less than 1000 bytes/sec' >&2; exit 128";
        let (fetch, _) = fetched(QUICK, &[silent]).await;
        let why = "nothing came for too long".to_owned();
        assert_eq!((fetch.ended, fetch.attempt), (Some(Err(why)), 1));
    }

    #[tokio::test]
    async fn attempts_arent_begun_for_ever() {
        let tries = Tries {
            most: 100,
            limit: Duration::from_secs(3),
            ..QUICK
        };
        let began = Instant::now();
        let (fetch, again) = fetched(tries, &[CRAWLS]).await;
        assert!(fetch.ended.unwrap().is_err());
        assert!(!again.is_empty() && again.len() < 10, "{again:?}");
        assert!(began.elapsed() < Duration::from_secs(10));
    }

    /// Another would begin from nothing, too late to be worth it.
    #[tokio::test]
    async fn one_that_slows_down_late_is_left_to_finish() {
        let fast = "printf 'Receiving objects:  1%% (1/100), 1.00 MiB | 90.00 MiB/s\\r' >&2; \
                    sleep 0.2; ";
        let late = format!("{}sleep 1.2; {DONE}", fast.repeat(16));
        let tries = Tries {
            limit: Duration::from_secs(6),
            ..QUICK
        };
        let (fetch, _) = fetched(tries, &[&late]).await;
        assert_eq!((fetch.ended, fetch.attempt), (Some(Ok(())), 1));
    }

    /// A link that's slow for any connection still gets there on the last.
    #[tokio::test]
    async fn the_last_attempt_has_all_the_time_one_may_take() {
        let slow = format!("sleep 2.8; {DONE}");
        let tries = Tries {
            most: 2,
            limit: Duration::from_secs(3),
            ..QUICK
        };
        let began = Instant::now();
        let (fetch, _) = fetched(tries, &[CRAWLS, &slow]).await;
        assert_eq!((fetch.ended, fetch.attempt), (Some(Ok(())), 2));
        assert!(began.elapsed() > tries.limit);
    }

    /// The remote can take long before it sends anything.
    #[tokio::test]
    async fn a_remote_that_prepares_for_long_isnt_dropped() {
        let prepares = format!("printf 'remote: Counting objects: 1\\r' >&2; sleep 1; {DONE}");
        let (fetch, _) = fetched(QUICK, &[&prepares]).await;
        assert_eq!((fetch.ended, fetch.attempt), (Some(Ok(())), 1));
    }

    #[tokio::test]
    async fn you_can_have_an_attempt_dropped() {
        let (root, what) = (
            Path::new("/nowhere/asked"),
            What::branch(&RepoName::new("chaos", "rings")),
        );
        let downloads = Downloads::of(root);
        let mut download = downloads.begin(&what, Arc::new(|| Box::pin(async {})));
        let made = RefCell::new(0);
        let command = || {
            *made.borrow_mut() += 1;
            let mut command = std::process::Command::new("sh");
            // As many as the most, and then one.
            let script = if *made.borrow() <= 4 {
                "sleep 60"
            } else {
                DONE
            };
            command.args(["-c", script]).process_group(0);
            command
        };
        let ask = async {
            for attempt in 1..=4 {
                loop {
                    let fetch = downloads.latest(&what).unwrap();
                    if fetch.attempt == attempt && downloads.retry(fetch.id, attempt) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        let fetch = try_fetch(QUICK, command, &["fetch"], |_| {}, &mut download);
        let (fetched, ()) = tokio::join!(fetch, ask);
        assert!(fetched.is_ok());
        let fetch = downloads.latest(&what).unwrap();
        assert_eq!((fetch.attempt, fetch.again), (5, Some(Again::Asked)));
    }

    /// Otherwise the one you asked for could end as it begins.
    #[tokio::test]
    async fn an_attempt_you_ask_for_has_all_the_time_there_is() {
        let (root, what) = (
            Path::new("/nowhere/anew"),
            What::branch(&RepoName::new("chaos", "rings")),
        );
        let downloads = Downloads::of(root);
        let mut download = downloads.begin(&what, Arc::new(|| Box::pin(async {})));
        let made = RefCell::new(0);
        let command = || {
            *made.borrow_mut() += 1;
            let mut command = std::process::Command::new("sh");
            let script = if *made.borrow() == 1 {
                "sleep 60".to_owned()
            } else {
                format!("sleep 2; {DONE}")
            };
            command.args(["-c", &script]).process_group(0);
            command
        };
        let tries = Tries {
            limit: Duration::from_secs(3),
            ..QUICK
        };
        let ask = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let fetch = downloads.latest(&what).unwrap();
            assert!(downloads.retry(fetch.id, fetch.attempt));
        };
        let fetch = try_fetch(tries, command, &["fetch"], |_| {}, &mut download);
        let (fetched, ()) = tokio::join!(fetch, ask);
        assert!(fetched.is_ok());
    }

    #[test]
    fn a_dropped_attempts_pack_is_cleared_and_no_older_one() {
        let dir = tempfile::TempDir::new().unwrap();
        let packs = dir.path().join("objects/pack");
        std::fs::create_dir_all(&packs).unwrap();
        let old = SystemTime::now() - Duration::from_secs(60);
        for (name, at) in [
            ("tmp_pack_a", old),
            ("tmp_pack_b", SystemTime::now()),
            ("pack-c.pack", SystemTime::now()),
        ] {
            let file = std::fs::File::create(packs.join(name)).unwrap();
            file.set_modified(at).unwrap();
        }
        clear_packs_if(dir.path(), |at| at >= old + Duration::from_secs(30));
        let mut left: Vec<_> = std::fs::read_dir(&packs)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["pack-c.pack", "tmp_pack_a"]);
    }
}
