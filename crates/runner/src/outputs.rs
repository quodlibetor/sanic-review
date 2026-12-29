//! What data tools' commands say, for the user alone.
//!
//! A command that logs the user in can only ask on its stderr, so what each says
//! is written down while it runs, for the dashboard and the TUI to show. It's in
//! a directory of its own in the data dir, which no agent is given: a run's own
//! dir is one that its agent reads.

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use color_eyre::eyre::{Result, WrapErr, ensure, eyre};
use sanic_core::pr::PrKey;
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::warn;

use crate::claude::KillGroup;

/// The most bytes read of what a call's command said. What's written is held to
/// less as it comes.
const MAX_READ: u64 = 1 << 20;

/// What there is to hear of a command while it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum News {
    /// It started, as this process, whose group it leads.
    Started(u32),
    /// All that it has said so far.
    Said(Heard),
}

/// What a command has said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Heard {
    pub stdout: Said,
    pub stderr: Said,
}

impl Heard {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stdout.text.is_empty() && self.stderr.text.is_empty()
    }
}

/// One of its two outputs, masked and without what a terminal would act on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Said {
    pub text: String,
    /// Whether there was more: of stdout after this, and of stderr before it.
    pub cut: bool,
}

/// A call that isn't over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Going {
    /// Its row in the store.
    pub call: i64,
    pub run: i64,
    pub key: PrKey,
    pub tool: String,
    pub stage: Stage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// For its turn, or for GitHub to say that it may run.
    Waiting,
    /// Since then.
    Running(Instant),
}

pub struct Outputs {
    dir: PathBuf,
    /// Where runs keep their files, which these go with.
    runs: PathBuf,
    going: Mutex<BTreeMap<i64, Going>>,
    changed: watch::Sender<u64>,
}

impl Outputs {
    /// Those of a data dir: the same ones for all that ask in this process.
    #[must_use]
    pub fn in_data_dir(data_dir: &Path) -> Arc<Self> {
        static ALL: LazyLock<Mutex<HashMap<PathBuf, Arc<Outputs>>>> = LazyLock::new(Mutex::default);
        let mut all = ALL.lock().unwrap_or_else(PoisonError::into_inner);
        let new = || {
            Arc::new(Self {
                dir: data_dir.join("tool-outputs"),
                runs: data_dir.join("runs"),
                going: Mutex::default(),
                changed: watch::Sender::new(0),
            })
        };
        Arc::clone(all.entry(data_dir.to_owned()).or_insert_with(new))
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<i64, Going>> {
        self.going.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self) {
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Moves when a call starts, runs, says something or ends.
    #[must_use]
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// The calls that aren't over, oldest first.
    #[must_use]
    pub fn going(&self) -> Vec<Going> {
        self.lock().values().cloned().collect()
    }

    /// Has the call that `record` puts on record, by the row it gives, going until
    /// what this gives is dropped. Whoever finds it on record before then finds
    /// it here too.
    ///
    /// # Errors
    ///
    /// `record`'s.
    pub fn begin(
        self: &Arc<Self>,
        run: i64,
        key: &PrKey,
        tool: &str,
        record: impl FnOnce() -> Result<i64>,
    ) -> Result<Call> {
        let mut all = self.lock();
        let call = record()?;
        let going = Going {
            call,
            run,
            key: key.clone(),
            tool: tool.to_owned(),
            stage: Stage::Waiting,
        };
        all.insert(call, going);
        drop(all);
        self.change();
        Ok(Call {
            outputs: Arc::clone(self),
            id: call,
            run,
            url: key.url(),
            kept: Heard::default(),
            failed: false,
            pid: None,
        })
    }

    fn file(&self, run: i64, call: i64) -> PathBuf {
        self.dir.join(run.to_string()).join(format!("{call}.json"))
    }

    /// What the command of `run`'s `call` has said, if it ran.
    ///
    /// # Errors
    ///
    /// If it can't be read, or isn't what this would write.
    pub fn read(&self, run: i64, call: i64) -> Result<Option<Heard>> {
        let path = self.file(run, call);
        let read = || {
            // Not through a link, nor from one that isn't a file.
            for (path, dir) in [(path.parent().unwrap_or(&self.dir), true), (&path, false)] {
                let kind = fs::symlink_metadata(path)?.file_type();
                if (dir && !kind.is_dir()) || (!dir && !kind.is_file()) {
                    return Err(io::Error::other("it isn't a plain file"));
                }
            }
            let mut text = Vec::new();
            File::open(&path)?
                .take(MAX_READ + 1)
                .read_to_end(&mut text)?;
            Ok(text)
        };
        let text = match read() {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).wrap_err_with(|| format!("reading {}", path.display()));
            }
        };
        ensure!(
            text.len() as u64 <= MAX_READ,
            "{} is too long",
            path.display()
        );
        let kept: Value = serde_json::from_slice(&text)
            .wrap_err_with(|| format!("reading {}", path.display()))?;
        let said = |name: &str| {
            let said = &kept[name];
            Some(Said {
                text: said["text"].as_str()?.to_owned(),
                cut: said["cut"].as_bool()?,
            })
        };
        let heard = said("stdout").zip(said("stderr"));
        let (stdout, stderr) = heard.ok_or_else(|| eyre!("{} isn't one", path.display()))?;
        Ok(Some(Heard { stdout, stderr }))
    }

