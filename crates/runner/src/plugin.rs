//! The `sanic` plugin: a profile's skills, linked into a run's directory so
//! `claude --plugin-dir` loads them, which `--restricted` otherwise doesn't.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use color_eyre::eyre::{Result, WrapErr, ensure};
use sanic_core::data_tools::DataTool;

/// The plugin's name, which prefixes each of its skills: `sanic:<skill>`.
pub const NAME: &str = "sanic";

/// A built plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plugin {
    /// What `--plugin-dir` gets.
    pub dir: PathBuf,
    /// Each skill's name and the directory it links to, or its copy's.
    pub skills: BTreeMap<String, PathBuf>,
}

impl Plugin {
    /// How the agent invokes `skill` through the Skill tool.
    #[must_use]
    pub fn invocable(skill: &str) -> String {
        format!("{NAME}:{skill}")
    }
}

/// Builds the plugin in `dir` from `sources`, each a skill directory (one
/// holding a `SKILL.md`) or a directory of them. A name in more than one
/// source keeps its first. Sources under `refused` are skipped: they're PR
/// checkouts, whose skills aren't trusted. `url` is the PR's, for logs.
pub fn build(dir: &Path, sources: &[PathBuf], refused: &Path, url: &str) -> Result<Plugin> {
    let refused = refused
        .canonicalize()
        .unwrap_or_else(|_| refused.to_owned());
    let mut skills: BTreeMap<String, PathBuf> = BTreeMap::new();
    for source in sources {
        let Ok(real) = source.canonicalize() else {
            tracing::warn!(url, dir = %source.display(), "skills directory is missing; skipping it");
            continue;
        };
        if real.starts_with(&refused) {
            tracing::warn!(url, dir = %source.display(), "skills directory is a PR checkout; skipping it");
            continue;
        }
        warn_if_off_default_branch(&real, url);
        for (name, skill) in skill_dirs(&real)? {
            // A skill dir may itself be a link, into a PR checkout too.
            let Ok(skill) = skill.canonicalize() else {
                continue;
            };
            if skill.starts_with(&refused) {
                tracing::warn!(url, skill = %skill.display(), "skill is in a PR checkout; skipping it");
                continue;
            }
            if !skill.starts_with(&real) {
                warn_if_off_default_branch(&skill, url);
            }
            match skills.get(&name) {
                Some(kept) => tracing::warn!(
                    url,
                    skill = name,
                    kept = %kept.display(),
                    skipped = %skill.display(),
                    "two skills share a name; the first configured is used"
                ),
                None => {
                    skills.insert(name, skill);
                }
            }
        }
    }

    if dir.exists() {
        std::fs::remove_dir_all(dir).wrap_err_with(|| format!("clearing {}", dir.display()))?;
    }
    let manifest = dir.join(".claude-plugin");
    let links = dir.join("skills");
    std::fs::create_dir_all(&manifest)
        .and_then(|()| std::fs::create_dir_all(&links))
        .wrap_err_with(|| format!("creating {}", dir.display()))?;
    let json = serde_json::json!({
        "name": NAME,
        "description": "The review profile's skills, linked by sanic-review",
    });
    std::fs::write(manifest.join("plugin.json"), json.to_string())
        .wrap_err_with(|| format!("writing {}", manifest.display()))?;
    for (name, skill) in &skills {
        let link = links.join(name);
        std::os::unix::fs::symlink(skill, &link)
            .wrap_err_with(|| format!("linking {} to {}", link.display(), skill.display()))?;
    }
    let plugin = Plugin {
        dir: dir.to_owned(),
        skills,
    };
    plugin.list()?;
    Ok(plugin)
}

impl Plugin {
    /// Writes down where its skills are from.
    fn list(&self) -> Result<()> {
        let path = self.dir.join("skills.json");
        std::fs::write(&path, serde_json::to_string_pretty(&self.skills)?)
            .wrap_err_with(|| format!("writing {}", path.display()))
    }

