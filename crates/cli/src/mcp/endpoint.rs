//! `serve`'s end of the socket agents' tool calls come over.

use std::{
    fs::{DirBuilder, File, OpenOptions, Permissions, TryLockError},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use color_eyre::eyre::{Result, WrapErr};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
};
use tracing::{debug, warn};

use super::{
    Answer, MAX_LINE, PROTOCOL, Refusal, Request, SOCKET, SocketPath, access::Access, read_line,
    socket_dir,
};

/// How long a connection has to say what it wants, and to take the answer.
const PATIENCE: Duration = Duration::from_secs(10);

/// How many connections are served at once; another waits to be accepted.
const MAX_CONNECTIONS: usize = 64;

/// The socket, listened on. Only one `serve` on a data dir has it.
pub struct Endpoint {
    listener: UnixListener,
    path: PathBuf,
    /// Held for as long as the socket is this `serve`'s. A crash lets go of
    /// it, so the next one knows the socket left there is stale.
    _lock: File,
}

impl Endpoint {
    /// Listens for `data_dir`'s bridges, in place of a `serve` that's gone.
    /// `None` if another one has the socket.
    pub fn open(data_dir: &Path) -> Result<Option<Self>> {
        let dir = socket_dir(data_dir);
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .wrap_err_with(|| format!("creating {}", dir.display()))?;
        // First, so nobody else can reach the socket however it's made.
        only_yours(&dir, 0o700)?;
        let lock = dir.join("serve.lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&lock)
            .wrap_err_with(|| format!("opening {}", lock.display()))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(err)) => {
                return Err(err).wrap_err("locking the agents' socket");
            }
        }
        let path = dir.join(SOCKET);
        match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                return Err(err).wrap_err_with(|| format!("removing {}", path.display()));
            }
            _ => {}
        }
        let listener = SocketPath::new(&dir)
            .and_then(|at| UnixListener::bind(&at.path))
            .wrap_err_with(|| format!("listening on {}", path.display()))?;
        only_yours(&path, 0o600)?;
        Ok(Some(Self {
            listener,
            path,
            _lock: lock,
        }))
    }

    /// Answers calls by what `access` says, until this is dropped.
    pub async fn serve(self, access: Arc<Access>) {
        let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let Ok(slot) = Arc::clone(&connections).acquire_owned().await else {
                return;
            };
            let stream = match self.listener.accept().await {
                Ok((stream, _)) => stream,
                Err(err) => {
                    // Such as too many open files, which would fail again at
                    // once.
                    warn!("accepting an agent's call failed: {err}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let peer = stream.peer_cred().ok().map(|peer| peer.uid());
            if !may_ask(peer, rustix::process::getuid().as_raw()) {
                warn!("refused a call from another user's process");
                continue;
            }
            let access = Arc::clone(&access);
            tokio::spawn(async move {
                if let Err(err) = answer(stream, &access).await {
                    debug!("an agent's call ended early: {err}");
                }
                drop(slot);
            });
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // The lock goes after this, so it's never another's that's removed.
        let _ = std::fs::remove_file(&self.path);
    }
}

fn only_yours(path: &Path, mode: u32) -> Result<()> {
    std::fs::set_permissions(path, Permissions::from_mode(mode))
        .wrap_err_with(|| format!("making {} yours alone", path.display()))
}

/// Whether a process of user `peer` may ask a `serve` of user `us`; one that
/// can't be told may not. The directory's permissions keep others out
/// already.
fn may_ask(peer: Option<u32>, us: u32) -> bool {
    peer == Some(us)
}

/// Answers the one call `stream` makes. The call is dropped when the other
/// end goes: Claude Code may kill a bridge without a word.
async fn answer(stream: UnixStream, access: &Access) -> std::io::Result<()> {
    let (from, mut to) = stream.into_split();
    let mut from = BufReader::new(from);
    let Some(line) = tokio::time::timeout(PATIENCE, read_line(&mut from, MAX_LINE)).await?? else {
        return Ok(());
    };
    let answer = match parse(&line) {
        Ok(Request {
            caller,
            tool,
            arguments,
            ..
        }) => {
            let mut more = [0];
            tokio::select! {
                answer = access.call(caller, &tool, arguments) => answer,
                // Its end, or something after its one request.
                _ = from.read(&mut more) => return Ok(()),
            }
        }
        Err(refusal) => Err(refusal),
    };
    let answer = answer.map_or_else(Answer::Refused, Answer::Given);
    let mut line = serde_json::to_vec(&answer)?;
    line.push(b'\n');
    tokio::time::timeout(PATIENCE, to.write_all(&line)).await?
}

fn parse(line: &[u8]) -> Result<Request, Refusal> {
    let malformed = || Refusal::new("invalid_request", "sanic-review couldn't read the request.");
    let request: Value = serde_json::from_slice(line).map_err(|_| malformed())?;
    // Before the rest, which another version may say otherwise.
    if request["protocol"] != PROTOCOL {
        return Err(Refusal::new(
            "serve_unavailable",
            "sanic-review was updated since its `serve` or this session started, so they can't \
             talk to each other. Go on without this tool, or in a chat, ask the reviewer to restart \
             `serve` and start the chat again.",
        ));
    }
    serde_json::from_value(request).map_err(|_| malformed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_your_own_processes_may_ask() {
        assert!(may_ask(Some(1000), 1000));
        assert!(!may_ask(Some(0), 1000));
        assert!(!may_ask(None, 1000));
    }

    #[tokio::test]
    async fn the_socket_is_yours_alone_and_one_serves() {
        let dir = tempfile::TempDir::new().unwrap();
        let data = dir.path().join("data");
        let sock = data.join("mcp").join(SOCKET);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let first = Endpoint::open(&data).unwrap().unwrap();
        assert_eq!(mode(&sock), 0o600);
        assert_eq!(mode(&data.join("mcp")), 0o700);
        // Another `serve` leaves the socket alone.
        assert!(Endpoint::open(&data).unwrap().is_none());
        assert!(sock.exists());
        drop(first);
        assert!(!sock.exists());

        // One that was killed leaves its socket, and maybe a directory that
        // others can read.
        std::os::unix::net::UnixListener::bind(&sock).unwrap();
        only_yours(&data.join("mcp"), 0o755).unwrap();
        let next = Endpoint::open(&data).unwrap().unwrap();
        assert_eq!(mode(&data.join("mcp")), 0o700);
        assert!(std::os::unix::net::UnixStream::connect(&sock).is_ok());
        drop(next);
    }
}
