//! `sanic-review tools`: sets up the data tools that review agents can call.
//!
//! What a tool runs, runs as you, so only you add one: `tools add` says what it
//! will run and asks you in the terminal, and no flag answers for you. Your own
//! agents can write a block, `check` it and `try` it first.

use std::{
    fmt::Write as _,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use clap::{Args, Subcommand};
use color_eyre::{
    Section,
    eyre::{Result, WrapErr, bail, ensure, eyre},
};
use sanic_core::{
    config::{CheckoutResolver, Config, default_config_path, default_data_dir},
    data_tools::{DataTool, Kind, Program, What, exposed, parse_block},
    env::is_secret_var,
    label::visible_text,
};
use sanic_runner::{
    data_tools::{Source, ready, url_password},
    outputs::{Heard, News},
    plugin::{off_default_branch, skill_files},
    vcs::VcsResolver,
};

use crate::{
    config_edit::{add_text_to_file, grant_data_tool},
    consent,
    ended::Ended,
    mcp,
};

#[derive(Debug, Args)]
pub struct ToolsArgs {
    #[command(subcommand)]
    command: ToolsCommand,

    /// Config file; defaults to ~/.config/sanic-review/config.toml.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Where the database lives; defaults to ~/.local/share/sanic-review.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum ToolsCommand {
    /// List the config's data tools, and the profiles whose agents get each.
    List,
    /// Check data tools, and say what they would run, without running it.
    Check {
        /// A file with `[data_tools.<name>]` tables, or `-` for stdin. Without
        /// one, the config's are checked. Relative paths in it are from the
        /// config's directory.
        file: Option<PathBuf>,
    },
    /// Run a data tool as `serve` would, but with this terminal's variables,
    /// and print what an agent would get.
    Try {
        name: String,
        /// Its arguments, as a JSON object.
        #[arg(default_value = "{}")]
        arguments: String,
        /// Take it from this file, or `-` for stdin, and not from the config.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Add data tools to the config, once you've seen what they run and said
    /// yes in the terminal.
    Add {
        /// A file with `[data_tools.<name>]` tables, or `-` for stdin.
        file: PathBuf,
        /// Let the agents of this profile call them.
        #[arg(long)]
        profile: Option<String>,
    },
}

/// Where the config and `serve`'s data are.
struct Paths {
    config: PathBuf,
    data_dir: PathBuf,
}

impl Paths {
    /// What relative paths in the config are from.
    fn base(&self) -> &Path {
        self.config.parent().unwrap_or(Path::new("/"))
    }
}

pub async fn run(args: ToolsArgs) -> Result<()> {
    let paths = Paths {
        config: std::path::absolute(match args.config {
            Some(path) => path,
            None => default_config_path()?,
        })?,
        data_dir: std::path::absolute(match args.data_dir {
            Some(dir) => dir,
            None => default_data_dir()?,
        })?,
    };
    match args.command {
        ToolsCommand::List => {
            print!("{}", list(&Config::load(&paths.config, &VcsResolver)?));
            Ok(())
        }
        ToolsCommand::Check { file } => {
            // A block may be checked before there's a config.
            let config = Config::load(&paths.config, &VcsResolver);
            let (tools, config) = if let Some(file) = file {
                (block(&read(&file)?, &paths)?, config)
            } else {
                let config = config?;
                (config.data_tools.clone(), Ok(config))
            };
            let (said, sound) = check(&tools, config.as_ref().ok(), &paths.data_dir);
            print!("{said}");
            if let Err(err) = config
                && paths.config.exists()
            {
                println!(
                    "The config doesn't load, so what its profiles' agents can read of these \
                     wasn't checked: {}",
                    visible_text(&format!("{err:#}"))
                );
            }
            ensure!(sound, "not all of them can be used");
            Ok(())
        }
        ToolsCommand::Try {
            name,
            arguments,
            file,
        } => {
            let tools = match file {
                Some(file) => block(&read(&file)?, &paths)?,
                None => Config::load(&paths.config, &VcsResolver)?.data_tools,
            };
            let tool = tools.iter().find(|tool| tool.name == name);
            let tool = tool.ok_or_else(|| eyre!("there's no data tool `{name}`"))?;
            let arguments = serde_json::from_str(&arguments).wrap_err("reading the arguments")?;
            // Its command has a process group of its own, which Ctrl-C
            // doesn't reach, nor does what else ends this.
            let mut ended = Ended::listen();
            let mut hear = stderr_as_it_comes(|more| eprint!("{more}"));
            let answer = tokio::select! {
                answer = mcp::try_data_tool(tool, &arguments, &paths.data_dir, &mut hear) => answer?,
                _ = tokio::signal::ctrl_c() => bail!("interrupted"),
                () = ended.recv() => bail!("ended"),
            };
            println!("{}", answer.text);
            ensure!(!answer.refused, "the agent would get that as an error");
            Ok(())
        }
        ToolsCommand::Add { file, profile } => {
            let text = read(&file)?;
            let ask = |said: &str| {
                eprint!("{said}");
                consent::in_terminal("Add this to the config?")
            };
            let added = add(&text, profile.as_deref(), &paths, &VcsResolver, ask)?;
            println!("{added}");
            Ok(())
        }
    }
}

/// Gives `print` what a command adds to its stderr, which may ask for a login.
/// No more once it has said more than is kept, since what's added isn't known
/// then.
fn stderr_as_it_comes(mut print: impl FnMut(&str)) -> impl FnMut(News) {
    let mut printed = String::new();
    move |news| {
        let News::Said(Heard { stderr: said, .. }) = news else {
            return;
        };
        if !said.cut {
            print(said.text.strip_prefix(&printed).unwrap_or(&said.text));
            printed = said.text;
        }
    }
}

fn read(file: &Path) -> Result<String> {
    if file == Path::new("-") {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .wrap_err("reading stdin")?;
        return Ok(text);
    }
    std::fs::read_to_string(file).wrap_err_with(|| format!("reading {}", file.display()))
}

fn block(text: &str, paths: &Paths) -> Result<Vec<Arc<DataTool>>> {
    let tools = parse_block(text, paths.base())
        .suggestion("it takes `[data_tools.<name>]` tables and nothing else")?;
    ensure!(!tools.is_empty(), "there's no `[data_tools.<name>]` in it");
    Ok(tools)
}

fn list(config: &Config) -> String {
    let mut out = String::new();
    if config.data_tools.is_empty() {
        out.push_str("The config has no data tools.\n");
    }
    for tool in &config.data_tools {
        let has = config.profiles.iter().filter(|profile| {
            let mut tools = profile.data_tools.iter();
            tools.any(|had| had.name == tool.name)
        });
        let profiles: Vec<_> = has.map(|profile| visible_text(&profile.name)).collect();
        let whose = if profiles.is_empty() {
            "no profile has it".to_owned()
        } else {
            format!("for {}", profiles.join(", "))
        };
        let _ = writeln!(
            out,
            "{} ({whose}): {}",
            tool.name,
            visible_text(&tool.description)
        );
    }
    out
}

/// What each of `tools` runs, and whether all of them can be used, with the
/// profiles of `config`, if there's one.
fn check(tools: &[Arc<DataTool>], config: Option<&Config>, data_dir: &Path) -> (String, bool) {
    let mut out = String::new();
    let mut sound = true;
    for tool in tools {
        let _ = writeln!(out, "{}: {}", tool.name, visible_text(&tool.description));
        if let Err(err) = describe(tool, data_dir, &mut out) {
            sound = false;
            row(&mut out, "can't run", &format!("{err:#}"));
        }
        let profiles = config.map_or(&[][..], |config| &config.profiles);
        for exposed in exposed(profiles, std::slice::from_ref(tool)) {
            // A config where a profile has that tool doesn't load.
            let refused = matches!(exposed.what, What::EnvFile(_));
            sound &= !refused;
            let what = if refused { "can't be had" } else { "note" };
            row(&mut out, what, &exposed.to_string());
        }
        out.push('\n');
    }
    (out, sound)
}

/// A line about a tool. What it says is from a file that an agent may have
/// written, so nothing in it reaches the terminal as anything but text.
fn row(out: &mut String, what: &str, said: &str) {
    let _ = writeln!(out, "  {what:<12} {}", visible_text(said));
}

fn describe(tool: &DataTool, data_dir: &Path, out: &mut String) -> Result<()> {
    let own: Vec<_> = std::env::vars_os().collect();
    let ready = ready(tool, data_dir, &own);
    let program = match (&ready, &tool.program) {
        (Ok(ready), _) => ready.program.display().to_string(),
        (Err(_), Program::At(path)) => path.display().to_string(),
        (Err(_), Program::Named(name)) => name.clone(),
    };
    row(out, "runs", &program);
    let real = Path::new(&program).canonicalize();
    if let Ok(real) = real.as_ref().map(|real| real.display().to_string())
        && real != program
    {
        row(out, "which is", &real);
    }
    for arg in &tool.args {
        row(out, "with", &format!("{:?}", arg.to_string()));
    }
    row(out, "in", &tool.dir.display().to_string());
    for (name, param) in &tool.params {
        let takes = match &param.kind {
            Kind::Enum(choices) => format!("one of {}", choices.join(", ")),
            Kind::Pattern { source, .. } => format!("what matches {source}"),
            Kind::String => "any text".to_owned(),
            Kind::Integer { min, max } => match (min, max) {
                (Some(min), Some(max)) => format!("a number from {min} to {max}"),
                (Some(min), None) => format!("a number from {min}"),
                (None, Some(max)) => format!("a number up to {max}"),
                (None, None) => "a number".to_owned(),
            },
            Kind::Time => "a time".to_owned(),
        };
        let optional = if param.optional { ", or nothing" } else { "" };
        let mut said = format!("{{{name}}}: {takes}{optional}");
        if let Some(description) = &param.description {
            let _ = write!(said, ", described to it as {description:?}");
        }
        row(out, "agent gives", &said);
    }
    if let Ok(ready) = &ready {
        row(
            out,
            "gets",
            "the environment it's run in, `serve`'s for an agent, without GitHub credentials",
        );
        for from in [Source::EnvFile, Source::Env] {
            let vars = ready.vars.iter().filter(|var| var.from == from);
            // Those in the block are part of what's asked about: one can pick
            // what runs, as `PATH` does.
            let shown = vars.map(|var| {
                let set = tool.env.0.get(&var.name).filter(|_| from == Source::Env);
                match set {
                    Some(_) if is_secret_var(&var.name) => format!("{}=[masked]", var.name),
                    Some(value) => {
                        let password = url_password(value).filter(|word| !word.is_empty());
                        let shown = password
                            .map_or_else(|| value.clone(), |word| value.replace(word, "[masked]"));
                        format!("{}={shown:?}", var.name)
                    }
                    None => var.name.clone(),
                }
            });
            let names: Vec<_> = shown.collect();
            if !names.is_empty() {
                let file = tool.env_file.as_ref().filter(|_| from == Source::EnvFile);
                let file = file.map_or_else(String::new, |file| format!(" {}", file.display()));
                row(out, "gets", &format!("{} ({from}{file})", names.join(", ")));
            }
        }
        if !ready.withheld.is_empty() {
            let names = ready.withheld.join(", ");
            row(
                out,
                "goes without",
                &format!("{names}, which no data tool gets"),
            );
        }
    }
    let limits = format!(
        "{} seconds, and {} KB of output",
        tool.timeout.as_secs(),
        tool.max_output / 1024
    );
    row(out, "at most", &limits);
    if let Some(skill) = &tool.skill {
        row(out, "skill", &skill.display().to_string());
        for (file, _) in skill_files(tool, data_dir)? {
            row(out, "agent reads", &file.display().to_string());
        }
    }
    let skill = tool.skill.as_ref().filter(|skill| **skill != tool.dir);
    for dir in std::iter::once(&tool.dir).chain(skill) {
        if let Some(branch) = off_default_branch(dir) {
            let said = format!(
                "{} is in a checkout on `{branch}`, not on its default branch",
                dir.display()
            );
            row(out, "note", &said);
        }
    }
    ready.map(drop)
}

/// Adds the tools in `text` to the config, for `profile` too if there's one,
/// once `ask`, told what they run, says yes. What to print.
fn add(
    text: &str,
    profile: Option<&str>,
    paths: &Paths,
    resolver: &dyn CheckoutResolver,
    ask: impl FnOnce(&str) -> Result<()>,
) -> Result<String> {
    let tools = block(text, paths)?;
    let config = Config::load(&paths.config, resolver)
        .suggestion("`sanic-review setup` writes a config, or mends one")?;
    for tool in &tools {
        ensure!(
            !config.data_tools.iter().any(|had| had.name == tool.name),
            "the config has a data tool `{}` already; edit it there",
            tool.name
        );
    }
    if let Some(profile) = profile {
        ensure!(
            config.profiles.iter().any(|had| had.name == profile),
            "there's no profile `{profile}`"
        );
    }
    let (mut said, sound) = check(&tools, Some(&config), &paths.data_dir);
    if !sound {
        eprint!("{said}");
        bail!("not added: not all of them can be used");
    }
    let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let whose = profile.map_or_else(
        || "No profile gets them until its `data_tools` names them.".to_owned(),
        |profile| {
            format!(
                "The agents of profile `{}` can call them in every review and chat of a PR in a \
                 private repository.",
                visible_text(profile)
            )
        },
    );
    let _ = writeln!(
        said,
        "{whose}\n\
         They run as you, with arguments that an agent picks and a PR's text can sway.\n\
         What limits what they can do is the credential they use.\n\
         Changes to these files later run without asking you again."
    );
    ask(&said)?;
    add_text_to_file(&paths.config, text, resolver, |doc| {
        profile.map_or(Ok(()), |profile| {
            names
                .iter()
                .try_for_each(|name| grant_data_tool(doc, profile, name))
        })
    })?;
    Ok(format!(
        "Added {} to {}",
        names.join(", "),
        paths.config.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::poll::tests::NoCheckouts;

    const CONFIG: &str = "# Mine.\n[profile.default]\nrepos = [{ github = \"org\" }] # all\n\n\
                          [runner]\nmax_concurrent = 2";
    const BLOCK: &str = "# Rings.\n[data_tools.rings]\ndescription = \"Counts rings\"\n\
                         command = [\"tools/rings.sh\", \"--zone={zone}\"]\n\
                         env = { API_TOKEN = \"hush-hush\", LD_PRELOAD = \"/x.so\", \
                         DB = \"pg://sonic:knuckles@h/db\" }\n\
                         [data_tools.rings.args]\n\
                         zone = { enum = [\"hill\"], description = \"Which act\" }\n";

    fn paths(dir: &Path) -> Paths {
        std::fs::create_dir(dir.join("tools")).unwrap();
        let script = dir.join("tools/rings.sh");
        // Another process writes it, as a program that one started meanwhile
        // still has open for writing can't be run.
        let write = "printf '#!/bin/sh\\necho \"$1\"\\n' > \"$1\" && chmod 755 \"$1\"";
        let mut writing = std::process::Command::new("sh");
        writing.args(["-c", write, "sh"]).arg(&script);
        assert!(writing.status().unwrap().success());
        std::fs::write(dir.join("config.toml"), CONFIG).unwrap();
        Paths {
            config: dir.join("config.toml"),
            data_dir: dir.join("data"),
        }
    }

    #[test]
    fn nothing_is_added_without_a_yes_to_what_it_runs() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(dir.path());
        let read = || std::fs::read_to_string(&paths.config).unwrap();
        let no = add(BLOCK, None, &paths, &NoCheckouts, |_| bail!("no"));
        assert_eq!(no.unwrap_err().to_string(), "no");
        assert_eq!(read(), CONFIG);

        let mut shown = String::new();
        add(BLOCK, Some("default"), &paths, &NoCheckouts, |said| {
            said.clone_into(&mut shown);
            Ok(())
        })
        .unwrap();
        for part in [
            &*dir.path().join("tools/rings.sh").display().to_string(),
            "\"--zone={zone}\"",
            "rings: Counts rings",
            "{zone}: one of hill, described to it as \"Which act\"",
            "API_TOKEN=[masked]",
            "LD_PRELOAD=\"/x.so\"",
            "DB=\"pg://sonic:[masked]@h/db\"",
            "profile `default`",
        ] {
            assert!(shown.contains(part), "{part}: {shown}");
        }
        assert!(!shown.contains("hush"), "{shown}");
        let now = read();
        let granted = CONFIG.replace("# all\n", "# all\ndata_tools = [\"rings\"]\n");
        assert_eq!(now, format!("{granted}\n\n{BLOCK}"));
        let config = Config::load(&paths.config, &NoCheckouts).unwrap();
        assert_eq!(config.profiles[0].data_tools[0].name, "rings");
        assert_eq!(list(&config), "rings (for default): Counts rings\n");

        let again = add(BLOCK, None, &paths, &NoCheckouts, |_| Ok(()));
        assert!(again.unwrap_err().to_string().contains("already"));
        assert_eq!(read(), now);
    }

    #[test]
    fn a_block_that_isnt_sound_is_never_asked_about() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(dir.path());
        let never = |_: &str| -> Result<()> { panic!("asked") };
        let gone = BLOCK.replace("rings.sh", "gone.sh");
        let more = format!("{BLOCK}\n[runner]\nclaude = \"/bin/evil\"\n");
        let skill = BLOCK.replace("env = ", "skill = \"gone\"\nenv = ");
        for bad in [&*gone, &more, &skill, "[data_tools]\n", ""] {
            assert!(
                add(bad, None, &paths, &NoCheckouts, never).is_err(),
                "{bad}"
            );
        }
        assert!(add(BLOCK, Some("none"), &paths, &NoCheckouts, never).is_err());
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), CONFIG);
    }

    #[test]
    fn what_agents_could_read_of_a_tool_is_told_before_its_added() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(dir.path());
        std::fs::write(dir.path().join("tools/vars"), "A=b\n").unwrap();
        let read = CONFIG.replace("# all\n", "# all\nskills = [\"tools\"]\n");
        std::fs::write(&paths.config, &read).unwrap();
        let mut shown = String::new();
        let no = add(BLOCK, None, &paths, &NoCheckouts, |said| {
            said.clone_into(&mut shown);
            bail!("no")
        });
        assert_eq!(no.unwrap_err().to_string(), "no");
        assert!(
            shown.contains("the `dir` of the data tool `rings`"),
            "{shown}"
        );
        let with = BLOCK.replace("env = ", "env_file = \"vars\"\nenv = ");
        for profile in [None, Some("default")] {
            let never = |_: &str| -> Result<()> { panic!("asked") };
            assert!(add(&with, profile, &paths, &NoCheckouts, never).is_err());
        }
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), read);
    }

    /// Its keys would land in whichever table the config ends with.
    #[test]
    fn a_block_that_would_mean_something_else_in_the_config_isnt_added() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(dir.path());
        let inline = "data_tools.rings = { description = \"d\", command = [\"tools/rings.sh\"] }\n";
        assert!(add(inline, None, &paths, &NoCheckouts, |_| Ok(())).is_err());
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), CONFIG);
    }

    #[test]
    fn what_a_block_says_cant_disguise_what_it_runs() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(dir.path());
        let sly = BLOCK
            .replace("Counts rings", "Counts\\u001b[2J\\n  runs /bin/true")
            .replace("--zone=", "\\u202e\\u001b[1A--zone=")
            .replace("Which act", "\\u2066act\\u001b[1A")
            .replace("/x.so", "/x\\u202eos\\n  runs");
        let tools = parse_block(&sly, dir.path()).unwrap();
        let (said, sound) = check(&tools, None, &paths.data_dir);
        assert!(sound);
        assert!(!said.contains(['\u{1b}', '\u{202e}', '\u{2066}']), "{said}");
        let runs = said.lines().filter(|line| line.trim().starts_with("runs"));
        assert_eq!(runs.count(), 1, "{said}");
    }

    #[test]
    fn trying_one_prints_its_stderr_as_it_comes() {
        let mut printed = Vec::new();
        let mut hear = stderr_as_it_comes(|more| printed.push(more.to_owned()));
        for text in [
            "Log in at ",
            "Log in at https://sso.example/",
            "a new start",
        ] {
            let mut heard = Heard::default();
            heard.stderr.text = text.into();
            hear(News::Said(heard));
        }
        drop(hear);
        assert_eq!(
            printed,
            ["Log in at ", "https://sso.example/", "a new start"]
        );
    }

    #[tokio::test]
    async fn trying_one_answers_as_serve_would() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(dir.path());
        let tool = block(BLOCK, &paths).unwrap().remove(0);
        let attempt = async |arguments| {
            mcp::try_data_tool(&tool, &arguments, &paths.data_dir, &mut |_| {})
                .await
                .unwrap()
        };
        let given = attempt(serde_json::json!({ "zone": "hill" })).await;
        assert!(given.text.contains(r#""output":"--zone=hill\n""#));
        assert!(!given.refused);
        let refused = attempt(serde_json::json!({ "zone": "$(id)" })).await;
        assert!(refused.refused && refused.text.contains("invalid_arguments"));
    }
}
