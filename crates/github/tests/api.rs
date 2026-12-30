//! The client against a mock GitHub, using hand-written fixtures in the shape
//! of real API responses.

// Integration-test helpers are test code; clippy only exempts `#[test]` fns.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sanic_core::run::Side;
use sanic_core::{
    pr::{
        BodyFetch, CONVERSATION_THREAD, HunkFetch, InProgressComment, InProgressReview, Placement,
        PrKey, PrSnapshot, Reaction, ReviewState, TeamRef,
    },
    repo::{RepoName, Visibility},
    state::{RequiredChecks, ReviewFact, approved_at, awaiting, is_unanswered},
};
use sanic_github::{
    ApiError, CODE_SEARCH, Client, CodeHit, CodePage, CodeScope, CodeText, MAX_BODIES, NewComment,
    NewReaction, NewReply, NewReview, NotificationPoll, PostedComment, PrAsk, PrFetch, PublicRepos,
    PullState, Quota, ReviewEvent, ReviewStatus, SeenPull, SeenRepo, Token,
};

use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{
        body_json, body_partial_json, body_string_contains, header, method, path, query_param,
    },
};

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn client(server: &MockServer) -> Client {
    Client::new(&server.uri(), Token::new("t0ken".into())).unwrap()
}

/// [`Client::summaries`] of one PR.
trait SummaryOf {
    async fn summary(&self, key: &PrKey, me: &str, with_files: bool) -> Result<PrFetch, ApiError>;
}

impl SummaryOf for Client {
    async fn summary(&self, key: &PrKey, me: &str, with_files: bool) -> Result<PrFetch, ApiError> {
        let ask = PrAsk {
            key: key.clone(),
            with_files,
        };
        self.summaries(&[ask], me).await?.pop().unwrap()
    }
}

fn key(repo: &str, number: u32) -> PrKey {
    PrKey {
        repo: RepoName::parse(repo).unwrap(),
        number,
    }
}

#[tokio::test]
async fn notifications_follow_pages_and_keep_pr_subjects() {
    let server = MockServer::start().await;
    let page2 = format!("{}/notifications?page=2", server.uri());
    Mock::given(method("GET"))
        .and(path("/notifications"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture("notifications_page2.json")))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/notifications"))
        .and(header("authorization", "Bearer t0ken"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(fixture("notifications_page1.json"))
                .insert_header("link", format!(r#"<{page2}>; rel="next""#).as_str())
                .insert_header("last-modified", "Sun, 20 Sep 2026 10:00:00 GMT")
                .insert_header("x-poll-interval", "90"),
        )
        .mount(&server)
        .await;

    let NotificationPoll::Changed {
        notifications,
        last_modified,
        poll_interval,
    } = client(&server).notifications(None).await.unwrap()
    else {
        panic!("expected new notifications");
    };
    assert_eq!(
        last_modified.as_deref(),
        Some("Sun, 20 Sep 2026 10:00:00 GMT")
    );
    assert_eq!(poll_interval, Some(Duration::from_secs(90)));
    let prs: Vec<_> = notifications.iter().map(|n| n.pr.clone()).collect();
    assert_eq!(
        prs,
        [Some(key("org/repo", 7)), None, Some(key("org/other", 3))]
    );
}

#[tokio::test]
async fn unchanged_notifications_are_not_modified() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/notifications"))
        .and(header("if-modified-since", "then"))
        .respond_with(ResponseTemplate::new(304).insert_header("x-poll-interval", "60"))
        .mount(&server)
        .await;
    let poll = client(&server).notifications(Some("then")).await.unwrap();
    assert!(matches!(
        poll,
        NotificationPoll::NotModified { poll_interval: Some(d) } if d == Duration::from_secs(60)
    ));
}

#[tokio::test]
async fn rate_limits_and_bad_tokens_are_distinguished() {
    let server = MockServer::start().await;
    Mock::given(path("/notifications"))
        .respond_with(ResponseTemplate::new(403).insert_header("retry-after", "12"))
        .mount(&server)
        .await;
    Mock::given(path("/graphql"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let c = client(&server);
    assert!(matches!(
        c.notifications(None).await,
        Err(ApiError::RateLimited { retry_after }) if retry_after == Duration::from_secs(12)
    ));
    assert!(matches!(
        c.viewer_login().await,
        Err(ApiError::Unauthorized)
    ));
}

#[tokio::test]
async fn graphql_rate_limit_error_is_recognized() {
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded" }]
        })))
        .mount(&server)
        .await;
    assert!(matches!(
        client(&server).viewer_login().await,
        Err(ApiError::RateLimited { .. })
    ));
}

#[tokio::test]
async fn count_reads_only_how_many_match() {
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .and(body_partial_json(json!({
            "variables": { "q": "is:open is:pr author:@me updated:<2026-09-09" }
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "search": { "issueCount": 9 } } })),
        )
        .mount(&server)
        .await;
    let count = client(&server)
        .count_prs("author:@me updated:<2026-09-09")
        .await
        .unwrap();
    assert_eq!(count, 9);
}

#[tokio::test]
async fn search_pages_through_results_and_skips_non_prs() {
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .and(body_partial_json(json!({ "variables": { "after": "c1" } })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "search": {
                "issueCount": 2,
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": [{ "number": 2, "repository": { "nameWithOwner": "org/b" } }]
            }}})),
        )
        .mount(&server)
        .await;
    Mock::given(path("/graphql"))
        .and(body_partial_json(json!({
            "variables": { "q": "is:open is:pr review-requested:@me" }
        })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "search": {
                "issueCount": 2,
                "pageInfo": { "hasNextPage": true, "endCursor": "c1" },
                "nodes": [{ "number": 1, "repository": { "nameWithOwner": "Org/A" } }, {}]
            }}})),
        )
        .mount(&server)
        .await;
    let keys = client(&server)
        .search_prs("review-requested:@me")
        .await
        .unwrap();
    assert_eq!(keys, [key("org/a", 1), key("org/b", 2)]);
}

#[tokio::test]
async fn a_capped_search_stops_after_its_pages_and_says_so() {
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .and(body_partial_json(json!({ "variables": { "after": "c1" } })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "search": {
                "issueCount": 3,
                "pageInfo": { "hasNextPage": true, "endCursor": "c2" },
                "nodes": [{ "number": 2, "repository": { "nameWithOwner": "org/b" } }]
            }}})),
        )
        .mount(&server)
        .await;
    Mock::given(path("/graphql"))
        .and(body_partial_json(json!({ "variables": { "after": null } })))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "search": {
                "issueCount": 3,
                "pageInfo": { "hasNextPage": true, "endCursor": "c1" },
                "nodes": [{ "number": 1, "repository": { "nameWithOwner": "org/a" } }]
            }}})),
        )
        .mount(&server)
        .await;
    let github = client(&server);
    let searched = github
        .search_prs_pages("review-requested:@me", NonZeroUsize::new(2))
        .await
        .unwrap();
    assert_eq!(searched.keys, [key("org/a", 1), key("org/b", 2)]);
    assert!(!searched.complete);
    let searched = github
        .search_prs_pages("review-requested:@me", NonZeroUsize::new(1))
        .await
        .unwrap();
    assert_eq!(searched.keys, [key("org/a", 1)]);
    assert!(!searched.complete);
}

#[tokio::test]
async fn a_search_past_githubs_result_cap_isnt_complete() {
    // GitHub stops returning results well short of what it counts.
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": { "search": {
                "issueCount": 1500,
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": [{ "number": 1, "repository": { "nameWithOwner": "org/a" } }]
            }}})),
        )
        .mount(&server)
        .await;
    let searched = client(&server)
        .search_prs_pages("review-requested:@me", None)
        .await
        .unwrap();
    assert_eq!(searched.keys, [key("org/a", 1)]);
    assert!(!searched.complete);
}

#[tokio::test]
async fn repo_counts_search_repositories() {
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .and(body_partial_json(json!({
            "variables": { "q": "user:org fork:true archived:false" }
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "search": { "repositoryCount": 214 } } })),
        )
        .mount(&server)
        .await;
    let count = client(&server)
        .count_repos("user:org fork:true archived:false")
        .await
        .unwrap();
    assert_eq!(count, 214);
}

/// A server answering for `pr.json`'s PR, its reactions follow-up and its
/// files.
async fn pr_server() -> MockServer {
    pr_server_answering(fixture("pr.json")).await
}

/// `pr`, an answer for one PR in the shape of `pr.json`, as the PR query
/// is answered: the PR under the alias `p0`, as are its errors' paths.
fn as_batch(mut pr: Value) -> Value {
    let repository = pr["data"]["repository"].take();
    pr["data"] = json!({ "p0": repository });
    if let Some(errors) = pr.get_mut("errors").and_then(Value::as_array_mut) {
        for error in errors {
            if let Some(first) = error["path"].get_mut(0) {
                *first = json!("p0");
            }
        }
    }
    pr
}

/// [`pr_server`], answering the PR query with `pr`, in `pr.json`'s shape.
async fn pr_server_answering(pr: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(json!({
            "variables": { "o0": "org", "n0": "repo", "k0": 7 }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(as_batch(pr)))
        .mount(&server)
        .await;
    mount_follow_ups(&server).await;
    server
}

/// What `pr.json`'s PR is asked for after the PR query, once each: its
/// reactions, its files and its required checks.
async fn mount_follow_ups(server: &MockServer) {
    let build = check_run(1, "build", Some("SUCCESS"), true);
    mount_checks(server, None, checks_answer(&[build], &["build"], None)).await;
    // Only your comment still waiting on Alice wants its reactions: in the
    // other thread she replied, and in the conversation only a bot spoke
    // after the comments you reacted to. A comment deleted since comes
    // back `null`, and doesn't fail the rest.
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(
            json!({ "variables": { "ids": ["RC_3"] } }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "nodes": [{
                "id": "RC_3",
                "reactions": { "nodes": [
                    { "createdAt": "2026-09-20T10:05:00Z", "user": { "login": "alice" } },
                    { "createdAt": "2026-09-20T10:06:00Z", "user": { "login": "Alice" } },
                    { "createdAt": "2026-09-20T10:07:00Z", "user": null }
                ] }
            }, null] },
            "errors": [{
                "type": "NOT_FOUND",
                "message": "Could not resolve to a node with the global id of 'RC_gone'"
            }]
        })))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/org/repo/pulls/7/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "filename": "src/retry.rs" },
            { "filename": "src/new.rs", "previous_filename": "src/old.rs" }
        ])))
        .mount(server)
        .await;
}

