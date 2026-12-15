//! The warning on a PR with a `.claude` hold: on its index row, its page,
//! and the cards that start an agent on it. The index row's is folded
//! under its lead's chip when that chip is the hold's.

use maud::{Markup, html};
use sanic_core::{
    hold::{CLAUDE_HOLD_WHY, ClaudeHold, Finding, HeadCheck},
    pr::PrKey,
};

use crate::pr::short;

/// The warning for `key`'s `hold`: each finding, the head that first
/// showed it and the PR whose changes it's in when that's another, and a
/// check of the current head that failed. A hold whose queued review only
/// waits for its head's check gets a quiet note instead, and one with no
/// review queued, whose head isn't checked yet, gets nothing.
pub fn warning(key: &PrKey, hold: &ClaudeHold) -> Markup {
    warning_box(key, hold, false)
}

/// The id of `key`'s folded warning, which its chip controls.
pub fn fold_id(key: &PrKey) -> String {
    format!("claudehold-{key}")
}

/// [`warning`], folded on the index under its lead's chip, which opens
/// it with the script. It isn't an alert: it's hidden until you ask for
/// it, and the chip already says what holds it. Without the script the
/// chip can't open it, so it shows open, as [`warning`].
pub fn folded_warning(key: &PrKey, hold: &ClaudeHold) -> Markup {
    html! {
        (warning_box(key, hold, true))
        noscript { (warning(key, hold)) }
    }
}

fn warning_box(key: &PrKey, hold: &ClaudeHold, folded: bool) -> Markup {
    if !hold.warns() {
        // Only a queued review waits for the check: with nothing queued,
        // nothing checks the head yet, and there's nothing to say.
        return html! {
            @if hold.waits() {
                p.claudewait.dim {
                    "Checking this head's changes for " code { ".claude" }
                    "; its review waits until that's done."
                }
            }
        };
    }
    html! {
        div.claudehold id=[folded.then(|| fold_id(key))] role=[(!folded).then_some("alert")]
            hidden[folded] {
            strong {
                @if hold.findings.is_empty() {
                    "Held: this PR's changes to " code { ".claude" } " couldn't be checked."
                } @else {
                    "Held: this PR changes " code { ".claude" } "."
                }
            }
            " " (CLAUDE_HOLD_WHY)
            // A long list scrolls (see the stylesheet), so it takes the
            // focus to scroll by keyboard, and is named for it.
            ul tabindex="0" aria-label="What reaches .claude" {
                @for found in &hold.findings {
                    li {
                        @match &found.finding {
                            Finding::Path(path) => { code { (path) } }
                            Finding::Link { path, link, target } => {
                                code { (path) } ", under " code { (target) } ", where "
                                code { (link) } " leads"
                            }
                        }
                        span.dim {
                            " · first at " code { (short(&found.head_sha)) }
                            @if &found.source != key {
                                " of " a href=(found.source.url()) { (found.source.url()) }
                            }
                        }
                    }
                }
                @if let HeadCheck::Failed(why) = &hold.head {
                    li {
                        "Checking its current head failed, and is tried again when "
                        code { "serve" } " next starts or a review of a new head is queued: " (why)
                    }
                }
            }
        }
    }
}
