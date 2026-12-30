//! A PR's status chip, wherever it's shown: the index, a group's page, the
//! PR's own page and Copy for Slack.

use sanic_core::{pr::ClosedAs, run::Revision, state::RequiredChecks};
use sanic_store::LabelKind;

use super::*;

/// What GitHub last said of a PR: its review decision, merge state and
/// checks.
pub(super) type LastSaid = (&'static str, &'static str, &'static str);

/// Each way a PR can have stood when it merged, as last polled.
pub(super) const STALE: [(&str, LastSaid); 3] = [
    ("Collect every ring", ("APPROVED", "CLEAN", "SUCCESS")),
    ("Run the loop", ("CHANGES_REQUESTED", "BLOCKED", "FAILURE")),
    ("Bounce on a spring", ("APPROVED", "BLOCKED", "PENDING")),
];

/// `snap` with a question of dave's that waits on `me`, reviewed by carol
/// and by you before the head.
pub(super) fn stale(snap: PrSnapshot, (decision, merge, checks): LastSaid) -> PrSnapshot {
    let said = |id: &str, author: &str, at: &str| Comment {
        id: format!("{id}-{}", snap.key.number),
        author: author.into(),
        body: "How fast?".into(),
        created_at: at.into(),
        url: None,
        by_bot: false,
        reacted_at: None,
        published_at: None,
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
pub(super) const OPEN_WORDS: [&str; 11] = [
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
pub(super) fn outside_popovers(row: &str) -> String {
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
    let my_page = f.get(&format!("/groups/{mine}")).await.body;
    let their_page = f.get(&format!("/groups/{theirs}")).await.body;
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
        let page = f.get(&format!("/groups/{label}")).await.body;
        let panel = slack_panel(&page);
        for (title, _) in STALE {
            assert!(panel.contains(&format!("\n:merged: {title} ")), "{panel}");
        }
    }
}

/// A review by `author` of `commit`.
pub(super) fn review(author: &str, state: ReviewState, commit: &str) -> Review {
    Review {
        id: format!("{author}-{commit}"),
        author: author.into(),
        state,
        body: "Fast.".into(),
        submitted_at: "2026-09-22T00:00:00Z".into(),
        commit: Some(commit.into()),
        by_bot: false,
    }
}

/// The same chip and tags lead a PR's row and its page.
pub(super) async fn chips(f: &Fixture, index: &str, snap: &PrSnapshot) -> Vec<String> {
    let row = tags_of(lead_row(index, &snap.title));
    let href = format!("/pr/org/repo/{}", snap.key.number);
    let page = f.get(&href).await.body;
    let meta = meta_of(&page);
    let header: Vec<&str> = meta
        .split(r#"<span class="stag "#)
        .skip(1)
        .map(|tag| &tag[position(tag, ">") + 1..position(tag, "</span>")])
        .collect();
    assert_eq!(header, row, "{}", snap.title);
    row.into_iter().map(ToOwned::to_owned).collect()
}

#[tokio::test]
async fn others_prs_say_whether_you_verified_them() {
    use ReviewState::{Approved, ChangesRequested, Commented};
    let f = fixture(false).await;
    let theirs = |number, title: &str, requested, reviews: Vec<Review>| PrSnapshot {
        review_requested: requested,
        reviews,
        ..snapshot(number, "tails", title)
    };
    let with = |snap: PrSnapshot, merge: &str, checks: &str| PrSnapshot {
        merge_state: Some(merge.into()),
        checks: Some(checks.into()),
        ..snap
    };
    let bot = Review {
        by_bot: true,
        ..review("robotnik", Approved, "head105")
    };
    let cases = [
        (
            theirs(
                101,
                "Knuckles approved",
                true,
                vec![review("knuckles", Approved, "head101")],
            ),
            &["Approved by others"][..],
            "Nothing to do now",
        ),
        (
            theirs(
                102,
                "You asked",
                false,
                vec![review("me", ChangesRequested, "head102")],
            ),
            &["Waiting on author"],
            "Nothing to do now",
        ),
        (
            theirs(
                103,
                "Pushed since",
                true,
                vec![review("me", Commented, "old")],
            ),
            &["Needs re-review"],
            "In flight",
        ),
        (
            theirs(
                104,
                "You said so",
                false,
                vec![review("me", Commented, "head104")],
            ),
            &["You commented"],
            "Nothing to do now",
        ),
        (
            theirs(105, "Only a robot approved", true, vec![bot]),
            &["Not reviewed"],
            "In flight",
        ),
        (
            with(
                theirs(106, "Runs into a wall", true, vec![]),
                "DIRTY",
                "FAILURE",
            ),
            &["Not reviewed", "Conflicts"],
            "In flight",
        ),
    ];
    for (snap, ..) in &cases {
        f.store().record_whole(snap, "me", "default", &[]).unwrap();
    }
    let index = f.get("/?archived=true").await.body;
    for (snap, tags, group) in &cases {
        assert_eq!(chips(&f, &index, snap).await, *tags, "{}", snap.title);
        assert_eq!(group_of(&index, &snap.title), *group, "{}", snap.title);
    }
    // Their failing checks are beside who reviewed it, never the chip.
    let row = lead_row(&index, "Runs into a wall");
    assert!(
        row.contains(r#"<span class="sig cifail">ci failing</span>"#),
        "{row}"
    );
}

/// A row's status and the tags with it, and the cells after them.
fn status_cell(row: &str) -> (&str, &str) {
    let cells = &row[row.find(r#"<span class="x">"#).unwrap()..];
    cells.split_at(cells.find(r#"<span class="t"#).unwrap())
}

/// Only a PR's required checks pick its status. An optional one that fails is
/// a tag beside it, and an optional one under way nothing. Copy for Slack
/// says nothing of either kind.
#[tokio::test]
#[allow(clippy::too_many_lines, reason = "a table of every case")]
async fn optional_checks_dont_hide_where_a_pr_stands() {
    // Focus opens its popover, not only hover, so a key or a tap does too.
    let signals = |html: &str, number: u32, word: &str| {
        let pid = format!("ciopt-org/repo#{number}");
        let opener =
            format!(r#"<span class="sig ciopt" tabindex="0" aria-describedby="{pid}">{word}<svg"#);
        let pop = format!(
            r#"<span class="pop" role="tooltip" id="{pid}">The required checks passed: only optional ones are failing</span>"#
        );
        assert_eq!(html.contains(&opener), html.contains(&pop), "{html}");
        html.contains(&opener)
    };
    let f = fixture(false).await;
    let name = sanic_core::label::LabelName::parse("Marble zone").unwrap();
    let label = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    let passed = |optional_failing| Some(RequiredChecks::Passed { optional_failing });
    let approved = Some("APPROVED");
    let cases = [
        // Title, decision, merge state, combined checks, required ones; then
        // its chip, its filter value for CI, and its emoji.
        (
            (
                "Ring one",
                approved,
                "BLOCKED",
                "FAILURE",
                Some(RequiredChecks::Failing),
            ),
            ("CI failing", Some("ci-failing"), ":white_check_mark:"),
        ),
        (
            (
                "Ring two",
                approved,
                "BLOCKED",
                "FAILURE",
                Some(RequiredChecks::Pending),
            ),
            ("CI pending", None, ":white_check_mark:"),
        ),
        (
            ("Ring three", approved, "UNSTABLE", "FAILURE", passed(true)),
            (
                "Mergeable",
                Some("optional-ci-failing"),
                ":white_check_mark:",
            ),
        ),
        (
            ("Ring four", None, "BLOCKED", "FAILURE", passed(true)),
            (
                "Needs review",
                Some("optional-ci-failing"),
                ":hourglass_flowing_sand:",
            ),
        ),
        (
            ("Ring five", approved, "UNSTABLE", "PENDING", passed(false)),
            ("Mergeable", None, ":white_check_mark:"),
        ),
        // None is required, or it isn't known which are.
        (
            ("Ring six", approved, "UNSTABLE", "FAILURE", None),
            ("CI failing", Some("ci-failing"), ":white_check_mark:"),
        ),
        (
            ("Ring seven", approved, "UNSTABLE", "PENDING", None),
            ("CI pending", None, ":white_check_mark:"),
        ),
    ];
    let snap = |number, author: &str, said: (&str, Option<&str>, &str, &str, _)| PrSnapshot {
        review_decision: said.1.map(Into::into),
        merge_state: Some(said.2.into()),
        checks: Some(said.3.into()),
        required_checks: said.4,
        ..snapshot(number, author, said.0)
    };
    for (number, (said, _)) in (201..).zip(cases) {
        f.label_pr(label, &snap(number, "me", said));
    }
    let index = f.get("/").await.body;
    let group = f.get(&format!("/groups/{label}")).await.body;
    let by_required = f.get("/?state=ci-failing").await.body;
    let by_optional = f.get("/?state=optional-ci-failing").await.body;
    for (number, ((title, ..), (chip, filter, emoji))) in (201..).zip(cases) {
        let optional = filter == Some("optional-ci-failing");
        for page in [&index, &group] {
            assert_eq!(lead_of(page, title).1, chip, "{title}");
            let row = lead_row(page, title);
            let (status, rest) = status_cell(row);
            assert_eq!(signals(status, number, "ci failing"), optional, "{row}");
            assert!(!rest.contains("ciopt"), "{row}");
            // Failing required checks are the chip's to say.
            assert!(!row.contains("cifail") && !row.contains("cipend"), "{row}");
        }
        let link = format!(r#"title="{title}""#);
        assert_eq!(
            by_required.contains(&link),
            filter == Some("ci-failing"),
            "{title}"
        );
        assert_eq!(by_optional.contains(&link), optional, "{title}");
        assert_eq!(emoji_of(slack_panel(&group), title), emoji, "{title}");

        let page = f.get(&format!("/pr/org/repo/{number}")).await.body;
        let meta = meta_of(&page);
        assert_eq!(signals(meta, number, "CI failing"), optional, "{meta}");
        assert_eq!(
            meta.contains(r#"<span class="ok">CI passing</span>"#),
            title == "Ring five",
            "{meta}"
        );
    }
    // With nothing reported, its header still says what it waits for.
    let unreported = PrSnapshot {
        checks: None,
        ..snap(
            212,
            "me",
            (
                "Ring nine",
                None,
                "BLOCKED",
                "",
                Some(RequiredChecks::Pending),
            ),
        )
    };
    f.store()
        .record_whole(&unreported, "me", "default", &[])
        .unwrap();
    let page = f.get("/pr/org/repo/212").await.body;
    let meta = meta_of(&page);
    assert!(meta.contains("CI pending"), "{meta}");

    let ready = f.get("/?status=ready").await.body;
    let waiting = f.get("/?status=waiting").await.body;
    assert!(ready.contains(r#"title="Ring three""#), "{ready}");
    assert!(waiting.contains(r#"title="Ring four""#), "{waiting}");
    assert_eq!(
        bar_aria(&group),
        "0 changes requested, 2 ci failing, 0 drafted, 0 commented, 1 needs review, \
         0 needs re-review, 2 approved, 2 mergeable, 0 draft, 0 not polled, 0 merged, 0 closed"
    );

    // Someone else's says it too.
    let theirs = PrSnapshot {
        review_requested: true,
        ..snap(
            211,
            "tails",
            ("Ring eight", None, "BLOCKED", "FAILURE", passed(true)),
        )
    };
    f.store()
        .record_whole(&theirs, "me", "default", &[])
        .unwrap();
    let index = f.get("/").await.body;
    let row = lead_row(&index, "Ring eight");
    let (status, rest) = status_cell(row);
    assert!(
        signals(status, 211, "ci failing") && !rest.contains("ciopt") && !row.contains("cifail"),
        "{row}"
    );
}

/// What's stored of a finished or unpolled PR's checks may be out of date.
#[tokio::test]
async fn optional_checks_show_only_while_polled_and_open() {
    let f = fixture(false).await;
    let name = sanic_core::label::LabelName::parse("Marble zone").unwrap();
    let label = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    let failing = |number, title: &str| PrSnapshot {
        review_decision: Some("APPROVED".into()),
        merge_state: Some("UNSTABLE".into()),
        checks: Some("FAILURE".into()),
        required_checks: Some(RequiredChecks::Passed {
            optional_failing: true,
        }),
        updated_at: Some("2026-01-01T00:00:00Z".into()),
        ..snapshot(number, "me", title)
    };
    let titles = ["Still open", "Gone quiet", "Landed"];
    let snaps: Vec<PrSnapshot> = (221..).zip(titles).map(|(n, t)| failing(n, t)).collect();
    for snap in &snaps {
        f.label_pr(label, snap);
    }
    let shown = async || {
        let page = f.get(&format!("/groups/{label}")).await.body;
        titles.map(|title| lead_row(&page, title).contains("ciopt"))
    };
    assert_eq!(shown().await, [true, true, true]);
    f.store().unpin(&snaps[1].key).unwrap();
    f.store()
        .mark_closed(&snaps[2].key, sanic_core::pr::ClosedAs::Merged, "me")
        .unwrap();
    assert_eq!(shown().await, [true, false, false]);
}

#[tokio::test]
async fn conflicts_on_your_pr_need_you_approved_or_not() {
    let f = fixture(false).await;
    let mine =
        |number, title: &str, decision: Option<&str>, merge: &str, checks: &str| PrSnapshot {
            review_decision: decision.map(Into::into),
            merge_state: Some(merge.into()),
            checks: Some(checks.into()),
            ..snapshot(number, "me", title)
        };
    let approved = Some("APPROVED");
    let mut draft = mine(114, "Draft in the way", None, "DIRTY", "SUCCESS");
    draft.is_draft = true;
    let cases = [
        (
            mine(111, "Approved, in the way", approved, "DIRTY", "SUCCESS"),
            &["Approved", "Conflicts"][..],
            "Needs you",
        ),
        (
            mine(112, "Unreviewed, in the way", None, "DIRTY", "SUCCESS"),
            &["Needs review", "Conflicts"],
            "Needs you",
        ),
        (
            mine(113, "Unreviewed, failing", None, "BLOCKED", "FAILURE"),
            &["Needs review"],
            "Waiting on reviewers",
        ),
        (draft, &["Draft", "Conflicts"], "Needs you"),
        (
            mine(115, "GitHub hasn't said", approved, "UNKNOWN", "SUCCESS"),
            &["Approved"],
            "Ready",
        ),
    ];
    for (snap, ..) in &cases {
        f.store().record_whole(snap, "me", "default", &[]).unwrap();
    }
    let index = f.get("/").await.body;
    for (snap, tags, group) in &cases {
        assert_eq!(chips(&f, &index, snap).await, *tags, "{}", snap.title);
        assert_eq!(group_of(&index, &snap.title), *group, "{}", snap.title);
    }
    let row = lead_row(&index, "Unreviewed, failing");
    assert!(
        row.contains(r#"<span class="sig cifail">ci failing</span>"#),
        "{row}"
    );
}

/// Questions on your approved PR go beside what its approval says, and it
/// still needs you wherever it did.
#[tokio::test]
async fn your_approved_pr_with_questions_says_approved_and_still_needs_you() {
    let f = fixture(false).await;
    let asked = |number, title: &str, merge, checks| {
        stale(snapshot(number, "me", title), ("APPROVED", merge, checks))
    };
    let mut draft = asked(166, "Unfinished loop", "CLEAN", "SUCCESS");
    draft.is_draft = true;
    let cases = [
        (
            asked(161, "Clean loop", "CLEAN", "SUCCESS"),
            &["Approved", "1 to answer"][..],
            "mergeable",
        ),
        (
            asked(162, "Broken loop", "UNSTABLE", "FAILURE"),
            &["CI failing", "1 to answer"],
            "approved",
        ),
        (
            asked(163, "Slow loop", "BLOCKED", "PENDING"),
            &["CI pending", "1 to answer"],
            "approved",
        ),
        (
            asked(164, "Late loop", "BEHIND", "SUCCESS"),
            &["Behind base", "1 to answer"],
            "approved",
        ),
        (
            asked(165, "Walled loop", "DIRTY", "SUCCESS"),
            &["Approved", "1 to answer", "Conflicts"],
            "approved",
        ),
        (draft, &["Approved", "1 to answer", "Draft"], "approved"),
        (
            asked(167, "Drafted loop", "CLEAN", "SUCCESS"),
            &["1 draft", "1 to answer"],
            "mergeable",
        ),
        (
            asked(168, "Accepted loop", "CLEAN", "SUCCESS"),
            &["1 to post", "1 to answer"],
            "mergeable",
        ),
    ];
    for (snap, ..) in &cases {
        f.store().record_whole(snap, "me", "default", &[]).unwrap();
    }
    reviewed_pr(&f, &cases[6].0, &["pending"]);
    reviewed_pr(&f, &cases[7].0, &["accepted"]);
    let index = f.get("/").await.body;
    let needs = f.get("/?status=needs-you").await.body;
    for (snap, tags, state) in &cases {
        let title = &snap.title;
        assert_eq!(chips(&f, &index, snap).await, *tags, "{title}");
        assert_eq!(group_of(&index, title), "Needs you", "{title}");
        let row = lead_row(&index, title);
        assert!(row.contains(r#"<span class="t wants">"#), "{row}");
        // The tag says it, so the status cell doesn't.
        assert_eq!(row.matches("to answer").count(), 1, "{row}");
        assert!(needs.contains(&format!(r#"title="{title}""#)), "{title}");
        let by_state = f.get(&format!("/?state={state}")).await.body;
        assert!(by_state.contains(&format!(r#"title="{title}""#)), "{title}");
    }
    assert_eq!(
        lead_of(&index, "Clean loop"),
        owned("t-asked s-ring", "Approved")
    );
    let tag = r#"<span class="stag mod t-need" title="comments by others you haven't answered">1 to answer</span>"#;
    assert!(lead_row(&index, "Clean loop").contains(tag), "{index}");
    // The chip's popover keeps what `Mergeable` would have said.
    let would = "approved, and GitHub would merge it now, but someone waits on your answer";
    assert!(lead_row(&index, "Clean loop").contains(would), "{index}");
    assert!(!lead_row(&index, "Walled loop").contains(would), "{index}");

    // Hiding approved PRs hides it with them, as before.
    f.store().set_hide_approved(true).unwrap();
    let index = f.get("/").await.body;
    assert!(!index.contains(r#"title="Clean loop""#), "{index}");
}

#[tokio::test]
async fn deciding_a_draft_redraws_the_headers_chip_with_it() {
    let f = fixture(false).await;
    let page = f.get("/pr/org/repo/7").await.body;
    assert!(meta_of(&page).contains(">3 drafts</span>"), "{page}");
    assert!(!page.contains("hx-swap-oob"), "{page}");
    let token = f.token();
    let uri = format!("/drafts/{}/status", f.drafts[0]);
    let req = form(&uri).header("hx-request", "true");
    let fields = [("status", "rejected"), ("csrf", token.as_str())];
    let answer = f.send(req.body(encode(&fields)).unwrap()).await;
    assert!(
        answer.body.contains(&format!(
            r#"<span id="prstatus" hx-swap-oob="true">{}</span>"#,
            stag("t-need s-check", "2 drafts")
        )),
        "{}",
        answer.body
    );
}

#[tokio::test]
async fn a_review_groups_bar_counts_by_the_chips_status() {
    let f = fixture(false).await;
    let label = f.new_label("Chemical plant", None);
    for (number, requested, by, state, commit) in [
        (121, true, "knuckles", ReviewState::Approved, "head121"),
        (122, true, "me", ReviewState::Commented, "old"),
        (123, false, "me", ReviewState::ChangesRequested, "head123"),
    ] {
        let snap = PrSnapshot {
            review_requested: requested,
            reviews: vec![review(by, state, commit)],
            ..snapshot(number, "tails", "Pipes")
        };
        f.label_pr(label, &snap);
    }
    let page = f.get(&format!("/groups/{label}")).await.body;
    let (rows, _) = pop_counts(&page, "lb-bar-pop");
    let counted: Vec<(u32, &str)> = rows.iter().map(|(n, w)| (*n, w.as_str())).collect();
    assert_eq!(
        counted,
        [
            (1, "needs re-review"),
            (1, "approved by others"),
            (1, "posted")
        ],
        "{page}"
    );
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

/// A thread with your comment from `at` first, or a question of dave's.
fn thread(id: &str, author: &str, at: &str) -> Thread {
    let base = stale(snapshot(1, "alice", "Rings"), STALE[0].1);
    let mut thread = base.threads[0].clone();
    thread.id = id.into();
    thread.comments.truncate(1);
    thread.comments[0].id = format!("c-{id}");
    thread.comments[0].author = author.into();
    thread.comments[0].created_at = at.into();
    thread
}

#[tokio::test]
async fn a_bare_thread_reply_isnt_your_review_but_inline_comments_are() {
    let f = fixture(false).await;
    let label = f.new_label("Marble garden", None);
    let empty = |number: u32, at: &str| Review {
        id: format!("empty-{number}"),
        submitted_at: at.into(),
        body: String::new(),
        ..review("me", ReviewState::Commented, &format!("head{number}"))
    };
    let asked = Review {
        id: "asked".into(),
        ..review("me", ReviewState::ChangesRequested, "old")
    };
    let later = "2026-09-23T00:00:00Z";
    let theirs = |number, title: &str, reviews: Vec<Review>, threads: Vec<Thread>| PrSnapshot {
        reviews,
        threads,
        ..snapshot(number, "tails", title)
    };
    let cases = [
        (
            // You asked for changes, it was pushed, and you answered dave.
            theirs(
                151,
                "Replied since",
                vec![asked, empty(151, later)],
                vec![thread("t151", "dave", "2026-09-21T00:00:00Z")],
            ),
            "Needs re-review",
        ),
        (
            theirs(
                152,
                "Only replied",
                vec![empty(152, later)],
                vec![thread("t152", "dave", "2026-09-21T00:00:00Z")],
            ),
            "Not reviewed",
        ),
        (
            theirs(
                153,
                "Inline alone",
                vec![empty(153, later)],
                vec![thread("t153", "me", "2026-09-22T12:00:00Z")],
            ),
            "Not approved",
        ),
    ];
    for (snap, _) in &cases {
        f.label_pr(label, snap);
    }
    let page = f.get(&format!("/groups/{label}")).await.body;
    for (snap, word) in &cases {
        let tags = tags_of(lead_row(&page, &snap.title));
        assert_eq!(tags.first(), Some(word), "{}", snap.title);
    }
    let aria = bar_aria(&page);
    for count in ["1 left", "1 needs re-review", "1 posted"] {
        assert!(aria.contains(count), "{count}: {aria}");
    }
    let panel = slack_panel(&page);
    assert!(panel.contains(">Marble garden\n"), "{panel}");
    for (title, emoji) in [
        ("Replied since", ":large_blue_circle:"),
        ("Only replied", ":hourglass:"),
        ("Inline alone", ":speech_balloon:"),
    ] {
        assert_eq!(emoji_of(panel, title), emoji, "{title}");
    }
}

#[tokio::test]
async fn your_review_and_a_run_count_before_someone_elses_approval() {
    let f = fixture(false).await;
    let label = f.new_label("Ice cap", None);
    let approved = |number: u32, title: &str, yours: Option<Review>| PrSnapshot {
        review_requested: true,
        reviews: [
            Some(review(
                "knuckles",
                ReviewState::Approved,
                &format!("head{number}"),
            )),
            yours,
        ]
        .into_iter()
        .flatten()
        .collect(),
        ..snapshot(number, "tails", title)
    };
    let on_head = review("me", ReviewState::Commented, "head161");
    f.label_pr(label, &approved(161, "You read it", Some(on_head)));
    f.label_pr(label, &approved(162, "Nobody else", None));
    let running = approved(163, "Being read", None);
    f.label_pr(label, &running);
    let run = queue(&f, &running);
    f.store().claim_run(run).unwrap();
    // A run on its head has a draft for you.
    let old = review("me", ReviewState::Commented, "old");
    let drafted = PrSnapshot {
        reviews: vec![old],
        ..snapshot(164, "tails", "Read again")
    };
    f.label_pr(label, &drafted);
    reviewed_pr(&f, &drafted, &["pending"]);

    let page = f.get(&format!("/groups/{label}")).await.body;
    let aria = bar_aria(&page);
    for count in [
        "1 drafted",
        "1 running or queued",
        "1 approved by others",
        "1 posted",
        "0 needs re-review",
    ] {
        assert!(aria.contains(count), "{count}: {aria}");
    }
}

/// A PR whose request bob, in the team that was asked, cleared by saying
/// `body`.
fn teammate_cleared(number: u32, title: &str, body: &str) -> PrSnapshot {
    let mut snap = cleared_request(number, title, backend_team(), ReviewState::Commented);
    snap.reviews[0].author = "bob".into();
    snap.reviews[0].body = body.into();
    snap
}

/// Words that say what you did, which you haven't.
const YOURS: [&str; 4] = [
    "Needs re-review",
    "You commented",
    "You approved",
    "Waiting on author",
];

/// You never reviewed it, so it says it isn't approved, whatever its author
/// pushes, and that nothing of yours is on it.
#[tokio::test]
async fn a_pr_a_teammate_cleared_isnt_approved_before_and_after_a_push() {
    for body in ["", "Have you tried going faster?"] {
        let f = fixture(false).await;
        let label = f.new_label("Oil ocean", None);
        let mut listed = teammate_cleared(201, "On its own", body);
        let mut grouped = teammate_cleared(202, "In a group", body);
        for head in ["first", "second"] {
            for snap in [&mut listed, &mut grouped] {
                snap.head_sha = format!("{head}{}", snap.key.number);
            }
            f.store()
                .record_whole(&listed, "me", "default", &[])
                .unwrap();
            f.label_pr(label, &grouped);

            let ink = owned("t-need s-ring", "Not approved");
            let index = f.get("/").await.body;
            assert_eq!(group_of(&index, "On its own"), "Needs you");
            assert_eq!(lead_of(&index, "On its own"), ink, "{head}: {body:?}");
            let group = f.get(&format!("/groups/{label}")).await.body;
            assert_eq!(lead_of(&group, "In a group"), ink, "{head}: {body:?}");
            let page = f.get("/pr/org/repo/201").await.body;
            assert!(
                meta_of(&page).contains(&stag("t-need s-ring", "Not approved")),
                "{page}"
            );
            for html in [
                lead_row(&index, "On its own"),
                lead_row(&group, "In a group"),
                &page,
            ] {
                let html = html.replace("&#39;", "'");
                assert!(html.contains(TEAMMATE_CLEARED_NOTE), "{html}");
                for word in YOURS {
                    assert!(!html.contains(word), "{word}: {html}");
                }
            }
            let aria = bar_aria(&group);
            for count in ["1 left", "0 needs re-review", "0 posted"] {
                assert!(aria.contains(count), "{count}: {aria}");
            }
            let panel = slack_panel(&group);
            assert!(panel.contains(">Oil ocean\n"), "{panel}");
            assert_eq!(emoji_of(panel, "In a group"), ":hourglass:");
        }
    }
}

/// A review of it under way doesn't hide that nobody has approved it, though
/// the group's bar counts it as that. One you must start does.
#[tokio::test]
async fn a_queued_review_of_a_pr_a_teammate_cleared_leads_only_while_held() {
    for manual in [false, true] {
        let f = fixture(manual).await;
        let label = f.new_label("Oil ocean", None);
        let mut snap = teammate_cleared(211, "Slick", "");
        // Pushed since, or the head would be skipped as reviewed.
        snap.head_sha = "newer".into();
        f.label_pr(label, &snap);
        f.store()
            .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(&[]))
            .unwrap();
        queue(&f, &snap);
        let page = f.get(&format!("/groups/{label}")).await.body;
        let (word, count) = if manual {
            ("Held", "1 held")
        } else {
            ("Not approved", "1 running or queued")
        };
        assert_eq!(lead_of(&page, "Slick").1, word);
        assert!(bar_aria(&page).contains(count), "{}", bar_aria(&page));
        assert_eq!(emoji_of(slack_panel(&page), "Slick"), ":eyes:");
        let row = lead_row(&page, "Slick").replace("&#39;", "'");
        assert!(row.contains(TEAMMATE_CLEARED_NOTE), "{row}");
    }
}

/// Queues a review of `snap`'s head, and says which run it is.
pub(super) fn queue(f: &Fixture, snap: &PrSnapshot) -> i64 {
    f.store()
        .queue_review(&ReviewRequest {
            key: snap.key.clone(),
            author: snap.author.clone(),
            profile: "default".into(),
            head_sha: snap.head_sha.clone(),
            base_sha: snap.base_sha.clone(),
            trigger: ReviewTrigger::Requested,
        })
        .unwrap()
        .unwrap()
        .id
}

/// A push review can repeat what you posted on an older head, which its
/// drafts then have as posted: that's no review of the new one.
#[tokio::test]
async fn a_posted_draft_carried_to_a_new_head_isnt_a_review_of_it() {
    let f = fixture(false).await;
    let label = f.new_label("Launch base", None);
    let snap = PrSnapshot {
        reviews: vec![review("me", ReviewState::Commented, "head171")],
        review_requested: false,
        ..snapshot(171, "tails", "Said before")
    };
    f.label_pr(label, &snap);
    let result = ReviewResult {
        summary: "Fine.".into(),
        summary_note: None,
        verdict: Verdict::Comment,
        comments: vec![],
        session_id: Some("sess".into()),
        transcript_path: String::new(),
        resumed_from: None,
    };
    let first = queue(&f, &snap);
    let summary = {
        let mut store = f.store();
        store.claim_run(first).unwrap();
        store.finish_review(first, &result).unwrap();
        let id = store.drafts(first).unwrap()[0].id;
        store.mark_posted(&[id]).unwrap();
        id
    };
    let page = f.get(&format!("/groups/{label}")).await.body;
    assert_eq!(lead_of(&page, "Said before").1, "You commented");

    let pushed = PrSnapshot {
        head_sha: "newer".into(),
        ..snap
    };
    f.label_pr(label, &pushed);
    let second = queue(&f, &pushed);
    {
        let mut store = f.store();
        store.claim_run(second).unwrap();
        let (revision, basis) = revising(first, summary);
        store
            .finish_revision(second, &result, &revision, &basis)
            .unwrap();
        assert_eq!(store.drafts(second).unwrap()[0].status, "posted");
    }
    let page = f.get(&format!("/groups/{label}")).await.body;
    assert_eq!(lead_of(&page, "Said before").1, "Needs re-review");
    let aria = bar_aria(&page);
    assert!(
        aria.contains("1 needs re-review") && aria.contains("0 posted"),
        "{aria}"
    );

    // Pushed again, and that head's review says more than it repeats.
    let more = ReviewResult {
        comments: vec![comment("src/lib.rs", 3, Side::Right, "Hm.", false)],
        ..result
    };
    let again = PrSnapshot {
        head_sha: "newest".into(),
        ..pushed
    };
    f.label_pr(label, &again);
    let third = queue(&f, &again);
    {
        let mut store = f.store();
        store.claim_run(third).unwrap();
        let (revision, basis) = revising(first, summary);
        store
            .finish_revision(third, &more, &revision, &basis)
            .unwrap();
    }
    let page = f.get(&format!("/groups/{label}")).await.body;
    assert_eq!(lead_of(&page, "Said before").1, "1 draft");
    let aria = bar_aria(&page);
    assert!(
        aria.contains("1 drafted") && aria.contains("0 posted"),
        "{aria}"
    );
    let panel = slack_panel(&page);
    assert!(panel.contains(">Launch base\n"), "{panel}");
    assert_eq!(emoji_of(panel, "Said before"), ":memo:");
}

/// What revises run `of`, whose summary draft `summary` it repeats.
fn revising(of: i64, summary: i64) -> (Revision, Basis) {
    let revision = Revision {
        source_run: of,
        revises: of,
        session_id: "sess".into(),
        instruction: String::new(),
        baseline: vec![],
        draft: None,
    };
    let basis = Basis {
        summary: Some(summary),
        ..Basis::default()
    };
    (revision, basis)
}

/// Manual reviews hold it whatever its head's check finds, so nothing says
/// that it only waits for that.
#[tokio::test]
async fn a_held_review_whose_head_is_unchecked_says_you_start_it() {
    for manual in [true, false] {
        let f = fixture(manual).await;
        queue_pr(&f, 181, "Hidden palace", None);
        let index = f.get("/").await.body;
        let row = lead_row(&index, "Hidden palace");
        let word = if manual { "Held" } else { "Checking .claude" };
        assert_eq!(lead_of(&index, "Hidden palace").1, word);
        let page = f.get("/pr/org/repo/181").await.body;
        let card = f.get("/pr/org/repo/181/review-now").await.body;
        let (popover, note) = (
            "; manual reviews hold it until you start it (r)",
            "Manual reviews hold its review until you start it (r).",
        );
        let waits = "its review waits until that's done";
        assert_eq!(row.contains(popover), manual, "{row}");
        assert_eq!(
            row.contains("; waits until its head is checked"),
            !manual,
            "{row}"
        );
        for html in [row, &page] {
            assert_eq!(html.contains(note), manual, "{html}");
            assert_eq!(html.contains(waits), !manual, "{html}");
        }
        assert!(!manual || !card.contains(waits), "{card}");
    }
}

/// An unanswered comment leads your PR's chip unless an approval stands, but
/// the bar and Copy for Slack go by its reviewers' decision while there is one.
#[tokio::test]
async fn a_group_of_yours_reports_a_decision_over_an_unanswered_comment() {
    let f = fixture(false).await;
    let label = unanswered_group(&f);
    let page = f.get(&format!("/groups/{label}")).await.body;
    for (title, tags) in [
        ("Act one", &["1 to answer"][..]),
        ("Act two", &["1 to answer"]),
        ("Act three", &["Approved", "1 to answer"]),
        ("Act four", &["CI failing", "1 to answer"]),
        ("Act five", &["Behind base", "1 to answer"]),
        ("Act six", &["1 to answer"]),
        ("Act seven", &["1 to answer", "Draft"]),
    ] {
        assert_eq!(tags_of(lead_row(&page, title)), tags, "{title}");
    }
    assert_eq!(
        bar_aria(&page),
        "1 changes requested, 1 ci failing, 0 drafted, 2 commented, 0 needs review, \
         1 needs re-review, 1 approved, 1 mergeable, 0 draft, 0 not polled, 0 merged, 0 closed"
    );
    let panel = slack_panel(&page);
    for (title, emoji) in [
        ("Act one", ":warning:"),
        ("Act two", ":warning: :large_blue_circle:"),
        ("Act three", ":white_check_mark:"),
        ("Act four", ":white_check_mark:"),
        ("Act five", ":white_check_mark:"),
        ("Act six", ":speech_balloon:"),
        ("Act seven", ":speech_balloon: :construction:"),
    ] {
        assert_eq!(emoji_of(panel, title), emoji, "{title}");
    }
    assert!(panel.contains(">sky sanctuary\n"), "{panel}");
}

/// PRs of yours with a comment to answer: the title, what GitHub last said,
/// whether it's a draft, and whether you pushed since changes were
/// requested.
const UNANSWERED: [(&str, LastSaid, bool, bool); 7] = [
    (
        "Act one",
        ("CHANGES_REQUESTED", "BLOCKED", "SUCCESS"),
        false,
        false,
    ),
    (
        "Act two",
        ("CHANGES_REQUESTED", "BLOCKED", "SUCCESS"),
        false,
        true,
    ),
    ("Act three", ("APPROVED", "CLEAN", "SUCCESS"), false, false),
    ("Act four", ("APPROVED", "BLOCKED", "FAILURE"), false, false),
    ("Act five", ("APPROVED", "BEHIND", "SUCCESS"), false, false),
    (
        "Act six",
        ("REVIEW_REQUIRED", "BLOCKED", "SUCCESS"),
        false,
        false,
    ),
    (
        "Act seven",
        ("REVIEW_REQUIRED", "BLOCKED", "SUCCESS"),
        true,
        false,
    ),
];

/// A group of [`UNANSWERED`].
fn unanswered_group(f: &Fixture) -> i64 {
    let name = sanic_core::label::LabelName::parse("sky sanctuary").unwrap();
    let label = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    for (number, (title, said, is_draft, pushed)) in (191..).zip(UNANSWERED) {
        let mut snap = PrSnapshot {
            is_draft,
            ..stale(snapshot(number, "me", title), said)
        };
        snap.reviews = vec![];
        if pushed {
            snap.reviews = vec![review("carol", ReviewState::ChangesRequested, "old")];
            snap.last_push = Some("2026-09-25T00:00:00Z".into());
        }
        f.label_pr(label, &snap);
    }
    label
}

/// The emoji Copy for Slack puts before `title` in `panel`'s plain text.
fn emoji_of(panel: &str, title: &str) -> String {
    let plain = &panel[..position(panel, "</pre>")];
    let line = plain
        .lines()
        .find(|line| line.contains(&format!(": {title} http")))
        .unwrap_or_else(|| panic!("no {title}: {plain}"));
    line[..position(line, title)].trim().to_owned()
}

#[tokio::test]
#[allow(clippy::too_many_lines, reason = "a table of every case")]
async fn your_prs_are_copied_by_their_status_and_what_modifies_it() {
    let f = fixture(false).await;
    let name = sanic_core::label::LabelName::parse("ring race").unwrap();
    let label = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    let approved = Some("APPROVED");
    let refused = Some("CHANGES_REQUESTED");
    let cases = [
        (
            "Lap one",
            approved,
            "CLEAN",
            "SUCCESS",
            false,
            ":white_check_mark:",
        ),
        (
            "Lap two",
            approved,
            "BLOCKED",
            "FAILURE",
            false,
            ":white_check_mark:",
        ),
        (
            "Lap three",
            approved,
            "BLOCKED",
            "PENDING",
            false,
            ":white_check_mark:",
        ),
        (
            "Lap four",
            approved,
            "BEHIND",
            "SUCCESS",
            false,
            ":white_check_mark:",
        ),
        (
            "Lap five",
            approved,
            "BLOCKED",
            "SUCCESS",
            true,
            ":white_check_mark: :construction: :octagonal_sign:",
        ),
        (
            "Lap six",
            None,
            "DIRTY",
            "SUCCESS",
            false,
            ":hourglass_flowing_sand: :crossed_swords:",
        ),
        (
            "Lap seven",
            None,
            "DIRTY",
            "SUCCESS",
            true,
            ":construction: :crossed_swords:",
        ),
        (
            "Lap eight",
            refused,
            "DIRTY",
            "SUCCESS",
            false,
            ":warning: :crossed_swords:",
        ),
    ];
    for (number, (title, decision, merge, checks, is_draft, _)) in (131..).zip(&cases) {
        let snap = PrSnapshot {
            review_decision: decision.map(Into::into),
            merge_state: Some((*merge).into()),
            checks: Some((*checks).into()),
            is_draft: *is_draft,
            ..snapshot(number, "me", title)
        };
        f.label_pr(label, &snap);
    }
    // Pushed since changes were requested, and with drafts of yours, which
    // nobody else is told of.
    let pushed = PrSnapshot {
        review_decision: refused.map(Into::into),
        reviews: vec![Review {
            submitted_at: "2026-01-01T09:00:00Z".into(),
            ..review("tails", ReviewState::ChangesRequested, "old")
        }],
        last_push: Some("2026-01-01T10:00:00Z".into()),
        ..snapshot(139, "me", "Lap nine")
    };
    f.label_pr(label, &pushed);
    reviewed_pr(&f, &pushed, &["pending"]);
    f.label_pr(label, &snapshot(140, "me", "Lap ten"));
    reviewed_pr(&f, &snapshot(140, "me", "Lap ten"), &["accepted"]);

    let page = f.get(&format!("/groups/{label}")).await.body;
    assert_eq!(lead_of(&page, "Lap nine").1, "1 draft");
    assert_eq!(lead_of(&page, "Lap ten").1, "1 to post");
    let panel = slack_panel(&page);
    for (title, .., emoji) in &cases {
        assert_eq!(emoji_of(panel, title), *emoji, "{title}");
    }
    assert_eq!(emoji_of(panel, "Lap nine"), ":warning: :large_blue_circle:");
    assert_eq!(emoji_of(panel, "Lap ten"), ":hourglass_flowing_sand:");
    assert!(panel.contains(">ring race\n"), "{panel}");
}

/// Approved PRs of yours with checks that fail, are under way or don't all
/// pass are copied as any other approved one, in a group or in none, while
/// their chips say so.
#[tokio::test]
async fn copies_of_your_prs_say_nothing_of_their_checks() {
    let f = fixture(false).await;
    let name = sanic_core::label::LabelName::parse("ring race").unwrap();
    let label = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    let cases = [
        ("failing", "BLOCKED", "FAILURE", "CI failing", ""),
        ("pending", "BLOCKED", "PENDING", "CI pending", ""),
        ("unstable", "UNSTABLE", "SUCCESS", "CI failing", ""),
        (
            "in the way",
            "DIRTY",
            "FAILURE",
            "CI failing",
            " :crossed_swords:",
        ),
    ];
    for (number, (title, merge, checks, ..)) in (151..).zip(cases) {
        let snap = |number, group: &str| PrSnapshot {
            review_decision: Some("APPROVED".into()),
            merge_state: Some(merge.into()),
            checks: Some(checks.into()),
            ..snapshot(number, "me", &format!("{group} {title}"))
        };
        f.label_pr(label, &snap(number, "Grouped"));
        f.store()
            .record_whole(&snap(number + 10, "Loose"), "me", "default", &[])
            .unwrap();
    }
    let index = f.get("/").await.body;
    let group = f.get(&format!("/groups/{label}")).await.body;
    let row = |key: &str| &index[position(&index, &format!(r#"data-key="{key}""#))..];
    let in_index = row(&format!("group:{label}"));
    for (page, copied, of) in [
        (&index, in_index, "Grouped"),
        (&index, row("mine-ungrouped"), "Loose"),
        (&group, &group, "Grouped"),
    ] {
        let panel = slack_panel(copied);
        for (title, _, _, chip, beside) in cases {
            let title = format!("{of} {title}");
            assert_eq!(lead_of(page, &title).1, chip, "{title}");
            let expected = format!(":white_check_mark:{beside}");
            assert_eq!(emoji_of(panel, &title), expected, "{title}");
        }
    }
}

#[tokio::test]
async fn others_prs_are_copied_by_your_review_and_what_modifies_it() {
    let f = fixture(false).await;
    let label = f.new_label("Chemical plant", None);
    for (number, title, requested, reviews, merge) in [
        (
            141,
            "Pipes",
            true,
            vec![review("knuckles", ReviewState::Approved, "head141")],
            "DIRTY",
        ),
        (
            142,
            "Pumps",
            true,
            vec![review("me", ReviewState::Commented, "old")],
            "CLEAN",
        ),
        (
            143,
            "Slides",
            false,
            vec![review("me", ReviewState::Approved, "head143")],
            "CLEAN",
        ),
        (144, "Slime", true, vec![], "CLEAN"),
    ] {
        let snap = PrSnapshot {
            review_requested: requested,
            reviews,
            merge_state: Some(merge.into()),
            ..snapshot(number, "tails", title)
        };
        f.label_pr(label, &snap);
    }
    let page = f.get(&format!("/groups/{label}")).await.body;
    let panel = slack_panel(&page);
    for (title, emoji) in [
        ("Pipes", ":busts_in_silhouette: :crossed_swords:"),
        ("Pumps", ":large_blue_circle:"),
        ("Slides", ":white_check_mark:"),
        ("Slime", ":hourglass:"),
    ] {
        assert_eq!(emoji_of(panel, title), emoji, "{title}");
    }
    assert!(panel.contains(">Chemical plant\n"), "{panel}");
}
