//! Snapshots of default branches, against a local git remote.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use common::{commit, git};
use sanic_core::{pr::PrKey, repo::RepoName};
use sanic_runner::{mirror::Mirrors, snapshot::Snapshots};
use tempfile::TempDir;

struct World {
    dir: TempDir,
    snapshots: Snapshots,
}

impl World {
    /// `quodlibetor/tornado` with one commit on its default branch, `trunk`.
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let bare = dir.path().join("github/quodlibetor/tornado.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "trunk"]);
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git(&work, &["init", "-q", "-b", "trunk"]);
        let world = Self {
            snapshots: Snapshots::in_data_dir(&dir.path().join("data")),
            dir,
        };
        world.push("one\n");
        world
    }

    fn git_url(&self) -> String {
        self.dir.path().join("github").display().to_string()
    }

    /// Moves the default branch on; its new commit.
    fn push(&self, contents: &str) -> String {
        let work = self.dir.path().join("work");
        let sha = commit(&work, "lib.rs", contents);
        let bare = self.dir.path().join("github/quodlibetor/tornado.git");
        git(&work, &["push", "-q", bare.to_str().unwrap(), "trunk"]);
        sha
    }

    async fn head(&self) -> (String, String) {
        self.snapshots
            .default_branch(&self.git_url(), &repo())
            .await
            .unwrap()
    }
}

fn repo() -> RepoName {
    RepoName::new("quodlibetor", "tornado")
}

fn lib(path: &Path) -> String {
    std::fs::read_to_string(path.join("lib.rs")).unwrap()
}

#[tokio::test]
async fn a_moved_branch_gets_a_new_directory_and_leaves_the_old_as_it_was() {
    let w = World::new();
    let url = w.git_url();
    let (branch, first) = w.head().await;
    assert_eq!(branch, "trunk");
    let old = w.snapshots.get(&url, &repo(), &first).await.unwrap();
    assert_eq!(lib(old.path()), "one\n");
    // Asked for again, it's the same one.
    let again = w.snapshots.get(&url, &repo(), &first).await.unwrap();
    assert_eq!(again.path(), old.path());
    drop(again);

    let second = w.push("two\n");
    assert_eq!(w.head().await.1, second);
    let new = w.snapshots.get(&url, &repo(), &second).await.unwrap();
    assert_ne!(new.path(), old.path());
    assert_eq!(
        (lib(new.path()), lib(old.path())),
        ("two\n".into(), "one\n".into())
    );

    // Held, the old one outlives a sweep; let go, it doesn't.
    let keep = |commit: &str| commit == second;
    w.snapshots.sweep(&repo(), keep).await.unwrap();
    assert_eq!(lib(old.path()), "one\n");
    let path = old.path().to_owned();
    drop(old);
    w.snapshots.sweep(&repo(), keep).await.unwrap();
    assert!(!path.exists());
    assert_eq!(lib(new.path()), "two\n");
    assert_eq!(w.snapshots.repos(), [repo()]);

    // The mirror still has it, so it's made again without the remote.
    let back = w.snapshots.get("/nowhere", &repo(), &first).await.unwrap();
    assert_eq!(lib(back.path()), "one\n");
}

#[tokio::test]
async fn a_snapshot_cut_short_is_made_again() {
    let w = World::new();
    let (_, sha) = w.head().await;
    let path: PathBuf = w.snapshots.path(&repo(), &sha);
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("half"), "").unwrap();
    let whole = w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap();
    assert_eq!(lib(whole.path()), "one\n");
    assert!(!path.join("half").exists());

    // One nothing asks for again is swept.
    let other = w.snapshots.path(&repo(), &"b".repeat(40));
    std::fs::create_dir_all(&other).unwrap();
    w.snapshots.sweep(&repo(), |_| false).await.unwrap();
    assert!(!other.exists());
    assert!(path.exists(), "it's held");
}