    /// Removes what the calls of `run` said, as its files go.
    ///
    /// # Errors
    ///
    /// If some of it is left.
    pub fn clear(&self, run: i64) -> Result<()> {
        let dir = self.dir.join(run.to_string());
        match fs::remove_dir_all(&dir) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                Err(err).wrap_err_with(|| format!("removing {}", dir.display()))
            }
            _ => Ok(()),
        }
    }

    /// Ends the commands that a `serve` left running when it was killed, and
    /// removes what's left of runs whose own files are gone.
    pub fn sweep(&self) {
        let Ok(kept) = fs::read_dir(&self.dir) else {
            return;
        };
        for run in kept.flatten() {
            self.end_left(&run.path());
            let gone = matches!(self.runs.join(run.file_name()).try_exists(), Ok(false));
            if gone && let Err(err) = fs::remove_dir_all(run.path()) {
                warn!(dir = %run.path().display(), "removing what a run's data tools said failed: {err}");
            }
        }
    }

    /// Ends the commands of the calls in `run`'s directory that aren't this
    /// process's and still run.
    fn end_left(&self, run: &Path) {
        let Ok(files) = fs::read_dir(run) else {
            return;
        };
        for path in files.flatten().map(|file| file.path()) {
            let call = path
                .file_stem()
                .and_then(|call| call.to_str()?.parse().ok());
            let Some(call) = call.filter(|_| path.extension().is_some_and(|ext| ext == PID)) else {
                continue;
            };
            if self.lock().contains_key(&call) {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap_or_default();
            if let Some(group) = still_runs(&text) {
                warn!(
                    call,
                    "ending a data tool's command that a `serve` left running"
                );
                drop(KillGroup(group));
            }
            let _ = fs::remove_file(&path);
        }
    }

    fn write(&self, run: i64, call: i64, heard: &Heard) -> io::Result<()> {
        let said = |said: &Said| json!({ "text": said.text, "cut": said.cut });
        let text = json!({ "stdout": said(&heard.stdout), "stderr": said(&heard.stderr) });
        self.put(&self.file(run, call), text.to_string().as_bytes())
    }

    fn put(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let new = path.with_extension("new");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap_or(&self.dir))?;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&new)?;
        file.write_all(bytes)?;
        // So that a reader gets all of the one or all of the other.
        fs::rename(&new, path)
    }
}

/// What a file that says which process a call's command is ends in.
const PID: &str = "pid";

/// The process that `text`, from [`Call::started`], is about, if it still runs.
fn still_runs(text: &str) -> Option<u32> {
    let (pid, was) = text.split_once('\n')?;
    // As a group, 0 would be this one, and 1 everything.
    let pid = pid.parse().ok().filter(|pid| *pid > 1)?;
    (identity(pid)? == was).then_some(pid)
}

