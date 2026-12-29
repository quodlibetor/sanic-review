//! Calls from chats, which `serve` didn't start and which it may not see end.

use std::{fs::File, task::Poll};

use sanic_core::run::{Lost, ReviewResult, Verdict};
use sanic_runner::{
    chat::ChatTools,
    extra::Owner,
    place::Place,
    prompt::DEPENDENCY_SOURCE,
    review::{AgentProfile, AgentTools, RunSettings},
};
use sanic_store::{Asker, OpenChat};

use super::{super::chats, *};
use crate::logging::LogLines;

/// A chat with the world's run, which is over.
struct Chat {
    open: OpenChat,
    /// What `sanic-review chat` holds.
    lock: Option<File>,
}

type Profile = Arc<Mutex<String>>;

/// Has chats go by `profile`, a config, as it is at each call.
fn go_by(access: &Access, profile: &Profile, git_url: &str) {
    let (profile, git_url) = (Arc::clone(profile), git_url.to_owned());
    access.let_chats_ask(Box::new(move |name| {
        let config = Config::parse(&profile.lock().unwrap(), Path::new("/"), &VcsResolver)?;
        let found = config.profiles.iter().find(|p| p.name == name);
        let found = found.ok_or_else(|| eyre!("no such profile"))?;
        Ok(RunSettings::new(
            AgentProfile::from(found),
            &config.runner,
            &git_url,
        ))
    }));
}

impl World {
    /// The run finished, with a session.
    async fn chatting(own: Visibility) -> (Self, Profile) {
        let w = Self::new(own).await;
        w.access.end(w.run).await;
        {
            let mut store = w.store.lock().unwrap();
            store.claim_run(w.run).unwrap();
            let done = ReviewResult {
                summary: "Fine.".into(),
                summary_note: None,
                verdict: Verdict::Comment,
                comments: vec![],
                session_id: Some("sess".into()),
                transcript_path: "t".into(),
                resumed_from: None,
            };
            store.finish_review(w.run, &done).unwrap();
        }
        for name in ["org/rings", "org/tails"] {
            w.github.is(name, name, Visibility::Private);
            w.push(name, "one");
        }
        let profile = Profile::new(Mutex::new(PROFILE.to_owned()));
        go_by(&w.access, &profile, &w.git_url());
        (w, profile)
    }

    pub(super) fn git_url(&self) -> String {
        self.dir.path().join("github").display().to_string()
    }

    fn opened(&mut self, allow_edits: bool, printed: bool) -> Chat {
        let ready = |chat: &OpenChat| chats::make(&self.data, chat);
        let mut store = self.store.lock().unwrap();
        let opened = store.open_chat(self.run, self.run, allow_edits, printed, ready);
        drop(store);
        let (open, lock) = opened.unwrap();
        self.chat = Some(open.id);
        Chat { open, lock }
    }

