//! Reading a run's own files for the output page: a fixed name in
//! `<data_dir>/runs/<id>/`, opened without following symlinks, and read in
//! bounded pieces. No request string ever becomes part of a path.

use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::SystemTime,
};

/// The most line bytes one response renders; it always includes one whole
/// line when a complete one is there.
pub const CHUNK: u64 = 256 << 10;

/// A line longer than this isn't buffered; the reader counts past it.
pub const MAX_LINE: usize = 4 << 20;

/// The most of a text file one response sends.
pub const TEXT_CAP: u64 = 4 << 20;

/// How much of an unfinished or unreadable line is kept to show.
const PREVIEW: usize = 500;

/// A run's agent session; the second is the procedure check's retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    One,
    Two,
}

impl Session {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "1" => Some(Self::One),
            "2" => Some(Self::Two),
            _ => None,
        }
    }

    pub fn number(self) -> u8 {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }

    pub fn transcript(self) -> &'static str {
        match self {
            Self::One => "transcript.jsonl",
            Self::Two => "transcript.2.jsonl",
        }
    }
}

/// A text file of a run the dashboard serves as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Text {
    System,
    Prompt,
    PromptTwo,
}

impl Text {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "system" => Some(Self::System),
            "prompt" => Some(Self::Prompt),
            "prompt-2" => Some(Self::PromptTwo),
            _ => None,
        }
    }

    /// The name in a URL.
    pub fn slug(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Prompt => "prompt",
            Self::PromptTwo => "prompt-2",
        }
    }

    pub fn file(self) -> &'static str {
        match self {
            Self::System => "system.md",
            Self::Prompt => "prompt.md",
            Self::PromptTwo => "prompt.2.md",
        }
    }
}

/// What opening a run's file found.
#[derive(Debug)]
pub enum Opened {
    /// The file (or the run's directory) isn't there: the normal state
    /// before an agent starts.
    Missing,
    /// It's there but isn't safe to read, and why, for the log: never for
    /// the page.
    Refused(String),
    /// A regular file, and its length when it was opened.
    File(File, u64),
}

/// The run's directory under `data_dir`.
fn run_dir(data_dir: &Path, run: i64) -> PathBuf {
    data_dir.join("runs").join(run.to_string())
}

/// Whether `name` exists in the run's directory and was last written no
/// earlier than `since`: a requeued run keeps its earlier attempt's retry
/// files, which aren't this attempt's.
pub fn exists_since(data_dir: &Path, run: i64, name: &str, since: SystemTime) -> bool {
    fs::symlink_metadata(run_dir(data_dir, run).join(name))
        .and_then(|meta| meta.modified())
        .is_ok_and(|written| written >= since)
}

/// The length of run `run`'s file `name`, or `None` without one: what the
/// change token watches a running run's transcripts grow by.
pub fn size(data_dir: &Path, run: i64, name: &str) -> Option<u64> {
    fs::symlink_metadata(run_dir(data_dir, run).join(name))
        .ok()
        .map(|meta| meta.len())
}

/// Opens run `run`'s file `name`, a constant, refusing a symlink for the
/// directory or the file and a file swapped for another while opening.
pub fn open(data_dir: &Path, run: i64, name: &'static str) -> Opened {
    let dir = run_dir(data_dir, run);
    let file = dir.join(name);
    let dir_before = match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => meta,
        Ok(_) => return Opened::Refused("the run's directory isn't a plain directory".into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Opened::Missing,
        Err(err) => return Opened::Refused(format!("reading the run's directory: {err}")),
    };
    let listed = match fs::symlink_metadata(&file) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Opened::Refused(format!("{name} isn't a regular file")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Opened::Missing,
        Err(err) => return Opened::Refused(format!("reading {name}: {err}")),
    };
    let opened = match File::open(&file) {
        Ok(opened) => opened,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Opened::Missing,
        Err(err) => return Opened::Refused(format!("opening {name}: {err}")),
    };
    let meta = match opened.metadata() {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return Opened::Refused(format!("{name} isn't a regular file")),
        Err(err) => return Opened::Refused(format!("reading {name}: {err}")),
    };
    let same = |a: &fs::Metadata, b: &fs::Metadata| a.dev() == b.dev() && a.ino() == b.ino();
    // The directory is looked at again, so it can't have been swapped for a
    // link that the file was then opened through.
    let dir_after = fs::symlink_metadata(&dir);
    if !same(&listed, &meta) || !dir_after.is_ok_and(|after| same(&dir_before, &after)) {
        return Opened::Refused(format!("{name} changed while opening it"));
    }
    let len = meta.len();
    Opened::File(opened, len)
}

/// One line of a transcript, without its `\n`.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    Text(Vec<u8>),
    /// Longer than [`MAX_LINE`], so not kept; its length.
    TooLong(u64),
}

/// A line without its end yet, or at the end of the data.
#[derive(Debug, PartialEq, Eq)]
pub struct Partial {
    pub len: u64,
    /// Its first bytes.
    pub preview: Vec<u8>,
}

/// What [`read_chunk`] found.
#[derive(Debug, PartialEq, Eq)]
pub struct Chunk {
    pub lines: Vec<Line>,
    /// Where the line after the last one returned starts.
    pub next: u64,
    /// More complete lines follow `next`.
    pub more: bool,
    /// What follows the last complete line, which has no `\n` yet; only
    /// when nothing complete follows.
    pub partial: Option<Partial>,
}

/// What one read of a line found.
enum Read1 {
    Line(Line, u64),
    Partial(Partial),
    End,
}

