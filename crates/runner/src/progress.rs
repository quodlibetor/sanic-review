//! What git says of a fetch while it goes on, and whether that crawls.
//!
//! Its words are the remote's in part, so only numbers are taken from them.

use std::time::Duration;

use tokio::time::Instant;

/// How far a fetch has got.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Phase {
    /// The remote is asked, and gets what to send ready.
    #[default]
    Preparing,
    Receiving,
    /// Everything is here, and is being put together.
    Resolving,
}

/// One of git's progress lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub phase: Phase,
    /// Of this phase, up to 100.
    pub percent: Option<u8>,
    /// Bytes received so far.
    pub received: Option<u64>,
    /// Bytes a second, lately.
    pub speed: Option<u64>,
}

impl Progress {
    /// What `line` says, if it's one. `Preparing` has no numbers: they'd be the
    /// remote's word.
    pub(crate) fn parse(line: &str) -> Option<Self> {
        let line = line.trim();
        if line.starts_with("remote:") {
            return Some(Self::default());
        }
        let (phase, rest) = if let Some(rest) = line.strip_prefix("Receiving objects:") {
            (Phase::Receiving, rest)
        } else {
            (Phase::Resolving, line.strip_prefix("Resolving deltas:")?)
        };
        let percent = rest
            .split_once('%')
            .and_then(|(percent, _)| percent.trim().parse::<u8>().ok())
            .filter(|percent| *percent <= 100);
        // "45% (9/20), 1.50 MiB | 1.20 MiB/s, done."
        let mut amounts = rest
            .split_once("), ")
            .map_or("", |(_, rest)| rest)
            .split('|');
        let mut amount = || bytes(amounts.next()?);
        let (received, speed) = if phase == Phase::Receiving {
            (amount(), amount())
        } else {
            (None, None)
        };
        Some(Self {
            phase,
            percent,
            received,
            speed,
        })
    }
}

