//! Which repositories an agent may be given beside a PR whose reviews
//! anyone can read: see "PRs in public repositories" in `docs/DESIGN.md`.

use std::{collections::HashMap, pin::Pin, time::Duration};

use color_eyre::eyre::{Report, Result, eyre};
use sanic_core::{
    pr::PrKey,
    repo::{RepoName, Visibility},
};
use sanic_github::{
    ApiError, CODE_SEARCH, Client, CodePage, CodeScope, CodeText, MAX_VISIBILITIES, PublicRepos,
    Quota, SeenPull, SeenRepo,
};
use sanic_runner::review::AgentProfile;

/// How long GitHub has to answer one lookup.
const LOOK_LIMIT: Duration = Duration::from_secs(30);

/// What a lookup of some repositories comes to: what each is, or `None` for one GitHub doesn't show the token or can't answer for.
pub type Looked<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<Option<SeenRepo>>, ApiError>> + Send + 'a>>;

/// Looks repositories' visibility up; a trait so tests can fake GitHub.
pub trait Visibilities: Send + Sync {
    /// Looks each of `repos` up, answering in order.
    fn look<'a>(&'a self, repos: &'a [RepoName]) -> Looked<'a>;
}

impl Visibilities for Client {
    fn look<'a>(&'a self, repos: &'a [RepoName]) -> Looked<'a> {
        Box::pin(async move {
            let mut found = Vec::with_capacity(repos.len());
            for repos in repos.chunks(MAX_VISIBILITIES) {
                found.extend(self.repo_visibilities(repos).await?);
            }
            Ok(found)
        })
    }
}

/// Those of `known`, names that repositories were found by, that are of the one
/// that goes by either of `names`, the second of them GitHub's for it now.
/// `look` asks GitHub about the rest, if there are any.
pub(crate) async fn names_of(
    known: Vec<RepoName>,
    names: [&RepoName; 2],
    look: impl AsyncFnOnce(&[RepoName]) -> Result<Vec<Option<SeenRepo>>, ApiError>,
) -> Result<Vec<RepoName>, ApiError> {
    let (mut same, others): (Vec<_>, Vec<_>) =
        known.into_iter().partition(|repo| names.contains(&repo));
    if !others.is_empty() {
        let looked = look(&others).await?;
        let called = |seen: &Option<SeenRepo>| seen.as_ref().is_some_and(|s| s.repo == *names[1]);
        let renamed = others.into_iter().zip(looked).filter(|(_, s)| called(s));
        same.extend(renamed.map(|(repo, _)| repo));
    }
    Ok(same)
}

/// `key` by each name of its repository that `known` has. Either may be from
/// before a rename. Nothing is asked with nothing `known`.
pub(crate) async fn known_as(
    key: &PrKey,
    known: Vec<RepoName>,
    github: &dyn Visibilities,
) -> Result<Vec<PrKey>> {
    if known.is_empty() {
        return Ok(Vec::new());
    }
    let asking = async {
        let own = github.look(std::slice::from_ref(&key.repo)).await?;
        let own = own.into_iter().next().flatten();
        let own = own.ok_or_else(|| eyre!("it doesn't know {}", key.repo))?;
        let look = async |others: &[RepoName]| github.look(others).await;
        Ok::<_, Report>(names_of(known, [&key.repo, &own.repo], look).await?)
    };
    let names = tokio::time::timeout(LOOK_LIMIT, asking)
        .await
        .map_err(|_| eyre!("GitHub didn't answer in time"))??;
    let number = key.number;
    let keys = names.into_iter().map(|repo| PrKey { repo, number });
    Ok(keys.collect())
}

/// What a lookup of a PR's head comes to, `None` for a PR GitHub doesn't show
/// the token.
pub type Pulled<'a> = Pin<Box<dyn Future<Output = Result<Option<SeenPull>, ApiError>> + Send + 'a>>;

/// What a lookup of an owner's public repositories comes to.
pub type Listed<'a> = Pin<Box<dyn Future<Output = Result<PublicRepos, ApiError>> + Send + 'a>>;

/// What a code search comes to, `None` for one GitHub won't run.
pub type Searched<'a> =
    Pin<Box<dyn Future<Output = Result<Option<CodePage>, ApiError>> + Send + 'a>>;

/// What a running agent's requests are checked against, and code search.
pub trait Lookups: Visibilities {
    fn pull<'a>(&'a self, key: &'a PrKey) -> Pulled<'a>;

