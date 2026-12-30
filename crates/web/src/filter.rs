//! The index's filter: which rows the lists show, read from the URL's
//! query, and the toolbar that picks it. The server filters, so a filtered
//! index is a link and the lists' refresh keeps it.

use std::{collections::HashMap, fmt::Write};

use maud::{Markup, html};
use sanic_core::{authors::PreferredAuthors, pr::is_login};

use crate::cells::{author, ring};

/// A group of values the toolbar picks from, and its key in the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facet {
    Status,
    Author,
    Reviewer,
    Repo,
    State,
}

impl Facet {
    /// In the toolbar's order, which is also the URL's.
    pub const ALL: [Self; 5] = [
        Self::Status,
        Self::Author,
        Self::Reviewer,
        Self::Repo,
        Self::State,
    ];

    /// The facets that are dropdowns; status is the segments beside them.
    const DROPDOWNS: [Self; 4] = [Self::Author, Self::Reviewer, Self::Repo, Self::State];

    pub fn key(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Author => "author",
            Self::Reviewer => "reviewer",
            Self::Repo => "repo",
            Self::State => "state",
        }
    }

    fn of_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|facet| facet.key() == key)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Status => "Status",
            Self::Author => "Author",
            Self::Reviewer => "Reviewed by",
            Self::Repo => "Repo",
            Self::State => "State",
        }
    }

    /// How a chip starts the sentence about a pick of this facet.
    fn lead(self) -> &'static str {
        match self {
            Self::Status => "Status is",
            Self::Author => "Author is",
            Self::Reviewer => "Reviewed by",
            Self::Repo => "Repo is",
            Self::State => "State is",
        }
    }

    /// The values a facet always has, in order, with their words; `None`
    /// for people and repos, which come from the rows.
    fn fixed(self) -> Option<&'static [(&'static str, &'static str)]> {
        match self {
            Self::Status => Some(STATUSES),
            Self::State => Some(STATES),
            Self::Author | Self::Reviewer | Self::Repo => None,
        }
    }

    /// Whether a pick of `value` filters `list`: your PRs are all yours, so
    /// author doesn't, and a status filters only the list that has it.
    pub fn applies(self, value: &str, list: Side) -> bool {
        match self {
            Self::Author => list == Side::Owed,
            Self::Status => list.statuses().contains(&value),
            Self::Reviewer | Self::Repo | Self::State => true,
        }
    }
}

/// The status of the PRs that need you, in both lists.
pub const NEEDS_YOU: &str = "needs-you";

/// The statuses of both lists, as the Status facet names them. Needs you is
/// both lists' first; only the reviews you owe have Held and Skipped.
pub const STATUSES: &[(&str, &str)] = &[
    (NEEDS_YOU, "Needs you"),
    ("held", "Held"),
    ("in-flight", "In flight"),
    ("not-queued", "Not queued"),
    ("nothing-to-do", "Nothing to do now"),
    ("skipped", "Skipped"),
    ("ready", "Ready"),
    ("waiting", "Waiting on reviewers"),
    ("archived", "Archived"),
];

/// The [`STATUSES`] the reviews you owe have; an archived one is both
/// archived and nothing to do.
pub const OWED_STATUSES: &[&str] = &[
    NEEDS_YOU,
    "held",
    "in-flight",
    "not-queued",
    "nothing-to-do",
    "skipped",
    "archived",
];

/// The [`STATUSES`] your PRs have.
pub const MY_STATUSES: &[&str] = &[NEEDS_YOU, "ready", "waiting", "archived"];

/// What the State facet can say of a row.
pub const STATES: &[(&str, &str)] = &[
    ("approved", "approved"),
    ("changes-requested", "changes requested"),
    ("mergeable", "mergeable"),
    ("ci-failing", "ci failing"),
    ("optional-ci-failing", "optional ci failing"),
    ("conflicts", "conflicts"),
    ("draft-pr", "draft PR"),
    ("unseen", "unseen review"),
];

/// How many of a facet's values show before the rest fold away.
const SHOWN: usize = 5;

/// Which list a row is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Owed,
    Mine,
}

impl Side {
    const ALL: [Self; 2] = [Self::Owed, Self::Mine];

    /// The list's id, which is also its tab's.
    fn key(self) -> &'static str {
        match self {
            Self::Owed => "owed",
            Self::Mine => "mine",
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::Owed => "reviews you owe",
            Self::Mine => "your PRs",
        }
    }

    fn statuses(self) -> &'static [&'static str] {
        match self {
            Self::Owed => OWED_STATUSES,
            Self::Mine => MY_STATUSES,
        }
    }
}

/// What the filter sees of a row.
#[derive(Debug, Clone)]
pub struct RowValues<'a> {
    pub list: Side,
    /// Its [`STATUSES`] values: where it sits, and `archived` if it is.
    pub statuses: Vec<&'static str>,
    /// Someone else's PR's author; `None` for yours.
    pub author: Option<&'a str>,
    /// Whoever the status cell counts as having reviewed it.
    pub reviewers: Vec<&'a str>,
    /// `owner/name`.
    pub repo: String,
    /// [`STATES`] values.
    pub states: Vec<&'static str>,
    pub title: &'a str,
    /// `owner/name#N`.
    pub reference: String,
}

