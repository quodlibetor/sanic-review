//! "Chat with the reviewer": the commands that resume the agent session of
//! a PR's latest review, to copy into a terminal. The dashboard runs
//! nothing; `sanic-review chat` does the work where you paste it.

use std::path::PathBuf;

use maud::{Markup, html};
use sanic_core::{pr::PrKey, repo::Visibility};
use sanic_runner::{
    chat::quote,
    review::{ReferenceDir, ReviewRunner, SnapshotDir},
    snapshot::Snapshots,
};
use sanic_store::SessionRun;

use crate::{App, hold};

/// `sanic-review chat <args>` against `serve`'s own config and data, run
/// by the binary `serve` is, so the pasted command agrees with it.
fn cli(app: &App, args: &str) -> String {
    let program = sanic_runner::program::own().map_or_else(
        |_| "sanic-review".to_owned(),
        |exe| quote(&exe.display().to_string()),
    );
    format!(
        "{program} chat {args} --config {} --data-dir {}",
        quote(&app.config_path.display().to_string()),
        quote(&app.data_dir.display().to_string())
    )
}

/// Keeps those of `read_paths` that are among the `given`, as they resolve.
/// Pasting the `claude` line records nothing, so it may name only what the
/// run has on record; `--print-command` adds the profile's new ones.
fn keep_recorded(read_paths: &mut Vec<PathBuf>, given: &[PathBuf]) {
    read_paths.retain(|path| {
        path.canonicalize()
            .is_ok_and(|resolved| given.contains(&resolved))
    });
}

/// The command `sanic-review chat` runs for `session`, or why it can't be
/// worked out now, which `sanic-review chat` would refuse for too.
fn claude_line(app: &App, session: &SessionRun) -> Result<String, String> {
    let run = &session.run;
    let mut settings = app
        .control
        .run_settings(&run.request.profile)
        .map_err(|err| format!("{err:#}"))?;
    let (recorded, given, data_tools, visible) = {
        let store = app.store();
        store
            .run_references(run.id)
            .and_then(|references| {
                let given = store.given_read_paths(run.id)?;
                let data_tools = store.given_data_tools(run.id)?;
                Ok((references, given, data_tools, store.visibilities()?))
            })
            .map_err(|err| format!("{err:#}"))?
    };
    // As last looked up, which a run or `--print-command` does.
    settings.profile.narrow(&run.request.key.repo, &visible);
    let private = visible.get(&run.request.key.repo) == Some(&Visibility::Private);
    (settings.profile.data_tools).retain(|tool| private && data_tools.contains(&tool.name));
    // Which says too little to name them by.
    settings.profile.reach = settings.profile.reach.unnamed();
    if let Some(given) = given {
        keep_recorded(&mut settings.profile.read_paths, &given);
    }
    let snapshots = Snapshots::in_data_dir(&app.data_dir);
    // `--print-command` puts them there, as `sanic-review chat` does.
    settings.references = recorded
        .into_iter()
        .filter(|reference| settings.profile.reach.covers(&reference.repo))
        .map(|reference| ReferenceDir {
            dir: reference
                .at
                .as_ref()
                .map(|at| SnapshotDir::Unheld(snapshots.path(&reference.repo, &at.commit))),
            reference,
        })
        .collect();
    Ok(ReviewRunner::new(&app.data_dir)
        .chat_command(run, &session.session_id, &settings, false)
        .shell_line())
}

/// The PR page's chat section, if a review of `key` has a session: the
/// run the page shows, `shown`, if it has one, else the latest that does. A failed read shows in the section, not instead of
/// the page.
pub fn section(app: &App, key: &PrKey, shown: Option<i64>) -> Option<Markup> {
    let found = {
        let store = app.store();
        match shown.map(|id| store.session_run(id)).transpose() {
            Ok(Some(Some(session))) => Ok(Some(session)),
            Ok(_) => store.latest_session_run(key),
            Err(err) => Err(err),
        }
    };
    let session = match found {
        Ok(session) => session?,
        Err(err) => {
            tracing::warn!(url = %key.url(), "finding a session to chat with failed: {err:?}");
            return Some(html! {
                section.chat #chat {
                    h2 { "Chat with the reviewer" }
                    p.error { "Couldn't look for a session to chat with: " (format!("{err:#}")) }
                }
            });
        }
    };
    let id = session.run.id;
    let claude = claude_line(app, &session);
    // A chat loads the PR's own skills and agents too.
    let hold = app
        .store()
        .run_claude_hold(&session.run)
        .unwrap_or_else(|err| {
            tracing::warn!(url = %key.url(), "reading the PR's `.claude` hold failed: {err:?}");
            None
        });
    Some(html! {
        section.chat #chat {
            h2 {
                "Chat with the reviewer "
                span.dim { "run " (id) @if claude.is_ok() { " · paste into a terminal" } }
            }
            @if let Some(hold) = &hold { (hold::run_warning(key, hold)) }
            @match &claude {
                Err(why) => { p.error { "Can't chat with run " (id) ": " (why) } }
                Ok(line) => {
                    (copy_row("chat-command", &cli(app, &id.to_string())))
                    p.note {
                        "Checks the review's worktree out again and removes it when the chat "
                        "ends. Read-only, no GitHub token; add " code { "--allow-edits" }
                        " to let it edit that copy."
                    }
                    details {
                        summary { "Run claude yourself instead" }
                        ol {
                            li {
                                span { "Check out the worktree and print the claude line" }
                                (copy_row("print-command", &cli(app, &format!("--print-command {id}"))))
                            }
                            li {
                                span { "Run it" }
                                (copy_row("claude-command", line))
                            }
                            li {
                                span { "Remove the worktree afterwards" }
                                (copy_row("cleanup-command", &cli(app, &format!("--cleanup {id}"))))
                            }
                        }
                    }
                }
            }
        }
    })
}

/// A command on one line, scrolling sideways rather than wrapping, with a
/// button that copies it.
fn copy_row(id: &str, command: &str) -> Markup {
    html! {
        div.copyrow {
            pre #(id) { (command) }
            // Named by the command it copies, where there are several.
            button.btn type="button" data-copy={ "#" (id) } aria-describedby=(id) { "Copy" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_claude_line_names_only_read_paths_on_record() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in ["had", "new"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        let had = root.join("new/../had");
        let mut read_paths = vec![had.clone(), root.join("new"), root.join("missing")];
        keep_recorded(&mut read_paths, &[root.join("had"), root.join("missing")]);
        assert_eq!(read_paths, [had]);
    }
}
