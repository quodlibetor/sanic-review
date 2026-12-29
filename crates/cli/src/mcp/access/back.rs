//! Giving an agent back what its session had checked out.
//!
//! A run's checkouts go when it ends, and a session that a later run resumes
//! still has their paths. Whatever that session had is checked as if its agent
//! asked for it now: what's on record says only what to look for.

use std::{path::PathBuf, pin::Pin, task::Poll, time::Duration};

use sanic_core::{repo::RepoName, run::Lost};
use sanic_github::ApiError;
use sanic_runner::{
    extra::{Extras, Owner},
    review::{BackAt, GivenBack},
};
use sanic_store::SessionCheckout;
use serde_json::Value;
use tokio::time::Instant;
use tracing::{info, warn};

use super::{Access, Allowed, Grant, Judged, MAX_CHECKOUTS, Refusal, Wanted, lock, rfc3339};

/// How long a run waits for all of it before its agent starts, or half the
/// run's own limit if that's less. Fetches go on after it, as for a call.
const BACK_LIMIT: Duration = Duration::from_mins(5);

/// Which commit of a branch or PR to check out, and who for.
#[derive(Clone, Copy)]
pub(super) enum Which<'a> {
    /// The latest, which an agent asks for.
    Asked,
    /// The latest, for a session that had an earlier one.
    Latest,
    /// The one a session had.
    Recorded(&'a SessionCheckout),
}

impl Which<'_> {
    /// Only what an agent asks for counts towards what it may have.
    pub(super) fn counts(self) -> bool {
        matches!(self, Self::Asked)
    }
}

impl Access {
    /// Gives run `run`'s agent, which hasn't started, what its session `had`,
    /// newest first: the latest of each, or else the commits it had, up to as
    /// many as an agent may ask for beside the profile's own reference
    /// repositories, with word of any more. Fails if the session had anything
    /// the run may no longer have at all, whatever name it goes by now, for it
    /// may quote that, or if GitHub didn't say. The run mustn't go on then with
    /// what it's been given.
    pub async fn give_back(
        &self,
        run: i64,
        had: &[SessionCheckout],
        latest: bool,
    ) -> Result<Vec<GivenBack>, NotBack> {
        let Some(running) = lock(&self.runs).get(&run).cloned() else {
            return Ok(none_given_back(&self.extras, had, &[], NO_TOOLS));
        };
        let back = self.back(&running.grant, had, latest, false).await;
        match back.map_err(NotBack::Unanswered)? {
            (given, None) => Ok(given),
            (_, Some(lost)) => Err(NotBack::Lost(lost)),
        }
    }

    /// [`Access::give_back`] for `grant`, with what it may no longer have at
    /// all. That ends it there and then, unless it's to `go_on` with the rest.
    pub(super) async fn back(
        &self,
        grant: &Grant,
        had: &[SessionCheckout],
        latest: bool,
        go_on: bool,
    ) -> Result<(Vec<GivenBack>, Option<Lost>), ApiError> {
        // All of them before any is where the agent could read it, those that
        // it won't get back included.
        let repos: Vec<_> = had.iter().map(|had| had.repo.clone()).collect();
        let Judged {
            each: allowed,
            unanswered,
        } = self.allowed_all(grant, &repos).await?;
        let is_own = |(had, allowed): (&SessionCheckout, &Result<Allowed, Refusal>)| {
            let named = allowed.as_ref().is_ok_and(|allowed| allowed.named);
            named || grant.terms.references.contains(&had.repo)
        };
        let over = over(had, had.iter().zip(&allowed).map(is_own));
        let mut lost = Vec::new();
        note_lost(
            &mut lost,
            had,
            allowed.iter().map(|allowed| allowed.as_ref().err()),
        );
        if !lost.is_empty() && !go_on {
            return Ok((Vec::new(), Some(Lost::Dirs(lost))));
        }
        // One that goes on is told of those as of any it doesn't get.
        if let Some(err) = unanswered.filter(|_| !go_on) {
            return Err(err);
        }
        let until = Instant::now() + BACK_LIMIT.min(grant.terms.timeout / 2);
        let given = had
            .iter()
            .zip(allowed)
            .zip(&over)
            .map(|((had, allowed), over)| {
                let which = if latest {
                    Which::Latest
                } else {
                    Which::Recorded(had)
                };
                async move {
                    if *over {
                        return Err(Refusal::new("not_given_back", OVER));
                    }
                    let given = match allowed {
                        Ok(allowed) => self.one_back(grant, had, &allowed, which, until).await,
                        Err(refusal) => Err(refusal),
                    };
                    self.record_back(grant, had, &given);
                    given
                }
            });
        let given = all(given.collect()).await;
        // One can be renamed or made private meanwhile.
        note_lost(
            &mut lost,
            had,
            given.iter().map(|given| given.as_ref().err()),
        );
        let back = had.iter().zip(given).zip(over).map(|((had, given), over)| {
            let now = given.map(|given| at(&had.repo, &given));
            let now = now.map_err(|refusal| refusal.message);
            given_back(&self.extras, had, now, over)
        });
        let lost = (!lost.is_empty()).then_some(Lost::Dirs(lost));
        Ok((back.collect(), lost))
    }

    async fn one_back(
        &self,
        grant: &Grant,
        had: &SessionCheckout,
        allowed: &Allowed,
        which: Which<'_>,
        until: Instant,
    ) -> Result<Value, Refusal> {
        let wanted = Wanted {
            repo: allowed.repo.clone(),
            pr: had.pr,
        };
        let left = until.saturating_duration_since(Instant::now());
        self.check_out(grant, allowed, &wanted, which, left).await
    }

