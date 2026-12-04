//! A Claude Code `stream-json` transcript, as the output page shows it.
//!
//! Everything in a transcript is untrusted: PR text, the agent's words,
//! tool results from reading the PR's files. Each event is read as a
//! tolerant view over JSON and written through maud, which escapes it;
//! Markdown goes through the sanitising renderer and nothing else is HTML.

use std::collections::HashMap;

use maud::{Markup, html};
use serde_json::Value;

use crate::{
    markdown::{self, Context},
    run_files::Line,
};

/// Tool input shown open when it's no longer than this, in bytes...
const INPUT_OPEN_BYTES: usize = 600;
/// ...and this many lines.
const INPUT_OPEN_LINES: usize = 12;
/// The most of a tool's input or a thinking block one event shows.
const INPUT_MAX: usize = 64 << 10;
/// The most of a tool result's text shown.
const RESULT_MAX: usize = 64 << 10;
/// How much of a result its summary line gives.
const RESULT_PREVIEW: usize = 200;
/// How much of an unknown event's JSON is shown.
const UNKNOWN_MAX: usize = 4 << 10;
/// How much of an unparseable line is shown.
const LINE_PREVIEW: usize = 500;

/// A tool call seen in the same chunk, for naming what a sidechain event
/// or a result belongs to.
struct Call {
    label: String,
}

/// `text` cut to at most `max` bytes at a character boundary, and how many
/// bytes that left out.
fn cut(text: &str, max: usize) -> (&str, usize) {
    if text.len() <= max {
        return (text, 0);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], text.len() - end)
}

/// `text`'s first line, at most `chars` characters, with `…` if cut.
fn preview(text: &str, chars: usize) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut out: String = line.chars().take(chars).collect();
    if out.chars().count() < line.chars().count() || text.trim_end().lines().count() > 1 {
        out.push('…');
    }
    out
}

/// An id as an element's, which a link in the page can name.
fn anchor(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(64)
        .collect()
}

/// `4m 05s`, or `1h 02m 03s` from an hour up.
pub fn elapsed(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// How the text of a tool result or a `content` field reads.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| match p["text"].as_str() {
                Some(text) => text.to_owned(),
                None => format!("[{} block]", p["type"].as_str().unwrap_or("unknown")),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// What one call is called: `Skill: x`, `Subagent: y`, or the tool.
fn call_label(name: &str, input: &Value) -> String {
    match name {
        "Skill" => format!("Skill: {}", input["skill"].as_str().unwrap_or("?")),
        "Agent" | "Task" => format!(
            "Subagent: {}",
            input["subagent_type"].as_str().unwrap_or("general-purpose")
        ),
        "StructuredOutput" => "Final answer".into(),
        other => other.into(),
    }
}

/// The lines of a chunk, each as an event.
pub fn render(lines: &[Line]) -> Markup {
    let values: Vec<Option<Value>> = lines
        .iter()
        .map(|line| match line {
            Line::Text(bytes) => serde_json::from_slice::<Value>(bytes)
                .ok()
                .filter(Value::is_object),
            Line::TooLong(_) => None,
        })
        .collect();
    let mut calls = HashMap::new();
    for value in values.iter().flatten() {
        let blocks = value["message"]["content"].as_array().into_iter().flatten();
        for block in blocks.filter(|b| b["type"] == "tool_use") {
            if let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) {
                calls.insert(
                    id.to_owned(),
                    Call {
                        label: call_label(name, &block["input"]),
                    },
                );
            }
        }
    }
    html! {
        @for (line, value) in lines.iter().zip(&values) {
            @match (line, value) {
                (Line::TooLong(len), _) => {
                    div.ev.dim { "event of " (len) " bytes not shown" }
                }
                (Line::Text(bytes), None) => {
                    @if !bytes.iter().all(u8::is_ascii_whitespace) { (unparseable(bytes)) }
                }
                (Line::Text(_), Some(value)) => { (event(value, &calls)) }
            }
        }
    }
}