    /// The public repositories of an org or user.
    fn public_repos<'a>(&'a self, owner: &'a str) -> Listed<'a>;

    /// A page of what matches `text` in `scopes`.
    fn search<'a>(&'a self, text: &'a CodeText, scopes: &'a [CodeScope], page: u32)
    -> Searched<'a>;

    /// What's left of the limit on code searches, as last answered.
    fn searches_left(&self) -> Option<Quota>;
}

impl Lookups for Client {
    fn pull<'a>(&'a self, key: &'a PrKey) -> Pulled<'a> {
        Box::pin(self.pull_head(key))
    }

    fn public_repos<'a>(&'a self, owner: &'a str) -> Listed<'a> {
        Box::pin(self.public_repos(owner))
    }

    fn search<'a>(
        &'a self,
        text: &'a CodeText,
        scopes: &'a [CodeScope],
        page: u32,
    ) -> Searched<'a> {
        Box::pin(self.search_code(text, scopes, page))
    }

    fn searches_left(&self) -> Option<Quota> {
        self.budget().quota(CODE_SEARCH)
    }
}

/// What narrowing a profile to what a PR's readers may see came to.
#[derive(Debug, Default)]
pub struct Narrowed {
    /// What was found, to record; `None` where GitHub didn't say.
    pub looked: Vec<(RepoName, Option<Visibility>)>,
    /// Why the lookup failed as a whole, if it did, so all of it is a guess.
    pub failed: Option<ApiError>,
    /// Whether any repository besides the PR's own went by the answer.
    /// Otherwise it only decides what the agent is told it can ask for.
    pub at_stake: bool,
}

/// Narrows `profile` to what an agent for the PR `key` may be given, if
/// that's less than its reach: public repositories only, unless the PR's own
/// is private. `others` are the repositories in play besides that: only they
/// are looked up. Nothing is with none, unless the agent can ask for more.
/// Without an answer the PR's counts as public and any other as private.
///
/// One of `others` that the profile doesn't name itself, so that only a
/// session has read, is `gone` if it goes by a name out of reach now. A
/// profile that lifts the rule looks only those up.
pub async fn narrow(
    profile: &mut AgentProfile,
    key: &PrKey,
    others: &[RepoName],
    github: Option<&dyn Visibilities>,
) -> Narrowed {
    let own = &key.repo;
    let mut repos = vec![own.clone()];
    for repo in others {
        // One out of reach is already.
        if !repos.contains(repo) && profile.reach.covers(repo) {
            repos.push(repo.clone());
        }
    }
    let read_only_before = |repo: &RepoName| repo != own && !profile.reference_repos.contains(repo);
    let read_before: Vec<_> = repos
        .iter()
        .filter(|r| read_only_before(r))
        .cloned()
        .collect();
    let reach = profile.reach.clone();
    let lifted = profile.private_reach_from_public;
    if lifted {
        profile.narrow(own, &HashMap::new());
        if read_before.is_empty() {
            return Narrowed::default();
        }
        repos.clone_from(&read_before);
    }
    let at_stake = lifted || repos.len() > 1;
    if !(at_stake || profile.agent_github) {
        return Narrowed::default();
    }
    let found = match github {
        Some(github) => match tokio::time::timeout(LOOK_LIMIT, github.look(&repos)).await {
            Ok(found) => found,
            Err(_) => Err(eyre!("GitHub didn't answer in time").into()),
        },
        None => Err(eyre!("there's no GitHub to ask").into()),
    };
    let (found, failed) = match found {
        Ok(found) => (found, None),
        Err(err) => (Vec::new(), Some(err)),
    };
    let mut found = found.into_iter();
    let looked: Vec<_> = repos
        .into_iter()
        .map(|repo| (repo, found.next().flatten()))
        .collect();
    profile.gone = looked
        .iter()
        .filter(|(repo, seen)| {
            let elsewhere = seen.as_ref().is_some_and(|seen| !reach.covers(&seen.repo));
            read_before.contains(repo) && (elsewhere || failed.is_some())
        })
        .map(|(repo, _)| repo.clone())
        .collect();
    let looked: Vec<_> = looked
        .into_iter()
        .map(|(repo, seen)| (repo, seen.map(|seen| seen.visibility)))
        .collect();
    if lifted {
        return Narrowed {
            looked,
            failed,
            at_stake,
        };
    }
    let known: HashMap<_, _> = looked
        .iter()
        .filter_map(|(repo, found)| Some((repo.clone(), (*found)?)))
        .collect();
    profile.narrow(own, &known);
    Narrowed {
        looked,
        failed,
        at_stake,
    }
}

