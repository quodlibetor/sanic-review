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
    let kept: String = text.chars().filter(|c| !forbidden(*c)).collect();
    let kept: String = kept.trim().chars().take(MAX_SOURCE_CHARS).collect();
    let kept = kept.trim_end().to_owned();
    (!kept.is_empty()).then_some(kept)
}

/// The characters `submit.rs` refuses in a review, and control characters.
fn forbidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_bounded_and_refuse_control_and_bidi() {
        let name = LabelName::parse("  VULN-3368 \t").unwrap();
        assert_eq!(name.as_str(), "VULN-3368");
        assert_eq!(name.key(), "vuln-3368");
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
            clean_source(" Wentan\u{202e}'s post \n").as_deref(),
            Some("Wentan's post")
        );
        assert_eq!(clean_source(" \u{200b} "), None);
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
}
