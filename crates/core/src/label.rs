//! Names of the local labels that group PRs.

use icu_properties::{
    CodePointSetData,
    props::{EmojiModifier, ExtendedPictographic},
};

/// The most characters a label name has.
pub const MAX_NAME_CHARS: usize = 80;

/// Why [`LabelName::parse`] refused a name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelNameError {
    /// Nothing but whitespace.
    Empty,
    /// More than [`MAX_NAME_CHARS`] characters.
    TooLong,
    /// A control, invisible or text-direction character.
    Forbidden,
}

impl std::fmt::Display for LabelNameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("a label needs a name"),
            Self::TooLong => write!(f, "a label name is at most {MAX_NAME_CHARS} characters"),
            Self::Forbidden => f.write_str(
                "a label name can't hold control, invisible or text-direction characters",
            ),
        }
    }
}

impl std::error::Error for LabelNameError {}

/// A label's name: trimmed, 1 to [`MAX_NAME_CHARS`] characters, with no
/// control, invisible or text-direction characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelName(String);

impl LabelName {
    /// Reads `text` as a name.
    pub fn parse(text: &str) -> Result<Self, LabelNameError> {
        let name = text.trim();
        if name.is_empty() {
            return Err(LabelNameError::Empty);
        }
        if name.chars().any(forbidden) {
            return Err(LabelNameError::Forbidden);
        }
        if name.chars().count() > MAX_NAME_CHARS {
            return Err(LabelNameError::TooLong);
        }
        Ok(Self(name.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// What names are unique by: the name in lowercase.
    #[must_use]
    pub fn key(&self) -> String {
        self.0.to_lowercase()
    }
}

impl std::fmt::Display for LabelName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The most characters a label's source line has.
pub const MAX_SOURCE_CHARS: usize = 120;

/// `text` as a label's source line: stripped of the characters a name
/// refuses, trimmed and cut to [`MAX_SOURCE_CHARS`]. `None` if nothing is left.
#[must_use]
pub fn clean_source(text: &str) -> Option<String> {
    let kept = clean_text(text);
    let kept: String = kept.trim().chars().take(MAX_SOURCE_CHARS).collect();
    let kept = kept.trim_end().to_owned();
    (!kept.is_empty()).then_some(kept)
}

/// `text` without the characters a label name refuses: controls, and every
/// bidi and invisible character.
#[must_use]
pub fn clean_text(text: &str) -> String {
    text.chars().filter(|c| !forbidden(*c)).collect()
}

/// What a command said, for a page or a terminal to show as lines of text:
/// [`clean_text`] but for line breaks and tabs, and without the sequences a
/// terminal acts on. Where one makes a link, its address stays.
#[must_use]
pub fn clean_output(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    skip_control(&mut chars);
                }
                Some(']') => {
                    chars.next();
                    if let Some(link) = system_command(&mut chars) {
                        out.push_str(&clean_text(&link));
                        out.push(' ');
                    }
                }
                Some(' '..='~') => skip_control(&mut chars),
                _ => {}
            },
            '\u{9b}' => skip_control(&mut chars),
            // One that goes back to the start of its line writes over it.
            '\r' if chars.peek() != Some(&'\n') => out.push('\n'),
            '\n' | '\t' => out.push(c),
            c if forbidden(c) => {}
            c => out.push(c),
        }
    }
    out
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Skips the rest of a sequence that ends with a letter or the like.
fn skip_control(chars: &mut Chars<'_>) {
    while chars.next_if(|c| matches!(c, ' '..='?')).is_some() {}
    chars.next_if(|c| matches!(c, '@'..='~'));
}

/// Skips one that ends with a bell or `ESC \`, or its line. The address in it,
/// if it starts a link.
fn system_command(chars: &mut Chars<'_>) -> Option<String> {
    let mut said = String::new();
    while let Some(c) = chars.next_if(|c| !matches!(c, '\u{7}' | '\u{1b}' | '\n')) {
        said.push(c);
    }
    if chars.next_if_eq(&'\u{7}').is_none() && chars.next_if_eq(&'\u{1b}').is_some() {
        chars.next_if_eq(&'\\');
    }
    let (_, link) = said.strip_prefix("8;")?.split_once(';')?;
    (!link.is_empty()).then(|| link.to_owned())
}

/// A PR's title, for wherever it's shown: [`clean_text`], but for the joiners within an
/// emoji, which would come apart into several without them.
#[must_use]
pub fn clean_title(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let kept = |&at: &usize| !forbidden(chars[at]) || joins_emoji(&chars, at);
    (0..chars.len()).filter(kept).map(|at| chars[at]).collect()
}

