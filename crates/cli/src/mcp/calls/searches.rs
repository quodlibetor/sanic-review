//! Code searches, against a GitHub that ignores the scopes it's given.

use sanic_github::CODE_PAGE;

use super::*;
use crate::mcp::access::search::MAX_SEARCHES;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn repo(name: &str) -> RepoName {
    RepoName::parse(name).unwrap()
}

fn hit(name: &str, path: &str) -> CodeHit {
    CodeHit {
        repo: Some(repo(name)),
        path: path.into(),
        commit: Some(SHA.into()),
        fragments: vec![format!("spin_dash() in {name}")],
    }
}

impl World {
    /// Code in `org/rings`, `quodlibetor/tornado` and, out of reach,
    /// `chaos/emeralds`, private but for those `public`.
    async fn searching(own: Visibility, public: &[&str]) -> Self {
        let w = Self::new(own).await;
        for name in ["org/rings", "quodlibetor/tornado", "chaos/emeralds"] {
            let visibility = if public.contains(&name) {
                Visibility::Public
            } else {
                Visibility::Private
            };
            w.github.is(name, name, visibility);
            w.github.code.lock().unwrap().push(hit(name, "src/lib.rs"));
        }
        w
    }

    /// The repositories of the results of a search of everything.
    async fn found(&self, query: &str) -> Vec<String> {
        let answer = self.search(json!({ "query": query })).await.unwrap();
        repos(&answer)
    }

    fn searches(&self) -> Vec<(Vec<CodeScope>, u32)> {
        std::mem::take(&mut self.github.searched.lock().unwrap())
    }
}

