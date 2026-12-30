//! What the readers of JSON Lines logs share: finding the files, going on where the last scan
//! stopped, and handing out complete lines.
//!
//! Light on purpose. A file whose size and dates did not change is not opened, only new bytes are
//! read, and a line is parsed only when it holds one of the tool's usage markers. Memory stays
//! bounded however long a line is. Files are opened so that the tool can still write, rename and
//! delete them.
//!
//! No path is kept: a file's name in the marks is a hash, and nothing here is logged.

use super::{FileMark, ScanOutcome, ScanSink};
use crate::history::DAY_MS;
use crate::usage::{stable_hash, UsageRecord};
use memchr::{memchr, memmem};
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const CHUNK: usize = 256 * 1024;
/// Longer lines are skipped. The longest usage lines carry one reply, a few MB at most.
const MAX_LINE: usize = 16 * 1024 * 1024;
/// How many bytes before the read position must still be the same to go on from there.
const GUARD: u64 = 256;
/// A file not written for this long is judged by its folder entry alone.
const SETTLED_MS: i64 = 7 * DAY_MS;
/// More tokens than any one record can stand for: a damaged number.
const MAX_TOKENS: u64 = 10_000_000_000;
/// A model id longer than this is not a model id.
const MAX_MODEL_LEN: usize = 100;
/// 2020-01-01 and 2100-01-01: no record of an AI tool is older, or newer.
const PLAUSIBLE_TIME: std::ops::Range<i64> = 1_577_836_800_000..4_102_444_800_000;

// ---- folders -----------------------------------------------------------------------------------

/// The user's home folder. Empty when Windows does not say.
pub(super) fn home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// The folder named by an environment variable, with a leading `~` replaced.
pub(super) fn env_dir(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name)?;
    let text = value.to_string_lossy();
    folder_named(text.trim(), &home())
}

pub(super) fn folder_named(text: &str, home: &Path) -> Option<PathBuf> {
    if text.is_empty() {
        return None;
    }
    Some(match text.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with(['/', '\\']) => home.join(&rest[1..]),
        _ => PathBuf::from(text),
    })
}

/// One log file.
pub(super) struct LogFile {
    path: PathBuf,
    /// The folders between the root and the file, outermost first.
    pub folders: Vec<OsString>,
    len: u64,
    created: i64,
    modified: i64,
}

impl LogFile {
    /// The file's name without `.jsonl` or `.jsonl.zst`: the same for a compressed copy.
    pub fn stem(&self) -> String {
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        let name = name.strip_suffix(".zst").unwrap_or(&name);
        name.strip_suffix(".jsonl").unwrap_or(name).to_string()
    }

    fn compressed(&self) -> bool {
        self.path.extension().is_some_and(|x| x == "zst")
    }

    /// The file's name in the marks. A path can hold a project's path, so it is hashed.
    fn id(&self) -> String {
        format!("{:016x}", stable_hash(&[&self.path.to_string_lossy()]))
    }

    fn set(&mut self, meta: &Metadata) {
        self.len = meta.len();
        self.created = ms_of(meta.created());
        self.modified = ms_of(meta.modified());
    }

    fn unchanged_since(&self, mark: &FileMark) -> bool {
        (self.len, self.created, self.modified) == (mark.len, mark.created, mark.modified)
    }
}

fn ms_of(t: io::Result<SystemTime>) -> i64 {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// The log files below `roots`. Linked folders are followed after everything else, and no folder
/// is listed twice, so a link back up does not loop.
fn find(roots: &[PathBuf], is_log: fn(&str) -> bool) -> Vec<LogFile> {
    let mut files = Vec::new();
    let mut listed: HashSet<PathBuf> = HashSet::new();
    let mut waiting: Vec<(PathBuf, Vec<OsString>)> =
        roots.iter().map(|r| (r.clone(), Vec::new())).collect();
    let mut next = 0;
    while next < waiting.len() {
        let (dir, folders) = waiting[next].clone();
        next += 1;
        let Ok(real) = std::fs::canonicalize(&dir) else {
            continue;
        };
        // (as the user sees it, where it really is, the folders above it)
        let mut open = vec![(dir, real, folders)];
        while let Some((dir, real, folders)) = open.pop() {
            if !listed.insert(real.clone()) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let name = entry.file_name();
                let below = || folders.iter().cloned().chain([name.clone()]).collect();
                if kind.is_dir() {
                    open.push((entry.path(), real.join(&name), below()));
                    continue;
                }
                // The entry of a link describes the link.
                let meta = if kind.is_symlink() {
                    std::fs::metadata(entry.path())
                } else {
                    entry.metadata()
                };
                let Ok(meta) = meta else { continue };
                if meta.is_dir() {
                    waiting.push((entry.path(), below()));
                } else if meta.is_file() && is_log(&name.to_string_lossy()) {
                    let mut file = LogFile {
                        path: entry.path(),
                        folders: folders.clone(),
                        len: 0,
                        created: 0,
                        modified: 0,
                    };
                    file.set(&meta);
                    files.push(file);
                }
            }
        }
    }
    files
}

