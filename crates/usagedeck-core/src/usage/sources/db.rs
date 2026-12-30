//! Reading other tools' SQLite databases without leaving a trace: never written, no `-wal` or
//! `-shm` created, and not opened at all while nothing changed.
//!
//! An ordinary read-only connection is not enough for that. In WAL mode it creates the two side
//! files when they are missing and leaves them behind, and it rebuilds the index of a tool that
//! crashed. So how a database is opened depends on what lies beside it: see [`Access`].

use super::super::{stable_hash, Project};
use super::{FileMark, ScanOutcome, ScanSink};
use crate::pricing::Tokens;
use crate::usage::UsageRecord;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Short: a database that is busy now is read by the next scan.
const BUSY: Duration = Duration::from_millis(250);

/// A model id longer than this is not a model id.
pub(super) const MAX_MODEL_LEN: usize = 120;
/// More of one kind of token than this in one reply is a field that means something else.
const MAX_TOKENS: u64 = 1_000_000_000;
/// 2017 to 2100, in ms. Outside it the number is no time in ms.
const PLAUSIBLE_TIMES: std::ops::Range<i64> = 1_500_000_000_000..4_102_444_800_000;

pub(super) fn plausible_time(t: i64) -> bool {
    PLAUSIBLE_TIMES.contains(&t)
}

pub(super) fn plausible_tokens(t: &Tokens) -> bool {
    [
        t.input,
        t.output,
        t.cache_read,
        t.cache_write_5m,
        t.cache_write_1h,
    ]
    .iter()
    .all(|n| *n <= MAX_TOKENS)
}

pub(super) fn ms(time: io::Result<SystemTime>) -> i64 {
    time.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0))
}

fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// What tells that a database changed without opening it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Stamp {
    len: u64,
    modified: i64,
    created: i64,
    wal_len: u64,
    wal_modified: i64,
    /// Hash of the header of the WAL index, which changes with every commit. Windows may update
    /// the WAL's date only when it is flushed or closed, and its size stays the same once it is
    /// written from the start again.
    index: u64,
}

impl Stamp {
    fn take(db: &Path) -> io::Result<Self> {
        let main = std::fs::metadata(db)?;
        let mut stamp = Stamp {
            len: main.len(),
            modified: ms(main.modified()),
            created: ms(main.created()),
            ..Stamp::default()
        };
        // an empty WAL holds nothing, so it is the same as none
        if let Some(wal) = std::fs::metadata(beside(db, "-wal"))
            .ok()
            .filter(|wal| wal.len() > 0)
        {
            stamp.wal_len = wal.len();
            stamp.wal_modified = ms(wal.modified());
            // the first copy of the header; SQLite's locks lie behind it
            let mut header = [0u8; 48];
            if File::open(beside(db, "-shm"))
                .and_then(|mut f| f.read_exact(&mut header))
                .is_ok()
            {
                let hex: String = header.iter().map(|b| format!("{b:02x}")).collect();
                stamp.index = stable_hash(&[&hex]);
            }
        }
        Ok(stamp)
    }
}

/// How a database can be opened without creating or changing a file.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Access {
    /// Not in WAL mode: an ordinary read-only connection.
    Plain,
    /// The WAL holds something: read it through the index of the tool that is running, or through
    /// one of our own in memory when the tool is gone (`readonly_shm`).
    Wal,
    /// Everything is in the main file. A WAL without its index is read like this too: what is only
    /// in the WAL is read once the tool has it open again.
    MainFile,
}

fn access(db: &Path, wal_len: u64) -> io::Result<Access> {
    let mut header = [0u8; 20];
    File::open(db)?.read_exact(&mut header)?;
    if !header.starts_with(b"SQLite format 3\0") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(match (header[18].max(header[19]), wal_len) {
        (0 | 1, _) => Access::Plain,
        (_, 1..) if beside(db, "-shm").exists() => Access::Wal,
        _ => Access::MainFile,
    })
}

fn uri(db: &Path, access: Access) -> Option<String> {
    let path = db.to_str()?.replace('\\', "/");
    let path = path
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    let slash = if path.starts_with('/') { "" } else { "/" };
    let options = match access {
        Access::Plain => "mode=ro",
        Access::Wal => "mode=ro&readonly_shm=1",
        Access::MainFile => "mode=ro&immutable=1",
    };
    Some(format!("file://{slash}{path}?{options}"))
}

