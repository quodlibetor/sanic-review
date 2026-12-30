//! Scripts, styles, the icon and the emoji font, embedded in the binary.

use axum::{
    extract::Path,
    http::{StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};

const HTMX: &str = include_str!("../assets/htmx.min.js");
const APP: &str = include_str!("../assets/app.js");
const STYLE: &str = include_str!("../assets/style.css");
const SYNTAX: &str = include_str!("../assets/syntax.css");
const FAVICON: &str = include_str!("../assets/favicon.svg");
const TWEMOJI: &[u8] = include_bytes!("../assets/twemoji.woff2");

pub async fn asset(Path(file): Path<String>) -> Response {
    let (body, kind): (&[u8], _) = match file.as_str() {
        "htmx.min.js" => (HTMX.as_bytes(), "text/javascript"),
        "app.js" => (APP.as_bytes(), "text/javascript"),
        "style.css" => (STYLE.as_bytes(), "text/css"),
        "syntax.css" => (SYNTAX.as_bytes(), "text/css"),
        "favicon.svg" => (FAVICON.as_bytes(), "image/svg+xml"),
        "twemoji.woff2" => (TWEMOJI, "font/woff2"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

/// Where browsers look for the icon of a response that doesn't name one,
/// such as a plain-text error. Temporary, since a browser would keep a
/// permanent redirect for whatever serves on this port next.
pub async fn favicon_ico() -> Redirect {
    Redirect::temporary("/assets/favicon.svg")
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs, path::Path};

    use sanic_store::LabelKind;

    use super::*;
    use crate::labels::segments;

    /// The code points in `emoji.txt`, which the font was subset to.
    fn covered() -> BTreeSet<char> {
        include_str!("../assets/emoji.txt")
            .lines()
            .map(|line| line.split('#').next().unwrap().trim())
            .filter(|line| !line.is_empty())
            .map(|point| {
                let hex = point.strip_prefix("U+").unwrap();
                char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap()
            })
            .collect()
    }

    #[test]
    fn the_font_covers_the_emoji_the_markup_uses() {
        // Symbols below these, such as ✓, are drawn by the text fonts.
        let emoji =
            |text: &str| -> BTreeSet<char> { text.chars().filter(|&c| c >= '\u{1F000}').collect() };
        // The markup, not the tests' fixtures.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut used = emoji(APP);
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
                used.extend(emoji(&fs::read_to_string(&path).unwrap()));
            }
        }
        assert_eq!(
            used,
            covered(),
            "emoji.txt should list the markup's emoji: update it and style.css's \
             unicode-range, then run `mise run emoji-font`"
        );
    }

    #[test]
    fn the_font_is_only_for_its_emoji() {
        let range = STYLE
            .lines()
            .find_map(|line| line.trim().strip_prefix("unicode-range: "))
            .unwrap();
        let points = covered()
            .iter()
            .map(|&c| format!("U+{:X}", u32::from(c)))
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(range, format!("{points};"));
    }

    /// The hex colour `--name` is set to in `:root`.
    fn token(name: &str) -> [f64; 3] {
        let decl = format!("{name}: #");
        let at = STYLE
            .find(&decl)
            .unwrap_or_else(|| panic!("style.css has no {name}"))
            + decl.len();
        rgb(&STYLE[at..at + 6])
    }

    fn rgb(hex: &str) -> [f64; 3] {
        let channel = |i: usize| f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap()) / 255.0;
        [channel(0), channel(2), channel(4)]
    }

    /// WCAG 2 contrast ratio.
    fn contrast(a: [f64; 3], b: [f64; 3]) -> f64 {
        let luminance = |c: [f64; 3]| {
            let [r, g, b] = linear(c);
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        let (hi, lo) = (
            luminance(a).max(luminance(b)),
            luminance(a).min(luminance(b)),
        );
        (hi + 0.05) / (lo + 0.05)
    }

    /// The text of each `@media (prefers-color-scheme: dark)` block.
    fn dark_blocks(css: &str) -> Vec<&str> {
        let head = "@media (prefers-color-scheme: dark)";
        css.match_indices(head)
            .map(|(at, _)| {
                let open = at + css[at..].find('{').unwrap();
                let mut depth = 0;
                for (i, c) in css[open..].char_indices() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                return &css[open..=open + i];
                            }
                        }
                        _ => {}
                    }
                }
                panic!("unclosed {head} block");
            })
            .collect()
    }

    #[test]
    fn code_panels_keep_contrast() {
        let syntax: Vec<(&str, [f64; 3])> = SYNTAX
            .match_indices('#')
            .map(|(at, _)| (&SYNTAX[at..at + 7], rgb(&SYNTAX[at + 1..at + 7])))
            .collect();
        assert!(syntax.len() >= 5, "syntax.css has too few colours");
        let mut low = Vec::new();
        let mut check = |what: &str, fg: [f64; 3], bg: &str, min: f64| {
            let ratio = contrast(fg, token(bg));
            if ratio < min {
                low.push(format!("{what} on {bg}: {ratio:.2} < {min}"));
            }
        };
        let rows = [
            "--code-bg",
            "--code-add",
            "--code-del",
            "--code-target",
            "--code-hunk",
        ];
        for bg in rows {
            check("--code-fg", token("--code-fg"), bg, 4.5);
            for (hex, colour) in &syntax {
                check(hex, *colour, bg, 4.5);
            }
        }
        for bg in ["--code-bg", "--code-target", "--code-hunk"] {
            check("--code-ln", token("--code-ln"), bg, 4.5);
        }
        check(
            "--code-hunk-fg",
            token("--code-hunk-fg"),
            "--code-hunk",
            4.5,
        );
        for bg in ["--code-add", "--code-add-gutter", "--code-target"] {
            check("--code-add-ln", token("--code-add-ln"), bg, 4.5);
        }
        for bg in ["--code-del", "--code-del-gutter", "--code-target"] {
            check("--code-del-ln", token("--code-del-ln"), bg, 4.5);
        }
        for name in ["--code-ok", "--code-bad", "--code-held"] {
            check(name, token(name), "--code-bg", 4.5);
            check(name, token(name), "--code-none", 4.5);
        }
        check("--code-marker", token("--code-marker"), "--code-none", 4.5);
        check("--code-marker", token("--code-marker"), "--code-hunk", 4.5);
        check(
            "--code-marker",
            token("--code-marker"),
            "--code-target",
            3.0,
        );
        assert!(low.is_empty(), "too little contrast:\n{}", low.join("\n"));
    }

    /// What `name` is set to in `text`, a stylesheet's declarations.
    fn declared<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        let head = format!("{name}:");
        text.lines()
            .rev()
            .find_map(|line| line.trim().strip_prefix(&head))
            .map(|value| value.trim().trim_end_matches(';').trim())
    }

    /// The colour `name` has in the light `:root`, or with `dark` in the dark
    /// blocks over it, following `var(--x)` through to a hex value.
    fn themed(name: &str, dark: bool) -> [f64; 3] {
        let first_dark = STYLE.find("@media (prefers-color-scheme: dark)").unwrap();
        let light = &STYLE[..first_dark];
        let blocks = dark_blocks(STYLE);
        let mut value = None;
        if dark {
            value = blocks.iter().rev().find_map(|block| declared(block, name));
        }
        let value = value
            .or_else(|| declared(light, name))
            .unwrap_or_else(|| panic!("style.css sets no {name}"));
        match value.strip_prefix("var(").and_then(|v| v.strip_suffix(')')) {
            Some(other) => themed(other, dark),
            None => rgb(value
                .strip_prefix('#')
                .unwrap_or_else(|| panic!("{name}: {value}"))),
        }
    }

    #[test]
    fn tags_and_state_words_keep_contrast() {
        // A tag's text on its own fill.
        let filled = [
            "need",
            "bad",
            "safety",
            "held",
            "run",
            "good",
            "asked",
            "mergeable",
            "merged",
            "closed",
        ];
        let mut pairs: Vec<(String, String)> = filled
            .iter()
            .map(|tone| (format!("--tag-{tone}-fg"), format!("--tag-{tone}-bg")))
            .collect();
        // A tag with no fill, and a state's words, on every surface a row or
        // a card has: the page, a card, a hovered row and a selected one.
        let words = [
            "--tag-wait-fg",
            "--tag-done-fg",
            "--tag-safety-fg",
            "--fg",
            "--fg-2",
            "--dim",
            "--accent",
            "--ok",
            "--mergeable",
            "--bad",
            "--held",
            "--run-fg",
            // A preferred author's name.
            "--gold-fg",
        ];
        for word in words {
            for surface in ["--bg", "--card", "--raise", "--select"] {
                pairs.push((word.to_owned(), surface.to_owned()));
            }
        }
        // A banner's words and shape on its tint.
        for tone in ["bad", "safety", "held", "run"] {
            pairs.push(("--fg".to_owned(), format!("--tag-{tone}-bg")));
        }
        pairs.push(("--bad".to_owned(), "--bad-bg".to_owned()));
        pairs.push(("--gold-fg".to_owned(), "--gold-bg".to_owned()));
        let mut low = Vec::new();
        for dark in [false, true] {
            for (fg, bg) in &pairs {
                let ratio = contrast(themed(fg, dark), themed(bg, dark));
                if ratio < 4.5 {
                    let theme = if dark { "dark" } else { "light" };
                    low.push(format!("{fg} on {bg}, {theme}: {ratio:.2} < 4.5"));
                }
            }
        }
        assert!(low.is_empty(), "too little contrast:\n{}", low.join("\n"));
    }

    #[test]
    fn the_refresh_buttons_arrow_is_seen_on_it() {
        assert!(STYLE.contains("\n.rn-arrow {\n  color: var(--run-fg);\n}"));
        // Resting and hovered.
        for face in ["--top-field", "--top-field-line"] {
            for dark in [false, true] {
                let ratio = contrast(themed("--top-accent", dark), themed(face, dark));
                assert!(ratio >= 3.0, "{face}, dark {dark}: {ratio:.2}");
            }
        }
    }

    /// The ring has a bold title beside it, so it's held to what a bar's
    /// segments are.
    #[test]
    fn the_gold_ring_is_seen_wherever_a_row_or_a_count_has_it() {
        for dark in [false, true] {
            for face in ["--bg", "--card"] {
                let ratio = contrast(themed("--gold", dark), themed(face, dark));
                assert!(ratio >= 2.0, "{face}, dark {dark}: {ratio:.2}");
            }
        }
    }

    /// The approval of a PR with questions is in its chip's ring alone.
    #[test]
    fn an_approval_with_questions_has_a_green_ring_seen_on_a_card() {
        let ring = ".stag.t-asked::before { border-color: var(--tag-asked-mark); }";
        let at = STYLE.find(ring).unwrap();
        // The ring's own border comes later, and must leave its colour be.
        assert!(STYLE[at..].contains("\n.s-ring::before {"));
        for dark in [false, true] {
            let mark = themed("--tag-asked-mark", dark);
            assert!(mark[1] > mark[0] && mark[1] > mark[2], "dark {dark}");
            let ratio = contrast(mark, themed("--tag-asked-bg", dark));
            assert!(ratio >= 3.0, "dark {dark}: {ratio:.2}");
            assert_eq!(themed("--tag-asked-bg", dark), themed("--card", dark));
        }
    }

    /// Every tone a tag can have is drawn.
    #[test]
    fn every_tone_has_its_colours() {
        use crate::status::Tone;
        for tone in [
            Tone::Need,
            Tone::Bad,
            Tone::Safety,
            Tone::Held,
            Tone::Run,
            Tone::Good,
            Tone::Asked,
            Tone::Mergeable,
            Tone::Wait,
            Tone::Merged,
            Tone::Closed,
            Tone::Done,
        ] {
            let class = tone.class();
            assert!(STYLE.contains(&format!("\n.stag.{class} {{")), "{class}");
        }
    }

    /// `c` in linear light.
    fn linear(c: [f64; 3]) -> [f64; 3] {
        c.map(|v| {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        })
    }

    fn times(m: [[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
        m.map(|row| row.iter().zip(v).map(|(a, b)| a * b).sum())
    }

    /// How far apart two colours look, as `OKLab`'s distance times 100, to an
    /// eye that sees them through `sight`.
    fn apart(a: [f64; 3], b: [f64; 3], sight: [[f64; 3]; 3]) -> f64 {
        let lab = |c| {
            let seen = times(sight, linear(c)).map(|v| v.clamp(0.0, 1.0));
            let cones = times(
                [
                    [0.412_221_470_8, 0.536_332_536_3, 0.051_445_992_9],
                    [0.211_903_498_2, 0.680_699_545_1, 0.107_396_956_6],
                    [0.088_302_461_9, 0.281_718_837_6, 0.629_978_700_5],
                ],
                seen,
            );
            times(
                [
                    [0.210_454_255_3, 0.793_617_785, -0.004_072_046_8],
                    [1.977_998_495_1, -2.428_592_205, 0.450_593_709_9],
                    [0.025_904_037_1, 0.782_771_766_2, -0.808_675_766],
                ],
                cones.map(f64::cbrt),
            )
        };
        let sum: f64 = lab(a)
            .iter()
            .zip(lab(b))
            .map(|(a, b)| (a - b).powi(2))
            .sum();
        100.0 * sum.sqrt()
    }

    const FULL: [[f64; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    /// Red-green colour blindness of both kinds, at its fullest (Machado et
    /// al., 2009).
    const RED_GREEN: [[[f64; 3]; 3]; 2] = [
        [
            [0.152_286, 1.052_583, -0.204_868],
            [0.114_503, 0.786_281, 0.099_216],
            [-0.003_882, -0.048_116, 1.051_998],
        ],
        [
            [0.367_322, 0.860_646, -0.227_968],
            [0.280_085, 0.672_501, 0.047_413],
            [-0.011_820, 0.042_940, 0.968_881],
        ],
    ];

    /// The colours of the full segments of a group of `kind`. Any two of them
    /// can touch, as those between them may have no PRs.
    fn bar_pairs(kind: LabelKind) -> Vec<(String, String)> {
        let fills: Vec<String> = segments(kind)
            .iter()
            .filter(|s| s.is_filled())
            .map(|s| format!("--bar-{}", s.class))
            .collect();
        let mut pairs = Vec::new();
        for (i, a) in fills.iter().enumerate() {
            pairs.extend(fills[i + 1..].iter().map(|b| (a.clone(), b.clone())));
        }
        pairs
    }

    #[test]
    fn every_segment_has_its_look() {
        for kind in [LabelKind::Review, LabelKind::Mine] {
            for segment in segments(kind) {
                let class = segment.class;
                assert!(
                    [" {", ","]
                        .iter()
                        .any(|end| STYLE.contains(&format!("\n.lb-{class}{end}"))),
                    "{class}"
                );
            }
        }
    }

    #[test]
    fn a_bars_segments_are_told_apart_wherever_they_touch() {
        let mut close = Vec::new();
        for (kind, dark) in [
            (LabelKind::Review, false),
            (LabelKind::Review, true),
            (LabelKind::Mine, false),
            (LabelKind::Mine, true),
        ] {
            for (a, b) in bar_pairs(kind) {
                let (x, y) = (themed(&a, dark), themed(&b, dark));
                let full = apart(x, y, FULL);
                let red_green = RED_GREEN
                    .map(|sight| apart(x, y, sight))
                    .into_iter()
                    .fold(f64::INFINITY, f64::min);
                // The gap between two segments and the counts in words carry
                // what's left to a colour-blind eye.
                if full < 12.0 || red_green < 6.0 {
                    close.push(format!(
                        "{a} beside {b}, dark {dark}: {full:.1}, {red_green:.1}"
                    ));
                }
            }
        }
        assert!(close.is_empty(), "too alike:\n{}", close.join("\n"));
    }

    #[test]
    fn a_dark_bars_middle_colours_differ_in_lightness() {
        // The fills that aren't near white or full, which hue alone would
        // part. Held and closed are the pair left to hue.
        for (a, b) in [
            ("--bar-run", "--bar-held"),
            ("--bar-run", "--bar-good"),
            ("--bar-run", "--bar-closed"),
            ("--bar-held", "--bar-good"),
            ("--bar-closed", "--bar-good"),
            ("--bar-good", "--bar-mergeable"),
        ] {
            let ratio = contrast(themed(a, true), themed(b, true));
            assert!(ratio >= 1.5, "{a} beside {b}: {ratio:.2}");
        }
    }

    #[test]
    fn a_bars_segments_stand_out_from_the_page() {
        for kind in [LabelKind::Review, LabelKind::Mine] {
            for segment in segments(kind).iter().filter(|s| s.is_filled()) {
                let fill = format!("--bar-{}", segment.class);
                for dark in [false, true] {
                    for surface in ["--bg", "--card"] {
                        let ratio = contrast(themed(&fill, dark), themed(surface, dark));
                        assert!(ratio >= 2.0, "{fill} on {surface}, dark {dark}: {ratio:.2}");
                    }
                }
            }
        }
    }

    /// One rule draws every tag, so a tone's own border colour isn't lost to
    /// a later one.
    #[test]
    fn a_tag_is_drawn_by_one_rule() {
        assert_eq!(STYLE.matches("\n.stag {").count(), 1);
    }

    #[test]
    fn code_panels_are_the_same_in_both_themes() {
        for block in dark_blocks(STYLE) {
            assert!(!block.contains("--code-"), "{block}");
        }
        assert!(!SYNTAX.contains("@media"));
        assert!(
            !dark_blocks(STYLE).is_empty(),
            "the dark block went missing"
        );
    }

    /// A row action's keycap shows only on the selected row, where its key
    /// works, in every list with rows: the index, a group page, the queue,
    /// and the PR page's draft cards.
    #[test]
    fn row_action_keys_show_only_on_the_selected_row() {
        assert!(STYLE.contains("[data-row]:not(.selected) > .a .rk {\n  display: none;\n}"));
        // So do a draft card's buttons, on the PR page.
        assert!(STYLE.contains(".draft:not(.selected) .rk {\n  display: none;\n}"));
    }

    #[test]
    fn a_title_is_bold_only_when_its_row_wants_you() {
        assert!(STYLE.contains(".ib > .t.wants a,\n.ib.grow > .t a {\n  font-weight: 600;\n}"));
        assert!(STYLE.contains(
            ".ib > .t a {\n  color: var(--fg);\n  text-decoration: none;\n  font-size: var(--text-body);\n}"
        ));
    }

    #[test]
    fn a_page_that_posts_a_review_is_titled_as_the_others_are() {
        // It's in a part of its own, which rereads itself.
        assert!(STYLE.contains("#submitpreview > h1,\n"));
    }

    #[test]
    fn a_page_of_drafts_has_one_solid_accept() {
        assert!(STYLE.contains(
            ".dc:not(.selected) .btn.accept {\n  background: var(--card);\n  color: var(--accent);\n}"
        ));
        for dark in [false, true] {
            let ratio = contrast(themed("--on-accent", dark), themed("--accent", dark));
            assert!(ratio >= 4.5, "dark {dark}: {ratio:.2}");
        }
    }

    #[test]
    fn the_top_bars_add_buttons_are_only_hidden_from_view() {
        let at = STYLE
            .find(".topbar #review-any:not(:focus-within, ")
            .unwrap();
        let rule = &STYLE[at..at + STYLE[at..].find('}').unwrap()];
        assert!(rule.contains("clip-path: inset(50%)"), "{rule}");
        // Either would take them out of Tab's reach.
        assert!(!rule.contains("display: none"), "{rule}");
        assert!(!rule.contains("visibility"), "{rule}");
    }

    #[test]
    fn your_review_stays_over_the_drafts_on_a_narrow_window() {
        // The sidebar's box goes, or its first section would stick only
        // within it, at the page's end.
        assert!(STYLE.contains("  .prside {\n    display: contents;\n  }"));
        assert!(STYLE.contains(
            "  .sidesec:has(> .yourreview) {\n    position: sticky;\n    top: 0;\n    z-index: 5;\n    order: -1;"
        ));
        // Never the verdict or its button, whatever else the line leaves out.
        for narrow in STYLE.split("@media (max-width: 1000px) {").skip(1) {
            let narrow = narrow.split("\n}").next().unwrap();
            for part in [".verdict", "#preview", ".tally", "#accept-all"] {
                let hidden = format!(".sidesec > .yourreview {part} {{\n    display: none");
                assert!(!narrow.contains(&hidden), "{part}");
            }
        }
        // Over the files as over the drafts, the verdicts wrap whole.
        assert!(STYLE.contains(
            "  :is(.sidesec > .yourreview, .yourreview.compact) .verdict {\n    flex-flow: row wrap;"
        ));
    }

    #[test]
    fn a_groups_members_keep_the_lists_columns() {
        // They set their rows, never the columns.
        for rule in STYLE.split("\n}").filter(|rule| rule.contains(".ib.gm {")) {
            assert!(!rule.contains("grid-template-columns"), "{rule}");
        }
    }

    /// A held row's actions stay in the page while they're hidden, so in a
    /// tinted group a background of theirs would show as a box.
    #[test]
    fn a_held_rows_hidden_actions_have_no_background_in_a_group() {
        assert!(STYLE.contains(
            ".lmembers .ib:not(:hover, .hov, .selected):is(:focus-within, :not([data-status=\"held\"])) > .a {\n  background: var(--card);"
        ));
        assert!(!STYLE.contains(".lmembers .ib:not(:hover, .hov, .selected) > .a {"));
    }

    /// A group row's actions cover its bar and counts in the accent's tint,
    /// a stronger one where a selection already tints the row, and their
    /// words read on both.
    #[test]
    fn a_group_rows_actions_stand_out_over_its_bar() {
        let strip = &STYLE[STYLE.find(".ib.grow > .a {\n").unwrap()..];
        let strip = &strip[..strip.find('}').unwrap()];
        for rule in [
            "grid-area: 1 / bar / 2 / c;",
            "background: var(--select);",
            // Between the actions the mouse reaches the bar.
            "pointer-events: none;",
        ] {
            assert!(strip.contains(rule), "{rule}: {strip}");
        }
        // No wider than its actions, so the rest of the bar shows.
        assert!(strip.contains("width: max-content;") && !strip.contains("min-width"));
        // A click's selection or focus doesn't hold them there.
        assert!(STYLE.contains(
            ".ib.grow:is(.clicked, :not(.selected)):not(:hover, .hov, :has(:focus-visible), :has(> .a > details.more[open])) > .a {\n    visibility: hidden;"
        ));
        assert!(STYLE.contains(
            ".ib.grow.selected > .a {\n  background: color-mix(in srgb, var(--sel) 70%, var(--select));\n}"
        ));
        assert!(
            STYLE.contains(
                ".ib.grow:has(> .a > details.more[open]) > .a {\n  visibility: visible;\n}"
            )
        );
        for dark in [false, true] {
            let (select, sel) = (themed("--select", dark), themed("--sel", dark));
            let ratio = contrast(themed("--accent", dark), select);
            assert!(ratio >= 4.5, "dark {dark}: {ratio:.2}");
            let mixed = [0, 1, 2].map(|i| 0.7 * sel[i] + 0.3 * select[i]);
            let ratio = contrast(themed("--accent-hover", dark), mixed);
            assert!(ratio >= 4.5, "dark {dark}, selected: {ratio:.2}");
        }
    }

    /// A group on the index is one outlined box round its row and its
    /// members; hover in it tints the box grey and lifts the title bar, a
    /// selection does it in the accent, and both mix the two.
    #[test]
    fn a_group_is_one_box_that_hover_and_selection_in_it_light() {
        assert!(STYLE.contains(
            ".lgroup {\n  margin-top: var(--space-8);\n  border: 1px solid var(--line);\n  border-radius: var(--radius-lg);\n  background: var(--card);\n}"
        ));
        assert!(STYLE.contains(".lgroup:has(.ib.selected) {\n  border-color: var(--select-line);"));
        assert!(STYLE.contains(".lgroup:has(.ib.selected) > .ib.grow {\n  background: var(--select);\n  box-shadow: var(--lift);\n}"));
        // Hover does it in grey, and hover with selection mixes the two.
        assert!(STYLE.contains(
            ".lgroup:is(:hover, :has(.hov)) > .ib.grow {\n  background: var(--raise);\n  box-shadow: var(--lift);\n}"
        ));
        assert!(STYLE.contains(".lgroup:has(.ib.selected):is(:hover, :has(.hov)) {\n  background: color-mix(in srgb, var(--select) 60%, var(--raise));\n}"));
        assert!(STYLE.contains(".lgroup:has(.ib.selected):is(:hover, :has(.hov)) > .ib.grow {\n  background: color-mix(in srgb, var(--sel) 30%, var(--raise));\n}"));
        let first_dark = STYLE.find("@media (prefers-color-scheme: dark)").unwrap();
        assert!(declared(&STYLE[..first_dark], "--lift").is_some());
        assert!(
            dark_blocks(STYLE)
                .iter()
                .any(|block| declared(block, "--lift").is_some())
        );
    }
}