#[cfg(test)]
pub mod tests {
    use std::{
        path::Path,
        sync::atomic::{AtomicU32, Ordering},
    };

    use sanic_core::config::Config;
    use sanic_runner::vcs::VcsResolver;

    use super::*;

    /// Answers with these, and nothing for others, or fails.
    pub struct Fake(pub Option<HashMap<RepoName, Visibility>>);

    impl Visibilities for Fake {
        fn look<'a>(&'a self, repos: &'a [RepoName]) -> Looked<'a> {
            Box::pin(async move {
                let known = self.0.as_ref().ok_or_else(|| eyre!("GitHub is down"))?;
                let seen = |repo: &RepoName| {
                    let (repo, visibility) = (repo.clone(), *known.get(repo)?);
                    Some(SeenRepo { repo, visibility })
                };
                Ok(repos.iter().map(seen).collect())
            })
        }
    }

    /// Fails this many times, then answers as [`Fake`].
    pub struct Flaky(pub AtomicU32, pub Fake);

    impl Visibilities for Flaky {
        fn look<'a>(&'a self, repos: &'a [RepoName]) -> Looked<'a> {
            let left = |left: u32| left.checked_sub(1);
            if self
                .0
                .try_update(Ordering::SeqCst, Ordering::SeqCst, left)
                .is_ok()
            {
                return Box::pin(async { Err(eyre!("GitHub hiccuped").into()) });
            }
            self.1.look(repos)
        }
    }

    fn repo(name: &str) -> RepoName {
        RepoName::new("sanic", name)
    }

    /// A profile that names `own`, `open` and `closed`, narrowed for a PR in
    /// `own` with `read` in its session: what it keeps, what's withheld and
    /// what was looked up.
    async fn narrowed(
        extra: &str,
        read: &[RepoName],
        github: Option<&Fake>,
    ) -> (AgentProfile, Narrowed) {
        let config = Config::parse(
            &format!(
                "[profile.p]\nreach = [\"sanic\"]\n{extra}repos = [{{ github = \"sanic/own\" }}, \
                 {{ github = \"sanic/open\" }}, {{ github = \"sanic/closed\" }}]\n"
            ),
            Path::new("/"),
            &VcsResolver,
        )
        .unwrap();
        let mut profile = AgentProfile::from(&config.profiles[0]);
        let mut others = profile.reference_repos.clone();
        others.extend_from_slice(read);
        let key = PrKey {
            repo: repo("own"),
            number: 7,
        };
        let github = github.map(|github| github as &dyn Visibilities);
        let narrowed = narrow(&mut profile, &key, &others, github).await;
        (profile, narrowed)
    }

    fn known(own: Visibility) -> Fake {
        Fake(Some(HashMap::from([
            (repo("own"), own),
            (repo("open"), Visibility::Public),
            (repo("closed"), Visibility::Private),
        ])))
    }

    #[tokio::test]
    async fn a_private_prs_profile_keeps_everything() {
        let (profile, narrowed) = narrowed("", &[], Some(&known(Visibility::Private))).await;
        assert_eq!(
            profile.reference_repos,
            [repo("own"), repo("open"), repo("closed")]
        );
        assert!(profile.withheld.is_empty() && narrowed.failed.is_none());
        assert!(profile.reach.covers(&repo("never-looked-up")));
    }

    #[tokio::test]
    async fn a_public_prs_profile_keeps_public_repositories_and_its_own() {
        let read = repo("read-before");
        let (profile, narrowed) = narrowed(
            "",
            std::slice::from_ref(&read),
            Some(&known(Visibility::Public)),
        )
        .await;
        assert_eq!(profile.reference_repos, [repo("own"), repo("open")]);
        assert_eq!(profile.withheld, [repo("closed")]);
        // What a session read counts too, and one GitHub doesn't know is
        // private.
        assert!(!profile.reach.covers(&read));
        assert_eq!(narrowed.looked.last(), Some(&(read, None)));
        assert!(narrowed.failed.is_none());
    }

