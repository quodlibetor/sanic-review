//! The repositories a profile names itself, whose default branches its runs
//! start with. Each is one, by the name the profile has it by, whatever GitHub
//! calls it now, so what's settled for it holds under both.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
};

use sanic_core::repo::RepoName;
use sanic_runner::review::ReferenceDir;

use super::{Allowed, Refusal, Wanted, lock};

/// Those of one run or chat, by the names the profile has.
#[derive(Default)]
pub(super) struct Own(Mutex<HashMap<RepoName, Repo>>);

struct Repo {
    /// What GitHub last called it.
    now: RepoName,
    state: State,
}

enum State {
    /// Not one that the run started with or without. It goes by what GitHub
    /// says each time, as all do in a chat, which can go on for days.
    Open,
    /// The run was let have its latest, and started without. That stands while
    /// GitHub doesn't say otherwise.
    Owed,
    /// The run has it.
    Had,
    /// GitHub said that the run may not have it, for as long as it goes on.
    Refused(Refusal),
}

impl Repo {
    fn new(name: &RepoName, state: State) -> Self {
        Self {
            now: name.clone(),
            state,
        }
    }
}

/// The name that `repos` has the one by that's called `name`.
fn find(repos: &HashMap<RepoName, Repo>, name: &RepoName) -> Option<RepoName> {
    if repos.contains_key(name) {
        return Some(name.clone());
    }
    let called = repos.iter().filter(|(_, repo)| repo.now == *name);
    called.map(|(named, _)| named).min().cloned()
}

/// Each of `repos` that is the one `named`: the profile can name one twice, by
/// its old name and its new one.
fn same<'a>(
    repos: &'a mut HashMap<RepoName, Repo>,
    named: &RepoName,
) -> impl Iterator<Item = &'a mut Repo> {
    let now = repos.get(named).map(|repo| repo.now.clone());
    repos
        .values_mut()
        .filter(move |repo| Some(&repo.now) == now.as_ref())
}

impl Own {
    /// Those a run starts with or without, as `references` says, but for those
    /// it was `refused` before.
    pub fn starting_with(
        references: &[ReferenceDir],
        mut refused: HashMap<RepoName, Refusal>,
    ) -> Self {
        let repos = references.iter().map(|ReferenceDir { reference, dir }| {
            let state = match refused.remove(&reference.repo) {
                Some(refusal) => State::Refused(refusal),
                None if dir.is_none() || reference.error.is_some() => State::Owed,
                None => State::Had,
            };
            (reference.repo.clone(), Repo::new(&reference.repo, state))
        });
        Self(Mutex::new(repos.collect()))
    }

    fn repos(&self) -> MutexGuard<'_, HashMap<RepoName, Repo>> {
        lock(&self.0)
    }

    /// The names of all there are, with those that the profile `names` now: a
    /// revision starts with what the run it revises did.
    pub fn names(&self, names: &[RepoName]) -> Vec<RepoName> {
        let mut all = names.to_vec();
        let repos = self.repos();
        let mut more: Vec<_> = repos.keys().filter(|name| !names.contains(name)).collect();
        more.sort();
        all.extend(more.into_iter().cloned());
        all
    }

    /// Notes that GitHub calls `name` `now`.
    pub fn called(&self, name: &RepoName, now: &RepoName) {
        let mut repos = self.repos();
        let repo = repos
            .entry(name.clone())
            .or_insert_with(|| Repo::new(name, State::Open));
        repo.now.clone_from(now);
    }

    /// The name that the profile has the one by that's called `name`.
    pub fn named(&self, name: &RepoName) -> Option<RepoName> {
        find(&self.repos(), name)
    }

    /// Whether the run started without the latest of `name`, and still may have
    /// it and hasn't.
    pub fn owes(&self, name: &RepoName) -> bool {
        let repos = self.repos();
        let repo = find(&repos, name).and_then(|named| repos.get(&named));
        repo.is_some_and(|repo| matches!(repo.state, State::Owed))
    }

    pub fn refused(&self, name: &RepoName) -> Option<Refusal> {
        let repos = self.repos();
        match &repos.get(&find(&repos, name)?)?.state {
            State::Refused(refusal) => Some(refusal.clone()),
            State::Open | State::Owed | State::Had => None,
        }
    }

    pub fn all_refused(&self) -> HashMap<RepoName, Refusal> {
        let repos = self.repos();
        let refused = repos.iter().filter_map(|(name, repo)| match &repo.state {
            State::Refused(refusal) => Some((name.clone(), refusal.clone())),
            State::Open | State::Owed | State::Had => None,
        });
        refused.collect()
    }

    /// What GitHub's answer comes to for the one `named`, or for one that isn't
    /// the profile's own. A refusal is final, whatever it answers next or to a
    /// call that asked before.
    pub fn settle(
        &self,
        named: Option<RepoName>,
        may: Result<Allowed, Refusal>,
    ) -> Result<Allowed, Refusal> {
        let Some(named) = named else {
            return may;
        };
        let mut repos = self.repos();
        match (repos.get(&named).map(|repo| &repo.state), may) {
            (Some(State::Refused(refusal)), _) => Err(refusal.clone()),
            (Some(State::Owed | State::Had), Err(refusal)) => {
                for repo in same(&mut repos, &named) {
                    repo.state = State::Refused(refusal.clone());
                }
                Err(refusal)
            }
            (_, may) => may.map(|allowed| Allowed {
                named: Some(named),
                ..allowed
            }),
        }
    }

    /// What `asked` comes to now that GitHub didn't answer, so that it's
    /// `unanswered` unless that's settled.
    pub fn stands(&self, asked: &Wanted, unanswered: Refusal) -> Result<Allowed, Refusal> {
        let repos = self.repos();
        let named = find(&repos, &asked.repo);
        let Some((named, repo)) = named.and_then(|named| repos.get_key_value(&named)) else {
            return Err(unanswered);
        };
        match &repo.state {
            State::Refused(refusal) => Err(refusal.clone()),
            State::Owed if asked.pr.is_none() => Ok(Allowed {
                repo: repo.now.clone(),
                as_public: false,
                named: Some(named.clone()),
            }),
            State::Open | State::Owed | State::Had => Err(unanswered),
        }
    }

    /// Notes that the run has the latest of the one `named`.
    pub fn came(&self, named: &RepoName) {
        for repo in same(&mut self.repos(), named) {
            if matches!(repo.state, State::Owed) {
                repo.state = State::Had;
            }
        }
    }
}

#[cfg(test)]
impl super::Access {
    /// What's settled for run `run` of the one its profile has as `named`.
    pub fn settled(&self, run: i64, named: &RepoName) -> &'static str {
        let runs = lock(&self.runs);
        let repos = runs[&run].grant.kept.own.repos();
        match repos[named].state {
            State::Open => "open",
            State::Owed => "owed",
            State::Had => "had",
            State::Refused(_) => "refused",
        }
    }
}