/// Reads the next line from `r` holding at most [`MAX_LINE`] of it.
fn read_line(r: &mut impl BufRead) -> io::Result<Read1> {
    let mut kept = Vec::new();
    let mut total: u64 = 0;
    let mut overflow = false;
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            if total == 0 {
                return Ok(Read1::End);
            }
            kept.truncate(PREVIEW);
            return Ok(Read1::Partial(Partial {
                len: total,
                preview: kept,
            }));
        }
        let end = buf.iter().position(|&b| b == b'\n');
        let part = &buf[..end.unwrap_or(buf.len())];
        let n = part.len();
        if !overflow {
            if total + n as u64 > MAX_LINE as u64 {
                overflow = true;
                kept.truncate(PREVIEW);
            } else {
                kept.extend_from_slice(part);
            }
        }
        total += n as u64;
        r.consume(n + usize::from(end.is_some()));
        if end.is_some() {
            let line = if overflow {
                Line::TooLong(total)
            } else {
                Line::Text(kept)
            };
            return Ok(Read1::Line(line, total + 1));
        }
    }
}

/// Reads whole lines of `r` from byte `at` up to `len`, about [`CHUNK`]
/// bytes of them. Only complete lines are returned; what's left of a
/// line with no `\n` is reported as `partial`.
pub fn read_chunk<R: Read + Seek>(mut r: R, at: u64, len: u64) -> io::Result<Chunk> {
    let mut chunk = Chunk {
        lines: Vec::new(),
        next: at,
        more: false,
        partial: None,
    };
    if at >= len {
        return Ok(chunk);
    }
    r.seek(SeekFrom::Start(at))?;
    let mut r = BufReader::new(r.take(len - at));
    let mut used = 0;
    loop {
        match read_line(&mut r)? {
            Read1::Line(line, bytes) => {
                if used >= CHUNK {
                    chunk.more = true;
                    return Ok(chunk);
                }
                used += bytes;
                chunk.next += bytes;
                chunk.lines.push(line);
            }
            Read1::Partial(partial) => {
                chunk.partial = Some(partial);
                return Ok(chunk);
            }
            Read1::End => return Ok(chunk),
        }
    }
}

/// The start of `file`, at most `cap` bytes.
pub fn read_text(file: File, cap: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn chunk(data: &[u8], at: u64) -> Chunk {
        read_chunk(Cursor::new(data), at, data.len() as u64).unwrap()
    }

    fn text(s: &str) -> Line {
        Line::Text(s.as_bytes().to_vec())
    }

    #[test]
    fn an_empty_file_has_no_lines() {
        let c = chunk(b"", 0);
        assert_eq!(
            c,
            Chunk {
                lines: vec![],
                next: 0,
                more: false,
                partial: None
            }
        );
    }

    #[test]
    fn complete_lines_are_returned_and_the_offset_follows_them() {
        let c = chunk(b"one\ntwo\n", 0);
        assert_eq!(c.lines, vec![text("one"), text("two")]);
        assert_eq!((c.next, c.more, c.partial), (8, false, None));
    }

    #[test]
    fn an_offset_exactly_at_the_end_has_nothing() {
        let c = chunk(b"one\n", 4);
        assert_eq!(
            (c.lines.len(), c.next, c.more, c.partial),
            (0, 4, false, None)
        );
    }

    #[test]
    fn a_line_without_its_newline_is_partial_and_the_offset_stops_before_it() {
        let c = chunk(b"one\ntw", 0);
        assert_eq!(c.lines, vec![text("one")]);
        assert_eq!(c.next, 4);
        assert_eq!(
            c.partial,
            Some(Partial {
                len: 2,
                preview: b"tw".to_vec()
            })
        );
        // Reading on from the offset gives the same partial, nothing lost.
        let again = chunk(b"one\ntw", 4);
        assert_eq!((again.lines.len(), again.next), (0, 4));
        assert_eq!(again.partial.map(|p| p.len), Some(2));
    }

    #[test]
    fn a_carriage_return_is_content_up_to_the_newline() {
        let c = chunk(b"one\r\ntwo\r\n", 0);
        assert_eq!(c.lines, vec![text("one\r"), text("two\r")]);
        assert_eq!(c.next, 10);
    }

    #[test]
    fn a_long_transcript_is_cut_into_chunks_that_lose_and_repeat_nothing() {
        let line = format!("{}\n", "x".repeat(1000));
        let lines = 700;
        let data = line.repeat(lines).into_bytes();
        let len = data.len() as u64;
        let mut at = 0;
        let mut seen = 0;
        let mut chunks = 0;
        loop {
            let c = read_chunk(Cursor::new(&data), at, len).unwrap();
            assert!(!c.lines.is_empty());
            seen += c.lines.len();
            at = c.next;
            chunks += 1;
            if !c.more {
                break;
            }
        }
        assert_eq!((seen, at), (lines, len));
        assert!(chunks > 1);
    }

    #[test]
    fn a_line_over_the_cap_is_counted_not_kept() {
        let mut data = vec![b'y'; MAX_LINE + 10];
        data.push(b'\n');
        data.extend_from_slice(b"after\n");
        // It fills a chunk by itself, so the next line is the next one's.
        let first = chunk(&data, 0);
        assert_eq!(first.lines, vec![Line::TooLong(MAX_LINE as u64 + 10)]);
        assert_eq!((first.next, first.more), (MAX_LINE as u64 + 11, true));
        let second = chunk(&data, first.next);
        assert_eq!(second.lines, vec![text("after")]);
        assert_eq!((second.next, second.more), (data.len() as u64, false));
    }

    #[test]
    fn a_partial_line_over_the_cap_reports_its_length_and_a_short_preview() {
        let data = vec![b'z'; MAX_LINE + 5];
        let c = chunk(&data, 0);
        let partial = c.partial.unwrap();
        assert_eq!(partial.len, MAX_LINE as u64 + 5);
        assert!(partial.preview.len() <= PREVIEW);
    }
}
