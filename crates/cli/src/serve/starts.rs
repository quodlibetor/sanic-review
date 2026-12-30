//! Every way an agent starts on a PR, crossed with everything that can change
//! about its `.claude` between your asking and the start: none starts past
//! something you weren't shown, and none that you let go is held back.

use std::{collections::BTreeSet, sync::MutexGuard};

use sanic_core::{
    hold::{Finding, Shown},
    pr::PrSnapshot,
};
use tempfile::TempDir;
use tokio::sync::mpsc;

use super::{tests::pr_snapshot, *};
use crate::{
    chat,
    work::tests::{begins, claimed, config},
};

const OWN: &str = ".claude/own.md";
const BENEATH: &str = ".claude/beneath.md";
const LATER: &str = ".claude/later.md";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// Its review as the scheduler queues it, for a request, a push or a
    /// listed author's PR nobody asked you about.
    Automatic,
    /// Review now, the TUI's `r` or `sanic-review review`, past their warning.
    ByHand,
    /// Review all left, or in place of a review of a head that moved on.
    AllLeft,
    /// The Agent card, or a draft's note.
    Revision {
        draft: bool,
    },
    Chat,
}

/// What a check of the head comes to, before anything changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Before {
    Clean,
    Own,
    Beneath,
    Fails,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Nothing,
    /// Another head of the PR showed it, say.
    Found,
    CheckFails,
    Base,
    /// Onto one that has more.
    BaseWithMore,
    TrustGained,
    TrustLost,
    /// With more on the branch by then.
    TrustLostWithMore,
    Restart,
    BaseThenRestart,
}

/// When it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    /// While its review waits for a slot.
    Queued,
    /// Once it's the worker's, but fetches what the agent will read.
    Fetching,
}

#[derive(Debug, Clone, Copy)]
struct Case {
    way: Way,
    before: Before,
    change: Change,
    when: When,
    manual: bool,
}

/// What there is to find now.
struct Truth {
    own: Vec<&'static str>,
    beneath: Vec<&'static str>,
    fails: bool,
    trusted: bool,
}

impl Truth {
    fn findings(&self) -> Vec<Finding> {
        let beneath = self.beneath.iter().filter(|_| !self.trusted);
        self.own
            .iter()
            .map(|path| Finding::Path((*path).into()))
            .chain(beneath.map(|path| Finding::Beneath(Box::new(Finding::Path((*path).into())))))
            .collect()
    }
}

/// `serve`, as far as a start goes through it.
struct World {
    dir: TempDir,
    snap: PrSnapshot,
    store: Arc<Mutex<Store>>,
    truth: Truth,
    manual: watch::Sender<ManualReviews>,
    config: Config,
    live: Live,
    /// Those of a review the worker was handed, which wait for a slot.
    jobs: Vec<Job>,
}

/// What a restart begins anew.
struct Live {
    worker: Arc<Worker>,
    runs: mpsc::UnboundedSender<QueuedRun>,
    by_hand: mpsc::UnboundedSender<QueuedRun>,
    starter: Starter,
    jobs: mpsc::UnboundedReceiver<Job>,
    checks: mpsc::UnboundedReceiver<QueuedRun>,
    hold: tokio::task::JoinHandle<()>,
}

impl Live {
    fn start(
        dir: &TempDir,
        store: &Arc<Mutex<Store>>,
        config: &Config,
        manual: &watch::Sender<ManualReviews>,
    ) -> Self {
        let worker = Arc::new(Worker::new(dir.path(), Arc::clone(store), config, "me"));
        let (runs, runs_rx) = mpsc::unbounded_channel();
        let (by_hand, by_hand_rx) = mpsc::unbounded_channel();
        let (checks, checks_rx) = mpsc::unbounded_channel();
        let (jobs, jobs_rx) = mpsc::unbounded_channel();
        let inputs = Inputs {
            runs: runs_rx,
            started: by_hand_rx,
            manual: manual.subscribe(),
            store: Arc::clone(store),
            checks: checks.clone(),
        };
        let starter = Starter {
            manual: manual.subscribe(),
            start: by_hand.clone(),
            checks,
            runs: runs.clone(),
            skips: watch::channel(SkipRules::default()).1,
        };
        Self {
            worker,
            runs,
            by_hand,
            starter,
            jobs: jobs_rx,
            checks: checks_rx,
            hold: tokio::spawn(hold(inputs, jobs)),
        }
    }
}

