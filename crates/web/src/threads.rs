//! The PR's existing review threads on its page: a summary over the
//! drafts, each thread beside the drafts it overlaps and in their diff,
//! and the rest folded away. A thread a draft was posted as is that
//! draft's posted form, and an existing thread to every other draft.

use std::{
    collections::{HashMap, HashSet},
    time::SystemTime,
};

use maud::{Markup, html};
use sanic_core::{
    label::{visible_prose, visible_text},
    pr::{BodyState, CONVERSATION_THREAD, Comment, PrKey, Thread, is_login},
    run::Side,
    state::is_unanswered,
};
use sanic_runner::diff::DiffIndex;
use sanic_store::{DraftRow, Posted, Store, ThreadChoice, draft_span, matches_body};

use crate::{App, cells, links::At, markdown, page, pr_href};

/// How much of a comment's body an excerpt shows.
pub const EXCERPT: usize = 160;

/// The review threads a run's drafts are shown with, and the head their
/// lines are compared on: the run's.
#[derive(Debug, Clone, Copy)]
pub struct Existing<'a> {
    pub key: &'a PrKey,
    pub threads: &'a [Thread],
    pub head: &'a str,
    /// The run whose drafts are shown; `None` when the PR has no review to
    /// show its threads beside, so nothing was posted from here.
    pub run: Option<i64>,
    /// The PR's head as last polled, for links to GitHub.
    pub pr_head: &'a str,
    /// The run's diff, for the lines a suggestion in a thread replaces.
    pub diff: Option<&'a DiffIndex>,
    /// The login the page is for, whose threads are labelled yours.
    pub me: &'a str,
    /// Your own PR, where any thread can wait on you; see
    /// [`sanic_core::state::is_unanswered`].
    pub own_pr: bool,
    /// When you last approved the PR, which answers the threads before it.
    pub approved_at: Option<&'a str>,
    pub posted: &'a Posted,
    /// Who opened the PR, whose comments are badged; empty if unknown.
    pub pr_author: &'a str,
    /// When the page is drawn, for how long ago each comment was.
    pub now: SystemTime,
}

/// A PR's threads as last polled, and what [`Existing`] says of them from
/// the store.
#[derive(Debug)]
pub struct Polled {
    pub threads: Vec<Thread>,
    /// Which of them its drafts were posted as.
    pub posted: Posted,
    /// See [`Existing::approved_at`].
    pub approved_at: Option<String>,
}

/// `key`'s threads, for `me`.
pub fn load(store: &Store, key: &PrKey, me: &str) -> color_eyre::Result<Polled> {
    let threads = store.threads(key)?;
    let posted = Posted::of(&threads, &store.posted_drafts(key)?, me);
    Ok(Polled {
        threads,
        posted,
        approved_at: store.approved_at(key, me)?,
    })
}

