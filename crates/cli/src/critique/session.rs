//! What a review's session contained, from the files its run left: to check
//! what its agent says about it, and to measure what it doesn't.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use color_eyre::eyre::{Result, WrapErr};
use sanic_runner::prompt;
use sanic_store::RunContext;
use serde::Serialize;
use serde_json::Value;

use super::ask::{Evidence, Item, Source};

/// The fewest characters a quote needs to say anything about where it's from.
const TELLING: usize = 10;

/// How much of a failed call's answer is given.
const FAILURE: usize = 300;

/// A session's `stream-json` messages, by line.
pub struct Transcript {
    pub path: PathBuf,
    events: Vec<(usize, Value)>,
}

impl Transcript {
    fn read(path: &Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).wrap_err_with(|| format!("reading {}", path.display())),
        };
        let parsed = |(n, line)| Some((n + 1, serde_json::from_str(line).ok()?));
        Ok(Some(Self {
            path: path.to_owned(),
            events: text.lines().enumerate().filter_map(parsed).collect(),
        }))
    }

    /// The question's, if it got as far as one.
    pub fn of_question(dir: &Path) -> Result<Option<Self>> {
        Self::read(&super::ask::transcript(dir))
    }

    fn system(&self, subtype: &str) -> Option<&Value> {
        let mut events = self.events.iter().map(|(_, event)| event);
        events.find(|e| e["type"] == "system" && e["subtype"] == subtype)
    }

    pub fn session_id(&self) -> Option<&str> {
        self.system("init")?["session_id"].as_str()
    }

    /// What its session had cost when it ended, by Claude Code's estimate.
    fn total_cost(&self) -> Option<f64> {
        self.result()?["total_cost_usd"].as_f64()
    }

    pub fn model(&self) -> Option<&str> {
        self.system("init")?["model"].as_str()
    }

    pub fn claude_code(&self) -> Option<&str> {
        self.system("init")?["claude_code_version"].as_str()
    }

    fn compacted(&self) -> bool {
        self.system("compact_boundary").is_some()
    }

    fn result(&self) -> Option<&Value> {
        let mut events = self.events.iter().rev().map(|(_, event)| event);
        events.find(|event| event["type"] == "result")
    }

    /// Each block of its messages, with its line and message.
    fn blocks(&self) -> impl Iterator<Item = (usize, &Value, &Value)> {
        self.events.iter().flat_map(|(line, event)| {
            let blocks = event["message"]["content"].as_array().into_iter().flatten();
            blocks.map(move |block| (*line, event, block))
        })
    }
}

/// The text of a tool's answer.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let texts: Vec<_> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
            texts.join("\n")
        }
        _ => String::new(),
    }
}

/// Where some text of a session is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Place {
    pub file: PathBuf,
    /// Its line, in a transcript.
    pub line: Option<usize>,
    /// The tool whose call or answer it is.
    pub tool: Option<String>,
}

struct Piece {
    place: Place,
    call: Option<String>,
    /// Its text with whitespace evened out, and that without the line numbers
    /// `Read` puts before each line.
    text: String,
    unnumbered: String,
}