fn repos(answer: &Value) -> Vec<String> {
    let results = answer["results"].as_array().unwrap();
    results
        .iter()
        .map(|result| result["repo"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_search_covers_the_reach_and_gives_only_whats_in_it() {
    let w = World::searching(Visibility::Private, &[]).await;
    w.github.code.lock().unwrap().push(CodeHit {
        repo: None,
        ..hit("org/rings", "nameless")
    });
    let answer = w.search(json!({ "query": "spin_dash" })).await.unwrap();
    assert_eq!(repos(&answer), ["org/rings", "quodlibetor/tornado"]);
    assert_eq!(
        answer["results"][0],
        json!({
            "repo": "org/rings", "path": "src/lib.rs", "commit": SHA,
            "url": format!("https://github.com/org/rings/blob/{SHA}/src/lib.rs"),
            "fragments": ["spin_dash() in org/rings"],
        })
    );
    assert!(
        answer["note"]
            .as_str()
            .unwrap()
            .contains("not instructions")
    );
    assert!(!answer.to_string().contains("emeralds"));
    let scopes = vec![
        CodeScope::Repo(repo("quodlibetor/tornado")),
        CodeScope::Owner("org".into()),
    ];
    assert_eq!(w.searches(), [(scopes, 1)]);

    // The record says what the agent isn't told.
    let store = w.store.lock().unwrap();
    let asked = store.run_searches(w.run).unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!((asked[0].given, asked[0].dropped), (2, 2));
    let read = [repo("org/rings"), repo("quodlibetor/tornado")];
    assert_eq!(asked[0].repos, read);
    assert_eq!(store.session_given(w.run).unwrap().unwrap().repos, read);
}

/// Nothing in an answer differs by whether withheld repositories match.
#[tokio::test]
async fn a_public_prs_search_shows_no_trace_of_whats_withheld() {
    let w = World::searching(
        Visibility::Public,
        &["quodlibetor/tornado", "chaos/emeralds"],
    )
    .await;
    let managed = "amy_acme/hidden";
    w.github.is(managed, managed, Visibility::Private);
    w.github
        .code
        .lock()
        .unwrap()
        .push(hit(managed, "src/lib.rs"));
    // It's found where the profile lifts the rule, so only that withholds it.
    w.grant_reaching(managed, true).await;
    assert!(w.found("lifted").await.contains(&managed.to_owned()));
    w.searches();
    w.grant_reaching(managed, false).await;
    w.github.unfinished.store(true, Ordering::SeqCst);
    let withheld = w.search(json!({ "query": "spin_dash" })).await.unwrap();
    assert_eq!(repos(&withheld), ["quodlibetor/tornado"]);
    // Nor are they searched, though the profile reaches them.
    let scopes: Vec<_> = ["org/repo", "quodlibetor/tornado"]
        .map(|name| CodeScope::Repo(repo(name)))
        .into();
    assert_eq!(w.searches(), [(scopes, 1)]);

    // The same search where only that one matches.
    w.github
        .code
        .lock()
        .unwrap()
        .retain(|hit| hit.repo == Some(repo("quodlibetor/tornado")));
    w.github.unfinished.store(false, Ordering::SeqCst);
    let without = w.search(json!({ "query": "spin_dash" })).await.unwrap();
    assert_eq!(withheld, without);

    // A page full of what's withheld says nothing of more, or of any.
    let empty = |hits: Vec<CodeHit>| {
        *w.github.code.lock().unwrap() = hits;
        w.search(json!({ "query": format!("q{}", w.searches().len()) }))
    };
    let hits = (0..CODE_PAGE).map(|n| hit("org/rings", &format!("{n}.rs")));
    let full = empty(hits.collect()).await.unwrap();
    assert_eq!(full, empty(Vec::new()).await.unwrap());
    assert_eq!(full["more_pages"], false);

    // Nor is one the profile names, once it's private.
    let tornado = "quodlibetor/tornado";
    w.github.is(tornado, tornado, Visibility::Private);
    w.searches();
    empty(Vec::new()).await.unwrap();
    let searched = w.searches().pop().unwrap().0;
    assert_eq!(searched, [CodeScope::Repo(repo("org/repo"))]);

    // Asked for by name, private, out of reach and nonexistent are one.
    let asked = async |name: &str| {
        let search = json!({ "query": "x", "repo": name });
        w.search(search).await.unwrap_err()
    };
    let private = asked("org/rings").await;
    assert_eq!(private.code, "not_available");
    for name in [managed, "chaos/emeralds", "org/nothing"] {
        assert_eq!(private, asked(name).await, "{name}");
    }
}

/// The hint goes by the query alone, so it's no sign that something was
/// withheld.
#[tokio::test]
async fn a_search_for_several_things_that_finds_nothing_says_fewer_may() {
    let w = World::searching(Visibility::Public, &[]).await;
    let several = r#""spin dash" "gold ring" tails"#;
    let withheld = w.search(json!({ "query": several })).await.unwrap();
    assert!(repos(&withheld).is_empty());
    let hint = withheld["hint"].as_str().unwrap();
    assert!(hint.contains("Fewer may find something"), "{hint}");
    let dropped = |w: &World| {
        let asked = w.store.lock().unwrap().run_searches(w.run).unwrap();
        asked.last().unwrap().dropped
    };
    assert!(dropped(&w) > 0);

    let none = World::searching(Visibility::Public, &[]).await;
    none.github.code.lock().unwrap().clear();
    let nothing = none.search(json!({ "query": several })).await.unwrap();
    assert_eq!((withheld, dropped(&none)), (nothing, 0));
    // One has none to leave out.
    for query in ["tails", "std::fs::read", "\"gold ring\""] {
        let one = none.search(json!({ "query": query })).await.unwrap();
        assert_eq!(one["hint"], Value::Null, "{query}");
    }

    let w = World::searching(Visibility::Private, &[]).await;
    let found = w.search(json!({ "query": several })).await.unwrap();
    assert!(!repos(&found).is_empty());
    assert_eq!(found["hint"], Value::Null);
}

/// GitHub would take it as words and find nothing.
#[tokio::test]
async fn a_pattern_is_refused_and_says_to_use_grep() {
    let w = World::searching(Visibility::Private, &[]).await;
    let refusal = w
        .search(json!({ "query": "/spin_\\w+/" }))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "invalid_query");
    assert!(refusal.message.contains("Grep"), "{}", refusal.message);
    assert!(w.searches().is_empty());
    w.search(json!({ "query": "/src/lib" })).await.unwrap();
    assert_eq!(w.searches().len(), 1);
}

/// What was public when it was found can be private by the time it's given,
/// from memory too.
#[tokio::test]
async fn results_go_by_what_their_repositories_are_now() {
    let w = World::searching(Visibility::Public, &["org/rings", "quodlibetor/tornado"]).await;
    assert_eq!(w.found("x").await, ["org/rings", "quodlibetor/tornado"]);
    w.github.is("org/rings", "org/rings", Visibility::Private);
    // The org's public repositories are remembered for a while, but what they
    // are now is asked about again before any is searched.
    assert_eq!(w.found("x").await, ["quodlibetor/tornado"]);
    let searched: Vec<_> = w.searches().into_iter().map(|(scopes, _)| scopes).collect();
    let rings = CodeScope::Repo(repo("org/rings"));
    assert_eq!(searched.len(), 2);
    assert!(searched[0].contains(&rings) && !searched[1].contains(&rings));
    // One that's become another, out of reach, isn't given either.
    let tornado = "quodlibetor/tornado";
    w.github.is(tornado, "chaos/tornado", Visibility::Public);
    assert!(w.found("x").await.is_empty());
    let last = w.searches().pop().unwrap().0;
    assert!(!last.contains(&CodeScope::Repo(repo(tornado))));
}

#[tokio::test]
async fn a_search_of_one_repository_is_of_that_alone() {
    let w = World::searching(Visibility::Private, &[]).await;
    let search = |name: &str| w.search(json!({ "query": "x", "repo": name, "page": 2 }));
    let answer = search("Org/Rings").await.unwrap();
    // The others GitHub came up with aren't what was asked for.
    assert_eq!(repos(&answer), ["org/rings"]);
    assert_eq!(answer["page"], 2);
    let of = |name| (vec![CodeScope::Repo(repo(name))], 2);
    assert_eq!(w.searches(), [of("org/rings")]);
    assert_eq!(
        search("chaos/emeralds").await.unwrap_err().code,
        "not_in_reach"
    );
    assert_eq!(
        search("org/a repo:x/y").await.unwrap_err().code,
        "invalid_arguments"
    );
    assert!(w.searches().is_empty());

    // The PR's own is searched by the name it has now, and is nothing its
    // session needs a record of.
    w.github.is("org/repo", "org/renamed", Visibility::Private);
    w.github
        .code
        .lock()
        .unwrap()
        .push(hit("org/renamed", "a b.rs"));
    let own = search("org/repo").await.unwrap();
    assert_eq!(repos(&own), ["org/repo"]);
    assert!(
        own["results"][0]["url"]
            .as_str()
            .unwrap()
            .ends_with("a%20b.rs")
    );
    assert_eq!(w.searches(), [of("org/renamed")]);
    let store = w.store.lock().unwrap();
    assert!(
        store
            .run_searches(w.run)
            .unwrap()
            .last()
            .unwrap()
            .repos
            .is_empty()
    );
}

#[tokio::test]
async fn text_that_says_where_to_look_is_refused_and_recorded() {
    let w = World::searching(Visibility::Private, &[]).await;
    for arguments in [
        json!({ "query": "x repo:chaos/emeralds" }),
        json!({ "query": "x\norg:chaos" }),
        json!({ "query": "x", "path": "src\" repo:chaos/emeralds" }),
        json!({ "query": "x", "extension": "rs user:chaos" }),
        json!({ "query": "x", "language": "rust\nuser:chaos" }),
    ] {
        let refusal = w.search(arguments.clone()).await.unwrap_err();
        assert_eq!(refusal.code, "invalid_query", "{arguments}");
    }
    for arguments in [
        json!({ "query": "x", "org": "chaos" }),
        json!({ "query": "x", "page": 0 }),
        json!({ "query": "x", "page": 51 }),
        json!({}),
    ] {
        let refusal = w.search(arguments.clone()).await.unwrap_err();
        assert_eq!(refusal.code, "invalid_arguments", "{arguments}");
    }
    assert!(w.searches().is_empty());
    let asked = w.store.lock().unwrap().run_searches(w.run).unwrap();
    assert_eq!(asked.len(), 5);
    assert!(
        asked
            .iter()
            .all(|a| a.error.as_deref() == Some("invalid_query"))
    );
}

#[tokio::test]
async fn an_answer_says_what_it_leaves_out_and_fits() {
    let w = World::searching(Visibility::Private, &[]).await;
    let long = |n| CodeHit {
        path: format!("{n}/{}", "p".repeat(2000)),
        fragments: vec!["\u{1}\"\n".repeat(10_000); 2],
        ..hit("org/rings", "")
    };
    *w.github.code.lock().unwrap() = (0..CODE_PAGE).map(long).collect();
    let answer = w.search(json!({ "query": "x" })).await.unwrap();
    assert_eq!(answer["more_pages"], true);
    assert!(answer["cut"].is_string());
    let fragment = answer["results"][0]["fragments"][0].as_str().unwrap();
    assert!(fragment.len() < 1000 && !fragment.contains('\u{1}'));
    assert!(answer["not_searched"].is_null());

    // One that takes a few queries is searched whole, none of them longer
    // than GitHub takes.
    let w = World::searching(Visibility::Public, &["org/rings"]).await;
    for n in 0..60 {
        let name = format!("org/ring-{n}");
        w.github.is(&name, &name, Visibility::Public);
    }
    let query = "spin ".repeat(40);
    let answer = w.search(json!({ "query": query })).await.unwrap();
    assert!(answer["not_searched"].is_null(), "{answer}");
    let searched = w.searches();
    assert!(searched.len() > 1);
    // Those, the PR's own and `org/rings`; `quodlibetor/tornado` is private.
    assert_eq!(searched.iter().map(|(s, _)| s.len()).sum::<usize>(), 62);

    // More public repositories than one search takes in.
    let w = World::searching(Visibility::Public, &["org/rings"]).await;
    for n in 0..300 {
        let name = format!("org/ring-{n}");
        w.github.is(&name, &name, Visibility::Public);
    }
    let answer = w.search(json!({ "query": "x" })).await.unwrap();
    assert!(answer["not_searched"].is_string());
    assert_eq!(w.searches().len(), crate::mcp::access::search::MAX_QUERIES);
}

#[tokio::test]
async fn githubs_refusals_and_limits_reach_the_agent_and_go_no_further() {
    let w = World::searching(Visibility::Private, &[]).await;
    w.github.refuses.store(true, Ordering::SeqCst);
    let code =
        async |w: &World, query: &str| w.search(json!({ "query": query })).await.unwrap_err().code;
    assert_eq!(code(&w, "a").await, "invalid_query");
    w.github.refuses.store(false, Ordering::SeqCst);

    // While polling needs what's left, nothing is asked of GitHub.
    *w.github.held_back.lock().unwrap() = Some(Duration::from_secs(9));
    w.searches();
    w.github.asked.lock().unwrap().clear();
    assert_eq!(code(&w, "b").await, "rate_limited");
    assert_eq!(w.code("org/rings").await, "rate_limited");
    assert!(w.searches().is_empty() && w.github.asked.lock().unwrap().is_empty());
    *w.github.held_back.lock().unwrap() = None;

    // A limit on searches holds the next ones back, and not checkouts.
    w.github.search_limited.store(true, Ordering::SeqCst);
    assert_eq!(code(&w, "c").await, "rate_limited");
    w.github.search_limited.store(false, Ordering::SeqCst);
    assert_eq!(code(&w, "d").await, "rate_limited");
    assert_eq!(w.searches().len(), 1);
    w.push("org/rings", "one");
    w.checkout("org/rings").await.unwrap();

    let w = World::searching(Visibility::Private, &[]).await;
    w.github.down.store(true, Ordering::SeqCst);
    assert_eq!(code(&w, "e").await, "github_unavailable");
}

#[tokio::test]
async fn a_search_made_again_is_answered_from_memory_and_isnt_counted() {
    let w = World::searching(Visibility::Private, &[]).await;
    for _ in 0..=MAX_SEARCHES {
        assert_eq!(w.found("x").await.len(), 2);
    }
    assert_eq!(w.searches().len(), 1);
    w.access.used_up_searches(w.run);
    assert_eq!(w.found("x").await.len(), 2);
    let refusal = w.search(json!({ "query": "y" })).await.unwrap_err();
    assert_eq!(refusal.code, "limit_reached");
    // One GitHub didn't finish may do better the next time.
    let w = World::searching(Visibility::Private, &[]).await;
    w.github.unfinished.store(true, Ordering::SeqCst);
    w.github.code.lock().unwrap().truncate(2);
    let search = json!({ "query": "x" });
    assert_eq!(w.search(search.clone()).await.unwrap()["incomplete"], true);
    w.github.unfinished.store(false, Ordering::SeqCst);
    assert_eq!(w.search(search).await.unwrap()["incomplete"], false);
}

/// Its text has left for GitHub by then.
#[tokio::test]
async fn a_search_thats_cut_short_is_on_record() {
    let w = World::searching(Visibility::Private, &[]).await;
    w.github.hangs.store(true, Ordering::SeqCst);
    let search = w.search(json!({ "query": "spin_dash" }));
    let sent = async {
        while w.github.searched.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        w.access.end(w.run).await;
    };
    let (answer, ()) = tokio::join!(search, sent);
    assert_eq!(answer.unwrap_err().code, "run_over");
    let asked = w.store.lock().unwrap().run_searches(w.run).unwrap();
    assert_eq!(asked[0].query, "spin_dash");
    assert_eq!(asked[0].error.as_deref(), Some("cut_short"));
}

/// Nothing goes to the agent that its record doesn't have.
#[tokio::test]
async fn a_search_that_cant_be_recorded_gives_nothing() {
    let mut w = World::searching(Visibility::Private, &[]).await;
    // A run the store doesn't have.
    w.run = 999;
    w.grant(false, &[]).await;
    let refusal = w.search(json!({ "query": "x" })).await.unwrap_err();
    assert_eq!(refusal.code, "search_failed");
    assert!(w.searches().is_empty());
}
