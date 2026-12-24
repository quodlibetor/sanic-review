//! `critique` of a PR, against what `serve` does with the same one.

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use sanic_core::{
    hold::Finding,
    pr::{PrKey, PrSnapshot},
    repo::RepoName,
};
use sanic_store::Store;
use serde_json::{Value, json};
use wiremock::{
    Match, Mock, Request, Respond, ResponseTemplate,
    matchers::{body_partial_json, method},
};

use super::{AllPublic, Looking, Running, World, git, until, world};

const PR: &str = "https://github.com/org/repo/pull/7";

fn key() -> PrKey {
    PrKey::parse_url(PR).unwrap()
}

/// A `claude` that saves how it was called and answers, as `review` or as
/// `question`: only that goes on in a fork. A review waits while `hang` is
/// there.
fn fake_claude(dir: &Path) {
    let script = format!(
        "#!/bin/sh\nd='{}'\nas=review\n\
         for a in \"$@\"; do [ \"$a\" = --fork-session ] && as=question; done\n\
         env > \"$d/$as.env\"\nprintf '%s\\n' \"$@\" > \"$d/$as.args\"\ncat > \"$d/$as.stdin\"\n\
         if [ $as = review ] && [ -e \"$d/hang\" ]; then echo $$ > \"$d/pid\"; fi\n\
         while [ $as = review ] && [ -e \"$d/hang\" ]; do sleep 0.05; done\n\
         cat \"$d/$as.jsonl\"\n",
        dir.display()
    );
    std::fs::write(dir.join("claude"), script).unwrap();
    std::fs::set_permissions(dir.join("claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let review = std::fs::read_to_string(dir.join("output.jsonl")).unwrap();
    let init = json!({ "type": "system", "subtype": "init", "session_id": "sess-9",
        "model": "claude-of-the-review", "claude_code_version": "2.1" });
    std::fs::write(dir.join("review.jsonl"), format!("{init}\n{review}")).unwrap();
    let answer = json!({ "type": "result", "subtype": "success", "is_error": false,
        "session_id": "fork", "num_turns": 1, "duration_ms": 2000, "total_cost_usd": 0.25,
        "structured_output": { "items": [] } });
    std::fs::write(dir.join("question.jsonl"), format!("{answer}\n")).unwrap();
}

/// [`world`], whose agent can be asked, and with a `serve` that found nothing.
async fn asking() -> World {
    let w = world().await;
    fake_claude(&w.fake);
    std::fs::create_dir(&w.data).unwrap();
    drop(w.everyday());
    w
}

fn snapshot(key: PrKey) -> PrSnapshot {
    PrSnapshot {
        stack: None,
        title: "Rename a line".into(),
        body: String::new(),
        url: key.url(),
        key,
        author: "alice".into(),
        head_sha: "h".into(),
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

struct Bodies;

impl Match for Bodies {
    fn matches(&self, request: &Request) -> bool {
        String::from_utf8_lossy(&request.body).contains("\"C1\"")
    }
}

/// What GitHub calls `org/older` now.
struct Renamed(&'static str);

impl Respond for Renamed {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let name = match body["variables"]["n0"].as_str().unwrap() {
            "older" => self.0,
            name => name,
        };
        let seen = json!({ "nameWithOwner": format!("org/{name}"), "visibility": "PRIVATE" });
        ResponseTemplate::new(200).set_body_json(json!({ "data": { "p0": seen } }))
    }
}

impl World {
    /// `serve`'s database.
    fn everyday(&self) -> Store {
        Store::open(&self.data.join("state.db")).unwrap()
    }

    /// Has `serve` hold PR 7 of `org/<name>` for `.claude`.
    fn hold(&self, name: &str) {
        let key = PrKey {
            repo: RepoName::new("org", name),
            number: 7,
        };
        let found = [Finding::Path(".claude/x.md".into())];
        let mut store = self.everyday();
        let snapshot = snapshot(key.clone());
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        store.record_check(&key, "b", "h", Ok(&found)).unwrap();
    }

    fn critiques(&self) -> PathBuf {
        self.dir.path().join("critiques")
    }

    fn critique_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sanic-review"));
        command
            .args(["critique", "--json"])
            .args(args)
            .arg("--config")
            .arg(&self.config)
            .arg("--data-dir")
            .arg(&self.data)
            .arg("--critiques-dir")
            .arg(self.critiques())
            .env("GITHUB_TOKEN", "t0ken")
            .env("NO_COLOR", "1")
            // As when Claude Code runs it, whose session this isn't part of.
            .env("CLAUDECODE", "1")
            .env("CLAUDE_CODE_MESSAGING_TOKEN", "sesame")
            .env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "1234")
            .stdin(Stdio::null());
        command
    }

    /// Runs it off this thread, which GitHub answers on.
    async fn critique(&self, args: &[&str]) -> (Option<i32>, Vec<Value>) {
        let mut command = self.critique_command(args);
        command.stderr(Stdio::inherit());
        let output = tokio::task::spawn_blocking(move || command.output().unwrap());
        said(&output.await.unwrap())
    }

    /// Has GitHub answer for the PR with `changes` to it.
    async fn change_pr(&self, changes: Value) {
        let work = self.dir.path().join("github/work");
        let mut pr = json!({
            "number": 7, "title": "Rename a line", "url": PR, "isDraft": false,
            "headRefOid": git(&work, &["rev-parse", "HEAD"]),
            "baseRefOid": git(&work, &["rev-parse", "HEAD~1"]),
            "author": { "login": "alice" },
            "reviewRequests": { "nodes": [
                { "requestedReviewer": { "__typename": "User", "login": "me" } }
            ] },
            "reviews": { "nodes": [] }, "comments": { "nodes": [] },
            "reviewThreads": { "nodes": [] }
        });
        for (field, value) in changes.as_object().unwrap() {
            pr[field] = value.clone();
        }
        let answer = json!({ "data": { "p0": { "pullRequest": pr } } });
        let file = self.fake.join("pr.json");
        std::fs::write(&file, answer.to_string()).unwrap();
        Mock::given(body_partial_json(
            json!({ "variables": { "o0": "org", "n0": "repo", "k0": 7 } }),
        ))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(200).set_body_string(std::fs::read_to_string(&file).unwrap())
        })
        .with_priority(1)
        .mount(&self.server)
        .await;
    }

    /// Puts a head that adds `file` on the PR, which is `author`'s.
    async fn push_to_pr(&self, file: &str, author: &str) {
        let work = self.dir.path().join("github/work");
        let path = work.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "new").unwrap();
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "more"]);
        let remote = self.dir.path().join("github/org/repo.git");
        let to = "+HEAD:refs/pull/7/head";
        git(&work, &["push", "-q", remote.to_str().unwrap(), to]);
        let base = git(&work, &["rev-parse", "HEAD~2"]);
        self.change_pr(json!({ "baseRefOid": base, "author": { "login": author } }))
            .await;
    }

    /// How the last review was called, with `data` in it named alike whatever
    /// it is.
    fn called(&self, data: &Path) -> (String, String) {
        let read = |file: &str| {
            let text = std::fs::read_to_string(self.fake.join(file)).unwrap();
            let text = text.replace(data.to_str().unwrap(), "DATA");
            // When each snapshot was fetched ends its line.
            let lines = text
                .lines()
                .map(|line| match line.split_once(", fetched ") {
                    Some((snapshot, _)) => snapshot,
                    None => line,
                });
            lines.collect::<Vec<_>>().join("\n")
        };
        (read("review.args"), read("review.stdin"))
    }
}