impl World {
    fn new(case: Case) -> Self {
        let dir = TempDir::new().unwrap();
        let mut snap = pr_snapshot(&super::tests::key());
        snap.base_ref = Some("lower".into());
        // Only a chat opens it by its path.
        let store = if case.way == Way::Chat {
            Store::open(&dir.path().join("state.db")).unwrap()
        } else {
            Store::open_in_memory().unwrap()
        };
        let store = Arc::new(Mutex::new(store));
        let manual = watch::Sender::new(ManualReviews::runner(case.manual));
        let mut config = config(1, "p");
        config.runner.manual_reviews = case.manual;
        let live = Live::start(&dir, &store, &config, &manual);
        let one = |path, when| {
            if case.before == when {
                vec![path]
            } else {
                vec![]
            }
        };
        let truth = Truth {
            own: one(OWN, Before::Own),
            beneath: one(BENEATH, Before::Beneath),
            fails: case.before == Before::Fails,
            trusted: matches!(case.change, Change::TrustLost | Change::TrustLostWithMore),
        };
        let world = Self {
            dir,
            snap,
            store,
            truth,
            manual,
            config,
            live,
            jobs: Vec::new(),
        };
        world.trust();
        world.record();
        world
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap()
    }

    fn record(&self) {
        let recorded = self.store().record_whole(&self.snap, "me", "p", &[]);
        recorded.unwrap();
    }

    fn trust(&self) {
        let lower = ("p".to_owned(), "lower".to_owned());
        let trust: BTreeSet<_> = self.truth.trusted.then_some(lower).into_iter().collect();
        self.store().trust_bases("me", &trust).unwrap();
    }

    /// What the checker records of `run`'s head.
    fn check(&self, run: &QueuedRun) {
        let findings = self.truth.findings();
        let check = if self.truth.fails {
            Err("no answer")
        } else {
            Ok(&findings[..])
        };
        let req = &run.request;
        self.store()
            .record_check(&req.key, &req.base_sha, &req.head_sha, check)
            .unwrap();
    }

    /// Lets the checker and the hold do all they have to.
    async fn settle(&mut self) {
        for _ in 0..5 {
            send_rechecks(&self.store, &self.live.runs);
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            while let Ok(run) = self.live.checks.try_recv() {
                self.check(&run);
                // One that failed isn't handed back.
                let queued = self.store().queued_review(&run.request.key).unwrap();
                if let Some(queued) = queued.filter(|_| !self.truth.fails) {
                    self.live.runs.send(queued).unwrap();
                }
            }
            while let Ok(job) = self.live.jobs.try_recv() {
                self.jobs.push(job);
            }
        }
    }

    /// What the worker takes next, if it may.
    fn claim(&mut self) -> Option<QueuedRun> {
        for job in std::mem::take(&mut self.jobs) {
            if !job.automatic && claimed(&self.live.worker, &job) {
                return Some(job.run);
            }
        }
        let manual = self.manual.borrow().clone();
        self.store()
            .claim_next(|profile, author| manual.holds(profile, author))
            .unwrap()
    }

    async fn restart(&mut self) {
        self.live.hold.abort();
        self.jobs.clear();
        self.live = Live::start(&self.dir, &self.store, &self.config, &self.manual);
        let manual = self.manual.borrow().clone();
        resume_queued(
            &self.store,
            &self.config,
            &manual,
            &SkipRules::default(),
            "me",
            &self.live.runs,
        )
        .unwrap();
        self.settle().await;
    }

    async fn change(&mut self, change: Change) {
        let key = self.snap.key.clone();
        match change {
            Change::Nothing | Change::Restart => {}
            Change::Found => {
                self.truth.own.push(LATER);
                let (base, found) = (&self.snap.base_sha, [Finding::Path(LATER.into())]);
                self.store()
                    .record_own_findings(&key, base, "h1", &found)
                    .unwrap();
            }
            Change::CheckFails => {
                self.truth.fails = true;
                let base = &self.snap.base_sha;
                self.store()
                    .record_check(&key, base, "h1", Err("no answer"))
                    .unwrap();
            }
            Change::Base | Change::BaseWithMore | Change::BaseThenRestart => {
                if change == Change::BaseWithMore {
                    self.truth.beneath.push(LATER);
                }
                self.snap.base_sha = "b2".into();
                self.record();
            }
            Change::TrustGained | Change::TrustLost | Change::TrustLostWithMore => {
                if change == Change::TrustLostWithMore {
                    self.truth.beneath.push(LATER);
                }
                self.truth.trusted = change == Change::TrustGained;
                self.trust();
            }
        }
        if matches!(change, Change::Restart | Change::BaseThenRestart) {
            self.restart().await;
        }
        self.settle().await;
    }

