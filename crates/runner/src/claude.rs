//! Headless `claude -p` invocations.
//!
//! The agent is capability-limited rather than trusted: it gets read-only
//! tools (its profile's, which the config checks against
//! [`sanic_core::config::SAFE_TOOLS`]), no MCP server but sanic-review's own,
//! file access confined to the directories it's given, and an environment
//! with no GitHub token.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use color_eyre::{
    Section,
    eyre::{Result, WrapErr, bail, eyre},
};
use sanic_core::config::Effort;
pub(crate) use sanic_core::env::SESSION_VARS;
pub use sanic_core::env::is_token_var;
use sanic_core::env::{has_github_token, is_git_config_var};
use serde_json::Value;
use tokio::{io::AsyncWriteExt, process::Command, time::Instant};

use crate::waits::Waits;

/// Has Claude Code wait for a slow MCP call, rather than go on without it.
pub(crate) const NO_BACKGROUND: (&str, &str) = ("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS", "0");

/// The environment variables `gh` and GitHub's tooling read a token from,
/// which a command to paste unsets whether or not they're set here.
pub const TOKEN_VARS: &[&str] = &[
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GH_ENTERPRISE_TOKEN",
];

/// The variables set in this process that [`is_token_var`], or whose values have
/// a GitHub token in them, sorted, which every agent's environment goes without.
#[must_use]
pub fn token_vars() -> Vec<OsString> {
    token_vars_of(&std::env::vars_os().collect::<Vec<_>>())
}

fn token_vars_of(set: &[(OsString, OsString)]) -> Vec<OsString> {
    let of_git = |name: &OsStr| name.to_str().is_some_and(is_git_config_var);
    let is_token = |(name, value): &&(OsString, OsString)| {
        is_token_var(name) || has_github_token(value.as_encoded_bytes())
    };
    let mut vars: Vec<_> = set.iter().filter(is_token).map(|(name, _)| name).collect();
    if vars.iter().any(|name| of_git(name)) {
        vars.extend(set.iter().map(|(name, _)| name).filter(|name| of_git(name)));
    }
    vars.sort();
    vars.dedup();
    vars.into_iter().cloned().collect()
}

pub struct Claude {
    program: PathBuf,
    timeout: Duration,
    /// What doesn't count toward that.
    waits: Arc<Waits>,
}

/// The least a session that turns out to have time left gets before that's
/// looked at again.
const AGAIN: Duration = Duration::from_millis(100);

/// Longer than any session, for a timeout that ends past what an [`Instant`]
/// can hold.
const NEVER: Duration = Duration::from_hours(24 * 365 * 30);

/// Has a resumed session follow the system prompt it's given. Otherwise
/// Claude Code goes on with the one it recorded as the session began, and
/// says nothing of it.
pub(crate) const OWN_SYSTEM_PROMPT: [&str; 2] = ["--system-prompt-snapshot", "off"];

/// One headless session.
pub struct Invocation<'a> {
    /// The agent's working directory, and the root of its file access.
    pub cwd: &'a Path,
    /// Further directories the agent may read.
    pub add_dirs: &'a [PathBuf],
    /// The `sanic` plugin, whose skills the agent can invoke.
    pub plugin_dir: Option<&'a Path>,
    /// The tools it may use: the profile's.
    pub tools: &'a [String],
    /// Sent on stdin, which has no length limit, unlike arguments.
    pub prompt: &'a str,
    pub system_prompt: &'a str,
    /// JSON Schema the final answer must match.
    pub schema: &'a Value,
    pub model: Option<&'a str>,
    /// The run's effort. Always passed, as [`Effort::agent`]: `--restricted`
    /// ignores settings files' `effortLevel`.
    pub effort: Effort,
    /// Receives the `stream-json` transcript.
    pub transcript: &'a Path,
    pub stderr: &'a Path,
    /// The MCP servers it gets, as a `--mcp-config` file, and the names of
    /// the tools of theirs it may use. None if unset: `--strict-mcp-config`
    /// ignores every other config.
    pub mcp: Option<(&'a Path, &'a [String])>,
    /// Resumes this session rather than starting a new one.
    pub resume: Option<&'a str>,
}

