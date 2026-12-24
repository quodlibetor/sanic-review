//! `sanic-review labels` (or `groups`): groups of PRs from the command
//! line, for people and agents, as pr-roundup's `tags` are. Everything but
//! adding someone else's PR writes the store directly, as `archive` does,
//! so it works whether or not `serve` runs; the open pages of a running
//! `serve`'s dashboard reread as it commits. Adding someone else's PR asks the
//! running `serve`, whose intake reads it from GitHub, queues its review
//! and applies the `.claude` hold, as a paste does; without `serve` it
//! fails and nothing is added. A PR the store doesn't track may be either,
//! so `serve` is asked first, and when it isn't running the PR is read
//! from GitHub here: yours is recorded and added, and someone else's fails
//! as before, with nothing written.

use std::{
    fmt::Write as _,
    io::Write as _,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use clap::Subcommand;
use color_eyre::{
    Section,
    eyre::{Report, Result, WrapErr, bail, eyre},
};
use sanic_core::{
    clock::{Clock, SystemClock, window_start},
    config::{Config, default_config_path, default_data_dir, default_roundup_tags},
    label::{LabelName, clean_title},
    pr::{ClosedAs, PrKey, is_login},
    status::Status,
};
use sanic_github::{Client, PrFetch, Token};
use sanic_runner::vcs::VcsResolver;
use sanic_store::{
    GroupRequestState, Label, LabelId, LabelKind, LabelWas, MAX_MINE_PINNED, Member, Merged,
    MineAdd, ReadPr, Removal, Renamed, Store,
};
use sanic_web::{MAX_INTAKE_PRS, other_kind_words};

use crate::{
    import::import,
    intake::closed_as,
    poll::{GithubApi, profile_for, read_summaries},
};

#[derive(Debug, clap::Args)]
pub struct LabelsArgs {
    #[command(subcommand)]
    command: LabelsCommand,

    /// Where the database lives; defaults to ~/.local/share/sanic-review.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// Config file; defaults to ~/.config/sanic-review/config.toml. Read
    /// only when a PR has to be read from GitHub.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum LabelsCommand {
    /// List the open groups and their PRs, or with `--closed` the past
    /// ones: finished, every PR settled, or ungrouped.
    List {
        #[arg(long)]
        closed: bool,
    },
    /// Add a PR, and the rest of its GitHub stack that sanic-review tracks,
    /// to a group, creating the group if no open group has the name. A PR
    /// is in one group at most: one in another group moves, with the
    /// members of its stack in that group too; members in any other group
    /// stay there. Your own PRs go
    /// in a group of your PRs, and others' in a group of reviews; a group
    /// holds one kind. Adding someone else's PR asks the running `serve`,
    /// which queues its review as a paste would. A PR of yours needs no
    /// `serve`, even one sanic-review hasn't seen yet.
    Add {
        /// A GitHub URL or owner/repo#123.
        pr: String,
        group: String,
    },
    /// Take a PR out of its group.
    Remove {
        /// A GitHub URL or owner/repo#123.
        pr: String,
        /// The group to take it out of, failing if it isn't in it;
        /// defaults to the one it's in.
        group: Option<String>,
    },
    /// Rename a group. Renaming to the name of another group of the same
    /// kind merges the two.
    Rename { old: String, new: String },
    /// Ungroup a group: its PRs leave it, and stop being polled for it.
    /// The group stays as history; its name is free for a new one.
    Ungroup { group: String },
    /// Import pr-roundup's tags: each becomes a group of your PRs, or joins
    /// the one of its name, with its merged and closed PRs. A PR already in
    /// a group stays there, so it's safe to run again. PRs that aren't
    /// yours, that no profile covers or that GitHub doesn't show you are
    /// listed and left out. pr-roundup's database is only read.
    Import {
        /// pr-roundup's database; defaults to
        /// ~/.local/share/pr-roundup/tags.db.
        path: Option<PathBuf>,
    },
}

/// How long `add` waits on `serve`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Waits {
    /// For `serve` to take the request; past it the request is withdrawn
    /// and `serve` taken not to be running. `serve` looks every couple of
    /// seconds.
    pub take: Duration,
    /// For `serve` to answer once it has taken it: its GitHub reads, at
    /// most as long as two pastes', a PR it doesn't track being read before
    /// the rest of its stack, and a margin.
    pub answer: Duration,
    pub poll: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            take: sanic_store::GROUP_REQUEST_TAKE,
            answer: 2 * sanic_web::INTAKE_LIMIT + Duration::from_secs(30),
            poll: Duration::from_millis(200),
        }
    }
}

/// How to read PRs from GitHub without `serve`: with your token, under
/// the config that says which repos are covered.
pub(crate) struct Reader<G> {
    pub github: G,
    pub config: Config,
}

impl Reader<Client> {
    /// The config at `path`, or the default one, and the token `serve`
    /// would use.
    fn open(path: Option<&Path>) -> Result<Self> {
        let path = match path {
            Some(path) => path.to_owned(),
            None => default_config_path()?,
        };
        let config = Config::load(&std::path::absolute(path)?, &VcsResolver)?;
        let github = Client::new(&config.github.api_url, Token::discover()?)?;
        Ok(Self { github, config })
    }
}

pub async fn run(args: &LabelsArgs) -> Result<()> {
    let data_dir = match &args.data_dir {
        Some(dir) => dir.clone(),
        None => default_data_dir()?,
    };
    let mut store = Store::open(&data_dir.join("state.db"))?;
    let out = run_on(&mut store, &args.command, Waits::default(), || {
        Reader::open(args.config.as_deref())
    })
    .await?;
    // Output piped into `head` is closed early, which isn't an error.
    match std::io::stdout().lock().write_all(out.as_bytes()) {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => Err(error.into()),
        _ => Ok(()),
    }
}

