//! Submitting a review: a preview of the exact payload, then, only when
//! you confirm, the one GitHub write.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, SystemTime},
};

use axum::{
    Form,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use maud::{Markup, html};
use sanic_core::{
    clock::rfc3339,
    label::{clean_title, hides_text, visible_line, visible_text},
    pr::{BodyState, PrKey, Thread},
    run::Side,
};
use sanic_github::{
    ApiError, CreatedReview, NewComment, NewReaction, NewReply, NewReview, PostError, ReviewEvent,
    ReviewStatus, Step, find_review_step, review_state_step,
};
use sanic_store::{
    BodyWait, DraftRow, OnGithub, PendingReview, PrPage, ReviewRun, SentReview, ThreadChoice,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    App, Error, Shared,
    guard::Csrf,
    index::Overview,
    links,
    markdown::{self, Context},
    page::{self, Card, Kind, Tone, csrf_field, keycap, pr_ref},
    pr, pr_href,
    strip::Drift,
    threads,
};

#[derive(Debug, Deserialize)]
pub struct RunPath {
    owner: String,
    name: String,
    number: u32,
    pub run: i64,
}

impl RunPath {
    pub fn pr(&self) -> crate::PrPath {
        crate::PrPath {
            owner: self.owner.clone(),
            name: self.name.clone(),
            number: self.number,
        }
    }
}

/// What a run's accepted drafts post, and which drafts are in it: a
/// review with its replies in existing threads, then thumbs-ups.
#[derive(Debug)]
pub struct Built {
    /// `None` when all there is to post is thumbs-ups.
    pub review: Option<NewReview>,
    /// Posted in the review, in existing threads.
    pub replies: Vec<Reply>,
    /// Posted after the review, one at a time.
    pub reactions: Vec<Reaction>,
    /// Everything that's marked posted once GitHub has the review.
    pub included: Vec<i64>,
    /// The drafts the review's inline comments are, in order.
    pub inline: Vec<i64>,
    /// The included drafts' bodies, as they go out, by draft.
    pub bodies: Vec<(i64, String)>,
    /// Accepted comments GitHub won't take inline, posted in the body.
    pub in_body: usize,
    /// Accepted drafts of kind `reply`, which can't be posted yet: they
    /// don't record their thread.
    pub unthreaded: usize,
    /// Drafts still pending, which the review leaves out.
    pub pending: Vec<i64>,
    /// Accepted drafts the agent has since said are probably obsolete,
    /// which are posted all the same.
    pub obsolete: Vec<i64>,
    /// The reviewed head, which the drafts' lines are lines of.
    pub head: String,
    /// A review an earlier submit on the PR left pending on GitHub, or
    /// sent without an answer, which is settled first; see [`settle`].
    pub left: Option<PendingReview>,
    /// How many comments your own review pending on GitHub had when last
    /// polled, if you have one that isn't `left`. GitHub takes one pending
    /// review of yours per PR, so it's likely to refuse this one.
    pub in_progress: Option<usize>,
}

/// A draft posted as a reply in an existing thread.
#[derive(Debug)]
pub struct Reply {
    pub new: NewReply,
    pub draft: i64,
    pub thread: Thread,
}

/// A thumbs-up on an existing comment, in place of the drafts that chose
/// it.
#[derive(Debug)]
pub struct Reaction {
    pub new: NewReaction,
    pub drafts: Vec<i64>,
    pub thread: Thread,
    pub comment: sanic_core::pr::Comment,
}

/// What the confirm form carries back, to check nothing changed since the
/// preview: everything [`Built`] sends.
#[derive(Serialize)]
struct Wire<'a> {
    left: Option<&'a str>,
    review: Option<&'a NewReview>,
    replies: Vec<&'a NewReply>,
    reactions: Vec<&'a NewReaction>,
}

impl Built {
    fn wire(&self) -> Wire<'_> {
        Wire {
            left: self.left.as_ref().map(|l| match &l.on_github {
                OnGithub::Pending { node_id, .. } => node_id.as_str(),
                OnGithub::Sent(sent) => sent.after.as_str(),
            }),
            review: self.review.as_ref(),
            replies: self.replies.iter().map(|r| &r.new).collect(),
            reactions: self.reactions.iter().map(|r| &r.new).collect(),
        }
    }

    fn new_replies(&self) -> Vec<NewReply> {
        self.replies.iter().map(|r| r.new.clone()).collect()
    }

    /// Every request a confirm sends, in order, as `me`.
    fn steps(&self, key: &PrKey, me: &str) -> Vec<Step> {
        let left = self.left.iter().flat_map(|left| match &left.on_github {
            OnGithub::Pending { node_id, .. } => {
                let mut discard = review_state_step(node_id);
                discard.endpoint = "GraphQL deletePullRequestReview, only if it's still \
                                    pending, with"
                    .into();
                vec![review_state_step(node_id), discard]
            }
            OnGithub::Sent(_) => vec![find_review_step(key, me)],
        });
        let review = self
            .review
            .iter()
            .flat_map(|review| review.steps(key, &self.new_replies()));
        left.chain(review)
            .chain(self.reactions.iter().flat_map(|r| r.new.steps()))
            .collect()
    }

    fn event(&self) -> Option<ReviewEvent> {
        self.review.as_ref().map(|r| r.event)
    }
}

/// The review of `run` with the verdict you picked: the summary as its
/// body if you accepted it, and your accepted comments. Accepted comments
/// that aren't on a line of the diff are added to the body. A comment you
/// chose to post in an existing thread of `threads` goes in the review as
/// a reply there, or as a thumbs-up on the comment you picked instead of
/// its text. `Err` says why there's nothing to post.
pub fn build(
    run: &ReviewRun,
    drafts: &[DraftRow],
    threads: &[Thread],
    event: ReviewEvent,
) -> Result<Built, String> {
    if run.status != "succeeded" {
        return Err(format!(
            "run {} is {}, so it has no drafts",
            run.id, run.status
        ));
    }
    let accepted = || drafts.iter().filter(|d| d.status == "accepted");
    let mut sections = Vec::new();
    let mut included = Vec::new();
    let mut comments = Vec::new();
    let mut inline_drafts = Vec::new();
    let mut replies = Vec::new();
    let mut reactions: Vec<Reaction> = Vec::new();
    let mut in_body = 0;
    for draft in accepted().filter(|d| d.kind == "summary") {
        sections.push(draft.body().to_owned());
        included.push(draft.id);
    }
    for draft in accepted().filter(|d| d.kind == "comment") {
        if let Some(choice) = &draft.choice {
            if matches!(choice, ThreadChoice::Reply { .. }) {
                included.push(draft.id);
            }
            in_thread(draft, choice, threads, &mut replies, &mut reactions)?;
            continue;
        }
        included.push(draft.id);
        if let Some(comment) = inline(draft) {
            comments.push(comment);
            inline_drafts.push(draft.id);
        } else {
            sections.push(body_section(draft, &run.head_sha));
            in_body += 1;
        }
    }
    let body = sections.join("\n\n");
    let empty = body.trim().is_empty() && comments.is_empty() && replies.is_empty();
    let review = match event {
        ReviewEvent::Approve => true,
        _ if !empty => true,
        _ if reactions.is_empty() => {
            return Err("nothing is accepted, so there's nothing to post".into());
        }
        ReviewEvent::RequestChanges => {
            return Err(
                "requesting changes needs a review body, a comment or a reply, and \
                        only thumbs-ups are accepted"
                    .into(),
            );
        }
        ReviewEvent::Comment => false,
    };
    let bodies = accepted()
        .filter(|d| included.contains(&d.id))
        .map(|d| (d.id, d.body().to_owned()))
        .collect();
    Ok(Built {
        review: review.then(|| NewReview {
            commit_id: run.head_sha.clone(),
            body,
            event,
            comments,
        }),
        replies,
        reactions,
        included,
        inline: inline_drafts,
        in_body,
        unthreaded: accepted().filter(|d| d.kind == "reply").count(),
        pending: drafts
            .iter()
            .filter(|d| d.status == "pending")
            .map(|d| d.id)
            .collect(),
        obsolete: accepted()
            .filter(|d| d.obsolete.is_some())
            .map(|d| d.id)
            .collect(),
        bodies,
        head: run.head_sha.clone(),
        left: None,
        in_progress: None,
    })
}

/// `draft` as a part of the review's body, headed by a link to its lines at
/// `head`. A PR picks its paths, so one is posted as text that GitHub reads
/// nothing into, with what it would hide showing. The link has the real path.
fn body_section(draft: &DraftRow, head: &str) -> String {
    let link = blob_link(draft, head);
    let anchor = plain_or_code(visible_line(&pr::anchor(draft)), link.is_some());
    let heading = match link {
        Some(url) => format!("[{anchor}]({url})"),
        None => anchor,
    };
    format!("**{heading}**\n\n{}", draft.body())
}

/// `line` as Markdown that reads as just that, inside a line of other text:
/// as it is, or as code if GitHub might make something else of any of it.
/// `linked` is whether it's the text of a link.
fn plain_or_code(line: String, linked: bool) -> String {
    if !(has_markup(&line) || has_reference(&line, linked)) {
        return line;
    }
    // A run of as many backticks as the fence has would end the code.
    let longest = line.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    // One space on each side is dropped when there's one on both.
    let pad = if line.starts_with(['`', ' ']) || line.ends_with(['`', ' ']) {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{line}{pad}{fence}")
}

/// Whether Markdown would take any of `line` for markup, or a space it starts
/// with for the end of the bold around it. An `_` within a word isn't markup,
/// nor is an `&` that starts no entity or a lone `$`.
fn has_markup(line: &str) -> bool {
    line.starts_with(' ')
        || line.contains(['\\', '[', ']', '*', '`', '<', '>', '~'])
        || line.matches('$').count() > 1
        || line.match_indices('&').any(|(at, _)| {
            line[at + 1..].split_once(';').is_some_and(|(name, _)| {
                name.trim_start_matches('#')
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric())
            })
        })
        || line.match_indices('_').any(|(at, _)| {
            let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
            let before = line[..at].trim_end_matches('_').chars().next_back();
            let after = line[at..].trim_start_matches('_').chars().next();
            !(word(before) && word(after))
        })
}

