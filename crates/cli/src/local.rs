//! When `serve` asks your checkouts how your local copies of your PRs compare
//! with what's pushed (see [`sanic_runner::local`]), and what the dashboard
//! then shows.
//!
//! Each checkout is asked on its own, one question at a time: after each
//! sync, on Refresh now, as a dashboard tab comes to the front, and every so
//! often while one stays there. No page waits for an answer. One that can't
//! be had leaves the last one, marked as such, until the next time.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use color_eyre::eyre::Result;
use sanic_core::{
    clock::Clock,
    config::Config,
    local::{Answer, Asked, Failure, LocalCheckout, Locals, Report},
};
use sanic_runner::local::{AskLocal, LocalPr, Question};
use sanic_store::Store;
use tokio::{
    sync::watch,
    task::{AbortHandle, JoinSet},
    time::Instant,
};
use tracing::{debug, info, warn};

use crate::sync::{Looks, Syncs};

/// How often it's looked at whether a checkout is due.
const TICK: Duration = Duration::from_secs(1);

/// How often a checkout is asked while a tab stays in front.
const EVERY: Duration = Duration::from_secs(30);

/// A checkout that takes long is asked less often: it rests for this many
/// times as long as it took, unless you Refresh now.
const REST: u32 = 10;

/// An answer this recent will do for a tab that comes to the front.
const FRESH: Duration = Duration::from_secs(5);

/// The most that's kept of why asking failed, in characters: it can quote
/// what a program printed.
const MAX_WHY: usize = 1000;

/// How many checkouts are asked at once.
const AT_ONCE: usize = 4;

/// What [`follow`] works with.
pub(crate) struct Follow {
    pub(crate) me: String,
    pub(crate) config: watch::Receiver<Arc<Config>>,
    pub(crate) store: Arc<Mutex<Store>>,
    pub(crate) syncs: Syncs,
    pub(crate) asks: Arc<dyn AskLocal>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) said: watch::Sender<Arc<Locals>>,
}

/// A checkout, and when it was asked.
struct Turn {
    asked: Asked,
    started: Option<Instant>,
    took: Duration,
    /// Stops the question under way, and whatever runs for it.
    running: Option<AbortHandle>,
}

impl Turn {
    fn new(checkout: LocalCheckout) -> Self {
        Self {
            asked: Asked {
                checkout,
                answer: None,
                failed: None,
            },
            started: None,
            took: Duration::ZERO,
            running: None,
        }
    }

    /// Whether to ask it now; `arrived` as a tab just came to the front.
    fn due(&self, now: Instant, looks: Looks, arrived: bool) -> bool {
        if self.running.is_some() {
            return false;
        }
        let Some(started) = self.started else {
            return true;
        };
        let since = |at: Option<Instant>| at.is_some_and(|at| at > started);
        let age = now.saturating_duration_since(started);
        let rest = self.took * REST;
        since(looks.refreshed)
            || (since(looks.synced) && age >= rest)
            || (arrived && age >= FRESH.max(self.took))
            || (looks.front && age >= EVERY.max(rest))
    }

    /// Takes what came of asking, which began `at`; whether that's a failure
    /// to warn of, as only the first since it last worked is.
    fn take(&mut self, result: Result<Report>, at: SystemTime) -> bool {
        let checkout = self.asked.checkout.path.display();
        match result {
            Ok(report) => {
                if self.asked.failed.take().is_some() {
                    info!(%checkout, "checking for local copies works again");
                }
                let before = self.asked.answer.as_ref();
                self.asked.answer = Some(Answer::new(report, at, before));
                false
            }
            Err(err) => {
                let why: String = format!("{err:#}").chars().take(MAX_WHY).collect();
                let first = self.asked.failed.is_none();
                if first {
                    warn!(
                        %checkout, ?why,
                        "checking for local copies failed; it's tried again, and says no more \
                         until it works"
                    );
                } else {
                    debug!(%checkout, ?why, "checking for local copies failed again");
                }
                self.asked.failed = Some(Failure { why, at });
                first
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(running) = &self.running {
            running.abort();
        }
    }
}

/// What came of asking the checkout at a path.
struct Ended {
    path: PathBuf,
    id: tokio::task::Id,
    at: SystemTime,
    result: Result<Report>,
}

/// Keeps asking the config's checkouts. Never returns.
pub(crate) async fn follow(mut with: Follow) {
    let mut turns: Vec<Turn> = Vec::new();
    let mut running: JoinSet<Ended> = JoinSet::new();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut front = false;
    with.config.mark_changed();
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            Some(ended) = running.join_next() => {
                match ended {
                    Ok(ended) => finish(&mut turns, ended),
                    // Stopped, as the config dropped its checkout.
                    Err(err) if err.is_cancelled() => {}
                    Err(err) => {
                        warn!("checking a checkout for local copies ended badly: {err}");
                        for turn in &mut turns {
                            turn.running.take_if(|r| r.id() == err.id());
                        }
                    }
                }
                publish(&with.said, &turns);
            }
        }
        if with.config.has_changed().unwrap_or(false) {
            let config = Arc::clone(&with.config.borrow_and_update());
            turns = reload(turns, config.local_checkouts());
            publish(&with.said, &turns);
        }
        let looks = with.syncs.looks();
        let arrived = looks.front && !front;
        front = looks.front;
        start(&with, &mut turns, &mut running, looks, arrived);
    }
}