/// Open for reading while others may write, rename and delete.
fn open_shared(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
        options.share_mode(0x1 | 0x2 | 0x4);
    }
    options.open(path)
}

// ---- lines -------------------------------------------------------------------------------------

/// Hands out the complete lines of `src` that hold one of the markers.
struct Lines<R> {
    src: R,
    markers: Vec<memmem::Finder<'static>>,
    buf: Vec<u8>,
    /// Where the next line starts in `buf`.
    start: usize,
    /// No line end between `start` and here.
    searched: usize,
    /// Bytes up to the end of the last complete line.
    consumed: u64,
    /// The start of a line longer than [`MAX_LINE`], already thrown away.
    dropped: u64,
    dropped_marker: bool,
    /// Lines with a marker that were too long.
    too_long: usize,
}

impl<R: Read> Lines<R> {
    fn new(src: R, markers: &'static [&'static str]) -> Self {
        Self {
            src,
            markers: markers.iter().map(memmem::Finder::new).collect(),
            buf: Vec::new(),
            start: 0,
            searched: 0,
            consumed: 0,
            dropped: 0,
            dropped_marker: false,
            too_long: 0,
        }
    }

    /// Reads one more chunk; false at the end. Take every line before calling it again.
    fn fill(&mut self) -> io::Result<bool> {
        self.buf.drain(..self.start);
        self.start = 0;
        if self.buf.len() > MAX_LINE {
            self.dropped += self.buf.len() as u64;
            self.dropped_marker |= self.has_marker(&self.buf);
            self.buf.clear();
        }
        self.searched = self.buf.len();
        let read = (&mut self.src)
            .take(CHUNK as u64)
            .read_to_end(&mut self.buf)?;
        Ok(read > 0)
    }

    fn next(&mut self) -> Option<&[u8]> {
        loop {
            let Some(at) = memchr(b'\n', &self.buf[self.searched..]) else {
                self.searched = self.buf.len();
                return None;
            };
            let (start, end) = (self.start, self.searched + at);
            self.start = end + 1;
            self.searched = end + 1;
            self.consumed += self.dropped + (end + 1 - start) as u64;
            let wanted = self.has_marker(&self.buf[start..end]);
            if self.dropped > 0 {
                self.too_long += usize::from(wanted || self.dropped_marker);
                self.dropped = 0;
                self.dropped_marker = false;
            } else if wanted {
                return Some(&self.buf[start..end]);
            }
        }
    }

    fn has_marker(&self, line: &[u8]) -> bool {
        self.markers.iter().any(|m| m.find(line).is_some())
    }
}

/// Reads a Zstandard file: any number of frames, one after the other.
struct Unzstd<R> {
    src: R,
    frame: FrameDecoder,
}

impl<R: BufRead> Read for Unzstd<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.frame.read(out)?;
            if n > 0 {
                return Ok(n);
            }
            if !self.frame.is_finished() {
                self.frame
                    .decode_blocks(&mut self.src, BlockDecodingStrategy::UptoBytes(CHUNK))
                    .map_err(io::Error::other)?;
                continue;
            }
            if self.src.fill_buf()?.is_empty() {
                return Ok(0);
            }
            match self.frame.reset(&mut self.src) {
                Ok(()) => {}
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                    length,
                    ..
                })) => {
                    io::copy(
                        &mut (&mut self.src).take(u64::from(length)),
                        &mut io::sink(),
                    )?;
                }
                Err(e) => return Err(io::Error::other(e)),
            }
        }
    }
}

// ---- scanning ----------------------------------------------------------------------------------

/// How one tool writes its log.
pub(super) trait LineFormat {
    /// What has to be known from earlier lines. `()` when every line stands alone. Saved in the
    /// file's mark: usage facts and hashes only.
    type State: Default + Serialize + DeserializeOwned;
    /// Every line that matters holds one of these.
    const MARKERS: &'static [&'static str];
    fn is_log(name: &str) -> bool;
    fn line(&self, line: &[u8], file: &LogFile, state: &mut Self::State, out: &mut Out);
}