impl RowValues<'_> {
    fn values(&self, facet: Facet) -> Vec<&str> {
        match facet {
            Facet::Status => self.statuses.clone(),
            Facet::Author => self.author.into_iter().collect(),
            Facet::Reviewer => self.reviewers.clone(),
            Facet::Repo => vec![self.repo.as_str()],
            Facet::State => self.states.clone(),
        }
    }

    /// Logins and repos ignore case, as GitHub's do.
    fn has(&self, facet: Facet, value: &str) -> bool {
        self.values(facet).iter().any(|v| match facet {
            Facet::Author | Facet::Reviewer | Facet::Repo => is_login(v, value),
            Facet::Status | Facet::State => *v == value,
        })
    }
}

/// The values picked in each facet, and the words the title or ref must
/// have. Values in a facet are either-or; facets and words all apply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// In the order picked, once each.
    picked: Vec<(Facet, String)>,
    /// As typed.
    text: String,
}

impl Filter {
    pub fn is_active(&self) -> bool {
        !self.picked.is_empty() || !self.text.trim().is_empty()
    }

    /// The same text for every filter that asks the same, in whatever order
    /// or case its picks and words are, and `None` for one that isn't on.
    /// Only to compare: [`IndexQuery::href`] is the filter's URL.
    pub fn key(&self) -> Option<String> {
        let picks = self.picked.iter().map(|(facet, value)| {
            let value = match facet {
                Facet::Author | Facet::Reviewer | Facet::Repo => value.to_ascii_lowercase(),
                Facet::Status | Facet::State => value.clone(),
            };
            (facet.key(), value)
        });
        let words = self.text.split_whitespace();
        let mut pairs: Vec<(&str, String)> = picks
            .chain(words.map(|word| ("q", word.to_lowercase())))
            .collect();
        pairs.sort_unstable();
        pairs.dedup();
        if pairs.is_empty() {
            return None;
        }
        serde_urlencoded::to_string(&pairs).ok()
    }

    pub fn picked(&self, facet: Facet) -> impl Iterator<Item = &str> {
        self.picked
            .iter()
            .filter(move |(f, _)| *f == facet)
            .map(|(_, value)| value.as_str())
    }

    fn is_picked(&self, facet: Facet, value: &str) -> bool {
        self.picked(facet).any(|v| same(facet, v, value))
    }

    pub fn matches(&self, row: &RowValues) -> bool {
        self.matches_but(row, None)
    }

    /// [`Filter::matches`], leaving out what's picked in `skip`.
    fn matches_but(&self, row: &RowValues, skip: Option<Facet>) -> bool {
        for facet in Facet::ALL.into_iter().filter(|f| Some(*f) != skip) {
            let mut want = self
                .picked(facet)
                .filter(|v| facet.applies(v, row.list))
                .peekable();
            if want.peek().is_some() && !want.any(|v| row.has(facet, v)) {
                return false;
            }
        }
        let hay = format!("{} {}", row.title, row.reference).to_lowercase();
        self.text
            .split_whitespace()
            .all(|word| hay.contains(&word.to_lowercase()))
    }
}

fn same(facet: Facet, a: &str, b: &str) -> bool {
    match facet {
        Facet::Author | Facet::Reviewer | Facet::Repo => is_login(a, b),
        Facet::Status | Facet::State => a == b,
    }
}

/// The index's URL query: whether archived PRs show, and the filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexQuery {
    pub archived: bool,
    pub filter: Filter,
}

impl IndexQuery {
    /// From a URL's query: `archived=true`, each facet's key once per value
    /// (`author=alice&author=bob`), and `q` for the words. Anything else is
    /// left out.
    pub fn parse(query: Option<&str>) -> Result<Self, String> {
        let pairs: Vec<(String, String)> = serde_urlencoded::from_str(query.unwrap_or(""))
            .map_err(|err| format!("the index's query doesn't parse: {err}"))?;
        let mut out = Self::default();
        let mut words = Vec::new();
        for (key, value) in pairs {
            let value = value.trim();
            match key.as_str() {
                "archived" => match value {
                    "true" => out.archived = true,
                    "false" | "" => out.archived = false,
                    _ => return Err(format!("`archived={value}` isn't true or false")),
                },
                "q" if !value.is_empty() => words.push(value.to_owned()),
                _ if value.is_empty() => {}
                key => {
                    if let Some(facet) = Facet::of_key(key)
                        && !out.filter.is_picked(facet, value)
                    {
                        out.filter.picked.push((facet, value.to_owned()));
                    }
                }
            }
        }
        out.filter.text = words.join(" ");
        // Facets in the toolbar's order, as `href` writes them; a facet's
        // values stay in the order picked, which the URL keeps.
        out.filter
            .picked
            .sort_by_key(|(facet, _)| Facet::ALL.iter().position(|f| f == facet));
        Ok(out)
    }

    /// From an index URL a form sent back, as [`IndexQuery::href`] wrote
    /// it; the unfiltered index for anything else, so the redirect it
    /// makes stays on the index.
    pub fn from_href(href: Option<&str>) -> Self {
        let Some(query) = href.and_then(|h| h.strip_prefix('/')) else {
            return Self::default();
        };
        if query.is_empty() {
            return Self::default();
        }
        query
            .strip_prefix('?')
            .and_then(|q| Self::parse(Some(q)).ok())
            .unwrap_or_default()
    }

    /// The index's URL for this query: `/` when there's nothing to say.
    pub fn href(&self) -> String {
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        if self.archived {
            pairs.push(("archived", "true"));
        }
        for facet in Facet::ALL {
            pairs.extend(self.filter.picked(facet).map(|v| (facet.key(), v)));
        }
        let text = self.filter.text.trim();
        if !text.is_empty() {
            pairs.push(("q", text));
        }
        match serde_urlencoded::to_string(&pairs) {
            Ok(query) if !query.is_empty() => format!("/?{query}"),
            _ => "/".into(),
        }
    }

