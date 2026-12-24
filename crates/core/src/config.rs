//! Configuration file parsing and PR-to-profile matching.
//!
//! Parsing is pure: anything that needs to inspect a local checkout goes
//! through [`CheckoutResolver`], which the runner crate implements against
//! real jj/git repos.

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use color_eyre::{
    Section,
    eyre::{Result, WrapErr, bail, eyre},
};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use icu_properties::{CodePointSetData, props::Emoji};
use indexmap::IndexMap;
use serde::{Deserialize, de::IgnoredAny};

use crate::{
    authors::{AuthorList, PreferredAuthors},
    data_tools::{self, DataTool, Exposed, RawDataTool, What},
    local::{LocalCheckout, LocalTool},
    manual::{ManualReviews, OtherAuthors},
    pr::{TeamRef, is_owner, is_repo_name},
    repo::{RepoName, Visibility},
    skip::{AuthorFilter, ProfileSkips, SkipRules, TitleFilter, only_excludes},
};

// What each key means when the config leaves it unset, for the loader and
// for showing in its place.
pub const DEFAULT_API_URL: &str = "https://api.github.com";
pub const DEFAULT_RECONCILE: Duration = Duration::from_mins(10);
pub const DEFAULT_MIN_NOTIFICATION_POLL: Duration = Duration::from_secs(60);
pub const DEFAULT_MIN_REFRESH: Duration = Duration::from_secs(60);
pub const DEFAULT_QUIET: Duration = Duration::from_mins(2);
pub const DEFAULT_UPDATED_WITHIN_DAYS: u32 = 14;
pub const DEFAULT_TEAMS: &[&str] = &["*"];
pub const DEFAULT_AUTHORS: &[&str] = &["*"];
pub const DEFAULT_SKIP_DRAFTS: bool = true;
pub const DEFAULT_GIT_URL: &str = "https://github.com";
pub const DEFAULT_CLAUDE: &str = "claude";
pub const DEFAULT_MAX_RUNS: usize = 2;
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_mins(30);
pub const DEFAULT_MANUAL_REVIEWS: bool = true;
pub const DEFAULT_CONFIRM_LOCAL_ACTIONS: bool = true;
pub const DEFAULT_TOOLS: &[&str] = &["Read", "Grep", "Glob", "Agent", "Skill"];
/// The Claude Code tools `tools` may name: none runs commands, writes files
/// or reaches the network itself. Skill and Agent trust what they load: a
/// skill can run shell commands as you, and subagents' file confinement
/// isn't documented; see Tools under Runner in the design doc.
pub const SAFE_TOOLS: &[&str] = &["Read", "Grep", "Glob", "Agent", "Skill", "TodoWrite"];
/// The `model` value that leaves the choice to `claude`, which then uses your
/// own default model at run time.
/// Matched ignoring case; setup writes it lowercase.
pub const AUTO_MODEL: &str = "auto";

#[must_use]
pub fn is_auto_model(model: &str) -> bool {
    model.trim().eq_ignore_ascii_case(AUTO_MODEL)
}

/// Checks that each of `tools` is one of [`SAFE_TOOLS`], saying why one
/// isn't.
pub fn check_tools(tools: &[String]) -> Result<()> {
    for tool in tools {
        if SAFE_TOOLS.contains(&tool.as_str()) {
            continue;
        }
        // `Bash(git *)` is still Bash.
        let name = tool.split('(').next().unwrap_or_default().trim();
        let why = match name {
            "Bash" | "PowerShell" | "REPL" => {
                "it runs commands, which `--restricted` doesn't confine, so it could read \
                 `gh`'s stored token"
            }
            "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
                "it writes files, and the agent is read-only"
            }
            "WebFetch" | "WebSearch" => "it reaches the network, and the agent has no network",
            _ if SAFE_TOOLS.contains(&name) => "`tools` takes bare tool names, not patterns",
            _ => match SAFE_TOOLS.iter().find(|t| t.eq_ignore_ascii_case(name)) {
                Some(_) => "tool names are case-sensitive",
                None => "it isn't one sanic-review knows to be safe",
            },
        };
        return Err(eyre!("`{tool}` isn't allowed: {why}"))
            .suggestion(format!("use some of {}", SAFE_TOOLS.join(", ")));
    }
    Ok(())
}

/// The version control system backing a local checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vcs {
    Jj,
    Git,
}

/// Inspects local checkouts named in the config.
pub trait CheckoutResolver {
    /// Returns the checkout's VCS and the GitHub repository it tracks, using
    /// `remote` if given and remote discovery otherwise.
    fn resolve(&self, path: &Path, remote: Option<&str>) -> Result<(Vcs, RepoName)>;
}

#[derive(Debug)]
pub struct Config {
    pub github: GithubSettings,
    pub poll: PollSettings,
    pub review_requests: ReviewRequestSettings,
    pub runner: RunnerSettings,
    pub tui: TuiSettings,
    pub dashboard: DashboardSettings,
    pub local: LocalSettings,
    /// In file order. A profile has those it names.
    pub data_tools: Vec<Arc<DataTool>>,
    /// In file order; earlier profiles win ties when matching.
    pub profiles: Vec<Profile>,
}

/// Why the config file doesn't load, as [`Config::load`] says: shown
/// whole, every cause and not just the outermost, on one line so the TUI's
/// status bar shows all of it. A TOML error's snippet keeps the line it
/// quotes and drops its gutter and carets.
#[derive(Debug)]
pub struct Unloadable(pub color_eyre::Report);

impl std::fmt::Display for Unloadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let whole = format!("{:#}", self.0);
        let mut lines = whole.lines().map(str::trim).filter(|line| {
            // `  |` and `  |    ^^^^` are only there to point at the line.
            let marks = line.split_once('|').is_some_and(|(gutter, rest)| {
                gutter.trim().is_empty() && rest.trim().chars().all(|c| c == '^')
            });
            !line.is_empty() && !marks
        });
        if let Some(first) = lines.next() {
            f.write_str(first)?;
        }
        lines.try_for_each(|line| write!(f, ": {line}"))
    }
}

#[derive(Debug)]
pub struct GithubSettings {
    pub api_url: String,
    /// Base URL that repo mirrors fetch from, as `<git_url>/<owner>/<name>.git`.
    pub git_url: String,
    /// Logins whose reviews and comments on your own PRs aren't feedback,
    /// such as automation that comments on every PR; see
    /// [`crate::state::Feedback`]. Compared ignoring case.
    pub ignore_authors: Vec<String>,
}

#[derive(Debug)]
pub struct PollSettings {
    /// How often to sync with GitHub while no dashboard tab is in view
    /// and the TUI doesn't have the terminal's focus; also how often your
    /// teams, team members and the hidden counts are refreshed.
    pub reconcile_interval: Duration,
    /// Lower bound on the notifications poll interval; GitHub's
    /// `X-Poll-Interval` can only raise it.
    pub min_notification_interval: Duration,
    /// Fewest seconds between the summaries of one PR that opening its
    /// page, submit page or revise card asks for; also how often to sync
    /// while something is in front, and the fewest between a sync and a
    /// focus's.
    pub min_refresh_interval: Duration,
    /// How long a PR must go without new triggers before its run starts.
    pub quiet_period: Duration,
    /// Only PRs GitHub saw activity on within this many days are looked
    /// at. `None` is no limit.
    pub updated_within_days: Option<u32>,
}

#[derive(Debug)]
pub struct ReviewRequestSettings {
    /// Which of your teams' review requests count as requests to you.
    pub teams: TeamFilter,
    /// Whose PRs count as reviews you owe; the rest are neither listed nor
    /// reviewed automatically.
    pub authors: AuthorFilter,
    /// PRs with a matching title are never reviewed automatically.
    pub skip_titles: TitleFilter,
    /// Draft PRs are never reviewed automatically.
    pub skip_drafts: bool,
    /// Whom the dashboard marks and lists first; see [`PreferredAuthors`].
    pub preferred_authors: AuthorList,
}

/// Ordered team globs; the last pattern that matches a team decides, and a
/// leading `!` excludes. A pattern with a `/` matches `org/slug`, otherwise
/// just the slug. Teams no pattern matches are excluded. A list that
/// [`only_excludes`] is read as if it began with `*`, so an empty one allows
/// every team.
#[derive(Debug)]
pub struct TeamFilter {
    /// As written.
    pub patterns: Vec<String>,
    /// For the patterns, after a `*` if none of them allows a team.
    rules: Vec<(bool, globset::GlobMatcher, bool)>,
}

impl TeamFilter {
    pub fn new(patterns: Vec<String>) -> Result<Self> {
        let rules = only_excludes(&patterns)
            .then_some("*")
            .into_iter()
            .chain(patterns.iter().map(String::as_str))
            .map(|pattern| {
                let (allow, glob) = match pattern.strip_prefix('!') {
                    Some(rest) => (false, rest),
                    None => (true, pattern),
                };
                let matcher = GlobBuilder::new(&glob.to_ascii_lowercase())
                    .literal_separator(true)
                    .build()
                    .wrap_err_with(|| format!("invalid team glob `{pattern}`"))?
                    .compile_matcher();
                Ok((allow, matcher, glob.contains('/')))
            })
            .collect::<Result<_>>()?;
        Ok(Self { patterns, rules })
    }

    #[must_use]
    pub fn allows(&self, team: &TeamRef) -> bool {
        let full = team.to_string();
        self.rules
            .iter()
            .rev()
            .find(|(_, glob, qualified)| glob.is_match(if *qualified { &full } else { &team.slug }))
            .is_some_and(|(allow, _, _)| *allow)
    }
}

#[derive(Debug, Clone)]
pub struct RunnerSettings {
    /// The `claude` executable; a bare name is looked up on `PATH`.
    pub claude: PathBuf,
    /// Agent runs allowed at once, across all PRs.
    pub max_concurrent: usize,
    /// A run still going after this long is killed and marked failed.
    pub timeout: Duration,
    /// Queued reviews are held until you start one, so turning `serve` on
    /// doesn't review every outstanding request at once. On unless the
    /// config turns it off. A profile's own overrides it for its PRs; see
    /// [`Config::manual_reviews`].
    pub manual_reviews: bool,
    /// Authors whose PRs manual reviews never hold.
    pub auto_review_authors: AuthorList,
    /// What manual reviews do with the other authors' review requests: hold
    /// them, or only list them. A profile's own overrides it.
    pub other_authors: OtherAuthors,
}

#[derive(Debug, Default)]
pub struct TuiSettings {
    /// How text fields take keys; `None` leaves it to a guess from the
    /// shell's settings.
    pub keys: Option<Keys>,
}

#[derive(Debug)]
pub struct DashboardSettings {
    /// Whether the dashboard asks before an action that changes only
    /// sanic-review's own state; see `dashboard.confirm_local_actions`.
    pub confirm_local_actions: bool,
    /// The emoji the Copy for Slack text uses per state.
    pub slack_emoji: SlackEmoji,
}

/// How your local copies of your PRs are compared with what's pushed; see
/// [`crate::local`].
#[derive(Debug, Default)]
pub struct LocalSettings {
    /// For the checkouts that `checkouts` doesn't name.
    pub tool: LocalTool,
    /// By the checkout's path, each one of a profile's `repos`.
    pub checkouts: HashMap<PathBuf, LocalTool>,
}

impl LocalSettings {
    fn from_raw(raw: RawLocal, paths: &PathContext<'_>, profiles: &[Profile]) -> Result<Self> {
        let tool = |value: Option<toml::Value>| {
            value.map_or(Ok(LocalTool::default()), |v| resolve_tool(v, paths))
        };
        let mut checkouts = HashMap::new();
        for (written, value) in raw.checkouts {
            let path = paths.expand(&written)?;
            let named = checkouts_of(profiles).any(|(checkout, _)| checkout.path == path);
            if !named {
                return Err(eyre!("no profile's `repos` has the checkout `{written}`"))
                    .suggestion("write its path as `repos` does, or remove it");
            }
            let tool = tool(Some(value)).wrap_err_with(|| format!("for `{written}`"))?;
            if checkouts.insert(path, tool).is_some() {
                bail!("`{written}` is there twice");
            }
        }
        Ok(Self {
            tool: tool(raw.command)?,
            checkouts,
        })
    }
}

/// The checkouts `profiles` name, with the repository each is of.
fn checkouts_of(profiles: &[Profile]) -> impl Iterator<Item = (&Checkout, &RepoName)> {
    let targets = profiles.iter().flat_map(|p| &p.targets);
    targets.filter_map(|target| match (&target.checkout, &target.scope) {
        (Some(checkout), Scope::Repo(repo)) => Some((checkout, repo)),
        _ => None,
    })
}

/// `local.command`, or one of `local.checkouts`: a program and its arguments,
/// `"git"` or `"off"`. A program given by path is resolved as the config's
/// other paths are, so it never depends on the checkout it runs in.
fn resolve_tool(value: toml::Value, paths: &PathContext<'_>) -> Result<LocalTool> {
    const SHAPE: &str = "write `[\"program\", \"argument\", ...]`, `\"git\"` or `\"off\"`";
    let argv = match value {
        toml::Value::String(word) if word == "git" => return Ok(LocalTool::Git),
        toml::Value::String(word) if word == "off" => return Ok(LocalTool::Off),
        toml::Value::Array(items) => items
            .into_iter()
            .map(|item| match item {
                toml::Value::String(text) if !text.contains('\0') => Some(text),
                _ => None,
            })
            .collect::<Option<Vec<_>>>(),
        _ => None,
    };
    let Some(mut argv) = argv.filter(|argv| argv.first().is_some_and(|p| !p.trim().is_empty()))
    else {
        return Err(eyre!("not a command: no shell reads it")).suggestion(SHAPE);
    };
    if argv[0].contains('/') {
        let program = paths.expand(&argv[0])?;
        argv[0] = program
            .to_str()
            .map(String::from)
            .ok_or_else(|| eyre!("the program's path isn't UTF-8"))?;
    }
    Ok(LocalTool::Command(argv))
}

/// The Slack shortcode or Unicode emoji Copy for Slack writes for each state
/// of a group's PR; see `dashboard.slack_emoji`. A PR has its main status's,
/// then those of what modifies it: `conflicts`, `draft` and `blocked`. None
/// says anything of its checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackEmoji {
    /// Posted, and your stance is approved; or, your own PR, approved.
    pub approved: String,
    /// Posted, and your stance is commented or changes requested.
    pub commented: String,
    pub drafted: String,
    /// Running, queued or held.
    pub in_review: String,
    pub left: String,
    pub merged: String,
    pub closed: String,
    /// Your own PR, open and waiting for review.
    pub waiting: String,
    /// Your own PR, with feedback you haven't pushed since, or a comment to
    /// answer, and no decision standing. Not `commented`, which is your own
    /// stance on others' PRs.
    pub commented_on: String,
    /// Pushed since the latest feedback on your own PR, or since your review
    /// of someone else's.
    pub needs_rereview: String,
    /// Your own PR, with changes requested.
    pub changes_requested: String,
    /// Someone else's PR you're asked to review, which another has approved.
    pub approved_by_others: String,
    /// A draft, beside its status, or alone on your own with no feedback.
    pub draft: String,
    /// Beside the status: it conflicts with its base.
    pub conflicts: String,
    /// Beside the status: approved, but GitHub won't merge it for something
    /// other than its checks or conflicts.
    pub blocked: String,
}

