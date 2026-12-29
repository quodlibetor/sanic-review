//! Mirrors and PR worktrees, with local bare repos standing in for GitHub.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::{Arc, Mutex};

use common::{commit, git, key, remote};
use sanic_runner::{
    downloads::{Downloads, Fetch, What},
    mirror::{Interdiff, Mirrors, Named, Step, lock_file},
    snapshot::Snapshots,
};
use tempfile::TempDir;

#[tokio::test]
async fn checks_out_the_head_and_diffs_from_the_merge_base() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    let dest = data.path().join("worktrees/1");

    let worktree = mirrors
        .checkout(&url, &key(), &remote.head, &remote.base, &dest, |_| {})
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dest.join("lib.rs")).unwrap(),
        "one\n2\nthree\n"
    );
    let diff = worktree.diff().await.unwrap();
    assert!(diff.contains("+++ b/lib.rs"), "{diff}");
    assert!(!diff.contains("unrelated.rs"), "{diff}");

    worktree.remove().await;
    assert!(!dest.exists());
    let mirror = data.path().join("mirrors/org/repo.git");
    assert_eq!(git(&mirror, &["worktree", "list"]).lines().count(), 1);
}

#[tokio::test]
async fn a_leftover_worktree_is_replaced() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    let dest = data.path().join("worktrees/1");

    // Simulate a crash: the first worktree is never removed.
    let _abandoned = mirrors
        .checkout(&url, &key(), &remote.head, &remote.base, &dest, |_| {})
        .await
        .unwrap();
    std::fs::write(dest.join("scratch"), "x").unwrap();
    mirrors
        .checkout(&url, &key(), &remote.head, &remote.base, &dest, |_| {})
        .await
        .unwrap();
    assert!(!dest.join("scratch").exists());
}

/// A chat looks whether a session's worktree is free, then waits its turn,
/// and meanwhile a review that goes on in that session takes it.
#[tokio::test]
async fn a_worktree_taken_while_a_checkout_waited_is_left_alone() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    let dest = data.path().join("worktrees/1");
    let lock = data.path().join("mirrors/org/repo.git.lock");
    let turn = Mutex::new(Some(lock_file(&lock, || ()).await.unwrap()));
    let take_it = |step| {
        assert_eq!(step, Step::Waiting);
        std::fs::create_dir_all(dest.join("theirs")).unwrap();
        turn.lock().unwrap().take();
    };
    let key = key();
    let (head, base) = (&remote.head, &remote.base);
    let late = mirrors.checkout_free(&url, &key, head, base, &dest, take_it);
    assert!(late.await.unwrap().is_none());
    assert!(dest.join("theirs").exists());

    std::fs::remove_dir_all(&dest).unwrap();
    let free = mirrors.checkout_free(&url, &key, head, base, &dest, |_| {});
    assert!(free.await.unwrap().is_some());
    assert!(dest.join("lib.rs").exists());
}

#[tokio::test]
async fn a_vanished_head_is_an_error() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    let missing = "0123456789abcdef0123456789abcdef01234567";
    let err = mirrors
        .checkout(
            &url,
            &key(),
            missing,
            &remote.base,
            &data.path().join("wt"),
            |_| {},
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is gone"), "{err:?}");
}

#[tokio::test]
async fn a_lost_worktree_can_be_removed_by_path() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    let dest = data.path().join("worktrees/1");

    // Simulate a panic: the `Worktree` is dropped without being removed.
    drop(
        mirrors
            .checkout(&url, &key(), &remote.head, &remote.base, &dest, |_| {})
            .await
            .unwrap(),
    );
    mirrors.remove_worktree(&key().repo, &dest).await;
    assert!(!dest.exists());
    let mirror = data.path().join("mirrors/org/repo.git");
    assert_eq!(git(&mirror, &["worktree", "list"]).lines().count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn mirror_file_locks_exclude_other_holders() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("org/repo.git.lock");
    let held = lock_file(&path, || ()).await.unwrap();
    // A second open of the file is what another process would do.
    let waiting = tokio::spawn({
        let path = path.clone();
        async move { lock_file(&path, || ()).await.unwrap() }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!waiting.is_finished(), "the lock was taken twice");
    drop(held);
    tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
        .await
        .expect("the lock wasn't released")
        .unwrap();
}

/// `serve` stops its runtime with a task still waiting for a lock that, say,
/// a chat's fetch holds.
#[test]
fn a_wait_for_a_lock_doesnt_keep_the_runtime_from_stopping() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("org/repo.git.lock");
    let (stopped, stops) = std::sync::mpsc::channel();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _held = runtime.block_on(lock_file(&path, || ())).unwrap();
    let (waiting, waits) = tokio::sync::oneshot::channel();
    runtime.spawn(async move { lock_file(&path, || waiting.send(()).unwrap()).await });
    runtime.block_on(waits).unwrap();
    // Long enough for a wait that blocks a thread to have started doing so.
    std::thread::sleep(std::time::Duration::from_millis(200));
    std::thread::spawn(move || {
        drop(runtime);
        stopped.send(()).unwrap();
    });
    stops
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the wait kept it");
}