    /// Adds the skill of each of `tools` that has one: a copy of the files that
    /// the config names, and nothing else of its directory, which can hold
    /// credentials. One that can't be copied, or whose name another skill has,
    /// is left out, with a warning. Returns the skill of each tool that has
    /// it. `data_dir` and `url` are as in [`skill_files`] and [`build`].
    pub fn teach(
        &mut self,
        tools: &[Arc<DataTool>],
        data_dir: &Path,
        url: &str,
    ) -> Result<BTreeMap<String, String>> {
        let mut taught = BTreeMap::new();
        for tool in tools {
            let (Some(skill), Some(name)) = (&tool.skill, tool.skill_name()) else {
                continue;
            };
            let copy = self.dir.join("skills").join(name);
            let had = self.skills.get(name);
            let linked = had.is_some_and(|had| skill.canonicalize().is_ok_and(|s| s == *had));
            if had.is_some_and(|had| *had != copy) && !linked {
                tracing::warn!(
                    url,
                    tool = tool.name,
                    skill = name,
                    "the profile has another skill of this name, so the data tool goes without its \
                     own"
                );
                continue;
            }
            if !linked {
                let copied = skill_files(tool, data_dir).and_then(|files| {
                    for (from, to) in files {
                        let to = copy.join(to);
                        std::fs::create_dir_all(to.parent().unwrap_or(&copy))
                            .and_then(|()| std::fs::copy(&from, &to))
                            .wrap_err_with(|| format!("copying {}", from.display()))?;
                    }
                    Ok(())
                });
                if let Err(err) = copied {
                    tracing::warn!(
                        url,
                        tool = tool.name,
                        "the data tool goes without its skill: {err:?}"
                    );
                    // What another tool with this skill copied stays.
                    if had.is_none() && copy.exists() {
                        std::fs::remove_dir_all(&copy)
                            .wrap_err_with(|| format!("removing {}", copy.display()))?;
                    }
                    continue;
                }
                warn_if_off_default_branch(skill, url);
                self.skills.insert(name.to_owned(), copy);
            }
            taught.insert(tool.name.clone(), name.to_owned());
        }
        self.list()?;
        Ok(taught)
    }
}

/// The files that make up the skill of `tool`, if it has one: where each is,
/// and its path in the skill. None may lead out of the skill's directory, be the
/// tool's `env_file`, or be in `data_dir`, where PRs are checked out.
pub fn skill_files(tool: &DataTool, data_dir: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let Some(skill) = &tool.skill else {
        return Ok(Vec::new());
    };
    let real = |path: &Path| {
        path.canonicalize()
            .wrap_err_with(|| format!("{} can't be opened", path.display()))
    };
    let dir = real(skill)?;
    let data_dir = data_dir.canonicalize().ok();
    let ours = |path: &Path| data_dir.as_ref().is_some_and(|data| path.starts_with(data));
    let env_file = tool.env_file.as_ref().and_then(|f| f.canonicalize().ok());
    let mut files = Vec::new();
    for file in
        std::iter::once(Path::new("SKILL.md")).chain(tool.skill_files.iter().map(PathBuf::as_path))
    {
        let from = real(&dir.join(file))?;
        ensure!(
            from.starts_with(&dir),
            "{} leads out of its skill's directory",
            dir.join(file).display()
        );
        ensure!(
            !ours(&from),
            "{} is in sanic-review's own directory, where PRs are checked out",
            from.display()
        );
        ensure!(from.is_file(), "{} isn't a file", from.display());
        let hidden = from
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".env"));
        ensure!(
            env_file.as_ref() != Some(&from) && !hidden,
            "{} holds variables, which agents never get",
            from.display()
        );
        files.push((from, file.to_owned()));
    }
    Ok(files)
}