impl Default for SlackEmoji {
    fn default() -> Self {
        Self {
            approved: ":white_check_mark:".into(),
            commented: ":speech_balloon:".into(),
            drafted: ":memo:".into(),
            in_review: ":eyes:".into(),
            left: ":hourglass:".into(),
            merged: ":merged:".into(),
            closed: ":no_entry_sign:".into(),
            waiting: ":hourglass_flowing_sand:".into(),
            commented_on: ":speech_balloon:".into(),
            needs_rereview: ":large_blue_circle:".into(),
            changes_requested: ":warning:".into(),
            approved_by_others: ":busts_in_silhouette:".into(),
            draft: ":construction:".into(),
            conflicts: ":crossed_swords:".into(),
            blocked: ":octagonal_sign:".into(),
        }
    }
}

impl SlackEmoji {
    fn from_raw(raw: Option<RawSlackEmoji>) -> Result<Self> {
        let mut emoji = Self::default();
        let Some(raw) = raw else { return Ok(emoji) };
        let slots = [
            ("approved", raw.approved, &mut emoji.approved),
            ("commented", raw.commented, &mut emoji.commented),
            ("drafted", raw.drafted, &mut emoji.drafted),
            ("in_review", raw.in_review, &mut emoji.in_review),
            ("left", raw.left, &mut emoji.left),
            ("merged", raw.merged, &mut emoji.merged),
            ("closed", raw.closed, &mut emoji.closed),
            ("waiting", raw.waiting, &mut emoji.waiting),
            ("commented_on", raw.commented_on, &mut emoji.commented_on),
            (
                "needs_rereview",
                raw.needs_rereview,
                &mut emoji.needs_rereview,
            ),
            (
                "changes_requested",
                raw.changes_requested,
                &mut emoji.changes_requested,
            ),
            (
                "approved_by_others",
                raw.approved_by_others,
                &mut emoji.approved_by_others,
            ),
            ("draft", raw.draft, &mut emoji.draft),
            ("conflicts", raw.conflicts, &mut emoji.conflicts),
            ("blocked", raw.blocked, &mut emoji.blocked),
        ];
        for (key, value, slot) in slots {
            let Some(value) = value else { continue };
            if !is_shortcode(&value) && !is_emoji(&value) {
                bail!(
                    "`dashboard.slack_emoji.{key}` must be a Slack shortcode such as `:eyes:`, \
                     or one emoji such as `\u{1f440}`"
                );
            }
            *slot = value;
        }
        Ok(emoji)
    }
}

/// `:name:` with a name of lowercase letters, digits, `_`, `+` and `-`: a
/// value that can't carry markup or a mention into the copy.
fn is_shortcode(text: &str) -> bool {
    text.strip_prefix(':')
        .and_then(|rest| rest.strip_suffix(':'))
        .is_some_and(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '+' | '-'))
        })
}

/// Exactly one Unicode emoji and nothing else, so no text, space, control
/// or bidi character: a character with the Emoji property, alone, with a
/// skin tone or with the selector that shows it as an emoji; a few of those
/// joined into one ("👩‍🚀"); a flag's two letters; or a keycap. Digits, `#`
/// and `*`, which have the property too, count only as keycaps. A flag
/// spelled with tag characters, as Scotland's, is refused: they're invisible
/// by themselves and can spell anything.
pub(crate) fn is_emoji(text: &str) -> bool {
    /// The most emoji Unicode joins into one: a couple and what's between.
    const MOST_JOINED: usize = 4;
    const JOINER: char = '\u{200d}';
    const SHOWN_AS_EMOJI: char = '\u{fe0f}';
    let regional = |c: char| ('\u{1f1e6}'..='\u{1f1ff}').contains(&c);
    let skin_tone = |c: char| ('\u{1f3fb}'..='\u{1f3ff}').contains(&c);
    let base =
        |c: char| !c.is_ascii() && !regional(c) && CodePointSetData::new::<Emoji>().contains(c);
    let one = |part: &str| {
        let chars: Vec<char> = part.chars().collect();
        match chars[..] {
            [c] => base(c),
            [c, end] => base(c) && (end == SHOWN_AS_EMOJI || skin_tone(end)),
            _ => false,
        }
    };
    let chars: Vec<char> = text.chars().collect();
    match chars[..] {
        [a, b] if regional(a) && regional(b) => true,
        ['0'..='9' | '#' | '*', SHOWN_AS_EMOJI, '\u{20e3}'] => true,
        _ => text.split(JOINER).count() <= MOST_JOINED && text.split(JOINER).all(one),
    }
}

/// Which editing keys a text field takes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keys {
    /// Readline's defaults: Ctrl-A, Ctrl-E, Alt-F and the rest.
    #[default]
    Emacs,
    /// Typing inserts; Esc goes to normal mode for vi's motions.
    Vi,
}

/// How hard a review works: its skills' level, and, no lower than
/// [`Effort::Medium`], `claude --effort` (see [`Effort::agent`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Self; 5] = [Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];
    /// [`Effort::ALL`]'s names, in order.
    pub const NAMES: &[&str] = &["low", "medium", "high", "xhigh", "max"];

    /// As the config and `claude --effort` write it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// The `claude --effort` the agent itself runs at. Below medium, agents
    /// skipped their procedure's steps, so a lower level reaches only skills.
    #[must_use]
    pub fn agent(self) -> Self {
        self.max(Self::Medium)
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Effort {
    type Err = color_eyre::eyre::Report;

    fn from_str(s: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|e| e.name() == s)
            .ok_or_else(|| {
                eyre!(
                    "`{s}` isn't an effort level; use one of {}",
                    Self::NAMES.join(", ")
                )
            })
    }
}

/// For which PRs' reviews agents may have the source of the packages that the
/// PR's lockfile pins. The registry learns which ones, so by default only for
/// those that anyone can read there.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencySource {
    #[default]
    Public,
    Always,
    Never,
}

impl DependencySource {
    /// The names the config has for them.
    pub const NAMES: &[&str] = &["public", "always", "never"];

    /// Whether it's for a PR in a repository that `visibility` can read. One
    /// that isn't known counts as private.
    #[must_use]
    pub fn covers(self, visibility: Option<Visibility>) -> bool {
        match self {
            Self::Public => visibility == Some(Visibility::Public),
            Self::Always => true,
            Self::Never => false,
        }
    }
}

impl Keys {
    /// As the config writes it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Emacs => "emacs",
            Self::Vi => "vi",
        }
    }
}

#[derive(Debug)]
pub struct Profile {
    pub name: String,
    pub instructions: Vec<PathBuf>,
    /// Skill directories whose `SKILL.md` the agent follows as its review
    /// procedure, each inlined in the system prompt.
    pub procedure: Vec<PathBuf>,
    pub skills: Vec<PathBuf>,
    /// The skills its procedure requires, replacing the `/name`s it writes.
    pub finders: Option<Vec<String>>,
    /// The profile's own `model`, or else `runner.model`. `None` is
    /// [`AUTO_MODEL`]: `claude` gets no `--model`.
    pub model: Option<String>,
    /// The profile's own `effort`, or else `runner.effort`, or else
    /// [`Effort::Medium`]. A run started with an effort of its own uses that.
    pub effort: Effort,
    /// The tools its agent may use: the profile's own `tools`, or else
    /// `runner.tools`, or else [`DEFAULT_TOOLS`]. Each is one of
    /// [`SAFE_TOOLS`].
    pub tools: Vec<String>,
    /// Directories its agent may read besides those repositories: the profile's
    /// own `read_paths`, or else `runner.read_paths`. Given as they are on
    /// disk, unlike [`Profile::reference_repos`].
    pub read_paths: Vec<PathBuf>,
    pub auto_fix: bool,
    /// Added to `review_requests.skip_titles` for PRs this profile matches.
    pub skip_titles: TitleFilter,
    /// Checked after `review_requests.authors` for PRs this profile matches.
    pub authors: AuthorFilter,
    /// Overrides `review_requests.skip_drafts` for PRs this profile matches.
    pub skip_drafts: Option<bool>,
    /// Overrides `runner.manual_reviews` for PRs this profile matches.
    pub manual_reviews: Option<bool>,
    /// Added to `runner.auto_review_authors` for PRs this profile matches.
    pub auto_review_authors: AuthorList,
    /// Overrides `runner.other_authors` for PRs this profile matches.
    pub other_authors: Option<OtherAuthors>,
    /// Repositories and orgs its agents may be given beyond those `repos`
    /// names; see [`Profile::reaches`]. Being here doesn't watch them.
    pub reach: Vec<Scope>,
    /// Lets reviews of PRs in public repositories draw on private ones.
    pub private_reach_from_public: bool,
    /// Whether its agents may ask `serve` for more repositories in its reach
    /// while they run.
    pub agent_github: bool,
    /// Which PRs' packages its agents may ask `serve` for the source of. None
    /// without [`Profile::agent_github`].
    pub dependency_source: DependencySource,
    /// The branches, besides each repository's default one, whose `.claude`
    /// doesn't hold a PR that is to be merged into them. By exact name, in the
    /// PR's own repository, whichever that is.
    pub trusted_bases: Vec<String>,
    /// The commands its agents may have `serve` run to query your own systems.
    /// None for a PR in a public repository.
    pub data_tools: Vec<Arc<DataTool>>,
    pub targets: Vec<Target>,
}

impl Profile {
    /// The repositories whose default branches its agents get beside the
    /// PR: those `repos` names, by a checkout or as `owner/name`, each once.
    /// An org entry gives none, since an org can hold any number.
    #[must_use]
    pub fn reference_repos(&self) -> Vec<RepoName> {
        let mut repos: Vec<RepoName> = Vec::new();
        for target in &self.targets {
            if let Scope::Repo(repo) = &target.scope
                && !repos.contains(repo)
            {
                repos.push(repo.clone());
            }
        }
        repos
    }

    /// Whether its agents may be given `repo`: a `repos` entry covers it,
    /// whatever that entry's `paths`, or a `reach` one does. An org entry
    /// covers a repo that another profile names, too.
    #[must_use]
    pub fn reaches(&self, repo: &RepoName) -> bool {
        self.whole_reach().covers(repo)
    }

    /// Everything [`Profile::reaches`] goes by, to keep apart from the
    /// profile.
    #[must_use]
    pub fn whole_reach(&self) -> Reach {
        let watched = self.targets.iter().map(|t| &t.scope);
        Reach {
            scopes: watched.chain(&self.reach).cloned().collect(),
            readers: Readers::Unknown,
        }
    }
}

/// The repositories a profile's agents may be given; see
/// [`Profile::reaches`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reach {
    scopes: Vec<Scope>,
    readers: Readers,
}

/// Who can read a review that quotes what a [`Reach`] covers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Readers {
    /// Not looked into: it's a profile's, for no PR yet.
    #[default]
    Unknown,
    /// Those the profile trusts with all of it.
    Trusted,
    /// Anyone, or it isn't known.
    Anyone {
        /// The PR's own repository.
        own: RepoName,
        /// It covers none but these.
        only: BTreeSet<RepoName>,
        /// Those that are public right now, by their names now.
        public: BTreeSet<RepoName>,
    },
}

/// What of a [`Reach`] may be named.
#[derive(Debug, PartialEq, Eq)]
pub struct Named<'a> {
    pub repos: Vec<&'a RepoName>,
    /// Orgs and users, all of whose repositories it covers, if `whole`, and
    /// otherwise the public ones.
    pub owners: Vec<&'a str>,
    /// Whether that's all of it. Otherwise there may be more.
    pub whole: bool,
}

impl Reach {
    #[must_use]
    pub fn covers(&self, repo: &RepoName) -> bool {
        self.scopes.iter().any(|scope| scope.covers(repo))
            && match &self.readers {
                Readers::Unknown | Readers::Trusted => true,
                Readers::Anyone { only, .. } => only.contains(repo),
            }
    }

    /// Every org, user and repository it's made of, whoever may know of them:
    /// for finding what it covers, never for telling an agent, which
    /// [`Reach::named`] is for. Whether one it leads to is covered is
    /// [`Reach::covers`]'s to say.
    #[must_use]
    pub fn scopes(&self) -> &[Scope] {
        &self.scopes
    }

    /// What of it an agent may be told by name, without repeats. `None` unless
    /// it's been settled, by [`Reach::for_a_pr_in`] or [`Reach::trusted`], who
    /// reads the review: names can be private too.
    #[must_use]
    pub fn named(&self) -> Option<Named<'_>> {
        let mut named = Named {
            repos: Vec::new(),
            owners: Vec::new(),
            whole: self.readers == Readers::Trusted,
        };
        let may = |scope: &Scope| match (&self.readers, scope) {
            (Readers::Unknown, _) => false,
            (Readers::Trusted, _) => true,
            (Readers::Anyone { own, public, .. }, Scope::Repo(repo)) => {
                repo != own && public.contains(repo)
            }
            // That the profile reaches it may be private, though the owner
            // isn't, unless a name that's given has it already.
            (Readers::Anyone { own, public, .. }, Scope::Org(org)) => {
                own.owner == *org
                    || self.scopes.iter().any(|scope| {
                        matches!(scope, Scope::Repo(repo)
                            if repo.owner == *org && public.contains(repo))
                    })
            }
        };
        if self.readers == Readers::Unknown {
            return None;
        }
        for scope in self.scopes.iter().filter(|scope| may(scope)) {
            match scope {
                Scope::Org(org) if !named.owners.contains(&org.as_str()) => {
                    named.owners.push(org);
                }
                Scope::Repo(repo) if !named.repos.contains(&repo) => named.repos.push(repo),
                Scope::Org(_) | Scope::Repo(_) => {}
            }
        }
        Some(named)
    }

    /// Lets [`Reach::named`] name those of `public` it covers in a review
    /// anyone may read. GitHub has to have just said that they're public, by
    /// these names.
    #[must_use]
    pub fn naming(mut self, public: impl IntoIterator<Item = RepoName>) -> Self {
        if let Readers::Anyone { public: named, .. } = &mut self.readers {
            named.extend(public);
        }
        self
    }

    /// Without what lets it be named, for when who reads the review was only
    /// looked up some time ago. It covers the same.
    #[must_use]
    pub fn unnamed(mut self) -> Self {
        match &mut self.readers {
            Readers::Unknown => {}
            Readers::Trusted => self.readers = Readers::Unknown,
            Readers::Anyone { public, .. } => public.clear(),
        }
        self
    }

    /// Whether it covers less than its scopes for a review of a PR in `own`
    /// that anyone may read.
    #[must_use]
    pub fn is_narrowed(&self, own: &RepoName) -> bool {
        let beyond = |scope: &Scope| !matches!(scope, Scope::Repo(repo) if repo == own);
        matches!(self.readers, Readers::Anyone { .. }) && self.scopes.iter().any(beyond)
    }

    /// This, for a PR in `own`, given what's `known` of who can read which
    /// repository. Anyone can read a review of a public PR, so its agent gets
    /// only `own` and public repositories. What isn't known goes the way that
    /// gives less: `own` is public, and any other private.
    #[must_use]
    pub fn for_a_pr_in(self, own: &RepoName, known: &HashMap<RepoName, Visibility>) -> Self {
        if known.get(own) == Some(&Visibility::Private) {
            return self.trusted();
        }
        let public = known
            .iter()
            .filter(|(_, found)| **found == Visibility::Public)
            .map(|(repo, _)| repo.clone());
        Self {
            readers: Readers::Anyone {
                own: own.clone(),
                only: public.chain([own.clone()]).collect(),
                public: BTreeSet::new(),
            },
            ..self
        }
    }

    /// This, for a profile that gives private repositories to reviews that
    /// anyone can read, [`Profile::private_reach_from_public`].
    #[must_use]
    pub fn trusted(self) -> Self {
        Self {
            readers: Readers::Trusted,
            ..self
        }
    }
}

