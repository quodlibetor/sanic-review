//! Groups from the index's rows: the "group" menu's add and remove, and the Undo in
//! the note each leaves.

use sanic_core::stack::{GitHubStack, StackPlace};

use super::*;

/// `number` in org/repo, someone else's and asking for you, at `position`
/// of GitHub's stack 4.
fn in_stack(number: u32, position: u32) -> PrSnapshot {
    PrSnapshot {
        stack: Some(GitHubStack {
            place: StackPlace {
                number: 4,
                position,
                size: 3,
            },
            members: vec![],
        }),
        ..snapshot(number, "alice", &format!("Sanic speed, part {position}"))
    }
}

impl Fixture {
    /// A stack of 31, 32 and 33 the store tracks, 33 merged since, and
    /// 34 and 35 on top, which are yours.
    fn stack_of_three(&self) {
        let mut store = self.store();
        for (number, position) in [(31, 1), (32, 2), (33, 3)] {
            store
                .record_whole(&in_stack(number, position), "me", "default", &[])
                .unwrap();
        }
        for (number, position) in [(34, 4), (35, 5)] {
            let yours = PrSnapshot {
                author: "me".into(),
                review_requested: false,
                ..in_stack(number, position)
            };
            store.record_whole(&yours, "me", "default", &[]).unwrap();
        }
        store
            .mark_closed(&key(33), sanic_core::pr::ClosedAs::Merged, "me")
            .unwrap();
    }

    /// What `serve`'s intake answers next: `keys` joined `label`, which it
    /// created if `created`.
    fn intake_joins(&self, label: i64, keys: &[PrKey], created: bool) {
        let done = crate::Intaken {
            label,
            outcomes: keys
                .iter()
                .map(|k| {
                    (
                        k.clone(),
                        crate::Outcome::WillQueue {
                            held: Some(crate::Held::Manual),
                        },
                    )
                })
                .collect(),
            added: u32::try_from(keys.len()).unwrap(),
            queued: u32::try_from(keys.len()).unwrap(),
            held: u32::try_from(keys.len()).unwrap(),
            over_cap: 1,
            closed: false,
            created,
            joined: keys.to_vec(),
            moved: vec![],
            finished: vec![],
        };
        *self.serve.intaken.lock().unwrap() = Some(crate::Intake::Done(done));
    }
}

