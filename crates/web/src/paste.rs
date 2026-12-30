//! Paste a batch: the dialog that reads PRs out of pasted Slack text, shows
//! what adding them would do, and adds them to one group on confirm. Only
//! `POST /intake` writes; the preview fetches and nothing more, and the live
//! list beside the paste box only parses.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use axum::{
    Form,
    body::Bytes,
    extract::{Query, State},
};
use color_eyre::eyre::eyre;
use maud::{Markup, html};
use sanic_core::{
    clock::rfc3339,
    intake::{MAX_PASTE_BYTES, Paste, PasteDay, suggest},
    label::{LabelName, LabelNameError, clean_title},
    pr::PrKey,
    repo::RepoName,
};
use sanic_store::{LabelId, LabelKind, MAX_LABEL_PINNED};
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, Held, INTAKE_LIMIT, Intake, IntakeRefusal, Intaken, MAX_INTAKE_PRS, Outcome,
    Preview, PreviewRow, Previewed, Shared, Sibling,
    intake::read_paste,
    page::{self, Card, Kind, Tone, csrf_field, keycap, pr_ref},
};

const KIND: &str = "Paste a batch";

/// What the card says while the preview's reads run: the page doesn't know
/// how many PRs the paste has until the server has parsed it.
const READING_PASTE: &str = "Reading the pasted PRs from GitHub…";

/// What the preview card says while Add reads its PRs, as the page's script
/// words it for the boxes ticked.
fn adding_text(count: u32) -> String {
    format!(
        "Reading {} from GitHub and adding {}…",
        plural(count, "PR", "PRs"),
        if count == 1 { "it" } else { "them" }
    )
}

const NOTE: &str = "Only GitHub pull request links are read; the rest of the text is ignored. \
                    Nothing is posted anywhere.";

/// What the live list says while there is no paste.
const FOUND_EMPTY: &str = "The PRs in your paste are listed here.";

/// What the manual-reviews line under the confirm button says after the
/// count.
const HELD_LINE: &str = "will be held: manual reviews. Start them from the group page.";

/// What the card says when ticking nothing would add nothing.
const NONE_LINE: &str = "Nothing would be added.";

fn page_of(app: &App, content: &Markup) -> Markup {
    page::layout_in(
        app,
        Kind::Confirm,
        KIND,
        &[html! { "paste a batch" }],
        content,
    )
}

