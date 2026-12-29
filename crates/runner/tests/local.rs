//! Asking checkouts about local copies, against real git repositories and
//! real programs.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use common::{commit, git, key};
use sanic_core::{
    local::{Code, LocalCheckout, LocalCopy, LocalTool, Report},
    repo::RepoName,
};
use sanic_runner::local::{AskLocal, LIMIT, LocalPr, Programs, Question};
use tempfile::TempDir;

/// A head no checkout has.
const ELSEWHERE: &str = "57935f007c1c2c0f6b8d5a4e0b3a1f9e8d7c6b5a";

/// `lib.rs` with `line` changed, a diff's context away from either end.
fn lib(line: &str) -> String {
    format!("a\nb\nc\nd\none\n{line}\nthree\ne\nf\ng\n")
}

/// A checkout of `org/repo` with the branch `spin` checked out, one commit
/// past `main`, where the PR is.
struct Checkout {
    dir: TempDir,
    base: String,
    head: String,
}

fn checkout() -> Checkout {
    let dir = TempDir::new().unwrap();
    let path = dir.path();
    git(path, &["init", "-q", "-b", "main"]);
    git(
        path,
        &["remote", "add", "origin", "git@github.com:org/repo.git"],
    );
    let base = commit(path, "lib.rs", &lib("two"));
    git(path, &["update-ref", "refs/remotes/origin/main", &base]);
    git(path, &["checkout", "-q", "-b", "spin"]);
    let head = commit(path, "lib.rs", &lib("2"));
    Checkout { dir, base, head }
}

/// As `git push -u` leaves it.
fn pushed() -> Checkout {
    let it = checkout();
    it.push();
    it
}

impl Checkout {
    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str]) -> String {
        git(self.path(), args)
    }

    fn push(&self) {
        self.git(&["update-ref", "refs/remotes/origin/spin", &self.head]);
        self.tracks("spin", "origin", "refs/heads/spin");
    }

    fn tracks(&self, branch: &str, remote: &str, merge: &str) {
        self.git(&["config", &format!("branch.{branch}.remote"), remote]);
        self.git(&["config", &format!("branch.{branch}.merge"), merge]);
    }

    fn pr(&self) -> LocalPr {
        LocalPr {
            key: key(),
            head_sha: self.head.clone(),
            base_sha: self.base.clone(),
            head_ref: Some("spin".into()),
            base_ref: Some("main".into()),
        }
    }

    async fn copy(&self) -> Option<LocalCopy> {
        copy(self.path(), self.pr()).await
    }

    async fn code(&self) -> Option<Code> {
        self.copy().await.map(|copy| copy.code)
    }
}

fn question(path: &Path, tool: LocalTool, prs: Vec<LocalPr>) -> Question {
    Question {
        checkout: LocalCheckout {
            path: path.into(),
            repos: vec![RepoName::new("org", "repo")],
            tool,
        },
        me: "me".into(),
        prs,
    }
}

async fn copy(path: &Path, pr: LocalPr) -> Option<LocalCopy> {
    let question = question(path, LocalTool::Git, vec![pr]);
    let mut report = Programs::default().ask(&question).await.unwrap();
    report.copies.remove(&key())
}

#[tokio::test]
async fn a_pushed_branch_is_the_same() {
    let it = pushed();
    let copy = it.copy().await.unwrap();
    assert_eq!(copy.code, Code::Same);
    assert_eq!(copy.pushed_head.as_deref(), Some(it.head.as_str()));
    assert_eq!(copy.commit.as_deref(), Some(it.head.as_str()));
    assert_eq!(copy.change.as_deref(), Some("spin"));
    assert_eq!((copy.title, copy.body), (None, None));
}

#[tokio::test]
async fn commits_on_top_are_ahead_and_ones_you_lack_behind() {
    let it = pushed();
    commit(it.path(), "ring.rs", "gold\n");
    assert_eq!(it.code().await, Some(Code::Ahead));
    let mut it = pushed();
    let old = it.head.clone();
    it.head = commit(it.path(), "ring.rs", "gold\n");
    it.push();
    it.git(&["reset", "-q", "--hard", &old]);
    assert_eq!(it.code().await, Some(Code::Behind));
}

