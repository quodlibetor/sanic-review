//! The files view: the diff a run reviewed, laid out as GitHub's Files
//! changed tab, with each draft and existing thread at its lines.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::SystemTime,
};

use axum::{
    Router,
    extract::{Path, Query, State},
    routing::get,
};
use color_eyre::eyre::WrapErr;
use maud::{Markup, html};
use sanic_core::{
    label::visible_text,
    pr::{PrKey, Thread},
    run::Side,
};
use sanic_runner::diff::{CONTEXT, Change, DiffFile, DiffIndex, DiffLine, Hunk};
use sanic_store::{DraftRow, Posted, ReviewRun};
use serde::Deserialize;

use crate::{
    App, Error, Shared, head_diff,
    highlight::{self, Highlighter},
    links,
    page::{self, keycap},
    pr::{self, short},
    pr_href,
    submit::RunPath,
    threads::{self, Existing},
};

/// The files view's lazy parts: a file's diff, and the lines a diff
/// leaves out, of a run's diff or of the PR's at a head.
pub(crate) fn routes() -> Router<Shared> {
    Router::new()
        .route("/pr/{owner}/{name}/{number}/runs/{run}/file", get(file))
        .route(
            "/pr/{owner}/{name}/{number}/runs/{run}/context",
            get(context),
        )
        .route(
            "/pr/{owner}/{name}/{number}/head/{head}/{base}/file",
            get(head_file),
        )
        .route(
            "/pr/{owner}/{name}/{number}/head/{head}/{base}/context",
            get(head_context),
        )
}

/// Diff lines past which a file with nothing of yours on it is only
/// loaded on request, as GitHub does.
const LAZY_LINES: usize = 400;

/// Diff lines the page shows before files with nothing of yours on them
/// are only loaded on request.
const PAGE_LINES: usize = 3000;

/// Which of the PR page's two views of a run's drafts it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum View {
    /// Each draft with the lines around it.
    #[default]
    Drafts,
    /// The whole diff, with the drafts in it.
    Files,
}

impl View {
    /// From the page's `view` parameter; anything else is the drafts.
    pub fn parse(param: Option<&str>) -> Self {
        match param {
            Some("files") => Self::Files,
            _ => Self::Drafts,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drafts => "drafts",
            Self::Files => "files",
        }
    }
}

/// How the files view lays out a file's lines: in one column, or the old
/// file beside the new.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Layout {
    #[default]
    Unified,
    Split,
}

impl Layout {
    /// From the `layout` parameter; anything else is unified.
    pub fn parse(param: Option<&str>) -> Self {
        match param {
            Some("split") => Self::Split,
            _ => Self::Unified,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::Split => "split",
        }
    }
}

/// Where a files view's diff is from.
pub struct Source<'a> {
    /// The commit the diff's new side is at.
    pub head: &'a str,
    /// What the view's head line calls the diff, before "at" and the head.
    pub label: Markup,
    /// Where the view's lazy parts load from: this, then `/file` or
    /// `/context`.
    pub href: String,
}

impl<'a> Source<'a> {
    /// `run`'s `pr.diff`, as the view of the run itself calls it.
    pub fn run(key: &PrKey, run: &'a ReviewRun) -> Self {
        Self::run_as(key, run, html! { "The diff this run reviewed" })
    }

    /// `run`'s `pr.diff`, called `label`.
    pub fn run_as(key: &PrKey, run: &'a ReviewRun, label: Markup) -> Self {
        Self {
            head: &run.head_sha,
            label,
            href: format!("{}/runs/{}", pr_href(key), run.id),
        }
    }

    /// The PR's diff at `head` on `base`, read from the mirror. Its lazy
    /// parts name the base too, so they find the diff the view shows
    /// after the PR's base has moved on.
    pub fn head(key: &PrKey, head: &'a str, base: &str) -> Self {
        Self {
            head,
            label: html! { "The PR's diff, read from the local mirror" },
            href: format!("{}/head/{head}/{base}", pr_href(key)),
        }
    }
}

/// What the files view shows.
pub struct Files<'a> {
    pub app: &'a App,
    pub source: Source<'a>,
    pub diff: &'a DiffIndex,
    pub drafts: &'a [DraftRow],
    pub existing: Existing<'a>,
    pub layout: Layout,
    /// The page's own link with `layout=` set to each layout.
    pub layout_href: &'a dyn Fn(Layout) -> String,
    /// The mirror has the run's head, so the unchanged lines the diff
    /// leaves out can be shown.
    pub expandable: bool,
    /// Whether the drafts can be revised with the agent.
    pub revise: &'a pr::Revise,
}

impl Files<'_> {
    fn key(&self) -> &PrKey {
        self.existing.key
    }

    /// Where `dir` of `gap`'s lines of `path` load from.
    fn context_href(&self, path: &str, gap: Gap, dir: Dir) -> String {
        let (start, end) = (gap.start.to_string(), gap.end.map(|e| e.to_string()));
        let mut query = vec![
            ("path", path),
            ("start", &start),
            ("dir", dir.as_str()),
            ("layout", self.layout.as_str()),
        ];
        if let Some(end) = &end {
            query.push(("end", end));
        }
        format!(
            "{}/context?{}",
            self.source.href,
            serde_urlencoded::to_string(&query).unwrap_or_default()
        )
    }

    /// Where the lazy parts of the view load from.
    fn file_href(&self, path: &str) -> String {
        format!(
            "{}/file?{}",
            self.source.href,
            serde_urlencoded::to_string([("path", path), ("layout", self.layout.as_str())])
                .unwrap_or_default()
        )
    }
}

