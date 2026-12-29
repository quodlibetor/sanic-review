//! How your local copies of your own PRs compare with what's pushed: what a
//! checkout is asked with, the contract a tool answers in, and what an
//! answer comes to beside the PR as stored.
//!
//! The contract is published in `docs/local-state.md`, with a JSON Schema
//! beside it; the tests here hold both to [`parse`].

use std::{collections::HashMap, path::PathBuf, time::SystemTime};

use color_eyre::eyre::{Result, WrapErr, bail};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::{pr::PrKey, repo::RepoName};

/// The contract's version, the only one [`parse`] takes.
const VERSION: u64 = 1;

/// The most `generated_sections` an answer may have, as the schema says.
const MOST_SECTIONS: usize = 32;

/// What says how a checkout's local copies compare: `local.command`, or its
/// own under `local.checkouts`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LocalTool {
    /// The built-in, which reads the checkout's branches with git.
    #[default]
    Git,
    /// Nothing: the checkout isn't asked.
    Off,
    /// A program and its arguments, which print the contract's JSON.
    Command(Vec<String>),
}

impl LocalTool {
    /// What the dashboard calls it: `git`, or the program's file name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Git => "git",
            Self::Off => "nothing",
            Self::Command(argv) => argv.first().map_or("", |program| {
                program.rsplit('/').next().unwrap_or(program.as_str())
            }),
        }
    }
}

/// A checkout that profiles' `repos` name, and what to ask it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCheckout {
    pub path: PathBuf,
    /// The repositories it's of: more than one only where entries name
    /// different remotes of it.
    pub repos: Vec<RepoName>,
    pub tool: LocalTool,
}

/// How a local copy compares with the PR's pushed head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    Same,
    Rebased,
    Ahead,
    Behind,
    Changed,
    Conflict,
    Unknown,
}

impl Code {
    /// Which of several checkouts' copies is said first: the one that asks
    /// the most of you.
    fn rank(self) -> u8 {
        match self {
            Self::Conflict => 0,
            Self::Changed => 1,
            Self::Ahead => 2,
            Self::Unknown => 3,
            Self::Behind => 4,
            Self::Rebased => 5,
            Self::Same => 6,
        }
    }
}

/// A local copy of a PR, as a tool or the built-in tells it. The texts come
/// from outside: they're only ever shown or compared.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LocalCopy {
    pub code: Code,
    /// The PR head it was compared with.
    #[serde(default, deserialize_with = "given")]
    pub pushed_head: Option<String>,
    #[serde(default, deserialize_with = "given")]
    pub commit: Option<String>,
    #[serde(default, deserialize_with = "given")]
    pub change: Option<String>,
    /// What the tool would write to the PR, less what it generates.
    #[serde(default, deserialize_with = "given")]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "given")]
    pub body: Option<String>,
    /// How many local copies there are, this being the one picked.
    #[serde(default, deserialize_with = "given")]
    pub copies: Option<u32>,
    /// Why the code is `unknown`.
    #[serde(default, deserialize_with = "given")]
    pub reason: Option<String>,
}

impl LocalCopy {
    /// One with nothing to say but `code`.
    #[must_use]
    pub fn new(code: Code) -> Self {
        Self {
            code,
            pushed_head: None,
            commit: None,
            change: None,
            title: None,
            body: None,
            copies: None,
            reason: None,
        }
    }

    fn check(&self) -> Result<()> {
        for (name, sha) in [("pushed_head", &self.pushed_head), ("commit", &self.commit)] {
            if sha.as_deref().is_some_and(|sha| !is_full_sha(sha)) {
                bail!("`{name}` isn't a full SHA");
            }
        }
        if self.pushed_head.is_none() && !matches!(self.code, Code::Unknown | Code::Conflict) {
            bail!("`pushed_head` is missing");
        }
        if self.copies == Some(0) {
            bail!("`copies` is 0");
        }
        Ok(())
    }
}

/// A key that may be left out, but isn't null when it's there.
fn given<'de, D: Deserializer<'de>, T: Deserialize<'de>>(from: D) -> Result<Option<T>, D::Error> {
    T::deserialize(from).map(Some)
}

