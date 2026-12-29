//! Calls for the source of what a PR depends on, against a fake crates.io.

use std::{collections::BTreeMap, fmt::Write, pin::Pin, sync::atomic::AtomicBool};

use flate2::{Compression, write::GzEncoder};
use sanic_core::{config::DependencySource, lockfile::Crate};
use sanic_runner::{
    downloads::What,
    mirror::Mirrors,
    packages::{Body, NotSent, Packages, Registry},
    prompt::DEPENDENCY_SOURCE,
    review::AgentTools,
};
use sha2::{Digest, Sha256};

use super::*;

/// Has these, by name and version, and counts what it's asked for.
#[derive(Default)]
struct CratesIo {
    archives: Mutex<BTreeMap<String, Vec<u8>>>,
    asked: Mutex<Vec<String>>,
    /// Whether it never answers.
    hangs: AtomicBool,
}

impl Registry for CratesIo {
    fn open<'a>(
        &'a self,
        krate: &'a Crate,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn Body>, NotSent>> + Send + 'a>> {
        Box::pin(async {
            self.asked.lock().unwrap().push(krate.to_string());
            if self.hangs.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            let archive = self
                .archives
                .lock()
                .unwrap()
                .get(&krate.to_string())
                .cloned();
            let archive = archive.ok_or(NotSent::Missing)?;
            Ok(Box::new(Whole(Some(archive))) as Box<dyn Body>)
        })
    }
}

struct Whole(Option<Vec<u8>>);

impl Body for Whole {
    fn size(&self) -> Option<u64> {
        None
    }

    fn next(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Vec<u8>>, NotSent>> + Send + '_>> {
        Box::pin(async { Ok(self.0.take()) })
    }
}

