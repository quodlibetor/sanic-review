//! Tests of giving a session back what its agent had checked out, in runs
//! that go on in it.

use sanic_core::run::Lost;
use sanic_runner::review::{BackAt, GivenBack};
use sanic_store::SessionCheckout;

use super::{
    super::access::{MAX_CHECKOUTS, back::NotBack},
    *,
};

impl World {
    /// Ends the run, and starts another that goes on in its session, which is
    /// given nothing yet. What that had.
    pub(super) async fn go_on(&mut self) -> Vec<SessionCheckout> {
        self.go_on_for(Duration::from_mins(1)).await
    }

    /// [`World::go_on`], in a run that may take `timeout`.
    async fn go_on_for(&mut self, timeout: Duration) -> Vec<SessionCheckout> {
        self.access.end(self.run).await;
        let had = {
            let mut store = self.store.lock().unwrap();
            let had = store.session_checkouts(self.run).unwrap();
            let mut request = queued(0).request;
            request.head_sha = format!("after-{}", self.run);
            self.run = store.queue_review(&request).unwrap().unwrap().id;
            store.record_given(self.run, &[], &[]).unwrap();
            had
        };
        self.grant_for(timeout, false, &[]).await;
        had
    }

    async fn latest(&self, had: &[SessionCheckout]) -> Result<Vec<GivenBack>, NotBack> {
        self.access.give_back(self.run, had, true).await
    }

    async fn recorded(&self, had: &[SessionCheckout]) -> Result<Vec<GivenBack>, NotBack> {
        self.access.give_back(self.run, had, false).await
    }

    /// What the run was given back, or why it wasn't, as its record has it.
    fn on_record(&self) -> Vec<String> {
        let asked = self.store.lock().unwrap().run_checkouts(self.run).unwrap();
        let mut said: Vec<_> = asked
            .into_iter()
            .map(|asked| {
                assert!(asked.given_back);
                let at = asked.reference.at.map(|at| at.commit);
                at.or(asked.reference.error).unwrap()
            })
            .collect();
        said.sort();
        said
    }
}

fn now(given: &GivenBack) -> &BackAt {
    given.now.as_ref().unwrap()
}

/// What the session had that the run may not.
fn lost(given: Result<Vec<GivenBack>, NotBack>) -> Vec<String> {
    match given.unwrap_err() {
        NotBack::Lost(Lost::Dirs(lost)) => lost,
        other => panic!("{other:?}"),
    }
}

fn read(path: Option<&PathBuf>) -> String {
    std::fs::read_to_string(path.unwrap()).unwrap()
}

/// `org/rings` with its default branch and PR 3 checked out, then both moved
/// on: the commits it had, then the ones there are.
async fn moved() -> (World, [String; 2], [String; 2]) {
    let w = pulls::rings().await;
    let pr = w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    let branch = w.checkout("org/rings").await.unwrap();
    w.pull("org/rings", 3).await.unwrap();
    let was = [branch["commit"].as_str().unwrap().to_owned(), pr];
    let now = [
        w.push("org/rings", "three\n"),
        w.open("org/rings", 3, "pr-3", &[("lib.rs", "four\n")]),
    ];
    (w, was, now)
}

#[tokio::test]
async fn a_push_review_gets_the_latest_of_what_its_session_had() {
    let (mut w, was, latest) = moved().await;
    let first = w.extra();
    let had = w.go_on().await;
    let given = w.latest(&had).await.unwrap();
    let [pr, branch] = &given[..] else {
        panic!("{given:?}");
    };
    assert_eq!((pr.pr, branch.pr), (Some(3), None));
    assert_eq!([&branch.commit, &pr.commit], [&was[0], &was[1]]);
    assert!(branch.path.starts_with(&first) && !branch.path.exists());
    for (given, commit, text) in [(branch, &latest[0], "three\n"), (pr, &latest[1], "four\n")] {
        let now = now(given);
        assert_eq!(now.commit, *commit);
        let path = now.path.as_ref().unwrap();
        assert!(path.starts_with(w.extra()));
        assert_eq!(read(Some(&path.join("lib.rs"))), text);
    }
    assert_eq!(now(pr).author.as_deref(), Some("tails"));
    assert!(read(now(pr).diff.as_ref()).contains("+four"));
    let mut both = latest.clone();
    both.sort();
    assert_eq!(w.on_record(), both);

    // It's there for the agent, and none of it was the agent's asking.
    let again = w.checkout("org/rings").await.unwrap();
    assert_eq!(again["path"], json!(now(branch).path));
    assert_eq!(w.on_record(), both);
    for n in 0..MAX_CHECKOUTS {
        w.push("org/rings", &format!("spin {n}"));
        w.checkout("org/rings").await.unwrap();
    }
    w.push("org/rings", "one too many");
    assert_eq!(w.code("org/rings").await, "limit_reached");

    // The next in the chain has what this one was given back.
    let had = w.go_on().await;
    assert_eq!(had.len(), 2);
    assert_eq!(had[1].at.commit, latest[1]);
}

