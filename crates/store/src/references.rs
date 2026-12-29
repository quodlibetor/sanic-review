//! The repositories agents read beside a PR, and what each run was given.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use color_eyre::eyre::{Result, WrapErr, ensure};
use rusqlite::{Connection, OptionalExtension, Row, Rows, TransactionBehavior, params};
use sanic_core::{
    pr::PrKey,
    repo::{RepoName, Visibility},
    run::{BranchCommit, DownloadGot, Downloaded, Given, Needed, Reference},
};

use crate::{
    Store,
    chats::Asker,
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

/// The [`Reference`]s of `rows`, each its repo, then [`branch_commit`]'s
/// columns, then its error.
fn references(mut rows: Rows<'_>) -> Result<Vec<Reference>> {
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        found.push(reference(row)?);
    }
    Ok(found)
}

/// One of [`references`]' rows.
fn reference(row: &Row<'_>) -> Result<Reference> {
    Ok(Reference {
        repo: RepoName::parse(&row.get::<_, String>(0)?)?,
        at: branch_commit(row, 1)?,
        error: row.get(4)?,
    })
}

/// What an agent asked for while it ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// The chat it asked in, or `None` for the run's own agent.
    pub chat: Option<i64>,
    /// The PR whose head it asked for, or `None` for the default branch.
    pub pr: Option<u32>,
    /// The commit of that PR's base its diff is from.
    pub base: Option<String>,
    /// Whether it was given it because its session had it before, not for
    /// asking.
    pub given_back: bool,
    /// Whether all of it was there in the end. It may have read some of one
    /// that wasn't.
    pub landed: bool,
    /// What it got: for a PR, its head, and the branch it's to be merged
    /// into.
    pub reference: Reference,
}

/// What a session's agent had checked out, in the last of its runs that did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCheckout {
    pub run: i64,
    /// Whether a chat with that run had it, not the run's own agent.
    pub in_chat: bool,
    pub repo: RepoName,
    /// As in [`Asked`], and so is what follows.
    pub pr: Option<u32>,
    pub at: BranchCommit,
    pub base: Option<String>,
}

/// A package that a run's agent asked for the source of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageAsked {
    pub asked_at: String,
    /// As the agent gave them, or as the lockfile has them if it was found there.
    pub name: String,
    pub version: Option<String>,
    /// Its archive's, if it was given it.
    pub checksum: Option<String>,
    /// Why it got nothing.
    pub error: Option<String>,
}

/// A code search an agent made while it ran.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchAsked {
    /// As in [`Asked`].
    pub chat: Option<i64>,
    pub asked_at: String,
    /// What it asked for, as it did, whether or not that could be searched
    /// for.
    pub query: String,
    pub repo: Option<String>,
    pub path: Option<String>,
    pub extension: Option<String>,
    pub language: Option<String>,
    pub page: u32,
    /// How many results it was given.
    pub given: usize,
    /// How many GitHub gave that it may not have. It isn't told.
    pub dropped: usize,
    /// The repositories the results are from, but for the PR's own.
    pub repos: Vec<RepoName>,
    /// Why it got nothing.
    pub error: Option<String>,
}

/// A data tool an agent called.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DataCall {
    /// As in [`Asked`].
    pub chat: Option<i64>,
    pub asked_at: String,
    pub tool: String,
    /// As the agent gave them, as JSON.
    pub arguments: String,
    /// Why it got no output.
    pub error: Option<String>,
}

/// A [`DataCall`] with where it's on record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallOnRecord {
    pub id: i64,
    pub run: i64,
    pub key: PrKey,
    pub call: DataCall,
}

/// What a run's agent had beyond the PR, and what it went without.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunContext {
    /// Whether its reach was narrowed to public repositories, since anyone
    /// may read its review.
    pub narrowed: bool,
    /// The repositories its profile names that it didn't get for that.
    pub withheld: Vec<RepoName>,
    /// Why its agent couldn't ask for more, if it was meant to be able to.
    pub tools_error: Option<String>,
    /// The snapshots it started with, or couldn't.
    pub references: Vec<Reference>,
    /// What its agent asked for or got back, and what a chat with it did.
    pub asked: Vec<Asked>,
    pub searches: Vec<SearchAsked>,
    /// The packages its agent asked for the source of.
    pub packages: Vec<PackageAsked>,
    /// The data tools it was given, and its calls of them.
    pub data_tools: Vec<String>,
    pub data_calls: Vec<DataCall>,
}

const CALLS: &str = "SELECT c.id, c.run_id, r.repo, r.number, c.chat, c.asked_at, c.tool,
                            c.arguments, c.error
                     FROM run_data_calls c JOIN runs r ON r.id = c.run_id";

/// A row of [`CALLS`], with its repository's name still to be read.
type CallColumns = (i64, i64, String, u32, DataCall);

fn call_columns(row: &rusqlite::Row<'_>) -> rusqlite::Result<CallColumns> {
    let call = DataCall {
        chat: row.get(4)?,
        asked_at: row.get(5)?,
        tool: row.get(6)?,
        arguments: row.get(7)?,
        error: row.get(8)?,
    };
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, call))
}

fn call_on_record((id, run, repo, number, call): CallColumns) -> Result<CallOnRecord> {
    let repo = RepoName::parse(&repo)?;
    let key = PrKey { repo, number };
    Ok(CallOnRecord { id, run, key, call })
}

