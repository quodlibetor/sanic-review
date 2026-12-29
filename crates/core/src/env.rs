//! Environment variables: which ones no agent or data tool may have, which
//! look like they hold a secret, and reading a file of them.

use std::ffi::OsStr;

/// Whether an environment variable named `name` may carry a GitHub
/// credential, ignoring case: one naming GitHub, or starting `GH_`, that
/// also names a token, PAT, secret, password, key, credential or
/// authentication, or a token or password of git's. So `GH_TOKEN` and
/// `MISE_GITHUB_TOKEN` do, and `GITHUB_REPOSITORY`, `GH_HOST` and
/// `GIT_AUTHOR_NAME` don't.
#[must_use]
pub fn is_token_var(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_uppercase();
    // `AUTHOR` has nothing to do with `AUTH`.
    let name = name.replace("AUTHORIZ", "AUTH").replace("AUTHOR", "");
    let has = |parts: &[&str]| parts.iter().any(|part| name.contains(part));
    let github = name.contains("GITHUB") || name.starts_with("GH_");
    // Fewer for git's own, whose `GIT_EXEC_PATH` and `GIT_CONFIG_KEY_0` it needs.
    github && has(&["TOKEN", "PAT", "SECRET", "PASSWORD", "KEY", "CRED", "AUTH"])
        || name.starts_with("GIT_") && has(&["TOKEN", "PASSWORD", "CRED"])
}