fn evened(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn unnumbered(text: &str) -> String {
    let line = |line: &str| {
        let rest = line
            .trim_start()
            .trim_start_matches(|c: char| c.is_ascii_digit());
        let rest = rest.strip_prefix(['\t', '→']);
        rest.map_or_else(|| line.to_owned(), str::to_owned)
    };
    evened(&text.lines().map(line).collect::<Vec<_>>().join("\n"))
}

/// The files of a review's run, and of those whose sessions it goes on in.
pub struct Material {
    /// The run's own sessions, in order.
    pub own: Vec<Transcript>,
    earlier: Vec<Transcript>,
    pieces: Vec<Piece>,
}

impl Material {
    /// `dirs` are the run dirs, the review's own first.
    pub fn read(dirs: &[PathBuf]) -> Result<Self> {
        let mut material = Self {
            own: Vec::new(),
            earlier: Vec::new(),
            pieces: Vec::new(),
        };
        for (n, dir) in dirs.iter().enumerate() {
            for name in ["system.md", "prompt.md", "prompt.2.md"] {
                let file = dir.join(name);
                if let Ok(text) = std::fs::read_to_string(&file) {
                    let place = Place {
                        file,
                        line: None,
                        tool: None,
                    };
                    material.add(place, None, &text);
                }
            }
            for name in ["transcript.jsonl", "transcript.2.jsonl"] {
                if let Some(transcript) = Transcript::read(&dir.join(name))? {
                    material.add_messages(&transcript);
                    let list = if n == 0 {
                        &mut material.own
                    } else {
                        &mut material.earlier
                    };
                    list.push(transcript);
                }
            }
        }
        Ok(material)
    }

    /// The session `id` of the run's own.
    pub fn session(&self, id: &str) -> Option<&Transcript> {
        self.own.iter().find(|t| t.session_id() == Some(id))
    }

    /// What the session that the run went on in had cost, by the latest of the
    /// earlier runs that says.
    fn cost_before(&self) -> f64 {
        let latest = self.earlier.first().and_then(|t| t.path.parent());
        let of_latest = |t: &&Transcript| t.path.parent() == latest;
        let mut runs = self.earlier.iter().filter(of_latest).rev();
        runs.find_map(Transcript::total_cost).unwrap_or(0.0)
    }

    /// What `question`, a further turn in the session `asked` of the run's own,
    /// took by itself.
    pub fn usage_of(&self, question: Option<&Transcript>, asked: Option<&str>) -> Usage {
        let mut own = self.own.iter().rev();
        let asked = own.find(|t| t.session_id() == asked && t.total_cost().is_some());
        let before = asked.and_then(Transcript::total_cost).unwrap_or(0.0);
        Usage::of(question, before)
    }

    fn add(&mut self, place: Place, call: Option<String>, text: &str) {
        let (text, unnumbered) = (evened(text), unnumbered(text));
        self.pieces.push(Piece {
            place,
            call,
            text,
            unnumbered,
        });
    }

    /// What the agent and its subagents did and were told. What they only said
    /// is no evidence, and neither is the review they gave.
    fn add_messages(&mut self, transcript: &Transcript) {
        let tools = tools(transcript);
        for (line, event, block) in transcript.blocks() {
            let place = |tool: Option<&str>| Place {
                file: transcript.path.clone(),
                line: Some(line),
                tool: tool.map(str::to_owned),
            };
            match block["type"].as_str() {
                Some("tool_use") if block["name"] != "StructuredOutput" => {
                    let mut texts = Vec::new();
                    strings(&block["input"], &mut texts);
                    let whole = block["input"].to_string();
                    let text = format!("{}\n{whole}", texts.join("\n"));
                    let call = block["id"].as_str().map(str::to_owned);
                    self.add(place(block["name"].as_str()), call, &text);
                }
                Some("tool_result") => {
                    let call = block["tool_use_id"].as_str();
                    let tool = call.and_then(|id| tools.get(id)).map(|t| t.0);
                    let text = text_of(&block["content"]);
                    self.add(place(tool), call.map(str::to_owned), &text);
                }
                // A skill's text, or what a subagent was asked.
                Some("text") if event["type"] == "user" => {
                    self.add(
                        place(None),
                        None,
                        block["text"].as_str().unwrap_or_default(),
                    );
                }
                _ => {}
            }
        }
    }

    /// Every piece that has `quote`.
    fn found(&self, quote: &str) -> impl Iterator<Item = &Piece> {
        let quote = evened(quote);
        let has =
            move |piece: &&Piece| piece.text.contains(&quote) || piece.unnumbered.contains(&quote);
        self.pieces.iter().filter(has)
    }

    /// `items`, with whether what each quotes is there.
    pub fn check(&self, items: Vec<Item>) -> Vec<Checked> {
        items.into_iter().map(|item| self.check_one(item)).collect()
    }

    fn check_one(&self, item: Item) -> Checked {
        let mut quotes = Vec::new();
        let (mut found, mut telling) = (0, 0);
        for Evidence { source, quote } in &item.evidence {
            let too_short = evened(quote).chars().count() < TELLING;
            let place = (!too_short)
                .then(|| self.found(quote).next())
                .flatten()
                .map(|piece| piece.place.clone());
            telling += usize::from(!too_short);
            found += usize::from(place.is_some());
            quotes.push(Quote {
                source: *source,
                text: quote.clone(),
                too_short,
                place,
            });
        }
        let check = match (telling, found) {
            (0, _) => Check::NoQuote,
            (_, 0) => Check::NotFound,
            _ if found == telling => Check::Found,
            _ => Check::PartlyFound,
        };
        Checked {
            kind: item.kind,
            cost: item.cost,
            check,
            what_happened: item.what_happened,
            did_instead: item.did_instead,
            want: item.want,
            evidence: quotes,
        }
    }

    /// The run's tool calls that failed or were denied. One that no item
    /// quotes is `unmentioned`, if there were `items` to quote it.
    fn failures(&self, items: Option<&[Checked]>) -> Vec<Failure> {
        let quotes = items.unwrap_or_default().iter().flat_map(|i| &i.evidence);
        let mentioned: HashSet<&str> = quotes
            .filter(|quote| quote.place.is_some())
            .flat_map(|quote| self.found(&quote.text))
            .filter_map(|piece| piece.call.as_deref())
            .collect();
        let mut failures = Vec::new();
        for transcript in &self.own {
            let tools = tools(transcript);
            let denied = transcript.result().map(|r| &r["permission_denials"]);
            let denied = denied.and_then(Value::as_array).into_iter().flatten();
            let denied: Vec<&str> = denied.filter_map(|d| d["tool_use_id"].as_str()).collect();
            let mut seen = HashSet::new();
            let mut add = |id: &str, line, subagent, text: &str| {
                if !seen.insert(id.to_owned()) {
                    return;
                }
                failures.push(Failure {
                    tool: tools.get(id).map_or("unknown", |t| t.0).to_owned(),
                    denied: denied.contains(&id),
                    subagent,
                    file: transcript.path.clone(),
                    line,
                    answer: text.chars().take(FAILURE).collect(),
                    unmentioned: items.map(|_| !mentioned.contains(id)),
                });
            };
            for (line, event, block) in transcript.blocks() {
                let id = block["tool_use_id"].as_str().unwrap_or_default();
                if block["type"] == "tool_result" && block["is_error"] == true {
                    let subagent = event["parent_tool_use_id"].is_string();
                    add(id, line, subagent, &text_of(&block["content"]));
                }
            }
            for &id in &denied {
                add(id, tools.get(id).map_or(0, |t| t.1), false, "");
            }
        }
        failures
    }

    /// How often the run's agents called `tool`.
    fn calls(&self, tool: &str) -> usize {
        let blocks = self.own.iter().flat_map(Transcript::blocks);
        blocks
            .filter(|(_, _, b)| b["type"] == "tool_use" && b["name"] == tool)
            .count()
    }

    /// What the files and `context`, the run's record, say by themselves.
    pub fn measure(&self, context: &RunContext, items: Option<&[Checked]>) -> Measured {
        let own = context
            .asked
            .iter()
            .filter(|a| a.chat.is_none() && !a.given_back);
        let own: Vec<_> = own.collect();
        let searches: Vec<_> = context
            .searches
            .iter()
            .filter(|s| s.chat.is_none())
            .collect();
        // One that failed has a second row, with what the agent got instead.
        let begun = |a: &&sanic_store::Asked| a.reference.at.is_some();
        let errors = own.iter().filter(|a| !begun(a)).copied();
        let checkouts = Asked {
            requests: self.calls(prompt::CHECKOUT_TOOL),
            refused: by_code(errors.filter_map(|a| a.reference.error.as_deref())),
            without_results: None,
            cut_short: own
                .iter()
                .filter(|a| begun(a) && !a.landed && a.reference.error.is_none())
                .count(),
        };
        let cut = |s: &&&sanic_store::SearchAsked| s.error.as_deref() == Some(CUT_SHORT);
        let failed = searches.iter().filter(|s| !cut(s));
        let empty = searches
            .iter()
            .filter(|s| s.error.is_none() && s.given == 0);
        let looked_up = Asked {
            requests: self.calls(prompt::SEARCH_TOOL),
            refused: by_code(failed.filter_map(|s| s.error.as_deref())),
            without_results: Some(empty.count()),
            cut_short: searches.iter().filter(cut).count(),
        };
        // One given again isn't on record twice.
        let refused = context.packages.iter().filter_map(|p| p.error.as_deref());
        let packages = Asked {
            requests: self.calls(prompt::DEPENDENCY_TOOL),
            refused: by_code(refused),
            ..Asked::default()
        };
        let snapshots = context.references.iter();
        Measured {
            failures: self.failures(items),
            checkouts,
            searches: looked_up,
            packages,
            tools_error: context.tools_error.clone(),
            snapshots: snapshots
                .filter_map(|r| {
                    Some(Snapshot {
                        repo: r.repo.to_string(),
                        state: if r.at.is_some() {
                            "stale"
                        } else {
                            "unavailable"
                        },
                        why: r.error.clone()?,
                    })
                })
                .collect(),
            narrowed: context.narrowed,
            withheld: context.withheld.len(),
            procedure_misses: Vec::new(),
            sessions: self.own.len(),
            compacted: self
                .own
                .iter()
                .chain(&self.earlier)
                .any(Transcript::compacted),
            review: Usage::of(&self.own, self.cost_before()),
            question: Usage::default(),
        }
    }
}

/// What a search's record says until it's answered.
const CUT_SHORT: &str = "cut_short";

/// Each call's tool and line, by the call's id.
fn tools(transcript: &Transcript) -> HashMap<&str, (&str, usize)> {
    let calls = transcript
        .blocks()
        .filter(|(_, _, b)| b["type"] == "tool_use");
    calls
        .filter_map(|(line, _, b)| Some((b["id"].as_str()?, (b["name"].as_str()?, line))))
        .collect()
}

fn strings<'a>(value: &'a Value, into: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => into.push(text),
        Value::Array(values) => values.iter().for_each(|v| strings(v, into)),
        Value::Object(map) => map.values().for_each(|v| strings(v, into)),
        _ => {}
    }
}