/// The view: which head the diff is at, the drafts that aren't on a line
/// of it (the summary first), then each file.
pub fn section(f: &Files<'_>) -> Markup {
    let placed = placed(f.diff, f.drafts);
    let (adds, dels) = f.diff.files().iter().fold((0, 0), |(a, d), file| {
        let (fa, fd) = file.stats();
        (a + fa, d + fd)
    });
    // Files with a draft or thread on them always show; the rest while
    // they're small and the page has room.
    let mut budget = PAGE_LINES;
    let eager: Vec<bool> = f
        .diff
        .files()
        .iter()
        .map(|file| {
            let size = size(file);
            let eager = has_yours(f, file, &placed) || (size <= LAZY_LINES && size <= budget);
            if eager {
                budget = budget.saturating_sub(size);
            }
            eager
        })
        .collect();
    // What the script keeps which files you've viewed under: they're
    // viewed at this head.
    let viewed = format!("{}@{}", f.key(), f.source.head);
    html! {
        section #drafts .files data-layout=(f.layout.as_str()) data-viewed=(viewed) {
            div.fv-head {
                // The strip over it says when the PR has moved on.
                span {
                    (f.source.label) ", at " code { (short(f.source.head)) }
                }
                span.stats {
                    (f.diff.files().len()) @if f.diff.files().len() == 1 { " file" } @else { " files" }
                    " " span.a { "+" (adds) } " " span.d { "−" (dels) }
                }
                span.seg.layouts #layouts {
                    @for layout in [Layout::Unified, Layout::Split] {
                        a class=[(layout == f.layout).then_some("cur")] href=((f.layout_href)(layout))
                            data-layout=(layout.as_str()) {
                            @if layout == Layout::Unified { "Unified" } @else { "Split" }
                        }
                    }
                }
                (keycap("s"))
            }
            div.fv-top {
                @for draft in f.drafts.iter().filter(|d| !placed.contains(&d.id)) {
                    (pr::draft_card(f.app, draft, Some(f.diff), f.existing, f.revise))
                }
            }
            div.fv-body {
                (tree(f, &placed))
                div.fv-files {
                    @for (file, eager) in f.diff.files().iter().zip(eager) {
                        (file_box(f, file, &placed, eager))
                    }
                }
            }
        }
    }
}

/// The files, as a list to jump from, headed by their folders: each one's
/// name and stats, and tags for the drafts and threads on it. The script
/// ticks the ones you've viewed.
fn tree(f: &Files<'_>, placed: &HashSet<i64>) -> Markup {
    let files = f.diff.files();
    let on = |file: &DiffFile| {
        let drafts = f
            .drafts
            .iter()
            .filter(|d| placed.contains(&d.id) && d.path.as_deref() == Some(file.path.as_str()))
            .count();
        let threads = f
            .existing
            .inline()
            .filter(|t| t.path.as_deref() == Some(file.path.as_str()) && on_head(f, t))
            .count();
        (drafts, threads)
    };
    let counts: Vec<(usize, usize)> = files.iter().map(on).collect();
    let any_drafts = counts.iter().any(|(d, _)| *d > 0);
    let any_threads = counts.iter().any(|(_, t)| *t > 0);
    // A folder heads the files in it as the diff lists them: a folder the
    // diff comes back to is headed again, not re-sorted.
    let mut folder = "";
    let headings: Vec<Option<&str>> = files
        .iter()
        .map(|file| {
            let dir = file.path.rsplit_once('/').map_or("", |(d, _)| d);
            let heading = (dir != folder && !dir.is_empty()).then_some(dir);
            folder = dir;
            heading
        })
        .collect();
    html! {
        details.tree open {
            summary { "Files " span.dim { (files.len()) } }
            ul {
                @for ((file, (drafts, threads)), heading) in files.iter().zip(&counts).zip(headings) {
                    @let (adds, dels) = file.stats();
                    @let name = file.path.rsplit_once('/').map_or(file.path.as_str(), |(_, n)| n);
                    @if let Some(dir) = heading { li.dir { (visible_text(dir)) } }
                    li {
                        a href={ "#" (links::file_anchor(&file.path)) } title=(visible_text(&file.path)) {
                            span.nm { (visible_text(name)) }
                            (icon_check())
                            span.marks {
                                @if *drafts > 0 {
                                    span.stag.t-need.cnt role="img" title=(count_label(*drafts, "draft"))
                                        aria-label=(count_label(*drafts, "draft")) { (drafts) }
                                }
                                @if *threads > 0 {
                                    span.stag.t-wait.th role="img" title=(count_label(*threads, "existing thread"))
                                        aria-label=(count_label(*threads, "existing thread")) { (threads) }
                                }
                                span.stats { span.a { "+" (adds) } " " span.d { "−" (dels) } }
                            }
                        }
                    }
                }
            }
            @if any_drafts || any_threads {
                div.legend {
                    @if any_drafts { span { span.stag.t-need { "N" } " your drafts" } }
                    @if any_threads { span { span.stag.t-wait { "N" } " existing threads" } }
                }
            }
        }
    }
}

