//! `sanic-review critique` against a fake `claude`, from the built binary.
#![cfg(feature = "critique")]
// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use sanic_core::{
    pr::{PrKey, PrSnapshot},
    repo::RepoName,
    run::{ReviewRequest, ReviewResult, ReviewTrigger, Verdict},
};
use sanic_store::Store;
use serde_json::{Value, json};
use tempfile::TempDir;

/// A `claude` that saves how it was called and answers with `answer.jsonl`,
/// once `hang` is gone.
fn fake_claude(dir: &Path) -> PathBuf {
    std::fs::create_dir(dir).unwrap();
    let script = dir.join("claude");
    let text = format!(
        "#!/bin/sh\nd='{}'\nprintf '%s\\n' \"$@\" > \"$d/args\"\npwd > \"$d/cwd\"\n\
         env > \"$d/env\"\ncat > \"$d/stdin\"\n\
         while [ -e \"$d/hang\" ]; do sleep 0.05; done\ncat \"$d/answer.jsonl\"\n",
        dir.display()
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A `serve`'s data directory with a finished review, run 1.
struct World {
    dir: TempDir,
    fake: PathBuf,
    data: PathBuf,
}

fn key() -> PrKey {
    PrKey {
        repo: RepoName::new("quodlibetor", "tornado"),
        number: 7,
    }
}

fn snapshot() -> PrSnapshot {
    PrSnapshot {
        stack: None,
        key: key(),
        title: "Spin faster".into(),
        body: String::new(),
        url: key().url(),
        author: "tails".into(),
        head_sha: "h1".into(),
        base_sha: "b".into(),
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

impl World {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let fake = dir.path().join("fake");
        let claude = fake_claude(&fake);
        let data = dir.path().join("data");
        let config = format!(
            "[runner]\nclaude = \"{}\"\n[profile.p]\neffort = \"high\"\n\
             repos = [{{ github = \"quodlibetor\" }}]\n",
            claude.display()
        );
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let world = Self { dir, fake, data };
        let mut store = world.store();
        store.record_whole(&snapshot(), "me", "p", &[]).unwrap();
        drop(store);
        world.review("h1", Some("sess-1"));
        let files = world.data.join("runs/1");
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("system.md"), "Read the whole diff first.").unwrap();
        std::fs::write(files.join("prompt.md"), "Review it.").unwrap();
        let transcript = [
            json!({ "type": "system", "subtype": "init", "session_id": "sess-1",
                "model": "claude-of-the-review", "claude_code_version": "2.1" }),
            json!({ "type": "assistant", "message": { "content": [
                { "type": "tool_use", "id": "a", "name": "Grep", "input": { "pattern": "(" } }] } }),
            json!({ "type": "user", "message": { "content": [
                { "type": "tool_result", "tool_use_id": "a", "is_error": true,
                  "content": "ripgrep: unclosed group" }] } }),
            json!({ "type": "result", "num_turns": 3, "duration_ms": 5000, "total_cost_usd": 1.5 }),
        ];
        let lines: Vec<_> = transcript.iter().map(Value::to_string).collect();
        std::fs::write(files.join("transcript.jsonl"), lines.join("\n")).unwrap();
        world.answer(&json!([]));
        world
    }

    fn store(&self) -> Store {
        Store::open(&self.data.join("state.db")).unwrap()
    }

    /// Records a review of `head` that's done, with a session or without.
    fn review(&self, head: &str, session: Option<&str>) -> i64 {
        let mut store = self.store();
        let run = store.queue_review(&ReviewRequest {
            key: key(),
            author: "tails".into(),
            profile: "p".into(),
            head_sha: head.into(),
            base_sha: "b".into(),
            trigger: ReviewTrigger::Requested,
        });
        let run = run.unwrap().unwrap().id;
        store.claim_run(run).unwrap();
        let result = ReviewResult {
            summary: "Fine.".into(),
            summary_note: None,
            verdict: Verdict::Comment,
            comments: vec![],
            session_id: session.map(Into::into),
            transcript_path: "t".into(),
            resumed_from: None,
        };
        store.finish_review(run, &result).unwrap();
        run
    }

    /// What the agent says when it's asked.
    fn answer(&self, items: &Value) {
        let result = json!({ "type": "result", "subtype": "success", "is_error": false,
            "session_id": "fork", "num_turns": 1, "duration_ms": 2000, "total_cost_usd": 1.75,
            "structured_output": { "items": items } });
        std::fs::write(self.fake.join("answer.jsonl"), format!("{result}\n")).unwrap();
    }

    fn critiques(&self) -> PathBuf {
        self.dir.path().join("critiques")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sanic-review"));
        command
            .arg("critique")
            .args(args)
            .arg("--config")
            .arg(self.dir.path().join("config.toml"))
            .arg("--data-dir")
            .arg(&self.data)
            .arg("--critiques-dir")
            .arg(self.critiques())
            .env("GITHUB_TOKEN", "t0ken")
            .env("HOME", self.dir.path())
            .env("NO_COLOR", "1")
            .stdin(Stdio::null());
        command
    }

    fn critique(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// What `--json` printed, a line for each target.
    fn json(&self, args: &[&str]) -> (Option<i32>, Vec<Value>) {
        let output = self.critique(&[args, &["--json"]].concat());
        let said = String::from_utf8(output.stdout).unwrap();
        let lines = said.lines().map(|l| serde_json::from_str(l).unwrap());
        (output.status.code(), lines.collect())
    }

    fn args(&self) -> Vec<String> {
        let args = std::fs::read_to_string(self.fake.join("args")).unwrap();
        args.split('\n').map(str::to_owned).collect()
    }
}

/// Every file under `dir`, with what's in it.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() && !path.is_symlink() {
            found.extend(files(&path));
            found.insert(path, Vec::new());
        } else {
            let bytes = std::fs::read(&path).unwrap_or_default();
            found.insert(path, bytes);
        }
    }
    found
}