/// One entry of a profile's `repos` list.
#[derive(Debug)]
pub struct Target {
    pub scope: Scope,
    pub paths: Option<PathFilter>,
    /// Set for entries that name a local checkout.
    pub checkout: Option<Checkout>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Lowercased org or user login.
    Org(String),
    Repo(RepoName),
}

impl Scope {
    fn covers(&self, repo: &RepoName) -> bool {
        match self {
            Self::Org(org) => *org == repo.owner,
            Self::Repo(r) => r == repo,
        }
    }

    /// Parses a `reach` entry, `owner/name` or an org or user login, held
    /// to GitHub's own characters, so no pattern, URL or path gets in.
    fn parse_reach(entry: &str) -> Result<Self> {
        let scope = match entry.split_once('/') {
            Some((owner, name)) if is_owner(owner) && is_repo_name(name) => {
                Self::Repo(RepoName::new(owner, name))
            }
            None if is_owner(entry) => Self::Org(entry.to_ascii_lowercase()),
            _ if entry.contains(['*', '?', '!', '[', ']', '{', '}']) => {
                return Err(eyre!("`{entry}` is a pattern, which `reach` doesn't take"))
                    .suggestion("name an org to reach all of its repositories");
            }
            _ => bail!("`{entry}` isn't an `owner/name` repository or an org or user name"),
        };
        Ok(scope)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    pub path: PathBuf,
    pub vcs: Vcs,
}

/// Globs relative to the repository root.
#[derive(Debug)]
pub struct PathFilter {
    pub patterns: Vec<String>,
    set: GlobSet,
}

impl PathFilter {
    fn new(patterns: Vec<String>) -> Result<Self> {
        let mut builder = GlobSetBuilder::new();
        for pattern in &patterns {
            let glob = GlobBuilder::new(pattern.trim_start_matches('/'))
                .literal_separator(true)
                .build()
                .wrap_err_with(|| format!("invalid path glob `{pattern}`"))?;
            builder.add(glob);
        }
        let set = builder.build()?;
        Ok(Self { patterns, set })
    }

    #[must_use]
    pub fn matches_any<S: AsRef<str>>(&self, files: &[S]) -> bool {
        files.iter().any(|f| self.set.is_match(f.as_ref()))
    }
}

impl Target {
    fn covers(&self, repo: &RepoName) -> bool {
        self.scope.covers(repo)
    }

    fn specificity(&self) -> u8 {
        match (&self.scope, &self.paths) {
            (Scope::Org(_), _) => 0,
            (Scope::Repo(_), None) => 1,
            (Scope::Repo(_), Some(_)) => 2,
        }
    }
}

/// The profile and entry a PR matched.
#[derive(Debug, Clone, Copy)]
pub struct Match<'a> {
    pub profile: &'a Profile,
    pub target: &'a Target,
}

/// `user:` for each org entry of `targets`, `repo:` for each repo outside
/// them, in order and each once.
fn scope_of(targets: &[&Target]) -> Vec<String> {
    let orgs: Vec<&str> = targets
        .iter()
        .filter_map(|t| match &t.scope {
            Scope::Org(org) => Some(org.as_str()),
            Scope::Repo(_) => None,
        })
        .collect();
    let mut scope: Vec<String> = Vec::new();
    for target in targets {
        let qualifier = match &target.scope {
            Scope::Org(org) => format!("user:{org}"),
            Scope::Repo(repo) if orgs.contains(&repo.owner.as_str()) => continue,
            Scope::Repo(repo) => format!("repo:{repo}"),
        };
        if !scope.contains(&qualifier) {
            scope.push(qualifier);
        }
    }
    scope
}

impl Config {
    /// Whether any entry could match a PR in `repo`. Cheap pre-filter for
    /// notifications, before fetching the PR.
    #[must_use]
    pub fn watches(&self, repo: &RepoName) -> bool {
        self.targets().any(|(_, t)| t.covers(repo))
    }

    /// Search qualifiers that keep a GitHub search to watched repos:
    /// `user:` for each org entry, `repo:` for each repo outside them, in
    /// file order and each once. GitHub ORs repeated ones.
    #[must_use]
    pub fn search_scope(&self) -> Vec<String> {
        scope_of(&self.targets().map(|(_, t)| t).collect::<Vec<_>>())
    }

    /// [`Config::search_scope`] restricted to the entries of the profile
    /// named `name`: where only that profile could match a PR.
    #[must_use]
    pub fn profile_search_scope(&self, name: &str) -> Vec<String> {
        let targets: Vec<&Target> = self
            .targets()
            .filter(|(p, _)| p.name == name)
            .map(|(_, t)| t)
            .collect();
        scope_of(&targets)
    }

    /// Whether matching a PR in `repo` needs its changed files.
    #[must_use]
    pub fn needs_files(&self, repo: &RepoName) -> bool {
        self.targets()
            .any(|(_, t)| t.paths.is_some() && t.covers(repo))
    }

    /// The most specific matching entry (path-scoped, then repo, then org);
    /// ties go to the entry that appears first in the file.
    ///
    /// A repo entry claims its repo: once one exists, org entries no longer
    /// apply to that repo, so a PR outside a path-scoped entry's globs
    /// matches nothing rather than falling back to the org.
    #[must_use]
    pub fn match_pr<S: AsRef<str>>(&self, repo: &RepoName, files: &[S]) -> Option<Match<'_>> {
        self.best_match(repo, |paths| paths.matches_any(files))
    }

    /// [`Config::match_pr`] for a PR whose files aren't known, as a merged
    /// or closed one's aren't: every path-scoped entry covering `repo`
    /// counts as matching.
    #[must_use]
    pub fn match_repo(&self, repo: &RepoName) -> Option<Match<'_>> {
        self.best_match(repo, |_| true)
    }

    fn best_match(
        &self,
        repo: &RepoName,
        paths_match: impl Fn(&PathFilter) -> bool,
    ) -> Option<Match<'_>> {
        let claimed = self
            .targets()
            .any(|(_, t)| matches!(t.scope, Scope::Repo(_)) && t.covers(repo));
        let mut best: Option<Match<'_>> = None;
        for (profile, target) in self.targets() {
            if !target.covers(repo) || (claimed && matches!(target.scope, Scope::Org(_))) {
                continue;
            }
            if let Some(paths) = &target.paths
                && !paths_match(paths)
            {
                continue;
            }
            if best.is_none_or(|b| target.specificity() > b.target.specificity()) {
                best = Some(Match { profile, target });
            }
        }
        best
    }

    /// The skip settings, to share with what decides and shows skips.
    #[must_use]
    pub fn skip_rules(&self) -> SkipRules {
        SkipRules {
            titles: self.review_requests.skip_titles.clone(),
            authors: self.review_requests.authors.clone(),
            drafts: self.review_requests.skip_drafts,
            profile_names: self.profiles.iter().map(|p| p.name.clone()).collect(),
            profiles: self
                .profiles
                .iter()
                .map(|p| {
                    let own = ProfileSkips {
                        titles: p.skip_titles.clone(),
                        authors: p.authors.clone(),
                        drafts: p.skip_drafts,
                    };
                    (p.name.clone(), own)
                })
                .collect(),
        }
    }

    /// Which PRs manual reviews hold, to share with what holds and shows
    /// them.
    #[must_use]
    pub fn manual_reviews(&self) -> ManualReviews {
        ManualReviews {
            runner: self.runner.manual_reviews,
            overrides: self
                .profiles
                .iter()
                .filter_map(|p| Some((p.name.clone(), p.manual_reviews?)))
                .collect(),
            auto: self.runner.auto_review_authors.clone(),
            profile_auto: self
                .profiles
                .iter()
                .filter(|p| p.auto_review_authors != AuthorList::default())
                .map(|p| (p.name.clone(), p.auto_review_authors.clone()))
                .collect(),
            members: std::sync::Arc::default(),
            other_authors: self.runner.other_authors,
            other_overrides: self
                .profiles
                .iter()
                .filter_map(|p| Some((p.name.clone(), p.other_authors?)))
                .collect(),
        }
    }

    /// Whom the dashboard marks and lists first, with no team's members
    /// known yet.
    #[must_use]
    pub fn preferred_authors(&self) -> PreferredAuthors {
        PreferredAuthors {
            list: self.review_requests.preferred_authors.clone(),
            members: std::sync::Arc::default(),
        }
    }

    /// Each checkout that profiles name and `local` doesn't turn off, once,
    /// with what to ask it with.
    #[must_use]
    pub fn local_checkouts(&self) -> Vec<LocalCheckout> {
        let mut found: Vec<LocalCheckout> = Vec::new();
        for (checkout, repo) in checkouts_of(&self.profiles) {
            if let Some(known) = found.iter_mut().find(|c| c.path == checkout.path) {
                if !known.repos.contains(repo) {
                    known.repos.push(repo.clone());
                }
                continue;
            }
            let own = self.local.checkouts.get(&checkout.path);
            found.push(LocalCheckout {
                path: checkout.path.clone(),
                repos: vec![repo.clone()],
                tool: own.unwrap_or(&self.local.tool).clone(),
            });
        }
        found.retain(|checkout| checkout.tool != LocalTool::Off);
        found
    }

    fn targets(&self) -> impl Iterator<Item = (&Profile, &Target)> {
        self.profiles
            .iter()
            .flat_map(|p| p.targets.iter().map(move |t| (p, t)))
    }

    /// Reads and resolves the config at `path`.
    pub fn load(path: &Path, resolver: &dyn CheckoutResolver) -> Result<Self> {
        Self::load_with_text(path, resolver).map(|(config, _)| config)
    }

    /// [`Config::load`], with the text it loaded, so an edit of the file
    /// can start from what was checked.
    pub fn load_with_text(path: &Path, resolver: &dyn CheckoutResolver) -> Result<(Self, String)> {
        let text = Self::read_text(path)?
            .ok_or_else(|| eyre!("config {} doesn't exist", path.display()))
            .suggestion("run `sanic-review setup` to write one")?;
        let config = Self::parse_file(&text, path, resolver)?;
        Ok((config, text))
    }

    /// The text of the config file at `path`, or `None` when there's no
    /// such file, including when `path` is a symlink to one that doesn't
    /// exist. Any other failure to read it is an error.
    pub fn read_text(path: &Path) -> Result<Option<String>> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).wrap_err_with(|| format!("reading config {}", path.display())),
        }
    }

    /// Parses `text` as the config file at `path`: relative paths resolve
    /// against its directory, and errors name it.
    pub fn parse_file(text: &str, path: &Path, resolver: &dyn CheckoutResolver) -> Result<Self> {
        let base = path.parent().unwrap_or(Path::new("."));
        Self::parse(text, base, resolver).wrap_err_with(|| format!("in config {}", path.display()))
    }

    /// Parses config text. Relative paths resolve against `base`.
    pub fn parse(text: &str, base: &Path, resolver: &dyn CheckoutResolver) -> Result<Self> {
        let mut raw: RawConfig = toml::from_str(text)?;
        check_not_zero(&raw)?;
        if raw.profile.is_empty() {
            return Err(eyre!("no profiles configured"))
                .suggestion("add a `[profile.<name>]` table with a `repos` list");
        }
        let paths = PathContext { base };
        // Folded into each profile, which is all a run reads.
        let defaults = ProfileDefaults::new(
            raw.runner.model.take(),
            raw.runner.effort.take(),
            raw.runner.tools.take(),
            &raw.runner.read_paths,
            &paths,
        )?;
        let runner = resolve_runner(raw.runner, &paths)?;
        let data_tools = data_tools::resolve(raw.data_tools, base)?;
        let profiles = raw
            .profile
            .into_iter()
            .map(|(name, p)| {
                resolve_profile(&name, p, &paths, resolver, &defaults, &data_tools)
                    .wrap_err_with(|| format!("in profile `{name}`"))
            })
            .collect::<Result<Vec<Profile>>>()?;
        check_exposed(&profiles)?;
        Ok(Self {
            local: LocalSettings::from_raw(raw.local, &paths, &profiles).wrap_err("in `local`")?,
            github: GithubSettings {
                ignore_authors: raw.github.ignore_authors,
                api_url: raw.github.api_url.unwrap_or_else(|| DEFAULT_API_URL.into()),
                git_url: raw.github.git_url.unwrap_or_else(|| DEFAULT_GIT_URL.into()),
            },
            poll: PollSettings {
                reconcile_interval: raw
                    .poll
                    .reconcile_secs
                    .map_or(DEFAULT_RECONCILE, Duration::from_secs),
                min_notification_interval: raw
                    .poll
                    .min_notification_secs
                    .map_or(DEFAULT_MIN_NOTIFICATION_POLL, Duration::from_secs),
                min_refresh_interval: raw
                    .poll
                    .min_refresh_secs
                    .map_or(DEFAULT_MIN_REFRESH, Duration::from_secs),
                quiet_period: raw
                    .poll
                    .quiet_secs
                    .map_or(DEFAULT_QUIET, Duration::from_secs),
                updated_within_days: match raw.poll.updated_within_days {
                    None => Some(DEFAULT_UPDATED_WITHIN_DAYS),
                    Some(0) => None,
                    Some(days) => Some(days),
                },
            },
            review_requests: ReviewRequestSettings {
                teams: TeamFilter::new(
                    raw.review_requests
                        .teams
                        .unwrap_or_else(|| DEFAULT_TEAMS.iter().map(|&t| t.into()).collect()),
                )
                .wrap_err("in `review_requests.teams`")?,
                authors: AuthorFilter::global(
                    raw.review_requests
                        .authors
                        .unwrap_or_else(|| DEFAULT_AUTHORS.iter().map(|&a| a.into()).collect()),
                )
                .wrap_err("in `review_requests.authors`")?,
                skip_titles: TitleFilter::new(raw.review_requests.skip_titles)
                    .wrap_err("in `review_requests.skip_titles`")?,
                skip_drafts: raw
                    .review_requests
                    .skip_drafts
                    .unwrap_or(DEFAULT_SKIP_DRAFTS),
                preferred_authors: AuthorList::new(raw.review_requests.preferred_authors)
                    .wrap_err("in `review_requests.preferred_authors`")?,
            },
            runner,
            tui: TuiSettings { keys: raw.tui.keys },
            dashboard: DashboardSettings {
                confirm_local_actions: raw
                    .dashboard
                    .confirm_local_actions
                    .unwrap_or(DEFAULT_CONFIRM_LOCAL_ACTIONS),
                slack_emoji: SlackEmoji::from_raw(raw.dashboard.slack_emoji)
                    .wrap_err("in `dashboard.slack_emoji`")?,
            },
            data_tools,
            profiles,
        })
    }
}

