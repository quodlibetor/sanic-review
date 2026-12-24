//! The repositories agents read beside a PR, and what each run was given.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use color_eyre::eyre::{Result, WrapErr};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use sanic_core::{
    repo::{RepoName, Visibility},
    run::{BranchCommit, Given, Reference},
};

use crate::{
    Store,
    runs::{lineage, worktree_run},
};

/// A [`Reference`]'s columns after its repo, read from `row` at `at`.
fn branch_commit(row: &Row<'_>, at: usize) -> rusqlite::Result<Option<BranchCommit>> {
    let branch: Option<String> = row.get(at)?;
    let commit: Option<String> = row.get(at + 1)?;
    let looked_at: Option<String> = row.get(at + 2)?;
    Ok(branch
        .zip(commit)
        .zip(looked_at)
        .map(|((branch, commit), looked_at)| BranchCommit {
            branch,
            commit,
            looked_at,
        }))
}

fn given_read_paths(conn: &Connection, id: i64) -> Result<Option<Vec<PathBuf>>> {
    conn.query_row("SELECT read_paths FROM runs WHERE id = ?1", [id], |row| {
        row.get::<_, Option<String>>(0)
    })
    .optional()?
    .flatten()
    .map(|paths| serde_json::from_str(&paths))
    .transpose()
    .wrap_err_with(|| format!("reading what run {id} was given"))
}

