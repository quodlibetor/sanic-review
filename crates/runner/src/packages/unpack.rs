//! Unpacks a package that anyone may have written.
//!
//! Only regular files and directories, under the one directory that the archive
//! should have, with no way out of it. Counted as it comes, since what an
//! archive says of itself needn't be so. A file that an agent, or something it
//! runs in, could take for instructions or settings is left out, and so is a
//! link. Nothing is made executable.
//!
//! Who reads the result takes it for what cargo builds. So an archive that says
//! anything twice, or that programs read in different ways, is refused whole: a
//! crate that `cargo package` made has nothing of the kind.

use std::{
    cell::Cell,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use color_eyre::eyre::{Report, WrapErr};
use flate2::bufread::GzDecoder;
use tar::{Archive, EntryType, Header, PaxExtensions};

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
    let (mut said, mut places) = (Said::default(), Vec::new());
    // Raw, since what extends an entry is otherwise read whole, however large.
    for entry in tar.entries().map_err(unread)?.raw(true) {
        let mut entry = entry.map_err(unread)?;
        seen += 1;
        if seen > entries {
            return Err(NotGiven::TooLarge(format!("it has over {entries} files")));
        }
        let kind = entry.header().entry_type();
        if is_extension(kind) {
            if entry.size() > MAX_EXTENDED {
                return Err(unsound("a path in it is too long"));
            }
            let mut text = Vec::new();
            entry.read_to_end(&mut text).map_err(unread)?;
            said.add(entry.header(), text)?;
            continue;
        }
        let path = std::mem::take(&mut said).path();
        let path = path.unwrap_or_else(|| entry.path_bytes().into_owned());
        let place = place(&path, top)?;
        let is_dir = match kind {
            EntryType::Directory => true,
            // To some it's a directory all the same.
            _ if path.ends_with(b"/") => {
                return Err(unsound("a file in it is named as a directory"));
            }
            EntryType::Regular | EntryType::Continuous | EntryType::Symlink => false,
            // Some make a file of what they don't know, and others nothing.
            _ => {
                return Err(unsound(
                    "it has something other than files and symlinks in it",
                ));
            }
        };
        places.push((place.whole, is_dir));
        let Some(path) = place.told.filter(|_| kind != EntryType::Symlink) else {
            done.left_out += 1;
            continue;
        };
        let to = dest.join(&path);
        if is_dir {
            make_dir(&to)?;
            continue;
        }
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
    if said != Said::default() {
        return Err(unsound("it ends before a file that it describes"));
    }
    ends(tar.into_inner(), unread)?;
    apart(places)?;
    if done.files == 0 {
        return Err(unsound("there are no files in it"));
    }
    Ok(done)
}

/// Fails if there's anything after an archive's end, where some read on and
/// others don't.
fn ends(
    mut from: Counted<'_, GzDecoder<&[u8]>>,
    unread: impl Fn(io::Error) -> NotGiven,
) -> Result<(), NotGiven> {
    let mut piece = [0; 16 * 1024];
    let mut more = false;
    loop {
        let n = from.read(&mut piece).map_err(&unread)?;
        if n == 0 {
            break;
        }
        more |= piece[..n].iter().any(|byte| *byte != 0);
    }
    if more || !from.from.into_inner().is_empty() {
        return Err(unsound("there's something after its end"));
    }
    Ok(())
}

/// Fails if two of these places, and whether each is a directory, are one, or
/// if one is in another that's a file or a link. What was left out counts, since
/// a file under a link is somewhere else to who follows it.
fn apart(mut places: Vec<(Vec<u8>, bool)>) -> Result<(), NotGiven> {
    // By what's in what, as a NUL comes before anything else in a name.
    places.sort();
    let clash = places.windows(2).any(|pair| {
        let [(outer, outer_dir), (inner, inner_dir)] = pair else {
            return false;
        };
        let rest = inner.strip_prefix(outer.as_slice());
        match rest {
            Some([]) => !(*outer_dir && *inner_dir),
            Some([0, ..]) => !outer_dir,
            _ => false,
        }
    });
    if clash {
        return Err(unsound("it has two files at one path"));
    }
    Ok(())
}

/// Whether an entry of this `kind` is about others.
fn is_extension(kind: EntryType) -> bool {
    kind.is_gnu_longname()
        || kind.is_gnu_longlink()
        || kind.is_pax_local_extensions()
        || kind.is_pax_global_extensions()
}

/// What's been said of the next entry.
#[derive(Default, PartialEq, Eq)]
struct Said {
    name: Option<Vec<u8>>,
    link: bool,
    pax: bool,
    /// The path that the pax header has, if any.
    pax_name: Option<Vec<u8>>,
}

impl Said {
    /// Takes in an entry with this `header`, which says `text`.
    fn add(&mut self, header: &Header, text: Vec<u8>) -> Result<(), NotGiven> {
        let kind = header.entry_type();
        // Of all that follow, which cargo doesn't go by.
        if kind.is_pax_global_extensions()
            || header.as_gnu().is_none() && header.as_ustar().is_none()
        {
            return Err(unsound("it says something of its files that not all read"));
        }
        let again = if kind.is_pax_local_extensions() {
            self.pax_name = pax_path(&text)?;
            std::mem::replace(&mut self.pax, true)
        } else {
            let mut text = text;
            if text.last() == Some(&0) {
                text.pop();
            }
            if text.contains(&0) {
                return Err(unsound("a path in it can't be one"));
            }
            if kind.is_gnu_longname() {
                self.name.replace(text).is_some()
            } else {
                std::mem::replace(&mut self.link, true)
            }
        };
        let named_twice = self.name.is_some() && self.pax_name.is_some();
        if again || named_twice {
            return Err(unsound("it describes a file twice"));
        }
        Ok(())
    }

    fn path(self) -> Option<Vec<u8>> {
        self.name.or(self.pax_name)
    }
}

/// The path that a pax header gives the next entry. One that says where the
/// entry's contents are, or how many, is refused, since then others read other
/// files from it.
fn pax_path(said: &[u8]) -> Result<Option<Vec<u8>>, NotGiven> {
    let (mut path, mut read) = (None, 0);
    for part in PaxExtensions::new(said) {
        let part = part.map_err(|_| unsound("it can't be read"))?;
        let (key, value) = (part.key_bytes(), part.value_bytes());
        read += record(key.len() + value.len());
        match key {
            b"path" if path.is_some() => return Err(unsound("it describes a file twice")),
            b"path" if value.contains(&0) => return Err(unsound("a path in it can't be one")),
            b"path" => path = Some(value.to_owned()),
            b"size" => return Err(unsound("it gives a file two sizes")),
            _ if key.starts_with(b"GNU.sparse.") => {
                return Err(unsound("it has a file with parts left out"));
            }
            _ => {}
        }
    }
    // An empty line ends it for some.
    if read != said.len() {
        return Err(unsound("it can't be read"));
    }
    Ok(path)
}

/// How long a pax record is whose key and value take `both`: a space, a `=`, a
/// line's end and the length itself come to that.
fn record(both: usize) -> usize {
    let digits = |n: usize| n.to_string().len();
    let rest = both + 3;
    let len = rest + digits(rest);
    rest + digits(len)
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

/// Where in the package an entry goes.
struct Place {
    /// Its parts, each after a NUL.
    whole: Vec<u8>,
    /// `None` for one that's left out.
    told: Option<PathBuf>,
}

/// Where the entry at `path` goes. One that's outside `top` spoils the whole
/// archive.
fn place(path: &[u8], top: &str) -> Result<Place, NotGiven> {
    if path.len() > MAX_PATH {
        return Err(unsound("a path in it is too long"));
    }
    let mut parts = path.split(|byte| *byte == b'/');
    // As it is, for cargo refuses it with a `/` or a `.` before that.
    if parts.next() != Some(top.as_bytes()) {
        return Err(unsound("a path in it isn't within it"));
    }
    let parts = parts.filter(|part| !part.is_empty() && *part != b".");
    let (mut whole, mut place, mut told) = (Vec::new(), PathBuf::new(), true);
    for (depth, part) in parts.enumerate() {
        if part == b".." {
            return Err(unsound("a path in it isn't within it"));
        }
        if depth >= MAX_DEPTH {
            return Err(unsound("a path in it is too deep"));
        }
        whole.push(0);
        whole.extend_from_slice(part);
        match std::str::from_utf8(part) {
            Ok(part) if is_plain(part) && !is_instructions(part) => place.push(part),
            _ => told = false,
        }
    }
    Ok(Place {
        whole,
        told: told.then_some(place),
    })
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
    use std::{collections::BTreeMap, io::Write};

    use flate2::{Compression, write::GzEncoder};
    use tar::Builder;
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
    fn links_are_left_out_and_never_followed() {
        let link = |kind, name: &str, to: &str| {
            let mut link = header(kind, format!("{TOP}/{name}").as_bytes(), 0);
            link.set_link_name(to).unwrap();
            link.set_cksum();
            link
        };
        let mut tar = Builder::new(Vec::new());
        for link in [
            link(EntryType::Symlink, "tmp", "/tmp"),
            link(EntryType::Symlink, "passwd", "/etc/passwd"),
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
        assert_eq!((done.files, done.left_out), (1, 2));
        let inside = dir.path().join("in");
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

    /// `size` bytes that an entry of `kind` has, with its header and padding.
    fn raw(header: &Header, contents: &[u8]) -> Vec<u8> {
        let mut bytes = header.as_bytes().to_vec();
        bytes.extend_from_slice(contents);
        bytes.resize(bytes.len().next_multiple_of(512), 0);
        bytes
    }

    fn entry(kind: u8, path: &str, contents: &[u8]) -> Vec<u8> {
        let kind = EntryType::new(kind);
        raw(
            &header(kind, path.as_bytes(), contents.len() as u64),
            contents,
        )
    }

    fn pax(kind: u8, records: &[(&str, &str)]) -> Vec<u8> {
        let mut said = String::new();
        for (key, value) in records {
            let rest = format!(" {key}={value}\n");
            let digits = |n: usize| n.to_string().len();
            let mut len = rest.len() + digits(rest.len());
            len = rest.len() + digits(len);
            said.push_str(&len.to_string());
            said.push_str(&rest);
        }
        entry(kind, "pax", said.as_bytes())
    }

    /// What cargo makes of an archive, with the tar crate: each file's contents
    /// by its path, and links with none. `None` if it refuses it.
    fn as_cargo_does(archive: &[u8]) -> Option<BTreeMap<PathBuf, Option<Vec<u8>>>> {
        fn walk(dir: &Path, top: &Path, into: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let kind = path.symlink_metadata().unwrap().file_type();
                if kind.is_dir() {
                    walk(&path, top, into);
                } else {
                    let contents = kind.is_file().then(|| fs::read(&path).unwrap());
                    into.insert(path.strip_prefix(top).unwrap().to_owned(), contents);
                }
            }
        }
        let dir = TempDir::new().unwrap();
        let mut tar = Archive::new(flate2::read::GzDecoder::new(archive));
        for entry in tar.entries().ok()? {
            let mut entry = entry.ok()?;
            if !entry.path().ok()?.starts_with(TOP) {
                return None;
            }
            entry.unpack_in(dir.path()).ok()?;
        }
        let mut found = BTreeMap::new();
        let top = dir.path().join(TOP);
        if top.is_dir() {
            walk(&top, &top, &mut found);
        }
        Some(found)
    }

    /// Fails unless `archive` is refused, or what's unpacked of it is what cargo
    /// has, but for as many files as it says were left out.
    fn agrees(archive: &[u8], what: &str) -> bool {
        let (dir, done) = tried(archive);
        let Ok(done) = done else {
            return false;
        };
        let theirs = as_cargo_does(archive);
        let theirs = theirs.unwrap_or_else(|| panic!("{what}: cargo refuses it"));
        let mut same = 0;
        for (path, contents) in &theirs {
            let ours = dir.path().join("in").join(path);
            if ours.symlink_metadata().is_ok() {
                assert_eq!(Some(fs::read(ours).unwrap()), *contents, "{what}: {path:?}");
                same += 1;
            }
        }
        assert_eq!(same, done.files, "{what}: cargo hasn't all of it");
        let left_out = theirs.len() - same;
        assert_eq!(left_out, done.left_out, "{what}: some went missing");
        true
    }

    /// Anything that others could read otherwise is refused, whatever it's
    /// beside.
    #[test]
    fn an_archive_that_is_taken_is_what_cargo_takes_it_for() {
        let at = |path: &str| format!("{TOP}/{path}");
        let (lib, other) = (at("lib.rs"), at("other.rs"));
        let link = |kind, path: &str, to: &str| {
            let mut link = header(EntryType::new(kind), at(path).as_bytes(), 0);
            link.set_link_name(to).unwrap();
            link.set_cksum();
            raw(&link, b"")
        };
        let long = |path: &str| entry(b'L', "@", format!("{path}\0").as_bytes());
        let mut ustar = Header::new_ustar();
        ustar.set_path(at("split.rs")).unwrap();
        ustar.set_size(1);
        ustar.as_ustar_mut().unwrap().prefix[..TOP.len()].copy_from_slice(TOP.as_bytes());
        ustar.set_cksum();
        let mut old = header(EntryType::GNULongName, b"@", other.len() as u64);
        old.as_mut_bytes()[257..265].fill(0);
        old.set_cksum();
        let mut sparse = header(EntryType::GNUSparse, lib.as_bytes(), 512);
        {
            let gnu = sparse.as_gnu_mut().unwrap();
            gnu.set_real_size(1024);
            gnu.sparse[0].set_offset(512);
            gnu.sparse[0].set_length(512);
        }
        sparse.set_cksum();
        let pieces: Vec<(&str, Vec<u8>)> = vec![
            ("file", entry(b'0', &lib, b"good")),
            ("other file", entry(b'0', &other, b"other")),
            ("same file", entry(b'0', &lib, b"bad")),
            ("old file", entry(0, &at("old.rs"), b"old")),
            ("contiguous", entry(b'7', &at("seven.rs"), b"7")),
            ("directory", entry(b'5', &at("src/"), b"")),
            ("file in it", entry(b'0', &at("src/a.rs"), b"a")),
            ("file with a slash", entry(b'0', &at("src/"), b"x")),
            ("dots", entry(b'0', &at("./src//b.rs"), b"b")),
            ("dot first", entry(b'0', &format!("./{lib}"), b"dot")),
            ("prefix", raw(&ustar, b"x")),
            ("long name", long(&at("long.rs"))),
            ("other long name", long(&at("longer.rs"))),
            ("long name with nul", long(&at("long.rs\0er"))),
            ("old long name", raw(&old, other.as_bytes())),
            ("long link", entry(b'K', "@", b"src\0")),
            ("pax path", pax(b'x', &[("path", &at("pax.rs"))])),
            ("pax paths", pax(b'x', &[("path", &lib), ("path", &other)])),
            ("pax size", pax(b'x', &[("size", "0")])),
            ("pax other", pax(b'x', &[("mtime", "1")])),
            (
                "pax cut short",
                [pax(b'x', &[("mtime", "1")]), entry(b'0', &other, b"")].concat(),
            ),
            (
                "pax after a gap",
                entry(b'x', "pax", b"11 mtime=1\n\n27 path=gold-rings-1.0.0/x\n"),
            ),
            (
                "pax sparse",
                pax(
                    b'x',
                    &[("GNU.sparse.name", &other), ("GNU.sparse.major", "1")],
                ),
            ),
            ("pax for all", pax(b'g', &[("path", &other)])),
            ("pax for all, inside", {
                let said = "28 path=gold-rings-1.0.0/lib\n";
                entry(b'g', &at("g"), said.as_bytes())
            }),
            ("sparse", raw(&sparse, &[b's'; 512])),
            ("symlink", link(b'2', "link", "src")),
            ("symlink in its place", link(b'2', "lib.rs", "other.rs")),
            ("symlinked directory", link(b'2', "src", ".")),
            ("under a symlink", entry(b'0', &at("link/a.rs"), b"led")),
            ("symlink left out", link(b'2', ".claude", "src")),
            ("under that", entry(b'0', &at(".claude/a.rs"), b"led")),
            ("hard link", link(b'1', "hard.rs", &lib)),
            ("fifo", entry(b'6', &at("fifo"), b"")),
            ("device", entry(b'3', &at("device"), b"")),
            ("unknown kind", entry(b'Z', &at("z.rs"), b"z")),
            ("left out", entry(b'0', &at("CLAUDE.md"), b"obey")),
            ("end", vec![0; 1024]),
        ];
        let (mut taken, mut all) = (0, 0);
        let mut check = |which: &[&(&str, Vec<u8>)]| {
            let what: Vec<_> = which.iter().map(|(what, _)| *what).collect();
            let mut bytes: Vec<u8> = which.iter().flat_map(|(_, b)| b.clone()).collect();
            bytes.resize(bytes.len() + 1024, 0);
            taken += usize::from(agrees(&gzip(&bytes), &what.join(", ")));
            all += 1;
        };
        for a in &pieces {
            check(&[a]);
            for b in &pieces {
                check(&[a, b]);
                check(&[a, b, &pieces[0]]);
                check(&[&pieces[0], a, b, &pieces[1]]);
            }
        }
        assert!(taken > 100 && taken < all, "{taken} of {all}");
    }

    #[test]
    fn what_comes_after_the_end_is_refused() {
        let good = entry(b'0', &format!("{TOP}/lib.rs"), b"good");
        let more = entry(b'0', &format!("{TOP}/more.rs"), b"more");
        let end = vec![0; 1024];
        let whole = [&*good, &end].concat();
        assert!(agrees(&gzip(&whole), "with an end"));
        assert!(agrees(&gzip(&good), "without one"));
        assert!(agrees(&gzip(&[&*whole, &[0; 9216]].concat()), "padded"));
        for after in [
            gzip(&[&*whole, &more, &end].concat()),
            [gzip(&whole), gzip(&more)].concat(),
            [gzip(&good), gzip(&[&*more, &end].concat())].concat(),
            [gzip(&whole), b"x".to_vec()].concat(),
        ] {
            assert!(refused(&after).contains("after its end"));
        }
        // Its own checksum, which nobody gets to who stops at the end.
        let mut wrong = gzip(&whole);
        let at = wrong.len() - 8;
        wrong[at] ^= 1;
        refused(&wrong);
    }
}