/// Carries out `command` on `store`, returning what to print. `reader` is
/// called only if GitHub has to be read.
async fn run_on<G: GithubApi>(
    store: &mut Store,
    command: &LabelsCommand,
    waits: Waits,
    reader: impl FnOnce() -> Result<Reader<G>>,
) -> Result<String> {
    match command {
        LabelsCommand::List { closed } => list(store, *closed, SystemClock.now()),
        LabelsCommand::Add { pr, group } => add(store, &pr_key(pr)?, group, waits, reader).await,
        LabelsCommand::Remove { pr, group } => remove(store, &pr_key(pr)?, group.as_deref()),
        LabelsCommand::Rename { old, new } => rename(store, old, new),
        LabelsCommand::Ungroup { group } => ungroup(store, group),
        LabelsCommand::Import { path } => {
            let path = match path {
                Some(path) => path.clone(),
                None => default_roundup_tags()?,
            };
            let me = me(store)?;
            import(store, &path, &me, reader).await
        }
    }
}

fn pr_key(text: &str) -> Result<PrKey> {
    PrKey::parse_ref(text).map_err(|_| eyre!("`{text}` isn't a pull request URL or owner/repo#123"))
}

/// Your login as `serve` last recorded it, which says whose PRs are yours.
fn me(store: &Store) -> Result<String> {
    store.viewer()?.ok_or_else(|| {
        eyre!("sanic-review doesn't know your GitHub login yet")
            .suggestion("run `sanic-review serve` once; it records who you are")
    })
}

fn named(store: &Store, group: &str) -> Result<Label> {
    let name = LabelName::parse(group).map_err(|why| eyre!("{why}"))?;
    store.label_named(&name)?.ok_or_else(|| {
        eyre!("no group is named \"{name}\"").suggestion("see `sanic-review labels list`")
    })
}

fn kind_words(kind: LabelKind) -> &'static str {
    match kind {
        LabelKind::Review => "reviews",
        LabelKind::Mine => "your PRs",
    }
}

/// Each group and its PRs, as last polled, or that they aren't polled as of
/// `now`.
fn list(store: &Store, closed: bool, now: SystemTime) -> Result<String> {
    let since = window_start(now, store.last_window()?);
    let me = store.viewer()?.unwrap_or_default();
    let ignore = store.ignore_authors()?;
    let labels = store.labels(closed)?;
    let mut out = String::new();
    if labels.is_empty() {
        let which = if closed {
            "finished or ungrouped"
        } else {
            "open"
        };
        let _ = writeln!(out, "No groups are {which}.");
    }
    for label in labels {
        let _ = writeln!(
            out,
            "{}  ({}, {} PRs)",
            label.name,
            kind_words(label.kind),
            label.members
        );
        for row in store.label_members(label.id, &me, &ignore)? {
            let key = row.member.key();
            let state = match (&row.member, row.closed_as) {
                (_, Some(ClosedAs::Merged)) => "merged",
                (_, Some(ClosedAs::Closed | ClosedAs::Gone)) => "closed",
                (Member::Owed(_), None) if row.archived => "archived",
                (_, None) if !store.is_polled(key, since.as_deref())? => "not polled",
                (Member::Mine(pr), None) => {
                    status_words(pr.status_facts(None, None).public().reported().status)
                }
                (Member::Owed(_), None) => "open",
            };
            let title = match &row.member {
                Member::Owed(pr) => &pr.title,
                Member::Mine(pr) => &pr.title,
            };
            let title = clean_title(title);
            let _ = writeln!(out, "  {}  {state}  {title}", key.url());
        }
    }
    Ok(out)
}

/// How the list says where an open PR of yours stands with its reviewers.
fn status_words(status: Status) -> &'static str {
    match status {
        Status::Draft => "draft",
        Status::Commented => "commented",
        Status::ChangesRequested => "changes requested",
        Status::NeedsRereview { .. } => "needs re-review",
        Status::CiFailing
        | Status::CiPending
        | Status::Behind
        | Status::Mergeable
        | Status::Approved { .. } => "approved",
        _ => "waiting for review",
    }
}

/// Adds `key` and its tracked stack to `group`: your own PR here, someone
/// else's through `serve`. One the store doesn't track is `serve`'s to
/// read, or if it isn't running [`add_unseen`]'s.
async fn add<G: GithubApi>(
    store: &mut Store,
    key: &PrKey,
    group: &str,
    waits: Waits,
    reader: impl FnOnce() -> Result<Reader<G>>,
) -> Result<String> {
    let name = LabelName::parse(group).map_err(|why| eyre!("{why}"))?;
    let me = me(store)?;
    let tracked = match store.pr_summary(key)? {
        Some(pr) if is_login(&pr.author, &me) => return add_mine(store, key, &name, &me),
        tracked => tracked.is_some(),
    };
    match ask_serve(store, key, group, waits)? {
        Asked::Added(answer) => Ok(answer),
        Asked::NotRunning if tracked => Err(needs_serve(key)),
        Asked::NotRunning => add_unseen(store, key, &name, &me, reader).await,
    }
}

/// That `key`, someone else's PR, wasn't added for want of `serve`.
fn needs_serve(key: &PrKey) -> Report {
    eyre!(
        "serve isn't running, so {} wasn't added: adding someone else's PR \
         asks serve to read it from GitHub and queue its review",
        key.url()
    )
    .suggestion("start `sanic-review serve` and try again")
}