/// How a session ended, when it didn't fail.
#[derive(Debug, Clone, PartialEq)]
pub enum Ended {
    Answered(Outcome),
    /// The session to resume wasn't found, so none started: `claude` keeps
    /// sessions for a while, not forever.
    NoSession,
}

/// A session that ended with an answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub session_id: Option<String>,
    /// The structured answer.
    pub output: Value,
}

/// Kills a process group when dropped: when the session ends, or when a
/// cancelled review drops it. `kill_on_drop` only reaches the agent itself,
/// not processes it started.
pub(crate) struct KillGroup(pub(crate) u32);

impl Drop for KillGroup {
    fn drop(&mut self) {
        // Usually the group has already exited, and this fails harmlessly.
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.0)])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

impl Claude {
    #[must_use]
    pub fn new(program: PathBuf, timeout: Duration) -> Self {
        Self {
            program,
            timeout,
            waits: Arc::default(),
        }
    }

    /// Leaves what `waits` comes to during a session out of its timeout.
    #[must_use]
    pub fn not_counting(mut self, waits: Arc<Waits>) -> Self {
        self.waits = waits;
        self
    }

    /// What `session` comes to, or `None` if it runs out of time.
    pub(crate) async fn in_time<T>(&self, session: impl Future<Output = T>) -> Option<T> {
        let (began, before) = (Instant::now(), self.waits.total());
        let after = |waited| {
            let ends = began.checked_add(self.timeout.saturating_add(waited));
            ends.unwrap_or_else(|| began + NEVER)
        };
        let mut session = std::pin::pin!(session);
        let mut until = after(Duration::ZERO);
        loop {
            if let Ok(ended) = tokio::time::timeout_at(until, &mut session).await {
                return Some(ended);
            }
            let waited = self.waits.total().saturating_sub(before);
            let (now, over) = (Instant::now(), after(waited));
            if over <= now {
                return None;
            }
            until = over.max(now + AGAIN);
        }
    }

    fn command(&self, inv: &Invocation<'_>) -> Result<Command> {
        let tools = inv.tools.join(",");
        // `--tools` is for built-in ones, and doesn't hide an MCP server's.
        let mut allowed: Vec<&str> = inv.tools.iter().map(String::as_str).collect();
        allowed.extend(
            inv.mcp
                .iter()
                .flat_map(|(_, tools)| *tools)
                .map(String::as_str),
        );
        let allowed = allowed.join(",");
        let mut cmd = Command::new(&self.program);
        cmd.current_dir(inv.cwd)
            .args(["-p", "--output-format", "stream-json", "--verbose"])
            .arg("--json-schema")
            .arg(serde_json::to_string(inv.schema)?)
            .arg("--append-system-prompt")
            .arg(inv.system_prompt)
            // `--tools` limits which tools exist, `--allowedTools` lets them
            // run without a prompt, and nobody is there to answer one.
            .args(["--tools", &tools])
            .args(["--allowedTools", &allowed])
            .args(["--permission-prompts", "none"])
            // Confines file tools to `cwd` and `--add-dir`s, so the agent
            // can't read credentials elsewhere in your home directory. It
            // also ignores settings files, including a `.claude/settings.json`
            // in the untrusted checkout that could add hooks; likewise
            // `--strict-mcp-config` ignores its `.mcp.json`.
            .arg("--restricted")
            .arg("--strict-mcp-config");
        if let Some((config, _)) = inv.mcp {
            // A slow call is waited for: moved to the background, its answer
            // would need tools the agent doesn't have.
            cmd.arg("--mcp-config")
                .arg(config)
                .env(NO_BACKGROUND.0, NO_BACKGROUND.1);
        }
        if let Some(model) = inv.model {
            cmd.args(["--model", model]);
        }
        cmd.args(["--effort", inv.effort.agent().name()]);
        // A fork, so the resumed session stays as it was: a later chat with
        // that run sees only its own turns.
        if let Some(session) = inv.resume {
            cmd.args(["--resume", session, "--fork-session"]);
            cmd.args(OWN_SYSTEM_PROMPT);
        }
        for dir in inv.add_dirs {
            cmd.arg("--add-dir").arg(dir);
        }
        if let Some(dir) = inv.plugin_dir {
            cmd.arg("--plugin-dir").arg(dir);
        }
        for var in token_vars() {
            cmd.env_remove(var);
        }
        for var in SESSION_VARS {
            cmd.env_remove(var);
        }
        Ok(cmd)
    }

