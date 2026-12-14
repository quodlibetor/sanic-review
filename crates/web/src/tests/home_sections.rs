//! The index's groups fold from their headings: the server renders them
//! as `<details>`, open but for Nothing to do now; folding is the script's.

use super::*;

/// Every group's tag, as `(id, open)`, in page order.
fn groups(page: &str) -> Vec<(String, bool)> {
    page.split("<details")
        .skip(1)
        .map(|rest| &rest[..rest.find('>').unwrap()])
        .filter(|tag| tag.contains(r#"class="grp"#))
        .map(|tag| {
            let id = tag
                .split(r#"id=""#)
                .nth(1)
                .unwrap_or_else(|| panic!("{tag}"));
            let open = tag.split_whitespace().any(|word| word == "open");
            (id[..id.find('"').unwrap()].to_owned(), open)
        })
        .collect()
}

const IDS: [&str; 9] = [
    "owed-needs-you",
    "owed-held",
    "owed-in-flight",
    "owed-not-queued",
    "owed-quiet",
    "mine-needs-you",
    "mine-ready",
    "mine-waiting",
    "mine-archived",
];

/// A fixture whose index renders every group it can: PR 20 held by manual
/// reviews, PR 21 running, and PR 10 archived, so it has nothing to do.
async fn busy() -> Fixture {
    let f = fixture(true).await;
    {
        let mut store = f.dashboard.app.store();
        for (number, title) in [(20, "Held one"), (21, "Running one")] {
            let snap = snapshot(number, "alice", title);
            store.record(&snap, "me", "default", &[]).unwrap();
            store
                .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&[]))
                .unwrap();
            let run = store
                .queue_review(&ReviewRequest {
                    key: snap.key.clone(),
                    author: "alice".into(),
                    profile: "default".into(),
                    head_sha: snap.head_sha.clone(),
                    base_sha: "base".into(),
                    trigger: ReviewTrigger::Requested,
                })
                .unwrap()
                .unwrap()
                .id;
            if number == 21 {
                store.claim_run(run).unwrap();
            }
        }
        store.set_archived(&key(10), true, "me").unwrap();
    }
    f
}

/// What the index renders with every group showing.
const ALL: &str = "/?archived=true";

/// The text of each group's `<summary>`, tags and all.
fn summaries(page: &str) -> Vec<&str> {
    page.split(r#"<details class="grp"#)
        .skip(1)
        .map(|rest| {
            let from = rest.find("<summary>").unwrap_or_else(|| panic!("{rest}"));
            &rest[from..rest.find("</summary>").unwrap()]
        })
        .collect()
}

#[tokio::test]
async fn every_group_heading_is_a_summary_toggle() {
    let f = busy().await;
    let page = f.get(ALL).await.body;
    let groups = page.matches(r#"<details class="grp"#).count();
    assert_eq!(groups, 5, "{page}");
    assert_eq!(page.matches(r#"class="group-h"#).count(), groups, "{page}");
    assert!(!page.contains(r#"<div class="group-h"#), "{page}");
    // The heading is the first thing in the group, inside its summary.
    for rest in page.split(r#"<details class="grp"#).skip(1) {
        let tag_end = rest.find('>').unwrap();
        assert!(
            rest[tag_end..].starts_with(r#"><summary><span class="group-h"#),
            "{rest}"
        );
    }
}

#[tokio::test]
async fn groups_default_open_except_nothing_to_do() {
    let f = busy().await;
    let page = f.get(ALL).await.body;
    let found = groups(&page);
    for id in [
        "owed-needs-you",
        "owed-held",
        "owed-in-flight",
        "owed-quiet",
        "mine-ready",
    ] {
        assert!(found.iter().any(|(got, _)| got == id), "{id}: {found:?}");
    }
    for (id, open) in found {
        assert_eq!(open, id != "owed-quiet", "{id}");
    }
}

#[tokio::test]
async fn group_ids_are_fixed_and_unique() {
    let f = busy().await;
    let all = groups(&f.get(ALL).await.body);
    let mut ids: Vec<_> = all.iter().map(|(id, _)| id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), all.len(), "{all:?}");
    assert!(ids.iter().all(|id| IDS.contains(id)), "{all:?}");

    // A filter leaves some groups out, and the ones left keep their ids.
    let narrowed = groups(&f.get("/?archived=true&q=Running").await.body);
    assert_eq!(narrowed, [("owed-in-flight".to_owned(), true)]);
}

#[tokio::test]
async fn folded_heading_keeps_its_count() {
    let f = busy().await;
    let page = f.get(ALL).await.body;
    let all = summaries(&page);
    assert_eq!(all.len(), 5, "{page}");
    for summary in all {
        let after = summary
            .split(" · ")
            .nth(1)
            .unwrap_or_else(|| panic!("{summary}"));
        assert!(after.starts_with(|c: char| c.is_ascii_digit()), "{summary}");
    }
}

#[tokio::test]
async fn the_refresh_renders_groups_like_the_page() {
    let f = busy().await;
    let page = groups(&f.get(ALL).await.body);
    let poll = f
        .send(
            Request::get(ALL)
                .header(header::HOST, HOST)
                .header("hx-request", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(poll.status, StatusCode::OK, "{}", poll.body);
    assert!(!page.is_empty());
    assert_eq!(groups(&poll.body), page, "{}", poll.body);
}

#[tokio::test]
async fn the_help_lists_the_fold_key() {
    let f = busy().await;
    let page = f.get(ALL).await.body;
    assert!(
        page.contains("<th><kbd>z</kbd></th><td>on the index: fold or unfold"),
        "{page}"
    );
}