/// A line that isn't a JSON object, with a short look at it.
pub fn unparseable(bytes: &[u8]) -> Markup {
    let text = String::from_utf8_lossy(bytes);
    let shown: String = text.chars().take(LINE_PREVIEW).collect();
    html! {
        div.ev.dim {
            "unparseable line (" (bytes.len()) " bytes)"
            pre { (shown) @if text.chars().count() > LINE_PREVIEW { "…" } }
        }
    }
}

/// A last line that was never finished, with a short look at it.
pub fn incomplete(len: u64, preview: &[u8]) -> Markup {
    let text = String::from_utf8_lossy(preview);
    let shown: String = text.chars().take(LINE_PREVIEW).collect();
    html! {
        div.ev.dim.incomplete {
            "incomplete last line (" (len) " bytes)"
            pre { (shown) @if len > preview.len() as u64 || text.chars().count() > LINE_PREVIEW { "…" } }
        }
    }
}

fn event(value: &Value, calls: &HashMap<String, Call>) -> Markup {
    let parent = value["parent_tool_use_id"].as_str();
    let body = match value["type"].as_str() {
        Some("system") => system(value),
        Some("assistant") => assistant(value),
        Some("user") => user(value, calls),
        Some("result") => result(value),
        other => unknown(other.unwrap_or("untyped"), value),
    };
    html! {
        @if let Some(parent) = parent {
            div.ev.sidechain {
                div.side {
                    "↳ in "
                    a href={ "#call-" (anchor(parent)) } {
                        @if let Some(call) = calls.get(parent) { (call.label) }
                        @else { "a call above" }
                    }
                }
                (body)
            }
        } @else {
            (body)
        }
    }
}