    /// Runs a session to completion and returns its structured answer, or
    /// says the session to resume is gone.
    pub async fn run(&self, inv: &Invocation<'_>) -> Result<Ended> {
        let program = self.program.display().to_string();
        let transcript = std::fs::File::create(inv.transcript)
            .wrap_err_with(|| format!("creating {}", inv.transcript.display()))?;
        let stderr = std::fs::File::create(inv.stderr)
            .wrap_err_with(|| format!("creating {}", inv.stderr.display()))?;
        let mut child = self
            .command(inv)?
            .stdin(Stdio::piped())
            .stdout(transcript)
            .stderr(stderr)
            .kill_on_drop(true)
            // Its own process group, so `KillGroup` can end whatever the
            // agent started too.
            .process_group(0)
            .spawn()
            .wrap_err_with(|| format!("starting `{program}`"))
            .with_suggestion(|| {
                format!("is `{program}` installed? `runner.claude` in the config sets the path")
            })?;
        let _group = child.id().map(KillGroup);
        // The timeout covers sending the prompt too: a prompt larger than the
        // pipe buffer blocks until the agent reads it.
        let stdin = child.stdin.take();
        let session = async {
            if let Some(mut stdin) = stdin {
                stdin
                    .write_all(inv.prompt.as_bytes())
                    .await
                    .wrap_err("sending the prompt")
                    .with_section(|| stderr_tail(inv.stderr))?;
            }
            child
                .wait()
                .await
                .wrap_err_with(|| format!("waiting for `{program}`"))
        };
        let Some(status) = self.in_time(session).await else {
            let _ = child.kill().await;
            bail!("`{program}` ran longer than {:?}", self.timeout);
        };
        let status = status?;
        let stream = std::fs::read_to_string(inv.transcript)
            .wrap_err_with(|| format!("reading {}", inv.transcript.display()))?;
        let result = stream
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|msg| msg["type"] == "result");
        match result {
            Some(result) if inv.resume.is_some() && never_started(&stream, &result) => {
                Ok(Ended::NoSession)
            }
            Some(result) => parse_result(&result)
                .map(Ended::Answered)
                .with_section(|| stderr_tail(inv.stderr)),
            None => Err(eyre!("`{program}` exited with {status} and no result"))
                .section(stderr_tail(inv.stderr)),
        }
    }
}

/// Why MCP server `name` can't be used in the session whose messages are
/// `stream`, if it can't: Claude Code goes on without one that doesn't start.
#[must_use]
pub fn mcp_failure(stream: &str, name: &str) -> Option<String> {
    let init = stream
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|msg| msg["type"] == "system" && msg["subtype"] == "init")?;
    let servers = init["mcp_servers"].as_array()?;
    let status = servers
        .iter()
        .find(|server| server["name"] == name)
        .map_or("missing", |server| {
            server["status"].as_str().unwrap_or("unknown")
        });
    // One that's still starting by then is waited for when it's called.
    (!matches!(status, "connected" | "pending")).then(|| status.to_owned())
}

/// Whether a session failed before it started because the one to resume
/// wasn't found: its only result is an error saying so, after no turns,
/// and `stream`, its messages, never says it had started. That's how
/// `claude` answers `--resume` with a session it doesn't have; any other
/// failure before starting, such as one to log in, is an error like any.
fn never_started(stream: &str, result: &Value) -> bool {
    let not_found = result["errors"].as_array().is_some_and(|errors| {
        errors
            .iter()
            .filter_map(Value::as_str)
            .any(|e| e.contains("No conversation found"))
    });
    result["is_error"].as_bool().unwrap_or(false)
        && not_found
        && result["num_turns"].as_u64() == Some(0)
        && !stream
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|msg| msg["type"] == "system" && msg["subtype"] == "init")
}