/// Whether GitHub might make a mention, a link, a reference or an emoji of
/// any of `line`, going by what it does with each. It errs on the side of yes,
/// but not for what paths often have, such as `app/@modal.tsx`. An `@name/name`
/// may be a team, whatever follows it, unless it's `linked`: GitHub mentions
/// nobody within a link.
fn has_reference(line: &str, linked: bool) -> bool {
    let line = line.to_ascii_lowercase();
    // Each place that has `what`, as what's before and after it.
    let places = |what: &'static str| {
        line.match_indices(what)
            .map(|(at, _)| (&line[..at], &line[at + what.len()..]))
    };
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let digit = |c: char| c.is_ascii_digit();
    let name = |c: char| word(c) || c == '-';

    line.contains("://")
        || line.contains("cve-")
        || line.contains("ghsa-")
        || places("www.").any(|(before, _)| {
            !before.ends_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '/'))
        })
        || places("#").any(|(_, after)| after.starts_with(digit))
        || places("gh-").any(|(before, after)| !before.ends_with(word) && after.starts_with(digit))
        || places("@").any(|(before, after)| {
            if !after.starts_with(|c: char| c.is_ascii_alphanumeric()) {
                return false;
            }
            // An email address, or a commit of a repository.
            if before.ends_with(|c: char| word(c) || matches!(c, '.' | '+' | '-')) {
                return true;
            }
            let mut rest = after.trim_start_matches(name);
            if let Some(team) = rest.strip_prefix('/') {
                if !linked && team.starts_with(name) {
                    return true;
                }
                rest = team.trim_start_matches(name);
            }
            // Someone, or a team, unless the name goes on as a file's does.
            !rest
                .strip_prefix('.')
                .is_some_and(|ext| ext.starts_with(|c: char| c.is_ascii_alphanumeric()))
        })
        || places(":").any(|(_, after)| {
            let rest = after.trim_start_matches(|c| name(c) || c == '+');
            rest.len() < after.len() && rest.starts_with(':')
        })
        || has_commit(&line)
}

