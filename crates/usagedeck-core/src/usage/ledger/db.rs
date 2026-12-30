//! The ledger's file: its tables, and every statement that reads or writes them.
//!
//! Counts live in 15-minute buckets (`bucket`), which fits every time zone in use. What else tells
//! two buckets of the same quarter hour apart (tool, model, speed, price tier, project) is one row
//! in `combo`, so a bucket itself is a handful of small numbers.
//!
//! `seen` holds, for every reply that may still come again, where it was counted and with what.
//! That makes counting a reply again harmless: only what grew is added.

use super::Prices;
use crate::history::{DAY_MS, HOUR_MS, MINUTE_MS};
use crate::pricing::Tokens;
use crate::usage::sources::FileMark;
use crate::usage::{stable_hash, Speed, UsageRecord, STACK_ORDER};
use crate::view::ProviderKind;
use rusqlite::{params, Connection, ErrorCode, OpenFlags, OptionalExtension, Transaction};
use rusqlite::{Row, TransactionBehavior};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

/// Raised when the tables change. A file with a higher number is left alone.
const SCHEMA_VERSION: i64 = 1;

pub const SLOT_MS: i64 = 15 * MINUTE_MS;
const DAY_SLOTS: i64 = DAY_MS / SLOT_MS;
/// Buckets are kept for 26 months: a year, the year before it to compare with, and some room.
const KEEP_BUCKET_SLOTS: i64 = 800 * DAY_SLOTS;
/// How long a reply from a log can come again: resumed sessions copy old lines.
pub const KEEP_LOG_KEYS_DAYS: i64 = 60;
/// Records without a file can be fetched again much further back, and there are few of them.
pub const KEEP_ADDED_KEYS_DAYS: i64 = 400;
/// A clock that is a little ahead is normal, more than this is not.
const FUTURE_MS: i64 = HOUR_MS;
/// No single reply has this many tokens of one kind. It also keeps every sum far from overflowing.
const MAX_TOKENS: u64 = 1_000_000_000;
const MAX_USD: f64 = 1_000_000.0;
/// A longer model id is not a model id.
const MAX_MODEL_LEN: usize = 100;
const MAX_NAME_CHARS: usize = 200;
/// The app, `--usage-report` and a backup can use the file at the same time.
const BUSY: Duration = Duration::from_secs(5);

const TABLES: [&str; 8] = [
    "bucket",
    "bucket_session",
    "combo",
    "mark",
    "project",
    "seen",
    "session",
    "source",
];

const SCHEMA: &str = "
CREATE TABLE source (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    version INTEGER NOT NULL,
    first_read_at INTEGER,
    read_at INTEGER,
    files INTEGER NOT NULL DEFAULT 0,
    unreadable INTEGER NOT NULL DEFAULT 0,
    pruned_slot INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE mark (
    source INTEGER NOT NULL,
    file TEXT NOT NULL,
    offset INTEGER NOT NULL,
    len INTEGER NOT NULL,
    created INTEGER NOT NULL,
    modified INTEGER NOT NULL,
    state TEXT,
    PRIMARY KEY (source, file)
) WITHOUT ROWID;
CREATE TABLE project (
    id INTEGER PRIMARY KEY,
    key INTEGER NOT NULL UNIQUE,
    name TEXT NOT NULL
);
CREATE TABLE session (
    id INTEGER PRIMARY KEY,
    key INTEGER NOT NULL UNIQUE
);
CREATE TABLE combo (
    id INTEGER PRIMARY KEY,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    price_model TEXT NOT NULL,
    speed INTEGER NOT NULL,
    tier INTEGER NOT NULL,
    project INTEGER NOT NULL,
    reported INTEGER NOT NULL,
    first_slot INTEGER NOT NULL,
    UNIQUE (provider, model, price_model, speed, tier, project, reported)
);
CREATE TABLE bucket (
    slot INTEGER NOT NULL,
    combo INTEGER NOT NULL,
    input INTEGER NOT NULL,
    output INTEGER NOT NULL,
    cache_read INTEGER NOT NULL,
    cache_write_5m INTEGER NOT NULL,
    cache_write_1h INTEGER NOT NULL,
    reasoning INTEGER NOT NULL,
    nano_usd INTEGER NOT NULL,
    replies INTEGER NOT NULL,
    PRIMARY KEY (slot, combo)
) WITHOUT ROWID;
CREATE TABLE bucket_session (
    slot INTEGER NOT NULL,
    combo INTEGER NOT NULL,
    session INTEGER NOT NULL,
    PRIMARY KEY (slot, combo, session)
) WITHOUT ROWID;
CREATE TABLE seen (
    key INTEGER PRIMARY KEY,
    slot INTEGER NOT NULL,
    combo INTEGER NOT NULL,
    source INTEGER NOT NULL,
    version INTEGER NOT NULL,
    input INTEGER NOT NULL,
    output INTEGER NOT NULL,
    cache_read INTEGER NOT NULL,
    cache_write_5m INTEGER NOT NULL,
    cache_write_1h INTEGER NOT NULL,
    reasoning INTEGER NOT NULL,
    nano_usd INTEGER NOT NULL
);
";

// ---- errors ------------------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("it was written by a newer version of the app (format {0})")]
    Newer(i64),
    #[error("it is damaged ({0})")]
    Damaged(String),
    // Only SQLite's own words for the code: the rest of the message can name the user's folder.
    #[error("{}", code_text(.0))]
    Sql(rusqlite::Error),
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
}

