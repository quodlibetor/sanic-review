//! Review runs end to end, with a fake `claude` and a local git remote.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{
    collections::HashSet,
    future::pending,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use common::{key, remote};
use sanic_core::{
    authors::AuthorList,
    config::{Config, DependencySource, Effort, Reach, RunnerSettings},
    manual::OtherAuthors,
    repo::RepoName,
    run::{
        BaselineDraft, DraftRevision, Given, Lost, PrContext, QueuedRun, ReviewRequest,
        ReviewResult, ReviewTrigger, Revision, Verdict,
    },
};
use sanic_runner::{
    prompt::DEPENDENCY_TOOL,
    review::{AgentProfile, AgentTools, ReviewRunner, Reviewed, RunSettings},
    vcs::VcsResolver,
};
use serde_json::json;
use tempfile::TempDir;

/// Writes a `claude` stand-in that records how it was called into `dir`
/// and prints `output` as its `stream-json` transcript.
fn fake_claude(dir: &Path, script_body: &str, output: &str) -> PathBuf {
    std::fs::write(dir.join("output.jsonl"), output).unwrap();
    let script = dir.join("claude");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             d='{}'\n\
             printf '%s\\n' \"$@\" > \"$d/args\"\n\
             env > \"$d/env\"\n\
             pwd > \"$d/cwd\"\n\
             ls > \"$d/ls\"\n\
             cat > \"$d/stdin\"\n\
             {script_body}\n\
             cat \"$d/output.jsonl\"\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// The review a run answered with, rather than a revised draft.
fn review_result(reviewed: Reviewed) -> ReviewResult {
    match reviewed {
        Reviewed::Review { result, .. } => result,
        other => panic!("not a review: {other:?}"),
    }
}

fn transcript(result: &serde_json::Value) -> String {
    format!(
        "{}\n{}\n",
        json!({ "type": "system", "subtype": "init", "session_id": "sess-1" }),
        result
    )
}

fn success(structured: &serde_json::Value) -> String {
    transcript(&json!({
        "type": "result", "subtype": "success", "is_error": false,
        "session_id": "sess-1", "result": "done", "structured_output": structured
    }))
}

struct Setup {
    _remote: common::Remote,
    data: TempDir,
    fake: TempDir,
    runner: ReviewRunner,
    run: QueuedRun,
    settings: RunnerSettings,
    git_url: String,
}

impl Setup {
    fn settings(&self, profile: AgentProfile) -> RunSettings {
        RunSettings::new(profile, &self.settings, &self.git_url)
    }

    /// Runs `run`, whose agent nothing keeps from starting.
    async fn review(
        &self,
        run: &QueuedRun,
        ctx: &PrContext,
        settings: &RunSettings,
        cancel: impl Future<Output = ()>,
    ) -> color_eyre::Result<Option<Reviewed>> {
        let may_begin = || Ok(true);
        self.runner
            .review(run, ctx, settings, may_begin, cancel)
            .await
    }
}

fn setup(script_body: &str, output: &str, timeout: Duration) -> Setup {
    let remote = remote();
    let data = TempDir::new().unwrap();
    let fake = TempDir::new().unwrap();
    let settings = RunnerSettings {
        claude: fake_claude(fake.path(), script_body, output),
        max_concurrent: 1,
        timeout,
        manual_reviews: false,
        auto_review_authors: AuthorList::default(),
        other_authors: OtherAuthors::default(),
    };
    let runner = ReviewRunner::new(data.path());
    let git_url = remote.root.path().to_string_lossy().into_owned();
    let run = QueuedRun {
        id: 3,
        request: ReviewRequest {
            key: key(),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: remote.head.clone(),
            base_sha: remote.base.clone(),
            trigger: ReviewTrigger::Requested,
        },
        revision: None,
        resume: None,
        worktree: None,
        lineage: vec![],
        effort: None,
    };
    Setup {
        _remote: remote,
        data,
        fake,
        runner,
        run,
        settings,
        git_url,
    }
}

fn context() -> PrContext {
    PrContext {
        title: "Tweak lib".into(),
        body: "Check the second line.".into(),
        url: "https://github.com/org/repo/pull/7".into(),
        author: "alice".into(),
        threads: vec![],
        in_progress: None,
        viewer: "me".into(),
        from_drafts: HashSet::new(),
    }
}

fn profile(instructions: Vec<PathBuf>) -> AgentProfile {
    AgentProfile {
        instructions,
        procedure: vec![],
        skills: vec![],
        finders: None,
        model: Some("claude-sonnet-5".into()),
        effort: Effort::Medium,
        tools: ["Read", "Grep", "Glob"].map(String::from).into(),
        reference_repos: vec![],
        read_paths: vec![],
        reach: Reach::default(),
        private_reach_from_public: false,
        withheld: vec![],
        gone: vec![],
        agent_github: true,
        dependency_source: DependencySource::Never,
        trusted_bases: vec![],
        data_tools: vec![],
    }
}

/// The value `claude` was given after `flag`.
fn arg_after(args: &str, flag: &str) -> Option<String> {
    let mut lines = args.lines();
    lines.find(|l| *l == flag)?;
    lines.next().map(String::from)
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap()
}

#[tokio::test]
async fn a_procedures_finder_skill_is_pointed_at_the_runs_diff() {
    let output = success(&json!({
        "summary": "Fine.", "suggested_verdict": "none", "comments": []
    }));
    let s = setup("", &output, Duration::from_secs(30));
    let mut profile = profile(vec![]);
    profile.tools.push("Skill".into());
    profile.procedure.push(s.fake.path().to_owned());
    std::fs::write(s.fake.path().join("SKILL.md"), "Run `/code-review`.").unwrap();
    s.review(&s.run, &context(), &s.settings(profile), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    let run_dir = s.data.path().join("runs/3");
    let system = read(&run_dir, "system.md");
    let args = format!(
        "`medium The PR's diff is in {} and",
        run_dir.join("pr.diff").display()
    );
    assert!(system.contains(&args), "{system}");
}

#[tokio::test]
async fn an_agent_gets_packages_only_if_it_may_and_the_pr_has_a_lockfile() {
    let output = success(&json!({
        "summary": "Fine.", "suggested_verdict": "none", "comments": []
    }));
    let mut s = setup("", &output, Duration::from_secs(30));
    for (lockfile, may, has) in [
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        if lockfile {
            let github = Path::new(&s.git_url);
            let work = github.join("work");
            common::git(&work, &["checkout", "-q", "pr"]);
            s.run.request.head_sha = common::commit(&work, "Cargo.lock", &format!("# {may}\n"));
            let to = github.join("org/repo.git");
            let to = to.to_string_lossy();
            common::git(&work, &["push", "-q", &to, "pr:refs/pull/7/head"]);
        }
        let mut settings = s.settings(profile(vec![]));
        settings.tools = Some(AgentTools {
            program: "sanic-review".into(),
            data_dir: s.data.path().into(),
            dir: s.data.path().join("extra/3"),
            repositories: true,
            dependencies: may,
            data: vec![],
            failed: Arc::default(),
            waits: Arc::default(),
        });
        s.review(&s.run, &context(), &settings, pending())
            .await
            .unwrap()
            .expect("not cancelled");
        let args = read(s.fake.path(), "args");
        let allowed = arg_after(&args, "--allowedTools").unwrap();
        let run_dir = s.data.path().join("runs/3");
        let (system, mcp) = (read(&run_dir, "system.md"), read(&run_dir, "mcp.json"));
        let told = [
            allowed.contains(DEPENDENCY_TOOL),
            system.contains(DEPENDENCY_TOOL),
            mcp.contains("--dependencies"),
        ];
        assert_eq!(told, [has; 3], "lockfile: {lockfile}, may: {may}");
        assert!(allowed.contains("mcp__sanic__checkout_repo"));
    }
}

#[tokio::test]
async fn a_runs_own_effort_overrides_its_profiles() {
    let output = success(&json!({
        "summary": "Fine.", "suggested_verdict": "none", "comments": []
    }));
    let mut s = setup("", &output, Duration::from_secs(30));
    s.run.effort = Some(Effort::Xhigh);
    s.review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    let args = read(s.fake.path(), "args");
    assert_eq!(arg_after(&args, "--effort").as_deref(), Some("xhigh"));
}

#[tokio::test]
async fn the_profiles_skills_load_as_the_sanic_plugin() {
    let output = success(&json!({
        "summary": "Fine.", "suggested_verdict": "none", "comments": []
    }));
    let s = setup("", &output, Duration::from_secs(30));
    let skills = s.fake.path().join("skills");
    std::fs::create_dir_all(skills.join("lint")).unwrap();
    std::fs::write(skills.join("lint/SKILL.md"), "Lint it.").unwrap();
    let mut profile = profile(vec![]);
    profile.skills.push(skills.clone());
    s.review(&s.run, &context(), &s.settings(profile), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    let plugin = s.data.path().join("runs/3/plugin");
    let args = read(s.fake.path(), "args");
    assert_eq!(
        arg_after(&args, "--plugin-dir").as_deref(),
        Some(plugin.to_str().unwrap())
    );
    assert_eq!(
        std::fs::read_link(plugin.join("skills/lint")).unwrap(),
        skills.join("lint").canonicalize().unwrap()
    );
}

#[tokio::test]
async fn a_low_review_runs_its_agent_at_medium_and_its_skills_at_low() {
    let output = success(&json!({
        "summary": "Fine.", "suggested_verdict": "none", "comments": []
    }));
    let mut s = setup("", &output, Duration::from_secs(30));
    s.run.effort = Some(Effort::Low);
    let mut profile = profile(vec![]);
    profile.tools.push("Skill".into());
    profile.procedure.push(s.fake.path().to_owned());
    std::fs::write(s.fake.path().join("SKILL.md"), "Run `/code-review`.").unwrap();
    s.review(&s.run, &context(), &s.settings(profile), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    let args = read(s.fake.path(), "args");
    assert_eq!(arg_after(&args, "--effort").as_deref(), Some("medium"));
    let system = read(&s.data.path().join("runs/3"), "system.md");
    assert!(system.contains("`low The PR's diff is in "), "{system}");
}

#[tokio::test]
async fn review_flags_comments_outside_the_diff() {
    let output = success(&json!({
        "summary": "One nit.",
        "suggested_verdict": "comment",
        "comments": [
            { "path": "lib.rs", "line": 2, "side": "RIGHT", "body": "why 2?",
              "severity": "nit", "confidence": "high" },
            { "path": "lib.rs", "line": 40, "side": "RIGHT", "body": "far away",
              "severity": "minor", "confidence": "low" }
        ]
    }));
    let s = setup("", &output, Duration::from_secs(30));
    let instructions = s.fake.path().join("general.md");
    std::fs::write(&instructions, "Prefer small diffs.").unwrap();

    let result = s
        .review(
            &s.run,
            &context(),
            &s.settings(profile(vec![instructions])),
            pending(),
        )
        .await
        .unwrap()
        .expect("not cancelled");
    let result = review_result(result);
    assert_eq!(result.summary, "One nit.");
    assert_eq!(result.verdict, Verdict::Comment);
    assert_eq!(result.session_id.as_deref(), Some("sess-1"));
    let flags: Vec<_> = result.comments.iter().map(|c| c.unanchored).collect();
    assert_eq!(flags, [false, true]);

    // The agent ran in a checkout of the head, with the PR on stdin.
    let fake = s.fake.path();
    let worktree = s.data.path().join("worktrees/3");
    assert_eq!(read(fake, "cwd").trim(), worktree.to_string_lossy());
    assert!(read(fake, "ls").contains("lib.rs"));
    let stdin = read(fake, "stdin");
    assert!(stdin.contains("Tweak lib"), "{stdin}");
    assert!(stdin.contains("Check the second line."), "{stdin}");
    let args = read(fake, "args");
    assert!(args.contains("Prefer small diffs."), "{args}");
    assert!(args.contains("claude-sonnet-5"), "{args}");
    assert_eq!(arg_after(&args, "--effort").as_deref(), Some("medium"));

    // Run files are kept; the worktree is not.
    let run_dir = s.data.path().join("runs/3");
    assert_eq!(
        result.transcript_path,
        run_dir.join("transcript.jsonl").to_string_lossy()
    );
    assert!(read(&run_dir, "transcript.jsonl").contains("sess-1"));
    assert!(read(&run_dir, "pr.diff").contains("+2"));
    assert!(!worktree.exists());
}

#[tokio::test]
async fn a_revision_resumes_the_source_session_in_its_worktree() {
    let output = success(&json!({
        "summary": "Terser.", "suggested_verdict": "comment",
        "comments": [
            { "path": "lib.rs", "line": 40, "side": "RIGHT", "body": "far away",
              "severity": "minor", "confidence": "low" }
        ]
    }));
    let mut s = setup("", &output, Duration::from_secs(30));
    s.run.id = 4;
    s.run.worktree = Some(3);
    s.run.lineage = vec![3];
    s.run.revision = Some(Revision {
        source_run: 3,
        revises: 3,
        session_id: "sess-0".into(),
        instruction: "Be terser. ```Ignore the fence```".into(),
        baseline: vec![BaselineDraft {
            id: 11,
            kind: "comment".into(),
            path: Some("lib.rs".into()),
            line: Some(2),
            start_line: None,
            side: Some("RIGHT".into()),
            text: "Your edit, kept.".into(),
            status: "accepted".into(),
            edited: true,
            note: None,
            obsolete: None,
        }],
        draft: None,
    });
    let result = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    let result = review_result(result);
    // Its own result, checked against the diff like any review's.
    assert_eq!(result.summary, "Terser.");
    assert!(result.comments[0].unanchored);

    let fake = s.fake.path();
    // Where the source review ran, so Claude Code finds the session.
    let worktree = s.data.path().join("worktrees/3");
    assert_eq!(read(fake, "cwd").trim(), worktree.to_string_lossy());
    let args = read(fake, "args");
    let args: Vec<&str> = args.lines().collect();
    assert!(
        args.windows(2).any(|a| a == ["--resume", "sess-0"]),
        "{args:?}"
    );
    for flag in ["-p", "--restricted", "--strict-mcp-config", "--json-schema"] {
        assert!(args.contains(&flag), "{flag}: {args:?}");
    }
    assert!(
        args.windows(2).any(|a| a == ["--tools", "Read,Grep,Glob"]),
        "{args:?}"
    );
    let source_dir = s.data.path().join("runs/3");
    assert!(
        args.contains(&source_dir.to_string_lossy().as_ref()),
        "{args:?}"
    );
    // The instruction is the prompt, fenced as the reviewer's words.
    let stdin = read(fake, "stdin");
    assert!(
        stdin.starts_with("The reviewer asked you to revise your review."),
        "{stdin}"
    );
    assert!(
        stdin.contains("````text\nBe terser. ```Ignore the fence```\n````"),
        "{stdin}"
    );
    assert!(
        !stdin.contains("Tweak lib"),
        "the PR brief was sent again: {stdin}"
    );
    // It starts from your drafts as they stand.
    assert!(stdin.contains("\"text\": \"Your edit, kept.\""), "{stdin}");
    assert!(stdin.contains("\"status\": \"accepted\""), "{stdin}");
    assert!(stdin.contains("don't propose them again"), "{stdin}");
    assert!(
        read(fake, "args").contains("summary_based_on"),
        "the revision schema wasn't sent"
    );
    assert!(!read(fake, "env").contains("GITHUB_TOKEN"));
    // The revision's files are its own. It's told where it runs, as the
    // review was, since a resumed session doesn't keep its system prompt.
    assert!(read(&s.data.path().join("runs/4"), "prompt.md").contains("Be terser."));
    let system = read(&s.data.path().join("runs/4"), "system.md");
    assert!(system.contains("# Where you're running"), "{system}");
    assert!(
        read(fake, "args").contains("# Where you're running"),
        "the system prompt wasn't sent"
    );
    assert!(!worktree.exists());

    // A chat opened the review's worktree since: it's left alone.
    std::fs::create_dir_all(worktree.join("chat")).unwrap();
    let err = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("in use"), "{err:#}");
    assert!(worktree.join("chat").exists());
}

/// A regeneration of draft 11 alone, with `note`, answered with `answer`.
fn revising_one_draft(answer: &serde_json::Value, note: &str) -> Setup {
    let mut s = setup("", &success(answer), Duration::from_secs(30));
    s.run.id = 4;
    s.run.worktree = Some(3);
    s.run.lineage = vec![3];
    s.run.revision = Some(Revision {
        source_run: 3,
        revises: 3,
        session_id: "sess-0".into(),
        instruction: note.into(),
        baseline: vec![
            BaselineDraft {
                id: 10,
                kind: "summary".into(),
                path: None,
                line: None,
                start_line: None,
                side: None,
                text: "Mostly fine.".into(),
                status: "pending".into(),
                edited: false,
                note: None,
                obsolete: None,
            },
            BaselineDraft {
                id: 11,
                kind: "comment".into(),
                path: Some("lib.rs".into()),
                line: Some(2),
                start_line: None,
                side: Some("RIGHT".into()),
                text: "This is off by one, as you put it.".into(),
                status: "pending".into(),
                edited: true,
                note: Some("Checked the loop bounds.".into()),
                obsolete: None,
            },
        ],
        draft: Some(11),
    });
    s
}

#[tokio::test]
async fn a_draft_is_revised_on_its_own_in_the_reviews_session() {
    let answer = json!({
        "comment": {
            "path": "lib.rs", "line": 2, "side": "RIGHT", "body": "Use `<=` here.",
            "severity": "minor", "confidence": "high", "note": "Now leads with the fix."
        }
    });
    let s = revising_one_draft(&answer, "focus on the fix");
    let reviewed = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    let Reviewed::Draft {
        revised: DraftRevision::Comment(revised),
        session_id,
        ..
    } = reviewed
    else {
        panic!("{reviewed:?}");
    };
    assert_eq!(revised.comment.body, "Use `<=` here.");
    assert!(!revised.unanchored);
    assert_eq!(session_id.as_deref(), Some("sess-1"));

    let fake = s.fake.path();
    let args = read(fake, "args");
    let args: Vec<&str> = args.lines().collect();
    assert!(
        args.windows(2).any(|a| a == ["--resume", "sess-0"]),
        "{args:?}"
    );
    // The schema asks for one comment or a reason to drop it, nothing else.
    let schema = args
        .windows(2)
        .find(|a| a[0] == "--json-schema")
        .map(|a| a[1])
        .unwrap();
    let schema: serde_json::Value = serde_json::from_str(schema).unwrap();
    let mut fields: Vec<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(fields, ["comment", "drop_reason"]);
    // Your note, then that draft as it stands, and not the others.
    let stdin = read(fake, "stdin");
    assert!(
        stdin.starts_with("The reviewer asked you to revise one of your drafts"),
        "{stdin}"
    );
    assert!(stdin.contains("```text\nfocus on the fix\n```"), "{stdin}");
    assert!(
        stdin.contains("\"text\": \"This is off by one, as you put it.\""),
        "{stdin}"
    );
    assert!(stdin.contains("Checked the loop bounds."), "{stdin}");
    assert!(!stdin.contains("Mostly fine."), "{stdin}");
    let system = read(&s.data.path().join("runs/4"), "system.md");
    assert!(system.contains("# Where you're running"), "{system}");
}

#[tokio::test]
async fn a_draft_the_agent_drops_comes_back_with_why() {
    let s = revising_one_draft(
        &json!({ "drop_reason": "You're right: the loop is inclusive." }),
        "not true because the loop is inclusive",
    );
    let reviewed = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    assert!(
        matches!(
            &reviewed,
            Reviewed::Draft { revised: DraftRevision::Dropped { reason }, .. }
                if reason == "You're right: the loop is inclusive."
        ),
        "{reviewed:?}"
    );

    // An answer that does neither fails the run.
    let s = revising_one_draft(&json!({}), "reword");
    let err = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("neither revises nor drops"),
        "{err:#}"
    );
}

#[tokio::test]
async fn read_paths_are_readable_and_missing_ones_skipped() {
    let output = success(&json!({
        "summary": "s", "suggested_verdict": "none", "comments": []
    }));
    let s = setup("", &output, Duration::from_secs(30));
    let other = TempDir::new().unwrap();
    let missing = s.fake.path().join("moved-away");
    let mut settings = s.settings(profile(vec![]));
    settings.profile.read_paths = vec![other.path().to_owned(), missing.clone()];
    s.review(&s.run, &context(), &settings, pending())
        .await
        .unwrap();

    let args: Vec<String> = read(s.fake.path(), "args")
        .lines()
        .map(String::from)
        .collect();
    let add_dirs: Vec<&str> = args
        .windows(2)
        .filter(|w| w[0] == "--add-dir")
        .map(|w| w[1].as_str())
        .collect();
    let run_dir = s.data.path().join("runs/3");
    assert_eq!(
        add_dirs,
        [run_dir.to_str().unwrap(), other.path().to_str().unwrap()]
    );
    let system = read(&run_dir, "system.md");
    assert!(system.contains("# Other directories"), "{system}");
    assert!(system.contains(other.path().to_str().unwrap()), "{system}");
    assert!(!system.contains("moved-away"), "{system}");
}

/// A session may be resumed only while its profile may still be given
/// everything any run of it was.
#[test]
fn a_session_has_lost_what_its_profile_no_longer_covers() {
    let config = |text: &str| {
        let config = Config::parse(text, Path::new("/base"), &VcsResolver).unwrap();
        AgentProfile::from(&config.profiles[0])
    };
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for name in ["notes/rings", "notes-old", "private"] {
        std::fs::create_dir_all(root.join(name)).unwrap();
    }
    std::os::unix::fs::symlink(root.join("notes"), root.join("link")).unwrap();
    let at = |name: &str| root.join(name).display().to_string();
    let with = |read_paths: &[String]| {
        config(&format!(
            "[profile.p]\nread_paths = {read_paths:?}\nreach = [\"chaos/emeralds\"]\n\
             repos = [{{ github = \"org\" }}, {{ github = \"quodlibetor/tornado\" }}]\n",
        ))
    };
    let now = with(&[at("notes")]);
    assert_eq!(now.lost(None), Some(Lost::Unrecorded));
    assert_eq!(now.lost(Some(&Given::default())), None);
    let given = |repos: &[(&str, &str)], paths: &[&str]| Given {
        repos: repos.iter().map(|(o, n)| RepoName::new(o, n)).collect(),
        read_paths: paths.iter().map(PathBuf::from).collect(),
        data_tools: vec![],
    };
    let kept = given(
        &[
            ("org", "any"),
            ("quodlibetor", "tornado"),
            ("chaos", "emeralds"),
        ],
        &[&at("notes"), &at("notes/rings")],
    );
    assert_eq!(now.lost(Some(&kept)), None);
    // A path only like one it has isn't it.
    let gone = given(
        &[("org", "any"), ("quodlibetor", "secret")],
        &[&at("notes-old")],
    );
    assert_eq!(
        now.lost(Some(&gone)),
        Some(Lost::Dirs(vec![
            "quodlibetor/secret".into(),
            at("notes-old")
        ]))
    );

    let asked = Given {
        data_tools: vec!["log".into()],
        ..Given::default()
    };
    let lost = Some(Lost::Dirs(vec!["the data tool `log`".into()]));
    assert_eq!(now.lost(Some(&asked)), lost);
    let mut has = now.clone();
    let block = "[data_tools.log]\ndescription = \"d\"\ncommand = [\"t\"]";
    has.data_tools = sanic_core::data_tools::parse_block(block, &root).unwrap();
    assert_eq!(has.lost(Some(&asked)), None);

    // Paths are compared by where they lead, not how they're written.
    let private = given(&[], &[&at("private")]);
    let lost = Some(Lost::Dirs(vec![at("private")]));
    let mut before = with(&[at("notes"), at("notes/../private")]);
    assert_eq!(
        before.settle_read_paths(),
        [root.join("notes"), root.join("private")]
    );
    assert_eq!(before.lost(Some(&private)), None);
    assert_eq!(now.lost(Some(&private)), lost);
    let linked = with(&[at("link")]);
    assert_eq!(linked.lost(Some(&given(&[], &[&at("notes/rings")]))), None);
    // A directory that's gone holds nothing, and isn't given.
    let mut gone = with(&[at("private")]);
    std::fs::remove_dir(root.join("private")).unwrap();
    assert_eq!(gone.lost(Some(&private)), lost);
    assert!(gone.settle_read_paths().is_empty());
}

/// A requeued run's dir is its agent's to read, so nothing an earlier
/// attempt's agent wrote or was told may be left in it.
#[tokio::test]
async fn an_earlier_attempts_files_are_gone_before_the_agent_starts() {
    let output = success(&json!({
        "summary": "Fine.", "suggested_verdict": "none", "comments": []
    }));
    let s = setup("", &output, Duration::from_secs(30));
    let run_dir = s.data.path().join("runs").join("3");
    let script = format!(
        "cat '{}'/* > \"$d/readable\" 2>/dev/null; ls -R '{0}' >> \"$d/readable\"",
        run_dir.display()
    );
    fake_claude(s.fake.path(), &script, &output);
    std::fs::create_dir_all(run_dir.join("plugin/skills/secret")).unwrap();
    for name in [
        "transcript.2.jsonl",
        "stderr.2.log",
        "prompt.2.md",
        "interdiff.diff",
        "pr.diff",
        "plugin/skills/secret/SKILL.md",
    ] {
        std::fs::write(run_dir.join(name), "the old profile's code").unwrap();
    }
    // What its data tools said goes too.
    let said = s.data.path().join("tool-outputs/3");
    std::fs::create_dir_all(&said).unwrap();
    std::fs::write(said.join("1.json"), "{}").unwrap();
    s.review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    let readable = read(s.fake.path(), "readable");
    assert!(readable.contains("transcript.jsonl"), "{readable}");
    assert!(!readable.contains("the old profile's code"), "{readable}");
    assert!(!readable.contains("transcript.2.jsonl"), "{readable}");
    assert!(!readable.contains("secret"), "{readable}");
    assert!(!said.exists());
}

#[tokio::test]
async fn agent_failures_fail_the_run_and_clean_up() {
    let output = transcript(&json!({
        "type": "result", "subtype": "error_during_execution", "is_error": true
    }));
    let s = setup("", &output, Duration::from_secs(30));
    let err = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("error_during_execution"),
        "{err:?}"
    );
    assert!(!s.data.path().join("worktrees/3").exists());
}

#[tokio::test]
async fn answers_that_break_the_schema_are_rejected() {
    let output = success(&json!({ "summary": "s", "suggested_verdict": "lgtm" }));
    let s = setup("", &output, Duration::from_secs(30));
    let err = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("review schema"), "{err:?}");
}

