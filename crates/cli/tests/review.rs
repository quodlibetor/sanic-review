//! `serve` from review request to stored drafts, against a mock GitHub, a
//! local git repo standing in for github.com, and a fake `claude`.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    ffi::OsStr,
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use sanic_core::{hold::Finding, pr::PrKey, repo::RepoName, skip::SkipRules};
use sanic_store::Store;
use serde_json::json;
use tempfile::TempDir;
use wiremock::{
    Match, Mock, MockServer, Request, ResponseTemplate,
    matchers::{body_partial_json, method, path, query_param},
};

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "2")
        .env("GIT_CONFIG_KEY_0", "core.excludesFile")
        .env("GIT_CONFIG_VALUE_0", "/dev/null")
        .env("GIT_CONFIG_KEY_1", "core.attributesFile")
        .env("GIT_CONFIG_VALUE_1", "/dev/null")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Creates `<root>/org/repo.git` with PR 7, returning `(head, base)`.
fn git_remote(root: &Path) -> (String, String) {
    let github_repo = root.join("org/repo.git");
    std::fs::create_dir_all(&github_repo).unwrap();
    git(&github_repo, &["init", "-q", "--bare", "-b", "main"]);
    let work = root.join("work");
    std::fs::create_dir(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    std::fs::write(work.join("lib.rs"), "one\ntwo\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-q", "-m", "base"]);
    let base = git(&work, &["rev-parse", "HEAD"]);
    std::fs::write(work.join("lib.rs"), "one\n2\n").unwrap();
    git(&work, &["commit", "-q", "-am", "pr"]);
    let head = git(&work, &["rev-parse", "HEAD"]);
    let target = github_repo.to_string_lossy();
    git(
        &work,
        &[
            "push",
            "-q",
            &target,
            &format!("{base}:refs/heads/main"),
            "HEAD:refs/pull/7/head",
        ],
    );
    (head, base)
}

/// A `claude` stand-in that saves its environment and answers with one
/// anchored and one unanchored comment, once `hang` is gone.
fn fake_claude(dir: &Path) -> std::path::PathBuf {
    let result = json!({
        "type": "result", "subtype": "success", "is_error": false, "session_id": "sess-9",
        "structured_output": {
            "summary": "Renames a line.\nMore detail.",
            "suggested_verdict": "comment",
            "comments": [
                { "path": "lib.rs", "line": 2, "side": "RIGHT", "body": "why?",
                  "severity": "nit", "confidence": "high" },
                { "path": "lib.rs", "line": 99, "side": "RIGHT", "body": "far",
                  "severity": "minor", "confidence": "low" }
            ]
        }
    });
    std::fs::write(dir.join("output.jsonl"), format!("{result}\n")).unwrap();
    let script = dir.join("claude");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nd='{}'\nenv > \"$d/env\"\nprintf '%s\\n' \"$@\" > \"$d/args\"\n\
             pwd > \"$d/cwd\"\ncat > /dev/null\n\
             if [ -e \"$d/hang\" ]; then echo $$ > \"$d/pid\"; fi\n\
             n=0; while [ -e \"$d/hang\" ] && [ $n -lt 600 ]; do sleep 0.1; n=$((n + 1)); done\n\
             cat \"$d/output.jsonl\"\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn graphql(body: serde_json::Value, response: serde_json::Value) -> Mock {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(body))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
}

fn search(q: &str, nodes: &serde_json::Value) -> Mock {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(Searching(format!("is:open is:pr {q}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "search": {
                "issueCount": nodes.as_array().map_or(0, Vec::len),
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": nodes
            }}})),
        )
}

/// A search for these qualifiers, with or without the recency window's
/// `updated:>=` date, so the mock doesn't care what day it is.
struct Searching(String);

impl Match for Searching {
    fn matches(&self, request: &Request) -> bool {
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&request.body) else {
            return false;
        };
        body["variables"]["q"].as_str().is_some_and(|q| {
            q == self.0
                || q.strip_prefix(self.0.as_str())
                    .is_some_and(|rest| rest.starts_with(" updated:>="))
        })
    }
}

async fn mock_github(head: &str, base: &str) -> MockServer {
    let server = MockServer::start().await;
    graphql(
        json!({ "query": "query { viewer { login } }" }),
        json!({ "data": { "viewer": { "login": "me" } } }),
    )
    .mount(&server)
    .await;
    search(
        "review-requested:@me",
        &json!([{ "number": 7, "repository": { "nameWithOwner": "org/repo" } }]),
    )
    .mount(&server)
    .await;
    search("involves:@me", &json!([])).mount(&server).await;
    graphql(
        json!({ "variables": { "o0": "org", "n0": "repo", "k0": 7 } }),
        json!({ "data": { "p0": { "pullRequest": {
            "number": 7, "title": "Rename a line", "url": "https://github.com/org/repo/pull/7",
            "isDraft": false, "headRefOid": head, "baseRefOid": base,
            "author": { "login": "alice" },
            "reviewRequests": { "nodes": [
                { "requestedReviewer": { "__typename": "User", "login": "me" } }
            ] },
            "reviews": { "nodes": [] },
            "comments": { "nodes": [] },
            "reviewThreads": { "nodes": [] }
        }}}}),
    )
    .mount(&server)
    .await;
    Mock::given(method("GET"))
        .and(path("/user/teams"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/notifications"))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;
    server
}

/// A mock GitHub, a local "github.com" and a fake `claude`, in one tempdir.
struct World {
    dir: TempDir,
    server: MockServer,
    config: std::path::PathBuf,
    fake: std::path::PathBuf,
    data: std::path::PathBuf,
}

async fn world() -> World {
    let dir = TempDir::new().unwrap();
    let remote = dir.path().join("github");
    let (head, base) = git_remote(&remote);
    let server = mock_github(&head, &base).await;
    let fake = dir.path().join("fake");
    std::fs::create_dir(&fake).unwrap();
    let claude = fake_claude(&fake);
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[github]\napi_url = \"{}\"\ngit_url = \"{}\"\n\n\
             [poll]\nquiet_secs = 0\n\n\
             [runner]\nclaude = \"{}\"\nmanual_reviews = false\n\n\
             [profile.p]\nrepos = [{{ github = \"org\" }}]\n",
            server.uri(),
            remote.display(),
            claude.display()
        ),
    )
    .unwrap();
    let data = dir.path().join("data");
    World {
        dir,
        server,
        config,
        fake,
        data,
    }
}

impl World {
    fn set_quiet_secs(&self, secs: u64) {
        let text = std::fs::read_to_string(&self.config).unwrap();
        let text = replace_number(&text, "quiet_secs = ", secs);
        std::fs::write(&self.config, text).unwrap();
    }

    /// Runs `serve` until it prints a line containing `needle`, then kills
    /// it and returns that line.
    async fn serve_until(&self, needle: &'static str) -> String {
        self.serve_with_until(&[], needle).await
    }

    async fn serve_with_until(&self, extra: &[&str], needle: &'static str) -> String {
        self.serve_with_data_dir_until(extra, self.data.as_os_str(), needle)
            .await
    }