/// "1 draft", "2 drafts": what a tag's number counts, for those who can't
/// see its colour.
fn count_label(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// The tick on a viewed file's link, drawn only under `.done`.
fn icon_check() -> Markup {
    html! {
        svg.vtick width="14" height="14" viewBox="0 0 16 16" aria-hidden="true" fill="none"
            stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" {
            path d="M3.5 8.5l3 3 6-7" {}
        }
    }
}

/// The fold button's chevron, which the stylesheet turns when it's folded.
fn icon_chevron() -> Markup {
    html! {
        svg width="14" height="14" viewBox="0 0 16 16" aria-hidden="true" fill="none"
            stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" {
            path d="M4 6l4 4 4-4" {}
        }
    }
}

/// How many lines `file`'s diff has.
fn size(file: &DiffFile) -> usize {
    file.hunks.iter().map(|h| h.lines.len()).sum()
}

/// Whether a draft or an existing thread is on `file`'s lines.
fn has_yours(f: &Files<'_>, file: &DiffFile, placed: &HashSet<i64>) -> bool {
    f.drafts
        .iter()
        .any(|d| placed.contains(&d.id) && d.path.as_deref() == Some(file.path.as_str()))
        || f.existing
            .inline()
            .any(|t| t.path.as_deref() == Some(file.path.as_str()) && on_head(f, t))
}

/// Whether a thread is on lines of the run's head, so the diff shows it.
fn on_head(f: &Files<'_>, thread: &Thread) -> bool {
    thread
        .place
        .lines_at(thread.line, f.existing.head)
        .is_some()
}

/// The drafts shown at a line of the diff, rather than over it: comments
/// whose last line is one of the diff's.
fn placed(diff: &DiffIndex, drafts: &[DraftRow]) -> HashSet<i64> {
    drafts
        .iter()
        .filter(|d| d.kind == "comment" && !d.unanchored)
        .filter(|d| {
            threads::lines(d).is_some_and(|(path, side, (_, last))| {
                diff.hunks(path)
                    .iter()
                    .flat_map(|h| &h.lines)
                    .any(|l| number(l, side) == Some(last))
            })
        })
        .map(|d| d.id)
        .collect()
}

fn number(line: &DiffLine, side: Side) -> Option<u32> {
    match side {
        Side::Left => line.old,
        Side::Right => line.new,
    }
}

/// One file: its header, then its diff, or a button that loads it.
fn file_box(f: &Files<'_>, file: &DiffFile, placed: &HashSet<i64>, eager: bool) -> Markup {
    let (adds, dels) = file.stats();
    let anchor = links::file_anchor(&file.path);
    let github = f
        .existing
        .at()
        .file(&file.path, file.change == Change::Deleted);
    html! {
        div.file #(anchor) data-path=(file.path) {
            div.fh {
                // The script's: folding this file, and ticking it viewed,
                // which folds it too.
                button.fold type="button" title="Fold or unfold this file" aria-expanded="true" { (icon_chevron()) }
                @match file.change {
                    Change::Added => { span.chip.fadd { "added" } }
                    Change::Deleted => { span.chip.fdel { "deleted" } }
                    Change::Modified if file.renamed_from.is_some() => { span.chip { "renamed" } }
                    Change::Modified => {}
                }
                span.fp {
                    @if let Some(from) = &file.renamed_from { span.dim { (visible_text(from)) " → " } }
                    (visible_text(&file.path))
                }
                span.stats { span.a { "+" (adds) } " " span.d { "−" (dels) } }
                span.sp {}
                @if let Some(github) = github {
                    (page::outbound(Some("gh"), &github, Some("This file on GitHub"), "View on GitHub"))
                }
                label.viewed title="Viewed: fold it, here and next time" {
                    input type="checkbox"; " Viewed"
                }
            }
            div.fb {
                @if file.binary {
                    p.note { "Binary file, not shown." }
                } @else if file.hunks.is_empty() {
                    p.note {
                        @if file.renamed_from.is_some() { "Renamed without changes." } @else { "No lines changed." }
                    }
                } @else if eager {
                    (table(f, file, placed))
                } @else {
                    div.lazy {
                        span.dim { (size(file)) " lines of diff. " }
                        button.btn type="button" hx-get=(f.file_href(&file.path))
                            hx-target="closest .fb" hx-swap="innerHTML" { "Load diff" }
                    }
                }
            }
        }
    }
}

