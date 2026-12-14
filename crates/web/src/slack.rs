//! Copy for Slack: a group as a status post in two clipboard flavours.
//! Pure, and reading only name, repo, state, title and URL; titles are untrusted.
//! A review group's PRs read by your review of them, and a group of your
//! own PRs' by their reviewers' decision.

use maud::html;
use sanic_core::{config::SlackEmoji, label::clean_text, pr::PrKey, repo::RepoName};
use sanic_store::{LabelKind, MineState};

/// Where a PR in the copy stands: one emoji each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyState {
    /// Posted, and your stance is approved.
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
    /// Your own PR, in a group of yours, open with no decision standing.
    Waiting,
    /// Your own PR, with changes requested.
    ChangesRequested,
    /// Your own PR, a draft.
    Draft,
}

impl From<MineState> for CopyState {
    fn from(state: MineState) -> Self {
        match state {
            MineState::Draft => Self::Draft,
            MineState::Waiting => Self::Waiting,
            MineState::ChangesRequested => Self::ChangesRequested,
            MineState::Approved => Self::Approved,
            MineState::Merged => Self::Merged,
            MineState::Closed => Self::Closed,
        }
    }
}

impl CopyState {
    fn emoji(self, emoji: &SlackEmoji) -> &str {
        match self {
            Self::Approved => &emoji.approved,
            Self::Commented => &emoji.commented,
            Self::Drafted => &emoji.drafted,
            Self::InReview => &emoji.in_review,
            Self::Left => &emoji.left,
            Self::Merged => &emoji.merged,
            Self::Closed => &emoji.closed,
            Self::Yours => "",
            Self::Waiting => &emoji.waiting,
            Self::ChangesRequested => &emoji.changes_requested,
            Self::Draft => &emoji.draft,
        }
    }
}

/// One PR of the copy.
#[derive(Debug, Clone)]
pub(crate) struct Line {
    pub key: PrKey,
    /// As stored: untrusted.
    pub title: String,
    pub state: CopyState,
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
    /// The PRs whose titles defanging changed.
    pub defanged: Vec<PrKey>,
    /// The group's name was changed by defanging.
    pub name_defanged: bool,
}

/// The legend of a group of `kind`: each state's shortcode and the words
/// for it, in the order the copy's table lists them.
pub(crate) fn legend(emoji: &SlackEmoji, kind: LabelKind) -> Vec<(&str, &'static str)> {
    match kind {
        LabelKind::Review => vec![
            (&emoji.approved, "posted, your stance approved"),
            (&emoji.commented, "posted, commented or changes requested"),
            (&emoji.drafted, "drafted"),
            (&emoji.in_review, "running, queued or held"),
            (&emoji.left, "left"),
            (&emoji.merged, "merged"),
            (&emoji.closed, "closed"),
        ],
        LabelKind::Mine => vec![
            (&emoji.waiting, "waiting for review"),
            (&emoji.changes_requested, "changes requested"),
            (&emoji.approved, "approved"),
            (&emoji.draft, "draft"),
            (&emoji.merged, "merged"),
            (&emoji.closed, "closed"),
        ],
    }
}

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
    let (name, name_defanged) = safe(name);
    let name = if name.is_empty() {
        NAMELESS.to_owned()
    } else {
        name
    };
    let blocks: Vec<Shown> = blocks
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
        .collect();
    let heading = heading(&blocks, kind);

    let mut defanged = Vec::new();
    let mut plain = String::new();
    plain.push_str(&name);
    if let Some(counts) = &heading {
        plain.push_str(": ");
        plain.push_str(counts);
    }
    plain.push('\n');
    let mut markup = html! {
        p { b { (name) } @if let Some(counts) = &heading { ": " (counts) } }
    }
    .into_string();
    for (n, block) in blocks.iter().enumerate() {
        if n > 0 {
            plain.push('\n');
        }
        plain.push_str(&block.repo.to_string());
        plain.push('\n');
        markup.push_str(&html! { p { i { (block.repo) } } }.into_string());
        for (i, stack) in block.stacks.iter().enumerate() {
            if i > 0 {
                plain.push('\n');
            }
            let mut items = Vec::new();
            for line in stack {
                let (title, changed) = safe(&line.title);
                if changed {
                    defanged.push(line.key.clone());
                }
                let shortcode = line.state.emoji(emoji);
                let url = line.key.url();
                // A line is `<emoji> <title> <url>`; with no title the URL
                // is also the link's text.
                plain.push_str(shortcode);
                plain.push(' ');
                if !title.is_empty() {
                    plain.push_str(&title);
                    plain.push(' ');
                }
                plain.push_str(&url);
                plain.push('\n');
                let text = if title.is_empty() { url.clone() } else { title };
                items.push((shortcode, url, text));
            }
            markup.push_str(
                &html! {
                    ul {
                        @for (shortcode, url, text) in &items {
                            li { (shortcode) " " a href=(url) { (text) } }
                        }
                    }
                }
                .into_string(),
            );
        }
    }
    SlackCopy {
        plain,
        html: markup,
        defanged,
        name_defanged,
    }
}