    async fn serve_with_data_dir_until(
        &self,
        extra: &[&str],
        data_dir: &OsStr,
        needle: &'static str,
    ) -> String {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sanic-review"))
            .arg("serve")
            .args(extra)
            // Any free port for the dashboard, so tests can run side by side.
            .args(["--port", "0"])
            .arg("--config")
            .arg(&self.config)
            .arg("--data-dir")
            .arg(data_dir)
            .env("GITHUB_TOKEN", "t0ken")
            .env("GH_TOKEN", "t0ken")
            // Ones named like a token, as CI's mise sets.
            .env("MISE_GITHUB_TOKEN", "leak1")
            .env("gh_token", "leak2")
            // The scheduler says at debug level when it skips a reviewed head.
            .env("RUST_LOG", "info,sanic_review::schedule=debug")
            .env("NO_COLOR", "1")
            .current_dir(self.dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let found = tokio::task::spawn_blocking(move || {
            let mut seen = Vec::new();
            while let Ok(line) = rx.recv_timeout(Duration::from_secs(30)) {
                if line.contains(needle) {
                    return Ok(line);
                }
                seen.push(line);
            }
            Err(seen)
        })
        .await
        .unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        found.unwrap_or_else(|seen| panic!("no `{needle}` line; output:\n{}", seen.join("\n")))
    }
}

/// Replaces the number after `key` on its line with `value`.
fn replace_number(text: &str, key: &str, value: u64) -> String {
    text.lines()
        .map(|line| match line.strip_prefix(key) {
            Some(_) => format!("{key}{value}"),
            None => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_drafts_a_requested_review() {
    let w = world().await;
    let line = w.serve_until("drafted").await;
    assert!(
        line.contains("url=https://github.com/org/repo/pull/7"),
        "{line}"
    );
    assert!(line.contains("Renames a line."), "{line}");
    assert!(line.contains("unanchored=1"), "{line}");

    let env = std::fs::read_to_string(w.fake.join("env")).unwrap();
    for token in ["t0ken", "leak1", "leak2"] {
        assert!(!env.contains(token), "the agent saw a GitHub token:\n{env}");
    }

    let store = Store::open(&w.data.join("state.db")).unwrap();
    assert_eq!(
        store
            .listed_pending_drafts("me", None, false, &SkipRules::default())
            .unwrap(),
        3
    );
    let drafts = store.drafts(1).unwrap();
    assert_eq!(drafts[0].kind, "summary");
    assert!(!drafts[1].unanchored);
    assert!(drafts[2].unanchored);
    assert!(!w.data.join("worktrees/1").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_debounced_across_a_restart_is_still_reviewed() {
    let w = world().await;
    // The first process sees the request but stops before the review is due.
    w.set_quiet_secs(3600);
    w.serve_until("review requested at").await;
    let store = Store::open(&w.data.join("state.db")).unwrap();
    assert_eq!(queued(&store), 0);

    // After a restart the request is standing, not new, and still reviewed.
    w.set_quiet_secs(0);
    w.serve_until("drafted").await;

    // Once reviewed, another restart doesn't review the same head again.
    w.serve_until("already has a review").await;
    let key = PrKey {
        repo: RepoName::new("org", "repo"),
        number: 7,
    };
    assert_eq!(store.review_runs(&key).unwrap().len(), 1);
    assert_eq!(
        store
            .listed_pending_drafts("me", None, false, &SkipRules::default())
            .unwrap(),
        3
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_reviews_hold_runs_until_turned_off() {
    let w = world().await;
    // The flag turns the setting on in the config file.
    let line = w
        .serve_with_until(&["--manual-reviews"], "review held")
        .await;
    assert!(
        line.contains("url=https://github.com/org/repo/pull/7"),
        "{line}"
    );
    assert!(
        !w.fake.join("env").exists(),
        "claude ran despite --manual-reviews"
    );
    let text = std::fs::read_to_string(&w.config).unwrap();
    assert!(text.contains("manual_reviews = true"), "{text}");
    let store = Store::open(&w.data.join("state.db")).unwrap();
    assert_eq!(queued(&store), 1);

    // Without the flag it's still on, from the config.
    w.serve_until("review held").await;
    assert!(!w.fake.join("env").exists());

    // Held runs are still queued, so a start with it off runs them.
    std::fs::write(
        &w.config,
        text.replace("manual_reviews = true", "manual_reviews = false"),
    )
    .unwrap();
    w.serve_until("drafted").await;
    assert!(w.fake.join("env").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn sanic_review_review_starts_a_held_review() {
    let w = world().await;
    // A head still being checked for `.claude` changes isn't started.
    w.serve_with_until(&["--manual-reviews"], "checked for `.claude` changes")
        .await;
    let output = Command::new(env!("CARGO_BIN_EXE_sanic-review"))
        .args(["review", "https://github.com/org/repo/pull/7", "--data-dir"])
        .arg(&w.data)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    // Still under manual reviews, serve picks the request up and runs
    // just that review.
    let line = w.serve_with_until(&["--manual-reviews"], "drafted").await;
    assert!(
        line.contains("url=https://github.com/org/repo/pull/7"),
        "{line}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_stops_serve_cancels_a_running_review_and_requeues_it() {
    for sig in ["-INT", "-TERM", "-HUP"] {
        stopped_by(sig).await;
    }
}

async fn stopped_by(sig: &str) {
    let w = world().await;
    // The agent hangs, as a long review would.
    std::fs::write(w.fake.join("hang"), "").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_sanic-review"))
        .arg("serve")
        // Any free port, so tests running at once don't collide.
        .args(["--port", "0"])
        .arg("--config")
        .arg(&w.config)
        .arg("--data-dir")
        .arg(&w.data)
        .env("GITHUB_TOKEN", "t0ken")
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let pid_file = w.fake.join("pid");
    let begun = std::time::Instant::now();
    while !pid_file.exists() {
        assert!(
            begun.elapsed() < Duration::from_secs(30),
            "the review never started"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let agent = std::fs::read_to_string(&pid_file).unwrap();
    let signal = |sig: &str, pid: &str| {
        Command::new("kill")
            .args([sig, pid])
            .status()
            .unwrap()
            .success()
    };
    assert!(signal(sig, &child.id().to_string()));

    let begun = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            begun.elapsed() < Duration::from_secs(8),
            "serve waited on the review"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(status.success(), "{status}");
    let lines: Vec<String> = rx.try_iter().collect();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("cancelling 1 running review")
                && l.contains("https://github.com/org/repo/pull/7")),
        "{}",
        lines.join("\n")
    );
    assert!(!signal("-0", agent.trim()), "the agent outlived serve");
    let store = Store::open(&w.data.join("state.db")).unwrap();
    assert_eq!(queued(&store), 1);
    assert!(!w.data.join("worktrees/1").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_serve_started_by_nohup_outlives_its_terminal() {
    let w = world().await;
    std::fs::write(w.fake.join("hang"), "").unwrap();
    // `exec`, so it's the process that's signalled.
    let mut serve = Command::new("sh")
        .args(["-c", "trap '' HUP; exec \"$@\"", "sh"])
        .arg(env!("CARGO_BIN_EXE_sanic-review"))
        .args(["serve", "--port", "0", "--config"])
        .arg(&w.config)
        .arg("--data-dir")
        .arg(&w.data)
        .env("GITHUB_TOKEN", "t0ken")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = serve.id().to_string();
    until("the review started", || w.fake.join("pid").exists()).await;
    let kill = |sig: &str| Command::new("kill").args([sig, &pid]).status().unwrap();
    assert!(kill("-HUP").success());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(serve.try_wait().unwrap().is_none());
    assert!(kill("-TERM").success());
    assert!(serve.wait().unwrap().success());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_ends_its_agent_and_removes_its_worktree_when_its_stopped() {
    let w = world().await;
    w.serve_until("drafted").await;
    std::fs::write(w.fake.join("hang"), "").unwrap();
    let pid_file = w.fake.join("pid");
    for sig in ["-TERM", "-HUP"] {
        let _ = std::fs::remove_file(&pid_file);
        let mut chat = Command::new(env!("CARGO_BIN_EXE_sanic-review"))
            .args(["chat", "1", "--config"])
            .arg(&w.config)
            .arg("--data-dir")
            .arg(&w.data)
            .env("GITHUB_TOKEN", "t0ken")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        until("the chat started", || {
            std::fs::read_to_string(&pid_file).is_ok_and(|pid| pid.ends_with('\n'))
        })
        .await;
        let agent = std::fs::read_to_string(&pid_file).unwrap();
        assert!(w.data.join("worktrees/1").exists());
        let kill = |sig: &str, pid: &str| {
            let sent = Command::new("kill").args([sig, pid]).status();
            sent.unwrap().success()
        };
        assert!(kill(sig, &chat.id().to_string()));
        chat.wait().unwrap();
        assert!(!kill("-0", agent.trim()), "the agent outlived the chat");
        assert!(!w.data.join("worktrees/1").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_resumes_the_session_in_the_reviews_worktree() {
    let w = world().await;
    w.serve_until("drafted").await;
    let chat = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_sanic-review"))
            .arg("chat")
            .args(extra)
            .arg("--config")
            .arg(&w.config)
            .arg("--data-dir")
            .arg(&w.data)
            .env("GITHUB_TOKEN", "t0ken")
            .env("MISE_GITHUB_TOKEN", "leak1")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let worktree = w.data.join("worktrees/1");

    let output = chat(&["https://github.com/org/repo/pull/7"]);
    assert!(output.status.success(), "{output:?}");
    let cwd = std::fs::read_to_string(w.fake.join("cwd")).unwrap();
    assert_eq!(Path::new(cwd.trim()), worktree);
    let args = std::fs::read_to_string(w.fake.join("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    for flag in ["--restricted", "--strict-mcp-config"] {
        assert!(args.contains(&flag), "{args:?}");
    }
    assert!(
        args.windows(2).any(|a| a == ["--resume", "sess-9"]),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|a| a == ["--tools", "Read,Grep,Glob,Agent,Skill"]),
        "{args:?}"
    );
    assert!(!args.contains(&"-p"), "{args:?}");
    let env = std::fs::read_to_string(w.fake.join("env")).unwrap();
    for token in ["t0ken", "leak1"] {
        assert!(!env.contains(token), "the agent saw a GitHub token:\n{env}");
    }
    assert!(!worktree.exists(), "the chat's worktree outlived it");

    // A worktree already there means a chat may be open: refused.
    std::fs::create_dir_all(&worktree).unwrap();
    let output = chat(&["1"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("another chat of run 1 may be open"),
        "{stderr}"
    );
    std::fs::remove_dir(&worktree).unwrap();

    // Printing the command leaves the worktree for it, until --cleanup.
    let output = chat(&["--print-command", "1"]);
    assert!(output.status.success(), "{output:?}");
    let line = String::from_utf8(output.stdout).unwrap();
    assert!(
        line.starts_with(&format!("cd {} && env -u GITHUB_TOKEN", worktree.display())),
        "{line}"
    );
    assert!(line.contains(" -u MISE_GITHUB_TOKEN "), "{line}");
    assert!(worktree.join("lib.rs").exists());
    assert!(chat(&["--cleanup", "1"]).status.success());
    assert!(!worktree.exists());
}

/// Seeing the warning as it starts would be too late.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_starts_past_a_claude_warning_only_if_you_say_so() {
    let w = world().await;
    w.serve_until("drafted").await;
    let key = PrKey::parse_url("https://github.com/org/repo/pull/7").unwrap();
    let mut store = Store::open(&w.data.join("state.db")).unwrap();
    let reviewed = store.review_runs(&key).unwrap().remove(0);
    let page = store.pr_page(&key).unwrap().unwrap();
    let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
    store
        .record_check(&key, &page.base_sha, &reviewed.head_sha, Ok(&found))
        .unwrap();
    let chat = |extra: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_sanic-review"))
            .args(["chat", &key.url()])
            .args(extra)
            .arg("--config")
            .arg(&w.config)
            .arg("--data-dir")
            .arg(&w.data)
            .env("GITHUB_TOKEN", "t0ken")
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("is held for .claude"), "{stderr}");
        (output.status.success(), stderr)
    };
    let started = w.fake.join("cwd");
    std::fs::remove_file(&started).unwrap();
    let (went, said) = chat(&[]);
    assert!(!went && said.contains("--past-hold"), "{said}");
    assert!(!started.exists() && !w.data.join("worktrees/1").exists());

    let (went, said) = chat(&["--past-hold"]);
    assert!(went && started.exists(), "{said}");
    // It starts nothing, so it has nothing to ask.
    let (went, said) = chat(&["--print-command"]);
    assert!(went, "{said}");
}

#[allow(
    clippy::too_many_lines,
    reason = "one review, and its chat as what it may read shrinks"
)]
#[tokio::test(flavor = "multi_thread")]
async fn a_review_and_its_chat_read_only_their_profiles_directories() {
    let w = world().await;
    let private = Mock::given(Looking)
        .respond_with(AllPublic(false))
        .mount_as_scoped(&w.server)
        .await;
    let checkout = |name: &str| {
        let dir = w.dir.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("lib.rs"), name).unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", name]);
        let bare = w.dir.path().join(format!("github/quodlibetor/{name}.git"));
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        git(&dir, &["push", "-q", bare.to_str().unwrap(), "main"]);
        let url = format!("https://github.com/quodlibetor/{name}.git");
        git(&dir, &["remote", "add", "origin", &url]);
        // Only on disk, so no agent may be given it.
        std::fs::write(dir.join(".env"), "SECRET").unwrap();
        let head = git(&dir, &["rev-parse", "HEAD"]);
        let references = w.data.join("references/quodlibetor").join(name);
        (dir, references.join(head))
    };
    let (own, own_snapshot) = checkout("tornado");
    let (others, others_snapshot) = checkout("chaos-emeralds");
    let notes = w.dir.path().join("notes");
    let shared = w.dir.path().join("shared");
    for dir in [&notes, &shared] {
        std::fs::create_dir(dir).unwrap();
    }
    let text = std::fs::read_to_string(&w.config).unwrap();
    let text = text
        .replace(
            "[runner]\n",
            &format!("[runner]\nread_paths = [{shared:?}]\n"),
        )
        .replace(
            "repos = [{ github = \"org\" }]",
            &format!("read_paths = [{notes:?}]\nrepos = [{{ github = \"org\" }}, {own:?}]"),
        );
    std::fs::write(
        &w.config,
        format!("{text}\n[profile.other]\nrepos = [{others:?}]\n"),
    )
    .unwrap();
    let assert_dirs = |who: &str| {
        let args = std::fs::read_to_string(w.fake.join("args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        let given = |dir: &Path| {
            args.windows(2)
                .any(|a| a[0] == "--add-dir" && Path::new(a[1]) == dir)
        };
        assert!(given(&own_snapshot) && given(&notes), "{who}: {args:?}");
        assert!(!given(&own), "{who} got the live checkout: {args:?}");
        for dir in [&others, &others_snapshot] {
            assert!(!given(dir), "{who} got another profile's: {args:?}");
        }
        assert!(!given(&shared), "{who} got the runner's too: {args:?}");
        assert!(own_snapshot.join("lib.rs").is_file());
        assert!(!own_snapshot.join(".env").exists());
    };
    let chat = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_sanic-review"))
            .args(["chat", "1"])
            .args(args)
            .arg("--config")
            .arg(&w.config)
            .arg("--data-dir")
            .arg(&w.data)
            .env("GITHUB_TOKEN", "test")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let said = String::from_utf8(output.stderr).unwrap();
        (String::from_utf8(output.stdout).unwrap(), said)
    };

    w.serve_until("drafted").await;
    assert_dirs("the review");
    std::fs::remove_file(w.fake.join("args")).unwrap();

    let (_, said) = chat(&[]);
    assert_dirs("the chat");
    assert!(!said.contains("warning"), "{said}");
    let (line, _) = chat(&["--print-command"]);
    assert!(line.contains(own_snapshot.to_str().unwrap()), "{line}");
    chat(&["--cleanup"]);

    // Nor is a chat given it once GitHub can't say that the PR isn't public.
    drop(private);
    let (line, said) = chat(&["--print-command"]);
    chat(&["--cleanup"]);
    assert!(!line.contains("references/"), "{line}");
    assert!(
        said.contains("couldn't ask GitHub") && said.contains("warning"),
        "{said}"
    );

    // Out of the profile, it isn't given, and the chat says what its
    // session may quote.
    let without = text.replace(&format!(", {own:?}]"), "]");
    assert_ne!(without, text);
    std::fs::write(&w.config, without).unwrap();
    let (line, said) = chat(&["--print-command"]);
    assert!(!line.contains("references/"), "{line}");
    assert!(
        said.contains("warning") && said.contains("quodlibetor/tornado"),
        "{said}"
    );
}

/// A chat goes on in its run's session, so what it's given joins the run's
/// record. One that may edit is given nothing.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_chat_may_read_is_recorded_with_its_run() {
    let w = world().await;
    w.serve_until("drafted").await;
    let notes = w.dir.path().canonicalize().unwrap().join("notes");
    std::fs::create_dir(&notes).unwrap();
    let text = std::fs::read_to_string(&w.config).unwrap();
    let dotted = notes.join("../notes");
    let text = text.replace(
        "[runner]\n",
        &format!("[runner]\nread_paths = [{dotted:?}]\n"),
    );
    std::fs::write(&w.config, text).unwrap();
    for (edits, recorded) in [(true, vec![]), (false, vec![notes])] {
        for args in [&["--print-command", "--allow-edits"][..], &["--cleanup"]] {
            let args = &args[..if edits { args.len() } else { 1 }];
            let status = Command::new(env!("CARGO_BIN_EXE_sanic-review"))
                .args(["chat", "1", "--config"])
                .arg(&w.config)
                .arg("--data-dir")
                .arg(&w.data)
                .args(args)
                .status();
            assert!(status.unwrap().success());
        }
        let store = Store::open(&w.data.join("state.db")).unwrap();
        assert_eq!(store.given_read_paths(1).unwrap(), Some(recorded));
    }
}

/// Answers which of the repositories asked for are public: all or none.
struct AllPublic(bool);

impl wiremock::Respond for AllPublic {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let visibility = if self.0 { "PUBLIC" } else { "PRIVATE" };
        let asked = &body["variables"];
        let part = |key: String| asked[key].as_str().unwrap().to_owned();
        let data: serde_json::Map<_, _> = (0..asked.as_object().unwrap().len() / 2)
            .map(|i| {
                let name = format!("{}/{}", part(format!("o{i}")), part(format!("n{i}")));
                let seen = json!({ "nameWithOwner": name, "visibility": visibility });
                (format!("p{i}"), seen)
            })
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
    }
}

/// A lookup of repositories' visibility.
struct Looking;

impl Match for Looking {
    fn matches(&self, request: &Request) -> bool {
        String::from_utf8_lossy(&request.body).contains("{ nameWithOwner visibility }")
    }
}

/// `serve` fetches every profile's reference repositories as it starts, not
/// only those a run needs.
#[tokio::test(flavor = "multi_thread")]
async fn serve_fetches_reference_repositories_as_it_starts() {
    let w = world().await;
    let text = std::fs::read_to_string(&w.config).unwrap();
    let other = "\n[profile.other]\nrepos = [{ github = \"quodlibetor/tornado\" }]\n";
    std::fs::write(&w.config, text + other).unwrap();
    let bare = w.dir.path().join("github/quodlibetor/tornado.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare", "-b", "main"]);
    let work = w.dir.path().join("github/work");
    git(&work, &["push", "-q", bare.to_str().unwrap(), "HEAD:main"]);
    let head = git(&work, &["rev-parse", "HEAD"]);
    w.serve_until("went through the reference repositories")
        .await;
    let snapshot = w.data.join("references/quodlibetor/tornado").join(head);
    assert!(snapshot.join("lib.rs").is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relative_data_dir_still_reviews() {
    let w = world().await;
    // serve runs in the world's directory, so `data` is the same place as
    // `w.data`, but git and claude run elsewhere.
    let line = w
        .serve_with_data_dir_until(&[], OsStr::new("data"), "drafted")
        .await;
    assert!(
        line.contains("url=https://github.com/org/repo/pull/7"),
        "{line}"
    );
    let store = Store::open(&w.data.join("state.db")).unwrap();
    assert_eq!(
        store
            .listed_pending_drafts("me", None, false, &SkipRules::default())
            .unwrap(),
        3
    );
    assert!(!w.data.join("worktrees/1").exists());
}

/// Every run queued, held or not.
fn queued(store: &Store) -> u32 {
    let counts = store.run_counts(|_, _| false).unwrap();
    counts.queued + counts.held
}

/// Whatever `serve` is asked to run, stopped with the test.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl World {
    /// Starts `serve` with an agent that hangs, and waits for that agent.
    async fn serve_a_hanging_review(&self) -> Running {
        let pid = self.fake.join("pid");
        let _ = std::fs::remove_file(&pid);
        std::fs::write(self.fake.join("hang"), "").unwrap();
        let serve = self.serve();
        until("the review started", || pid.exists()).await;
        serve
    }

    /// Starts `serve`, which logs to `fake/log`.
    fn serve(&self) -> Running {
        let serve = Command::new(env!("CARGO_BIN_EXE_sanic-review"))
            .args(["serve", "--port", "0", "--config"])
            .arg(&self.config)
            .arg("--data-dir")
            .arg(&self.data)
            .env("GITHUB_TOKEN", "t0ken")
            .env("NO_COLOR", "1")
            .stdout(std::fs::File::create(self.fake.join("log")).unwrap())
            .spawn()
            .unwrap();
        Running(serve)
    }

    /// Has whatever checks out from `repo`'s mirror wait until this is
    /// dropped.
    fn busy_mirror(&self, repo: &str) -> std::fs::File {
        let lock = self.data.join(format!("mirrors/{repo}.git.lock"));
        let lock = std::fs::File::options().write(true).open(lock).unwrap();
        lock.lock().unwrap();
        lock
    }

    /// Keeps run 1's worktree from being removed until this is dropped.
    fn stuck_worktree(&self) -> Stuck {
        let dir = self.data.join("worktrees/1/stuck");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("file"), "").unwrap();
        allow(&dir, 0o500);
        Stuck(dir)
    }

    /// Runs `sanic-review chat 1` with `args`.
    fn chat(&self, args: &[&str]) -> Command {
        let mut chat = Command::new(env!("CARGO_BIN_EXE_sanic-review"));
        chat.args(["chat", "1", "--config"])
            .arg(&self.config)
            .arg("--data-dir")
            .arg(&self.data)
            .args(args)
            .env("GITHUB_TOKEN", "t0ken")
            .stdin(Stdio::null());
        chat
    }

    /// Asks the dashboard of the `serve` that [`World::serve_a_hanging_review`]
    /// started for `method path`; what it answers.
    fn dashboard(&self, method: &str, path: &str, form: &str) -> String {
        use std::io::{Read as _, Write as _};

        let log = std::fs::read_to_string(self.fake.join("log")).unwrap();
        let line = log
            .lines()
            .find(|line| line.contains("dashboard listening"))
            .unwrap();
        let (_, at) = line.split_once("http://").unwrap();
        let (host, _) = at.split_once('/').unwrap();
        let mut stream = std::net::TcpStream::connect(host).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{form}",
            form.len()
        )
        .unwrap();
        let mut said = String::new();
        stream.read_to_string(&mut said).unwrap();
        said
    }

    /// Opens PR `number` in `repo`, which [`World::push`] made: `file` on top
    /// of its branch. GitHub answers for it, once asked. Its head.
    async fn open(&self, repo: &str, number: u32, file: &str) -> String {
        let work = self.dir.path().join("github/work");
        let base = git(&work, &["rev-parse", "HEAD"]);
        let path = work.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "new").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "change"]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        let remote = self.dir.path().join(format!("github/{repo}.git"));
        let to = format!("HEAD:refs/pull/{number}/head");
        git(&work, &["push", "-q", remote.to_str().unwrap(), &to]);
        git(&work, &["reset", "-q", "--hard", &base]);
        let (owner, name) = repo.split_once('/').unwrap();
        graphql(
            json!({ "variables": { "owner": owner, "name": name, "number": number } }),
            json!({ "data": { "repository": {
                "nameWithOwner": repo, "visibility": "PRIVATE",
                "defaultBranchRef": { "target": { "oid": base } },
                "pullRequest": {
                    "state": "OPEN", "title": "Spin faster", "author": { "login": "tails" },
                    "baseRefName": "main", "headRefOid": head, "baseRefOid": base
                }
            }}}),
        )
        .mount(&self.server)
        .await;
        head
    }

    /// Makes `github/<repo>.git`, holding `lib.rs`; its commit.
    fn push(&self, repo: &str) -> String {
        let bare = self.dir.path().join(format!("github/{repo}.git"));
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        let work = self.dir.path().join("github/work");
        git(&work, &["push", "-q", bare.to_str().unwrap(), "HEAD:main"]);
        git(&work, &["rev-parse", "HEAD"])
    }

    /// Adds `keys` to `[profile.p]`.
    fn set_profile(&self, keys: &str) {
        let text = std::fs::read_to_string(&self.config).unwrap();
        let text = text.replace("[profile.p]\n", &format!("[profile.p]\n{keys}\n"));
        std::fs::write(&self.config, text).unwrap();
    }
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let begun = std::time::Instant::now();
    while !done() {
        assert!(begun.elapsed() < Duration::from_secs(30), "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// [`ask_server`], of `run`'s own.
fn ask_bridge(
    w: &World,
    run: i64,
    requests: &[serde_json::Value],
) -> (Vec<serde_json::Value>, String, Running) {
    ask_server(&w.data.join(format!("runs/{run}/mcp.json")), requests)
}

/// Starts the MCP server that the `--mcp-config` file `config` names, as
/// Claude Code does, and sends it `requests`, which each have an `id`; its
/// answers by that, and all it said.
fn ask_server(
    config: &Path,
    requests: &[serde_json::Value],
) -> (Vec<serde_json::Value>, String, Running) {
    use std::io::Write as _;

    let config = std::fs::read_to_string(config).unwrap();
    assert!(!config.contains("t0ken"));
    let config: serde_json::Value = serde_json::from_str(&config).unwrap();
    let server = &config["mcpServers"]["sanic"];
    let args = server["args"].as_array().unwrap();
    let mut bridge = Command::new(server["command"].as_str().unwrap())
        .args(args.iter().map(|arg| arg.as_str().unwrap()))
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = bridge.stdin.take().unwrap();
    for request in requests {
        writeln!(stdin, "{request}").unwrap();
    }
    let mut stdout = BufReader::new(bridge.stdout.take().unwrap());
    let mut said = String::new();
    for _ in requests {
        stdout.read_line(&mut said).unwrap();
    }
    let mut answers: Vec<serde_json::Value> = said
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    answers.sort_by_key(|answer| answer["id"].as_u64());
    // Its input closing ends it.
    drop(stdin);
    (answers, said, Running(bridge))
}

fn call(id: u64, repo: &str) -> serde_json::Value {
    let params = json!({ "name": "checkout_repo", "arguments": { "repo": repo } });
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params })
}

fn call_pr(id: u64, repo: &str, pr: u32) -> serde_json::Value {
    let mut call = call(id, repo);
    call["params"]["arguments"]["pr"] = json!(pr);
    call
}

/// What a tool call's answer holds.
fn content(answer: &serde_json::Value) -> serde_json::Value {
    let text = answer["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

/// GitHub's code search finds `lib.rs` of `quodlibetor/tornado` at `commit`, and
/// of a repository it wasn't asked to look in.
async fn code_to_find(w: &World, commit: &str) {
    let item = |repo: &str| {
        json!({
            "path": "lib.rs",
            "html_url": format!("https://github.com/{repo}/blob/{commit}/lib.rs"),
            "repository": { "full_name": repo },
            "text_matches": [{ "property": "content", "fragment": format!("spin of {repo}") }]
        })
    };
    Mock::given(method("GET"))
        .and(path("/search/code"))
        .and(query_param("q", "spin repo:quodlibetor/tornado user:org"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 2, "incomplete_results": false,
            "items": [item("chaos/emeralds"), item("quodlibetor/tornado")]
        })))
        .mount(&w.server)
        .await;
}

/// The one repository a search of [`code_to_find`] gives the agent.
fn only_what_was_found(answer: &serde_json::Value) -> String {
    let found = content(answer);
    assert_eq!(found["results"].as_array().unwrap().len(), 1, "{found}");
    assert_eq!(
        found["results"][0]["fragments"][0],
        "spin of quodlibetor/tornado"
    );
    assert!(!answer.to_string().contains("emeralds"));
    found["results"][0]["repo"].as_str().unwrap().to_owned()
}

/// The real bridge against the real `serve`.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_agent_finds_and_checks_a_repository_out_through_the_bridge() {
    let w = world().await;
    let commit = w.push("quodlibetor/tornado");
    code_to_find(&w, &commit).await;
    let head = w.open("quodlibetor/tornado", 3, "sonic.rs").await;
    w.open("quodlibetor/tornado", 4, ".claude/skills/x/SKILL.md")
        .await;
    w.set_profile("reach = [\"quodlibetor/tornado\"]");
    Mock::given(Looking)
        .respond_with(AllPublic(false))
        .mount(&w.server)
        .await;
    let mut serve = w.serve_a_hanging_review().await;
    let args = std::fs::read_to_string(w.fake.join("args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    let extra = w.data.join("extra/1");
    for (flag, value) in [
        ("--mcp-config", w.data.join("runs/1/mcp.json")),
        ("--add-dir", extra.clone()),
    ] {
        let value = value.to_str().unwrap();
        assert!(args.windows(2).any(|a| a == [flag, value]), "{args:?}");
    }
    let tools = "mcp__sanic__search_code,mcp__sanic__checkout_repo";
    assert!(args.iter().any(|arg| arg.ends_with(tools)), "{args:?}");

    let hello = json!({ "id": 1, "method": "initialize", "params": {} });
    let requests = [
        hello,
        json!({ "id": 2, "method": "tools/list" }),
        call(3, "quodlibetor/tornado"),
        call(4, "elsewhere/rings"),
        call_pr(5, "quodlibetor/tornado", 3),
        call_pr(6, "quodlibetor/tornado", 4),
        json!({ "id": 7, "method": "tools/call", "params":
                { "name": "search_code", "arguments": { "query": "spin" } } }),
    ];
    let (answers, said, mut bridge) = ask_bridge(&w, 1, &requests);
    assert!(!said.contains("t0ken"));
    assert_eq!(answers[0]["result"]["serverInfo"]["name"], "sanic");
    let tools = answers[1]["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|tool| &tool["name"]).collect();
    assert_eq!(names, ["search_code", "checkout_repo"]);
    let found = only_what_was_found(&answers[6]);
    let given = content(&answers[2]);
    assert_eq!(given["commit"], commit, "{given}");
    let path = Path::new(given["path"].as_str().unwrap());
    assert!(path.starts_with(&extra) && path.join("lib.rs").is_file());
    assert_eq!(answers[3]["result"]["isError"], true);
    assert_eq!(content(&answers[3])["code"], "not_in_reach");
    let pull = content(&answers[4]);
    assert_eq!(
        (&pull["commit"], &pull["author"]),
        (&json!(head), &json!("tails"))
    );
    let pulled = Path::new(pull["path"].as_str().unwrap());
    assert!(pulled.starts_with(&extra) && pulled.join("sonic.rs").is_file());
    assert_eq!(content(&answers[5])["code"], "claude_hold");
    assert!(!said.contains(".claude/skills"), "{said}");
    until("the bridge ended", || {
        bridge.0.try_wait().unwrap().is_some()
    })
    .await;
    let store = Store::open(&w.data.join("state.db")).unwrap();
    let asked = store.run_checkouts(1).unwrap();
    assert_eq!(
        asked
            .iter()
            .filter(|asked| asked.reference.at.is_some())
            .count(),
        2
    );

    let searched = store.run_searches(1).unwrap();
    assert_eq!((searched[0].given, searched[0].dropped), (1, 1));

    // What a search finds is what a checkout takes.
    let again = ask_bridge(&w, 1, &[call(1, &found)]).0;
    assert_eq!(content(&again[0])["path"], given["path"]);

    // Killed, it leaves the checkout and its socket. The next one removes the
    // first and takes over the second.
    let agent = std::fs::read_to_string(w.fake.join("pid")).unwrap();
    serve.0.kill().unwrap();
    serve.0.wait().unwrap();
    let _ = Command::new("kill").args(["-KILL", agent.trim()]).status();
    assert!(path.exists() && w.data.join("mcp/serve.sock").exists());
    let gone = ask_bridge(&w, 1, &[call(1, "quodlibetor/tornado")]).0;
    assert_eq!(content(&gone[0])["code"], "serve_unavailable");

    let mut serve = w.serve_a_hanging_review().await;
    assert!(!path.exists());
    let again = ask_bridge(&w, 1, &[call(1, "quodlibetor/tornado")]).0;
    assert_eq!(content(&again[0])["commit"], commit);
    assert!(path.exists());

    let serving = serve.0.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-INT", &serving])
            .status()
            .unwrap()
            .success()
    );
    until("serve stopped", || serve.0.try_wait().unwrap().is_some()).await;
    assert!(!extra.exists());
    assert!(!w.data.join("mcp/serve.sock").exists());
}

/// A regeneration's agent asks as itself, and gets a directory of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_regenerations_agent_asks_through_the_bridge_too() {
    let w = world().await;
    let commit = w.push("quodlibetor/tornado");
    w.set_profile("reach = [\"quodlibetor/tornado\"]");
    Mock::given(Looking)
        .respond_with(AllPublic(false))
        .mount(&w.server)
        .await;
    w.serve_until("drafted").await;

    // Nothing starts an agent until it's asked to.
    let serve = {
        let started = w.serve_a_hanging_review();
        let asked = async {
            let log = w.fake.join("log");
            until("the dashboard is up", || {
                std::fs::read_to_string(&log).is_ok_and(|log| log.contains("dashboard listening"))
            })
            .await;
            let revise = "/pr/org/repo/7/runs/1/regenerate";
            let page = w.dashboard("GET", revise, "");
            let (_, token) = page.split_once("name=\"csrf\" value=\"").unwrap();
            let (token, _) = token.split_once('"').unwrap();
            let form = format!("csrf={token}&instruction=Look+at+tornado.");
            let said = w.dashboard("POST", revise, &form);
            assert!(said.starts_with("HTTP/1.1 303"), "{said}");
        };
        tokio::join!(started, asked).0
    };
    let args = std::fs::read_to_string(w.fake.join("args")).unwrap();
    assert!(args.contains("--resume") && args.contains("checkout_repo"));
    let (answers, ..) = ask_bridge(&w, 2, &[call(1, "quodlibetor/tornado")]);
    let given = content(&answers[0]);
    assert_eq!(given["commit"], commit, "{given}");
    let path = Path::new(given["path"].as_str().unwrap());
    assert!(path.starts_with(w.data.join("extra/2")) && path.join("lib.rs").is_file());
    let extra = w.data.join("extra/2");
    assert!(args.lines().any(|arg| Path::new(arg) == extra), "{args}");
    // The run it revises is over.
    let over = ask_bridge(&w, 1, &[call(1, "quodlibetor/tornado")]).0;
    assert_eq!(content(&over[0])["code"], "run_over");
    drop(serve);
    let agent = std::fs::read_to_string(w.fake.join("pid")).unwrap();
    let _ = Command::new("kill").args(["-KILL", agent.trim()]).status();
}

/// Both sides of a resumed session, through the real bridge: what the review's
/// agent asked for is where the regeneration's prompt says.
#[tokio::test(flavor = "multi_thread")]
async fn a_regenerations_agent_has_what_the_reviews_asked_for() {
    let w = world().await;
    let commit = w.push("quodlibetor/tornado");
    let pushed = w.open("quodlibetor/tornado", 3, "sonic.rs").await;
    w.set_profile("reach = [\"quodlibetor/tornado\"]");
    Mock::given(Looking)
        .respond_with(AllPublic(false))
        .mount(&w.server)
        .await;
    let serve = w.serve_a_hanging_review().await;
    let asked = [
        call(1, "quodlibetor/tornado"),
        call_pr(2, "quodlibetor/tornado", 3),
    ];
    let had = ask_bridge(&w, 1, &asked).0;
    let had = [content(&had[0]), content(&had[1])];
    std::fs::remove_file(w.fake.join("hang")).unwrap();
    let db = w.data.join("state.db");
    let status = |run| Store::open(&db).unwrap().run(run).unwrap().unwrap().status;
    until("the review was over", || status(1) == "succeeded").await;
    assert!(!w.data.join("extra/1").exists());

    // The branch moves on before the regeneration.
    let work = w.dir.path().join("github/work");
    let was = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["commit", "-q", "--allow-empty", "-m", "on"]);
    let latest = w.push("quodlibetor/tornado");
    git(&work, &["reset", "-q", "--hard", &was]);
    std::fs::remove_file(w.fake.join("pid")).unwrap();
    std::fs::write(w.fake.join("hang"), "").unwrap();
    let revise = "/pr/org/repo/7/runs/1/regenerate";
    let page = w.dashboard("GET", revise, "");
    let (_, token) = page.split_once("name=\"csrf\" value=\"").unwrap();
    let (token, _) = token.split_once('"').unwrap();
    let form = format!("csrf={token}&instruction=Look+again.");
    let busy = w.busy_mirror("quodlibetor/tornado");
    let said = w.dashboard("POST", revise, &form);
    assert!(said.starts_with("HTTP/1.1 303"), "{said}");
    // It has the session's worktree path from before it gets anything back.
    let place = w.data.join("worktrees/1.lock");
    until("the regeneration took its place", || place.exists()).await;
    let chat = w.chat(&["--print-command"]).output().unwrap();
    let said = String::from_utf8(chat.stderr).unwrap();
    assert!(said.contains("a review or regeneration that"), "{said}");
    let cleanup = w.chat(&["--cleanup"]).output().unwrap();
    assert!(!cleanup.status.success());
    drop(busy);
    until("the regeneration started", || w.fake.join("pid").exists()).await;

    let prompt = std::fs::read_to_string(w.data.join("runs/2/prompt.md")).unwrap();
    for (had, commit) in had.iter().zip([&commit, &pushed]) {
        assert_eq!(had["commit"], **commit);
        for field in ["path", "diff_path"] {
            let Some(old) = had[field].as_str() else {
                continue;
            };
            let new = old.replace("/extra/1/", "/extra/2/");
            assert!(prompt.contains(&new), "{new}: {prompt}");
            assert!(!Path::new(old).exists() && Path::new(&new).exists());
        }
        assert!(prompt.contains(had["path"].as_str().unwrap()), "{prompt}");
    }
    // Asking again gets what's there now.
    let again = content(&ask_bridge(&w, 2, &asked[..1]).0[0]);
    assert_eq!(again["commit"], latest);
    assert_eq!(again["previous"]["commit"], commit);
    std::fs::remove_file(w.fake.join("hang")).unwrap();
    until("the regeneration was over", || status(2) == "succeeded").await;
    assert!(!w.data.join("extra/2").exists());
    drop(serve);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_can_keep_its_agents_from_asking() {
    let w = world().await;
    w.set_profile("agent_github = false");
    w.serve_until("drafted").await;
    let args = std::fs::read_to_string(w.fake.join("args")).unwrap();
    assert!(!args.contains("--mcp-config") && !args.contains("checkout_repo` checks"));
    assert!(args.contains("--strict-mcp-config"));
    assert!(
        !args
            .lines()
            .any(|arg| arg.contains("mcp__sanic") && arg.contains("Read,"))
    );
    assert!(!w.data.join("runs/1/mcp.json").exists());
}

/// How many tools the server that `config` names lists, and its answer to a
/// checkout.
fn list_and_ask(config: &Path) -> (usize, serde_json::Value) {
    let asked = [
        json!({ "id": 1, "method": "tools/list" }),
        call(2, "quodlibetor/tornado"),
    ];
    let (answers, said, _bridge) = ask_server(config, &asked);
    assert!(!said.contains("t0ken"), "{said}");
    let tools = answers[0]["result"]["tools"].as_array().unwrap().len();
    (tools, content(&answers[1]))
}

/// A chat's own agent, through the real bridge, as `serve` comes and goes.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_asks_through_the_bridge_whenever_theres_a_serve() {
    let w = world().await;
    let commit = w.push("quodlibetor/tornado");
    w.set_profile("reach = [\"quodlibetor/tornado\"]");
    Mock::given(Looking)
        .respond_with(AllPublic(false))
        .mount(&w.server)
        .await;
    let serve = w.serve_a_hanging_review().await;
    let had = ask_bridge(&w, 1, &[call(1, "quodlibetor/tornado")]).0;
    let had = content(&had[0]);
    std::fs::remove_file(w.fake.join("hang")).unwrap();
    let db = w.data.join("state.db");
    let done = || Store::open(&db).unwrap().run(1).unwrap().unwrap().status == "succeeded";
    until("the review was over", done).await;
    drop(serve);

    // It starts, and gets what the review had, with no `serve`.
    let printed = w.chat(&["--print-command"]).output().unwrap();
    assert!(printed.status.success(), "{printed:?}");
    let line = String::from_utf8(printed.stdout).unwrap();
    let config = w.data.join("runs/1/chat.json");
    let extra = w.data.join("runs/1/chat");
    let named = [
        format!("--mcp-config {}", config.display()),
        format!("--add-dir {}", w.data.join("runs/1").display()),
        "mcp__sanic__search_code,mcp__sanic__checkout_repo".into(),
        extra.join("given-back.md").display().to_string(),
    ];
    for part in &named {
        assert!(line.contains(part), "{part}: {line}");
    }
    let told = std::fs::read_to_string(extra.join("given-back.md")).unwrap();
    let old = had["path"].as_str().unwrap();
    let new = old.replace("/extra/1/", "/runs/1/chat/");
    assert!(told.contains(old) && told.contains(&new), "{told}");
    assert!(Path::new(&new).join("lib.rs").is_file());

    let (tools, gone) = list_and_ask(&config);
    assert_eq!((tools, &gone["code"]), (2, &json!("serve_unavailable")));
    let why = gone["message"].as_str().unwrap();
    assert!(why.contains("Ask the reviewer to start"), "{why}");

    // Each `serve` leaves an open chat's files where they are, and knows them.
    for _ in 0..2 {
        let _serve = w.serve();
        let up = || std::fs::read_to_string(w.fake.join("log"));
        until("the dashboard is up", || {
            up().is_ok_and(|log| log.contains("dashboard listening"))
        })
        .await;
        until("the socket is there", || {
            list_and_ask(&config).1["code"] != "serve_unavailable"
        })
        .await;
        let given = list_and_ask(&config).1;
        assert_eq!(
            (&given["path"], &given["commit"]),
            (&json!(new), &json!(commit))
        );
        // What the dashboard has you paste is what that printed.
        let page = w.dashboard("GET", "/pr/org/repo/7", "");
        let tools = named[..3].iter().all(|part| page.contains(part.as_str()));
        assert!(tools, "{page}");
    }
    let _serve = w.serve();
    until("the socket is there", || {
        list_and_ask(&config).1["code"] != "serve_unavailable"
    })
    .await;
    // One whose files can't be removed is over all the same.
    let stuck = w.stuck_worktree();
    let cleanup = w.chat(&["--cleanup"]).output().unwrap();
    let said = String::from_utf8(cleanup.stderr).unwrap();
    assert!(
        !cleanup.status.success() && said.contains("couldn't remove"),
        "{said}"
    );
    assert_eq!(list_and_ask(&config).1["code"], "chat_over");
    assert_eq!(Store::open(&db).unwrap().open_chats().unwrap().len(), 1);
    drop(stuck);
    assert!(w.chat(&["--cleanup"]).status().unwrap().success());
    assert!(Store::open(&db).unwrap().open_chats().unwrap().is_empty());
    assert!(!extra.exists() && !w.data.join("worktrees/1").exists());
    until("the chat was over", || {
        list_and_ask(&config).1["code"] == "chat_over"
    })
    .await;
}

/// Interrupted at any point before its agent starts, a chat leaves nothing in
/// the way of the next.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_interrupted_as_it_gets_ready_leaves_nothing() {
    let w = world().await;
    w.push("quodlibetor/tornado");
    w.set_profile("reach = [\"quodlibetor/tornado\"]");
    Mock::given(Looking)
        .respond_with(AllPublic(false))
        .mount(&w.server)
        .await;
    let serve = w.serve_a_hanging_review().await;
    ask_bridge(&w, 1, &[call(1, "quodlibetor/tornado")]);
    std::fs::remove_file(w.fake.join("hang")).unwrap();
    let db = w.data.join("state.db");
    let done = || Store::open(&db).unwrap().run(1).unwrap().unwrap().status == "succeeded";
    until("the review was over", done).await;
    drop(serve);

    let worktree = w.data.join("worktrees/1");
    let open = || !Store::open(&db).unwrap().open_chats().unwrap().is_empty();
    // As it checks the worktree out, and as it gets back what its session had.
    for (repo, there) in [("org/repo", false), ("quodlibetor/tornado", true)] {
        let busy = w.busy_mirror(repo);
        let mut chat = Running(w.chat(&["--print-command"]).spawn().unwrap());
        until("the chat was getting ready", || {
            open() && worktree.join(".git").exists() == there
        })
        .await;
        let id = chat.0.id().to_string();
        let killed = Command::new("kill").args(["-INT", &id]).status();
        assert!(killed.unwrap().success());
        until("the chat ended", || chat.0.try_wait().unwrap().is_some()).await;
        assert!(!worktree.exists() && !w.data.join("runs/1/chat").exists());
        assert!(!open());
        drop(busy);
    }
    assert!(w.chat(&["--print-command"]).status().unwrap().success());
    assert!(w.chat(&["--cleanup"]).status().unwrap().success());
}

/// The first was killed as it got ready, and the second can't ask, so only the
/// first is on record.
#[tokio::test(flavor = "multi_thread")]
async fn serve_cleaning_up_after_a_killed_chat_leaves_the_next_ones_worktree() {
    let w = world().await;
    w.serve_until("drafted").await;
    let db = w.data.join("state.db");
    let open = || Store::open(&db).unwrap().open_chats().unwrap().len();
    let busy = w.busy_mirror("org/repo");
    let mut killed = Running(w.chat(&[]).spawn().unwrap());
    until("the chat was on record", || open() == 1).await;
    killed.0.kill().unwrap();
    killed.0.wait().unwrap();
    drop(busy);

    w.set_profile("agent_github = false");
    assert!(w.chat(&["--print-command"]).status().unwrap().success());
    let edited = w.data.join("worktrees/1/edited");
    std::fs::write(&edited, "").unwrap();
    let _serve = w.serve();
    until("`serve` cleaned up", || open() == 0).await;
    assert!(edited.exists());
}

/// It has only searches, and `serve` holds it to that. Nothing takes an open
/// chat's place or its files.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_that_may_edit_checks_nothing_out_and_keeps_its_place() {
    let w = world().await;
    w.set_profile("reach = [\"quodlibetor/tornado\"]");
    w.serve_until("drafted").await;
    let config = w.data.join("runs/1/chat.json");
    let serve = w.serve();
    std::fs::write(w.fake.join("hang"), "").unwrap();
    let _ = std::fs::remove_file(w.fake.join("pid"));
    let mut chat = Running(w.chat(&["--allow-edits"]).spawn().unwrap());
    until("the chat started", || w.fake.join("pid").exists()).await;
    let args = std::fs::read_to_string(w.fake.join("args")).unwrap();
    assert!(
        args.contains("Edit,Write,mcp__sanic__search_code\n"),
        "{args}"
    );
    assert!(!args.contains("--add-dir"), "{args}");
    let up = || list_and_ask(&config).1["code"] != "serve_unavailable";
    until("the socket is there", up).await;
    let (tools, refused) = list_and_ask(&config);
    assert_eq!((tools, &refused["code"]), (1, &json!("not_in_this_chat")));

    let second = w.chat(&[]).output().unwrap();
    assert!(
        String::from_utf8(second.stderr)
            .unwrap()
            .contains("may be open")
    );
    let cleanup = w.chat(&["--cleanup"]).output().unwrap();
    assert!(
        String::from_utf8(cleanup.stderr)
            .unwrap()
            .contains("still open")
    );
    // What it can't remove as it ends stays on record for `serve`.
    let stuck = w.stuck_worktree();
    std::fs::remove_file(w.fake.join("hang")).unwrap();
    until("the chat ended", || chat.0.try_wait().unwrap().is_some()).await;
    assert!(!w.data.join("runs/1/chat").exists() && w.data.join("worktrees/1").exists());
    assert_eq!(list_and_ask(&config).1["code"], "chat_over");
    let open = || Store::open(&w.data.join("state.db")).unwrap().open_chats();
    assert_eq!(open().unwrap().len(), 1);
    drop(stuck);
    drop(serve);
    let _serve = w.serve();
    until("`serve` removed it", || open().unwrap().is_empty()).await;
    assert!(!w.data.join("worktrees/1").exists());
}

/// A directory whose files can't be removed, until this is dropped.
struct Stuck(std::path::PathBuf);

impl Drop for Stuck {
    fn drop(&mut self) {
        allow(&self.0, 0o700);
    }
}

fn allow(dir: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode));
}

/// The PR's page says what a run's agent went without, which the agent
/// itself isn't told by name.
#[tokio::test(flavor = "multi_thread")]
async fn a_runs_page_says_what_its_agent_went_without() {
    let w = world().await;
    w.push("quodlibetor/tornado");
    let text = std::fs::read_to_string(&w.config).unwrap();
    let org = "repos = [{ github = \"org\" }";
    assert!(text.contains(org));
    let named = format!("{org}, {{ github = \"quodlibetor/tornado\" }}");
    std::fs::write(&w.config, text.replace(org, &named)).unwrap();
    Mock::given(Looking)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": {
            "p0": { "nameWithOwner": "org/repo", "visibility": "PUBLIC" },
            "p1": { "nameWithOwner": "quodlibetor/tornado", "visibility": "PRIVATE" },
        }})))
        .mount(&w.server)
        .await;
    let output = w.fake.join("output.jsonl");
    let init = json!({ "type": "system", "subtype": "init",
        "mcp_servers": [{ "name": "sanic", "status": "failed" }] });
    let answer = std::fs::read_to_string(&output).unwrap();
    std::fs::write(&output, format!("{init}\n{answer}")).unwrap();

    let serve = w.serve_a_hanging_review().await;
    let db = w.data.join("state.db");
    let context = || Store::open(&db).unwrap().run_context(1).unwrap();
    assert!(context().narrowed);
    assert_eq!(context().withheld[0].to_string(), "quodlibetor/tornado");
    std::fs::remove_file(w.fake.join("hang")).unwrap();
    until("the review was over", || {
        Store::open(&db).unwrap().run(1).unwrap().unwrap().status == "succeeded"
    })
    .await;
    let page = w.dashboard("GET", "/pr/org/repo/7", "");
    for said in [
        "Context it had: public repositories only, no tools<",
        "The agent had no tools</b>",
        "Left out, which the agent wasn't told by name</h3><ul><li>\
         <a href=\"https://github.com/quodlibetor/tornado\"",
        "connect to them (failed)",
    ] {
        assert!(page.contains(said), "{said}: {page}");
    }
    for file in ["system.md", "prompt.md"] {
        let told = std::fs::read_to_string(w.data.join("runs/1").join(file)).unwrap();
        assert!(!told.contains("quodlibetor/tornado"), "{file}: {told}");
    }
    drop(serve);
}

#[cfg(feature = "critique")]
#[path = "review/critique.rs"]
mod critique;