fn plural(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `?group=`, as `GET /intake` takes it: the open group a group's Paste
/// into group asks the preview to name.
#[derive(Debug, Default, Deserialize)]
pub struct DialogQuery {
    group: Option<LabelId>,
}

/// `GET /intake`: the paste box, for the open group `?group=` names, if it
/// names one.
pub async fn dialog(State(app): State<Shared>, Query(query): Query<DialogQuery>) -> Markup {
    let group = preset(&app, query.group);
    page_of(
        &app,
        &paste_card(&app, &PreviewForm::default(), None, group),
    )
}

/// The open group `id` names, if it names one: one gone or closed since
/// its link was drawn is no preset.
fn preset(app: &App, id: Option<LabelId>) -> Option<LabelId> {
    let id = id?;
    match app.store().label(id) {
        Ok(label) => label
            .filter(sanic_store::Label::is_open)
            .map(|label| label.id),
        Err(err) => {
            tracing::warn!(group = id, "reading a pasted batch's group failed: {err:?}");
            None
        }
    }
}

/// The paste box, refilled with `paste` and saying why the last paste
/// couldn't be read, if it couldn't, and carrying the `group` its preview
/// names first. The refilled HTML is only a field's value, which the script
/// cleans into its editor as it does a paste. It isn't a confirm card's
/// form, so the dialog's `y` doesn't send it, and the script never sends it
/// unasked: a preview spends GitHub quota.
fn paste_card(
    app: &App,
    paste: &PreviewForm,
    error: Option<&str>,
    group: Option<LabelId>,
) -> Markup {
    html! {
        div.cf data-intake="paste" {
            p.kind { (KIND) }
            h1 { "Paste a batch" }
            div.pb-cols {
                form.pb-paste method="post" action="/intake/preview"
                    data-max-bytes=(MAX_PASTE_BYTES)
                    data-working=(READING_PASTE) data-limit-ms=(INTAKE_LIMIT.as_millis()) {
                    (csrf_field(app))
                    // Set by the page's script from its editor, which it puts
                    // in the textarea's place, and the browser's date. The
                    // HTML is in a textarea since the browser refills one on
                    // coming back, but not a hidden input.
                    textarea name="html" aria-hidden="true" tabindex="-1" hidden { (paste.html) }
                    input type="hidden" name="day" value="";
                    @if let Some(group) = group {
                        input type="hidden" name="group" value=(group);
                    }
                    label.instruction #intake-text-l for="intake-text" { "Slack messages, one or several" }
                    textarea #intake-text name="text" rows="10" autofocus spellcheck="false"
                        placeholder="Paste here" { (paste.text) }
                    @if let Some(error) = error {
                        p.pb-err role="alert" { (error) }
                    }
                    p.note.pb-note { (NOTE) }
                    div.btns {
                        button.btn.go type="submit" { "Preview" (keycap("Ctrl/Cmd-Enter")) }
                        a.btn #cancel href="/" { "Cancel" (keycap("Esc")) }
                    }
                }
                // After the form, so Tab goes from the box to Preview, not
                // through the links. The script shows it and keeps it
                // current; without the script it would never fill.
                section.pb-found data-read="/intake/found" aria-labelledby="pb-found-h" hidden {
                    h2.instruction #pb-found-h { "Pull requests in the paste" }
                    (found_list(&Found::Empty))
                }
            }
        }
    }
}

/// What the live list has to show.
enum Found<'a> {
    /// Nothing was pasted yet.
    Empty,
    /// Why Preview would refuse the paste.
    Refused(&'a str),
    Prs(&'a Paste),
}

/// The live list: a line the script reads out as it changes, then the PRs,
/// outside that line so a paste isn't read out link by link. Both are always
/// there for the script to fill. A link opens a tab of its own, so following
/// it doesn't lose the paste.
fn found_list(found: &Found) -> Markup {
    let prs = match found {
        Found::Prs(paste) => paste.prs.as_slice(),
        Found::Empty | Found::Refused(_) => &[],
    };
    html! {
        p.pb-said role="status" {
            @match found {
                Found::Empty => (FOUND_EMPTY),
                Found::Refused(why) => (why),
                Found::Prs(_) => (plural(count(prs.iter()), "PR", "PRs")),
            }
        }
        ul.pb-prs {
            @for key in prs {
                li {
                    (page::outbound(Some("ref"), &key.url(), None, &html! { (key) " ↗" }))
                    @if let Found::Prs(paste) = found && let Some(title) = paste.title(key) {
                        span.pb-title { (clean_title(title)) }
                    }
                }
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct PreviewForm {
    #[serde(default)]
    text: String,
    /// The script's editor as HTML, when it holds a link.
    #[serde(default)]
    html: String,
    /// The browser's local `YYYY-MM-DD`.
    #[serde(default)]
    day: String,
    /// The open group to name first, in place of the paste's suggestion.
    group: Option<LabelId>,
}

impl PreviewForm {
    /// The paste, which names at least one PR, or why there is nothing to
    /// preview. The preview and the live list both read it here, so they
    /// can't disagree.
    fn read(&self) -> Result<Paste, String> {
        let html = (!self.html.is_empty()).then_some(self.html.as_str());
        let paste = read_paste(&self.text, html).map_err(|refused| refused.to_string())?;
        match paste.nothing_found() {
            Some(nothing) => Err(nothing.to_string()),
            None => Ok(paste),
        }
    }
}

/// `POST /intake/found`: the live list for the paste so far. It only parses:
/// it has no [`App`], so it can't reach GitHub, the store or `serve`.
pub async fn found(Form(form): Form<PreviewForm>) -> Markup {
    if form.text.trim().is_empty() && form.html.is_empty() {
        return found_list(&Found::Empty);
    }
    match form.read() {
        Ok(paste) => found_list(&Found::Prs(&paste)),
        Err(why) => found_list(&Found::Refused(&why)),
    }
}

/// `POST /intake/preview`: reads the paste, asks `serve` what adding its
/// PRs would do, and shows that.
pub async fn preview(
    State(app): State<Shared>,
    Form(form): Form<PreviewForm>,
) -> Result<Markup, Error> {
    let group = preset(&app, form.group);
    let again = |why: &str| page_of(&app, &paste_card(&app, &form, Some(why), group));
    let paste = match form.read() {
        Ok(paste) => paste,
        Err(why) => return Ok(again(&why)),
    };
    let previewed = app.control.intake_preview(paste.prs.clone()).await?;
    let preview = match previewed {
        Previewed::Rows(preview) => preview,
        Previewed::RateLimited(wait) => {
            return Ok(again(&format!(
                "GitHub rate limit; try again in {}",
                seconds(wait)
            )));
        }
    };
    let (labels, current) = {
        let store = app.store();
        (
            store.labels(false).map_err(Error::internal)?,
            store.open_memberships().map_err(Error::internal)?,
        )
    };
    let named = group.and_then(|id| labels.iter().find(|l| l.id == id).map(|l| l.name.clone()));
    let open: Vec<String> = labels.into_iter().map(|label| label.name).collect();
    let current: HashMap<PrKey, String> = current
        .into_iter()
        .map(|(key, (_, name))| (key, name))
        .collect();
    // The clock's UTC date, when the browser sent none.
    let day = PasteDay::parse(&form.day)
        .or_else(|| PasteDay::parse(rfc3339(app.clock.now()).get(..10).unwrap_or_default()))
        .ok_or_else(|| Error::internal(eyre!("the clock's date didn't parse")))?;
    let groups = Groups {
        open: &open,
        current: &current,
        named: named.as_deref(),
    };
    let content = preview_card(&app, &paste, &preview, day, &groups);
    Ok(page_of(&app, &content))
}

pub(crate) fn seconds(wait: Duration) -> String {
    format!("{} s", wait.as_secs().max(1))
}

/// The tone of a review on its way: what holds it, if anything does.
fn will_run(held: Option<Held>) -> &'static str {
    match held {
        Some(Held::Manual) => "t-held",
        Some(Held::Claude) => "t-safety",
        None => "t-run",
    }
}

/// What an outcome is called, how its tag looks, and what more it says.
fn outcome_words(outcome: &Outcome, key: &PrKey) -> (&'static str, &'static str, String) {
    let held = |held: Option<Held>| match held {
        Some(Held::Manual) => "held: manual reviews",
        Some(Held::Claude) => "held: touches .claude",
        None => "",
    };
    match outcome {
        Outcome::NotVisible => (
            "Not visible",
            "t-done",
            "gone, or not visible with your token".into(),
        ),
        Outcome::NoProfile => (
            "No profile",
            "t-done",
            format!("no profile covers {}", key.repo),
        ),
        Outcome::OtherKind(LabelKind::Review) => (
            "Not added",
            "t-done",
            "yours: a group of PRs you review can't hold it".into(),
        ),
        Outcome::OtherKind(LabelKind::Mine) => (
            "Not added",
            "t-done",
            "not yours: a group of your PRs can't hold it".into(),
        ),
        Outcome::Merged => ("Merged", "t-merged", String::new()),
        Outcome::Closed => ("Closed", "t-closed", String::new()),
        Outcome::Yours => ("Yours", "t-done", "joins only a group of your PRs".into()),
        Outcome::Archived => ("Archived", "t-done", String::new()),
        Outcome::OverCap => (
            "Over the cap",
            "t-wait",
            format!("not polled: over the {MAX_LABEL_PINNED}-PR group cap"),
        ),
        Outcome::AlreadyQueued { running, held: h } => {
            let state = match (h, running) {
                (Some(_), _) => held(*h),
                (None, true) => "running",
                (None, false) => "queued",
            };
            ("Already queued", will_run(*h), state.into())
        }
        Outcome::AlreadyReviewed => ("Already reviewed", "t-done", String::new()),
        Outcome::Skipped(reason) => ("Skipped", "t-done", reason.clone()),
        Outcome::WillQueue { held: h } => ("Will queue", will_run(*h), held(*h).into()),
    }
}

/// What the preview knows of the groups: the open ones' names, the one
/// each PR is in now, and the one the dialog was opened for.
struct Groups<'a> {
    open: &'a [String],
    current: &'a HashMap<PrKey, String>,
    named: Option<&'a str>,
}

/// The group field's prefill and the other names the paste suggests, from
/// the paste and the titles the preview fetched. Names repeat across them,
/// so the others are deduplicated against each other and the prefill by
/// [`LabelName::key`].
fn label_suggestions(paste: &Paste, preview: &Preview, day: PasteDay) -> (String, Vec<String>) {
    let titles: Vec<&str> = preview
        .rows
        .iter()
        .filter_map(|row| row.title.as_deref())
        .collect();
    let suggestions = suggest(paste, &titles, day);
    let mut seen = HashSet::new();
    if let Ok(name) = LabelName::parse(&suggestions.prefill.name) {
        seen.insert(name.key());
    }
    let others = suggestions
        .chips
        .into_iter()
        .filter(|chip| LabelName::parse(&chip.name).is_ok_and(|name| seen.insert(name.key())))
        .map(|chip| chip.name)
        .collect();
    (suggestions.prefill.name, others)
}

/// The stack members that weren't pasted, once each, and every repo the
/// card lists, in the order the paste first names them.
fn siblings_and_repos(preview: &Preview) -> (Vec<&Sibling>, Vec<&RepoName>) {
    let pasted: HashSet<&PrKey> = preview.rows.iter().map(|row| &row.key).collect();
    let mut seen = HashSet::new();
    let siblings: Vec<&Sibling> = preview
        .siblings
        .iter()
        .filter(|s| !pasted.contains(&s.key) && seen.insert(&s.key))
        .collect();
    let mut repos = Vec::new();
    let keys = preview
        .rows
        .iter()
        .map(|row| &row.key)
        .chain(siblings.iter().map(|s| &s.key));
    for key in keys {
        if !repos.contains(&&key.repo) {
            repos.push(&key.repo);
        }
    }
    (siblings, repos)
}

fn held_by_manual(outcome: &Outcome) -> bool {
    matches!(
        outcome,
        Outcome::WillQueue {
            held: Some(Held::Manual)
        }
    )
}

/// The preview: every pasted PR with what adding it does, the stack members
/// that weren't pasted, the group field and the confirm button. The group
/// the dialog was opened for is the prefill, and the paste's own
/// suggestions are offered with the open groups.
fn preview_card(
    app: &App,
    paste: &Paste,
    preview: &Preview,
    day: PasteDay,
    groups: &Groups,
) -> Markup {
    let (suggested, mut others) = label_suggestions(paste, preview, day);
    let prefill = match groups.named {
        Some(named) => {
            others.insert(0, suggested);
            named.to_owned()
        }
        None => suggested,
    };
    let source = paste
        .sender
        .as_ref()
        .map(|sender| format!("{sender}'s Slack post"));
    let (siblings, repos) = siblings_and_repos(preview);
    let manual_held = count(
        preview
            .rows
            .iter()
            .filter(|row| held_by_manual(&row.outcome)),
    );
    let unread = u32::try_from(paste.unread).unwrap_or(u32::MAX);

    html! {
        div.cf data-intake="preview" {
            p.kind { (KIND) }
            h1 { "Add these PRs to a group?" }
            form.pb-preview method="post" action="/intake"
                data-working=(adding_text(preview.adds))
                data-limit-ms=(INTAKE_LIMIT.as_millis()) {
                (csrf_field(app))
                @if let Some(source) = &source {
                    input type="hidden" name="source" value=(source);
                }
                @if unread > 0 {
                    p.note.pb-unread {
                        (plural(unread, "link wasn't a GitHub PR", "links weren't GitHub PRs"))
                    }
                }
                @for repo in &repos {
                    section.pb-repo {
                        h2 { (repo) }
                        ul.pb-rows {
                            @for row in preview.rows.iter().filter(|row| &row.key.repo == *repo) {
                                (row_item(app, row, groups.current.get(&row.key).map(String::as_str), &prefill))
                            }
                            @for sibling in siblings.iter().filter(|s| &s.key.repo == *repo) {
                                (sibling_item(sibling, groups.current.get(&sibling.key).map(String::as_str), &prefill))
                            }
                        }
                    }
                }
                (group_field(&prefill, &others, groups.open))
                div.btns {
                    button.btn.go type="submit" disabled[preview.adds == 0] {
                        span.pb-go { (confirm_text(preview.adds, preview.queues)) }
                        (keycap("Ctrl/Cmd-Enter"))
                    }
                    a.btn #cancel href="/" { "Cancel" (keycap("Esc")) }
                }
                // Only what applies is rendered; the script keeps it so as boxes
                // are ticked, in the same words.
                div.pb-lines {
                    @if manual_held > 0 {
                        p.cost.pb-held {
                            (manual_held) " " (if manual_held == 1 { "review" } else { "reviews" })
                            " " (HELD_LINE)
                        }
                    }
                    @if preview.adds == 0 { p.cost.pb-none { (NONE_LINE) } }
                }
            }
        }
    }
}

/// The group box: one name, which a datalist completes without the script
/// from the open groups and then the paste's other suggestions (`others`),
/// each once, ignoring case.
fn group_field(prefill: &str, others: &[String], open_labels: &[String]) -> Markup {
    let mut seen = HashSet::new();
    let names: Vec<&String> = open_labels
        .iter()
        .chain(others)
        .filter(|name| LabelName::parse(name).is_ok_and(|name| seen.insert(name.key())))
        .collect();
    html! {
        div.pb-labels {
            label.instruction for="intake-label" { "Group" }
            input #intake-label type="text" name="label" list="open-labels"
                value=(prefill) autocomplete="off" spellcheck="false" maxlength="80" required;
            datalist #open-labels {
                @for name in names { option value=(name) {} }
            }
        }
    }
}

/// "moves from <group>", for a PR in an open group now: joining another
/// takes it out of that one. Hidden while the group box names that same
/// group (`prefill` as served, and then the script, by `data-from`).
fn moves_from(group: Option<&str>, prefill: &str) -> Markup {
    let same = |group: &str| {
        LabelName::parse(group)
            .ok()
            .zip(LabelName::parse(prefill).ok())
            .is_some_and(|(a, b)| a.key() == b.key())
    };
    html! {
        @if let Some(group) = group {
            span.pb-moves data-from=(group) hidden[same(group)] { "moves from " (group) }
        }
    }
}

fn count<T>(items: impl Iterator<Item = T>) -> u32 {
    u32::try_from(items.count()).unwrap_or(u32::MAX)
}

/// The confirm button's words. The script words it again as boxes are
/// ticked, and adds what a ticked stack sibling may bring.
fn confirm_text(adds: u32, queues: u32) -> String {
    format!(
        "Add {} and queue {}",
        plural(adds, "PR", "PRs"),
        plural(queues, "review", "reviews")
    )
}

fn row_item(app: &App, row: &PreviewRow, group: Option<&str>, prefill: &str) -> Markup {
    let (word, tone, more) = outcome_words(&row.outcome, &row.key);
    let queues = u32::from(row.outcome.queues());
    let held = u32::from(held_by_manual(&row.outcome));
    html! {
        li.pb-row {
            @if row.outcome.labelled() {
                label.pb-pick {
                    input type="checkbox" name="key" value=(row.key.to_string()) checked
                        data-adds="1" data-queues=(queues) data-held=(held);
                    span.vh { "Add " (row.key) }
                }
            } @else {
                span.pb-pick {}
            }
            // Nothing to do has the index's dash, not a filled dot.
            span.stag.(tone).(if tone == "t-done" { "s-dash" } else { "s-dot" }) { (word) }
            @if !more.is_empty() { span.pb-more { (more) } }
            @if row.outcome.labelled() { (moves_from(group, prefill)) }
            span.pb-t {
                @if let Some(title) = &row.title { (clean_title(title)) }
                @else { span.dim { "not visible with your token" } }
            }
            span.pb-m {
                (pr_ref(&row.key))
                @if let Some(author) = &row.author { " · " (app.author(author)) }
                @if let Some(stack) = row.stack { " · in a stack, position " (stack.position) }
            }
        }
    }
}

fn sibling_item(sibling: &Sibling, group: Option<&str>, prefill: &str) -> Markup {
    html! {
        li.pb-row.pb-sibling {
            label.pb-pick {
                input type="checkbox" name="key" value=(sibling.key.to_string())
                    data-adds="1" data-queues="0" data-held="0" data-sibling="true";
                span.vh { "Add " (sibling.key) }
            }
            span.stag.t-wait.s-ring { "Not pasted" }
            span.pb-more { "in a stack with #" (sibling.of.number) ", not pasted" }
            (moves_from(group, prefill))
            span.pb-m { (pr_ref(&sibling.key)) " · position " (sibling.position) }
        }
    }
}

/// What `POST /intake` asks for, read and checked.
struct Confirmed {
    keys: Vec<PrKey>,
    label: LabelName,
    source: Option<String>,
}

/// The values of the form's `name` fields, in order.
fn field<'a>(
    pairs: &'a [(String, String)],
    name: &'a str,
) -> impl Iterator<Item = &'a (String, String)> {
    pairs.iter().filter(move |(field, _)| field == name)
}

/// Reads `body`, a form with repeated `key` fields and one `label`, into
/// the PRs and the group it names. Past the bound, or with more than one
/// group, it's refused before any is parsed.
fn read_confirm(body: &[u8]) -> Result<Confirmed, Error> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_bytes(body)
        .map_err(|err| Error::BadRequest(format!("the form didn't parse: {err}")))?;
    let named = |name| field(&pairs, name);
    if named("key").count() > MAX_INTAKE_PRS {
        return Err(Error::BadRequest(IntakeRefusal::TooManyPrs.to_string()));
    }
    let mut labels = named("label").filter(|(_, v)| !v.trim().is_empty());
    let label = labels.next();
    if labels.next().is_some() {
        return Err(Error::BadRequest("name one group".into()));
    }
    let mut keys: Vec<PrKey> = Vec::new();
    for (_, value) in named("key") {
        let key = PrKey::parse_ref(value)
            .map_err(|why| Error::BadRequest(format!("`{}` isn't a PR: {why}", shown(value))))?;
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    if keys.is_empty() {
        return Err(Error::BadRequest("tick at least one PR".into()));
    }
    let Some((_, label)) = label else {
        return Err(Error::BadRequest("name a group".into()));
    };
    let label = LabelName::parse(label)
        .map_err(|why: LabelNameError| Error::BadRequest(why.to_string()))?;
    let source = named("source")
        .next()
        .and_then(|(_, value)| sanic_core::label::clean_source(value));
    Ok(Confirmed {
        keys,
        label,
        source,
    })
}

/// A value from the form, cut short for an error line.
fn shown(value: &str) -> String {
    value.chars().take(80).collect()
}

/// `POST /intake`: adds the ticked PRs to the group, then says what that
/// did. Every field is read again as untrusted: a forged one can only name
/// a PR that could have been pasted.
pub async fn intake(State(app): State<Shared>, body: Bytes) -> Result<Markup, Error> {
    let Confirmed {
        keys,
        label,
        source,
    } = read_confirm(&body)?;
    info!(prs = keys.len(), "adding a pasted batch");
    let done = match app.control.intake(keys, label.clone(), source).await? {
        Intake::Done(intaken) => intaken,
        Intake::RateLimited(wait) => {
            return Err(Error::Refused(format!(
                "GitHub rate limit; nothing was added; try again in {}",
                seconds(wait)
            )));
        }
        Intake::Refused(why) => return Err(Error::Refused(why.to_string())),
    };
    // As stored, whose case may differ from what was typed.
    let name = app
        .store()
        .label(done.label)
        .map_err(Error::internal)?
        .map_or_else(|| label.to_string(), |label| label.name);
    let lines = landing_notice(&done, &name);
    let card = page::card(&Card {
        kind: KIND,
        heading: html! { (lines[0]) },
        title: "The batch you pasted",
        meta: html! { (name) },
        extra: html! {
            @for line in &lines[1..] { p.note { (line) } }
        },
        cost: None,
        go: html! {},
        back: ("/", "Home"),
        back_to_list: false,
        tone: Tone::Done,
    });
    Ok(page_of(&app, &card))
}

/// What adding a batch did, as lines: the first says how many PRs and
/// reviews, and each after is something more worth knowing. `name` is the
/// group's.
#[must_use]
pub fn landing_notice(done: &Intaken, name: &str) -> Vec<String> {
    notice_lines(done, name, &plural(done.added, "PR", "PRs"))
}

/// [`landing_notice`], saying `what` was added in place of how many PRs.
pub(crate) fn notice_lines(done: &Intaken, name: &str, what: &str) -> Vec<String> {
    let manual = count_held(done, Held::Manual);
    let claude = count_held(done, Held::Claude);
    let mut held = Vec::new();
    if manual > 0 {
        held.push(format!("{manual} held: manual reviews"));
    }
    if claude > 0 {
        held.push(format!("{claude} held: touches .claude"));
    }
    if held.is_empty() && done.held > 0 {
        held.push(format!("{} held", done.held));
    }
    let held_note = if held.is_empty() {
        String::new()
    } else {
        format!(" ({})", held.join(", "))
    };
    let first = format!(
        "Added {what} to {name} and queued {}{held_note}.",
        plural(done.queued, "review", "reviews")
    );
    let mut lines = vec![first];
    if done.over_cap > 0 {
        lines.push(format!(
            "{} not polled: over the {MAX_LABEL_PINNED}-PR group cap",
            done.over_cap
        ));
    }
    lines.extend(moved_lines(&done.moved, &done.finished));
    if done.closed {
        lines.push(format!(
            "{name} finished: every PR in it is merged, closed or yours"
        ));
    }
    lines
}

fn count_held(done: &Intaken, why: Held) -> u32 {
    let n = done
        .outcomes
        .iter()
        .filter(|(_, outcome)| matches!(outcome, Outcome::WillQueue { held: Some(h) } if *h == why))
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// What moving `moved` from their groups did, one line per group they
/// left: "Moved org/repo#4 from sanic-speed", and whether that finished
/// it (`finished`).
pub(crate) fn moved_lines(moved: &[sanic_store::MovedPr], finished: &[LabelId]) -> Vec<String> {
    let mut froms: Vec<(LabelId, &str, Vec<String>)> = Vec::new();
    for m in moved {
        match froms.iter_mut().find(|(id, _, _)| *id == m.from) {
            Some((_, _, keys)) => keys.push(m.key.to_string()),
            None => froms.push((m.from, &m.name, vec![m.key.to_string()])),
        }
    }
    froms
        .into_iter()
        .map(|(id, name, keys)| {
            let mut line = format!("Moved {} from {name}", keys.join(", "));
            if finished.contains(&id) {
                line.push_str(", which finished: every PR left in it is settled");
            }
            line
        })
        .collect()
}
