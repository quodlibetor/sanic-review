//! Requests from `sanic-review labels add` for the running `serve` to add
//! someone else's PR to a group, through intake. Unlike `start_requests`,
//! the command waits for the answer, and withdraws a request `serve` never
//! took, so nothing it asked for happens later by surprise.

use std::time::Duration;

use color_eyre::eyre::{Result, WrapErr};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use sanic_core::{pr::PrKey, repo::RepoName};

use crate::{NOW, Store};

/// How long a request waits for `serve` to take it. The command withdraws
/// one still waiting after this; `serve` takes none older, and clears
/// untaken ones twice as old, which a command killed while waiting left
/// behind, so a `serve` started later never acts on them.
pub const GROUP_REQUEST_TAKE: Duration = Duration::from_secs(10);

/// A request `serve` took: add `key` to the group named `label`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupRequest {
    pub id: i64,
    pub key: PrKey,
    /// The group's name as typed, not yet parsed.
    pub label: String,
}

/// Where a request stands, as the command that made it polls it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupRequestState {
    /// `serve` hasn't taken it.
    Waiting,
    /// `serve` is working on it.
    Taken,
    /// `serve` answered: whether the PR joined the group, and what came of
    /// it in words.
    Answered { added: bool, answer: String },
    /// No such request: it was withdrawn or read already.
    Gone,
}