/// Git killed while it adds a worktree leaves the mirror's entry locked,
/// with or without the directory.
#[tokio::test]
async fn an_add_that_was_killed_doesnt_block_its_commit() {
    let w = World::new();
    let (_, sha) = w.head().await;
    drop(w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap());
    let path = w.snapshots.path(&repo(), &sha);
    let mirror = w.dir.path().join("data/mirrors/quodlibetor/tornado.git");
    for with_dir in [true, false] {
        let lock = path.with_file_name(format!("{sha}.lock"));
        std::fs::remove_file(lock).unwrap();
        let dest = path.to_str().unwrap();
        git(
            &mirror,
            &["worktree", "lock", "--reason", "initializing", dest],
        );
        if !with_dir {
            std::fs::remove_dir_all(&path).unwrap();
        }
        let whole = w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap();
        assert_eq!(lib(whole.path()), "one\n");
    }
}

/// What git had yet to write of a worktree, and leaving it out of the entry
/// and the directory.
type Cut = (&'static str, fn(&Path, &Path));

/// Git killed earlier than that leaves an entry without some of its files. An
/// empty `commondir` fails every command in the mirror.
#[tokio::test]
async fn an_entry_that_was_never_finished_is_cleared() {
    let w = World::new();
    let (_, sha) = w.head().await;
    let live = w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap();
    let mirror = w.dir.path().join("data/mirrors/quodlibetor/tornado.git");
    let entries = mirror.join("worktrees");
    let cut_short: [Cut; 4] = [
        ("HEAD", |entry, _| {
            std::fs::remove_file(entry.join("HEAD")).unwrap();
        }),
        (".git", |_, path| {
            std::fs::remove_file(path.join(".git")).unwrap();
        }),
        ("commondir", |entry, _| {
            std::fs::write(entry.join("commondir"), "").unwrap();
        }),
        ("gitdir", |entry, _| {
            std::fs::remove_file(entry.join("gitdir")).unwrap();
            std::fs::write(entry.join("commondir"), "").unwrap();
        }),
    ];
    for (missing, cut) in cut_short {
        let sha = w.push(&format!("without {missing}\n"));
        drop(w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap());
        let path = w.snapshots.path(&repo(), &sha);
        std::fs::remove_file(path.with_file_name(format!("{sha}.lock"))).unwrap();
        let entry = entries.join(&sha);
        std::fs::write(entry.join("locked"), "initializing").unwrap();
        cut(&entry, &path);
        let whole = w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap();
        assert_eq!(lib(whole.path()), format!("without {missing}\n"));
        // Another commit's isn't held up by it either.
        std::fs::write(entries.join(&sha).join("commondir"), "").unwrap();
        let next = w.push(&format!("after {missing}\n"));
        w.snapshots.get(&w.git_url(), &repo(), &next).await.unwrap();
    }
    let listed = git(&mirror, &["worktree", "list"]);
    assert!(listed.contains(live.path().to_str().unwrap()), "{listed}");
    assert_eq!(git(live.path(), &["rev-parse", "HEAD"]), sha);
}

/// A checkout beside a fetch is halfway through making its entry when git
/// goes through them, which fails the fetch.
#[tokio::test]
async fn a_fetch_that_met_a_half_made_entry_is_made_again() {
    let w = World::new();
    let (_, sha) = w.head().await;
    w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap();
    let mirror = w.dir.path().join("data/mirrors/quodlibetor/tornado.git");
    git(&mirror, &["config", "protocol.ext.allow", "always"]);
    let script = w.dir.path().join("serve.sh");
    let entry = mirror.join("worktrees/half");
    let text = format!(
        "#!/bin/sh\nif mkdir {0}; then : > {0}/commondir; echo x > {0}/gitdir; fi\n\
         exec git upload-pack \"$1\"\n",
        entry.display()
    );
    std::fs::write(&script, text).unwrap();
    let next = w.push("two\n");
    let remote = format!("ext::sh {} {}", script.display(), w.git_url());
    let whole = w.snapshots.get(&remote, &repo(), &next).await.unwrap();
    assert_eq!(lib(whole.path()), "two\n");
}

#[tokio::test]
async fn what_a_killed_fetch_left_is_removed_and_a_live_ones_pack_isnt() {
    let w = World::new();
    let (_, sha) = w.head().await;
    w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap();
    let mirror = w.dir.path().join("data/mirrors/quodlibetor/tornado.git");
    let pack = |name: &str, age: Duration| {
        let path = mirror.join("objects/pack").join(name);
        let file = std::fs::File::create(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
        path
    };
    let hours = Duration::from_hours(2);
    let [old, new] = [
        pack("tmp_pack_old", hours),
        pack("tmp_pack_new", Duration::ZERO),
    ];

    // While a branch is being fetched, it may be that fetch's.
    let remote = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hangs = format!("git://{}", remote.local_addr().unwrap());
    let next = w.push("two\n");
    let snapshots = Snapshots::in_data_dir(&w.dir.path().join("data"));
    let commit = next.clone();
    let hung = tokio::spawn(async move { snapshots.get(&hangs, &repo(), &commit).await });
    let accept = tokio::task::spawn_blocking(move || remote.accept().unwrap());
    let _connected = accept.await.unwrap();
    // The hung one cleared what was there before it.
    assert!(!old.exists() && new.exists());
    let its = pack("tmp_pack_its", hours);
    let bare = w.dir.path().join("github/quodlibetor/tornado.git");
    let head = commit_on_a_pr(&w.dir.path().join("work"), &bare);
    let key = PrKey {
        repo: repo(),
        number: 7,
    };
    let mirrors = Mirrors::in_data_dir(&w.dir.path().join("data"));
    mirrors
        .fetch_pr(&w.git_url(), &key, &head, &sha)
        .await
        .unwrap();
    assert!(its.exists());
    hung.abort();
    assert!(hung.await.unwrap_err().is_cancelled());

    // Git's own upkeep may be writing one too.
    let gc = mirror.join("gc.pid");
    std::fs::write(&gc, "1 host").unwrap();
    git(&w.dir.path().join("work"), &["checkout", "-q", "trunk"]);
    let third = w.push("three\n");
    w.snapshots
        .get(&w.git_url(), &repo(), &third)
        .await
        .unwrap();
    assert!(its.exists());
    std::fs::remove_file(gc).unwrap();
    let fourth = w.push("four\n");
    w.snapshots
        .get(&w.git_url(), &repo(), &fourth)
        .await
        .unwrap();
    assert!(!its.exists());
}

#[tokio::test]
async fn a_moved_branch_is_fetched_from_where_it_was() {
    let w = World::new();
    let mirror = w.dir.path().join("data/mirrors/quodlibetor/tornado.git");
    let objects = || {
        let counts = git(&mirror, &["count-objects", "-v"]);
        let count = |name: &str| -> usize {
            let line = counts.lines().find_map(|line| line.strip_prefix(name));
            line.unwrap().trim().parse().unwrap()
        };
        count("in-pack:")
    };
    for i in 0..5 {
        w.push(&format!("{i}\n"));
    }
    let (_, first) = w.head().await;
    w.snapshots
        .get(&w.git_url(), &repo(), &first)
        .await
        .unwrap();
    let before = objects();
    let second = w.push("last\n");
    w.snapshots
        .get(&w.git_url(), &repo(), &second)
        .await
        .unwrap();
    // The commit, its tree and its file, in a pack: unpacked, a fetch cut
    // short could leave some of them.
    assert_eq!(objects() - before, 3);
}

#[tokio::test]
async fn a_commit_a_cut_short_fetch_left_without_its_files_is_fetched_again() {
    let w = World::new();
    let (_, sha) = w.head().await;
    let mirror = w.dir.path().join("data/mirrors/quodlibetor/tornado.git");
    std::fs::create_dir_all(&mirror).unwrap();
    git(&mirror, &["init", "-q", "--bare"]);
    let object = format!("{}/{}", &sha[..2], &sha[2..]);
    let from = w.dir.path().join("work/.git/objects").join(&object);
    let to = mirror.join("objects").join(&object);
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    std::fs::copy(from, to).unwrap();
    git(&mirror, &["cat-file", "-e", &sha]);
    let whole = w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap();
    assert_eq!(lib(whole.path()), "one\n");
}

/// A PR's checkout from the same mirror goes on beside a branch's fetch.
#[tokio::test]
async fn a_fetch_that_hangs_doesnt_hold_the_mirror() {
    let w = World::new();
    let (_, sha) = w.head().await;
    // Takes a connection and never answers it.
    let remote = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hangs = format!("git://{}", remote.local_addr().unwrap());
    let snapshots = Snapshots::in_data_dir(&w.dir.path().join("data"));
    let commit = sha.clone();
    let hung = tokio::spawn(async move { snapshots.get(&hangs, &repo(), &commit).await });
    let accept = tokio::task::spawn_blocking(move || remote.accept().unwrap());
    let _connected = accept.await.unwrap();

    let work = w.dir.path().join("work");
    let bare = w.dir.path().join("github/quodlibetor/tornado.git");
    let head = commit_on_a_pr(&work, &bare);
    let key = PrKey {
        repo: repo(),
        number: 7,
    };
    let mirrors = Mirrors::in_data_dir(&w.dir.path().join("data"));
    let (url, dest) = (w.git_url(), w.dir.path().join("pr"));
    let checkout = mirrors.checkout(&url, &key, &head, &sha, &dest, |_| {});
    tokio::time::timeout(Duration::from_secs(20), checkout)
        .await
        .expect("it waited for the fetch")
        .unwrap();
    assert_eq!(lib(&dest), "pr\n");
    assert!(!hung.is_finished());
    hung.abort();
}

fn commit_on_a_pr(work: &Path, bare: &Path) -> String {
    git(work, &["checkout", "-q", "-b", "pr"]);
    let head = commit(work, "lib.rs", "pr\n");
    git(
        work,
        &["push", "-q", bare.to_str().unwrap(), "pr:refs/pull/7/head"],
    );
    head
}

#[tokio::test]
async fn one_thats_there_is_had_without_waiting_for_the_mirror() {
    let w = World::new();
    let url = w.git_url();
    let (_, sha) = w.head().await;
    assert!(w.snapshots.existing(&repo(), &sha).is_none());
    drop(w.snapshots.get(&url, &repo(), &sha).await.unwrap());
    let lock = w
        .dir
        .path()
        .join("data/mirrors/quodlibetor/tornado.git.lock");
    let fetching = sanic_runner::mirror::lock_file(&lock, || {}).await.unwrap();
    let held = w.snapshots.existing(&repo(), &sha).unwrap();
    assert_eq!(lib(held.path()), "one\n");
    let again = async { w.snapshots.get(&url, &repo(), &sha).await.unwrap() };
    tokio::time::timeout(Duration::from_secs(10), again)
        .await
        .expect("it waited for the mirror");
    drop(fetching);
    w.snapshots.sweep(&repo(), |_| false).await.unwrap();
    assert!(held.path().exists());
    drop(held);
    w.snapshots.sweep(&repo(), |_| false).await.unwrap();
    assert!(w.snapshots.existing(&repo(), &sha).is_none());
}

/// Stands in for git-lfs, which fails in a mirror unless it's told to leave
/// pointers.
#[tokio::test]
async fn files_in_lfs_are_left_as_pointers() {
    let w = World::new();
    commit(
        &w.dir.path().join("work"),
        ".gitattributes",
        "lib.rs filter=lfs\n",
    );
    let sha = w.push("a pointer\n");
    let mirror = w.dir.path().join("data/mirrors/quodlibetor/tornado.git");
    std::fs::create_dir_all(&mirror).unwrap();
    git(&mirror, &["init", "-q", "--bare"]);
    let smudge = "test \"$GIT_LFS_SKIP_SMUDGE\" = 1 && cat";
    git(&mirror, &["config", "filter.lfs.smudge", smudge]);
    git(&mirror, &["config", "filter.lfs.required", "true"]);
    let snapshot = w.snapshots.get(&w.git_url(), &repo(), &sha).await.unwrap();
    assert_eq!(lib(snapshot.path()), "a pointer\n");
}

#[tokio::test]
async fn what_cant_be_had_is_an_error() {
    let w = World::new();
    let url = w.git_url();
    let missing = RepoName::new("quodlibetor", "rings");
    assert!(w.snapshots.default_branch(&url, &missing).await.is_err());
    // An empty repository has no commit on its default branch.
    let bare = w.dir.path().join("github/quodlibetor/rings.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    let err = w
        .snapshots
        .default_branch(&url, &missing)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no default branch"), "{err:?}");
    let gone = "b".repeat(40);
    assert!(w.snapshots.get(&url, &repo(), &gone).await.is_err());
    assert!(!w.snapshots.path(&repo(), &gone).exists());
    assert!(w.snapshots.get(&url, &repo(), "../../x").await.is_err());
}