impl Store {
    /// `repo`'s default branch as last looked at, if it ever was.
    pub fn reference_repo(&self, repo: &RepoName) -> Result<Option<Reference>> {
        Ok(self
            .conn
            .query_row(
                "SELECT branch, commit_sha, looked_at, error FROM reference_repos WHERE repo = ?1",
                [repo.to_string()],
                |row| {
                    Ok(Reference {
                        repo: repo.clone(),
                        at: branch_commit(row, 0)?,
                        error: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    /// Records `repo`'s default branch as a look just found it.
    pub fn record_reference(&self, repo: &RepoName, at: &BranchCommit) -> Result<()> {
        self.conn.execute(
            "INSERT INTO reference_repos (repo, branch, commit_sha, looked_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (repo) DO UPDATE SET branch = ?2, commit_sha = ?3, looked_at = ?4,
                                              error = NULL",
            params![repo.to_string(), at.branch, at.commit, at.looked_at],
        )?;
        Ok(())
    }

    /// Records that a look for `repo`'s default branch failed, keeping what
    /// the last that succeeded found.
    pub fn record_reference_error(&self, repo: &RepoName, error: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO reference_repos (repo, error) VALUES (?1, ?2)
             ON CONFLICT (repo) DO UPDATE SET error = ?2",
            params![repo.to_string(), error],
        )?;
        Ok(())
    }

    /// Forgets the default branches of repositories other than `keep`.
    pub fn forget_references(&mut self, keep: &[RepoName]) -> Result<()> {
        let keep: HashSet<String> = keep.iter().map(ToString::to_string).collect();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let known: Vec<String> = tx
            .prepare("SELECT repo FROM reference_repos")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for repo in known.iter().filter(|repo| !keep.contains(*repo)) {
            tx.execute("DELETE FROM reference_repos WHERE repo = ?1", [repo])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Records what run `id`'s agent is given to read beside the PR, in
    /// place of what an earlier attempt at it was.
    pub fn record_given(
        &mut self,
        id: i64,
        references: &[Reference],
        read_paths: &[PathBuf],
    ) -> Result<()> {
        let read_paths: Vec<_> = read_paths.iter().map(|p| p.to_string_lossy()).collect();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM run_references WHERE run_id = ?1", [id])?;
        for reference in references {
            let at = reference.at.as_ref();
            tx.execute(
                "INSERT INTO run_references (run_id, repo, branch, commit_sha, looked_at, error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    reference.repo.to_string(),
                    at.map(|at| &at.branch),
                    at.map(|at| &at.commit),
                    at.map(|at| &at.looked_at),
                    reference.error
                ],
            )?;
        }
        tx.execute(
            "UPDATE runs SET read_paths = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(&read_paths)?],
        )?;
        tx.commit()
            .wrap_err_with(|| format!("recording what run {id} may read"))
    }

    /// Adds `read_paths` to what run `id` was given, for a chat that goes on
    /// in its session. One with no record stays without: what it had before
    /// isn't known.
    pub fn add_given_read_paths(&mut self, id: i64, read_paths: &[PathBuf]) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut given) = given_read_paths(&tx, id)? else {
            return Ok(());
        };
        for path in read_paths {
            if !given.contains(path) {
                given.push(path.clone());
            }
        }
        let given: Vec<_> = given.iter().map(|p| p.to_string_lossy()).collect();
        tx.execute(
            "UPDATE runs SET read_paths = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(&given)?],
        )?;
        tx.commit()
            .wrap_err_with(|| format!("recording what a chat with run {id} may read"))
    }

    /// The `read_paths` run `id` was given, a chat with it included, or
    /// `None` if there's no record.
    pub fn given_read_paths(&self, id: i64) -> Result<Option<Vec<PathBuf>>> {
        given_read_paths(&self.conn, id)
    }

    /// The reference repositories run `id` was given, or couldn't be.
    pub fn run_references(&self, id: i64) -> Result<Vec<Reference>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, branch, commit_sha, looked_at, error FROM run_references
             WHERE run_id = ?1 ORDER BY repo",
        )?;
        let rows = stmt
            .query_map([id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    branch_commit(row, 1)?,
                    row.get(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(repo, at, error)| {
                Ok(Reference {
                    repo: RepoName::parse(&repo)?,
                    at,
                    error,
                })
            })
            .collect()
    }

    /// What run `id`'s session was given over every run it continues, or
    /// `None` if any of them has no record of it.
    pub fn session_given(&self, id: i64) -> Result<Option<Given>> {
        let mut given = Given::default();
        for run in std::iter::once(id).chain(lineage(&self.conn, id)?) {
            let Some(read_paths) = self.given_read_paths(run)? else {
                return Ok(None);
            };
            for path in read_paths {
                if !given.read_paths.contains(&path) {
                    given.read_paths.push(path);
                }
            }
            for reference in self.run_references(run)? {
                // One it couldn't be given is nothing it can quote.
                if reference.at.is_some() && !given.repos.contains(&reference.repo) {
                    given.repos.push(reference.repo);
                }
            }
        }
        Ok(Some(given))
    }

    /// Records what looking repositories up found; one with no answer is
    /// forgotten, since what it was may no longer be so.
    pub fn record_visibilities(&mut self, looked: &[(RepoName, Option<Visibility>)]) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (repo, found) in looked {
            let repo = repo.to_string();
            match found {
                Some(found) => tx.execute(
                    "INSERT INTO repo_visibility (repo, public) VALUES (?1, ?2)
                     ON CONFLICT (repo) DO UPDATE SET public = ?2",
                    params![repo, *found == Visibility::Public],
                )?,
                None => tx.execute("DELETE FROM repo_visibility WHERE repo = ?1", [repo])?,
            };
        }
        tx.commit()
            .wrap_err("recording which repositories are public")
    }

    /// Every repository's visibility as last looked up.
    pub fn visibilities(&self) -> Result<HashMap<RepoName, Visibility>> {
        let rows = self
            .conn
            .prepare_cached("SELECT repo, public FROM repo_visibility")?
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, bool)>>>()?;
        rows.into_iter()
            .map(|(repo, public)| {
                let found = if public {
                    Visibility::Public
                } else {
                    Visibility::Private
                };
                Ok((RepoName::parse(&repo)?, found))
            })
            .collect()
    }

    /// The commits of `repo` given to runs that check out at the worktree
    /// paths of runs `worktrees`: those a chat there may be reading.
    pub fn commits_given_at(&self, repo: &RepoName, worktrees: &[i64]) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT DISTINCT g.commit_sha FROM run_references g JOIN runs r ON r.id = g.run_id
             WHERE g.repo = ?1 AND g.commit_sha IS NOT NULL AND {} = ?2",
            worktree_run("r")
        ))?;
        let mut commits = HashSet::new();
        for worktree in worktrees {
            let rows = stmt.query_map(params![repo.to_string(), worktree], |row| row.get(0))?;
            for commit in rows {
                commits.insert(commit?);
            }
        }
        Ok(commits)
    }
}

