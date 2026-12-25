//! `sanic-review labels import`: pr-roundup's tags as groups of your PRs.

use std::{fmt::Write as _, path::Path};

use color_eyre::eyre::{Result, WrapErr};
use sanic_core::{
    config::Config,
    label::LabelName,
    pr::{PrKey, is_login},
};
use sanic_github::{ApiError, PrFetch};
use sanic_store::{
    Label, LabelKind, LabelPin, MAX_MINE_PINNED, MineImport, ReadPr, RoundupTag, Store,
    read_roundup_tags,
};

use crate::{
    intake::closed_as,
    labels::Reader,
    poll::{GithubApi, profile_for, read_summaries},
};

/// What the import did, in the words it prints.
#[derive(Default)]
struct Report {
    out: String,
    /// PRs that joined but aren't polled for their group.
    over_cap: usize,
    /// PRs GitHub couldn't be asked about, which another run may add.
    unread: usize,
}

impl Report {
    fn line(&mut self, line: std::fmt::Arguments<'_>) {
        let _ = writeln!(self.out, "{line}");
    }

    fn skipped(&mut self, key: &PrKey, why: std::fmt::Arguments<'_>) {
        self.line(format_args!("Skipped {}: {why}.", key.url()));
    }

    fn other_kind(&mut self, key: &PrKey, label: &Label) {
        self.skipped(
            key,
            format_args!("\"{}\" is a group of PRs you review", label.name),
        );
    }
}

/// Adds each PR tagged in the pr-roundup database at `path` to the group of
/// your PRs named as its tag, creating the group if no open one has the
/// name. Only a PR that's yours, as GitHub says, and that a profile covers
/// joins, however it ended; one already in a group stays there. Each PR is
/// added by itself, without its stack, whose members have tags of their
/// own. Returns what it did, PR by PR.
pub(crate) async fn import<G: GithubApi>(
    store: &mut Store,
    path: &Path,
    me: &str,
    reader: impl FnOnce() -> Result<Reader<G>>,
) -> Result<String> {
    let mut report = Report::default();
    let mut wanted: Vec<(LabelName, PrKey)> = Vec::new();
    for RoundupTag { tag, key } in read_roundup_tags(path)? {
        if let Some(now) = store.membership(&key)? {
            report.line(format_args!("Left {} in \"{}\".", key.url(), now.name));
            continue;
        }
        let name = match LabelName::parse(&tag) {
            Ok(name) => name,
            Err(why) => {
                report.skipped(
                    &key,
                    format_args!("its tag {tag:?} can't name a group: {why}"),
                );
                continue;
            }
        };
        if let Some(label) = store.label_named(&name)?
            && label.kind != LabelKind::Mine
        {
            report.other_kind(&key, &label);
            continue;
        }
        wanted.push((name, key));
    }
    if wanted.is_empty() {
        report.line(format_args!("Nothing to import."));
        return Ok(report.out);
    }

    let Reader { github, config } = reader().wrap_err("nothing was imported")?;
    let keys: Vec<PrKey> = wanted.iter().map(|(_, key)| key.clone()).collect();
    let fetched = read_summaries(&github, &config, me, &keys).await;
    for ((name, key), fetched) in wanted.iter().zip(fetched) {
        add_one(store, (&config, me), (name, key), fetched, &mut report)?;
    }
    if report.over_cap > 0 {
        let over = report.over_cap;
        report.line(format_args!(
            "{over} not polled: over the {MAX_MINE_PINNED}-PR cap of groups of your PRs."
        ));
    }
    if report.unread > 0 {
        let unread = report.unread;
        report.line(format_args!(
            "{unread} couldn't be read from GitHub: run the import again to add them."
        ));
    }
    Ok(report.out)
}

/// Adds the PR `key`, as `fetched` from GitHub, to the group `name`, or
/// reports why not.
fn add_one(
    store: &mut Store,
    (config, me): (&Config, &str),
    (name, key): (&LabelName, &PrKey),
    fetched: Result<PrFetch, ApiError>,
    report: &mut Report,
) -> Result<()> {
    let (snapshot, closed) = match fetched {
        Ok(PrFetch::Open(snapshot)) => (snapshot, None),
        Ok(PrFetch::Closed { merged, snapshot }) => (snapshot, Some(closed_as(merged))),
        Ok(PrFetch::NotVisible) => {
            report.skipped(key, format_args!("GitHub doesn't show it to your token"));
            return Ok(());
        }
        Err(err) => {
            report.unread += 1;
            report.skipped(key, format_args!("{}", words(&err)));
            return Ok(());
        }
    };
    if !is_login(&snapshot.author, me) {
        report.skipped(key, format_args!("it's by {}, not you", snapshot.author));
        return Ok(());
    }
    let Some(profile) = profile_for(config, &snapshot, closed.is_some()) else {
        report.skipped(key, format_args!("no profile in your config covers it"));
        return Ok(());
    };
    let read = ReadPr {
        snapshot: &snapshot,
        closed,
        profile: &profile,
    };
    // It looks again: a running `serve` may have written while GitHub was read.
    let (created, pinned) = match store.import_mine(&read, name, me)? {
        MineImport::Added { created, pinned } => (created, pinned),
        MineImport::Grouped(now) => {
            report.line(format_args!("Left {} in \"{now}\".", key.url()));
            return Ok(());
        }
        MineImport::OtherKind(label) => {
            report.other_kind(key, &label);
            return Ok(());
        }
    };
    if created {
        report.line(format_args!("Created \"{name}\", a group of your PRs."));
    }
    if pinned == LabelPin::OverCap {
        report.over_cap += 1;
    }
    let ended = closed.map_or(String::new(), |how| format!(", {}", how.as_str()));
    report.line(format_args!("Added {} to \"{name}\"{ended}.", key.url()));
    Ok(())
}

/// `err` on one line.
fn words(err: &ApiError) -> String {
    match err {
        ApiError::Other(report) => report.to_string(),
        halt => halt.to_string(),
    }
}
