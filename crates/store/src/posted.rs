//! Which of a PR's review threads its drafts were posted as, for the
//! dashboard, which shows such a thread as its draft's, and for the brief,
//! which labels its comment as an earlier draft.

use std::collections::{HashMap, HashSet};

use sanic_core::{
    pr::{BodyState, CONVERSATION_THREAD, Comment, Thread, is_login},
    run::Side,
};

use crate::PostedDraft;

/// The first comment of `thread`, if it's an inline thread and that
/// comment wasn't deleted.
fn first(thread: &Thread) -> Option<&Comment> {
    thread
        .comments
        .first()
        .filter(|_| thread.id != CONVERSATION_THREAD && thread.first_id.is_none())
}

/// The id of the comment that started `thread`, deleted or not, if it's
/// an inline thread.
fn first_id(thread: &Thread) -> Option<&str> {
    thread
        .first_comment_id()
        .filter(|_| thread.id != CONVERSATION_THREAD)
}

/// Whether a comment's `body`, as GitHub has it, is `draft`'s text: the
/// same but for line endings, which GitHub may give as CRLF, and space at
/// either end.
#[must_use]
pub fn same_body(body: &str, draft: &str) -> bool {
    body.replace("\r\n", "\n").trim() == draft.replace("\r\n", "\n").trim()
}

/// Whether `comment` is word for word `draft`, as [`same_body`] says. A
/// body that isn't current can't say either way, so it never matches: its
/// thread is left undecided until the body lands.
#[must_use]
pub fn matches_body(comment: &Comment, draft: &str) -> bool {
    comment.body_state == BodyState::Current && same_body(&comment.body, draft)
}

/// A draft's side, as the store has it, and its first and last lines,
/// as a thread's `lines_at` says them.
#[must_use]
pub fn draft_span(side: Option<&str>, start: Option<u32>, line: u32) -> (Side, u32, u32) {
    let side = if side == Some("LEFT") {
        Side::Left
    } else {
        Side::Right
    };
    (side, start.unwrap_or(line).min(line), line)
}

/// The threads drafts of the PR were posted as.
#[derive(Debug, Default)]
pub struct Posted {
    /// The draft each thread was posted as, by thread id.
    drafts: HashMap<String, PostedDraft>,
    /// The thread each draft was posted as, its copies' too, by draft id.
    threads: HashMap<i64, String>,
    /// The runs of the drafts each thread was posted as, its copies' too,
    /// by thread id.
    runs: HashMap<String, HashSet<i64>>,
}

impl Posted {
    /// Which of `threads` each of `drafts` started: the thread whose first
    /// comment, deleted or not, is the one recorded for it, or, for a
    /// draft posted before
    /// that was recorded, the one whose first comment is `me`'s, word for
    /// word the draft, on its lines of its run's head (a body that isn't
    /// current matches none, so its thread waits undecided). A thread goes
    /// to one draft at most; a draft left without one that's word for word one
    /// with a thread, on its lines of its head, is a copy of it (a
    /// revision's, or one marked posted with it) and shares its thread.
    #[must_use]
    pub fn of(threads: &[Thread], drafts: &[PostedDraft], me: &str) -> Self {
        let mut posted = Self::default();
        for draft in drafts {
            let Some(comment) = &draft.comment else {
                continue;
            };
            if let Some(thread) = threads
                .iter()
                .find(|t| first_id(t) == Some(comment.as_str()))
            {
                posted.insert(thread, draft);
            }
        }
        let spot = |d: &PostedDraft| draft_span(d.side.as_deref(), d.start_line, d.line);
        for draft in drafts.iter().filter(|d| d.comment.is_none()) {
            let thread = threads.iter().find(|t| {
                !posted.drafts.contains_key(&t.id)
                    && t.path.as_deref() == Some(draft.path.as_str())
                    && first(t)
                        .is_some_and(|c| is_login(&c.author, me) && matches_body(c, &draft.body))
                    && t.place.lines_at(t.line, &draft.head) == Some(spot(draft))
            });
            if let Some(thread) = thread {
                posted.insert(thread, draft);
            }
        }
        for draft in drafts.iter().filter(|d| d.comment.is_none()) {
            if posted.threads.contains_key(&draft.id) {
                continue;
            }
            let copied = threads.iter().find(|t| {
                posted.drafts.get(&t.id).is_some_and(|d| {
                    (&d.head, &d.path, spot(d), &d.body)
                        == (&draft.head, &draft.path, spot(draft), &draft.body)
                })
            });
            if let Some(thread) = copied {
                posted.share(thread, draft);
            }
        }
        posted
    }

    fn insert(&mut self, thread: &Thread, draft: &PostedDraft) {
        self.drafts.insert(thread.id.clone(), draft.clone());
        self.share(thread, draft);
    }

    /// Gives `draft` `thread`, which it was posted as or is a copy of.
    fn share(&mut self, thread: &Thread, draft: &PostedDraft) {
        self.threads.insert(draft.id, thread.id.clone());
        self.runs
            .entry(thread.id.clone())
            .or_default()
            .insert(draft.run_id);
    }

    /// The draft `thread` was posted as, if one was.
    #[must_use]
    pub fn draft_of(&self, thread: &Thread) -> Option<&PostedDraft> {
        self.drafts.get(&thread.id)
    }

