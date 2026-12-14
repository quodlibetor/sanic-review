//! Paste a batch: the dialog that reads PRs out of pasted Slack text, shows
//! what adding them would do, and adds them to labels on confirm. Only
//! `POST /intake` writes; the preview fetches and nothing more.

use std::{collections::HashSet, time::Duration};

use axum::{Form, body::Bytes, extract::State};
use color_eyre::eyre::eyre;
use maud::{Markup, html};
use sanic_core::{
    clock::rfc3339,
    intake::{MAX_PASTE_BYTES, Paste, PasteDay, suggest},
    label::{LabelName, LabelNameError},
    pr::PrKey,
    repo::RepoName,
};
use sanic_store::{LabelKind, MAX_LABEL_PINNED};
use serde::Deserialize;
use tracing::info;

use crate::{
    App, Error, Held, INTAKE_LIMIT, Intake, IntakeRefusal, Intaken, MAX_INTAKE_LABELS,
    MAX_INTAKE_PRS, Outcome, Preview, PreviewRow, Previewed, Shared, Sibling,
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

/// `GET /intake`: the paste box.
pub async fn dialog(State(app): State<Shared>) -> Markup {
    page_of(&app, &paste_card(&app, "", None))
}

/// The paste box, refilled with `text` and saying why the last paste
/// couldn't be read, if it couldn't. It isn't a confirm card's form, so the
/// dialog's `y` doesn't send it, and the script never sends it unasked: a
/// preview spends GitHub quota.
fn paste_card(app: &App, text: &str, error: Option<&str>) -> Markup {
    html! {
        div.cf data-intake="paste" {
            p.kind { (KIND) }
            h1 { "Paste a batch" }
            form.pb-paste method="post" action="/intake/preview"
                data-max-bytes=(MAX_PASTE_BYTES)
                data-working=(READING_PASTE) data-limit-ms=(INTAKE_LIMIT.as_millis()) {
                (csrf_field(app))
                // Set by the page's script from the clipboard's HTML and the
                // browser's date.
                input type="hidden" name="html" value="";
                input type="hidden" name="day" value="";
                label.instruction for="intake-text" { "Slack messages, one or several" }
                textarea #intake-text name="text" rows="10" autofocus spellcheck="false"
                    placeholder="Paste here" { (text) }
                @if let Some(error) = error {
                    p.pb-err role="alert" { (error) }
                }
                p.note.pb-note { (NOTE) }
                div.btns {
                    button.btn.go type="submit" { "Preview" (keycap("Ctrl/Cmd-Enter")) }
                    a.btn #cancel href="/" { "Cancel" (keycap("Esc")) }
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct PreviewForm {
    #[serde(default)]
    text: String,
    /// The clipboard's `text/html`, when the script had it.
    #[serde(default)]
    html: String,
    /// The browser's local `YYYY-MM-DD`.
    #[serde(default)]
    day: String,
}

/// `POST /intake/preview`: reads the paste, asks `serve` what adding its
/// PRs would do, and shows that.
pub async fn preview(
    State(app): State<Shared>,
    Form(form): Form<PreviewForm>,
) -> Result<Markup, Error> {
    let html = (!form.html.is_empty()).then_some(form.html.as_str());
    let paste = match read_paste(&form.text, html) {
        Ok(paste) => paste,
        Err(refused) => {
            return Ok(page_of(
                &app,
                &paste_card(&app, &form.text, Some(&refused.to_string())),
            ));
        }
    };
    if let Some(nothing) = paste.nothing_found() {
        return Ok(page_of(
            &app,
            &paste_card(&app, &form.text, Some(&nothing.to_string())),
        ));
    }
    let previewed = app.control.intake_preview(paste.prs.clone()).await?;
    let preview = match previewed {
        Previewed::Rows(preview) => preview,
        Previewed::RateLimited(wait) => {
            let why = format!("GitHub rate limit; try again in {}", seconds(wait));
            return Ok(page_of(&app, &paste_card(&app, &form.text, Some(&why))));
        }
    };
    let open: Vec<String> = app
        .store()
        .labels(false)
        .map_err(Error::internal)?
        .into_iter()
        .map(|label| label.name)
        .collect();
    // The clock's UTC date, when the browser sent none.
    let day = PasteDay::parse(&form.day)
        .or_else(|| PasteDay::parse(rfc3339(app.clock.now()).get(..10).unwrap_or_default()))
        .ok_or_else(|| Error::internal(eyre!("the clock's date didn't parse")))?;
    let content = preview_card(&app, &paste, &preview, day, &open);
    Ok(page_of(&app, &content))
}

pub(crate) fn seconds(wait: Duration) -> String {
    format!("{} s", wait.as_secs().max(1))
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
            "t-fail",
            "gone, or not visible with your token".into(),
        ),
        Outcome::NoProfile => (
            "No profile",
            "t-fail",
            format!("no profile covers {}", key.repo),
        ),
        Outcome::OtherKind(LabelKind::Review) => (
            "Not added",
            "t-fail",
            "yours: a group of PRs you review can't hold it".into(),
        ),
        Outcome::OtherKind(LabelKind::Mine) => (
            "Not added",
            "t-fail",
            "not yours: a group of your PRs can't hold it".into(),
        ),
        Outcome::Merged => ("Merged", "t-done", String::new()),
        Outcome::Closed => ("Closed", "t-done", String::new()),
        Outcome::Yours => ("Yours", "t-done", "joins only a group of your PRs".into()),
        Outcome::Archived => ("Archived", "t-done", String::new()),
        Outcome::OverCap => (
            "Over the cap",
            "t-quiet",
            format!("not polled: over the {MAX_LABEL_PINNED}-PR group cap"),
        ),
        Outcome::AlreadyQueued { running, held: h } => {
            let state = match (h, running) {
                (Some(_), _) => held(*h),
                (None, true) => "running",
                (None, false) => "queued",
            };
            ("Already queued", "t-quiet", state.into())
        }
        Outcome::AlreadyReviewed => ("Already reviewed", "t-done", String::new()),
        Outcome::Skipped(reason) => ("Skipped", "t-quiet", reason.clone()),
        Outcome::WillQueue { held: h } => ("Will queue", "t-ready", held(*h).into()),
    }
}

/// The label field's prefill and the chips under it, from the paste and
/// the titles the preview fetched. Names repeat across them, so chips are
/// deduplicated against each other and the prefill by [`LabelName::key`].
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
    let chips = suggestions
        .chips
        .into_iter()
        .filter(|chip| LabelName::parse(&chip.name).is_ok_and(|name| seen.insert(name.key())))
        .map(|chip| chip.name)
        .collect();
    (suggestions.prefill.name, chips)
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
/// that weren't pasted, the labels field and the confirm button.
fn preview_card(
    app: &App,
    paste: &Paste,
    preview: &Preview,
    day: PasteDay,
    open_labels: &[String],
) -> Markup {
    let (prefill, chips) = label_suggestions(paste, preview, day);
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
                                (row_item(row))
                            }
                            @for sibling in siblings.iter().filter(|s| &s.key.repo == *repo) {
                                (sibling_item(sibling))
                            }
                        }
                    }
                }
                (labels_field(&prefill, &chips, open_labels))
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

/// The labels box, which a datalist of `open_labels` completes without the
/// script, and the paste's other suggestions as chips to tick.
fn labels_field(prefill: &str, chips: &[String], open_labels: &[String]) -> Markup {
    html! {
        div.pb-labels {
            label.instruction for="intake-label" { "Labels" }
            input #intake-label type="text" name="label" list="open-labels"
                value=(prefill) autocomplete="off" spellcheck="false" maxlength="80";
            datalist #open-labels {
                @for name in open_labels { option value=(name) {} }
            }
            @if !chips.is_empty() {
                p.pb-chips {
                    span.dim { "From the paste: " }
                    @for chip in chips {
                        label.pb-chip {
                            input type="checkbox" name="label" value=(chip);
                            "+ " (chip)
                        }
                    }
                }
            }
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

fn row_item(row: &PreviewRow) -> Markup {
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
            span.stag.(tone).s-dot { (word) }
            @if !more.is_empty() { span.pb-more { (more) } }
            span.pb-t {
                @if let Some(title) = &row.title { (title) }
                @else { span.dim { "not visible with your token" } }
            }
            span.pb-m {
                (pr_ref(&row.key))
                @if let Some(author) = &row.author { " · " (author) }
                @if let Some(stack) = row.stack { " · in a stack, position " (stack.position) }
            }
        }
    }
}

fn sibling_item(sibling: &Sibling) -> Markup {
    html! {
        li.pb-row.pb-sibling {
            label.pb-pick {
                input type="checkbox" name="key" value=(sibling.key.to_string())
                    data-adds="1" data-queues="0" data-held="0" data-sibling="true";
                span.vh { "Add " (sibling.key) }
            }
            span.stag.t-quiet.s-ring { "Not pasted" }
            span.pb-more { "in a stack with #" (sibling.of.number) ", not pasted" }
            span.pb-m { (pr_ref(&sibling.key)) " · position " (sibling.position) }
        }
    }
}

/// What `POST /intake` asks for, read and checked.
struct Confirmed {
    keys: Vec<PrKey>,
    labels: Vec<LabelName>,
    source: Option<String>,
}

/// The values of the form's `name` fields, in order.
fn field<'a>(
    pairs: &'a [(String, String)],
    name: &'a str,
) -> impl Iterator<Item = &'a (String, String)> {
    pairs.iter().filter(move |(field, _)| field == name)
}

