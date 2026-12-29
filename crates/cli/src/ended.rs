//! What ends sanic-review from outside its terminal's keys: SIGTERM, as from
//! systemd, and SIGHUP, as its terminal closes.

use std::sync::OnceLock;

use tokio::signal::unix::{Signal, SignalKind, signal};
use tracing::warn;

/// Writes a line to stderr. Not `eprintln!`, which panics once the terminal is
/// gone, before what's left of the shutdown is done.
macro_rules! tell {
    ($($arg:tt)*) => {{
        let _ = std::io::Write::write_fmt(
            &mut std::io::stderr(),
            format_args!("{}\n", format_args!($($arg)*)),
        );
    }};
}
pub(crate) use tell;

/// Both signals, from when it's made.
#[derive(Debug)]
pub(crate) struct Ended {
    term: Option<Signal>,
    hangup: Option<Signal>,
}

impl Ended {
    pub fn listen() -> Self {
        let listen = |kind| {
            let heard = signal(kind);
            heard
                .inspect_err(|err| warn!("can't listen for {kind:?}: {err}"))
                .ok()
        };
        // Asked first: listening for it is what would end its being ignored.
        let hangup = (!ignores_hangup()).then(SignalKind::hangup);
        Self {
            term: listen(SignalKind::terminate()),
            hangup: hangup.and_then(listen),
        }
    }

    /// The next of either.
    pub async fn recv(&mut self) {
        tokio::select! {
            () = next(&mut self.term) => {}
            () = next(&mut self.hangup) => {}
        }
    }
}

/// The next signal; never, if they can't be listened for.
pub(crate) async fn next(heard: &mut Option<Signal>) {
    if let Some(signal) = heard
        && signal.recv().await.is_some()
    {
        return;
    }
    std::future::pending::<()>().await;
}

/// Ctrl-C or SIGTERM while `serve` is already stopping. Not SIGHUP: a closing
/// terminal's shell and the kernel may each send one.
pub(crate) async fn again() {
    let mut term = signal(SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = next(&mut term) => {}
    }
}

/// Whether this process was started to ignore SIGHUP, as by `nohup`.
fn ignores_hangup() -> bool {
    static IGNORES: OnceLock<bool> = OnceLock::new();
    *IGNORES.get_or_init(|| {
        let status = std::fs::read_to_string("/proc/self/status");
        let mask = status.ok().and_then(|status| {
            let line = status.lines().find_map(|line| line.strip_prefix("SigIgn:"));
            line.map(|mask| mask.trim().to_owned())
        });
        // Where there's no `/proc`, as on macOS.
        let mask = mask.or_else(|| {
            let ps = std::process::Command::new("ps")
                .args(["-o", "ignored=", "-p", &std::process::id().to_string()])
                .output();
            String::from_utf8(ps.ok()?.stdout).ok()
        });
        mask.is_some_and(|mask| has_hangup(&mask))
    })
}

/// Whether the first signal, which is SIGHUP, is in `mask`, in hex.
fn has_hangup(mask: &str) -> bool {
    let last = mask.trim().chars().last().and_then(|c| c.to_digit(16));
    last.is_some_and(|last| last & 1 == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mask_has_sighup_in_its_first_bit() {
        for (mask, has) in [
            ("0000000000000001", true),
            ("0000000000001007\n", true),
            ("0000000000001000", false),
            ("0", false),
            ("", false),
        ] {
            assert_eq!(has_hangup(mask), has, "{mask}");
        }
    }
}
