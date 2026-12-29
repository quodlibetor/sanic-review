//! What pages say of your local copies of your PRs.

use sanic_core::{
    local::{Answer, Asked, Code, Failure, LocalCheckout, LocalCopy, LocalTool, Locals, Report},
    pr::ClosedAs,
};

use super::*;

/// Every local tag's word.
const TAGS: [&str; 4] = [
    ">Unpushed<",
    ">Local differs<",
    ">Local conflict<",
    ">Description differs<",
];

/// A copy with `code`, compared with PR 9's stored head.
fn copy(code: Code) -> LocalCopy {
    LocalCopy {
        pushed_head: Some("head9".into()),
        ..LocalCopy::new(code)
    }
}

/// A checkout of the fixture's repository that said this of PRs, the epoch
/// being when it was asked.
fn asked(path: &str, copies: Vec<(u32, LocalCopy)>) -> Asked {
    let report = Report {
        copies: copies.into_iter().map(|(n, c)| (key(n), c)).collect(),
        sections: Vec::new(),
    };
    Asked {
        checkout: LocalCheckout {
            path: path.into(),
            repos: vec![key(9).repo],
            tool: LocalTool::Command(vec!["/opt/spin".into(), "--json".into()]),
        },
        answer: Some(Answer::new(report, SystemTime::UNIX_EPOCH, None)),
        failed: None,
    }
}

impl Fixture {
    fn says(&self, copy: LocalCopy) {
        self.asked(vec![asked("/src/green-hill", vec![(9, copy)])]);
    }

    fn asked(&self, asked: Vec<Asked>) {
        self.local.send_replace(Arc::new(Locals(asked)));
    }

    /// PR 9's row on the index, and what its page says of local copies.
    async fn both(&self) -> [String; 2] {
        let index = self.get("/").await.body;
        let row = lead_row(&index, "My change").to_owned();
        let part = self.get("/pr/org/repo/9/local").await.body;
        let page = self.get("/pr/org/repo/9").await.body;
        assert!(page.contains(&part), "the page has what it rereads");
        [row, part]
    }
}

fn tags_in(html: &str) -> Vec<&'static str> {
    TAGS.into_iter().filter(|tag| html.contains(tag)).collect()
}

#[tokio::test]
async fn your_prs_row_and_page_say_what_isnt_pushed() {
    let f = fixture(false).await;
    for (code, tag, words) in [
        (
            Code::Ahead,
            Some(">Unpushed<"),
            "has all that's pushed, and more",
        ),
        (
            Code::Changed,
            Some(">Local differs<"),
            "differs from what's pushed",
        ),
        (Code::Conflict, Some(">Local conflict<"), "has conflicts"),
        (Code::Same, None, "the same as what's pushed"),
        (Code::Rebased, None, "on another base"),
        (Code::Behind, None, "what's pushed has all of it"),
        (Code::Unknown, None, "couldn't be compared"),
    ] {
        f.says(copy(code));
        for html in f.both().await {
            assert_eq!(tags_in(&html), Vec::from_iter(tag), "{code:?}: {html}");
            for said in [words, "/src/green-hill", "checked by spin"] {
                assert!(html.contains(said), "{code:?}: {said}: {html}");
            }
        }
    }
    let edited = LocalCopy {
        title: Some("My other change".into()),
        body: Some("My change, in detail.\n".into()),
        ..copy(Code::Same)
    };
    f.says(edited);
    for html in f.both().await {
        assert_eq!(tags_in(&html), [">Description differs<"], "{html}");
        assert!(html.contains("Its title differs from the PR's."), "{html}");
    }
}

