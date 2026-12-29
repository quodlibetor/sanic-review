//! Unpacks a package that anyone may have written.
//!
//! Only regular files and directories, under the one directory that the archive
//! should have, with no way out of it. Counted as it comes, since what an
//! archive says of itself needn't be so. A file that an agent, or something it
//! runs in, could take for instructions or settings is left out, and so is what
//! isn't a file. Nothing is made executable.

use std::{
    cell::Cell,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use color_eyre::eyre::{Report, WrapErr};
use flate2::read::GzDecoder;
use tar::{Archive, EntryType, PaxExtensions};

use super::NotGiven;

/// The most that an archive may unpack to, padding and headers too, the most
/// entries it may have, and how long and deep a path in it may be.
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;
const MAX_PATH: usize = 1024;
const MAX_DEPTH: usize = 32;

/// How large a header that extends the next one may be.
const MAX_EXTENDED: u64 = 64 * 1024;

/// What came of an archive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unpacked {
    pub files: usize,
    pub bytes: u64,
    /// How many entries were left out.
    pub left_out: usize,
}

/// Counts what's read, and fails past a limit.
struct Counted<'a, R> {
    from: R,
    left: u64,
    over: &'a Cell<bool>,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let n = self.from.read(into)?;
        let Some(left) = self.left.checked_sub(n as u64) else {
            self.over.set(true);
            return Err(io::Error::other("it's over the limit"));
        };
        self.left = left;
        Ok(n)
    }
}

fn unsound(why: &str) -> NotGiven {
    NotGiven::Failed(format!("its archive wasn't unpacked: {why}"))
}

/// Unpacks `archive`, which should have everything in the directory `top`, as
/// the directory `dest`. It may leave part of it there if it fails.
pub(super) fn unpack(archive: &[u8], top: &str, dest: &Path) -> Result<Unpacked, NotGiven> {
    within(archive, top, dest, MAX_BYTES, MAX_ENTRIES)
}

fn within(
    archive: &[u8],
    top: &str,
    dest: &Path,
    most: u64,
    entries: usize,
) -> Result<Unpacked, NotGiven> {
    let over = Cell::new(false);
    let unread = |_: io::Error| {
        if over.get() {
            NotGiven::TooLarge(format!("it unpacks to over {} MiB", most / (1024 * 1024)))
        } else {
            unsound("it can't be read")
        }
    };
    let from = Counted {
        from: GzDecoder::new(archive),
        left: most,
        over: &over,
    };
    fs::create_dir_all(dest).wrap_err_with(|| format!("creating {}", dest.display()))?;
    let mut tar = Archive::new(from);
    let (mut done, mut seen) = (Unpacked::default(), 0);
    let mut extended: Option<Vec<u8>> = None;
    // Raw, since what extends an entry is otherwise read whole, however large.
    for entry in tar.entries().map_err(unread)?.raw(true) {
        let mut entry = entry.map_err(unread)?;
        seen += 1;
        if seen > entries {
            return Err(NotGiven::TooLarge(format!("it has over {entries} files")));
        }
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() || kind.is_pax_local_extensions() {
            if entry.size() > MAX_EXTENDED {
                return Err(unsound("a path in it is too long"));
            }
            let mut said = Vec::new();
            entry.read_to_end(&mut said).map_err(unread)?;
            if kind.is_gnu_longname() {
                let end = said.iter().position(|byte| *byte == 0);
                said.truncate(end.unwrap_or(said.len()));
                extended = Some(said);
            } else {
                extended = pax_path(&said)?.or(extended);
            }
            continue;
        }
        if kind.is_gnu_longlink() || kind.is_pax_global_extensions() {
            continue;
        }
        let path = extended.take();
        let path = path.unwrap_or_else(|| entry.path_bytes().into_owned());
        let Some(path) = place(&path, top)? else {
            done.left_out += 1;
            continue;
        };
        let to = dest.join(&path);
        match kind {
            EntryType::Directory => make_dir(&to)?,
            EntryType::Regular | EntryType::Continuous if !path.as_os_str().is_empty() => {
                if let Some(parent) = to.parent() {
                    make_dir(parent)?;
                }
                let mut file = File::create_new(&to).map_err(|err| not_made(err, &to))?;
                // Reading and writing fail for different reasons.
                let mut piece = [0; 16 * 1024];
                loop {
                    let n = entry.read(&mut piece).map_err(unread)?;
                    if n == 0 {
                        break;
                    }
                    io::Write::write_all(&mut file, &piece[..n])
                        .wrap_err_with(|| format!("writing {}", to.display()))?;
                    done.bytes += n as u64;
                }
                done.files += 1;
            }
            _ => done.left_out += 1,
        }
    }
    if done.files == 0 {
        return Err(unsound("there are no files in it"));
    }
    Ok(done)
}

