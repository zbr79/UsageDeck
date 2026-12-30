//! OpenCode: replies in its SQLite databases, and in the JSON files it kept before them.
//!
//! Three layouts, all under `~/.local/share/opencode`:
//! - `opencode.db`, `opencode-<channel>.db`, table `message` (OpenCode 1.2 and later): one row per
//!   message, usage in the JSON column `data`.
//! - the same files, table `session_message` (OpenCode 2): `type` is its own column, and a
//!   compaction carries the usage of the request that wrote the summary.
//! - `storage/message/<session>/<message>.json` (before 1.2). Moving to the database copied these
//!   and left them in place.
//!
//! The same reply is therefore often stored more than once: moved from file to table to table, in
//! the databases of two channels, and in every session forked from its own, there under a new id.
//! What all copies share is the moment the reply was created (in ms) and its model, so these are
//! its key. Token counts are not part of it: they grow while the reply is written.

use super::db::{self, Batch, Step};
use super::{FileMark, LogSource, ScanOutcome, ScanSink};
use crate::pricing::Tokens;
use crate::usage::{stable_hash, Speed, UsageRecord};
use crate::view::ProviderKind;
use rusqlite::{Connection, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::DirEntry;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Rows per statement, so per read transaction and per save.
const PAGE: usize = 1000;
/// Rows read again before the newest one known, in case one changed late.
const OVERLAP: i64 = 50;
/// A reply without an end is looked at again for this long, then taken for abandoned.
const OPEN_FOR_MS: i64 = 2 * 24 * 3_600_000;
const MAX_OPEN: usize = 200;
/// A message file older than its folder's last new file by more than this is not written any more.
const FILE_OPEN_FOR_MS: i64 = 24 * 3_600_000;
/// How often the message files are all read again because one could not be opened.
const RETRIES: u64 = 2;
/// No message file without the reply's text is near this size.
const MAX_FILE: u64 = 4 * 1024 * 1024;

pub struct OpenCode {
    roots: Vec<PathBuf>,
}

impl OpenCode {
    pub fn new() -> Self {
        // the folders `providers::opencode` finds sign-ins in, and the variable OpenCode moves
        // them with
        let mut roots = Vec::new();
        for base in [
            db::folder_in("XDG_DATA_HOME"),
            db::folder_in("LOCALAPPDATA"),
            db::home().map(|h| h.join(".local").join("share")),
        ]
        .into_iter()
        .flatten()
        {
            let root = base.join("opencode");
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        Self { roots }
    }
}

impl LogSource for OpenCode {
    fn id(&self) -> &'static str {
        "opencode"
    }
    fn label(&self) -> &'static str {
        "OpenCode"
    }
    fn provider(&self) -> ProviderKind {
        ProviderKind::OpenCode
    }
    fn version(&self) -> u32 {
        1
    }
    fn roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }

    fn scan(&self, sink: &mut dyn ScanSink) -> ScanOutcome {
        let mut outcome = ScanOutcome::default();
        for root in &self.roots {
            for path in db::databases_in(root, is_database) {
                if sink.cancelled() {
                    return outcome;
                }
                outcome.files += 1;
                let now = sink.now_ms();
                db::scan_database(
                    &path,
                    sink,
                    &mut outcome,
                    |conn, state, batch, cancelled| {
                        read_database(conn, state, batch, now, cancelled)
                    },
                );
            }
            scan_files(root, sink, &mut outcome);
        }
        outcome
    }
}

/// `opencode.db`, and `opencode-<channel>.db` of the other release channels.
fn is_database(name: &str) -> bool {
    name == "opencode.db"
        || name
            .strip_prefix("opencode-")
            .and_then(|rest| rest.strip_suffix(".db"))
            .is_some_and(|channel| {
                !channel.is_empty()
                    && channel
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            })
}

// ---- what a message says -------------------------------------------------------------------

/// The fields of a message that are read, in either OpenCode's spelling. Nothing here can hold
/// what was asked or answered.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Message {
    role: Value,
    /// OpenCode 2: `{ id, providerID }`
    model: ModelRef,
    #[serde(rename = "modelID")]
    model_id: Value,
    #[serde(rename = "providerID")]
    provider_id: Value,
    time: Times,
    tokens: TokenCounts,
    cost: Value,
    status: Value,
    path: Folders,
    #[serde(rename = "sessionID")]
    session_id: Value,
}

#[derive(Default, Deserialize)]
#[serde(from = "Value")]
struct ModelRef {
    id: Option<String>,
    provider: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(from = "Value")]
struct Times {
    created: Option<i64>,
    completed: bool,
}

#[derive(Default, Deserialize)]
#[serde(from = "Value")]
struct TokenCounts {
    input: u64,
    output: u64,
    reasoning: u64,
    cache_read: u64,
    cache_write: u64,
}