#[tokio::test]
async fn a_regeneration_gets_the_commits_its_session_had() {
    let (mut w, was, latest) = moved().await;
    // The PR is on another base by now too.
    w.seen("org/rings", 3, |seen| {
        seen.base_branch = "next".into();
        seen.base_sha.clone_from(&latest[0]);
    });
    let had = w.go_on().await;
    let given = w.recorded(&had).await.unwrap();
    let [pr, branch] = &given[..] else {
        panic!("{given:?}");
    };
    for (given, commit, text) in [(branch, &was[0], "one\n"), (pr, &was[1], "two\n")] {
        let now = now(given);
        assert_eq!((&now.commit, &given.commit), (commit, commit));
        assert_eq!(read(Some(&now.path.as_ref().unwrap().join("lib.rs"))), text);
    }
    let diff = now(pr).diff.as_ref().unwrap();
    assert_eq!(diff.file_name(), pr.diff.as_ref().unwrap().file_name());
    assert!(read(Some(diff)).contains("-one\n+two\n"));
    // The latest is still there to ask for.
    let asked = w.checkout("org/rings").await.unwrap();
    assert_eq!(asked["commit"], latest[0]);
    assert_eq!(asked["previous"]["commit"], was[0]);
}

/// What was let through once is held to the rules again.
#[tokio::test]
async fn a_pr_is_given_back_only_if_it_could_be_asked_for() {
    for (state, said, recorded) in [
        (PullState::Closed, "closed", true),
        (PullState::Merged, "merged", false),
    ] {
        let (mut w, was, latest) = moved().await;
        w.seen("org/rings", 3, |seen| seen.state = state);
        let had = w.go_on().await;
        let given = if recorded {
            w.recorded(&had).await
        } else {
            w.latest(&had).await
        };
        let given = given.unwrap();
        assert!(given[0].now.as_ref().unwrap_err().contains(said));
        assert!(w.on_record().contains(&"pr_not_open".to_owned()));
        let branch = if recorded { &was[0] } else { &latest[0] };
        assert_eq!(now(&given[1]).commit, *branch);
    }

    let (mut w, ..) = moved().await;
    let skill = [(".claude/skills/x/SKILL.md", "x")];
    w.open("org/rings", 3, "pr-3", &skill);
    let had = w.go_on().await;
    let given = w.latest(&had).await.unwrap();
    assert!(given[0].now.as_ref().unwrap_err().contains(".claude"));
    assert!(now(&given[1]).path.is_some());
    let record = w.on_record();
    assert!(record.iter().any(|said| said.starts_with("claude_hold: ")));
}

/// The commit a session had was clear of `.claude`, but a review of the PR
/// has been held since.
#[tokio::test]
async fn a_hold_since_keeps_a_recorded_head_back() {
    let (mut w, ..) = moved().await;
    w.hold("org/rings", 3);
    let had = w.go_on().await;
    let given = w.recorded(&had).await.unwrap();
    assert!(given[0].now.as_ref().unwrap_err().contains(".claude"));
}