/// Whether `line`, in lower case, has what GitHub might take for a commit's
/// SHA: one on its own, not a directory or a part of a file's name.
fn has_commit(line: &str) -> bool {
    let mut before = None;
    line.split_inclusive(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|part| {
            let run = part.trim_end_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
            let alone = !matches!(before, Some('/' | '.' | ',' | '+' | '-'));
            before = part.chars().next_back();
            alone && (7..=40).contains(&run.len()) && run.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// Adds `draft`, accepted to post in an existing thread as `choice`, to
/// the `replies` in the review or the `reactions` after it. Drafts that
/// react to one comment share its reaction.
fn in_thread(
    draft: &DraftRow,
    choice: &ThreadChoice,
    threads: &[Thread],
    replies: &mut Vec<Reply>,
    reactions: &mut Vec<Reaction>,
) -> Result<(), String> {
    let thread = threads
        .iter()
        .find(|t| t.id == choice.thread() && !t.comments.is_empty())
        .cloned()
        .ok_or_else(|| {
            format!(
                "draft {} is for a thread that isn't on the PR any more; decide on it again",
                draft.id
            )
        })?;
    match choice {
        ThreadChoice::Reply { thread: id } => replies.push(Reply {
            new: NewReply {
                thread_id: id.clone(),
                body: draft.body().to_owned(),
            },
            draft: draft.id,
            thread,
        }),
        ThreadChoice::React { comment, .. } => {
            if let Some(same) = reactions.iter_mut().find(|r| r.new.comment_id == *comment) {
                same.drafts.push(draft.id);
                return Ok(());
            }
            let Some(target) = thread.comments.iter().find(|c| c.id == *comment).cloned() else {
                return Err(format!(
                    "draft {} is for a comment that isn't in its thread any more; decide on \
                     it again",
                    draft.id
                ));
            };
            reactions.push(Reaction {
                new: NewReaction {
                    comment_id: comment.clone(),
                },
                drafts: vec![draft.id],
                thread,
                comment: target,
            });
        }
    }
    Ok(())
}

/// A link to `draft`'s lines in the file at `head`, so a comment that
/// can't go inline still points at them. `None` without a path and line,
/// or for lines of the old file, which `head` doesn't have.
pub(crate) fn blob_link(draft: &DraftRow, head: &str) -> Option<String> {
    let (path, side, lines) = threads::lines(draft)?;
    (side == Side::Right).then(|| links::blob_url(&draft.key, head, path, lines))
}

/// `draft` as an inline comment, if GitHub will take it inline.
fn inline(draft: &DraftRow) -> Option<NewComment> {
    if draft.unanchored {
        return None;
    }
    let side = match draft.side.as_deref() {
        Some("LEFT") => Side::Left,
        Some("RIGHT") => Side::Right,
        _ => return None,
    };
    let line = draft.line?;
    let start_line = draft.start_line.filter(|&start| start != line);
    Some(NewComment {
        path: draft.path.clone()?,
        body: draft.body().to_owned(),
        line,
        side,
        start_line,
        start_side: start_line.map(|_| side),
    })
}

/// What in `texts` does more on GitHub than it looks like here: drafts
/// are the agent's, and PR text can steer the agent. What's written as an HTML
/// entity is only there once rendered, so that's looked at too. `hides_path`
/// is whether a path that's sent has characters the preview shows otherwise.
fn easy_to_miss<'a>(
    texts: impl Iterator<Item = &'a String>,
    hides_path: bool,
) -> Vec<&'static str> {
    let mut found = Vec::new();
    let texts: Vec<&str> = texts.map(String::as_str).collect();
    let rendered: Vec<String> = texts
        .iter()
        .map(|t| markdown::render_uncached(t, &Context::default()).into_string())
        .collect();
    let any = |f: &dyn Fn(&str) -> bool| texts.iter().any(|t| f(t));
    let any_shown = |f: &dyn Fn(&str) -> bool| any(f) || rendered.iter().any(|t| f(t));
    if any_shown(&|t| {
        t.match_indices('@').any(|(i, _)| {
            let before = t[..i].chars().next_back();
            let after = t[i + 1..].chars().next();
            !before.is_some_and(char::is_alphanumeric)
                && after.is_some_and(|c| c.is_ascii_alphanumeric())
        })
    }) {
        found.push("@-mentions, which notify people");
    }
    if any(&|t| t.contains("<!--")) {
        found.push("HTML comments, which GitHub hides");
    }
    if any(&|t| t.contains("![")) {
        found.push("images, which load from wherever they point");
    }
    if any(&|t| {
        t.match_indices('<')
            .any(|(i, _)| t[i + 1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/'))
    }) {
        found.push("HTML tags");
    }
    if hides_path || any_shown(&hides_text) {
        found.push("invisible or text-direction characters");
    }
    found
}

/// A PR as a submit sees it: its page, and a run's review.
type Loaded = (PrPage, Result<Built, String>);

/// Loads `run` of the PR at `path` and builds its review.
fn load(app: &App, path: &RunPath, event: ReviewEvent) -> Result<Loaded, Error> {
    let key = path.pr().key()?;
    let store = app.store();
    let pr = store
        .pr_page(&key)
        .map_err(Error::pr(&key))?
        .ok_or_else(|| Error::Untracked(key.clone()))?;
    let run = store
        .review_runs(&key)
        .map_err(Error::pr(&key))?
        .into_iter()
        .find(|run| run.id == path.run)
        .ok_or_else(|| Error::NotFound(format!("{} has no run {}", key.url(), path.run)))?;
    let mut drafts = store.draft_rows(run.id).map_err(Error::pr(&key))?;
    // GitHub has these, though the store couldn't say so.
    let taken = app.taken();
    for draft in &mut drafts {
        if taken.contains(&draft.id) {
            draft.status = "posted".into();
        }
    }
    let threads = store.threads(&key).map_err(Error::pr(&key))?;
    // Any run's: a regeneration copies drafts GitHub may have in it.
    let left = store.pending_review(&key).map_err(Error::pr(&key))?;
    // Yours, begun on GitHub; one an earlier submit left is `left`.
    let in_progress = store
        .in_progress_review(&key)
        .map_err(Error::pr(&key))?
        .map(|yours| yours.comments.len());
    let built = build(&run, &drafts, &threads, event).map(|built| Built {
        left,
        in_progress,
        ..built
    });
    Ok((pr, built))
}

/// What's sent, as the confirm form carries it back. Compact, so it has no
/// line breaks for the browser to rewrite.
fn wire(built: &Built) -> Result<String, Error> {
    Ok(serde_json::to_string(&built.wire()).map_err(color_eyre::Report::from)?)
}

/// How long a pick lasts: long enough to read the preview, short enough
/// that an old preview URL, from history, has none.
pub(crate) const PICK_TTL: Duration = Duration::from_mins(10);

/// An approval picked on the PR page's verdict form. Approve is never
/// taken from a URL alone: only that form, a post behind the CSRF guard,
/// hands out a pick, and its id goes in the preview URL and the confirm
/// form. Posting the approval uses it up, and it expires, so replaying a
/// preview from history doesn't bring an approval back.
#[derive(Debug)]
pub struct Pick {
    run: i64,
    expires: SystemTime,
    /// The payload its preview last showed, the one it may post.
    shown: Option<String>,
}

impl Pick {
    fn live(&self, run: i64, now: SystemTime) -> bool {
        self.run == run && now < self.expires
    }
}

/// What an approval without a live pick is told.
/// Why Confirm waits, and why the handler refuses meanwhile.
const LOADING: &str = "Loading the comments you're answering…";

/// Where the comments a submit shows and answers stand: those of each
/// thread a draft replies in, and each 👍 target.
struct Waits {
    /// Some are still being fetched, which holds Confirm back.
    loading: bool,
    /// Those whose fetches gave up, with GitHub's error, which no longer
    /// hold it back.
    failed: HashMap<String, String>,
}

impl Waits {
    /// For a wait that began at `since`, the attempt cursor when the
    /// preview first asked; without one, now, so only current bodies pass.
    fn of(app: &App, key: &PrKey, built: &Built, since: Option<i64>) -> Result<Self, Error> {
        let ids: Vec<String> = built
            .replies
            .iter()
            .flat_map(|reply| &reply.thread.comments)
            .chain(built.reactions.iter().map(|reaction| &reaction.comment))
            .map(|comment| comment.id.clone())
            .collect();
        let store = app.store();
        let since = match since {
            Some(since) => since,
            None => store.attempt_cursor().map_err(Error::pr(key))?,
        };
        let waits = store.body_waits(&ids, since).map_err(Error::pr(key))?;
        Ok(Self {
            loading: waits.values().any(|wait| *wait == BodyWait::Loading),
            failed: waits
                .into_iter()
                .filter_map(|(id, wait)| match wait {
                    BodyWait::Failed(error) => Some((id, error)),
                    _ => None,
                })
                .collect(),
        })
    }
}

const PICK_AGAIN: &str =
    "This approval's pick is used up or expired: pick Approve again on the PR page.";

#[derive(Debug, Deserialize)]
pub struct VerdictForm {
    event: ReviewEvent,
    /// `all` from "Accept N and preview": first accepts what Accept all
    /// would.
    accept: Option<String>,
}

/// The PR page's verdict form: on to the preview, with a new pick for an
/// approval. The verdict is the one the form had, even if it accepts drafts
/// first: this page can't tell a verdict you left from one you picked, so it
/// doesn't take up the agent's Approve as Accept all's page does.
pub async fn pick(
    State(app): State<Shared>,
    Path(path): Path<RunPath>,
    Form(form): Form<VerdictForm>,
) -> Result<Response, Error> {
    let key = path.pr().key()?;
    if form.accept.as_deref() == Some("all") {
        pr::accept_pending(&app, &path).await?;
    }
    let preview = format!(
        "{}/runs/{}/preview?event={}",
        pr_href(&key),
        path.run,
        form.event.as_str()
    );
    if form.event != ReviewEvent::Approve {
        return Ok(Redirect::to(&preview).into_response());
    }
    let id = Csrf::generate()?.token().to_owned();
    let now = app.clock.now();
    let mut picks = app.picks();
    picks.retain(|_, pick| now < pick.expires);
    picks.insert(
        id.clone(),
        Pick {
            run: path.run,
            expires: now + PICK_TTL,
            shown: None,
        },
    );
    Ok(Redirect::to(&format!("{preview}&pick={id}")).into_response())
}

/// Whether pick `id` is live and for `run`.
fn picked(app: &App, id: &str, run: i64) -> bool {
    let now = app.clock.now();
    app.picks().get(id).is_some_and(|pick| pick.live(run, now))
}

/// Uses up pick `id` to post `payload` from `run`, if it's live, for that
/// run, and its preview showed that payload.
fn take_pick(app: &App, id: &str, run: i64, payload: &str) -> bool {
    let now = app.clock.now();
    app.picks()
        .remove(id)
        .is_some_and(|pick| pick.live(run, now) && pick.shown.as_deref() == Some(payload))
}

#[derive(Debug, Clone, Deserialize)]
pub struct PreviewQuery {
    event: ReviewEvent,
    /// An approval's pick; see [`Pick`].
    #[serde(default)]
    pick: String,
    /// Asked and answered: preview it although a review of the PR's head
    /// is on its way; see [`on_its_way`].
    #[serde(default)]
    anyway: bool,
    /// The attempt cursor when the preview first asked for the comments it
    /// shows: fetches before it don't count; see [`Waits`].
    since: Option<i64>,
}

impl PreviewQuery {
    /// The preview of `run` of `key` this asks for.
    fn href(&self, key: &PrKey, run: i64) -> String {
        let query = serde_urlencoded::to_string([
            ("event", self.event.as_str()),
            ("pick", self.pick.as_str()),
            ("anyway", if self.anyway { "true" } else { "false" }),
            (
                "since",
                &self.since.map_or_else(String::new, |s| s.to_string()),
            ),
        ])
        .unwrap_or_default();
        format!("{}/runs/{run}/preview?{query}", pr_href(key))
    }
}

pub async fn preview(
    State(app): State<Shared>,
    Path(path): Path<RunPath>,
    Query(mut query): Query<PreviewQuery>,
) -> Result<Response, Error> {
    let PreviewQuery {
        event,
        pick,
        anyway,
        since,
    } = query.clone();
    if event == ReviewEvent::Approve && !picked(&app, &pick, path.run) {
        return Err(Error::Refused(PICK_AGAIN.into()));
    }
    let since = asked_since(&app, &path, since)?;
    query.since = Some(since);
    let (pr, built) = load(&app, &path, event)?;
    let back = format!("{}?run={}", pr_href(&pr.key), path.run);
    if !anyway && let Some(card) = on_its_way(&app, &pr, &path, event, &pick, &back)? {
        return Ok(card.into_response());
    }
    let built = match built {
        Ok(built) => built,
        Err(why) => {
            let content = result_card(
                &pr,
                "Nothing to submit",
                html! { p.note { (why) } },
                html! {},
                (&back, "Back to the drafts"),
                Tone::Ask,
            );
            let page = result_page(&app, &pr.key, "Nothing to submit", &content);
            return Ok((StatusCode::CONFLICT, page).into_response());
        }
    };
    let steps = built.steps(&pr.key, &app.me);
    let action = format!("{}/runs/{}/submit", pr_href(&pr.key), path.run);
    let approve = built.event() == Some(ReviewEvent::Approve);
    let payload = wire(&built)?;
    if approve {
        // The confirm may post only what this preview shows.
        if let Some(pick) = app.picks().get_mut(&pick) {
            pick.shown = Some(payload.clone());
        }
    }
    let waits = Waits::of(&app, &pr.key, &built, Some(since))?;
    // Rereads itself until the comments it answers are there.
    let reread = waits.loading.then(|| query.href(&pr.key, path.run));
    let content = html! {
        h1 { "Post this review?" }
        (sumline(&pr, &built))
        (checklist(&built, &pr, &back))
        (readable_review(&app, &pr, path.run, &built, &waits.failed))
        details.sent {
            summary {
                "Exactly what's sent: " (steps.len())
                @if steps.len() == 1 { " request" } @else { " requests" }
            }
            @for (i, step) in steps.iter().enumerate() {
                p.dim {
                    @if steps.len() > 1 { (i + 1) " of " (steps.len()) " · " }
                    code { (step.endpoint) }
                }
                pre.wire { (step.body) }
            }
        }
        form.foot #confirm method="post" action=(action) {
            (csrf_field(&app))
            input type="hidden" name="event" value=(event.as_str());
            input type="hidden" name="payload" value=(payload);
            @if approve {
                input type="hidden" name="pick" value=(pick);
            }
            input type="hidden" name="since" value=(since);
            @if waits.loading { p.note.dim { (LOADING) } }
            button.btn.go type="submit" disabled[waits.loading] {
                (post_label(event)) (keycap("y"))
            }
            a.btn #cancel href=(back) { "Back to the drafts" (keycap("Esc")) }
            span.dim { (SENT_ONCE) }
        }
    };
    let content = page::rereading("submitpreview", reread.as_deref(), None, &content);
    Ok(page::layout_in(
        &app,
        Kind::Confirm,
        "Submit review",
        &[pr::crumb(&pr.key), html! { "submit" }],
        &content,
    )
    .into_response())
}

/// A verdict's name, on its card in Your review.
pub(crate) fn verdict_label(event: ReviewEvent) -> &'static str {
    match event {
        ReviewEvent::Comment => "Comment",
        ReviewEvent::Approve => "Approve",
        ReviewEvent::RequestChanges => "Request changes",
    }
}

/// What the button that posts a review with verdict `event` says, here and
/// in Your review once the preview has taken the drafts' place.
pub(crate) fn post_label(event: ReviewEvent) -> &'static str {
    match event {
        ReviewEvent::Comment => "Post comments",
        ReviewEvent::Approve => "Approve this PR",
        ReviewEvent::RequestChanges => "Post, requesting changes",
    }
}

/// What the preview says of its button.
pub(crate) const SENT_ONCE: &str = "Sent once, only if the drafts still match this preview.";

/// The soft lock on a run the PR has moved past: while a review of the
/// PR's head is on its way, a confirm page asking whether to post against
/// the older commit anyway, which goes on to the preview; `None` while
/// nothing is.
fn on_its_way(
    app: &App,
    pr: &PrPage,
    path: &RunPath,
    event: ReviewEvent,
    pick: &str,
    back: &str,
) -> Result<Option<Markup>, Error> {
    let key = &pr.key;
    let runs = app.store().review_runs(key).map_err(Error::pr(key))?;
    let Some(shown) = runs.iter().find(|run| run.id == path.run) else {
        return Ok(None);
    };
    // The PR's whole overview only once there's a newer head to ask about.
    if shown.head_sha == pr.head_sha {
        return Ok(None);
    }
    let overview = Overview::load_pr(app, key).map_err(Error::pr(key))?;
    let Some((drift, state)) = Drift::new(app, &overview, key, &runs, shown, &pr.head_sha)
        .and_then(|drift| Some((drift, drift.next.coming()?)))
    else {
        return Ok(None);
    };
    let (old, new) = (pr::short(&drift.shown.head_sha), pr::short(&pr.head_sha));
    let preview = format!("{}/runs/{}/preview", pr_href(key), path.run);
    let content = page::card(&Card {
        kind: "Submit review",
        heading: html! {
            "A review of " code { (new) } " is " (state) "; post against "
            code { (old) } " anyway?"
        },
        title: &pr.title,
        meta: html! { (pr_ref(key)) " · " (pr.author) " · head " code { (new) } },
        extra: html! {
            p.note {
                "These drafts are of " code { (old) } ", and post against it. The review "
                "on its way may draft something else."
            }
        },
        cost: None,
        go: html! {
            form #confirm method="get" action=(preview) {
                input type="hidden" name="event" value=(event.as_str());
                @if !pick.is_empty() { input type="hidden" name="pick" value=(pick); }
                input type="hidden" name="anyway" value="true";
                button.btn.go type="submit" { "Preview it anyway" (keycap("y")) }
            }
        },
        back: (back, "Back to the drafts"),
        back_to_list: false,
        tone: Tone::Ask,
    });
    Ok(Some(page::layout_in(
        app,
        Kind::Confirm,
        "Submit review",
        &[pr::crumb(key), html! { "submit" }],
        &content,
    )))
}