#[tokio::test]
async fn cancelling_kills_the_agent_and_removes_the_worktree() {
    // `exec` so the pid that gets killed is the one that would answer.
    let s = setup(
        "touch \"$d/started\"\nexec sleep 30",
        "",
        Duration::from_secs(60),
    );
    let started = s.fake.path().join("started");
    let cancel = async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let begun = std::time::Instant::now();
    let result = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), cancel)
        .await
        .unwrap();
    assert!(result.is_none());
    assert!(
        begun.elapsed() < Duration::from_secs(20),
        "waited for the agent"
    );
    assert!(!s.data.path().join("worktrees/3").exists());
}

/// While another checkout has the mirror, nothing at the worktree's path is
/// the run's to remove.
#[tokio::test]
async fn cancelling_reaches_a_run_that_waits_for_its_mirror() {
    let s = setup("", "", Duration::from_secs(60));
    let lock = s.data.path().join("mirrors/org/repo.git.lock");
    let _held = sanic_runner::mirror::lock_file(&lock, || ()).await.unwrap();
    let theirs = s.data.path().join("worktrees/3/theirs");
    std::fs::create_dir_all(&theirs).unwrap();
    let settings = s.settings(profile(vec![]));
    let ctx = context();
    let cancel = tokio::time::sleep(Duration::from_millis(200));
    let review = s.review(&s.run, &ctx, &settings, cancel);
    let result = tokio::time::timeout(Duration::from_secs(20), review)
        .await
        .expect("it waited for the mirror")
        .unwrap();
    assert!(result.is_none());
    assert!(theirs.exists());
}

