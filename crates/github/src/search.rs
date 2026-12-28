//! Code search over REST, which has no GraphQL form. It takes GitHub's legacy
//! syntax, not the website's.

use std::fmt::Write as _;

use color_eyre::eyre::eyre;
use reqwest::{
    StatusCode,
    header::{ACCEPT, HeaderMap, HeaderValue},
};
use sanic_core::repo::RepoName;
use serde::Deserialize;

use crate::client::{ApiError, Client};

/// How many results a page has.
pub const CODE_PAGE: u32 = 20;

/// The last page there is: GitHub gives up to 1,000 results of a search.
pub const LAST_CODE_PAGE: u32 = 1000 / CODE_PAGE;

/// The most characters of text GitHub searches for, qualifiers aside.
const MAX_TEXT: usize = 256;

/// The longest query GitHub takes, text and scopes together, before it's
/// encoded for the URL. It answers a longer one with 400.
const MAX_LENGTH: usize = 1000;

/// The most characters of a path, extension or language.
const MAX_FIELD: usize = 100;

/// The rate limit code searches count against, by GitHub's name for it.
pub const CODE_SEARCH: &str = "code_search";

/// GitHub's qualifiers for code search, and the scopes other searches have.
const QUALIFIERS: [&str; 14] = [
    "repo",
    "org",
    "user",
    "enterprise",
    "in",
    "path",
    "language",
    "extension",
    "filename",
    "size",
    "fork",
    "is",
    "archived",
    "symbol",
];

/// Where to search.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CodeScope {
    Repo(RepoName),
    /// All of an org's or user's repositories that the token can read.
    Owner(String),
}

/// What to search for, with nothing in it that says where: the scope is only
/// ever [`CodeScope`]s.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CodeText {
    query: String,
    /// How many words and phrases, which all have to match.
    terms: usize,
}

/// Why something can't be searched for, for whoever asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadSearch {
    Pattern,
    Qualifier,
    Empty,
    TooLong,
    Path,
    Extension,
    Language,
}

impl BadSearch {
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::Pattern => {
                "This search takes words and phrases, not regular expressions. Search for a \
                 distinctive word, check the repository out with `checkout_repo`, and use Grep \
                 there."
            }
            Self::Qualifier => {
                "`query` is only text to find, with no qualifiers such as `repo:`. Say where to \
                 look with the other arguments, or put text that looks like one in double quotes."
            }
            Self::Empty => "`query` needs a word to find: GitHub ignores punctuation.",
            Self::TooLong => "`query` is longer than GitHub takes. Search for less.",
            Self::Path => "`path` must be a directory, of letters, digits and `/._-+@`.",
            Self::Extension => "`extension` must be a file extension, such as `rs`.",
            Self::Language => "`language` must be a language's name, such as `rust`.",
        }
    }
}

impl CodeText {
    /// `text`'s words, and the path, extension and language to look in.
    /// GitHub ignores all punctuation in the text, and it could be read as
    /// syntax, so none of it is sent: words it joins, or that are in double
    /// quotes, go as a phrase.
    pub fn new(
        text: &str,
        path: Option<&str>,
        extension: Option<&str>,
        language: Option<&str>,
    ) -> Result<Self, BadSearch> {
        if has_pattern(text) {
            return Err(BadSearch::Pattern);
        }
        let mut terms = Vec::new();
        for (i, part) in text.split('"').enumerate() {
            if i % 2 == 1 {
                terms.extend(phrase(part));
                continue;
            }
            for word in part.split_whitespace() {
                if is_qualifier(word) {
                    return Err(BadSearch::Qualifier);
                }
                terms.extend(phrase(word));
            }
        }
        let mut query = terms.join(" ");
        let terms = terms.len();
        if query.is_empty() {
            return Err(BadSearch::Empty);
        }
        if query.chars().count() > MAX_TEXT {
            return Err(BadSearch::TooLong);
        }
        let fits = |value: &str, others: &str| {
            let plain = |c: char| c.is_ascii_alphanumeric() || others.contains(c);
            (1..=MAX_FIELD).contains(&value.len())
                && value.starts_with(|c: char| c != '-')
                && value.chars().all(plain)
        };
        for (name, value, others, bad) in [
            ("path", path, "/._-+@", BadSearch::Path),
            (
                "extension",
                extension.map(|e| e.strip_prefix('.').unwrap_or(e)),
                "_-+",
                BadSearch::Extension,
            ),
            ("language", language, " +#._-", BadSearch::Language),
        ] {
            let Some(value) = value else { continue };
            if !fits(value, others) || value.trim() != value {
                return Err(bad);
            }
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
            let quote = if value.chars().all(plain) { "" } else { "\"" };
            let _ = write!(query, " {name}:{quote}{value}{quote}");
        }
        Ok(Self { query, terms })
    }