/// Whether the character `at` a place in `chars` is a joiner within an emoji:
/// after a pictograph, with or without a skin tone or what asks for its emoji
/// form, and before another.
fn joins_emoji(chars: &[char], at: usize) -> bool {
    let after = chars.get(at + 1).copied();
    let styled = |c| c == '\u{fe0f}' || CodePointSetData::new::<EmojiModifier>().contains(c);
    let joins = match chars[..at] {
        [.., before, style] if styled(style) => is_pictograph(before),
        [.., before] => is_pictograph(before),
        [] => false,
    };
    chars[at] == '\u{200d}' && joins && after.is_some_and(is_pictograph)
}

/// Whether `c` is a picture that an emoji can be made of.
fn is_pictograph(c: char) -> bool {
    CodePointSetData::new::<ExtendedPictographic>().contains(c)
}

/// `text` in one line with each character that can't be seen, or that reorders
/// what's around it, seen for what it is: for a path or a branch's name, where
/// one that's left out would make it read as another. An emoji's hidden parts
/// show too, since a name with them isn't the name without.
#[must_use]
pub fn visible_text(text: &str) -> String {
    text.replace(|c| forbidden(c) || blank(c), "\u{fffd}")
}

/// `text` in one line, for a path within text that's posted: line breaks and
/// controls show as in [`visible_text`], and so does whatever [`hides_text`]
/// is about, but an ordinary name with an emoji or a wide space is as it is.
#[must_use]
pub fn visible_line(text: &str) -> String {
    let breaks = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    visible_prose(&text.replace(breaks, "\u{fffd}"))
}

/// Characters besides [`forbidden`]'s that show as nothing or as a space: the
/// rest of Unicode's `Default_Ignorable_Code_Point`, the blank braille pattern,
/// and every line break and space but the ordinary one. Not all of them are
/// wrong in a label's name or a title: emoji and some scripts use them.
fn blank(c: char) -> bool {
    (c.is_whitespace() && c != ' ')
        || matches!(c,
            '\u{034f}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{2800}' | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}' | '\u{ffa0}' | '\u{fff0}'..='\u{fff8}'
            | '\u{e0000}'..='\u{e0fff}')
}

/// Whether text to read, such as a comment, has a character that can't be
/// seen or that reorders what's around it. Unlike a name in [`visible_text`],
/// it may have what ordinary text does: line breaks and every kind of space,
/// what holds an emoji together or picks its form, and the invisible
/// characters that some scripts are spelled with.
#[must_use]
pub fn hides_text(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    (0..chars.len()).any(|at| hidden(&chars, at))
}

/// `text` to read with each character [`hides_text`] is about seen for what
/// it is.
#[must_use]
pub fn visible_prose(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    (0..chars.len())
        .map(|at| {
            if hidden(&chars, at) {
                '\u{fffd}'
            } else {
                chars[at]
            }
        })
        .collect()
}

/// Whether the character `at` a place in `chars` hides there.
fn hidden(chars: &[char], at: usize) -> bool {
    let c = chars[at];
    if !(forbidden(c) || blank(c)) || c.is_whitespace() || is_drawn(c) {
        return false;
    }
    let before = at.checked_sub(1).map(|at| chars[at]);
    let after = chars.get(at + 1).copied();
    let between = |is: fn(char) -> bool| before.is_some_and(is) && after.is_some_and(is);
    match c {
        '\u{200c}' => !between(joins_letters),
        '\u{200d}' => !(between(joins_letters) || joins_emoji(chars, at)),
        '\u{fe0e}'..='\u{fe0f}' => !before.is_some_and(|c| has_emoji_form(c, after)),
        '\u{fe00}'..='\u{fe02}' | '\u{e0100}'..='\u{e01ef}' => !before.is_some_and(is_ideographic),
        '\u{180b}'..='\u{180f}' => !before.is_some_and(|c| matches!(c, '\u{1820}'..='\u{18aa}')),
        '\u{e0020}'..='\u{e007f}' => !in_flag(chars, at),
        _ => true,
    }
}

/// Format characters that are drawn, such as the Arabic number sign.
fn is_drawn(c: char) -> bool {
    matches!(c, '\u{0600}'..='\u{0605}' | '\u{06dd}' | '\u{070f}'
        | '\u{0890}'..='\u{0891}' | '\u{08e2}' | '\u{110bd}' | '\u{110cd}')
}