fn code_text(e: &rusqlite::Error) -> String {
    match e {
        rusqlite::Error::SqliteFailure(code, _) => code.to_string(),
        other => other.to_string(),
    }
}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        let damaged = match &e {
            rusqlite::Error::SqliteFailure(code, _) => matches!(
                code.code,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase
            ),
            rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::IntegralValueOutOfRange(..) => true,
            _ => false,
        };
        if damaged {
            Self::Damaged(code_text(&e))
        } else {
            Self::Sql(e)
        }
    }
}

impl DbError {
    fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Sql(e) => e.sqlite_error_code(),
            _ => None,
        }
    }

    /// The file cannot be opened or read at all. That can pass (a virus scanner, a full disk), so
    /// it only counts as lost when it stays that way.
    pub fn is_unreadable(&self) -> bool {
        matches!(
            self.code(),
            Some(
                ErrorCode::CannotOpen
                    | ErrorCode::PermissionDenied
                    | ErrorCode::ReadOnly
                    | ErrorCode::SystemIoFailure
            )
        )
    }
}

// ---- opening -----------------------------------------------------------------------------------

/// Open the ledger for a scan, creating it when it is not there.
pub fn open_or_create(file: &Path) -> Result<Connection, DbError> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut conn = connect(file, OpenFlags::SQLITE_OPEN_CREATE)?;
    // Room for the tables a scan jumps around in.
    conn.pragma_update(None, "cache_size", -16_000)?;
    if format_of(&conn)? == 0 {
        // Asked again once writing is ours alone: another process may be doing the same.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if format_of(&tx)? == 0 {
            if tables(&tx)? != 0 {
                return Err(DbError::Damaged("no format number".into()));
            }
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        tx.commit()?;
    }
    check_tables(&conn)?;
    Ok(conn)
}

/// Open the ledger to read it. None when there is nothing in it yet.
pub fn open_to_read(file: &Path) -> Result<Option<Connection>, DbError> {
    if !file.try_exists()? {
        return Ok(None);
    }
    // Not read-only: after a crash the first one to open the file has to put it right.
    let conn = connect(file, OpenFlags::empty())?;
    if format_of(&conn)? == 0 && tables(&conn)? == 0 {
        return Ok(None);
    }
    check_tables(&conn)?;
    Ok(Some(conn))
}

fn connect(file: &Path, extra: OpenFlags) -> Result<Connection, DbError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | extra;
    let conn = Connection::open_with_flags(file, flags)?;
    conn.busy_timeout(BUSY)?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    // Nothing is written before the commit, so readers are only kept out for that moment.
    conn.pragma_update(None, "cache_spill", false)?;
    Ok(conn)
}

fn format_of(conn: &Connection) -> Result<i64, DbError> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(DbError::Newer(version));
    }
    Ok(version)
}

fn tables(conn: &Connection) -> Result<usize, DbError> {
    let mut found = conn.prepare("SELECT name FROM sqlite_schema WHERE type = 'table'")?;
    let names = found.query_map([], |r| r.get::<_, String>(0))?;
    let names = names.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names
        .iter()
        .filter(|n| TABLES.contains(&n.as_str()))
        .count())
}

