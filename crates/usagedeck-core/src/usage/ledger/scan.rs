//! Reading every tool's logs into the ledger, and what happens when the ledger itself is broken.

use super::db::{self, DbError, SourceRow, Writer};
use super::{lock, Ledger, Live, Prices, DAMAGED_PREFIX, UNREADABLE_SCANS};
use crate::backup::retry_busy;
use crate::usage::sources::{FileMark, LogSource, ScanOutcome, ScanSink};
use crate::usage::UsageRecord;
use chrono::Local;
use rusqlite::Connection;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

/// How often to ask whether the workstation was locked during a long read.
const PAUSE_CHECK: Duration = Duration::from_secs(2);

impl Ledger {
    /// One scan of every source, given up halfway when `pause` says so. False when the ledger
    /// cannot be used.
    pub(super) fn scan_at(&self, now: i64, pause: fn() -> bool) -> bool {
        let _one = self.scanning.lock().unwrap_or_else(PoisonError::into_inner);
        let mut result = self.scan_all(now, pause);
        if let Err(e) = &result {
            self.log_once(e);
            let failed_scans = match e {
                e if e.is_unreadable() => 1 + self.unreadable_scans.fetch_add(1, Ordering::AcqRel),
                _ => 0,
            };
            if matches!(e, DbError::Damaged(_)) || failed_scans >= UNREADABLE_SCANS {
                match self.set_aside() {
                    Ok(true) => result = self.scan_all(now, pause),
                    Ok(false) => {}
                    Err(e) => log::warn!("usage ledger: could not be moved aside: {e}"),
                }
            }
        }
        if result.is_ok() {
            self.unreadable_scans.store(0, Ordering::Release);
            lock(&self.logged).clear();
        }
        result.is_ok()
    }

    fn scan_all(&self, now: i64, pause: fn() -> bool) -> Result<(), DbError> {
        let _open = self.in_use.read().unwrap_or_else(PoisonError::into_inner);
        let mut conn = db::open_or_create(&self.file)?;
        if self.suspect.load(Ordering::Acquire) {
            db::check_pages(&conn)?;
            self.suspect.store(false, Ordering::Release);
        }
        self.save_waiting(&mut conn, now)?;
        for source in &self.sources {
            if self.signal.stopped() {
                break;
            }
            self.scan_source(&mut conn, source.as_ref(), now, pause)?;
        }
        Ok(())
    }

    /// Records of [`Ledger::add`] from when the file could not be written.
    fn save_waiting(&self, conn: &mut Connection, now: i64) -> Result<(), DbError> {
        let records = std::mem::take(&mut *lock(&self.waiting));
        if records.is_empty() {
            return Ok(());
        }
        let saved = self.count_added(conn, &records, now);
        if saved.is_err() {
            lock(&self.waiting).extend(records);
        }
        saved
    }

    fn scan_source(
        &self,
        conn: &mut Connection,
        source: &dyn LogSource,
        now: i64,
        pause: fn() -> bool,
    ) -> Result<(), DbError> {
        let id = source.id();
        if !source.roots().iter().any(|r| r.exists()) {
            self.set_live(id, Live::NotFound);
            return Ok(());
        }
        let started = Instant::now();
        let mut row = db::begin_source(conn, id, source.version())?;
        let first_read = row.first_read_at.is_none();
        let marks = db::marks(conn, row.id)?;
        if first_read {
            self.set_live(id, Live::Reading { done: 0, of: 0 });
        }
        let mut sink = Sink {
            ledger: self,
            conn,
            id,
            row: &row,
            prices: self.prices,
            now,
            first_read,
            known: marks.len(),
            marks,
            asked: RefCell::default(),
            pending: Vec::new(),
            ready: Vec::new(),
            ready_records: 0,
            saved_at: Instant::now(),
            of: 0,
            wrote: false,
            new_replies: 0,
            error: None,
            pause,
            paused_at: Cell::new(Instant::now()),
            paused: Cell::new(false),
        };
        // A reader that trips over a strange file must not take the thread down with it. What it
        // finished before that is good.
        let outcome = catch_unwind(AssertUnwindSafe(|| source.scan(&mut sink))).ok();
        let stopped = sink.cancelled();
        sink.save();
        let Sink {
            marks,
            asked,
            wrote,
            new_replies,
            error,
            ..
        } = sink;
        if let Some(e) = error {
            return Err(e);
        }
        let Some(outcome) = outcome else {
            log::error!("usage ledger: the reader of {id} crashed");
            self.set_live(id, Live::Crashed(now));
            return Ok(());
        };
        if stopped {
            return Ok(());
        }
        let asked = asked.into_inner();
        let gone = files_gone(&marks, &asked, &outcome);
        row.first_read_at = row.first_read_at.or(Some(now));
        row.read_at = Some(now);
        row.files = outcome.files;
        row.unreadable = outcome.unreadable;
        db::finish_source(conn, &row, &gone, wrote)?;
        db::prune(conn, &row, db::KEEP_LOG_KEYS_DAYS, now)?;
        self.set_live(id, Live::Done(now));
        let took = started.elapsed();
        if first_read || new_replies > 1000 || took > Duration::from_secs(2) {
            log::info!(
                "usage ledger: {id}: {} files, {} read ({} unreadable), {} bytes, {new_replies} \
                 new replies, {} lines skipped, {} ms",
                outcome.files,
                outcome.files_read,
                outcome.unreadable,
                outcome.bytes_read,
                outcome.malformed,
                took.as_millis()
            );
        }
        Ok(())
    }

