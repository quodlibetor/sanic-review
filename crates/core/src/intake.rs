//! Reads PR references out of pasted text; pure, no I/O.

use std::{
    collections::{HashMap, HashSet},
    fmt,
};

use crate::{
    config::is_emoji,
    pr::{PrKey, is_owner, is_repo_name},
    repo::RepoName,
};

/// The most text plus HTML a paste may carry, in bytes.
pub const MAX_PASTE_BYTES: usize = 256 * 1024;
/// The most distinct PRs a paste may name.
pub const MAX_PASTE_PRS: usize = 50;
/// The longest heading, sender or suggested label, in characters.
pub const MAX_SUGGESTION_CHARS: usize = 80;
/// The longest PR title read from a pasted line, in characters: GitHub's own
/// limit, so a longer line is prose.
const MAX_TITLE_CHARS: usize = 256;
/// What Slack puts after a message that was edited.
const EDITED: &str = "(edited)";

/// Why a paste was refused whole. Nothing is ever truncated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The text plus HTML is over [`MAX_PASTE_BYTES`].
    TooLong { bytes: usize },
    /// The paste names more than [`MAX_PASTE_PRS`] distinct PRs.
    TooMany { prs: usize },
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { bytes } => write!(
                f,
                "the paste is {bytes} bytes; the limit is {MAX_PASTE_BYTES}"
            ),
            Self::TooMany { prs } => write!(
                f,
                "the paste names {prs} pull requests; the limit is {MAX_PASTE_PRS}"
            ),
        }
    }
}

impl std::error::Error for Refused {}

/// What a paste holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Paste {
    /// Distinct, in first-seen order.
    pub prs: Vec<PrKey>,
    /// Candidate links [`PrKey::parse_ref`] refused, per occurrence.
    pub unread: usize,
    /// The pr-roundup heading, cleaned.
    pub heading: Option<String>,
    /// Slack's message sender, cleaned.
    pub sender: Option<String>,
    /// Text only, with no link, but shaped like a pr-roundup post: Slack's
    /// Copy message, which drops the links.
    pub dropped_links: bool,
    titles: HashMap<PrKey, String>,
}

impl Paste {
    /// What the paste calls `key`: the rest of the first line that names it
    /// and no other PR, cleaned. It's whatever was pasted, not GitHub's title.
    #[must_use]
    pub fn title(&self, key: &PrKey) -> Option<&str> {
        self.titles.get(key).map(String::as_str)
    }

    /// Why the paste names no PR, for the preview to say; `None` when it
    /// names some.
    #[must_use]
    pub fn nothing_found(&self) -> Option<Nothing> {
        if !self.prs.is_empty() {
            return None;
        }
        Some(match self.unread {
            _ if self.dropped_links => Nothing::DroppedLinks,
            0 => Nothing::NoLinks,
            unread => Nothing::NotPullRequests { unread },
        })
    }
}

/// Why a paste named no PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nothing {
    /// Text shaped like a pr-roundup post with no link and no HTML: Slack's
    /// Copy message, which drops the links.
    DroppedLinks,
    /// No link or `owner/repo#N` in it at all.
    NoLinks,
    /// Links, none of them a GitHub PR.
    NotPullRequests { unread: usize },
}

impl fmt::Display for Nothing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DroppedLinks => f.write_str(
                "This looks like Slack's Copy message, which drops links. \
                 Select the message and copy it instead.",
            ),
            Self::NoLinks => f.write_str(
                "No pull request links in the paste. Slack's plain-text copy of a post can \
                 drop its links, and its rich copy keeps them: paste straight from Slack, \
                 not through a text editor.",
            ),
            Self::NotPullRequests { unread: 1 } => {
                f.write_str("The paste has 1 link, and it isn't a GitHub pull request.")
            }
            Self::NotPullRequests { unread } => write!(
                f,
                "The paste has {unread} links, and none is a GitHub pull request."
            ),
        }
    }
}

/// Reads a paste. `html_lines` is the flattened `text/html`, when the paste
/// carried it; the flavour with more distinct PRs is used, `text` on a tie.
pub fn read(text: &str, html_lines: Option<&[String]>) -> Result<Paste, Refused> {
    let bytes = text.len() + html_lines.map_or(0, |l| l.iter().map(String::len).sum());
    if bytes > MAX_PASTE_BYTES {
        return Err(Refused::TooLong { bytes });
    }
    let plain = Scanned::new(text.lines());
    let html = html_lines.map(|lines| Scanned::new(lines.iter().map(String::as_str)));
    let (chosen, other) = match html {
        Some(html) if html.prs.len() > plain.prs.len() => (html, Some(plain)),
        other => (plain, other),
    };
    if chosen.prs.len() > MAX_PASTE_PRS {
        return Err(Refused::TooMany {
            prs: chosen.prs.len(),
        });
    }
    let heading = chosen
        .heading()
        .or_else(|| other.as_ref().and_then(Scanned::heading));
    let sender = chosen
        .sender()
        .or_else(|| other.as_ref().and_then(Scanned::sender));
    let dropped_links = other.is_none()
        && chosen.prs.is_empty()
        && chosen.unread == 0
        && chosen.looks_like_roundup();
    Ok(Paste {
        titles: chosen.titles(),
        prs: chosen.prs,
        unread: chosen.unread,
        heading,
        sender,
        dropped_links,
    })
}

/// One flavour's lines, and what was read from them.
struct Scanned {
    /// Control and bidi characters removed, whitespace collapsed.
    lines: Vec<String>,
    /// The PRs each line names, duplicates included.
    line_prs: Vec<Vec<PrKey>>,
    prs: Vec<PrKey>,
    unread: usize,
}

