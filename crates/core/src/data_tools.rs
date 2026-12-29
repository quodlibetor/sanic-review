//! Data tools: commands of the user's, named in the config, that `serve` runs
//! for agents to query the user's own systems.
//!
//! The config is trusted, and so is what it runs. An agent's arguments aren't:
//! PR text can steer them. Each is checked here, and becomes part of one
//! argument of the command, never of a shell's text or another flag.

use std::{
    collections::BTreeSet,
    fmt,
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use color_eyre::{
    Section,
    eyre::{Result, WrapErr, bail, ensure, eyre},
};
use indexmap::IndexMap;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    config::{Profile, expand_path},
    env::{is_name, is_withheld},
};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
pub const MAX_TIMEOUT: Duration = Duration::from_mins(10);
/// How much output an agent gets, in KiB, unless the config says. No more than
/// this fits in an answer.
pub const MAX_OUTPUT_KB: usize = 48;
/// The most bytes of one argument.
pub const MAX_VALUE: usize = 4096;
/// The longest name, which has to fit in what Claude Code calls the tool.
const MAX_NAME: usize = 40;
/// The names of sanic-review's own tools, which none of these can have.
pub const OWN_TOOLS: [&str; 3] = ["search_code", "checkout_repo", "dependency_source"];

/// A `[data_tools.<name>]` table.
#[derive(Debug)]
pub struct DataTool {
    pub name: String,
    /// What the agent is told it's for.
    pub description: String,
    pub program: Program,
    /// The rest of its command.
    pub args: Vec<Element>,
    /// Where it runs.
    pub dir: PathBuf,
    pub env_file: Option<PathBuf>,
    pub env: FixedEnv,
    pub timeout: Duration,
    /// The most bytes of output an agent gets.
    pub max_output: usize,
    /// The directory of the skill that teaches agents to use it.
    pub skill: Option<PathBuf>,
    /// The files they get of that beside its `SKILL.md`, relative to it.
    pub skill_files: Vec<PathBuf>,
    pub params: IndexMap<String, Param>,
}

/// What a [`DataTool`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Program {
    At(PathBuf),
    /// A bare name, looked up on `serve`'s `PATH`.
    Named(String),
}

/// Variables the config sets. Their values stay out of logs.
#[derive(Default, PartialEq, Eq)]
pub struct FixedEnv(pub IndexMap<String, String>);

impl fmt::Debug for FixedEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// One element of a command, which becomes one argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element(Vec<Piece>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Text(String),
    Placeholder(String),
}

/// What an agent may give for a `{placeholder}`.
#[derive(Debug)]
pub struct Param {
    pub kind: Kind,
    pub description: Option<String>,
    pub optional: bool,
}

#[derive(Debug)]
pub enum Kind {
    Enum(Vec<String>),
    /// Held to the whole of this, as the config has it.
    Pattern {
        source: String,
        whole: Regex,
    },
    String,
    Integer {
        min: Option<i64>,
        max: Option<i64>,
    },
    Time,
}

impl Element {
    /// Reads `text`, in which each `{word}` is a placeholder and any other brace
    /// is itself.
    fn parse(text: &str) -> Self {
        let mut pieces = Vec::new();
        let mut literal = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('{') {
            let (before, from) = rest.split_at(at);
            literal.push_str(before);
            let word = from[1..].split_once('}').map(|(word, _)| word);
            let word = word.filter(|word| {
                let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
                !word.is_empty() && word.chars().all(plain)
            });
            if let Some(word) = word {
                if !literal.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut literal)));
                }
                pieces.push(Piece::Placeholder(word.to_owned()));
                rest = &from[word.len() + 2..];
            } else {
                literal.push('{');
                rest = &from[1..];
            }
        }
        literal.push_str(rest);
        if !literal.is_empty() || pieces.is_empty() {
            pieces.push(Piece::Text(literal));
        }
        Self(pieces)
    }

    fn placeholders(&self) -> impl Iterator<Item = &str> {
        self.0.iter().filter_map(|piece| match piece {
            Piece::Placeholder(name) => Some(name.as_str()),
            Piece::Text(_) => None,
        })
    }

    /// Its text, if it has no placeholder.
    #[must_use]
    pub fn literal(&self) -> Option<&str> {
        match &self.0[..] {
            [Piece::Text(text)] => Some(text),
            _ => None,
        }
    }

    /// What it starts with, up to its first placeholder.
    fn start(&self) -> &str {
        match self.0.first() {
            Some(Piece::Text(text)) => text,
            _ => "",
        }
    }
}

impl fmt::Display for Element {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|piece| match piece {
            Piece::Text(text) => f.write_str(text),
            Piece::Placeholder(name) => write!(f, "{{{name}}}"),
        })
    }
}

impl DataTool {
    /// The arguments its command gets for an agent's `arguments`, or what's
    /// wrong with those, for the agent.
    pub fn render(&self, arguments: &Value) -> Result<Vec<String>, String> {
        let none = Map::new();
        let given = match arguments {
            Value::Object(given) => given,
            Value::Null => &none,
            _ => return Err("The arguments must be an object.".into()),
        };
        if given.keys().any(|name| !self.params.contains_key(name)) {
            let takes: Vec<_> = self.params.keys().map(|name| format!("`{name}`")).collect();
            return Err(if takes.is_empty() {
                "It takes no arguments.".into()
            } else {
                format!("It takes no arguments but {}.", takes.join(", "))
            });
        }
        let mut values = IndexMap::new();
        for (name, param) in &self.params {
            match given.get(name) {
                None | Some(Value::Null) if param.optional => {}
                None | Some(Value::Null) => return Err(format!("`{name}` is missing.")),
                Some(value) => {
                    let value = param.kind.check(value);
                    let value = value.map_err(|why| format!("`{name}` {why}"))?;
                    values.insert(name.as_str(), value);
                }
            }
        }
        let mut args = Vec::new();
        'elements: for element in &self.args {
            let mut arg = String::new();
            for piece in &element.0 {
                match piece {
                    Piece::Text(text) => arg.push_str(text),
                    Piece::Placeholder(name) => match values.get(name.as_str()) {
                        Some(value) => arg.push_str(value),
                        None => continue 'elements,
                    },
                }
            }
            // Where a value comes first, it could be a flag of its own.
            if element.start().is_empty()
                && element.placeholders().next().is_some()
                && arg.starts_with('-')
            {
                let name = element.placeholders().next().unwrap_or_default();
                return Err(format!("`{name}` can't start with `-`."));
            }
            args.push(arg);
        }
        Ok(args)
    }

    /// What its skill is called: its directory's name.
    #[must_use]
    pub fn skill_name(&self) -> Option<&str> {
        self.skill.as_deref()?.file_name()?.to_str()
    }
}