#[tokio::test]
async fn files_are_read_at_a_commit_the_mirror_has() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::in_data_dir(data.path());
    let repo = key().repo;
    // Nothing's fetched yet.
    assert!(!mirrors.has_commit(&repo, &remote.head));
    assert_eq!(
        mirrors.file_at(&repo, &remote.head, "lib.rs").unwrap(),
        None
    );

    let url = remote.root.path().to_string_lossy();
    let dest = data.path().join("worktrees/1");
    let worktree = mirrors
        .checkout(&url, &key(), &remote.head, &remote.base, &dest, |_| {})
        .await
        .unwrap();
    worktree.remove().await;
    // The worktree's gone, but the mirror keeps the commits.
    assert!(mirrors.has_commit(&repo, &remote.head));
    assert_eq!(
        mirrors.file_at(&repo, &remote.head, "lib.rs").unwrap(),
        Some(b"one\n2\nthree\n".to_vec())
    );
    assert_eq!(
        mirrors.file_at(&repo, &remote.head, "absent.rs").unwrap(),
        None
    );
    // Only SHAs name commits.
    assert!(!mirrors.has_commit(&repo, "HEAD"));
    assert!(!mirrors.has_commit(&repo, "--all"));
}

#[tokio::test]
async fn a_mirror_with_both_commits_isnt_fetched_into() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    let dest = data.path().join("worktrees/1");

    let mut steps = Vec::new();
    let worktree = mirrors
        .checkout(&url, &key(), &remote.head, &remote.base, &dest, |step| {
            steps.push(step);
        })
        .await
        .unwrap();
    worktree.remove().await;
    assert_eq!(steps, [Step::Fetching, Step::CheckingOut]);

    // Nothing's there to fetch from, so this only works without a fetch.
    let nowhere = data.path().join("nowhere").to_string_lossy().into_owned();
    let mut steps = Vec::new();
    let worktree = mirrors
        .checkout(
            &nowhere,
            &key(),
            &remote.head,
            &remote.base,
            &dest,
            |step| {
                steps.push(step);
            },
        )
        .await
        .unwrap();
    assert_eq!(steps, [Step::CheckingOut]);
    let diff = worktree.diff().await.unwrap();
    assert!(diff.contains("+++ b/lib.rs"), "{diff}");
    assert!(!diff.contains("unrelated.rs"), "{diff}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_says_when_it_waits_for_the_mirror() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy().into_owned();
    // As another process would hold it.
    let other = lock_file(&data.path().join("mirrors/org/repo.git.lock"), || ())
        .await
        .unwrap();

    let steps = Arc::new(Mutex::new(Vec::new()));
    let checkout = tokio::spawn({
        let steps = steps.clone();
        let dest = data.path().join("worktrees/1");
        let head = remote.head.clone();
        let base = remote.base.clone();
        async move {
            mirrors
                .checkout(&url, &key(), &head, &base, &dest, |step| {
                    steps.lock().unwrap().push(step);
                })
                .await
                .unwrap()
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!checkout.is_finished(), "the checkout didn't wait");
    assert_eq!(*steps.lock().unwrap(), [Step::Waiting]);
    drop(other);
    tokio::time::timeout(std::time::Duration::from_secs(10), checkout)
        .await
        .expect("the checkout didn't finish")
        .unwrap();
    assert_eq!(
        *steps.lock().unwrap(),
        [Step::Waiting, Step::Fetching, Step::CheckingOut]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_says_when_it_waits_for_one_in_this_process() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let url = remote.root.path().to_string_lossy().into_owned();
    let other = lock_file(&data.path().join("mirrors/org/repo.git.lock"), || ())
        .await
        .unwrap();
    let start = |n: u32| {
        let mirrors = Mirrors::new(data.path().join("mirrors"));
        let url = url.clone();
        let dest = data.path().join(format!("worktrees/{n}"));
        let head = remote.head.clone();
        let base = remote.base.clone();
        let steps = Arc::new(Mutex::new(Vec::new()));
        let task = tokio::spawn({
            let steps = steps.clone();
            async move {
                mirrors
                    .checkout(&url, &key(), &head, &base, &dest, |step| {
                        steps.lock().unwrap().push(step);
                    })
                    .await
                    .unwrap()
            }
        });
        (task, steps)
    };

    // The first holds the in-process lock while it waits for the file lock,
    // so the second waits for the first.
    let (first, first_steps) = start(1);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(*first_steps.lock().unwrap(), [Step::Waiting]);
    let (second, second_steps) = start(2);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!second.is_finished(), "the second checkout didn't wait");
    assert_eq!(*second_steps.lock().unwrap(), [Step::Waiting]);

    drop(other);
    for task in [first, second] {
        tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .expect("a checkout didn't finish")
            .unwrap();
    }
    // Once: the file lock is free by the time the second gets to it. And
    // the first's fetch left the mirror with both commits.
    assert_eq!(
        *second_steps.lock().unwrap(),
        [Step::Waiting, Step::CheckingOut]
    );
}

#[tokio::test]
async fn an_interdiff_is_a_diff_after_new_commits_and_a_range_diff_after_a_rebase() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    let work = remote.root.path().join("work");
    let github_arg = remote.root.path().join("org/repo.git");
    let github_arg = github_arg.to_string_lossy();
    // The head reviewed first is in the mirror.
    mirrors
        .checkout(
            &url,
            &key(),
            &remote.head,
            &remote.base,
            &data.path().join("wt/1"),
            |_| {},
        )
        .await
        .unwrap()
        .remove()
        .await;

    git(&work, &["checkout", "-q", "pr"]);
    let added = common::commit(&work, "new.rs", "added\n");
    git(
        &work,
        &["push", "-q", "-f", &github_arg, "pr:refs/pull/7/head"],
    );
    let worktree = mirrors
        .checkout(
            &url,
            &key(),
            &added,
            &remote.base,
            &data.path().join("wt/2"),
            |_| {},
        )
        .await
        .unwrap();
    let Some(Interdiff::Diff(diff)) = worktree
        .interdiff(&remote.head, &remote.base)
        .await
        .unwrap()
    else {
        panic!("not a diff");
    };
    assert!(diff.contains("+++ b/new.rs"), "{diff}");
    assert!(!diff.contains("lib.rs"), "{diff}");
    worktree.remove().await;

    // Rebased onto the moved base, the PR's own change unchanged.
    git(&work, &["rebase", "-q", "main"]);
    let rebased = git(&work, &["rev-parse", "HEAD"]);
    git(
        &work,
        &["push", "-q", "-f", &github_arg, "pr:refs/pull/7/head"],
    );
    let worktree = mirrors
        .checkout(
            &url,
            &key(),
            &rebased,
            &remote.base,
            &data.path().join("wt/3"),
            |_| {},
        )
        .await
        .unwrap();
    let Some(Interdiff::RangeDiff(range)) = worktree.interdiff(&added, &remote.base).await.unwrap()
    else {
        panic!("not a range-diff");
    };
    assert_eq!(
        range.lines().filter(|l| l.contains(" = ")).count(),
        2,
        "{range}"
    );
    // Without the earlier head, there's none.
    let gone = "0123456789abcdef0123456789abcdef01234567";
    assert_eq!(worktree.interdiff(gone, &remote.base).await.unwrap(), None);
}

#[tokio::test]
async fn an_interdiff_after_merging_the_base_in_is_a_range_diff() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    let work = remote.root.path().join("work");
    let github_arg = remote.root.path().join("org/repo.git");
    let github_arg = github_arg.to_string_lossy();
    mirrors
        .checkout(
            &url,
            &key(),
            &remote.head,
            &remote.base,
            &data.path().join("wt/1"),
            |_| {},
        )
        .await
        .unwrap()
        .remove()
        .await;

    // The old head is an ancestor, but the merge base moved, so the diff
    // between the heads would be the base's.
    git(&work, &["checkout", "-q", "main"]);
    let base = common::commit(&work, "more.rs", "base again\n");
    git(&work, &["checkout", "-q", "pr"]);
    git(&work, &["merge", "-q", "--no-edit", "main"]);
    let merged = git(&work, &["rev-parse", "HEAD"]);
    git(
        &work,
        &[
            "push",
            "-q",
            "-f",
            &github_arg,
            "main",
            "pr:refs/pull/7/head",
        ],
    );
    let worktree = mirrors
        .checkout(
            &url,
            &key(),
            &merged,
            &base,
            &data.path().join("wt/2"),
            |_| {},
        )
        .await
        .unwrap();
    assert!(matches!(
        worktree
            .interdiff(&remote.head, &remote.base)
            .await
            .unwrap(),
        Some(Interdiff::RangeDiff(_))
    ));
    // The PR's own lines are where they were.
    let map = worktree
        .line_map(&remote.head, &merged, "lib.rs")
        .await
        .unwrap();
    assert_eq!(map.map(2), Some(2));
}

