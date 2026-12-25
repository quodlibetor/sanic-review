//! Stacks of pull requests: GitHub's own, and base→head branch chains.
//! The arrangement is a port of pr-roundup's `stacks` and `branch_chains`.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
};

use crate::repo::RepoName;

/// Where a PR sits in one of GitHub's own stacks, as stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackPlace {
    /// The stack's number in its repo.
    pub number: u32,
    /// The PR's position, 1 nearest the base.
    pub position: u32,
    /// How many PRs the stack has, whether or not they're visible.
    pub size: u32,
}

/// A member GitHub lists in a stack: its position and PR number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackMember {
    pub position: u32,
    pub number: u32,
}

/// GitHub's stack as fetched: the PR's place plus the members GitHub
/// lists (the first 20, in its order, leaving out any the token can't see).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubStack {
    pub place: StackPlace,
    pub members: Vec<StackMember>,
}

/// What [`arrange`] needs to know about a PR.
pub trait Stackable {
    fn repo(&self) -> &RepoName;
    fn number(&self) -> u32;
    fn head_ref(&self) -> Option<&str>;
    fn base_ref(&self) -> Option<&str>;
    fn stack(&self) -> Option<StackPlace>;
}

/// PRs that stack on one another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stack<T> {
    /// Top first: the PR furthest from the base leads.
    pub members: Vec<T>,
    /// The number of GitHub's stack, or `None` for a chain of branches.
    pub github: Option<u32>,
}

impl<T> Stack<T> {
    /// The members from the base up, the order they merge in.
    pub fn bottom_first(&self) -> impl Iterator<Item = &T> {
        self.members.iter().rev()
    }

    /// A PR outside any stack, as a stack of one.
    fn lone(pr: T) -> Self {
        Self {
            members: vec![pr],
            github: None,
        }
    }

    /// Whether it's a PR outside any stack: [`arrange`] makes no chain of
    /// one, and one of GitHub's stacks has its number.
    #[must_use]
    pub fn is_lone(&self) -> bool {
        self.github.is_none() && self.members.len() == 1
    }
}

/// One repo's PRs: its stacks, then those outside any stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStacks<T> {
    pub repo: RepoName,
    /// In the input order of each stack's first member.
    pub stacks: Vec<Stack<T>>,
    /// In input order.
    pub loose: Vec<T>,
}

impl<T> RepoStacks<T> {
    /// The stacks, then each loose PR as a stack of one.
    #[must_use]
    pub fn in_order(self) -> Vec<Stack<T>> {
        let loose = self.loose.into_iter().map(Stack::lone);
        self.stacks.into_iter().chain(loose).collect()
    }

    /// The stacks, and each loose PR among them as a stack of one: those
    /// with a PR not `finished` first, then the rest, each by the latest
    /// `updated` time of its PRs, newest first, as pr-roundup orders them.
    /// Times are GitHub's RFC 3339, which sort as text; one without any
    /// comes last, and ties keep [`RepoStacks::in_order`]'s order.
    #[must_use]
    pub fn by_work(
        self,
        finished: impl Fn(&T) -> bool,
        updated: impl Fn(&T) -> Option<&str>,
    ) -> Vec<Stack<T>> {
        let mut stacks = self.in_order();
        stacks.sort_by_cached_key(|stack| {
            let done = stack.members.iter().all(&finished);
            let latest = stack.members.iter().filter_map(&updated).max();
            (done, Reverse(latest.map(str::to_owned)))
        });
        stacks
    }
}