impl<'a> Existing<'a> {
    /// Where links to the threads' lines point.
    pub fn at(self) -> At<'a> {
        At {
            key: self.key,
            reviewed: self.head,
            current: self.pr_head,
        }
    }

    /// Who and when the threads' comments are shown against.
    pub fn people(self) -> People<'a> {
        People {
            pr_author: Some(self.pr_author).filter(|a| !a.is_empty()),
            now: self.now,
        }
    }

    /// The PR's inline review threads with comments, as the diff shows
    /// them: not the ones the run's drafts were posted as, which are with
    /// those drafts. The conversation isn't on any lines.
    pub fn inline(self) -> impl Iterator<Item = &'a Thread> {
        self.with_comments().filter(move |t| {
            self.run
                .is_none_or(|run| !self.posted.posted_in_run(run, t))
        })
    }

    /// The PR's inline review threads with comments, posted from here or
    /// not.
    pub fn with_comments(self) -> impl Iterator<Item = &'a Thread> {
        self.threads
            .iter()
            .filter(|t| t.id != CONVERSATION_THREAD && !t.comments.is_empty())
    }

    /// [`Self::with_comments`] and the conversation, which is on no lines
    /// but is a thread the status line counts.
    pub fn every_thread(self) -> impl Iterator<Item = &'a Thread> {
        self.threads.iter().filter(|t| !t.comments.is_empty())
    }

    /// The thread draft `id` was posted as, if it's on the PR.
    pub fn posted_as(self, id: i64) -> Option<&'a Thread> {
        let thread = self.posted.thread_of(id)?;
        self.with_comments().find(|t| t.id == thread)
    }

    /// The page on GitHub of the comment `draft` was posted as: the first of
    /// its thread, or, for a reply, the only one of yours in the thread that
    /// can be it: word for word the draft, or with a body that isn't fetched
    /// yet, and not what another draft was posted as. `None` if it isn't
    /// posted, the PR hasn't been polled since, or that doesn't settle it.
    pub fn posted_link(self, draft: &DraftRow) -> Option<&'a str> {
        if draft.status != "posted" {
            return None;
        }
        if let Some(thread) = self.posted_as(draft.id) {
            return link(thread);
        }
        let Some(ThreadChoice::Reply { thread }) = &draft.choice else {
            return None;
        };
        if !draft.polled_since {
            return None;
        }
        let thread = self.with_comments().find(|t| t.id == *thread)?;
        let started = self
            .posted
            .draft_of(thread)
            .and_then(|_| thread.first_comment_id());
        let mut candidates = thread.comments.iter().filter(|c| {
            is_login(&c.author, self.me)
                && Some(c.id.as_str()) != started
                && (c.body_state != BodyState::Current || matches_body(c, draft.body()))
        });
        let only = candidates.next().filter(|_| candidates.next().is_none())?;
        matches_body(only, draft.body())
            .then(|| comment_link(only))
            .flatten()
    }

    /// Whether `thread` was started by you, and if so, whether from here.
    pub fn mine(self, thread: &Thread) -> Mine {
        if let Some(from) = self.posted.draft_of(thread) {
            return Mine::PostedFrom {
                run: from.run_id,
                draft: from.id,
            };
        }
        let yours = thread
            .comments
            .first()
            .is_some_and(|c| is_login(&c.author, self.me));
        if yours { Mine::Yours } else { Mine::Theirs }
    }

    /// Whether `thread` waits on your answer, by the same rule as the
    /// status line's count.
    pub fn waiting(self, thread: &Thread) -> bool {
        is_unanswered(thread, self.me, self.own_pr, self.approved_at)
    }

    /// `thread` in full, labelled if it's yours; see [`thread_box_with`].
    pub fn thread_box(self, thread: &Thread) -> Markup {
        thread_box_with(
            self.at(),
            self.people(),
            self.diff,
            thread,
            self.mine(thread),
            Marks {
                chosen: false,
                waiting: self.waiting(thread),
            },
            &Around::default(),
        )
    }

    /// The threads `draft` overlaps; see [`Thread::overlaps`]. Those you
    /// posted from here count: only a posted draft has a thread as its
    /// posted form. A draft that's posted, rejected or dismissed overlaps
    /// none: it won't be posted again, or as it is.
    pub fn overlapping(self, draft: &DraftRow) -> Vec<&'a Thread> {
        if matches!(draft.status.as_str(), "posted" | "rejected" | "dismissed") {
            return Vec::new();
        }
        let Some((path, side, lines)) = lines(draft) else {
            return Vec::new();
        };
        self.with_comments()
            .filter(|t| t.overlaps(path, side, lines, self.head))
            .collect()
    }

    /// Threads on `path` whose last line on the head is `line` of `side`,
    /// for showing in place in a diff.
    pub fn ending_at(self, path: &str, side: Side, line: u32) -> Vec<&'a Thread> {
        self.inline()
            .filter(|t| {
                t.path.as_deref() == Some(path)
                    && t.place
                        .lines_at(t.line, self.head)
                        .is_some_and(|(s, _, last)| s == side && last == line)
            })
            .collect()
    }
}

/// Who started a thread, as its heading says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mine {
    Theirs,
    /// You, on GitHub.
    Yours,
    /// You, posting draft `draft` of run `run` from here.
    PostedFrom {
        run: i64,
        draft: i64,
    },
}

/// The commit `thread`'s lines are lines of, with its path, side and
/// first and last lines there: the head it was fetched at, or, once
/// outdated, the commit it was left on. `None` for a thread on no lines.
pub fn placed(thread: &Thread) -> Option<(&str, &str, Side, (u32, u32))> {
    let path = thread.path.as_deref()?;
    [
        thread.place.head.as_deref(),
        thread.place.original_commit.as_deref(),
    ]
    .into_iter()
    .flatten()
    .find_map(|commit| {
        let (side, first, last) = thread.place.lines_at(thread.line, commit)?;
        Some((commit, path, side, (first, last)))
    })
}