/// What a review of `reviewed` comes with once the PR is at `head`.
fn moved_on(reviewed: &str, head: &str) -> Markup {
    html! {
        "Reviewed at " code { (pr::short(reviewed)) } "; the PR has moved on to "
        code { (pr::short(head)) } ". These comments post against the older commit."
    }
}

/// The preview's summary line: the verdict, the PR, what's sent and at
/// which commit.
fn sumline(pr: &PrPage, built: &Built) -> Markup {
    let (chip, verdict_class) = match built.event() {
        Some(ReviewEvent::Comment) => ("COMMENT", "cm"),
        Some(ReviewEvent::RequestChanges) => ("REQUEST CHANGES", "rc"),
        Some(ReviewEvent::Approve) => ("APPROVE", "ap"),
        None => ("NO REVIEW", "cm"),
    };
    let review = built.review.as_ref();
    let comments = review.map_or(0, |r| r.comments.len());
    let (replies, reactions) = (built.replies.len(), built.reactions.len());
    html! {
        div.sumline {
            span.verdict-chip.(verdict_class) { (chip) }
            span.what { (clean_title(&pr.title)) " " (pr_ref(&pr.key)) }
            span {
                @if let Some(review) = review {
                    @if review.body.is_empty() { "no body" } @else { "body" }
                    " + " (comments) @if comments == 1 { " inline comment" } @else { " inline comments" }
                    @if replies > 0 {
                        " + " (replies) @if replies == 1 { " reply" } @else { " replies" }
                    }
                } @else {
                    "no review"
                }
                @if reactions > 0 { " + " (reactions) " 👍" }
            }
            @if let Some(review) = review {
                span { "at " code { (pr::short(&review.commit_id)) } }
            }
        }
    }
}

/// The preview's warning that `n` accepted drafts the agent now thinks
/// obsolete are posted all the same, linking `back` to the PR's page.
fn obsolete_check(n: usize, back: &str) -> Markup {
    let (is, posted, them) = if n == 1 {
        (" accepted draft is one", " It's posted as it is. ", "it.")
    } else {
        (
            " accepted drafts are ones",
            " They're posted as they are. ",
            "them.",
        )
    };
    html! {
        b.bad { (n) (is) " the agent now thinks obsolete." }
        (posted) a href=(back) { "Go back" } " to clear the flag, or to un-accept " (them)
    }
}

/// What to check before posting: a stale head, comments moved into the
/// body, replies and thumbs-ups in existing threads, Markdown that hides
/// things, and drafts left out.
fn checklist(built: &Built, pr: &PrPage, back: &str) -> Markup {
    let review = built.review.as_ref();
    let texts = review
        .into_iter()
        .flat_map(|r| std::iter::once(&r.body).chain(r.comments.iter().map(|c| &c.body)))
        .chain(built.replies.iter().map(|r| &r.new.body));
    // The preview shows what an inline comment's path hides, but GitHub gets
    // the path as it is, to find the file.
    let hides_path =
        review.is_some_and(|r| r.comments.iter().any(|c| visible_text(&c.path) != c.path));
    let missable = easy_to_miss(texts, hides_path);
    let mut checks = Vec::new();
    if let Some(comments) = built.in_progress {
        checks.push(html! {
            b.bad { "You have a pending review on GitHub; submit or discard it there first." }
            " GitHub takes one pending review of yours per PR, so it's likely to refuse this "
            "one while " (page::outbound(None, &format!("{}/files", pr.key.url()), None, "that one")) " is pending ("
            (comments) @if comments == 1 { " comment" } @else { " comments" }
            " when last polled). Nothing here touches it."
        });
    }
    match built.left.as_ref().map(|left| &left.on_github) {
        Some(OnGithub::Pending { .. }) => checks.push(html! {
            b { "An earlier submit on this PR left a review pending." }
            " It's checked first: if GitHub submitted it after all, its drafts are marked "
            "posted and nothing else is sent; if it's still pending, it's deleted, then "
            "this is posted."
        }),
        Some(OnGithub::Sent(_)) => checks.push(html! {
            b { "An earlier submit on this PR sent a review GitHub never answered." }
            " It's looked for first: if GitHub has it, its drafts are marked posted and "
            "nothing else is sent; if not, this is posted."
        }),
        None => {}
    }
    if let Some(review) = review
        && review.commit_id != pr.head_sha
    {
        checks.push(moved_on(&review.commit_id, &pr.head_sha));
    }
    if built.in_body > 0 {
        checks.push(html! {
            b { (built.in_body) }
            " accepted comment(s) aren't on a line of the diff, so "
            "they're in the body, each headed by a link to its lines."
        });
    }
    if !built.replies.is_empty() {
        checks.push(html! {
            b { (built.replies.len()) }
            " draft(s) go as replies in existing threads, in the review. If a reply "
            "fails, the pending review is deleted, so nothing is posted."
        });
    }
    if !built.reactions.is_empty() {
        checks.push(html! {
            b { (built.reactions.len()) }
            " 👍 go on existing comments, in place of those drafts' text"
            @if review.is_some() { ", after the review" }
            "."
        });
    }
    if !built.obsolete.is_empty() {
        checks.push(obsolete_check(built.obsolete.len(), back));
    }
    if !missable.is_empty() {
        checks.push(html! {
            "GitHub renders this as Markdown, which makes some of it "
            "easy to miss: " (missable.join("; ")) "."
        });
    }
    if !built.pending.is_empty() {
        checks.push(html! {
            b { (built.pending.len()) }
            " draft(s) still pending aren't included: "
            @for (i, id) in built.pending.iter().enumerate() {
                @if i > 0 { ", " }
                a href={ (back) "#draft-" (id) } { "draft " (id) }
            }
            "."
        });
    }
    if built.unthreaded > 0 {
        checks.push(html! {
            b { (built.unthreaded) }
            " accepted repl(ies) aren't included: posting replies "
            "isn't supported yet."
        });
    }
    html! {
        @if !checks.is_empty() {
            div.check {
                h2 { "Check before posting" }
                ul { @for check in checks { li { (check) } } }
            }
        }
    }
}

/// The review as GitHub will show it: its body, then each inline comment;
/// then the replies in existing threads, and the thumbs-ups. Their
/// suggestions are against the lines of the run's `diff`.
fn readable_review(
    app: &App,
    pr: &PrPage,
    run: i64,
    built: &Built,
    failed: &HashMap<String, String>,
) -> Markup {
    let at = links::At {
        key: &pr.key,
        reviewed: &built.head,
        current: &pr.head_sha,
    };
    let people = threads::People {
        pr_author: Some(&pr.author),
        now: app.clock.now(),
    };
    let diff = pr::read_diff(app, run);
    let diff = diff.as_ref();
    html! {
    @if let Some(review) = &built.review {
        @let comments = review.comments.len();
        h2.sec { "Review body" }
        div.rv {
            @if review.body.is_empty() {
                pre.dim { "(empty)" }
            } @else {
                (markdown::render(&review.body, &Context::default()))
            }
        }
        h2.sec { "Inline comments " span.dim { (comments) } }
        @for c in &review.comments {
            div.rv {
                div.h {
                    span.mono {
                        (visible_text(&c.path)) ":"
                        @if let Some(start) = c.start_line { (start) "-" }
                        (c.line)
                    }
                    span.sp { (c.side.as_str()) }
                }
                @let lines = (c.start_line.unwrap_or(c.line).min(c.line), c.line);
                (markdown::render(&c.body, &Context::lines(diff, &c.path, c.side, lines)))
            }
        }
    } @else {
        h2.sec { "No review" }
        p.dim { "Only thumbs-ups are accepted, so no review is posted." }
    }
    @if !built.replies.is_empty() {
        h2.sec { "Replies in existing threads " span.dim { (built.replies.len()) } }
        @for reply in &built.replies {
            div.rv {
                (threads::thread_box_failing(
                    at,
                    people,
                    diff,
                    &reply.thread,
                    (threads::Mine::Theirs, threads::Marks::default(), &threads::Around::default()),
                    failed,
                ))
                div.dim { "draft " (reply.draft) ", in reply:" }
                (markdown::render(&reply.new.body, &Context::thread(diff, &reply.thread, at.reviewed)))
            }
        }
    }
    @if !built.reactions.is_empty() {
        h2.sec { "👍 on existing comments " span.dim { (built.reactions.len()) } }
        @for reaction in &built.reactions {
            div.rv {
                (threads::thread_head(at, &reaction.thread, threads::Mine::Theirs))
                div {
                    "👍 on "
                    @match failed.get(&reaction.comment.id) {
                        Some(error) if reaction.comment.body_state != BodyState::Current => {
                            b { (reaction.comment.author) } ": "
                            span.dim title=(error) {
                                @if reaction.comment.body_state == BodyState::Missing {
                                    "couldn't load this comment"
                                } @else {
                                    (threads::excerpt_of(&reaction.comment.body, threads::EXCERPT))
                                    " (couldn't load the latest edit)"
                                }
                            }
                        }
                        _ => (threads::said(&reaction.comment)),
                    }
                }
                div.dim {
                    "in place of "
                    @for (i, id) in reaction.drafts.iter().enumerate() {
                        @if i > 0 { ", " }
                        "draft " (id)
                    }
                }
            }
        }
    }
    }
}

