//! Lists of PR authors in the config: logins, and teams as `org/slug`, which
//! stand for their members as GitHub last listed them.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use color_eyre::eyre::{Result, bail};

use crate::pr::{TeamRef, without_bot_suffix};

/// Each team's members as last fetched, as lowercase logins.
pub type TeamMembers = HashMap<TeamRef, HashSet<String>>;

/// A list of logins, and of teams as `org/slug`: `auto_review_authors` or
/// `preferred_authors`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthorList {
    /// Lowercase.
    pub logins: Vec<String>,
    pub teams: Vec<TeamRef>,
}

impl AuthorList {
    /// Fails on anything but a plain login or `org/slug`: a pattern could
    /// name more authors than you meant, and each that
    /// `auto_review_authors` lets through spends tokens.
    pub fn new(entries: Vec<String>) -> Result<Self> {
        let mut list = Self::default();
        for entry in entries {
            if entry.is_empty() {
                bail!("an entry is empty");
            }
            if without_bot_suffix(&entry).len() < entry.len() {
                bail!(
                    "`{entry}` can't match a PR author: GitHub gives app logins without \
                     `[bot]`; write `dependabot`"
                );
            }
            if entry.contains(['*', '?', '!', '[', ']', '{', '}']) {
                bail!("`{entry}` isn't a login or `org/team`: patterns aren't allowed");
            }
            // Each part goes into an API path, where `..` would widen a
            // team to its whole org.
            let name = |part: &str| {
                !part.is_empty()
                    && part.chars().any(|c| c.is_ascii_alphanumeric())
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            };
            match entry.split_once('/') {
                None if name(&entry) => list.logins.push(entry.to_ascii_lowercase()),
                Some((org, slug)) if name(org) && name(slug) => {
                    list.teams.push(TeamRef::new(org, slug));
                }
                _ => bail!("`{entry}` isn't a login or `org/team`"),
            }
        }
        Ok(list)
    }

    /// Whether `author`, lowercase, is listed or in a listed team as
    /// `members` last had it. A team not yet fetched names nobody.
    pub(crate) fn names(&self, author: &str, members: &TeamMembers) -> bool {
        self.logins.iter().any(|login| login == author)
            || self
                .teams
                .iter()
                .any(|team| members.get(team).is_some_and(|m| m.contains(author)))
    }

    /// The listed logins and the members of the listed teams, as `members`
    /// last had them, lowercase. A team not yet fetched adds nobody.
    pub(crate) fn authors(&self, members: &TeamMembers) -> BTreeSet<String> {
        let mut authors: BTreeSet<String> = self.logins.iter().cloned().collect();
        for team in &self.teams {
            authors.extend(members.get(team).into_iter().flatten().cloned());
        }
        authors
    }

    /// Whether every team has members recorded, so [`Self::names`]'s no is
    /// final.
    pub(crate) fn teams_known(&self, members: &TeamMembers) -> bool {
        self.teams.iter().all(|team| members.contains_key(team))
    }
}

/// `review_requests.preferred_authors`: whose PRs the dashboard marks, and
/// whom its Author filter lists first. It's for display alone, so nothing
/// that decides what is listed, queued, held or started may read it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreferredAuthors {
    pub list: AuthorList,
    /// The members of the teams the list names, as last fetched.
    pub members: Arc<TeamMembers>,
}

impl PreferredAuthors {
    /// Whether `login`, in any case, is a preferred author.
    #[must_use]
    pub fn contains(&self, login: &str) -> bool {
        self.list.names(&login.to_ascii_lowercase(), &self.members)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(entries: &[&str]) -> AuthorList {
        AuthorList::new(entries.iter().map(|&e| e.into()).collect()).unwrap()
    }

    #[test]
    fn an_author_list_takes_only_logins_and_teams() {
        for bad in [
            "",
            "*",
            "al*ce",
            "!bob",
            "dependabot[bot]",
            "a/b/c",
            "/team",
            "org/",
            "acme/..",
            "acme/.",
            "../members",
            "acme/team%2f..",
            "acme/team#x",
            "a b",
        ] {
            assert!(
                AuthorList::new(vec![bad.into()]).is_err(),
                "{bad:?} should be refused"
            );
        }
        let ok = list(&["Alice", "Org/Team"]);
        assert_eq!(ok.logins, ["alice"]);
        assert_eq!(ok.teams, [TeamRef::new("org", "team")]);
    }

    #[test]
    fn a_preferred_author_is_listed_or_in_a_fetched_team() {
        let mut preferred = PreferredAuthors {
            list: list(&["Alice", "org/backend", "org/gone"]),
            ..PreferredAuthors::default()
        };
        assert!(preferred.contains("aLICE"));
        assert!(!preferred.contains("alice-2"));
        // A team makes nobody preferred until its members are known.
        assert!(!preferred.contains("carol"));
        let team = |slug: &str, logins: &[&str]| {
            let logins = logins.iter().map(|&l| l.to_owned()).collect();
            (TeamRef::new("org", slug), logins)
        };
        preferred.members = Arc::new(HashMap::from([
            team("backend", &["carol"]),
            team("gone", &[]),
            team("unlisted", &["dave"]),
        ]));
        assert!(preferred.contains("Carol"));
        assert!(!preferred.contains("dave"));
        assert!(!PreferredAuthors::default().contains("alice"));
    }
}