/// Whether `text` is a whole commit id, SHA-1 or SHA-256, as git writes it.
#[must_use]
pub fn is_full_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// What a tool said of a checkout.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The PRs with a local copy.
    pub copies: HashMap<PrKey, LocalCopy>,
    /// The first and last line of each section the tool adds to a PR's body.
    pub sections: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct RawVersion {
    version: u64,
}

#[derive(Deserialize)]
struct RawReport {
    pull_requests: Vec<Map<String, Value>>,
    #[serde(default)]
    generated_sections: Vec<(String, String)>,
}

#[derive(Deserialize)]
struct RawEntry {
    url: String,
    #[serde(default)]
    local: Option<Map<String, Value>>,
}

/// An object as a struct, which serde would also read from an array.
fn object<T: DeserializeOwned>(from: Map<String, Value>) -> Result<T> {
    serde_json::from_value(Value::Object(from)).wrap_err("reading its JSON")
}

/// Reads a tool's output about a checkout of `repos`. Anything the contract
/// doesn't allow fails the whole of it; a PR of another repository, or a URL
/// that isn't a PR's on github.com, is only left out.
pub fn parse(text: &[u8], repos: &[RepoName]) -> Result<Report> {
    let whole: Map<String, Value> = serde_json::from_slice(text).wrap_err("reading its JSON")?;
    let RawVersion { version } = object(whole.clone())?;
    if version != VERSION {
        bail!("it answers in version {version} of the contract, not {VERSION}");
    }
    let raw: RawReport = object(whole)?;
    let line = |marker: &String| !marker.is_empty() && !marker.contains(['\r', '\n']);
    if raw.generated_sections.len() > MOST_SECTIONS
        || !raw
            .generated_sections
            .iter()
            .all(|(start, end)| line(start) && line(end))
    {
        bail!("`generated_sections` isn't up to {MOST_SECTIONS} pairs of whole lines");
    }
    let mut seen = std::collections::HashSet::new();
    let mut copies = HashMap::new();
    for entry in raw.pull_requests {
        let RawEntry { url, local } = object(entry)?;
        let copy: Option<LocalCopy> = local.map(object).transpose()?;
        if let Some(copy) = &copy {
            copy.check()?;
        }
        let Some(key) = pr_of(&url).filter(|key| repos.contains(&key.repo)) else {
            continue;
        };
        if !seen.insert(key.clone()) {
            bail!("it lists {} twice", key.url());
        }
        if let Some(copy) = copy {
            copies.insert(key, copy);
        }
    }
    Ok(Report {
        copies,
        sections: raw.generated_sections,
    })
}

/// The PR whose page `url` is, and nothing under it or after it.
fn pr_of(url: &str) -> Option<PrKey> {
    let key = PrKey::parse_ref(url).ok()?;
    key.url().eq_ignore_ascii_case(url).then_some(key)
}

/// `body` as it's compared: less the last complete section of each of
/// `sections`, with LF line ends and no spaces at the end of a line, and
/// trimmed. What's on either side of a section is left a paragraph apart.
fn comparable(body: &str, sections: &[(String, String)]) -> String {
    let body = body.replace("\r\n", "\n");
    let mut lines: Vec<&str> = body.split('\n').map(|l| l.trim_end_matches(' ')).collect();
    for (start, end) in sections {
        let (start, end) = (start.trim_end_matches(' '), end.trim_end_matches(' '));
        let Some(last) = lines.iter().rposition(|line| *line == end) else {
            continue;
        };
        let Some(first) = lines[..last].iter().rposition(|line| *line == start) else {
            continue;
        };
        let blank = |line: &&&str| line.trim().is_empty();
        let before = first - lines[..first].iter().rev().take_while(blank).count();
        let after = last + 1 + lines[last + 1..].iter().take_while(blank).count();
        let gap = (before > 0 && after < lines.len()).then_some("");
        lines.splice(before..after, gap);
    }
    lines.join("\n").trim().to_owned()
}

/// The last whole answer about a checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub report: Report,
    /// When asking for it began.
    pub at: SystemTime,
    /// For each PR whose title or body it gives, when an answer first gave
    /// them as they are.
    pub described: HashMap<PrKey, SystemTime>,
}

