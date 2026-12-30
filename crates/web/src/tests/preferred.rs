//! Preferred authors: gold in the lists' rows, the groups', the queue's and a
//! paste's preview, first in the Author filter, and nothing else.

use super::*;

/// How a row shows the preferred author `login`.
fn gold(login: &str) -> String {
    format!(
        r#"<span class="pref" title="Preferred author">{login}<span class="vh">, preferred author</span></span>"#
    )
}

#[tokio::test]
async fn a_preferred_authors_name_is_gold_in_every_row() {
    let f = fixture(true).await;
    let group = f.new_label("Rings", None);
    f.store().add_member(group, &key(8), "me").unwrap();
    let (alice, bob) = (gold("alice"), gold("bob"));
    let before = f.get("/").await.body;
    assert!(!before.contains(r#"class="pref""#), "{before}");

    // One by login, in any case, and one as a team's member.
    f.prefer(&["Alice", "org/backend"], &["bob"]);
    let index = f.get("/").await.body;
    assert!(lead_row(&index, "Add the thing").contains(&alice));
    // In a group of the index.
    assert!(group_block(list_of(&index, "owed"), group).contains(&bob));
    // And carol, whom nothing names, as she was.
    let carols = lead_row(&index, "WIP: try things");
    assert!(carols.contains(" · carol</span>"), "{carols}");

    let page = f.get(&format!("/groups/{group}")).await.body;
    assert!(page.contains(&bob), "{page}");

    // Everything but the names, and the filter that lists them, is as before.
    let list = |page: &str| {
        list_of(page, "owed")
            .replace(&alice, "alice")
            .replace(&bob, "bob")
    };
    assert_eq!(list(&index), list(&before));

    // A reload takes effect on the next page.
    f.prefer(&[], &[]);
    let after = f.get("/").await.body;
    assert_eq!(list_of(&after, "owed"), list_of(&before, "owed"));
}

#[tokio::test]
async fn a_preferred_author_is_gold_in_the_queue() {
    let f = fixture(false).await;
    f.with_queue();
    f.prefer(&["carol"], &[]);
    let page = f.get("/queue").await.body;
    assert!(page.contains(&gold("carol")), "{page}");
}

#[tokio::test]
async fn the_author_filter_lists_preferred_authors_first() {
    let f = fixture(false).await;
    f.prefer(&["carol", "nobody-here"], &[]);
    let page = f.get("/").await.body;
    let from = position(&page, r#"id="fdd-author""#);
    let authors = &page[from..from + position(&page[from..], "</details>")];
    let carol = position(authors, &gold("@carol"));
    assert!(carol < position(authors, "@alice"), "{authors}");
    // Only those with PRs in the list.
    assert!(!authors.contains("nobody-here"), "{authors}");
}

#[tokio::test]
async fn settings_lists_preferred_authors_with_their_teams_members() {
    let f = fixture(false).await;
    let page = f.get("/settings").await.body;
    assert!(!page.contains("Preferred authors"), "{page}");

    let backend = TeamRef::new("org", "backend");
    let members = HashSet::from(["tails".to_owned(), "knuckles".to_owned()]);
    let entries = ["sonic", "org/backend", "org/unknown"].map(Into::into);
    let preferred = PreferredAuthors {
        list: AuthorList::new(entries.to_vec()).unwrap(),
        members: Arc::new(HashMap::from([(backend, members)])),
    };
    {
        let sender = f.serve.preferred_authors.lock().unwrap();
        sender.as_ref().unwrap().send_replace(preferred);
    }
    let page = f.get("/settings").await.body;
    let section = &page[position(&page, r#"id="preferred-authors""#)..];
    let section = &section[..position(section, "<h2")];
    let dim = |says: &str| format!(r#"<span class="dim">{says}</span>"#);
    let list = format!(
        "<p>sonic, org/backend {}, org/unknown {}</p>",
        dim("(2 members)"),
        dim("(members unknown)")
    );
    assert!(section.contains(&list), "{section}");
}