    /// `scopes` in as few queries for this as they fit in, in order. One that
    /// fits in none, because this leaves too little room, is left out.
    /// Lengths are in bytes, so never less than what GitHub counts.
    #[must_use]
    pub fn split(&self, scopes: &[CodeScope]) -> Vec<Vec<CodeScope>> {
        let mut queries: Vec<Vec<CodeScope>> = Vec::new();
        for scope in scopes {
            if let Some(last) = queries.last_mut() {
                last.push(scope.clone());
                if self.fits(last) {
                    continue;
                }
                last.pop();
            }
            if self.fits(std::slice::from_ref(scope)) {
                queries.push(vec![scope.clone()]);
            }
        }
        queries
    }

    fn fits(&self, scopes: &[CodeScope]) -> bool {
        self.length(scopes) <= MAX_LENGTH
    }

    /// How many words and phrases it has, all of which a file must have.
    #[must_use]
    pub fn terms(&self) -> usize {
        self.terms
    }

    /// How long a query of this for `scopes` is.
    #[must_use]
    pub fn length(&self, scopes: &[CodeScope]) -> usize {
        self.within(scopes).len()
    }

    /// The whole query, for `scopes`.
    fn within(&self, scopes: &[CodeScope]) -> String {
        let mut query = self.query.clone();
        for scope in scopes {
            let _ = match scope {
                CodeScope::Repo(repo) => write!(query, " repo:{repo}"),
                // GitHub takes it for orgs too.
                CodeScope::Owner(owner) => write!(query, " user:{owner}"),
            };
        }
        query
    }
}

/// Whether `text` has a regular expression between slashes, in quotes or not,
/// with flags after it or not. A path isn't one: it has another slash within, or
/// nothing that only a pattern has. Nor is a URL's query string. What could be
/// either is searched for, since a search that finds nothing costs less than
/// one that's refused wrongly.
fn has_pattern(text: &str) -> bool {
    let edge = |c: Option<char>| c.is_none_or(|c| c.is_whitespace() || c == '"');
    text.match_indices('/').any(|(at, _)| {
        let rest = &text[at + 1..];
        let mut escaped = false;
        let end = rest.find(|c: char| {
            let ends = c == '/' && !escaped;
            escaped = c == '\\' && !escaped;
            ends
        });
        let Some(end) = end else { return false };
        let after = &rest[end + 1..];
        let flags = after.split(|c| edge(Some(c))).next().unwrap_or_default();
        edge(text[..at].chars().next_back()) && are_flags(flags) && is_pattern(&rest[..end])
    })
}

/// Whether `flags` are what can follow a regular expression's closing slash,
/// each once at most. None are too.
fn are_flags(flags: &str) -> bool {
    let mut left = flags.chars();
    while let Some(flag) = left.next() {
        if !"dgimsuvxy".contains(flag) || left.as_str().contains(flag) {
            return false;
        }
    }
    true
}

