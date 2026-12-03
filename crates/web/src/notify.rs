//! The run-ended signal behind desktop notifications: one JSON poll that
//! says which runs ended since a cursor, with each notification's text and
//! link built here, so the script only gates, polls, dedupes and shows.

use axum::{
    Json,
    extract::{Query, State},
};
use sanic_store::{EndCursor, EndedRun};
use serde::{Deserialize, Serialize};

use crate::{Error, Shared, cells::plural, output, pr_href};

/// Runs reported per poll; a longer burst takes more polls, none skipped.
const PER_POLL: u32 = 10;

/// A PR title longer than this is cut, since the title is the PR author's.
const TITLE_CHARS: usize = 100;

/// The longest cursor timestamp that's accepted.
const MAX_STAMP: usize = 32;

#[derive(Debug, Deserialize)]
pub struct After {
    after: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Answer {
    /// Opaque to the page: send it back as `after`.
    cursor: Option<String>,
    runs: Vec<Notice>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct Notice {
    tag: String,
    title: String,
    body: String,
    href: String,
}

/// `<finished_at>~<id>`, or `None` for anything else.
fn parse(after: &str) -> Option<EndCursor> {
    let (stamp, id) = after.split_once('~')?;
    let stamp_ok = !stamp.is_empty()
        && stamp.len() <= MAX_STAMP
        && stamp
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'T' | 'Z' | ':' | '.' | '-'));
    if !stamp_ok || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(EndCursor {
        finished_at: stamp.into(),
        id: id.parse().ok()?,
    })
}

fn show(cursor: &EndCursor) -> String {
    format!("{}~{}", cursor.finished_at, cursor.id)
}

/// `title` for a notification: no control or bidi characters, whitespace
/// collapsed, and cut at a character boundary.
fn clean(title: &str) -> String {
    let kept: String = title
        .chars()
        .filter(|&c| !is_bidi(c) && (c.is_whitespace() || !c.is_control()))
        .collect();
    let out = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.chars().count() <= TITLE_CHARS {
        return out;
    }
    let mut cut: String = out.chars().take(TITLE_CHARS).collect();
    cut.push('…');
    cut
}

fn is_bidi(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn outcome(run: &EndedRun) -> String {
    let revision = run.kind == "regenerate";
    match (run.status.as_str(), revision) {
        ("succeeded", _) => {
            let what = if run.pending_drafts > 0 {
                format!(
                    "{} to decide on",
                    plural(run.pending_drafts, "draft", "drafts")
                )
            } else if run.no_update {
                "nothing new".to_owned()
            } else {
                "no drafts".to_owned()
            };
            format!(
                "{}: {what}",
                if revision { "Revision ready" } else { "Ready" }
            )
        }
        ("crashed", _) => "Crashed".to_owned(),
        (_, true) => "Revision failed".to_owned(),
        _ => "Failed".to_owned(),
    }
}

fn notice(run: &EndedRun) -> Notice {
    let pr = format!("{}#{}", run.key.repo, run.key.number);
    let title = run.title.as_deref().map(clean).filter(|t| !t.is_empty());
    let href = if run.status == "succeeded" {
        format!("{}?run={}", pr_href(&run.key), run.id)
    } else {
        output::href(&run.key, run.id)
    };
    Notice {
        tag: format!("sanic-review-run-{}-{}", run.id, run.finished_at),
        title: title.unwrap_or_else(|| pr.clone()),
        body: format!("{} · {pr}", outcome(run)),
        href,
    }
}

/// Runs that ended after `after`; without a usable cursor, the cursor to
/// start from and no runs, so a stale or garbled one never replays history.
pub async fn ended(
    State(app): State<Shared>,
    Query(query): Query<After>,
) -> Result<Json<Answer>, Error> {
    let after = query.after.as_deref().and_then(parse);
    let ended = app.store().ended_runs(after.as_ref(), PER_POLL)?;
    Ok(Json(Answer {
        cursor: ended.cursor.as_ref().map(show),
        runs: ended.runs.iter().map(notice).collect(),
    }))
}