/// Whether `value` has a GitHub token in it, by how those begin, whatever its
/// variable is called.
#[must_use]
pub fn has_github_token(value: &[u8]) -> bool {
    const BEGINNINGS: [&[u8]; 6] = [b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_", b"github_pat_"];
    /// Fewer than any has after that.
    const LEAST: usize = 16;
    let of_word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    (0..value.len()).any(|at| {
        let begins = BEGINNINGS.iter().find(|with| value[at..].starts_with(with));
        begins.is_some_and(|with| {
            let rest = &value[at + with.len()..];
            (at == 0 || !of_word(&value[at - 1]))
                && rest.iter().take_while(|b| of_word(b)).count() >= LEAST
        })
    })
}

/// What Claude Code tells the programs of a session about it, a token to
/// message it with included. An agent whose review or chat was started from
/// within one isn't part of it, so its environment goes without these.
pub const SESSION_VARS: [&str; 10] = [
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
];

/// Whether `name` is one of the numbered variables that git takes config from. It
/// runs nothing at all if one that they count is missing, so without one of them
/// it has to go without all.
#[must_use]
pub fn is_git_config_var(name: &str) -> bool {
    name == "GIT_CONFIG_COUNT"
        || name.starts_with("GIT_CONFIG_KEY_")
        || name.starts_with("GIT_CONFIG_VALUE_")
}

/// Whether a data tool's command never gets the variable `name` with this
/// `value`, whatever sets it.
#[must_use]
pub fn is_withheld(name: &str, value: &[u8]) -> bool {
    is_token_var(OsStr::new(name)) || SESSION_VARS.contains(&name) || has_github_token(value)
}

/// Whether a variable named `name` looks like it holds a secret, so that its
/// value is masked in what an agent gets.
#[must_use]
pub fn is_secret_var(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    let parts = [
        "TOKEN",
        "SECRET",
        "PASSW",
        "PASSPHRASE",
        "KEY",
        "CREDENTIAL",
        "AUTH",
        "COOKIE",
        "DSN",
    ];
    // `PATH` isn't one.
    let words = ["PAT", "PASS", "PWD", "CREDS"];
    // The shell's own `PWD` is a directory.
    name != "PWD"
        && name != "OLDPWD"
        && (parts.iter().any(|part| name.contains(part))
            || name.split('_').any(|word| words.contains(&word))
            || ["DBPASS", "PGPASS"].contains(&&*name))
}

/// Whether a variable can be called `name`.
#[must_use]
pub fn is_name(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Reads `NAME=value` lines, as in a `.env` file: blank lines and comments are
/// skipped, `export` may come first, and a value may be in quotes. Nothing is
/// expanded, and a value ends with its line.
///
/// # Errors
///
/// The number of the first line that isn't one. Not what it says, which may be
/// a secret.
pub fn parse_file(text: &str) -> Result<Vec<(String, String)>, usize> {
    let mut vars = Vec::new();
    for (at, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let assigned = line.strip_prefix("export ").unwrap_or(line);
        let var = assigned.split_once('=').and_then(|(name, value)| {
            let name = name.trim();
            is_name(name).then_some((name, unquoted(value.trim())?))
        });
        let (name, value) = var.ok_or(at + 1)?;
        if value.contains('\0') {
            return Err(at + 1);
        }
        vars.push((name.to_owned(), value));
    }
    Ok(vars)
}

/// The value written as `raw`, or `None` if its quotes don't close or
/// something other than a comment follows them.
fn unquoted(raw: &str) -> Option<String> {
    let done = |rest: &str| {
        let rest = rest.trim_start();
        rest.is_empty() || rest.starts_with('#')
    };
    if let Some(quoted) = raw.strip_prefix('\'') {
        let (value, rest) = quoted.split_once('\'')?;
        return done(rest).then(|| value.to_owned());
    }
    let Some(quoted) = raw.strip_prefix('"') else {
        let comment = raw.find(" #").or_else(|| raw.find("\t#"));
        let value = comment.map_or(raw, |at| &raw[..at]);
        return Some(value.trim_end().to_owned());
    };
    let mut value = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return done(chars.as_str()).then_some(value),
            '\\' => match chars.next()? {
                'n' => value.push('\n'),
                'r' => value.push('\r'),
                't' => value.push('\t'),
                c @ ('"' | '\\' | '$' | '`') => value.push(c),
                c => value.extend(['\\', c]),
            },
            c => value.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_files_lines_are_read_without_expanding_anything() {
        let text = "# mine\n\nROLE=reader # who\nexport A = 'x $HOME \"y\"' # b\n\
                    B=\"line\\none \\\"q\\\" $(id)\"\nEMPTY=\nURL=http://h/#frag\r\n";
        let var = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        assert_eq!(
            parse_file(text).unwrap(),
            [
                var("ROLE", "reader"),
                var("A", "x $HOME \"y\""),
                var("B", "line\none \"q\" $(id)"),
                var("EMPTY", ""),
                var("URL", "http://h/#frag"),
            ]
        );
        for bad in ["A=1\nnope", "A=1\n1A=2", "A=1\nB=\"open", "A=1\nB='x' y"] {
            assert_eq!(parse_file(bad), Err(2), "{bad}");
        }
    }

    #[test]
    fn secrets_are_told_by_name() {
        for name in [
            "DB_PASSWORD",
            "api_key",
            "X_PAT",
            "PGPASSWORD",
            "AWS_SESSION_TOKEN",
        ] {
            assert!(is_secret_var(name), "{name}");
        }
        for name in ["PATH", "HOME", "PWD", "ROLE", "AWS_PROFILE", "USER"] {
            assert!(!is_secret_var(name), "{name}");
        }
        assert!(
            is_withheld("MISE_GITHUB_TOKEN", b"") && is_withheld("CLAUDE_CODE_SESSION_ID", b"")
        );
        assert!(!is_withheld("API_TOKEN", b"ring"));
    }

    #[test]
    fn a_github_credential_is_told_by_name_or_by_value() {
        for name in [
            "GITHUB_AUTH",
            "GITHUB_AUTHORIZATION",
            "GITHUB_CREDENTIALS",
            "gh_auth",
            "GIT_PASSWORD",
            "GIT_TOKEN",
        ] {
            assert!(is_token_var(OsStr::new(name)), "{name}");
        }
        for name in [
            "GITHUB_AUTHOR",
            "GIT_AUTHOR_NAME",
            "GIT_EXEC_PATH",
            "GIT_CONFIG_KEY_0",
            "GIT_ASKPASS",
        ] {
            assert!(!is_token_var(OsStr::new(name)), "{name}");
        }
        let token = format!("ghp_{}", "r1Ng".repeat(9));
        for value in [
            token.clone(),
            format!("https://tails:{token}@github.com/o/r"),
            format!("github_pat_{}", "r1Ng_".repeat(9)),
        ] {
            assert!(is_withheld("HOMEBREW_TOKEN", value.as_bytes()), "{value}");
        }
        for value in ["ghp_", "ghp_short", "ring", ""] {
            assert!(!is_withheld("HOMEBREW_TOKEN", value.as_bytes()), "{value}");
        }
        assert!(!has_github_token(format!("x{token}").as_bytes()));
    }
}