/// "3 posted, 1 drafted, 3 in review, 2 left" over every line, leaving out
/// zero counts; `None` when all four are zero. A group of your PRs says
/// "2 waiting, 1 changes requested, 1 approved, 1 draft" instead.
fn heading(blocks: &[Shown], kind: LabelKind) -> Option<String> {
    let lines = || blocks.iter().flat_map(|b| &b.stacks).flatten();
    let count = |want: &[CopyState]| lines().filter(|l| want.contains(&l.state)).count();
    let counts = match kind {
        LabelKind::Review => [
            (
                count(&[CopyState::Approved, CopyState::Commented]),
                "posted",
            ),
            (count(&[CopyState::Drafted]), "drafted"),
            (count(&[CopyState::InReview]), "in review"),
            (count(&[CopyState::Left]), "left"),
        ],
        LabelKind::Mine => [
            (count(&[CopyState::Waiting]), "waiting"),
            (count(&[CopyState::ChangesRequested]), "changes requested"),
            (count(&[CopyState::Approved]), "approved"),
            (count(&[CopyState::Draft]), "draft"),
        ],
    };
    let parts: Vec<String> = counts
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, word)| format!("{n} {word}"))
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// `text` made safe to paste, and whether defanging changed it: line breaks
/// and tabs made spaces, other control and bidi characters stripped,
/// whitespace collapsed, and Slack's broadcast mentions defanged.
fn safe(text: &str) -> (String, bool) {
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
    let clean = collapse(&clean_text(&spaced));
    let mut now = clean.clone();
    // A pass can leave a mention behind (`@@here`, `<!<!here>>`), so go on
    // until one changes nothing; each pass that does shortens the text.
    loop {
        let next = defang_pass(&now);
        if next == now {
            break;
        }
        now = next;
    }
    let now = collapse(&now);
    let changed = now != clean;
    (now, changed)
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
SANIC-3368: 3 posted, 1 drafted, 3 in review, 2 left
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
            "<p><b>SANIC-3368</b>: 3 posted, 1 drafted, 3 in review, 2 left</p>",
            "<p><i>sanic-hq/ring-utils</i></p>",
            "<ul>",
            r#"<li>:eyes: <a href="https://github.com/sanic-hq/ring-utils/pull/2512">feat(SANIC-3368): wait for the ring count and emerald copies on 6 new zones</a></li>"#,
            r#"<li>:eyes: <a href="https://github.com/sanic-hq/ring-utils/pull/2511">feat(SANIC-3368): run the ring count and emerald copies for 6 new zones</a></li>"#,
            r#"<li>:memo: <a href="https://github.com/sanic-hq/ring-utils/pull/2510">feat(SANIC-3368): wait for the emerald copy on 5 bonus-stage-only zone</a></li>"#,
            r#"<li>:white_check_mark: <a href="https://github.com/sanic-hq/ring-utils/pull/2509">feat(SANIC-3368): run the emerald copy for 5 bonus-stage-only zones</a></li>"#,
            "</ul>",
            "<p><i>sanic-hq/ring-platform</i></p>",
            "<ul>",
            r#"<li>:eyes: <a href="https://github.com/sanic-hq/ring-platform/pull/40777">feat(SANIC-3368): page spin-dash latch alerts for 5 new zones</a></li>"#,
            "</ul>",
            "<ul>",
            r#"<li>:merged: <a href="https://github.com/sanic-hq/ring-platform/pull/40711">feat(SANIC-3617): Page spin-dash latch alerts for CHILI DOG on zone1</a></li>"#,
            "</ul>",
            "<p><i>sanic-hq/ring-api</i></p>",
            "<ul>",
            r#"<li>:speech_balloon: <a href="https://github.com/sanic-hq/ring-api/pull/310">feat(SANIC-3368): expose the zone list</a></li>"#,
            "</ul>",
            "<ul>",
            r#"<li>:speech_balloon: <a href="https://github.com/sanic-hq/ring-api/pull/311">feat(SANIC-3368): paginate it</a></li>"#,
            "</ul>",
            "<ul>",
            r#"<li>:hourglass: <a href="https://github.com/sanic-hq/ring-api/pull/312">feat(SANIC-3368): document it</a></li>"#,
            "</ul>",
            "<ul>",
            r#"<li>:hourglass: <a href="https://github.com/sanic-hq/ring-api/pull/313">feat(SANIC-3368): drop the old route</a></li>"#,
            "</ul>",
        );
        assert_eq!(copy.html, html);
        for mine in ["my own", "/mine", "2540", "api/pull/314", "mine/pull"] {
            assert!(!copy.plain.contains(mine), "{mine}");
            assert!(!copy.html.contains(mine), "{mine}");
        }
        assert!(copy.defanged.is_empty());
        assert!(!copy.name_defanged);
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
        assert_eq!(copy.html.matches("<ul>").count(), 3);
    }

    #[test]
    fn slack_copy_heading_leaves_out_zero_counts_and_all_zero_ones() {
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
            copy.plain.starts_with("Done\no/a\n:merged: m "),
            "{}",
            copy.plain
        );
        assert!(copy.plain.contains(":no_entry_sign: c "), "{}", copy.plain);
        assert!(copy.html.starts_with("<p><b>Done</b></p>"), "{}", copy.html);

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
        assert!(copy.defanged.is_empty());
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
        assert!(copy.defanged.is_empty());
        let named = render("Two\nwords", LabelKind::Review, &[], &SlackEmoji::default());
        assert_eq!(named.plain, "Two words\n");
        assert!(!named.name_defanged);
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
            let (safe, _) = safe(&text);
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
                    .starts_with("Group: 3 posted, 1 drafted, 3 in review, 2 left\n"),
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
        assert!(render("<!>", LabelKind::Review, &[], &SlackEmoji::default()).name_defanged);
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
            assert_eq!(copy.defanged, vec![key("o/r", 1)], "{title}");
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
    fn slack_copy_lists_only_the_prs_defanging_changed() {
        let blocks = [Block {
            repo: repo("o/r"),
            stacks: vec![
                vec![line("o/r", 1, "clean title", CopyState::Left)],
                vec![line("o/r", 2, "@here look", CopyState::Left)],
                vec![line("o/r", 3, "tidy\u{200b} up", CopyState::Left)],
            ],
        }];
        let copy = render("g", LabelKind::Review, &blocks, &SlackEmoji::default());
        // Stripping alone isn't defanging.
        assert_eq!(copy.defanged, vec![key("o/r", 2)]);
        assert!(!copy.name_defanged);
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
        assert!(copy.name_defanged);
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
        assert!(copy.html.contains("<li>:tada: <a"));
        assert_eq!(
            legend(&emoji, LabelKind::Review)[3],
            (":+1:", "running, queued or held")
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
spin dash: 1 waiting, 1 changes requested, 1 approved, 1 draft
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
                "<p><b>spin dash</b>: 1 waiting, 1 changes requested, 1 approved, 1 draft</p>"
            ),
            "{}",
            copy.html
        );
        let emoji = SlackEmoji::default();
        let legend = legend(&emoji, LabelKind::Mine);
        assert_eq!(
            legend[0],
            (":hourglass_flowing_sand:", "waiting for review")
        );
        assert_eq!(legend.len(), 6);
    }
}
