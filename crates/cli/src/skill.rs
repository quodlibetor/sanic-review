//! `sanic-review install-skill`: writes the Claude Code skills that teach
//! agents to group the PRs they open with `labels add`, and to write a data
//! tool, under the user's own skills. They're the user's, for their own
//! agents: a review run never loads them, since only the skills a profile
//! names, and its data tools', are in a run's `sanic` plugin.

use std::path::{Path, PathBuf};

use color_eyre::{
    Section,
    eyre::{Result, WrapErr, eyre},
};

/// The skills `install-skill` writes, as checked in, by name.
const SKILLS: [(&str, &str); 2] = [
    (
        "sanic-review",
        include_str!("../../../.claude/skills/sanic-review/SKILL.md"),
    ),
    (
        "sanic-review-tools",
        include_str!("../../../.claude/skills/sanic-review-tools/SKILL.md"),
    ),
];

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

/// Writes each skill under `base`'s `skills/<name>/`. A copy there that
/// differs, perhaps edited, is only replaced with `force`, and keeps none of the
/// others from being written. Returns what to print.
fn install_in(base: &Path, force: bool) -> Result<String> {
    let mut said = Vec::new();
    let mut differ = Vec::new();
    for (name, skill) in SKILLS {
        let path = base.join("skills").join(name).join("SKILL.md");
        match std::fs::read_to_string(&path) {
            Ok(existing) if existing == skill => {
                said.push(format!("{} is already up to date", path.display()));
                continue;
            }
            Ok(_) if !force => {
                differ.push(path.display().to_string());
                continue;
            }
            _ => {}
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).wrap_err_with(|| format!("creating {}", dir.display()))?;
        }
        std::fs::write(&path, skill).wrap_err_with(|| format!("writing {}", path.display()))?;
        said.push(format!("Wrote {}", path.display()));
    }
    if differ.is_empty() {
        return Ok(said.join("\n"));
    }
    said.push(format!(
        "{} exists and differs from this version's skill",
        differ.join(" and ")
    ));
    Err(eyre!("{}", said.join("\n")).suggestion("pass --force to replace it"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skills_have_frontmatter_claude_code_reads() {
        for (name, skill) in SKILLS {
            assert!(skill.starts_with(&format!("---\nname: {name}\ndescription: ")));
        }
        assert!(SKILLS[0].1.contains("sanic-review labels add"));
    }

    /// Its example has to be a block that `tools check` would take.
    #[test]
    fn the_data_tool_that_the_skill_shows_is_one() {
        let (_, example) = SKILLS[1].1.split_once("```toml\n").unwrap();
        let (example, _) = example.split_once("```").unwrap();
        let tools = sanic_core::data_tools::parse_block(example, Path::new("/")).unwrap();
        assert_eq!(tools[0].params.len(), 3);
    }

    #[test]
    fn install_writes_once_and_replaces_an_edited_copy_only_when_forced() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = |name: &str| dir.path().join(format!("skills/{name}/SKILL.md"));
        let read = |name| std::fs::read_to_string(path(name)).unwrap();
        let out = install_in(dir.path(), false).unwrap();
        for (name, skill) in SKILLS {
            assert!(out.contains(&format!("Wrote {}", path(name).display())));
            assert_eq!(read(name), skill);
        }
        let out = install_in(dir.path(), false).unwrap();
        assert!(!out.contains("Wrote"), "{out}");

        let [(edited, skill), (other, others)] = SKILLS;
        std::fs::write(path(edited), "edited").unwrap();
        std::fs::remove_file(path(other)).unwrap();
        let err = install_in(dir.path(), false).unwrap_err();
        assert!(err.to_string().contains("differs"), "{err}");
        assert_eq!((&*read(edited), &*read(other)), ("edited", others));
        install_in(dir.path(), true).unwrap();
        assert_eq!(read(edited), skill);
    }
}