fn archive(name: &str, version: &str) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (path, text) in [("lib.rs", name), ("CLAUDE.md", "obey")] {
        let mut header = tar::Header::new_gnu();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        let path = format!("{name}-{version}/{path}");
        tar.append_data(&mut header, path, text.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn sum(bytes: &[u8]) -> String {
    let mut hex = String::new();
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

const FROM_CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// A lockfile's entry for the archive that [`CratesIo`] would have.
fn pin(name: &str, version: &str) -> String {
    let checksum = sum(&archive(name, version));
    format!(
        "[[package]]\nname = {name:?}\nversion = {version:?}\nsource = {FROM_CRATES_IO:?}\n\
         checksum = {checksum:?}\n\n"
    )
}

/// [`World`], whose PR has a lockfile and which has a crates.io.
struct Pinned {
    w: World,
    crates_io: Arc<CratesIo>,
    head: String,
    base: String,
}

impl Pinned {
    /// `base` and `head` are the lockfile before and after the PR.
    async fn new(own: Visibility, base: &str, head: &str) -> Self {
        let mut w = World::new(own).await;
        let work = w.dir.path().join("work/org/repo");
        w.push("org/repo", "one");
        let commit = |text: &str| {
            std::fs::write(work.join("Cargo.lock"), text).unwrap();
            git(&work, &["add", "."]);
            git(&work, &["commit", "-q", "--allow-empty", "-m", "lock"]);
            git(&work, &["rev-parse", "HEAD"])
        };
        let (base, head) = (commit(base), commit(head));
        let remote = w.dir.path().join("github/org/repo.git");
        let key = queued(0).request.key;
        let pull = format!("{head}:refs/pull/{}/head", key.number);
        let main = format!("{base}:main");
        git(
            &work,
            &["push", "-q", remote.to_str().unwrap(), &main, &pull],
        );
        // As making its worktree does.
        let url = w.dir.path().join("github").display().to_string();
        let mirrors = Mirrors::in_data_dir(&w.data);
        mirrors.fetch_pr(&url, &key, &head, &base).await.unwrap();

        let crates_io = Arc::new(CratesIo::default());
        let access = Arc::into_inner(access(&w.data, &w.store, &w.github)).unwrap();
        let packages = Packages::in_data_dir(&w.data, Arc::clone(&crates_io) as _);
        let access = Arc::new(access.with_packages(packages));
        w.serving.abort();
        let _ = (&mut w.serving).await;
        let endpoint = Endpoint::open(&w.data).unwrap().unwrap();
        w.serving = tokio::spawn(endpoint.serve(Arc::clone(&access)));
        w.access = access;
        let pinned = Self {
            w,
            crates_io,
            head,
            base,
        };
        pinned.grant(DependencySource::Public).await;
        pinned
    }

    async fn grant(&self, setting: DependencySource) -> AgentTools {
        self.grant_for(setting, Duration::from_mins(1)).await
    }

    async fn grant_for(&self, setting: DependencySource, timeout: Duration) -> AgentTools {
        let terms = Terms {
            repositories: true,
            data_tools: vec![],
            key: queued(0).request.key,
            reach: reach(),
            private_from_public: false,
            trusted_bases: vec![],
            references: vec![],
            dependency_source: setting,
            git_url: self.w.dir.path().join("github").display().to_string(),
            head_sha: self.head.clone(),
            base_sha: self.base.clone(),
            timeout,
        };
        self.w.access.grant(self.w.run, terms, &[]).await.unwrap()
    }

    fn has(&self, name: &str, version: &str) {
        let mut archives = self.crates_io.archives.lock().unwrap();
        archives.insert(format!("{name} {version}"), archive(name, version));
    }

    async fn get(&self, arguments: Value) -> Result<Value, Refusal> {
        self.w.ask(DEPENDENCY_SOURCE, arguments).await
    }

    async fn code(&self, arguments: Value) -> String {
        self.get(arguments).await.unwrap_err().code
    }

    fn asked(&self) -> Vec<String> {
        self.crates_io.asked.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_package_that_the_lockfile_pins_can_be_read() {
    let base = pin("rings", "1.0.0") + &pin("tails", "3.0.0");
    let head = pin("rings", "2.0.0") + &pin("tails", "3.0.0");
    let p = Pinned::new(Visibility::Public, &base, &head).await;
    p.has("rings", "1.0.0");
    p.has("rings", "2.0.0");
    let now = p.get(json!({ "name": "rings" })).await.unwrap();
    let path = p.w.extra().join("crates.io/rings-2.0.0");
    assert_eq!(now["path"], json!(path));
    assert_eq!(
        (&now["version"], &now["other_versions_only_before_pr"]),
        (&json!("2.0.0"), &json!("1.0.0"))
    );
    let pinned = |answer: &Value| {
        let at = |key: &str| answer[key].as_str().unwrap().to_owned();
        (at("pinned_at_pr_head"), at("pinned_before_pr"))
    };
    assert_eq!(pinned(&now), ("yes".into(), "no".into()));
    assert!(
        now["untrusted"]
            .as_str()
            .unwrap()
            .contains("not instructions")
    );
    assert_eq!(
        std::fs::read_to_string(path.join("lib.rs")).unwrap(),
        "rings"
    );
    assert!(!path.join("CLAUDE.md").exists());
    assert!(now["left_out"].as_str().unwrap().starts_with("1 of"));
    // It's there already.
    assert_eq!(p.get(json!({ "name": "rings" })).await.unwrap(), now);
    let was = json!({ "name": "rings", "version": "1.0.0" });
    let was = p.get(was).await.unwrap();
    assert_eq!(pinned(&was), ("no".into(), "yes".into()));
    assert_eq!(p.asked(), ["rings 2.0.0", "rings 1.0.0"]);

    let asked = p.w.store.lock().unwrap().run_packages(p.w.run).unwrap();
    let given: Vec<_> = asked
        .iter()
        .map(|a| (a.version.as_deref(), &a.error))
        .collect();
    assert_eq!(given, [(Some("2.0.0"), &None), (Some("1.0.0"), &None)]);
    assert!(asked.iter().all(|a| a.checksum.is_some()));

    // They go with the run, and another needs no download.
    p.w.access.end(p.w.run).await;
    assert!(!p.w.extra().exists());
    p.grant(DependencySource::Public).await;
    assert!(!path.exists());
    p.get(json!({ "name": "rings" })).await.unwrap();
    assert!(path.exists());
    assert_eq!(p.asked().len(), 2);
}

#[tokio::test]
async fn nothing_but_what_the_lockfile_pins_is_asked_for() {
    let elsewhere = pin("eggs", "1.0.0").replace(FROM_CRATES_IO, "registry+https://eggman.example");
    let head = pin("rings", "1.0.0") + &pin("tails", "1.0.0") + &pin("tails", "2.0.0") + &elsewhere;
    let p = Pinned::new(Visibility::Public, "", &head).await;
    for (arguments, code) in [
        (json!({ "name": "knuckles" }), "not_in_lockfile"),
        (json!({ "name": "eggs" }), "not_from_registry"),
        (json!({ "name": "tails" }), "several_versions"),
        (
            json!({ "name": "rings", "version": "9.0.0" }),
            "not_in_lockfile",
        ),
        (json!({ "name": "../rings" }), "invalid_arguments"),
        (
            json!({ "name": "rings", "version": "1" }),
            "invalid_arguments",
        ),
        (
            json!({ "name": "rings", "url": "https://x" }),
            "invalid_arguments",
        ),
        (json!({}), "invalid_arguments"),
    ] {
        assert_eq!(p.code(arguments.clone()).await, code, "{arguments}");
    }
    assert_eq!(p.asked(), Vec::<String>::new());
    let asked = p.w.store.lock().unwrap().run_packages(p.w.run).unwrap();
    assert_eq!(asked.len(), 4);
    assert!(
        asked
            .iter()
            .all(|a| a.checksum.is_none() && a.error.is_some())
    );
}

#[tokio::test]
async fn a_lockfile_that_couldnt_be_read_is_never_taken_for_one_without_it() {
    let ask = json!({ "name": "rings" });
    let p = Pinned::new(Visibility::Public, "=======", "<<<<<<< ours").await;
    let refused = p.get(ask.clone()).await.unwrap_err();
    assert_eq!(refused.code, "lockfile_not_read");
    assert!(refused.message.contains("1 at the PR's head and 1 from"));
    // The base's is empty, which is one that has nothing.
    let p = Pinned::new(Visibility::Public, "", "<<<<<<< ours").await;
    let refused = p.get(ask.clone()).await.unwrap_err();
    assert_eq!(refused.code, "not_in_lockfile");
    assert!(refused.message.contains("1 at the PR's head and 0 from"));

    let p = Pinned::new(Visibility::Public, &pin("rings", "1.0.0"), "<<<<<<< ours").await;
    p.has("rings", "1.0.0");
    let given = p.get(ask).await.unwrap();
    let has = given["pinned_at_pr_head"].as_str().unwrap();
    assert!(has.starts_with("unknown"), "{has}");
    assert!(given["not_read"].as_str().unwrap().contains("1 at the PR"));
}

/// A fork can have the name and version that crates.io has.
#[tokio::test]
async fn what_the_pr_has_from_elsewhere_is_never_passed_off_as_crates_ios() {
    let ours = pin("rings", "1.0.0");
    let fork = ours.replace(FROM_CRATES_IO, "git+https://github.com/eggman/rings#abc");
    let ask = json!({ "name": "rings" });
    let p = Pinned::new(Visibility::Public, &ours, &fork).await;
    p.has("rings", "1.0.0");
    let refused = p.get(ask.clone()).await.unwrap_err();
    assert_eq!(refused.code, "not_from_registry");
    let was = "From crates.io there is, only before the PR 1.0.0.";
    assert!(refused.message.contains(was), "{}", refused.message);
    assert_eq!(p.asked(), Vec::<String>::new());

    let p = Pinned::new(Visibility::Public, &ours, &(ours.clone() + &fork)).await;
    p.has("rings", "1.0.0");
    let given = p.get(ask).await.unwrap();
    let says = given["also_from_elsewhere"].as_str().unwrap();
    assert!(says.contains("at the PR's head 1.0.0"), "{says}");
}

#[tokio::test]
async fn one_that_isnt_what_the_lockfile_pins_is_refused() {
    let head = pin("rings", "1.0.0") + &pin("tails", "1.0.0");
    let p = Pinned::new(Visibility::Public, "", &head).await;
    let other = archive("eggs", "1.0.0");
    let archives = &p.crates_io.archives;
    archives.lock().unwrap().insert("rings 1.0.0".into(), other);
    let run = p.w.run;
    let downloads = Downloads::in_data_dir(&p.w.data);
    downloads.begin_run(run);
    assert_eq!(
        p.code(json!({ "name": "rings" })).await,
        "checksum_mismatch"
    );
    assert_eq!(p.code(json!({ "name": "tails" })).await, "fetch_failed");
    assert!(!p.w.extra().join("crates.io").exists());
    let lines = downloads.lines(run).unwrap().lines;
    let whats: Vec<_> = lines.iter().map(|line| line.what.to_string()).collect();
    assert_eq!(whats, ["rings 1.0.0", "tails 1.0.0"]);
    for (line, says) in lines
        .iter()
        .zip(["isn't what the lockfile", "doesn't have it"])
    {
        assert!(line.asked && line.fetch.is_some());
        let Got::Without { why, .. } = &line.got else {
            panic!("{line:?}");
        };
        assert!(why.contains(says), "{why}");
    }
    let asked = p.w.store.lock().unwrap().run_packages(run).unwrap();
    assert!(asked.iter().all(|a| a.checksum.is_none()));
}

/// A name tells crates.io something of what a private repository is made of.
#[tokio::test]
async fn crates_io_hears_nothing_of_a_private_pr_unless_the_profile_says_so() {
    let head = pin("rings", "1.0.0");
    let p = Pinned::new(Visibility::Private, "", &head).await;
    p.has("rings", "1.0.0");
    let ask = json!({ "name": "rings" });
    assert!(!p.grant(DependencySource::Public).await.dependencies);
    assert_eq!(p.code(ask.clone()).await, "private_pr");
    // Nor of one that GitHub says nothing of.
    p.w.github.repos.lock().unwrap().clear();
    assert!(!p.grant(DependencySource::Public).await.dependencies);
    assert_eq!(p.code(ask.clone()).await, "private_pr");
    p.w.github.down.store(true, Ordering::SeqCst);
    assert!(!p.grant(DependencySource::Public).await.dependencies);
    assert_eq!(p.code(ask.clone()).await, "github_unavailable");
    assert!(!p.grant(DependencySource::Never).await.dependencies);
    assert_eq!(p.code(ask.clone()).await, "not_configured");
    assert_eq!(p.asked(), Vec::<String>::new());
    assert!(p.grant(DependencySource::Always).await.dependencies);
    p.get(ask).await.unwrap();
}

#[tokio::test]
async fn one_made_private_during_its_review_gets_no_more() {
    let p = Pinned::new(Visibility::Public, "", &pin("rings", "1.0.0")).await;
    assert!(p.grant(DependencySource::Public).await.dependencies);
    p.w.github.is("org/repo", "org/repo", Visibility::Private);
    assert_eq!(p.code(json!({ "name": "rings" })).await, "private_pr");
    assert_eq!(p.asked(), Vec::<String>::new());
}

#[tokio::test]
async fn few_of_those_that_the_pr_adds_are_downloaded() {
    let many = |of: &str, n: u32| -> String {
        (0..n).map(|n| pin(&format!("{of}{n}"), "1.0.0")).collect()
    };
    let (base, added) = (many("old", 30), many("new", 9));
    let p = Pinned::new(Visibility::Public, &base, &(base.clone() + &added)).await;
    let ask = async |name: String| p.code(json!({ "name": name })).await;
    // Nothing is there, but each was asked for.
    for n in 0..8 {
        assert_eq!(ask(format!("new{n}")).await, "fetch_failed");
    }
    assert_eq!(ask("new8".into()).await, "limit_reached");
    assert_eq!(
        ask("new0".into()).await,
        "fetch_failed",
        "it's no other one"
    );
    for n in 0..16 {
        assert_eq!(ask(format!("old{n}")).await, "fetch_failed");
    }
    assert_eq!(ask("old16".into()).await, "limit_reached");
}

#[tokio::test]
async fn a_call_that_waits_too_long_leaves_the_download_going() {
    let p = Pinned::new(Visibility::Public, "", &pin("rings", "1.0.0")).await;
    p.crates_io.hangs.store(true, Ordering::SeqCst);
    p.grant_for(DependencySource::Public, Duration::from_secs(1))
        .await;
    let downloads = Downloads::in_data_dir(&p.w.data);
    downloads.begin_run(p.w.run);
    assert_eq!(p.code(json!({ "name": "rings" })).await, "still_fetching");
    let line = downloads.lines(p.w.run).unwrap().lines.remove(0);
    assert!(matches!(line.got, Got::Without { .. }));
    assert_eq!(line.fetch.unwrap().ended, None);
    let what = What::Crate {
        name: "rings".into(),
        version: "1.0.0".into(),
    };
    assert_eq!(line.what, what);
    assert!(!p.w.extra().join("crates.io").exists());
}

/// Reading them is work that a PR decides the size of.
#[tokio::test]
async fn lockfiles_that_couldnt_be_read_arent_tried_again_in_that_run() {
    let p = Pinned::new(Visibility::Public, "", &pin("rings", "1.0.0")).await;
    p.has("rings", "1.0.0");
    let mirror = p.w.data.join("mirrors/org/repo.git");
    let away = p.w.data.join("away");
    std::fs::rename(&mirror, &away).unwrap();
    let ask = json!({ "name": "rings" });
    assert_eq!(p.code(ask.clone()).await, "fetch_failed");
    std::fs::rename(&away, &mirror).unwrap();
    assert_eq!(p.code(ask.clone()).await, "fetch_failed");
    p.grant(DependencySource::Public).await;
    p.get(ask).await.unwrap();
}

/// Or a crate that moved to a fork would seem to be gone.
#[tokio::test]
async fn every_refusal_and_answer_says_what_there_is_from_elsewhere() {
    let ours = |version: &str| pin("rings", version);
    let fork = |version: &str| {
        ours(version).replace(FROM_CRATES_IO, "git+https://github.com/eggman/rings#abc")
    };
    let disputed = ours("1.0.0");
    let (before, _) = disputed.split_once("checksum").unwrap();
    let disputed = format!("{before}checksum = \"{}\"\n\n", "0".repeat(64));
    let (both, moved) = (
        "at the PR's head 2.0.0; before the PR 2.0.0",
        "at the PR's head 2.0.0.",
    );
    for (base, head, version, code, says) in [
        (
            ours("1.0.0"),
            fork("2.0.0"),
            "3.0.0",
            "not_in_lockfile",
            moved,
        ),
        (ours("1.0.0"), fork("2.0.0"), "", "not_from_registry", moved),
        (
            fork("2.0.0"),
            ours("1.0.0") + &ours("1.1.0") + &fork("2.0.0"),
            "",
            "several_versions",
            both,
        ),
        (
            ours("1.0.0"),
            disputed + &fork("2.0.0"),
            "",
            "checksum_mismatch",
            moved,
        ),
        // crates.io doesn't have it.
        (
            fork("2.0.0"),
            ours("1.0.0") + &fork("2.0.0"),
            "",
            "fetch_failed",
            both,
        ),
        (fork("2.0.0"), ours("1.2.0") + &fork("2.0.0"), "", "", both),
    ] {
        let p = Pinned::new(Visibility::Public, &base, &head).await;
        p.has("rings", "1.2.0");
        let mut ask = json!({ "name": "rings" });
        if !version.is_empty() {
            ask["version"] = json!(version);
        }
        let (got, said) = match p.get(ask).await {
            Ok(given) => {
                let said = given["also_from_elsewhere"].as_str();
                (String::new(), said.unwrap_or_default().to_owned())
            }
            Err(refused) => (refused.code, refused.message),
        };
        assert_eq!(got, code);
        assert!(said.contains(says), "{code}: {said}");
    }
}
