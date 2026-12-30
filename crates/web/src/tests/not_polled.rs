//! A PR nothing polls, with no known ending: it says so in place of what
//! GitHub last said of it, wherever a group shows it and on its own page.

use sanic_core::local::{Answer, Asked, Code, LocalCheckout, LocalCopy, LocalTool, Locals, Report};
use sanic_store::LabelKind;

use super::{
    status_chips::{OPEN_WORDS, STALE, chips, outside_popovers, queue, stale},
    *,
};

/// How a PR in a group comes to be unpolled.
#[derive(Debug, Clone, Copy)]
enum Way {
    /// Quiet, with its group's cap of pins taken.
    OverCap,
    /// Its search stopped returning it, with no pin.
    Dropped,
}

const WAYS: [Way; 2] = [Way::OverCap, Way::Dropped];

/// Each kind of group, and the author of its PRs.
const KINDS: [(LabelKind, &str); 2] = [(LabelKind::Mine, "me"), (LabelKind::Review, "alice")];

/// The chip of a PR that isn't polled.
fn not_polled() -> (String, String) {
    owned("t-done s-dash", "Not polled")
}

/// `snap`, not updated since before the recency window.
fn quiet(snap: PrSnapshot) -> PrSnapshot {
    PrSnapshot {
        updated_at: Some("2026-01-01T00:00:00Z".into()),
        ..snap
    }
}

/// A draft with conflicts that GitHub said the most of: `STALE`'s `n`th.
fn telling(number: u32, author: &str, n: usize) -> PrSnapshot {
    let (title, (decision, merge, checks)) = STALE[n];
    let merge = if n == 0 { merge } else { "DIRTY" };
    PrSnapshot {
        is_draft: n > 0,
        ..quiet(stale(
            snapshot(number, author, title),
            (decision, merge, checks),
        ))
    }
}

impl Fixture {
    fn group_of_kind(&self, name: &str, kind: LabelKind) -> i64 {
        let name = sanic_core::label::LabelName::parse(name).unwrap();
        let made = self.store().create_or_reuse_label(&name, None, kind);
        made.unwrap().0
    }

    /// Takes every pin groups of `kind` have.
    fn fill_cap(&self, kind: LabelKind, author: &str) {
        let filler = self.group_of_kind(&format!("Filler {author}"), kind);
        let cap = match kind {
            LabelKind::Mine => sanic_store::MAX_MINE_PINNED,
            LabelKind::Review => sanic_store::MAX_LABEL_PINNED,
        };
        for n in 1..=cap {
            let snap = snapshot_in("sanic/filler", n, author, "Filler");
            self.store()
                .record_whole_labelled(&snap, None, "me", "default", &[], Some(filler))
                .unwrap();
        }
    }

    /// Stops polling `snap`, in a group already, as its search dropping it
    /// does.
    fn drop_from_search(&self, snap: &PrSnapshot) {
        self.store().unpin(&snap.key).unwrap();
        self.store().keep_open(&[]).unwrap();
    }

    /// A group of `kind` of three PRs by `author`, from number 71, that come
    /// to be unpolled in this `way`.
    fn unpolled_group(&self, kind: LabelKind, author: &str, way: Way) -> (i64, Vec<PrSnapshot>) {
        let label = self.group_of_kind("hygiene", kind);
        let snaps: Vec<PrSnapshot> = (71..)
            .zip(0..STALE.len())
            .map(|(number, n)| telling(number, author, n))
            .collect();
        if matches!(way, Way::OverCap) {
            self.fill_cap(kind, author);
        }
        for snap in &snaps {
            self.label_pr(label, snap);
        }
        if matches!(way, Way::Dropped) {
            for snap in &snaps {
                self.store().unpin(&snap.key).unwrap();
            }
            self.store().keep_open(&[]).unwrap();
        }
        (label, snaps)
    }
}