impl Answer {
    /// `report`, which was asked for `at`, after `before`.
    #[must_use]
    pub fn new(report: Report, at: SystemTime, before: Option<&Self>) -> Self {
        let words = |copy: &LocalCopy| (copy.title.clone(), copy.body.clone());
        let described = report
            .copies
            .iter()
            .filter(|(_, copy)| copy.title.is_some() || copy.body.is_some())
            .map(|(key, copy)| {
                let since = before
                    .filter(|b| b.report.copies.get(key).map(words) == Some(words(copy)))
                    .and_then(|b| b.described.get(key).copied());
                (key.clone(), since.unwrap_or(at))
            })
            .collect();
        Self {
            report,
            at,
            described,
        }
    }
}

/// Why a checkout couldn't be asked, the last time it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub why: String,
    pub at: SystemTime,
}

/// A checkout that's asked, and what came of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub checkout: LocalCheckout,
    /// `None` until it first answers.
    pub answer: Option<Answer>,
    /// Set while the latest try failed; the answer is then from before.
    pub failed: Option<Failure>,
}

/// Every checkout that's asked, in the config's order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Locals(pub Vec<Asked>);

/// A PR of yours as stored, which local copies are held against.
#[derive(Debug, Clone, Copy)]
pub struct StoredPr<'a> {
    pub key: &'a PrKey,
    pub head_sha: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    /// When GitHub last answered for it, if what's stored is the whole
    /// answer.
    pub fetched: Option<SystemTime>,
}

/// A tag for what your local copy has that the PR hasn't. Its words are
/// the web crate's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalTag {
    /// Local has all that's pushed, and more.
    Unpushed,
    /// They differ, and nothing says which is newer.
    Differs,
    /// The local copy has conflicts.
    Conflict,
    /// The title or body you'd push isn't the PR's.
    Description,
}

/// Which of the title and body a local copy has otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Edited {
    pub title: bool,
    pub body: bool,
}

/// What one checkout says of a PR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Said<'a> {
    pub asked: &'a Asked,
    /// `None` with no local copy, or no answer yet.
    pub copy: Option<&'a LocalCopy>,
    /// It was compared with another head than the one stored.
    pub outdated: bool,
    pub edited: Edited,
}

impl Said<'_> {
    /// Its code, unless it's out of date. A conflict never is: it's worth
    /// saying whatever was pushed.
    fn standing(&self) -> Option<Code> {
        let code = self.copy?.code;
        (!self.outdated || code == Code::Conflict).then_some(code)
    }

    fn code_tag(&self) -> Option<LocalTag> {
        match self.standing()? {
            Code::Ahead => Some(LocalTag::Unpushed),
            Code::Changed => Some(LocalTag::Differs),
            Code::Conflict => Some(LocalTag::Conflict),
            Code::Same | Code::Rebased | Code::Behind | Code::Unknown => None,
        }
    }

    /// Those with a tag to show come first, then other copies, then none.
    fn rank(&self) -> (bool, bool, u8) {
        (
            self.copy.is_none(),
            self.standing().is_none(),
            self.copy.map_or(u8::MAX, |copy| copy.code.rank()),
        )
    }
}

