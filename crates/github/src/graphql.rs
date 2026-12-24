//! GraphQL queries: the viewer, PR search, and full PR snapshots.

use color_eyre::eyre::{WrapErr, eyre};
use sanic_core::{
    clock::{parse_rfc3339, rfc3339},
    pr::{
        BodyState, CONVERSATION_THREAD, Comment, InProgressComment, InProgressReview, Placement,
        PrKey, PrSnapshot, Reaction, RequestEvent, RequestedReviewer, Review, ReviewState, TeamRef,
        Thread, is_login,
    },
    repo::{RepoName, Visibility},
    run::Side,
    stack::{GitHubStack, StackMember, StackPlace},
    state::{others_spoke_after, reactions_wanted},
};
use std::{collections::HashMap, num::NonZeroUsize};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;

use crate::{
    client::{ApiError, Client, Halt, next_link},
    review,
};

mod bodies;
mod checks;

pub use bodies::{CommentBodies, MAX_BODIES};

/// What a PR's summary asks for: everything polling reads of it but its
/// comments' bodies and hunks and its comments' reactions, which are most
/// of a PR's size and the slowest to answer. Connections fetch the newest
/// items (`last:`), since new comments are what triggers care about. A
/// comment's `lastEditedAt` says whether the body stored is its latest;
/// the bodies and hunks come from `COMMENT_BODIES_QUERY`, and the
/// reactions that count from `REACTIONS_QUERY` (see
/// [`Client::summaries`]). Which of the checks are required comes from
/// `REQUIRED_CHECKS_QUERY`, since GitHub takes the PR's number to say so.
macro_rules! summary_fragment {
    () => {
        r"
fragment summary on PullRequest {
  number title body url isDraft state headRefOid baseRefOid updatedAt
  headRefName baseRefName
  stackEntry { position stack { number entries(first: 20) { totalCount nodes { position pullRequest { number } } } } }
  reviewDecision mergeStateStatus
  commits(last: 1) { totalCount nodes { commit { committedDate statusCheckRollup { state } } } }
  # A force push can put an older commit at the head, so the last push
  # is the later of the head's date and this.
  forcePushes: timelineItems(last: 1, itemTypes: [HEAD_REF_FORCE_PUSHED_EVENT]) {
    nodes { ... on HeadRefForcePushedEvent { createdAt } }
  }
  author { login }
  reviewRequests(first: 100) {
    nodes {
      requestedReviewer {
        __typename
        ... on User { login }
        ... on Team { slug organization { login } }
      }
    }
  }
  # GitHub drops a request your review satisfied without an event, so
  # a request that has no removal after it was cleared by a review.
  requestEvents: timelineItems(
    last: 50
    itemTypes: [REVIEW_REQUESTED_EVENT, REVIEW_REQUEST_REMOVED_EVENT]
  ) {
    pageInfo { hasPreviousPage }
    nodes {
      __typename
      ... on ReviewRequestedEvent { createdAt requestedReviewer { ...requestee } }
      ... on ReviewRequestRemovedEvent { createdAt requestedReviewer { ...requestee } }
    }
  }
  reviews(last: 100) {
    pageInfo { hasPreviousPage }
    nodes { id author { __typename login } state body submittedAt commit { oid } }
  }
  # Only your own pending review is visible to you.
  pending: reviews(states: [PENDING], first: 1) {
    nodes {
      id author { login }
      comments(last: 100) {
        pageInfo { hasPreviousPage }
        nodes { id path line startLine originalLine originalStartLine outdated body }
      }
    }
  }
  comments(last: 100) {
    pageInfo { hasPreviousPage }
    nodes { ...meta }
  }
  reviewThreads(last: 100) {
    pageInfo { hasPreviousPage }
    nodes {
      id path line startLine diffSide isResolved isOutdated originalLine originalStartLine
      comments(last: 100) {
        pageInfo { hasPreviousPage }
        nodes { ...meta ... on PullRequestReviewComment { originalCommit { oid } } }
      }
    }
  }
}

# Your reaction answers a comment. `reactionGroups` says whether for free;
# the reactions themselves say when, but on every comment they'd double
# the query's rate-limit cost. The few comments whose reactions matter get
# theirs afterwards, with `REACTIONS_QUERY`.
# Neither kind of comment is `UniformResourceLocatable`, so each is asked
# for its `url` by name.
fragment requestee on RequestedReviewer {
  __typename
  ... on User { login }
  ... on Team { slug organization { login } }
}

fragment meta on Comment {
  id author { __typename login } createdAt publishedAt lastEditedAt
  ... on IssueComment { url }
  ... on PullRequestReviewComment { url }
  ... on Reactable { reactionGroups { viewerHasReacted } }
}"
    };
}

/// [`summary_batch_query`] for one PR, as the schema check reads it.
#[cfg(test)]
const SUMMARY_QUERY: &str = concat!(
    r"
query($o0: String!, $n0: String!, $k0: Int!) {
  p0: repository(owner: $o0, name: $n0) { pullRequest(number: $k0) { ...summary } }
}
",
    summary_fragment!()
);

/// The most PRs one summary request reads. A summary's connections are
/// what GitHub counts against its node limit and rate-limit cost, and a
/// batch costs about what its PRs would one at a time, so neither binds
/// here; GitHub's timeout on a single request does, since each PR adds
/// its comments and threads to the time it takes. A batch GitHub can't
/// answer is read again one PR at a time (see `sanic_cli::poll`).
pub const MAX_SUMMARIES: usize = 10;

/// A document reading the summaries of `count` PRs, as
/// [`brief_batch_query`] reads their briefs.
pub(crate) fn summary_batch_query(count: usize) -> String {
    batch_query(count, "summary", summary_fragment!())
}

/// A repository as GitHub answered for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenRepo {
    /// Its name now: GitHub answers for one that was renamed or transferred
    /// under its old name too.
    pub repo: RepoName,
    pub visibility: Visibility,
}

impl SeenRepo {
    /// From GitHub's `nameWithOwner` and `visibility`; `None` for a name that
    /// isn't one.
    fn parse(name: &str, visibility: &str) -> Option<Self> {
        Some(Self {
            repo: RepoName::parse_strict(name)?,
            // Only the one value means anyone can read it.
            visibility: if visibility == "PUBLIC" {
                Visibility::Public
            } else {
                Visibility::Private
            },
        })
    }
}

/// An owner's public repositories, those pushed to last first.
const PUBLIC_REPOS_QUERY: &str = r"
query($owner: String!) {
  repositoryOwner(login: $owner) {
    repositories(first: 100, privacy: PUBLIC, isArchived: false, ownerAffiliations: OWNER,
                 orderBy: { field: PUSHED_AT, direction: DESC }) {
      nodes { nameWithOwner visibility }
      pageInfo { hasNextPage }
    }
  }
}
";

/// [`Client::public_repos`]' answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PublicRepos {
    pub repos: Vec<RepoName>,
    /// Whether there are more, pushed to less lately.
    pub more: bool,
}

/// [`visibility_batch_query`] for one repository, as the schema check reads
/// it.
#[cfg(test)]
const REPO_VISIBILITY_QUERY: &str = r"
query($o0: String!, $n0: String!) {
  p0: repository(owner: $o0, name: $n0) { nameWithOwner visibility }
}
";

/// The most repositories one visibility request reads: scalars only, so
/// only the size of the document bounds it.
pub const MAX_VISIBILITIES: usize = 50;

/// A document reading the name and visibility of `count` repositories, aliased and
/// named by index as [`brief_batch_query`]'s are.
pub(crate) fn visibility_batch_query(count: usize) -> String {
    let variables = (0..count)
        .map(|i| format!("$o{i}: String!, $n{i}: String!"))
        .collect::<Vec<_>>()
        .join(", ");
    let reads = (0..count)
        .map(|i| {
            format!(
                "  p{i}: repository(owner: $o{i}, name: $n{i}) {{ nameWithOwner visibility }}\n"
            )
        })
        .collect::<Vec<_>>()
        .concat();
    format!("\nquery({variables}) {{\n{reads}}}\n")
}

/// An open PR's head, for a checkout beside a review. Nothing about the
/// repository the head came from, which may be a private fork: the PR's own
/// repository has the commit.
const PR_HEAD_QUERY: &str = r"
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    nameWithOwner visibility
    defaultBranchRef { target { oid } }
    pullRequest(number: $number) {
      state title author { login } baseRefName headRefOid baseRefOid
    }
  }
}
";

/// A PR as GitHub answered for its head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenPull {
    /// The repository it's in, as it is now.
    pub repo: SeenRepo,
    /// The commit that repository's default branch is on.
    pub trunk_sha: Option<String>,
    pub state: PullState,
    pub title: String,
    /// `None` for a deleted account.
    pub author: Option<String>,
    /// The branch it's to be merged into.
    pub base_branch: String,
    pub head_sha: String,
    pub base_sha: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullState {
    Open,
    Closed,
    Merged,
}

const VIEWER_QUERY: &str = "query { viewer { login } }";

/// What a PR's brief asks for: every scalar and the reviews and review
/// requests a preview reads. No comments, threads, request events, pending
/// review, checks or reactions, which is where a snapshot's cost is.
macro_rules! brief_fragment {
    () => {
        r"
fragment brief on PullRequest {
  number title body url isDraft state headRefOid baseRefOid updatedAt
  headRefName baseRefName
  author { login }
  stackEntry { position stack { number entries(first: 20) { totalCount nodes { position pullRequest { number } } } } }
  reviewRequests(first: 100) {
    nodes {
      requestedReviewer {
        __typename
        ... on User { login }
        ... on Team { slug organization { login } }
      }
    }
  }
  reviews(last: 100) {
    pageInfo { hasPreviousPage }
    nodes { id author { __typename login } state body submittedAt commit { oid } }
  }
}"
    };
}