#[tokio::test]
async fn an_amended_branch_is_changed_unless_its_diff_is_the_same() {
    let it = pushed();
    it.git(&["commit", "-q", "--amend", "-m", "Spin faster"]);
    assert_eq!(it.code().await, Some(Code::Same), "only the message");
    fs::write(it.path().join("lib.rs"), lib("2!")).unwrap();
    it.git(&["commit", "-q", "-a", "--amend", "-m", "Spin"]);
    assert_eq!(it.code().await, Some(Code::Changed));
}

/// Moves `main`, as fetched, on by a commit that moves the lines the PR
/// changes.
fn move_base(it: &Checkout) {
    it.git(&["checkout", "-q", "--detach", &it.base]);
    let long = "// more\n".repeat(20);
    let main = commit(it.path(), "lib.rs", &format!("{long}{}", lib("two")));
    it.git(&["update-ref", "refs/remotes/origin/main", &main]);
    it.git(&["checkout", "-q", "spin"]);
}

#[tokio::test]
async fn a_rebased_branch_is_rebased_until_its_diff_differs() {
    let it = pushed();
    move_base(&it);
    it.git(&["rebase", "-q", "origin/main"]);
    assert_eq!(it.code().await, Some(Code::Rebased));
    // Only in spacing, which a patch id would leave out.
    let text = fs::read_to_string(it.path().join("lib.rs")).unwrap();
    fs::write(it.path().join("lib.rs"), text.replace("\n2\n", "\n2 \n")).unwrap();
    it.git(&["commit", "-q", "-a", "--amend", "-m", "Spin"]);
    assert_eq!(it.code().await, Some(Code::Changed));
}

#[tokio::test]
async fn a_file_with_no_diff_moves_with_its_base() {
    let it = checkout();
    let lock = |name: &str, line: &str| {
        fs::write(it.path().join(".gitattributes"), "*.lock -diff\n").unwrap();
        it.git(&["add", ".gitattributes"]);
        commit(it.path(), name, &lib(line))
    };
    it.git(&["checkout", "-q", "-B", "spin", "main"]);
    let base = lock("a.lock", "two");
    let head = lock("a.lock", "2");
    it.git(&["checkout", "-q", "--detach", &base]);
    let main = commit(it.path(), "a.lock", &format!("{}0\n", lib("two")));
    it.git(&["update-ref", "refs/remotes/origin/main", &main]);
    it.tracks("spin", "origin", "refs/pull/7/head");
    it.git(&["checkout", "-q", "spin"]);
    it.git(&["rebase", "-q", "origin/main"]);
    let pr = LocalPr {
        head_sha: head,
        base_sha: base,
        ..it.pr()
    };
    assert_eq!(copy(it.path(), pr).await.unwrap().code, Code::Rebased);
}

#[tokio::test]
async fn what_you_just_pushed_isnt_unpushed_while_the_stored_head_is_old() {
    for amend in [false, true] {
        let it = pushed();
        if amend {
            fs::write(it.path().join("lib.rs"), lib("2!")).unwrap();
            it.git(&["commit", "-q", "-a", "--amend", "-m", "Spin"]);
        } else {
            commit(it.path(), "ring.rs", "gold\n");
        }
        let unpushed = if amend { Code::Changed } else { Code::Ahead };
        assert_eq!(it.code().await, Some(unpushed));
        let new = it.git(&["rev-parse", "spin"]).trim().to_owned();
        it.git(&["update-ref", "refs/remotes/origin/spin", &new]);
        let copy = it.copy().await.unwrap();
        assert_eq!(copy.code, Code::Same);
        assert_eq!(copy.pushed_head, Some(new), "so a reader knows it's newer");
    }
}

#[tokio::test]
async fn a_rebase_off_a_base_that_isnt_here_is_unknown() {
    let it = pushed();
    move_base(&it);
    it.git(&["rebase", "-q", "origin/main"]);
    let pr = LocalPr {
        base_sha: ELSEWHERE.into(),
        base_ref: Some("gone".into()),
        ..it.pr()
    };
    let copy = copy(it.path(), pr).await.unwrap();
    assert_eq!(copy.code, Code::Unknown);
    assert!(copy.reason.unwrap().contains("base"));
}

