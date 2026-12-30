//! The warning on a PR with a `.claude` hold: on its index row, its page,
//! and the cards that start an agent on it. The index row's is folded
//! under its lead's chip when that chip is the hold's.

use maud::{Markup, html};
use sanic_core::{
    hold::{CLAUDE_HOLD_WHY, CLAUDE_UNCHECKED_WHY, ClaudeHold, Finding, HeadCheck, Shown},
    label::visible_text,
    pr::PrKey,
};

use crate::{page, pr::short};

/// The warning for `key`'s `hold`: each finding, the head that first
/// showed it and the PR whose changes it's in when that's another, and a
/// check of the current head that failed. A hold whose queued review only
/// waits for its head's check gets a quiet note instead, and one with no
/// review queued, whose head isn't checked yet, gets nothing. `manual` is
/// that the queued review waits for you even once a check finds nothing.
pub fn warning(key: &PrKey, hold: &ClaudeHold, manual: bool) -> Markup {
    warning_box(key, hold, manual, false)
}

/// The warning before an agent starts again on a commit a run of `key` reviewed,
/// by that run's `hold`: [`warning`], and that the commit wasn't checked if so.
pub fn run_warning(key: &PrKey, hold: &ClaudeHold) -> Markup {
    html! {
        @if hold.warns() { (warning(key, hold, false)) }
        @if hold.unchecked() {
            div.claudehold role="alert" {
                strong {
                    @if hold.outdated {
                        "The commit this run reviewed was checked for changes to "
                        code { ".claude" } " only before the branches you trust changed."
                    } @else {
                        "The commit this run reviewed wasn't checked for changes to "
                        code { ".claude" } "."
                    }
                }
                " " (CLAUDE_UNCHECKED_WHY)
            }
        }
    }
}

/// The field a form posts with what of `hold` its card showed, a commit's that
/// a run of the PR reviewed. [`shown`] reads it.
pub fn shown_field(hold: Option<&ClaudeHold>) -> Markup {
    let shown = hold.and_then(|_| serde_json::to_string(&Shown::of_run(hold)).ok());
    html! {
        @if let Some(shown) = shown { input type="hidden" name="shown" value=(shown); }
    }
}

/// What a form's `shown` field says. One that can't be read showed nothing.
pub fn shown(field: &str) -> Shown {
    serde_json::from_str(field).unwrap_or_default()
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
        (warning_box(key, hold, false, true))
        noscript { (warning(key, hold, false)) }
    }
}

/// What was `found`, for a PR to be merged into `base`.
fn finding(found: &Finding, base: Option<&str>) -> Markup {
    html! {
        @match found {
            Finding::Path(path) => { code { (visible_text(path)) } }
            Finding::Link { path, link, target } => {
                code { (visible_text(path)) } ", under " code { (visible_text(target)) }
                ", where " code { (visible_text(link)) } " leads"
            }
            Finding::Beneath(found) => {
                (finding(found, base)) ", from " (from(base)) ", not in this PR's own changes"
            }
        }
    }
}

/// `base`, a PR's base branch, if that's on record.
fn from(base: Option<&str>) -> Markup {
    html! {
        @if let Some(base) = base { code { (visible_text(base)) } } @else { "its base branch" }
    }
}

fn warning_box(key: &PrKey, hold: &ClaudeHold, manual: bool, folded: bool) -> Markup {
    if !hold.warns() {
        // Only a queued review waits for the check: with nothing queued,
        // nothing checks the head yet, and there's nothing to say.
        return html! {
            @if hold.waits() {
                p.claudewait.dim {
                    "Checking this head's changes for " code { ".claude" }
                    @if manual {
                        ". Manual reviews hold its review until you start it (r)."
                    } @else {
                        "; its review waits until that's done."
                    }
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
                } @else if hold.only_beneath() {
                    "Held: this PR's base branch, " (from(hold.base.as_deref())) ", has "
                    code { ".claude" } " changes that the default branch doesn't."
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
                        (finding(&found.finding, hold.base.as_deref()))
                        span.dim {
                            " · first at " code { (short(&found.head_sha)) }
                            @if &found.source != key {
                                @let url = found.source.url();
                                " of " (page::outbound(None, &url, None, &url))
                            }
                        }
                    }
                }
                @if let HeadCheck::Failed(why) = &hold.head {
                    li {
                        "Checking its current head failed, and is tried again when "
                        @if hold.queued { code { "serve" } " next starts or " }
                        "a review of a new head is queued: " (visible_text(why))
                    }
                }
            }
            @if hold.any_beneath() {
                (trusting(hold.base.as_deref()))
            }
        }
    }
}

/// How to stop the hold for what `base` has, and what that means.
fn trusting(base: Option<&str>) -> Markup {
    html! {
        p {
            "If you trust " (from(base)) ", add its name to " code { "trusted_bases" }
            " in this PR's profile. Then whatever is under " code { ".claude" }
            " on that branch, whoever pushed it, loads into the reviews of PRs onto it and can "
            "run commands as you, and no review is held for it. That goes for the branch of that "
            "name in every repository the profile has, and in those its agents can ask for: a PR "
            "onto it that one asks to read is checked out for it. Changes to " code { ".claude" }
            " that aren't on that branch still hold a PR."
        }
    }
}