#[tokio::test]
async fn the_page_lines_local_tags_up_with_the_prs_others() {
    let f = fixture(false).await;
    f.says(copy(Code::Changed));
    let page = f.get("/pr/org/repo/9").await.body;
    let tags = position(&page, r#"<span class="prtags"><span id="prstatus">"#);
    let line = &page[tags..tags + position(&page[tags..], r#"<span class="pop""#)];
    // Still in the box the status opened: as many spans are open as the
    // box, the part that rereads itself, its popover's button and the tags.
    assert!(line.contains(r#"<span id="prlocal""#), "{line}");
    assert!(line.contains(">Local differs<"), "{line}");
    let open = line.matches("<span").count() - line.matches("</span>").count();
    assert_eq!(open, 3, "{line}");
}

#[tokio::test]
async fn a_copy_compared_with_another_head_has_no_tag_and_says_to_fetch() {
    let f = fixture(false).await;
    let old = LocalCopy {
        pushed_head: Some("57935f007c1c".into()),
        title: Some("My other change".into()),
        ..copy(Code::Changed)
    };
    f.says(old);
    for html in f.both().await {
        assert_eq!(tags_in(&html), [""; 0], "{html}");
        assert!(
            html.contains("Out of date") && html.contains("57935f0"),
            "{html}"
        );
        assert!(html.contains("Fetch in the checkout"), "{html}");
    }
}

#[tokio::test]
async fn a_conflict_is_said_whatever_was_pushed() {
    let f = fixture(false).await;
    for pushed_head in [None, Some("57935f007c1c".into())] {
        f.says(LocalCopy {
            pushed_head,
            ..LocalCopy::new(Code::Conflict)
        });
        for html in f.both().await {
            assert_eq!(tags_in(&html), [">Local conflict<"], "{html}");
            assert!(!html.contains("Out of date"), "{html}");
        }
    }
}

#[tokio::test]
async fn a_failed_check_keeps_the_last_answer_and_says_so() {
    let f = fixture(false).await;
    let mut one = asked("/src/green-hill", vec![(9, copy(Code::Ahead))]);
    one.failed = Some(Failure {
        why: "try <later>".into(),
        at: SystemTime::UNIX_EPOCH,
    });
    f.asked(vec![one.clone()]);
    for html in f.both().await {
        assert_eq!(tags_in(&html), [">Unpushed<"]);
        assert!(
            html.contains("failed: try &lt;later&gt;. This is from before."),
            "{html}"
        );
    }
    one.answer = None;
    f.asked(vec![one]);
    for html in f.both().await {
        assert_eq!(tags_in(&html), [""; 0]);
        assert!(
            html.contains("not known") && !html.contains("from before"),
            "{html}"
        );
    }
}

#[tokio::test]
async fn each_checkout_with_a_copy_has_its_row() {
    let f = fixture(false).await;
    f.asked(vec![
        asked("/src/none", vec![]),
        asked("/src/same", vec![(9, copy(Code::Same))]),
        asked("/src/ahead", vec![(9, copy(Code::Ahead))]),
    ]);
    for html in f.both().await {
        assert_eq!(tags_in(&html), [">Unpushed<"]);
        assert!(html.find("/src/ahead").unwrap() < html.find("/src/same").unwrap());
        assert!(!html.contains("/src/none"), "{html}");
    }
    f.asked(vec![asked("/src/none", vec![])]);
    for html in f.both().await {
        assert!(
            html.contains("none") && html.contains("/src/none"),
            "{html}"
        );
    }
}

#[tokio::test]
async fn a_tools_words_are_shown_as_text_and_cut() {
    let f = fixture(false).await;
    let long = "x".repeat(5000);
    f.says(LocalCopy {
        change: Some(format!("<img src=x>{long}")),
        reason: Some(format!(
            "see\n<a href=\"https://evil.example\">\u{202e}{long}"
        )),
        title: Some("<script>".into()),
        ..copy(Code::Unknown)
    });
    for html in f.both().await {
        for bad in [
            "<img src=x",
            "href=\"https://evil",
            "\u{202e}",
            &long,
            "<script>",
        ] {
            assert!(!html.contains(bad), "{bad}: {html}");
        }
        assert!(html.contains("&lt;img src=x&gt;"), "{html}");
    }
}

#[tokio::test]
async fn nothing_is_said_of_prs_that_arent_yours_or_open() {
    let f = fixture(false).await;
    let every = [7, 8, 9, 10].map(|n| (n, LocalCopy::new(Code::Conflict)));
    f.asked(vec![asked("/src/green-hill", every.to_vec())]);
    f.store()
        .mark_closed(&key(9), ClosedAs::Merged, "me")
        .unwrap();
    let mut pages = vec![f.get("/?archived=true").await.body];
    for number in [7, 8, 9, 10] {
        pages.push(f.get(&format!("/pr/org/repo/{number}")).await.body);
        pages.push(f.get(&format!("/pr/org/repo/{number}/local")).await.body);
    }
    for page in pages {
        assert_eq!(tags_in(&page), [""; 0]);
        assert!(!page.contains("/src/green-hill"));
    }
}

/// `html` with the parts that only local copies add taken out.
fn without_local(html: &str) -> String {
    let mut html = html.to_owned();
    while let Some(at) = html.find(r#"<tr class="localrow">"#) {
        let end = at + html[at..].find("</tr>").unwrap() + "</tr>".len();
        html.replace_range(at..end, "");
    }
    for tag in TAGS {
        while let Some(at) = html.find(tag) {
            let start = html[..at].rfind("<span").unwrap();
            html.replace_range(start..at + tag.len() - 1 + "</span>".len(), "");
        }
    }
    html
}

#[tokio::test]
async fn lists_counts_filters_and_slack_are_as_without_local_copies() {
    let f = fixture(false).await;
    let group = f
        .store()
        .create_or_reuse_label(
            &sanic_core::label::LabelName::parse("rings").unwrap(),
            None,
            sanic_store::LabelKind::Mine,
        )
        .unwrap()
        .0;
    f.label_pr(group, &snapshot(12, "me", "Another change"));
    let uris = ["/".to_owned(), format!("/labels/{group}"), "/groups".into()];
    let mut before = Vec::new();
    for uri in &uris {
        before.push(f.get(uri).await.body);
    }
    let conflict = LocalCopy {
        title: Some("My other change".into()),
        ..LocalCopy::new(Code::Conflict)
    };
    f.asked(vec![asked(
        "/src/green-hill",
        vec![(9, conflict.clone()), (12, conflict)],
    )]);
    for (uri, before) in uris.iter().zip(before) {
        let after = f.get(uri).await.body;
        if uri != "/groups" {
            assert_eq!(
                tags_in(&after),
                [">Local conflict<", ">Description differs<"]
            );
        }
        assert_eq!(
            without_change_token(&without_local(&after)),
            without_change_token(&before),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn an_answer_moves_the_change_token() {
    let f = fixture(false).await;
    let token = crate::live::token(&f.dashboard.app);
    f.says(copy(Code::Ahead));
    assert_ne!(crate::live::token(&f.dashboard.app), token);
}