/// Adds `key`, which the store doesn't track, as read from GitHub here:
/// recorded and added if it's yours and a profile covers it. Anything
/// else fails with nothing written. It queues no review, as adding a
/// tracked PR of yours doesn't.
async fn add_unseen<G: GithubApi>(
    store: &mut Store,
    key: &PrKey,
    name: &LabelName,
    me: &str,
    reader: impl FnOnce() -> Result<Reader<G>>,
) -> Result<String> {
    let reading = || {
        format!(
            "serve isn't running and {} couldn't be read from GitHub without it, so it wasn't added",
            key.url()
        )
    };
    let Reader { github, config } = reader().wrap_err_with(reading)?;
    let fetched = read_summaries(&github, &config, me, std::slice::from_ref(key))
        .await
        .pop()
        .ok_or_else(|| eyre!("GitHub left the PR out of its answer"))
        .wrap_err_with(reading)?;
    let (snapshot, closed) = match fetched.wrap_err_with(reading)? {
        PrFetch::Open(snapshot) => (snapshot, None),
        PrFetch::Closed { merged, snapshot } => (snapshot, Some(closed_as(merged))),
        PrFetch::NotVisible => bail!(
            "GitHub doesn't show {} to your token, so it wasn't added",
            key.url()
        ),
    };
    if !is_login(&snapshot.author, me) {
        return Err(needs_serve(key));
    }
    let Some(profile) = profile_for(&config, &snapshot, closed.is_some()) else {
        bail!(
            "no profile in your config covers {}, so it wasn't added",
            key.url()
        );
    };
    let read = ReadPr {
        snapshot: &snapshot,
        closed,
        profile: &profile,
    };
    let added = store.record_and_add_mine(&read, name, me, MAX_INTAKE_PRS)?;
    mine_words(key, added)
}

/// Adds your PR `key`, and your other open PRs of its GitHub stack the
/// store tracks, to the group of your PRs `name`, creating it if need be.
fn add_mine(store: &mut Store, key: &PrKey, name: &LabelName, me: &str) -> Result<String> {
    let added = store.add_mine(key, name, me, MAX_INTAKE_PRS)?;
    mine_words(key, added)
}

/// What adding your PR `key` came to, or why it wasn't added.
fn mine_words(key: &PrKey, added: MineAdd) -> Result<String> {
    let added = match added {
        MineAdd::Added(added) => added,
        MineAdd::OtherKind(label) => bail!("{}", other_kind_words(key, &label.name, label.kind)),
        MineAdd::NotTracked | MineAdd::NotYours => {
            bail!("{} is no longer a PR of yours the store tracks", key.url())
        }
    };
    let shown = &added.name;
    let mut out = String::new();
    if added.was == LabelWas::New {
        let _ = writeln!(out, "Created \"{shown}\", a group of your PRs.");
    }
    if added.joined.is_empty() {
        let _ = writeln!(out, "{} is already in \"{shown}\".", key.url());
    }
    for pr in &added.joined {
        match added.undo.moved.iter().find(|m| m.key == *pr) {
            Some(moved) => {
                let _ = writeln!(
                    out,
                    "Moved {} from \"{}\" to \"{shown}\".",
                    pr.url(),
                    moved.name
                );
            }
            None => {
                let _ = writeln!(out, "Added {} to \"{shown}\".", pr.url());
            }
        }
    }
    for left in &added.left {
        let _ = writeln!(
            out,
            "Left {} of its stack in \"{}\".",
            left.key.url(),
            left.group
        );
    }
    for from in &added.undo.finished {
        if let Some(name) = added
            .undo
            .moved
            .iter()
            .find(|m| m.from == *from)
            .map(|m| &m.name)
        {
            let _ = writeln!(
                out,
                "That finished \"{name}\": every PR left in it is settled."
            );
        }
    }
    if added.over_cap > 0 {
        let _ = writeln!(
            out,
            "{} not polled: over the {MAX_MINE_PINNED}-PR cap of groups of your PRs.",
            added.over_cap
        );
    }
    Ok(out)
}

/// What came of asking `serve` to add a PR.
enum Asked {
    /// It joined the group, in `serve`'s words.
    Added(String),
    /// `serve` didn't take the request, which is withdrawn.
    NotRunning,
}

/// Asks the running `serve` to add `key` to `group` through intake, and
/// waits for its answer. A request `serve` doesn't take in time is
/// withdrawn, so it can't happen later.
fn ask_serve(store: &Store, key: &PrKey, group: &str, waits: Waits) -> Result<Asked> {
    let id = store.request_group_add(key, group)?;
    let asked = Instant::now();
    let mut taken = None;
    loop {
        match store.group_request(id)? {
            GroupRequestState::Answered {
                added: true,
                answer,
            } => return Ok(Asked::Added(answer + "\n")),
            GroupRequestState::Answered {
                added: false,
                answer,
            } => bail!("{answer}"),
            GroupRequestState::Gone => {
                bail!("the request to serve vanished; nothing is known to be added")
            }
            GroupRequestState::Waiting if asked.elapsed() >= waits.take => {
                if store.withdraw_group_request(id)? {
                    return Ok(Asked::NotRunning);
                }
            }
            GroupRequestState::Taken => {
                let since = *taken.get_or_insert_with(Instant::now);
                if since.elapsed() >= waits.answer {
                    return Err(eyre!(
                        "serve took the request to add {} but hasn't answered",
                        key.url()
                    )
                    .suggestion("see the dashboard or serve's log for what came of it"));
                }
            }
            GroupRequestState::Waiting => {}
        }
        std::thread::sleep(waits.poll);
    }
}

