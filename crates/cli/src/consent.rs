//! Asking you before a command starts an agent past a `.claude` warning.

use std::io::{BufRead, IsTerminal, Write};

use color_eyre::{
    Section,
    eyre::{Result, WrapErr, eyre},
};

/// Goes on past the `.claude` warning just printed only if you say so: with
/// `--past-hold` (`given`), or by answering `question` in the terminal. An
/// error, which starts nothing, if you don't or there's no terminal to ask in.
pub(crate) fn past_hold(given: bool, question: &str) -> Result<()> {
    if given {
        return Ok(());
    }
    let stdin = std::io::stdin();
    if !stdin.is_terminal() || !std::io::stderr().is_terminal() {
        return Err(eyre!(
            "not started: that has to be your choice, and there's no terminal to ask you in"
        ))
        .suggestion("read what it changes there, then pass --past-hold to start it anyway");
    }
    if says_yes(question, stdin.lock(), std::io::stderr())? {
        Ok(())
    } else {
        Err(eyre!("not started, as you asked"))
    }
}

/// Whether the answer to `question` is a yes. Anything else is a no.
fn says_yes(question: &str, mut from: impl BufRead, mut to: impl Write) -> Result<bool> {
    let mut answer = String::new();
    write!(to, "{question} [y/N] ")
        .and_then(|()| to.flush())
        .and_then(|()| from.read_line(&mut answer))
        .wrap_err("asking whether to start it")?;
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
            let mut asked = Vec::new();
            let said = says_yes("Start it?", answer.as_bytes(), &mut asked).unwrap();
            assert_eq!(said, yes, "{answer:?}");
            assert_eq!(asked, b"Start it? [y/N] ");
        }
    }
}