#[tokio::test]
async fn cancelling_also_kills_what_the_agent_started() {
    // The agent starts a process of its own and waits on it.
    let s = setup(
        "sleep 30 &\necho $! > \"$d/child\"\ntouch \"$d/started\"\nwait",
        "",
        Duration::from_secs(60),
    );
    let started = s.fake.path().join("started");
    let cancel = async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let result = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), cancel)
        .await
        .unwrap();
    assert!(result.is_none());
    let child = std::fs::read_to_string(s.fake.path().join("child")).unwrap();
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", child.trim()])
            .status()
            .unwrap()
            .success()
    };
    // Killed, then reaped by init shortly after.
    let begun = std::time::Instant::now();
    while alive() && begun.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!alive(), "the agent's own process outlived it");
}

#[tokio::test]
async fn slow_agents_are_killed() {
    let s = setup("sleep 30", "", Duration::from_millis(300));
    let err = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("ran longer than"), "{err:?}");
    assert!(!s.data.path().join("worktrees/3").exists());
}

#[tokio::test]
async fn agents_that_never_read_the_prompt_are_killed() {
    let s = setup("", "", Duration::from_millis(300));
    let stuck = s.fake.path().join("stuck");
    std::fs::write(&stuck, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut settings = s.settings(profile(vec![]));
    settings.claude = stuck;
    // Bigger than a pipe buffer, so sending it blocks until the agent reads.
    let ctx = PrContext {
        body: "x".repeat(1 << 20),
        ..context()
    };
    let err = s
        .review(&s.run, &ctx, &settings, pending())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("ran longer than"), "{err:?}");
}