#[tokio::test]
async fn claude_links_lead_where_they_point_in_the_head() {
    let root = TempDir::new().unwrap();
    let github_repo = root.path().join("org/repo.git");
    std::fs::create_dir_all(&github_repo).unwrap();
    git(&github_repo, &["init", "-q", "--bare"]);
    let work = root.path().join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    let link = |at: &str, to: &str| {
        let at = work.join(at);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(to, at).unwrap();
    };
    std::fs::create_dir_all(work.join("tools/agent")).unwrap();
    std::fs::write(work.join("tools/agent/SKILL.md"), "x").unwrap();
    // The directory itself, a link at depth, a link to a link, one out of
    // the repository, and one that isn't under a `.claude`.
    link(".claude", "tools/agent");
    link("pkg/.claude/skills/s", "../../../shared");
    link("shared", "real/skills");
    link("x/.claude/abs", "/etc");
    link("x/.claude/up", "../../..");
    link("docs", "tools");
    git(&work, &["add", "."]);
    git(&work, &["commit", "-q", "-m", "links"]);
    // A fixture gap, such as an ignore rule dropping a link at `add`, must
    // fail here and not read as a detection miss below.
    let tracked = git(&work, &["ls-files"]);
    let tracked: Vec<&str> = tracked.lines().collect();
    for made in [
        ".claude",
        "pkg/.claude/skills/s",
        "shared",
        "x/.claude/abs",
        "x/.claude/up",
        "docs",
    ] {
        assert!(tracked.contains(&made), "fixture lost {made}: {tracked:?}");
    }
    let head = git(&work, &["rev-parse", "HEAD"]);
    let github_arg = github_repo.to_string_lossy();
    git(
        &work,
        &["push", "-q", &github_arg, "main", "main:refs/pull/7/head"],
    );

    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = root.path().to_string_lossy();
    let tree = mirrors
        .claude_tree(&url, &key(), &head, &head)
        .await
        .unwrap();
    let found: Vec<(&str, &str)> = tree
        .links
        .iter()
        .map(|l| (l.link.as_str(), l.target.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            (".claude", "tools/agent"),
            ("pkg/.claude/skills/s", "real/skills")
        ]
    );
}