/// Has `found`, a PR as `pr.json` has it, pass its checks and be one that
/// GitHub would merge, so nothing asks which are required.
fn pass_checks(found: &mut Value) {
    found["mergeStateStatus"] = json!("CLEAN");
    found["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["state"] = json!("SUCCESS");
}

/// A run of the check `name`, as the required checks query has it, still
/// under way with no `conclusion`.
fn check_run(id: u64, name: &str, conclusion: Option<&str>, required: bool) -> Value {
    json!({
        "__typename": "CheckRun",
        // Past what a 32-bit integer holds, as GitHub's are.
        "databaseId": 160_000_000_000_u64 + id,
        "name": name,
        "status": if conclusion.is_some() { "COMPLETED" } else { "IN_PROGRESS" },
        "conclusion": conclusion,
        "isRequired": required,
        "checkSuite": {
            "id": format!("CS_{id}"),
            "app": { "databaseId": 15368 },
            "workflowRun": { "event": "pull_request", "workflow": { "id": "W_1" } },
        },
    })
}

/// A page of `checks` of `pr.json`'s PR, whose base asks for those `named`,
/// with the cursor of the page after it if there's one.
fn checks_answer(checks: &[Value], named: &[&str], next: Option<&str>) -> Value {
    json!({ "data": { "repository": { "pullRequest": {
        "headRefOid": "aaa111",
        "mergeStateStatus": "BLOCKED",
        "baseRef": {
            "refUpdateRule": { "requiredStatusCheckContexts": named },
            "rules": { "pageInfo": { "hasNextPage": false }, "nodes": [] },
        },
        "statusCheckRollup": { "contexts": {
            "pageInfo": { "hasNextPage": next.is_some(), "endCursor": next },
            "nodes": checks,
        } },
    } } } })
}

/// Answers the page of required checks after `after`, once.
async fn mount_checks(server: &MockServer, after: Option<&str>, answer: Value) {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("isRequired("))
        .and(body_partial_json(
            json!({ "variables": { "after": after } }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .expect(1)
        .mount(server)
        .await;
}

/// What's read of `pr.json`'s PR with its checks combined and its merge state
/// `checks` and `merge`, each of `pages` answering for its required ones in
/// turn.
async fn required_checks(
    checks: impl Into<Option<&str>>,
    merge: &str,
    pages: &[Value],
) -> PrSnapshot {
    let mut pr = fixture("pr.json");
    let found = &mut pr["data"]["repository"]["pullRequest"];
    found["mergeStateStatus"] = json!(merge);
    let rollup = checks.into().map(|state| json!({ "state": state }));
    found["commits"]["nodes"][0]["commit"]["statusCheckRollup"] = json!(rollup);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("fragment summary on"))
        .respond_with(ResponseTemplate::new(200).set_body_json(as_batch(pr)))
        .mount(&server)
        .await;
    let mut after: Option<String> = None;
    for page in pages {
        mount_checks(&server, after.as_deref(), page.clone()).await;
        let contexts = &page["data"]["repository"]["pullRequest"]["statusCheckRollup"]["contexts"];
        after = contexts["pageInfo"]["endCursor"].as_str().map(Into::into);
    }
    // Whatever else is asked for has nothing to say.
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("nodes(ids:"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": { "nodes": [] } })))
        .mount(&server)
        .await;
    let fetched = client(&server)
        .summary(&key("org/repo", 7), "me", false)
        .await
        .unwrap();
    open(fetched)
}

const PASSED: Option<RequiredChecks> = Some(RequiredChecks::Passed {
    optional_failing: false,
});
const ONLY_OPTIONAL_FAILING: Option<RequiredChecks> = Some(RequiredChecks::Passed {
    optional_failing: true,
});

#[tokio::test]
async fn checks_that_dont_all_pass_say_which_are_required() {
    let build = |conclusion| check_run(1, "build", conclusion, true);
    let flaky = |conclusion| check_run(2, "flaky", conclusion, false);
    let status = json!({
        "__typename": "StatusContext", "context": "cla", "state": "PENDING", "isRequired": true,
    });
    let failed = Some("FAILURE");
    let passed = Some("SUCCESS");
    for (checks, expected) in [
        (vec![build(passed), flaky(failed)], ONLY_OPTIONAL_FAILING),
        (vec![build(passed), flaky(None)], PASSED),
        (
            vec![build(failed), flaky(passed)],
            Some(RequiredChecks::Failing),
        ),
        (
            vec![build(None), flaky(failed)],
            Some(RequiredChecks::Pending),
        ),
        (vec![build(passed), status], Some(RequiredChecks::Pending)),
    ] {
        let page = checks_answer(&checks, &["build"], None);
        let snap = required_checks("FAILURE", "BLOCKED", &[page]).await;
        assert_eq!(snap.required_checks, expected, "{checks:?}");
        assert_eq!(snap.checks.as_deref(), Some("FAILURE"));
    }
    // None is required.
    let page = checks_answer(&[flaky(failed)], &[], None);
    let snap = required_checks("FAILURE", "UNSTABLE", &[page]).await;
    assert_eq!(snap.required_checks, None);
}

#[tokio::test]
async fn required_checks_are_only_asked_for_while_they_may_not_have_passed() {
    // Nothing answers a request for them here.
    let snap = required_checks("SUCCESS", "CLEAN", &[]).await;
    assert_eq!(snap.required_checks, None);
    // GitHub says some don't pass, whatever they say combined.
    let passed = check_run(1, "build", Some("SUCCESS"), true);
    let page = |named: &[&str]| checks_answer(std::slice::from_ref(&passed), named, None);
    let snap = required_checks("SUCCESS", "UNSTABLE", &[page(&["build"])]).await;
    assert_eq!(snap.required_checks, PASSED);
    // One that hasn't reported may be what blocks it, or a review.
    for (named, expected) in [
        (&["build"][..], PASSED),
        (&["build", "test"], Some(RequiredChecks::Pending)),
    ] {
        let snap = required_checks("SUCCESS", "BLOCKED", &[page(named)]).await;
        assert_eq!(snap.required_checks, expected, "{named:?}");
    }
}

/// With nothing reported there are no checks combined, and what blocks the PR
/// may be one its base requires.
#[tokio::test]
async fn a_blocked_pr_with_no_checks_yet_waits_for_its_required_ones() {
    for (named, expected) in [(&["build"][..], Some(RequiredChecks::Pending)), (&[], None)] {
        let mut page = checks_answer(&[], named, None);
        page["data"]["repository"]["pullRequest"]["statusCheckRollup"] = json!(null);
        let snap = required_checks(None, "BLOCKED", &[page]).await;
        assert_eq!(snap.checks, None);
        assert_eq!(snap.required_checks, expected, "{named:?}");
    }
    let snap = required_checks(None, "CLEAN", &[]).await;
    assert_eq!(snap.required_checks, None);
}

#[tokio::test]
async fn every_page_of_checks_is_read_before_the_required_ones_have_passed() {
    let first: Vec<Value> = (0..100)
        .map(|id| check_run(id, &format!("build {id}"), Some("SUCCESS"), true))
        .collect();
    let names: Vec<String> = (0..100).map(|id| format!("build {id}")).collect();
    let mut names: Vec<&str> = names.iter().map(String::as_str).collect();
    names.push("last");
    for (conclusion, expected) in [
        ("SUCCESS", PASSED),
        ("FAILURE", Some(RequiredChecks::Failing)),
    ] {
        let last = check_run(200, "last", Some(conclusion), true);
        let pages = [
            checks_answer(&first, &names, Some("c1")),
            checks_answer(&[last], &names, None),
        ];
        let snap = required_checks("FAILURE", "BLOCKED", &pages).await;
        assert_eq!(snap.required_checks, expected);
    }
    // An older suite's later run on another page than its first one, which
    // fails, with a newer suite's between them.
    let in_suite = |id, suite: &str, conclusion| {
        let mut run = check_run(id, "build", Some(conclusion), true);
        run["checkSuite"]["id"] = json!(suite);
        run
    };
    let pages = [
        checks_answer(&[in_suite(3, "b", "SUCCESS")], &["build"], Some("c1")),
        checks_answer(&[in_suite(1, "a", "FAILURE")], &["build"], Some("c2")),
        checks_answer(&[in_suite(5, "a", "SUCCESS")], &["build"], None),
    ];
    let snap = required_checks("FAILURE", "BLOCKED", &pages).await;
    assert_eq!(snap.required_checks, Some(RequiredChecks::Failing));
    // More pages than are read, each passing.
    let pages: Vec<Value> = (0..10)
        .map(|page| {
            let run = check_run(page, "build", Some("SUCCESS"), true);
            checks_answer(&[run], &["build"], Some(&format!("c{page}")))
        })
        .collect();
    let snap = required_checks("FAILURE", "CLEAN", &pages).await;
    assert_eq!(snap.required_checks, None);
}

#[tokio::test]
async fn required_checks_that_cant_be_told_are_left_unknown() {
    let good = checks_answer(
        &[
            check_run(1, "build", Some("SUCCESS"), true),
            check_run(2, "flaky", Some("FAILURE"), false),
        ],
        &["build"],
        None,
    );
    let with = |change: &dyn Fn(&mut Value)| {
        let mut answer = good.clone();
        change(&mut answer);
        answer
    };
    let error = |path: Value| json!([{ "type": "FORBIDDEN", "message": "no", "path": path }]);
    let pull = |answer: &mut Value, field: &str, value: Value| {
        answer["data"]["repository"]["pullRequest"][field] = value;
    };
    let moved = with(&|answer| pull(answer, "headRefOid", json!("ccc333")));
    let failed = with(&|answer| {
        answer["errors"] = error(json!(["repository", "pullRequest", "statusCheckRollup"]));
    });
    let missing = with(&|answer| {
        answer["data"]["repository"]["pullRequest"]["statusCheckRollup"]["contexts"]["nodes"][0] =
            json!(null);
    });
    let unlisted = with(&|answer| {
        answer["data"]["repository"]["pullRequest"]["statusCheckRollup"]["contexts"]["nodes"] =
            json!(null);
    });
    // As `unread`, with the rules there and only their list left out.
    let rules_unlisted = with(&|answer| {
        let pull = &mut answer["data"]["repository"]["pullRequest"];
        pull["baseRef"]["rules"]["nodes"] = json!(null);
        pull["mergeStateStatus"] = json!("UNSTABLE");
        let path = json!(["repository", "pullRequest", "baseRef", "rules", "nodes"]);
        answer["errors"] = error(path);
    });
    // The base's rules can't be read, so one that hasn't reported may be
    // missing.
    let unread = |answer: &mut Value| {
        pull(answer, "baseRef", json!(null));
        answer["errors"] = error(json!(["repository", "pullRequest", "baseRef", "rules"]));
    };
    for (what, answer, expected) in [
        ("as it is", good.clone(), ONLY_OPTIONAL_FAILING),
        ("the head moved", moved, None),
        ("an error", failed, None),
        ("a check left out", missing, None),
        ("every check left out", unlisted, None),
        (
            "the rules left out, and GitHub would merge it",
            rules_unlisted,
            ONLY_OPTIONAL_FAILING,
        ),
        ("rules not read", with(&unread), None),
        (
            "rules not read, and GitHub would merge it",
            with(&|answer| {
                unread(answer);
                pull(answer, "mergeStateStatus", json!("UNSTABLE"));
            }),
            ONLY_OPTIONAL_FAILING,
        ),
    ] {
        let snap = required_checks("FAILURE", "BLOCKED", &[answer]).await;
        assert_eq!(snap.required_checks, expected, "{what}");
    }
}

/// A PR whose required checks can't be read is still read, without them. Only
/// a rate limit or a rejected token fails it, and the PRs after it, as on any
/// follow-up.
#[tokio::test]
async fn a_failed_request_for_required_checks_leaves_only_them_out() {
    let answered = |body: &str| ResponseTemplate::new(200).set_body_string(body);
    let status = ResponseTemplate::new;
    for (what, answer, halts) in [
        ("a server error", status(500), false),
        ("not JSON", answered("<html>"), false),
        (
            "another shape",
            answered(r#"{ "data": { "repository": 1 } }"#),
            false,
        ),
        (
            "limited",
            status(403).insert_header("retry-after", "30"),
            true,
        ),
        (
            "limited, in an answer",
            answered(r#"{ "errors": [{ "type": "RATE_LIMITED", "message": "slow down" }] }"#),
            true,
        ),
        ("a rejected token", status(401), true),
    ] {
        let server = MockServer::start().await;
        let mut failing = brief(1, "OPEN");
        failing["pullRequest"]["commits"] =
            json!({ "nodes": [{ "commit": { "statusCheckRollup": { "state": "FAILURE" } } }] });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_string_contains("fragment summary on"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": { "p0": failing, "p1": brief(2, "OPEN") }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_string_contains("isRequired("))
            .respond_with(answer)
            .mount(&server)
            .await;
        let asks = [ask(1, false), ask(2, false)];
        let fetched = client(&server).summaries(&asks, "me").await.unwrap();
        for pr in &fetched {
            let halted = pr.as_ref().is_err_and(|err| err.halt().is_some());
            assert_eq!(halted, halts, "{what}: {pr:?}");
        }
        if !halts {
            let snap = open(fetched.into_iter().next().unwrap().unwrap());
            assert_eq!(snap.checks.as_deref(), Some("FAILURE"), "{what}");
            assert_eq!(snap.required_checks, None, "{what}");
        }
    }
}

/// A summary says whether you reacted to a comment, timed by the
/// comment, and fetches the reactions to your comments still waiting on
/// an answer afterwards, each login's latest once.
#[tokio::test]
async fn a_summary_says_whether_you_reacted_and_who_answered_you() {
    let server = pr_server().await;
    let snap = open(
        client(&server)
            .summary(&key("org/repo", 7), "me", true)
            .await
            .unwrap(),
    );
    let conversation = &snap.threads[0].comments;
    // Nobody but a bot spoke after, so when you reacted can't matter.
    assert_eq!(
        conversation[0].reacted_at.as_deref(),
        Some("2026-09-20T07:00:00Z")
    );
    assert!(!conversation[0].by_bot);
    assert!(conversation[0].reactions.is_empty());
    assert_eq!(
        conversation[1].reacted_at.as_deref(),
        Some("2026-09-20T07:30:00Z")
    );
    assert!(conversation[1].by_bot);
    // A review-thread comment of yours awaiting the author gets them
    // afterwards, each login's latest once.
    assert_eq!(
        snap.threads[2].comments[0].reactions,
        [Reaction {
            login: "alice".into(),
            at: "2026-09-20T10:06:00Z".into(),
        }]
    );
    let thread = &snap.threads[1].comments;
    assert!(thread[0].reactions.is_empty());
    assert_eq!(thread[0].reacted_at, None);
    // Without the reactions themselves, whether you reacted still counts.
    assert_eq!(
        thread[1].reacted_at.as_deref(),
        Some("2026-09-20T09:30:00Z")
    );
}

/// `pr.json`'s PR, where you reacted to each conversation comment, with
/// the second thread's reply edited; `answered`, Dave comments in the
/// conversation after them.
fn summary_of_pr(answered: bool) -> Value {
    let mut pr = fixture("pr.json");
    let found = &mut pr["data"]["repository"]["pullRequest"];
    pass_checks(found);
    let conversation = found["comments"]["nodes"].as_array_mut().unwrap();
    if answered {
        conversation.push(json!({
            "id": "IC_3",
            "author": { "login": "dave" },
            "createdAt": "2026-09-20T08:00:00Z",
            "reactionGroups": [{ "viewerHasReacted": false }],
        }));
    }
    found["reviewThreads"]["nodes"][0]["comments"]["nodes"][1]["lastEditedAt"] =
        json!("2026-09-20T09:45:00Z");
    as_batch(pr)
}

#[tokio::test]
async fn a_summary_has_edit_times_and_the_reactions_that_count_but_no_bodies() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("fragment summary on PullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(summary_of_pr(true)))
        .expect(1)
        .mount(&server)
        .await;
    // Your comment still waiting on Alice, then each conversation comment
    // you reacted to that someone answered after, whose reactions didn't
    // come with the summary.
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(
            json!({ "variables": { "ids": ["RC_3", "IC_1", "IC_2"] } }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "nodes": [
                { "id": "RC_3", "reactions": { "nodes": [
                    { "createdAt": "2026-09-20T10:06:00Z", "user": { "login": "alice" } }
                ] } },
                { "id": "IC_1", "reactions": { "nodes": [
                    { "createdAt": "2026-09-20T07:05:00Z", "user": { "login": "dave" } },
                    { "createdAt": "2026-09-20T07:10:00Z", "user": { "login": "ME" } }
                ] } },
                { "id": "IC_2", "reactions": { "nodes": [
                    { "createdAt": null, "user": { "login": "me" } }
                ] } }
            ] }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let asks = [PrAsk {
        key: key("org/repo", 7),
        with_files: false,
    }];
    let mut fetched = client(&server).summaries(&asks, "me").await.unwrap();
    let snap = open(fetched.pop().unwrap().unwrap());
    let comments = snap.threads.iter().flat_map(|t| &t.comments);
    assert!(comments.clone().all(|c| c.body.is_empty()), "{snap:#?}");
    assert!(snap.threads.iter().all(|t| t.diff_hunk.is_none()));
    let edited: Vec<_> = comments
        .filter_map(|c| Some((c.id.as_str(), c.edited_at.as_deref()?)))
        .collect();
    assert_eq!(edited, [("RC_2", "2026-09-20T09:45:00Z")]);
    // Your reactions in the conversation by their own time, or the
    // comment's where GitHub sent none; everyone's kept.
    let conversation = &snap.threads[0].comments;
    assert_eq!(
        conversation[0].reacted_at.as_deref(),
        Some("2026-09-20T07:10:00Z")
    );
    assert_eq!(conversation[0].reactions.len(), 2);
    assert_eq!(
        conversation[1].reacted_at.as_deref(),
        Some("2026-09-20T07:30:00Z")
    );
    assert_eq!(
        snap.threads[2].comments[0].reactions,
        [Reaction {
            login: "alice".into(),
            at: "2026-09-20T10:06:00Z".into(),
        }]
    );
}

/// A conversation comment you reacted to that nobody but you or a bot
/// answered after needs no reactions fetched: the time of your reaction
/// can't change what waits on you, so the comment's own stands in.
#[tokio::test]
async fn a_summary_fetches_no_reactions_whose_time_cant_matter() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("fragment summary on PullRequest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(summary_of_pr(false)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(
            json!({ "variables": { "ids": ["RC_3"] } }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "nodes": [{ "id": "RC_3", "reactions": { "nodes": [] } }] }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let asks = [PrAsk {
        key: key("org/repo", 7),
        with_files: false,
    }];
    let mut fetched = client(&server).summaries(&asks, "me").await.unwrap();
    let snap = open(fetched.pop().unwrap().unwrap());
    let reacted: Vec<_> = snap.threads[0]
        .comments
        .iter()
        .map(|c| c.reacted_at.as_deref())
        .collect();
    assert_eq!(
        reacted,
        [Some("2026-09-20T07:00:00Z"), Some("2026-09-20T07:30:00Z")]
    );
}

/// A comment in [`summary_of`]'s PR: its id, author, time and every
/// reaction to it, oldest first, as (login, time).
struct Said {
    id: &'static str,
    by: &'static str,
    at: &'static str,
    /// When its review was submitted, if GitHub says.
    published: Option<&'static str>,
    reactions: Vec<(String, String)>,
}

fn said(id: &'static str, by: &'static str, at: &'static str) -> Said {
    Said {
        id,
        by,
        at,
        published: None,
        reactions: Vec::new(),
    }
}

impl Said {
    fn reacted(mut self, by: &str, at: &str) -> Self {
        self.reactions.push((by.into(), at.into()));
        self
    }

    /// The last 20 reactions, as `reactions(last: 20)` answers.
    fn last_reactions(&self) -> Value {
        let skip = self.reactions.len().saturating_sub(20);
        let nodes: Vec<Value> = self.reactions[skip..]
            .iter()
            .map(|(by, at)| json!({ "createdAt": at, "user": { "login": by } }))
            .collect();
        json!({ "nodes": nodes })
    }

    /// As the summary query answers it: whether you reacted, but not who
    /// else did or when.
    fn as_json(&self) -> Value {
        let mine = self.reactions.iter().any(|(by, _)| by == "me");
        json!({
            "id": self.id,
            "author": { "__typename": "User", "login": self.by },
            "createdAt": self.at,
            "publishedAt": self.published,
            "reactionGroups": [{ "viewerHasReacted": mine }],
        })
    }
}

/// Answers `REACTIONS_QUERY` for whichever ids it's asked, from
/// `reactions`, and notes each id in `asked`.
struct Reactions {
    reactions: Vec<(&'static str, Value)>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl wiremock::Respond for Reactions {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let nodes: Vec<Value> = body["variables"]["ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| {
                let id = id.as_str().unwrap();
                self.asked.lock().unwrap().push(id.into());
                let (_, reactions) = self.reactions.iter().find(|(c, _)| id == *c).unwrap();
                json!({ "id": id, "reactions": reactions })
            })
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({ "data": { "nodes": nodes } }))
    }
}

/// The summary of `pr.json`'s PR by `author`, with `conversation` and one
/// review thread of `thread`, GitHub answering its reactions follow-up
/// for whichever comments it asks, with the ids it asked for.
async fn summary_of(
    author: &str,
    conversation: &[Said],
    thread: &[Said],
) -> (PrSnapshot, Vec<String>) {
    let mut pr = fixture("pr.json");
    let found = &mut pr["data"]["repository"]["pullRequest"];
    pass_checks(found);
    found["author"] = json!({ "login": author });
    found["comments"] = json!({
        "pageInfo": { "hasPreviousPage": false },
        "nodes": conversation.iter().map(Said::as_json).collect::<Vec<_>>(),
    });
    let mut review = found["reviewThreads"]["nodes"][1].clone();
    review["comments"] = json!({
        "pageInfo": { "hasPreviousPage": false },
        "nodes": thread.iter().map(Said::as_json).collect::<Vec<_>>(),
    });
    found["reviewThreads"] = json!({
        "pageInfo": { "hasPreviousPage": false },
        "nodes": [review],
    });
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("fragment summary on"))
        .respond_with(ResponseTemplate::new(200).set_body_json(as_batch(pr)))
        .mount(&server)
        .await;
    let reactions = conversation
        .iter()
        .chain(thread)
        .map(|c| (c.id, c.last_reactions()))
        .collect();
    let asked = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("nodes(ids:"))
        .respond_with(Reactions {
            reactions,
            asked: Arc::clone(&asked),
        })
        .mount(&server)
        .await;
    let summary = open(
        client(&server)
            .summary(&key("org/repo", 7), "me", false)
            .await
            .unwrap(),
    );
    let asked = asked.lock().unwrap().clone();
    (summary, asked)
}

/// What waits on whom: [`awaiting`]'s logins, and which threads wait on
/// you ([`is_unanswered`]), conversation first.
fn waits(pr: &PrSnapshot) -> (Vec<String>, Vec<bool>) {
    let mine = pr.is_authored_by("me");
    let author = (!mine).then_some(pr.author.as_str());
    let awaiting = awaiting(&pr.threads, "me", author)
        .into_iter()
        .map(|a| a.login)
        .collect();
    let reviews: Vec<ReviewFact<'_>> = pr
        .reviews
        .iter()
        .map(|r| ReviewFact {
            author: &r.author,
            state: r.state.as_str(),
            submitted_at: &r.submitted_at,
        })
        .collect();
    let approved_at = approved_at(&reviews, "me");
    let unanswered = pr
        .threads
        .iter()
        .map(|t| is_unanswered(t, "me", mine, approved_at))
        .collect();
    (awaiting, unanswered)
}

/// A summary, with the reactions it fetches after, says who waits on whom
/// as GitHub has it, on your PR and on someone else's: a reaction to your
/// comment that answers it and one that doesn't, your reaction to a
/// comment answered after, whose time decides, and your reaction outside
/// the last 20, which GitHub's reactions don't show, so the comment's
/// time stands in.
#[tokio::test]
async fn a_summary_says_who_waits_on_whom() {
    // Waits on Alice on her PR, and on Bob, who spoke last, on yours.
    for (author, awaited) in [("alice", "alice"), ("me", "bob")] {
        // Your comments, then a reaction to each from `by`.
        let reacted_to = |by: &str| {
            (
                vec![
                    said("IC_0", "bob", "2026-01-01T00:30:00Z"),
                    said("IC_1", "me", "2026-01-01T01:00:00Z").reacted(by, "2026-01-01T02:00:00Z"),
                ],
                vec![
                    said("RC_1", "me", "2026-01-01T03:00:00Z").reacted(by, "2026-01-01T04:00:00Z"),
                ],
            )
        };
        // Bob, then Carol; your reaction to Bob's comes at `at`, with
        // `others` more reactions after it.
        let react_to_bob = |at: &str, others: usize| {
            let mut bob = said("IC_1", "bob", "2026-01-01T00:30:00Z").reacted("me", at);
            for n in 0..others {
                bob = bob.reacted(&format!("fan{n}"), "2026-01-01T05:00:00Z");
            }
            (
                vec![
                    said("IC_0", "me", "2026-01-01T00:10:00Z"),
                    bob,
                    said("IC_2", "carol", "2026-01-01T01:00:00Z"),
                ],
                vec![said("RC_1", "me", "2026-01-01T03:00:00Z")],
            )
        };
        // Bob has the last word, and you reacted to it.
        let bob_last = (
            vec![
                said("IC_0", "me", "2026-01-01T00:10:00Z"),
                said("IC_1", "bob", "2026-01-01T00:30:00Z").reacted("me", "2026-01-01T02:00:00Z"),
            ],
            vec![said("RC_1", "me", "2026-01-01T03:00:00Z")],
        );
        // Your comment of 00:10 waits on Alice on her PR, who never spoke;
        // on yours nobody spoke before it.
        let after_bob: &[&str] = if author == "alice" { &["alice"] } else { &[] };
        // The ids the reactions follow-up asks for, on Alice's PR and on
        // yours: your comments that wait on someone, and those you reacted
        // to that others answered after.
        let asks = |on_alice: &'static [&'static str], on_mine: &'static [&'static str]| {
            if author == "alice" { on_alice } else { on_mine }
        };
        // Each case, with whom it waits on, whether the conversation and
        // the thread wait on you, and the ids it asks reactions for.
        let cases = [
            (
                "a reaction that answers",
                reacted_to(awaited),
                &[][..],
                false,
                asks(&["IC_1", "RC_1"], &["IC_1"]),
            ),
            (
                "a reaction that doesn't",
                reacted_to("carol"),
                &[awaited][..],
                false,
                asks(&["IC_1", "RC_1"], &["IC_1"]),
            ),
            (
                "yours after Carol's",
                react_to_bob("2026-01-01T02:00:00Z", 0),
                after_bob,
                false,
                asks(&["IC_0", "IC_1", "RC_1"], &["IC_1"]),
            ),
            (
                "yours before Carol's",
                react_to_bob("2026-01-01T00:40:00Z", 0),
                after_bob,
                true,
                asks(&["IC_0", "IC_1", "RC_1"], &["IC_1"]),
            ),
            (
                "yours outside the last 20",
                react_to_bob("2026-01-01T02:00:00Z", 20),
                after_bob,
                true,
                asks(&["IC_0", "IC_1", "RC_1"], &["IC_1"]),
            ),
            (
                "yours to the last word",
                bob_last,
                after_bob,
                false,
                asks(&["IC_0", "RC_1"], &[]),
            ),
        ];
        for (case, (conversation, thread), awaits, unanswered, asks) in cases {
            let (summary, mut asked) = summary_of(author, &conversation, &thread).await;
            let awaits: Vec<String> = awaits.iter().map(|&login| login.into()).collect();
            assert_eq!(
                waits(&summary),
                (awaits, vec![unanswered, false]),
                "{author}'s PR, {case}"
            );
            asked.sort();
            assert_eq!(asked, asks, "{author}'s PR, {case}: reactions asked");
        }
    }
}

/// A comment drafted before your last one and submitted after it waits on
/// you, until you react, which GitHub answers here without a time.
#[tokio::test]
async fn a_comment_counts_from_when_it_was_published() {
    let published = "2026-01-01T03:00:00Z";
    for (reacted, unanswered) in [(false, true), (true, false)] {
        let mut theirs = said("RC_1", "alice", "2026-01-01T01:00:00Z");
        theirs.published = Some(published);
        if reacted {
            theirs = theirs.reacted("me", "2026-01-01T04:00:00Z");
        }
        let thread = [theirs, said("RC_2", "me", "2026-01-01T02:00:00Z")];
        let (summary, _) = summary_of("alice", &[], &thread).await;
        let comments = &summary.threads[1].comments;
        assert_eq!(comments[0].published_at.as_deref(), Some(published));
        assert_eq!(comments[1].published_at, None);
        assert_eq!(waits(&summary).1, [false, unanswered], "{reacted}");
    }
}

#[tokio::test]
async fn pull_request_snapshot_includes_threads_reviews_and_files() {
    let server = pr_server().await;
    let snap = open(
        client(&server)
            .summary(&key("org/repo", 7), "me", true)
            .await
            .unwrap(),
    );
    assert_eq!(snap.author, "alice");
    assert_eq!(snap.body, "Retries flaky fetches.\n\nCloses #3.");
    assert_eq!(snap.head_sha, "aaa111");
    assert_eq!(snap.updated_at.as_deref(), Some("2026-09-20T08:00:00Z"));
    assert_eq!(snap.review_decision.as_deref(), Some("CHANGES_REQUESTED"));
    assert_eq!(snap.merge_state.as_deref(), Some("BLOCKED"));
    assert_eq!(snap.checks.as_deref(), Some("PENDING"));
    assert_eq!(snap.in_progress, None);
    assert!(
        snap.review_requested,
        "direct request for `Me` matches `me`"
    );
    assert_eq!(
        snap.requested_teams,
        [TeamRef::new("sanic-hq-dev", "sanic-speedsters")]
    );
    assert_eq!(snap.reviews[0].state, ReviewState::ChangesRequested);
    assert_eq!(snap.reviews[0].commit.as_deref(), Some("aaa111"));
    assert!(!snap.reviews[0].by_bot);
    // A GitHub App's review, by author type.
    assert!(snap.reviews[1].by_bot);
    assert_eq!(snap.reviews[2].author, "ghost");
    assert_eq!(snap.reviews[2].commit, None);
    assert_eq!(snap.threads[0].id, CONVERSATION_THREAD);
    assert_eq!(snap.threads[1].path.as_deref(), Some("src/retry.rs"));
    assert_eq!(snap.threads[1].comments[1].author, "alice");
    // Where it sits: its range on the head as fetched, and where it was
    // left, from its first comment.
    assert_eq!(
        snap.threads[1].place,
        Placement {
            start_line: Some(40),
            side: Some(Side::Right),
            head: Some("aaa111".into()),
            outdated: false,
            original_start_line: Some(36),
            original_line: Some(38),
            original_commit: Some("fff000".into()),
        }
    );
    assert_eq!(
        snap.threads[1].comments[0].url.as_deref(),
        Some("https://github.com/org/repo/pull/7#discussion_r1")
    );
    assert_eq!(
        snap.files.as_deref(),
        Some(
            &[
                "src/retry.rs".into(),
                "src/new.rs".into(),
                "src/old.rs".into()
            ][..]
        )
    );
}

/// Which of `pr`'s connections, answered as `pr.json`'s PR is, are
/// complete: the conversation's, the review threads', each thread's.
async fn completeness(pr: Value) -> (bool, bool, Vec<bool>) {
    let server = pr_server_answering(pr).await;
    let snap = open(
        client(&server)
            .summary(&key("org/repo", 7), "me", false)
            .await
            .unwrap(),
    );
    assert_eq!(snap.threads[0].id, CONVERSATION_THREAD);
    (
        snap.threads[0].complete,
        snap.threads_complete,
        snap.threads[1..].iter().map(|t| t.complete).collect(),
    )
}

#[tokio::test]
async fn a_connection_answered_whole_and_without_error_is_complete() {
    // `pr.json`'s review threads have older ones cut off; the rest came
    // whole.
    assert_eq!(
        completeness(fixture("pr.json")).await,
        (true, false, vec![true, true])
    );
}

#[tokio::test]
async fn an_answer_with_an_error_under_the_pr_has_nothing_complete() {
    // Not found, as a comment deleted mid-query, or on the stack: the PR
    // reads, but what it lists can't show what's gone.
    for (kind, at) in [("NOT_FOUND", "comments"), ("FORBIDDEN", "stackEntry")] {
        let mut pr = fixture("pr.json");
        pr["errors"] = json!([{
            "type": kind,
            "message": "no",
            "path": ["repository", "pullRequest", at]
        }]);
        assert_eq!(
            completeness(pr).await,
            (false, false, vec![false, false]),
            "{kind}"
        );
    }
}

#[tokio::test]
async fn pull_request_snapshot_has_your_pending_review_with_its_comments() {
    let mut pr = fixture("pr.json");
    // Only your own is ever visible; `pr.json` has none.
    assert_eq!(pr["data"]["repository"]["pullRequest"].get("pending"), None);
    pr["data"]["repository"]["pullRequest"]["pending"] = json!({ "nodes": [{
        "id": "PRR_9",
        "author": { "login": "Me" },
        "comments": {
            "pageInfo": { "hasPreviousPage": false },
            "nodes": [
                { "id": "PRRC_1", "path": "src/retry.rs", "line": 42, "startLine": 40,
                  "originalLine": 38, "body": "Can this loop forever?" },
                { "id": "PRRC_2", "path": "src/old.rs", "line": null, "startLine": null,
                  "originalLine": 7, "originalStartLine": 5, "outdated": true,
                  "body": "Outdated now." }
            ]
        }
    }] });
    let server = pr_server_answering(pr).await;
    let snap = open(
        client(&server)
            .summary(&key("org/repo", 7), "me", false)
            .await
            .unwrap(),
    );
    assert_eq!(
        snap.in_progress,
        Some(InProgressReview {
            id: "PRR_9".into(),
            comments: vec![
                InProgressComment {
                    id: "PRRC_1".into(),
                    path: "src/retry.rs".into(),
                    line: Some(42),
                    start_line: Some(40),
                    outdated: false,
                    body: "Can this loop forever?".into(),
                },
                // Off the head now: its line where it was left.
                InProgressComment {
                    id: "PRRC_2".into(),
                    path: "src/old.rs".into(),
                    line: Some(7),
                    start_line: Some(5),
                    outdated: true,
                    body: "Outdated now.".into(),
                },
            ],
        })
    );
}

#[tokio::test]
async fn my_teams_follow_pages() {
    let server = MockServer::start().await;
    let page2 = format!("{}/user/teams?page=2", server.uri());
    Mock::given(path("/user/teams"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "slug": "b", "organization": { "login": "Org" } }
        ])))
        .mount(&server)
        .await;
    Mock::given(path("/user/teams"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{ "slug": "a", "organization": { "login": "org" } }]))
                .insert_header("link", format!(r#"<{page2}>; rel="next""#).as_str()),
        )
        .mount(&server)
        .await;
    assert_eq!(
        client(&server).my_teams().await.unwrap(),
        [TeamRef::new("org", "a"), TeamRef::new("org", "b")]
    );
}