/// `file`'s hunks, laid out as `f.layout` says, with the drafts and
/// threads that end on a line under its row.
fn table(f: &Files<'_>, file: &DiffFile, placed: &HashSet<i64>) -> Markup {
    let path = file.path.as_str();
    let rows = Rows::new(f, path, placed);
    let highlight = size(file) <= highlight::MAX_LINES;
    let split = f.layout == Layout::Split;
    let gaps = gaps(file);
    html! {
        table.d.split[split] {
            // A fixed layout takes its widths from here, not the first row.
            @if split { colgroup { col.n; col; col.n; col; } }
            @for (hunk, gap) in file.hunks.iter().zip(&gaps) {
                @let code = highlighted(path, hunk, highlight);
                (gap_row(f, path, *gap, Some(&hunk_header(hunk))))
                @if split {
                    @for (left, right) in pairs(&hunk.lines) {
                        @let side = |i: Option<usize>| i.map(|i| (&hunk.lines[i], &code[i]));
                        (rows.split(side(left), side(right)))
                    }
                } @else {
                    @for (line, code) in hunk.lines.iter().zip(&code) {
                        (rows.unified(line, code))
                    }
                }
            }
            // The lines after the last hunk, to the end of the file.
            @if let Some(gap) = gaps.get(file.hunks.len()).copied().flatten().filter(|_| f.expandable) {
                (gap_row(f, path, Some(gap), None))
            }
        }
    }
}

/// Lines to show per click on an expander.
const EXPAND: u32 = 20;

/// The most unchanged lines one request shows.
const MAX_EXPAND: u32 = 10 * EXPAND;

/// Unchanged lines the diff leaves out, numbered in the new file: before
/// a hunk, between two, or after the last to the end of the file
/// (`end: None`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Gap {
    start: u32,
    end: Option<u32>,
    /// What to add to a line's number in the new file for its number in
    /// the old: they're the same lines, shifted by the hunks before.
    offset: i64,
}

/// Which of a gap's lines an expander shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Dir {
    /// Up from the hunk below.
    Up,
    /// Down from the hunk above.
    Down,
    /// All of it, as far as one request shows.
    All,
}

impl Dir {
    fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::All => "all",
        }
    }
}

/// A hunk's lines on one side as `first..end`, where an empty side, which
/// git numbers by the line before it, starts after that line.
fn span(range: &std::ops::Range<u32>) -> (u32, u32) {
    let first = if range.is_empty() {
        range.start + 1
    } else {
        range.start
    };
    (first, first + (range.end - range.start))
}

/// The gap before each of `file`'s hunks, then the one after the last,
/// each `None` where there's nothing left out: a new file's hunk is all of
/// it, and a deleted file has nothing left to show.
fn gaps(file: &DiffFile) -> Vec<Option<Gap>> {
    if file.change == Change::Deleted {
        return vec![None; file.hunks.len() + 1];
    }
    let mut gaps = Vec::with_capacity(file.hunks.len() + 1);
    let mut next = 1;
    for hunk in &file.hunks {
        let ((first, end), (old_first, _)) = (span(&hunk.new), span(&hunk.old));
        gaps.push((next < first).then_some(Gap {
            start: next,
            end: Some(first - 1),
            offset: i64::from(old_first) - i64::from(first),
        }));
        next = end;
    }
    // git gives each hunk `CONTEXT` unchanged lines after its last
    // change, or fewer where the file ends; so a last hunk with fewer is
    // at the end, and only one with all of them may have lines after.
    let after = file
        .hunks
        .last()
        .filter(|last| {
            let trailing = last
                .lines
                .iter()
                .rev()
                .take_while(|l| l.old.is_some() && l.new.is_some())
                .count();
            file.change != Change::Added && trailing >= CONTEXT
        })
        .map(|last| {
            let ((_, end), (_, old_end)) = (span(&last.new), span(&last.old));
            Gap {
                start: end,
                end: None,
                offset: i64::from(old_end) - i64::from(end),
            }
        });
    gaps.push(after);
    gaps
}

/// A hunk's header, `header`, with the expanders for the `gap` before it
/// when the mirror has the run's head; or, without a header, the expander
/// for the lines after the last hunk.
fn gap_row(f: &Files<'_>, path: &str, gap: Option<Gap>, header: Option<&str>) -> Markup {
    let split = f.layout == Layout::Split;
    let gap = gap.filter(|_| f.expandable);
    let button = |dir: Dir, label: &str, title: &str| {
        html! {
            @if let Some(gap) = gap {
                button.x type="button" hx-get=(f.context_href(path, gap, dir))
                    hx-target="closest tr" hx-swap="outerHTML" title=(title) { (label) }
            }
        }
    };
    let size = gap.and_then(|g| Some(g.end? + 1 - g.start));
    html! {
        tr.hh {
            td.n.xs colspan=[(!split).then_some(2)] {
                @match (gap, size) {
                    (None, _) => {}
                    (Some(_), Some(n)) if n <= EXPAND => {
                        (button(Dir::All, "↕", &format!("Show the {n} lines left out here")))
                    }
                    (Some(g), _) => {
                        // Down from the hunk above, and up from the one below.
                        @if g.start > 1 { (button(Dir::Down, "↓", "Show more lines below the hunk above")) }
                        @if g.end.is_some() { (button(Dir::Up, "↑", "Show more lines above this hunk")) }
                    }
                }
            }
            td.c colspan=[split.then_some(3)] {
                @if let Some(header) = header { (header) }
            }
        }
    }
}