/// Reads `body`, a form with repeated `key` and `label` fields, into the
/// PRs and labels it names. Past either bound it's refused before any is
/// parsed.
fn read_confirm(body: &[u8]) -> Result<Confirmed, Error> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_bytes(body)
        .map_err(|err| Error::BadRequest(format!("the form didn't parse: {err}")))?;
    let named = |name| field(&pairs, name);
    if named("key").count() > MAX_INTAKE_PRS {
        return Err(Error::BadRequest(IntakeRefusal::TooManyPrs.to_string()));
    }
    let labels = named("label").filter(|(_, v)| !v.trim().is_empty());
    if labels.count() > MAX_INTAKE_LABELS {
        return Err(Error::BadRequest(IntakeRefusal::TooManyLabels.to_string()));
    }
    let mut keys: Vec<PrKey> = Vec::new();
    for (_, value) in named("key") {
        let key = PrKey::parse_ref(value)
            .map_err(|why| Error::BadRequest(format!("`{}` isn't a PR: {why}", shown(value))))?;
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let mut labels: Vec<LabelName> = Vec::new();
    for (_, value) in named("label").filter(|(_, v)| !v.trim().is_empty()) {
        let name = LabelName::parse(value)
            .map_err(|why: LabelNameError| Error::BadRequest(why.to_string()))?;
        if !labels.iter().any(|seen| seen.key() == name.key()) {
            labels.push(name);
        }
    }
    if keys.is_empty() {
        return Err(Error::BadRequest("tick at least one PR".into()));
    }
    if labels.is_empty() {
        return Err(Error::BadRequest("name at least one label".into()));
    }
    let source = named("source")
        .next()
        .and_then(|(_, value)| sanic_core::label::clean_source(value));
    Ok(Confirmed {
        keys,
        labels,
        source,
    })
}