#[tokio::test]
async fn a_pr_that_cant_be_compared_leaves_the_others_their_answer() {
    let it = checkout();
    it.git(&["branch", "loop"]);
    it.git(&["checkout", "-q", "-B", "spin", "main"]);
    commit(it.path(), "lib.rs", &lib("22"));
    fs::remove_dir_all(it.path().join(".git/logs")).unwrap();
    // As in a partial clone that never needed it, whose remote would run
    // something.
    let blob = it.git(&["rev-parse", &format!("{}:lib.rs", it.head)]);
    let (dir, file) = blob.trim().split_at(2);
    fs::remove_file(it.path().join(".git/objects").join(dir).join(file)).unwrap();
    let ran = it.path().join("ran");
    let trap = script(
        &it.path().join("trap"),
        &format!("touch '{}'", ran.display()),
    );
    it.git(&["config", "core.repositoryFormatVersion", "1"]);
    it.git(&["config", "extensions.partialClone", "origin"]);
    it.git(&["config", "remote.origin.promisor", "true"]);
    it.git(&["config", "core.sshCommand", &trap]);
    let mut other = it.pr();
    other.key.number = 8;
    other.head_ref = Some("loop".into());
    let question = question(it.path(), LocalTool::Git, vec![it.pr(), other.clone()]);
    let report = Programs::default().ask(&question).await.unwrap();
    assert_eq!(report.copies[&other.key].code, Code::Same);
    assert_eq!(report.copies[&key()].code, Code::Unknown);
    assert!(!ran.exists(), "it fetched");
}

#[tokio::test]
async fn a_stacks_branch_is_compared_from_the_one_below_it() {
    let mut it = checkout();
    let below = it.head.clone();
    it.git(&["branch", "below"]);
    it.head = commit(it.path(), "ring.rs", "gold\n");
    it.push();
    it.git(&["update-ref", "refs/remotes/origin/below", &below]);
    // The one below is amended and this one restacked on it, neither pushed.
    it.git(&["checkout", "-q", "below"]);
    fs::write(it.path().join("lib.rs"), lib("22")).unwrap();
    it.git(&["commit", "-q", "-a", "--amend", "-m", "Below"]);
    it.git(&["rebase", "-q", "--onto", "below", &below, "spin"]);
    let pr = LocalPr {
        base_sha: below,
        base_ref: Some("below".into()),
        ..it.pr()
    };
    assert_eq!(copy(it.path(), pr).await.unwrap().code, Code::Rebased);
}

#[tokio::test]
async fn uncommitted_edits_arent_seen() {
    let it = pushed();
    fs::write(it.path().join("lib.rs"), "dirty\n").unwrap();
    fs::write(it.path().join("new.rs"), "new\n").unwrap();
    it.git(&["add", "new.rs"]);
    assert_eq!(it.code().await, Some(Code::Same));
}

#[tokio::test]
async fn a_head_that_isnt_fetched_is_unknown() {
    let mut it = pushed();
    it.head = ELSEWHERE.into();
    let copy = it.copy().await.unwrap();
    assert_eq!((copy.code, copy.pushed_head), (Code::Unknown, None));
    assert!(copy.reason.unwrap().contains("fetch"));
    // Its config says nothing, but the branch as last fetched does.
    it.git(&["config", "--remove-section", "branch.spin"]);
    assert_eq!(it.code().await, Some(Code::Unknown));
    // And nothing does.
    it.git(&["update-ref", "-d", "refs/remotes/origin/spin"]);
    assert_eq!(it.copy().await, None);
    // What GitHub gives as a head is never an option.
    it.tracks("spin", "origin", "refs/heads/spin");
    it.head = "--output=ring".into();
    assert_eq!(it.code().await, Some(Code::Unknown));
    assert!(!it.path().join("ring").exists());
}