/// How often each code comes up in `errors`, which may say more after it.
fn by_code<'a>(errors: impl Iterator<Item = &'a str>) -> BTreeMap<String, usize> {
    let mut codes = BTreeMap::new();
    for error in errors {
        let code = error.split(':').next().unwrap_or(error);
        *codes.entry(code.to_owned()).or_insert(0) += 1;
    }
    codes
}

/// An item, with whether what it quotes is in the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checked {
    pub kind: super::ask::Kind,
    pub cost: super::ask::Cost,
    pub check: Check,
    pub what_happened: String,
    pub did_instead: Option<String>,
    pub want: Option<String>,
    pub evidence: Vec<Quote>,
}

/// That a quote is there says nothing of whether the agent is right about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    Found,
    PartlyFound,
    NotFound,
    /// It gave none, as it should for something that was absent, or none long
    /// enough to tell.
    NoQuote,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Quote {
    /// Where the agent says it's from.
    pub source: Source,
    #[serde(rename = "quote")]
    pub text: String,
    pub too_short: bool,
    /// The first place it was found.
    pub place: Option<Place>,
}

#[derive(Debug, Default, Serialize)]
pub struct Measured {
    pub failures: Vec<Failure>,
    /// Of the run's own agent, not of a chat's.
    pub checkouts: Asked,
    pub searches: Asked,
    /// Of the source of what the PR depends on.
    pub packages: Asked,
    /// Why the agent couldn't use sanic-review's own tools, if it couldn't.
    pub tools_error: Option<String>,
    /// The snapshots that weren't the latest, or weren't there.
    pub snapshots: Vec<Snapshot>,
    pub narrowed: bool,
    /// How many repositories were kept from it, as anyone may read the review.
    pub withheld: usize,
    pub procedure_misses: Vec<String>,
    pub sessions: usize,
    /// The agent may have forgotten what it's asked about.
    pub compacted: bool,
    pub review: Usage,
    pub question: Usage,
}