/// `row` says nothing GitHub may have changed its mind about, but who
/// reviewed it.
fn says_nothing_stale(row: &str) {
    let row = outside_popovers(row);
    assert!(row.contains("@carol"), "{row}");
    for word in OPEN_WORDS.into_iter().chain([">Draft<", ">Conflicts<"]) {
        assert!(!row.contains(word), "{word}: {row}");
    }
}

#[tokio::test]
async fn an_unpolled_member_says_so_and_nothing_github_last_said() {
    for (kind, author) in KINDS {
        for way in WAYS {
            let f = fixture(false).await;
            let (label, snaps) = f.unpolled_group(kind, author, way);
            let page = f.get(&format!("/labels/{label}")).await.body;
            for snap in &snaps {
                assert_eq!(
                    lead_of(&page, &snap.title),
                    not_polled(),
                    "{kind:?} {way:?}"
                );
                let row = lead_row(&page, &snap.title);
                says_nothing_stale(row);
                // Why, and what to do of it.
                let why = match way {
                    Way::OverCap => "-PR group cap",
                    Way::Dropped => "no profile covers",
                };
                assert!(row.contains(" not polled: ") && row.contains(why), "{row}");
                assert!(row.contains("poll again"), "{row}");
                // Its own page has the same chip, and no checks.
                assert_eq!(chips(&f, &page, snap).await, ["Not polled"]);
                let own = f.get(&format!("/pr/org/repo/{}", snap.key.number)).await;
                assert!(!meta_of(&own.body).contains("CI "), "{}", own.body);
            }
        }
    }
}

#[tokio::test]
async fn a_bar_counts_unpolled_members_apart_and_none_as_approved() {
    for (kind, author) in KINDS {
        for way in WAYS {
            let f = fixture(false).await;
            let (label, _) = f.unpolled_group(kind, author, way);
            let page = f.get(&format!("/labels/{label}")).await.body;
            let (rows, sentence) = pop_counts(&page, "lb-bar-pop");
            assert_eq!(rows, [(3, "not polled".to_owned())], "{kind:?} {way:?}");
            if kind == LabelKind::Mine {
                assert_eq!(sentence, "0 of 3 open PRs approved");
            }
            // The index's row counts the same, and says it once.
            let index = f.get("/").await.body;
            let list = if kind == LabelKind::Mine {
                "mine"
            } else {
                "owed"
            };
            let row = group_row(list_of(&index, list), label);
            assert_eq!(bar_aria(row), bar_aria(&page));
            assert!(!row.contains("lb-about\">3 not polled"), "{row}");
        }
    }
}

#[tokio::test]
async fn an_unpolled_member_is_copied_with_no_emoji() {
    for (kind, author) in KINDS {
        for way in WAYS {
            let f = fixture(false).await;
            let (label, snaps) = f.unpolled_group(kind, author, way);
            // An approval that may be gone doesn't hide it either.
            f.store().set_hide_approved(true).unwrap();
            let page = f.get(&format!("/labels/{label}")).await.body;
            let panel = slack_panel(&page);
            assert!(panel.contains(">hygiene\n"), "{panel}");
            for snap in &snaps {
                let line = format!("\n{} {}\n", snap.title, snap.url);
                assert!(panel.contains(&line), "{panel}");
            }
            assert!(!page.contains("Copy for Slack leaves out"), "{page}");
        }
    }
}

/// Hiding approved PRs leaves out only those that are polled.
#[tokio::test]
async fn a_copy_that_hides_approved_prs_has_the_unpolled_ones() {
    let f = fixture(false).await;
    let label = f.group_of_kind("hygiene", LabelKind::Mine);
    let approved = |number: u32, title: &str| PrSnapshot {
        title: title.into(),
        ..telling(number, "me", 0)
    };
    let (gone_quiet, polled) = (approved(71, "Gone quiet"), approved(72, "Still polled"));
    for snap in [&gone_quiet, &polled] {
        f.label_pr(label, snap);
    }
    f.store().unpin(&gone_quiet.key).unwrap();
    f.store().set_hide_approved(true).unwrap();
    let page = f.get(&format!("/labels/{label}")).await.body;
    let panel = slack_panel(&page);
    assert!(panel.contains(">hygiene\n"), "{panel}");
    assert!(panel.contains("\nGone quiet https"), "{panel}");
    assert!(!panel.contains("Still polled"), "{panel}");
    assert!(
        page.contains("Copy for Slack leaves out 1 approved PR:"),
        "{page}"
    );
}