impl Kind {
    /// `value` as its command gets it, or what's wrong with it.
    fn check(&self, value: &Value) -> Result<String, String> {
        if let Self::Integer { min, max } = self {
            let number = value.as_i64().ok_or("must be a whole number.")?;
            if min.is_some_and(|min| number < min) {
                return Err(format!("must be at least {}.", min.unwrap_or_default()));
            }
            if max.is_some_and(|max| number > max) {
                return Err(format!("must be at most {}.", max.unwrap_or_default()));
            }
            return Ok(number.to_string());
        }
        let text = value.as_str().ok_or("must be a string.")?;
        if text.len() > MAX_VALUE {
            return Err(format!("is longer than {MAX_VALUE} bytes."));
        }
        if text.contains('\0') {
            return Err("can't have a NUL in it.".into());
        }
        let sound = match self {
            Self::Enum(choices) => choices.iter().any(|choice| choice == text),
            Self::Pattern { whole, .. } => whole.is_match(text),
            Self::Time => is_time(text),
            Self::String | Self::Integer { .. } => true,
        };
        if sound {
            return Ok(text.to_owned());
        }
        Err(match self {
            Self::Enum(choices) => format!("must be one of {}.", choices.join(", ")),
            Self::Pattern { source, .. } => format!("must match `{source}` as a whole."),
            _ => format!("must be {TIMES}."),
        })
    }
}

/// What a `time` may be, for the agent.
pub const TIMES: &str = "a time in ISO 8601, such as `2026-01-31` or `2026-01-31T09:00:00Z`, one \
                         before now, such as `-6h` (`s`, `m`, `h`, `d` or `w`), or `now`";

/// Whether `text` is one of [`TIMES`].
fn is_time(text: &str) -> bool {
    if text == "now" {
        return true;
    }
    if !text.is_ascii() {
        return false;
    }
    if let Some(ago) = text.strip_prefix('-') {
        let number = ago.strip_suffix(['s', 'm', 'h', 'd', 'w']);
        return number
            .is_some_and(|n| (1..=6).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()));
    }
    let (date, time) = match text.split_once('T') {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    is_date(date) && time.is_none_or(is_clock_time)
}

/// `text` as a number of exactly `digits`, if it's one.
fn number(text: &str, digits: usize) -> Option<u32> {
    (text.len() == digits && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

fn is_date(date: &str) -> bool {
    let parts: Vec<&str> = date.split('-').collect();
    let [year, month, day] = parts[..] else {
        return false;
    };
    let (Some(year), Some(month), Some(day)) = (number(year, 4), number(month, 2), number(day, 2))
    else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return false,
    };
    (1..=days).contains(&day)
}

/// `hh:mm`, with seconds and a fraction of them or not, and an offset or not.
fn is_clock_time(time: &str) -> bool {
    let at = time.find(['Z', '+', '-']).unwrap_or(time.len());
    let (time, offset) = time.split_at(at);
    let clock = |text: &str| {
        text.split_once(':').is_some_and(|(hour, minute)| {
            number(hour, 2).is_some_and(|h| h < 24) && number(minute, 2).is_some_and(|m| m < 60)
        })
    };
    let offset = match offset.strip_prefix(['+', '-']) {
        Some(offset) => clock(offset),
        None => matches!(offset, "" | "Z"),
    };
    let (minutes, seconds) = match time.match_indices(':').nth(1) {
        Some((at, _)) => (&time[..at], Some(&time[at + 1..])),
        None => (time, None),
    };
    let seconds = seconds.is_none_or(|seconds| {
        let (whole, fraction) = match seconds.split_once('.') {
            Some((whole, fraction)) => (whole, Some(fraction)),
            None => (seconds, None),
        };
        number(whole, 2).is_some_and(|s| s <= 60)
            && fraction.is_none_or(|f| number(f, f.len()).is_some() && f.len() <= 9)
    });
    offset && clock(minutes) && seconds
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawDataTool {
    description: String,
    command: Vec<String>,
    dir: Option<String>,
    env_file: Option<String>,
    #[serde(default)]
    env: IndexMap<String, String>,
    timeout_secs: Option<u64>,
    max_output_kb: Option<usize>,
    skill: Option<String>,
    #[serde(default)]
    skill_files: Vec<String>,
    #[serde(default)]
    args: IndexMap<String, RawParam>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawParam {
    #[serde(rename = "type")]
    kind: Option<RawKind>,
    #[serde(rename = "enum")]
    choices: Option<Vec<String>>,
    pattern: Option<String>,
    min: Option<i64>,
    max: Option<i64>,
    description: Option<String>,
    #[serde(default)]
    optional: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum RawKind {
    String,
    Integer,
    Time,
}

/// Reads the `[data_tools.*]` tables in `text`, which has nothing else.
/// Relative paths are from `base`, the config file's directory.
pub fn parse_block(text: &str, base: &Path) -> Result<Vec<Arc<DataTool>>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Block {
        data_tools: IndexMap<String, RawDataTool>,
    }
    let block: Block = toml::from_str(text)?;
    resolve(block.data_tools, base)
}

pub(crate) fn resolve(
    raw: IndexMap<String, RawDataTool>,
    base: &Path,
) -> Result<Vec<Arc<DataTool>>> {
    let tools = raw.into_iter().map(|(name, raw)| {
        let tool = DataTool::resolve(&name, raw, base);
        tool.map(Arc::new)
            .wrap_err_with(|| format!("in `data_tools.{name}`"))
    });
    let tools = tools.collect::<Result<Vec<_>>>()?;
    // Not by its own tool alone: two may share a directory.
    let vars: Vec<_> = tools
        .iter()
        .filter_map(|tool| Some((&tool.name, resolved(tool.env_file.as_deref()?))))
        .collect();
    for tool in &tools {
        for file in &tool.skill_files {
            let path = tool
                .skill
                .as_deref()
                .map(|skill| resolved(&skill.join(file)));
            let whose = vars.iter().find(|(_, vars)| Some(vars) == path.as_ref());
            if let Some((whose, _)) = whose {
                bail!(
                    "in `data_tools.{}`: `{}` in `skill_files` is the `env_file` of `{whose}`, \
                     which agents never get",
                    tool.name,
                    file.display()
                );
            }
        }
    }
    Ok(tools)
}

/// `path` with its links resolved, as far as it exists.
fn resolved(path: &Path) -> PathBuf {
    let found = path
        .ancestors()
        .find_map(|up| Some((up.canonicalize().ok()?, path.strip_prefix(up).ok()?)));
    match found {
        Some((real, rest)) if rest.as_os_str().is_empty() => real,
        Some((real, rest)) => real.join(rest),
        None => path.to_owned(),
    }
}

/// Something of a data tool's that a profile's agents can read by themselves,
/// where nothing is left out or masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exposed {
    pub profile: String,
    /// The profile's key that lets them, and what it names.
    pub by: (&'static str, PathBuf),
    pub tool: String,
    pub what: What,
}

/// What an [`Exposed`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    /// The tool's `env_file`, which no config may have.
    EnvFile(PathBuf),
    /// The directory it runs in.
    Dir(PathBuf),
    /// A file named like one of variables, in that or in its `skill`.
    Variables(PathBuf),
}

impl fmt::Display for Exposed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (what, path) = match &self.what {
            What::EnvFile(path) => ("the `env_file`", path),
            What::Dir(path) => ("the `dir`", path),
            What::Variables(path) => ("a file of variables", path),
        };
        write!(
            f,
            "the agents of profile `{}` can read {}, {what} of the data tool `{}`, by {} in `{}`; \
             leave that out, and have the tool's `skill` give them a copy of its skill alone",
            self.profile,
            path.display(),
            self.tool,
            self.by.1.display(),
            self.by.0
        )
    }
}