impl Scanned {
    fn new<'a>(lines: impl Iterator<Item = &'a str>) -> Self {
        let mut scanned = Self {
            lines: Vec::new(),
            line_prs: Vec::new(),
            prs: Vec::new(),
            unread: 0,
        };
        let mut seen = HashSet::new();
        for line in lines {
            let mut found = Vec::new();
            for token in tokens(line).filter(|t| is_candidate(t)) {
                match PrKey::parse_ref(token) {
                    Ok(key) => {
                        if seen.insert(key.clone()) {
                            scanned.prs.push(key.clone());
                        }
                        found.push(key);
                    }
                    Err(_) => scanned.unread += 1,
                }
            }
            scanned.lines.push(tidy(line));
            scanned.line_prs.push(found);
        }
        scanned
    }

    /// Each PR's title, from the first line that names only it and has one.
    fn titles(&self) -> HashMap<PrKey, String> {
        let mut titles = HashMap::new();
        for (line, found) in self.lines.iter().zip(&self.line_prs) {
            let Some((key, more)) = found.split_first() else {
                continue;
            };
            if more.iter().all(|other| other == key)
                && !titles.contains_key(key)
                && let Some(title) = title_of(line)
            {
                titles.insert(key.clone(), title);
            }
        }
        titles
    }

    /// The lines that read as `owner/name`.
    fn repo_lines(&self) -> Vec<(usize, RepoName)> {
        self.lines
            .iter()
            .enumerate()
            .filter_map(|(i, line)| Some((i, repo_line(&clean(line))?)))
            .collect()
    }

    /// The cleaned line above `repo_line` that can head a roundup.
    fn heading_above(&self, repo_line: usize) -> Option<String> {
        let above = self.lines[..repo_line]
            .iter()
            .rfind(|line| !line.is_empty())?;
        let heading = clean(above);
        (is_plain_text(&heading) && self::repo_line(&heading).is_none()).then_some(heading)
    }

    /// The nearest non-empty line above the first repo line that is
    /// followed by PRs of that repo.
    fn heading(&self) -> Option<String> {
        let repo_lines = self.repo_lines();
        let first = repo_lines.iter().enumerate().find_map(|(n, (i, repo))| {
            let end = repo_lines.get(n + 1).map_or(self.lines.len(), |(j, _)| *j);
            let owns = self.line_prs[i + 1..end]
                .iter()
                .flatten()
                .any(|key| key.repo == *repo);
            owns.then_some(*i)
        })?;
        self.heading_above(first)
    }

    /// Whether a heading line, then a repo line with text under it, reads as
    /// a pr-roundup post, whether or not its links survived.
    fn looks_like_roundup(&self) -> bool {
        let repo_lines = self.repo_lines();
        repo_lines.iter().enumerate().any(|(n, (i, _))| {
            let end = repo_lines.get(n + 1).map_or(self.lines.len(), |(j, _)| *j);
            self.heading_above(*i).is_some() && self.lines[i + 1..end].iter().any(|l| !l.is_empty())
        })
    }

    /// The last Slack message header before the first line that names a PR.
    fn sender(&self) -> Option<String> {
        let first_pr = self
            .line_prs
            .iter()
            .position(|found| !found.is_empty())
            .unwrap_or(self.lines.len());
        self.lines[..first_pr]
            .iter()
            .rev()
            .find_map(|line| sender_of(&clean(line)))
    }
}

/// Splits a line into the tokens that might be references.
fn tokens(line: &str) -> impl Iterator<Item = &str> {
    line.split(|c: char| {
        c.is_whitespace() || matches!(c, '<' | '>' | '|' | '(' | ')' | '"' | '\'' | '`' | ',')
    })
    .map(|token| token.trim_end_matches(['.', ':', ';', '!', '?']))
    .filter(|token| !token.is_empty())
}

/// Whether a token is worth handing to [`PrKey::parse_ref`]: it starts
/// `https://`, or reads `owner/repo#N`. Bare `repo#N` and `#N` are not.
fn is_candidate(token: &str) -> bool {
    if token
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        return true;
    }
    let Some((repo, number)) = token.split_once('#') else {
        return false;
    };
    let slashed = repo
        .split_once('/')
        .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty());
    slashed && number.starts_with(|c: char| c.is_ascii_digit())
}

fn is_bidi(c: char) -> bool {
    matches!(c, '\u{61C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Removes control and bidi characters and collapses whitespace runs.
#[must_use]
pub fn tidy(text: &str) -> String {
    let spaced: String = text
        .chars()
        .filter_map(|c| {
            if c.is_whitespace() {
                Some(' ')
            } else if c.is_control() || is_bidi(c) {
                None
            } else {
                Some(c)
            }
        })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Drops a leading list bullet and any `:shortcode:`s and emoji after it, and
/// Slack's `*bold*` and `_italic_` markers around a run of words.
fn clean(line: &str) -> String {
    let mut line = line.trim();
    for bullet in ['-', '*', '•'] {
        if let Some(rest) = line.strip_prefix(bullet).and_then(|r| r.strip_prefix(' ')) {
            line = rest.trim_start();
            break;
        }
    }
    while let Some(rest) = after_emoji(line) {
        line = rest.trim_start();
    }
    let mut words: Vec<String> = line.split(' ').map(str::to_owned).collect();
    for open in 0..words.len() {
        while let Some(close) = ['*', '_'].into_iter().find_map(|marker| {
            let closes = |j: usize| {
                let minimum = if j == open { 3 } else { 2 };
                words[j].len() >= minimum && words[j].ends_with(marker)
            };
            (words[open].len() >= 2 && words[open].starts_with(marker))
                .then(|| (open..words.len()).find(|&j| closes(j)))
                .flatten()
        }) {
            words[open].remove(0);
            words[close].pop();
        }
    }
    words.join(" ")
}

/// What follows the `:shortcode:` or the emoji, a word of its own, that
/// `line` starts with.
fn after_emoji(line: &str) -> Option<&str> {
    if let Some((name, rest)) = line.strip_prefix(':').and_then(|r| r.split_once(':'))
        && !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'+' | b'-')
        })
    {
        return Some(rest);
    }
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    is_emoji(word).then_some(rest)
}

