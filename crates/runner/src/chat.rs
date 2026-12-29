//! An interactive session with the agent that did a review, resumed in a
//! copy of that review's worktree.
//!
//! It keeps the review's limits: `--restricted` and `--strict-mcp-config`,
//! so the PR's own `.claude/settings.json` and `.mcp.json` don't load, the
//! profile's tools, or a fixed set when edits are allowed, and no GitHub
//! token. It can ask `serve` for repositories as the review could.

use std::{
    fs::{File, TryLockError},
    path::{Path, PathBuf},
    process::Command,
};

use sanic_core::config::Reach;

use crate::{
    claude::{NO_BACKGROUND, OWN_SYSTEM_PROMPT, SESSION_VARS, TOKEN_VARS, token_vars},
    extra::{Extras, Owner},
    prompt::{self, ChatAsks},
};

/// The tools a chat with `--allow-edits` gets, whatever the profile's are:
/// no Agent or Skill, so nothing it loads can edit beside it.
pub const EDIT_TOOLS: &str = "Read,Grep,Glob,Edit,Write";

/// How to resume a run's session. The web dashboard shows
/// [`ChatCommand::shell_line`] to copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatCommand {
    /// `runner.claude`.
    pub program: PathBuf,
    pub session_id: String,
    /// The run's worktree, which must be where the review ran: Claude Code
    /// keys sessions by directory.
    pub cwd: PathBuf,
    /// The run's other directories: its run dir, procedure, skills and
    /// reference snapshots, and `read_paths`.
    pub add_dirs: Vec<PathBuf>,
    /// The run's `sanic` plugin, if it had one.
    pub plugin_dir: Option<PathBuf>,
    /// The profile's tools, unless edits are allowed.
    pub tools: Vec<String>,
    /// [`EDIT_TOOLS`] in place of `tools`. Only the worktree is given
    /// then, so nothing outside it can be edited.
    pub allow_edits: bool,
    /// How it asks `serve` for more, if it can.
    pub asks: Option<ChatTools>,
    /// What it can ask for.
    pub reach: Reach,
}

/// What a chat needs to ask `serve` for more. They're named before they're
/// there, so that the dashboard can show the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatTools {
    /// Its `--mcp-config`.
    pub config: PathBuf,
    /// Whether it may ask for other repositories.
    pub repositories: bool,
    /// The names of the data tools it may call.
    pub data: Vec<String>,
    /// Where what it asks for lands, in its run's directory.
    pub dir: PathBuf,
    /// Where what runs ask for lands, until they end.
    pub runs_had: PathBuf,
}

impl ChatTools {
    /// Those of a chat with run `run` that has the repository tools alone.
    #[must_use]
    pub fn of(data_dir: &Path, run: i64) -> Self {
        let extras = Extras::in_data_dir(data_dir);
        Self {
            config: data_dir
                .join("runs")
                .join(run.to_string())
                .join("chat.json"),
            repositories: true,
            data: Vec::new(),
            dir: extras.dir(Owner::Chat(run)),
            runs_had: extras.root().to_owned(),
        }
    }

    /// The file that says where what its session had checked out is now.
    #[must_use]
    pub fn given_back(&self) -> PathBuf {
        self.dir.join("given-back.md")
    }
}