/// The attempt cursor a preview of `path` counts fetches from: `since`,
/// carried by its rereads, or else, on a first load, now, having asked for
/// the PR's comments, which the server keeps for the run's confirm.
fn asked_since(app: &App, path: &RunPath, since: Option<i64>) -> Result<i64, Error> {
    if let Some(since) = since {
        return Ok(since);
    }
    let since = threads::asked_since(app, &path.pr().key()?, None)?;
    app.previewed().insert(path.run, since);
    Ok(since)
}

/// Whether a comment the review of `path` answers is still loading, for
/// a wait that began at `since`; see [`Waits`].
fn loading(
    app: &App,
    path: &RunPath,
    event: ReviewEvent,
    since: Option<i64>,
) -> Result<bool, Error> {
    // What can't be loaded is refused as before, after the pick.
    match load(app, path, event) {
        Ok((pr, Ok(built))) => Ok(Waits::of(app, &pr.key, &built, since)?.loading),
        _ => Ok(false),
    }
}

#[derive(Debug, Deserialize)]
pub struct SubmitForm {
    event: ReviewEvent,
    /// The payload the preview showed, as [`wire`] wrote it.
    payload: String,
    /// An approval's pick, as the preview had it; see [`Pick`].
    #[serde(default)]
    pick: String,
    /// The preview's [`PreviewQuery::since`]; never earlier than the one
    /// the server kept for the run's preview.
    since: Option<i64>,
}

/// Posts the review with its replies, then the thumbs-ups, if they're
/// still exactly what the preview showed. Each request is sent once: a
/// failure is shown, never retried. What GitHub took is marked posted as
/// soon as it has it, so a submit after a failure sends only the rest.
pub async fn submit(
    State(app): State<Shared>,
    Path(path): Path<RunPath>,
    Form(form): Form<SubmitForm>,
) -> Result<Response, Error> {
    // No earlier than the preview's own, which a form can't lower.
    let since = app.previewed().get(&path.run).copied().max(form.since);
    // Read-only, so a confirm refused here keeps an approval's pick.
    if loading(&app, &path, form.event, since)? {
        return Err(Error::Refused(format!("{LOADING} Nothing was sent.")));
    }
    let approve = form.event == ReviewEvent::Approve;
    if approve && !take_pick(&app, &form.pick, path.run, &form.payload) {
        return Err(Error::Refused(format!("{PICK_AGAIN} Nothing was sent.")));
    }
    let mut posted_before = app.posting.lock().await;
    let (pr, built) = load(&app, &path, form.event)?;
    let key = &pr.key;
    let back = format!("{}?run={}", pr_href(key), path.run);
    let sent = format!("{}:{}", path.run, form.payload);
    let built = match built {
        Ok(built) if wire(&built)? == form.payload && !posted_before.contains(&sent) => built,
        _ => {
            let content = changed_since_preview(&pr, path.run, form.event, &back);
            let page = result_page(&app, key, "Not posted", &content);
            return Ok((StatusCode::CONFLICT, page).into_response());
        }
    };
    // As the preview's Confirm: never past a comment still loading.
    if Waits::of(&app, key, &built, since)?.loading {
        return Err(Error::Refused(format!("{LOADING} Nothing was sent.")));
    }
    let mut marking = Vec::new();
    if let Some(left) = &built.left {
        match settle(&app, key, path.run, left).await {
            Ok(Settled::Cleared) => {}
            Ok(Settled::Submitted(done)) => {
                posted_before.insert(sent);
                app.control.refresh(key.clone());
                let content = submitted_after_all(&pr, left.run, &done, &back, path.run);
                let page = result_page(&app, key, "Posted earlier", &content);
                return Ok((StatusCode::CONFLICT, page).into_response());
            }
            Err(failure) => {
                let content = review_failed(&pr, &built, &failure, &back);
                let page = result_page(&app, key, "Not posted", &content);
                return Ok((StatusCode::BAD_GATEWAY, page).into_response());
            }
        }
    }
    let mut posted = None;
    let (mut copies, mut copies_marked) = (Vec::new(), true);
    if let Some(review) = &built.review {
        match post_review(&app, key, path.run, review, &built).await {
            Ok(created) => {
                info!(url = %key.url(), review = %created.html_url, "review posted");
                posted_before.insert(sent.clone());
                let failed;
                (copies, failed) = mark_review(&app, key, path.run, &built);
                copies_marked = failed.is_none();
                marking.extend(failed);
                link_comments(&app, key, &created.node_id, &built).await;
                posted = Some(created.html_url);
            }
            Err(failure) => {
                let content = review_failed(&pr, &built, &failure, &back);
                let page = result_page(&app, key, "Not posted", &content);
                return Ok((StatusCode::BAD_GATEWAY, page).into_response());
            }
        }
    }
    // After the review, so a failure here leaves it posted and marked, and
    // a submit again sends only the thumbs-ups left.
    let (reacted, failed) = react(&app, key, &built.reactions, &mut marking).await;
    // Whatever GitHub took shows here now, not at the next reconcile.
    if posted.is_some() || reacted > 0 {
        app.control.refresh(key.clone());
    }
    if failed.is_none() {
        posted_before.insert(sent);
    } else {
        info!(url = %key.url(), reacted, "thumbs-ups added before one failed");
    }
    let outcome = Outcome {
        posted: posted.as_deref(),
        reacted,
        failed: failed.as_ref().map(|(r, err)| (*r, plain(err))),
        copies,
        copies_marked,
        marking,
    };
    let status = if outcome.failed.is_some() {
        StatusCode::BAD_GATEWAY
    } else {
        StatusCode::OK
    };
    let content = html! {
        (posted_card(&pr, &built, &outcome, path.run))
        @if outcome.nothing_left() { (posted_mark(&pr, &built, &outcome)) }
    };
    let page = result_page(&app, key, outcome.heading(), &content);
    Ok((status, page).into_response())
}

/// What a confirm whose drafts changed since its preview, or were already
/// posted, says: nothing was sent.
fn changed_since_preview(pr: &PrPage, run: i64, event: ReviewEvent, back: &str) -> Markup {
    let approve = event == ReviewEvent::Approve;
    let preview = format!(
        "{}/runs/{run}/preview?event={}",
        pr_href(&pr.key),
        event.as_str()
    );
    result_card(
        pr,
        "Not posted",
        html! {
            p.note {
                "The drafts changed since the preview, or were already posted, so "
                "nothing was sent."
                // Its pick is used up.
                @if approve { " Pick Approve again on the PR page." }
            }
        },
        html! {
            @if !approve { a.btn.primary href=(preview) { "Preview again" } }
        },
        (back, "Back to the drafts"),
        Tone::Ask,
    )
}

/// How far a review got, when GitHub didn't take all of it.
#[derive(Debug)]
enum Failure {
    /// Checking on the review an earlier submit left pending, or sent
    /// without an answer, failed.
    Check(ApiError),
    /// Deleting the review an earlier submit left pending failed.
    Discard(ApiError),
    /// GitHub didn't create the pending review.
    NotCreated(ApiError),
    /// A review sent in one call couldn't be recorded here first, so it
    /// wasn't sent.
    NotRecorded(color_eyre::Report),
    /// GitHub refused a review sent in one call, so it isn't posted.
    Refused(ApiError),
    /// A review sent in one call failed, and GitHub may have it anyway.
    Unanswered(ApiError),
    /// The pending review couldn't be recorded here, so it was deleted
    /// rather than risk not knowing about it; `discarded` says how that went.
    Unrecorded {
        err: color_eyre::Report,
        discarded: Result<(), ApiError>,
    },
    /// Reply `index` failed; `discarded` says how deleting the pending
    /// review went.
    Reply {
        index: usize,
        err: ApiError,
        discarded: Result<(), ApiError>,
    },
    /// Submitting the pending review failed: it may be submitted anyway.
    NotSubmitted(ApiError),
}

/// How [`settle`] left the review an earlier submit left.
enum Settled {
    /// Deleted, gone or not found, and forgotten: post afresh.
    Cleared,
    /// GitHub had it submitted after all, and nothing else is sent.
    Submitted(Submitted),
}

/// What settling a review GitHub had submitted after all did.
struct Submitted {
    /// Its page on GitHub.
    html_url: String,
    /// Its drafts' copies in the PR's runs.
    copies: Copies,
    /// Why they couldn't be found or marked, if they couldn't. The record
    /// is kept, so the next submit, after a restart too, finds it again.
    marking: Option<color_eyre::Report>,
}

/// Settles `left`, the review an earlier submit on the PR left pending or
/// sent without an answer, before run `run` posts anything.
async fn settle(
    app: &App,
    key: &PrKey,
    run: i64,
    left: &PendingReview,
) -> Result<Settled, Failure> {
    let submitted = match &left.on_github {
        OnGithub::Pending { node_id, html_url } => {
            let state = app
                .github
                .review_state(key, node_id)
                .await
                .map_err(Failure::Check)?;
            match state {
                ReviewStatus::Submitted => Some(html_url.clone()),
                ReviewStatus::Pending => {
                    app.github
                        .delete_review(key, node_id)
                        .await
                        .map_err(Failure::Discard)?;
                    None
                }
                ReviewStatus::Gone => None,
            }
        }
        OnGithub::Sent(sent) => {
            let event = ReviewEvent::parse(&sent.event).ok_or_else(|| {
                Failure::Check(color_eyre::eyre::eyre!("`{}` isn't a verdict", sent.event).into())
            })?;
            let sent = sanic_github::SentReview {
                commit_id: &sent.commit_id,
                event,
                body: &sent.body,
                comments: &sent.comments,
                after: &sent.after,
            };
            app.github
                .find_review(key, &app.me, &sent)
                .await
                .map_err(Failure::Check)?
        }
    };
    if let Some(html_url) = submitted {
        info!(url = %key.url(), review = %html_url, "the review an earlier submit left was posted");
        let ids: Vec<i64> = left.drafts.iter().map(|(id, _)| *id).collect();
        let (copies, marking) = mark_with_copies(app, key, run, &left.drafts, &ids);
        if marking.is_none() {
            forget(app, key);
        }
        return Ok(Settled::Submitted(Submitted {
            html_url,
            copies,
            marking,
        }));
    }
    forget(app, key);
    Ok(Settled::Cleared)
}