impl Config {
    /// What else of its data tools agents can read by themselves, which it's
    /// worth a warning of.
    #[must_use]
    pub fn exposed(&self) -> Vec<Exposed> {
        data_tools::exposed(&self.profiles, &granted_tools(&self.profiles))
    }
}

/// `$XDG_CONFIG_HOME/sanic-review/config.toml`, falling back to `~/.config`.
pub fn default_config_path() -> Result<PathBuf> {
    Ok(xdg_dir("XDG_CONFIG_HOME", ".config")?
        .join("sanic-review")
        .join("config.toml"))
}

/// `$XDG_DATA_HOME/sanic-review`, falling back to `~/.local/share`.
pub fn default_data_dir() -> Result<PathBuf> {
    Ok(xdg_dir("XDG_DATA_HOME", ".local/share")?.join("sanic-review"))
}

/// Where pr-roundup keeps its tags: `$XDG_DATA_HOME/pr-roundup/tags.db`,
/// falling back to `~/.local/share`.
pub fn default_roundup_tags() -> Result<PathBuf> {
    Ok(xdg_dir("XDG_DATA_HOME", ".local/share")?
        .join("pr-roundup")
        .join("tags.db"))
}

fn xdg_dir(var: &str, fallback: &str) -> Result<PathBuf> {
    match std::env::var_os(var) {
        Some(dir) if !dir.is_empty() => Ok(PathBuf::from(dir)),
        _ => Ok(home()?.join(fallback)),
    }
}

fn home() -> Result<PathBuf> {
    std::env::home_dir().ok_or_else(|| eyre!("cannot determine the home directory"))
}

struct PathContext<'a> {
    base: &'a Path,
}

impl PathContext<'_> {
    fn expand(&self, raw: &str) -> Result<PathBuf> {
        expand_path(raw, self.base)
    }

    fn expand_all(&self, list: &[String]) -> Result<Vec<PathBuf>> {
        list.iter().map(|p| self.expand(p)).collect()
    }
}

/// Expands a config path: `~` is the home directory, and relative paths
/// resolve against `base` (the config file's directory).
pub fn expand_path(raw: &str, base: &Path) -> Result<PathBuf> {
    expand_path_in(raw, base, std::env::home_dir().as_deref())
}

/// [`expand_path`] with `home` as the home directory, if it's known.
pub fn expand_path_in(raw: &str, base: &Path, home: Option<&Path>) -> Result<PathBuf> {
    let home = || {
        home.map(Path::to_path_buf)
            .ok_or_else(|| eyre!("cannot determine the home directory"))
    };
    let path = match raw.strip_prefix("~/") {
        Some(rest) => home()?.join(rest),
        None if raw == "~" => home()?,
        None => PathBuf::from(raw),
    };
    Ok(if path.is_absolute() {
        path
    } else {
        base.join(path)
    })
}

/// The inverse of [`expand_path`] for writing configs: paths under the home
/// directory are written with `~/`.
#[must_use]
pub fn contract_path(path: &Path) -> String {
    contract_path_in(path, home().ok().as_deref())
}

/// [`contract_path`] with `home` as the home directory, if it's known.
#[must_use]
pub fn contract_path_in(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// What `[runner]` sets for profiles that don't set their own.
struct ProfileDefaults {
    model: Option<String>,
    effort: Effort,
    tools: Vec<String>,
    read_paths: Vec<PathBuf>,
}

impl ProfileDefaults {
    fn new(
        model: Option<String>,
        effort: Option<Effort>,
        tools: Option<Vec<String>>,
        read_paths: &[String],
        paths: &PathContext<'_>,
    ) -> Result<Self> {
        let builtin: Vec<String> = DEFAULT_TOOLS.iter().map(|&t| t.into()).collect();
        Ok(Self {
            model: resolve_model(model, None).wrap_err("in `runner.model`")?,
            effort: effort.unwrap_or_default(),
            tools: resolve_tools(tools, &builtin).wrap_err("in `runner.tools`")?,
            read_paths: paths
                .expand_all(read_paths)
                .wrap_err("in `runner.read_paths`")?,
        })
    }
}

/// `[runner]`, but the defaults profiles take from it.
fn resolve_runner(raw: RawRunner, paths: &PathContext<'_>) -> Result<RunnerSettings> {
    let claude = match raw.claude {
        // A bare name means PATH lookup, not a file next to the config.
        Some(claude) if claude.contains('/') || claude.starts_with('~') => paths.expand(&claude)?,
        Some(claude) => PathBuf::from(claude),
        None => PathBuf::from(DEFAULT_CLAUDE),
    };
    Ok(RunnerSettings {
        claude,
        max_concurrent: raw.max_concurrent.unwrap_or(DEFAULT_MAX_RUNS),
        timeout: raw
            .timeout_secs
            .map_or(DEFAULT_RUN_TIMEOUT, Duration::from_secs),
        manual_reviews: raw.manual_reviews.unwrap_or(DEFAULT_MANUAL_REVIEWS),
        auto_review_authors: AuthorList::new(raw.auto_review_authors)
            .wrap_err("in `runner.auto_review_authors`")?,
        other_authors: raw.other_authors.unwrap_or_default(),
    })
}

/// Refuses 0 where it would stop everything, or never.
fn check_not_zero(raw: &RawConfig) -> Result<()> {
    // Zero would make `serve` poll GitHub in a tight loop.
    for (key, value) in [
        ("reconcile_secs", raw.poll.reconcile_secs),
        ("min_notification_secs", raw.poll.min_notification_secs),
    ] {
        if value == Some(0) {
            bail!("`poll.{key}` must be at least 1");
        }
    }
    if raw.runner.max_concurrent == Some(0) {
        bail!("`runner.max_concurrent` must be at least 1");
    }
    if raw.runner.timeout_secs == Some(0) {
        bail!("`runner.timeout_secs` must be at least 1");
    }
    Ok(())
}

/// Refuses a profile whose agents could read the credentials of a data tool that
/// any profile has.
fn check_exposed(profiles: &[Profile]) -> Result<()> {
    let exposed = data_tools::exposed(profiles, &granted_tools(profiles));
    let credentials = exposed
        .iter()
        .find(|exposed| matches!(exposed.what, What::EnvFile(_)));
    credentials.map_or(Ok(()), |exposed| Err(eyre!("{exposed}")))
}

/// The data tools that any of `profiles` has, each once.
fn granted_tools(profiles: &[Profile]) -> Vec<Arc<DataTool>> {
    let mut granted: Vec<Arc<DataTool>> = Vec::new();
    for tool in profiles.iter().flat_map(|profile| &profile.data_tools) {
        if !granted.iter().any(|had| had.name == tool.name) {
            granted.push(Arc::clone(tool));
        }
    }
    granted
}

fn resolve_profile(
    name: &str,
    raw: RawProfile,
    paths: &PathContext<'_>,
    resolver: &dyn CheckoutResolver,
    defaults: &ProfileDefaults,
    data_tools: &[Arc<DataTool>],
) -> Result<Profile> {
    if raw.repos.is_empty() {
        return Err(eyre!("`repos` is empty"))
            .suggestion("list local checkouts or `{ github = \"org\" }` entries");
    }
    let targets = raw
        .repos
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            resolve_target(entry, paths, resolver).wrap_err_with(|| format!("in `repos[{i}]`"))
        })
        .collect::<Result<_>>()?;
    Ok(Profile {
        name: name.into(),
        instructions: paths.expand_all(&raw.instructions)?,
        procedure: paths.expand_all(&raw.procedure)?,
        skills: paths.expand_all(&raw.skills)?,
        finders: raw.finders,
        model: resolve_model(raw.model, defaults.model.as_deref())?,
        effort: raw.effort.unwrap_or(defaults.effort),
        tools: resolve_tools(raw.tools, &defaults.tools).wrap_err("in `tools`")?,
        read_paths: match &raw.read_paths {
            Some(own) => paths.expand_all(own).wrap_err("in `read_paths`")?,
            None => defaults.read_paths.clone(),
        },
        auto_fix: raw.auto_fix,
        skip_titles: TitleFilter::new(raw.skip_titles).wrap_err("in `skip_titles`")?,
        authors: AuthorFilter::new(raw.authors).wrap_err("in `authors`")?,
        skip_drafts: raw.skip_drafts,
        manual_reviews: raw.manual_reviews,
        auto_review_authors: AuthorList::new(raw.auto_review_authors)
            .wrap_err("in `auto_review_authors`")?,
        other_authors: raw.other_authors,
        reach: raw
            .reach
            .iter()
            .map(|entry| Scope::parse_reach(entry))
            .collect::<Result<_>>()
            .wrap_err("in `reach`")?,
        private_reach_from_public: raw.private_reach_from_public,
        agent_github: raw.agent_github.unwrap_or(true),
        dependency_source: raw.dependency_source.unwrap_or_default(),
        trusted_bases: raw
            .trusted_bases
            .into_iter()
            .map(check_branch)
            .collect::<Result<_>>()
            .wrap_err("in `trusted_bases`")?,
        data_tools: data_tools::granted(&raw.data_tools, data_tools).wrap_err("in `data_tools`")?,
        targets,
    })
}

/// `name`, if a branch can have it: by git's own rules, so a pattern, which
/// would match nothing, isn't taken for one.
fn check_branch(name: String) -> Result<String> {
    if name.contains(['*', '?', '[']) {
        return Err(eyre!(
            "`{name}` is a pattern, which `trusted_bases` doesn't take"
        ))
        .suggestion("name each branch you trust");
    }
    if let Some(short) = name.strip_prefix("refs/heads/") {
        return Err(eyre!("`{name}` isn't a branch's name")).suggestion(format!("use \"{short}\""));
    }
    let part = |part: &str| {
        !(part.is_empty() || part.starts_with('.') || part.strip_suffix(".lock").is_some())
    };
    let odd = |c: char| c.is_whitespace() || c.is_control() || matches!(c, '~' | '^' | ':' | '\\');
    if name.contains(odd)
        || name.contains("..")
        || name.contains("@{")
        || name.starts_with('-')
        || name.ends_with('.')
        || matches!(&*name, "@" | "HEAD")
        || !name.split('/').all(part)
    {
        bail!("`{name}` isn't a branch's name");
    }
    Ok(name)
}

/// `default` when unset, after checking them; see [`check_tools`].
fn resolve_tools(raw: Option<Vec<String>>, default: &[String]) -> Result<Vec<String>> {
    let Some(tools) = raw else {
        return Ok(default.to_vec());
    };
    check_tools(&tools)?;
    Ok(tools)
}

/// `default` when unset. [`AUTO_MODEL`] resolves to `None`, even over a
/// named default.
fn resolve_model(raw: Option<String>, default: Option<&str>) -> Result<Option<String>> {
    let Some(model) = raw else {
        return Ok(default.map(String::from));
    };
    let model = model.trim();
    if model.is_empty() {
        return Err(eyre!("`model` is empty"))
            .suggestion(format!("use \"{AUTO_MODEL}\" for your Claude default"));
    }
    Ok((!is_auto_model(model)).then(|| model.to_owned()))
}

const TARGET_SHAPE: &str = "expected a checkout path, `{ repo = \"<path>\", paths = [...], remote = \"...\" }`, \
     or `{ github = \"org\" | \"owner/name\", paths = [...] }`";

fn resolve_target(
    entry: &toml::Value,
    paths: &PathContext<'_>,
    resolver: &dyn CheckoutResolver,
) -> Result<Target> {
    let table = match entry {
        toml::Value::String(path) => return local_target(path, None, None, paths, resolver),
        toml::Value::Table(table) => table,
        _ => bail!("{TARGET_SHAPE}"),
    };
    let str_field = |key: &str| -> Result<Option<&str>> {
        table.get(key).map_or(Ok(None), |v| {
            v.as_str()
                .map(Some)
                .ok_or_else(|| eyre!("`{key}` must be a string"))
        })
    };
    // An empty list is no filter, as if `paths` were left out: zero globs
    // would match no PR, and the entry would still claim its repo.
    let path_globs = match table.get("paths") {
        None => None,
        Some(toml::Value::Array(items)) if items.is_empty() => None,
        Some(toml::Value::Array(items)) => Some(
            items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(String::from)
                        .ok_or_else(|| eyre!("`paths` must be a list of strings"))
                })
                .collect::<Result<Vec<_>>>()?,
        ),
        Some(_) => bail!("`paths` must be a list of strings"),
    };
    for key in table.keys() {
        if !["repo", "github", "paths", "remote"].contains(&key.as_str()) {
            return Err(eyre!("unknown key `{key}`")).note(TARGET_SHAPE);
        }
    }

    match (str_field("repo")?, str_field("github")?) {
        (Some(path), None) => local_target(path, path_globs, str_field("remote")?, paths, resolver),
        (None, Some(github)) => {
            if table.contains_key("remote") {
                bail!("`remote` only applies to `repo` entries");
            }
            let scope = if github.contains('/') {
                Scope::Repo(RepoName::parse(github)?)
            } else {
                Scope::Org(github.to_ascii_lowercase())
            };
            if matches!(scope, Scope::Org(_)) && path_globs.is_some() {
                return Err(eyre!("`paths` needs a single repository"))
                    .suggestion(format!("use `github = \"{github}/<name>\"`"));
            }
            Ok(Target {
                scope,
                paths: path_globs.map(PathFilter::new).transpose()?,
                checkout: None,
            })
        }
        (Some(_), Some(_)) => bail!("set either `repo` or `github`, not both"),
        (None, None) => bail!("{TARGET_SHAPE}"),
    }
}