fn said(output: &Output) -> (Option<i32>, Vec<Value>) {
    let said = String::from_utf8(output.stdout.clone()).unwrap();
    let lines = said.lines().map(|line| serde_json::from_str(line).unwrap());
    (output.status.code(), lines.collect())
}

fn names(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let mut names: Vec<_> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Told beforehand, the PR's agent has that after its profile's instructions, and
/// otherwise the same `args` and `brief`.
async fn differs_only_by_being_told(w: &World, args: &str, brief: &str) {
    let (code, said) = w.critique(&[PR, "--aware"]).await;
    assert_eq!((code, &said[0]["aware"]), (Some(0), &json!(true)));
    let dir = w.critiques().join("2");
    let (told, their_brief) = w.called(&dir);
    assert_eq!(their_brief, brief);
    let (before, rest) = told
        .split_once("\n\n# Instructions from DATA/critique.md\n\n")
        .unwrap();
    assert!(before.ends_with("Mind the rings."), "{before}");
    let (section, after) = rest.split_once("\n\n# ").unwrap();
    assert!(section.starts_with("After this review, you'll be asked"));
    assert!(
        section.trim_end().ends_with("their private notes."),
        "{section}"
    );
    assert_eq!(format!("{before}\n\n# {after}"), args);
    assert_eq!(
        names(&dir),
        ["critique.json", "mirrors", "question", "runs"]
    );
}

/// Its review is what `serve` gives an agent, and nothing it leaves could be
/// posted.
#[tokio::test(flavor = "multi_thread")]
async fn a_critiques_review_is_called_as_serves_is() {
    let w = asking().await;
    w.push("quodlibetor/tornado");
    w.push("quodlibetor/hyper");
    std::fs::write(w.dir.path().join("rules.md"), "Mind the rings.").unwrap();
    w.set_profile("instructions = [\"rules.md\"]\nreach = [\"quodlibetor/tornado\"]");
    let text = std::fs::read_to_string(&w.config).unwrap();
    let text = text.replace(
        "repos = [{ github = \"org\" }]",
        "repos = [{ github = \"org\" }, { github = \"quodlibetor/hyper\" }]",
    );
    std::fs::write(&w.config, text).unwrap();
    Mock::given(Looking)
        .respond_with(AllPublic(false))
        .mount(&w.server)
        .await;
    let comment = json!({ "id": "C1", "author": { "__typename": "User", "login": "tails" },
        "createdAt": "2026-03-01T00:00:00Z", "lastEditedAt": null, "url": format!("{PR}#c1") });
    w.change_pr(json!({ "comments": { "nodes": [comment] } }))
        .await;
    Mock::given(method("POST"))
        .and(Bodies)
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "bodies": [
                { "id": "C1", "body": "Faster than sound?", "lastEditedAt": null }] } })),
        )
        .with_priority(1)
        .mount(&w.server)
        .await;

    w.serve_until("drafted").await;
    let (args, brief) = w.called(&w.data);
    for given in [
        "Mind the rings.",
        "DATA/references/quodlibetor/hyper",
        "DATA/runs/1/mcp.json",
    ] {
        assert!(args.contains(given), "{given}:\n{args}");
    }
    assert!(brief.contains("Faster than sound?"), "{brief}");
    let seen = w.server.received_requests().await.unwrap().len();

    let everyday = names(&w.data);
    let (code, said) = w.critique(&[PR]).await;
    let dir = w.critiques().join("1");
    let (their_args, their_brief) = w.called(&dir);
    assert_eq!(their_args, args);
    assert_eq!(their_brief, brief);

    assert_eq!((code, said.len()), (Some(0), 1), "{said:?}");
    for file in ["review.env", "question.env"] {
        let env = std::fs::read_to_string(w.fake.join(file)).unwrap();
        for var in ["t0ken", "CLAUDECODE", "sesame"] {
            assert!(!env.contains(var), "{file}: {env}");
        }
        assert!(env.contains("CLAUDE_CODE_MAX_OUTPUT_TOKENS=1234"), "{env}");
    }
    let said = &said[0];
    for (field, value) in [
        ("status", json!("done")),
        ("source", json!("new")),
        ("pr", json!(PR)),
        ("aware", json!(false)),
        ("run", json!(null)),
        ("model", json!("claude-of-the-review")),
        ("overrides", json!([])),
        ("dir", json!(dir)),
    ] {
        assert_eq!(said[field], value, "{field}");
    }
    assert_eq!(said["review"]["status"], "succeeded");
    assert_eq!(said["review"]["drafts"].as_array().unwrap().len(), 3);
    assert_eq!(said["feedback"]["items"], json!([]));

    assert_eq!(
        names(&dir),
        ["critique.json", "mirrors", "question", "runs"]
    );
    assert_eq!(names(&w.critiques()), ["1", "mirrors", "numbers.lock"]);
    assert_eq!(names(&w.data), everyday);

    differs_only_by_being_told(&w, &args, &brief).await;
    let store = Store::open(&w.data.join("state.db")).unwrap();
    assert_eq!(store.review_runs(&key()).unwrap().len(), 1);
    let requests = w.server.received_requests().await.unwrap();
    assert!(requests.len() > seen);
    for request in &requests[seen..] {
        let body = String::from_utf8_lossy(&request.body);
        let reads = request.method == "GET"
            || (request.url.path() == "/graphql" && !body.contains("mutation"));
        assert!(reads, "{} {} {body}", request.method, request.url);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pr_is_critiqued_again_at_the_same_head_as_asked() {
    let w = asking().await;
    let (code, said) = w
        .critique(&[PR, PR, "--model", "claude-of-asked", "--effort", "max"])
        .await;
    assert_eq!((code, said.len()), (Some(0), 2), "{said:?}");
    assert_eq!(said[1]["overrides"], json!(["model", "effort"]));
    assert_eq!(said[1]["effort"], "max");
    assert_eq!(names(&w.critiques()), ["1", "2", "mirrors", "numbers.lock"]);
    let (args, _) = w.called(&w.data);
    for flags in [
        "\n--model\nclaude-of-asked\n",
        "\n--effort\nmax\n",
        "/critiques/2/",
    ] {
        assert!(args.contains(flags), "{flags}: {args}");
    }

    // A run's review is done, so nothing can be asked of it.
    for flags in [&["--effort", "low"][..], &["--model", "m"], &["--aware"]] {
        let args = [&[PR, "1"], flags].concat();
        let output = w.critique_command(&args).output().unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{said}");
        let why = format!("{} can't be used with run 1", flags[0]);
        assert!(
            said.contains(&why) && said.contains("already done"),
            "{said}"
        );
    }
    assert_eq!(names(&w.critiques()), ["1", "2", "mirrors", "numbers.lock"]);
}

/// `w` refuses the PR for `why` before any agent starts, and keeps nothing.
async fn refuses(w: &World, why: &str) {
    refuses_as(w, &[PR], why).await;
}

/// [`refuses`], as `args` ask for it.
async fn refuses_as(w: &World, args: &[&str], why: &str) {
    let (code, said) = w.critique(args).await;
    assert_eq!((code, said.len()), (Some(1), 1));
    assert_eq!(said[0]["status"], "refused", "{said:?}");
    let error = said[0]["error"].as_str().unwrap();
    assert!(error.contains(why), "{error}");
    assert_eq!(said[0]["dir"], json!(null));
    assert!(!w.fake.join("review.args").exists());
    assert_eq!(names(&w.critiques()), ["mirrors", "numbers.lock"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pr_that_reaches_claude_is_refused_unless_its_yours() {
    let w = asking().await;
    w.push_to_pr(".claude/skills/x/SKILL.md", "alice").await;
    refuses(&w, "its changes reach `.claude`").await;

    let w = asking().await;
    w.push_to_pr(".claude/skills/x/SKILL.md", "me").await;
    let (code, said) = w.critique(&[PR]).await;
    assert_eq!(code, Some(0), "{said:?}");
}

/// Its head may have been rewritten since `serve` found that.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_that_serve_holds_for_claude_is_refused() {
    let w = asking().await;
    w.push_to_pr(".claude/skills/x/SKILL.md", "alice").await;
    w.serve_until("found=1").await;
    let work = w.dir.path().join("github/work");
    git(&work, &["reset", "-q", "--hard", "HEAD~1"]);
    let remote = w.dir.path().join("github/org/repo.git");
    let to = "+HEAD:refs/pull/7/head";
    git(&work, &["push", "-q", remote.to_str().unwrap(), to]);
    w.change_pr(json!({})).await;
    refuses(&w, "its changes reach `.claude`").await;
}

/// Only you can say that there's no `serve`, and that gets past no hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_pr_is_refused_when_serves_holds_cant_be_read() {
    let own = async |w: &World| {
        w.change_pr(json!({ "author": { "login": "me" } })).await;
        let (code, said) = w.critique(&[PR]).await;
        assert_eq!(code, Some(0), "yours: {said:?}");
    };
    let none = [PR, "--no-serve"];
    let db = |w: &World| w.data.join("state.db");

    let w = asking().await;
    std::fs::remove_file(db(&w)).unwrap();
    refuses(&w, "`--no-serve`").await;
    let (code, said) = w.critique(&none).await;
    assert_eq!(code, Some(0), "{said:?}");
    own(&w).await;

    // One of another version, or that isn't a database at all.
    let w = asking().await;
    std::fs::write(db(&w), "rings").unwrap();
    refuses(&w, "couldn't be read").await;
    refuses_as(&w, &none, "couldn't be read").await;
    own(&w).await;

    let w = asking().await;
    w.hold("repo");
    refuses_as(&w, &none, "its changes reach `.claude`").await;

    let output = w.critique_command(&["1", "--no-serve"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_from_before_its_repository_was_renamed_still_counts() {
    let w = asking().await;
    w.hold("older");
    let why = "it couldn't be told whether it was held before its repository was renamed";
    refuses(&w, why).await;

    for (now, held) in [("repo", true), ("another", false)] {
        let w = asking().await;
        w.hold("older");
        Mock::given(Looking)
            .respond_with(Renamed(now))
            .mount(&w.server)
            .await;
        if held {
            refuses(&w, "its changes reach `.claude`").await;
        } else {
            let (code, said) = w.critique(&[PR]).await;
            assert_eq!(code, Some(0), "{said:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pr_that_cant_be_checked_or_reviewed_is_refused() {
    let w = asking().await;
    w.change_pr(json!({ "headRefOid": "0".repeat(40) })).await;
    refuses(&w, "checking its head for `.claude` changes failed").await;

    let w = asking().await;
    w.change_pr(json!({ "state": "CLOSED" })).await;
    refuses(&w, "closed").await;

    let w = asking().await;
    let text = std::fs::read_to_string(&w.config).unwrap();
    let text = text.replace("{ github = \"org\" }", "{ github = \"chaos\" }");
    std::fs::write(&w.config, text).unwrap();
    refuses(&w, "no profile covers it").await;
}

/// What stopped it may be what it's asked about.
#[tokio::test(flavor = "multi_thread")]
async fn the_agent_of_a_review_that_failed_is_asked_too() {
    let w = asking().await;
    let review = w.fake.join("review.jsonl");
    let init = std::fs::read_to_string(&review).unwrap();
    let init = init.lines().next().unwrap();
    let failed = json!({ "type": "result", "subtype": "error_max_turns", "is_error": true,
        "session_id": "sess-9" });
    std::fs::write(&review, format!("{init}\n{failed}\n")).unwrap();
    let (code, said) = w.critique(&[PR]).await;
    assert_eq!(code, Some(0), "{said:?}");
    assert_eq!(said[0]["review"]["status"], "failed");
    let asked = std::fs::read_to_string(w.fake.join("question.args")).unwrap();
    assert!(asked.contains("--resume\nsess-9\n"), "{asked}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_review_leaves_no_agent_and_no_checkout() {
    let w = asking().await;
    std::fs::write(w.fake.join("hang"), "").unwrap();
    let mut command = w.critique_command(&[PR, PR]);
    let child = command.stdout(Stdio::piped()).spawn().unwrap();
    let mut child = Running(child);
    let pid = w.fake.join("pid");
    until("the review started", || {
        std::fs::read_to_string(&pid).is_ok_and(|pid| pid.ends_with('\n'))
    })
    .await;
    let agent = std::fs::read_to_string(&pid).unwrap();
    let signal = |sig: &str, pid: &str| {
        let sent = Command::new("kill").args([sig, pid]).status();
        sent.unwrap().success()
    };
    assert!(signal("-INT", &child.0.id().to_string()));
    until("it stopped", || child.0.try_wait().unwrap().is_some()).await;
    assert_eq!(child.0.wait().unwrap().code(), Some(130));
    let line = std::io::read_to_string(child.0.stdout.take().unwrap()).unwrap();
    assert_eq!(line.lines().count(), 1, "{line}");
    let said: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(said["status"], "interrupted");
    assert!(!signal("-0", agent.trim()), "the agent outlived it");
    let left = names(&w.critiques().join("1"));
    assert_eq!(left, ["critique.json", "mirrors", "runs"]);
    let mirror = w.critiques().join("mirrors/org/repo.git/worktrees");
    assert!(!mirror.exists() || names(&mirror).is_empty());
}