/// A tidied line without its links and references or the marks around them,
/// when what's left can be a title.
fn title_of(line: &str) -> Option<String> {
    let mut kept: Vec<&str> = Vec::new();
    let mut rest = line;
    for token in tokens(line).filter(|t| is_candidate(t)) {
        let Some((before, after)) = rest.split_once(token) else {
            continue;
        };
        kept.push(before.trim_end_matches(['<', '(', '|', '"', '\'', '`']));
        rest =
            after.trim_start_matches(['>', ')', '|', '"', '\'', '`', ',', '.', ':', ';', '!', '?']);
    }
    // `<url|title>` leaves its closing bracket.
    kept.push(rest.trim_end().trim_end_matches('>'));
    let title = tidy(&kept.join(" "));
    if title.chars().count() > MAX_TITLE_CHARS {
        return None;
    }
    let title = title.strip_suffix(EDITED).unwrap_or(&title);
    // Slack's plain copy puts the time of a sender's later messages here.
    let title = title
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .filter(|(time, _)| is_clock(time))
        .map_or(title, |(_, rest)| rest);
    let title = clean(title);
    title.contains(char::is_alphanumeric).then_some(title)
}

/// The repo a cleaned line names, when it is exactly `owner/name`.
fn repo_line(line: &str) -> Option<RepoName> {
    let (owner, name) = line.split_once('/')?;
    (is_owner(owner) && is_repo_name(name)).then(|| RepoName::new(owner, name))
}

/// Whether a cleaned line can be a heading or a sender's name: non-empty,
/// short, and holding no link or reference.
fn is_plain_text(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= MAX_SUGGESTION_CHARS
        && !text.contains("://")
        && !tokens(text).any(is_candidate)
}

/// The name in a `<name> <time>` or `<name> [<time>]` message header.
fn sender_of(line: &str) -> Option<String> {
    let line = line.trim_end();
    let name = if let Some((name, time)) = line.strip_suffix(']').and_then(|l| l.rsplit_once('[')) {
        is_clock(time).then_some(name)?
    } else {
        let (rest, last) = line.rsplit_once(' ')?;
        if is_am_pm(last) {
            let (name, time) = rest.trim_end().rsplit_once(' ')?;
            is_time(time).then_some(name)?
        } else {
            is_time(last).then_some(rest)?
        }
    };
    let name = name.trim();
    is_plain_text(name).then(|| name.to_owned())
}

fn is_am_pm(text: &str) -> bool {
    text.eq_ignore_ascii_case("AM") || text.eq_ignore_ascii_case("PM")
}

/// A time with an optional `AM` or `PM`.
fn is_clock(text: &str) -> bool {
    match text.trim().rsplit_once(' ') {
        Some((time, suffix)) => is_am_pm(suffix) && is_time(time),
        None => is_time(text.trim()),
    }
}

/// `H:MM` or `HH:MM`, on a 24-hour clock.
fn is_time(text: &str) -> bool {
    let Some((hours, minutes)) = text.split_once(':') else {
        return false;
    };
    let digits = |s: &str, len: std::ops::RangeInclusive<usize>, max: u8| {
        len.contains(&s.len())
            && s.bytes().all(|b| b.is_ascii_digit())
            && s.parse::<u8>().is_ok_and(|n| n <= max)
    };
    digits(hours, 1..=2, 23) && digits(minutes, 2..=2, 59)
}

/// The ticket keys in a title, each once, in order: `[A-Z][A-Z0-9]+-[0-9]+`
/// with no ASCII letter or digit directly before or after.
fn ticket_keys(title: &str) -> Vec<&str> {
    let bytes = title.as_bytes();
    let mut keys: Vec<&str> = Vec::new();
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_uppercase()
            || start > 0 && bytes[start - 1].is_ascii_alphanumeric()
        {
            continue;
        }
        let head = start
            + bytes[start..]
                .iter()
                .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                .count();
        if head - start < 2 || bytes.get(head) != Some(&b'-') {
            continue;
        }
        let end = head
            + 1
            + bytes[head + 1..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
        if end == head + 1 || bytes.get(end).is_some_and(u8::is_ascii_alphanumeric) {
            continue;
        }
        let key = &title[start..end];
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// The month and day of a paste, which Slack's header doesn't carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteDay {
    month: u8,
    day: u8,
}

impl PasteDay {
    /// Reads `YYYY-MM-DD`, refusing a date that doesn't exist.
    #[must_use]
    pub fn parse(date: &str) -> Option<Self> {
        let mut parts = date.split('-');
        let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some()
            || year.len() != 4
            || month.len() != 2
            || day.len() != 2
            || ![year, month, day]
                .iter()
                .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
        {
            return None;
        }
        let year: u16 = year.parse().ok()?;
        let (month, day): (u8, u8) = (month.parse().ok()?, day.parse().ok()?);
        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let longest = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };
        (1..=longest).contains(&day).then_some(Self { month, day })
    }

    /// `Dec 9`: an English month abbreviation and no leading zero.
    fn short(self) -> String {
        const MONTHS: [&str; 12] = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ];
        format!("{} {}", MONTHS[usize::from(self.month - 1) % 12], self.day)
    }
}

/// Where a suggested label came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Heading,
    /// A ticket key in every title.
    KeyInEvery,
    /// The commonest ticket key, in `titles` of `of`; never prefilled.
    KeyInSome {
        titles: usize,
        of: usize,
    },
    SenderDay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub name: String,
    pub source: Source,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestions {
    /// The first suggestion present, to fill the field with; sender and
    /// date is always present, so there is always one.
    pub prefill: Suggestion,
    /// The rest, one click each. Sender and date is always here, even when
    /// it is the prefill; names may repeat, so callers dedupe.
    pub chips: Vec<Suggestion>,
}

