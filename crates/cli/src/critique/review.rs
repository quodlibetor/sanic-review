//! The review whose agent is asked, whoever ran it: its record in a store, and
//! the files of its run.

use std::path::{Path, PathBuf};

use color_eyre::eyre::{Result, eyre};
use sanic_core::{config::Effort, run::QueuedRun};
use sanic_store::{Draft, ReviewRun, RunContext, Store};

use super::{Failure, session::Material};

pub struct Review {
    pub run: QueuedRun,
    pub record: ReviewRun,
    pub drafts: Vec<Draft>,
    pub context: RunContext,
    pub session: Option<String>,
    pub material: Material,
    /// Its agent's system prompt, if it got one.
    pub system_prompt: Option<String>,
}

impl Review {
    /// Reads `run` from `store` and its files in `data_dir`. Its session is
    /// `session`, or for one that ended without one on record, the last it
    /// had.
    pub fn read(
        store: &Store,
        data_dir: &Path,
        run: QueuedRun,
        session: Option<String>,
    ) -> Result<Self> {
        let runs = store.review_runs(&run.request.key)?;
        let record = runs.into_iter().find(|r| r.id == run.id);
        let record = record.ok_or_else(|| eyre!("run {} is gone", run.id))?;
        let dirs: Vec<PathBuf> = std::iter::once(run.id)
            .chain(run.lineage.iter().copied())
            .map(|id| data_dir.join("runs").join(id.to_string()))
            .collect();
        let material = Material::read(&dirs)?;
        let last = || {
            let mut own = material.own.iter().rev();
            own.find_map(|t| t.session_id()).map(str::to_owned)
        };
        Ok(Self {
            drafts: store.drafts(run.id)?,
            context: store.run_context(run.id)?,
            session: session.or_else(last),
            system_prompt: std::fs::read_to_string(dirs[0].join("system.md")).ok(),
            run,
            record,
            material,
        })
    }

    /// The effort it ran at, if it's known.
    pub fn effort(&self, profiles: Option<Effort>) -> Effort {
        self.record.effort.or(profiles).unwrap_or_default()
    }
}

/// Finds run `id` in your `serve`'s data directory, `data_dir`, which is only
/// read, and says whether it's known to have had a chat.
pub fn past(data_dir: &Path, id: i64) -> Result<(Review, bool), Failure> {
    let refused = |why: String| Failure::Refused(format!("run {id}: {why}"));
    let db = data_dir.join("state.db");
    if !db.exists() {
        return Err(refused(format!("there's no database at {}", db.display())));
    }
    let store = Store::open_untouched(&db).map_err(|err| {
        refused(format!(
            "{err}. Critique its PR's URL instead, or use a build of the version that `serve` runs"
        ))
    })?;
    let Some(run) = store.run(id)? else {
        return Err(refused("there's no such run".into()));
    };
    if ["queued", "running"].contains(&run.status.as_str()) {
        return Err(refused(format!("it's still {}", run.status)));
    }
    let Some(session) = store.session_run(id)? else {
        return Err(refused("it has no session to ask".into()));
    };
    let review = Review::read(
        &store,
        data_dir,
        session.run,
        Some(session.session_id.clone()),
    )?;
    let missing = |what| refused(format!("its {what} is gone, which the question needs"));
    if review.system_prompt.is_none() {
        return Err(missing("system prompt"));
    }
    if review.material.session(&session.session_id).is_none() {
        return Err(missing("transcript"));
    }
    // One whose agent couldn't ask for repositories isn't on record.
    let config = data_dir.join("runs").join(id.to_string()).join("chat.json");
    let chatted = store.had_chat(id)? || config.exists();
    Ok((review, chatted))
}