/// `dir` itself if it holds a `SKILL.md`, else each child that does, by
/// name.
fn skill_dirs(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    if dir.join("SKILL.md").is_file() {
        return Ok(name(dir).map(|n| (n, dir.to_owned())).into_iter().collect());
    }
    let mut found: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
        .wrap_err_with(|| format!("reading {}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.join("SKILL.md").is_file())
        .filter_map(|p| Some((name(&p)?, p)))
        .collect();
    found.sort();
    Ok(found)
}

/// Warns when `dir` is in a git checkout of a branch other than its
/// remote's default: a PR branch checked out there would load the PR's
/// skills as yours.
fn warn_if_off_default_branch(dir: &Path, url: &str) {
    if let Some(branch) = off_default_branch(dir) {
        tracing::warn!(
            url,
            dir = %dir.display(),
            branch,
            "skills directory is in a checkout that isn't on its default branch; its skills load as yours"
        );
    }
}

/// The branch out in the git checkout that holds `dir`, `(none)` for a commit,
/// if it isn't its remote's default. `None` outside a checkout too.
#[must_use]
pub fn off_default_branch(dir: &Path) -> Option<String> {
    let (root, branch) = checkout_branch(dir)?;
    let off = match (&branch, default_branch(&root)) {
        (Some(branch), Some(default)) => *branch != default,
        (Some(branch), None) => !matches!(branch.as_str(), "main" | "master"),
        // Detached, as a jj working copy or a checked-out commit is.
        (None, _) => true,
    };
    off.then(|| branch.unwrap_or_else(|| "(none)".to_owned()))
}

/// The checkout holding `dir` and the branch it has checked out, `None` for
/// a detached head or a jj workspace without git; `None` outside a checkout.
fn checkout_branch(dir: &Path) -> Option<(PathBuf, Option<String>)> {
    let root = dir
        .ancestors()
        .find(|d| d.join(".git").exists() || d.join(".jj").exists())?;
    let git = root.join(".git");
    if !git.exists() {
        return Some((root.to_owned(), None));
    }
    let git_dir = if git.is_file() {
        let text = std::fs::read_to_string(&git).ok()?;
        PathBuf::from(text.strip_prefix("gitdir:")?.trim())
    } else {
        git
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let branch = head
        .trim()
        .strip_prefix("ref: refs/heads/")
        .map(String::from);
    Some((root.to_owned(), branch))
}

/// `origin`'s default branch as the checkout at `root` last fetched it.
fn default_branch(root: &Path) -> Option<String> {
    let git = root.join(".git");
    let common = if git.is_file() {
        let text = std::fs::read_to_string(&git).ok()?;
        let worktree = PathBuf::from(text.strip_prefix("gitdir:")?.trim());
        let common = std::fs::read_to_string(worktree.join("commondir")).ok()?;
        worktree.join(common.trim())
    } else {
        git
    };
    let head = std::fs::read_to_string(common.join("refs/remotes/origin/HEAD")).ok()?;
    let branch = head.trim().strip_prefix("ref: refs/remotes/origin/")?;
    Some(branch.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), "---\nname: x\n---\n").unwrap();
    }

    #[test]
    fn links_skill_dirs_and_dirs_of_them_first_name_winning() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        skill(&t.join("one/review"));
        skill(&t.join("many/review"));
        skill(&t.join("many/lint"));
        std::fs::create_dir_all(t.join("many/notes")).unwrap();

        let sources = [t.join("one/review"), t.join("many"), t.join("gone")];
        let plugin = build(&t.join("plugin"), &sources, &t.join("worktrees"), "u").unwrap();

        let names: Vec<_> = plugin.skills.keys().map(String::as_str).collect();
        assert_eq!(names, ["lint", "review"]);
        let real = |p: &str| t.join(p).canonicalize().unwrap();
        assert_eq!(plugin.skills["review"], real("one/review"));
        let link = t.join("plugin/skills/review");
        assert_eq!(std::fs::read_link(&link).unwrap(), real("one/review"));
        let manifest =
            std::fs::read_to_string(t.join("plugin/.claude-plugin/plugin.json")).unwrap();
        assert!(manifest.contains(r#""name":"sanic""#), "{manifest}");
        assert!(t.join("plugin/skills.json").is_file());
    }

    #[test]
    fn skips_skills_in_pr_checkouts() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        skill(&t.join("worktrees/7/.claude/skills/evil"));
        skill(&t.join("mine/good"));
        std::os::unix::fs::symlink(
            t.join("worktrees/7/.claude/skills/evil"),
            t.join("mine/linked"),
        )
        .unwrap();
        let sources = [t.join("worktrees/7/.claude/skills"), t.join("mine")];
        let plugin = build(&t.join("plugin"), &sources, &t.join("worktrees"), "u").unwrap();
        let names: Vec<_> = plugin.skills.keys().map(String::as_str).collect();
        assert_eq!(names, ["good"]);
    }

    #[test]
    fn a_data_tools_skill_is_copied_file_by_file() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        skill(&t.join("ops/log"));
        std::fs::create_dir_all(t.join("ops/log/docs")).unwrap();
        std::fs::write(t.join("ops/log/docs/indexes.md"), "rings").unwrap();
        std::fs::write(t.join("ops/log/.env"), "API_TOKEN=x").unwrap();
        std::fs::write(t.join("ops/log/vars"), "API_TOKEN=x").unwrap();
        std::fs::write(t.join("ops/secret.md"), "x").unwrap();
        for (to, link) in [("../secret.md", "out.md"), (".env", "in.md")] {
            std::os::unix::fs::symlink(to, t.join("ops/log").join(link)).unwrap();
        }
        skill(&t.join("data/worktrees/7/log"));
        let tool = |name: &str, skill: &str, files: &str| {
            let block = format!(
                "[data_tools.{name}]\ndescription = \"d\"\ncommand = [\"t\"]\n\
                 skill = \"{skill}\"\nskill_files = {files}\nenv_file = \"{}/ops/log/vars\"",
                t.display()
            );
            sanic_core::data_tools::parse_block(&block, t)
                .unwrap()
                .remove(0)
        };
        let teach = |sources: &[PathBuf], tools: &[Arc<DataTool>]| {
            let mut plugin = build(&t.join("plugin"), sources, &t.join("data"), "u").unwrap();
            let taught = plugin.teach(tools, &t.join("data"), "u").unwrap();
            (plugin, taught)
        };

        let good = tool("log", "ops/log", "[\"docs/indexes.md\"]");
        let (plugin, taught) = teach(&[], &[Arc::clone(&good), tool("tail", "ops/log", "[]")]);
        assert_eq!(taught["log"], "log");
        assert_eq!(taught["tail"], "log");
        let copy = t.join("plugin/skills/log");
        assert_eq!(plugin.skills["log"], copy);
        assert!(!copy.is_symlink() && copy.join("SKILL.md").is_file());
        assert!(copy.join("docs/indexes.md").is_file());
        assert_eq!(std::fs::read_dir(&copy).unwrap().count(), 2);

        for (skill, files) in [
            ("ops/log", "[\"out.md\"]"),
            ("ops/log", "[\"in.md\"]"),
            ("ops/log", "[\"gone.md\"]"),
            ("ops/log", "[\"docs\"]"),
            ("ops/gone", "[]"),
            ("data/worktrees/7/log", "[]"),
        ] {
            let bad = tool("log", skill, files);
            assert!(
                skill_files(&bad, &t.join("data")).is_err(),
                "{skill} {files}"
            );
            let (plugin, taught) = teach(&[], &[bad]);
            assert!(taught.is_empty() && plugin.skills.is_empty(), "{files}");
            assert!(!copy.exists());
        }

        // The profile's own of that name stays.
        skill(&t.join("mine/log"));
        let (plugin, taught) = teach(&[t.join("mine")], &[Arc::clone(&good)]);
        assert!(taught.is_empty());
        assert_eq!(
            plugin.skills["log"],
            t.join("mine/log").canonicalize().unwrap()
        );
        let (_, taught) = teach(&[t.join("ops")], &[good]);
        assert_eq!(taught["log"], "log");
    }

    #[test]
    fn reads_the_branch_a_checkout_and_its_worktree_have_out() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        std::fs::create_dir_all(t.join("repo/.git/refs/remotes/origin")).unwrap();
        std::fs::create_dir_all(t.join("repo/.git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(t.join("repo/a/b")).unwrap();
        std::fs::create_dir_all(t.join("wt/c")).unwrap();
        std::fs::write(t.join("repo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            t.join("repo/.git/refs/remotes/origin/HEAD"),
            "ref: refs/remotes/origin/trunk\n",
        )
        .unwrap();
        let wt_git = t.join("repo/.git/worktrees/wt");
        std::fs::write(wt_git.join("HEAD"), "ref: refs/heads/pr-9\n").unwrap();
        std::fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        std::fs::write(t.join("wt/.git"), format!("gitdir: {}\n", wt_git.display())).unwrap();

        let (root, branch) = checkout_branch(&t.join("repo/a/b")).unwrap();
        assert_eq!((root, branch.as_deref()), (t.join("repo"), Some("main")));
        assert_eq!(default_branch(&t.join("repo")).as_deref(), Some("trunk"));
        let (root, branch) = checkout_branch(&t.join("wt/c")).unwrap();
        assert_eq!((root, branch.as_deref()), (t.join("wt"), Some("pr-9")));
        assert_eq!(default_branch(&t.join("wt")).as_deref(), Some("trunk"));
        std::fs::write(t.join("repo/.git/HEAD"), "0123abcd\n").unwrap();
        assert_eq!(checkout_branch(&t.join("repo/a")).unwrap().1, None);
        std::fs::create_dir_all(t.join("jj/.jj")).unwrap();
        assert_eq!(
            checkout_branch(&t.join("jj")).unwrap(),
            (t.join("jj"), None)
        );
    }
}