fn system(value: &Value) -> Markup {
    if value["subtype"] != "init" {
        let subtype = value["subtype"].as_str().unwrap_or("event");
        return html! { div.ev.dim { "system: " (subtype) } };
    }
    let skills: Vec<&str> = value["skills"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    html! {
        div.ev.dim.init {
            "session " code { (value["session_id"].as_str().unwrap_or("?")) }
            " · model " (value["model"].as_str().unwrap_or("?"))
            " · " (value["tools"].as_array().map_or(0, Vec::len)) " tools"
            @if !skills.is_empty() { " · skills: " (skills.join(", ")) }
        }
    }
}

fn assistant(value: &Value) -> Markup {
    let Some(blocks) = value["message"]["content"].as_array() else {
        return unknown("assistant", value);
    };
    html! {
        @for block in blocks {
            @match block["type"].as_str() {
                Some("text") => {
                    div.ev.text { (markdown::render_uncached(block["text"].as_str().unwrap_or(""), &Context::default())) }
                }
                Some("thinking") => {
                    div.ev {
                        details.thinking {
                            summary { "thinking" }
                            @let text = block["thinking"].as_str().unwrap_or("");
                            @let (shown, left) = cut(text, INPUT_MAX);
                            pre { (shown) }
                            @if left > 0 { div.dim { "… " (left) " more bytes not shown" } }
                        }
                    }
                }
                Some("redacted_thinking") => { div.ev.dim { "thinking (redacted)" } }
                Some("tool_use") => { (tool_use(block)) }
                other => { (unknown(other.unwrap_or("untyped"), block)) }
            }
        }
    }
}

fn tool_use(block: &Value) -> Markup {
    let name = block["name"].as_str().unwrap_or("?");
    let input = &block["input"];
    let id = block["id"].as_str().map(anchor).unwrap_or_default();
    let full = pretty(input);
    let (shown, left) = cut(&full, INPUT_MAX);
    let answer = name == "StructuredOutput";
    let open =
        answer || (full.len() <= INPUT_OPEN_BYTES && full.lines().count() <= INPUT_OPEN_LINES);
    let label = call_label(name, input);
    let gist = match name {
        "Skill" => input["args"]
            .as_str()
            .map(|a| format!("args: {}", preview(a, 100))),
        "Agent" | "Task" => input["description"]
            .as_str()
            .map(|d| format!("— {}", preview(d, 100))),
        "StructuredOutput" => None,
        _ => ["file_path", "path", "command", "pattern", "url", "query"]
            .iter()
            .find_map(|k| input[*k].as_str())
            .map(|v| preview(v, 100)),
    };
    html! {
        div.ev.call.skill[name == "Skill"].subagent[matches!(name, "Agent" | "Task")].answer[answer]
            id=[(!id.is_empty()).then(|| format!("call-{id}"))] {
            details open[open] {
                summary {
                    span.tool { (label) }
                    @if let Some(gist) = gist { " " span.gist { (gist) } }
                }
                pre { (shown) }
                @if left > 0 { div.dim { "… " (left) " more bytes not shown" } }
            }
        }
    }
}

fn user(value: &Value, calls: &HashMap<String, Call>) -> Markup {
    let content = &value["message"]["content"];
    if let Some(text) = content.as_str() {
        return html! { div.ev.usertext { pre { (text) } } };
    }
    let Some(blocks) = content.as_array() else {
        return unknown("user", value);
    };
    html! {
        @for block in blocks {
            @match block["type"].as_str() {
                Some("tool_result") => { (tool_result(block, calls)) }
                Some("text") => {
                    div.ev.usertext { pre { (block["text"].as_str().unwrap_or("")) } }
                }
                other => { (unknown(other.unwrap_or("untyped"), block)) }
            }
        }
    }
}

fn tool_result(block: &Value, calls: &HashMap<String, Call>) -> Markup {
    let error = block["is_error"].as_bool().unwrap_or(false);
    let text = text_of(&block["content"]);
    let (shown, left) = cut(&text, RESULT_MAX);
    let id = block["tool_use_id"]
        .as_str()
        .map(anchor)
        .unwrap_or_default();
    let of = block["tool_use_id"]
        .as_str()
        .and_then(|id| calls.get(id))
        .map(|call| call.label.as_str());
    html! {
        div.ev {
            details.result.error[error] open[error] {
                summary {
                    @if error { span.bad { "tool error" } } @else { "result" }
                    @if !id.is_empty() {
                        " " a href={ "#call-" (id) } { "↑" @if let Some(of) = of { " " (of) } }
                    }
                    " " span.gist { (preview(&text, RESULT_PREVIEW)) }
                }
                pre { (shown) }
                @if left > 0 { div.dim { "… " (left) " more bytes not shown" } }
            }
        }
    }
}

fn result(value: &Value) -> Markup {
    let subtype = value["subtype"].as_str().unwrap_or("?");
    let error = value["is_error"].as_bool().unwrap_or(false) || subtype != "success";
    let turns = value["num_turns"].as_u64();
    let duration = value["duration_ms"].as_u64().map(|ms| elapsed(ms / 1000));
    let cost = value["total_cost_usd"].as_f64();
    let output = value.get("structured_output").filter(|v| !v.is_null());
    let text = value["result"].as_str().filter(|t| !t.trim().is_empty());
    let errors: Vec<String> = value["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_owned))
        .collect();
    html! {
        div.ev.resultbox.bad[error] {
            h3 { "Result: " (subtype) }
            p.stats {
                @if let Some(turns) = turns { span { (turns) " turns" } " · " }
                @if let Some(duration) = &duration { span { (duration) } " · " }
                @if let Some(cost) = cost { span { (format!("${cost:.4}")) } }
            }
            @if let Some(output) = output {
                @let full = pretty(output);
                @let (shown, left) = cut(&full, INPUT_MAX);
                pre.answer { (shown) }
                @if left > 0 { div.dim { "… " (left) " more bytes not shown" } }
            }
            @if let Some(text) = text { (markdown::render_uncached(text, &Context::default())) }
            @if !errors.is_empty() {
                ul.errs { @for e in &errors { li.error { (e) } } }
            }
        }
    }
}

fn unknown(kind: &str, value: &Value) -> Markup {
    let raw = value.to_string();
    let (shown, left) = cut(&raw, UNKNOWN_MAX);
    html! {
        div.ev.dim {
            details {
                summary { code { (kind) } " event" }
                pre { (shown) @if left > 0 { "…" } }
            }
        }
    }
}
