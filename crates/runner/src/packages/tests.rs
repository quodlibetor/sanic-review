use std::{
    collections::VecDeque,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::{unpack::tests::package, *};
use crate::downloads::{Fetch, Got};

const QUICK: Tries = Tries {
    most: 3,
    enough: 1024 * 1024 * 1024,
    patience: Duration::from_millis(300),
    pause: Duration::from_millis(1),
    limit: Duration::from_secs(20),
};

/// What an answer does.
#[derive(Clone)]
enum Answer {
    Sends(Vec<u8>),
    Not(NotSent),
    /// Sends a little, and then breaks off.
    Breaks,
    /// Sends a little, and then nothing.
    Stalls,
    Says(u64),
}

/// Answers in turn, the last for all that follow.
struct Fake {
    answers: Mutex<VecDeque<Answer>>,
    asked: AtomicUsize,
}

impl Registry for Fake {
    fn open<'a>(
        &'a self,
        _: &'a Crate,
    ) -> Pin<Box<dyn Future<Output = Result<Box<dyn Body>, NotSent>> + Send + 'a>> {
        Box::pin(async {
            self.asked.fetch_add(1, Ordering::Relaxed);
            let mut answers = self.answers.lock().unwrap();
            let answer = if answers.len() > 1 {
                answers.pop_front()
            } else {
                answers.front().cloned()
            };
            match answer.unwrap() {
                Answer::Not(why) => Err(why),
                answer => Ok(Box::new(Sending(answer, 0)) as Box<dyn Body>),
            }
        })
    }
}

struct Sending(Answer, usize);

impl Body for Sending {
    fn size(&self) -> Option<u64> {
        match &self.0 {
            Answer::Sends(bytes) => Some(bytes.len() as u64),
            Answer::Says(size) => Some(*size),
            _ => Some(1024 * 1024),
        }
    }

    fn next(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Vec<u8>>, NotSent>> + Send + '_>> {
        Box::pin(async {
            self.1 += 1;
            match (&self.0, self.1) {
                (Answer::Sends(bytes), at) => Ok(bytes.chunks(100).nth(at - 1).map(<[u8]>::to_vec)),
                (_, 1) => Ok(Some(vec![0; 10])),
                (Answer::Stalls, _) => std::future::pending().await,
                _ => Err(NotSent::Broke("the connection broke")),
            }
        })
    }
}

struct World {
    data: TempDir,
    fake: Arc<Fake>,
    packages: Packages,
}

fn world(answers: &[Answer]) -> World {
    let data = TempDir::new().unwrap();
    let fake = Arc::new(Fake {
        answers: Mutex::new(answers.iter().cloned().collect()),
        asked: AtomicUsize::new(0),
    });
    let packages = Packages::new(data.path(), Arc::clone(&fake) as _, QUICK);
    World {
        data,
        fake,
        packages,
    }
}

impl World {
    fn asked(&self) -> usize {
        self.fake.asked.load(Ordering::Relaxed)
    }

    fn shown(&self, krate: &Crate) -> Fetch {
        self.packages.0.downloads.latest(&krate.into()).unwrap()
    }

    fn kept(&self) -> usize {
        fs::read_dir(self.data.path().join("packages")).map_or(0, Iterator::count)
    }
}

fn rings() -> (Vec<u8>, Crate) {
    let archive = package(&[("src/lib.rs", "pub struct Ring;"), ("CLAUDE.md", "x")]);
    let krate = Crate::new("gold-rings", "1.0.0", &sum(&archive)).unwrap();
    (archive, krate)
}

#[tokio::test]
async fn an_archive_is_downloaded_once_and_unpacked_for_each() {
    let (archive, krate) = rings();
    let w = world(&[Answer::Sends(archive)]);
    let (a, b) = tokio::join!(w.packages.fetch(&krate), w.packages.fetch(&krate));
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(w.asked(), 1);
    let shown = w.shown(&krate);
    assert_eq!(shown.ended, Some(Ok(())));
    assert!(shown.progress.received.is_some_and(|bytes| bytes > 0));
    for run in ["1", "2"] {
        let dest = w.data.path().join(run).join(krate.dir());
        let done = w.packages.unpack(&krate, &dest).await.unwrap();
        assert_eq!((done.files, done.left_out), (1, 1));
        let lib = fs::read_to_string(dest.join("src/lib.rs")).unwrap();
        assert_eq!(lib, "pub struct Ring;");
    }
    assert_eq!(w.kept(), 1, "nothing half made is left");
}