fn open(db: &Path, access: Access) -> rusqlite::Result<Connection> {
    let uri = uri(db, access).ok_or_else(|| rusqlite::Error::InvalidPath(db.to_path_buf()))?;
    let conn = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY)?;
    // the last connection to close tidies up the WAL; that is for the tool to do
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    Ok(conn)
}

/// Whether an error says "not now" rather than "not like this".
fn passing(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(
            ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::CannotOpen
                | ErrorCode::PermissionDenied
                | ErrorCode::ReadOnly
                | ErrorCode::SystemIoFailure
                | ErrorCode::OperationInterrupted
                | ErrorCode::OutOfMemory
        )
    )
}

/// What one step of reading a database found.
#[derive(Default)]
pub(super) struct Batch {
    pub records: Vec<UsageRecord>,
    pub malformed: usize,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Step {
    /// This part can be saved; there is more.
    More,
    Finished,
    /// The app is closing. Nothing of this step is kept.
    Stopped,
}

/// The mark's `state`: when the database was read, and what its reader remembers.
#[derive(Default, Serialize, Deserialize)]
struct Saved<S> {
    /// None: not read to its end yet, or nothing known.
    stamp: Option<Stamp>,
    reader: S,
}

/// Read what is new in one database. `read` is called until it is finished; every step is saved
/// with its records, so a first read of years of history can stop and go on later. It must take a
/// statement (one short read transaction) per page of rows, never one for the whole database, and
/// check that the rows it remembers are still the same ones: the file can be another by now.
pub(super) fn scan_database<S>(
    db: &Path,
    sink: &mut dyn ScanSink,
    outcome: &mut ScanOutcome,
    mut read: impl FnMut(&Connection, &mut S, &mut Batch, &dyn Fn() -> bool) -> rusqlite::Result<Step>,
) where
    S: Default + Serialize + DeserializeOwned,
{
    let key = db.to_string_lossy().into_owned();
    // before reading: what is written meanwhile then counts as a change for the next scan
    let Ok(stamp) = Stamp::take(db) else {
        outcome.unreadable += 1;
        return;
    };
    let mark = sink.mark(&key);
    let mut saved: Saved<S> = mark
        .as_ref()
        .and_then(|m| serde_json::from_str(m.state.as_deref()?).ok())
        .unwrap_or_default();
    if saved.stamp.as_ref() == Some(&stamp) {
        return;
    }

    let mark_of = |saved: &Saved<S>| FileMark {
        offset: 0,
        len: stamp.len,
        created: stamp.created,
        modified: stamp.modified,
        state: serde_json::to_string(saved).ok(),
    };
    let give_up = |mut saved: Saved<S>, sink: &mut dyn ScanSink, outcome: &mut ScanOutcome| {
        outcome.unreadable += 1;
        saved.stamp = Some(stamp.clone());
        sink.done(&key, mark_of(&saved)); // not tried again until it changes
    };

    if stamp.len == 0 {
        // just created: nothing in it yet
        saved.stamp = Some(stamp.clone());
        return sink.done(&key, mark_of(&saved));
    }
    let access = match access(db, stamp.wal_len) {
        Ok(access) => access,
        // too short for a header, or no database at all
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
            ) =>
        {
            return give_up(saved, sink, outcome);
        }
        Err(_) => {
            outcome.unreadable += 1;
            return;
        }
    };
    let conn = match open(db, access) {
        Ok(conn) => conn,
        Err(e) if passing(&e) => {
            outcome.unreadable += 1;
            return;
        }
        Err(_) => return give_up(saved, sink, outcome),
    };
    outcome.files_read += 1;
    loop {
        let before = serde_json::to_string(&saved.reader).unwrap_or_default();
        let mut batch = Batch::default();
        let step = {
            let sink = &*sink;
            read(&conn, &mut saved.reader, &mut batch, &|| sink.cancelled())
        };
        // Without locks the pages read are only good if nobody wrote to the file meanwhile.
        let torn = access == Access::MainFile && Stamp::take(db).ok().as_ref() != Some(&stamp);
        match step {
            _ if torn => {
                outcome.unreadable += 1;
                return;
            }
            Ok(Step::Stopped) => return,
            Ok(step) => {
                outcome.malformed += batch.malformed;
                outcome.bytes_read += batch.bytes;
                for record in batch.records {
                    sink.push(record);
                }
                saved.stamp = (step == Step::Finished).then(|| stamp.clone());
                sink.done(&key, mark_of(&saved));
                if step == Step::Finished || sink.cancelled() {
                    return;
                }
            }
            Err(e) if passing(&e) => {
                outcome.unreadable += 1;
                return;
            }
            Err(e) => {
                // SQLite's own words name tables and columns, never contents
                log::info!("usage: a database could not be read ({})", kind(&e));
                saved.reader = serde_json::from_str(&before).unwrap_or_default();
                return give_up(saved, sink, outcome);
            }
        }
    }
}

