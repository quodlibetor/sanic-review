//! What a run's agent had beyond its PR, on the PR's page: the snapshots it
//! started with, what it asked `serve` for, and what it went without. Much of
//! it is what the agent or GitHub said, so text is cleaned and cut, and links
//! are only made here, from names and commits that could be GitHub's.
//!
//! Only you see the page, so it names the repositories a public PR's agent
//! wasn't told of. Nothing here goes in a draft or to be copied or posted.

use axum::{
    Router,
    extract::{Path, State},
    routing::get,
};
use maud::{Markup, html};
use sanic_core::{
    label::{clean_text, visible_text},
    pr::PrKey,
    repo::RepoName,
    run::Reference,
};
use sanic_runner::chat::is_open;
use sanic_store::{Asked, DataCall, OpenChat, ReviewRun, RunContext, SearchAsked};

use crate::{
    App, Error, Shared,
    page::first_line,
    pr::{short, when},
    pr_href,
    submit::RunPath,
    tool_outputs,
};

/// The most of one text shown.
const MAX_TEXT: usize = 200;
/// The most rows shown of one list. Chats add to a run's without end.
const MAX_ROWS: usize = 100;

pub fn routes() -> Router<Shared> {
    Router::new().route(
        "/pr/{owner}/{name}/{number}/runs/{run}/beside",
        get(fragment),
    )
}

/// Who can still ask for something.
struct Asking {
    run: bool,
    chats: Vec<i64>,
}

impl Asking {
    fn can(&self, chat: Option<i64>) -> bool {
        chat.map_or(self.run, |chat| self.chats.contains(&chat))
    }

    fn any(&self) -> bool {
        self.run || !self.chats.is_empty()
    }
}