#[tokio::test]
async fn team_members_follow_pages_and_a_missing_team_is_none() {
    let server = MockServer::start().await;
    let members = "/orgs/org/teams/backend/members";
    let page2 = format!("{}{members}?page=2", server.uri());
    Mock::given(path(members))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "login": "Bob" }])))
        .mount(&server)
        .await;
    Mock::given(path(members))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{ "login": "alice" }]))
                .insert_header("link", format!(r#"<{page2}>; rel="next""#).as_str()),
        )
        .mount(&server)
        .await;
    Mock::given(path("/orgs/org/teams/gone/members"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let client = client(&server);
    assert_eq!(
        client
            .team_members(&TeamRef::new("org", "backend"))
            .await
            .unwrap(),
        Some(vec!["alice".to_owned(), "bob".to_owned()])
    );
    assert_eq!(
        client
            .team_members(&TeamRef::new("org", "gone"))
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn my_orgs_are_lowercased_logins() {
    let server = MockServer::start().await;
    Mock::given(path("/user/orgs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "login": "Sanic-HQ" }, { "login": "sanic-hq-dev" }
        ])))
        .mount(&server)
        .await;
    assert_eq!(
        client(&server).my_orgs().await.unwrap(),
        ["sanic-hq", "sanic-hq-dev"]
    );
}

#[tokio::test]
async fn a_stack_is_read_with_the_pull_request() {
    let mut pr = fixture("pr.json");
    pr["data"]["repository"]["pullRequest"]["stackEntry"] = json!({
        "position": 2,
        "stack": { "number": 4, "entries": { "totalCount": 2, "nodes": [
            { "position": 1, "pullRequest": { "number": 6 } },
            { "position": 2, "pullRequest": { "number": 7 } }
        ] } }
    });
    let server = pr_server_answering(pr).await;
    let snap = open(
        client(&server)
            .summary(&key("org/repo", 7), "me", false)
            .await
            .unwrap(),
    );
    let stack = snap.stack.unwrap();
    assert_eq!(
        (stack.place.number, stack.place.position, stack.place.size),
        (4, 2, 2)
    );
    assert_eq!(stack.members.len(), 2);
}

#[tokio::test]
async fn an_error_on_the_stack_leaves_the_pull_request_without_one() {
    let mut pr = fixture("pr.json");
    pr["data"]["repository"]["pullRequest"]["stackEntry"] = Value::Null;
    pr["errors"] = json!([{
        "type": "FORBIDDEN",
        "message": "Resource not accessible",
        "path": ["repository", "pullRequest", "stackEntry"]
    }]);
    let server = pr_server_answering(pr).await;
    let snap = open(
        client(&server)
            .summary(&key("org/repo", 7), "me", false)
            .await
            .unwrap(),
    );
    assert_eq!(snap.stack, None);
    assert_eq!(snap.title, "Add retries");
}

#[tokio::test]
async fn an_error_elsewhere_still_fails_the_pull_request() {
    let mut pr = fixture("pr.json");
    pr["errors"] = json!([{
        "type": "FORBIDDEN",
        "message": "Resource not accessible",
        "path": ["repository", "pullRequest", "reviews"]
    }]);
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(as_batch(pr)))
        .mount(&server)
        .await;
    let err = client(&server)
        .summary(&key("org/repo", 7), "me", false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Resource not accessible"), "{err}");
}

/// One PR of a brief batch, in the shape of GitHub's answer.
fn brief(number: u32, state: &str) -> Value {
    json!({ "pullRequest": {
        "number": number, "title": format!("PR {number}"), "body": "", "state": state,
        "url": format!("https://github.com/org/repo/pull/{number}"),
        "isDraft": false, "headRefOid": "h1", "baseRefOid": "b1",
        "updatedAt": "2026-09-20T10:00:00Z", "headRefName": "x", "baseRefName": "main",
        "author": { "login": "alice" }, "stackEntry": null,
        "reviewRequests": { "nodes": [] },
        "reviews": { "pageInfo": { "hasPreviousPage": false }, "nodes": [] }
    } })
}

#[tokio::test]
async fn only_public_reads_as_public_and_no_answer_as_none() {
    let server = MockServer::start().await;
    let answer = json!({
        "data": {
            "p0": { "nameWithOwner": "Org/Renamed", "visibility": "PUBLIC" },
            "p1": { "nameWithOwner": "org/r1", "visibility": "INTERNAL" },
            "p2": { "nameWithOwner": "org/r2", "visibility": "PRIVATE" },
            "p3": { "nameWithOwner": "org/r3", "visibility": "SOMETHING_NEW" },
            "p4": null,
            "p5": { "nameWithOwner": "jane_acme/own", "visibility": "PRIVATE" },
        },
        "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a Repository",
                     "path": ["p4"] }]
    });
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let c = client(&server);
    let managed = RepoName::new("jane_acme", "own");
    let repos: Vec<_> = (0..5)
        .map(|i| RepoName::new("org", &format!("r{i}")))
        .chain([managed.clone()])
        .collect();
    let seen = |name, visibility| {
        let repo = RepoName::new("org", name);
        Some(SeenRepo { repo, visibility })
    };
    assert_eq!(
        c.repo_visibilities(&repos).await.unwrap(),
        [
            seen("renamed", Visibility::Public),
            seen("r1", Visibility::Private),
            seen("r2", Visibility::Private),
            seen("r3", Visibility::Private),
            None,
            Some(SeenRepo {
                repo: managed,
                visibility: Visibility::Private
            })
        ]
    );
    let requests = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["variables"]["n4"], "r4");
    assert!(!body["query"].as_str().unwrap().contains("r4"));

    // An error that names none of them is on all of them, and one that isn't
    // about access says nothing of the repository it names.
    for (data, error) in [
        (Value::Null, json!({ "message": "boom" })),
        (
            json!({ "p0": null }),
            json!({ "message": "timed out", "path": ["p0"] }),
        ),
    ] {
        let answer = json!({ "data": data, "errors": [error] });
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        assert!(c.repo_visibilities(&repos[..1]).await.is_err());
    }
}

