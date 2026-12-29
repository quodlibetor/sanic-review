//! Asking you before a command starts an agent past a `.claude` warning.

use std::{
    fs::File,
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    os::fd::AsFd,
    time::Duration,
};

use color_eyre::{
    Section,
    eyre::{Report, Result, WrapErr, eyre},
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    termios::{QueueSelector, tcflush},
};

use crate::ended::tell;

/// Goes on past the `.claude` warning just printed only if you say so: with
/// `--past-hold` (`given`), or by answering `question` in the terminal. An
/// error, which starts nothing, if you don't or there's no terminal to ask in.
pub(crate) fn past_hold(given: bool, question: &str) -> Result<()> {
    if given {
        return Ok(());
    }
    can_ask()?;
    put(question, std::io::stderr())?;
    heed(is_yes(std::io::stdin().lock())?)
}

/// Goes on only if you answer `question` with a yes in the terminal: nothing
/// else can say it for you. It's asked there even if stdin is something else.
pub(crate) fn in_terminal(question: &str) -> Result<()> {
    let terminal = File::options().read(true).write(true).open("/dev/tty");
    let terminal = terminal
        .ok()
        .filter(|_| std::io::stderr().is_terminal())
        .ok_or_else(|| eyre!("not done: only you can say yes, and there's no terminal to ask in"))
        .suggestion("run it yourself, in a terminal")?;
    tcflush(&terminal, QueueSelector::IFlush).wrap_err("clearing what was typed before")?;
    put(question, &terminal)?;
    is_yes(BufReader::new(&terminal))?
        .then_some(())
        .ok_or_else(|| eyre!("not done, as you asked"))
}

/// [`past_hold`] once something listens for Ctrl-C, which then no longer ends
/// the process by itself: `interrupted` is a no. It leaves nothing reading the
/// terminal, which the UI may have next.
pub(crate) async fn past_hold_unless(
    given: bool,
    question: &str,
    interrupted: impl Future<Output = ()>,
) -> Result<()> {
    if given {
        return Ok(());
    }
    can_ask()?;
    put(question, std::io::stderr())?;
    heed(answer(std::io::stdin(), interrupted).await?)
}

/// Whether the answer that comes `from` a terminal is a yes. It's only read once
/// there's a line, so waiting for that can end.
async fn answer(from: impl AsFd + Read, interrupted: impl Future<Output = ()>) -> Result<bool> {
    let typed = async {
        while !has_line(&from).wrap_err("waiting for your answer")? {
            tokio::time::sleep(LOOK_EVERY).await;
        }
        Ok::<_, Report>(())
    };
    tokio::select! {
        biased;
        () = interrupted => {
            tell!("");
            return Err(eyre!("interrupted"));
        }
        typed = typed => typed?,
    }
    is_yes(BufReader::new(from))
}

/// How often the terminal is looked at for an answer.
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// Whether reading `from`, a terminal, returns at once: with a line, or because
/// it's gone.
fn has_line(from: &impl AsFd) -> std::io::Result<bool> {
    let mut fds = [PollFd::new(from, PollFlags::IN)];
    match poll(&mut fds, Some(&Timespec::default())) {
        Ok(ready) => Ok(ready > 0),
        Err(Errno::INTR) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Fails, saying what to do, without a terminal to ask you in. What was typed there
/// before is dropped: it's no answer to a warning you hadn't seen yet.
fn can_ask() -> Result<()> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() || !std::io::stderr().is_terminal() {
        return Err(eyre!(
            "not started: that has to be your choice, and there's no terminal to ask you in"
        ))
        .suggestion("read what it changes there, then pass --past-hold to start it anyway");
    }
    tcflush(&stdin, QueueSelector::IFlush).wrap_err("clearing what was typed before")?;
    Ok(())
}

fn put(question: &str, mut to: impl Write) -> Result<()> {
    write!(to, "{question} [y/N] ")
        .and_then(|()| to.flush())
        .wrap_err("asking you")
}

fn heed(yes: bool) -> Result<()> {
    yes.then_some(())
        .ok_or_else(|| eyre!("not started, as you asked"))
}

/// Whether the line that's next is a yes. Anything else is a no.
fn is_yes(mut from: impl BufRead) -> Result<bool> {
    let mut answer = String::new();
    from.read_line(&mut answer)
        .wrap_err("reading your answer")?;
    let answer = answer.trim();
    Ok(["y", "yes"]
        .iter()
        .any(|yes| answer.eq_ignore_ascii_case(yes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_yes_is_one() {
        for (answer, yes) in [
            ("y\n", true),
            (" YES \n", true),
            ("\n", false),
            ("", false),
            ("n\n", false),
            ("yep\n", false),
        ] {
            assert_eq!(is_yes(answer.as_bytes()).unwrap(), yes, "{answer:?}");
        }
        let mut asked = Vec::new();
        put("Start it?", &mut asked).unwrap();
        assert_eq!(asked, b"Start it? [y/N] ");
    }

    #[tokio::test]
    async fn an_interrupt_is_a_no_and_leaves_the_terminal_alone() {
        use std::os::unix::net::UnixStream;

        let (mut you, terminal) = UnixStream::pair().unwrap();
        let refused = answer(&terminal, async {}).await.unwrap_err();
        assert_eq!(refused.to_string(), "interrupted");
        // What you type next is whoever's that reads it next.
        you.write_all(b"y\n").unwrap();
        assert!(answer(&terminal, std::future::pending()).await.unwrap());
    }
}