fn given_data_tools(conn: &Connection, id: i64) -> Result<Vec<String>> {
    let names = conn
        .query_row("SELECT data_tools FROM runs WHERE id = ?1", [id], |row| {
            row.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten();
    names.map_or_else(
        || Ok(Vec::new()),
        |names| {
            serde_json::from_str(&names)
                .wrap_err_with(|| format!("reading which data tools run {id} was given"))
        },
    )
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

    /// The default branch of every reference repository, as last looked at.
    pub fn reference_repos(&self) -> Result<Vec<Reference>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, branch, commit_sha, looked_at, error FROM reference_repos
             ORDER BY repo",
        )?;
        references(stmt.query([])?)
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
        tx.execute("DELETE FROM run_checkouts WHERE run_id = ?1", [id])?;
        tx.execute("DELETE FROM run_searches WHERE run_id = ?1", [id])?;
        tx.execute("DELETE FROM run_packages WHERE run_id = ?1", [id])?;
        tx.execute("DELETE FROM run_data_calls WHERE run_id = ?1", [id])?;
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
            "UPDATE runs SET read_paths = ?2, data_tools = NULL WHERE id = ?1",
            params![id, serde_json::to_string(&read_paths)?],
        )?;
        tx.commit()
            .wrap_err_with(|| format!("recording what run {id} may read"))
    }

    /// Records what run `id` waited for from elsewhere, in place of what an
    /// earlier attempt at it did.
    pub fn record_downloads(&mut self, id: i64, downloads: &[Downloaded]) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM run_downloads WHERE run_id = ?1", [id])?;
        for (seq, download) in downloads.iter().enumerate() {
            let (got, why) = match &download.got {
                DownloadGot::Had => ("had", None),
                DownloadGot::Without { why, older: false } => ("without", Some(why)),
                DownloadGot::Without { why, older: true } => ("older", Some(why)),
                DownloadGot::Over => ("over", None),
            };
            let number = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
            let (repo, pull, name, version) = match &download.what {
                Needed::Repo { repo, pull } => (repo.to_string(), *pull, None, None),
                Needed::Crate { name, version } => (String::new(), None, Some(name), Some(version)),
            };
            tx.execute(
                "INSERT INTO run_downloads (run_id, seq, repo, pull, asked, got, why, failed,
                                            received, seconds, attempts, crate, version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    id,
                    i64::try_from(seq)?,
                    repo,
                    pull,
                    download.asked,
                    got,
                    why,
                    download.failed,
                    download.received.map(number),
                    number(download.seconds),
                    download.attempts,
                    name,
                    version,
                ],
            )?;
        }
        tx.commit()
            .wrap_err_with(|| format!("recording what run {id} downloaded"))
    }

    /// What run `id` waited for from elsewhere, as [`Store::record_downloads`]
    /// recorded it.
    pub fn run_downloads(&self, id: i64) -> Result<Vec<Downloaded>> {
        let mut query = self.conn.prepare_cached(
            "SELECT repo, pull, asked, got, why, failed, received, seconds, attempts, crate,
                    version
             FROM run_downloads WHERE run_id = ?1 ORDER BY seq",
        )?;
        let mut rows = query.query([id])?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            let why: Option<String> = row.get(4)?;
            let without = |older| DownloadGot::Without {
                why: why.clone().unwrap_or_default(),
                older,
            };
            let got = match row.get::<_, String>(3)?.as_str() {
                "had" => DownloadGot::Had,
                "without" => without(false),
                "older" => without(true),
                _ => DownloadGot::Over,
            };
            let number = |n: i64| u64::try_from(n).unwrap_or(0);
            found.push(Downloaded {
                what: match (row.get(9)?, row.get(10)?) {
                    (Some(name), Some(version)) => Needed::Crate { name, version },
                    _ => Needed::Repo {
                        repo: RepoName::parse(&row.get::<_, String>(0)?)?,
                        pull: row.get(1)?,
                    },
                },
                asked: row.get(2)?,
                got,
                failed: row.get(5)?,
                received: row.get::<_, Option<i64>>(6)?.map(number),
                seconds: number(row.get(7)?),
                attempts: row.get(8)?,
            });
        }
        Ok(found)
    }

    /// Records what run `id` goes without as it starts, in place of what an
    /// earlier attempt at it did: whether its reach was `narrowed`, and which
    /// of the repositories its profile names were `withheld` for that.
    pub fn record_reach(&mut self, id: i64, narrowed: bool, withheld: &[RepoName]) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE runs SET reach_narrowed = ?2, tools_error = NULL WHERE id = ?1",
            params![id, narrowed],
        )?;
        tx.execute("DELETE FROM run_withheld WHERE run_id = ?1", [id])?;
        for repo in withheld {
            tx.execute(
                "INSERT OR IGNORE INTO run_withheld (run_id, repo) VALUES (?1, ?2)",
                params![id, repo.to_string()],
            )?;
        }
        tx.commit()
            .wrap_err_with(|| format!("recording what run {id} goes without"))
    }

    /// Records why run `id`'s agent couldn't ask for repositories.
    pub fn record_tools_error(&self, id: i64, error: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE runs SET tools_error = ?2 WHERE id = ?1",
                params![id, error],
            )
            .wrap_err_with(|| format!("recording that run {id} had no tools"))?;
        Ok(())
    }

    /// What run `id`'s agent had beyond the PR, and what it went without.
    pub fn run_context(&self, id: i64) -> Result<RunContext> {
        let (narrowed, tools_error) = self
            .conn
            .query_row(
                "SELECT reach_narrowed, tools_error FROM runs WHERE id = ?1",
                [id],
                |row| Ok((row.get::<_, Option<bool>>(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        let withheld = self
            .conn
            .prepare_cached("SELECT repo FROM run_withheld WHERE run_id = ?1 ORDER BY repo")?
            .query_map([id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(RunContext {
            narrowed: narrowed.unwrap_or(false),
            withheld: withheld
                .iter()
                .map(|repo| RepoName::parse(repo))
                .collect::<Result<_>>()?,
            tools_error,
            references: self.run_references(id)?,
            asked: self.run_checkouts(id)?,
            searches: self.run_searches(id)?,
            packages: self.run_packages(id)?,
            data_tools: self.given_data_tools(id)?,
            data_calls: self.run_data_calls(id)?,
        })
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

    /// Records that run `id`'s session is given the data tools with these
    /// `names`, beside those it has: before its agent, or that of a chat with
    /// it, can call them.
    pub fn add_given_data_tools(&mut self, id: i64, names: &[String]) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut given = given_data_tools(&tx, id)?;
        for name in names {
            if !given.contains(name) {
                given.push(name.clone());
            }
        }
        tx.execute(
            "UPDATE runs SET data_tools = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(&given)?],
        )?;
        tx.commit()
            .wrap_err_with(|| format!("recording which data tools run {id} has"))
    }

    /// The data tools run `id` was given, a chat with it included.
    pub fn given_data_tools(&self, id: i64) -> Result<Vec<String>> {
        given_data_tools(&self.conn, id)
    }

    /// The reference repositories run `id` was given, or couldn't be.
    pub fn run_references(&self, id: i64) -> Result<Vec<Reference>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, branch, commit_sha, looked_at, error FROM run_references
             WHERE run_id = ?1 ORDER BY repo",
        )?;
        references(stmt.query([id])?)
    }

    /// Records that `by`'s agent is about to be given a checkout it asked
    /// for, or gets back, before it can read any of it. `base` and
    /// `given_back` are as in [`Asked`]. Gives the record, for
    /// [`Store::land_checkout`] once it has all of it.
    pub fn record_checkout(
        &self,
        by: impl Into<Asker>,
        repo: &RepoName,
        pr: Option<u32>,
        at: &BranchCommit,
        base: Option<&str>,
        given_back: bool,
    ) -> Result<i64> {
        let Asker { run: id, chat } = by.into();
        self.conn
            .execute(
                "INSERT INTO run_checkouts (run_id, repo, pr, asked_at, branch, commit_sha,
                                            base_sha, given_back, chat)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    id,
                    repo.to_string(),
                    pr,
                    at.looked_at,
                    at.branch,
                    at.commit,
                    base,
                    given_back,
                    chat
                ],
            )
            .wrap_err_with(|| format!("recording what run {id} asked for"))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Records that the checkouts of `repo`, or its `pr`, begun for `by`'s
    /// agent that haven't landed won't: they failed, or took too long. What
    /// that came to for the agent is for [`Store::record_checkout_error`].
    /// They stay on record, as it may have read some of one.
    pub fn fail_checkouts(
        &self,
        by: impl Into<Asker>,
        repo: &RepoName,
        pr: Option<u32>,
    ) -> Result<()> {
        let Asker { run: id, chat } = by.into();
        self.conn
            .execute(
                "UPDATE run_checkouts SET error = 'failed'
                 WHERE run_id = ?1 AND chat IS ?2 AND repo = ?3 AND pr IS ?4
                   AND commit_sha IS NOT NULL AND landed = 0",
                params![id, chat, repo.to_string(), pr],
            )
            .wrap_err_with(|| format!("recording that a checkout for run {id} failed"))?;
        Ok(())
    }

    /// Records that the checkout recorded as `row` is whole.
    pub fn land_checkout(&self, row: i64) -> Result<()> {
        let landed = self.conn.execute(
            "UPDATE run_checkouts SET landed = 1, error = NULL WHERE id = ?1",
            [row],
        )?;
        ensure!(landed == 1, "checkout {row} isn't on record");
        Ok(())
    }

    /// Records that `by`'s agent asked for `repo` at `asked_at`, or was
    /// to get it back then, and got nothing new, because of `error`.
    pub fn record_checkout_error(
        &self,
        by: impl Into<Asker>,
        repo: &RepoName,
        pr: Option<u32>,
        asked_at: &str,
        error: &str,
        given_back: bool,
    ) -> Result<()> {
        let Asker { run: id, chat } = by.into();
        self.conn
            .execute(
                "INSERT INTO run_checkouts (run_id, repo, pr, asked_at, error, given_back,
                                            chat)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![id, repo.to_string(), pr, asked_at, error, given_back, chat],
            )
            .wrap_err_with(|| format!("recording what run {id} asked for"))?;
        Ok(())
    }

    /// What run `id`'s agent asked for, in order; one it got nothing of has
    /// no commit.
    pub fn run_checkouts(&self, id: i64) -> Result<Vec<Asked>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT repo, branch, commit_sha, asked_at, error, pr, base_sha, given_back,
                    landed, chat
             FROM run_checkouts
             WHERE run_id = ?1 ORDER BY id",
        )?;
        let mut rows = stmt.query([id])?;
        let mut asked = Vec::new();
        while let Some(row) = rows.next()? {
            asked.push(Asked {
                pr: row.get(5)?,
                base: row.get(6)?,
                given_back: row.get(7)?,
                landed: row.get(8)?,
                chat: row.get(9)?,
                reference: reference(row)?,
            });
        }
        Ok(asked)
    }

    /// The last commit that run `id`'s session had checked out of each default
    /// branch and PR its agents asked for, over every run it continues, the
    /// latest first. One that never landed isn't among them: the agent was
    /// told that it has the one before, or nothing. Neither is what a chat got
    /// in one of those once the next went on from it: that's a copy.
    pub fn session_checkouts(&self, id: i64) -> Result<Vec<SessionCheckout>> {
        let mut found: Vec<SessionCheckout> = Vec::new();
        let mut next = None;
        for run in std::iter::once(id).chain(lineage(&self.conn, id)?) {
            let later = match next.replace(run) {
                Some(next) => self.chats_since(run, next)?,
                None => HashSet::new(),
            };
            let asked = self.run_checkouts(run)?.into_iter().rev();
            let copied = |asked: &Asked| asked.chat.is_none_or(|chat| !later.contains(&chat));
            for asked in asked.filter(|asked| asked.landed && copied(asked)) {
                let in_chat = asked.chat.is_some();
                let (repo, pr) = (asked.reference.repo, asked.pr);
                let Some(at) = asked.reference.at else {
                    continue;
                };
                if !found.iter().any(|had| had.repo == repo && had.pr == pr) {
                    let base = asked.base;
                    found.push(SessionCheckout {
                        run,
                        in_chat,
                        repo,
                        pr,
                        at,
                        base,
                    });
                }
            }
        }
        Ok(found)
    }

    /// The chats with `run` that were opened once `next`, which goes on in a
    /// copy of its session, had started.
    fn chats_since(&self, run: i64, next: i64) -> Result<HashSet<i64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM chats WHERE run_id = ?1
             AND opened_at >= (SELECT started_at FROM runs WHERE id = ?2)",
        )?;
        let chats = stmt.query_map([run, next], |row| row.get(0))?;
        Ok(chats.collect::<rusqlite::Result<_>>()?)
    }

    /// Records a package run `id`'s agent asked for: before it can read any of it,
    /// or once it's refused.
    pub fn record_package(&self, id: i64, asked: &PackageAsked) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO run_packages (run_id, asked_at, name, version, checksum, error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    asked.asked_at,
                    asked.name,
                    asked.version,
                    asked.checksum,
                    asked.error
                ],
            )
            .wrap_err_with(|| format!("recording a package run {id} asked for"))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Takes back the record `row` of a package that its run never got.
    pub fn forget_package(&self, row: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM run_packages WHERE id = ?1", [row])
            .wrap_err_with(|| format!("taking back that package {row} was given"))?;
        Ok(())
    }

    /// The packages run `id`'s agent asked for, in order.
    pub fn run_packages(&self, id: i64) -> Result<Vec<PackageAsked>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT asked_at, name, version, checksum, error FROM run_packages
             WHERE run_id = ?1 ORDER BY id",
        )?;
        let asked = stmt.query_map([id], |row| {
            Ok(PackageAsked {
                asked_at: row.get(0)?,
                name: row.get(1)?,
                version: row.get(2)?,
                checksum: row.get(3)?,
                error: row.get(4)?,
            })
        })?;
        Ok(asked.collect::<rusqlite::Result<_>>()?)
    }

    /// Records run `id`'s agent's `call` of a data tool, before it's made, for
    /// [`Store::settle_data_call`] to say what came of it.
    pub fn record_data_call(&self, id: i64, call: &DataCall) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO run_data_calls (run_id, chat, asked_at, tool, arguments, error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    call.chat,
                    call.asked_at,
                    call.tool,
                    call.arguments,
                    call.error
                ],
            )
            .wrap_err_with(|| format!("recording what run {id} asks a data tool"))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Records why the call recorded as `row` got no output, or that it did.
    pub fn settle_data_call(&self, row: i64, error: Option<&str>) -> Result<()> {
        let settled = self.conn.execute(
            "UPDATE run_data_calls SET error = ?2 WHERE id = ?1",
            params![row, error],
        )?;
        ensure!(settled == 1, "data tool call {row} isn't on record");
        Ok(())
    }

    /// The calls of data tools run `id`'s agent made, in order.
    pub fn run_data_calls(&self, id: i64) -> Result<Vec<DataCall>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT chat, asked_at, tool, arguments, error FROM run_data_calls
             WHERE run_id = ?1 ORDER BY id",
        )?;
        let calls = stmt.query_map([id], |row| {
            Ok(DataCall {
                chat: row.get(0)?,
                asked_at: row.get(1)?,
                tool: row.get(2)?,
                arguments: row.get(3)?,
                error: row.get(4)?,
            })
        })?;
        Ok(calls.collect::<rusqlite::Result<_>>()?)
    }

    /// The newest calls of data tools after the one recorded as `after`, newest
    /// first, `limit` at most: of `run` and the chats with it, or of every run.
    pub fn data_calls(
        &self,
        run: Option<i64>,
        after: i64,
        limit: u32,
    ) -> Result<Vec<CallOnRecord>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "{CALLS} WHERE c.id > ?1 AND (?2 IS NULL OR c.run_id = ?2)
             ORDER BY c.id DESC LIMIT ?3"
        ))?;
        let calls = stmt
            .query_map(params![after, run, limit], call_columns)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        calls.into_iter().map(call_on_record).collect()
    }

    /// The call recorded as `id`, unless another attempt at its run replaced it.
    pub fn data_call(&self, id: i64) -> Result<Option<CallOnRecord>> {
        let mut stmt = self
            .conn
            .prepare_cached(&format!("{CALLS} WHERE c.id = ?1"))?;
        let call = stmt.query_row([id], call_columns).optional()?;
        call.map(call_on_record).transpose()
    }

    /// Whether any run of `key` was given data tools, and the last one with a
    /// call of one.
    pub fn pr_data_calls(&self, key: &PrKey) -> Result<(bool, Option<i64>)> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM runs
                            WHERE repo = ?1 AND number = ?2 AND data_tools IS NOT NULL),
                    (SELECT c.run_id FROM run_data_calls c JOIN runs r ON r.id = c.run_id
                     WHERE r.repo = ?1 AND r.number = ?2 ORDER BY c.id DESC LIMIT 1)",
        )?;
        let read = |row: &rusqlite::Row<'_>| Ok((row.get(0)?, row.get(1)?));
        Ok(stmt.query_row(params![key.repo.to_string(), key.number], read)?)
    }

    /// Records a search run `id`'s agent asks for, before it's made, for
    /// [`Store::settle_search`] to say what came of it.
    pub fn record_search(&self, id: i64, search: &SearchAsked) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO run_searches (run_id, asked_at, query, repo, path, extension,
                                           language, page, error, chat)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    id,
                    search.asked_at,
                    search.query,
                    search.repo,
                    search.path,
                    search.extension,
                    search.language,
                    search.page,
                    search.error,
                    search.chat
                ],
            )
            .wrap_err_with(|| format!("recording what run {id} searches for"))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Records what came of the search recorded as `row`, before the agent
    /// gets any of it.
    pub fn settle_search(&mut self, row: i64, search: &SearchAsked) -> Result<()> {
        let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let settled = tx.execute(
            "UPDATE run_searches SET given = ?2, dropped = ?3, error = ?4 WHERE id = ?1",
            params![
                row,
                count(search.given),
                count(search.dropped),
                search.error
            ],
        )?;
        ensure!(settled == 1, "search {row} isn't on record");
        for repo in &search.repos {
            tx.execute(
                "INSERT OR IGNORE INTO run_search_repos (search_id, repo) VALUES (?1, ?2)",
                params![row, repo.to_string()],
            )?;
        }
        tx.commit()
            .wrap_err_with(|| format!("recording what search {row} found"))
    }

    /// The searches run `id`'s agent made, in order.
    pub fn run_searches(&self, id: i64) -> Result<Vec<SearchAsked>> {
        let count = |n: i64| usize::try_from(n).unwrap_or(0);
        let mut found = self
            .conn
            .prepare_cached(
                "SELECT id, asked_at, query, repo, path, extension, language, page, given,
                        dropped, error, chat
                 FROM run_searches WHERE run_id = ?1 ORDER BY id",
            )?
            .query_map([id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    SearchAsked {
                        asked_at: row.get(1)?,
                        query: row.get(2)?,
                        repo: row.get(3)?,
                        path: row.get(4)?,
                        extension: row.get(5)?,
                        language: row.get(6)?,
                        page: row.get(7)?,
                        given: count(row.get(8)?),
                        dropped: count(row.get(9)?),
                        repos: Vec::new(),
                        error: row.get(10)?,
                        chat: row.get(11)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut repos = self.conn.prepare_cached(
            "SELECT repo FROM run_search_repos WHERE search_id = ?1 ORDER BY repo",
        )?;
        for (row, search) in &mut found {
            for repo in repos.query_map([*row], |row| row.get::<_, String>(0))? {
                search.repos.push(RepoName::parse(&repo?)?);
            }
        }
        Ok(found.into_iter().map(|(_, search)| search).collect())
    }

    /// What run `id`'s session was given over every run it continues, what
    /// their agents asked for and found by searching included, or `None` if any of them has no record of it.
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
            for name in self.given_data_tools(run)? {
                if !given.data_tools.contains(&name) {
                    given.data_tools.push(name);
                }
            }
            let asked_for = self.run_checkouts(run)?.into_iter().map(|a| a.reference);
            for reference in self.run_references(run)?.into_iter().chain(asked_for) {
                // One it couldn't be given is nothing it can quote.
                if reference.at.is_some() && !given.repos.contains(&reference.repo) {
                    given.repos.push(reference.repo);
                }
            }
            for repo in self.run_searches(run)?.into_iter().flat_map(|s| s.repos) {
                if !given.repos.contains(&repo) {
                    given.repos.push(repo);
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
pub(crate) mod tests {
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

    pub fn queue(store: &mut Store, head: &str) -> i64 {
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
    pub fn store() -> Store {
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

    /// A checkout counts from when it's about to be made, so one the agent
    /// read part of does too; a refusal gave it nothing.
    #[test]
    fn what_an_agent_asked_for_was_given_to_its_session() {
        let mut store = store();
        let run = queue(&mut store, "h1");
        let repo = |name| RepoName::new("quodlibetor", name);
        store.record_given(run, &[], &[]).unwrap();
        store
            .record_checkout(run, &repo("rings"), None, &at("c1"), None, false)
            .unwrap();
        let when = "2026-01-01T00:00:01Z";
        store
            .record_checkout_error(run, &repo("emeralds"), Some(3), when, "not_in_reach", false)
            .unwrap();
        store
            .record_checkout(run, &repo("tails"), Some(8), &at("c2"), Some("b2"), false)
            .unwrap();
        let asked = store.run_checkouts(run).unwrap();
        let prs: Vec<_> = asked.iter().map(|asked| asked.pr).collect();
        assert_eq!(prs, [None, Some(3), Some(8)]);
        assert_eq!(asked[0].reference.at, Some(at("c1")));
        assert_eq!(asked[2].base.as_deref(), Some("b2"));
        assert_eq!(asked[1].reference.error.as_deref(), Some("not_in_reach"));
        let given = store.session_given(run).unwrap().unwrap();
        assert_eq!(given.repos, [repo("rings"), repo("tails")]);
        // Another attempt has a session of its own.
        store.record_given(run, &[], &[]).unwrap();
        assert!(store.run_checkouts(run).unwrap().is_empty());
    }

    /// Whatever comes between: a run that failed partway isn't in the chain,
    /// and one that got something back is the last that had it.
    #[test]
    fn a_later_session_has_what_a_chat_got_before_it_began() {
        let mut store = store();
        let [first, second] = ["h1", "h2"].map(|head| queue(&mut store, head));
        let resume = "UPDATE runs SET resumed_from = ?1, started_at = '2030-01-01T00:00:00.000Z'
                      WHERE id = ?2";
        store.conn.execute(resume, [first, second]).unwrap();
        for run in [first, second] {
            store.record_given(run, &[], &[]).unwrap();
        }
        let repo = |name| RepoName::new("quodlibetor", name);
        let mut chat = |name, commit, opened| {
            let opened_now = store.open_chat(first, first, false, false, |_| Ok(()));
            let (chat, ()) = opened_now.unwrap();
            let open = "UPDATE chats SET opened_at = ?2 WHERE id = ?1";
            store.conn.execute(open, params![chat.id, opened]).unwrap();
            let by = Asker {
                run: first,
                chat: Some(chat.id),
            };
            let row = store.record_checkout(by, &repo(name), None, &at(commit), None, false);
            store.land_checkout(row.unwrap()).unwrap();
            let search = SearchAsked {
                chat: Some(chat.id),
                repos: vec![repo("emeralds")],
                ..SearchAsked::default()
            };
            let row = store.record_search(first, &search).unwrap();
            store.settle_search(row, &search).unwrap();
            assert_eq!(store.run_searches(first).unwrap().last(), Some(&search));
        };
        chat("rings", "c1", "2029-01-01T00:00:00.000Z");
        chat("rings", "c2", "2031-01-01T00:00:00.000Z");
        chat("tails", "t1", "2031-01-01T00:00:00.000Z");
        let had = |id| {
            let had = store.session_checkouts(id).unwrap().into_iter();
            had.map(|had| (had.in_chat, had.repo.name, had.at.commit))
                .collect::<Vec<_>>()
        };
        assert_eq!(had(second), [(true, "rings".into(), "c1".into())]);
        // The next chat goes on in the run's own session.
        assert_eq!(
            had(first),
            [
                (true, "tails".into(), "t1".into()),
                (true, "rings".into(), "c2".into())
            ]
        );
        // Whichever it was, what it may quote is counted.
        for run in [first, second] {
            let given = store.session_given(run).unwrap().unwrap();
            assert_eq!(
                given.repos,
                [repo("rings"), repo("tails"), repo("emeralds")]
            );
        }
    }

    #[test]
    fn a_session_had_the_last_of_each_checkout_over_its_whole_chain() {
        let mut store = store();
        let runs = ["h1", "h2", "h3", "h4"].map(|head| queue(&mut store, head));
        let [first, second, failed, third] = runs;
        for (from, run) in [(first, second), (second, failed), (second, third)] {
            store
                .conn
                .execute(
                    "UPDATE runs SET resumed_from = ?1 WHERE id = ?2",
                    [from, run],
                )
                .unwrap();
        }
        for run in runs {
            store.record_given(run, &[], &[]).unwrap();
        }
        let repo = |name| RepoName::new("quodlibetor", name);
        let give = |run, name, pr: Option<u32>, commit, back| {
            let base = pr.map(|_| "b1");
            let row = store
                .record_checkout(run, &repo(name), pr, &at(commit), base, back)
                .unwrap();
            store.land_checkout(row).unwrap();
        };
        give(first, "rings", None, "c1", false);
        give(first, "rings", None, "c2", false);
        give(first, "rings", Some(3), "p1", false);
        give(first, "tails", None, "t1", false);
        give(second, "rings", None, "c3", true);
        // What it couldn't be given back, it had before.
        store
            .record_checkout_error(second, &repo("tails"), None, "x", "fetch_failed", true)
            .unwrap();
        // Git failed once this was on record, so it still has the last.
        store
            .record_checkout(second, &repo("rings"), None, &at("c9"), None, true)
            .unwrap();
        give(failed, "rings", None, "c4", true);
        let had = |id| {
            let had = store.session_checkouts(id).unwrap().into_iter();
            let had = had.map(|had| (had.run, had.repo.name, had.pr, had.at.commit, had.base));
            had.collect::<Vec<_>>()
        };
        let base = Some("b1".to_owned());
        let all = [
            (second, "rings".to_owned(), None, "c3".to_owned(), None),
            (first, "tails".into(), None, "t1".into(), None),
            (first, "rings".into(), Some(3), "p1".into(), base),
        ];
        assert_eq!(had(second), all);
        assert_eq!(had(third), all);
        assert_eq!(had(first)[2].3, "c2");
        assert!(store.run_checkouts(second).unwrap()[0].given_back);
    }

    #[test]
    fn what_a_run_downloaded_is_kept_and_replaced() {
        let mut store = store();
        let run = queue(&mut store, "h1");
        let download = |name, got, failed: Option<&str>| Downloaded {
            what: Needed::branch(&RepoName::new("quodlibetor", name)),
            asked: false,
            got,
            failed: failed.map(Into::into),
            received: Some(3),
            seconds: 4,
            attempts: 2,
        };
        let without = |older| DownloadGot::Without {
            why: "it broke".into(),
            older,
        };
        let all = [
            download("rings", DownloadGot::Had, None),
            download("tails", without(false), Some("it broke")),
            download("eggs", without(true), Some("it broke")),
            Downloaded {
                what: Needed::Crate {
                    name: "gold-rings".into(),
                    version: "1.0.0+gold".into(),
                },
                ..download("rings", DownloadGot::Had, None)
            },
            Downloaded {
                what: Needed::pull(&RepoName::new("quodlibetor", "knuckles"), 7),
                asked: true,
                received: None,
                attempts: 0,
                ..download("knuckles", DownloadGot::Over, None)
            },
        ];
        store.record_downloads(run, &all).unwrap();
        assert_eq!(store.run_downloads(run).unwrap(), all);
        store.record_downloads(run, &all[..1]).unwrap();
        assert_eq!(store.run_downloads(run).unwrap(), all[..1]);
    }

    #[test]
    fn what_a_run_asked_of_packages_is_kept_until_it_starts_over() {
        let mut store = store();
        let run = queue(&mut store, "h1");
        let refused = PackageAsked {
            asked_at: "2026-01-01T00:00:01Z".into(),
            name: "gold-rings".into(),
            version: None,
            checksum: None,
            error: Some("several_versions".into()),
        };
        let given = PackageAsked {
            version: Some("1.0.0".into()),
            checksum: Some("c1".into()),
            error: None,
            ..refused.clone()
        };
        store.record_package(run, &refused).unwrap();
        store.record_package(run, &given).unwrap();
        let row = store.record_package(run, &given).unwrap();
        store.forget_package(row).unwrap();
        let all = [refused, given];
        assert_eq!(store.run_packages(run).unwrap(), all);
        assert_eq!(store.run_context(run).unwrap().packages, all);
        store.record_given(run, &[], &[]).unwrap();
        assert!(store.run_packages(run).unwrap().is_empty());
    }

    #[test]
    fn a_session_has_the_data_tools_of_all_its_runs_and_chats() {
        let mut store = store();
        let [first, second] = ["h1", "h2"].map(|head| queue(&mut store, head));
        store
            .conn
            .execute(
                "UPDATE runs SET resumed_from = ?1 WHERE id = ?2",
                [first, second],
            )
            .unwrap();
        for (run, names) in [(first, vec!["log".into()]), (second, vec!["rings".into()])] {
            store.record_given(run, &[], &[]).unwrap();
            store.add_given_data_tools(run, &names).unwrap();
            store.add_given_data_tools(run, &names).unwrap();
        }
        let given = store.session_given(second).unwrap().unwrap();
        assert_eq!(given.data_tools, ["rings", "log"]);

        let mut call = DataCall {
            tool: "log".into(),
            asked_at: "2026-01-01T00:00:01Z".into(),
            arguments: "{\"zone\":\"hill\"}".into(),
            error: Some("cut_short".into()),
            ..DataCall::default()
        };
        let row = store.record_data_call(first, &call).unwrap();
        assert_eq!(store.run_data_calls(first).unwrap(), [call.clone()]);
        call.error = None;
        store.settle_data_call(row, None).unwrap();
        let context = store.run_context(first).unwrap();
        assert_eq!(
            (context.data_calls, context.data_tools),
            (vec![call], vec!["log".into()])
        );
        let on = store.data_call(row).unwrap().unwrap();
        assert_eq!((on.id, on.run, on.key.number), (row, first, 7));
        let other = store
            .record_data_call(second, &DataCall::default())
            .unwrap();
        let ids = |run, after, limit| {
            let calls = store.data_calls(run, after, limit).unwrap();
            calls.iter().map(|call| call.id).collect::<Vec<_>>()
        };
        assert_eq!(ids(None, 0, 9), [other, row]);
        assert_eq!(ids(None, 0, 1), [other]);
        assert_eq!(ids(None, row, 9), [other]);
        assert_eq!(ids(Some(first), 0, 9), [row]);
        let of = |number| {
            let repo = on.key.repo.clone();
            store.pr_data_calls(&PrKey { repo, number }).unwrap()
        };
        assert_eq!((of(7), of(8)), ((true, Some(second)), (false, None)));
        // Another attempt has a session of its own.
        store.record_given(first, &[], &[]).unwrap();
        let context = store.run_context(first).unwrap();
        assert!(context.data_calls.is_empty() && context.data_tools.is_empty());
        assert!(store.settle_data_call(row, None).is_err());
        assert_eq!(store.data_call(row).unwrap(), None);
    }

    #[test]
    fn an_existing_databases_runs_had_no_data_tools_and_can_have_calls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sanic.db");
        let before = crate::MIGRATIONS
            .iter()
            .position(|sql| sql.contains("CREATE TABLE run_data_calls"))
            .unwrap();
        let conn = Connection::open(&path).unwrap();
        for sql in &crate::MIGRATIONS[..before] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", u32::try_from(before).unwrap())
            .unwrap();
        conn.execute_batch(
            "INSERT INTO prs (repo, number, title, url, author, head_sha, base_sha, is_draft,
                              review_requested, profile, first_seen_at, updated_at)
             VALUES ('org/repo', 7, 't', 'u', 'alice', 'h1', 'b1', 0, 0, 'default', 'x', 'x');
             INSERT INTO runs (id, repo, number, kind, trigger, idem_key, profile, head_sha,
                               base_sha, status, session_id, queued_at)
             VALUES (3, 'org/repo', 7, 'review', 'push', 'h1', 'default', 'h1', 'b1',
                     'succeeded', 's1', '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();
        assert!(store.given_data_tools(3).unwrap().is_empty());
        assert!(store.run_data_calls(3).unwrap().is_empty());
        let call = DataCall {
            tool: "log".into(),
            ..DataCall::default()
        };
        store.record_data_call(3, &call).unwrap();
        drop(store);
        // Only once.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.run_data_calls(3).unwrap(), [call]);
    }

    /// Part of a file is something it can quote, as a checkout is.
    #[test]
    fn what_a_search_found_was_given_to_its_session() {
        let mut store = store();
        let run = queue(&mut store, "h1");
        let repo = |name| RepoName::new("quodlibetor", name);
        store.record_given(run, &[], &[]).unwrap();
        let found = SearchAsked {
            asked_at: "2026-01-01T00:00:01Z".into(),
            query: "spin_dash".into(),
            path: Some("src".into()),
            page: 2,
            given: 3,
            dropped: 1,
            repos: vec![repo("rings"), repo("tails")],
            ..SearchAsked::default()
        };
        let refused = SearchAsked {
            query: "repo:x".into(),
            repo: Some("quodlibetor/emeralds".into()),
            page: 1,
            error: Some("invalid_query".into()),
            ..SearchAsked::default()
        };
        let began = SearchAsked {
            given: 0,
            dropped: 0,
            repos: Vec::new(),
            error: Some("cut_short".into()),
            ..found.clone()
        };
        let row = store.record_search(run, &began).unwrap();
        assert_eq!(store.run_searches(run).unwrap(), [began]);
        store.settle_search(row, &found).unwrap();
        store.record_search(run, &refused).unwrap();
        assert!(store.settle_search(row + 9, &found).is_err());
        assert_eq!(store.run_searches(run).unwrap(), [found, refused]);
        let given = store.session_given(run).unwrap().unwrap();
        assert_eq!(given.repos, [repo("rings"), repo("tails")]);
        // Another attempt has a session of its own.
        store.record_given(run, &[], &[]).unwrap();
        assert!(store.run_searches(run).unwrap().is_empty());
        assert!(store.session_given(run).unwrap().unwrap().repos.is_empty());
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
    fn what_a_run_goes_without_is_its_last_attempts() {
        let mut store = store();
        let id = queue(&mut store, "h1");
        assert_eq!(store.run_context(id).unwrap(), RunContext::default());
        let lib = RepoName::new("org", "lib");
        store
            .record_reach(id, true, std::slice::from_ref(&lib))
            .unwrap();
        store.record_tools_error(id, "failed").unwrap();
        let context = store.run_context(id).unwrap();
        assert!(context.narrowed);
        assert_eq!(context.withheld, [lib]);
        assert_eq!(context.tools_error.as_deref(), Some("failed"));
        store.record_reach(id, false, &[]).unwrap();
        assert_eq!(store.run_context(id).unwrap(), RunContext::default());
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

    #[test]
    fn a_checkout_from_before_prs_could_be_asked_for_is_a_branchs() {
        let conn = Connection::open_in_memory().unwrap();
        let before = MIGRATIONS
            .iter()
            .position(|sql| sql.contains("ALTER TABLE run_checkouts ADD COLUMN pr"))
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
                               base_sha, status, queued_at)
             VALUES (4, 'org/repo', 7, 'review', 'requested', 'h1', 'default', 'h1', 'b1',
                     'succeeded', 'x');
             INSERT INTO run_checkouts (run_id, repo, asked_at, branch, commit_sha)
             VALUES (4, 'org/rings', 'x', 'main', 'c1');",
        )
        .unwrap();
        let store = Store::init(conn).unwrap();
        let asked = store.run_checkouts(4).unwrap();
        assert_eq!(asked[0].pr, None);
        assert_eq!(asked[0].reference.at.as_ref().unwrap().commit, "c1");
        assert!(asked[0].landed);
    }
}