#[derive(Default, Deserialize)]
#[serde(from = "Value")]
struct Folders {
    cwd: Option<String>,
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn count(v: &Value) -> u64 {
    v.as_u64()
        .or_else(|| v.as_f64().map(|f| f as u64)) // a negative or odd number becomes 0
        .unwrap_or(0)
}

// Lenient on purpose: a field of another type than expected is a missing field, not an error that
// throws the whole message away.
impl From<Value> for ModelRef {
    fn from(v: Value) -> Self {
        Self {
            id: text(&v["id"]).or_else(|| text(&v["modelID"])),
            provider: text(&v["providerID"]),
        }
    }
}

impl From<Value> for Times {
    fn from(v: Value) -> Self {
        Self {
            created: v["created"].as_f64().map(|f| f as i64),
            completed: v["completed"].is_number(),
        }
    }
}

impl From<Value> for TokenCounts {
    fn from(v: Value) -> Self {
        Self {
            input: count(&v["input"]),
            output: count(&v["output"]),
            reasoning: count(&v["reasoning"]),
            cache_read: count(&v["cache"]["read"]),
            cache_write: count(&v["cache"]["write"]),
        }
    }
}

impl From<Value> for Folders {
    fn from(v: Value) -> Self {
        Self {
            cwd: text(&v["cwd"]),
        }
    }
}

/// What the row (or file) around a message adds.
#[derive(Default)]
struct Around {
    created: Option<i64>,
    session: Option<String>,
    folder: Option<String>,
}

enum Reply {
    /// Nothing was used (yet), or it is not a reply.
    Nothing,
    /// It has usage that makes no sense.
    Malformed,
    Used(UsageRecord),
}

impl Message {
    fn is_open(&self) -> bool {
        !self.time.completed && self.status.as_str() != Some("completed")
    }