/// [`brief_batch_query`] for one PR, as the schema check reads it.
#[cfg(test)]
const PR_BRIEF_QUERY: &str = concat!(
    r"
query($o0: String!, $n0: String!, $k0: Int!) {
  p0: repository(owner: $o0, name: $n0) { pullRequest(number: $k0) { ...brief } }
}
",
    brief_fragment!()
);

/// The most PRs one brief request reads. Scalars cost no rate-limit
/// points, so this is bounded by the size of the document and of GitHub's
/// answer, not by cost.
pub const MAX_BRIEFS: usize = 25;

/// A document reading the briefs of `count` PRs: `p{i}` is the `i`th, whose
/// owner, name and number are the variables `$o{i}`, `$n{i}` and `$k{i}`.
/// Only indexes reach the text, never anything pasted.
pub(crate) fn brief_batch_query(count: usize) -> String {
    batch_query(count, "brief", brief_fragment!())
}

/// A document reading `count` PRs, each through the fragment `name`
/// defined in `fragments`, aliased and named by index as
/// [`brief_batch_query`] says.
fn batch_query(count: usize, name: &str, fragments: &str) -> String {
    let variables = (0..count)
        .map(|i| format!("$o{i}: String!, $n{i}: String!, $k{i}: Int!"))
        .collect::<Vec<_>>()
        .join(", ");
    let reads = (0..count)
        .map(|i| {
            format!(
                "  p{i}: repository(owner: $o{i}, name: $n{i}) {{ pullRequest(number: $k{i}) {{ ...{name} }} }}\n"
            )
        })
        .collect::<Vec<_>>()
        .concat();
    format!("\nquery({variables}) {{\n{reads}}}\n{fragments}")
}

/// Every GraphQL document sent, for the schema check in the tests. A new
/// query goes here too.
#[cfg(test)]
pub(crate) const QUERIES: &[(&str, &str)] = &[
    ("COUNT_QUERY", COUNT_QUERY),
    ("REPO_COUNT_QUERY", REPO_COUNT_QUERY),
    ("REPO_VISIBILITY_QUERY", REPO_VISIBILITY_QUERY),
    ("PUBLIC_REPOS_QUERY", PUBLIC_REPOS_QUERY),
    ("PR_HEAD_QUERY", PR_HEAD_QUERY),
    ("PR_BRIEF_QUERY", PR_BRIEF_QUERY),
    ("SUMMARY_QUERY", SUMMARY_QUERY),
    ("REACTIONS_QUERY", REACTIONS_QUERY),
    ("REQUIRED_CHECKS_QUERY", checks::REQUIRED_CHECKS_QUERY),
    ("COMMENT_BODIES_QUERY", bodies::COMMENT_BODIES_QUERY),
    ("SEARCH_QUERY", SEARCH_QUERY),
    ("VIEWER_QUERY", VIEWER_QUERY),
    ("REPLY_MUTATION", review::REPLY_MUTATION),
    ("SUBMIT_REVIEW_MUTATION", review::SUBMIT_REVIEW_MUTATION),
    ("DELETE_REVIEW_MUTATION", review::DELETE_REVIEW_MUTATION),
    ("REVIEW_STATE_QUERY", review::REVIEW_STATE_QUERY),
    ("MY_REVIEWS_QUERY", review::MY_REVIEWS_QUERY),
    ("REACTION_MUTATION", review::REACTION_MUTATION),
    ("THUMBS_UP_QUERY", review::THUMBS_UP_QUERY),
    ("REVIEW_COMMENTS_QUERY", review::REVIEW_COMMENTS_QUERY),
];

const SEARCH_QUERY: &str = r"
query($q: String!, $after: String) {
  search(query: $q, type: ISSUE, first: 50, after: $after) {
    issueCount
    pageInfo { hasNextPage endCursor }
    nodes { ... on PullRequest { number repository { nameWithOwner } } }
  }
}";

/// Comments' reactions, by node id: the PR author's reaction to your
/// comment answers it.
const REACTIONS_QUERY: &str = r"
query($ids: [ID!]!) {
  nodes(ids: $ids) {
    id
    ... on Reactable { reactions(last: 20) { nodes { createdAt user { login } } } }
  }
}";

/// The most ids `nodes(ids:)` takes at once.
const MAX_NODES: usize = 100;

/// Only how many match: the search's first page carries the count.
const COUNT_QUERY: &str = r"
query($q: String!) {
  search(query: $q, type: ISSUE, first: 1) { issueCount }
}";

/// How many repositories match: `repositoryCount`, as `COUNT_QUERY` has
/// `issueCount`.
const REPO_COUNT_QUERY: &str = r"
query($q: String!) {
  search(query: $q, type: REPOSITORY, first: 1) { repositoryCount }
}";

/// How [`Client::pull_request`] found a PR.
#[derive(Debug, Clone, PartialEq)]
pub enum PrFetch {
    /// Open: files (when asked for) and reactions included.
    Open(Box<PrSnapshot>),
    /// Merged or closed. The snapshot has no files or reactions.
    Closed {
        merged: bool,
        snapshot: Box<PrSnapshot>,
    },
    /// The repository or PR doesn't exist, or your token can't see it.
    NotVisible,
}

/// A PR [`Client::summaries`] is asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrAsk {
    pub key: PrKey,
    /// Whether to read the paths it changes too.
    pub with_files: bool,
}

/// The comments whose reactions a summary of `snapshot` fetches after it,
/// having none inline: those [`reactions_wanted`] names, the
/// conversation's included, and each conversation comment you reacted to
/// that someone else answered after, whose `reacted_at` is then the time
/// of your reaction rather than the comment's. Elsewhere the comment's
/// time, which the summary gives, says the same: see
/// [`others_spoke_after`].
#[must_use]
pub fn summary_reactions(snapshot: &PrSnapshot, me: &str) -> Vec<String> {
    let author = (!snapshot.is_authored_by(me)).then_some(snapshot.author.as_str());
    let mut wanted: Vec<String> = reactions_wanted(&snapshot.threads, me, author)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let conversation = conversation(snapshot);
    for c in &conversation {
        if c.reacted_at.is_some()
            && others_spoke_after(conversation.iter().copied(), me, c.published())
            && !wanted.contains(&c.id)
        {
            wanted.push(c.id.clone());
        }
    }
    wanted
}

/// The comments of `snapshot`'s conversation.
fn conversation(snapshot: &PrSnapshot) -> Vec<&Comment> {
    snapshot
        .threads
        .iter()
        .filter(|t| t.id == CONVERSATION_THREAD)
        .flat_map(|t| &t.comments)
        .collect()
}

/// What [`Client::search_prs_pages`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Searched {
    pub keys: Vec<PrKey>,
    /// Whether that's every PR the search matches: GitHub returns at most
    /// a thousand, and a page limit can stop it sooner.
    pub complete: bool,
}

#[derive(Serialize)]
struct Request<'a, V> {
    query: &'a str,
    variables: V,
}

#[derive(Deserialize)]
struct Response<T> {
    data: Option<T>,
    #[serde(default)]
    errors: Vec<GqlError>,
}

#[derive(Deserialize)]
struct GqlError {
    message: String,
    #[serde(rename = "type")]
    kind: Option<String>,
    /// Where in the response the error is: field names and list indexes.
    #[serde(default)]
    path: Vec<serde_json::Value>,
}

impl GqlError {
    /// Whether the error is on the field `name`, or beneath it.
    fn is_under(&self, name: &str) -> bool {
        self.path
            .iter()
            .any(|segment| segment.as_str() == Some(name))
    }
}

impl Client {
    async fn graphql_raw<V: Serialize, T: DeserializeOwned>(
        &self,
        query: &str,
        variables: V,
        what: &str,
    ) -> Result<Response<T>, ApiError> {
        let req = self
            .post(&self.url("/graphql"))
            .json(&Request { query, variables });
        self.graphql_sent(req, what).await
    }

    async fn graphql_sent<T: DeserializeOwned>(
        &self,
        req: reqwest::RequestBuilder,
        what: &str,
    ) -> Result<Response<T>, ApiError> {
        let resp: Response<T> = self
            .send(req, what)
            .await?
            .json()
            .await
            .wrap_err_with(|| format!("decoding {what}"))?;
        if resp
            .errors
            .iter()
            .any(|e| e.kind.as_deref() == Some("RATE_LIMITED"))
        {
            return Err(ApiError::RateLimited {
                retry_after: std::time::Duration::from_mins(1),
            });
        }
        Ok(resp)
    }

    pub(crate) async fn graphql<V: Serialize, T: DeserializeOwned>(
        &self,
        query: &str,
        variables: V,
        what: &str,
    ) -> Result<T, ApiError> {
        let resp = self.graphql_raw(query, variables, what).await?;
        if !resp.errors.is_empty() {
            return Err(eyre!("GraphQL errors for {what}: {}", messages(&resp.errors)).into());
        }
        resp.data
            .ok_or_else(|| eyre!("GraphQL returned no data for {what}").into())
    }

    /// Sends `mutation`, a write, once, giving up after
    /// [`review::POST_TIMEOUT`]. Any GraphQL error is a failure.
    pub(crate) async fn mutate<V: Serialize, T: DeserializeOwned>(
        &self,
        mutation: &str,
        variables: V,
        what: &str,
    ) -> Result<T, ApiError> {
        self.graphql_within(mutation, variables, what, review::POST_TIMEOUT)
            .await
    }