/// Suggests labels for a paste: its heading; a ticket key in every title;
/// otherwise the key in the most titles, if at least two, as a chip only;
/// then sender and date. `titles` are the PRs' titles, as fetched.
#[must_use]
pub fn suggest(paste: &Paste, titles: &[&str], day: PasteDay) -> Suggestions {
    let mut found = Vec::new();
    if let Some(heading) = &paste.heading {
        found.push(Suggestion {
            name: heading.clone(),
            source: Source::Heading,
        });
    }
    found.extend(key_suggestion(titles));
    let when = day.short();
    let with_sender = paste
        .sender
        .as_ref()
        .map(|sender| format!("{sender} · {when}"))
        .filter(|name| name.chars().count() <= MAX_SUGGESTION_CHARS);
    let sender_day = Suggestion {
        name: with_sender.unwrap_or_else(|| format!("Pasted {when}")),
        source: Source::SenderDay,
    };
    let prefill = match found
        .iter()
        .position(|s| !matches!(s.source, Source::KeyInSome { .. }))
    {
        Some(i) => found.remove(i),
        None => sender_day.clone(),
    };
    found.push(sender_day);
    Suggestions {
        prefill,
        chips: found,
    }
}

fn key_suggestion(titles: &[&str]) -> Option<Suggestion> {
    let per_title: Vec<Vec<&str>> = titles.iter().map(|t| ticket_keys(t)).collect();
    let first = per_title.first()?;
    if let Some(key) = first
        .iter()
        .find(|key| per_title.iter().all(|keys| keys.contains(key)))
    {
        return Some(Suggestion {
            name: (*key).to_owned(),
            source: Source::KeyInEvery,
        });
    }
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for key in per_title.iter().flatten() {
        match counts.iter_mut().find(|(seen, _)| seen == key) {
            Some((_, n)) => *n += 1,
            None => counts.push((key, 1)),
        }
    }
    let (key, n) = counts
        .into_iter()
        .rev()
        .max_by_key(|(_, n)| *n)
        .filter(|(_, n)| *n >= 2)?;
    Some(Suggestion {
        name: key.to_owned(),
        source: Source::KeyInSome {
            titles: n,
            of: titles.len(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(paste: &Paste) -> Vec<u32> {
        paste.prs.iter().map(|key| key.number).collect()
    }

    fn pr_url(repo: &str, n: u32) -> String {
        format!("https://github.com/{repo}/pull/{n}")
    }

    fn day() -> PasteDay {
        PasteDay::parse("2026-12-09").unwrap()
    }

    #[test]
    fn reads_urls_short_refs_and_slack_forms() {
        let text = "\
https://github.com/o/r/pull/1
https://github.com/o/r/pull/2/files
https://github.com/o/r/pull/3/commits/0a1b2c
https://github.com/o/r/pull/4#discussion_r1
https://github.com/o/r/pull/5#issuecomment-1
https://github.com/o/r/pull/6?x=1
o/r#7
fix a thing <https://github.com/o/r/pull/8|title here>
<https://github.com/o/r/pull/9>
see https://github.com/o/r/pull/10.
(https://github.com/o/r/pull/11) and \"https://github.com/o/r/pull/12\"
'https://github.com/o/r/pull/13', HTTPS://GitHub.com/o/r/pull/14!?
";
        let paste = read(text, None).unwrap();
        assert_eq!(numbers(&paste), (1..=14).collect::<Vec<_>>());
        assert_eq!(paste.unread, 0);
    }

    #[test]
    fn titles_are_the_rest_of_a_line_that_names_one_pr() {
        let long = format!("{} o/r#9", "x".repeat(MAX_TITLE_CHARS + 1));
        let text = format!(
            "\
• :eyes: *feat(speed): go <fast> & \u{202E}faster* https://github.com/o/r/pull/1
<https://github.com/o/r/pull/2|fix: ring loss>
[7:03 PM]fix: loops (https://github.com/o/r/pull/3) (edited)
https://github.com/o/r/pull/4 https://github.com/o/r/pull/4
o/r#5 and o/r#6
later, o/r#5: chore: springs
again o/r#1
- o/r#7 https://example.com/x
{long}
"
        );
        let paste = read(&text, None).unwrap();
        let titles: Vec<Option<&str>> = paste.prs.iter().map(|key| paste.title(key)).collect();
        assert_eq!(numbers(&paste), [1, 2, 3, 4, 5, 6, 7, 9]);
        assert_eq!(
            titles,
            [
                Some("feat(speed): go <fast> & faster"),
                Some("fix: ring loss"),
                Some("fix: loops"),
                None,
                Some("later, chore: springs"),
                None,
                None,
                None,
            ]
        );
    }

    #[test]
    fn dedupes_in_first_seen_order() {
        let text = "https://github.com/o/r/pull/7\nO/R#007\nhttps://github.com/o/r/pull/3\no/r#7\n";
        let paste = read(text, None).unwrap();
        assert_eq!(numbers(&paste), [7, 3]);
        assert_eq!(paste.unread, 0);
    }

    #[test]
    fn counts_refused_candidates_and_ignores_the_rest() {
        let text = "\
https://github.com.evil.example/o/r/pull/1
look at https://example.com now
o/..#1
https://evilgithub.com/o/r/pull/1
http://github.com/o/r/pull/1
javascript:alert(1)
just some prose, with: punctuation.
All approved except services#37642
see #2509–#2512 and #5
";
        let paste = read(text, None).unwrap();
        assert!(paste.prs.is_empty());
        assert_eq!(paste.unread, 4);
    }

    #[test]
    fn an_owner_may_have_an_underscore_but_slack_markup_is_never_part_of_one() {
        let paste = read(
            "\
*ring rollout*
_jane_acme/rings_
- fix: spin jane_acme/rings#1
- _fix: jump_ https://github.com/jane_acme/rings/pull/2
- _see_ (jane_acme/rings#3), _sonic/zone#4 and more_
",
            None,
        )
        .unwrap();
        assert_eq!(paste.heading.as_deref(), Some("ring rollout"));
        let rings = RepoName::new("jane_acme", "rings");
        assert_eq!(numbers(&paste), [1, 2, 3]);
        assert!(paste.prs.iter().all(|key| key.repo == rings));
        assert_eq!(paste.title(&paste.prs[1]), Some("fix: jump"));
        // Counted as unread, not taken for an owner called `_sonic`.
        assert_eq!(paste.unread, 1);

        for text in ["_sonic/zone#4_", "_jane_acme/rings#4_", "_sonic/zone#4"] {
            let paste = read(text, None).unwrap();
            assert!(paste.prs.is_empty(), "{text}");
            assert_eq!(paste.unread, 1, "{text}");
        }
        // As the repo line over a group's PRs, its markup comes off.
        for (line, owner) in [
            ("_sonic/zone_", "sonic"),
            ("_jane_acme/zone_", "jane_acme"),
            ("jane_acme/zone", "jane_acme"),
        ] {
            assert_eq!(repo_line(&clean(line)), Some(RepoName::new(owner, "zone")));
        }
        assert_eq!(repo_line("_sonic/zone"), None);
    }

    #[test]
    fn bare_repo_refs_are_ignored() {
        for text in ["All approved except services#37642", "see #2509–#2512"] {
            let paste = read(text, None).unwrap();
            assert!(paste.prs.is_empty(), "{text}");
            assert_eq!(paste.unread, 0, "{text}");
        }
    }

    #[test]
    fn hostile_refs_never_become_keys() {
        let long = format!("org/repo#{}", "1".repeat(600));
        let cases = [
            "http://github.com/o/r/pull/1",
            "ftp://github.com/o/r/pull/1",
            "https://gitlab.com/o/r/pull/1",
            "https://github.com.evil.example/o/r/pull/1",
            "https://evilgithub.com/o/r/pull/1",
            "https://x@github.com/o/r/pull/1",
            "https://github.com@evil.example/o/r/pull/1",
            "https://github.com\\@evil.example/o/r/pull/1",
            "https://github.com:443/o/r/pull/1",
            "https://www.github.com/o/r/pull/1",
            "https://github.com?x=/o/r/pull/1",
            "https://github.com/o/r/issues/7",
            "https://github.com/o/r/pull/0",
            "https://github.com/o/r/pull/-1",
            "https://github.com/o/r/pull/99999999999",
            "https://github.com/o/r/pull/2147483648",
            "https://github.com/../r/pull/1",
            "https://github.com/o/%2e%2e/pull/1",
            "www.github.com/o/r#1",
            "../x#1",
            "o/..#1",
            "o/r%2f..#1",
            "_o/r#1",
            "o_/r#1",
            "o_a_b/r#1",
            "-o/r#1",
            "o/r#99999999999",
            "o/r#1\0",
            long.as_str(),
        ];
        for case in cases {
            for line in [
                case.to_owned(),
                format!("see {case} and more"),
                format!("<{case}|title>"),
                format!("({case})."),
            ] {
                let paste = read(&line, Some(std::slice::from_ref(&line))).unwrap();
                assert!(paste.prs.is_empty(), "{line:?}");
            }
        }
        let mixed = format!("{}\n{}", cases.join("\n"), pr_url("o/r", 5));
        assert_eq!(numbers(&read(&mixed, None).unwrap()), [5]);
    }

    #[test]
    fn refuses_oversize_paste() {
        let exact = "x".repeat(MAX_PASTE_BYTES);
        assert!(read(&exact, None).is_ok());
        assert_eq!(
            read(&format!("{exact}x"), None),
            Err(Refused::TooLong {
                bytes: MAX_PASTE_BYTES + 1
            })
        );
        let text = "x".repeat(MAX_PASTE_BYTES - 10);
        assert!(read(&text, Some(&["y".repeat(10)])).is_ok());
        assert_eq!(
            read(&text, Some(&["y".repeat(6), "z".repeat(5)])),
            Err(Refused::TooLong {
                bytes: MAX_PASTE_BYTES + 1
            })
        );
    }

    #[test]
    fn refuses_too_many_prs() {
        let lines = |n: u32| {
            (1..=n)
                .map(|i| pr_url("o/r", i))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert_eq!(read(&lines(50), None).unwrap().prs.len(), 50);
        assert_eq!(read(&lines(51), None), Err(Refused::TooMany { prs: 51 }));
        let doubled = format!("{}\n{}", lines(50), lines(50));
        assert_eq!(read(&doubled, None).unwrap().prs.len(), 50);
        assert!(Refused::TooMany { prs: 51 }.to_string().contains("51"));
    }

    #[test]
    fn prefers_the_flavour_with_more_prs() {
        let one = pr_url("o/r", 1);
        let two = format!("{} {}", pr_url("o/r", 2), pr_url("o/r", 3));
        let html = |s: &str| vec![s.to_owned()];
        let more_html = read(&one, Some(&html(&two))).unwrap();
        assert_eq!(numbers(&more_html), [2, 3]);
        let more_text = read(&two, Some(&html(&one))).unwrap();
        assert_eq!(numbers(&more_text), [2, 3]);
        let tie = read(&one, Some(&html(&pr_url("o/r", 9)))).unwrap();
        assert_eq!(numbers(&tie), [1]);
        assert_eq!(numbers(&read(&one, None).unwrap()), [1]);
        assert_eq!(numbers(&read("", Some(&html(&one))).unwrap()), [1]);
    }

    #[test]
    fn heading_and_sender_fall_back_to_the_other_flavour() {
        let text = format!(
            "Alex Doe 10:12 AM\nspark rollout\nacme/spark\nfeat {}\n",
            pr_url("acme/spark", 1)
        );
        let html = vec![format!(
            "{} {}",
            pr_url("acme/spark", 1),
            pr_url("acme/spark", 2)
        )];
        let paste = read(&text, Some(&html)).unwrap();
        assert_eq!(numbers(&paste), [1, 2]);
        assert_eq!(paste.heading.as_deref(), Some("spark rollout"));
        assert_eq!(paste.sender.as_deref(), Some("Alex Doe"));
    }

    fn roundup() -> String {
        format!(
            "\
*spark rollout*
_acme/spark_
- :white_check_mark: feat(ABC-1): one {}
- :eyes: fix: two {}
_acme/other_
- :hourglass: chore: three {}
",
            pr_url("acme/spark", 11),
            pr_url("acme/spark", 12),
            pr_url("acme/other", 3),
        )
    }

    #[test]
    fn finds_the_roundup_heading() {
        let paste = read(&roundup(), None).unwrap();
        assert_eq!(paste.heading.as_deref(), Some("spark rollout"));
        assert_eq!(numbers(&paste), [11, 12, 3]);
        let bare = roundup().replace(['*', '_'], "");
        assert_eq!(
            read(&bare, None).unwrap().heading.as_deref(),
            Some("spark rollout")
        );
        let shortcode = roundup().replace("*spark rollout*", ":rocket: *spark rollout*");
        assert_eq!(
            read(&shortcode, None).unwrap().heading.as_deref(),
            Some("spark rollout")
        );
        let blank = roundup().replace("*spark rollout*", "*spark rollout*\n\n");
        assert_eq!(
            read(&blank, None).unwrap().heading.as_deref(),
            Some("spark rollout")
        );
    }

    #[test]
    fn reads_the_mrkdwn_roundup_form() {
        let text = "\
:code-review: *launch rollout*
_acme/falcon_
• :github-merged: <https://github.com/acme/falcon/pull/2457|fix(ABC-110): keep retrying>
_acme/ledger_
• :speech_balloon: <https://github.com/acme/ledger/pull/37364|feat(ABC-112): restore the job>
";
        let paste = read(text, None).unwrap();
        assert_eq!(numbers(&paste), [2457, 37364]);
        assert_eq!(paste.heading.as_deref(), Some("launch rollout"));
        assert_eq!(paste.nothing_found(), None);
    }

    #[test]
    fn roundup_text_without_links_is_called_out() {
        let roundup = ":code-review: launch rollout\nacme/falcon\n\n• :github-merged: fix: one.\n";
        let paste = read(roundup, None).unwrap();
        assert_eq!(paste.nothing_found(), Some(Nothing::DroppedLinks));
        // With HTML present, or no text under the repo line, or no heading, it
        // is just a paste with no links.
        let html = vec!["no links here".to_owned()];
        let with_html = read(roundup, Some(&html)).unwrap();
        assert_eq!(with_html.nothing_found(), Some(Nothing::NoLinks));
        for text in [
            "launch rollout\nacme/falcon\n",
            "acme/falcon\n• fix: one.\n",
            "launch rollout\nacme/falcon#9 and https://example.com\n• fix\n",
        ] {
            assert_ne!(
                read(text, None).unwrap().nothing_found(),
                Some(Nothing::DroppedLinks),
                "{text:?}"
            );
        }
        // Links present: not a dropped-links paste.
        let linked = format!("{roundup}{}", pr_url("acme/falcon", 1));
        assert_eq!(read(&linked, None).unwrap().nothing_found(), None);
    }

    #[test]
    fn says_why_a_paste_named_no_pr() {
        let none = |text: &str| read(text, None).unwrap().nothing_found();
        assert_eq!(none("just prose, and #12"), Some(Nothing::NoLinks));
        assert_eq!(none(""), Some(Nothing::NoLinks));
        assert_eq!(
            none("https://example.com/a https://example.org"),
            Some(Nothing::NotPullRequests { unread: 2 })
        );
        assert!(Nothing::NoLinks.to_string().contains("rich copy"));
        assert!(Nothing::DroppedLinks.to_string().contains("Copy message"));
        assert!(
            Nothing::NotPullRequests { unread: 1 }
                .to_string()
                .contains("1 link,")
        );
        assert!(
            Nothing::NotPullRequests { unread: 3 }
                .to_string()
                .contains("3 links")
        );
    }

    #[test]
    fn heading_needs_a_repo_line_with_its_prs() {
        let u1 = pr_url("acme/spark", 1);
        let heading = |text: String| read(&text, None).unwrap().heading;
        assert_eq!(heading(format!("spark rollout\nfeat {u1}")), None);
        assert_eq!(
            heading(format!(
                "spark rollout\nacme/spark\nfeat {}",
                pr_url("acme/other", 1)
            )),
            None
        );
        assert_eq!(heading(format!("acme/spark\nfeat {u1}")), None);
        assert_eq!(heading("spark rollout\nacme/spark\n".to_owned()), None);
        assert_eq!(
            heading(format!("spark rollout\nAcme/Spark\nfeat {u1}")).as_deref(),
            Some("spark rollout")
        );
        // The nearest line above the first qualifying repo line is the heading.
        assert_eq!(
            heading(format!("old\nspark rollout\nacme/spark\nfeat {u1}")).as_deref(),
            Some("spark rollout")
        );
        // A repo line without PRs of its own is not a heading.
        assert_eq!(
            heading(format!("spark rollout\nacme/empty\nacme/spark\nfeat {u1}")),
            None
        );
        // The first qualifying repo line decides, not the first repo line.
        assert_eq!(
            heading(format!(
                "spark rollout\nacme/empty\nfeat {}\nacme/spark\nfeat {u1}",
                pr_url("acme/other", 2)
            )),
            None
        );
    }

    #[test]
    fn heading_refuses_links_long_lines_and_strips_bidi() {
        let u1 = pr_url("acme/spark", 1);
        let heading = |line: &str| {
            read(&format!("{line}\nacme/spark\nfeat {u1}"), None)
                .unwrap()
                .heading
        };
        assert_eq!(heading("see https://example.com/x"), None);
        assert_eq!(heading("rollout of acme/spark#5"), None);
        assert_eq!(heading(":rocket:"), None);
        assert_eq!(heading(&"a".repeat(81)), None);
        assert_eq!(heading(&"a".repeat(80)), Some("a".repeat(80)));
        assert_eq!(heading(&"é".repeat(80)), Some("é".repeat(80)));
        assert_eq!(
            heading("sp\u{202e}ark\u{200f}\u{0}\u{7}  roll\u{2066}out").as_deref(),
            Some("spark rollout")
        );
        // Stripping must not assemble a link out of its pieces.
        assert_eq!(heading("https:\u{202e}//example.com"), None);
        assert_eq!(heading("acme\u{200e}/spark\u{202c}#5"), None);
    }

    #[test]
    fn finds_the_last_sender_before_the_first_pr() {
        let u = |n| pr_url("o/r", n);
        let sender = |text: String| read(&text, None).unwrap().sender;
        let text = format!(
            "Alex Doe  10:12 AM\nsome words\nSam Roe 9:05 PM\ntitle {}\nLate Person 11:00 AM\ntitle {}\n",
            u(1),
            u(2)
        );
        assert_eq!(sender(text).as_deref(), Some("Sam Roe"));
        assert_eq!(
            sender(format!("Sam Roe 14:30\ntitle {}", u(1))).as_deref(),
            Some("Sam Roe")
        );
        assert_eq!(
            sender(format!("Sam Roe 7:05 pm\ntitle {}", u(1))).as_deref(),
            Some("Sam Roe")
        );
        assert_eq!(
            sender(format!("Sam Roe\u{202f}10:12\u{202f}AM\ntitle {}", u(1))).as_deref(),
            Some("Sam Roe")
        );
        assert_eq!(
            sender(format!("*Sam Roe* 10:12 AM\ntitle {}", u(1))).as_deref(),
            Some("Sam Roe")
        );
        assert_eq!(
            sender(format!(
                "Al\u{202e}ex\u{0}\u{7} D\u{200f}oe 10:12\ntitle {}",
                u(1)
            ))
            .as_deref(),
            Some("Alex Doe")
        );
        // Slack's copy brackets the time; a bare `[time]` heads no sender.
        assert_eq!(
            sender(format!("Sam Roe  [6:56 PM]\ntitle {}", u(1))).as_deref(),
            Some("Sam Roe")
        );
        assert_eq!(
            sender(format!("Sam Roe [18:56]\n[7:00 PM]title {}", u(1))).as_deref(),
            Some("Sam Roe")
        );
        assert_eq!(sender(format!("[7:00 PM]\ntitle {}", u(1))), None);
        assert_eq!(sender(format!("Sam Roe [6:56 PX]\ntitle {}", u(1))), None);
        // With no PR at all, every line is before the first.
        assert_eq!(
            sender("Sam Roe 10:12 AM".to_owned()).as_deref(),
            Some("Sam Roe")
        );
        for line in [
            "10:12 AM",
            "Sam Roe 25:00",
            "Sam Roe 10:75",
            "Sam Roe 10:5",
            "Sam Roe 100:12",
            "Sam Roe at 10 AM",
            "visit https://example.com 10:12 AM",
            "o/r#5 10:12 AM",
        ] {
            assert_eq!(sender(format!("{line}\ntitle {}", u(1))), None, "{line}");
        }
        assert_eq!(sender(format!("{} 10:12 AM", u(1))), None);
        let long = format!("{} 10:12 AM", "n".repeat(81));
        assert_eq!(sender(format!("{long}\ntitle {}", u(1))), None);
    }

    fn with(heading: Option<&str>, sender: Option<&str>) -> Paste {
        Paste {
            heading: heading.map(str::to_owned),
            sender: sender.map(str::to_owned),
            ..Paste::default()
        }
    }

    fn named(name: &str, source: Source) -> Suggestion {
        Suggestion {
            name: name.to_owned(),
            source,
        }
    }

    #[test]
    fn ticket_key_in_every_title_is_prefilled_without_a_heading() {
        let paste = with(None, Some("Quinn"));
        let got = suggest(
            &paste,
            &["feat(SANIC-3368): one", "fix SANIC-3368 two"],
            day(),
        );
        assert_eq!(got.prefill, named("SANIC-3368", Source::KeyInEvery));
        assert_eq!(got.chips, [named("Quinn · Dec 9", Source::SenderDay)]);
        // Several shared keys: the first in the first title's order.
        let got = suggest(&paste, &["ABC-1 SANIC-3368 x", "SANIC-3368 ABC-1 y"], day());
        assert_eq!(got.prefill.name, "ABC-1");
        // One title is every title.
        let got = suggest(&paste, &["feat(ABC-1): only"], day());
        assert_eq!(got.prefill, named("ABC-1", Source::KeyInEvery));
    }

    #[test]
    fn a_title_loses_every_leading_emoji() {
        for marks in [":construction: :eyes:", "🚧 👀", "⚠️ :eyes:", "👍🏽"] {
            let line = format!("• {marks} Spin dash https://github.com/sanic/zone/pull/1");
            let paste = read(&line, None).unwrap();
            assert_eq!(paste.title(&paste.prs[0]), Some("Spin dash"), "{marks}");
        }
    }

    #[test]
    fn commonest_key_needs_two_titles() {
        let paste = with(None, None);
        let key = |titles: &[&str]| {
            let got = suggest(&paste, titles, day());
            got.chips
                .into_iter()
                .chain([got.prefill])
                .find(|s| s.source != Source::SenderDay)
        };
        assert_eq!(
            key(&["SANIC-1 a", "SANIC-1 b", "OTHER-2 c"]),
            Some(named("SANIC-1", Source::KeyInSome { titles: 2, of: 3 }))
        );
        assert_eq!(key(&["ABC-1 a", "DEF-2 b", "no key"]), None);
        assert_eq!(key(&["no key", "no key"]), None);
        assert_eq!(key(&[]), None);
        // A tie goes to the key seen first.
        assert_eq!(
            key(&["AAA-1 x", "DDD-2 x", "DDD-2 AAA-1 y"]),
            Some(named("AAA-1", Source::KeyInSome { titles: 2, of: 3 }))
        );
        assert_eq!(
            key(&["DDD-2 x", "AAA-1 x", "AAA-1 DDD-2 y"]),
            Some(named("DDD-2", Source::KeyInSome { titles: 2, of: 3 }))
        );
        // A key repeated inside one title counts once.
        assert_eq!(key(&["ABC-1 ABC-1 ABC-1", "x"]), None);
    }

    #[test]
    fn key_boundaries() {
        for (title, want) in [
            ("feat(SANIC-3368): one", vec!["SANIC-3368"]),
            ("XSANIC-1 fix", vec!["XSANIC-1"]),
            ("(ABC-1)", vec!["ABC-1"]),
            ("A1-5", vec!["A1-5"]),
            ("ABC-1-2", vec!["ABC-1"]),
            ("ABC-1 DEF-22 ABC-1", vec!["ABC-1", "DEF-22"]),
            ("A-1", vec![]),
            ("sanic-1", vec![]),
            ("ABC-12x", vec![]),
            ("xABC-1", vec![]),
            ("ABCd-1", vec![]),
            ("ABC-", vec![]),
            ("ABC1", vec![]),
            ("", vec![]),
            ("ÉABC-1", vec!["ABC-1"]),
        ] {
            assert_eq!(ticket_keys(title), want, "{title}");
        }
    }

    #[test]
    fn suggestion_order_and_prefill() {
        let titles = ["feat(ABC-1): one", "fix ABC-1 two"];
        for (heading, sender, keyed, prefill, chips) in [
            (
                Some("spark"),
                Some("Quinn"),
                true,
                named("spark", Source::Heading),
                vec![
                    named("ABC-1", Source::KeyInEvery),
                    named("Quinn · Dec 9", Source::SenderDay),
                ],
            ),
            (
                Some("spark"),
                None,
                true,
                named("spark", Source::Heading),
                vec![
                    named("ABC-1", Source::KeyInEvery),
                    named("Pasted Dec 9", Source::SenderDay),
                ],
            ),
            (
                Some("spark"),
                Some("Quinn"),
                false,
                named("spark", Source::Heading),
                vec![named("Quinn · Dec 9", Source::SenderDay)],
            ),
            (
                None,
                Some("Quinn"),
                true,
                named("ABC-1", Source::KeyInEvery),
                vec![named("Quinn · Dec 9", Source::SenderDay)],
            ),
            (
                None,
                None,
                true,
                named("ABC-1", Source::KeyInEvery),
                vec![named("Pasted Dec 9", Source::SenderDay)],
            ),
            (
                None,
                Some("Quinn"),
                false,
                named("Quinn · Dec 9", Source::SenderDay),
                vec![named("Quinn · Dec 9", Source::SenderDay)],
            ),
            (
                None,
                None,
                false,
                named("Pasted Dec 9", Source::SenderDay),
                vec![named("Pasted Dec 9", Source::SenderDay)],
            ),
        ] {
            let titles: &[&str] = if keyed { &titles } else { &[] };
            let got = suggest(&with(heading, sender), titles, day());
            assert_eq!(got.prefill, prefill, "{heading:?} {sender:?} {keyed}");
            assert_eq!(got.chips, chips, "{heading:?} {sender:?} {keyed}");
        }
        // The commonest key is offered, never prefilled.
        let some = ["ABC-1 a", "ABC-1 b", "c"];
        let got = suggest(&with(None, Some("Quinn")), &some, day());
        let key = named("ABC-1", Source::KeyInSome { titles: 2, of: 3 });
        let sender_day = named("Quinn · Dec 9", Source::SenderDay);
        assert_eq!(got.prefill, sender_day);
        assert_eq!(got.chips, [key.clone(), sender_day]);
        let got = suggest(&with(Some("spark"), None), &some, day());
        assert_eq!(got.prefill, named("spark", Source::Heading));
        assert_eq!(got.chips[0], key);
        // A sender too long to carry the date falls back to "Pasted".
        let long = "n".repeat(MAX_SUGGESTION_CHARS);
        let got = suggest(&with(None, Some(&long)), &[], day());
        assert_eq!(got.prefill.name, "Pasted Dec 9");
        let fits = "n".repeat(MAX_SUGGESTION_CHARS - " · Dec 9".chars().count());
        let got = suggest(&with(None, Some(&fits)), &[], day());
        assert_eq!(got.prefill.name.chars().count(), MAX_SUGGESTION_CHARS);
    }

    #[test]
    fn paste_day_parses_and_formats() {
        for (date, short) in [
            ("2026-12-09", "Dec 9"),
            ("2026-01-31", "Jan 31"),
            ("2024-02-29", "Feb 29"),
            ("2000-02-29", "Feb 29"),
            ("2026-09-30", "Sep 30"),
        ] {
            assert_eq!(PasteDay::parse(date).unwrap().short(), short, "{date}");
        }
        for date in [
            "2026-13-01",
            "2026-00-10",
            "2026-12-00",
            "2026-12-32",
            "2026-02-29",
            "1900-02-29",
            "2026-04-31",
            "2026-1-9",
            "26-12-09",
            "2026-12-09T10:00",
            "2026-12-09-1",
            "+026-12-09",
            "2026--09",
            "２０２６-12-09",
            "junk",
            "",
        ] {
            assert_eq!(PasteDay::parse(date), None, "{date}");
        }
    }
}
