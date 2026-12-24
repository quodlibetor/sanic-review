//! What agents ask for, checked out from a local git remote.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::Path;

use common::{commit, git};
use sanic_core::repo::RepoName;
use sanic_runner::{extra::Extras, snapshot::Snapshots};
use tempfile::TempDir;

/// `quodlibetor/tornado` under `dir`, with one commit; its git URL's base and
/// that commit.
fn remote(dir: &Path) -> (String, String) {
    let bare = dir.join("github/quodlibetor/tornado.git");
    let work = dir.join("work");
    for dir in [&bare, &work] {
        std::fs::create_dir_all(dir).unwrap();
    }
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    git(&work, &["init", "-q", "-b", "main"]);
    let sha = commit(&work, "lib.rs", "one\n");
    git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);
    (dir.join("github").display().to_string(), sha)
}

#[tokio::test]
async fn a_runs_checkouts_are_its_own_and_go_together() {
    let dir = TempDir::new().unwrap();
    let (url, sha) = remote(dir.path());
    let repo = RepoName::new("quodlibetor", "tornado");
    let data = dir.path().join("data");
    let extras = Extras::in_data_dir(&data);
    assert!(extras.prepare(1).await.unwrap().is_dir());
    extras.fetch(&url, &repo, &sha).await.unwrap();
    for run in [1, 2] {
        let path = extras.check_out(run, &repo, &sha).await.unwrap();
        assert_eq!(path, extras.path(run, &repo, &sha));
        assert_eq!(
            std::fs::read_to_string(path.join("lib.rs")).unwrap(),
            "one\n"
        );
    }
    // Neither a link nor the shared snapshot, which it can coexist with.
    let snapshots = Snapshots::in_data_dir(&data);
    let shared = snapshots.get(&url, &repo, &sha).await.unwrap();
    assert!(!extras.path(1, &repo, &sha).is_symlink());

    // What a checkout that was killed left goes too, its entry included.
    std::fs::remove_file(extras.path(1, &repo, &sha).join(".git")).unwrap();
    extras.remove(1).await;
    assert_eq!(extras.runs(), [2]);
    assert!(shared.path().join("lib.rs").is_file());
    let mirror = data.join("mirrors/quodlibetor/tornado.git");
    let entries = git(&mirror, &["worktree", "list"]);
    assert!(!entries.contains("extra/1/"), "{entries}");
    assert!(entries.contains("extra/2/"), "{entries}");

    assert!(
        extras
            .prepare(2)
            .await
            .unwrap()
            .read_dir()
            .unwrap()
            .next()
            .is_none()
    );
    extras.check_out(2, &repo, &sha).await.unwrap();
    extras.remove(7).await;
}

/// Another checkout that's killed after this one's fetch leaves an entry that
/// fails every `git worktree` command in the mirror.
#[tokio::test]
async fn an_entry_left_since_the_fetch_doesnt_fail_the_checkout() {
    let dir = TempDir::new().unwrap();
    let (url, sha) = remote(dir.path());
    let repo = RepoName::new("quodlibetor", "tornado");
    let data = dir.path().join("data");
    let extras = Extras::in_data_dir(&data);
    extras.fetch(&url, &repo, &sha).await.unwrap();
    let entry = data.join("mirrors/quodlibetor/tornado.git/worktrees/half");
    std::fs::create_dir_all(&entry).unwrap();
    // Git locks it first, so it's never pruned.
    let other = dir.path().join("other/.git");
    for (file, text) in [
        ("locked", "initializing"),
        ("gitdir", other.to_str().unwrap()),
        ("commondir", ""),
    ] {
        std::fs::write(entry.join(file), text).unwrap();
    }
    extras.check_out(1, &repo, &sha).await.unwrap();
    assert!(!entry.exists());
}

#[tokio::test]
async fn only_a_plain_name_and_a_full_commit_are_checked_out() {
    let dir = TempDir::new().unwrap();
    let (url, sha) = remote(dir.path());
    let extras = Extras::in_data_dir(&dir.path().join("data"));
    let up = RepoName::new("..", "tornado");
    assert!(extras.fetch(&url, &up, &sha).await.is_err());
    assert!(extras.check_out(1, &up, &sha).await.is_err());
    let repo = RepoName::new("quodlibetor", "tornado");
    for commit in ["HEAD", "--upload-pack=x", &sha[..8]] {
        assert!(extras.fetch(&url, &repo, commit).await.is_err());
        assert!(extras.check_out(1, &repo, commit).await.is_err());
    }
}