#[tokio::test]
async fn code_is_searched_within_its_scopes_and_fragments_come_with_it() {
    let server = MockServer::start().await;
    let c = client(&server);
    let text = CodeText::new("spin dash", None, Some("rs"), None).unwrap();
    let rings = RepoName::new("sanic", "rings");
    let scopes = [
        CodeScope::Repo(rings.clone()),
        CodeScope::Owner("tails".into()),
    ];
    let sha = "a".repeat(40);
    Mock::given(method("GET"))
        .and(path("/search/code"))
        .and(query_param("q", "spin dash extension:rs repo:sanic/rings user:tails"))
        .and(query_param("page", "2"))
        .and(header("accept", "application/vnd.github.text-match+json"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "code_search")
                .insert_header("x-ratelimit-limit", "10")
                .insert_header("x-ratelimit-remaining", "9")
                .insert_header("x-ratelimit-used", "1")
                .insert_header("x-ratelimit-reset", "1800000000")
                .set_body_json(json!({
                    "total_count": 41, "incomplete_results": true, "items": [
                        {
                            "name": "lib.rs", "path": "src/lib.rs", "sha": "b10b", "score": 1.0,
                            "url": "https://api.github.com/x",
                            "html_url": format!("https://github.com/Sanic/Rings/blob/{sha}/src/lib.rs"),
                            "repository": { "full_name": "Sanic/Rings", "private": true },
                            "text_matches": [
                                { "object_type": "FileContent", "property": "path",
                                  "fragment": "src/lib.rs", "matches": [] },
                                { "object_type": "FileContent", "property": "content",
                                  "fragment": "fn spin_dash()", "matches": [] }
                            ]
                        },
                        {
                            "name": "x", "path": "x", "html_url": "https://github.com/x",
                            "repository": { "full_name": "not one" }
                        }
                    ]
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let page = c.search_code(&text, &scopes, 2).await.unwrap().unwrap();
    let hit = |repo, path: &str, commit, fragments| CodeHit {
        repo,
        path: path.into(),
        commit,
        fragments,
    };
    assert_eq!(
        page,
        CodePage {
            hits: vec![
                hit(
                    Some(rings),
                    "src/lib.rs",
                    Some(sha),
                    vec!["fn spin_dash()".into()]
                ),
                hit(None, "x", None, vec![]),
            ],
            total: 41,
            incomplete: true,
        }
    );
    assert_eq!(c.budget().quota(CODE_SEARCH).unwrap().remaining, 9);

    // Without scopes it would be all of GitHub.
    assert!(c.search_code(&text, &[], 2).await.is_err());
    // A query GitHub won't take isn't a failure, and anything else is.
    for (page, status) in [(3, 422), (4, 503), (5, 400)] {
        Mock::given(path("/search/code"))
            .and(query_param("page", page.to_string()))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
    }
    assert_eq!(c.search_code(&text, &scopes, 3).await.unwrap(), None);
    assert!(c.search_code(&text, &scopes, 4).await.is_err());
    assert_eq!(c.search_code(&text, &scopes, 5).await.unwrap(), None);
}

#[tokio::test]
async fn an_owners_public_repositories_are_only_those_said_to_be() {
    let server = MockServer::start().await;
    let c = client(&server);
    let answer = |answer: Value| {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .up_to_n_times(1)
            .mount(&server)
    };
    answer(json!({ "data": { "repositoryOwner": { "repositories": {
        "nodes": [
            { "nameWithOwner": "Sanic/Rings", "visibility": "PUBLIC" },
            null,
            { "nameWithOwner": "sanic/emeralds", "visibility": "INTERNAL" }
        ],
        "pageInfo": { "hasNextPage": true }
    } } } }))
    .await;
    let found = c.public_repos("sanic").await.unwrap();
    assert_eq!(found.repos, [RepoName::new("sanic", "rings")]);
    assert!(found.more);
    answer(json!({ "data": { "repositoryOwner": null } })).await;
    assert_eq!(
        c.public_repos("nobody").await.unwrap(),
        PublicRepos::default()
    );
    answer(json!({ "data": null, "errors": [{ "message": "timed out" }] })).await;
    assert!(c.public_repos("sanic").await.is_err());
}

#[tokio::test]
async fn a_prs_head_is_read_without_a_word_of_its_fork() {
    let server = MockServer::start().await;
    let c = client(&server);
    let of = key("org/r1", 3);
    let answer = |answer: Value| {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .up_to_n_times(1)
            .mount(&server)
    };
    let pull = |state: &str, author: Value| {
        json!({ "data": { "repository": {
            "nameWithOwner": "Org/Renamed", "visibility": "INTERNAL",
            "defaultBranchRef": { "target": { "oid": "t1" } },
            "pullRequest": {
                "state": state, "title": "Spin", "author": author,
                "baseRefName": "main", "headRefOid": "h1", "baseRefOid": "b1"
            }
        } } })
    };
    for (said, state) in [
        ("OPEN", PullState::Open),
        ("MERGED", PullState::Merged),
        ("CLOSED", PullState::Closed),
        ("SOMETHING_NEW", PullState::Closed),
    ] {
        answer(pull(said, json!({ "login": "tails" }))).await;
        let seen = c.pull_head(&of).await.unwrap().unwrap();
        assert_eq!(
            seen,
            SeenPull {
                repo: SeenRepo {
                    repo: RepoName::new("org", "renamed"),
                    visibility: Visibility::Private,
                },
                trunk_sha: Some("t1".into()),
                state,
                title: "Spin".into(),
                author: Some("tails".into()),
                base_branch: "main".into(),
                head_sha: "h1".into(),
                base_sha: "b1".into(),
            }
        );
    }
    let requests = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(
        body["variables"],
        json!({ "owner": "org", "name": "r1", "number": 3 })
    );
    // A fork can be private though the PR isn't, so it's never asked about.
    let query = body["query"].as_str().unwrap();
    for word in ["headRepository", "headRefName", "headRef "] {
        assert!(!query.contains(word), "{query}");
    }

    answer(pull("OPEN", Value::Null)).await;
    assert_eq!(c.pull_head(&of).await.unwrap().unwrap().author, None);
    // Neither a repository nor a PR the token can't see is there.
    for (data, path) in [
        (json!({ "repository": null }), json!(["repository"])),
        (
            json!({ "repository": { "nameWithOwner": "org/r1", "visibility": "PUBLIC",
                                    "defaultBranchRef": null, "pullRequest": null } }),
            json!(["repository", "pullRequest"]),
        ),
    ] {
        let error = json!({ "type": "NOT_FOUND", "message": "Could not resolve", "path": path });
        answer(json!({ "data": data, "errors": [error] })).await;
        assert_eq!(c.pull_head(&of).await.unwrap(), None);
    }
    answer(json!({ "data": null, "errors": [{ "message": "timed out" }] })).await;
    assert!(c.pull_head(&of).await.is_err());
}

#[tokio::test]
async fn pr_briefs_reads_a_mixed_batch() {
    let server = MockServer::start().await;
    let answer = json!({
        "data": {
            "p0": brief(1, "OPEN"),
            "p1": brief(2, "MERGED"),
            "p2": brief(3, "CLOSED"),
            "p3": null,
            "p4": { "pullRequest": null },
        },
        "errors": [
            { "type": "NOT_FOUND", "message": "Could not resolve to a Repository",
              "path": ["p3"] },
            { "type": "NOT_FOUND", "message": "Could not resolve to a PullRequest",
              "path": ["p4", "pullRequest"] },
        ]
    });
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .expect(1)
        .mount(&server)
        .await;
    let keys: Vec<PrKey> = (1..=5).map(|n| key("org/repo", n)).collect();
    let fetched = client(&server).pr_briefs(&keys, "me").await.unwrap();
    assert_eq!(fetched.len(), 5);
    let PrFetch::Open(open) = &fetched[0] else {
        panic!("{:?}", fetched[0]);
    };
    // A brief has no files and no conversation, and says who wrote it.
    assert_eq!(
        (open.title.as_str(), open.author.as_str()),
        ("PR 1", "alice")
    );
    assert_eq!(open.files, None);
    assert!(open.threads[0].comments.is_empty());
    assert!(matches!(&fetched[1], PrFetch::Closed { merged: true, .. }));
    assert!(matches!(&fetched[2], PrFetch::Closed { merged: false, .. }));
    assert_eq!(fetched[3], PrFetch::NotVisible);
    assert_eq!(fetched[4], PrFetch::NotVisible);

    // The keys travel as variables, and the text carries none of them.
    let requests = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["variables"]["o0"], "org");
    assert_eq!(body["variables"]["n4"], "repo");
    assert_eq!(body["variables"]["k2"], 3);
    let query = body["query"].as_str().unwrap();
    assert!(
        !query.contains("org/repo") && !query.contains("\"org\""),
        "{query}"
    );
}

#[tokio::test]
async fn pr_briefs_reads_a_pr_past_an_error_on_its_stack_and_names_one_that_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "p0": brief(1, "OPEN"), "p1": brief(2, "OPEN") },
            "errors": [{ "type": "FORBIDDEN", "message": "no stacks for you",
                         "path": ["p0", "pullRequest", "stackEntry"] }]
        })))
        .mount(&server)
        .await;
    let c = client(&server);
    let fetched = c
        .pr_briefs(&[key("org/repo", 1), key("org/repo", 2)], "me")
        .await
        .unwrap();
    assert_eq!(open(fetched[0].clone()).stack, None);

    server.reset().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "p0": brief(1, "OPEN"), "p1": null },
            "errors": [{ "type": "FORBIDDEN", "message": "Resource not accessible",
                         "path": ["p1", "pullRequest", "reviews"] }]
        })))
        .mount(&server)
        .await;
    let err = c
        .pr_briefs(&[key("org/repo", 1), key("org/repo", 2)], "me")
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("https://github.com/org/repo/pull/2"),
        "{text}"
    );
    assert!(text.contains("Resource not accessible"), "{text}");
}