/// What tells the process `pid` from another that has that number later: when it
/// started, and in which boot.
fn identity(pid: u32) -> Option<String> {
    if let Ok(boot) = fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // After the program's name, in parentheses, which may have any in it.
        let (_, stat) = stat.rsplit_once(')')?;
        return Some(format!("{} {}", boot.trim(), stat.split(' ').nth(20)?));
    }
    let ps = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output();
    let started = String::from_utf8(ps.ok()?.stdout).ok()?;
    Some(started.trim().to_owned()).filter(|started| !started.is_empty())
}

/// A call that's going.
pub struct Call {
    outputs: Arc<Outputs>,
    id: i64,
    run: i64,
    url: String,
    kept: Heard,
    failed: bool,
    /// The file that says which process its command is, once it runs.
    pid: Option<PathBuf>,
}

impl Call {
    /// Its row in the store.
    #[must_use]
    pub fn id(&self) -> i64 {
        self.id
    }

    /// Its turn has come.
    pub fn runs(&self) {
        if let Some(going) = self.outputs.lock().get_mut(&self.id) {
            going.stage = Stage::Running(Instant::now());
        }
        self.outputs.change();
    }

    /// Keeps what there is to hear of its command. What can't be kept is logged,
    /// and the call goes on.
    pub fn hear(&mut self, news: News) {
        match news {
            News::Started(pid) => self.started(pid),
            News::Said(heard) => self.keep(heard),
        }
    }

    /// Notes which process its command is, for the next `serve` to end it if
    /// this one is killed and can't.
    fn started(&mut self, pid: u32) {
        let Some(identity) = identity(pid) else {
            return;
        };
        let path = self.outputs.file(self.run, self.id).with_extension(PID);
        let noted = self
            .outputs
            .put(&path, format!("{pid}\n{identity}").as_bytes());
        if let Err(err) = noted {
            warn!(url = self.url, "noting a data tool's process failed: {err}");
        }
        self.pid = Some(path);
    }

    /// Keeps all that it has said so far.
    pub fn keep(&mut self, heard: Heard) {
        if heard == self.kept {
            return;
        }
        let written = self.outputs.write(self.run, self.id, &heard);
        if let Err(err) = written
            && !std::mem::replace(&mut self.failed, true)
        {
            warn!(
                url = self.url,
                "keeping what a data tool says failed: {err}"
            );
        }
        self.kept = heard;
        self.outputs.change();
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if let Some(pid) = &self.pid {
            let _ = fs::remove_file(pid);
        }
        self.outputs.lock().remove(&self.id);
        self.outputs.change();
    }
}

