//! What chats may have. Unlike a run, a chat isn't `serve`'s own: it can have
//! begun before `serve` did, and go on after it. So nothing is kept here that
//! can't be worked out again from the config, the store and the chat's files.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use color_eyre::eyre::{Result, eyre};
use sanic_core::{run::Lost, run::QueuedRun};
use sanic_github::ApiError;
use sanic_runner::{
    chat::worktree_path,
    extra::Owner,
    mirror::Mirrors,
    place::Place,
    prompt::{CHECKOUT_REPO, DEPENDENCY_SOURCE},
    review::{GivenBack, RunSettings},
};
use sanic_store::{Asker, OpenChat, SessionCheckout};
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use super::{Access, Grant, Had, Kept, Refusal, Terms, Wanted, lock};
use crate::mcp::chats::{self, Whose};

/// How often it's looked at whether a chat with a call in progress is still
/// open.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// How often what crashed chats left is looked for.
const SWEEP_EVERY: Duration = Duration::from_mins(10);

/// The settings a run of the profile with this name would have now.
pub type Settings = Box<dyn Fn(&str) -> Result<RunSettings> + Send + Sync>;

fn over() -> Refusal {
    Refusal::new(
        "chat_over",
        "This chat has ended, so it gets nothing more. The reviewer can start another.",
    )
}

fn failed(what: &str, err: &color_eyre::Report) -> Refusal {
    warn!("{what} failed: {err:?}");
    Refusal::new(
        "chat_unavailable",
        "sanic-review couldn't look this chat up; its log says why. Try again later.",
    )
}

impl Access {
    /// Lets chats call the tools, each by the `settings` of its run's profile.
    pub fn let_chats_ask(&self, settings: Settings) {
        let _ = self.settings.set(settings);
    }

    /// Answers chat `id`'s call of `tool`.
    pub(super) async fn chat_call(
        &self,
        id: i64,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, Refusal> {
        self.open_chat(id)?;
        let _busy = chats::in_use(&self.data_dir, id).ok_or_else(over)?;
        // Again, as it may have ended before its files were held.
        let chat = self.open_chat(id)?;
        if tool == DEPENDENCY_SOURCE {
            return Err(Refusal::new(
                "not_in_this_chat",
                "Only a review gets the source of packages, not a chat with it.",
            ));
        }
        // By what `sanic-review chat` recorded as it began, not by what the
        // bridge says.
        if chat.allow_edits && tool == CHECKOUT_REPO {
            return Err(Refusal::new(
                "not_in_this_chat",
                "This chat may edit files, so it gets no checkouts, which it could edit too. It \
                 can search. The reviewer can start a chat without `--allow-edits`.",
            ));
        }
        let grant = self.chat_grant(&chat)?;
        tokio::select! {
            answer = self.answer(&grant, tool, arguments) => answer,
            refusal = self.until_over(id) => Err(refusal),
        }
    }

    fn open_chat(&self, id: i64) -> Result<OpenChat, Refusal> {
        let chat = lock(&self.store).chat(id);
        let chat = chat.map_err(|err| failed("looking a chat up", &err))?;
        let chat = chat.ok_or_else(over)?;
        if chats::is_open(&self.data_dir, &chat) {
            return Ok(chat);
        }
        // So that nothing put at its worktree's path opens it again. Someone
        // who has the place is still making that, or has ended the chat.
        if chat.printed
            && !chats::ended(&self.data_dir, chat.id)
            && let Ok(Some(_place)) = Place::take(&self.data_dir, chat.worktree_run)
            && !chats::is_open(&self.data_dir, &chat)
            && let Err(err) = chats::end(&self.data_dir, chat.id)
        {
            warn!("ending a chat failed: {err:?}");
        }
        Err(over())
    }

    async fn until_over(&self, id: i64) -> Refusal {
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            if let Err(refusal) = self.open_chat(id) {
                return refusal;
            }
        }
    }

    /// What `chat` may have by the config as it is now.
    fn chat_grant(&self, chat: &OpenChat) -> Result<Grant, Refusal> {
        let session = lock(&self.store).session_run(chat.run);
        let session = session.map_err(|err| failed("looking a chat's run up", &err))?;
        let run = session.ok_or_else(over)?.run;
        let settings = self.settings.get().ok_or_else(over)?;
        let off = |message| Refusal::new("not_configured", message);
        let settings = settings(&run.request.profile).map_err(|err| {
            info!(url = %run.request.key.url(), "a chat's call was refused: {err}");
            off("The profile that this review ran under is no longer configured.")
        })?;
        let mut terms = Terms::of(&run, settings.profile.reach.clone(), &settings);
        // Only those that its session is on record as having had, and none for
        // an agent that may edit the checkout.
        let given = lock(&self.store).given_data_tools(chat.run);
        let given = given.map_err(|err| failed("reading a chat's data tools", &err))?;
        (terms.data_tools).retain(|tool| !chat.allow_edits && given.contains(&tool.name));
        let kept = self
            .chat_kept(chat)
            .map_err(|err| failed("reading what a chat has", &err))?;
        Ok(Grant {
            by: Asker {
                run: chat.run,
                chat: Some(chat.id),
            },
            terms,
            kept,
        })
    }