/// Drafts of a PR's runs related to ones a review posted.
#[derive(Default)]
struct Copies {
    /// Word for word ones it posted, kind and anchor too, so they're
    /// marked posted as well: each with its run.
    copies: Vec<(i64, i64)>,
    /// The submitted run's that share revisions with ones it posted but
    /// aren't word for word those, which may repeat them, left as they are
    /// for you to check.
    revised: Vec<i64>,
}

/// Marks the drafts of `run`'s review, which GitHub just took, posted with
/// their copies, and forgets its record. If marking fails, it's
/// kept, for the next submit, after a restart too, to find submitted and
/// mark. The copies marked, as `(run, draft)`, and why marking failed.
fn mark_review(
    app: &App,
    key: &PrKey,
    run: i64,
    built: &Built,
) -> (Vec<(i64, i64)>, Option<color_eyre::Report>) {
    let (found, failed) = mark_with_copies(app, key, run, &built.bodies, &built.included);
    if failed.is_none() {
        forget(app, key);
    }
    (found.copies, failed)
}

/// Marks `ids`, the drafts GitHub took, posted, with their copies in the
/// PR's runs (see [`copies_of`]), so a submit of any of them doesn't post
/// them again. `posted` has what each draft went out as. Returns the
/// copies, and why finding or marking them failed, if it did.
fn mark_with_copies(
    app: &App,
    key: &PrKey,
    run: i64,
    posted: &[(i64, String)],
    ids: &[i64],
) -> (Copies, Option<color_eyre::Report>) {
    let (found, failed) = match copies_of(app, key, run, posted) {
        Ok(found) => (found, None),
        Err(err) => {
            warn!(url = %key.url(), "finding copies of posted drafts failed: {err:?}");
            (Copies::default(), Some(err))
        }
    };
    let mut ids = ids.to_vec();
    ids.extend(found.copies.iter().map(|(_, id)| *id));
    let marking = mark(app, key, &ids).or(failed);
    (found, marking)
}

/// The copies GitHub has of `posted`, drafts with the bodies they went out
/// with, in `key`'s runs: drafts that share a line of revisions with one
/// (through `based_on`: revised from it, it from them, or both from one
/// draft), and are word for word what it posted, with the same kind and
/// anchor. Each comes with its run. Also, `run`'s drafts that share one
/// but aren't copies, which may repeat what was posted.
fn copies_of(
    app: &App,
    key: &PrKey,
    run: i64,
    posted: &[(i64, String)],
) -> color_eyre::Result<Copies> {
    let rows: HashMap<i64, DraftRow> = {
        let store = app.store();
        let mut rows = HashMap::new();
        for review in store.review_runs(key)? {
            rows.extend(store.draft_rows(review.id)?.into_iter().map(|d| (d.id, d)));
        }
        rows
    };
    let taken = app.taken().clone();
    // A draft and what it's revised from, up the chain a run at a time.
    let lineage = |id: i64| {
        let mut chain = HashSet::new();
        let mut from = Some(id);
        while let Some(id) = from.filter(|_| chain.len() < 64) {
            if !chain.insert(id) {
                break;
            }
            from = rows.get(&id).and_then(|d| d.based_on);
        }
        chain
    };
    let posted: Vec<(&DraftRow, &String, HashSet<i64>)> = posted
        .iter()
        .filter_map(|(id, body)| Some((rows.get(id)?, body, lineage(*id))))
        .collect();
    let mut drafts: Vec<&DraftRow> = rows
        .values()
        .filter(|d| {
            d.status != "posted"
                && !taken.contains(&d.id)
                && !posted.iter().any(|(p, ..)| p.id == d.id)
        })
        .collect();
    drafts.sort_unstable_by_key(|d| d.id);
    let (mut copies, mut revised) = (Vec::new(), Vec::new());
    for draft in drafts {
        let chain = lineage(draft.id);
        let mut related = posted
            .iter()
            .filter(|(.., theirs)| !theirs.is_disjoint(&chain))
            .peekable();
        if related.peek().is_none() {
            continue;
        }
        let copy = related.any(|(base, body, _)| {
            base.kind == draft.kind
                && (&base.path, base.line, base.start_line, &base.side)
                    == (&draft.path, draft.line, draft.start_line, &draft.side)
                && body.as_str() == draft.body()
        });
        if copy {
            copies.push((draft.run_id, draft.id));
        } else if draft.run_id == run {
            revised.push(draft.id);
        }
    }
    Ok(Copies { copies, revised })
}

/// How far before sending a review sent in one call a review of yours
/// may be dated and still be it, for GitHub's clock being behind ours.
const CLOCK_SKEW: Duration = Duration::from_mins(10);

/// Records the comment GitHub made of each of `built`'s inline drafts,
/// which review `node_id` posted, so the thread it started shows as the
/// draft's. It's one request; if it fails, the PR page tells your
/// threads from the drafts by their text instead.
async fn link_comments(app: &App, key: &PrKey, node_id: &str, built: &Built) {
    let Some(review) = built.review.as_ref().filter(|r| !r.comments.is_empty()) else {
        return;
    };
    let mut found = match app.github.review_comments(key, node_id).await {
        Ok(found) => found,
        Err(err) => {
            warn!(url = %key.url(), "listing the posted review's comments failed: {err}");
            return;
        }
    };
    let linked: Vec<(i64, String)> = review
        .comments
        .iter()
        .zip(&built.inline)
        .filter_map(|(sent, &draft)| {
            // In order, so drafts alike get GitHub's comments as sent.
            let at = found
                .iter()
                .position(|c| c.path == sent.path && c.body == sent.body)?;
            Some((draft, found.remove(at).id))
        })
        .collect();
    if let Err(err) = app.store().record_posted_comments(&linked) {
        warn!(url = %key.url(), "recording the posted comments failed: {err:?}");
    }
}

/// Posts `review` with `built`'s replies, returning it. The record
/// made here makes the next submit look for it first, so a submit that
/// failed after GitHub took it isn't posted twice; it stays until the
/// caller has marked its drafts posted.
///
/// Without replies it's one call that creates and submits it, recorded
/// before it's sent. With them it's created pending, recorded, given its
/// replies and submitted; until the submit, nothing in it is visible to
/// anyone else.
async fn post_review(
    app: &App,
    key: &PrKey,
    run: i64,
    review: &NewReview,
    built: &Built,
) -> Result<CreatedReview, Failure> {
    let github = &app.github;
    if built.replies.is_empty() {
        let after = app
            .clock
            .now()
            .checked_sub(CLOCK_SKEW)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let sent = PendingReview {
            run,
            drafts: built.bodies.clone(),
            on_github: OnGithub::Sent(SentReview {
                commit_id: review.commit_id.clone(),
                event: review.event.as_str().to_owned(),
                body: review.body.clone(),
                comments: review.comments.iter().map(|c| c.body.clone()).collect(),
                after: rfc3339(after),
            }),
        };
        app.store()
            .record_pending_review(key, &sent)
            .map_err(Failure::NotRecorded)?;
        return match github.create_review(key, review).await {
            Ok(created) => Ok(created),
            // Known not to be posted, so there's nothing to look for.
            Err(PostError::Refused(err)) => {
                forget(app, key);
                Err(Failure::Refused(err))
            }
            Err(PostError::Unknown(err)) => Err(Failure::Unanswered(err)),
        };
    }
    let created = github
        .create_pending_review(key, review)
        .await
        .map_err(Failure::NotCreated)?;
    let pending = PendingReview {
        run,
        drafts: built.bodies.clone(),
        on_github: OnGithub::Pending {
            node_id: created.node_id.clone(),
            html_url: created.html_url.clone(),
        },
    };
    let node_id = &created.node_id;
    let recorded = app.store().record_pending_review(key, &pending);
    if let Err(err) = recorded {
        let discarded = github.delete_review(key, node_id).await;
        return Err(Failure::Unrecorded { err, discarded });
    }
    for (index, reply) in built.replies.iter().enumerate() {
        if let Err(err) = github.add_reply(key, node_id, &reply.new).await {
            let discarded = github.delete_review(key, node_id).await;
            if discarded.is_ok() {
                forget(app, key);
            }
            return Err(Failure::Reply {
                index,
                err,
                discarded,
            });
        }
    }
    github
        .submit_review(key, node_id, review)
        .await
        .map_err(Failure::NotSubmitted)?;
    Ok(created)
}

/// Forgets the PR's recorded review. If that fails, the next submit
/// checks it again, which finds it posted or not; nothing is sent twice.
fn forget(app: &App, key: &PrKey) {
    if let Err(err) = app.store().clear_pending_review(key) {
        warn!(url = %key.url(), "forgetting the pending review failed: {err:?}");
    }
}