/// Arranges `items` by repo, in the order each repo first appears, and
/// within a repo into stacks and loose PRs. Nothing links across repos. A
/// PR listed twice is kept at its first place.
///
/// GitHub's stacks come first, each ordered by position, top first (a
/// stack with one PR in `items` is still a stack). The rest chain where a
/// PR's base is another's head; a chain of one is loose. Each PR lands
/// exactly once, whatever the refs say.
#[must_use]
pub fn arrange<T: Stackable>(items: Vec<T>) -> Vec<RepoStacks<T>> {
    let mut slot_of: HashMap<RepoName, usize> = HashMap::new();
    let mut repos: Vec<(RepoName, Vec<T>)> = Vec::new();
    let mut seen: HashSet<(RepoName, u32)> = HashSet::new();
    for item in items {
        if !seen.insert((item.repo().clone(), item.number())) {
            continue;
        }
        let at = *slot_of.entry(item.repo().clone()).or_insert_with(|| {
            repos.push((item.repo().clone(), Vec::new()));
            repos.len() - 1
        });
        if let Some((_, members)) = repos.get_mut(at) {
            members.push(item);
        }
    }
    repos
        .into_iter()
        .map(|(repo, items)| {
            let (stacks, loose) = arrange_repo(items);
            RepoStacks {
                repo,
                stacks,
                loose,
            }
        })
        .collect()
}

fn arrange_repo<T: Stackable>(items: Vec<T>) -> (Vec<Stack<T>>, Vec<T>) {
    let places: Vec<Option<StackPlace>> = items.iter().map(Stackable::stack).collect();
    let heads: Vec<Option<String>> = items
        .iter()
        .map(|i| i.head_ref().map(String::from))
        .collect();
    let bases: Vec<Option<String>> = items
        .iter()
        .map(|i| i.base_ref().map(String::from))
        .collect();
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    let mut take_all = |indices: Vec<usize>| -> Vec<T> {
        indices
            .into_iter()
            .filter_map(|i| slots.get_mut(i)?.take())
            .collect()
    };

    // Each stack with the input index of its first member.
    let mut found: Vec<(usize, Stack<T>)> = Vec::new();
    let mut loose: Vec<(usize, T)> = Vec::new();
    for (number, indices) in github_stacks(&places) {
        let first = indices.iter().copied().min().unwrap_or(0);
        let members = take_all(indices);
        found.push((
            first,
            Stack {
                members,
                github: Some(number),
            },
        ));
    }
    let rest: Vec<usize> = (0..places.len())
        .filter(|i| places.get(*i).is_some_and(Option::is_none))
        .collect();
    for chain in branch_chains(&heads, &bases, &rest) {
        let first = chain.iter().copied().min().unwrap_or(0);
        // The walk runs base to tip; stacks read top first.
        let mut members = take_all(chain.into_iter().rev().collect());
        if members.len() >= 2 {
            found.push((
                first,
                Stack {
                    members,
                    github: None,
                },
            ));
        } else if let Some(only) = members.pop() {
            loose.push((first, only));
        }
    }

    found.sort_by_key(|(first, _)| *first);
    loose.sort_by_key(|(first, _)| *first);
    (
        found.into_iter().map(|(_, s)| s).collect(),
        loose.into_iter().map(|(_, t)| t).collect(),
    )
}

/// The input indices of each GitHub stack's PRs, top first, by stack number
/// in first-seen order.
fn github_stacks(places: &[Option<StackPlace>]) -> Vec<(u32, Vec<usize>)> {
    let mut stacks: Vec<(u32, Vec<usize>)> = Vec::new();
    let mut at: HashMap<u32, usize> = HashMap::new();
    for (i, place) in places.iter().enumerate() {
        let Some(place) = place else { continue };
        let k = *at.entry(place.number).or_insert_with(|| {
            stacks.push((place.number, Vec::new()));
            stacks.len() - 1
        });
        if let Some((_, members)) = stacks.get_mut(k) {
            members.push(i);
        }
    }
    let position = |i: usize| places.get(i).copied().flatten().map_or(0, |p| p.position);
    for (_, members) in &mut stacks {
        members.sort_by(|a, b| position(*b).cmp(&position(*a)).then(a.cmp(b)));
    }
    stacks
}