    #[tokio::test]
    async fn without_an_answer_only_the_prs_own_repository_is_kept() {
        for github in [None, Some(&Fake(None))] {
            let (profile, narrowed) = narrowed("", &[], github).await;
            assert_eq!(profile.reference_repos, [repo("own")]);
            assert_eq!(profile.withheld, [repo("open"), repo("closed")]);
            assert!(narrowed.failed.is_some());
        }
    }

    /// With nothing to give but the PR's own repository, whether the profile's
    /// others may be named still goes by who can read the review.
    #[tokio::test]
    async fn reach_is_named_only_where_its_known_who_reads_the_review() {
        let named = async |extra: &str, github: Option<&Fake>| {
            let config = format!(
                "[profile.p]\nreach = [\"chaos/secret-rings\"]\n{extra}\
                 repos = [{{ github = \"sanic/own\" }}]\n"
            );
            let config = Config::parse(&config, Path::new("/"), &VcsResolver).unwrap();
            let mut profile = AgentProfile::from(&config.profiles[0]);
            let others = profile.reference_repos.clone();
            let key = PrKey {
                repo: repo("own"),
                number: 7,
            };
            let github = github.map(|github| github as &dyn Visibilities);
            let narrowed = narrow(&mut profile, &key, &others, github).await;
            assert!(!narrowed.at_stake);
            (profile.reach.named().is_some(), narrowed.looked.len())
        };
        let (public, private) = (known(Visibility::Public), known(Visibility::Private));
        let lifted = "private_reach_from_public = true\n";
        assert_eq!(named("", Some(&public)).await, (false, 1));
        assert_eq!(named("", Some(&private)).await, (true, 1));
        assert_eq!(named("", Some(&Fake(None))).await, (false, 1));
        assert_eq!(named("", None).await, (false, 1));
        assert_eq!(named(lifted, Some(&public)).await, (true, 0));
        let off = "agent_github = false\n";
        assert_eq!(named(off, Some(&private)).await, (false, 0));
    }

    /// Says that `sanic/read` is `chaos/read` now.
    struct Transferred;

    impl Visibilities for Transferred {
        fn look<'a>(&'a self, repos: &'a [RepoName]) -> Looked<'a> {
            Box::pin(async move {
                let seen = |asked: &RepoName| {
                    let moved = *asked == repo("read");
                    Some(SeenRepo {
                        repo: if moved {
                            RepoName::new("chaos", "read")
                        } else {
                            asked.clone()
                        },
                        visibility: Visibility::Private,
                    })
                };
                Ok(repos.iter().map(seen).collect())
            })
        }
    }

    /// Not all a session read is given back, where it's checked too: what a
    /// search found isn't, nor anything where agents can't ask.
    #[tokio::test]
    async fn what_a_session_read_is_lost_once_its_name_is_out_of_reach() {
        use sanic_core::run::{Given, Lost};

        let lifted = "private_reach_from_public = true\n";
        let off = "agent_github = false\n";
        for rule in ["", lifted, off, &format!("{lifted}{off}")] {
            let toml = format!(
                "[profile.p]\nreach = [\"sanic\"]\n{rule}\
                 repos = [{{ github = \"sanic/own\" }}]\n"
            );
            let config = Config::parse(&toml, Path::new("/"), &VcsResolver).unwrap();
            let key = PrKey {
                repo: repo("own"),
                number: 7,
            };
            let lost = async |read: &str, github: &dyn Visibilities| {
                let mut profile = AgentProfile::from(&config.profiles[0]);
                let given = Given {
                    repos: vec![repo(read)],
                    read_paths: vec![],
                };
                narrow(&mut profile, &key, &given.repos, Some(github)).await;
                profile.lost(Some(&given))
            };
            let gone = Some(Lost::Dirs(vec!["sanic/read".into()]));
            assert_eq!(lost("read", &Transferred).await, gone, "{rule}");
            assert_eq!(lost("kept", &Transferred).await, None, "{rule}");
            // Not known isn't kept.
            assert_eq!(lost("read", &Fake(None)).await, gone, "{rule}");
        }
    }

    #[tokio::test]
    async fn a_profile_that_lifts_the_rule_asks_nothing() {
        let lifted = "private_reach_from_public = true\n";
        let (profile, narrowed) = narrowed(lifted, &[], Some(&known(Visibility::Public))).await;
        assert_eq!(profile.reference_repos.len(), 3);
        assert!(narrowed.looked.is_empty() && narrowed.failed.is_none());
    }
}
