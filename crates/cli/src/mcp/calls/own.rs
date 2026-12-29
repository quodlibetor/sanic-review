//! Tests of what a run gets of its profile's own repositories, by each name
//! they have.

use super::*;

/// What the profile calls it.
const NAMED: &str = "org/rings";

/// What GitHub says of it when asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Says {
    /// It's public, under another name in reach.
    Public,
    Private,
    /// It's public, under a name out of reach.
    Moved,
    Nothing,
}

const SAYS: [Says; 4] = [Says::Public, Says::Private, Says::Moved, Says::Nothing];

impl Says {
    /// What it's called once GitHub says this.
    fn name(self) -> &'static str {
        if self == Self::Moved {
            "chaos/zone"
        } else {
            "org/zone"
        }
    }

    fn tell(self, w: &World) {
        let visibility = if self == Self::Private {
            Visibility::Private
        } else {
            Visibility::Public
        };
        for name in [NAMED, "org/zone", "chaos/zone"] {
            w.github.is(name, self.name(), visibility);
        }
        w.github
            .limited
            .store(self == Self::Nothing, Ordering::SeqCst);
    }
}

/// How the latest of it is to be had.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fetch {
    Done,
    UnderWay,
    Failed,
}

/// A call: whether it's by the name GitHub has, and what GitHub says to it.
#[derive(Clone, Copy, Debug)]
struct Call {
    renamed: bool,
    says: Says,
}

impl Call {
    fn all() -> impl Iterator<Item = Self> {
        let by = |renamed| SAYS.map(|says| Self { renamed, says });
        [false, true].into_iter().flat_map(by)
    }

    fn name(self) -> &'static str {
        if self.renamed {
            self.says.name()
        } else {
            NAMED
        }
    }
}

/// What a run should have settled, worked out apart from how it does.
struct Expected {
    fetch: Fetch,
    /// Whether it starts with an older copy.
    older: bool,
    state: &'static str,
    /// What it was last told that GitHub calls it.
    called: &'static str,
}

impl Expected {
    fn new(fetch: Fetch, older: bool) -> Self {
        Self {
            fetch,
            older,
            state: "owed",
            called: NAMED,
        }
    }

    /// What `call` gets: `latest` or `older`, or why it's refused.
    fn after(&mut self, call: Call) -> &'static str {
        let answered = call.says != Says::Nothing;
        if answered {
            self.called = call.says.name();
        } else if ![NAMED, self.called].contains(&call.name()) {
            // Nobody has said that it's this one.
            return "rate_limited";
        }
        if call.says == Says::Private {
            self.state = "refused";
        }
        match (self.state, self.fetch) {
            ("refused", _) => "not_available",
            ("had", _) if !answered => "rate_limited",
            (_, Fetch::Done) => {
                self.state = "had";
                "latest"
            }
            _ if self.older => "older",
            (_, Fetch::UnderWay) => "still_fetching",
            (_, Fetch::Failed) => "fetch_failed",
        }
    }
}

fn got(answer: &Result<Value, Refusal>) -> &str {
    match answer {
        Ok(given) if given["stale"].is_null() => "latest",
        Ok(_) => "older",
        Err(refusal) => &refusal.code,
    }
}

/// Starts the run over without the latest of it.
async fn start(w: &World, git_url: String, older: bool, timeout: Duration) {
    let named = vec![RepoName::parse(NAMED).unwrap()];
    start_naming(w, named, git_url, older, timeout).await;
}

/// [`start`], under a profile that names `references` by now.
async fn start_naming(
    w: &World,
    references: Vec<RepoName>,
    git_url: String,
    older: bool,
    timeout: Duration,
) {
    let named = format!("repos = [{{ github = \"{NAMED}\" }}, ");
    let config = PROFILE.replace("repos = [", &named);
    let config = Config::parse(&config, Path::new("/"), &VcsResolver).unwrap();
    let terms = Terms {
        key: queued(0).request.key,
        reach: config.profiles[0].whole_reach(),
        private_from_public: false,
        trusted_bases: vec![],
        references,
        dependency_source: DependencySource::Public,
        git_url,
        head_sha: "h1".into(),
        base_sha: "b1".into(),
        timeout,
    };
    let without = [without(NAMED, older.then_some("c0"))];
    w.access.grant(w.run, terms, &without).await.unwrap();
}

fn settled(w: &World) -> &'static str {
    w.access.settled(w.run, &RepoName::parse(NAMED).unwrap())
}

/// A git server that never answers.
fn silent() -> (std::net::TcpListener, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("git://{}", listener.local_addr().unwrap());
    (listener, url)
}

async fn world() -> World {
    let w = World::new(Visibility::Public).await;
    w.push(NAMED, "one");
    w
}

