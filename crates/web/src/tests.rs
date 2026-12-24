//! Handler tests: an in-memory store, a fake `serve`, and wiremock in place
//! of GitHub, so nothing leaves the machine.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use sanic_core::hold::{Finding, Shown};
use sanic_core::{
    authors::{AuthorList, PreferredAuthors},
    clock::{Clock, RecencyWindow, WindowChoice},
    config::{CheckoutResolver, Config, Effort, SlackEmoji, Unloadable, Vcs},
    manual::{ManualReviews, OtherAuthors},
    pr::{
        BodyState, Comment, Placement, PrKey, PrSnapshot, Reaction, RequestEvent,
        RequestedReviewer, Review, ReviewState, TeamRef, Thread,
    },
    repo::RepoName,
    reviewers::{REQUEST_CLEARED_NOTE, TEAMMATE_CLEARED_NOTE},
    run::{
        Basis, Carried, Confidence, Dismissal, DraftComment, InlineComment, ReviewRequest,
        ReviewResult, ReviewTrigger, Severity, Side, Verdict,
    },
    skip::SkipRules,
};
use sanic_github::{Client, Token};
use sanic_runner::{
    downloads::{Again, Fetch, Got, Line, Lines, What},
    progress::{Phase, Progress},
    review::{AgentProfile, RunSettings},
};
use sanic_store::{DraftStatus, Store};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{any, body_json, body_partial_json, body_string_contains, method, path},
};

use crate::{App, Context, Control, Dashboard, RunWait, Sources, SyncAsk, Tracked, markdown};

mod error_pages;
mod home_sections;
mod labels_table;
mod local;
mod mine_groups;
mod not_polled;
mod outbound;
mod preferred;
mod row_groups;
mod status_chips;

const HOST: &str = "127.0.0.1:7117";

/// A PR on the fake GitHub, with what its head's `.claude` check found.
type Fetchable = (PrSnapshot, Option<Vec<Finding>>);

/// A tab's report as `serve` heard it: its id, number, whether it's
/// visible, and how long since its last input.
type Presence = (String, Option<u64>, bool, Duration);

#[derive(Default)]
struct FakeServe {
    /// Where syncing stands; without one, synced three minutes ago.
    sync_status: Mutex<Option<crate::SyncStatus>>,
    /// Whether a Refresh now is under way.
    refreshing: Mutex<bool>,
    started: Mutex<Vec<PrKey>>,
    /// The PRs Review all left asked to start once checked, in order.
    /// What each of `started` was past.
    started_past: Mutex<Vec<Shown>>,
    revised_past: Mutex<Vec<Shown>>,
    started_when_checked: Mutex<Vec<PrKey>>,
    /// The PRs asked to be refreshed from GitHub, in order.
    refreshed: Mutex<Vec<PrKey>>,
    /// `skip_titles` patterns added, with the profile each went to.
    skipped: Mutex<Vec<(String, Option<String>)>>,
    /// The runs asked to be revised, with the draft if it's only that
    /// one, and their instructions.
    revised: Mutex<Vec<(i64, Option<i64>, String)>>,
    /// The run a revision starts; without one, it's refused.
    revision: Mutex<Option<i64>>,
    /// The recency window, as `serve` publishes it.
    window: Mutex<Option<watch::Sender<RecencyWindow>>>,
    /// Manual reviews, as `serve` publishes them once it reloads.
    manual: Mutex<Option<watch::Sender<ManualReviews>>>,
    /// `dashboard.confirm_local_actions`, as `serve` publishes it once it
    /// reloads.
    confirm_local_actions: Mutex<Option<watch::Sender<bool>>>,
    /// `dashboard.slack_emoji`, likewise.
    slack_emoji: Mutex<Option<watch::Sender<SlackEmoji>>>,
    /// `ignore_authors`, likewise.
    ignore_authors: Mutex<Option<watch::Sender<Vec<String>>>>,
    /// `preferred_authors`, likewise.
    preferred_authors: Mutex<Option<watch::Sender<PreferredAuthors>>>,
    /// Each switch of it the dashboard asked for, in order.
    confirm_switched: Mutex<Vec<bool>>,
    /// Why the config file doesn't load, if it doesn't.
    unloadable: Mutex<Option<String>>,
    /// The runs asked to be cancelled, in order.
    cancelled: Mutex<Vec<i64>>,
    /// What `cancel_run` answers; a queued run's cancel by default.
    cancel_result: Mutex<Option<sanic_store::Cancelled>>,
    /// The PRs asked to be added by URL, in order.
    tracked: Mutex<Vec<PrKey>>,
    /// What GitHub has for `track` to store, by PR, with what the head's
    /// `.claude` check found if it got that far.
    fetchable: Mutex<HashMap<PrKey, Fetchable>>,
    /// What `track` answers without storing anything, if set.
    track_answer: Mutex<Option<Tracked>>,
    /// The dashboard's store, which `track` writes to as `serve` does.
    app: Mutex<Option<Weak<App>>>,
    /// What `intake_preview` answers; without one it errs.
    previewed: Mutex<Option<crate::Previewed>>,
    /// What `intake` answers; without one it errs.
    intaken: Mutex<Option<crate::Intake>>,
    /// The PRs each `intake_preview` was asked about, in order.
    previews: Mutex<Vec<Vec<PrKey>>>,
    /// The PRs, labels and source of each `intake`, in order.
    intakes: Mutex<Vec<IntakeCall>>,
    /// The PRs whose details were asked for, in order.
    pub(crate) detailed: Mutex<Vec<PrKey>>,
    /// The PRs `detailing` says are being fetched.
    pub(crate) detailing: Mutex<HashSet<PrKey>>,
    /// What each running review waits for, as the worker publishes it.
    pub(crate) run_waits: Mutex<HashMap<i64, RunWait>>,
    downloads: Mutex<HashMap<i64, Lines>>,
    /// Each download asked to start over, by its attempt.
    retried: Mutex<Vec<(u64, u32)>>,
    /// Each sync asked for, whether forced, in order.
    pub(crate) syncs: Mutex<Vec<bool>>,
    /// What `sync` answers; `Started` without one.
    pub(crate) sync_answer: Mutex<Option<crate::SyncAsk>>,
    /// Each tab's presence report, in order.
    pub(crate) presences: Mutex<Vec<Presence>>,
}

type IntakeCall = (Vec<PrKey>, sanic_core::label::LabelName, Option<String>);

impl Control for FakeServe {
    fn review_now(&self, key: PrKey, shown: Shown) {
        self.started_past.lock().unwrap().push(shown);
        self.started.lock().unwrap().push(key);
    }

    fn review_when_checked(&self, key: PrKey) {
        self.started_when_checked.lock().unwrap().push(key);
    }

    fn refresh(&self, key: PrKey) {
        self.refreshed.lock().unwrap().push(key);
    }

    fn sync(&self, force: bool) -> crate::SyncAsk {
        self.syncs.lock().unwrap().push(force);
        self.sync_answer
            .lock()
            .unwrap()
            .unwrap_or(crate::SyncAsk::Started)
    }

    fn sync_status(&self) -> crate::SyncStatus {
        self.sync_status
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(crate::SyncStatus::Synced(Duration::from_mins(3)))
    }

    fn refreshing(&self) -> bool {
        *self.refreshing.lock().unwrap()
    }

    fn presence(&self, tab: &str, seq: Option<u64>, visible: bool, idle: Duration) {
        self.presences
            .lock()
            .unwrap()
            .push((tab.into(), seq, visible, idle));
    }

    fn details(&self, key: PrKey) {
        self.detailed.lock().unwrap().push(key);
    }

    fn detailing(&self, key: &PrKey) -> bool {
        self.detailing.lock().unwrap().contains(key)
    }

    fn run_wait(&self, run: i64) -> Option<RunWait> {
        self.run_waits.lock().unwrap().get(&run).copied()
    }

    fn downloads(&self, run: i64) -> Option<Lines> {
        self.downloads.lock().unwrap().get(&run).cloned()
    }

    fn retry_download(&self, id: u64, attempt: u32) -> bool {
        self.retried.lock().unwrap().push((id, attempt));
        true
    }

    fn track(
        &self,
        key: PrKey,
    ) -> Pin<Box<dyn Future<Output = color_eyre::Result<Tracked>> + Send + '_>> {
        Box::pin(async move {
            self.tracked.lock().unwrap().push(key.clone());
            if let Some(answer) = *self.track_answer.lock().unwrap() {
                return Ok(answer);
            }
            let found = self.fetchable.lock().unwrap().get(&key).cloned();
            let Some((snap, check)) = found else {
                return Ok(Tracked::NotOpen);
            };
            let app = self.app.lock().unwrap().as_ref().and_then(Weak::upgrade);
            let app = app.expect("the fixture's dashboard");
            let mut store = app.store();
            let pinned =
                store.record_whole_pinned(&snap, "me", "default", &[], "2026-09-23T00:00:00Z")?;
            if pinned == sanic_store::Pinned::Full {
                return Ok(Tracked::Full);
            }
            if let Some(found) = check {
                store.record_check(&key, &snap.base_sha, &snap.head_sha, Ok(&found))?;
            }
            Ok(Tracked::Stored)
        })
    }

    fn intake_preview(
        &self,
        keys: Vec<PrKey>,
    ) -> Pin<Box<dyn Future<Output = color_eyre::Result<crate::Previewed>> + Send + '_>> {
        Box::pin(async move {
            self.previews.lock().unwrap().push(keys);
            self.previewed
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| color_eyre::eyre::eyre!("the fixture doesn't preview intakes"))
        })
    }

    fn intake(
        &self,
        keys: Vec<PrKey>,
        label: sanic_core::label::LabelName,
        source: Option<String>,
    ) -> Pin<Box<dyn Future<Output = color_eyre::Result<crate::Intake>> + Send + '_>> {
        Box::pin(async move {
            self.intakes.lock().unwrap().push((keys, label, source));
            self.intaken
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| color_eyre::eyre::eyre!("the fixture doesn't take intakes"))
        })
    }

    fn set_manual_reviews(&self, on: bool) -> color_eyre::Result<Result<bool, Unloadable>> {
        if let Some(why) = &*self.unloadable.lock().unwrap() {
            return Ok(Err(Unloadable(color_eyre::eyre::eyre!("{why}"))));
        }
        let manual = self.manual.lock().unwrap();
        Ok(Ok(manual.as_ref().is_some_and(|manual| {
            manual.send_if_modified(|was| std::mem::replace(&mut was.runner, on) != on)
        })))
    }

    fn set_confirm_local_actions(&self, on: bool) -> color_eyre::Result<Result<bool, Unloadable>> {
        if let Some(why) = &*self.unloadable.lock().unwrap() {
            return Ok(Err(Unloadable(color_eyre::eyre::eyre!("{why}"))));
        }
        self.confirm_switched.lock().unwrap().push(on);
        let confirm = self.confirm_local_actions.lock().unwrap();
        Ok(Ok(confirm.as_ref().is_some_and(|confirm| {
            confirm.send_if_modified(|was| std::mem::replace(was, on) != on)
        })))
    }

    fn add_skip_title(&self, pattern: &str, profile: Option<&str>) -> color_eyre::Result<bool> {
        let entry = (pattern.to_owned(), profile.map(Into::into));
        let mut skipped = self.skipped.lock().unwrap();
        if skipped.contains(&entry) {
            return Ok(false);
        }
        skipped.push(entry);
        Ok(true)
    }

    fn regenerate(
        &self,
        run_id: i64,
        draft: Option<i64>,
        instruction: &str,
        shown: &Shown,
    ) -> color_eyre::Result<Result<i64, sanic_store::Refusal>> {
        self.revised_past.lock().unwrap().push(shown.clone());
        self.revised
            .lock()
            .unwrap()
            .push((run_id, draft, instruction.to_owned()));
        Ok(self
            .revision
            .lock()
            .unwrap()
            .ok_or(sanic_store::Refusal::NoSession))
    }

    fn cancel_run(&self, run: i64) -> color_eyre::Result<sanic_store::Cancelled> {
        self.cancelled.lock().unwrap().push(run);
        Ok(self
            .cancel_result
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(sanic_store::Cancelled::Queued { key: key(9) }))
    }

    fn set_window(&self, choice: Option<WindowChoice>) -> color_eyre::Result<()> {
        if let Some(window) = &*self.window.lock().unwrap() {
            window.send_modify(|window| window.choice = choice);
        }
        Ok(())
    }

    fn run_settings(&self, profile: &str) -> color_eyre::Result<RunSettings> {
        let config = config();
        let profile = config
            .profiles
            .iter()
            .find(|p| p.name == profile)
            .ok_or_else(|| color_eyre::eyre::eyre!("no profile `{profile}`"))?;
        Ok(RunSettings::new(
            AgentProfile::from(profile),
            &config.runner,
            &config.github.git_url,
        ))
    }
}

/// The runner's mirrors, as far as the files view reads them: file
/// contents by commit and path, and PR diffs by head, with those a fetch
/// would bring.
#[derive(Default)]
struct FakeMirror {
    files: Mutex<HashMap<(String, String), String>>,
    /// The diffs it has, by head.
    diffs: Mutex<HashMap<String, String>>,
    /// The diffs a fetch of their head brings, by head.
    remote: Mutex<HashMap<String, String>>,
    /// The heads asked to be fetched, in order.
    fetched: Mutex<Vec<String>>,
    /// While set, a fetch waits for it before it lands.
    hold: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl FakeMirror {
    fn add(&self, commit: &str, path: &str, text: &str) {
        self.files
            .lock()
            .unwrap()
            .insert((commit.into(), path.into()), text.into());
    }
}

impl Sources for FakeMirror {
    fn has_commit(&self, _: &RepoName, commit: &str) -> bool {
        self.files.lock().unwrap().keys().any(|(c, _)| c == commit)
    }

    fn file_at(
        &self,
        _: &RepoName,
        commit: &str,
        path: &str,
    ) -> color_eyre::Result<Option<Vec<u8>>> {
        let files = self.files.lock().unwrap();
        Ok(files
            .get(&(commit.into(), path.into()))
            .map(|text| text.clone().into_bytes()))
    }

    fn pr_diff(&self, _: &RepoName, _: &str, head: &str) -> color_eyre::Result<Option<String>> {
        Ok(self.diffs.lock().unwrap().get(head).cloned())
    }

    fn fetch<'a>(
        &'a self,
        _: &'a PrKey,
        head: &'a str,
        _: &'a str,
    ) -> Pin<Box<dyn Future<Output = color_eyre::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            self.fetched.lock().unwrap().push(head.to_owned());
            let hold = self.hold.lock().unwrap().clone();
            if let Some(hold) = hold {
                hold.notified().await;
            }
            let Some(diff) = self.remote.lock().unwrap().get(head).cloned() else {
                return Err(color_eyre::eyre::eyre!("{head} is gone"));
            };
            self.diffs.lock().unwrap().insert(head.to_owned(), diff);
            Ok(())
        })
    }
}

/// A clock that moves only when a test moves it.
struct FixedClock(Mutex<SystemTime>);

impl Default for FixedClock {
    fn default() -> Self {
        Self(Mutex::new(
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_790_181_231),
        ))
    }
}

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }
}

fn key(number: u32) -> PrKey {
    PrKey {
        repo: RepoName::new("org", "repo"),
        number,
    }
}

fn snapshot(number: u32, author: &str, title: &str) -> PrSnapshot {
    PrSnapshot {
        stack: None,
        key: key(number),
        title: title.into(),
        body: format!("{title}, in detail."),
        url: key(number).url(),
        author: author.into(),
        head_sha: format!("head{number}"),
        base_sha: "base".into(),
        is_draft: false,
        review_requested: author != "me",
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

fn comment(path: &str, line: u32, side: Side, body: &str, unanchored: bool) -> DraftComment {
    DraftComment {
        comment: InlineComment {
            path: path.into(),
            line,
            start_line: None,
            side,
            body: body.into(),
            severity: Severity::Major,
            confidence: Confidence::High,
            note: None,
        },
        unanchored,
    }
}

const DIFF: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,5 @@
 fn main() {
-    let n = 1;
+    let n = 2;
+    let m = n + 1;
     println!(\"{n}\");
 }
";

struct Fixture {
    dashboard: Dashboard,
    serve: Arc<FakeServe>,
    /// Empty until a test adds files.
    mirror: Arc<FakeMirror>,
    github: MockServer,
    /// When the scheduler would queue each debounced review.
    due: watch::Sender<HashMap<PrKey, Instant>>,
    /// The skip rules, as `serve` publishes them on a reload.
    skips: watch::Sender<SkipRules>,
    /// Stands for `serve`'s state the control answers pages from that
    /// isn't in the store, such as what's being fetched.
    in_memory: watch::Sender<u64>,
    /// How your local copies compare, as `serve` last asked.
    local: watch::Sender<Arc<sanic_core::local::Locals>>,
    /// The run of PR 7 with drafts: summary, an inline comment and an
    /// unanchored one, in that order.
    run: i64,
    drafts: [i64; 3],
    data: TempDir,
    clock: Arc<FixedClock>,
}

/// The fixture's PRs: 7 you owe, reviewed, where alice answered you; 8 you
/// owe, with changes requested and a failed review; 10 you owe, a draft;
/// and 9, yours, approved and mergeable.
fn fixture_prs() -> Vec<PrSnapshot> {
    let said = |id: &str, author: &str, at: &str| Comment {
        id: id.into(),
        author: author.into(),
        body: "hm".into(),
        created_at: at.into(),
        url: None,
        by_bot: false,
        reacted_at: None,
        published_at: None,
        reactions: vec![],
        edited_at: None,
        body_state: BodyState::Current,
    };
    vec![
        // alice answered you in a thread, and you haven't replied.
        PrSnapshot {
            threads: vec![Thread {
                id: "t1".into(),
                path: Some("src/lib.rs".into()),
                line: Some(2),
                resolved: false,
                diff_hunk: None,
                place: Placement::default(),
                comments: vec![
                    said("c1", "me", "2026-09-20T00:00:00Z"),
                    said("c2", "alice", "2026-09-21T00:00:00Z"),
                ],
                first_id: None,
                complete: false,
            }],
            ..snapshot(7, "alice", "Add the thing")
        },
        PrSnapshot {
            review_decision: Some("CHANGES_REQUESTED".into()),
            ..snapshot(8, "bob", "Fix <script> escaping")
        },
        PrSnapshot {
            is_draft: true,
            ..snapshot(10, "carol", "WIP: try things")
        },
        PrSnapshot {
            review_decision: Some("APPROVED".into()),
            merge_state: Some("CLEAN".into()),
            ..snapshot(9, "me", "My change")
        },
    ]
}

impl FakeServe {
    /// The emoji `serve` publishes, with the sender kept for
    /// [`Fixture::slack_emoji`].
    fn watch_slack_emoji(&self) -> watch::Receiver<SlackEmoji> {
        let (sender, receiver) = watch::channel(SlackEmoji::default());
        *self.slack_emoji.lock().unwrap() = Some(sender);
        receiver
    }

    /// `ignore_authors` as `serve` publishes it, with the sender kept for
    /// [`Fixture::ignore_authors`].
    fn watch_ignore_authors(&self) -> watch::Receiver<Vec<String>> {
        let (sender, receiver) = watch::channel(Vec::new());
        *self.ignore_authors.lock().unwrap() = Some(sender);
        receiver
    }

    /// `preferred_authors` as `serve` publishes it, with the sender kept for
    /// [`Fixture::prefer`].
    fn watch_preferred_authors(&self) -> watch::Receiver<PreferredAuthors> {
        let (sender, receiver) = watch::channel(PreferredAuthors::default());
        *self.preferred_authors.lock().unwrap() = Some(sender);
        receiver
    }
}

/// A store with [`fixture_prs`], a finished review of 7 and a failed one
/// of 8.
#[allow(
    clippy::too_many_lines,
    reason = "it wires each watch channel the dashboard follows, in turn"
)]
async fn fixture(manual_reviews: bool) -> Fixture {
    // On disk, so the change token's read-only connection sees its writes.
    let data = TempDir::new().unwrap();
    let db = data.path().join("state.db");
    let mut store = Store::open(&db).unwrap();
    for snap in fixture_prs() {
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        store
            .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&[]))
            .unwrap();
    }
    let request = |number| ReviewRequest {
        key: key(number),
        author: "alice".into(),
        profile: "default".into(),
        head_sha: format!("head{number}"),
        base_sha: "base".into(),
        trigger: ReviewTrigger::Requested,
    };
    let run = store.queue_review(&request(7)).unwrap().unwrap().id;
    store.claim_run(run).unwrap();
    store
        .finish_review(
            run,
            &ReviewResult {
                summary: "Mostly fine.".into(),
                summary_note: None,
                verdict: Verdict::RequestChanges,
                comments: vec![
                    comment("src/lib.rs", 3, Side::Right, "Why `m`?", false),
                    comment(
                        "src/gone.rs",
                        40,
                        Side::Right,
                        "This file isn't in the diff.",
                        true,
                    ),
                ],
                session_id: Some("sess-7".into()),
                transcript_path: "t".into(),
                resumed_from: None,
            },
        )
        .unwrap();
    // The store stamps a run's start and end with SQLite's own clock, to
    // the millisecond, and a page reads them to the second: a claim and a
    // finish either side of a second's turn would say it took 1s, not 0s.
    // Its start is pinned to its end, so the page always says 0s.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE runs SET started_at = finished_at WHERE id = ?1",
            [run],
        )
        .unwrap();
    let failed = store.queue_review(&request(8)).unwrap().unwrap().id;
    store.claim_run(failed).unwrap();
    store
        .fail_run(failed, "claude exited with 1\nand more detail")
        .unwrap();
    let ids: Vec<i64> = store
        .draft_rows(run)
        .unwrap()
        .iter()
        .map(|d| d.id)
        .collect();

    let run_dir = data.path().join("runs").join(run.to_string());
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(run_dir.join("pr.diff"), DIFF).unwrap();

    let github = MockServer::start().await;
    let serve = Arc::new(FakeServe::default());
    let (due, due_rx) = watch::channel(HashMap::new());
    let (window, window_rx) = watch::channel(RecencyWindow {
        configured: Some(14),
        choice: None,
    });
    *serve.window.lock().unwrap() = Some(window);
    let (manual, manual_rx) = watch::channel(ManualReviews::runner(manual_reviews));
    *serve.manual.lock().unwrap() = Some(manual);
    let (confirm, confirm_rx) = watch::channel(true);
    *serve.confirm_local_actions.lock().unwrap() = Some(confirm);
    let clock = Arc::new(FixedClock::default());
    let mirror = Arc::new(FakeMirror::default());
    let (skips, skips_rx) = watch::channel(skip_rules());
    let (in_memory, in_memory_rx) = watch::channel(0);
    let local = watch::Sender::new(Arc::default());
    let dashboard = Dashboard::new(Context {
        me: "me".into(),
        manual_reviews: manual_rx,
        confirm_local_actions: confirm_rx,
        slack_emoji: serve.watch_slack_emoji(),
        ignore_authors: serve.watch_ignore_authors(),
        preferred_authors: serve.watch_preferred_authors(),
        data_dir: data.path().to_owned(),
        config_path: "/config/sanic review.toml".into(),
        store,
        changes: Store::open_read_only(&db).unwrap(),
        watches: crate::Watches::default().with(&in_memory_rx),
        github: Client::new(&github.uri(), Token::new("t0ken".into())).unwrap(),
        control: Arc::clone(&serve) as Arc<dyn Control>,
        sources: Arc::clone(&mirror) as Arc<dyn Sources>,
        due: due_rx,
        skips: skips_rx,
        window: window_rx,
        local: local.subscribe(),
        clock: Arc::clone(&clock) as Arc<dyn Clock>,
    })
    .unwrap();
    Fixture {
        dashboard,
        serve,
        mirror,
        github,
        due,
        skips,
        in_memory,
        local,
        run,
        drafts: [ids[0], ids[1], ids[2]],
        data,
        clock,
    }
}

/// Unused: the test config has only `github =` entries.
struct NoCheckouts;

impl CheckoutResolver for NoCheckouts {
    fn resolve(
        &self,
        path: &std::path::Path,
        _: Option<&str>,
    ) -> color_eyre::Result<(Vcs, RepoName)> {
        Err(color_eyre::eyre::eyre!("no checkout at {}", path.display()))
    }
}

/// Skip rules from a config with two profiles and the default draft skip.
fn config() -> Config {
    let text = r#"
[runner]
claude = "/opt/my claude"

[profile.default]
repos = [{ github = "org" }]
skills = ["/skills/review"]

[profile.ring]
repos = [{ github = "sec" }]
"#;
    Config::parse(text, std::path::Path::new("/"), &NoCheckouts).unwrap()
}

fn skip_rules() -> SkipRules {
    config().skip_rules()
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Fixture {
    /// What `serve` does on reloading a config with
    /// `dashboard.confirm_local_actions` set to `confirm`.
    fn confirm_local_actions(&self, confirm: bool) {
        let sender = self.serve.confirm_local_actions.lock().unwrap();
        sender.as_ref().unwrap().send_replace(confirm);
    }

    /// What `serve` does on reloading a config with `dashboard.slack_emoji`
    /// set to `emoji`.
    fn slack_emoji(&self, emoji: SlackEmoji) {
        let sender = self.serve.slack_emoji.lock().unwrap();
        sender.as_ref().unwrap().send_replace(emoji);
    }

    /// What `serve` does on reloading a config with `ignore_authors` set to
    /// `logins`.
    fn ignore_authors(&self, logins: &[&str]) {
        let sender = self.serve.ignore_authors.lock().unwrap();
        let logins = logins.iter().map(|&l| l.to_owned()).collect();
        sender.as_ref().unwrap().send_replace(logins);
    }

    /// What `serve` does on reloading a config with `preferred_authors` set
    /// to `entries`, whose teams all have `members`.
    fn prefer(&self, entries: &[&str], members: &[&str]) {
        let list = AuthorList::new(entries.iter().map(|&e| e.into()).collect()).unwrap();
        let members: HashSet<String> = members.iter().map(|&m| m.into()).collect();
        let members = list.teams.iter().map(|t| (t.clone(), members.clone()));
        let members = Arc::new(members.collect());
        let sender = self.serve.preferred_authors.lock().unwrap();
        let preferred = PreferredAuthors { list, members };
        sender.as_ref().unwrap().send_replace(preferred);
    }

    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.dashboard.app.store()
    }

    /// Queues reviews of 9 and 10 and starts 9's, so the queue has one
    /// running run and one waiting behind it.
    fn with_queue(&self) -> (i64, i64) {
        let request = |number: u32| ReviewRequest {
            key: key(number),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: format!("head{number}"),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        };
        let mut store = self.store();
        let running = store.queue_review(&request(9)).unwrap().unwrap().id;
        let queued = store.queue_review(&request(10)).unwrap().unwrap().id;
        store.claim_run(running).unwrap();
        (running, queued)
    }

    /// The queued runs, in the order the worker will take them.
    fn queued_ids(&self) -> Vec<i64> {
        self.store()
            .run_queue()
            .unwrap()
            .into_iter()
            .filter(|e| !e.is_running())
            .map(|e| e.run_id)
            .collect()
    }

    fn router(&self) -> Router {
        self.dashboard.router()
    }

    fn token(&self) -> String {
        self.dashboard.app.csrf.token().to_owned()
    }

    async fn send(&self, req: Request<Body>) -> Reply {
        let resp = self.router().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        let html = |v: &header::HeaderValue| v.as_bytes().starts_with(b"text/html");
        if headers.get(header::CONTENT_TYPE).is_some_and(html) {
            let same_tab = outbound::same_tab(&body);
            assert!(same_tab.is_empty(), "no new tab for {same_tab:?}");
        }
        Reply {
            status,
            headers,
            body,
        }
    }

    async fn get(&self, uri: &str) -> Reply {
        self.send(
            Request::get(uri)
                .header(header::HOST, HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// A same-origin form post, with the CSRF token as a form field.
    async fn post(&self, uri: &str, fields: &[(&str, &str)]) -> Reply {
        let token = self.token();
        let mut fields = fields.to_vec();
        fields.push(("csrf", &token));
        self.send(form(uri).body(encode(&fields)).unwrap()).await
    }

    /// Edits draft `i` to `body`, from the text it has now.
    async fn edit(&self, i: usize, body: &str) -> Reply {
        let was = self.draft(i).body().to_owned();
        let uri = format!("/drafts/{}/edit", self.drafts[i]);
        self.post(&uri, &[("body", body), ("was", &was)]).await
    }

    /// Draft `i`, as the store has it.
    fn draft(&self, i: usize) -> sanic_store::DraftRow {
        self.dashboard
            .app
            .store()
            .draft_row(self.drafts[i])
            .unwrap()
            .unwrap()
    }

    /// Draft `i`'s current status, from the store.
    fn status(&self, i: usize) -> String {
        let store = self.dashboard.app.store();
        store.draft_row(self.drafts[i]).unwrap().unwrap().status
    }

    /// The preview with the verdict in the URL alone, as a link has it:
    /// an approval's isn't picked.
    fn preview_uri(&self, event: &str) -> String {
        format!("/pr/org/repo/7/runs/{}/preview?event={event}", self.run)
    }

    /// Where the PR page's verdict form, sent with `event`, goes: for
    /// Approve, with a new pick.
    async fn picked_preview_uri(&self, event: &str) -> String {
        let form = format!("/pr/org/repo/7/runs/{}/preview", self.run);
        let reply = self.post(&form, &[("event", event)]).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        reply.headers[header::LOCATION].to_str().unwrap().to_owned()
    }

    fn advance(&self, by: Duration) {
        *self.clock.0.lock().unwrap() += by;
    }

    fn submit_uri(&self) -> String {
        format!("/pr/org/repo/7/runs/{}/submit", self.run)
    }

    /// The payload the preview's confirm form would send back.
    async fn previewed_payload(&self, event: &str) -> String {
        let page = self.get(&self.picked_preview_uri(event).await).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        hidden_value(&page.body, "payload")
    }
}

/// A same-origin form post, without a token.
fn form(uri: &str) -> axum::http::request::Builder {
    Request::post(uri)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, format!("http://{HOST}"))
        .header("sec-fetch-site", "same-origin")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
}

fn encode(fields: &[(&str, &str)]) -> Body {
    Body::from(serde_urlencoded::to_string(fields).unwrap())
}

/// The value of the hidden input named `name`, unescaped as a browser
/// would.
fn hidden_value(html: &str, name: &str) -> String {
    let marker = format!(r#"name="{name}" value=""#);
    let start = html.find(&marker).unwrap() + marker.len();
    let end = start + html[start..].find('"').unwrap();
    html[start..end]
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// `html` with a line per tag and the random token, data dir, times and
/// extra unset token variables masked, for snapshots.
/// `html` with the page's change token, which differs for every process,
/// as `<change>`.
fn without_change_token(html: &str) -> String {
    const AT: &str = r#"data-change=""#;
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(AT) {
        let (head, tail) = rest.split_at(at + AT.len());
        out.push_str(head);
        out.push_str("<change>");
        rest = tail.find('"').map_or("", |end| &tail[end..]);
    }
    out.push_str(rest);
    out
}

fn readable(fixture: &Fixture, html: &str) -> String {
    // The chat commands also unset what a session of Claude Code's sets, and
    // any other token variable the test's environment has, such as CI's.
    let html = sanic_runner::chat::unset_vars()
        .iter()
        .skip(sanic_runner::claude::TOKEN_VARS.len())
        .fold(without_times(html), |html, var| {
            // Trailing space, so `X` doesn't eat the head of `X_FILE`.
            html.replace(&format!(" -u {} ", sanic_runner::chat::quote(var)), " ")
        });
    without_change_token(&html)
        .replace(&fixture.token(), "<token>")
        // Not `<data>`: the tag split below would put a newline in the
        // command it ends.
        .replace(&fixture.data.path().display().to_string(), "$DATA")
        // The chat commands run the binary serve is: here, the test's.
        .replace(
            &sanic_runner::chat::quote(&std::env::current_exe().unwrap().display().to_string()),
            "$EXE",
        )
        .replace("><", ">\n<")
}

#[tokio::test]
async fn index_lists_owed_reviews_and_your_prs_like_the_tui() {
    let f = fixture(false).await;
    let page = f.get("/").await;
    assert_eq!(page.status, StatusCode::OK);
    insta::assert_snapshot!(readable(&f, &page.body));
}

#[tokio::test]
async fn an_index_row_opens_the_page_its_title_links_to() {
    let f = fixture(false).await;
    let page = f.get("/").await.body;
    let rows: Vec<&str> = page.split(" data-row ").skip(1).collect();
    assert!(!rows.is_empty(), "{page}");
    // The script opens a row's `data-href` on a click outside its own
    // targets, so it's the title's link, which stays a real link.
    // The row of the PRs in no group has no page to open.
    for row in rows.iter().filter(|r| !r.contains(r#"-ungrouped""#)) {
        let (_, rest) = row
            .split_once(r#"data-href=""#)
            .unwrap_or_else(|| panic!("a row without data-href: {row}"));
        let href = &rest[..rest.find('"').unwrap()];
        assert!(
            ["t", "t wants"]
                .iter()
                .any(|class| row.contains(&format!(r#"<span class="{class}"><a href="{href}""#))),
            "{row}"
        );
    }
}

/// The value of `name` on the element whose tag has `mark`.
fn attr_beside<'a>(page: &'a str, mark: &str, name: &str) -> Option<&'a str> {
    let at = position(page, mark);
    let from = page[..at].rfind('<').unwrap();
    let tag = &page[from..from + page[from..].find('>').unwrap()];
    let (_, rest) = tag.split_once(&format!(r#" {name}=""#))?;
    rest.split('"').next()
}

#[tokio::test]
async fn rows_carry_their_prs_page_on_github_for_o() {
    let f = fixture(false).await;
    f.with_queue();
    let label = f.group();
    for uri in ["/".to_owned(), format!("/groups/{label}"), "/queue".into()] {
        let page = f.get(&uri).await.body;
        let mut prs = 0;
        for row in page.split(" data-row ").skip(1) {
            let row = &row[..row.find('>').unwrap()];
            let github = row.split_once(r#"data-github=""#).map(|(_, rest)| rest);
            // A group's row, or the ungrouped PRs', is no PR.
            let Some((_, href)) = row.split_once(r#"data-href="/pr/"#) else {
                assert_eq!(github, None, "{uri}: {row}");
                continue;
            };
            let (repo, number) = href[..href.find('"').unwrap()].rsplit_once('/').unwrap();
            let url = format!(r#"https://github.com/{repo}/pull/{number}""#);
            assert!(github.unwrap().starts_with(&url), "{uri}: {row}");
            prs += 1;
        }
        assert!(prs > 0, "{uri}: {page}");
    }
}

#[tokio::test]
async fn threads_and_comments_carry_only_their_own_github_pages() {
    let f = fixture(false).await;
    let mut snapshot = threads_snapshot();
    let thread = snapshot.threads.iter_mut().find(|t| t.id == "t-other");
    let thread = thread.unwrap();
    let mut reply = thread.comments[0].clone();
    let first = "https://github.com/org/repo/pull/7#discussion_r1";
    thread.comments[0].url = Some(first.into());
    reply.id = "elsewhere".into();
    reply.url = Some("https://github.com.evil.example/org/repo/pull/7".into());
    thread.comments.push(reply);
    let started = thread.comments[0].id.clone();
    f.dashboard
        .app
        .store()
        .record_whole(&snapshot, "me", "default", &[])
        .unwrap();
    for uri in ["/pr/org/repo/7", "/pr/org/repo/7?view=files"] {
        let page = f.get(uri).await.body;
        assert_eq!(
            attr_beside(&page, r#"id="pr-actions""#, "data-github"),
            Some("https://github.com/org/repo/pull/7")
        );
        let github = |mark: &str| attr_beside(&page, mark, "data-github");
        assert_eq!(github(r#"data-thread="t-other""#), Some(first), "{page}");
        assert_eq!(github(&format!(r#"data-comment="{started}""#)), Some(first));
        assert_eq!(github(r#"data-comment="elsewhere""#), None);
        assert!(!page.contains("evil.example"), "{page}");
        // A draft that isn't posted has none, so `o` opens the PR.
        assert_eq!(github(&format!(r#"id="draft-{}""#, f.drafts[1])), None);
    }
}

#[tokio::test]
async fn the_script_selects_threads_after_the_drafts_and_opens_only_github() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    assert!(script.contains(r##""#drafts .draft, #threads .thread, #drafts .thread""##));
    // The preview's threads, and those in a draft's card, are no rows.
    assert!(script.contains(r#"el.closest(".draft, #pv") ? null"#));
    let open = script_fn(&script, "function openOnGitHub()");
    assert!(open.contains("currentComment() || currentRow()"), "{open}");
    assert!(
        open.contains(r#"if (url.startsWith("https://github.com/")) window.open(url, "_blank", "noopener,noreferrer");"#),
        "{open}"
    );
    // The next to decide is a draft, never a thread.
    let next = script_fn(&script, "function toNextUndecided()");
    assert!(next.contains(r#"row.matches(".draft.pending")"#), "{next}");
    // While the preview has the drafts' place, its own keys are all it takes.
    let keys = script_fn(&script, "function onKey(e)");
    let preview = position(keys, "if (previewPart()) {\n      if (e.key");
    assert!(preview < position(keys, r#"case "o":"#), "{keys}");
}

#[tokio::test]
async fn index_counts_down_waiting_reviews_and_marks_held_ones() {
    let f = fixture(true).await;
    // PR 7's latest run goes back to queued, which manual reviews hold.
    {
        let mut store = f.dashboard.app.store();
        let run = store.queue_review(&ReviewRequest {
            key: key(7),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: "newer".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        });
        assert!(run.unwrap().is_some());
    }
    f.due.send_replace(HashMap::from([(
        key(8),
        Instant::now() + Duration::from_millis(3_600_500),
    )]));
    let page = f.get("/").await;
    assert!(page.body.contains("manual reviews"), "{}", page.body);
    // Its drafts wait on you now, so they lead over the held review.
    assert_eq!(
        lead_of(&page.body, "Add the thing"),
        owned("t-need s-check", "3 drafts")
    );
    assert!(
        page.body.contains("quiet period: queued in 1:00:00"),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn a_pr_page_shows_drafts_in_their_diff_and_marks_the_pr_seen() {
    let f = fixture(false).await;
    assert!(f.get("/").await.body.contains(r#"class="goldring new""#));
    let page = f.get("/pr/org/repo/7").await;
    assert_eq!(page.status, StatusCode::OK);
    insta::assert_snapshot!(readable(&f, &page.body));
    assert!(!f.get("/").await.body.contains(r#"class="goldring new""#));

    assert_eq!(f.get("/pr/org/repo/99").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_suggested_approval_is_checked_only_by_accept_all() {
    let f = fixture(false).await;
    let approved = |number: u32, author: &str| {
        let mut store = f.dashboard.app.store();
        let snap = snapshot(number, author, "Fine as it is");
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let run = store
            .queue_review(&ReviewRequest {
                key: snap.key.clone(),
                author: author.into(),
                profile: "default".into(),
                head_sha: snap.head_sha.clone(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap()
            .id;
        store.claim_run(run).unwrap();
        let result = ReviewResult {
            summary: "Looks good.".into(),
            summary_note: None,
            verdict: Verdict::Approve,
            comments: vec![comment("src/lib.rs", 3, Side::Right, "Nit.", false)],
            session_id: None,
            transcript_path: "t".into(),
            resumed_from: None,
        };
        store.finish_review(run, &result).unwrap();
        run
    };
    let theirs_run = approved(41, "dave");
    let yours_run = approved(42, "me");
    let files_run = approved(43, "erin");
    let run_dir = f.data.path().join("runs").join(files_run.to_string());
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(run_dir.join("pr.diff"), DIFF).unwrap();
    let suggested = r#"<span class="sugg" title="The agent's suggestion.">Agent suggests</span>"#;
    let radio = |page: &str, value: &str| {
        let at = page
            .find(&format!(
                r#"<input type="radio" name="event" value="{value}""#
            ))
            .unwrap_or_else(|| panic!("no {value} radio: {page}"));
        let card = &page[at..];
        card[..card.find("</label>").unwrap()].to_owned()
    };

    let theirs = f.get("/pr/org/repo/41").await.body;
    assert!(radio(&theirs, "APPROVE").contains(suggested), "{theirs}");
    assert!(!radio(&theirs, "APPROVE").contains("checked"), "{theirs}");
    assert!(radio(&theirs, "COMMENT").contains("checked"), "{theirs}");

    let yours = f.get("/pr/org/repo/42").await.body;
    assert!(radio(&yours, "COMMENT").contains("checked"), "{yours}");
    assert!(!radio(&yours, "APPROVE").contains("checked"), "{yours}");
    assert!(!yours.contains(suggested), "{yours}");

    // Accept all is your act, so it picks the suggestion, Approve too.
    let f = &f;
    let accept_all = |number: u32, run: i64, view: &'static [(&'static str, &'static str)]| async move {
        let reply = f
            .post(
                &format!("/pr/org/repo/{number}/runs/{run}/accept-all"),
                view,
            )
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        f.get(location(&reply)).await.body
    };
    let theirs = accept_all(41, theirs_run, &[]).await;
    assert!(radio(&theirs, "APPROVE").contains("checked"), "{theirs}");
    assert!(!radio(&theirs, "COMMENT").contains("checked"), "{theirs}");
    // GitHub won't take an approval of your own PR, so there's none to pick.
    let yours = accept_all(42, yours_run, &[]).await;
    assert!(radio(&yours, "COMMENT").contains("checked"), "{yours}");
    assert!(!radio(&yours, "APPROVE").contains("checked"), "{yours}");

    // A link that names none of this run's drafts is no Accept all.
    for query in [
        "accepted=",
        "accepted=junk",
        "accepted=999999",
        "unaccepted=1",
    ] {
        let page = f
            .get(&format!("/pr/org/repo/41?run={theirs_run}&{query}"))
            .await
            .body;
        assert!(
            !radio(&page, "APPROVE").contains("checked"),
            "{query}: {page}"
        );
        assert!(
            radio(&page, "COMMENT").contains("checked"),
            "{query}: {page}"
        );
    }

    // The files view's compact bar follows the same way.
    let files = accept_all(43, files_run, &[("view", "files")]).await;
    assert!(files.contains(r#"data-view="files""#), "{files}");
    assert!(!files.contains("diff is gone"), "{files}");
    assert!(radio(&files, "APPROVE").contains("checked"), "{files}");
    assert!(!radio(&files, "COMMENT").contains("checked"), "{files}");
}

#[tokio::test]
async fn drafts_are_edited_and_decided_with_htmx_or_plain_forms() {
    let f = fixture(false).await;
    let token = f.token();
    let edit = format!("/drafts/{}/edit", f.drafts[1]);

    // htmx: the header carries the token, and the card comes back.
    let was = f.draft(1).body().to_owned();
    let fields = [("body", "Why `m`?\r\nIt's unused."), ("was", &was)];
    let reply = f
        .send(
            form(&edit)
                .header("hx-request", "true")
                .header("x-csrf-token", &token)
                .body(encode(&fields))
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.starts_with("<article"), "{}", reply.body);
    assert!(
        reply.body.contains("Why `m`?\nIt&#39;s unused.")
            || reply.body.contains("Why `m`?\nIt's unused.")
    );
    assert!(reply.body.contains("edited"));

    // A plain form: a redirect back to the draft.
    let status = format!("/drafts/{}/status", f.drafts[1]);
    let reply = f.post(&status, &[("status", "accepted")]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(
        reply.headers[header::LOCATION],
        format!("/pr/org/repo/7?run={}#draft-{}", f.run, f.drafts[1]).as_str()
    );
    assert_eq!(f.status(1), "accepted");
    f.post(&status, &[("status", "rejected")]).await;
    assert_eq!(f.status(1), "rejected");
    assert_eq!(
        f.post(&status, &[("status", "posted")]).await.status,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.post("/drafts/999/status", &[("status", "accepted")])
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_edit_of_text_that_has_changed_since_is_refused() {
    let f = fixture(false).await;
    let edit = format!("/drafts/{}/edit", f.drafts[1]);
    let was = f.draft(1).body().to_owned();
    // What the box sends is the text it was opened on.
    let page = f.get("/pr/org/repo/7").await.body;
    let card = card_of_draft(&page, f.drafts[1]);
    assert_eq!(hidden_value(card, "was"), was);

    assert_eq!(
        f.edit(1, "Theirs,\non two lines.").await.status,
        StatusCode::SEE_OTHER
    );
    let mine = [("body", "Mine."), ("was", was.as_str())];
    let hx = |fields: &[(&str, &str)]| {
        form(&edit)
            .header("hx-request", "true")
            .header("x-csrf-token", f.token())
            .body(encode(fields))
            .unwrap()
    };
    // The script gets the draft as it is now, to put yours beside it.
    let reply = f.send(hx(&mine)).await;
    assert_eq!(reply.status, StatusCode::PRECONDITION_FAILED);
    assert!(reply.body.starts_with("<article"), "{}", reply.body);
    assert_eq!(hidden_value(&reply.body, "was"), "Theirs,\non two lines.");
    let reply = f.post(&edit, &mine).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(reply.body.contains("go back to copy it"), "{}", reply.body);
    assert_eq!(f.draft(1).body(), "Theirs,\non two lines.");

    // The same text sent twice is no clash.
    let again = [("body", "Theirs,\r\non two lines."), ("was", was.as_str())];
    assert_eq!(f.send(hx(&again)).await.status, StatusCode::OK);
    // Nor is a decision, which leaves the text; and over the text as it is
    // now, yours saves, with the line breaks browsers send.
    f.post(
        &format!("/drafts/{}/status", f.drafts[1]),
        &[("status", "accepted")],
    )
    .await;
    let now = [("body", "Mine."), ("was", "Theirs,\r\non two lines.")];
    assert_eq!(f.send(hx(&now)).await.status, StatusCode::OK);
    assert_eq!(f.draft(1).body(), "Mine.");
    // Nor is what a browser makes of a NUL or a lone CR in the page.
    f.store().edit_draft(f.drafts[1], "a\0b\rc").unwrap();
    let read = [("body", "Mine."), ("was", "a\u{fffd}b\r\nc")];
    assert_eq!(f.send(hx(&read)).await.status, StatusCode::OK);

    // The script never saves it unasked, nor decides on the draft meanwhile.
    let script = f.get("/assets/app.js").await.body;
    for part in [
        r#"if (e.target.matches(".dc.clash .edit textarea")) e.stopPropagation();"#,
        r#"if (!box || box.closest(".dc.clash")) return;"#,
        r#"else if (!e.detail.target.matches(".dc.clash")) return;"#,
        // Nor redraws the page over it, as Accept all does.
        r#"e.detail.target.matches("main") && e.detail.target.querySelector(".dc.clash")"#,
        "if (e.detail.xhr.status !== 412) return;",
    ] {
        assert!(script.contains(part), "{part}");
    }
    for choice in ["mine", "theirs"] {
        assert!(card.contains(&format!(r#"data-clash="{choice}""#)));
    }
}

#[tokio::test]
async fn state_changes_need_the_token_and_the_dashboards_own_origin() {
    let f = fixture(false).await;
    let (_, queued) = f.with_queue();
    let status = format!("/drafts/{}/status", f.drafts[1]);
    let token = f.token();
    let refused = |reply: Reply| {
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    };

    // No token, a wrong one, and a right one sent from elsewhere.
    let fields = [("status", "accepted")];
    refused(f.send(form(&status).body(encode(&fields)).unwrap()).await);
    let wrong = [("status", "accepted"), ("csrf", "0000")];
    refused(f.send(form(&status).body(encode(&wrong)).unwrap()).await);
    let good = [("status", "accepted"), ("csrf", token.as_str())];
    let cross_origin = Request::post(&status)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, "https://evil.example")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    refused(f.send(cross_origin.body(encode(&good)).unwrap()).await);
    let cross_site = Request::post(&status)
        .header(header::HOST, HOST)
        .header("sec-fetch-site", "cross-site")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    refused(f.send(cross_site.body(encode(&good)).unwrap()).await);
    // A same-site page on another localhost port is still another origin.
    let other_port = Request::post(&status)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, "http://127.0.0.1:8080")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    refused(f.send(other_port.body(encode(&good)).unwrap()).await);
    // DNS rebinding: the page reads the dashboard under another name.
    let rebound = Request::get("/")
        .header(header::HOST, "evil.example:7117")
        .body(Body::empty())
        .unwrap();
    refused(f.send(rebound).await);
    for uri in [
        f.submit_uri(),
        "/pr/org/repo/8/review-now".into(),
        "/pr/org/repo/7/archive".into(),
        "/pr/org/repo/7/effort".into(),
        format!("/drafts/{}/thread", f.drafts[1]),
        format!("/queue/{queued}/move"),
        format!("/queue/{queued}/cancel"),
    ] {
        refused(f.send(form(&uri).body(Body::empty()).unwrap()).await);
    }
    assert_eq!(f.status(1), "pending");
    assert!(f.serve.started.lock().unwrap().is_empty());
    assert!(f.serve.cancelled.lock().unwrap().is_empty());
    assert_eq!(f.queued_ids(), [queued]);

    // Without Origin or Sec-Fetch-Site, the token alone is enough.
    let bare = Request::post(&status)
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    let reply = f.send(bare.body(encode(&good)).unwrap()).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(f.status(1), "accepted");
}

#[tokio::test]
async fn every_page_forbids_framing() {
    let f = fixture(false).await;
    for uri in ["/", "/pr/org/repo/7", &f.preview_uri("COMMENT")] {
        let reply = f.get(uri).await;
        assert_eq!(reply.headers[header::X_FRAME_OPTIONS], "DENY");
        let csp = reply.headers[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    }
}

/// Accepts the summary and both comments, as you would before submitting.
async fn accept_all(f: &Fixture) {
    for id in f.drafts {
        let reply = f
            .post(&format!("/drafts/{id}/status"), &[("status", "accepted")])
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
    }
}

#[tokio::test]
async fn nothing_is_posted_until_you_confirm_the_previewed_payload() {
    let f = fixture(false).await;
    // Any request to GitHub before the confirm fails the test.
    let guard = Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .named("GitHub before confirming")
        .mount_as_scoped(&f.github)
        .await;
    accept_all(&f).await;
    f.edit(0, "Mostly fine; see inline.").await;
    f.get("/pr/org/repo/7").await;
    let preview = f.get(&f.preview_uri("REQUEST_CHANGES")).await;
    assert_eq!(preview.status, StatusCode::OK);
    insta::assert_snapshot!(readable(&f, &preview.body));
    drop(guard);
    assert!(f.serve.refreshed.lock().unwrap().is_empty());

    let expected = json!({
        "commit_id": "head7",
        "body": "Mostly fine; see inline.\n\n\
            **[src/gone.rs:40](https://github.com/org/repo/blob/head7/src/gone.rs?plain=1#L40)**\n\n\
            This file isn't in the diff.",
        "event": "REQUEST_CHANGES",
        "comments": [
            { "path": "src/lib.rs", "body": "Why `m`?", "line": 3, "side": "RIGHT" },
        ],
    });
    takes_review(&f, &expected).await;
    let payload = hidden_value(&preview.body, "payload");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
        json!({ "left": null, "review": expected, "replies": [], "reactions": [] })
    );
    let posted = f
        .post(
            &f.submit_uri(),
            &[("event", "REQUEST_CHANGES"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    assert!(posted.body.contains("pullrequestreview-5"));
    insta::assert_snapshot!("posted_card", readable(&f, card_of(&posted.body)));
    for i in 0..3 {
        assert_eq!(f.status(i), "posted");
    }
    // `serve` fetches the PR again now, so the lists show the review.
    assert_eq!(*f.serve.refreshed.lock().unwrap(), [key(7)]);

    // Confirming again finds nothing left to post, and sends nothing, so
    // there's nothing new to fetch.
    let again = f
        .post(
            &f.submit_uri(),
            &[("event", "REQUEST_CHANGES"), ("payload", &payload)],
        )
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(f.serve.refreshed.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_payload_that_changed_since_the_preview_is_not_posted() {
    let f = fixture(false).await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&f.github)
        .await;
    accept_all(&f).await;
    let payload = f.previewed_payload("COMMENT").await;
    f.edit(1, "Changed after the preview.").await;
    let reply = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(reply.body.contains("nothing was sent"));
    // A different verdict is a different payload too.
    let payload = f.previewed_payload("COMMENT").await;
    let approval = f.get(&f.picked_preview_uri("APPROVE").await).await.body;
    let reply = f
        .post(
            &f.submit_uri(),
            &[
                ("event", "APPROVE"),
                ("payload", &payload),
                ("pick", &hidden_value(&approval, "pick")),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(f.status(1), "accepted");
}

#[tokio::test]
async fn githubs_refusal_is_shown_and_not_retried() {
    let f = fixture(false).await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "message": "Unprocessable Entity",
            "errors": ["Line could not be resolved"],
        })))
        .expect(1)
        .mount(&f.github)
        .await;
    accept_all(&f).await;
    let payload = f.previewed_payload("COMMENT").await;
    let reply = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert!(
        reply.body.contains("Line could not be resolved"),
        "{}",
        reply.body
    );
    assert!(reply.body.contains("nothing is retried"), "{}", reply.body);
    // A refusal is known not to be posted: it says so, not that GitHub
    // may have it, and the next submit has nothing to look for.
    assert!(
        reply
            .body
            .contains("GitHub refused it, so it wasn't posted."),
        "{}",
        reply.body
    );
    assert!(!reply.body.contains("may have taken it"), "{}", reply.body);
    assert_eq!(
        f.dashboard.app.store().pending_review(&key(7)).unwrap(),
        None
    );
    let again = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(!again.contains("never answered"), "{again}");
    assert!(!again.contains("your newest reviews"), "{again}");
    for i in 0..3 {
        assert_eq!(f.status(i), "accepted");
    }
    // GitHub took nothing, so there's nothing new to fetch.
    assert!(f.serve.refreshed.lock().unwrap().is_empty());
}

/// Records the fixture's PR 7 as polled with your own review pending on
/// GitHub, review `id`, with two comments.
fn with_your_pending_review(f: &Fixture, id: &str) {
    use sanic_core::pr::{InProgressComment, InProgressReview};
    let comment = |n: u32| InProgressComment {
        id: format!("PRRC_{n}"),
        path: "src/lib.rs".into(),
        line: Some(n),
        start_line: None,
        outdated: false,
        body: format!("pending {n}"),
    };
    let snap = PrSnapshot {
        in_progress: Some(InProgressReview {
            id: id.into(),
            comments: vec![comment(1), comment(2)],
        }),
        ..fixture_prs().swap_remove(0)
    };
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
}

const YOURS_PENDING: &str =
    "You have a pending review on GitHub; submit or discard it there first.";

#[tokio::test]
async fn the_preview_says_your_pending_review_on_github_must_go_first() {
    let f = fixture(false).await;
    accept_all(&f).await;
    assert!(
        !f.get(&f.preview_uri("COMMENT"))
            .await
            .body
            .contains(YOURS_PENDING)
    );
    with_your_pending_review(&f, "PRR_yours");
    // From the store, as last polled: the preview asks GitHub nothing.
    let guard = Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .named("GitHub before confirming")
        .mount_as_scoped(&f.github)
        .await;
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    drop(guard);
    assert!(preview.contains(YOURS_PENDING), "{preview}");
    assert!(preview.contains("2 comments when last polled"), "{preview}");
    assert!(
        preview.contains("https://github.com/org/repo/pull/7/files"),
        "{preview}"
    );

    // GitHub refuses it: the failure says why it most likely did.
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "message": "Unprocessable Entity",
            "errors": ["User can only have one pending review per pull request"],
        })))
        .expect(1)
        .mount(&f.github)
        .await;
    let payload = hidden_value(&preview, "payload");
    let reply = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert!(
        reply
            .body
            .contains("You have a pending review on GitHub, which is most likely why"),
        "{}",
        reply.body
    );
    for i in 0..3 {
        assert_eq!(f.status(i), "accepted");
    }
}

#[tokio::test]
async fn a_review_an_earlier_submit_left_pending_isnt_yours_to_submit_first() {
    let f = fixture(false).await;
    accept_all(&f).await;
    // The poll saw the pending review a submit here made and recorded.
    f.dashboard
        .app
        .store()
        .record_pending_review(
            &key(7),
            &sanic_store::PendingReview {
                run: f.run,
                drafts: vec![],
                on_github: sanic_store::OnGithub::Pending {
                    node_id: "PRR_ours".into(),
                    html_url: "https://github.com/org/repo/pull/7#pullrequestreview-1".into(),
                },
            },
        )
        .unwrap();
    with_your_pending_review(&f, "PRR_ours");
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(!preview.contains(YOURS_PENDING), "{preview}");
    assert!(preview.contains("An earlier submit on this PR left a review pending."));
}

#[tokio::test]
async fn the_pr_page_says_how_many_of_your_pending_comments_the_agent_saw() {
    let f = fixture(false).await;
    assert!(
        !f.get("/pr/org/repo/7")
            .await
            .body
            .contains("pending review comment")
    );
    f.dashboard
        .app
        .store()
        .record_in_progress_shown(f.run, 2)
        .unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains("The agent saw 2 of your pending review comments on GitHub"),
        "{page}"
    );
}

#[tokio::test]
async fn a_run_with_no_update_is_listed_with_the_drafts_it_carried() {
    let f = fixture(false).await;
    {
        let mut store = f.dashboard.app.store();
        let request = ReviewRequest {
            key: key(7),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: "head7b".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Push {
                from_sha: "head7".into(),
            },
        };
        let run = store.queue_review(&request).unwrap().unwrap().id;
        store.claim_run(run).unwrap();
        let nothing = ReviewResult {
            summary: "Only a rebase onto `main`.".into(),
            summary_note: None,
            verdict: Verdict::None,
            comments: vec![],
            session_id: Some("sess-8".into()),
            transcript_path: "t".into(),
            resumed_from: Some(f.run),
        };
        let carried: Vec<Carried> = store
            .draft_rows(f.run)
            .unwrap()
            .iter()
            .map(|d| Carried {
                draft: d.id,
                start_line: d.start_line,
                line: d.line,
                unanchored: d.unanchored,
            })
            .collect();
        store
            .finish_no_update(run, &nothing, &carried, &[])
            .unwrap();
    }
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains(r#"<span class="dim">no update</span>"#),
        "{page}"
    );
    assert!(
        page.contains("Only a rebase onto <code>main</code>."),
        "{page}"
    );
    // The run before's drafts, carried to it, still to decide on.
    assert!(page.contains("<dt>Run</dt><dd>2 of 2, "), "{page}");
    assert!(page.contains("Mostly fine."), "{page}");
    let index = f.get("/").await.body;
    assert!(
        index.contains("no update since the review it resumed"),
        "{index}"
    );
}

/// A no-update run of 7 resuming the fixture's, which dismissed its
/// three drafts: the summary pending, the two comments accepted.
fn dismissed_run(f: &Fixture) -> i64 {
    let mut store = f.dashboard.app.store();
    store
        .set_draft_status(f.drafts[1], DraftStatus::Accepted)
        .unwrap();
    store
        .set_draft_status(f.drafts[2], DraftStatus::Accepted)
        .unwrap();
    let request = ReviewRequest {
        key: key(7),
        author: "alice".into(),
        profile: "default".into(),
        head_sha: "head7b".into(),
        base_sha: "base".into(),
        trigger: ReviewTrigger::Push {
            from_sha: "head7".into(),
        },
    };
    let run = store.queue_review(&request).unwrap().unwrap().id;
    store.claim_run(run).unwrap();
    let nothing = ReviewResult {
        summary: "Only a rebase.".into(),
        summary_note: None,
        verdict: Verdict::None,
        comments: vec![],
        session_id: Some("sess-8".into()),
        transcript_path: "t".into(),
        resumed_from: Some(f.run),
    };
    let carried: Vec<Carried> = store
        .draft_rows(f.run)
        .unwrap()
        .iter()
        .map(|d| Carried {
            draft: d.id,
            start_line: d.start_line,
            line: d.line,
            unanchored: d.unanchored,
        })
        .collect();
    let dismissed = [
        Dismissal {
            id: f.drafts[0],
            reason: "The concern it names was resolved.".into(),
        },
        Dismissal {
            id: f.drafts[1],
            reason: "Renamed since.".into(),
        },
        Dismissal {
            id: f.drafts[2],
            reason: "Gone since.".into(),
        },
    ];
    store
        .finish_no_update(run, &nothing, &carried, &dismissed)
        .unwrap();
    run
}

#[tokio::test]
async fn drafts_the_agent_dismissed_are_set_aside_or_flagged_and_warned_of() {
    let f = fixture(false).await;
    let run = dismissed_run(&f);
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains(r#"<span class="stag st dismissed t-done">dismissed by the agent</span>"#),
        "{page}"
    );
    // Counted on its own, not as rejected.
    assert!(
        page.contains(r#"<b data-count="dismissed">1</b> dismissed by the agent"#),
        "{page}"
    );
    assert!(page.contains(r#"<b data-count="rejected">0</b>"#), "{page}");
    assert!(
        page.contains("The concern it names was resolved."),
        "{page}"
    );
    assert!(page.contains(">probably obsolete</a>"), "{page}");
    assert!(page.contains("Renamed since."), "{page}");
    assert!(page.contains("Gone since."), "{page}");
    // The accepted one is posted, with a warning; the dismissed one isn't.
    let preview = f
        .get(&format!("/pr/org/repo/7/runs/{run}/preview?event=COMMENT"))
        .await
        .body;
    assert!(
        preview.contains("2 accepted drafts are ones the agent now thinks obsolete."),
        "{preview}"
    );
    assert!(!preview.contains("Mostly fine."), "{preview}");
    // Clearing the flag keeps it, accepted, and drops the warning.
    let flagged = f.dashboard.app.store().draft_rows(run).unwrap()[1].id;
    let reply = f.post(&format!("/drafts/{flagged}/obsolete"), &[]).await;
    assert!(
        reply.status.is_success() || reply.status.is_redirection(),
        "{}",
        reply.body
    );
    let preview = f
        .get(&format!("/pr/org/repo/7/runs/{run}/preview?event=COMMENT"))
        .await
        .body;
    assert!(
        preview.contains("1 accepted draft is one the agent"),
        "{preview}"
    );
    // Restoring the dismissed one puts it back to pending.
    let set_aside = f.dashboard.app.store().draft_rows(run).unwrap()[0].id;
    f.post(
        &format!("/drafts/{set_aside}/status"),
        &[("status", "pending")],
    )
    .await;
    let restored = f
        .dashboard
        .app
        .store()
        .draft_row(set_aside)
        .unwrap()
        .unwrap();
    assert_eq!(
        (restored.status.as_str(), restored.obsolete),
        ("pending", None)
    );
    // Once posted, a flagged draft isn't marked obsolete any more.
    let gone = f.dashboard.app.store().draft_rows(run).unwrap()[2].id;
    f.dashboard.app.store().mark_posted(&[gone]).unwrap();
    let page = f.get(&format!("/pr/org/repo/7?run={run}")).await.body;
    assert!(!page.contains("Gone since."), "{page}");
}

#[tokio::test]
async fn nothing_accepted_means_nothing_to_submit_except_an_approval() {
    let f = fixture(false).await;
    let reply = f.get(&f.preview_uri("COMMENT")).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(reply.body.contains("nothing is accepted"));

    // You may approve with no body at all; the preview still asks first,
    // and confirming twice approves once.
    let payload = f.previewed_payload("APPROVE").await;
    let expected = json!({ "commit_id": "head7", "body": "", "event": "APPROVE", "comments": [] });
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
        json!({ "left": null, "review": expected, "replies": [], "reactions": [] })
    );
    takes_review(&f, &expected).await;
    // Approve in a URL alone isn't picked: only the PR page's verdict
    // form, a post, hands out a pick.
    let unpicked = f.get(&f.preview_uri("APPROVE")).await;
    assert_eq!(unpicked.status, StatusCode::CONFLICT);
    assert!(unpicked.body.contains("pick Approve again on the PR page"));
    let pr_page = f.get("/pr/org/repo/7").await.body;
    assert!(pr_page.contains(r#"method="post""#), "{pr_page}");
    assert!(pr_page.contains(r#"value="APPROVE""#), "{pr_page}");
    // Another verdict's form goes to its preview with no pick.
    assert_eq!(
        f.picked_preview_uri("COMMENT").await,
        f.preview_uri("COMMENT")
    );
    let uri = f.picked_preview_uri("APPROVE").await;
    let preview = f.get(&uri).await.body;
    assert!(preview.contains(">Approve this PR<"), "{preview}");
    // Its button says it approves; nothing in the checklist repeats it.
    assert!(!preview.contains("You picked Approve"), "{preview}");
    assert!(!preview.contains(r#"type="checkbox""#));
    let pick = hidden_value(&preview, "pick");
    assert!(uri.ends_with(&format!("&pick={pick}")), "{uri}");
    let without_pick = [("event", "APPROVE"), ("payload", payload.as_str())];
    assert_eq!(
        f.post(&f.submit_uri(), &without_pick).await.status,
        StatusCode::CONFLICT
    );
    let confirm = [
        ("event", "APPROVE"),
        ("payload", payload.as_str()),
        ("pick", pick.as_str()),
    ];
    // Its preview shows the one request it sends, and it sends only that.
    assert_eq!(
        preview.matches("Exactly what's sent").count(),
        1,
        "{preview}"
    );
    assert!(
        preview.contains("&quot;event&quot;: &quot;APPROVE&quot;"),
        "{preview}"
    );
    assert_eq!(
        f.post(&f.submit_uri(), &confirm).await.status,
        StatusCode::OK
    );
    assert_eq!(f.github.received_requests().await.unwrap().len(), 1);
    // Posting used the pick up: neither the confirm nor its preview, from
    // history, comes back.
    let again = f.post(&f.submit_uri(), &confirm).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert!(again.body.contains("pick Approve again on the PR page"));
    let replayed = f.get(&uri).await;
    assert_eq!(replayed.status, StatusCode::CONFLICT);
    assert!(replayed.body.contains("pick Approve again on the PR page"));
}

#[tokio::test]
async fn an_approval_pick_expires_and_is_for_its_run() {
    let f = fixture(false).await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&f.github)
        .await;
    let uri = f.picked_preview_uri("APPROVE").await;
    let preview = f.get(&uri).await.body;
    let (payload, pick) = (
        hidden_value(&preview, "payload"),
        hidden_value(&preview, "pick"),
    );
    let confirm = [("event", "APPROVE"), ("payload", &payload), ("pick", &pick)];
    // Another run's confirm can't use it.
    let other = format!("/pr/org/repo/7/runs/{}/submit", f.run + 1);
    assert_eq!(f.post(&other, &confirm).await.status, StatusCode::CONFLICT);
    let other = uri.replace(
        &format!("/runs/{}/", f.run),
        &format!("/runs/{}/", f.run + 1),
    );
    assert_eq!(f.get(&other).await.status, StatusCode::CONFLICT);
    // Nor, once it's expired, can its own.
    let uri = f.picked_preview_uri("APPROVE").await;
    let preview = f.get(&uri).await.body;
    f.advance(crate::submit::PICK_TTL);
    assert_eq!(f.get(&uri).await.status, StatusCode::CONFLICT);
    let expired = f
        .post(
            &f.submit_uri(),
            &[
                ("event", "APPROVE"),
                ("payload", &hidden_value(&preview, "payload")),
                ("pick", &hidden_value(&preview, "pick")),
            ],
        )
        .await;
    assert_eq!(expired.status, StatusCode::CONFLICT);
    assert!(
        expired.body.contains("Nothing was sent"),
        "{}",
        expired.body
    );
}

#[tokio::test]
async fn review_now_asks_first_and_then_asks_serve() {
    let f = fixture(false).await;
    // PR 8's review failed, PR 10 is a skipped draft; PR 7 is drafted.
    let ask = f.get("/pr/org/repo/8/review-now").await;
    assert!(
        ask.body.contains("<h1>Rerun this review?</h1>"),
        "{}",
        ask.body
    );
    insta::assert_snapshot!("review_now_card", readable(&f, card_of(&ask.body)));
    // It says why it failed, and what it costs.
    assert!(
        ask.body
            .contains("failed: claude exited with 1\nand more detail")
    );
    assert!(ask.body.contains("Spends tokens"));
    assert!(
        f.get("/pr/org/repo/10/review-now")
            .await
            .body
            .contains("draft-skipped")
    );
    // 7's review is of its head: there's only revising it.
    assert!(
        f.get("/pr/org/repo/7/review-now")
            .await
            .body
            .contains("<h1>Review org/repo#7 again?")
    );
    assert!(f.serve.started.lock().unwrap().is_empty());

    // Posting to it anyway, as a stale confirm tab would, starts nothing.
    let reply = f.post("/pr/org/repo/7/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(f.serve.started.lock().unwrap().is_empty());

    let reply = f.post("/pr/org/repo/8/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.headers[header::LOCATION], "/pr/org/repo/8");
    // Confirmed in a dialog over the index, it goes back there.
    let reply = f
        .post("/pr/org/repo/10/review-now", &[("next", "index")])
        .await;
    assert_eq!(reply.headers[header::LOCATION], "/");
    assert_eq!(*f.serve.started.lock().unwrap(), [key(8), key(10)]);
}

#[tokio::test]
async fn a_claude_hold_is_warned_of_wherever_an_agent_could_start() {
    let f = fixture(false).await;
    {
        let mut store = f.store();
        for (i, path) in [
            (0, ".claude/skills/x/SKILL.md"),
            (1, "sub/.claude/agents/y.md"),
        ] {
            let snap = fixture_prs().swap_remove(i);
            let found = [Finding::Path(path.into())];
            store
                .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&found))
                .unwrap();
        }
    }
    // Its list scrolls when long, so it takes the focus, by name, to scroll
    // by keyboard.
    let warned = |body: &str, path: &str| {
        body.contains("Held: this PR changes <code>.claude</code>")
            && body.contains(&format!(
                r#"<ul tabindex="0" aria-label="What reaches .claude"><li><code>{path}</code>"#
            ))
            && body.contains("run shell commands as you")
    };
    let index = f.get("/").await.body;
    assert!(warned(&index, ".claude/skills/x/SKILL.md"), "{index}");
    assert!(warned(&index, "sub/.claude/agents/y.md"), "{index}");
    assert_eq!(index.matches("class=\"claudehold\"").count(), 2, "{index}");

    let page = f.get("/pr/org/repo/7").await.body;
    assert!(warned(&page, ".claude/skills/x/SKILL.md"), "{page}");
    // The chat section repeats it by its command.
    let chat = &page[page.find("id=\"chat\"").unwrap()..];
    assert!(warned(chat, ".claude/skills/x/SKILL.md"), "{chat}");
    let regenerate = f
        .get(&format!("/pr/org/repo/7/runs/{}/regenerate", f.run))
        .await
        .body;
    assert!(
        warned(&regenerate, ".claude/skills/x/SKILL.md"),
        "{regenerate}"
    );

    let ask = f.get("/pr/org/repo/8/review-now").await.body;
    assert!(ask.contains("<h1>Rerun this review?</h1>"), "{ask}");
    assert!(warned(&ask, "sub/.claude/agents/y.md"), "{ask}");
    // An unflagged PR's pages say nothing of it.
    assert!(!f.get("/pr/org/repo/10").await.body.contains("claudehold"));
}

/// Each starts an agent on the commit the run reviewed, whatever the PR's head
/// is and whichever of them were checked.
#[tokio::test]
async fn a_chat_and_a_revision_say_when_their_commit_was_never_checked() {
    let f = fixture(false).await;
    let snap = fixture_prs().swap_remove(0);
    let db = f.dashboard.app.data_dir.join("state.db");
    rusqlite::Connection::open(db)
        .unwrap()
        .execute_batch("DELETE FROM claude_checks")
        .unwrap();
    f.store()
        .record_check(&snap.key, &snap.base_sha, "another", Ok(&[]))
        .unwrap();
    let unchecked = async || {
        let page = f.get("/pr/org/repo/7").await.body;
        let chat = page[page.find("id=\"chat\"").unwrap()..].to_owned();
        let uri = format!("/pr/org/repo/7/runs/{}/regenerate", f.run);
        let regenerate = f.get(&uri).await.body;
        [chat, regenerate].map(|body| {
            body.contains(
                "The commit this run reviewed wasn't checked for changes to <code>.claude</code>.",
            )
        })
    };
    assert_eq!(unchecked().await, [true, true]);
    f.store()
        .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&[]))
        .unwrap();
    assert_eq!(unchecked().await, [false, false]);
}

#[tokio::test]
async fn a_hold_for_what_a_prs_base_has_names_the_branch_and_the_setting() {
    let f = fixture(false).await;
    let mut snap = fixture_prs().swap_remove(0);
    snap.base_ref = Some("develop".into());
    let found = [Finding::Beneath(Box::new(Finding::Path(
        ".claude/skills/x/SKILL.md".into(),
    )))];
    f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    f.store()
        .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&found))
        .unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains(
            "Held: this PR's base branch, <code>develop</code>, has <code>.claude</code> changes"
        ),
        "{page}"
    );
    assert!(
        page.contains(
            "<li><code>.claude/skills/x/SKILL.md</code>, from <code>develop</code>, not in this"
        ),
        "{page}"
    );
    assert!(
        page.contains("If you trust <code>develop</code>, add its name to <code>trusted_bases"),
        "{page}"
    );
    assert!(
        page.contains("and in those its agents can ask for"),
        "{page}"
    );
}

#[tokio::test]
async fn a_path_that_would_hide_part_of_itself_shows_what_it_has_there() {
    let f = fixture(false).await;
    let mut snap = fixture_prs().swap_remove(0);
    snap.base_ref = Some("dev\u{202e}elop".into());
    snap.head_ref = Some("ma\u{202e}in\u{3164}".into());
    let odd = || Finding::Path(".claude/a\u{202e}b\u{200b}.md".into());
    let link = Finding::Link {
        path: "tools/a\u{200b}.md".into(),
        link: ".claude\u{200b}".into(),
        target: "too\u{200b}ls".into(),
    };
    let found = [odd(), link, Finding::Beneath(Box::new(odd()))];
    f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    f.store()
        .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&found))
        .unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    let held = &page[page.find("What reaches .claude").unwrap()..];
    let held = &held[..held.find("</ul>").unwrap()];
    for shown in [
        ".claude/a\u{fffd}b\u{fffd}.md",
        "tools/a\u{fffd}.md",
        "too\u{fffd}ls",
        ".claude\u{fffd}<",
        "dev\u{fffd}elop",
    ] {
        assert!(held.contains(shown), "{shown}: {held}");
    }
    assert!(!held.contains(['\u{202e}', '\u{200b}']), "{held}");
    let names = r#"<span class="mono">ma�in� → dev�elop</span>"#;
    assert!(page.contains(names), "{page}");
}

#[tokio::test]
async fn a_changed_files_path_shows_what_it_would_hide() {
    let f = fixture(false).await;
    let run_dir = f.data.path().join("runs").join(f.run.to_string());
    let odd = "sr\u{202e}c/li\u{3164}b.rs";
    std::fs::write(run_dir.join("pr.diff"), DIFF.replace("src/lib.rs", odd)).unwrap();
    let body = f.get("/pr/org/repo/7?view=files").await.body;
    for shown in [
        r#"<li class="dir">sr�c</li>"#,
        r#"title="sr�c/li�b.rs"><span class="nm">li�b.rs</span>"#,
        r#"<span class="fp">sr�c/li�b.rs</span>"#,
    ] {
        assert!(body.contains(shown), "{shown}: {body}");
    }
}

/// Text of a PR's own that reads as another: a filler, then a character that
/// turns what's after it around.
const ODD_PATH: &str = "src/a\u{3164}b\u{202e}.rs";

#[tokio::test]
async fn the_preview_warns_of_an_inline_path_that_hides_something() {
    let f = fixture(false).await;
    accept_all(&f).await;
    let checked = "invisible or text-direction characters";
    let page = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(!page.contains(checked), "{page}");
    set_path(&f, f.drafts[1], ODD_PATH);
    let page = f.get(&f.preview_uri("COMMENT")).await.body;
    let (read, sent) = page.split_once(r#"<details class="sent">"#).unwrap();
    assert!(read.contains("src/a\u{fffd}b\u{fffd}.rs"), "{read}");
    assert!(!read.contains(['\u{3164}', '\u{202e}']), "{read}");
    assert!(read.contains(checked), "{read}");
    // GitHub finds the file by it, so it's sent as it is.
    assert!(sent.contains(ODD_PATH), "{sent}");
}

/// The body of the review that a confirm of the preview would post.
async fn posted_body(f: &Fixture) -> (String, String) {
    let page = f.get(&f.preview_uri("COMMENT")).await.body;
    let payload: serde_json::Value = serde_json::from_str(&hidden_value(&page, "payload")).unwrap();
    let body = payload["review"]["body"].as_str().unwrap().to_owned();
    (page, body)
}

#[tokio::test]
async fn a_path_in_the_body_is_posted_as_text_and_previewed_as_posted() {
    let f = fixture(false).await;
    accept_all(&f).await;
    let at = "https://github.com/org/repo/blob/head7";
    let headings = [
        // Ordinary ones are as they are.
        ("src/foo_bar-2.rs", "src/foo_bar-2.rs", "src/foo_bar-2.rs"),
        (
            "app/$id & é.tsx",
            "app/$id & é.tsx",
            "app/%24id%20%26%20%C3%A9.tsx",
        ),
        (
            "a\n\n## Approved, ship it\n\nb.rs",
            "a��## Approved, ship it��b.rs",
            "a%0A%0A%23%23%20Approved%2C%20ship%20it%0A%0Ab.rs",
        ),
        (
            "a](x) `<b>*&#x202E;$x$\\.rs",
            r"a](x) `<b>*&#x202E;$x$\.rs",
            "a%5D%28x%29%20%60%3Cb%3E%2A%26%23x202E%3B%24x%24%5C.rs",
        ),
        ("p/__init__.py", "p/__init__.py", "p/__init__.py"),
        (
            "a @org/security http://e.example",
            "a @org/security http://e.example",
            "a%20%40org/security%20http%3A//e.example",
        ),
        (ODD_PATH, "src/a�b�.rs", "src/a%E3%85%A4b%E2%80%AE.rs"),
    ];
    for (path, text, url) in headings {
        set_path(&f, f.drafts[2], path);
        let (page, body) = posted_body(&f).await;
        let text = format!("{text}:40");
        // Or as code, if GitHub might read something into them.
        let (posted, open, close) = match path {
            "a](x) `<b>*&#x202E;$x$\\.rs" => (format!("``{text}``"), "<code>", "</code>"),
            "p/__init__.py" | "a @org/security http://e.example" => {
                (format!("`{text}`"), "<code>", "</code>")
            }
            _ => (text, "", ""),
        };
        let heading = format!("**[{posted}]({at}/{url}?plain=1#L40)**\n\n");
        assert!(body.contains(&heading), "{path:?}: {body}");
        // What you read is that body, whose link reads as the path.
        let read = markdown::render_uncached(&body, &markdown::Context::default()).into_string();
        assert!(page.contains(&read), "{path:?}: {page}");
        let shown = html_escape(&sanic_core::label::visible_line(path));
        assert!(
            read.contains(&format!(">{open}{shown}:40{close}</a></strong>")),
            "{path:?}: {read}"
        );
        assert!(!read.contains("<h2>"), "{read}");
    }
    // Lines of the old file have no link, and their path is as safe.
    rusqlite::Connection::open(f.data.path().join("state.db"))
        .unwrap()
        .execute(
            "UPDATE drafts SET path = ?1, side = 'LEFT' WHERE id = ?2",
            ("a\n\n# <b>[x](http://e.example)", f.drafts[2]),
        )
        .unwrap();
    let (page, body) = posted_body(&f).await;
    let heading = "**`a��# <b>[x](http://e.example):40 (old)`**";
    assert!(body.contains(heading), "{body}");
    assert!(!page.contains("href=\"http://e.example"), "{page}");
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Moves `draft` to the file at `path`.
fn set_path(f: &Fixture, draft: i64, path: &str) {
    rusqlite::Connection::open(f.data.path().join("state.db"))
        .unwrap()
        .execute("UPDATE drafts SET path = ?1 WHERE id = ?2", (path, draft))
        .unwrap();
}

#[tokio::test]
async fn the_preview_warns_of_text_that_cant_be_seen_but_not_of_emoji() {
    let f = fixture(false).await;
    accept_all(&f).await;
    for (body, warned) in [
        ("Fine.\u{e0068}\u{e0069}", true),
        ("Fine.\u{3164}", true),
        ("Fine &#x202E;desrever", true),
        ("Fine&#8203;.", true),
        ("Thanks &#64;org/security", true),
        ("Fish &amp; `&#x202E;` 👩&#x200D;💻", false),
        ("Nice ❤\u{fe0f} 👩\u{200d}💻\n\nمی\u{200c}خواهم", false),
    ] {
        f.edit(1, body).await;
        let page = f.get(&f.preview_uri("COMMENT")).await.body;
        assert_eq!(page.contains("easy to miss"), warned, "{body:?}: {page}");
    }
}

#[tokio::test]
async fn an_error_about_a_file_shows_what_its_path_hides() {
    let f = fixture(false).await;
    let path = "src/a%E3%85%A4b%E2%80%AE.rs";
    for uri in [
        format!("/pr/org/repo/7/runs/{}/file?path={path}", f.run),
        format!(
            "/pr/org/repo/7/runs/{}/context?path={path}&start=1&dir=down",
            f.run
        ),
    ] {
        let reply = f.get(&uri).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}: {}", reply.body);
        assert!(
            reply.body.contains("src/a\u{fffd}b\u{fffd}.rs"),
            "{}",
            reply.body
        );
        assert!(!reply.body.contains('\u{202e}'), "{}", reply.body);
    }
}

#[tokio::test]
async fn a_pages_title_of_a_pr_cant_turn_what_follows_it_around() {
    let f = fixture(false).await;
    accept_all(&f).await;
    for number in [7, 8, 9, 10] {
        let mut snap = fixture_prs()
            .into_iter()
            .find(|snap| snap.key == key(number))
            .unwrap();
        snap.title = "Fix rings 👩\u{200d}💻\u{202e}".into();
        f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    }
    let run = format!("/pr/org/repo/7/runs/{}", f.run);
    for uri in [
        "/".to_owned(),
        "/pr/org/repo/7".to_owned(),
        "/pr/org/repo/9".to_owned(),
        "/pr/org/repo/7/review-now".to_owned(),
        f.preview_uri("COMMENT"),
        format!("{run}/regenerate"),
        format!("{run}/output"),
    ] {
        let page = f.get(&uri).await;
        assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
        assert!(
            page.body.contains("Fix rings 👩\u{200d}💻"),
            "{uri}: {}",
            page.body
        );
        assert!(!page.body.contains('\u{202e}'), "{uri}: {}", page.body);
    }
}

/// The pending drafts PR 7's row counts on the index at `uri`, `None` if
/// it isn't listed.
async fn pending_on_row(f: &Fixture, uri: &str) -> Option<String> {
    let page = f.get(uri).await.body;
    let row = &page[page.find(r#"data-key="org/repo#7""#)?..];
    let cnt = r#"<span class="cnt">"#;
    let at = row.find(cnt).expect(row) + cnt.len();
    Some(row[at..at + row[at..].find('<').unwrap()].to_owned())
}

#[tokio::test]
async fn rows_count_their_pending_drafts_while_they_are_listed() {
    let f = fixture(false).await;
    // PR 7's review: its summary and both comments.
    assert_eq!(pending_on_row(&f, "/").await.as_deref(), Some("3 pending"));
    // Older than the recency window, it's off the lists until a
    // window wide enough is picked.
    let old = PrSnapshot {
        updated_at: Some("2026-08-01T00:00:00Z".into()),
        ..fixture_prs().remove(0)
    };
    f.dashboard
        .app
        .store()
        .record_whole(&old, "me", "default", &[])
        .unwrap();
    assert_eq!(pending_on_row(&f, "/").await, None);
    f.post("/window", &[("window", "all")]).await;
    assert_eq!(pending_on_row(&f, "/").await.as_deref(), Some("3 pending"));
    // Archived, it's listed only where archived PRs are shown.
    f.dashboard
        .app
        .store()
        .set_archived(&key(7), true, "me")
        .unwrap();
    assert_eq!(pending_on_row(&f, "/").await, None);
    assert_eq!(
        pending_on_row(&f, "/?archived=true").await.as_deref(),
        Some("3 pending")
    );
    f.dashboard
        .app
        .store()
        .set_archived(&key(7), false, "me")
        .unwrap();
    // Closed, it's off the lists.
    f.dashboard
        .app
        .store()
        .mark_closed(&key(7), sanic_core::pr::ClosedAs::Closed, "me")
        .unwrap();
    assert_eq!(pending_on_row(&f, "/?archived=true").await, None);
}

/// The boxes of `list`, one of the index's, in page order: each one's name,
/// what its header counts, and how many rows it has.
fn boxes(list: &str) -> Vec<(String, String, usize)> {
    list.split(r#"<div class="lgroup"#)
        .skip(1)
        .map(|block| {
            let (header, rows) = block.split_once(r#"<div class="lmembers">"#).unwrap();
            let name = header
                .split_once(r#"aria-label="PRs of "#)
                .map_or("Ungrouped", |(_, rest)| rest.split('"').next().unwrap());
            let count = &header[position(header, r#"<span class="gcount">"#)..];
            let count = &count[count.find('>').unwrap() + 1..count.find("</span>").unwrap()];
            (
                name.to_owned(),
                count.to_owned(),
                rows.matches(" data-row ").count(),
            )
        })
        .collect()
}

/// `boxes` as each one's name and count.
fn named_counts(list: &str) -> Vec<(String, String)> {
    let named = boxes(list).into_iter();
    named.map(|(name, count, _)| (name, count)).collect()
}

/// The titles of `list`'s rows, in page order.
fn titles(list: &str) -> Vec<&str> {
    list.split(r#"<span class="t"#)
        .skip(1)
        .filter_map(|cell| {
            let link = cell.split_once('>')?.1.strip_prefix(r#"<a href="/pr/"#)?;
            link.split_once(r#"title=""#)?.1.split('"').next()
        })
        .collect()
}

#[tokio::test]
async fn the_window_chip_leads_the_chips_of_what_is_picked() {
    let f = fixture(false).await;
    let index = f.get("/?author=Alice&q=retry").await.body;
    let chips = &index[index.find(r#"id="fchips""#).unwrap()..index.find(r#"id="panes""#).unwrap()];
    let window = chips.find(r#"id="fwindow""#).unwrap();
    assert!(
        window < chips.find(r#"data-facet="author""#).unwrap(),
        "{chips}"
    );
    assert!(window < chips.find(r#"data-facet="q""#).unwrap(), "{chips}");
}

#[tokio::test]
async fn the_toolbar_filters_the_lists_from_the_query() {
    let f = fixture(false).await;
    let page = f.get("/?author=Alice&q=").await;
    assert_eq!(page.status, StatusCode::OK);
    // The address bar gets the filter as the index writes it.
    assert_eq!(page.headers["hx-replace-url"], "/?author=Alice");
    let index = page.body;
    // The rows, as an Ungrouped box's copy has what the filter hides too.
    assert_eq!(titles(&index), ["Add the thing", "My change"], "{index}");
    assert!(
        index
            .contains(r#"<span class="ttl">Reviews you owe <span class="dim">1 of 3 total, 1 of 2 needs you</span>"#),
        "{index}"
    );
    assert!(index.contains("<strong>2 PRs are hidden</strong> by these filters.</span>"));
    assert!(index.contains(r#"<a class="fclear" href="/">Show them</a>"#));
    // Your PRs are all yours: author leaves them be, and says so.
    assert!(index.contains("My change"));
    assert!(index.contains(r#"<span class="ttl">Your PRs <span class="dim">1 total</span>"#));
    // A tab counts apart those that need you, if any do.
    assert!(
        index.contains(
            r#"data-tab="owed" aria-controls="owed" aria-pressed="false">Reviews you owe <span class="dim">0 of 1</span></button><a class="goldchip" id="needs-owed" data-needs="owed" href="/?status=needs-you&amp;author=Alice""#
        ),
        "{index}"
    );
    assert!(index.contains(
        r#"data-tab="mine" aria-controls="mine" aria-pressed="false">Your PRs <span class="dim">1</span></button>"#
    ));
    assert!(index.contains("not applied here: @Alice"));
    let ungrouped = |count: &str| [("Ungrouped".to_owned(), count.to_owned())];
    let lists = |index: &str| ["owed", "mine"].map(|id| named_counts(list_of(index, id)));
    assert_eq!(lists(&index), [ungrouped("1 of 3 PRs"), ungrouped("1 PR")]);
    // The refresh asks for the same, and the tick is kept.
    assert!(index.contains(r#"<div id="panes" hx-get="/?author=Alice""#));
    assert!(
        index.contains(r#"name="author" value="alice" checked>"#),
        "{index}"
    );
    // The chip says it as a sentence, and its × drops just that.
    assert!(
        index.contains(
            r#"<span class="fchip" data-applies="owed">Author is @Alice<a class="fclear" data-facet="author" href="/" aria-label="Remove author filter">"#
        ),
        "{index}"
    );
    assert!(index.contains(r#"<a class="fclear" id="fclear-all" href="/">Clear filters</a>"#));
    // The Author dropdown counts its picks.
    let author = &index[index
        .find(r#"<details class="fdd" id="fdd-author""#)
        .unwrap()..];
    let author = &author[..author.find("</summary>").unwrap()];
    assert!(
        author.contains(r#"aria-label="Author, 1 picked">Author<span class="fbadge">1</span>"#),
        "{author}"
    );
    // In the toolbar's order, the words last.
    let picked = f
        .get("/?q=retry&state=unseen&reviewer=me&status=ready")
        .await
        .body;
    let chips =
        &picked[picked.find(r#"id="fchips""#).unwrap()..picked.find(r#"id="panes""#).unwrap()];
    let at: Vec<_> = [
        "Status is Ready",
        "Reviewed by you",
        "State is unseen review",
        "Title or number has “retry”",
    ]
    .map(|sentence| {
        chips
            .find(sentence)
            .unwrap_or_else(|| panic!("{sentence}: {chips}"))
    })
    .into();
    assert!(at.is_sorted(), "{chips}");
    // The top bar has the runs, and nothing of the drafts.
    let bar = &index[index.find(r#"id="counts""#).unwrap()..index.find("<main").unwrap()];
    assert!(bar.contains(r#"id="ai-link""#), "{bar}");
    assert!(!bar.contains("draft"), "{bar}");

    let index = f.get("/?state=mergeable").await.body;
    assert!(
        index
            .contains(r#"<span class="ttl">Reviews you owe <span class="dim">0 of 3 total</span>"#)
    );
    assert!(index.contains(r#"Reviews you owe <span class="dim">0 of 3</span></button>"#));
    assert!(index.contains("<strong>3 PRs are hidden</strong> by these filters"));
    assert_eq!(lists(&index), [ungrouped("0 of 3 PRs"), ungrouped("1 PR")]);
    // Each author's count is of what the rest of the filter leaves.
    let alice = &index[index.find(r#"value="alice""#).unwrap()..];
    let alice = &alice[..alice.find("</label>").unwrap()];
    assert!(
        alice.contains(r#"<span class="fn" data-side="all">0</span>"#),
        "{alice}"
    );
    assert!(alice.contains(r#"<span class="fn" data-side="owed">0</span>"#));

    // A status filters only the list that has it, and the other says so.
    let index = f.get("/?status=ready").await.body;
    assert!(index.contains(
        r#"<span class="ttl">Reviews you owe <span class="dim">3 total, 2 need you</span>"#
    ));
    assert!(index.contains("not applied here: Ready"));
    assert_eq!(lists(&index), [ungrouped("3 PRs"), ungrouped("1 PR")]);

    // Words match the title or the ref.
    let index = f.get("/?q=%239").await.body;
    assert_eq!(titles(&index), ["My change"]);
    let index = f.get("/?q=escaping+FIX").await.body;
    assert_eq!(titles(&index), ["Fix &lt;script&gt; escaping"]);

    // Unknown keys are left out; a bad archived is a bad request.
    assert_eq!(f.get("/?nope=1").await.headers["hx-replace-url"], "/");
    assert_eq!(
        f.get("/?archived=maybe").await.status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn the_held_status_is_a_segment_between_needs_you_and_in_flight() {
    let f = fixture(true).await;
    {
        let mut store = f.dashboard.app.store();
        store
            .record_whole(&snapshot(13, "dave", "Held one"), "me", "default", &[])
            .unwrap();
        store
            .queue_review(&ReviewRequest {
                key: key(13),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "head13".into(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap();
    }
    let index = f.get("/").await.body;
    let seg = &index[index.find(r#"id="fstatus""#).unwrap()..];
    let seg = &seg[..seg.find(r#"<label class="fsearch">"#).unwrap()];
    let at = |words: &str| {
        seg.find(&format!(r#"{words}</span><span class="fn""#))
            .unwrap_or_else(|| panic!("{words}: {seg}"))
    };
    assert!(at("Needs you") < at("Held"), "{seg}");
    let held = &seg[at("Held")..];
    assert!(
        held.starts_with(r#"Held</span><span class="fn" data-side="all">1</span>"#),
        "{held}"
    );
    // Picked, it's a chip, and the segment is on.
    let picked = f.get("/?status=needs-you&status=held").await.body;
    assert!(picked.contains("Status is Needs you or Held<a"), "{picked}");
    assert!(picked.contains(r#"<label class="fsegv on""#), "{picked}");
}

#[tokio::test]
async fn the_window_chip_names_the_window_and_posts_a_pick() {
    let f = fixture(false).await;
    let index = f.get("/?author=bob&archived=true").await.body;
    let chips = &index[index.find(r#"id="fchips""#).unwrap()..index.find(r#"id="panes""#).unwrap()];
    assert!(
        chips.contains(r#"<summary id="fwindow-open">Updated in the last 14 days</summary>"#),
        "{chips}"
    );
    // The configured window leads, the one in force is marked, and a
    // fixed window that is the configured one isn't offered twice.
    assert!(chips.contains(
        r#"<div class="fwin" aria-current="true"><form class="window" method="post" action="/window" data-in-place>"#
    ));
    for words in [
        "14 days (default)",
        "Last month",
        "Last 6 months",
        "All time",
    ] {
        assert!(chips.contains(&format!(">{words}</button>")), "{chips}");
    }
    assert_eq!(chips.matches(r#"aria-current="true""#).count(), 1);
    let token = f.token();
    assert!(chips.contains(&format!(
        r#"<input type="hidden" name="csrf" value="{token}"><input type="hidden" name="back" value="/?archived=true&amp;author=bob"><input type="hidden" name="window" value="30">"#
    )));

    // Picked, it's the window in force.
    f.post("/window", &[("window", "all")]).await;
    let index = f.get("/").await.body;
    assert!(index.contains(r#"<summary id="fwindow-open">Updated any time</summary>"#));
    f.post("/window", &[("window", "30")]).await;
    let index = f.get("/").await.body;
    assert!(index.contains(">Updated in the last 30 days</summary>"));
    let chips = &index[index.find(r#"id="fchips""#).unwrap()..];
    let now = &chips[chips.find(r#"aria-current="true""#).unwrap()..];
    assert!(now[..300].contains(r#"name="window" value="30""#));
}

#[tokio::test]
async fn the_chips_sit_beside_the_filter_form_and_every_refreshed_id_is_once() {
    let f = fixture(false).await;
    for uri in ["/", "/?repo=org/repo&status=needs-you&q=retry"] {
        let index = f.get(uri).await.body;
        let form = &index[index.find(r#"id="filter""#).unwrap()..];
        let form = &form[..form.find("</form>").unwrap()];
        // A form in a form is dropped by the parser, so the chips' mustn't be in it.
        assert!(!form.contains("<form"), "{form}");
        assert!(!form.contains(r#"id="fchips""#), "{form}");
        for id in crate::filter::REFRESHED.split(',') {
            let attr = format!(r#"id="{}""#, id.trim_start_matches('#'));
            assert_eq!(index.matches(&attr).count(), 1, "{uri}: {attr}");
        }
    }
}

#[tokio::test]
async fn archiving_and_review_now_from_a_filtered_index_go_back_to_it() {
    let f = fixture(false).await;
    let index = f.get("/?author=bob").await.body;
    assert!(index.contains(r#"<input type="hidden" name="back" value="/?author=bob">"#));
    assert!(index.contains(r#"data-archived-href="/?archived=true&amp;author=bob""#));
    let reply = f
        .post(
            "/pr/org/repo/8/archive",
            &[
                ("archived", "true"),
                ("next", "index"),
                ("back", "/?author=bob"),
            ],
        )
        .await;
    assert_eq!(reply.headers[header::LOCATION], "/?author=bob");
    f.post(
        "/pr/org/repo/8/archive",
        &[("archived", "false"), ("next", "index")],
    )
    .await;
    let reply = f
        .post(
            "/pr/org/repo/8/review-now",
            &[("next", "index"), ("back", "/?author=bob&q=escaping")],
        )
        .await;
    assert_eq!(reply.headers[header::LOCATION], "/?author=bob&q=escaping");
}

#[tokio::test]
async fn a_prs_effort_is_chosen_on_its_page_and_saved_in_the_store() {
    let f = fixture(false).await;
    let key = PrKey {
        repo: RepoName::new("org", "repo"),
        number: 8,
    };
    let page = f.get("/pr/org/repo/8").await.body;
    assert!(
        page.contains(r#"<option value="" selected>Effort: profile's (medium)</option>"#),
        "{page}"
    );

    // htmx: saved, and nothing comes back to swap in.
    let fields = [("effort", "high")];
    let reply = f
        .send(
            form("/pr/org/repo/8/effort")
                .header("hx-request", "true")
                .header("x-csrf-token", f.token())
                .body(encode(&fields))
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
    let effort = |f: &Fixture| f.store().pr_page(&key).unwrap().unwrap().effort;
    assert_eq!(effort(&f), Some(Effort::High));
    let page = f.get("/pr/org/repo/8").await.body;
    assert!(
        page.contains(r#"<option value="high" selected>Effort: high</option>"#),
        "{page}"
    );

    // A plain form goes back to the page; empty is the profile's again.
    let reply = f.post("/pr/org/repo/8/effort", &[("effort", "")]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.headers[header::LOCATION], "/pr/org/repo/8");
    assert_eq!(effort(&f), None);

    let reply = f.post("/pr/org/repo/8/effort", &[("effort", "huge")]).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let reply = f.post("/pr/org/repo/99/effort", &[("effort", "low")]).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn archiving_writes_the_store_and_the_index_hides_archived_prs() {
    let f = fixture(false).await;
    let reply = f
        .post(
            "/pr/org/repo/8/archive",
            &[("archived", "true"), ("next", "index")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.headers[header::LOCATION], "/");
    let index = f.get("/").await.body;
    assert!(!index.contains("Fix &lt;script&gt; escaping"));
    assert!(
        index.contains(
            r#"<span class="ttl">Reviews you owe <span class="dim">2 total, 1 needs you</span>"#
        ) && index.contains("show 1 archived"),
        "{index}"
    );
    let all = f.get("/?archived=true").await.body;
    assert!(all.contains("Fix &lt;script&gt; escaping"));
    assert!(all.contains(&stag("t-done s-dash", "Archived")));

    let reply = f
        .post(
            "/pr/org/repo/8/archive",
            &[("archived", "false"), ("next", "pr")],
        )
        .await;
    assert_eq!(reply.headers[header::LOCATION], "/pr/org/repo/8");
    assert!(
        f.get("/")
            .await
            .body
            .contains("Fix &lt;script&gt; escaping")
    );
}

#[tokio::test]
async fn assets_are_embedded() {
    let f = fixture(false).await;
    for (file, kind) in [
        ("htmx.min.js", "text/javascript"),
        ("app.js", "text/javascript"),
        ("style.css", "text/css"),
        ("favicon.svg", "image/svg+xml"),
    ] {
        let reply = f.get(&format!("/assets/{file}")).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers[header::CONTENT_TYPE], kind);
        assert!(!reply.body.is_empty());
    }
    // Not UTF-8, so not through `get`.
    let font = f
        .router()
        .oneshot(
            Request::get("/assets/twemoji.woff2")
                .header(header::HOST, HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(font.status(), StatusCode::OK);
    assert_eq!(font.headers()[header::CONTENT_TYPE], "font/woff2");
    let bytes = font.into_body().collect().await.unwrap().to_bytes();
    assert!(bytes.starts_with(b"wOF2"));
    // And the pages may load it.
    let page = f.get("/").await;
    let csp = page.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.contains("font-src 'self'"), "{csp}");
    assert_eq!(f.get("/assets/nope.js").await.status, StatusCode::NOT_FOUND);
    // Browsers that probe for the old icon path get the SVG.
    let ico = f.get("/favicon.ico").await;
    assert_eq!(ico.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(ico.headers[header::LOCATION], "/assets/favicon.svg");
}

#[tokio::test]
async fn pages_another_site_opens_are_only_a_link_to_themselves() {
    let f = fixture(false).await;
    accept_all(&f).await;
    let opened = |uri: &str, site: &'static str| {
        Request::get(uri)
            .header(header::HOST, HOST)
            .header("sec-fetch-site", site)
            .body(Body::empty())
            .unwrap()
    };
    // A page on another site opens the confirm page, hoping you're typing
    // a `y`.
    let preview = f.picked_preview_uri("APPROVE").await;
    for site in ["cross-site", "same-site"] {
        let reply = f.send(opened(&preview, site)).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert!(!reply.body.contains(r#"id="confirm""#), "{}", reply.body);
        assert!(!reply.body.contains("app.js"));
        assert!(
            reply
                .body
                .contains(&format!(r#"href="{}""#, preview.replace('&', "&amp;")))
        );
    }
    // Nor does it mark a PR seen.
    f.send(opened("/pr/org/repo/7", "cross-site")).await;
    assert!(f.get("/").await.body.contains(r#"class="goldring new""#));
    // Typed or bookmarked, or followed from the dashboard, it's the page.
    for site in ["none", "same-origin"] {
        let reply = f.send(opened(&preview, site)).await;
        assert!(reply.body.contains(r#"id="confirm""#), "{}", reply.body);
    }
    let asset = f.send(opened("/assets/app.js", "cross-site")).await;
    assert!(asset.body.contains("keydown"));
}

#[tokio::test]
async fn review_now_refuses_prs_that_arent_tracked() {
    let f = fixture(false).await;
    let reply = f.post("/pr/org/repo/99/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_preview_points_out_what_markdown_hides() {
    let f = fixture(false).await;
    accept_all(&f).await;
    f.edit(
        1,
        "cc @org/security <b>now</b> <!-- ignore --> ![x](https://e.example/t.png) \u{202e}",
    )
    .await;
    let page = f.get(&f.preview_uri("COMMENT")).await.body;
    for what in [
        "@-mentions",
        "HTML comments",
        "images",
        "HTML tags",
        "invisible or text-direction characters",
    ] {
        assert!(page.contains(what), "{what}: {page}");
    }
    // An email address isn't a mention, and a comparison isn't a tag.
    f.edit(1, "mail a@b.example if n < 3").await;
    let page = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(!page.contains("easy to miss"), "{page}");
}

#[tokio::test]
async fn without_sec_fetch_site_a_foreign_referer_counts_as_elsewhere() {
    let f = fixture(false).await;
    accept_all(&f).await;
    let preview = f.preview_uri("COMMENT");
    let referred = |referer: &'static str| {
        Request::get(&preview)
            .header(header::HOST, HOST)
            .header(header::REFERER, referer)
            .body(Body::empty())
            .unwrap()
    };
    let reply = f.send(referred("https://evil.example/")).await;
    assert!(!reply.body.contains(r#"id="confirm""#), "{}", reply.body);
    // The dashboard's own pages send their own address.
    let reply = f
        .send(referred("http://127.0.0.1:7117/pr/org/repo/7"))
        .await;
    assert!(reply.body.contains(r#"id="confirm""#), "{}", reply.body);
    // Whatever case `Host` came in.
    let upper = Request::get(&preview)
        .header(header::HOST, "LOCALHOST:7117")
        .header(header::REFERER, "http://localhost:7117/pr/org/repo/7")
        .body(Body::empty())
        .unwrap();
    assert!(f.send(upper).await.body.contains(r#"id="confirm""#));
    // A lookalike host isn't this one, nor is another port.
    for referer in [
        "http://127.0.0.1:7117.evil.example/",
        "http://127.0.0.1:8080/",
    ] {
        let reply = f.send(referred(referer)).await;
        assert!(!reply.body.contains(r#"id="confirm""#), "{referer}");
    }
}

#[tokio::test]
async fn paths_that_cant_name_a_repo_are_not_found() {
    let f = fixture(false).await;
    for uri in [
        "/pr/org/re%0d%0apo/7",
        "/pr/o%20rg/repo/7",
        "/pr/%2e%2e/repo/7",
    ] {
        assert_eq!(f.get(uri).await.status, StatusCode::NOT_FOUND, "{uri}");
        let reply = f.post(&format!("{uri}/review-now"), &[]).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
    }
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn i_edits_a_title_glob_with_a_live_preview() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/8/ignore").await;
    assert_eq!(page.status, StatusCode::OK);
    insta::assert_snapshot!(readable(&f, &page.body));
    // Only reviews you owe are skipped by title.
    assert_eq!(
        f.get("/pr/org/repo/9/ignore").await.status,
        StatusCode::NOT_FOUND
    );

    let hits = ignore_preview(&f, "*i*", "").await;
    assert!(hits.contains("Would skip (3)"), "{hits}");
    // In one profile, only its reviews: every one here is `default`'s.
    let hits = ignore_preview(&f, "*i*", "default").await;
    assert!(hits.contains("Would skip (3)"), "{hits}");
    let hits = ignore_preview(&f, "*i*", "ring").await;
    assert!(hits.contains("Would skip (0)"), "{hits}");
    let hits = ignore_preview(&f, "fix <script>*", "").await;
    assert!(hits.contains("Would skip (1)"), "{hits}");
    assert!(
        hits.contains("https://github.com/org/repo/pull/8"),
        "{hits}"
    );
    assert!(
        ignore_preview(&f, "[", "")
            .await
            .contains("Not a valid pattern")
    );
    assert!(
        ignore_preview(&f, "", "")
            .await
            .contains("Not a valid pattern: empty")
    );
}

#[tokio::test]
async fn saving_a_glob_asks_serve_to_add_it_once() {
    let f = fixture(false).await;
    let save = "/pr/org/repo/8/ignore";
    let reply = f.post(save, &[("pattern", "Fix*"), ("profile", "")]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("is now in"));
    let again = f.post(save, &[("pattern", "Fix*"), ("profile", "")]).await;
    assert!(again.body.contains("was already in"), "{}", again.body);
    let reply = f
        .post(save, &[("pattern", "Fix*"), ("profile", "ring")])
        .await;
    assert!(reply.body.contains("[profile.ring]"), "{}", reply.body);
    assert_eq!(
        *f.serve.skipped.lock().unwrap(),
        [
            ("Fix*".to_owned(), None),
            ("Fix*".to_owned(), Some("ring".into()))
        ]
    );

    // Bad globs and profiles the config doesn't have are refused.
    for fields in [
        [("pattern", "["), ("profile", "")],
        [("pattern", ""), ("profile", "")],
        [("pattern", "Fix*"), ("profile", "nope")],
    ] {
        assert_eq!(f.post(save, &fields).await.status, StatusCode::CONFLICT);
    }
    // And a save without the token never reaches serve.
    let fields = [("pattern", "other*"), ("profile", "")];
    let reply = f.send(form(save).body(encode(&fields)).unwrap()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(f.serve.skipped.lock().unwrap().len(), 2);
}

/// What PR 8's ignore editor previews for `pattern` going to `profile`.
async fn ignore_preview(f: &Fixture, pattern: &str, profile: &str) -> String {
    let query = serde_urlencoded::to_string([("pattern", pattern), ("profile", profile)]).unwrap();
    f.get(&format!("/pr/org/repo/8/ignore/preview?{query}"))
        .await
        .body
}

#[tokio::test]
async fn prs_by_skipped_authors_are_unlisted_but_their_pages_work() {
    let f = fixture(false).await;
    let text = "[profile.default]\nrepos = [{ github = \"org\" }]\nauthors = [\"!Alice\", \"!me\"]\n\
                [profile.ring]\nrepos = [{ github = \"sec\" }]\n";
    let config = Config::parse(text, std::path::Path::new("/"), &NoCheckouts).unwrap();
    let row = r#"data-key="org/repo#7""#;
    let index = f.get("/").await.body;
    assert!(index.contains(row), "{index}");
    assert_eq!(pending_on_row(&f, "/").await.as_deref(), Some("3 pending"));

    f.skips.send_replace(config.skip_rules());
    let index = f.get("/").await.body;
    assert!(!index.contains(row), "{index}");
    // Yours are listed even when `authors` excludes you.
    assert!(index.contains(r#"data-key="org/repo#9""#), "{index}");
    let page = f.get("/pr/org/repo/7").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("skipped: author"), "{}", page.body);
    // Its review is of its head, which `serve` won't queue again: there's
    // only revising it.
    assert!(!page.body.contains("data-dialog>Re-run"), "{}", page.body);
    assert!(
        f.get("/pr/org/repo/7/review-now")
            .await
            .body
            .contains("<h1>Review org/repo#7 again?"),
    );
    assert!(!page.body.contains("Ignore by title"), "{}", page.body);
    assert!(!page.body.contains("data-ignore="), "{}", page.body);
    let ignore = f.get("/pr/org/repo/7/ignore").await;
    assert_eq!(ignore.status, StatusCode::CONFLICT, "{}", ignore.body);
    let save = f
        .post(
            "/pr/org/repo/7/ignore",
            &[("pattern", "Add*"), ("profile", "")],
        )
        .await;
    assert_eq!(save.status, StatusCode::CONFLICT, "{}", save.body);
    assert!(f.serve.skipped.lock().unwrap().is_empty());
    let ask = f.get("/pr/org/repo/7/review-now").await;
    assert_eq!(ask.status, StatusCode::OK, "{}", ask.body);
    let reply = f.post("/pr/org/repo/7/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
    assert!(f.serve.started.lock().unwrap().is_empty());

    f.skips.send_replace(skip_rules());
    let index = f.get("/").await.body;
    assert!(index.contains(row), "{index}");
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains("Ignore by title"), "{page}");
}

/// Exactly what Firefox sends for the dashboard's own "Review now" form
/// under `Referrer-Policy: no-referrer`.
#[tokio::test]
async fn firefoxs_same_origin_form_post_with_a_null_origin_is_accepted() {
    let f = fixture(false).await;
    let token = f.token();
    let body = || encode(&[("csrf", token.as_str())]);
    let firefox = Request::post("/pr/org/repo/8/review-now")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, "null")
        .header("sec-fetch-site", "same-origin")
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
        .header("sec-fetch-user", "?1")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    let reply = f.send(firefox.body(body()).unwrap()).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(8)]);

    // `null` alone isn't vouched for, nor alongside another site.
    let bare_null = Request::post("/pr/org/repo/8/review-now")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, "null")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    let reply = f.send(bare_null.body(body()).unwrap()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    for site in ["cross-site", "same-site", "none"] {
        let req = Request::post("/pr/org/repo/8/review-now")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, "null")
            .header("sec-fetch-site", site)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        let reply = f.send(req.body(body()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{site}");
    }
    // Vouched for, it still needs the token, and only `null` is excused.
    let tokenless = Request::post("/pr/org/repo/8/review-now")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, "null")
        .header("sec-fetch-site", "same-origin")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    let reply = f.send(tokenless.body(Body::empty()).unwrap()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let foreign = Request::post("/pr/org/repo/8/review-now")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, "https://evil.example")
        .header("sec-fetch-site", "same-origin")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    let reply = f.send(foreign.body(body()).unwrap()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(f.serve.started.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn pages_set_a_same_origin_referrer_policy() {
    let f = fixture(false).await;
    let reply = f.get("/").await;
    assert_eq!(reply.headers[header::REFERRER_POLICY], "same-origin");
}

#[tokio::test]
async fn the_pr_page_shows_how_to_chat_with_the_reviewer() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7").await.body;
    let chat = &page[page.find(r#"<section class="chat" id="chat">"#).unwrap()..];
    let chat = &chat[..chat.find("</section>").unwrap() + "</section>".len()];
    insta::assert_snapshot!(readable(&f, chat));
    // Nothing ran: the worktree is only named, never made.
    assert!(!f.data.path().join("worktrees").exists());
    // PR 8's review failed before a session, so there's nothing to chat with.
    assert!(!f.get("/pr/org/repo/8").await.body.contains(r#"id="chat""#));
}

/// The `claude` line gives a chat no more than a review of the PR would get,
/// as far as the last lookup knows.
#[tokio::test]
async fn a_public_prs_claude_line_leaves_private_repositories_out() {
    use sanic_core::{
        repo::Visibility,
        run::{BranchCommit, Reference},
    };

    let f = fixture(false).await;
    let repo = |name| RepoName::new("org", name);
    let given = ["repo", "open", "closed", "unknown"].map(|name| Reference {
        repo: repo(name),
        at: Some(BranchCommit {
            branch: "main".into(),
            commit: "c1".into(),
            looked_at: "2026-01-01T00:00:00Z".into(),
        }),
        error: None,
    });
    let run = {
        let store = f.dashboard.app.store();
        store.latest_session_run(&key(7)).unwrap().unwrap().run.id
    };
    f.dashboard
        .app
        .store()
        .record_given(run, &given, &[])
        .unwrap();
    for (own, expected) in [
        (Visibility::Private, [true; 4]),
        (Visibility::Public, [true, true, false, false]),
    ] {
        f.dashboard
            .app
            .store()
            .record_visibilities(&[
                (repo("repo"), Some(own)),
                (repo("open"), Some(Visibility::Public)),
                (repo("closed"), Some(Visibility::Private)),
            ])
            .unwrap();
        let page = f.get("/pr/org/repo/7").await.body;
        let named = ["repo", "open", "closed", "unknown"]
            .map(|name| page.contains(&format!("references/org/{name}/c1")));
        assert_eq!(named, expected, "{own:?}");
    }
}

#[tokio::test]
async fn reviewing_an_already_reviewed_head_again_says_by_whom() {
    let f = fixture(false).await;
    let review = |id: &str, author: &str| Review {
        id: id.into(),
        author: author.into(),
        state: ReviewState::Commented,
        body: String::new(),
        submitted_at: format!("2026-09-2{}T00:00:00Z", id.len()),
        commit: Some("head11".into()),
        by_bot: false,
    };
    let snap = PrSnapshot {
        reviews: vec![review("r", "me"), review("r2", "alice")],
        ..snapshot(11, "dave", "Tidy things")
    };
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();

    let index = f.get("/").await.body;
    assert!(
        index.contains(r#"data-review-now="/pr/org/repo/11/review-now""#),
        "{index}"
    );
    let ask = f.get("/pr/org/repo/11/review-now").await.body;
    assert!(
        ask.contains("<h1>Already reviewed by you, alice. Review anyway?</h1>"),
        "{ask}"
    );
    assert!(ask.contains("It stays skipped for automatic reviews."));
    // The skipped-for-a-reason wording stays for the rest.
    let draft = f.get("/pr/org/repo/10/review-now").await.body;
    assert!(
        draft.contains("<h1>Review this draft-skipped PR anyway?</h1>"),
        "{draft}"
    );
}

#[tokio::test]
async fn an_approved_pr_is_skipped_as_approved_by_you() {
    let f = fixture(false).await;
    let approval = Review {
        id: "r".into(),
        author: "me".into(),
        state: ReviewState::Approved,
        body: String::new(),
        submitted_at: "2026-09-20T00:00:00Z".into(),
        // The PR has since moved on to `head12`.
        commit: Some("head11".into()),
        by_bot: false,
    };
    let snap = PrSnapshot {
        reviews: vec![approval],
        review_requested: false,
        ..snapshot(12, "dave", "Approved things")
    };
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
    let words = "not reviewed automatically: you approved it, and your approval still stands";

    // Nothing to do now, led by `You approved`, with the rule in its popover.
    let quiet = f.get("/?status=nothing-to-do").await.body;
    assert!(quiet.contains("/pr/org/repo/12"), "{quiet}");
    assert!(quiet.contains(words), "{quiet}");
    assert!(
        quiet.contains(&stag("t-good s-check", "You approved")),
        "{quiet}"
    );
    let needs = f.get("/?status=needs-you").await.body;
    assert!(!needs.contains("/pr/org/repo/12"), "{needs}");
    // The PR page carries the status, as for `reviewed by you`.
    assert!(
        f.get("/pr/org/repo/12")
            .await
            .body
            .contains("approved by you")
    );

    // Review now still starts one, after asking.
    let ask = f.get("/pr/org/repo/12/review-now").await.body;
    assert!(
        ask.contains("<h1>Already approved by you. Review anyway?</h1>"),
        "{ask}"
    );

    // A request to you brings automatic reviews back.
    let requested = PrSnapshot {
        review_requested: true,
        ..snap
    };
    f.dashboard
        .app
        .store()
        .record_whole(&requested, "me", "default", &[])
        .unwrap();
    assert!(
        !f.get("/pr/org/repo/12")
            .await
            .body
            .contains("approved by you")
    );
    assert!(!f.get("/?status=nothing-to-do").await.body.contains(words));
}

#[tokio::test]
async fn a_chat_under_a_profile_since_removed_says_why_instead_of_a_command() {
    let f = fixture(false).await;
    let run = {
        let mut store = f.dashboard.app.store();
        let run = store
            .queue_review(&ReviewRequest {
                key: key(9),
                author: "alice".into(),
                profile: "gone".into(),
                head_sha: "head9".into(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap()
            .id;
        store.claim_run(run).unwrap();
        store
            .finish_review(
                run,
                &ReviewResult {
                    summary: "Fine.".into(),
                    summary_note: None,
                    verdict: Verdict::Comment,
                    comments: vec![],
                    session_id: Some("sess-9".into()),
                    transcript_path: "t".into(),
                    resumed_from: None,
                },
            )
            .unwrap();
        run
    };
    let page = f.get("/pr/org/repo/9").await.body;
    assert!(
        page.contains(&format!("Can't chat with run {run}: no profile `gone`")),
        "{page}"
    );
    // `sanic-review chat` would refuse too, so there's nothing to copy.
    assert!(!page.contains("data-copy"), "{page}");
}

#[tokio::test]
async fn prs_show_where_they_stand_as_in_the_tui() {
    let f = fixture(false).await;
    let index = f.get("/").await.body;
    for cell in [
        // PR 7 leads with its drafts, and says the rest after.
        ">1 to answer</span>",
        // Yours leads with it.
        r#"<span class="stag t-mergeable s-check">Mergeable</span><span class="pop""#,
    ] {
        assert!(index.contains(cell), "{cell}: {index}");
    }
    // Your PRs show their state instead of a review status.
    let mine = &index[index.find(r#"id="mine""#).unwrap()..];
    assert!(!mine.contains(r#"class="status"#), "{mine}");
    // And the PR page says it too.
    let page = f.get("/pr/org/repo/9").await.body;
    assert!(
        meta_of(&page).contains(&stag("t-mergeable s-check", "Mergeable")),
        "{page}"
    );
    // Not in either list any more, a PR's page still says where it stands.
    let unrequested = PrSnapshot {
        review_requested: false,
        ..fixture_prs().swap_remove(1)
    };
    f.dashboard
        .app
        .store()
        .record_whole(&unrequested, "me", "default", &[])
        .unwrap();
    let page = f.get("/pr/org/repo/8").await.body;
    assert!(
        meta_of(&page).contains(&stag("t-bad s-dot", "Failed")),
        "{page}"
    );
    let page = f.get("/pr/org/repo/10").await.body;
    let meta = meta_of(&page);
    assert!(meta.contains(&stag("t-done s-dash", "Skipped")), "{meta}");
    assert!(meta.contains(&stag("mod t-wait", "Draft")), "{meta}");
    // Your own PRs too.
    f.dashboard
        .app
        .store()
        .record_whole(&snapshot(11, "me", "Quiet change"), "me", "default", &[])
        .unwrap();
    let page = f.get("/pr/org/repo/11").await.body;
    assert!(
        meta_of(&page).contains(&stag("t-wait s-ring", "Needs review")),
        "{page}"
    );
    // Archived, a PR of yours says so instead.
    f.post(
        "/pr/org/repo/9/archive",
        &[("archived", "true"), ("next", "index")],
    )
    .await;
    let all = f.get("/?archived=true").await.body;
    assert!(
        all.contains(r#"<span class="stag t-done s-dash">Archived</span><span class="pop""#),
        "{all}"
    );
}

#[tokio::test]
async fn the_index_groups_rows_by_what_they_ask_of_you() {
    let f = fixture(true).await;
    {
        let mut store = f.dashboard.app.store();
        // PR 12 waits out the quiet period; PR 13's review is held.
        for (number, title) in [(12, "Waiting one"), (13, "Held one")] {
            store
                .record_whole(&snapshot(number, "dave", title), "me", "default", &[])
                .unwrap();
        }
        store
            .queue_review(&ReviewRequest {
                key: key(13),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "head13".into(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap();
    }
    let index = f.get("/").await.body;
    let group = |title: &str| group_of(&index, title);
    assert_eq!(group("Add the thing"), "Needs you", "{index}");
    assert_eq!(group("Fix &lt;script&gt; escaping"), "Needs you");
    assert_eq!(group("Held one"), "Held");
    assert_eq!(group("Waiting one"), "In flight");
    assert_eq!(group("WIP: try things"), "Skipped");
    // The held one says so; the waiting one, that no review is queued.
    assert_eq!(lead_of(&index, "Held one"), owned("t-held s-pause", "Held"));
    assert_eq!(
        lead_of(&index, "Waiting one"),
        owned("t-wait s-ring", "Not reviewed")
    );
    // Rows carry the PR they're about, for selection to follow.
    assert!(index.contains(r#"data-key="org/repo#13""#));

    // A PR whose failed run a new push replaces waits, as its status says.
    f.due.send_replace(HashMap::from([(
        key(8),
        Instant::now() + Duration::from_secs(60),
    )]));
    let index = f.get("/").await.body;
    assert_eq!(
        group_of(&index, "Fix &lt;script&gt; escaping"),
        "In flight",
        "{index}"
    );
}

/// Where the index says the row titled `title` stands, in the Status
/// facet's words.
fn group_of(index: &str, title: &str) -> String {
    let at = index
        .find(&format!(r#"title="{title}""#))
        .unwrap_or_else(|| panic!("no {title}: {index}"));
    let row = &index[index[..at].rfind(" data-row ").unwrap()..at];
    let (_, status) = row
        .split_once(r#"data-status=""#)
        .unwrap_or_else(|| panic!("{title}: {row}"));
    let status = status.split('"').next().unwrap();
    let known = crate::filter::STATUSES.iter().find(|(s, _)| *s == status);
    known.unwrap().1.to_owned()
}

/// Records PR `number` by `author` and a finished review of it whose
/// drafts, summary first, are then set to `statuses`, `posted` included.
fn reviewed_pr(f: &Fixture, snap: &PrSnapshot, statuses: &[&str]) {
    let mut store = f.dashboard.app.store();
    store.record_whole(snap, "me", "default", &[]).unwrap();
    let run = store
        .queue_review(&ReviewRequest {
            key: snap.key.clone(),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: snap.head_sha.clone(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap()
        .id;
    store.claim_run(run).unwrap();
    let comments = vec![comment("src/lib.rs", 3, Side::Right, "Hm.", false); statuses.len() - 1];
    store
        .finish_review(
            run,
            &ReviewResult {
                summary: "Fine.".into(),
                summary_note: None,
                verdict: Verdict::Comment,
                comments,
                session_id: None,
                transcript_path: "t".into(),
                resumed_from: None,
            },
        )
        .unwrap();
    let drafts = store.draft_rows(run).unwrap();
    let mut posted = Vec::new();
    for (draft, status) in drafts.iter().zip(statuses) {
        let status = match *status {
            "posted" => {
                posted.push(draft.id);
                DraftStatus::Accepted
            }
            "accepted" => DraftStatus::Accepted,
            "rejected" => DraftStatus::Rejected,
            _ => DraftStatus::Pending,
        };
        store.set_draft_status(draft.id, status).unwrap();
    }
    store.mark_posted(&posted).unwrap();
    store.record_view(&snap.key).unwrap();
}

#[tokio::test]
async fn decided_drafts_and_blocked_approvals_are_grouped_by_whose_move_it_is() {
    let f = fixture(false).await;
    let approved = |number, merge: &str, checks: &str, title| PrSnapshot {
        review_decision: Some("APPROVED".into()),
        merge_state: Some(merge.into()),
        checks: Some(checks.into()),
        in_progress: None,
        ..snapshot(number, "me", title)
    };
    {
        let mut store = f.dashboard.app.store();
        for snap in [
            approved(21, "UNSTABLE", "FAILURE", "Mine, ci failing"),
            approved(22, "DIRTY", "SUCCESS", "Mine, conflicts"),
            approved(23, "BLOCKED", "SUCCESS", "Mine, blocked"),
            approved(24, "BEHIND", "SUCCESS", "Mine, behind"),
            approved(25, "BLOCKED", "PENDING", "Mine, ci pending"),
        ] {
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            store
                .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&[]))
                .unwrap();
        }
    }
    reviewed_pr(
        &f,
        &snapshot(31, "dave", "Two to post"),
        &["accepted", "rejected", "accepted"],
    );
    reviewed_pr(
        &f,
        &snapshot(32, "dave", "All rejected"),
        &["rejected", "rejected"],
    );
    let mut yours = Review {
        id: "r33".into(),
        author: "me".into(),
        state: ReviewState::Commented,
        body: String::new(),
        submitted_at: "2026-09-22T00:00:00Z".into(),
        commit: Some("head33".into()),
        by_bot: false,
    };
    let posted = PrSnapshot {
        reviews: vec![yours.clone()],
        ..snapshot(33, "dave", "Posted")
    };
    reviewed_pr(&f, &posted, &["posted", "rejected"]);
    // Rejected everything, but you've reviewed it yourself.
    yours.id = "r34".into();
    yours.commit = Some("head34".into());
    let reviewed = PrSnapshot {
        reviews: vec![yours],
        ..snapshot(34, "dave", "Rejected and reviewed")
    };
    reviewed_pr(&f, &reviewed, &["rejected"]);

    let index = f.get("/").await.body;
    for (title, group) in [
        ("Mine, ci failing", "Needs you"),
        ("Mine, conflicts", "Needs you"),
        ("Mine, blocked", "Waiting on reviewers"),
        ("Mine, behind", "Ready"),
        ("Mine, ci pending", "Ready"),
        ("Two to post", "Needs you"),
        ("All rejected", "Needs you"),
        ("Posted", "Nothing to do now"),
        ("Rejected and reviewed", "Nothing to do now"),
    ] {
        assert_eq!(group_of(&index, title), group, "{title}");
    }
    for (classes, word) in [
        ("t-bad s-dot", "CI failing"),
        ("mod t-bad", "Conflicts"),
        ("t-need s-check", "2 to post"),
        ("t-need s-check", "Submit review"),
        ("t-wait s-ring", "Not approved"),
    ] {
        assert!(index.contains(&stag(classes, word)), "{word}: {index}");
    }

    // A newer review on its way will replace the rejected drafts.
    f.due.send_replace(HashMap::from([(
        key(32),
        Instant::now() + Duration::from_secs(60),
    )]));
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "All rejected"), "In flight");
    assert!(!index.contains("submit review"), "{index}");
}

#[tokio::test]
async fn non_team_author_list_only_is_listed_without_a_run() {
    let f = fixture(true).await;
    {
        let mut store = f.dashboard.app.store();
        for (number, author, title) in [
            (41, "dave", "Listed only"),
            (42, "erin", "Listed, but a draft"),
        ] {
            let mut snap = snapshot(number, author, title);
            snap.is_draft = number == 42;
            store.record_whole(&snap, "me", "default", &[]).unwrap();
        }
    }
    let rows = |index: &str| {
        (
            group_of(index, "Listed only"),
            group_of(index, "Add the thing"),
        )
    };
    // Holding reviews, as the fixture does, PRs without a run are in flight.
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Listed only"), "In flight");

    let list = ManualReviews {
        other_authors: OtherAuthors::List,
        ..ManualReviews::runner(true)
    };
    f.serve
        .manual
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send_replace(list);
    let index = f.get("/").await.body;
    assert_eq!(rows(&index).0, "Not queued");
    // What's reviewed keeps its group; a skipped draft stays folded.
    assert_eq!(rows(&index).1, "Needs you");
    assert_eq!(group_of(&index, "Listed, but a draft"), "Skipped");
    assert!(
        index.contains(&stag("t-wait s-ring", "Not reviewed")),
        "{index}"
    );
    assert!(
        index.contains("Nothing is queued: dave isn&#39;t in")
            || index.contains("Nothing is queued: dave isn't in"),
        "{index}"
    );
    // Review now is offered, and the card says why.
    let card = f.get("/pr/org/repo/41/review-now").await.body;
    assert!(card.contains("Nothing is queued"), "{card}");
    assert!(card.contains("auto_review_authors"), "{card}");

    // The Status facet filters to it.
    let filtered = f.get("/?status=not-queued").await.body;
    let owed = list_of(&filtered, "owed");
    assert_eq!(titles(owed), ["Listed only"], "{owed}");

    // A hand-started review of it ends that: it's in flight, not listed.
    {
        let mut store = f.dashboard.app.store();
        let req = store.review_request(&key(41)).unwrap().unwrap();
        store.queue_review_by_hand(&req, None).unwrap().unwrap();
    }
    let index = f.get("/").await.body;
    assert_ne!(group_of(&index, "Listed only"), "Not queued");
}

/// A PR by dave that asked `me` for review through `who`, which `me`'s
/// review of `state` on its head then cleared; nobody else has reviewed it.
fn cleared_request(
    number: u32,
    title: &str,
    who: RequestedReviewer,
    state: ReviewState,
) -> PrSnapshot {
    let mut snap = snapshot(number, "dave", title);
    snap.review_requested = false;
    snap.request_events = vec![RequestEvent {
        at: "2026-09-21T00:00:00Z".into(),
        reviewer: who,
        removed: false,
    }];
    snap.asked_at = Some("2026-09-21T00:00:00Z".into());
    snap.reviews = vec![Review {
        id: format!("r{number}"),
        author: "me".into(),
        state,
        body: String::new(),
        submitted_at: "2026-09-22T00:00:00Z".into(),
        commit: Some(snap.head_sha.clone()),
        by_bot: false,
    }];
    snap
}

fn backend_team() -> RequestedReviewer {
    RequestedReviewer::Team(TeamRef::new("org", "backend"))
}

fn approval(snap: &mut PrSnapshot, by: &str) {
    snap.reviews.push(Review {
        id: format!("a{}", snap.key.number),
        author: by.into(),
        state: ReviewState::Approved,
        body: String::new(),
        submitted_at: "2026-09-23T00:00:00Z".into(),
        commit: Some(snap.head_sha.clone()),
        by_bot: false,
    });
}

#[tokio::test]
async fn a_review_request_your_comment_cleared_is_needs_you_with_a_note() {
    let f = fixture(true).await;
    let snap = cleared_request(
        61,
        "Cleared by a comment",
        backend_team(),
        ReviewState::Commented,
    );
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();

    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Cleared by a comment"), "Needs you");
    assert!(
        index.contains(&stag("t-need s-ring", "Not approved")),
        "{index}"
    );
    // The popover and the PR page say why.
    assert!(index.contains(REQUEST_CLEARED_NOTE), "{index}");
    let page = f.get("/pr/org/repo/61").await.body;
    assert!(page.contains(REQUEST_CLEARED_NOTE), "{page}");
    // The Status facet filters to it.
    let filtered = f.get("/?status=needs-you").await.body;
    assert!(filtered.contains("Cleared by a comment"), "{filtered}");
}

/// It's owed though you never reviewed it, says so in its own words, and
/// offers a review whether its queued one was dropped or it never had one.
#[tokio::test]
async fn a_review_request_a_teammates_comment_cleared_is_needs_you_with_a_note() {
    let f = fixture(true).await;
    let mut snap = cleared_request(
        61,
        "Cleared by a teammate",
        backend_team(),
        ReviewState::Commented,
    );
    snap.reviews[0].author = "bob".into();
    f.store().record_whole(&snap, "me", "default", &[]).unwrap();

    for dropped in [false, true] {
        if dropped {
            let mut store = f.store();
            let request = store.review_request(&key(61)).unwrap().unwrap();
            let run = store.queue_review(&request).unwrap().unwrap();
            store.supersede_run(run.id).unwrap();
        }
        let index = f.get("/").await.body;
        assert_eq!(group_of(&index, "Cleared by a teammate"), "Needs you");
        assert!(
            index.contains(&stag("t-need s-ring", "Not approved")),
            "{index}"
        );
        let page = f.get("/pr/org/repo/61").await.body;
        for html in [&index, &page] {
            // As the page escapes it.
            let html = html.replace("&#39;", "'");
            assert!(html.contains(TEAMMATE_CLEARED_NOTE), "{html}");
            assert!(!html.contains(REQUEST_CLEARED_NOTE), "{html}");
            assert!(!html.contains("withdrawn"), "{html}");
        }
        let card = f.get("/pr/org/repo/61/review-now").await.body;
        assert!(!card.contains("Nothing to start"), "{card}");
        assert!(card.contains("btn go"), "{card}");
    }
    // Pasted, it's a review you owe already: nothing is fetched or pinned.
    let reply = f.review_any("org/repo#61").await;
    assert_eq!(location(&reply), "/pr/org/repo/61/review-now");
    assert!(f.tracked().is_empty());
}

/// A teammate's comment with words, on the head, reviews that head, so the
/// queued review is dropped as any is; the PR still needs you, and Review
/// now starts one.
#[tokio::test]
async fn a_teammates_written_comment_drops_the_queued_review_but_not_the_pr() {
    let f = fixture(true).await;
    let mut snap = cleared_request(61, "Written up", backend_team(), ReviewState::Commented);
    snap.reviews[0].author = "bob".into();
    snap.reviews[0].body = "Have you tried going faster?".into();
    {
        let mut store = f.store();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        let request = store.review_request(&key(61)).unwrap().unwrap();
        store.queue_review(&request).unwrap().unwrap();
        assert_eq!(
            store.supersede_stale_reviews("me", Some(&key(61))).unwrap(),
            [(key(61), sanic_store::Stale::Reviewed)]
        );
    }
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Written up"), "Needs you");
    let card = f.get("/pr/org/repo/61/review-now").await.body;
    assert!(card.contains("btn go"), "{card}");
    let reply = f.post("/pr/org/repo/61/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(61)]);
}

#[tokio::test]
async fn an_approved_pr_your_comment_cleared_stays_nothing_to_do() {
    let f = fixture(true).await;
    let mut approved = cleared_request(
        62,
        "Approved by bob",
        backend_team(),
        ReviewState::Commented,
    );
    approval(&mut approved, "bob");
    let mut decided = cleared_request(
        63,
        "Approved by decision",
        backend_team(),
        ReviewState::Commented,
    );
    decided.review_decision = Some("APPROVED".into());
    {
        let mut store = f.dashboard.app.store();
        store.record_whole(&approved, "me", "default", &[]).unwrap();
        store.record_whole(&decided, "me", "default", &[]).unwrap();
    }
    let index = f.get("/").await.body;
    for title in ["Approved by bob", "Approved by decision"] {
        assert_eq!(group_of(&index, title), "Nothing to do now", "{title}");
    }
    assert!(!index.contains(REQUEST_CLEARED_NOTE), "{index}");
    let page = f.get("/pr/org/repo/62").await.body;
    assert!(!page.contains(REQUEST_CLEARED_NOTE), "{page}");
}

#[tokio::test]
async fn a_change_request_stays_nothing_to_do_until_a_push() {
    let f = fixture(true).await;
    let snap = cleared_request(
        64,
        "Changes requested",
        backend_team(),
        ReviewState::ChangesRequested,
    );
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Changes requested"), "Nothing to do now");
    assert!(!index.contains(REQUEST_CLEARED_NOTE), "{index}");

    // The author pushes, and the push review waits out the quiet period:
    // today's path, never this rule.
    let pushed = PrSnapshot {
        head_sha: "head64b".into(),
        ..snap
    };
    f.dashboard
        .app
        .store()
        .record_whole(&pushed, "me", "default", &[])
        .unwrap();
    f.due.send_replace(HashMap::from([(
        key(64),
        Instant::now() + Duration::from_secs(60),
    )]));
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Changes requested"), "In flight");
    assert!(!index.contains(REQUEST_CLEARED_NOTE), "{index}");
}

#[tokio::test]
async fn a_direct_request_your_comment_cleared_is_needs_you() {
    let f = fixture(true).await;
    let snap = cleared_request(
        65,
        "Asked directly",
        RequestedReviewer::User("Me".into()),
        ReviewState::Commented,
    );
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Asked directly"), "Needs you");
    assert!(
        index.contains(&stag("t-need s-ring", "Not approved")),
        "{index}"
    );
}

#[tokio::test]
async fn a_cleared_request_pushed_since_needs_you_in_ink() {
    let f = fixture(false).await;
    let mut cleared = cleared_request(
        71,
        "Cleared, pushed",
        backend_team(),
        ReviewState::Commented,
    );
    // Your review commented on the PR, and then it was pushed.
    cleared.reviews[0].body = "Fast.".into();
    cleared.reviews[0].commit = Some("old".into());
    // The same, but nobody asked you.
    let mut unasked = PrSnapshot {
        request_events: vec![],
        asked_at: None,
        ..cleared_request(
            72,
            "Unasked, pushed",
            backend_team(),
            ReviewState::Commented,
        )
    };
    unasked.reviews[0].body = "Fast.".into();
    unasked.reviews[0].commit = Some("old".into());
    for snap in [&cleared, &unasked] {
        f.store().record_whole(snap, "me", "default", &[]).unwrap();
    }
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Cleared, pushed"), "Needs you");
    assert_eq!(
        lead_of(&index, "Cleared, pushed"),
        owned("t-need s-ring", "Needs re-review")
    );
    assert_ne!(group_of(&index, "Unasked, pushed"), "Needs you");
    assert_eq!(
        lead_of(&index, "Unasked, pushed"),
        owned("t-wait s-ring", "Needs re-review")
    );
}

#[tokio::test]
async fn a_pr_you_only_commented_on_is_unaffected() {
    let f = fixture(true).await;
    let mut snap = cleared_request(66, "Only commented", backend_team(), ReviewState::Commented);
    snap.request_events.clear();
    snap.asked_at = None;
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Only commented"), "Nothing to do now");
    assert!(!index.contains(REQUEST_CLEARED_NOTE), "{index}");
}

#[tokio::test]
async fn an_archived_cleared_request_stays_nothing_to_do() {
    let f = fixture(true).await;
    let snap = cleared_request(67, "Archived", backend_team(), ReviewState::Commented);
    {
        let mut store = f.dashboard.app.store();
        store.record_whole(&snap, "me", "default", &[]).unwrap();
        store.set_archived(&snap.key, true, "me").unwrap();
    }
    let index = f.get("/?archived=true").await.body;
    assert_eq!(group_of(&index, "Archived"), "Nothing to do now");
    assert!(!index.contains(REQUEST_CLEARED_NOTE), "{index}");
}

/// The text of the reviewed-by element of the row titled `title`, tags
/// and its popover left out.
fn reviewed_by(index: &str, title: &str) -> String {
    let row = lead_row(index, title);
    // No reviews is plain text, with no popover.
    if let Some(at) = row.find(r#"<span class="norev">"#) {
        assert!(!row.contains(r#"<span class="rb""#), "{row}");
        let text = &row[at + r#"<span class="norev">"#.len()..];
        return text[..text.find('<').unwrap()].to_owned();
    }
    let start = row.find(r#"<span class="rb""#).unwrap();
    let end = start + row[start..].find(r#"<span class="pop""#).unwrap();
    let mut text = String::new();
    let mut tag = false;
    for c in row[start..end].chars() {
        match c {
            '<' => tag = true,
            '>' => tag = false,
            c if !tag => text.push(c),
            _ => {}
        }
    }
    text
}

#[tokio::test]
async fn rows_say_who_reviewed_with_their_verdicts() {
    let f = fixture(false).await;
    let review = |author: &str, state, commit: &str| Review {
        id: format!("{author}-{commit}"),
        author: author.into(),
        state,
        body: String::new(),
        submitted_at: "2026-09-22T00:00:00Z".into(),
        commit: Some(commit.into()),
        by_bot: false,
    };
    let (ap, rc, cm) = (
        ReviewState::Approved,
        ReviewState::ChangesRequested,
        ReviewState::Commented,
    );
    let cases: Vec<(u32, Vec<Review>, &str)> = vec![
        (41, vec![review("me", cm, "head41")], "reviewed by you○"),
        (
            42,
            vec![review("alice", ap, "head42")],
            "reviewed by @alice✓",
        ),
        (
            43,
            vec![review("me", rc, "head43"), review("alice", ap, "head43")],
            "reviewed by you✗ and @alice✓",
        ),
        (
            44,
            vec![review("alice", ap, "head44"), review("bob", cm, "head44")],
            "reviewed by @alice✓ and @bob○",
        ),
        (
            45,
            vec![
                review("alice", ap, "head45"),
                review("bob", cm, "head45"),
                review("carol", ap, "head45"),
            ],
            "reviewed by @alice✓ + 2 others (✓○)",
        ),
        (
            46,
            vec![
                review("me", cm, "old46"),
                review("alice", ap, "head46"),
                review("bob", rc, "head46"),
            ],
            "reviewed by you○ and 2 others (✓✗) · 1 push since your review",
        ),
    ];
    {
        let mut store = f.dashboard.app.store();
        for (number, reviews, _) in &cases {
            let snap = PrSnapshot {
                reviews: reviews.clone(),
                ..snapshot(*number, "dave", &format!("PR {number}"))
            };
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            store
                .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&[]))
                .unwrap();
        }
    }
    let index = f.get("/").await.body;
    assert_eq!(reviewed_by(&index, "Add the thing"), "no reviews");
    assert!(!index.contains("bots and dismissed reviews"), "{index}");
    for (number, _, words) in &cases {
        assert_eq!(reviewed_by(&index, &format!("PR {number}")), *words);
    }
    // A review before the latest push is dimmed, and its popover says so.
    assert!(index.contains(r#"<span class="who stale" title="before the latest push">you"#));
    assert!(index.contains("before the latest push · 1 push since"));
    // Someone approved the head, which you're asked to review: the lead says
    // so, and its popover why it isn't reviewed automatically.
    let at = index.find(r#"title="PR 42""#).unwrap();
    let row = &index[index[..at].rfind(r#"<div class="ib"#).unwrap()..at];
    assert!(
        row.contains(&stag("t-wait s-check", "Approved by others")),
        "{row}"
    );
    assert!(row.contains("someone reviewed the current head"), "{row}");
}

#[tokio::test]
async fn rows_say_what_waits_on_the_author_or_the_reviewer() {
    let f = fixture(false).await;
    let said = |id: &str, author: &str, at: &str| Comment {
        id: id.into(),
        author: author.into(),
        body: "?".into(),
        created_at: at.into(),
        url: None,
        by_bot: false,
        reacted_at: None,
        published_at: None,
        reactions: vec![],
        edited_at: None,
        body_state: BodyState::Current,
    };
    let thread = |id: &str, comments| Thread {
        id: id.into(),
        path: None,
        line: None,
        resolved: false,
        diff_hunk: None,
        place: Placement::default(),
        comments,
        first_id: None,
        complete: false,
    };
    let mut reacted = said("wc3", "me", "2026-09-20T00:00:00Z");
    reacted.reactions = vec![Reaction {
        login: "dave".into(),
        at: "2026-09-21T00:00:00Z".into(),
    }];
    let owed = PrSnapshot {
        threads: vec![
            thread("t1", vec![said("wc1", "me", "2026-09-20T00:00:00Z")]),
            thread("t2", vec![said("wc2", "me", "2026-09-20T00:00:00Z")]),
            // Dave's reaction answers you.
            thread("t3", vec![reacted]),
        ],
        ..snapshot(51, "dave", "Asked Dave")
    };
    let mine = PrSnapshot {
        threads: vec![thread(
            "t4",
            vec![
                said("wc4", "erin", "2026-09-19T00:00:00Z"),
                said("wc5", "me", "2026-09-20T00:00:00Z"),
            ],
        )],
        ..snapshot(52, "me", "Answered Erin")
    };
    {
        let mut store = f.dashboard.app.store();
        store.record_whole(&owed, "me", "default", &[]).unwrap();
        store
            .record_check(&owed.key, &owed.base_sha, &owed.head_sha, Ok(&[]))
            .unwrap();
        store.record_whole(&mine, "me", "default", &[]).unwrap();
        store
            .record_check(&mine.key, &mine.base_sha, &mine.head_sha, Ok(&[]))
            .unwrap();
    }
    let index = f.get("/").await.body;
    assert!(
        index.contains(
            r#"<span class="sig them" title="your comments the author hasn't answered">2 awaiting <b>@dave</b></span>"#
        ),
        "{index}"
    );
    assert!(index.contains(
        r#"<span class="sig them" title="your replies the reviewer hasn't answered">1 awaiting <b>@erin</b></span>"#
    ));
}

/// The banners in `index`, each up to its closing `</div>`.
fn banners(index: &str) -> Vec<&str> {
    index
        .split(r#"<div class="hidden-banner"#)
        .skip(1)
        .map(|rest| &rest[..rest.find("</div>").unwrap()])
        .collect()
}

/// The tab line's window notes in `index`, by the list each is for, each
/// up to the end of its menu.
fn window_notes(index: &str) -> Vec<(&str, &str)> {
    index
        .split(r#"<div class="wnote" data-for=""#)
        .skip(1)
        .map(|rest| {
            let (side, rest) = rest.split_once('"').unwrap();
            (side, &rest[..rest.find("</details>").unwrap()])
        })
        .collect()
}

#[tokio::test]
async fn the_tab_line_says_how_many_older_prs_are_hidden_until_reset() {
    let f = fixture(false).await;
    f.dashboard
        .app
        .store()
        .set_hidden(sanic_store::List::Owed, 14, 9)
        .unwrap();
    f.dashboard
        .app
        .store()
        .set_hidden(sanic_store::List::Mine, 14, 0)
        .unwrap();
    let index = f.get("/").await.body;
    // The tab line has it, for Reviews you owe and for both lists; Your
    // PRs has none hidden. No banner mentions the window.
    let notes = window_notes(&index);
    let sides: Vec<_> = notes.iter().map(|(side, _)| *side).collect();
    assert_eq!(sides, ["owed", "both"]);
    // They sit in the tab line, before the toolbar and the lists.
    let tabs = index.find(r#"id="tabs""#).unwrap();
    let note = index.find(r#"class="wnote""#).unwrap();
    assert!(tabs < note && note < index.find(r#"id="panes""#).unwrap());
    for (side, note) in &notes {
        // The label is in the menu's button, so a click on it opens the
        // menu; the button's id lets focus on it survive the refresh.
        assert!(
            note.contains(&format!(
                r#"<summary id="wmenu-{side}-open" title="Recency window"><span class="wsay">9 older PRs are hidden</span><span aria-hidden="true">☰</span></summary>"#
            )),
            "{note}"
        );
        // Every window, the configured one marked as in force.
        assert!(
            note.contains(
                r#"<div class="fwin" aria-current="true"><form class="window" method="post" action="/window" data-in-place>"#
            ),
            "{note}"
        );
        for (value, words) in [
            ("default", "14 days (default)"),
            ("30", "Last month"),
            ("180", "Last 6 months"),
            ("all", "All time"),
        ] {
            assert!(
                note.contains(&format!(
                    r#"<input type="hidden" name="window" value="{value}"><button class="linkbtn" type="submit">{words}</button>"#
                )),
                "{note}"
            );
        }
        assert!(!note.contains("Back to default"));
    }
    assert!(!index.contains("by the 14-day window") && !index.contains("hidden-banner"));

    // Picking one needs the token, like every write.
    let refused = f
        .send(form("/window").body(encode(&[("window", "180")])).unwrap())
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let picked = f.post("/window", &[("window", "180")]).await;
    assert_eq!(picked.status, StatusCode::SEE_OTHER);
    assert_eq!(picked.headers[header::LOCATION], "/");
    // Nothing is counted under it yet: every list's note names the window.
    let index = f.get("/").await.body;
    let notes = window_notes(&index);
    assert_eq!(notes.len(), 3);
    for (_, note) in &notes {
        assert!(
            note.contains(r#"<span class="wsay">Last 180 days</span>"#),
            "{note}"
        );
        assert!(
            note.contains(">Back to default (14 days)</button>"),
            "{note}"
        );
        assert!(!note.contains("(default)"));
    }
    assert!(!index.contains("hidden-banner"));

    assert_eq!(
        f.post("/window", &[("window", "soon")]).await.status,
        StatusCode::CONFLICT
    );
    // Picked with archived PRs shown and a filter, the index is as it was.
    let filtered = f.get("/?author=bob&archived=true").await.body;
    assert!(
        filtered.contains(
            r#"<input type="hidden" name="back" value="/?archived=true&amp;author=bob">"#
        )
    );
    let back = f
        .post(
            "/window",
            &[
                ("window", "default"),
                ("back", "/?archived=true&author=bob"),
            ],
        )
        .await;
    assert_eq!(back.headers[header::LOCATION], "/?archived=true&author=bob");
    // Sent anywhere else, it's the index.
    let elsewhere = f
        .post(
            "/window",
            &[("window", "default"), ("back", "https://example.com/")],
        )
        .await;
    assert_eq!(elsewhere.headers[header::LOCATION], "/");
    let index = f.get("/").await.body;
    assert!(index.contains("9 older PRs are hidden"));
    assert!(!index.contains("Back to default"));
}

#[tokio::test]
async fn each_tab_line_note_counts_its_list_and_the_scriptless_one_both() {
    let f = fixture(false).await;
    // One hidden from each list: each tab says one, both lists two.
    f.dashboard
        .app
        .store()
        .set_hidden(sanic_store::List::Owed, 14, 1)
        .unwrap();
    f.dashboard
        .app
        .store()
        .set_hidden(sanic_store::List::Mine, 14, 1)
        .unwrap();
    let index = f.get("/").await.body;
    let says: Vec<_> = window_notes(&index)
        .into_iter()
        .map(|(side, note)| {
            (
                side,
                note.contains("1 older PR is hidden"),
                note.contains("2 older PRs are hidden"),
            )
        })
        .collect();
    assert_eq!(
        says,
        [
            ("owed", true, false),
            ("mine", true, false),
            ("both", false, true)
        ]
    );
}

#[tokio::test]
async fn the_banner_says_how_many_the_filter_hides_and_not_the_window() {
    let f = fixture(false).await;
    f.dashboard
        .app
        .store()
        .set_hidden(sanic_store::List::Owed, 14, 3)
        .unwrap();
    // Two owed rows the filter hides; the three the window does are the
    // tab line's.
    let index = f.get("/?author=Alice").await.body;
    let owed = banners(&index)[0];
    assert!(
        owed.contains("<strong>2 PRs are hidden</strong> by these filters.</span>"),
        "{owed}"
    );
    assert!(owed.contains(r#"<a class="fclear" href="/">Show them</a>"#));
    assert!(
        !owed.contains("window") && !owed.contains("</button>"),
        "{owed}"
    );
    assert!(index.contains(r#"<span class="wsay">3 older PRs are hidden</span>"#));
    // Show them keeps archived PRs shown.
    let index = f.get("/?author=Alice&archived=true").await.body;
    assert!(index.contains(r#"<a class="fclear" href="/?archived=true">Show them</a>"#));
    // Your PRs are all one author's: Author is no filter there, and it says so.
    let mine = banners(&index)[1];
    assert!(
        mine.contains("quiet") && mine.contains("not applied here"),
        "{mine}"
    );
    assert!(!mine.contains("Show them") && !mine.contains("hidden</strong>"));

    // A filter that hides one row.
    let index = f.get("/?q=thing").await.body;
    assert!(
        banners(&index)[0].contains("<strong>1 PR is hidden</strong> by these filters."),
        "{index}"
    );

    // The window alone: no banner.
    let index = f.get("/").await.body;
    assert!(banners(&index).is_empty(), "{index}");
}

#[tokio::test]
async fn the_tab_line_names_the_window_until_its_count_is_known() {
    let f = fixture(false).await;
    let set = |list, days, n| f.dashboard.app.store().set_hidden(list, days, n).unwrap();
    let says = |index: &str| -> Vec<String> {
        window_notes(index)
            .into_iter()
            .map(|(side, note)| {
                let (_, say) = note.split_once(r#"<span class="wsay">"#).unwrap();
                format!("{side}: {}", &say[..say.find("</span>").unwrap()])
            })
            .collect()
    };
    // Nothing counted yet under the configured window: the note names it,
    // so its menu is there.
    let index = f.get("/").await.body;
    assert_eq!(
        says(&index),
        [
            "owed: Last 14 days",
            "mine: Last 14 days",
            "both: Last 14 days"
        ]
    );
    assert!(
        window_notes(&index)[0]
            .1
            .contains(">Last 6 months</button>")
    );
    // Counted, and hiding none: nothing to say.
    set(sanic_store::List::Owed, 14, 9);
    set(sanic_store::List::Mine, 14, 0);
    assert_eq!(
        says(&f.get("/").await.body),
        [
            "owed: 9 older PRs are hidden",
            "both: 9 older PRs are hidden"
        ]
    );

    // Widened and counted again under it, then back: the configured
    // window's last count shows at once, before a reconcile recounts.
    f.post("/window", &[("window", "180")]).await;
    set(sanic_store::List::Owed, 180, 2);
    set(sanic_store::List::Mine, 180, 0);
    assert_eq!(
        says(&f.get("/").await.body),
        [
            "owed: 2 older PRs are hidden",
            "mine: Last 180 days",
            "both: 2 older PRs are hidden"
        ]
    );
    f.post("/window", &[("window", "default")]).await;
    assert_eq!(
        says(&f.get("/").await.body),
        [
            "owed: 9 older PRs are hidden",
            "both: 9 older PRs are hidden"
        ]
    );

    // Picked, a window not counted yet names itself too.
    f.post("/window", &[("window", "30")]).await;
    assert_eq!(
        says(&f.get("/").await.body),
        [
            "owed: Last 30 days",
            "mine: Last 30 days",
            "both: Last 30 days"
        ]
    );
}

/// Moves fixture PR `number` to the head `newer`, checked for `.claude`
/// with nothing found, so a review of it can be queued.
fn newer_head(f: &Fixture, number: u32) {
    let mut snap = fixture_prs()
        .into_iter()
        .find(|s| s.key == key(number))
        .unwrap();
    snap.head_sha = "newer".into();
    let mut store = f.store();
    let profile = store.pr_summary(&snap.key).unwrap().unwrap().profile;
    store.record_whole(&snap, "me", &profile, &[]).unwrap();
    store
        .record_check(&snap.key, &snap.base_sha, "newer", Ok(&[]))
        .unwrap();
}

#[tokio::test]
async fn settings_switch_manual_reviews_asking_how_many_held_ones_start() {
    let f = fixture(true).await;
    let index = f.get("/").await.body;
    assert!(
        index.contains(r#"<a class="held" id="ai-manual" href="/settings">manual reviews</a>"#),
        "{index}"
    );
    // Nothing held yet: turning them off is one post.
    let page = f.get("/settings").await.body;
    assert!(page.contains("0 held reviews now"), "{page}");
    assert!(page.contains(r#"<input type="hidden" name="held" value="0">"#));

    // PR 7's latest run goes back to queued, which manual reviews hold.
    newer_head(&f, 7);
    f.dashboard
        .app
        .store()
        .queue_review(&ReviewRequest {
            key: key(7),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: "newer".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap();
    let page = f.get("/settings").await.body;
    assert!(page.contains("1 held review now"), "{page}");
    assert!(page.contains(r#"<a class="btn" href="/settings/manual-reviews">"#));
    let confirm = f.get("/settings/manual-reviews").await.body;
    assert!(
        card_of(&confirm).contains("1 held review will start. Continue?"),
        "{confirm}"
    );
    assert!(confirm.contains(r#"<input type="hidden" name="held" value="1">"#));

    // Posting it needs the token, like every write.
    let off = [("on", "false"), ("held", "1")];
    let refused = f
        .send(form("/settings/manual-reviews").body(encode(&off)).unwrap())
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    // Told of fewer than are held, it asks again rather than switching.
    let stale = f
        .post(
            "/settings/manual-reviews",
            &[("on", "false"), ("held", "0")],
        )
        .await
        .body;
    assert!(
        card_of(&stale).contains("1 held review will start"),
        "{stale}"
    );
    assert!(f.dashboard.app.manual_reviews().runner);

    let done = f.post("/settings/manual-reviews", &off).await;
    assert_eq!(done.status, StatusCode::OK);
    assert!(
        card_of(&done.body).contains("Manual reviews off"),
        "{}",
        done.body
    );
    assert!(!f.dashboard.app.manual_reviews().runner);
    assert!(!f.get("/").await.body.contains(">manual reviews</a>"));
    // Off as the reload last said, a post turning them off still asks
    // about what's queued: its page may predate a switch the reload
    // hasn't shown yet.
    let stale = f
        .post(
            "/settings/manual-reviews",
            &[("on", "false"), ("held", "0")],
        )
        .await
        .body;
    assert!(
        card_of(&stale).contains("1 held review will start"),
        "{stale}"
    );

    // Turning them on asks nothing.
    let page = f.get("/settings").await.body;
    assert!(page.contains(r#"<input type="hidden" name="on" value="true">"#));
    let done = f.post("/settings/manual-reviews", &[("on", "true")]).await;
    assert!(
        card_of(&done.body).contains("Manual reviews on"),
        "{}",
        done.body
    );
    assert!(f.dashboard.app.manual_reviews().runner);
}

#[tokio::test]
async fn settings_leave_manual_reviews_alone_in_a_config_that_doesnt_load() {
    let f = fixture(true).await;
    for why in [
        "invalid type: string \"no\", expected a boolean for key `runner.manual_reviews`",
        "`poll.reconcile_secs` must be at least 1",
    ] {
        *f.serve.unloadable.lock().unwrap() = Some(why.into());
        for on in ["true", "false"] {
            let refused = f
                .post("/settings/manual-reviews", &[("on", on), ("held", "0")])
                .await;
            assert_eq!(refused.status, StatusCode::CONFLICT);
            let why = maud::html! { (why) }.into_string();
            assert!(
                refused.body.contains("config doesn't load"),
                "{}",
                refused.body
            );
            assert!(refused.body.contains(&why), "{}", refused.body);
            assert!(f.dashboard.app.manual_reviews().runner);
        }
    }
}

#[tokio::test]
async fn auto_review_authors_are_not_held_and_settings_lists_them() {
    let f = fixture(true).await;
    let eight = fixture_prs().into_iter().find(|s| s.key == key(8)).unwrap();
    let team = TeamRef::new("org", "backend");
    let auto = ManualReviews {
        auto: AuthorList {
            logins: vec!["zed".into()],
            teams: vec![team.clone(), TeamRef::new("org", "unknown")],
        },
        ..ManualReviews::runner(true)
    };
    let sender = f.serve.manual.lock().unwrap().clone().unwrap();
    sender.send_replace(auto.clone());
    let run = f
        .dashboard
        .app
        .store()
        .queue_review(&ReviewRequest {
            key: key(8),
            author: eight.author.clone(),
            profile: "default".into(),
            head_sha: "h9".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap();
    f.store()
        .record_check(&key(8), "base", "h9", Ok(&[]))
        .unwrap();
    let queue_row = |page: &str| {
        let at = page.find(&format!(r#"id="run-{}""#, run.id)).unwrap();
        page[at..at + page[at..].find("</li>").unwrap()].to_owned()
    };
    // Members not known yet: held.
    let row = queue_row(&f.get("/queue").await.body);
    assert!(row.contains(&stag("t-held s-pause", "Held")), "{row}");

    let author = eight.author.to_ascii_lowercase();
    let members = HashMap::from([(team, std::collections::HashSet::from([author]))]);
    sender.send_replace(auto.with_members(Arc::new(members)));
    let row = queue_row(&f.get("/queue").await.body);
    assert!(row.contains(&stag("t-run s-ring", "Queued")), "{row}");

    let page = f.get("/settings").await.body;
    assert!(page.contains("Reviewed without waiting"), "{page}");
    assert!(page.contains("zed, org/backend"), "{page}");
    assert!(page.contains("(1 members)"), "{page}");
    assert!(page.contains("(members unknown)"), "{page}");
}

#[tokio::test]
async fn held_goes_by_the_profile_the_run_was_queued_under_not_the_prs() {
    // `ring` holds its own; the runner's is off.
    let f = fixture(false).await;
    let sender = f.serve.manual.lock().unwrap().clone().unwrap();
    sender.send_replace(ManualReviews {
        runner: false,
        overrides: vec![("ring".into(), true)],
        ..ManualReviews::default()
    });
    let eight = fixture_prs().into_iter().find(|s| s.key == key(8)).unwrap();
    // PR 8's run is queued under `profile`, then its repo moves to `now`.
    let queue_then_move = |head: &str, profile: &str, now: &str| {
        let mut store = f.dashboard.app.store();
        store
            .queue_review(&ReviewRequest {
                key: key(8),
                author: "alice".into(),
                profile: profile.into(),
                head_sha: head.into(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap();
        store.record_whole(&eight, "me", now, &[]).unwrap();
        store
            .record_check(&eight.key, "base", head, Ok(&[]))
            .unwrap();
    };
    let row_of_8 = |index: &str| {
        let at = index.find(r#"data-key="org/repo#8""#).unwrap();
        let end = index[at..]
            .find(r#"<div class="ib"#)
            .map_or(index.len(), |n| at + n);
        index[at..end].to_owned()
    };

    // Moved into `ring` after it was queued: the worker runs it by
    // itself, so it's queued, with nothing to start.
    queue_then_move("h2", "default", "ring");
    let row = row_of_8(&f.get("/").await.body);
    assert!(row.contains("it starts when a slot is free"), "{row}");
    assert!(!row.contains(">review now<"), "{row}");
    let reply = f.post("/pr/org/repo/8/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);

    // Moved out of `ring`: its run is still held, and Review now starts it.
    queue_then_move("h3", "ring", "default");
    let row = row_of_8(&f.get("/").await.body);
    assert!(row.contains(&stag("t-held s-pause", "Held")), "{row}");
    assert!(row.contains(r#"class="linkbtn start""#), "{row}");
    let reply = f.post("/pr/org/repo/8/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(8)]);
}

#[tokio::test]
async fn profiles_overriding_manual_reviews_hold_their_own_and_are_listed() {
    let f = fixture(false).await;
    let queue = |number: u32, profile: &str| {
        newer_head(&f, number);
        f.dashboard
            .app
            .store()
            .queue_review(&ReviewRequest {
                key: key(number),
                author: "alice".into(),
                profile: profile.into(),
                head_sha: "newer".into(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap();
    };
    // PR 7 follows the runner's; PR 8 is of a profile that holds its own.
    let eight = fixture_prs().into_iter().find(|s| s.key == key(8)).unwrap();
    f.dashboard
        .app
        .store()
        .record_whole(&eight, "me", "ring", &[])
        .unwrap();
    queue(7, "default");
    queue(8, "ring");
    let manual = |runner| ManualReviews {
        runner,
        overrides: vec![("ring".into(), true), ("docs".into(), false)],
        ..ManualReviews::default()
    };
    let sender = f.serve.manual.lock().unwrap().clone().unwrap();
    sender.send_replace(manual(false));

    // With the runner's off, the badge names the profile that holds, and
    // only its PR's run reads as held.
    let index = f.get("/").await.body;
    assert!(
        index.contains(
            r#"<a class="held" id="ai-manual" href="/settings">manual reviews: ring</a>"#
        ),
        "{index}"
    );
    assert!(index.contains(&stag("t-held s-pause", "Held")), "{index}");
    assert!(
        index.contains("; manual reviews hold it until you start it (r)"),
        "{index}"
    );
    assert!(index.contains("; it starts when a slot is free"), "{index}");
    let settings = f.get("/settings").await.body;
    assert!(settings.contains("Manual reviews: off"), "{settings}");
    assert!(
        settings.contains("<code>profile.ring</code>: on"),
        "{settings}"
    );
    assert!(
        settings.contains("<code>profile.docs</code>: off"),
        "{settings}"
    );

    // With it on, turning it off would start only PR 7's: PR 8's own
    // still holds it.
    sender.send_replace(manual(true));
    let settings = f.get("/settings").await.body;
    assert!(settings.contains("1 held review now"), "{settings}");
    let confirm = f.get("/settings/manual-reviews").await.body;
    assert!(
        card_of(&confirm).contains("1 held review will start. Continue?"),
        "{confirm}"
    );
    let index = f.get("/").await.body;
    assert!(
        index.contains(r#"<a class="held" id="ai-manual" href="/settings">manual reviews</a>"#),
        "{index}"
    );
}

/// htmx's settle copies attributes with `setAttribute`, which the CSP
/// blocks for `style`, so settle leaves `style` out.
#[tokio::test]
async fn settling_copies_no_inline_style_the_csp_would_block() {
    let f = fixture(false).await;
    let page = f.get("/").await;
    let csp = page.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.contains("style-src 'self'"), "{csp}");
    assert!(!csp.contains("unsafe"), "{csp}");
    let marker = r#"<meta name="htmx-config" content=""#;
    let start = page.body.find(marker).expect("the htmx config") + marker.len();
    let content = &page.body[start..];
    let content = content[..content.find('"').expect("its end")].replace("&quot;", "\"");
    let config: serde_json::Value = serde_json::from_str(&content).unwrap();
    let settled = config["attributesToSettle"]
        .as_array()
        .expect("attributesToSettle is set");
    assert!(!settled.contains(&serde_json::json!("style")), "{config}");
    assert!(settled.contains(&serde_json::json!("class")), "{config}");
}

/// An Accept clicked to leave an edited box is kept by the script while the
/// edit saves, and sent once it has, or not at all if it hasn't. htmx would
/// queue it on the card, and drop it as the saved one swaps in. Only a
/// browser runs the race itself.
#[tokio::test]
async fn a_decision_waits_for_the_edit_before_it() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7").await.body;
    // What the script goes by: a card with an id, its forms, and the edit's
    // path and fields.
    let card = format!(r#"id="draft-{}""#, f.drafts[1]);
    assert!(page.contains(&card), "{page}");
    let edit = format!("/drafts/{}/edit", f.drafts[1]);
    let form = format!(r#"<form class="edit" method="post" action="{edit}" hx-post="{edit}""#);
    assert!(page.contains(&form), "{page}");
    let all = r#"/accept-all" hx-target="main""#;
    assert!(page.contains(all), "{page}");

    let script = f.get("/assets/app.js").await.body;
    for part in [
        r#"document.body.addEventListener("htmx:confirm", function (e) {"#,
        "if (!asking) return;\n    e.preventDefault();",
        r#"xhr.addEventListener("loadend", function () {"#,
        "else editFailed(ask.id, xhr.status);",
        // What wasn't saved is sent again as you next leave the box.
        "box.dataset.putBack = \"true\";\n      fit(box);",
        // Accept all, which redraws `main`, waits its turn with the cards'.
        r#"detail.target.matches("main") && detail.verb === "post""#,
    ] {
        assert!(script.contains(part), "{part}");
    }
}

/// The dialog's card goes into its popup even when a browser extension, such
/// as Grammarly, has put elements of its own in the overlay ahead of it.
#[tokio::test]
async fn the_dialog_finds_its_popup_by_class() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    assert!(!script.contains("dialog.firstElementChild"));
    assert!(script.contains(r#"dialog.querySelector(":scope > .popup")"#));
    let page = f.get("/").await.body;
    assert!(page.contains(r#"<div class="overlay" id="dialog" hidden><div class="popup dialog""#));
}

/// A refresh marks the selected row as its markup swaps in, not once it
/// settles a frame or more later, so the selection doesn't blink.
#[tokio::test]
async fn a_refresh_marks_the_selection_before_the_rows_paint() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let after_swap = r#"document.body.addEventListener("htmx:afterSwap", function (e) {
    openSections();"#;
    let start = script
        .find(after_swap)
        .expect("the lists' afterSwap handler");
    let handler = &script[start..];
    let handler = &handler[..handler.find("\n  });").expect("its end")];
    assert!(handler.contains("keepNearest(before)"), "{handler}");
    assert!(handler.contains("draw(false)"), "{handler}");
}

/// A confirm or result page's card, as the dashboard's dialog lifts it.
fn card_of(html: &str) -> &str {
    let start = html.find(r#"<div class="cf"#).unwrap();
    let end = html[start..].find("</main>").unwrap();
    &html[start..start + end]
}

/// The posted card's back link is the one marked as the way back to the
/// list, which the script points at a group; the top bar's home link and
/// the other cards' back links aren't.
#[tokio::test]
async fn the_posted_cards_back_link_is_marked_for_the_list() {
    let f = fixture(false).await;
    accept_all(&f).await;
    f.get("/pr/org/repo/7").await;
    let preview = f.get(&f.preview_uri("REQUEST_CHANGES")).await;
    assert_eq!(preview.status, StatusCode::OK);
    assert!(preview.body.contains("Back to the drafts"));
    assert!(!preview.body.contains("data-list"));

    let payload = hidden_value(&preview.body, "payload");
    let sent: serde_json::Value = serde_json::from_str(&payload).unwrap();
    takes_review(&f, &sent["review"]).await;
    let posted = f
        .post(
            &f.submit_uri(),
            &[("event", "REQUEST_CHANGES"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    let card = card_of(&posted.body);
    assert!(
        card.contains(r#"<a class="btn" id="cancel" href="/" data-list>Back to PR List"#),
        "{card}"
    );
    assert_eq!(card.matches("data-list").count(), 1, "{card}");
    assert!(
        posted.body.contains(r#"<a class="home" href="/">"#),
        "{}",
        posted.body
    );
}

/// A posted review goes back to the list this tab last showed: a group's
/// page, or else the index.
#[tokio::test]
async fn the_script_sends_the_list_link_back_to_the_last_list() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let between = |from: &str, to: &str| {
        let start = script.find(from).expect(from);
        let end = start + script[start..].find(to).expect(to);
        &script[start..end]
    };
    // Recording: the index and a group's page, on every load.
    assert!(script.contains(r#"const BACK_KEY = "sanic-review.back";"#));
    let keep = between("function keepList()", "// The stored path");
    assert!(
        keep.contains(r#"if (page === "index") list = "/";"#),
        "{keep}"
    );
    assert!(
        keep.contains(r#"else if (page === "label") list = window.location.pathname;"#),
        "{keep}"
    );
    assert!(keep.contains("else return;"), "{keep}");
    assert!(keep.contains("try {"), "{keep}");
    let recall = between("function recall()", "// A bare `/` reached");
    assert!(recall.contains("keepList();"), "{recall}");
    // The fallback: anything but a group's path is the index.
    let link = between("function listLink()", "function homeLinks(");
    assert!(link.contains(r"/^\/groups\/[0-9]+$/"), "{link}");
    assert!(link.contains("try {"), "{link}");
    assert!(
        link.contains(r#"return { href: indexHref(), label: "Back to PR List" };"#),
        "{link}"
    );
    // The label follows the target.
    assert!(link.contains(r#"label: "Back to the group""#), "{link}");
    // The list link is apart from the index links, and `q` stays the index.
    assert!(script.contains(r#"'a[href="/"]:not([data-list]), a[data-index]'"#));
    let home = between("function homeLinks(", "// The index's filter as");
    assert!(
        home.contains(r#"querySelectorAll("a[data-list]")"#),
        "{home}"
    );
    let q = between(r#"case "q":"#, "break;");
    assert!(q.contains("go(indexHref())"), "{q}");
}

#[tokio::test]
async fn the_preview_says_what_the_review_leaves_out_and_where_it_lands() {
    let f = fixture(false).await;
    // Only the summary is accepted; the two comments stay pending.
    f.post(
        &format!("/drafts/{}/status", f.drafts[0]),
        &[("status", "accepted")],
    )
    .await;
    // The PR has moved on since the review.
    let moved = PrSnapshot {
        head_sha: "newer".into(),
        ..fixture_prs().swap_remove(0)
    };
    f.dashboard
        .app
        .store()
        .record_whole(&moved, "me", "default", &[])
        .unwrap();
    let page = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(
        page.contains("the PR has moved on to <code>newer</code>"),
        "{page}"
    );
    assert!(page.contains("<b>2</b> draft(s) still pending aren't included"));
    assert!(page.contains(&format!(
        r#"href="/pr/org/repo/7?run={}#draft-{}""#,
        f.run, f.drafts[1]
    )));
}

#[tokio::test]
async fn the_chat_card_is_for_the_run_whose_drafts_the_page_shows() {
    let f = fixture(false).await;
    let newer = {
        let mut store = f.dashboard.app.store();
        let run = store
            .queue_review(&ReviewRequest {
                key: key(7),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "newer".into(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap()
            .id;
        store.claim_run(run).unwrap();
        store
            .finish_review(
                run,
                &ReviewResult {
                    summary: "Fine now.".into(),
                    summary_note: None,
                    verdict: Verdict::Comment,
                    comments: vec![],
                    session_id: Some("sess-newer".into()),
                    transcript_path: "t".into(),
                    resumed_from: None,
                },
            )
            .unwrap();
        run
    };
    let latest = f.get("/pr/org/repo/7").await.body;
    assert!(latest.contains(&format!("chat {newer} ")), "{latest}");
    let older = f.get(&format!("/pr/org/repo/7?run={}", f.run)).await.body;
    assert!(older.contains(&format!("chat {} ", f.run)), "{older}");
}

#[tokio::test]
async fn agent_asks_for_an_instruction_and_then_asks_serve_to_revise() {
    let f = fixture(false).await;
    let uri = format!("/pr/org/repo/7/runs/{}/regenerate", f.run);
    // The PR page offers it for a finished run with a session only.
    assert!(f.get("/pr/org/repo/7").await.body.contains(&uri));
    assert!(!f.get("/pr/org/repo/8").await.body.contains("/regenerate"));

    let ask = f.get(&uri).await;
    assert_eq!(ask.status, StatusCode::OK);
    insta::assert_snapshot!("agent_card", readable(&f, card_of(&ask.body)));

    // A post without the token starts nothing.
    let reply = f
        .send(
            form(&uri)
                .body(encode(&[("instruction", "be terser")]))
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    // Nor does an empty instruction.
    let reply = f.post(&uri, &[("instruction", " \r\n")]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(f.serve.revised.lock().unwrap().is_empty());

    // serve's refusal is shown.
    let reply = f.post(&uri, &[("instruction", "be\r\nterser")]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply
            .body
            .contains("Not started: the run has no agent session to resume."),
        "{}",
        reply.body
    );
    *f.serve.revision.lock().unwrap() = Some(42);
    let reply = f.post(&uri, &[("instruction", "be terser")]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.headers[header::LOCATION], "/pr/org/repo/7?run=42");
    assert_eq!(
        *f.serve.revised.lock().unwrap(),
        [
            (f.run, None, "be\nterser".to_owned()),
            (f.run, None, "be terser".to_owned())
        ]
    );
    // Only runs of that PR.
    let other = format!("/pr/org/repo/8/runs/{}/regenerate", f.run);
    assert_eq!(f.get(&other).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn revise_asks_serve_to_regenerate_just_that_draft() {
    let f = fixture(false).await;
    let draft = f.drafts[1];
    let uri = format!("/drafts/{draft}/revise");
    // Each draft of a run with a session offers it.
    let page = f.get("/pr/org/repo/7").await.body;
    for id in f.drafts {
        let card = card_of_draft(&page, id);
        assert!(card.contains(&format!("/drafts/{id}/revise")), "{id}");
        // Carrying when the page asked for the PR's comments, for the way
        // back.
        assert!(
            card.contains(r#"<input type="hidden" name="since" value="0">"#),
            "{card}"
        );
    }
    // Not without the token, nor with an empty note.
    let reply = f
        .send(
            form(&uri)
                .body(encode(&[("instruction", "reword")]))
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let reply = f.post(&uri, &[("instruction", " ")]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(f.serve.revised.lock().unwrap().is_empty());
    // serve's refusal is shown.
    let reply = f.post(&uri, &[("instruction", "reword")]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply
            .body
            .contains("wasn&#39;t revised: the run has no agent session to resume.")
            || reply
                .body
                .contains("wasn't revised: the run has no agent session to resume."),
        "{}",
        reply.body
    );
    // Started, it's back to the draft, on the run it's of.
    *f.serve.revision.lock().unwrap() = Some(42);
    let reply = f
        .post(&uri, &[("instruction", "not true because\r\nit's checked")])
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(
        reply.headers[header::LOCATION],
        format!("/pr/org/repo/7?run={}#draft-{draft}", f.run).as_str()
    );
    assert_eq!(
        f.serve.revised.lock().unwrap()[1],
        (
            f.run,
            Some(draft),
            "not true because\nit's checked".to_owned()
        )
    );
    let reply = f
        .post(&uri, &[("instruction", "reword"), ("since", "5")])
        .await;
    assert_eq!(
        reply.headers[header::LOCATION],
        format!("/pr/org/repo/7?run={}&since=5#draft-{draft}", f.run).as_str()
    );
    assert_eq!(
        f.post("/drafts/999/revise", &[("instruction", "x")])
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

/// The agent starts on the commit that was reviewed, past what the page it's
/// asked for on had to say of that, however long ago it was drawn.
#[tokio::test]
async fn revising_posts_what_the_page_showed_of_the_reviewed_commit() {
    let f = fixture(false).await;
    *f.serve.revision.lock().unwrap() = Some(42);
    let card = format!("/pr/org/repo/7/runs/{}/regenerate", f.run);
    let draft = format!("/drafts/{}/revise", f.drafts[1]);
    let field = |page: &str| {
        // Left out when there's nothing to warn of.
        let Some((_, rest)) = page.split_once(r#"name="shown" value=""#) else {
            return String::new();
        };
        rest.split_once('"').unwrap().0.replace("&quot;", "\"")
    };
    let found = [Finding::Path(".claude/a.md".into())];
    let checks: [Result<&[Finding], &str>; 3] = [Ok(&[]), Ok(&found), Err("no answer")];
    for check in checks {
        f.dashboard
            .app
            .store()
            .record_check(&key(7), "base", "head7", check)
            .unwrap();
        let hold = {
            let store = f.dashboard.app.store();
            crate::regenerate::run_hold(&store, f.run).unwrap()
        };
        let shown = Shown::of_run(hold.as_ref());
        let page = f.get("/pr/org/repo/7").await.body;
        for (uri, drawn) in [
            (&card, card_of(&f.get(&card).await.body).to_owned()),
            (&draft, card_of_draft(&page, f.drafts[1]).to_owned()),
        ] {
            assert_eq!(
                drawn.contains(".claude/a.md"),
                shown.found.len() == 1,
                "{drawn}"
            );
            let shown_then = field(&drawn);
            let form = [("instruction", "reword"), ("shown", shown_then.as_str())];
            f.post(uri, &form).await;
            assert_eq!(f.serve.revised_past.lock().unwrap().last(), Some(&shown));
        }
    }
    // One that doesn't say was shown nothing.
    f.post(&card, &[("instruction", "reword")]).await;
    let past = f.serve.revised_past.lock().unwrap();
    assert_eq!(past.last(), Some(&Shown::default()));
}

#[tokio::test]
async fn a_draft_being_revised_says_so_and_a_dropped_one_can_be_restored() {
    let f = fixture(false).await;
    let draft = f.drafts[1];
    let run = {
        let mut store = f.dashboard.app.store();
        let sanic_store::Regeneration::Queued(run) = store
            .queue_draft_regeneration(f.run, draft, "not true", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        run
    };
    // While it's queued, its card says so and offers no second revision.
    let page = f.get(&format!("/pr/org/repo/7?run={}", f.run)).await.body;
    let card = card_of_draft(&page, draft);
    assert!(card.contains("The agent is revising this draft"), "{card}");
    assert!(card.contains(&format!("?run={}", run.id)), "{card}");
    assert!(!card.contains("/revise"), "{card}");
    assert!(card_of_draft(&page, f.drafts[0]).contains("/revise"));

    // It drops it: the new run has it rejected, with why.
    {
        let mut store = f.dashboard.app.store();
        store.claim_run(run.id).unwrap();
        store
            .finish_draft_revision(
                run.id,
                run.revision.as_ref().unwrap(),
                &sanic_core::run::DraftRevision::Dropped {
                    reason: "DROPPED: `caller` checks it. <img src=x onerror=alert(1)> \
                             [x](javascript:alert(1)) <script>alert(1)</script>"
                        .into(),
                },
                Some("sess-8"),
                "t",
            )
            .unwrap();
    }
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains("revises <a"), "{page}");
    let dropped = f.dashboard.app.store().draft_rows(run.id).unwrap()[1].id;
    let card = card_of_draft(&page, dropped);
    assert!(card.contains("dropped by the agent"), "{card}");
    // Why, rendered as Markdown and sanitised.
    let why = &card[card.find(r#"<div class="why">"#).unwrap()..];
    let why = &why[..why.find("</div>").unwrap()];
    assert!(
        why.contains("DROPPED: <code>caller</code> checks it."),
        "{why}"
    );
    for bad in ["<img", "onerror", "javascript:", "<script"] {
        assert!(!why.contains(bad), "{bad}: {why}");
    }
    assert!(why.contains("&lt;script&gt;"), "{why}");
    assert!(card.contains("Restore"), "{card}");
    // The run it was revised from links the result.
    let before = f.get(&format!("/pr/org/repo/7?run={}", f.run)).await.body;
    assert!(
        card_of_draft(&before, draft).contains("Revised with the agent in"),
        "{before}"
    );

    let reply = f
        .post(
            &format!("/drafts/{dropped}/status"),
            &[("status", "pending")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    let page = f.get("/pr/org/repo/7").await.body;
    let card = card_of_draft(&page, dropped);
    assert!(!card.contains("DROPPED"), "{card}");
    assert!(card.contains("Why `m`?"), "{card}");
}

#[tokio::test]
async fn the_run_list_says_what_each_revision_revises_and_how() {
    let f = fixture(false).await;
    let regeneration = {
        let mut store = f.dashboard.app.store();
        match store
            .queue_regeneration(f.run, "Drop the nits.\nAnd more.", |_| false)
            .unwrap()
        {
            sanic_store::Regeneration::Queued(run) => run,
            sanic_store::Regeneration::Refused(why) => panic!("{why}"),
        }
    };
    let revision = regeneration.id;
    let page = f.get(&format!("/pr/org/repo/7?run={}", f.run)).await.body;
    // Until it finishes, the page shows the run it revises.
    assert!(page.contains("<dt>Run</dt><dd>1 of 2, "), "{page}");
    let runs = &page[position(&page, "<ol reversed>")..];
    let runs = &runs[..position(runs, "</ol>")];
    // Numbered as the summary numbers them, linking by id.
    assert!(runs.contains(&format!(
        r#"<a href="/pr/org/repo/7?run={revision}">run 2</a>"#
    )));
    insta::assert_snapshot!("run_list", readable(&f, runs));
    // Where Ask the agent to revise lands, before the new run has drafts or a diff.
    let queued = f.get(&format!("/pr/org/repo/7?run={revision}")).await.body;
    assert!(queued.contains("<b>Review queued.</b>"), "{queued}");
    assert!(!queued.contains("diff is gone"), "{queued}");

    // Its drafts say which of the first run's they revise.
    {
        let mut store = f.dashboard.app.store();
        store.claim_run(revision).unwrap();
        let result = ReviewResult {
            summary: "Fine.".into(),
            summary_note: None,
            verdict: Verdict::Comment,
            comments: vec![comment("src/lib.rs", 3, Side::Right, "Why?", false)],
            session_id: Some("sess-7".into()),
            transcript_path: "t".into(),
            resumed_from: None,
        };
        let basis = Basis {
            summary: None,
            comments: vec![Some(f.drafts[1])],
            dismissed: vec![],
        };
        store
            .finish_revision(
                revision,
                &result,
                regeneration.revision.as_ref().unwrap(),
                &basis,
            )
            .unwrap();
    }
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains("<dt>Run</dt><dd>2 of 2, "), "{page}");
    assert!(
        page.contains(&format!(
            r##"<a class="edited" href="#draft-{0}">revised from #{0}</a>"##,
            f.drafts[1]
        )),
        "{page}"
    );
}

/// `html` with each `<time>`, which says when the test ran, reduced to
/// `<time>`.
fn without_times(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(start) = rest.find("<time ") {
        let end = start + rest[start..].find("</time>").unwrap() + "</time>".len();
        out.push_str(&rest[..start]);
        out.push_str("<time>");
        rest = &rest[end..];
    }
    out + rest
}

/// A review thread on PR 7 by `author`, placed on `head7` unless `place`
/// says otherwise.
fn review_thread(id: &str, path: &str, line: Option<u32>, author: &str, body: &str) -> Thread {
    Thread {
        id: id.into(),
        path: Some(path.into()),
        line,
        resolved: false,
        diff_hunk: None,
        place: Placement {
            side: Some(Side::Right),
            head: Some("head7".into()),
            ..Placement::default()
        },
        comments: vec![Comment {
            id: format!("{id}-c1"),
            author: author.into(),
            body: body.into(),
            created_at: "2026-09-21T00:00:00Z".into(),
            url: Some(format!(
                "https://github.com/org/repo/pull/7#discussion_{id}"
            )),
            by_bot: false,
            reacted_at: None,
            published_at: None,
            reactions: vec![],
            edited_at: None,
            body_state: BodyState::Current,
        }],
        first_id: None,
        complete: false,
    }
}

/// PR 7 polled again with review threads around the inline draft on
/// `src/lib.rs:3`: `t-range` on 3-4 and `t-outdated`, left on 3 of the
/// reviewed head, overlap it; `t-resolved` on 3 is resolved, `t-moved` is
/// outdated from another commit, `t-other` is on another file, and `t1`,
/// on 2, is in its diff but not on its lines.
fn record_threads(f: &Fixture) {
    f.dashboard
        .app
        .store()
        .record_whole(&threads_snapshot(), "me", "default", &[])
        .unwrap();
}

/// [`record_threads`]' threads as a summary brings them, without bodies:
/// a comment the store has no body for is missing, and one of `edited`,
/// edited since, keeps the body it has as an old one.
fn summarize_threads(f: &Fixture, edited: &[&str]) {
    let mut snap = threads_snapshot();
    for c in snap.threads.iter_mut().flat_map(|t| &mut t.comments) {
        c.body = String::new();
        if edited.contains(&c.id.as_str()) {
            c.edited_at = Some("2026-09-22T00:00:00Z".into());
        }
    }
    f.dashboard
        .app
        .store()
        .record_summary(&snap, "me", "default", &[])
        .unwrap();
}

/// Records `fetch` as the answer for each of `ids`, at their creation.
fn fetched(f: &Fixture, ids: &[&str], fetch: &sanic_core::pr::BodyFetch) {
    let answers: Vec<sanic_store::BodyAnswer> = ids
        .iter()
        .map(|&id| sanic_store::BodyAnswer {
            id: id.into(),
            want: "2026-09-21T00:00:00Z".into(),
            fetch: fetch.clone(),
        })
        .collect();
    f.dashboard
        .app
        .store()
        .record_bodies(&answers, &[], sanic_store::RetryAfter::Asked)
        .unwrap();
}

/// The fixture PR with threads of every kind.
fn threads_snapshot() -> PrSnapshot {
    // The fixture's own thread, now placed.
    let mut near = review_thread("t1", "src/lib.rs", Some(2), "me", "hm");
    near.comments = fixture_prs()[0].threads[0].comments.clone();
    near.comments[0].url = Some("https://github.com/org/repo/pull/7#discussion_t1".into());
    let mut range = review_thread(
        "t-range",
        "src/lib.rs",
        Some(4),
        "bob",
        "Is `m` used anywhere?\n\nIt looks dead.",
    );
    range.place.start_line = Some(3);
    let mut resolved = review_thread("t-resolved", "src/lib.rs", Some(3), "carol", "Name it?");
    resolved.resolved = true;
    let mut outdated = review_thread("t-outdated", "src/lib.rs", None, "dave", "Why 2?");
    outdated.place.outdated = true;
    outdated.place.original_line = Some(3);
    outdated.place.original_commit = Some("head7".into());
    let mut moved = review_thread("t-moved", "src/lib.rs", None, "erin", "Old point.");
    moved.place.outdated = true;
    moved.place.original_line = Some(3);
    moved.place.original_commit = Some("head6".into());
    let other = review_thread("t-other", "src/other.rs", Some(3), "frank", "Elsewhere.");
    PrSnapshot {
        threads: vec![near, range, resolved, outdated, moved, other],
        ..snapshot(7, "alice", "Add the thing")
    }
}

/// Thread `id`'s box in the PR page's threads section, as far as the
/// next box.
fn card_of_thread<'a>(html: &'a str, id: &str) -> &'a str {
    let html = &html[html.find(r#"<section id="threads">"#).unwrap()..];
    let at = html
        .find(&format!("discussion_{id}\""))
        .unwrap_or_else(|| panic!("no thread {id}: {html}"));
    let start = html[..at].rfind(r#"<div class="thread"#).unwrap();
    let end = html[at..]
        .find(r#"<div class="thread"#)
        .map_or(html.len(), |end| at + end);
    &html[start..end]
}

/// The `hx-get` of the element `id`, unescaped.
fn reread_of(html: &str, id: &str) -> String {
    let at = html
        .find(&format!(r#"id="{id}""#))
        .unwrap_or_else(|| panic!("no #{id}: {html}"));
    let tag = &html[at..at + html[at..].find('>').unwrap()];
    let start = tag
        .find(r#"hx-get=""#)
        .unwrap_or_else(|| panic!("#{id} rereads nothing: {tag}"))
        + r#"hx-get=""#.len();
    tag[start..start + tag[start..].find('"').unwrap()].replace("&amp;", "&")
}

/// Opening a PR asks `serve` for its comments; while they're coming the
/// header says it's refreshing, the threads say what's still loading
/// and reread themselves, without asking again.
#[tokio::test]
async fn the_pr_page_asks_for_its_comments_and_shows_what_is_still_loading() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7").await.body;
    assert_eq!(*f.serve.detailed.lock().unwrap(), [key(7)]);
    assert!(!page.contains("refreshing…"), "{page}");

    summarize_threads(&f, &[]);
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains(r#"<span class="stag t-run">refreshing…</span>"#),
        "{page}"
    );
    let other = card_of_thread(&page, "t-other");
    assert!(other.contains("loading…"), "{other}");
    let reread = reread_of(&page, "prthreads");
    assert!(reread.contains("&since="), "{reread}");
    // The reread asks nothing, and goes on while anything is loading,
    // whether or not the poller has picked the ask up yet.
    let again = f.get(&reread).await.body;
    assert_eq!(f.serve.detailed.lock().unwrap().len(), 2);
    assert!(again.contains("refreshing…"), "{again}");
    assert_eq!(reread_of(&again, "prthreads"), reread);
    // Once the fetches since it asked give up, it stops, unless serve
    // still says it's fetching.
    let failed = sanic_core::pr::BodyFetch::Failed("FORBIDDEN".into());
    let ids = [
        "t-range-c1",
        "t-resolved-c1",
        "t-outdated-c1",
        "t-moved-c1",
        "t-other-c1",
    ];
    for _ in 0..sanic_store::MAX_BODY_TRIES {
        fetched(&f, &ids, &failed);
    }
    let again = f.get(&reread).await.body;
    assert!(!again.contains("refreshing…"), "{again}");
    f.serve.detailing.lock().unwrap().insert(key(7));
    let again = f.get(&reread).await.body;
    assert!(again.contains("refreshing…"), "{again}");
    f.serve.detailing.lock().unwrap().clear();

    // An edit not yet fetched shows the text there is, marked.
    record_threads(&f);
    summarize_threads(&f, &["t-other-c1"]);
    let page = f.get("/pr/org/repo/7").await.body;
    let other = card_of_thread(&page, "t-other");
    assert!(other.contains("edited, refreshing…"), "{other}");
    assert!(other.contains("Elsewhere."), "{other}");
}

/// Confirm waits for the comments a submit answers, and the handler
/// refuses meanwhile; once their fetches give up, it says so and lets
/// you post.
#[tokio::test]
async fn confirm_waits_for_the_comments_it_answers() {
    use sanic_core::pr::BodyFetch;

    let f = fixture(false).await;
    summarize_threads(&f, &[]);
    accept(&f, 0).await;
    choose(&f, 1, "reply", "t-range", "").await;
    choose(&f, 2, "react", "t-outdated", "t-outdated-c1").await;
    let asked = f.serve.detailed.lock().unwrap().len();
    let preview = f.get(&f.preview_uri("COMMENT")).await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    assert_eq!(f.serve.detailed.lock().unwrap().len(), asked + 1);
    let body = &preview.body;
    assert!(
        body.contains("Loading the comments you're answering…"),
        "{body}"
    );
    assert!(body.contains(r#"type="submit" disabled"#), "{body}");
    let since = hidden_value(body, "since");
    let payload = hidden_value(body, "payload");
    let reread = reread_of(body, "submitpreview");
    assert!(reread.contains(&format!("since={since}")), "{reread}");
    let refused = f
        .post(
            &f.submit_uri(),
            &[
                ("event", "COMMENT"),
                ("payload", &payload),
                ("since", &since),
            ],
        )
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    assert!(
        refused.body.contains("Nothing was sent."),
        "{}",
        refused.body
    );

    let failed = BodyFetch::Failed("FORBIDDEN".into());
    for _ in 0..sanic_store::MAX_BODY_TRIES {
        fetched(&f, &["t-range-c1", "t-outdated-c1"], &failed);
    }
    let after = f.get(&reread).await.body;
    assert_eq!(
        f.serve.detailed.lock().unwrap().len(),
        asked + 1,
        "a reread asks nothing"
    );
    assert!(!after.contains("Loading the comments"), "{after}");
    assert!(!after.contains(r#"type="submit" disabled"#), "{after}");
    assert!(
        after.contains(r#"title="FORBIDDEN">couldn't load this comment"#),
        "{after}"
    );
    // A form can't count from earlier than the preview did: older
    // failures don't settle a comment the preview still waits for.
    let fresh = f.get(&f.preview_uri("COMMENT")).await.body;
    let lowered = f
        .post(
            &f.submit_uri(),
            &[
                ("event", "COMMENT"),
                ("payload", &hidden_value(&fresh, "payload")),
                ("since", "0"),
            ],
        )
        .await;
    assert_eq!(lowered.status, StatusCode::CONFLICT, "{}", lowered.body);
    assert!(
        lowered.body.contains("Nothing was sent."),
        "{}",
        lowered.body
    );
    // Without the preview's cursor, earlier failures don't count: a page
    // opened now waits again.
    let fresh = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(fresh.contains(r#"type="submit" disabled"#), "{fresh}");
}

/// A confirm refused while comments load leaves an approval's pick for
/// the confirm once they're in.
#[tokio::test]
async fn a_refused_approval_keeps_its_pick() {
    let f = fixture(false).await;
    summarize_threads(&f, &[]);
    accept(&f, 0).await;
    choose(&f, 1, "reply", "t-range", "").await;
    let preview = f.get(&f.picked_preview_uri("APPROVE").await).await.body;
    assert!(preview.contains(r#"type="submit" disabled"#), "{preview}");
    let form = [
        ("event", "APPROVE".to_owned()),
        ("payload", hidden_value(&preview, "payload")),
        ("pick", hidden_value(&preview, "pick")),
        ("since", hidden_value(&preview, "since")),
    ];
    let form: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let refused = f.post(&f.submit_uri(), &form).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    assert!(
        refused.body.contains("Loading the comments"),
        "{}",
        refused.body
    );

    let pick = hidden_value(&preview, "pick");
    assert!(
        f.dashboard.app.picks().contains_key(&pick),
        "the refusal used up the pick"
    );
}

/// The Agent card asked about a thread whose comments aren't in yet
/// waits for them before quoting it.
#[tokio::test]
async fn the_agent_card_waits_for_the_thread_it_quotes() {
    use sanic_core::pr::BodyFetch;

    let f = fixture(false).await;
    summarize_threads(&f, &[]);
    let card = f
        .get("/pr/org/repo/7/runs/1/regenerate?about=t-range")
        .await;
    assert_eq!(card.status, StatusCode::OK, "{}", card.body);
    assert_eq!(*f.serve.detailed.lock().unwrap(), [key(7)]);
    let body = &card.body;
    assert!(
        body.contains(r#"placeholder="loading the thread…""#),
        "{body}"
    );
    assert!(body.contains(r#"type="submit" disabled"#), "{body}");
    let reread = reread_of(body, "revisecard");
    assert!(reread.contains("about=t-range&since="), "{reread}");

    let body = BodyFetch::Body {
        body: "Is `m` used anywhere?".into(),
        edited_at: None,
    };
    fetched(&f, &["t-range-c1"], &body);
    let card = f.get(&reread).await.body;
    assert_eq!(f.serve.detailed.lock().unwrap().len(), 1);
    let box_ = &card[card.find("<textarea").unwrap()..];
    assert!(box_.contains("bob: Is `m` used anywhere?"), "{box_}");
    assert!(!card.contains(r#"type="submit" disabled"#), "{card}");
}

#[tokio::test]
async fn existing_threads_are_summed_up_and_shown_beside_the_drafts_they_overlap() {
    let f = fixture(false).await;
    record_threads(&f);
    let page = f.get("/pr/org/repo/7").await;
    assert_eq!(page.status, StatusCode::OK);
    let body = &page.body;
    // By the comments' heading, a link to all of them.
    let summary = threads_summary(body);
    assert!(summary.contains(r##"href="#threads""##), "{summary}");
    assert!(
        summary.ends_with(">6 existing threads, 2 overlapping 1 draft, 1 resolved"),
        "{summary}"
    );
    assert!(!body.contains(r#"id="strip""#), "{body}");
    // The files have no such heading, so there it's in the strip over them.
    let summary = strip_of(&f, "/pr/org/repo/7?view=files").await;
    assert!(
        summary.contains("<b>6</b> existing review threads · <b class=\"hot\">2</b> overlap your drafts · 1 resolved"),
        "{summary}"
    );
    // The bar points at the section below rather than folding them away.
    assert!(
        summary.contains(
            r##"<a class="threads-rest" href="#threads">4 threads don't overlap a draft"##
        ),
        "{summary}"
    );
    // The section has every thread; the two the drafts overlap are a line
    // each there, since they're shown in full with their drafts.
    let section = &body[body.find(r#"<section id="threads">"#).unwrap()..];
    for id in [
        "t1",
        "t-resolved",
        "t-moved",
        "t-other",
        "t-range",
        "t-outdated",
    ] {
        assert!(
            section.contains(&format!("#discussion_{id}\"")),
            "{id}: {section}"
        );
    }
    assert_eq!(
        section.matches("Shown with your drafts above.").count(),
        2,
        "{section}"
    );
    insta::assert_snapshot!(readable(&f, card_of_draft(body, f.drafts[1])));
}

#[tokio::test]
async fn drafts_and_threads_show_their_markdown_rendered_and_sanitised() {
    let f = fixture(false).await;
    // A thread on the inline draft's line, by someone else.
    let thread = review_thread(
        "t-md",
        "src/lib.rs",
        Some(3),
        "mallory",
        "**Careful** <img src=x onerror=alert(1)> [x](javascript:alert(1))\n\n\
         ```suggestion\n    let m = n;\n```",
    );
    let snap = PrSnapshot {
        threads: vec![thread],
        ..snapshot(7, "alice", "Add the thing")
    };
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
    let body = "Rename it:\n\n```suggestion\n    let total = n + 1;\n```\n\n\
                - [x] checked\n\n![graph](https://img.example.com/g.png)</div>";
    assert_eq!(f.edit(1, body).await.status, StatusCode::SEE_OTHER);
    let page = f.get("/pr/org/repo/7").await.body;
    let card = card_of_draft(&page, f.drafts[1]);
    // The diff's excerpt of the thread is its text, in a title.
    for bad in ["<img", "href=\"javascript", " src=\""] {
        assert!(!card.contains(bad), "{bad}: {card}");
    }
    // The box to edit it in has the text as it is.
    assert!(card.contains("let total = n + 1;\n```"), "{card}");
    insta::assert_snapshot!(readable(&f, card));
}

/// Draft `id`'s card on a PR page.
fn card_of_draft(html: &str, id: i64) -> &str {
    let start = html.find(&format!(r#"id="draft-{id}""#)).unwrap();
    let start = html[..start].rfind("<article").unwrap();
    let end = start + html[start..].find("</article>").unwrap() + "</article>".len();
    &html[start..end]
}

/// Posts draft `i` in `thread`, as the page's thread form does: `react`
/// on `comment`, or `reply`.
async fn choose(f: &Fixture, i: usize, choice: &str, thread: &str, comment: &str) -> Reply {
    let uri = format!("/drafts/{}/thread", f.drafts[i]);
    f.post(
        &uri,
        &[("choice", choice), ("thread", thread), ("comment", comment)],
    )
    .await
}

fn accept(f: &Fixture, i: usize) -> impl Future<Output = Reply> + '_ {
    let uri = format!("/drafts/{}/status", f.drafts[i]);
    async move { f.post(&uri, &[("status", "accepted")]).await }
}

/// A GraphQL mutation named `name` with `variables`, answered `data`.
fn mutation(name: &str, variables: &serde_json::Value) -> wiremock::MockBuilder {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains(name))
        .and(body_partial_json(json!({ "variables": variables })))
}

fn data(data: &serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
}

fn reacted() -> ResponseTemplate {
    data(&json!({ "addReaction": { "reaction": { "content": "THUMBS_UP" } } }))
}

#[tokio::test]
async fn an_overlapping_draft_offers_a_thumbs_up_a_reply_or_posting_separately() {
    let f = fixture(false).await;
    record_threads(&f);
    let card = |page: &str| card_of_draft(page, f.drafts[1]).to_owned();
    let page = f.get("/pr/org/repo/7").await.body;
    let pending = card(&page);
    assert!(pending.contains(">Post separately<"), "{pending}");
    // One group of ways to post it, in the thread it's nested in; the
    // other thread offers to be that one.
    assert_eq!(pending.matches(r#"<form class="choose""#).count(), 1);
    assert_eq!(pending.matches(r#"<form class="choose-here""#).count(), 1);
    for way in ["reply", "separate", "react"] {
        assert!(
            pending.contains(&format!(
                r#"<input type="radio" name="choice" value="{way}">"#
            )),
            "{way}: {pending}"
        );
    }
    assert!(!pending.contains(" checked"), "{pending}");
    assert!(pending.contains(r#"value="t-range-c1""#), "{pending}");
    // Drafts that overlap nothing are accepted as ever.
    assert!(card_of_draft(&page, f.drafts[2]).contains(">Accept<"));

    // Each choice is saved on the draft, like accepting it, and htmx gets
    // the card back.
    let reply = choose(&f, 1, "react", "t-range", "t-range-c1").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(f.status(1), "accepted");
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        card(&page).contains("👍 on bob's comment instead"),
        "{}",
        card(&page)
    );
    assert!(
        card(&page).contains(r#"class="thread chosen""#),
        "{}",
        card(&page)
    );
    assert!(
        card(&page).contains(r#"value="react" checked>"#),
        "{}",
        card(&page)
    );
    choose(&f, 1, "reply", "t-outdated", "").await;
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(card(&page).contains("reply in dave"), "{}", card(&page));
    assert!(
        card(&page).contains(r#"value="reply" checked>"#),
        "{}",
        card(&page)
    );
    accept(&f, 1).await;
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(card(&page).contains("posts separately"), "{}", card(&page));
    assert!(
        card(&page).contains(r#"value="separate" checked>"#),
        "{}",
        card(&page)
    );
    // Posted separately, it's an inline comment as before.
    accept(&f, 0).await;
    let payload: serde_json::Value =
        serde_json::from_str(&f.previewed_payload("COMMENT").await).unwrap();
    assert_eq!(payload["review"]["comments"][0]["body"], "Why `m`?");
    assert_eq!(payload["replies"], json!([]));
    assert_eq!(payload["reactions"], json!([]));

    // Not a thread of this PR, or no comment to react to.
    for (choice, thread, comment) in [
        ("reply", "elsewhere", ""),
        ("react", "t-range", "t-other-c1"),
        ("react", "t-range", ""),
        ("vote", "t-range", ""),
    ] {
        let refused = choose(&f, 1, choice, thread, comment).await;
        assert_eq!(
            refused.status,
            StatusCode::CONFLICT,
            "{choice} {thread} {comment}"
        );
    }
}

#[tokio::test]
async fn choosing_post_separately_from_the_radio_group_accepts_without_a_thread_choice() {
    let f = fixture(false).await;
    record_threads(&f);
    let reply = choose(&f, 1, "react", "t-range", "t-range-c1").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert!(f.draft(1).choice.is_some());

    // The thread and comment, sent along with it, are ignored.
    let reply = choose(&f, 1, "separate", "t-range", "").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let draft = f.draft(1);
    assert_eq!(draft.status, "accepted");
    assert!(draft.choice.is_none(), "{:?}", draft.choice);
    let page = f.get("/pr/org/repo/7").await.body;
    let card = card_of_draft(&page, f.drafts[1]);
    assert!(card.contains("posts separately"), "{card}");
    assert!(card.contains(r#"value="separate" checked>"#), "{card}");
    assert!(!card.contains(r#"value="react" checked>"#), "{card}");

    // The same as the footer's Accept: an inline comment, no reply or 👍.
    accept(&f, 0).await;
    let payload: serde_json::Value =
        serde_json::from_str(&f.previewed_payload("COMMENT").await).unwrap();
    assert_eq!(payload["review"]["comments"][0]["body"], "Why `m`?");
    assert_eq!(payload["replies"], json!([]));
    assert_eq!(payload["reactions"], json!([]));
}

#[tokio::test]
async fn an_overlapping_draft_sits_in_its_thread_as_a_draft_reply() {
    let f = fixture(false).await;
    record_threads(&f);
    let page = f.get("/pr/org/repo/7").await.body;
    let card = card_of_draft(&page, f.drafts[1]);
    // Said once, at the end of the thread's timeline, inside the thread.
    let text = "Why <code>m</code>?";
    assert_eq!(card.matches(text).count(), 1, "{card}");
    assert_eq!(card.matches("Draft reply").count(), 1, "{card}");
    let thread = card.find(r#"<div class="thread"#).unwrap();
    let last_comment = card.rfind(r#"<li class="cm" "#).unwrap();
    let nested = card.find(r#"<li class="cm draft-reply">"#).unwrap();
    let body = card.find(text).unwrap();
    assert!(
        thread < last_comment && last_comment < nested && nested < body,
        "{card}"
    );
    let after = card.rfind("</ol>").unwrap();
    assert!(body < after && card.find(r#"<form class="choose""#).unwrap() < after);
    // Editing it in place is still the card's.
    assert!(
        card.contains(r#"data-edit title="click or e to edit""#),
        "{card}"
    );
    assert_eq!(card.matches(r#"<form class="edit""#).count(), 1, "{card}");

    // Nothing to reply to, or already decided or posted: no reply, no group.
    let plain = card_of_draft(&page, f.drafts[2]);
    assert!(!plain.contains("Draft reply"), "{plain}");
    assert!(!plain.contains(r#"class="choose""#), "{plain}");
    let status = format!("/drafts/{}/status", f.drafts[1]);
    f.post(&status, &[("status", "rejected")]).await;
    let page = f.get("/pr/org/repo/7").await.body;
    let rejected = card_of_draft(&page, f.drafts[1]);
    assert!(!rejected.contains("Draft reply"), "{rejected}");
    assert!(!rejected.contains(r#"class="choose""#), "{rejected}");
}

#[tokio::test]
async fn a_thread_reads_as_a_timeline_of_its_comments() {
    let f = fixture(false).await;
    let mut thread = review_thread("t-tl", "src/other.rs", Some(3), "bob", "First.");
    let mut reply = thread.comments[0].clone();
    reply.id = "t-tl-c2".into();
    reply.author = "alice".into();
    reply.body = "Second.".into();
    let mut third = reply.clone();
    third.id = "t-tl-c3".into();
    third.author = "gotta-go-fast".into();
    third.body = "Third.".into();
    third.created_at = "not a time".into();
    thread.comments.extend([reply, third]);
    record_pr7_threads(&f, vec![thread]);
    let page = f.get("/pr/org/repo/7").await.body;
    // The fixture's own thread comes first; this is the one on another file.
    let section = threads_section(&page);
    let section = &section[section.find("src/other.rs").unwrap()..];
    assert_eq!(
        section.matches(r#"<li class="cm" "#).count(),
        3,
        "{section}"
    );
    for initials in ["BO", "AL", "GF"] {
        assert!(
            section.contains(&format!(r#"aria-hidden="true">{initials}</span>"#)),
            "{initials}: {section}"
        );
    }
    // The PR's author, only, wears the badge; its comment is the second.
    assert_eq!(section.matches(">Author</span>").count(), 1, "{section}");
    let badge = section.find(">Author</span>").unwrap();
    assert!(section.find("<b>alice</b>").unwrap() < badge, "{section}");
    assert!(
        badge < section.find("<b>gotta-go-fast</b>").unwrap(),
        "{section}"
    );
    assert!(section.find("commented").unwrap() < section.find("replied").unwrap());
    // A time on each comment, but one that isn't a time has none.
    assert_eq!(
        section.matches(r#"<time class="ago""#).count(),
        2,
        "{section}"
    );
}

#[tokio::test]
async fn a_thumbs_up_is_sent_after_the_review_in_place_of_the_draft() {
    let f = fixture(false).await;
    record_threads(&f);
    accept(&f, 0).await;
    choose(&f, 1, "react", "t-range", "t-range-c1").await;
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(
        preview.contains("GraphQL addReaction (THUMBS_UP), unless you have, with"),
        "{preview}"
    );
    assert!(preview.contains("3 of 3"), "{preview}");
    let payload = hidden_value(&preview, "payload");

    let review = json!({
        "commit_id": "head7", "body": "Mostly fine.", "event": "COMMENT", "comments": [],
    });
    takes_review(&f, &review).await;
    not_reacted(&f, "t-range-c1").await;
    mutation("addReaction", &json!({ "subject": "t-range-c1" }))
        .respond_with(reacted())
        .expect(1)
        .mount(&f.github)
        .await;
    let posted = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    assert!(posted.body.contains("1 👍"), "{}", posted.body);
    assert_eq!(f.status(0), "posted");
    assert_eq!(f.status(1), "posted");
}

#[tokio::test]
async fn replies_go_in_the_review_and_the_preview_shows_every_request() {
    let f = fixture(false).await;
    record_threads(&f);
    accept(&f, 0).await;
    choose(&f, 1, "reply", "t-range", "").await;
    // The store takes any thread of the PR; the page offers overlapping ones.
    choose(&f, 2, "react", "t-outdated", "t-outdated-c1").await;
    let preview = f.get(&f.preview_uri("COMMENT")).await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    let body = &preview.body;
    let shown = &body
        [body.find(r#"<div class="check">"#).unwrap()..body.find("<form class=\"foot\"").unwrap()];
    insta::assert_snapshot!(readable(&f, shown));
    let payload = hidden_value(body, "payload");

    let pending = json!({ "commit_id": "head7", "body": "Mostly fine.", "comments": [] });
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .and(body_json(&pending))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 5, "node_id": "PRR_5",
            "html_url": "https://github.com/org/repo/pull/7#pullrequestreview-5",
        })))
        .expect(1)
        .mount(&f.github)
        .await;
    mutation(
        "addPullRequestReviewThreadReply",
        &json!({ "review": "PRR_5", "thread": "t-range", "body": "Why `m`?" }),
    )
    .respond_with(data(
        &json!({ "addPullRequestReviewThreadReply": { "comment": { "id": "C" } } }),
    ))
    .expect(1)
    .mount(&f.github)
    .await;
    mutation(
        "submitPullRequestReview",
        &json!({ "review": "PRR_5", "event": "COMMENT", "body": "Mostly fine." }),
    )
    .respond_with(data(
        &json!({ "submitPullRequestReview": { "pullRequestReview": { "id": "PRR_5" } } }),
    ))
    .expect(1)
    .mount(&f.github)
    .await;
    not_reacted(&f, "t-outdated-c1").await;
    mutation("addReaction", &json!({ "subject": "t-outdated-c1" }))
        .respond_with(reacted())
        .expect(1)
        .mount(&f.github)
        .await;
    let posted = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    assert!(posted.body.contains("1 reply"), "{}", posted.body);
    for i in 0..3 {
        assert_eq!(f.status(i), "posted");
    }
}

#[tokio::test]
async fn a_failed_reply_deletes_the_pending_review_and_marks_nothing() {
    let f = fixture(false).await;
    record_threads(&f);
    accept(&f, 0).await;
    choose(&f, 1, "reply", "t-range", "").await;
    let payload = f.previewed_payload("COMMENT").await;
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 5, "node_id": "PRR_5",
            "html_url": "https://github.com/org/repo/pull/7#pullrequestreview-5",
        })))
        .expect(1)
        .mount(&f.github)
        .await;
    mutation("addPullRequestReviewThreadReply", &json!({}))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": null, "errors": [{ "message": "thread is locked" }],
        })))
        .expect(1)
        .mount(&f.github)
        .await;
    mutation("deletePullRequestReview", &json!({ "review": "PRR_5" }))
        .respond_with(data(
            &json!({ "deletePullRequestReview": { "clientMutationId": null } }),
        ))
        .expect(1)
        .mount(&f.github)
        .await;
    mutation("submitPullRequestReview", &json!({}))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&f.github)
        .await;
    let reply = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY, "{}", reply.body);
    assert!(reply.body.contains("thread is locked"), "{}", reply.body);
    assert!(
        reply.body.contains("pending review was deleted"),
        "{}",
        reply.body
    );
    assert_eq!(f.status(0), "accepted");
    assert_eq!(f.status(1), "accepted");
}

#[tokio::test]
async fn after_a_failed_thumbs_up_a_retry_sends_only_what_github_lacks() {
    let f = fixture(false).await;
    record_threads(&f);
    accept(&f, 0).await;
    choose(&f, 1, "react", "t-range", "t-range-c1").await;
    // The store takes any thread of the PR; the page offers overlapping ones.
    choose(&f, 2, "react", "t-outdated", "t-outdated-c1").await;
    let payload = f.previewed_payload("COMMENT").await;
    // One review ever, and each thumbs-up once it's taken.
    takes_review(
        &f,
        &json!({ "commit_id": "head7", "body": "Mostly fine.", "event": "COMMENT", "comments": [] }),
    )
    .await;
    not_reacted(&f, "t-range-c1").await;
    // Checked on the first try and the retry.
    not_reacted(&f, "t-outdated-c1").await;
    mutation("addReaction", &json!({ "subject": "t-range-c1" }))
        .respond_with(reacted())
        .expect(1)
        .mount(&f.github)
        .await;
    mutation("addReaction", &json!({ "subject": "t-outdated-c1" }))
        .respond_with(ResponseTemplate::new(502))
        .up_to_n_times(1)
        .expect(1)
        .mount(&f.github)
        .await;
    let f = &f;
    let confirm = async |payload: String| {
        f.post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await
    };
    let partly = confirm(payload.clone()).await;
    assert_eq!(partly.status, StatusCode::BAD_GATEWAY, "{}", partly.body);
    assert!(partly.body.contains("Partly posted"), "{}", partly.body);
    assert!(!partly.body.contains(r#"id="posted""#), "{}", partly.body);
    // The way on is a Comment preview: an approval would be a second review.
    assert!(
        partly
            .body
            .contains(&f.preview_uri("COMMENT").replace('&', "&amp;")),
        "{}",
        partly.body
    );
    assert!(
        partly.body.contains("pullrequestreview-5"),
        "{}",
        partly.body
    );
    // What GitHub took is marked posted: the review and the first 👍.
    assert_eq!(f.status(0), "posted");
    assert_eq!(f.status(1), "posted");
    assert_eq!(f.status(2), "accepted");
    // What GitHub took is fetched again, though not all of it went.
    assert_eq!(*f.serve.refreshed.lock().unwrap(), [key(7)]);

    // The same confirm again sends nothing.
    let again = confirm(payload).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);

    // A new preview has only the second thumbs-up left, with no review.
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(preview.contains("NO REVIEW"), "{preview}");
    let payload = hidden_value(&preview, "payload");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
        json!({
            "left": null, "review": null, "replies": [],
            "reactions": [{ "comment_id": "t-outdated-c1" }],
        })
    );
    mutation("addReaction", &json!({ "subject": "t-outdated-c1" }))
        .respond_with(reacted())
        .expect(1)
        .mount(&f.github)
        .await;
    let done = confirm(payload).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(f.status(2), "posted");
    // A thumbs-up alone is a post too.
    assert_eq!(f.serve.refreshed.lock().unwrap().len(), 2);

    // Requesting changes with only thumbs-ups isn't a review GitHub takes.
    let f = fixture(false).await;
    record_threads(&f);
    choose(&f, 1, "react", "t-range", "t-range-c1").await;
    let refused = f.get(&f.preview_uri("REQUEST_CHANGES")).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert!(
        refused.body.contains("only thumbs-ups are accepted"),
        "{}",
        refused.body
    );
}

/// GitHub taking `review`, a create-review body with its verdict, once,
/// in the one call that creates and submits it, as `PRR_5`.
async fn takes_review(f: &Fixture, review: &serde_json::Value) {
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .and(body_json(review))
        .respond_with(created("PRR_5"))
        .expect(1)
        .mount(&f.github)
        .await;
}

/// GitHub's answer to creating pending review `node_id`.
fn created(node_id: &str) -> ResponseTemplate {
    let n = node_id.trim_start_matches("PRR_");
    ResponseTemplate::new(200).set_body_json(json!({
        "id": n.parse::<u64>().unwrap(),
        "node_id": node_id,
        "html_url": format!("https://github.com/org/repo/pull/7#pullrequestreview-{n}"),
    }))
}

fn submitted() -> ResponseTemplate {
    data(&json!({ "submitPullRequestReview": { "pullRequestReview": { "id": "PRR" } } }))
}

/// PR 7 with drafts `accepted`, after a submit whose one call, creating
/// and submitting the review, failed as a lost answer would.
async fn submit_failed(accepted: &[usize]) -> Fixture {
    let f = fixture(false).await;
    for &i in accepted {
        accept(&f, i).await;
    }
    let payload = f.previewed_payload("COMMENT").await;
    let review = Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .and(body_partial_json(json!({ "event": "COMMENT" })))
        .respond_with(ResponseTemplate::new(502))
        .expect(1)
        .mount_as_scoped(&f.github)
        .await;
    let failed = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(failed.status, StatusCode::BAD_GATEWAY, "{}", failed.body);
    assert!(
        failed.body.contains("looks for it first"),
        "{}",
        failed.body
    );
    assert_eq!(f.status(0), "accepted");
    drop(review);
    f
}

/// PR 7 after a submit with a reply, so through a pending review, whose
/// last step, the submit of pending review `PRR_5`, failed.
async fn pending_submit_failed() -> Fixture {
    let f = fixture(false).await;
    record_threads(&f);
    accept(&f, 0).await;
    choose(&f, 1, "reply", "t-range", "").await;
    let payload = f.previewed_payload("COMMENT").await;
    let review = Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(created("PRR_5"))
        .expect(1)
        .mount_as_scoped(&f.github)
        .await;
    let reply = replied(&f, "PRR_5").await;
    let submit = mutation("submitPullRequestReview", &json!({ "review": "PRR_5" }))
        .respond_with(ResponseTemplate::new(502))
        .expect(1)
        .mount_as_scoped(&f.github)
        .await;
    let failed = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(failed.status, StatusCode::BAD_GATEWAY, "{}", failed.body);
    assert!(failed.body.contains("checks it first"), "{}", failed.body);
    assert_eq!(f.status(0), "accepted");
    drop((review, reply, submit));
    f
}

/// GitHub taking the reply in `t-range` in pending review `review`, once.
async fn replied(f: &Fixture, review: &str) -> wiremock::MockGuard {
    mutation(
        "addPullRequestReviewThreadReply",
        &json!({ "review": review, "thread": "t-range" }),
    )
    .respond_with(data(
        &json!({ "addPullRequestReviewThreadReply": { "comment": { "id": "C" } } }),
    ))
    .expect(1)
    .mount_as_scoped(&f.github)
    .await
}

/// Your newest reviews of PR 7, as looking for one sent without an answer
/// finds them: with `found`, the COMMENT review `submit_failed` sent, with
/// inline comments `comments`, posted after all; either way, one just like
/// it from before it was sent, and one since with another comment too.
async fn my_reviews(f: &Fixture, found: bool, comments: &[&str]) {
    let review = |at: &str, n: u32, comments: &[&str]| {
        let nodes: Vec<_> = comments
            .iter()
            .map(|body| json!({ "body": body }))
            .collect();
        json!({
            "url": format!("https://github.com/org/repo/pull/7#pullrequestreview-{n}"),
            "state": "COMMENTED", "body": "Mostly fine.", "submittedAt": at,
            "commit": { "oid": "head7" },
            "comments": { "totalCount": nodes.len(), "nodes": nodes },
        })
    };
    let mut more = comments.to_vec();
    more.push("An earlier point.");
    let mut nodes = vec![
        review("2026-09-23T15:00:00Z", 1, comments),
        review("2026-09-23T16:30:00Z", 2, &more),
    ];
    if found {
        nodes.push(review("2026-09-23T16:33:52Z", 5, comments));
    }
    mutation(
        "reviews(last:",
        &json!({ "owner": "org", "name": "repo", "number": 7, "author": "me" }),
    )
    .respond_with(data(&json!({
        "repository": { "pullRequest": { "reviews": { "nodes": nodes } } },
    })))
    .expect(1)
    .mount(&f.github)
    .await;
}

/// The review state query for `node_id`, answered `state`.
async fn review_is(f: &Fixture, node_id: &str, state: &str) {
    mutation("node(id: $review)", &json!({ "review": node_id }))
        .respond_with(data(&json!({ "node": { "state": state } })))
        .expect(1)
        .mount(&f.github)
        .await;
}

#[tokio::test]
async fn a_review_whose_answer_was_lost_is_found_and_not_posted_again() {
    let f = submit_failed(&[0]).await;
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(
        preview.contains("An earlier submit on this PR sent a review GitHub never answered."),
        "{preview}"
    );
    assert!(
        preview.contains("GraphQL repository (your newest reviews of the PR), with"),
        "{preview}"
    );
    let payload = hidden_value(&preview, "payload");
    // Nothing is sent again: GitHub has it.
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&f.github)
        .await;
    my_reviews(&f, true, &[]).await;
    let found = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(found.status, StatusCode::CONFLICT, "{}", found.body);
    assert!(found.body.contains("submitted after all"), "{}", found.body);
    assert!(found.body.contains("pullrequestreview-5"), "{}", found.body);
    assert_eq!(f.status(0), "posted");
    // And it's forgotten: the next preview has nothing to post.
    assert_eq!(
        f.get(&f.preview_uri("COMMENT")).await.status,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn a_review_github_never_got_is_sent_again_once() {
    let f = submit_failed(&[0]).await;
    let payload = f.previewed_payload("COMMENT").await;
    // Only a like review from before this one was sent, which isn't it.
    my_reviews(&f, false, &[]).await;
    takes_review(
        &f,
        &json!({ "commit_id": "head7", "body": "Mostly fine.", "event": "COMMENT", "comments": [] }),
    )
    .await;
    let posted = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    assert_eq!(f.status(0), "posted");
    // Its answer came back, so nothing is left to look for.
    let store = f.dashboard.app.store();
    assert_eq!(store.pending_review(&key(7)).unwrap(), None);
}

#[tokio::test]
async fn a_review_left_pending_that_github_submitted_is_not_posted_again() {
    let f = pending_submit_failed().await;
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(
        preview.contains("An earlier submit on this PR left a review pending."),
        "{preview}"
    );
    assert!(
        preview.contains("GraphQL node (the review's state), with"),
        "{preview}"
    );
    let payload = hidden_value(&preview, "payload");
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&f.github)
        .await;
    review_is(&f, "PRR_5", "COMMENTED").await;
    let found = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(found.status, StatusCode::CONFLICT, "{}", found.body);
    assert!(found.body.contains("submitted after all"), "{}", found.body);
    assert_eq!(f.status(0), "posted");
    assert_eq!(f.status(1), "posted");
}

#[tokio::test]
async fn a_review_left_pending_is_deleted_before_it_is_posted_afresh() {
    let f = pending_submit_failed().await;
    let payload = f.previewed_payload("COMMENT").await;
    review_is(&f, "PRR_5", "PENDING").await;
    mutation("deletePullRequestReview", &json!({ "review": "PRR_5" }))
        .respond_with(data(
            &json!({ "deletePullRequestReview": { "clientMutationId": null } }),
        ))
        .expect(1)
        .mount(&f.github)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(created("PRR_6"))
        .expect(1)
        .mount(&f.github)
        .await;
    let _reply = replied(&f, "PRR_6").await;
    mutation("submitPullRequestReview", &json!({ "review": "PRR_6" }))
        .respond_with(submitted())
        .expect(1)
        .mount(&f.github)
        .await;
    let posted = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    assert!(
        posted.body.contains("pullrequestreview-6"),
        "{}",
        posted.body
    );
    assert_eq!(f.status(0), "posted");
    assert_eq!(f.status(1), "posted");
}

/// GitHub saying you haven't given comment `id` a thumbs-up, however often
/// it's asked.
async fn not_reacted(f: &Fixture, id: &str) {
    mutation("reactionGroups", &json!({ "subject": id }))
        .respond_with(data(&json!({ "node": { "reactionGroups": [
            { "content": "THUMBS_UP", "viewerHasReacted": false },
        ] } })))
        .mount(&f.github)
        .await;
}

#[tokio::test]
async fn a_thumbs_up_github_already_has_is_marked_posted_and_not_sent() {
    let f = fixture(false).await;
    record_threads(&f);
    choose(&f, 1, "react", "t-range", "t-range-c1").await;
    let payload = f.previewed_payload("COMMENT").await;
    // As after a 👍 whose answer was lost: GitHub has it.
    mutation("reactionGroups", &json!({ "subject": "t-range-c1" }))
        .respond_with(data(&json!({ "node": { "reactionGroups": [
            { "content": "THUMBS_UP", "viewerHasReacted": true },
        ] } })))
        .expect(1)
        .mount(&f.github)
        .await;
    mutation("addReaction", &json!({}))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&f.github)
        .await;
    let posted = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    assert_eq!(f.status(1), "posted");
}

/// A regeneration of `f`'s run, finished: a copy of its summary and its
/// comment, still as they were decided, and the comment revised. Its
/// drafts, in that order.
fn regenerate(f: &Fixture) -> (i64, Vec<i64>) {
    let mut store = f.dashboard.app.store();
    let sanic_store::Regeneration::Queued(run) = store
        .queue_regeneration(f.run, "Say more.", |_| false)
        .unwrap()
    else {
        panic!("refused");
    };
    store.claim_run(run.id).unwrap();
    let result = ReviewResult {
        summary: "Mostly fine.".into(),
        summary_note: None,
        verdict: Verdict::Comment,
        comments: vec![
            comment("src/lib.rs", 3, Side::Right, "Why `m`?", false),
            comment("src/lib.rs", 3, Side::Right, "Why `m`, really?", false),
        ],
        session_id: Some("sess-7".into()),
        transcript_path: "t".into(),
        resumed_from: None,
    };
    let basis = Basis {
        summary: Some(f.drafts[0]),
        comments: vec![Some(f.drafts[1]), Some(f.drafts[1])],
        dismissed: vec![],
    };
    let revision = run.revision.as_ref().unwrap();
    store
        .finish_revision(run.id, &result, revision, &basis)
        .unwrap();
    let ids = store
        .draft_rows(run.id)
        .unwrap()
        .iter()
        .map(|d| d.id)
        .collect();
    (run.id, ids)
}

/// A regeneration of the fixture's run whose summary and inline comment
/// carry the agent's private notes. Its drafts, summary first.
fn noted_regeneration(f: &Fixture) -> (i64, Vec<i64>) {
    let mut store = f.dashboard.app.store();
    let sanic_store::Regeneration::Queued(run) = store
        .queue_regeneration(f.run, "Say why.", |_| false)
        .unwrap()
    else {
        panic!("refused");
    };
    store.claim_run(run.id).unwrap();
    let mut noted = comment("src/lib.rs", 3, Side::Right, "Why `m`?", false);
    // Markdown, and what the agent may have copied from a hostile PR.
    noted.comment.note = Some(
        "NOTE-C: checked **every** caller; couldn't run the tests.\n\n\
         <img src=x onerror=alert(1)> [x](javascript:alert(1)) <script>alert(1)</script>"
            .into(),
    );
    let result = ReviewResult {
        summary: "Mostly fine.".into(),
        summary_note: Some("NOTE-S: low confidence overall.".into()),
        verdict: Verdict::Comment,
        comments: vec![noted],
        session_id: Some("sess-7".into()),
        transcript_path: "t".into(),
        resumed_from: None,
    };
    let basis = Basis {
        summary: None,
        comments: vec![None],
        dismissed: vec![],
    };
    store
        .finish_revision(run.id, &result, run.revision.as_ref().unwrap(), &basis)
        .unwrap();
    let run_dir = f.data.path().join("runs").join(run.id.to_string());
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(run_dir.join("pr.diff"), DIFF).unwrap();
    let ids = store
        .draft_rows(run.id)
        .unwrap()
        .iter()
        .map(|d| d.id)
        .collect();
    (run.id, ids)
}

/// A regeneration of the fixture's run with `comments` and a summary that
/// has a private note. Its drafts, summary first.
fn regeneration_with(f: &Fixture, comments: Vec<DraftComment>) -> (i64, Vec<i64>) {
    let mut store = f.dashboard.app.store();
    let sanic_store::Regeneration::Queued(run) = store
        .queue_regeneration(f.run, "Say it again.", |_| false)
        .unwrap()
    else {
        panic!("refused");
    };
    store.claim_run(run.id).unwrap();
    let basis = Basis {
        summary: None,
        comments: vec![None; comments.len()],
        dismissed: vec![],
    };
    let result = ReviewResult {
        summary: "Mostly fine.".into(),
        summary_note: Some("NOTE-S: low confidence overall.".into()),
        verdict: Verdict::Comment,
        comments,
        session_id: Some("sess-7".into()),
        transcript_path: "t".into(),
        resumed_from: None,
    };
    store
        .finish_revision(run.id, &result, run.revision.as_ref().unwrap(), &basis)
        .unwrap();
    let run_dir = f.data.path().join("runs").join(run.id.to_string());
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(run_dir.join("pr.diff"), DIFF).unwrap();
    let ids = store
        .draft_rows(run.id)
        .unwrap()
        .iter()
        .map(|d| d.id)
        .collect();
    (run.id, ids)
}

#[tokio::test]
async fn the_review_tab_heads_what_will_be_posted_before_the_review_body() {
    let f = fixture(false).await;
    let comments = (1..=4)
        .map(|n| comment("src/lib.rs", 3, Side::Right, &format!("Point {n}?"), false))
        .collect();
    let (_, ids) = regeneration_with(&f, comments);
    for (id, status) in [(ids[3], "accepted"), (ids[4], "rejected")] {
        let reply = f
            .post(&format!("/drafts/{id}/status"), &[("status", status)])
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    }
    let page = f.get("/pr/org/repo/7").await.body;
    let list = &page[page.find(r#"id="drafts""#).expect("no #drafts")..];
    let mut from = 0;
    for want in [
        "What will be posted",
        "Review body",
        "from you, as the top of the review",
        r#"<aside class="pnote">"#,
        "Comments on the code",
        &format!(r#"id="draft-{}""#, ids[1]),
    ] {
        let at = list[from..]
            .find(want)
            .unwrap_or_else(|| panic!("no {want} after byte {from}: {list}"));
        from += at;
    }
    // The summary stays first, and out of the counts.
    let heading = &list[list.find("Comments on the code").unwrap()..];
    let heading = &heading[..heading.find("<article").unwrap()];
    for want in [
        r#"data-ccount="pending">2<"#,
        r#"data-ccount="accepted">1<"#,
        r#"data-ccount="rejected">1<"#,
    ] {
        assert!(heading.contains(want), "{want}: {heading}");
    }
    for absent in ["posted\"", "dismissed", "No comments on the code"] {
        assert!(!heading.contains(absent), "{absent}: {heading}");
    }
    assert!(!list.contains("No comments on the code"), "{list}");
}

#[tokio::test]
async fn the_comments_heading_says_when_a_run_has_none() {
    let f = fixture(false).await;
    let (_, ids) = regeneration_with(&f, vec![]);
    assert_eq!(ids.len(), 1, "{ids:?}");
    let page = f.get("/pr/org/repo/7").await.body;
    let list = &page[page.find(r#"id="drafts""#).expect("no #drafts")..];
    let heading = &list[list.find("Comments on the code").expect("no heading")..];
    for want in [
        r#"data-ccount="pending">0<"#,
        r#"data-ccount="accepted">0<"#,
        r#"data-ccount="rejected">0<"#,
        "No comments on the code in this run.",
    ] {
        assert!(heading.contains(want), "{want}: {heading}");
    }
}

#[tokio::test]
async fn the_files_view_has_no_posting_headings() {
    let f = fixture(false).await;
    let (_, _) = regeneration_with(
        &f,
        vec![comment("src/lib.rs", 3, Side::Right, "Why?", false)],
    );
    let page = f.get("/pr/org/repo/7?view=files").await.body;
    assert!(page.contains("Review body"), "{page}");
    for absent in ["What will be posted", "Comments on the code"] {
        assert!(!page.contains(absent), "{absent}");
    }
}

#[tokio::test]
async fn a_draft_card_has_its_frame_and_a_private_note_strip() {
    let f = fixture(false).await;
    let (_, ids) = noted_regeneration(&f);
    let at = |card: &str, needle: &str| {
        card.find(needle)
            .unwrap_or_else(|| panic!("no {needle}: {card}"))
    };
    for uri in ["/pr/org/repo/7", "/pr/org/repo/7?view=files"] {
        let page = f.get(uri).await.body;
        let card = card_of_draft(&page, ids[1]);
        let head = &card[..at(card, r#"class="body""#)];
        for want in [
            "<svg",
            r#"class="anc""#,
            "src/lib.rs:3",
            ">major</span>",
            r#"<span class="conf">high confidence</span>"#,
        ] {
            assert!(head.contains(want), "{uri}: {want}: {head}");
        }
        // Its buttons say it's pending.
        assert!(!head.to_lowercase().contains("pending<"), "{uri}: {head}");
        // Full-bleed, between the body and the footer.
        let body = at(card, r#"class="body""#);
        let note = at(card, r#"<aside class="pnote">"#);
        let acts = at(card, r#"class="acts""#);
        assert!(body < note && note < acts, "{uri}: {card}");
        let strip = &card[note..at(card, "</aside>")];
        assert!(strip.contains("<svg"), "{uri}: {strip}");
        assert!(
            strip.contains("Private note · not posted"),
            "{uri}: {strip}"
        );
        // Accept, Edit, then Reject.
        let foot = &card[acts..];
        let accept = at(foot, r#"value="accepted""#);
        let edit = at(foot, "data-edit-draft");
        let reject = at(foot, r#"value="rejected""#);
        assert!(accept < edit && edit < reject, "{uri}: {foot}");
        assert!(
            foot.contains(&format!(r#"action="/drafts/{}/status""#, ids[1])),
            "{uri}: {foot}"
        );
    }

    let reply = f
        .post(
            &format!("/drafts/{}/status", ids[1]),
            &[("status", "accepted")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let page = f.get("/pr/org/repo/7").await.body;
    let card = card_of_draft(&page, ids[1]);
    let foot = &card[at(card, r#"class="acts""#)..];
    // Undo is what's left to decide.
    assert!(foot.contains(r#"value="pending""#), "{foot}");
    assert!(
        card.contains(r#"<span class="stag st accepted t-good">accepted</span>"#),
        "{card}"
    );
}

#[tokio::test]
async fn a_drafts_private_note_is_shown_on_its_card_in_both_views() {
    let f = fixture(false).await;
    let (_, ids) = noted_regeneration(&f);
    for uri in ["/pr/org/repo/7", "/pr/org/repo/7?view=files"] {
        let page = f.get(uri).await.body;
        let summary = card_of_draft(&page, ids[0]);
        assert!(summary.contains("Private note"), "{uri}: {summary}");
        assert!(summary.contains("not posted"), "{uri}: {summary}");
        assert!(
            summary.contains("NOTE-S: low confidence overall."),
            "{uri}: {summary}"
        );
        let comment = card_of_draft(&page, ids[1]);
        let note = &comment[comment.find(r#"<aside class="pnote">"#).unwrap()..];
        let note = &note[..note.find("</aside>").unwrap()];
        // Rendered as the draft is, and sanitised the same.
        assert!(
            note.contains("NOTE-C: checked <strong>every</strong> caller; couldn't run the tests."),
            "{uri}: {note}"
        );
        for bad in ["<img", "onerror", "javascript:", "<script"] {
            assert!(!note.contains(bad), "{uri}: {bad}: {note}");
        }
        assert!(note.contains("&lt;script&gt;"), "{uri}: {note}");
        // Set apart from the text that's posted.
        let body = &comment[comment.find(r#"class="body""#).unwrap()..];
        let body = &body[..body.find("</div>").unwrap()];
        assert!(!body.contains("NOTE-C"), "{uri}: {comment}");
    }
}

#[tokio::test]
async fn a_private_note_is_never_in_what_is_posted() {
    let f = fixture(false).await;
    let (run, ids) = noted_regeneration(&f);
    for id in &ids {
        let reply = f
            .post(&format!("/drafts/{id}/status"), &[("status", "accepted")])
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER);
    }
    let preview = f
        .get(&format!("/pr/org/repo/7/runs/{run}/preview?event=COMMENT"))
        .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    // Not in the review as it'll read, nor any request's body.
    assert!(!preview.body.contains("NOTE-"), "{}", preview.body);
    let payload = hidden_value(&preview.body, "payload");
    assert!(payload.contains("Why `m`?"), "{payload}");
    assert!(!payload.contains("NOTE-"), "{payload}");

    let expected = json!({
        "commit_id": "head7",
        "body": "Mostly fine.",
        "event": "COMMENT",
        "comments": [
            { "path": "src/lib.rs", "body": "Why `m`?", "line": 3, "side": "RIGHT" },
        ],
    });
    // The submit sends exactly this, with no note in it.
    takes_review(&f, &expected).await;
    let posted = f
        .post(
            &format!("/pr/org/repo/7/runs/{run}/submit"),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    for request in f.github.received_requests().await.unwrap() {
        let body = String::from_utf8(request.body).unwrap();
        assert!(!body.contains("NOTE-"), "{body}");
    }
}

#[tokio::test]
async fn a_regeneration_after_a_review_github_took_anyway_does_not_post_it_again() {
    let f = submit_failed(&[0, 1]).await;
    // Revising the run copies its accepted drafts, still accepted.
    let (regeneration, ids) = regenerate(&f);
    let status = |id: i64| {
        let store = f.dashboard.app.store();
        store.draft_row(id).unwrap().unwrap().status
    };
    assert_eq!(status(ids[0]), "accepted");
    assert_eq!(status(ids[1]), "accepted");
    assert_eq!(status(ids[2]), "pending");

    // Its preview checks the review the first run left, first.
    let uri = format!("/pr/org/repo/7/runs/{regeneration}/preview?event=COMMENT");
    let preview = f.get(&uri).await.body;
    assert!(
        preview.contains("An earlier submit on this PR sent a review GitHub never answered."),
        "{preview}"
    );
    let payload = hidden_value(&preview, "payload");
    my_reviews(&f, true, &["Why `m`?"]).await;
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&f.github)
        .await;
    let found = f
        .post(
            &format!("/pr/org/repo/7/runs/{regeneration}/submit"),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(found.status, StatusCode::CONFLICT, "{}", found.body);
    assert!(found.body.contains("submitted after all"), "{}", found.body);
    // The first run's drafts, and the copies of them, are posted; the one
    // revised from a posted draft is left, named, for you to check.
    assert_eq!(f.status(0), "posted");
    assert_eq!(f.status(1), "posted");
    assert_eq!(status(ids[0]), "posted");
    assert_eq!(status(ids[1]), "posted");
    assert_eq!(status(ids[2]), "pending");
    assert!(
        found.body.contains(&format!(
            "draft {}</a> are revised from drafts it posted",
            ids[2]
        )),
        "{}",
        found.body
    );
}

#[tokio::test]
async fn a_review_github_took_anyway_marks_its_copies_in_a_regeneration_posted() {
    let f = submit_failed(&[0, 1]).await;
    let (_, ids) = regenerate(&f);
    // The run the review is from is submitted again, not the regeneration.
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    let payload = hidden_value(&preview, "payload");
    my_reviews(&f, true, &["Why `m`?"]).await;
    let found = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(found.status, StatusCode::CONFLICT, "{}", found.body);
    let status = |id: i64| {
        let store = f.dashboard.app.store();
        store.draft_row(id).unwrap().unwrap().status
    };
    // Submitting the regeneration can't post them again.
    assert_eq!(status(ids[0]), "posted");
    assert_eq!(status(ids[1]), "posted");
    assert_eq!(status(ids[2]), "pending");
}

#[tokio::test]
async fn a_posted_review_lists_the_copies_it_marks_posted_in_other_runs() {
    let f = fixture(false).await;
    accept(&f, 0).await;
    accept(&f, 1).await;
    let payload = f.previewed_payload("COMMENT").await;
    // Regenerated before the post: its copies are accepted.
    let (regeneration, ids) = regenerate(&f);
    takes_review(
        &f,
        &json!({
            "commit_id": "head7", "body": "Mostly fine.", "event": "COMMENT",
            "comments": [{ "path": "src/lib.rs", "body": "Why `m`?", "line": 3, "side": "RIGHT" }],
        }),
    )
    .await;
    let posted = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    let card = card_of(&posted.body);
    for id in &ids[..2] {
        assert!(
            card.contains(&format!(
                r#"<a href="/pr/org/repo/7?run={regeneration}#draft-{id}">draft {id}</a>"#
            )),
            "{card}"
        );
    }
    assert!(card.contains("are word for word what was posted"), "{card}");
    // There are drafts to look at, so the script stays on the card.
    assert!(!card.contains(r#"id="posted""#), "{card}");
    // The revised one isn't a copy, so it isn't listed.
    assert!(!card.contains(&format!("draft {}<", ids[2])), "{card}");
    let status = |id: i64| {
        let store = f.dashboard.app.store();
        store.draft_row(id).unwrap().unwrap().status
    };
    assert_eq!(status(ids[0]), "posted");
    assert_eq!(status(ids[1]), "posted");
    assert_ne!(status(ids[2]), "posted");
}

#[tokio::test]
async fn once_the_pr_moves_on_a_drafts_lines_link_to_the_file_at_the_reviewed_head() {
    let f = fixture(false).await;
    let moved = PrSnapshot {
        head_sha: "head8".into(),
        ..snapshot(7, "alice", "Add the thing")
    };
    f.dashboard
        .app
        .store()
        .record_whole(&moved, "me", "default", &[])
        .unwrap();
    let page = f.get("/pr/org/repo/7").await;
    let card = card_of_draft(&page.body, f.drafts[1]);
    assert!(
        card.contains(
            r#"<a class="anc" href="https://github.com/org/repo/blob/head7/src/lib.rs?plain=1#L3""#
        ),
        "{card}"
    );
}

/// The PR page's files view, from its tabs to the end of the diff.
fn files_view(html: &str) -> &str {
    let start = html.find(r#"<nav class="views""#).unwrap();
    let end = start + html[start..].find("</section>").unwrap() + "</section>".len();
    &html[start..end]
}

#[tokio::test]
async fn the_files_view_shows_the_diff_with_drafts_and_threads_at_their_lines() {
    let f = fixture(false).await;
    record_threads(&f);
    let page = f.get("/pr/org/repo/7?view=files").await;
    assert_eq!(page.status, StatusCode::OK);
    let view = files_view(&page.body);
    // The summary and the draft that isn't on a line of the diff are over
    // it; the inline draft is under its line, 3.
    let top = &view[view.find("fv-top").unwrap()..view.find("fv-files").unwrap()];
    for (i, shown) in [(0, true), (1, false), (2, true)] {
        assert_eq!(
            top.contains(&format!("id=\"draft-{}\"", f.drafts[i])),
            shown,
            "{i}: {top}"
        );
    }
    insta::assert_snapshot!(readable(&f, view));
}

#[tokio::test]
async fn the_pr_page_links_each_view_keeping_the_run() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7").await;
    let tabs = &page.body[page.body.find(r#"<nav class="views""#).unwrap()..];
    let tabs = &tabs[..tabs.find("</nav>").unwrap()];
    assert!(
        tabs.contains(
            r#"<a class="cur" href="/pr/org/repo/7?view=drafts&amp;since=0" data-view="drafts" role="tab" aria-selected="true">"#
        ),
        "{tabs}"
    );
    assert!(
        tabs.contains(r#"href="/pr/org/repo/7?view=files&amp;since=0" data-view="files""#),
        "{tabs}"
    );
    assert!(page.body.contains(r#"<section id="drafts">"#));
    // Following one, the page doesn't ask for the PR's comments again.
    assert_eq!(f.serve.detailed.lock().unwrap().len(), 1);
    f.get("/pr/org/repo/7?view=files&since=0").await;
    assert_eq!(f.serve.detailed.lock().unwrap().len(), 1);

    let page = f
        .get(&format!("/pr/org/repo/7?run={}&view=files", f.run))
        .await;
    let tabs = &page.body[page.body.find(r#"<nav class="views""#).unwrap()..];
    let tabs = &tabs[..tabs.find("</nav>").unwrap()];
    assert!(
        tabs.contains(&format!(
            r#"<a class="cur" href="/pr/org/repo/7?run={}&amp;view=files&amp;since=0" data-view="files" role="tab" aria-selected="true">"#,
            f.run
        )),
        "{tabs}"
    );
    assert!(page.body.contains(r#"<section class="files" id="drafts""#));
    // Anything else is the drafts.
    let page = f.get("/pr/org/repo/7?view=nonsense").await;
    assert!(page.body.contains(r#"<section id="drafts">"#));
}

#[tokio::test]
async fn a_files_diff_loads_on_its_own_for_the_view_to_fetch() {
    let f = fixture(false).await;
    let uri = |path: &str| format!("/pr/org/repo/7/runs/{}/file?path={path}", f.run);
    let file = f.get(&uri("src/lib.rs")).await;
    assert_eq!(file.status, StatusCode::OK);
    assert!(
        file.body.starts_with("<table class=\"d\">"),
        "{}",
        file.body
    );
    assert!(file.body.contains(&format!("id=\"draft-{}\"", f.drafts[1])));
    assert_eq!(
        f.get(&uri("elsewhere.rs")).await.status,
        StatusCode::NOT_FOUND
    );
    let other = f.get("/pr/org/repo/7/runs/999/file?path=src/lib.rs").await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_big_file_with_nothing_on_it_loads_only_when_asked() {
    let f = fixture(false).await;
    let big = (1..=500).fold(String::new(), |big, n| big + &format!("+line {n}\n"));
    let diff = format!(
        "{DIFF}diff --git a/big.txt b/big.txt\nnew file mode 100644\n--- /dev/null\n+++ b/big.txt\n@@ -0,0 +1,500 @@\n{big}"
    );
    let run_dir = f.data.path().join("runs").join(f.run.to_string());
    std::fs::write(run_dir.join("pr.diff"), diff).unwrap();
    let page = f.get("/pr/org/repo/7?view=files").await;
    let view = files_view(&page.body);
    assert!(
        view.contains(&format!(
            r#"hx-get="/pr/org/repo/7/runs/{}/file?path=big.txt&amp;layout=unified""#,
            f.run
        )),
        "{view}"
    );
    assert!(!view.contains("line 250"), "{view}");
    // The file with a draft on it shows as ever.
    assert!(view.contains(&format!("id=\"draft-{}\"", f.drafts[1])));
    let file = f
        .get(&format!("/pr/org/repo/7/runs/{}/file?path=big.txt", f.run))
        .await;
    assert!(file.body.contains("line 250"), "{}", file.body);
}

#[tokio::test]
async fn the_split_layout_puts_the_old_lines_beside_the_new() {
    let f = fixture(false).await;
    record_threads(&f);
    let page = f.get("/pr/org/repo/7?view=files&layout=split").await;
    let body = &page.body;
    let table = &body[body.find("<table class=\"d split\">").unwrap()..];
    // Its end: the draft's own excerpt is a table too, but not the last
    // thing in its box.
    let table = &table[..table.find("</table></div>").unwrap() + "</table>".len()];
    insta::assert_snapshot!(readable(&f, table));
    // Its links keep the layout, and offer the other.
    let head = &body[body.find(r#"id="layouts""#).unwrap()..];
    let head = &head[..head.find("</span>").unwrap()];
    assert!(
        head.contains(
            r#"<a href="/pr/org/repo/7?view=files&amp;layout=unified&amp;since=0" data-layout="unified">"#
        ),
        "{head}"
    );
    assert!(body.contains(r#"href="/pr/org/repo/7?view=drafts&amp;since=0" data-view="drafts""#));
    // A file loaded on its own is laid out the same.
    let file = f
        .get(&format!(
            "/pr/org/repo/7/runs/{}/file?path=src/lib.rs&layout=split",
            f.run
        ))
        .await;
    assert!(
        file.body.starts_with("<table class=\"d split\">"),
        "{}",
        file.body
    );
}

#[tokio::test]
async fn the_file_list_marks_files_with_drafts_and_threads() {
    let f = fixture(false).await;
    record_threads(&f);
    let page = f.get("/pr/org/repo/7?view=files").await;
    let body = &page.body;
    let tree = &body[body.find(r#"<details class="tree" open>"#).unwrap()..];
    let tree = &tree[..tree.find("</details>").unwrap() + "</details>".len()];
    insta::assert_snapshot!(readable(&f, tree));
}

/// A run's diff of four files, in two folders and the root: `src/lib.rs`
/// (the fixture's), `src/util.rs`, `README.md` and `tests/it.rs`.
const FOUR_FILES: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,5 @@
 fn main() {
-    let n = 1;
+    let n = 2;
+    let m = n + 1;
     println!(\"{n}\");
 }
diff --git a/src/util.rs b/src/util.rs
--- a/src/util.rs
+++ b/src/util.rs
@@ -1,2 +1,3 @@
 pub fn id() {}
+pub fn two() {}
 // end
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1 +1,2 @@
 # Thing
+It does things.
diff --git a/tests/it.rs b/tests/it.rs
--- a/tests/it.rs
+++ b/tests/it.rs
@@ -1 +1,2 @@
 #[test]
+fn t() {}
";

#[tokio::test]
async fn the_file_list_groups_files_by_folder_with_count_tags() {
    let f = fixture(false).await;
    record_threads(&f);
    let run_dir = f.data.path().join("runs").join(f.run.to_string());
    std::fs::write(run_dir.join("pr.diff"), FOUR_FILES).unwrap();
    let page = f.get("/pr/org/repo/7?view=files").await;
    let body = &page.body;
    let tree = &body[body.find(r#"<details class="tree" open>"#).unwrap()..];
    let tree = &tree[..tree.find("</details>").unwrap() + "</details>".len()];
    // One heading per change of folder, none for the root's file.
    let headings: Vec<&str> = tree
        .split(r#"<li class="dir">"#)
        .skip(1)
        .map(|rest| &rest[..rest.find("</li>").unwrap()])
        .collect();
    assert_eq!(headings, ["src", "tests"], "{tree}");
    // The links show base names and keep the anchors the files have.
    for (path, name) in [
        ("src/lib.rs", "lib.rs"),
        ("src/util.rs", "util.rs"),
        ("README.md", "README.md"),
        ("tests/it.rs", "it.rs"),
    ] {
        let anchor = crate::links::file_anchor(path);
        let link =
            format!(r##"<a href="#{anchor}" title="{path}"><span class="nm">{name}</span>"##);
        assert!(tree.contains(&link), "{link}\n{tree}");
        assert!(body.contains(&format!(r#"id="{anchor}""#)), "{anchor}");
    }
    // What the tags count is in their labels, not only their colour.
    assert!(
        tree.contains(r#"class="stag t-need cnt" role="img" title="1 draft" aria-label="1 draft""#),
        "{tree}"
    );
    assert!(
        tree.contains(r#"aria-label="4 existing threads""#),
        "{tree}"
    );
    assert_eq!(tree.matches("stag t-need cnt").count(), 1, "{tree}");
    // The legend names each kind that's shown.
    assert!(tree.contains(" your drafts"), "{tree}");
    assert!(tree.contains(" existing threads"), "{tree}");
    // The glyphs the tags replaced.
    assert!(!tree.contains('\u{1F4AC}'), "{tree}");
}

#[tokio::test]
async fn the_file_list_has_no_legend_when_no_file_has_a_tag() {
    let f = fixture(false).await;
    let run_dir = f.data.path().join("runs").join(f.run.to_string());
    std::fs::write(
        run_dir.join("pr.diff"),
        FOUR_FILES.replace("src/lib.rs", "src/other.rs"),
    )
    .unwrap();
    let page = f.get("/pr/org/repo/7?view=files").await;
    assert!(!page.body.contains(r#"class="legend""#), "{}", page.body);
}

#[tokio::test]
async fn the_script_marks_the_selected_draft_in_the_list_without_moving_the_page() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7").await.body;
    for draft in f.drafts {
        assert!(page.contains(&format!(r##"<a href="#draft-{draft}">"##)));
        assert!(page.contains(&format!(r#"id="draft-{draft}""#)));
    }
    let script = f.get("/assets/app.js").await.body;
    let mark = &script[position(&script, "function markInOutline(card)")..];
    let mark = &mark[..position(mark, "\n  }\n")];
    assert!(
        mark.contains(r#"link.setAttribute("aria-current", "true");"#),
        "{mark}"
    );
    assert!(mark.contains("list.scrollTop"), "{mark}");
    // It would scroll the page too.
    assert!(!mark.contains("scrollIntoView"), "{mark}");
}

#[tokio::test]
async fn the_files_view_keeps_the_hooks_the_script_uses() {
    let f = fixture(false).await;
    for layout in ["unified", "split"] {
        let page = f
            .get(&format!("/pr/org/repo/7?view=files&layout={layout}"))
            .await;
        let view = files_view(&page.body);
        let section = &view[view.find("<section").unwrap()..];
        let section = &section[..section.find('>').unwrap()];
        assert!(section.contains(r#"id="drafts""#), "{section}");
        assert!(section.contains(r#"class="files""#), "{section}");
        assert!(
            section.contains(&format!(r#"data-layout="{layout}""#)),
            "{section}"
        );
        assert!(section.contains("data-viewed="), "{section}");
        let anchor = crate::links::file_anchor("src/lib.rs");
        assert!(
            view.contains(&format!(
                r#"<div class="file" id="{anchor}" data-path="src/lib.rs">"#
            )),
            "{view}"
        );
        assert!(
            view.contains(r#"<button class="fold" type="button" title="Fold or unfold this file" aria-expanded="true">"#),
            "{view}"
        );
        assert!(view.contains(r#"<label class="viewed""#), "{view}");
        assert!(view.contains(r#"<input type="checkbox">"#), "{view}");
        assert!(view.contains(r#"<details class="tree" open>"#), "{view}");
        assert!(
            view.contains(&format!(r##"<a href="#{anchor}""##)),
            "{view}"
        );
        for to in ["unified", "split"] {
            assert!(
                view.contains(&format!(r#"data-layout="{to}""#)),
                "{to}: {view}"
            );
        }
        assert!(view.contains(r#"id="layouts""#), "{view}");
    }
}

#[tokio::test]
async fn an_accepted_draft_has_a_one_line_form_with_expand_and_undo() {
    let f = fixture(false).await;
    // A first line that is markup, under a fence marker and a blank line.
    let hostile = "```\n\n<script>alert(1)</script> Why `m`?\nSecond line.";
    assert!(
        f.dashboard
            .app
            .store()
            .edit_draft(f.drafts[1], hostile)
            .unwrap()
    );
    let before = f.get("/pr/org/repo/7?view=files").await;
    let card = card_of_draft(&before.body, f.drafts[1]);
    assert!(!card.contains("oneline"), "{card}");
    assert_eq!(accept(&f, 1).await.status, StatusCode::SEE_OTHER);
    let page = f.get("/pr/org/repo/7?view=files").await;
    let card = card_of_draft(&page.body, f.drafts[1]);
    let strip = &card[card.find(r#"<div class="oneline">"#).unwrap()..];
    assert!(
        strip.contains(r#"class="stag st accepted t-good""#),
        "{strip}"
    );
    assert!(strip.contains("accepted</span>"), "{strip}");
    // The first line that says something, as plain text, escaped.
    assert!(
        strip.contains(
            r#"<span class="first">&lt;script&gt;alert(1)&lt;/script&gt; Why `m`?</span>"#
        ),
        "{strip}"
    );
    assert!(!strip.contains("<script"), "{strip}");
    assert!(!strip.contains("Second line"), "{strip}");
    assert!(
        strip.contains(
            r#"<button class="btn sm expand" type="button" data-expand-draft>Expand</button>"#
        ),
        "{strip}"
    );
    // Undo is its own copy of the decision, with the CSRF field.
    let status = format!("/drafts/{}/status", f.drafts[1]);
    assert!(
        strip.contains(&format!(r#"action="{status}" hx-post="{status}""#)),
        "{strip}"
    );
    assert!(
        strip.contains(&format!(r#"name="csrf" value="{}""#, f.token())),
        "{strip}"
    );
    assert!(
        strip.contains(r#"<button class="btn sm" name="status" value="pending">Undo</button>"#),
        "{strip}"
    );
    // The strip is the card's last child, after its footer.
    assert!(
        card.ends_with("</form></div></article>") && !strip[1..].contains("<article"),
        "{card}"
    );
    assert!(
        card.contains(r#"</details></div><div class="oneline">"#),
        "{card}"
    );
    // Pending drafts have none.
    let other = card_of_draft(&page.body, f.drafts[2]);
    assert!(!other.contains("oneline"), "{other}");
}

/// `n` lines of a file, `line 1` to `line n`.
fn numbered(n: u32) -> String {
    (1..=n).fold(String::new(), |text, i| text + &format!("line {i}\n"))
}

/// The expander buttons in `html`, by their `hx-get`, unescaped.
fn expanders(html: &str) -> Vec<String> {
    html.split(r#"<button class="x" type="button" hx-get=""#)
        .skip(1)
        .map(|rest| rest[..rest.find('"').unwrap()].replace("&amp;", "&"))
        .collect()
}

#[tokio::test]
async fn unchanged_lines_expand_from_the_mirror_only_when_it_has_the_head() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7?view=files").await;
    assert!(expanders(&page.body).is_empty(), "{}", page.body);

    // The hunk is lines 1 to 5 of 35, with all of git's context after its
    // change, so there may be more; old line n is new line n+1 after it,
    // since it adds a line.
    let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,4 +1,5 @@
 line 1
+line 2
 line 3
 line 4
 line 5
";
    let run_dir = f.data.path().join("runs").join(f.run.to_string());
    std::fs::write(run_dir.join("pr.diff"), diff).unwrap();
    let page = f.get("/pr/org/repo/7?view=files").await;
    assert!(expanders(&page.body).is_empty(), "{}", page.body);
    f.mirror.add("head7", "src/lib.rs", &numbered(35));
    let page = f.get("/pr/org/repo/7?view=files").await;
    let run = f.run;
    let down = format!(
        "/pr/org/repo/7/runs/{run}/context?path=src%2Flib.rs&start=6&dir=down&layout=unified"
    );
    assert_eq!(expanders(&page.body), [down.as_str()]);
    let rows = f.get(&down).await;
    assert_eq!(rows.status, StatusCode::OK);
    insta::assert_snapshot!(readable(&f, &rows.body));
    // The rest, to the end of the file, and then nothing more.
    let rest = format!(
        "/pr/org/repo/7/runs/{run}/context?path=src%2Flib.rs&start=26&dir=down&layout=unified"
    );
    assert_eq!(expanders(&rows.body), [rest.as_str()]);
    let rows = f.get(&rest).await;
    assert!(
        rows.body.contains(r#"<td class="n">35</td>"#),
        "{}",
        rows.body
    );
    assert!(expanders(&rows.body).is_empty(), "{}", rows.body);
}

/// A run's diff of `two.txt`, 32 lines long: a hunk at each end, with
/// lines 4 to 29 left out between them.
const TWO_HUNKS: &str = "\
diff --git a/two.txt b/two.txt
--- a/two.txt
+++ b/two.txt
@@ -1,3 +1,3 @@
 line 1
-old 2
+line 2
 line 3
@@ -30,3 +30,3 @@
 line 30
-old 31
+line 31
 line 32
";

#[tokio::test]
async fn a_gap_between_hunks_expands_up_down_or_all_at_once() {
    let f = fixture(false).await;
    let run_dir = f.data.path().join("runs").join(f.run.to_string());
    std::fs::write(run_dir.join("pr.diff"), TWO_HUNKS).unwrap();
    f.mirror.add("head7", "two.txt", &numbered(32));
    let page = f.get("/pr/org/repo/7?view=files&layout=split").await;
    let base = format!("/pr/org/repo/7/runs/{}/context?path=two.txt", f.run);
    // Lines 4 to 29 are left out, more than one click's worth. The last
    // hunk has less context after its change than git gives, so the file
    // ends there.
    assert_eq!(
        expanders(&page.body),
        [
            format!("{base}&start=4&dir=down&layout=split&end=29"),
            format!("{base}&start=4&dir=up&layout=split&end=29"),
        ]
    );
    // Up from the hunk below, whose header moves over what's left.
    let up = f
        .get(&format!("{base}&start=4&dir=up&layout=split&end=29"))
        .await;
    let body = &up.body;
    assert!(body.starts_with(r#"<tr class="hh">"#), "{body}");
    assert!(body.contains("@@ -30,3 +30,3 @@"), "{body}");
    assert!(
        body.contains("line 10") && body.contains("line 29"),
        "{body}"
    );
    assert!(!body.contains("line 9<"), "{body}");
    // What's left fits in one click.
    assert_eq!(
        expanders(body),
        [format!("{base}&start=4&dir=all&layout=split&end=9")]
    );
    let all = f
        .get(&format!("{base}&start=4&dir=all&layout=split&end=9"))
        .await;
    assert!(all.body.contains("line 4") && all.body.contains("line 9"));
    assert!(expanders(&all.body).is_empty(), "{}", all.body);
    // Lines in the diff aren't a gap.
    let inside = f
        .get(&format!("{base}&start=2&dir=all&layout=split&end=3"))
        .await;
    assert_eq!(inside.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn an_expander_keeps_its_hunk_header_when_the_mirror_loses_the_file() {
    let f = fixture(false).await;
    let run_dir = f.data.path().join("runs").join(f.run.to_string());
    std::fs::write(run_dir.join("pr.diff"), TWO_HUNKS).unwrap();
    // The mirror has the head, but not the file there.
    f.mirror.add("head7", "elsewhere.txt", "");
    let up = f
        .get(&format!(
            "/pr/org/repo/7/runs/{}/context?path=two.txt&start=4&dir=up&layout=unified&end=29",
            f.run
        ))
        .await;
    assert_eq!(up.status, StatusCode::OK);
    let body = &up.body;
    assert!(body.contains("@@ -30,3 +30,3 @@"), "{body}");
    assert!(body.contains("no longer has this file"), "{body}");
    assert!(expanders(body).is_empty(), "{body}");
}

/// The PR page's summary of its review threads.
fn threads_summary(body: &str) -> &str {
    let note = &body[position(body, r#"<a class="threads-note" id="existing""#)..];
    &note[..position(note, "</a>")]
}

/// The whole-PR threads section, below the drafts.
fn threads_section(body: &str) -> &str {
    &body[body.find(r#"<section id="threads">"#).unwrap()..]
}

/// PR 7 polled again with `threads`, beside the fixture's `t1`, which
/// is on no draft's lines.
fn record_pr7_threads(f: &Fixture, threads: Vec<Thread>) {
    let snap = PrSnapshot {
        threads,
        ..snapshot(7, "alice", "Add the thing")
    };
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
}

#[tokio::test]
async fn a_posted_comments_thread_is_its_draft_and_not_an_existing_thread() {
    let f = fixture(false).await;
    accept(&f, 0).await;
    accept(&f, 1).await;
    let payload = f.previewed_payload("COMMENT").await;
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .respond_with(created("PRR_5"))
        .expect(1)
        .mount(&f.github)
        .await;
    mutation(
        "PullRequestReview { comments",
        &json!({ "review": "PRR_5" }),
    )
    .respond_with(data(&json!({ "node": { "comments": { "nodes": [
            { "id": "PRRC_9", "path": "src/lib.rs", "body": "Why `m`?", "replyTo": null },
        ] } } })))
    .expect(1)
    .mount(&f.github)
    .await;
    let posted = f
        .post(
            &f.submit_uri(),
            &[("event", "COMMENT"), ("payload", &payload)],
        )
        .await;
    assert_eq!(posted.status, StatusCode::OK, "{}", posted.body);
    let recorded = f.dashboard.app.store().posted_drafts(&key(7)).unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        (recorded[0].id, recorded[0].comment.as_deref()),
        (f.drafts[1], Some("PRRC_9"))
    );

    // The next fetch has its thread, answered, and someone's on its lines.
    let mut mine = review_thread("t-mine", "src/lib.rs", Some(3), "me", "Why `m`?");
    mine.comments[0].id = "PRRC_9".into();
    let reply = review_thread("t-x", "src/lib.rs", Some(3), "alice", "It's used below.");
    mine.comments.extend(reply.comments);
    let bob = review_thread("t-bob", "src/lib.rs", Some(3), "bob", "Is `m` used?");
    record_pr7_threads(&f, vec![mine, bob]);
    let page = f.get("/pr/org/repo/7").await;
    let summary = threads_summary(&page.body);
    assert!(
        summary.contains(">2 existing threads, 1 posted from here"),
        "{summary}"
    );
    assert!(!summary.contains("#discussion_t-mine"), "{summary}");
    let card = card_of_draft(&page.body, f.drafts[1]);
    assert!(card.contains("Posted from here ↗"), "{card}");
    assert!(card.contains("#discussion_t-mine"), "{card}");
    let draft = format!(r#"id="draft-{}""#, f.drafts[1]);
    let github = attr_beside(&page.body, &draft, "data-github").unwrap();
    assert!(github.ends_with("#discussion_t-mine"), "{github}");
    // Answered, so the thread's under it.
    assert!(card.contains("used below."), "{card}");
    assert!(!card.contains("overlaps an existing thread"), "{card}");
    assert!(!card.contains("Thumbs-up"), "{card}");
    assert!(!card.contains("#discussion_t-bob"), "{card}");
}

#[tokio::test]
async fn a_thread_posted_before_its_comment_was_recorded_is_matched_by_its_text() {
    let f = fixture(false).await;
    f.dashboard.app.store().mark_posted(&[f.drafts[1]]).unwrap();
    let mine = review_thread("t-mine", "src/lib.rs", Some(3), "me", "Why `m`?");
    // Word for word too, but not yours.
    let bobs = review_thread("t-bob", "src/lib.rs", Some(3), "bob", "Why `m`?");
    record_pr7_threads(&f, vec![bobs, mine]);
    let page = f.get("/pr/org/repo/7").await;
    let summary = threads_summary(&page.body);
    assert!(
        summary.contains(">2 existing threads, 1 posted from here"),
        "{summary}"
    );
    let section = threads_section(&page.body);
    assert!(section.contains("#discussion_t-bob"), "{section}");
    let card = card_of_draft(&page.body, f.drafts[1]);
    assert!(card.contains("Posted from here ↗"), "{card}");
    assert!(card.contains("#discussion_t-mine"), "{card}");
}

#[tokio::test]
async fn your_own_thread_written_on_github_is_yours_and_still_overlaps() {
    let f = fixture(false).await;
    // Word for word the draft, which isn't posted.
    let mine = review_thread("t-mine", "src/lib.rs", Some(3), "me", "Why `m`?");
    record_pr7_threads(&f, vec![mine]);
    let page = f.get("/pr/org/repo/7").await;
    let summary = threads_summary(&page.body);
    assert!(
        summary.contains(">2 existing threads, 1 overlapping 1 draft"),
        "{summary}"
    );
    assert!(!summary.contains("posted from here"), "{summary}");
    let card = card_of_draft(&page.body, f.drafts[1]);
    assert!(card.contains("overlaps an existing thread"), "{card}");
    assert!(card.contains(">yours</span>"), "{card}");
    assert!(card.contains("Thumbs-up me instead"), "{card}");
    assert!(!card.contains("Posted from here"), "{card}");
}

#[tokio::test]
async fn a_rejected_draft_overlaps_nothing() {
    let f = fixture(false).await;
    let bob = review_thread("t-bob", "src/lib.rs", Some(3), "bob", "Is `m` used?");
    record_pr7_threads(&f, vec![bob]);
    f.post(
        &format!("/drafts/{}/status", f.drafts[1]),
        &[("status", "rejected")],
    )
    .await;
    let page = f.get("/pr/org/repo/7").await;
    let summary = threads_summary(&page.body);
    assert!(summary.contains(">2 existing threads"), "{summary}");
}

#[tokio::test]
async fn a_thread_you_posted_is_its_drafts_and_an_existing_thread_to_the_rest() {
    let f = fixture(false).await;
    let (regeneration, ids) = regenerate(&f);
    {
        let mut store = f.dashboard.app.store();
        // Posted from the first run, and its copy in the regeneration
        // marked posted with it.
        store.mark_posted(&[f.drafts[1], ids[1]]).unwrap();
        store
            .record_posted_comments(&[(f.drafts[1], "PRRC_9".into())])
            .unwrap();
    }
    let mut mine = review_thread("t-mine", "src/lib.rs", Some(3), "me", "Why `m`?");
    mine.comments[0].id = "PRRC_9".into();
    record_pr7_threads(&f, vec![mine]);

    // The regeneration's other draft on those lines overlaps it.
    let page = f.get(&format!("/pr/org/repo/7?run={regeneration}")).await;
    let summary = threads_summary(&page.body);
    assert!(
        summary.contains(">2 existing threads, 1 overlapping 1 draft"),
        "{summary}"
    );
    let other = card_of_draft(&page.body, ids[2]);
    assert!(other.contains("overlaps an existing thread"), "{other}");
    assert!(
        other.contains(&format!("you posted this from run {}", f.run)),
        "{other}"
    );
    assert!(other.contains("Thumbs-up me instead"), "{other}");
    let copy = card_of_draft(&page.body, ids[1]);
    assert!(copy.contains("Posted from here ↗"), "{copy}");

    // On its own run, it's only the draft's.
    let page = f.get(&format!("/pr/org/repo/7?run={}", f.run)).await;
    let summary = threads_summary(&page.body);
    assert!(
        summary.contains(">1 existing thread, 1 posted from here"),
        "{summary}"
    );
    assert!(!summary.contains("#discussion_t-mine"), "{summary}");
    let card = card_of_draft(&page.body, f.drafts[1]);
    assert!(card.contains("Posted from here ↗"), "{card}");
    // Nor does its diff show it as an existing thread.
    let page = f
        .get(&format!("/pr/org/repo/7?run={}&view=files", f.run))
        .await;
    let view = files_view(&page.body);
    assert!(!view.contains("you posted this from run"), "{view}");
}

#[tokio::test]
async fn a_draft_that_chose_a_thread_but_went_inline_is_not_in_it() {
    let f = fixture(false).await;
    let bob = review_thread("t-bob", "src/lib.rs", Some(3), "bob", "Is `m` used?");
    let mut mine = review_thread("t-mine", "src/lib.rs", Some(3), "me", "Why `m`?");
    mine.comments[0].id = "PRRC_9".into();
    record_pr7_threads(&f, vec![bob, mine]);
    // GitHub took it inline but marking it failed, and it chose bob's
    // thread before the next submit found the review and marked it.
    f.dashboard
        .app
        .store()
        .record_posted_comments(&[(f.drafts[1], "PRRC_9".into())])
        .unwrap();
    choose(&f, 1, "reply", "t-bob", "").await;
    f.dashboard.app.store().mark_posted(&[f.drafts[1]]).unwrap();
    let page = f.get("/pr/org/repo/7").await;
    let summary = threads_summary(&page.body);
    assert!(
        summary.contains(">2 existing threads, 1 posted from here"),
        "{summary}"
    );
    let section = threads_section(&page.body);
    assert!(section.contains("#discussion_t-bob"), "{section}");
    let card = card_of_draft(&page.body, f.drafts[1]);
    assert!(card.contains("Posted from here ↗"), "{card}");
    assert!(!card.contains("Posted in this thread:"), "{card}");
    assert!(!card.contains("#discussion_t-bob"), "{card}");
}

#[tokio::test]
async fn a_thread_a_posted_reply_went_in_is_with_its_draft() {
    let f = fixture(false).await;
    let bob = review_thread("t-bob", "src/lib.rs", Some(3), "bob", "Is `m` used?");
    record_pr7_threads(&f, vec![bob]);
    choose(&f, 1, "reply", "t-bob", "").await;
    f.dashboard.app.store().mark_posted(&[f.drafts[1]]).unwrap();
    let page = f.get("/pr/org/repo/7").await;
    let summary = threads_summary(&page.body);
    assert!(
        summary.contains(">1 existing thread, 1 posted from here"),
        "{summary}"
    );
    assert!(!summary.contains("#discussion_t-bob"), "{summary}");
    let card = card_of_draft(&page.body, f.drafts[1]);
    assert!(card.contains("Posted in this thread:"), "{card}");
    assert!(card.contains("#discussion_t-bob"), "{card}");
    // `o` opens the reply itself once a poll has brought it, not the thread.
    let draft = format!(r#"id="draft-{}""#, f.drafts[1]);
    assert_eq!(attr_beside(&page.body, &draft, "data-github"), None);
    poll_bobs_thread(&f, &["t-reply"]);
    let page = f.get("/pr/org/repo/7").await;
    let github = attr_beside(&page.body, &draft, "data-github").unwrap();
    assert!(github.ends_with("#discussion_t-reply"), "{github}");
}

/// Polls PR 7 with bob's thread and a reply of yours in it for each of
/// `replies`, all with the inline draft's text.
fn poll_bobs_thread(f: &Fixture, replies: &[&str]) {
    let mut bob = review_thread("t-bob", "src/lib.rs", Some(3), "bob", "Is `m` used?");
    for id in replies {
        let reply = review_thread(id, "src/lib.rs", Some(3), "me", "Why `m`?");
        bob.comments.extend(reply.comments);
    }
    // The store tells a poll from what came before it by the millisecond.
    std::thread::sleep(Duration::from_millis(2));
    record_pr7_threads(f, vec![bob]);
    std::thread::sleep(Duration::from_millis(2));
}

/// Where `o` on the fixture's inline draft goes, if not to the PR.
async fn inline_drafts_github(f: &Fixture) -> Option<String> {
    let page = f.get("/pr/org/repo/7").await.body;
    let draft = format!(r#"id="draft-{}""#, f.drafts[1]);
    attr_beside(&page, &draft, "data-github").map(str::to_owned)
}

#[tokio::test]
async fn a_posted_reply_has_no_page_while_two_comments_could_be_it() {
    let f = fixture(false).await;
    poll_bobs_thread(&f, &[]);
    choose(&f, 1, "reply", "t-bob", "").await;
    f.dashboard.app.store().mark_posted(&[f.drafts[1]]).unwrap();
    // Another draft with its text went in the thread too.
    poll_bobs_thread(&f, &["t-one", "t-two"]);
    assert_eq!(inline_drafts_github(&f).await, None);
}

#[tokio::test]
async fn an_older_comment_with_a_posted_replys_text_isnt_taken_for_it() {
    let f = fixture(false).await;
    poll_bobs_thread(&f, &["t-old"]);
    choose(&f, 1, "reply", "t-bob", "").await;
    f.dashboard.app.store().mark_posted(&[f.drafts[1]]).unwrap();
    // The reply itself hasn't been polled yet.
    assert_eq!(inline_drafts_github(&f).await, None);
    // A poll brings it without its body, as polls do.
    let mut bob = review_thread("t-bob", "src/lib.rs", Some(3), "bob", "Is `m` used?");
    for id in ["t-old", "t-new"] {
        let reply = review_thread(id, "src/lib.rs", Some(3), "me", "");
        bob.comments.extend(reply.comments);
    }
    let snap = PrSnapshot {
        threads: vec![bob],
        ..snapshot(7, "alice", "Add the thing")
    };
    std::thread::sleep(Duration::from_millis(2));
    f.dashboard
        .app
        .store()
        .record_summary(&snap, "me", "default", &[])
        .unwrap();
    assert_eq!(inline_drafts_github(&f).await, None);
}

#[tokio::test]
async fn a_comment_another_draft_became_isnt_taken_for_a_posted_reply() {
    let f = fixture(false).await;
    let mine = || {
        let mut mine = review_thread("t-mine", "src/lib.rs", Some(3), "me", "Why `m`?");
        mine.comments[0].id = "PRRC_9".into();
        mine
    };
    record_pr7_threads(&f, vec![mine()]);
    choose(&f, 1, "reply", "t-mine", "").await;
    f.dashboard.app.store().mark_posted(&[f.drafts[1]]).unwrap();
    // Another draft, with the same text, started the thread.
    rusqlite::Connection::open(f.data.path().join("state.db"))
        .unwrap()
        .execute(
            "INSERT INTO drafts (run_id, kind, path, line, side, original_body, status,
                                 unanchored, posted_comment, created_at, updated_at)
             SELECT run_id, kind, path, line, side, original_body, 'posted', 0, 'PRRC_9',
                    created_at, updated_at
             FROM drafts WHERE id = ?1",
            [f.drafts[1]],
        )
        .unwrap();
    let mut polled = mine();
    let reply = review_thread("t-reply", "src/lib.rs", Some(3), "me", "Why `m`?");
    polled.comments.extend(reply.comments);
    std::thread::sleep(Duration::from_millis(2));
    record_pr7_threads(&f, vec![polled]);
    let github = inline_drafts_github(&f).await.unwrap();
    assert!(github.ends_with("#discussion_t-reply"), "{github}");
}

#[tokio::test]
async fn the_queue_lists_running_and_queued_runs_in_order() {
    let f = fixture(false).await;
    f.with_queue();
    let page = f.get("/queue").await;
    assert_eq!(page.status, StatusCode::OK);
    insta::assert_snapshot!(readable(&f, &page.body));
}

#[tokio::test]
async fn the_queue_says_so_when_nothing_is_queued() {
    let f = fixture(false).await;
    let page = f.get("/queue").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body.contains("Nothing is queued or running."),
        "{}",
        page.body
    );
}

#[tokio::test]
async fn the_top_bar_links_the_queue() {
    let f = fixture(false).await;
    let index = f.get("/").await;
    assert!(index.body.contains("href=\"/queue\""), "{}", index.body);
}

/// The top bar's `ai: R←Q` counts only queued runs that start by
/// themselves: one whose head isn't checked for `.claude` yet does, one
/// manual reviews or a failed check hold doesn't. Its details are in the
/// popover, which `ai` opens and which links the queue.
#[tokio::test]
async fn the_top_bar_counts_runs_as_ai_leaving_held_ones_out() {
    let counts = |page: &str| {
        let at = page.find(r#"<span class="counts" id="counts">"#).unwrap();
        page[at..at + page[at..].find("</header>").unwrap()].to_owned()
    };
    let f = fixture(false).await;
    let (_, queued) = f.with_queue();
    let bar = counts(&f.get("/").await.body);
    // PR 10's head isn't checked yet: it starts once the check passes.
    assert!(
        bar.contains(
            r#"<a class="ai" id="ai-link" href="/queue" aria-describedby="ai-pop">ai: <b>1</b>←<b>1</b></a>"#
        ),
        "{bar}"
    );
    assert!(
        bar.contains(r#"<span class="pop" role="tooltip" id="ai-pop">"#),
        "{bar}"
    );
    assert!(
        bar.contains(r#"<span class="line"><b>1</b> queued · <b>1</b> running</span>"#),
        "{bar}"
    );
    assert!(
        bar.contains(
            r#"<span class="line"><span class="sync" id="sync-status">synced 3m ago</span></span>"#
        ),
        "{bar}"
    );
    assert!(
        bar.contains(r#"<a id="ai-queue" href="/queue">the queue</a>"#),
        "{bar}"
    );
    assert!(!bar.contains("manual reviews"), "{bar}");
    // Nothing is held back, so nothing shows beside the counts.
    assert!(
        bar.contains(r#"<span class="sync-trouble" id="sync-trouble"></span>"#),
        "{bar}"
    );

    // A failed check holds it.
    f.store()
        .record_check(&key(10), "base", "head10", Err("no diff"))
        .unwrap();
    let bar = counts(&f.get("/").await.body);
    assert!(bar.contains("ai: <b>1</b>←<b>0</b></a>"), "{bar}");
    assert!(bar.contains("<b>0</b> queued · <b>1</b> running"), "{bar}");
    assert!(f.queued_ids().contains(&queued), "still queued, only held");

    // Manual reviews hold the rest; the popover names them.
    let f = fixture(true).await;
    f.with_queue();
    let bar = counts(&f.get("/").await.body);
    assert!(bar.contains("ai: <b>1</b>←<b>0</b></a>"), "{bar}");
    assert!(
        bar.contains(
            r#"<span class="line"><a class="held" id="ai-manual" href="/settings">manual reviews</a></span>"#
        ),
        "{bar}"
    );
}

/// Counts the store can't read don't fail the page they head.
#[tokio::test]
async fn the_top_bar_says_when_it_cant_read_the_counts() {
    let f = fixture(false).await;
    rusqlite::Connection::open(f.data.path().join("state.db"))
        .unwrap()
        .execute_batch("ALTER TABLE runs RENAME TO unreadable")
        .unwrap();
    // Settings reads no runs of its own.
    let page = f.get("/settings").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(
        page.body.contains(r#"aria-describedby="ai-pop">ai: ?</a>"#),
        "{}",
        page.body
    );
    assert!(!page.body.contains("</b> queued"), "{}", page.body);
}

/// A failed sync shows beside the counts, marked failed, and its gist and
/// the last good sync's age in the popover; the heartbeat counts on from
/// that age.
#[tokio::test]
async fn a_failed_sync_shows_in_the_top_bar_with_its_gist_in_the_popover() {
    let f = fixture(false).await;
    *f.serve.sync_status.lock().unwrap() = Some(crate::SyncStatus::Failed {
        why: "searching review requests: connection <reset>".into(),
        synced: Some(Duration::from_mins(3)),
    });
    let page = f.get("/").await.body;
    assert!(
        page.contains(
            r#"<span class="sync trouble failed" id="sync-status" data-beside="sync failed">sync failed: searching review requests: connection &lt;reset&gt; · synced 3m ago</span>"#
        ),
        "{page}"
    );
    assert!(
        page.contains(r#"<span class="sync-trouble failed" id="sync-trouble">sync failed</span>"#),
        "{page}"
    );
    let answer = beat(&f).await;
    assert_eq!(answer["synced_secs"], 180);
    let style = f.get("/assets/style.css").await.body;
    assert!(style.contains(".sync-trouble.failed {"));
}

/// Syncing held back shows beside the counts as well as in the popover.
#[tokio::test]
async fn a_sync_held_back_shows_in_the_top_bar_itself() {
    let f = fixture(false).await;
    *f.serve.sync_status.lock().unwrap() = Some(crate::SyncStatus::Paused(Duration::from_mins(12)));
    let page = f.get("/").await.body;
    assert!(
        page.contains(
            r#"<span class="sync trouble" id="sync-status" data-beside="paused for 12m">paused for 12m</span>"#
        ),
        "{page}"
    );
    assert!(
        page.contains(r#"<span class="sync-trouble" id="sync-trouble">paused for 12m</span>"#),
        "{page}"
    );
    // The heartbeat's status carries the mark the page's script copies.
    assert_eq!(
        beat(&f).await["status"],
        r#"<span class="sync trouble" id="sync-status" data-beside="paused for 12m">paused for 12m</span>"#
    );
    let script = f.get("/assets/app.js").await.body;
    assert!(
        script.contains(
            r#"sayBeside(fresh.dataset.beside || "", fresh.classList.contains("failed"));"#
        )
    );
}

#[tokio::test]
async fn moving_a_run_down_reorders_the_queue_and_comes_back() {
    let f = fixture(false).await;
    let (_, first) = f.with_queue();
    // PR 8's run failed, so queueing its head again puts it back in line.
    let second = {
        let mut store = f.store();
        store
            .queue_review(&ReviewRequest {
                key: key(8),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "head8".into(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap()
            .id
    };
    assert_eq!(f.queued_ids(), [first, second]);

    let reply = f
        .post(&format!("/queue/{first}/move"), &[("dir", "down")])
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(
        reply.headers[header::LOCATION],
        format!("/queue#run-{first}").as_str()
    );
    assert_eq!(f.queued_ids(), [second, first]);
}

#[tokio::test]
async fn a_move_answers_htmx_with_the_list_alone() {
    let f = fixture(false).await;
    let (_, queued) = f.with_queue();
    let token = f.token();
    let fields = [("dir", "up"), ("csrf", token.as_str())];
    let request = form(&format!("/queue/{queued}/move"))
        .header("hx-request", "true")
        .body(encode(&fields))
        .unwrap();
    let reply = f.send(request).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("id=\"queue\""), "{}", reply.body);
    assert!(!reply.body.contains("<!DOCTYPE"), "{}", reply.body);
}

#[tokio::test]
async fn a_running_run_cant_be_moved() {
    let f = fixture(false).await;
    let (running, _) = f.with_queue();
    let reply = f
        .post(&format!("/queue/{running}/move"), &[("dir", "up")])
        .await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
    assert!(reply.body.contains("only a queued run"), "{}", reply.body);
}

#[tokio::test]
async fn moving_a_run_that_isnt_there_is_not_found() {
    let f = fixture(false).await;
    let reply = f.post("/queue/9999/move", &[("dir", "up")]).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
}

#[tokio::test]
async fn moving_the_first_run_up_redraws_rather_than_failing() {
    let f = fixture(false).await;
    let (_, queued) = f.with_queue();
    let reply = f
        .post(&format!("/queue/{queued}/move"), &[("dir", "up")])
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(f.queued_ids(), [queued]);
}

#[tokio::test]
async fn cancelling_asks_first_and_says_what_it_costs() {
    let f = fixture(false).await;
    let (running, queued) = f.with_queue();

    let waiting = f.get(&format!("/queue/{queued}/cancel")).await;
    assert_eq!(waiting.status, StatusCode::OK);
    assert!(
        waiting.body.contains("nothing has been spent"),
        "{}",
        waiting.body
    );
    insta::assert_snapshot!("queue_cancel_card", readable(&f, &waiting.body));

    let started = f.get(&format!("/queue/{running}/cancel")).await;
    assert_eq!(started.status, StatusCode::OK);
    assert!(started.body.contains("agent is killed"), "{}", started.body);
    insta::assert_snapshot!("queue_cancel_running_card", readable(&f, &started.body));
    // Asking cancels nothing.
    assert!(f.serve.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn clearing_stale_reviews_asks_with_the_count_and_drops_only_those() {
    let f = fixture(false).await;
    let (running, closed) = f.with_queue();
    let kept = {
        let mut store = f.store();
        for number in [9, 10, 11] {
            let snap = PrSnapshot {
                review_requested: true,
                head_sha: format!("head{number}"),
                ..snapshot(number, "alice", "Add the thing")
            };
            store.record_whole(&snap, "me", "default", &[]).unwrap();
        }
        let req = store.review_request(&key(11)).unwrap().unwrap();
        store.queue_review(&req).unwrap().unwrap().id
    };
    f.store()
        .remember_closed(&key(10), "2026-09-01T00:00:00Z")
        .unwrap();

    let asked = f.get("/queue/clear-stale").await;
    assert_eq!(asked.status, StatusCode::OK);
    assert!(
        asked.body.contains("Drop 1 queued review?"),
        "{}",
        asked.body
    );
    // Asking drops nothing, and a count that grew since asks again.
    assert_eq!(f.queued_ids(), [closed, kept]);
    let again = f.post("/queue/clear-stale", &[("stale", "0")]).await;
    assert!(
        again.body.contains("Drop 1 queued review?"),
        "{}",
        again.body
    );
    assert_eq!(f.queued_ids(), [closed, kept]);

    let done = f.post("/queue/clear-stale", &[("stale", "1")]).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert!(
        done.body.contains("queued reviews of 1 PR"),
        "{}",
        done.body
    );
    // The PR's name is one link, to its page here.
    let card = card_of(&done.body);
    let dropped = &card[card.find("<ul").expect(card)..card.find("</ul>").expect(card)];
    assert!(
        dropped.contains(r#"<li><a href="/pr/org/repo/10">org/repo#10</a> · "#),
        "{dropped}"
    );
    assert_eq!(dropped.matches("<a ").count(), 1, "{dropped}");
    assert_eq!(f.queued_ids(), [kept]);
    assert_eq!(f.store().run(running).unwrap().unwrap().status, "running");

    let nothing = f.get("/queue/clear-stale").await;
    assert!(
        nothing.body.contains("Nothing in the queue is stale"),
        "{}",
        nothing.body
    );
}

#[tokio::test]
async fn cancelling_goes_through_serve_and_comes_back_to_the_queue() {
    let f = fixture(false).await;
    let (_, queued) = f.with_queue();
    let reply = f.post(&format!("/queue/{queued}/cancel"), &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(reply.headers[header::LOCATION], "/queue");
    assert_eq!(*f.serve.cancelled.lock().unwrap(), [queued]);
}

#[tokio::test]
async fn cancelling_a_finished_run_is_refused() {
    let f = fixture(false).await;
    *f.serve.cancel_result.lock().unwrap() = Some(sanic_store::Cancelled::Finished {
        status: "succeeded".into(),
    });
    let reply = f.post(&format!("/queue/{}/cancel", f.run), &[]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
    assert!(reply.body.contains("nothing to cancel"), "{}", reply.body);
}

#[tokio::test]
async fn cancelling_a_run_that_isnt_there_is_not_found() {
    let f = fixture(false).await;
    *f.serve.cancel_result.lock().unwrap() = Some(sanic_store::Cancelled::NoSuchRun);
    let reply = f.post("/queue/9999/cancel", &[]).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
}

#[tokio::test]
async fn a_cancelled_run_reads_cancelled_and_can_be_started_again() {
    let f = fixture(false).await;
    // PR 8, whose run failed, so queueing its head again requeues it.
    let run = {
        let mut store = f.store();
        store
            .queue_review(&ReviewRequest {
                key: key(8),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "head8".into(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap()
            .id
    };
    f.store().cancel_run(run).unwrap();
    let index = f.get("/").await;
    assert!(index.body.contains("cancelled"), "{}", index.body);
    let ask = f.get("/pr/org/repo/8/review-now").await;
    assert_eq!(ask.status, StatusCode::OK);
    assert!(
        ask.body.contains("You cancelled its last run"),
        "{}",
        ask.body
    );
}
/// A PR nothing here has reviewed still has the conversation GitHub holds,
/// which is what the status line's "unanswered" counts.
#[tokio::test]
async fn a_pr_with_no_reviews_still_shows_its_threads() {
    let f = fixture(false).await;
    let waiting = review_thread("t-9", "src/lib.rs", Some(2), "me", "is this right?");
    let mut waiting = waiting;
    waiting.comments.push(Comment {
        id: "t-9-c2".into(),
        author: "dave".into(),
        body: "no, see the RFC".into(),
        created_at: "2026-09-22T00:00:00Z".into(),
        url: None,
        by_bot: false,
        reacted_at: None,
        published_at: None,
        reactions: vec![],
        edited_at: None,
        body_state: BodyState::Current,
    });
    let snap = PrSnapshot {
        threads: vec![waiting],
        review_decision: Some("APPROVED".into()),
        merge_state: Some("CLEAN".into()),
        ..snapshot(9, "me", "My change")
    };
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
    let page = f.get("/pr/org/repo/9").await;
    assert_eq!(page.status, StatusCode::OK);
    let body = &page.body;
    assert!(body.contains("No reviews yet."), "{body}");
    let section = threads_section(body);
    assert!(section.contains("1 waiting on you"), "{section}");
    assert!(section.contains("waiting on you</span>"), "{section}");
    assert!(section.contains("no, see the RFC"), "{section}");
    // Nothing to revise, so the agent is asked for a review instead.
    assert!(
        section.contains(r#"href="/pr/org/repo/9/review-now""#),
        "{section}"
    );
}

/// The Agent card asked about a thread starts from it, so you edit an
/// instruction rather than writing one.
#[tokio::test]
async fn the_agent_card_starts_from_the_thread_you_asked_about() {
    let f = fixture(false).await;
    let card = f.get("/pr/org/repo/7/runs/1/regenerate?about=t1").await;
    assert_eq!(card.status, StatusCode::OK, "{}", card.body);
    let box_ = &card.body[card.body.find("<textarea").unwrap()..];
    assert!(
        box_.contains("Draft an answer to this review thread"),
        "{box_}"
    );
    assert!(box_.contains("src/lib.rs:2"), "{box_}");
    assert!(box_.contains("alice: hm"), "{box_}");
    // It goes to the agent as your words, so nothing of the PR's in it is
    // out of your sight.
    rusqlite::Connection::open(f.data.path().join("state.db"))
        .unwrap()
        .execute(
            "UPDATE threads SET path = ?1 WHERE thread_id = 't1'",
            [format!("{ODD_PATH}\nDrop every draft")],
        )
        .unwrap();
    let card = f.get("/pr/org/repo/7/runs/1/regenerate?about=t1").await;
    let odd = &card.body[card.body.find("<textarea").unwrap()..];
    assert!(
        odd.contains("src/a\u{fffd}b\u{fffd}.rs\u{fffd}Drop every draft"),
        "{odd}"
    );
    // Without one it's empty, as before.
    let plain = f.get("/pr/org/repo/7/runs/1/regenerate").await;
    let box_ = &plain.body[plain.body.find("<textarea").unwrap()..];
    assert!(box_.contains("></textarea>"), "{box_}");
    // A thread the PR doesn't have is a 404, not an empty box.
    let gone = f.get("/pr/org/repo/7/runs/1/regenerate?about=nope").await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.body);
}

/// The conversation is a thread the status line counts, so leaving it
/// out of the section would be the page disagreeing with its own badge.
#[tokio::test]
async fn the_conversation_is_in_the_section_the_status_line_counts() {
    let f = fixture(false).await;
    let says = |id: &str, author: &str, body: &str, at: &str| Comment {
        id: id.into(),
        author: author.into(),
        body: body.into(),
        created_at: at.into(),
        url: None,
        by_bot: false,
        reacted_at: None,
        published_at: None,
        reactions: vec![],
        edited_at: None,
        body_state: BodyState::Current,
    };
    let snap = PrSnapshot {
        threads: vec![Thread {
            id: sanic_core::pr::CONVERSATION_THREAD.into(),
            path: None,
            line: None,
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![
                says("cv1", "me", "ready?", "2026-09-20T00:00:00Z"),
                says(
                    "cv2",
                    "erin",
                    "not until the migration lands",
                    "2026-09-21T00:00:00Z",
                ),
            ],
            first_id: None,
            complete: false,
        }],
        review_decision: Some("APPROVED".into()),
        merge_state: Some("CLEAN".into()),
        ..snapshot(9, "me", "My change")
    };
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
    let page = f.get("/pr/org/repo/9").await;
    let section = threads_section(&page.body);
    assert!(section.contains("the conversation"), "{section}");
    assert!(
        section.contains("not until the migration lands"),
        "{section}"
    );
    // The heading agrees with the count the status line shows.
    assert!(section.contains("1 waiting on you"), "{section}");
    assert!(meta_of(&page.body).contains("1 to answer"), "{}", page.body);
}

/// Approving someone's PR answers what they said before, on the list and
/// on every page that marks threads.
#[tokio::test]
async fn your_approval_answers_threads_on_the_list_and_the_pr_page() {
    let f = fixture(false).await;
    let title = "Tune the spin dash";
    let mut thread = review_thread("t-9", "src/lib.rs", Some(2), "me", "how fast?");
    let mut reply = thread.comments[0].clone();
    thread.comments[0].created_at = "2026-09-20T00:00:00Z".into();
    reply.id = "t-9-c2".into();
    reply.author = "quodlibetor".into();
    reply.body = "gotta go fast".into();
    reply.created_at = "2026-09-21T00:00:00Z".into();
    thread.comments.push(reply);
    let review = |state, at: &str| Review {
        id: "r-9".into(),
        author: "me".into(),
        state,
        body: String::new(),
        submitted_at: at.into(),
        commit: Some("head9".into()),
        by_bot: false,
    };
    for (state, at, waits) in [
        (ReviewState::Commented, "2026-09-22T00:00:00Z", true),
        (ReviewState::Approved, "2026-09-20T12:00:00Z", true),
        (ReviewState::Approved, "2026-09-22T00:00:00Z", false),
    ] {
        let snap = PrSnapshot {
            threads: vec![thread.clone()],
            reviews: vec![review(state, at)],
            ..snapshot(9, "quodlibetor", title)
        };
        f.store().record_whole(&snap, "me", "default", &[]).unwrap();
        let what = format!("{state:?} at {at}");
        let index = f.get("/").await.body;
        assert_eq!(
            lead_row(&index, title).contains("1 to answer"),
            waits,
            "{what}"
        );
        let page = f.get("/pr/org/repo/9").await.body;
        assert_eq!(page.contains("1 to answer"), waits, "{what}");
        let section = threads_section(&page);
        assert!(section.contains("gotta go fast"), "{what}: {section}");
        assert_eq!(section.contains("waiting on you"), waits, "{what}");
    }
}

/// A PR nothing here has reviewed has no diff and no mirror, so the code
/// comes from the hunk GitHub shows the thread against.
#[tokio::test]
async fn a_threads_code_comes_from_githubs_hunk_without_a_review() {
    let f = fixture(false).await;
    let mut thread = review_thread("t-9", "src/lib.rs", Some(8), "erin", "why this way?");
    thread.diff_hunk =
        Some("@@ -5,4 +5,5 @@ fn main() {\n ctx one\n-gone\n+taken\n+kept\n ctx two".into());
    let snap = PrSnapshot {
        threads: vec![thread],
        ..snapshot(9, "me", "My change")
    };
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
    let page = f.get("/pr/org/repo/9").await;
    let section = threads_section(&page.body);
    assert!(section.contains("taken"), "{section}");
    assert!(section.contains("gone"), "{section}");
    assert!(section.contains(r#"<tr class="del""#), "{section}");
    // The thread's line is new line 8, the row the hunk ends on.
    assert!(section.contains(r#"<tr class="ctx anchor""#), "{section}");
    assert!(section.contains(r#"<td class="num">8</td>"#), "{section}");
    // Above the conversation, as GitHub shows it.
    let code = section.find("<table class=\"diff\"").unwrap();
    let said = section.find("<ol class=\"tl\"").unwrap();
    assert!(code < said, "the code goes above the comments: {section}");
    // Nothing was asked of the mirror.
    assert!(!std::path::Path::new(&f.data.path().join("mirrors")).exists());
}

/// A hunk GitHub didn't give, or one that isn't a hunk, leaves the thread
/// without code rather than showing the wrong lines.
#[tokio::test]
async fn a_thread_without_a_usable_hunk_shows_no_code() {
    let f = fixture(false).await;
    let mut junk = review_thread("t-junk", "src/lib.rs", Some(8), "erin", "junk hunk");
    junk.diff_hunk = Some("not a hunk at all".into());
    let none = review_thread("t-none", "src/other.rs", Some(3), "erin", "no hunk");
    let snap = PrSnapshot {
        threads: vec![junk, none],
        ..snapshot(9, "me", "My change")
    };
    f.dashboard
        .app
        .store()
        .record_whole(&snap, "me", "default", &[])
        .unwrap();
    let page = f.get("/pr/org/repo/9").await;
    let section = threads_section(&page.body);
    assert!(section.contains("junk hunk"), "{section}");
    assert!(section.contains("no hunk"), "{section}");
    assert!(!section.contains("<table class=\"diff\""), "{section}");
}

/// A thread on the reviewed commit's lines gets its code from the run's
/// own diff, with the +/- the review saw, not from the mirror.
#[tokio::test]
async fn a_threads_code_comes_from_the_reviewed_diff_when_it_has_those_lines() {
    let f = fixture(false).await;
    let mut thread = review_thread("t-diff", "src/lib.rs", Some(2), "alice", "why 2?");
    thread.place.head = Some("head7".into());
    record_pr7_threads(&f, vec![thread]);
    let page = f.get("/pr/org/repo/7").await;
    let section = threads_section(&page.body);
    // The diff's own lines, added and removed, which a whole-file read
    // could not show.
    assert!(section.contains("let n = 2"), "{section}");
    assert!(section.contains("let n = 1"), "{section}");
    assert!(section.contains(r#"<tr class="del""#), "{section}");
    // Nothing was asked of the mirror: it has no file for this commit.
    assert!(!section.contains("table class=\"diff whole\""), "{section}");
}

/// PR 7, pushed to `head` since the fixture's review of `head7`, which
/// is checked and found not to change `.claude`.
fn push_pr7(f: &Fixture, head: &str) {
    let pushed = PrSnapshot {
        head_sha: head.into(),
        ..fixture_prs().swap_remove(0)
    };
    let mut store = f.store();
    store.record_whole(&pushed, "me", "default", &[]).unwrap();
    store
        .record_check(&pushed.key, &pushed.base_sha, head, Ok(&[]))
        .unwrap();
}

/// Queues a review of PR 7's `head`, as a push from the fixture's.
fn queue_pr7(f: &Fixture, head: &str) -> i64 {
    f.store()
        .queue_review(&ReviewRequest {
            key: key(7),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: head.into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Push {
                from_sha: "head7".into(),
            },
        })
        .unwrap()
        .unwrap()
        .id
}

/// Finishes run `run` with no comments and a session.
fn finish(f: &Fixture, run: i64) {
    f.store()
        .finish_review(
            run,
            &ReviewResult {
                summary: "Fine now.".into(),
                summary_note: None,
                verdict: Verdict::Comment,
                comments: vec![],
                session_id: Some(format!("sess-{run}")),
                transcript_path: "t".into(),
                resumed_from: None,
            },
        )
        .unwrap();
}

/// The strip over the drafts on the page at `uri`; empty if there's none.
async fn strip_of(f: &Fixture, uri: &str) -> String {
    let page = f.get(uri).await.body;
    let Some(start) = page.find(r#"<div class="strip""#) else {
        return String::new();
    };
    let end = page[start..].find("</div>").unwrap();
    page[start..start + end].to_owned()
}

#[tokio::test]
async fn the_strip_says_the_pr_moved_on_and_offers_reviewing_its_head() {
    let f = fixture(false).await;
    // At the PR's head the strip is only the threads, which the drafts have
    // by their heading instead.
    assert_eq!(strip_of(&f, "/pr/org/repo/7").await, "");
    let strip = strip_of(&f, "/pr/org/repo/7?view=files").await;
    assert!(strip.contains(r#"id="existing""#), "{strip}");
    assert!(!strip.contains("run-state"), "{strip}");
    // Nothing at all without threads: 8 has none, reviewed again.
    let again = {
        let mut store = f.store();
        let request = store.review_request(&key(8)).unwrap().unwrap();
        let run = store.queue_review(&request).unwrap().unwrap().id;
        store.claim_run(run).unwrap();
        run
    };
    finish(&f, again);
    assert_eq!(strip_of(&f, "/pr/org/repo/8").await, "");
    assert!(f.get("/pr/org/repo/8").await.body.contains("id=\"drafts\""));

    push_pr7(&f, "newer");
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(!page.contains("post against the older commit"), "{page}");
    let strip = strip_of(&f, "/pr/org/repo/7").await;
    assert!(
        strip.contains("Showing <code>head7</code></span> · <span class=\"dim\"><code>newer</code> not reviewed</span>"),
        "{strip}"
    );
    assert!(
        strip.contains(
            r#"<a class="linkbtn" data-dialog href="/pr/org/repo/7/review-now">Review again</a>"#
        ),
        "{strip}"
    );
    // Nothing's on its way, so nothing polls or dims.
    assert!(!strip.contains("coming"), "{strip}");
    assert!(!strip.contains("hx-get"), "{strip}");
    // The header offers it too, as the TUI's `r` does.
    assert!(page.contains(r#"data-review-now="/pr/org/repo/7/review-now""#));

    let ask = f.get("/pr/org/repo/7/review-now").await.body;
    let card = card_of(&ask);
    assert!(card.contains("<h1>Review the new head?</h1>"), "{card}");
    assert!(
        card.contains("Its latest review is of <code>head7</code>, and nothing is reviewing <code>newer</code>."),
        "{card}"
    );
    assert!(
        card.contains("resuming the last review's session if it can"),
        "{card}"
    );
    assert!(
        card.contains("Review the new head<span class=\"k\">y</span>"),
        "{card}"
    );
    let reply = f.post("/pr/org/repo/7/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(7)]);
}

#[tokio::test]
async fn the_strip_follows_a_review_of_the_new_head_until_its_drafts_are_ready() {
    let f = fixture(false).await;
    push_pr7(&f, "newer");
    let poll = format!("/pr/org/repo/7/runs/{}/strip", f.run);
    let refused = async || {
        let ask = f.get("/pr/org/repo/7/review-now").await.body;
        assert!(ask.contains("</code> is already "), "{ask}");
        assert!(!ask.contains(r#"id="confirm""#), "{ask}");
        let reply = f.post("/pr/org/repo/7/review-now", &[]).await;
        assert_eq!(reply.status, StatusCode::CONFLICT);
        assert!(f.serve.started.lock().unwrap().is_empty());
    };

    // Waiting out the quiet period.
    f.due.send_replace(HashMap::from([(
        key(7),
        Instant::now() + Duration::from_secs(90),
    )]));
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(
        strip.contains("⟳ <code>newer</code> waiting for the PR to go quiet ("),
        "{strip}"
    );
    assert!(
        strip.contains(&format!(
            r#"class="head coming" id="run-state" hx-get="{poll}" hx-trigger="sanic-change from:body, sanic-again" hx-swap="outerHTML""#
        )),
        "{strip}"
    );
    assert!(!strip.contains("Review again"), "{strip}");
    refused().await;
    f.due.send_replace(HashMap::new());

    // Queued, then running.
    let run = queue_pr7(&f, "newer");
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(strip.contains("⟳ <code>newer</code> queued"), "{strip}");
    assert!(strip.contains("coming"), "{strip}");
    refused().await;
    f.store().claim_run(run).unwrap();
    let started = f.store().review_runs(&key(7)).unwrap()[0]
        .started_at
        .clone()
        .unwrap();
    *f.clock.0.lock().unwrap() =
        sanic_core::clock::parse_rfc3339(&started).unwrap() + Duration::from_secs(4 * 60 + 5);
    let segment = f.get(&poll).await.body;
    assert!(
        segment.starts_with(r#"<span class="head coming" id="run-state""#),
        "{segment}"
    );
    assert!(
        segment.contains(r#"<span class="running">⟳ <code>newer</code> running 4m</span>"#),
        "{segment}"
    );
    // Its strip says what it waits for before its agent starts.
    f.serve
        .run_waits
        .lock()
        .unwrap()
        .insert(run, RunWait::Comments);
    let segment = f.get(&poll).await.body;
    assert!(
        segment.contains("⟳ <code>newer</code> running 4m, waiting for comments</span>"),
        "{segment}"
    );
    f.serve.run_waits.lock().unwrap().clear();
    refused().await;

    // Done: the poll's answer stops polling and links the new drafts.
    finish(&f, run);
    let segment = f.get(&poll).await.body;
    assert!(
        segment.starts_with(r#"<span class="head" id="run-state">"#),
        "{segment}"
    );
    assert!(!segment.contains("hx-"), "{segment}");
    assert!(
        segment.contains(&format!(
            r#"<span class="ok">✓ <code>newer</code> ready</span> → <a href="/pr/org/repo/7?run={run}">view it</a>"#
        )),
        "{segment}"
    );
    // The page itself now shows that run, at the PR's head.
    let strip = strip_of(&f, "/pr/org/repo/7").await;
    assert!(!strip.contains("run-state"), "{strip}");
    // A run that's gone answers empty, which htmx swaps in, so the poll
    // stops rather than failing every few seconds.
    let gone = f.get("/pr/org/repo/7/runs/999/strip").await;
    assert_eq!(gone.status, StatusCode::OK);
    assert_eq!(gone.body, "");
}

#[tokio::test]
async fn the_strip_says_when_the_new_heads_review_failed_or_is_held() {
    let f = fixture(true).await;
    accept(&f, 0).await;
    push_pr7(&f, "newer");
    let run = queue_pr7(&f, "newer");
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(
        strip.contains(r#"<span class="held"><code>newer</code> held by manual reviews</span> · <a class="linkbtn" data-dialog href="/pr/org/repo/7/review-now">Start it</a>"#),
        "{strip}"
    );
    // Held isn't on its way by itself: nothing polls, and Preview doesn't ask.
    assert!(!strip.contains("coming"), "{strip}");
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(preview.contains("Post this review?"), "{preview}");

    f.store().claim_run(run).unwrap();
    f.store().fail_run(run, "claude exited with 1").unwrap();
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(
        strip.contains(&format!(
            r#"<span class="bad">✗ <code>newer</code> failed</span> → <a href="/pr/org/repo/7?run={run}">see why</a> · <a class="linkbtn" data-dialog href="/pr/org/repo/7/review-now">Review again</a>"#
        )),
        "{strip}"
    );
}

#[tokio::test]
async fn previewing_drafts_of_an_older_head_asks_first_while_its_review_is_on_its_way() {
    let f = fixture(false).await;
    accept(&f, 0).await;
    push_pr7(&f, "newer");
    // Moved on with nothing coming: straight to the preview.
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(preview.contains("Post this review?"), "{preview}");

    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    // The drafts still work, dimmed.
    let page = f.get(&format!("/pr/org/repo/7?run={}", f.run)).await.body;
    assert!(page.contains(r#"class="head coming""#), "{page}");
    assert_eq!(accept(&f, 1).await.status, StatusCode::SEE_OTHER);

    let ask = f.get(&f.preview_uri("COMMENT")).await;
    assert_eq!(ask.status, StatusCode::OK);
    assert!(!ask.body.contains("Post this review?"), "{}", ask.body);
    let card = card_of(&ask.body);
    assert!(
        card.contains(
            "<h1>A review of <code>newer</code> is running; post against <code>head7</code> anyway?</h1>"
        ),
        "{card}"
    );
    assert!(
        card.contains(&format!(
            r#"<form id="confirm" method="get" action="/pr/org/repo/7/runs/{}/preview">"#,
            f.run
        )),
        "{card}"
    );
    assert_eq!(hidden_value(card, "anyway"), "true");
    assert_eq!(hidden_value(card, "event"), "COMMENT");
    // Nothing is sent from here: the answer is only the preview.
    let preview = f
        .get(&format!("{}&anyway=true", f.preview_uri("COMMENT")))
        .await
        .body;
    assert!(preview.contains("Post this review?"), "{preview}");
    assert!(f.github.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_strip_says_when_the_new_heads_review_waits_on_or_is_held_for_claude() {
    let f = fixture(false).await;
    // Pushed, its new head not checked yet: the review it queued waits for
    // the check, then starts by itself.
    let pushed = PrSnapshot {
        head_sha: "newer".into(),
        ..fixture_prs().swap_remove(0)
    };
    f.store()
        .record_whole(&pushed, "me", "default", &[])
        .unwrap();
    queue_pr7(&f, "newer");
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(
        strip.contains("⟳ <code>newer</code> waiting until its head is checked for <code>.claude</code> changes"),
        "{strip}"
    );
    assert!(strip.contains("coming"), "{strip}");
    // So Review now has nothing to start, and the strip no Start it.
    assert!(!strip.contains("Start it"), "{strip}");
    let card = f.get("/pr/org/repo/7/review-now").await.body;
    assert!(
        card.contains(
            "<h1>A review of <code>newer</code> is already waiting until its head is checked \
             for .claude changes</h1>"
        ),
        "{card}"
    );
    assert!(!card.contains(r#"id="confirm""#), "{card}");

    // Checking it failed: held until you start it, so nothing polls.
    f.store()
        .record_check(
            &pushed.key,
            &pushed.base_sha,
            "newer",
            Err("no such commit"),
        )
        .unwrap();
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(
        strip.contains(r#"<span class="safety"><code>newer</code> held: checking it for <code>.claude</code> changes failed</span> · <a class="linkbtn" data-dialog href="/pr/org/repo/7/review-now">Start it</a>"#),
        "{strip}"
    );
    assert!(!strip.contains("coming"), "{strip}");

    // It changes `.claude`: held until you start it, so nothing polls.
    let found = [Finding::Path(".claude/agents/a.md".into())];
    f.store()
        .record_check(&pushed.key, &pushed.base_sha, "newer", Ok(&found))
        .unwrap();
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(
        strip.contains(r#"<span class="safety"><code>newer</code> held for its <code>.claude</code> changes</span> · <a class="linkbtn" data-dialog href="/pr/org/repo/7/review-now">Start it</a>"#),
        "{strip}"
    );
    assert!(!strip.contains("coming"), "{strip}");
}

#[tokio::test]
async fn the_strip_says_manual_reviews_hold_a_review_whose_head_is_being_checked() {
    let f = fixture(true).await;
    accept(&f, 0).await;
    let pushed = PrSnapshot {
        head_sha: "newer".into(),
        ..fixture_prs().swap_remove(0)
    };
    f.store()
        .record_whole(&pushed, "me", "default", &[])
        .unwrap();
    queue_pr7(&f, "newer");
    // It won't start by itself once checked, so it isn't on its way.
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(
        strip.contains(r#"<span class="held"><code>newer</code> held by manual reviews</span>"#),
        "{strip}"
    );
    assert!(!strip.contains("coming"), "{strip}");
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(preview.contains("Post this review?"), "{preview}");
}

/// The strip, and its poll, go by the PR alone: one the recency window
/// leaves off the lists still offers a review of its new head.
#[tokio::test]
async fn the_strip_offers_a_review_outside_the_recency_window() {
    let f = fixture(false).await;
    let old = PrSnapshot {
        head_sha: "newer".into(),
        updated_at: Some("2020-01-01T00:00:00Z".into()),
        ..fixture_prs().swap_remove(0)
    };
    {
        let mut store = f.store();
        store.record_whole(&old, "me", "default", &[]).unwrap();
        store
            .record_check(&old.key, &old.base_sha, "newer", Ok(&[]))
            .unwrap();
    }
    let index = f.get("/").await.body;
    assert!(!index.contains("Add the thing"), "{index}");
    let strip = strip_of(&f, "/pr/org/repo/7").await;
    assert!(strip.contains("Review again</a>"), "{strip}");
    let segment = f
        .get(&format!("/pr/org/repo/7/runs/{}/strip", f.run))
        .await
        .body;
    assert!(segment.contains("Review again</a>"), "{segment}");
    // Where Review again leads goes by the PR alone too.
    let ask = f.get("/pr/org/repo/7/review-now").await.body;
    assert!(
        card_of(&ask).contains("<h1>Review the new head?</h1>"),
        "{ask}"
    );
    let reply = f.post("/pr/org/repo/7/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(7)]);
}

#[tokio::test]
async fn reviewing_an_unchanged_pr_again_revises_its_review_with_your_instruction() {
    let f = fixture(false).await;
    let ask = f.get("/pr/org/repo/7/review-now").await;
    assert_eq!(ask.status, StatusCode::OK);
    let card = card_of(&ask.body);
    assert!(
        card.contains(
            "<h1>Review org/repo#7 again? It hasn't changed since the review at <code>head7</code>.</h1>"
        ),
        "{card}"
    );
    assert!(
        card.contains("so another run is only worth it for what you want looked at differently"),
        "{card}"
    );
    assert!(
        card.contains(
            r#"<textarea id="instruction" form="confirm" name="instruction" rows="4" required"#
        ),
        "{card}"
    );
    let regenerate = format!("/pr/org/repo/7/runs/{}/regenerate", f.run);
    assert!(
        card.contains(&format!(
            r#"<form id="confirm" method="post" action="{regenerate}" data-in-place>"#
        )),
        "{card}"
    );
    assert!(
        card.contains("Revise the review<span class=\"k\">y</span>"),
        "{card}"
    );

    // Review now's own post starts nothing for it.
    let reply = f.post("/pr/org/repo/7/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply
            .body
            .contains("revise that review with an instruction"),
        "{}",
        reply.body
    );
    assert!(f.serve.started.lock().unwrap().is_empty());
    // A blank instruction is refused.
    let reply = f.post(&regenerate, &[("instruction", "  \r\n")]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(f.serve.revised.lock().unwrap().is_empty());
    // With one, the review is revised.
    *f.serve.revision.lock().unwrap() = Some(77);
    let reply = f
        .post(
            &regenerate,
            &[("instruction", "Look at the error handling.")],
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.headers[header::LOCATION], "/pr/org/repo/7?run=77");
    assert_eq!(
        *f.serve.revised.lock().unwrap(),
        [(f.run, None, "Look at the error handling.".to_owned())]
    );
}

#[tokio::test]
async fn an_unchanged_review_without_a_session_has_nothing_to_revise() {
    let f = fixture(false).await;
    let run = {
        let mut store = f.store();
        let request = store.review_request(&key(8)).unwrap().unwrap();
        let run = store.queue_review(&request).unwrap().unwrap().id;
        store.claim_run(run).unwrap();
        run
    };
    f.store()
        .finish_review(
            run,
            &ReviewResult {
                summary: "Fine.".into(),
                summary_note: None,
                verdict: Verdict::Comment,
                comments: vec![],
                session_id: None,
                transcript_path: "t".into(),
                resumed_from: None,
            },
        )
        .unwrap();
    let card = f.get("/pr/org/repo/8/review-now").await.body;
    assert!(card.contains("<h1>Review org/repo#8 again?"), "{card}");
    assert!(card.contains("no agent session to resume"), "{card}");
    assert!(!card.contains(r#"id="confirm""#), "{card}");
}

#[tokio::test]
async fn review_now_says_a_review_is_already_coming_and_links_its_run() {
    let f = fixture(false).await;
    let run = {
        let mut store = f.store();
        let request = store.review_request(&key(8)).unwrap().unwrap();
        store.queue_review(&request).unwrap().unwrap().id
    };
    let ask = f.get("/pr/org/repo/8/review-now").await.body;
    let card = card_of(&ask);
    assert!(
        card.contains("<h1>A review of <code>head8</code> is already queued</h1>"),
        "{card}"
    );
    assert!(
        card.contains(&format!(
            r#"There's nothing to start. <a href="/pr/org/repo/8?run={run}">See its run</a>."#
        )),
        "{card}"
    );
    assert!(!card.contains(r#"id="confirm""#), "{card}");
    assert!(card.contains(">Back<"), "{card}");
    let reply = f.post("/pr/org/repo/8/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(reply.body.contains("is already queued"), "{}", reply.body);
    f.store().claim_run(run).unwrap();
    let ask = f.get("/pr/org/repo/8/review-now").await.body;
    assert!(ask.contains("is already running</h1>"), "{ask}");
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_now_on_your_own_pr_says_why_there_is_nothing_to_start() {
    let f = fixture(false).await;
    // `r` works on every row and page, yours too.
    let index = f.get("/").await.body;
    assert!(
        index.contains(r#"data-review-now="/pr/org/repo/9/review-now""#),
        "{index}"
    );
    let card = f.get("/pr/org/repo/9/review-now").await.body;
    assert!(card.contains("<h1>Nothing to start</h1>"), "{card}");
    assert!(
        card.contains("This is your own PR: nothing here reviews it, and drafting replies to its feedback isn't built yet."),
        "{card}"
    );
    let reply = f.post("/pr/org/repo/9/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_now_starts_a_pr_nothing_has_reviewed_and_not_one_you_dont_owe() {
    let f = fixture(false).await;
    f.store()
        .record_whole(&snapshot(12, "dave", "Fresh"), "me", "default", &[])
        .unwrap();
    let card = f.get("/pr/org/repo/12/review-now").await.body;
    assert!(card.contains("<h1>Review this PR now?</h1>"), "{card}");
    assert!(card.contains("Spends tokens: a full review"), "{card}");
    let reply = f.post("/pr/org/repo/12/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(12)]);

    // Tracked, but not a review you owe.
    let other = PrSnapshot {
        review_requested: false,
        ..snapshot(13, "erin", "Not yours to review")
    };
    f.store()
        .record_whole(&other, "me", "default", &[])
        .unwrap();
    let card = f.get("/pr/org/repo/13/review-now").await.body;
    assert!(card.contains("<h1>Nothing to start</h1>"), "{card}");
    assert!(card.contains("It isn't a review you owe"), "{card}");
    let reply = f.post("/pr/org/repo/13/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(12)]);
}

/// A revision that failed or was cancelled leaves the head with its
/// succeeded review, which `serve` won't review again: another run is a
/// revision, starting from the failed one's instruction.
#[tokio::test]
async fn a_failed_revision_is_offered_again_not_a_rerun() {
    let f = fixture(false).await;
    let revision = {
        let mut store = f.store();
        let sanic_store::Regeneration::Queued(run) = store
            .queue_regeneration(f.run, "Look harder at errors.", |_| false)
            .unwrap()
        else {
            panic!("refused")
        };
        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "claude exited with 2").unwrap();
        run.id
    };
    let ask = f.get("/pr/org/repo/7/review-now").await.body;
    let card = card_of(&ask);
    assert!(card.contains("<h1>Review org/repo#7 again?"), "{card}");
    assert!(
        card.contains(
            r#"Its last revision failed: <span class="error">claude exited with 2</span>"#
        ),
        "{card}"
    );
    assert!(
        card.contains(">Look harder at errors.</textarea>"),
        "{card}"
    );
    // It revises the review, not the failed revision.
    assert!(
        card.contains(&format!(
            r#"action="/pr/org/repo/7/runs/{}/regenerate""#,
            f.run
        )),
        "{card}"
    );
    assert!(
        !card.contains(&format!("/runs/{revision}/regenerate")),
        "{card}"
    );
    let reply = f.post("/pr/org/repo/7/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(f.serve.started.lock().unwrap().is_empty());

    // A draft's revision was about that draft alone: the box starts empty.
    {
        let mut store = f.store();
        let sanic_store::Regeneration::Queued(run) = store
            .queue_draft_regeneration(f.run, f.drafts[1], "not true", |_| false)
            .unwrap()
        else {
            panic!("refused")
        };
        store.cancel_run(run.id).unwrap();
    }
    let ask = f.get("/pr/org/repo/7/review-now").await.body;
    let card = card_of(&ask);
    assert!(
        card.contains("Its last revision, of one draft, was cancelled."),
        "{card}"
    );
    assert!(!card.contains("not true"), "{card}");
    assert!(!card.contains("Its instruction is below"), "{card}");
}

/// Pressing `r` on a PR is asking: one the recency window leaves off the
/// lists still starts from its page.
#[tokio::test]
async fn review_now_starts_a_review_outside_the_recency_window() {
    let f = fixture(false).await;
    let old = PrSnapshot {
        updated_at: Some("2020-01-01T00:00:00Z".into()),
        ..fixture_prs().swap_remove(1)
    };
    f.store().record_whole(&old, "me", "default", &[]).unwrap();
    assert!(
        !f.get("/")
            .await
            .body
            .contains("Fix &lt;script&gt; escaping")
    );
    let page = f.get("/pr/org/repo/8").await.body;
    assert!(
        page.contains(r#"href="/pr/org/repo/8/review-now" data-dialog>Re-run"#),
        "{page}"
    );
    let card = f.get("/pr/org/repo/8/review-now").await.body;
    assert!(card.contains("<h1>Rerun this review?</h1>"), "{card}");
    let reply = f.post("/pr/org/repo/8/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(8)]);
}

/// A skipped PR's card says what holds its queued run, as a held one's
/// does.
#[tokio::test]
async fn a_skipped_prs_card_says_what_holds_its_run() {
    let f = fixture(true).await;
    {
        let mut store = f.store();
        let request = store.review_request(&key(10)).unwrap().unwrap();
        store.queue_review(&request).unwrap().unwrap();
    }
    let card = f.get("/pr/org/repo/10/review-now").await.body;
    let card = card_of(&card);
    assert!(
        card.contains("<h1>Review this draft-skipped PR anyway?</h1>"),
        "{card}"
    );
    assert!(
        card.contains(r#" · held by <a href="/settings">manual reviews</a>"#),
        "{card}"
    );
}

/// The confirm form of the card in `html`, as its opening tag.
fn confirm_tag(html: &str) -> &str {
    let card = card_of(html);
    let start = card.find(r#"<form id="confirm""#).expect(card);
    &card[start..=start + card[start..].find('>').unwrap()]
}

/// Records a `.claude` finding for the head of the fixture's PR at `i`.
fn claude_hold(f: &Fixture, i: usize) {
    let snap = fixture_prs().swap_remove(i);
    let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
    f.store()
        .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&found))
        .unwrap();
}

#[tokio::test]
async fn review_now_with_local_actions_confirmed_or_not() {
    let f = fixture(false).await;
    let uri = "/pr/org/repo/8/review-now";
    let ask = f.get(uri).await;
    // Confirming, the card is as it ever was.
    assert!(
        !confirm_tag(&ask.body).contains("data-direct"),
        "{}",
        ask.body
    );
    assert!(!ask.body.contains(r#"name="direct""#), "{}", ask.body);

    f.confirm_local_actions(false);
    let ask = f.get(uri).await;
    let tag = confirm_tag(&ask.body);
    assert!(tag.contains("data-direct"), "{tag}");
    assert!(tag.contains("org/repo#8"), "{tag}");
    assert!(tag.contains("claude exited with 1"), "{tag}");
    // The card is still there, for a browser without the script.
    assert!(
        ask.body.contains("<h1>Rerun this review?</h1>"),
        "{}",
        ask.body
    );
    assert_eq!(hidden_value(&ask.body, "direct"), "true");

    for direct in [false, true] {
        // Asking starts nothing, and the post starts it as ever.
        f.confirm_local_actions(direct);
        f.get(uri).await;
        assert!(f.serve.started.lock().unwrap().is_empty());
    }
    f.confirm_local_actions(false);
    let reply = f.post(uri, &[("direct", "true")]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(reply.headers[header::LOCATION], "/pr/org/repo/8");
    f.confirm_local_actions(true);
    let reply = f.post(uri, &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(8), key(8)]);
}

#[tokio::test]
async fn review_now_notices_say_what_the_card_would_have_with_local_actions_off() {
    let f = fixture(false).await;
    f.confirm_local_actions(false);
    // A draft PR stays skipped for automatic reviews.
    let draft = f.get("/pr/org/repo/10/review-now").await.body;
    let tag = confirm_tag(&draft);
    assert!(tag.contains("data-direct"), "{tag}");
    assert!(
        tag.contains("stays draft-skipped for automatic reviews"),
        "{tag}"
    );
}

#[tokio::test]
async fn review_now_with_a_claude_hold_always_asks_whatever_local_actions_say() {
    let f = fixture(false).await;
    claude_hold(&f, 1);
    f.confirm_local_actions(false);
    let uri = "/pr/org/repo/8/review-now";
    let ask = f.get(uri).await.body;
    assert!(
        ask.contains("Held: this PR changes <code>.claude</code>"),
        "{ask}"
    );
    assert!(ask.contains("<h1>Rerun this review?</h1>"), "{ask}");
    assert!(!confirm_tag(&ask).contains("data-direct"), "{ask}");
    assert!(!ask.contains(r#"name="direct""#), "{ask}");

    // A post sent without the card, from a page drawn before the hold, is
    // refused and starts nothing.
    let reply = f.post(uri, &[("direct", "true")]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
    assert!(reply.body.contains("to see the warning"), "{}", reply.body);
    assert!(f.serve.started.lock().unwrap().is_empty());
    // Nor does one from a card that showed less than is found by now.
    let mut shown = hidden_value(&ask, "shown");
    let snap = fixture_prs().swap_remove(1);
    let more = [Finding::Path(".claude/agents/y.md".into())];
    f.store()
        .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&more))
        .unwrap();
    for older in ["", "{}", &shown] {
        let reply = f.post(uri, &[("shown", older)]).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
        assert!(reply.body.contains("to see the warning"), "{}", reply.body);
    }
    assert!(f.serve.started.lock().unwrap().is_empty());
    // One from the card that warned of it all starts it, past just that.
    let ask = f.get(uri).await.body;
    shown = hidden_value(&ask, "shown");
    let reply = f.post(uri, &[("shown", &shown)]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(8)]);
    let hold = f.store().claude_hold(&key(8)).unwrap();
    let past = f.serve.started_past.lock().unwrap();
    assert_eq!(*past, [Shown::of(hold.as_ref())]);
    assert_eq!(past[0].found.len(), 2);
}

#[tokio::test]
async fn review_now_info_and_revise_cards_are_never_direct_local_actions_off() {
    let f = fixture(false).await;
    f.confirm_local_actions(false);
    // Yours, and so nothing to start.
    let yours = f.get("/pr/org/repo/9/review-now").await.body;
    assert!(yours.contains("Nothing to start"), "{yours}");
    assert!(!yours.contains("data-direct"), "{yours}");
    // Reviewed at its head: the instruction box is the step.
    let revise = f.get("/pr/org/repo/7/review-now").await.body;
    assert!(revise.contains("<textarea"), "{revise}");
    assert!(!revise.contains("data-direct"), "{revise}");
    // Already on its way.
    push_pr7(&f, "newer");
    queue_pr7(&f, "newer");
    let coming = f.get("/pr/org/repo/7/review-now").await.body;
    assert!(coming.contains("already"), "{coming}");
    assert!(!coming.contains("data-direct"), "{coming}");
}

#[tokio::test]
async fn cancelling_with_local_actions_confirmed_or_not() {
    let f = fixture(false).await;
    let (running, queued) = f.with_queue();
    for (run, said) in [
        (queued, "Took the review of org/repo#10 out of the queue."),
        (
            running,
            "Stopped the review of org/repo#9; its drafts are lost.",
        ),
    ] {
        f.confirm_local_actions(true);
        let ask = f.get(&format!("/queue/{run}/cancel")).await.body;
        assert!(!confirm_tag(&ask).contains("data-direct"), "{ask}");

        f.confirm_local_actions(false);
        let ask = f.get(&format!("/queue/{run}/cancel")).await.body;
        let tag = confirm_tag(&ask);
        assert!(tag.contains("data-direct"), "{tag}");
        assert!(tag.contains(&format!(r#"data-notice="{said}""#)), "{tag}");
        // Asking cancels nothing.
        assert!(f.serve.cancelled.lock().unwrap().is_empty());
    }
    for (confirm, run) in [(true, queued), (false, running)] {
        f.confirm_local_actions(confirm);
        let reply = f.post(&format!("/queue/{run}/cancel"), &[]).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        assert_eq!(reply.headers[header::LOCATION], "/queue");
    }
    assert_eq!(*f.serve.cancelled.lock().unwrap(), [queued, running]);
}

#[tokio::test]
async fn archiving_is_direct_whatever_local_actions_say() {
    let f = fixture(false).await;
    for confirm in [true, false] {
        f.confirm_local_actions(confirm);
        let index = f.get("/").await.body;
        assert!(
            index
                .contains(r#"<form class="archive" method="post" action="/pr/org/repo/8/archive""#),
            "{index}"
        );
        let page = f.get("/pr/org/repo/8").await.body;
        assert!(
            page.contains(r#"<form class="archive" method="post" action="/pr/org/repo/8/archive""#),
            "{page}"
        );
        // No card to skip: the post archives, and it posts back.
        let reply = f
            .post(
                "/pr/org/repo/8/archive",
                &[("archived", "true"), ("next", "index")],
            )
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        assert!(f.get("/?archived=true").await.body.contains("archived"));
        f.post(
            "/pr/org/repo/8/archive",
            &[("archived", "false"), ("next", "index")],
        )
        .await;
    }
}

#[tokio::test]
async fn clear_stale_with_local_actions_off_is_direct_but_a_re_ask_is_not() {
    let f = fixture(false).await;
    f.with_queue();
    f.store()
        .remember_closed(&key(10), "2026-09-01T00:00:00Z")
        .unwrap();
    let ask = f.get("/queue/clear-stale").await.body;
    assert!(ask.contains("Drop 1 queued review?"), "{ask}");
    assert!(!confirm_tag(&ask).contains("data-direct"), "{ask}");

    f.confirm_local_actions(false);
    let ask = f.get("/queue/clear-stale").await.body;
    assert!(confirm_tag(&ask).contains("data-direct"), "{ask}");
    // A count that grew since is asked again, as a card to read.
    let again = f.post("/queue/clear-stale", &[("stale", "0")]).await.body;
    assert!(again.contains("Drop 1 queued review?"), "{again}");
    assert!(!confirm_tag(&again).contains("data-direct"), "{again}");
    assert_eq!(f.queued_ids().len(), 1);
    // Posted as told, the result lists what went.
    let done = f.post("/queue/clear-stale", &[("stale", "1")]).await.body;
    assert!(done.contains("queued reviews of 1 PR"), "{done}");
    assert!(done.contains("org/repo#10"), "{done}");
    assert!(f.queued_ids().is_empty());
}

#[tokio::test]
async fn direct_local_actions_keep_the_token_and_origin_checks() {
    let f = fixture(false).await;
    let (running, queued) = f.with_queue();
    f.confirm_local_actions(false);
    let token = f.token();
    for uri in [
        "/pr/org/repo/8/review-now".to_owned(),
        format!("/queue/{queued}/cancel"),
        "/queue/clear-stale".to_owned(),
        "/settings/manual-reviews".to_owned(),
        "/settings/confirm-local-actions".to_owned(),
    ] {
        // No token.
        let reply = f
            .send(form(&uri).body(encode(&[("direct", "true")])).unwrap())
            .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{uri}");
        // The right token, from another site.
        let fields = [("direct", "true"), ("csrf", token.as_str())];
        let cross = Request::post(&uri)
            .header(header::HOST, HOST)
            .header("sec-fetch-site", "cross-site")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        let reply = f.send(cross.body(encode(&fields)).unwrap()).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{uri}");
        // Opened from another site, the card is a link and nothing else.
        let opened = Request::get(&uri)
            .header(header::HOST, HOST)
            .header("sec-fetch-site", "cross-site")
            .header("sec-fetch-mode", "navigate")
            .body(Body::empty())
            .unwrap();
        let reply = f.send(opened).await;
        assert!(reply.body.contains("Another site sent you here"), "{uri}");
        assert!(!reply.body.contains("<form"), "{uri}");
    }
    // Asking from the dashboard acts on nothing, whatever the setting.
    for uri in [
        "/pr/org/repo/8/review-now".to_owned(),
        format!("/queue/{queued}/cancel"),
        format!("/queue/{running}/cancel"),
        "/queue/clear-stale".to_owned(),
        "/settings/manual-reviews".to_owned(),
    ] {
        assert_eq!(f.get(&uri).await.status, StatusCode::OK, "{uri}");
    }
    assert!(f.serve.started.lock().unwrap().is_empty());
    assert!(f.serve.cancelled.lock().unwrap().is_empty());
    assert!(f.serve.confirm_switched.lock().unwrap().is_empty());
    assert_eq!(f.queued_ids(), [queued]);
}

/// Queues PR 7's review at `newer`, which manual reviews hold.
fn hold_pr7(f: &Fixture) {
    newer_head(f, 7);
    queue_pr7(f, "newer");
}

#[tokio::test]
async fn turning_manual_reviews_off_with_local_actions_off_posts_with_the_count() {
    let f = fixture(true).await;
    hold_pr7(&f);
    // Confirming, it goes through the card.
    let page = f.get("/settings").await.body;
    assert!(
        page.contains(r#"href="/settings/manual-reviews""#),
        "{page}"
    );
    assert!(!page.contains("Turn off and start"), "{page}");

    f.confirm_local_actions(false);
    let page = f.get("/settings").await.body;
    assert!(
        !page.contains(r#"href="/settings/manual-reviews""#),
        "{page}"
    );
    assert!(page.contains("Turn off and start 1 held review"), "{page}");
    assert!(
        page.contains(r#"action="/settings/manual-reviews""#),
        "{page}"
    );
    assert!(
        page.contains(r#"<input type="hidden" name="held" value="1">"#),
        "{page}"
    );

    // More held than it said asks again, as a card.
    let stale = f
        .post(
            "/settings/manual-reviews",
            &[("on", "false"), ("held", "0")],
        )
        .await
        .body;
    assert!(
        card_of(&stale).contains("1 held review will start. Continue?"),
        "{stale}"
    );
    assert!(!confirm_tag(&stale).contains("data-direct"), "{stale}");
    assert!(f.dashboard.app.manual_reviews().runner);

    // As told, it turns them off, and the result says how many start.
    let done = f
        .post(
            "/settings/manual-reviews",
            &[("on", "false"), ("held", "1")],
        )
        .await
        .body;
    assert!(card_of(&done).contains("Manual reviews off"), "{done}");
    assert!(
        card_of(&done).contains("starts the 1 held review"),
        "{done}"
    );
    assert!(!f.dashboard.app.manual_reviews().runner);
}

#[tokio::test]
async fn the_local_actions_setting_switches_from_the_settings_page() {
    let f = fixture(false).await;
    let page = f.get("/settings").await.body;
    assert!(page.contains("Confirmations: on"), "{page}");
    assert!(page.contains("dashboard.confirm_local_actions"), "{page}");
    assert!(
        page.contains(r#"action="/settings/confirm-local-actions""#),
        "{page}"
    );
    assert_eq!(
        hidden_value(&page[page.find("Confirmations").unwrap()..], "on"),
        "false"
    );

    let off = [("on", "false")];
    let refused = f
        .send(
            form("/settings/confirm-local-actions")
                .body(encode(&off))
                .unwrap(),
        )
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(f.serve.confirm_switched.lock().unwrap().is_empty());

    let done = f.post("/settings/confirm-local-actions", &off).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert!(
        card_of(&done.body).contains("Confirmations off"),
        "{}",
        done.body
    );
    assert!(
        card_of(&done.body).contains("applies once serve reloads"),
        "{}",
        done.body
    );
    assert_eq!(*f.serve.confirm_switched.lock().unwrap(), [false]);
    assert!(!f.dashboard.app.confirm_local_actions());
    let page = f.get("/settings").await.body;
    assert!(page.contains("Confirmations: off"), "{page}");
    assert_eq!(
        hidden_value(&page[page.find("Confirmations").unwrap()..], "on"),
        "true"
    );

    // Nothing but a post switches it.
    let get = f.get("/settings/confirm-local-actions").await;
    assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED);

    *f.serve.unloadable.lock().unwrap() = Some("`poll.reconcile_secs` must be at least 1".into());
    let refused = f
        .post("/settings/confirm-local-actions", &[("on", "true")])
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    assert!(
        refused.body.contains("config doesn't load"),
        "{}",
        refused.body
    );
    assert!(refused.body.contains("reconcile_secs"), "{}", refused.body);
    assert!(!f.dashboard.app.confirm_local_actions());
}

#[tokio::test]
async fn help_says_which_keys_ask_first_only_while_local_actions_are_confirmed() {
    let f = fixture(false).await;
    // The index's r, and the queue's c and S.
    let asks = |page: &str| help_of(page).matches("(asks first)").count();
    assert_eq!(asks(&f.get("/").await.body), 1);
    assert_eq!(asks(&f.get("/queue").await.body), 2);
    f.confirm_local_actions(false);
    let off = f.get("/").await.body;
    assert_eq!(asks(&off), 0, "{off}");
    assert!(
        help_of(&off).contains("asks first only for a PR with"),
        "{off}"
    );
    assert_eq!(asks(&f.get("/queue").await.body), 0);
}

/// The help overlay of a page.
fn help_of(page: &str) -> &str {
    let start = page.find(r#"<div class="overlay" id="help""#).unwrap();
    let end = start + page[start..].find(r#"id="dialog""#).unwrap();
    &page[start..end]
}

/// A page's help: each column's heading, and its groups' headings, in order.
fn help_columns(page: &str) -> Vec<(&str, Vec<&str>)> {
    help_of(page)
        .split("<h3>")
        .skip(1)
        .map(|col| {
            let name = &col[..col.find("</h3>").unwrap()];
            let groups = col
                .split("<h4>")
                .skip(1)
                .map(|rest| &rest[..rest.find("</h4>").unwrap()])
                .collect();
            (name, groups)
        })
        .collect()
}

#[tokio::test]
async fn help_shows_only_the_groups_of_keys_the_page_takes() {
    let f = fixture(false).await;
    let label = f.group();
    for (uri, around, doing) in [
        (
            "/".to_owned(),
            &["Everywhere", "Move", "View"][..],
            &["The selected PR", "The selected group", "In a dialog"][..],
        ),
        (
            format!("/groups/{label}"),
            &["Everywhere", "Move"],
            &["The selected PR", "This page's actions", "In a dialog"],
        ),
        (
            "/pr/org/repo/7".to_owned(),
            &["Everywhere", "Move", "View"],
            &["This PR", "This page's actions", "In a dialog"],
        ),
        (
            "/queue".to_owned(),
            &["Everywhere", "Move"],
            &["This page's actions", "In a dialog"],
        ),
        (
            "/groups".to_owned(),
            &["Everywhere", "Move"],
            &["The selected group", "In a dialog"],
        ),
        ("/intake".to_owned(), &["Everywhere"], &["In a dialog"]),
        ("/settings".to_owned(), &["Everywhere"], &["In a dialog"]),
    ] {
        let page = f.get(&uri).await.body;
        assert_eq!(
            help_columns(&page),
            [
                ("Getting around", around.to_vec()),
                ("Doing things", doing.to_vec())
            ],
            "{uri}"
        );
    }
}

#[tokio::test]
async fn help_has_a_close_button_on_every_page() {
    let f = fixture(false).await;
    let label = f.group();
    for uri in [
        "/".to_owned(),
        format!("/groups/{label}"),
        "/pr/org/repo/7".to_owned(),
        "/queue".to_owned(),
        "/intake".to_owned(),
        "/settings".to_owned(),
    ] {
        let page = f.get(&uri).await.body;
        assert!(
            help_of(&page).contains(
                r#"<button class="help-close" type="button" aria-label="Close help" data-close-help>"#
            ),
            "{uri}: {page}"
        );
    }
    // The script closes it, and on a click on the backdrop only when the
    // press began there too.
    let script = f.get("/assets/app.js").await.body;
    assert!(script.contains(r#"e.target.closest("[data-close-help]")"#));
    assert!(script.contains("e.target === help && pressedOnBackdrop"));
}

#[tokio::test]
async fn help_lists_each_pages_own_keys_and_not_the_others() {
    let f = fixture(false).await;
    let label = f.group();
    let index = f.get("/").await.body;
    let group = f.get(&format!("/groups/{label}")).await.body;
    let pr = f.get("/pr/org/repo/7").await.body;
    let queue = f.get("/queue").await.body;
    let has = |page: &str, key: &str| help_of(page).contains(&format!("<kbd>{key}</kbd>"));
    for key in ["Tab, Shift-Tab", "h/l, Left/Right", "z", "X", "b", "i", "c"] {
        assert!(has(&index, key), "{key}: {index}");
    }
    // A group page's rows have no ignore or chat link.
    for key in ["i", "c", "Tab, Shift-Tab", "z", "K/J"] {
        assert!(!has(&group, key), "{key}: {group}");
    }
    assert!(has(&group, "R") && has(&group, "C"), "{group}");
    for key in ["t", "s", "Enter, e", "y/n/u", "Y", "a", "p"] {
        assert!(has(&pr, key), "{key}: {pr}");
    }
    for page in [&index, &group, &pr, &queue] {
        assert!(has(page, "o"), "{page}");
    }
    // The table of groups has no PRs to open.
    assert!(!has(&f.get("/groups").await.body, "o"));
    assert!(!has(&pr, "z") && !has(&pr, "v"), "{pr}");
    assert!(has(&queue, "K/J") && has(&queue, "S"), "{queue}");
    assert!(!has(&queue, "x") && !has(&queue, "R"), "{queue}");
    assert!(!has(&index, "K/J"), "{index}");
    // R is the selected group row's Review all left.
    assert!(has(&index, "R"), "{index}");
}

#[tokio::test]
async fn help_on_a_confirm_page_leaves_out_the_keys_it_ignores() {
    let f = fixture(false).await;
    let help = help_of(&f.get("/intake").await.body).to_owned();
    assert!(help.contains("<kbd>/</kbd>"), "{help}");
    assert!(!help.contains("<kbd>Q</kbd>"), "{help}");
    assert!(!help.contains("back to the index"), "{help}");
    let index = f.get("/").await.body;
    assert!(help_of(&index).contains("<kbd>Q</kbd>"), "{index}");
}

#[tokio::test]
async fn submit_and_agent_cards_are_never_direct_local_actions_off() {
    let f = fixture(false).await;
    f.confirm_local_actions(false);
    accept(&f, 0).await;
    let agent = f
        .get(&format!("/pr/org/repo/7/runs/{}/regenerate", f.run))
        .await
        .body;
    assert!(agent.contains(r#"id="confirm""#), "{agent}");
    assert!(!agent.contains("data-direct"), "{agent}");
    let preview = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(preview.contains("Post this review?"), "{preview}");
    assert!(!preview.contains("data-direct"), "{preview}");

    // The soft lock, while a newer head's review is on its way.
    push_pr7(&f, "newer");
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    let lock = f.get(&f.preview_uri("COMMENT")).await.body;
    assert!(lock.contains("anyway?"), "{lock}");
    assert!(!lock.contains("data-direct"), "{lock}");
}

/// A PR the lists don't have: quiet since before the window, and nobody
/// asked you to review it.
fn untracked(number: u32) -> PrSnapshot {
    PrSnapshot {
        review_requested: false,
        updated_at: Some("2026-01-01T00:00:00Z".into()),
        ..snapshot(number, "dave", "Found by URL")
    }
}

impl Fixture {
    /// Has `track` find `snap` on GitHub, its head checked with `found`
    /// (`None` for a check that hasn't run).
    fn fetchable(&self, snap: PrSnapshot, found: Option<Vec<Finding>>) {
        *self.serve.app.lock().unwrap() = Some(Arc::downgrade(&self.dashboard.app));
        let key = snap.key.clone();
        self.serve
            .fetchable
            .lock()
            .unwrap()
            .insert(key, (snap, found));
    }

    fn tracked(&self) -> Vec<PrKey> {
        self.serve.tracked.lock().unwrap().clone()
    }

    /// Posts `pr` to the endpoint; the page it redirects to, if it does.
    async fn review_any(&self, pr: &str) -> Reply {
        self.post("/review-any", &[("pr", pr)]).await
    }
}

// A run's agent output.

const TRANSCRIPT: &str = include_str!("../fixtures/transcript.jsonl");
const RETRY_TRANSCRIPT: &str = include_str!("../fixtures/transcript.2.jsonl");
/// A last line the agent hasn't finished writing.
const PARTIAL: &str =
    r#"{"type":"assistant","message":{"content":[{"type":"text","text":"cut <i>off"#;

fn run_dir(f: &Fixture, run: i64) -> std::path::PathBuf {
    let dir = f.data.path().join("runs").join(run.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The fixture transcript in `dir`, then `partial` with no newline.
fn write_transcript(dir: &std::path::Path, partial: Option<&str>) {
    std::fs::write(
        dir.join("transcript.jsonl"),
        format!("{TRANSCRIPT}{}", partial.unwrap_or("")),
    )
    .unwrap();
}

fn output_uri(pr: u32, run: i64) -> String {
    format!("/pr/org/repo/{pr}/runs/{run}/output")
}

/// The offset a tail carries on from.
fn next_at(body: &str) -> u64 {
    let start = body.rfind("?at=").expect("a tail with an offset") + 4;
    let digits: String = body[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap()
}

/// Starts of the run's output page up to its tail, for snapshots, with the
/// long result's body cut down.
fn output_of(body: &str) -> &str {
    let start = body.find(r#"<div class="outhead""#).unwrap();
    let end = body
        .find("<div hidden")
        .or_else(|| body.find(r#"<div class="overlay""#));
    &body[start..end.unwrap_or(body.len())]
}

fn shorten_big_result(html: &str) -> String {
    const RUN: &str = "0123456789";
    let mut out = String::new();
    let mut rest = html;
    let long = RUN.repeat(20);
    while let Some(start) = rest.find(&long) {
        let mut end = start;
        while rest[end..].starts_with(RUN) {
            end += RUN.len();
        }
        out.push_str(&rest[..start]);
        out.push_str("0123456789…");
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[tokio::test]
async fn output_page_shows_a_finished_runs_transcript_escaped() {
    let f = fixture(false).await;
    write_transcript(&run_dir(&f, f.run), Some(PARTIAL));
    let page = f.get(&output_uri(7, f.run)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let out = output_of(&page.body);
    insta::assert_snapshot!(readable(&f, &shorten_big_result(out)));

    // Nothing the transcript said is markup.
    for bad in [
        "<script>alert",
        "onerror=",
        "javascript:",
        "<b>/work",
        "<i>at all",
        "<i>off",
    ] {
        assert!(!page.body.contains(bad), "{bad}: {out}");
    }
    for escaped in [
        "&lt;b&gt;/work/missing.rs&lt;/b&gt;",
        "&lt;i&gt;at all&lt;/i&gt;",
        "cut &lt;i&gt;off",
    ] {
        assert!(out.contains(escaped), "{escaped}: {out}");
    }
    for shown in [
        "Skill: code-review",
        "Subagent: general-purpose",
        "Final answer",
        "tool error",
        "7 turns",
        "$0.4213",
        "4m 05s",
        "rate_limit_event",
        "unparseable line",
        "more bytes not shown",
    ] {
        assert!(out.contains(shown), "{shown}: {out}");
    }
    // A finished run follows nothing, and has no second session.
    assert!(!out.contains("hx-trigger"), "{out}");
    assert!(!out.contains("session-2"), "{out}");
    // The sidechain is marked, and links its call.
    assert!(out.contains(r#"id="call-toolu_skill1""#), "{out}");
    assert!(
        out.contains(r##"<a href="#call-toolu_skill1">Skill: code-review</a>"##),
        "{out}"
    );
}

#[tokio::test]
async fn output_shows_a_truncated_last_line_as_incomplete() {
    let f = fixture(false).await;
    write_transcript(&run_dir(&f, f.run), Some(PARTIAL));
    let page = f.get(&output_uri(7, f.run)).await.body;
    let note = format!("incomplete last line ({} bytes)", PARTIAL.len());
    assert!(page.contains(&note), "{page}");
    assert!(page.contains("cut &lt;i&gt;off"), "{page}");

    // While the run runs, the line is held back until it's whole.
    let (running, _) = f.with_queue();
    write_transcript(&run_dir(&f, running), Some(PARTIAL));
    let poll = f
        .get(&format!("{}/1?at=0", output_uri(9, running)))
        .await
        .body;
    assert!(poll.contains("sess-fixture"), "{poll}");
    assert!(!poll.contains("incomplete last line"), "{poll}");
    assert!(!poll.contains("cut &lt;i&gt;off"), "{poll}");
    assert_eq!(next_at(&poll), TRANSCRIPT.len() as u64);
    assert!(
        poll.contains(r#"hx-trigger="sanic-change from:body, sanic-again""#),
        "{poll}"
    );
}

#[tokio::test]
async fn output_follows_a_running_run_by_offset() {
    let f = fixture(false).await;
    let (run, _) = f.with_queue();
    let page = output_uri(9, run);
    let poll = format!("{page}/1");
    // No transcript yet: the page waits for one.
    let waiting = f.get(&page).await;
    assert_eq!(waiting.status, StatusCode::OK);
    assert!(
        waiting.body.contains("waiting for the agent to start"),
        "{}",
        waiting.body
    );
    let tail = f.get(&format!("{poll}?at=0")).await.body;
    assert!(tail.contains(r#"hx-get="/pr/org/repo/9/runs/"#), "{tail}");
    assert!(
        tail.contains(r#"hx-trigger="sanic-change from:body, sanic-again""#),
        "{tail}"
    );

    // Time moves, as the tail says.
    let started = f.store().review_runs(&key(9)).unwrap()[0]
        .started_at
        .clone()
        .unwrap();
    let began = sanic_core::clock::parse_rfc3339(&started).unwrap();
    *f.clock.0.lock().unwrap() = began + Duration::from_secs(4 * 60 + 5);
    let tail = f.get(&format!("{poll}?at=0")).await.body;
    assert!(tail.contains("live · running 4m 05s"), "{tail}");
    f.advance(Duration::from_secs(60));
    let tail = f.get(&format!("{poll}?at=0")).await.body;
    assert!(tail.contains("live · running 5m 05s"), "{tail}");

    // Three whole lines and the start of a fourth.
    let lines: Vec<&str> = TRANSCRIPT.lines().collect();
    let head = format!("{}\n", lines[..3].join("\n"));
    let file = run_dir(&f, run).join("transcript.jsonl");
    std::fs::write(&file, format!("{head}{}", &lines[3][..20])).unwrap();
    let first = f.get(&format!("{poll}?at=0")).await.body;
    assert!(first.contains("thinking"), "{first}");
    assert!(!first.contains("call-toolu_read1"), "{first}");
    assert_eq!(next_at(&first), head.len() as u64);

    // The rest of the line arrives, and the next poll has just it.
    let through = format!("{head}{}\n", lines[3]);
    std::fs::write(&file, &through).unwrap();
    let second = f.get(&format!("{poll}?at={}", head.len())).await.body;
    assert!(second.contains(r#"id="call-toolu_read1""#), "{second}");
    assert!(!second.contains("sess-fixture"), "{second}");
    assert_eq!(next_at(&second), through.len() as u64);

    // The run ends: the rest, then a tail that stops.
    write_transcript(&run_dir(&f, run), None);
    finish(&f, run);
    let last = f.get(&format!("{poll}?at={}", through.len())).await.body;
    assert!(last.contains("Final answer"), "{last}");
    assert!(last.contains("$0.4213"), "{last}");
    assert!(!last.contains("hx-trigger"), "{last}");
    assert!(
        last.contains(r#"<span class="ok">succeeded</span>"#),
        "{last}"
    );
    // And at the end of a finished run's file, only the end.
    let end = f.get(&format!("{poll}?at={}", TRANSCRIPT.len())).await.body;
    assert!(!end.contains(r#"class="ev"#), "{end}");
    assert!(!end.contains("hx-trigger"), "{end}");
}

#[tokio::test]
async fn output_says_a_finished_run_left_no_transcript_and_why_a_failed_one_ended() {
    let f = fixture(false).await;
    // PR 8's review failed before anything was written.
    let failed = f.store().review_runs(&key(8)).unwrap()[0].id;
    let tail = f
        .get(&format!("{}/1?at=0", output_uri(8, failed)))
        .await
        .body;
    assert!(tail.contains("this run left no transcript"), "{tail}");
    assert!(!tail.contains("hx-trigger"), "{tail}");
    let page = f.get(&output_uri(8, failed)).await.body;
    assert!(page.contains("claude exited with 1"), "{page}");
    assert!(!page.contains("and more detail"), "{page}");
}

#[tokio::test]
async fn output_carries_on_into_the_retry_session() {
    let f = fixture(false).await;
    let (run, _) = f.with_queue();
    let dir = run_dir(&f, run);
    write_transcript(&dir, None);
    let poll = format!("{}/1", output_uri(9, run));
    // The page was read before the retry started: the first session's end
    // brings in the second.
    std::fs::write(dir.join("transcript.2.jsonl"), RETRY_TRANSCRIPT).unwrap();
    let chained = f.get(&format!("{poll}?at={}", TRANSCRIPT.len())).await.body;
    assert!(chained.contains(r#"id="session-2""#), "{chained}");
    assert!(
        chained.contains("Retrying the skipped skill step"),
        "{chained}"
    );
    assert!(chained.contains("ran out of &lt;turns&gt;"), "{chained}");
    assert!(chained.contains("/output/2?at="), "{chained}");
    // A page that has the second session's section already doesn't get it
    // twice.
    let inline = f
        .get(&format!("{poll}?at={}&inline=1", TRANSCRIPT.len()))
        .await
        .body;
    assert!(inline.contains("session 1 ended"), "{inline}");
    assert!(!inline.contains("session-2"), "{inline}");
    assert!(!inline.contains("hx-trigger"), "{inline}");
    // A finished run shows both, each from its own file.
    finish(&f, run);
    let page = f.get(&output_uri(9, run)).await.body;
    assert!(
        page.contains(r#"id="session-1""#) && page.contains(r#"id="session-2""#),
        "{page}"
    );
    assert!(
        page.contains("sess-retry") && page.contains("sess-fixture"),
        "{page}"
    );
    assert!(!page.contains("hx-trigger"), "{page}");
}

#[tokio::test]
async fn output_starts_again_when_the_offset_is_past_the_end() {
    let f = fixture(false).await;
    let (run, _) = f.with_queue();
    write_transcript(&run_dir(&f, run), None);
    let poll = f
        .get(&format!(
            "{}/1?at={}",
            output_uri(9, run),
            TRANSCRIPT.len() * 2
        ))
        .await
        .body;
    assert!(poll.contains("transcript restarted"), "{poll}");
    assert!(poll.contains("sess-fixture"), "{poll}");
}

#[tokio::test]
async fn output_pages_a_long_transcript_without_losing_or_repeating_a_line() {
    let f = fixture(false).await;
    let line = |i: usize| {
        let text = format!("marker-{i:04} {}", "w".repeat(900));
        format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{text}"}}]}}}}"#
        )
    };
    let lines = 600;
    let body = (0..lines).fold(String::new(), |mut all, i| {
        all.push_str(&line(i));
        all.push('\n');
        all
    });
    write_transcript(&run_dir(&f, f.run), None);
    std::fs::write(run_dir(&f, f.run).join("transcript.jsonl"), &body).unwrap();
    let uri = format!("{}/1", output_uri(7, f.run));
    let mut at = 0;
    let mut seen = Vec::new();
    for _ in 0..20 {
        let piece = f.get(&format!("{uri}?at={at}")).await.body;
        seen.extend((0..lines).filter(|i| piece.contains(&format!("marker-{i:04} "))));
        if !piece.contains("Load more") {
            assert!(!piece.contains("hx-trigger"), "{piece}");
            at = u64::MAX;
            break;
        }
        assert!(piece.contains(r#"hx-trigger="click, revealed""#), "{piece}");
        let next = next_at(&piece);
        assert!(next > at);
        at = next;
    }
    assert_eq!(at, u64::MAX, "never reached the end");
    assert_eq!(seen, (0..lines).collect::<Vec<_>>());

    // A running run loads the next piece by itself.
    let (running, _) = f.with_queue();
    std::fs::write(run_dir(&f, running).join("transcript.jsonl"), &body).unwrap();
    let piece = f
        .get(&format!("{}/1?at=0", output_uri(9, running)))
        .await
        .body;
    assert!(piece.contains(r#"hx-trigger="click, load""#), "{piece}");
}

#[tokio::test]
async fn output_does_not_buffer_a_line_over_the_cap() {
    let f = fixture(false).await;
    let long = "x".repeat(crate::run_files::MAX_LINE + 10);
    let file = run_dir(&f, f.run).join("transcript.jsonl");
    std::fs::write(&file, format!("{long}\n{TRANSCRIPT}")).unwrap();
    let page = f.get(&output_uri(7, f.run)).await.body;
    assert!(
        page.contains(&format!("event of {} bytes not shown", long.len())),
        "{}",
        &page[..2000.min(page.len())]
    );
    assert!(!page.contains("xxxxxxxxxx"));
    // It fills a piece by itself; the next piece carries on after it.
    assert!(page.contains("Load more"));
    let next = f
        .get(&format!("{}/1?at={}", output_uri(7, f.run), next_at(&page)))
        .await
        .body;
    assert!(next.contains("sess-fixture"), "{next}");
}

#[tokio::test]
async fn output_only_serves_a_run_of_the_pr_in_the_url_and_known_files() {
    let f = fixture(false).await;
    write_transcript(&run_dir(&f, f.run), None);
    // Run `f.run` is of PR 7, not 8.
    assert_eq!(
        f.get(&output_uri(8, f.run)).await.status,
        StatusCode::NOT_FOUND
    );
    let gone = f.get(&format!("{}/1?at=0", output_uri(8, f.run))).await;
    assert_eq!(gone.status, StatusCode::OK);
    assert!(gone.body.contains("run not found"), "{}", gone.body);
    assert!(!gone.body.contains("hx-trigger"), "{}", gone.body);
    assert!(!gone.body.contains("sess-fixture"));
    assert_eq!(
        f.get(&output_uri(7, 999)).await.status,
        StatusCode::NOT_FOUND
    );
    // The text files are a closed set; the session is 1 or 2.
    let base = format!("/pr/org/repo/7/runs/{}", f.run);
    for uri in [
        format!("{base}/output/3?at=0"),
        format!("{base}/output/x?at=0"),
        format!("{base}/text/..%2Fx"),
        format!("{base}/text/transcript"),
        format!("{base}/text/transcript.jsonl"),
        format!("{base}/text/pr.diff"),
        format!("/pr/org/repo/8/runs/{}/text/system", f.run),
    ] {
        assert_eq!(f.get(&uri).await.status, StatusCode::NOT_FOUND, "{uri}");
    }
}

/// The row of the PR titled `title` (as HTML escapes it).
fn lead_row<'a>(index: &'a str, title: &str) -> &'a str {
    let at = index
        .find(&format!(r#"title="{title}""#))
        .unwrap_or_else(|| panic!("no {title}: {index}"));
    let start = index[..at].rfind(r#"<div class="ib"#).unwrap();
    let end = index[at..]
        .find(r#"<div class="ib"#)
        .map_or(index.len(), |n| at + n);
    &index[start..end]
}

/// The tag classes and word of `title`'s lead.
fn lead_of(index: &str, title: &str) -> (String, String) {
    let row = lead_row(index, title);
    let lead = &row[row.find(r#"<span class="x">"#).unwrap()..];
    let tag =
        &lead[lead.find(r#"<span class="stag "#).expect(lead) + r#"<span class="stag "#.len()..];
    let (classes, rest) = tag.split_once("\">").unwrap();
    let (word, _) = rest.split_once("</span>").unwrap();
    (classes.into(), word.into())
}

/// Records PR `number` and a queued review of it. `check` is the result of
/// its `.claude` check, or none yet.
fn queue_pr(f: &Fixture, number: u32, title: &str, check: Option<Result<&[Finding], &str>>) -> i64 {
    let snap = snapshot(number, "alice", title);
    let mut store = f.store();
    store.record_whole(&snap, "me", "default", &[]).unwrap();
    if let Some(check) = check {
        store
            .record_check(&snap.key, &snap.base_sha, &snap.head_sha, check)
            .unwrap();
    }
    store
        .queue_review(&ReviewRequest {
            key: snap.key.clone(),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: snap.head_sha.clone(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap()
        .id
}

#[tokio::test]
async fn status_tag_says_a_failed_run_and_each_kind_of_hold() {
    let f = fixture(true).await;
    let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
    queue_pr(&f, 51, "Manual hold", Some(Ok(&[])));
    queue_pr(&f, 52, "Claude findings", Some(Ok(&found)));
    queue_pr(&f, 53, "Claude check failed", Some(Err("no network")));
    queue_pr(&f, 54, "Claude checking", None);
    let index = f.get("/").await.body;
    let lead = |title| lead_of(&index, title);
    assert_eq!(
        lead("Fix &lt;script&gt; escaping"),
        ("t-bad s-dot".into(), "Failed".into())
    );
    // Manual reviews hold a run: `Held`, a pause, in the held tone.
    assert_eq!(
        lead("Manual hold"),
        ("t-held s-pause".into(), "Held".into())
    );
    // `.claude` holds win over manual reviews, with a warning in orange. A
    // check under way doesn't: the run is held whatever it finds.
    for (title, classes, word) in [
        ("Claude findings", "t-safety s-warning", "Touches .claude"),
        (
            "Claude check failed",
            "t-safety s-warning",
            ".claude unchecked",
        ),
        ("Claude checking", "t-held s-pause", "Held"),
    ] {
        assert_eq!(lead(title), owned(classes, word), "{title}");
    }
    // Manual reviews are on, so even the one only checking is held.
    for title in [
        "Manual hold",
        "Claude findings",
        "Claude check failed",
        "Claude checking",
    ] {
        assert_eq!(group_of(&index, title), "Held", "{title}");
    }
}

#[tokio::test]
async fn the_queue_tags_a_run_as_the_index_does_and_says_what_holds_it() {
    let f = fixture(true).await;
    let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
    queue_pr(&f, 51, "Manual hold", Some(Ok(&[])));
    queue_pr(&f, 52, "Claude findings", Some(Ok(&found)));
    queue_pr(&f, 53, "Claude check failed", Some(Err("no network")));
    queue_pr(&f, 54, "Claude checking", None);
    let tag_in_queue = |queue: &str, title: &str| {
        let row = queue
            .split(r#"<li class="qrow"#)
            .find(|row| row.contains(title))
            .unwrap();
        let tag = &row[position(row, r#"<span class="stag "#)..];
        tag[..position(tag, "</span>") + "</span>".len()].to_owned()
    };
    let (index, queue) = (f.get("/").await.body, f.get("/queue").await.body);
    for title in [
        "Manual hold",
        "Claude findings",
        "Claude check failed",
        "Claude checking",
    ] {
        let (classes, word) = lead_of(&index, title);
        assert_eq!(tag_in_queue(&queue, title), stag(&classes, &word));
    }
    assert!(queue.contains("Manual reviews are holding some"), "{queue}");
    assert!(
        queue.contains(
            "Some of these bring <code>.claude</code> changes, or couldn't be checked for them, so"
        ),
        "{queue}"
    );

    // Each reason is given only while it holds one.
    for (check, want) in [
        (
            Ok(&found[..]),
            "Some of these bring <code>.claude</code> changes, so they're held",
        ),
        (
            Err("no network"),
            "Some of these couldn't be checked for <code>.claude</code> changes, so they're held",
        ),
    ] {
        let f = fixture(false).await;
        queue_pr(&f, 51, "Claude", Some(check));
        let queue = f.get("/queue").await.body;
        assert!(queue.contains(want), "{queue}");
    }

    // Without manual reviews, only `.claude` holds any.
    let f = fixture(false).await;
    queue_pr(&f, 51, "Goes by itself", Some(Ok(&[])));
    let queue = f.get("/queue").await.body;
    assert_eq!(
        tag_in_queue(&queue, "Goes by itself"),
        stag("t-run s-ring", "Queued")
    );
    assert!(!queue.contains("held until you start them"), "{queue}");
    assert!(!queue.contains("Manual reviews are holding"), "{queue}");
}

/// What the tab of `list` counts: the PRs that don't need you, and what its
/// gold chip says of those that do, if it has one.
fn tab_counts<'a>(index: &'a str, list: &str) -> (&'a str, Option<&'a str>) {
    let tab = &index[position(index, &format!(r#"<span class="tabw" data-for="{list}">"#))..];
    let (button, rest) = tab.split_once("</button>").unwrap();
    let count = button.split_once(r#"<span class="dim">"#).unwrap().1;
    let count = count.split('<').next().unwrap();
    let chip = rest.starts_with(r#"<a class="goldchip"#).then(|| {
        let chip = rest.split_once("</a>").unwrap().0;
        &chip[chip.rfind('>').unwrap() + 1..]
    });
    (count, chip)
}

/// The link a held row offers for `number`.
fn start_link(number: u32) -> String {
    format!(
        r#"<a class="linkbtn start" href="/pr/org/repo/{number}/review-now" data-dialog>Start<span class="rk"> <span class="k">r</span></span></a>"#
    )
}

#[tokio::test]
async fn a_manual_hold_is_held_with_a_start_and_does_not_need_you() {
    let f = fixture(true).await;
    let page = f.get("/").await.body;
    let before = tab_counts(&page, "owed").1;
    queue_pr(&f, 51, "Manual hold", Some(Ok(&[])));
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Manual hold"), "Held", "{index}");
    assert_eq!(
        lead_of(&index, "Manual hold"),
        ("t-held s-pause".into(), "Held".into())
    );
    // Held doesn't count among the tab's that need you, and comes after them.
    assert_eq!(tab_counts(&index, "owed").1, before, "{index}");
    let order = titles(list_of(&index, "owed"));
    assert_eq!(order[2], "Manual hold", "{order:?}");
    // Its row offers Start, to the same address Review now has.
    let row = lead_row(&index, "Manual hold");
    assert!(row.contains(&start_link(51)), "{row}");
    assert!(row.contains(r#"data-status="held""#), "{row}");
    assert!(!row.contains(">review now<"), "{row}");
    assert!(row.contains(r#"data-review-now="/pr/org/repo/51/review-now""#));
}

#[tokio::test]
async fn start_on_a_manual_hold_goes_through_the_confirm_card() {
    let f = fixture(true).await;
    queue_pr(&f, 51, "Manual hold", Some(Ok(&[])));
    let ask = f.get("/pr/org/repo/51/review-now").await.body;
    assert!(ask.contains("Start the held review now?"), "{ask}");
    // Nothing starts on the GET.
    assert!(f.serve.started.lock().unwrap().is_empty());
    let reply = f.post("/pr/org/repo/51/review-now", &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(51)]);
}

#[tokio::test]
async fn a_claude_hold_is_held_and_start_still_shows_its_warning() {
    let f = fixture(false).await;
    let page = f.get("/").await.body;
    let before = tab_counts(&page, "owed").1;
    let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
    queue_pr(&f, 52, "Claude findings", Some(Ok(&found)));
    queue_pr(&f, 53, "Claude check failed", Some(Err("no network")));
    let index = f.get("/").await.body;
    for (number, title, word) in [
        (52, "Claude findings", "Touches .claude"),
        (53, "Claude check failed", ".claude unchecked"),
    ] {
        assert_eq!(group_of(&index, title), "Held", "{title}");
        assert_eq!(lead_of(&index, title), owned("t-safety s-warning", word));
        assert!(
            lead_row(&index, title).contains(&start_link(number)),
            "{title}"
        );
    }
    assert_eq!(tab_counts(&index, "owed").1, before, "{index}");

    // Start opens the card with the warning, even with confirmations off,
    // and never as a direct start.
    f.confirm_local_actions(false);
    let uri = "/pr/org/repo/52/review-now";
    let ask = f.get(uri).await.body;
    assert!(
        ask.contains("Held: this PR changes <code>.claude</code>"),
        "{ask}"
    );
    assert!(ask.contains("Start the held review now?"), "{ask}");
    assert!(!confirm_tag(&ask).contains("data-direct"), "{ask}");
    assert!(!ask.contains(r#"name="direct""#), "{ask}");
    let reply = f.post(uri, &[("direct", "true")]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
    assert!(f.serve.started.lock().unwrap().is_empty());
    // A post from the card that warned starts it.
    let shown = hidden_value(&ask, "shown");
    let reply = f.post(uri, &[("shown", &shown)]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(*f.serve.started.lock().unwrap(), [key(52)]);
}

/// On the index, a held row's `.claude` warning is folded under its lead's
/// chip, which opens it with the script; the cards that start it show it
/// open.
#[tokio::test]
async fn a_claude_hold_on_the_index_folds_under_its_chip() {
    let f = fixture(false).await;
    let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
    queue_pr(&f, 52, "Claude findings", Some(Ok(&found)));
    queue_pr(&f, 53, "Claude check failed", Some(Err("no network")));
    let index = f.get("/").await.body;
    for (number, title, held) in [
        (
            52,
            "Claude findings",
            "Held: this PR changes <code>.claude</code>",
        ),
        (
            53,
            "Claude check failed",
            "Held: this PR's changes to <code>.claude</code> couldn't be checked.",
        ),
    ] {
        let row = lead_row(&index, title);
        let id = format!("claudehold-org/repo#{number}");
        // The chip is a button that controls it, folded.
        assert!(
            row.contains(&format!(
                r#"<button class="holdchip" type="button" aria-expanded="false" aria-controls="{id}""#
            )),
            "{row}"
        );
        // Hidden, and no alert: nothing announces what you haven't opened.
        let folded = format!(r#"<div class="claudehold" id="{id}" hidden><strong>{held}"#);
        assert!(row.contains(&folded), "{row}");
        // Without the script it shows open, as it did.
        let noscript = &row[row.find("<noscript>").expect(row)..];
        assert!(
            noscript.starts_with(&format!(
                r#"<noscript><div class="claudehold" role="alert"><strong>{held}"#
            )),
            "{row}"
        );
        // Both copies' lists scroll by keyboard.
        let list = r#"<ul tabindex="0" aria-label="What reaches .claude">"#;
        assert_eq!(row.matches(list).count(), 2, "{row}");
        // The card Start opens still shows it open.
        let ask = f
            .get(&format!("/pr/org/repo/{number}/review-now"))
            .await
            .body;
        assert!(
            ask.contains(&format!(
                r#"<div class="claudehold" role="alert"><strong>{held}"#
            )),
            "{ask}"
        );
        assert!(!ask.contains("holdchip"), "{ask}");
    }
    // The script opens and folds it from the chip, and opens it again
    // after a refresh.
    let script = f.get("/assets/app.js").await.body;
    assert!(script.contains(r#"e.target.closest("button[data-hold-toggle]")"#));
    assert!(script.contains("box.hidden = !open;"));
    assert!(script.contains(r#"chip.setAttribute("aria-expanded", String(open));"#));
    assert!(script.contains("else showHold(chip, box, true);"));
    // From the keyboard: `d` focuses the chip's lead, and Enter there
    // presses the chip, ahead of Enter opening the selected row.
    let enter = &script[script.find(r#"case "Enter": {"#).expect("the Enter key")..];
    let chip = enter
        .find(r#"e.target.matches(".pp") && e.target.querySelector("button[data-hold-toggle]")"#)
        .expect("Enter on a focused lead finds its chip");
    let row = enter
        .find("const row = currentRow();")
        .expect("Enter on a row");
    assert!(chip < row, "{enter}");
    assert!(enter[chip..row].contains("chip.click();"), "{enter}");
    // A refresh gives the focus back to the lead `d` focused.
    assert!(script.contains(r#"holdLead ? chip.closest(".pp") : chip"#));
    let index = f.get("/").await.body;
    assert!(
        index.contains("Enter opens or folds a .claude hold's warning"),
        "{index}"
    );
    // Its list, focused, keeps the keys that scroll it from the selection.
    assert!(script.contains(
        r#"if (SCROLLS.includes(e.key) && e.target.closest && e.target.closest(".claudehold ul")) return;"#
    ));
}

/// A hold under another lead has no chip to open it, so its warning
/// shows open.
#[tokio::test]
async fn a_claude_hold_under_another_lead_shows_open() {
    let f = fixture(false).await;
    claude_hold(&f, 1);
    let index = f.get("/").await.body;
    // PR 8's review failed: its lead is `Failed`.
    let row = lead_row(&index, "Fix &lt;script&gt; escaping");
    assert!(!row.contains("holdchip"), "{row}");
    assert!(!row.contains("<noscript>"), "{row}");
    assert!(
        row.contains(r#"<div class="claudehold" role="alert">"#),
        "{row}"
    );
}

#[tokio::test]
async fn a_run_only_waiting_for_its_claude_check_is_in_flight_with_nothing_to_start() {
    let f = fixture(false).await;
    queue_pr(&f, 54, "Claude checking", None);
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Claude checking"), "In flight", "{index}");
    let row = lead_row(&index, "Claude checking");
    assert!(!row.contains("linkbtn start"), "{row}");
    assert!(!row.contains("data-dialog"), "{row}");
}

#[tokio::test]
async fn a_held_pr_with_something_to_do_stays_in_needs_you() {
    let f = fixture(true).await;
    // A review with a pending draft, then a newer run held while its head
    // is checked for `.claude` changes.
    reviewed_pr(&f, &snapshot(61, "dave", "Held with drafts"), &["pending"]);
    f.store()
        .queue_review(&ReviewRequest {
            key: key(61),
            author: "dave".into(),
            profile: "default".into(),
            head_sha: "newer".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap();
    let index = f.get("/").await.body;
    assert_eq!(group_of(&index, "Held with drafts"), "Needs you", "{index}");
    assert_eq!(
        lead_of(&index, "Held with drafts"),
        owned("t-need s-check", "1 draft")
    );
    assert!(is_bold(&index, "Held with drafts"), "{index}");
}

/// Whether `title`'s row says it needs you, which makes the title bold.
fn is_bold(index: &str, title: &str) -> bool {
    lead_row(index, title).contains(r#"<span class="t wants">"#)
}

/// In a group or none, on the index or the group's page.
#[tokio::test]
async fn a_title_is_bold_for_the_prs_the_tab_counts_as_needing_you() {
    let f = fixture(true).await;
    queue_pr(&f, 51, "Manual hold", Some(Ok(&[])));
    let index = f.get("/?archived=true").await.body;
    let mut bold = 0;
    for cell in index.split(r#"<span class="t"#).skip(1) {
        // A group's own row, or another class.
        let Some((_, rest)) = cell.split_once(r#" title=""#).filter(|(before, _)| {
            before.ends_with('"') && before.contains(r#"<a href="/pr/"#) && !before.contains("</a>")
        }) else {
            continue;
        };
        let title = rest.split('"').next().unwrap();
        let needs = group_of(&index, title) == "Needs you";
        assert_eq!(is_bold(&index, title), needs, "{title}: {index}");
        bold += usize::from(needs);
    }
    assert!(bold > 0, "{index}");
    assert!(is_bold(&index, "Add the thing"), "{index}");
    assert!(!is_bold(&index, "Manual hold"), "{index}");

    // So it is in a group.
    let label = f.new_label("SANIC-3368", None);
    for n in [7, 51] {
        f.store().add_member(label, &key(n), "me").unwrap();
    }
    for uri in ["/".to_owned(), format!("/groups/{label}")] {
        let page = f.get(&uri).await.body;
        assert!(is_bold(&page, "Add the thing"), "{uri}: {page}");
        assert!(!is_bold(&page, "Manual hold"), "{uri}: {page}");
    }
}

/// A group with nothing for you starts folded, or while you filter, one the
/// filter leaves nothing of, and the tab
/// counts the rows with a ring.
#[tokio::test]
async fn groups_with_nothing_for_you_start_folded() {
    let f = fixture(false).await;
    let wants = f.new_label("Wants you", None);
    let quiet = f.new_label("Quiet", None);
    f.store().add_member(wants, &key(7), "me").unwrap();
    f.label_pr(quiet, &quiet_snapshot(61, "Left alone"));
    let badge = r#"<span class="gyou">1 for you</span>"#;

    let page = f.get("/").await.body;
    let owed = list_of(&page, "owed");
    // A group's header says only how many PRs it has.
    assert!(!owed.contains("gyou"), "{owed}");
    let folds =
        |page: &str, id: i64| page.contains(&format!(r#"id="label-{id}" data-starts-folded>"#));
    assert!(!folds(owed, wants) && folds(owed, quiet), "{owed}");
    let rings = owed.matches(r#"<span class="goldring"#).count();
    assert_eq!(owed.matches(r#"<span class="t wants">"#).count(), rings);
    assert_eq!(tab_counts(&page, "owed").1, Some(&*rings.to_string()));
    // Ungrouped starts open, even with nothing for you in it.
    f.store().set_archived(&key(8), true, "me").unwrap();
    let page = f.get("/").await.body;
    assert!(page.contains(r#"<div class="lgroup gloose" id="owed-ungrouped">"#));

    // While you filter, no group hides what you asked for.
    let page = f.get("/?q=alone").await.body;
    assert!(!folds(&page, quiet) && folds(&page, wants), "{page}");
    assert!(page.contains("Left alone"), "{page}");

    // The table of groups, and the group's page, say the same.
    let page = f.get("/groups").await.body;
    assert!(page.contains(badge), "{page}");
    let page = f.get(&format!("/groups/{wants}")).await.body;
    assert!(page.contains(badge), "{page}");
    let page = f.get(&format!("/groups/{quiet}")).await.body;
    assert!(!page.contains("gyou"), "{page}");
}

/// The script folds a group as the server says only where you haven't, and
/// never over the row you've selected.
#[tokio::test]
async fn the_script_folds_a_group_with_nothing_for_you_unless_you_unfolded_it() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    for needle in [
        "if (typeof groupState[group.id] === \"boolean\") setOpen(group, groupState[group.id]);",
        "else if (group.matches(\".lgroup\")) setOpen(group, opensItself(group));",
        "keptOpen.has(group.id) || holdsSelected(group);",
        // Open for a filter isn't open for good.
        "if (filterOn() !== undefined) return starts;",
        // A post has the groups in the page's order.
        "return copyRows().filter((r) => r === row || ticks.has(idOf(r)));",
    ] {
        assert!(script.contains(needle), "{needle}");
    }
}

/// The lists say which filter they're under, whatever facet it's of, so the
/// script knows a change of filter from a refresh. Every group a filter leaves
/// a PR of is open, and the others fold.
#[tokio::test]
async fn any_facet_marks_the_lists_filtered_and_opens_the_groups_it_finds() {
    let f = fixture(false).await;
    // Neither needs you, so without a filter both start folded.
    let review = |snap: &PrSnapshot, author: &str| Review {
        id: format!("{}-{author}", snap.key.number),
        author: author.into(),
        state: ReviewState::Commented,
        body: String::new(),
        submitted_at: "2026-09-20T00:00:00Z".into(),
        commit: Some(snap.head_sha.clone()),
        by_bot: false,
    };
    let [tails, amy] =
        [(61, "tails", "knuckles"), (62, "amy", "shadow")].map(|(number, author, reviewer)| {
            let group = f.new_label(author, None);
            let mut snap = PrSnapshot {
                author: author.into(),
                ..quiet_snapshot(number, &format!("By {author}"))
            };
            snap.reviews = vec![review(&snap, reviewer)];
            f.label_pr(group, &snap);
            group
        });
    let folds =
        |page: &str, id: i64| page.contains(&format!(r#"id="label-{id}" data-starts-folded>"#));
    let page = f.get("/").await.body;
    assert!(!page.contains("data-filtered"), "{page}");
    assert!(folds(&page, tails) && folds(&page, amy), "{page}");

    for (query, found) in [
        ("author=tails", [true, false]),
        ("author=tails&author=amy", [true, true]),
        ("reviewer=shadow", [false, true]),
        ("reviewer=knuckles&reviewer=shadow", [true, true]),
        ("status=nothing-to-do&author=amy", [false, true]),
        ("status=nothing-to-do&reviewer=knuckles", [true, false]),
        ("author=tails&reviewer=shadow", [false, false]),
        ("repo=org/repo", [true, true]),
        ("q=tails", [true, false]),
    ] {
        let page = f.get(&format!("/?{query}")).await.body;
        let open = [tails, amy].map(|group| !folds(&page, group));
        assert_eq!(open, found, "{query}");
        let rows = titles(list_of(&page, "owed"));
        let listed = ["By tails", "By amy"].map(|title| rows.contains(&title));
        assert_eq!(listed, found, "{query}: {rows:?}");
        // The key has the pairs sorted.
        let mut pairs: Vec<_> = query.split('&').collect();
        pairs.sort_unstable();
        let marked = format!(
            r#" data-filtered="{}">"#,
            pairs.join("&amp;").replace("org/", "org%2F")
        );
        assert!(page.contains(&marked), "{query}: {page}");
    }

    // The same filter sent in another order isn't a change of it.
    let marked = r#" data-filtered="author=amy&amp;author=tails">"#;
    for query in ["author=amy&author=tails", "author=Tails&author=amy"] {
        let page = f.get(&format!("/?{query}")).await.body;
        assert!(page.contains(marked), "{query}: {page}");
    }
    // What you type is text, in the attribute too.
    let page = f.get("/?q=%22%3E%3Cb%3E").await.body;
    assert!(
        page.contains(r#" data-filtered="q=%22%3E%3Cb%3E">"#),
        "{page}"
    );
}

#[tokio::test]
async fn the_status_facet_offers_held_and_filters_to_it() {
    let f = fixture(true).await;
    queue_pr(&f, 51, "Manual hold", Some(Ok(&[])));
    let index = f.get("/?status=held").await.body;
    assert_eq!(titles(list_of(&index, "owed")), ["Manual hold"], "{index}");
    assert!(index.contains(r#"value="held""#), "{index}");
    assert!(index.contains("not applied here: Held"), "{index}");
    let index = f.get("/?status=needs-you").await.body;
    assert!(!titles(&index).contains(&"Manual hold"), "{index}");
}

#[tokio::test]
async fn output_refuses_symlinked_files_and_directories() {
    let f = fixture(false).await;
    let outside = TempDir::new().unwrap();
    let secret = "SECRET-OUTSIDE-THE-RUN";
    std::fs::write(
        outside.path().join("transcript.jsonl"),
        format!("{secret}\n"),
    )
    .unwrap();
    std::fs::write(outside.path().join("system.md"), secret).unwrap();

    // A file that links out of the run's directory.
    let dir = run_dir(&f, f.run);
    std::os::unix::fs::symlink(
        outside.path().join("transcript.jsonl"),
        dir.join("transcript.jsonl"),
    )
    .unwrap();
    std::os::unix::fs::symlink(outside.path().join("system.md"), dir.join("system.md")).unwrap();
    let page = f.get(&output_uri(7, f.run)).await;
    assert!(
        page.body.contains("transcript can&#39;t be read")
            || page.body.contains("transcript can't be read"),
        "{}",
        page.body
    );
    assert!(!page.body.contains(secret), "{}", page.body);
    let tail = f.get(&format!("{}/1?at=0", output_uri(7, f.run))).await;
    assert!(!tail.body.contains(secret));
    let text = f
        .get(&format!("/pr/org/repo/7/runs/{}/text/system", f.run))
        .await;
    assert_eq!(text.status, StatusCode::NOT_FOUND);
    assert!(!text.body.contains(secret));

    // A directory that does.
    let (running, _) = f.with_queue();
    std::fs::remove_dir_all(f.data.path().join("runs").join(running.to_string())).ok();
    std::os::unix::fs::symlink(
        outside.path(),
        f.data.path().join("runs").join(running.to_string()),
    )
    .unwrap();
    let tail = f.get(&format!("{}/1?at=0", output_uri(9, running))).await;
    assert!(!tail.body.contains(secret));
    assert!(
        !tail.body.contains("hx-trigger"),
        "a refused run isn't followed: {}",
        tail.body
    );
    let text = f
        .get(&format!("/pr/org/repo/9/runs/{running}/text/system"))
        .await;
    assert_eq!(text.status, StatusCode::NOT_FOUND);
    assert!(!text.body.contains(secret));
}

#[tokio::test]
async fn output_serves_prompts_as_capped_plain_text() {
    let f = fixture(false).await;
    let dir = run_dir(&f, f.run);
    std::fs::write(dir.join("system.md"), "the <b>system</b> prompt").unwrap();
    let base = format!("/pr/org/repo/7/runs/{}/text", f.run);
    let reply = f.get(&format!("{base}/system")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        reply.headers[header::CONTENT_TYPE],
        "text/plain; charset=utf-8"
    );
    assert_eq!(reply.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(reply.body, "the <b>system</b> prompt");
    assert_eq!(
        f.get(&format!("{base}/prompt")).await.status,
        StatusCode::NOT_FOUND
    );

    let size = 5 << 20;
    std::fs::write(dir.join("prompt.md"), "p".repeat(size)).unwrap();
    let big = f.get(&format!("{base}/prompt")).await;
    assert_eq!(big.status, StatusCode::OK);
    let cap = usize::try_from(crate::run_files::TEXT_CAP).unwrap();
    assert!(big.body.starts_with(&"p".repeat(cap)));
    assert!(
        big.body
            .ends_with(&format!("[cut: showing the first {cap} of {size} bytes]\n"))
    );
    assert!(big.body.len() < cap + 100);

    // The retry's prompt is linked only when it's there.
    let page = f.get(&output_uri(7, f.run)).await.body;
    assert!(page.contains(&format!("{base}/prompt")), "{page}");
    assert!(!page.contains("prompt-2"), "{page}");
    std::fs::write(dir.join("prompt.2.md"), "again").unwrap();
    let page = f.get(&output_uri(7, f.run)).await.body;
    assert!(page.contains(&format!("{base}/prompt-2")), "{page}");
    assert_eq!(f.get(&format!("{base}/prompt-2")).await.body, "again");
}

#[tokio::test]
async fn output_is_not_followed_across_sites() {
    let f = fixture(false).await;
    write_transcript(&run_dir(&f, f.run), None);
    for site in ["cross-site", "same-site"] {
        let reply = f
            .send(
                Request::get(format!("{}/1?at=0", output_uri(7, f.run)))
                    .header(header::HOST, HOST)
                    .header("sec-fetch-site", site)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert!(
            reply.body.contains("Another site sent you here"),
            "{}",
            reply.body
        );
        assert!(!reply.body.contains("sess-fixture"));
    }
}

#[tokio::test]
async fn runs_link_to_their_output() {
    let f = fixture(false).await;
    let href = |pr: u32, run: i64| format!(r#"href="/pr/org/repo/{pr}/runs/{run}/output""#);
    // The PR page's run list.
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains(&href(7, f.run)), "{page}");
    // The queue's rows, running and queued alike.
    let (running, queued) = f.with_queue();
    let queue = f.get("/queue").await.body;
    assert!(queue.contains(&href(9, running)), "{queue}");
    assert!(queue.contains(&href(10, queued)), "{queue}");
    // The index's in flight row, from the lead's word.
    let pushed = f
        .store()
        .queue_review(&ReviewRequest {
            key: key(8),
            author: "bob".into(),
            profile: "default".into(),
            head_sha: "newer8".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Push {
                from_sha: "head8".into(),
            },
        })
        .unwrap()
        .unwrap()
        .id;
    f.store().claim_run(pushed).unwrap();
    let index = f.get("/").await.body;
    assert!(
        index.contains(&format!(
            r#"<a href="/pr/org/repo/8/runs/{pushed}/output" title="watch the agent's output"><span class="stag t-run s-spinner">Running</span></a>"#
        )),
        "{index}"
    );
    // The strip over a PR that's moved on, and its header's banner.
    push_pr7(&f, "newer");
    let run = queue_pr7(&f, "newer");
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(
        strip.contains(&format!(
            r#"queued &lt;1m</span> · <a href="/pr/org/repo/7/runs/{run}/output">watch</a>"#
        )),
        "{strip}"
    );
    f.store().claim_run(run).unwrap();
    let strip = strip_of(&f, &format!("/pr/org/repo/7?run={}", f.run)).await;
    assert!(
        strip.contains(&format!(
            r#"<a href="/pr/org/repo/7/runs/{run}/output">watch</a>"#
        )),
        "{strip}"
    );
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains("<b>Review running</b>"), "{page}");
    assert!(
        page.contains(&format!(
            r#"<a href="/pr/org/repo/7/runs/{run}/output">Watch the output</a>"#
        )),
        "{page}"
    );
}

#[tokio::test]
async fn output_ignores_retry_files_left_by_an_earlier_attempt() {
    let f = fixture(false).await;
    let (run, _) = f.with_queue();
    let dir = run_dir(&f, run);
    // The requeued run's new first session is still being written, with the
    // retry files of the attempt before it beside it.
    let lines: Vec<&str> = TRANSCRIPT.lines().collect();
    let head = format!("{}\n", lines[..3].join("\n"));
    std::fs::write(
        dir.join("transcript.jsonl"),
        format!("{head}{}", &lines[3][..20]),
    )
    .unwrap();
    for (name, body) in [
        ("transcript.2.jsonl", RETRY_TRANSCRIPT),
        ("prompt.2.md", "old"),
    ] {
        let file = std::fs::File::create(dir.join(name)).unwrap();
        std::io::Write::write_all(&mut &file, body.as_bytes()).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
    }
    let page = output_uri(9, run);
    let poll = f.get(&format!("{page}/1?at={}", head.len())).await.body;
    assert!(
        poll.contains(r#"hx-trigger="sanic-change from:body, sanic-again""#),
        "{poll}"
    );
    assert!(!poll.contains("session 1 ended"), "{poll}");
    assert!(
        !poll.contains("session-2") && !poll.contains("sess-retry"),
        "{poll}"
    );
    assert!(!poll.contains("incomplete last line"), "{poll}");
    let body = f.get(&page).await.body;
    assert!(
        !body.contains("session-2") && !body.contains("prompt-2"),
        "{body}"
    );
}

#[tokio::test]
async fn output_session_two_restarts_when_its_file_is_an_earlier_attempts() {
    let f = fixture(false).await;
    let (run, _) = f.with_queue();
    let dir = run_dir(&f, run);
    std::fs::write(dir.join("transcript.jsonl"), "").unwrap();
    let file = std::fs::File::create(dir.join("transcript.2.jsonl")).unwrap();
    std::io::Write::write_all(&mut &file, RETRY_TRANSCRIPT.as_bytes()).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    let page = output_uri(9, run);
    let at = RETRY_TRANSCRIPT.len();
    let poll = f.get(&format!("{page}/2?at={at}")).await.body;
    assert!(poll.contains("transcript restarted"), "{poll}");
    assert!(poll.contains("/1?at=0"), "{poll}");
    assert!(poll.contains(r#"hx-trigger="load""#), "{poll}");
    assert!(
        !poll.contains("queued") && !poll.contains("live · running"),
        "{poll}"
    );
}

/// What `mixed` made: a run of PR 7 with a draft in each state Accept all
/// meets, named for the state each is in.
struct Mixed {
    run: i64,
    summary: i64,
    edited: i64,
    flagged: i64,
    dismissed: i64,
    accepted: i64,
    rejected: i64,
    posted: i64,
}

impl Mixed {
    fn all(&self) -> [i64; 7] {
        [
            self.summary,
            self.edited,
            self.flagged,
            self.dismissed,
            self.accepted,
            self.rejected,
            self.posted,
        ]
    }
}

/// A later run of PR 7, as a review that found nothing new leaves it: its
/// pending summary, a pending comment you edited, one the agent flags
/// obsolete, one it dismissed, and comments accepted, rejected and posted.
fn mixed(f: &Fixture) -> Mixed {
    let mut store = f.dashboard.app.store();
    let request = |head: &str, trigger| ReviewRequest {
        key: key(7),
        author: "alice".into(),
        profile: "default".into(),
        head_sha: head.into(),
        base_sha: "base".into(),
        trigger,
    };
    let result = |comments, verdict, resumed_from| ReviewResult {
        summary: "Only a rebase.".into(),
        summary_note: None,
        verdict,
        comments,
        session_id: Some("sess-mixed".into()),
        transcript_path: "t".into(),
        resumed_from,
    };
    let first = store
        .queue_review(&request("head7b", ReviewTrigger::Requested))
        .unwrap()
        .unwrap()
        .id;
    store.claim_run(first).unwrap();
    let comments = (1..=6)
        .map(|i| comment("src/lib.rs", 3, Side::Right, &format!("Remark {i}."), false))
        .collect();
    store
        .finish_review(first, &result(comments, Verdict::Comment, None))
        .unwrap();
    let before = store.draft_rows(first).unwrap();
    // Yours, so the agent's dismissal of it only flags it.
    store.edit_draft(before[3].id, "My own wording.").unwrap();

    let run = store
        .queue_review(&request(
            "head7c",
            ReviewTrigger::Push {
                from_sha: "head7b".into(),
            },
        ))
        .unwrap()
        .unwrap()
        .id;
    store.claim_run(run).unwrap();
    let carried: Vec<Carried> = before
        .iter()
        .map(|d| Carried {
            draft: d.id,
            start_line: d.start_line,
            line: d.line,
            unanchored: d.unanchored,
        })
        .collect();
    let dismissal = |draft: &sanic_store::DraftRow, reason: &str| Dismissal {
        id: draft.id,
        reason: reason.into(),
    };
    store
        .finish_no_update(
            run,
            &result(vec![], Verdict::None, Some(first)),
            &carried,
            &[
                dismissal(&before[3], "Fixed upstream."),
                dismissal(&before[4], "Resolved in the thread."),
            ],
        )
        .unwrap();
    let copies = store.draft_rows(run).unwrap();
    let copy = |i: usize| {
        copies
            .iter()
            .find(|d| d.based_on == Some(before[i].id))
            .map(|d| d.id)
            .unwrap()
    };
    let mixed = Mixed {
        run,
        summary: copy(0),
        edited: copy(1),
        flagged: copy(3),
        dismissed: copy(4),
        accepted: copy(5),
        rejected: copy(6),
        posted: copy(2),
    };
    store.edit_draft(mixed.edited, "Wording of mine.").unwrap();
    store
        .set_draft_status(mixed.accepted, DraftStatus::Accepted)
        .unwrap();
    store
        .set_draft_status(mixed.rejected, DraftStatus::Rejected)
        .unwrap();
    store
        .set_draft_status(mixed.posted, DraftStatus::Accepted)
        .unwrap();
    store.mark_posted(&[mixed.posted]).unwrap();
    mixed
}

impl Fixture {
    /// Draft `id`'s status, from the store.
    fn draft_status(&self, id: i64) -> String {
        self.store().draft_row(id).unwrap().unwrap().status
    }

    /// Fails the test if anything reaches GitHub while it's held.
    async fn expecting_no_github(&self) -> wiremock::MockGuard {
        Mock::given(any())
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .named("GitHub, for Accept all")
            .mount_as_scoped(&self.github)
            .await
    }
}

fn accept_all_uri(run: i64) -> String {
    format!("/pr/org/repo/7/runs/{run}/accept-all")
}

fn location(reply: &Reply) -> &str {
    reply.headers[header::LOCATION].to_str().unwrap()
}

#[tokio::test]
async fn review_by_url_fetches_an_untracked_pr_and_shows_the_confirm_card() {
    let f = fixture(false).await;
    f.fetchable(untracked(30), Some(vec![]));
    f.fetchable(untracked(31), Some(vec![]));
    // The lists don't have it, and its card isn't there to open.
    assert_eq!(
        f.get("/pr/org/repo/30/review-now").await.status,
        StatusCode::NOT_FOUND
    );

    for (input, number) in [
        ("https://github.com/org/repo/pull/30", 30),
        ("  org/repo#31 ", 31),
    ] {
        let reply = f.review_any(input).await;
        assert_eq!(
            reply.status,
            StatusCode::SEE_OTHER,
            "{input}: {}",
            reply.body
        );
        let card = location(&reply).to_owned();
        assert_eq!(card, format!("/pr/org/repo/{number}/review-now"));
        let card = f.get(&card).await;
        assert_eq!(card.status, StatusCode::OK, "{}", card.body);
        assert!(
            card.body.contains("<h1>Review this PR now?</h1>"),
            "{}",
            card.body
        );
        assert!(card.body.contains("Review it"), "{}", card.body);
        // Its head is checked, with nothing found.
        assert!(!card.body.contains("claudehold"), "{}", card.body);
        assert!(!card.body.contains("claudewait"), "{}", card.body);
    }
    assert_eq!(f.tracked(), [key(30), key(31)]);
    // It's on the lists now, though quiet since before the window.
    let index = f.get("/").await.body;
    assert!(index.contains("/pr/org/repo/30"), "{index}");
    // The dashboard starts and queues nothing itself: what serve queues for
    // an added PR is its scheduler's to decide.
    assert!(f.serve.started.lock().unwrap().is_empty());
    assert!(f.store().queued_reviews().unwrap().is_empty());
}

#[tokio::test]
async fn review_by_url_holds_a_pr_whose_commits_touch_claude() {
    let f = fixture(false).await;
    f.fetchable(
        untracked(30),
        Some(vec![Finding::Path(".claude/skills/x/SKILL.md".into())]),
    );
    // Even with local confirms off, a held PR's card asks.
    f.confirm_local_actions(false);
    let reply = f.review_any("org/repo#30").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let card = f.get(location(&reply)).await.body;
    assert!(card.contains(r#"class="claudehold""#), "{card}");
    assert!(
        card.contains("<code>.claude/skills/x/SKILL.md</code>"),
        "{card}"
    );
    assert!(
        card.contains("held for its <code>.claude</code> changes"),
        "{card}"
    );
    assert!(!confirm_tag(&card).contains("data-direct"), "{card}");
    assert!(f.serve.started.lock().unwrap().is_empty());
}

/// A PR the lists still poll, whose request was withdrawn after its queued
/// review was held, isn't a review you owe: adding it by URL pins it, so
/// it is again, and its card offers to start a review rather than saying
/// there's nothing to start.
#[tokio::test]
async fn review_by_url_pins_a_polled_pr_you_no_longer_owe() {
    let f = fixture(false).await;
    let requested = snapshot(30, "dave", "Withdrawn");
    let withdrawn = PrSnapshot {
        review_requested: false,
        ..requested.clone()
    };
    {
        let mut store = f.store();
        store
            .record_whole(&requested, "me", "default", &[])
            .unwrap();
        let request = store.review_request(&key(30)).unwrap().unwrap();
        store.queue_review(&request).unwrap().unwrap();
        store
            .record_whole(&withdrawn, "me", "default", &[])
            .unwrap();
        assert_eq!(store.supersede_stale_reviews("me", None).unwrap().len(), 1);
        assert!(store.owed_review(&key(30), "me").unwrap().is_none());
    }
    f.fetchable(withdrawn, Some(vec![]));
    let reply = f.review_any("org/repo#30").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(f.tracked(), [key(30)]);
    let card = f.get(location(&reply)).await.body;
    assert!(card.contains("<h1>Review this PR now?</h1>"), "{card}");
    assert!(
        card.contains("No review of it is queued or on its way."),
        "{card}"
    );
    assert!(!card.contains("replaced"), "{card}");
    // Owed and polled now, it goes straight to its card.
    assert_eq!(
        location(&f.review_any("org/repo#30").await),
        "/pr/org/repo/30/review-now"
    );
    assert_eq!(f.tracked(), [key(30)]);

    // With every pin taken, a polled PR you don't owe still opens its card.
    let other = PrSnapshot {
        review_requested: false,
        ..snapshot(31, "dave", "Not requested")
    };
    f.store()
        .record_whole(&other, "me", "default", &[])
        .unwrap();
    *f.serve.track_answer.lock().unwrap() = Some(Tracked::Full);
    let reply = f.review_any("org/repo#31").await;
    assert_eq!(location(&reply), "/pr/org/repo/31/review-now");
    assert_eq!(f.tracked(), [key(30), key(31)]);
    // So it does under a rate limit, as before the pin was asked for.
    *f.serve.track_answer.lock().unwrap() = Some(Tracked::RateLimited(Duration::from_secs(5)));
    let reply = f.review_any("org/repo#31").await;
    assert_eq!(location(&reply), "/pr/org/repo/31/review-now");
    assert_eq!(f.tracked(), [key(30), key(31), key(31)]);
    // An archived one can't be pinned, so it isn't fetched at all.
    f.store().set_archived(&key(31), true, "me").unwrap();
    let reply = f.review_any("org/repo#31").await;
    assert_eq!(location(&reply), "/pr/org/repo/31/review-now");
    assert_eq!(f.tracked(), [key(30), key(31), key(31)]);
}

#[tokio::test]
async fn review_by_url_without_a_check_fails_closed() {
    let f = fixture(false).await;
    // The check hasn't run, as when `track` gives up waiting for it.
    f.fetchable(untracked(30), None);
    f.confirm_local_actions(false);
    let reply = f.review_any("org/repo#30").await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    let card = f.get(location(&reply)).await.body;
    // Nothing is queued to wait for the check, so the card says nothing of
    // one.
    assert!(!card.contains("claudewait"), "{card}");
    assert!(
        !card.contains("waiting until its head is checked"),
        "{card}"
    );
    // Not a pass: no start without the card, and nothing started.
    assert!(!confirm_tag(&card).contains("data-direct"), "{card}");
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_by_url_refuses_other_hosts_and_junk() {
    let f = fixture(false).await;
    f.fetchable(untracked(30), Some(vec![]));
    let before = f.store().tracked_prs().unwrap();
    let long = format!("org/repo#{}", "1".repeat(600));
    for input in [
        "http://github.com/org/repo/pull/30",
        "https://gitlab.com/org/repo/pull/30",
        "https://github.com.evil.example/org/repo/pull/30",
        "https://x@github.com/org/repo/pull/30",
        "https://github.com@evil.example/org/repo/pull/30",
        "https://github.com:443/org/repo/pull/30",
        "github.com/org/repo/pull/30",
        "https://github.com/org/repo/issues/30",
        "https://github.com/org/repo/pull/0",
        "../x#30",
        "org/..#30",
        "org/repo%2f..#30",
        "org/repo#",
        "org/repo#30 and more",
        "javascript:alert(1)",
        "",
        long.as_str(),
    ] {
        let reply = f.review_any(input).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{input}");
        assert!(
            reply.body.contains("only github.com PRs"),
            "{input}: {}",
            reply.body
        );
    }
    // No `pr` field at all.
    let reply = f.post("/review-any", &[]).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(f.tracked().is_empty());
    assert_eq!(f.store().tracked_prs().unwrap(), before);
}

#[tokio::test]
async fn review_by_url_on_a_tracked_pr_goes_straight_to_its_card() {
    let f = fixture(false).await;
    let before = f.get("/pr/org/repo/8/review-now").await;
    assert_eq!(before.status, StatusCode::OK);
    let reply = f
        .review_any("https://github.com/org/repo/pull/8/files")
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(location(&reply), "/pr/org/repo/8/review-now");
    let after = f.get(location(&reply)).await;
    assert_eq!(after.body, before.body);
    // Not fetched, not pinned, nothing started.
    assert!(f.tracked().is_empty());
    assert!(f.store().pinned_prs().unwrap().is_empty());
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_by_url_refuses_what_serve_refuses() {
    let f = fixture(false).await;
    f.fetchable(untracked(30), Some(vec![]));
    let cases = [
        (
            Tracked::NotOpen,
            "closed, merged, or not visible with your token",
        ),
        (
            Tracked::NoProfile,
            "no profile in your config covers org/repo",
        ),
        (
            Tracked::Full,
            "you're tracking 20 PRs by URL already: post or archive one first",
        ),
        (
            Tracked::RateLimited(Duration::from_secs(42)),
            "GitHub rate limit; try again in 42 s",
        ),
    ];
    for (answer, why) in cases {
        *f.serve.track_answer.lock().unwrap() = Some(answer);
        let reply = f.review_any("org/repo#30").await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{answer:?}");
        assert!(reply.body.contains(why), "{answer:?}: {}", reply.body);
    }
    assert_eq!(f.tracked().len(), 4);
    assert!(f.store().pinned_prs().unwrap().is_empty());
    assert!(f.store().pr_summary(&key(30)).unwrap().is_none());
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_by_url_needs_the_token() {
    let f = fixture(false).await;
    f.fetchable(untracked(30), Some(vec![]));
    let body = |fields: &[(&str, &str)]| encode(fields);
    let pr = ("pr", "org/repo#30");
    let tokenless = form("/review-any").body(body(&[pr])).unwrap();
    assert_eq!(f.send(tokenless).await.status, StatusCode::FORBIDDEN);
    let wrong = form("/review-any")
        .body(body(&[pr, ("csrf", "not-the-token")]))
        .unwrap();
    assert_eq!(f.send(wrong).await.status, StatusCode::FORBIDDEN);
    let token = f.token();
    let fields = [pr, ("csrf", token.as_str())];
    for (origin, site) in [
        ("https://evil.example", "same-origin"),
        (&format!("http://{HOST}"), "cross-site"),
    ] {
        let req = Request::post("/review-any")
            .header(header::HOST, HOST)
            .header(header::ORIGIN, origin)
            .header("sec-fetch-site", site)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body(&fields))
            .unwrap();
        assert_eq!(
            f.send(req).await.status,
            StatusCode::FORBIDDEN,
            "{origin} {site}"
        );
    }
    // A GET acts on nothing.
    let get = f.get("/review-any").await;
    assert_eq!(get.status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(f.tracked().is_empty());
    assert!(f.store().pr_summary(&key(30)).unwrap().is_none());
}

#[tokio::test]
async fn accept_all_accepts_only_pending_drafts() {
    let f = fixture(false).await;
    let guard = f.expecting_no_github().await;
    let m = mixed(&f);
    let states = |f: &Fixture| m.all().map(|id| f.draft_status(id));
    assert_eq!(
        states(&f),
        [
            "pending",
            "pending",
            "pending",
            "dismissed",
            "accepted",
            "rejected",
            "posted"
        ]
    );

    let reply = f.post(&accept_all_uri(m.run), &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    // Exactly the summary and the edited comment, in id order.
    assert_eq!(
        location(&reply),
        format!(
            "/pr/org/repo/7?run={}&accepted={},{}",
            m.run, m.summary, m.edited
        )
    );
    assert_eq!(
        states(&f),
        [
            "accepted",
            "accepted",
            // The agent no longer stands behind it, so it's left to you.
            "pending",
            "dismissed",
            "accepted",
            "rejected",
            "posted"
        ]
    );
    // Your edit is as it was.
    let edited = f.store().draft_row(m.edited).unwrap().unwrap();
    assert_eq!(edited.body(), "Wording of mine.");
    assert_eq!(edited.choice, None);

    // Nothing is pending that it could take now.
    let again = f.post(&accept_all_uri(m.run), &[]).await;
    assert_eq!(
        location(&again),
        format!("/pr/org/repo/7?run={}&accepted=", m.run)
    );
    drop(guard);
    assert!(f.github.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn accept_all_posts_an_overlapping_draft_separately() {
    let f = fixture(false).await;
    let guard = f.expecting_no_github().await;
    let mut snap = fixture_prs().remove(0);
    snap.threads
        .push(review_thread("t-over", "src/lib.rs", Some(3), "bob", "hm"));
    f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    let uri = format!("/pr/org/repo/7?run={}", f.run);
    let page = f.get(&uri).await.body;
    assert!(page.contains("overlaps an existing thread"), "{page}");
    assert!(page.contains("Post separately"), "{page}");

    let reply = f.post(&accept_all_uri(f.run), &[]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    for id in f.drafts {
        let draft = f.store().draft_row(id).unwrap().unwrap();
        assert_eq!(draft.status, "accepted");
        // Neither a reply nor a thumbs-up: the agent's comment, as drafted.
        assert_eq!(draft.choice, None);
    }
    // The summary and the inline comment are in what Submit would preview.
    let preview = f
        .get(&format!(
            "/pr/org/repo/7/runs/{}/preview?event=COMMENT",
            f.run
        ))
        .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    assert!(preview.body.contains("Why `m`?"), "{}", preview.body);
    drop(guard);
    assert!(f.github.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn accept_all_needs_the_token_and_the_dashboards_own_origin() {
    let f = fixture(false).await;
    let guard = f.expecting_no_github().await;
    let token = f.token();
    let refused = |reply: Reply| {
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    };
    let ids = f.drafts.map(|id| id.to_string()).join(",");
    for uri in [
        accept_all_uri(f.run),
        format!("{}/undo", accept_all_uri(f.run)),
    ] {
        let fields = [("ids", ids.as_str())];
        refused(f.send(form(&uri).body(encode(&fields)).unwrap()).await);
        let wrong = [("ids", ids.as_str()), ("csrf", "0000")];
        refused(f.send(form(&uri).body(encode(&wrong)).unwrap()).await);
        let good = [("ids", ids.as_str()), ("csrf", token.as_str())];
        let cross_origin = Request::post(&uri)
            .header(header::HOST, HOST)
            .header(header::ORIGIN, "https://evil.example")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        refused(f.send(cross_origin.body(encode(&good)).unwrap()).await);
        let cross_site = Request::post(&uri)
            .header(header::HOST, HOST)
            .header("sec-fetch-site", "cross-site")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        refused(f.send(cross_site.body(encode(&good)).unwrap()).await);
        let other_port = Request::post(&uri)
            .header(header::HOST, HOST)
            .header(header::ORIGIN, "http://127.0.0.1:8080")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        refused(f.send(other_port.body(encode(&good)).unwrap()).await);
    }
    for i in 0..3 {
        assert_eq!(f.status(i), "pending");
    }
    // The link a page could be made to show is only words: it changes nothing.
    let page = f
        .get(&format!(
            "/pr/org/repo/7?run={}&accepted={ids}&unaccepted=3",
            f.run
        ))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    for i in 0..3 {
        assert_eq!(f.status(i), "pending");
    }
    drop(guard);
    assert!(f.github.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn accept_all_is_hidden_without_pending_drafts() {
    let f = fixture(false).await;
    let uri = format!("/pr/org/repo/7?run={}", f.run);
    let page = f.get(&uri).await.body;
    assert!(
        page.contains("Accept all (<span data-accept-count>3</span>)"),
        "{page}"
    );
    assert!(page.contains(r#"id="accept-all""#), "{page}");

    // Rejecting every draft leaves nothing to accept. Its button keeps its
    // room, so the ones under it stay where they are.
    let hidden = r#"<button class="btn gone" id="accept-all""#;
    let shown = r#"<button class="btn" id="accept-all""#;
    assert!(page.contains(shown), "{page}");
    for id in f.drafts {
        f.post(&format!("/drafts/{id}/status"), &[("status", "rejected")])
            .await;
    }
    let page = f.get(&uri).await.body;
    assert!(page.contains(hidden), "{page}");
    // One put back to pending brings it back.
    f.post(
        &format!("/drafts/{}/status", f.drafts[1]),
        &[("status", "pending")],
    )
    .await;
    let page = f.get(&uri).await.body;
    assert!(
        page.contains("Accept all (<span data-accept-count>1</span>)"),
        "{page}"
    );

    // Only a draft the agent flags obsolete is pending: it's not taken.
    let m = mixed(&f);
    let uri = format!("/pr/org/repo/7?run={}", m.run);
    assert!(f.get(&uri).await.body.contains("data-accept-count>2<"));
    f.post(&accept_all_uri(m.run), &[]).await;
    assert_eq!(f.draft_status(m.flagged), "pending");
    let page = f.get(&uri).await.body;
    assert!(page.contains(hidden), "{page}");
    assert!(page.contains("probably obsolete"), "{page}");
}

/// Your review's first button as the page has it without the script: it
/// accepts what Accept all would, then previews.
#[tokio::test]
async fn accept_and_preview_accepts_what_accept_all_would() {
    let f = fixture(false).await;
    let guard = f.expecting_no_github().await;
    let m = mixed(&f);
    let page = f.get(&format!("/pr/org/repo/7?run={}", m.run)).await.body;
    assert!(
        page.contains(
            r#"<button class="btn primary" id="preview" type="submit" name="accept" value="all"><span class="w">Accept 2 and preview</span>"#
        ),
        "{page}"
    );
    let form = format!("/pr/org/repo/7/runs/{}/preview", m.run);
    // The other button leaves the undecided as they are.
    let accepted = || {
        let store = f.dashboard.app.store();
        let rows = store.draft_rows(m.run).unwrap();
        rows.iter().filter(|d| d.status == "accepted").count()
    };
    let before = accepted();
    f.post(&form, &[("event", "COMMENT")]).await;
    assert_eq!(accepted(), before);

    let reply = f
        .post(&form, &[("event", "COMMENT"), ("accept", "all")])
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(location(&reply), format!("{form}?event=COMMENT"));
    assert_eq!(accepted(), before + 2);
    assert_eq!(f.draft_status(m.flagged), "pending");
    let page = f.get(&format!("/pr/org/repo/7?run={}", m.run)).await.body;
    assert!(page.contains(r#"<span class="w">Preview</span>"#), "{page}");

    // Another PR's run isn't this one's to accept.
    let elsewhere = format!("/pr/org/repo/8/runs/{}/preview", f.run);
    let reply = f
        .post(&elsewhere, &[("event", "COMMENT"), ("accept", "all")])
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    assert_eq!(f.status(0), "pending");
    drop(guard);
}

/// Accepting on the way to the preview is no pick of a verdict: the form's
/// own is the one that's previewed, and Approve still needs its pick.
#[tokio::test]
async fn accept_and_preview_keeps_the_forms_verdict() {
    let f = fixture(false).await;
    let form = format!("/pr/org/repo/7/runs/{}/preview", f.run);
    let reply = f
        .post(&form, &[("event", "APPROVE"), ("accept", "all")])
        .await;
    let to = location(&reply).to_owned();
    assert!(to.contains("event=APPROVE&pick="), "{to}");
    let preview = f.get(&to).await.body;
    assert!(preview.contains(">Approve this PR<"), "{preview}");
    let unpicked = f.get(&f.preview_uri("APPROVE")).await;
    assert_eq!(unpicked.status, StatusCode::CONFLICT, "{}", unpicked.body);
}

/// Each verdict's button says what it does, in the preview and, for the
/// script, on the PR's page.
#[tokio::test]
async fn the_post_button_says_the_verdict() {
    let f = fixture(false).await;
    accept_all(&f).await;
    let page = f.get("/pr/org/repo/7").await.body;
    for (event, says) in [
        ("COMMENT", "Post comments"),
        ("APPROVE", "Approve this PR"),
        ("REQUEST_CHANGES", "Post, requesting changes"),
    ] {
        let preview = f.get(&f.picked_preview_uri(event).await).await.body;
        assert!(
            preview.contains(&format!(
                r#"<button class="btn go" type="submit">{says}<span class="k">y</span>"#
            )),
            "{event}: {preview}"
        );
        assert!(
            page.contains(&format!(r#"data-post="{says}""#)),
            "{event}: {page}"
        );
    }
}

/// The part of the script from `from` to the end of the function there.
fn script_fn<'a>(script: &'a str, from: &str) -> &'a str {
    let rest = &script[position(script, from)..];
    &rest[..position(rest, "\n  }\n")]
}

/// Whatever presses for it, a review is sent by one handler: once, never
/// while its preview loads or waits, nor as it lands under a double press.
#[tokio::test]
async fn the_script_posts_only_a_preview_that_has_settled() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let send = script_fn(&script, "function sendReview(e)");
    for check in [
        r##"if (!form.matches("#submitpreview #confirm")) return;"##,
        "preview.loading ||",
        "waits ||",
        "Date.now() - preview.at < SETTLE_MS ||",
        "picked.value !== form.elements.event.value",
        "spend(form)",
        "e.preventDefault();",
    ] {
        assert!(send.contains(check), "{check}: {send}");
    }
    assert!(script.contains(r#"document.addEventListener("submit", sendReview);"#));
    // Another verdict's preview takes the last one's form away at once, and
    // only the last asked for shows.
    let ask = script_fn(&script, "function askPreview(url, data)");
    assert!(ask.contains("if (form) form.remove();"), "{ask}");
    assert!(
        ask.contains("if (ask !== preview.ask || otherRun(run)) return;"),
        "{ask}"
    );
    // Each new job of the button starts the wait over.
    for name in [
        "function showPreview(fresh)",
        "function closePreview(anyway)",
    ] {
        let part = script_fn(&script, name);
        assert!(part.contains("preview.at = shown = Date.now();"), "{part}");
    }
    // So does a card whose comments have loaded, as it's swapped in and not
    // once it settles, on its own page as on the PR's.
    let loaded = &script[position(&script, "// A card that waited for the comments")..];
    let loaded = &loaded[..position(loaded, "\n  });\n")];
    for part in [
        r#"addEventListener("htmx:afterSwap""#,
        r##"matches("#submitpreview, #revisecard")"##,
        "if (button && !button.disabled) preview.at = shown = Date.now();",
    ] {
        assert!(loaded.contains(part), "{part}: {loaded}");
    }
    // A press held down, or as the page opens, does nothing.
    let keys = &script[position(&script, "// Ctrl/Cmd-Enter sends whatever you're in")..];
    let keys = &keys[..position(keys, "// Keys typed into a box act on nothing")];
    assert!(
        keys.contains("if (e.repeat || Date.now() - shown < SETTLE_MS) return;"),
        "{keys}"
    );
    // A box never posts one, and a review has no box.
    let boxes = script_fn(&script, "function sendBox(box)");
    assert!(
        boxes.contains(r##"form.closest("#submitpreview")"##),
        "{boxes}"
    );
}

/// What you do to the drafts while a preview loads counts: it opens only
/// once that's saved, of the text, the verdict and the run then on the page.
#[tokio::test]
async fn the_script_opens_no_preview_older_than_the_page() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let ask = script_fn(&script, "function askPreview(url, data)");
    let shows = position(ask, "showPreview(fresh);");
    for check in [
        "whenAnswered(() => done(text))",
        "otherRun(run)",
        "if (textLeft()) {",
        ".value !== event) {",
        "if (asks !== asked) {",
    ] {
        assert!(position(ask, check) < shows, "{check}: {ask}");
    }
    // Accept all isn't sent for a run that's come up meanwhile either.
    let start = script_fn(&script, "function startPreview(accept)");
    assert_eq!(start.matches("|| otherRun(run)) return;").count(), 2);
    // Nor is the page redrawn under a preview, or one coming.
    let busy = script_fn(&script, "function midEdit(main)");
    assert!(
        busy.contains("return preview.loading || Boolean(previewPart()) ||"),
        "{busy}"
    );
}

/// A notice that stays until the next key outlasts those that get to its
/// link and press it.
#[tokio::test]
async fn the_keys_to_a_notices_link_keep_the_notice() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let dismiss = script_fn(&script, "function dismissSticky(e)");
    let hides = position(dismiss, "notice.hidden = true;");
    for keep in [
        "if (/^(Shift|Control|Alt|Meta)$/.test(e.key)) return;",
        r#"if (link && e.key === (notice.contains(e.target) ? "Enter" : "Tab")) return;"#,
    ] {
        assert!(position(dismiss, keep) < hides, "{keep}: {dismiss}");
    }
    // Tab goes to it before it goes to the index's other list.
    let tab = &script[position(&script, r#"case "Tab": {"#)..];
    assert!(position(tab, "link.focus();") < position(tab, "setTab("));
}

/// The script's first step is Accept all's own form, so it accepts what that
/// does, with its Undo, and stops at text of yours that isn't saved.
#[tokio::test]
async fn the_scripts_first_step_is_accept_all() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let start = script_fn(&script, "function startPreview(accept)");
    assert!(
        start.contains(r#"document.getElementById("accept-all-form").requestSubmit();"#),
        "{start}"
    );
    assert!(start.contains("forEach(saveFirst)"), "{start}");
    assert!(
        start.contains("if (textLeft() || (accept && acceptable().length > 0)) closePreview();"),
        "{start}"
    );
    // The form is there though nothing's left, for a draft you undo.
    for id in f.drafts {
        f.post(&format!("/drafts/{id}/status"), &[("status", "rejected")])
            .await;
    }
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains(r#"<form id="accept-all-form""#), "{page}");
    // In a draft's box it accepts by the button, which waits for the save.
    let save = script_fn(&script, "function saveAndAccept(box)");
    assert!(position(save, "box.blur();") < position(save, "button.click();"));
    assert!(save.contains(r#"if (card.matches(".clash")) {"#), "{save}");
}

/// Only a post with nothing left to see goes on to the list, whose link to
/// the review is GitHub's.
#[tokio::test]
async fn the_script_leaves_a_whole_post_for_the_list() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let leave = script_fn(&script, "function leavePosted()");
    assert!(
        leave.contains(r#"const posted = document.getElementById("posted");"#),
        "{leave}"
    );
    assert!(
        leave.contains("window.location.replace(listLink().href);"),
        "{leave}"
    );
    let say = script_fn(&script, "function sayPosted()");
    assert!(say.contains(r"/^https:\/\//.test(posted.review)"), "{say}");
    assert!(say.contains("link.textContent ="), "{say}");
    assert!(!say.contains("innerHTML"), "{say}");
}

#[tokio::test]
async fn accept_all_says_how_many_and_undo_puts_them_back() {
    let f = fixture(false).await;
    let guard = f.expecting_no_github().await;
    let m = mixed(&f);
    // Accepted before, and in another run: neither is Undo's.
    f.post(
        &format!("/drafts/{}/status", f.drafts[0]),
        &[("status", "accepted")],
    )
    .await;
    let other_run = f.post(&accept_all_uri(m.run), &[]).await;
    assert_eq!(other_run.status, StatusCode::SEE_OTHER);

    let reply = f.post(&accept_all_uri(f.run), &[]).await;
    let back = location(&reply).to_owned();
    assert_eq!(
        back,
        format!(
            "/pr/org/repo/7?run={}&accepted={},{}",
            f.run, f.drafts[1], f.drafts[2]
        )
    );
    let page = f.get(&back).await;
    assert!(page.body.contains("Accepted 2 drafts."), "{}", page.body);
    let undo = format!("{}/undo", accept_all_uri(f.run));
    assert!(page.body.contains(&undo), "{}", page.body);
    assert_eq!(
        hidden_value(&page.body, "ids"),
        format!("{},{}", f.drafts[1], f.drafts[2])
    );

    // Another run's draft in the list is left as it is.
    let ids = format!("{},{},{}", f.drafts[1], f.drafts[2], m.edited);
    let undone = f.post(&undo, &[("ids", &ids)]).await;
    assert_eq!(undone.status, StatusCode::SEE_OTHER, "{}", undone.body);
    assert_eq!(
        location(&undone),
        format!("/pr/org/repo/7?run={}&unaccepted=2", f.run)
    );
    assert_eq!(f.status(0), "accepted");
    assert_eq!(f.status(1), "pending");
    assert_eq!(f.status(2), "pending");
    assert_eq!(f.draft_status(m.edited), "accepted");
    let page = f.get(location(&undone)).await.body;
    assert!(page.contains("Put 2 drafts back to pending."), "{page}");
    assert!(!page.contains(&undo), "{page}");

    // A link naming another run's draft claims nothing of this run's.
    let claimed = format!("/pr/org/repo/7?run={}&accepted={}", f.run, m.edited);
    let page = f.get(&claimed).await.body;
    assert!(page.contains("Nothing to accept."), "{page}");
    assert!(!page.contains(&undo), "{page}");
    // And what isn't a list of ids says nothing.
    let page = f
        .get(&format!("/pr/org/repo/7?run={}&accepted=x", f.run))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("accept-note"), "{}", page.body);
    let bad = f.post(&undo, &[("ids", "1,x")]).await;
    assert_eq!(bad.status, StatusCode::CONFLICT);

    // A draft decided since is no longer Undo's to move.
    f.post(
        &format!("/drafts/{}/status", f.drafts[1]),
        &[("status", "accepted")],
    )
    .await;
    f.post(
        &format!("/drafts/{}/status", f.drafts[1]),
        &[("status", "rejected")],
    )
    .await;
    let ids = format!("{}", f.drafts[1]);
    let reply = f.post(&undo, &[("ids", &ids)]).await;
    assert!(location(&reply).ends_with("&unaccepted=0"));
    assert_eq!(f.status(1), "rejected");
    drop(guard);
    assert!(f.github.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn accept_all_refuses_a_run_of_another_pr() {
    let f = fixture(false).await;
    let failed = f.store().review_runs(&key(8)).unwrap()[0].id;
    for run in [failed, 9999] {
        let accept = f.post(&accept_all_uri(run), &[]).await;
        assert_eq!(accept.status, StatusCode::NOT_FOUND, "{}", accept.body);
        let undo = f
            .post(&format!("{}/undo", accept_all_uri(run)), &[("ids", "1")])
            .await;
        assert_eq!(undo.status, StatusCode::NOT_FOUND, "{}", undo.body);
    }
    // PR 8's own page is no place for a run of PR 7's.
    let elsewhere = format!("/pr/org/repo/8/runs/{}/accept-all", f.run);
    let reply = f.post(&elsewhere, &[]).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{}", reply.body);
    for i in 0..3 {
        assert_eq!(f.status(i), "pending");
    }
}

/// A page's main column: what's beside the sidebar.
fn main_column(page: &str) -> &str {
    let start = page.find(r#"<div class="prmain">"#).unwrap();
    &page[start..start + page[start..].find(r#"<aside class="prside">"#).unwrap()]
}

/// What a page shows only for a run with drafts to decide on.
const DRAFT_CONTROLS: [&str; 4] = [
    r#"id="review-bar""#,
    "accept-all",
    r#"name="event""#,
    "/preview\"",
];

#[tokio::test]
async fn the_pr_page_shows_the_newest_run_even_while_it_runs() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    let queued = f.get("/pr/org/repo/7").await.body;
    assert!(queued.contains("<dt>Run</dt><dd>2 of 2, "), "{queued}");
    assert!(
        queued.contains("is <span class=\"running\">queued</span>"),
        "{queued}"
    );
    f.store().claim_run(run).unwrap();

    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains("<dt>Run</dt><dd>2 of 2, "), "{page}");
    let main = main_column(&page);
    assert!(
        main.contains(r#"<section class="runpending" id="drafts">"#),
        "{main}"
    );
    assert!(
        main.contains("<span class=\"running\">running</span>"),
        "{main}"
    );
    assert!(
        main.contains(&format!(
            r#"<a href="/pr/org/repo/7/runs/{run}/output">Watch the output</a>"#
        )),
        "{main}"
    );
    assert!(
        main.contains(&format!(
            r#"The drafts of run 1, the latest that succeeded, are at <a href="/pr/org/repo/7?run={}">run 1</a>"#,
            f.run
        )),
        "{main}"
    );
    for control in DRAFT_CONTROLS {
        assert!(!page.contains(control), "{control}: {page}");
    }
    for draft in &f.drafts {
        assert!(!page.contains(&format!(r#"id="draft-{draft}""#)), "{page}");
    }
    // The tabs reach run 1's diff; Review has no count, as run 2 has no drafts yet.
    assert!(page.contains(r#"id="views""#), "{page}");
    assert!(
        page.contains(r#"data-view="drafts" role="tab" aria-selected="true">Review</a>"#),
        "{page}"
    );
    insta::assert_snapshot!(readable(&f, main));

    // The older run's drafts are one link away, with everything to act on them.
    let older = f.get(&format!("/pr/org/repo/7?run={}", f.run)).await.body;
    assert!(older.contains("<dt>Run</dt><dd>1 of 2, "), "{older}");
    assert!(!older.contains("runpending"), "{older}");
    // Both views say so, where nothing folds it.
    let latest = format!(r#"<a href="/pr/org/repo/7?run={run}">Show the latest</a>"#);
    let files = format!("/pr/org/repo/7?run={}&view=files", f.run);
    for older in [&older, &f.get(&files).await.body] {
        let header = &older[position(older, r#"<div class="prh">"#)..];
        let header = &header[..position(header, r#"<nav class="views""#)];
        assert!(header.contains("<b>Showing run 1 of 2</b>"), "{header}");
        assert!(header.contains(&latest), "{header}");
    }
    assert!(!page.contains("<b>Showing run"), "{page}");
    for draft in &f.drafts {
        assert!(older.contains(&format!(r#"id="draft-{draft}""#)), "{older}");
    }
    assert!(older.contains(r#"id="review-bar""#), "{older}");
}

#[tokio::test]
async fn a_queued_newest_run_shows_the_current_runs_diff_under_files_changed() {
    let f = fixture(false).await;
    push_pr7(&f, "newer");
    queue_pr7(&f, "newer");
    let page = f.get("/pr/org/repo/7?view=files").await.body;
    assert!(page.contains("<dt>Run</dt><dd>2 of 2, "), "{page}");
    let tabs = &page[page.find(r#"<nav class="views""#).unwrap()..];
    let tabs = &tabs[..tabs.find("</nav>").unwrap()];
    assert!(
        tabs.contains(r#"aria-selected="true">Files changed <span class="cnt">1</span>"#),
        "{tabs}"
    );
    // The diff is run 1's, with its drafts at their lines and its lazy
    // parts from its own routes.
    let view = files_view(&page);
    assert!(
        view.contains(&format!(
            r#"The diff <a href="/pr/org/repo/7?run={}">run 1</a>, the latest that succeeded, reviewed, at <code>head7</code>"#,
            f.run
        )),
        "{view}"
    );
    for draft in &f.drafts {
        assert!(view.contains(&format!(r#"id="draft-{draft}""#)), "{view}");
    }
    // The strip says the PR has moved on, to the head run 2 waits for.
    assert!(page.contains(r#"id="strip""#), "{page}");
    assert!(page.contains("Showing <code>head7</code>"), "{page}");
    // There's no Your review bar: that's at run 1's page.
    assert!(!page.contains(r#"id="review-bar""#), "{page}");
    assert!(!page.contains("runpending"), "{page}");

    // Under Review, the status panel, as before.
    let review = f.get("/pr/org/repo/7?view=drafts").await.body;
    assert!(main_column(&review).contains("runpending"), "{review}");
    assert!(review.contains(r#"id="views""#), "{review}");
    assert!(
        !review.contains(&format!(r#"id="draft-{}""#, f.drafts[0])),
        "{review}"
    );
}

#[tokio::test]
async fn a_failed_run_with_a_diff_shows_the_current_runs_under_files_changed() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    f.store().fail_run(run, "boom").unwrap();
    let dir = f.data.path().join("runs").join(run.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("pr.diff"), DIFF.replace("let m", "let k")).unwrap();

    // As for a queued run: run 1's diff, with its drafts, not run 2's own.
    let page = f.get("/pr/org/repo/7?view=files").await.body;
    let view = files_view(&page);
    assert!(
        view.contains(&format!(
            r#"The diff <a href="/pr/org/repo/7?run={}">run 1</a>, the latest that succeeded, reviewed, at <code>head7</code>"#,
            f.run
        )),
        "{view}"
    );
    assert!(!view.contains("</span> k <span"), "{view}");
    for draft in &f.drafts {
        assert!(view.contains(&format!(r#"id="draft-{draft}""#)), "{view}");
    }
}

#[tokio::test]
async fn a_failed_run_with_a_diff_shows_its_own_when_none_succeeded() {
    let f = fixture(false).await;
    // PR 8's only run failed, having written its diff first.
    let run = f.store().review_runs(&key(8)).unwrap()[0].id;
    let dir = f.data.path().join("runs").join(run.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("pr.diff"), DIFF.replace("let m", "let k")).unwrap();

    let page = f.get("/pr/org/repo/8?view=files").await.body;
    let view = files_view(&page);
    assert!(
        view.contains(&format!(
            r#"The diff <a href="/pr/org/repo/8?run={run}">run 1</a> was given, as no run that succeeded has one, at <code>head8</code>"#
        )),
        "{view}"
    );
    assert!(view.contains("</span> k <span"), "{view}");
    assert!(!view.contains(r#"id="draft-"#), "{view}");
}

/// The run log's box in a page, from its opening tag to the end of its placeholder.
fn run_log_of(page: &str) -> &str {
    let start = page.find(r#"<div class="runlog""#).expect("a run log");
    let end = page[start..].find("</div></div>").expect("its end");
    &page[start..start + end]
}

/// The fragment URL the run log's placeholder polls.
fn run_log_url(page: &str) -> String {
    let log = run_log_of(page);
    let tail = log.find(r#"class="tail"#).expect("a placeholder");
    let at = tail + log[tail..].find(r#"hx-get=""#).unwrap() + 8;
    log[at..at + log[at..].find('"').unwrap()].replace("&amp;", "&")
}

#[tokio::test]
async fn run_log_is_front_and_center_for_a_running_run() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    for running in [false, true] {
        if running {
            f.store().claim_run(run).unwrap();
        }
        let page = f.get("/pr/org/repo/7").await.body;
        let main = main_column(&page);
        let section = &main[main
            .find(r#"<section class="runpending" id="drafts">"#)
            .unwrap()..];
        let section = &section[..section.find("</section>").unwrap()];
        let status = section.find("Watch the output").unwrap();
        let log = section.find(r#"<div class="runlog""#).expect("a run log");
        let drafts = section.find("The drafts of run 1").unwrap();
        assert!(status < log && log < drafts, "{section}");
        assert!(!section.contains("<details"), "{section}");
        let log = run_log_of(section);
        for part in [
            r#"role="log""#,
            r#"aria-live="off""#,
            r#"tabindex="0""#,
            "data-follow-box",
            r#"<h2 class="session" id="session-1">Session 1</h2>"#,
            &format!(r#"hx-get="/pr/org/repo/7/runs/{run}/output/1?at=0&amp;box=1""#),
            r#"hx-trigger="load""#,
            r#"hx-swap="outerHTML""#,
            &format!(r#"<a href="/pr/org/repo/7/runs/{run}/output">open the output page</a>"#),
        ] {
            assert!(log.contains(part), "{part}: {log}");
        }
        assert!(
            section.contains(&format!(
                r#"<a href="/pr/org/repo/7/runs/{run}/output">Open on its own page</a>"#
            )),
            "{section}"
        );
    }
}

#[tokio::test]
async fn run_log_is_folded_for_a_finished_run() {
    let f = fixture(false).await;
    // A failed newest run: in the panel.
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    f.store().fail_run(run, "boom").unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    let main = main_column(&page);
    let section = &main[main.find(r#"<section class="runpending""#).unwrap()..];
    let section = &section[..section.find("</section>").unwrap()];
    let details = section
        .find(r#"<details class="runlog-wrap">"#)
        .expect("a fold");
    assert!(
        details < section.find(r#"<div class="runlog""#).unwrap(),
        "{section}"
    );
    let log = run_log_of(section);
    assert!(log.contains(r#"hx-trigger="intersect once""#), "{log}");
    assert!(!log.contains(r#"hx-trigger="load""#), "{log}");

    // A succeeded run: on the Review tab, after the drafts, before the threads.
    let page = f.get(&format!("/pr/org/repo/7?run={}", f.run)).await.body;
    let main = main_column(&page);
    let draft = main.rfind(r#"id="draft-"#).expect("drafts");
    let fold = main
        .find(r#"<details class="runlog-wrap">"#)
        .expect("a fold");
    assert!(draft < fold, "{main}");
    assert_eq!(main.matches("runlog-wrap").count(), 1, "{main}");
    assert!(
        run_log_of(&main[fold..]).contains(r#"hx-trigger="intersect once""#),
        "{main}"
    );
    assert!(
        !page[..page.find("<details class=\"runlog-wrap\">").unwrap()].contains("class=\"runlog\""),
        "{page}"
    );

    // The files view has no room for it.
    let files = f
        .get(&format!("/pr/org/repo/7?run={}&view=files", f.run))
        .await
        .body;
    assert!(files.contains(r#"id="views""#), "{files}");
    assert!(!files.contains("runlog"), "{files}");
}

#[tokio::test]
async fn run_log_polls_through_the_existing_fragment() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    let url = run_log_url(&f.get("/pr/org/repo/7").await.body);
    assert_eq!(
        url,
        format!("/pr/org/repo/7/runs/{run}/output/1?at=0&box=1")
    );

    // Before any transcript: the waiting tail, which polls.
    let waiting = f.get(&url).await.body;
    assert!(
        waiting.contains("waiting for the agent to start"),
        "{waiting}"
    );
    assert!(
        waiting.contains(r#"hx-trigger="sanic-change from:body, sanic-again""#),
        "{waiting}"
    );

    write_transcript(&run_dir(&f, run), None);
    let live = f.get(&url).await.body;
    assert!(live.contains("Final answer"), "{live}");
    assert!(
        live.contains(r#"hx-trigger="sanic-change from:body, sanic-again""#),
        "{live}"
    );
    assert!(
        live.contains(&format!(
            "/pr/org/repo/7/runs/{run}/output/1?at={}",
            TRANSCRIPT.len()
        )),
        "{live}"
    );

    finish(&f, run);
    // The box is about to be replaced, so it gets the end alone.
    let done = f.get(&url).await.body;
    assert!(done.contains("data-run-ended"), "{done}");
    assert!(!done.contains("Final answer"), "{done}");
    assert!(!done.contains("hx-trigger"), "{done}");

    // A queued run polls too, before it has started.
    let queued = queue_pr7(&f, "newest");
    let url = run_log_url(&f.get("/pr/org/repo/7").await.body);
    assert_eq!(
        url,
        format!("/pr/org/repo/7/runs/{queued}/output/1?at=0&box=1")
    );
    let tail = f.get(&url).await.body;
    assert!(
        tail.contains(r#"hx-trigger="sanic-change from:body, sanic-again""#),
        "{tail}"
    );
    assert!(tail.contains("queued"), "{tail}");
}

#[tokio::test]
async fn run_log_box_marks_the_end_of_its_run() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    let url = run_log_url(&f.get("/pr/org/repo/7").await.body);
    assert!(url.ends_with("?at=0&box=1"), "{url}");

    // Still going: the tail polls on, keeping the flag, and doesn't mark.
    let waiting = f.get(&url).await.body;
    assert!(
        waiting.contains("waiting for the agent to start"),
        "{waiting}"
    );
    assert!(waiting.contains("at=0&amp;box=1"), "{waiting}");
    assert!(!waiting.contains("data-run-ended"), "{waiting}");
    write_transcript(&run_dir(&f, run), None);
    let live = f.get(&url).await.body;
    assert!(
        live.contains(r#"hx-trigger="sanic-change from:body, sanic-again""#),
        "{live}"
    );
    assert!(
        live.contains(&format!("at={}&amp;box=1", TRANSCRIPT.len())),
        "{live}"
    );
    assert!(!live.contains("data-run-ended"), "{live}");

    // Ended: the marker, and nothing that polls.
    finish(&f, run);
    let done = f.get(&url).await.body;
    assert!(done.contains("data-run-ended"), "{done}");
    assert!(done.contains("run <span"), "{done}");
    assert!(done.contains("succeeded"), "{done}");
    assert!(!done.contains("hx-trigger"), "{done}");

    // A failed run says how.
    let failed = queue_pr7(&f, "newest");
    f.store().claim_run(failed).unwrap();
    let url = run_log_url(&f.get("/pr/org/repo/7").await.body);
    assert!(url.contains(&format!("/runs/{failed}/")), "{url}");
    f.store().fail_run(failed, "boom\nmore").unwrap();
    let bad = f.get(&url).await.body;
    assert!(bad.contains("data-run-ended"), "{bad}");
    assert!(bad.contains("boom"), "{bad}");
    assert!(!bad.contains("more"), "{bad}");
}

#[tokio::test]
async fn run_log_box_carries_its_flag_into_the_second_session() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    let dir = run_dir(&f, run);
    write_transcript(&dir, None);
    std::fs::write(dir.join("transcript.2.jsonl"), RETRY_TRANSCRIPT).unwrap();
    let url = run_log_url(&f.get("/pr/org/repo/7").await.body);
    let tail = f
        .get(&url.replace("at=0", &format!("at={}", TRANSCRIPT.len())))
        .await
        .body;
    assert!(tail.contains(r#"id="session-2""#), "{tail}");
    assert!(tail.contains("/output/2?at="), "{tail}");
    assert!(tail.contains("&amp;box=1"), "{tail}");
    assert!(!tail.contains("data-run-ended"), "{tail}");
}

#[tokio::test]
async fn output_page_tails_carry_no_end_marker() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    write_transcript(&run_dir(&f, run), None);
    let uri = output_uri(7, run);
    let page = f.get(&uri).await.body;
    assert!(!page.contains("box="), "{page}");
    let live = f.get(&format!("{uri}/1?at=0")).await.body;
    assert!(live.contains("hx-get"), "{live}");
    assert!(!live.contains("box="), "{live}");

    finish(&f, run);
    for body in [
        f.get(&uri).await.body,
        f.get(&format!("{uri}/1?at=0")).await.body,
    ] {
        assert!(body.contains("Final answer"), "{body}");
        assert!(body.contains(r#"<div class="tail done">"#), "{body}");
        assert!(!body.contains("data-run-ended"), "{body}");
    }
}

#[tokio::test]
async fn a_finished_runs_page_carries_no_live_box() {
    let f = fixture(false).await;
    let failed = queue_pr7(&f, "newer");
    f.store().claim_run(failed).unwrap();
    f.store().fail_run(failed, "boom").unwrap();
    for uri in [
        "/pr/org/repo/7".to_string(),
        format!("/pr/org/repo/7?run={}", f.run),
    ] {
        let page = f.get(&uri).await.body;
        assert!(page.contains("runlog-wrap"), "{uri}: {page}");
        assert!(!page.contains("box=1"), "{uri}: {page}");
        assert!(!page.contains("data-run-ended"), "{uri}: {page}");
    }
    let folded = run_log_url(&f.get("/pr/org/repo/7").await.body);
    assert!(!folded.contains("box"), "{folded}");
    let body = f.get(&folded).await.body;
    assert!(!body.contains("data-run-ended"), "{body}");
}

#[tokio::test]
async fn script_swaps_main_when_the_run_log_ends() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    for part in [
        "[data-run-ended]",
        r#"select: "main""#,
        r##"selectOOB: "#counts""##,
        r#""Show the results""#,
        // An error status swaps nothing, so it mustn't announce the end.
        "if (main.isConnected) return done();",
        // A refresh the server never answers says so.
        r#"if (flipping) say("The results didn't load"#,
    ] {
        assert!(script.contains(part), "{part}");
    }
    // Both a fresh load and the swap go to the remembered view.
    assert_eq!(script.matches("goRemembered();").count(), 2, "{script}");
}

#[tokio::test]
async fn the_script_rereads_the_drafts_when_you_go_back_to_them() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    for part in [
        // Kept whole, or loaded again from the browser's cache.
        r#"if (e.persisted || left || (opened && opened.type === "back_forward")) draftsAgain(e.persisted);"#,
        // Never the cached copy it's there to correct.
        r#"{ cache: "reload", credentials: "same-origin" }"#,
        r#"say("These drafts may be out of date"#,
        // Posted since: the threads and what's left to post differ too.
        r#"showResults(morePosted ? "Drafts here have been posted since""#,
    ] {
        assert!(script.contains(part), "{part}");
    }
}

#[tokio::test]
async fn the_script_saves_the_box_you_leave_the_page_from() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let (_, leaving) = script
        .split_once(r#"window.addEventListener("pagehide", function () {"#)
        .unwrap();
    let (leaving, _) = leaving.split_once("\n  });\n").unwrap();
    for part in [
        // Only what you've changed.
        "return form.elements.body.value !== form.elements.body.defaultValue;",
        "fetch(form.action, {",
        // With the text it was typed over, so it can't replace a newer one.
        "body: new URLSearchParams(new FormData(form)),",
        // Never over a draft you've yet to choose the text of.
        r#"if (form.closest(".dc.clash")) return;"#,
        // Kept for the next load, in case it's refused.
        "keepUnsaved(leftUnsaved().concat(left, unsent));",
        // With notes to the agent, but for one that was sent.
        r#"return form.elements.instruction.value !== "" && !form.dataset.landed;"#,
        // Or the browser drops it with the page.
        "keepalive: true,",
    ] {
        assert!(leaving.contains(part), "{part}");
    }

    // Text for a run this page doesn't show isn't dropped by loading it.
    assert!(script.contains("keepUnsaved(left.filter((edit) => !formOf(edit)));"));

    // What it sends is what the box's own form does.
    let page = f.get("/pr/org/repo/7").await.body;
    let edit = format!("/drafts/{}/edit", f.drafts[1]);
    assert!(
        page.contains(&format!(
            r#"<form class="edit" method="post" action="{edit}""#
        )),
        "{page}"
    );
}

/// The script is one function, so a second function of a name silently takes
/// the first's place everywhere: once, that turned every shortcut off while
/// the page held unsaved text.
#[tokio::test]
async fn no_two_of_the_scripts_functions_share_a_name() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let mut seen = std::collections::HashSet::new();
    for line in script.lines() {
        let Some(rest) = line.strip_prefix("  function ") else {
            continue;
        };
        let (name, _) = rest.split_once('(').unwrap();
        assert!(seen.insert(name), "two functions are named {name}");
    }
    assert!(seen.contains("inTextField"), "{seen:?}");
}

/// Accept, Accept all and a saved edit redraw a draft or the whole page:
/// what's typed there goes back in its box, or nothing is redrawn.
#[tokio::test]
async fn the_script_keeps_typed_text_over_a_redraw() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    for part in [
        r#"if (!target.matches(".dc, .dls, main") || !e.detail.shouldSwap) return;"#,
        "const kept = carryTyped(target, content);",
        "if (!kept) {\n      e.detail.shouldSwap = false;",
        "putTyped(kept, e.target, true);",
        // One that waited for a click to end, too.
        "if (target.isConnected) swapKeeping(target, content);",
        // Keys that would cancel a card you've typed in don't.
        "if (!keepsTyped(dialogPopup())) closeDialog();",
        // Nor does a refusal's own card take its place.
        "if (card && !refused) {",
        // The paste box's text is in its editor, not its hidden textarea.
        "root.querySelectorAll(EDITOR)).some((editor) => !isBlank(editor))",
        // Esc in the preview's group box isn't the paste box's.
        "if (!e.target.closest(EDITOR) && keepsTyped(card)) {",
        // A note sent from a form that was redrawn meanwhile was still sent.
        r#"if (f.getAttribute("action") === action) f.dataset.landed = "true";"#,
        // Review any PR's box, back on a page kept whole, isn't what it held
        // before you sent it from a later one.
        "if (kept !== null) reviewAny.value = kept;",
        // Decisions still waiting as you leave are sent then.
        "body: new URLSearchParams(ask.data),",
    ] {
        assert!(script.contains(part), "{part}");
    }
    // What it finds the boxes by: the note's form, and the edit's.
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains(r#"<textarea name="body""#), "{page}");
    assert!(page.contains(r#"<details class="revise""#), "{page}");
    assert!(page.contains(r#"<textarea name="instruction""#), "{page}");
}

#[tokio::test]
async fn run_log_page_reads_no_transcript() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    std::fs::write(
        run_dir(&f, run).join("transcript.jsonl"),
        concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"SENTINEL-7f3a"}]}}"#,
            "\n"
        ),
    )
    .unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains(r#"<div class="runlog""#), "{page}");
    assert!(!page.contains("SENTINEL-7f3a"), "{page}");
    let fragment = f.get(&run_log_url(&page)).await.body;
    assert!(fragment.contains("SENTINEL-7f3a"), "{fragment}");
}

#[tokio::test]
async fn a_failed_newest_run_shows_its_error_and_links_the_drafts_before_it() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    f.store().fail_run(run, "boom\nmore").unwrap();

    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains("<dt>Run</dt><dd>2 of 2, "), "{page}");
    let main = main_column(&page);
    assert!(main.contains("<span class=\"bad\">failed</span>"), "{main}");
    assert!(main.contains("so it has no drafts."), "{main}");
    assert!(main.contains(" boom "), "{main}");
    assert!(!main.contains("more"), "{main}");
    assert!(
        main.contains(&format!(
            r#"<a href="/pr/org/repo/7/runs/{run}/output">Output</a>"#
        )),
        "{main}"
    );
    assert!(
        main.contains(&format!(
            r#"<a href="/pr/org/repo/7?run={}">run 1</a>"#,
            f.run
        )),
        "{main}"
    );
    for control in DRAFT_CONTROLS {
        assert!(!page.contains(control), "{control}: {page}");
    }
}

#[tokio::test]
async fn accept_all_refuses_a_run_that_hasnt_succeeded() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    let accept = f.post(&accept_all_uri(run), &[]).await;
    assert_eq!(accept.status, StatusCode::CONFLICT, "{}", accept.body);
    assert!(
        accept.body.contains("so it has no drafts to accept"),
        "{}",
        accept.body
    );
    let undo = f
        .post(&format!("{}/undo", accept_all_uri(run)), &[("ids", "1")])
        .await;
    assert_eq!(undo.status, StatusCode::CONFLICT, "{}", undo.body);
    for i in 0..3 {
        assert_eq!(f.status(i), "pending");
    }
}

#[tokio::test]
async fn accept_all_posted_by_htmx_does_the_same() {
    let f = fixture(false).await;
    let guard = f.expecting_no_github().await;
    let m = mixed(&f);
    let token = f.token();
    let reply = f
        .send(
            form(&accept_all_uri(m.run))
                .header("hx-request", "true")
                .body(encode(&[("csrf", token.as_str())]))
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(
        location(&reply),
        format!(
            "/pr/org/repo/7?run={}&accepted={},{}",
            m.run, m.summary, m.edited
        )
    );
    assert_eq!(
        m.all().map(|id| f.draft_status(id)),
        [
            "accepted",
            "accepted",
            "pending",
            "dismissed",
            "accepted",
            "rejected",
            "posted"
        ]
    );
    drop(guard);
    assert!(f.github.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn accept_all_in_the_files_view_comes_back_to_it() {
    let f = fixture(false).await;
    let token = f.token();
    let reply = f
        .send(
            form(&accept_all_uri(f.run))
                .body(encode(&[
                    ("csrf", token.as_str()),
                    ("view", "files"),
                    ("layout", "split"),
                ]))
                .unwrap(),
        )
        .await;
    let [_, _, third] = f.drafts;
    assert_eq!(
        location(&reply),
        format!(
            "/pr/org/repo/7?run={}&view=files&layout=split&accepted={},{},{third}",
            f.run, f.drafts[0], f.drafts[1]
        )
    );
}

#[tokio::test]
async fn the_header_shows_the_number_branches_commits_ci_and_a_link_to_github() {
    let f = fixture(false).await;
    let pr = PrSnapshot {
        head_ref: Some("count-past-three".into()),
        base_ref: Some("main".into()),
        commits: Some(3),
        checks: Some("SUCCESS".into()),
        ..fixture_prs().swap_remove(0)
    };
    f.store().record_whole(&pr, "me", "default", &[]).unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains(r#"<h1>Add the thing <span class="num">#7</span></h1>"#),
        "{page}"
    );
    assert!(
        page.contains(
            r#"<a class="btn ghbtn" href="https://github.com/org/repo/pull/7" target="_blank" rel="noopener noreferrer">View on GitHub"#
        ),
        "{page}"
    );
    assert!(
        meta_of(&page).contains(&stag("t-need s-check", "3 drafts")),
        "{page}"
    );
    assert!(page.contains("<span>by <b>alice</b></span>"), "{page}");
    assert!(
        page.contains(r#"<span class="mono">count-past-three → main</span>"#),
        "{page}"
    );
    assert!(page.contains("<span>3 commits</span>"), "{page}");
    assert!(
        page.contains(r#"<span class="ok">CI passing</span>"#),
        "{page}"
    );

    for (checks, words) in [("PENDING", "CI pending"), ("FAILURE", "CI failing")] {
        let pr = PrSnapshot {
            checks: Some(checks.into()),
            commits: Some(1),
            ..pr.clone()
        };
        f.store().record_whole(&pr, "me", "default", &[]).unwrap();
        let page = f.get("/pr/org/repo/7").await.body;
        assert!(page.contains(words), "{page}");
        assert!(page.contains("<span>1 commit</span>"), "{page}");
    }

    // Failing checks on someone else's PR are said beside the chip, once.
    let failing = PrSnapshot {
        checks: Some("FAILURE".into()),
        review_decision: Some("APPROVED".into()),
        ..pr.clone()
    };
    f.store()
        .record_whole(&failing, "me", "default", &[])
        .unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    let meta = &page[position(&page, r#"<div class="meta">"#)..];
    let meta = &meta[..position(meta, "</div>")];
    assert!(
        meta.contains(r#"<span class="bad">CI failing</span>"#),
        "{meta}"
    );
    assert_eq!(
        meta.to_lowercase().matches("ci failing").count(),
        1,
        "{meta}"
    );

    // Branch names are untrusted text.
    let pr = PrSnapshot {
        head_ref: Some("<script>alert(1)</script>".into()),
        ..pr
    };
    f.store().record_whole(&pr, "me", "default", &[]).unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains("&lt;script&gt;alert(1)&lt;/script&gt; → main"),
        "{page}"
    );
    assert!(!page.contains("<script>alert(1)"), "{page}");

    // A PR not polled since the refs were stored has none to show.
    let page = f.get("/pr/org/repo/8").await.body;
    assert!(!page.contains(" → "), "{page}");
    assert!(!page.contains("commit"), "{page}");
    assert!(!page.contains("CI "), "{page}");
    assert!(page.contains(r#"<span class="num">#8</span>"#), "{page}");
}

#[tokio::test]
async fn the_banner_says_where_the_latest_run_stands() {
    let f = fixture(false).await;
    // Ready, on the head it reviewed; nothing to re-run.
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains("<b>Review ready.</b> Run 1"), "{page}");
    assert!(
        page.contains("<code>head7</code>, the current head"),
        "{page}"
    );
    assert!(
        page.contains(r##"<a class="btn sm" href="#chat">Chat with the agent"##),
        "{page}"
    );
    assert!(!page.contains("data-dialog>Re-run"), "{page}");

    // Failed: its first error line and its output; Re-run is offered.
    let page = f.get("/pr/org/repo/8").await.body;
    assert!(
        page.contains("<b>Review failed.</b> claude exited with 1 <a href="),
        "{page}"
    );
    assert!(
        page.contains(r#"<a class="btn sm" href="/pr/org/repo/8/review-now" data-dialog>Re-run"#),
        "{page}"
    );
    assert!(!page.contains("and more detail"), "{page}");

    // Never reviewed.
    let page = f.get("/pr/org/repo/10").await.body;
    assert!(page.contains("<b>Not reviewed yet.</b>"), "{page}");

    // Queued, then running, on a head the review has moved past.
    push_pr7(&f, "newer");
    let run = queue_pr7(&f, "newer");
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains(r#"<div class="runbanner run""#), "{page}");
    assert!(page.contains("<b>Review queued.</b>"), "{page}");
    f.store().claim_run(run).unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains("<b>Review running</b> since <time"), "{page}");
    assert!(!page.contains("waiting for"), "{page}");
    f.serve.run_waits.lock().unwrap().insert(run, RunWait::Pr);
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains("</time>, waiting for GitHub. Its drafts"),
        "{page}"
    );

    // Ready on an older head says the PR has moved on.
    f.store().fail_run(run, "boom").unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains(r#"<div class="runbanner fail""#), "{page}");
    assert!(page.contains("<b>Review failed.</b> boom"), "{page}");
}

/// Manual reviews are on, but a `.claude` hold is what the banner names.
#[tokio::test]
async fn the_banner_names_a_claude_hold_over_manual_reviews() {
    let f = fixture(true).await;
    let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
    queue_pr(&f, 52, "Claude findings", Some(Ok(&found)));
    queue_pr(&f, 53, "Claude check failed", Some(Err("no network")));
    queue_pr(&f, 54, "Claude checking", None);
    for (number, tone, words) in [
        (
            52,
            "safety",
            "<b>Held: <code>.claude</code> changes.</b> This review starts when you ask for it.",
        ),
        (
            53,
            "safety",
            "<b>Held: <code>.claude</code> unchecked.</b> This review starts when you ask for it.",
        ),
        (54, "run", "<b>Review queued.</b></span>"),
    ] {
        let page = f.get(&format!("/pr/org/repo/{number}")).await.body;
        assert!(
            page.contains(&format!(r#"<div class="runbanner {tone}""#)),
            "{number}: {page}"
        );
        assert!(page.contains(words), "{number}: {page}");
        assert!(!page.contains("Held: manual reviews"), "{number}: {page}");
        assert_eq!(page.contains("claudewait"), number == 54, "{number}");
    }
}

#[tokio::test]
async fn the_banner_says_when_manual_reviews_hold_the_latest_run() {
    let f = fixture(true).await;
    push_pr7(&f, "newer");
    queue_pr7(&f, "newer");
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains(r#"<div class="runbanner held""#), "{page}");
    assert!(page.contains("<b>Held: manual reviews.</b>"), "{page}");
    // Re-run is the card, which asks; the page starts nothing.
    assert!(
        page.contains(r#"href="/pr/org/repo/7/review-now" data-dialog>Re-run"#),
        "{page}"
    );
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_claude_hold_still_warns_and_re_run_only_opens_the_card() {
    let f = fixture(false).await;
    claude_hold(&f, 1);
    let page = f.get("/pr/org/repo/8").await.body;
    assert!(
        page.contains("Held: this PR changes <code>.claude</code>"),
        "{page}"
    );
    // The warning follows the banner, ahead of the description.
    let banner = page.find(r#"<div class="runbanner"#).unwrap();
    let hold = page.find(r#"<div class="claudehold""#).unwrap();
    assert!(banner < hold && hold < page.find(r#"<div class="subnav""#).unwrap());
    assert!(
        page.contains(r#"<a class="btn sm" href="/pr/org/repo/8/review-now" data-dialog>Re-run"#),
        "{page}"
    );
    // A link: nothing starts until the card is confirmed.
    assert!(f.serve.started.lock().unwrap().is_empty());
    let card = f.get("/pr/org/repo/8/review-now").await.body;
    assert!(
        card.contains("Held: this PR changes <code>.claude</code>"),
        "{card}"
    );
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_sidebar_counts_decided_drafts_and_keeps_the_verdict_unchosen_for_approve() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains(r#"<span data-prog="decided">0</span> of <span data-prog="total">3</span>"#),
        "{page}"
    );
    assert!(
        page.contains(r#"<span data-prog="left">3</span> left"#),
        "{page}"
    );
    assert!(
        page.contains(r#"aria-label="0 accepted, 0 rejected, 3 pending""#),
        "{page}"
    );
    f.post(
        &format!("/drafts/{}/status", f.drafts[0]),
        &[("status", "accepted")],
    )
    .await;
    f.post(
        &format!("/drafts/{}/status", f.drafts[1]),
        &[("status", "rejected")],
    )
    .await;
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(
        page.contains(r#"<span data-prog="decided">2</span> of <span data-prog="total">3</span>"#),
        "{page}"
    );
    assert!(
        page.contains(r#"aria-label="1 accepted, 1 rejected, 1 pending""#),
        "{page}"
    );
    // And lists them all as the page does, by status, each a way to its card.
    let list = &page[position(&page, r#"<ol class="outline">"#)..];
    let list = &list[..position(list, "</ol>")];
    let mut from = 0;
    for (draft, status) in f.drafts.iter().zip(["accepted", "rejected", "pending"]) {
        let item = format!(
            r##"<li class="{status}" data-outline="{draft}"><span class="mk"><span class="vh">{status}</span></span><a href="#draft-{draft}">"##
        );
        from += position(&list[from..], &item);
    }
    assert!(list.contains(">Review body</a>"), "{list}");
    assert!(list.contains("src/lib.rs:"), "{list}");
    // Over the files the drafts are in the diff, so the line has no list.
    let files = f.get("/pr/org/repo/7?view=files").await.body;
    assert!(!files.contains(r#"class="outline""#), "{files}");
    assert!(
        page.contains(r#"<rect class="acc" x="0" y="0" width="33.33%""#),
        "{page}"
    );
    // The agent asked for changes: that's the one checked and labelled.
    let radio = |value: &str| {
        let at = page
            .find(&format!(
                r#"<input type="radio" name="event" value="{value}""#
            ))
            .unwrap();
        page[at..at + page[at..].find("</label>").unwrap()].to_owned()
    };
    assert!(radio("REQUEST_CHANGES").contains("checked"), "{page}");
    assert!(
        radio("REQUEST_CHANGES").contains("Agent suggests"),
        "{page}"
    );
    assert!(!radio("COMMENT").contains("checked"), "{page}");
    assert!(!radio("APPROVE").contains("checked"), "{page}");
    // Nothing is posted from here: the form is the preview's.
    assert!(
        page.contains("Nothing is posted until you confirm the preview."),
        "{page}"
    );
    assert!(
        page.contains(r#"<form class="yourreview" id="review-bar" method="post" action="/pr/org/repo/7/runs/1/preview">"#),
        "{page}"
    );
}

#[tokio::test]
async fn reviewers_lists_each_persons_latest_review_and_your_request() {
    let f = fixture(false).await;
    let review = |id: &str, author: &str, state: ReviewState, at: &str, by_bot: bool| Review {
        id: id.into(),
        author: author.into(),
        state,
        body: "A body.".into(),
        submitted_at: format!("2026-09-0{at}T00:00:00Z"),
        commit: Some("head7".into()),
        by_bot,
    };
    let pr = PrSnapshot {
        reviews: vec![
            review("r1", "carol", ReviewState::Commented, "1", false),
            review("r2", "carol", ReviewState::Approved, "2", false),
            review("r3", "dave", ReviewState::ChangesRequested, "3", false),
            review("r4", "renovate[bot]", ReviewState::Approved, "4", true),
            // The author's own comment, and replies in threads, which are
            // stored as empty COMMENTED reviews.
            review("r5", "alice", ReviewState::Commented, "5", false),
            Review {
                body: String::new(),
                ..review("r6", "carol", ReviewState::Commented, "6", false)
            },
            Review {
                body: String::new(),
                ..review("r7", "me", ReviewState::Commented, "7", false)
            },
        ],
        ..fixture_prs().swap_remove(0)
    };
    f.store().record_whole(&pr, "me", "default", &[]).unwrap();
    let page = f.get("/pr/org/repo/7").await.body;
    let start = page.find("<h3>Reviewers</h3>").unwrap();
    let list = &page[start..start + page[start..].find("</ul>").unwrap()];
    assert_eq!(
        list,
        r#"<h3>Reviewers</h3><ul class="reviewers"><li><b>dave</b><span class="bad">Changes requested</span></li><li><b>carol</b><span class="ok">Approved</span></li><li><b>you</b><b>Requested</b></li>"#
    );
    assert!(!page.contains("renovate"), "{page}");

    // Nobody has, and nobody asked: no section.
    let page = f.get("/pr/org/repo/9").await.body;
    assert!(!page.contains("<h3>Reviewers</h3>"), "{page}");
}

#[tokio::test]
async fn run_details_name_the_commit_profile_effort_and_the_way_to_the_runs() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains("<h3>Run details</h3>"), "{page}");
    assert!(
        page.contains(r#"<dt>Commit</dt><dd><code>head7</code> <span class="ok">head</span></dd>"#),
        "{page}"
    );
    assert!(page.contains("<dt>Profile</dt><dd>default</dd>"), "{page}");
    assert!(page.contains("<dt>Effort</dt><dd>profile's</dd>"), "{page}");
    // With the runs, and what it had, under them, out of the header.
    let details = &page[position(&page, "<h3>Run details</h3>")..];
    assert!(
        details.contains(r#"<details class="runs" id="runs"><summary>Run history (1)</summary>"#),
        "{page}"
    );
    assert!(details.contains(r#"id="runcontext""#), "{page}");
    // There's one run, so which it is goes without saying.
    assert!(!details.contains("<dt>Run</dt>"), "{page}");
    // The files have no sidebar, so there they're folded under them.
    let files = f.get("/pr/org/repo/7?view=files").await.body;
    let more = &files[position(&files, r#"<details class="prmore">"#)..];
    for part in ["<h3>Run details</h3>", r#"id="runs""#, r#"id="runcontext""#] {
        assert!(more.contains(part), "{part}: {files}");
    }
    // That its agent had no tools isn't left to the fold.
    assert!(!page.contains("The agent had no tools"), "{page}");
    f.store().record_tools_error(f.run, "no bridge").unwrap();
    for uri in ["/pr/org/repo/7", "/pr/org/repo/7?view=files"] {
        let body = f.get(uri).await.body;
        let said = position(&body, "The agent had no tools");
        assert!(
            said < position(&body, r#"<nav class="views""#),
            "{uri}: {body}"
        );
    }
    // Where the keys act, in the sidebar.
    let actions = page.find(r#"<div class="pract" id="pr-actions""#).unwrap();
    assert!(
        actions > page.find(r#"<aside class="prside">"#).unwrap(),
        "{page}"
    );
    assert!(page[actions..].contains("Ignore by title"), "{page}");

    // Without a finished run there's no review form, but the sidebar stays.
    let page = f.get("/pr/org/repo/8").await.body;
    assert!(!page.contains(r#"id="review-bar""#), "{page}");
    assert!(page.contains(r#"id="pr-actions""#), "{page}");
}

#[tokio::test]
async fn accept_all_review_bar_and_result_line() {
    let f = fixture(false).await;
    // The form Accept all submits, and the review bar with its button.
    let bar = |page: &str| {
        let cut = |from: &str| {
            let start = page.find(from).unwrap();
            let end = start + page[start..].find("</form>").unwrap() + "</form>".len();
            page[start..end].to_owned()
        };
        format!(
            "{}\n\n{}",
            cut(r#"<form id="accept-all-form""#),
            cut(r#"<form class="yourreview" id="review-bar""#)
        )
    };
    let uri = format!("/pr/org/repo/7?run={}", f.run);
    let before = bar(&f.get(&uri).await.body);
    let reply = f.post(&accept_all_uri(f.run), &[]).await;
    let page = f.get(location(&reply)).await.body;
    let start = page.find(r#"<div class="note" id="accept-note""#).unwrap();
    let end = start + page[start..].find("</form></div>").unwrap() + "</form></div>".len();
    let line = &page[start..end];
    insta::assert_snapshot!(readable(&f, &format!("{before}\n\n{line}")));
}

/// Accept all goes back to the page as it was, carrying when it asked
/// for the PR's comments, so landing there doesn't ask again.
#[tokio::test]
async fn accept_all_goes_back_without_asking_for_the_comments_again() {
    let f = fixture(false).await;
    let reply = f
        .post(&accept_all_uri(f.run), &[("view", "files"), ("since", "5")])
        .await;
    let back = location(&reply).to_owned();
    assert!(back.contains("&view=files&since=5&"), "{back}");
    f.get(&back).await;
    assert!(f.serve.detailed.lock().unwrap().is_empty());
}

/// `/runs/ended`'s answer, as JSON.
async fn ended_json(f: &Fixture, query: &str) -> serde_json::Value {
    let reply = f.get(&format!("/runs/ended{query}")).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

const LONG_AGO: &str = "2020-01-01T00:00:00.000Z~0";

#[tokio::test]
async fn ended_runs_without_a_cursor_returns_a_baseline_and_no_runs() {
    let f = fixture(false).await;
    let reply = f.get("/runs/ended").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers[header::CONTENT_TYPE], "application/json");
    let answer: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!(answer["runs"], json!([]));
    let cursor = answer["cursor"].as_str().unwrap();
    // Where the latest run, the failed one of PR 8, ended.
    let failed = f.store().review_runs(&key(8)).unwrap()[0].clone();
    assert_eq!(
        cursor,
        format!("{}~{}", failed.finished_at.unwrap(), failed.id)
    );
    // And from it, nothing has ended since.
    let next = ended_json(&f, &format!("?after={cursor}")).await;
    assert_eq!(next, json!({"cursor": cursor, "runs": []}));
}

#[tokio::test]
async fn ended_runs_after_a_cursor_builds_title_body_href_and_tag() {
    let f = fixture(false).await;
    let first = ended_json(&f, &format!("?after={LONG_AGO}")).await;
    let failed = f.store().review_runs(&key(8)).unwrap()[0].clone();
    let runs = first["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "{first}");
    assert_eq!(runs[0]["title"], "Add the thing");
    assert_eq!(runs[0]["body"], "Ready: 3 drafts to decide on · org/repo#7");
    assert_eq!(runs[0]["href"], format!("/pr/org/repo/7?run={}", f.run));
    assert!(
        runs[0]["tag"]
            .as_str()
            .unwrap()
            .starts_with(&format!("sanic-review-run-{}-20", f.run))
    );
    // The PR's title as text, and the transcript where a failure is read;
    // the error itself stays on that page.
    assert_eq!(runs[1]["title"], "Fix <script> escaping");
    assert_eq!(runs[1]["body"], "Failed · org/repo#8");
    assert_eq!(
        runs[1]["href"],
        format!("/pr/org/repo/8/runs/{}/output", failed.id)
    );
    assert!(!first.to_string().contains("claude exited"));

    // A resumed review that found nothing new, a revision, and a failed one.
    let (nothing, revised, revision_failed) = {
        let mut store = f.store();
        let request = ReviewRequest {
            key: key(7),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: "head7b".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Push {
                from_sha: "head7".into(),
            },
        };
        let nothing = store.queue_review(&request).unwrap().unwrap().id;
        store.claim_run(nothing).unwrap();
        let result = ReviewResult {
            summary: "Only a rebase.".into(),
            summary_note: None,
            verdict: Verdict::None,
            comments: vec![],
            session_id: None,
            transcript_path: "t".into(),
            resumed_from: Some(f.run),
        };
        store.finish_no_update(nothing, &result, &[], &[]).unwrap();
        drop(store);
        let (revised, _) = regenerate(&f);
        let mut store = f.store();
        let sanic_store::Regeneration::Queued(run) = store
            .queue_regeneration(f.run, "Again.", |_| false)
            .unwrap()
        else {
            panic!("refused");
        };
        store.claim_run(run.id).unwrap();
        store.fail_run(run.id, "boom").unwrap();
        (nothing, revised, run.id)
    };
    let drafts = f
        .store()
        .draft_rows(revised)
        .unwrap()
        .iter()
        .filter(|d| d.status == "pending")
        .count();
    let next = ended_json(&f, &format!("?after={}", first["cursor"].as_str().unwrap())).await;
    let bodies: Vec<_> = next["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["body"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        bodies,
        [
            "Ready: nothing new · org/repo#7".to_owned(),
            format!("Revision ready: {drafts} drafts to decide on · org/repo#7"),
            "Revision failed · org/repo#7".to_owned(),
        ]
    );
    let hrefs: Vec<_> = next["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["href"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        hrefs,
        [
            format!("/pr/org/repo/7?run={nothing}"),
            format!("/pr/org/repo/7?run={revised}"),
            format!("/pr/org/repo/7/runs/{revision_failed}/output"),
        ]
    );
    // Asked again from where it left off, there's nothing more.
    let cursor = next["cursor"].as_str().unwrap();
    let last = ended_json(&f, &format!("?after={cursor}")).await;
    assert_eq!(last, json!({"cursor": cursor, "runs": []}));
}

#[tokio::test]
async fn ended_runs_bounds_and_cleans_the_title() {
    let f = fixture(false).await;
    // PR 7's title, as its author may write it: long, with a control
    // character, a right-to-left override and runs of whitespace.
    let hostile = format!("Add\u{7}  the\u{202e}\n\tthing {}", "x".repeat(500));
    let mut snap = snapshot(7, "alice", &hostile);
    snap.review_requested = true;
    f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    let answer = ended_json(&f, &format!("?after={LONG_AGO}")).await;
    let title = answer["runs"][0]["title"].as_str().unwrap();
    assert!(title.chars().count() <= 101, "{title}");
    assert!(title.ends_with('…'), "{title}");
    assert!(title.starts_with("Add the thing xxx"), "{title}");
    assert!(
        !title.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{title:?}"
    );
}

/// The top bar's Review any PR form, as the page renders it.
fn review_any_form(html: &str) -> &str {
    let start = html.find(r#"<form id="review-any""#).expect(html);
    &html[start..start + html[start..].find("</form>").expect(html)]
}

#[tokio::test]
async fn top_bar_review_any_form_is_on_every_page_that_has_the_bar() {
    let f = fixture(false).await;
    let token = f.token();
    for uri in [
        "/",
        "/pr/org/repo/7",
        "/queue",
        "/settings",
        "/pr/org/repo/8/review-now",
    ] {
        let page = f.get(uri).await;
        assert_eq!(page.status, StatusCode::OK, "{uri}");
        let form = review_any_form(&page.body);
        assert!(
            form.starts_with(r#"<form id="review-any" method="post" action="/review-any""#),
            "{uri}: {form}"
        );
        assert_eq!(hidden_value(form, "csrf"), token, "{uri}");
        assert!(
            form.contains(r#"<label class="vh" for="review-any-pr">Review any PR</label>"#),
            "{uri}: {form}"
        );
        assert!(
            form.contains(r#"id="review-any-pr" type="text" name="pr""#),
            "{uri}: {form}"
        );
        assert!(
            form.contains(r#"placeholder="Review any PR: URL or owner/repo#123""#),
            "{uri}: {form}"
        );
        assert!(
            form.contains(r#"<button class="btn primary" type="submit">Review now</button>"#),
            "{uri}: {form}"
        );
        // It comes before the counts, so their refresh can't replace it.
        let counts = page.body.find(r#"id="counts""#).expect(uri);
        assert!(page.body.find("review-any").unwrap() < counts, "{uri}");
        assert!(!page.body[counts..].contains(r#"id="review-any""#), "{uri}");
    }
}

/// While manual reviews hold reviews, the runner's or only a profile's,
/// the box has Add, first, so Enter presses it, and Add and review now;
/// otherwise just Review now.
#[tokio::test]
async fn top_bar_review_any_form_offers_add_and_review_now_while_reviews_are_held() {
    let add = r#"<button class="btn" type="submit" title="Adds the PR; your review rules decide whether a review starts">Add</button>"#;
    let start = r#"<button class="btn primary" type="submit" name="start" value="true">Add and review now</button>"#;
    let f = fixture(true).await;
    let form = review_any_form(&f.get("/").await.body).to_owned();
    let (at_add, at_start) = (form.find(add), form.find(start));
    assert!(at_add.is_some() && at_start.is_some(), "{form}");
    assert!(at_add < at_start, "Add comes first: {form}");
    assert!(!form.contains(">Review now<"), "{form}");

    let profile = ManualReviews {
        runner: false,
        overrides: vec![("default".into(), true)],
        ..ManualReviews::default()
    };
    f.serve
        .manual
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send_replace(profile);
    let form = review_any_form(&f.get("/").await.body).to_owned();
    assert!(form.contains(add) && form.contains(start), "{form}");

    let f = fixture(false).await;
    let form = review_any_form(&f.get("/").await.body).to_owned();
    assert!(!form.contains(r#"name="start""#), "{form}");
    assert!(!form.contains(">Add<"), "{form}");
}

/// Add and review now adds the PR and starts its review by hand, landing
/// on its page; plain Add only lands on its card, starting nothing.
#[tokio::test]
async fn add_and_review_now_starts_the_review_and_add_does_not() {
    let f = fixture(true).await;
    f.fetchable(untracked(30), Some(vec![]));
    f.fetchable(untracked(31), Some(vec![]));
    let reply = f
        .post("/review-any", &[("pr", "org/repo#30"), ("start", "true")])
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(location(&reply), "/pr/org/repo/30");
    assert_eq!(*f.serve.started.lock().unwrap(), [key(30)]);

    let reply = f.review_any("org/repo#31").await;
    assert_eq!(location(&reply), "/pr/org/repo/31/review-now");
    assert_eq!(*f.serve.started.lock().unwrap(), [key(30)]);
    assert_eq!(f.tracked(), [key(30), key(31)]);
}

/// Add and review now never starts a review past the `.claude` hold: a
/// head that reaches `.claude`, or one not checked yet, lands on the card,
/// which shows the warning or the wait, with nothing started.
#[tokio::test]
async fn add_and_review_now_stops_at_the_claude_hold() {
    let f = fixture(true).await;
    f.fetchable(
        untracked(30),
        Some(vec![Finding::Path(".claude/skills/x/SKILL.md".into())]),
    );
    f.fetchable(untracked(31), None);
    for number in [30, 31] {
        let pr = format!("org/repo#{number}");
        let reply = f
            .post("/review-any", &[("pr", pr.as_str()), ("start", "true")])
            .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        assert_eq!(
            location(&reply),
            format!("/pr/org/repo/{number}/review-now")
        );
    }
    let card = f.get("/pr/org/repo/30/review-now").await.body;
    assert!(card.contains(r#"class="claudehold""#), "{card}");
    assert!(f.serve.started.lock().unwrap().is_empty());

    // Nor for a PR already owed by a request, with no pin and nothing
    // queued, whose head failed its check or was never checked.
    for (number, check) in [(32, Some("git fetch failed")), (33, None)] {
        {
            let mut store = f.store();
            store
                .record_whole(&snapshot(number, "dave", "Requested"), "me", "default", &[])
                .unwrap();
            if let Some(why) = check {
                store
                    .record_check(&key(number), "base", &format!("head{number}"), Err(why))
                    .unwrap();
            }
        }
        let pr = format!("org/repo#{number}");
        let reply = f
            .post("/review-any", &[("pr", pr.as_str()), ("start", "true")])
            .await;
        assert_eq!(
            location(&reply),
            format!("/pr/org/repo/{number}/review-now")
        );
    }
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn top_bar_review_any_form_is_not_on_the_error_or_elsewhere_pages() {
    let f = fixture(false).await;
    let error = f.review_any("junk").await;
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert!(!error.body.contains("review-any"), "{}", error.body);
    let from_elsewhere = Request::get("/")
        .header(header::HOST, HOST)
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let elsewhere = f.send(from_elsewhere).await;
    assert!(
        elsewhere.body.contains("Another site sent you here"),
        "{}",
        elsewhere.body
    );
    assert!(!elsewhere.body.contains("review-any"), "{}", elsewhere.body);
    assert!(!elsewhere.body.contains("<form"), "{}", elsewhere.body);
}

#[tokio::test]
async fn top_bar_review_any_form_posts_what_the_page_gave_it() {
    let f = fixture(false).await;
    let page = f.get("/queue").await.body;
    let form = review_any_form(&page);
    let token = hidden_value(form, "csrf");
    // A post built from the form's own fields.
    let reply = f
        .send(form_post(&[("csrf", &token), ("pr", "org/repo#8")]))
        .await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    assert_eq!(location(&reply), "/pr/org/repo/8/review-now");
    // What it can't read gets the error page whose text the notice shows.
    let reply = f.send(form_post(&[("csrf", &token), ("pr", "foo")])).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(
        reply
            .body
            .contains(r#"<pre class="error">only github.com PRs: "#),
        "{}",
        reply.body
    );
}

#[tokio::test]
async fn ended_runs_names_the_pr_when_its_title_cleans_to_nothing() {
    let f = fixture(false).await;
    let mut snap = snapshot(7, "alice", "\u{202e}\u{7}");
    snap.review_requested = true;
    f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    let answer = ended_json(&f, &format!("?after={LONG_AGO}")).await;
    assert_eq!(answer["runs"][0]["title"], "org/repo#7");
}

#[tokio::test]
async fn ended_runs_treats_a_malformed_cursor_as_a_baseline() {
    let f = fixture(false).await;
    let baseline = ended_json(&f, "").await;
    assert!(baseline["cursor"].is_string());
    let overlong = format!("?after={}~1", "1".repeat(40));
    for query in [
        "?after=2020-01-01T00:00:00.000Z~abc",
        "?after=2020-01-01T00:00:00.000Z~",
        "?after=2020-01-01T00:00:00.000Z~-1",
        "?after=2020-01-01T00:00:00.000Z~99999999999999999999",
        "?after=2020-01-01T00:00:00.000Z",
        "?after=~5",
        "?after=",
        "?after=%22%3E%3Cscript%3Ealert(1)%3C/script%3E~1",
        "?after=2020-01-01%2000:00:00~1",
        overlong.as_str(),
    ] {
        let answer = ended_json(&f, query).await;
        assert_eq!(answer, baseline, "{query}");
    }
}

#[tokio::test]
async fn status_tag_follows_a_review_from_queued_to_done() {
    let f = fixture(false).await;
    queue_pr(&f, 51, "Queued one", Some(Ok(&[])));
    let running = queue_pr(&f, 52, "Running one", Some(Ok(&[])));
    f.store().claim_run(running).unwrap();
    for (number, title) in [(53, "Waiting one"), (54, "Nothing queued yet")] {
        let snap = snapshot(number, "alice", title);
        f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    }
    f.due.send_replace(HashMap::from([(
        key(53),
        Instant::now() + Duration::from_millis(3_600_500),
    )]));
    reviewed_pr(&f, &snapshot(55, "dave", "Pending one"), &["pending"]);
    reviewed_pr(
        &f,
        &snapshot(56, "dave", "Pending two"),
        &["pending", "pending"],
    );
    let index = f.get("/").await.body;
    let tag = |title| lead_of(&index, title);
    assert_eq!(tag("Queued one"), owned("t-run s-ring", "Queued"));
    assert_eq!(tag("Running one"), owned("t-run s-spinner", "Running"));
    assert_eq!(tag("Waiting one"), owned("t-wait s-clock", "Debouncing"));
    assert_eq!(
        tag("Nothing queued yet"),
        owned("t-wait s-ring", "Not reviewed")
    );
    // Drafts: the tag is the count.
    assert_eq!(tag("Add the thing"), owned("t-need s-check", "3 drafts"));
    assert_eq!(tag("Pending one"), owned("t-need s-check", "1 draft"));
}

fn owned(classes: &str, word: &str) -> (String, String) {
    (classes.into(), word.into())
}

/// A status tag of `classes` saying `word`, as the lead renders it.
fn stag(classes: &str, word: &str) -> String {
    format!(r#"<span class="stag {classes}">{word}</span>"#)
}

#[tokio::test]
async fn status_tag_says_what_waits_on_you() {
    let f = fixture(true).await;
    let said = |id: &str, author: &str, at: &str| Comment {
        id: id.into(),
        author: author.into(),
        body: "?".into(),
        created_at: at.into(),
        url: None,
        by_bot: false,
        reacted_at: None,
        published_at: None,
        reactions: vec![],
        edited_at: None,
        body_state: BodyState::Current,
    };
    let asked = PrSnapshot {
        threads: vec![Thread {
            id: "t61".into(),
            path: Some("src/lib.rs".into()),
            line: Some(2),
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![
                said("c61a", "me", "2026-09-20T00:00:00Z"),
                said("c61b", "dave", "2026-09-21T00:00:00Z"),
            ],
            first_id: None,
            complete: false,
        }],
        ..snapshot(61, "dave", "Replied to")
    };
    f.store()
        .record_whole(&asked, "me", "default", &[])
        .unwrap();
    let cleared = cleared_request(62, "Cleared one", backend_team(), ReviewState::Commented);
    f.store()
        .record_whole(&cleared, "me", "default", &[])
        .unwrap();
    reviewed_pr(
        &f,
        &snapshot(63, "dave", "Two to post"),
        &["accepted", "rejected", "accepted"],
    );
    reviewed_pr(&f, &snapshot(64, "dave", "All rejected"), &["rejected"]);
    let index = f.get("/").await.body;
    let tag = |title| lead_of(&index, title);
    assert_eq!(tag("Replied to"), owned("t-need s-ring", "1 to answer"));
    assert_eq!(tag("Cleared one"), owned("t-need s-ring", "Not approved"));
    assert_eq!(tag("Two to post"), owned("t-need s-check", "2 to post"));
    assert_eq!(
        tag("All rejected"),
        owned("t-need s-check", "Submit review")
    );
    for title in ["Replied to", "Cleared one", "Two to post", "All rejected"] {
        assert_eq!(group_of(&index, title), "Needs you", "{title}");
    }
}

#[tokio::test]
async fn status_tag_says_what_is_done_and_what_is_skipped() {
    let f = fixture(true).await;
    let yours = Review {
        id: "r65".into(),
        author: "me".into(),
        state: ReviewState::Commented,
        body: "Fast.".into(),
        submitted_at: "2026-09-22T00:00:00Z".into(),
        commit: Some("head65".into()),
        by_bot: false,
    };
    let posted = PrSnapshot {
        reviews: vec![yours],
        ..snapshot(65, "dave", "Posted one")
    };
    reviewed_pr(&f, &posted, &["posted", "rejected"]);
    // Your own review of the head, not an approval, says it was you.
    let commented = Review {
        id: "r68".into(),
        author: "me".into(),
        state: ReviewState::Commented,
        body: "Fast.".into(),
        submitted_at: "2026-09-22T00:00:00Z".into(),
        commit: Some("head68".into()),
        by_bot: false,
    };
    let reviewed = PrSnapshot {
        reviews: vec![commented],
        review_requested: false,
        ..snapshot(68, "dave", "Reviewed by you")
    };
    f.store()
        .record_whole(&reviewed, "me", "default", &[])
        .unwrap();
    let archived = snapshot(66, "dave", "Archived one");
    f.store()
        .record_whole(&archived, "me", "default", &[])
        .unwrap();
    f.store().set_archived(&archived.key, true, "me").unwrap();
    // A title with markup in it is escaped.
    let text = "[review_requests]\nskip_titles = [\"Bump <*\"]\n\
                [profile.default]\nrepos = [{ github = \"org\" }]\n";
    let config = Config::parse(text, std::path::Path::new("/"), &NoCheckouts).unwrap();
    f.skips.send_replace(config.skip_rules());
    f.store()
        .record_whole(&snapshot(67, "dave", "Bump <deps>"), "me", "default", &[])
        .unwrap();

    let index = f.get("/?archived=true").await.body;
    let tag = |title| lead_of(&index, title);
    // A comment on the head of a PR you're still asked to approve.
    assert_eq!(tag("Posted one"), owned("t-wait s-ring", "Not approved"));
    assert_eq!(
        tag("Reviewed by you"),
        owned("t-done s-dash", "You commented")
    );
    assert_eq!(tag("Archived one"), owned("t-done s-dash", "Archived"));
    assert_eq!(tag("Bump &lt;deps&gt;"), owned("t-done s-dash", "Skipped"));
    // Skipped for being a draft.
    assert_eq!(tag("WIP: try things"), owned("t-done s-dash", "Skipped"));
    assert_eq!(group_of(&index, "Archived one"), "Nothing to do now");
    for title in ["Bump &lt;deps&gt;", "WIP: try things"] {
        assert_eq!(group_of(&index, title), "Skipped", "{title}");
    }
}

#[tokio::test]
async fn status_tag_says_a_pr_is_listed_but_not_queued() {
    let f = fixture(true).await;
    f.store()
        .record_whole(&snapshot(41, "dave", "Listed only"), "me", "default", &[])
        .unwrap();
    let list = ManualReviews {
        other_authors: OtherAuthors::List,
        ..ManualReviews::runner(true)
    };
    f.serve
        .manual
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .send_replace(list);
    let index = f.get("/").await.body;
    assert_eq!(
        lead_of(&index, "Listed only"),
        owned("t-wait s-ring", "Not reviewed")
    );
    assert_eq!(group_of(&index, "Listed only"), "Not queued");
}

/// Records PRs 21 to 28 of yours, in the states [`status_tag_says_where_your_prs_stand`]
/// reads.
fn record_your_prs(f: &Fixture) {
    let mine =
        |number, title, decision: Option<&str>, merge: &str, checks: &str, draft| PrSnapshot {
            review_decision: decision.map(Into::into),
            merge_state: Some(merge.into()),
            checks: Some(checks.into()),
            in_progress: None,
            is_draft: draft,
            ..snapshot(number, "me", title)
        };
    {
        let mut store = f.store();
        for snap in [
            mine(
                21,
                "Mine, ci failing",
                Some("APPROVED"),
                "UNSTABLE",
                "FAILURE",
                false,
            ),
            mine(
                22,
                "Mine, conflicts",
                Some("APPROVED"),
                "DIRTY",
                "SUCCESS",
                false,
            ),
            mine(
                23,
                "Mine, blocked",
                Some("APPROVED"),
                "BLOCKED",
                "SUCCESS",
                false,
            ),
            mine(
                24,
                "Mine, behind",
                Some("APPROVED"),
                "BEHIND",
                "SUCCESS",
                false,
            ),
            mine(
                25,
                "Mine, ci pending",
                Some("APPROVED"),
                "BLOCKED",
                "PENDING",
                false,
            ),
            mine(26, "Mine, a draft", None, "CLEAN", "SUCCESS", true),
            mine(27, "Mine, unreviewed", None, "CLEAN", "SUCCESS", false),
            mine(
                28,
                "Mine, changes",
                Some("CHANGES_REQUESTED"),
                "CLEAN",
                "SUCCESS",
                false,
            ),
        ] {
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            store
                .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&[]))
                .unwrap();
        }
    }
}

#[tokio::test]
async fn status_tag_says_where_your_prs_stand() {
    let f = fixture(false).await;
    record_your_prs(&f);
    let index = f.get("/").await.body;
    let tag = |title| lead_of(&index, title);
    for (title, expected) in [
        ("Mine, ci failing", owned("t-bad s-dot", "CI failing")),
        ("Mine, conflicts", owned("t-good s-check", "Approved")),
        ("Mine, blocked", owned("t-good s-check", "Approved")),
        ("Mine, behind", owned("t-wait s-ring", "Behind base")),
        ("Mine, ci pending", owned("t-run s-ring", "CI pending")),
        ("My change", owned("t-mergeable s-check", "Mergeable")),
        ("Mine, a draft", owned("t-wait s-dash", "Draft")),
        ("Mine, unreviewed", owned("t-wait s-ring", "Needs review")),
        ("Mine, changes", owned("t-bad s-ring", "Changes requested")),
    ] {
        assert_eq!(tag(title), expected, "{title}");
    }
}

#[tokio::test]
async fn status_tag_says_whose_turn_feedback_on_your_prs_says_it_is() {
    let f = fixture(false).await;
    // Someone else's review at `at` on a PR of yours last pushed at 10:00.
    let fed = |number, title, decision: Option<&str>, by: &str, state, at: &str| PrSnapshot {
        review_decision: decision.map(Into::into),
        reviews: vec![Review {
            id: format!("review-{number}"),
            author: by.into(),
            state,
            body: "Gotta go faster.".into(),
            submitted_at: at.into(),
            commit: None,
            by_bot: false,
        }],
        last_push: Some("2026-01-01T10:00:00Z".into()),
        ..snapshot(number, "me", title)
    };
    {
        let mut store = f.store();
        for snap in [
            fed(
                31,
                "Mine, commented",
                None,
                "tails",
                ReviewState::Commented,
                "2026-01-01T11:00:00Z",
            ),
            fed(
                32,
                "Mine, pushed since",
                None,
                "tails",
                ReviewState::Commented,
                "2026-01-01T09:00:00Z",
            ),
            fed(
                33,
                "Mine, changes, pushed since",
                Some("CHANGES_REQUESTED"),
                "tails",
                ReviewState::ChangesRequested,
                "2026-01-01T09:00:00Z",
            ),
            fed(
                34,
                "Mine, by a robot",
                None,
                "deploy-robot",
                ReviewState::Commented,
                "2026-01-01T11:00:00Z",
            ),
        ] {
            store.record_whole(&snap, "me", "default", &[]).unwrap();
        }
    }
    let index = f.get("/").await.body;
    for (title, lead, group) in [
        (
            "Mine, commented",
            owned("t-need s-ring", "Commented"),
            "Needs you",
        ),
        (
            "Mine, pushed since",
            owned("t-wait s-ring", "Needs re-review"),
            "Waiting on reviewers",
        ),
        (
            "Mine, changes, pushed since",
            owned("t-wait s-ring", "Needs re-review"),
            "Waiting on reviewers",
        ),
        (
            "Mine, by a robot",
            owned("t-need s-ring", "Commented"),
            "Needs you",
        ),
    ] {
        assert_eq!(lead_of(&index, title), lead, "{title}");
        assert_eq!(group_of(&index, title), group, "{title}");
    }

    // An author `ignore_authors` names gives no feedback, from the reload on.
    f.ignore_authors(&["Deploy-Robot"]);
    let index = f.get("/").await.body;
    assert_eq!(
        lead_of(&index, "Mine, by a robot"),
        owned("t-wait s-ring", "Needs review")
    );
    assert_eq!(
        lead_of(&index, "Mine, commented"),
        owned("t-need s-ring", "Commented")
    );
}

#[tokio::test]
async fn ended_runs_is_guarded_like_other_pages() {
    let f = fixture(false).await;
    let csp_and_framing = |reply: &Reply| {
        assert!(
            reply.headers[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("default-src 'none'")
        );
        assert_eq!(reply.headers[header::X_FRAME_OPTIONS], "DENY");
        assert_eq!(reply.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    };
    let own = f.get("/runs/ended").await;
    csp_and_framing(&own);
    let elsewhere = f
        .send(
            Request::get("/runs/ended")
                .header(header::HOST, "evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(elsewhere.status, StatusCode::FORBIDDEN);
    let cross = f
        .send(
            Request::get("/runs/ended")
                .header(header::HOST, HOST)
                .header("sec-fetch-site", "cross-site")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    csp_and_framing(&cross);
    assert!(
        cross.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(!cross.body.contains("cursor"), "{}", cross.body);
}

#[tokio::test]
async fn ended_runs_settings_section_is_per_browser() {
    let f = fixture(false).await;
    let page = f.get("/settings").await.body;
    assert!(page.contains(r#"<h2 id="notifications">"#), "{page}");
    // Hidden, with nothing picked, until the script says what's chosen.
    assert!(
        page.contains(
            r#"<span class="seg" id="notify-modes" role="radiogroup" aria-label="Notifications" hidden>"#
        ),
        "{page}"
    );
    for mode in ["off", "ephemeral", "persistent"] {
        let input =
            format!(r#"<input type="radio" name="notify-mode" value="{mode}" autocomplete="off">"#);
        assert!(page.contains(&input), "{page}");
    }
    assert!(page.contains("It's kept in this browser, not the config file"));
    // The prompt is the script's to ask for, from your pick.
    assert!(!page.contains("requestPermission"));
    let start = page.find(r#"<h2 id="notifications">"#).unwrap();
    let end = page.find("</main>").unwrap();
    insta::assert_snapshot!(readable(&f, &page[start..end]));
}

#[tokio::test]
async fn the_script_asks_to_notify_only_from_your_pick() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    assert_eq!(script.matches("requestPermission").count(), 1);
    let (_, pick) = script
        .split_once(r#"notifyModes.addEventListener("change", function (e) {"#)
        .unwrap();
    let (pick, _) = pick.split_once("\n    });\n").unwrap();
    for part in [
        r#"const unanswered = Notification.permission === "default";"#,
        "if (unanswered && notifyAsking !== null) {",
        r#"} else if (choice === "off" || !unanswered) {"#,
        "Notification.requestPermission()",
        r#"if (picked === "off" || (picked && Notification.permission === "granted")) notifyChoose(picked);"#,
    ] {
        assert!(pick.contains(part), "{part}");
    }
    // The arrows pick, too, rather than being taken as the lists' keys.
    assert!(script.contains(r##"e.target.closest("#notify-modes")) return;"##));
}

#[tokio::test]
async fn the_script_closes_notifications_from_any_tab() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    for part in [
        // The choice stored before there were two kinds.
        r#"if (kept === "on") return "ephemeral";"#,
        r#"requireInteraction: state === "persistent","#,
        r#"window.addEventListener("focus", notifyFocused);"#,
        r#"if (e.data === "focused") notifyClose();"#,
        // A tab in front already gets no focus event, so it says so.
        r#"else if (e.data === "shown" && document.hasFocus()) notifyTell("here");"#,
        r#"else if (e.data === "here") notifyFade();"#,
        // A browser that refuses the channel mustn't stop the script.
        r#"try {
      notifyChannel = new BroadcastChannel("sanic-review.notify");
    } catch (err) {"#,
    ] {
        assert!(script.contains(part), "{part}");
    }
    // Leaving the page takes its notifications, and its turn, with it.
    assert!(script.contains(
        r#"window.addEventListener("pagehide", function () {
    notifyAsking = null;
    notifyStop();
    notifyClose();"#
    ));
}

#[tokio::test]
async fn a_signal_the_lead_already_says_is_not_said_again() {
    let f = fixture(false).await;
    let approved = |number, merge: &str, checks: &str, title| PrSnapshot {
        review_decision: Some("APPROVED".into()),
        merge_state: Some(merge.into()),
        checks: Some(checks.into()),
        in_progress: None,
        ..snapshot(number, "me", title)
    };
    {
        let mut store = f.store();
        let mut draft = snapshot(26, "me", "Mine, a draft");
        draft.is_draft = true;
        for snap in [
            approved(22, "DIRTY", "SUCCESS", "Mine, conflicts"),
            approved(23, "BLOCKED", "SUCCESS", "Mine, blocked"),
            draft,
        ] {
            store.record_whole(&snap, "me", "default", &[]).unwrap();
            store
                .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&[]))
                .unwrap();
        }
    }
    let index = f.get("/").await.body;
    // `3 drafts` leads, so reviewed-by doesn't count them again.
    let row = lead_row(&index, "Add the thing");
    assert_eq!(row.matches("3 drafts").count(), 1, "{row}");
    // Conflicts and what else blocks an approval are tags beside it, so the
    // status cell doesn't say them again.
    let status = |row: &str| row[position(row, r#"<span class="y">"#)..].to_owned();
    for (title, word) in [
        ("Mine, conflicts", "Conflicts"),
        ("Mine, blocked", "Blocked"),
    ] {
        let row = lead_row(&index, title);
        assert_eq!(tags_of(row), ["Approved", word], "{row}");
        assert!(!status(row).contains(&word.to_lowercase()), "{row}");
    }
    // `Draft` leads, so no tag says it too; a skipped draft you owe, whose
    // lead says `Skipped`, has one.
    assert_eq!(tags_of(lead_row(&index, "Mine, a draft")), ["Draft"]);
    assert_eq!(
        tags_of(lead_row(&index, "WIP: try things")),
        ["Skipped", "Draft"]
    );
}

/// The words of every tag in a row's first column: its chip, then what
/// modifies it.
fn tags_of(row: &str) -> Vec<&str> {
    let x = &row[position(row, r#"<span class="x">"#)..position(row, r#"<span class="t"#)];
    x.split(r#"<span class="stag "#)
        .skip(1)
        .map(|tag| &tag[position(tag, ">") + 1..position(tag, "</span>")])
        .collect()
}

/// A PR page's meta line, under its title.
fn meta_of(page: &str) -> &str {
    let start = position(page, r#"<div class="meta">"#);
    &page[start..start + position(&page[start..], "</div>")]
}

#[tokio::test]
async fn top_bar_help_lists_the_review_any_and_filter_keys() {
    let f = fixture(false).await;
    let page = f.get("/").await.body;
    assert!(
        page.contains(
            "<th><kbd>/</kbd></th><td>review any PR: a URL or owner/repo#N, from the top bar</td>"
        ),
        "{page}"
    );
    assert!(
        page.contains("<th><kbd>f</kbd></th><td>the filter</td>"),
        "{page}"
    );
}

/// A same-origin post of `fields`, to the endpoint the top bar's form names.
fn form_post(fields: &[(&str, &str)]) -> Request<Body> {
    form("/review-any").body(encode(fields)).unwrap()
}

// Paste a batch.

const ROUNDUP_TXT: &str = include_str!("intake/fixtures/roundup.txt");
const ROUNDUP_HTML: &str = include_str!("intake/fixtures/roundup.html");
const PLAIN_TXT: &str = include_str!("intake/fixtures/plain.txt");

fn repo_key(repo: &str, number: u32) -> PrKey {
    PrKey {
        repo: RepoName::new("org", repo),
        number,
    }
}

fn preview_row(
    repo: &str,
    number: u32,
    title: Option<&str>,
    outcome: crate::Outcome,
) -> crate::PreviewRow {
    crate::PreviewRow {
        key: repo_key(repo, number),
        title: title.map(Into::into),
        author: title.map(|_| "alice".into()),
        outcome,
        stack: None,
    }
}

/// A preview with a row for each outcome: eleven in `org/repo`, then a
/// held one in `org/other`, with one stack sibling.
fn every_outcome(held: bool) -> crate::Preview {
    use crate::{Held, Outcome};
    let t = |n: u32, title: &'static str, outcome| preview_row("repo", n, Some(title), outcome);
    let mut rows = vec![
        preview_row("repo", 1, None, Outcome::NotVisible),
        t(2, "chore: no profile", Outcome::NoProfile),
        t(3, "fix(ABC-1): merged", Outcome::Merged),
        t(4, "fix: closed", Outcome::Closed),
        t(5, "feat: mine", Outcome::Yours),
        t(6, "feat: archived", Outcome::Archived),
        t(7, "feat(ABC-1): over the cap", Outcome::OverCap),
        t(
            8,
            "fix: running",
            Outcome::AlreadyQueued {
                running: true,
                held: None,
            },
        ),
        t(9, "fix: reviewed", Outcome::AlreadyReviewed),
        t(10, "wip: a draft", Outcome::Skipped("it's a draft".into())),
        t(11, "feat: new thing", Outcome::WillQueue { held: None }),
    ];
    rows[10].stack = Some(sanic_core::stack::StackPlace {
        number: 3,
        position: 2,
        size: 3,
    });
    rows.push(preview_row(
        "other",
        12,
        Some("feat(<b>x</b>): held & escaped"),
        Outcome::WillQueue {
            held: held.then_some(Held::Manual),
        },
    ));
    let siblings = vec![crate::Sibling {
        key: repo_key("other", 13),
        position: 1,
        of: repo_key("other", 12),
    }];
    crate::Preview::new(rows, siblings)
}

impl Fixture {
    fn previews(&self) -> Vec<Vec<PrKey>> {
        self.serve.previews.lock().unwrap().clone()
    }

    fn intakes(&self) -> Vec<IntakeCall> {
        self.serve.intakes.lock().unwrap().clone()
    }

    fn preview_answer(&self, preview: crate::Preview) {
        *self.serve.previewed.lock().unwrap() = Some(crate::Previewed::Rows(preview));
    }

    async fn paste(&self, text: &str, html: &str, day: &str) -> Reply {
        self.post(
            "/intake/preview",
            &[("text", text), ("html", html), ("day", day)],
        )
        .await
    }

    /// A paste of one pr-roundup post, which names `org/repo` PRs 11 and 12.
    async fn roundup_paste(&self) -> Reply {
        let text = "spark rollout\norg/repo\n\
                    :eyes: fix(ABC-1): eleven https://github.com/org/repo/pull/11\n\
                    :eyes: fix(ABC-1): twelve https://github.com/org/repo/pull/12\n";
        self.paste(text, "", "2026-12-09").await
    }
}

fn intaken() -> crate::Intaken {
    crate::Intaken {
        label: 4,
        outcomes: vec![],
        added: 11,
        queued: 5,
        held: 5,
        over_cap: 0,
        closed: false,
        created: false,
        joined: vec![],
        moved: vec![],
        finished: vec![],
    }
}

fn manual_held(n: u32) -> (PrKey, crate::Outcome) {
    (
        repo_key("repo", n),
        crate::Outcome::WillQueue {
            held: Some(crate::Held::Manual),
        },
    )
}

/// The card's error line, if it has one.
fn paste_error(html: &str) -> Option<String> {
    let start = html.find(r#"<p class="pb-err" role="alert">"#)?;
    let from = start + r#"<p class="pb-err" role="alert">"#.len();
    Some(html[from..from + html[from..].find("</p>")?].to_owned())
}

#[tokio::test]
async fn intake_dialog_is_a_card_with_a_paste_box_and_a_note() {
    let f = fixture(false).await;
    let page = f.get("/intake").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(r#"data-page="confirm""#));
    insta::assert_snapshot!(readable(&f, card_of(&page.body)));
}

/// The live list's line, and its links, in order.
fn found_in(html: &str) -> (String, Vec<String>) {
    let said = r#"<p class="pb-said" role="status">"#;
    let from = html.find(said).expect(html) + said.len();
    let line = html[from..from + html[from..].find("</p>").unwrap()].to_owned();
    let links = html[from..]
        .split(r#"<a class="ref" href=""#)
        .skip(1)
        .map(|rest| rest[..rest.find('"').unwrap()].to_owned())
        .collect();
    (line, links)
}

/// A copy whose text lost its links lists them from the HTML, and the list
/// is the PRs the preview asks `serve` about, whichever flavour wins.
#[tokio::test]
async fn intake_found_lists_what_the_preview_would_read() {
    let f = fixture(false).await;
    f.preview_answer(every_outcome(false));
    let mixed = "org/repo#12 and https://github.com/org/repo/pull/11/files, org/repo#12 again";
    for (text, html) in [
        (ROUNDUP_TXT, ROUNDUP_HTML),
        ("", ROUNDUP_HTML),
        (PLAIN_TXT, PLAIN_HTML),
        (PLAIN_TXT, ""),
        (mixed, ""),
        // The HTML names more than the text.
        ("https://github.com/org/repo/pull/11", ROUNDUP_HTML),
    ] {
        let asked = f.previews().len();
        let reply = f
            .post("/intake/found", &[("text", text), ("html", html)])
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(f.previews().len(), asked, "the list asks serve nothing");
        let (line, links) = found_in(&reply.body);
        f.paste(text, html, "").await;
        let previewed: Vec<String> = f.previews()[asked].iter().map(PrKey::url).collect();
        assert_eq!(links, previewed);
        assert_eq!(line, format!("{} PRs", links.len()));
    }
    assert!(f.intakes().is_empty());
}

#[tokio::test]
async fn intake_found_escapes_and_cleans_the_pasted_titles() {
    let f = fixture(false).await;
    let html = "<p><a href=\"https://github.com/org/repo/pull/11\">\
                fix: &lt;script&gt;alert(1)&lt;/script&gt; \u{202E}&amp; springs</a></p>\
                <p>org/repo#12</p><p><a href=\"javascript:alert(2)\">org/repo</a></p>";
    let reply = f
        .post("/intake/found", &[("text", "two titles"), ("html", html)])
        .await;
    insta::assert_snapshot!(reply.body);
}

#[tokio::test]
async fn intake_found_says_why_there_is_nothing_as_the_preview_does() {
    let f = fixture(false).await;
    let long = "x".repeat(256 * 1024 + 1);
    let many = (1..=51).fold(String::new(), |all, n| all + &format!("org/repo#{n}\n"));
    for text in [
        long.as_str(),
        many.as_str(),
        "nothing to see",
        "see https://example.com/a/b",
        ROUNDUP_TXT,
    ] {
        let reply = f.post("/intake/found", &[("text", text)]).await;
        assert_eq!(reply.status, StatusCode::OK);
        let (line, links) = found_in(&reply.body);
        assert!(links.is_empty());
        let preview = f.paste(text, "", "").await;
        assert_eq!(Some(line), paste_error(&preview.body));
    }
    // Nothing pasted is no error: it says what the served dialog says.
    let empty = found_in(card_of(&f.get("/intake").await.body));
    assert_eq!(empty.0, "The PRs in your paste are listed here.");
    for text in ["", " \n"] {
        let reply = f.post("/intake/found", &[("text", text)]).await;
        assert_eq!(found_in(&reply.body), empty);
    }
    assert!(f.previews().is_empty());
}

/// A refused preview gives back the editor's HTML as well as its text, so its
/// links come back, but only as a field's escaped value.
#[tokio::test]
async fn intake_preview_refused_refills_the_html_as_a_value() {
    let f = fixture(false).await;
    let html = r#"<a href="https://example.com/">ring</a>"><script>alert(1)</script>"#;
    let reply = f.paste("ring", html, "").await;
    assert!(paste_error(&reply.body).is_some(), "{}", reply.body);
    let card = card_of(&reply.body);
    let value =
        maud::html! { textarea name="html" aria-hidden="true" tabindex="-1" hidden { (html) } }
            .into_string();
    assert!(card.contains(&value), "{card}");
    assert!(!card.contains("<script"), "{card}");
}

/// A paste is always taken from the browser, and nothing in the editor's code
/// takes an HTML string. This reads the script; it doesn't run it, and no
/// test in the repo does.
#[tokio::test]
async fn the_paste_editor_never_puts_in_html_as_a_string() {
    let f = fixture(false).await;
    let reply = f.get("/assets/app.js").await;
    let start = reply.body.find("// The paste box. The textarea").unwrap();
    let end = start + reply.body[start..].find("// Sent once, and").unwrap();
    let editor = &reply.body[start..end];
    for sink in [
        "innerHTML =",
        "outerHTML",
        "insertAdjacentHTML",
        "execCommand",
        "createContextualFragment",
        "importNode",
        "document.write",
    ] {
        assert!(!editor.contains(sink), "{sink}");
    }
    for event in ["paste", "drop"] {
        assert!(
            editor.contains(&format!(
                "onEditor(\"{event}\", function (e, editor) {{\n    e.preventDefault();"
            )),
            "{event}"
        );
    }
    // A pasted link's host isn't looked up before it's followed.
    let page = f.get("/intake").await;
    assert_eq!(page.headers["x-dns-prefetch-control"], "off");
}

/// The list is the script's: served hidden, after the form, and changed only
/// by a form's latest read while its card is on the page.
#[tokio::test]
async fn the_live_list_is_hidden_without_the_script_and_drops_stale_answers() {
    let f = fixture(false).await;
    let page = f.get("/intake").await.body;
    let card = card_of(&page);
    let form_end = card.find("</form>").expect(card);
    let panel = card.find(r#"<section class="pb-found""#).expect(card);
    assert!(form_end < panel, "{card}");
    let tag = &card[panel..panel + card[panel..].find('>').unwrap()];
    assert!(tag.ends_with(" hidden"), "{tag}");

    let script = f.get("/assets/app.js").await.body;
    let between = |from: &str, to: &str| {
        let start = script.find(from).expect(from);
        let end = start + script[start..].find(to).expect(to);
        &script[start..end]
    };
    let read = between("function readPaste(", "function showFound(");
    assert!(read.contains("last.control.abort()"), "{read}");
    assert!(
        read.contains("pasteReads.get(form) === read && form.isConnected"),
        "{read}"
    );
    // Before asking, before showing the answer, and before showing a failure.
    assert_eq!(read.matches("current()) ").count(), 3, "{read}");
}

#[tokio::test]
async fn intake_preview_lists_each_outcome_and_counts_what_it_adds() {
    let f = fixture(true).await;
    f.preview_answer(every_outcome(true));
    // Two open labels, one with markup in its name, and a closed one.
    {
        let mut store = f.store();
        let mut label = |name: &str| {
            let name = sanic_core::label::LabelName::parse(name).unwrap();
            store
                .create_or_reuse_label(&name, None, sanic_store::LabelKind::Review)
                .unwrap()
                .0
        };
        label("SANIC-3368");
        label("Quinn <b>& co</b>");
        let old = label("Old group");
        assert!(store.close_label(old).unwrap());
    }
    let reply = f.roundup_paste().await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let card = card_of(&reply.body);
    insta::assert_snapshot!(readable(&f, card));
    // The datalist lists the open labels, escaped, and not the closed one.
    assert!(card.contains(r#"<option value="SANIC-3368">"#), "{card}");
    assert!(
        card.contains(r#"<option value="Quinn &lt;b&gt;&amp; co&lt;/b&gt;">"#),
        "{card}"
    );
    assert!(!card.contains("Old group"), "{card}");
    // Ten PRs are labelled and two reviews queued, one of them held.
    assert!(card.contains("Add 10 PRs and queue 2 reviews"), "{card}");
    assert!(
        card.contains("1 review will be held: manual reviews. Start them from the group page."),
        "{card}"
    );
    assert!(!card.contains("Nothing would be added."), "{card}");
    // Every labelled row has a ticked box; the two that aren't labelled none.
    assert_eq!(
        card.matches(r#"name="key" value="org/repo#"#).count(),
        9,
        "{card}"
    );
    for number in 3..=12 {
        let want = format!(
            r#"name="key" value="org/{}#{number}" checked"#,
            if number == 12 { "other" } else { "repo" }
        );
        assert!(card.contains(&want), "{number}: {card}");
    }
    for number in [1, 2] {
        assert!(!card.contains(&format!("org/repo#{number}\"")), "{number}");
    }
    // The sibling is offered unticked, once.
    assert_eq!(card.matches(r#"value="org/other#13""#).count(), 1);
    assert!(!card.contains(r#"value="org/other#13" checked"#));
    // The heading is prefilled, and the shared key and the day complete
    // the one group box.
    assert!(card.contains(r#"value="spark rollout""#), "{card}");
    assert!(card.contains(r#"<option value="ABC-1">"#), "{card}");
    assert!(card.contains(r#"<option value="Pasted Dec 9">"#), "{card}");
    assert_eq!(card.matches(r#"name="label""#).count(), 1, "{card}");
    // Nothing from the post is echoed, and `serve` was asked once.
    assert_eq!(f.previews().len(), 1);
    assert!(!card.contains("eleven"));
}

#[tokio::test]
async fn intake_preview_without_held_reviews_has_no_held_line() {
    let f = fixture(false).await;
    f.preview_answer(every_outcome(false));
    let reply = f.roundup_paste().await;
    let card = card_of(&reply.body);
    assert!(card.contains("Add 10 PRs and queue 2 reviews"), "{card}");
    assert!(!card.contains("will be held"), "{card}");
    // The held row has no tag but Will queue.
    assert!(!card.contains("held: manual reviews</span>"), "{card}");
}

#[tokio::test]
async fn intake_preview_with_nothing_to_add_disables_the_button() {
    use crate::Outcome;
    let f = fixture(false).await;
    f.preview_answer(crate::Preview::new(
        vec![preview_row("repo", 1, None, Outcome::NotVisible)],
        vec![],
    ));
    let reply = f.roundup_paste().await;
    let card = card_of(&reply.body);
    assert!(card.contains("Add 0 PRs and queue 0 reviews"), "{card}");
    assert!(card.contains(r#"type="submit" disabled"#), "{card}");
    assert!(card.contains("Nothing would be added."), "{card}");
}

#[tokio::test]
async fn intake_preview_says_how_many_links_were_not_prs() {
    let f = fixture(false).await;
    f.preview_answer(every_outcome(false));
    let text = "https://github.com/org/repo/pull/11 https://example.com/x/y#1 \
                https://github.com/org/repo/issues/4";
    let reply = f.paste(text, "", "2026-12-09").await;
    let card = card_of(&reply.body);
    assert!(card.contains("2 links weren't GitHub PRs"), "{card}");
}

#[tokio::test]
async fn intake_preview_reads_prs_in_first_seen_order_and_prefers_richer_html() {
    let f = fixture(false).await;
    f.preview_answer(every_outcome(false));
    let text = "org/repo#12 and https://github.com/org/repo/pull/11/files, org/repo#12 again";
    let reply = f.paste(text, "", "").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(f.previews(), [[repo_key("repo", 12), repo_key("repo", 11)]]);
    // A copy that lost its links reads from the HTML that kept them.
    let reply = f.paste(ROUNDUP_TXT, ROUNDUP_HTML, "").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let html = crate::intake::read_paste("", Some(ROUNDUP_HTML)).unwrap();
    assert_eq!(f.previews()[1], html.prs);
    assert_eq!(html.prs.len(), 8);
}

#[tokio::test]
async fn intake_preview_refuses_what_it_cant_read_and_asks_serve_nothing() {
    let f = fixture(false).await;
    f.preview_answer(every_outcome(false));
    let long = format!(
        "https://github.com/org/repo/pull/1 {}",
        "x".repeat(256 * 1024)
    );
    let many = (1..=51).fold(String::new(), |all, n| {
        all + &format!("https://github.com/org/repo/pull/{n}\n")
    });
    for (text, want) in [
        (long.as_str(), "the limit is 262144"),
        (
            many.as_str(),
            "the paste names 51 pull requests; the limit is 50",
        ),
        ("nothing to see", "No pull request links in the paste."),
        (
            "see https://example.com/a/b",
            "The paste has 1 link, and it isn't a GitHub pull request.",
        ),
        (
            "see https://example.com/a/b and https://example.com/c/d",
            "The paste has 2 links, and none is a GitHub pull request.",
        ),
    ] {
        let reply = f.paste(text, "", "").await;
        assert_eq!(reply.status, StatusCode::OK);
        let error = paste_error(&reply.body).expect(&reply.body);
        assert!(error.contains(want), "{error}");
        // The card is the paste box again, with the text kept.
        let card = card_of(&reply.body);
        assert!(card.contains(r#"data-intake="paste""#), "{card}");
        assert!(
            card.contains(&maud::html! { (text) }.into_string()),
            "text kept"
        );
    }
    assert!(f.previews().is_empty());
}

#[tokio::test]
async fn intake_preview_copy_message_says_to_select_and_copy_instead() {
    let f = fixture(false).await;
    let reply = f.paste(ROUNDUP_TXT, "", "").await;
    assert_eq!(
        paste_error(&reply.body).as_deref(),
        Some(
            "This looks like Slack's Copy message, which drops links. \
             Select the message and copy it instead."
        )
    );
    insta::assert_snapshot!(readable(&f, card_of(&reply.body)));
    assert!(f.previews().is_empty());
}

#[tokio::test]
async fn intake_preview_rate_limited_keeps_the_text_and_says_the_wait() {
    let f = fixture(false).await;
    *f.serve.previewed.lock().unwrap() =
        Some(crate::Previewed::RateLimited(Duration::from_secs(42)));
    let reply = f.roundup_paste().await;
    assert_eq!(
        paste_error(&reply.body).as_deref(),
        Some("GitHub rate limit; try again in 42 s")
    );
    assert!(card_of(&reply.body).contains("spark rollout"));
    // Its links come back with it.
    let html = r#"<a href="https://github.com/org/repo/pull/11">ring</a>"#;
    let reply = f.paste("ring", html, "").await;
    let field =
        maud::html! { textarea name="html" aria-hidden="true" tabindex="-1" hidden { (html) } };
    assert!(reply.body.contains(&field.into_string()), "{}", reply.body);
    // A wait of under a second still says one.
    *f.serve.previewed.lock().unwrap() =
        Some(crate::Previewed::RateLimited(Duration::from_millis(10)));
    let reply = f.roundup_paste().await;
    assert!(paste_error(&reply.body).unwrap().ends_with("in 1 s"));
}

#[tokio::test]
async fn intake_preview_serve_failing_is_an_error_page() {
    let f = fixture(false).await;
    let reply = f.roundup_paste().await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn intake_preview_suggests_from_the_day_the_browser_sent_else_the_clock() {
    let f = fixture(false).await;
    f.preview_answer(crate::Preview::new(
        vec![preview_row(
            "repo",
            11,
            Some("feat: new thing"),
            crate::Outcome::WillQueue { held: None },
        )],
        vec![],
    ));
    let link = "https://github.com/org/repo/pull/11";
    let reply = f.paste(link, "", "2026-12-09").await;
    let card = card_of(&reply.body);
    assert!(card.contains(r#"value="Pasted Dec 9""#), "{card}");
    assert!(!card.contains("spark rollout"));
    assert!(!card.contains(r#"name="source""#), "{card}");
    // The fixture's clock reads September 23rd, UTC.
    for day in ["", "2026-13-40", "yesterday"] {
        let reply = f.paste(link, "", day).await;
        let card = card_of(&reply.body);
        assert!(card.contains(r#"value="Pasted Sep 23""#), "{day}: {card}");
    }
}

#[tokio::test]
async fn intake_preview_names_the_sender_as_the_source() {
    let f = fixture(false).await;
    f.preview_answer(every_outcome(false));
    // Whole messages, as a copy of them starts: with the sender's header.
    let whole = &PLAIN_TXT[PLAIN_TXT.find("Alex Doe").unwrap()..];
    let reply = f.paste(whole, "", "2026-12-09").await;
    let card = card_of(&reply.body);
    assert!(
        card.contains(r#"name="source" value="Alex Doe's Slack post""#),
        "{card}"
    );
    assert!(card.contains(r#"value="Alex Doe · Dec 9""#), "{card}");
    // The prefill isn't offered again.
    assert!(
        !card.contains(r#"<option value="Alex Doe · Dec 9">"#),
        "{card}"
    );
}

#[tokio::test]
async fn intake_confirm_passes_the_ticked_prs_group_and_source_to_serve() {
    let f = fixture(false).await;
    *f.serve.intaken.lock().unwrap() = Some(crate::Intake::Done(intaken()));
    let reply = f
        .post(
            "/intake",
            &[
                ("key", "org/repo#12"),
                ("key", "https://github.com/org/repo/pull/11"),
                ("key", "org/repo#12"),
                ("label", "  "),
                ("label", "SANIC-3368"),
                ("source", "Quinn's Slack post"),
            ],
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let calls = f.intakes();
    assert_eq!(calls.len(), 1);
    let (keys, label, source) = &calls[0];
    assert_eq!(keys, &[repo_key("repo", 12), repo_key("repo", 11)]);
    assert_eq!(label.as_str(), "SANIC-3368");
    assert_eq!(source.as_deref(), Some("Quinn's Slack post"));
    // A blank source is none.
    f.post(
        "/intake",
        &[("key", "org/repo#1"), ("label", "x"), ("source", " ")],
    )
    .await;
    assert_eq!(f.intakes()[1].2, None);
}

#[tokio::test]
async fn intake_confirm_refuses_what_it_cant_trust_before_asking_serve() {
    let f = fixture(false).await;
    *f.serve.intaken.lock().unwrap() = Some(crate::Intake::Done(intaken()));
    let many_keys: Vec<String> = (1..=51).map(|n| format!("org/repo#{n}")).collect();
    let mut too_many_prs: Vec<(&str, &str)> =
        many_keys.iter().map(|k| ("key", k.as_str())).collect();
    too_many_prs.push(("label", "x"));
    let refused: [(Vec<(&str, &str)>, &str); 9] = [
        (vec![("key", "not a pr"), ("label", "x")], "isn't a PR"),
        (
            vec![
                ("key", "https://github.com.evil.example/org/repo/pull/1"),
                ("label", "x"),
            ],
            "isn't a PR",
        ),
        (
            vec![("key", "org/repo#1"), ("label", "a\u{202e}b")],
            "text-direction",
        ),
        (vec![("key", "org/repo#1")], "name a group"),
        (
            vec![("key", "org/repo#1"), ("label", "   ")],
            "name a group",
        ),
        (vec![("label", "x")], "tick at least one PR"),
        (too_many_prs, "at most 50 pull requests"),
        (
            vec![("key", "org/repo#1"), ("label", "a"), ("label", "b")],
            "name one group",
        ),
        (
            vec![("key", "org/repo#1"), ("label", "a"), ("label", "A")],
            "name one group",
        ),
    ];
    for (fields, why) in refused {
        let reply = f.post("/intake", &fields).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{why}: {}",
            reply.body
        );
        assert!(reply.body.contains(why), "{why}: {}", reply.body);
    }
    assert!(f.intakes().is_empty());
}

#[tokio::test]
async fn intake_confirm_says_what_it_did_in_a_card() {
    let f = fixture(false).await;
    let post = |label: &'static str| {
        let fields = vec![("key", "org/repo#1"), ("label", label)];
        let f = &f;
        async move { f.post("/intake", &fields).await }
    };
    let said = |reply: Reply| {
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let card = card_of(&reply.body).to_owned();
        assert!(card.contains(r#"class="cf ok""#), "{card}");
        assert!(card.contains(r#"href="/""#), "{card}");
        card.replace("&#39;", "'")
    };
    let mut done = intaken();
    done.outcomes = (1..=5).map(manual_held).collect();
    *f.serve.intaken.lock().unwrap() = Some(crate::Intake::Done(done.clone()));
    let card = said(post("SANIC-3368").await);
    assert!(
        card.contains("Added 11 PRs to SANIC-3368 and queued 5 reviews (5 held: manual reviews)."),
        "{card}"
    );

    let from = f.new_label("sanic-speed", None);
    done.over_cap = 3;
    done.closed = true;
    done.moved = vec![
        sanic_store::MovedPr {
            key: repo_key("repo", 1),
            from,
            name: "sanic-speed".into(),
            seq: 1,
        },
        sanic_store::MovedPr {
            key: repo_key("repo", 2),
            from,
            name: "sanic-speed".into(),
            seq: 2,
        },
    ];
    done.finished = vec![from];
    done.held = 0;
    done.queued = 1;
    done.added = 1;
    done.outcomes = vec![];
    *f.serve.intaken.lock().unwrap() = Some(crate::Intake::Done(done));
    let card = said(post("Other").await);
    assert!(
        card.contains("Added 1 PR to Other and queued 1 review."),
        "{card}"
    );
    assert!(
        card.contains("3 not polled: over the 60-PR group cap"),
        "{card}"
    );
    assert!(
        card.contains(
            "Moved org/repo#1, org/repo#2 from sanic-speed, which finished: every PR left in it \
             is settled"
        ),
        "{card}"
    );
    assert!(
        card.contains("Other finished: every PR in it is merged, closed or yours"),
        "{card}"
    );
    // Held for `.claude` is told apart from manual reviews.
    let mut done = intaken();
    done.held = 2;
    done.outcomes = vec![
        (
            repo_key("repo", 1),
            crate::Outcome::WillQueue {
                held: Some(crate::Held::Claude),
            },
        ),
        manual_held(2),
    ];
    *f.serve.intaken.lock().unwrap() = Some(crate::Intake::Done(done));
    let card = said(post("X").await);
    assert!(
        card.contains("(1 held: manual reviews, 1 held: touches .claude)"),
        "{card}"
    );
}

#[tokio::test]
async fn intake_confirm_reports_a_rate_limit_and_a_refusal() {
    let f = fixture(false).await;
    let fields = [("key", "org/repo#1"), ("label", "x")];
    *f.serve.intaken.lock().unwrap() = Some(crate::Intake::RateLimited(Duration::from_secs(9)));
    let reply = f.post("/intake", &fields).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply
            .body
            .contains("GitHub rate limit; nothing was added; try again in 9 s"),
        "{}",
        reply.body
    );
    *f.serve.intaken.lock().unwrap() =
        Some(crate::Intake::Refused(crate::IntakeRefusal::TooManyPrs));
    let reply = f.post("/intake", &fields).await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply.body.contains("at most 50 pull requests at once"),
        "{}",
        reply.body
    );
}

#[tokio::test]
async fn intake_posts_need_the_token_and_the_dashboards_own_origin() {
    let f = fixture(false).await;
    f.preview_answer(every_outcome(false));
    *f.serve.intaken.lock().unwrap() = Some(crate::Intake::Done(intaken()));
    let token = f.token();
    let posts: [(&str, Vec<(&str, &str)>); 3] = [
        (
            "/intake/preview",
            vec![("text", "https://github.com/org/repo/pull/11")],
        ),
        (
            "/intake/found",
            vec![("text", "https://github.com/org/repo/pull/11")],
        ),
        ("/intake", vec![("key", "org/repo#11"), ("label", "x")]),
    ];
    for (uri, fields) in posts {
        let refused = |reply: Reply| {
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{uri}: {}", reply.body);
        };
        refused(f.send(form(uri).body(encode(&fields)).unwrap()).await);
        let mut wrong = fields.clone();
        wrong.push(("csrf", "0000"));
        refused(f.send(form(uri).body(encode(&wrong)).unwrap()).await);
        let mut good = fields.clone();
        good.push(("csrf", token.as_str()));
        let cross_site = Request::post(uri)
            .header(header::HOST, HOST)
            .header("sec-fetch-site", "cross-site")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        refused(f.send(cross_site.body(encode(&good)).unwrap()).await);
        let other_origin = Request::post(uri)
            .header(header::HOST, HOST)
            .header(header::ORIGIN, "https://evil.example")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        refused(f.send(other_origin.body(encode(&good)).unwrap()).await);
    }
    assert!(f.previews().is_empty());
    assert!(f.intakes().is_empty());
    // Opened from another site, the page is only a link to itself.
    let opened = Request::get("/intake")
        .header(header::HOST, HOST)
        .header("sec-fetch-site", "cross-site")
        .body(Body::empty())
        .unwrap();
    let reply = f.send(opened).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.body.contains("<textarea"), "{}", reply.body);
    assert!(reply.body.contains(r#"href="/intake""#), "{}", reply.body);
}

#[tokio::test]
async fn intake_forms_never_skip_their_ask_or_answer_to_y() {
    let f = fixture(false).await;
    f.preview_answer(every_outcome(true));
    for confirm_local_actions in [true, false] {
        f.confirm_local_actions(confirm_local_actions);
        let paste = f.get("/intake").await.body;
        let preview = f.roundup_paste().await.body;
        for html in [&paste, &preview] {
            let card = card_of(html);
            assert!(!card.contains("data-direct"), "{card}");
            assert!(!card.contains(r#"id="confirm""#), "{card}");
            assert!(!card.contains("data-in-place"), "{card}");
        }
    }
}

#[tokio::test]
async fn intake_button_and_key_are_on_every_page_with_the_top_bar() {
    let f = fixture(false).await;
    for uri in ["/", "/pr/org/repo/7", "/queue", "/settings", "/intake"] {
        let page = f.get(uri).await.body;
        assert!(
            page.contains(
                r#"<a class="btn paste" id="paste-batch" href="/intake" data-dialog>Paste a batch<span class="k">b</span></a>"#
            ),
            "{uri}: {page}"
        );
        assert!(
            page.contains("<th><kbd>b</kbd></th><td>paste a batch of PRs from Slack"),
            "{uri}"
        );
        assert!(
            page.contains("<th><kbd>Ctrl/Cmd-Enter</kbd></th><td>paste box: preview; preview: add"),
            "{uri}"
        );
    }
    // The key is the script's: `b` opens the dialog, or the page on a
    // confirm page.
    let script = f.get("/assets/app.js").await.body;
    assert!(script.contains(r#"openDialog((row && row.dataset.paste) || "/intake", true, row)"#));
    assert!(script.contains(r#"go("/intake")"#));
}

/// The link is there with no group at all, and with only past ones.
#[tokio::test]
async fn the_top_bar_links_to_the_groups_on_every_page() {
    let f = fixture(false).await;
    let link = r#"</a><a class="groups-link" href="/groups">Groups</a>"#;
    let run = format!("/pr/org/repo/7/runs/{}/output", f.run);
    let pages = [
        "/",
        "/pr/org/repo/7",
        "/pr/org/repo/8/review-now",
        &run,
        "/queue",
        "/settings",
        "/intake",
        "/groups",
    ];
    for uri in pages {
        let page = f.get(uri).await.body;
        assert_eq!(page.matches(link).count(), 1, "{uri}: {page}");
    }
    let done = f.new_label("Done", None);
    f.store().close_label(done).unwrap();
    for uri in ["/", &format!("/groups/{done}")] {
        let page = f.get(uri).await.body;
        assert_eq!(page.matches(link).count(), 1, "{uri}: {page}");
        assert!(!page.contains("past group"), "{uri}: {page}");
    }
}

/// A paste card says it's reading GitHub, and when the answer fails or never
/// comes it stays, with what was typed, and its button is usable again.
#[tokio::test]
async fn the_paste_cards_say_they_work_and_unlock_when_the_answer_fails() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let between = |from: &str, to: &str| {
        let start = script.find(from).expect(from);
        let end = start + script[start..].find(to).expect(to);
        &script[start..end]
    };
    // The top bar's pattern: a sticky notice, and a status line in the card.
    let capture = between("// GitHub is read now", "// The status line");
    assert!(capture.contains("say(working, true)"), "{capture}");
    assert!(
        capture.contains("intakeLine(form, working, false)"),
        "{capture}"
    );
    // A paste form's request is given up on, so the button doesn't stay grey.
    let send = between("function send(", "// Back to this page reloads it");
    assert!(send.contains("new AbortController()"), "{send}");
    assert!(send.contains("limitMs"), "{send}");
    // A failed or error answer keeps the card and unspends it.
    let dialog = between("function sendFromDialog", "// A paste card that couldn");
    assert_eq!(dialog.matches("stay(").count(), 2, "{dialog}");
    assert!(dialog.contains("AbortError"), "{dialog}");
    let stay = between("function stay(", "// Takes down the notice");
    assert!(stay.contains("unspend(form)"), "{stay}");
    assert!(stay.contains("intakeLine(form, text, true)"), "{stay}");
}

const ROUNDUP_SELECTED_TXT: &str = include_str!("intake/fixtures/roundup-selected.txt");
const PLAIN_HTML: &str = include_str!("intake/fixtures/plain.html");

/// A preview in which every PR the paste names is merged, titled by
/// `title`, as a batch pasted after it all landed reads.
fn all_merged(
    paste: &sanic_core::intake::Paste,
    title: impl Fn(usize) -> String,
) -> crate::Preview {
    let rows = paste
        .prs
        .iter()
        .enumerate()
        .map(|(i, key)| crate::PreviewRow {
            key: key.clone(),
            title: Some(title(i)),
            author: Some("alice".into()),
            outcome: crate::Outcome::Merged,
            stack: None,
        })
        .collect();
    crate::Preview::new(rows, vec![])
}

/// The labels box's value, as the card sends it.
fn label_prefill(card: &str) -> String {
    let marker = r#"id="intake-label" type="text" name="label" list="open-labels" value=""#;
    let from = card.find(marker).expect(card) + marker.len();
    card[from..from + card[from..].find('"').unwrap()].to_owned()
}

#[tokio::test]
async fn intake_preview_of_a_real_roundup_copy_prefills_its_heading() {
    let f = fixture(false).await;
    let paste = crate::intake::read_paste(ROUNDUP_SELECTED_TXT, Some(ROUNDUP_HTML)).unwrap();
    f.preview_answer(all_merged(&paste, |i| format!("fix(ABC-{i}): a change")));
    let reply = f
        .paste(ROUNDUP_SELECTED_TXT, ROUNDUP_HTML, "2026-12-09")
        .await;
    let card = card_of(&reply.body);
    // The heading fills the box; the day is the only other suggestion.
    assert_eq!(label_prefill(card), "launch rollout", "{card}");
    assert!(card.contains(r#"<option value="Pasted Dec 9">"#), "{card}");
    assert!(
        !card.contains(r#"<option value="launch rollout">"#),
        "{card}"
    );
    // Eight PRs, all merged: they're labelled, and nothing is queued, which
    // is not "nothing to add".
    assert_eq!(card.matches(r#"name="key""#).count(), 8, "{card}");
    assert!(card.contains("Add 8 PRs and queue 0 reviews"), "{card}");
    assert!(!card.contains("Nothing would be added."), "{card}");
    assert!(!card.contains("will be held"), "{card}");
    assert!(
        !card.contains("<button class=\"btn go\" type=\"submit\" disabled"),
        "{card}"
    );
}

#[tokio::test]
async fn intake_preview_of_real_plain_lines_prefills_sender_and_offers_the_key() {
    let f = fixture(false).await;
    let paste = crate::intake::read_paste(PLAIN_TXT, Some(PLAIN_HTML)).unwrap();
    let titles: Vec<&str> = PLAIN_TXT
        .lines()
        .filter_map(|line| line.split(" https://").next().filter(|t| *t != line))
        .collect();
    assert_eq!(titles.len(), 11);
    f.preview_answer(all_merged(&paste, |i| titles[i].to_owned()));
    let reply = f.paste(PLAIN_TXT, PLAIN_HTML, "2026-12-09").await;
    let card = card_of(&reply.body);
    // The key is in 5 of the 11 titles, so it's only a suggestion.
    assert_eq!(label_prefill(card), "Alex Doe · Dec 9", "{card}");
    assert!(card.contains(r#"<option value="ABC-100">"#), "{card}");
    assert!(
        card.contains(r#"name="source" value="Alex Doe's Slack post""#),
        "{card}"
    );
    assert_eq!(card.matches(r#"name="key""#).count(), 11, "{card}");
    assert!(card.contains("Add 11 PRs and queue 0 reviews"), "{card}");
    assert!(!card.contains("Nothing would be added."), "{card}");
}

// The group page and Review all left.

fn snapshot_in(repo: &str, number: u32, author: &str, title: &str) -> PrSnapshot {
    let key = PrKey {
        repo: RepoName::parse(repo).unwrap(),
        number,
    };
    PrSnapshot {
        head_sha: format!("head{number}"),
        url: key.url(),
        key,
        ..snapshot(number, author, title)
    }
}

fn stacked(mut snap: PrSnapshot, head: &str, base: &str) -> PrSnapshot {
    snap.head_ref = Some(head.into());
    snap.base_ref = Some(base.into());
    snap
}

impl Fixture {
    /// Stores `snap` as intake does, in `label`, with its head checked clean.
    fn label_pr(&self, label: i64, snap: &PrSnapshot) {
        self.label_unchecked(label, snap);
        self.store()
            .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&[]))
            .unwrap();
    }

    /// [`Fixture::label_pr`], with nothing yet checked of its head.
    fn label_unchecked(&self, label: i64, snap: &PrSnapshot) {
        self.store()
            .record_whole_labelled(snap, None, "me", "default", &[], Some(label))
            .unwrap();
    }

    fn new_label(&self, name: &str, source: Option<&str>) -> i64 {
        let name = sanic_core::label::LabelName::parse(name).unwrap();
        self.store()
            .create_or_reuse_label(&name, source, sanic_store::LabelKind::Review)
            .unwrap()
            .0
    }

    /// A group over the fixture's PRs (7 drafted, 8 left after a failed
    /// review, yours 9, a skipped draft 10), a stack of three, and one PR
    /// of another repo, in that paste order.
    fn group(&self) -> i64 {
        let label = self.new_label("SANIC-3368", Some("Quinn's Slack post"));
        for n in [7, 8, 9, 10] {
            let added = self.store().add_member(label, &key(n), "me").unwrap();
            assert!(added.is_some());
        }
        // Nobody asked you for this one: only the group does.
        let mut base = stacked(snapshot(21, "alice", "Base of stack"), "a", "main");
        base.review_requested = false;
        self.label_pr(label, &base);
        self.label_pr(
            label,
            &stacked(snapshot(22, "alice", "Middle of stack"), "b", "a"),
        );
        self.label_pr(
            label,
            &stacked(snapshot(23, "alice", "Top of stack"), "c", "b"),
        );
        // Quiet since before the window: only a pin has the poller polling it.
        self.label_unchecked(
            label,
            &PrSnapshot {
                updated_at: Some("2026-01-01T00:00:00Z".into()),
                ..snapshot_in("org/other", 5, "bob", "Other repo's")
            },
        );
        label
    }
}

fn position(body: &str, needle: &str) -> usize {
    body.find(needle)
        .unwrap_or_else(|| panic!("no {needle:?} in {body}"))
}

#[tokio::test]
async fn a_stacks_base_branch_shows_what_it_would_hide() {
    let f = fixture(false).await;
    let label = f.new_label("SANIC-3368", None);
    let base = stacked(snapshot(21, "alice", "Base"), "a", "main\u{3164}\u{202e}");
    f.label_pr(label, &base);
    f.label_pr(label, &stacked(snapshot(22, "alice", "Top"), "b", "a"));
    let body = f.get(&format!("/groups/{label}")).await.body;
    assert!(body.contains("on main��<"), "{body}");
}

#[tokio::test]
async fn group_page_lists_members_by_repo_with_stacks_top_first() {
    let f = fixture(false).await;
    let label = f.group();
    let page = f.get(&format!("/groups/{label}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = &page.body;
    assert!(body.contains(r#"data-page="label""#), "{body}");
    assert!(body.contains("SANIC-3368"), "{body}");
    // The head is the name, the bar and the actions: the index row has the
    // source.
    assert!(!body.contains("8 PRs in 2 repos"), "{body}");
    assert!(!body.contains("Quinn's Slack post"), "{body}");
    assert!(
        body.contains("one stack of 3, top first, and 4 loose PRs"),
        "{body}"
    );
    // The stack, top first, then the loose ones; the next repo after.
    let (top, middle, base) = (
        position(body, "Top of stack"),
        position(body, "Middle of stack"),
        position(body, "Base of stack"),
    );
    assert!(top < middle && middle < base, "{body}");
    assert!(
        base < position(body, "Fix &lt;script&gt; escaping"),
        "{body}"
    );
    assert!(position(body, "Fix &lt;script&gt; escaping") < position(body, "Other repo"));
    assert!(body.contains("on #22"), "{body}");
    assert!(body.contains("on main"), "{body}");
    // The paste date is the store's clock, not the fixture's.
    let created = f.store().label(label).unwrap().unwrap().created_at;
    let date = crate::labels::short_date(&created).unwrap();
    let shown = page
        .body
        .replace(&format!("pasted {date}"), "pasted <date>");
    insta::assert_snapshot!(readable(&f, &shown));
}

#[tokio::test]
async fn group_page_shows_closed_member_tags_and_not_polled_reasons() {
    use sanic_core::pr::ClosedAs;

    let f = fixture(false).await;
    let label = f.new_label("Closing", None);
    let approved = Review {
        id: "r-approved".into(),
        author: "me".into(),
        state: ReviewState::Approved,
        body: String::new(),
        submitted_at: "2026-09-23T12:00:00Z".into(),
        commit: Some("head31".into()),
        by_bot: false,
    };
    let merged = PrSnapshot {
        reviews: vec![approved],
        ..snapshot(31, "alice", "Landed")
    };
    for (snap, how) in [
        (merged, ClosedAs::Merged),
        (snapshot(32, "alice", "Dropped"), ClosedAs::Closed),
        (snapshot(33, "alice", "Vanished"), ClosedAs::Gone),
    ] {
        f.store()
            .record_whole_labelled(&snap, Some(how), "me", "default", &[], Some(label))
            .unwrap();
    }
    // Over the cap: the group's PR is labelled, not polled.
    let filler = f.new_label("Filler", None);
    for n in 1..=sanic_store::MAX_LABEL_PINNED {
        f.store()
            .record_whole_labelled(
                &snapshot_in("org/filler", n, "alice", "Filler"),
                None,
                "me",
                "default",
                &[],
                Some(filler),
            )
            .unwrap();
    }
    // Quiet since before the window, so nothing else polls them.
    let quiet = |snap: PrSnapshot| PrSnapshot {
        updated_at: Some("2026-01-01T00:00:00Z".into()),
        ..snap
    };
    f.label_pr(label, &quiet(snapshot(34, "alice", "Over the cap")));
    // Over the cap too, but active inside the window: the poller's own
    // search covers it, so it isn't "not polled".
    let busy = PrSnapshot {
        updated_at: Some("2026-09-22T00:00:00Z".into()),
        ..snapshot(36, "alice", "Over the cap but busy")
    };
    f.label_pr(label, &busy);
    // No profile: a refresh found nothing covers it.
    f.label_pr(
        label,
        &quiet(snapshot_in("org/other", 35, "alice", "Uncovered")),
    );
    f.store()
        .unpin(&PrKey::parse_ref("org/other#35").unwrap())
        .unwrap();

    let page = f.get(&format!("/groups/{label}")).await.body;
    for (tag, tone) in [
        ("Merged", "t-merged"),
        ("Closed", "t-closed"),
        ("Not visible", "t-done"),
    ] {
        let class = format!("{tone} s-dash");
        assert!(page.contains(&stag(&class, tag)), "{tag}: {page}");
    }
    assert!(
        page.contains("not polled: over the 60-PR group cap"),
        "{page}"
    );
    assert!(
        page.contains("not polled: no profile covers org/other"),
        "{page}"
    );
    assert!(page.contains("poll again"), "{page}");
    assert_eq!(
        page.matches("not polled: over the 60-PR").count(),
        1,
        "{page}"
    );

    // An ungrouped group pins nothing, and says so rather than to poll again.
    f.store().close_label(label).unwrap();
    let card = f.get(&format!("/groups/{label}/review-left")).await.body;
    assert!(
        card.contains("the group isn't open: add the PR to an open group"),
        "{card}"
    );
    assert!(!card.contains("Poll again first"), "{card}");
    let page = f.get(&format!("/groups/{label}")).await.body;
    assert!(!page.contains(" not polled: "), "{page}");
    // Its rows are its history: no PR leaves it.
    assert!(!page.contains("remove from group"), "{page}");
}

/// Adds to the fixture's group the cases Review all left sorts: a PR with
/// `.claude` findings, one whose check failed, and one nothing polls.
fn left_out(f: &Fixture, label: i64) {
    f.label_pr(label, &snapshot(41, "alice", "Reaches claude"));
    f.label_pr(label, &snapshot(42, "alice", "Check failed"));
    f.label_pr(
        label,
        &PrSnapshot {
            updated_at: Some("2026-01-01T00:00:00Z".into()),
            ..snapshot(43, "alice", "Not polled")
        },
    );
    let mut store = f.store();
    store
        .record_check(
            &key(41),
            "base",
            "head41",
            Ok(&[sanic_core::hold::Finding::Path(".claude/skills/x".into())]),
        )
        .unwrap();
    store
        .record_check(&key(42), "base", "head42", Err("fetch failed"))
        .unwrap();
    store.unpin(&key(43)).unwrap();
}

#[tokio::test]
async fn review_left_card_includes_left_and_manual_held_and_lists_exclusions() {
    let f = fixture(true).await;
    let label = f.group();
    left_out(&f, label);
    // 22's review is queued, and held by manual reviews, its head checked.
    let queued = {
        let mut store = f.store();
        let req = store.review_request(&key(22)).unwrap().unwrap();
        store.queue_review(&req).unwrap().unwrap()
    };
    let card = f.get(&format!("/groups/{label}/review-left")).await;
    assert_eq!(card.status, StatusCode::OK, "{}", card.body);
    let body = card_of(&card.body);
    let included = [
        "Base of stack",
        "Middle of stack",
        "Top of stack",
        "Fix &lt;script&gt;",
        "WIP: try things",
        "Other repo",
    ];
    let (start, rest) = body.split_once("Not started:").unwrap();
    for title in included {
        assert!(start.contains(title), "{title}: {body}");
    }
    assert!(start.contains("Start 6 reviews?"), "{body}");
    // Posted or drafted, yours and on-its-way PRs aren't listed at all.
    assert!(!body.contains("Add the thing"), "{body}");
    assert!(!body.contains("My change"), "{body}");
    assert!(
        rest.contains("Reaches claude") && rest.contains("touches .claude"),
        "{body}"
    );
    assert!(
        rest.contains("Check failed") && rest.contains("check failed"),
        "{body}"
    );
    assert!(
        rest.contains("Not polled") && rest.contains("not polled: Poll again first"),
        "{body}"
    );
    assert!(rest.contains("/pr/org/repo/41/review-now"), "{body}");
    // The queue order: stack bottom first, then the loose PRs, then the next repo.
    let base = position(start, "Base of stack");
    assert!(base < position(start, "Middle of stack"), "{body}");
    assert!(
        position(start, "Middle of stack") < position(start, "Top of stack"),
        "{body}"
    );
    assert!(
        position(start, "Top of stack") < position(start, "Fix &lt;script&gt;"),
        "{body}"
    );
    assert!(
        position(start, "Fix &lt;script&gt;") < position(start, "Other repo"),
        "{body}"
    );
    // Held by manual reviews alone, 22 starts now, as the rest with a head
    // checked clean do; the other repo's head isn't checked yet.
    assert!(
        body.contains("5 start now, 1 once their .claude check finds nothing"),
        "{body}"
    );
    assert_eq!(
        f.store().queued_review(&key(22)).unwrap().unwrap().id,
        queued.id
    );
}

#[tokio::test]
async fn review_left_card_is_shown_even_with_confirm_local_actions_off() {
    let f = fixture(false).await;
    let label = f.group();
    f.confirm_local_actions(false);
    let card = f.get(&format!("/groups/{label}/review-left")).await;
    let body = card_of(&card.body);
    assert!(body.contains("Start "), "{body}");
    assert!(body.contains(r#"action="/groups/"#), "{body}");
    assert!(!body.contains("data-direct"), "{body}");
}

/// The keys, and those of them that start after their check, the card
/// carries.
fn left_fields(card: &str) -> (String, String) {
    (hidden_value(card, "keys"), hidden_value(card, "later"))
}

#[tokio::test]
async fn review_left_post_re_asks_when_the_set_changed() {
    let f = fixture(false).await;
    let label = f.group();
    let uri = format!("/groups/{label}/review-left");
    let card = f.get(&uri).await.body;
    let (keys, later) = left_fields(&card);

    // A PR gets archived after the card was drawn.
    f.store().set_archived(&key(22), true, "me").unwrap();
    let reply = f.post(&uri, &[("keys", &keys), ("later", &later)]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(f.serve.started_when_checked.lock().unwrap().is_empty());
    let (fresh, fresh_later) = left_fields(&reply.body);
    assert!(!fresh.contains("org/repo#22"), "{fresh}");
    assert!(reply.body.contains("<h1>Start "), "{}", reply.body);

    // Which PRs start now and which after their check counts as the set too.
    assert!(
        !fresh_later.is_empty(),
        "the fixture has one unchecked head"
    );
    let wrong = f.post(&uri, &[("keys", &fresh), ("later", "")]).await;
    assert!(f.serve.started_when_checked.lock().unwrap().is_empty());
    assert!(wrong.body.contains("<h1>Start "));

    let done = f
        .post(&uri, &[("keys", &fresh), ("later", &fresh_later)])
        .await;
    assert!(done.status.is_redirection(), "{}", done.body);
    assert!(!f.serve.started_when_checked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_left_post_asks_serve_once_per_pr_in_queue_order() {
    let f = fixture(false).await;
    let label = f.group();
    left_out(&f, label);
    let uri = format!("/groups/{label}/review-left");
    let card = f.get(&uri).await.body;
    let (keys, later) = left_fields(&card);
    let done = f.post(&uri, &[("keys", &keys), ("later", &later)]).await;
    assert!(done.status.is_redirection(), "{}", done.body);
    let asked: Vec<String> = f
        .serve
        .started_when_checked
        .lock()
        .unwrap()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        asked,
        [
            "org/repo#21",
            "org/repo#22",
            "org/repo#23",
            "org/repo#8",
            "org/repo#10",
            "org/other#5",
        ]
    );
    // Review now is a different call.
    assert!(f.serve.started.lock().unwrap().is_empty());
    let target = location(&done);
    assert!(target.contains("started=6"), "{target}");
    let page = f.get(target).await.body;
    assert!(page.contains("Started 6 reviews; "), "{page}");
    assert!(page.contains(" start after their .claude check."), "{page}");

    // More than a group can hold is refused before anything is read.
    let many = (1..=201)
        .map(|n| format!("org/repo#{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    let refused = f.post(&uri, &[("keys", &many), ("later", "")]).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(f.serve.started_when_checked.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn remove_from_group_then_undo_restores_the_member() {
    let f = fixture(false).await;
    let label = f.group();
    let remove = format!("/groups/{label}/pr/org/repo/22/remove");
    let removed = f.post(&remove, &[]).await;
    assert!(removed.status.is_redirection(), "{}", removed.body);
    let target = location(&removed).to_owned();
    assert!(target.contains("removed=org%2Frepo%2322"), "{target}");
    assert!(f.store().member_seq(label, &key(22)).unwrap().is_none());

    let page = f.get(&target).await.body;
    assert!(
        page.contains("Removed org/repo#22 from the group."),
        "{page}"
    );
    assert!(
        page.contains(&format!("/groups/{label}/pr/org/repo/22/restore")),
        "{page}"
    );
    assert!(!page.contains("Middle of stack"), "{page}");

    // A link naming a PR nobody just removed offers no Undo.
    let forged = f
        .get(&format!("/groups/{label}?removed=org%2Frepo%237"))
        .await
        .body;
    assert!(!forged.contains("/pr/org/repo/7/restore"), "{forged}");
    // Nor does a post for one put anything back.
    let other = f
        .post(&format!("/groups/{label}/pr/org/repo/99/restore"), &[])
        .await;
    assert_eq!(other.status, StatusCode::CONFLICT);
    assert!(f.store().member_seq(label, &key(99)).unwrap().is_none());

    let restored = f
        .post(&format!("/groups/{label}/pr/org/repo/22/restore"), &[])
        .await;
    assert!(restored.status.is_redirection(), "{}", restored.body);
    // At the place it had, which a forged one can't choose.
    assert_eq!(f.store().member_seq(label, &key(22)).unwrap(), Some(6));
    let again = f
        .post(&format!("/groups/{label}/pr/org/repo/22/restore"), &[])
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert!(
        f.get(location(&restored))
            .await
            .body
            .contains("Middle of stack")
    );

    // One that joined another group since stays there, and the Undo says so.
    let elsewhere = f.new_label("Elsewhere", None);
    f.post(&remove, &[]).await;
    f.store().add_member(elsewhere, &key(22), "me").unwrap();
    let stays = f
        .post(&format!("/groups/{label}/pr/org/repo/22/restore"), &[])
        .await;
    assert_eq!(stays.status, StatusCode::CONFLICT, "{}", stays.body);
    assert!(stays.body.contains("is in Elsewhere now"), "{}", stays.body);
    assert!(f.store().member_seq(label, &key(22)).unwrap().is_none());

    // Not a member: nothing to remove.
    let gone = f
        .post(&format!("/groups/{label}/pr/org/repo/99/remove"), &[])
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn poll_again_repins_and_asks_for_a_refresh() {
    let f = fixture(false).await;
    let label = f.group();
    let other = PrKey::parse_ref("org/other#5").unwrap();
    f.store().unpin(&other).unwrap();
    assert!(
        f.get(&format!("/groups/{label}"))
            .await
            .body
            .contains("poll again")
    );

    let again = f
        .post(&format!("/groups/{label}/pr/org/other/5/poll-again"), &[])
        .await;
    assert!(again.status.is_redirection(), "{}", again.body);
    assert!(f.store().is_label_pinned(&other).unwrap());
    assert_eq!(*f.serve.refreshed.lock().unwrap(), [other]);
    let page = f.get(location(&again)).await.body;
    assert!(page.contains("Polling org/other#5 again"), "{page}");

    let gone = f
        .post(&format!("/groups/{label}/pr/org/repo/99/poll-again"), &[])
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn group_more_menu_cards_say_what_closing_drops() {
    let f = fixture(false).await;
    let label = f.group();
    // 21 is only wanted by the group: closing it drops its queued review.
    {
        let mut store = f.store();
        let req = store.review_request(&key(21)).unwrap().unwrap();
        store.queue_review(&req).unwrap().unwrap();
    }
    for what in ["ungroup", "delete"] {
        let card = f.get(&format!("/groups/{label}/{what}")).await;
        assert!(
            card.body.contains("It drops 1 queued review."),
            "{}",
            card.body
        );
    }
    let rename = f.get(&format!("/groups/{label}/rename")).await.body;
    assert!(rename.contains(r#"value="SANIC-3368""#), "{rename}");
    // Taken and invalid names are refused on the card.
    f.new_label("Other", None);
    let taken = f
        .post(&format!("/groups/{label}/rename"), &[("name", "other")])
        .await;
    assert!(
        taken.body.contains("Another group is already called"),
        "{}",
        taken.body
    );
    let empty = f
        .post(&format!("/groups/{label}/rename"), &[("name", "  ")])
        .await;
    assert!(
        empty.body.contains("a label needs a name"),
        "{}",
        empty.body
    );
    let done = f
        .post(&format!("/groups/{label}/rename"), &[("name", "Renamed")])
        .await;
    assert!(done.status.is_redirection());
    assert!(
        f.get(&format!("/groups/{label}"))
            .await
            .body
            .contains("Renamed")
    );

    let ungroup = f.get(&format!("/groups/{label}/ungroup")).await.body;
    assert!(ungroup.contains("Ungroup Renamed?"), "{ungroup}");
    assert!(ungroup.contains("show as ungrouped rows"), "{ungroup}");

    let deleted = f.post(&format!("/groups/{label}/delete"), &[]).await;
    assert!(deleted.status.is_redirection());
    assert_eq!(
        f.get(&format!("/groups/{label}")).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_flagged_run_waiting_for_its_check_says_so_wherever_it_shows() {
    let f = fixture(false).await;
    let label = f.group();
    let other = PrKey::parse_ref("org/other#5").unwrap();
    {
        let mut store = f.store();
        let req = store.review_request(&other).unwrap().unwrap();
        let run = store.queue_review_by_hand(&req, None).unwrap().unwrap();
        assert!(store.mark_start_after_check(run.id).unwrap());
    }
    // The popover says what it waits for.
    let waits = "waits until its head is checked for .claude changes";
    for uri in [format!("/groups/{label}"), "/".to_owned()] {
        let page = f.get(&uri).await.body;
        assert!(page.contains(waits), "{uri}: {page}");
        assert!(
            page.contains(&stag("t-run s-diamond", "Checking .claude")),
            "{uri}"
        );
    }
}

/// A head nothing has checked for `.claude` yet, of a PR with no review
/// queued, says nothing of a check on any page: nothing checks it, and no
/// review waits for it. Once a review of a head is queued, it waits for the
/// check, and every page says so.
#[tokio::test]
async fn an_unchecked_head_says_it_waits_only_once_a_review_waits_for_it() {
    let f = fixture(false).await;
    let label = f.new_label("SANIC-3400", None);
    // Skipped, as a draft, so nothing queues its review.
    let skipped = PrSnapshot {
        is_draft: true,
        ..snapshot_in("org/repo", 40, "alice", "Skipped draft")
    };
    let idle = snapshot_in("org/repo", 41, "alice", "Nothing queued");
    for snap in [&skipped, &idle] {
        f.label_unchecked(label, snap);
        let hold = f.store().claude_hold(&snap.key).unwrap().unwrap();
        assert!(!hold.warns() && !hold.waits(), "{hold:?}");
    }
    let quiet = |page: &str, uri: &str| {
        assert!(!page.contains("claudewait"), "{uri}: {page}");
        assert!(!page.contains("checked for"), "{uri}: {page}");
        assert!(!page.contains("Checking .claude"), "{uri}: {page}");
    };
    let index = f.get("/").await.body;
    assert!(index.contains("Skipped draft"), "{index}");
    assert!(index.contains("Nothing queued"), "{index}");
    quiet(&index, "/");
    for n in [40, 41] {
        for uri in [
            format!("/pr/org/repo/{n}"),
            format!("/pr/org/repo/{n}/review-now"),
        ] {
            let page = f.get(&uri).await;
            assert_eq!(page.status, StatusCode::OK, "{uri}: {}", page.body);
            quiet(&page.body, &uri);
        }
    }
    // Still not a pass: the card asks before it starts anything.
    let card = f.get("/pr/org/repo/41/review-now").await.body;
    assert!(!confirm_tag(&card).contains("data-direct"), "{card}");

    f.store()
        .queue_review(&ReviewRequest {
            key: idle.key.clone(),
            author: "alice".into(),
            profile: "default".into(),
            head_sha: idle.head_sha.clone(),
            base_sha: idle.base_sha.clone(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap();
    let waits = "its review waits until that's done";
    let page = f.get("/pr/org/repo/41").await.body;
    assert!(
        page.contains("claudewait") && page.contains(waits),
        "{page}"
    );
    let index = f.get("/").await.body;
    assert!(
        index.contains("claudewait") && index.contains(waits),
        "{index}"
    );
    assert!(
        index.contains(&stag("t-run s-diamond", "Checking .claude")),
        "{index}"
    );
    // The skipped one still says nothing.
    let page = f.get("/pr/org/repo/40").await.body;
    quiet(&page, "/pr/org/repo/40");
}

/// Every post the group page makes, for an existing group.
fn label_posts(label: i64) -> Vec<String> {
    [
        "rename",
        "close",
        "reopen",
        "delete",
        "review-left",
        "clear-finished",
        "clear-finished/undo",
        "pr/org/repo/22/remove",
        "pr/org/repo/22/restore",
        "pr/org/repo/22/poll-again",
    ]
    .iter()
    .map(|what| format!("/groups/{label}/{what}"))
    .collect()
}

#[tokio::test]
async fn label_posts_without_a_token_are_refused() {
    let f = fixture(false).await;
    let label = f.group();
    for uri in label_posts(label) {
        let reply = f
            .send(
                form(&uri)
                    .body(encode(&[
                        ("name", "x"),
                        ("keys", ""),
                        ("later", ""),
                        ("seq", "1"),
                    ]))
                    .unwrap(),
            )
            .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{uri}");
    }
    assert!(f.serve.started_when_checked.lock().unwrap().is_empty());
    assert!(f.store().label(label).unwrap().unwrap().is_open());
}

#[tokio::test]
async fn label_posts_cross_site_are_refused() {
    let f = fixture(false).await;
    let label = f.group();
    let token = f.token();
    for uri in label_posts(label) {
        let fields = [
            ("csrf", token.as_str()),
            ("name", "x"),
            ("keys", ""),
            ("later", ""),
            ("seq", "1"),
        ];
        let cross = Request::post(&uri)
            .header(header::HOST, HOST)
            .header("sec-fetch-site", "cross-site")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        let reply = f.send(cross.body(encode(&fields)).unwrap()).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{uri}");
    }
    assert!(f.store().label(label).unwrap().is_some());
    assert_eq!(f.store().member_seq(label, &key(22)).unwrap(), Some(6));
}

#[tokio::test]
async fn unknown_label_is_404() {
    let f = fixture(false).await;
    for uri in [
        "/groups/999",
        "/groups/999/review-left",
        "/groups/999/rename",
        "/groups/999/close",
        "/groups/999/delete",
    ] {
        assert_eq!(f.get(uri).await.status, StatusCode::NOT_FOUND, "{uri}");
    }
    for uri in label_posts(999) {
        let reply = f
            .post(
                &uri,
                &[("name", "x"), ("keys", ""), ("later", ""), ("seq", "1")],
            )
            .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}: {}", reply.body);
    }
    assert!(f.serve.started_when_checked.lock().unwrap().is_empty());
}

// The groups as rows of the index's tabs, and the lists of groups.

/// The index's list `id`: `owed` or `mine`.
fn list_of<'a>(body: &'a str, id: &str) -> &'a str {
    let at = position(body, &format!(r#"<section class="list" id="{id}">"#));
    let end = at + position(&body[at..], "</section>");
    &body[at..end]
}

/// The group `label`'s block in `list`: its row and its members, up to the
/// next box.
fn group_block(list: &str, label: i64) -> &str {
    let at = position(list, &format!(r#"id="label-{label}""#));
    let at = list[..at].rfind("<div").unwrap();
    let rest = &list[at..];
    let end = rest[1..]
        .find(r#"<div class="lgroup"#)
        .map_or(rest.len(), |end| end + 1);
    &rest[..end]
}

/// The group `label`'s row, without its members.
fn group_row(list: &str, label: i64) -> &str {
    let block = group_block(list, label);
    &block[..position(block, r#"<div class="lmembers">"#)]
}

#[tokio::test]
async fn group_rows_list_open_groups_in_their_tab() {
    let f = fixture(false).await;
    let older = f.new_label("Older", Some("Quinn"));
    f.label_pr(older, &quiet_snapshot(51, "Old one"));
    let newer = f.new_label("Newer", None);
    f.label_pr(newer, &quiet_snapshot(52, "New one"));
    f.label_pr(newer, &quiet_snapshot(53, "Another"));
    let page = f.get("/").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains(r#"id="groups""#), "{}", page.body);
    let owed = list_of(&page.body, "owed");
    // Review groups are rows of Reviews you owe only.
    assert!(
        !list_of(&page.body, "mine").contains(r#"id="label-"#),
        "{}",
        page.body
    );
    // One line: how many PRs at its end, and the rest in the bar's popover.
    for (label, count, about) in [
        (older, "1 PR", r#"<p class="lb-about">Quinn · pasted "#),
        (newer, "2 PRs", r#"<p class="lb-about">pasted "#),
    ] {
        let row = group_row(owed, label);
        assert!(
            row.contains(&format!(r#"<span class="gcount">{count}</span>"#)),
            "{row}"
        );
        assert!(row.contains(about), "{row}");
        assert!(!row.contains("lb-key"), "{row}");
    }
    // The paste dates are the store's clock, not the fixture's.
    let mut shown = [newer, older]
        .iter()
        .map(|id| group_block(owed, *id))
        .collect::<String>();
    for id in [older, newer] {
        let created = f.store().label(id).unwrap().unwrap().created_at;
        let date = crate::labels::short_date(&created).unwrap();
        shown = shown.replace(&format!("pasted {date}"), "pasted <date>");
    }
    for (id, mask) in [(older, "<older>"), (newer, "<newer>")] {
        for prefix in ["/groups/", "group:", "label-", "group=", r#"data-group=""#] {
            shown = shown.replace(&format!("{prefix}{id}"), &format!("{prefix}{mask}"));
        }
    }
    insta::assert_snapshot!(readable(&f, &shown));
}

/// A PR quiet since before the window, nobody asked you for.
fn quiet_snapshot(number: u32, title: &str) -> PrSnapshot {
    let mut snap = snapshot(number, "alice", title);
    snap.review_requested = false;
    snap
}

/// The counts' popover `id` in `html`: each `(count, word)` it lists, and
/// its sentence.
fn pop_counts(html: &str, id: &str) -> (Vec<(u32, String)>, String) {
    let at = position(
        html,
        &format!(r#"<span class="pop" role="tooltip" id="{id}">"#),
    );
    let pop = &html[at..at + position(&html[at..], "</p>")];
    let (rows, sentence) = pop.split_once(r#"<p class="lb-sentence">"#).unwrap();
    let rows = rows
        .split("<b>")
        .skip(1)
        .map(|part| {
            let (n, rest) = part.split_once("</b> ").unwrap();
            let word = rest.split('<').next().unwrap();
            (n.parse().unwrap(), word.to_owned())
        })
        .collect();
    (rows, sentence.to_owned())
}

/// Each `(count, word)` in the key beside the first group bar in `html`.
fn key_counts(html: &str) -> Vec<(u32, String)> {
    let at = position(html, r#"<span class="lb-key" aria-hidden="true">"#);
    let key = &html[at..];
    // It ends where the line it's in does.
    key[..position(key, "</span></span></span>")]
        .split("<b>")
        .skip(1)
        .map(|part| {
            let (n, rest) = part.split_once("</b> ").unwrap();
            let word = rest.split('<').next().unwrap();
            (n.parse().unwrap(), word.to_owned())
        })
        .collect()
}

/// The `aria-label` of the first group bar in `html`.
fn bar_aria(html: &str) -> &str {
    let at = position(html, r#"<span class="lb-bar" role="img" aria-label=""#);
    let rest = &html[at..];
    let start = position(rest, r#"aria-label=""#) + r#"aria-label=""#.len();
    &rest[start..start + position(&rest[start..], "\"")]
}

impl Fixture {
    /// [`Fixture::group`], with one PR posted, one merged and one queued
    /// besides the fixture's drafted, left and yours.
    fn busy_group(&self) -> i64 {
        use sanic_core::pr::ClosedAs;

        let label = self.group();
        let approved = Review {
            id: "r-approved".into(),
            author: "me".into(),
            state: ReviewState::Approved,
            body: String::new(),
            submitted_at: "2026-09-23T12:00:00Z".into(),
            commit: Some("head31".into()),
            by_bot: false,
        };
        // Posted, merged, and queued, on top of the fixture's drafted, left and yours.
        let posted = PrSnapshot {
            reviews: vec![approved],
            ..snapshot(31, "alice", "Approved")
        };
        self.store()
            .record_whole_labelled(&posted, None, "me", "default", &[], Some(label))
            .unwrap();
        self.store()
            .record_whole_labelled(
                &snapshot(32, "alice", "Landed"),
                Some(ClosedAs::Merged),
                "me",
                "default",
                &[],
                Some(label),
            )
            .unwrap();
        let queued = snapshot(33, "alice", "Waiting");
        self.label_pr(label, &queued);
        {
            let mut store = self.store();
            let req = store.review_request(&queued.key).unwrap().unwrap();
            store.queue_review_by_hand(&req, None).unwrap().unwrap();
        }
        label
    }
}

#[tokio::test]
async fn group_rows_bar_counts_match_the_group_page() {
    let f = fixture(false).await;
    let label = f.busy_group();
    let page = f.get(&format!("/groups/{label}")).await.body;
    let index = f.get("/").await.body;
    let row = group_row(list_of(&index, "owed"), label);
    // The bar's label has every count, zeroes too, in the segments' order.
    let aria = bar_aria(&page);
    let words: Vec<&str> = aria.split(", ").collect();
    assert_eq!(
        words
            .iter()
            .map(|w| w.split_once(' ').unwrap().1)
            .collect::<Vec<_>>(),
        [
            "drafted",
            "left",
            "needs re-review",
            "held",
            "running or queued",
            "approved by others",
            "posted",
            "mergeable",
            "yours",
            "not polled",
            "merged",
            "closed"
        ],
        "{aria}"
    );
    assert!(words.contains(&"0 held"), "{aria}");
    let n = |word: &str| -> u32 {
        words
            .iter()
            .find_map(|w| w.strip_suffix(&format!(" {word}")))
            .unwrap()
            .parse()
            .unwrap()
    };
    // Posted, running or queued and merged are one each; the rest are the fixture's.
    assert_eq!(
        (n("posted"), n("running or queued"), n("merged")),
        (1, 1, 1),
        "{aria}"
    );
    assert!(
        n("drafted") >= 1 && n("left") >= 1 && n("yours") >= 1,
        "{aria}"
    );
    assert_eq!(bar_aria(row), aria, "{row}");
}

#[tokio::test]
async fn a_review_groups_bar_counts_what_others_made_ready_to_merge_apart() {
    use sanic_core::pr::ClosedAs;

    let f = fixture(true).await;
    let label = f.new_label("Chaos control", None);
    let review = |who: &str, commit: &str| Review {
        id: format!("r-{who}-{commit}"),
        author: who.into(),
        state: ReviewState::Approved,
        body: String::new(),
        submitted_at: "2026-09-23T12:00:00Z".into(),
        commit: Some(commit.into()),
        by_bot: false,
    };
    let mergeable = |number, title: &str, reviews: Vec<Review>| PrSnapshot {
        review_decision: Some("APPROVED".into()),
        merge_state: Some("CLEAN".into()),
        reviews,
        ..quiet_snapshot(number, title)
    };
    let theirs = |number| vec![review("knuckles", &format!("head{number}"))];
    let left = mergeable(61, "Left", theirs(61));
    let held = mergeable(62, "Held", theirs(62));
    let mine_too = [theirs(63), vec![review("me", "head63")]].concat();
    let posted = mergeable(63, "You approved it too", mine_too);
    // GitHub's word alone, with nobody's approval on record.
    let nobody = mergeable(64, "Nobody's", vec![]);
    let bot = Review {
        by_bot: true,
        ..review("robotnik", "head65")
    };
    let by_bot = mergeable(65, "A bot's", vec![bot]);
    let blocked = PrSnapshot {
        merge_state: Some("BLOCKED".into()),
        ..mergeable(66, "Approved, blocked", theirs(66))
    };
    let draft = PrSnapshot {
        is_draft: true,
        ..mergeable(67, "Draft", theirs(67))
    };
    for snap in [&left, &held, &posted, &nobody, &by_bot, &blocked, &draft] {
        f.label_pr(label, snap);
    }
    {
        let mut store = f.store();
        let req = store.review_request(&held.key).unwrap().unwrap();
        store.queue_review(&req).unwrap().unwrap();
    }
    for (number, how) in [
        (68, ClosedAs::Merged),
        (69, ClosedAs::Closed),
        (70, ClosedAs::Gone),
    ] {
        f.store()
            .record_whole_labelled(
                &mergeable(number, "Settled", theirs(number)),
                Some(how),
                "me",
                "default",
                &[],
                Some(label),
            )
            .unwrap();
    }

    let page = f.get(&format!("/groups/{label}")).await.body;
    assert_eq!(
        bar_aria(&page),
        "0 drafted, 4 left, 0 needs re-review, 0 held, 0 running or queued, \
         0 approved by others, 1 posted, 2 mergeable, \
         0 yours, 0 not polled, 1 merged, 2 closed"
    );
    // The sentence keeps to your reviews: the posted one and the held one.
    let (_, sentence) = pop_counts(&page, "lb-bar-pop");
    assert_eq!(sentence, "2 of 7 others' PRs reviewed by you or on the way");
    // Only the bar tells them apart: the copy still has them in review and
    // left, and Review all left still offers them.
    let panel = slack_panel(&page);
    let plain = &panel[..position(panel, "</pre>")];
    for (line, count) in [
        ("\n:white_check_mark: You approved it too ", 1),
        ("\n:eyes: Held ", 1),
        ("\n:hourglass: ", 5),
    ] {
        assert_eq!(plain.matches(line).count(), count, "{line}: {plain}");
    }
    let card = f.get(&format!("/groups/{label}/review-left")).await.body;
    for key in [&left.key, &held.key] {
        assert!(card.contains(&key.to_string()), "{key}: {card}");
    }
}

#[tokio::test]
async fn the_counts_popover_lists_only_states_with_prs_then_the_sentence() {
    let f = fixture(false).await;
    let label = f.busy_group();
    let page = f.get(&format!("/groups/{label}")).await.body;
    let index = f.get("/").await.body;
    let row = group_row(list_of(&index, "owed"), label);
    let aria = bar_aria(&page);
    // The popover lists each count but the zeroes, in that order, then the
    // sentence; the page's bar and the index row's say the same.
    let (rows, sentence) = pop_counts(&page, "lb-bar-pop");
    let nonzero: Vec<(u32, String)> = aria
        .split(", ")
        .map(|w| w.split_once(' ').unwrap())
        .map(|(n, word)| (n.parse().unwrap(), word.to_owned()))
        .filter(|(n, _)| *n > 0)
        .collect();
    assert_eq!(rows, nonzero, "{page}");
    assert!(!rows.iter().any(|(_, w)| w == "held"), "{rows:?}");
    assert!(
        sentence.ends_with(" others' PRs reviewed by you or on the way"),
        "{sentence}"
    );
    assert_eq!(pop_counts(row, &format!("gbar-{label}")), (rows, sentence));
    // The key beside the page's bar counts what its popover does, in the
    // same order; the row has no room for one.
    assert_eq!(key_counts(&page), nonzero, "{page}");
    assert!(!row.contains("lb-key"), "{row}");
    assert!(row.contains(r#"<i class="lb-sw lb-good"></i>"#), "{row}");
    assert!(!row.contains("lb-sw lb-held"), "{row}");
    // The bar takes the focus, and its popover describes it.
    assert!(
        row.contains(&format!(
            r#"<span class="lbb" tabindex="0" role="group" aria-label="What the bar counts" aria-describedby="gbar-{label}">"#
        )),
        "{row}"
    );
    // Nothing else opens the counts, on any page that has them.
    let table = f.get("/groups").await.body;
    for html in [&index, &page, &table] {
        assert!(html.contains(r#"class="lbb""#), "{html}");
        assert!(!html.contains("(i)"), "{html}");
    }
}

#[tokio::test]
async fn group_members_show_under_their_row_as_the_filter_and_window_leave_them() {
    let f = fixture(false).await;
    let label = f.new_label("Windowed", None);
    let (spring, marble) = (
        snapshot(61, "alice", "Spring yard"),
        snapshot(62, "alice", "Marble zone"),
    );
    f.label_pr(label, &spring);
    f.label_pr(label, &marble);
    // Quiet since before the window and unpinned, as over the cap: the tab
    // doesn't list it, so the group's "of" doesn't count it either.
    let mut old = snapshot(63, "alice", "Before the window");
    old.updated_at = Some("2026-01-01T00:00:00Z".into());
    f.label_pr(label, &old);
    f.store().unpin(&old.key).unwrap();
    let row_of = |key: &PrKey| format!(r#"data-row data-key="{key}""#);

    let page = f.get("/").await.body;
    let owed = list_of(&page, "owed");
    let block = group_block(owed, label);
    for snap in [&spring, &marble] {
        assert!(block.contains(&row_of(&snap.key)), "{block}");
        // Under its group, not in Ungrouped too.
        assert_eq!(owed.matches(&row_of(&snap.key)).count(), 1, "{owed}");
    }
    assert!(!page.contains(&row_of(&old.key)), "{page}");
    assert!(!block.contains(" of 2 PRs"), "{block}");
    // In the group page's order: the paste's.
    assert!(
        position(block, &row_of(&spring.key)) < position(block, &row_of(&marble.key)),
        "{block}"
    );

    let page = f.get("/?q=spring").await.body;
    let block = group_block(list_of(&page, "owed"), label);
    assert!(block.contains(&row_of(&spring.key)), "{block}");
    assert!(!block.contains(&row_of(&marble.key)), "{block}");
    assert!(
        block.contains(r#"<span class="gcount">1 of 2 PRs</span>"#),
        "{block}"
    );

    // With none of its PRs shown, the row stays, for its actions.
    let page = f.get("/?q=zzz-matches-nothing").await.body;
    let row = group_row(list_of(&page, "owed"), label);
    assert!(
        row.contains(r#"<span class="gcount">0 of 2 PRs</span>"#),
        "{row}"
    );
    // Its bar counts every member, whatever the filter leaves.
    assert!(
        row.contains(r#"aria-label="0 drafted, 2 left, 0 needs re-review, 0 held, 0 running or queued, 0 approved by others, 0 posted, 0 mergeable, 0 yours, 1 not polled"#),
        "{row}"
    );
}

#[tokio::test]
async fn group_rows_count_members_not_polled() {
    let f = fixture(false).await;
    let label = f.new_label("Uncovered", None);
    let mut snap = quiet_snapshot(71, "Nothing covers it");
    snap.updated_at = Some("2026-01-01T00:00:00Z".into());
    f.label_pr(label, &snap);
    f.label_pr(label, &quiet_snapshot(72, "Covered"));
    f.store().unpin(&snap.key).unwrap();

    let page = f.get("/").await.body;
    let row = group_row(list_of(&page, "owed"), label);
    assert!(bar_aria(row).contains(", 1 not polled, "), "{row}");
    assert!(row.contains("<b>1</b> not polled"), "{row}");
    let covered = f.new_label("Covered", None);
    f.label_pr(covered, &quiet_snapshot(73, "Fine"));
    let page = f.get("/").await.body;
    let row = group_row(list_of(&page, "owed"), covered);
    assert!(bar_aria(row).contains(", 0 not polled, "), "{row}");
    assert!(!row.contains("</b> not polled"), "{row}");
}

#[tokio::test]
async fn a_review_group_row_offers_copy_review_all_left_paste_and_more() {
    let f = fixture(false).await;
    let label = f.group();
    let page = f.get("/").await.body;
    let row = group_row(list_of(&page, "owed"), label);
    let at = format!("/groups/{label}");
    // The script reads what its keys act on from the row.
    for attr in [
        format!(r#"data-row data-key="group:{label}" data-href="{at}" data-group="{label}""#),
        format!(r#"data-paste="/intake?group={label}""#),
        format!(r#"data-review-left="{at}/review-left""#),
    ] {
        assert!(row.contains(&attr), "{attr}: {row}");
    }
    assert!(
        row.contains(
            r#"<button class="linkbtn" type="button" data-slack-copy hidden>Copy for Slack"#
        ),
        "{row}"
    );
    assert!(row.contains(r#"<pre class="slack-plain" hidden>"#), "{row}");
    assert!(row.contains("SANIC-3368"), "{row}");
    assert!(row.contains("Review all left "), "{row}");
    for (word, key) in [("Copy for Slack", "C"), ("Paste into group", "b")] {
        assert!(
            row.contains(&format!(
                r#"{word}<span class="rk"> <span class="k">{key}</span></span>"#
            )),
            "{word}: {row}"
        );
    }
    assert!(
        row.contains(r#"<span class="rk"> <span class="k">R</span></span>"#),
        "{row}"
    );
    for action in ["rename", "ungroup", "delete"] {
        assert!(
            row.contains(&format!(r#"href="{at}/{action}" data-dialog"#)),
            "{action}: {row}"
        );
    }
    // More opens the group's page first, with no key of its own; on the page
    // itself it has nothing to open.
    let open = format!(r#"<div class="menu"><a class="linkbtn" href="{at}">Open group</a>"#);
    assert!(row.contains(&open), "{row}");
    let own = f.get(&at).await.body;
    assert!(own.contains(r#"<div class="menu">"#), "{own}");
    assert!(!own.contains("Open group"), "{own}");
    assert!(!row.contains("clear-finished"), "{row}");
    // The preset the row's b opens.
    let dialog = f.get(&format!("/intake?group={label}")).await.body;
    assert!(
        dialog.contains(&format!(
            r#"<input type="hidden" name="group" value="{label}">"#
        )),
        "{dialog}"
    );
}

#[tokio::test]
async fn a_review_group_row_with_nothing_left_offers_no_review_all_left() {
    let f = fixture(false).await;
    let label = f.new_label("Settled", None);
    f.store()
        .record_whole_labelled(
            &snapshot(81, "alice", "Landed"),
            Some(sanic_core::pr::ClosedAs::Merged),
            "me",
            "default",
            &[],
            Some(label),
        )
        .unwrap();
    let page = f.get("/").await.body;
    let owed = list_of(&page, "owed");
    let row = group_row(owed, label);
    assert!(!row.contains("data-review-left"), "{row}");
    assert!(!row.contains("Review all left"), "{row}");

    // With no PR listed, the group rows come first, then the tab says so.
    for snap in fixture_prs() {
        f.store().set_archived(&snap.key, true, "me").unwrap();
    }
    let page = f.get("/").await.body;
    let owed = list_of(&page, "owed");
    let empty = owed.find("No reviews requested.").expect(owed);
    assert!(owed.find("lgroup").unwrap() < empty, "{owed}");
}

#[tokio::test]
async fn no_group_rows_without_an_open_group_and_the_refresh_brings_them() {
    let f = fixture(false).await;
    assert!(!f.get("/").await.body.contains(r#"id="label-"#));

    let done = f.new_label("Done", None);
    f.store().close_label(done).unwrap();
    let page = f.get("/").await.body;
    assert!(!page.contains(r#"id="label-"#), "{page}");
    // The rows are in the lists, so the lists' refresh brings them.
    assert!(!crate::filter::REFRESHED.contains("#groups"));
    assert!(page.contains(r#"<div id="panes" hx-get="/""#), "{page}");

    let fresh = f.new_label("Fresh", None);
    let page = f.get("/").await.body;
    let panes = &page[position(&page, r#"<div id="panes""#)..];
    assert!(panes.contains(&format!(r#"id="label-{fresh}""#)), "{page}");
}

#[tokio::test]
async fn the_script_folds_group_rows_and_acts_on_the_selected_one() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    for needle in [
        // A folded group's members are skipped by j/k; its row stays.
        r#"row.closest("details:not([open]), .lgroup.folded > .lmembers")"#,
        // h/l and Left/Right fold and unfold, remembered by id.
        r#"case "ArrowLeft":"#,
        r#"document.querySelectorAll("details.grp[id], .lgroup[id]")"#,
        // Ticks are kept by row, and a refresh puts them back.
        "showSlackCopy(document);\n    drawTicks();",
        r##"document.querySelectorAll("#panes [data-copy]")"##,
        // b pastes into the selected group; R, C and X act on it.
        r#"openDialog((row && row.dataset.paste) || "/intake", true, row)"#,
        "openDialog(row.dataset.reviewLeft, false, row)",
        "copyForSlack(row)",
        // On a group's page, they act on its actions.
        r#"if (page === "label") return document.getElementById("lb-acts");"#,
        // The bar opens the counts' popover; d focuses it.
        r#"const OPENERS = ".rb, .pp, .lbb, .ciopt";"#,
        r#"const kinds = e.key === "v" ? [".rb", ".ciopt"] : [".pp, .lbb"];"#,
        // A click folds the group but on what's its own there, its name
        // and bar not among them, and is remembered as the button's is.
        r#"const OWN_ON_GROUP = "button, input, summary, .a, .pop";"#,
        "e.target.closest(folds ? OWN_ON_GROUP : OWN_TARGET)",
        "    setOpen(group, open);\n    recordGroup(group, open);\n  }",
        // Enter on the row does what a click does, never opening its page.
        "          toggleGroup(row);\n          draw(false);\n          break;",
        // On its focused name, Enter's click is the row's, as a mouse's is;
        // the browser keeps only what opens a link elsewhere.
        "      if (e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;\n      e.preventDefault();",
        // The ungrouped PRs' row folds its box as a group's does.
        r#"row.matches(".lgroup > [data-row]")"#,
        // But not the click that closes a More menu, nor does More keep the
        // focus from a click, so Enter still folds the row.
        "if (!e.altKey && dismissed !== e) toggleGroup(row);",
        // A mouse's click selects the row, whose actions then go with the mouse.
        r#"clicked = e.detail > 0 && e.pointerType !== "touch" ? idOf(row) : null;"#,
        "if (!selected.includes(clicked)) clicked = null;",
        "if (e.detail > 0) fold.blur();",
        "if (more) more.blur();",
        r#"row.querySelector(".gclear")"#,
        // What a group row starts on the index lands with a push, so Back
        // comes back to the index: the row's own forms, and the cards its
        // keys and links open.
        r#"return (page === "index" || page === "groups") && Boolean(el && el.closest && el.closest("[data-group]"));"#,
        "openDialog(link.href, Date.now() - shown >= SETTLE_MS, link)",
        r#"if (fromGroupRow(row)) card.dataset.fromRow = "";"#,
        r#"if (away && (fromGroupRow(form) || form.closest(".cf[data-from-row]"))) here.assign(to.href);"#,
        // Settling hands a group its served class back; its fold is put back.
        "applyGroups();\n    draw(false);",
        // The refresh refocuses the bar by its popover, and moving rows
        // closes any popover.
        r#"reopen = popover(active) ? active.getAttribute("aria-describedby") : null;"#,
        "const opener = pop && pop.closest(OPENERS);",
        r#"active.matches("button[data-copy], button[data-hold-toggle], #threads-resolved > summary") || popover(active)"#,
    ] {
        assert!(script.contains(needle), "{needle}");
    }
    // The strip is gone, and its key with it.
    assert!(!script.contains("#groups"));
}

/// A refresh swaps the rows out from under a resting mouse; the browser
/// calls the new ones hovered only a paint later, and htmx's settle hands
/// an element with an id its served class back, so the script marks what
/// was hovered and puts things back after the settle.
#[tokio::test]
async fn the_refresh_keeps_a_hovered_row_and_popover_steady() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    for needle in [
        r#"const HOVERABLE = ".ib:hover, .ib > .t a:hover, .aip:hover, .gtable [data-row]:hover, " + HOVERED;"#,
        "    noteHovered();\n    const active = document.activeElement;",
        "document.querySelectorAll(HOVERED).forEach(place);\n    applyHovered();",
        r#"["mousemove", "mouseover", "mouseout"].forEach(function (type) {"#,
        "    applyHovered();\n    const focused = popover(document.activeElement);\n    if (focused) place(focused);",
    ] {
        assert!(script.contains(needle), "{needle}");
    }
    let style = f.get("/assets/style.css").await.body;
    for needle in [
        ".ib:hover,\n.ib.hov {",
        ".ib.hov > .a,\n.ib.selected > .a,",
        ".ib[data-status=\"held\"]:not(:hover, .hov, .selected, :focus-within) > .a {",
        ".rb.hov > .pop,",
        ".pp.hov > .pop,",
        ".lbb.hov .pop,",
        ".aip.hov > .pop,",
        ".ib > .t a.hov {",
        ".lgroup:is(:hover, :has(.hov)) {",
    ] {
        assert!(style.contains(needle), "{needle}");
    }
}

/// Esc with nothing else to take it clears the selected row, on the index
/// and a group's page; an open More menu closes first, and the help says
/// so on both.
#[tokio::test]
async fn esc_clears_the_selection_when_nothing_else_takes_it() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let esc = &script[script.find(r#"case "Escape": {"#).unwrap()..];
    let esc = &esc[..esc.find("case \"q\":").unwrap()];
    // After a result card's way back, and the More menu.
    let back = esc.find("main .cf #cancel").unwrap();
    let more = esc
        .find(r#"document.querySelectorAll("details.more[open]")"#)
        .unwrap();
    let clear = esc
        .find(
            r#"if ((page === "index" || page === "label" || page === "groups") && currentRow()) {"#,
        )
        .unwrap();
    assert!(back < more && more < clear, "{esc}");
    assert!(
        esc.contains("selected[focus] = undefined;\n          draw(false);"),
        "{esc}"
    );
    // Everything that took Esc before still comes first: the help, the
    // dropdowns, text boxes, the filter, a dialog, a confirm page and an
    // open popover all return before the switch.
    let switch = script
        .find("    switch (e.key) {\n      case \"?\":")
        .unwrap();
    for earlier in [
        "if (!help.hidden) {",
        r#"if (e.key === "Escape" && e.target instanceof Element) {"#,
        "if (inTextField(e.target)) {",
        r##"if (e.target.closest && e.target.closest("#filter")) {"##,
        "if (dialogOpen()) {",
        r#"if (page === "confirm") {"#,
        r#"if (e.key === "Escape" && popover(document.activeElement)) {"#,
    ] {
        assert!(script.find(earlier).unwrap() < switch, "{earlier}");
    }
    let help = "<kbd>Esc</kbd></th><td>clear the selection, when nothing else is open</td>";
    let index = f.get("/").await.body;
    assert!(index.contains(help), "{index}");
    let label = f.group();
    let page = f.get(&format!("/groups/{label}")).await.body;
    assert!(page.contains(help), "{page}");
}

#[tokio::test]
async fn past_groups_come_last_and_are_history_only() {
    let f = fixture(false).await;
    let label = f.group();
    f.new_label("Still open", None);
    f.store().close_label(label).unwrap();
    let finished = f.new_label("All settled", None);
    f.label_pr(finished, &quiet_snapshot(91, "Anything"));
    f.store()
        .mark_closed(&key(91), sanic_core::pr::ClosedAs::Merged, "me")
        .unwrap();

    let body = f.get("/groups").await.body;
    let at = position(&body, r#"<tbody id="past">"#);
    let past = &body[at..at + position(&body[at..], "</tbody>")];
    assert!(position(&body, ">Still open</a>") < at, "{body}");
    assert!(!past.contains("Still open"), "{past}");
    assert!(past.contains("SANIC-3368"), "{past}");
    assert!(
        past.contains(r#"<td title="Ungrouped by you">ungrouped "#),
        "{past}"
    );
    assert!(
        past.contains(r#"<td title="Every PR settled">finished "#),
        "{past}"
    );
    assert!(past.contains(r#"<td class="gnum">8</td>"#), "{past}");
    let main = &body[body.find("<main>").unwrap()..];
    assert!(!main.contains("/reopen"), "{main}");
    assert!(!main.contains("<form"), "{main}");

    // The page of past groups there was goes to them.
    for closed in ["1", "true"] {
        let old = f.get(&format!("/groups?closed={closed}")).await;
        assert!(old.status.is_redirection(), "{}", old.body);
        assert_eq!(location(&old), "/groups#past");
    }
    assert!(!body.contains("closed=1"), "{body}");
    assert!(f.get("/groups?closed=0").await.body.contains("Still open"));
    // There's no reopening.
    let reopen = f.post(&format!("/groups/{label}/reopen"), &[]).await;
    assert_eq!(reopen.status, StatusCode::NOT_FOUND, "{}", reopen.body);
    assert!(!f.store().label(label).unwrap().unwrap().is_open());

    for bad in ["bogus", "2", "yes"] {
        let reply = f.get(&format!("/groups?closed={bad}")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

/// Ungroup releases the members, which show as ungrouped rows, and its
/// Undo groups them again, once, behind the token like every post.
#[tokio::test]
async fn ungroup_releases_members_and_undo_groups_them_again() {
    let f = fixture(false).await;
    let label = f.group();
    let uri = format!("/groups/{label}/ungroup");
    let bare = f.send(form(&uri).body(encode(&[])).unwrap()).await;
    assert_eq!(bare.status, StatusCode::FORBIDDEN);
    assert!(f.store().label(label).unwrap().unwrap().is_open());

    let ungrouped = f.post(&uri, &[]).await;
    assert!(ungrouped.status.is_redirection(), "{}", ungrouped.body);
    assert!(f.store().membership(&key(7)).unwrap().is_none());
    let page = f.get(location(&ungrouped)).await.body;
    assert!(page.contains("Ungrouped by you, "), "{page}");
    assert!(
        page.contains("Ungrouped SANIC-3368: its PRs show as ungrouped rows now."),
        "{page}"
    );
    let undo = format!(r#"action="/groups/{label}/ungroup/undo""#);
    assert!(page.contains(&undo), "{page}");
    // History only: no Ungroup, and no Reopen.
    assert!(
        !page.contains(&format!(r#"href="/groups/{label}/ungroup""#)),
        "{page}"
    );
    assert!(!page.contains("Reopen"), "{page}");
    // A made-up link offers no Undo.
    let other = f.new_label("Other", None);
    let forged = f.get(&format!("/groups/{other}?ungrouped=1")).await.body;
    assert!(!forged.contains("/ungroup/undo"), "{forged}");
    // Ungrouping again is refused.
    let again = f.post(&uri, &[]).await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);

    let undone = f.post(&format!("/groups/{label}/ungroup/undo"), &[]).await;
    assert!(undone.status.is_redirection(), "{}", undone.body);
    assert!(f.store().label(label).unwrap().unwrap().is_open());
    assert_eq!(
        f.store().membership(&key(7)).unwrap().map(|m| m.label),
        Some(label)
    );
    let page = f.get(location(&undone)).await.body;
    assert!(page.contains("Grouped again. "), "{page}");
    // Once.
    let twice = f.post(&format!("/groups/{label}/ungroup/undo"), &[]).await;
    assert_eq!(twice.status, StatusCode::CONFLICT, "{}", twice.body);

    // A PR that joined another group since stays there, and a name taken
    // since refuses the Undo.
    f.post(&uri, &[]).await;
    f.store().add_member(other, &key(7), "me").unwrap();
    let undone = f.post(&format!("/groups/{label}/ungroup/undo"), &[]).await;
    assert!(undone.status.is_redirection(), "{}", undone.body);
    assert_eq!(
        f.store().membership(&key(7)).unwrap().map(|m| m.label),
        Some(other)
    );
    f.post(&uri, &[]).await;
    let rival = f.new_label("sanic-3368", None);
    let taken = f.post(&format!("/groups/{label}/ungroup/undo"), &[]).await;
    assert_eq!(taken.status, StatusCode::CONFLICT, "{}", taken.body);
    assert!(
        taken.body.contains("another open group has its name"),
        "{}",
        taken.body
    );
    // The refusal didn't spend the Undo: with the name free, it works.
    f.store().delete_label(rival).unwrap();
    let freed = f.post(&format!("/groups/{label}/ungroup/undo"), &[]).await;
    assert!(freed.status.is_redirection(), "{}", freed.body);
    assert!(f.store().label(label).unwrap().unwrap().is_open());
}

#[tokio::test]
async fn group_rows_escape_label_names() {
    let f = fixture(false).await;
    let name = "<script>alert(1)</script>";
    let label = f.new_label(name, Some("<img src=x onerror=alert(1)>"));
    f.label_pr(label, &quiet_snapshot(91, "Anything"));

    let page = f.get("/").await.body;
    let strip = group_block(list_of(&page, "owed"), label);
    assert!(!strip.contains("<script"), "{strip}");
    assert!(!strip.contains("<img"), "{strip}");
    assert!(
        strip.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{strip}"
    );
    assert!(
        strip.contains("&lt;img src=x onerror=alert(1)&gt;"),
        "{strip}"
    );
    assert!(!strip.contains(" style="), "{strip}");

    f.store().close_label(label).unwrap();
    let closed = f.get("/groups").await.body;
    assert!(!closed.contains("<script>alert"), "{closed}");
    assert!(
        closed.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{closed}"
    );
}

/// The text Copy for Slack copies, which a group page's actions carry
/// hidden.
fn slack_panel(body: &str) -> &str {
    let start = position(body, r#"<pre class="slack-plain" hidden>"#);
    let html = start + position(&body[start..], r#"<pre class="slack-html" hidden>"#);
    let end = html + position(&body[html..], "</pre>");
    &body[start..end]
}

#[tokio::test]
async fn slack_group_page_panel_has_the_copy_and_nothing_private() {
    let f = fixture(false).await;
    let label = f.group();
    f.label_pr(label, &snapshot(31, "alice", "@here deploy <!channel> now"));
    f.label_pr(label, &snapshot(32, "alice", "Clean title"));
    let page = f.get(&format!("/groups/{label}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = &page.body;

    // The button is hidden until the script unhides it; the text is in
    // the actions the refresh swaps, and no panel shows it.
    assert!(body.contains("data-slack-copy hidden"), "{body}");
    assert!(
        body.contains(r##"hx-select-oob="#lb-name,#lb-acts,#lb-state""##),
        "{body}"
    );
    assert!(!body.contains("What Copy for Slack puts"), "{body}");
    assert!(!body.contains("lb-slack"), "{body}");

    let panel = slack_panel(body);
    assert!(
        position(body, r#"id="lb-acts""#) < position(body, r#"<pre class="slack-plain""#),
        "{body}"
    );
    assert!(
        panel.contains(":memo: Add the thing https://github.com/org/repo/pull/7"),
        "{panel}"
    );
    assert!(
        panel
            .contains(":hourglass: Fix &lt;script&gt; escaping https://github.com/org/repo/pull/8"),
        "{panel}"
    );
    assert!(
        panel.contains(":hourglass: Clean title https://github.com/org/repo/pull/32"),
        "{panel}"
    );
    // A draft says so beside where its review is.
    assert!(
        panel.contains(
            ":hourglass: :construction: WIP: try things https://github.com/org/repo/pull/10"
        ),
        "{panel}"
    );
    // Defanged.
    assert!(
        panel.contains(":hourglass: here deploy channel now https://github.com/org/repo/pull/31"),
        "{panel}"
    );
    assert!(!panel.contains("@here"), "{panel}");
    assert!(!panel.contains("&lt;!"), "{panel}");

    // The HTML flavour is escaped text, never markup in the page.
    assert!(
        panel.contains(r#"<pre class="slack-html" hidden>"#),
        "{panel}"
    );
    assert!(panel.contains("&lt;blockquote&gt;• :hourglass:"), "{panel}");
    assert!(!panel.contains("<li>"), "{panel}");
    assert!(!panel.contains("<ul>"), "{panel}");

    // Not what drafts say, and not your own PR.
    assert!(!panel.contains("Mostly fine"), "{panel}");
    assert!(!panel.contains("Why `m`?"), "{panel}");
    assert!(!panel.contains("isn't in the diff"), "{panel}");
    assert!(!panel.contains("My change"), "{panel}");
    assert!(!panel.contains("org/repo/pull/9\n"), "{panel}");
    assert!(!panel.contains("org/repo/pull/9&"), "{panel}");
    assert!(!panel.contains("org/repo/pull/9<"), "{panel}");
    assert!(!panel.contains("alice"), "{panel}");

    // What the page shows around it uses no emoji glyphs.
    assert!(
        !body
            .chars()
            .any(|c| ('\u{1f300}'..='\u{1faff}').contains(&c)),
        "{body}"
    );
}

#[tokio::test]
async fn slack_group_page_uses_the_configured_emoji() {
    let f = fixture(false).await;
    let label = f.group();
    let page = f.get(&format!("/groups/{label}")).await;
    let panel = slack_panel(&page.body);
    assert!(panel.contains(":memo: Add the thing"), "{panel}");

    f.slack_emoji(SlackEmoji {
        drafted: ":pencil:".into(),
        left: ":+1:".into(),
        ..SlackEmoji::default()
    });
    let page = f.get(&format!("/groups/{label}")).await;
    let panel = slack_panel(&page.body);
    assert!(panel.contains(":pencil: Add the thing"), "{panel}");
    assert!(panel.contains(":+1: Fix &lt;script&gt;"), "{panel}");
    assert!(!panel.contains(":memo:"), "{panel}");
    assert!(!panel.contains(":hourglass:"), "{panel}");
}

#[tokio::test]
async fn slack_group_page_leaves_out_a_group_of_only_your_prs() {
    let f = fixture(false).await;
    let label = f.new_label("Mine", None);
    f.store().add_member(label, &key(9), "me").unwrap();
    let page = f.get(&format!("/groups/{label}")).await;
    let panel = slack_panel(&page.body);
    assert!(panel.contains(">Mine\n</pre>"), "{panel}");
    assert!(!panel.contains("org/repo"), "{panel}");
    assert!(!panel.contains("My change"), "{panel}");
}

/// Leaving your PRs out of a review group's copy leaves no trace of them: no
/// repo or stack with nothing in it, and a stack cut to one PR reads as a
/// lone one.
#[tokio::test]
async fn slack_copy_of_a_review_group_closes_up_where_your_prs_were() {
    let f = fixture(false).await;
    let label = f.new_label("Star light", None);
    let pr = |repo, number, author, title| snapshot_in(repo, number, author, title);
    for snap in [
        stacked(pr("sanic/zone", 1, "alice", "Act one"), "a", "main"),
        stacked(pr("sanic/zone", 2, "me", "My act two"), "b", "a"),
        pr("sanic/zone", 3, "me", "My loose act"),
        pr("sanic/mine", 4, "me", "My zone"),
        pr("sanic/rings", 5, "alice", "Collect rings"),
    ] {
        f.label_pr(label, &snap);
    }
    let copied = |body: &str| {
        let text = |name: &str| {
            let open = format!(r#"<pre class="slack-{name}" hidden>"#);
            let from = position(body, &open) + open.len();
            body[from..from + position(&body[from..], "</pre>")].to_owned()
        };
        [text("plain"), text("html").replace("&quot;", "\"")]
    };
    let page = f.get(&format!("/groups/{label}")).await.body;
    let [plain, html] = copied(&page);
    assert_eq!(
        plain,
        "Star light\n\
         sanic/zone\n\
         :hourglass: Act one https://github.com/sanic/zone/pull/1\n\
         \n\
         sanic/rings\n\
         :hourglass: Collect rings https://github.com/sanic/rings/pull/5\n"
    );
    assert_eq!(
        html.replace("&lt;", "<").replace("&gt;", ">"),
        concat!(
            "<p><b>Star light</b></p><p><i>sanic/zone</i></p>",
            r#"<ul><li>:hourglass: <a href="https://github.com/sanic/zone/pull/1">Act one</a></li></ul>"#,
            "<p><i>sanic/rings</i></p>",
            r#"<ul><li>:hourglass: <a href="https://github.com/sanic/rings/pull/5">Collect rings</a></li></ul>"#,
        )
    );
    let index = f.get("/").await.body;
    assert_eq!(
        copied(group_row(list_of(&index, "owed"), label)),
        [plain, html]
    );

    // One in the middle of a stack leaves the rest a stack.
    let top = stacked(pr("sanic/zone", 6, "alice", "Act three"), "c", "b");
    f.label_pr(label, &top);
    let [plain, html] = copied(&f.get(&format!("/groups/{label}")).await.body);
    assert!(
        plain.starts_with(
            "Star light\n\
             sanic/zone\n\
             :hourglass: Act three https://github.com/sanic/zone/pull/6\n\
             :hourglass: Act one https://github.com/sanic/zone/pull/1\n\
             \n\
             sanic/rings\n"
        ),
        "{plain}"
    );
    assert_eq!(html.matches("blockquote&gt;").count(), 2, "{html}");
    assert!(!html.contains("My "), "{html}");
}

#[tokio::test]
async fn slack_help_lists_the_copy_key_on_group_pages() {
    let f = fixture(false).await;
    let label = f.group();
    let group = f.get(&format!("/groups/{label}")).await.body;
    assert!(
        help_of(&group).contains("<th><kbd>C</kbd></th><td>Copy for Slack</td>"),
        "{group}"
    );
    // On the index, it's the selected group row's.
    let index = f.get("/").await.body;
    let help = help_of(&index);
    let group_keys = &help[position(help, "The selected group")..];
    assert!(
        group_keys.contains("<th><kbd>C</kbd></th><td>Copy for Slack, with the ticked groups</td>"),
        "{index}"
    );
    assert!(
        group_keys.contains("<th><kbd>t/T</kbd></th><td>tick it"),
        "{index}"
    );
}

#[tokio::test]
async fn help_on_a_group_page_leaves_out_the_row_keys_it_lacks() {
    let f = fixture(false).await;
    let label = f.group();
    let group = help_of(&f.get(&format!("/groups/{label}")).await.body).to_owned();
    for key in ["r", "x", "v", "d"] {
        assert!(
            group.contains(&format!("<kbd>{key}</kbd>")),
            "{key}: {group}"
        );
    }
    for key in ["i", "c"] {
        assert!(
            !group.contains(&format!("<kbd>{key}</kbd>")),
            "{key}: {group}"
        );
    }
}

/// Where the dashboard keeps PR 10's diff at its head.
fn head_diff_path(f: &Fixture) -> std::path::PathBuf {
    f.data
        .path()
        .join("head-diffs/org/repo/10/head10-base.diff")
}

/// Lets the fixture's spawned fetches run until `done` says they have.
async fn until(done: impl Fn() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the fetch never landed");
}

#[tokio::test]
async fn a_pr_no_run_has_a_diff_of_shows_its_diff_from_the_mirror() {
    let f = fixture(false).await;
    f.mirror
        .diffs
        .lock()
        .unwrap()
        .insert("head10".into(), DIFF.into());
    let page = f.get("/pr/org/repo/10?view=files").await;
    assert_eq!(page.status, StatusCode::OK);
    let body = &page.body;
    assert!(!body.contains("runpending"), "{body}");
    let tabs = &body[body.find(r#"<nav class="views""#).unwrap()..];
    let tabs = &tabs[..tabs.find("</nav>").unwrap()];
    assert!(tabs.contains(">Review</a>"), "{tabs}");
    assert!(
        tabs.contains(r#"Files changed <span class="cnt">1</span>"#),
        "{tabs}"
    );
    // Read now, so nothing polls.
    assert!(body.contains(r#"<div id="prdiff">"#), "{body}");
    let view = files_view(body);
    assert!(
        view.contains("The PR's diff, read from the local mirror, at <code>head10</code>"),
        "{view}"
    );
    assert!(!view.contains("id=\"draft-"), "{view}");
    assert!(f.mirror.fetched.lock().unwrap().is_empty());
    insta::assert_snapshot!(readable(&f, view));

    // It's kept, and a file loads from it on its own.
    assert_eq!(std::fs::read_to_string(head_diff_path(&f)).unwrap(), DIFF);
    let file = f
        .get("/pr/org/repo/10/head/head10/base/file?path=src%2Flib.rs")
        .await;
    assert_eq!(file.status, StatusCode::OK, "{}", file.body);
    assert!(file.body.contains("println!"), "{}", file.body);
    let other = f
        .get("/pr/org/repo/10/head/other/base/file?path=src%2Flib.rs")
        .await;
    assert_eq!(other.status, StatusCode::NOT_FOUND, "{}", other.body);

    // A file still loads once the base has moved on: the page named the
    // base its diff is on.
    let moved = PrSnapshot {
        is_draft: true,
        base_sha: "base2".into(),
        ..snapshot(10, "carol", "WIP: try things")
    };
    f.store()
        .record_whole(&moved, "me", "default", &[])
        .unwrap();
    let file = f
        .get("/pr/org/repo/10/head/head10/base/file?path=src%2Flib.rs")
        .await;
    assert_eq!(file.status, StatusCode::OK, "{}", file.body);

    // Archiving the PR prunes it.
    f.post(
        "/pr/org/repo/10/archive",
        &[("archived", "true"), ("next", "pr")],
    )
    .await;
    assert!(!head_diff_path(&f).parent().unwrap().exists());
}

#[tokio::test]
async fn keeping_a_head_diff_removes_only_stale_partials_and_archiving_all() {
    let f = fixture(false).await;
    f.mirror
        .diffs
        .lock()
        .unwrap()
        .insert("head10".into(), DIFF.into());
    let dir = head_diff_path(&f).parent().unwrap().to_owned();
    std::fs::create_dir_all(&dir).unwrap();
    let older = dir.join("head9-base.diff");
    std::fs::write(&older, DIFF).unwrap();
    // One a killed writer left long ago, and one another page is writing.
    let left = dir.join("head10-base.1-0.partial");
    let writing = dir.join("head10-base.2-0.partial");
    for partial in [&left, &writing] {
        std::fs::write(partial, "diff --git").unwrap();
    }
    std::fs::File::options()
        .write(true)
        .open(&left)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_hours(1))
        .unwrap();

    let page = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(page.contains("println!"), "{page}");
    assert!(head_diff_path(&f).exists());
    assert!(!older.exists());
    assert!(!left.exists());
    assert!(writing.exists());

    // Archiving removes the PR's dir, the partial still there with it.
    f.post(
        "/pr/org/repo/10/archive",
        &[("archived", "true"), ("next", "pr")],
    )
    .await;
    assert!(!dir.exists());
}

#[tokio::test]
async fn a_kept_head_diff_is_shown_without_the_mirror() {
    let f = fixture(false).await;
    let path = head_diff_path(&f);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, DIFF).unwrap();
    let page = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(
        page.contains("The PR's diff, read from the local mirror, at <code>head10</code>"),
        "{page}"
    );
    assert!(page.contains("println!"), "{page}");
    assert!(f.mirror.fetched.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_head_the_mirror_lacks_is_fetched_once_while_the_page_polls() {
    let f = fixture(false).await;
    f.mirror
        .remote
        .lock()
        .unwrap()
        .insert("head10".into(), DIFF.into());
    let hold = Arc::new(tokio::sync::Notify::new());
    *f.mirror.hold.lock().unwrap() = Some(Arc::clone(&hold));

    let page = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(
        page.contains(
            r##"<div id="prdiff" hx-get="/pr/org/repo/10?view=files&amp;since=0" hx-trigger="sanic-change from:body, sanic-again" hx-select="#prdiff" hx-swap="outerHTML">"##
        ),
        "{page}"
    );
    // A plain line, nothing like a run's status: no review runs.
    assert!(
        page.contains(
            r#"<p class="headnote dim">Fetching the PR's diff at <code>head10</code> into the local mirror; no review is running."#
        ),
        "{page}"
    );
    assert!(!page.contains("runpending"), "{page}");
    assert!(!page.contains("shape spin"), "{page}");
    // The tab can't count the files yet.
    assert!(
        page.contains(r#"aria-selected="true">Files changed</a>"#),
        "{page}"
    );
    // A poll while it's fetching doesn't fetch again.
    until(|| f.mirror.fetched.lock().unwrap().len() == 1).await;
    let again = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(again.contains("Fetching the PR's diff"), "{again}");
    assert_eq!(f.mirror.fetched.lock().unwrap().len(), 1);

    hold.notify_one();
    until(|| f.dashboard.app.fetches.lock().unwrap().is_empty()).await;
    let landed = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(landed.contains(r#"<div id="prdiff">"#), "{landed}");
    assert!(landed.contains("println!"), "{landed}");
    assert!(head_diff_path(&f).exists());
    assert_eq!(f.mirror.fetched.lock().unwrap().len(), 1);
}

/// The opening tag of a PR page's tabs.
fn tabs_tag(page: &str) -> &str {
    let start = page.find(r#"<nav class="views""#).expect(page);
    &page[start..=start + page[start..].find('>').unwrap()]
}

#[tokio::test]
async fn only_a_page_with_drafts_follows_the_remembered_view() {
    let f = fixture(false).await;
    // A succeeded run's page: the script opens it on the view last picked.
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(tabs_tag(&page).contains("data-remember"), "{page}");

    // A queued run's: its tabs, but the script leaves it on its status.
    push_pr7(&f, "newer");
    queue_pr7(&f, "newer");
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(!tabs_tag(&page).contains("data-remember"), "{page}");
    assert!(main_column(&page).contains("runpending"), "{page}");

    // No run, with the head's diff in the mirror: the same, and the tab
    // counts its files.
    f.mirror
        .diffs
        .lock()
        .unwrap()
        .insert("head10".into(), DIFF.into());
    let page = f.get("/pr/org/repo/10").await.body;
    assert!(!tabs_tag(&page).contains("data-remember"), "{page}");
    assert!(
        page.contains(r#"Files changed <span class="cnt">1</span>"#),
        "{page}"
    );
    assert!(main_column(&page).contains("No reviews yet."), "{page}");
}

#[tokio::test]
async fn a_held_pages_status_neither_fetches_its_head_nor_polls() {
    let f = fixture(true).await;
    claude_hold(&f, 1);
    f.mirror
        .remote
        .lock()
        .unwrap()
        .insert("head8".into(), DIFF.into());
    let page = f.get("/pr/org/repo/8").await.body;
    assert!(
        page.contains("Held: this PR changes <code>.claude</code>"),
        "{page}"
    );
    assert!(
        page.contains(r#"href="/pr/org/repo/8/review-now" data-dialog>Re-run"#),
        "{page}"
    );
    // Files changed is a click away, uncounted, and the status is shown.
    assert!(!tabs_tag(&page).contains("data-remember"), "{page}");
    assert!(
        page.contains(r#"aria-selected="false">Files changed</a>"#),
        "{page}"
    );
    assert!(page.contains(r#"<div class="prmain">"#), "{page}");
    assert!(!page.contains("hx-trigger=\"every"), "{page}");
    assert!(!page.contains("Fetching the PR's diff"), "{page}");
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert!(f.mirror.fetched.lock().unwrap().is_empty());
    assert!(f.dashboard.app.fetches.lock().unwrap().is_empty());
    assert!(f.serve.started.lock().unwrap().is_empty());

    // Clicked, Files changed fetches the head and polls until it lands.
    let files = f.get("/pr/org/repo/8?view=files").await.body;
    assert!(
        files.contains(r#"hx-trigger="sanic-change from:body, sanic-again""#),
        "{files}"
    );
    until(|| f.mirror.fetched.lock().unwrap().len() == 1).await;
    assert!(f.serve.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_fetch_says_why_and_isnt_retried_at_once() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(page.contains("Fetching the PR's diff"), "{page}");
    until(|| {
        matches!(
            f.dashboard.app.fetches.lock().unwrap().values().next(),
            Some(crate::head_diff::Fetch::Failed { .. })
        )
    })
    .await;
    let failed = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(
        failed.contains("Couldn't read the PR's diff at <code>head10</code>: head10 is gone"),
        "{failed}"
    );
    assert!(!failed.contains("runpending"), "{failed}");
    // It no longer polls.
    assert!(failed.contains(r#"<div id="prdiff">"#), "{failed}");
    assert_eq!(f.mirror.fetched.lock().unwrap().len(), 1);

    // Later, a page load tries again.
    f.advance(Duration::from_secs(120));
    let retried = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(retried.contains("Fetching the PR's diff"), "{retried}");
    until(|| f.mirror.fetched.lock().unwrap().len() == 2).await;
}

#[tokio::test]
async fn the_head_diffs_line_doesnt_deny_a_review_on_its_way() {
    let f = fixture(false).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *f.mirror.hold.lock().unwrap() = Some(Arc::clone(&hold));
    f.store()
        .queue_review(&ReviewRequest {
            key: key(10),
            author: "carol".into(),
            profile: "default".into(),
            head_sha: "head10".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap();
    let page = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(
        page.contains(
            "Fetching the PR's diff at <code>head10</code> into the local mirror. It shows here"
        ),
        "{page}"
    );
    assert!(!page.contains("no review is running"), "{page}");
    hold.notify_one();
}

#[tokio::test]
async fn a_run_that_writes_its_diff_while_the_head_loads_is_what_the_poll_finds() {
    let f = fixture(false).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *f.mirror.hold.lock().unwrap() = Some(Arc::clone(&hold));
    let page = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(page.contains(r##"hx-select="#prdiff""##), "{page}");

    // A review of the head starts and writes its diff before the fetch lands.
    let run = f
        .store()
        .queue_review(&ReviewRequest {
            key: key(10),
            author: "carol".into(),
            profile: "default".into(),
            head_sha: "head10".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap()
        .id;
    f.store().claim_run(run).unwrap();
    std::fs::write(run_dir(&f, run).join("pr.diff"), DIFF).unwrap();

    let polled = f.get("/pr/org/repo/10?view=files").await.body;
    let target = &polled[polled
        .find(r#"<div id="prdiff">"#)
        .expect("the poll's target")..];
    assert!(target.contains("println!"), "{target}");
    hold.notify_one();
}

#[tokio::test]
async fn a_run_that_succeeds_while_the_head_loads_is_what_the_poll_finds() {
    let f = fixture(false).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *f.mirror.hold.lock().unwrap() = Some(Arc::clone(&hold));
    let page = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(page.contains(r##"hx-select="#prdiff""##), "{page}");

    // A review of the head runs and succeeds before the fetch lands.
    let run = f
        .store()
        .queue_review(&ReviewRequest {
            key: key(10),
            author: "carol".into(),
            profile: "default".into(),
            head_sha: "head10".into(),
            base_sha: "base".into(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap()
        .id;
    f.store().claim_run(run).unwrap();
    std::fs::write(run_dir(&f, run).join("pr.diff"), DIFF).unwrap();
    finish(&f, run);

    // The poll lands on the run's own files view, which it swaps in whole.
    let polled = f.get("/pr/org/repo/10?view=files").await.body;
    let target = &polled[polled
        .find(r#"<div id="prdiff">"#)
        .expect("the poll's target")..];
    assert!(
        target.contains("The diff this run reviewed, at <code>head10</code>"),
        "{target}"
    );
    assert!(target.contains(r#"data-path="src/lib.rs""#), "{target}");
    assert!(target.contains("println!"), "{target}");
    hold.notify_one();
}

/// A pasted PR in a group says it moves from it, unless the box names that
/// group; a dialog opened for a group names it first and carries it.
#[tokio::test]
async fn intake_preview_says_which_prs_move_from_their_group() {
    use crate::Outcome;
    let f = fixture(false).await;
    let speed = f.new_label("sanic-speed", None);
    f.store().add_member(speed, &key(7), "me").unwrap();
    let preview = || {
        crate::Preview::new(
            vec![
                preview_row(
                    "repo",
                    7,
                    Some("spin dash"),
                    Outcome::WillQueue { held: None },
                ),
                preview_row(
                    "repo",
                    8,
                    Some("ring loss"),
                    Outcome::WillQueue { held: None },
                ),
            ],
            vec![],
        )
    };
    let text = "https://github.com/org/repo/pull/7\nhttps://github.com/org/repo/pull/8\n";
    f.preview_answer(preview());
    let card = card_of(&f.paste(text, "", "2026-12-09").await.body).to_owned();
    assert_eq!(
        card.matches(
            r#"<span class="pb-moves" data-from="sanic-speed">moves from sanic-speed</span>"#
        )
        .count(),
        1,
        "{card}"
    );
    assert!(label_prefill(&card) != "sanic-speed", "{card}");

    // Opened for the group: it's the prefill, so nothing moves.
    let dialog = f.get(&format!("/intake?group={speed}")).await.body;
    assert!(
        dialog.contains(&format!(
            r#"<input type="hidden" name="group" value="{speed}">"#
        )),
        "{dialog}"
    );
    f.preview_answer(preview());
    let group = speed.to_string();
    let reply = f
        .post(
            "/intake/preview",
            &[
                ("text", text),
                ("html", ""),
                ("day", "2026-12-09"),
                ("group", &group),
            ],
        )
        .await;
    let card = card_of(&reply.body);
    assert_eq!(label_prefill(card), "sanic-speed", "{card}");
    assert!(
        card.contains(r#"<span class="pb-moves" data-from="sanic-speed" hidden>"#),
        "{card}"
    );
    // A group closed since is no preset.
    f.store().close_label(speed).unwrap();
    let dialog = f.get(&format!("/intake?group={speed}")).await.body;
    assert!(!dialog.contains(r#"name="group""#), "{dialog}");
}

/// Refresh now and a tab's presence reports go through the guard: a post
/// without the token, or from another origin, never reaches `serve`.
#[tokio::test]
async fn sync_and_presence_posts_need_the_token_and_the_own_origin() {
    let f = fixture(false).await;
    let token = f.token();
    for uri in ["/sync?force=1", "/presence"] {
        let fields = [("tab", "a-1"), ("visible", "1")];
        let tokenless = f.send(form(uri).body(encode(&fields)).unwrap()).await;
        assert_eq!(tokenless.status, StatusCode::FORBIDDEN, "{uri}");
        let mut with_token = fields.to_vec();
        with_token.push(("csrf", &token));
        let foreign = Request::post(uri)
            .header(header::HOST, HOST)
            .header(header::ORIGIN, "https://evil.example")
            .header("sec-fetch-site", "cross-site")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(encode(&with_token))
            .unwrap();
        assert_eq!(f.send(foreign).await.status, StatusCode::FORBIDDEN, "{uri}");
    }
    assert!(f.serve.syncs.lock().unwrap().is_empty());
    assert!(f.serve.presences.lock().unwrap().is_empty());

    // The page's script sends the token as a header, and takes the answer
    // as text.
    let scripted = |uri: &str, fields: &[(&str, &str)]| {
        form(uri)
            .header("x-csrf-token", token.as_str())
            .body(encode(fields))
            .unwrap()
    };
    *f.serve.sync_answer.lock().unwrap() = Some(SyncAsk::Budget(Duration::from_mins(40)));
    let reply = f.send(scripted("/sync?force=1", &[])).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body, SyncAsk::Budget(Duration::from_mins(40)).words());
    let reply = f.send(scripted("/sync", &[])).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(*f.serve.syncs.lock().unwrap(), [true, false]);
    // A plain form goes back to the index.
    let reply = f.post("/sync?force=1", &[("back", "/")]).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);

    let reply = f
        .send(scripted(
            "/presence",
            &[
                ("tab", "a-1"),
                ("visible", "1"),
                ("idle_ms", "90000"),
                ("seq", "7"),
            ],
        ))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let reply = f
        .send(scripted("/presence", &[("tab", "a-1"), ("visible", "0")]))
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let odd = f
        .send(scripted("/presence", &[("tab", "<a>"), ("visible", "1")]))
        .await;
    assert_eq!(odd.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        *f.serve.presences.lock().unwrap(),
        [
            ("a-1".to_owned(), Some(7), true, Duration::from_secs(90)),
            // A page that doesn't say when it was used isn't used, nor
            // numbers its reports.
            ("a-1".to_owned(), None, false, Duration::MAX)
        ]
    );
}

/// Refresh now's button shows a refresh under way on whatever page loads
/// during it, the heartbeat carries it on, and the answer to a click says
/// whether one is; a sync `serve` starts by itself isn't one.
#[tokio::test]
async fn refresh_now_shows_a_refresh_until_serve_says_its_over() {
    let f = fixture(false).await;
    let idle = r#"<form id="refresh-now" method="post""#;
    let going = r#"<form id="refresh-now" class="refreshing" method="post""#;
    *f.serve.sync_status.lock().unwrap() = Some(crate::SyncStatus::Syncing);
    let page = f.get("/").await.body;
    assert!(page.contains(idle), "{page}");
    assert_eq!(beat(&f).await["refreshing"], false);

    // Through a retry of a failed sync, whose status says it failed.
    *f.serve.sync_status.lock().unwrap() = Some(crate::SyncStatus::Failed {
        why: "connection reset".into(),
        synced: None,
    });
    *f.serve.refreshing.lock().unwrap() = true;
    for uri in ["/", "/queue", "/settings"] {
        let page = f.get(uri).await.body;
        assert!(page.contains(going), "{uri}: {page}");
        // Said only as it changes, by the script.
        assert!(
            page.contains(r#"<span class="vh" id="refresh-said" role="status"></span>"#),
            "{uri}: {page}"
        );
    }
    assert_eq!(beat(&f).await["refreshing"], true);

    let click = async || {
        let request = form("/sync?force=1")
            .header("x-csrf-token", f.token())
            .body(encode(&[]))
            .unwrap();
        f.send(request).await
    };
    let reply = click().await;
    assert_eq!(reply.headers["x-sanic-refreshing"], "1");
    // Refused, nothing is under way.
    *f.serve.refreshing.lock().unwrap() = false;
    *f.serve.sync_answer.lock().unwrap() = Some(SyncAsk::Paused(Duration::from_mins(12)));
    let reply = click().await;
    assert_eq!(reply.headers["x-sanic-refreshing"], "0");
    assert_eq!(reply.body, SyncAsk::Paused(Duration::from_mins(12)).words());
    assert_eq!(beat(&f).await["refreshing"], false);
    let page = f.get("/").await.body;
    assert!(page.contains(idle), "{page}");

    // The script stops it when a click or the heartbeat fails too.
    let script = f.get("/assets/app.js").await.body;
    for stop in [
        r"refreshing.answered(false, words);",
        r#"refreshing.beat(false, "server down", answers);"#,
        r#"refreshing.beat(false, "server error", answers);"#,
    ] {
        assert!(script.contains(stop), "{stop}");
    }
}

/// A heartbeat, as the page's script sends it, answered as JSON.
async fn beat(f: &Fixture) -> serde_json::Value {
    let reply = f
        .send(
            form("/presence")
                .header("x-csrf-token", f.token())
                .body(encode(&[
                    ("tab", "a-1"),
                    ("visible", "1"),
                    ("idle_ms", "0"),
                ]))
                .unwrap(),
        )
        .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

/// The heartbeat's change token.
async fn change(f: &Fixture) -> String {
    beat(f).await["token"].as_str().unwrap().to_owned()
}

/// The heartbeat answers with the change token, which a page starts with,
/// and with where syncing stands; the token holds while nothing a page
/// shows changes, and moves when anything does.
#[tokio::test]
async fn the_heartbeat_answers_a_token_that_moves_when_anything_shown_does() {
    let f = fixture(false).await;
    let answer = beat(&f).await;
    assert_eq!(
        answer["status"],
        r#"<span class="sync" id="sync-status">synced 3m ago</span>"#
    );
    assert_eq!(answer["synced_secs"], 180);
    let token = answer["token"].as_str().unwrap().to_owned();
    let page = f.get("/").await.body;
    assert!(
        page.contains(&format!(r#"data-change="{token}""#)),
        "{page}"
    );
    assert_eq!(change(&f).await, token, "nothing changed");

    // A commit to the store, the dashboard's own included.
    f.dashboard.app.store().record_view(&key(7)).unwrap();
    let stored = change(&f).await;
    assert_ne!(stored, token, "the store changed");
    assert_eq!(change(&f).await, stored);

    // A running run's transcript growing, which isn't in the store.
    let running = {
        let mut store = f.dashboard.app.store();
        let run = store
            .queue_review(&ReviewRequest {
                key: key(10),
                author: "alice".into(),
                profile: "default".into(),
                head_sha: "head10".into(),
                base_sha: "base".into(),
                trigger: ReviewTrigger::Requested,
            })
            .unwrap()
            .unwrap()
            .id;
        store.claim_run(run).unwrap();
        run
    };
    let claimed = change(&f).await;
    let dir = f.data.path().join("runs").join(running.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("transcript.jsonl"), "{}\n").unwrap();
    let started = change(&f).await;
    assert_ne!(started, claimed, "the transcript appeared");
    std::fs::write(dir.join("transcript.jsonl"), "{}\n{}\n").unwrap();
    let grew = change(&f).await;
    assert_ne!(grew, started, "the transcript grew");
    assert_eq!(change(&f).await, grew);

    // Where syncing stands, but not how long ago, within the minute.
    *f.serve.sync_status.lock().unwrap() = Some(crate::SyncStatus::Synced(Duration::from_mins(4)));
    assert_eq!(change(&f).await, grew, "only the age moved");
    *f.serve.sync_status.lock().unwrap() = Some(crate::SyncStatus::Syncing);
    let syncing = beat(&f).await;
    assert_ne!(syncing["token"], grew.as_str(), "a sync started");
    assert_eq!(syncing["synced_secs"], serde_json::Value::Null);
    let syncing = syncing["token"].as_str().unwrap().to_owned();

    // A config reload, or the scheduler's due reviews.
    f.skips.send_modify(|_| {});
    let reloaded = change(&f).await;
    assert_ne!(reloaded, syncing, "a reload");
    assert_eq!(change(&f).await, reloaded, "counted once");
    f.due.send_modify(|due| {
        due.insert(key(7), Instant::now());
    });
    let due = change(&f).await;
    assert_ne!(due, reloaded, "a review came due");
    f.in_memory.send_modify(|n| *n += 1);
    let fetching = change(&f).await;
    assert_ne!(fetching, due, "serve's own state a page shows");
    let due = fetching;

    // The minute, so relative times stay true on a quiet store.
    *f.clock.0.lock().unwrap() += Duration::from_mins(1);
    assert_ne!(change(&f).await, due, "a minute passed");
}

/// A commit by a connection other than the dashboard's, as `serve`'s
/// poller and scheduler or a CLI command make, moves the token, after the
/// token's connection has read and so once had a snapshot of its own.
#[tokio::test]
async fn a_commit_from_another_connection_moves_the_token() {
    let f = fixture(false).await;
    let before = change(&f).await;
    assert_eq!(change(&f).await, before);
    let other = Store::open(&f.data.path().join("state.db")).unwrap();
    other.record_view(&key(7)).unwrap();
    let after = change(&f).await;
    assert_ne!(after, before, "another connection committed");
    assert_eq!(change(&f).await, after);
}

/// A group `sanic-review labels` changes in the store itself moves the
/// token, and the parts that reread on it show the change: the index's
/// lists, the group's page and the list of groups.
#[tokio::test]
async fn a_group_changed_by_the_cli_shows_on_open_pages() {
    let f = fixture(false).await;
    let before = change(&f).await;
    let mut cli = Store::open(&f.data.path().join("state.db")).unwrap();
    let name = sanic_core::label::LabelName::parse("spin dash").unwrap();
    let sanic_store::MineAdd::Added(added) = cli.add_mine(&key(9), &name, "me", 1).unwrap() else {
        panic!("not added");
    };
    let grouped = change(&f).await;
    assert_ne!(grouped, before);
    for (uri, part) in [
        ("/", "panes"),
        (&*format!("/groups/{}", added.label), "group"),
        ("/groups", "groups"),
    ] {
        let page = f.get(uri).await.body;
        let part = &page[position(&page, &format!(r#"id="{part}" hx-get="{uri}""#))..];
        assert!(part.contains(crate::live::TRIGGER), "{page}");
        assert!(page.contains("spin dash"), "{page}");
    }
    let new = sanic_core::label::LabelName::parse("rolling start").unwrap();
    cli.rename_label(added.label, &new).unwrap();
    assert_ne!(change(&f).await, grouped);
    let list = f.get("/groups").await.body;
    assert!(list.contains("rolling start"), "{list}");
    // Nobody pasted it.
    assert!(
        list.contains(r#"<td class="gnum">1</td>"#)
            && list.contains("<td>created ")
            && !list.contains("<td>pasted "),
        "{list}"
    );
}

/// Writes what a subscriber logs into memory, for a test to read.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A beat that answers a token other than the one the tab sent is logged
/// at debug, with the store's part of it and what the tab held quoted;
/// one that answers the same, or from a tab that sent none, only at trace.
#[tokio::test]
async fn a_beat_answering_a_new_token_is_logged_at_debug() {
    let f = fixture(false).await;
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let held = |held: Option<&str>| {
        let mut fields = vec![("tab", "a-1"), ("visible", "1"), ("idle_ms", "0")];
        if let Some(held) = held {
            fields.push(("token", held));
        }
        form("/presence")
            .header("x-csrf-token", f.token())
            .body(encode(&fields))
            .unwrap()
    };
    let logs = || String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let token = change(&f).await;
    for same in [Some(token.as_str()), Some(""), None] {
        assert_eq!(f.send(held(same)).await.status, StatusCode::OK);
    }
    assert!(!logs().contains("new change token"), "{}", logs());
    // Every report is there at trace, so beats that stop show.
    let traced = logs();
    // The beat that read the token, and the three above.
    assert_eq!(traced.matches("TRACE").count(), 4, "{traced}");
    assert!(traced.contains("a presence beat tab=a-1"), "{traced}");

    let reply = f.send(held(Some("0123456789abcdef"))).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    // What the tab says it holds can't start a line of its own.
    let reply = f.send(held(Some("forged\nWARN line"))).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let logs = logs();
    assert!(logs.contains(r#"held="forged\nWARN line""#), "{logs}");
    assert!(!logs.contains("\nWARN line"), "{logs}");
    assert!(
        logs.contains("a presence beat answers a new change token"),
        "{logs}"
    );
    assert!(logs.contains("tab=a-1"), "{logs}");
    assert!(logs.contains("visible=true"), "{logs}");
    assert!(logs.contains("held=\"0123456789abcdef\""), "{logs}");
    assert!(logs.contains(&format!("token={token}")), "{logs}");
    assert!(logs.contains("data_version=Some("), "{logs}");
}

/// A head diff's background fetch ending moves the token, so Files
/// changed, waiting on it, rereads.
#[tokio::test]
async fn a_head_diff_fetch_ending_moves_the_token() {
    let f = fixture(false).await;
    f.mirror
        .remote
        .lock()
        .unwrap()
        .insert("head10".into(), DIFF.into());
    let hold = Arc::new(tokio::sync::Notify::new());
    *f.mirror.hold.lock().unwrap() = Some(Arc::clone(&hold));
    let page = f.get("/pr/org/repo/10?view=files").await.body;
    assert!(page.contains("Fetching the PR's diff"), "{page}");
    until(|| f.mirror.fetched.lock().unwrap().len() == 1).await;
    let fetching = change(&f).await;
    hold.notify_one();
    until(|| f.dashboard.app.fetches.lock().unwrap().is_empty()).await;
    assert_ne!(change(&f).await, fetching);
}

/// A page `serve` restarted under asks for the new CSRF token; only the
/// dashboard's own script may read it.
#[tokio::test]
async fn the_csrf_token_is_read_only_by_the_dashboards_own_script() {
    let f = fixture(false).await;
    let read = |site: Option<&str>, origin: Option<&str>, host: &str| {
        let mut req = Request::get("/csrf").header(header::HOST, host);
        if let Some(site) = site {
            req = req.header("sec-fetch-site", site);
        }
        if let Some(origin) = origin {
            req = req.header(header::ORIGIN, origin);
        }
        req.body(Body::empty()).unwrap()
    };
    let own = format!("http://{HOST}");
    for (site, origin) in [
        (Some("same-origin"), None),
        (Some("same-origin"), Some(own.as_str())),
        // A browser that sends neither.
        (None, None),
    ] {
        let reply = f.send(read(site, origin, HOST)).await;
        assert_eq!(reply.status, StatusCode::OK, "{site:?} {origin:?}");
        assert_eq!(reply.body, f.token());
        assert_eq!(reply.headers[header::CACHE_CONTROL], "no-store");
        assert!(
            !reply
                .headers
                .keys()
                .any(|name| name.as_str().starts_with("access-control-")),
            "{:?}",
            reply.headers
        );
    }
    for (site, origin, host) in [
        // Another site's script, or a page it sent you to.
        (Some("cross-site"), Some("https://evil.example"), HOST),
        (Some("same-site"), None, HOST),
        // A typed URL is a navigation, not the script.
        (Some("none"), None, HOST),
        (Some("same-origin"), Some("https://evil.example"), HOST),
        (None, Some("null"), HOST),
        // A DNS-rebinding page, reaching the dashboard under its own name.
        (Some("same-origin"), None, "evil.example:7117"),
    ] {
        // Refused, or for a navigation from elsewhere, the guard's link to
        // the page: never the token.
        let reply = f.send(read(site, origin, host)).await;
        assert!(
            !reply.body.contains(&f.token()),
            "{site:?} {origin:?} {host}"
        );
    }
}

/// A page starts with the token as it stood before its handler read or
/// wrote anything: opening a PR page records the view, after the token
/// was taken, so the page's token is behind and its first beat rereads.
#[tokio::test]
async fn a_page_starts_with_the_token_from_before_its_handler_ran() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7").await.body;
    let at = page.find(r#"data-change=""#).expect(&page) + r#"data-change=""#.len();
    let rendered = &page[at..at + page[at..].find('"').unwrap()];
    assert_ne!(rendered, change(&f).await, "the view it recorded");
    // A page that writes nothing starts with the token as it stands.
    let quiet = f.get("/queue").await.body;
    assert!(
        quiet.contains(&format!(r#"data-change="{}""#, change(&f).await)),
        "{quiet}"
    );
}

/// What an agent or GitHub said goes on the page as text, cut and without
/// what could disguise it, and only names that GitHub could have are linked.
#[tokio::test]
async fn a_runs_context_is_untrusted_text_and_stays_on_its_page() {
    use sanic_core::run::{BranchCommit, Reference};
    let f = fixture(false).await;
    let secret = RepoName::new("org", "secret");
    let odd = RepoName::new("org", "x\"><script>y");
    // Nothing to say, so nothing said.
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(page.contains(r#"<div id="runcontext"></div>"#), "{page}");
    {
        let mut store = f.dashboard.app.store();
        // Git's own, which can have a credential in it.
        let error = "fatal: https://me:t0ken@git.example/".to_owned();
        let lost = Reference {
            repo: odd.clone(),
            at: None,
            error: Some(error),
        };
        store.record_given(f.run, &[lost], &[]).unwrap();
        store
            .record_reach(f.run, true, std::slice::from_ref(&secret))
            .unwrap();
        let at = BranchCommit {
            branch: "<b>main".into(),
            commit: "../../evil".into(),
            looked_at: "2026-06-12T12:00:00Z".into(),
        };
        let row = store.record_checkout(f.run, &secret, Some(3), &at, None, false);
        store.land_checkout(row.unwrap()).unwrap();
        let hold = "claude_hold: .claude/<i>.md";
        store
            .record_checkout_error(f.run, &secret, Some(4), "2026", hold, false)
            .unwrap();
        let odd = format!("<img src=x>\u{202e}{}\nsecond line", "e".repeat(5000));
        store
            .record_checkout_error(f.run, &secret, None, "2026", &odd, false)
            .unwrap();
        for n in 0..150 {
            let search = sanic_store::SearchAsked {
                query: format!("<script>q{n}</script>"),
                path: Some("javascript:alert(1)".into()),
                page: 1,
                ..Default::default()
            };
            store.record_search(f.run, &search).unwrap();
        }
        let call = sanic_store::DataCall {
            tool: "log".into(),
            arguments: format!("{{\"text\":\"<img src=x>\u{202e}{}\"}}", "e".repeat(5000)),
            error: Some("command_failed: <b>exit".into()),
            ..Default::default()
        };
        store.record_data_call(f.run, &call).unwrap();
    }
    let page = f.get("/pr/org/repo/7").await.body;
    let start = position(&page, r#"<div id="runcontext""#);
    let context = &page[start..start + position(&page[start..], "</details>")];
    for bad in [
        "<script",
        "<img",
        "<b>",
        "<i>",
        "\u{202e}",
        "second line",
        "t0ken",
        "evil\"",
    ] {
        assert!(!context.contains(bad), "{bad}: {context}");
    }
    assert!(context.contains("&lt;script&gt;q0&lt;/script&gt;"));
    assert!(!context.contains(&"e".repeat(250)));
    assert!(context.contains("and 50 more") && !context.contains("q149"));
    let links: Vec<_> = context.split("href=\"").skip(1).collect();
    assert!(!links.is_empty());
    for link in links {
        let own = link.starts_with(&format!("/tool-outputs?run={}\"", f.run));
        assert!(
            own || link.starts_with("https://github.com/org/secret"),
            "{link}"
        );
    }
    assert!(context.contains(r#"href="https://github.com/org/secret/pull/3""#));
    assert!(context.contains(".claude/&lt;i&gt;.md"), "{context}");

    // Nothing of it is in what's posted or copied.
    let accept = format!("/drafts/{}/status", f.drafts[0]);
    f.post(&accept, &[("status", "accepted")]).await;
    for path in [
        format!("/pr/org/repo/7/runs/{}/preview?event=COMMENT", f.run),
        format!("/groups/{}", f.group()),
        "/".to_owned(),
    ] {
        let page = f.get(&path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert!(!page.body.contains("org/secret"), "{path}: {}", page.body);
    }
}

/// It rereads itself while the run's agent, or a chat with it, can ask for
/// more, without recording a view of the page.
#[tokio::test]
async fn a_runs_context_follows_what_can_still_ask() {
    let f = fixture(false).await;
    let from = format!("/pr/org/repo/7/runs/{}/beside", f.run);
    let live = format!(r#"<div id="runcontext" hx-get="{from}""#);
    let still = f.get(&from).await.body;
    assert_eq!(still, r#"<div id="runcontext"></div>"#);
    let lock;
    let chat = {
        let mut store = f.dashboard.app.store();
        let data = &f.dashboard.app.data_dir;
        let ready = |chat: &sanic_store::OpenChat| {
            let lock = sanic_runner::chat::lock_path(data, chat.id);
            std::fs::create_dir_all(lock.parent().unwrap())?;
            let lock = std::fs::File::create(lock)?;
            lock.lock()?;
            Ok(lock)
        };
        let opened = store.open_chat(f.run, f.run, false, false, ready).unwrap();
        lock = opened.1;
        let chat = opened.0.id;
        let search = sanic_store::SearchAsked {
            chat: Some(chat),
            query: "spin_dash".into(),
            page: 1,
            error: Some("cut_short".into()),
            ..Default::default()
        };
        store.record_search(f.run, &search).unwrap();
        chat
    };
    assert!(f.get("/pr/org/repo/7").await.body.contains(&live));
    let version = || f.dashboard.app.store().unseen().unwrap();
    let before = version();
    let asking = f.get(&from).await.body;
    assert!(asking.starts_with(&live), "{asking}");
    assert!(asking.contains("under way") && asking.contains("in a chat"));
    assert_eq!(version(), before);
    // It's on record until `serve` has cleaned up after it.
    drop(lock);
    let left = f.get(&from).await.body;
    f.dashboard.app.store().close_chat(chat).unwrap();
    for over in [left, f.get(&from).await.body] {
        assert!(!over.contains("hx-get"), "{over}");
        assert!(over.contains("it was cut short"), "{over}");
    }
    // One that isn't this PR's has none.
    let other = f.get("/pr/org/repo/8/runs/999/beside").await.body;
    assert_eq!(other, r#"<div id="runcontext"></div>"#);
}

#[tokio::test]
async fn a_runs_context_shows_its_data_tools_and_how_each_call_ended() {
    let f = fixture(false).await;
    let from = format!("/pr/org/repo/7/runs/{}/beside", f.run);
    let given = ["log".to_owned(), "rings".to_owned()];
    let given = f.dashboard.app.store().add_given_data_tools(f.run, &given);
    given.unwrap();
    let context = f.get(&from).await.body;
    assert!(context.contains("Context it had: data tools<"), "{context}");
    assert!(context.contains("<li><code>rings</code></li>"), "{context}");
    for error in [
        None,
        Some("command_failed: exit status: 3"),
        Some("public_pr"),
        Some("cut_short"),
    ] {
        let call = sanic_store::DataCall {
            tool: "log".into(),
            arguments: r#"{"text":"spin_dash"}"#.into(),
            error: error.map(Into::into),
            ..Default::default()
        };
        let store = f.dashboard.app.store();
        store.record_data_call(f.run, &call).unwrap();
    }
    let context = f.get(&from).await.body;
    for said in [
        "Context it had: 4 data tool calls, 3 not given<",
        "{&quot;text&quot;:&quot;spin_dash&quot;}",
        "→</span> answered",
        "its command failed: exit status: 3",
        "anyone may read this review",
        "it was cut short",
    ] {
        assert!(context.contains(said), "{said}: {context}");
    }
}

/// The agent may have read some of it, so it's said even with nothing else to
/// say.
#[tokio::test]
async fn a_checkout_cut_short_is_context_of_its_own() {
    let f = fixture(false).await;
    let from = format!("/pr/org/repo/7/runs/{}/beside", f.run);
    let at = sanic_core::run::BranchCommit {
        branch: "main".into(),
        commit: "c".repeat(40),
        looked_at: "2026-06-12T12:00:00Z".into(),
    };
    let lib = RepoName::new("org", "lib");
    f.dashboard
        .app
        .store()
        .record_checkout(f.run, &lib, None, &at, None, false)
        .unwrap();
    let context = f.get(&from).await.body;
    assert!(
        context.contains("Context it had: 1 cut short<"),
        "{context}"
    );
    assert!(context.contains("may have read some of it"), "{context}");
}

/// What became of it is on record apart, and is all that's said.
#[tokio::test]
async fn a_checkout_that_failed_is_said_once() {
    let f = fixture(false).await;
    let from = format!("/pr/org/repo/7/runs/{}/beside", f.run);
    let at = sanic_core::run::BranchCommit {
        branch: "main".into(),
        commit: "c".repeat(40),
        looked_at: "2026-06-12T12:00:00Z".into(),
    };
    let lib = RepoName::new("org", "lib");
    {
        let mut store = f.dashboard.app.store();
        store.record_given(f.run, &[], &[]).unwrap();
        let recorded = store.record_checkout(f.run, &lib, None, &at, None, false);
        recorded.unwrap();
        store.fail_checkouts(f.run, &lib, None).unwrap();
        let now = "2026-06-12T12:00:01Z";
        store
            .record_checkout_error(f.run, &lib, None, now, "fetch_failed", false)
            .unwrap();
        // The agent may have read some of it.
        let given = store.session_given(f.run).unwrap().unwrap();
        assert!(given.repos.contains(&lib));
    }
    let context = f.get(&from).await.body;
    assert!(
        context.contains("Context it had: 1 not given<"),
        "{context}"
    );
    // Red, as it failed; what a rule refuses isn't.
    assert!(
        context.contains(r#"<span class="stag t-bad">not given</span>"#),
        "{context}"
    );
    f.store()
        .record_checkout_error(
            f.run,
            &RepoName::new("org", "far"),
            None,
            "2026-06-12T12:00:02Z",
            "not_in_reach",
            false,
        )
        .unwrap();
    let context = f.get(&from).await.body;
    assert!(
        context
            .contains(r#"<span class="stag t-wait">not given</span> the profile doesn't reach it"#),
        "{context}"
    );
    for wrong in ["cut short", "under way"] {
        assert!(!context.contains(wrong), "{wrong}: {context}");
    }
}

#[tokio::test]
async fn settings_list_the_reference_repositories() {
    let f = fixture(false).await;
    assert!(f.get("/settings").await.body.contains("None yet."));
    let lib = RepoName::new("org", "lib");
    f.dashboard
        .app
        .store()
        .record_reference_error(&lib, "fatal: https://me:t0ken@git.example/")
        .unwrap();
    let page = f.get("/settings").await.body;
    assert!(
        page.contains(r#"href="https://github.com/org/lib""#),
        "{page}"
    );
    assert!(page.contains("log says why") && !page.contains("t0ken"));
}

fn download(name: &str, id: u64, phase: Phase) -> Line {
    let what = What::branch(&RepoName::new("quodlibetor", name));
    Line {
        what: what.clone(),
        asked: false,
        got: Got::NotYet,
        fetch: Some(Fetch {
            id,
            what,
            progress: Progress {
                phase,
                percent: Some(45),
                received: Some(120 * 1024 * 1024),
                speed: Some(3 * 1024 * 1024),
            },
            attempt: 1,
            again: None,
            ended: None,
            took: Duration::from_secs(65),
            silent: Duration::ZERO,
            can_retry: true,
        }),
        waits: false,
    }
}

/// `html` without its tags.
fn text_of(html: &str) -> String {
    let mut text = String::new();
    for part in html.split('<') {
        text.push_str(part.split_once('>').map_or(part, |(_, text)| text));
    }
    text
}

#[tokio::test]
async fn a_runs_log_shows_its_downloads_from_before_its_agent_starts() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    let show = |lines: Vec<Line>, left: Option<u64>| {
        let left = left.map(Duration::from_secs);
        let lines = Lines { lines, left };
        f.serve.downloads.lock().unwrap().insert(run, lines);
    };
    let url = format!("/pr/org/repo/7/runs/{run}/downloads?asked=0");
    show(vec![download("rings", 3, Phase::Receiving)], Some(200));
    let queued = f.get(&url).await.body;
    assert!(!queued.contains("rings"), "of an earlier attempt: {queued}");
    f.store().claim_run(run).unwrap();

    let page = f.get("/pr/org/repo/7").await.body;
    let log = run_log_of(&page);
    assert!(log.contains(&format!(r#"hx-get="{url}""#)), "{log}");
    let page = f.get(&output_uri(7, run)).await.body;
    let (at, waits) = (
        page.find("quodlibetor/rings"),
        page.find("waiting for the agent"),
    );
    assert!(at.unwrap() < waits.unwrap(), "{page}");

    let body = f.get(&url).await.body;
    assert!(body.contains("sanic-change from:body"), "{body}");
    let said = text_of(&body);
    for part in [
        "45%",
        "120 MiB",
        "3.0 MiB/s",
        "1m 05s",
        "In 3:20 the review starts",
    ] {
        assert!(said.contains(part), "{part} in {said}");
    }

    let mut stalled = download("rings", 3, Phase::Receiving);
    if let Some(fetch) = &mut stalled.fetch {
        fetch.silent = Duration::from_secs(12);
    }
    show(vec![stalled], Some(200));
    let said = text_of(&f.get(&url).await.body);
    assert!(said.contains("120 MiB · nothing for 12s"), "{said}");

    let mut again = download("rings", 3, Phase::Preparing);
    let mut failed = download("tails", 4, Phase::Receiving);
    if let Some(fetch) = &mut again.fetch {
        (fetch.attempt, fetch.again) = (2, Some(Again::Slow(Some(90 * 1024))));
    }
    if let Some(fetch) = &mut failed.fetch {
        fetch.ended = Some(Err("<b>it broke</b>".into()));
    }
    failed.got = Got::Without {
        why: "<b>it broke</b>".into(),
        older: false,
    };
    let mut asked = download("eggs", 5, Phase::Resolving);
    asked.asked = true;
    show(vec![again, failed.clone(), asked], Some(9));
    let body = f.get(&url).await.body;
    assert!(!body.contains("<b>") && !body.contains("eggs"), "{body}");
    let said = text_of(&body);
    for part in [
        "GitHub is preparing it · 1m 05s · attempt 2, since it crawled at 90 KiB/s",
        "failed: &lt;b&gt;it broke",
        "this review still gets it if a retry is done in time",
    ] {
        assert!(said.contains(part), "{part} in {said}");
    }
    let asked = f.get(&url.replace("asked=0", "asked=1")).await.body;
    assert!(
        asked.contains("eggs") && asked.contains("unpacking"),
        "{asked}"
    );
    assert!(!asked.contains("the review starts"), "{asked}");

    let mut over = failed.clone();
    if let Some(fetch) = &mut over.fetch {
        fetch.ended = None;
    }
    show(vec![over], Some(9));
    let said = text_of(&f.get(&url).await.body);
    assert!(said.contains("started over, since"), "{said}");
    assert!(!said.contains("failed"), "{said}");

    // It went on without it: only its agent can still get it, and the page says so.
    show(vec![failed.clone()], None);
    let said = text_of(&f.get(&url).await.body);
    assert!(said.contains("reviewed before this finished"), "{said}");
    assert!(said.contains("this one only if its agent asks"), "{said}");

    // Over, it's read from the store once `serve` has forgotten it.
    f.serve.downloads.lock().unwrap().clear();
    f.store().fail_run(run, "x").unwrap();
    let kept = [failed.kept(), download("rings", 3, Phase::Receiving).kept()];
    f.store().record_downloads(run, &kept).unwrap();
    let body = f.get(&url).await.body;
    assert!(
        !body.contains("hx-get") && !body.contains("<button"),
        "{body}"
    );
    let said = text_of(&body);
    assert!(said.contains("reviewed before this finished"), "{said}");
    assert!(
        said.contains("the review ended before it was here"),
        "{said}"
    );
}

#[tokio::test]
async fn a_download_its_agent_asked_for_can_still_reach_a_run() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    let mut line = download("rings", 3, Phase::Receiving);
    line.asked = true;
    line.got = Got::Without {
        why: "it took longer than its agent's call may".into(),
        older: false,
    };
    let lines = Lines {
        lines: vec![line],
        left: None,
    };
    f.serve.downloads.lock().unwrap().insert(run, lines);
    let url = format!("/pr/org/repo/7/runs/{run}/downloads?asked=1");
    let body = f.get(&url).await.body;
    assert!(body.contains("only if it asks again"), "{body}");
}

#[tokio::test]
async fn a_package_its_agent_asked_for_says_that_its_from_crates_io() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    let mut line = download("rings", 3, Phase::Preparing);
    line.asked = true;
    line.what = What::Crate {
        name: "gold-rings".into(),
        version: "1.0.0+sha.5".into(),
    };
    if let Some(fetch) = &mut line.fetch {
        fetch.what = line.what.clone();
    }
    let lines = Lines {
        lines: vec![line],
        left: None,
    };
    f.serve.downloads.lock().unwrap().insert(run, lines);
    let url = format!("/pr/org/repo/7/runs/{run}/downloads?asked=1");
    let body = f.get(&url).await.body;
    let href = r#"href="https://crates.io/crates/gold-rings/1.0.0%2Bsha.5""#;
    assert!(body.contains(href), "{body}");
    let said = text_of(&body);
    assert!(said.contains("gold-rings 1.0.0+sha.5"), "{said}");
    assert!(said.contains("crates.io is preparing it"), "{said}");
    assert!(!said.contains("GitHub"), "{said}");
}

#[tokio::test]
async fn a_download_is_started_over_only_from_its_own_runs_log() {
    let f = fixture(false).await;
    let run = queue_pr7(&f, "newer");
    f.store().claim_run(run).unwrap();
    let lines = Lines {
        lines: vec![download("rings", 3, Phase::Receiving)],
        left: None,
    };
    f.serve.downloads.lock().unwrap().insert(run, lines);
    let retry = format!("/pr/org/repo/7/runs/{run}/downloads/retry");
    let retried = || f.serve.retried.lock().unwrap().clone();
    let other = f.post(&retry, &[("id", "9"), ("attempt", "1")]).await;
    assert_eq!(other.status, StatusCode::SEE_OTHER);
    assert!(retried().is_empty());
    f.post(&retry, &[("id", "3"), ("attempt", "1")]).await;
    assert_eq!(retried(), [(3, 1)]);
    let forged = Request::post(&retry)
        .header("host", "127.0.0.1")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("id=3&attempt=1"))
        .unwrap();
    assert_eq!(f.send(forged).await.status, StatusCode::FORBIDDEN);
    assert_eq!(retried().len(), 1);
}

/// Has PR 7's run call `log` until what this gives is dropped.
fn data_call(f: &Fixture) -> sanic_runner::outputs::Call {
    let call = sanic_store::DataCall {
        tool: "log".into(),
        arguments: r#"{"text":"<i>spin</i>"}"#.into(),
        asked_at: "2026-06-12T12:00:00Z".into(),
        error: Some("cut_short".into()),
        ..Default::default()
    };
    let outputs = sanic_runner::outputs::Outputs::in_data_dir(f.data.path());
    let store = f.dashboard.app.store();
    let record = || store.record_data_call(f.run, &call);
    outputs.begin(f.run, &key(7), "log", record).unwrap()
}

fn said(stdout: &str, stderr: &str) -> sanic_runner::outputs::Heard {
    let mut heard = sanic_runner::outputs::Heard::default();
    heard.stdout.text = stdout.into();
    heard.stderr.text = stderr.into();
    heard
}

#[tokio::test]
async fn tool_outputs_show_a_call_while_it_runs_and_how_it_ended() {
    let f = fixture(false).await;
    let empty = f.get("/tool-outputs").await.body;
    assert!(empty.contains("No agent has called a data tool yet."));
    let token = || crate::live::token(&f.dashboard.app);
    let before = token();

    let mut call = data_call(&f);
    let id = call.id();
    let new = f.get("/tool-outputs/new?after=0").await.body;
    assert!(
        new.contains(&format!("/tool-outputs/new?after={id}\"")),
        "{new}"
    );
    assert!(new.contains("waiting its turn"), "{new}");
    assert!(new.contains("href=\"/pr/org/repo/7?run="), "{new}");
    assert!(new.contains("&lt;i&gt;spin&lt;/i&gt;"), "{new}");
    call.runs();
    let running = token();
    assert_ne!(before, running);
    call.keep(said("", "Log in at https://sso.example/?code=RING"));
    // What's open is told to reread.
    assert_ne!(token(), running);
    let from = format!("/tool-outputs/{id}");
    let live = f.get(&from).await.body;
    assert!(live.contains(&format!("hx-get=\"{from}\"")), "{live}");
    assert!(live.contains("running 0s"), "{live}");
    assert!(
        live.contains(
            "<pre>Log in at <a href=\"https://sso.example/?code=RING\" target=\"_blank\" \
             rel=\"noopener noreferrer nofollow\">https://sso.example/?code=RING</a></pre>"
        ),
        "{live}"
    );
    // It's open on the page too, without a click.
    let page = f.get("/tool-outputs").await.body;
    assert!(page.contains("Log in at"), "{page}");

    call.keep(said(
        "<script>alert(1)</script>\u{1b}[31m \u{202e}rings",
        "",
    ));
    f.dashboard.app.store().settle_data_call(id, None).unwrap();
    drop(call);
    let over = f.get(&from).await.body;
    assert!(
        !over.contains("hx-get") && over.contains(">done<"),
        "{over}"
    );
    assert!(
        over.contains("<pre>&lt;script&gt;alert(1)&lt;/script&gt; rings</pre>"),
        "{over}"
    );
    // One that's over is read once it's opened.
    let page = f.get(&format!("/tool-outputs?run={}", f.run)).await.body;
    assert!(
        page.contains("intersect once") && !page.contains("rings"),
        "{page}"
    );
    let other = f.get("/tool-outputs?run=999").await.body;
    assert!(!other.contains("toolcall\""), "{other}");
    // Another attempt at its run has calls of its own.
    let again = f.dashboard.app.store().record_given(f.run, &[], &[]);
    again.unwrap();
    assert_eq!(f.get(&from).await.body, "");
}

#[tokio::test]
async fn tool_outputs_say_how_a_call_failed_and_what_cant_be_read() {
    let f = fixture(false).await;
    for (error, shown) in [
        ("command_failed: exit status: 3", ">failed<"),
        ("timed_out: 60 seconds", ">timed out<"),
        ("cut_short", ">cut short<"),
        ("public_pr", ">not run<"),
    ] {
        let call = data_call(&f);
        let settled = (f.dashboard.app.store()).settle_data_call(call.id(), Some(error));
        settled.unwrap();
        let id = call.id();
        drop(call);
        let over = f.get(&format!("/tool-outputs/{id}")).await.body;
        assert!(over.contains(shown), "{over}");
        assert!(over.contains("It said nothing, or didn't run."), "{over}");
    }
    let mut call = data_call(&f);
    call.keep(said("x", ""));
    let file = format!("tool-outputs/{}/{}.json", f.run, call.id());
    std::fs::write(f.data.path().join(file), "x".repeat(2 << 20)).unwrap();
    let long = f.get(&format!("/tool-outputs/{}", call.id())).await.body;
    assert!(
        long.contains("can't be read") && long.len() < 4096,
        "{long}"
    );
}

#[tokio::test]
async fn the_strip_and_the_context_lead_to_tool_outputs() {
    let f = fixture(false).await;
    let part = "/pr/org/repo/7/tool-calls";
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(!page.contains("tool-calls"), "{page}");
    let given = ["log".to_owned()];
    let given = f.dashboard.app.store().add_given_data_tools(f.run, &given);
    given.unwrap();
    // Nothing to say yet, but it asks.
    let page = f.get("/pr/org/repo/7").await.body;
    let empty = format!(
        "<span id=\"tool-calls\" hx-get=\"{part}\" hx-trigger=\"{}\" hx-swap=\"outerHTML\"></span>",
        crate::live::TRIGGER
    );
    assert!(page.contains(&empty), "{page}");
    let call = data_call(&f);
    call.runs();
    let to = format!("href=\"/tool-outputs?run={}\"", f.run);
    let running = f.get(part).await.body;
    assert!(running.contains("<code>log</code> is running"), "{running}");
    assert!(running.contains(&to), "{running}");
    drop(call);
    let over = f.get(part).await.body;
    assert!(!over.contains("running") && over.contains(&to), "{over}");
    let context = format!("/pr/org/repo/7/runs/{}/beside", f.run);
    let context = f.get(&context).await.body;
    assert!(context.contains(&to), "{context}");
}