/// Why no review of it comes, where that's GitHub's word, is left out of the
/// chip's popover and of its page.
#[tokio::test]
async fn an_unpolled_pr_doesnt_say_why_github_has_it_skipped() {
    let f = fixture(false).await;
    let label = f.group_of_kind("hygiene", LabelKind::Review);
    // A draft PR, which isn't reviewed automatically.
    let snap = telling(71, "alice", 1);
    f.label_pr(label, &snap);
    reviewed_pr(&f, &snap, &["rejected"]);
    let read = async || {
        let group = f.get(&format!("/labels/{label}")).await.body;
        let own = f.get("/pr/org/repo/71").await.body;
        let why = ["it's a draft PR", "skipped: draft"];
        [
            lead_row(&group, &snap.title).contains(why[0]),
            own.contains(why[1]),
            // Nor does its page offer to ignore it, which is for the lists'.
            own.contains("/pr/org/repo/71/ignore"),
        ]
    };
    f.store().unpin(&snap.key).unwrap();
    f.store()
        .keep_open(std::slice::from_ref(&snap.key))
        .unwrap();
    assert_eq!(read().await, [false; 3]);
    f.label_pr(label, &snap);
    assert_eq!(read().await, [true; 3]);
}

/// Whose review cleared the request for it is GitHub's word too.
#[tokio::test]
async fn an_unpolled_pr_doesnt_say_whose_review_cleared_its_request() {
    let f = fixture(false).await;
    let label = f.group_of_kind("hygiene", LabelKind::Review);
    let who = RequestedReviewer::User("me".into());
    let snap = quiet(cleared_request(
        71,
        "Clear the act",
        who,
        ReviewState::Commented,
    ));
    f.label_pr(label, &snap);
    let note = sanic_core::reviewers::ClearedBy::You.note();
    let read = async || {
        let group = f.get(&format!("/labels/{label}")).await.body;
        let own = f.get("/pr/org/repo/71").await.body;
        [
            lead_row(&group, &snap.title).contains(note),
            own.contains(note),
        ]
    };
    assert_eq!(read().await, [true, true]);
    f.store().unpin(&snap.key).unwrap();
    assert_eq!(read().await, [false, false]);
}

/// Neither someone's approval nor that you archived it decides where the bar
/// counts one that isn't polled.
#[tokio::test]
async fn a_bar_counts_an_unpolled_member_by_its_run_or_as_not_polled() {
    let f = fixture(false).await;
    let label = f.group_of_kind("hygiene", LabelKind::Review);
    let snap = |number: u32, title: &str| {
        let mut snap = telling(number, "alice", 0);
        snap.title = title.into();
        snap.reviews.clear();
        snap.threads.clear();
        approval(&mut snap, "carol");
        // On an older head, so a review of this one still counts.
        snap.reviews[0].id = format!("a-{number}");
        snap.reviews[0].commit = Some("before".into());
        snap
    };
    let (failed, archived) = (snap(71, "Has failed"), snap(72, "Is archived"));
    for snap in [&failed, &archived] {
        f.label_pr(label, snap);
    }
    let run = queue(&f, &failed);
    f.store().claim_run(run).unwrap();
    f.store().fail_run(run, "it broke").unwrap();
    let bar = async || {
        let page = f.get(&format!("/labels/{label}")).await.body;
        let (rows, _) = pop_counts(&page, "lb-bar-pop");
        rows
    };
    assert_eq!(bar().await, [(2, "mergeable".to_owned())]);
    f.store().set_archived(&archived.key, true, "me").unwrap();
    f.store().unpin(&failed.key).unwrap();
    assert_eq!(
        bar().await,
        [(1, "left".to_owned()), (1, "not polled".to_owned())]
    );
}