#[tokio::test]
async fn one_call_gets_what_the_run_is_owed_by_either_name() {
    let w = world().await;
    let (_listener, silent) = silent();
    for fetch in [Fetch::Done, Fetch::UnderWay, Fetch::Failed] {
        for (older, call) in [false, true]
            .into_iter()
            .flat_map(|older| Call::all().map(move |call| (older, call)))
        {
            let case = format!("{fetch:?}, older: {older}, {call:?}");
            let (url, timeout) = match fetch {
                Fetch::Done => (w.git_url(), Duration::from_mins(1)),
                Fetch::UnderWay => (silent.clone(), Duration::from_millis(500)),
                Fetch::Failed => ("/nowhere".into(), Duration::from_mins(1)),
            };
            start(&w, url, older, timeout).await;
            call.says.tell(&w);
            let mut expected = Expected::new(fetch, older);
            let outcome = expected.after(call);
            let answer = w.checkout(call.name()).await;
            assert_eq!(got(&answer), outcome, "{case}");
            assert_eq!(settled(&w), expected.state, "{case}");
            if let Ok(given) = answer {
                assert_eq!(given["repo"], expected.called, "{case}");
                let path = given["path"].as_str().unwrap();
                let at = if outcome == "older" {
                    "/snapshot"
                } else {
                    "/extra/"
                };
                assert!(path.contains(at), "{case}: {path}");
                assert!(outcome == "older" || path.contains(NAMED), "{case}: {path}");
            }
        }
    }
    w.only_named();
}

impl World {
    /// Checks that whatever was checked out is on record by the profile's name.
    fn only_named(&self) {
        let asked = self.store.lock().unwrap().run_checkouts(self.run).unwrap();
        let mut landed = asked.iter().filter(|asked| asked.landed).peekable();
        assert!(landed.peek().is_some());
        for asked in landed {
            assert_eq!(asked.reference.repo.to_string(), NAMED);
        }
    }
}

/// One after the other, and with the first answered by GitHub only once the
/// second is done.
#[tokio::test]
async fn two_calls_go_by_one_state_whatever_order_github_answers_in() {
    let w = world().await;
    let pairs = || Call::all().flat_map(|first| Call::all().map(move |second| [first, second]));
    for (fetch, overtaken) in [
        (Fetch::Done, false),
        (Fetch::Done, true),
        (Fetch::Failed, false),
        (Fetch::Failed, true),
    ] {
        for [first, second] in pairs() {
            let case = format!("{fetch:?}, overtaken: {overtaken}, {first:?}, {second:?}");
            let url = if fetch == Fetch::Done {
                w.git_url()
            } else {
                "/nowhere".into()
            };
            start(&w, url, false, Duration::from_mins(1)).await;
            let mut expected = Expected::new(fetch, false);
            let (answers, outcomes) = if overtaken {
                let (answer, until) = oneshot::channel();
                *w.github.until.lock().unwrap() = Some(until);
                let asked = w.github.asked.lock().unwrap().len();
                let overtakes = async {
                    while w.github.asked.lock().unwrap().len() == asked {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    second.says.tell(&w);
                    let given = w.checkout(second.name()).await;
                    first.says.tell(&w);
                    answer.send(()).unwrap();
                    given
                };
                let (late, early) = tokio::join!(w.checkout(first.name()), overtakes);
                let outcomes = [expected.after(second), expected.after(first)];
                ([early, late], outcomes)
            } else {
                first.says.tell(&w);
                let one = w.checkout(first.name()).await;
                second.says.tell(&w);
                let two = w.checkout(second.name()).await;
                ([one, two], [expected.after(first), expected.after(second)])
            };
            assert_eq!(answers.each_ref().map(got), outcomes, "{case}");
            assert_eq!(settled(&w), expected.state, "{case}");
            if !outcomes.contains(&"latest") {
                assert!(!w.extra().join(NAMED).exists(), "{case}");
            }
        }
    }
    w.only_named();
}

/// The second call comes while the first one's fetch goes on, which it joins
/// unless it's refused. Then neither gets it.
#[tokio::test]
async fn a_refusal_reaches_a_call_whose_fetch_is_under_way() {
    let firsts = [
        (false, Says::Public),
        (false, Says::Nothing),
        (true, Says::Moved),
    ];
    let firsts = firsts.map(|(renamed, says)| Call { renamed, says });
    for (first, second) in firsts
        .into_iter()
        .flat_map(|first| Call::all().map(move |s| (first, s)))
    {
        let mut expected = Expected::new(Fetch::Done, false);
        assert_eq!(expected.after(first), "latest");
        expected.state = "owed";
        let w = world().await;
        let (url, held, connections) = slow(&w, 1);
        start(&w, url, false, Duration::from_mins(1)).await;
        first.says.tell(&w);
        let asks = async {
            let held = tokio::task::spawn_blocking(move || {
                held.recv_timeout(Duration::from_secs(20)).unwrap()
            });
            let fetch = held.await.unwrap();
            second.says.tell(&w);
            let lets_go = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                answer(&w.dir.path().join("github"), fetch);
            };
            tokio::join!(w.checkout(second.name()), lets_go).0
        };
        let (one, two) = tokio::join!(w.checkout(first.name()), asks);
        let outcome = expected.after(second);
        let case = format!("{first:?}, {second:?}");
        assert_eq!(got(&two), outcome, "{case}");
        let refused = expected.state == "refused";
        assert_eq!(
            got(&one),
            if refused { outcome } else { "latest" },
            "{case}"
        );
        assert_eq!(
            settled(&w),
            if refused { "refused" } else { "had" },
            "{case}"
        );
        assert_eq!(w.extra().join(NAMED).exists(), !refused, "{case}");
        // One look and one fetch, and the look of a second that joins.
        let looks = if outcome == "latest" { 3 } else { 2 };
        assert_eq!(connections.load(Ordering::SeqCst), looks, "{case}");
    }
}

