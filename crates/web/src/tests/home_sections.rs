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
            store.record_whole(&snap, "me", "default", &[]).unwrap();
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
        page.contains("<th><kbd>z</kbd></th><td>fold or unfold"),
        "{page}"
    );
}

/// The part of the script from `from` up to the next `to`.
fn between<'a>(script: &'a str, from: &str, to: &str) -> &'a str {
    let start = script.find(from).expect(from);
    let end = start + script[start..].find(to).expect(to);
    &script[start..end]
}

/// j/Down from the row above a folded group, or k/Up from the row below
/// one, whichever group and however it came to be folded, opens it and
/// selects its nearest row: its first going down, its last going up.
#[tokio::test]
async fn moving_onto_a_folded_group_opens_it() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let move_by = between(&script, "function moveBy(delta)", "\n  }\n");
    // Either way, from a selected row, onto the adjacent row of the whole
    // list, folded ones included: the next going down, the previous going
    // up, which in a folded group is its first or its last.
    assert!(
        move_by.contains(r#"if (page === "index" && at >= 0)"#),
        "{move_by}"
    );
    assert!(!move_by.contains("delta > 0"), "{move_by}");
    assert!(!move_by.contains("delta < 0"), "{move_by}");
    assert!(
        move_by.contains(r#"list.querySelectorAll("[data-row]")"#),
        "{move_by}"
    );
    assert!(
        move_by.contains("every[every.indexOf(rows(list)[at]) + delta]"),
        "{move_by}"
    );
    // Any group, not just the one that starts folded.
    assert!(
        move_by.contains(r#"next.closest("details.grp[id]")"#),
        "{move_by}"
    );
    assert!(!move_by.contains("owed-quiet"), "{move_by}");
    let open = between(move_by, "if (group && !group.open) {", "}");
    assert!(open.contains("group.open = true;"), "{open}");
    assert!(open.contains("peeked.add(group.id);"), "{open}");
    // The move lands on that row by finding it among the rows now the
    // group is open, not by counting from the old position, which going up
    // the opened group's rows push down.
    assert!(
        open.contains("moveTo(rows(list).indexOf(next));\n        return;"),
        "{open}"
    );
    // Opening it is motion's, not a choice: nothing is remembered.
    assert!(!move_by.contains("recordGroup"), "{move_by}");
    assert!(!move_by.contains("remember("), "{move_by}");
    // Onto an open group's row, the move is the plain step.
    assert!(
        move_by.ends_with("moveTo(at < 0 ? 0 : at + delta);"),
        "{move_by}"
    );
}

/// A group motion opened folds again once the selection leaves it, up out
/// of its top or down out of its bottom alike, and folding it isn't stored.
#[tokio::test]
async fn leaving_a_group_motion_opened_folds_it_again() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let refold = between(&script, "function refold()", "\n  }\n");
    assert!(
        refold.contains("if (group && row && group.contains(row)) return;"),
        "{refold}"
    );
    // Only in the list you're moving in: the other tab's keeps its selection.
    assert!(
        refold.contains("if (group && list && !list.contains(group)) return;"),
        "{refold}"
    );
    assert!(refold.contains("group.open = false;"), "{refold}");
    assert!(refold.contains("peeked.delete(id);"), "{refold}");
    assert!(!refold.contains("recordGroup"), "{refold}");
    assert!(!refold.contains("remember("), "{refold}");
    // Every move draws, and drawing folds before it marks the selection.
    let draw = between(&script, "function draw(scroll)", "\n  }\n");
    assert!(
        draw.starts_with("function draw(scroll) {\n    if (page === \"index\") refold();"),
        "{draw}"
    );
    let move_to = between(&script, "function moveTo(target)", "\n  }\n");
    assert!(move_to.contains("draw(true)"), "{move_to}");
}

/// A group you fold or unfold yourself is yours: motion never folds it
/// again. And a refresh, which swaps the groups in with the defaults, keeps
/// the one motion opened open under the selection.
#[tokio::test]
async fn a_group_you_choose_is_not_motions_and_a_refresh_keeps_motions() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let record = between(&script, "function recordGroup(group, open)", "\n  }\n");
    assert!(record.contains("peeked.delete(group.id);"), "{record}");
    let apply = between(&script, "function applyGroups()", "\n  }\n");
    assert!(
        apply.contains("if (peeked.has(group.id)) setOpen(group, true);"),
        "{apply}"
    );
    // The peeked set is never written anywhere but memory.
    for line in script.lines().filter(|line| line.contains("peeked")) {
        assert!(!line.contains("remember"), "{line}");
        assert!(!line.contains("groupState"), "{line}");
    }
}
