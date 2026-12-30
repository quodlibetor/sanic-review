//! What agents ask for, checked out from a local git remote.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{
    path::Path,
    pin::Pin,
    task::{Context, Waker},
};

use common::{commit, git};
use sanic_core::repo::RepoName;
use sanic_runner::{
    extra::{Extras, Owner},
    snapshot::Snapshots,
};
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
    assert!(extras.prepare(Owner::Run(1)).await.unwrap().is_dir());
    extras.fetch(&url, &repo, &sha).await.unwrap();
    for owner in [Owner::Run(1), Owner::Chat(1)] {
        let path = extras.check_out(owner, &repo, &sha).await.unwrap();
        assert_eq!(path, extras.path(owner, &repo, &sha));
        assert_eq!(
            std::fs::read_to_string(path.join("lib.rs")).unwrap(),
            "one\n"
        );
    }
    // Neither a link nor the shared snapshot, which it can coexist with.
    let snapshots = Snapshots::in_data_dir(&data);
    let shared = snapshots.get(&url, &repo, &sha).await.unwrap();
    assert!(!extras.path(Owner::Run(1), &repo, &sha).is_symlink());

    // What a checkout that was killed left goes too, its entry included.
    std::fs::remove_file(extras.path(Owner::Run(1), &repo, &sha).join(".git")).unwrap();
    extras.remove(Owner::Run(1)).await;
    assert_eq!(extras.owners(), [Owner::Chat(1)]);
    assert!(shared.path().join("lib.rs").is_file());
    let mirror = data.join("mirrors/quodlibetor/tornado.git");
    let entries = git(&mirror, &["worktree", "list"]);
    assert!(!entries.contains("extra/1/"), "{entries}");
    assert!(entries.contains("runs/1/chat/"), "{entries}");

    assert!(
        extras
            .prepare(Owner::Chat(1))
            .await
            .unwrap()
            .read_dir()
            .unwrap()
            .next()
            .is_none()
    );
    extras.check_out(Owner::Chat(1), &repo, &sha).await.unwrap();
    extras.remove(Owner::Run(7)).await;
}

/// One is made out of its agent's sight, so one that isn't finished was never
/// where that could read it.
#[tokio::test]
async fn a_checkout_that_isnt_finished_leaves_nothing() {
    let dir = TempDir::new().unwrap();
    let (url, sha) = remote(dir.path());
    let repo = RepoName::new("quodlibetor", "tornado");
    let data = dir.path().join("data");
    let extras = Extras::in_data_dir(&data);
    let owner = Owner::Run(1);
    let own = extras.prepare(owner).await.unwrap();
    extras.fetch(&url, &repo, &sha).await.unwrap();
    let mirror = data.join("mirrors/quodlibetor/tornado.git");
    let entries = || git(&mirror, &["worktree", "list"]).lines().count();
    let making = data.join("extra/.making/1/quodlibetor/tornado").join(&sha);

    // It can't be moved into place.
    std::fs::write(own.join("quodlibetor"), "").unwrap();
    assert!(extras.check_out(owner, &repo, &sha).await.is_err());
    assert!(!making.exists());
    assert_eq!(entries(), 1);
    std::fs::remove_file(own.join("quodlibetor")).unwrap();

    // It was killed before that.
    let killed = || {
        let making = making.to_str().unwrap();
        git(
            &mirror,
            &["worktree", "add", "-q", "--detach", making, &sha],
        );
        std::fs::remove_file(format!("{making}/lib.rs")).unwrap();
    };
    killed();
    let path = extras.check_out(owner, &repo, &sha).await.unwrap();
    assert!(path.join("lib.rs").is_file());
    assert!(!making.exists());
    assert_eq!(git(&path, &["rev-parse", "HEAD"]).trim(), sha);
    killed();
    assert_eq!(extras.owners(), [owner]);
    extras.remove(owner).await;
    assert!(!making.exists() && !own.exists());
    assert_eq!(entries(), 1);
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
    extras.check_out(Owner::Run(1), &repo, &sha).await.unwrap();
    assert!(!entry.exists());
}

#[tokio::test]
async fn only_a_plain_name_and_a_full_commit_are_checked_out() {
    let dir = TempDir::new().unwrap();
    let (url, sha) = remote(dir.path());
    let extras = Extras::in_data_dir(&dir.path().join("data"));
    let up = RepoName::new("..", "tornado");
    assert!(extras.fetch(&url, &up, &sha).await.is_err());
    assert!(extras.check_out(Owner::Run(1), &up, &sha).await.is_err());
    let repo = RepoName::new("quodlibetor", "tornado");
    for commit in ["HEAD", "--upload-pack=x", &sha[..8]] {
        assert!(extras.fetch(&url, &repo, commit).await.is_err());
        assert!(
            extras
                .check_out(Owner::Run(1), &repo, commit)
                .await
                .is_err()
        );
    }
}

/// A user's config can have git start a daemon for each worktree it looks
/// through, which outlives the worktree. Here a hook stands in for it, which
/// git asks in the same places.
#[tokio::test]
async fn no_file_watcher_is_started_for_a_mirrors_worktrees() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let (url, sha) = remote(dir.path());
    let repo = RepoName::new("quodlibetor", "tornado");
    let data = dir.path().join("data");
    let extras = Extras::in_data_dir(&data);
    extras.fetch(&url, &repo, &sha).await.unwrap();
    let asked = dir.path().join("asked");
    let hook = dir.path().join("watcher");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", asked.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mirror = data.join("mirrors/quodlibetor/tornado.git");
    git(
        &mirror,
        &["config", "core.fsmonitor", hook.to_str().unwrap()],
    );

    let owner = Owner::Run(1);
    let path = extras.check_out(owner, &repo, &sha).await.unwrap();
    let snapshots = Snapshots::in_data_dir(&data);
    let snapshot = snapshots.get(&url, &repo, &sha).await.unwrap();
    drop(snapshot);
    extras.remove(owner).await;
    assert!(!path.exists());
    assert!(!asked.exists());

    // The hook is one that git would have asked.
    let path = extras.check_out(owner, &repo, &sha).await.unwrap();
    git(&path, &["status"]);
    assert!(asked.exists());
}

/// Polls `future`; whether it finished.
fn poll_once(future: Pin<&mut impl Future>) -> bool {
    future
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_ready()
}

/// Giving up on it at any point leaves nothing still to be made: whoever does
/// that removes what's there next, and nothing may come after.
#[test]
fn a_directory_given_up_on_isnt_made_later() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let owner = Owner::Chat(1);
    for polls in 1.. {
        let dir = TempDir::new().unwrap();
        let extras = Extras::in_data_dir(dir.path());
        let there = || extras.dir(owner).exists();
        let finished = runtime.block_on(async {
            let mut prepare = Some(Box::pin(extras.prepare(owner)));
            let mut finished = false;
            for poll in 1..=polls {
                // What this poll starts waits for this, so none gets further
                // than that.
                let (go, gone) = std::sync::mpsc::channel::<()>();
                let busy = tokio::task::spawn_blocking(move || gone.recv());
                finished = prepare
                    .as_mut()
                    .is_some_and(|prepare| poll_once(prepare.as_mut()));
                if poll == polls {
                    prepare = None;
                }
                let before = there();
                drop(go);
                let _ = busy.await.unwrap();
                // Whatever the poll started is done.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                if poll == polls {
                    assert_eq!(there(), before, "given up on after {polls} polls");
                }
            }
            finished
        });
        if finished {
            assert!(there());
            break;
        }
    }
}