    pub(super) fn set_live(&self, id: &'static str, state: Live) {
        lock(&self.live).insert(id, state);
    }

    /// Give a ledger that cannot be read another name, so that the next scan starts a new one from
    /// the logs. Only the newest of these is kept. False when there was nothing to move.
    fn set_aside(&self) -> io::Result<bool> {
        let _alone = self.in_use.write().unwrap_or_else(PoisonError::into_inner);
        let name = format!(
            "{DAMAGED_PREFIX}{}",
            Local::now().format("%Y-%m-%d_%H-%M-%S")
        );
        let aside = self.file.with_file_name(&name);
        match retry_busy(|| std::fs::rename(&self.file, &aside)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            result => result?,
        }
        // Undoing the old file's last write in the new one would damage that too.
        db::remove_journal(&self.file)?;
        self.suspect.store(false, Ordering::Release);
        self.unreadable_scans.store(0, Ordering::Release);
        log::warn!("usage ledger: moved aside as {name}, starting a new one from the logs");
        let dir = self.file.parent().unwrap_or(Path::new("."));
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let old = entry.file_name();
            let old = old.to_string_lossy();
            if old.starts_with(DAMAGED_PREFIX) && old != name.as_str() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(true)
    }
}

/// Files with a mark that the reader did not ask for: they no longer exist. Not when it found no
/// files at all, which is a folder that is away for the moment rather than an empty one.
fn files_gone(
    marks: &HashMap<String, FileMark>,
    asked: &HashSet<String>,
    outcome: &ScanOutcome,
) -> Vec<String> {
    if outcome.files == 0 || asked.is_empty() {
        return Vec::new();
    }
    marks
        .keys()
        .filter(|f| !asked.contains(*f))
        .cloned()
        .collect()
}

/// A file that was read, waiting to be saved with others.
struct ReadFile {
    file: String,
    mark: FileMark,
    records: Vec<UsageRecord>,
}

/// Where a reader's records go. They are kept in memory until a batch is full; then their counts
/// and the marks of their files are saved in one transaction. So a crash at any point leaves every
/// file either not read or read and counted.
struct Sink<'a> {
    ledger: &'a Ledger,
    conn: &'a mut Connection,
    id: &'static str,
    row: &'a SourceRow,
    prices: Prices,
    now: i64,
    first_read: bool,
    /// Marks from earlier scans.
    known: usize,
    marks: HashMap<String, FileMark>,
    asked: RefCell<HashSet<String>>,
    /// Pushed since the last `done`.
    pending: Vec<UsageRecord>,
    ready: Vec<ReadFile>,
    ready_records: usize,
    saved_at: Instant,
    of: usize,
    wrote: bool,
    new_replies: usize,
    error: Option<DbError>,
    pause: fn() -> bool,
    /// When `pause` was last asked, and what it said.
    paused_at: Cell<Instant>,
    paused: Cell<bool>,
}

impl Sink<'_> {
    fn save(&mut self) {
        let batch = std::mem::take(&mut self.ready);
        self.ready_records = 0;
        self.saved_at = Instant::now();
        if batch.is_empty() || self.error.is_some() {
            return;
        }
        let saved = (|| {
            let mut writer = Writer::new(self.conn, self.prices, self.row, self.now)?;
            for read in &batch {
                for r in &read.records {
                    writer.count(r)?;
                }
                writer.save_mark(&read.file, &read.mark)?;
            }
            writer.finish()
        })();
        match saved {
            Ok(new_replies) => {
                self.wrote = true;
                self.new_replies += new_replies;
            }
            // Nothing of the batch was saved, marks included: it is read again next time.
            Err(e) => self.error = Some(e),
        }
    }

    fn show_progress(&self) {
        if self.first_read {
            let done = self.marks.len().max(self.known);
            let of = self.of.max(done);
            self.ledger.set_live(self.id, Live::Reading { done, of });
        }
    }
}

impl ScanSink for Sink<'_> {
    fn now_ms(&self) -> i64 {
        self.now
    }

    fn found(&mut self, files: usize) {
        self.of = files;
        self.show_progress();
    }

    fn mark(&self, file: &str) -> Option<FileMark> {
        self.asked.borrow_mut().insert(file.to_string());
        self.marks.get(file).cloned()
    }

    fn push(&mut self, record: UsageRecord) {
        self.pending.push(record);
    }

    fn done(&mut self, file: &str, mark: FileMark) {
        let records = std::mem::take(&mut self.pending);
        self.asked.borrow_mut().insert(file.to_string());
        if records.is_empty() && self.marks.get(file) == Some(&mark) {
            return;
        }
        self.marks.insert(file.to_string(), mark.clone());
        self.ready_records += records.len();
        self.ready.push(ReadFile {
            file: file.to_string(),
            mark,
            records,
        });
        self.show_progress();
        let batch = self.ledger.batch;
        if self.ready_records >= batch.records
            || self.ready.len() >= batch.files
            || self.saved_at.elapsed() >= batch.time
        {
            self.save();
        }
    }

    fn cancelled(&self) -> bool {
        if self.error.is_some() || self.ledger.signal.stopped() {
            return true;
        }
        if !self.paused.get() && self.paused_at.get().elapsed() >= PAUSE_CHECK {
            self.paused_at.set(Instant::now());
            self.paused.set((self.pause)());
        }
        self.paused.get()
    }
}
