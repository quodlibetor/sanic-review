//! Commands on one PR, for when the TUI isn't in use: `archive` and
//! `unarchive` (the TUI's `x`) and `review` (its `r`). They write the store
//! directly, so they work while `serve` runs.

use std::path::PathBuf;

use clap::builder::{PossibleValuesParser, TypedValueParser};
use color_eyre::{
    Section,
    eyre::{Result, WrapErr, eyre},
};
use sanic_core::{
    config::{Effort, default_data_dir},
    hold::{CLAUDE_HOLD_WHY, Shown},
    pr::PrKey,
};
use sanic_store::Store;

use crate::consent;

#[derive(Debug, clap::Args)]
pub struct PrArgs {
    /// The PR, as its github.com URL.
    url: String,

    /// Where the database lives; defaults to ~/.local/share/sanic-review.
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub struct ReviewArgs {
    #[command(flatten)]
    pr: PrArgs,

    /// How hard the agent thinks on this review, rather than its profile's
    /// `effort`.
    #[arg(long, value_parser = PossibleValuesParser::new(Effort::NAMES)
        .try_map(|s| s.parse::<Effort>().map_err(|e| e.to_string())))]
    effort: Option<Effort>,

    /// If the PR is held for its `.claude` changes, start past the warning that
    /// this prints without asking.
    #[arg(long)]
    past_hold: bool,
}

impl PrArgs {
    fn open(&self) -> Result<(PrKey, Store)> {
        let (key, store, _) = self.open_in()?;
        Ok((key, store))
    }

    /// As [`PrArgs::open`], with the data dir.
    fn open_in(&self) -> Result<(PrKey, Store, PathBuf)> {
        let key = PrKey::parse_url(&self.url)?;
        let data_dir = match &self.data_dir {
            Some(dir) => dir.clone(),
            None => default_data_dir()?,
        };
        let store = Store::open(&data_dir.join("state.db"))?;
        Ok((key, store, data_dir))
    }
}

fn not_tracked(key: &PrKey) -> color_eyre::Report {
    eyre!("{} isn't tracked", key.url()).suggestion(
        "`serve` tracks open PRs in watched repos that request your review or involve \
         you; try again once it shows up",
    )
}

/// Asks the running `serve` to review the PR now: its held review under
/// manual reviews, or else a full review of its current head. `serve`
/// picks the request up within a few seconds, or when it next starts. If it's
/// held for `.claude`, this warns of what for and asks you first, and it's started
/// past that alone.
pub fn review(args: &ReviewArgs) -> Result<()> {
    let (key, store) = args.pr.open()?;
    if store.pr_summary(&key)?.is_none() {
        return Err(not_tracked(&key));
    }
    let hold = store.claude_hold(&key)?;
    if let Some(hold) = hold.as_ref().filter(|hold| hold.warns()) {
        let found = hold.paths().join("; ");
        eprintln!(
            "warning: {} is held for .claude ({found}). {CLAUDE_HOLD_WHY}",
            key.url()
        );
        consent::past_hold(args.past_hold, "Start its review anyway?")?;
    }
    store
        .request_start(&key, args.effort, &Shown::of(hold.as_ref()))
        .wrap_err_with(|| format!("asking for a review of {}", key.url()))?;
    println!("asked serve to review {}", key.url());
    Ok(())
}

pub fn archive(args: &PrArgs, archived: bool) -> Result<()> {
    let (key, mut store, data_dir) = args.open_in()?;
    // `serve` records who you are; without it no label can exist, so nothing
    // needs to know whether the PR is yours.
    let me = store.viewer()?.unwrap_or_default();
    let set = store
        .set_archived(&key, archived, &me)
        .wrap_err_with(|| format!("updating {}", key.url()))?;
    if !set {
        return Err(not_tracked(&key));
    }
    if archived {
        sanic_web::prune_pr(&data_dir, &key)
            .wrap_err_with(|| format!("pruning what the dashboard kept for {}", key.url()))?;
    }
    let done = if archived { "archived" } else { "unarchived" };
    println!("{done} {}", key.url());
    Ok(())
}