/// Takes `key` out of `group`, or without one out of the open group it's
/// in.
fn remove(store: &mut Store, key: &PrKey, group: Option<&str>) -> Result<String> {
    let (id, name) = match group {
        Some(group) => {
            let label = named(store, group)?;
            (label.id, label.name)
        }
        None => match store.membership(key)? {
            Some(member) => (member.label, member.name),
            None => bail!("{} is in no group", key.url()),
        },
    };
    let me = store.viewer()?.unwrap_or_default();
    let removal = store
        .remove_member(id, key, &me)
        .wrap_err_with(|| format!("removing {} from \"{name}\"", key.url()))?;
    match removal {
        Removal::NotAMember => bail!("{} isn't in \"{name}\"", key.url()),
        Removal::Removed { label_closed } => {
            let mut out = format!("Removed {} from \"{name}\".\n", key.url());
            if label_closed {
                out.push_str("That finished it: every PR left in it is settled.\n");
            }
            Ok(out)
        }
    }
}

fn rename(store: &mut Store, old: &str, new: &str) -> Result<String> {
    let label = named(store, old)?;
    let name = LabelName::parse(new).map_err(|why| eyre!("{why}"))?;
    match store.rename_label(label.id, &name)? {
        Renamed::Done => Ok(format!("Renamed \"{}\" to \"{name}\".\n", label.name)),
        Renamed::NotFound => bail!("\"{}\" vanished", label.name),
        Renamed::Taken(other) => merge(store, &label, other),
    }
}

/// Merges `label` into `into`, the group that has the name it's renamed to.
fn merge(store: &mut Store, label: &Label, into: LabelId) -> Result<String> {
    let me = store.viewer()?.unwrap_or_default();
    let target = store
        .label(into)?
        .ok_or_else(|| eyre!("the group to merge into vanished"))?;
    match store.merge_label(label.id, into, &me)? {
        Merged::Done { moved } => Ok(format!(
            "Merged \"{}\" into \"{}\": {moved} PRs new to it.\n",
            label.name, target.name
        )),
        Merged::OtherKind => bail!(
            "\"{}\" is a group of {} and \"{}\" one of {}: a group holds one kind, so they \
             weren't merged",
            label.name,
            kind_words(label.kind),
            target.name,
            kind_words(target.kind)
        ),
        Merged::NotFound => bail!("a group to merge vanished"),
    }
}