fn check_tables(conn: &Connection) -> Result<(), DbError> {
    if tables(conn)? == TABLES.len() {
        Ok(())
    } else {
        Err(DbError::Damaged("tables are missing".into()))
    }
}

/// Look at every page. For when a read failed: a scan does not touch them all.
pub fn check_pages(conn: &Connection) -> Result<(), DbError> {
    let verdict: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if verdict == "ok" {
        Ok(())
    } else {
        Err(DbError::Damaged("its pages do not fit together".into()))
    }
}

/// The bytes of the ledger as of one moment, for a backup. Writers of this and every other process
/// wait until they are read, and a write that a crash cut short is undone first. A damaged file is
/// copied as it is. `Err` when no such moment could be had.
pub fn whole_copy(file: &Path) -> Result<Option<Vec<u8>>, DbError> {
    if !file.try_exists()? {
        return Ok(None);
    }
    let read = || crate::backup::retry_busy(|| std::fs::read(file));
    let held = connect(file, OpenFlags::empty()).and_then(|conn| {
        conn.execute_batch("BEGIN")?;
        // The first read takes the lock, and the open transaction keeps it.
        conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
            r.get::<_, i64>(0)
        })?;
        Ok(conn)
    });
    match held {
        Ok(_conn) => Ok(Some(read()?)),
        Err(DbError::Damaged(_)) => Ok(Some(read()?)),
        Err(e) => Err(e),
    }
}

/// Delete the undo log next to `ledger`. Must happen before another file takes the ledger's place:
/// SQLite would undo the old file's last write in the new one.
pub fn remove_journal(ledger: &Path) -> std::io::Result<()> {
    let journal = ledger.with_file_name(super::LEDGER_JOURNAL);
    match crate::backup::retry_busy(|| std::fs::remove_file(&journal)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ---- counts ------------------------------------------------------------------------------------

/// What was counted in one place: input, output, cache read, 5-minute and 1-hour cache writes,
/// thinking, billionths of a dollar the tool reported, replies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts(pub [i64; 8]);

const REASONING: usize = 5;
const NANO_USD: usize = 6;
const REPLIES: usize = 7;

impl Counts {
    /// The counts of a record, or None when they make no sense or there is nothing to count.
    fn of(r: &UsageRecord) -> Option<Self> {
        let t = &r.tokens;
        let reasoning = r.reasoning.min(t.output);
        let kinds = [
            t.input,
            t.output,
            t.cache_read,
            t.cache_write_5m,
            t.cache_write_1h,
        ];
        let usd = r.reported_usd.unwrap_or(0.0);
        if kinds.iter().any(|n| *n > MAX_TOKENS) || !(0.0..=MAX_USD).contains(&usd) {
            return None;
        }
        let nano_usd = (usd * 1e9).round() as i64;
        if t.is_empty() && nano_usd == 0 {
            return None;
        }
        let [input, output, read, write_5m, write_1h] = kinds.map(|n| n as i64);
        Some(Self([
            input,
            output,
            read,
            write_5m,
            write_1h,
            reasoning as i64,
            nano_usd,
            1,
        ]))
    }

    /// Read from the columns starting at `first`, in the order of the tables.
    fn from_row(row: &Row<'_>, first: usize, with_replies: bool) -> rusqlite::Result<Self> {
        let mut counts = Self::default();
        for (i, n) in counts.0.iter_mut().enumerate() {
            *n = if i == REPLIES && !with_replies {
                1
            } else {
                row.get::<_, i64>(first + i)?.max(0)
            };
        }
        Ok(counts)
    }

    fn zip(mut self, other: &Self, f: impl Fn(i64, i64) -> i64) -> Self {
        for (a, b) in self.0.iter_mut().zip(other.0) {
            *a = f(*a, b);
        }
        self
    }

    pub fn add(&mut self, other: &Self) {
        *self = self.zip(other, i64::saturating_add);
    }

    fn subtract(&mut self, other: &Self) {
        *self = self.zip(other, i64::saturating_sub);
    }

    pub fn tokens(&self) -> Tokens {
        let n = |i: usize| self.0[i].max(0) as u64;
        Tokens {
            input: n(0),
            output: n(1),
            cache_read: n(2),
            cache_write_5m: n(3),
            cache_write_1h: n(4),
        }
    }

    pub fn reasoning(&self) -> u64 {
        self.0[REASONING].max(0) as u64
    }

    pub fn reported_usd(&self) -> f64 {
        self.0[NANO_USD] as f64 / 1e9
    }

    pub fn replies(&self) -> u64 {
        self.0[REPLIES].max(0) as u64
    }
}

/// Everything besides the time that keeps two buckets apart.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Combo {
    pub provider: ProviderKind,
    pub model: String,
    /// Empty when `model` is what to look up in the price list.
    pub price_model: String,
    pub speed: Speed,
    pub tier: u8,
    /// Row in `project`, 0 for none.
    pub project: i64,
    /// The tool reported dollars, so the price list is not asked.
    pub reported: bool,
}

impl Combo {
    pub fn priced_as(&self) -> &str {
        if self.price_model.is_empty() {
            &self.model
        } else {
            &self.price_model
        }
    }
}

const COMBO_COLUMNS: &str = "provider, model, price_model, speed, tier, project, reported";

/// None for a tool this version does not know.
fn combo_from_row(row: &Row<'_>, first: usize) -> rusqlite::Result<Option<Combo>> {
    let provider: String = row.get(first)?;
    let known = STACK_ORDER.iter().find(|p| p.key_prefix() == provider);
    let Some(provider) = known.copied() else {
        return Ok(None);
    };
    Ok(Some(Combo {
        provider,
        model: row.get(first + 1)?,
        price_model: row.get(first + 2)?,
        speed: match row.get::<_, i64>(first + 3)? {
            1 => Speed::Fast,
            _ => Speed::Standard,
        },
        tier: row.get(first + 4)?,
        project: row.get(first + 5)?,
        reported: row.get(first + 6)?,
    }))
}

pub fn slot_of(ms: i64) -> i64 {
    ms.div_euclid(SLOT_MS)
}

// ---- sources and marks -------------------------------------------------------------------------

/// One row of `source`.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceRow {
    pub id: i64,
    pub version: i64,
    /// When all of it was read for the first time (ms epoch).
    pub first_read_at: Option<i64>,
    pub read_at: Option<i64>,
    pub files: usize,
    pub unreadable: usize,
    /// Keys of replies before this slot were dropped: an unknown reply from back then may well
    /// have been counted already.
    pub pruned_slot: i64,
}