#[tokio::test]
async fn pr_briefs_stops_on_a_rate_limit_and_on_an_answer_that_doesnt_match() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded" }]
        })))
        .mount(&server)
        .await;
    let c = client(&server);
    assert!(matches!(
        c.pr_briefs(&[key("org/repo", 1)], "me").await,
        Err(ApiError::RateLimited { .. })
    ));

    // An alias nobody asked for, and one that's missing, are errors.
    for data in [
        json!({ "p0": brief(1, "OPEN"), "p7": brief(2, "OPEN") }),
        json!({ "p1": brief(1, "OPEN") }),
    ] {
        server.reset().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": data })))
            .mount(&server)
            .await;
        assert!(matches!(
            c.pr_briefs(&[key("org/repo", 1)], "me").await,
            Err(ApiError::Other(_))
        ));
    }
}

#[tokio::test]
async fn pr_briefs_refuses_more_than_max() {
    let server = MockServer::start().await;
    let keys: Vec<PrKey> = (1..=26).map(|n| key("org/repo", n)).collect();
    let err = client(&server).pr_briefs(&keys, "me").await.unwrap_err();
    assert!(matches!(err, ApiError::Other(_)));
    // Nothing was sent, and none is for an empty batch.
    assert!(
        client(&server)
            .pr_briefs(&[], "me")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(sanic_github::MAX_BRIEFS, 25);
}

fn ask(number: u32, with_files: bool) -> PrAsk {
    PrAsk {
        key: key("org/repo", number),
        with_files,
    }
}

#[tokio::test]
async fn summaries_read_a_mixed_batch_each_as_alone() {
    // `pr.json`'s PR alone, with its files and reactions.
    let alone = client(&pr_server().await)
        .summary(&key("org/repo", 7), "me", true)
        .await
        .unwrap();

    let server = MockServer::start().await;
    let full = fixture("pr.json")["data"]["repository"].clone();
    let answer = json!({
        "data": {
            "p0": full,
            "p1": brief(8, "MERGED"),
            "p2": null,
            "p3": { "pullRequest": null },
            "p4": brief(11, "OPEN"),
        },
        "errors": [
            { "type": "NOT_FOUND", "message": "Could not resolve to a Repository",
              "path": ["p2"] },
            { "type": "FORBIDDEN", "message": "Resource not accessible",
              "path": ["p3", "pullRequest", "reviews"] },
        ]
    });
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(
            json!({ "variables": { "k0": 7, "k4": 11 } }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .expect(1)
        .mount(&server)
        .await;
    // Only `pr.json`'s PR has a comment waiting on a reaction, and the
    // merged one asks for files but, closed, gets none.
    mount_follow_ups(&server).await;

    let asks = [
        ask(7, true),
        ask(8, true),
        ask(9, false),
        ask(10, false),
        ask(11, false),
    ];
    let mut fetched = client(&server).summaries(&asks, "me").await.unwrap();
    assert_eq!(fetched.len(), 5);
    let last = fetched.pop().unwrap().unwrap();
    let forbidden = fetched.pop().unwrap().unwrap_err();
    let fetched: Vec<PrFetch> = fetched.into_iter().map(Result::unwrap).collect();
    assert_eq!(fetched[0], alone);
    assert!(matches!(&fetched[1], PrFetch::Closed { merged: true, .. }));
    assert_eq!(fetched[2], PrFetch::NotVisible);
    // One PR's error is its own, and names it.
    let text = forbidden.to_string();
    assert!(
        text.contains("https://github.com/org/repo/pull/10") && text.contains("not accessible"),
        "{text}"
    );
    assert_eq!(open(last).title, "PR 11");
}

#[tokio::test]
async fn a_rate_limited_follow_up_stops_the_prs_after_it() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "p0": brief(1, "OPEN"),
                "p1": brief(2, "OPEN"),
                "p2": brief(3, "CLOSED"),
                "p3": brief(4, "OPEN"),
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/org/repo/pulls/2/files"))
        .respond_with(ResponseTemplate::new(403).insert_header("retry-after", "30"))
        .expect(1)
        .mount(&server)
        .await;
    let asks = [ask(1, false), ask(2, true), ask(3, true), ask(4, true)];
    let fetched = client(&server).summaries(&asks, "me").await.unwrap();
    assert_eq!(open(fetched[0].as_ref().unwrap().clone()).title, "PR 1");
    let limited = |r: &Result<PrFetch, ApiError>| matches!(r, Err(ApiError::RateLimited { retry_after }) if retry_after.as_secs() == 30);
    assert!(limited(&fetched[1]), "{:?}", fetched[1]);
    // A closed PR needs nothing more, and the one after asks for nothing.
    assert!(matches!(
        &fetched[2],
        Ok(PrFetch::Closed { merged: false, .. })
    ));
    assert!(limited(&fetched[3]), "{:?}", fetched[3]);
}

#[tokio::test]
async fn a_pr_batch_fails_whole_when_its_answer_cant_be_told_apart() {
    let server = MockServer::start().await;
    let c = client(&server);
    // Too many to ask for, and none, send nothing.
    let asks: Vec<PrAsk> = (1..=11).map(|n| ask(n, false)).collect();
    assert!(matches!(
        c.summaries(&asks, "me").await,
        Err(ApiError::Other(_))
    ));
    assert!(c.summaries(&[], "me").await.unwrap().is_empty());
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(sanic_github::MAX_SUMMARIES, 10);

    // An error on no PR in particular, a timeout say, fails them all.
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": null,
            "errors": [{ "message": "Something went wrong while executing your query. This may be the result of a timeout" }]
        })))
        .mount(&server)
        .await;
    let err = c
        .summaries(&[ask(1, false), ask(2, false)], "me")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timeout"), "{err}");
}

