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
    /// There's none.
    Gone,
    Limited,
    Down,
}

const SAYS: [Says; 6] = [
    Says::Public,
    Says::Private,
    Says::Moved,
    Says::Gone,
    Says::Limited,
    Says::Down,
];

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
        let names = [NAMED, "org/zone", "chaos/zone"];
        if self == Self::Gone {
            let mut repos = w.github.repos.lock().unwrap();
            repos.retain(|repo, _| !names.contains(&repo.to_string().as_str()));
        } else {
            let visibility = if self == Self::Private {
                Visibility::Private
            } else {
                Visibility::Public
            };
            for name in names {
                w.github.is(name, self.name(), visibility);
            }
        }
        let is = |says| self == says;
        w.github.limited.store(is(Self::Limited), Ordering::SeqCst);
        w.github.down.store(is(Self::Down), Ordering::SeqCst);
    }

    /// What a call gets for it, on a public PR.
    fn comes_to(self) -> &'static str {
        match self {
            Self::Public | Self::Moved => "given",
            Self::Private | Self::Gone => "not_available",
            Self::Limited => "rate_limited",
            Self::Down => "github_unavailable",
        }
    }
}

fn got(answer: &Result<Value, Refusal>) -> &str {
    answer
        .as_ref()
        .map_or_else(|refusal| refusal.code.as_str(), |_| "given")
}

/// Starts the run over, without the latest of what the profile names.
async fn start(w: &World) {
    let named = format!("repos = [{{ github = \"{NAMED}\" }}, ");
    let config = PROFILE.replace("repos = [", &named);
    let config = Config::parse(&config, Path::new("/"), &VcsResolver).unwrap();
    let terms = Terms {
        repositories: true,
        data_tools: vec![],
        key: queued(0).request.key,
        reach: config.profiles[0].whole_reach(),
        private_from_public: false,
        trusted_bases: vec![],
        references: vec![RepoName::parse(NAMED).unwrap()],
        dependency_source: DependencySource::Public,
        git_url: w.git_url(),
        head_sha: "h1".into(),
        base_sha: "b1".into(),
        timeout: Duration::from_mins(1),
    };
    let without = [without(NAMED, None)];
    w.access.grant(w.run, terms, &without).await.unwrap();
}

async fn world() -> World {
    let w = World::new(Visibility::Public).await;
    w.push(NAMED, "one");
    w
}

/// Checks that whatever was given is on record by the profile's name, so that
/// the session can be resumed.
fn only_named(w: &World) {
    let store = w.store.lock().unwrap();
    let given = store.session_given(w.run).unwrap().unwrap();
    assert_eq!(given.repos, [RepoName::parse(NAMED).unwrap()]);
}

/// Neither what an earlier call got nor what the run started without counts for
/// or against a later one, by either name.
#[tokio::test]
async fn each_call_goes_by_githubs_answer_to_it_alone() {
    let w = world().await;
    let calls = || {
        SAYS.into_iter()
            .flat_map(|says| [(says, false), (says, true)])
    };
    for (first, second) in calls().flat_map(|first| calls().map(move |second| (first, second))) {
        start(&w).await;
        for (says, renamed) in [first, second] {
            says.tell(&w);
            let asked = if renamed { says.name() } else { NAMED };
            let answer = w.checkout(asked).await;
            let case = format!("{first:?}, {second:?}: {asked}");
            assert_eq!(got(&answer), says.comes_to(), "{case}");
            if let Ok(given) = answer {
                assert_eq!(given["repo"], says.name(), "{case}");
                let path = Path::new(given["path"].as_str().unwrap());
                assert!(path.starts_with(w.extra().join(NAMED)), "{case}");
            }
        }
        let given = [first, second].map(|(says, _)| says.comes_to());
        let there = w.extra().join(NAMED).exists();
        assert_eq!(there, given.contains(&"given"), "{first:?}, {second:?}");
    }
    only_named(&w);
}

