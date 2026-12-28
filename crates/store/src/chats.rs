//! The chats that may ask `serve` for repositories and code searches.

use color_eyre::eyre::{Result, WrapErr};
use rusqlite::{OptionalExtension, Row, TransactionBehavior, params};

use crate::{NOW, Store};

/// Whose agent asks for something: a run's own, or a chat's that goes on in
/// that run's session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Asker {
    pub run: i64,
    pub chat: Option<i64>,
}

impl From<i64> for Asker {
    fn from(run: i64) -> Self {
        Self { run, chat: None }
    }
}

/// A chat whose agent has the tools, until it's closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenChat {
    pub id: i64,
    pub run: i64,
    /// The run whose worktree it's in.
    pub worktree_run: i64,
    pub allow_edits: bool,
    /// Whether it's a command `sanic-review chat` printed, not one it runs.
    pub printed: bool,
}

const COLUMNS: &str = "id, run_id, worktree_run, allow_edits, printed";

fn open_chat(row: &Row<'_>) -> rusqlite::Result<OpenChat> {
    Ok(OpenChat {
        id: row.get(0)?,
        run: row.get(1)?,
        worktree_run: row.get(2)?,
        allow_edits: row.get(3)?,
        printed: row.get(4)?,
    })
}

impl Store {
    /// Opens a chat with `run` in the worktree of `worktree_run`, in place of
    /// any other there. `ready` gets it before anyone else can see it, and what that
    /// gives is given back; the chat isn't opened if it fails.
    pub fn open_chat<T>(
        &mut self,
        run: i64,
        worktree_run: i64,
        allow_edits: bool,
        printed: bool,
        ready: impl FnOnce(&OpenChat) -> Result<T>,
    ) -> Result<(OpenChat, T)> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            &format!(
                "UPDATE chats SET closed_at = {NOW} WHERE worktree_run = ?1 AND closed_at IS NULL"
            ),
            [worktree_run],
        )?;
        tx.execute(
            &format!(
                "INSERT INTO chats (run_id, worktree_run, opened_at, allow_edits, printed)
                 VALUES (?1, ?2, {NOW}, ?3, ?4)"
            ),
            params![run, worktree_run, allow_edits, printed],
        )
        .wrap_err_with(|| format!("opening a chat with run {run}"))?;
        let chat = OpenChat {
            id: tx.last_insert_rowid(),
            run,
            worktree_run,
            allow_edits,
            printed,
        };
        let made = ready(&chat)?;
        tx.commit()?;
        Ok((chat, made))
    }

    /// Chat `id`, unless it's closed.
    pub fn chat(&self, id: i64) -> Result<Option<OpenChat>> {
        let sql = format!("SELECT {COLUMNS} FROM chats WHERE id = ?1 AND closed_at IS NULL");
        let mut stmt = self.conn.prepare_cached(&sql)?;
        Ok(stmt.query_row([id], open_chat).optional()?)
    }

    /// Whether a chat with `run` that could ask for something was ever opened.
    pub fn had_chat(&self, run: i64) -> Result<bool> {
        let sql = "SELECT EXISTS (SELECT 1 FROM chats WHERE run_id = ?1)";
        Ok(self.conn.query_row(sql, [run], |row| row.get(0))?)
    }

    /// Every chat that isn't closed.
    pub fn open_chats(&self) -> Result<Vec<OpenChat>> {
        let sql = format!("SELECT {COLUMNS} FROM chats WHERE closed_at IS NULL ORDER BY id");
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let chats = stmt.query_map([], open_chat)?;
        Ok(chats.collect::<rusqlite::Result<_>>()?)
    }

    /// Closes chat `id`, which gets nothing more. Does nothing for one that
    /// is already.
    pub fn close_chat(&self, id: i64) -> Result<()> {
        self.conn
            .execute(
                &format!("UPDATE chats SET closed_at = {NOW} WHERE id = ?1 AND closed_at IS NULL"),
                [id],
            )
            .wrap_err_with(|| format!("closing chat {id}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::references::tests::{queue, store};

    #[test]
    fn a_run_had_a_chat_once_that_is_closed() {
        let mut store = store();
        let run = queue(&mut store, "h1");
        assert!(!store.had_chat(run).unwrap());
        let (chat, ()) = store.open_chat(run, run, false, false, |_| Ok(())).unwrap();
        store.close_chat(chat.id).unwrap();
        assert!(store.had_chat(run).unwrap());
    }

    #[test]
    fn a_worktree_has_one_open_chat() {
        let mut store = store();
        let [run, later] = ["h1", "h2"].map(|head| queue(&mut store, head));
        let open = |store: &mut Store, of, edits| {
            let opened = store.open_chat(of, run, edits, false, |_| Ok(()));
            opened.unwrap().0
        };
        let first = open(&mut store, run, false);
        assert_eq!(store.chat(first.id).unwrap().as_ref(), Some(&first));
        let second = open(&mut store, later, true);
        assert_eq!(store.chat(first.id).unwrap(), None);
        assert_eq!(store.open_chats().unwrap(), std::slice::from_ref(&second));
        assert!(second.allow_edits && second.id > first.id);

        // One that couldn't be made ready changes nothing.
        let failed = store.open_chat(run, run, false, false, |_| {
            Err::<(), _>(color_eyre::eyre::eyre!("no lock"))
        });
        assert!(failed.is_err());
        assert_eq!(store.open_chats().unwrap(), std::slice::from_ref(&second));

        store.close_chat(second.id).unwrap();
        assert_eq!(store.chat(second.id).unwrap(), None);
        // One that ended is never taken for a later one.
        assert!(open(&mut store, run, false).id > second.id);
    }
}