#[tokio::test]
async fn every_path_the_prs_commits_touch_is_found_however_they_end() {
    let root = TempDir::new().unwrap();
    let github_repo = root.path().join("org/repo.git");
    std::fs::create_dir_all(&github_repo).unwrap();
    git(&github_repo, &["init", "-q", "--bare"]);
    let work = root.path().join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    commit(&work, "lib.rs", "one\n");
    git(&work, &["checkout", "-q", "-b", "pr"]);
    // Added, then reverted: the net diff is empty, but it was there.
    // Forced, past any `.claude` a global ignore file leaves out.
    let add = |path: &str, contents: &str| {
        let file = work.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, contents).unwrap();
        git(&work, &["add", "-f", path]);
        git(&work, &["commit", "-q", "-m", path]);
        git(&work, &["rev-parse", "HEAD"])
    };
    add(".claude/agents/a.md", "run things");
    git(&work, &["rm", "-q", "-r", ".claude"]);
    git(&work, &["commit", "-q", "-m", "revert"]);
    commit(&work, "lib.rs", "two\n");
    // The base moves on, touching its own `.claude`, and is merged in.
    git(&work, &["checkout", "-q", "main"]);
    let base = add("other/.claude/z.md", "the base's own");
    git(&work, &["checkout", "-q", "pr"]);
    git(&work, &["merge", "-q", "--no-edit", "main"]);
    let head = git(&work, &["rev-parse", "HEAD"]);
    let github_arg = github_repo.to_string_lossy();
    git(
        &work,
        &["push", "-q", &github_arg, "main", "pr:refs/pull/7/head"],
    );

    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = root.path().to_string_lossy();
    let mut touched = mirrors
        .claude_tree(&url, &key(), &head, &base)
        .await
        .unwrap()
        .touched;
    touched.sort();
    assert_eq!(touched, [".claude/agents/a.md", "lib.rs"]);
}