fn kind(e: &rusqlite::Error) -> String {
    e.sqlite_error_code()
        .map_or_else(|| "unexpected value".into(), |code| format!("{code:?}"))
}

pub(super) fn has_table(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |r| r.get(0),
    )
}

pub(super) fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        [table, column],
        |r| r.get(0),
    )
}

/// The databases directly in `dir` whose names `wanted` accepts, in name order.
pub(super) fn databases_in(dir: &Path, wanted: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(&wanted))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// `%USERPROFILE%`, else `$HOME`.
pub(super) fn home() -> Option<PathBuf> {
    folder_in("USERPROFILE").or_else(|| folder_in("HOME"))
}

/// The absolute folder an environment variable names.
pub(super) fn folder_in(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

// ---- projects -------------------------------------------------------------------------------

/// STAND-IN for `project::project_of`, which the log readers bring (branch `wip/logs`). Use that
/// one once both are merged: it knows more kinds of work trees, WSL paths and the home folder, and
/// one folder must be one project whichever tool worked in it.
///
/// The folder's own name and a hash of its path. A git work tree counts as its repository.
pub(super) fn project_of(folder: &str) -> Option<Project> {
    let folder = folder.trim().replace('\\', "/");
    let folder = ["/.claude/worktrees/", "/.git/worktrees/", "/.worktrees/"]
        .iter()
        .find_map(|at| Some(folder.split_once(at)?.0))
        .unwrap_or(&folder)
        .trim_end_matches('/');
    let (above, name) = folder.rsplit_once('/')?;
    if name.is_empty() {
        return None;
    }
    // Windows does not tell upper and lower case apart
    let windows = above.as_bytes().get(1) == Some(&b':') || above.starts_with("//");
    let path = if windows {
        folder.to_lowercase()
    } else {
        folder.to_string()
    };
    Some(Project {
        key: stable_hash(&["project", &path]),
        name: name.to_string(),
    })
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;
    use crate::usage::sources::{LogSource, MemorySink};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A folder in the temp folder, removed at the end of the test.
    pub struct Folder(pub PathBuf);

    impl Folder {
        pub fn new() -> Self {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let n = COUNT.fetch_add(1, Ordering::Relaxed);
            let name = format!("usagedeck-test-stores-{}-{n}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(&folder).unwrap();
            Self(folder)
        }

        /// Every file directly in it, with its contents.
        pub fn contents(&self) -> Vec<(String, Vec<u8>)> {
            let mut files: Vec<_> = std::fs::read_dir(&self.0)
                .unwrap()
                .flatten()
                .filter(|e| e.path().is_file())
                .map(|e| {
                    let name = e.file_name().into_string().unwrap();
                    (name, std::fs::read(e.path()).unwrap())
                })
                .collect();
            files.sort();
            files
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A connection like the tool's own.
    pub fn tool(path: &Path, journal: &str) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", journal).unwrap();
        conn
    }

    /// One scan: what it did and the records it found.
    pub fn scan(source: &dyn LogSource, sink: &mut MemorySink) -> (ScanOutcome, Vec<UsageRecord>) {
        let outcome = source.scan(sink);
        (outcome, std::mem::take(&mut sink.records))
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{tool, Folder};
    use super::*;
    use crate::usage::sources::MemorySink;
    use crate::usage::Speed;
    use crate::view::ProviderKind;

    fn create(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1), (2)",
        )
        .unwrap();
    }

    fn insert(conn: &Connection, id: i64) {
        conn.execute("INSERT INTO t VALUES (?1)", [id]).unwrap();
    }

    /// Read table `t`, two rows a step. Every row becomes a record with its id as the time.
    fn scan(db: &Path, sink: &mut MemorySink) -> (ScanOutcome, Vec<i64>) {
        let mut outcome = ScanOutcome::default();
        scan_database(db, sink, &mut outcome, |conn, last: &mut i64, batch, _| {
            let mut stmt = conn.prepare("SELECT id FROM t WHERE id > ?1 ORDER BY id LIMIT 2")?;
            let mut rows = stmt.query([*last])?;
            let mut step = Step::Finished;
            while let Some(row) = rows.next()? {
                *last = row.get(0)?;
                batch.records.push(UsageRecord {
                    t: *last,
                    provider: ProviderKind::OpenCode,
                    model: "m".into(),
                    price_model: None,
                    project: None,
                    session: None,
                    tokens: Tokens::default(),
                    reasoning: 0,
                    speed: Speed::Standard,
                    reported_usd: None,
                    key: None,
                });
                step = Step::More;
            }
            Ok(step)
        });
        let found = sink.records.drain(..).map(|r| r.t).collect();
        (outcome, found)
    }

    fn names(folder: &Folder) -> Vec<String> {
        folder.contents().into_iter().map(|f| f.0).collect()
    }

    #[test]
    fn a_closed_database_is_read_without_making_a_file() {
        // the folder's name is no plain URL
        let folder = Folder::new();
        let odd = folder.0.join("100% #1");
        std::fs::create_dir(&odd).unwrap();
        for journal in ["wal", "delete"] {
            let db = odd.join(format!("{journal}.db"));
            create(&tool(&db, journal));
            let before = std::fs::read(&db).unwrap();
            let mut sink = MemorySink::default();
            let (outcome, found) = scan(&db, &mut sink);
            assert_eq!(found, [1, 2], "{journal}");
            assert_eq!((outcome.files_read, outcome.unreadable), (1, 0));
            assert_eq!(std::fs::read(&db).unwrap(), before);

            // nothing changed: not opened again
            assert_eq!(scan(&db, &mut sink), (ScanOutcome::default(), vec![]));
            insert(&tool(&db, journal), 3);
            assert_eq!(scan(&db, &mut sink).1, [3]);
        }
        let left: Vec<_> = std::fs::read_dir(&odd).unwrap().flatten().collect();
        assert_eq!(left.len(), 2, "{left:?}");
    }

    #[test]
    fn a_database_is_read_while_its_tool_writes_to_it() {
        let folder = Folder::new();
        let db = folder.0.join("live.db");
        let writer = tool(&db, "wal");
        create(&writer);
        let mut sink = MemorySink::default();
        assert_eq!(scan(&db, &mut sink).1, [1, 2]);
        assert_eq!(scan(&db, &mut sink).0.files_read, 0);

        // in the middle of a transaction: only what was committed before
        insert(&writer, 3);
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        insert(&writer, 4);
        let before = folder.contents();
        assert_eq!(scan(&db, &mut sink).1, [3]);
        assert_eq!(
            folder.contents(),
            before,
            "nothing in any of the files changed"
        );
        writer.execute_batch("COMMIT").unwrap();
        assert_eq!(scan(&db, &mut sink).1, [4]);

        // The tool can still empty its WAL and write it from the start again. The WAL is then as
        // long as before.
        let busy: i64 = writer
            .query_row("PRAGMA wal_checkpoint(RESTART)", [], |r| r.get(0))
            .unwrap();
        assert_eq!(busy, 0);
        insert(&writer, 5);
        assert_eq!(scan(&db, &mut sink).1, [5]);
        assert_eq!(names(&folder), ["live.db", "live.db-shm", "live.db-wal"]);

        // and it closes as it always does
        drop(writer);
        assert_eq!(names(&folder), ["live.db"]);
        assert_eq!(scan(&db, &mut sink).1, Vec::<i64>::new());
        assert_eq!(names(&folder), ["live.db"]);
    }

    #[test]
    fn what_a_crashed_tool_left_behind_stays_as_it_is() {
        let folder = Folder::new();
        let db = folder.0.join("live.db");
        let writer = tool(&db, "wal");
        writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        create(&writer);
        writer
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        insert(&writer, 3);

        // a copy has nobody who holds its index open, like after a crash
        let crashed = Folder::new();
        for (name, bytes) in folder.contents() {
            std::fs::write(crashed.0.join(name), bytes).unwrap();
        }
        let before = crashed.contents();
        assert_eq!(before.len(), 3);
        let mut sink = MemorySink::default();
        assert_eq!(scan(&crashed.0.join("live.db"), &mut sink).1, [1, 2, 3]);
        assert_eq!(crashed.contents(), before);

        // without the index only the main file is read
        std::fs::remove_file(crashed.0.join("live.db-shm")).unwrap();
        let mut sink = MemorySink::default();
        assert_eq!(scan(&crashed.0.join("live.db"), &mut sink).1, [1, 2]);
        assert_eq!(names(&crashed), ["live.db", "live.db-wal"]);
    }

    #[test]
    fn a_locked_database_is_tried_again() {
        let folder = Folder::new();
        let db = folder.0.join("locked.db");
        let writer = tool(&db, "delete");
        create(&writer);
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let mut sink = MemorySink::default();
        let (outcome, found) = scan(&db, &mut sink);
        assert_eq!((outcome.unreadable, found.len()), (1, 0));
        assert!(sink.marks.is_empty());
        writer.execute_batch("COMMIT").unwrap();
        assert_eq!(scan(&db, &mut sink).1, [1, 2]);
    }

    #[test]
    fn what_is_no_database_is_looked_at_once() {
        let folder = Folder::new();
        let mut sink = MemorySink::default();
        let mut half = b"SQLite format 3\0".to_vec();
        half.resize(5000, 0xee);
        for (name, bytes) in [
            (
                "text.db",
                b"not a database, but long enough for one".to_vec(),
            ),
            ("short.db", vec![1, 2, 3]),
            ("half.db", half),
        ] {
            let db = folder.0.join(name);
            std::fs::write(&db, bytes).unwrap();
            assert_eq!(scan(&db, &mut sink).0.unreadable, 1, "{name}");
            assert_eq!(scan(&db, &mut sink).0, ScanOutcome::default(), "{name}");
        }
        let empty = folder.0.join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(scan(&empty, &mut sink).0.unreadable, 0);
        assert_eq!(scan(&folder.0.join("gone.db"), &mut sink).0.unreadable, 1);
        // a database of another kind: no table `t`
        tool(&folder.0.join("other.db"), "wal")
            .execute_batch("CREATE TABLE other (id)")
            .unwrap();
        assert_eq!(scan(&folder.0.join("other.db"), &mut sink).0.unreadable, 1);
        assert_eq!(scan(&folder.0.join("other.db"), &mut sink).0.unreadable, 0);
    }

    #[test]
    fn a_closing_app_gets_its_answer_soon() {
        let folder = Folder::new();
        let db = folder.0.join("a.db");
        let writer = tool(&db, "wal");
        create(&writer);
        insert(&writer, 3);
        let mut sink = MemorySink {
            cancel: true,
            ..MemorySink::default()
        };
        // one step is saved, the rest is read next time
        assert_eq!(scan(&db, &mut sink).1, [1, 2]);
        sink.cancel = false;
        assert_eq!(scan(&db, &mut sink).1, [3]);
    }

    #[test]
    fn any_path_makes_a_valid_uri() {
        let uri = |path: &str| uri(Path::new(path), Access::MainFile).unwrap();
        let end = "?mode=ro&immutable=1";
        assert_eq!(
            uri("C:\\caf\u{e9} #1\\50%.db"),
            format!("file:///C:/caf\u{e9} %231/50%25.db{end}")
        );
        assert_eq!(
            uri(r"\\pc\share\a.db"),
            format!("file:////pc/share/a.db{end}")
        );
    }

    #[test]
    fn a_folder_is_one_project_however_it_is_written() {
        let key = |folder| project_of(folder).unwrap().key;
        let shop = project_of(r"C:\Code\Shop").unwrap();
        assert_eq!(shop.name, "Shop");
        for same in [
            "c:/code/shop/",
            r"C:\Code\Shop\.claude\worktrees\fix-1",
            r"C:\code\shop\.git\worktrees\fix-1\src",
        ] {
            assert_eq!(key(same), shop.key, "{same}");
        }
        assert_ne!(key("/srv/Shop"), key("/srv/shop"));
        for none in ["", " ", "/", r"C:\", "shop"] {
            assert_eq!(project_of(none), None, "{none}");
        }
    }
}