#[derive(Debug, Default, Serialize)]
pub struct Asked {
    pub requests: usize,
    /// By code. A stale checkout is among them.
    pub refused: BTreeMap<String, usize>,
    /// For searches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub without_results: Option<usize>,
    pub cut_short: usize,
}

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub repo: String,
    pub state: &'static str,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Failure {
    pub tool: String,
    pub denied: bool,
    /// Whether a subagent made the call.
    pub subagent: bool,
    pub file: PathBuf,
    pub line: usize,
    pub answer: String,
    /// Null when the agent wasn't asked.
    pub unmentioned: Option<bool>,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Usage {
    pub turns: u64,
    pub seconds: u64,
    /// Claude Code's own estimate, less what the session had cost before.
    pub estimated_cost_usd: f64,
}

impl Usage {
    /// Of `transcripts`, each of which goes on in the session of the one
    /// before, and the first in one that had cost `before`. Claude Code's
    /// estimate is of a session with all it goes on from; its turns and its
    /// time are not.
    fn of<'a>(transcripts: impl IntoIterator<Item = &'a Transcript>, before: f64) -> Self {
        let mut usage = Self::default();
        let mut millis = 0;
        let mut so_far = before;
        for transcript in transcripts {
            let Some(result) = transcript.result() else {
                continue;
            };
            usage.turns += result["num_turns"].as_u64().unwrap_or(0);
            millis += result["duration_ms"].as_u64().unwrap_or(0);
            if let Some(total) = transcript.total_cost() {
                // Less can't have what came before in it.
                let before = if total < so_far { 0.0 } else { so_far };
                usage.estimated_cost_usd += total - before;
                so_far = total;
            }
        }
        usage.seconds = millis / 1000;
        usage
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        super::ask::{Cost, Kind},
        *,
    };

    /// A run that searched, had a call denied and another fail, and had a
    /// subagent read a file.
    fn run_dir(root: &Path) -> PathBuf {
        let dir = root.join("runs/1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("system.md"), "Read the\n  whole diff first.").unwrap();
        std::fs::write(dir.join("prompt.md"), "Review this pull request.").unwrap();
        let call = |id, name: &str, input: Value| json!({ "type": "tool_use", "id": id, "name": name, "input": input });
        let answer = |id, error: bool, text: &str| {
            json!({ "type": "tool_result", "tool_use_id": id, "is_error": error,
                "content": [{ "type": "text", "text": text }] })
        };
        let says = |kind: &str, parent: Option<&str>, block: Value| {
            json!({ "type": kind, "parent_tool_use_id": parent,
                "message": { "content": [block] } })
        };
        let events = [
            json!({ "type": "system", "subtype": "init", "session_id": "s", "model": "m",
                "claude_code_version": "2" }),
            says(
                "assistant",
                None,
                json!({ "type": "text", "text": "I only said this myself." }),
            ),
            says(
                "assistant",
                None,
                call("a", "Grep", json!({ "pattern": "spin_dash\\(" })),
            ),
            says(
                "user",
                None,
                answer("a", true, "ripgrep: unclosed group in the pattern"),
            ),
            says(
                "assistant",
                None,
                call("b", "Agent", json!({ "prompt": "Look for rings." })),
            ),
            says(
                "user",
                Some("b"),
                json!({ "type": "text", "text": "Look for rings." }),
            ),
            says(
                "assistant",
                Some("b"),
                call("c", "Read", json!({ "file_path": "/lib.rs" })),
            ),
            says(
                "user",
                Some("b"),
                answer(
                    "c",
                    false,
                    "     1\tfn spin_dash() {\n     2\t    faster();",
                ),
            ),
            says(
                "assistant",
                None,
                call("d", "Read", json!({ "file_path": "/etc/hosts" })),
            ),
            says(
                "user",
                None,
                answer("d", true, "Outside the allowed directories."),
            ),
            says(
                "assistant",
                None,
                call("e", prompt::CHECKOUT_TOOL, json!({ "repo": "org/lib" })),
            ),
            says("user", None, answer("e", true, "not_in_reach: org/lib")),
            says(
                "assistant",
                None,
                call(
                    "f",
                    "StructuredOutput",
                    json!({ "summary": "All of it is fine." }),
                ),
            ),
            json!({ "type": "system", "subtype": "compact_boundary" }),
            json!({ "type": "result", "num_turns": 7, "duration_ms": 61_000,
                "total_cost_usd": 0.5, "permission_denials": [{ "tool_use_id": "d" }] }),
        ];
        let lines: Vec<_> = events.iter().map(Value::to_string).collect();
        std::fs::write(
            dir.join("transcript.jsonl"),
            lines.join("\n") + "\nnot json\n",
        )
        .unwrap();
        dir
    }

    fn item(quotes: &[&str]) -> Item {
        let evidence = quotes.iter().map(|quote| Evidence {
            source: Source::Tool,
            quote: (*quote).to_owned(),
        });
        Item {
            kind: Kind::ToolProblem,
            what_happened: "x".into(),
            evidence: evidence.collect(),
            did_instead: None,
            want: None,
            cost: Cost::Little,
        }
    }

    #[test]
    fn a_quote_is_looked_for_in_what_the_session_contained() {
        let root = tempfile::TempDir::new().unwrap();
        let material = Material::read(&[run_dir(root.path())]).unwrap();
        let one = |quotes: &[&str]| material.check_one(item(quotes));
        let place = |quote: &str| {
            let checked = one(&[quote]);
            assert_eq!(checked.check, Check::Found, "{quote}");
            let place = checked.evidence[0].place.clone().unwrap();
            let file = place.file.file_name().unwrap().to_str().unwrap().to_owned();
            (file, place.line, place.tool)
        };
        let transcript = |line, tool: &str| {
            (
                "transcript.jsonl".to_owned(),
                Some(line),
                Some(tool.to_owned()),
            )
        };
        assert_eq!(place("unclosed group in"), transcript(4, "Grep"));
        assert_eq!(place(r"spin_dash\("), transcript(3, "Grep"));
        // A subagent's, across lines that `Read` numbered.
        assert_eq!(
            place("fn spin_dash() {\n    faster();"),
            transcript(8, "Read")
        );
        // With other whitespace than it has there.
        assert_eq!(
            place("Read the whole\ndiff"),
            ("system.md".into(), None, None)
        );
        assert_eq!(place("Review this pull").0, "prompt.md");

        assert_eq!(one(&[]).check, Check::NoQuote);
        assert_eq!(one(&["the"]).check, Check::NoQuote);
        assert!(one(&["the"]).evidence[0].too_short);
        // Its own words, and its review, aren't evidence.
        for own in ["I only said this myself.", "All of it is fine."] {
            assert_eq!(one(&[own]).check, Check::NotFound, "{own}");
        }
        let some = one(&["unclosed group in", "never anywhere there"]);
        assert_eq!(some.check, Check::PartlyFound);
    }

    #[test]
    fn what_no_item_points_at_is_measured_all_the_same() {
        let root = tempfile::TempDir::new().unwrap();
        let material = Material::read(&[run_dir(root.path())]).unwrap();
        let context = RunContext {
            narrowed: true,
            withheld: vec![sanic_core::repo::RepoName::new("org", "lib")],
            asked: vec![sanic_store::Asked {
                chat: None,
                pr: None,
                base: None,
                given_back: false,
                landed: false,
                reference: sanic_core::run::Reference {
                    repo: sanic_core::repo::RepoName::new("org", "lib"),
                    at: None,
                    error: Some("not_in_reach: why".into()),
                },
            }],
            searches: vec![sanic_store::SearchAsked {
                chat: Some(3),
                error: Some("rate_limited".into()),
                ..Default::default()
            }],
            packages: vec![sanic_store::PackageAsked {
                asked_at: String::new(),
                name: "gold-rings".into(),
                version: None,
                checksum: None,
                error: Some("not_in_lockfile".into()),
            }],
            ..RunContext::default()
        };
        // Quoting the call points at its answer too.
        let items = material.check(vec![item(&[r"spin_dash\("])]);
        let measured = material.measure(&context, Some(&items));
        let said: Vec<_> = (measured.failures.iter())
            .map(|f| (&*f.tool, f.denied, f.line, f.unmentioned))
            .collect();
        assert_eq!(
            said,
            [
                ("Grep", false, 4, Some(false)),
                ("Read", true, 10, Some(true)),
                (prompt::CHECKOUT_TOOL, false, 12, Some(true)),
            ]
        );
        assert_eq!(measured.checkouts.requests, 1);
        assert_eq!(measured.checkouts.refused["not_in_reach"], 1);
        assert_eq!(measured.packages.refused["not_in_lockfile"], 1);
        // A chat's aren't the review's.
        assert!(measured.searches.refused.is_empty());
        assert!(measured.compacted && measured.narrowed);
        assert_eq!((measured.withheld, measured.sessions), (1, 1));
        let usage = Usage {
            turns: 7,
            seconds: 61,
            estimated_cost_usd: 0.5,
        };
        assert_eq!(measured.review, usage);
        let unasked = material.measure(&context, None);
        assert!(unasked.failures.iter().all(|f| f.unmentioned.is_none()));
    }

    /// Claude Code counts what a session goes on from in its cost.
    #[test]
    fn a_cost_is_without_that_of_the_sessions_it_goes_on_from() {
        let root = tempfile::TempDir::new().unwrap();
        let write = |file: &str, session: &str, cost: f64| {
            let file = root.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let init = json!({ "type": "system", "subtype": "init", "session_id": session });
            let result = json!({ "type": "result", "num_turns": 2, "duration_ms": 1000,
                "total_cost_usd": cost });
            std::fs::write(&file, format!("{init}\n{result}\n")).unwrap();
            Transcript::read(&file).unwrap()
        };
        let cost = |usage: &Usage| format!("{:.2}", usage.estimated_cost_usd);
        write("1/transcript.jsonl", "s", 0.25);
        write("2/transcript.jsonl", "s", 0.5);
        write("2/transcript.2.jsonl", "s", 1.0);
        write("3/transcript.jsonl", "s", 3.0);
        write("3/transcript.2.jsonl", "s", 3.5);
        let dirs = ["3", "2", "1"].map(|run| root.path().join(run));
        let material = Material::read(&dirs).unwrap();
        let review = material.measure(&RunContext::default(), None).review;
        assert_eq!((cost(&review).as_str(), review.turns), ("2.50", 4));

        let question = write("question.jsonl", "fork", 3.75);
        let usage = material.usage_of(question.as_ref(), Some("s"));
        assert_eq!((cost(&usage).as_str(), usage.turns), ("0.25", 2));
        // It didn't count the session's.
        let question = write("question.jsonl", "fork", 0.5);
        let usage = material.usage_of(question.as_ref(), Some("s"));
        assert_eq!(cost(&usage), "0.50");
    }

    /// A session goes on in those of earlier runs.
    #[test]
    fn a_quote_may_be_from_a_run_whose_session_it_goes_on_in() {
        let root = tempfile::TempDir::new().unwrap();
        let earlier = run_dir(root.path());
        let own = root.path().join("runs/2");
        std::fs::create_dir(&own).unwrap();
        let material = Material::read(&[own, earlier]).unwrap();
        assert_eq!(
            material.check_one(item(&["unclosed group in"])).check,
            Check::Found
        );
        let measured = material.measure(&RunContext::default(), Some(&[]));
        assert!(measured.failures.is_empty() && measured.compacted);
        assert_eq!(measured.sessions, 0);
    }
}