fn local_target(
    raw_path: &str,
    path_globs: Option<Vec<String>>,
    remote: Option<&str>,
    paths: &PathContext<'_>,
    resolver: &dyn CheckoutResolver,
) -> Result<Target> {
    let path = paths.expand(raw_path)?;
    let (vcs, repo) = resolver
        .resolve(&path, remote)
        .wrap_err_with(|| format!("resolving checkout {}", path.display()))?;
    Ok(Target {
        scope: Scope::Repo(repo),
        paths: path_globs.map(PathFilter::new).transpose()?,
        checkout: Some(Checkout { path, vcs }),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    github: RawGithub,
    #[serde(default)]
    poll: RawPoll,
    #[serde(default)]
    review_requests: RawReviewRequests,
    #[serde(default)]
    runner: RawRunner,
    #[serde(default)]
    tui: RawTui,
    #[serde(default)]
    dashboard: RawDashboard,
    #[serde(default)]
    local: RawLocal,
    #[serde(default)]
    data_tools: IndexMap<String, RawDataTool>,
    #[serde(default)]
    profile: IndexMap<String, RawProfile>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawGithub {
    api_url: Option<String>,
    git_url: Option<String>,
    #[serde(default)]
    ignore_authors: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawRunner {
    claude: Option<String>,
    max_concurrent: Option<usize>,
    timeout_secs: Option<u64>,
    #[serde(default)]
    read_paths: Vec<String>,
    model: Option<String>,
    effort: Option<Effort>,
    manual_reviews: Option<bool>,
    tools: Option<Vec<String>>,
    #[serde(default)]
    auto_review_authors: Vec<String>,
    other_authors: Option<OtherAuthors>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawTui {
    keys: Option<Keys>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawDashboard {
    confirm_local_actions: Option<bool>,
    slack_emoji: Option<RawSlackEmoji>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawLocal {
    command: Option<toml::Value>,
    #[serde(default)]
    checkouts: IndexMap<String, toml::Value>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawSlackEmoji {
    approved: Option<String>,
    commented: Option<String>,
    drafted: Option<String>,
    in_review: Option<String>,
    left: Option<String>,
    merged: Option<String>,
    closed: Option<String>,
    waiting: Option<String>,
    commented_on: Option<String>,
    needs_rereview: Option<String>,
    changes_requested: Option<String>,
    /// The copy used to say that a PR's checks fail. Taken, whatever it's set
    /// to, so that a config that still has it loads, and ignored.
    #[serde(rename = "ci_failing")]
    _ci_failing: Option<IgnoredAny>,
    /// The copy used to tell your approved PRs that GitHub would merge from the
    /// rest. Taken and ignored, as `ci_failing` is.
    #[serde(rename = "mergeable")]
    _mergeable: Option<IgnoredAny>,
    approved_by_others: Option<String>,
    draft: Option<String>,
    conflicts: Option<String>,
    blocked: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_field_names, reason = "the names are the TOML keys")]
struct RawPoll {
    reconcile_secs: Option<u64>,
    min_notification_secs: Option<u64>,
    min_refresh_secs: Option<u64>,
    quiet_secs: Option<u64>,
    updated_within_days: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawReviewRequests {
    teams: Option<Vec<String>>,
    authors: Option<Vec<String>>,
    #[serde(default)]
    skip_titles: Vec<String>,
    skip_drafts: Option<bool>,
    #[serde(default)]
    preferred_authors: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    #[serde(default)]
    instructions: Vec<String>,
    #[serde(default)]
    procedure: Vec<String>,
    #[serde(default)]
    skills: Vec<String>,
    finders: Option<Vec<String>>,
    model: Option<String>,
    effort: Option<Effort>,
    tools: Option<Vec<String>>,
    /// Unset takes the runner's; an empty list is none.
    read_paths: Option<Vec<String>>,
    #[serde(default)]
    auto_fix: bool,
    #[serde(default)]
    authors: Vec<String>,
    #[serde(default)]
    skip_titles: Vec<String>,
    skip_drafts: Option<bool>,
    manual_reviews: Option<bool>,
    #[serde(default)]
    auto_review_authors: Vec<String>,
    other_authors: Option<OtherAuthors>,
    #[serde(default)]
    reach: Vec<String>,
    #[serde(default)]
    private_reach_from_public: bool,
    agent_github: Option<bool>,
    dependency_source: Option<DependencySource>,
    #[serde(default)]
    trusted_bases: Vec<String>,
    #[serde(default)]
    data_tools: Vec<String>,
    // Entries are converted by hand so errors can say which shape was meant.
    repos: Vec<toml::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skip::Skip;

    /// Maps checkout paths (relative to `/base`) to what they resolve to.
    struct FakeResolver(HashMap<PathBuf, (Vcs, RepoName)>);

    impl FakeResolver {
        fn new(entries: &[(&str, Vcs, &str)]) -> Self {
            Self(
                entries
                    .iter()
                    .map(|(path, vcs, repo)| {
                        (
                            Path::new("/base").join(path),
                            (*vcs, RepoName::parse(repo).unwrap()),
                        )
                    })
                    .collect(),
            )
        }
    }

    impl CheckoutResolver for FakeResolver {
        fn resolve(&self, path: &Path, remote: Option<&str>) -> Result<(Vcs, RepoName)> {
            let (vcs, repo) = self
                .0
                .get(path)
                .cloned()
                .ok_or_else(|| eyre!("no checkout at {}", path.display()))?;
            Ok(match remote {
                Some(owner) => (vcs, RepoName::new(owner, &repo.name)),
                None => (vcs, repo),
            })
        }
    }

    fn parse(text: &str) -> Result<Config> {
        let resolver = FakeResolver::new(&[
            ("sanic-cli", Vcs::Jj, "sanic-hq-dev/sanic-cli"),
            ("services", Vcs::Git, "sanic-hq/services"),
        ]);
        Config::parse(text, Path::new("/base"), &resolver)
    }

    fn matched(config: &Config, repo: &str, files: &[&str]) -> Option<String> {
        config
            .match_pr(&RepoName::parse(repo).unwrap(), files)
            .map(|m| m.profile.name.clone())
    }

    const EXAMPLE: &str = r#"
        [profile.default]
        instructions = ["~/general.md"]
        repos = [{ github = "sanic-hq" }]

        [profile.ring]
        model = "claude-sonnet-5"
        procedure = ["skills/triage"]
        auto_fix = true
        repos = [
          "sanic-cli",
          { repo = "services", paths = ["/documentation/**"] },
        ]
    "#;

    #[test]
    fn parses_the_documented_shapes() {
        let config = parse(EXAMPLE).unwrap();
        assert_eq!(config.github.api_url, DEFAULT_API_URL);
        assert_eq!(config.runner.claude, Path::new("claude"));
        assert_eq!(config.profiles.len(), 2);

        let ring = &config.profiles[1];
        assert!(ring.auto_fix);
        assert_eq!(ring.procedure, [Path::new("/base/skills/triage")]);
        assert_eq!(ring.targets.len(), 2);
        assert_eq!(
            ring.targets[0].checkout,
            Some(Checkout {
                path: "/base/sanic-cli".into(),
                vcs: Vcs::Jj
            })
        );
        assert_eq!(
            ring.targets[1].scope,
            Scope::Repo(RepoName::new("sanic-hq", "services"))
        );
        assert!(config.profiles[0].instructions[0].ends_with("general.md"));
        assert!(config.profiles[0].instructions[0].is_absolute());
    }

    fn command(argv: &[&str]) -> LocalTool {
        LocalTool::Command(argv.iter().map(|&a| a.into()).collect())
    }

    /// The tool of each checkout that's asked, by its path in `/base`.
    fn tools(config: &Config) -> Vec<(String, LocalTool)> {
        let asked = config.local_checkouts().into_iter();
        let path = |c: &LocalCheckout| c.path.strip_prefix("/base").unwrap().display().to_string();
        asked.map(|c| (path(&c), c.tool)).collect()
    }

    #[test]
    fn local_state_is_the_built_ins_unless_a_command_or_a_checkout_says_otherwise() {
        let both = |cli: LocalTool, services: LocalTool| {
            vec![("sanic-cli".into(), cli), ("services".into(), services)]
        };
        let local = |table: &str| parse(&format!("{table}\n{EXAMPLE}")).unwrap();
        assert_eq!(
            tools(&local("")),
            both(LocalTool::Git, LocalTool::Git),
            "no `[local]`"
        );
        let spin = command(&["spin", "--json"]);
        assert_eq!(
            tools(&local("[local]\ncommand = [\"spin\", \"--json\"]")),
            both(spin.clone(), spin.clone())
        );
        assert_eq!(
            tools(&local(
                "[local]\ncommand = [\"spin\", \"--json\"]\n[local.checkouts]\nservices = \"git\""
            )),
            both(spin.clone(), LocalTool::Git)
        );
        assert_eq!(
            tools(&local(
                "[local.checkouts]\n\"/base/sanic-cli\" = [\"spin\", \"--json\"]"
            )),
            both(spin, LocalTool::Git)
        );
        assert_eq!(
            tools(&local("[local.checkouts]\nsanic-cli = \"off\"")),
            [("services".into(), LocalTool::Git)]
        );
        assert_eq!(tools(&local("[local]\ncommand = \"off\"")), []);
    }

    #[test]
    fn a_local_program_given_by_path_never_depends_on_the_checkout() {
        let config = parse(&format!(
            "[local]\ncommand = [\"./spin\", \"./ring\"]\n{EXAMPLE}"
        ));
        let LocalTool::Command(argv) = config.unwrap().local.tool else {
            panic!("not a command");
        };
        assert!(Path::new(&argv[0]).starts_with("/base"), "{argv:?}");
        assert_eq!(argv[1], "./ring");
    }

    #[test]
    fn local_tools_that_are_no_argv_array_are_refused() {
        for bad in [
            "command = \"spin --json\"",
            "command = []",
            "command = [\"\"]",
            "command = [\"spin\", 3]",
            "command = [\"spin\", \"a\\u0000b\"]",
            "command = true",
            "comand = [\"spin\"]",
            "checkouts = { elsewhere = \"off\" }",
            "checkouts = { services = \"on\" }",
            "checkouts = { services = \"off\", \"/base/services\" = \"git\" }",
        ] {
            let err = parse(&format!("[local]\n{bad}\n{EXAMPLE}")).unwrap_err();
            let said = format!("{err:#}");
            assert!(said.contains("local") || said.contains("comand"), "{said}");
        }
    }

    #[test]
    fn a_checkout_several_profiles_name_is_asked_once() {
        let config = parse(
            r#"
            [profile.a]
            repos = ["services", { repo = "services", remote = "me" }]
            [profile.b]
            repos = [{ repo = "services", paths = ["/docs/**"] }]
        "#,
        );
        let asked = config.unwrap().local_checkouts();
        assert_eq!(asked.len(), 1);
        let repos = ["sanic-hq/services", "me/services"].map(|r| RepoName::parse(r).unwrap());
        assert_eq!(asked[0].repos, repos);
    }

    #[test]
    fn a_profile_has_the_data_tools_it_names() {
        let tools = "[data_tools.log]\ndescription = \"d\"\ncommand = [\"t\"]\nskill = \"a/s\"\n\
                     [data_tools.rings]\ndescription = \"d\"\ncommand = [\"t\"]\nskill = \"b/s\"\n";
        let with = |names: &str| {
            parse(&format!(
                "{tools}[profile.a]\ndata_tools = {names}\nrepos = [{{ github = \"o\" }}]\n\
                 [profile.b]\nrepos = [{{ github = \"p\" }}]"
            ))
        };
        let config = with("[\"rings\"]").unwrap();
        assert_eq!(config.data_tools.len(), 2);
        assert_eq!(config.profiles[0].data_tools[0].name, "rings");
        assert!(config.profiles[1].data_tools.is_empty());
        for (names, why) in [
            ("[\"tails\"]", "no data tool `tails`"),
            ("[\"log\", \"log\"]", "twice"),
            ("[\"log\", \"rings\"]", "skills of one name"),
        ] {
            let err = format!("{:#}", with(names).unwrap_err());
            assert!(err.contains(why), "{err}");
        }
    }

    #[test]
    fn agents_never_get_a_directory_with_a_data_tools_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        std::fs::create_dir_all(base.join("ops/log")).unwrap();
        std::fs::write(base.join("ops/log/vars"), "").unwrap();
        std::os::unix::fs::symlink("ops", base.join("linked")).unwrap();
        std::fs::create_dir(base.join("skills")).unwrap();
        std::os::unix::fs::symlink("../ops/log", base.join("skills/log")).unwrap();
        // Profile `b` has the tool, and `a` the directory.
        let with = |a: &str, tool: &str, b: &str| {
            let text = format!(
                "{a}\nrepos = [{{ github = \"o\" }}]\n\
                 [profile.b]\ndata_tools = {b}\nread_paths = []\nrepos = [{{ github = \"p\" }}]\n\
                 [data_tools.log]\ndescription = \"d\"\ncommand = [\"t\"]\n{tool}"
            );
            Config::parse(&text, base, &FakeResolver::new(&[]))
        };
        let vars = "dir = \"ops/log\"\nenv_file = \"vars\"";
        for a in [
            "[profile.a]\nskills = [\"ops\"]",
            "[profile.a]\nskills = [\"linked/log\"]",
            "[profile.a]\nskills = [\"skills\"]",
            "[profile.a]\nprocedure = [\"ops/log\"]",
            "[profile.a]\nread_paths = [\"linked\"]",
            "[runner]\nread_paths = [\"ops\"]\n[profile.a]",
        ] {
            let err = format!("{:#}", with(a, vars, "[\"log\"]").unwrap_err());
            assert!(
                err.contains("`env_file`") && err.contains("`skill`"),
                "{err}"
            );
            // No agent's command has it then.
            with(a, vars, "[]").unwrap();
        }
        let a = "[profile.a]\nskills = [\"ops\"]";
        let elsewhere = "dir = \"ops/log\"\nenv_file = \"../../vars\"";
        let config = with(a, elsewhere, "[\"log\"]").unwrap();
        let whats = |config: &Config| -> Vec<_> {
            let exposed = config.exposed().into_iter();
            exposed.map(|exposed| exposed.what).collect()
        };
        let real = base.canonicalize().unwrap().join("ops/log");
        assert_eq!(whats(&config), [What::Dir(real.clone())]);
        // One that nothing names, in what teaches the tool.
        std::fs::write(base.join("ops/log/.env.old"), "").unwrap();
        let config = with(a, "dir = \".\"\nskill = \"ops/log\"", "[\"log\"]").unwrap();
        assert_eq!(whats(&config), [What::Variables(real.join(".env.old"))]);
        let config = with("[profile.a]", elsewhere, "[\"log\"]").unwrap();
        assert_eq!(whats(&config), []);
    }

    #[test]
    fn match_repo_ignores_paths_for_a_pr_without_files() {
        let config = parse(EXAMPLE).unwrap();
        let repo = |name: &str| RepoName::parse(name).unwrap();
        let name = |repo: &str| {
            config
                .match_repo(&RepoName::parse(repo).unwrap())
                .map(|m| m.profile.name.clone())
        };
        // `ring` claims services with a path glob: no files match it, but
        // the repo does, and the org's `default` doesn't apply to it.
        assert_eq!(matched(&config, "sanic-hq/services", &[]), None);
        assert_eq!(name("sanic-hq/services").as_deref(), Some("ring"));
        assert_eq!(name("sanic-hq/other").as_deref(), Some("default"));
        assert_eq!(name("elsewhere/other"), None);
        // With files, `match_pr` is as strict as ever.
        assert_eq!(
            config
                .match_pr(&repo("sanic-hq/services"), &["src/a.rs"])
                .map(|m| m.profile.name.clone()),
            None
        );
    }

    #[test]
    fn github_ignore_authors_is_a_list_empty_unless_set() {
        assert!(parse(EXAMPLE).unwrap().github.ignore_authors.is_empty());
        let set = format!("[github]\nignore_authors = [\"deploy-robot\"]\n{EXAMPLE}");
        assert_eq!(parse(&set).unwrap().github.ignore_authors, ["deploy-robot"]);
        let bad = format!("[github]\nignore_authors = \"deploy-robot\"\n{EXAMPLE}");
        let err = format!("{:#}", parse(&bad).unwrap_err());
        assert!(err.contains("ignore_authors"), "{err}");
    }

    #[test]
    fn manual_reviews_are_on_unless_turned_off() {
        assert!(parse(EXAMPLE).unwrap().runner.manual_reviews);
        let off = format!("[runner]\nmanual_reviews = false\n{EXAMPLE}");
        assert!(!parse(&off).unwrap().runner.manual_reviews);
        // Only a bool: anything else is an error, not "unset".
        let no = format!("[runner]\nmanual_reviews = \"no\"\n{EXAMPLE}");
        let err = format!("{:#}", parse(&no).unwrap_err());
        assert!(err.contains("manual_reviews"), "{err}");
        // Said on one line, with the line it quotes but not its carets.
        let why = Unloadable(parse(&no).unwrap_err()).to_string();
        assert!(
            why.ends_with(
                "TOML parse error at line 2, column 18: 2 | manual_reviews = \"no\": \
                 invalid type: string \"no\", expected a boolean"
            ),
            "{why}"
        );
    }

    #[test]
    fn a_profiles_manual_reviews_override_the_runners_either_way() {
        let text = |runner: bool| {
            format!(
                r#"
                [runner]
                manual_reviews = {runner}
                [profile.on]
                manual_reviews = true
                repos = [{{ github = "a" }}]
                [profile.off]
                manual_reviews = false
                repos = [{{ github = "b" }}]
                [profile.unset]
                repos = [{{ github = "c" }}]
                "#
            )
        };
        for runner in [false, true] {
            let config = parse(&text(runner)).unwrap();
            let manual = config.manual_reviews();
            assert_eq!(
                manual.overrides,
                [("on".to_owned(), true), ("off".to_owned(), false)]
            );
            assert!(manual.holds_profile("on"));
            assert!(!manual.holds_profile("off"));
            assert_eq!(manual.holds_profile("unset"), runner);
        }
        let no = "[profile.p]\nmanual_reviews = \"no\"\nrepos = [{ github = \"a\" }]\n";
        let err = format!("{:#}", parse(no).unwrap_err());
        assert!(
            err.contains("invalid type: string \"no\", expected a boolean"),
            "{err}"
        );
    }

    #[test]
    fn profile_override_list_only() {
        let text = |runner: &str| {
            format!(
                r#"
                [runner]
                other_authors = "{runner}"
                [profile.list]
                other_authors = "list"
                repos = [{{ github = "a" }}]
                [profile.hold]
                other_authors = "hold"
                repos = [{{ github = "b" }}]
                [profile.unset]
                repos = [{{ github = "c" }}]
                [profile.off]
                manual_reviews = false
                other_authors = "list"
                repos = [{{ github = "d" }}]
                "#
            )
        };
        for runner in ["hold", "list"] {
            let manual = parse(&text(runner)).unwrap().manual_reviews();
            assert_eq!(
                manual.other_overrides,
                [
                    ("list".to_owned(), OtherAuthors::List),
                    ("hold".to_owned(), OtherAuthors::Hold),
                    ("off".to_owned(), OtherAuthors::List)
                ]
            );
            assert!(manual.lists("list", "carol"));
            assert!(!manual.lists("hold", "carol"));
            // Unset, and a profile the config doesn't have, follow the runner.
            assert_eq!(manual.lists("unset", "carol"), runner == "list");
            assert_eq!(manual.lists("gone", "carol"), runner == "list");
            // Nothing holds a profile with manual reviews off, so its own
            // `list` has nothing to refine.
            assert!(!manual.lists("off", "carol"));
        }
        // Unset everywhere, other authors' reviews are held.
        let manual = parse(EXAMPLE).unwrap().manual_reviews();
        assert_eq!(manual.other_authors, OtherAuthors::Hold);
        assert!(!manual.lists("default", "carol"));

        for bad in [
            "[runner]\nother_authors = \"queue\"\n",
            "[runner]\nother_authors = true\n",
        ] {
            let err = format!("{:#}", parse(&format!("{bad}{EXAMPLE}")).unwrap_err());
            assert!(err.contains("other_authors"), "{err}");
        }
        let no = "[profile.p]\nother_authors = \"no\"\nrepos = [{ github = \"a\" }]\n";
        let err = format!("{:#}", parse(no).unwrap_err());
        assert!(err.contains("other_authors"), "{err}");
    }

    #[test]
    fn auto_review_authors_add_a_profiles_own_to_the_runners() {
        let text = r#"
            [runner]
            auto_review_authors = ["alice", "org/sanic-backend-dev"]
            [profile.backend]
            auto_review_authors = ["bob"]
            repos = [{ github = "a" }]
            [profile.other]
            repos = [{ github = "b" }]
        "#;
        let manual = parse(text).unwrap().manual_reviews();
        assert!(!manual.holds("backend", "bob"));
        assert!(manual.holds("other", "bob"));
        assert!(!manual.holds("other", "alice"));
        assert_eq!(manual.teams(), [TeamRef::new("org", "sanic-backend-dev")]);

        let bad = "[runner]\nauto_review_authors = [\"*\"]\n";
        let err = format!("{:#}", parse(&format!("{bad}{EXAMPLE}")).unwrap_err());
        assert!(err.contains("runner.auto_review_authors"), "{err}");
        assert!(err.contains("patterns aren't allowed"), "{err}");
    }

    #[test]
    fn preferred_authors_are_logins_and_teams_and_only_global() {
        let none = parse(EXAMPLE).unwrap().preferred_authors();
        assert_eq!(none, PreferredAuthors::default());
        let with = |value: &str| {
            parse(&format!(
                "[review_requests]\npreferred_authors = {value}\n\
                 [profile.p]\nrepos = [{{ github = \"a\" }}]\n"
            ))
        };
        let config = with(r#"["Alice", "org/backend"]"#).unwrap();
        assert!(config.preferred_authors().contains("alice"));
        assert_eq!(
            config.preferred_authors().list.teams,
            [TeamRef::new("org", "backend")]
        );
        // It changes nothing that decides what's reviewed.
        assert_eq!(
            config.manual_reviews(),
            with("[]").unwrap().manual_reviews()
        );

        let err = format!("{:#}", with(r#"["sanic-*"]"#).unwrap_err());
        assert!(err.contains("review_requests.preferred_authors"), "{err}");
        assert!(err.contains("patterns aren't allowed"), "{err}");
        let own = "[profile.p]\npreferred_authors = [\"bob\"]\nrepos = [{ github = \"a\" }]\n";
        let err = format!("{:#}", parse(own).unwrap_err());
        assert!(err.contains("unknown field `preferred_authors`"), "{err}");
    }

    #[test]
    fn tui_keys_are_emacs_or_vi_or_left_to_guess() {
        assert_eq!(parse(EXAMPLE).unwrap().tui.keys, None);
        let vi = format!("[tui]\nkeys = \"vi\"\n{EXAMPLE}");
        assert_eq!(parse(&vi).unwrap().tui.keys, Some(Keys::Vi));
        let vim = format!("[tui]\nkeys = \"vim\"\n{EXAMPLE}");
        let err = format!("{:#}", parse(&vim).unwrap_err());
        assert!(err.contains("expected `emacs` or `vi`"), "{err}");
    }

    #[test]
    fn dashboard_confirm_local_actions_defaults_on() {
        assert!(parse(EXAMPLE).unwrap().dashboard.confirm_local_actions);
        let off = format!("[dashboard]\nconfirm_local_actions = false\n{EXAMPLE}");
        assert!(!parse(&off).unwrap().dashboard.confirm_local_actions);
        let unknown = format!("[dashboard]\nconfirm = false\n{EXAMPLE}");
        let err = format!("{:#}", parse(&unknown).unwrap_err());
        assert!(err.contains("unknown field `confirm`"), "{err}");
        let text = format!("[dashboard]\nconfirm_local_actions = \"no\"\n{EXAMPLE}");
        let err = format!("{:#}", parse(&text).unwrap_err());
        assert!(err.contains("invalid type"), "{err}");
    }

    #[test]
    fn dashboard_slack_emoji_defaults_and_overrides_one_key() {
        let config = parse(EXAMPLE).unwrap();
        assert_eq!(config.dashboard.slack_emoji, SlackEmoji::default());
        assert_eq!(config.dashboard.slack_emoji.approved, ":white_check_mark:");
        assert_eq!(config.dashboard.slack_emoji.in_review, ":eyes:");
        assert_eq!(config.dashboard.slack_emoji.merged, ":merged:");

        let text = format!("[dashboard.slack_emoji]\nmerged = \":tada:\"\n{EXAMPLE}");
        let emoji = parse(&text).unwrap().dashboard.slack_emoji;
        assert_eq!(emoji.merged, ":tada:");
        assert_eq!(
            SlackEmoji {
                merged: ":merged:".into(),
                ..emoji
            },
            SlackEmoji::default()
        );
    }

    #[test]
    fn dashboard_slack_emoji_has_keys_for_your_prs_review_states() {
        let defaults = SlackEmoji::default();
        assert_eq!(
            (
                defaults.commented_on.as_str(),
                defaults.needs_rereview.as_str()
            ),
            (":speech_balloon:", ":large_blue_circle:")
        );
        let text = format!(
            "[dashboard.slack_emoji]\nwaiting = \":ring:\"\nchanges_requested = \":x:\"\n\
             draft = \":pencil2:\"\ncommented_on = \":mega:\"\n\
             needs_rereview = \":repeat:\"\n{EXAMPLE}"
        );
        let emoji = parse(&text).unwrap().dashboard.slack_emoji;
        assert_eq!(
            (
                emoji.waiting.as_str(),
                emoji.changes_requested.as_str(),
                emoji.draft.as_str(),
                emoji.commented_on.as_str(),
                emoji.needs_rereview.as_str(),
            ),
            (":ring:", ":x:", ":pencil2:", ":mega:", ":repeat:")
        );
        // Your PR's own key, apart from your stance on others'.
        assert_eq!(emoji.commented, defaults.commented);
        let bad = format!("[dashboard.slack_emoji]\nwaiting = \"<!here>\"\n{EXAMPLE}");
        let err = format!("{:#}", parse(&bad).unwrap_err());
        assert!(
            err.contains("`dashboard.slack_emoji.waiting` must be a Slack shortcode"),
            "{err}"
        );
    }

    #[test]
    fn dashboard_slack_emoji_has_keys_for_each_status_and_modifier() {
        type Read = fn(&SlackEmoji) -> &String;
        let keys: [(&str, Read); 3] = [
            ("conflicts", |e| &e.conflicts),
            ("blocked", |e| &e.blocked),
            ("approved_by_others", |e| &e.approved_by_others),
        ];
        let defaults = SlackEmoji::default();
        for (key, read) in keys {
            assert!(is_shortcode(read(&defaults)), "{key}");
            let text = format!("[dashboard.slack_emoji]\n{key} = \":ring:\"\n{EXAMPLE}");
            let emoji = parse(&text).unwrap().dashboard.slack_emoji;
            assert_eq!(read(&emoji), ":ring:", "{key}");
        }
        // Each stands beside or in place of the rest, so no two are alike.
        let new = keys.map(|(_, read)| read(&defaults).as_str());
        let others = [
            &defaults.approved,
            &defaults.commented,
            &defaults.drafted,
            &defaults.in_review,
            &defaults.left,
            &defaults.merged,
            &defaults.closed,
            &defaults.waiting,
            &defaults.commented_on,
            &defaults.needs_rereview,
            &defaults.changes_requested,
            &defaults.draft,
        ];
        for (n, emoji) in new.iter().enumerate() {
            assert!(!others.iter().any(|o| o == emoji), "{emoji}");
            assert!(!new[n + 1..].contains(emoji), "{emoji}");
        }
    }

    /// The copy no longer says that checks fail, or that GitHub would merge.
    #[test]
    fn dashboard_slack_emoji_takes_the_old_keys_and_ignores_them() {
        for key in ["ci_failing", "mergeable"] {
            for value in ["\":x:\"", "\"red\"", "1"] {
                let text = format!(
                    "[dashboard.slack_emoji]\n{key} = {value}\nmerged = \":tada:\"\n{EXAMPLE}"
                );
                let expected = SlackEmoji {
                    merged: ":tada:".into(),
                    ..SlackEmoji::default()
                };
                let emoji = parse(&text).unwrap().dashboard.slack_emoji;
                assert_eq!(emoji, expected, "{key} = {value}");
            }
        }
    }

    #[test]
    fn dashboard_slack_emoji_refuses_unknown_keys_and_non_shortcodes() {
        let unknown = format!("[dashboard.slack_emoji]\nmerge = \":x:\"\n{EXAMPLE}");
        let err = format!("{:#}", parse(&unknown).unwrap_err());
        assert!(err.contains("unknown field `merge`"), "{err}");

        for bad in ["merged", ":Merged:", "::", ":a b:", ":x:y:", "", ":x:\n"] {
            let text = format!(
                "[dashboard.slack_emoji]\nclosed = {}\n{EXAMPLE}",
                toml_string(bad)
            );
            let err = format!("{:#}", parse(&text).unwrap_err());
            assert!(
                err.contains("`dashboard.slack_emoji.closed` must be a Slack shortcode"),
                "{bad:?}: {err}"
            );
        }

        for bad in [
            "x",
            "7",
            "#",
            "👀 ",
            "👀👀",
            "👀x",
            "👀\u{202e}",
            "\u{202e}",
            "\u{fe0f}",
            "\u{200d}",
            "👀\u{200d}",
            "👀\u{200d}x",
            "👀\u{200d}👀\u{200d}👀\u{200d}👀\u{200d}👀",
            "🇯",
            "<!here>",
            "@here",
            "é",
        ] {
            let text = format!("[dashboard.slack_emoji]\nclosed = \"{bad}\"\n{EXAMPLE}");
            assert!(parse(&text).is_err(), "{bad:?}");
        }

        for good in [
            ":+1:",
            ":white-check_mark2:",
            ":a:",
            "👀",
            "✅",
            "⚠️",
            "👍🏽",
            "🇯🇵",
            "1️⃣",
            "👩‍🚀",
            "👩🏽‍❤️‍💋‍👨🏽",
            "🏳️‍🌈",
            "⚠",
        ] {
            let text = format!("[dashboard.slack_emoji]\ndrafted = \"{good}\"\n{EXAMPLE}");
            assert_eq!(parse(&text).unwrap().dashboard.slack_emoji.drafted, good);
        }
    }

    fn toml_string(text: &str) -> String {
        format!("{text:?}")
    }

    #[test]
    fn most_specific_entry_wins() {
        let config = parse(EXAMPLE).unwrap();
        assert_eq!(
            matched(&config, "sanic-hq/services", &["documentation/src/a.rs"]).as_deref(),
            Some("ring")
        );
        // The repo entry claims the repo, so outside the tree nothing
        // matches, not even the org entry.
        assert_eq!(matched(&config, "sanic-hq/services", &["other/a.rs"]), None);
        // Other repos in the org still fall back to it.
        assert_eq!(
            matched(&config, "sanic-hq/other", &["a"]).as_deref(),
            Some("default")
        );
        assert_eq!(matched(&config, "sanic-hq-dev/other", &["a"]), None);
    }

    #[test]
    fn unscoped_repo_entry_still_matches_outside_another_entrys_paths() {
        let config = parse(
            r#"
            [profile.narrow]
            repos = [{ github = "org/repo", paths = ["a/**"] }]
            [profile.whole]
            repos = [{ github = "org/repo" }]
            [profile.org]
            repos = [{ github = "org" }]
            "#,
        )
        .unwrap();
        assert_eq!(
            matched(&config, "org/repo", &["a/x"]).as_deref(),
            Some("narrow")
        );
        assert_eq!(
            matched(&config, "org/repo", &["b/x"]).as_deref(),
            Some("whole")
        );
    }

    #[test]
    fn an_empty_paths_list_is_the_same_as_none() {
        let empty_first = parse(
            r#"
            [profile.empty]
            repos = [{ github = "org/repo", paths = [] }, { repo = "services", paths = [] }]
            [profile.whole]
            repos = [{ github = "org/repo" }, "services"]
            [profile.org]
            repos = [{ github = "org" }, { github = "sanic-hq", paths = [] }]
            "#,
        )
        .unwrap();
        for target in empty_first.targets().map(|(_, t)| t) {
            assert!(target.paths.is_none(), "{:?}", target.scope);
        }
        for repo in ["org/repo", "sanic-hq/services"] {
            // Any file matches, and it ties with the unscoped entry rather
            // than outranking it, so the first profile wins.
            assert_eq!(
                matched(&empty_first, repo, &["any/file"]).as_deref(),
                Some("empty"),
                "{repo}"
            );
            assert!(!empty_first.needs_files(&RepoName::parse(repo).unwrap()));
        }

        let whole_first = parse(
            r#"
            [profile.whole]
            repos = [{ github = "org/repo" }, "services"]
            [profile.empty]
            repos = [{ github = "org/repo", paths = [] }, { repo = "services", paths = [] }]
            "#,
        )
        .unwrap();
        for repo in ["org/repo", "sanic-hq/services"] {
            assert_eq!(
                matched(&whole_first, repo, &["any/file"]).as_deref(),
                Some("whole"),
                "{repo}"
            );
        }
    }

    #[test]
    fn skip_settings_are_global_plus_per_profile() {
        let config = parse(
            r#"
            [review_requests]
            skip_titles = ["build(deps)*"]
            [profile.a]
            skip_titles = ["wip*"]
            repos = [{ github = "org" }]
            [profile.b]
            repos = [{ github = "other" }]
            "#,
        )
        .unwrap();
        let rules = config.skip_rules();
        assert!(rules.check("a", "WIP: x", false).is_some());
        assert!(rules.check("b", "WIP: x", false).is_none());
        assert!(rules.check("b", "build(deps): x", false).is_some());
        let example = parse(EXAMPLE).unwrap().skip_rules();
        assert!(example.check("default", "wip", false).is_none());
        // Drafts are skipped by default.
        assert_eq!(example.check("default", "x", true), Some(Skip::Draft));

        let config = parse(
            r#"
            [review_requests]
            skip_drafts = false
            [profile.a]
            skip_drafts = true
            repos = [{ github = "org" }]
            [profile.b]
            repos = [{ github = "other" }]
            "#,
        )
        .unwrap();
        let rules = config.skip_rules();
        assert_eq!(rules.check("a", "x", true), Some(Skip::Draft));
        assert_eq!(rules.check("b", "x", true), None);

        let err = parse("[profile.a]\nskip_titles = [\"[\"]\nrepos = [{ github = \"org\" }]\n")
            .unwrap_err();
        assert!(format!("{err:#}").contains("in profile `a`"), "{err:#}");
    }

    #[test]
    fn authors_are_global_then_per_profile_and_default_to_everyone() {
        let everyone = parse(EXAMPLE).unwrap().skip_rules();
        assert!(!everyone.unlisted("default", "dependabot"));

        let config = parse(
            r#"
            [review_requests]
            authors = ["*", "!dependabot", "!bot-*"]
            [profile.a]
            authors = ["!renovate", "bot-ok"]
            repos = [{ github = "org" }]
            [profile.b]
            repos = [{ github = "other" }]
            "#,
        )
        .unwrap();
        let rules = config.skip_rules();
        assert!(rules.unlisted("b", "Dependabot"));
        assert!(rules.unlisted("b", "bot-ok"));
        assert!(!rules.unlisted("b", "renovate"));
        assert!(rules.unlisted("a", "renovate"));
        assert!(!rules.unlisted("a", "bot-ok"));
        assert!(rules.unlisted("a", "dependabot"));

        let repos = "repos = [{ github = \"org\" }]";
        for (text, context) in [
            (
                format!("[review_requests]\nauthors = [\"app/x\"]\n[profile.a]\n{repos}\n"),
                "in `review_requests.authors`",
            ),
            (
                format!("[review_requests]\nauthors = [\"!x[bot]\"]\n[profile.a]\n{repos}\n"),
                "without `[bot]`",
            ),
            (
                format!("[profile.a]\nauthors = [\"[\"]\n{repos}\n"),
                "in profile `a`",
            ),
        ] {
            let err = format!("{:#}", parse(&text).unwrap_err());
            assert!(err.contains(context), "{text}: {err}");
        }
    }

    #[test]
    fn the_recency_window_defaults_to_two_weeks_and_zero_lifts_it() {
        assert_eq!(parse(EXAMPLE).unwrap().poll.updated_within_days, Some(14));
        let with = |days: u32| {
            parse(&format!(
                "[poll]\nupdated_within_days = {days}\n[profile.a]\nrepos = [{{ github = \"org\" }}]\n"
            ))
            .unwrap()
            .poll
            .updated_within_days
        };
        assert_eq!(with(3), Some(3));
        assert_eq!(with(0), None);
    }

    #[test]
    fn pages_refresh_a_pr_at_most_once_a_minute_unless_set() {
        let interval = |text: &str| parse(text).unwrap().poll.min_refresh_interval;
        assert_eq!(interval(EXAMPLE), Duration::from_mins(1));
        let set = "[poll]\nmin_refresh_secs = 0\n[profile.a]\nrepos = [{ github = \"org\" }]\n";
        assert_eq!(interval(set), Duration::ZERO);
    }

    #[test]
    fn team_filter_defaults_to_all_teams() {
        let config = parse(EXAMPLE).unwrap();
        let teams = &config.review_requests.teams;
        assert!(teams.allows(&TeamRef::new("sanic-hq-dev", "sanic-speedsters")));
    }

    #[test]
    fn team_filter_last_match_wins_and_qualified_globs_match_org() {
        let filter = TeamFilter::new(vec![
            "*".into(),
            "!*-*ers".into(),
            "sanic-hq/ring-keepers".into(),
        ])
        .unwrap();
        assert!(filter.allows(&TeamRef::new("Sanic-HQ", "sanic-maintainer")));
        assert!(!filter.allows(&TeamRef::new("sanic-hq-dev", "sanic-speedsters")));
        assert!(filter.allows(&TeamRef::new("sanic-hq", "ring-keepers")));
        assert!(!filter.allows(&TeamRef::new("sanic-hq-dev", "ring-keepers")));
    }

    #[test]
    fn a_team_filter_that_only_excludes_allows_the_rest() {
        let filter = |patterns: &[&str]| {
            let patterns = patterns.iter().map(|&p| p.into()).collect();
            TeamFilter::new(patterns).unwrap()
        };
        let (speedsters, keepers) = (
            TeamRef::new("sanic-hq", "sanic-speedsters"),
            TeamRef::new("sanic-hq", "ring-keepers"),
        );
        for only in ["!sanic-speedsters", "!Sanic-HQ/sanic-*"] {
            let f = filter(&[only]);
            assert!(!f.allows(&speedsters), "{only}");
            assert!(f.allows(&keepers), "{only}");
            // Shown and saved as written.
            assert_eq!(f.patterns, [only]);
        }
        // One that lets a team in, wherever it is, and only those match.
        for mixed in [["ring-*", "!sanic-*"], ["!sanic-*", "ring-*"]] {
            let f = filter(&mixed);
            assert!(f.allows(&keepers), "{mixed:?}");
            assert!(!f.allows(&TeamRef::new("sanic-hq", "docs")), "{mixed:?}");
        }
        // Order still decides between those that match.
        assert!(filter(&["!sanic-*", "*"]).allows(&speedsters));
    }

    #[test]
    fn global_authors_that_only_exclude_hold_under_a_profiles() {
        let text = r#"
            [review_requests]
            authors = ["!dependabot"]
            [profile.a]
            authors = ["!renovate"]
            repos = [{ github = "org" }]
            [profile.b]
            repos = [{ github = "other" }]
        "#;
        let rules = parse(text).unwrap().skip_rules();
        for (profile, author, unlisted) in [
            ("a", "alice", false),
            ("a", "dependabot", true),
            ("a", "renovate", true),
            ("b", "dependabot", true),
            ("b", "renovate", false),
        ] {
            assert_eq!(
                rules.unlisted(profile, author),
                unlisted,
                "{profile} {author}"
            );
        }
    }

    #[test]
    fn an_empty_global_list_is_the_default_and_an_excluded_star_lets_nothing_in() {
        let lets_in = |list: &str| {
            let config = parse(&format!(
                "[review_requests]\n{list}\n[profile.p]\nrepos = [{{ github = \"org\" }}]\n"
            ))
            .unwrap();
            let team = config.review_requests.teams.allows(&TeamRef::new("o", "t"));
            (team, !config.skip_rules().unlisted("p", "alice"))
        };
        for list in ["", "teams = []", "teams = [\"*\"]"] {
            assert_eq!(lets_in(list), (true, true), "{list}");
        }
        for list in ["authors = []", "authors = [\"*\"]"] {
            assert_eq!(lets_in(list), (true, true), "{list}");
        }
        assert_eq!(lets_in("teams = [\"!*\"]"), (false, true));
        assert_eq!(lets_in("authors = [\"!*\"]"), (true, false));
    }

    #[test]
    fn a_profiles_empty_authors_defer_and_an_excluded_star_lets_nobody_in() {
        let unlisted = |own: &str, author: &str| {
            let text = format!(
                "[review_requests]\nauthors = [\"!dependabot\"]\n\
                 [profile.a]\n{own}\nrepos = [{{ github = \"org\" }}]\n\
                 [profile.b]\nrepos = [{{ github = \"other\" }}]\n"
            );
            let rules = parse(&text).unwrap().skip_rules();
            // Whatever it says, it's for its own PRs.
            assert!(!rules.unlisted("b", "alice"), "{own}");
            rules.unlisted("a", author)
        };
        for own in ["", "authors = []"] {
            assert!(!unlisted(own, "alice"), "{own}");
            assert!(unlisted(own, "dependabot"), "{own}");
        }
        assert!(unlisted("authors = [\"!*\"]", "alice"));
    }

    #[test]
    fn trusted_bases_are_exact_branch_names() {
        let trusted = |names: &str| {
            let text = format!("[profile.p]\nrepos = [{{ github = \"org\" }}]\n{names}\n");
            parse(&text).map(|mut config| config.profiles.remove(0).trusted_bases)
        };
        assert!(trusted("").unwrap().is_empty());
        let named = trusted("trusted_bases = [\"develop\", \"release/1.x\"]").unwrap();
        assert_eq!(named, ["develop", "release/1.x"]);
        for bad in [
            "",
            " ",
            "release/*",
            "rel?",
            "[ab]",
            "a b",
            "/develop",
            "develop/",
            "a//b",
            "a..b",
            "-develop",
            "refs/heads/develop",
            "HEAD",
            "@",
            "a@{1}",
            "a.lock",
            ".a",
            "a:b",
            "a.",
        ] {
            let err = trusted(&format!("trusted_bases = [{bad:?}]")).unwrap_err();
            let err = format!("{err:?}");
            assert!(err.contains("trusted_bases"), "{bad}: {err}");
        }
    }

    #[test]
    fn packages_are_for_public_prs_unless_a_profile_says_otherwise() {
        let set = |line: &str| {
            let text = format!("[profile.p]\n{line}\nrepos = [{{ github = \"org\" }}]\n");
            let config = Config::parse(&text, Path::new("/base"), &FakeResolver::new(&[]))?;
            Ok::<_, color_eyre::Report>(config.profiles[0].dependency_source)
        };
        let public = Some(Visibility::Public);
        for (line, covered) in [
            ("", [true, false, false]),
            ("dependency_source = \"public\"", [true, false, false]),
            ("dependency_source = \"always\"", [true; 3]),
            ("dependency_source = \"never\"", [false; 3]),
        ] {
            let set = set(line).unwrap();
            let asked = [public, Some(Visibility::Private), None];
            assert_eq!(asked.map(|seen| set.covers(seen)), covered, "{line}");
        }
        for name in DependencySource::NAMES {
            assert!(set(&format!("dependency_source = {name:?}")).is_ok());
        }
        assert!(set("dependency_source = true").is_err());
        assert!(set("dependency_source = \"private\"").is_err());
    }

    #[test]
    fn a_public_prs_reach_is_public_repositories_and_its_own() {
        let config = Config::parse(
            "[profile.p]\nrepos = [{ github = \"org\" }]\n\
             [profile.lifted]\nprivate_reach_from_public = true\nagent_github = false\n\
             repos = [{ github = \"elsewhere\" }]\n",
            Path::new("/base"),
            &FakeResolver::new(&[]),
        )
        .unwrap();
        assert!(!config.profiles[0].private_reach_from_public);
        assert!(config.profiles[1].private_reach_from_public);
        assert!(config.profiles[0].agent_github && !config.profiles[1].agent_github);
        let repo = |name| RepoName::new("org", name);
        let covered = |own: Option<Visibility>| {
            let mut known = HashMap::from([
                (repo("open"), Visibility::Public),
                (repo("closed"), Visibility::Private),
                (RepoName::new("chaos", "open"), Visibility::Public),
            ]);
            known.extend(own.map(|own| (repo("own"), own)));
            let reach = config.profiles[0]
                .whole_reach()
                .for_a_pr_in(&repo("own"), &known);
            // Being public doesn't put one in reach.
            assert!(!reach.covers(&RepoName::new("chaos", "open")));
            ["own", "open", "closed", "unknown"].map(|name| reach.covers(&repo(name)))
        };
        assert_eq!(covered(Some(Visibility::Private)), [true; 4]);
        let narrow = [true, true, false, false];
        assert_eq!(covered(Some(Visibility::Public)), narrow);
        assert_eq!(covered(None), narrow);
    }

    #[test]
    fn reference_repos_are_those_the_profile_names_itself() {
        let config = parse(
            r#"
            [runner]
            read_paths = ["extra"]
            [profile.a]
            repos = ["sanic-cli", { github = "org" }, { github = "Chaos/Emeralds" }]
            reach = ["chaos/rings"]
            [profile.b]
            read_paths = ["notes"]
            repos = [{ repo = "services", paths = ["x/**"] }, { repo = "services", paths = ["y/**"] }]
            [profile.c]
            read_paths = []
            repos = [{ github = "other" }]
            "#,
        )
        .unwrap();
        let given = |name: &str| {
            let profile = config.profiles.iter().find(|p| p.name == name).unwrap();
            let repos: Vec<String> = profile
                .reference_repos()
                .iter()
                .map(ToString::to_string)
                .collect();
            (repos, profile.read_paths.clone())
        };
        // Neither an org's nor one only `reach` names; `read_paths` unset
        // is the runner's.
        let (repos, paths) = given("a");
        assert_eq!(repos.len(), 2, "{repos:?}");
        assert!(repos[0].ends_with("/sanic-cli"), "{repos:?}");
        assert_eq!(repos[1], "chaos/emeralds");
        assert_eq!(paths, [PathBuf::from("/base/extra")]);
        // Set, they replace the runner's; a repo named twice is one.
        let (repos, paths) = given("b");
        assert_eq!(repos.len(), 1, "{repos:?}");
        assert_eq!(paths, [PathBuf::from("/base/notes")]);
        assert_eq!(given("c"), (vec![], vec![]));
    }

    #[test]
    fn runner_model_is_the_default_and_profiles_override_it() {
        let config = parse(
            r#"
            [runner]
            model = "claude-sonnet-5"
            [profile.own]
            model = "claude-opus-5-5"
            repos = [{ github = "a/b" }]
            [profile.inherits]
            repos = [{ github = "c/d" }]
            "#,
        )
        .unwrap();
        assert_eq!(config.profiles[0].model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(config.profiles[1].model.as_deref(), Some("claude-sonnet-5"));
        let unset = parse("[profile.p]\nrepos = [{ github = \"a/b\" }]").unwrap();
        assert_eq!(
            unset.profiles[0].model, None,
            "unset leaves claude's default"
        );
    }

    #[test]
    fn runner_effort_is_the_default_and_profiles_override_it() {
        let config = parse(
            r#"
            [runner]
            effort = "high"
            [profile.own]
            effort = "max"
            repos = [{ github = "a/b" }]
            [profile.inherits]
            repos = [{ github = "c/d" }]
            "#,
        )
        .unwrap();
        assert_eq!(config.profiles[0].effort, Effort::Max);
        assert_eq!(config.profiles[1].effort, Effort::High);
        let unset = parse("[profile.p]\nrepos = [{ github = \"a/b\" }]").unwrap();
        assert_eq!(unset.profiles[0].effort, Effort::Medium);
    }

    #[test]
    fn an_unknown_effort_is_an_error() {
        for toml in [
            "[runner]\neffort = \"huge\"\n[profile.p]\nrepos = [{ github = \"a/b\" }]",
            "[profile.p]\neffort = \"High\"\nrepos = [{ github = \"a/b\" }]",
        ] {
            assert!(parse(toml).is_err(), "{toml}");
        }
    }

    #[test]
    fn effort_names_round_trip() {
        for (effort, name) in Effort::ALL.into_iter().zip(Effort::NAMES) {
            assert_eq!(effort.name(), *name);
            assert_eq!(name.parse::<Effort>().unwrap(), effort);
        }
        assert_eq!(Effort::ALL.len(), Effort::NAMES.len());
        assert!("huge".parse::<Effort>().is_err());
    }

    #[test]
    fn the_agent_never_runs_below_medium() {
        let agent: Vec<_> = Effort::ALL.into_iter().map(Effort::agent).collect();
        assert_eq!(
            agent,
            [
                Effort::Medium,
                Effort::Medium,
                Effort::High,
                Effort::Xhigh,
                Effort::Max
            ]
        );
    }

    #[test]
    fn runner_tools_are_the_default_and_a_profiles_replace_them() {
        let config = parse(
            r#"
            [runner]
            tools = ["Read", "Grep"]
            [profile.own]
            tools = ["Read", "Skill"]
            repos = [{ github = "a/b" }]
            [profile.inherits]
            repos = [{ github = "c/d" }]
            "#,
        )
        .unwrap();
        assert_eq!(config.profiles[0].tools, ["Read", "Skill"]);
        assert_eq!(config.profiles[1].tools, ["Read", "Grep"]);
        let unset = parse("[profile.p]\nrepos = [{ github = \"a/b\" }]").unwrap();
        assert_eq!(unset.profiles[0].tools, DEFAULT_TOOLS);
    }

    #[test]
    fn a_profile_reaches_its_repos_and_its_reach_and_no_other_profiles() {
        let config = parse(
            r#"
            [profile.a]
            reach = ["Quodlibetor/Shared-Lib", "Chaos-Labs"]
            repos = ["sanic-cli", { github = "sanic-zone" }, { github = "frobco/monorepo", paths = ["/a/**"] }]
            [profile.b]
            repos = [{ github = "quodlibetor/tornado" }, { github = "sanic-zone/private" }]
            "#,
        )
        .unwrap();
        let reaches = |profile: usize, repo: &str| {
            config.profiles[profile].reaches(&RepoName::parse(repo).unwrap())
        };
        for repo in [
            // A checkout's repo, as its remote names it.
            "sanic-hq-dev/sanic-cli",
            "sanic-zone/anything",
            // The entry's `paths` choose PRs, not what may be read.
            "FrobCo/Monorepo",
            "quodlibetor/shared-lib",
            "chaos-labs/ring",
            // Another profile naming a repo doesn't take it out of the org.
            "sanic-zone/private",
        ] {
            assert!(reaches(0, repo), "{repo}");
        }
        for repo in [
            "quodlibetor/tornado",
            "quodlibetor/shared-lib-2",
            "quodlibetor/shared",
            "chaos-labs-2/ring",
            "frobco/other",
        ] {
            assert!(!reaches(0, repo), "{repo}");
        }
        assert!(reaches(1, "quodlibetor/tornado"));
        assert!(!reaches(1, "quodlibetor/shared-lib"));
        assert!(!reaches(1, "sanic-zone/anything"));
        // Reached, not watched.
        assert!(!config.watches(&RepoName::new("quodlibetor", "shared-lib")));
        assert!(!config.watches(&RepoName::new("chaos-labs", "ring")));
        assert!(!config.search_scope().iter().any(|q| q.contains("chaos")));
    }

    #[test]
    fn reach_takes_a_managed_users_name_and_no_other_like_it() {
        let config = parse(
            "[profile.p]\nreach = [\"Jane_acme\", \"amy_acme/rings\"]\n\
             repos = [{ github = \"a/b\" }]",
        )
        .unwrap();
        let reaches = |repo: &str| config.profiles[0].reaches(&RepoName::parse(repo).unwrap());
        assert!(reaches("jane_acme/zone") && reaches("amy_acme/rings"));
        for repo in ["jane/zone", "jane-acme/zone", "acme/zone", "amy_acme/zone"] {
            assert!(!reaches(repo), "{repo}");
        }
    }

    #[test]
    fn reach_takes_only_repository_org_and_user_names() {
        for (entry, why) in [
            ("*", "is a pattern"),
            ("frobco/*", "is a pattern"),
            ("!frobco", "is a pattern"),
            ("", "isn't an"),
            ("frobco/", "isn't an"),
            ("/monorepo", "isn't an"),
            ("frobco/..", "isn't an"),
            ("frobco/a/b", "isn't an"),
            ("frobco repo:other/private", "isn't an"),
            ("https://github.com/frobco/monorepo", "isn't an"),
            ("_acme", "isn't an"),
            ("jane_acme_x/rings", "isn't an"),
            ("~/src/monorepo", "isn't an"),
        ] {
            let text =
                format!("[profile.p]\nreach = [{entry:?}]\nrepos = [{{ github = \"a/b\" }}]");
            let err = format!("{:?}", parse(&text).unwrap_err());
            assert!(err.contains(&format!("`{entry}` {why}")), "{err}");
            assert!(err.contains("in `reach`"), "{err}");
        }
    }

    #[test]
    fn tools_that_run_commands_write_or_reach_the_network_are_errors() {
        for (tool, why) in [
            ("Bash", "`gh`'s stored token"),
            ("Bash(git log *)", "`gh`'s stored token"),
            ("Write", "read-only"),
            ("Edit", "read-only"),
            ("NotebookEdit", "read-only"),
            ("WebFetch", "no network"),
            ("WebSearch", "no network"),
            ("read", "case-sensitive"),
            ("Read(./src/**)", "not patterns"),
            ("mcp__github__create_review", "knows to be safe"),
            ("default", "knows to be safe"),
        ] {
            for table in ["[runner]", "[profile.p]"] {
                let text = format!(
                    "{table}\ntools = [\"Read\", {tool:?}]\n\
                     [profile.q]\nrepos = [{{ github = \"a/b\" }}]\n"
                );
                let text = text.replace(
                    "[profile.p]\ntools",
                    "[profile.p]\nrepos = [{ github = \"c/d\" }]\ntools",
                );
                let err = format!("{:?}", parse(&text).unwrap_err());
                assert!(err.contains(&format!("`{tool}` isn't allowed")), "{err}");
                assert!(err.contains(why), "{tool}: {err}");
                let key = if table == "[runner]" {
                    "`runner.tools`"
                } else {
                    "`tools`"
                };
                assert!(err.contains(key), "{err}");
            }
        }
    }

    #[test]
    fn auto_model_means_claudes_default_and_overrides_runner_model() {
        let config = parse(
            r#"
            [runner]
            model = "claude-sonnet-5"
            [profile.auto]
            model = "Auto"
            repos = [{ github = "a/b" }]
            "#,
        )
        .unwrap();
        assert_eq!(config.profiles[0].model, None);
        let config = parse(
            r#"
            [runner]
            model = "AUTO"
            [profile.inherits]
            repos = [{ github = "a/b" }]
            [profile.own]
            model = "claude-opus-5-5"
            repos = [{ github = "c/d" }]
            "#,
        )
        .unwrap();
        assert_eq!(config.profiles[0].model, None);
        assert_eq!(config.profiles[1].model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn empty_model_is_an_error() {
        for text in [
            "[runner]\nmodel = \" \"\n[profile.p]\nrepos = [{ github = \"a/b\" }]",
            "[profile.p]\nmodel = \"\"\nrepos = [{ github = \"a/b\" }]",
        ] {
            let err = parse(text).unwrap_err();
            assert!(format!("{err:?}").contains("`model` is empty"), "{err:?}");
        }
    }

    #[test]
    fn earlier_profile_wins_ties() {
        let config = parse(
            r#"
            [profile.first]
            repos = [{ github = "org/repo" }]
            [profile.second]
            repos = [{ github = "org/repo" }]
            "#,
        )
        .unwrap();
        assert_eq!(
            matched(&config, "org/repo", &["x"]).as_deref(),
            Some("first")
        );
    }

    #[test]
    fn path_globs_do_not_cross_directories_with_single_star() {
        let config = parse(
            r#"
            [profile.p]
            repos = [{ github = "org/repo", paths = ["src/*.rs"] }]
            "#,
        )
        .unwrap();
        assert!(matched(&config, "org/repo", &["src/lib.rs"]).is_some());
        assert!(matched(&config, "org/repo", &["src/nested/lib.rs"]).is_none());
    }

    #[test]
    fn needs_files_only_for_path_scoped_repos() {
        let config = parse(EXAMPLE).unwrap();
        assert!(config.needs_files(&RepoName::new("sanic-hq", "services")));
        assert!(!config.needs_files(&RepoName::new("sanic-hq", "other")));
        assert!(config.watches(&RepoName::new("sanic-hq", "other")));
        assert!(!config.watches(&RepoName::new("someone", "else")));
    }

    #[test]
    fn searches_are_scoped_to_watched_orgs_and_repos() {
        let config = parse(
            r#"
            [profile.a]
            repos = [{ github = "org/one" }, { github = "Org" }, { github = "else/two" }]
            [profile.b]
            repos = [{ github = "else/two", paths = ["x/**"] }, { github = "org" }]
            "#,
        )
        .unwrap();
        assert_eq!(config.search_scope(), ["user:org", "repo:else/two"]);
    }

    #[test]
    fn listed_author_searches_are_scoped_to_the_profile() {
        let config = parse(
            r#"
            [profile.a]
            repos = [{ github = "org/one" }, { github = "else/two" }]
            [profile.b]
            repos = [{ github = "org" }, { github = "org/three" }]
            "#,
        )
        .unwrap();
        assert_eq!(
            config.profile_search_scope("a"),
            ["repo:org/one", "repo:else/two"]
        );
        assert_eq!(config.profile_search_scope("b"), ["user:org"]);
        assert!(config.profile_search_scope("missing").is_empty());
    }

    #[test]
    fn remote_override_is_passed_to_the_resolver() {
        let config = parse(
            r#"
            [profile.p]
            repos = [{ repo = "services", remote = "fork" }]
            "#,
        )
        .unwrap();
        assert_eq!(
            config.profiles[0].targets[0].scope,
            Scope::Repo(RepoName::new("fork", "services"))
        );
    }

    #[test]
    fn a_missing_config_is_none_and_other_read_failures_are_errors() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("config.toml");
        assert_eq!(Config::read_text(&file).unwrap(), None);
        let err = format!(
            "{:?}",
            Config::load(&file, &FakeResolver::new(&[])).unwrap_err()
        );
        assert!(err.contains("doesn't exist"), "{err}");

        #[cfg(unix)]
        {
            let link = dir.path().join("link.toml");
            std::os::unix::fs::symlink(dir.path().join("dotfiles/sanic.toml"), &link).unwrap();
            assert_eq!(Config::read_text(&link).unwrap(), None);
        }

        std::fs::write(&file, "x = 1").unwrap();
        assert_eq!(Config::read_text(&file).unwrap().as_deref(), Some("x = 1"));
        assert!(Config::read_text(dir.path()).is_err());
    }

    #[test]
    fn errors_name_the_offending_entry() {
        for (text, needle) in [
            ("", "no profiles"),
            ("[profile.p]\nrepos = []", "`repos` is empty"),
            ("[profile.p]\nrepos = [3]", "repos[0]"),
            (
                "[profile.p]\nrepos = [{ github = \"org\", paths = [\"a\"] }]",
                "single repository",
            ),
            (
                "[profile.p]\nrepos = [{ repo = \"missing\" }]",
                "resolving checkout",
            ),
            (
                "[profile.p]\nrepos = [{ github = \"o/r\", typo = 1 }]",
                "unknown key",
            ),
            ("[profile.p]\nrepos = [\"services\"]\nbogus = 1", "bogus"),
            ("[poll]\nreconcile_secs = 0", "poll.reconcile_secs"),
            ("[runner]\nmax_concurrent = 0", "runner.max_concurrent"),
        ] {
            let err = format!("{:?}", parse(text).unwrap_err());
            assert!(err.contains(needle), "{text:?}: {err}");
        }
    }
}