/// Takes a reader's records on their way to the sink.
pub(super) struct Out<'a> {
    sink: &'a mut dyn ScanSink,
    malformed: usize,
}

impl Out<'_> {
    /// Passes a record on, unless its numbers cannot be right. No tokens is nothing to count.
    pub fn push(&mut self, record: UsageRecord) {
        let t = &record.tokens;
        let kinds = [
            t.input,
            t.output,
            t.cache_read,
            t.cache_write_5m,
            t.cache_write_1h,
        ];
        if kinds.iter().any(|n| *n > MAX_TOKENS)
            || !PLAUSIBLE_TIME.contains(&record.t)
            || record.model.is_empty()
            || record.model.len() > MAX_MODEL_LEN
        {
            self.malformed(1);
        } else if !t.is_empty() {
            self.sink.push(record);
        }
    }

    /// Usage lines that make no sense and are not counted.
    pub fn malformed(&mut self, lines: usize) {
        self.malformed += lines;
    }

    /// Reads a line whose `type` is one of `kinds`. Other lines can hold a marker too, and may
    /// have any shape.
    pub fn parse<T: DeserializeOwned>(&mut self, line: &[u8], kinds: &[&str]) -> Option<T> {
        #[derive(Deserialize)]
        struct Kind {
            #[serde(rename = "type")]
            kind: Option<String>,
        }
        if let Ok(parsed) = serde_json::from_slice(line) {
            return Some(parsed);
        }
        let kind = serde_json::from_slice::<Kind>(line).map(|k| k.kind);
        if !matches!(kind, Ok(Some(k)) if !kinds.contains(&k.as_str())) {
            self.malformed(1);
        }
        None
    }
}

/// A field that may have a shape nobody knows yet, without losing the rest of its line.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Maybe<T> {
    Known(T),
    Unknown(IgnoredAny),
}

/// An ISO time as ms epoch.
pub(super) fn time_ms(text: Option<&str>) -> Option<i64> {
    let t = chrono::DateTime::parse_from_rfc3339(text?).ok()?;
    Some(t.timestamp_millis())
}

/// What a file's mark remembers besides the position.
#[derive(Serialize, Deserialize)]
struct Resume<S> {
    /// Hash of the bytes just before the position: a file that was written anew is noticed.
    guard: u64,
    state: S,
}

/// Reads what is new in the logs below `roots`, the latest files first.
pub(super) fn scan<F: LineFormat>(
    format: &F,
    roots: &[PathBuf],
    sink: &mut dyn ScanSink,
) -> ScanOutcome {
    let mut files = find(roots, F::is_log);
    files.sort_by_key(|f| Reverse(f.modified));
    let mut outcome = ScanOutcome {
        files: files.len(),
        ..ScanOutcome::default()
    };
    let settled = sink.now_ms() - SETTLED_MS;
    for mut file in files {
        if sink.cancelled() {
            break;
        }
        let id = file.id();
        let mark = sink.mark(&id);
        let known = |file: &LogFile| mark.as_ref().is_some_and(|m| file.unchanged_since(m));
        if file.modified < settled && known(&file) {
            continue;
        }
        // Windows brings the folder's copy of size and date up to date only when the writer
        // closes the file, and Codex keeps a session's file open: ask the file itself.
        if let Ok(meta) = std::fs::metadata(&file.path) {
            file.set(&meta);
        }
        if !known(&file) {
            read_file(format, &file, &id, mark, sink, &mut outcome);
        }
    }
    outcome
}

