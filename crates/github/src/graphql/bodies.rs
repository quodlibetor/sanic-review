//! Comment bodies and thread hunks by node id, for what a PR summary
//! leaves out. Each id is answered alone: one GitHub won't serve fails by
//! itself, and the rest of the answer stands.

use color_eyre::eyre::eyre;
use sanic_core::pr::{BodyFetch, HunkFetch};
use serde::Deserialize;
use serde_json::json;

use super::{GqlError, MAX_NODES, Response, messages};
use crate::client::{ApiError, Client};

/// Comments' bodies, as of their last edit (`bodies`), and review
/// threads' hunks, asked of one of each thread's comments (`hunks`).
pub(super) const COMMENT_BODIES_QUERY: &str = r"
query($ids: [ID!]!, $starts: [ID!]!) {
  bodies: nodes(ids: $ids) { id ... on Comment { body lastEditedAt } }
  hunks: nodes(ids: $starts) { id ... on PullRequestReviewComment { diffHunk } }
}";

/// The most ids [`Client::comment_bodies`] takes in each list.
pub const MAX_BODIES: usize = MAX_NODES;

/// What GitHub answered for each id [`Client::comment_bodies`] asked, in
/// the order asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentBodies {
    pub bodies: Vec<(String, BodyFetch)>,
    pub hunks: Vec<(String, HunkFetch)>,
    /// GitHub's message for an error that named no id, which fails the
    /// whole request. No id is answered then, so none is charged a try
    /// for what may be another id's fault or a passing error: the next
    /// request for them should carry half as many. A request for a single
    /// id answers it failed with this message, which does count.
    pub failed_whole: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawBody {
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    last_edited_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHunk {
    #[serde(default)]
    diff_hunk: Option<String>,
}

#[derive(Deserialize)]
struct Data {
    #[serde(default)]
    bodies: Vec<Option<RawBody>>,
    #[serde(default)]
    hunks: Vec<Option<RawHunk>>,
}

/// Whether an error's path names `bodies` (true) or `hunks`, and the
/// index, if it names an entry of a list that long.
fn at(error: &GqlError, (bodies, hunks): (usize, usize)) -> Option<(bool, usize)> {
    let [list, index, ..] = error.path.as_slice() else {
        return None;
    };
    let index = usize::try_from(index.as_u64()?).ok()?;
    match list.as_str()? {
        "bodies" if index < bodies => Some((true, index)),
        "hunks" if index < hunks => Some((false, index)),
        _ => None,
    }
}

/// Not found, or GitHub's message, for the errors on one id.
enum IdError {
    NotFound,
    Failed(String),
}

fn id_error(errors: &[&GqlError]) -> Option<IdError> {
    if errors.is_empty() {
        return None;
    }
    if errors
        .iter()
        .all(|e| e.kind.as_deref() == Some("NOT_FOUND"))
    {
        return Some(IdError::NotFound);
    }
    Some(IdError::Failed(messages(errors)))
}

impl Client {
    /// The bodies of comments `ids` and the hunks of the threads of
    /// comments `starts`, at most [`MAX_BODIES`] of each, in one request,
    /// from any number of PRs. Each id is answered by itself, by its
    /// error's path: a body or hunk, not found, or failed with GitHub's
    /// message. An error naming no id fails the request (see
    /// [`CommentBodies::failed_whole`]).
    ///
    /// # Errors
    ///
    /// More than [`MAX_BODIES`] in either list, or a request that fails,
    /// a rate limit included, which answers no id.
    pub async fn comment_bodies(
        &self,
        ids: &[String],
        starts: &[String],
    ) -> Result<CommentBodies, ApiError> {
        if ids.len() > MAX_BODIES || starts.len() > MAX_BODIES {
            return Err(eyre!(
                "{} bodies and {} hunks asked for at once; at most {MAX_BODIES} of each are read in a request",
                ids.len(),
                starts.len()
            )
            .into());
        }
        if ids.is_empty() && starts.is_empty() {
            return Ok(CommentBodies {
                bodies: Vec::new(),
                hunks: Vec::new(),
                failed_whole: None,
            });
        }
        let what = format!("{} comment bodies and {} hunks", ids.len(), starts.len());
        let resp: Response<Data> = self
            .graphql_raw(
                COMMENT_BODIES_QUERY,
                json!({ "ids": ids, "starts": starts }),
                &what,
            )
            .await?;
        Ok(answer(ids, starts, resp))
    }
}

/// Each id's answer out of `resp`.
fn answer(ids: &[String], starts: &[String], resp: Response<Data>) -> CommentBodies {
    let Response { data, errors } = resp;
    let sizes = (ids.len(), starts.len());
    let stray: Vec<&GqlError> = errors.iter().filter(|e| at(e, sizes).is_none()).collect();
    if !stray.is_empty() || (data.is_none() && errors.is_empty()) {
        let message = if stray.is_empty() {
            "GitHub returned no data".to_owned()
        } else {
            messages(&stray)
        };
        let alone = ids.len() + starts.len() == 1;
        return CommentBodies {
            bodies: ids
                .iter()
                .filter(|_| alone)
                .map(|id| (id.clone(), BodyFetch::Failed(message.clone())))
                .collect(),
            hunks: starts
                .iter()
                .filter(|_| alone)
                .map(|id| (id.clone(), HunkFetch::Failed(message.clone())))
                .collect(),
            failed_whole: Some(message),
        };
    }
    let errors_at = |bodies: bool, index: usize| -> Option<IdError> {
        let on: Vec<&GqlError> = errors
            .iter()
            .filter(|e| at(e, sizes) == Some((bodies, index)))
            .collect();
        id_error(&on)
    };
    let Data {
        bodies: mut raw_bodies,
        hunks: mut raw_hunks,
    } = data.unwrap_or(Data {
        bodies: Vec::new(),
        hunks: Vec::new(),
    });
    raw_bodies.resize_with(ids.len(), || None);
    raw_hunks.resize_with(starts.len(), || None);
    let bodies = ids
        .iter()
        .zip(raw_bodies)
        .enumerate()
        .map(|(i, (id, raw))| {
            let fetch = match (errors_at(true, i), raw) {
                (Some(IdError::NotFound), _) => BodyFetch::NotFound,
                (Some(IdError::Failed(message)), _) => BodyFetch::Failed(message),
                (
                    None,
                    Some(RawBody {
                        body: Some(body),
                        last_edited_at,
                    }),
                ) => BodyFetch::Body {
                    body,
                    edited_at: last_edited_at,
                },
                (None, Some(_)) => BodyFetch::Failed("not a comment".into()),
                (None, None) => BodyFetch::Failed("GitHub left it out of its answer".into()),
            };
            (id.clone(), fetch)
        })
        .collect();
    let hunks = starts
        .iter()
        .zip(raw_hunks)
        .enumerate()
        .map(|(i, (id, raw))| {
            let fetch = match (errors_at(false, i), raw) {
                (Some(IdError::NotFound), _) => HunkFetch::NotFound,
                (Some(IdError::Failed(message)), _) => HunkFetch::Failed(message),
                // `diffHunk` is non-null on a review comment, so a node
                // without one is some other kind.
                (
                    None,
                    Some(RawHunk {
                        diff_hunk: Some(hunk),
                    }),
                ) => HunkFetch::Hunk(hunk),
                (None, Some(_)) => HunkFetch::Failed("not a review comment".into()),
                (None, None) => HunkFetch::Failed("GitHub left it out of its answer".into()),
            };
            (id.clone(), fetch)
        })
        .collect();
    CommentBodies {
        bodies,
        hunks,
        failed_whole: None,
    }
}