/// Sends `reactions` in turn, marking each one's drafts posted as GitHub
/// takes it, until one fails: how many were sent, and the one that failed.
async fn react<'a>(
    app: &App,
    key: &PrKey,
    reactions: &'a [Reaction],
    marking: &mut Vec<color_eyre::Report>,
) -> (usize, Option<(&'a Reaction, ApiError)>) {
    let mut reacted = 0;
    for reaction in reactions {
        // Checked first, so one whose answer was lost isn't sent again.
        let sent = match app.github.has_thumbs_up(&reaction.new).await {
            Ok(true) => Ok(()),
            Ok(false) => app.github.add_reaction(&reaction.new).await,
            Err(err) => Err(err),
        };
        if let Err(err) = sent {
            warn!(url = %key.url(), "adding a thumbs-up failed: {err}");
            return (reacted, Some((reaction, err)));
        }
        reacted += 1;
        marking.extend(mark(app, key, &reaction.drafts));
    }
    (reacted, None)
}

/// Marks `ids` posted, returning the failure, if any, to show. If the
/// store can't, they're remembered as posted until `serve` restarts.
fn mark(app: &App, key: &PrKey, ids: &[i64]) -> Option<color_eyre::Report> {
    let marked = app.store().mark_posted(ids);
    if let Err(err) = &marked {
        warn!(url = %key.url(), "marking drafts posted failed: {err:?}");
        app.taken().extend(ids);
    }
    marked.err()
}

/// What a submit that found the earlier attempt's review submitted after
/// all says: nothing else was sent, and the rest needs a new preview.
fn submitted_after_all(
    pr: &PrPage,
    left_run: i64,
    done: &Submitted,
    back: &str,
    run: i64,
) -> Markup {
    let marking = done.marking.as_ref();
    let list = |ids: &[i64]| {
        html! {
            @for (i, id) in ids.iter().enumerate() {
                @if i > 0 { ", " }
                a href={ (back) "#draft-" (id) } { "draft " (id) }
            }
        }
    };
    let preview = format!(
        "{}/runs/{run}/preview?event={}",
        pr_href(&pr.key),
        ReviewEvent::Comment.as_str()
    );
    result_card(
        pr,
        "Posted earlier",
        html! {
            p.note {
                "The review an earlier submit left was submitted after all, so its drafts "
                "are now marked posted and nothing else was sent."
                @if left_run != run { " It was from " a href={ (pr_href(&pr.key)) "?run=" (left_run) } { "another run" } "." }
            }
            (copies_note(&pr.key, &done.copies.copies, marking.is_none()))
            @if !done.copies.revised.is_empty() {
                p.warn {
                    "This run's " (list(&done.copies.revised)) " are revised from drafts it posted, "
                    "and may repeat them: check them against "
                    (page::outbound(None, &done.html_url, None, "the posted review")) " before you submit again."
                }
            }
            p.note { "Preview again for anything left." }
            @if let Some(err) = marking {
                p.warn {
                    "GitHub has it, but marking its drafts posted failed: " (err)
                    ". Don't submit them again."
                }
            }
        },
        html! {
            a.btn.primary href=(preview) { "Preview the rest with Comment" }
            @if done.html_url.starts_with("https://") {
                (page::outbound(Some("btn"), &done.html_url, None, "Open it on GitHub ↗"))
            }
        },
        (back, "Back to the drafts"),
        Tone::Ask,
    )
}

/// An error as plain text: the report's `Debug` carries terminal colours
/// and a backtrace hint.
fn plain(err: &ApiError) -> String {
    match err {
        ApiError::Other(report) => format!("{report:#}"),
        other => other.to_string(),
    }
}

/// What a review GitHub didn't take says: how far it got, and what that
/// leaves on GitHub. Nothing is marked posted.
fn review_failed(pr: &PrPage, built: &Built, failure: &Failure, back: &str) -> Markup {
    let key = &pr.key;
    let replies = built.replies.len();
    // Whether the next submit finds it depends on whether it's recorded.
    let discard_note = |discarded: &Result<(), ApiError>, recorded: bool| match discarded {
        Ok(()) => html! { "The pending review was deleted, so nothing was posted." },
        Err(err) => html! {
            "Deleting the pending review failed too: " code { (plain(err)) } ". It's on "
            (page::outbound(None, &key.url(), None, "the PR")) ", visible only to you; "
            @if recorded {
                "the next submit checks it first and deletes it."
            } @else {
                "discard it there: GitHub takes only one pending review of yours per PR."
            }
        },
    };
    let (what, err, note) = match failure {
        Failure::Check(err) => (
            "checking the review left pending",
            plain(err),
            html! {
                "An earlier submit left a review pending, and it couldn't be checked, so "
                "nothing was sent: it may have been submitted after all."
            },
        ),
        Failure::Discard(err) => (
            "deleting the review left pending",
            plain(err),
            html! {
                "An earlier submit left a review pending, visible only to you, and it "
                "couldn't be deleted, so nothing was sent."
            },
        ),
        Failure::NotCreated(err) => (
            "creating the pending review",
            plain(err),
            html! {
                "Nothing was posted. If GitHub created it anyway, it's pending on "
                (page::outbound(None, &key.url(), None, "the PR")) ", visible only to you: discard it there."
            },
        ),
        Failure::NotRecorded(err) => (
            "recording the review before sending it",
            format!("{err:#}"),
            html! { "It couldn't be recorded here first, so it wasn't sent." },
        ),
        Failure::Refused(err) => (
            "posting the review",
            plain(err),
            html! { "GitHub refused it, so it wasn't posted." },
        ),
        Failure::Unanswered(err) => (
            "posting the review",
            plain(err),
            html! {
                "GitHub may have taken it anyway. The next submit looks for it first: if "
                "GitHub has it, its drafts are marked posted and it isn't sent again."
            },
        ),
        Failure::Unrecorded { err, discarded } => (
            "recording the pending review",
            format!("{err:#}"),
            html! {
                "The review was created pending but couldn't be recorded here, so it isn't "
                "submitted. " (discard_note(discarded, false))
            },
        ),
        Failure::Reply {
            index,
            err,
            discarded,
        } => (
            "adding a reply to the pending review",
            plain(err),
            html! { "Adding reply " (index + 1) " of " (replies) " failed. " (discard_note(discarded, true)) },
        ),
        Failure::NotSubmitted(err) => (
            "submitting the pending review",
            plain(err),
            html! {
                "Submitting the review failed, but GitHub may have taken it. The next submit "
                "checks it first: if it was submitted, its drafts are marked posted and it "
                "isn't sent again; if it's still pending, it's deleted and posted afresh."
            },
        ),
    };
    warn!(url = %key.url(), "{what} failed: {err}");
    result_card(
        pr,
        "Posting failed",
        html! {
            pre.error { (err) }
            (yours_in_the_way(key, built, failure))
            p.note { (note) " Nothing was marked posted, and nothing is retried." }
            @if !built.reactions.is_empty() {
                p.note { "No 👍 were sent: they go after the review." }
            }
        },
        html! {},
        (back, "Back to the drafts"),
        Tone::Failed,
    )
}

/// For a review GitHub refused, or wouldn't create pending, while you had
/// one of your own pending there: that it's the likely reason.
fn yours_in_the_way(key: &PrKey, built: &Built, failure: &Failure) -> Markup {
    let likely = built.in_progress.is_some()
        && matches!(failure, Failure::Refused(_) | Failure::NotCreated(_));
    html! {
        @if likely {
            p.warn {
                "You have a pending review on GitHub, which is most likely why: submit or "
                "discard " (page::outbound(None, &format!("{}/files", key.url()), None, "it")) " there first, then "
                "submit this again."
            }
        }
    }
}

/// How a submit went, once GitHub took something.
struct Outcome<'a> {
    /// The review's page, if there was one to post.
    posted: Option<&'a str>,
    /// Thumbs-ups added.
    reacted: usize,
    /// The thumbs-up that failed, and why; none after it were sent.
    failed: Option<(&'a Reaction, String)>,
    /// Word for word copies of the posted drafts in the PR's runs, as
    /// `(run, draft)`, marked posted with them.
    copies: Vec<(i64, i64)>,
    /// Whether marking the review's drafts and `copies` posted worked.
    copies_marked: bool,
    /// Failures marking what GitHub took as posted.
    marking: Vec<color_eyre::Report>,
}

impl Outcome<'_> {
    /// "Not posted" when the only request, or the first of only
    /// thumbs-ups, failed.
    fn heading(&self) -> &'static str {
        match (&self.failed, self.posted, self.reacted) {
            (None, ..) => "Posted",
            (Some(_), None, 0) => "Not posted",
            (Some(_), ..) => "Partly posted",
        }
    }

    /// Whether everything went, and its card has nothing for you to check.
    fn nothing_left(&self) -> bool {
        self.failed.is_none()
            && self.copies.is_empty()
            && self.copies_marked
            && self.marking.is_empty()
    }
}

/// The drafts that are word for word `copies` of posted ones, each linked
/// through its own run, and whether they were `marked` posted with them.
/// Nothing when there are none.
fn copies_note(key: &PrKey, copies: &[(i64, i64)], marked: bool) -> Markup {
    html! {
        @if !copies.is_empty() {
            p.note {
                @for (i, (run, id)) in copies.iter().enumerate() {
                    @if i > 0 { ", " }
                    a href={ (pr_href(key)) "?run=" (run) "#draft-" (id) } { "draft " (id) }
                }
                @if copies.len() == 1 { " is" } @else { " are" }
                " word for word what was posted, so "
                @if marked {
                    @if copies.len() == 1 { "it's" } @else { "they're" }
                    " marked posted too."
                } @else {
                    "don't submit " @if copies.len() == 1 { "it" } @else { "them" } " either."
                }
            }
        }
    }
}

