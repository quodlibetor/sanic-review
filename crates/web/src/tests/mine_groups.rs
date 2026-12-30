//! A group of your own PRs: its page reads by their reviewers' decisions,
//! with Clear merged & closed in place of Review all left, and its row in
//! Your PRs marks it.

use sanic_core::pr::ClosedAs;
use sanic_store::LabelKind;

use super::*;

/// One of your PRs in sanic/zone.
fn yours(number: u32, title: &str) -> PrSnapshot {
    snapshot_in("sanic/zone", number, "me", title)
}

fn zone(number: u32) -> PrKey {
    PrKey::parse_ref(&format!("sanic/zone#{number}")).unwrap()
}

impl Fixture {
    /// "spin dash", a group of yours: one waiting, one with changes
    /// requested, one approved, a draft, one merged and one closed.
    fn mine_group(&self) -> i64 {
        let name = sanic_core::label::LabelName::parse("spin dash").unwrap();
        let label = self
            .store()
            .create_or_reuse_label(&name, None, LabelKind::Mine)
            .unwrap()
            .0;
        let changes = PrSnapshot {
            review_decision: Some("CHANGES_REQUESTED".into()),
            ..yours(2, "Spin dash, part 2")
        };
        let approved = PrSnapshot {
            review_decision: Some("APPROVED".into()),
            ..yours(3, "Spin dash, part 3")
        };
        let draft = PrSnapshot {
            is_draft: true,
            ..yours(4, "Spin dash, part 4")
        };
        let open = [yours(1, "Spin dash, part 1"), changes, approved, draft];
        for snap in &open {
            self.store()
                .record_whole_labelled(snap, None, "me", "default", &[], Some(label))
                .unwrap();
        }
        for (snap, how) in [
            (yours(5, "Collect rings"), ClosedAs::Merged),
            (yours(6, "Chili dogs"), ClosedAs::Closed),
        ] {
            self.store()
                .record_whole_labelled(&snap, Some(how), "me", "default", &[], Some(label))
                .unwrap();
        }
        label
    }
}