impl Store {
    /// Asks the running `serve` to add `key` to the group named `label`.
    /// Returns the request's id, to poll with [`Store::group_request`].
    pub fn request_group_add(&self, key: &PrKey, label: &str) -> Result<i64> {
        self.conn
            .execute(
                &format!(
                    "INSERT INTO group_requests (repo, number, label, requested_at)
                     VALUES (?1, ?2, ?3, {NOW})"
                ),
                params![key.repo.to_string(), key.number, label],
            )
            .wrap_err_with(|| format!("asking serve to add {} to a group", key.url()))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Takes the requests no `serve` has taken, oldest first, marking them
    /// taken in the same transaction, so a command can't withdraw one
    /// `serve` is working on.
    pub fn take_group_requests(&mut self) -> Result<Vec<GroupRequest>> {
        // Immediate: it writes after reading, and a command's request
        // landing in between would otherwise fail it as busy.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let secs = GROUP_REQUEST_TAKE.as_secs();
        let since = |n: u64| format!("strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-{n} seconds')");
        tx.execute(
            &format!(
                "DELETE FROM group_requests WHERE taken_at IS NULL AND requested_at < {}",
                since(secs * 2)
            ),
            [],
        )?;
        let fresh = format!("taken_at IS NULL AND requested_at >= {}", since(secs));
        let rows = tx
            .prepare(&format!(
                "SELECT id, repo, number, label FROM group_requests WHERE {fresh} ORDER BY id"
            ))?
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let ids: Vec<i64> = rows.iter().map(|row| row.0).collect();
        for id in &ids {
            tx.execute(
                &format!("UPDATE group_requests SET taken_at = {NOW} WHERE id = ?1"),
                [id],
            )?;
        }
        tx.commit().wrap_err("taking group requests")?;
        rows.into_iter()
            .map(|(id, repo, number, label)| {
                Ok(GroupRequest {
                    id,
                    key: PrKey {
                        repo: RepoName::parse(&repo)?,
                        number,
                    },
                    label,
                })
            })
            .collect()
    }

    /// Answers request `id`: whether the PR joined the group, and what came
    /// of it in words.
    pub fn answer_group_request(&self, id: i64, added: bool, answer: &str) -> Result<()> {
        self.conn
            .execute(
                &format!(
                    "UPDATE group_requests SET answered_at = {NOW}, added = ?2, answer = ?3
                     WHERE id = ?1"
                ),
                params![id, added, answer],
            )
            .wrap_err("answering a group request")?;
        Ok(())
    }

    /// Where request `id` stands. An answered one is deleted as it's read.
    pub fn group_request(&self, id: i64) -> Result<GroupRequestState> {
        let row: Option<(bool, Option<bool>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT taken_at IS NOT NULL, added, answer FROM group_requests WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        Ok(match row {
            None => GroupRequestState::Gone,
            Some((_, Some(added), Some(answer))) => {
                self.conn
                    .execute("DELETE FROM group_requests WHERE id = ?1", [id])?;
                GroupRequestState::Answered { added, answer }
            }
            Some((true, _, _)) => GroupRequestState::Taken,
            Some((false, _, _)) => GroupRequestState::Waiting,
        })
    }

    /// Withdraws request `id` if no `serve` has taken it. `false` if one
    /// has, or it's gone.
    pub fn withdraw_group_request(&self, id: i64) -> Result<bool> {
        let deleted = self.conn.execute(
            "DELETE FROM group_requests WHERE id = ?1 AND taken_at IS NULL",
            [id],
        )?;
        Ok(deleted == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(number: u32) -> PrKey {
        PrKey {
            repo: RepoName::new("sanic", "zone"),
            number,
        }
    }

    #[test]
    fn a_request_is_taken_once_answered_and_read_once() {
        let mut store = Store::open_in_memory().unwrap();
        let id = store.request_group_add(&key(1), "chili dogs").unwrap();
        assert_eq!(store.group_request(id).unwrap(), GroupRequestState::Waiting);
        let taken = store.take_group_requests().unwrap();
        assert_eq!(
            taken,
            [GroupRequest {
                id,
                key: key(1),
                label: "chili dogs".into()
            }]
        );
        assert!(store.take_group_requests().unwrap().is_empty());
        assert_eq!(store.group_request(id).unwrap(), GroupRequestState::Taken);
        // Taken: too late to withdraw.
        assert!(!store.withdraw_group_request(id).unwrap());
        store.answer_group_request(id, true, "Added it.").unwrap();
        assert_eq!(
            store.group_request(id).unwrap(),
            GroupRequestState::Answered {
                added: true,
                answer: "Added it.".into()
            }
        );
        assert_eq!(store.group_request(id).unwrap(), GroupRequestState::Gone);
    }

    /// A request older than a command waits was left by one killed while
    /// waiting: `serve` never takes it, and clears it once it's twice that.
    #[test]
    fn a_stale_request_is_never_taken_and_is_cleared() {
        let mut store = Store::open_in_memory().unwrap();
        let age = |store: &Store, id: i64, secs: u64| {
            store
                .conn
                .execute(
                    &format!(
                        "UPDATE group_requests SET requested_at =
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-{secs} seconds') WHERE id = ?1"
                    ),
                    [id],
                )
                .unwrap();
        };
        let secs = GROUP_REQUEST_TAKE.as_secs();
        let late = store.request_group_add(&key(1), "chili dogs").unwrap();
        age(&store, late, secs + 2);
        let left = store.request_group_add(&key(2), "chili dogs").unwrap();
        age(&store, left, secs * 2 + 2);
        let fresh = store.request_group_add(&key(3), "chili dogs").unwrap();
        let taken = store.take_group_requests().unwrap();
        assert_eq!(taken.iter().map(|r| r.id).collect::<Vec<_>>(), [fresh]);
        // The late one is still the command's to withdraw.
        assert_eq!(
            store.group_request(late).unwrap(),
            GroupRequestState::Waiting
        );
        assert!(store.withdraw_group_request(late).unwrap());
        assert_eq!(store.group_request(left).unwrap(), GroupRequestState::Gone);
    }

    #[test]
    fn a_request_nobody_took_is_withdrawn() {
        let mut store = Store::open_in_memory().unwrap();
        let id = store.request_group_add(&key(2), "rings").unwrap();
        assert!(store.withdraw_group_request(id).unwrap());
        assert!(store.take_group_requests().unwrap().is_empty());
        assert_eq!(store.group_request(id).unwrap(), GroupRequestState::Gone);
    }
}