fn open(fetched: PrFetch) -> PrSnapshot {
    let PrFetch::Open(snapshot) = fetched else {
        panic!("not open: {fetched:?}");
    };
    *snapshot
}

async fn closed_pr_fetch(state: &str) -> PrFetch {
    let server = MockServer::start().await;
    let mut pr = fixture("pr.json");
    pr["data"]["repository"]["pullRequest"]["state"] = json!(state);
    // Only the GraphQL query is mounted, so a files request would fail.
    Mock::given(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(as_batch(pr)))
        .mount(&server)
        .await;
    client(&server)
        .summary(&key("org/repo", 7), "me", true)
        .await
        .unwrap()
}

#[tokio::test]
async fn merged_pull_request_is_closed_and_merged() {
    let PrFetch::Closed { merged, snapshot } = closed_pr_fetch("MERGED").await else {
        panic!("not closed");
    };
    assert!(merged);
    assert_eq!(
        snapshot.title,
        fixture("pr.json")["data"]["repository"]["pullRequest"]["title"]
    );
    assert_eq!(snapshot.head_sha, "aaa111");
    assert_eq!(snapshot.files, None);
}

#[tokio::test]
async fn closed_pull_request_is_closed_not_merged() {
    let PrFetch::Closed { merged, .. } = closed_pr_fetch("CLOSED").await else {
        panic!("not closed");
    };
    assert!(!merged);
}