#[tokio::test]
async fn a_group_of_your_prs_shows_their_review_states_and_no_review_all_left() {
    let f = fixture(false).await;
    let label = f.mine_group();
    let page = f.get(&format!("/labels/{label}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = &page.body;
    assert!(
        body.contains(r#"<span class="lb-kind" title="A group of your own PRs">yours</span>"#),
        "{body}"
    );
    assert!(!body.contains("Review all left"), "{body}");
    assert!(body.contains("Clear merged &amp; closed 2"), "{body}");
    // X, b and C act on the page's actions, as on the index's group row.
    assert!(
        body.contains(&format!(
            r#"<div class="lb-buttons" id="lb-acts" data-mine data-paste="/intake?group={label}">"#
        )),
        "{body}"
    );
    for words in [
        "<b>1</b> needs review",
        "<b>1</b> changes requested",
        "<b>1</b> approved",
        "<b>1</b> draft",
        "<b>1</b> merged<",
        "<b>1</b> closed<",
        "1 of 4 open PRs approved",
    ] {
        assert!(body.contains(words), "{words}: {body}");
    }
    assert!(!body.contains("others' PRs reviewed"), "{body}");

    // Copy for Slack lists every PR by its reviewers' decision.
    let panel = slack_panel(body);
    for line in [
        ":hourglass_flowing_sand: Spin dash, part 1",
        ":warning: Spin dash, part 2",
        ":white_check_mark: Spin dash, part 3",
        ":construction: Spin dash, part 4",
        ":merged: Collect rings",
        ":no_entry_sign: Chili dogs",
    ] {
        assert!(panel.contains(line), "{line}: {panel}");
    }
}

#[tokio::test]
async fn a_group_of_your_prs_counts_mergeable_ones_apart_and_as_approved() {
    let f = fixture(false).await;
    let label = f.mine_group();
    let mergeable = |number, title| PrSnapshot {
        review_decision: Some("APPROVED".into()),
        merge_state: Some("CLEAN".into()),
        ..yours(number, title)
    };
    let draft = PrSnapshot {
        is_draft: true,
        merge_state: None,
        checks: Some("SUCCESS".into()),
        ..mergeable(8, "Still tuning")
    };
    for snap in [mergeable(7, "Good to go"), draft] {
        f.store()
            .record_whole_labelled(&snap, None, "me", "default", &[], Some(label))
            .unwrap();
    }
    let body = f.get(&format!("/labels/{label}")).await.body;
    assert_eq!(
        bar_aria(&body),
        "1 changes requested, 0 ci failing, 0 drafted, 0 commented, 1 needs review, \
         0 needs re-review, 2 approved, 1 mergeable, 1 draft, 0 not polled, 1 merged, 1 closed"
    );
    let (_, sentence) = pop_counts(&body, "lb-bar-pop");
    assert_eq!(sentence, "3 of 6 open PRs approved");
    // The copy doesn't tell them apart.
    let panel = slack_panel(&body);
    assert!(
        panel.contains(":white_check_mark: :construction: Still tuning"),
        "{panel}"
    );
    assert!(panel.contains(":white_check_mark: Good to go"), "{panel}");
}

#[tokio::test]
async fn a_group_of_your_prs_counts_feedback_by_whose_turn_it_is() {
    let f = fixture(false).await;
    let name = sanic_core::label::LabelName::parse("ring race").unwrap();
    let label = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    // Someone else's review at `at` on a PR of yours last pushed at 10:00.
    let fed = |number, title, decision: Option<&str>, state, at: &str| PrSnapshot {
        review_decision: decision.map(Into::into),
        reviews: vec![Review {
            id: format!("review-{number}"),
            author: "knuckles".into(),
            state,
            body: "Not so fast.".into(),
            submitted_at: at.into(),
            commit: None,
            by_bot: false,
        }],
        last_push: Some("2026-01-01T10:00:00Z".into()),
        ..yours(number, title)
    };
    for snap in [
        fed(
            1,
            "Feedback to answer",
            None,
            ReviewState::Commented,
            "2026-01-01T11:00:00Z",
        ),
        fed(
            2,
            "Pushed since a comment",
            None,
            ReviewState::Commented,
            "2026-01-01T09:00:00Z",
        ),
        fed(
            3,
            "Pushed since a change request",
            Some("CHANGES_REQUESTED"),
            ReviewState::ChangesRequested,
            "2026-01-01T09:00:00Z",
        ),
        yours(4, "Nobody's looked"),
    ] {
        f.store()
            .record_whole_labelled(&snap, None, "me", "default", &[], Some(label))
            .unwrap();
    }

    let body = f.get(&format!("/labels/{label}")).await.body;
    for words in [
        "<b>1</b> needs review",
        "<b>2</b> needs re-review",
        "<b>1</b> commented",
        "0 of 4 open PRs approved",
    ] {
        assert!(body.contains(words), "{words}: {body}");
    }
    assert!(!body.contains("</b> changes requested</td>"), "{body}");
    let panel = slack_panel(&body);
    assert!(panel.contains(">ring race\n"), "{panel}");
    for line in [
        ":speech_balloon: Feedback to answer",
        ":large_blue_circle: Pushed since a comment",
        ":large_blue_circle: Pushed since a change request",
        ":hourglass_flowing_sand: Nobody's looked",
    ] {
        assert!(panel.contains(line), "{line}: {panel}");
    }
}

#[tokio::test]
async fn clear_merged_and_closed_takes_them_out_and_undo_puts_them_back() {
    let f = fixture(false).await;
    let label = f.mine_group();
    let uri = format!("/labels/{label}/clear-finished");
    let cleared = f.post(&uri, &[]).await;
    assert!(cleared.status.is_redirection(), "{}", cleared.body);
    let target = location(&cleared).to_owned();
    assert!(target.contains("cleared=2"), "{target}");
    for n in [5, 6] {
        assert!(f.store().member_seq(label, &zone(n)).unwrap().is_none());
    }
    assert!(f.store().member_seq(label, &zone(1)).unwrap().is_some());
    // The group stays open with what's left.
    assert!(f.store().label(label).unwrap().unwrap().is_open());

    let page = f.get(&target).await.body;
    assert!(
        page.contains("Cleared 2 merged or closed PRs from the group."),
        "{page}"
    );
    let undo = format!("/labels/{label}/clear-finished/undo");
    assert!(page.contains(&undo), "{page}");
    assert!(!page.contains("Collect rings"), "{page}");
    // Nothing left to clear: no Clear merged & closed.
    assert!(!page.contains("clear-finished\""), "{page}");

    let back = f.post(&undo, &[]).await;
    assert!(back.status.is_redirection(), "{}", back.body);
    for n in [5, 6] {
        assert!(f.store().member_seq(label, &zone(n)).unwrap().is_some());
    }
    let page = f.get(location(&back)).await.body;
    assert!(page.contains("Put 2 PRs back in the group."), "{page}");
    assert!(page.contains("Collect rings"), "{page}");
    // Once only: the Undo was spent, and a forged link offers none.
    assert_eq!(f.post(&undo, &[]).await.status, StatusCode::CONFLICT);
    let forged = f.get(&format!("/labels/{label}?cleared=2")).await.body;
    assert!(!forged.contains(&undo), "{forged}");
}

#[tokio::test]
async fn clear_merged_and_closed_is_only_for_a_group_of_your_prs() {
    let f = fixture(false).await;
    let label = f.group();
    let page = f.get(&format!("/labels/{label}")).await.body;
    assert!(!page.contains("Clear merged"), "{page}");
    let refused = f
        .post(&format!("/labels/{label}/clear-finished"), &[])
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn a_group_of_your_prs_is_a_row_of_your_prs_with_clear_merged_and_closed() {
    let f = fixture(false).await;
    let mine = f.mine_group();
    let review = f.new_label("emerald hill", None);
    f.label_pr(review, &quiet_snapshot(91, "Loop de loop"));

    let page = f.get("/").await.body;
    let yours = list_of(&page, "mine");
    let row = group_row(yours, mine);
    // The tab says whose PRs they are, so the row has no "yours" marker;
    // the script tells it by data-mine.
    assert!(!row.contains(r#"class="lb-kind""#), "{row}");
    assert!(row.contains(" data-mine "), "{row}");
    assert!(
        row.contains(r#"aria-label="1 changes requested, 0 ci failing, 0 drafted, 0 commented, 1 needs review, 0 needs re-review, 1 approved, 0 mergeable, 1 draft, 0 not polled, 1 merged, 1 closed""#),
        "{row}"
    );
    // X clears; there's no Review all left.
    assert!(
        row.contains(&format!(
            r#"action="/labels/{mine}/clear-finished" data-in-place"#
        )),
        "{row}"
    );
    assert!(
        row.contains(
            r#"Clear merged &amp; closed 2<span class="rk"> <span class="k">X</span></span>"#
        ),
        "{row}"
    );
    assert!(!row.contains("review-left"), "{row}");
    assert!(
        row.contains(&format!(r#"data-paste="/intake?group={mine}""#)),
        "{row}"
    );
    // All its PRs are its members, the merged and closed with them.
    let block = group_block(yours, mine);
    for n in 1..=6 {
        assert!(
            block.contains(&format!(r#"data-key="{}""#, zone(n))),
            "{n}: {block}"
        );
    }
    assert!(!list_of(&page, "owed").contains(&format!(r#"id="label-{mine}""#)));
    let review_row = group_row(list_of(&page, "owed"), review);
    assert!(!review_row.contains("data-mine"), "{review_row}");

    // The list of groups and the group page, with no tab to say so, have
    // one, in the same word.
    let kind = r#"<span class="lb-kind" title="A group of your own PRs">yours</span>"#;
    let list = f.get("/labels").await.body;
    assert!(list.contains(kind), "{list}");
    let group_page = f.get(&format!("/labels/{mine}")).await.body;
    assert!(group_page.contains(kind), "{group_page}");
}

#[tokio::test]
async fn a_member_over_the_cap_of_your_groups_names_that_cap() {
    let f = fixture(false).await;
    let label = f.mine_group();
    // Fill the cap of groups of your PRs from another group of yours.
    let name = sanic_core::label::LabelName::parse("filler").unwrap();
    let filler = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    {
        let mut store = f.store();
        let taken = store.mine_pinned_count().unwrap();
        for n in taken..sanic_store::MAX_MINE_PINNED {
            store
                .record_whole_labelled(
                    &snapshot_in("sanic/filler", n + 1, "me", "Filler"),
                    None,
                    "me",
                    "default",
                    &[],
                    Some(filler),
                )
                .unwrap();
        }
    }
    // Quiet since before the window, so nothing else polls it.
    let quiet = PrSnapshot {
        updated_at: Some("2026-01-01T00:00:00Z".into()),
        ..yours(7, "Over the cap")
    };
    f.label_pr(label, &quiet);

    let page = f.get(&format!("/labels/{label}")).await.body;
    let mine = format!(
        "not polled: over the {}-PR group cap",
        sanic_store::MAX_MINE_PINNED
    );
    assert_eq!(page.matches(&mine).count(), 1, "{page}");
    let review = format!("over the {}-PR", sanic_store::MAX_LABEL_PINNED);
    assert!(!page.contains(&review), "{page}");
}

/// A group of yours lists the open work first, the latest of it on top, on
/// its page, on the index and in the copy alike.
#[tokio::test]
async fn a_group_of_your_prs_lists_its_latest_work_first() {
    let f = fixture(false).await;
    let name = sanic_core::label::LabelName::parse("ring race").unwrap();
    let label = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    // Neither the order they joined in, nor that they were stored in.
    for (number, day, done) in [(1, 9, true), (3, 5, false), (4, 7, false), (2, 3, false)] {
        let snap = PrSnapshot {
            updated_at: Some(format!("2026-01-{day:02}T00:00:00Z")),
            ..yours(number, &format!("Lap {number}"))
        };
        f.store()
            .record_whole_labelled(
                &snap,
                done.then_some(ClosedAs::Merged),
                "me",
                "default",
                &[],
                Some(label),
            )
            .unwrap();
    }
    let page = f.get(&format!("/labels/{label}")).await.body;
    let rows = &page[position(&page, r#"id="group""#)..];
    let laps = |text: &str, laps: &[u32]| {
        let at: Vec<usize> = laps
            .iter()
            .map(|n| position(text, &format!("Lap {n}")))
            .collect();
        assert!(at.is_sorted(), "{laps:?}: {text}");
    };
    laps(rows, &[4, 3, 2, 1]);
    laps(slack_panel(&page), &[4, 3, 2, 1]);
    let index = f.get("/").await.body;
    let mine = &index[position(&index, r#"id="mine""#)..];
    let members = &mine[position(mine, "lmembers")..];
    laps(members, &[4, 3, 2, 1]);
}

/// A merged or closed PR of yours stays under its group on the index, by
/// how it ended, until it's removed or cleared.
#[tokio::test]
async fn merged_and_closed_prs_stay_under_their_group_until_taken_out() {
    let f = fixture(false).await;
    let count = |page: &str| {
        let list = list_of(page, "mine");
        let at = position(list, r#"Your PRs <span class="dim">"#);
        let count = list[at..].split(['>', '<']).nth(2).unwrap();
        count
            .split(" total")
            .next()
            .unwrap()
            .parse::<usize>()
            .unwrap()
    };
    let others = count(&f.get("/").await.body);
    let label = f.mine_group();
    let page = f.get("/").await.body;
    let block = group_block(list_of(&page, "mine"), label);
    let row = |n: u32| {
        let at = position(block, &format!(r#"data-key="{}""#, zone(n)));
        let rest = &block[at..];
        &rest[..rest[1..]
            .find("data-key=")
            .map_or(rest.len(), |end| end + 1)]
    };
    assert!(row(5).contains("Merged"), "{}", row(5));
    assert!(row(6).contains("Closed"), "{}", row(6));
    for n in [5, 6] {
        assert!(!row(n).contains("data-review-now"), "{}", row(n));
        assert!(!row(n).contains("/archive"), "{}", row(n));
    }
    // They're not open PRs, so the tab doesn't count them.
    assert_eq!(count(&page), others + 4);

    // The words pick them; a status they can't have hides them. The copy the
    // group's row carries keeps them all, so look at the rows.
    let has = |text: &str, n: u32| text.contains(&format!(r#"data-key="{}""#, zone(n)));
    let words = f.get("/?q=chili").await.body;
    let block = group_block(list_of(&words, "mine"), label);
    assert!(has(block, 6), "{block}");
    assert!(!has(block, 5), "{block}");
    assert!(block.contains("1 of 6 PRs"), "{block}");
    let ready = f.get("/?status=ready").await.body;
    let block = group_block(list_of(&ready, "mine"), label);
    assert!(!has(block, 6), "{block}");

    let gone = f
        .post(&format!("/pr/sanic/zone/5/groups/{label}/remove"), &[])
        .await;
    assert_eq!(gone.status, StatusCode::SEE_OTHER, "{}", gone.body);
    let page = f.get("/").await.body;
    assert!(!has(&page, 5), "{page}");
    f.post(&format!("/labels/{label}/clear-finished"), &[])
        .await;
    let page = f.get("/").await.body;
    assert!(!has(&page, 6), "{page}");
}

/// One post clears every group of yours, and its one Undo puts each PR back
/// at its place in its own group.
#[tokio::test]
async fn clearing_every_group_at_once_has_one_undo() {
    let f = fixture(false).await;
    let empty = f.get("/").await.body;
    assert!(!empty.contains("/groups/clear-finished"), "{empty}");
    let spin = f.mine_group();
    let name = sanic_core::label::LabelName::parse("ring race").unwrap();
    let rings = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    for (n, how) in [(7, None), (8, Some(ClosedAs::Merged))] {
        f.store()
            .record_whole_labelled(&yours(n, "Lap"), how, "me", "default", &[], Some(rings))
            .unwrap();
    }
    // A review group keeps its merged PRs.
    let review = f.new_label("emerald hill", None);
    f.store()
        .record_whole_labelled(
            &quiet_snapshot(91, "Loop de loop"),
            Some(ClosedAs::Merged),
            "me",
            "default",
            &[],
            Some(review),
        )
        .unwrap();
    let place = |label, key: &PrKey| f.store().member_seq(label, key).unwrap();
    let before = [(spin, 5), (spin, 6), (rings, 8)].map(|(g, n)| place(g, &zone(n)));
    assert!(before.iter().all(Option::is_some));

    let page = f.get("/").await.body;
    assert!(
        page.contains("Clear merged &amp; closed from all groups 3"),
        "{page}"
    );
    let cleared = f.post("/groups/clear-finished", &[("back", "/")]).await;
    assert_eq!(cleared.status, StatusCode::SEE_OTHER, "{}", cleared.body);
    for (g, n) in [(spin, 5), (spin, 6), (rings, 8)] {
        assert_eq!(place(g, &zone(n)), None);
    }
    assert!(place(rings, &zone(7)).is_some());
    assert_eq!(f.store().label(review).unwrap().unwrap().members, 1);

    let page = f.get(location(&cleared)).await.body;
    assert!(
        page.contains("Cleared 3 merged or closed PRs from ring race, spin dash."),
        "{page}"
    );
    let at = position(&page, "/groups/undo/");
    let undo = page[at..].split('"').next().unwrap().to_owned();
    // One that fails puts nothing back, and can be tried again.
    let db = rusqlite::Connection::open(f.data.path().join("state.db")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER full BEFORE INSERT ON pr_labels WHEN NEW.label_id = {spin}
         BEGIN SELECT RAISE(ABORT, 'disk full'); END"
    ))
    .unwrap();
    let failed = f.post(&undo, &[("back", "/")]).await;
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    for (g, n) in [(spin, 5), (spin, 6), (rings, 8)] {
        assert_eq!(place(g, &zone(n)), None);
    }
    db.execute_batch("DROP TRIGGER full").unwrap();
    // One joined another group meanwhile, so it stays there.
    f.store()
        .add_mine(
            &zone(8),
            &sanic_core::label::LabelName::parse("laps").unwrap(),
            "me",
            9,
        )
        .unwrap();
    let back = f.post(&undo, &[("back", "/")]).await;
    let page = f.get(location(&back)).await.body;
    assert!(
        page.contains(
            "Put 2 merged or closed PRs back in spin dash. Didn't put 1 merged or closed PR back"
        ),
        "{page}"
    );
    assert_eq!(place(spin, &zone(5)), before[0]);
    assert_eq!(place(spin, &zone(6)), before[1]);
    assert_eq!(place(rings, &zone(8)), None);
    assert_eq!(
        f.post(&undo, &[("back", "/")]).await.status,
        StatusCode::CONFLICT
    );
}

/// A group of yours with no PRs is off the index but still open: its name
/// is offered, `/labels` lists it apart, its Undo is in reach, and a PR
/// brings it back.
#[tokio::test]
async fn an_empty_group_of_your_prs_leaves_the_index_but_stays_open() {
    let f = fixture(false).await;
    let name = sanic_core::label::LabelName::parse("ring race").unwrap();
    let label = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    let id = format!(r#"id="label-{label}""#);
    for n in [1, 2] {
        f.store()
            .record_whole_labelled(
                &yours(n, "Lap"),
                (n == 2).then_some(ClosedAs::Merged),
                "me",
                "default",
                &[],
                Some(label),
            )
            .unwrap();
    }
    f.new_label("emerald hill", None);
    let clear = format!("/labels/{label}/clear-finished");

    // Cleared from its index row, it comes back to the index with an Undo.
    let cleared = f.post(&clear, &[("back", "/?q=lap")]).await;
    assert!(location(&cleared).starts_with("/?q=lap&did="));
    let page = f.get(location(&cleared)).await.body;
    assert!(
        page.contains("Cleared 1 merged or closed PR from ring race."),
        "{page}"
    );
    assert!(page.contains("/groups/undo/"), "{page}");
    assert!(page.contains(&id), "{page}");

    // The last PR removed on the group's page empties it.
    f.post(&format!("/labels/{label}/pr/sanic/zone/1/remove"), &[])
        .await;
    assert!(f.store().label(label).unwrap().unwrap().is_open());
    let page = f.get("/").await.body;
    assert!(!page.contains(&id), "{page}");
    assert!(page.contains(r#"<option value="ring race">"#), "{page}");

    let list = f.get("/labels").await.body;
    let empty = position(&list, "<b>Empty</b>");
    assert!(position(&list, ">emerald hill</a>") < empty, "{list}");
    assert!(position(&list, ">ring race</a>") > empty, "{list}");

    // Its page, reached from there, still has the Undo.
    let restore = format!("/labels/{label}/pr/sanic/zone/1/restore");
    let page = f.get(&format!("/labels/{label}")).await.body;
    assert!(page.contains(&restore), "{page}");
    f.post(&restore, &[]).await;
    let page = f.get("/").await.body;
    assert!(page.contains(&id), "{page}");
    let list = f.get("/labels").await.body;
    assert!(!list.contains("<b>Empty</b>"), "{list}");
}

/// The Undo of whatever emptied a group is on its page, wherever that was
/// done, and only there or on the index until it's spent.
#[tokio::test]
async fn an_emptied_groups_page_offers_the_undo_of_what_emptied_it() {
    let f = fixture(false).await;
    let group = |name: &str| {
        let name = sanic_core::label::LabelName::parse(name).unwrap();
        f.store()
            .create_or_reuse_label(&name, None, LabelKind::Mine)
            .unwrap()
            .0
    };
    let (laps, spin) = (group("ring race"), group("spin dash"));
    let join = |n: u32, label: i64| {
        f.store()
            .record_whole_labelled(
                &yours(n, "Lap"),
                (n > 1).then_some(ClosedAs::Merged),
                "me",
                "default",
                &[],
                Some(label),
            )
            .unwrap();
    };
    for (n, label) in [(1, laps), (2, laps), (3, spin)] {
        join(n, label);
    }
    let holds = |label, n| f.store().member_seq(label, &zone(n)).unwrap().is_some();
    let undo_of = |page: &str| {
        let at = position(page, "/groups/undo/");
        page[at..].split('"').next().unwrap().to_owned()
    };
    let page = format!("/labels/{laps}");
    let unclear = format!("{page}/clear-finished/undo");
    let restore = |n: u32| format!("{page}/pr/sanic/zone/{n}/restore");

    // An older clear on the group's own page, then the last PR removed from
    // its row on the index.
    f.post(&format!("{page}/clear-finished"), &[]).await;
    let gone = f
        .post(
            &format!("/pr/sanic/zone/1/groups/{laps}/remove"),
            &[("back", "/")],
        )
        .await;
    let index_undo = undo_of(&f.get(location(&gone)).await.body);
    let body = f.get(&page).await.body;
    assert!(
        body.contains("Removed sanic/zone#1 from the group."),
        "{body}"
    );
    assert!(body.contains(&restore(1)), "{body}");
    assert!(!body.contains(&unclear), "{body}");
    // Spent on the page, it's gone from the index's note.
    f.post(&restore(1), &[]).await;
    assert!(holds(laps, 1));
    let note = f.get(location(&gone)).await.body;
    assert!(!note.contains("/groups/undo/"), "{note}");
    let again = f.post(&index_undo, &[("back", "/")]).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    assert!(!f.get(&page).await.body.contains(&restore(1)));

    // Emptied by its index row's clear, after that older removal and clear.
    f.post(&unclear, &[]).await;
    f.post(&format!("{page}/pr/sanic/zone/1/remove"), &[]).await;
    let cleared = f
        .post(&format!("{page}/clear-finished"), &[("back", "/")])
        .await;
    let index_undo = undo_of(&f.get(location(&cleared)).await.body);
    let body = f.get(&page).await.body;
    assert!(
        body.contains("Cleared 1 merged or closed PR from the group."),
        "{body}"
    );
    assert!(body.contains(&unclear), "{body}");
    assert!(!body.contains(&restore(1)), "{body}");
    // Spent on the index, it's gone from the page, which has the older one.
    f.post(&index_undo, &[("back", "/")]).await;
    assert!(holds(laps, 2));
    assert_eq!(f.post(&unclear, &[]).await.status, StatusCode::CONFLICT);

    // Emptied by the clear of every group: its Undo is of all of them.
    let all = f.post("/groups/clear-finished", &[("back", "/")]).await;
    assert!(!holds(laps, 2) && !holds(spin, 3));
    let body = f.get(&page).await.body;
    assert!(
        body.contains(
            "Cleared 1 merged or closed PR from the group, in one clear with spin dash. \
             Undo puts back what it took out of all of them."
        ),
        "{body}"
    );
    let back = f.post(&unclear, &[]).await;
    assert!(holds(laps, 2) && holds(spin, 3));
    let body = f.get(location(&back)).await.body;
    assert!(
        body.contains("Put 1 PR back in the group, and 1 PR in the others it was cleared with."),
        "{body}"
    );
    let note = f.get(location(&all)).await.body;
    assert!(!note.contains("/groups/undo/"), "{note}");
}

/// What has joined another group since, or been put back by hand, can't go
/// back, so an emptied group's page doesn't offer to.
#[tokio::test]
async fn an_emptied_groups_page_offers_no_undo_that_cant_apply() {
    let f = fixture(false).await;
    let group = |name: &str| {
        let name = sanic_core::label::LabelName::parse(name).unwrap();
        f.store()
            .create_or_reuse_label(&name, None, LabelKind::Mine)
            .unwrap()
            .0
    };
    let (laps, spin) = (group("ring race"), group("spin dash"));
    for n in [1, 2] {
        f.store()
            .record_whole_labelled(
                &yours(n, "Lap"),
                (n == 2).then_some(ClosedAs::Merged),
                "me",
                "default",
                &[],
                Some(laps),
            )
            .unwrap();
    }
    let page = format!("/labels/{laps}");
    let restore = format!("{page}/pr/sanic/zone/1/restore");
    let unclear = format!("{page}/clear-finished/undo");
    f.post(&format!("{page}/pr/sanic/zone/1/remove"), &[]).await;
    f.store().add_member(spin, &zone(1), "me").unwrap();
    f.post(&format!("{page}/clear-finished"), &[]).await;

    let body = f.get(&page).await.body;
    assert!(!body.contains(&restore), "{body}");
    assert!(body.contains(&unclear), "{body}");
    // Nor once what was cleared is elsewhere too.
    f.store().add_member(spin, &zone(2), "me").unwrap();
    let body = f.get(&page).await.body;
    assert!(!body.contains(&restore), "{body}");
    assert!(!body.contains(&unclear), "{body}");
    // The removal's applies again once the PR is in no group.
    f.store().remove_member(spin, &zone(1), "me").unwrap();
    let body = f.get(&page).await.body;
    assert!(body.contains(&restore), "{body}");
    assert!(!body.contains(&unclear), "{body}");
}

/// A group whose every PR is hidden has no text to copy, only its name for
/// the notice, on the index and on its page, until they're shown.
#[tokio::test]
async fn a_group_of_only_hidden_prs_has_nothing_to_copy() {
    let f = fixture(false).await;
    let name = sanic_core::label::LabelName::parse("ring race").unwrap();
    let label = f
        .store()
        .create_or_reuse_label(&name, None, LabelKind::Mine)
        .unwrap()
        .0;
    let approved = PrSnapshot {
        review_decision: Some("APPROVED".into()),
        ..yours(1, "Lap one")
    };
    f.store()
        .record_whole_labelled(&approved, None, "me", "default", &[], Some(label))
        .unwrap();
    let none = r#"<span class="slack-none" hidden>ring race</span>"#;
    for hide in ["true", "false"] {
        f.post("/hide-approved", &[("hide", hide), ("back", "/")])
            .await;
        let index = f.get("/").await.body;
        let page = f.get(&format!("/labels/{label}")).await.body;
        for body in [group_row(list_of(&index, "mine"), label), &page] {
            assert_eq!(body.contains(none), hide == "true", "{body}");
            assert_eq!(body.contains("slack-plain"), hide == "false", "{body}");
        }
    }
    // One that ended isn't hidden, so then there's something to copy.
    f.post("/hide-approved", &[("hide", "true"), ("back", "/")])
        .await;
    f.store()
        .record_whole_labelled(
            &yours(2, "Lap two"),
            Some(ClosedAs::Merged),
            "me",
            "default",
            &[],
            Some(label),
        )
        .unwrap();
    let page = f.get(&format!("/labels/{label}")).await.body;
    assert!(slack_panel(&page).contains("Lap two"), "{page}");
}

/// Hidden, approved PRs leave Your PRs and the copies of its groups, with a
/// line saying so, until they're shown again.
#[tokio::test]
async fn approved_prs_can_be_hidden_from_your_prs_and_its_copies() {
    let f = fixture(false).await;
    let label = f.mine_group();
    let approved = |number, is_draft| PrSnapshot {
        review_decision: Some("APPROVED".into()),
        is_draft,
        ..yours(number, "Loose and approved")
    };
    for snap in [approved(11, false), approved(12, true)] {
        f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    }
    let has = |text: &str, n: u32| text.contains(&format!(r#"data-key="{}""#, zone(n)));
    let page = f.get("/").await.body;
    let list = list_of(&page, "mine");
    assert!([3, 11, 12].iter().all(|n| has(list, *n)), "{list}");
    assert!(!list.contains("Show approved"), "{list}");

    let hide = |hide| [("hide", hide), ("back", "/?q=o")];
    let hidden = f.post("/hide-approved", &hide("true")).await;
    assert_eq!(location(&hidden), "/?q=o");
    let page = f.get("/").await.body;
    let list = list_of(&page, "mine");
    assert!(![3, 11, 12].iter().any(|n| has(list, *n)), "{list}");
    assert!(has(list, 1) && has(list, 5), "{list}");
    // These and the fixture's own.
    assert!(
        list.contains("<strong>4 approved PRs are hidden</strong>, here and in Copy for Slack."),
        "{list}"
    );
    let copied = slack_panel(group_row(list, label));
    assert!(!copied.contains("part 3"), "{copied}");
    assert!(copied.contains("part 2"), "{copied}");
    assert!(!copied.contains("approved"), "{copied}");

    // An archived member is no row here, but the copy leaves it out too.
    f.store().set_archived(&zone(3), true, "me").unwrap();
    let page = f.get("/").await.body;
    let list = list_of(&page, "mine");
    assert!(!slack_panel(group_row(list, label)).contains("part 3"));
    assert!(
        list.contains(
            "<strong>3 approved PRs are hidden</strong>, here and in Copy for Slack, which also \
             leaves out 1 approved PR from your groups, archived or older than this list goes."
        ),
        "{list}"
    );
    // So it isn't said that there are none while a copy leaves one out.
    for key in [key(9), zone(11), zone(12)] {
        f.store().set_archived(&key, true, "me").unwrap();
    }
    let page = f.get("/").await.body;
    let list = list_of(&page, "mine");
    assert!(
        list.contains(
            "None would be listed here now, but Copy for Slack leaves out \
             <strong>1 approved PR</strong> from your groups, archived or older than this list goes."
        ),
        "{list}"
    );
    for key in [key(9), zone(3), zone(11), zone(12)] {
        f.store().set_archived(&key, false, "me").unwrap();
    }

    // The group's page keeps the row, and says what the copy leaves out.
    let page = f.get(&format!("/labels/{label}")).await.body;
    assert!(has(&page, 3), "{page}");
    assert!(!slack_panel(&page).contains("part 3"), "{page}");
    assert!(
        page.contains("Copy for Slack leaves out 1 approved PR: Your PRs hides them."),
        "{page}"
    );

    f.post("/hide-approved", &hide("false")).await;
    let page = f.get("/").await.body;
    let list = list_of(&page, "mine");
    assert!([3, 11, 12].iter().all(|n| has(list, *n)), "{list}");
}

/// The box of your PRs in no group copies what the tab lists before the
/// filter, stacks together, less the archived ones, while its header counts
/// the rows it has.
#[tokio::test]
async fn ungrouped_prs_are_copied_from_their_box() {
    let f = fixture(false).await;
    f.mine_group();
    let stacked = |number, base: &str| PrSnapshot {
        head_ref: Some(format!("lap-{number}")),
        base_ref: Some(base.into()),
        ..yours(number, &format!("Lap {number}"))
    };
    let latest = PrSnapshot {
        updated_at: Some("2099-01-01T00:00:00Z".into()),
        ..yours(24, "Lap 24")
    };
    for snap in [
        latest,
        stacked(21, "main"),
        yours(22, "Shelved"),
        stacked(23, "lap-21"),
    ] {
        f.store().record_whole(&snap, "me", "default", &[]).unwrap();
    }
    f.store().set_archived(&zone(22), true, "me").unwrap();
    for (uri, count, rows) in [
        ("/", "4 PRs", 4),
        ("/?archived=true", "5 PRs", 5),
        ("/?q=lap", "3 of 4 PRs", 3),
    ] {
        let page = f.get(uri).await.body;
        let list = list_of(&page, "mine");
        let box_of = ("Ungrouped".to_owned(), count.to_owned(), rows);
        assert_eq!(boxes(list).last(), Some(&box_of), "{uri}: {list}");
        let row = &list[position(list, r#"data-key="mine-ungrouped""#)..];
        let copied = slack_panel(row);
        assert!(
            copied.contains(
                ":hourglass_flowing_sand: Lap 23 https://github.com/sanic/zone/pull/23\n\
                 :hourglass_flowing_sand: Lap 21 https://github.com/sanic/zone/pull/21\n"
            ),
            "{uri}: {copied}"
        );
        // The latest work comes first, stored before the rest or not.
        assert!(
            position(copied, "Lap 24") < position(copied, "Lap 23"),
            "{uri}: {copied}"
        );
        assert!(copied.contains("blockquote"), "{uri}: {copied}");
        assert!(!copied.contains("Shelved"), "{uri}: {copied}");
        assert!(!copied.contains("Spin dash"), "{uri}: {copied}");
        assert!(
            row.contains("<pre class=\"slack-head-plain\" hidden>Other\n</pre>"),
            "{uri}: {row}"
        );
    }
}