/// Reads the final `result` message. The structured answer is in
/// `structured_output`; older CLIs only put it in the `result` text.
fn parse_result(result: &Value) -> Result<Outcome> {
    let session_id = result["session_id"].as_str().map(String::from);
    if result["is_error"].as_bool().unwrap_or(false) || result["subtype"] != "success" {
        bail!(
            "the agent failed ({}): {}",
            result["subtype"].as_str().unwrap_or("unknown"),
            result["result"].as_str().unwrap_or("no message")
        );
    }
    let output = if result["structured_output"].is_null() {
        let text = result["result"].as_str().unwrap_or_default();
        serde_json::from_str(strip_fence(text))
            .wrap_err("the agent's answer is not JSON")
            .with_section(|| text.to_owned())?
    } else {
        result["structured_output"].clone()
    };
    Ok(Outcome { session_id, output })
}

/// Unwraps a Markdown code fence around a whole answer, if there is one.
fn strip_fence(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("```")
        .and_then(|rest| rest.strip_suffix("```"))
        .map_or(text, |inner| {
            inner.trim_start_matches(|c: char| c.is_ascii_alphanumeric())
        })
}

fn stderr_tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<_> = text.lines().collect();
    lines[lines.len().saturating_sub(20)..].join("\n")
}

#[cfg(test)]
mod tests {

    use serde_json::json;

    use super::*;