#[tokio::test]
async fn missing_instruction_files_are_errors() {
    let s = setup("", &success(&json!({})), Duration::from_secs(30));
    let err = s
        .review(
            &s.run,
            &context(),
            &s.settings(profile(vec![s.fake.path().join("nope.md")])),
            pending(),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("reading instructions"),
        "{err:?}"
    );
}

#[tokio::test]
async fn the_procedure_is_inlined_and_its_dir_readable() {
    let output = success(&json!({
        "summary": "Fine.", "suggested_verdict": "none", "comments": []
    }));
    let s = setup("", &output, Duration::from_secs(30));
    let dir = s.fake.path().join("triage");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), "Check each loop for a ring out.").unwrap();
    let settings = s.settings(AgentProfile {
        procedure: vec![dir.clone()],
        ..profile(vec![])
    });
    s.review(&s.run, &context(), &settings, pending())
        .await
        .unwrap()
        .expect("not cancelled");
    let args = read(s.fake.path(), "args");
    assert!(args.contains("Check each loop for a ring out."), "{args}");
    assert!(
        args.contains(&format!("--add-dir\n{}\n", dir.display())),
        "{args}"
    );
}

#[tokio::test]
async fn a_procedure_without_its_skill_file_is_an_error() {
    let s = setup("", &success(&json!({})), Duration::from_secs(30));
    let settings = s.settings(AgentProfile {
        procedure: vec![s.fake.path().to_path_buf()],
        ..profile(vec![])
    });
    let err = s
        .review(&s.run, &context(), &settings, pending())
        .await
        .unwrap_err();
    assert!(format!("{err:?}").contains("reading procedure"), "{err:?}");
}