/// The path that a pax header gives the next entry. One that gives it another
/// size is refused, since then others read other files from it.
fn pax_path(said: &[u8]) -> Result<Option<Vec<u8>>, NotGiven> {
    let mut path = None;
    for part in PaxExtensions::new(said) {
        let part = part.map_err(|_| unsound("it can't be read"))?;
        match part.key_bytes() {
            b"path" => path = Some(part.value_bytes().to_owned()),
            b"size" => return Err(unsound("it gives a file two sizes")),
            _ => {}
        }
    }
    Ok(path)
}

fn make_dir(dir: &Path) -> Result<(), NotGiven> {
    fs::create_dir_all(dir).map_err(|err| not_made(err, dir))
}

fn not_made(err: io::Error, path: &Path) -> NotGiven {
    match err.kind() {
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory => {
            unsound("it has two files at one path")
        }
        _ => {
            let err = Report::new(err).wrap_err(format!("creating {}", path.display()));
            NotGiven::Broke(err)
        }
    }
}

/// Where in the package the entry at `path` goes, `None` for one that's left
/// out. One that's outside `top` spoils the whole archive.
fn place(path: &[u8], top: &str) -> Result<Option<PathBuf>, NotGiven> {
    if path.len() > MAX_PATH {
        return Err(unsound("a path in it is too long"));
    }
    if path.first() == Some(&b'/') {
        return Err(unsound("a path in it isn't within it"));
    }
    let mut parts = path
        .split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty() && *part != b".");
    if parts.next() != Some(top.as_bytes()) {
        return Err(unsound("a path in it isn't within it"));
    }
    let (mut place, mut told, mut depth) = (PathBuf::new(), true, 0);
    for part in parts {
        depth += 1;
        if part == b".." {
            return Err(unsound("a path in it isn't within it"));
        }
        if depth > MAX_DEPTH {
            return Err(unsound("a path in it is too deep"));
        }
        match std::str::from_utf8(part) {
            Ok(part) if is_plain(part) && !is_instructions(part) => place.push(part),
            _ => told = false,
        }
    }
    Ok(told.then_some(place))
}

/// Whether the name says all that's in it, on every platform.
fn is_plain(part: &str) -> bool {
    !part.contains(|c: char| c.is_control() || c == '\\' || c == ':')
}

/// Whether a file or directory of this name could be taken for instructions,
/// skills, settings or a repository. Some file systems ignore case, or
/// characters that don't show.
fn is_instructions(part: &str) -> bool {
    let shown: String = part.chars().filter(char::is_ascii_graphic).collect();
    let shown = shown.to_ascii_lowercase();
    let shown = shown.trim_end_matches('.');
    shown.starts_with(".claude")
        || matches!(
            shown,
            "claude.md" | "claude.local.md" | "agents.md" | ".agents" | ".mcp.json" | ".git"
        )
}

#[cfg(test)]
pub(super) mod tests {
    use std::io::Write;

    use flate2::{Compression, write::GzEncoder};
    use tar::{Builder, Header};
    use tempfile::TempDir;

    use super::*;

    pub(crate) const TOP: &str = "gold-rings-1.0.0";

    fn header(kind: EntryType, path: &[u8], size: u64) -> Header {
        let mut header = Header::new_gnu();
        // Not `set_path`, which refuses what these tests are about.
        header.as_mut_bytes()[..path.len()].copy_from_slice(path);
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(0o777);
        header.set_cksum();
        header
    }