/// `draft`'s path, side and first and last lines, if it's on lines.
pub fn lines(draft: &DraftRow) -> Option<(&str, Side, (u32, u32))> {
    let (path, line) = (draft.path.as_deref()?, draft.line?);
    let (side, start, line) = draft_span(draft.side.as_deref(), draft.start_line, line);
    Some((path, side, (start, line)))
}

/// The PR's existing review threads in numbers: how many there are, how
/// many overlap a draft, and how many of the rest the drafts shown were
/// posted as or posted in, which are with their drafts: one a draft overlaps
/// counts as overlapping.
pub struct Summary {
    overlapping: u32,
    /// How many drafts those overlap.
    drafts: u32,
    /// The ones no draft overlaps or was posted in.
    rest: u32,
    /// How many of both are resolved.
    resolved: u32,
    posted: u32,
}

impl Summary {
    /// `None` when the PR has no review threads.
    pub fn of(existing: Existing<'_>, drafts: &[DraftRow]) -> Option<Self> {
        let mut overlapped: HashSet<&str> = HashSet::new();
        let mut overlapping_drafts = 0;
        for draft in drafts {
            let threads = existing.overlapping(draft);
            overlapping_drafts += u32::from(!threads.is_empty());
            overlapped.extend(threads.iter().map(|t| t.id.as_str()));
        }
        // Threads the drafts shown were posted as, or a posted reply or 👍
        // went in, which their cards link to or show.
        let posted_here: HashSet<&str> = drafts
            .iter()
            .filter(|d| d.status == "posted")
            .filter_map(|d| {
                existing
                    .posted
                    .thread_of(d.id)
                    .or_else(|| d.choice.as_ref().map(ThreadChoice::thread))
            })
            .collect();
        let mut summary = Self {
            overlapping: 0,
            drafts: overlapping_drafts,
            rest: 0,
            resolved: 0,
            posted: 0,
        };
        for thread in existing.with_comments() {
            let count = if overlapped.contains(thread.id.as_str()) {
                &mut summary.overlapping
            } else if posted_here.contains(thread.id.as_str()) {
                summary.posted += 1;
                continue;
            } else {
                &mut summary.rest
            };
            *count += 1;
            summary.resolved += u32::from(thread.resolved);
        }
        (summary.threads() > 0 || summary.posted > 0).then_some(summary)
    }

    fn threads(&self) -> u32 {
        self.overlapping + self.rest
    }

    fn hint(&self) -> Option<&'static str> {
        (self.overlapping > 0).then_some("Each is shown beside the drafts it overlaps.")
    }

    /// The threads part of the status strip (see [`crate::strip`]), with a
    /// link to the ones no draft overlaps.
    pub fn line(&self) -> Markup {
        let (threads, rest) = (self.threads(), self.rest);
        html! {
            span.threads #existing title=[self.hint()] {
                span.lead { "💬 " }
                @if threads > 0 {
                    b { (threads) } @if threads == 1 { " existing review thread" } @else { " existing review threads" }
                    " · "
                    @if self.overlapping == 0 { b { "0" } } @else { b.hot { (self.overlapping) } }
                    " overlap" @if self.overlapping == 1 { "s" } " your drafts"
                    @if self.resolved > 0 { " · " (self.resolved) " resolved" }
                    @if self.posted > 0 { " · " }
                }
                @if self.posted > 0 {
                    b { (self.posted) } " posted from here"
                }
                @if rest > 0 {
                    " · "
                    a.threads-rest href="#threads" {
                        (rest) @if rest == 1 { " thread doesn't" } @else { " threads don't" }
                        " overlap a draft"
                    }
                }
            }
        }
    }

    /// The same by the heading of the comments they'd be among, as one link
    /// to them.
    pub fn note(&self) -> Markup {
        let mut said = Vec::new();
        let threads = self.threads();
        if threads > 0 {
            let threads = cells::plural(threads, "existing thread", "existing threads");
            let overlap = match self.overlapping {
                0 => String::new(),
                n if n == self.threads() => ", overlapping ".into(),
                n => format!(", {n} overlapping "),
            };
            let drafts = if self.overlapping > 0 {
                cells::plural(self.drafts, "draft", "drafts")
            } else {
                String::new()
            };
            said.push(format!("{threads}{overlap}{drafts}"));
        }
        if self.resolved > 0 {
            said.push(format!("{} resolved", self.resolved));
        }
        if self.posted > 0 {
            said.push(format!("{} posted from here", self.posted));
        }
        html! { a.threads-note #existing href="#threads" title=[self.hint()] { (said.join(", ")) } }
    }
}