#[tokio::test]
async fn missing_pull_request_is_not_visible() {
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "p0": null },
            "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a Repository",
                         "path": ["p0"] }]
        })))
        .mount(&server)
        .await;
    let fetched = client(&server)
        .summary(&key("org/gone", 1), "me", false)
        .await
        .unwrap();
    assert_eq!(fetched, PrFetch::NotVisible);
}

/// A PR fetched alone owns every error and a missing answer, as when it
/// had a query of its own; in a batch they fail the request.
#[tokio::test]
async fn alone_a_pathless_not_found_or_no_data_is_not_visible() {
    for answer in [
        json!({ "data": null, "errors": [
            { "type": "NOT_FOUND", "message": "Could not resolve to a Repository" }
        ] }),
        json!({ "data": null }),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/graphql"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer.clone()))
            .mount(&server)
            .await;
        let c = client(&server);
        assert_eq!(
            c.summary(&key("org/gone", 1), "me", false).await.unwrap(),
            PrFetch::NotVisible,
            "{answer}"
        );
        assert!(matches!(
            c.summaries(&[ask(1, false), ask(2, false)], "me").await,
            Err(ApiError::Other(_))
        ));
    }

    // Alone, any other error naming nothing is the PR's own.
    let server = MockServer::start().await;
    Mock::given(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": null,
            "errors": [{ "type": "FORBIDDEN", "message": "Resource not accessible" }]
        })))
        .mount(&server)
        .await;
    let err = client(&server)
        .summary(&key("org/repo", 7), "me", false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Resource not accessible"), "{err}");
}

fn new_review() -> NewReview {
    NewReview {
        commit_id: "h1".into(),
        body: "Looks fine.".into(),
        event: ReviewEvent::RequestChanges,
        comments: vec![
            NewComment {
                path: "src/lib.rs".into(),
                body: "off by one?".into(),
                line: 4,
                side: Side::Right,
                start_line: None,
                start_side: None,
            },
            NewComment {
                path: "src/old.rs".into(),
                body: "why remove this?".into(),
                line: 9,
                side: Side::Left,
                start_line: Some(7),
                start_side: Some(Side::Left),
            },
        ],
    }
}

fn replies() -> Vec<NewReply> {
    ["PRRT_1", "PRRT_2"]
        .into_iter()
        .map(|thread| NewReply {
            thread_id: thread.into(),
            body: format!("agreed, in {thread}"),
        })
        .collect()
}

/// GitHub creating `new_review()` pending, as review `PRR_80`.
async fn pending_review(server: &MockServer) {
    let mut body = serde_json::to_value(new_review()).unwrap();
    body.as_object_mut().unwrap().remove("event");
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .and(body_json(body))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": 80,
            "node_id": "PRR_80",
            "html_url": "https://github.com/org/repo/pull/7#pullrequestreview-80",
            "state": "PENDING",
        })))
        .expect(1)
        .mount(server)
        .await;
}

/// A GraphQL mutation named `name`, with `variables`, answered `data`.
fn mutation(name: &str, variables: &Value) -> wiremock::MockBuilder {
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains(name))
        .and(body_partial_json(json!({ "variables": variables })))
}

fn ok(data: &Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
}

#[tokio::test]
async fn a_review_is_created_pending_without_its_verdict() {
    let server = MockServer::start().await;
    pending_review(&server).await;
    let pending = client(&server)
        .create_pending_review(&key("org/repo", 7), &new_review())
        .await
        .unwrap();
    assert_eq!(pending.node_id, "PRR_80");
    assert_eq!(
        pending.html_url,
        "https://github.com/org/repo/pull/7#pullrequestreview-80"
    );
}

#[tokio::test]
async fn a_rejected_review_says_why_and_is_not_retried() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/repos/org/repo/pulls/7/reviews"))
        .and(header("authorization", "Bearer t0ken"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "message": "Unprocessable Entity",
            "errors": ["Line could not be resolved"],
        })))
        .expect(1)
        .mount(&server)
        .await;

    let err = client(&server)
        .create_pending_review(&key("org/repo", 7), &new_review())
        .await
        .unwrap_err();
    let ApiError::Other(report) = err else {
        panic!("expected a plain failure, got {err}");
    };
    let message = format!("{report:?}");
    assert!(message.contains("422"), "{message}");
    assert!(message.contains("Line could not be resolved"), "{message}");
}

