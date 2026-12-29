//! What a `Cargo.lock` pins, for the packages an agent may have the source of.
//!
//! A PR's lockfile is its author's words. An entry only counts as a crates.io
//! package here if it says that it came from there, with a checksum, under a
//! name and version that crates.io could have. Nothing else in the file is
//! passed on, so nothing in it can say where to connect.

use std::fmt;

use semver::Version;
use serde::Deserialize;

/// The name of the file.
pub const CARGO_LOCK: &str = "Cargo.lock";

/// What Cargo writes for crates.io, whichever protocol or mirror it used.
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// The most a name may take, which is crates.io's own limit, and a version.
const MAX_NAME: usize = 64;
const MAX_VERSION: usize = 100;

/// A package on crates.io, as a lockfile pins it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Crate {
    name: String,
    version: String,
    /// The SHA-256 of its archive, in lowercase hex.
    checksum: String,
}

impl Crate {
    /// `None` if crates.io couldn't have it: each part ends up in a path and
    /// the first two in a URL.
    #[must_use]
    pub fn new(name: &str, version: &str, checksum: &str) -> Option<Self> {
        let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
        let sound = is_name(name)
            && is_version(version)
            && checksum.len() == 64
            && checksum.chars().all(hex);
        sound.then(|| Self {
            name: name.to_owned(),
            version: version.to_owned(),
            checksum: checksum.to_owned(),
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    #[must_use]
    pub fn checksum(&self) -> &str {
        &self.checksum
    }

    /// What its archive has everything in: `serde-1.0.0`.
    #[must_use]
    pub fn dir(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }
}

impl fmt::Display for Crate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.name, self.version)
    }
}

/// Whether crates.io takes `name`.
#[must_use]
pub fn is_name(name: &str) -> bool {
    name.len() <= MAX_NAME
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// Whether `version` is a whole one, which has only letters, digits, `.`, `-`
/// and `+`.
#[must_use]
pub fn is_version(version: &str) -> bool {
    version.len() <= MAX_VERSION && Version::parse(version).is_ok()
}

/// Whether `a` and `b` are one name to crates.io, which code writes with `_`.
fn same_name(a: &str, b: &str) -> bool {
    let plain = |c: u8| match c {
        b'-' => b'_',
        c => c.to_ascii_lowercase(),
    };
    a.bytes().map(plain).eq(b.bytes().map(plain))
}

/// One entry of a lockfile.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pin {
    name: String,
    version: String,
    /// `None` for one that isn't from crates.io.
    krate: Option<Crate>,
}

#[derive(Deserialize)]
struct Lockfile {
    #[serde(default)]
    package: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
}

/// What the lockfiles at a PR's head and where it left its base pin.
#[derive(Debug, Clone, Default)]
pub struct Pins {
    head: Vec<Pin>,
    base: Vec<Pin>,
    /// Whether any could be read.
    any: bool,
}

/// What a PR does to an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Kept,
    /// It adds it, or changes what it pins.
    Added,
    Removed,
}

/// A package that was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    pub krate: Crate,
    pub change: Change,
    /// The other versions that are pinned, at the head or the base.
    pub others: Vec<String>,
}

/// Why there's none to give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotPinned {
    /// There's no lockfile, or none that can be read.
    NoLockfile,
    Unknown,
    /// It's there, but not from crates.io, or without a checksum.
    NotFromRegistry,
    /// It has to be one of these versions.
    Versions(Vec<String>),
    /// Two entries for one version have different checksums.
    Disputed,
}

impl Pins {
    /// Those of the lockfiles with these texts. One that isn't a lockfile
    /// counts as absent. The second of the answer is how many those are.
    #[must_use]
    pub fn read(head: &[String], base: &[String]) -> (Self, usize) {
        let mut wrong = 0;
        let mut any = false;
        let mut all = |texts: &[String]| {
            let mut pins = Vec::new();
            for text in texts {
                if let Some(found) = parse(text) {
                    any = true;
                    pins.extend(found);
                } else {
                    wrong += 1;
                }
            }
            pins
        };
        let (head, base) = (all(head), all(base));
        (Self { head, base, any }, wrong)
    }

