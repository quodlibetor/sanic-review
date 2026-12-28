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

    use super::*;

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
            let lin = |v: f64| {
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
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

    #[test]
    fn dark_bar_neighbours_are_told_apart() {
        // The filled segments that come one after the other in a group's bar,
        // by lightness, so not by hue alone. Those that only meet when the
        // ones between them have no PRs may differ by hue.
        for (a, b) in [
            ("--bar-answer-bg", "--bar-held-bg"),
            ("--bar-held-bg", "--bar-post-bg"),
            ("--bar-post-bg", "--tag-mergeable-bg"),
        ] {
            let ratio = contrast(themed(a, true), themed(b, true));
            assert!(ratio >= 1.5, "{a} beside {b}: {ratio:.2}");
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

    /// A group on the index is one outlined box round its row and its
    /// members; hover in it tints the box grey and lifts the title bar, a
    /// selection does it in the accent, and both mix the two.
    #[test]
    fn a_group_is_one_box_that_hover_and_selection_in_it_light() {
        assert!(STYLE.contains(
            ".lgroup {\n  border: 1px solid var(--line);\n  border-radius: var(--radius-lg);\n}"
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