/// What of `tools` the agents of `profiles` can read by themselves, whichever of
/// them has the tool.
#[must_use]
pub fn exposed<'a>(
    profiles: impl IntoIterator<Item = &'a Profile>,
    tools: &[Arc<DataTool>],
) -> Vec<Exposed> {
    let mut whats = Vec::new();
    for tool in tools {
        let env_file = tool.env_file.as_deref().map(resolved);
        let dir = resolved(&tool.dir);
        let mut dirs = vec![dir.clone()];
        dirs.extend(tool.skill.as_deref().map(resolved));
        dirs.dedup();
        let entries = dirs.iter().filter_map(|dir| dir.read_dir().ok()).flatten();
        let vars = entries.flatten().filter(|entry| {
            let name = entry.file_name();
            name.as_encoded_bytes().starts_with(b".env")
        });
        let mut vars: Vec<_> = vars.map(|entry| resolved(&entry.path())).collect();
        vars.retain(|path| Some(path) != env_file.as_ref());
        vars.sort();
        let of_tool = env_file.map(What::EnvFile).into_iter();
        let of_tool = of_tool.chain([What::Dir(dir)]);
        let of_tool = of_tool.chain(vars.into_iter().map(What::Variables));
        whats.extend(of_tool.map(|what| (&tool.name, what)));
    }
    let mut exposed = Vec::new();
    for profile in profiles {
        let readable = [
            ("skills", &profile.skills),
            ("procedure", &profile.procedure),
            ("read_paths", &profile.read_paths),
        ];
        for (key, paths) in readable {
            for path in paths {
                let mut real = vec![resolved(path)];
                if key != "read_paths" {
                    // A directory of skills may have links to them, which the
                    // run's plugin then links to where they lead.
                    let entries = path.read_dir().into_iter().flatten().flatten();
                    let links = entries.filter(|entry| entry.path().is_symlink());
                    real.extend(links.map(|entry| resolved(&entry.path())));
                }
                let within = whats.iter().filter(|(_, what)| {
                    let (What::EnvFile(at) | What::Dir(at) | What::Variables(at)) = what;
                    real.iter().any(|real| at.starts_with(real))
                });
                exposed.extend(within.map(|(tool, what)| Exposed {
                    profile: profile.name.clone(),
                    by: (key, path.clone()),
                    tool: (*tool).clone(),
                    what: what.clone(),
                }));
            }
        }
    }
    exposed
}

/// Those of `known` that a profile names, in its order.
pub(crate) fn granted(names: &[String], known: &[Arc<DataTool>]) -> Result<Vec<Arc<DataTool>>> {
    let mut granted: Vec<Arc<DataTool>> = Vec::new();
    for name in names {
        let tool = known.iter().find(|tool| tool.name == *name);
        let tool = tool
            .ok_or_else(|| eyre!("there's no data tool `{name}`"))
            .with_suggestion(|| format!("add a `[data_tools.{name}]` table"))?;
        ensure!(
            !granted.iter().any(|had| had.name == *name),
            "`{name}` is there twice"
        );
        // Both would be `sanic:<name>`.
        let other = granted.iter().find(|had| {
            had.skill_name().is_some()
                && had.skill_name() == tool.skill_name()
                && had.skill != tool.skill
        });
        if let Some(other) = other {
            bail!(
                "`{name}` and `{}` have different skills of one name, `{}`",
                other.name,
                tool.skill_name().unwrap_or_default()
            );
        }
        granted.push(Arc::clone(tool));
    }
    Ok(granted)
}

/// Checks that a tool can be called `name`: by what Claude Code and a
/// `--allowedTools` list take, and not as another is.
fn check_name(name: &str) -> Result<()> {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-');
    ensure!(
        name.starts_with(|c: char| c.is_ascii_lowercase())
            && name.chars().all(plain)
            && !name.contains("__")
            && name.len() <= MAX_NAME,
        "a data tool's name is lowercase letters, digits, `-` and single `_`s, starting with a \
         letter, and {MAX_NAME} of them at most"
    );
    ensure!(
        !OWN_TOOLS.contains(&name),
        "sanic-review has a tool of its own called that"
    );
    Ok(())
}