    /// What `chat` has had: as remembered, or by its record if this `serve`
    /// started since.
    fn chat_kept(&self, chat: &OpenChat) -> Result<Arc<Kept>> {
        let mut chats = lock(&self.chats);
        if let Some((id, kept)) = chats.get(&chat.run)
            && *id == chat.id
        {
            return Ok(Arc::clone(kept));
        }
        let (asked, searches, data) = {
            let store = lock(&self.store);
            let mut asked = store.run_checkouts(chat.run)?;
            asked.retain(|asked| asked.chat == Some(chat.id));
            let searches = store.run_searches(chat.run)?.into_iter();
            let searches: Vec<_> = searches.filter(|s| s.chat == Some(chat.id)).collect();
            let data = store.run_data_calls(chat.run)?.into_iter();
            let data = data.filter(|call| call.chat == Some(chat.id)).count();
            (asked, searches, data)
        };
        let kept = Kept::default();
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let calls = asked.iter().filter(|asked| !asked.given_back).count() + searches.len();
        kept.calls.store(count(calls), Ordering::SeqCst);
        kept.data.calls.store(count(data), Ordering::SeqCst);
        let made = searches.iter().filter(|s| s.error.is_none()).count();
        kept.searches.store(count(made), Ordering::SeqCst);
        let owner = Owner::Chat(chat.run);
        for asked in asked {
            let repo = asked.reference.repo;
            let Some(at) = asked.reference.at else {
                continue;
            };
            if !asked.given_back {
                lock(&kept.checkouts).insert((repo.clone(), at.commit.clone()));
            }
            // It's never made again where the agent may be reading it.
            let path = self.extras.path(owner, &repo, &at.commit);
            if !asked.landed || !path.is_dir() {
                continue;
            }
            let diff = asked.pr.zip(asked.base).map(|(pr, base)| {
                let path = self.extras.diff_path(owner, &repo, pr, &at.commit, &base);
                (base, path)
            });
            lock(&kept.had).push(Had {
                wanted: Wanted { repo, pr: asked.pr },
                at,
                path,
                diff,
                about: json!({}),
            });
        }
        let kept = Arc::new(kept);
        chats.insert(chat.run, (chat.id, Arc::clone(&kept)));
        Ok(kept)
    }

    /// Gives `chat`'s agent, which hasn't started, what its session `had`, at
    /// the commits it had, by [`Access::give_back`]'s rules. What it may no
    /// longer have it isn't given, and is named beside that: the session may
    /// quote it, but only you read a chat.
    ///
    /// # Errors
    ///
    /// GitHub didn't say what it may have, so it has nothing.
    pub async fn give_chat_back(
        &self,
        chat: &OpenChat,
        terms: Terms,
        had: &[SessionCheckout],
    ) -> Result<(Vec<GivenBack>, Option<Lost>), ApiError> {
        let grant = Grant {
            by: Asker {
                run: chat.run,
                chat: Some(chat.id),
            },
            terms,
            kept: Arc::default(),
        };
        self.back(&grant, had, false, true).await
    }

    /// Removes what chats that are over left. For the `serve` that has the
    /// socket.
    pub async fn sweep_chats(&self) {
        if let Err(err) = self.try_sweep_chats().await {
            warn!("cleaning up after chats failed: {err:?}");
        }
    }

    /// Sweeps now and then, for as long as this is polled.
    pub async fn tend_chats(&self) {
        loop {
            tokio::time::sleep(SWEEP_EVERY).await;
            self.sweep_chats().await;
        }
    }

    async fn try_sweep_chats(&self) -> Result<()> {
        let open = lock(&self.store).open_chats()?;
        lock(&self.told_kept).retain(|told| open.iter().any(|chat| chat.id == *told));
        // One that can't be cleaned up after doesn't keep the rest.
        for chat in open {
            if let Err(err) = self.sweep_chat(&chat).await {
                self.not_swept(chat.run, &err);
            }
        }
        // What's in none's name any more.
        for owner in self.extras.owners() {
            let Owner::Chat(run) = owner else { continue };
            if let Err(err) = self.sweep_unnamed(run).await {
                self.not_swept(run, &err);
            }
        }
        Ok(())
    }