    /// [`Client::graphql`], giving up after `timeout`.
    pub(crate) async fn graphql_within<V: Serialize, T: DeserializeOwned>(
        &self,
        query: &str,
        variables: V,
        what: &str,
        timeout: std::time::Duration,
    ) -> Result<T, ApiError> {
        let req = self
            .post(&self.url("/graphql"))
            .json(&Request { query, variables })
            .timeout(timeout);
        let resp: Response<T> = self.graphql_sent(req, what).await?;
        if !resp.errors.is_empty() {
            return Err(eyre!("GraphQL errors for {what}: {}", messages(&resp.errors)).into());
        }
        resp.data
            .ok_or_else(|| eyre!("GraphQL returned no data for {what}").into())
    }

    /// `query`'s data, or `None` when GitHub says what it names doesn't
    /// exist.
    pub(crate) async fn graphql_or_missing<V: Serialize, T: DeserializeOwned>(
        &self,
        query: &str,
        variables: V,
        what: &str,
    ) -> Result<Option<T>, ApiError> {
        let resp: Response<T> = self.graphql_raw(query, variables, what).await?;
        let missing = resp
            .errors
            .iter()
            .all(|e| e.kind.as_deref() == Some("NOT_FOUND"));
        if !resp.errors.is_empty() && !missing {
            return Err(eyre!("GraphQL errors for {what}: {}", messages(&resp.errors)).into());
        }
        Ok(if resp.errors.is_empty() {
            resp.data
        } else {
            None
        })
    }

    /// The authenticated user's login.
    pub async fn viewer_login(&self) -> Result<String, ApiError> {
        #[derive(Deserialize)]
        struct Data {
            viewer: Login,
        }
        let data: Data = self.graphql(VIEWER_QUERY, json!({}), "viewer").await?;
        Ok(data.viewer.login)
    }

    /// Open PRs matching a GitHub search, e.g. `review-requested:@me`. The
    /// `is:open is:pr` qualifiers are added here.
    pub async fn search_prs(&self, qualifiers: &str) -> Result<Vec<PrKey>, ApiError> {
        Ok(self.search_prs_pages(qualifiers, None).await?.keys)
    }