    fn worktree(&self) -> PathBuf {
        let path = self.data.join("worktrees").join(self.run.to_string());
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn chats_dir(&self) -> PathBuf {
        self.data.join(format!("runs/{}/chat", self.run))
    }

    /// `serve` stops, and another starts.
    async fn restart(&mut self, profile: &Profile) {
        self.serving.abort();
        self.access = access(&self.data, &self.store, &self.github);
        go_by(&self.access, profile, &self.git_url());
        self.access.sweep().await;
        self.access.sweep_chats().await;
        let endpoint = loop {
            if let Some(endpoint) = Endpoint::open(&self.data).unwrap() {
                break endpoint;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        self.serving = tokio::spawn(endpoint.serve(Arc::clone(&self.access)));
    }
}

#[tokio::test]
async fn a_chat_has_the_tools_after_its_run_and_goes_on_that_runs_record() {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    assert_eq!(w.code("org/rings").await, "run_over");
    let _chat = w.opened(false, false);
    let given = w.checkout("org/rings").await.unwrap();
    assert!(Path::new(given["path"].as_str().unwrap()).starts_with(w.chats_dir()));
    assert_eq!(lib(&given), "one");
    w.github.code.lock().unwrap().push(CodeHit {
        repo: Some(RepoName::new("org", "tails")),
        path: "lib.rs".into(),
        commit: None,
        fragments: vec!["one".into()],
    });
    w.search(json!({ "query": "one" })).await.unwrap();
    let store = w.store.lock().unwrap();
    assert_eq!(store.run_checkouts(w.run).unwrap()[0].chat, w.chat);
    assert_eq!(store.run_searches(w.run).unwrap()[0].chat, w.chat);
    let given = store.session_given(w.run).unwrap().unwrap();
    assert_eq!(
        given.repos,
        [RepoName::new("org", "rings"), RepoName::new("org", "tails")]
    );
}

/// Whatever its bridge lists.
#[tokio::test]
async fn a_chat_that_may_edit_gets_searches_only() {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    let _chat = w.opened(true, false);
    assert_eq!(w.code("org/rings").await, "not_in_this_chat");
    assert!(!w.chats_dir().exists());
    w.search(json!({ "query": "one" })).await.unwrap();
}

#[tokio::test]
async fn a_chat_gets_no_packages() {
    let (mut w, _) = World::chatting(Visibility::Public).await;
    let _chat = w.opened(false, false);
    let asked = w.ask(DEPENDENCY_SOURCE, json!({ "name": "rings" })).await;
    assert_eq!(asked.unwrap_err().code, "not_in_this_chat");
}

#[tokio::test]
async fn a_chats_access_ends_with_it() {
    let (mut w, profile) = World::chatting(Visibility::Private).await;
    // It crashed: nobody closed it.
    let crashed = w.opened(false, false);
    w.checkout("org/rings").await.unwrap();
    drop(crashed.lock);
    assert_eq!(w.code("org/rings").await, "chat_over");
    w.restart(&profile).await;
    assert_eq!(w.code("org/rings").await, "chat_over");

    let closed = w.opened(false, false);
    w.checkout("org/rings").await.unwrap();
    w.store.lock().unwrap().close_chat(closed.open.id).unwrap();
    assert_eq!(w.code("org/rings").await, "chat_over");

    // Nothing runs a printed one, so it lasts as long as its worktree.
    let worktree = w.worktree();
    let printed = w.opened(false, true);
    assert!(printed.lock.is_none());
    w.checkout("org/rings").await.unwrap();
    std::fs::remove_dir(&worktree).unwrap();
    assert_eq!(w.code("org/rings").await, "chat_over");
    // Whatever is there next.
    w.worktree();
    assert_eq!(w.code("org/rings").await, "chat_over");
    w.restart(&profile).await;
    w.worktree();
    assert_eq!(w.code("org/rings").await, "chat_over");

    w.chat = Some(999);
    assert_eq!(w.code("org/rings").await, "chat_over");
}

#[tokio::test]
async fn a_call_in_progress_stops_when_its_chat_does() {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    let Chat { open, lock } = w.opened(false, false);
    w.github.hangs.store(true, Ordering::SeqCst);
    let search = w.search(json!({ "query": "one" }));
    let end = async {
        while w.github.searched.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Its files stay while a call uses them.
        let unused = chats::unused(&w.data, open.id, Duration::ZERO).await;
        assert!(unused.unwrap().is_none());
        drop(lock);
        let unused = chats::unused(&w.data, open.id, Duration::from_secs(10)).await;
        assert!(unused.unwrap().is_some());
    };
    let (answer, ()) = tokio::join!(search, end);
    assert_eq!(answer.unwrap_err().code, "chat_over");
}

/// A chat can stay open for days, while the config, a repository's visibility
/// and a PR's head all change.
#[tokio::test]
async fn each_of_a_chats_calls_goes_by_how_things_are_then() {
    let (mut w, profile) = World::chatting(Visibility::Private).await;
    let _chat = w.opened(false, false);
    w.checkout("org/rings").await.unwrap();
    w.open("org/rings", 3, "main", &[("lib.rs", "faster")]);
    w.pull("org/rings", 3).await.unwrap();
    w.open(
        "org/rings",
        3,
        "pr-3",
        &[(".claude/skills/x/SKILL.md", "x")],
    );
    assert_eq!(
        w.pull("org/rings", 3).await.unwrap_err().code,
        "claude_hold"
    );

    w.github.is("org/repo", "org/repo", Visibility::Public);
    assert_eq!(w.code("org/rings").await, "not_available");
    w.github.is("org/repo", "org/repo", Visibility::Private);

    let configure = |text: &str| text.clone_into(&mut profile.lock().unwrap());
    configure("[profile.p]\nrepos = [{ github = \"org/repo\" }]\n");
    assert_eq!(w.code("org/rings").await, "not_in_reach");
    configure(&PROFILE.replace("[profile.p]\n", "[profile.p]\nagent_github = false\n"));
    assert_eq!(w.code("org/rings").await, "not_configured");
    configure(&PROFILE.replace("profile.p", "profile.other"));
    assert_eq!(w.code("org/rings").await, "not_configured");
    configure(PROFILE);
    w.checkout("org/rings").await.unwrap();
}

/// By what its session is on record as having had, and by the config as it is.
#[tokio::test]
async fn a_chat_calls_the_data_tools_on_record_unless_it_may_edit() {
    let (mut w, profile) = World::chatting(Visibility::Private).await;
    let tool = |name: &str| {
        format!("[data_tools.{name}]\ndescription = \"d\"\ncommand = [\"/bin/echo\", \"{name}\"]\n")
    };
    let configure = |more: &str| {
        let with = PROFILE.replace("[profile.p]\n", &format!("[profile.p]\n{more}"));
        *profile.lock().unwrap() = format!("{with}\n{}{}", tool("rings"), tool("zones"));
    };
    configure("data_tools = [\"rings\", \"zones\"]\nagent_github = false\n");
    let given = ["rings".to_owned()];
    let store = Arc::clone(&w.store);
    let record = store.lock().unwrap().add_given_data_tools(w.run, &given);
    record.unwrap();

    let chat = w.opened(false, false);
    let answer = w.ask("rings", json!({})).await.unwrap();
    assert_eq!(answer["output"], "rings\n");
    let code = async |w: &World, tool| w.ask(tool, json!({})).await.unwrap_err().code;
    assert_eq!(code(&w, "zones").await, "invalid_request");
    assert_eq!(w.code("org/rings").await, "not_configured");
    let calls = store.lock().unwrap().run_data_calls(w.run).unwrap();
    assert_eq!((calls.len(), calls[0].chat), (1, w.chat));

    // What it called counts after a restart.
    for _ in 1..crate::mcp::access::data::MAX_DATA_CALLS {
        w.ask("rings", json!({})).await.unwrap();
    }
    // Nor does one past the limit get another row for each `serve`.
    for _ in 0..2 {
        w.restart(&profile).await;
        for _ in 0..2 {
            assert_eq!(code(&w, "rings").await, "limit_reached");
        }
    }
    let calls = store.lock().unwrap().run_data_calls(w.run).unwrap();
    assert_eq!(
        calls.len(),
        crate::mcp::access::data::MAX_DATA_CALLS as usize + 1
    );
    drop(chat);

    let _next = w.opened(false, false);
    w.ask("rings", json!({})).await.unwrap();
    w.github.is("org/repo", "org/repo", Visibility::Public);
    assert_eq!(code(&w, "rings").await, "public_pr");
    w.github.is("org/repo", "org/repo", Visibility::Private);
    configure("");
    assert_eq!(code(&w, "rings").await, "invalid_request");
    configure("data_tools = [\"rings\"]\n");
    w.ask("rings", json!({})).await.unwrap();
    let _edits = w.opened(true, false);
    assert_eq!(code(&w, "rings").await, "invalid_request");
}

#[tokio::test]
async fn a_chat_keeps_what_it_has_and_its_limits_as_serve_restarts() {
    let (mut w, profile) = World::chatting(Visibility::Private).await;
    let _chat = w.opened(false, false);
    let one = w.checkout("org/rings").await.unwrap();
    // It would go if the checkout were made again.
    let path = Path::new(one["path"].as_str().unwrap());
    std::fs::write(path.join("marked"), "").unwrap();
    for n in 1..crate::mcp::access::MAX_CHECKOUTS {
        w.push("org/tails", &format!("t{n}"));
        w.checkout("org/tails").await.unwrap();
    }
    w.restart(&profile).await;
    assert_eq!(w.checkout("org/rings").await.unwrap(), one);
    assert!(path.join("marked").exists());
    w.push("org/tails", "another");
    assert_eq!(w.code("org/tails").await, "limit_reached");
    // The next chat with the run has its own.
    let _next = w.opened(false, false);
    w.checkout("org/tails").await.unwrap();
}

#[tokio::test]
async fn cleaning_up_takes_only_what_no_chat_uses() {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    let worktree = w.worktree();
    let left = |w: &World| (w.chats_dir().exists(), w.worktree_exists());
    let chat = w.opened(false, false);
    w.checkout("org/rings").await.unwrap();
    w.access.sweep().await;
    w.access.sweep_chats().await;
    assert_eq!(left(&w), (true, true), "of an open chat");

    // `sanic-review chat` was killed, and its `claude` goes on.
    let bridge = chats::in_use(&w.data, chat.open.id).unwrap();
    drop(chat.lock);
    w.access.sweep_chats().await;
    assert_eq!(left(&w), (true, true), "of a chat that's still read");
    drop(bridge);
    w.access.sweep_chats().await;
    assert_eq!(left(&w), (false, false));
    assert!(w.store.lock().unwrap().open_chats().unwrap().is_empty());
    let files = std::fs::read_dir(socket_dir(&w.data)).unwrap();
    let mut names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
    assert!(!names.any(|name| name.starts_with("chat-")));

    // A printed one stays until you clean it up.
    std::fs::create_dir_all(&worktree).unwrap();
    let printed = w.opened(false, true);
    w.checkout("org/rings").await.unwrap();
    w.access.sweep_chats().await;
    assert_eq!(left(&w), (true, true));
    // One killed as it ended isn't on record as open.
    w.store.lock().unwrap().close_chat(printed.open.id).unwrap();
    w.access.sweep_chats().await;
    assert_eq!(left(&w), (false, true));
}

/// Its command is only printed once it has a worktree, which its process has
/// the place of until then.
#[tokio::test]
async fn a_printed_chat_isnt_over_before_it_has_its_worktree() {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    let place = Place::take(&w.data, w.run).unwrap();
    let _chat = w.opened(false, true);
    assert_eq!(w.code("org/rings").await, "chat_over");
    w.access.sweep_chats().await;
    w.worktree();
    drop(place);
    w.checkout("org/rings").await.unwrap();
}

/// Lets `dir` be written to, or not.
fn writable(dir: &Path, yes: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if yes { 0o700 } else { 0o500 };
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Its worktree can't be removed for now. It's over all the same, and stays on
/// record until that can be.
#[tokio::test]
async fn what_couldnt_be_removed_is_tried_again() {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    let stuck = w.worktree().join("stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("file"), "").unwrap();
    writable(&stuck, false);
    if std::fs::write(stuck.join("other"), "").is_ok() {
        // Root can write anywhere.
        return;
    }
    let crashed = w.opened(false, false);
    drop(crashed.lock);
    w.access.sweep_chats().await;
    assert!(stuck.exists());
    let on_record = |w: &World| w.store.lock().unwrap().open_chats().unwrap().len();
    assert_eq!(on_record(&w), 1);
    assert_eq!(w.code("org/rings").await, "chat_over");
    writable(&stuck, true);
    w.access.sweep_chats().await;
    assert!(!w.worktree_exists());
    assert_eq!(on_record(&w), 0);
}

#[tokio::test]
async fn a_chat_that_cant_be_cleaned_up_after_doesnt_keep_the_rest() {
    let (w, _) = World::chatting(Visibility::Private).await;
    // The first's lock can't be had, as a directory is in its way.
    let store = Arc::clone(&w.store);
    let opened = |worktree_run: i64| {
        let ready = |chat: &OpenChat| chats::make(&w.data, chat);
        let mut store = store.lock().unwrap();
        store.open_chat(w.run, worktree_run, false, false, ready)
    };
    drop(opened(100).unwrap());
    drop(opened(w.run).unwrap());
    std::fs::create_dir_all(w.data.join("worktrees/100.lock")).unwrap();
    w.worktree();
    w.access.sweep_chats().await;
    assert!(!w.worktree_exists());
    let left = store.lock().unwrap().open_chats().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].worktree_run, 100);
}

/// `serve` stopped partway through cleaning up after a chat that crashed.
#[tokio::test]
async fn a_cleanup_cut_short_is_finished_by_the_next() {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    w.worktree();
    let chat = w.opened(false, false);
    w.checkout("org/rings").await.unwrap();
    drop(chat.lock);
    {
        let mut sweep = std::pin::pin!(w.access.sweep_chats());
        while w.chats_dir().exists() {
            // One step at a time, however long each takes.
            let step = std::future::poll_fn(|cx| Poll::Ready(sweep.as_mut().poll(cx)));
            assert!(step.await.is_pending());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    assert!(
        w.worktree_exists(),
        "it was over before it could be cut short"
    );
    w.access.sweep_chats().await;
    assert!(!w.worktree_exists());
    assert!(w.store.lock().unwrap().open_chats().unwrap().is_empty());
}

/// A sweep looks the open chats up once, and gets to each in its own time.
#[tokio::test]
async fn a_cleanup_leaves_the_chat_that_came_after_the_one_it_looked_up() {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    let crashed = w.opened(false, false);
    drop(crashed.lock);
    chats::forget(&w.data, crashed.open.id);
    let worktree = w.worktree();
    let _next = w.opened(false, false);
    w.checkout("org/rings").await.unwrap();
    std::fs::write(worktree.join("edited"), "").unwrap();
    w.access.sweep_chat(&crashed.open).await.unwrap();
    assert!(worktree.join("edited").exists() && w.chats_dir().exists());

    // Nor one that has the path but isn't on record yet.
    let crashed = w.opened(false, false);
    drop(crashed.lock);
    let place = Place::take(&w.data, w.run).unwrap();
    w.access.sweep_chats().await;
    assert!(worktree.join("edited").exists());
    drop(place);
    w.access.sweep_chats().await;
    assert!(!worktree.exists());
}

/// A chat that can't ask isn't on record itself, so the one that crashed there
/// before it still is.
#[tokio::test]
async fn a_cleanup_leaves_a_worktree_another_made_since() {
    for printed in [false, true] {
        let (mut w, _) = World::chatting(Visibility::Private).await;
        let crashed = w.opened(false, printed);
        drop(crashed.lock);
        std::fs::create_dir_all(w.chats_dir()).unwrap();
        {
            let store = w.store.lock().unwrap();
            chats::end_before(&w.data, &store, w.run).unwrap();
        }
        let edited = w.worktree().join("edited");
        std::fs::write(&edited, "").unwrap();
        w.access.sweep_chats().await;
        assert!(edited.exists(), "printed: {printed}");
        // Its own is gone, and so it's off the record.
        assert!(!w.chats_dir().exists());
        assert!(w.store.lock().unwrap().open_chats().unwrap().is_empty());
    }
}

/// A chat from before there were marks for whose a worktree is, which crashed.
/// Its worktree was checked out `before` it wrote its config, or later.
async fn unmarked(printed: bool, before: bool) -> (World, PathBuf) {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    let chat = w.opened(false, printed);
    let mark = format!("chat-{}.worktree", chat.open.id);
    std::fs::remove_file(socket_dir(&w.data).join(mark)).unwrap();
    // As a printed one's is noticed to be over, and as a crash lets go of it.
    chats::end(&w.data, chat.open.id).unwrap();
    drop(chat.lock);
    let edited = w.worktree().join("edited");
    std::fs::write(&edited, "").unwrap();
    let config = ChatTools::of(&w.data, w.run).config;
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    AgentTools {
        program: "sanic-review".into(),
        data_dir: w.data.clone(),
        dir: w.chats_dir(),
        repositories: true,
        dependencies: false,
        data: vec![],
        failed: Arc::default(),
        waits: Arc::default(),
    }
    .write_chat_config(chat.open.id, false, &config)
    .await
    .unwrap();
    let told = std::fs::metadata(&config).unwrap().modified().unwrap();
    let minute = Duration::from_mins(1);
    let made = if before { told - minute } else { told + minute };
    let git = File::create(w.worktree().join(".git")).unwrap();
    git.set_modified(made).unwrap();
    (w, edited)
}

#[tokio::test]
async fn a_chat_from_before_the_marks_is_cleaned_up_after() {
    for printed in [false, true] {
        let (w, _) = unmarked(printed, true).await;
        w.access.sweep_chats().await;
        assert!(!w.worktree_exists(), "printed: {printed}");
        assert!(w.store.lock().unwrap().open_chats().unwrap().is_empty());
    }
}

/// Another could have come after it, which kept no record of that either.
#[tokio::test]
async fn a_worktree_that_may_be_a_later_chats_is_left_to_you() {
    let (w, edited) = unmarked(false, false).await;
    let on_record = |w: &World| w.store.lock().unwrap().open_chats().unwrap().len();
    let log = LogLines::default();
    let logging = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(log.clone())
        .finish();
    let logging = tracing::subscriber::set_default(logging);
    for _ in 0..3 {
        w.access.sweep_chats().await;
        assert!(edited.exists());
        assert_eq!(on_record(&w), 1);
    }
    drop(logging);
    // It isn't news each time.
    let (lines, _) = log.snapshot();
    let said = lines.iter().filter(|line| line.contains("--cleanup"));
    let warned: Vec<_> = said.map(|line| line.contains("WARN")).collect();
    assert_eq!(warned, [true, false, false]);
    std::fs::remove_dir_all(w.worktree()).unwrap();
    w.access.sweep_chats().await;
    assert_eq!(on_record(&w), 0);
}

/// Whoever takes the path now says so, whichever version the chat before it
/// began in.
#[tokio::test]
async fn a_path_taken_from_a_chat_from_before_the_marks_isnt_its_own() {
    let (w, edited) = unmarked(false, true).await;
    std::fs::remove_dir_all(w.worktree()).unwrap();
    chats::end_before(&w.data, &w.store.lock().unwrap(), w.run).unwrap();
    w.worktree();
    std::fs::write(&edited, "").unwrap();
    w.access.sweep_chats().await;
    assert!(edited.exists());
    assert!(w.store.lock().unwrap().open_chats().unwrap().is_empty());
}

/// By its record alone, once `serve` has restarted.
#[tokio::test]
async fn a_chat_is_told_a_prs_words_are_others_however_old_its_answer() {
    let (mut w, profile) = World::chatting(Visibility::Private).await;
    let _chat = w.opened(false, false);
    w.open("org/rings", 3, "main", &[("lib.rs", "two")]);
    let first = w.pull("org/rings", 3).await.unwrap();
    w.restart(&profile).await;
    w.open("org/rings", 3, "pr-3", &[("lib.rs", "three")]);
    let github = w.dir.path().join("github/org/rings.git");
    std::fs::rename(&github, github.with_extension("away")).unwrap();
    let stale = w.pull("org/rings", 3).await.unwrap();
    assert!(stale["stale"].is_string(), "{stale}");
    for field in ["path", "url", "untrusted"] {
        assert!(first[field].is_string());
        assert_eq!(stale[field], first[field]);
    }
}

impl World {
    fn worktree_exists(&self) -> bool {
        self.data.join(format!("worktrees/{}", self.run)).exists()
    }
}

/// The run's own agent had them, and then a chat before this one.
#[tokio::test]
async fn a_chat_gets_back_what_the_session_had_at_the_commits_it_had() {
    let (mut w, _) = World::chatting(Visibility::Private).await;
    let had_by = |w: &World, by: Asker, repo: &str, commit: &str| {
        let at = BranchCommit {
            branch: "main".into(),
            commit: commit.into(),
            looked_at: "2026-01-01T00:00:00Z".into(),
        };
        let store = w.store.lock().unwrap();
        let repo = RepoName::parse(repo).unwrap();
        let row = store.record_checkout(by, &repo, None, &at, None, false);
        store.land_checkout(row.unwrap()).unwrap();
    };
    let rings = w.push("org/rings", "two");
    let tails = w.push("org/tails", "two");
    let first = w.opened(false, false);
    had_by(&w, w.run.into(), "org/rings", &rings);
    let by = Asker {
        run: w.run,
        chat: Some(first.open.id),
    };
    had_by(&w, by, "org/tails", &tails);
    w.push("org/rings", "three");
    let had = w.store.lock().unwrap().session_checkouts(w.run).unwrap();
    assert_eq!(had.len(), 2);

    let give = async |w: &World, chat: &Chat| {
        let terms = Terms {
            repositories: true,
            data_tools: vec![],
            key: queued(0).request.key,
            reach: reach(),
            private_from_public: false,
            trusted_bases: vec![],
            references: vec![],
            dependency_source: sanic_core::config::DependencySource::Public,
            git_url: w.git_url(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            timeout: Duration::from_mins(1),
        };
        w.access.give_chat_back(&chat.open, terms, &had).await
    };
    let second = w.opened(false, false);
    let (given, lost) = give(&w, &second).await.unwrap();
    assert_eq!(lost, None);
    let extras = sanic_runner::extra::Extras::in_data_dir(&w.data);
    let was =
        |owner, name: &str, commit: &str| extras.path(owner, &RepoName::new("org", name), commit);
    assert_eq!(given[0].path, was(Owner::Chat(w.run), "tails", &tails));
    assert_eq!(given[1].path, was(Owner::Run(w.run), "rings", &rings));
    let now = given[1].now.as_ref().unwrap();
    assert_eq!(now.commit, rings);
    let text = std::fs::read_to_string(now.path.as_ref().unwrap().join("lib.rs"));
    assert_eq!(text.unwrap(), "two");
    // `serve` knows what it has, and doesn't count that.
    let same = w.store.lock().unwrap().run_checkouts(w.run).unwrap();
    assert!(same.iter().any(|a| a.given_back && a.chat == w.chat));

    // One it lost is named, and it has the rest.
    w.github.is("org/tails", "chaos/tails", Visibility::Private);
    let third = w.opened(false, false);
    let (given, lost) = give(&w, &third).await.unwrap();
    assert_eq!(lost, Some(Lost::Dirs(vec!["org/tails".into()])));
    assert!(given[0].now.is_err() && given[1].now.is_ok());
    w.github.down.store(true, Ordering::SeqCst);
    assert!(give(&w, &third).await.is_err());
}