/// The session may quote it, so it can't go on, and nothing else is given
/// first.
#[tokio::test]
async fn a_session_that_had_what_it_may_no_longer_have_is_lost() {
    let w = World::new(Visibility::Public).await;
    for repo in ["org/rings", "org/tails"] {
        w.github.is(repo, repo, Visibility::Public);
        w.push(repo, "one");
        w.checkout(repo).await.unwrap();
    }
    w.github.is("org/rings", "org/rings", Visibility::Private);
    for recorded in [true, false] {
        w.access.end(w.run).await;
        w.grant(false, &[]).await;
        let had = w.store.lock().unwrap().session_checkouts(w.run).unwrap();
        let given = if recorded {
            w.recorded(&had).await
        } else {
            w.latest(&had).await
        };
        assert_eq!(lost(given), ["org/rings"]);
        assert!(std::fs::read_dir(w.extra()).unwrap().next().is_none());
    }

    // Under a name out of reach, it's another's now.
    let mut w = pulls::rings().await;
    w.checkout("org/rings").await.unwrap();
    w.github.is("org/rings", "chaos/rings", Visibility::Private);
    let had = w.go_on().await;
    assert_eq!(lost(w.latest(&had).await), ["org/rings"]);
}

#[tokio::test]
async fn a_renamed_repository_is_given_back_by_its_new_name() {
    let mut w = pulls::rings().await;
    w.checkout("org/rings").await.unwrap();
    let github = w.dir.path().join("github/org");
    std::fs::rename(github.join("rings.git"), github.join("emeralds.git")).unwrap();
    w.github
        .is("org/rings", "org/emeralds", Visibility::Private);
    let had = w.go_on().await;
    let given = w.recorded(&had).await.unwrap();
    assert_eq!(given[0].repo.to_string(), "org/rings");
    assert_eq!(now(&given[0]).repo.to_string(), "org/emeralds");
    let path = now(&given[0]).path.as_ref().unwrap();
    assert!(path.starts_with(w.extra().join("org/emeralds")));
}

/// What can't be had now doesn't cost the session the rest.
#[tokio::test]
async fn whats_not_there_to_give_back_is_said_and_can_be_asked_for_later() {
    let mut w = pulls::rings().await;
    w.github.is("org/tails", "org/tails", Visibility::Private);
    w.push("org/tails", "one");
    w.checkout("org/rings").await.unwrap();
    w.checkout("org/tails").await.unwrap();
    let remote = w.dir.path().join("github/org/rings.git");
    std::fs::rename(&remote, w.dir.path().join("gone")).unwrap();
    let had = w.go_on().await;
    let given = w.latest(&had).await.unwrap();
    assert!(now(&given[0]).path.is_some());
    assert!(
        given[1]
            .now
            .as_ref()
            .unwrap_err()
            .contains("couldn't fetch")
    );
    assert!(w.on_record().contains(&"fetch_failed".to_owned()));
    std::fs::rename(w.dir.path().join("gone"), remote).unwrap();
    w.checkout("org/rings").await.unwrap();

    // Nor does it keep the run waiting.
    w.push("org/rings", "two");
    let had = w.go_on_for(Duration::ZERO).await;
    let given = w.latest(&had).await.unwrap();
    assert_eq!(given.len(), 2);
    for given in given {
        assert!(given.now.unwrap_err().contains("ask again later"));
    }
}

/// More than are given back, and the one it lost is the oldest.
#[tokio::test]
async fn all_a_session_had_is_checked_by_one_lookup() {
    let mut w = World::new(Visibility::Private).await;
    let names: Vec<_> = (0..=MAX_CHECKOUTS)
        .map(|n| format!("org/zone-{n}"))
        .collect();
    for name in &names {
        w.github.is(name, name, Visibility::Private);
        w.push(name, "one");
    }
    w.checkout(&names[0]).await.unwrap();
    let mut had = w.go_on().await;
    for name in &names[1..] {
        w.checkout(name).await.unwrap();
    }
    had.splice(..0, w.go_on().await);
    assert_eq!(had.len(), names.len());
    w.github.asked.lock().unwrap().clear();
    let given = w.latest(&had).await.unwrap();
    let over: Vec<_> = given.iter().map(|given| given.over).collect();
    assert_eq!(over, [vec![false; MAX_CHECKOUTS], vec![true]].concat());
    assert!(given.iter().all(|given| given.now.is_err() == given.over));
    assert_eq!(w.github.asked.lock().unwrap()[..], [names.len() + 1]);
    w.github.is(&names[0], "chaos/zone", Visibility::Private);
    w.go_on().await;
    assert_eq!(lost(w.latest(&had).await), [&*names[0]]);
}