    fn into_reply(self, around: Around) -> Reply {
        if self.role.as_str().is_some_and(|role| role != "assistant") {
            return Reply::Nothing;
        }
        let tokens = Tokens {
            input: self.tokens.input,
            output: self.tokens.output.saturating_add(self.tokens.reasoning),
            cache_read: self.tokens.cache_read,
            cache_write_5m: self.tokens.cache_write,
            cache_write_1h: 0,
        };
        let cost = self.cost.as_f64().filter(|c| c.is_finite() && *c >= 0.0);
        let paid = cost.is_some_and(|c| c > 0.0);
        if tokens.is_empty() && !paid {
            return Reply::Nothing;
        }
        let model = self.model.id.or_else(|| text(&self.model_id));
        let provider = self.model.provider.or_else(|| text(&self.provider_id));
        let created = self.time.created.or(around.created);
        let (Some(model), Some(t)) = (model, created) else {
            return Reply::Malformed;
        };
        if model.len() > db::MAX_MODEL_LEN
            || !db::plausible_time(t)
            || !db::plausible_tokens(&tokens)
        {
            return Reply::Malformed;
        }
        let provider = provider.unwrap_or_default();
        // OpenCode writes 0 for a price it does not know and for what a subscription covers. Only
        // its own gateways' free models are really free.
        let reported_usd = cost.filter(|_| paid || is_free(&provider, &model));
        let session = around.session.or_else(|| text(&self.session_id));
        let folder = around.folder.or(self.path.cwd);
        Reply::Used(UsageRecord {
            t,
            provider: ProviderKind::OpenCode,
            price_model: price_model(&provider, &model),
            project: folder.and_then(|f| db::project_of(&f)),
            session: session.map(|s| stable_hash(&["opencode", &s])),
            tokens,
            reasoning: self.tokens.reasoning,
            speed: Speed::Standard,
            reported_usd,
            key: Some(stable_hash(&["opencode", &t.to_string(), &model])),
            model,
        })
    }
}

/// Whether a model of OpenCode's own gateways costs nothing. The two names are the free ones
/// without the usual `-free`.
fn is_free(provider: &str, model: &str) -> bool {
    match provider {
        "opencode" => model.ends_with("-free") || model == "big-pickle",
        "opencode-go" => model.ends_with("-free") || model == "beam-contributor",
        _ => false,
    }
}

/// The price list's name for a model: a provider's own price is listed under the provider, which
/// the list often spells differently. Claude, GPT and Amazon's names are listed without one.
fn price_model(provider: &str, model: &str) -> Option<String> {
    let listed_as = match provider {
        "" | "anthropic" | "openai" | "amazon-bedrock" => return None,
        "opencode-go" => "opencode_go",
        "github-copilot" | "github-copilot-enterprise" => "github_copilot",
        "google" => "gemini",
        "google-vertex" | "google-vertex-anthropic" => "vertex_ai",
        "zai-coding-plan" | "zhipuai" | "zhipuai-coding-plan" => "zai",
        "moonshotai" | "moonshotai-cn" => "moonshot",
        "minimax-cn" | "minimax-coding-plan" | "minimax-cn-coding-plan" => "minimax",
        "togetherai" => "together_ai",
        "fireworks-ai" => "fireworks_ai",
        // Anyone else, a local server too, keeps its name: it is not the maker, so the maker's
        // price must not be taken for its price.
        other => other,
    };
    Some(format!("{listed_as}/{model}"))
}

// ---- the databases -------------------------------------------------------------------------

/// How far the two tables are read.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Tables {
    message: Progress,
    session_message: Progress,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Progress {
    /// The newest row read. Rows are numbered in the order they are written.
    last: i64,
    /// Hash of that row's id. When another row has the number now, rows were removed or the
    /// database was packed, and the table is read again.
    last_id: u64,
    /// Rows of replies that had not ended, to be read again.
    open: Vec<i64>,
}

struct Table {
    name: &'static str,
    /// The table with the session's folder.
    sessions: &'static str,
    /// SQL that is true for a row that is no reply, asked before its JSON is looked at.
    is_other: &'static str,
    /// SQL that is true for a reply, asked of valid JSON.
    is_reply: &'static str,
}

const MESSAGE: Table = Table {
    name: "message",
    sessions: "session",
    is_other: "0",
    is_reply: "coalesce(m.data ->> '$.role', 'assistant') = 'assistant'",
};
const SESSION_MESSAGE: Table = Table {
    name: "session_message",
    sessions: "session_v2",
    is_other: "m.type NOT IN ('assistant', 'compaction')",
    is_reply: "1",
};

/// Read the next page of whichever table has one.
fn read_database(
    conn: &Connection,
    state: &mut Tables,
    batch: &mut Batch,
    now: i64,
    cancelled: &dyn Fn() -> bool,
) -> rusqlite::Result<Step> {
    for (table, progress) in [
        (&MESSAGE, &mut state.message),
        (&SESSION_MESSAGE, &mut state.session_message),
    ] {
        if cancelled() {
            return Ok(Step::Stopped);
        }
        if !db::has_table(conn, table.name)? {
            continue;
        }
        if read_table(conn, table, progress, batch, now)? == Step::More {
            return Ok(Step::More);
        }
    }
    Ok(Step::Finished)
}

struct Found {
    row: i64,
    id: u64,
    /// The message's usage fields as JSON; None for a row that is no reply.
    message: Option<Message>,
    malformed: bool,
    bytes: usize,
    around: Around,
}

fn read_table(
    conn: &Connection,
    table: &Table,
    progress: &mut Progress,
    batch: &mut Batch,
    now: i64,
) -> rusqlite::Result<Step> {
    let select = select(conn, table)?;
    if progress.last > 0 {
        let id: Option<u64> = {
            let sql = format!("SELECT id FROM {} WHERE rowid = ?1", table.name);
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query([progress.last])?;
            rows.next()?.map(|r| id_hash(r, 0)).transpose()?
        };
        if id != Some(progress.last_id) {
            *progress = Progress::default();
        }
    }

    let from = (progress.last - OVERLAP).max(0);
    let mut open = Vec::new();
    let mut take = |found: Found, progress: &mut Progress, batch: &mut Batch| {
        if found.row > progress.last {
            progress.last = found.row;
            progress.last_id = found.id;
        }
        batch.bytes += found.bytes as u64;
        batch.malformed += usize::from(found.malformed);
        let Some(message) = found.message else {
            return;
        };
        let created = message.time.created.or(found.around.created).unwrap_or(0);
        if message.is_open() && now.saturating_sub(created) < OPEN_FOR_MS {
            open.push(found.row);
        }
        match message.into_reply(found.around) {
            Reply::Used(record) => batch.records.push(record),
            Reply::Malformed => batch.malformed += 1,
            Reply::Nothing => {}
        }
    };

    // replies that had not ended, unless the overlap covers them
    let earlier: Vec<String> = progress
        .open
        .iter()
        .filter(|row| **row <= from)
        .map(i64::to_string)
        .collect();
    if !earlier.is_empty() {
        let sql = format!("{select} WHERE m.rowid IN ({})", earlier.join(", "));
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            take(found(row)?, progress, batch);
        }
    }
    let before = progress.last;
    let mut stmt = conn.prepare(&format!(
        "{select} WHERE m.rowid > ?1 ORDER BY m.rowid LIMIT {}",
        PAGE + OVERLAP as usize
    ))?;
    let mut rows = stmt.query([from])?;
    let mut read = 0;
    while let Some(row) = rows.next()? {
        read += 1;
        take(found(row)?, progress, batch);
    }

    open.sort_unstable();
    open.drain(..open.len().saturating_sub(MAX_OPEN));
    progress.open = open;
    let full = read == PAGE + OVERLAP as usize;
    Ok(if full && progress.last > before {
        Step::More
    } else {
        Step::Finished
    })
}

/// The columns every query of a table reads. The JSON is cut down to the usage fields inside
/// SQLite, so no text of a message ever reaches this process's own memory as a value.
fn select(conn: &Connection, table: &Table) -> rusqlite::Result<String> {
    let Table {
        name,
        sessions,
        is_other,
        is_reply,
    } = table;
    let created = if db::has_column(conn, name, "time_created")? {
        "m.time_created"
    } else {
        "NULL"
    };
    let folder = if db::has_column(conn, sessions, "directory")? {
        format!("(SELECT s.directory FROM {sessions} AS s WHERE s.id = m.session_id)")
    } else {
        "NULL".into()
    };
    Ok(format!(
        "SELECT m.rowid, m.id, m.session_id, {created}, {folder},
           CASE
             WHEN {is_other} THEN NULL
             WHEN typeof(m.data) <> 'text' OR NOT json_valid(m.data) THEN 0
             WHEN {is_reply} THEN json_object(
               'model', json_object(
                 'id', m.data -> '$.model.id', 'modelID', m.data -> '$.model.modelID',
                 'providerID', m.data -> '$.model.providerID'),
               'modelID', m.data -> '$.modelID', 'providerID', m.data -> '$.providerID',
               'time', m.data -> '$.time', 'tokens', m.data -> '$.tokens',
               'cost', m.data -> '$.cost', 'status', m.data -> '$.status',
               'path', json_object('cwd', m.data -> '$.path.cwd'))
           END
         FROM {name} AS m"
    ))
}