impl DataTool {
    fn resolve(name: &str, raw: RawDataTool, base: &Path) -> Result<Self> {
        check_name(name)?;
        ensure!(
            !raw.description.trim().is_empty(),
            "`description` is empty, and it's what tells the agent what the tool is for"
        );
        let dir = raw.dir.as_deref().map(|dir| expand_path(dir, base));
        let dir = dir.transpose().wrap_err("in `dir`")?;
        let (program, args) = command(&raw.command, dir.as_deref().unwrap_or(base))?;
        let dir = match (dir, &program) {
            (Some(dir), _) => dir,
            (None, Program::At(path)) => path
                .parent()
                .ok_or_else(|| eyre!("`command` isn't a program"))?
                .to_owned(),
            (None, Program::Named(_)) => expand_path("~", base)?,
        };
        let params = params(raw.args)?;
        check_placeholders(&args, &params)?;
        check_code(&program, &args)?;
        for (name, value) in &raw.env {
            ensure!(is_name(name), "`env` has a name no variable can have");
            ensure!(
                !is_withheld(name, value.as_bytes()),
                "`env` names `{name}`, which no data tool gets: it may hold a GitHub \
                 credential, or is a Claude Code session's"
            );
        }
        ensure!(
            !raw.env.values().any(|value| value.contains('\0')),
            "`env` has a value with a NUL in it"
        );
        let timeout = raw
            .timeout_secs
            .map_or(DEFAULT_TIMEOUT, Duration::from_secs);
        ensure!(
            (Duration::from_secs(1)..=MAX_TIMEOUT).contains(&timeout),
            "`timeout_secs` must be from 1 to {}",
            MAX_TIMEOUT.as_secs()
        );
        let max_output_kb = raw.max_output_kb.unwrap_or(MAX_OUTPUT_KB);
        ensure!(
            (1..=MAX_OUTPUT_KB).contains(&max_output_kb),
            "`max_output_kb` must be from 1 to {MAX_OUTPUT_KB}"
        );
        let env_file = raw.env_file.as_deref().map(|file| expand_path(file, &dir));
        let env_file = env_file.transpose().wrap_err("in `env_file`")?;
        let skill = raw.skill.as_deref().map(|skill| expand_path(skill, base));
        let skill = skill.transpose().wrap_err("in `skill`")?;
        let skill_files = skill_files(skill.as_deref(), &raw.skill_files, env_file.as_deref())
            .wrap_err("in `skill_files`")?;
        Ok(Self {
            name: name.to_owned(),
            description: raw.description.trim().to_owned(),
            program,
            args,
            dir,
            env_file,
            env: FixedEnv(raw.env),
            timeout,
            max_output: max_output_kb * 1024,
            skill,
            skill_files,
            params,
        })
    }
}

/// Reads `command`, whose program is relative to `dir`.
fn command(command: &[String], dir: &Path) -> Result<(Program, Vec<Element>)> {
    let Some((program, args)) = command.split_first() else {
        bail!("`command` is empty");
    };
    ensure!(
        !command.iter().any(|element| element.contains('\0')),
        "`command` has a NUL in it"
    );
    ensure!(!program.is_empty(), "`command` has an empty program");
    ensure!(
        Element::parse(program).literal().is_some(),
        "`command`'s program can't have a placeholder"
    );
    let program = if program.contains('/') || program == "~" {
        Program::At(expand_path(program, dir).wrap_err("in `command`")?)
    } else {
        ensure!(
            !matches!(program.as_str(), "." | ".."),
            "`command`'s program is a directory"
        );
        Program::Named(program.clone())
    };
    Ok((
        program,
        args.iter().map(|arg| Element::parse(arg)).collect(),
    ))
}

fn params(raw: IndexMap<String, RawParam>) -> Result<IndexMap<String, Param>> {
    let mut params = IndexMap::new();
    for (name, raw) in raw {
        let param = param(&name, raw).wrap_err_with(|| format!("in `args.{name}`"))?;
        params.insert(name, param);
    }
    Ok(params)
}

fn param(name: &str, raw: RawParam) -> Result<Param> {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
    ensure!(
        name.starts_with(|c: char| c.is_ascii_lowercase())
            && name.chars().all(plain)
            && name.len() <= MAX_NAME,
        "an argument's name is lowercase letters, digits and `_`, starting with a letter"
    );
    let bounded = raw.min.is_some() || raw.max.is_some();
    let kind = match (raw.kind, raw.choices, raw.pattern) {
        (None, Some(choices), None) => {
            ensure!(!choices.is_empty(), "`enum` is empty");
            let sound = |choice: &String| choice.len() <= MAX_VALUE && !choice.contains('\0');
            ensure!(
                choices.iter().all(sound),
                "`enum` has a value no argument can"
            );
            Kind::Enum(choices)
        }
        (None, None, Some(source)) => {
            // By itself first, so that it can't end the group it's put in.
            Regex::new(&source).wrap_err("`pattern` isn't a regular expression")?;
            let whole = Regex::new(&format!(r"\A(?:{source})\z"))
                .wrap_err("`pattern` can't be matched against a whole value")?;
            Kind::Pattern { source, whole }
        }
        (Some(RawKind::String), None, None) => Kind::String,
        (Some(RawKind::Time), None, None) => Kind::Time,
        (Some(RawKind::Integer), None, None) => {
            if let (Some(min), Some(max)) = (raw.min, raw.max) {
                ensure!(min <= max, "`min` is more than `max`");
            }
            Kind::Integer {
                min: raw.min,
                max: raw.max,
            }
        }
        _ => {
            return Err(eyre!("it must have one of `enum`, `pattern` and `type`"))
                .suggestion("a `type` is `string`, `integer` or `time`");
        }
    };
    ensure!(
        !bounded || matches!(kind, Kind::Integer { .. }),
        "`min` and `max` are for `type = \"integer\"`"
    );
    Ok(Param {
        kind,
        description: raw.description,
        optional: raw.optional,
    })
}

/// Checks that the placeholders of `args` and `params` match one another, and
/// that no value can become a flag, or a flag's value go missing.
fn check_placeholders(args: &[Element], params: &IndexMap<String, Param>) -> Result<()> {
    let used: BTreeSet<&str> = args.iter().flat_map(Element::placeholders).collect();
    if let Some(name) = used.iter().find(|name| !params.contains_key(**name)) {
        return Err(eyre!("`command` has `{{{name}}}`, which isn't in `args`"))
            .with_suggestion(|| format!("add `{name}` to `[data_tools.<name>.args]`"));
    }
    if let Some(name) = params.keys().find(|name| !used.contains(name.as_str())) {
        bail!("`args.{name}` isn't in `command`, as `{{{name}}}`");
    }
    let mut before: Option<&Element> = None;
    for element in args {
        let start = element.start();
        let takes = element.placeholders().next().is_some();
        if takes && start.starts_with('-') && !start.contains('=') {
            return Err(eyre!(
                "`{element}` would let an argument change which flag it is"
            ))
            .suggestion("write it as `--flag={name}`");
        }
        let may_go = element.placeholders().any(|name| params[name].optional);
        let flag = before.is_some_and(|before| {
            let start = before.start();
            start.starts_with('-') && start != "--" && !start.contains('=')
        });
        if may_go && flag && start.is_empty() {
            return Err(eyre!(
                "`{element}` is left out when its argument is, and the flag before it would then \
                 take what comes next"
            ))
            .suggestion("write them as one element, `--flag={name}`");
        }
        before = Some(element);
    }
    check_positions(args, params)
}