#[tokio::test]
async fn a_pr_with_no_branch_here_has_no_local_copy() {
    let it = pushed();
    it.git(&["checkout", "-q", "main"]);
    it.git(&["branch", "-q", "-D", "spin"]);
    assert_eq!(it.copy().await, None);
}

#[tokio::test]
async fn a_branch_pushed_without_tracking_is_found_by_its_name_and_past() {
    let it = checkout();
    assert_eq!(it.code().await, Some(Code::Same));
    fs::write(it.path().join("lib.rs"), lib("2!")).unwrap();
    it.git(&["commit", "-q", "-a", "--amend", "-m", "Spin"]);
    assert_eq!(it.code().await, Some(Code::Changed), "its log has the head");
    // A copy of the branch has no log of it, but has the diff.
    move_base(&it);
    it.git(&["checkout", "-q", "--detach", "origin/main"]);
    it.git(&["branch", "-q", "-D", "spin"]);
    it.git(&["checkout", "-q", "-b", "spin"]);
    it.git(&["cherry-pick", &it.head]);
    fs::remove_dir_all(it.path().join(".git/logs")).unwrap();
    assert_eq!(it.code().await, Some(Code::Rebased));
}

#[tokio::test]
async fn an_unrelated_branch_of_the_same_name_is_no_local_copy() {
    let it = checkout();
    it.git(&["checkout", "-q", "main"]);
    it.git(&["branch", "-q", "-D", "spin"]);
    it.git(&["checkout", "-q", "-b", "spin"]);
    assert_eq!(it.copy().await, None, "at the base");
    commit(it.path(), "other.rs", "nothing to do with it\n");
    assert_eq!(it.copy().await, None);
    // Nor when it's set to track the base, as branching off it leaves it.
    it.tracks("spin", "origin", "refs/heads/main");
    assert_eq!(it.copy().await, None);
    // Nor one of the repository's own, where the PR is a fork's.
    it.tracks("spin", "origin", "refs/heads/spin");
    let own = it.git(&["rev-parse", "spin"]);
    it.git(&["update-ref", "refs/remotes/origin/spin", &own]);
    assert_eq!(it.copy().await, None);
    // Nor with no history in common at all.
    it.git(&["checkout", "-q", "--orphan", "alone"]);
    commit(it.path(), "lib.rs", "alone\n");
    it.git(&["branch", "-q", "-M", "alone", "spin"]);
    assert_eq!(it.copy().await, None);
}

#[tokio::test]
async fn your_main_isnt_the_copy_of_a_pr_from_a_forks_main() {
    let it = checkout();
    it.tracks("main", "origin", "refs/heads/main");
    let pr = LocalPr {
        head_ref: Some("main".into()),
        ..it.pr()
    };
    assert_eq!(copy(it.path(), pr.clone()).await, None);
    let missing = LocalPr {
        head_sha: ELSEWHERE.into(),
        ..pr
    };
    assert_eq!(copy(it.path(), missing).await, None);
}

#[tokio::test]
async fn a_fork_is_found_as_gh_checks_it_out() {
    // What `gh pr checkout` sets where maintainers may push to it.
    let it = checkout();
    it.git(&["branch", "-q", "-m", "spin", "me-spin"]);
    it.tracks(
        "me-spin",
        "https://github.com/me/repo.git",
        "refs/heads/spin",
    );
    commit(it.path(), "ring.rs", "gold\n");
    let copy = it.copy().await.unwrap();
    assert_eq!(
        (copy.code, copy.change.as_deref()),
        (Code::Ahead, Some("me-spin"))
    );
    // Someone else's fork with a branch of that name isn't yours.
    it.git(&["reset", "-q", "--hard", &it.base]);
    fs::remove_dir_all(it.path().join(".git/logs")).unwrap();
    it.tracks(
        "me-spin",
        "https://github.com/tails/repo.git",
        "refs/heads/spin",
    );
    assert_eq!(it.copy().await, None);
    // Where they may not, or from a remote that's the fork's.
    it.tracks("me-spin", "origin", "refs/pull/7/head");
    assert_eq!(it.code().await, Some(Code::Behind));
    it.tracks("me-spin", "origin", "refs/pull/77/head");
    assert_eq!(it.code().await, None);
    it.git(&["remote", "add", "mine", "https://github.com/Me/Repo"]);
    it.tracks("me-spin", "mine", "refs/heads/spin");
    assert_eq!(it.code().await, Some(Code::Behind));
}

