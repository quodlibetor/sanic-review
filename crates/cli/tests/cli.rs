//! End-to-end checks against the built binary.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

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

/// A sentence of what `critique` asks an agent, which is in its source and in
/// a build that has it.
const ASKED: &str = "want to know how its environment served you: the instructions, the skills,";

fn binary_has(text: &str) -> bool {
    let bytes = std::fs::read(env!("CARGO_BIN_EXE_sanic-review")).unwrap();
    bytes.windows(text.len()).any(|at| at == text.as_bytes())
}

#[cfg(feature = "critique")]
#[test]
fn a_build_with_critique_says_so() {
    let help = sanic_review().arg("--help").output().unwrap();
    assert!(String::from_utf8(help.stdout).unwrap().contains("critique"));
    let version = sanic_review().arg("--version").output().unwrap();
    let version = String::from_utf8(version.stdout).unwrap();
    assert!(version.contains("+critique"), "{version}");
    assert!(binary_has(ASKED));
}

#[cfg(not(feature = "critique"))]
#[test]
fn a_default_build_has_nothing_of_critique() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/critique/ask.rs");
    let source = std::fs::read_to_string(source).unwrap();
    for said in [ASKED, "notice where something was"] {
        assert!(source.contains(said) && !binary_has(said), "{said}");
    }
    // Nor of the skill about it, which `install-skill` could bring along.
    for name in ["sanic-review-critique", "critique-environment"] {
        assert!(!binary_has(name), "{name}");
    }
    let help = sanic_review().arg("--help").output().unwrap();
    assert!(!String::from_utf8(help.stdout).unwrap().contains("critique"));
    let version = sanic_review().arg("--version").output().unwrap();
    assert!(
        !String::from_utf8(version.stdout)
            .unwrap()
            .contains("critique")
    );
    let ran = sanic_review().args(["critique", "1"]).output().unwrap();
    assert_eq!(ran.status.code(), Some(2));
    let said = String::from_utf8(ran.stderr).unwrap();
    assert!(said.contains("unrecognized subcommand"), "{said}");
}

/// Releases are built by dist, with the default features.
#[test]
fn nothing_turns_critique_on() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |path: PathBuf| {
        let text = std::fs::read_to_string(&path).unwrap();
        text.parse::<toml_edit::DocumentMut>().unwrap()
    };
    let own = read(root.join("crates/cli/Cargo.toml"));
    for (name, turns_on) in own["features"].as_table().unwrap() {
        let turns_on = turns_on.to_string();
        assert!(!turns_on.contains("critique"), "{name} = {turns_on}");
    }
    assert!(own["features"].get("critique").is_some());
    let dist = read(root.join("dist-workspace.toml"));
    let configs = [&dist["dist"], &own["package"]["metadata"]["dist"]];
    for config in configs {
        for key in ["features", "all-features", "default-features"] {
            assert!(config.get(key).is_none(), "{key}: {config}");
        }
    }
    // Nor does another crate, or cargo's own config.
    for entry in std::fs::read_dir(root.join("crates")).unwrap() {
        let path = entry.unwrap().path().join("Cargo.toml");
        if path != root.join("crates/cli/Cargo.toml") {
            assert!(
                !read(path.clone()).to_string().contains("critique"),
                "{}",
                path.display()
            );
        }
    }
    let shared = read(root.join("Cargo.toml")).to_string();
    assert!(!shared.contains("critique"));
    assert!(!dist.to_string().contains("critique"));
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

#[test]
fn what_stops_tools_try_stops_its_command() {
    let dir = tempfile::tempdir().unwrap();
    let block = dir.path().join("block.toml");
    let pid = dir.path().join("pid");
    let script = "echo $$ > \\\"$1\\\"; sleep 300";
    let tool = format!(
        "[data_tools.rings]\ndescription = \"d\"\ndir = \"/\"\n\
         command = [\"/bin/sh\", \"-c\", \"{script}\", \"sh\", \"{}\"]\n",
        pid.display()
    );
    std::fs::write(&block, tool).unwrap();
    let kill = |sig: &str, pid: &str| {
        let mut kill = Command::new("kill");
        kill.args([sig, pid]).stderr(std::process::Stdio::null());
        kill.status().unwrap().success()
    };
    let until = |what: &str, done: &dyn Fn() -> bool| {
        for _ in 0..600 {
            if done() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("not in time: {what}");
    };
    for sig in ["-INT", "-TERM", "-HUP"] {
        let _ = std::fs::remove_file(&pid);
        let mut attempt = Command::new(env!("CARGO_BIN_EXE_sanic-review"));
        attempt
            .args(["tools", "try", "rings", "--file"])
            .arg(&block);
        attempt.env("HOME", dir.path());
        let mut attempt = attempt.spawn().unwrap();
        let started = || std::fs::read_to_string(&pid).unwrap_or_default();
        until("it started", &|| started().ends_with('\n'));
        assert!(kill(sig, &attempt.id().to_string()));
        assert!(!attempt.wait().unwrap().success());
        until("its command ended", &|| !kill("-0", started().trim()));
    }
}

/// An agent of yours can run `tools add`, but can't say yes for you.
#[test]
fn a_data_tool_isnt_added_without_a_terminal_to_ask_in() {
    let dir = tempfile::TempDir::new().unwrap();
    let config = dir.path().join("config.toml");
    let text = "[profile.default]\nrepos = [{ github = \"quodlibetor\" }]\n";
    std::fs::write(&config, text).unwrap();
    let block = dir.path().join("block.toml");
    let tool = "[data_tools.rings]\ndescription = \"d\"\ncommand = [\"/bin/echo\"]\n";
    std::fs::write(&block, tool).unwrap();
    let mut add = sanic_review();
    add.args(["tools", "add"]).arg(&block);
    add.arg("--config").arg(&config);
    add.arg("--data-dir").arg(dir.path().join("data"));
    // Piped, as an agent's commands are.
    let output = add.env("NO_COLOR", "1").output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("only you can say yes"), "{said}");
    assert!(said.contains("/bin/echo"), "{said}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), text);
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
    let tools = home
        .path()
        .join(".claude/skills/sanic-review-tools/SKILL.md");
    assert!(tools.is_file());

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
        required_checks: None,
        in_progress: None,
        last_push: None,
        threads_complete: false,
        listed_author: false,
    }
}
