//! End-to-end checks against the built binary.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;

use sanic_core::{
    config::Effort,
    hold::{Finding, Shown},
    pr::{PrKey, PrSnapshot},
    repo::RepoName,
};
use sanic_store::Store;

fn sanic_review() -> Command {
    Command::new(env!("CARGO_BIN_EXE_sanic-review"))
}

#[test]
fn version_prints_package_version() {
    let output = sanic_review().arg("--version").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains(env!("CARGO_PKG_VERSION")), "{stdout}");
}

#[test]
fn unknown_ui_is_rejected() {
    let output = sanic_review()
        .args(["serve", "--ui", "bogus"])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[test]
fn tui_without_a_terminal_is_refused() {
    let output = sanic_review()
        .args(["serve", "--ui", "tui"])
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("needs a terminal"), "{stderr}");
    assert!(stderr.contains("--ui logs"), "{stderr}");
}

#[test]
fn setup_without_a_terminal_is_refused() {
    let dir = tempfile::TempDir::new().unwrap();
    let output = sanic_review()
        .args(["setup", "--config"])
        .arg(dir.path().join("config.toml"))
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("needs a terminal"), "{stderr}");
    assert!(!dir.path().join("config.toml").exists());
}

#[test]
fn pr_commands_update_the_store() {
    let dir = tempfile::TempDir::new().unwrap();
    let key = PrKey {
        repo: RepoName::new("org", "repo"),
        number: 7,
    };
    let mut store = Store::open(&dir.path().join("state.db")).unwrap();
    store.record_whole(&snapshot(&key), "me", "p", &[]).unwrap();
    let run = |command: &str, url: &str| {
        sanic_review()
            .args([command, url, "--data-dir"])
            .arg(dir.path())
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    };
    let archived = |store: &Store| store.pr_summary(&key).unwrap().unwrap().archived;

    let output = run("archive", &format!("{}/files", key.url()));
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout, "archived https://github.com/org/repo/pull/7\n");
    assert!(archived(&store));

    assert!(run("unarchive", &key.url()).status.success());
    assert!(!archived(&store));

    let output = run("review", &key.url());
    assert!(output.status.success(), "{output:?}");
    let output = sanic_review()
        .args(["review", &key.url(), "--effort", "xhigh", "--data-dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        store.take_start_requests().unwrap(),
        [
            (key.clone(), None, Shown::default()),
            (key.clone(), Some(Effort::Xhigh), Shown::default())
        ]
    );
    let output = sanic_review()
        .args(["review", &key.url(), "--effort", "huge", "--data-dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(store.take_start_requests().unwrap().is_empty());

    // What holds it for `.claude` is warned of, and with nobody to ask, it's
    // asked for past that only if you said so beforehand.
    let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
    store.record_check(&key, "b1", "h1", Ok(&found)).unwrap();
    let warning = "is held for .claude (.claude/skills/x/SKILL.md)";
    let output = run("review", &key.url());
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(warning), "{stderr}");
    assert!(stderr.contains("--past-hold"), "{stderr}");
    assert!(store.take_start_requests().unwrap().is_empty());
    let output = sanic_review()
        .args(["review", &key.url(), "--past-hold", "--data-dir"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(warning), "{stderr}");
    let shown = Shown::of(store.claude_hold(&key).unwrap().as_ref());
    assert_eq!(shown.found.len(), 1);
    assert_eq!(store.take_start_requests().unwrap(), [(key, None, shown)]);

    let output = run("archive", "https://github.com/org/repo/pull/8");
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("isn't tracked"), "{stderr}");
}

#[test]
fn labels_and_its_groups_alias_list_groups() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("state.db")).unwrap();
    store.set_viewer("quodlibetor").unwrap();
    for command in ["labels", "groups"] {
        let output = sanic_review()
            .args([command, "list", "--data-dir"])
            .arg(dir.path())
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "No groups are open.\n"
        );
    }
}

/// Installs under the home it's given, never this machine's.
#[test]
fn install_skill_writes_under_the_home_directory() {
    let home = tempfile::TempDir::new().unwrap();
    let output = sanic_review()
        .arg("install-skill")
        .env("HOME", home.path())
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let skill = home.path().join(".claude/skills/sanic-review/SKILL.md");
    let text = std::fs::read_to_string(&skill).unwrap();
    assert!(text.starts_with("---\nname: sanic-review\n"), "{text}");

    let config = tempfile::TempDir::new().unwrap();
    let output = sanic_review()
        .arg("install-skill")
        .env("HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", config.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(config.path().join("skills/sanic-review/SKILL.md").is_file());
}

fn snapshot(key: &PrKey) -> PrSnapshot {
    PrSnapshot {
        stack: None,
        key: key.clone(),
        title: "t".into(),
        body: String::new(),
        url: key.url(),
        author: "alice".into(),
        head_sha: "h1".into(),
        base_sha: "b1".into(),
        is_draft: false,
        review_requested: true,
        requested_teams: vec![],
        request_events: vec![],
        asked_at: None,
        head_ref: None,
        base_ref: None,
        commits: None,
        reviews: vec![],
        threads: vec![],
        files: None,
        updated_at: None,
        review_decision: None,
        merge_state: None,
        checks: None,
        in_progress: None,
        last_push: None,
        threads_complete: false,
    }
}