    fn invocation<'a>(schema: &'a Value, dirs: &'a [PathBuf]) -> Invocation<'a> {
        Invocation {
            cwd: Path::new("/wt"),
            add_dirs: dirs,
            plugin_dir: Some(Path::new("/run/plugin")),
            tools: &[],
            prompt: "p",
            system_prompt: "s",
            schema,
            model: Some("claude-sonnet-5"),
            effort: Effort::High,
            transcript: Path::new("/t"),
            stderr: Path::new("/e"),
            mcp: None,
            resume: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn what_a_session_waits_for_is_left_out_of_its_timeout() {
        let secs = Duration::from_secs;
        let session = |waited: u64, worked: u64| async move {
            let waits = Arc::new(Waits::up_to(secs(5)));
            // Before it, so nothing to it.
            let earlier = waits.begin();
            tokio::time::sleep(secs(1)).await;
            drop(earlier);
            let claude = Claude::new("claude".into(), secs(10)).not_counting(Arc::clone(&waits));
            let session = async {
                let waiting = waits.begin();
                tokio::time::sleep(secs(waited)).await;
                drop(waiting);
                tokio::time::sleep(secs(worked)).await;
            };
            claude.in_time(session).await.is_some()
        };
        assert!(session(0, 9).await && !session(0, 11).await);
        assert!(session(3, 9).await && !session(3, 11).await);
        // Only so much of it, though.
        assert!(session(8, 5).await && !session(8, 7).await && !session(60, 0).await);
    }

    #[tokio::test]
    async fn a_timeout_past_what_the_clock_can_tell_never_comes() {
        let claude = Claude::new("claude".into(), Duration::from_secs(u64::MAX));
        assert_eq!(claude.in_time(tokio::task::yield_now()).await, Some(()));
    }

    #[test]
    fn an_mcp_servers_tools_are_allowed_but_not_built_in() {
        let schema = json!({});
        let tools = ["Read".to_owned()];
        let inv = Invocation {
            tools: &tools,
            mcp: Some((
                Path::new("/run/mcp.json"),
                &["mcp__sanic__checkout_repo".into()],
            )),
            ..invocation(&schema, &[])
        };
        let claude = Claude::new("claude".into(), Duration::from_secs(1));
        let cmd = claude.command(&inv).unwrap();
        let args: Vec<_> = cmd.as_std().get_args().collect();
        for pair in [
            ["--tools", "Read"],
            ["--allowedTools", "Read,mcp__sanic__checkout_repo"],
            ["--mcp-config", "/run/mcp.json"],
        ] {
            assert!(args.windows(2).any(|a| a == pair), "{args:?}");
        }
        for flag in ["--restricted", "--strict-mcp-config"] {
            assert!(args.contains(&OsStr::new(flag)), "{args:?}");
        }
    }

    #[test]
    fn an_mcp_server_that_didnt_connect_is_told_apart() {
        let init = |servers: Value| {
            json!({ "type": "system", "subtype": "init", "mcp_servers": servers }).to_string()
        };
        let sanic = |status| init(json!([{ "name": "sanic", "status": status }]));
        assert_eq!(mcp_failure(&sanic("connected"), "sanic"), None);
        assert_eq!(mcp_failure(&sanic("failed"), "sanic").unwrap(), "failed");
        assert_eq!(mcp_failure(&init(json!([])), "sanic").unwrap(), "missing");
        // One that never started, or doesn't say, isn't known to have.
        assert_eq!(mcp_failure("", "sanic"), None);
    }

    #[test]
    fn resuming_passes_the_session() {
        let schema = json!({});
        let inv = Invocation {
            resume: Some("sess-9"),
            ..invocation(&schema, &[])
        };
        let claude = Claude::new("claude".into(), Duration::from_secs(1));
        let cmd = claude.command(&inv).unwrap();
        let args: Vec<_> = cmd.as_std().get_args().collect();
        assert!(
            args.windows(3)
                .any(|a| a == ["--resume", "sess-9", "--fork-session"]),
            "{args:?}"
        );
        assert!(args.windows(2).any(|a| a == OWN_SYSTEM_PROMPT), "{args:?}");
        assert!(args.contains(&std::ffi::OsStr::new("-p")), "{args:?}");
        assert!(
            args.contains(&std::ffi::OsStr::new("--restricted")),
            "{args:?}"
        );
    }

    #[test]
    fn the_agent_gets_its_profiles_tools_and_no_github_token() {
        let schema = json!({});
        let dirs = [PathBuf::from("/skills")];
        let claude = Claude::new("claude".into(), Duration::from_secs(1));
        let tools = ["Read", "Grep", "Skill"].map(String::from);
        let inv = Invocation {
            tools: &tools,
            ..invocation(&schema, &dirs)
        };
        let cmd = claude.command(&inv).unwrap();
        let std = cmd.as_std();
        let args: Vec<_> = std.get_args().filter_map(OsStr::to_str).collect();
        let after = |flag: &str| {
            args.iter()
                .position(|a| *a == flag)
                .map(|i| args[i + 1])
                .unwrap()
        };
        assert_eq!(after("--tools"), "Read,Grep,Skill");
        assert_eq!(after("--allowedTools"), "Read,Grep,Skill");
        assert_eq!(after("--model"), "claude-sonnet-5");
        assert_eq!(after("--effort"), "high");
        assert_eq!(after("--add-dir"), "/skills");
        assert_eq!(after("--plugin-dir"), "/run/plugin");
        assert!(args.contains(&"--restricted"));
        assert!(args.contains(&"--strict-mcp-config"));
        let mut removed: Vec<_> = std
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_owned())
            .collect();
        removed.sort();
        let mut expected = token_vars();
        expected.extend(SESSION_VARS.map(Into::into));
        expected.sort();
        expected.dedup();
        assert_eq!(removed, expected);
    }

    #[test]
    fn token_vars_are_recognized_by_name() {
        for name in [
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "MISE_GITHUB_TOKEN",
            "gh_token",
            "GITHUB_PAT",
            "GITHUB_ENTERPRISE_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GH_OAUTH_TOKEN",
            "HOMEBREW_GITHUB_API_TOKEN",
            "GITHUB_ACCESS_TOKEN",
            "GITHUB_OAUTH_TOKEN",
            "GH_PAT",
            "GITHUB_APP_PRIVATE_KEY",
            "GITHUB_CLIENT_SECRET",
            "GH_PASSWORD",
        ] {
            assert!(is_token_var(OsStr::new(name)), "{name} kept");
        }
        for name in [
            "GITHUB_REPOSITORY",
            "GITHUB_SHA",
            "GH_HOST",
            "PATH",
            "TOKEN",
            "NPM_TOKEN",
        ] {
            assert!(!is_token_var(OsStr::new(name)), "{name} stripped");
        }
    }

    /// It fails at anything if one that `GIT_CONFIG_COUNT` counts is gone.
    #[test]
    fn git_keeps_all_of_its_numbered_config_or_none() {
        let token = format!("https://x:ghp_{}@github.com/", "r1Ng".repeat(9));
        let vars = |value: &str| {
            [
                ("GIT_CONFIG_COUNT", "2"),
                ("GIT_CONFIG_KEY_0", "url.x.insteadOf"),
                ("GIT_CONFIG_VALUE_0", value),
                ("GIT_CONFIG_KEY_1", "core.pager"),
                ("GIT_CONFIG_VALUE_1", "cat"),
                ("GIT_EXEC_PATH", "/x"),
            ]
            .map(|(name, value)| (name.into(), value.into()))
        };
        assert!(token_vars_of(&vars("https://github.com/")).is_empty());
        let gone = token_vars_of(&vars(&token));
        assert_eq!(gone.len(), 5);
        assert!(!gone.contains(&"GIT_EXEC_PATH".into()));
    }

    #[test]
    fn no_model_passes_no_model_flag() {
        let schema = json!({});
        let inv = Invocation {
            model: None,
            ..invocation(&schema, &[])
        };
        let claude = Claude::new("claude".into(), Duration::from_secs(1));
        let cmd = claude.command(&inv).unwrap();
        assert!(!cmd.as_std().get_args().any(|a| a == "--model"));
    }

    #[test]
    fn prefers_structured_output() {
        let outcome = parse_result(&json!({
            "type": "result", "subtype": "success", "is_error": false,
            "session_id": "s", "result": "ignored", "structured_output": { "a": 1 }
        }))
        .unwrap();
        assert_eq!(outcome.session_id.as_deref(), Some("s"));
        assert_eq!(outcome.output, json!({ "a": 1 }));
    }

    #[test]
    fn falls_back_to_json_in_the_result_text() {
        let outcome = parse_result(&json!({
            "type": "result", "subtype": "success", "is_error": false,
            "result": "```json\n{\"a\": 2}\n```"
        }))
        .unwrap();
        assert_eq!(outcome.output, json!({ "a": 2 }));
    }

    #[test]
    fn a_missing_session_never_starts() {
        // As `claude -p --resume <gone> --output-format stream-json` says it.
        let gone = json!({
            "type": "result", "subtype": "error_during_execution", "is_error": true,
            "num_turns": 0, "session_id": "new",
            "errors": ["No conversation found with session ID: old"]
        });
        assert!(never_started(&format!("{gone}\n"), &gone));
        // One that started, then failed, is a failure.
        let init = json!({ "type": "system", "subtype": "init", "session_id": "new" });
        assert!(!never_started(&format!("{init}\n{gone}\n"), &gone));
        let turned = json!({
            "type": "result", "subtype": "error_max_turns", "is_error": true, "num_turns": 3
        });
        assert!(!never_started(&format!("{turned}\n"), &turned));
        // Failing before it starts for another reason isn't a missing session.
        let logged_out = json!({
            "type": "result", "subtype": "error_during_execution", "is_error": true,
            "num_turns": 0, "errors": ["Invalid API key · Please run /login"]
        });
        assert!(!never_started(&format!("{logged_out}\n"), &logged_out));
    }

    #[test]
    fn error_results_fail() {
        let err = parse_result(&json!({
            "type": "result", "subtype": "error_max_turns", "is_error": true
        }))
        .unwrap_err();
        assert!(err.to_string().contains("error_max_turns"), "{err}");
    }
}