/// What it had by the name GitHub had, before that was one thing with the
/// profile's.
#[tokio::test]
async fn a_session_is_given_back_the_profiles_own_by_any_name_beside_the_rest() {
    let mut w = world().await;
    w.push("org/zone", "one");
    Says::Public.tell(&w);
    w.checkout("org/zone").await.unwrap();
    for n in 0..super::super::access::MAX_CHECKOUTS {
        let repo = format!("org/more-{n}");
        w.github.is(&repo, &repo, Visibility::Public);
        w.push(&repo, "one");
        if n > 0 {
            w.checkout(&repo).await.unwrap();
        }
    }
    let mut had = w.go_on().await;
    w.checkout("org/more-0").await.unwrap();
    had.splice(..0, w.go_on().await.into_iter().take(1));
    assert_eq!(had.last().unwrap().repo.to_string(), "org/zone");
    for says in [Says::Public, Says::Moved] {
        says.tell(&w);
        start(&w, w.git_url(), false, Duration::from_mins(1)).await;
        let given = w.access.give_back(w.run, &had, true).await.unwrap();
        let missing: Vec<_> = given.iter().filter_map(|g| g.now.as_ref().err()).collect();
        assert!(missing.is_empty(), "{says:?}: {missing:?}");
        let now = given.last().unwrap().now.as_ref().unwrap();
        assert_eq!(now.repo.to_string(), says.name());
        assert!(
            now.path
                .as_ref()
                .unwrap()
                .starts_with(w.extra().join(NAMED))
        );
        assert_eq!(settled(&w), "had");
    }
}

#[tokio::test]
async fn whats_refused_as_a_session_is_given_back_stays_refused_in_another() {
    let mut w = world().await;
    Says::Public.tell(&w);
    start(&w, w.git_url(), false, Duration::from_mins(1)).await;
    w.checkout(NAMED).await.unwrap();
    let had = w.go_on().await;
    start(&w, w.git_url(), false, Duration::from_mins(1)).await;
    Says::Private.tell(&w);
    w.access.give_back(w.run, &had, true).await.unwrap_err();
    w.access.start_over(w.run).await;
    start(&w, w.git_url(), false, Duration::from_mins(1)).await;
    Says::Nothing.tell(&w);
    assert_eq!(w.code(NAMED).await, "not_available");
    // Another attempt at the run asks anew.
    w.access.end(w.run).await;
    start(&w, w.git_url(), false, Duration::from_mins(1)).await;
    assert_eq!(settled(&w), "owed");
}

/// A search for it by name, or in all there is, goes by the same reach.
#[tokio::test]
async fn a_search_reaches_the_profiles_own_by_a_name_out_of_reach() {
    let w = world().await;
    start(&w, w.git_url(), false, Duration::from_mins(1)).await;
    Says::Moved.tell(&w);
    let hit = CodeHit {
        repo: Some(RepoName::parse("chaos/zone").unwrap()),
        path: "lib.rs".into(),
        commit: None,
        fragments: vec!["spin".into()],
    };
    w.github.code.lock().unwrap().push(hit);
    for arguments in [
        json!({ "query": "spin" }),
        json!({ "query": "spin", "repo": NAMED }),
        json!({ "query": "spin", "repo": "chaos/zone" }),
    ] {
        let found = w.search(arguments.clone()).await.unwrap();
        assert_eq!(found["results"].as_array().unwrap().len(), 1, "{arguments}");
    }
}

/// A revision starts with what the run it revises did.
#[tokio::test]
async fn one_the_profile_no_longer_names_is_still_one_by_either_name() {
    let w = world().await;
    start_naming(&w, vec![], w.git_url(), false, Duration::from_mins(1)).await;
    Says::Private.tell(&w);
    assert_eq!(w.code(NAMED).await, "not_available");
    Says::Nothing.tell(&w);
    assert_eq!(w.code("org/zone").await, "not_available");
}