/// Whether `inner` has something that's plainly a regular expression's, and is
/// one that could start and end there.
fn is_pattern(inner: &str) -> bool {
    let quantifier = |c: char| matches!(c, '*' | '+' | '?');
    // An alternative that's empty is two paths with a `|` between.
    if inner.starts_with(|c: char| quantifier(c) || c == '|' || c.is_whitespace())
        || inner.ends_with(|c: char| c == '|' || c.is_whitespace())
    {
        return false;
    }
    let in_query = |after: &str| {
        let value = after.trim_start_matches(|c: char| c.is_alphanumeric() || "_-.".contains(c));
        value.len() < after.len() && value.starts_with('=')
    };
    let url = inner
        .match_indices('?')
        .any(|(at, _)| in_query(&inner[at + 1..]));
    let repeats = inner.char_indices().any(|(at, c)| match c {
        // After a letter it's as likely a glob's, or a name's as in `C++`.
        '*' | '+' => inner[..at].ends_with(['.', ']', ')']),
        // At the end it's as likely an empty query's.
        '?' => at + 1 < inner.len(),
        _ => false,
    });
    (!url && (repeats || inner.contains('|')))
        || inner.contains('\\')
        || inner.contains("[^")
        || inner.starts_with('^')
        || inner.ends_with('$')
        || inner.split('[').skip(1).any(|class| {
            let class = class.split(']').next().unwrap_or_default();
            class.contains("a-z") || class.contains("A-Z") || class.contains("0-9")
        })
}

/// Whether `word` reads as a qualifier, `-` or a bracket before it or not.
/// `path::Path` doesn't.
fn is_qualifier(word: &str) -> bool {
    let word = word.trim_start_matches(|c: char| !c.is_alphanumeric());
    word.split_once(':').is_some_and(|(name, value)| {
        !value.starts_with(':') && QUALIFIERS.iter().any(|q| q.eq_ignore_ascii_case(name))
    })
}

/// `text`'s words as one term. `AND`, `OR` and `NOT` are operators only in
/// capitals, which a search ignores otherwise, and a `-` only leads one that
/// leaves things out.
fn phrase(text: &str) -> Option<String> {
    let words: Vec<String> = text
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '-')))
        .map(|word| word.trim_matches('-'))
        .filter(|word| !word.is_empty())
        .map(|word| match word {
            "AND" | "OR" | "NOT" => word.to_lowercase(),
            _ => word.to_owned(),
        })
        .collect();
    match words.as_slice() {
        [] => None,
        [word] => Some(word.clone()),
        _ => Some(format!("\"{}\"", words.join(" "))),
    }
}

/// A page of results, as GitHub gave them: whether each is in scope is for
/// the caller to check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodePage {
    pub hits: Vec<CodeHit>,
    /// How many files match, over every page.
    pub total: u64,
    /// Whether GitHub ran out of time before it had looked at everything.
    pub incomplete: bool,
}

/// A file that matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeHit {
    /// `None` if GitHub named none that could be one.
    pub repo: Option<RepoName>,
    pub path: String,
    /// The commit that was indexed, if GitHub said.
    pub commit: Option<String>,
    /// Parts of the file around what matched.
    pub fragments: Vec<String>,
}

#[derive(Deserialize)]
struct Answer {
    total_count: u64,
    incomplete_results: bool,
    items: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    path: String,
    html_url: String,
    repository: Repository,
    #[serde(default)]
    text_matches: Vec<TextMatch>,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize)]
struct TextMatch {
    property: Option<String>,
    fragment: Option<String>,
}

impl From<Item> for CodeHit {
    fn from(item: Item) -> Self {
        let commit = item.html_url.split_once("/blob/").and_then(|(_, rest)| {
            let commit = rest.split('/').next()?;
            let whole = commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit());
            whole.then(|| commit.to_owned())
        });
        let content = |found: &TextMatch| found.property.as_deref() == Some("content");
        Self {
            repo: RepoName::parse_strict(&item.repository.full_name),
            path: item.path,
            commit,
            fragments: item
                .text_matches
                .into_iter()
                .filter(content)
                .filter_map(|found| found.fragment)
                .collect(),
        }
    }
}