impl ChatCommand {
    fn args(&self) -> Vec<String> {
        let tools = if self.allow_edits {
            EDIT_TOOLS.to_owned()
        } else {
            self.tools.join(",")
        };
        let asks = match &self.asks {
            None => ChatAsks::Nothing,
            Some(tools) if !tools.repositories => ChatAsks::Nothing,
            Some(_) if self.allow_edits => ChatAsks::Searches,
            Some(tools) => ChatAsks::Everything {
                given_back: tools.given_back(),
                gone: tools.runs_had.clone(),
            },
        };
        let data = self.asks.as_ref().map_or(&[][..], |tools| &tools.data);
        let mut allowed = vec![tools.clone()];
        allowed.extend(asks.tools().iter().map(ToString::to_string));
        allowed.extend(data.iter().map(|name| prompt::data_tool(name)));
        let mut args: Vec<String> = [
            "--resume",
            &self.session_id,
            OWN_SYSTEM_PROMPT[0],
            OWN_SYSTEM_PROMPT[1],
            "--restricted",
            "--strict-mcp-config",
            "--tools",
            &tools,
            "--allowedTools",
            &allowed.join(","),
            // The review's system prompt isn't kept with its session.
            "--append-system-prompt",
            &prompt::chat_environment(&asks, data, &self.reach),
        ]
        .map(String::from)
        .into();
        if let Some(tools) = &self.asks {
            args.push("--mcp-config".into());
            args.push(tools.config.display().to_string());
        }
        if !self.allow_edits {
            for dir in &self.add_dirs {
                args.push("--add-dir".into());
                args.push(dir.display().to_string());
            }
            if let Some(dir) = &self.plugin_dir {
                args.push("--plugin-dir".into());
                args.push(dir.display().to_string());
            }
        }
        args
    }

    /// The command, ready to run in the foreground.
    #[must_use]
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.current_dir(&self.cwd).args(self.args());
        for var in token_vars() {
            cmd.env_remove(var);
        }
        for var in SESSION_VARS {
            cmd.env_remove(var);
        }
        if self.asks.is_some() {
            cmd.env(NO_BACKGROUND.0, NO_BACKGROUND.1);
        }
        cmd
    }

    /// The same, as one shell line to paste: `cd <worktree> && env -u …
    /// claude …`, unsetting [`unset_vars`].
    #[must_use]
    pub fn shell_line(&self) -> String {
        self.shell_line_unsetting(&unset_vars())
    }

    fn shell_line_unsetting(&self, vars: &[String]) -> String {
        let mut words = vec!["env".to_owned()];
        for var in vars {
            words.push("-u".into());
            words.push(quote(var));
        }
        if self.asks.is_some() {
            words.push(format!("{}={}", NO_BACKGROUND.0, NO_BACKGROUND.1));
        }
        words.push(quote(&self.program.display().to_string()));
        words.extend(self.args().iter().map(|a| quote(a)));
        format!(
            "cd {} && {}",
            quote(&self.cwd.display().to_string()),
            words.join(" ")
        )
    }
}

/// What a pasted chat command unsets: [`TOKEN_VARS`] and what Claude Code sets
/// for a session's programs, which the terminal it's pasted in may have, then
/// any other token variable set here.
#[must_use]
pub fn unset_vars() -> Vec<String> {
    let known: Vec<String> = TOKEN_VARS
        .iter()
        .chain(&SESSION_VARS)
        .map(|&v| v.to_owned())
        .collect();
    let extra: Vec<String> = token_vars()
        .into_iter()
        .filter_map(|name| name.into_string().ok())
        .filter(|name| !known.contains(name))
        .collect();
    known.into_iter().chain(extra).collect()
}

/// `word` as a single POSIX shell word.
#[must_use]
pub fn quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Where a run's worktree lives, which a chat must reuse.
#[must_use]
pub fn worktree_path(data_dir: &Path, run_id: i64) -> PathBuf {
    data_dir.join("worktrees").join(run_id.to_string())
}

/// Where what guards the agents' tools is, `serve`'s socket among it.
#[must_use]
pub fn tools_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("mcp")
}

/// The file that's there for as long as chat `chat` isn't over, and locked by
/// its process, if it has one.
#[must_use]
pub fn lock_path(data_dir: &Path, chat: i64) -> PathBuf {
    tools_dir(data_dir).join(format!("chat-{chat}.lock"))
}