    /// The id of the thread draft `id` was posted as, if it was.
    #[must_use]
    pub fn thread_of(&self, id: i64) -> Option<&str> {
        self.threads.get(&id).map(String::as_str)
    }

    /// Whether a draft of `run`, or a copy in it, was posted as `thread`.
    #[must_use]
    pub fn posted_in_run(&self, run: i64, thread: &Thread) -> bool {
        self.runs
            .get(&thread.id)
            .is_some_and(|runs| runs.contains(&run))
    }
}

#[cfg(test)]
mod tests {
    use sanic_core::pr::BodyState;
    use sanic_core::pr::Placement;

    use super::*;

    #[test]
    fn bodies_match_whatever_their_line_endings_and_outer_space() {
        assert!(same_body("Why?\r\nReally.\r\n", "Why?\nReally."));
        assert!(same_body(" Why? ", "Why?"));
        assert!(!same_body("Why?\n\nReally.", "Why?\nReally."));
    }

    fn thread(id: &str, start: Option<u32>, line: u32, author: &str, body: &str) -> Thread {
        Thread {
            id: id.into(),
            path: Some("src/a.rs".into()),
            line: Some(line),
            resolved: false,
            diff_hunk: None,
            place: Placement {
                start_line: start,
                side: Some(Side::Right),
                head: Some("h2".into()),
                ..Placement::default()
            },
            comments: vec![Comment {
                id: format!("{id}-c1"),
                author: author.into(),
                body: body.into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                url: None,
                by_bot: false,
                reacted_at: None,
                published_at: None,
                reactions: vec![],
                edited_at: None,
                body_state: BodyState::Current,
            }],
            first_id: None,
            complete: false,
        }
    }

    fn posted(id: i64, start: Option<u32>, line: u32, comment: Option<&str>) -> PostedDraft {
        PostedDraft {
            id,
            run_id: 1,
            head: "h2".into(),
            path: "src/a.rs".into(),
            line,
            start_line: start,
            side: Some("RIGHT".into()),
            body: "Why?".into(),
            comment: comment.map(Into::into),
        }
    }

    #[test]
    fn a_thread_is_the_draft_that_recorded_it_or_else_yours_word_for_word() {
        let threads = [
            thread("a", None, 5, "Me", "Why?"),
            thread("b", Some(3), 5, "me", "Why?"),
            thread("c", None, 5, "bob", "Why?"),
            thread("d", None, 5, "me", "Why not?"),
        ];
        let drafts = [
            // A copy with nothing recorded comes first, and finds `a`
            // already taken by the draft that recorded it: it shares it.
            posted(1, None, 5, None),
            posted(2, None, 5, Some("a-c1")),
            posted(3, Some(3), 5, None),
        ];
        let found = Posted::of(&threads, &drafts, "me");
        let of = |i: usize| found.draft_of(&threads[i]).map(|d| d.id);
        assert_eq!([of(0), of(1), of(2), of(3)], [Some(2), Some(3), None, None]);
        assert_eq!(
            [found.thread_of(1), found.thread_of(2), found.thread_of(3)],
            [Some("a"), Some("a"), Some("b")]
        );
        // Its lines on another head aren't the draft's.
        let moved = [PostedDraft {
            head: "h1".into(),
            ..posted(4, None, 5, None)
        }];
        assert!(
            Posted::of(&threads, &moved, "me")
                .draft_of(&threads[0])
                .is_none()
        );
    }

    #[test]
    fn a_body_not_current_leaves_its_thread_undecided() {
        let mut old = thread("a", None, 5, "me", "Why?");
        old.comments[0].body_state = BodyState::Old;
        let mut missing = thread("b", None, 5, "me", "");
        missing.comments[0].body_state = BodyState::Missing;
        let threads = [old, missing];
        let found = Posted::of(&threads, &[posted(1, None, 5, None)], "me");
        assert!(found.draft_of(&threads[0]).is_none());
        assert!(found.draft_of(&threads[1]).is_none());
        assert!(!matches_body(&threads[0].comments[0], "Why?"));
        // Its recorded comment still finds it, body or not.
        let recorded = Posted::of(&threads, &[posted(2, None, 5, Some("b-c1"))], "me");
        assert_eq!(recorded.draft_of(&threads[1]).map(|d| d.id), Some(2));
    }

    #[test]
    fn a_thread_whose_first_comment_was_deleted_is_still_its_drafts() {
        // The draft's comment was deleted; Bob's reply stands in first.
        let mut started = thread("a", None, 5, "bob", "Because.");
        started.comments[0].id = "a-c2".into();
        started.first_id = Some("a-c1".into());
        let threads = [started];
        let recorded = [posted(1, None, 5, Some("a-c1"))];
        let found = Posted::of(&threads, &recorded, "me");
        assert_eq!(found.draft_of(&threads[0]).map(|d| d.id), Some(1));
        // Nothing recorded: the reply isn't taken for the draft's text,
        // whoever wrote it.
        let mut mine = threads.clone();
        mine[0].comments[0].author = "me".into();
        mine[0].comments[0].body = "Why?".into();
        let unrecorded = [posted(2, None, 5, None)];
        assert!(
            Posted::of(&mine, &unrecorded, "me")
                .draft_of(&mine[0])
                .is_none()
        );
    }
}
