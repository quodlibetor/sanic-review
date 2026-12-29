//! Which repositories an agent may be given beside a PR whose reviews
//! anyone can read: see "PRs in public repositories" in `docs/DESIGN.md`.

use std::{collections::HashMap, pin::Pin, time::Duration};

use color_eyre::eyre::{Report, Result, eyre};
use sanic_core::{
    config::{Reach, Scope},
    pr::PrKey,
    repo::{RepoName, Visibility},
};
use sanic_github::{
    ApiError, CODE_SEARCH, Client, CodePage, CodeScope, CodeText, MAX_VISIBILITIES, PublicRepos,
    Quota, SeenPull, SeenRepo,
};
use sanic_runner::{prompt::MAX_NAMED, review::AgentProfile};
use tracing::debug;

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

/// Whether a profile that reaches `reach` and names `own` itself still reaches
/// what it reached as `repo`, which GitHub calls `now`. One it names itself
/// stays, whatever it's called; who may see it is another question.
pub(crate) fn still_reaches(
    reach: &Reach,
    own: &[RepoName],
    repo: &RepoName,
    now: &RepoName,
) -> bool {
    own.contains(repo) || reach.covers(now)
}

/// What narrowing a profile to what a PR's readers may see came to.
#[derive(Debug, Default)]
pub struct Narrowed {
    /// What was found, to record; `None` where GitHub didn't say.
    pub looked: Vec<(RepoName, Option<Visibility>)>,
    /// Why the lookup failed as a whole, if it did, so all of it is a guess.
    pub failed: Option<ApiError>,
    /// Whether any repository besides the PR's own, or a data tool, went by the
    /// answer.
    /// Otherwise it only decides what the agent is told it can ask for.
    pub at_stake: bool,
}

impl Narrowed {
    /// Whether GitHub was asked and answered. It isn't asked what nothing goes
    /// by.
    pub fn answered(&self) -> bool {
        self.failed.is_none() && !self.looked.is_empty()
    }
}

/// Narrows `profile` to what an agent for the PR `key` may be given, if
/// that's less than its reach: public repositories only, unless the PR's own
/// is private. `others` are the repositories in play besides that: only they
/// are looked up. Nothing is with none, unless the agent can ask for more.
/// Without an answer the PR's counts as public and any other as private.
///
/// It keeps its data tools only if GitHub says that the PR's own repository is
/// private, whatever else it lifts.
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
    let mut narrowed = narrow_reach(profile, key, others, github).await;
    if profile.data_tools.is_empty() {
        return narrowed;
    }
    narrowed.at_stake = true;
    let own = &key.repo;
    if narrowed.failed.is_none() && !narrowed.looked.iter().any(|(repo, _)| repo == own) {
        let found = match github {
            Some(github) => {
                tokio::time::timeout(LOOK_LIMIT, github.look(std::slice::from_ref(own)))
                    .await
                    .unwrap_or_else(|_| Err(eyre!("GitHub didn't answer in time").into()))
            }
            None => Err(eyre!("there's no GitHub to ask").into()),
        };
        match found {
            Ok(found) => {
                let found = found.into_iter().next().flatten();
                let found = found.map(|seen| seen.visibility);
                narrowed.looked.push((own.clone(), found));
            }
            Err(err) => narrowed.failed = Some(err),
        }
    }
    let private = (own.clone(), Some(Visibility::Private));
    if narrowed.failed.is_some() || !narrowed.looked.contains(&private) {
        profile.data_tools.clear();
    }
    narrowed
}

