//! Tests of calls made over the socket, as the bridge makes them, against a
//! fake GitHub and local git repositories.

use std::{
    collections::HashMap,
    io,
    net::TcpStream,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use color_eyre::eyre::eyre;
use sanic_core::{
    clock::SystemClock,
    config::{Config, DependencySource, Reach},
    pr::PrKey,
    repo::{RepoName, Visibility},
    run::{BranchCommit, Reference},
};
use sanic_github::{
    ApiError, CodeHit, CodePage, CodeScope, CodeText, PublicRepos, PullState, Quota, SeenPull,
    SeenRepo,
};
use sanic_runner::{
    downloads::{Downloads, Got},
    prompt::{CHECKOUT_REPO, SEARCH_CODE},
    review::{ReferenceDir, SnapshotDir},
    vcs::VcsResolver,
};
use sanic_store::Store;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::UnixStream,
};

use super::{
    Answer, Caller, MAX_LINE, Refusal, SOCKET, SocketPath,
    access::{Access, Terms},
    bridge::ask,
    endpoint::Endpoint,
    read_line, socket_dir,
};
use crate::{
    references::References,
    visibility::{Listed, Looked, Lookups, Pulled, Searched, Visibilities},
    work::tests::{gated_pr, queued},
};

mod back;
mod chats;
mod packages;
mod pulls;
mod searches;

/// What each repository and PR is, and whether GitHub is up.
#[derive(Default)]
pub(crate) struct GitHub {
    repos: Mutex<HashMap<RepoName, SeenRepo>>,
    pulls: Mutex<HashMap<PrKey, SeenPull>>,
    down: AtomicBool,
    /// How many more lookups fail.
    failures: AtomicU32,
    /// Whether what PRs are is never answered.
    hangs_on_pulls: AtomicBool,
    limited: AtomicBool,
    /// How many repositories each lookup was for.
    asked: Mutex<Vec<usize>>,
    /// The PRs looked up.
    asked_pulls: Mutex<Vec<PrKey>>,
    /// The code there is, whether or not a search's scopes cover it.
    code: Mutex<Vec<CodeHit>>,
    /// Whether searches come back unfinished.
    unfinished: AtomicBool,
    /// Whether searches, and only those, are limited.
    search_limited: AtomicBool,
    /// Whether searches are refused.
    refuses: AtomicBool,
    /// Whether searches are never answered.
    hangs: AtomicBool,
    /// The scopes and page of each search.
    searched: Mutex<Vec<(Vec<CodeScope>, u32)>>,
    /// How long polling holds lookups back.
    held_back: Mutex<Option<Duration>>,
}

impl GitHub {
    pub(crate) fn is(&self, asked: &str, named: &str, visibility: Visibility) {
        let repo = |name| RepoName::parse(name).unwrap();
        let seen = SeenRepo {
            repo: repo(named),
            visibility,
        };
        self.repos.lock().unwrap().insert(repo(asked), seen);
    }

    pub(crate) fn fails(&self, times: u32) {
        self.failures.store(times, Ordering::SeqCst);
    }

    pub(crate) fn hangs_on_pulls(&self) {
        self.hangs_on_pulls.store(true, Ordering::SeqCst);
    }

    fn up(&self) -> Result<(), ApiError> {
        let left = |left: u32| left.checked_sub(1);
        let failing = self
            .failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, left);
        if failing.is_ok() || self.down.load(Ordering::SeqCst) {
            return Err(ApiError::Other(eyre!("GitHub is down")));
        }
        if self.limited.load(Ordering::SeqCst) {
            let retry_after = Duration::from_secs(90);
            return Err(ApiError::RateLimited { retry_after });
        }
        Ok(())
    }
}

impl Visibilities for GitHub {
    fn look<'a>(&'a self, repos: &'a [RepoName]) -> Looked<'a> {
        Box::pin(async move {
            self.asked.lock().unwrap().push(repos.len());
            self.up()?;
            let known = self.repos.lock().unwrap();
            Ok(repos.iter().map(|repo| known.get(repo).cloned()).collect())
        })
    }
}

impl Lookups for GitHub {
    fn pull<'a>(&'a self, key: &'a PrKey) -> Pulled<'a> {
        Box::pin(async move {
            self.asked_pulls.lock().unwrap().push(key.clone());
            if self.hangs_on_pulls.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.up()?;
            Ok(self.pulls.lock().unwrap().get(key).cloned())
        })
    }

    fn public_repos<'a>(&'a self, owner: &'a str) -> Listed<'a> {
        Box::pin(async move {
            self.up()?;
            let known = self.repos.lock().unwrap();
            let public = |seen: &&SeenRepo| {
                seen.repo.owner == owner && seen.visibility == Visibility::Public
            };
            let mut repos: Vec<_> = known
                .values()
                .filter(public)
                .map(|s| s.repo.clone())
                .collect();
            repos.sort();
            Ok(PublicRepos { repos, more: false })
        })
    }