#[tokio::test]
async fn an_ungrouped_groups_page_says_what_isnt_polled() {
    for (kind, author) in KINDS {
        let f = fixture(false).await;
        let label = f.group_of_kind("hygiene", kind);
        let gone_quiet = telling(71, author, 0);
        let active = PrSnapshot {
            updated_at: Some("2026-09-22T00:00:00Z".into()),
            ..snapshot(72, author, "Still running")
        };
        for snap in [&gone_quiet, &active] {
            f.label_pr(label, snap);
        }
        let before = f.get(&format!("/labels/{label}")).await.body;
        assert_ne!(lead_of(&before, &gone_quiet.title), not_polled());
        // Ungrouped, its pins end; the lists still poll what's active.
        f.store().close_label(label).unwrap();
        let page = f.get(&format!("/labels/{label}")).await.body;
        assert_eq!(lead_of(&page, &gone_quiet.title), not_polled());
        says_nothing_stale(lead_row(&page, &gone_quiet.title));
        assert_ne!(lead_of(&page, "Still running"), not_polled());
        let (rows, _) = pop_counts(&page, "lb-bar-pop");
        assert!(rows.contains(&(1, "not polled".to_owned())), "{rows:?}");
        assert!(!page.contains("poll again"), "{page}");
        assert_eq!(chips(&f, &page, &gone_quiet).await, ["Not polled"]);
    }
}