/// What a file's rows are drawn with: the drafts by the line they end on,
/// and the lines they're on.
struct Rows<'a> {
    f: &'a Files<'a>,
    path: &'a str,
    ending: HashMap<(Side, u32), Vec<&'a DraftRow>>,
    marked: Vec<(Side, u32, u32)>,
}

impl<'a> Rows<'a> {
    fn new(f: &'a Files<'a>, path: &'a str, placed: &HashSet<i64>) -> Self {
        let mut ending: HashMap<(Side, u32), Vec<&DraftRow>> = HashMap::new();
        let mut marked = Vec::new();
        for draft in f.drafts.iter().filter(|d| placed.contains(&d.id)) {
            if let Some((p, side, (first, last))) = threads::lines(draft)
                && p == path
            {
                ending.entry((side, last)).or_default().push(draft);
                if !matches!(draft.status.as_str(), "rejected" | "dismissed") {
                    marked.push((side, first, last));
                }
            }
        }
        Self {
            f,
            path,
            ending,
            marked,
        }
    }

    fn marked(&self, side: Side, n: Option<u32>) -> bool {
        n.is_some_and(|n| {
            self.marked
                .iter()
                .any(|&(s, first, last)| s == side && (first..=last).contains(&n))
        })
    }

    /// One line, its old and new numbers beside it.
    fn unified(&self, line: &DiffLine, code: &Markup) -> Markup {
        let class = class(line);
        let mark = self.marked(Side::Left, line.old) || self.marked(Side::Right, line.new);
        html! {
            tr.(class).mark[mark] {
                td.n { (num(line.old)) }
                td.n { (num(line.new)) }
                td.c { span.sign { (sign(class)) } (code) }
            }
            (self.under(&[(Side::Left, line.old), (Side::Right, line.new)], 3))
        }
    }

    /// An old line beside the new one, either of which may be missing.
    fn split(
        &self,
        left: Option<(&DiffLine, &Markup)>,
        right: Option<(&DiffLine, &Markup)>,
    ) -> Markup {
        let old = left.and_then(|(l, _)| l.old);
        let new = right.and_then(|(l, _)| l.new);
        let cell = |line: Option<(&DiffLine, &Markup)>, side: Side, n: Option<u32>| {
            html! {
                @if let Some((line, code)) = line {
                    @let class = class(line);
                    td.n.(class) { (num(n)) }
                    td.c.(class).mark[self.marked(side, n)] { span.sign { (sign(class)) } (code) }
                } @else {
                    td.n.none {}
                    td.c.none {}
                }
            }
        };
        html! {
            tr {
                (cell(left, Side::Left, old))
                (cell(right, Side::Right, new))
            }
            (self.under(&[(Side::Left, old), (Side::Right, new)], 4))
        }
    }

    /// The threads and drafts that end on these lines, in a row of
    /// `columns` under them.
    fn under(&self, here: &[(Side, Option<u32>)], columns: u32) -> Markup {
        let f = self.f;
        let threads: Vec<&Thread> = here
            .iter()
            .filter_map(|&(side, n)| Some(f.existing.ending_at(self.path, side, n?)))
            .flatten()
            .collect();
        let drafts: Vec<&DraftRow> = here
            .iter()
            .filter_map(|&(side, n)| self.ending.get(&(side, n?)))
            .flatten()
            .copied()
            .collect();
        html! {
            @if !threads.is_empty() || !drafts.is_empty() {
                tr.inl {
                    td colspan=(columns) {
                        @for thread in threads {
                            (f.existing.thread_box(thread))
                        }
                        @for draft in drafts {
                            (pr::draft_card(f.app, draft, Some(f.diff), f.existing, f.revise))
                        }
                    }
                }
            }
        }
    }
}

fn class(line: &DiffLine) -> &'static str {
    match (line.old, line.new) {
        (None, _) => "add",
        (_, None) => "del",
        _ => "ctx",
    }
}

fn sign(class: &str) -> &'static str {
    match class {
        "add" => "+",
        "del" => "-",
        _ => " ",
    }
}

fn num(n: Option<u32>) -> String {
    n.map_or_default(|n| n.to_string())
}

/// A hunk's lines as the split layout's rows, by index: context beside
/// itself, and each run of removed lines beside the added ones that
/// follow it, as far as both go.
fn pairs(lines: &[DiffLine]) -> Vec<(Option<usize>, Option<usize>)> {
    let mut rows = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].old.is_some() && lines[i].new.is_some() {
            rows.push((Some(i), Some(i)));
            i += 1;
            continue;
        }
        let dels = i;
        while i < lines.len() && lines[i].new.is_none() {
            i += 1;
        }
        let adds = i;
        while i < lines.len() && lines[i].old.is_none() {
            i += 1;
        }
        let (dels, adds) = (dels..adds, adds..i);
        for k in 0..dels.len().max(adds.len()) {
            let at = |r: &std::ops::Range<usize>| (k < r.len()).then_some(r.start + k);
            rows.push((at(&dels), at(&adds)));
        }
    }
    rows
}