/// Not knowing isn't a yes, or a no.
#[tokio::test]
async fn a_session_isnt_given_back_while_github_doesnt_say_what_it_may_have() {
    let mut w = pulls::rings().await;
    w.checkout("org/rings").await.unwrap();
    let had = w.go_on().await;
    *w.github.held_back.lock().unwrap() = Some(Duration::from_secs(40));
    let unanswered = w.latest(&had).await.unwrap_err();
    let limited = |err: &NotBack| {
        matches!(err, NotBack::Unanswered(ApiError::RateLimited { retry_after })
            if *retry_after == Duration::from_secs(40))
    };
    assert!(limited(&unanswered), "{unanswered:?}");
    *w.github.held_back.lock().unwrap() = None;
    w.github.down.store(true, Ordering::SeqCst);
    let unanswered = w.recorded(&had).await.unwrap_err();
    assert!(matches!(unanswered, NotBack::Unanswered(_)));
    assert!(std::fs::read_dir(w.extra()).unwrap().next().is_none());
    w.github.down.store(false, Ordering::SeqCst);
    assert!(now(&w.latest(&had).await.unwrap()[0]).path.is_some());
}

/// Its commit was on record before git failed.
#[tokio::test]
async fn a_checkout_that_never_landed_isnt_what_the_session_had() {
    use std::os::unix::fs::PermissionsExt;
    let mut w = pulls::rings().await;
    let one = w.checkout("org/rings").await.unwrap();
    let two = w.push("org/rings", "two\n");
    let dir = w.extra().join("org/rings");
    let mode = |mode| std::fs::set_permissions(&dir, PermissionsExt::from_mode(mode)).unwrap();
    mode(0o555);
    let stale = w.checkout("org/rings").await.unwrap();
    mode(0o755);
    assert_eq!(
        (&stale["commit"], stale["stale"].is_string()),
        (&one["commit"], true)
    );
    let asked = w.store.lock().unwrap().run_checkouts(w.run).unwrap();
    assert!(
        asked
            .iter()
            .any(|a| a.reference.at.as_ref().is_some_and(|at| at.commit == two))
    );
    assert_eq!(under_way(&w), 0);
    let had = w.go_on().await;
    assert_eq!((had.len(), &json!(had[0].at.commit)), (1, &one["commit"]));
    let given = w.recorded(&had).await.unwrap();
    assert_eq!(json!(now(&given[0]).commit), one["commit"]);
}

/// How many of the run's checkouts are on record as begun and not settled.
fn under_way(w: &World) -> usize {
    let asked = w.store.lock().unwrap().run_checkouts(w.run).unwrap();
    let begun = |a: &&sanic_store::Asked| a.reference.at.is_some() && !a.landed;
    let settled = |a: &&sanic_store::Asked| a.reference.error.is_some();
    asked.iter().filter(begun).filter(|a| !settled(a)).count()
}

/// Its mirror has the commit, and another checkout from it takes too long.
#[tokio::test]
async fn a_checkout_out_of_time_isnt_under_way() {
    let mut w = pulls::rings().await;
    w.checkout("org/rings").await.unwrap();
    w.go_on_for(Duration::from_secs(2)).await;
    let lock = w.data.join("mirrors/org/rings.git.lock");
    let lock = std::fs::File::options().write(true).open(lock).unwrap();
    lock.lock().unwrap();
    assert_eq!(w.code("org/rings").await, "still_fetching");
    let begun = w.store.lock().unwrap().run_checkouts(w.run).unwrap();
    assert!(begun[0].reference.at.is_some(), "it never began");
    assert_eq!(under_way(&w), 0);
    drop(lock);
    w.checkout("org/rings").await.unwrap();
}

/// The head that had moved past the one under review is under review now.
#[tokio::test]
async fn the_head_under_review_is_in_the_working_directory() {
    let mut w = World::new(Visibility::Private).await;
    w.push("org/repo", "one\n");
    let own = queued(0).request.key.number;
    let moved = w.open("org/repo", own, "main", &[("lib.rs", "two\n")]);
    w.pull("org/repo", own).await.unwrap();
    let had = w.go_on().await;
    w.grant_at(&moved, Duration::from_mins(1), false, &[]).await;
    for given in [w.latest(&had).await, w.recorded(&had).await] {
        let given = given.unwrap();
        assert_eq!(
            (now(&given[0]).path.as_ref(), &now(&given[0]).commit),
            (None, &moved)
        );
    }
}
