//! Every group at `/groups`, open, empty and past: a table with the same
//! columns for each, whose actions are the group page's own and come back to
//! it.

use sanic_core::pr::ClosedAs;
use sanic_store::LabelKind;

use super::*;

impl Fixture {
    /// An open group of your PRs with none in it.
    fn empty_mine(&self, name: &str) -> i64 {
        let name = sanic_core::label::LabelName::parse(name).unwrap();
        self.store()
            .create_or_reuse_label(&name, None, LabelKind::Mine)
            .unwrap()
            .0
    }

    /// An open group of your PRs with one of them.
    fn one_mine(&self, name: &str) -> i64 {
        let label = self.empty_mine(name);
        let snap = snapshot_in("sanic/zone", 1, "me", "Lap");
        self.store()
            .record_whole_labelled(&snap, None, "me", "default", &[], Some(label))
            .unwrap();
        label
    }
}

/// The column heads of the page's one table.
fn heads(page: &str) -> Vec<&str> {
    assert_eq!(page.matches("<table class=\"gtable\">").count(), 1);
    let head = &page[position(page, "<thead>")..position(page, "</thead>")];
    head.split("</th>")
        .filter_map(|th| th.rsplit_once('>'))
        .map(|(_, words)| words)
        .filter(|words| !words.is_empty())
        .collect()
}