/// `@@ -a,b +c,d @@`, as git wrote it.
fn hunk_header(hunk: &Hunk) -> String {
    let range = |r: &std::ops::Range<u32>| match r.end - r.start {
        1 => r.start.to_string(),
        len => format!("{},{len}", r.start),
    };
    format!("@@ -{} +{} @@", range(&hunk.old), range(&hunk.new))
}

/// Each of `hunk`'s lines as it's shown: highlighted when `highlight` and
/// syntect knows the file, each side on its own, so an old line and the
/// new one that replaces it are each read in order.
fn highlighted(path: &str, hunk: &Hunk, highlight: bool) -> Vec<Markup> {
    let fresh = || highlight.then(|| Highlighter::for_path(path)).flatten();
    let (mut old, mut new) = (fresh(), fresh());
    hunk.lines
        .iter()
        .map(|line| {
            let text = line.text.as_str();
            match (line.old, line.new, &mut old, &mut new) {
                (Some(_), None, Some(old), _) => old.line(text),
                (_, Some(_), _, Some(new)) => {
                    if line.old.is_some()
                        && let Some(old) = &mut old
                    {
                        old.line(text);
                    }
                    new.line(text)
                }
                _ => html! { (text) },
            }
        })
        .collect()
}

#[derive(Debug, Deserialize)]
pub struct FileQuery {
    path: String,
    layout: Option<String>,
}

/// One file's diff, for a file the view loads on request.
pub async fn file(
    State(app): State<Shared>,
    Path(path): Path<RunPath>,
    Query(query): Query<FileQuery>,
) -> Result<Markup, Error> {
    let key = path.pr().key()?;
    let loaded = Loaded::load(&app, &key, path.run)?;
    file_of(&app, &key, &loaded, &query).await
}

/// One file of the PR's diff at a head, read from the mirror, as [`file`].
pub async fn head_file(
    State(app): State<Shared>,
    Path(path): Path<HeadPath>,
    Query(query): Query<FileQuery>,
) -> Result<Markup, Error> {
    let key = path.key()?;
    let loaded = Loaded::load_head(&app, &key, &path.head, &path.base)?;
    file_of(&app, &key, &loaded, &query).await
}

async fn file_of(
    app: &Shared,
    key: &PrKey,
    loaded: &Loaded,
    query: &FileQuery,
) -> Result<Markup, Error> {
    let existing = loaded.existing(key, &app.me, app.clock.now());
    let Some(file) = loaded.diff.file(&query.path) else {
        return Err(Error::NotFound(format!(
            "{} doesn't change `{}`",
            loaded.what(key),
            visible_text(&query.path)
        )));
    };
    let expandable = expandable(app, key, &loaded.head).await;
    // Only the page has layout links.
    let no_links = |_: Layout| String::new();
    let f = Files {
        app,
        source: loaded.source(key),
        diff: &loaded.diff,
        drafts: &loaded.drafts,
        existing,
        layout: Layout::parse(query.layout.as_deref()),
        layout_href: &no_links,
        expandable,
        revise: &loaded.revise,
    };
    Ok(table(&f, file, &placed(&loaded.diff, &loaded.drafts)))
}

/// A PR's head, and the base its diff is on, as the head routes name
/// them.
#[derive(Debug, Deserialize)]
pub struct HeadPath {
    owner: String,
    name: String,
    number: u32,
    head: String,
    base: String,
}

impl HeadPath {
    fn key(&self) -> Result<PrKey, Error> {
        crate::PrPath {
            owner: self.owner.clone(),
            name: self.name.clone(),
            number: self.number,
        }
        .key()
    }
}

/// Whether the mirror has `head`, so the view can show lines the diff
/// leaves out.
pub async fn expandable(app: &Shared, key: &PrKey, head: &str) -> bool {
    let (sources, repo, head) = (Arc::clone(&app.sources), key.repo.clone(), head.to_owned());
    tokio::task::spawn_blocking(move || sources.has_commit(&repo, &head))
        .await
        .unwrap_or(false)
}

#[derive(Debug, Deserialize)]
pub struct ContextQuery {
    path: String,
    /// The lines still left out, as the expander that asked has them.
    start: u32,
    end: Option<u32>,
    dir: Dir,
    layout: Option<String>,
}

/// Unchanged lines a gap in a file's diff leaves out, read from the
/// mirror at the run's head, as rows to put in place of the expander that
/// asked, with one for what's still left out.
pub async fn context(
    State(app): State<Shared>,
    Path(path): Path<RunPath>,
    Query(query): Query<ContextQuery>,
) -> Result<Markup, Error> {
    let key = path.pr().key()?;
    let loaded = Loaded::load(&app, &key, path.run)?;
    context_of(&app, &key, &loaded, &query).await
}

/// Unchanged lines of the PR's diff at a head, read from the mirror, as
/// [`context`].
pub async fn head_context(
    State(app): State<Shared>,
    Path(path): Path<HeadPath>,
    Query(query): Query<ContextQuery>,
) -> Result<Markup, Error> {
    let key = path.key()?;
    let loaded = Loaded::load_head(&app, &key, &path.head, &path.base)?;
    context_of(&app, &key, &loaded, &query).await
}