fn read_file<F: LineFormat>(
    format: &F,
    file: &LogFile,
    id: &str,
    mark: Option<FileMark>,
    sink: &mut dyn ScanSink,
    outcome: &mut ScanOutcome,
) {
    let Ok(handle) = open_shared(&file.path) else {
        outcome.unreadable += 1;
        return;
    };
    outcome.files_read += 1;
    let compressed = file.compressed();
    let (start, mut state) = mark
        .filter(|_| !compressed)
        .and_then(|m| resume_at(&handle, file, &m))
        .unwrap_or_default();
    if (&handle).seek(SeekFrom::Start(start)).is_err() {
        outcome.unreadable += 1;
        return;
    }
    let src: Box<dyn Read> = if compressed {
        Box::new(Unzstd {
            src: BufReader::with_capacity(CHUNK, &handle),
            frame: FrameDecoder::new(),
        })
    } else {
        Box::new((&handle).take(file.len - start))
    };
    let mut lines = Lines::new(src, F::MARKERS);
    let mut out = Out { sink, malformed: 0 };
    let complete = loop {
        // Nothing of this file is saved: it is read again next time.
        if out.sink.cancelled() {
            return;
        }
        let more = lines.fill();
        while let Some(line) = lines.next() {
            format.line(line, file, &mut state, &mut out);
        }
        match more {
            Ok(true) => {}
            Ok(false) => break true,
            Err(_) => break false,
        }
    };
    let mut mark = FileMark {
        offset: start + lines.consumed,
        len: file.len,
        created: file.created,
        modified: file.modified,
        state: None,
    };
    outcome.malformed += out.malformed + lines.too_long;
    if compressed {
        // A position in the text is none in the file. A damaged archive keeps what could be read
        // and is not tried again until it changes.
        mark.offset = file.len;
        outcome.bytes_read += file.len;
        outcome.malformed += usize::from(!complete);
    } else {
        outcome.bytes_read += mark.offset - start;
        if !complete {
            // Another length than the file's: read on next time.
            mark.len = mark.offset;
            outcome.unreadable += 1;
        }
        mark.state = guard(&handle, mark.offset)
            .ok()
            .and_then(|guard| serde_json::to_string(&Resume { guard, state }).ok());
    }
    sink.done(id, mark);
}

/// Where to go on in a file read before, or None to start over: it shrank, or its text before the
/// position is not what was read.
fn resume_at<S: DeserializeOwned>(
    handle: &File,
    file: &LogFile,
    mark: &FileMark,
) -> Option<(u64, S)> {
    if mark.offset > file.len {
        return None;
    }
    let resume: Resume<S> = serde_json::from_str(mark.state.as_deref()?).ok()?;
    (guard(handle, mark.offset).ok()? == resume.guard).then_some((mark.offset, resume.state))
}