/// What's known without GitHub leads as it would polled, with nothing of
/// GitHub's beside it.
#[tokio::test]
async fn drafts_and_runs_lead_an_unpolled_member() {
    let f = fixture(true).await;
    let label = f.group_of_kind("hygiene", LabelKind::Review);
    // Not draft PRs, whose reviews aren't automatic.
    let named = |number: u32, title: &str| PrSnapshot {
        title: title.into(),
        reviews: vec![],
        is_draft: false,
        ..telling(number, "alice", 1)
    };
    let drafted = named(81, "Has drafts");
    let held = named(82, "Is held");
    let running = named(83, "Is running");
    let failed = named(84, "Has failed");
    let reaches = named(85, "Reaches claude");
    let nothing = named(86, "Has nothing");
    let all = [&drafted, &held, &running, &failed, &reaches, &nothing];
    for snap in all {
        f.label_pr(label, snap);
    }
    reviewed_pr(&f, &drafted, &["pending", "accepted"]);
    queue(&f, &held);
    let run = queue(&f, &running);
    f.store().claim_run(run).unwrap();
    let run = queue(&f, &failed);
    f.store().claim_run(run).unwrap();
    f.store().fail_run(run, "it broke").unwrap();
    f.store()
        .record_check(
            &reaches.key,
            &reaches.base_sha,
            &reaches.head_sha,
            Ok(&[Finding::Path(".claude/skills/x".into())]),
        )
        .unwrap();
    queue(&f, &reaches);
    for snap in all {
        f.store().unpin(&snap.key).unwrap();
    }
    f.store().keep_open(&[]).unwrap();

    let page = f.get(&format!("/labels/{label}")).await.body;
    for (snap, chip) in [
        (&drafted, "1 draft"),
        (&held, "Held"),
        (&running, "Running"),
        (&failed, "Failed"),
        (&reaches, "Touches .claude"),
        (&nothing, "Not polled"),
    ] {
        assert_eq!(chips(&f, &page, snap).await, [chip], "{}", snap.title);
        let row = outside_popovers(lead_row(&page, &snap.title));
        for word in OPEN_WORDS {
            assert!(!row.contains(word), "{}: {word}: {row}", snap.title);
        }
    }
    // The banner on its own page says it's held as the chip does.
    for (snap, banner) in [
        (&held, "<b>Held: manual reviews.</b>"),
        (&reaches, "<b>Held: <code>.claude</code> changes.</b>"),
    ] {
        let own = f.get(&format!("/pr/org/repo/{}", snap.key.number)).await;
        assert!(own.body.contains(banner), "{}: {}", snap.title, own.body);
        assert!(!own.body.contains("Review queued."), "{}", own.body);
    }
    assert!(
        lead_row(&page, "Has drafts").contains(r#"<span class="sig post">1 to post</span>"#),
        "{page}"
    );
    let (rows, _) = pop_counts(&page, "lb-bar-pop");
    let rows: Vec<(u32, &str)> = rows.iter().map(|(n, w)| (*n, w.as_str())).collect();
    assert_eq!(
        rows,
        [
            (1, "drafted"),
            (1, "left"),
            (2, "held"),
            (1, "running or queued"),
            (1, "not polled")
        ]
    );
    // The index says how many more aren't polled than the segment counts.
    let index = f.get("/").await.body;
    let row = group_row(list_of(&index, "owed"), label);
    assert!(
        row.contains(r#"<p class="lb-about">5 more not polled</p>"#),
        "{row}"
    );
    let panel = slack_panel(&page);
    assert!(panel.contains(">hygiene\n"), "{panel}");
    for line in [
        ":memo: Has drafts",
        ":eyes: Is held",
        ":eyes: Is running",
        ":hourglass: Has failed",
        ":eyes: Reaches claude",
        "Has nothing",
    ] {
        assert!(panel.contains(&format!("\n{line} http")), "{line}: {panel}");
    }
}

#[tokio::test]
async fn a_member_polled_again_says_what_github_says() {
    for (kind, author) in KINDS {
        let f = fixture(false).await;
        let label = f.group_of_kind("hygiene", kind);
        let snap = PrSnapshot {
            reviews: vec![],
            threads: vec![],
            ..telling(71, author, 1)
        };
        f.label_pr(label, &snap);
        let href = format!("/labels/{label}");
        let polled = tags_of(lead_row(&f.get(&href).await.body, &snap.title))
            .into_iter()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        assert!(polled.contains(&"Conflicts".to_owned()), "{polled:?}");
        f.drop_from_search(&snap);
        let page = f.get(&href).await.body;
        assert_eq!(chips(&f, &page, &snap).await, ["Not polled"]);
        // The refresh Poll again asks for finds it.
        f.label_pr(label, &snap);
        let page = f.get(&href).await.body;
        assert_eq!(chips(&f, &page, &snap).await, polled);
        assert!(!page.contains(" not polled: "), "{page}");
    }
}

/// What's pushed may have changed, so there's nothing to hold a local copy
/// against.
#[tokio::test]
async fn an_unpolled_pr_of_yours_has_no_local_tags() {
    let f = fixture(false).await;
    let label = f.group_of_kind("hygiene", LabelKind::Mine);
    let snap = telling(71, "me", 0);
    f.label_pr(label, &snap);
    let copy = LocalCopy {
        pushed_head: Some(snap.head_sha.clone()),
        ..LocalCopy::new(Code::Ahead)
    };
    let report = Report {
        copies: vec![(snap.key.clone(), copy)].into_iter().collect(),
        sections: Vec::new(),
    };
    f.local.send_replace(Arc::new(Locals(vec![Asked {
        checkout: LocalCheckout {
            path: "/src/green-hill".into(),
            repos: vec![snap.key.repo.clone()],
            tool: LocalTool::Command(vec!["/opt/spin".into()]),
        },
        answer: Some(Answer::new(report, SystemTime::UNIX_EPOCH, None)),
        failed: None,
    }])));
    let read = async || {
        let page = f.get(&format!("/labels/{label}")).await.body;
        let own = f.get("/pr/org/repo/71").await.body;
        [
            lead_row(&page, &snap.title).to_owned(),
            meta_of(&own).to_owned(),
        ]
    };
    for html in read().await {
        assert!(html.contains(">Unpushed<"), "{html}");
    }
    // Over the cap it's still open, as far as the store knows.
    f.store().unpin(&snap.key).unwrap();
    for html in read().await {
        assert!(!html.contains("Unpushed"), "{html}");
        assert!(!html.contains("/src/green-hill"), "{html}");
    }
}
