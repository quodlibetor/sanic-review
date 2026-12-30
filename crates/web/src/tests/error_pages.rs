//! What a browser shows when a request fails, and what everything that
//! reads the answer itself still gets.

use axum::http::{Method, request::Builder};

use super::*;

/// What Chrome says it accepts when it's about to show the answer.
const NAVIGATION: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
const TOKEN_WORDS: &str = "missing or wrong CSRF token; reload the dashboard and try again";

fn visiting(req: Builder) -> Builder {
    req.header(header::ACCEPT, NAVIGATION)
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
}

fn request(method: Method, uri: &str) -> Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, HOST)
}

impl Fixture {
    /// Opens `uri` as a link or a typed address does.
    async fn visit(&self, uri: &str) -> Reply {
        let req = visiting(request(Method::GET, uri)).header("sec-fetch-site", "same-origin");
        self.send(req.body(Body::empty()).unwrap()).await
    }

    /// Posts a plain form, as the browser does without the script.
    async fn submit(&self, uri: &str, fields: &[(&str, &str)]) -> Reply {
        let token = self.token();
        let mut fields = fields.to_vec();
        fields.push(("csrf", &token));
        self.send(visiting(form(uri)).body(encode(&fields)).unwrap())
            .await
    }

    /// Takes a table away, so whatever reads it fails.
    fn without_table(&self, table: &str) {
        rusqlite::Connection::open(self.data.path().join("state.db"))
            .unwrap()
            .execute_batch(&format!(
                "PRAGMA foreign_keys = OFF; ALTER TABLE {table} RENAME TO {table}_gone"
            ))
            .unwrap();
    }
}