    /// [`Client::search_prs`], reading at most `pages` pages of results
    /// when that's set.
    pub async fn search_prs_pages(
        &self,
        qualifiers: &str,
        pages: Option<NonZeroUsize>,
    ) -> Result<Searched, ApiError> {
        #[derive(Deserialize)]
        struct Data {
            search: Search,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Search {
            issue_count: usize,
            page_info: PageInfo,
            nodes: Vec<SearchNode>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PageInfo {
            has_next_page: bool,
            end_cursor: Option<String>,
        }
        // Non-PR results come back as empty objects.
        #[derive(Deserialize)]
        struct SearchNode {
            number: Option<u32>,
            repository: Option<SearchRepo>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SearchRepo {
            name_with_owner: String,
        }

        let q = format!("is:open is:pr {qualifiers}");
        let mut keys = Vec::new();
        let mut after: Option<String> = None;
        let mut matched = 0;
        for page in 1.. {
            let data: Data = self
                .graphql(
                    SEARCH_QUERY,
                    json!({ "q": q, "after": after }),
                    &format!("search `{q}`"),
                )
                .await?;
            matched = data.search.issue_count;
            for node in data.search.nodes {
                if let (Some(number), Some(repo)) = (node.number, node.repository) {
                    keys.push(PrKey {
                        repo: RepoName::parse(&repo.name_with_owner)?,
                        number,
                    });
                }
            }
            match data.search.page_info {
                PageInfo {
                    has_next_page: true,
                    end_cursor: Some(cursor),
                } if pages.is_none_or(|pages| page < pages.get()) => after = Some(cursor),
                _ => break,
            }
        }
        // GitHub returns at most a thousand results of a search, and pages
        // may stop it sooner.
        let complete = keys.len() >= matched;
        Ok(Searched { keys, complete })
    }

    /// How many open PRs match a GitHub search, fetching none of them. The
    /// `is:open is:pr` qualifiers are added here, as for
    /// [`Client::search_prs`].
    pub async fn count_prs(&self, qualifiers: &str) -> Result<u32, ApiError> {
        #[derive(Deserialize)]
        struct Data {
            search: Count,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Count {
            issue_count: u32,
        }
        let q = format!("is:open is:pr {qualifiers}");
        let data: Data = self
            .graphql(COUNT_QUERY, json!({ "q": q }), &format!("count `{q}`"))
            .await?;
        Ok(data.search.issue_count)
    }

    /// How many repositories match a GitHub repository search, fetching
    /// none of them. Forks are left out unless `fork:true` is given, and
    /// archived ones are in unless `archived:false` is.
    pub async fn count_repos(&self, qualifiers: &str) -> Result<u32, ApiError> {
        #[derive(Deserialize)]
        struct Data {
            search: Count,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Count {
            repository_count: u32,
        }
        let data: Data = self
            .graphql(
                REPO_COUNT_QUERY,
                json!({ "q": qualifiers }),
                &format!("count repos `{qualifiers}`"),
            )
            .await?;
        Ok(data.search.repository_count)
    }

    /// What each of `repos` (at most [`MAX_VISIBILITIES`]) is called now and
    /// who can read it, in one request, in order. `None` for one that doesn't
    /// exist or that the token can't see.
    ///
    /// # Errors
    ///
    /// More than [`MAX_VISIBILITIES`] repositories, a request that fails, or
    /// an error that names none of them or isn't about access.
    pub async fn repo_visibilities(
        &self,
        repos: &[RepoName],
    ) -> Result<Vec<Option<SeenRepo>>, ApiError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repository {
            name_with_owner: String,
            visibility: String,
        }

        if repos.len() > MAX_VISIBILITIES {
            return Err(eyre!(
                "{} repositories asked for at once; at most {MAX_VISIBILITIES} are read in a \
                 request",
                repos.len()
            )
            .into());
        }
        if repos.is_empty() {
            return Ok(Vec::new());
        }
        let mut variables = serde_json::Map::new();
        for (i, repo) in repos.iter().enumerate() {
            variables.insert(format!("o{i}"), json!(repo.owner));
            variables.insert(format!("n{i}"), json!(repo.name));
        }
        let what = format!("{} repositories' visibility", repos.len());
        let query = visibility_batch_query(repos.len());
        let Response { data, errors }: Response<HashMap<String, Option<Repository>>> =
            self.graphql_raw(&query, variables, &what).await?;
        let named = |error: &GqlError| {
            let alias = error.path.first().and_then(|alias| alias.as_str())?;
            (0..repos.len()).find(|i| alias == format!("p{i}"))
        };
        // Only these say the token may not see the repository. Any other
        // error on one, such as a timeout, is no answer about it.
        let unseen = |e: &GqlError| matches!(e.kind.as_deref(), Some("NOT_FOUND" | "FORBIDDEN"));
        if let Some(stray) = errors.iter().find(|e| named(e).is_none() || !unseen(e)) {
            return Err(eyre!("GraphQL errors for {what}: {}", messages(&[stray])).into());
        }
        let mut data = data.ok_or_else(|| eyre!("GraphQL returned no data for {what}"))?;
        Ok((0..repos.len())
            .map(|i| {
                let found = data.remove(&format!("p{i}")).flatten()?;
                if errors.iter().any(|e| named(e) == Some(i)) {
                    return None;
                }
                SeenRepo::parse(&found.name_with_owner, &found.visibility)
            })
            .collect())
    }

    /// The public repositories of the org or user `owner`, none for one that
    /// doesn't exist.
    ///
    /// # Errors
    ///
    /// A request that fails, or an error that isn't about access.
    pub async fn public_repos(&self, owner: &str) -> Result<PublicRepos, ApiError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Data {
            repository_owner: Option<Owner>,
        }
        #[derive(Deserialize)]
        struct Owner {
            repositories: Repositories,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repositories {
            nodes: Vec<Option<Repository>>,
            page_info: More,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repository {
            name_with_owner: String,
            visibility: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct More {
            has_next_page: bool,
        }

        let what = "an owner's public repositories";
        let variables = json!({ "owner": owner });
        let Response { data, errors }: Response<Data> = self
            .graphql_raw(PUBLIC_REPOS_QUERY, variables, what)
            .await?;
        let unseen = |e: &GqlError| matches!(e.kind.as_deref(), Some("NOT_FOUND" | "FORBIDDEN"));
        if let Some(stray) = errors.iter().find(|e| !unseen(e)) {
            return Err(eyre!("GraphQL errors for {what}: {}", messages(&[stray])).into());
        }
        let Some(owner) = data.and_then(|data| data.repository_owner) else {
            return Ok(PublicRepos::default());
        };
        let found = owner.repositories;
        let seen = |repo: Repository| SeenRepo::parse(&repo.name_with_owner, &repo.visibility);
        Ok(PublicRepos {
            repos: found
                .nodes
                .into_iter()
                .flatten()
                .filter_map(seen)
                .filter(|seen| seen.visibility == Visibility::Public)
                .map(|seen| seen.repo)
                .collect(),
            more: found.page_info.has_next_page,
        })
    }

    /// Where `key`'s head is now, and what its repository is called and who
    /// can read it. `None` for a PR or repository that doesn't exist or that
    /// the token can't see.
    ///
    /// # Errors
    ///
    /// A request that fails, or an error that isn't about access.
    pub async fn pull_head(&self, key: &PrKey) -> Result<Option<SeenPull>, ApiError> {
        #[derive(Deserialize)]
        struct Data {
            repository: Option<Repository>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repository {
            name_with_owner: String,
            visibility: String,
            default_branch_ref: Option<Branch>,
            pull_request: Option<Pull>,
        }
        #[derive(Deserialize)]
        struct Branch {
            target: Option<Commit>,
        }
        #[derive(Deserialize)]
        struct Commit {
            oid: String,
        }
        #[derive(Deserialize)]
        struct Author {
            login: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Pull {
            state: String,
            title: String,
            author: Option<Author>,
            base_ref_name: String,
            head_ref_oid: String,
            base_ref_oid: String,
        }

        let what = format!("the head of {}", key.url());
        let mut variables = serde_json::Map::new();
        variables.insert("owner".into(), json!(key.repo.owner));
        variables.insert("name".into(), json!(key.repo.name));
        variables.insert("number".into(), json!(key.number));
        let Response { data, errors }: Response<Data> =
            self.graphql_raw(PR_HEAD_QUERY, variables, &what).await?;
        let unseen = |e: &GqlError| matches!(e.kind.as_deref(), Some("NOT_FOUND" | "FORBIDDEN"));
        if let Some(stray) = errors.iter().find(|e| !unseen(e)) {
            return Err(eyre!("GraphQL errors for {what}: {}", messages(&[stray])).into());
        }
        if !errors.is_empty() {
            return Ok(None);
        }
        let data = data.ok_or_else(|| eyre!("GraphQL returned no data for {what}"))?;
        let Some(found) = data.repository else {
            return Ok(None);
        };
        let repo = SeenRepo::parse(&found.name_with_owner, &found.visibility);
        let Some((repo, pull)) = repo.zip(found.pull_request) else {
            return Ok(None);
        };
        let trunk = found.default_branch_ref.and_then(|branch| branch.target);
        Ok(Some(SeenPull {
            repo,
            trunk_sha: trunk.map(|commit| commit.oid),
            state: match pull.state.as_str() {
                "OPEN" => PullState::Open,
                "MERGED" => PullState::Merged,
                _ => PullState::Closed,
            },
            title: pull.title,
            author: pull.author.map(|author| author.login),
            base_branch: pull.base_ref_name,
            head_sha: pull.head_ref_oid,
            base_sha: pull.base_ref_oid,
        }))
    }

    /// A summary of each of `asks` (at most [`MAX_SUMMARIES`]) from `me`'s
    /// point of view, and how each stands, in one request, in order: no
    /// comment's body or hunk, each comment with its `lastEditedAt`.
    /// [`PrFetch::Open`] has changed files when its ask's `with_files` is
    /// set, and the reactions that count, [`summary_reactions`], read
    /// before it's answered, so a summary is never short of them. So are its
    /// required checks, unless its checks pass and nothing says that one is
    /// missing, but failing to read those only leaves them out.
    /// [`PrFetch::Closed`] is a merged or closed PR, whose snapshot has no
    /// files or reactions: closed PRs keep their pending review requests,
    /// and notifications about them stay unread, so callers must not
    /// treat the snapshot as a fresh request. [`PrFetch::NotVisible`] is a
    /// PR or repository that doesn't exist or that your token can't see.
    ///
    /// Each PR stands or fails by itself: one GitHub answers with an
    /// error, other than not found or on its stack, fails alone, as does
    /// one whose files or reactions can't be read afterwards. A rate limit
    /// or a rejected token met on one PR's follow-ups fails
    /// it and every PR after it, which then send nothing.
    ///
    /// # Errors
    ///
    /// More than [`MAX_SUMMARIES`] asks, a request that fails (a rate
    /// limit included), or an answer that can't be told apart PR by PR: an
    /// error naming none of them, or an alias that wasn't asked for.
    pub async fn summaries(
        &self,
        asks: &[PrAsk],
        me: &str,
    ) -> Result<Vec<Result<PrFetch, ApiError>>, ApiError> {
        if asks.len() > MAX_SUMMARIES {
            return Err(eyre!(
                "{} PRs asked for at once; at most {MAX_SUMMARIES} are read in a request",
                asks.len()
            )
            .into());
        }
        let keys: Vec<PrKey> = asks.iter().map(|a| a.key.clone()).collect();
        let what = match keys.as_slice() {
            [key] => format!("PR {}", key.url()),
            _ => format!("{} PRs", keys.len()),
        };
        let raws = self
            .read_batch(
                &summary_batch_query(keys.len()),
                &keys,
                &what,
                "polling the PR",
            )
            .await?;
        let mut fetched = Vec::with_capacity(asks.len());
        // Once a follow-up is rate limited or the token rejected, the PRs
        // after it send nothing.
        let mut halted: Option<Halt> = None;
        for (ask, raw) in asks.iter().zip(raws) {
            let key = &ask.key;
            let raw = match raw {
                Ok(Some(raw)) => raw,
                Ok(None) => {
                    fetched.push(Ok(PrFetch::NotVisible));
                    continue;
                }
                Err(err) => {
                    fetched.push(Err(err));
                    continue;
                }
            };
            // An unknown state is closed, not merged: only `OPEN` is polled.
            match raw.state.as_deref() {
                None | Some("OPEN") => {}
                Some(state) => {
                    let merged = state == "MERGED";
                    let snapshot = Box::new(raw.into_snapshot(key.clone(), me, None));
                    fetched.push(Ok(PrFetch::Closed { merged, snapshot }));
                    continue;
                }
            }
            if let Some(halt) = halted {
                fetched.push(Err(halt.into()));
                continue;
            }
            let open = self.follow_up(raw, ask, me).await;
            if let Err(err) = &open {
                halted = err.halt();
            }
            fetched.push(open.map(|snapshot| PrFetch::Open(Box::new(snapshot))));
        }
        Ok(fetched)
    }

    /// An open PR's snapshot, with what the PR query leaves out: its files,
    /// when asked for, the reactions it needs, and what its required checks
    /// say.
    async fn follow_up(&self, raw: RawPr, ask: &PrAsk, me: &str) -> Result<PrSnapshot, ApiError> {
        let files = if ask.with_files {
            Some(self.pr_files(&ask.key).await?)
        } else {
            None
        };
        let mut snapshot = raw.into_snapshot(ask.key.clone(), me, files);
        self.add_reactions(&mut snapshot, me).await?;
        self.add_required_checks(&mut snapshot).await?;
        Ok(snapshot)
    }

    /// The brief of each of `keys` (at most [`MAX_BRIEFS`]) from `me`'s
    /// point of view, in one request, in order: how each PR stands, with
    /// its scalars, reviews, review requests and stack place, and nothing
    /// else. A [`PrFetch::Open`] has no files, threads or reactions; a
    /// [`PrFetch::Closed`] is as [`Client::summaries`] has it.
    ///
    /// # Errors
    ///
    /// More than [`MAX_BRIEFS`] keys, a request that fails, or a PR GitHub
    /// answers with an error other than not found (or, for its stack, one
    /// that leaves the PR without a stack). A rate limit stops the batch.
    pub async fn pr_briefs(&self, keys: &[PrKey], me: &str) -> Result<Vec<PrFetch>, ApiError> {
        if keys.len() > MAX_BRIEFS {
            return Err(eyre!(
                "{} PRs asked for at once; at most {MAX_BRIEFS} are read in a request",
                keys.len()
            )
            .into());
        }
        let what = format!("{} PRs' briefs", keys.len());
        let raws = self
            .read_batch(
                &brief_batch_query(keys.len()),
                keys,
                &what,
                "reading the PR",
            )
            .await?;
        let mut fetched = Vec::with_capacity(keys.len());
        for (key, raw) in keys.iter().zip(raws) {
            let Some(raw) = raw? else {
                fetched.push(PrFetch::NotVisible);
                continue;
            };
            fetched.push(match raw.state.as_deref() {
                None | Some("OPEN") => {
                    PrFetch::Open(Box::new(raw.into_snapshot(key.clone(), me, None)))
                }
                Some(state) => PrFetch::Closed {
                    merged: state == "MERGED",
                    snapshot: Box::new(raw.into_snapshot(key.clone(), me, None)),
                },
            });
        }
        Ok(fetched)
    }

    /// Sends `query`, a [`batch_query`] for `keys`, and reads each PR out
    /// of the answer, in order: `None` for one that doesn't exist or that
    /// the token can't see, an error for one GitHub answered with any
    /// other error, except on its stack, which is logged as `doing`
    /// without its stack and leaves it without one. A PR read with an
    /// error of either kind has no complete connections. Nothing is sent
    /// for no keys.
    async fn read_batch(
        &self,
        query: &str,
        keys: &[PrKey],
        what: &str,
        doing: &str,
    ) -> Result<Vec<Result<Option<RawPr>, ApiError>>, ApiError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repository {
            pull_request: Option<RawPr>,
        }

        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut variables = serde_json::Map::new();
        for (i, key) in keys.iter().enumerate() {
            variables.insert(format!("o{i}"), json!(key.repo.owner));
            variables.insert(format!("n{i}"), json!(key.repo.name));
            variables.insert(format!("k{i}"), json!(key.number));
        }
        let resp: Response<HashMap<String, Option<Repository>>> =
            self.graphql_raw(query, variables, what).await?;
        let Response { data, errors } = resp;
        let alias = |error: &GqlError| -> Option<usize> {
            let at = error
                .path
                .first()?
                .as_str()?
                .strip_prefix('p')?
                .parse()
                .ok()?;
            (at < keys.len()).then_some(at)
        };
        // Alone, a PR owns every error and a missing answer, as when it had
        // a query of its own: errors naming nothing, if all are not found,
        // and no data at all, are a PR that isn't there. In a batch, an
        // error that names no PR can't be told apart from one on all of
        // them, and fails the request.
        let alone = keys.len() == 1;
        let alias = |error: &GqlError| alias(error).or(alone.then_some(0));
        if let Some(stray) = errors.iter().find(|e| alias(e).is_none()) {
            return Err(eyre!("GraphQL errors for {what}: {}", messages(&[stray])).into());
        }
        let mut data = match data {
            Some(data) => data,
            None if !errors.is_empty() => HashMap::new(),
            None if alone => return Ok(vec![Ok(None)]),
            None => return Err(eyre!("GraphQL returned no data for {what}").into()),
        };
        if let Some(extra) = data
            .keys()
            .find(|name| !(0..keys.len()).any(|i| **name == format!("p{i}")))
        {
            return Err(
                eyre!("GraphQL answered for {extra:?}, which {what} didn't ask for").into(),
            );
        }
        let mut read = Vec::with_capacity(keys.len());
        for (i, key) in keys.iter().enumerate() {
            // A token or server that can't read the newer stack fields gets
            // an error there and a null field; the PR still reads without it.
            let (stack_errors, errors): (Vec<&GqlError>, Vec<&GqlError>) = errors
                .iter()
                .filter(|e| alias(e) == Some(i))
                .partition(|e| e.is_under("stackEntry"));
            if !stack_errors.is_empty() {
                tracing::warn!(
                    url = %key.url(),
                    "{doing} without its stack: {}",
                    messages(&stack_errors)
                );
            }
            let not_found = errors
                .iter()
                .all(|e| e.kind.as_deref() == Some("NOT_FOUND"));
            if !errors.is_empty() && !not_found {
                read.push(Err(eyre!(
                    "GraphQL errors for PR {}: {}",
                    key.url(),
                    messages(&errors)
                )
                .into()));
                continue;
            }
            let present = data.remove(&format!("p{i}"));
            if present.is_none() && errors.is_empty() {
                read.push(Err(eyre!(
                    "GraphQL left PR {} out of its answer",
                    key.url()
                )
                .into()));
                continue;
            }
            let mut raw = present.flatten().and_then(|r| r.pull_request);
            if let Some(raw) = &mut raw {
                // Not found and stack errors count too.
                raw.answered_whole = errors.is_empty() && stack_errors.is_empty();
                if !raw.answered_whole {
                    tracing::debug!(url = %key.url(), "not looking for deleted comments: GitHub answered with an error");
                }
            }
            read.push(Ok(raw));
        }
        Ok(read)
    }

    /// Fetches the reactions that count, [`summary_reactions`]: those to
    /// your comments that wait on an answer, which only a reaction could
    /// give (see [`reactions_wanted`]), and the time of yours where it
    /// matters. The summary leaves them out, since on every comment they'd
    /// double its cost.
    async fn add_reactions(&self, snapshot: &mut PrSnapshot, me: &str) -> Result<(), ApiError> {
        #[derive(Deserialize)]
        struct Data {
            nodes: Vec<Option<Node>>,
        }
        #[derive(Deserialize)]
        struct Node {
            id: String,
            #[serde(default)]
            reactions: Option<Connection<RawReaction>>,
        }
        let wanted = summary_reactions(snapshot, me);
        let what = format!("reactions on {}", snapshot.key.url());
        for ids in wanted.chunks(MAX_NODES) {
            let resp: Response<Data> = self
                .graphql_raw(REACTIONS_QUERY, json!({ "ids": ids }), &what)
                .await?;
            // A comment deleted since the PR query comes back `null`, with
            // a `NOT_FOUND` error; the rest still count.
            if resp
                .errors
                .iter()
                .any(|e| e.kind.as_deref() != Some("NOT_FOUND"))
            {
                return Err(eyre!("GraphQL errors for {what}: {}", messages(&resp.errors)).into());
            }
            let nodes = resp.data.map_or_default(|d| d.nodes);
            for node in nodes.into_iter().flatten() {
                for thread in &mut snapshot.threads {
                    let conversation = thread.id == CONVERSATION_THREAD;
                    let Some(comment) = thread.comments.iter_mut().find(|c| c.id == node.id) else {
                        continue;
                    };
                    let raw = node.reactions.map_or_default(|r| r.nodes);
                    comment.reactions = latest_reactions(raw, &comment.created_at);
                    if conversation
                        && let Some(yours) =
                            comment.reactions.iter().find(|r| is_login(&r.login, me))
                    {
                        comment.reacted_at = Some(yours.at.clone());
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    /// Teams the authenticated user belongs to. Needs the `read:org` scope.
    pub async fn my_teams(&self) -> Result<Vec<TeamRef>, ApiError> {
        #[derive(Deserialize)]
        struct Team {
            slug: String,
            organization: Login,
        }
        let mut url = format!("{}?per_page=100", self.url("/user/teams"));
        let mut teams = Vec::new();
        loop {
            let resp = self.send(self.get(&url), "your teams").await?;
            let next = next_link(resp.headers());
            let page: Vec<Team> = resp.json().await.wrap_err("decoding your teams")?;
            teams.extend(
                page.iter()
                    .map(|t| TeamRef::new(&t.organization.login, &t.slug)),
            );
            match next {
                Some(next) => url = next,
                None => break,
            }
        }
        Ok(teams)
    }

    /// Lowercase logins of `team`'s members, its child teams' included.
    /// `None` if the team doesn't exist or the token can't see it. Needs
    /// `read:org`.
    pub async fn team_members(&self, team: &TeamRef) -> Result<Option<Vec<String>>, ApiError> {
        let what = format!("the members of {team}");
        let path = format!("/orgs/{}/teams/{}/members", team.org, team.slug);
        let mut url = format!("{}?per_page=100", self.url(&path));
        let mut members = Vec::new();
        loop {
            let Some(resp) = self.send_or_missing(self.get(&url), &what).await? else {
                return Ok(None);
            };
            let next = next_link(resp.headers());
            let page: Vec<Login> = resp
                .json()
                .await
                .wrap_err_with(|| format!("decoding {what}"))?;
            members.extend(page.into_iter().map(|m| m.login.to_ascii_lowercase()));
            match next {
                Some(next) => url = next,
                None => break,
            }
        }
        Ok(Some(members))
    }

    /// Logins of the orgs the authenticated user belongs to. Needs
    /// `read:org`.
    pub async fn my_orgs(&self) -> Result<Vec<String>, ApiError> {
        let mut url = format!("{}?per_page=100", self.url("/user/orgs"));
        let mut orgs = Vec::new();
        loop {
            let resp = self.send(self.get(&url), "your orgs").await?;
            let next = next_link(resp.headers());
            let page: Vec<Login> = resp.json().await.wrap_err("decoding your orgs")?;
            orgs.extend(page.into_iter().map(|o| o.login.to_ascii_lowercase()));
            match next {
                Some(next) => url = next,
                None => break,
            }
        }
        Ok(orgs)
    }

    /// Changed paths, including the old path of renamed files.
    pub async fn pr_files(&self, key: &PrKey) -> Result<Vec<String>, ApiError> {
        #[derive(Deserialize)]
        struct File {
            filename: String,
            previous_filename: Option<String>,
        }
        let what = format!("files of {}", key.url());
        let mut url = format!(
            "{}?per_page=100",
            self.url(&format!(
                "/repos/{}/{}/pulls/{}/files",
                key.repo.owner, key.repo.name, key.number
            ))
        );
        let mut paths = Vec::new();
        loop {
            let resp = self.send(self.get(&url), &what).await?;
            let next = next_link(resp.headers());
            let page: Vec<File> = resp
                .json()
                .await
                .wrap_err_with(|| format!("decoding {what}"))?;
            for file in page {
                paths.push(file.filename);
                paths.extend(file.previous_filename);
            }
            match next {
                Some(next) => url = next,
                None => break,
            }
        }
        Ok(paths)
    }
}

fn messages<E: std::borrow::Borrow<GqlError>>(errors: &[E]) -> String {
    errors
        .iter()
        .map(|e| e.borrow().message.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

/// Deleted accounts come back as a null author.
fn login(author: Option<Login>) -> String {
    author.map_or_else(|| "ghost".into(), |a| a.login)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Connection<T> {
    #[serde(default)]
    page_info: Option<BackPage>,
    nodes: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackPage {
    has_previous_page: bool,
}

impl<T> Default for Connection<T> {
    fn default() -> Self {
        Self {
            page_info: None,
            nodes: Vec::new(),
        }
    }
}

impl<T> Connection<T> {
    /// GitHub said it sent every node: its `pageInfo` came back and has
    /// no earlier page. One without a `pageInfo`, such as a connection
    /// left out of the query or a hand-written mock's, isn't.
    fn is_complete(&self) -> bool {
        self.page_info
            .as_ref()
            .is_some_and(|p| !p.has_previous_page)
    }

    /// The nodes, warning if older ones were cut off.
    fn into_nodes(self, what: &str, key: &PrKey) -> Vec<T> {
        if self.page_info.is_some_and(|p| p.has_previous_page) {
            tracing::warn!(
                url = %key.url(),
                "{what} truncated to the newest {}",
                self.nodes.len()
            );
        }
        self.nodes
    }
}

#[derive(Deserialize)]
struct RawStackEntry {
    position: u32,
    stack: Option<RawStack>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStack {
    number: u32,
    entries: RawStackEntries,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStackEntries {
    total_count: u32,
    #[serde(default)]
    nodes: Option<Vec<Option<RawStackMember>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStackMember {
    position: u32,
    /// Null when the token can't see the PR.
    pull_request: Option<RawStackPr>,
}

#[derive(Deserialize)]
struct RawStackPr {
    number: u32,
}

impl RawStackEntry {
    /// `None` when the PR is in no stack.
    fn into_stack(self) -> Option<GitHubStack> {
        let stack = self.stack?;
        let members = stack
            .entries
            .nodes
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .filter_map(|n| {
                Some(StackMember {
                    position: n.position,
                    number: n.pull_request?.number,
                })
            })
            .collect();
        Some(GitHubStack {
            place: StackPlace {
                number: stack.number,
                position: self.position,
                size: stack.entries.total_count,
            },
            members,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPr {
    title: String,
    // Always sent by GitHub; defaulted so hand-written mocks can omit it.
    #[serde(default)]
    body: String,
    url: String,
    is_draft: bool,
    /// `OPEN`, `CLOSED` or `MERGED`; hand-written mocks may omit it.
    #[serde(default)]
    state: Option<String>,
    head_ref_oid: String,
    base_ref_oid: String,
    // Always asked for; hand-written mocks may omit them.
    #[serde(default)]
    head_ref_name: Option<String>,
    #[serde(default)]
    base_ref_name: Option<String>,
    // Always asked for; hand-written mocks may omit it.
    #[serde(default)]
    stack_entry: Option<RawStackEntry>,
    // Always sent by GitHub; hand-written mocks may omit it.
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    review_decision: Option<String>,
    #[serde(default)]
    merge_state_status: Option<String>,
    #[serde(default)]
    commits: Option<RawCommits>,
    // Not in a brief.
    #[serde(default)]
    force_pushes: Option<Connection<RawForcePush>>,
    author: Option<Login>,
    review_requests: Connection<RawReviewRequest>,
    // Always asked for; hand-written mocks may omit it.
    #[serde(default)]
    request_events: Option<Connection<RawRequestEvent>>,
    reviews: Connection<RawReview>,
    // Always asked for; hand-written mocks may omit it.
    #[serde(default)]
    pending: Option<Connection<RawPending>>,
    // Not in a brief.
    #[serde(default)]
    comments: Connection<RawComment>,
    #[serde(default)]
    review_threads: Connection<RawThread>,
    /// GitHub answered the PR with no error of any kind, which
    /// [`Client::read_batch`] sets. Until it does, no connection of the
    /// PR counts as complete.
    #[serde(skip)]
    answered_whole: bool,
}

/// A review pending on GitHub, which is only ever your own.
#[derive(Deserialize)]
struct RawPending {
    id: String,
    author: Option<Login>,
    comments: Connection<RawPendingComment>,
}

impl RawPending {
    /// `me`'s, among `pending`.
    fn yours(pending: Option<Connection<Self>>, me: &str, key: &PrKey) -> Option<InProgressReview> {
        pending?
            .nodes
            .into_iter()
            .find(|r| r.author.as_ref().is_some_and(|a| is_login(&a.login, me)))
            .map(|r| r.into_review(key))
    }

    fn into_review(self, key: &PrKey) -> InProgressReview {
        let comments = self
            .comments
            .into_nodes("your pending review's comments", key)
            .into_iter()
            .map(|c| {
                // Off the head, it only has lines where it was left.
                let (line, start_line) = match c.line {
                    Some(line) => (Some(line), c.start_line),
                    None => (c.original_line, c.original_start_line),
                };
                InProgressComment {
                    id: c.id,
                    path: c.path,
                    line,
                    start_line,
                    outdated: c.outdated,
                    body: c.body,
                }
            })
            .collect();
        InProgressReview {
            id: self.id,
            comments,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPendingComment {
    id: String,
    path: String,
    line: Option<u32>,
    start_line: Option<u32>,
    original_line: Option<u32>,
    original_start_line: Option<u32>,
    // Always sent by GitHub; hand-written mocks may omit it.
    #[serde(default)]
    outdated: bool,
    body: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReviewRequest {
    requested_reviewer: Option<RawReviewer>,
}

/// A request made or withdrawn; `__typename` says which.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRequestEvent {
    #[serde(rename = "__typename")]
    kind: String,
    created_at: Option<String>,
    requested_reviewer: Option<RawReviewer>,
}

impl RawRequestEvent {
    /// `None` for a reviewer that's neither a user nor a team (a bot or
    /// mannequin), or for an event of another kind.
    fn into_event(self) -> Option<RequestEvent> {
        let removed = match self.kind.as_str() {
            "ReviewRequestedEvent" => false,
            "ReviewRequestRemovedEvent" => true,
            _ => return None,
        };
        let who = self.requested_reviewer?;
        let reviewer = match (who.login, who.slug, who.organization) {
            (Some(login), ..) => RequestedReviewer::User(login),
            (None, Some(slug), Some(org)) => {
                RequestedReviewer::Team(TeamRef::new(&org.login, &slug))
            }
            _ => return None,
        };
        Some(RequestEvent {
            at: self.created_at?,
            reviewer,
            removed,
        })
    }
}

/// A user (`login`) or a team (`slug` and `organization`).
#[derive(Deserialize)]
struct RawReviewer {
    login: Option<String>,
    slug: Option<String>,
    organization: Option<Login>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReview {
    id: String,
    author: Option<RawAuthor>,
    state: String,
    body: String,
    submitted_at: Option<String>,
    // Always asked for; hand-written mocks may omit it.
    #[serde(default)]
    commit: Option<RawCommit>,
}

#[derive(Deserialize)]
struct RawAuthor {
    #[serde(rename = "__typename", default)]
    kind: Option<String>,
    login: String,
}

#[derive(Deserialize)]
struct RawCommit {
    oid: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawComment {
    id: String,
    author: Option<RawAuthor>,
    created_at: String,
    /// `None` too for your own comment in a review you haven't submitted.
    #[serde(default)]
    published_at: Option<String>,
    // Always asked for; hand-written mocks may omit it.
    #[serde(default)]
    last_edited_at: Option<String>,
    // Always asked for; hand-written mocks may omit it.
    #[serde(default)]
    url: Option<String>,
    /// Only asked for on thread comments.
    #[serde(default)]
    original_commit: Option<RawCommit>,
    // Always asked for; hand-written mocks may omit it.
    #[serde(default)]
    reaction_groups: Vec<RawReactionGroup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReactionGroup {
    viewer_has_reacted: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawReaction {
    created_at: Option<String>,
    user: Option<Login>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCommits {
    #[serde(default)]
    total_count: Option<u32>,
    nodes: Vec<RawCommitNode>,
}

#[derive(Deserialize)]
struct RawCommitNode {
    commit: RawHeadCommit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawHeadCommit {
    /// A git timestamp, in the committer's own time zone. Always asked
    /// for; hand-written mocks may omit it.
    #[serde(default)]
    committed_date: Option<String>,
    status_check_rollup: Option<RawRollup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawForcePush {
    created_at: Option<String>,
}

#[derive(Deserialize)]
struct RawRollup {
    state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawThread {
    id: String,
    path: Option<String>,
    line: Option<u32>,
    // Always asked for; hand-written mocks may omit them.
    #[serde(default)]
    start_line: Option<u32>,
    #[serde(default)]
    diff_side: Option<Side>,
    is_resolved: bool,
    #[serde(default)]
    is_outdated: bool,
    #[serde(default)]
    original_line: Option<u32>,
    #[serde(default)]
    original_start_line: Option<u32>,
    comments: Connection<RawComment>,
}

impl RawThread {
    /// The thread, on `head`, complete if its comments are and the PR was
    /// `whole`, as [`RawPr::answered_whole`].
    fn into_thread(self, head: &str, whole: bool, key: &PrKey) -> Thread {
        let complete = whole && self.comments.is_complete();
        let comments = self.comments.into_nodes("thread comments", key);
        // The thread's first comment is where it was left, and
        // carries the lines GitHub shows it against.
        let original_commit = comments
            .first()
            .and_then(|c| c.original_commit.as_ref())
            .map(|c| c.oid.clone());
        Thread {
            comments: comments.into_iter().map(RawComment::into_comment).collect(),
            id: self.id,
            path: self.path,
            line: self.line,
            resolved: self.is_resolved,
            // A summary leaves it out: `COMMENT_BODIES_QUERY` reads it.
            diff_hunk: None,
            place: Placement {
                start_line: self.start_line,
                side: self.diff_side,
                head: Some(head.to_owned()),
                outdated: self.is_outdated,
                original_start_line: self.original_start_line,
                original_line: self.original_line,
                original_commit,
            },
            first_id: None,
            complete,
        }
    }
}

/// GitHub Apps are `Bot`s; `[bot]` also catches accounts whose type isn't
/// sent, as in hand-written mocks.
fn is_bot(author: Option<&RawAuthor>) -> bool {
    author.is_some_and(|a| a.kind.as_deref() == Some("Bot") || a.login.ends_with("[bot]"))
}

impl RawComment {
    fn into_comment(self) -> Comment {
        let by_bot = is_bot(self.author.as_ref());
        let created_at = self.created_at;
        // The token is yours, so the viewer's reaction is yours; when is
        // unknown until the reactions are read, so the comment's time
        // stands in (see `Client::add_reactions`).
        let reacted_at = self
            .reaction_groups
            .iter()
            .any(|g| g.viewer_has_reacted)
            .then(|| created_at.clone());
        Comment {
            id: self.id,
            author: self.author.map_or_else(|| "ghost".into(), |a| a.login),
            // A summary leaves it out: `COMMENT_BODIES_QUERY` reads it.
            body: String::new(),
            created_at,
            published_at: self.published_at,
            url: self.url,
            by_bot,
            reacted_at,
            reactions: Vec::new(),
            edited_at: self.last_edited_at,
            body_state: BodyState::Current,
        }
    }
}

/// Each login's latest reaction, once; deleted accounts' are dropped. A
/// reaction without a time takes the comment's, `created_at`.
fn latest_reactions(raw: Vec<RawReaction>, created_at: &str) -> Vec<Reaction> {
    let mut reactions: Vec<Reaction> = Vec::new();
    for r in raw {
        let Some(user) = r.user else { continue };
        let at = r.created_at.unwrap_or_else(|| created_at.to_owned());
        match reactions
            .iter_mut()
            .find(|seen| is_login(&seen.login, &user.login))
        {
            Some(seen) if at > seen.at => seen.at = at,
            Some(_) => {}
            None => reactions.push(Reaction {
                login: user.login,
                at,
            }),
        }
    }
    reactions
}

fn review_state(raw: &str) -> ReviewState {
    match raw {
        "APPROVED" => ReviewState::Approved,
        "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
        "DISMISSED" => ReviewState::Dismissed,
        "PENDING" => ReviewState::Pending,
        _ => ReviewState::Commented,
    }
}

/// The teams among `requests`, whether or not you're a member.
fn team_requests(requests: &Connection<RawReviewRequest>) -> Vec<TeamRef> {
    requests
        .nodes
        .iter()
        .filter_map(|r| {
            let r = r.requested_reviewer.as_ref()?;
            Some(TeamRef::new(
                &r.organization.as_ref()?.login,
                r.slug.as_deref()?,
            ))
        })
        .collect()
}

fn request_events(raw: Option<Connection<RawRequestEvent>>, key: &PrKey) -> Vec<RequestEvent> {
    raw.map_or_default(|c| c.into_nodes("review request events", key))
        .into_iter()
        .filter_map(RawRequestEvent::into_event)
        .collect()
}

impl RawPr {
    /// When the head branch last changed, in UTC: its head commit's date,
    /// or a later force push. A time that doesn't parse is left out.
    fn last_push(&self) -> Option<String> {
        let committed = self
            .commits
            .iter()
            .flat_map(|c| &c.nodes)
            .filter_map(|n| n.commit.committed_date.as_deref());
        let forced = self
            .force_pushes
            .iter()
            .flat_map(|c| &c.nodes)
            .filter_map(|p| p.created_at.as_deref());
        committed
            .chain(forced)
            .filter_map(parse_rfc3339)
            .max()
            .map(rfc3339)
    }

    fn into_snapshot(self, key: PrKey, me: &str, files: Option<Vec<String>>) -> PrSnapshot {
        let last_push = self.last_push();
        let requested_teams = team_requests(&self.review_requests);
        let review_requested = self.review_requests.nodes.iter().any(|r| {
            r.requested_reviewer
                .as_ref()
                .and_then(|r| r.login.as_deref())
                .is_some_and(|l| is_login(l, me))
        });
        let request_events = request_events(self.request_events, &key);
        let reviews = self
            .reviews
            .into_nodes("reviews", &key)
            .into_iter()
            .map(|r| {
                let by_bot = is_bot(r.author.as_ref());
                Review {
                    state: review_state(&r.state),
                    id: r.id,
                    author: r.author.map_or_else(|| "ghost".into(), |a| a.login),
                    body: r.body,
                    submitted_at: r.submitted_at.unwrap_or_default(),
                    commit: r.commit.map(|c| c.oid),
                    by_bot,
                }
            })
            .collect();
        let whole = self.answered_whole;
        let threads_complete = whole && self.review_threads.is_complete();
        let mut threads: Vec<Thread> = vec![Thread {
            complete: whole && self.comments.is_complete(),
            id: CONVERSATION_THREAD.into(),
            path: None,
            line: None,
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: self
                .comments
                .into_nodes("conversation comments", &key)
                .into_iter()
                .map(RawComment::into_comment)
                .collect(),
            first_id: None,
        }];
        for t in self.review_threads.into_nodes("review threads", &key) {
            threads.push(t.into_thread(&self.head_ref_oid, whole, &key));
        }
        PrSnapshot {
            last_push,
            stack: self.stack_entry.and_then(RawStackEntry::into_stack),
            title: self.title,
            body: self.body,
            url: self.url,
            author: login(self.author),
            head_sha: self.head_ref_oid,
            base_sha: self.base_ref_oid,
            is_draft: self.is_draft,
            review_requested,
            requested_teams,
            request_events,
            asked_at: None,
            head_ref: self.head_ref_name,
            base_ref: self.base_ref_name,
            commits: self.commits.as_ref().and_then(|c| c.total_count),
            reviews,
            threads,
            files,
            updated_at: self.updated_at,
            review_decision: self.review_decision,
            merge_state: self.merge_state_status,
            checks: self
                .commits
                .and_then(|c| c.nodes.into_iter().next())
                .and_then(|n| n.commit.status_check_rollup)
                .map(|r| r.state),
            required_checks: None,
            in_progress: RawPending::yours(self.pending, me, &key),
            key,
            threads_complete,
            listed_author: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{Arc, Mutex},
    };

    use super::*;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_brief_batch_of_one_is_the_brief_query() {
        assert_eq!(brief_batch_query(1), PR_BRIEF_QUERY);
    }

    #[test]
    fn the_visibility_batch_of_one_is_the_visibility_query() {
        assert_eq!(visibility_batch_query(1), REPO_VISIBILITY_QUERY);
    }

    #[test]
    fn the_summary_batch_of_one_is_the_summary_query() {
        assert_eq!(summary_batch_query(1), SUMMARY_QUERY);
    }

    #[test]
    fn a_summary_batch_names_each_pr_by_index_only() {
        let query = summary_batch_query(3);
        for i in 0..3 {
            assert!(query.contains(&format!(
                "p{i}: repository(owner: $o{i}, name: $n{i}) {{ pullRequest(number: $k{i}) {{ ...summary }} }}"
            )));
        }
        assert!(!query.contains("p3:"));
    }

    #[test]
    fn a_brief_batch_names_each_pr_by_index_only() {
        let query = brief_batch_query(3);
        for i in 0..3 {
            assert!(query.contains(&format!("p{i}: repository(owner: $o{i}, name: $n{i})")));
            assert!(query.contains(&format!("pullRequest(number: $k{i})")));
        }
        assert!(!query.contains("p3:"));
    }

    #[test]
    fn truncation_warning_names_the_pr_without_a_span() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let key = PrKey {
            repo: RepoName::parse("o/r").unwrap(),
            number: 7,
        };
        let connection = Connection {
            page_info: Some(BackPage {
                has_previous_page: true,
            }),
            nodes: vec![()],
        };

        tracing::subscriber::with_default(subscriber, || {
            // Disabled at this level, as under `RUST_LOG=warn`.
            let _span = tracing::info_span!("refresh", url = %key.url()).entered();
            connection.into_nodes("reviews", &key);
        });

        let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("reviews truncated to the newest 1"), "{logs}");
        assert!(logs.contains("url=https://github.com/o/r/pull/7"), "{logs}");
    }

    #[test]
    fn a_connection_is_complete_only_when_whole_and_answered_without_error() {
        type Page<'a> = Option<&'a serde_json::Value>;
        let comment = json!({
            "id": "c", "author": { "login": "bob" }, "body": "hm",
            "createdAt": "2026-01-01T00:00:00Z"
        });
        let whole = json!({ "hasPreviousPage": false });
        let cut = json!({ "hasPreviousPage": true });
        let connection = |page: Option<&serde_json::Value>, nodes: serde_json::Value| match page {
            Some(page) => json!({ "pageInfo": page, "nodes": nodes }),
            None => json!({ "nodes": nodes }),
        };
        // Each connection's `pageInfo` (the conversation's, the review
        // threads', the thread's comments') in, and whether each is
        // complete out, in the same order.
        let read = |pages: [Page<'_>; 3], answered_whole: bool| {
            let [conversation, threads, comments] = pages;
            let thread = json!({
                "id": "t", "path": "a.rs", "line": 1, "isResolved": false,
                "comments": connection(comments, json!([comment])),
            });
            let mut raw: RawPr = serde_json::from_value(json!({
                "title": "t", "url": "u", "isDraft": false,
                "headRefOid": "h", "baseRefOid": "b",
                "reviewRequests": { "nodes": [] },
                "reviews": { "nodes": [] },
                "comments": connection(conversation, json!([comment])),
                "reviewThreads": connection(threads, json!([thread])),
            }))
            .unwrap();
            raw.answered_whole = answered_whole;
            let key = PrKey {
                repo: RepoName::parse("o/r").unwrap(),
                number: 7,
            };
            let snap = raw.into_snapshot(key, "me", None);
            [
                snap.threads[0].complete,
                snap.threads_complete,
                snap.threads[1].complete,
            ]
        };
        let all = Some(&whole);
        assert_eq!(read([all; 3], true), [true; 3]);
        // Each connection stands alone: cut short, or without a `pageInfo`
        // (a hand-written mock), only it isn't complete.
        for odd in [Some(&cut), None] {
            for at in 0..3 {
                let mut pages = [all; 3];
                pages[at] = odd;
                let mut expected = [true; 3];
                expected[at] = false;
                assert_eq!(read(pages, true), expected, "{odd:?} at {at}");
            }
        }
        // An error under the PR's alias: nothing is known whole.
        assert_eq!(read([all; 3], false), [false; 3]);
    }

    #[test]
    fn a_comments_last_edit_is_read_when_sent() {
        let comment = |id: &str, edited: serde_json::Value| {
            json!({
                "id": id, "author": { "login": "bob" }, "body": "hm",
                "createdAt": "2026-01-01T00:00:00Z", "lastEditedAt": edited
            })
        };
        let raw: RawPr = serde_json::from_value(json!({
            "title": "t", "url": "u", "isDraft": false,
            "headRefOid": "h", "baseRefOid": "b",
            "reviewRequests": { "nodes": [] },
            "reviews": { "nodes": [] },
            "comments": { "nodes": [
                comment("edited", json!("2026-01-02T00:00:00Z")),
                comment("never", serde_json::Value::Null),
            ] },
        }))
        .unwrap();
        let key = PrKey {
            repo: RepoName::parse("o/r").unwrap(),
            number: 7,
        };
        let snap = raw.into_snapshot(key, "me", None);
        let edited: Vec<Option<&str>> = snap.threads[0]
            .comments
            .iter()
            .map(|c| c.edited_at.as_deref())
            .collect();
        assert_eq!(edited, [Some("2026-01-02T00:00:00Z"), None]);
    }

    #[test]
    fn a_brief_has_no_complete_connection() {
        let mut raw: RawPr = serde_json::from_value(json!({
            "title": "t", "url": "u", "isDraft": false,
            "headRefOid": "h", "baseRefOid": "b",
            "reviewRequests": { "nodes": [] },
            "reviews": { "pageInfo": { "hasPreviousPage": false }, "nodes": [] },
        }))
        .unwrap();
        raw.answered_whole = true;
        let key = PrKey {
            repo: RepoName::parse("o/r").unwrap(),
            number: 7,
        };
        let snap = raw.into_snapshot(key, "me", None);
        assert!(!snap.threads_complete);
        assert!(snap.threads.iter().all(|t| !t.complete));
    }

    #[test]
    fn branches_and_the_commit_count_are_read_when_sent_and_optional() {
        let pr = |extra: serde_json::Value| {
            let mut raw = json!({
                "title": "t", "url": "u", "isDraft": false,
                "headRefOid": "h", "baseRefOid": "b",
                "reviewRequests": { "nodes": [] },
                "reviews": { "nodes": [] },
                "comments": { "nodes": [] },
                "reviewThreads": { "nodes": [] }
            });
            raw.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let raw: RawPr = serde_json::from_value(raw).unwrap();
            let key = PrKey {
                repo: RepoName::parse("o/r").unwrap(),
                number: 7,
            };
            raw.into_snapshot(key, "me", None)
        };
        let sent = pr(json!({
            "headRefName": "count-past-three", "baseRefName": "main",
            "commits": { "totalCount": 3, "nodes": [
                { "commit": { "statusCheckRollup": { "state": "SUCCESS" } } }
            ] }
        }));
        assert_eq!(sent.head_ref.as_deref(), Some("count-past-three"));
        assert_eq!(sent.base_ref.as_deref(), Some("main"));
        assert_eq!(sent.commits, Some(3));
        assert_eq!(sent.checks.as_deref(), Some("SUCCESS"));

        let bare = pr(json!({}));
        assert_eq!(
            (bare.head_ref, bare.base_ref, bare.commits),
            (None, None, None)
        );
        let nodes_only = pr(json!({ "commits": { "nodes": [] } }));
        assert_eq!(nodes_only.commits, None);
    }

    #[test]
    fn the_last_push_is_the_later_of_the_head_commit_and_a_force_push_in_utc() {
        let pr = |extra: serde_json::Value| {
            let mut raw = json!({
                "title": "t", "url": "u", "isDraft": false,
                "headRefOid": "h", "baseRefOid": "b",
                "reviewRequests": { "nodes": [] },
                "reviews": { "nodes": [] },
            });
            raw.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let raw: RawPr = serde_json::from_value(raw).unwrap();
            let key = PrKey {
                repo: RepoName::parse("o/r").unwrap(),
                number: 7,
            };
            raw.into_snapshot(key, "me", None).last_push
        };
        let commit = |at: &str| json!({ "nodes": [{ "commit": { "committedDate": at } }] });
        let forced = |at: &str| json!({ "nodes": [{}, { "createdAt": at }] });

        // A committer's own zone, five hours west: 12:30 in UTC.
        assert_eq!(
            pr(json!({ "commits": commit("2026-01-01T07:30:00-05:00") })).as_deref(),
            Some("2026-01-01T12:30:00Z")
        );
        // A force push of an older commit is the later change.
        assert_eq!(
            pr(json!({
                "commits": commit("2026-01-01T10:00:00Z"),
                "forcePushes": forced("2026-01-02T09:00:00Z"),
            }))
            .as_deref(),
            Some("2026-01-02T09:00:00Z")
        );
        assert_eq!(
            pr(json!({
                "commits": commit("2026-01-03T10:00:00Z"),
                "forcePushes": forced("2026-01-02T09:00:00Z"),
            }))
            .as_deref(),
            Some("2026-01-03T10:00:00Z")
        );
        assert_eq!(pr(json!({})), None);
        assert_eq!(pr(json!({ "commits": commit("yesterday") })), None);
    }

    #[test]
    fn a_stack_entry_maps_to_the_place_and_the_visible_members() {
        let pr = |extra: serde_json::Value| {
            let mut raw = json!({
                "title": "t", "url": "u", "isDraft": false,
                "headRefOid": "h", "baseRefOid": "b",
                "reviewRequests": { "nodes": [] },
                "reviews": { "nodes": [] },
                "comments": { "nodes": [] },
                "reviewThreads": { "nodes": [] }
            });
            raw.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let raw: RawPr = serde_json::from_value(raw).unwrap();
            let key = PrKey {
                repo: RepoName::parse("o/r").unwrap(),
                number: 7,
            };
            raw.into_snapshot(key, "me", None).stack
        };
        let stacked = pr(json!({ "stackEntry": {
            "position": 2,
            "stack": { "number": 7, "entries": { "totalCount": 3, "nodes": [
                { "position": 1, "pullRequest": { "number": 5 } },
                { "position": 2, "pullRequest": { "number": 7 } },
                { "position": 3, "pullRequest": null },
                null
            ] } }
        } }));
        assert_eq!(
            stacked,
            Some(GitHubStack {
                place: StackPlace {
                    number: 7,
                    position: 2,
                    size: 3
                },
                members: vec![
                    StackMember {
                        position: 1,
                        number: 5
                    },
                    StackMember {
                        position: 2,
                        number: 7
                    },
                ],
            })
        );

        let no_stack = pr(json!({ "stackEntry": { "position": 1, "stack": null } }));
        assert_eq!(no_stack, None);
        assert_eq!(pr(json!({ "stackEntry": null })), None);
        assert_eq!(pr(json!({})), None);
    }

    #[test]
    fn request_events_map_users_and_teams() {
        let raw: RawPr = serde_json::from_value(json!({
            "title": "t", "url": "u", "isDraft": false,
            "headRefOid": "h", "baseRefOid": "b",
            "reviewRequests": { "nodes": [] },
            "reviews": { "nodes": [] },
            "comments": { "nodes": [] },
            "reviewThreads": { "nodes": [] },
            "requestEvents": { "pageInfo": { "hasPreviousPage": false }, "nodes": [
                { "__typename": "ReviewRequestedEvent", "createdAt": "2026-01-01T00:00:00Z",
                  "requestedReviewer": { "__typename": "Team", "slug": "Backend-Dev",
                                         "organization": { "login": "Acme" } } },
                { "__typename": "ReviewRequestedEvent", "createdAt": "2026-01-02T00:00:00Z",
                  "requestedReviewer": { "__typename": "User", "login": "Me" } },
                { "__typename": "ReviewRequestRemovedEvent", "createdAt": "2026-01-03T00:00:00Z",
                  "requestedReviewer": { "__typename": "User", "login": "Me" } },
                { "__typename": "ReviewRequestedEvent", "createdAt": "2026-01-04T00:00:00Z",
                  "requestedReviewer": { "__typename": "Bot" } },
                { "__typename": "ReviewRequestedEvent", "createdAt": "2026-01-05T00:00:00Z",
                  "requestedReviewer": null }
            ] }
        }))
        .unwrap();
        let key = PrKey {
            repo: RepoName::parse("o/r").unwrap(),
            number: 7,
        };
        let snap = raw.into_snapshot(key, "me", None);
        assert_eq!(
            snap.request_events,
            [
                RequestEvent {
                    at: "2026-01-01T00:00:00Z".into(),
                    reviewer: RequestedReviewer::Team(TeamRef::new("acme", "backend-dev")),
                    removed: false,
                },
                RequestEvent {
                    at: "2026-01-02T00:00:00Z".into(),
                    reviewer: RequestedReviewer::User("Me".into()),
                    removed: false,
                },
                RequestEvent {
                    at: "2026-01-03T00:00:00Z".into(),
                    reviewer: RequestedReviewer::User("Me".into()),
                    removed: true,
                },
            ]
        );
    }
}