/// How a thread box is marked out from the others.
#[derive(Debug, Clone, Copy, Default)]
pub struct Marks {
    /// A draft posts in it.
    pub chosen: bool,
    /// It waits on your answer.
    pub waiting: bool,
}

/// Every review thread the PR has, whatever the drafts do: the ones
/// waiting on your answer first, then the rest, with the resolved ones
/// folded away. `ask` gives a thread its "Agent…" link, where there's a
/// review to revise.
pub fn section(
    existing: Existing<'_>,
    drafts: &[DraftRow],
    code: &Code<'_>,
    ask: impl Fn(&Thread) -> Markup,
) -> Markup {
    // Shown in full beside their drafts already, so here they're a line
    // each: the same thread twice on one page reads as two.
    let above: HashSet<&str> = drafts
        .iter()
        .flat_map(|d| existing.overlapping(d))
        .map(|t| t.id.as_str())
        .collect();
    let (mut waiting, mut open, mut resolved) = (Vec::new(), Vec::new(), Vec::new());
    for thread in existing.every_thread() {
        if thread.resolved {
            resolved.push(thread);
        } else if existing.waiting(thread) {
            waiting.push(thread);
        } else {
            open.push(thread);
        }
    }
    if waiting.is_empty() && open.is_empty() && resolved.is_empty() {
        return html! {};
    }
    let box_of = |thread: &Thread| {
        let waiting = existing.waiting(thread);
        if above.contains(thread.id.as_str()) {
            return html! {
                div.thread.waiting[waiting] data-thread=(thread.id) data-github=[link(thread)] {
                    (thread_head_with(existing.at(), thread, existing.mine(thread), waiting))
                    p.dim { "Shown with your drafts above." }
                }
            };
        }
        thread_box_with(
            existing.at(),
            existing.people(),
            existing.diff,
            thread,
            existing.mine(thread),
            Marks {
                chosen: false,
                waiting,
            },
            &Around {
                above: code.of(thread),
                actions: ask(thread),
                ..Around::default()
            },
        )
    };
    html! {
        section #threads {
            h2 {
                "Review threads"
                @if !waiting.is_empty() {
                    " · " span.hot { (waiting.len()) " waiting on you" }
                }
            }
            @for thread in waiting.iter().chain(&open) { (box_of(thread)) }
            @if !resolved.is_empty() {
                details.threads-resolved #threads-resolved {
                    summary {
                        (resolved.len())
                        @if resolved.len() == 1 { " resolved thread" } @else { " resolved threads" }
                    }
                    @for thread in &resolved { (box_of(thread)) }
                }
            }
        }
    }
}

/// Who the comments of a thread are shown against.
#[derive(Debug, Clone, Copy)]
pub struct People<'a> {
    /// Who opened the PR, whose comments get an Author badge.
    pub pr_author: Option<&'a str>,
    /// When the page is drawn, for each comment's age.
    pub now: SystemTime,
}

/// What a thread box holds besides its heading and comments.
#[derive(Debug, Clone, Default)]
pub struct Around {
    /// Between the heading and the comments: the code the thread is on.
    pub above: Markup,
    /// Under the comments.
    pub actions: Markup,
    /// Last in the timeline: a draft reply, as a `li.cm.draft-reply`.
    pub draft: Markup,
}

/// A thread in full: where it is, its state, a link, and each comment as a
/// timeline, its suggestions against the lines `diff` has.
pub fn thread_box(
    at: At<'_>,
    people: People<'_>,
    diff: Option<&DiffIndex>,
    thread: &Thread,
) -> Markup {
    thread_box_with(
        at,
        people,
        diff,
        thread,
        Mine::Theirs,
        Marks::default(),
        &Around::default(),
    )
}

