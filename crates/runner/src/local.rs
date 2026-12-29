//! Asking a checkout how your local copies of your PRs compare with what's
//! pushed: by `local.command`, which answers in the contract
//! [`sanic_core::local::parse`] reads, or by the built-in, over the
//! checkout's git branches.
//!
//! Neither changes the checkout. The built-in runs only git commands that
//! read, with everything off that would have them write, fetch or start
//! another program, and hands them only commit ids and the checkout's own
//! branches: what GitHub says a PR's branches are called is compared with
//! names, never an argument.

mod branches;

use std::{
    ffi::OsString,
    future::Future,
    path::Path,
    pin::Pin,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use sanic_core::{
    local::{LocalCheckout, LocalTool, Report, parse},
    pr::PrKey,
};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::claude::{KillGroup, is_token_var};

/// How long a checkout may take to answer.
pub const LIMIT: Duration = Duration::from_secs(60);

/// The most a program may print.
const MOST: usize = 16 * 1024 * 1024;

/// How much of the end of a program's stderr is kept, to say why it failed.
const TAIL: usize = 1024;

/// One of your open PRs, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPr {
    pub key: PrKey,
    pub head_sha: String,
    pub base_sha: String,
    /// The names of its branches; `None` if GitHub didn't say.
    pub head_ref: Option<String>,
    pub base_ref: Option<String>,
}

/// What a checkout is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub checkout: LocalCheckout,
    /// Your login, whose forks PRs can come from.
    pub me: String,
    /// Your open PRs in the checkout's repositories.
    pub prs: Vec<LocalPr>,
}

/// Asks checkouts; a trait so that tests run no program.
pub trait AskLocal: Send + Sync {
    fn ask<'a>(
        &'a self,
        question: &'a Question,
    ) -> Pin<Box<dyn Future<Output = Result<Report>> + Send + 'a>>;
}

/// Asks by running programs in the checkout. Dropping what it returns, or
/// running out of time, kills what runs, with whatever that started.
#[derive(Debug, Clone, Copy)]
pub struct Programs {
    limit: Duration,
    most: usize,
}

impl Default for Programs {
    fn default() -> Self {
        Self {
            limit: LIMIT,
            most: MOST,
        }
    }
}

impl Programs {
    /// With other limits than [`LIMIT`] and what a program may print.
    #[must_use]
    pub fn within(limit: Duration, most: usize) -> Self {
        Self { limit, most }
    }

    async fn answer(&self, question: &Question) -> Result<Report> {
        let checkout = &question.checkout;
        let report = match &checkout.tool {
            LocalTool::Off => Report::default(),
            LocalTool::Git => branches::read(question, self.most).await?,
            LocalTool::Command(whole) => {
                let [program, args @ ..] = &whole[..] else {
                    bail!("the command is empty");
                };
                let mut command = std::process::Command::new(program);
                command.args(args).current_dir(&checkout.path);
                let ended = run(command, self.most).await?;
                if !ended.status.success() {
                    let said = ended.said();
                    let why = if said.is_empty() { "" } else { ": " };
                    bail!("`{program}` ended with {}{why}{said}", ended.status);
                }
                parse(&ended.stdout, &checkout.repos)
                    .wrap_err_with(|| format!("what `{program}` printed isn't an answer"))?
            }
        };
        Ok(report)
    }
}

impl AskLocal for Programs {
    fn ask<'a>(
        &'a self,
        question: &'a Question,
    ) -> Pin<Box<dyn Future<Output = Result<Report>> + Send + 'a>> {
        Box::pin(async move {
            tokio::time::timeout(self.limit, self.answer(question))
                .await
                .map_err(|_| eyre!("it took longer than {}s", self.limit.as_secs()))?
        })
    }
}

/// A program that ran to its end.
struct Ended {
    status: ExitStatus,
    stdout: Vec<u8>,
    /// The end of its stderr.
    stderr: Vec<u8>,
}

impl Ended {
    /// The end of its stderr, on one line.
    fn said(&self) -> String {
        let text = String::from_utf8_lossy(&self.stderr);
        let words: Vec<&str> = text.split_whitespace().collect();
        words.join(" ")
    }
}

