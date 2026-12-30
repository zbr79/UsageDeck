//! The readers of each tool's local logs.

use super::UsageRecord;
use crate::view::ProviderKind;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// How far one file (or database) has been read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileMark {
    /// Bytes read so far, up to the end of the last complete line. A database uses it as it likes.
    pub offset: u64,
    /// Size when last read.
    pub len: u64,
    /// Creation time (ms epoch), so a replaced file is read again from the start.
    pub created: i64,
    /// Last change (ms epoch).
    pub modified: i64,
    /// What the reader has to remember to go on in the middle of the file (e.g. Codex's current
    /// model), as JSON. Never prompt or reply content.
    pub state: Option<String>,
}

/// Where a reader puts what it finds. The ledger implements it; tests use [`MemorySink`].
pub trait ScanSink {
    fn now_ms(&self) -> i64;
    /// How many files there are in all, for "120 of 300 files" while a long history is read for
    /// the first time. Call it before the first `done`; leaving it out only costs the "of 300".
    fn found(&mut self, _files: usize) {}
    /// How far `file` was read last time. Ask for every file there is, unchanged ones too: a mark
    /// nobody asks for belongs to a file that is gone, and is dropped.
    fn mark(&self, file: &str) -> Option<FileMark>;
    fn push(&mut self, record: UsageRecord);
    /// `file` is read up to `mark`. The mark and everything pushed since the last `done` are saved
    /// together, so a crash neither loses nor repeats anything.
    fn done(&mut self, file: &str, mark: FileMark);
    /// The app is closing: return soon. What is not `done` is read again next time.
    fn cancelled(&self) -> bool;
}

/// What one scan of one source did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanOutcome {
    pub files: usize,
    pub files_read: usize,
    pub bytes_read: u64,
    /// Usage lines that made no sense and were skipped.
    pub malformed: usize,
    /// Files that could not be opened.
    pub unreadable: usize,
}

/// One tool's logs.
pub trait LogSource: Send + Sync {
    /// Stable id in the ledger, e.g. "claude-code".
    fn id(&self) -> &'static str;
    /// Shown in the page's footer, e.g. "Claude Code".
    fn label(&self) -> &'static str;
    fn provider(&self) -> ProviderKind;
    /// Raise it when the same file would give other records than before: the ledger then reads the
    /// source's files again, keeping what is no longer in any file. It finds the old counts of a
    /// reply by its `key`, so keys must stay the same from version to version.
    fn version(&self) -> u32;
    /// The folders and databases it reads. None of them existing means the tool is not there.
    fn roots(&self) -> Vec<PathBuf>;
    /// Read what is new since the last scan. Read-only: it never writes, locks or creates anything
    /// in the tool's folders.
    fn scan(&self, sink: &mut dyn ScanSink) -> ScanOutcome;
}

/// Every reader, in no particular order.
pub fn all() -> Vec<Box<dyn LogSource>> {
    Vec::new()
}

/// Collects records in memory.
#[derive(Default)]
pub struct MemorySink {
    pub now: i64,
    pub marks: BTreeMap<String, FileMark>,
    pub records: Vec<UsageRecord>,
    pub cancel: bool,
}

impl ScanSink for MemorySink {
    fn now_ms(&self) -> i64 {
        self.now
    }
    fn mark(&self, file: &str) -> Option<FileMark> {
        self.marks.get(file).cloned()
    }
    fn push(&mut self, record: UsageRecord) {
        self.records.push(record);
    }
    fn done(&mut self, file: &str, mark: FileMark) {
        self.marks.insert(file.to_string(), mark);
    }
    fn cancelled(&self) -> bool {
        self.cancel
    }
}