impl Stage {
    /// How long it has run.
    #[must_use]
    pub fn running(self) -> Option<Duration> {
        match self {
            Self::Waiting => None,
            Self::Running(since) => Some(since.elapsed()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use sanic_core::repo::RepoName;

    use super::*;

    fn key() -> PrKey {
        PrKey {
            repo: RepoName::new("mobius", "rings"),
            number: 7,
        }
    }

    fn heard(text: &str) -> Heard {
        let said = |text: &str| Said {
            text: text.into(),
            cut: false,
        };
        Heard {
            stdout: said("out"),
            stderr: said(text),
        }
    }

    #[test]
    fn a_call_is_going_until_its_dropped_and_what_it_said_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let outputs = Outputs::in_data_dir(tmp.path());
        let mut changes = outputs.changes();
        let mut call = outputs.begin(9, &key(), "log", || Ok(3)).unwrap();
        assert!(changes.has_changed().unwrap());
        assert_eq!(outputs.going()[0].stage, Stage::Waiting);
        assert_eq!(outputs.read(9, 3).unwrap(), None);
        call.runs();
        changes.mark_unchanged();
        call.hear(News::Said(heard("https://sso.example/")));
        assert!(changes.has_changed().unwrap());
        // Another that asks for them has the same.
        let outputs = Outputs::in_data_dir(tmp.path());
        assert!(outputs.going()[0].stage.running().is_some());
        assert_eq!(
            outputs.read(9, 3).unwrap(),
            Some(heard("https://sso.example/"))
        );
        drop(call);
        assert!(outputs.going().is_empty());
        assert_eq!(
            outputs.read(9, 3).unwrap(),
            Some(heard("https://sso.example/"))
        );
        let mode = |path: &str| fs::metadata(tmp.path().join(path)).unwrap().permissions();
        assert_eq!(mode("tool-outputs/9").mode() & 0o777, 0o700);
        assert_eq!(mode("tool-outputs/9/3.json").mode() & 0o777, 0o600);
    }

    /// As one that was killed leaves it: with nothing to remove the note.
    #[test]
    fn what_a_killed_serve_left_running_is_ended_and_nothing_else_is() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        let tmp = tempfile::tempdir().unwrap();
        let outputs = Outputs::in_data_dir(tmp.path());
        let start = || {
            let mut command = std::process::Command::new("sleep");
            command.arg("300").process_group(0).spawn().unwrap()
        };
        let [mut left, mut reused, mut own] = [start(), start(), start()];
        fs::create_dir_all(tmp.path().join("runs/9")).unwrap();
        let mut calls = [(1, &left), (2, &reused), (3, &own)].map(|(id, child)| {
            let mut call = outputs.begin(9, &key(), "log", || Ok(id)).unwrap();
            call.hear(News::Started(child.id()));
            call
        });
        let note = |id: i64| outputs.file(9, id).with_extension(PID);
        for call in &mut calls[..2] {
            call.pid = None;
        }
        let [first, second, third] = calls;
        drop((first, second));
        let other = format!("{}\nanother", reused.id());
        fs::write(note(2), other).unwrap();
        for (id, bad) in [(4, "0\n"), (5, "1\n"), (6, "-1\nx"), (7, "")] {
            fs::write(note(id), bad).unwrap();
        }
        outputs.sweep();
        assert_eq!(left.wait().unwrap().signal(), Some(9));
        assert!(reused.try_wait().unwrap().is_none());
        assert!(own.try_wait().unwrap().is_none());
        assert_eq!(
            [1, 2, 3, 4].map(|id| note(id).exists()),
            [false, false, true, false]
        );
        // Over, so there's nothing to end.
        drop(third);
        assert!(!note(3).exists());
        for child in [&mut reused, &mut own] {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    #[test]
    fn they_go_with_their_runs_files() {
        let tmp = tempfile::tempdir().unwrap();
        let outputs = Outputs::in_data_dir(tmp.path());
        for run in [1, 2, 3] {
            let call = outputs.begin(run, &key(), "log", || Ok(run));
            call.unwrap().hear(News::Said(heard("x")));
            fs::create_dir_all(tmp.path().join("runs").join(run.to_string())).unwrap();
        }
        outputs.clear(1).unwrap();
        outputs.clear(1).unwrap();
        fs::remove_dir(tmp.path().join("runs/2")).unwrap();
        outputs.sweep();
        let left = [1, 2, 3].map(|run| outputs.read(run, run).unwrap().is_some());
        assert_eq!(left, [false, false, true]);
    }

    #[test]
    fn only_a_plain_file_of_a_bounded_length_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        let outputs = Outputs::in_data_dir(tmp.path());
        let call = outputs.begin(1, &key(), "log", || Ok(1));
        call.unwrap().hear(News::Said(heard("x")));
        let dir = tmp.path().join("tool-outputs/1");
        std::os::unix::fs::symlink(dir.join("1.json"), dir.join("2.json")).unwrap();
        std::os::unix::fs::symlink(&dir, tmp.path().join("tool-outputs/2")).unwrap();
        let long = usize::try_from(MAX_READ).unwrap() + 1;
        fs::write(dir.join("3.json"), " ".repeat(long)).unwrap();
        fs::write(dir.join("4.json"), "{}").unwrap();
        for (run, call) in [(1, 2), (2, 1), (1, 3), (1, 4)] {
            assert!(outputs.read(run, call).is_err(), "{run} {call}");
        }
    }
}
