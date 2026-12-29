//! Names of the local labels that group PRs.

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

/// A PR's title in a terminal: [`clean_text`], but for the joiners within an
/// emoji, which would come apart into several without them.
#[must_use]
pub fn clean_title(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let joins = c == '\u{200d}'
            && kept.chars().next_back().is_some_and(in_emoji)
            && chars.peek().copied().is_some_and(in_emoji);
        if joins || !forbidden(c) {
            kept.push(c);
        }
    }
    kept
}

/// Whether `c` may stand beside a joiner in an emoji: a pictograph, a skin
/// tone, or what asks for a symbol's emoji form.
fn in_emoji(c: char) -> bool {
    matches!(c, '\u{2190}'..='\u{27bf}' | '\u{2900}'..='\u{2bff}' | '\u{fe0f}'
        | '\u{1f000}'..='\u{1faff}')
}

/// `text` in one line with each character that can't be seen, or that reorders
/// what's around it, seen for what it is: for a path or a branch's name, where
/// one that's left out would make it read as another. An emoji's hidden parts
/// show too, since a name with them isn't the name without.
#[must_use]
pub fn visible_text(text: &str) -> String {
    text.replace(|c| forbidden(c) || blank(c), "\u{fffd}")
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
        // A joiner anywhere else, and all else that a name refuses, goes.
        assert_eq!(
            clean_title("\u{200d}a\u{200d}b\u{202e} \u{1b}[2K👩\u{200d}c💻\u{200d}"),
            "ab [2K👩c💻"
        );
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