fn an_item() -> Value {
    json!({ "kind": "tool_problem", "what_happened": "It broke.\u{202e}\u{1b}[2J",
        "evidence": [{ "source": "tool", "quote": "ripgrep:  unclosed group" }],
        "did_instead": "Read it all.", "want": null, "cost": "extra_work" })
}

#[test]
fn a_past_reviews_agent_is_asked_without_tools_in_a_fork() {
    let w = World::new();
    w.answer(&json!([an_item()]));
    let before = files(&w.data);
    let (code, said) = w.json(&["1"]);
    assert_eq!((code, said.len()), (Some(0), 1));
    let said = &said[0];
    assert_eq!(files(&w.data), before, "`serve`'s data directory changed");

    let args = w.args();
    let after = |flag: &str| {
        let at = args.iter().position(|a| a == flag);
        at.map(|at| args[at + 1].as_str())
    };
    for (flag, value) in [
        ("--tools", ""),
        ("--allowedTools", ""),
        ("--resume", "sess-1"),
        ("--model", "claude-of-the-review"),
        ("--effort", "high"),
        ("--append-system-prompt", "Read the whole diff first."),
    ] {
        assert_eq!(after(flag), Some(value), "{flag}");
    }
    assert!(args.iter().any(|a| a == "--fork-session"));
    for flag in ["--add-dir", "--mcp-config", "--plugin-dir"] {
        assert_eq!(after(flag), None, "{flag}");
    }
    let env = std::fs::read_to_string(w.fake.join("env")).unwrap();
    assert!(!env.contains("t0ken"));
    let asked = std::fs::read_to_string(w.fake.join("stdin")).unwrap();
    assert!(asked.starts_with("The review is finished"), "{asked}");
    let dir = w.critiques().join("1");
    let cwd = std::fs::read_to_string(w.fake.join("cwd")).unwrap();
    let question = dir.join("question").canonicalize().unwrap();
    assert_eq!(Path::new(cwd.trim()), question);

    let expected = json!({
        "status": "done", "source": "run", "run": 1, "aware": null, "chatted": false,
        "pr": "https://github.com/quodlibetor/tornado/pull/7", "profile": "p",
        "model": "claude-of-the-review", "claude_code": "2.1", "effort": "high",
    });
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(&said[key], value, "{key}");
    }
    assert_eq!(said["review"]["verdict"], "comment");
    assert_eq!(said["feedback"]["untrusted"], true);
    let item = &said["feedback"]["items"][0];
    assert_eq!(item["check"], "found");
    assert_eq!(item["evidence"][0]["place"]["line"], 3);
    let measured = &said["measured"];
    assert_eq!(measured["failures"][0]["unmentioned"], false);
    assert_eq!(measured["review"]["turns"], 3);
    assert_eq!(measured["question"]["estimated_cost_usd"], 0.25);
    let written = std::fs::read_to_string(dir.join("critique.json")).unwrap();
    assert_eq!(&serde_json::from_str::<Value>(&written).unwrap(), said);
    let mode = std::fs::metadata(w.critiques()).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o700);
    assert!(!w.critiques().join("1.lock").exists());
}