#[tokio::test]
async fn several_branches_of_a_pr_are_counted() {
    let it = pushed();
    it.git(&["branch", "again"]);
    it.tracks("again", "origin", "refs/pull/7/head");
    it.git(&["branch", "more"]);
    it.tracks("more", "origin", "refs/pull/7/head");
    assert_eq!(it.copy().await.unwrap().copies, Some(2));
}

#[tokio::test]
async fn a_worktree_answers_as_its_repository_does() {
    let it = pushed();
    let other = TempDir::new().unwrap();
    let tree = other.path().join("tree");
    it.git(&["worktree", "add", "-q", "--detach", tree.to_str().unwrap()]);
    commit(it.path(), "ring.rs", "gold\n");
    assert_eq!(copy(&tree, it.pr()).await.unwrap().code, Code::Ahead);
}

#[tokio::test]
async fn a_checkout_without_git_fails_rather_than_read_the_one_around_it() {
    let it = pushed();
    let inner = it.path().join("inner");
    fs::create_dir(&inner).unwrap();
    for broken in [false, true] {
        if broken {
            fs::create_dir(inner.join(".git")).unwrap();
        }
        let question = question(&inner, LocalTool::Git, vec![it.pr()]);
        assert!(Programs::default().ask(&question).await.is_err());
    }
}

/// Every file under `dir`, with what's in it and when it was written.
fn files(dir: &Path) -> BTreeMap<PathBuf, (SystemTime, Vec<u8>)> {
    let mut found = BTreeMap::new();
    let mut left = vec![dir.to_owned()];
    while let Some(dir) = left.pop() {
        let about = fs::metadata(&dir).unwrap();
        found.insert(dir.clone(), (about.modified().unwrap(), Vec::new()));
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                left.push(path);
            } else {
                let at = fs::metadata(&path).unwrap().modified().unwrap();
                found.insert(path.clone(), (at, fs::read(&path).unwrap()));
            }
        }
    }
    found
}

fn script(path: &Path, text: &str) -> String {
    fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    path.to_str().unwrap().to_owned()
}

#[tokio::test]
async fn the_built_in_writes_nothing_and_runs_nothing_the_checkout_sets() {
    let it = pushed();
    move_base(&it);
    it.git(&["rebase", "-q", "origin/main"]);
    for attributes in [".gitattributes", ".git/info/attributes"] {
        let at = it.path().join(attributes);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, "* diff=ring filter=ring\n").unwrap();
    }
    // Dirty, and with an index git would like to refresh.
    let same = fs::read(it.path().join("lib.rs")).unwrap();
    fs::write(it.path().join("lib.rs"), same).unwrap();
    fs::write(it.path().join("new.rs"), "new\n").unwrap();
    let outside = TempDir::new().unwrap();
    let ran = outside.path().join("ran");
    let trap = script(
        &outside.path().join("trap"),
        &format!("echo \"$0 $@\" >> '{}'", ran.display()),
    );
    let hooks = it.path().join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    for hook in ["post-index-change", "reference-transaction", "pre-auto-gc"] {
        script(&hooks.join(hook), &trap);
    }
    for key in [
        "core.fsmonitor",
        "core.pager",
        "core.sshCommand",
        "core.askPass",
        "credential.helper",
        "diff.external",
        "diff.ring.command",
        "diff.ring.textconv",
        "filter.ring.clean",
        "filter.ring.smudge",
        "pager.rev-list",
        "pager.diff-tree",
        "pager.config",
    ] {
        it.git(&["config", key, &trap]);
    }
    // A partial clone, which git would fetch what it lacks for.
    it.git(&["config", "core.repositoryFormatVersion", "1"]);
    it.git(&["config", "extensions.partialClone", "origin"]);
    it.git(&["config", "remote.origin.promisor", "true"]);
    let _ = fs::remove_file(&ran);

    let before = files(it.path());
    let missing = LocalPr {
        head_sha: ELSEWHERE.into(),
        ..it.pr()
    };
    assert_eq!(it.code().await, Some(Code::Rebased));
    let copy = copy(it.path(), missing).await.unwrap();
    assert_eq!(copy.code, Code::Unknown);
    assert!(files(it.path()) == before, "the checkout changed");
    let ran = fs::read_to_string(&ran).unwrap_or_default();
    assert_eq!(ran, "", "it ran something");
}