    /// Whatever the scopes: that `serve` checks what comes back is the point.
    fn search<'a>(
        &'a self,
        text: &'a CodeText,
        scopes: &'a [CodeScope],
        page: u32,
    ) -> Searched<'a> {
        Box::pin(async move {
            self.searched.lock().unwrap().push((scopes.to_vec(), page));
            self.up()?;
            if self.search_limited.load(Ordering::SeqCst) {
                let retry_after = Duration::from_mins(2);
                return Err(ApiError::RateLimited { retry_after });
            }
            if self.hangs.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            // As the real one does with one that's too long.
            if self.refuses.load(Ordering::SeqCst) || text.length(scopes) > 1000 {
                return Ok(None);
            }
            let hits = self.code.lock().unwrap().clone();
            // One it finds none of the scopes for, it says it didn't finish.
            let known = |scope: &CodeScope| match scope {
                CodeScope::Repo(repo) => {
                    let known = self.repos.lock().unwrap();
                    known.values().any(|seen| seen.repo == *repo)
                }
                CodeScope::Owner(_) => true,
            };
            if !scopes.iter().any(known) {
                return Ok(Some(CodePage {
                    hits: Vec::new(),
                    total: 0,
                    incomplete: true,
                }));
            }
            Ok(Some(CodePage {
                total: hits.len() as u64,
                hits,
                incomplete: self.unfinished.load(Ordering::SeqCst),
            }))
        })
    }

    fn searches_left(&self) -> Option<Quota> {
        None
    }
}