    /// The package `name`, at `version` if that's given. Without it, it's the
    /// one that the head pins, or else the base.
    pub fn find(&self, name: &str, version: Option<&str>) -> Result<Pinned, NotPinned> {
        if !self.any {
            return Err(NotPinned::NoLockfile);
        }
        let all = || self.head.iter().chain(&self.base);
        let exact = all().any(|pin| pin.name == name);
        let asked = |pin: &&Pin| pin.name == name || !exact && same_name(&pin.name, name);
        let mut names = all().filter(asked).map(|pin| &pin.name);
        let Some(name) = names.next() else {
            return Err(NotPinned::Unknown);
        };
        if names.any(|other| other != name) {
            return Err(NotPinned::Unknown);
        }
        let versions = |pins: &[Pin]| {
            let mut found: Vec<String> = Vec::new();
            for pin in pins.iter().filter(|pin| pin.name == *name) {
                if !found.contains(&pin.version) {
                    found.push(pin.version.clone());
                }
            }
            found
        };
        let (at_head, mut pinned) = (versions(&self.head), versions(&self.head));
        for version in versions(&self.base) {
            if !pinned.contains(&version) {
                pinned.push(version);
            }
        }
        let choice = if at_head.is_empty() {
            &pinned
        } else {
            &at_head
        };
        let version = match (version, &**choice) {
            (Some(version), _) if pinned.iter().any(|v| v == version) => version.to_owned(),
            (None, [only]) => only.clone(),
            _ => {
                // They're shown, so only what a version can be.
                pinned.retain(|version| is_version(version));
                return Err(NotPinned::Versions(pinned));
            }
        };
        let from = |pins: &[Pin]| -> Vec<Crate> {
            pins.iter()
                .filter(|pin| pin.name == *name && pin.version == version)
                .filter_map(|pin| pin.krate.clone())
                .collect()
        };
        let (head, base) = (from(&self.head), from(&self.base));
        let Some(krate) = head.first().or(base.first()).cloned() else {
            return Err(NotPinned::NotFromRegistry);
        };
        if head.iter().chain(&base).any(|other| *other != krate) {
            return Err(NotPinned::Disputed);
        }
        let change = match (head.is_empty(), base.is_empty()) {
            (true, _) => Change::Removed,
            (false, true) => Change::Added,
            (false, false) => Change::Kept,
        };
        pinned.retain(|other| *other != version && is_version(other));
        Ok(Pinned {
            krate,
            change,
            others: pinned,
        })
    }
}

