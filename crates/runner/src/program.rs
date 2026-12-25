//! The `sanic-review` this process runs as, to start again.

use std::path::{Path, PathBuf};

use color_eyre::eyre::{Result, WrapErr};

/// The path of the `sanic-review` this is. If an update has replaced the file
/// since this process started, it's the new one's: Linux says then that this
/// one's was deleted, and there's nothing left there to start.
pub fn own() -> Result<PathBuf> {
    let path = std::env::current_exe().wrap_err("finding sanic-review's own path")?;
    Ok(replaced_by(&path).unwrap_or(path))
}

/// What's at the path that Linux marks `path` as deleted from, if anything
/// is, and `path` isn't a file whose name ends that way.
fn replaced_by(path: &Path) -> Option<PathBuf> {
    let was = PathBuf::from(path.to_str()?.strip_suffix(" (deleted)")?);
    (!path.exists() && was.exists()).then_some(was)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_program_is_found_where_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sanic-review");
        let marked = dir.path().join("sanic-review (deleted)");
        assert_eq!(replaced_by(&marked), None);
        std::fs::write(&path, "new").unwrap();
        assert_eq!(replaced_by(&marked), Some(path.clone()));
        assert_eq!(replaced_by(&path), None);
        std::fs::write(&marked, "called that").unwrap();
        assert_eq!(replaced_by(&marked), None);
    }
}