    pub fn with_archived(&self, archived: bool) -> Self {
        Self {
            archived,
            filter: self.filter.clone(),
        }
    }

    /// This query with `facet`'s picks replaced by `values`, once each.
    pub fn with_facet(&self, facet: Facet, values: &[&str]) -> Self {
        let mut filter = self.filter.clone();
        filter.picked.retain(|(f, _)| *f != facet);
        for value in values {
            if !filter.is_picked(facet, value) {
                filter.picked.push((facet, (*value).to_owned()));
            }
        }
        filter
            .picked
            .sort_by_key(|(facet, _)| Facet::ALL.iter().position(|f| f == facet));
        Self {
            archived: self.archived,
            filter,
        }
    }

    /// Whether what needs you is the one status picked.
    pub fn only_needs_you(&self) -> bool {
        self.filter.picked(Facet::Status).eq([NEEDS_YOU])
    }

    /// This query with what needs you as its one status, or with none once
    /// it is.
    pub fn toggling_needs_you(&self) -> Self {
        let on = self.only_needs_you();
        self.with_facet(Facet::Status, if on { &[] } else { &[NEEDS_YOU] })
    }

    /// This query without the words.
    pub fn without_text(&self) -> Self {
        let mut filter = self.filter.clone();
        filter.text.clear();
        Self {
            archived: self.archived,
            filter,
        }
    }

    pub fn unfiltered(&self) -> Self {
        Self {
            archived: self.archived,
            filter: Filter::default(),
        }
    }
}

/// `2 of 8` when the filter hides some of `total`, else `total`.
pub fn count(shown: usize, total: usize) -> String {
    if shown == total {
        total.to_string()
    } else {
        format!("{shown} of {total}")
    }
}

/// What of the filter `list` ignores, for under its heading: the picks
/// that don't apply to it.
pub fn not_applied(filter: &Filter, list: Side, me: &str) -> Option<String> {
    let picks: Vec<String> = Facet::ALL
        .into_iter()
        .flat_map(|facet| {
            filter
                .picked(facet)
                .filter(move |v| !facet.applies(v, list))
                .map(move |v| words(facet, v, me))
        })
        .collect();
    (!picks.is_empty()).then(|| format!("not applied here: {}", picks.join(", ")))
}

/// One value of a facet in the toolbar.
struct Choice {
    value: String,
    words: String,
    /// Rows it would leave, under the other facets and the words.
    rows: usize,
    sides: [OnSide; 2],
    picked: bool,
    /// A preferred author, who shows in gold before the rest.
    preferred: bool,
}

/// A value as one list's tab shows it.
#[derive(Debug, Clone, Copy)]
struct OnSide {
    side: Side,
    /// Listed on the tab: the list has the value.
    on: bool,
    /// A pick of it filters the list.
    applies: bool,
    /// The list's rows it would leave.
    rows: usize,
}

impl Choice {
    fn side(&self, side: Side) -> Option<&OnSide> {
        self.sides.iter().find(|s| s.side == side)
    }

    fn on(&self, side: Side) -> bool {
        self.side(side).is_some_and(|s| s.on)
    }

    /// The lists it's a value of, as `data-on` spells them.
    fn on_keys(&self) -> String {
        sides_where(|side| self.on(side))
    }
}

/// `owed mine`, or as many of them as `f` keeps, for a `data-on`.
fn sides_where(f: impl Fn(Side) -> bool) -> String {
    let keys: Vec<&str> = Side::ALL
        .into_iter()
        .filter(|s| f(*s))
        .map(Side::key)
        .collect();
    keys.join(" ")
}

/// The toolbar over the lists: a form whose query is the index's, sent as
/// you tick a value or type, and under it the chips that say what's picked.
/// The lists' refresh replaces [`REFRESHED`], never the text box, so typing
/// isn't lost. `window` is the recency window's chip, which has forms of its
/// own and so sits beside the form, not in it.
pub fn toolbar(
    query: &IndexQuery,
    rows: &[RowValues],
    me: &str,
    preferred: &PreferredAuthors,
    window: &Markup,
) -> Markup {
    html! {
        div.ftoolbar {
            form #filter .ftool method="get" action="/" role="search" aria-label="Filter the lists"
                hx-get="/" hx-trigger="change, submit" hx-target="#panes" hx-select="#panes"
                hx-select-oob=(REFRESHED) hx-swap="outerHTML" hx-sync="#panes:replace" {
                div.fbar {
                    (segments(query, rows, me))
                    label.fsearch {
                        svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"
                            fill="none" stroke="currentColor" stroke-width="1.5" {
                            circle cx="7" cy="7" r="4.5" {}
                            path d="M10.5 10.5 14 14" {}
                        }
                        input #fq type="search" name="q" value=(query.filter.text)
                            placeholder="Filter by title or #number" autocomplete="off"
                            aria-label="words in the title or owner/name#N"
                            hx-get="/" hx-trigger="input changed delay:250ms, search"
                            hx-include="#filter";
                    }
                    (facets(query, rows, me, preferred))
                    @if query.archived { input type="hidden" name="archived" value="true"; }
                    // Without the script's htmx, a plain GET.
                    button.btn.fapply type="submit" { "Filter" }
                }
            }
            (chips(query, me, window))
        }
    }
}

/// What the lists' refresh replaces besides them: the top bar's counts, the
/// lists' tabs, and the toolbar's segments, dropdowns and chips. The groups
/// are rows of the lists, so they come with them.
pub const REFRESHED: &str = "#counts,#tabs,#fstatus,#facets,#fchips";