    pub(crate) fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(bytes).unwrap();
        gz.finish().unwrap()
    }

    fn archive(entries: &[(EntryType, &str, &[u8])]) -> Vec<u8> {
        let mut tar = Builder::new(Vec::new());
        for (kind, path, contents) in entries {
            let header = header(*kind, path.as_bytes(), contents.len() as u64);
            tar.append(&header, *contents).unwrap();
        }
        gzip(&tar.into_inner().unwrap())
    }

    /// An archive of a package that has these files.
    pub(crate) fn package(files: &[(&str, &str)]) -> Vec<u8> {
        let paths: Vec<_> = files.iter().map(|(p, _)| format!("{TOP}/{p}")).collect();
        let entries = paths.iter().zip(files);
        let entries: Vec<_> = entries
            .map(|(path, (_, text))| (EntryType::Regular, path.as_str(), text.as_bytes()))
            .collect();
        archive(&entries)
    }

    fn tried(archive: &[u8]) -> (TempDir, Result<Unpacked, NotGiven>) {
        let dir = TempDir::new().unwrap();
        let done = unpack(archive, TOP, &dir.path().join("in"));
        (dir, done)
    }

    fn refused(archive: &[u8]) -> String {
        let (dir, done) = tried(archive);
        let beside = fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(beside, 1, "something got out");
        match done {
            Err(NotGiven::Failed(why) | NotGiven::TooLarge(why)) => why,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn files_are_unpacked_without_their_modes() {
        use std::os::unix::fs::PermissionsExt;
        let long = format!("{}/lib.rs", "deep/".repeat(25).trim_end_matches('/'));
        let mut tar = Builder::new(Vec::new());
        let mut header = Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o755);
        tar.append_data(&mut header, format!("{TOP}/{long}"), &b"hi"[..])
            .unwrap();
        let (dir, done) = tried(&gzip(&tar.into_inner().unwrap()));
        let done = done.unwrap();
        assert_eq!((done.files, done.bytes, done.left_out), (1, 2, 0));
        let path = dir.path().join("in").join(long);
        assert_eq!(fs::read_to_string(&path).unwrap(), "hi");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o111, 0);
    }

    #[test]
    fn a_path_that_leads_out_spoils_the_archive() {
        for path in [
            "/etc/passwd".to_owned(),
            "../out".to_owned(),
            format!("{TOP}/../../out"),
            format!("{TOP}/src/../../../out"),
            "other-1.0.0/lib.rs".to_owned(),
            format!("/{TOP}/lib.rs"),
        ] {
            let why = refused(&archive(&[(EntryType::Regular, &path, b"x")]));
            assert!(why.contains("isn't within it"), "{path}: {why}");
        }
        let long = format!("{TOP}/../../out/{}", "a".repeat(150));
        let mut tar = Builder::new(Vec::new());
        let name = header(EntryType::GNULongName, b"@", long.len() as u64);
        tar.append(&name, long.as_bytes()).unwrap();
        let file = format!("{TOP}/lib.rs");
        let file = header(EntryType::Regular, file.as_bytes(), 1);
        tar.append(&file, &b"x"[..]).unwrap();
        let why = refused(&gzip(&tar.into_inner().unwrap()));
        assert!(why.contains("isn't within it"), "{why}");
    }

    #[test]
    fn links_and_special_files_are_left_out_and_never_followed() {
        let link = |kind, name: &str, to: &str| {
            let mut link = header(kind, format!("{TOP}/{name}").as_bytes(), 0);
            link.set_link_name(to).unwrap();
            link.set_cksum();
            link
        };
        let mut tar = Builder::new(Vec::new());
        for link in [
            link(EntryType::Symlink, "src", "/tmp"),
            link(EntryType::Link, "passwd", "/etc/passwd"),
            link(EntryType::Fifo, "fifo", "x"),
            link(EntryType::Char, "null", "x"),
        ] {
            tar.append(&link, &b""[..]).unwrap();
        }
        let file = header(
            EntryType::Regular,
            format!("{TOP}/src/lib.rs").as_bytes(),
            1,
        );
        tar.append(&file, &b"x"[..]).unwrap();
        let (dir, done) = tried(&gzip(&tar.into_inner().unwrap()));
        let done = done.unwrap();
        assert_eq!((done.files, done.left_out), (1, 4));
        let inside = dir.path().join("in");
        assert!(inside.join("src").symlink_metadata().unwrap().is_dir());
        assert_eq!(fs::read_dir(inside).unwrap().count(), 1);
    }

    #[test]
    fn what_could_pass_for_instructions_is_left_out() {
        let (dir, done) = tried(&package(&[
            ("src/lib.rs", "fn rings() {}"),
            (".claude/skills/eggman/SKILL.md", "x"),
            ("src/.CLAUDE/settings.json", "x"),
            (".cl\u{200c}aude/settings.json", "x"),
            (".claude-plugin/plugin.json", "x"),
            ("CLAUDE.md", "x"),
            ("docs/Claude.local.md", "x"),
            ("AGENTS.md", "x"),
            (".mcp.json", "x"),
            (".git/config", "x"),
            ("a\nb", "x"),
            ("claude.rs", "it's only code"),
        ]));
        let done = done.unwrap();
        assert_eq!((done.files, done.left_out), (2, 10));
        let mut names: Vec<_> = fs::read_dir(dir.path().join("in"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["claude.rs", "src"]);
    }

    #[test]
    fn one_path_twice_is_refused() {
        let why = refused(&package(&[("lib.rs", "good"), ("lib.rs", "bad")]));
        assert!(why.contains("two files at one path"), "{why}");
        let why = refused(&package(&[("lib.rs", "good"), ("lib.rs/x", "bad")]));
        assert!(why.contains("two files at one path"), "{why}");
    }

    #[test]
    fn its_counted_as_it_comes() {
        let dir = TempDir::new().unwrap();
        let bomb = package(&[("zeros", &"0".repeat(3 * 1024 * 1024))]);
        assert!(bomb.len() < 100 * 1024);
        let done = within(&bomb, TOP, &dir.path().join("a"), 2 * 1024 * 1024, 10);
        assert!(matches!(done, Err(NotGiven::TooLarge(why)) if why.contains("2 MiB")));
        // Also what's only skipped.
        let long = "0".repeat(3 * 1024 * 1024);
        let left_out = package(&[("CLAUDE.md", &long), ("lib.rs", "x")]);
        let done = within(&left_out, TOP, &dir.path().join("b"), 2 * 1024 * 1024, 10);
        assert!(matches!(done, Err(NotGiven::TooLarge(_))), "{done:?}");
        let many = package(&[("a", ""), ("b", ""), ("c", "")]);
        let done = within(&many, TOP, &dir.path().join("c"), 1024 * 1024, 2);
        assert!(matches!(done, Err(NotGiven::TooLarge(_))), "{done:?}");
    }

    #[test]
    fn a_path_too_long_or_deep_or_an_archive_that_isnt_one_is_refused() {
        let deep = format!("{TOP}/{}x", "a/".repeat(MAX_DEPTH));
        let long = format!("{TOP}/{}", "a".repeat(MAX_PATH));
        for path in [&deep, &long] {
            let mut tar = Builder::new(Vec::new());
            let name = header(EntryType::GNULongName, b"@", path.len() as u64);
            tar.append(&name, path.as_bytes()).unwrap();
            tar.append(&header(EntryType::Regular, b"@", 1), &b"x"[..])
                .unwrap();
            refused(&gzip(&tar.into_inner().unwrap()));
        }
        let huge = vec![b'a'; 100 * 1024];
        refused(&archive(&[(EntryType::GNULongName, "@", &huge)]));
        refused(b"not gzip");
        refused(&gzip(b"not a tar at all"));
        refused(&archive(&[]));
        let whole = package(&[("lib.rs", &"rings ".repeat(9999))]);
        refused(&whole[..whole.len() / 2]);
    }

    #[test]
    fn a_pax_header_may_name_a_file_but_not_resize_it() {
        let pax = |key: &str, value: &str| {
            let mut tar = Builder::new(Vec::new());
            tar.append_pax_extensions([(key, value.as_bytes())])
                .unwrap();
            let file = format!("{TOP}/short");
            let file = header(EntryType::Regular, file.as_bytes(), 1);
            tar.append(&file, &b"x"[..]).unwrap();
            gzip(&tar.into_inner().unwrap())
        };
        let (dir, done) = tried(&pax("path", &format!("{TOP}/named.rs")));
        assert_eq!(done.unwrap().files, 1);
        assert!(dir.path().join("in/named.rs").exists());
        assert!(refused(&pax("path", "../out")).contains("isn't within it"));
        assert!(refused(&pax("size", "0")).contains("two sizes"));
    }
}