/// `1.50 MiB`, with whatever follows it, in bytes.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "it's rounded to begin with, and the cast saturates"
)]
fn bytes(text: &str) -> Option<u64> {
    let mut words = text.split_whitespace();
    let number: f64 = words.next()?.parse().ok()?;
    let unit = words.next()?.trim_end_matches(',').trim_end_matches("/s");
    let unit: f64 = match unit {
        "bytes" | "byte" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    (number.is_finite() && number >= 0.0).then_some((number * unit) as u64)
}

/// The longest line that's looked at, and the most kept of what else git says.
const LINE: usize = 1024;
const KEPT: usize = 8 * 1024;

/// Git's stderr as it comes, in pieces that may end anywhere.
#[derive(Debug, Default)]
pub(crate) struct Said {
    line: Vec<u8>,
    /// The last of what isn't progress, for the error.
    pub(crate) rest: String,
}

impl Said {
    /// Takes `piece`, telling `progress` what it says of that.
    pub(crate) fn take(&mut self, piece: &[u8], mut progress: impl FnMut(Progress)) {
        for byte in piece {
            if matches!(byte, b'\r' | b'\n') {
                self.end(&mut progress);
            } else if self.line.len() < LINE {
                self.line.push(*byte);
            }
        }
    }

    pub(crate) fn end(&mut self, progress: &mut impl FnMut(Progress)) {
        let line = String::from_utf8_lossy(&self.line).into_owned();
        self.line.clear();
        let said = Progress::parse(&line);
        if let Some(said) = said {
            progress(said);
        }
        // An error comes from the remote too, among its progress.
        let counts = line.contains("% (") || line.trim_end().ends_with("done.");
        if !(line.trim().is_empty() || said.is_some() && counts) {
            self.rest.push_str(&line);
            self.rest.push('\n');
        }
        if self.rest.len() > KEPT {
            let cut = self.rest.ceil_char_boundary(self.rest.len() - KEPT);
            self.rest.drain(..cut);
        }
    }
}

/// Whether an attempt at a fetch is so slow that a new connection is worth
/// starting over for. Only what's received counts: the remote may take long to
/// get it ready, and says little meanwhile.
#[derive(Debug)]
pub(crate) struct Crawl {
    /// Bytes a second that are fast enough.
    enough: u64,
    /// How long it may be slower.
    patience: Duration,
    /// Since it began to receive, and since it was last fast enough.
    receiving: Option<(Instant, Instant)>,
    last: Progress,
}

impl Crawl {
    pub(crate) fn new(enough: u64, patience: Duration) -> Self {
        Self {
            enough,
            patience,
            receiving: None,
            last: Progress::default(),
        }
    }

    pub(crate) fn note(&mut self, said: Progress, now: Instant) {
        self.last = said;
        if said.phase != Phase::Receiving {
            self.receiving = None;
            return;
        }
        let (_, fast) = self.receiving.get_or_insert((now, now));
        if said.speed.is_some_and(|speed| speed >= self.enough) {
            *fast = now;
        }
    }

    /// Whether it has been too slow for too long, and has long to go. Git says
    /// nothing while nothing comes, so this counts as slow too.
    pub(crate) fn is(&self, now: Instant) -> bool {
        let Some((began, fast)) = self.receiving else {
            return false;
        };
        let percent = u32::from(self.last.percent.unwrap_or(0));
        let left = if percent == 0 {
            Duration::MAX
        } else {
            (now - began) * (100 - percent.min(100)) / percent
        };
        now - fast >= self.patience && left > self.patience * 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn gits_lines_are_read_and_others_say_nothing() {
        let receiving = |percent, received, speed| Progress {
            phase: Phase::Receiving,
            percent,
            received,
            speed,
        };
        for (line, said) in [
            (
                "remote: Counting objects: 100% (5/5), done.",
                Some(Progress::default()),
            ),
            (
                "remote: Receiving objects: 99% (99/100)",
                Some(Progress::default()),
            ),
            (
                "Receiving objects:   0% (1/638755)",
                Some(receiving(Some(0), None, None)),
            ),
            (
                "Receiving objects:  45% (9/20), 1.50 MiB | 96.00 KiB/s",
                Some(receiving(Some(45), Some(MIB + MIB / 2), Some(96 * 1024))),
            ),
            (
                "Receiving objects: 100% (20/20), 2.00 GiB | 15.00 MiB/s, done.",
                Some(receiving(Some(100), Some(2048 * MIB), Some(15 * MIB))),
            ),
            (
                "Receiving objects: 100% (3/3), 512 bytes | 512.00 KiB/s, done.",
                Some(receiving(Some(100), Some(512), Some(512 * 1024))),
            ),
            (
                "Receiving objects: 400% (<b>), inf MiB | -3 KiB/s",
                Some(receiving(None, None, None)),
            ),
            (
                "Resolving deltas:  12% (1/8)",
                Some(Progress {
                    phase: Phase::Resolving,
                    percent: Some(12),
                    ..Progress::default()
                }),
            ),
            ("fatal: early EOF", None),
            ("", None),
        ] {
            assert_eq!(Progress::parse(line), said, "{line}");
        }
    }

    #[test]
    fn what_git_says_is_read_across_pieces_and_kept_only_so_far() {
        let mut said = Said::default();
        let mut seen = vec![];
        let long = format!("{}\n", "x".repeat(LINE * 2));
        let text =
            "Receiving objects:  5% (1/20)\rReceiving objects: 10% (2/20)\rfatal: early EOF\n";
        for piece in text.as_bytes().chunks(7) {
            said.take(piece, |p| seen.push(p.percent));
        }
        assert_eq!(seen, [Some(5), Some(10)]);
        assert_eq!(said.rest, "fatal: early EOF\n");
        for _ in 0..20 {
            said.take(long.as_bytes(), |_| {});
        }
        assert!(said.rest.len() <= KEPT);
    }

    #[test]
    fn only_a_slow_transfer_with_long_to_go_crawls() {
        let begin = Instant::now();
        let at = |secs| begin + Duration::from_secs(secs);
        let receiving = |percent, speed| Progress {
            phase: Phase::Receiving,
            percent: Some(percent),
            received: None,
            speed: Some(speed),
        };
        let crawl = || Crawl::new(100, Duration::from_secs(10));

        let mut preparing = crawl();
        preparing.note(Progress::default(), at(0));
        assert!(!preparing.is(at(600)));

        let mut slow = crawl();
        slow.note(receiving(1, 5), at(0));
        slow.note(receiving(2, 5), at(9));
        assert!(!slow.is(at(9)) && slow.is(at(10)));
        // Fast for a moment, it's given as long again; then nothing comes.
        slow.note(receiving(3, 200), at(11));
        assert!(!slow.is(at(20)) && slow.is(at(21)));
        slow.note(
            Progress {
                phase: Phase::Resolving,
                ..Progress::default()
            },
            at(22),
        );
        assert!(!slow.is(at(600)));

        let mut nearly = crawl();
        nearly.note(receiving(90, 5), at(0));
        assert!(!nearly.is(at(60)) && nearly.is(at(300)));
    }
}