fn ungroup(store: &mut Store, group: &str) -> Result<String> {
    let label = named(store, group)?;
    let me = store.viewer()?.unwrap_or_default();
    let drops = store.label_close_drops(label.id, &me)?;
    if !store.close_label(label.id)? {
        bail!("\"{}\" vanished", label.name);
    }
    let mut out = format!(
        "Ungrouped \"{}\": its {} in no group now.\n",
        label.name,
        match label.members {
            1 => "1 PR is".to_owned(),
            n => format!("{n} PRs are"),
        }
    );
    if drops > 0 {
        let _ = writeln!(
            out,
            "{drops} queued reviews nothing else asked for will be dropped."
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use sanic_core::{
        pr::PrSnapshot,
        repo::RepoName,
        stack::{GitHubStack, StackPlace},
    };

    use super::*;
    use crate::poll::tests::FakeGithub;

    const ME: &str = "quodlibetor";

    fn key(number: u32) -> PrKey {
        PrKey {
            repo: RepoName::new("sanic", "zone"),
            number,
        }
    }

    fn snap(number: u32, author: &str) -> PrSnapshot {
        PrSnapshot {
            stack: None,
            key: key(number),
            title: format!("Spin dash {number}"),
            body: String::new(),
            url: key(number).url(),
            author: author.into(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            is_draft: false,
            review_requested: false,
            requested_teams: vec![],
            request_events: vec![],
            asked_at: None,
            head_ref: None,
            base_ref: None,
            commits: None,
            reviews: vec![],
            threads: vec![],
            files: None,
            updated_at: None,
            review_decision: None,
            merge_state: None,
            checks: None,
            required_checks: None,
            in_progress: None,
            last_push: None,
            threads_complete: false,
            listed_author: false,
        }
    }

    fn store() -> Store {
        let store = Store::open_in_memory().unwrap();
        store.set_viewer(ME).unwrap();
        store
    }

    fn quick() -> Waits {
        Waits {
            take: Duration::from_millis(50),
            answer: Duration::from_millis(200),
            poll: Duration::from_millis(5),
        }
    }

    /// Runs `command`, which must not need GitHub.
    fn cmd(store: &mut Store, command: &LabelsCommand) -> Result<String> {
        cmd_waiting(store, command, quick())
    }

    fn cmd_waiting(store: &mut Store, command: &LabelsCommand, waits: Waits) -> Result<String> {
        block_on(run_on(
            store,
            command,
            waits,
            || -> Result<Reader<FakeGithub>> { panic!("GitHub isn't to be read") },
        ))
    }

    /// Runs `command` with no `serve`, GitHub having `prs`, each open
    /// unless given how it ended.
    fn cmd_reading(
        store: &mut Store,
        command: &LabelsCommand,
        prs: &[(PrSnapshot, Option<bool>)],
    ) -> Result<String> {
        let github = FakeGithub::default();
        for (snap, merged) in prs {
            github
                .prs
                .borrow_mut()
                .insert(snap.key.clone(), snap.clone());
            if let Some(merged) = merged {
                github.closed.borrow_mut().insert(snap.key.clone(), *merged);
            }
        }
        let config = Config::parse(
            "[profile.default]\nrepos = [{ github = \"sanic\" }]",
            Path::new("/"),
            &VcsResolver,
        )
        .unwrap();
        block_on(run_on(store, command, quick(), || {
            Ok(Reader { github, config })
        }))
    }

    fn block_on<T>(work: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(work)
    }

    fn add_cmd(pr: &str, group: &str) -> LabelsCommand {
        LabelsCommand::Add {
            pr: pr.into(),
            group: group.into(),
        }
    }

    #[test]
    fn add_puts_your_pr_and_its_stack_in_a_group_of_yours_without_serve() {
        let mut store = store();
        for (number, position, author) in [(1, 1, ME), (2, 2, "tails"), (3, 3, ME)] {
            let snap = PrSnapshot {
                stack: Some(GitHubStack {
                    place: StackPlace {
                        number: 5,
                        position,
                        size: 3,
                    },
                    members: vec![],
                }),
                ..snap(number, author)
            };
            store.record_whole(&snap, ME, "default", &[]).unwrap();
        }
        let out = cmd(&mut store, &add_cmd("sanic/zone#1", "spin dash")).unwrap();
        assert_eq!(
            out,
            "Created \"spin dash\", a group of your PRs.\n\
             Added https://github.com/sanic/zone/pull/1 to \"spin dash\".\n\
             Added https://github.com/sanic/zone/pull/3 to \"spin dash\".\n"
        );
        let label = store
            .label_named(&LabelName::parse("Spin Dash").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(label.kind, LabelKind::Mine);
        assert_eq!(label.members, 2);
        assert_eq!(store.mine_pinned_count().unwrap(), 2);
        // Nothing was asked of serve.
        assert!(store.take_group_requests().unwrap().is_empty());

        let again = cmd(
            &mut store,
            &add_cmd("https://github.com/sanic/zone/pull/1", "spin dash"),
        )
        .unwrap();
        assert_eq!(
            again,
            "https://github.com/sanic/zone/pull/1 is already in \"spin dash\".\n"
        );

        let listed = cmd(&mut store, &LabelsCommand::List { closed: false }).unwrap();
        assert_eq!(
            listed,
            "spin dash  (your PRs, 2 PRs)\n  \
             https://github.com/sanic/zone/pull/1  waiting for review  Spin dash 1\n  \
             https://github.com/sanic/zone/pull/3  waiting for review  Spin dash 3\n"
        );
    }

    #[test]
    fn list_words_feedback_without_what_serve_recorded_ignore_authors_names() {
        let mut store = store();
        let reviewed = |number, by: &str| PrSnapshot {
            reviews: vec![sanic_core::pr::Review {
                id: format!("review-{number}"),
                author: by.into(),
                state: sanic_core::pr::ReviewState::Commented,
                body: "Faster.".into(),
                submitted_at: "2026-01-01T11:00:00Z".into(),
                commit: None,
                by_bot: false,
            }],
            last_push: Some("2026-01-01T10:00:00Z".into()),
            ..snap(number, ME)
        };
        for snap in [reviewed(1, "tails"), reviewed(2, "deploy-robot")] {
            store.record_whole(&snap, ME, "default", &[]).unwrap();
            cmd(&mut store, &add_cmd(&snap.url, "spin dash")).unwrap();
        }
        let listed =
            |store: &mut Store| cmd(store, &LabelsCommand::List { closed: false }).unwrap();
        let both = listed(&mut store);
        assert_eq!(both.matches("  commented  ").count(), 2, "{both}");

        store
            .set_ignore_authors(&["deploy-robot".to_owned()])
            .unwrap();
        assert_eq!(
            listed(&mut store),
            "spin dash  (your PRs, 2 PRs)\n  \
             https://github.com/sanic/zone/pull/1  commented  Spin dash 1\n  \
             https://github.com/sanic/zone/pull/2  waiting for review  Spin dash 2\n"
        );
        // A title is its author's, and could act on the terminal.
        let odd = PrSnapshot {
            title: "Spin\u{1b}[2K\r\u{202e} dash".into(),
            ..snap(2, ME)
        };
        store.record_whole(&odd, ME, "default", &[]).unwrap();
        let listed = listed(&mut store);
        assert!(listed.ends_with("  Spin[2K dash\n"), "{listed:?}");
    }

    /// A comment to answer hides no decision, and makes the rest commented.
    #[test]
    fn list_words_a_decision_over_an_unanswered_comment() {
        use sanic_core::pr::{BodyState, Comment, Placement, Thread};
        let mut store = store();
        for (number, decision, is_draft) in [
            (1, Some("CHANGES_REQUESTED"), false),
            (2, Some("APPROVED"), false),
            (3, None, false),
            (4, None, true),
        ] {
            let snap = PrSnapshot {
                review_decision: decision.map(str::to_owned),
                is_draft,
                threads: vec![Thread {
                    id: format!("t{number}"),
                    path: Some("src/lib.rs".into()),
                    line: Some(1),
                    resolved: false,
                    diff_hunk: None,
                    place: Placement::default(),
                    comments: vec![Comment {
                        id: format!("c{number}"),
                        author: "tails".into(),
                        body: "How fast?".into(),
                        created_at: "2026-01-01T11:00:00Z".into(),
                        url: None,
                        by_bot: false,
                        reacted_at: None,
                        published_at: None,
                        reactions: vec![],
                        edited_at: None,
                        body_state: BodyState::Current,
                    }],
                    first_id: None,
                    complete: false,
                }],
                ..snap(number, ME)
            };
            store.record_whole(&snap, ME, "default", &[]).unwrap();
            cmd(&mut store, &add_cmd(&snap.url, "spin dash")).unwrap();
        }
        assert_eq!(
            cmd(&mut store, &LabelsCommand::List { closed: false }).unwrap(),
            "spin dash  (your PRs, 4 PRs)\n  \
             https://github.com/sanic/zone/pull/1  changes requested  Spin dash 1\n  \
             https://github.com/sanic/zone/pull/2  approved  Spin dash 2\n  \
             https://github.com/sanic/zone/pull/3  commented  Spin dash 3\n  \
             https://github.com/sanic/zone/pull/4  commented  Spin dash 4\n"
        );
    }

    /// Whichever way it came to be: quiet for longer than the window, or
    /// dropped by a sync.
    #[test]
    fn list_says_which_prs_arent_polled() {
        let mut store = store();
        store.set_window_default(Some(14)).unwrap();
        for (kind, group, author) in [
            (LabelKind::Mine, "spin dash", ME),
            (LabelKind::Review, "chili dogs", "tails"),
        ] {
            let name = LabelName::parse(group).unwrap();
            let (label, _) = store.create_or_reuse_label(&name, None, kind).unwrap();
            let first = if author == ME { 1 } else { 4 };
            for (number, updated) in (first..).zip(["2026-01-01", "2026-01-20", "2026-01-20"]) {
                let snap = PrSnapshot {
                    review_decision: Some("APPROVED".into()),
                    updated_at: Some(format!("{updated}T10:00:00Z")),
                    ..snap(number, author)
                };
                store.record_whole(&snap, ME, "default", &[]).unwrap();
                store.add_member(label, &snap.key, ME).unwrap();
            }
        }
        let listed = |store: &Store| {
            let now = sanic_core::clock::parse_rfc3339("2026-01-21T00:00:00Z").unwrap();
            list(store, false, now).unwrap()
        };
        // In a group they're all polled, quiet or not.
        assert!(!listed(&store).contains("not polled"), "{}", listed(&store));

        for number in 1..=6 {
            store.unpin(&key(number)).unwrap();
        }
        store.keep_open(&[1, 2, 4, 5].map(key)).unwrap();
        let out = listed(&store);
        for (number, state) in [
            (1, "not polled"),
            (2, "approved"),
            (3, "not polled"),
            (4, "not polled"),
            (5, "open"),
            (6, "not polled"),
        ] {
            let line = format!("/pull/{number}  {state}  Spin dash {number}\n");
            assert!(out.contains(&line), "{line}: {out}");
        }

        // The window picked on the dashboard counts over the config's.
        let all = sanic_core::clock::WindowChoice::All;
        store.set_window_choice(Some(all)).unwrap();
        let out = listed(&store);
        assert!(out.contains("/pull/1  approved  "), "{out}");
        assert!(out.contains("/pull/3  not polled  "), "{out}");
    }

    #[test]
    fn add_refuses_your_pr_for_a_review_group() {
        let mut store = store();
        store
            .record_whole(&snap(1, ME), ME, "default", &[])
            .unwrap();
        store
            .create_or_reuse_label(
                &LabelName::parse("chili dogs").unwrap(),
                None,
                LabelKind::Review,
            )
            .unwrap();
        let err = cmd(&mut store, &add_cmd("sanic/zone#1", "chili dogs")).unwrap_err();
        assert!(
            err.to_string()
                .contains("is your own PR, and chili dogs is a group of PRs you review"),
            "{err}"
        );
    }

    #[test]
    fn add_of_someone_elses_pr_without_serve_withdraws_its_request() {
        let mut store = store();
        store
            .record_whole(&snap(2, "tails"), ME, "default", &[])
            .unwrap();
        let err = cmd(&mut store, &add_cmd("sanic/zone#2", "chili dogs")).unwrap_err();
        assert!(err.to_string().contains("serve isn't running"), "{err}");
        // Withdrawn: a serve started later finds nothing to do.
        assert!(store.take_group_requests().unwrap().is_empty());
        assert!(store.labels(false).unwrap().is_empty());
    }

    #[test]
    fn add_of_someone_elses_pr_prints_serves_answer() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path).unwrap();
        store.set_viewer(ME).unwrap();
        // A serve that answers every request it takes.
        let serve = std::thread::spawn(move || {
            let mut serve = Store::open(&path).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut answered = 0;
            while answered < 2 && Instant::now() < deadline {
                for request in serve.take_group_requests().unwrap() {
                    let added = request.label == "chili dogs";
                    let answer = if added {
                        format!("Added {} to {}.", request.key, request.label)
                    } else {
                        "No profile covers it.".to_owned()
                    };
                    serve
                        .answer_group_request(request.id, added, &answer)
                        .unwrap();
                    answered += 1;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let waits = Waits {
            take: Duration::from_secs(5),
            ..quick()
        };
        let out = cmd_waiting(&mut store, &add_cmd("sanic/zone#2", "chili dogs"), waits).unwrap();
        assert_eq!(out, "Added sanic/zone#2 to chili dogs.\n");
        let err = cmd_waiting(&mut store, &add_cmd("sanic/zone#2", "rings"), waits).unwrap_err();
        assert_eq!(err.to_string(), "No profile covers it.");
        serve.join().unwrap();
    }

    #[test]
    fn add_reads_your_unseen_pr_from_github_without_serve() {
        let mut store = store();
        let out = cmd_reading(
            &mut store,
            &add_cmd("sanic/zone#1", "spin dash"),
            &[(snap(1, "Quodlibetor"), None)],
        )
        .unwrap();
        assert_eq!(
            out,
            "Created \"spin dash\", a group of your PRs.\n\
             Added https://github.com/sanic/zone/pull/1 to \"spin dash\".\n"
        );
        let pr = store.pr_summary(&key(1)).unwrap().unwrap();
        assert_eq!(pr.profile, "default");
        assert_eq!(pr.title, "Spin dash 1");
        assert_eq!(store.mine_pinned_count().unwrap(), 1);
        // The request serve never took is gone, and no review is queued.
        assert!(store.take_group_requests().unwrap().is_empty());
        assert!(store.queued_review(&key(1)).unwrap().is_none());

        // One already merged is kept with how it ended.
        cmd_reading(
            &mut store,
            &add_cmd("sanic/zone#2", "spin dash"),
            &[(snap(2, ME), Some(true))],
        )
        .unwrap();
        let listed = cmd(&mut store, &LabelsCommand::List { closed: false }).unwrap();
        assert!(
            listed.contains("https://github.com/sanic/zone/pull/2  merged"),
            "{listed}"
        );
    }

    /// Neither the PR nor its group is recorded unless it's added.
    #[test]
    fn add_of_an_unseen_pr_it_cant_add_writes_nothing() {
        let mut store = store();
        let elsewhere = PrSnapshot {
            key: PrKey {
                repo: RepoName::new("eggman", "base"),
                number: 1,
            },
            ..snap(1, ME)
        };
        for (pr, prs, why) in [
            (
                "sanic/zone#2",
                vec![(snap(2, "tails"), None)],
                "serve isn't running",
            ),
            ("eggman/base#1", vec![(elsewhere, None)], "no profile"),
            ("sanic/zone#3", vec![], "doesn't show"),
        ] {
            let err = cmd_reading(&mut store, &add_cmd(pr, "chili dogs"), &prs).unwrap_err();
            assert!(err.to_string().contains(why), "{err}");
            let key = pr_key(pr).unwrap();
            assert!(err.to_string().contains(&key.url()), "{err}");
            assert!(store.pr_summary(&key).unwrap().is_none());
        }
        assert!(store.labels(false).unwrap().is_empty());
        assert!(store.take_group_requests().unwrap().is_empty());

        // Nor is yours, when the name is a group of reviews'.
        store
            .create_or_reuse_label(
                &LabelName::parse("chili dogs").unwrap(),
                None,
                LabelKind::Review,
            )
            .unwrap();
        let err = cmd_reading(
            &mut store,
            &add_cmd("sanic/zone#1", "chili dogs"),
            &[(snap(1, ME), None)],
        )
        .unwrap_err();
        assert!(err.to_string().contains("is your own PR"), "{err}");
        assert!(store.pr_summary(&key(1)).unwrap().is_none());
    }

    /// Your PR `number`, at `position` of a stack.
    fn stacked(number: u32, position: u32) -> PrSnapshot {
        PrSnapshot {
            stack: Some(GitHubStack {
                place: StackPlace {
                    number: 5,
                    position,
                    size: 3,
                },
                members: vec![],
            }),
            ..snap(number, ME)
        }
    }

    /// A pr-roundup database at `path` with `tags`.
    fn roundup_db(path: &Path, tags: &[(&str, u32, &str)]) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE tags (pr_id TEXT PRIMARY KEY, tag TEXT NOT NULL, snapshot TEXT NOT NULL)",
        )
        .unwrap();
        for (repo, number, tag) in tags {
            let snapshot = serde_json::json!({ "repo": repo, "number": number }).to_string();
            conn.execute(
                "INSERT INTO tags VALUES (?1, ?2, ?3)",
                (format!("{repo}{number}"), tag, snapshot),
            )
            .unwrap();
        }
    }

    #[test]
    fn import_turns_tags_into_groups_of_your_prs() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("tags.db");
        roundup_db(
            &path,
            &[
                ("sanic/zone", 1, "spin dash"),
                ("sanic/zone", 2, "spin dash"),
                ("sanic/zone", 3, "spin dash"),
                ("sanic/zone", 4, "Emeralds"),
                ("sanic/zone", 5, "emeralds"),
                ("sanic/zone", 6, "emeralds"),
                ("sanic/zone", 7, "chili dogs"),
                ("sanic/zone", 8, "bad\u{202e}name"),
                ("eggman/base", 9, "death egg"),
            ],
        );
        let import = LabelsCommand::Import {
            path: Some(path.clone()),
        };
        let mut store = store();
        // #1 and #2 are one stack under one tag, #4 of it under another;
        // #1 is tracked, and #6 is in a group already.
        let elsewhere = PrSnapshot {
            key: PrKey {
                repo: RepoName::new("eggman", "base"),
                number: 9,
            },
            ..snap(9, ME)
        };
        for snap in [stacked(1, 1), stacked(4, 3), snap(6, ME)] {
            store.record_whole(&snap, ME, "default", &[]).unwrap();
        }
        cmd(&mut store, &add_cmd("sanic/zone#6", "rings")).unwrap();
        store
            .create_or_reuse_label(
                &LabelName::parse("chili dogs").unwrap(),
                None,
                LabelKind::Review,
            )
            .unwrap();

        let prs = [
            (stacked(1, 1), None),
            (stacked(2, 2), Some(true)),
            (snap(3, "tails"), None),
            (stacked(4, 3), None),
            (elsewhere, None),
        ];
        let out = cmd_reading(&mut store, &import, &prs).unwrap();
        let url = |number: u32| key(number).url();
        for line in [
            "Created \"spin dash\", a group of your PRs.".to_owned(),
            format!("Added {} to \"spin dash\".", url(1)),
            format!("Added {} to \"spin dash\", merged.", url(2)),
            format!("Skipped {}: it's by tails, not you.", url(3)),
            "Created \"Emeralds\", a group of your PRs.".to_owned(),
            format!("Added {} to \"Emeralds\".", url(4)),
            format!("Skipped {}: GitHub doesn't show it to your token.", url(5)),
            format!("Left {} in \"rings\".", url(6)),
            format!(
                "Skipped {}: \"chili dogs\" is a group of PRs you review.",
                url(7)
            ),
            "Skipped https://github.com/eggman/base/pull/9: no profile in your config covers it."
                .to_owned(),
        ] {
            assert!(out.lines().any(|l| l == line), "{line}\nin\n{out}");
        }
        assert!(
            out.contains(&format!(
                "Skipped {}: its tag \"bad\\u{{202e}}name\"",
                url(8)
            )),
            "{out}"
        );
        // Neither someone else's PR nor an uncovered one is recorded, and
        // a tag none of whose PRs joined makes no group.
        assert!(store.pr_summary(&key(3)).unwrap().is_none());
        assert_eq!(store.labels(false).unwrap().len(), 4);
        let listed = cmd(&mut store, &LabelsCommand::List { closed: false }).unwrap();
        assert!(listed.contains(&format!("{}  merged", url(2))), "{listed}");
        assert!(store.queued_review(&key(1)).unwrap().is_none());

        // Again: everything it added is left where it is.
        let again = cmd_reading(&mut store, &import, &prs).unwrap();
        assert!(
            !again.contains("Added") && !again.contains("Created"),
            "{again}"
        );
        assert!(
            again.contains(&format!("Left {} in \"spin dash\".", url(2))),
            "{again}"
        );
        assert_eq!(
            cmd(&mut store, &LabelsCommand::List { closed: false }).unwrap(),
            listed
        );
    }

    /// A PR the store has as merged keeps what's stored, and one it had
    /// stopped polling is polled again.
    #[test]
    fn import_brings_tracked_prs_up_to_date() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("tags.db");
        roundup_db(
            &path,
            &[("sanic/zone", 1, "rings"), ("sanic/zone", 2, "rings")],
        );
        let mut store = store();
        for number in [1, 2] {
            store
                .record_whole(&snap(number, ME), ME, "default", &[])
                .unwrap();
        }
        store.mark_closed(&key(2), ClosedAs::Gone, ME).unwrap();
        cmd_reading(
            &mut store,
            &LabelsCommand::Import { path: Some(path) },
            &[(snap(1, ME), Some(false)), (snap(2, ME), None)],
        )
        .unwrap();
        assert_eq!(store.closed_as(&key(1)).unwrap(), Some(ClosedAs::Closed));
        assert_eq!(store.closed_as(&key(2)).unwrap(), None);
        assert_eq!(store.pinned_prs().unwrap(), [key(2)]);
    }

    #[test]
    fn remove_rename_and_ungroup_write_the_store() {
        let mut store = store();
        store
            .record_whole(&snap(1, ME), ME, "default", &[])
            .unwrap();
        store
            .record_whole(&snap(3, ME), ME, "default", &[])
            .unwrap();
        cmd(&mut store, &add_cmd("sanic/zone#1", "rings")).unwrap();
        cmd(&mut store, &add_cmd("sanic/zone#3", "emeralds")).unwrap();

        let out = cmd(
            &mut store,
            &LabelsCommand::Rename {
                old: "Rings".into(),
                new: "gold rings".into(),
            },
        )
        .unwrap();
        assert_eq!(out, "Renamed \"rings\" to \"gold rings\".\n");
        let out = cmd(
            &mut store,
            &LabelsCommand::Rename {
                old: "emeralds".into(),
                new: "GOLD RINGS".into(),
            },
        )
        .unwrap();
        assert_eq!(
            out,
            "Merged \"emeralds\" into \"gold rings\": 1 PRs new to it.\n"
        );
        assert_eq!(store.labels(false).unwrap().len(), 1);

        let remove = |pr: &str| LabelsCommand::Remove {
            pr: pr.into(),
            group: Some("gold rings".into()),
        };
        let out = cmd(&mut store, &remove("sanic/zone#3")).unwrap();
        assert_eq!(
            out,
            "Removed https://github.com/sanic/zone/pull/3 from \"gold rings\".\n"
        );
        let err = cmd(&mut store, &remove("sanic/zone#3")).unwrap_err();
        assert!(err.to_string().contains("isn't in \"gold rings\""), "{err}");

        // Without the group: the one it's in, or an error if it's in none.
        let from_its_group = LabelsCommand::Remove {
            pr: "sanic/zone#1".into(),
            group: None,
        };
        let out = cmd(&mut store, &from_its_group).unwrap();
        assert_eq!(
            out,
            "Removed https://github.com/sanic/zone/pull/1 from \"gold rings\".\n"
        );
        let err = cmd(&mut store, &from_its_group).unwrap_err();
        assert_eq!(
            err.to_string(),
            "https://github.com/sanic/zone/pull/1 is in no group"
        );
        cmd(&mut store, &add_cmd("sanic/zone#1", "gold rings")).unwrap();

        let ungroup = LabelsCommand::Ungroup {
            group: "gold rings".into(),
        };
        let out = cmd(&mut store, &ungroup).unwrap();
        assert_eq!(
            out,
            "Ungrouped \"gold rings\": its 1 PR is in no group now.\n"
        );
        assert_eq!(store.mine_pinned_count().unwrap(), 0);
        assert!(store.labels(false).unwrap().is_empty());
        // History only: it can't be ungrouped again, and the name is free.
        let err = cmd(&mut store, &ungroup).unwrap_err();
        assert!(err.to_string().contains("no group is named"), "{err}");
        let out = cmd(&mut store, &LabelsCommand::List { closed: true }).unwrap();
        assert!(out.starts_with("gold rings  (your PRs, 1 PRs)\n"), "{out}");
        cmd(&mut store, &add_cmd("sanic/zone#1", "gold rings")).unwrap();
        assert_eq!(store.labels(false).unwrap().len(), 1);
        assert_eq!(store.mine_pinned_count().unwrap(), 1);

        let err = cmd(
            &mut store,
            &LabelsCommand::Ungroup {
                group: "no such".into(),
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("no group is named \"no such\""),
            "{err}"
        );
    }

    #[test]
    fn add_needs_to_know_who_you_are() {
        let mut store = Store::open_in_memory().unwrap();
        let err = cmd(&mut store, &add_cmd("sanic/zone#1", "rings")).unwrap_err();
        assert!(
            err.to_string().contains("doesn't know your GitHub login"),
            "{err}"
        );
        let err = cmd(&mut store, &add_cmd("sanic#1", "rings")).unwrap_err();
        assert!(
            err.to_string().contains("isn't a pull request URL"),
            "{err}"
        );
    }
}
