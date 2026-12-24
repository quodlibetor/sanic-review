//! Turns a paste's clipboard flavours into the lines `sanic_core::intake` reads.

use std::cell::RefCell;

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts, states,
};
use sanic_core::intake::{MAX_PASTE_BYTES, Paste, Refused};

/// Tags whose start or end begins a new line.
const BLOCKS: [&str; 17] = [
    "p",
    "li",
    "br",
    "div",
    "ul",
    "ol",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "blockquote",
    "pre",
    "tr",
    "table",
    "hr",
];

/// Reads a paste: `text` is `text/plain`, `html` the clipboard's
/// `text/html` when the paste carried it.
pub(crate) fn read_paste(text: &str, html: Option<&str>) -> Result<Paste, Refused> {
    let bytes = text.len() + html.map_or(0, str::len);
    if bytes > MAX_PASTE_BYTES {
        return Err(Refused::TooLong { bytes });
    }
    let lines = html.map(html_lines);
    sanic_core::intake::read(text, lines.as_deref())
}

/// Flattens HTML into lines: a block element ends a line, each `<a>` is its
/// text followed by its `href`, a table cell's text is spaced from the
/// next's, and everything else is dropped. The HTML
/// is tokenised only; no tree is built and nothing is rendered or kept.
pub(crate) fn html_lines(html: &str) -> Vec<String> {
    let tokenizer = Tokenizer::new(Flattener::default(), TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(StrTendril::from_slice(html));
    // The sink never asks to pause for a script, so one feed reads it all.
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    let mut state = tokenizer.sink.0.into_inner();
    state.end_line();
    state.lines
}

#[derive(Default)]
struct Flattener(RefCell<State>);

#[derive(Default)]
struct State {
    lines: Vec<String>,
    line: String,
    /// The open link's `href`, written after its text when it closes.
    href: Option<String>,
    /// Inside `<script>` or `<style>`, whose text is dropped.
    raw: bool,
}

impl State {
    fn close_link(&mut self) {
        if let Some(href) = self.href.take()
            && !href.is_empty()
        {
            if !self.line.is_empty() && !self.line.ends_with(char::is_whitespace) {
                self.line.push(' ');
            }
            self.line.push_str(&href);
            self.line.push(' ');
        }
    }

    fn end_line(&mut self) {
        self.close_link();
        let line = std::mem::take(&mut self.line);
        let line = line.trim();
        if !line.is_empty() {
            self.lines.push(line.to_owned());
        }
    }
}

impl TokenSink for Flattener {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        let mut state = self.0.borrow_mut();
        match token {
            Token::CharacterTokens(text) if !state.raw => state.line.push_str(&text),
            Token::TagToken(tag) => {
                let name: &str = &tag.name;
                match (tag.kind, name) {
                    (TagKind::StartTag, "script" | "style") => {
                        state.raw = true;
                        return TokenSinkResult::RawData(if name == "script" {
                            states::RawKind::ScriptData
                        } else {
                            states::RawKind::Rawtext
                        });
                    }
                    (TagKind::EndTag, "script" | "style") => state.raw = false,
                    (TagKind::StartTag, "a") => {
                        state.close_link();
                        state.href = tag
                            .attrs
                            .iter()
                            .find(|attr| &*attr.name.local == "href")
                            .map(|attr| attr.value.to_string());
                    }
                    (TagKind::EndTag, "a") => state.close_link(),
                    // Else a cell's text runs into the next: `o/r#1` then `5`
                    // would read as `o/r#15`.
                    (_, "td" | "th") => state.line.push(' '),
                    _ if BLOCKS.contains(&name) => state.end_line(),
                    _ => {}
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

#[cfg(test)]
mod tests {
    use sanic_core::intake::{Nothing, PasteDay, Source, Suggestion, suggest};

    use super::*;

    // Real: text/plain from Slack, pasted via a chat; names and titles replaced.
    const PLAIN_TXT: &str = include_str!("intake/fixtures/plain.txt");
    // Real: text/html clipboard flavour of the same messages, from another copy (Slack desktop, macOS).
    const PLAIN_HTML: &str = include_str!("intake/fixtures/plain.html");
    // Real: text/plain from Slack's Copy message on a pr-roundup post; no URLs.
    const ROUNDUP_TXT: &str = include_str!("intake/fixtures/roundup.txt");
    // Real: text/plain from selecting that post and copying; no bullets, no URLs.
    const ROUNDUP_SELECTED_TXT: &str = include_str!("intake/fixtures/roundup-selected.txt");
    // Real: the text/html clipboard flavour of that post, from Slack desktop on macOS.
    const ROUNDUP_HTML: &str = include_str!("intake/fixtures/roundup.html");

    fn numbers(paste: &Paste) -> Vec<u32> {
        paste.prs.iter().map(|key| key.number).collect()
    }

    fn lines(html: &str) -> Vec<String> {
        html_lines(html)
    }

    #[test]
    fn flattens_roundup_html_to_its_plain_format() {
        let html = "\
<p><b>spark rollout</b></p>\
<p><i>acme/spark</i></p>\
<ul>\
<li>:white_check_mark: <a href=\"https://github.com/acme/spark/pull/11\">feat(ABC-1): one</a></li>\
<li>:eyes: <a href=\"https://github.com/acme/spark/pull/12\">fix: two</a></li>\
</ul>\
<p><i>acme/other</i></p>\
<ul><li>:hourglass: <a href=\"https://github.com/acme/other/pull/3\">chore: three</a></li></ul>";
        assert_eq!(
            lines(html),
            [
                "spark rollout",
                "acme/spark",
                ":white_check_mark: feat(ABC-1): one https://github.com/acme/spark/pull/11",
                ":eyes: fix: two https://github.com/acme/spark/pull/12",
                "acme/other",
                ":hourglass: chore: three https://github.com/acme/other/pull/3",
            ]
        );
        let paste = read_paste("", Some(html)).unwrap();
        let numbers: Vec<u32> = paste.prs.iter().map(|key| key.number).collect();
        assert_eq!(numbers, [11, 12, 3]);
        assert_eq!(paste.heading.as_deref(), Some("spark rollout"));
    }

    #[test]
    fn slack_plain_fixture() {
        let want = [
            37667, 37670, 37673, 37674, 2509, 2510, 2511, 2512, 40711, 40777, 37508,
        ];
        let text = read_paste(PLAIN_TXT, None).unwrap();
        assert_eq!(numbers(&text), want);
        assert_eq!(text.unread, 0);
        // The copy starts mid-message, so no header precedes the first PR.
        assert_eq!(
            (text.heading.as_deref(), text.sender.as_deref()),
            (None, None)
        );
        // The HTML names the same PRs, with bare URLs and a header before the first.
        let html = read_paste("", Some(PLAIN_HTML)).unwrap();
        assert_eq!(html.prs, text.prs);
        assert_eq!(html.unread, 0);
        assert_eq!(
            (html.heading.as_deref(), html.sender.as_deref()),
            (None, Some("Alex Doe"))
        );
        // A tie goes to text/plain, and the sender is taken from the HTML.
        let both = read_paste(PLAIN_TXT, Some(PLAIN_HTML)).unwrap();
        assert_eq!(both, html);
        // Cut at the first header, as a copy of whole messages would be.
        let whole = &PLAIN_TXT[PLAIN_TXT.find("Alex Doe").unwrap_or_default()..];
        let whole = read_paste(whole, None).unwrap();
        assert_eq!(whole.sender.as_deref(), Some("Alex Doe"));
        assert_eq!(numbers(&whole), want[4..]);
        // The mockup's case: one key in 5 of the 11 titles, and the sender suggested.
        let titles: Vec<&str> = PLAIN_TXT
            .lines()
            .filter_map(|line| line.split(" https://").next().filter(|t| *t != line))
            .collect();
        assert_eq!(titles.len(), 11);
        let day = PasteDay::parse("2026-12-09").unwrap();
        let got = suggest(&both, &titles, day);
        assert_eq!(got.prefill.name, "Alex Doe · Dec 9");
        assert_eq!(
            got.chips[0],
            Suggestion {
                name: "ABC-100".to_owned(),
                source: Source::KeyInSome { titles: 5, of: 11 },
            }
        );
    }

    #[test]
    fn slack_roundup_fixture() {
        let want = [40608, 2457, 2409, 37642, 37364, 37495, 37407, 37611];
        // Slack's plain copies keep the titles and drop every link.
        for text in [ROUNDUP_TXT, ROUNDUP_SELECTED_TXT] {
            let paste = read_paste(text, None).unwrap();
            assert!(paste.prs.is_empty());
            assert_eq!(paste.nothing_found(), Some(Nothing::DroppedLinks));
            let said = paste.nothing_found().unwrap().to_string();
            assert!(said.contains("Copy message") && said.contains("Select the message"));
            // The HTML has all the links, so it wins, and gives the heading.
            let both = read_paste(text, Some(ROUNDUP_HTML)).unwrap();
            assert_eq!(both, read_paste("", Some(ROUNDUP_HTML)).unwrap());
        }
        let html = read_paste("", Some(ROUNDUP_HTML)).unwrap();
        assert_eq!(numbers(&html), want);
        assert_eq!(html.unread, 0);
        assert_eq!(html.heading.as_deref(), Some("launch rollout"));
        assert_eq!(html.nothing_found(), None);
    }

    #[test]
    fn roundup_heading_is_found_in_every_variant_given_its_links() {
        // Put each PR's URL back at the end of its title line, as pr-roundup
        // writes its own copy, and the heading and repo lines read the same.
        let urls = [
            "https://github.com/acme-dev/deploy-platform/pull/40608",
            "https://github.com/acme/falcon/pull/2457",
            "https://github.com/acme/falcon/pull/2409",
            "https://github.com/acme/ledger/pull/37642",
            "https://github.com/acme/ledger/pull/37364",
            "https://github.com/acme/ledger/pull/37495",
            "https://github.com/acme/ledger/pull/37407",
            "https://github.com/acme/ledger/pull/37611",
        ];
        let html = html_lines(ROUNDUP_HTML);
        for text in [ROUNDUP_TXT, ROUNDUP_SELECTED_TXT] {
            let mut next = urls.iter();
            let linked: String = text
                .lines()
                .map(|line| {
                    if line.contains(" feat") || line.contains(" fix") {
                        format!("{line} {}\n", next.next().unwrap())
                    } else {
                        format!("{line}\n")
                    }
                })
                .collect();
            let paste = read_paste(&linked, None).unwrap();
            assert_eq!(paste.prs.len(), 8);
            assert_eq!(paste.heading.as_deref(), Some("launch rollout"));
        }
        // Flattened, the DOM reads as the same shape of lines.
        assert_eq!(html[0], "launch rollout");
        assert_eq!(html[1], "acme-dev/deploy-platform");
    }

    #[test]
    fn break_and_div_end_lines_and_other_tags_vanish() {
        assert_eq!(
            lines("<div>a<br>b <span class=x>c</span><em>d</em></div>e<br/>\n\n<br>"),
            ["a", "b cd", "e"]
        );
        assert!(lines("").is_empty());
        assert!(lines("<!DOCTYPE html><!-- c --><p></p>").is_empty());
    }

    #[test]
    fn table_cells_do_not_run_together() {
        let html = "<table><tr><th>PR</th><th>Rings</th></tr>\
            <tr><td>org/repo#1</td><td>5</td></tr>\
            <tr><td>org/repo#2<td>org/repo#3</table>";
        let paste = read_paste("", Some(html)).unwrap();
        assert_eq!(numbers(&paste), [1, 2, 3]);
        assert_eq!(lines(html)[0], "PR  Rings");
    }

    #[test]
    fn javascript_href_is_ignored() {
        let html = "<p><a href=\"javascript:alert(1)\">click</a> \
            <a href=\"data:text/html,x\">data</a> \
            <a href=\"JAVASCRIPT:void(0)\">js</a></p>";
        let paste = read_paste("", Some(html)).unwrap();
        assert!(paste.prs.is_empty());
        assert_eq!(paste.unread, 0);
    }

    #[test]
    fn script_and_style_text_is_dropped() {
        let html = "a<script>https://github.com/o/r/pull/1</script>b\
            <style>https://github.com/o/r/pull/2 { }</style>c\
            <SCRIPT>if (a < b) { x = \"</p>\" }</SCRIPT>d";
        assert_eq!(lines(html), ["abcd"]);
        // An unclosed script swallows the rest rather than leaking it.
        assert!(lines("<script>https://github.com/o/r/pull/3").is_empty());
    }

    #[test]
    fn entities_in_href_are_decoded_once() {
        let html = "<a href=\"https://github.com/o/r/pull/1?a=1&amp;b=2&amp;amp;c\">t</a>";
        assert_eq!(
            lines(html),
            ["t https://github.com/o/r/pull/1?a=1&b=2&amp;c"]
        );
        let html = "<p>x &lt;b&gt; &amp;lt;</p>";
        assert_eq!(lines(html), ["x <b> &lt;"]);
    }

    #[test]
    fn oversize_html_is_refused_before_tokenising() {
        let html = "<p>".repeat(MAX_PASTE_BYTES / 3 + 1);
        assert_eq!(
            read_paste("", Some(&html)),
            Err(Refused::TooLong { bytes: html.len() })
        );
        let text = "x".repeat(MAX_PASTE_BYTES);
        assert_eq!(
            read_paste(&text, Some("<p>")),
            Err(Refused::TooLong {
                bytes: MAX_PASTE_BYTES + 3
            })
        );
        let exact = "<p>".repeat(MAX_PASTE_BYTES / 3);
        assert!(read_paste("", Some(&exact)).is_ok());
    }

    #[test]
    fn unclosed_tags_and_nested_links_do_not_panic() {
        assert_eq!(
            lines(
                "<a href=\"https://github.com/o/r/pull/1\">one <a href=\"https://github.com/o/r/pull/2\">two"
            ),
            ["one https://github.com/o/r/pull/1 two https://github.com/o/r/pull/2"]
        );
        for html in [
            "<",
            "<a",
            "<a href",
            "<a href=\"",
            "<a href=\"x",
            "</a></a>",
            "<p><p><li><li>",
            "<a>no href</a>",
            "<a href=\"\">empty</a>",
            "&",
            "&#xFFFFFFFF;",
            "\u{0}<a\u{0} href=\u{0}>",
            "<!--",
            "<![CDATA[x",
            "<script",
            "<style><",
        ] {
            let _ = lines(html);
        }
        let deep = "<a href=x>".repeat(10_000);
        assert!(lines(&deep).len() <= 1);
        let wide = "<p>x</p>".repeat(30_000);
        assert_eq!(lines(&wide).len(), 30_000);
    }
}