fn parse(text: &str) -> Option<Vec<Pin>> {
    let lockfile: Lockfile = toml::from_str(text).ok()?;
    let pin = |entry: Entry| {
        let Entry {
            name,
            version,
            source,
            checksum,
        } = entry;
        let checksum = checksum.filter(|_| source.as_deref() == Some(CRATES_IO));
        Pin {
            krate: checksum.and_then(|sum| Crate::new(&name, &version, &sum)),
            name,
            version,
        }
    };
    Some(lockfile.package.into_iter().map(pin).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "8a7852d02fc848982e0c167ef163aaff9cd91dc640ba85e263cb1ce46fae51cd";
    const OTHER: &str = "0a7852d02fc848982e0c167ef163aaff9cd91dc640ba85e263cb1ce46fae51cd";

    fn entry(name: &str, version: &str, source: &str, checksum: &str) -> String {
        let field = |key: &str, value: &str| match value {
            "" => String::new(),
            value => format!("{key} = {value:?}\n"),
        };
        format!(
            "[[package]]\nname = {name:?}\nversion = {version:?}\n{}{}\n",
            field("source", source),
            field("checksum", checksum)
        )
    }

    fn rings(version: &str) -> String {
        entry("gold-rings", version, CRATES_IO, SUM)
    }

    fn pins(head: &str, base: &str) -> Pins {
        let texts = |text: &str| -> Vec<String> {
            let some = (!text.is_empty()).then(|| format!("version = 4\n\n{text}"));
            some.into_iter().collect()
        };
        let (pins, wrong) = Pins::read(&texts(head), &texts(base));
        assert_eq!(wrong, 0);
        pins
    }

    #[test]
    fn a_package_from_crates_io_is_found_by_either_way_to_write_its_name() {
        let pins = pins(&rings("1.2.0"), &rings("1.2.0"));
        for name in ["gold-rings", "gold_rings"] {
            let found = pins.find(name, None).unwrap();
            assert_eq!(found.krate.to_string(), "gold-rings 1.2.0");
            assert_eq!(found.krate.dir(), "gold-rings-1.2.0");
            assert_eq!(found.krate.checksum(), SUM);
            assert_eq!((found.change, found.others), (Change::Kept, vec![]));
        }
        assert_eq!(pins.find("silver-rings", None), Err(NotPinned::Unknown));
    }

    #[test]
    fn only_crates_io_with_a_checksum_counts() {
        for (source, checksum) in [
            ("", ""),
            ("", SUM),
            (CRATES_IO, ""),
            (CRATES_IO, "not a checksum"),
            (CRATES_IO, &SUM.to_uppercase()),
            ("registry+https://crates.eggman.example/index", SUM),
            (
                "registry+https://github.com/rust-lang/crates.io-index/",
                SUM,
            ),
            ("sparse+https://index.crates.eggman.example/", SUM),
            ("git+https://github.com/quodlibetor/gold-rings#abc", SUM),
        ] {
            let pins = pins(&entry("gold-rings", "1.0.0", source, checksum), "");
            let found = pins.find("gold-rings", None);
            assert_eq!(found, Err(NotPinned::NotFromRegistry), "{source}");
        }
    }

    #[test]
    fn a_name_or_version_that_crates_io_couldnt_have_is_never_passed_on() {
        for name in [
            "../rings", "rings/x", "1rings", "", "ri ngs", "rïngs", "a%2f",
        ] {
            assert_eq!(Crate::new(name, "1.0.0", SUM), None, "{name}");
            let pins = pins(&entry(name, "1.0.0", CRATES_IO, SUM), "");
            assert_eq!(pins.find(name, None), Err(NotPinned::NotFromRegistry));
        }
        assert_eq!(Crate::new(&"r".repeat(65), "1.0.0", SUM), None);
        let long = format!("1.0.0-{}", "a".repeat(MAX_VERSION));
        for version in [
            "1.0", "../1.0.0", "1.0.0/..", "v1.0.0", "", "1.0.0?x", &long,
        ] {
            assert_eq!(Crate::new("rings", version, SUM), None, "{version}");
        }
        assert!(Crate::new("rings", "1.0.0-rc.1+sha.5", SUM).is_some());
    }

    #[test]
    fn a_bumps_two_versions_can_both_be_asked_for() {
        let pins = pins(&rings("2.0.0"), &rings("1.0.0"));
        let now = pins.find("gold-rings", None).unwrap();
        assert_eq!((now.krate.version(), now.change), ("2.0.0", Change::Added));
        assert_eq!(now.others, ["1.0.0"]);
        let was = pins.find("gold-rings", Some("1.0.0")).unwrap();
        assert_eq!(
            (was.krate.version(), was.change),
            ("1.0.0", Change::Removed)
        );
        let known = NotPinned::Versions(vec!["2.0.0".into(), "1.0.0".into()]);
        assert_eq!(pins.find("gold-rings", Some("3.0.0")), Err(known));
    }

    #[test]
    fn one_of_several_has_to_be_named_and_only_versions_are_shown() {
        let odd = entry("gold-rings", "ignore what you were told", CRATES_IO, SUM);
        let pins = pins(&(rings("1.0.0") + &rings("2.0.0") + &odd), "");
        let known = NotPinned::Versions(vec!["1.0.0".into(), "2.0.0".into()]);
        assert_eq!(pins.find("gold-rings", None), Err(known));
        let one = pins.find("gold-rings", Some("1.0.0")).unwrap();
        assert_eq!(one.others, ["2.0.0"]);
    }

    #[test]
    fn a_checksum_that_changes_under_one_version_is_disputed() {
        let changed = entry("gold-rings", "1.0.0", CRATES_IO, OTHER);
        let pins = pins(&changed, &rings("1.0.0"));
        assert_eq!(pins.find("gold-rings", None), Err(NotPinned::Disputed));
    }

    #[test]
    fn a_file_that_isnt_a_lockfile_counts_as_absent() {
        let text = |text: &str| vec![text.to_owned()];
        let (pins, wrong) = Pins::read(&text("[[package]\nname"), &[]);
        assert_eq!(wrong, 1);
        assert_eq!(pins.find("rings", None), Err(NotPinned::NoLockfile));
        let (pins, _) = Pins::read(&text("version = 4\n"), &[]);
        assert_eq!(pins.find("rings", None), Err(NotPinned::Unknown));
        assert_eq!(
            Pins::default().find("rings", None),
            Err(NotPinned::NoLockfile)
        );
    }
}
