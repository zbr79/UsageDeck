//! The long-term record: one small SQLite file in the app data folder.
//!
//! Read [`db`] for what is stored and how nothing is lost or counted twice, [`scan`] for how the
//! readers feed it, [`query`] for the reports.
//!
//! Every use opens the file and closes it again. Nothing holds it open in between, so it can be
//! copied, replaced or moved aside, and an idle app uses no memory for it.

mod db;
mod query;
mod scan;
mod text;

#[cfg(test)]
mod tests;

use super::price_list;
use super::report::{ReportQuery, UsageReport};
use super::sources::{self, LogSource};
use super::{Speed, UsageRecord};
use crate::claude_logs::now_ms;
use crate::pricing::{Price, Tokens};
use crate::view::ProviderKind;
use crate::win::idle::workstation_locked;
use db::{DbError, Writer};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

pub use text::{csv, highlights, tokens_text, usd_text, with_commas};

pub(crate) use db::{remove_journal, whole_copy};

pub const LEDGER_FILE: &str = "usage-ledger.db";
/// SQLite's undo log, there only while something is being written.
pub(crate) const LEDGER_JOURNAL: &str = "usage-ledger.db-journal";
/// A ledger that could not be read is kept under this name plus the time.
pub(crate) const DAMAGED_PREFIX: &str = "usage-ledger.db.damaged-";

const SCAN_EVERY: Duration = Duration::from_secs(5 * 60);
/// While the Usage page is open.
const SCAN_WATCHED: Duration = Duration::from_secs(30);
/// How soon to look again whether the workstation is still locked.
const LOCKED_RETRY: Duration = Duration::from_secs(60);
/// A file that cannot be opened this many scans in a row is not just busy.
const UNREADABLE_SCANS: u32 = 3;
/// Records of [`Ledger::add`] kept in memory while the file cannot be written.
const MAX_WAITING: usize = 50_000;
/// The "source" of records without a file.
const ADDED: &str = "added";

/// Where prices come from. Tests use fixed ones.
#[derive(Clone, Copy)]
struct Prices {
    tier: fn(ProviderKind, &str, &Tokens) -> u8,
    price: fn(ProviderKind, &str, Speed, u8) -> Option<Price>,
}

impl Default for Prices {
    fn default() -> Self {
        Self {
            tier: price_list::tier_for,
            price: price_list::price_of_tier,
        }
    }
}

/// Files are saved together until one of these is reached: thousands of small files in a handful
/// of transactions, and numbers that grow on the page while a long first read is running.
#[derive(Clone, Copy)]
struct Batch {
    records: usize,
    files: usize,
    time: Duration,
}

impl Default for Batch {
    fn default() -> Self {
        Self {
            records: 20_000,
            files: 1_000,
            time: Duration::from_secs(2),
        }
    }
}

/// What the last scan of this process found, by source id.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Live {
    NotFound,
    /// Files read and files in all, while the first read is running.
    Reading {
        done: usize,
        of: usize,
    },
    /// Complete at this time (ms epoch).
    Done(i64),
    /// The reader crashed at this time. What it finished before that is counted.
    Crashed(i64),
}

pub struct Ledger {
    file: PathBuf,
    sources: Vec<Box<dyn LogSource>>,
    prices: Prices,
    batch: Batch,
    /// True while the background thread must leave the disk alone.
    locked: fn() -> bool,
    live: Mutex<HashMap<&'static str, Live>>,
    /// Records of [`Ledger::add`] that could not be saved yet.
    waiting: Mutex<Vec<UsageRecord>>,
    /// Held during a scan, so that there is only one at a time.
    scanning: Mutex<()>,
    /// Shared by everything that has the file open, taken alone to move it aside.
    in_use: RwLock<()>,
    /// A read found damage; the next scan looks at the whole file.
    suspect: AtomicBool,
    unreadable_scans: AtomicU32,
    /// The last problem that was logged, so that each is logged once.
    logged: Mutex<String>,
    started: AtomicBool,
    signal: Arc<Signal>,
}

impl Drop for Ledger {
    fn drop(&mut self) {
        self.signal.set(|s| s.stop = true);
    }
}

/// The one ledger of this process, for `dir` (the app data folder). The strip and the Settings
/// window share it.
pub fn shared(dir: &Path) -> Arc<Ledger> {
    static LEDGERS: Mutex<Vec<(PathBuf, Arc<Ledger>)>> = Mutex::new(Vec::new());
    let mut ledgers = lock(&LEDGERS);
    if let Some((_, ledger)) = ledgers.iter().find(|(d, _)| d == dir) {
        return ledger.clone();
    }
    let ledger = Arc::new(Ledger::new(dir, sources::all()));
    ledgers.push((dir.to_path_buf(), ledger.clone()));
    ledger
}

/// Read every tool's logs now and then every few minutes, on one background thread for the life of
/// the app. Calling it again does nothing.
pub fn start(ledger: &Arc<Ledger>) {
    if ledger.started.swap(true, Ordering::AcqRel) {
        return;
    }
    let weak = Arc::downgrade(ledger);
    let signal = ledger.signal.clone();
    let spawned = std::thread::Builder::new()
        .name("usage-ledger".into())
        .spawn(move || {
            lower_priority();
            loop {
                let Some(ledger) = weak.upgrade() else { break };
                let wait = if (ledger.locked)() {
                    Some(LOCKED_RETRY)
                } else {
                    ledger.scan_at(now_ms(), ledger.locked);
                    None
                };
                drop(ledger);
                if !signal.wait(wait) {
                    break;
                }
            }
        });
    if let Err(e) = spawned {
        log::warn!("usage ledger: scan thread not started: {e}");
    }
}