/// [`thread_box`], labelled with whose it is, marked as `marks` says, and
/// holding `around`.
pub fn thread_box_with(
    at: At<'_>,
    people: People<'_>,
    diff: Option<&DiffIndex>,
    thread: &Thread,
    mine: Mine,
    marks: Marks,
    around: &Around,
) -> Markup {
    thread_box_failing(
        at,
        people,
        diff,
        thread,
        (mine, marks, around),
        &HashMap::new(),
    )
}

/// [`thread_box_with`], its comments in `failed` (by id, with GitHub's
/// error) shown as given up on rather than still loading.
pub fn thread_box_failing(
    at: At<'_>,
    people: People<'_>,
    diff: Option<&DiffIndex>,
    thread: &Thread,
    (mine, marks, around): (Mine, Marks, &Around),
    failed: &HashMap<String, String>,
) -> Markup {
    let cx = markdown::Context::thread(diff, thread, at.reviewed);
    html! {
        div.thread.resolved[thread.resolved].chosen[marks.chosen].waiting[marks.waiting]
            data-thread=(thread.id) data-github=[link(thread)] {
            (thread_head_with(at, thread, mine, marks.waiting))
            (around.above)
            ol.tl {
                @for (i, comment) in thread.comments.iter().enumerate() {
                    li.cm data-comment=(comment.id) data-github=[comment_link(comment)] {
                        (avatar(&comment.author))
                        div.cmb {
                            div.cmh {
                                b { (comment.author) }
                                @if people.pr_author.is_some_and(|a| is_login(&comment.author, a)) {
                                    span.stag.t-wait title="Opened the PR" { "Author" }
                                }
                                span.dim { @if i == 0 { "commented" } @else { "replied" } }
                                (cells::since(people.now, &comment.created_at))
                            }
                            (body(comment, &cx, failed.get(&comment.id).map(String::as_str)))
                        }
                    }
                }
                (around.draft)
            }
            (around.actions)
        }
    }
}

/// How many fills an avatar has; see `.av-0` to `.av-5` in the CSS.
const AVATAR_FILLS: u32 = 6;

/// `login`'s square avatar: its initials on one of a fixed set of fills,
/// the same for the same login.
pub fn avatar(login: &str) -> Markup {
    let fill = fill(login);
    html! { span.av.{ "av-" (fill) } aria-hidden="true" { (initials(login)) } }
}

/// Which of the [`AVATAR_FILLS`] fills `login` has: FNV-1a of the login
/// without its case, so it doesn't change from one page to the next.
fn fill(login: &str) -> u32 {
    let hash = login.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte.to_ascii_lowercase())).wrapping_mul(0x0100_0193)
    });
    hash % AVATAR_FILLS
}

/// Two letters for `login`: the first of its first and last words when
/// it's `-` or `_` separated, else its first two characters, without a
/// `[bot]` suffix. `?` if there is nothing to take.
pub fn initials(login: &str) -> String {
    let name = login.strip_suffix("[bot]").unwrap_or(login);
    let words: Vec<&str> = name.split(['-', '_']).filter(|w| !w.is_empty()).collect();
    let letters =
        |text: &str| -> Vec<char> { text.chars().filter(|c| c.is_alphanumeric()).collect() };
    let picked: Vec<char> = match words.as_slice() {
        [first, .., last] => [first, last]
            .iter()
            .filter_map(|w| letters(w).first().copied())
            .collect(),
        _ => letters(name).into_iter().take(2).collect(),
    };
    if picked.is_empty() {
        return "?".into();
    }
    picked.iter().collect::<String>().to_uppercase()
}

/// A thread's heading: where it is, whether it's resolved or outdated,
/// whether it's yours, and its link on GitHub. Its lines on the reviewed
/// head link to them there; see [`At::lines`].
pub fn thread_head(at: At<'_>, thread: &Thread, mine: Mine) -> Markup {
    thread_head_with(at, thread, mine, false)
}