/// The status segments: All, then one per status, each with how many rows
/// it would leave, under the other facets and the words.
fn segments(query: &IndexQuery, rows: &[RowValues], me: &str) -> Markup {
    let filter = &query.filter;
    let choices = choices(filter, Facet::Status, rows, me);
    let none = filter.picked(Facet::Status).next().is_none();
    let leaves = |side: Option<Side>| {
        rows.iter()
            .filter(|r| side.is_none_or(|s| r.list == s))
            .filter(|r| filter.matches_but(r, Some(Facet::Status)))
            .count()
    };
    html! {
        div #fstatus .fseg role="group" aria-label="Status" {
            a.fseg-all.fclear.on[none] data-facet="status" aria-current=[none.then_some("true")]
                href=(query.with_facet(Facet::Status, &[]).href()) {
                "All"
                span.fn data-side="all" { (leaves(None)) }
                @for side in Side::ALL {
                    span.fn data-side=(side.key()) { (leaves(Some(side))) }
                }
            }
            @for choice in &choices { (segment(choice)) }
        }
    }
}

/// One status as a segment: a ticked, hidden box in a label that shows it.
fn segment(choice: &Choice) -> Markup {
    let id = format!("f-status-{}", hex(&choice.value));
    let applies = |s: Side| choice.side(s).is_some_and(|s| s.applies);
    let zero = sides_where(|s| choice.side(s).is_some_and(|s| s.applies && s.rows == 0));
    html! {
        label.fsegv.on[choice.picked].zero[choice.rows == 0] for=(id)
            data-on=(choice.on_keys()) data-applies=(sides_where(applies)) data-zero=(zero) {
            input id=(id) type="checkbox" name="status" value=(choice.value)
                checked[choice.picked];
            span.fv {
                @if choice.value == NEEDS_YOU { (ring(false, None)) " " }
                (choice.words)
            }
            span.fn data-side="all" { (choice.rows) }
            @for s in &choice.sides {
                span.fn data-side=(s.side.key()) { @if s.applies { (s.rows) } }
            }
        }
    }
}

/// The dropdowns, each facet's values with how many rows they would leave.
/// Everything in them that takes focus has an id, so htmx puts focus back on
/// it when they're replaced.
///
/// Each value says which lists have it (`data-on`) and which a pick of it
/// filters (`data-applies`), and carries its count for each list and for
/// both (`data-side`); the stylesheet shows the open tab's, or both's
/// without the script.
pub fn facets(
    query: &IndexQuery,
    rows: &[RowValues],
    me: &str,
    preferred: &PreferredAuthors,
) -> Markup {
    let filter = &query.filter;
    html! {
        div #facets .fdds {
            @for facet in Facet::DROPDOWNS {
                @let choices = match facet {
                    Facet::Author => prefer(choices(filter, facet, rows, me), preferred),
                    _ => choices(filter, facet, rows, me),
                };
                @if !choices.is_empty() { (dropdown(query, facet, &choices)) }
            }
        }
    }
}

/// A facet as a dropdown: a button with the number of picks, and the values
/// in a panel under it. A `details`, so it opens without the script.
fn dropdown(query: &IndexQuery, facet: Facet, choices: &[Choice]) -> Markup {
    let picks = choices.iter().filter(|c| c.picked).count();
    let (shown, more) = fold(choices);
    let key = facet.key();
    html! {
        details.fdd id={ "fdd-" (key) }
            data-on=(sides_where(|s| choices.iter().any(|c| c.on(s)))) {
            summary id={ "fdd-" (key) "-open" }
                aria-label=[(picks > 0).then(|| format!("{}, {picks} picked", facet.label()))] {
                (facet.label())
                @if picks > 0 { span.fbadge { (picks) } }
            }
            div.fdd-panel role="group" aria-label=(facet.label()) {
                div.fdd-head {
                    span.dim { @if facet == Facet::Author { "reviews you owe" } }
                    (toggle(query, facet, choices))
                }
                @for choice in shown { (option(facet, choice)) }
                @if !more.is_empty() {
                    details.fmore id={ "facet-more-" (key) }
                        data-on=(sides_where(|s| more.iter().any(|c| c.on(s)))) {
                        summary id={ "facet-more-" (key) "-open" } {
                            span data-side="all" { (more.len()) }
                            @for side in Side::ALL {
                                span data-side=(side.key()) {
                                    (more.iter().filter(|c| c.on(side)).count())
                                }
                            }
                            " more"
                        }
                        @for choice in more { (option(facet, choice)) }
                    }
                }
            }
        }
    }
}

/// The recency window's chip, then what's picked, each facet as a sentence
/// with a × that drops just it, and a link that clears the lot. Outside the
/// filter's form: the window chip's forms mustn't nest in it.
fn chips(query: &IndexQuery, me: &str, window: &Markup) -> Markup {
    let filter = &query.filter;
    let text = filter.text.trim();
    html! {
        div #fchips .fchips {
            (window)
            @for facet in Facet::ALL {
                @let values: Vec<&str> = filter.picked(facet).collect();
                @if !values.is_empty() {
                    @let picks: Vec<String> = values.iter().map(|v| words(facet, v, me)).collect();
                    @let applies = sides_where(|s| values.iter().any(|v| facet.applies(v, s)));
                    (chip(
                        &format!("{} {}", facet.lead(), join_or(&picks)),
                        facet.key(),
                        &format!("Remove {} filter", facet.label().to_lowercase()),
                        &query.with_facet(facet, &[]).href(),
                        &applies,
                    ))
                }
            }
            @if !text.is_empty() {
                (chip(
                    &format!("Title or number has “{text}”"),
                    "q",
                    "Remove words filter",
                    &query.without_text().href(),
                    &sides_where(|_| true),
                ))
            }
            @if filter.is_active() {
                a #fclear-all .fclear href=(query.unfiltered().href()) { "Clear filters" }
            }
        }
    }
}