/// The cells of `label`'s row, by their column's head, less the tables in
/// their popovers.
fn cells(page: &str, label: i64) -> HashMap<&str, String> {
    let mut row = page[position(page, &format!(r#"data-key="group:{label}""#))..].to_owned();
    while let Some(at) = row.find("<table>") {
        let end = at + position(&row[at..], "</table>") + "</table>".len();
        row.replace_range(at..end, "");
    }
    let row = &row[..position(&row, "</tr>")];
    let cells: Vec<String> = row
        .split("<td")
        .skip(1)
        .map(|td| td[position(td, ">") + 1..position(td, "</td>")].to_owned())
        .collect();
    let heads = heads(page);
    assert_eq!(cells.len(), heads.len(), "{row}");
    heads.into_iter().zip(cells).collect()
}

/// The `div` whose id is `id`, up to its own end tag.
fn div<'a>(page: &'a str, id: &str) -> &'a str {
    let at = position(page, &format!(r#" id="{id}""#));
    let page = &page[page[..at].rfind("<div").unwrap()..];
    let mut depth = 0;
    for (at, _) in page.match_indices('<') {
        if page[at..].starts_with("<div") {
            depth += 1;
        } else if page[at..].starts_with("</div>") {
            depth -= 1;
            if depth == 0 {
                return &page[..at];
            }
        }
    }
    panic!("#{id} doesn't end: {page}");
}

/// A page's own part, without the top bar.
fn main_of(page: &str) -> &str {
    &page[position(page, "<main>")..position(page, "</main>")]
}

#[tokio::test]
async fn every_group_has_the_same_columns_and_an_empty_cell_for_what_it_lacks() {
    let f = fixture(false).await;
    let review = f.group();
    let mine = f.one_mine("spin dash");
    let empty = f.empty_mine("chaos emeralds");
    let page = f.get("/groups").await.body;
    let all_heads = [
        "Group",
        "Kind",
        "PRs",
        "Source",
        "Date",
        "Ended",
        "Progress",
        "Copy for Slack",
        "Paste into group",
        "Rename",
        "Ungroup",
        "Delete",
    ];
    assert_eq!(heads(&page), all_heads);

    let row = cells(&page, review);
    assert_eq!(row["Kind"], "review");
    assert_eq!(row["PRs"], "8");
    assert_eq!(row["Source"], "Quinn's Slack post");
    assert!(row["Date"].starts_with("pasted "), "{row:?}");
    assert_eq!(row["Ended"], "");
    assert!(row["Progress"].contains("<svg"), "{row:?}");
    assert!(
        row["Copy for Slack"].contains(r#"aria-label="Copy SANIC-3368 for Slack""#),
        "{row:?}"
    );
    // The group page's own text.
    let own = f.get(&format!("/groups/{review}")).await.body;
    assert!(row["Copy for Slack"].contains(slack_panel(&own)), "{row:?}");
    assert!(
        row["Paste into group"].contains(&format!(r#"href="/intake?group={review}""#)),
        "{row:?}"
    );
    for (head, what) in [
        ("Rename", "rename"),
        ("Ungroup", "ungroup"),
        ("Delete", "delete"),
    ] {
        assert!(
            row[head].contains(&format!(
                r#"href="/groups/{review}/{what}?back=%2Fgroups" data-dialog aria-label="{head} SANIC-3368""#
            )),
            "{row:?}"
        );
    }

    let row = cells(&page, mine);
    assert!(row["Kind"].contains(">yours<"), "{row:?}");
    assert_eq!(row["Source"], "");
    assert!(row["Date"].starts_with("created "), "{row:?}");
    assert!(row["Copy for Slack"].contains("slack-plain"), "{row:?}");

    // Nothing to copy or to draw, but still there to manage.
    let row = cells(&page, empty);
    assert_eq!((&*row["Progress"], &*row["Copy for Slack"]), ("", ""));
    for head in ["Paste into group", "Rename", "Ungroup", "Delete"] {
        assert!(row[head].contains("chaos emeralds"), "{row:?}");
    }
    let at = position(&page, &format!(r#"data-key="group:{empty}""#));
    let row = &page[at..at + position(&page[at..], ">")];
    assert!(!row.contains("data-copy"), "{row}");

    // The index's and the group page's own actions stay off this one.
    let main = main_of(&page);
    for gone in ["details", "Review all left", "clear-finished", "<form"] {
        assert!(!main.contains(gone), "{gone}: {main}");
    }

    f.store().close_label(review).unwrap();
    f.store().close_label(mine).unwrap();
    let past = f.get("/groups").await.body;
    assert_eq!(heads(&past), all_heads);
    let at = |label: i64| position(&past, &format!(r#"data-key="group:{label}""#));
    // Open, then empty, then past.
    let past_at = position(&past, r#"<tbody id="past">"#);
    let heading = "<b>Finished &amp; ungrouped</b> Kept as history, the latest first.";
    assert!(past[past_at..].contains(heading), "{past}");
    assert!(position(&past, "<b>Empty</b>") < at(empty) && at(empty) < past_at);
    assert!(past_at < at(mine) && past_at < at(review));
    for label in [review, mine] {
        let row = cells(&past, label);
        assert!(row["Ended"].starts_with("ungrouped "), "{row:?}");
        for head in ["Progress", "Paste into group", "Ungroup"] {
            assert_eq!(row[head], "", "{head}");
        }
        // Its text is the group page's, which the script reads when asked.
        let copy = &row["Copy for Slack"];
        assert!(copy.contains("data-slack-copy"), "{copy}");
        assert!(!copy.contains("<pre"), "{copy}");
        let tr = &past[at(label)..at(label) + position(&past[at(label)..], ">")];
        assert!(
            tr.contains(&format!(r#"data-copy data-copy-from="/groups/{label}""#)),
            "{tr}"
        );
        let own = f.get(&format!("/groups/{label}")).await.body;
        let acts = div(&own, "lb-acts");
        assert!(acts.contains(slack_panel(&own)), "{acts}");
        for (head, what) in [("Rename", "rename"), ("Delete", "delete")] {
            assert!(
                row[head].contains(&format!(r#"href="/groups/{label}/{what}?back=%2Fgroups""#)),
                "{row:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_group_whose_every_pr_the_copy_hides_keeps_its_copy_button_to_say_so() {
    let f = fixture(false).await;
    let label = f.empty_mine("spin dash");
    let approved = PrSnapshot {
        review_decision: Some("APPROVED".into()),
        ..snapshot_in("sanic/zone", 3, "me", "Lap")
    };
    f.store()
        .record_whole_labelled(&approved, None, "me", "default", &[], Some(label))
        .unwrap();
    f.store().set_hide_approved(true).unwrap();
    let page = f.get("/groups").await.body;
    let copy = &cells(&page, label)["Copy for Slack"];
    assert!(copy.contains("data-slack-copy"), "{copy}");
    assert!(
        copy.contains(r#"<span class="slack-none" hidden>spin dash</span>"#),
        "{copy}"
    );
}

#[tokio::test]
async fn rename_and_delete_come_back_to_the_table() {
    let f = fixture(false).await;
    f.new_label("Other", None);
    let (list, link) = ("/groups", "back=%2Fgroups");
    for past in [false, true] {
        let label = f.new_label("spin dash", None);
        f.label_pr(label, &quiet_snapshot(91, "Anything"));
        if past {
            f.store().close_label(label).unwrap();
        }
        let uri = format!("/groups/{label}/rename");
        let cancel = format!(r#"id="cancel" href="{list}""#);
        let field = format!(r#"name="back" value="{list}""#);
        let card = f.get(&format!("{uri}?{link}")).await.body;
        assert!(card.contains(&cancel) && card.contains(&field), "{card}");
        // A name refused asks again, and still comes back.
        let mut refused = vec!["  "];
        if !past {
            refused.push("other");
        }
        for name in refused {
            let card = f.post(&uri, &[("name", name), ("back", list)]).await.body;
            assert!(card.contains(r#"class="extra error""#), "{card}");
            assert!(card.contains(&cancel) && card.contains(&field), "{card}");
        }
        let done = f.post(&uri, &[("name", "ring race"), ("back", list)]).await;
        assert_eq!(location(&done), list);

        let uri = format!("/groups/{label}/delete");
        let card = f.get(&format!("{uri}?{link}")).await.body;
        assert!(card.contains(&cancel) && card.contains(&field), "{card}");
        let done = f.post(&uri, &[("back", list)]).await;
        assert_eq!(location(&done), list);
        assert!(f.store().label(label).unwrap().is_none());
    }
}

#[tokio::test]
async fn ungroup_from_the_list_comes_back_to_it_with_its_undo() {
    let f = fixture(false).await;
    let label = f.group();
    let uri = format!("/groups/{label}/ungroup");
    let card = f.get(&format!("{uri}?back=%2Fgroups")).await.body;
    assert!(card.contains(r#"id="cancel" href="/groups""#), "{card}");
    assert!(card.contains(r#"name="back" value="/groups""#), "{card}");

    let done = f.post(&uri, &[("back", "/groups")]).await;
    let landed = location(&done).to_owned();
    assert_eq!(landed, format!("/groups?ungrouped={label}"));
    let page = f.get(&landed).await.body;
    assert!(
        page.contains("Ungrouped SANIC-3368: its PRs show as ungrouped rows now."),
        "{page}"
    );
    assert!(
        position(&page, r#"<tbody id="past">"#)
            < position(&page, &format!(r#"data-key="group:{label}""#))
    );
    let undo = format!("{uri}/undo");
    let form = &page[position(&page, &format!(r#"action="{undo}""#))..];
    let form = &form[..position(form, "</form>")];
    assert!(form.contains(r#"name="back" value="/groups""#), "{form}");
    // The note is outside what a refresh swaps, which rereads the bare list.
    assert!(position(&page, &undo) < position(&page, r#"<div id="groups" hx-get="/groups""#));

    let undone = f.post(&undo, &[("back", "/groups")]).await;
    let landed = location(&undone).to_owned();
    assert!(
        landed.starts_with(&format!("/groups?regrouped={label}&pinned=")),
        "{landed}"
    );
    let page = f.get(&landed).await.body;
    assert!(page.contains("Grouped SANIC-3368 again. "), "{page}");
    assert!(page.contains(&format!(r#"data-key="group:{label}""#)));
    assert!(!page.contains(r#"id="past""#), "{page}");
    // Spent, so an old link offers it no more; nor does one to a group that
    // no Ungroup just did, or that's gone.
    for id in [label, f.new_label("Other", None), 999] {
        let page = f.get(&format!("/groups?ungrouped={id}")).await;
        assert_eq!(page.status, StatusCode::OK, "{id}");
        assert!(!page.body.contains("/ungroup/undo"), "{id}");
    }
}

/// Only the table's own URL is come back to; for anything else an action lands
/// where it does without one.
#[tokio::test]
async fn a_made_up_back_never_leaves_the_groups() {
    let f = fixture(false).await;
    for bad in [
        "https://example.com/",
        "//example.com/groups",
        "/groups/../evil",
        "/groups?closed=1",
        "/groups#past",
        "/groups?closed=0",
        "/groups ",
        "/labels?closed=1",
        "/labels/1",
        "/labels/../evil",
        "//example.com/labels",
        "/",
        "",
    ] {
        let label = f.new_label("spin dash", None);
        let page = format!("/groups/{label}");
        let link = serde_urlencoded::to_string([("back", bad)]).unwrap();
        for what in ["rename", "ungroup", "delete"] {
            let card = f.get(&format!("{page}/{what}?{link}")).await.body;
            assert!(
                card.contains(&format!(r#"id="cancel" href="{page}""#)),
                "{bad}: {card}"
            );
            assert!(!main_of(&card).contains(r#"name="back""#), "{bad}: {card}");
        }
        let back = ("back", bad);
        let renamed = f
            .post(&format!("{page}/rename"), &[("name", "ring race"), back])
            .await;
        assert_eq!(location(&renamed), page, "{bad}");
        let ungrouped = f.post(&format!("{page}/ungroup"), &[back]).await;
        assert_eq!(location(&ungrouped), format!("{page}?ungrouped=1"), "{bad}");
        let undone = f.post(&format!("{page}/ungroup/undo"), &[back]).await;
        assert!(
            location(&undone).starts_with(&format!("{page}?regrouped=")),
            "{bad}"
        );
        let deleted = f.post(&format!("{page}/delete"), &[back]).await;
        assert_eq!(location(&deleted), "/groups", "{bad}");
    }
}

#[tokio::test]
async fn the_table_and_its_notes_escape_names_and_sources() {
    let f = fixture(false).await;
    let label = f.new_label(
        r#""><script>alert(1)</script>"#,
        Some("<img src=x onerror=alert(1)>"),
    );
    f.label_pr(label, &quiet_snapshot(91, "Anything"));
    let ungroup = format!("/groups/{label}/ungroup");
    let mut pages = vec![f.get("/groups").await.body];
    let done = f.post(&ungroup, &[("back", "/groups")]).await;
    pages.push(f.get(location(&done)).await.body);
    let undone = f
        .post(&format!("{ungroup}/undo"), &[("back", "/groups")])
        .await;
    pages.push(f.get(location(&undone)).await.body);
    for page in &pages {
        assert!(page.contains("&lt;script&gt;alert(1)"), "{page}");
        assert!(!page.contains("<script>alert"), "{page}");
        assert!(!page.contains("<img src=x"), "{page}");
        assert!(!page.contains(" style="), "{page}");
    }
}

/// A group whose every PR settled says so.
#[tokio::test]
async fn a_finished_group_says_it_settled() {
    let f = fixture(false).await;
    let label = f.new_label("ring race", None);
    f.label_pr(label, &quiet_snapshot(91, "Anything"));
    f.store()
        .mark_closed(&key(91), ClosedAs::Merged, "me")
        .unwrap();
    let page = f.get("/groups").await.body;
    let row = cells(&page, label);
    assert!(row["Ended"].starts_with("finished "), "{row:?}");
    assert!(page.contains("No group is open."), "{page}");
}

/// The script finds a row's text from its button, its row selected or not,
/// and shows the buttons again after a refresh.
#[tokio::test]
async fn the_script_works_the_tables_rows() {
    let f = fixture(false).await;
    f.group();
    let page = f.get("/groups").await.body;
    assert!(page.contains(r#"data-page="groups""#), "{page}");
    let script = f.get("/assets/app.js").await.body;
    for needle in [
        r#"const groups = document.getElementById("groups");"#,
        r#"copyForSlack(button.closest("[data-copy], #lb-acts"))"#,
        "htmx:afterSwap\", function () {\n    showSlackCopy(document);",
        r#"const row = at && at.matches("[data-copy], #lb-acts") ? at : null;"#,
        r#"if (!row || page === "groups") return;"#,
        "copyFrom(row.dataset.copyFrom);",
        // Only the latest copy writes or says anything.
        "const ask = ++copies;\n    if (!navigator.clipboard)",
        "const ask = ++copies;\n    const all = chosen(row);",
        r#"if (ask !== copies) throw new Error("overtaken");"#,
        r#"say("Copying…", true);"#,
        r#"if (resp.status === 404) why = "Copy failed: that group is gone";"#,
        // A refresh leaves the table scrolled as it was.
        "if (wrap()) wrap().scrollLeft = scrolled;",
        r#".parseFromString(text, "text/html").getElementById("lb-acts");"#,
    ] {
        assert!(script.contains(needle), "{needle}");
    }
}

/// The table's cell rules stop at its own cells: the counts' popover has a
/// table inside one.
#[tokio::test]
async fn the_tables_cell_styles_leave_its_popovers_alone() {
    let f = fixture(false).await;
    f.group();
    let page = f.get("/groups").await.body;
    assert!(page.contains(r#"role="tooltip""#), "{page}");
    let style = f.get("/assets/style.css").await.body;
    assert!(style.contains(".gtable > * > tr > :is(th, td) {"));
    for loose in [
        ".gtable :is(th, td)",
        ".gtable td",
        ".gtable th {",
        ".gtable tr",
    ] {
        assert!(!style.contains(loose), "{loose}");
    }
}

/// Bookmarks of `/labels`, where the groups were, still work.
#[tokio::test]
async fn an_old_address_goes_to_the_same_one_under_groups() {
    let f = fixture(false).await;
    let label = f.group();
    for rest in [
        String::new(),
        "?closed=1".into(),
        format!("?ungrouped={label}"),
        format!("/{label}"),
        format!("/{label}?removed=org%2Frepo%237&x=//example.com"),
        format!("/{label}/rename?back=%2Flabels"),
        format!("/{label}/ungroup"),
        format!("/{label}/delete"),
        format!("/{label}/review-left"),
    ] {
        let reply = f.get(&format!("/labels{rest}")).await;
        assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT, "{rest}");
        assert_eq!(location(&reply), format!("/groups{rest}"));
        let there = f.get(location(&reply)).await;
        assert!(!there.status.is_client_error(), "{rest}: {}", there.body);
    }
    let past = f.get("/groups?closed=1").await;
    assert_eq!(location(&past), "/groups#past");
    // An owner on GitHub may have either name.
    for owner in ["labels", "groups"] {
        for repo in ["repo", "undo", "clear-finished"] {
            let pr = f.get(&format!("/{owner}/{repo}/pull/7")).await;
            assert_eq!(location(&pr), format!("/pr/{owner}/{repo}/7"));
        }
    }
}

/// Nothing after `/labels` leads anywhere but under `/groups`.
#[tokio::test]
async fn an_old_address_never_leads_out_of_the_groups() {
    let f = fixture(false).await;
    for uri in [
        "/labels/..",
        "/labels/../settings",
        "/labels/%2e%2e/settings",
        "/labels/1/%2E%2E",
        "/labels/1/..",
        "/labels/%2F%2Fexample.com",
        "/labels/1/%5Cexample.com",
        "/labels/1/%0d%0aSet-Cookie:x",
        "/labels//example.com",
        "/labels//example.com/undo",
        "/labelsevil",
    ] {
        for reply in [f.get(uri).await, f.post(uri, &[]).await] {
            assert!(reply.status.is_client_error(), "{uri}: {}", reply.status);
            assert!(!reply.headers.contains_key(header::LOCATION), "{uri}");
        }
    }
}

/// A form of a page open since before the move is sent again as it was, and
/// each address refuses it without the token.
#[tokio::test]
async fn an_old_forms_post_is_kept_and_still_needs_its_token() {
    let f = fixture(false).await;
    let label = f.group();
    for rest in [
        format!("/{label}/rename"),
        format!("/{label}/ungroup"),
        format!("/{label}/ungroup/undo"),
        format!("/{label}/delete"),
        format!("/{label}/review-left"),
        format!("/{label}/clear-finished"),
        format!("/{label}/clear-finished/undo"),
        format!("/{label}/pr/org/repo/7/remove"),
        format!("/{label}/pr/org/repo/7/restore"),
        format!("/{label}/pr/org/repo/7/poll-again"),
    ] {
        let old = f.post(&format!("/labels{rest}"), &[]).await;
        assert_eq!(old.status, StatusCode::PERMANENT_REDIRECT, "{rest}");
        assert_eq!(location(&old), format!("/groups{rest}"));
        for uri in [format!("/labels{rest}"), location(&old).to_owned()] {
            let refused = f.send(form(&uri).body(Body::empty()).unwrap()).await;
            assert_eq!(refused.status, StatusCode::FORBIDDEN, "{uri}");
            assert!(!refused.headers.contains_key(header::LOCATION), "{uri}");
        }
    }
    // None of them did anything.
    let kept = f.store().label(label).unwrap().unwrap();
    assert!(kept.is_open() && kept.name == "SANIC-3368", "{kept:?}");

    let fields = [("name", "ring race"), ("back", "/labels")];
    let old = f.post(&format!("/labels/{label}/rename"), &fields).await;
    let done = f.post(location(&old), &fields).await;
    assert_eq!(location(&done), "/groups");
    assert_eq!(f.store().label(label).unwrap().unwrap().name, "ring race");
}

/// The old address of the table, which a page open since before the move
/// carries, comes back to the new one.
#[tokio::test]
async fn an_old_back_comes_back_to_the_groups() {
    let f = fixture(false).await;
    let label = f.group();
    for what in ["rename", "ungroup", "delete"] {
        let uri = format!("/groups/{label}/{what}?back=%2Flabels");
        let card = f.get(&uri).await.body;
        assert!(card.contains(r#"id="cancel" href="/groups""#), "{card}");
        assert!(card.contains(r#"name="back" value="/groups""#), "{card}");
    }
    let uri = format!("/groups/{label}/ungroup");
    let done = f.post(&uri, &[("back", "/labels")]).await;
    assert_eq!(location(&done), format!("/groups?ungrouped={label}"));
}