/// Checks `reply` is a whole error page with the guard's headers and no
/// script, and, but for the Review this PR form, no token.
fn is_page(f: &Fixture, reply: &Reply, status: StatusCode, heading: &str) {
    let body = &reply.body;
    assert_eq!(reply.status, status, "{body}");
    assert!(body.contains(&format!("<h1>{heading}</h1>")), "{body}");
    assert_eq!(
        reply.headers[header::CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(
        reply.headers.get_all(header::CONTENT_TYPE).iter().count(),
        1
    );
    guarded(reply);
    for href in ["/", "/queue", "/groups"] {
        assert!(body.contains(&format!(r#"<a href="{href}">"#)), "{body}");
    }
    assert!(!body.contains("<script"), "{body}");
    assert!(!body.contains("style="), "{body}");
    assert_eq!(
        body.contains(&f.token()),
        body.contains("Review this PR"),
        "{body}"
    );
}

fn guarded(reply: &Reply) {
    let csp = reply.headers[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.starts_with("default-src 'none'"), "{csp}");
    assert_eq!(reply.headers[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(reply.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
}

fn links_to(reply: &Reply, href: &str, name: &str) {
    let link = format!(r#"<a href="{href}">Back to {name}</a>"#);
    assert!(reply.body.contains(&link), "{link}: {}", reply.body);
}

#[tokio::test]
async fn an_unknown_address_says_so_and_escapes_it() {
    let f = fixture(false).await;
    let reply = f.visit("/no/such'place\"&amp;").await;
    is_page(&f, &reply, StatusCode::NOT_FOUND, "No page here");
    let tried = "<code>/no/such'place&quot;&amp;amp;</code>";
    assert!(reply.body.contains(tried), "{}", reply.body);
}

#[tokio::test]
async fn an_untracked_pr_offers_review_any_pr_and_does_nothing_by_itself() {
    let f = fixture(false).await;
    let reply = f.visit("/pr/org/repo/99").await;
    let heading = "This PR isn't on your lists";
    is_page(&f, &reply, StatusCode::NOT_FOUND, heading);
    let body = &reply.body;
    let url = "https://github.com/org/repo/pull/99";
    assert!(body.contains(&format!(r#"href="{url}""#)), "{body}");
    assert!(body.contains(r#"<form method="post" action="/review-any">"#));
    assert_eq!(hidden_value(body, "pr"), url);
    assert_eq!(hidden_value(body, "csrf"), f.token());
    // Not the start by hand that Add and review now asks for.
    assert_eq!(body.matches("name=").count(), 3, "{body}");
    assert!(f.serve.tracked.lock().unwrap().is_empty());
    assert!(f.serve.started.lock().unwrap().is_empty());
    assert!(f.serve.refreshed.lock().unwrap().is_empty());

    // The button is the top bar's post, refusals included.
    let reply = f.submit("/review-any", &[("pr", url)]).await;
    is_page(
        &f,
        &reply,
        StatusCode::CONFLICT,
        "The dashboard refused that",
    );
    assert!(reply.body.contains("not visible with your token"));
    assert_eq!(*f.serve.tracked.lock().unwrap(), [key(99)]);
    assert!(f.serve.started.lock().unwrap().is_empty());

    // A managed user's login has an `_`, and the box takes it.
    let reply = f.visit("/pr/jane_acme/repo/7").await;
    is_page(&f, &reply, StatusCode::NOT_FOUND, heading);
    let url = "https://github.com/jane_acme/repo/pull/7";
    assert_eq!(hidden_value(&reply.body, "pr"), url);
    assert!(!reply.body.contains("It can't be added from here"));
    let reply = f.submit("/review-any", &[("pr", url)]).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
    let managed = PrKey {
        repo: RepoName::new("jane_acme", "repo"),
        number: 7,
    };
    assert_eq!(*f.serve.tracked.lock().unwrap(), [key(99), managed]);
    assert!(f.serve.started.lock().unwrap().is_empty());

    // What the box would refuse gets no button that would fail.
    let long = format!("/pr/org/{}/7", "r".repeat(101));
    for (uri, unadded) in [("/pr/org/repo/0", false), (long.as_str(), true)] {
        let reply = f.visit(uri).await;
        is_page(&f, &reply, StatusCode::NOT_FOUND, heading);
        assert!(!reply.body.contains("Review this PR"), "{uri}");
        let said = reply.body.contains("It can't be added from here");
        assert_eq!(said, unadded, "{uri}: {}", reply.body);
    }
    let reply = f.visit(&long).await;
    let github = format!(
        r#"href="https://github.com/org/{}/pull/7""#,
        "r".repeat(101)
    );
    assert!(reply.body.contains(&github), "{}", reply.body);
}

#[tokio::test]
async fn a_missing_run_draft_or_group_is_named_with_a_way_back() {
    let f = fixture(false).await;
    let reply = f.visit("/pr/org/repo/7/runs/999/output").await;
    is_page(&f, &reply, StatusCode::NOT_FOUND, "Not found");
    assert!(reply.body.contains("no such run"), "{}", reply.body);
    links_to(&reply, "/pr/org/repo/7", "org/repo#7");

    let reply = f
        .submit("/drafts/999/revise", &[("instruction", "shorter")])
        .await;
    is_page(&f, &reply, StatusCode::NOT_FOUND, "Not found");
    assert!(reply.body.contains("no draft 999"), "{}", reply.body);

    let reply = f.visit("/groups/999").await;
    is_page(&f, &reply, StatusCode::NOT_FOUND, "Not found");
    assert!(reply.body.contains("no group 999"), "{}", reply.body);
    assert!(!reply.body.contains("Back to"), "{}", reply.body);
}

#[tokio::test]
async fn a_malformed_address_says_what_it_should_look_like() {
    let f = fixture(false).await;
    for (uri, example) in [
        ("/pr/a/b/xyz", "/pr/owner/repo/123"),
        ("/a/b/pull/xyz", "/pr/owner/repo/123"),
        ("/a/b/pull/xyz/files", "/pr/owner/repo/123"),
        (
            "/pr/org/repo/7/runs/x/output",
            "/pr/owner/repo/123/runs/45/output",
        ),
        ("/groups/x", "/groups/12"),
        ("/groups/undo", "/groups/12"),
        ("/queue/x/cancel", "/queue/45/cancel"),
    ] {
        let reply = f.visit(uri).await;
        is_page(
            &f,
            &reply,
            StatusCode::BAD_REQUEST,
            "This address is malformed",
        );
        let looks = format!("looks like <code>{example}</code>");
        assert!(reply.body.contains(&looks), "{uri}: {}", reply.body);
    }
    let reply = f.visit("/pr/org/repo/7?run=&amp").await;
    is_page(
        &f,
        &reply,
        StatusCode::BAD_REQUEST,
        "This address is malformed",
    );
    assert!(reply.body.contains("/pr/org/repo/7?run=&amp;amp"));
    links_to(&reply, "/pr/org/repo/7", "org/repo#7");
}

#[tokio::test]
async fn what_an_address_decodes_to_is_escaped() {
    let f = fixture(false).await;
    for uri in ["/pr/a/b/%3Cscript%3E", "/pr/a/%3Cscript%3E/1"] {
        let reply = f.visit(uri).await;
        assert!(reply.status.is_client_error(), "{uri}");
        assert!(
            reply.body.contains("&lt;script&gt;"),
            "{uri}: {}",
            reply.body
        );
        assert!(!reply.body.contains("<script"), "{uri}: {}", reply.body);
    }
}

#[tokio::test]
async fn a_form_that_doesnt_parse_says_nothing_was_done() {
    let f = fixture(false).await;
    let reply = f.submit("/pr/org/repo/7/effort", &[]).await;
    is_page(
        &f,
        &reply,
        StatusCode::UNPROCESSABLE_ENTITY,
        "The dashboard couldn't read that form",
    );
    assert!(reply.body.contains("Nothing was done."), "{}", reply.body);
    links_to(&reply, "/pr/org/repo/7", "org/repo#7");
}

#[tokio::test]
async fn a_post_only_address_opened_links_where_its_form_is() {
    let f = fixture(false).await;
    let draft = f.drafts[0];
    let label = {
        let mut store = f.store();
        let name = sanic_core::label::LabelName::parse("chaos-emeralds").unwrap();
        let kind = sanic_store::LabelKind::Review;
        store.create_or_reuse_label(&name, None, kind).unwrap().0
    };
    for (uri, back) in [
        ("/review-any".into(), None),
        (
            "/pr/org/repo/7/archive".into(),
            Some(("/pr/org/repo/7".into(), "org/repo#7")),
        ),
        (
            format!("/drafts/{draft}/edit"),
            Some((
                format!("/pr/org/repo/7?run={}#draft-{draft}", f.run),
                "org/repo#7",
            )),
        ),
        (
            format!("/groups/{label}/clear-finished"),
            Some((format!("/groups/{label}"), "the group chaos-emeralds")),
        ),
        (
            "/intake/preview".into(),
            Some(("/intake".into(), "Paste a batch")),
        ),
        (
            "/settings/confirm-local-actions".into(),
            Some(("/settings".into(), "the settings")),
        ),
    ] {
        let reply = f.visit(&uri).await;
        is_page(
            &f,
            &reply,
            StatusCode::METHOD_NOT_ALLOWED,
            "This address only takes a form",
        );
        assert_eq!(reply.headers[header::ALLOW], "POST", "{uri}");
        match back {
            Some((href, name)) => links_to(&reply, &href, name),
            None => assert!(!reply.body.contains("Back to"), "{}", reply.body),
        }
    }
    let reply = f.submit("/queue", &[]).await;
    is_page(
        &f,
        &reply,
        StatusCode::METHOD_NOT_ALLOWED,
        "This address doesn't take a form",
    );
    assert_eq!(reply.headers[header::ALLOW], "GET,HEAD");
}

#[tokio::test]
async fn a_stale_token_says_nothing_was_done_and_how_to_retry() {
    let f = fixture(false).await;
    for fields in [vec![], vec![("csrf", "0123")]] {
        let req = visiting(form("/pr/org/repo/8/review-now"));
        let reply = f.send(req.body(encode(&fields)).unwrap()).await;
        is_page(&f, &reply, StatusCode::FORBIDDEN, "Nothing was done");
        assert!(reply.body.contains("Reload the page"), "{}", reply.body);
        assert!(!reply.body.contains("<form"), "{}", reply.body);
        links_to(&reply, "/pr/org/repo/8", "org/repo#8");
    }
    assert!(f.serve.started.lock().unwrap().is_empty());
    // The script and htmx renew the token on the bare words.
    let bare = form("/presence").header(header::ACCEPT, "*/*");
    let htmx = visiting(form("/drafts/1/edit")).header("hx-request", "true");
    for req in [bare, htmx] {
        let reply = f.send(req.body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert_eq!(reply.body, TOKEN_WORDS);
        guarded(&reply);
    }
}

#[tokio::test]
async fn a_refusal_gives_the_reason_and_the_way_back() {
    let f = fixture(false).await;
    let save = "/pr/org/repo/8/ignore";
    let reply = f.submit(save, &[("pattern", "["), ("profile", "")]).await;
    is_page(
        &f,
        &reply,
        StatusCode::CONFLICT,
        "The dashboard refused that",
    );
    assert!(reply.body.contains("not a valid pattern"));
    links_to(&reply, "/pr/org/repo/8", "org/repo#8");
}

#[tokio::test]
async fn a_failure_offers_another_try_only_for_a_page() {
    let f = fixture(false).await;
    f.without_table("drafts");
    let heading = "Something broke in the dashboard";
    let reply = f.visit("/pr/org/repo/7?view=files&run=1").await;
    is_page(&f, &reply, StatusCode::INTERNAL_SERVER_ERROR, heading);
    assert!(reply.body.contains(r#"<pre class="error">"#));
    assert!(reply.body.contains("no such table"), "{}", reply.body);
    let again = r#"href="/pr/org/repo/7?view=files&amp;run=1">Try again</a>"#;
    assert!(reply.body.contains(again), "{}", reply.body);

    // The store is also what a draft's way back is read from.
    let reply = f.submit("/drafts/1/revise", &[("instruction", "x")]).await;
    is_page(&f, &reply, StatusCode::INTERNAL_SERVER_ERROR, heading);
    assert!(!reply.body.contains("Try again"), "{}", reply.body);
    assert!(reply.body.contains("may have done some or all"));
}

#[tokio::test]
async fn a_github_path_goes_to_the_prs_page_and_nowhere_else() {
    let f = fixture(false).await;
    for uri in [
        "/org/repo/pull/7",
        "/org/repo/pull/7/",
        "/org/repo/pull/7/files",
        "/org/repo/pull/7/commits/abc?diff=split",
        "/org/repo/pull/7///evil.example",
    ] {
        let reply = f.visit(uri).await;
        assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT, "{uri}");
        assert_eq!(reply.headers[header::LOCATION], "/pr/org/repo/7", "{uri}");
    }
    for uri in [
        "//evil.example/pull/7",
        "/%2Fevil.example/repo/pull/7",
        "/../repo/pull/7",
        "/org/%0d%0aSet-Cookie:x/pull/7",
        "/org/re%20po/pull/7",
        "/org/repo/pull/-7",
        "/org/repo/pull/99999999999",
        "/org/repo/pull/0",
        "/org/repo/pull/0/files",
    ] {
        let reply = f.visit(uri).await;
        assert!(reply.status.is_client_error(), "{uri}: {}", reply.status);
        assert!(!reply.headers.contains_key(header::LOCATION), "{uri}");
        assert!(!reply.headers.contains_key("set-cookie"), "{uri}");
    }
    let reply = f.visit("/org/repo/pull/0").await;
    is_page(&f, &reply, StatusCode::NOT_FOUND, "Not found");
    assert!(reply.body.contains("GitHub numbers them from 1"));
    // A managed user's login.
    let reply = f.visit("/jane_acme/repo/pull/7").await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(reply.headers[header::LOCATION], "/pr/jane_acme/repo/7");
}

#[tokio::test]
async fn other_sites_and_hosts_get_bare_words() {
    let f = fixture(false).await;
    let token = f.token();
    let body = || encode(&[("csrf", &token)]);
    let post = |site: &str, origin: &str, host: &str| {
        visiting(Request::post("/no/such"))
            .header(header::HOST, host)
            .header(header::ORIGIN, origin)
            .header("sec-fetch-site", site)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body())
            .unwrap()
    };
    let own = format!("http://{HOST}");
    let mut refused = vec![
        post("cross-site", "https://evil.example", HOST),
        post("same-origin", "https://evil.example", HOST),
        post("same-origin", &own, "evil.example"),
    ];
    for uri in ["/no/such", "/pr/org/repo/99", "/review-any"] {
        let req = visiting(Request::get(uri)).header(header::HOST, "evil.example:7117");
        refused.push(req.body(Body::empty()).unwrap());
    }
    for req in refused {
        let reply = f.send(req).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN);
        assert_eq!(
            reply.headers[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert!(!reply.body.contains(['<', '/']), "{}", reply.body);
        assert!(!reply.body.contains(&token));
        guarded(&reply);
    }
    // A link on another site to an address that fails is only a link.
    let req = visiting(request(Method::GET, "/pr/org/repo/99"));
    let req = req.header("sec-fetch-site", "cross-site");
    let reply = f.send(req.body(Body::empty()).unwrap()).await;
    assert!(reply.body.contains("Another site sent you here"));
    assert!(!reply.body.contains(&token));
}

/// `app.js` reads an error answer's `h1` and `pre.error`, or the whole body
/// of one without a heading, into its notices, and `fetch` accepts anything.
#[tokio::test]
async fn what_reads_the_answer_itself_gets_the_short_one() {
    let f = fixture(false).await;
    let short = |heading: &'static str, why: &'static str| {
        move |body: &str| {
            assert!(body.contains(heading), "{body}");
            assert!(body.contains(why), "{body}");
            assert_eq!(body.matches("<pre").count(), 1, "{body}");
            assert!(!body.contains("failure"), "{body}");
        }
    };
    let untracked = short(
        "<h1>Not Found</h1>",
        r#"<pre class="error">https://github.com/org/repo/pull/99 isn't tracked</pre>"#,
    );
    let refused = short(
        "<h1>Conflict</h1>",
        r#"<pre class="error">https://github.com/org/repo/pull/99 is closed, merged, or not visible with your token</pre>"#,
    );
    let token = f.token();
    let post = || form("/review-any").header("x-csrf-token", &token);
    let review = || encode(&[("pr", "org/repo#99")]);

    let fetches = [
        // The script's fetch, with and without Sec-Fetch-*.
        vec![(header::ACCEPT.as_str(), "*/*")],
        vec![(header::ACCEPT.as_str(), "*/*"), ("sec-fetch-mode", "cors")],
        vec![
            ("hx-request", "true"),
            (header::ACCEPT.as_str(), "text/html, */*"),
        ],
    ];
    for headers in &fetches {
        let with = |mut req: Builder| {
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            req
        };
        let get = |uri: &str| with(request(Method::GET, uri)).body(Body::empty()).unwrap();
        let reply = f.send(get("/pr/org/repo/99")).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        untracked(&reply.body);
        let reply = f.send(with(post()).body(review()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::CONFLICT);
        refused(&reply.body);
        // The router's and the extractors' answers are as axum has them.
        assert_eq!(f.send(get("/no/such")).await.body, "");
        let reply = f.send(get("/review-any")).await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(reply.body, "");
        let reply = f.send(get("/pr/a/b/xyz")).await;
        assert!(reply.body.starts_with("Invalid URL: "), "{}", reply.body);
    }
    // A fetch that asks for HTML by name is still a fetch, but a browser
    // that sends no Sec-Fetch-* is taken at its word.
    let html = || request(Method::GET, "/pr/org/repo/99").header(header::ACCEPT, NAVIGATION);
    let fetch = html().header("sec-fetch-mode", "cors");
    let reply = f.send(fetch.body(Body::empty()).unwrap()).await;
    untracked(&reply.body);
    let reply = f.send(html().body(Body::empty()).unwrap()).await;
    let heading = "This PR isn't on your lists";
    is_page(&f, &reply, StatusCode::NOT_FOUND, heading);

    // An asset asked for by typing its address, too.
    let reply = f.visit("/assets/nope.js").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body, "");
}

#[tokio::test]
async fn a_head_request_gets_what_it_did() {
    let f = fixture(false).await;
    for (uri, status, length) in [
        ("/no/such", StatusCode::NOT_FOUND, None),
        ("/review-any", StatusCode::METHOD_NOT_ALLOWED, Some("0")),
    ] {
        let req = visiting(request(Method::HEAD, uri)).header("sec-fetch-site", "none");
        let reply = f.send(req.body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, status);
        assert_eq!(reply.body, "");
        assert!(!reply.headers.contains_key(header::CONTENT_TYPE), "{uri}");
        let sent = reply.headers.get(header::CONTENT_LENGTH);
        assert_eq!(sent.map(|l| l.to_str().unwrap()), length, "{uri}");
    }
}

/// A result or fresh confirm answered with an error status is a page of
/// its own, not an error to explain.
#[tokio::test]
async fn a_card_with_an_error_status_stays_a_card() {
    let f = fixture(false).await;
    let reply = f.visit(&f.preview_uri("COMMENT")).await;
    assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
    assert!(reply.body.contains("nothing is accepted"), "{}", reply.body);
    assert!(!reply.body.contains(r#"class="failure""#), "{}", reply.body);
}

/// A page another site sends you to links on to itself, but never off the
/// dashboard, which the address alone could otherwise do.
#[tokio::test]
async fn the_link_on_from_another_site_stays_on_the_dashboard() {
    let f = fixture(false).await;
    let sent = async |uri: &str| {
        let req = visiting(request(Method::GET, uri)).header("sec-fetch-site", "cross-site");
        let reply = f.send(req.body(Body::empty()).unwrap()).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}");
        assert!(reply.body.contains("Another site sent you here"), "{uri}");
        reply.body
    };
    for uri in [
        "//evil.example/x",
        "///evil.example/x",
        "//evil.example/x?run=1",
        "/\\evil.example/x",
        "/\\/evil.example/x",
    ] {
        let body = sent(uri).await;
        let link = r#"<a href="/">Continue to the index</a>"#;
        assert!(body.contains(link), "{uri}: {body}");
        assert!(!body.contains("evil.example"), "{uri}: {body}");
    }
    for (uri, href) in [
        ("/", "/"),
        (
            "/pr/org/repo/7?view=files&run=1",
            "/pr/org/repo/7?view=files&amp;run=1",
        ),
        ("/?q=//evil.example", "/?q=//evil.example"),
        // Browsers resolve this to a path on the same host.
        ("/.//evil.example/x", "/.//evil.example/x"),
    ] {
        let body = sent(uri).await;
        let link = format!(r#"<a href="{href}">Continue to <code>{href}</code></a>"#);
        assert!(body.contains(&link), "{uri}: {body}");
    }
}