/// One chip: a sentence and the × that removes it. `applies` says which
/// lists its pick filters, for the stylesheet to dim it on the other tab.
fn chip(sentence: &str, facet: &str, label: &str, remove: &str, applies: &str) -> Markup {
    html! {
        span.fchip data-applies=(applies) {
            (sentence)
            a.fclear data-facet=(facet) href=(remove) aria-label=(label) {
                svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"
                    fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" {
                    path d="M2 2 8 8M8 2 2 8" {}
                }
            }
        }
    }
}

/// `A`, `A or B`, `A, B or C`.
fn join_or(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

/// A facet's link that ticks all its values, both lists' alike, or unticks
/// them once all are.
fn toggle(query: &IndexQuery, facet: Facet, choices: &[Choice]) -> Markup {
    let all = choices.iter().all(|c| c.picked);
    let values: Vec<&str> = if all {
        Vec::new()
    } else {
        choices.iter().map(|c| c.value.as_str()).collect()
    };
    html! {
        a.fall id={ "facet-all-" (facet.key()) } href=(query.with_facet(facet, &values).href())
            data-tick=(!all) {
            @if all { "none" } @else { "all" }
        }
    }
}

/// The authors in `choices` with the `preferred` ones first, each part in the
/// order they were in.
fn prefer(mut choices: Vec<Choice>, preferred: &PreferredAuthors) -> Vec<Choice> {
    for choice in &mut choices {
        choice.preferred = preferred.contains(&choice.value);
    }
    choices.sort_by_key(|c| !c.preferred);
    choices
}

/// The values to show, every preferred one, the commonest of the others and
/// every picked one, and the rest, to fold away.
fn fold(choices: &[Choice]) -> (Vec<&Choice>, Vec<&Choice>) {
    let (preferred, others): (Vec<_>, Vec<_>) = choices.iter().partition(|c| c.preferred);
    let (top, rest) = others.split_at(others.len().min(SHOWN));
    let rest = rest.iter().copied();
    let shown = preferred
        .into_iter()
        .chain(top.iter().copied())
        .chain(rest.clone().filter(|c| c.picked))
        .collect();
    (shown, rest.filter(|c| !c.picked).collect())
}

fn option(facet: Facet, choice: &Choice) -> Markup {
    let id = format!("f-{}-{}", facet.key(), hex(&choice.value));
    let applies = |s: Side| choice.side(s).is_some_and(|s| s.applies);
    let zero = sides_where(|s| choice.side(s).is_some_and(|s| s.applies && s.rows == 0));
    // Shown on a tab whose list it doesn't filter, which only a pick is.
    let tag: Vec<&str> = Side::ALL
        .into_iter()
        .filter(|s| applies(*s))
        .map(Side::words)
        .collect();
    html! {
        label.fopt.zero[choice.rows == 0].picked[choice.picked] for=(id)
            data-on=(choice.on_keys()) data-applies=(sides_where(applies)) data-zero=(zero) {
            input id=(id) type="checkbox" name=(facet.key()) value=(choice.value)
                checked[choice.picked];
            span.fv {
                @if facet == Facet::State && choice.value == "unseen" { span.newdot {} " " }
                (author(&choice.words, choice.preferred))
                @if tag.len() == 1 { " " span.ftag { "· " (tag.join("")) } }
            }
            span.fn data-side="all" { (choice.rows) }
            @for s in &choice.sides {
                span.fn data-side=(s.side.key()) { @if s.applies { (s.rows) } }
            }
        }
    }
}

/// How the toolbar words one of a facet's values.
fn words(facet: Facet, value: &str, me: &str) -> String {
    match facet.fixed() {
        Some(fixed) => fixed
            .iter()
            .find(|(v, _)| *v == value)
            .map_or_else(|| value.to_owned(), |(_, w)| (*w).to_owned()),
        None if facet == Facet::Repo => value.to_owned(),
        None if is_login(value, me) => "you".into(),
        None => format!("@{value}"),
    }
}

/// An id-safe spelling of `value` that's the same on every render, so
/// focus stays on a box the refresh replaced.
fn hex(value: &str) -> String {
    value.bytes().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// A facet's values: the fixed ones in order, else the commonest first,
/// among the rows, and whatever is picked.
fn choices(filter: &Filter, facet: Facet, rows: &[RowValues], me: &str) -> Vec<Choice> {
    // How often each value comes up, by its lowercase spelling for logins
    // and repos, keeping the first spelling seen.
    let mut seen: Vec<(String, usize)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut note = |value: &str, n: usize| {
        let fold = match facet {
            Facet::Author | Facet::Reviewer | Facet::Repo => value.to_ascii_lowercase(),
            Facet::Status | Facet::State => value.to_owned(),
        };
        if let Some(i) = at.get(&fold) {
            seen[*i].1 += n;
        } else {
            at.insert(fold, seen.len());
            seen.push((value.to_owned(), n));
        }
    };
    for row in rows {
        for value in row.values(facet) {
            note(value, 1);
        }
    }
    for value in filter.picked(facet) {
        note(value, 0);
    }
    match facet.fixed() {
        Some(fixed) => seen.sort_by_key(|(value, _)| {
            fixed
                .iter()
                .position(|(v, _)| v == value)
                .unwrap_or(fixed.len())
        }),
        None => seen.sort_by(|(a, m), (b, n)| n.cmp(m).then_with(|| a.cmp(b))),
    }
    seen.into_iter()
        .map(|(value, _)| {
            let leaves =
                |r: &&RowValues| r.has(facet, &value) && filter.matches_but(r, Some(facet));
            let side = |side: Side| {
                let of_side = || rows.iter().filter(|r| r.list == side);
                // People and repos are a list's when one of its rows has them.
                let applies = facet.applies(&value, side);
                OnSide {
                    side,
                    on: applies
                        && (facet.fixed().is_some() || of_side().any(|r| r.has(facet, &value))),
                    applies,
                    rows: of_side().filter(leaves).count(),
                }
            };
            let words = words(facet, &value, me);
            Choice {
                picked: filter.is_picked(facet, &value),
                rows: rows.iter().filter(leaves).count(),
                sides: Side::ALL.map(side),
                value,
                words,
                preferred: false,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use sanic_core::authors::AuthorList;

    use super::*;

    fn row<'a>(list: Side, author: Option<&'a str>, reviewers: Vec<&'a str>) -> RowValues<'a> {
        RowValues {
            list,
            statuses: vec!["needs-you"],
            author,
            reviewers,
            repo: "org/repo".into(),
            states: vec!["approved"],
            title: "Add the retry budget",
            reference: "org/repo#7".into(),
        }
    }

    fn query(q: &str) -> IndexQuery {
        IndexQuery::parse(Some(q)).unwrap()
    }

    #[test]
    fn the_query_round_trips_in_the_toolbars_order() {
        let q = query("q=retry&author=bob&archived=true&author=Alice&status=ready&author=alice");
        assert_eq!(
            q.href(),
            "/?archived=true&status=ready&author=bob&author=Alice&q=retry"
        );
        assert_eq!(IndexQuery::from_href(Some(&q.href())), q);
        assert_eq!(query("author=&q=+&archived=false").href(), "/");
        assert!(IndexQuery::parse(Some("archived=yes")).is_err());
    }

    #[test]
    fn a_filters_key_is_the_same_however_its_spelled() {
        let key = |q: &str| query(q).filter.key();
        let one = key("author=bob&author=Alice&status=held&q=Retry+budget");
        assert_eq!(
            one.as_deref(),
            Some("author=alice&author=bob&q=budget&q=retry&status=held")
        );
        for same in [
            "q=budget++retry&status=held&author=alice&author=bob",
            "archived=true&author=BOB&author=alice&status=held&q=retry&q=budget+retry",
        ] {
            assert_eq!(key(same), one, "{same}");
        }
        for other in [
            "author=bob&status=held&q=retry+budget",
            "reviewer=bob&reviewer=alice&status=held&q=retry+budget",
            "author=bob&author=alice&status=held&q=retrybudget",
            "author=bob&author=alice&status=held",
        ] {
            assert_ne!(key(other), one, "{other}");
        }
        assert_eq!(key("archived=true&q=+&author="), None);
    }

    #[test]
    fn a_facets_toggle_ticks_every_value_then_none() {
        let rows: Vec<_> = ["alice", "bob", "carol", "dave", "erin", "frank"]
            .into_iter()
            .map(|a| row(Side::Owed, Some(a), vec![]))
            .collect();
        let toggle_of = |q: &IndexQuery| {
            let choices = choices(&q.filter, Facet::Author, &rows, "me");
            toggle(q, Facet::Author, &choices).into_string()
        };
        // The sixth author is folded away, and still ticked.
        let some = query("author=BOB&reviewer=x&q=retry");
        assert!(toggle_of(&some).contains(
            "href=\"/?author=alice&amp;author=bob&amp;author=carol&amp;author=dave\
             &amp;author=erin&amp;author=frank&amp;reviewer=x&amp;q=retry\" data-tick=\"true\">all<"
        ));
        let all = query(
            "author=alice&author=bob&author=carol&author=dave&author=erin&author=frank&q=retry",
        );
        assert!(toggle_of(&all).contains("href=\"/?q=retry\" data-tick=\"false\">none<"));
    }

    #[test]
    fn preferred_authors_lead_and_never_fold() {
        let many: Vec<String> = (0..2 * SHOWN).map(|n| format!("tails-{n}")).collect();
        let others: Vec<String> = (0..2 * SHOWN).map(|n| format!("eggman-{n}")).collect();
        // The others have more PRs each, so they'd come first.
        let rows: Vec<_> = many
            .iter()
            .chain(&others)
            .chain(&others)
            .map(|a| row(Side::Owed, Some(a), vec![]))
            .collect();
        let entries = many.iter().map(|a| a.to_uppercase());
        let preferred = PreferredAuthors {
            list: AuthorList::new(entries.chain(["absent".into()]).collect()).unwrap(),
            ..PreferredAuthors::default()
        };
        let f = query("author=eggman-9").filter;
        let all = prefer(choices(&f, Facet::Author, &rows, "me"), &preferred);
        let names = |choices: &[&Choice]| -> Vec<String> {
            choices.iter().map(|c| c.value.clone()).collect()
        };
        let (shown, more) = fold(&all);
        // Every preferred one with PRs, then the others' own allowance and
        // the picked one.
        let want = [&many[..], &others[..SHOWN], &others[9..]].concat();
        assert_eq!(names(&shown), want);
        assert_eq!(names(&more), others[SHOWN..9]);

        // Nobody preferred: the order and the fold are as for any facet.
        let all = prefer(
            choices(&f, Facet::Author, &rows, "me"),
            &PreferredAuthors::default(),
        );
        let (shown, _) = fold(&all);
        assert_eq!(names(&shown), [&others[..SHOWN], &others[9..]].concat());
    }

    #[test]
    fn only_the_author_facet_marks_preferred_authors() {
        let rows = [
            row(Side::Owed, Some("alice"), vec!["alice"]),
            row(Side::Owed, Some("bob"), vec!["bob"]),
        ];
        let preferred = PreferredAuthors {
            list: AuthorList::new(vec!["Bob".into()]).unwrap(),
            ..PreferredAuthors::default()
        };
        let html = facets(&query(""), &rows, "me", &preferred).into_string();
        assert_eq!(html.matches("Preferred author").count(), 1, "{html}");
        let (before, after) = html
            .split_once(&author("@bob", true).into_string())
            .unwrap();
        assert!(!before.contains("@alice"), "{html}");
        assert!(after.contains("@alice"), "{html}");
        // And its name is still the box's.
        assert!(before.ends_with(r#"<span class="fv">"#), "{before}");
    }

    fn with_statuses<'a>(mut row: RowValues<'a>, statuses: &[&'static str]) -> RowValues<'a> {
        row.statuses = statuses.to_vec();
        row
    }

    #[test]
    fn a_status_filters_only_the_list_that_has_it() {
        let owed_quiet = with_statuses(row(Side::Owed, Some("a"), vec![]), &["nothing-to-do"]);
        let owed_need = row(Side::Owed, Some("a"), vec![]);
        let mine_ready = with_statuses(row(Side::Mine, None, vec![]), &["ready"]);
        let mine_need = row(Side::Mine, None, vec![]);
        let ready = query("status=ready").filter;
        assert!(ready.matches(&owed_quiet) && ready.matches(&owed_need));
        assert!(ready.matches(&mine_ready) && !ready.matches(&mine_need));
        let mixed = query("status=needs-you&status=ready").filter;
        assert!(!mixed.matches(&owed_quiet) && mixed.matches(&owed_need));
        assert!(mixed.matches(&mine_ready) && mixed.matches(&mine_need));
        // An archived review you owe is archived as well as quiet.
        let archived = with_statuses(owed_quiet.clone(), &["nothing-to-do", "archived"]);
        let f = query("status=archived").filter;
        assert!(f.matches(&archived) && !f.matches(&owed_quiet));
        assert_eq!(
            not_applied(&ready, Side::Owed, "me").as_deref(),
            Some("not applied here: Ready")
        );
        assert_eq!(not_applied(&ready, Side::Mine, "me"), None);
    }

    #[test]
    fn a_value_counts_and_shows_per_list() {
        let rows = [
            row(Side::Owed, Some("alice"), vec!["carol"]),
            with_statuses(row(Side::Mine, None, vec!["dave"]), &["ready"]),
            row(Side::Mine, None, vec!["carol"]),
        ];
        let f = query("author=alice&status=ready").filter;
        let reviewers = choices(&f, Facet::Reviewer, &rows, "me");
        let got: Vec<_> = reviewers
            .iter()
            .map(|c| (c.value.as_str(), c.on_keys(), c.sides.map(|s| s.rows)))
            .collect();
        // Ready leaves your PRs by dave, not carol's; alice leaves the review.
        assert_eq!(
            got,
            [
                ("carol", "owed mine".into(), [1, 0]),
                ("dave", "mine".into(), [0, 1])
            ]
        );
        let statuses = choices(&f, Facet::Status, &rows, "me");
        let ready = statuses.iter().find(|c| c.value == "ready").unwrap();
        assert_eq!(ready.on_keys(), "mine");
        assert!(
            option(Facet::Status, ready)
                .into_string()
                .contains("· your PRs")
        );
        let authors = choices(&f, Facet::Author, &rows, "me");
        assert_eq!(authors[0].on_keys(), "owed");
    }

    #[test]
    fn a_pick_a_list_lacks_but_applies_to_is_zero_there_not_elsewhere() {
        let rows = [
            row(Side::Owed, Some("a"), vec!["alice"]),
            row(Side::Mine, None, vec![]),
        ];
        let f = query("reviewer=alice").filter;
        let alice = &choices(&f, Facet::Reviewer, &rows, "me")[0];
        // Not listed on your PRs' tab, but picked it empties them: no tag.
        assert_eq!(alice.on_keys(), "owed");
        let html = option(Facet::Reviewer, alice).into_string();
        assert!(
            html.contains(r#"data-on="owed" data-applies="owed mine" data-zero="mine""#),
            "{html}"
        );
        assert!(!html.contains("ftag"));
        assert_eq!(not_applied(&f, Side::Mine, "me"), None);
    }

    #[test]
    fn a_status_that_isnt_one_filters_neither_list() {
        let f = query("status=bogus").filter;
        assert!(f.matches(&row(Side::Owed, Some("a"), vec![])));
        assert!(f.matches(&row(Side::Mine, None, vec![])));
        assert_eq!(
            not_applied(&f, Side::Mine, "me").as_deref(),
            Some("not applied here: bogus")
        );
    }

    #[test]
    fn ticking_every_reviewer_leaves_out_prs_with_none() {
        let reviewed = row(Side::Owed, Some("alice"), vec!["carol"]);
        let unreviewed = row(Side::Owed, Some("bob"), vec![]);
        let q = query("").with_facet(Facet::Reviewer, &["carol", "CAROL"]);
        assert_eq!(q.href(), "/?reviewer=carol");
        assert!(q.filter.matches(&reviewed) && !q.filter.matches(&unreviewed));
    }

    #[test]
    fn a_sent_back_href_stays_on_the_index() {
        for href in [
            "https://elsewhere.example/?author=x",
            "//elsewhere.example/",
            "?author=x",
        ] {
            assert_eq!(IndexQuery::from_href(Some(href)).href(), "/", "{href}");
        }
        assert_eq!(
            IndexQuery::from_href(Some("/?author=x&nope=1")).href(),
            "/?author=x"
        );
    }

    #[test]
    fn values_are_either_or_and_facets_all_apply() {
        let alice = row(Side::Owed, Some("alice"), vec!["carol"]);
        let bob = row(Side::Owed, Some("bob"), vec![]);
        let f = query("author=ALICE&author=bob").filter;
        assert!(f.matches(&alice) && f.matches(&bob));
        let f = query("author=alice&reviewer=dave").filter;
        assert!(!f.matches(&alice));
        let f = query("reviewer=carol&q=RETRY+%237").filter;
        assert!(f.matches(&alice) && !f.matches(&bob));
        assert!(!query("q=nope").filter.matches(&alice));
    }

    #[test]
    fn author_leaves_your_prs_alone() {
        let yours = row(Side::Mine, None, vec!["carol"]);
        assert!(query("author=alice").filter.matches(&yours));
        assert!(!query("author=alice&reviewer=dave").filter.matches(&yours));
    }

    #[test]
    fn a_facets_counts_leave_out_its_own_picks() {
        let rows = [
            row(Side::Owed, Some("alice"), vec![]),
            row(Side::Owed, Some("bob"), vec!["alice"]),
            row(Side::Mine, None, vec!["alice"]),
        ];
        let f = query("author=alice").filter;
        let authors = choices(&f, Facet::Author, &rows, "me");
        let got: Vec<_> = authors
            .iter()
            .map(|c| (c.words.as_str(), c.rows, c.picked))
            .collect();
        assert_eq!(got, [("@alice", 1, true), ("@bob", 1, false)]);
        // Only alice's PR is left among those you owe, and none of yours
        // is filtered by author.
        let reviewers = choices(&f, Facet::Reviewer, &rows, "me");
        assert_eq!(reviewers[0].rows, 1);
        let picked_gone = choices(&query("repo=org/gone").filter, Facet::Repo, &rows, "me");
        let got: Vec<_> = picked_gone
            .iter()
            .map(|c| (c.value.as_str(), c.rows))
            .collect();
        assert_eq!(got, [("org/repo", 3), ("org/gone", 0)]);
    }

    #[test]
    fn a_chip_says_its_picks_as_a_sentence_and_its_x_drops_only_them() {
        let q = query(
            "archived=true&status=needs-you&status=held&status=in-flight&author=alice&author=Bob&reviewer=me&repo=org/a&q=retry",
        );
        let html = chips(&q, "me", &html! {}).into_string();
        for sentence in [
            "Status is Needs you, Held or In flight",
            "Author is @alice or @Bob",
            "Reviewed by you",
            "Repo is org/a",
            "Title or number has “retry”",
        ] {
            assert!(html.contains(sentence), "{sentence}: {html}");
        }
        // Each × leaves everything else, `archived` too.
        let drops = [
            (
                "status",
                "/?archived=true&amp;author=alice&amp;author=Bob&amp;reviewer=me&amp;repo=org%2Fa&amp;q=retry",
            ),
            (
                "author",
                "/?archived=true&amp;status=needs-you&amp;status=held&amp;status=in-flight&amp;reviewer=me&amp;repo=org%2Fa&amp;q=retry",
            ),
            (
                "q",
                "/?archived=true&amp;status=needs-you&amp;status=held&amp;status=in-flight&amp;author=alice&amp;author=Bob&amp;reviewer=me&amp;repo=org%2Fa",
            ),
        ];
        for (facet, href) in drops {
            let at = html
                .find(&format!(r#"data-facet="{facet}" href=""#))
                .unwrap();
            let got = &html[at..];
            let got = &got[got.find("href=\"").unwrap() + 6..];
            assert_eq!(&got[..got.find('"').unwrap()], href, "{facet}");
        }
        assert!(html.contains(r#"id="fclear-all" href="/?archived=true">Clear filters"#));
        // Nothing picked: no chips, and nothing to clear.
        let none = chips(&query("archived=true&q=+"), "me", &html! {}).into_string();
        assert!(
            !none.contains(r#"class="fchip""#) && !none.contains("Clear filters"),
            "{none}"
        );
        // A status that isn't one is shown as given.
        assert!(
            chips(&query("status=bogus"), "me", &html! {})
                .into_string()
                .contains("Status is bogus")
        );
    }

    #[test]
    fn a_chips_values_join_with_commas_and_or() {
        assert_eq!(join_or(&["a".into()]), "a");
        assert_eq!(join_or(&["a".into(), "b".into()]), "a or b");
        assert_eq!(join_or(&["a".into(), "b".into(), "c".into()]), "a, b or c");
    }

    #[test]
    fn the_all_segment_drops_only_status_picks_and_is_on_with_none() {
        let rows = [row(Side::Owed, Some("alice"), vec![])];
        let some = segments(
            &query("archived=true&status=ready&author=alice"),
            &rows,
            "me",
        )
        .into_string();
        assert!(
            some.contains(r#"<a class="fseg-all fclear" data-facet="status" href="/?archived=true&amp;author=alice">"#),
            "{some}"
        );
        let none = segments(&query("author=alice"), &rows, "me").into_string();
        assert!(
            none.contains(r#"<a class="fseg-all fclear on" data-facet="status" aria-current="true" href="/?author=alice">"#),
            "{none}"
        );
    }
}