impl Client {
    /// Page `page` of the files on default branches in `scopes` that match
    /// `text`. `None` if GitHub refuses the query. Counts against a rate limit
    /// of its own, [`CODE_SEARCH`].
    ///
    /// # Errors
    ///
    /// No scopes, which would search all of GitHub, or a request that fails.
    pub async fn search_code(
        &self,
        text: &CodeText,
        scopes: &[CodeScope],
        page: u32,
    ) -> Result<Option<CodePage>, ApiError> {
        if scopes.is_empty() {
            return Err(eyre!("a code search with nowhere to look").into());
        }
        let query = [
            ("q", text.within(scopes)),
            ("per_page", CODE_PAGE.to_string()),
            ("page", page.to_string()),
        ];
        let accept = HeaderValue::from_static("application/vnd.github.text-match+json");
        let req = self
            .get(&self.url("/search/code"))
            .query(&query)
            .headers(HeaderMap::from_iter([(ACCEPT, accept)]));
        let resp = match self.send_answered(req, "a code search").await {
            Ok(resp) => resp,
            // 400 is for one that's too long.
            Err(failed)
                if matches!(
                    failed.status,
                    Some(StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY)
                ) =>
            {
                return Ok(None);
            }
            Err(failed) => return Err(failed.err),
        };
        let answer: Answer = resp.json().await?;
        Ok(Some(CodePage {
            hits: answer.items.into_iter().map(CodeHit::from).collect(),
            total: answer.total_count,
            incomplete: answer.incomplete_results,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(text: &str) -> Result<String, BadSearch> {
        let scopes = [
            CodeScope::Repo(RepoName::new("sanic", "rings")),
            CodeScope::Owner("quodlibetor".into()),
        ];
        let text = CodeText::new(text, None, None, None)?;
        let query = text.within(&scopes);
        let text = query.strip_suffix(" repo:sanic/rings user:quodlibetor");
        Ok(text.unwrap().to_owned())
    }

    #[test]
    fn text_goes_as_words_and_phrases() {
        for (text, query) in [
            ("spin_dash", "spin_dash"),
            ("spin dash", "spin dash"),
            ("\"spin dash\" speed", "\"spin dash\" speed"),
            ("std::fs::read", "\"std fs read\""),
            ("fn spin(&self) -> Ring", "fn \"spin self\" Ring"),
            ("path::Path user:: x", "\"path Path\" user x"),
            ("\"repo:sanic/tails\"", "\"repo sanic tails\""),
            ("リング", "リング"),
        ] {
            assert_eq!(sent(text).as_deref(), Ok(query), "{text}");
        }
    }

    /// GitHub takes one as words, and finds nothing.
    #[test]
    fn a_pattern_between_slashes_is_told_from_a_path() {
        for text in [
            r"/spawn_\w+/",
            "/spin.*dash/",
            "/fn spin|dash/i",
            "rings /^use tails/",
            "\"/colou?r/\"",
            "/ring[0-9]/",
            "/[^a]b/",
            r"/a\/b/",
            "/tails$/",
            "/spawn_bl[a-z]+ing/",
            "/spin(ning)*/gi",
            "/spin|dash/ tails",
        ] {
            assert_eq!(sent(text), Err(BadSearch::Pattern), "{text}");
        }
        for (text, query) in [
            ("/src/lib", "\"src lib\""),
            ("/src/lib/", "\"src lib\""),
            ("/src/", "src"),
            ("/spin_dash/", "spin_dash"),
            ("/login?next=/home", "\"login next home\""),
            ("/login?next=/", "\"login next\""),
            ("/rings?a=1|2&b=c+d/", "\"rings a 1 2 b c d\""),
            ("/rings?/", "rings"),
            ("/tmp|/var", "\"tmp var\""),
            ("/tmp|/my", "\"tmp my\""),
            ("/spin|dash/tails", "\"spin dash tails\""),
            ("/spin|dash/ring", "\"spin dash ring\""),
            ("/spin|dash/gg", "\"spin dash gg\""),
            ("/ring*/", "ring"),
            ("/users/{id}/", "\"users id\""),
            ("/rings/*/", "rings"),
            ("/rings/[id]/", "\"rings id\""),
            ("/{id}/", "id"),
            ("/c++/", "c"),
            ("/* spin */", "spin"),
            ("/*spin*/", "spin"),
            ("// spin", "spin"),
            ("a / b* / c", "a b c"),
            ("https://sanic.zone/a?b=c", "\"https sanic zone a b c\""),
            ("spin.*dash", "\"spin dash\""),
        ] {
            assert_eq!(sent(text).as_deref(), Ok(query), "{text}");
        }
    }

    #[test]
    fn scopes_go_in_as_many_queries_as_the_text_leaves_room_for() {
        let scopes: Vec<_> = (0..200)
            .map(|n| CodeScope::Repo(RepoName::new("sanic", &format!("ring-{n}"))))
            .collect();
        let short = CodeText::new("x", None, None, None).unwrap();
        let long = "spin ".repeat(50);
        let long = CodeText::new(&long, Some(&"d/".repeat(50)), Some("rs"), None).unwrap();
        for text in [&short, &long] {
            let queries = text.split(&scopes);
            assert_eq!(queries.concat(), scopes);
            for query in &queries {
                assert!(text.within(query).len() <= 1000);
            }
            // None could have held the next one's first.
            for pair in queries.windows(2) {
                let mut more = pair[0].clone();
                more.push(pair[1][0].clone());
                assert!(text.within(&more).len() > 1000);
            }
        }
        assert!(long.split(&scopes).len() > short.split(&scopes).len());

        // Text can leave no room at all.
        let full = CodeText::new(&"\u{20000}".repeat(MAX_TEXT), None, None, None).unwrap();
        assert!(full.split(&scopes).is_empty());
    }

    /// Whatever the text is, where to look stays what it was.
    #[test]
    fn text_cant_say_where_to_look() {
        for text in [
            "x repo:evil/x",
            "x REPO:evil/x",
            "x -repo:sanic/rings",
            "x (org:evil",
            "x\nuser:evil",
            "x\u{a0}user:evil",
            "x path:/",
            "language:rust",
        ] {
            assert_eq!(sent(text), Err(BadSearch::Qualifier), "{text}");
        }
        for (text, query) in [
            ("x OR y", "x or y"),
            ("x NOT y AND z", "x not y and z"),
            ("x -y --z", "x y z"),
            ("x\" OR repo:evil/x", "x \"or repo evil x\""),
            ("x\" repo:evil/x \"", "x \"repo evil x\""),
            ("x\\\" y:z", "x \"y z\""),
            ("xrepo:evil/x", "\"xrepo evil x\""),
            ("x%20repo:evil/x&q=y", "\"x 20repo evil x q y\""),
        ] {
            assert_eq!(sent(text).as_deref(), Ok(query), "{text}");
        }
        assert_eq!(sent(" \"\" -- ::"), Err(BadSearch::Empty));
        assert_eq!(sent(&"é".repeat(MAX_TEXT)).map(|_| ()), Ok(()));
        assert_eq!(sent(&"é".repeat(MAX_TEXT + 1)), Err(BadSearch::TooLong));
    }

    #[test]
    fn the_other_fields_hold_only_what_they_name() {
        let text = CodeText::new("x", Some("src/a-b"), Some(".rs"), Some("Common Lisp"));
        assert_eq!(
            text.unwrap().query,
            "x path:\"src/a-b\" extension:rs language:\"Common Lisp\""
        );
        let path = |path| CodeText::new("x", Some(path), None, None);
        let extension = |extension| CodeText::new("x", None, Some(extension), None);
        let language = |language| CodeText::new("x", None, None, Some(language));
        for bad in ["", "a\" repo:evil/x", "a repo:evil/x", "a\nb", "a:b", "-a"] {
            assert_eq!(path(bad), Err(BadSearch::Path), "{bad}");
            assert_eq!(extension(bad), Err(BadSearch::Extension), "{bad}");
        }
        for bad in ["", " ", "a\" repo:evil/x", "a repo:evil", "a\nb"] {
            assert_eq!(language(bad), Err(BadSearch::Language), "{bad}");
        }
    }
}