async fn context_of(
    app: &Shared,
    key: &PrKey,
    loaded: &Loaded,
    query: &ContextQuery,
) -> Result<Markup, Error> {
    let Some(file) = loaded.diff.file(&query.path) else {
        return Err(Error::NotFound(format!(
            "{} doesn't change `{}`",
            loaded.what(key),
            visible_text(&query.path)
        )));
    };
    // The gap the lines are in: they must be ones the diff leaves out.
    let gaps = gaps(file);
    let within = |gap: &Gap| {
        gap.start <= query.start
            && match (gap.end, query.end) {
                (None, _) => true,
                (Some(gap), Some(end)) => end <= gap,
                (Some(_), None) => false,
            }
    };
    let Some((i, gap)) = gaps
        .iter()
        .enumerate()
        .find_map(|(i, gap)| gap.filter(within).map(|gap| (i, gap)))
    else {
        return Err(Error::Refused(format!(
            "those lines of `{}` are in its diff already",
            visible_text(&query.path)
        )));
    };
    let header = file.hunks.get(i).map(hunk_header);

    let (sources, repo, head, file_path) = (
        Arc::clone(&app.sources),
        key.repo.clone(),
        loaded.head.clone(),
        query.path.clone(),
    );
    let read = tokio::task::spawn_blocking(move || sources.file_at(&repo, &head, &file_path))
        .await
        .wrap_err("reading from the mirror")
        .and_then(std::convert::identity)
        .map_err(Error::pr(key))?;
    let layout = Layout::parse(query.layout.as_deref());
    let Some(text) = read else {
        // In place of the expander's row, which is the hunk's header.
        let split = layout == Layout::Split;
        return Ok(html! {
            tr.hh {
                td.n.xs colspan=[(!split).then_some(2)] {}
                td.c colspan=[split.then_some(3)] {
                    @if let Some(header) = &header { (header) " " }
                    span.dim { "The local mirror no longer has this file at the reviewed commit." }
                }
            }
        });
    };
    let text = String::from_utf8_lossy(&text);
    let lines: Vec<&str> = text.lines().collect();
    let last = u32::try_from(lines.len()).unwrap_or(u32::MAX);
    let asked = Gap {
        start: query.start.max(1),
        end: query.end,
        ..gap
    };
    let Some(Reveal {
        lines: (from, to),
        rest,
    }) = reveal(query.dir, asked, last)
    else {
        return Ok(html! {});
    };

    let existing = loaded.existing(key, &app.me, app.clock.now());
    let no_links = |_: Layout| String::new();
    let f = Files {
        app,
        source: loaded.source(key),
        diff: &loaded.diff,
        drafts: &loaded.drafts,
        existing,
        layout,
        layout_href: &no_links,
        expandable: true,
        revise: &loaded.revise,
    };
    let shown = shown(&f, &query.path, &lines, (from, to), gap.offset);
    let rest = rest.map_or_else(
        || html! {},
        |rest| gap_row(&f, &query.path, Some(rest), header.as_deref()),
    );
    Ok(html! {
        @if query.dir == Dir::Up { (rest) (shown) } @else { (shown) (rest) }
    })
}

/// What a click on an expander shows.
struct Reveal {
    /// The first and last line, in the new file.
    lines: (u32, u32),
    /// What's still left out.
    rest: Option<Gap>,
}

/// Which of `asked`'s lines a click `dir` shows, in a file of `last`
/// lines; `None` if there's nothing there.
fn reveal(dir: Dir, asked: Gap, last: u32) -> Option<Reveal> {
    let (start, end) = (asked.start, asked.end.unwrap_or(last).min(last));
    if start > end {
        return None;
    }
    let (from, to) = match dir {
        Dir::Up => ((end + 1).saturating_sub(EXPAND).max(start), end),
        Dir::Down => (start, (start + EXPAND - 1).min(end)),
        Dir::All => (start, (start + MAX_EXPAND - 1).min(end)),
    };
    let rest = if dir == Dir::Up {
        (start < from).then_some(Gap {
            end: Some(from - 1),
            ..asked
        })
    } else {
        (to < end).then_some(Gap {
            start: to + 1,
            ..asked
        })
    };
    Some(Reveal {
        lines: (from, to),
        rest,
    })
}

/// Lines `from` to `to` of `lines`, the file at the run's head, as rows of
/// unchanged lines: each is the old file's line `offset` away.
fn shown(f: &Files<'_>, path: &str, lines: &[&str], (from, to): (u32, u32), offset: i64) -> Markup {
    let rows = Rows::new(f, path, &HashSet::new());
    let mut highlighter = Highlighter::for_path(path);
    html! {
        @for n in from..=to {
            @let text = lines.get(n as usize - 1).copied().unwrap_or_default();
            @let line = DiffLine {
                old: u32::try_from(i64::from(n) + offset).ok(),
                new: Some(n),
                text: text.to_owned(),
            };
            @let code = if let Some(h) = &mut highlighter { h.line(text) } else { html! { (text) } };
            @if f.layout == Layout::Split {
                (rows.split(Some((&line, &code)), Some((&line, &code))))
            } @else {
                (rows.unified(&line, &code))
            }
        }
    }
}