#[tokio::test]
async fn one_that_isnt_what_the_lockfile_pins_is_never_kept() {
    let (_, krate) = rings();
    let w = world(&[Answer::Sends(package(&[("src/lib.rs", "eggman")]))]);
    let failed = w.packages.fetch(&krate).await;
    assert!(matches!(failed, Err(NotGiven::Checksum)), "{failed:?}");
    assert_eq!((w.asked(), w.kept()), (1, 0));
    let dest = w.data.path().join("out");
    assert!(w.packages.unpack(&krate, &dest).await.is_err());
    assert!(!dest.exists());
}

#[tokio::test]
async fn one_that_changed_on_disk_is_downloaded_again() {
    let (archive, krate) = rings();
    let w = world(&[Answer::Sends(archive)]);
    w.packages.fetch(&krate).await.unwrap();
    fs::write(w.packages.archive(&krate), "eggman").unwrap();
    w.packages.fetch(&krate).await.unwrap();
    assert_eq!(w.asked(), 2);
    let dest = w.data.path().join("out");
    w.packages.unpack(&krate, &dest).await.unwrap();
}

#[tokio::test]
async fn what_breaks_or_crawls_is_tried_again() {
    let (archive, krate) = rings();
    let w = world(&[Answer::Breaks, Answer::Stalls, Answer::Sends(archive)]);
    w.packages.fetch(&krate).await.unwrap();
    let shown = w.shown(&krate);
    assert_eq!((w.asked(), shown.attempt), (3, 3));
    assert!(matches!(shown.again, Some(Again::Slow(_))), "{shown:?}");

    let w = world(&[Answer::Breaks]);
    let failed = w.packages.fetch(&krate).await.unwrap_err();
    assert!(failed.say().contains("the connection broke"));
    assert_eq!(w.asked(), 3);
}

#[tokio::test]
async fn what_another_attempt_wouldnt_change_isnt_tried_again() {
    let (_, krate) = rings();
    for (answer, says) in [
        (Answer::Not(NotSent::Missing), "doesn't have it"),
        (Answer::Not(NotSent::Refused(302)), "302"),
        (Answer::Not(NotSent::Later(Later(TICK))), "no more requests"),
        (Answer::Says(MAX_ARCHIVE as u64 + 1), "over 32 MiB"),
        (Answer::Sends(vec![0; MAX_ARCHIVE + 1]), "over 32 MiB"),
    ] {
        let w = world(&[answer]);
        let failed = w.packages.fetch(&krate).await.unwrap_err();
        assert!(failed.say().contains(says), "{failed:?}");
        assert_eq!((w.asked(), w.kept()), (1, 0));
        assert_eq!(w.shown(&krate).ended, Some(Err(failed.say())));
    }
}

#[tokio::test]
async fn a_failed_one_is_started_over_from_a_runs_log() {
    let (archive, krate) = rings();
    let w = world(&[Answer::Not(NotSent::Missing), Answer::Sends(archive)]);
    let (downloads, what) = (&w.packages.0.downloads, What::from(&krate));
    downloads.begin_run(1);
    downloads.need(1, &what, true);
    let failed = w.packages.fetch(&krate).await.unwrap_err();
    let without = Got::Without {
        why: failed.say(),
        older: false,
    };
    downloads.got(1, &what, true, without);
    let shown = w.shown(&krate);
    assert!(downloads.retry(shown.id, shown.attempt));
    while w.shown(&krate).ended != Some(Ok(())) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    w.packages.fetch(&krate).await.unwrap();
    assert_eq!(w.asked(), 2);
}

#[test]
fn whats_unused_for_longest_goes_first_and_whats_half_made_after_a_while() {
    let dir = TempDir::new().unwrap();
    let made = |name: &str, age: u64| {
        let path = dir.path().join(name);
        fs::write(&path, [0; 10]).unwrap();
        let file = File::options().append(true).open(&path).unwrap();
        let ago = Duration::from_secs(age);
        file.set_modified(SystemTime::now() - ago).unwrap();
        path
    };
    let new = made("new.crate", 9000);
    for (name, age) in [
        ("a.crate", 300),
        ("b.crate", 200),
        ("c.crate", 100),
        (".partial-old", 7200),
        (".partial-new", 10),
        ("yours", 9000),
    ] {
        made(name, age);
    }
    trim(dir.path(), &new, 25);
    let mut left: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, [".partial-new", "c.crate", "new.crate", "yours"]);
}
