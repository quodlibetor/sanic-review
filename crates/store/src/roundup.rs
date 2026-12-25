//! Reads the tags pr-roundup kept, which `sanic-review labels import`
//! turns into groups.

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use rusqlite::Connection;
use sanic_core::{pr::PrKey, repo::RepoName};

/// A PR pr-roundup had tagged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundupTag {
    pub tag: String,
    pub key: PrKey,
}

/// Every tagged PR in the pr-roundup database at `path`, by tag, then repo
/// and number. A private copy is what's opened, as `SQLite` writes files
/// beside a database in WAL mode even to read it: nothing is written in the
/// database's directory, and a missing one isn't created.
pub fn read_roundup_tags(path: &Path) -> Result<Vec<RoundupTag>> {
    let reading = || format!("reading pr-roundup's tags from {}", path.display());
    // Readable by you alone, and removed when this returns.
    let dir = tempfile::TempDir::new().wrap_err("making a directory for a copy")?;
    let copied = copy(path, dir.path()).wrap_err_with(reading)?;
    let conn = Connection::open(copied).wrap_err_with(reading)?;
    let mut statement = conn
        .prepare("SELECT pr_id, tag, snapshot FROM tags")
        .wrap_err_with(reading)?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .wrap_err_with(reading)?;
    let mut tags = Vec::new();
    for row in rows {
        let (id, tag, snapshot): (String, String, String) = row.wrap_err_with(reading)?;
        let key = key_of(&snapshot)
            .wrap_err_with(|| format!("reading pr-roundup's copy of the PR with id {id:?}"))?;
        tags.push(RoundupTag { tag, key });
    }
    tags.sort_by_cached_key(|t| (t.tag.clone(), t.key.repo.to_string(), t.key.number));
    Ok(tags)
}

/// Copies the database at `path` into `dir`, with what `SQLite` keeps of it
/// beside it: a write-ahead log holds commits the database doesn't have
/// yet, and a journal undoes a write that was cut short. Returns the copy's
/// path. The files belong together, so if pr-roundup writes to one while
/// they're copied, they're copied again.
fn copy(path: &Path, dir: &Path) -> Result<PathBuf> {
    const TRIES: u32 = 5;
    // `SQLite` names the files beside a link's target after the target.
    let path = path.canonicalize()?;
    let to = dir.join("tags.db");
    let files = ["", "-wal", "-journal"].map(|suffix| (beside(&path, suffix), beside(&to, suffix)));
    let stamps = || -> io::Result<Vec<Option<(u64, SystemTime)>>> {
        files
            .iter()
            .map(|(from, _)| match fs::metadata(from) {
                Ok(meta) => Ok(Some((meta.len(), meta.modified()?))),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            })
            .collect()
    };
    for _ in 0..TRIES {
        let before = stamps()?;
        for ((from, to), stamp) in files.iter().zip(&before) {
            let copied = match stamp {
                // Not `fs::copy`, which would keep a read-only file so.
                Some(_) => fs::read(from).and_then(|bytes| fs::write(to, bytes)),
                None => fs::remove_file(to),
            };
            match copied {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
                // One that's gone since shows in the stamps.
                _ => {}
            }
        }
        if stamps()? == before {
            return Ok(to);
        }
    }
    bail!("pr-roundup keeps writing to it; stop it and try again")
}

/// The file `SQLite` keeps beside the database `path` under `suffix`.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

/// The PR `snapshot`, pr-roundup's JSON copy of one, is of.
fn key_of(snapshot: &str) -> Result<PrKey> {
    let snapshot: serde_json::Value = serde_json::from_str(snapshot)?;
    let repo = snapshot["repo"]
        .as_str()
        .ok_or_else(|| eyre!("it names no repo"))?;
    let number = snapshot["number"]
        .as_u64()
        .ok_or_else(|| eyre!("it has no number"))?;
    Ok(PrKey {
        repo: RepoName::parse(repo)?,
        number: u32::try_from(number)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tags_without_writing() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("tags.db");
        // A missing database is an error, and isn't created.
        assert!(read_roundup_tags(&path).is_err());
        assert!(!path.exists());

        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            r#"CREATE TABLE tags (pr_id TEXT PRIMARY KEY, tag TEXT NOT NULL, snapshot TEXT NOT NULL);
               INSERT INTO tags VALUES
                 ('b', 'spin dash', '{"repo": "sanic/zone", "number": 12, "status": "Merged"}'),
                 ('a', 'spin dash', '{"repo": "sanic/zone", "number": 3, "title": "Rings"}'),
                 ('c', 'emeralds', '{"repo": "sanic/zone", "number": 20}');"#,
        )
        .unwrap();
        drop(conn);
        let before = std::fs::read(&path).unwrap();
        let tags = read_roundup_tags(&path).unwrap();
        let read: Vec<(&str, u32)> = tags.iter().map(|t| (&*t.tag, t.key.number)).collect();
        assert_eq!(
            read,
            [("emeralds", 20), ("spin dash", 3), ("spin dash", 12)]
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Every file in `dir`, with its contents.
    fn contents(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect();
        files.sort();
        files
    }

    /// A database in WAL mode is read with what only its log has, and
    /// nothing beside it is made or changed, open elsewhere or not.
    #[test]
    fn reads_a_wal_database_without_touching_its_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("tags.db");
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            r#"CREATE TABLE tags (pr_id TEXT PRIMARY KEY, tag TEXT NOT NULL, snapshot TEXT NOT NULL);
               INSERT INTO tags VALUES ('a', 'rings', '{"repo": "sanic/zone", "number": 1}');
               PRAGMA wal_checkpoint(TRUNCATE);
               INSERT INTO tags VALUES ('b', 'rings', '{"repo": "sanic/zone", "number": 2}');"#,
        )
        .unwrap();
        let numbers = || -> Vec<u32> {
            let tags = read_roundup_tags(&path).unwrap();
            tags.iter().map(|t| t.key.number).collect()
        };
        let before = contents(dir.path());
        assert!(
            before
                .iter()
                .any(|(path, log)| { path.ends_with("tags.db-wal") && !log.is_empty() })
        );
        assert_eq!(numbers(), [1, 2]);
        assert_eq!(contents(dir.path()), before);

        // Closed, it's in WAL mode still, with no files beside it.
        drop(conn);
        let before = contents(dir.path());
        assert_eq!(before.len(), 1);
        assert_eq!(numbers(), [1, 2]);
        assert_eq!(contents(dir.path()), before);
    }

    #[test]
    fn a_copy_that_names_no_pr_is_an_error() {
        for snapshot in [
            "{",
            "{}",
            r#"{"repo": "sanic/zone"}"#,
            r#"{"repo": "zone", "number": 1}"#,
        ] {
            assert!(key_of(snapshot).is_err(), "{snapshot}");
        }
    }
}