fn guard(mut handle: &File, offset: u64) -> io::Result<u64> {
    use sha2::{Digest, Sha256};
    let mut bytes = vec![0; offset.min(GUARD) as usize];
    handle.seek(SeekFrom::Start(offset - bytes.len() as u64))?;
    handle.read_exact(&mut bytes)?;
    let digest = Sha256::digest(&bytes);
    Ok(u64::from_le_bytes(
        digest[..8].try_into().unwrap_or_default(),
    ))
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;
    use crate::usage::sources::MemorySink;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A new, empty folder that is removed again.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let ms = ms_of(Ok(SystemTime::now()));
            let name = format!("usagedeck-test-usage-{}-{ms}-{n}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }

        pub fn write(&self, name: &str, text: impl AsRef<[u8]>) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn append(path: &Path, text: impl AsRef<[u8]>) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(text.as_ref()).unwrap();
    }

    /// Scans on with `sink` and takes the new records out of it.
    pub fn scan_on<F: LineFormat>(
        format: &F,
        root: &Path,
        sink: &mut MemorySink,
    ) -> (ScanOutcome, Vec<UsageRecord>) {
        let outcome = scan(format, &[root.to_path_buf()], sink);
        (outcome, std::mem::take(&mut sink.records))
    }

    /// The records of one file, and the malformed lines in it.
    pub fn read<F: LineFormat>(format: &F, name: &str, text: &str) -> (Vec<UsageRecord>, usize) {
        let dir = TempDir::new();
        dir.write(name, text);
        let (outcome, records) = scan_on(format, dir.path(), &mut MemorySink::default());
        assert_eq!((outcome.files, outcome.unreadable), (1, 0));
        (records, outcome.malformed)
    }

    /// Reads the file in two scans, cut at every byte, and expects what one scan gives.
    pub fn check_every_cut<F: LineFormat>(format: &F, name: &str, text: &str) {
        let whole = read(format, name, text);
        assert!(!whole.0.is_empty());
        let dir = TempDir::new();
        for cut in 0..text.len() {
            let path = dir.write(name, &text.as_bytes()[..cut]);
            let mut sink = MemorySink::default();
            let (first, mut records) = scan_on(format, dir.path(), &mut sink);
            append(&path, &text.as_bytes()[cut..]);
            let (second, more) = scan_on(format, dir.path(), &mut sink);
            records.extend(more);
            let malformed = first.malformed + second.malformed;
            assert_eq!((records, malformed), whole, "cut at {cut}");
            assert_eq!(first.bytes_read + second.bytes_read, text.len() as u64);
        }
    }

    /// A folder below tests/fixtures/usage_logs.
    pub fn fixture(name: &str) -> PathBuf {
        Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/usage_logs"
        ))
        .join(name)
    }

    /// Records in a form that is short to compare: model, the five token counts, reasoning.
    pub fn brief(records: &[UsageRecord]) -> Vec<(&str, [u64; 6])> {
        let counts = |r: &UsageRecord| {
            let t = &r.tokens;
            [
                t.input,
                t.output,
                t.cache_read,
                t.cache_write_5m,
                t.cache_write_1h,
                r.reasoning,
            ]
        };
        let mut brief: Vec<_> = records
            .iter()
            .map(|r| (r.model.as_str(), counts(r)))
            .collect();
        brief.sort();
        brief
    }

    /// What the ledger does with keys: one record each, with the largest counts.
    pub fn merged(records: &[UsageRecord]) -> Vec<UsageRecord> {
        let mut merged: Vec<UsageRecord> = Vec::new();
        for r in records {
            match merged.iter_mut().find(|m| m.key == r.key) {
                None => merged.push(r.clone()),
                Some(m) => {
                    let (a, b) = (&mut m.tokens, &r.tokens);
                    a.input = a.input.max(b.input);
                    a.output = a.output.max(b.output);
                    a.cache_read = a.cache_read.max(b.cache_read);
                    a.cache_write_5m = a.cache_write_5m.max(b.cache_write_5m);
                    a.cache_write_1h = a.cache_write_1h.max(b.cache_write_1h);
                    m.reasoning = m.reasoning.max(r.reasoning);
                }
            }
        }
        merged
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::pricing::Tokens;
    use crate::usage::sources::MemorySink;
    use crate::usage::Speed;
    use crate::view::ProviderKind;

    /// `{"n":5}`: five tokens. The record's session is the running sum.
    struct Toy;

    #[derive(Deserialize)]
    struct ToyLine {
        n: u64,
    }

    impl LineFormat for Toy {
        type State = u64;
        const MARKERS: &'static [&'static str] = &["\"n\"", "\"m\""];
        fn is_log(name: &str) -> bool {
            name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")
        }
        fn line(&self, line: &[u8], _: &LogFile, sum: &mut u64, out: &mut Out) {
            let Some(line) = out.parse::<ToyLine>(line, &["toy"]) else {
                return;
            };
            *sum = sum.saturating_add(line.n);
            out.push(record(line.n, *sum));
        }
    }

    fn record(n: u64, sum: u64) -> UsageRecord {
        UsageRecord {
            t: 1_800_000_000_000,
            provider: ProviderKind::Claude,
            model: "toy".to_string(),
            price_model: None,
            project: None,
            session: Some(sum),
            tokens: Tokens {
                input: n,
                ..Tokens::default()
            },
            reasoning: 0,
            speed: Speed::Standard,
            reported_usd: None,
            key: None,
        }
    }

    /// (tokens, running sum)
    fn counts(records: &[UsageRecord]) -> Vec<(u64, u64)> {
        records
            .iter()
            .map(|r| (r.tokens.input, r.session.unwrap()))
            .collect()
    }

    fn toy(text: &str) -> (Vec<(u64, u64)>, usize) {
        let (records, malformed) = read(&Toy, "a.jsonl", text);
        (counts(&records), malformed)
    }

    #[test]
    fn only_complete_lines_count_and_the_rest_later() {
        let dir = TempDir::new();
        let path = dir.write("a.jsonl", "{\"n\":1}\n{\"n\":2}");
        let mut sink = MemorySink::default();
        let (outcome, new) = scan_on(&Toy, dir.path(), &mut sink);
        assert_eq!(counts(&new), [(1, 1)]);
        assert_eq!((outcome.files, outcome.files_read), (1, 1));
        assert_eq!(outcome.bytes_read, 8);

        append(&path, "\r\n{\"n\":3}\n");
        let (outcome, new) = scan_on(&Toy, dir.path(), &mut sink);
        assert_eq!(counts(&new), [(2, 3), (3, 6)], "the state goes on");
        assert_eq!(outcome.bytes_read, 17);
        assert_eq!(outcome.malformed, 0);
        assert_eq!(sink.marks.len(), 1);
        let mark = sink.marks.values().next().unwrap();
        assert_eq!((mark.offset, mark.len), (25, 25));
    }

    #[test]
    fn a_file_read_in_two_parts_gives_the_same_wherever_it_is_cut() {
        let text = "{\"n\":1}\n\nno json \"n\"\r\n{\"n\":2}\r\n{\"x\":7}\n{\"n\":3}\n";
        check_every_cut(&Toy, "a.jsonl", text);
    }

    #[test]
    fn an_unchanged_file_is_not_opened() {
        let dir = TempDir::new();
        let path = dir.write("deep/er/a.jsonl", "{\"n\":1}\n");
        let mut sink = MemorySink::default();
        scan_on(&Toy, dir.path(), &mut sink);
        let marks = sink.marks.clone();
        // An old file and a recent one take different ways to the answer.
        for now in [0, 5_000_000_000_000] {
            sink.now = now;
            // Nobody else may open it.
            #[cfg(windows)]
            let _held = {
                use std::os::windows::fs::OpenOptionsExt;
                let mut options = std::fs::OpenOptions::new();
                options.read(true).share_mode(0).open(&path).unwrap()
            };
            let (outcome, new) = scan_on(&Toy, dir.path(), &mut sink);
            assert!(new.is_empty());
            let expected = ScanOutcome {
                files: 1,
                ..ScanOutcome::default()
            };
            assert_eq!(outcome, expected);
        }
        assert_eq!(sink.marks, marks);
        drop(path);
    }

    #[test]
    #[cfg(windows)]
    fn a_locked_file_is_read_once_it_is_free() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = TempDir::new();
        let path = dir.write("a.jsonl", "{\"n\":1}\n");
        let mut options = std::fs::OpenOptions::new();
        let held = options.read(true).share_mode(0).open(&path).unwrap();
        let mut sink = MemorySink::default();
        let (outcome, new) = scan_on(&Toy, dir.path(), &mut sink);
        assert_eq!((outcome.unreadable, outcome.files_read), (1, 0));
        assert!(new.is_empty() && sink.marks.is_empty());
        drop(held);
        assert_eq!(counts(&scan_on(&Toy, dir.path(), &mut sink).1), [(1, 1)]);
    }

    #[test]
    fn a_shorter_or_rewritten_file_is_read_again() {
        let dir = TempDir::new();
        let path = dir.write("a.jsonl", "{\"n\":1}\n{\"n\":2}\n");
        let mut sink = MemorySink::default();
        scan_on(&Toy, dir.path(), &mut sink);

        std::fs::write(&path, "{\"n\":5}\n").unwrap();
        assert_eq!(counts(&scan_on(&Toy, dir.path(), &mut sink).1), [(5, 5)]);

        // longer than before, but not the same text
        std::fs::write(&path, "{\"n\":6}\n{\"n\":7}\n").unwrap();
        let (_, new) = scan_on(&Toy, dir.path(), &mut sink);
        assert_eq!(counts(&new), [(6, 6), (7, 13)]);

        // the same length: only the date says so
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(&path, "{\"n\":8}\n{\"n\":9}\n").unwrap();
        let (_, new) = scan_on(&Toy, dir.path(), &mut sink);
        assert_eq!(counts(&new), [(8, 8), (9, 17)]);
    }

    #[test]
    fn a_mark_that_cannot_be_used_starts_the_file_over() {
        let dir = TempDir::new();
        let path = dir.write("a.jsonl", "{\"n\":1}\n");
        for state in [
            None,
            Some("{}"),
            Some("garbage"),
            Some("{\"guard\":1,\"state\":1}"),
        ] {
            let mut sink = MemorySink::default();
            scan_on(&Toy, dir.path(), &mut sink);
            let mark = sink.marks.values_mut().next().unwrap();
            mark.state = state.map(str::to_string);
            mark.modified -= 1;
            let (_, new) = scan_on(&Toy, dir.path(), &mut sink);
            assert_eq!(counts(&new), [(1, 1)], "{state:?}");
        }
        drop(path);
    }

    #[test]
    fn nonsense_is_skipped_and_counted() {
        let text = concat!(
            "{\"n\":1}\n",
            "garbage without the marker\n",
            "{\"n\":\"five\"}\n",
            "{\"n\":-1}\n",
            "{\"n\":1e99}\n",
            "{\"n\":99999999999999999999999}\n",
            "{\"n\":10000000001}\n",
            "{\"n\":1\n",
            "\"n\"\n",
            "\u{0}\"n\"\n",
            "{\"type\":\"toy\",\"n\":[]}\n",
            "{\"type\":\"other\",\"n\":[]}\n",
            "{\"n\":0}\n",
            "{\"n\":2}\n",
        );
        let (counted, malformed) = toy(text);
        assert_eq!(counted, [(1, 1), (2, 10_000_000_004)]);
        assert_eq!(
            malformed, 9,
            "all but the first, the other type and the zero"
        );
    }

    #[test]
    fn records_that_cannot_be_right_are_not_passed_on() {
        let good = record(1, 1);
        let mut sink = MemorySink::default();
        let mut out = Out {
            sink: &mut sink,
            malformed: 0,
        };
        for bad in [
            UsageRecord {
                t: 0,
                ..good.clone()
            },
            UsageRecord {
                t: i64::MAX,
                ..good.clone()
            },
            UsageRecord {
                model: String::new(),
                ..good.clone()
            },
            UsageRecord {
                model: "m".repeat(101),
                ..good.clone()
            },
        ] {
            out.push(bad);
        }
        out.push(record(0, 0));
        out.push(good.clone());
        assert_eq!(out.malformed, 4);
        assert_eq!(sink.records, [good]);
    }

    /// Bytes without end that never fill the memory.
    struct Endless {
        line: usize,
        tail: &'static [u8],
    }

    impl Read for Endless {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if self.line == 0 {
                return self.tail.read(out);
            }
            let n = out.len().min(self.line);
            out[..n].fill(b'x');
            self.line -= n;
            Ok(n)
        }
    }

    #[test]
    fn a_line_of_any_length_takes_bounded_memory() {
        let line = 5 * MAX_LINE;
        for (tail, too_long) in [(&b"\"n\"\n{\"n\":1}\n"[..], 1), (&b"\n{\"n\":1}\n"[..], 0)] {
            let mut lines = Lines::new(Endless { line, tail }, Toy::MARKERS);
            let mut found = Vec::new();
            let mut largest = 0;
            while lines.fill().unwrap() {
                largest = largest.max(lines.buf.capacity());
                while let Some(line) = lines.next() {
                    found.push(line.to_vec());
                }
            }
            assert_eq!(found, [b"{\"n\":1}".to_vec()]);
            assert_eq!(lines.too_long, too_long);
            assert_eq!(lines.consumed, (line + tail.len()) as u64);
            assert!(largest <= 2 * MAX_LINE + 2 * CHUNK, "{largest}");
        }
    }

    #[test]
    fn a_long_line_is_read_in_pieces() {
        let line = format!("{{\"pad\":\"{}\",\"n\":4}}\n", "x".repeat(3 * CHUNK));
        assert_eq!(
            toy(&format!("{{\"n\":1}}\n{line}{line}")).0,
            [(1, 1), (4, 5), (4, 9)]
        );
    }

    #[test]
    fn stopping_saves_nothing_of_the_open_file() {
        let dir = TempDir::new();
        dir.write("a.jsonl", "{\"n\":1}\n");
        let mut sink = MemorySink {
            cancel: true,
            ..MemorySink::default()
        };
        let (outcome, new) = scan_on(&Toy, dir.path(), &mut sink);
        assert!(new.is_empty() && sink.marks.is_empty());
        assert_eq!((outcome.files, outcome.files_read), (1, 0));
    }

    #[test]
    fn a_folder_that_is_not_there_has_no_files() {
        let missing = std::env::temp_dir().join("usagedeck-test-usage-not-there");
        let (outcome, _) = scan_on(&Toy, &missing, &mut MemorySink::default());
        assert_eq!(outcome, ScanOutcome::default());
    }

    #[test]
    fn the_same_folder_twice_is_read_once() {
        let dir = TempDir::new();
        dir.write("a/b.jsonl", "{\"n\":1}\n");
        let roots = [dir.path().to_path_buf(), dir.path().join("a")];
        let mut sink = MemorySink::default();
        let outcome = scan(&Toy, &roots, &mut sink);
        assert_eq!((outcome.files, sink.records.len()), (1, 1));
    }

    #[test]
    #[cfg(windows)]
    fn a_link_back_up_does_not_loop() {
        let dir = TempDir::new();
        let outside = TempDir::new();
        dir.write("a/b.jsonl", "{\"n\":1}\n");
        outside.write("c/d.jsonl", "{\"n\":2}\n");
        let link = |to: &Path, at: PathBuf| std::os::windows::fs::symlink_dir(to, at);
        let made = link(dir.path(), dir.path().join("a").join("up")).is_ok();
        // Creating links can need a right, and Wine does not list them.
        if !made || std::fs::read_dir(dir.path().join("a")).unwrap().count() < 2 {
            eprintln!("no links here: nothing tested");
            return;
        }
        link(outside.path(), dir.path().join("out")).unwrap();
        link(dir.path(), outside.path().join("back")).unwrap();
        let mut sink = MemorySink::default();
        let (outcome, mut new) = scan_on(&Toy, dir.path(), &mut sink);
        new.sort_by_key(|r| r.tokens.input);
        assert_eq!(counts(&new), [(1, 1), (2, 2)]);
        assert_eq!(outcome.files, 2);
    }

    #[test]
    fn the_tool_can_still_write_rename_and_delete() {
        let dir = TempDir::new();
        let path = dir.write("a.jsonl", "{\"n\":1}\n");
        let held = open_shared(&path).unwrap();
        append(&path, "{\"n\":2}\n");
        let moved = dir.path().join("b.jsonl");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::remove_file(&moved).unwrap();
        drop(held);
    }

    fn zstd(text: &str) -> Vec<u8> {
        use ruzstd::encoding::{compress_to_vec, CompressionLevel};
        compress_to_vec(text.as_bytes(), CompressionLevel::Fastest)
    }

    #[test]
    fn an_archive_is_read_whole() {
        let dir = TempDir::new();
        // two frames with something else between them, and a line across the two
        let mut bytes = zstd("{\"n\":1}\n{\"n\"");
        bytes.extend([0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3]);
        bytes.extend(zstd(":2}\n{\"n\":3}"));
        let path = dir.write("a.jsonl.zst", &bytes);
        let mut sink = MemorySink::default();
        let (outcome, new) = scan_on(&Toy, dir.path(), &mut sink);
        assert_eq!(counts(&new), [(1, 1), (2, 3)]);
        assert_eq!((outcome.malformed, outcome.unreadable), (0, 0));
        assert_eq!(outcome.bytes_read, bytes.len() as u64);
        let (outcome, _) = scan_on(&Toy, dir.path(), &mut sink);
        assert_eq!(outcome.files_read, 0);

        // a change means it was written anew
        append(&path, zstd("\n"));
        let (_, new) = scan_on(&Toy, dir.path(), &mut sink);
        assert_eq!(counts(&new), [(1, 1), (2, 3), (3, 6)]);
    }

    #[test]
    fn a_damaged_archive_gives_what_can_be_read() {
        let lines: String = (0..40_000)
            .map(|n| format!("{{\"n\":{}}}\n", n % 7 + 1))
            .collect();
        let bytes = zstd(&lines);
        let all = lines.lines().count();
        let mut most = 0;
        for cut in (0..bytes.len()).step_by(bytes.len() / 40 + 1) {
            let dir = TempDir::new();
            dir.write("a.jsonl.zst", &bytes[..cut]);
            let mut sink = MemorySink::default();
            let (outcome, new) = scan_on(&Toy, dir.path(), &mut sink);
            assert_eq!(outcome.malformed, usize::from(cut > 0), "cut at {cut}");
            assert!(new.len() >= most && new.len() < all);
            most = new.len();
            let (outcome, _) = scan_on(&Toy, dir.path(), &mut sink);
            assert_eq!(outcome.files_read, 0, "not tried again");
        }
        assert!(most > 0);
        let dir = TempDir::new();
        dir.write("a.jsonl.zst", "{\"n\":1}\n");
        let (outcome, new) = scan_on(&Toy, dir.path(), &mut MemorySink::default());
        assert!(new.is_empty() && outcome.malformed == 1);
    }

    #[test]
    fn folder_names_from_the_environment() {
        let home = Path::new("/home/someone");
        assert_eq!(folder_named("", home), None);
        assert_eq!(folder_named("~", home), Some(home.to_path_buf()));
        assert_eq!(folder_named("~/x", home), Some(home.join("x")));
        assert_eq!(folder_named(r"~\x", home), Some(home.join("x")));
        assert_eq!(folder_named("~x", home), Some(PathBuf::from("~x")));
        assert_eq!(folder_named("/x", home), Some(PathBuf::from("/x")));
    }

    #[test]
    fn no_path_is_kept_in_the_marks() {
        let dir = TempDir::new();
        dir.write("secret-project/secret-session.jsonl", "{\"n\":1}\n");
        let mut sink = MemorySink::default();
        scan_on(&Toy, dir.path(), &mut sink);
        let marks = format!("{:?}", sink.marks);
        assert!(
            !marks.contains("secret") && !marks.contains("usagedeck"),
            "{marks}"
        );
    }
}