/// The note above the index, if it has one.
fn note_of(page: &str) -> Option<&str> {
    let start = page.find(r#"class="note lb-note gnote""#)?;
    let end = start + page[start..].find("</div>")?;
    Some(&page[start..end])
}

#[tokio::test]
async fn index_rows_have_one_group_menu_to_add_or_remove() {
    let f = fixture(false).await;
    let open = f.new_label("sanic-speed", None);
    let shut = f.new_label("gotta-go-fast", None);
    f.store().add_member(shut, &key(7), "me").unwrap();
    f.store().close_label(shut).unwrap();
    f.store().add_member(open, &key(7), "me").unwrap();

    let page = f.get("/").await.body;
    let row = &page[position(&page, r#"data-key="org/repo#7""#)..];
    let row = &row[..row.find("data-row").unwrap_or(row.len())];
    // No chip: its last action, after archive, is one "group" menu, `+`
    // its key, a hint the selected row shows.
    assert!(!row.contains("gchip"), "{row}");
    let actions = &row[position(row, r#"<span class="a">"#)..];
    assert!(
        actions.contains(
            r#"<details class="more gmenu"><summary class="linkbtn">group<span class="rk"> <span class="k">+</span></span></summary>"#
        ),
        "{actions}"
    );
    assert!(
        position(actions, "archive") < position(actions, r#"class="more gmenu""#),
        "{actions}"
    );
    let menu = &actions[position(actions, r#"class="more gmenu""#)..];
    // In it, "Remove from" the open group, which posts, then a box that
    // adds to a group by name, from the open groups' list.
    assert!(
        menu.contains(
            r#"<form class="gadd" method="post" action="/pr/org/repo/7/groups" data-in-place>"#
        ),
        "{menu}"
    );
    assert!(menu.contains(r#"placeholder="Group name""#), "{menu}");
    assert!(
        menu.contains(&format!(
            r#"<form class="gremove" method="post" action="/pr/org/repo/7/groups/{open}/remove" data-in-place data-group-name="sanic-speed">"#
        )),
        "{menu}"
    );
    assert!(
        menu.contains(r#"title="Remove from sanic-speed">Remove from <span class="gname">sanic-speed</span></button>"#),
        "{menu}"
    );
    assert!(
        position(menu, r#"class="gremove""#) < position(menu, r#"class="gadd""#),
        "{menu}"
    );
    // No separate "remove from" among the actions.
    assert_eq!(
        actions.matches(r#"class="gremove""#).count(),
        1,
        "{actions}"
    );
    // None for the closed one.
    assert!(!row.contains("gotta-go-fast"), "{row}");
    // A row in no group has the menu without "Remove from".
    let free = &page[position(&page, r#"data-key="org/repo#9""#)..];
    let free = &free[..free.find("data-row").unwrap_or(free.len())];
    assert!(free.contains(r#"class="more gmenu""#), "{free}");
    assert!(!free.contains("gremove"), "{free}");
    assert!(
        page.contains(r#"<datalist id="open-groups"><option value="sanic-speed">"#),
        "{page}"
    );
    // The owed rows' list offers only groups of reviews.
    let rings = sanic_core::label::LabelName::parse("rings").unwrap();
    let mine = f
        .store()
        .create_or_reuse_label(&rings, None, sanic_store::LabelKind::Mine)
        .unwrap()
        .0;
    f.store().add_member(mine, &key(9), "me").unwrap();
    let page = f.get("/").await.body;
    let owed = &page[position(&page, r#"<datalist id="open-groups">"#)..];
    let owed = &owed[..owed.find("</datalist>").unwrap()];
    assert!(!owed.contains("rings"), "{owed}");
    let row = &page[position(&page, r#"data-key="org/repo#7""#)..];
    let row = &row[..row.find("data-row").unwrap_or(row.len())];
    assert!(
        row.contains(r#"list="open-groups" data-names="open-groups""#),
        "{row}"
    );

    // Your own PR's row has its "Remove from" and a box of its own kind.
    let row = &page[position(&page, r#"data-key="org/repo#9""#)..];
    let row = &row[..row.find("data-row").unwrap_or(row.len())];
    assert!(
        row.contains(r#"Remove from <span class="gname">rings</span>"#),
        "{row}"
    );
    assert!(
        row.contains(&format!(r#"action="/pr/org/repo/9/groups/{mine}/remove""#)),
        "{row}"
    );
    assert!(row.contains(r#"action="/pr/org/repo/9/groups""#), "{row}");
    assert!(
        row.contains(r#"list="open-mine-groups" data-names="open-mine-groups""#),
        "{row}"
    );
    assert!(
        page.contains(
            r#"<datalist id="open-mine-groups"><option value="rings"></option></datalist>"#
        ),
        "{page}"
    );
}

/// Adding goes through `serve`'s intake, with the PR's open, unarchived
/// stack siblings the store tracks, so the group cap and the manual reviews
/// and `.claude` holds decide its reviews there: nothing here starts one.
#[tokio::test]
async fn plus_group_adds_the_pr_and_its_stack_through_intake_with_an_undo() {
    let f = fixture(false).await;
    f.stack_of_three();
    // As `serve` would have: it created the group and both PRs joined it.
    let label = f.new_label("sanic-speed", None);
    for n in [32, 31] {
        f.store().add_member(label, &key(n), "me").unwrap();
    }
    f.intake_joins(label, &[key(32), key(31)], true);

    let added = f
        .post(
            "/pr/org/repo/32/groups",
            &[("name", " sanic-speed "), ("back", "/?q=sanic")],
        )
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.body);
    let intakes = f.serve.intakes.lock().unwrap().clone();
    assert_eq!(intakes.len(), 1);
    let (keys, name, source) = &intakes[0];
    assert_eq!(keys, &[key(32), key(31)]);
    assert_eq!(name.as_str(), "sanic-speed");
    assert_eq!(*source, None);
    // Nothing is started or tracked by URL on this path.
    assert!(f.serve.started.lock().unwrap().is_empty());
    assert!(f.serve.started_when_checked.lock().unwrap().is_empty());
    assert!(f.serve.tracked.lock().unwrap().is_empty());

    // Back to the index as it was filtered, saying what it did.
    let target = location(&added).to_owned();
    assert!(target.starts_with("/?q=sanic&did="), "{target}");
    let page = f.get(&target).await.body;
    let note = note_of(&page).unwrap_or_else(|| panic!("{page}"));
    assert!(
        note.contains(
            "Added org/repo#32 and its stack (org/repo#31) to sanic-speed and queued 2 reviews (2 held: manual reviews)."
        ),
        "{note}"
    );
    assert!(note.contains("1 not polled: over the "), "{note}");
    let undo_action = format!(
        r#"action="/groups/undo/{}""#,
        &target[target.find("did=").unwrap() + 4..]
    );
    assert!(note.contains(&undo_action), "{note}");

    // Undo takes out what the add made, and the group it created.
    let undo_uri = undo_action
        .trim_start_matches(r#"action=""#)
        .trim_end_matches('"')
        .to_owned();
    let undone = f.post(&undo_uri, &[("back", "/")]).await;
    assert_eq!(undone.status, StatusCode::SEE_OTHER, "{}", undone.body);
    assert!(f.store().label(label).unwrap().is_none());
    let page = f.get(location(&undone)).await.body;
    let note = note_of(&page).unwrap();
    assert!(
        note.contains("Took org/repo#32, org/repo#31 back out of sanic-speed. Deleted the group, which that add created."),
        "{note}"
    );
    assert!(!note.contains("Undo"), "{note}");
    // Once.
    let again = f.post(&undo_uri, &[("back", "/")]).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn plus_group_refuses_bad_names_untracked_prs_and_posts_without_the_token() {
    let f = fixture(false).await;
    let blank = f.post("/pr/org/repo/7/groups", &[("name", "   ")]).await;
    assert_eq!(blank.status, StatusCode::BAD_REQUEST, "{}", blank.body);
    let untracked = f
        .post("/pr/org/repo/404/groups", &[("name", "sanic-speed")])
        .await;
    assert_eq!(
        untracked.status,
        StatusCode::NOT_FOUND,
        "{}",
        untracked.body
    );
    let forged = f
        .send(
            form("/pr/org/repo/7/groups")
                .body(encode(&[("name", "sanic-speed")]))
                .unwrap(),
        )
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    // None of them reached `serve`.
    assert!(f.serve.intakes.lock().unwrap().is_empty());

    // A note nobody made says nothing.
    let page = f.get("/?did=12345").await.body;
    assert!(note_of(&page).is_none(), "{page}");
}

#[tokio::test]
async fn plus_group_on_a_member_says_so_and_offers_no_undo() {
    let f = fixture(false).await;
    let label = f.new_label("sanic-speed", None);
    f.store().add_member(label, &key(7), "me").unwrap();
    f.intake_joins(label, &[], false);
    let added = f
        .post("/pr/org/repo/7/groups", &[("name", "SANIC-SPEED")])
        .await;
    let page = f.get(location(&added)).await.body;
    let note = note_of(&page).unwrap_or_else(|| panic!("{page}"));
    assert!(
        note.contains("org/repo#7 is already in sanic-speed."),
        "{note}"
    );
    assert!(!note.contains("/groups/undo/"), "{note}");
}

#[tokio::test]
async fn a_chips_x_removes_only_that_pr_and_undo_puts_it_back() {
    let f = fixture(false).await;
    f.stack_of_three();
    let label = f.new_label("sanic-speed", None);
    for n in [31, 32] {
        f.store().add_member(label, &key(n), "me").unwrap();
    }
    let removed = f
        .post(
            &format!("/pr/org/repo/32/groups/{label}/remove"),
            &[("back", "/")],
        )
        .await;
    assert_eq!(removed.status, StatusCode::SEE_OTHER, "{}", removed.body);
    assert!(f.store().member_seq(label, &key(32)).unwrap().is_none());
    // Its stack sibling stays.
    assert!(f.store().member_seq(label, &key(31)).unwrap().is_some());

    let page = f.get(location(&removed)).await.body;
    let note = note_of(&page).unwrap();
    assert!(
        note.contains("Removed org/repo#32 from sanic-speed."),
        "{note}"
    );
    let start = note.find("/groups/undo/").unwrap();
    let undo_uri = &note[start..start + note[start..].find('"').unwrap()];
    let undone = f.post(undo_uri, &[]).await;
    assert_eq!(undone.status, StatusCode::SEE_OTHER, "{}", undone.body);
    // At the place it had.
    assert_eq!(f.store().member_seq(label, &key(32)).unwrap(), Some(2));
    let page = f.get(location(&undone)).await.body;
    assert!(
        note_of(&page)
            .unwrap()
            .contains("Put org/repo#32 back in sanic-speed."),
        "{page}"
    );

    // Not a member: nothing to remove.
    let missing = f
        .post(&format!("/pr/org/repo/8/groups/{label}/remove"), &[])
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

/// A group holds one kind: your own PR is refused from a group of reviews,
/// and someone else's from a group of your PRs, with a note and before
/// `serve` is asked.
#[tokio::test]
async fn plus_group_refuses_a_pr_of_the_other_kind_with_a_note() {
    let f = fixture(false).await;
    f.stack_of_three();
    f.new_label("sanic-speed", None);
    let refused = f
        .post(
            "/pr/org/repo/34/groups",
            &[("name", "Sanic-Speed"), ("back", "/")],
        )
        .await;
    assert_eq!(refused.status, StatusCode::SEE_OTHER, "{}", refused.body);
    assert!(f.serve.intakes.lock().unwrap().is_empty());
    let page = f.get(location(&refused)).await.body;
    let note = note_of(&page).unwrap_or_else(|| panic!("{page}"));
    assert!(
        note.contains(
            "org/repo#34 is your own PR, and sanic-speed is a group of PRs you review: \
             a group holds one kind, so it wasn't added."
        ),
        "{note}"
    );
    assert!(!note.contains("/groups/undo/"), "{note}");

    let name = sanic_core::label::LabelName::parse("rings").unwrap();
    f.store()
        .create_or_reuse_label(&name, None, sanic_store::LabelKind::Mine)
        .unwrap();
    let refused = f
        .post(
            "/pr/org/repo/31/groups",
            &[("name", "rings"), ("back", "/")],
        )
        .await;
    let page = f.get(location(&refused)).await.body;
    let note = note_of(&page).unwrap_or_else(|| panic!("{page}"));
    assert!(
        note.contains("org/repo#31 isn't yours, and rings is a group of your own PRs"),
        "{note}"
    );
    assert!(f.serve.intakes.lock().unwrap().is_empty());
}

/// Your own PR goes straight to the store, never to intake, for a group
/// of your PRs or a new name, with only your open PRs of its stack; its
/// Undo deletes the group it created.
#[tokio::test]
async fn plus_group_adds_your_own_pr_and_your_stack_without_intake() {
    let f = fixture(false).await;
    f.stack_of_three();
    let added = f
        .post(
            "/pr/org/repo/34/groups",
            &[("name", "Rings"), ("back", "/")],
        )
        .await;
    assert_eq!(added.status, StatusCode::SEE_OTHER, "{}", added.body);
    // Nothing reached `serve`: no intake, nothing queued, started or
    // tracked.
    assert!(f.serve.intakes.lock().unwrap().is_empty());
    assert!(f.serve.started.lock().unwrap().is_empty());
    assert!(f.serve.tracked.lock().unwrap().is_empty());
    let name = sanic_core::label::LabelName::parse("rings").unwrap();
    let label = f.store().label_named(&name).unwrap().unwrap();
    assert_eq!(label.kind, sanic_store::LabelKind::Mine);
    assert_eq!(f.store().member_seq(label.id, &key(34)).unwrap(), Some(1));
    assert_eq!(f.store().member_seq(label.id, &key(35)).unwrap(), Some(2));
    // Others' PRs of the stack stay out.
    assert!(f.store().member_seq(label.id, &key(32)).unwrap().is_none());
    assert_eq!(f.store().mine_pinned_count().unwrap(), 2);

    let page = f.get(location(&added)).await.body;
    let note = note_of(&page).unwrap_or_else(|| panic!("{page}"));
    assert!(
        note.contains(
            "Added org/repo#34 and its stack (org/repo#35) to Rings, a new group of your PRs."
        ),
        "{note}"
    );
    assert!(!note.contains("queued"), "{note}");
    let start = note.find("/groups/undo/").unwrap();
    let undo_uri = note[start..start + note[start..].find('"').unwrap()].to_owned();
    let undone = f.post(&undo_uri, &[("back", "/")]).await;
    assert_eq!(undone.status, StatusCode::SEE_OTHER, "{}", undone.body);
    assert!(f.store().label(label.id).unwrap().is_none());
    assert_eq!(f.store().mine_pinned_count().unwrap(), 0);
    let page = f.get(location(&undone)).await.body;
    assert!(
        note_of(&page).unwrap().contains(
            "Took org/repo#34, org/repo#35 back out of Rings. Deleted the group, which that add created."
        ),
        "{page}"
    );

    // Again, already a member: it says so, with no Undo.
    f.post("/pr/org/repo/34/groups", &[("name", "rings")]).await;
    let again = f.post("/pr/org/repo/35/groups", &[("name", "RINGS")]).await;
    let page = f.get(location(&again)).await.body;
    let note = note_of(&page).unwrap();
    assert!(note.contains("org/repo#35 is already in rings."), "{note}");
    assert!(!note.contains("/groups/undo/"), "{note}");
    assert!(f.serve.intakes.lock().unwrap().is_empty());
}

/// Someone else's PR goes to intake without the stack members that are in
/// groups of their own, and the note says where they are.
#[tokio::test]
async fn plus_group_leaves_others_stack_members_in_their_own_groups() {
    let f = fixture(false).await;
    f.stack_of_three();
    let chaos = sanic_core::label::LabelName::parse("chaos").unwrap();
    let (chaos, _) = f
        .store()
        .create_or_reuse_label(&chaos, None, sanic_store::LabelKind::Review)
        .unwrap();
    f.store().add_member(chaos, &key(31), "me").unwrap();
    let speed = f.new_label("sanic-speed", None);
    f.intake_joins(speed, &[key(32)], false);
    let added = f
        .post("/pr/org/repo/32/groups", &[("name", "sanic-speed")])
        .await;
    let asked: Vec<_> = f
        .serve
        .intakes
        .lock()
        .unwrap()
        .iter()
        .map(|(keys, ..)| keys.clone())
        .collect();
    assert_eq!(asked, [vec![key(32)]]);
    let page = f.get(location(&added)).await.body;
    let note = note_of(&page).unwrap();
    assert!(
        note.contains("Left org/repo#31 of its stack in chaos."),
        "{note}"
    );
}

/// "group" on your PR in a group of yours moves it, and its stack, to
/// the group named, and Undo puts them back where they were. A closed
/// group's name makes a fresh group.
#[tokio::test]
async fn plus_group_moves_your_pr_and_undo_puts_it_back() {
    let f = fixture(false).await;
    f.stack_of_three();
    f.post("/pr/org/repo/34/groups", &[("name", "rings")]).await;
    let rings = sanic_core::label::LabelName::parse("rings").unwrap();
    let rings = f.store().label_named(&rings).unwrap().unwrap().id;
    assert_eq!(f.store().member_seq(rings, &key(35)).unwrap(), Some(2));

    let moved = f
        .post("/pr/org/repo/34/groups", &[("name", "emeralds")])
        .await;
    let emeralds = sanic_core::label::LabelName::parse("emeralds").unwrap();
    let emeralds = f.store().label_named(&emeralds).unwrap().unwrap().id;
    assert_eq!(
        f.store().membership(&key(35)).unwrap().map(|m| m.label),
        Some(emeralds)
    );
    let page = f.get(location(&moved)).await.body;
    let note = note_of(&page).unwrap();
    assert!(
        note.contains("Moved org/repo#34, org/repo#35 from rings"),
        "{note}"
    );
    let start = note.find("/groups/undo/").unwrap();
    let undo_uri = note[start..start + note[start..].find('"').unwrap()].to_owned();
    let undone = f.post(&undo_uri, &[]).await;
    assert_eq!(undone.status, StatusCode::SEE_OTHER, "{}", undone.body);
    // Back in rings at their places, and emeralds, made by the add, is gone.
    assert_eq!(f.store().member_seq(rings, &key(34)).unwrap(), Some(1));
    assert_eq!(f.store().member_seq(rings, &key(35)).unwrap(), Some(2));
    assert!(f.store().label(emeralds).unwrap().is_none());
    let page = f.get(location(&undone)).await.body;
    let note = note_of(&page).unwrap();
    assert!(note.contains("Put org/repo#34"), "{note}");

    // One that joined another group since stays there, and the note says
    // so rather than that it went back.
    let moved = f
        .post("/pr/org/repo/34/groups", &[("name", "emeralds")])
        .await;
    let page = f.get(location(&moved)).await.body;
    let note = note_of(&page).unwrap();
    let start = note.find("/groups/undo/").unwrap();
    let undo_uri = note[start..start + note[start..].find('"').unwrap()].to_owned();
    let since = sanic_core::label::LabelName::parse("chaos").unwrap();
    let (since, _) = f
        .store()
        .create_or_reuse_label(&since, None, sanic_store::LabelKind::Mine)
        .unwrap();
    f.store().add_member(since, &key(34), "me").unwrap();
    let undone = f.post(&undo_uri, &[]).await;
    assert_eq!(undone.status, StatusCode::SEE_OTHER, "{}", undone.body);
    assert_eq!(
        f.store().membership(&key(34)).unwrap().map(|m| m.label),
        Some(since)
    );
    assert_eq!(f.store().member_seq(rings, &key(35)).unwrap(), Some(2));
    let page = f.get(location(&undone)).await.body;
    let note = note_of(&page).unwrap();
    assert!(
        note.contains("Put org/repo#35 back where it was."),
        "{note}"
    );
    assert!(note.contains("Didn't put org/repo#34 back"), "{note}");

    // With the group the add made gone, the moved PR still goes back. Its
    // stack member in a group of its own never left it.
    let moved = f
        .post("/pr/org/repo/35/groups", &[("name", "emeralds")])
        .await;
    let page = f.get(location(&moved)).await.body;
    let note = note_of(&page).unwrap();
    assert!(
        note.contains("Left org/repo#34 of its stack in chaos."),
        "{note}"
    );
    let start = note.find("/groups/undo/").unwrap();
    let undo_uri = note[start..start + note[start..].find('"').unwrap()].to_owned();
    let emeralds = sanic_core::label::LabelName::parse("emeralds").unwrap();
    let emeralds = f.store().label_named(&emeralds).unwrap().unwrap().id;
    assert!(f.store().delete_label(emeralds).unwrap());
    let undone = f.post(&undo_uri, &[]).await;
    assert_eq!(undone.status, StatusCode::SEE_OTHER, "{}", undone.body);
    assert_eq!(f.store().member_seq(rings, &key(35)).unwrap(), Some(2));
    let page = f.get(location(&undone)).await.body;
    let note = note_of(&page).unwrap();
    assert!(note.contains("is gone. Put org/repo#35 back"), "{note}");
    assert_eq!(
        f.store().membership(&key(34)).unwrap().map(|m| m.label),
        Some(since)
    );
    f.store().add_member(rings, &key(34), "me").unwrap();

    // Closed, the name is free: the add makes a new group.
    f.store().close_label(rings).unwrap();
    f.post("/pr/org/repo/34/groups", &[("name", "RINGS")]).await;
    let now = f.store().membership(&key(34)).unwrap().unwrap();
    assert_ne!(now.label, rings);
    assert_eq!(now.name, "RINGS");
    assert!(f.serve.intakes.lock().unwrap().is_empty());
}

/// A chip's × on your own PR's row takes it out of the group of your PRs,
/// and Undo puts it back.
#[tokio::test]
async fn a_chips_x_on_your_pr_removes_it_and_undo_puts_it_back() {
    let f = fixture(false).await;
    f.stack_of_three();
    f.post("/pr/org/repo/34/groups", &[("name", "rings")]).await;
    let name = sanic_core::label::LabelName::parse("rings").unwrap();
    let label = f.store().label_named(&name).unwrap().unwrap().id;
    let removed = f
        .post(&format!("/pr/org/repo/34/groups/{label}/remove"), &[])
        .await;
    assert_eq!(removed.status, StatusCode::SEE_OTHER, "{}", removed.body);
    assert!(f.store().member_seq(label, &key(34)).unwrap().is_none());
    // A group of your PRs never closes by itself.
    assert!(f.store().label(label).unwrap().unwrap().is_open());
    let page = f.get(location(&removed)).await.body;
    let note = note_of(&page).unwrap();
    assert!(note.contains("Removed org/repo#34 from rings."), "{note}");
    let start = note.find("/groups/undo/").unwrap();
    let undo_uri = note[start..start + note[start..].find('"').unwrap()].to_owned();
    f.post(&undo_uri, &[]).await;
    assert_eq!(f.store().member_seq(label, &key(34)).unwrap(), Some(1));
    assert!(f.serve.intakes.lock().unwrap().is_empty());
}

/// The script's side of a row's "group" menu: `+` opens it, focusing its
/// first item, Esc in its box closes the box's list, then the menu, before
/// Esc can reach the selection, a click outside or the focus leaving
/// closes it, and the index's refresh opens it again as it was.
#[tokio::test]
async fn the_group_menu_opens_by_plus_and_closes_by_esc_before_the_selection() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let plus = &script[position(&script, r#"case "+": {"#)..];
    let plus = &plus[..position(plus, "break;")];
    assert!(plus.contains("row.querySelector(GROUP_MENU)"), "{plus}");
    assert!(plus.contains("openGroupMenu(menu)"), "{plus}");
    // The box's Esc runs in the capture phase and stops there, so the
    // keys' handler, whose Esc clears the selection, never sees it.
    let picker = &script[position(&script, "const menu = input.closest(GROUP_MENU);")..];
    let esc = &picker[position(picker, r#"case "Escape":"#)..];
    let esc = &esc[..position(esc, "break;")];
    let list = position(esc, "if (combo.menu) {");
    let menu = position(esc, "} else if (menu) {");
    assert!(list < menu, "{esc}");
    assert!(esc[menu..].contains("e.stopPropagation();"), "{esc}");
    assert!(esc[menu..].contains("closeGroupMenu(menu, true);"), "{esc}");
    // Opening it focuses its first item: Remove on a grouped row, else
    // the box, whose focus lists the open groups.
    assert!(
        script.contains("const first = groupMenuItems(menu)[0];"),
        "focuses the first item"
    );
    // Its other items' Esc is the More menus', which comes before the
    // selection's.
    let keys = &script[position(
        &script,
        r#"    switch (e.key) {
      case "?":"#,
    )..];
    let keys = &keys[position(keys, r#"case "Escape": {"#)..];
    assert!(
        position(keys, r#"document.querySelectorAll("details.more[open]")"#)
            < position(keys, "selected[focus] = undefined;"),
        "{keys}"
    );
    for closes in [
        "if (!menu.contains(e.target) && !menu.contains(pressedAt)) menu.open = false;",
        "if (menu.open && document.hasFocus() && !menu.contains(document.activeElement)) menu.open = false;",
    ] {
        assert!(script.contains(closes), "{closes}");
    }
    // The refresh doesn't wait while it's open, nor on hover or focus
    // (only a saved draft card waits for a press to end, and only a PR's
    // page keeps out an answer with no box for what's typed there): it
    // opens the menu again on its row, with what was typed in it.
    assert_eq!(
        script.matches("e.detail.shouldSwap = false;").count(),
        2,
        "the refresh doesn't wait on an open menu"
    );
    assert!(
        script.contains("groupMenuOpen = open && swaps ? menuState(open) : null;"),
        "the open menu is noted before the swap"
    );
    assert!(
        script.contains("if (groupMenuOpen) reopenMenu(groupMenuOpen);"),
        "and opened again after it"
    );
}