/// [`narrow`], but for the data tools.
async fn narrow_reach(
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
    let deadline = tokio::time::Instant::now() + LOOK_LIMIT;
    let look = async |repos: &[RepoName]| match github {
        Some(github) => match tokio::time::timeout_at(deadline, github.look(repos)).await {
            Ok(found) => found,
            Err(_) => Err(eyre!("GitHub didn't answer in time").into()),
        },
        None => Err(eyre!("there's no GitHub to ask").into()),
    };
    let (found, failed) = match look(&repos).await {
        Ok(found) => (found, None),
        Err(err) => (Vec::new(), Some(err)),
    };
    // Only to name them, so it's asked once what the review may read is known,
    // in what's left of the time, and an agent does without what it can't tell.
    // For a private PR all are named anyway.
    let private = |seen: &SeenRepo| seen.visibility == Visibility::Private;
    let mut to_name = to_name(profile, &repos);
    if failed.is_some() || found.first().and_then(Option::as_ref).is_some_and(private) {
        to_name.clear();
    }
    let names = if to_name.is_empty() {
        Vec::new()
    } else {
        look(&to_name).await.unwrap_or_else(|err| {
            debug!(
                url = key.url(),
                "looking up repositories to name failed: {err}"
            );
            Vec::new()
        })
    };
    let mut found = found.into_iter();
    let looked: Vec<_> = repos
        .into_iter()
        .map(|repo| (repo, found.next().flatten()))
        .collect();
    let kept = &profile.reference_repos;
    profile.gone = looked
        .iter()
        .filter(|(repo, seen)| {
            let elsewhere = |seen: &SeenRepo| !still_reaches(&reach, kept, repo, &seen.repo);
            read_before.contains(repo) && (failed.is_some() || seen.as_ref().is_some_and(elsewhere))
        })
        .map(|(repo, _)| repo.clone())
        .collect();
    let public_now: Vec<_> = looked
        .iter()
        .map(|(repo, seen)| (repo, seen.clone()))
        .chain(to_name.iter().zip(names))
        .filter_map(|(repo, seen)| Some((repo, seen?)))
        .filter(|(repo, seen)| seen.repo == **repo && seen.visibility == Visibility::Public)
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
    profile.reach = std::mem::take(&mut profile.reach).naming(public_now);
    Narrowed {
        looked,
        failed,
        at_stake,
    }
}

/// The repositories that `profile` names to look up besides `others`, so that
/// its agent can be told which of them it can ask for: none if it can't ask, or
/// if the rule is lifted, and only as many as it would be told.
fn to_name(profile: &AgentProfile, others: &[RepoName]) -> Vec<RepoName> {
    let mut names = Vec::new();
    if !profile.agent_github || profile.private_reach_from_public {
        return names;
    }
    for scope in profile.reach.scopes() {
        // `repos` in the config isn't held to GitHub's characters.
        let entry = match scope {
            Scope::Repo(repo) => RepoName::parse_strict(&repo.to_string()),
            Scope::Org(_) => None,
        };
        names.extend(entry.filter(|repo| !others.contains(repo) && !names.contains(repo)));
    }
    names.truncate(MAX_NAMED);
    names
}

#[cfg(test)]
pub mod tests {
    use std::{
        path::Path,
        sync::atomic::{AtomicU32, Ordering},
    };

