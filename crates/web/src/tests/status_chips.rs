//! A PR's status chip, wherever it's shown: the index, a group's page, the
//! PR's own page and Copy for Slack.

use sanic_core::pr::ClosedAs;
use sanic_store::LabelKind;

use super::*;

/// What GitHub last said of a PR: its review decision, merge state and
/// checks.
type LastSaid = (&'static str, &'static str, &'static str);

/// Each way a PR can have stood when it merged, as last polled.
const STALE: [(&str, LastSaid); 3] = [
    ("Collect every ring", ("APPROVED", "CLEAN", "SUCCESS")),
    ("Run the loop", ("CHANGES_REQUESTED", "BLOCKED", "FAILURE")),
    ("Bounce on a spring", ("APPROVED", "BLOCKED", "PENDING")),
];

/// `snap` with a question of dave's that waits on `me`, reviewed by carol
/// and by you before the head.
fn stale(snap: PrSnapshot, (decision, merge, checks): LastSaid) -> PrSnapshot {
    let said = |id: &str, author: &str, at: &str| Comment {
        id: format!("{id}-{}", snap.key.number),
        author: author.into(),
        body: "How fast?".into(),
        created_at: at.into(),
        url: None,
        by_bot: false,
        reacted_at: None,
        reactions: vec![],
        edited_at: None,
        body_state: BodyState::Current,
    };
    let review = |author: &str, commit: &str| Review {
        id: format!("r-{author}-{}", snap.key.number),
        author: author.into(),
        state: ReviewState::Commented,
        body: "Fast.".into(),
        submitted_at: "2026-09-19T00:00:00Z".into(),
        commit: Some(commit.into()),
        by_bot: false,
    };
    let mut reviews = vec![review("carol", &snap.head_sha)];
    if snap.author != "me" {
        reviews.push(review("me", "before"));
    }
    PrSnapshot {
        review_decision: Some(decision.into()),
        merge_state: Some(merge.into()),
        checks: Some(checks.into()),
        threads: vec![Thread {
            id: format!("t-{}", snap.key.number),
            path: Some("src/lib.rs".into()),
            line: Some(2),
            resolved: false,
            diff_hunk: None,
            place: Placement::default(),
            comments: vec![
                said("a", "me", "2026-09-20T00:00:00Z"),
                said("b", "dave", "2026-09-21T00:00:00Z"),
            ],
            first_id: None,
            complete: false,
        }],
        reviews,
        ..snap
    }
}

impl Fixture {
    /// A group `name` of `kind` with a PR by `author` per [`STALE`], numbered
    /// from `first`, each merged since.
    fn merged_group(&self, kind: LabelKind, author: &str, first: u32) -> i64 {
        let name = sanic_core::label::LabelName::parse(&format!("hygiene {author}")).unwrap();
        let label = self
            .store()
            .create_or_reuse_label(&name, None, kind)
            .unwrap()
            .0;
        // All polled while they were open, then found merged: the first to
        // merge must not leave a group with nothing open, which ends it.
        let snaps: Vec<PrSnapshot> = (first..)
            .zip(STALE)
            .map(|(number, (title, said))| stale(snapshot(number, author, title), said))
            .collect();
        for snap in &snaps {
            self.label_pr(label, snap);
        }
        for snap in &snaps {
            self.store()
                .mark_closed(&snap.key, ClosedAs::Merged, "me")
                .unwrap();
        }
        label
    }
}

/// Words that only an open PR's row may say.
const OPEN_WORDS: [&str; 11] = [
    "mergeable",
    "approved<",
    "changes requested<",
    "needs re-review",
    "blocked",
    "ci pending",
    "ci failing",
    "to answer",
    "awaiting",
    "since your review",
    "conflicts",
];

/// `row`, less its popovers' tables, which say what was.
fn outside_popovers(row: &str) -> String {
    let mut out = String::new();
    let mut rest = row;
    while let Some(at) = rest.find("<table>") {
        out.push_str(&rest[..at]);
        rest = &rest[at + position(&rest[at..], "</table>")..];
    }
    out + rest
}

#[tokio::test]
async fn a_merged_pr_says_merged_and_who_reviewed_it_whatever_was_last_polled() {
    let f = fixture(false).await;
    let mine = f.merged_group(LabelKind::Mine, "me", 71);
    let theirs = f.merged_group(LabelKind::Review, "alice", 81);
    // A group with nothing but finished PRs is off the index.
    f.label_pr(mine, &snapshot(79, "me", "Still open"));
    let index = f.get("/").await.body;
    let my_page = f.get(&format!("/labels/{mine}")).await.body;
    let their_page = f.get(&format!("/labels/{theirs}")).await.body;
    for (page, name) in [
        (&index, "index"),
        (&my_page, "my group"),
        (&their_page, "their group"),
    ] {
        for (title, _) in STALE {
            assert_eq!(
                lead_of(page, title),
                owned("t-merged s-dash", "Merged"),
                "{name}: {title}"
            );
            let row = outside_popovers(lead_row(page, title));
            assert!(row.contains("@carol"), "{name}: {row}");
            for word in OPEN_WORDS {
                assert!(!row.contains(word), "{name}, {title}: {word}: {row}");
            }
        }
    }
}

/// The PR page's meta line, under the title.
fn meta_of(page: &str) -> &str {
    let start = position(page, r#"<div class="meta">"#);
    &page[start..start + position(&page[start..], "</div>")]
}

#[tokio::test]
async fn a_merged_prs_page_says_merged_and_nothing_of_how_it_last_stood() {
    let f = fixture(false).await;
    f.merged_group(LabelKind::Mine, "me", 71);
    f.merged_group(LabelKind::Review, "alice", 81);
    for number in [71, 72, 73, 81, 82, 83] {
        let page = f.get(&format!("/pr/org/repo/{number}")).await.body;
        let meta = meta_of(&page);
        assert!(
            meta.contains(&stag("t-merged s-dash", "Merged")),
            "{number}: {meta}"
        );
        for word in OPEN_WORDS.into_iter().chain(["CI ", ">Open<", ">Closed<"]) {
            assert!(!meta.contains(word), "{number}: {word}: {meta}");
        }
    }
}

#[tokio::test]
async fn a_merged_pr_is_copied_as_merged_alone_whatever_was_last_polled() {
    let f = fixture(false).await;
    for (kind, author, first) in [
        (LabelKind::Mine, "me", 71),
        (LabelKind::Review, "alice", 81),
    ] {
        let label = f.merged_group(kind, author, first);
        let page = f.get(&format!("/labels/{label}")).await.body;
        let panel = slack_panel(&page);
        for (title, _) in STALE {
            assert!(panel.contains(&format!("\n:merged: {title} ")), "{panel}");
        }
    }
}

/// A sync that doesn't return a PR says nothing of how it ended, or whether
/// it did.
#[tokio::test]
async fn a_pr_a_sync_didnt_return_isnt_said_to_be_closed() {
    let f = fixture(false).await;
    for (number, author) in [(91, "me"), (92, "alice")] {
        let snap = stale(snapshot(number, author, "Where did it go"), STALE[0].1);
        f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    }
    f.store().keep_open(&[]).unwrap();
    for number in [91, 92] {
        let page = f.get(&format!("/pr/org/repo/{number}")).await.body;
        let meta = meta_of(&page);
        assert!(
            meta.contains(&stag("t-done s-dash", "Not polled")),
            "{number}: {meta}"
        );
        for word in OPEN_WORDS
            .into_iter()
            .chain([">Closed<", ">Merged<", ">Open<"])
        {
            assert!(!meta.contains(word), "{number}: {word}: {meta}");
        }
    }
}