/// Refuses an argument that may be left out where that puts the one after it in
/// its place.
fn check_positions(args: &[Element], params: &IndexMap<String, Param>) -> Result<()> {
    let mut may_go: Option<&Element> = None;
    let (mut value, mut only) = (false, false);
    for element in args {
        let start = element.start();
        let flag = !only && start.starts_with('-') && start.len() > 1;
        only |= element.literal() == Some("--");
        // What comes after a flag may be that one's.
        if !flag && !value {
            if let Some(gone) = may_go {
                return Err(eyre!(
                    "`{element}` would take the place of `{gone}` when that's left out"
                ))
                .suggestion("write the one that's optional as `--flag={name}`, or put it last");
            }
            let optional = element.placeholders().any(|name| params[name].optional);
            may_go = optional.then_some(element);
        }
        value = flag && !start.contains('=') && start != "--";
    }
    Ok(())
}

/// Programs that run another, which their arguments name.
const LAUNCHERS: [&str; 14] = [
    "env", "nice", "nohup", "timeout", "stdbuf", "setsid", "sudo", "doas", "time", "xargs", "uv",
    "poetry", "npx", "bunx",
];

/// What runs code it's given: how it takes that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    Shell,
    Awk,
    Python,
    Node,
    Php,
    /// Perl or Ruby.
    Other,
}

impl Language {
    /// Of the program `word`, by its name.
    fn of(word: &str) -> Option<Self> {
        let name = word.rsplit('/').next().unwrap_or(word);
        let name = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
        Some(match name {
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" | "nu" => Self::Shell,
            "awk" | "gawk" | "mawk" | "nawk" => Self::Awk,
            "python" | "pypy" => Self::Python,
            "node" | "bun" | "deno" => Self::Node,
            "php" => Self::Php,
            "perl" | "ruby" => Self::Other,
            _ => return None,
        })
    }

    /// Whether `flag` has the element after it for a value that isn't code.
    fn takes_value(self, flag: &str) -> bool {
        let short = !flag.starts_with("--");
        match self {
            Self::Shell => {
                short && flag.contains(['o', 'O']) || matches!(flag, "--rcfile" | "--init-file")
            }
            Self::Awk => matches!(flag, "-v" | "-F"),
            Self::Python => matches!(flag, "-W" | "-X"),
            Self::Node => matches!(flag, "-r" | "--require" | "--import" | "-C"),
            Self::Php => matches!(flag, "-d" | "-c"),
            Self::Other => matches!(flag, "-I" | "-r"),
        }
    }

    /// Whether `flag` is one whose value is code.
    fn takes_code(self, flag: &str) -> bool {
        if let Some(long) = flag.strip_prefix("--") {
            return matches!(long, "eval" | "print" | "command");
        }
        flag.contains(match self {
            Self::Shell | Self::Python => &['c'][..],
            Self::Awk => &[],
            Self::Node => &['e', 'p'],
            Self::Php => &['r', 'R', 'B', 'E'],
            Self::Other => &['e', 'E'],
        })
    }
}

/// Refuses the usual ways to have an argument in code for a shell or another
/// interpreter, such as `["sh", "-c", "grep {text} log"]`, or name what one runs,
/// where it could be more than a value. A script can still do either with what
/// it's given, and so can a program that isn't known here.
fn check_code(program: &Program, args: &[Element]) -> Result<()> {
    let program = match program {
        Program::At(path) => path.to_str().unwrap_or_default(),
        Program::Named(name) => name,
    };
    code_of(program, args)
}

fn code_of(program: &str, args: &[Element]) -> Result<()> {
    let takes = |element: &Element| element.placeholders().next().is_some();
    let name = program.rsplit('/').next().unwrap_or(program);
    if name == "ssh" {
        // The other end has a shell run them.
        return args.iter().find(|arg| takes(arg)).map_or(Ok(()), is_code);
    }
    if let Some(language) = Language::of(program) {
        return interpreted(language, args);
    }
    if name == "env" {
        return launched_by_env(args);
    }
    // One further on, with what's after it. A program that isn't known to run
    // another may only have been given its name.
    let words = args.iter().map(|arg| arg.literal().unwrap_or_default());
    let mut inner = words
        .enumerate()
        .filter(|(_, word)| Language::of(word).is_some() || matches!(*word, "ssh" | "env"));
    if LAUNCHERS.contains(&name) {
        if let Some(chosen) = launched(name, args).filter(|arg| takes(arg)) {
            return is_code(chosen);
        }
        return inner
            .next()
            .map_or(Ok(()), |(at, word)| code_of(word, &args[at + 1..]));
    }
    inner.try_for_each(|(at, word)| {
        let Some(language) = Language::of(word) else {
            return Ok(());
        };
        let rest = &args[at + 1..];
        let flags = rest.iter().map(|arg| arg.literal().unwrap_or_default());
        let mut flags = flags.take_while(|arg| arg.starts_with('-'));
        if flags.any(|flag| language.takes_code(flag)) {
            return interpreted(language, rest);
        }
        Ok(())
    })
}

/// The program that the launcher `name` runs, going by its place in `args`.
fn launched<'a>(name: &str, args: &'a [Element]) -> Option<&'a Element> {
    // `timeout` has how long before it, and those of `run` that.
    let before = usize::from(matches!(name, "timeout" | "uv" | "poetry"));
    // Those that have what's after them for a value.
    let valued: &[&str] = match name {
        "nice" => &["-n", "--adjustment"],
        "timeout" => &["-s", "--signal", "-k", "--kill-after"],
        "stdbuf" => &["-i", "-o", "-e", "--input", "--output", "--error"],
        "sudo" | "doas" => &[
            "-u", "--user", "-g", "--group", "-C", "-D", "--chdir", "-h", "-p",
        ],
        "xargs" => &["-n", "-P", "-I", "-L", "-s", "-d", "-E", "-a"],
        "time" => &["-f", "--format", "-o", "--output"],
        "uv" => &[
            "--with",
            "-p",
            "--python",
            "--directory",
            "--project",
            "--extra",
            "--group",
        ],
        "npx" | "bunx" => &["-p", "--package"],
        _ => &[],
    };
    let mut after_flag = false;
    let mut places = args.iter().filter(|arg| {
        let start = arg.start();
        let placed = !after_flag && !start.starts_with('-');
        after_flag = !after_flag && valued.contains(&start);
        placed
    });
    places.nth(before)
}