#[tokio::test]
async fn with_no_commit_in_common_its_what_the_heads_checkout_has_otherwise() {
    let root = TempDir::new().unwrap();
    let github_repo = root.path().join("org/repo.git");
    std::fs::create_dir_all(&github_repo).unwrap();
    git(&github_repo, &["init", "-q", "--bare"]);
    let work = root.path().join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    for name in ["same", "changed", "only-in-base"] {
        commit(&work, name, "base\n");
    }
    let base = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["checkout", "-q", "--orphan", "pr"]);
    git(&work, &["rm", "-q", "--cached", "only-in-base"]);
    // In its history, and not in its checkout.
    commit(&work, "undone", "x\n");
    git(&work, &["rm", "-q", "undone"]);
    commit(&work, "changed", "head\n");
    commit(&work, "added", "head\n");
    let head = git(&work, &["rev-parse", "HEAD"]);
    let github_arg = github_repo.to_string_lossy();
    git(
        &work,
        &["push", "-q", &github_arg, "main", "pr:refs/pull/7/head"],
    );

    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = root.path().to_string_lossy();
    let tree = mirrors.claude_tree(&url, &key(), &head, &base).await;
    assert_eq!(tree.unwrap().touched, ["added", "changed"]);
    // Any other failure is one.
    let gone = "0".repeat(40);
    assert!(
        mirrors
            .claude_tree(&url, &key(), &head, &gone)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_prs_diff_is_read_from_the_mirror_as_a_checkout_diffs_it() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::in_data_dir(data.path());
    let repo = key().repo;
    // Nothing's fetched yet, and reading never fetches.
    assert_eq!(
        mirrors.pr_diff(&repo, &remote.base, &remote.head).unwrap(),
        None
    );

    let url = remote.root.path().to_string_lossy();
    mirrors
        .fetch_pr(&url, &key(), &remote.head, &remote.base)
        .await
        .unwrap();
    let read = mirrors
        .pr_diff(&repo, &remote.base, &remote.head)
        .unwrap()
        .unwrap();

    let dest = data.path().join("worktrees/1");
    let worktree = mirrors
        .checkout(&url, &key(), &remote.head, &remote.base, &dest, |_| {})
        .await
        .unwrap();
    assert_eq!(read, worktree.diff().await.unwrap());
    assert!(read.contains("+++ b/lib.rs"), "{read}");
    assert!(!read.contains("unrelated.rs"), "{read}");
    worktree.remove().await;
}

