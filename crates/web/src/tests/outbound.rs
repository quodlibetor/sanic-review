//! Every link out of the dashboard opens in a new tab.

use std::cell::RefCell;

use html5ever::{
    tendril::StrTendril,
    tokenizer::{
        BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
    },
};

/// The links in `html` that leave the dashboard without opening a new tab,
/// or that hand it an opener or a referrer. [`super::Fixture::send`] checks
/// every page any test asks for.
pub fn same_tab(html: &str) -> Vec<String> {
    #[derive(Default)]
    struct Links(RefCell<Vec<String>>);

    impl TokenSink for Links {
        type Handle = ();

        fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
            if let Token::TagToken(tag) = token
                && tag.kind == TagKind::StartTag
                && &*tag.name == "a"
            {
                let attr = |name: &str| {
                    let found = tag.attrs.iter().find(|a| &*a.name.local == name);
                    found.map_or("", |a| &*a.value)
                };
                let href = attr("href");
                let outbound = href.starts_with("//") || !href.starts_with(['/', '#', '?']);
                let rel = |token: &str| attr("rel").split(' ').any(|rel| rel == token);
                let new_tab = attr("target") == "_blank" && rel("noopener") && rel("noreferrer");
                if !href.is_empty() && outbound && !new_tab {
                    self.0.borrow_mut().push(href.to_owned());
                }
            }
            TokenSinkResult::Continue
        }
    }

    let tokenizer = Tokenizer::new(Links::default(), TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(StrTendril::from_slice(html));
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    tokenizer.sink.0.into_inner()
}

#[test]
fn only_links_out_of_the_dashboard_need_a_new_tab() {
    let html = r##"<a href="/pr/o/r/1">in</a> <a href="#chat">in</a> <a href="?run=1">in</a>
        <a href="https://a.example" target="_blank" rel="noopener noreferrer">out</a>
        <a href="https://b.example">out</a> <a href="//c.example">out</a>
        <a href="https://d.example" target="_blank">out</a>
        <a href="https://e.example" target="_blank" rel="noopener">out</a>"##;
    assert_eq!(
        same_tab(html),
        [
            "https://b.example",
            "//c.example",
            "https://d.example",
            "https://e.example"
        ]
    );
}
