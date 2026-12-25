//! GitHub REST and GraphQL client.
//!
//! Everything here reads, except the write paths in `review` (creating,
//! replying in, submitting and deleting a review, and reacting), which only
//! `sanic-web` may call.

mod budget;
mod client;
mod graphql;
mod notifications;
mod review;
#[cfg(test)]
mod schema_check;
mod search;
mod token;

pub use budget::{Budget, Quota};
pub use client::{ApiError, Client, Halt};
pub use graphql::{
    CommentBodies, MAX_BODIES, MAX_BRIEFS, MAX_SUMMARIES, MAX_VISIBILITIES, PrAsk, PrFetch,
    PublicRepos, PullState, Searched, SeenPull, SeenRepo, summary_reactions,
};
pub use notifications::{Notification, NotificationPoll};
pub use review::{
    CreatedReview, NewComment, NewReaction, NewReply, NewReview, PENDING_REVIEW, PostError,
    PostedComment, ReviewEvent, ReviewStatus, SentReview, Step, find_review_step,
    review_state_step,
};
pub use search::{
    BadSearch, CODE_PAGE, CODE_SEARCH, CodeHit, CodePage, CodeScope, CodeText, LAST_CODE_PAGE,
};
pub use token::Token;
