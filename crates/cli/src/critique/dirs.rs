//! Where critiques are kept: a directory for each, by number, and the mirrors
//! they share.

use std::{
    fs::{DirBuilder, File, OpenOptions, TryLockError},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use color_eyre::eyre::{Result, WrapErr, bail};

/// What stays of a critique once it's over. No database is among it, so
/// nothing can offer its drafts to be posted.
const KEPT: [&str; 4] = ["critique.json", "runs", "question", "mirrors"];

pub struct Critiques {
    dir: PathBuf,
}

/// A critique's directory, held for as long as it runs.
pub struct Dir {
    pub path: PathBuf,
    lock: PathBuf,
    _held: File,
}

fn private_dir(path: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .wrap_err_with(|| format!("creating {}", path.display()))
}

fn lock_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .wrap_err_with(|| format!("opening {}", path.display()))
}

impl Critiques {
    /// Opens `dir`, making it if it isn't there, and cleans up after the
    /// critiques there that were killed. Refuses one that `serve` has its data
    /// in, `data_dir` or any other: nothing here may touch that.
    pub fn open(dir: &Path, data_dir: &Path) -> Result<Self> {
        let real = |path: &Path| {
            // Its parents may be links even if it's not there yet.
            let there = path.ancestors().find(|p| p.exists());
            there
                .and_then(|there| {
                    let rest = path.strip_prefix(there).ok()?;
                    Some(there.canonicalize().ok()?.join(rest))
                })
                .unwrap_or_else(|| path.to_owned())
        };
        let mut above = real(dir);
        let data_dir = real(data_dir);
        if data_dir.starts_with(&above) {
            bail!(
                "critiques can't be kept in {}, where `serve` has its data",
                dir.display()
            );
        }
        loop {
            if above == data_dir || above.join("state.db").exists() {
                bail!(
                    "critiques can't be kept in {}: `serve` has its data in {}",
                    dir.display(),
                    above.display()
                );
            }
            if !above.pop() {
                break;
            }
        }
        private_dir(dir)?;
        let critiques = Self {
            dir: dir.to_owned(),
        };
        critiques.sweep()?;
        Ok(critiques)
    }

    /// Held while numbers are given out or cleaned up after, so that a lock
    /// that's just been made isn't taken for one that was left.
    fn numbers(&self) -> Result<File> {
        let lock = lock_file(&self.dir.join("numbers.lock"))?;
        lock.lock()
            .wrap_err("waiting for another critique to start")?;
        Ok(lock)
    }

    fn lock_path(&self, n: u64) -> PathBuf {
        self.dir.join(format!("{n}.lock"))
    }

    fn numbered(&self, suffix: &str) -> Result<Vec<u64>> {
        let entries = std::fs::read_dir(&self.dir)
            .wrap_err_with(|| format!("reading {}", self.dir.display()))?;
        let number = |entry: std::io::Result<std::fs::DirEntry>| {
            let name = entry.ok()?.file_name();
            name.to_str()?.strip_suffix(suffix)?.parse().ok()
        };
        Ok(entries.filter_map(number).collect())
    }

    fn sweep(&self) -> Result<()> {
        let _numbers = self.numbers()?;
        for n in self.numbered(".lock")? {
            let path = self.lock_path(n);
            let lock = lock_file(&path)?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(err)) => {
                    return Err(err).wrap_err_with(|| format!("locking {}", path.display()));
                }
            }
            tidy(&self.dir.join(n.to_string()))?;
            remove(&path)?;
        }
        Ok(())
    }

    /// The next critique's directory.
    pub fn next(&self) -> Result<Dir> {
        let _numbers = self.numbers()?;
        let taken = [self.numbered("")?, self.numbered(".lock")?].concat();
        let n = taken.into_iter().max().unwrap_or(0) + 1;
        let lock = self.lock_path(n);
        let held = lock_file(&lock)?;
        held.lock()
            .wrap_err_with(|| format!("locking {}", lock.display()))?;
        let path = self.dir.join(n.to_string());
        private_dir(&path)?;
        Ok(Dir {
            path,
            lock,
            _held: held,
        })
    }
}

impl Dir {
    /// Removes all but what's kept.
    pub fn close(self) -> Result<()> {
        tidy(&self.path)?;
        remove(&self.lock)
    }

    /// Has a review here use the mirrors every critique does, so only the first
    /// of a repository clones it.
    pub fn share_mirrors(&self) -> Result<()> {
        let mirrors = self.path.with_file_name("mirrors");
        private_dir(&mirrors)?;
        std::os::unix::fs::symlink("../mirrors", self.path.join("mirrors"))
            .wrap_err_with(|| format!("linking to {}", mirrors.display()))
    }

    /// Removes all of it, for a critique that came to nothing.
    pub fn discard(self) -> Result<()> {
        remove(&self.path)?;
        remove(&self.lock)
    }
}

fn remove(path: &Path) -> Result<()> {
    let removed = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(err) => Err(err),
    };
    match removed {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            Err(err).wrap_err_with(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn tidy(dir: &Path) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries.wrap_err_with(|| format!("reading {}", dir.display()))?,
    };
    for entry in entries {
        let entry = entry.wrap_err_with(|| format!("reading {}", dir.display()))?;
        if !KEPT.iter().any(|kept| entry.file_name() == *kept) {
            remove(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap();
        let mut names: Vec<_> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_killed_critiques_leftovers_go_and_a_running_ones_stay() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (dir, data) = (tmp.path().join("critiques"), tmp.path().join("data"));
        let critiques = Critiques::open(&dir, &data).unwrap();
        let [killed, running] = [(); 2].map(|()| critiques.next().unwrap());
        for of in [&killed, &running] {
            std::fs::create_dir_all(of.path.join("runs/1")).unwrap();
            std::fs::create_dir_all(of.path.join("worktrees/1")).unwrap();
            std::fs::write(of.path.join("state.db"), "").unwrap();
        }
        // Its lock goes with its process, and the file stays.
        drop(killed);
        let critiques = Critiques::open(&dir, &data).unwrap();
        assert_eq!(names(&dir.join("1")), ["runs"]);
        assert_eq!(names(&dir.join("2")), ["runs", "state.db", "worktrees"]);
        let next = critiques.next().unwrap();
        assert_eq!(next.path, dir.join("3"));
        next.discard().unwrap();
        running.close().unwrap();
        assert_eq!(names(&dir), ["1", "2", "numbers.lock"]);
        assert_eq!(names(&dir.join("2")), ["runs"]);
    }

    #[test]
    fn a_data_directory_of_serves_is_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let data = tmp.path().join("data");
        let other = tmp.path().join("other");
        std::fs::create_dir(&data).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("state.db"), "").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&data, &link).unwrap();
        for dir in [
            &data,
            &data.join("in"),
            &link.join("in"),
            &other,
            &other.join("in"),
        ] {
            assert!(Critiques::open(dir, &data).is_err(), "{}", dir.display());
        }
        assert!(Critiques::open(tmp.path(), &data).is_err());
        assert_eq!(names(&data), Vec::<String>::new());
        assert_eq!(names(&other), ["state.db"]);
    }
}