/// [`thread_head`], flagged when the thread waits on your answer.
pub fn thread_head_with(at: At<'_>, thread: &Thread, mine: Mine, waiting: bool) -> Markup {
    let head = at.reviewed;
    let conversation = thread.id == CONVERSATION_THREAD;
    let path = thread.path.as_deref().unwrap_or("?");
    let place = &thread.place;
    let range = |side: Option<Side>, first: Option<u32>, last: u32| {
        let old = if side == Some(Side::Left) {
            " (old)"
        } else {
            ""
        };
        match first {
            Some(first) if first != last => format!(":{first}-{last}{old}"),
            _ => format!(":{last}{old}"),
        }
    };
    // GitHub's lines when they aren't the reviewed head's, flagged.
    let on_head = place.lines_at(thread.line, head);
    let (lines, elsewhere) = match on_head {
        Some((side, first, last)) => (Some(range(Some(side), Some(first), last)), false),
        None => match (thread.line, place.original_line) {
            (Some(line), _) if !place.outdated => {
                (Some(range(place.side, place.start_line, line)), true)
            }
            (_, Some(line)) => (
                Some(range(place.side, place.original_start_line, line)),
                true,
            ),
            _ => (None, false),
        },
    };
    let count = thread.comments.len();
    html! {
        div.th {
            @if conversation {
                span.anc { "the conversation" }
            } @else if let Some(url) = on_head
                .filter(|_| thread.path.is_some())
                .and_then(|(side, first, last)| at.lines(path, side, (first, last)))
            {
                (page::outbound(Some("anc"), &url, Some("On GitHub, at the reviewed commit"), &html! {
                    (visible_text(path)) @if let Some(lines) = &lines { (lines) }
                }))
            } @else {
                span.anc { (visible_text(path)) @if let Some(lines) = &lines { (lines) } }
            }
            @if elsewhere {
                span.dim title="Lines of another commit than the one reviewed, so they aren't compared with the drafts'." {
                    "on another commit"
                }
            }
            @match mine {
                Mine::Theirs => {}
                Mine::Yours => {
                    span.chip.dim title="You started it on GitHub." { "yours" }
                }
                Mine::PostedFrom { run, draft } => {
                    a.chip.dim href={ (pr_href(at.key)) "?run=" (run) "#draft-" (draft) }
                        title={ "You posted it from here, as draft " (draft) "." } {
                        "you posted this from run " (run)
                    }
                }
            }
            @if waiting {
                span.chip.hot title="Someone's comment here is newer than your last answer." {
                    "waiting on you"
                }
            }
            @if thread.resolved { span.chip.dim { "resolved" } }
            @if thread.place.outdated { span.chip.dim { "outdated" } }
            span.dim {
                (count) @if count == 1 { " comment" } @else { " comments" }
            }
            @if let Some(url) = link(thread) {
                (page::outbound(Some("gh"), url, None, "on GitHub ↗"))
            }
        }
    }
}

/// The attempt cursor a page that waits on `key`'s comments counts their
/// fetches from: `since`, carried by its rereads, or else, on its first
/// load, now, having asked `serve` for them.
pub fn asked_since(app: &App, key: &PrKey, since: Option<i64>) -> Result<i64, crate::Error> {
    if let Some(since) = since {
        return Ok(since);
    }
    let now = app
        .store()
        .attempt_cursor()
        .map_err(crate::Error::pr(key))?;
    app.control.details(key.clone());
    Ok(now)
}

/// A comment's body, rendered, as far as fetches have brought it: one
/// none has brought says "loading…", and an earlier version's text is
/// marked "edited, refreshing…". With `failed`, GitHub's error once its
/// fetches gave up, they say "couldn't load this comment" and "couldn't
/// load the latest edit", the error on hover.
pub fn body(comment: &Comment, cx: &markdown::Context, failed: Option<&str>) -> Markup {
    let note = |refreshing: &str, gave_up: &str| match failed {
        None => html! { p.bodynote.dim { (refreshing) } },
        Some(error) => html! { p.bodynote.dim title=(error) { (gave_up) } },
    };
    match comment.body_state {
        BodyState::Current => markdown::render(&comment.body, cx),
        BodyState::Old => html! {
            (note("edited, refreshing…", "couldn't load the latest edit"))
            (markdown::render(&comment.body, cx))
        },
        BodyState::Missing => note("loading…", "couldn't load this comment"),
    }
}