    fn not_swept(&self, run: i64, err: &color_eyre::Report) {
        let run = lock(&self.store).session_run(run).ok().flatten();
        let url = run.map(|session| session.run.request.key.url());
        warn!(url, "cleaning up after a chat failed: {err:?}");
    }

    /// Removes what chats with `run` checked out, if none is on record.
    async fn sweep_unnamed(&self, run: i64) -> Result<()> {
        let session = lock(&self.store).session_run(run)?;
        let worktree_run = session.map_or(run, |session| session.run.worktree_run());
        let Some(_place) = Place::take(&self.data_dir, worktree_run)? else {
            return Ok(());
        };
        let open = lock(&self.store).open_chats()?;
        if !open.iter().any(|chat| chat.run == run) {
            self.extras.remove(Owner::Chat(run)).await;
        }
        Ok(())
    }

    /// Removes what `listed`, a chat that was open when it was looked up, left
    /// if it's over.
    pub(in crate::mcp) async fn sweep_chat(&self, listed: &OpenChat) -> Result<()> {
        if chats::is_open(&self.data_dir, listed) {
            return Ok(());
        }
        let Some(_place) = Place::take(&self.data_dir, listed.worktree_run)? else {
            return Ok(());
        };
        // Only now is it settled whose the files there are: another chat may
        // have come since.
        let Some(chat) = lock(&self.store).chat(listed.id)? else {
            return Ok(());
        };
        if chats::is_open(&self.data_dir, &chat) {
            return Ok(());
        }
        chats::end(&self.data_dir, chat.id)?;
        // Its `claude` can outlive `sanic-review chat`, and then still reads
        // them. It gets nothing new.
        let Some(_unused) = chats::unused(&self.data_dir, chat.id, Duration::ZERO).await? else {
            return Ok(());
        };
        let run = lock(&self.store).session_run(chat.run)?;
        self.extras.remove(Owner::Chat(chat.run)).await;
        let path = worktree_path(&self.data_dir, chat.worktree_run);
        let whose = chats::whose_worktree(&self.data_dir, &chat);
        if whose == Whose::Unknown && path.exists() {
            // It stays on record, for `--cleanup` and the next look.
            let url = run.map(|session| session.run.request.key.url());
            let why = format!(
                "keeping {}: it may be that of a chat that began after the one that's over, with \
                 edits. If you need nothing there, `sanic-review chat --cleanup {}` removes it",
                path.display(),
                chat.run
            );
            if lock(&self.told_kept).insert(chat.id) {
                warn!(url, "{why}");
            } else {
                debug!(url, "{why}");
            }
            return Ok(());
        }
        let worktree = (whose == Whose::Own)
            .then_some(path)
            .filter(|worktree| worktree.exists());
        if let (Some(run), Some(worktree)) = (run, &worktree) {
            info!(url = %run.run.request.key.url(), "removing what a chat that's over left");
            Mirrors::in_data_dir(&self.data_dir)
                .remove_worktree(&run.run.request.key.repo, worktree)
                .await;
        }
        // Last, so that one cut short, or that failed, is found again.
        let extra = self.extras.dir(Owner::Chat(chat.run));
        for left in worktree.into_iter().chain([extra]) {
            if left.exists() {
                return Err(eyre!("{} couldn't be removed", left.display()));
            }
        }
        lock(&self.store).close_chat(chat.id)?;
        chats::forget(&self.data_dir, chat.id);
        Ok(())
    }
}

impl Terms {
    /// What `run` may have with `settings`, whose profile reaches `reach`
    /// before the PR's visibility narrows it.
    pub fn of(run: &QueuedRun, reach: sanic_core::config::Reach, settings: &RunSettings) -> Self {
        let profile = &settings.profile;
        Self {
            key: run.request.key.clone(),
            repositories: profile.agent_github,
            data_tools: profile.data_tools.clone(),
            reach,
            private_from_public: settings.profile.private_reach_from_public,
            trusted_bases: settings.profile.trusted_bases.clone(),
            references: [&profile.reference_repos[..], &profile.withheld].concat(),
            dependency_source: profile.dependency_source,
            head_sha: run.request.head_sha.clone(),
            base_sha: run.request.base_sha.clone(),
            git_url: settings.git_url.clone(),
            timeout: settings.timeout,
        }
    }
}