#[cfg(test)]
mod tests {
    use sanic_core::run::{ReviewRequest, ReviewTrigger};

    use super::*;
    use crate::{MIGRATIONS, tests::snapshot};

    fn at(commit: &str) -> BranchCommit {
        BranchCommit {
            branch: "main".into(),
            commit: commit.into(),
            looked_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    fn reference(name: &str, commit: Option<&str>) -> Reference {
        Reference {
            repo: RepoName::new("quodlibetor", name),
            at: commit.map(at),
            error: commit.is_none().then(|| "boom".into()),
        }
    }

    fn queue(store: &mut Store, head: &str) -> i64 {
        let request = ReviewRequest {
            key: snapshot().key,
            author: "alice".into(),
            profile: "default".into(),
            head_sha: head.into(),
            base_sha: "b1".into(),
            trigger: ReviewTrigger::Requested,
        };
        store.queue_review(&request).unwrap().unwrap().id
    }

    #[test]
    fn a_failed_look_keeps_the_last_commit_until_one_succeeds() {
        let mut store = Store::open_in_memory().unwrap();
        let repo = RepoName::new("quodlibetor", "tornado");
        assert_eq!(store.reference_repo(&repo).unwrap(), None);
        store.record_reference_error(&repo, "boom").unwrap();
        assert_eq!(
            store.reference_repo(&repo).unwrap(),
            Some(reference("tornado", None))
        );
        store.record_reference(&repo, &at("c1")).unwrap();
        store.record_reference_error(&repo, "again").unwrap();
        let kept = store.reference_repo(&repo).unwrap().unwrap();
        assert_eq!(kept.at, Some(at("c1")));
        assert_eq!(kept.error.as_deref(), Some("again"));
        store.record_reference(&repo, &at("c2")).unwrap();
        assert_eq!(
            store.reference_repo(&repo).unwrap(),
            Some(reference("tornado", Some("c2")))
        );
        store
            .forget_references(std::slice::from_ref(&repo))
            .unwrap();
        assert!(store.reference_repo(&repo).unwrap().is_some());
        store.forget_references(&[]).unwrap();
        assert_eq!(store.reference_repo(&repo).unwrap(), None);
    }

    /// A store holding the PR the runs are of.
    fn store() -> Store {
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&snapshot(), "me", "default", &[])
            .unwrap();
        store
    }

    #[test]
    fn a_session_was_given_what_every_run_it_continues_was() {
        let mut store = store();
        let first = queue(&mut store, "h1");
        let second = queue(&mut store, "h2");
        store
            .conn
            .execute(
                "UPDATE runs SET resumed_from = ?1, worktree_run = ?1 WHERE id = ?2",
                [first, second],
            )
            .unwrap();
        let gone = reference("gone", None);
        store
            .record_given(
                second,
                &[reference("tornado", Some("c2")), gone.clone()],
                &["/notes".into()],
            )
            .unwrap();
        // The run it continues has no record.
        assert_eq!(store.session_given(second).unwrap(), None);
        store
            .record_given(first, &[reference("rings", Some("c1"))], &["/old".into()])
            .unwrap();
        let given = store.session_given(second).unwrap().unwrap();
        let repos: Vec<_> = given.repos.iter().map(ToString::to_string).collect();
        assert_eq!(repos, ["quodlibetor/tornado", "quodlibetor/rings"]);
        assert_eq!(
            given.read_paths,
            [PathBuf::from("/notes"), PathBuf::from("/old")]
        );
        assert_eq!(
            store.run_references(second).unwrap(),
            [gone, reference("tornado", Some("c2"))]
        );
        // Both check out at the first's path.
        let tornado = RepoName::new("quodlibetor", "tornado");
        let commits = |worktree| store.commits_given_at(&tornado, &[worktree]).unwrap();
        assert_eq!(commits(first), HashSet::from(["c2".to_owned()]));
        assert!(commits(second).is_empty());
    }

    #[test]
    fn a_visibility_is_as_last_looked_up() {
        let mut store = Store::open_in_memory().unwrap();
        let [a, b] = ["tornado", "rings"].map(|name| RepoName::new("quodlibetor", name));
        let (public, private) = (Some(Visibility::Public), Some(Visibility::Private));
        store
            .record_visibilities(&[(a.clone(), public), (b.clone(), private)])
            .unwrap();
        let both = HashMap::from([
            (a.clone(), Visibility::Public),
            (b.clone(), Visibility::Private),
        ]);
        assert_eq!(store.visibilities().unwrap(), both);
        store
            .record_visibilities(&[(a.clone(), private), (b, None)])
            .unwrap();
        let now = HashMap::from([(a, Visibility::Private)]);
        assert_eq!(store.visibilities().unwrap(), now);
    }

    #[test]
    fn another_attempts_record_replaces_the_last() {
        let mut store = store();
        let run = queue(&mut store, "h1");
        store
            .record_given(run, &[reference("rings", Some("c1"))], &["/old".into()])
            .unwrap();
        store.record_given(run, &[], &[]).unwrap();
        assert_eq!(store.session_given(run).unwrap(), Some(Given::default()));
    }

    #[test]
    fn a_chats_paths_join_the_runs_and_an_unrecorded_run_stays_so() {
        let mut store = store();
        let run = queue(&mut store, "h1");
        let given = |store: &Store| store.given_read_paths(run).unwrap();
        store.add_given_read_paths(run, &["/new".into()]).unwrap();
        assert_eq!(given(&store), None);
        store.record_given(run, &[], &["/old".into()]).unwrap();
        store
            .add_given_read_paths(run, &["/old".into(), "/new".into()])
            .unwrap();
        let both = vec![PathBuf::from("/old"), PathBuf::from("/new")];
        assert_eq!(given(&store), Some(both.clone()));
        let session = store.session_given(run).unwrap().unwrap();
        assert_eq!(session.read_paths, both);
    }

    #[test]
    fn a_run_from_before_the_migration_has_no_record() {
        let conn = Connection::open_in_memory().unwrap();
        let before = MIGRATIONS
            .iter()
            .position(|sql| sql.contains("CREATE TABLE run_references"))
            .unwrap();
        for sql in &MIGRATIONS[..before] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", u32::try_from(before).unwrap())
            .unwrap();
        conn.execute_batch(
            "INSERT INTO prs (repo, number, title, url, author, head_sha, base_sha, is_draft,
                              review_requested, profile, first_seen_at, updated_at)
             VALUES ('org/repo', 7, 't', 'u', 'alice', 'h1', 'b1', 0, 0, 'default', 'x', 'x');
             INSERT INTO runs (id, repo, number, kind, trigger, idem_key, profile, head_sha,
                               base_sha, status, queued_at, session_id)
             VALUES (4, 'org/repo', 7, 'review', 'requested', 'h1', 'default', 'h1', 'b1',
                     'succeeded', 'x', 'sess');",
        )
        .unwrap();
        let store = Store::init(conn).unwrap();
        assert_eq!(store.session_given(4).unwrap(), None);
        assert!(store.run_references(4).unwrap().is_empty());
        assert!(store.session_run(4).unwrap().is_some());
    }
}