/// What a submit GitHub took looks like: the card, with a link to the
/// review there, the thumbs-ups added and any that failed, with a way to
/// preview the rest, and a warning if drafts couldn't be marked posted.
fn posted_card(pr: &PrPage, built: &Built, outcome: &Outcome<'_>, run: i64) -> Markup {
    let preview_rest = format!(
        "{}/runs/{run}/preview?event={}",
        pr_href(&pr.key),
        ReviewEvent::Comment.as_str()
    );
    let key = &pr.key;
    let comments = built.review.as_ref().map_or(0, |r| r.comments.len());
    let replies = built.replies.len();
    let meta = html! {
        (pr_ref(key))
        @if let Some(event) = built.event() {
            " · " (verdict(event)) " · "
            (comments) @if comments == 1 { " inline comment" } @else { " inline comments" }
            @if replies > 0 { " · " (replies) @if replies == 1 { " reply" } @else { " replies" } }
        }
        @if outcome.reacted > 0 { " · " (outcome.reacted) " 👍" }
    };
    let extra = html! {
        (copies_note(key, &outcome.copies, outcome.copies_marked))
        @if let Some((reaction, why)) = &outcome.failed {
            p.warn {
                "The 👍 on " (reaction.comment.author) "'s comment failed"
                @let left = built.reactions.len() - outcome.reacted;
                @if left > 1 { ", so it and the " (left - 1) " after it weren't sent" }
                ": "
            }
            pre.error { (why) }
            p.note {
                "Everything GitHub took is marked posted. To send the rest, preview again "
                "with Comment, which sends only what's left: Approve would post a second "
                "review, and Request changes needs one. A 👍 the comment already has "
                "from you isn't sent again."
            }
        }
        @for err in &outcome.marking {
            p.warn {
                "GitHub has it, but marking its drafts posted failed: " (err)
                ". Don't submit them again."
            }
        }
    };
    let go = html! {
        @if outcome.failed.is_some() {
            // Comment: an approval would post a second review.
            a.btn.primary href=(preview_rest) { "Preview the rest with Comment" }
        }
        // It's GitHub's to say, but only a web link is a link.
        @match outcome.posted {
            Some(url) if url.starts_with("https://") => {
                (page::outbound(Some("btn primary"), url, None, "Open it on GitHub ↗"))
            }
            Some(url) => code { (url) },
            None => (page::outbound(Some("btn primary"), &key.url(), None, "Open the PR on GitHub ↗")),
        }
    };
    let tone = if outcome.failed.is_some() {
        Tone::Failed
    } else {
        Tone::Done
    };
    let heading = outcome.heading();
    page::card(&Card {
        kind: "Submit review",
        heading: html! { (heading) },
        title: &pr.title,
        meta,
        extra,
        cost: None,
        go,
        back: ("/", "Back to PR List"),
        back_to_list: true,
        tone,
    })
}

/// Marks the page of a post with nothing left to read or do, for the script
/// to go on to the list, saying the same there. Any other outcome's page has
/// no mark, so its card stays until you leave it.
fn posted_mark(pr: &PrPage, built: &Built, outcome: &Outcome<'_>) -> Markup {
    let key = &pr.key;
    let to = format!("{}#{}", key.repo.name, key.number);
    let says = match built.event() {
        Some(event) => format!("Posted to {to} · {}", verdict_label(event)),
        None => format!("Added {} 👍 on {to}", outcome.reacted),
    };
    // It's GitHub's to say, but only a web link is a link.
    let review = outcome.posted.filter(|url| url.starts_with("https://"));
    html! {
        span #posted hidden data-key=(key) data-says=(says)
            data-review=(review.unwrap_or(&key.url())) {}
    }
}

/// A submit's outcome, in the card confirm pages use.
fn result_card(
    pr: &PrPage,
    heading: &str,
    extra: Markup,
    go: Markup,
    back: (&str, &str),
    tone: Tone,
) -> Markup {
    page::card(&Card {
        kind: "Submit review",
        heading: html! { (heading) },
        title: &pr.title,
        meta: pr_ref(&pr.key),
        extra,
        cost: None,
        go,
        back,
        back_to_list: false,
        tone,
    })
}

fn result_page(app: &App, key: &PrKey, title: &str, content: &Markup) -> Markup {
    page::layout_in(
        app,
        Kind::Other,
        title,
        &[pr::crumb(key), html! { "submit" }],
        content,
    )
}

/// A verdict as people say it.
fn verdict(event: ReviewEvent) -> &'static str {
    match event {
        ReviewEvent::Comment => "comment",
        ReviewEvent::RequestChanges => "request changes",
        ReviewEvent::Approve => "approve",
    }
}

#[cfg(test)]
mod tests {
    use sanic_core::{pr::PrKey, repo::RepoName};

    use super::*;

    fn draft(path: Option<&str>, start: Option<u32>, line: Option<u32>, side: &str) -> DraftRow {
        DraftRow {
            id: 1,
            run_id: 1,
            key: PrKey {
                repo: RepoName::new("Org", "Repo"),
                number: 7,
            },
            kind: "comment".into(),
            path: path.map(Into::into),
            line,
            start_line: start,
            side: Some(side.into()),
            severity: None,
            confidence: None,
            original_body: String::new(),
            edited_body: None,
            based_on: None,
            status: "accepted".into(),
            unanchored: true,
            choice: None,
            note: None,
            drop_reason: None,
            obsolete: None,
            polled_since: false,
        }
    }

    #[test]
    fn a_post_has_nothing_left_only_if_all_of_it_went_and_was_marked() {
        let whole = || Outcome {
            posted: Some("https://github.com/org/repo/pull/7#pullrequestreview-5"),
            reacted: 0,
            failed: None,
            copies: Vec::new(),
            copies_marked: true,
            marking: Vec::new(),
        };
        assert!(whole().nothing_left());
        let copies = Outcome {
            copies: vec![(2, 9)],
            ..whole()
        };
        assert!(!copies.nothing_left());
        let unmarked_copies = Outcome {
            copies_marked: false,
            ..whole()
        };
        assert!(!unmarked_copies.nothing_left());
        let unmarked = Outcome {
            marking: vec![color_eyre::eyre::eyre!("the disk is full")],
            ..whole()
        };
        assert!(!unmarked.nothing_left());
    }

    #[test]
    fn body_links_point_at_the_reviewed_commit() {
        let link = |d: &DraftRow| blob_link(d, "abc123");
        assert_eq!(
            link(&draft(Some("src/lib.rs"), None, Some(4), "RIGHT")).as_deref(),
            Some("https://github.com/org/repo/blob/abc123/src/lib.rs?plain=1#L4")
        );
        assert_eq!(
            link(&draft(Some("src/lib.rs"), Some(2), Some(4), "RIGHT")).as_deref(),
            Some("https://github.com/org/repo/blob/abc123/src/lib.rs?plain=1#L2-L4")
        );
        assert_eq!(
            link(&draft(Some("docs/a b#c?é.md"), Some(4), Some(4), "RIGHT")).as_deref(),
            Some("https://github.com/org/repo/blob/abc123/docs/a%20b%23c%3F%C3%A9.md?plain=1#L4")
        );
        // Lines of the old file aren't in the reviewed commit; no line, no link.
        assert_eq!(
            link(&draft(Some("src/lib.rs"), None, Some(4), "LEFT")),
            None
        );
        assert_eq!(link(&draft(Some("src/lib.rs"), None, None, "RIGHT")), None);
        assert_eq!(link(&draft(None, None, Some(4), "RIGHT")), None);
    }

    #[test]
    fn a_path_is_posted_as_code_only_if_github_might_read_something_into_it() {
        for plain in [
            "src/foo_bar-2.rs:3",
            "src/foo_bar-2.rs:3-14 (old)",
            "app/@modal.tsx:3",
            "app/$id & é.tsx:3",
            "docs/c#/a#b.md:3",
            "sites/www.example.com/index.html:3",
            "assets/app.7c8af80cb6.js:3",
            "fixtures/7c8af80cb6/x:3",
            "migrations/20261228_rings.sql:3",
            "high-1.md:3",
            "a:b.md:3",
            "tails \u{1f469}\u{200d}\u{1f4bb}.md:3",
            "?:3",
        ] {
            for linked in [true, false] {
                assert_eq!(plain_or_code(plain.into(), linked), plain);
            }
        }
        for risky in [
            "a @octocat:3",
            "a/@octocat:3",
            "a/@octocat. x:3",
            "@org/security:3",
            "a @org/security http:3",
            "é@octocat:3",
            "foo@2x.png:3",
            "a+@b.example:3",
            "org/repo@7c8af80cb6:3",
            "org/repo#1:3",
            "a/#1.rs:3",
            "a/GH-1.md:3",
            "http://e.example/x.rs:3",
            "a/HTTPS://e.example:3",
            "ftp://e.example:3",
            "www.e.example/x:3",
            "a_www.e.example:3",
            "mailto:a@b.example:3",
            "a/CVE-2026-1.md:3",
            "GHSA-aaaa-bbbb-cccc:3",
            "7c8af80cb6.rs:3",
            "a (7c8af80cb6):3",
            ":tada:.rs:3",
            "a :+1: b:3",
            "x:tada:3",
            "p/__init__.py:3",
            "app/[slug]/page.tsx:3",
            "a&amp;b.rs:3",
            "$a$.rs:3",
        ] {
            for linked in [true, false] {
                assert_eq!(plain_or_code(risky.into(), linked), format!("`{risky}`"));
            }
        }
        for (path, code) in [
            ("a`b``c:3", "```a`b``c:3```"),
            ("`a`:3", "`` `a`:3 ``"),
            (" a:3", "`  a:3 `"),
        ] {
            for linked in [true, false] {
                assert_eq!(plain_or_code(path.into(), linked), code);
            }
        }
    }

    #[test]
    fn a_path_that_may_name_a_team_is_plain_only_within_a_link() {
        for path in [
            "node_modules/@types/x.d.ts",
            "app/@modal/page.tsx",
            "docs/@org/security.md",
        ] {
            let linked = body_section(&draft(Some(path), None, Some(4), "RIGHT"), "abc123");
            assert!(
                linked.starts_with(&format!("**[{path}:4](https://")),
                "{linked}"
            );
            let old = body_section(&draft(Some(path), None, Some(4), "LEFT"), "abc123");
            assert!(old.starts_with(&format!("**`{path}:4 (old)`**\n")), "{old}");
        }
    }
}