/// Letters and marks of the scripts that spell words with joiners: Arabic and
/// its neighbours, those of India, Myanmar, Khmer and Mongolian.
fn joins_letters(c: char) -> bool {
    !forbidden(c)
        && !blank(c)
        && matches!(c, '\u{0620}'..='\u{0dff}' | '\u{1000}'..='\u{109f}'
            | '\u{1780}'..='\u{18af}' | '\u{fb50}'..='\u{fdff}' | '\u{fe70}'..='\u{fefc}')
}

/// Whether `c` has both a text and an emoji form, which the character after
/// it may pick. A digit has one only on a key, which `after` that makes of it.
fn has_emoji_form(c: char, after: Option<char>) -> bool {
    match c {
        '0'..='9' | '#' | '*' => after == Some('\u{20e3}'),
        _ => is_pictograph(c),
    }
}

/// Whether `c` is an ideograph, or punctuation set with them, whose variant
/// the character after it may pick.
fn is_ideographic(c: char) -> bool {
    matches!(c, '\u{3001}'..='\u{303f}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}' | '\u{ff01}'..='\u{ff5e}' | '\u{20000}'..='\u{3ffff}')
}

/// Whether the character `at` a place in `chars` is one of those that spell
/// which flag the black flag before them is. Only the flags there are count,
/// since anything else spelled that way can't be seen.
fn in_flag(chars: &[char], at: usize) -> bool {
    ["gbeng", "gbsct", "gbwls"].iter().any(|flag| {
        let tags = || {
            let letters = flag.bytes().map(|b| 0xe_0000 + u32::from(b));
            letters.chain([0xe_007f])
        };
        (at.saturating_sub(tags().count())..at).any(|start| {
            let after = chars[start + 1..].iter().map(|&c| u32::from(c));
            chars[start] == '\u{1f3f4}' && after.take(tags().count()).eq(tags())
        })
    })
}