    /// The review of the head, with a session to go on in, and one draft.
    fn reviewed(&self) -> QueuedRun {
        let mut store = self.store();
        let request = store.review_request(&self.snap.key).unwrap().unwrap();
        let run = store.queue_review(&request).unwrap().unwrap();
        assert!(store.claim_run(run.id).unwrap());
        let result = sanic_core::run::ReviewResult {
            summary: "s".into(),
            summary_note: None,
            verdict: sanic_core::run::Verdict::None,
            comments: vec![],
            session_id: Some("sess".into()),
            transcript_path: "t".into(),
            resumed_from: None,
        };
        store.finish_review(run.id, &result).unwrap();
        run
    }

    /// Asks for `way`, and returns what its warning showed.
    fn ask(&self, way: Way) -> Shown {
        let key = &self.snap.key;
        match way {
            Way::ByHand => {
                let shown = Shown::of(self.store().claude_hold(key).unwrap().as_ref());
                let past = Start::Past(&shown);
                review_now(key, None, past, &self.store, &self.live.starter);
                shown
            }
            Way::AllLeft => {
                let how = Start::WhenChecked;
                review_now(key, None, how, &self.store, &self.live.starter);
                Shown::default()
            }
            Way::Automatic | Way::Revision { .. } | Way::Chat => Shown::default(),
        }
    }
}

/// Whether an agent starts in `case`, and past what you were shown.
async fn starts(case: Case) -> (bool, Shown, World) {
    let mut world = World::new(case);
    if matches!(case.way, Way::Revision { .. } | Way::Chat) {
        return starts_again(case, world).await;
    }
    let request = {
        let store = world.store();
        store.review_request(&world.snap.key).unwrap().unwrap()
    };
    let run = world.store().queue_review(&request).unwrap().unwrap();
    world.live.runs.send(run).unwrap();
    world.settle().await;
    let shown = world.ask(case.way);
    world.settle().await;
    let mut taken = None;
    if case.when == When::Fetching {
        taken = world.claim();
    }
    world.change(case.change).await;
    if matches!(case.change, Change::Restart | Change::BaseThenRestart) {
        taken = None;
    }
    // Each time it's sent back it may start only once it's checked again.
    for _ in 0..4 {
        let Some(run) = taken.take().or_else(|| world.claim()) else {
            return (false, shown, world);
        };
        if begins(&world.live.worker, &run) {
            return (true, shown, world);
        }
        world.settle().await;
    }
    panic!("it's sent back for ever: {case:?}");
}

/// [`starts`], on the commit a review was of.
async fn starts_again(case: Case, mut world: World) -> (bool, Shown, World) {
    let source = world.reviewed();
    world.check(&source);
    let hold = world.store().run_claude_hold(&source).unwrap();
    let shown = Shown::of_run(hold.as_ref());
    let Way::Revision { draft } = case.way else {
        let paths = chat::Paths {
            config: world.dir.path().join("config.toml"),
            data_dir: world.dir.path().to_owned(),
        };
        let first = chat::warn_of_claude(&paths, &source, None, false, async || Ok(()))
            .await
            .unwrap();
        assert_eq!(first, shown);
        world.change(case.change).await;
        let no = async || Err(eyre!("asked again"));
        let started = chat::warn_of_claude(&paths, &source, Some(first), false, no)
            .await
            .is_ok();
        return (started, shown, world);
    };
    let draft = draft.then(|| world.store().drafts(source.id).unwrap()[0].id);
    let ask = |world: &World| {
        let (store, dir, started) = (&world.store, world.dir.path(), &world.live.by_hand);
        regenerate(store, dir, started, (source.id, draft), "terser", &shown).unwrap()
    };
    if case.when == When::Queued {
        // The card is older than the change.
        world.change(case.change).await;
        if ask(&world).is_err() {
            return (false, shown, world);
        }
        world.settle().await;
        let run = world.claim().unwrap();
        // Refused as it's asked for, not once it's begun.
        assert!(
            begins(&world.live.worker, &run),
            "it wasn't refused: {case:?}"
        );
        return (true, shown, world);
    }
    ask(&world).unwrap();
    world.settle().await;
    let run = world.claim().unwrap();
    world.change(case.change).await;
    let over = matches!(case.change, Change::Restart | Change::BaseThenRestart);
    let started = !over && begins(&world.live.worker, &run);
    (started, shown, world)
}