/// Background mode: the lowest priority for the processor, the disk and memory alike.
fn lower_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    };
    // SAFETY: changes only the calling thread, through its pseudo handle.
    if let Err(e) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) } {
        log::info!("usage ledger: scanning at normal priority: {e}");
    }
}

impl Ledger {
    fn new(dir: &Path, sources: Vec<Box<dyn LogSource>>) -> Self {
        Self {
            file: dir.join(LEDGER_FILE),
            sources,
            prices: Prices::default(),
            batch: Batch::default(),
            locked: workstation_locked,
            live: Mutex::default(),
            waiting: Mutex::default(),
            scanning: Mutex::default(),
            in_use: RwLock::default(),
            suspect: AtomicBool::new(false),
            unreadable_scans: AtomicU32::new(0),
            logged: Mutex::default(),
            started: AtomicBool::new(false),
            signal: Arc::default(),
        }
    }

    /// Add records that do not come from a log file (Cursor's usage events). A record whose key is
    /// already in the ledger is not counted again. Writes to the disk: call it off the UI thread.
    pub fn add(&self, records: Vec<UsageRecord>) {
        self.add_at(records, now_ms());
    }

    fn add_at(&self, records: Vec<UsageRecord>, now: i64) {
        if records.is_empty() {
            self.set_live(ADDED, Live::Done(now));
            return;
        }
        if let Err(e) = self.save_added(&records, now) {
            self.log_once(&e);
            // A newer version's file stays as it is, so there is nothing to wait for.
            if !matches!(e, DbError::Newer(_)) {
                let mut waiting = lock(&self.waiting);
                let room = MAX_WAITING.saturating_sub(waiting.len());
                waiting.extend(records.into_iter().take(room));
            }
        }
    }

    fn save_added(&self, records: &[UsageRecord], now: i64) -> Result<(), DbError> {
        let _open = self.in_use.read().unwrap_or_else(PoisonError::into_inner);
        let mut conn = db::open_or_create(&self.file)?;
        self.count_added(&mut conn, records, now)
    }

    fn count_added(
        &self,
        conn: &mut rusqlite::Connection,
        records: &[UsageRecord],
        now: i64,
    ) -> Result<(), DbError> {
        let mut source = db::begin_source(conn, ADDED, 0)?;
        let mut writer = Writer::new(conn, self.prices, &source, now)?;
        for r in records {
            writer.count(r)?;
        }
        let new_replies = writer.finish()?;
        source.first_read_at = source.first_read_at.or(Some(now));
        source.read_at = Some(now);
        db::finish_source(conn, &source, &[], new_replies > 0)?;
        self.set_live(ADDED, Live::Done(now));
        db::prune(conn, &source, db::KEEP_ADDED_KEYS_DAYS, now)
    }

    /// Whether someone is looking at the numbers: scans more often, and at once when it starts.
    pub fn set_watched(&self, watched: bool) {
        self.signal.set(|s| {
            s.kick |= watched && !s.watched;
            s.watched = watched;
        });
    }

    /// Read what is new in every tool's logs on this thread. False when the ledger cannot be used.
    /// The background thread does this by itself; this is for the command line.
    pub fn scan_now(&self) -> bool {
        self.scan_at(now_ms(), || false)
    }

    /// Work out a report. Reads the ledger only, so it is quick enough for a click, but call it off
    /// the UI thread. None when the ledger cannot be read right now, or never by this version.
    pub fn report(&self, query: &ReportQuery, now_ms: i64) -> Option<UsageReport> {
        self.read(|| query::report(self, &query::LocalZone, query, now_ms))
    }

    /// Run a read, and see to it that damage it finds is looked at.
    fn read<T>(&self, work: impl FnOnce() -> Result<T, DbError>) -> Option<T> {
        let result = {
            let _open = self.in_use.read().unwrap_or_else(PoisonError::into_inner);
            work()
        };
        match result {
            Ok(value) => Some(value),
            Err(e) => {
                self.log_once(&e);
                if matches!(e, DbError::Damaged(_)) {
                    self.suspect.store(true, Ordering::Release);
                    self.signal.set(|s| s.kick = true);
                }
                None
            }
        }
    }

    fn log_once(&self, e: &DbError) {
        let text = e.to_string();
        let mut logged = lock(&self.logged);
        if *logged != text {
            log::warn!("usage ledger: cannot be used: {text}");
            *logged = text;
        }
    }
}

fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the rest of the app tells the scan thread.
#[derive(Default)]
struct Signal {
    state: Mutex<SignalState>,
    changed: Condvar,
}

#[derive(Default)]
struct SignalState {
    watched: bool,
    /// Scan now.
    kick: bool,
    stop: bool,
}

impl Signal {
    fn set(&self, change: impl FnOnce(&mut SignalState)) {
        change(&mut lock(&self.state));
        self.changed.notify_all();
    }

    fn stopped(&self) -> bool {
        lock(&self.state).stop
    }

    /// Wait until the next scan is due, or for `fixed`. False when the ledger is gone.
    fn wait(&self, fixed: Option<Duration>) -> bool {
        let since = Instant::now();
        let mut state = lock(&self.state);
        loop {
            if state.stop {
                return false;
            }
            let wait = fixed.unwrap_or(if state.watched {
                SCAN_WATCHED
            } else {
                SCAN_EVERY
            });
            let left = wait.saturating_sub(since.elapsed());
            if state.kick || left.is_zero() {
                state.kick = false;
                return true;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}