fn id_hash(row: &Row, column: usize) -> rusqlite::Result<u64> {
    let id = row.get_ref(column)?;
    Ok(stable_hash(&[id.as_str().unwrap_or_default()]))
}

fn found(row: &Row) -> rusqlite::Result<Found> {
    use rusqlite::types::ValueRef;
    let string = |column| -> rusqlite::Result<Option<String>> {
        let v = row.get_ref(column)?;
        Ok(v.as_str()
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_string))
    };
    let created = match row.get_ref(3)? {
        ValueRef::Integer(t) => Some(t),
        ValueRef::Real(t) => Some(t as i64),
        _ => None,
    };
    let (message, malformed, bytes) = match row.get_ref(5)? {
        ValueRef::Text(json) => {
            let message = serde_json::from_slice::<Message>(json).ok();
            let malformed = message.is_none();
            (message, malformed, json.len())
        }
        ValueRef::Integer(_) => (None, true, 0),
        _ => (None, false, 0),
    };
    Ok(Found {
        row: row.get(0)?,
        id: id_hash(row, 1)?,
        message,
        malformed,
        bytes,
        around: Around {
            created,
            session: string(2)?,
            folder: string(4)?,
        },
    })
}

// ---- the files before the database ---------------------------------------------------------

/// `storage/message/<session>/<message>.json`. The whole tree shares one mark, so its fields have
/// a meaning of their own here.
struct TreeMark {
    /// When the last complete read began. A folder without a recent change is passed over.
    read: i64,
    /// Complete reads in a row that met a file they could not open.
    failed: u64,
    /// A read that was not finished: when it began, and the last folder it got to.
    going_on: Option<(i64, String)>,
}

impl TreeMark {
    const NEVER: i64 = i64::MIN / 2;

    fn load(mark: Option<FileMark>) -> Self {
        let mark = mark.unwrap_or(FileMark {
            modified: Self::NEVER,
            ..FileMark::default()
        });
        Self {
            read: mark.modified,
            failed: mark.offset,
            going_on: mark.state.map(|folder| (mark.created, folder)),
        }
    }

    fn save(self) -> FileMark {
        let (created, state) = self.going_on.unzip();
        FileMark {
            modified: self.read,
            offset: self.failed,
            created: created.unwrap_or(0),
            state,
            ..FileMark::default()
        }
    }
}

fn scan_files(root: &Path, sink: &mut dyn ScanSink, outcome: &mut ScanOutcome) {
    let dir = root.join("storage").join("message");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let key = dir.to_string_lossy().into_owned();
    let saved = sink.mark(&key);
    let first = saved.is_none();
    let mark = TreeMark::load(saved);
    let (started, after) = match mark.going_on {
        Some((started, folder)) => (started, Some(folder)),
        None => (db::ms(Ok(SystemTime::now())), None),
    };
    // two seconds: the coarsest clock of a file system
    let since = mark.read - 2000;
    let changed_after =
        |e: &DirEntry, t: i64| e.metadata().map_or(true, |m| db::ms(m.modified()) >= t);

    // in name order, so that a read can go on where the last one stopped
    let mut sessions: Vec<(String, DirEntry)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| changed_after(e, since - FILE_OPEN_FOR_MS))
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e)))
        .filter(|(name, _)| after.as_ref().is_none_or(|after| name > after))
        .collect();
    sessions.sort_by(|a, b| a.0.cmp(&b.0));

    let unreadable = outcome.unreadable;
    let (mut read, mut unsaved) = (0, 0);
    for (session, folder) in sessions {
        let Ok(files) = std::fs::read_dir(folder.path()) else {
            outcome.unreadable += 1;
            continue;
        };
        for file in files.flatten() {
            if sink.cancelled() {
                return;
            }
            let path = file.path();
            if path.extension().is_none_or(|e| e != "json")
                || !file.file_type().is_ok_and(|t| t.is_file())
            {
                continue;
            }
            outcome.files += 1;
            if changed_after(&file, since) {
                read += 1;
                unsaved += 1;
                read_file(&path, &session, sink, outcome);
            }
        }
        if unsaved >= PAGE {
            unsaved = 0;
            let going_on = TreeMark {
                going_on: Some((started, session)),
                ..mark
            };
            sink.done(&key, going_on.save());
        }
    }
    let failed = outcome.unreadable > unreadable;
    let mark = if failed && mark.failed < RETRIES {
        TreeMark {
            read: mark.read,
            failed: mark.failed + 1,
            going_on: None,
        }
    } else if first || failed || read > 0 || after.is_some() {
        TreeMark {
            read: started,
            failed: 0,
            going_on: None,
        }
    } else {
        return; // nothing new: no need to save that
    };
    sink.done(&key, mark.save());
}