impl Locals {
    /// What each checkout of `pr`'s repository says of it, the one that asks
    /// the most of you first.
    #[must_use]
    pub fn of(&self, pr: &StoredPr<'_>) -> Vec<Said<'_>> {
        let mut said: Vec<Said<'_>> = self
            .0
            .iter()
            .filter(|asked| asked.checkout.repos.contains(&pr.key.repo))
            .map(|asked| said(asked, pr))
            .collect();
        said.sort_by_key(Said::rank);
        said
    }
}

fn said<'a>(asked: &'a Asked, pr: &StoredPr<'_>) -> Said<'a> {
    let none = Said {
        asked,
        copy: None,
        outdated: false,
        edited: Edited::default(),
    };
    let Some(answer) = &asked.answer else {
        return none;
    };
    let Some(copy) = answer.report.copies.get(pr.key) else {
        return none;
    };
    let outdated = copy
        .pushed_head
        .as_deref()
        .is_some_and(|head| head != pr.head_sha);
    // A push can edit both, so what was stored before these words were
    // first seen may only be waiting for the next sync.
    let settled = answer
        .described
        .get(pr.key)
        .zip(pr.fetched)
        .is_some_and(|(since, fetched)| fetched >= *since);
    let mut edited = Edited::default();
    if settled && !outdated {
        let sections = &answer.report.sections;
        edited.title = copy
            .title
            .as_deref()
            .is_some_and(|title| title.trim() != pr.title.trim());
        edited.body = copy
            .body
            .as_deref()
            .is_some_and(|body| comparable(body, &[]) != comparable(pr.body, sections));
    }
    Said {
        copy: Some(copy),
        outdated,
        edited,
        ..none
    }
}

/// The tags of a PR that checkouts `said` this of: at most one for its
/// code, the first's, and one for its description.
#[must_use]
pub fn tags(said: &[Said<'_>]) -> Vec<LocalTag> {
    let code = said.iter().find_map(Said::code_tag);
    let described = said.iter().any(|s| s.edited != Edited::default());
    code.into_iter()
        .chain(described.then_some(LocalTag::Description))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use serde_json::json;

    use super::*;

    const DOC: &str = include_str!("../../../docs/local-state.md");
    const SCHEMA: &str = include_str!("../../../docs/local-state.schema.json");
    const HEAD: &str = "57935f007c1c2c0f6b8d5a4e0b3a1f9e8d7c6b5a";
    const OLD: &str = "7657936e1b7b43cdd9653377c40f33b6a1eeaff7";
    const URL: &str = "https://github.com/sanic-hq/services/pull/12";

    fn repo() -> RepoName {
        RepoName::new("sanic-hq", "services")
    }

    fn read(value: &Value) -> Result<Report> {
        parse(value.to_string().as_bytes(), &[repo()])
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// An answer with only this `local`, for [`URL`].
    fn only(local: &Value) -> Value {
        json!({ "version": 1, "pull_requests": [{ "url": URL, "local": local }] })
    }

    /// Whether `value` is what `schema`, a part of `root`, describes. It knows
    /// only the keywords the published schema has, and panics on any other.
    fn fits(schema: &Value, value: &Value, root: &Value) -> bool {
        let int = |v: &Value| v.as_i64().unwrap();
        let len = |v: &Value| i64::try_from(v.as_array().unwrap().len()).unwrap();
        let sub = |part: &Value| fits(part, value, root);
        let word = |key: &str| {
            let word = value.as_str().unwrap();
            match key {
                "^[^\\r\\n]+$" => !word.is_empty() && !word.contains(['\r', '\n']),
                "^([0-9a-f]{40}|[0-9a-f]{64})$" => {
                    let hex = |c| matches!(c, '0'..='9' | 'a'..='f');
                    matches!(word.len(), 40 | 64) && word.chars().all(hex)
                }
                _ => panic!("a pattern this doesn't know: {key}"),
            }
        };
        let schema = schema.as_object().unwrap();
        schema.iter().all(|(key, says)| match key.as_str() {
            "$schema" | "$defs" | "title" | "description" | "else" => true,
            "$ref" => {
                let at = says.as_str().unwrap().strip_prefix('#').unwrap();
                sub(root.pointer(at).unwrap())
            }
            "type" => match says.as_str().unwrap() {
                "object" => value.is_object(),
                "array" => value.is_array(),
                "string" => value.is_string(),
                "integer" => value.is_i64() || value.is_u64(),
                "null" => value.is_null(),
                other => panic!("a type this doesn't know: {other}"),
            },
            "const" => value == says,
            "enum" => says.as_array().unwrap().contains(value),
            "oneOf" => says.as_array().unwrap().iter().filter(|s| sub(s)).count() == 1,
            "if" => sub(says) || sub(&schema["else"]),
            // The rest say nothing of a value of another type.
            "required" => value.as_object().is_none_or(|value| {
                let mut names = says.as_array().unwrap().iter();
                names.all(|name| value.contains_key(name.as_str().unwrap()))
            }),
            "properties" => value.as_object().is_none_or(|value| {
                let mut parts = says.as_object().unwrap().iter();
                parts.all(|(name, part)| value.get(name).is_none_or(|v| fits(part, v, root)))
            }),
            "items" => value
                .as_array()
                .is_none_or(|items| items.iter().all(|item| fits(says, item, root))),
            "minItems" => !value.is_array() || len(value) >= int(says),
            "maxItems" => !value.is_array() || len(value) <= int(says),
            "minimum" => !value.is_i64() || int(value) >= int(says),
            "maximum" => !value.is_i64() || int(value) <= int(says),
            "pattern" => !value.is_string() || word(says.as_str().unwrap()),
            other => panic!("a keyword this doesn't know: {other}"),
        })
    }

    #[test]
    fn the_documents_examples_are_what_the_schema_and_the_parser_take() {
        let schema: Value = serde_json::from_str(SCHEMA).unwrap();
        let blocks = DOC.split("```json\n").skip(1);
        let examples: Vec<&str> = blocks.map(|b| b.split("```").next().unwrap()).collect();
        assert!(examples.len() > 1);
        for example in &examples {
            let value: Value = serde_json::from_str(example).unwrap();
            assert!(fits(&schema, &value, &schema), "{example}");
            parse(example.as_bytes(), &[repo()]).unwrap();
        }
        let first = parse(examples[0].as_bytes(), &[repo()]).unwrap();
        let copy = &first.copies[&PrKey::parse_url(URL).unwrap()];
        assert_eq!(copy.code, Code::Changed);
        assert_eq!(copy.pushed_head.as_deref(), Some(HEAD));
        assert_eq!(first.sections.len(), 1);
    }

    #[test]
    fn the_schema_and_the_parser_agree_on_what_is_an_answer() {
        let schema: Value = serde_json::from_str(SCHEMA).unwrap();
        let with = |key: &str, value: Value| {
            let mut local = json!({ "code": "changed", "pushed_head": HEAD });
            local[key] = value;
            only(&local)
        };
        let sections =
            |s: Value| json!({ "version": 1, "pull_requests": [], "generated_sections": s });
        let mut good = vec![
            only(&Value::Null),
            json!({ "version": 1, "pull_requests": [{ "url": URL }] }),
            json!({ "version": 1, "pull_requests": [{ "url": "not a URL" }] }),
            json!({ "version": 1, "pull_requests": [], "more": [1] }),
            only(&json!({ "code": "unknown" })),
            only(&json!({ "code": "conflict" })),
            with("pushed_head", json!("a".repeat(64))),
            with("commit", json!(OLD)),
            with("change", json!("")),
            with("copies", json!(2)),
            with("copies", json!(u32::MAX)),
            with("more", json!(null)),
            sections(json!([])),
            sections(json!(vec![["a", "b"]; 32])),
        ];
        for code in [
            "same", "rebased", "ahead", "behind", "changed", "conflict", "unknown",
        ] {
            good.push(only(&json!({ "code": code, "pushed_head": HEAD })));
        }
        for value in &good {
            assert!(fits(&schema, value, &schema), "the schema refuses {value}");
            read(value).unwrap_or_else(|err| panic!("{err:#}: {value}"));
        }
        let mut bad = vec![
            json!([]),
            json!({}),
            json!({ "version": 1 }),
            json!({ "pull_requests": [] }),
            json!({ "version": 2, "pull_requests": [] }),
            json!({ "version": "1", "pull_requests": [] }),
            json!({ "version": 1, "pull_requests": null }),
            json!({ "version": 1, "pull_requests": [{}] }),
            json!({ "version": 1, "pull_requests": [[URL]] }),
            json!({ "version": 1, "pull_requests": [{ "url": 12 }] }),
            only(&json!("same")),
            only(&json!(["same", HEAD])),
            only(&json!({ "pushed_head": HEAD })),
            only(&json!({ "code": "sideways", "pushed_head": HEAD })),
            only(&json!({ "code": "Same", "pushed_head": HEAD })),
            with("copies", json!(0)),
            with("copies", json!(-1)),
            with("copies", json!(1.5)),
            with("copies", json!(4_294_967_296_u64)),
            with("pushed_head", json!(&HEAD[..12])),
            with("pushed_head", json!(HEAD.to_uppercase())),
            with("commit", json!("--output=ring")),
            sections(json!(null)),
            sections(json!([["a"]])),
            sections(json!([["a", "b", "c"]])),
            sections(json!([["", "b"]])),
            sections(json!([["a", "b\nc"]])),
            sections(json!(vec![["a", "b"]; 33])),
        ];
        for code in ["same", "rebased", "ahead", "behind", "changed"] {
            bad.push(only(&json!({ "code": code })));
        }
        for key in [
            "pushed_head",
            "commit",
            "change",
            "title",
            "body",
            "copies",
            "reason",
        ] {
            bad.push(with(key, Value::Null));
            bad.push(with(key, json!({})));
        }
        for value in &bad {
            assert!(!fits(&schema, value, &schema), "the schema takes {value}");
            assert!(read(value).is_err(), "the parser takes {value}");
        }
    }

    #[test]
    fn only_prs_of_the_checkouts_repository_count() {
        let local = json!({ "code": "conflict" });
        for url in [
            "https://github.com/sanic-hq/loops/pull/12",
            "https://github.com.evil.example/sanic-hq/services/pull/12",
            "https://evil.example/sanic-hq/services/pull/12",
            "http://github.com/sanic-hq/services/pull/12",
            "https://github.com/sanic-hq/services/pull/12/files",
            "https://github.com/sanic-hq/services/pull/12#top",
            "https://github.com/sanic-hq/services/issues/12",
            "sanic-hq/services#12",
            "javascript:alert(1)",
            "",
        ] {
            let value = json!({ "version": 1, "pull_requests": [{ "url": url, "local": local }] });
            assert!(read(&value).unwrap().copies.is_empty(), "{url}");
        }
        let cased = URL.replace("sanic-hq", "Sanic-HQ");
        let value = json!({ "version": 1, "pull_requests": [{ "url": cased, "local": local }] });
        assert_eq!(read(&value).unwrap().copies.len(), 1);
        let entry = json!({ "url": URL, "local": local });
        let twice = json!({ "version": 1, "pull_requests": [entry, entry] });
        assert!(read(&twice).is_err());
    }

    #[test]
    fn a_body_is_compared_less_the_last_section_and_spacing() {
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        let rings = [pair("<!-- rings -->", "<!-- /rings -->")];
        let section = "<!-- rings -->\n- #1\n<!-- /rings -->";
        for (live, local) in [
            ("Spin.", "Spin."),
            ("Spin.  \r\n\r\nLoop. \r\n", "Spin.\n\nLoop."),
            (&format!("Spin.\n\n{section}"), "Spin."),
            (
                &format!("Spin.\r\n\r\n{}\r\n", section.replace('\n', "\r\n")),
                "Spin.",
            ),
            (section, ""),
            (&format!("Spin.\n\n{section}\n\nLoop."), "Spin.\n\nLoop."),
            (&format!("{section}\n\nLoop."), "Loop."),
            // Only the last one is the tool's.
            (&format!("{section}\n\n{section}"), section),
            // Not a whole section, or not alone on its lines.
            ("Spin.\n<!-- rings -->\n- #1", "Spin.\n<!-- rings -->\n- #1"),
            (
                "a <!-- rings -->\n<!-- /rings -->",
                "a <!-- rings -->\n<!-- /rings -->",
            ),
            (
                "<!-- /rings -->\n<!-- rings -->",
                "<!-- /rings -->\n<!-- rings -->",
            ),
        ] {
            assert_eq!(comparable(live, &rings), comparable(local, &[]), "{live:?}");
        }
        assert_ne!(
            comparable("Spin.\tNow", &rings),
            comparable("Spin. Now", &[])
        );
        assert_eq!(
            comparable("Spin.\n\na\nb\n\nc\nd", &[pair("a", "b"), pair("c", "d")]),
            "Spin."
        );
    }

    fn asked(path: &str, copy: Option<LocalCopy>) -> Asked {
        let key = PrKey::parse_url(URL).unwrap();
        let report = Report {
            copies: copy.map(|copy| (key, copy)).into_iter().collect(),
            sections: Vec::new(),
        };
        Asked {
            checkout: LocalCheckout {
                path: path.into(),
                repos: vec![repo()],
                tool: LocalTool::Git,
            },
            answer: Some(Answer::new(report, at(100), None)),
            failed: None,
        }
    }

    fn compared(code: Code, head: &str) -> LocalCopy {
        LocalCopy {
            pushed_head: Some(head.into()),
            ..LocalCopy::new(code)
        }
    }

    fn described(copy: LocalCopy, title: &str, body: &str) -> LocalCopy {
        LocalCopy {
            title: Some(title.into()),
            body: Some(body.into()),
            ..copy
        }
    }

    /// The tags of [`URL`]'s PR, fetched at `fetched`, titled and described
    /// "Spin".
    fn tags_at(fetched: Option<u64>, asked: Vec<Asked>) -> Vec<LocalTag> {
        let key = PrKey::parse_url(URL).unwrap();
        let locals = Locals(asked);
        tags(&locals.of(&StoredPr {
            key: &key,
            head_sha: HEAD,
            title: "Spin",
            body: "Spin",
            fetched: fetched.map(at),
        }))
    }

    #[test]
    fn a_code_has_a_tag_only_for_what_isnt_pushed_and_only_on_the_stored_head() {
        for (code, tag) in [
            (Code::Same, None),
            (Code::Rebased, None),
            (Code::Behind, None),
            (Code::Unknown, None),
            (Code::Ahead, Some(LocalTag::Unpushed)),
            (Code::Changed, Some(LocalTag::Differs)),
            (Code::Conflict, Some(LocalTag::Conflict)),
        ] {
            let said = |head| tags_at(None, vec![asked("a", Some(compared(code, head)))]);
            assert_eq!(said(HEAD), Vec::from_iter(tag), "{code:?}");
            let old = tag.filter(|tag| *tag == LocalTag::Conflict);
            assert_eq!(said(OLD), Vec::from_iter(old), "{code:?} of another head");
        }
        let conflict = LocalCopy::new(Code::Conflict);
        let tags = tags_at(None, vec![asked("a", Some(conflict))]);
        assert_eq!(tags, [LocalTag::Conflict]);
        assert_eq!(tags_at(None, vec![asked("a", None)]), []);
    }

    #[test]
    fn of_several_checkouts_the_one_that_asks_most_is_first() {
        let one = |path, code, head| asked(path, Some(compared(code, head)));
        let locals = vec![
            asked("none", None),
            one("same", Code::Same, HEAD),
            one("old", Code::Changed, OLD),
            one("ahead", Code::Ahead, HEAD),
            one("changed", Code::Changed, HEAD),
            one("conflict", Code::Conflict, OLD),
        ];
        assert_eq!(tags_at(None, locals.clone()), [LocalTag::Conflict]);
        assert_eq!(tags_at(None, locals[..5].to_vec()), [LocalTag::Differs]);
        let key = PrKey::parse_url(URL).unwrap();
        let locals = Locals(locals);
        let stored = StoredPr {
            key: &key,
            head_sha: HEAD,
            title: "",
            body: "",
            fetched: None,
        };
        let paths: Vec<_> = locals
            .of(&stored)
            .iter()
            .map(|s| s.asked.checkout.path.clone())
            .collect();
        assert_eq!(
            paths,
            ["conflict", "changed", "ahead", "same", "old", "none"].map(PathBuf::from)
        );
    }

    #[test]
    fn a_description_is_compared_only_with_one_fetched_since_it_was_seen() {
        let edited = |head, title, body| {
            vec![asked(
                "a",
                Some(described(compared(Code::Same, head), title, body)),
            )]
        };
        let tag = [LocalTag::Description];
        assert_eq!(tags_at(Some(100), edited(HEAD, "Spin", "Loop")), tag);
        assert_eq!(tags_at(Some(100), edited(HEAD, "Loop", "Spin")), tag);
        assert_eq!(tags_at(Some(100), edited(HEAD, "Spin ", "Spin\r\n")), []);
        // Not stored whole, or from before the words were seen, or of a PR
        // that was pushed since.
        assert_eq!(tags_at(None, edited(HEAD, "Loop", "Loop")), []);
        assert_eq!(tags_at(Some(99), edited(HEAD, "Loop", "Loop")), []);
        assert_eq!(tags_at(Some(100), edited(OLD, "Loop", "Loop")), []);
        // With a tag for the code beside it.
        let both = described(compared(Code::Ahead, HEAD), "Loop", "Spin");
        assert_eq!(
            tags_at(Some(100), vec![asked("a", Some(both))]),
            [LocalTag::Unpushed, LocalTag::Description]
        );
    }

    #[test]
    fn an_answer_keeps_when_its_words_were_first_seen() {
        let key = PrKey::parse_url(URL).unwrap();
        let report = |title: &str| Report {
            copies: [(
                key.clone(),
                described(compared(Code::Same, HEAD), title, "b"),
            )]
            .into(),
            sections: Vec::new(),
        };
        let first = Answer::new(report("Spin"), at(10), None);
        let again = Answer::new(report("Spin"), at(20), Some(&first));
        assert_eq!((again.at, again.described[&key]), (at(20), at(10)));
        let edited = Answer::new(report("Loop"), at(30), Some(&again));
        assert_eq!(edited.described[&key], at(30));
    }
}