/// `turns` for `checkouts`: one that's asked the same way as before keeps
/// its answer.
fn reload(mut turns: Vec<Turn>, checkouts: Vec<LocalCheckout>) -> Vec<Turn> {
    let mut next = Vec::with_capacity(checkouts.len());
    for checkout in checkouts {
        let known = turns.iter().position(|t| t.asked.checkout == checkout);
        next.push(match known {
            Some(at) => turns.swap_remove(at),
            None => Turn::new(checkout),
        });
    }
    next
}

/// Asks the checkouts that are due, the one that has waited longest first.
fn start(
    with: &Follow,
    turns: &mut [Turn],
    running: &mut JoinSet<Ended>,
    looks: Looks,
    arrived: bool,
) {
    let now = Instant::now();
    let mut due: Vec<&mut Turn> = turns
        .iter_mut()
        .filter(|turn| turn.due(now, looks, arrived))
        .collect();
    if due.is_empty() {
        return;
    }
    let heads = {
        let store = with.store.lock().unwrap_or_else(PoisonError::into_inner);
        store.my_open_heads(&with.me)
    };
    let heads = match heads {
        Ok(heads) => heads,
        Err(err) => {
            warn!("reading your open PRs, to find local copies of, failed: {err:?}");
            Vec::new()
        }
    };
    due.sort_by_key(|turn| turn.started);
    for turn in due {
        let checkout = &turn.asked.checkout;
        let prs: Vec<LocalPr> = heads
            .iter()
            .filter(|head| checkout.repos.contains(&head.key.repo))
            .map(|head| LocalPr {
                key: head.key.clone(),
                head_sha: head.head_sha.clone(),
                base_sha: head.base_sha.clone(),
                head_ref: head.head_ref.clone(),
                base_ref: head.base_ref.clone(),
            })
            .collect();
        if prs.is_empty() {
            // Nothing to ask of, until a sync finds a PR.
            turn.started = Some(now);
            continue;
        }
        if running.len() >= AT_ONCE {
            break;
        }
        let question = Question {
            checkout: checkout.clone(),
            me: with.me.clone(),
            prs,
        };
        let (asks, at) = (Arc::clone(&with.asks), with.clock.now());
        turn.started = Some(now);
        turn.running = Some(running.spawn(async move {
            Ended {
                result: asks.ask(&question).await,
                id: tokio::task::id(),
                path: question.checkout.path,
                at,
            }
        }));
    }
}

fn finish(turns: &mut [Turn], ended: Ended) {
    // A question whose checkout the config changed since is nobody's.
    let turn = turns.iter_mut().find(|turn| {
        turn.asked.checkout.path == ended.path
            && turn.running.as_ref().is_some_and(|r| r.id() == ended.id)
    });
    if let Some(turn) = turn {
        turn.running = None;
        turn.took = turn.started.map_or(Duration::ZERO, |at| at.elapsed());
        turn.take(ended.result, ended.at);
    }
}

/// Shows what's known. Pages reread themselves only if there's more to it
/// than when it was asked.
fn publish(said: &watch::Sender<Arc<Locals>>, turns: &[Turn]) {
    let next = Locals(turns.iter().map(|turn| turn.asked.clone()).collect());
    said.send_if_modified(|was| {
        let changed = !same(was, &next);
        *was = Arc::new(next);
        changed
    });
}