/// Control characters (Cc) and Unicode's format characters (Cf), which
/// include every bidi control and zero-width or invisible character: they
/// let a name read as something other than what it is.
fn forbidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00ad}' | '\u{0600}'..='\u{0605}' | '\u{061c}' | '\u{06dd}' | '\u{070f}'
            | '\u{0890}'..='\u{0891}' | '\u{08e2}' | '\u{180e}'
            | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}' | '\u{110cd}' | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}' | '\u{e0020}'..='\u{e007f}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_bounded_and_refuse_control_and_bidi() {
        let name = LabelName::parse("  SANIC-3368 \t").unwrap();
        assert_eq!(name.as_str(), "SANIC-3368");
        assert_eq!(name.key(), "sanic-3368");
        assert_eq!(
            LabelName::parse("Spark Rollout").unwrap().key(),
            "spark rollout"
        );

        assert_eq!(LabelName::parse(""), Err(LabelNameError::Empty));
        assert_eq!(LabelName::parse(" \n\t "), Err(LabelNameError::Empty));

        assert!(LabelName::parse(&"a".repeat(MAX_NAME_CHARS)).is_ok());
        assert_eq!(
            LabelName::parse(&"a".repeat(MAX_NAME_CHARS + 1)),
            Err(LabelNameError::TooLong)
        );
        // Characters, not bytes.
        assert!(LabelName::parse(&"é".repeat(MAX_NAME_CHARS)).is_ok());

        for bad in [
            "a\nb",
            "a\u{0}b",
            "a\u{7f}b",
            "a\u{200b}b",
            "a\u{200f}b",
            "a\u{202e}b",
            "a\u{2066}b",
            "a\u{2069}b",
            "a\u{feff}b",
        ] {
            assert_eq!(
                LabelName::parse(bad),
                Err(LabelNameError::Forbidden),
                "{bad:?}"
            );
        }
        assert_eq!(
            clean_source(" Quinn\u{202e}'s post \n").as_deref(),
            Some("Quinn's post")
        );
        assert_eq!(clean_source(" \u{200b} "), None);
        assert_eq!(
            clean_text("feat(SANIC-3368): a\u{202e}b\u{200b}c\nd\te"),
            "feat(SANIC-3368): abcde"
        );
        assert_eq!(clean_text("Fix é 日本 — it's ok"), "Fix é 日本 — it's ok");
        assert_eq!(
            clean_source(&"a".repeat(500)).map(|s| s.chars().count()),
            Some(MAX_SOURCE_CHARS)
        );
        // A trailing bidi mark isn't trimmed away: it's refused.
        assert_eq!(
            LabelName::parse("name\u{200e}"),
            Err(LabelNameError::Forbidden)
        );
    }

    /// Each character of every range, inside a name. (At its ends,
    /// whitespace is trimmed rather than refused.)
    fn refuses_all(ranges: &[(u32, u32)]) {
        for &(from, to) in ranges {
            for code in from..=to {
                let c = char::from_u32(code).unwrap();
                assert_eq!(
                    LabelName::parse(&format!("a{c}b")),
                    Err(LabelNameError::Forbidden),
                    "U+{code:04X}"
                );
                for source in [format!("a{c}b"), format!("{c}ab"), format!("ab{c}")] {
                    assert_eq!(clean_source(&source).as_deref(), Some("ab"), "U+{code:04X}");
                }
            }
        }
    }

    #[test]
    fn a_shown_name_hides_no_character() {
        // Unicode's Default_Ignorable_Code_Point, then blanks and controls.
        let ranges = [
            (0x00ad, 0x00ad),
            (0x034f, 0x034f),
            (0x061c, 0x061c),
            (0x115f, 0x1160),
            (0x17b4, 0x17b5),
            (0x180b, 0x180f),
            (0x200b, 0x200f),
            (0x202a, 0x202e),
            (0x2060, 0x206f),
            (0x3164, 0x3164),
            (0xfe00, 0xfe0f),
            (0xfeff, 0xfeff),
            (0xffa0, 0xffa0),
            (0xfff0, 0xfff8),
            (0x1bca0, 0x1bca3),
            (0x1d173, 0x1d17a),
            (0xe0000, 0xe0fff),
            (0x00, 0x1f),
            (0x7f, 0xa0),
            (0x1680, 0x1680),
            (0x2000, 0x200a),
            (0x2028, 0x2029),
            (0x202f, 0x202f),
            (0x205f, 0x205f),
            (0x2800, 0x2800),
            (0x3000, 0x3000),
        ];
        for code in ranges.into_iter().flat_map(|(from, to)| from..=to) {
            let c = char::from_u32(code).unwrap();
            assert_eq!(
                visible_text(&format!("main{c}")),
                "main\u{fffd}",
                "U+{code:04X}"
            );
        }
        let plain = "src/日本/é ü/한글/a-b_c.md";
        assert_eq!(visible_text(plain), plain);
    }

    #[test]
    fn a_title_keeps_its_emoji_whole() {
        for title in [
            "✨ Add rings",
            "❤\u{fe0f} rings",
            "👩\u{200d}💻 rings",
            "👩🏽\u{200d}💻 rings",
            "🏳\u{fe0f}\u{200d}🌈 rings",
            "🤷\u{200d}♂\u{fe0f} rings",
        ] {
            assert_eq!(clean_title(title), title);
        }
        assert_eq!(
            clean_title("─\u{200d}─ a\u{fe0f}\u{200d}💻"),
            "── a\u{fe0f}💻"
        );
        // A joiner anywhere else, and all else that a name refuses, goes.
        assert_eq!(
            clean_title("\u{200d}a\u{200d}b\u{202e} \u{1b}[2K👩\u{200d}c💻\u{200d}"),
            "ab [2K👩c💻"
        );
    }

    #[test]
    fn text_that_hides_something_is_told_from_text_that_doesnt() {
        for plain in [
            "Fix é 日本 — it's ok\n\tline\r\n",
            "10\u{a0}000 rings\u{202f}!\u{3000}全角",
            "👩🏽\u{200d}💻 ❤\u{fe0f} 🏳\u{fe0f}\u{200d}🌈 1\u{fe0f}\u{20e3} ©\u{fe0f} ☺\u{fe0e}",
            "🏴\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f} rings",
            "می\u{200c}خواهم",
            "क\u{94d}\u{200d}ष",
            "葛\u{e0100}城",
            "ᠠ\u{180b}",
            "שלום, مرحبا, สวัสดี, 안녕하세요",
        ] {
            assert!(!hides_text(plain), "{plain:?}");
            assert_eq!(visible_prose(plain), plain);
        }
        let mut hiding: Vec<String> = [
            0x00ad, 0x034f, 0x061c, 0x115f, 0x1160, 0x17b4, 0x200b, 0x200c, 0x200d, 0x200e, 0x200f,
            0x202e, 0x2060, 0x2064, 0x2066, 0x2800, 0x3164, 0xfe0f, 0xfeff, 0xffa0, 0xe0001,
            0xe0041, 0xe007f, 0xe0100, 0x1b,
        ]
        .map(|code| format!("a{}b", char::from_u32(code).unwrap()))
        .to_vec();
        hiding.extend(
            [
                // Text spelled after a flag, and after the flag's own.
                "🏴\u{e0068}\u{e0069}\u{e007f}",
                "🏴\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}\u{e0068}",
                "❤\u{fe0f}\u{fe0f}",
                // Symbols that no emoji is made of.
                "─\u{200d}─",
                "≤\u{200d}≥",
                "─\u{fe0f}",
                "1\u{fe0f}2",
                "💻\u{200d}─",
                "a\u{fe0f}\u{200d}💻",
                "葛\u{e0100}\u{e0101}",
                "می\u{200c}\u{200c}خ",
            ]
            .map(str::to_owned),
        );
        for text in hiding {
            assert!(hides_text(&text), "{text:?}");
            let shown = visible_prose(&text);
            assert!(
                shown.contains('\u{fffd}') && !hides_text(&shown),
                "{shown:?}"
            );
        }
        assert_eq!(visible_prose("a\u{e0041}b\nc"), "a\u{fffd}b\nc");
    }

    #[test]
    fn a_path_in_posted_text_stays_on_its_line() {
        for plain in ["src/a b_c.rs", "docs/❤\u{fe0f}.md", "資料\u{3000}1.md"] {
            assert_eq!(visible_line(plain), plain);
        }
        assert_eq!(
            visible_line("a\n\r\t\u{85}\u{2028}\u{2029}\u{1b}b\u{202e}\u{3164}c"),
            format!("a{}b\u{fffd}\u{fffd}c", "\u{fffd}".repeat(7))
        );
    }

    #[test]
    fn output_is_only_text_but_keeps_its_lines_and_links() {
        for (said, shown) in [
            ("a\u{1b}[1;31mb\u{1b}[0m\tc\r\nd", "ab\tc\nd"),
            ("10%\r20%\r", "10%\n20%\n"),
            ("\u{1b}[2J\u{1b}[H\u{1b}(B\u{1b}=\u{9b}2Kx\u{7}\u{0}", "x"),
            ("\u{1b}]0;a title\u{7}x\u{1b}]52;c;aGk=\u{1b}\\y", "xy"),
            (
                "\u{1b}]8;;https://sso.example/\u{1b}\\log in\u{1b}]8;;\u{1b}\\ now",
                "https://sso.example/ log in now",
            ),
            ("\u{1b}]0;no end\nnext", "\nnext"),
            ("a\u{202e}b\u{200b}c\u{1b}", "abc"),
            ("\u{1b}[31", ""),
        ] {
            assert_eq!(clean_output(said), shown, "{said:?}");
            assert_eq!(clean_output(shown), shown);
        }
    }

    #[test]
    fn names_refuse_every_bidi_control() {
        refuses_all(&[
            (0x061c, 0x061c),
            (0x200e, 0x200f),
            (0x202a, 0x202e),
            (0x2066, 0x2069),
        ]);
    }

    #[test]
    fn names_refuse_zero_width_and_invisible_formatting() {
        refuses_all(&[
            (0x00ad, 0x00ad),
            (0x180e, 0x180e),
            (0x200b, 0x200d),
            (0x2060, 0x2064),
            (0xfeff, 0xfeff),
        ]);
    }

    #[test]
    fn names_refuse_the_other_control_characters() {
        refuses_all(&[(0x00, 0x1f), (0x7f, 0x9f)]);
    }

    #[test]
    fn names_refuse_the_other_format_characters() {
        refuses_all(&[
            (0x0600, 0x0605),
            (0x06dd, 0x06dd),
            (0x070f, 0x070f),
            (0x0890, 0x0891),
            (0x08e2, 0x08e2),
            (0x2065, 0x206f),
            (0xfff9, 0xfffb),
            (0x110bd, 0x110bd),
            (0x13430, 0x1343f),
            (0x1d173, 0x1d17a),
            (0xe0001, 0xe0001),
            (0xe0020, 0xe007f),
        ]);
    }

    #[test]
    fn names_keep_ordinary_text() {
        for ok in [
            "spark rollout",
            "SANIC-3368 · Dec 9",
            "café",
            "日本語",
            "👍 done",
        ] {
            assert_eq!(LabelName::parse(ok).unwrap().as_str(), ok);
        }
    }
}