/// Whether `case` should start, told by the rules rather than from the store.
fn should_start(case: Case, truth: &Truth, shown: &Shown) -> bool {
    let restarted = matches!(case.change, Change::Restart | Change::BaseThenRestart);
    let trust = matches!(
        case.change,
        Change::TrustGained | Change::TrustLost | Change::TrustLostWithMore
    );
    let rebased = matches!(
        case.change,
        Change::Base | Change::BaseWithMore | Change::BaseThenRestart
    );
    let paths = |of: &[&str]| {
        of.iter()
            .map(|p| ((*p).to_owned(), String::new()))
            .collect()
    };
    let own: BTreeSet<(String, String)> = paths(&truth.own);
    let mut found = own.clone();
    if !truth.trusted {
        found.extend(paths(&truth.beneath));
    }
    let clean = found.is_empty() && !truth.fails;
    match case.way {
        Way::Automatic => clean && !case.manual,
        Way::AllLeft => clean,
        // Then it's held like any other.
        Way::ByHand if restarted => clean && !case.manual,
        Way::ByHand => {
            // You were told that the last check failed, not this one.
            let checked_again = rebased || trust;
            found.is_subset(&shown.found) && (!truth.fails || (shown.failed && !checked_again))
        }
        // It's for you to ask for again.
        Way::Revision { .. } if restarted && case.when == When::Fetching => false,
        Way::Revision { .. } | Way::Chat => {
            // On the commit and the base that were reviewed. Nothing checks that
            // again, so a check that no longer counts is something to be told of.
            let outdated = match case.change {
                Change::TrustGained => matches!(case.before, Before::Beneath | Before::Fails),
                Change::TrustLost | Change::TrustLostWithMore => true,
                _ => false,
            };
            !outdated && own.is_subset(&shown.found) && (!truth.fails || shown.failed)
        }
    }
}

/// Fails for every case of `way` that doesn't go as it should.
async fn check_all(way: Way) {
    let befores = [Before::Clean, Before::Own, Before::Beneath, Before::Fails];
    let changes = [
        Change::Nothing,
        Change::Found,
        Change::CheckFails,
        Change::Base,
        Change::BaseWithMore,
        Change::TrustGained,
        Change::TrustLost,
        Change::TrustLostWithMore,
        Change::Restart,
        Change::BaseThenRestart,
    ];
    let mut cases = Vec::new();
    for before in befores {
        for change in changes {
            for when in [When::Queued, When::Fetching] {
                for manual in [false, true] {
                    cases.push(Case {
                        way,
                        before,
                        change,
                        when,
                        manual,
                    });
                }
            }
        }
    }
    // Only a review waits for a slot, or is held by manual reviews.
    if way == Way::Chat {
        cases.retain(|case| case.when == When::Fetching && !case.manual);
    }
    let mut wrong = Vec::new();
    for case in cases {
        let (started, shown, world) = starts(case).await;
        world.live.hold.abort();
        if started != should_start(case, &world.truth, &shown) {
            wrong.push(format!("started: {started}, {case:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
}

#[tokio::test(start_paused = true)]
async fn an_automatic_review_starts_only_with_nothing_to_warn_of() {
    check_all(Way::Automatic).await;
}

#[tokio::test(start_paused = true)]
async fn a_review_you_start_starts_past_what_you_were_shown_alone() {
    check_all(Way::ByHand).await;
}

#[tokio::test(start_paused = true)]
async fn review_all_left_starts_all_there_is_nothing_to_warn_of() {
    check_all(Way::AllLeft).await;
}

#[tokio::test(start_paused = true)]
async fn a_revision_starts_past_what_its_card_showed_alone() {
    check_all(Way::Revision { draft: false }).await;
}

#[tokio::test(start_paused = true)]
async fn a_drafts_revision_starts_past_what_its_note_showed_alone() {
    check_all(Way::Revision { draft: true }).await;
}

#[tokio::test(start_paused = true)]
async fn a_chat_asks_again_only_of_what_it_didnt_warn_of() {
    check_all(Way::Chat).await;
}

/// You may take long to answer.
#[tokio::test(start_paused = true)]
async fn a_chat_asks_again_for_what_is_found_while_you_answer() {
    let mut world = World::new(Case {
        way: Way::Chat,
        before: Before::Own,
        change: Change::Nothing,
        when: When::Fetching,
        manual: false,
    });
    let source = world.reviewed();
    world.check(&source);
    let paths = chat::Paths {
        config: world.dir.path().join("config.toml"),
        data_dir: world.dir.path().to_owned(),
    };
    let mut asked = 0;
    let ask = async || {
        asked += 1;
        if asked == 1 {
            world.change(Change::Found).await;
        }
        Ok(())
    };
    let shown = chat::warn_of_claude(&paths, &source, None, false, ask);
    let shown = shown.await.unwrap();
    assert_eq!(asked, 2);
    assert!(shown.found.iter().any(|(path, _)| path == LATER));
    world.live.hold.abort();
}