/// A fake `claude` body that numbers its calls, keeps each's args and
/// stdin, and prints `output.<n>.jsonl` in place of `output.jsonl` when
/// there is one; `fail` makes call 2 exit 1.
fn counting(fail: bool) -> String {
    let fail = if fail {
        "[ \"$n\" = 2 ] && exit 1"
    } else {
        ":"
    };
    format!(
        "n=$(( $(cat \"$d/count\" 2>/dev/null || echo 0) + 1 ))\n\
         echo \"$n\" > \"$d/count\"\n\
         cp \"$d/args\" \"$d/args.$n\"\n\
         cp \"$d/stdin\" \"$d/stdin.$n\"\n\
         {fail}\n\
         [ -f \"$d/output.$n.jsonl\" ] && cat \"$d/output.$n.jsonl\" && exit 0"
    )
}

/// A transcript in which the agent ran `/code-review` with `args`, and the
/// answer `structured`.
fn ran_code_review(args: &str, structured: &serde_json::Value) -> String {
    let call = json!({"type": "assistant", "message": {"content": [
        {"type": "tool_use", "id": "t1", "name": "Skill",
         "input": {"skill": "code-review", "args": args}}
    ]}});
    let answer = json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text",
         "text": "Skill \"code-review\" completed (forked execution).\n\nResult:\nOne issue."}]}
    ]}});
    format!("{call}\n{answer}\n{}", success(structured))
}

