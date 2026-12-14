//! `sanic-review install-skill`: writes the Claude Code skill that teaches
//! agents to group the PRs they open with `labels add`, under the user's
//! own skills. It's the user's skill, run by their own agents: a review
//! run never loads it, since only the skills a profile names are linked
//! into a run's `sanic` plugin.

use std::path::{Path, PathBuf};

use color_eyre::{
    Section,
    eyre::{Result, WrapErr, eyre},
};

/// The skill `install-skill` writes, as checked in.
pub const SKILL: &str = include_str!("../../../.claude/skills/sanic-review/SKILL.md");

/// Claude Code's config directory: `$CLAUDE_CONFIG_DIR`, else `~/.claude`.
fn claude_dir() -> Result<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(std::env::home_dir()
            .ok_or_else(|| eyre!("cannot determine the home directory"))?
            .join(".claude")),
    }
}

pub fn install(force: bool) -> Result<()> {
    println!("{}", install_in(&claude_dir()?, force)?);
    Ok(())
}

/// Writes the skill under `base`'s `skills/sanic-review/`. A copy there
/// that differs, perhaps edited, is only replaced with `force`. Returns
/// what to print.
fn install_in(base: &Path, force: bool) -> Result<String> {
    let path = base.join("skills").join("sanic-review").join("SKILL.md");
    match std::fs::read_to_string(&path) {
        Ok(existing) if existing == SKILL => {
            return Ok(format!("{} is already up to date", path.display()));
        }
        Ok(_) if !force => {
            return Err(eyre!(
                "{} exists and differs from this version's skill",
                path.display()
            )
            .suggestion("pass --force to replace it"));
        }
        _ => {}
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).wrap_err_with(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(&path, SKILL).wrap_err_with(|| format!("writing {}", path.display()))?;
    Ok(format!("Wrote {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skill_has_frontmatter_claude_code_reads() {
        assert!(SKILL.starts_with("---\nname: sanic-review\ndescription: "));
        assert!(SKILL.contains("sanic-review labels add"));
    }

    #[test]
    fn install_writes_once_and_replaces_an_edited_copy_only_when_forced() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("skills/sanic-review/SKILL.md");
        let out = install_in(dir.path(), false).unwrap();
        assert_eq!(out, format!("Wrote {}", path.display()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SKILL);
        let out = install_in(dir.path(), false).unwrap();
        assert!(out.ends_with("is already up to date"), "{out}");

        std::fs::write(&path, "edited").unwrap();
        let err = install_in(dir.path(), false).unwrap_err();
        assert!(err.to_string().contains("differs"), "{err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited");
        install_in(dir.path(), true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SKILL);
    }
}