#[test]
fn what_the_agent_says_is_marked_and_cleaned_to_read() {
    let w = World::new();
    w.answer(&json!([an_item()]));
    let output = w.critique(&["1"]);
    let said = String::from_utf8(output.stdout).unwrap();
    let untrusted = said.find("untrusted").unwrap();
    assert!(untrusted < said.find("It broke.").unwrap(), "{said}");
    assert!(!said.contains(['\u{202e}', '\u{1b}']), "{said:?}");
    for part in [
        "transcript.jsonl:3 (Grep)",
        "critique.json",
        "1 of 1 critiqued",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    // As JSON, it's all there, but nothing a terminal would act on.
    let output = w.critique(&["1", "--json"]);
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(!said.contains(['\u{202e}', '\u{1b}']), "{said:?}");
    let said: Value = serde_json::from_str(&said).unwrap();
    let item = &said["feedback"]["items"][0];
    assert_eq!(item["what_happened"], "It broke.\u{202e}\u{1b}[2J");
    let written = std::fs::read_to_string(w.critiques().join("2/critique.json")).unwrap();
    assert!(!written.contains(['\u{202e}', '\u{1b}']), "{written:?}");
    assert!(written.contains("\\u202e"), "{written:?}");
    let written: Value = serde_json::from_str(&written).unwrap();
    let happened = &written["feedback"]["items"][0]["what_happened"];
    assert!(happened.as_str().unwrap().contains('\u{202e}'));
}

#[test]
fn nothing_to_report_is_a_result_like_any() {
    let w = World::new();
    let (code, said) = w.json(&["1"]);
    assert_eq!(code, Some(0));
    assert_eq!(said[0]["status"], "done");
    assert_eq!(said[0]["feedback"]["items"], json!([]));
    assert_eq!(said[0]["measured"]["failures"][0]["unmentioned"], true);
    let read = String::from_utf8(w.critique(&["1"]).stdout).unwrap();
    assert!(read.contains("Nothing got in the agent's way"), "{read}");
    assert!(read.contains("unmentioned"), "{read}");
}

#[test]
fn a_run_that_cant_be_asked_is_refused_and_the_rest_go_on() {
    let w = World::new();
    let without = w.review("h2", None).to_string();
    let gone = w.review("h3", Some("sess-3")).to_string();
    let queued = {
        let mut store = w.store();
        let request = store.review_request(&key()).unwrap().unwrap();
        let run = store.queue_review(&ReviewRequest {
            head_sha: "h4".into(),
            ..request
        });
        run.unwrap().unwrap().id.to_string()
    };
    let (code, said) = w.json(&[&without, &gone, &queued, "99", "1"]);
    assert_eq!(code, Some(1));
    for (said, why) in said.iter().zip([
        "no session",
        "system prompt is gone",
        "still queued",
        "no such run",
    ]) {
        assert_eq!(said["status"], "refused");
        assert!(said["error"].as_str().unwrap().contains(why), "{said}");
        assert_eq!(said["dir"], Value::Null);
        assert_eq!(said["feedback"]["items"], Value::Null);
    }
    assert_eq!(said[4]["status"], "done");
    assert!(w.critiques().join("1").exists() && !w.critiques().join("2").exists());
}

#[test]
fn a_question_that_fails_still_gives_what_was_measured() {
    let w = World::new();
    std::fs::write(w.fake.join("answer.jsonl"), "").unwrap();
    let (code, said) = w.json(&["1"]);
    assert_eq!((code, &said[0]["status"]), (Some(1), &json!("failed")));
    assert_eq!(said[0]["measured"]["review"]["turns"], 3);
    assert_eq!(said[0]["feedback"]["items"], Value::Null);

    let gone = json!({ "type": "result", "subtype": "error_during_execution", "is_error": true,
        "num_turns": 0, "errors": ["No conversation found with session ID: sess-1"] });
    std::fs::write(w.fake.join("answer.jsonl"), gone.to_string()).unwrap();
    let (_, said) = w.json(&["1"]);
    let why = said[0]["error"].as_str().unwrap();
    assert!(why.contains("no longer has the review's session"), "{why}");
}

/// It has another schema than this build's.
#[test]
fn another_versions_database_is_refused_as_it_is() {
    let w = World::new();
    let db = w.data.join("state.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.pragma_update(None, "user_version", 3).unwrap();
    conn.close().unwrap();
    let before = files(&w.data);
    let (code, said) = w.json(&["1"]);
    assert_eq!((code, &said[0]["status"]), (Some(1), &json!("refused")));
    let why = said[0]["error"].as_str().unwrap();
    assert!(
        why.contains("schema version 3") && why.contains("PR's URL"),
        "{why}"
    );
    assert_eq!(files(&w.data), before);
}

/// `serve` has it open, so what's new may be only in the log beside it.
#[test]
fn a_run_serve_has_only_just_recorded_is_found() {
    let w = World::new();
    let store = w.store();
    let run = w.review("h2", Some("sess-2"));
    let files = w.data.join(format!("runs/{run}"));
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("system.md"), "x").unwrap();
    let init = json!({ "type": "system", "subtype": "init", "session_id": "sess-2" });
    std::fs::write(files.join("transcript.jsonl"), init.to_string()).unwrap();
    let (code, said) = w.json(&[&run.to_string()]);
    assert_eq!((code, &said[0]["run"]), (Some(0), &json!(run)));
    drop(store);
}

#[test]
fn a_run_that_had_a_chat_is_said_to_have() {
    let w = World::new();
    let mut store = w.store();
    let (chat, ()) = store.open_chat(1, 1, false, false, |_| Ok(())).unwrap();
    store.close_chat(chat.id).unwrap();
    drop(store);
    assert_eq!(w.json(&["1"]).1[0]["chatted"], true);
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < Duration::from_secs(30), "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_interrupted_question_ends_it_all() {
    let w = World::new();
    std::fs::write(w.fake.join("hang"), "").unwrap();
    let mut child = Running(
        w.command(&["1", "1", "--json"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    until("the agent was asked", || w.fake.join("stdin").exists());
    let id = child.0.id().to_string();
    let sent = Command::new("kill").args(["-INT", &id]).status();
    assert!(sent.unwrap().success());
    let mut said = String::new();
    let mut stdout = child.0.stdout.take().unwrap();
    std::io::Read::read_to_string(&mut stdout, &mut said).unwrap();
    assert_eq!(child.0.wait().unwrap().code(), Some(130));
    assert_eq!(said.lines().count(), 1, "{said}");
    let written = std::fs::read_to_string(w.critiques().join("1/critique.json")).unwrap();
    let written: Value = serde_json::from_str(&written).unwrap();
    assert_eq!(written["status"], "interrupted");
    assert!(!w.critiques().join("2").exists());
}

#[test]
fn wrong_arguments_start_nothing() {
    let w = World::new();
    for args in [&[][..], &["1", "nonsense"]] {
        assert_eq!(w.critique(args).status.code(), Some(2), "{args:?}");
    }
    assert!(!w.critiques().exists() && !w.fake.join("args").exists());
}