/// [`excerpt_of`] a comment's body, as far as fetches have brought it:
/// "loading…" for one none has, an earlier version marked as such.
pub fn comment_excerpt(comment: &Comment, max: usize) -> String {
    match comment.body_state {
        BodyState::Current => excerpt_of(&comment.body, max),
        BodyState::Old => format!("{} (edited, refreshing…)", excerpt_of(&comment.body, max)),
        BodyState::Missing => "loading…".into(),
    }
}

/// Who said what, shortened, with all of it on hover.
pub fn said(comment: &Comment) -> Markup {
    html! {
        b { (comment.author) } ": "
        span.excerpt title=(comment.body) { (comment_excerpt(comment, EXCERPT)) }
    }
}

/// An instruction asking the agent to answer `thread`, for the Agent
/// card's box to start with. It's a starting point, not a form: you edit
/// it before the agent sees it. It's sent as your own words, so it hides
/// nothing that the PR's text has in it.
pub fn answer_prompt(thread: &Thread) -> String {
    use std::fmt::Write;
    let mut out = String::from("Draft an answer to this review thread");
    if let Some(path) = &thread.path {
        out.push_str(" on ");
        out.push_str(&visible_text(path));
        if let Some(line) = thread.line {
            let _ = write!(out, ":{line}");
        }
    }
    out.push_str(".\n\n");
    for comment in &thread.comments {
        // Asked once the thread's fetches have settled, so a body still
        // not current is one they gave up on, and says so.
        let said = match comment.body_state {
            BodyState::Current => excerpt_of(&comment.body, 400),
            BodyState::Old => format!(
                "{} (an earlier version; the latest couldn't be loaded)",
                excerpt_of(&comment.body, 400)
            ),
            BodyState::Missing => "(this comment couldn't be loaded)".into(),
        };
        let _ = writeln!(out, "{}: {}", comment.author, visible_prose(&said));
    }
    out
}

/// A thread's page on GitHub: its first comment's, if GitHub gave one.
pub fn link(thread: &Thread) -> Option<&str> {
    thread.comments.first().and_then(comment_link)
}

/// A comment's page on GitHub, if GitHub gave one there.
pub fn comment_link(comment: &Comment) -> Option<&str> {
    comment
        .url
        .as_deref()
        .filter(|url| url.starts_with("https://github.com/"))
}

/// `body` on one line, cut at `max` characters.
pub fn excerpt_of(body: &str, max: usize) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{}…", cut.trim_end())
}

/// The code each thread is on, for [`section`]: the reviewed diff where
/// it has those lines, else the hunk GitHub itself shows the thread
/// against, which needs no local checkout.
#[derive(Debug, Clone, Copy)]
pub struct Code<'a> {
    existing: Existing<'a>,
}

impl<'a> Code<'a> {
    pub fn new(existing: Existing<'a>) -> Self {
        Self { existing }
    }

    fn of(&self, thread: &Thread) -> Markup {
        if let Some((commit, path, side, lines)) = placed(thread)
            && commit == self.existing.head
            && let Some(diff) = self.existing.diff
            && let Some(shown) = crate::diff::at(diff, path, side, lines, self.existing)
        {
            return shown;
        }
        let Some(hunk) = &thread.diff_hunk else {
            return html! {};
        };
        crate::diff::from_hunk(hunk, thread.line).unwrap_or_else(|| html! {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatars_have_two_letters_and_a_steady_fill() {
        assert_eq!(initials("gotta-go-fast"), "GF");
        assert_eq!(initials("ringcollector"), "RI");
        assert_eq!(initials("dependabot[bot]"), "DE");
        assert_eq!(initials("x"), "X");
        assert_eq!(initials("---"), "?");
        assert_eq!(initials("[bot]"), "?");
        assert_eq!(fill("Alice"), fill("alice"));
        assert!(
            ["alice", "bob", "carol", "dave", "erin"]
                .iter()
                .all(|l| fill(l) < AVATAR_FILLS)
        );
        assert_eq!(fill("alice"), fill("alice"));
    }

    #[test]
    fn excerpts_are_one_line_and_cut_short() {
        assert_eq!(excerpt_of("why\n\n  this?", EXCERPT), "why this?");
        let long = "word ".repeat(100);
        let cut = excerpt_of(&long, EXCERPT);
        assert!(cut.ends_with("word…"), "{cut}");
        assert!(cut.chars().count() <= EXCERPT + 1);
    }
}