#[tokio::test]
async fn replies_then_the_submit_go_to_the_pending_review() {
    let server = MockServer::start().await;
    for reply in replies() {
        mutation(
            "addPullRequestReviewThreadReply",
            &json!({ "review": "PRR_80", "thread": reply.thread_id, "body": reply.body }),
        )
        .respond_with(ok(
            &json!({ "addPullRequestReviewThreadReply": { "comment": { "id": "C" } } }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    }
    mutation(
        "submitPullRequestReview",
        &json!({ "review": "PRR_80", "event": "REQUEST_CHANGES", "body": "Looks fine." }),
    )
    .respond_with(ok(
        &json!({ "submitPullRequestReview": { "pullRequestReview": { "id": "PRR_80" } } }),
    ))
    .expect(1)
    .mount(&server)
    .await;
    mutation("deletePullRequestReview", &json!({ "review": "PRR_80" }))
        .respond_with(ok(
            &json!({ "deletePullRequestReview": { "clientMutationId": null } }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let github = client(&server);
    let pr = key("org/repo", 7);
    for reply in replies() {
        github.add_reply(&pr, "PRR_80", &reply).await.unwrap();
    }
    github
        .submit_review(&pr, "PRR_80", &new_review())
        .await
        .unwrap();
    github.delete_review(&pr, "PRR_80").await.unwrap();
    // In the order sent, as the preview shows them.
    let steps: Vec<String> = new_review()
        .steps(&pr, &replies())
        .into_iter()
        .map(|s| s.endpoint)
        .collect();
    assert_eq!(
        steps,
        [
            "POST /repos/org/repo/pulls/7/reviews",
            "GraphQL addPullRequestReviewThreadReply, with",
            "GraphQL addPullRequestReviewThreadReply, with",
            "GraphQL submitPullRequestReview, with",
        ]
    );
}

#[tokio::test]
async fn a_graphql_error_fails_the_write() {
    let server = MockServer::start().await;
    mutation("addPullRequestReviewThreadReply", &json!({}))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": null,
            "errors": [{ "message": "Could not resolve to a node with the global id of 'PRRT_2'" }],
        })))
        .expect(1)
        .mount(&server)
        .await;
    let err = client(&server)
        .add_reply(&key("org/repo", 7), "PRR_80", &replies()[1])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("PRRT_2"), "{err}");
}

#[tokio::test]
async fn a_review_is_found_pending_submitted_or_gone() {
    let server = MockServer::start().await;
    for (id, answer) in [
        (
            "PRR_1",
            json!({ "data": { "node": { "state": "PENDING" } } }),
        ),
        (
            "PRR_2",
            json!({ "data": { "node": { "state": "COMMENTED" } } }),
        ),
        (
            "PRR_3",
            json!({
                "data": { "node": null },
                "errors": [{ "type": "NOT_FOUND", "message": "Could not resolve to a node" }],
            }),
        ),
    ] {
        mutation("node(id: $review)", &json!({ "review": id }))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
    }
    let github = client(&server);
    let state = async |id| github.review_state(&key("org/repo", 7), id).await.unwrap();
    assert_eq!(state("PRR_1").await, ReviewStatus::Pending);
    assert_eq!(state("PRR_2").await, ReviewStatus::Submitted);
    assert_eq!(state("PRR_3").await, ReviewStatus::Gone);
}

#[tokio::test]
async fn a_reaction_is_a_thumbs_up_on_the_comment() {
    let server = MockServer::start().await;
    mutation("THUMBS_UP", &json!({ "subject": "PRRC_9" }))
        .and(body_string_contains("addReaction"))
        .respond_with(ok(
            &json!({ "addReaction": { "reaction": { "content": "THUMBS_UP" } } }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    client(&server)
        .add_reaction(&NewReaction {
            comment_id: "PRRC_9".into(),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn your_thumbs_up_is_found_among_the_comments_reactions() {
    let server = MockServer::start().await;
    for (id, groups) in [
        (
            "PRRC_1",
            json!([{ "content": "THUMBS_UP", "viewerHasReacted": true }]),
        ),
        (
            "PRRC_2",
            json!([
                { "content": "THUMBS_UP", "viewerHasReacted": false },
                { "content": "HEART", "viewerHasReacted": true },
            ]),
        ),
    ] {
        mutation("reactionGroups", &json!({ "subject": id }))
            .respond_with(ok(&json!({ "node": { "reactionGroups": groups } })))
            .mount(&server)
            .await;
    }
    let github = client(&server);
    let has = async |id: &str| {
        github
            .has_thumbs_up(&NewReaction {
                comment_id: id.into(),
            })
            .await
            .unwrap()
    };
    assert!(has("PRRC_1").await);
    assert!(!has("PRRC_2").await);
}

#[tokio::test]
async fn a_posted_reviews_comments_leave_out_its_replies() {
    let server = MockServer::start().await;
    let comment = |id: &str, body: &str, reply_to: Value| json!({ "id": id, "path": "src/lib.rs", "body": body, "replyTo": reply_to });
    mutation(
        "PullRequestReview { comments",
        &json!({ "review": "PRR_5" }),
    )
    .respond_with(ok(&json!({ "node": { "comments": { "nodes": [
            comment("PRRC_1", "Why `m`?", Value::Null),
            comment("PRRC_2", "Agreed.", json!({ "id": "PRRC_0" })),
        ] } } })))
    .expect(1)
    .mount(&server)
    .await;
    let comments = client(&server)
        .review_comments(&key("org/repo", 7), "PRR_5")
        .await
        .unwrap();
    assert_eq!(
        comments,
        [PostedComment {
            id: "PRRC_1".into(),
            path: "src/lib.rs".into(),
            body: "Why `m`?".into(),
        }]
    );
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|&id| id.to_owned()).collect()
}

/// A server answering a bodies query for exactly `ids` and `starts` with
/// `answer`; any other request goes unanswered.
async fn bodies_server(ids: &[&str], starts: &[&str], answer: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("bodies: nodes(ids: $ids)"))
        .and(body_partial_json(
            json!({ "variables": { "ids": ids, "starts": starts } }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .mount(&server)
        .await;
    server
}

const NOT_FOUND: &str = "Could not resolve to a node";
const SAML: &str = "Resource protected by organization SAML enforcement.";

#[tokio::test]
async fn comment_bodies_answer_each_id_by_itself() {
    let bodies = ["C1", "C2", "C3", "C4", "C5", "C6", "C7"];
    let starts = ["C1", "C2", "C9"];
    let server = bodies_server(
        &bodies,
        &starts,
        json!({
            "data": {
                "bodies": [
                    { "id": "C1", "body": "first", "lastEditedAt": null },
                    null,
                    null,
                    { "id": "C4", "body": "fixed", "lastEditedAt": "2026-03-02T00:00:00Z" },
                    null,
                    { "id": "C6", "body": null, "lastEditedAt": null },
                    { "id": "C7" },
                ],
                "hunks": [
                    { "id": "C1", "diffHunk": "@@ -1 +1 @@" },
                    null,
                    { "id": "C9" },
                ],
            },
            "errors": [
                { "type": "NOT_FOUND", "path": ["bodies", 1], "message": NOT_FOUND },
                { "type": "FORBIDDEN", "path": ["bodies", 2], "message": SAML },
                { "type": "NOT_FOUND", "path": ["bodies", 4], "message": NOT_FOUND },
                { "type": "FORBIDDEN", "path": ["bodies", 4], "message": SAML },
                { "path": ["bodies", 5, "body"], "message": "body timed out" },
                { "type": "NOT_FOUND", "path": ["hunks", 1], "message": NOT_FOUND },
            ],
        }),
    )
    .await;
    let answer = client(&server)
        .comment_bodies(&ids(&bodies), &ids(&starts))
        .await
        .unwrap();
    assert_eq!(answer.failed_whole, None);
    let failed = |message: &str| BodyFetch::Failed(message.into());
    assert_eq!(
        answer.bodies,
        vec![
            (
                "C1".into(),
                BodyFetch::Body {
                    body: "first".into(),
                    edited_at: None
                }
            ),
            ("C2".into(), BodyFetch::NotFound),
            ("C3".into(), failed(SAML)),
            (
                "C4".into(),
                BodyFetch::Body {
                    body: "fixed".into(),
                    edited_at: Some("2026-03-02T00:00:00Z".into())
                }
            ),
            // Not found beside another error isn't only not found.
            ("C5".into(), failed(&format!("{NOT_FOUND}; {SAML}"))),
            // An error beneath an entry fails it, whatever data came.
            ("C6".into(), failed("body timed out")),
            ("C7".into(), failed("not a comment")),
        ]
    );
    assert_eq!(
        answer.hunks,
        vec![
            ("C1".into(), HunkFetch::Hunk("@@ -1 +1 @@".into())),
            ("C2".into(), HunkFetch::NotFound),
            (
                "C9".into(),
                HunkFetch::Failed("not a review comment".into())
            ),
        ]
    );
}

#[tokio::test]
async fn no_data_answers_the_ids_with_errors_and_fails_the_rest() {
    let server = bodies_server(
        &["C1", "C2"],
        &[],
        json!({
            "data": null,
            "errors": [{ "type": "NOT_FOUND", "path": ["bodies", 0], "message": NOT_FOUND }],
        }),
    )
    .await;
    let answer = client(&server)
        .comment_bodies(&ids(&["C1", "C2"]), &[])
        .await
        .unwrap();
    assert_eq!(answer.failed_whole, None);
    assert_eq!(
        answer.bodies,
        vec![
            ("C1".into(), BodyFetch::NotFound),
            (
                "C2".into(),
                BodyFetch::Failed("GitHub left it out of its answer".into())
            ),
        ]
    );
}

#[tokio::test]
async fn an_error_naming_no_id_answers_none() {
    let message = "Something went wrong while executing your query.";
    let answer = json!({
        "data": {
            "bodies": [{ "id": "C1", "body": "first", "lastEditedAt": null }, null],
            "hunks": [{ "id": "C1", "diffHunk": "@@ -1 +1 @@" }],
        },
        "errors": [{ "message": message }],
    });
    let server = bodies_server(&["C1", "C2"], &["C1"], answer).await;
    let whole = client(&server)
        .comment_bodies(&ids(&["C1", "C2"]), &ids(&["C1"]))
        .await
        .unwrap();
    assert_eq!(whole.failed_whole.as_deref(), Some(message));
    assert!(whole.bodies.is_empty() && whole.hunks.is_empty());

    // A path past the end of its list names no id either.
    let server = bodies_server(
        &["C1", "C2"],
        &[],
        json!({
            "data": { "bodies": [null, null], "hunks": [] },
            "errors": [{ "type": "NOT_FOUND", "path": ["bodies", 9], "message": NOT_FOUND }],
        }),
    )
    .await;
    let past = client(&server)
        .comment_bodies(&ids(&["C1", "C2"]), &[])
        .await
        .unwrap();
    assert_eq!(past.failed_whole.as_deref(), Some(NOT_FOUND));
    assert!(past.bodies.is_empty());

    // A request for one id answers it failed, which counts.
    let server = bodies_server(
        &[],
        &["C1"],
        json!({ "data": null, "errors": [{ "message": message }] }),
    )
    .await;
    let alone = client(&server)
        .comment_bodies(&[], &ids(&["C1"]))
        .await
        .unwrap();
    assert_eq!(alone.failed_whole.as_deref(), Some(message));
    assert_eq!(
        alone.hunks,
        vec![("C1".into(), HunkFetch::Failed(message.into()))]
    );
}

#[tokio::test]
async fn a_rate_limited_bodies_query_fails_nothing() {
    let server = bodies_server(
        &["C1"],
        &[],
        json!({
            "data": null,
            "errors": [{ "type": "RATE_LIMITED", "message": "API rate limit exceeded" }],
        }),
    )
    .await;
    let err = client(&server)
        .comment_bodies(&ids(&["C1"]), &[])
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::RateLimited { .. }), "{err:?}");
}

#[tokio::test]
async fn comment_bodies_refuse_too_many_ids_and_skip_none() {
    let server = MockServer::start().await;
    let client = client(&server);
    let many: Vec<String> = (0..=MAX_BODIES).map(|i| format!("C{i}")).collect();
    assert!(client.comment_bodies(&many, &[]).await.is_err());
    assert!(client.comment_bodies(&[], &many).await.is_err());
    let none = client.comment_bodies(&[], &[]).await.unwrap();
    assert!(none.bodies.is_empty() && none.hunks.is_empty());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn every_answer_records_the_budget_for_every_clone() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "graphql")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "4990")
                .insert_header("x-ratelimit-used", "10")
                .insert_header("x-ratelimit-reset", "1800000000")
                .set_body_json(json!({ "data": { "viewer": { "login": "me" } } })),
        )
        .mount(&server)
        .await;
    let client = client(&server);
    assert_eq!(client.budget().quota("graphql"), None);
    client.clone().viewer_login().await.unwrap();
    assert_eq!(
        client.budget().quota("graphql"),
        Some(Quota {
            limit: 5000,
            remaining: 4990,
            used: 10,
            reset: 1_800_000_000,
        })
    );
    assert_eq!(client.budget().quota("core"), None);
}