    use sanic_core::config::Config;
    use sanic_github::Token;
    use sanic_runner::{
        prompt::{ChatAsks, chat_environment},
        vcs::VcsResolver,
    };
    use serde_json::{Value, json};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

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
        assert!(profile.withheld.is_empty() && narrowed.answered());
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
            assert!(narrowed.failed.is_some() && !narrowed.answered());
        }
        // There was nothing to ask.
        let lifted = "private_reach_from_public = true\n";
        let (_, narrowed) = narrowed(lifted, &[], Some(&known(Visibility::Public))).await;
        assert!(narrowed.failed.is_none() && !narrowed.answered());
    }

    /// Only GitHub's word that a managed user's repository is private gives a
    /// PR in it the profile's private ones.
    #[tokio::test]
    async fn a_managed_users_pr_has_the_reach_github_says_it_may() {
        let own = |visibility: &str| {
            json!({ "data": {
                "p0": { "nameWithOwner": "jane_acme/own", "visibility": visibility },
                "p1": { "nameWithOwner": "sanic/closed", "visibility": "PRIVATE" },
            } })
        };
        let not_found = json!({
            "data": {
                "p0": null,
                "p1": { "nameWithOwner": "sanic/closed", "visibility": "PRIVATE" },
            },
            "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a Repository",
                         "path": ["p0"] }]
        });
        let error = json!({ "data": Value::Null, "errors": [{ "message": "boom" }] });
        let closed = repo("closed");
        for (case, answer, whole, fails) in [
            ("public", own("PUBLIC"), false, false),
            ("not found", not_found, false, false),
            ("error", error, false, true),
            ("private", own("PRIVATE"), true, false),
        ] {
            let server = MockServer::start().await;
            Mock::given(matchers::path("/graphql"))
                .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                .mount(&server)
                .await;
            let github = Client::new(&server.uri(), Token::new("t0ken".into())).unwrap();
            let toml =
                "[profile.p]\nreach = [\"sanic\"]\nrepos = [{ github = \"sanic/closed\" }]\n";
            let config = Config::parse(toml, Path::new("/"), &VcsResolver).unwrap();
            let mut profile = AgentProfile::from(&config.profiles[0]);
            let others = profile.reference_repos.clone();
            let key = PrKey {
                repo: RepoName::new("jane_acme", "own"),
                number: 7,
            };
            let narrowed = narrow(&mut profile, &key, &others, Some(&github)).await;
            assert_eq!(narrowed.failed.is_some(), fails, "{case}");
            assert_eq!(profile.reference_repos.contains(&closed), whole, "{case}");
            assert_eq!(profile.withheld.contains(&closed), !whole, "{case}");
            assert_eq!(profile.reach.covers(&closed), whole, "{case}");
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
            (
                profile.reach.named().is_some_and(|named| named.whole),
                narrowed.looked.len(),
            )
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

    /// On a public PR, only what GitHub has just said is public, by its name
    /// now, and no org that this alone would tell of.
    #[tokio::test]
    async fn only_public_repositories_are_named_to_a_public_prs_agent() {
        struct Renaming(Fake);
        impl Visibilities for Renaming {
            fn look<'a>(&'a self, repos: &'a [RepoName]) -> Looked<'a> {
                Box::pin(async move {
                    let mut seen = self.0.look(repos).await?;
                    for seen in seen.iter_mut().flatten() {
                        if seen.repo.name == "older" {
                            seen.repo.name = "newer".into();
                        }
                    }
                    Ok(seen)
                })
            }
        }
        let named = async |own: Visibility, down: bool| {
            let toml = "[profile.p]\nreach = [\"sanic\", \"mobius\", \"chaos\", \"chaos/rings\", \
                        \"chaos/secret\", \"eggman/hidden\", \"eggman\", \"chaos/older\", \
                        \"chaos/absent\"]\nrepos = [{ github = \"sanic/own\" }]\n";
            let config = Config::parse(toml, Path::new("/"), &VcsResolver).unwrap();
            let mut profile = AgentProfile::from(&config.profiles[0]);
            let others = profile.reference_repos.clone();
            let key = PrKey {
                repo: repo("own"),
                number: 7,
            };
            let chaos = |name: &str| RepoName::new("chaos", name);
            let known = HashMap::from([
                (repo("own"), own),
                (chaos("rings"), Visibility::Public),
                (chaos("older"), Visibility::Public),
                (chaos("secret"), Visibility::Private),
                (RepoName::new("eggman", "hidden"), Visibility::Private),
            ]);
            let github = Renaming(Fake((!down).then_some(known)));
            let narrowed = narrow(&mut profile, &key, &others, Some(&github)).await;
            // What's looked up only for its name isn't given by it.
            assert_eq!(narrowed.looked.len(), 1);
            assert!(!narrowed.at_stake);
            let named = profile.reach.named().unwrap();
            let repos: Vec<_> = named.repos.iter().map(ToString::to_string).collect();
            let owners: Vec<_> = named.owners.iter().map(ToString::to_string).collect();
            let prompt = chat_environment(&ChatAsks::Searches, &[], &profile.reach);
            for name in ["secret", "eggman", "older", "newer", "absent", "mobius"] {
                assert_eq!(
                    prompt.contains(name),
                    named.whole && name != "newer",
                    "{name}"
                );
            }
            assert_eq!(prompt.contains("There may be others."), !named.whole);
            (repos, owners, named.whole)
        };
        let rings = vec!["chaos/rings".to_owned()];
        let owners = vec!["sanic".to_owned(), "chaos".to_owned()];
        assert_eq!(
            named(Visibility::Public, false).await,
            (rings, owners, false)
        );
        let (repos, owners, whole) = named(Visibility::Private, false).await;
        assert_eq!((repos.len(), owners.len(), whole), (6, 4, true));
        let (repos, owners, whole) = named(Visibility::Public, true).await;
        assert!(repos.is_empty() && !whole);
        assert_eq!(owners, ["sanic"]);
    }

    /// Fails, or never answers, when asked of anything in `chaos`.
    struct Partly {
        github: Fake,
        hangs: bool,
    }

    impl Visibilities for Partly {
        fn look<'a>(&'a self, repos: &'a [RepoName]) -> Looked<'a> {
            Box::pin(async move {
                if !repos.iter().any(|repo| repo.owner == "chaos") {
                    return self.github.look(repos).await;
                }
                if self.hangs {
                    std::future::pending::<()>().await;
                }
                Err(eyre!("GitHub hiccuped").into())
            })
        }
    }

    /// What a review may read doesn't hang on what's only to be named.
    #[tokio::test(start_paused = true)]
    async fn names_that_cant_be_looked_up_cost_a_review_nothing_else() {
        for hangs in [false, true] {
            let toml = "[profile.p]\nreach = [\"sanic\", \"chaos/rings\"]\n\
                        repos = [{ github = \"sanic/own\" }, { github = \"sanic/open\" }]\n";
            let config = Config::parse(toml, Path::new("/"), &VcsResolver).unwrap();
            let mut profile = AgentProfile::from(&config.profiles[0]);
            let others = profile.reference_repos.clone();
            let key = PrKey {
                repo: repo("own"),
                number: 7,
            };
            let github = Partly {
                github: known(Visibility::Public),
                hangs,
            };
            let began = tokio::time::Instant::now();
            let narrowed = narrow(&mut profile, &key, &others, Some(&github)).await;
            assert!(narrowed.failed.is_none(), "hangs: {hangs}");
            assert!(began.elapsed() <= LOOK_LIMIT);
            assert_eq!(profile.reference_repos, [repo("own"), repo("open")]);
            assert!(profile.withheld.is_empty());
            let named = profile.reach.named().unwrap();
            assert_eq!(named.repos, [&repo("open")]);
        }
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
                    ..Given::default()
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
    async fn data_tools_are_only_for_what_github_says_is_private() {
        let lifted = "private_reach_from_public = true\n";
        let off = "agent_github = false\n";
        for rule in ["", lifted, off] {
            let config = format!(
                "[data_tools.log]\ndescription = \"d\"\ncommand = [\"t\"]\n\
                 [profile.p]\ndata_tools = [\"log\"]\n{rule}repos = [{{ github = \"sanic\" }}]"
            );
            let config = Config::parse(&config, Path::new("/"), &VcsResolver).unwrap();
            let key = PrKey {
                repo: repo("own"),
                number: 7,
            };
            let own = |found| Fake(Some(HashMap::from([(repo("own"), found)])));
            for (github, kept, failed) in [
                (Some(own(Visibility::Private)), 1, false),
                (Some(own(Visibility::Public)), 0, false),
                (Some(Fake(Some(HashMap::new()))), 0, false),
                (Some(Fake(None)), 0, true),
                (None, 0, true),
            ] {
                let mut profile = AgentProfile::from(&config.profiles[0]);
                let github = github.as_ref().map(|github| github as &dyn Visibilities);
                let narrowed = narrow(&mut profile, &key, &[], github).await;
                assert_eq!(profile.data_tools.len(), kept, "{rule}");
                assert_eq!(narrowed.failed.is_some(), failed, "{rule}");
                assert!(narrowed.at_stake);
            }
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