fn read_file(path: &Path, session: &str, sink: &mut dyn ScanSink, outcome: &mut ScanOutcome) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_FILE) {
        outcome.malformed += 1;
        return;
    }
    let Ok(json) = std::fs::read(path) else {
        outcome.unreadable += 1;
        return;
    };
    outcome.files_read += 1;
    outcome.bytes_read += json.len() as u64;
    let Ok(message) = serde_json::from_slice::<Message>(&json) else {
        // half written: its date changes again when it is finished
        outcome.malformed += 1;
        return;
    };
    let around = Around {
        session: Some(session.to_string()),
        ..Around::default()
    };
    match message.into_reply(around) {
        Reply::Used(record) => sink.push(record),
        Reply::Malformed => outcome.malformed += 1,
        Reply::Nothing => {}
    }
}

#[cfg(test)]
mod tests {
    use super::db::testing::{scan, tool, Folder};
    use super::*;
    use crate::usage::sources::MemorySink;
    use serde_json::json;

    const T0: i64 = 1_790_000_000_000;

    fn source(folder: &Folder) -> OpenCode {
        OpenCode {
            roots: vec![folder.0.clone()],
        }
    }

    fn sink() -> MemorySink {
        MemorySink {
            now: T0 + 3_600_000,
            ..MemorySink::default()
        }
    }