/// Chains of the PRs `rest` by branch names, each in walk order, base to
/// tip. The first PR with a head name is the one bases resolve to. Walks
/// start at PRs with no parent, then at any a cycle left unreached, so each
/// PR is in exactly one chain.
fn branch_chains(
    heads: &[Option<String>],
    bases: &[Option<String>],
    rest: &[usize],
) -> Vec<Vec<usize>> {
    let mut owner: HashMap<&str, usize> = HashMap::new();
    for &i in rest {
        if let Some(Some(head)) = heads.get(i) {
            owner.entry(head).or_insert(i);
        }
    }
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut has_parent: HashSet<usize> = HashSet::new();
    for &i in rest {
        let parent = bases
            .get(i)
            .and_then(Option::as_deref)
            .and_then(|b| owner.get(b))
            .copied();
        if let Some(p) = parent.filter(|p| *p != i) {
            children.entry(p).or_default().push(i);
            has_parent.insert(i);
        }
    }
    let roots = rest.iter().copied().filter(|i| !has_parent.contains(i));
    let starts: Vec<usize> = roots.chain(rest.iter().copied()).collect();
    let mut visited: HashSet<usize> = HashSet::new();
    let mut chains = Vec::new();
    for start in starts {
        let mut chain = Vec::new();
        let mut todo = vec![start];
        while let Some(i) = todo.pop() {
            if !visited.insert(i) {
                continue;
            }
            chain.push(i);
            if let Some(kids) = children.get(&i) {
                todo.extend(kids.iter().rev().copied());
            }
        }
        if !chain.is_empty() {
            chains.push(chain);
        }
    }
    chains
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Pr {
        repo: RepoName,
        number: u32,
        head: Option<&'static str>,
        base: Option<&'static str>,
        place: Option<StackPlace>,
    }

    impl Stackable for Pr {
        fn repo(&self) -> &RepoName {
            &self.repo
        }
        fn number(&self) -> u32 {
            self.number
        }
        fn head_ref(&self) -> Option<&str> {
            self.head
        }
        fn base_ref(&self) -> Option<&str> {
            self.base
        }
        fn stack(&self) -> Option<StackPlace> {
            self.place
        }
    }

    fn in_repo(repo: &str, number: u32, head: &'static str, base: &'static str) -> Pr {
        Pr {
            repo: RepoName::parse(repo).unwrap(),
            number,
            head: Some(head),
            base: Some(base),
            place: None,
        }
    }

    fn pr(number: u32, head: &'static str, base: &'static str) -> Pr {
        in_repo("o/r", number, head, base)
    }

    fn github(number: u32, stack: u32, position: u32) -> Pr {
        Pr {
            place: Some(StackPlace {
                number: stack,
                position,
                size: 3,
            }),
            ..pr(number, "", "")
        }
    }

    fn numbers(prs: &[Pr]) -> Vec<u32> {
        prs.iter().map(|p| p.number).collect()
    }

    fn only_repo(items: Vec<Pr>) -> RepoStacks<Pr> {
        let mut repos = arrange(items);
        assert_eq!(repos.len(), 1);
        repos.remove(0)
    }

    #[test]
    fn branches_chain_into_a_stack_read_top_first() {
        let repo = only_repo(vec![
            pr(1, "a", "main"),
            pr(2, "b", "a"),
            pr(3, "c", "b"),
            pr(4, "solo", "main"),
        ]);
        assert_eq!(repo.stacks.len(), 1);
        assert_eq!(numbers(&repo.stacks[0].members), [3, 2, 1]);
        assert_eq!(repo.stacks[0].github, None);
        let up: Vec<u32> = repo.stacks[0].bottom_first().map(|p| p.number).collect();
        assert_eq!(up, [1, 2, 3]);
        assert_eq!(numbers(&repo.loose), [4]);
    }

    #[test]
    fn github_stacks_are_ordered_by_position_top_first() {
        let repo = only_repo(vec![github(10, 7, 2), github(11, 7, 3), github(9, 7, 1)]);
        assert_eq!(repo.stacks.len(), 1);
        assert_eq!(numbers(&repo.stacks[0].members), [11, 10, 9]);
        assert_eq!(repo.stacks[0].github, Some(7));
        assert!(repo.loose.is_empty());
    }

    #[test]
    fn a_github_stack_with_one_member_is_still_a_stack() {
        let repo = only_repo(vec![github(10, 7, 2), pr(5, "x", "main")]);
        assert_eq!(repo.stacks.len(), 1);
        assert_eq!(numbers(&repo.stacks[0].members), [10]);
        assert_eq!(repo.stacks[0].github, Some(7));
        assert_eq!(numbers(&repo.loose), [5]);
    }

    #[test]
    fn a_cycle_of_two_still_shows_every_pull_request_once() {
        let repo = only_repo(vec![pr(1, "a", "b"), pr(2, "b", "a")]);
        assert_eq!(repo.stacks.len(), 1);
        // Broken at the first-seen member, so the walk is 1 then 2.
        assert_eq!(numbers(&repo.stacks[0].members), [2, 1]);
        assert!(repo.loose.is_empty());
    }

    #[test]
    fn a_cycle_of_three_still_shows_every_pull_request_once() {
        let repo = only_repo(vec![pr(1, "a", "c"), pr(2, "b", "a"), pr(3, "c", "b")]);
        assert_eq!(repo.stacks.len(), 1);
        assert_eq!(numbers(&repo.stacks[0].members), [3, 2, 1]);
        assert!(repo.loose.is_empty());
    }

    #[test]
    fn a_pr_based_on_its_own_head_is_loose() {
        let repo = only_repo(vec![pr(1, "loop", "loop"), pr(2, "x", "main")]);
        assert!(repo.stacks.is_empty());
        assert_eq!(numbers(&repo.loose), [1, 2]);
    }

    #[test]
    fn github_stacks_and_chains_and_loose_prs_mix() {
        let repo = only_repo(vec![
            pr(1, "solo", "main"),
            pr(2, "b", "a"),
            github(3, 7, 1),
            pr(4, "a", "main"),
            github(5, 7, 2),
            pr(6, "lone", "main"),
        ]);
        assert_eq!(repo.stacks.len(), 2);
        // By each stack's first member: the chain's is #2, GitHub's is #3.
        assert_eq!(numbers(&repo.stacks[0].members), [2, 4]);
        assert_eq!(repo.stacks[0].github, None);
        assert_eq!(numbers(&repo.stacks[1].members), [5, 3]);
        assert_eq!(repo.stacks[1].github, Some(7));
        assert_eq!(numbers(&repo.loose), [1, 6]);
    }

    #[test]
    fn a_github_stacked_pr_is_not_chained_to_a_loose_one() {
        let on_loose = Pr {
            place: Some(StackPlace {
                number: 7,
                position: 1,
                size: 1,
            }),
            ..pr(2, "b", "a")
        };
        let repo = only_repo(vec![pr(1, "a", "main"), on_loose]);
        assert_eq!(repo.stacks.len(), 1);
        assert_eq!(numbers(&repo.stacks[0].members), [2]);
        assert_eq!(numbers(&repo.loose), [1]);
    }

    #[test]
    fn repos_stay_apart_in_first_seen_order() {
        let repos = arrange(vec![
            in_repo("o/two", 1, "a", "main"),
            in_repo("o/one", 1, "a", "main"),
            in_repo("o/two", 2, "b", "a"),
            in_repo("o/one", 2, "z", "main"),
        ]);
        let names: Vec<String> = repos.iter().map(|r| r.repo.to_string()).collect();
        assert_eq!(names, ["o/two", "o/one"]);
        assert_eq!(numbers(&repos[0].stacks[0].members), [2, 1]);
        // The same branch names in the other repo don't chain.
        assert!(repos[1].stacks.is_empty());
        assert_eq!(numbers(&repos[1].loose), [1, 2]);
    }

    #[test]
    fn the_same_head_and_base_names_in_two_repos_do_not_chain() {
        let repos = arrange(vec![
            in_repo("o/one", 1, "a", "main"),
            in_repo("o/two", 2, "b", "a"),
        ]);
        assert!(repos.iter().all(|r| r.stacks.is_empty()));
    }

    #[test]
    fn missing_refs_never_chain() {
        let none = |number| Pr {
            head: None,
            base: None,
            ..pr(number, "", "")
        };
        let repo = only_repo(vec![
            none(1),
            none(2),
            Pr {
                head: Some("a"),
                ..none(3)
            },
            Pr {
                base: Some("nope"),
                ..none(4)
            },
        ]);
        assert!(repo.stacks.is_empty());
        assert_eq!(numbers(&repo.loose), [1, 2, 3, 4]);
    }

    #[test]
    fn a_base_resolves_to_the_first_pr_with_that_head_name() {
        let repo = only_repo(vec![
            pr(1, "a", "main"),
            pr(2, "a", "main"),
            pr(3, "c", "a"),
        ]);
        assert_eq!(repo.stacks.len(), 1);
        assert_eq!(numbers(&repo.stacks[0].members), [3, 1]);
        assert_eq!(numbers(&repo.loose), [2]);
    }

    #[test]
    fn two_prs_on_one_base_make_one_stack_of_three() {
        let repo = only_repo(vec![pr(1, "a", "main"), pr(2, "b", "a"), pr(3, "c", "a")]);
        assert_eq!(repo.stacks.len(), 1);
        assert_eq!(numbers(&repo.stacks[0].members), [3, 2, 1]);
        assert!(repo.loose.is_empty());
    }

    #[test]
    fn a_duplicated_key_is_kept_once_at_its_first_place() {
        let repo = only_repo(vec![
            pr(1, "a", "main"),
            pr(2, "b", "a"),
            pr(1, "z", "main"),
        ]);
        assert_eq!(numbers(&repo.stacks[0].members), [2, 1]);
        assert_eq!(repo.stacks[0].members[1].head, Some("a"));
        assert!(repo.loose.is_empty());
    }

    #[test]
    fn nothing_in_nothing_out() {
        assert!(arrange(Vec::<Pr>::new()).is_empty());
    }

    #[test]
    fn by_work_puts_open_stacks_first_and_the_latest_updated_of_each_on_top() {
        fn updated(p: &Pr) -> Option<&str> {
            match p.number {
                1 => Some("2026-01-05T00:00:00Z"),
                2 => Some("2026-01-01T00:00:00Z"),
                3 => Some("2026-01-09T00:00:00Z"),
                5 => Some("2026-01-06T00:00:00Z"),
                6 => Some("2026-01-08T00:00:00Z"),
                7 => Some("2026-01-04T00:00:00Z"),
                _ => None,
            }
        }

        let pr = |number, head, base| Pr {
            repo: RepoName::new("sanic", "zone"),
            number,
            head: Some(head),
            base: Some(base),
            place: None,
        };
        // 1 and 2 chain, as do 3 and 4; 5 to 8 are loose.
        let arranged = || {
            let mut repos = arrange(vec![
                pr(1, "a", "main"),
                pr(2, "b", "a"),
                pr(3, "c", "main"),
                pr(4, "d", "c"),
                pr(5, "e", "main"),
                pr(6, "f", "main"),
                pr(7, "g", "main"),
                pr(8, "h", "main"),
            ]);
            repos.remove(0)
        };
        let numbers = |stacks: &[Stack<Pr>]| -> Vec<Vec<u32>> {
            stacks
                .iter()
                .map(|s| s.members.iter().map(|p| p.number).collect())
                .collect()
        };
        // The stack of 3 and 4 is done; the other has 2 left.
        let finished = |p: &Pr| matches!(p.number, 1 | 3 | 4 | 6);
        let stacks = arranged().by_work(finished, updated);
        assert_eq!(
            numbers(&stacks),
            [vec![5], vec![2, 1], vec![7], vec![8], vec![4, 3], vec![6]]
        );
        let lone: Vec<bool> = stacks.iter().map(Stack::is_lone).collect();
        assert_eq!(lone, [true, false, true, true, false, true]);
        assert_eq!(
            numbers(&arranged().in_order()),
            [vec![2, 1], vec![4, 3], vec![5], vec![6], vec![7], vec![8]]
        );
    }
}
