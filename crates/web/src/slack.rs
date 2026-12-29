//! Copy for Slack: a group as a status post in two clipboard flavours.
//! Pure, and reading only name, repo, state, title and URL; titles are untrusted.
//! A review group's PRs read by your review of them, and a group of your
//! own PRs' by their reviewers' decision.

use maud::{Markup, html};
use sanic_core::{
    config::SlackEmoji,
    label::clean_title,
    pr::{ClosedAs, PrKey},
    repo::RepoName,
    status::{Modifier, Status},
};
use sanic_store::LabelKind;

/// Where a PR in the copy stands, each with its own emoji.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyState {
    /// Posted, and your stance is approved; or your own PR, approved, and
    /// waiting on its checks, its base or you.
    Approved,
    /// Posted, and you commented or requested changes.
    Commented,
    Drafted,
    /// Running, queued or held.
    InReview,
    Left,
    Merged,
    Closed,
    /// Your own PR in a review group: the copy is a report on others', so
    /// it's left out.
    Yours,
    /// Your own PR, in a group of yours, open with no decision or
    /// feedback standing.
    Waiting,
    /// Your own PR, with feedback you haven't pushed since or a comment to
    /// answer, and no decision.
    CommentedOn,
    /// Pushed since the latest feedback on your own PR, or since your review
    /// of someone else's.
    NeedsRereview,
    /// Your own PR, with changes requested.
    ChangesRequested,
    /// Your own PR, approved, with checks that fail.
    CiFailing,
    /// Your own PR, which GitHub would merge now.
    Mergeable,
    /// Someone else's PR you're asked to review, approved by another.
    ApprovedByOthers,
    /// A draft: beside another state, or your own with no feedback.
    Draft,
    /// Beside another state.
    Conflicts,
    /// Beside another state.
    Blocked,
    /// Nothing polls it, so what GitHub said of it may no longer hold. It has
    /// no emoji, and the heading counts it.
    NotPolled,
}

impl From<Status> for CopyState {
    /// For your own PR's public status.
    fn from(status: Status) -> Self {
        match status {
            Status::Draft => Self::Draft,
            Status::Commented => Self::CommentedOn,
            Status::NeedsRereview { .. } => Self::NeedsRereview,
            Status::ChangesRequested => Self::ChangesRequested,
            Status::CiFailing => Self::CiFailing,
            Status::Mergeable => Self::Mergeable,
            Status::CiPending | Status::Behind | Status::Approved { .. } => Self::Approved,
            Status::NotPolled => Self::NotPolled,
            Status::Ended(ClosedAs::Merged) => Self::Merged,
            Status::Ended(ClosedAs::Closed | ClosedAs::Gone) => Self::Closed,
            // The rest are private, or someone else's PR's.
            _ => Self::Waiting,
        }
    }
}

impl CopyState {
    /// What the copy says of `modifier`. Comments that wait on your answer are
    /// yours alone, so it says nothing of them.
    pub(crate) fn of_modifier(modifier: Modifier) -> Option<Self> {
        match modifier {
            Modifier::Answer(_) => None,
            Modifier::Conflicts => Some(Self::Conflicts),
            Modifier::Draft => Some(Self::Draft),
            Modifier::Blocked => Some(Self::Blocked),
        }
    }

    fn emoji(self, emoji: &SlackEmoji) -> &str {
        match self {
            Self::Approved => &emoji.approved,
            Self::Commented => &emoji.commented,
            Self::Drafted => &emoji.drafted,
            Self::InReview => &emoji.in_review,
            Self::Left => &emoji.left,
            Self::Merged => &emoji.merged,
            Self::Closed => &emoji.closed,
            Self::Yours | Self::NotPolled => "",
            Self::Waiting => &emoji.waiting,
            Self::CommentedOn => &emoji.commented_on,
            Self::NeedsRereview => &emoji.needs_rereview,
            Self::ChangesRequested => &emoji.changes_requested,
            Self::CiFailing => &emoji.ci_failing,
            Self::Mergeable => &emoji.mergeable,
            Self::ApprovedByOthers => &emoji.approved_by_others,
            Self::Draft => &emoji.draft,
            Self::Conflicts => &emoji.conflicts,
            Self::Blocked => &emoji.blocked,
        }
    }
}

/// One PR of the copy.
#[derive(Debug, Clone)]
pub(crate) struct Line {
    pub key: PrKey,
    /// As stored: untrusted.
    pub title: String,
    /// What the heading counts it as.
    pub state: CopyState,
    /// What its emoji say, in order: `state`, and whatever else holds.
    pub marks: Vec<CopyState>,
}

impl Line {
    /// Its emoji, separated by spaces.
    fn emoji(&self, emoji: &SlackEmoji) -> String {
        self.marks
            .iter()
            .map(|mark| mark.emoji(emoji))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A repo's PRs: each stack top first, then every loose PR as a stack of one.
#[derive(Debug, Clone)]
pub(crate) struct Block {
    pub repo: RepoName,
    pub stacks: Vec<Vec<Line>>,
}

/// A repo's block as rendered: no PR of yours, no empty stack.
struct Shown<'a> {
    repo: &'a RepoName,
    stacks: Vec<Vec<&'a Line>>,
}

/// The copy of one group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlackCopy {
    /// `text/plain`: no Slack markup, which would make Slack paste it over
    /// the HTML and lose the links.
    pub plain: String,
    /// `text/html`.
    pub html: String,
    /// `html` with typed bullets, when it has lists: what it's copied as
    /// beside a group that needs them, so one post has one layout.
    pub typed: Option<String>,
}