/// Whether `a` and `b` say the same, whenever each was asked.
fn same(a: &Locals, b: &Locals) -> bool {
    a.0.len() == b.0.len()
        && a.0.iter().zip(&b.0).all(|(a, b)| {
            a.checkout == b.checkout
                && a.answer.as_ref().map(|a| &a.report) == b.answer.as_ref().map(|b| &b.report)
                && a.failed.as_ref().map(|a| &a.why) == b.failed.as_ref().map(|b| &b.why)
        })
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, future::Future, path::Path, pin::Pin};

    use color_eyre::eyre::eyre;
    use sanic_core::{
        config::{CheckoutResolver, Vcs},
        local::{Code, LocalCopy, LocalTool},
        pr::PrKey,
        repo::RepoName,
    };
    use tokio::sync::Notify;

    use super::*;
    use crate::poll::tests::{key, snapshot};
    use crate::sync::Cause;

    /// Every path is a checkout of `org/<its name>`.
    struct Checkouts;

    impl CheckoutResolver for Checkouts {
        fn resolve(&self, path: &Path, _: Option<&str>) -> Result<(Vcs, RepoName)> {
            let name = path.file_name().unwrap().to_str().unwrap();
            Ok((Vcs::Git, RepoName::new("org", name)))
        }
    }

    struct Wall(Instant);

    impl Clock for Wall {
        fn now(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH + self.0.elapsed()
        }
    }

    /// Answers each question with the next of `answers`, then with nothing
    /// found; while `held`, only once let go.
    #[derive(Default)]
    struct Fake {
        questions: Mutex<Vec<Question>>,
        answers: Mutex<VecDeque<Result<Report>>>,
        held: Mutex<bool>,
        go: Notify,
        /// How many are being answered now, and the most there were.
        now: Mutex<(usize, usize)>,
    }

    struct Answering<'a>(&'a Fake);

    impl Drop for Answering<'_> {
        fn drop(&mut self) {
            self.0.now.lock().unwrap().0 -= 1;
        }
    }

    impl AskLocal for Fake {
        fn ask<'a>(
            &'a self,
            question: &'a Question,
        ) -> Pin<Box<dyn Future<Output = Result<Report>> + Send + 'a>> {
            Box::pin(async move {
                self.questions.lock().unwrap().push(question.clone());
                {
                    let mut now = self.now.lock().unwrap();
                    now.0 += 1;
                    now.1 = now.1.max(now.0);
                }
                let _answering = Answering(self);
                if *self.held.lock().unwrap() {
                    self.go.notified().await;
                }
                let next = self.answers.lock().unwrap().pop_front();
                next.unwrap_or_else(|| Ok(Report::default()))
            })
        }
    }

    struct Rig {
        fake: Arc<Fake>,
        syncs: Syncs,
        config: watch::Sender<Arc<Config>>,
        said: watch::Receiver<Arc<Locals>>,
        store: Arc<Mutex<Store>>,
        follow: tokio::task::JoinHandle<()>,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.follow.abort();
        }
    }

    fn config(local: &str, checkouts: &[&str]) -> Arc<Config> {
        let repos: Vec<String> = checkouts.iter().map(|c| format!("\"/src/{c}\"")).collect();
        let text = format!(
            "{local}\n[profile.default]\nrepos = [{}]\n",
            repos.join(", ")
        );
        Arc::new(Config::parse(&text, Path::new("/"), &Checkouts).unwrap())
    }

    /// Follows checkouts `rings` and so on, with a PR of yours in each of
    /// `mine`, `fake` answering.
    fn rig(checkouts: &[&str], mine: &[&str], fake: Fake) -> Rig {
        let mut store = Store::open_in_memory().unwrap();
        for repo in mine {
            let snap = snapshot(&key(&format!("org/{repo}"), 1), "me", &[]);
            store.record_whole(&snap, "me", "default", &[]).unwrap();
        }
        let store = Arc::new(Mutex::new(store));
        let (config, config_rx) = watch::channel(config("", checkouts));
        let (said_tx, said) = watch::channel(Arc::default());
        let (fake, syncs) = (Arc::new(fake), Syncs::default_for_tests());
        let follow = tokio::spawn(follow(Follow {
            me: "me".into(),
            config: config_rx,
            store: Arc::clone(&store),
            syncs: syncs.clone(),
            asks: Arc::clone(&fake) as Arc<dyn AskLocal>,
            clock: Arc::new(Wall(Instant::now())),
            said: said_tx,
        }));
        Rig {
            fake,
            syncs,
            config,
            said,
            store,
            follow,
        }
    }

    impl Rig {
        fn asked(&self) -> usize {
            self.fake.questions.lock().unwrap().len()
        }

        fn only(&self) -> Asked {
            let said = self.said.borrow();
            assert_eq!(said.0.len(), 1);
            said.0[0].clone()
        }

        fn sync(&self) {
            self.syncs.start(Instant::now(), Cause::Timed);
            self.syncs.finish(Instant::now(), true);
        }

        /// A tab in front that was used just now, for a while.
        async fn watch(&self, long: Duration) {
            let until = Instant::now() + long;
            while Instant::now() < until {
                self.syncs.tab("a", true, Duration::ZERO);
                pass(1).await;
            }
        }
    }

    async fn pass(secs: u64) {
        tokio::time::sleep(Duration::from_secs(secs)).await;
    }

    fn report(repo: &str, code: Code) -> Report {
        let copies = [(key(&format!("org/{repo}"), 1), LocalCopy::new(code))].into();
        Report {
            copies,
            ..Report::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_checkout_is_asked_at_the_start_and_after_each_sync() {
        let rig = rig(&["rings"], &["rings"], Fake::default());
        pass(2).await;
        assert_eq!(rig.asked(), 1);
        let question = rig.fake.questions.lock().unwrap()[0].clone();
        assert_eq!(question.checkout.path, Path::new("/src/rings"));
        assert_eq!(question.checkout.tool, LocalTool::Git);
        assert_eq!(question.me, "me");
        let prs: Vec<&PrKey> = question.prs.iter().map(|pr| &pr.key).collect();
        assert_eq!(prs, [&key("org/rings", 1)]);
        // Nobody looks, so nothing is asked again until a sync.
        pass(3600).await;
        assert_eq!(rig.asked(), 1);
        rig.sync();
        pass(3600).await;
        assert_eq!(rig.asked(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_checkout_is_asked_as_you_look_and_now_and_then_while_you_do() {
        let rig = rig(&["rings"], &["rings"], Fake::default());
        pass(60).await;
        assert_eq!(rig.asked(), 1);
        rig.watch(Duration::from_secs(5)).await;
        assert_eq!(rig.asked(), 2, "a tab came to the front");
        rig.watch(EVERY / 2).await;
        assert_eq!(rig.asked(), 2);
        rig.watch(EVERY).await;
        assert_eq!(rig.asked(), 3, "it stayed there");
        // Refresh now, even one that no sync comes of.
        rig.syncs
            .set_paused(Instant::now() + Duration::from_secs(600));
        rig.syncs.ask(true);
        pass(2).await;
        assert_eq!(rig.asked(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_checkout_is_asked_one_question_at_a_time_and_again_after() {
        let fake = Fake::default();
        *fake.held.lock().unwrap() = true;
        let rig = rig(&["rings"], &["rings"], fake);
        pass(2).await;
        rig.sync();
        rig.syncs.ask(true);
        rig.watch(EVERY * 3).await;
        assert_eq!(rig.asked(), 1);
        assert_eq!(
            rig.only().answer,
            None,
            "pages have been told of the checkout"
        );
        *rig.fake.held.lock().unwrap() = false;
        rig.fake.go.notify_one();
        pass(3).await;
        assert_eq!(rig.asked(), 2, "for the sync that came meanwhile");
        assert_eq!(rig.fake.now.lock().unwrap().1, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn only_so_many_checkouts_are_asked_at_once_and_every_one_is() {
        let all = ["a", "b", "c", "d", "e", "f"];
        let fake = Fake::default();
        *fake.held.lock().unwrap() = true;
        let rig = rig(&all, &all, fake);
        pass(5).await;
        assert_eq!(rig.asked(), AT_ONCE);
        *rig.fake.held.lock().unwrap() = false;
        rig.fake.go.notify_waiters();
        pass(5).await;
        assert_eq!(rig.asked(), all.len());
        assert_eq!(rig.fake.now.lock().unwrap().1, AT_ONCE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_keeps_the_last_answer_until_one_comes() {
        let fake = Fake::default();
        fake.answers.lock().unwrap().extend([
            Ok(report("rings", Code::Ahead)),
            Err(eyre!("try later")),
            Ok(report("rings", Code::Same)),
        ]);
        let mut rig = rig(&["rings"], &["rings"], fake);
        pass(2).await;
        let first = rig.only();
        assert_eq!(first.failed, None);
        rig.sync();
        pass(2).await;
        let failed = rig.only();
        assert_eq!(failed.answer, first.answer);
        assert_eq!(failed.failed.unwrap().why, "try later");
        rig.sync();
        pass(2).await;
        let last = rig.only();
        assert_eq!(last.failed, None);
        assert_eq!(last.answer.unwrap().report, report("rings", Code::Same));
        // The same again is newer, and no news for a page.
        rig.fake
            .answers
            .lock()
            .unwrap()
            .push_back(Ok(report("rings", Code::Same)));
        let before = rig.said.borrow_and_update().0[0].answer.clone().unwrap().at;
        rig.sync();
        pass(2).await;
        assert!(!rig.said.has_changed().unwrap());
        assert!(rig.only().answer.unwrap().at > before);
    }

    #[tokio::test(start_paused = true)]
    async fn a_checkout_that_takes_long_rests_between_syncs() {
        let fake = Fake::default();
        *fake.held.lock().unwrap() = true;
        let rig = rig(&["rings"], &["rings"], fake);
        let long = 40;
        pass(long).await;
        *rig.fake.held.lock().unwrap() = false;
        rig.fake.go.notify_one();
        for _ in 0..5 {
            rig.sync();
            pass(60).await;
        }
        assert_eq!(rig.asked(), 1, "it rests, whatever syncs come");
        pass(long * u64::from(REST)).await;
        assert_eq!(rig.asked(), 2, "a sync it rested through still counts");
        rig.syncs.ask(true);
        pass(2).await;
        assert_eq!(rig.asked(), 3, "Refresh now doesn't wait");
    }

    #[test]
    fn a_failure_is_kept_cut_and_said_once_however_its_words_change() {
        let checkout = config("", &["rings"]).local_checkouts().remove(0);
        let mut turn = Turn::new(checkout);
        let at = SystemTime::UNIX_EPOCH;
        assert!(turn.take(Err(eyre!("locked by 1 {}", "x".repeat(MAX_WHY * 2))), at));
        let why = turn.asked.failed.clone().unwrap().why;
        assert_eq!(why.chars().count(), MAX_WHY);
        assert!(!turn.take(Err(eyre!("locked by 2")), at));
        assert_eq!(turn.asked.failed.clone().unwrap().why, "locked by 2");
        assert!(!turn.take(Ok(Report::default()), at));
        assert!(
            turn.take(Err(eyre!("locked by 3")), at),
            "it worked between"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_checkout_with_no_pr_of_yours_isnt_asked_until_it_has_one() {
        let rig = rig(&["rings"], &["loops"], Fake::default());
        let theirs = snapshot(&key("org/rings", 2), "tails", &[]);
        let store = |snap| {
            let mut store = rig.store.lock().unwrap();
            store.record_whole(snap, "me", "default", &[]).unwrap();
        };
        store(&theirs);
        rig.sync();
        pass(5).await;
        assert_eq!(rig.asked(), 0);
        store(&snapshot(&key("org/rings", 3), "Me", &[]));
        rig.sync();
        pass(5).await;
        assert_eq!(rig.asked(), 1);
        assert_eq!(rig.fake.questions.lock().unwrap()[0].prs.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reload_asks_what_it_changed_and_stops_what_it_dropped() {
        let fake = Fake::default();
        *fake.held.lock().unwrap() = true;
        let rig = rig(&["rings", "loops"], &["rings", "loops"], fake);
        pass(2).await;
        assert_eq!(rig.asked(), 2);
        let local = "[local]\ncommand = [\"spin\"]\n[local.checkouts]\n\"/src/loops\" = \"off\"";
        rig.config.send_replace(config(local, &["rings", "loops"]));
        pass(3).await;
        let last = rig.fake.questions.lock().unwrap().last().unwrap().clone();
        assert_eq!(last.checkout.tool, LocalTool::Command(vec!["spin".into()]));
        assert_eq!(rig.asked(), 3);
        assert_eq!(rig.fake.now.lock().unwrap().0, 1, "the others were stopped");
        assert_eq!(rig.only().checkout.path, Path::new("/src/rings"));
        // A reload that leaves it as it is asks nothing.
        rig.config.send_replace(config(local, &["rings", "loops"]));
        pass(3).await;
        assert_eq!(rig.asked(), 3);
    }
}
