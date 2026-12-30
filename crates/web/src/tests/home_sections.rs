//! The boxes the index's lists are in: a group's or Ungrouped, what each
//! counts and in what order, the parts of Ungrouped that fold by themselves, and
//! the gold ring and chip of what needs you.

use super::*;

/// Every part that folds by itself, as `(id, open)`, in page order.
fn folds(page: &str) -> Vec<(String, bool)> {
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

/// A fixture whose index has a row in every state it can: PR 20 held by
/// manual reviews, PR 21 running, PR 10 archived, so it has nothing to do,
/// PR 23 skipped, and PR 22, yours, archived too.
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
        store
            .record_whole(&snapshot(22, "me", "Shelved"), "me", "default", &[])
            .unwrap();
        store
            .record_whole(&draft(23, "Still charging"), "me", "default", &[])
            .unwrap();
        for number in [10, 22] {
            store.set_archived(&key(number), true, "me").unwrap();
        }
    }
    f
}

/// PR `number`, a draft, which is skipped.
fn draft(number: u32, title: &str) -> PrSnapshot {
    PrSnapshot {
        is_draft: true,
        ..snapshot(number, "tails", title)
    }
}

/// What the index renders with every row showing.
const ALL: &str = "/?archived=true";

/// The rows of `list` with a gold ring, by title.
fn ringed(list: &str) -> Vec<&str> {
    let all = titles(list);
    all.into_iter()
        .filter(|title| lead_row(list, title).contains(r#"class="goldring"#))
        .collect()
}

/// Puts your PR `number` in the store, with conflicts, which need you, or
/// else waiting on its reviewers.
fn put_yours(f: &Fixture, number: u32, title: &str, needs_you: bool) {
    let snap = PrSnapshot {
        merge_state: needs_you.then(|| "DIRTY".into()),
        ..snapshot(number, "me", title)
    };
    f.store().record_whole(&snap, "me", "default", &[]).unwrap();
}

/// Every PR is a row of one box, and every box counts the rows it has.
#[tokio::test]
async fn every_box_counts_the_rows_it_holds() {
    let f = busy().await;
    let group = f.new_label("Rings", None);
    for n in [7, 20] {
        f.store().add_member(group, &key(n), "me").unwrap();
    }
    // One the lists don't have isn't counted where it isn't shown.
    f.store().add_member(group, &key(10), "me").unwrap();
    for uri in ["/", ALL, "/?q=one", "/?status=needs-you", "/?status=held"] {
        let page = f.get(uri).await.body;
        for list in ["owed", "mine"].map(|id| list_of(&page, id)) {
            for (name, count, rows) in boxes(list) {
                let shown = count.split(' ').next().unwrap();
                assert_eq!(shown, rows.to_string(), "{uri} {name}: {count}");
            }
            let in_boxes: usize = boxes(list).iter().map(|(.., rows)| rows).sum();
            assert_eq!(in_boxes, titles(list).len(), "{uri}: {list}");
        }
    }
    let page = f.get("/?q=one").await.body;
    assert_eq!(
        named_counts(list_of(&page, "owed")),
        [("Rings", "1 of 2 PRs"), ("Ungrouped", "1 of 3 PRs")]
            .map(|(name, count)| (name.to_owned(), count.to_owned()))
    );
}

/// What needs you first, the new ones leading, then by status, what has
/// nothing to do now and what's skipped folded at the end.
#[tokio::test]
async fn ungrouped_rows_run_from_what_needs_you_to_what_is_done() {
    let f = busy().await;
    let page = f.get(ALL).await.body;
    let owed = list_of(&page, "owed");
    assert_eq!(
        titles(owed),
        [
            "Add the thing",
            "Fix &lt;script&gt; escaping",
            "Held one",
            "Running one",
            "WIP: try things",
            "Still charging"
        ]
    );
    assert_eq!(titles(list_of(&page, "mine")), ["My change", "Shelved"]);
    // The first is new, and says so.
    let marks = [
        (
            "Add the thing",
            Some((
                "goldring new",
                "needs you: new, a review you haven&#39;t looked at yet",
            )),
        ),
        (
            "Fix &lt;script&gt; escaping",
            Some(("goldring", "needs you")),
        ),
        ("Held one", None),
        ("WIP: try things", None),
    ];
    for (title, mark) in marks {
        let row = lead_row(owed, title).replace("haven't", "haven&#39;t");
        let want = mark.map_or(r#"<span class="n"></span>"#.to_owned(), |(class, says)| {
            format!(
                r#"<span class="n"><span class="{class}" role="img" aria-label="{says}" title="{says}"></span></span>"#
            )
        });
        assert!(row.contains(&want), "{title}: {row}");
    }
    for (id, heading) in [
        ("owed-quiet", "Nothing to do now · 1"),
        ("owed-skipped", "Skipped · 1"),
        ("mine-archived", "Archived · 1"),
    ] {
        let fold = &page[position(&page, &format!(r#" id="{id}""#))..];
        let (summary, rows) = fold.split_once("</summary>").unwrap();
        assert!(
            summary.ends_with(&format!(
                r#"<summary><span class="group-h">{heading}</span>"#
            )),
            "{summary}"
        );
        let rows = rows.split_once("</details>").unwrap().0;
        assert_eq!(titles(rows).len(), 1, "{id}: {rows}");
    }
}

/// A new review of a PR that asks nothing of you has the dot, not the ring.
#[tokio::test]
async fn a_new_review_that_needs_nothing_of_you_has_a_dot() {
    let f = fixture(false).await;
    f.store().set_archived(&key(7), true, "me").unwrap();
    let page = f.get(ALL).await.body;
    let row = lead_row(&page, "Add the thing");
    assert!(
        row.contains(r#"<span class="n"><span class="newdot" title=""#),
        "{row}"
    );
    assert!(!row.contains("goldring"), "{row}");
}

#[tokio::test]
async fn a_list_whose_every_pr_needs_you_counts_them_all_in_its_chip() {
    let f = fixture(false).await;
    f.store().set_archived(&key(9), true, "me").unwrap();
    for (number, title) in [(31, "Spin dash"), (32, "Gold rings")] {
        put_yours(&f, number, title, true);
    }
    let page = f.get("/").await.body;
    let mine = list_of(&page, "mine");
    assert_eq!(named_counts(mine), [("Ungrouped".into(), "2 PRs".into())]);
    assert_eq!(ringed(mine), titles(mine), "{mine}");
    assert!(folds(mine).is_empty(), "{mine}");
    assert_eq!(tab_counts(&page, "mine"), ("0", Some("2")));
}

#[tokio::test]
async fn a_list_with_nothing_for_you_has_no_ring_and_no_chip() {
    let f = fixture(false).await;
    put_yours(&f, 31, "Spin dash", false);
    let page = f.get("/").await.body;
    let mine = list_of(&page, "mine");
    assert_eq!(named_counts(mine), [("Ungrouped".into(), "2 PRs".into())]);
    assert!(ringed(mine).is_empty(), "{mine}");
    assert_eq!(tab_counts(&page, "mine"), ("2", None));
    assert!(!page.contains(r#"id="needs-mine""#), "{page}");
}

/// On both tabs the groups are A to Z whatever their case, and Ungrouped is
/// last, whichever of them need you. The table of groups has the same order.
#[tokio::test]
async fn boxes_are_by_name_whichever_need_you() {
    let f = fixture(false).await;
    let group = |name: &str, kind, number| {
        let name = sanic_core::label::LabelName::parse(name).unwrap();
        let (id, ..) = f.store().create_or_reuse_label(&name, None, kind).unwrap();
        f.store().add_member(id, &key(number), "me").unwrap();
    };
    for number in [61, 62] {
        f.store()
            .record_whole(&quiet_snapshot(number, "Left alone"), "me", "default", &[])
            .unwrap();
    }
    // Whether each of your PRs needs you: the last is in no group.
    let put = |needs: [bool; 4]| {
        for (number, needs) in (31..).zip(needs) {
            put_yours(&f, number, &format!("Zone {number}"), needs);
        }
    };
    put([false, true, false, true]);
    // Neither in the order of their names nor in its reverse.
    let review = sanic_store::LabelKind::Review;
    group("Bridge reviews", review, 61);
    group("chaos reviews", review, 7);
    group("angel reviews", review, 62);
    let mine = sanic_store::LabelKind::Mine;
    group("Bridge loops", mine, 31);
    group("chaos loops", mine, 32);
    group("angel loops", mine, 33);

    // Each box's name, and whether a row of it has the ring.
    let order = |page: &str, list: &str| -> Vec<(String, bool)> {
        let list = list_of(page, list);
        let blocks = list.split(r#"<div class="lgroup"#).skip(1);
        boxes(list)
            .into_iter()
            .zip(blocks)
            .map(|((name, ..), block)| (name, block.contains(r#"class="goldring"#)))
            .collect()
    };
    let named = |names: [&str; 4], needs: [bool; 4]| -> Vec<(String, bool)> {
        names.map(str::to_owned).into_iter().zip(needs).collect()
    };
    let owed = [
        "angel reviews",
        "Bridge reviews",
        "chaos reviews",
        "Ungrouped",
    ];
    let mine = ["angel loops", "Bridge loops", "chaos loops", "Ungrouped"];
    let needs = [false, false, true, true];
    let page = f.get("/").await.body;
    assert_eq!(order(&page, "owed"), named(owed, needs), "{page}");
    assert_eq!(order(&page, "mine"), named(mine, needs), "{page}");

    // Nothing moves as what needs you changes.
    put([true, false, false, false]);
    let page = f.get("/").await.body;
    let needs = [false, true, false, false];
    assert_eq!(order(&page, "mine"), named(mine, needs), "{page}");

    let page = f.get("/groups").await.body;
    let mut rest = &page[position(&page, "<tbody>")..];
    for name in [mine[0], owed[0], mine[1], owed[1], mine[2], owed[2]] {
        rest = &rest[position(rest, &format!(">{name}<"))..];
    }
}

/// A filter that empties Ungrouped leaves its header, so its tick lives on;
/// with every PR in a group there's no box.
#[tokio::test]
async fn ungrouped_shows_while_a_list_has_prs_in_no_group() {
    let f = fixture(false).await;
    let page = f.get("/?q=nothing-has-this").await.body;
    for (list, count) in [("owed", "0 of 3 PRs"), ("mine", "0 of 1 PR")] {
        let list = list_of(&page, list);
        assert_eq!(named_counts(list), [("Ungrouped".into(), count.into())]);
        assert!(titles(list).is_empty() && folds(list).is_empty(), "{list}");
        // What the script ticks and copies.
        assert!(list.contains("data-copy"), "{list}");
        assert!(list.contains(r#"class="gtick""#), "{list}");
    }
    let owed = f.new_label("Rings", None);
    for n in [7, 8, 10] {
        f.store().add_member(owed, &key(n), "me").unwrap();
    }
    let name = sanic_core::label::LabelName::parse("Loops").unwrap();
    let mine = f
        .store()
        .create_or_reuse_label(&name, None, sanic_store::LabelKind::Mine)
        .unwrap()
        .0;
    f.store().add_member(mine, &key(9), "me").unwrap();
    for uri in ["/", "/?q=nothing-has-this"] {
        let page = f.get(uri).await.body;
        assert!(!page.contains("-ungrouped"), "{uri}: {page}");
    }
}

/// `2 of 4` as its two numbers, and `4` as 4 of 4.
fn of(count: &str) -> [usize; 2] {
    let (shown, all) = count.split_once(" of ").unwrap_or((count, count));
    [shown, all].map(|n| n.parse().unwrap())
}

/// A tab's count and its chip's add up to the list's, which its heading
/// says with how many need you, whatever the filter.
#[tokio::test]
async fn a_tabs_two_counts_add_up_to_its_list() {
    let f = busy().await;
    put_yours(&f, 31, "Spin dash", true);
    for uri in [
        "/",
        ALL,
        "/?status=needs-you",
        "/?status=held",
        "/?q=one",
        "/?author=alice",
        "/?q=thing",
    ] {
        let page = f.get(uri).await.body;
        for list in ["owed", "mine"] {
            let heading = list_of(&page, list).split_once(r#"<span class="dim">"#);
            let heading = heading.unwrap().1.split_once('<').unwrap().0;
            let (total, also) = heading.split_once(" total").unwrap();
            let (rest, need) = tab_counts(&page, list);
            let needs = need.map_or(String::new(), |need| {
                let verb = if of(need)[0] == 1 { "needs" } else { "need" };
                format!(", {need} {verb} you")
            });
            assert_eq!(also, needs, "{uri} {list}");
            let (rest, need) = (of(rest), need.map_or([0, 0], of));
            assert_eq!(
                [rest[0] + need[0], rest[1] + need[1]],
                of(total),
                "{uri} {list}"
            );
            assert_eq!(ringed(list_of(&page, list)).len(), need[0], "{uri} {list}");
        }
    }
}

/// The chip is a link beside the tab's button that filters to what needs
/// you, keeping the rest of the filter, and once it has, back.
#[tokio::test]
async fn the_gold_chip_filters_to_what_needs_you_and_back() {
    let f = fixture(false).await;
    let chip = |page: &str| {
        let at = position(page, r#" id="needs-owed""#);
        let at = page[..at].rfind("<a").unwrap();
        page[at..at + position(&page[at..], "</a>")].to_owned()
    };
    let off = f
        .get("/?archived=true&status=held&repo=org/repo")
        .await
        .body;
    // Held leaves none of them, so there's nothing to click.
    assert_eq!(tab_counts(&off, "owed"), ("0 of 3", None));

    let page = f
        .get("/?archived=true&status=ready&repo=org/repo")
        .await
        .body;
    let off = chip(&page);
    assert!(
        off.contains(r#"<a class="goldchip" id="needs-owed""#),
        "{off}"
    );
    let href = "/?archived=true&amp;status=needs-you&amp;repo=org%2Frepo";
    assert!(off.contains(&format!(r#"href="{href}""#)), "{off}");
    let says = "2 PRs need you: something in them waits on you, such as drafts to decide on or \
                comments to answer. Click to show only these.";
    assert!(off.contains(&format!(r#"title="{says}""#)), "{off}");
    assert!(
        off.contains(&format!(r#"aria-label="Reviews you owe: 2. {says}""#)),
        "{off}"
    );

    let page = f.get(&href.replace("&amp;", "&")).await.body;
    let on = chip(&page);
    assert!(on.contains(r#"class="goldchip on""#), "{on}");
    assert!(
        on.contains(r#"href="/?archived=true&amp;repo=org%2Frepo""#),
        "{on}"
    );
    let title = says.replace("only these", "all again");
    assert!(on.contains(&format!(r#"title="{title}""#)), "{on}");
    // From the other tab it keeps the filter, which the script puts in place.
    assert!(!off.contains("data-there"), "{off}");
    for (attr, value) in [
        ("data-here", "Click to show all again."),
        (
            "data-there",
            "Click to switch to this tab, still showing only these.",
        ),
        ("data-here-href", "/?archived=true&amp;repo=org%2Frepo"),
        ("data-there-href", href),
    ] {
        assert!(on.contains(&format!(r#" {attr}="{value}""#)), "{on}");
    }
    let owed = list_of(&page, "owed");
    assert_eq!(ringed(owed), titles(owed), "{owed}");
    // The facet it picks has the ring beside its words.
    assert!(
        page.contains(
            r#"<span class="fv"><span class="goldring" aria-hidden="true"></span> Needs you</span>"#
        ),
        "{page}"
    );
}

/// The script filters by the facet's own boxes, on the chip's tab.
#[tokio::test]
async fn the_script_filters_from_the_chip_in_place() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let toggle = between(&script, "function filterToNeeds()", "\n  }\n");
    assert!(
        toggle.contains(r#"boxes.find((box) => box.value === "needs-you")"#),
        "{toggle}"
    );
    assert!(
        toggle.contains(r#"htmx.trigger(filterForm, "change");"#),
        "{toggle}"
    );
    let click = between(&script, r#"closest("a[data-needs]")"#, "\n  });\n");
    assert!(
        click.contains("setTab(lists().findIndex((list) => list.id === chip.dataset.needs));"),
        "{click}"
    );
    // On the other tab, a filter that's on stays.
    assert!(
        click.contains("if (!switches || !onlyNeeds(statusBoxes())) filterToNeeds();"),
        "{click}"
    );
    // Each chip says what its click does, on every switch and refresh.
    let mark = between(&script, "function markTabs()", "\n  }\n");
    assert!(
        mark.contains("const [was, is] = open ? [there, here] : [here, there];"),
        "{mark}"
    );
    let page = f.get("/").await.body;
    assert!(
        page.contains("<th><kbd>n</kbd></th><td>only the PRs that need you"),
        "{page}"
    );
}

#[tokio::test]
async fn what_asks_nothing_starts_folded_and_ids_are_fixed() {
    let f = busy().await;
    let page = f.get(ALL).await.body;
    assert_eq!(
        folds(&page),
        [
            ("owed-quiet".into(), false),
            ("owed-skipped".into(), false),
            ("mine-archived".into(), true)
        ]
    );
    // A filter leaves the others out, and the one it keeps has its id.
    for (q, id) in [("WIP", "owed-quiet"), ("charging", "owed-skipped")] {
        let narrowed = folds(&f.get(&format!("/?archived=true&q={q}")).await.body);
        assert_eq!(narrowed, [(id.into(), false)]);
    }
}

/// A PR a rule skips is Skipped while that's all there is to say of it.
#[tokio::test]
async fn only_a_pr_whose_status_is_skipped_is_in_skipped() {
    let f = fixture(true).await;
    // An answer to you, as the fixture's PR 7 has, under ids of its own.
    let mut answered = fixture_prs()[0].threads.clone();
    answered[0].id = "t34".into();
    for comment in &mut answered[0].comments {
        comment.id.push_str("-34");
    }
    let by_me = |number: u32, title, state| {
        let snap = draft(number, title);
        PrSnapshot {
            reviews: vec![status_chips::review("me", state, &snap.head_sha)],
            review_requested: false,
            ..snap
        }
    };
    {
        let mut store = f.store();
        for snap in [
            draft(30, "Only a draft"),
            draft(31, "Shelved draft"),
            by_me(32, "Draft you approved", ReviewState::Approved),
            by_me(33, "Draft you commented on", ReviewState::Commented),
            PrSnapshot {
                threads: answered,
                ..draft(34, "Draft that asks you")
            },
        ] {
            store.record_whole(&snap, "me", "default", &[]).unwrap();
        }
        store.set_archived(&key(31), true, "me").unwrap();
    }
    let index = f.get(ALL).await.body;
    for (title, group) in [
        ("Only a draft", "Skipped"),
        ("Shelved draft", "Nothing to do now"),
        ("Draft you approved", "Nothing to do now"),
        ("Draft you commented on", "Nothing to do now"),
        ("Draft that asks you", "Needs you"),
    ] {
        assert_eq!(group_of(&index, title), group, "{title}");
    }

    // Each status of the filter leaves its own.
    let skipped = f.get("/?archived=true&status=skipped").await.body;
    let owed = list_of(&skipped, "owed");
    assert_eq!(titles(owed).len(), 2, "{owed}");
    for title in titles(owed) {
        assert_eq!(group_of(&skipped, title), "Skipped", "{title}");
    }
    assert_eq!(folds(owed), [("owed-skipped".into(), false)]);
    // Yours have no such status, so it doesn't filter them.
    assert_eq!(titles(list_of(&skipped, "mine")), ["My change"]);
    assert!(skipped.contains("not applied here: Skipped"), "{skipped}");
    let quiet = f.get("/?archived=true&status=nothing-to-do").await.body;
    let owed = list_of(&quiet, "owed");
    assert!(!titles(owed).contains(&"Only a draft"), "{owed}");
    assert_eq!(folds(owed), [("owed-quiet".into(), false)]);
}

/// A skipped PR whose review you started by hand is In flight until it's
/// done, unless something in it needs you or holds the review.
#[tokio::test]
async fn a_skipped_pr_is_in_flight_while_the_review_you_started_is() {
    let f = fixture(false).await;
    let found = [Finding::Path(".claude/skills/x/SKILL.md".into())];
    let start = |snap: &PrSnapshot, check: Option<&[Finding]>| {
        let mut store = f.store();
        store.record_whole(snap, "me", "default", &[]).unwrap();
        if let Some(found) = check {
            store
                .record_check(&snap.key, &snap.base_sha, &snap.head_sha, Ok(found))
                .unwrap();
        }
        let request = ReviewRequest {
            key: snap.key.clone(),
            author: "tails".into(),
            profile: "default".into(),
            head_sha: snap.head_sha.clone(),
            base_sha: snap.base_sha.clone(),
            trigger: ReviewTrigger::Requested,
        };
        store
            .queue_review_by_hand(&request, None)
            .unwrap()
            .unwrap()
            .id
    };
    start(&draft(40, "Draft queued"), Some(&[]));
    let running = start(&draft(41, "Draft running"), Some(&[]));
    f.store().claim_run(running).unwrap();
    start(&draft(42, "Draft being checked"), None);
    start(&draft(43, "Draft held"), Some(&found));
    // An answer to you, as the fixture's PR 7 has, under ids of its own.
    let mut answered = fixture_prs()[0].threads.clone();
    answered[0].id = "t44".into();
    for comment in &mut answered[0].comments {
        comment.id.push_str("-44");
    }
    let asks = PrSnapshot {
        threads: answered,
        ..draft(44, "Draft that asks you")
    };
    start(&asks, Some(&[]));

    let index = f.get(ALL).await.body;
    for (title, word, group) in [
        ("Draft queued", "Queued", "In flight"),
        ("Draft running", "Running", "In flight"),
        ("Draft being checked", "Checking .claude", "In flight"),
        ("Draft held", "Skipped", "Skipped"),
        ("Draft that asks you", "1 to answer", "Needs you"),
    ] {
        assert_eq!(lead_of(&index, title).1, word, "{title}");
        assert_eq!(group_of(&index, title), group, "{title}");
    }
    let page = f.get("/?archived=true&status=in-flight").await.body;
    let mut shown = titles(list_of(&page, "owed"));
    shown.sort_unstable();
    assert_eq!(
        shown,
        ["Draft being checked", "Draft queued", "Draft running"]
    );
}

#[tokio::test]
async fn the_refresh_folds_what_the_page_does() {
    let f = busy().await;
    let page = folds(&f.get(ALL).await.body);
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
    assert_eq!(folds(&poll.body), page, "{}", poll.body);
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
    assert!(!move_by.contains("\"owed-"), "{move_by}");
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

/// The script opens each box the filter leaves a row of, over the folds it
/// remembers, and keeps those made under a filter only as long as it's on.
#[tokio::test]
async fn the_script_opens_what_a_filter_finds_and_forgets_its_folds() {
    let f = fixture(false).await;
    let script = f.get("/assets/app.js").await.body;
    let apply = between(&script, "function applyGroups()", "\n  }\n");
    let order = [
        "if (filter !== foldsUnder) {",
        "filterFolds.clear();",
        "if (filterFolds.has(group.id)) setOpen(group, filterFolds.get(group.id));",
        "else if (filter !== undefined && hasRows(group)) setOpen(group, true);",
        "else if (typeof groupState[group.id] === \"boolean\")",
    ]
    .map(|needle| position(apply, needle));
    assert!(order.is_sorted(), "{apply}");
    let record = between(&script, "function recordGroup(group, open)", "\n  }\n");
    let kept = position(record, "filterFolds.set(group.id, open);\n      return;");
    assert!(kept < position(record, "remember("), "{record}");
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
    assert!(refold.contains("setOpen(group, false);"), "{refold}");
    assert!(refold.contains("peeked.delete(id);"), "{refold}");
    assert!(!refold.contains("recordGroup"), "{refold}");
    assert!(!refold.contains("remember("), "{refold}");
    // Every move draws, and drawing folds before it marks the selection.
    let draw = between(&script, "function draw(scroll)", "\n  }\n");
    assert!(
        draw.starts_with(
            "function draw(scroll) {\n    if (page === \"index\" || page === \"pr\") refold();"
        ),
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