/// `run`'s line of what it had, folded, which rereads itself while its agent or a
/// chat with it can ask for more. Empty for one with nothing to say.
pub fn section(app: &App, key: &PrKey, run: &ReviewRun) -> Markup {
    let read = || {
        let store = app.store();
        // One that's over stays on record until what it left is gone.
        let open = |c: &OpenChat| is_open(&app.data_dir, c.id, c.worktree_run, c.printed);
        let chats = store.open_chats()?.into_iter();
        let chats = chats.filter(|c| c.run == run.id && open(c));
        let asking = Asking {
            run: matches!(run.status.as_str(), "queued" | "running"),
            chats: chats.map(|chat| chat.id).collect(),
        };
        let mut context = store.run_context(run.id)?;
        // What a checkout that failed came to is on record after it.
        let failed = |a: &Asked| a.reference.at.is_some() && a.reference.error.is_some();
        context.asked.retain(|asked| !failed(asked));
        color_eyre::Result::<_>::Ok((asking, context))
    };
    let (asking, context) = match read() {
        Ok(read) => read,
        Err(err) => {
            tracing::warn!(url = %key.url(), "reading what run {} had failed: {err:?}", run.id);
            return html! { div #runcontext { span.error { "Context: couldn't be read" } } };
        }
    };
    let on = asking.any();
    let from = format!("{}/runs/{}/beside", pr_href(key), run.id);
    html! {
        div #runcontext hx-get=[on.then_some(from)] hx-trigger=[on.then_some(crate::live::TRIGGER)]
            hx-swap=[on.then_some("outerHTML")] {
            (shown(run.id, &context, &asking))
        }
    }
}

/// Whether `run`'s agent couldn't use sanic-review's tools, which is on record
/// once it has ended.
pub fn had_no_tools(app: &App, key: &PrKey, run: &ReviewRun) -> bool {
    app.store().run_context(run.id).map_or_else(
        |err| {
            tracing::warn!(url = %key.url(), "reading what run {} had failed: {err:?}", run.id);
            false
        },
        |context| context.tools_error.is_some(),
    )
}

/// The same alone, for its rereads. They don't load the page, which would
/// record a view each time. A run that's gone has none, which ends them.
async fn fragment(State(app): State<Shared>, Path(path): Path<RunPath>) -> Result<Markup, Error> {
    let key = path.pr().key()?;
    let runs = app.store().review_runs(&key).map_err(Error::pr(&key))?;
    let run = runs.iter().find(|run| run.id == path.run);
    Ok(run.map_or_else(
        || html! { div #runcontext {} },
        |run| section(&app, &key, run),
    ))
}

fn shown(run: i64, context: &RunContext, asking: &Asking) -> Markup {
    let summary = summary(context, asking);
    if summary.is_empty() {
        return html! {};
    }
    let (back, asked): (Vec<_>, Vec<_>) = context.asked.iter().partition(|a| a.given_back);
    html! {
        details.runctx id={ "context-" (run) } {
            summary { "Context it had: " (summary.join(", ")) }
            @if let Some(why) = &context.tools_error {
                p { span.stag.t-bad { "no tools" } " The agent couldn't use "
                    "sanic-review's own: " (text(why)) "." }
            }
            @if context.narrowed {
                p {
                    "Anyone may read a review of this PR, or GitHub didn't say who may, so its "
                    "agent got only public repositories, and no data tools."
                }
            }
            (list("Left out, which the agent wasn't told by name", &context.withheld, repo_link))
            (list("Snapshots it started with", &context.references, |r| snapshot(r, false)))
            (list("Given back from the session it goes on in", &back, |a| checkout(a, asking)))
            (list("Asked for", &asked, |a| checkout(a, asking)))
            (list("Searches", &context.searches, |s| search(s, asking)))
            (list("Data tools it could call", &context.data_tools, |t| html! { code { (text(t)) } }))
            (list("Calls of data tools", &context.data_calls, |c| data_call(c, asking)))
            @if !context.data_calls.is_empty() {
                p { a href=(tool_outputs::href(run)) { "What they said" } }
            }
        }
    }
}

/// How many of each there are, leaving out those there are none of.
fn summary(context: &RunContext, asking: &Asking) -> Vec<String> {
    let had = |back| {
        let got = |a: &&Asked| a.given_back == back && a.landed;
        context.asked.iter().filter(got).count()
    };
    let refused = context.references.iter().filter(|r| r.at.is_none()).count()
        + (context.asked.iter())
            .filter(|a| a.reference.at.is_none() && a.reference.error.as_deref() != Some(STALE))
            .count()
        + (context.searches.iter())
            .filter(|s| s.error.is_some() && !under_way(s.error.as_deref(), s.chat, asking))
            .count()
        + (context.data_calls.iter())
            .filter(|c| c.error.is_some() && !under_way(c.error.as_deref(), c.chat, asking))
            .count();
    let landing = |can| {
        let one = |a: &&Asked| a.reference.at.is_some() && !a.landed && asking.can(a.chat) == can;
        context.asked.iter().filter(one).count()
    };
    let under_way = landing(true)
        + (context.searches.iter())
            .filter(|s| under_way(s.error.as_deref(), s.chat, asking))
            .count()
        + (context.data_calls.iter())
            .filter(|c| under_way(c.error.as_deref(), c.chat, asking))
            .count();
    let snapshots = context.references.iter().filter(|r| r.at.is_some()).count();
    let searches = context.searches.len();
    let calls = context.data_calls.len();
    let mut said: Vec<String> = [
        (
            snapshots,
            if snapshots == 1 {
                "snapshot"
            } else {
                "snapshots"
            },
        ),
        (had(true), "given back"),
        (had(false), "checked out"),
        (searches, if searches == 1 { "search" } else { "searches" }),
        (
            calls,
            if calls == 1 {
                "data tool call"
            } else {
                "data tool calls"
            },
        ),
        (under_way, "under way"),
        (landing(false), "cut short"),
        (refused, "not given"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    if context.narrowed {
        said.push("public repositories only".into());
    }
    if context.tools_error.is_some() {
        said.push("no tools".into());
    }
    if said.is_empty() && !context.data_tools.is_empty() {
        said.push("data tools".into());
    }
    said
}

fn list<T>(heading: &str, rows: &[T], row: impl Fn(&T) -> Markup) -> Markup {
    html! {
        @if !rows.is_empty() {
            h3 { (heading) }
            ul {
                @for one in rows.iter().take(MAX_ROWS) { li { (row(one)) } }
                @if rows.len() > MAX_ROWS {
                    li.dim { "and " (rows.len() - MAX_ROWS) " more" }
                }
            }
        }
    }
}

/// A reference repository at its commit, with when it was `looked` at. Its
/// error is git's, which can name a `github.git_url` with credentials in it,
/// so the page only says that there is one.
pub fn snapshot(of: &Reference, looked: bool) -> Markup {
    html! {
        (repo_link(&of.repo))
        @if let Some(at) = &of.at {
            " " (branch(&at.branch)) " at " (commit_link(&of.repo, &at.commit))
            @if looked { ", looked at " (when(&at.looked_at)) }
            @if of.error.is_some() {
                " " span.stag.t-wait { "stale" } " looking again failed; serve's log says why"
            }
        } @else {
            " " (not_given("t-bad", "fetching it failed; serve's log says why"))
        }
    }
}

fn checkout(asked: &Asked, asking: &Asking) -> Markup {
    let Reference { repo, at, error } = &asked.reference;
    html! {
        @match asked.pr {
            Some(pr) => (pr_link(repo, pr)),
            None => (repo_link(repo)),
        }
        @if let Some(at) = at {
            @if asked.pr.is_none() { " " (branch(&at.branch)) }
            " at " (commit_link(repo, &at.commit))
            @if asked.pr.is_some() { ", into " (branch(&at.branch)) }
            @if !asked.landed {
                @if asking.can(asked.chat) {
                    " " span.stag.t-run { "under way" }
                } @else {
                    " " span.stag.t-wait { "cut short" } " the agent may have read some of it"
                }
            }
        } @else if error.as_deref() == Some(STALE) {
            " " span.stag.t-wait { "stale" } " it couldn't be refreshed, so the agent kept the "
            "commit it had"
        } @else {
            @let error = error.as_deref().unwrap_or_default();
            " " (not_given(refusal_tone(error), &why(error)))
        }
        (by(asked.chat))
    }
}

fn search(s: &SearchAsked, asking: &Asking) -> Markup {
    let filters = [
        ("repo", &s.repo),
        ("path", &s.path),
        ("extension", &s.extension),
        ("language", &s.language),
    ];
    html! {
        code { (text(&s.query)) }
        @for (name, value) in filters {
            @if let Some(value) = value { " " (name) " " code { (text(value)) } }
        }
        @if s.page > 1 { " page " (s.page) }
        " "
        @if under_way(s.error.as_deref(), s.chat, asking) {
            span.stag.t-run { "under way" }
        } @else if let Some(error) = &s.error {
            span.stag.(refusal_tone(error)) { "no answer" } " " (text(&why(error)))
        } @else {
            span.dim { "→" } " " (s.given) @if s.given == 1 { " result" } @else { " results" }
            @for (i, repo) in s.repos.iter().take(MAX_ROWS).enumerate() {
                @if i == 0 { " from " } @else { ", " }
                (repo_link(repo))
            }
            @if s.dropped > 0 { "; " (s.dropped) " left out, as not the agent's to have" }
        }
        (by(s.chat))
    }
}

/// What it answered isn't on record: the transcript and Tool outputs have it.
fn data_call(call: &DataCall, asking: &Asking) -> Markup {
    let error = call.error.as_deref();
    html! {
        code { (text(&call.tool)) } " " code { (text(&call.arguments)) } " "
        @if under_way(error, call.chat, asking) {
            span.stag.t-run { "under way" }
        } @else if let Some(error) = error {
            span.stag.(refusal_tone(error)) { "no answer" } " " (text(&why(error)))
        } @else {
            span.dim { "→" } " answered"
        }
        (by(call.chat))
    }
}

fn by(chat: Option<i64>) -> Markup {
    html! { @if chat.is_some() { " " span.stag.t-wait { "in a chat" } } }
}

fn not_given(tone: &str, why: &str) -> Markup {
    html! { span.stag.(tone) { "not given" } " " (text(why)) }
}

/// How a refusal's tag looks, by what `serve` recorded: outlined where a rule
/// answered as it should, or the session was over, and red where something
/// failed, so the review went without what it asked for.
pub fn refusal_tone(recorded: &str) -> &'static str {
    match recorded.split_once(": ").map_or(recorded, |(code, _)| code) {
        "not_in_reach" | "not_available" | "not_found" | "pr_not_open" | "claude_hold"
        | "limit_reached" | "not_in_this_chat" | "invalid_query" | "invalid_arguments"
        | "chat_over" | "run_over" | "public_pr" | CUT_SHORT => "t-wait",
        _ => "t-bad",
    }
}

/// What `serve` records of a checkout that's older than what was asked for.
const STALE: &str = "stale";
/// What it records as a search or a data tool starts, until it has ended.
pub const CUT_SHORT: &str = "cut_short";

fn under_way(error: Option<&str>, chat: Option<i64>, asking: &Asking) -> bool {
    error == Some(CUT_SHORT) && asking.can(chat)
}

/// A refusal as `serve` records it, a code and for some a detail, in words.
pub fn why(recorded: &str) -> String {
    let (code, detail) = match recorded.split_once(": ") {
        Some((code, detail)) => (code, Some(detail)),
        None => (recorded, None),
    };
    let words = match code {
        "not_in_reach" => "the profile doesn't reach it",
        "not_available" => {
            "it isn't a public repository the profile reaches, and anyone may read this review"
        }
        "not_found" => "GitHub has no such thing, or the token can't read it",
        "pr_not_open" => "the PR isn't open",
        "claude_hold" => "the PR changes what .claude holds, or couldn't be checked for that",
        "rate_limited" => "GitHub's rate limit",
        "github_unavailable" => "GitHub couldn't be asked",
        "limit_reached" => "the agent had asked for as much as it may",
        "fetch_failed" => "fetching it failed; serve's log says why",
        "still_fetching" => "fetching it took longer than a call may",
        "not_in_this_chat" => "a chat that may edit files gets no checkouts",
        "invalid_query" => "GitHub wouldn't run it",
        "invalid_arguments" => "it wasn't a valid request",
        "search_failed" => "searching failed; serve's log says why",
        "public_pr" => "anyone may read this review, or GitHub didn't say who may",
        "command_failed" => "its command failed",
        "timed_out" => "its command ran for longer than it may",
        "tool_unavailable" => "its command couldn't be run; serve's log says why",
        "busy" => "other calls were still running",
        "chat_over" | "run_over" => "the agent's session had ended",
        CUT_SHORT => "it was cut short",
        "" => "it isn't known why",
        other => other,
    };
    match detail {
        Some(detail) => format!("{words}: {detail}"),
        None => words.to_owned(),
    }
}

/// The first line of `said`, without what could disguise it, cut to
/// [`MAX_TEXT`].
pub fn text(said: &str) -> String {
    bounded(clean_text(first_line(said)))
}

/// A branch's name, with what it would hide shown.
fn branch(name: &str) -> String {
    bounded(visible_text(name))
}

fn bounded(said: String) -> String {
    match said.char_indices().nth(MAX_TEXT) {
        Some((at, _)) => format!("{}…", &said[..at]),
        None => said,
    }
}

/// `repo` on GitHub, if its name could be one there.
fn github(repo: &RepoName) -> Option<String> {
    let repo = RepoName::parse_strict(&repo.to_string())?;
    Some(format!("https://github.com/{repo}"))
}

fn link(href: Option<String>, words: &Markup) -> Markup {
    html! {
        @match href {
            Some(href) => a href=(href) target="_blank" rel="noopener noreferrer" { (words) },
            None => (words),
        }
    }
}

fn repo_link(repo: &RepoName) -> Markup {
    link(github(repo), &html! { (text(&repo.to_string())) })
}

fn pr_link(repo: &RepoName, pr: u32) -> Markup {
    let href = github(repo).map(|repo| format!("{repo}/pull/{pr}"));
    link(href, &html! { (text(&repo.to_string())) "#" (pr) })
}

fn commit_link(repo: &RepoName, commit: &str) -> Markup {
    let sha = !commit.is_empty() && commit.bytes().all(|b| b.is_ascii_hexdigit());
    let href = github(repo).filter(|_| sha);
    link(
        href.map(|repo| format!("{repo}/tree/{commit}")),
        &html! { code { (text(short(commit))) } },
    )
}