/// A value from the form, cut short for an error line.
fn shown(value: &str) -> String {
    value.chars().take(80).collect()
}

/// `POST /intake`: adds the ticked PRs to the labels, then says what that
/// did. Every field is read again as untrusted: a forged one can only name
/// a PR that could have been pasted.
pub async fn intake(State(app): State<Shared>, body: Bytes) -> Result<Markup, Error> {
    let Confirmed {
        keys,
        labels,
        source,
    } = read_confirm(&body)?;
    let names: Vec<String> = labels.iter().map(ToString::to_string).collect();
    info!(
        prs = keys.len(),
        labels = names.len(),
        "adding a pasted batch"
    );
    let done = match app.control.intake(keys, labels, source).await? {
        Intake::Done(intaken) => intaken,
        Intake::RateLimited(wait) => {
            return Err(Error::Refused(format!(
                "GitHub rate limit; nothing was added; try again in {}",
                seconds(wait)
            )));
        }
        Intake::Refused(why) => return Err(Error::Refused(why.to_string())),
    };
    let lines = landing_notice(&done, &names);
    let card = page::card(&Card {
        kind: KIND,
        heading: html! { (lines[0]) },
        title: "The batch you pasted",
        meta: html! { (names.join(", ")) },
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
/// reviews, and each after is something more worth knowing. `names` are the
/// labels asked for, in the order `done.labels` has them.
#[must_use]
pub fn landing_notice(done: &Intaken, names: &[String]) -> Vec<String> {
    notice_lines(done, names, &plural(done.added, "PR", "PRs"))
}

/// [`landing_notice`], saying `what` was added in place of how many PRs.
pub(crate) fn notice_lines(done: &Intaken, names: &[String], what: &str) -> Vec<String> {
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
    let to = match names {
        [] => String::new(),
        [only] => only.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    };
    let held_note = if held.is_empty() {
        String::new()
    } else {
        format!(" ({})", held.join(", "))
    };
    let first = format!(
        "Added {what} to {to} and queued {}{held_note}.",
        plural(done.queued, "review", "reviews")
    );
    let mut lines = vec![first];
    if done.over_cap > 0 {
        lines.push(format!(
            "{} not polled: over the {MAX_LABEL_PINNED}-PR group cap",
            done.over_cap
        ));
    }
    let name_of = |id| {
        done.labels
            .iter()
            .position(|label| *label == id)
            .and_then(|i| names.get(i))
            .map_or_else(|| "a label".to_owned(), Clone::clone)
    };
    for id in &done.closed {
        lines.push(format!(
            "{} closed: every PR in it is merged, closed or yours",
            name_of(*id)
        ));
    }
    for (id, _) in &done.reopened {
        lines.push(format!("Reopened {}", name_of(*id)));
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