/// Asks `script`, run in a checkout of its own, within `limit` and `most`.
async fn ask(text: &str, limit: Duration, most: usize) -> Result<Report, String> {
    let outside = TempDir::new().unwrap();
    let checkout = TempDir::new().unwrap();
    let program = script(&outside.path().join("tool"), text);
    let tool = LocalTool::Command(vec![program, "$(two words)".into()]);
    let question = question(checkout.path(), tool, Vec::new());
    let answer = Programs::within(limit, most).ask(&question).await;
    answer.map_err(|err| format!("{err:#}"))
}

const PLENTY: usize = 1024 * 1024;

#[tokio::test]
async fn a_command_runs_in_the_checkout_and_its_answer_is_read() {
    let text = r#"
        [ "$1" = '$(two words)' ] || exit 3
        [ "$(ls -A)" = "" ] || exit 4
        cat >/dev/null
        echo "not the answer" >&2
        echo '{"version":1,"pull_requests":[
            {"url":"https://github.com/org/repo/pull/7","local":{"code":"conflict"}},
            {"url":"https://github.com/tails/repo/pull/7","local":{"code":"conflict"}}]}'
    "#;
    let report = ask(text, LIMIT, PLENTY).await.unwrap();
    let codes: Vec<_> = report
        .copies
        .iter()
        .map(|(k, c)| (k.clone(), c.code))
        .collect();
    assert_eq!(codes, [(key(), Code::Conflict)]);
}

#[tokio::test]
async fn a_command_that_fails_or_prints_something_else_is_no_answer() {
    let whole = r#"echo '{"version":1,"pull_requests":[]}'"#;
    assert!(ask(whole, LIMIT, PLENTY).await.is_ok());
    let err = ask(
        &format!("{whole}; echo 'try later' >&2; exit 9"),
        LIMIT,
        PLENTY,
    )
    .await;
    let err = err.unwrap_err();
    assert!(err.contains('9') && err.contains("try later"), "{err}");
    for text in [
        "true",
        "echo '{'",
        "echo '{\"version\":2}'",
        &format!("{whole}; echo x"),
    ] {
        let err = ask(text, LIMIT, PLENTY).await.unwrap_err();
        assert!(err.contains("isn't an answer"), "{err}");
    }
    let question = question(
        Path::new("/"),
        LocalTool::Command(vec!["/nowhere/spin".into()]),
        Vec::new(),
    );
    assert!(Programs::default().ask(&question).await.is_err());
}

#[tokio::test]
async fn a_command_that_prints_too_much_is_stopped() {
    let began = Instant::now();
    let err = ask("yes", LIMIT, 1000).await.unwrap_err();
    assert!(err.contains("1000"), "{err}");
    assert!(began.elapsed() < LIMIT);
}

#[tokio::test]
async fn a_command_that_takes_too_long_is_killed_with_what_it_started() {
    let outside = TempDir::new().unwrap();
    let pid = outside.path().join("pid");
    let text = format!("sleep 600 & echo $! > '{}'; wait", pid.display());
    let err = ask(&text, Duration::from_secs(1), PLENTY)
        .await
        .unwrap_err();
    assert!(err.contains("longer than"), "{err}");
    let pid = fs::read_to_string(&pid).unwrap();
    let alive = || {
        let state = fs::read_to_string(format!("/proc/{}/stat", pid.trim()));
        state.is_ok_and(|s| !s.contains(") Z "))
    };
    let until = Instant::now() + Duration::from_secs(10);
    while cfg!(target_os = "linux") && alive() {
        assert!(Instant::now() < until, "its child still runs");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