/// Waits for the latest fetch of `what` to be over.
async fn fetched(downloads: &Downloads, what: &What) -> Fetch {
    let over = async {
        loop {
            if let Some(fetch) = downloads.latest(what)
                && fetch.ended.is_some()
            {
                return fetch;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };
    let limit = std::time::Duration::from_secs(30);
    tokio::time::timeout(limit, over).await.unwrap()
}

#[tokio::test]
async fn a_download_goes_on_record_and_a_failed_one_can_be_started_over() {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let git_url = remote.root.path().to_string_lossy();
    let mirrors = Mirrors::in_data_dir(data.path());
    let downloads = Downloads::in_data_dir(data.path());
    let (repo, pull) = (What::branch(&key().repo), What::pull(&key().repo, 7));
    let checkout = |dest: &str| {
        let (mirrors, key) = (&mirrors, key());
        let (git_url, dest) = (&git_url, data.path().join(dest));
        let (head, base) = (&remote.head, &remote.base);
        async move {
            mirrors
                .checkout(git_url, &key, head, base, &dest, |_| {})
                .await
        }
    };
    checkout("one").await.unwrap().remove().await;
    let done = fetched(&downloads, &pull).await;
    assert_eq!(
        (done.ended, done.attempt, done.can_retry),
        (Some(Ok(())), 1, false)
    );
    // Git's own, so it does say how far it gets.
    assert!(done.progress.received.is_some(), "{:?}", done.progress);
    checkout("two").await.unwrap().remove().await;
    let still = downloads.latest(&pull).unwrap();
    assert_eq!(still.id, done.id, "the mirror had both commits");

    let github = remote.root.path().join("org/repo.git");
    let away = remote.root.path().join("org/away.git");
    std::fs::rename(&github, &away).unwrap();
    let new = commit(&remote.root.path().join("work"), "new.rs", "new\n");
    let snapshots = Snapshots::in_data_dir(data.path());
    let got = snapshots.get(&git_url, &key().repo, &new).await;
    assert!(got.is_err());
    let failed = fetched(&downloads, &repo).await;
    let why = failed.ended.clone().unwrap().unwrap_err();
    assert!(!why.contains(&*git_url), "{why}");
    assert!(failed.can_retry);

    std::fs::rename(&away, &github).unwrap();
    let work = remote.root.path().join("work");
    git(&work, &["push", "-q", &github.to_string_lossy(), "main"]);
    assert!(downloads.retry(failed.id, failed.attempt));
    assert!(!downloads.retry(failed.id, failed.attempt), "clicked twice");
    let limit = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while downloads.latest(&repo).unwrap().id == failed.id {
        assert!(tokio::time::Instant::now() < limit);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(fetched(&downloads, &repo).await.ended, Some(Ok(())));
    assert!(mirrors.has_commit(&key().repo, &new));
}

#[tokio::test]
async fn files_of_a_name_are_read_at_the_head_and_where_it_left_the_base() {
    let remote = remote();
    let work = remote.root.path().join("work");
    let github = remote.root.path().join("org/repo.git");
    let lock = |dir: &str, contents: &str| {
        std::fs::create_dir_all(work.join(dir)).unwrap();
        commit(&work, &format!("{dir}/Cargo.lock"), contents)
    };
    git(&work, &["checkout", "-q", "pr"]);
    git(&work, &["reset", "-q", "--hard", "main"]);
    let left = lock("tools", "was");
    lock("tools", "is");
    lock(".", "root");
    // That isn't its name, and a symlink isn't followed.
    std::fs::write(work.join("NotCargo.lock"), "no").unwrap();
    std::fs::create_dir_all(work.join("link")).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", work.join("link/Cargo.lock")).unwrap();
    std::fs::create_dir_all(work.join("bytes")).unwrap();
    std::fs::write(work.join("bytes/Cargo.lock"), b"\xff").unwrap();
    let large = "#".repeat(4 * 1024 * 1024 + 1);
    let head = lock("large", &large);
    git(&work, &["checkout", "-q", "-B", "main", &left]);
    let base = lock("tools", "the base moved on");
    let to = github.to_string_lossy();
    let refs = ["push", "-qf", &to, "main", "pr:refs/pull/7/head"];
    git(&work, &refs);

    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    mirrors.fetch_pr(&url, &key(), &head, &base).await.unwrap();
    let repo = key().repo;
    let named = |name| mirrors.files_named(&repo, &head, &base, name);
    let found = named("Cargo.lock").await.unwrap();
    let text = |texts: &[&str], unread| Named {
        texts: texts.iter().map(ToString::to_string).collect(),
        unread,
    };
    // The symlink, the one that isn't text and the large one.
    assert_eq!(found, [text(&["root", "is"], 3), text(&["was"], 0)]);
    assert_eq!(
        named("Cargo.toml").await.unwrap(),
        [Named::default(), Named::default()]
    );
    let not = mirrors.files_named(&repo, "--help", &base, "x").await;
    assert!(not.is_err());
}

/// A PR can put any number of them there, and each costs a read.
#[tokio::test]
async fn files_of_a_name_that_arent_text_count_too() {
    let remote = remote();
    let work = remote.root.path().join("work");
    git(&work, &["checkout", "-q", "pr"]);
    for n in 0..40 {
        std::fs::create_dir_all(work.join(format!("{n}"))).unwrap();
        std::fs::write(work.join(format!("{n}/Cargo.lock")), [0xff, n]).unwrap();
    }
    std::fs::create_dir_all(work.join("further/down")).unwrap();
    let head = commit(&work, "further/down/Cargo.lock", "text");
    let to = remote.root.path().join("org/repo.git");
    let to = to.to_string_lossy();
    git(&work, &["push", "-qf", &to, "pr:refs/pull/7/head"]);
    let data = TempDir::new().unwrap();
    let mirrors = Mirrors::new(data.path().join("mirrors"));
    let url = remote.root.path().to_string_lossy();
    let base = &remote.base;
    mirrors.fetch_pr(&url, &key(), &head, base).await.unwrap();
    let repo = key().repo;
    let found = mirrors.files_named(&repo, &head, base, "Cargo.lock");
    let [at_head, _] = found.await.unwrap();
    let none = Named {
        texts: vec![],
        unread: 41,
    };
    assert_eq!(at_head, none);
}