    /// The tables as OpenCode makes them, without the columns nobody reads.
    fn create(folder: &Folder, name: &str) -> Connection {
        let conn = tool(&folder.0.join(name), "wal");
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT NOT NULL, title TEXT);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
               time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT NOT NULL);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
               type TEXT NOT NULL, seq INTEGER NOT NULL, time_created INTEGER NOT NULL,
               time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             INSERT INTO session VALUES ('ses_1', 'C:\\Code\\Shop', 'secret title');
             INSERT INTO session_v2 VALUES ('ses_1', 'C:\\Code\\Shop');",
        )
        .unwrap();
        conn
    }

    /// A finished reply of `input` + 10 output + 5 thinking tokens.
    fn reply(t: i64, input: u64) -> Value {
        json!({
            "role": "assistant", "modelID": "claude-opus-5-5", "providerID": "anthropic",
            "time": { "created": t, "completed": t + 900 }, "cost": 0.25,
            "tokens": { "input": input, "output": 10, "reasoning": 5,
                "cache": { "read": 700, "write": 30 } },
            "path": { "cwd": "D:\\Elsewhere", "root": "/" }, "summary": "secret text"
        })
    }

    fn put(conn: &Connection, id: &str, data: &Value) {
        conn.execute(
            "INSERT OR REPLACE INTO message VALUES (?1, 'ses_1', ?2, ?2, ?3)",
            rusqlite::params![id, T0, data.to_string()],
        )
        .unwrap();
    }

    fn put_v2(conn: &Connection, id: &str, kind: &str, data: &Value) {
        conn.execute(
            "INSERT INTO session_message VALUES (?1, 'ses_1', ?2, 1, ?3, ?3, ?4)",
            rusqlite::params![id, kind, T0, data.to_string()],
        )
        .unwrap();
    }

    fn keys(records: &[UsageRecord]) -> std::collections::BTreeSet<u64> {
        records.iter().map(|r| r.key.unwrap()).collect()
    }

    fn inputs(records: &[UsageRecord]) -> Vec<u64> {
        records.iter().map(|r| r.tokens.input).collect()
    }

    #[test]
    fn a_reply_becomes_a_record() {
        let folder = Folder::new();
        let conn = create(&folder, "opencode.db");
        put(
            &conn,
            "msg_0",
            &json!({ "role": "user", "time": { "created": T0 } }),
        );
        put(&conn, "msg_1", &reply(T0 + 1, 100));
        let (outcome, records) = scan(&source(&folder), &mut sink());
        assert_eq!((outcome.files, outcome.files_read), (1, 1));
        assert_eq!((outcome.malformed, outcome.unreadable), (0, 0));
        assert_eq!(
            records,
            [UsageRecord {
                t: T0 + 1,
                provider: ProviderKind::OpenCode,
                model: "claude-opus-5-5".into(),
                price_model: None,
                project: db::project_of("c:/code/Shop"),
                session: Some(stable_hash(&["opencode", "ses_1"])),
                tokens: Tokens {
                    input: 100,
                    output: 15,
                    cache_read: 700,
                    cache_write_5m: 30,
                    cache_write_1h: 0,
                },
                reasoning: 5,
                speed: Speed::Standard,
                reported_usd: Some(0.25),
                key: records[0].key,
            }]
        );
    }

    #[test]
    fn opencode_2_rows_count_and_so_does_a_compaction() {
        let folder = Folder::new();
        let conn = create(&folder, "opencode-next.db");
        let data = |t: i64| {
            json!({
                "model": { "id": "gpt-6-sol", "providerID": "openai", "variant": "high" },
                "time": { "created": t, "completed": t + 5 }, "cost": 0,
                "tokens": { "input": 9, "output": 1, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
                "content": [{ "type": "text", "text": "secret" }]
            })
        };
        put_v2(&conn, "a", "assistant", &data(T0 + 1));
        put_v2(&conn, "b", "compaction", &data(T0 + 2));
        put_v2(&conn, "c", "user", &data(T0 + 3));
        // a row of another kind is not even looked at
        conn.execute(
            "INSERT INTO session_message VALUES ('d', 'ses_1', 'user', 1, 1, 1, 'no json')",
            [],
        )
        .unwrap();
        let (outcome, records) = scan(&source(&folder), &mut sink());
        assert_eq!(outcome.malformed, 0);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].t, T0 + 2);
        assert!(records.iter().all(|r| r.model == "gpt-6-sol"
            && r.reported_usd.is_none()
            && r.project.as_ref().is_some_and(|p| p.name == "Shop")));
    }

    #[test]
    fn copies_of_a_reply_have_the_same_key() {
        let folder = Folder::new();
        // in a file, moved to the first table, moved on to the second, forked under a new id, and
        // in another channel's database
        let session = folder.0.join("storage").join("message").join("ses_1");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("msg_1.json"), reply(T0 + 1, 100).to_string()).unwrap();
        let conn = create(&folder, "opencode.db");
        put(&conn, "msg_1", &reply(T0 + 1, 100));
        put(&conn, "msg_fork", &reply(T0 + 1, 100));
        let mut v2 = reply(T0 + 1, 100);
        v2["model"] = json!({ "id": v2["modelID"], "providerID": v2["providerID"] });
        for old in ["role", "modelID", "providerID"] {
            v2.as_object_mut().unwrap().remove(old);
        }
        put_v2(&conn, "msg_1", "assistant", &v2);
        put(
            &create(&folder, "opencode-beta.db"),
            "msg_1",
            &reply(T0 + 1, 100),
        );
        // another reply
        put(&conn, "msg_2", &reply(T0 + 2, 100));

        let (outcome, records) = scan(&source(&folder), &mut sink());
        assert_eq!(outcome.files_read, 3);
        assert_eq!(records.len(), 6);
        assert_eq!(keys(&records).len(), 2);
    }

    #[test]
    fn only_new_and_changed_rows_are_read_again() {
        let folder = Folder::new();
        let conn = create(&folder, "opencode.db");
        // more than a page, the first reply still being written
        let mut open = reply(T0, 1);
        open["time"].as_object_mut().unwrap().remove("completed");
        put(&conn, "open", &open);
        conn.execute_batch("BEGIN").unwrap();
        for n in 1..=2500 {
            put(&conn, &format!("msg_{n}"), &reply(T0 + n, 100));
        }
        conn.execute_batch("COMMIT").unwrap();
        let source = source(&folder);
        let mut sink = sink();
        let (_, records) = scan(&source, &mut sink);
        assert_eq!(keys(&records).len(), 2501);

        let (outcome, records) = scan(&source, &mut sink);
        assert_eq!(
            (outcome.files, outcome.files_read, records.len()),
            (1, 0, 0)
        );

        // one new reply, and one more word in the open one
        put(&conn, "msg_new", &reply(T0 + 9000, 100));
        open["tokens"]["input"] = json!(2);
        conn.execute(
            "UPDATE message SET data = ?1 WHERE id = 'open'",
            [open.to_string()],
        )
        .unwrap();
        let (_, records) = scan(&source, &mut sink);
        assert_eq!(records.len(), 1 + OVERLAP as usize + 1);
        assert_eq!(records[0].tokens.input, 2);
        assert_eq!(records.last().unwrap().t, T0 + 9000);

        // it ends, and is then left alone
        open["time"]["completed"] = json!(T0 + 10_000);
        conn.execute(
            "UPDATE message SET data = ?1 WHERE id = 'open'",
            [open.to_string()],
        )
        .unwrap();
        assert!(inputs(&scan(&source, &mut sink).1).contains(&2));
        put(&conn, "msg_newer", &reply(T0 + 9001, 100));
        assert!(!inputs(&scan(&source, &mut sink).1).contains(&2));
    }

    #[test]
    fn a_stopped_read_goes_on_where_it_was() {
        let folder = Folder::new();
        let conn = create(&folder, "opencode.db");
        conn.execute_batch("BEGIN").unwrap();
        for n in 1..=1500 {
            put(&conn, &format!("msg_{n}"), &reply(T0 + n, 100));
        }
        conn.execute_batch("COMMIT").unwrap();
        let mut sink = sink();
        let (mut outcome, mut state) = (ScanOutcome::default(), None);
        // the app closes after the first page
        let path = folder.0.join("opencode.db");
        db::scan_database(
            &path,
            &mut sink,
            &mut outcome,
            |conn, s: &mut Tables, batch, _| {
                if state.is_some() {
                    return Ok(Step::Stopped);
                }
                state = Some(());
                read_database(conn, s, batch, T0, &|| false)
            },
        );
        let first = std::mem::take(&mut sink.records);
        assert_eq!(first.len(), PAGE + OVERLAP as usize);
        let (_, rest) = scan(&source(&folder), &mut sink);
        assert_eq!(rest.len(), 1500 - PAGE);
        assert_eq!(keys(&[first, rest].concat()).len(), 1500);
    }

    #[test]
    fn a_table_with_other_rows_is_read_from_the_start() {
        let folder = Folder::new();
        let conn = create(&folder, "opencode.db");
        for n in 1..=200 {
            put(&conn, &format!("msg_{n}"), &reply(T0 + n, 100));
        }
        let source = source(&folder);
        let mut sink = sink();
        assert_eq!(scan(&source, &mut sink).1.len(), 200);
        // Old sessions are deleted, and an update of OpenCode copies the table, which numbers its
        // rows anew.
        conn.execute_batch(
            "CREATE TABLE copy (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
               time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             INSERT INTO copy SELECT * FROM message WHERE rowid > 100 ORDER BY rowid;
             DROP TABLE message; ALTER TABLE copy RENAME TO message;",
        )
        .unwrap();
        for n in 201..=310 {
            put(&conn, &format!("msg_{n}"), &reply(T0 + n, 100));
        }
        let (_, records) = scan(&source, &mut sink);
        assert_eq!(keys(&records).len(), 210);

        // everything deleted
        conn.execute_batch("DELETE FROM message").unwrap();
        assert_eq!(scan(&source, &mut sink).1.len(), 0);
        put(&conn, "msg_a", &reply(T0 + 400, 100));
        assert_eq!(scan(&source, &mut sink).1.len(), 1);
    }

    #[test]
    fn a_zero_cost_is_unknown_unless_the_model_is_free() {
        let record = |provider: &str, model: &str, cost: Value| {
            let mut m = reply(T0, 100);
            m["providerID"] = json!(provider);
            m["modelID"] = json!(model);
            m["cost"] = cost;
            let m: Message = serde_json::from_value(m).unwrap();
            match m.into_reply(Around::default()) {
                Reply::Used(record) => record,
                _ => panic!("no record"),
            }
        };
        for (provider, model, cost, usd) in [
            ("anthropic", "claude-opus-5-5", json!(0), None),
            ("anthropic", "claude-opus-5-5", json!(1.5), Some(1.5)),
            ("anthropic", "claude-opus-5-5", json!(-1), None),
            ("anthropic", "claude-opus-5-5", json!("1"), None),
            ("anthropic", "claude-opus-5-5", Value::Null, None),
            ("opencode", "kimi-k3-free", json!(0), Some(0.0)),
            ("opencode", "big-pickle", json!(0), Some(0.0)),
            ("opencode", "kimi-k3", json!(0), None),
            ("opencode-go", "beam-contributor", json!(0), Some(0.0)),
            ("opencode-go", "big-pickle", json!(0), None),
            ("somewhere", "llama-free", json!(0), None),
        ] {
            let name = format!("{provider}/{model} {cost}");
            assert_eq!(record(provider, model, cost).reported_usd, usd, "{name}");
        }
        for (provider, model, price_model) in [
            ("anthropic", "claude-opus-5-5", None),
            ("opencode-go", "glm-5.4", Some("opencode_go/glm-5.4")),
            (
                "github-copilot",
                "claude-opus-5.5",
                Some("github_copilot/claude-opus-5.5"),
            ),
            ("google", "gemini-4-argon", Some("gemini/gemini-4-argon")),
            ("zai-coding-plan", "glm-5.4", Some("zai/glm-5.4")),
            ("ollama", "gpt-oss:20b", Some("ollama/gpt-oss:20b")),
        ] {
            let record = record(provider, model, json!(0));
            assert_eq!(record.price_model.as_deref(), price_model);
            assert_eq!(record.model, model);
        }
    }

    #[test]
    fn strange_rows_are_skipped_and_counted() {
        let folder = Folder::new();
        let conn = create(&folder, "opencode.db");
        let mut n = 0;
        let mut add = |change: &dyn Fn(&mut Value)| {
            n += 1;
            let mut data = reply(T0 + n, 100);
            change(&mut data);
            put(&conn, &format!("msg_{n}"), &data);
        };
        // nothing used, which is no error
        add(&|m| m["tokens"] = json!({}));
        add(&|m| m["tokens"] = json!("many"));
        add(&|m| m["role"] = json!("system"));
        // these are left with a cost only
        for m in ["msg_1", "msg_2"] {
            conn.execute(
                "UPDATE message SET data = json_remove(data, '$.cost') WHERE id = ?1",
                [m],
            )
            .unwrap();
        }
        // nonsense
        add(&|m| m["modelID"] = json!(7));
        add(&|m| m["tokens"]["input"] = json!(u64::MAX));
        add(&|m| m["time"] = json!({ "created": 12 }));
        add(&|m| m["modelID"] = json!("x".repeat(5000)));
        conn.execute_batch(
            "INSERT INTO message VALUES ('x1', 'ses_1', 1, 1, '{\"role\":');
             INSERT INTO message VALUES ('x2', 'ses_1', 1, 1, x'00ff');
             INSERT INTO message VALUES ('x3', 'ses_1', 1, 1, 12);
             INSERT INTO message VALUES ('x4', 'ses_1', 1, 1, '[1, 2]');
             INSERT INTO message VALUES (x'ff', x'fe', 'soon', 1, '{}');",
        )
        .unwrap();
        // and still counted: another kind of number, a session nobody knows
        add(&|m| m["tokens"]["output"] = json!(10.0));
        conn.execute(
            "UPDATE message SET session_id = 'gone' WHERE id = 'msg_8'",
            [],
        )
        .unwrap();
        let (outcome, records) = scan(&source(&folder), &mut sink());
        assert_eq!(outcome.unreadable, 0);
        assert_eq!(outcome.malformed, 4 + 2);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].tokens.output, 15);
        assert_eq!(records[0].project.as_ref().unwrap().name, "Elsewhere");
    }

    #[test]
    fn a_database_without_the_expected_tables_or_columns_is_fine() {
        let folder = Folder::new();
        tool(&folder.0.join("opencode-empty.db"), "wal")
            .execute_batch("CREATE TABLE something (id)")
            .unwrap();
        // the first databases had neither times nor sessions with a folder
        let old = tool(&folder.0.join("opencode.db"), "delete");
        old.execute_batch("CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT)")
            .unwrap();
        old.execute(
            "INSERT INTO message VALUES ('m', 's', ?1)",
            [reply(T0, 100).to_string()],
        )
        .unwrap();
        let (outcome, records) = scan(&source(&folder), &mut sink());
        assert_eq!((outcome.files, outcome.unreadable), (2, 0));
        assert_eq!(records.len(), 1);
    }

    #[test]
    fn only_opencodes_own_databases_are_opened() {
        for (name, is) in [
            ("opencode.db", true),
            ("opencode-next.db", true),
            ("opencode-pr-12.3_a.db", true),
            ("opencode.db-wal", false),
            ("opencode-.db", false),
            ("opencode-next.db.bak", false),
            ("other.db", false),
        ] {
            assert_eq!(is_database(name), is, "{name}");
        }
    }

    #[test]
    fn message_files_are_read_once() {
        let folder = Folder::new();
        let tree = folder.0.join("storage").join("message");
        let write = |session: &str, name: &str, text: String| {
            std::fs::create_dir_all(tree.join(session)).unwrap();
            std::fs::write(tree.join(session).join(name), text).unwrap();
        };
        write("ses_a", "msg_1.json", reply(T0 + 1, 100).to_string());
        write("ses_a", "msg_2.json", "{ half".into());
        write("ses_a", "note.txt", "not a message".into());
        write("ses_b", "msg_3.json", reply(T0 + 3, 100).to_string());
        let source = source(&folder);
        let mut sink = sink();
        let (outcome, records) = scan(&source, &mut sink);
        assert_eq!((outcome.files_read, outcome.malformed), (3, 1));
        assert_eq!(records.len(), 2);
        assert_eq!(
            records[0].session,
            Some(stable_hash(&["opencode", "ses_a"]))
        );
        assert_eq!(records[0].project.as_ref().unwrap().name, "Elsewhere");
        assert_eq!(sink.marks.len(), 1);

        // as if that had been an hour ago
        let later = |sink: &mut MemorySink| {
            let mark = sink.marks.values_mut().next().unwrap();
            mark.modified += 3_600_000;
        };
        later(&mut sink);
        assert_eq!(scan(&source, &mut sink).0.files_read, 0);

        // a file from after the mark
        let file = std::fs::File::create(tree.join("ses_b").join("msg_4.json")).unwrap();
        std::io::Write::write_all(&mut &file, reply(T0 + 4, 100).to_string().as_bytes()).unwrap();
        file.set_modified(SystemTime::now() + std::time::Duration::from_secs(7200))
            .unwrap();
        drop(file);
        let (outcome, records) = scan(&source, &mut sink);
        assert_eq!((outcome.files_read, records.len()), (1, 1));
        assert_eq!(records[0].t, T0 + 4);
    }

    #[test]
    fn a_long_read_of_message_files_goes_on_and_a_failed_one_is_repeated() {
        let mark = |read, failed, going_on| TreeMark {
            read,
            failed,
            going_on,
        };
        for m in [
            mark(5, 0, None),
            mark(TreeMark::NEVER, 1, Some((7, "ses_a".to_string()))),
        ] {
            let saved = m.save();
            assert_eq!(TreeMark::load(Some(saved.clone())).save(), saved);
        }

        let folder = Folder::new();
        for session in ["ses_a", "ses_b"] {
            let dir = folder.0.join("storage").join("message").join(session);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("m.json"), reply(T0, 100).to_string()).unwrap();
        }
        let mut sink = sink();
        let key = folder.0.join("storage").join("message");
        let key = key.to_string_lossy().into_owned();
        let half = mark(TreeMark::NEVER, 0, Some((7, "ses_a".to_string()))).save();
        sink.marks.insert(key.clone(), half);
        assert_eq!(scan(&source(&folder), &mut sink).1.len(), 1);
        let done = &sink.marks[&key];
        assert_eq!((done.modified, &done.state), (7, &None));
    }
}