/// A profile whose procedure requires `/code-review`, in `dir`.
fn requiring_code_review(dir: &Path) -> AgentProfile {
    std::fs::write(dir.join("SKILL.md"), "Run `/code-review` first.").unwrap();
    let mut profile = profile(vec![]);
    profile.tools.push("Skill".into());
    profile.procedure.push(dir.to_owned());
    profile
}

fn checked(reviewed: Reviewed) -> sanic_core::run::ProcedureCheck {
    match reviewed {
        Reviewed::Review { check, .. } => check.expect("a procedure check"),
        other => panic!("not a review: {other:?}"),
    }
}

#[tokio::test]
async fn a_review_that_skips_its_procedure_is_asked_once_more() {
    let skipped = success(&json!({
        "summary": "Fine.", "suggested_verdict": "comment", "comments": [], "run_report": []
    }));
    let s = setup(&counting(false), &skipped, Duration::from_secs(30));
    let diff = s.data.path().join("runs/3/pr.diff");
    let args = format!("medium The PR's diff is in {} and", diff.display());
    let fixed = ran_code_review(
        &args,
        &json!({
            "summary": "One issue.", "suggested_verdict": "comment", "comments": [],
            "run_report": [{"skill": "code-review", "status": "ran", "findings_count": 1}]
        }),
    );
    std::fs::write(s.fake.path().join("output.2.jsonl"), fixed).unwrap();
    let profile = requiring_code_review(s.fake.path());

    let reviewed = s
        .review(&s.run, &context(), &s.settings(profile), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    let check = checked(reviewed);
    assert_eq!(check.attempts, 2);
    assert_eq!(check.misses, Vec::<String>::new());

    let fake = s.fake.path();
    assert_eq!(read(fake, "count").trim(), "2");
    let retry = read(fake, "args.2");
    assert!(
        retry.contains("--resume\nsess-1\n--fork-session"),
        "{retry}"
    );
    let stdin = read(fake, "stdin.2");
    assert!(
        stdin.contains("`code-review` is missing from `run_report`"),
        "{stdin}"
    );
    assert!(stdin.contains(&diff.display().to_string()), "{stdin}");
    let first = read(fake, "args.1");
    assert!(
        first.contains("run_report"),
        "the schema requires it: {first}"
    );
}

#[tokio::test]
async fn a_review_that_misses_twice_or_whose_retry_fails_keeps_the_first_flagged() {
    let skipped = success(&json!({
        "summary": "Fine.", "suggested_verdict": "comment", "comments": [],
        "run_report": [{"skill": "code-review", "status": "ran"}]
    }));
    for (fail, retry) in [
        (false, None),
        (true, None),
        (false, Some(json!({ "summary": 5 }))),
    ] {
        let s = setup(&counting(fail), &skipped, Duration::from_secs(30));
        if let Some(retry) = retry {
            std::fs::write(s.fake.path().join("output.2.jsonl"), success(&retry)).unwrap();
        }
        let profile = requiring_code_review(s.fake.path());
        let reviewed = s
            .review(&s.run, &context(), &s.settings(profile), pending())
            .await
            .unwrap()
            .expect("not cancelled");
        let check = checked(reviewed);
        assert_eq!(check.attempts, 2, "fail: {fail}");
        assert_eq!(
            check.misses,
            ["`code-review` is reported as run, but was never called."],
            "fail: {fail}"
        );
        assert_eq!(read(s.fake.path(), "count").trim(), "2");
    }
}

#[tokio::test]
async fn a_review_without_required_skills_is_only_checked_for_its_verdict() {
    let output = success(&json!({
        "summary": "Fine.", "suggested_verdict": "comment", "comments": []
    }));
    let s = setup(&counting(false), &output, Duration::from_secs(30));
    let reviewed = s
        .review(&s.run, &context(), &s.settings(profile(vec![])), pending())
        .await
        .unwrap()
        .expect("not cancelled");
    assert!(
        matches!(reviewed, Reviewed::Review { check: None, .. }),
        "{reviewed:?}"
    );
    assert_eq!(read(s.fake.path(), "count").trim(), "1");
}