/// The copy of your PRs in no group. Alone it has no heading; the script
/// puts one before it when it's copied with groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LooseCopy {
    pub head_plain: String,
    pub head_html: String,
    pub copy: SlackCopy,
}

/// What the copy calls your PRs in no group.
const OTHER: &str = "Other";

/// What the heading says of a group whose name is nothing once made safe.
const NAMELESS: &str = "Group";

/// `name` and `blocks`, a group of `kind`, as Slack text. Your own PRs in
/// a review group, and stacks and repos left with none, are left out.
pub(crate) fn render(
    name: &str,
    kind: LabelKind,
    blocks: &[Block],
    emoji: &SlackEmoji,
) -> SlackCopy {
    let name = safe(name);
    let name = if name.is_empty() { NAMELESS } else { &name };
    let blocks = shown(blocks);
    let (plain, html) = head(name, heading(&blocks, kind).as_deref());
    let body = body(&blocks, emoji);
    SlackCopy {
        plain: plain + &body.plain,
        typed: body.typed.map(|typed| format!("{html}{typed}")),
        html: html + &body.html,
    }
}

/// `blocks`, your PRs in no group, as Slack text.
pub(crate) fn render_loose(blocks: &[Block], emoji: &SlackEmoji) -> LooseCopy {
    let blocks = shown(blocks);
    let (head_plain, head_html) = head(OTHER, heading(&blocks, LabelKind::Mine).as_deref());
    LooseCopy {
        head_plain,
        head_html,
        copy: body(&blocks, emoji),
    }
}

/// The heading in both flavours: `name`, made safe already, and its counts.
fn head(name: &str, counts: Option<&str>) -> (String, String) {
    let counts = counts.map_or_else(String::new, |counts| format!(": {counts}"));
    let html = html! { p { b { (name) } (counts) } };
    (format!("{name}{counts}\n"), html.into_string())
}

/// `blocks` less your own PRs in a review group, and the stacks and repos
/// left with none.
fn shown(blocks: &[Block]) -> Vec<Shown<'_>> {
    blocks
        .iter()
        .filter_map(|block| {
            let stacks: Vec<Vec<&Line>> = block
                .stacks
                .iter()
                .map(|stack| {
                    stack
                        .iter()
                        .filter(|l| l.state != CopyState::Yours)
                        .collect()
                })
                .filter(|stack: &Vec<&Line>| !stack.is_empty())
                .collect();
            (!stacks.is_empty()).then_some(Shown {
                repo: &block.repo,
                stacks,
            })
        })
        .collect()
}

/// What goes under the heading: each repo and its stacks.
fn body(blocks: &[Shown], emoji: &SlackEmoji) -> SlackCopy {
    let mut plain = String::new();
    let (mut listed, mut typed) = (String::new(), String::new());
    for (n, block) in blocks.iter().enumerate() {
        if n > 0 {
            plain.push('\n');
        }
        plain.push_str(&block.repo.to_string());
        plain.push('\n');
        let stacks: Vec<Vec<Item>> = block
            .stacks
            .iter()
            .map(|stack| stack.iter().map(|line| Item::of(line, emoji)).collect())
            .collect();
        for (i, stack) in stacks.iter().enumerate() {
            if i > 0 {
                plain.push('\n');
            }
            for item in stack {
                item.write_plain(&mut plain);
            }
        }
        for (html, bullets) in [(&mut listed, Bullets::Listed), (&mut typed, Bullets::Typed)] {
            let repo = html! { p { i { (block.repo) } } (bullets.stacks(&stacks)) };
            html.push_str(&repo.into_string());
        }
    }
    let quoted = blocks.iter().any(|b| b.stacks.iter().any(|s| s.len() > 1));
    let (html, typed) = if quoted {
        (typed, None)
    } else {
        (listed, Some(typed))
    };
    SlackCopy { plain, html, typed }
}

/// A line's text, made safe.
struct Item {
    marks: String,
    title: String,
    url: String,
}

impl Item {
    fn of(line: &Line, emoji: &SlackEmoji) -> Self {
        Self {
            marks: line.emoji(emoji),
            title: safe(&line.title),
            url: line.key.url(),
        }
    }

    /// Its emoji and the space after them, if it has any.
    fn lead(&self) -> String {
        if self.marks.is_empty() {
            String::new()
        } else {
            format!("{} ", self.marks)
        }
    }

    /// `<emoji>... <title> <url>`.
    fn write_plain(&self, plain: &mut String) {
        plain.push_str(&self.lead());
        if !self.title.is_empty() {
            plain.push_str(&self.title);
            plain.push(' ');
        }
        plain.push_str(&self.url);
        plain.push('\n');
    }

    /// Its emoji and linked title; with no title the URL is the link's text.
    fn linked(&self) -> Markup {
        let text = if self.title.is_empty() {
            &self.url
        } else {
            &self.title
        };
        html! { (self.lead()) a href=(self.url) { (text) } }
    }
}