/// A second call that's refused while the first's answer is still to come.
#[tokio::test]
async fn an_answer_that_comes_late_is_for_its_own_call() {
    let w = world().await;
    start(&w).await;
    Says::Public.tell(&w);
    let (answer, until) = oneshot::channel();
    *w.github.until.lock().unwrap() = Some(until);
    let asked = w.github.asked.lock().unwrap().len();
    let overtakes = async {
        while w.github.asked.lock().unwrap().len() == asked {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Says::Limited.tell(&w);
        let refused = w.code(NAMED).await;
        Says::Public.tell(&w);
        answer.send(()).unwrap();
        refused
    };
    let (late, early) = tokio::join!(w.checkout(NAMED), overtakes);
    assert_eq!((got(&late), &*early), ("given", "rate_limited"));
}

/// The profile's names are looked up only for a name that isn't among them, and
/// apart from it.
#[tokio::test]
async fn trouble_with_the_profiles_names_is_no_trouble_for_another() {
    let w = world().await;
    start(&w).await;
    w.push("org/tails", "one");
    w.github.is("org/tails", "org/tails", Visibility::Public);
    let looks = || w.github.asked.lock().unwrap().split_off(0);
    looks();
    // GitHub has none by the profile's name.
    w.checkout("org/tails").await.unwrap();
    assert_eq!(looks(), [2, 1]);
    // It doesn't answer for that.
    w.github.fails_after(1);
    w.checkout("org/tails").await.unwrap();
    assert_eq!(looks(), [2, 1]);

    Says::Moved.tell(&w);
    w.checkout(NAMED).await.unwrap();
    assert_eq!(looks(), [2]);
}

/// Whether it's the profile's own decides whether it's had, and GitHub didn't
/// say.
#[tokio::test]
async fn what_only_the_profiles_names_could_let_in_is_unanswered_without_them() {
    let w = world().await;
    start(&w).await;
    Says::Moved.tell(&w);
    for asked in ["chaos/zone", "org/zone"] {
        w.github.fails_after(1);
        assert_eq!(w.code(asked).await, "github_unavailable", "{asked}");
        w.checkout(asked).await.unwrap();
    }
    // One that no name of the profile's could let in is refused all the same.
    Says::Private.tell(&w);
    w.github.fails_after(1);
    assert_eq!(w.code("org/zone").await, "not_available");
}

/// Whichever lookup fails, a search never passes for one that found less.
#[tokio::test]
async fn a_search_says_what_it_couldnt_be_told_of() {
    let w = world().await;
    start(&w).await;
    Says::Moved.tell(&w);
    w.github.is("org/tails", "org/tails", Visibility::Public);
    let hit = |repo: &str| CodeHit {
        repo: Some(RepoName::parse(repo).unwrap()),
        path: "lib.rs".into(),
        commit: None,
        fragments: vec!["spin".into()],
    };
    for others in [vec![], vec![hit("org/tails")]] {
        let all = others.len() + 1;
        *w.github.code.lock().unwrap() = [others, vec![hit("chaos/zone")]].concat();
        let query = json!({ "query": format!("spin{all}") });
        // What GitHub found is remembered from here on, and what each
        // repository is isn't.
        w.search(query.clone()).await.unwrap();
        let mut incomplete = 0;
        for fine in 0.. {
            w.github.fails_after(fine);
            match w.search(query.clone()).await {
                Err(refused) => assert_eq!(refused.code, "github_unavailable", "{fine}"),
                Ok(found) => {
                    let given = found["results"].as_array().unwrap().len();
                    if given == all {
                        assert_eq!(found["incomplete"], false);
                        break;
                    }
                    assert_ne!(given, 0, "{fine}");
                    assert_eq!(found["incomplete"], true, "{fine}");
                    incomplete += 1;
                }
            }
        }
        assert_eq!(incomplete, all - 1);
        w.github.fine.lock().unwrap().take();
    }
}

/// Its session is kept for when GitHub answers, unless it's lost anyway.
#[tokio::test]
async fn a_session_isnt_lost_for_want_of_the_profiles_names() {
    use super::super::access::back::NotBack;

    let mut w = world().await;
    w.push("org/zone", "one");
    w.push("org/tails", "one");
    Says::Public.tell(&w);
    w.github.is("org/tails", "org/tails", Visibility::Public);
    w.checkout("org/zone").await.unwrap();
    w.checkout("org/tails").await.unwrap();
    let had = w.go_on().await;
    Says::Moved.tell(&w);
    start(&w).await;
    w.github.fails_after(1);
    let back = w.access.give_back(w.run, &had, true).await;
    assert!(matches!(back, Err(NotBack::Unanswered(_))), "{back:?}");
    let back = w.access.give_back(w.run, &had, true).await.unwrap();
    assert!(back.iter().all(|given| given.now.is_ok()));

    w.github.is("org/tails", "org/tails", Visibility::Private);
    start(&w).await;
    w.github.fails_after(1);
    let back = w.access.give_back(w.run, &had, true).await;
    assert!(matches!(back, Err(NotBack::Lost(_))), "{back:?}");
}

/// A PR's checkout and what a search finds are on record as the default
/// branch is.
#[tokio::test]
async fn what_moved_out_of_reach_leaves_the_session_resumable() {
    let w = world().await;
    start(&w).await;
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
        assert_eq!(found["results"][0]["repo"], "chaos/zone");
    }
    only_named(&w);

    w.open(NAMED, 4, "main", &[("lib.rs", "two")]);
    w.seen(NAMED, 4, |seen| {
        seen.repo.repo = RepoName::parse("chaos/zone").unwrap();
        seen.repo.visibility = Visibility::Public;
    });
    for name in [NAMED, "chaos/zone"] {
        let given = w.pull(name, 4).await.unwrap();
        assert_eq!(
            (&given["repo"], lib(&given)),
            (&json!("chaos/zone"), "two".into())
        );
    }
    only_named(&w);
}

/// What it had by the name GitHub had, on record from before that went by the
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
        start(&w).await;
        let given = w.access.give_back(w.run, &had, true).await.unwrap();
        let missing: Vec<_> = given.iter().filter_map(|g| g.now.as_ref().err()).collect();
        assert!(missing.is_empty(), "{says:?}: {missing:?}");
        let now = given.last().unwrap().now.as_ref().unwrap();
        assert_eq!(now.repo.to_string(), says.name());
        let path = now.path.as_ref().unwrap();
        assert!(path.starts_with(w.extra().join(NAMED)));
    }
}