/// A diff of a PR, a run's or the PR's at a head, with what its files
/// view needs.
struct Loaded {
    /// The run whose `pr.diff` it is; `None` for the PR's diff at a head,
    /// read from the mirror.
    run: Option<ReviewRun>,
    /// The commit the diff's new side is at.
    head: String,
    /// The base the PR's diff at a head is on; empty for a run's.
    base: String,
    pr_head: String,
    /// Your own PR: see [`Existing::own_pr`].
    own_pr: bool,
    /// Who opened the PR.
    pr_author: String,
    drafts: Vec<DraftRow>,
    threads: Vec<Thread>,
    posted: Posted,
    diff: DiffIndex,
    revise: pr::Revise,
}

impl Loaded {
    /// The threads its drafts are shown with, for `me`.
    fn existing<'a>(&'a self, key: &'a PrKey, me: &'a str, now: SystemTime) -> Existing<'a> {
        Existing {
            key,
            threads: &self.threads,
            head: &self.head,
            run: self.run.as_ref().map(|run| run.id),
            pr_head: &self.pr_head,
            diff: Some(&self.diff),
            me,
            own_pr: self.own_pr,
            posted: &self.posted,
            pr_author: &self.pr_author,
            now,
        }
    }

    fn source<'a>(&'a self, key: &PrKey) -> Source<'a> {
        match &self.run {
            Some(run) => Source::run(key, run),
            None => Source::head(key, &self.head, &self.base),
        }
    }

    /// The diff, in an error message.
    fn what(&self, key: &PrKey) -> String {
        match &self.run {
            Some(run) => format!("run {} of {}", run.id, key.url()),
            None => format!("the diff of {} at {}", key.url(), self.head),
        }
    }

    fn load(app: &App, key: &PrKey, run_id: i64) -> Result<Self, Error> {
        let missing = || Error::NotFound(format!("{} has no run {run_id}", key.url()));
        let (run, pr, drafts, threads, posted, revise) = {
            let store = app.store();
            let load = || -> color_eyre::Result<_> {
                let Some(pr) = store.pr_page(key)? else {
                    return Ok(None);
                };
                let Some(run) = store.review_runs(key)?.into_iter().find(|r| r.id == run_id) else {
                    return Ok(None);
                };
                let drafts = store.draft_rows(run.id)?;
                let revise = pr::Revise::load(&store, key, &run)?;
                let (threads, posted) = threads::load(&store, key, &app.me)?;
                Ok(Some((run, pr, drafts, threads, posted, revise)))
            };
            load().map_err(Error::pr(key))?.ok_or_else(missing)?
        };
        let diff = pr::read_diff(app, run.id)
            .ok_or_else(|| Error::NotFound(format!("run {run_id}'s diff is gone")))?;
        Ok(Self {
            head: run.head_sha.clone(),
            base: String::new(),
            run: Some(run),
            pr_head: pr.head_sha,
            own_pr: sanic_core::pr::is_login(&pr.author, &app.me),
            pr_author: pr.author,
            drafts,
            threads,
            posted,
            diff,
            revise,
        })
    }

    /// The PR's diff at `head` on `base`, as the PR page kept it.
    fn load_head(app: &App, key: &PrKey, head: &str, base: &str) -> Result<Self, Error> {
        let (pr, threads, posted) = {
            let store = app.store();
            let load = || -> color_eyre::Result<_> {
                let Some(pr) = store.pr_page(key)? else {
                    return Ok(None);
                };
                let (threads, posted) = threads::load(&store, key, &app.me)?;
                Ok(Some((pr, threads, posted)))
            };
            load()
                .map_err(Error::pr(key))?
                .ok_or_else(|| Error::Untracked(key.clone()))?
        };
        let diff = head_diff::cached(&app.data_dir, key, base, head).ok_or_else(|| {
            Error::NotFound(format!(
                "the diff of {} at {head} isn't read yet",
                key.url()
            ))
        })?;
        Ok(Self {
            run: None,
            head: head.to_owned(),
            base: base.to_owned(),
            pr_head: pr.head_sha,
            own_pr: sanic_core::pr::is_login(&pr.author, &app.me),
            pr_author: pr.author,
            drafts: Vec::new(),
            threads,
            posted,
            diff,
            revise: pr::Revise::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(old: Option<u32>, new: Option<u32>) -> DiffLine {
        DiffLine {
            old,
            new,
            text: String::new(),
        }
    }

    #[test]
    fn split_rows_put_each_removed_line_beside_an_added_one() {
        let lines = [
            line(Some(1), Some(1)),
            line(Some(2), None),
            line(Some(3), None),
            line(None, Some(2)),
            line(Some(4), Some(3)),
            line(None, Some(4)),
            line(Some(5), None),
        ];
        assert_eq!(
            pairs(&lines),
            [
                (Some(0), Some(0)),
                (Some(1), Some(3)),
                (Some(2), None),
                (Some(4), Some(4)),
                (None, Some(5)),
                (Some(6), None),
            ]
        );
    }
}