fn is_code(element: &Element) -> Result<()> {
    Err(eyre!(
        "`{element}` puts an argument into code, or has it name what runs, where it could be more \
         than a value"
    ))
    .suggestion("pass it as an element of its own and use it as `\"$1\"`, or run a script")
}

/// Checks the arguments of an interpreter of `language`: none comes before its
/// script or its code, or is in that.
fn interpreted(language: Language, args: &[Element]) -> Result<()> {
    let mut code = false;
    let mut args = args.iter();
    while let Some(element) = args.next() {
        let Some(text) = element.literal() else {
            return is_code(element);
        };
        // A shell's `+x` undoes its `-x`.
        let undoes = language == Language::Shell && text.starts_with('+');
        if (text.starts_with('-') || undoes) && text.len() > 1 {
            code |= !undoes && language.takes_code(text);
            if language.takes_value(text) {
                let value = args.next();
                // awk's are data, as `-v name={value}`.
                if let Some(value) = value.filter(|value| value.literal().is_none())
                    && (language != Language::Awk || value.start().is_empty())
                {
                    return is_code(value);
                }
            }
            continue;
        }
        // Its script, or its code, which may come in more than one part.
        if code && language != Language::Shell {
            let mut flagged = false;
            for element in args {
                if flagged && element.literal().is_none() {
                    return is_code(element);
                }
                let text = element.literal().unwrap_or_default();
                flagged = text.starts_with('-') && language.takes_code(text);
            }
        }
        return Ok(());
    }
    Ok(())
}

/// Checks the arguments of `env`, which runs the first that isn't a flag or a
/// variable.
fn launched_by_env(args: &[Element]) -> Result<()> {
    let mut rest = args;
    while let Some((element, after)) = rest.split_first() {
        let start = element.start();
        if start.starts_with("-S") || start.starts_with("--split-string") {
            // It's split into a command, as a shell's text is.
            let code = rest.iter().find(|element| element.literal().is_none());
            return code.map_or(Ok(()), is_code);
        }
        rest = after;
        if matches!(start, "-u" | "-C" | "--unset" | "--chdir") {
            rest = rest.get(1..).unwrap_or_default();
        } else if !start.starts_with('-') && !start.contains('=') {
            let Some(program) = element.literal() else {
                return is_code(element);
            };
            return code_of(program, rest);
        }
    }
    Ok(())
}