pub fn source(conn: &Connection, name: &str) -> Result<Option<SourceRow>, DbError> {
    let row = conn
        .prepare_cached(
            "SELECT id, version, first_read_at, read_at, files, unreadable, pruned_slot
             FROM source WHERE name = ?",
        )?
        .query_row([name], |r| {
            Ok(SourceRow {
                id: r.get(0)?,
                version: r.get(1)?,
                first_read_at: r.get(2)?,
                read_at: r.get(3)?,
                files: r.get::<_, i64>(4)?.max(0) as usize,
                unreadable: r.get::<_, i64>(5)?.max(0) as usize,
                pruned_slot: r.get(6)?,
            })
        })
        .optional()?;
    Ok(row)
}

/// The row of a source that is about to be read with `version` of its reader.
///
/// A higher version than last time forgets how far the files were read, so that all of them are
/// read again. Nothing is taken out here: each reply that turns up again replaces what the old
/// version counted for it ([`Writer::count`]), and one that is in no file any more stays.
pub fn begin_source(conn: &mut Connection, name: &str, version: u32) -> Result<SourceRow, DbError> {
    let version = i64::from(version);
    if let Some(row) = source(conn, name)?.filter(|r| r.version == version) {
        return Ok(row);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(old) = source(&tx, name)? {
        if old.version < version {
            tx.execute("DELETE FROM mark WHERE source = ?", [old.id])?;
        }
        tx.execute(
            "UPDATE source SET version = ? WHERE id = ?",
            [version, old.id],
        )?;
    } else {
        tx.execute(
            "INSERT INTO source (name, version) VALUES (?, ?)",
            params![name, version],
        )?;
    }
    let row = source(&tx, name)?.ok_or_else(|| DbError::Damaged("a source is missing".into()))?;
    tx.commit()?;
    Ok(row)
}

pub fn marks(conn: &Connection, source: i64) -> Result<HashMap<String, FileMark>, DbError> {
    let mut found = conn
        .prepare("SELECT file, offset, len, created, modified, state FROM mark WHERE source = ?")?;
    let rows = found.query_map([source], |r| {
        Ok((
            r.get(0)?,
            FileMark {
                offset: r.get::<_, i64>(1)? as u64,
                len: r.get::<_, i64>(2)? as u64,
                created: r.get(3)?,
                modified: r.get(4)?,
                state: r.get(5)?,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Save how a complete read of a source ended. Without anything new it writes nothing, so an idle
/// PC stays idle.
pub fn finish_source(
    conn: &mut Connection,
    row: &SourceRow,
    gone: &[String],
    wrote: bool,
) -> Result<(), DbError> {
    let saved: Option<(Option<i64>, i64, i64)> = conn
        .prepare_cached("SELECT first_read_at, files, unreadable FROM source WHERE id = ?")?
        .query_row([row.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let now = (row.first_read_at, row.files as i64, row.unreadable as i64);
    if !wrote && gone.is_empty() && saved == Some(now) {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE source SET first_read_at = ?, read_at = ?, files = ?, unreadable = ? WHERE id = ?",
        params![now.0, row.read_at, now.1, now.2, row.id],
    )?;
    {
        let mut delete = tx.prepare("DELETE FROM mark WHERE source = ? AND file = ?")?;
        for file in gone {
            delete.execute(params![row.id, file])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Once a day: drop the keys of replies that no longer come again, and buckets past their time.
/// Counted back from the newest usage, so neither a long break nor a clock that is years ahead
/// empties the ledger.
pub fn prune(
    conn: &mut Connection,
    source: &SourceRow,
    keep_keys_days: i64,
    now: i64,
) -> Result<(), DbError> {
    let newest: Option<i64> = conn.query_row("SELECT max(slot) FROM bucket", [], |r| r.get(0))?;
    let Some(newest) = newest.map(|n| n.min(slot_of(now))) else {
        return Ok(());
    };
    let keys_from = newest - keep_keys_days * DAY_SLOTS;
    if keys_from < source.pruned_slot + DAY_SLOTS {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM seen WHERE source = ? AND slot < ?",
        [source.id, keys_from],
    )?;
    tx.execute(
        "UPDATE source SET pruned_slot = max(pruned_slot, ?) WHERE id = ?",
        [keys_from, source.id],
    )?;
    let buckets_from = newest - KEEP_BUCKET_SLOTS;
    let dropped = tx.execute("DELETE FROM bucket WHERE slot < ?", [buckets_from])?;
    if dropped > 0 {
        tx.execute("DELETE FROM bucket_session WHERE slot < ?", [buckets_from])?;
        tx.execute_batch(
            "DELETE FROM combo WHERE id NOT IN (SELECT combo FROM bucket);
             DELETE FROM project WHERE id NOT IN (SELECT project FROM combo);
             DELETE FROM session WHERE id NOT IN (SELECT session FROM bucket_session);",
        )?;
        tx.execute(
            "UPDATE combo SET first_slot = ?1 WHERE first_slot < ?1",
            [buckets_from],
        )?;
    }
    tx.commit()?;
    Ok(())
}

// ---- counting ----------------------------------------------------------------------------------

/// A reply that was counted before.
struct Seen {
    slot: i64,
    combo: i64,
    source: i64,
    version: i64,
    counts: Counts,
}

/// Counts records within one transaction. The buckets are added up in memory and written by
/// [`Writer::finish`]; only the keys go to the database at once, for the next record to find.
pub struct Writer<'c> {
    tx: Transaction<'c>,
    prices: Prices,
    source: &'c SourceRow,
    now: i64,
    combo_ids: HashMap<Combo, i64>,
    combos: HashMap<i64, Option<Combo>>,
    projects: HashMap<u64, i64>,
    sessions: HashMap<u64, i64>,
    changes: BTreeMap<(i64, i64), Counts>,
    bucket_sessions: BTreeSet<(i64, i64, i64)>,
    /// Replies counted for the first time.
    pub new_replies: usize,
}

impl<'c> Writer<'c> {
    pub fn new(
        conn: &'c mut Connection,
        prices: Prices,
        source: &'c SourceRow,
        now: i64,
    ) -> Result<Self, DbError> {
        Ok(Self {
            // Write access from the start: what is looked up below must still be true at the end.
            tx: conn.transaction_with_behavior(TransactionBehavior::Immediate)?,
            prices,
            source,
            now,
            combo_ids: HashMap::new(),
            combos: HashMap::new(),
            projects: HashMap::new(),
            sessions: HashMap::new(),
            changes: BTreeMap::new(),
            bucket_sessions: BTreeSet::new(),
            new_replies: 0,
        })
    }

    pub fn count(&mut self, r: &UsageRecord) -> Result<(), DbError> {
        let sane_time = r.t <= self.now.saturating_add(FUTURE_MS)
            && slot_of(r.t) >= slot_of(self.now) - KEEP_BUCKET_SLOTS;
        let model = r.model.trim();
        let Some(counts) = Counts::of(r).filter(|_| sane_time && is_model_id(model)) else {
            return Ok(());
        };
        let key = r.key.unwrap_or_else(|| key_of(r)) as i64;
        let version = self.source.version;
        let old = self.seen(key)?;

        // The same reply once more. The largest count of each kind wins, and it stays where it
        // was counted first.
        if let Some(old) = old
            .as_ref()
            .filter(|o| o.source != self.source.id || o.version >= version)
        {
            let Some(mut combo) = self.combo(old.combo)? else {
                return Ok(());
            };
            let counts = counts.zip(&old.counts, i64::max);
            let reported = combo.reported || r.reported_usd.is_some();
            if counts == old.counts && reported == combo.reported {
                return Ok(());
            }
            combo.reported = reported;
            combo.tier = self.tier(&combo, &counts);
            let combo = self.combo_id(&combo, old.slot)?;
            if combo != old.combo {
                self.add_session(old.slot, combo, r.session)?;
            }
            self.change(old.slot, old.combo, |c| c.subtract(&old.counts));
            self.change(old.slot, combo, |c| c.add(&counts));
            let version = if old.source == self.source.id {
                version
            } else {
                old.version
            };
            return self.remember(
                key,
                &Seen {
                    combo,
                    counts,
                    version,
                    ..*old
                },
            );
        }

        let slot = slot_of(r.t);
        if old.is_none() && slot < self.source.pruned_slot {
            return Ok(());
        }
        let price_model = r.price_model.as_deref().map_or("", str::trim);
        let mut combo = Combo {
            provider: r.provider,
            model: model.to_string(),
            price_model: match price_model {
                p if p == model || !is_model_id(p) => String::new(),
                p => p.to_string(),
            },
            speed: r.speed,
            tier: 0,
            project: match &r.project {
                Some(p) => self.project(p.key, &p.name)?,
                None => 0,
            },
            reported: r.reported_usd.is_some(),
        };
        combo.tier = self.tier(&combo, &counts);
        let combo = self.combo_id(&combo, slot)?;
        // Counted by an older version of the reader: what it says now replaces all of that.
        match &old {
            Some(old) => self.change(old.slot, old.combo, |c| c.subtract(&old.counts)),
            None => self.new_replies += 1,
        }
        self.change(slot, combo, |c| c.add(&counts));
        self.add_session(slot, combo, r.session)?;
        self.remember(
            key,
            &Seen {
                slot,
                combo,
                source: self.source.id,
                version,
                counts,
            },
        )
    }

    pub fn save_mark(&mut self, file: &str, mark: &FileMark) -> Result<(), DbError> {
        self.tx
            .prepare_cached("INSERT OR REPLACE INTO mark VALUES (?, ?, ?, ?, ?, ?, ?)")?
            .execute(params![
                self.source.id,
                file,
                mark.offset as i64,
                mark.len as i64,
                mark.created,
                mark.modified,
                mark.state,
            ])?;
        Ok(())
    }

    /// Write the buckets and commit. Dropping the writer without this undoes everything.
    pub fn finish(self) -> Result<usize, DbError> {
        {
            let mut session = self
                .tx
                .prepare_cached("INSERT OR IGNORE INTO bucket_session VALUES (?, ?, ?)")?;
            for (slot, combo, id) in &self.bucket_sessions {
                session.execute([slot, combo, id])?;
            }
            let mut add = self.tx.prepare_cached(
                "INSERT INTO bucket VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (slot, combo) DO UPDATE SET
                    input = input + excluded.input,
                    output = output + excluded.output,
                    cache_read = cache_read + excluded.cache_read,
                    cache_write_5m = cache_write_5m + excluded.cache_write_5m,
                    cache_write_1h = cache_write_1h + excluded.cache_write_1h,
                    reasoning = reasoning + excluded.reasoning,
                    nano_usd = nano_usd + excluded.nano_usd,
                    replies = replies + excluded.replies",
            )?;
            let mut empty = self.tx.prepare_cached(
                "DELETE FROM bucket WHERE slot = ? AND combo = ? AND replies <= 0",
            )?;
            let mut no_sessions = self
                .tx
                .prepare_cached("DELETE FROM bucket_session WHERE slot = ? AND combo = ?")?;
            for ((slot, combo), counts) in &self.changes {
                if *counts == Counts::default() {
                    continue;
                }
                let c = counts.0;
                add.execute([
                    *slot, *combo, c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7],
                ])?;
                // Its last reply moved elsewhere.
                if c[REPLIES] < 0 && empty.execute([slot, combo])? > 0 {
                    no_sessions.execute([slot, combo])?;
                }
            }
        }
        let new_replies = self.new_replies;
        self.tx.commit()?;
        Ok(new_replies)
    }

    fn change(&mut self, slot: i64, combo: i64, f: impl FnOnce(&mut Counts)) {
        f(self.changes.entry((slot, combo)).or_default());
    }

    fn tier(&self, combo: &Combo, counts: &Counts) -> u8 {
        (self.prices.tier)(combo.provider, combo.priced_as(), &counts.tokens())
    }

    fn seen(&self, key: i64) -> Result<Option<Seen>, DbError> {
        let found = self
            .tx
            .prepare_cached(
                "SELECT slot, combo, source, version, input, output, cache_read, cache_write_5m,
                        cache_write_1h, reasoning, nano_usd
                 FROM seen WHERE key = ?",
            )?
            .query_row([key], |r| {
                Ok(Seen {
                    slot: r.get(0)?,
                    combo: r.get(1)?,
                    source: r.get(2)?,
                    version: r.get(3)?,
                    counts: Counts::from_row(r, 4, false)?,
                })
            })
            .optional()?;
        Ok(found)
    }

    fn remember(&self, key: i64, s: &Seen) -> Result<(), DbError> {
        let c = s.counts.0;
        self.tx
            .prepare_cached(
                "INSERT OR REPLACE INTO seen VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )?
            .execute([
                key, s.slot, s.combo, s.source, s.version, c[0], c[1], c[2], c[3], c[4], c[5], c[6],
            ])?;
        Ok(())
    }

    fn combo(&mut self, id: i64) -> Result<Option<Combo>, DbError> {
        if let Some(known) = self.combos.get(&id) {
            return Ok(known.clone());
        }
        let sql = format!("SELECT {COMBO_COLUMNS} FROM combo WHERE id = ?");
        let found = self
            .tx
            .prepare_cached(&sql)?
            .query_row([id], |r| combo_from_row(r, 0))
            .optional()?
            .flatten();
        self.combos.insert(id, found.clone());
        Ok(found)
    }

    /// The row of `combo`, which is about to get a reply at `slot`.
    fn combo_id(&mut self, combo: &Combo, slot: i64) -> Result<i64, DbError> {
        let id = match self.combo_ids.get(combo) {
            Some(id) => *id,
            None => {
                let id = self
                    .tx
                    .prepare_cached(
                        "INSERT INTO combo (provider, model, price_model, speed, tier, project,
                                            reported, first_slot)
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
                         ON CONFLICT DO UPDATE SET first_slot = first_slot
                         RETURNING id",
                    )?
                    .query_row(
                        params![
                            combo.provider.key_prefix(),
                            combo.model,
                            combo.price_model,
                            i64::from(combo.speed == Speed::Fast),
                            combo.tier,
                            combo.project,
                            combo.reported,
                            slot,
                        ],
                        |r| r.get(0),
                    )?;
                self.combo_ids.insert(combo.clone(), id);
                self.combos.insert(id, Some(combo.clone()));
                id
            }
        };
        self.tx
            .prepare_cached("UPDATE combo SET first_slot = ?1 WHERE id = ?2 AND first_slot > ?1")?
            .execute([slot, id])?;
        Ok(id)
    }

    fn project(&mut self, key: u64, name: &str) -> Result<i64, DbError> {
        if let Some(id) = self.projects.get(&key) {
            return Ok(*id);
        }
        let name: String = name
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_NAME_CHARS)
            .collect();
        let id = self
            .tx
            .prepare_cached(
                "INSERT INTO project (key, name) VALUES (?, ?)
                 ON CONFLICT DO UPDATE SET name = excluded.name
                 RETURNING id",
            )?
            .query_row(params![key as i64, name], |r| r.get(0))?;
        self.projects.insert(key, id);
        Ok(id)
    }

    fn add_session(&mut self, slot: i64, combo: i64, session: Option<u64>) -> Result<(), DbError> {
        let Some(key) = session else {
            return Ok(());
        };
        let id = match self.sessions.get(&key) {
            Some(id) => *id,
            None => {
                let id = self
                    .tx
                    .prepare_cached(
                        "INSERT INTO session (key) VALUES (?)
                         ON CONFLICT DO UPDATE SET key = key
                         RETURNING id",
                    )?
                    .query_row([key as i64], |r| r.get(0))?;
                self.sessions.insert(key, id);
                id
            }
        };
        self.bucket_sessions.insert((slot, combo, id));
        Ok(())
    }
}

fn is_model_id(model: &str) -> bool {
    model.len() <= MAX_MODEL_LEN && !model.chars().any(char::is_control)
}

/// A key for a record that came without one: the same line read again gives the same key.
fn key_of(r: &UsageRecord) -> u64 {
    let t = &r.tokens;
    let numbers = [
        r.t as u64,
        r.session.unwrap_or_default(),
        t.input,
        t.output,
        t.cache_read,
        t.cache_write_5m,
        t.cache_write_1h,
    ]
    .map(|n| n.to_string());
    let mut parts = vec!["no-key", r.provider.key_prefix(), r.model.as_str()];
    parts.extend(numbers.iter().map(String::as_str));
    stable_hash(&parts)
}

// ---- reading for a report ----------------------------------------------------------------------

/// A combo with its row number and the first slot it was used in.
pub struct ComboRow {
    pub id: i64,
    pub combo: Combo,
    pub first_slot: i64,
}

pub fn combos(conn: &Connection) -> Result<Vec<ComboRow>, DbError> {
    let sql = format!("SELECT id, first_slot, {COMBO_COLUMNS} FROM combo");
    let mut found = conn.prepare(&sql)?;
    let rows = found.query_map([], |r| {
        let (id, first_slot) = (r.get(0)?, r.get(1)?);
        let combo = combo_from_row(r, 2)?;
        Ok(combo.map(|combo| ComboRow {
            id,
            combo,
            first_slot,
        }))
    })?;
    let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows.into_iter().flatten().collect())
}

/// Row in `project` -> (key, name).
pub fn projects(conn: &Connection) -> Result<HashMap<i64, (u64, String)>, DbError> {
    let mut found = conn.prepare("SELECT id, key, name FROM project")?;
    let rows = found.query_map([], |r| {
        Ok((r.get(0)?, (r.get::<_, i64>(1)? as u64, r.get(2)?)))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Every bucket from `from` up to but without `to` (slots), oldest first.
pub fn buckets(
    conn: &Connection,
    from: i64,
    to: i64,
    mut each: impl FnMut(i64, i64, &Counts),
) -> Result<(), DbError> {
    let mut found = conn.prepare(
        "SELECT slot, combo, input, output, cache_read, cache_write_5m, cache_write_1h, reasoning,
                nano_usd, replies
         FROM bucket WHERE slot >= ? AND slot < ? ORDER BY slot, combo",
    )?;
    let mut rows = found.query([from, to])?;
    while let Some(r) = rows.next()? {
        each(r.get(0)?, r.get(1)?, &Counts::from_row(r, 2, true)?);
    }
    Ok(())
}

/// Every (slot, combo, session) from `from` up to but without `to`, oldest first.
pub fn bucket_sessions(
    conn: &Connection,
    from: i64,
    to: i64,
    mut each: impl FnMut(i64, i64, usize),
) -> Result<(), DbError> {
    let mut found = conn.prepare(
        "SELECT slot, combo, session FROM bucket_session
         WHERE slot >= ? AND slot < ? ORDER BY slot, combo, session",
    )?;
    let mut rows = found.query([from, to])?;
    while let Some(r) = rows.next()? {
        each(r.get(0)?, r.get(1)?, r.get::<_, i64>(2)?.max(0) as usize);
    }
    Ok(())
}

/// The highest row number in `session`.
pub fn last_session(conn: &Connection) -> Result<usize, DbError> {
    let last: Option<i64> = conn.query_row("SELECT max(id) FROM session", [], |r| r.get(0))?;
    Ok(last.unwrap_or(0).max(0) as usize)
}