/// Whether chat `chat`, which is on record in the worktree of run
/// `worktree_run`, is still open. One that was only `printed` has no process,
/// so it goes by its worktree.
#[must_use]
pub fn is_open(data_dir: &Path, chat: i64, worktree_run: i64, printed: bool) -> bool {
    let Ok(lock) = File::open(lock_path(data_dir, chat)) else {
        return false;
    };
    if printed {
        return worktree_path(data_dir, worktree_run).exists();
    }
    matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(allow_edits: bool) -> ChatCommand {
        ChatCommand {
            program: "/opt/my claude".into(),
            session_id: "sess-9".into(),
            cwd: "/data/worktrees/3".into(),
            add_dirs: vec!["/data/runs/3".into(), "/src/lib's".into()],
            plugin_dir: Some("/data/runs/3/plugin".into()),
            tools: ["Read", "Grep", "Glob", "Agent", "Skill"]
                .map(String::from)
                .into(),
            allow_edits,
            asks: None,
            reach: Reach::default(),
        }
    }

    fn asking(allow_edits: bool) -> ChatCommand {
        ChatCommand {
            asks: Some(ChatTools::of(Path::new("/data"), 3)),
            ..chat(allow_edits)
        }
    }

    fn args(chat: &ChatCommand) -> Vec<String> {
        let command = chat.command();
        let args = command.get_args();
        args.map(|a| a.to_string_lossy().into_owned()).collect()
    }

    /// A tool that isn't in `--allowedTools` would have you asked about every
    /// call.
    #[test]
    fn a_chat_that_can_ask_names_the_tools_it_has() {
        let has = |args: &[String], pair: [&str; 2]| args.windows(2).any(|a| a == pair);
        let asks = args(&asking(false));
        let tools = "Read,Grep,Glob,Agent,Skill,mcp__sanic__search_code,mcp__sanic__checkout_repo";
        for pair in [
            ["--allowedTools", tools],
            ["--tools", "Read,Grep,Glob,Agent,Skill"],
            ["--mcp-config", "/data/runs/3/chat.json"],
            ["--add-dir", "/data/runs/3"],
        ] {
            assert!(has(&asks, pair), "{pair:?}: {asks:?}");
        }
        // Each directory more is one more that Claude Code asks you to trust.
        let dirs = |args: &[String]| args.iter().filter(|arg| *arg == "--add-dir").count();
        assert_eq!(dirs(&asks), dirs(&args(&chat(false))));
        assert!(asking(false).asks.unwrap().dir.starts_with("/data/runs/3"));
        let edits = args(&asking(true));
        let tools = "Read,Grep,Glob,Edit,Write,mcp__sanic__search_code";
        assert!(has(&edits, ["--allowedTools", tools]), "{edits:?}");
        assert!(!edits.contains(&"--add-dir".to_owned()), "{edits:?}");
        for (command, waits) in [
            (asking(false), true),
            (asking(true), true),
            (chat(false), false),
        ] {
            let (name, value) = NO_BACKGROUND;
            let set = command
                .command()
                .get_envs()
                .any(|(n, v)| n == name && v.is_some());
            let pasted = command
                .shell_line()
                .contains(&format!(" {name}={value} '/opt/my claude'"));
            assert_eq!((set, pasted), (waits, waits));
        }
    }

    #[test]
    fn what_a_chat_is_told_fits_on_a_line_and_matches_its_tools() {
        let everything = ChatAsks::Everything {
            given_back: "/data/runs/3/chat/given-back.md".into(),
            gone: "/data/extra".into(),
        };
        for asks in [ChatAsks::Nothing, ChatAsks::Searches, everything] {
            let told = prompt::chat_environment(&asks, &[], &Reach::default());
            assert!(!told.contains(['\n', '\'']), "{told}");
            let whole = matches!(asks, ChatAsks::Everything { .. });
            assert_eq!(told.contains("given-back.md"), whole);
            // A regeneration in its session said where things were then.
            assert_eq!(told.contains("Everything under `/data/extra`"), whole);
            assert_eq!(told.contains("serve_unavailable"), !asks.tools().is_empty());
        }
    }

    #[test]
    fn a_chat_can_have_data_tools_with_other_repositories_or_without() {
        for (repositories, names) in [
            (
                true,
                "mcp__sanic__search_code,mcp__sanic__checkout_repo,mcp__sanic__log",
            ),
            (false, "mcp__sanic__log"),
        ] {
            let data = vec!["log".to_owned()];
            let chat = ChatCommand {
                asks: Some(ChatTools {
                    repositories,
                    data,
                    ..ChatTools::of(Path::new("/data"), 3)
                }),
                ..chat(false)
            };
            let args = args(&chat);
            assert!(args.contains(&format!("Read,Grep,Glob,Agent,Skill,{names}")));
            assert!(args.contains(&"/data/runs/3/chat.json".to_owned()));
            let told = args.iter().find(|arg| arg.contains("`mcp__sanic__log`"));
            let told = told.unwrap();
            assert!(!told.contains(['\n', '\'']), "{told}");
            assert_eq!(told.contains("given-back.md"), repositories);
        }
    }

    #[test]
    fn a_chat_keeps_the_reviews_limits() {
        let cmd = chat(false).command();
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--resume",
                "sess-9",
                "--system-prompt-snapshot",
                "off",
                "--restricted",
                "--strict-mcp-config",
                "--tools",
                "Read,Grep,Glob,Agent,Skill",
                "--allowedTools",
                "Read,Grep,Glob,Agent,Skill",
                "--append-system-prompt",
                &*prompt::chat_environment(&ChatAsks::Nothing, &[], &Reach::default()),
                "--add-dir",
                "/data/runs/3",
                "--add-dir",
                "/src/lib's",
                "--plugin-dir",
                "/data/runs/3/plugin",
            ]
        );
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/data/worktrees/3")));
        let mut removed: Vec<_> = cmd
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_owned())
            .collect();
        removed.sort();
        let mut expected = token_vars();
        expected.extend(SESSION_VARS.map(Into::into));
        expected.sort();
        expected.dedup();
        assert_eq!(removed, expected);
    }

    #[test]
    fn a_pasted_chat_unsets_the_known_token_vars_first() {
        let vars = unset_vars();
        assert_eq!(vars[..TOKEN_VARS.len()], *TOKEN_VARS);
        assert!(chat(false).shell_line().starts_with(
            "cd /data/worktrees/3 && env -u GITHUB_TOKEN -u GH_TOKEN -u GITHUB_ENTERPRISE_TOKEN \
             -u GH_ENTERPRISE_TOKEN "
        ));
        // One copied from within a session of Claude Code's isn't part of it.
        let line = chat(false).shell_line();
        for var in SESSION_VARS {
            assert!(line.contains(&format!(" -u {var} ")), "{var}: {line}");
        }
    }

    #[test]
    fn edits_confine_the_agent_to_the_worktree() {
        let cmd = chat(true).command();
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2).any(|a| a == ["--tools", EDIT_TOOLS]),
            "the profile's Agent and Skill aren't kept: {args:?}"
        );
        assert!(!args.contains(&"--add-dir".to_owned()));
        assert!(!args.contains(&"--plugin-dir".to_owned()));
    }

    #[test]
    fn the_shell_line_quotes_what_needs_it() {
        assert_eq!(
            chat(false).shell_line_unsetting(&["GH_TOKEN".into(), "odd name".into()]),
            format!(
                "cd /data/worktrees/3 && env -u GH_TOKEN -u 'odd name' '/opt/my claude' \
                 --resume sess-9 --system-prompt-snapshot off --restricted \
                 --strict-mcp-config --tools Read,Grep,Glob,Agent,Skill \
                 --allowedTools Read,Grep,Glob,Agent,Skill \
                 --append-system-prompt {} \
                 --add-dir /data/runs/3 --add-dir '/src/lib'\\''s' \
                 --plugin-dir /data/runs/3/plugin",
                quote(&prompt::chat_environment(
                    &ChatAsks::Nothing,
                    &[],
                    &Reach::default()
                ))
            )
        );
    }
}