/// How the HTML bullets its lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bullets {
    /// A list per PR, for a copy with no stack of several.
    Listed,
    /// Each stack of several a quote, and every line starting with a typed
    /// "• ". Slack pastes a list inside a quote as lines without bullets,
    /// and real bullets on the lone PRs look out of place beside typed
    /// ones, so a copy with any such stack uses this throughout.
    Typed,
}

impl Bullets {
    fn stacks(self, stacks: &[Vec<Item>]) -> Markup {
        // Slack merges two quotes with nothing between them into one.
        let apart = |i: usize| i > 0 && stacks[i - 1].len() > 1;
        html! {
            @for (i, stack) in stacks.iter().enumerate() {
                @match self {
                    Self::Listed => ul {
                        @for item in stack { li { (item.linked()) } }
                    }
                    Self::Typed if stack.len() > 1 => {
                        @if apart(i) { br; }
                        blockquote {
                            @for (n, item) in stack.iter().enumerate() {
                                @if n > 0 { br; }
                                "• " (item.linked())
                            }
                        }
                    }
                    Self::Typed => @for item in stack { p { "• " (item.linked()) } }
                }
            }
        }
    }
}

/// "3 posted, 1 drafted, 3 in review, 2 left" over every line, leaving out
/// zero counts; `None` when all are zero. A group of your PRs says
/// "2 waiting, 1 changes requested, 1 ci failing, 1 approved" instead.
/// Each PR is counted once, by its main status, a merged or closed one too.
fn heading(blocks: &[Shown], kind: LabelKind) -> Option<String> {
    let lines = || blocks.iter().flat_map(|b| &b.stacks).flatten();
    let count = |want: &[CopyState]| lines().filter(|l| want.contains(&l.state)).count();
    let counts: &[(usize, &str)] = match kind {
        LabelKind::Review => &[
            (
                count(&[CopyState::Approved, CopyState::Commented]),
                "posted",
            ),
            (count(&[CopyState::Drafted]), "drafted"),
            (count(&[CopyState::InReview]), "in review"),
            (count(&[CopyState::NeedsRereview]), "needs re-review"),
            (count(&[CopyState::ApprovedByOthers]), "approved by others"),
            (count(&[CopyState::Left]), "left"),
            (count(&[CopyState::NotPolled]), "not polled"),
            (count(&[CopyState::Merged]), "merged"),
            (count(&[CopyState::Closed]), "closed"),
        ],
        LabelKind::Mine => &[
            (count(&[CopyState::Waiting]), "waiting"),
            (count(&[CopyState::NeedsRereview]), "needs re-review"),
            (count(&[CopyState::CommentedOn]), "commented"),
            (count(&[CopyState::ChangesRequested]), "changes requested"),
            (count(&[CopyState::CiFailing]), "ci failing"),
            (count(&[CopyState::Approved]), "approved"),
            (count(&[CopyState::Mergeable]), "mergeable"),
            (count(&[CopyState::Draft]), "draft"),
            (count(&[CopyState::NotPolled]), "not polled"),
            (count(&[CopyState::Merged]), "merged"),
            (count(&[CopyState::Closed]), "closed"),
        ],
    };
    let parts: Vec<String> = counts
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, word)| format!("{n} {word}"))
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// `text` made safe to paste: line breaks
/// and tabs made spaces, other control and bidi characters stripped,
/// whitespace collapsed, and Slack's broadcast mentions defanged.
fn safe(text: &str) -> String {
    let spaced: String = text
        .chars()
        .map(|c| {
            if c.is_control() && c.is_whitespace() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let clean = collapse(&clean_title(&spaced));
    let mut now = clean;
    // A pass can leave a mention behind (`@@here`, `<!<!here>>`), so go on
    // until one changes nothing; each pass that does shortens the text.
    loop {
        let next = defang_pass(&now);
        if next == now {
            break;
        }
        now = next;
    }
    collapse(&now)
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `@here`, `@channel` and `@everyone` lose their `@`, in any case and
/// wherever they occur. `<!` is dropped wherever it appears, with the `>`
/// that ends its token when one follows before any space.
fn defang_pass(text: &str) -> String {
    const WORDS: [&str; 3] = ["here", "channel", "everyone"];
    let chars: Vec<char> = text.chars().collect();
    let mut skip = vec![false; chars.len()];
    for (i, pair) in chars.windows(2).enumerate() {
        if pair != ['<', '!'] {
            continue;
        }
        skip[i] = true;
        skip[i + 1] = true;
        let tail = chars.get(i + 2..).unwrap_or_default();
        let end = tail.iter().position(|c| *c == '>' || c.is_whitespace());
        if let Some(end) = end.filter(|end| tail.get(*end) == Some(&'>')) {
            skip[i + 2 + end] = true;
        }
    }
    let mut out = String::with_capacity(text.len());
    for (i, &c) in chars.iter().enumerate() {
        if skip[i] {
            continue;
        }
        if c == '@' {
            let rest = chars.get(i + 1..).unwrap_or_default();
            let mention = WORDS.iter().any(|word| {
                rest.len() >= word.len()
                    && rest
                        .iter()
                        .zip(word.chars())
                        .all(|(a, b)| a.eq_ignore_ascii_case(&b))
            });
            if mention {
                continue;
            }
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> RepoName {
        RepoName::parse(name).unwrap()
    }

    fn key(name: &str, number: u32) -> PrKey {
        PrKey {
            repo: repo(name),
            number,
        }
    }

    fn line(repo: &str, number: u32, title: &str, state: CopyState) -> Line {
        Line {
            key: key(repo, number),
            title: title.into(),
            state,
            marks: vec![state],
        }
    }

    fn one(title: &str) -> SlackCopy {
        let blocks = [Block {
            repo: repo("o/r"),
            stacks: vec![vec![line("o/r", 1, title, CopyState::Left)]],
        }];
        render("g", LabelKind::Review, &blocks, &SlackEmoji::default())
    }

    const UTILS: &str = "sanic-hq/ring-utils";
    const PLATFORM: &str = "sanic-hq/ring-platform";

    /// The design's mockup group, less your own PRs, which never get here.
    fn sanic_3368() -> Vec<Block> {
        use CopyState::{Approved, Commented, Drafted, InReview, Left, Merged, Yours};
        vec![
            Block {
                repo: repo(UTILS),
                stacks: vec![vec![
                    line(
                        UTILS,
                        2512,
                        "feat(SANIC-3368): wait for the ring count and emerald copies on 6 new zones",
                        InReview,
                    ),
                    line(
                        UTILS,
                        2511,
                        "feat(SANIC-3368): run the ring count and emerald copies for 6 new zones",
                        InReview,
                    ),
                    line(UTILS, 2540, "my own stacked change", Yours),
                    line(
                        UTILS,
                        2510,
                        "feat(SANIC-3368): wait for the emerald copy on 5 bonus-stage-only zone",
                        Drafted,
                    ),
                    line(
                        UTILS,
                        2509,
                        "feat(SANIC-3368): run the emerald copy for 5 bonus-stage-only zones",
                        Approved,
                    ),
                ]],
            },
            Block {
                repo: repo(PLATFORM),
                stacks: vec![
                    vec![line(
                        PLATFORM,
                        40777,
                        "feat(SANIC-3368): page spin-dash latch alerts for 5 new zones",
                        InReview,
                    )],
                    vec![line(
                        PLATFORM,
                        40711,
                        "feat(SANIC-3617): Page spin-dash latch alerts for CHILI DOG on zone1",
                        Merged,
                    )],
                ],
            },
            // Yours: never in the copy, and a repo of only yours isn't either.
            Block {
                repo: repo("sanic-hq/mine"),
                stacks: vec![vec![line("sanic-hq/mine", 7, "my own change", Yours)]],
            },
            Block {
                repo: repo("sanic-hq/ring-api"),
                stacks: vec![
                    vec![line(
                        "sanic-hq/ring-api",
                        310,
                        "feat(SANIC-3368): expose the zone list",
                        Commented,
                    )],
                    vec![line(
                        "sanic-hq/ring-api",
                        311,
                        "feat(SANIC-3368): paginate it",
                        Commented,
                    )],
                    vec![line(
                        "sanic-hq/ring-api",
                        312,
                        "feat(SANIC-3368): document it",
                        Left,
                    )],
                    vec![line("sanic-hq/ring-api", 314, "my own api change", Yours)],
                    vec![line(
                        "sanic-hq/ring-api",
                        313,
                        "feat(SANIC-3368): drop the old route",
                        Left,
                    )],
                ],
            },
        ]
    }

    #[test]
    fn slack_copy_of_the_mockup_group_is_exact() {
        let copy = render(
            "SANIC-3368",
            LabelKind::Review,
            &sanic_3368(),
            &SlackEmoji::default(),
        );
        let plain = "\
SANIC-3368: 3 posted, 1 drafted, 3 in review, 2 left, 1 merged
sanic-hq/ring-utils
:eyes: feat(SANIC-3368): wait for the ring count and emerald copies on 6 new zones https://github.com/sanic-hq/ring-utils/pull/2512
:eyes: feat(SANIC-3368): run the ring count and emerald copies for 6 new zones https://github.com/sanic-hq/ring-utils/pull/2511
:memo: feat(SANIC-3368): wait for the emerald copy on 5 bonus-stage-only zone https://github.com/sanic-hq/ring-utils/pull/2510
:white_check_mark: feat(SANIC-3368): run the emerald copy for 5 bonus-stage-only zones https://github.com/sanic-hq/ring-utils/pull/2509

sanic-hq/ring-platform
:eyes: feat(SANIC-3368): page spin-dash latch alerts for 5 new zones https://github.com/sanic-hq/ring-platform/pull/40777

:merged: feat(SANIC-3617): Page spin-dash latch alerts for CHILI DOG on zone1 https://github.com/sanic-hq/ring-platform/pull/40711

sanic-hq/ring-api
:speech_balloon: feat(SANIC-3368): expose the zone list https://github.com/sanic-hq/ring-api/pull/310

:speech_balloon: feat(SANIC-3368): paginate it https://github.com/sanic-hq/ring-api/pull/311

:hourglass: feat(SANIC-3368): document it https://github.com/sanic-hq/ring-api/pull/312

:hourglass: feat(SANIC-3368): drop the old route https://github.com/sanic-hq/ring-api/pull/313
";
        assert_eq!(copy.plain, plain);

        let html = concat!(
            "<p><b>SANIC-3368</b>: 3 posted, 1 drafted, 3 in review, 2 left, 1 merged</p>",
            "<p><i>sanic-hq/ring-utils</i></p>",
            "<blockquote>",
            r#"• :eyes: <a href="https://github.com/sanic-hq/ring-utils/pull/2512">feat(SANIC-3368): wait for the ring count and emerald copies on 6 new zones</a><br>"#,
            r#"• :eyes: <a href="https://github.com/sanic-hq/ring-utils/pull/2511">feat(SANIC-3368): run the ring count and emerald copies for 6 new zones</a><br>"#,
            r#"• :memo: <a href="https://github.com/sanic-hq/ring-utils/pull/2510">feat(SANIC-3368): wait for the emerald copy on 5 bonus-stage-only zone</a><br>"#,
            r#"• :white_check_mark: <a href="https://github.com/sanic-hq/ring-utils/pull/2509">feat(SANIC-3368): run the emerald copy for 5 bonus-stage-only zones</a>"#,
            "</blockquote>",
            "<p><i>sanic-hq/ring-platform</i></p>",
            r#"<p>• :eyes: <a href="https://github.com/sanic-hq/ring-platform/pull/40777">feat(SANIC-3368): page spin-dash latch alerts for 5 new zones</a></p>"#,
            r#"<p>• :merged: <a href="https://github.com/sanic-hq/ring-platform/pull/40711">feat(SANIC-3617): Page spin-dash latch alerts for CHILI DOG on zone1</a></p>"#,
            "<p><i>sanic-hq/ring-api</i></p>",
            r#"<p>• :speech_balloon: <a href="https://github.com/sanic-hq/ring-api/pull/310">feat(SANIC-3368): expose the zone list</a></p>"#,
            r#"<p>• :speech_balloon: <a href="https://github.com/sanic-hq/ring-api/pull/311">feat(SANIC-3368): paginate it</a></p>"#,
            r#"<p>• :hourglass: <a href="https://github.com/sanic-hq/ring-api/pull/312">feat(SANIC-3368): document it</a></p>"#,
            r#"<p>• :hourglass: <a href="https://github.com/sanic-hq/ring-api/pull/313">feat(SANIC-3368): drop the old route</a></p>"#,
        );
        assert_eq!(copy.html, html);
        for mine in ["my own", "/mine", "2540", "api/pull/314", "mine/pull"] {
            assert!(!copy.plain.contains(mine), "{mine}");
            assert!(!copy.html.contains(mine), "{mine}");
        }
    }

    #[test]
    fn slack_copy_separates_stacks_loose_prs_and_repos_by_one_blank_line() {
        use CopyState::{Drafted, Left};
        let blocks = [
            Block {
                repo: repo("o/a"),
                stacks: vec![
                    vec![line("o/a", 2, "two", Left), line("o/a", 1, "one", Drafted)],
                    vec![line("o/a", 9, "nine", Left)],
                ],
            },
            // Empty after dropping your own: no heading, no blank line.
            Block {
                repo: repo("o/empty"),
                stacks: vec![vec![]],
            },
            Block {
                repo: repo("o/b"),
                stacks: vec![vec![line("o/b", 5, "five", Left)]],
            },
        ];
        let copy = render("g", LabelKind::Review, &blocks, &SlackEmoji::default());
        assert_eq!(
            copy.plain,
            "g: 1 drafted, 3 left\n\
             o/a\n\
             :hourglass: two https://github.com/o/a/pull/2\n\
             :memo: one https://github.com/o/a/pull/1\n\
             \n\
             :hourglass: nine https://github.com/o/a/pull/9\n\
             \n\
             o/b\n\
             :hourglass: five https://github.com/o/b/pull/5\n"
        );
        assert!(!copy.html.contains("o/empty"));
        // One quote, and typed bullets on every line.
        assert_eq!(copy.html.matches("<blockquote>").count(), 1);
        assert_eq!(copy.html.matches("• ").count(), 4, "{}", copy.html);
        assert!(!copy.html.contains("<ul>"), "{}", copy.html);
        assert!(!copy.plain.contains('•'), "{}", copy.plain);
    }

    #[test]
    fn slack_copy_keeps_adjacent_quotes_apart() {
        use CopyState::Left;
        let pair = |a, b| vec![line("o/a", a, "x", Left), line("o/a", b, "y", Left)];
        let blocks = [Block {
            repo: repo("o/a"),
            stacks: vec![
                pair(1, 2),
                pair(3, 4),
                vec![line("o/a", 5, "z", Left)],
                pair(6, 7),
            ],
        }];
        let html = render("g", LabelKind::Review, &blocks, &SlackEmoji::default()).html;
        assert_eq!(
            html.matches("</blockquote><br><blockquote>").count(),
            1,
            "{html}"
        );
        assert!(html.contains("</blockquote><p>• "), "{html}");
        assert!(html.contains("</p><blockquote>• "), "{html}");
    }

    /// What Copy for Slack writes reads back in Paste a batch as the PRs it
    /// lists, in order and with their titles, from either flavour alone and
    /// from both, whichever bullets and emoji it has.
    #[test]
    fn slack_copy_pastes_back() {
        use CopyState::{Draft, Left, Merged};
        let stacked = [
            Block {
                repo: repo("sanic/zone"),
                stacks: vec![
                    vec![
                        Line {
                            marks: vec![Draft, Left],
                            ..line("sanic/zone", 3, "Spin dash, part 3", Left)
                        },
                        line("sanic/zone", 1, "Spin dash, part 1", Merged),
                    ],
                    vec![
                        line("sanic/zone", 8, "Loops", Left),
                        line("sanic/zone", 7, "Springs", Left),
                    ],
                    vec![line("sanic/zone", 9, "Collect rings", Left)],
                ],
            },
            Block {
                repo: repo("sanic/emerald-hill"),
                stacks: vec![vec![line("sanic/emerald-hill", 4, "Chili dogs", Left)]],
            },
        ];
        let loose = [stacked[1].clone()];
        let unicode = SlackEmoji {
            left: "\u{23f3}".into(),
            draft: "\u{1f6a7}".into(),
            ..SlackEmoji::default()
        };
        for blocks in [&stacked[..], &loose[..]] {
            for emoji in [&SlackEmoji::default(), &unicode] {
                let copy = render("spin dash", LabelKind::Review, blocks, emoji);
                let want: Vec<(PrKey, String)> = blocks
                    .iter()
                    .flat_map(|b| b.stacks.iter().flatten())
                    .map(|l| (l.key.clone(), l.title.clone()))
                    .collect();
                for (text, html) in [
                    (&*copy.plain, None),
                    ("", Some(&*copy.html)),
                    (&*copy.plain, Some(&*copy.html)),
                ] {
                    let paste = crate::intake::read_paste(text, html).unwrap();
                    let got: Vec<(PrKey, String)> = paste
                        .prs
                        .iter()
                        .map(|key| (key.clone(), paste.title(key).unwrap_or_default().to_owned()))
                        .collect();
                    assert_eq!(got, want, "{text}{html:?}");
                    assert_eq!(paste.unread, 0);
                    let heading = paste.heading.unwrap();
                    assert!(heading.starts_with("spin dash"), "{heading}");
                }
            }
        }
    }

    #[test]
    fn slack_copy_heading_counts_merged_and_closed_and_leaves_out_zeroes() {
        use CopyState::{Closed, Merged};
        let blocks = [Block {
            repo: repo("o/a"),
            stacks: vec![
                vec![line("o/a", 1, "m", Merged)],
                vec![line("o/a", 2, "c", Closed)],
            ],
        }];
        let copy = render("Done", LabelKind::Review, &blocks, &SlackEmoji::default());
        assert!(
            copy.plain
                .starts_with("Done: 1 merged, 1 closed\no/a\n:merged: m "),
            "{}",
            copy.plain
        );
        assert!(copy.plain.contains(":no_entry_sign: c "), "{}", copy.plain);
        assert!(
            copy.html
                .starts_with("<p><b>Done</b>: 1 merged, 1 closed</p>"),
            "{}",
            copy.html
        );

        let empty = render("Nothing", LabelKind::Review, &[], &SlackEmoji::default());
        assert_eq!(empty.plain, "Nothing\n");
        assert_eq!(empty.html, "<p><b>Nothing</b></p>");

        let only_yours = [Block {
            repo: repo("o/a"),
            stacks: vec![],
        }];
        assert_eq!(
            render(
                "Nothing",
                LabelKind::Review,
                &only_yours,
                &SlackEmoji::default()
            )
            .plain,
            "Nothing\n"
        );
    }

    #[test]
    fn slack_copy_without_a_title_is_the_emoji_and_the_url() {
        let copy = one(" \u{200b}\n ");
        assert_eq!(
            copy.plain,
            "g: 1 left\no/r\n:hourglass: https://github.com/o/r/pull/1\n"
        );
        assert!(
            copy.html.contains(
                r#"<a href="https://github.com/o/r/pull/1">https://github.com/o/r/pull/1</a>"#
            ),
            "{}",
            copy.html
        );
    }

    #[test]
    fn slack_copy_escapes_html_and_keeps_plain_literal() {
        let title = r#"<script>alert(1)</script> & "x""#;
        let copy = one(title);
        assert!(!copy.html.contains("<script"), "{}", copy.html);
        assert!(
            copy.html
                .contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; &quot;x&quot;"),
            "{}",
            copy.html
        );
        assert!(copy.plain.contains(title), "{}", copy.plain);
    }

    #[test]
    fn slack_copy_strips_control_and_bidi_characters() {
        let copy = one("fix\u{202e}evil\u{200b}\nnew\tline");
        for text in [&copy.plain, &copy.html] {
            for bad in ['\u{202e}', '\u{200b}', '\t'] {
                assert!(!text.contains(bad), "{bad:?} in {text:?}");
            }
            assert!(text.contains("fixevil new line"), "{text:?}");
        }
        // The title can't add a line.
        assert_eq!(copy.plain.lines().count(), 3, "{:?}", copy.plain);
    }

    #[test]
    fn slack_copy_turns_line_breaks_and_tabs_into_spaces() {
        let copy = one("fix\nthe\r\nbug\tnow\u{b}ok");
        assert!(
            copy.plain.contains(":hourglass: fix the bug now ok https"),
            "{}",
            copy.plain
        );
        assert!(
            copy.html.contains(">fix the bug now ok</a>"),
            "{}",
            copy.html
        );
        let named = render("Two\nwords", LabelKind::Review, &[], &SlackEmoji::default());
        assert_eq!(named.plain, "Two words\n");
    }

    #[test]
    fn slack_copy_leaves_no_special_mention_whatever_the_input() {
        const PIECES: [&str; 9] = ["<", "!", ">", "@", "here", "channel", "everyone", " ", "x"];
        let mut texts = vec![String::new()];
        let mut layer = texts.clone();
        for _ in 0..5 {
            layer = layer
                .iter()
                .flat_map(|t| PIECES.iter().map(move |p| format!("{t}{p}")))
                .collect();
            texts.extend(layer.iter().cloned());
        }
        for text in texts {
            let safe = safe(&text);
            let lower = safe.to_lowercase();
            for bad in ["<!", "@here", "@channel", "@everyone"] {
                assert!(!lower.contains(bad), "{text:?} -> {safe:?}");
            }
        }
    }

    #[test]
    fn slack_copy_names_a_group_with_nothing_left_of_its_name() {
        for name in ["<!>", " \u{200b} ", "\n"] {
            let copy = render(
                name,
                LabelKind::Review,
                &sanic_3368(),
                &SlackEmoji::default(),
            );
            assert!(
                copy.plain
                    .starts_with("Group: 3 posted, 1 drafted, 3 in review, 2 left, 1 merged\n"),
                "{name:?}: {}",
                copy.plain
            );
            assert!(
                copy.html.starts_with("<p><b>Group</b>: 3 posted"),
                "{}",
                copy.html
            );
        }
        assert_eq!(
            render("<!>", LabelKind::Review, &[], &SlackEmoji::default()).plain,
            "Group\n"
        );
    }

    #[test]
    fn slack_copy_collapses_whitespace() {
        let copy = one("  a    b \u{00a0}  c  ");
        assert!(
            copy.plain.contains(":hourglass: a b c https"),
            "{}",
            copy.plain
        );
    }

    #[test]
    fn slack_copy_defangs_broadcast_mentions() {
        for (title, expected) in [
            ("ping @here now", "ping here now"),
            ("@Channel please", "Channel please"),
            ("@EVERYONE", "EVERYONE"),
            ("see <!here>", "see here"),
            ("cc <!subteam^S1|team>", "cc subteam^S1|team"),
            ("a bare <!channel", "a bare channel"),
            ("a@here.example", "ahere.example"),
            ("@@here", "here"),
            ("<!<!here>>", "here>"),
            ("fix <!oops and a > b", "fix oops and a > b"),
            ("<<!!here>", "here"),
            ("<!<!<!subteam^S1|t>", "subteam^S1|t"),
            ("@<!everyone>", "everyone"),
            ("<!>", ""),
        ] {
            let copy = one(title);
            let want = if expected.is_empty() {
                ":hourglass: https://github.com/o/r/pull/1".to_owned()
            } else {
                format!(":hourglass: {expected} https://github.com/o/r/pull/1")
            };
            assert!(copy.plain.contains(&want), "{title}: {}", copy.plain);
            assert!(
                copy.html.contains(&format!(
                    ">{}</a>",
                    if expected.is_empty() {
                        "https://github.com/o/r/pull/1".to_owned()
                    } else {
                        expected.replace('>', "&gt;")
                    }
                )),
                "{title}: {}",
                copy.html
            );
            for text in [&copy.plain, &copy.html] {
                let lower = text.to_lowercase();
                for gone in ["@here", "@channel", "@everyone", "<!"] {
                    assert!(!lower.contains(gone), "{title}: {gone} in {text}");
                }
            }
        }
    }

    #[test]
    fn slack_copy_defangs_the_groups_name() {
        let copy = render(
            "@here SANIC",
            LabelKind::Review,
            &[],
            &SlackEmoji::default(),
        );
        assert_eq!(copy.plain, "here SANIC\n");
        assert_eq!(copy.html, "<p><b>here SANIC</b></p>");
    }

    #[test]
    fn slack_copy_uses_the_configured_emoji() {
        let emoji = SlackEmoji {
            merged: ":tada:".into(),
            in_review: ":+1:".into(),
            ..SlackEmoji::default()
        };
        let copy = render("SANIC-3368", LabelKind::Review, &sanic_3368(), &emoji);
        assert!(copy.plain.contains(":tada: feat(SANIC-3617)"));
        assert!(copy.plain.contains(":+1: feat(SANIC-3368): page spin-dash"));
        assert!(!copy.plain.contains(":merged:"));
        assert!(!copy.plain.contains(":eyes:"));
        assert!(copy.html.contains("<p>• :tada: <a"));
    }

    #[test]
    fn slack_copy_shows_every_mark_and_counts_each_pr_once() {
        let marked = |number, marks: &[CopyState], state| Line {
            marks: marks.to_vec(),
            ..line("sanic/zone", number, "Spin dash", state)
        };
        let blocks = [Block {
            repo: repo("sanic/zone"),
            stacks: vec![
                vec![marked(
                    1,
                    &[CopyState::Approved, CopyState::Draft, CopyState::Blocked],
                    CopyState::Approved,
                )],
                vec![marked(
                    2,
                    &[CopyState::ChangesRequested, CopyState::NeedsRereview],
                    CopyState::NeedsRereview,
                )],
            ],
        }];
        let copy = render("g", LabelKind::Mine, &blocks, &SlackEmoji::default());
        assert_eq!(
            copy.plain,
            "g: 1 needs re-review, 1 approved\n\
             sanic/zone\n\
             :white_check_mark: :construction: :octagonal_sign: Spin dash https://github.com/sanic/zone/pull/1\n\
             \n\
             :warning: :large_blue_circle: Spin dash https://github.com/sanic/zone/pull/2\n"
        );
        assert!(
            copy.html
                .contains("<li>:warning: :large_blue_circle: <a href="),
            "{}",
            copy.html
        );
    }

    /// A group of your PRs reads by each PR's review state, under its own
    /// heading, with every PR in it.
    #[test]
    fn slack_copy_of_your_prs_is_exact() {
        let blocks = vec![
            Block {
                repo: repo("sanic/zone"),
                stacks: vec![
                    vec![
                        line("sanic/zone", 3, "Spin dash, part 3", CopyState::Draft),
                        line(
                            "sanic/zone",
                            2,
                            "Spin dash, part 2",
                            CopyState::ChangesRequested,
                        ),
                        line("sanic/zone", 1, "Spin dash, part 1", CopyState::Approved),
                    ],
                    vec![line("sanic/zone", 9, "Collect rings", CopyState::Merged)],
                ],
            },
            Block {
                repo: repo("sanic/emerald-hill"),
                stacks: vec![
                    vec![line(
                        "sanic/emerald-hill",
                        4,
                        "Loop de loop",
                        CopyState::Waiting,
                    )],
                    vec![line(
                        "sanic/emerald-hill",
                        5,
                        "Chili dogs",
                        CopyState::Closed,
                    )],
                ],
            },
        ];
        let copy = render(
            "spin dash",
            LabelKind::Mine,
            &blocks,
            &SlackEmoji::default(),
        );
        let plain = "\
spin dash: 1 waiting, 1 changes requested, 1 approved, 1 draft, 1 merged, 1 closed
sanic/zone
:construction: Spin dash, part 3 https://github.com/sanic/zone/pull/3
:warning: Spin dash, part 2 https://github.com/sanic/zone/pull/2
:white_check_mark: Spin dash, part 1 https://github.com/sanic/zone/pull/1

:merged: Collect rings https://github.com/sanic/zone/pull/9

sanic/emerald-hill
:hourglass_flowing_sand: Loop de loop https://github.com/sanic/emerald-hill/pull/4

:no_entry_sign: Chili dogs https://github.com/sanic/emerald-hill/pull/5
";
        assert_eq!(copy.plain, plain);
        assert!(
            copy.html.starts_with(
                "<p><b>spin dash</b>: 1 waiting, 1 changes requested, 1 approved, 1 draft, 1 merged, 1 closed</p>"
            ),
            "{}",
            copy.html
        );
    }

    /// The copy of your ungrouped PRs has no heading of its own, only one
    /// to put before it among others, and a group with no quotes carries
    /// typed bullets for the company of one that has them. The script does
    /// the joining (`slackText` in `app.js`), which no test runs: this puts
    /// the parts together by hand, as it's meant to, and reads them back.
    #[test]
    fn the_parts_of_a_joint_copy_paste_back_when_put_together() {
        let emoji = SlackEmoji::default();
        let zone = |stacks| Block {
            repo: repo("sanic/zone"),
            stacks,
        };
        let pr = |n, title| line("sanic/zone", n, title, CopyState::Waiting);
        let stacked = render(
            "spin dash",
            LabelKind::Mine,
            &[zone(vec![vec![pr(2, "Part 2"), pr(1, "Part 1")]])],
            &emoji,
        );
        assert_eq!(stacked.typed, None);
        let loose = render_loose(&[zone(vec![vec![pr(3, "Rings")]])], &emoji);
        assert_eq!(loose.head_plain, "Other: 1 waiting\n");
        assert_eq!(loose.head_html, "<p><b>Other</b>: 1 waiting</p>");
        assert!(loose.copy.plain.starts_with("sanic/zone\n"), "{loose:?}");
        assert!(loose.copy.html.contains("<ul><li>"), "{loose:?}");
        let typed = loose.copy.typed.unwrap();
        assert!(!typed.contains("<ul>"), "{typed}");
        assert!(typed.contains("<p>\u{2022} "), "{typed}");

        let plain = [stacked.plain, loose.head_plain + &loose.copy.plain].join("\n");
        let html = [stacked.html, loose.head_html + &typed].join("<br>");
        for (text, html) in [(&*plain, None), ("", Some(&*html))] {
            let paste = crate::intake::read_paste(text, html).unwrap();
            let got: Vec<u32> = paste.prs.iter().map(|key| key.number).collect();
            assert_eq!(got, [2, 1, 3], "{text}{html:?}");
        }
    }
}