/// Runs `command` to its end, without a GitHub token, stdin or a program
/// found through a directory relative to where it runs. It fails if that
/// prints more than `most`. In a process group of its own, which is killed if
/// this is dropped before the end.
async fn run(mut command: std::process::Command, most: usize) -> Result<Ended> {
    let program = command.get_program().to_string_lossy().into_owned();
    confine(&mut command, std::env::vars_os().map(|(name, _)| name));
    let mut command = tokio::process::Command::from(command);
    let mut child = command
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()
        .wrap_err_with(|| format!("starting `{program}`"))?;
    let group = child.id().map(KillGroup);
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let stdout = async {
        let Some(stdout) = stdout else {
            return Ok(Vec::new());
        };
        let mut read = Vec::new();
        let more = u64::try_from(most).unwrap_or(u64::MAX).saturating_add(1);
        stdout.take(more).read_to_end(&mut read).await?;
        if read.len() > most {
            bail!("`{program}` printed more than {most} bytes");
        }
        Ok(read)
    };
    let stderr = async {
        match stderr {
            Some(stderr) => tail(stderr).await,
            None => Ok(Vec::new()),
        }
    };
    let (stdout, stderr) = tokio::try_join!(stdout, stderr)?;
    let status = child
        .wait()
        .await
        .wrap_err_with(|| format!("waiting for `{program}`"))?;
    // It ended by itself, and what it left running, such as a daemon, may.
    std::mem::forget(group);
    Ok(Ended {
        status,
        stdout,
        stderr,
    })
}

/// Takes from what `command` would inherit, the variables `inherited`, those
/// that may carry a GitHub token, and from its `PATH` what would have it find
/// programs in the checkout.
fn confine(command: &mut std::process::Command, inherited: impl Iterator<Item = OsString>) {
    for var in inherited.filter(|name| is_token_var(name)) {
        command.env_remove(var);
    }
    match absolute_only(std::env::var_os("PATH")) {
        Some(path) => command.env("PATH", path),
        // The system's own directories are then looked in.
        None => command.env_remove("PATH"),
    };
}

/// The last [`TAIL`] bytes of `from`, all of which is read.
async fn tail(mut from: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut next = [0; TAIL];
    loop {
        let read = from.read(&mut next).await?;
        if read == 0 {
            return Ok(kept);
        }
        kept.extend_from_slice(&next[..read]);
        let extra = kept.len().saturating_sub(TAIL);
        kept.drain(..extra);
    }
}

/// `path` less the directories that depend on where a program runs, which in
/// a checkout can hold what a PR put there. `None` if that leaves none, since
/// an empty `PATH` is the current directory.
fn absolute_only(path: Option<OsString>) -> Option<OsString> {
    let path = path?;
    let absolute = std::env::split_paths(&path).filter(|dir| dir.is_absolute());
    let path = std::env::join_paths(absolute).ok()?;
    (!path.is_empty()).then_some(path)
}

/// `git` in the checkout at `path`, set to only read: no lock it could do
/// without, no fetch of what a partial clone lacks, no hook, pager, prompt or
/// file watcher, and no repository but this one, whatever the environment
/// `serve` was started in says.
fn git(path: &Path, args: &[&str]) -> std::process::Command {
    const KEPT: [&str; 4] = [
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_EXEC_PATH",
    ];
    let mut command = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("GIT_") && !KEPT.contains(&&*text) {
            command.env_remove(name);
        }
    }
    if let Some(parent) = path.parent() {
        command.env("GIT_CEILING_DIRECTORIES", parent);
    }
    command
        .args(["--no-pager", "--no-optional-locks", "--no-replace-objects"])
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .arg("-C")
        .arg(path)
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        // For a git from before that: no transport is one it may use.
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_never_found_relative_to_the_checkout() {
        let path = |text: &str| Some(OsString::from(text));
        assert_eq!(
            absolute_only(path("/bin:.::tools:/usr/bin")),
            path("/bin:/usr/bin")
        );
        assert_eq!(absolute_only(None), None);
        // An empty one would mean the directory it runs in.
        assert_eq!(absolute_only(path(".:tools")), None);
    }

    #[test]
    fn a_program_is_given_no_github_token() {
        let mut command = std::process::Command::new("spin");
        let inherited = ["GITHUB_TOKEN", "HOME", "GH_TOKEN", "GH_HOST"];
        confine(&mut command, inherited.into_iter().map(OsString::from));
        let taken = command.get_envs().filter(|(_, value)| value.is_none());
        let taken: Vec<_> = taken.map(|(name, _)| name).collect();
        assert_eq!(taken, ["GH_TOKEN", "GITHUB_TOKEN"]);
    }

    #[tokio::test]
    async fn only_the_end_of_stderr_is_kept() {
        let long = [vec![b'a'; 3 * TAIL], b"the end".to_vec()].concat();
        let kept = tail(&long[..]).await.unwrap();
        assert_eq!(kept.len(), TAIL);
        assert!(kept.ends_with(b"the end"));
    }
}
