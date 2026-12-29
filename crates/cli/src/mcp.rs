//! What agents can ask `serve` for while they run, over MCP.
//!
//! Claude Code starts `sanic-review mcp-bridge` ([`bridge`]), which speaks MCP
//! with it and passes each call to `serve` over a Unix socket only you can
//! open ([`endpoint`]). `serve` decides what a call may have by its own record
//! ([`access`]): the bridge says only which run or chat it's for ([`chats`]). See "The
//! agent's own tools" in `docs/DESIGN.md`.

pub mod access;
pub mod bridge;
#[cfg(test)]
pub(crate) mod calls;
pub mod chats;
pub mod endpoint;
mod fetches;
mod turns;

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

use color_eyre::eyre::Result;
use sanic_core::data_tools::DataTool;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// Raised when what the two sides say changes: the binary can be replaced
/// while `serve` runs, so a bridge may be another version than it.
const PROTOCOL: u32 = 2;

/// The most one request to `serve` may take.
const MAX_LINE: usize = 16 * 1024;

/// The most its answer may, which can hold a search's results.
const MAX_ANSWER: usize = 64 * 1024;

const SOCKET: &str = "serve.sock";

/// Whose agent a call is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Caller {
    Run(i64),
    /// The chat with this id, which isn't its run's.
    Chat(i64),
}

/// One tool call, a line of JSON.
#[derive(Debug, Serialize, Deserialize)]
struct Request {
    protocol: u32,
    caller: Caller,
    tool: String,
    arguments: Value,
}

/// What a call comes to, a line of JSON.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Given(Value),
    Refused(Refusal),
}

/// Why a call got nothing, for the agent to act on. It's shown to the agent,
/// so nothing goes in it that the agent mustn't know, git's errors included:
/// they can hold credentials from `github.git_url`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    code: String,
    message: String,
    /// More for the run's record, which only you see.
    #[serde(skip)]
    detail: Option<String>,
}

impl Refusal {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            detail: None,
        }
    }

    /// As it goes on the run's record.
    fn recorded(&self) -> String {
        let Self { code, detail, .. } = self;
        match detail {
            Some(detail) => format!("{code}: {detail}"),
            None => code.clone(),
        }
    }
}

/// Calls `tool` with `arguments`, and gives what an agent that may would read.
/// An error if it can't be run. `hear` gets what it says as it says it.
pub async fn try_data_tool(
    tool: &DataTool,
    arguments: &Value,
    data_dir: &Path,
    hear: &mut (dyn FnMut(sanic_runner::outputs::News) + Send),
) -> Result<bridge::Told> {
    let answer = access::data::try_out(tool, arguments, data_dir, hear).await?;
    Ok(bridge::told(match answer {
        Ok(given) => Answer::Given(given),
        Err(refusal) => Answer::Refused(refusal),
    }))
}

/// Where the socket and what guards it are.
fn socket_dir(data_dir: &Path) -> PathBuf {
    sanic_runner::chat::tools_dir(data_dir)
}

/// A path to the socket in `dir` that a socket address has room for, for as
/// long as this is kept.
struct SocketPath {
    path: PathBuf,
    /// What a path through `/proc/self/fd` goes by.
    _dir: Option<File>,
}

/// The longest path used as it is. Linux has room for a few more bytes and
/// macOS for fewer than Linux.
const MAX_PATH: usize = 100;

impl SocketPath {
    fn new(dir: &Path) -> io::Result<Self> {
        let path = dir.join(SOCKET);
        if path.as_os_str().len() <= MAX_PATH {
            return Ok(Self { path, _dir: None });
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let dir = File::open(dir)?;
            Ok(Self {
                path: format!("/proc/self/fd/{}/{SOCKET}", dir.as_raw_fd()).into(),
                _dir: Some(dir),
            })
        }
        #[cfg(not(target_os = "linux"))]
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is too long for a Unix socket", path.display()),
        ))
    }
}

/// The next line of `from`, without its end, or `None` at its end. An error
/// if it's longer than `limit`, or cut off.
async fn read_line(
    from: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let most = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    from.take(most).read_until(b'\n', &mut line).await?;
    if line.is_empty() {
        return Ok(None);
    }
    if line.pop() != Some(b'\n') {
        let why = "a line that's cut off, or too long";
        return Err(io::Error::new(io::ErrorKind::InvalidData, why));
    }
    Ok(Some(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lines_are_bounded_and_whole() {
        let mut from: &[u8] = b"one\n\n123456789\ncut";
        assert_eq!(
            read_line(&mut from, 5).await.unwrap(),
            Some(b"one".to_vec())
        );
        assert_eq!(read_line(&mut from, 5).await.unwrap(), Some(Vec::new()));
        assert!(read_line(&mut from, 5).await.is_err());
        let mut from: &[u8] = b"cut";
        assert!(read_line(&mut from, 5).await.is_err());
        assert_eq!(read_line(&mut from, 5).await.unwrap(), None);
    }
}