    /// Puts on the run's record why its agent didn't get back what it `had`,
    /// or not the latest. What it did get is there already.
    fn record_back(&self, grant: &Grant, had: &SessionCheckout, given: &Result<Value, Refusal>) {
        let url = grant.terms.key.url();
        let asked = Wanted {
            repo: had.repo.clone(),
            pr: had.pr,
        };
        let asked = asked.url();
        let error = match given {
            Ok(given) => {
                info!(%url, asked, commit = %given["commit"], "gave a session back a checkout");
                given["stale"].as_str().map(|_| "stale".to_owned())
            }
            Err(refusal) => {
                let Refusal { code, detail, .. } = refusal;
                info!(%url, asked, code, detail, "didn't give a session back a checkout");
                Some(refusal.recorded())
            }
        };
        let Some(error) = error else { return };
        let now = rfc3339(self.clock.now());
        let store = lock(&self.store);
        let recorded = store.record_checkout_error(grant.by, &had.repo, had.pr, &now, &error, true);
        if let Err(err) = recorded {
            warn!(%url, "recording what a session wasn't given back failed: {err:?}");
        }
    }
}

/// Why a run can't go on in its session.
#[derive(Debug)]
pub enum NotBack {
    /// It had what the run may not.
    Lost(Lost),
    /// GitHub didn't say whether it did.
    Unanswered(ApiError),
}

/// Why a run without the tools isn't given anything back.
pub const NO_TOOLS: &str = "This run can't get other repositories.";

/// Why a session isn't given back what it had before as much as it is.
const OVER: &str = "The session had more than is given back, and this is older.";

/// Which of what a session `had`, newest first, are more than are given back.
/// The default branches of the profile's own, by `own`, never are: a run may
/// have got those beside what it may ask for.
fn over(had: &[SessionCheckout], own: impl Iterator<Item = bool>) -> Vec<bool> {
    let mut others = 0;
    had.iter()
        .zip(own)
        .map(|(had, own)| {
            let own = own && had.pr.is_none();
            others += usize::from(!own);
            !own && others > MAX_CHECKOUTS
        })
        .collect()
}

/// What a session `had`, under a profile with these `references`, for an agent
/// that can't be given any of it, which `why` tells it.
pub fn none_given_back(
    extras: &Extras,
    had: &[SessionCheckout],
    references: &[RepoName],
    why: &str,
) -> Vec<GivenBack> {
    let own = had.iter().map(|had| references.contains(&had.repo));
    had.iter()
        .zip(over(had, own))
        .map(|(had, over)| {
            let why = if over { OVER } else { why };
            given_back(extras, had, Err(why.to_owned()), over)
        })
        .collect()
}

/// Adds to `lost` each of `had` that its refusal, among `refused`, says the
/// profile doesn't reach, or may be private.
fn note_lost<'a>(
    lost: &mut Vec<String>,
    had: &[SessionCheckout],
    refused: impl Iterator<Item = Option<&'a Refusal>>,
) {
    for (had, refused) in had.iter().zip(refused) {
        let gone = refused.is_some_and(|r| ["not_in_reach", "not_available"].contains(&&*r.code));
        let repo = had.repo.to_string();
        if gone && !lost.contains(&repo) {
            lost.push(repo);
        }
    }
}

fn given_back(
    extras: &Extras,
    had: &SessionCheckout,
    now: Result<BackAt, String>,
    over: bool,
) -> GivenBack {
    let SessionCheckout { repo, pr, at, .. } = had;
    let owner = if had.in_chat {
        Owner::Chat(had.run)
    } else {
        Owner::Run(had.run)
    };
    let diff = pr.zip(had.base.as_ref());
    GivenBack {
        repo: repo.clone(),
        pr: *pr,
        commit: at.commit.clone(),
        path: extras.path(owner, repo, &at.commit),
        diff: diff.map(|(pr, base)| extras.diff_path(owner, repo, pr, &at.commit, base)),
        now,
        over,
    }
}

/// Where an answer to a call says that `repo` is.
fn at(repo: &RepoName, given: &Value) -> BackAt {
    let text = |field: &str| given[field].as_str().map(ToOwned::to_owned);
    BackAt {
        repo: text("repo")
            .and_then(|repo| RepoName::parse(&repo).ok())
            .unwrap_or_else(|| repo.clone()),
        commit: text("commit").unwrap_or_default(),
        path: text("path").map(PathBuf::from),
        diff: text("diff_path").map(PathBuf::from),
        author: text("author"),
        stale: given["stale"].is_string(),
    }
}

/// What each of `futures` comes to, all of them going at once. Dropping this
/// drops them there and then, unlike tasks.
async fn all<T>(futures: Vec<impl Future<Output = T>>) -> Vec<T> {
    let mut waiting: Vec<(Pin<Box<_>>, Option<T>)> =
        futures.into_iter().map(|f| (Box::pin(f), None)).collect();
    std::future::poll_fn(|cx| {
        let mut left = false;
        for (future, came_to) in &mut waiting {
            if came_to.is_none() {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => *came_to = Some(value),
                    Poll::Pending => left = true,
                }
            }
        }
        if left { Poll::Pending } else { Poll::Ready(()) }
    })
    .await;
    waiting.into_iter().filter_map(|(_, value)| value).collect()
}