/// Checks the names of a skill's files. Whether one leads out of it by a link
/// is only known as it's copied.
fn skill_files(
    skill: Option<&Path>,
    files: &[String],
    env_file: Option<&Path>,
) -> Result<Vec<PathBuf>> {
    let Some(skill) = skill else {
        ensure!(files.is_empty(), "there's no `skill` for them to be in");
        return Ok(Vec::new());
    };
    let name = skill.file_name().and_then(|name| name.to_str());
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    ensure!(
        name.is_some_and(
            |name| name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(plain)
        ),
        "`skill` must be a directory named by letters, digits, `.`, `_` and `-`"
    );
    files
        .iter()
        .map(|file| {
            let path = Path::new(file);
            ensure!(
                !file.is_empty()
                    && path
                        .components()
                        .all(|part| matches!(part, Component::Normal(_))),
                "`{file}` isn't a file in the skill's directory"
            );
            let hidden = path.file_name().and_then(|name| name.to_str());
            ensure!(
                env_file != Some(&skill.join(path))
                    && !hidden.is_some_and(|name| name.starts_with(".env")),
                "`{file}` holds variables, which agents never get"
            );
            Ok(path.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const LOG: &str = r#"
        [data_tools.log]
        description = "Search the ring logs"
        command = ["scripts/rings.py", "logs", "--zone={zone}", "--from={from}",
                   "--limit={limit}", "--grep={text}", "--", "{ring}"]
        dir = "log-query"
        env_file = ".env"
        env = { ROLE = "READ_ONLY" }
        skill = "log-query"
        skill_files = ["indexes.md"]

        [data_tools.log.args]
        zone = { enum = ["green-hill", "chemical-plant"], description = "Which zone" }
        from = { type = "time" }
        limit = { type = "integer", min = 1, max = 500, optional = true }
        text = { type = "string", optional = true }
        ring = { pattern = "[a-z]+-[0-9]+|all", optional = true }
    "#;

    fn log() -> Arc<DataTool> {
        parse_block(LOG, Path::new("/base")).unwrap().remove(0)
    }

    /// Why the block with `command` and `args` doesn't load.
    fn refused(command: &str, args: &str) -> String {
        let text = format!(
            "[data_tools.t]\ndescription = \"d\"\ncommand = {command}\n[data_tools.t.args]\n{args}"
        );
        match parse_block(&text, Path::new("/base")) {
            Ok(_) => String::new(),
            Err(err) => format!("{err:#}"),
        }
    }

    #[test]
    fn a_block_resolves_against_its_directories() {
        let tool = log();
        let program = Program::At("/base/log-query/scripts/rings.py".into());
        assert_eq!(tool.program, program);
        assert_eq!(tool.dir, Path::new("/base/log-query"));
        let env_file = tool.env_file.as_deref();
        assert_eq!(env_file, Some(Path::new("/base/log-query/.env")));
        assert_eq!(tool.timeout, DEFAULT_TIMEOUT);
        assert_eq!(tool.skill_name(), Some("log-query"));
        assert!(!format!("{tool:?}").contains("READ_ONLY"));

        let of = |command: &str| {
            let text = format!("[data_tools.t]\ndescription = \"d\"\ncommand = {command}");
            let tool = parse_block(&text, Path::new("/base")).unwrap().remove(0);
            (tool.program.clone(), tool.dir.clone())
        };
        let home = std::env::home_dir().unwrap();
        assert_eq!(of(r#"["spin"]"#), (Program::Named("spin".into()), home));
        let at = |path: &str, dir: &str| (Program::At(path.into()), PathBuf::from(dir));
        assert_eq!(of(r#"["bin/spin"]"#), at("/base/bin/spin", "/base/bin"));
        assert_eq!(of(r#"["/opt/spin"]"#), at("/opt/spin", "/opt"));
    }

    #[test]
    fn arguments_become_single_elements_and_nothing_else() {
        let tool = log();
        let hostile = "x'; rm -rf ~ $(id) `id` \"\n--zone=qa {from} | & > *";
        let given = json!({
            "zone": "green-hill", "from": "-6h", "text": hostile, "ring": "gold-7", "limit": 5
        });
        assert_eq!(
            tool.render(&given).unwrap(),
            [
                "logs",
                "--zone=green-hill",
                "--from=-6h",
                "--limit=5",
                &format!("--grep={hostile}"),
                "--",
                "gold-7",
            ]
        );
        let least = json!({ "zone": "green-hill", "from": "now", "text": null });
        assert_eq!(
            tool.render(&least).unwrap(),
            ["logs", "--zone=green-hill", "--from=now", "--"]
        );
    }

    #[test]
    fn what_an_argument_mustnt_be_is_refused() {
        let tool = log();
        let long = "x".repeat(MAX_VALUE + 1);
        for (name, value, why) in [
            ("zone", json!("qa"), "must be one of green-hill"),
            ("zone", json!(["green-hill"]), "must be a string"),
            ("zone", json!(null), "missing"),
            ("from", json!("yesterday"), "must be a time"),
            ("text", json!("a\0b"), "NUL"),
            ("text", json!(long), "longer"),
            ("ring", json!("gold-7\n"), "as a whole"),
            ("ring", json!("x all"), "as a whole"),
            ("ring", json!("--help"), "as a whole"),
            ("limit", json!(0), "at least 1"),
            ("limit", json!(501), "at most 500"),
            ("limit", json!("5"), "whole number"),
            ("limit", json!(1.5), "whole number"),
            ("speed", json!("fast"), "takes no arguments but"),
        ] {
            let mut given = json!({ "zone": "green-hill", "from": "now" });
            given[name] = value;
            let refused = tool.render(&given).unwrap_err();
            assert!(refused.contains(why), "{given}: {refused}");
        }
        assert!(tool.render(&json!([])).is_err());
        assert!(tool.render(&Value::Null).unwrap_err().contains("missing"));
    }

    #[test]
    fn a_value_that_comes_first_cant_be_a_flag() {
        let text = "[data_tools.t]\ndescription = \"d\"\ncommand = [\"t\", \"{a}{b}\"]\n\
                    [data_tools.t.args]\na = { type = \"string\" }\nb = { type = \"string\" }";
        let tool = parse_block(text, Path::new("/")).unwrap().remove(0);
        let render = |a: &str, b: &str| tool.render(&json!({ "a": a, "b": b }));
        assert_eq!(render("x", "-y").unwrap(), ["x-y"]);
        assert!(render("--exec=id", "").unwrap_err().contains("`-`"));
        assert!(render("", "-rf").is_err());
    }

    #[test]
    fn times_are_iso_8601_or_before_now() {
        for good in [
            "now",
            "-6h",
            "-15m",
            "2026-01-31",
            "2024-02-29T23:59",
            "2026-01-31T09:00:00Z",
            "2026-01-31T09:00:00.123+05:30",
        ] {
            assert!(is_time(good), "{good}");
        }
        for bad in [
            "",
            "-",
            "-h",
            "-6",
            "6h",
            "--6h",
            "-6h -x",
            "-9999999h",
            "2026-02-29",
            "2026-13-01",
            "2026-1-1",
            "2026-01-31T",
            "2026-01-31T24:00",
            "2026-01-31T09:00:00.",
            "2026-01-31T09:00Zulu",
            "2026-01-31 09:00",
            "2026-01-31T09:00:00Z;id",
            "２026-01-31",
        ] {
            assert!(!is_time(bad), "{bad}");
        }
    }

    #[test]
    fn a_command_that_lets_an_argument_be_more_doesnt_load() {
        let text = "x = { type = \"string\" }";
        let optional = "x = { type = \"string\", optional = true }";
        for (command, args, why) in [
            (r#"["{x}"]"#, text, "program can't have"),
            (r#"["t", "--{x}"]"#, text, "which flag"),
            (r#"["t", "-n{x}"]"#, text, "which flag"),
            (r#"["t", "--grep", "{x}"]"#, optional, "what comes next"),
            (r#"["sh", "-c", "grep {x} log"]"#, text, "into code"),
            (
                r#"["/usr/bin/env", "bash", "-ec", "{x}"]"#,
                text,
                "into code",
            ),
            (r#"["python3.12", "-c", "print('{x}')"]"#, text, "into code"),
            (r#"["t"]"#, text, "isn't in `command`"),
            (r#"["t", "{y}"]"#, "", "isn't in `args`"),
            (r#"["t", "{Y}"]"#, "", "isn't in `args`"),
            ("[]", "", "empty"),
            (r#"["t", "{x}"]"#, "x = {}", "one of `enum`"),
            (
                r#"["t", "{x}"]"#,
                "x = { type = \"path\" }",
                "unknown variant",
            ),
            (
                r#"["t", "{x}"]"#,
                "x = { pattern = \"a)|(?:b\" }",
                "regular",
            ),
            (
                r#"["t", "{x}"]"#,
                "x = { type = \"time\", max = 3 }",
                "integer",
            ),
        ] {
            let refused = refused(command, args);
            assert!(refused.contains(why), "{command}: {refused}");
        }
        for (command, args) in [
            (r#"["t", "--grep", "{x}"]"#, text),
            (r#"["t", "--", "{x}"]"#, optional),
            (r#"["sh", "-c", "grep -- \"$1\" log", "sh", "{x}"]"#, text),
            (r#"["t", "-e", "{x}"]"#, text),
            (r#"["t", "{}", "{ x }", "a}{x}"]"#, text),
        ] {
            assert_eq!(refused(command, args), "", "{command}");
        }
    }

    #[test]
    fn an_argument_isnt_code_the_usual_ways_nor_names_what_runs() {
        let text = "x = { type = \"string\" }";
        for command in [
            r#"["bash", "-c", "--", "{x}"]"#,
            r#"["bash", "-co", "pipefail", "{x}"]"#,
            r#"["bash", "{x}"]"#,
            r#"["bash", "-o", "pipefail", "{x}"]"#,
            r#"["awk", "{x}", "log"]"#,
            r#"["awk", "-f", "{x}", "log"]"#,
            r#"["perl", "-E", "{x}"]"#,
            r#"["perl", "-ne", "print if /{x}/", "log"]"#,
            r#"["perl", "-e", "1;", "-e", "{x}"]"#,
            r#"["node", "-p", "{x}"]"#,
            r#"["node", "--eval={x}"]"#,
            r#"["node", "-r", "./a.js", "{x}"]"#,
            r#"["/usr/bin/python3", "{x}"]"#,
            r#"["python3", "-W", "ignore", "-m", "{x}"]"#,
            r#"["env", "-S", "sh -c {x}"]"#,
            r#"["env", "-u", "A", "B=1", "{x}"]"#,
            r#"["env", "B=1", "bash", "{x}"]"#,
            r#"["timeout", "10", "bash", "{x}"]"#,
            r#"["timeout", "10", "{x}"]"#,
            r#"["nice", "-n", "5", "{x}"]"#,
            r#"["uv", "run", "{x}"]"#,
            r#"["timeout", "--signal", "KILL", "10", "{x}"]"#,
            r#"["uv", "run", "--with", "p", "{x}"]"#,
            r#"["npx", "{x}"]"#,
            r#"["bash", "+x", "-c", "{x}"]"#,
            r#"["nu", "-c", "{x}"]"#,
            r#"["php", "-r", "{x}"]"#,
            r#"["php", "-f", "{x}"]"#,
            r#"["ssh", "host", "grep {x} log"]"#,
            r#"["timeout", "10", "ssh", "host", "{x}"]"#,
            r#"["kubectl", "exec", "p", "--", "sh", "-l", "-c", "{x}"]"#,
        ] {
            let refused = refused(command, text);
            assert!(refused.contains("into code"), "{command}: {refused}");
        }
        for command in [
            r#"["bash", "-eo", "pipefail", "log.sh", "{x}"]"#,
            r#"["bash", "-o", "pipefail", "-c", "log \"$1\"", "sh", "{x}"]"#,
            r#"["awk", "-v", "x={x}", "$1 == x", "log"]"#,
            r#"["perl", "-e", "print @ARGV", "{x}"]"#,
            r#"["python3", "-E", "log.py", "-c", "{x}"]"#,
            r#"["python3", "-m", "log", "--grep={x}"]"#,
            r#"["env", "X={x}", "log"]"#,
            r#"["timeout", "{x}", "log"]"#,
            r#"["nice", "-n", "{x}", "log", "{x}"]"#,
            r#"["uv", "run", "log.py", "{x}"]"#,
            r#"["sudo", "-n", "log", "{x}"]"#,
            r#"["php", "log.php", "{x}"]"#,
            r#"["kubectl", "logs", "node", "{x}"]"#,
        ] {
            assert_eq!(refused(command, text), "", "{command}");
        }
    }

    #[test]
    fn an_argument_never_takes_the_place_of_one_left_out() {
        let args = "o = { type = \"string\", optional = true }\nx = { type = \"string\" }";
        for command in [
            r#"["t", "{o}", "{x}"]"#,
            r#"["t", "{x}", "{o}", "log"]"#,
            r#"["t", "a/{o}", "--all={x}", "--", "-"]"#,
        ] {
            let refused = refused(command, args);
            assert!(refused.contains("the place of"), "{command}: {refused}");
        }
        for command in [
            r#"["t", "{x}", "{o}"]"#,
            r#"["t", "--o={o}", "{x}"]"#,
            r#"["t", "{o}", "-n", "{x}"]"#,
        ] {
            assert_eq!(refused(command, args), "", "{command}");
        }
    }

    #[test]
    fn no_tool_gives_agents_the_variables_of_another() {
        let block = |vars: &str| {
            format!(
                "[data_tools.a]\ndescription = \"d\"\ncommand = [\"t\"]\ndir = \"s\"\n\
                 env_file = \"{vars}\"\n[data_tools.b]\ndescription = \"d\"\n\
                 command = [\"t\"]\nskill = \"s\"\nskill_files = [\"vars\"]"
            )
        };
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("s")).unwrap();
        std::fs::write(tmp.path().join("s/vars"), "").unwrap();
        std::os::unix::fs::symlink("vars", tmp.path().join("s/linked")).unwrap();
        for vars in ["vars", "linked"] {
            let err = parse_block(&block(vars), tmp.path()).unwrap_err();
            assert!(err.to_string().contains("`env_file` of `a`"), "{err:#}");
        }
        parse_block(&block("others"), tmp.path()).unwrap();
    }

    #[test]
    fn names_env_and_skill_files_are_held_to_what_agents_may_have() {
        let load = |name: &str, more: &str| {
            let text = format!(
                "[data_tools.{name}]\ndescription = \"d\"\ncommand = [\"t\"]\nskill = \"s\"\n{more}"
            );
            let tools = parse_block(&text, Path::new("/base"));
            tools.map_or_else(|err| format!("{err:#}"), |_| String::new())
        };
        assert_eq!(load("ring-log", "skill_files = [\"a/b.md\"]"), "");
        for name in ["search_code", "Log", "a__b", "\"a,Bash\"", "\"\"", "1a"] {
            assert_ne!(load(name, ""), "", "{name}");
        }
        for (more, why) in [
            ("env = { GH_TOKEN = \"x\" }", "credential"),
            ("env = { MISE_GITHUB_TOKEN = \"x\" }", "credential"),
            ("env = { CLAUDE_CODE_SESSION_ID = \"x\" }", "session"),
            ("env = { \"A=B\" = \"x\" }", "no variable"),
            ("skill_files = [\"../x.md\"]", "isn't a file in"),
            ("skill_files = [\"/etc/passwd\"]", "isn't a file in"),
            ("skill_files = [\".env\"]", "variables"),
            (
                "env_file = \"/base/s/vars\"\nskill_files = [\"vars\"]",
                "variables",
            ),
            ("timeout_secs = 0", "timeout_secs"),
            ("max_output_kb = 4096", "max_output_kb"),
            ("shell = true", "unknown field"),
        ] {
            let refused = load("t", more);
            assert!(refused.contains(why), "{more}: {refused}");
        }
    }
}