/// A `serve` with the socket, and a run of `org/repo`'s PR whose profile
/// reaches `org` and `quodlibetor/tornado`.
struct World {
    dir: TempDir,
    data: PathBuf,
    github: Arc<GitHub>,
    store: Arc<Mutex<Store>>,
    access: Arc<Access>,
    serving: tokio::task::JoinHandle<()>,
    run: i64,
    /// The chat that asks, rather than the run.
    chat: Option<i64>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        // Yours may ignore what these add.
        .args(["-c", "core.excludesFile=/dev/null"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn access(data: &Path, store: &Arc<Mutex<Store>>, github: &Arc<GitHub>) -> Arc<Access> {
    let held_back = Arc::clone(github);
    Arc::new(Access::new(
        data,
        "sanic-review".into(),
        Arc::clone(store),
        Arc::new(SystemClock),
        Arc::clone(github) as Arc<dyn Lookups>,
        Box::new(move || *held_back.held_back.lock().unwrap()),
    ))
}

const PROFILE: &str =
    "[profile.p]\nreach = [\"quodlibetor/tornado\"]\nrepos = [{ github = \"org\" }]\n";

fn reach() -> Reach {
    let config = Config::parse(PROFILE, Path::new("/"), &VcsResolver).unwrap();
    config.profiles[0].whole_reach()
}

impl World {
    /// The PR's repository is as `own` says.
    async fn new(own: Visibility) -> Self {
        Self::at("data", own).await
    }

    async fn at(data: &str, own: Visibility) -> Self {
        let dir = TempDir::new().unwrap();
        let data = dir.path().join(data);
        let mut store = Store::open_in_memory().unwrap();
        store
            .record_whole(&gated_pr("h1", &[]), "me", "p", &[])
            .unwrap();
        let run = store.queue_review(&queued(0).request).unwrap().unwrap().id;
        store.record_given(run, &[], &[]).unwrap();
        let store = Arc::new(Mutex::new(store));
        let github = Arc::new(GitHub::default());
        github.is("org/repo", "org/repo", own);
        let access = access(&data, &store, &github);
        let endpoint = Endpoint::open(&data).unwrap().unwrap();
        let serving = tokio::spawn(endpoint.serve(Arc::clone(&access)));
        let world = Self {
            dir,
            data,
            github,
            store,
            access,
            serving,
            run,
            chat: None,
        };
        world.grant(false, &[]).await;
        world
    }

    async fn grant(&self, private_from_public: bool, references: &[ReferenceDir]) {
        let timeout = Duration::from_mins(1);
        self.grant_for(timeout, private_from_public, references)
            .await;
    }

    /// [`World::grant`], for a run that may take `timeout`.
    async fn grant_for(
        &self,
        timeout: Duration,
        private_from_public: bool,
        references: &[ReferenceDir],
    ) {
        self.grant_at("h1", timeout, private_from_public, references)
            .await;
    }

    /// [`World::grant_for`], for a run that reviews `head`.
    async fn grant_at(
        &self,
        head: &str,
        timeout: Duration,
        private_from_public: bool,
        references: &[ReferenceDir],
    ) {
        let terms = Terms {
            key: queued(0).request.key,
            reach: reach(),
            private_from_public,
            trusted_bases: vec![],
            references: references
                .iter()
                .map(|r| r.reference.repo.clone())
                .collect(),
            dependency_source: DependencySource::Public,
            git_url: self.dir.path().join("github").display().to_string(),
            head_sha: head.into(),
            base_sha: "b1".into(),
            timeout,
        };
        self.access
            .grant(self.run, terms, references)
            .await
            .unwrap();
    }

    /// [`World::grant`], under a profile that reaches `repo` too.
    async fn grant_reaching(&self, repo: &str, private_from_public: bool) {
        let more = format!("reach = [\"{repo}\", ");
        let config = PROFILE.replace("reach = [", &more);
        let config = Config::parse(&config, Path::new("/"), &VcsResolver).unwrap();
        let terms = Terms {
            key: queued(0).request.key,
            reach: config.profiles[0].whole_reach(),
            private_from_public,
            trusted_bases: vec![],
            references: vec![],
            git_url: self.dir.path().join("github").display().to_string(),
            head_sha: "h1".into(),
            timeout: Duration::from_mins(1),
            dependency_source: DependencySource::Public,
            base_sha: "b1".into(),
        };
        self.access.grant(self.run, terms, &[]).await.unwrap();
    }

    /// Starts the run over, under a profile that trusts `bases`.
    async fn trust(&self, bases: &[&str]) {
        let terms = Terms {
            key: queued(0).request.key,
            reach: reach(),
            private_from_public: false,
            trusted_bases: bases.iter().map(ToString::to_string).collect(),
            references: vec![],
            dependency_source: DependencySource::Public,
            git_url: self.dir.path().join("github").display().to_string(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            timeout: Duration::from_mins(1),
        };
        self.access.grant(self.run, terms, &[]).await.unwrap();
    }

    /// Moves `repo`'s default branch on, making it at first.
    fn push(&self, repo: &str, contents: &str) -> String {
        let bare = self.dir.path().join(format!("github/{repo}.git"));
        let work = self.dir.path().join("work").join(repo);
        if !work.exists() {
            std::fs::create_dir_all(&bare).unwrap();
            std::fs::create_dir_all(&work).unwrap();
            git(&bare, &["init", "-q", "--bare", "-b", "main"]);
            git(&work, &["init", "-q", "-b", "main"]);
        }
        std::fs::write(work.join("lib.rs"), contents).unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", contents]);
        git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);
        git(&work, &["rev-parse", "HEAD"])
    }

    async fn call(&self, arguments: Value) -> Result<Value, Refusal> {
        self.ask(CHECKOUT_REPO, arguments).await
    }

    async fn search(&self, arguments: Value) -> Result<Value, Refusal> {
        self.ask(SEARCH_CODE, arguments).await
    }

    async fn ask(&self, tool: &str, arguments: Value) -> Result<Value, Refusal> {
        match ask(&self.data, self.caller(), tool.into(), arguments).await {
            Answer::Given(given) => Ok(given),
            Answer::Refused(refusal) => Err(refusal),
        }
    }

    async fn checkout(&self, repo: &str) -> Result<Value, Refusal> {
        self.call(json!({ "repo": repo })).await
    }

    async fn code(&self, repo: &str) -> String {
        self.checkout(repo).await.unwrap_err().code
    }

    async fn connect(&self) -> UnixStream {
        let path = socket_dir(&self.data).join(SOCKET);
        UnixStream::connect(path).await.unwrap()
    }

    fn caller(&self) -> Caller {
        self.chat.map_or(Caller::Run(self.run), Caller::Chat)
    }

    fn extra(&self) -> PathBuf {
        self.data.join("extra").join(self.run.to_string())
    }
}

fn lib(answer: &Value) -> String {
    let path = Path::new(answer["path"].as_str().unwrap());
    std::fs::read_to_string(path.join("lib.rs")).unwrap()
}

#[tokio::test]
async fn a_repository_in_reach_is_checked_out_and_refreshed_at_a_new_path() {
    let w = World::new(Visibility::Private).await;
    w.github.is("org/rings", "org/rings", Visibility::Private);
    let first = w.push("org/rings", "one");
    let one = w.checkout("Org/Rings").await.unwrap();
    assert_eq!(
        (&one["repo"], &one["branch"]),
        (&json!("org/rings"), &json!("main"))
    );
    assert_eq!(one["commit"], first);
    assert!(Path::new(one["path"].as_str().unwrap()).starts_with(w.extra()));
    // Nothing moved, so it's the same one.
    assert_eq!(w.checkout("org/rings").await.unwrap(), one);

    let second = w.push("org/rings", "two");
    let two = w.checkout("org/rings").await.unwrap();
    assert_eq!(
        (&two["commit"], &two["previous"]["path"]),
        (&json!(second), &one["path"])
    );
    assert_eq!((lib(&one), lib(&two)), ("one".into(), "two".into()));

    // The session counts as given it from now on.
    let given = w.store.lock().unwrap().session_given(w.run).unwrap();
    assert_eq!(given.unwrap().repos, [RepoName::new("org", "rings")]);
    assert_eq!(
        w.store.lock().unwrap().run_checkouts(w.run).unwrap().len(),
        2
    );

    // It has what it had when the remote can't be reached, and says so.
    std::fs::rename(w.dir.path().join("github"), w.dir.path().join("gone")).unwrap();
    let stale = w.checkout("org/rings").await.unwrap();
    assert_eq!(stale["path"], two["path"]);
    assert!(
        stale["stale"]
            .as_str()
            .unwrap()
            .contains("couldn't be fetched")
    );

    w.access.end(w.run).await;
    assert!(!w.extra().exists());
    assert_eq!(w.code("org/rings").await, "run_over");
}

/// What a run started with is as good as what it asked for.
#[tokio::test]
async fn an_unmoved_snapshot_is_its_own_answer() {
    let w = World::new(Visibility::Private).await;
    let tornado = RepoName::new("quodlibetor", "tornado");
    w.github.is(
        "quodlibetor/tornado",
        "quodlibetor/tornado",
        Visibility::Public,
    );
    let commit = w.push("quodlibetor/tornado", "one");
    let reference = ReferenceDir {
        reference: Reference {
            repo: tornado,
            at: Some(BranchCommit {
                branch: "main".into(),
                commit,
                looked_at: "2026-01-01T00:00:00Z".into(),
            }),
            error: None,
        },
        dir: Some(SnapshotDir::Unheld("/snapshot".into())),
    };
    w.grant(false, &[reference]).await;
    let had = w.checkout("quodlibetor/tornado").await.unwrap();
    assert_eq!(had["path"], "/snapshot");
    w.push("quodlibetor/tornado", "two");
    let moved = w.checkout("quodlibetor/tornado").await.unwrap();
    assert_eq!(moved["previous"]["path"], "/snapshot");
    assert_eq!(lib(&moved), "two");
}

/// A public PR's text can come from anyone, so its agent can't learn which
/// private repositories exist: whatever it's refused, it's told the same.
#[tokio::test]
async fn a_public_prs_refusals_are_all_alike() {
    let w = World::new(Visibility::Public).await;
    let managed = "amy_acme/hidden";
    w.grant_reaching(managed, false).await;
    w.github.is("org/open", "org/open", Visibility::Public);
    w.github.is("org/closed", "org/closed", Visibility::Private);
    w.github.is(managed, managed, Visibility::Private);
    w.github
        .is("org/left", "elsewhere/left", Visibility::Public);
    w.github
        .is("elsewhere/open", "elsewhere/open", Visibility::Public);
    for repo in ["org/open", "org/closed", managed, "elsewhere/open"] {
        w.push(repo, "one");
    }
    w.checkout("org/open").await.unwrap();
    let refused = w.checkout("org/closed").await.unwrap_err();
    assert!(!refused.message.contains("closed"));
    for repo in [
        managed,
        "org/missing",
        "org/left",
        "elsewhere/open",
        "elsewhere/missing",
    ] {
        assert_eq!(w.checkout(repo).await.unwrap_err(), refused, "{repo}");
    }
    for repo in ["org/closed", managed] {
        assert!(!w.extra().join(repo).exists(), "{repo}");
    }
    // Its own is let in whatever it is, and needs no lookup.
    w.push("org/repo", "own");
    let asked = w.github.asked.lock().unwrap().len();
    w.checkout("org/repo").await.unwrap();
    assert_eq!(w.github.asked.lock().unwrap().len(), asked);

    // One the answer leaves out is as good as public, and so is one that
    // can't be asked about, however the repository is named.
    w.github
        .repos
        .lock()
        .unwrap()
        .remove(&RepoName::new("org", "repo"));
    assert_eq!(w.checkout("org/closed").await.unwrap_err(), refused);
    w.github.down.store(true, Ordering::SeqCst);
    let unknown = w.checkout("org/closed").await.unwrap_err();
    assert_eq!(unknown.code, "github_unavailable");
    for repo in ["org/open", managed, "elsewhere/open"] {
        assert_eq!(w.checkout(repo).await.unwrap_err(), unknown, "{repo}");
    }

    // Once its profile lifts the rule, only reach counts.
    w.github.down.store(false, Ordering::SeqCst);
    w.grant_reaching(managed, true).await;
    w.checkout("org/closed").await.unwrap();
    w.checkout(managed).await.unwrap();
    assert_eq!(w.code("elsewhere/open").await, "not_in_reach");
}

#[tokio::test]
async fn an_agent_is_told_how_long_github_wants_it_to_wait() {
    let w = World::new(Visibility::Private).await;
    w.github.is("org/rings", "org/rings", Visibility::Private);
    w.github.limited.store(true, Ordering::SeqCst);
    let refused = w.checkout("org/rings").await.unwrap_err();
    assert_eq!(refused.code, "rate_limited");
    assert!(refused.message.contains("90 seconds"), "{refused:?}");
    // Its own repository needs no lookup, and its PRs do.
    let refused = w.pull("org/repo", 9).await.unwrap_err();
    assert_eq!(refused.code, "rate_limited");
}

#[tokio::test]
async fn a_private_prs_reach_is_its_profiles() {
    let w = World::new(Visibility::Private).await;
    w.github.is("org/closed", "org/closed", Visibility::Private);
    w.github.is("org/old", "org/closed", Visibility::Private);
    w.github
        .is("org/left", "elsewhere/left", Visibility::Private);
    w.push("org/closed", "one");
    // One that was renamed is had under the name it has now.
    let given = w.checkout("org/old").await.unwrap();
    assert_eq!(given["repo"], "org/closed");
    assert_eq!(w.code("org/left").await, "not_in_reach");
    assert_eq!(w.code("elsewhere/open").await, "not_in_reach");
    assert_eq!(w.code("org/missing").await, "not_found");
    // In reach, but its files can't be had. Why isn't said.
    w.github.is("org/empty", "org/empty", Visibility::Private);
    let failed = w.checkout("org/empty").await.unwrap_err();
    assert_eq!(failed.code, "fetch_failed");
    let root = w.dir.path().to_str().unwrap();
    assert!(!failed.message.contains(root), "{failed:?}");

    let asked = w.github.asked.lock().unwrap().len();
    let arguments = [
        json!({ "repo": "../../etc" }),
        json!({ "repo": "org/.." }),
        json!({ "repo": "org/a b" }),
        json!({ "repo": "org/x\" }) { evil" }),
        json!({ "repo": "org/closed", "run": 9 }),
        json!({ "repo": 7 }),
        json!({ "repo": "org/closed", "pr": 0 }),
        json!({ "repo": "org/closed", "pr": -1 }),
        json!({ "repo": "org/closed", "pr": "refs/heads/x" }),
        json!({ "repo": "org/closed", "pr": u32::MAX }),
        json!({ "repo": "org/closed", "commit": "abc" }),
        json!({}),
        Value::Null,
    ];
    for arguments in arguments {
        let refused = w.call(arguments.clone()).await.unwrap_err();
        assert_eq!(refused.code, "invalid_arguments", "{arguments}");
    }
    assert_eq!(w.github.asked.lock().unwrap().len(), asked);
}

#[tokio::test]
async fn a_run_has_only_so_many_checkouts_and_calls() {
    let w = World::new(Visibility::Private).await;
    w.github.is("org/rings", "org/rings", Visibility::Private);
    let mut had = json!(null);
    let refused = loop {
        w.push("org/rings", &format!("after {}", had["commit"]));
        match w.checkout("org/rings").await {
            Ok(next) => had = next,
            Err(refused) => break refused,
        }
    };
    assert_eq!(refused.code, "limit_reached");
    assert!(Path::new(had["path"].as_str().unwrap()).exists());
    // Others are still answered, until it has made too many calls.
    assert_eq!(w.code("elsewhere/x").await, "not_in_reach");
    while w.code("elsewhere/x").await == "not_in_reach" {}
    let asked = w.github.asked.lock().unwrap().len();
    assert_eq!(w.code("elsewhere/x").await, "limit_reached");
    assert_eq!(w.github.asked.lock().unwrap().len(), asked);
}

/// A git server that takes connections and never says anything, as
/// `github.git_url`.
fn silent() -> (std::net::TcpListener, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("git://{}", listener.local_addr().unwrap());
    (listener, url)
}

async fn hanging(w: &World) -> std::net::TcpListener {
    let (listener, git_url) = silent();
    w.github.is("org/rings", "org/rings", Visibility::Private);
    let terms = Terms {
        key: queued(0).request.key,
        reach: reach(),
        private_from_public: false,
        trusted_bases: vec![],
        references: vec![],
        dependency_source: DependencySource::Public,
        git_url,
        head_sha: "h1".into(),
        base_sha: "b1".into(),
        timeout: Duration::from_mins(10),
    };
    w.access.grant(w.run, terms, &[]).await.unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

/// Waits for git to connect to `listener`; the connection.
async fn connected(listener: &std::net::TcpListener) -> std::net::TcpStream {
    let connected = async {
        loop {
            match listener.accept() {
                Ok((stream, _)) => return stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), connected)
        .await
        .expect("git never connected")
}

/// Waits for git, at the other end of `stream`, to be gone.
async fn hung_up(stream: std::net::TcpStream) {
    stream.set_nonblocking(true).unwrap();
    let mut stream = tokio::net::TcpStream::from_std(stream).unwrap();
    let mut sink = tokio::io::sink();
    let gone = tokio::io::copy(&mut stream, &mut sink);
    tokio::time::timeout(Duration::from_secs(20), gone)
        .await
        .expect("git went on")
        .ok();
}

/// A git server for `w`'s repositories that hands its `held`th connection
/// over rather than answer it, and how many it's had.
fn slow(w: &World, held: usize) -> (String, mpsc::Receiver<TcpStream>, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("git://{}", listener.local_addr().unwrap());
    let (hand_over, handed) = mpsc::channel();
    let root = w.dir.path().join("github");
    let had = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&had);
    std::thread::spawn(move || {
        for (i, stream) in listener.incoming().enumerate() {
            let stream = stream.unwrap();
            count.fetch_add(1, Ordering::SeqCst);
            if i == held {
                hand_over.send(stream).unwrap();
            } else {
                answer(&root, stream);
            }
        }
    });
    (url, handed, had)
}

/// Has git serve what's under `root` to `stream`.
fn answer(root: &Path, stream: TcpStream) {
    let out = stream.try_clone().unwrap();
    let mut daemon = Command::new("git");
    daemon
        .args(["daemon", "--inetd", "--export-all"])
        .arg(format!("--base-path={}", root.display()))
        .stdin(OwnedFd::from(stream))
        .stdout(OwnedFd::from(out));
    std::thread::spawn(move || daemon.status());
}

async fn grant_slow(w: &World, git_url: String, timeout: Duration) {
    w.github.is("org/rings", "org/rings", Visibility::Private);
    let terms = Terms {
        key: queued(0).request.key,
        reach: reach(),
        private_from_public: false,
        trusted_bases: vec![],
        references: vec![],
        dependency_source: DependencySource::Public,
        git_url,
        head_sha: "h1".into(),
        base_sha: "b1".into(),
        timeout,
    };
    w.access.grant(w.run, terms, &[]).await.unwrap();
}

/// The first asks where the branch is, the second fetches it.
#[tokio::test]
async fn a_fetch_that_outlasts_its_call_is_there_for_the_next() {
    let w = World::new(Visibility::Private).await;
    let commit = w.push("org/rings", "one");
    let (url, held, connections) = slow(&w, 1);
    grant_slow(&w, url, Duration::from_secs(4)).await;
    assert_eq!(w.code("org/rings").await, "still_fetching");
    let asked = || w.store.lock().unwrap().run_checkouts(w.run).unwrap();
    assert_eq!(
        asked()[0].reference.error.as_deref(),
        Some("still_fetching")
    );
    // The agent can read none of it yet, so its session wasn't given it.
    assert_eq!(asked()[0].reference.at, None);
    assert!(!w.extra().join("org").exists());

    let fetch = held.recv().unwrap();
    answer(&w.dir.path().join("github"), fetch);
    let given = w.checkout("org/rings").await.unwrap();
    // It asked where the branch is again, and fetched nothing again.
    assert_eq!(connections.load(Ordering::SeqCst), 3);
    assert_eq!(
        (&given["commit"], lib(&given)),
        (&json!(commit), "one".into())
    );
}

/// A run went on without a reference repository that was still being fetched.
/// Its agent asks for it, and waits for that fetch rather than begin another.
#[tokio::test]
async fn what_a_run_stopped_waiting_for_is_there_for_its_agent_to_ask_for() {
    let w = World::new(Visibility::Private).await;
    let commit = w.push("org/rings", "one");
    let (url, held, connections) = slow(&w, 1);
    let clock = Arc::new(SystemClock);
    let references = References::new(&w.data, Arc::clone(&w.store), clock);
    let references = Arc::new(references.waiting(Duration::from_secs(4)));
    let downloads = Downloads::in_data_dir(&w.data);
    downloads.begin_run(w.run);
    let rings = [RepoName::new("org", "rings")];
    let without = references.latest(w.run, &url, &rings, true).await;
    assert!(without[0].dir.is_none() && without[0].reference.error.is_some());
    let fetch = held.recv_timeout(Duration::from_secs(20)).unwrap();

    w.github.is("org/rings", "org/rings", Visibility::Private);
    let terms = Terms {
        key: queued(0).request.key,
        reach: reach(),
        private_from_public: false,
        trusted_bases: vec![],
        references: vec![],
        dependency_source: DependencySource::Public,
        git_url: url,
        head_sha: "h1".into(),
        base_sha: "b1".into(),
        timeout: Duration::from_mins(1),
    };
    let tools = w.access.grant(w.run, terms, &without).await.unwrap();
    assert_eq!(tools.waits.total(), Duration::ZERO);
    let let_go = async {
        // The agent's look, which comes before its fetch would.
        while connections.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        answer(&w.dir.path().join("github"), fetch);
    };
    let (given, ()) = tokio::join!(w.checkout("org/rings"), let_go);
    let given = given.unwrap();
    assert_eq!(connections.load(Ordering::SeqCst), 3);
    assert_eq!(
        (&given["commit"], lib(&given)),
        (&json!(commit), "one".into())
    );
    // It would have waited for that before its agent's time began.
    let waited = tools.waits.total();
    assert!(waited >= Duration::from_millis(300), "{waited:?}");
    // What it asks for by itself is on its own time.
    w.checkout("org/rings").await.unwrap();
    assert_eq!(tools.waits.total(), waited);
    // Its log keeps both: that it began without it, and that it came.
    let lines = downloads.lines(w.run).unwrap().lines;
    let got = |asked| &lines.iter().find(|line| line.asked == asked).unwrap().got;
    assert!(matches!(got(false), Got::Without { older: false, .. }));
    assert_eq!(got(true), &Got::Yes);
}

/// `repo`, as a run has it that went on without its latest.
fn without(repo: &str, old: Option<&str>) -> ReferenceDir {
    ReferenceDir {
        reference: Reference {
            repo: RepoName::parse(repo).unwrap(),
            at: old.map(|commit| BranchCommit {
                branch: "main".into(),
                commit: commit.into(),
                looked_at: "2026-01-01T00:00:00Z".into(),
            }),
            error: Some("it was late".into()),
        },
        dir: old.map(|_| SnapshotDir::Unheld("/snapshot".into())),
    }
}

/// What it may read was settled before it started, and it would have had these
/// by then if it had waited. So that stands for as long as GitHub doesn't say.
#[tokio::test]
async fn what_a_run_started_without_is_given_though_github_doesnt_answer() {
    let w = World::new(Visibility::Public).await;
    for repo in ["org/rings", "org/zone", "org/other"] {
        w.github.is(repo, repo, Visibility::Public);
        w.push(repo, "one");
    }
    w.grant(
        false,
        &[without("org/rings", None), without("org/zone", Some("c0"))],
    )
    .await;
    *w.github.held_back.lock().unwrap() = Some(Duration::from_secs(40));
    for repo in ["org/rings", "org/zone"] {
        assert_eq!(lib(&w.checkout(repo).await.unwrap()), "one", "{repo}");
    }
    assert!(w.github.asked.lock().unwrap().is_empty());
    // It has those now, so for anything newer it's as for any other.
    for repo in ["org/rings", "org/zone", "org/other"] {
        assert_eq!(w.code(repo).await, "rate_limited", "{repo}");
    }

    // Only the default branch was settled.
    w.grant(false, &[without("org/rings", None)]).await;
    let refused = w.pull("org/rings", 3).await.unwrap_err();
    assert_eq!(refused.code, "rate_limited");
}

/// What GitHub says now goes before what was settled as the run started.
#[tokio::test]
async fn what_a_run_started_without_is_refused_once_it_may_not_have_it() {
    let w = World::new(Visibility::Public).await;
    w.push("org/rings", "one");
    let limit = |by: Option<u64>| {
        *w.github.held_back.lock().unwrap() = by.map(Duration::from_secs);
    };
    for (own, named, now, code) in [
        (
            Visibility::Public,
            "org/rings",
            Visibility::Private,
            "not_available",
        ),
        (
            Visibility::Private,
            "chaos/rings",
            Visibility::Public,
            "not_in_reach",
        ),
    ] {
        w.github.is("org/repo", "org/repo", own);
        w.github.is("org/rings", named, now);
        w.grant(false, &[without("org/rings", None)]).await;
        assert_eq!(w.code("org/rings").await, code);
        // That isn't forgotten when it next doesn't answer.
        limit(Some(40));
        assert_eq!(w.code("org/rings").await, "rate_limited");
        limit(None);
    }

    // By another name it's still the one it started without, until it has it.
    w.push("org/zone", "one");
    w.github.is("org/rings", "org/zone", Visibility::Private);
    w.github.is("org/zone", "org/zone", Visibility::Private);
    w.grant(false, &[without("org/rings", None)]).await;
    assert_eq!(w.checkout("org/rings").await.unwrap()["repo"], "org/zone");
    limit(Some(40));
    for name in ["org/rings", "org/zone"] {
        assert_eq!(w.code(name).await, "rate_limited", "{name}");
    }
}

#[tokio::test]
async fn what_a_run_started_without_isnt_among_its_checkouts() {
    let mut w = World::new(Visibility::Private).await;
    let most = super::access::MAX_CHECKOUTS;
    let named = |zone: &str, n| format!("org/{zone}-{n}");
    let late: Vec<_> = (0..=most).map(|n| named("late", n)).collect();
    let more: Vec<_> = (0..=most).map(|n| named("more", n)).collect();
    for repo in late.iter().chain(&more) {
        w.github.is(repo, repo, Visibility::Private);
        w.push(repo, "one");
    }
    let references: Vec<_> = late.iter().map(|repo| without(repo, None)).collect();
    w.grant(false, &references).await;
    for repo in late.iter().chain(&more[..most]) {
        w.checkout(repo).await.unwrap();
    }
    assert_eq!(w.code(&more[most]).await, "limit_reached");

    // The next has them all back, whether or not it started without them too.
    let had = w.go_on().await;
    let current: Vec<_> = late
        .iter()
        .map(|repo| {
            let mut had = without(repo, Some("c0"));
            had.reference.error = None;
            had
        })
        .collect();
    for references in [&references, &current] {
        w.grant(false, references).await;
        let given = w.access.give_back(w.run, &had, true).await.unwrap();
        assert_eq!(given.len(), late.len() + most);
        assert!(given.iter().all(|given| given.now.is_ok()));
    }

    // It's told of what it doesn't get back for having asked for more since.
    w.checkout(&more[most]).await.unwrap();
    let had = w.go_on().await;
    w.grant(false, &current).await;
    let given = w.access.give_back(w.run, &had, true).await.unwrap();
    let told = sanic_runner::prompt::given_back(&given);
    let left = told.lines().find(|line| line.contains("aren't given back"));
    let left = left.unwrap_or_else(|| panic!("{told}"));
    let (_, named) = left.trim_end_matches('.').rsplit_once(' ').unwrap();
    assert!(more.iter().any(|repo| repo == named), "{left}");
}

#[tokio::test]
async fn a_call_out_of_time_gives_what_the_run_has() {
    let w = World::new(Visibility::Private).await;
    w.push("org/rings", "one");
    let (url, _held, _) = slow(&w, 3);
    grant_slow(&w, url, Duration::from_secs(4)).await;
    let one = w.checkout("org/rings").await.unwrap();
    w.push("org/rings", "two");
    let stale = w.checkout("org/rings").await.unwrap();
    assert_eq!(stale["path"], one["path"]);
    assert!(stale["stale"].is_string());
    let asked = w.store.lock().unwrap().run_checkouts(w.run).unwrap();
    assert_eq!(asked[1].reference.error.as_deref(), Some("stale"));
}

/// Nothing waits for a fetch then, so nothing else would end it.
#[test]
fn stopping_serve_stops_the_fetches_no_call_waits_for() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (w, held) = runtime.block_on(async {
        let w = World::new(Visibility::Private).await;
        w.push("org/rings", "one");
        let (url, held, _) = slow(&w, 1);
        grant_slow(&w, url, Duration::from_secs(2)).await;
        assert_eq!(w.code("org/rings").await, "still_fetching");
        (w, held)
    });
    let mut fetch = held.recv().unwrap();
    fetch
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    drop(runtime);
    let hung_up = io::copy(&mut fetch, &mut io::sink());
    assert!(!matches!(&hung_up, Err(err) if err.kind() == io::ErrorKind::WouldBlock));
    drop(w);
}

#[tokio::test]
async fn the_end_of_a_run_stops_its_calls() {
    let w = World::new(Visibility::Private).await;
    let listener = hanging(&w).await;
    let call = w.checkout("org/rings");
    let end = async {
        let git = connected(&listener).await;
        w.access.end(w.run).await;
        hung_up(git).await;
    };
    let (refused, ()) = tokio::join!(call, end);
    assert_eq!(refused.unwrap_err().code, "run_over");
    assert!(!w.extra().exists());
}

/// Claude Code may kill a bridge in the middle of a call.
#[tokio::test]
async fn a_bridge_that_goes_away_stops_its_call() {
    let w = World::new(Visibility::Private).await;
    let listener = hanging(&w).await;
    let git = tokio::select! {
        answer = w.checkout("org/rings") => panic!("answered {answer:?}"),
        git = connected(&listener) => git,
    };
    hung_up(git).await;
}

#[tokio::test]
async fn what_isnt_a_request_is_refused_and_the_next_one_answered() {
    let w = World::new(Visibility::Private).await;
    let send = async |line: Vec<u8>| -> io::Result<Option<Vec<u8>>> {
        let mut stream = w.connect().await;
        // It may have hung up by then.
        let _ = stream.write_all(&line).await;
        read_line(&mut BufReader::new(stream), MAX_LINE).await
    };
    let code = |answer: io::Result<Option<Vec<u8>>>| {
        let answer: Value = serde_json::from_slice(&answer.unwrap().unwrap()).unwrap();
        answer["refused"]["code"].clone()
    };
    for line in ["{", "[]", "7", "{\"protocol\":2}", "\u{0}"] {
        let answer = send(format!("{line}\n").into_bytes()).await;
        let expected = if line.contains("protocol") {
            "invalid_request"
        } else {
            // Nothing says which version it speaks, or it isn't JSON.
            match line {
                "[]" | "7" => "serve_unavailable",
                _ => "invalid_request",
            }
        };
        assert_eq!(code(answer), expected, "{line}");
    }
    let other = json!({ "protocol": 99, "whatever": true });
    let answer = send(format!("{other}\n").into_bytes()).await;
    assert_eq!(code(answer), "serve_unavailable");
    // Too long, or cut off: it hangs up.
    for line in [vec![b'x'; MAX_LINE * 2], b"{\"protocol\":".to_vec()] {
        let mut stream = w.connect().await;
        let _ = stream.write_all(&line).await;
        let _ = stream.shutdown().await;
        let answer = read_line(&mut BufReader::new(stream), MAX_LINE).await;
        assert!(!matches!(answer, Ok(Some(_))), "{answer:?}");
    }
    let tool = ask(&w.data, w.caller(), "rm".into(), json!({})).await;
    assert!(matches!(tool, Answer::Refused(refusal) if refusal.code == "invalid_request"));
    let run = ask(
        &w.data,
        Caller::Run(w.run + 1),
        CHECKOUT_REPO.into(),
        json!({}),
    )
    .await;
    assert!(matches!(run, Answer::Refused(refusal) if refusal.code == "run_over"));
    assert_eq!(w.code("elsewhere/x").await, "not_in_reach");
}

#[tokio::test]
async fn a_call_without_a_serve_says_so_and_works_once_theres_one() {
    let w = World::new(Visibility::Private).await;
    w.serving.abort();
    while socket_dir(&w.data).join(SOCKET).exists() {
        tokio::task::yield_now().await;
    }
    assert_eq!(w.code("elsewhere/x").await, "serve_unavailable");
    // The lock beside it goes after the socket does.
    let endpoint = loop {
        if let Some(endpoint) = Endpoint::open(&w.data).unwrap() {
            break endpoint;
        }
        tokio::task::yield_now().await;
    };
    let serving = tokio::spawn(endpoint.serve(Arc::clone(&w.access)));
    assert_eq!(w.code("elsewhere/x").await, "not_in_reach");
    serving.abort();
}

/// A socket address has room for only so long a path.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_long_data_dir_works_too() {
    let deep = "chaos-emeralds/".repeat(12);
    let w = World::at(&deep, Visibility::Private).await;
    let path = socket_dir(&w.data).join(SOCKET);
    assert!(path.as_os_str().len() > 108);
    assert!(path.exists());
    assert_ne!(SocketPath::new(&socket_dir(&w.data)).unwrap().path, path);
    assert_eq!(w.code("elsewhere/x").await, "not_in_reach");
}

/// `serve` was killed, so the runs' directories are still there.
#[tokio::test]
async fn what_a_killed_serve_left_is_removed() {
    let w = World::new(Visibility::Private).await;
    w.github.is("org/rings", "org/rings", Visibility::Private);
    w.push("org/rings", "one");
    w.checkout("org/rings").await.unwrap();
    w.access.sweep().await;
    assert!(!w.extra().exists());
    let mirror = w.data.join("mirrors/org/rings.git");
    assert!(!git(&mirror, &["worktree", "list"]).contains("extra"));
}

/// Its log shows what it asked for, but not what a chat with it does.
#[tokio::test]
async fn what_an_agent_waits_for_shows_in_its_runs_log() {
    let w = World::new(Visibility::Private).await;
    let downloads = Downloads::in_data_dir(&w.data);
    downloads.begin_run(w.run);
    w.github.is("org/rings", "org/rings", Visibility::Private);
    w.push("org/rings", "one");
    w.checkout("org/rings").await.unwrap();
    let line = || downloads.lines(w.run).unwrap().lines.pop().unwrap();
    let had = line();
    assert!(had.asked && had.got == Got::Yes);
    assert_eq!(had.fetch.as_ref().unwrap().ended, Some(Ok(())));
    // Nothing more to download, it stays as it was.
    w.checkout("org/rings").await.unwrap();
    assert_eq!(line(), had);

    std::fs::rename(w.dir.path().join("github"), w.dir.path().join("gone")).unwrap();
    w.checkout("org/rings").await.unwrap();
    assert!(matches!(line().got, Got::Without { older: true, .. }));
    assert_eq!(downloads.lines(w.run).unwrap().lines.len(), 1);
}
