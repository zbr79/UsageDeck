//! Antigravity: one SQLite database per conversation, with protobuf blobs.
//!
//! Each request to a model is recorded twice: in `gen_metadata` (one row per generation, with the
//! model's name) and in the `metadata` of the row of `steps` it led to. Attempts that failed and
//! were tried again have a usage of their own, in both places. Every usage names the response it
//! belongs to, and that is what makes them one.
//!
//! The format is not documented. These are the fields that are read, by number; everything else,
//! the prompts among it, is stepped over without a look:
//!
//! ```text
//! gen_metadata.data     1 { 3 model id, 4 usage, 9 { 4 time }, 17* { 2 usage }, 19 name, 21 name }
//! steps.metadata        1 time, 8 time, 9 usage, 24 { 1 model id, 8 name, 12 name }, 28* { 2 usage }
//! usage                 1 model id, 2 input, 3 output, 4 cache write, 5 cache read, 9 thinking,
//!                       10 answer, 7 | 11 | 12 ids
//! time                  1 seconds, 2 nanoseconds
//! trajectory_metadata_blob.data   1* { 1 | 2 workspace as file:// URI }, 2 time
//! ```

use super::db::{self, Batch, Step};
use super::{LogSource, ScanOutcome, ScanSink};
use crate::pricing::Tokens;
use crate::usage::{stable_hash, Project, Speed, UsageRecord};
use crate::view::ProviderKind;
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Rows per statement, so per read transaction. A generation can be large: it holds the prompt.
const PAGE: usize = 64;
/// Rows read again before the newest one known: a row is written when its request starts and
/// filled in when it ends.
const GENERATION_OVERLAP: usize = 8;
const STEP_OVERLAP: usize = 64;

pub struct Antigravity {
    folders: Vec<PathBuf>,
}

impl Antigravity {
    pub fn new() -> Self {
        let mut bases = Vec::new();
        if let Some(moved) = db::folder_in("GEMINI_CLI_HOME") {
            bases.push(moved.join(".gemini"));
            bases.push(moved);
        }
        bases.extend(db::home().map(|h| h.join(".gemini")));
        Self::under(&bases)
    }

    fn under(bases: &[PathBuf]) -> Self {
        let mut folders = Vec::new();
        for base in bases {
            for app in ["antigravity-cli", "antigravity"] {
                let folder = base.join(app).join("conversations");
                if !folders.contains(&folder) {
                    folders.push(folder);
                }
            }
        }
        Self { folders }
    }
}

impl LogSource for Antigravity {
    fn id(&self) -> &'static str {
        "antigravity"
    }
    fn label(&self) -> &'static str {
        "Antigravity"
    }
    fn provider(&self) -> ProviderKind {
        ProviderKind::Antigravity
    }
    fn version(&self) -> u32 {
        1
    }
    fn roots(&self) -> Vec<PathBuf> {
        self.folders.clone()
    }

    fn scan(&self, sink: &mut dyn ScanSink) -> ScanOutcome {
        let mut outcome = ScanOutcome::default();
        for folder in &self.folders {
            for path in db::databases_in(folder, |name| name.ends_with(".db")) {
                if sink.cancelled() {
                    return outcome;
                }
                outcome.files += 1;
                db::scan_database(
                    &path,
                    sink,
                    &mut outcome,
                    |conn, state, batch, cancelled| {
                        read_conversation(conn, &Conversation::of(&path), state, batch, cancelled)
                    },
                );
            }
        }
        outcome
    }
}

/// What the file itself says about a conversation.
struct Conversation {
    /// The conversation's id, which is the file's name.
    id: String,
    modified: i64,
}

impl Conversation {
    fn of(path: &Path) -> Self {
        Self {
            id: path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            modified: std::fs::metadata(path).map_or(0, |m| db::ms(m.modified())),
        }
    }
}

// ---- protobuf ------------------------------------------------------------------------------

/// The bytes are not a message of the expected shape.
#[derive(Debug, PartialEq)]
struct Malformed;

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

fn varint(bytes: &mut &[u8]) -> Result<u64, Malformed> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first().ok_or(Malformed)?;
        *bytes = rest;
        // the tenth byte has room for one bit
        if shift == 63 && byte > 1 {
            return Err(Malformed);
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(Malformed)
}

/// Call `each` with every number and length-delimited field of a message, in order. It does not
/// go into nested messages by itself, so no input can make it recurse.
fn fields<'a>(
    mut bytes: &'a [u8],
    mut each: impl FnMut(u64, Field<'a>) -> Result<(), Malformed>,
) -> Result<(), Malformed> {
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        let number = tag >> 3;
        if number == 0 {
            return Err(Malformed);
        }
        let length = match tag & 7 {
            0 => {
                each(number, Field::Number(varint(&mut bytes)?))?;
                continue;
            }
            1 => 8,
            2 => usize::try_from(varint(&mut bytes)?).map_err(|_| Malformed)?,
            5 => 4,
            _ => return Err(Malformed),
        };
        let (value, rest) = bytes.split_at_checked(length).ok_or(Malformed)?;
        bytes = rest;
        if tag & 7 == 2 {
            each(number, Field::Bytes(value))?;
        }
    }
    Ok(())
}

/// Text of at most `max` bytes. None for anything else.
fn short_text(bytes: &[u8], max: usize) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    (!text.is_empty() && text.len() <= max && !text.contains(char::is_control)).then_some(text)
}

fn name_in(bytes: &[u8]) -> Option<String> {
    short_text(bytes, db::MAX_MODEL_LEN).map(model_name)
}

/// A timestamp in ms. None when it is empty.
fn time(bytes: &[u8]) -> Result<Option<i64>, Malformed> {
    let (mut seconds, mut nanos) = (0, 0);
    fields(bytes, |n, f| {
        match (n, f) {
            (1, Field::Number(v)) => seconds = v,
            (2, Field::Number(v)) => nanos = v,
            _ => {}
        }
        Ok(())
    })?;
    let ms = seconds
        .checked_mul(1000)
        .and_then(|ms| ms.checked_add(nanos / 1_000_000))
        .and_then(|ms| i64::try_from(ms).ok());
    Ok(ms.filter(|t| db::plausible_time(*t)))
}

/// The tokens of one attempt at one request.
#[derive(Clone, Debug, Default, PartialEq)]
struct Usage {
    model: u64,
    tokens: Tokens,
    reasoning: u64,
    ids: Vec<Id>,
}

/// One of the ids a request goes by: how telling it is (0 is the response's own), and its hash.
type Id = (u8, u64);
/// The rank of the id made up for a request without one.
const COUNTS_ONLY: u8 = 3;

fn usage(bytes: &[u8]) -> Result<Usage, Malformed> {
    let mut u = Usage::default();
    let (mut output, mut thinking, mut answer) = (0u64, 0u64, 0u64);
    let mut ids = Vec::new();
    fields(bytes, |n, f| {
        match (n, f) {
            (1, Field::Number(v)) => u.model = v,
            (2, Field::Number(v)) => u.tokens.input = v,
            (3, Field::Number(v)) => output = v,
            (4, Field::Number(v)) => u.tokens.cache_write_5m = v,
            (5, Field::Number(v)) => u.tokens.cache_read = v,
            (9, Field::Number(v)) => thinking = v,
            (10, Field::Number(v)) => answer = v,
            (7 | 11 | 12, Field::Bytes(b)) => {
                let rank = match n {
                    11 => 0,
                    12 => 1,
                    _ => 2,
                };
                // one id can stand in several fields, so the field is not part of the hash
                let id = short_text(b, 512).map(|id| stable_hash(&["antigravity", id]));
                ids.extend(id.map(|id| (rank, id)));
            }
            _ => {}
        }
        Ok(())
    })?;
    // the total can be missing while its two parts are there
    u.tokens.output = output.max(thinking.saturating_add(answer));
    u.reasoning = thinking.min(u.tokens.output);
    ids.sort_unstable();
    u.ids = ids;
    if !db::plausible_tokens(&u.tokens) {
        return Err(Malformed);
    }
    Ok(u)
}

/// One row of either table.
#[derive(Clone, Debug, Default, PartialEq)]
struct Entry {
    names: Vec<String>,
    model: u64,
    t: Option<i64>,
    usages: Vec<Usage>,
}

impl Entry {
    /// Put together what a row said: `main` is its own usage, `self.usages` the retries'.
    fn finish(mut self, main: Option<Usage>, names: [Option<String>; 2]) -> Self {
        self.names = names.into_iter().flatten().collect();
        if let Some(main) = main {
            if self.model == 0 {
                self.model = main.model;
            }
            self.usages.insert(0, main);
        }
        self
    }

    /// The name that names one model. Placeholders ("MODEL_PLACEHOLDER_M26") do not.
    fn name(&self) -> Option<&str> {
        let names = || self.names.iter().map(String::as_str);
        names()
            .find(|n| is_a_model(n))
            .or_else(|| names().find(|n| !n.starts_with("model-") && !n.starts_with("model_")))
    }

    /// Tells whether a row is still the same one, from what does not change once it is complete.
    fn identity(&self) -> u64 {
        let ids: Vec<String> = self
            .usages
            .iter()
            .flat_map(|u| &u.ids)
            .map(|(_, id)| id.to_string())
            .chain([self.t.unwrap_or(0).to_string()])
            .collect();
        stable_hash(&[&ids.join(" ")])
    }
}

/// The usage in field 2 of a retry.
fn retry(bytes: &[u8], usages: &mut Vec<Usage>) -> Result<(), Malformed> {
    fields(bytes, |n, f| {
        if let (2, Field::Bytes(b)) = (n, f) {
            usages.push(usage(b)?);
        }
        Ok(())
    })
}

fn generation(bytes: &[u8]) -> Result<Entry, Malformed> {
    let mut entry = Entry::default();
    let (mut main, mut names) = (None, [None, None]);
    let mut found = false;
    fields(bytes, |n, f| {
        let (1, Field::Bytes(inner)) = (n, f) else {
            return Ok(());
        };
        found = true;
        fields(inner, |n, f| {
            match (n, f) {
                (3, Field::Number(v)) => entry.model = v,
                (4, Field::Bytes(b)) => main = Some(usage(b)?),
                (9, Field::Bytes(b)) => fields(b, |n, f| {
                    if let (4, Field::Bytes(b)) = (n, f) {
                        entry.t = time(b)?;
                    }
                    Ok(())
                })?,
                (17, Field::Bytes(b)) => retry(b, &mut entry.usages)?,
                (19, Field::Bytes(b)) => names[0] = name_in(b),
                (21, Field::Bytes(b)) => names[1] = name_in(b),
                _ => {}
            }
            Ok(())
        })
    })?;
    if found {
        Ok(entry.finish(main, names))
    } else {
        Err(Malformed)
    }
}

fn step(bytes: &[u8]) -> Result<Entry, Malformed> {
    let mut entry = Entry::default();
    let (mut main, mut names) = (None, [None, None]);
    let (mut started, mut finished) = (None, None);
    fields(bytes, |n, f| {
        match (n, f) {
            (1, Field::Bytes(b)) => started = time(b)?,
            (8, Field::Bytes(b)) => finished = time(b)?,
            (9, Field::Bytes(b)) => main = Some(usage(b)?),
            (24, Field::Bytes(b)) => fields(b, |n, f| {
                match (n, f) {
                    (1, Field::Number(v)) => entry.model = v,
                    (12, Field::Bytes(b)) => names[0] = name_in(b),
                    (8, Field::Bytes(b)) => names[1] = name_in(b),
                    _ => {}
                }
                Ok(())
            })?,
            (28, Field::Bytes(b)) => retry(b, &mut entry.usages)?,
            _ => {}
        }
        Ok(())
    })?;
    entry.t = finished.or(started);
    Ok(entry.finish(main, names))
}

/// When the conversation started, and the folder it works in.
fn trajectory(bytes: &[u8]) -> Result<(Option<i64>, Option<String>), Malformed> {
    let (mut created, mut folder) = (None, None);
    fields(bytes, |n, f| {
        match (n, f) {
            (1, Field::Bytes(b)) if folder.is_none() => {
                // Not seen described anywhere, so nothing but a file URI is taken for a folder,
                // and a message of another shape is no error.
                let _ = fields(b, |n, f| {
                    if let (1 | 2, Field::Bytes(b)) = (n, f) {
                        let found = std::str::from_utf8(b).ok().and_then(folder_of_uri);
                        folder = folder.take().or(found);
                    }
                    Ok(())
                });
            }
            (2, Field::Bytes(b)) => created = time(b)?,
            _ => {}
        }
        Ok(())
    })?;
    Ok((created, folder))
}

/// `file:///c%3A/code/app` as `c:/code/app`.
fn folder_of_uri(uri: &str) -> Option<String> {
    let path = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let [first, tail @ ..] = rest {
        let escaped = match (first, tail) {
            (b'%', [a, b, ..]) => std::str::from_utf8(&[*a, *b])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok()),
            _ => None,
        };
        bytes.push(escaped.unwrap_or(*first));
        rest = if escaped.is_some() { &tail[2..] } else { tail };
    }
    let path = String::from_utf8(bytes).ok()?;
    let drive = matches!(path.as_bytes(), [b'/', d, b':', ..] if d.is_ascii_alphabetic());
    Some(match path.as_bytes() {
        _ if drive => path[1..].to_string(),
        [b'/', ..] => path,
        // the name of another machine, or of a WSL system
        _ => format!("//{path}"),
    })
}

// ---- models --------------------------------------------------------------------------------

/// "Gemini 3 Pro" and "Claude Opus 4.6 (Thinking)" the way the makers write their ids:
/// "gemini-3-pro", "claude-opus-4-6-thinking".
fn model_name(shown: &str) -> String {
    let mut name = String::with_capacity(shown.len());
    for c in shown.to_lowercase().chars() {
        match c {
            ')' => {}
            c if c.is_whitespace() || c == '(' => {
                if !name.ends_with('-') {
                    name.push('-');
                }
            }
            c => name.push(c),
        }
    }
    let name = name.trim_matches('-');
    if !name.starts_with("claude-") {
        return name.to_string();
    }
    let name = name.replace('.', "-");
    // "claude-4-6-opus-thinking": the family goes before the version
    let mut parts: Vec<&str> = name.split('-').collect();
    if let Some(at) = parts
        .iter()
        .position(|p| matches!(*p, "opus" | "sonnet" | "haiku" | "fable"))
    {
        let is_version = |p: &&str| p.bytes().all(|b| b.is_ascii_digit());
        if at > 1 && parts[1..at].iter().all(is_version) {
            let family = parts.remove(at);
            parts.insert(1, family);
        }
    }
    parts.join("-")
}

/// Whether a name says which model it is, and not only "the fast one".
fn is_a_model(name: &str) -> bool {
    let digit_after = |prefix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    digit_after("gemini-")
        || digit_after("claude-opus-")
        || digit_after("claude-sonnet-")
        || digit_after("claude-haiku-")
        || digit_after("claude-fable-")
        || name.starts_with("gpt-")
}

/// Names of model ids seen without one. Only what other trackers agree on; a new model brings its
/// name along in `gen_metadata`.
fn known_model(id: u64) -> Option<&'static str> {
    Some(match id {
        246 => "gemini-2.5-pro",
        312 => "gemini-2.5-flash",
        313 | 329 => "gemini-2.5-flash-thinking",
        330 => "gemini-2.5-flash-lite",
        281 | 282 => "claude-sonnet-4",
        290 | 291 => "claude-opus-4",
        333 | 334 => "claude-sonnet-4-5",
        340 | 341 => "claude-haiku-4-5",
        342 => "gpt-oss-120b-medium",
        1016 | 1036 | 1037 => "gemini-3.1-pro",
        1018 | 1047 | 1084 => "gemini-3-flash-preview",
        1020 => "gemini-3.5-flash-medium",
        1021 => "gemini-3.1-flash-image",
        1026 => "claude-opus-4-6",
        1035 => "claude-sonnet-4-6",
        1050 => "gemini-3.1-flash-lite",
        1071 => "gemini-3.6-flash-high",
        1072 => "gemini-3.6-flash-medium",
        1073 => "gemini-3.6-flash-low",
        1132 | 1133 => "gemini-3.5-flash-high",
        1187 => "gemini-3.5-flash-extra-low",
        1196 | 1266 => "gemini-3.6-flash",
        1298 => "gemini-3.7-flash-high",
        1299 => "gemini-3.7-flash-medium",
        1300 => "gemini-3.7-flash-low",
        1301 => "gemini-3.7-flash-tiered",
        1318 => "gemini-3.8-flash-high",
        1319 => "gemini-3.8-flash-medium",
        1320 => "gemini-3.8-flash-low",
        1322 => "gemini-3.8-flash-tiered",
        1402 => "claude-opus-5-5",
        1417..=1419 => "gemini-4-argon",
        1427 | 1437 => "gemini-4-carbon",
        1525..=1527 => "gemini-4-hydrogen",
        1532 | 1533 => "gemini-4-neon",
        1537 => "gemini-pro-orchestrator-neon",
        1667 => "gemini-pro-orchestrator",
        1669 => "gemini-4-hydrogen-orchestrator",
        1681 => "gemini-pro-orchestrator-argon",
        _ => return None,
    })
}

/// The price list's name: effort and routing variants cost what their model costs. None when it
/// is the name itself.
fn price_model(model: &str) -> Option<String> {
    const VARIANTS: [&str; 12] = [
        "-extra-low",
        "-low",
        "-medium",
        "-high",
        "-tiered",
        "-control",
        "-thinking",
        "-agent",
        "-trial",
        "-orchestrator",
        "-n",
        "-r",
    ];
    // names of a role, not a model
    match model {
        "gemini-3-flash-agent"
        | "gemini-3-flash-agent-a"
        | "gemini-3-flash-agent-b"
        | "gemini-3-flash-a"
        | "gemini-3-flash-b" => return Some("gemini-3.5-flash".into()),
        "gemini-pro-orchestrator" => return Some("gemini-4-carbon".into()),
        "gemini-pro-orchestrator-neon" => return Some("gemini-4-neon".into()),
        "gemini-pro-orchestrator-argon" => return Some("gemini-4-argon".into()),
        _ => {}
    }
    let gemini = model.starts_with("gemini-");
    let base = VARIANTS
        .iter()
        .find_map(|v| model.strip_suffix(v))
        .or_else(|| {
            // only Gemini's: other makers have models that end like this
            ["-b", "-h"]
                .iter()
                .filter(|_| gemini)
                .find_map(|v| model.strip_suffix(v))
        })
        .unwrap_or(model);
    let listed = match base {
        "gemini-3-flash" => "gemini-3-flash-preview",
        "gemini-3-pro" => "gemini-3-pro-preview",
        "gemini-3.1-pro" => "gemini-3.1-pro-preview",
        base => base,
    };
    (listed != model).then(|| listed.to_string())
}

// ---- reading a conversation ----------------------------------------------------------------

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    generations: Progress,
    steps: Progress,
    /// Names the conversation gave to model ids, for rows that have the id only. None: two
    /// different ones.
    models: BTreeMap<u64, Option<String>>,
    /// The ids of the requests that are read again next time, each with the key it was counted
    /// under: a later report of the same request can know more ids, or fewer.
    keys: BTreeMap<u64, u64>,
}

/// Where the next read starts: some rows before the newest one, with what identifies that row. If
/// it is another one by then, the conversation was cut back or rewritten, and is read from its
/// start.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Progress {
    row: i64,
    identity: u64,
}

struct Table {
    name: &'static str,
    column: &'static str,
    overlap: usize,
    parse: fn(&[u8]) -> Result<Entry, Malformed>,
}

const GENERATIONS: Table = Table {
    name: "gen_metadata",
    column: "data",
    overlap: GENERATION_OVERLAP,
    parse: generation,
};
const STEPS: Table = Table {
    name: "steps",
    column: "metadata",
    overlap: STEP_OVERLAP,
    parse: step,
};

struct Found {
    row: i64,
    idx: i64,
    entry: Entry,
}

/// The rows of a table from `progress` on. None: the app is closing.
fn read_table(
    conn: &Connection,
    table: &Table,
    progress: &mut Progress,
    batch: &mut Batch,
    cancelled: &dyn Fn() -> bool,
) -> rusqlite::Result<Option<Vec<Found>>> {
    let mut found: Vec<Found> = Vec::new();
    if !db::has_table(conn, table.name)? {
        return Ok(Some(found));
    }
    // The type is asked for apart, so that text or a number in the column is never loaded.
    let mut stmt = conn.prepare(&format!(
        "SELECT rowid, idx, typeof({0}), CASE typeof({0}) WHEN 'blob' THEN {0} END
         FROM {1} WHERE rowid >= ?1 ORDER BY rowid LIMIT {PAGE}",
        table.column, table.name
    ))?;
    let mut malformed = 0;
    let mut from = progress.row;
    let mut checked = progress.row == 0;
    loop {
        if cancelled() {
            return Ok(None);
        }
        let mut rows = stmt.query([from])?;
        let mut read = 0;
        let mut last = from;
        while let Some(row) = rows.next()? {
            read += 1;
            last = row.get(0)?;
            let entry = match row.get_ref(3)? {
                ValueRef::Blob(b) => {
                    batch.bytes += b.len() as u64;
                    (table.parse)(b).ok()
                }
                _ if row.get_ref(2)?.as_str().is_ok_and(|t| t == "null") => Some(Entry::default()),
                _ => None,
            };
            malformed += usize::from(entry.is_none());
            let idx = row.get_ref(1)?.as_i64().unwrap_or(last);
            found.push(Found {
                row: last,
                idx,
                entry: entry.unwrap_or_default(),
            });
        }
        if !checked {
            checked = true;
            let same = found
                .first()
                .is_some_and(|f| f.row == progress.row && f.entry.identity() == progress.identity);
            if !same {
                found.clear();
                malformed = 0;
                from = 0;
                continue;
            }
        }
        if read < PAGE {
            break;
        }
        from = last.saturating_add(1);
    }
    batch.malformed += malformed;
    *progress = found
        .get(found.len().saturating_sub(table.overlap))
        .map_or_else(Progress::default, |f| Progress {
            row: f.row,
            identity: f.entry.identity(),
        });
    Ok(Some(found))
}

/// How well a model's name is known, worst first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Naming {
    Unknown,
    /// Its number, or a name that is no model's.
    Vague,
    /// From the list above.
    Listed,
    /// From another row of the conversation with the same model id.
    Learned,
    /// The row says it.
    Own,
}

/// One request, put together from every place that mentions it.
struct Request {
    /// Most telling first, never empty.
    ids: Vec<Id>,
    key: u64,
    tokens: Tokens,
    reasoning: u64,
    naming: Naming,
    model: String,
    t: Option<i64>,
    /// One of its reports is in a row that is read again next time.
    again: bool,
}

impl Request {
    /// Two reports of the same request: the fuller count of each kind, the better name and the
    /// earlier time.
    fn merge(&mut self, other: Request) {
        let (a, b) = (&mut self.tokens, &other.tokens);
        a.input = a.input.max(b.input);
        a.output = a.output.max(b.output);
        a.cache_read = a.cache_read.max(b.cache_read);
        a.cache_write_5m = a.cache_write_5m.max(b.cache_write_5m);
        self.reasoning = self.reasoning.max(other.reasoning);
        if other.naming > self.naming {
            self.naming = other.naming;
            self.model = other.model;
        }
        self.t = match (self.t, other.t) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.again |= other.again;
        for id in other.ids {
            if !self.ids.contains(&id) {
                self.ids.push(id);
            }
        }
        self.ids.sort_unstable();
    }
}

fn read_conversation(
    conn: &Connection,
    conversation: &Conversation,
    state: &mut State,
    batch: &mut Batch,
    cancelled: &dyn Fn() -> bool,
) -> rusqlite::Result<Step> {
    let mut read =
        |table, progress: &mut Progress| read_table(conn, table, progress, batch, cancelled);
    let Some(generations) = read(&GENERATIONS, &mut state.generations)? else {
        return Ok(Step::Stopped);
    };
    let Some(steps) = read(&STEPS, &mut state.steps)? else {
        return Ok(Step::Stopped);
    };
    for Found { entry, .. } in generations.iter().chain(&steps) {
        learn(&mut state.models, entry);
    }
    let mut requests = requests(&generations, &steps, state, &conversation.id);
    if requests.is_empty() {
        return Ok(Step::Finished);
    }
    let known = std::mem::take(&mut state.keys);
    for request in &mut requests {
        let known = request.ids.iter().find_map(|(_, id)| known.get(id));
        request.key = known.copied().unwrap_or(request.ids[0].1);
        if request.again {
            let ids = request.ids.iter().map(|(_, id)| (*id, request.key));
            state.keys.extend(ids);
        }
    }
    let (started, project) = about(conn, batch)?;
    let session = stable_hash(&["antigravity", &conversation.id]);
    for request in requests {
        batch.records.push(UsageRecord {
            t: request.t.or(started).unwrap_or(conversation.modified),
            provider: ProviderKind::Antigravity,
            price_model: price_model(&request.model),
            model: request.model,
            project: project.clone(),
            session: Some(session),
            tokens: request.tokens,
            reasoning: request.reasoning,
            speed: Speed::Standard,
            reported_usd: None,
            key: Some(request.key),
        });
    }
    Ok(Step::Finished)
}

fn learn(models: &mut BTreeMap<u64, Option<String>>, entry: &Entry) {
    let Some(name) = entry.name().filter(|n| entry.model != 0 && is_a_model(n)) else {
        return;
    };
    let base = |name: &str| price_model(name).unwrap_or_else(|| name.to_string());
    let known = models
        .entry(entry.model)
        .or_insert_with(|| Some(name.to_string()));
    if known.as_deref().is_some_and(|k| base(k) != base(name)) {
        *known = None;
    }
}

fn requests(
    generations: &[Found],
    steps: &[Found],
    state: &State,
    conversation: &str,
) -> Vec<Request> {
    let generation_at: HashMap<i64, &Entry> =
        generations.iter().map(|f| (f.idx, &f.entry)).collect();
    let mut requests: Vec<Option<Request>> = Vec::new();
    let mut by_id: HashMap<u64, usize> = HashMap::new();
    let rows = steps
        .iter()
        .map(|f| (f, generation_at.get(&f.idx).copied(), &state.steps))
        .chain(generations.iter().map(|f| (f, None, &state.generations)));
    for (Found { row, entry, .. }, generation, next) in rows {
        for usage in &entry.usages {
            if usage.tokens.is_empty() {
                continue;
            }
            // a retry can go to another model than the row it is in
            let model = if usage.model != 0 {
                usage.model
            } else {
                entry.model
            };
            let own = [Some(entry), generation]
                .into_iter()
                .flatten()
                .filter(|e| model == 0 || e.model == model)
                .find_map(Entry::name);
            let (naming, name) = name_of(own, model, &state.models);
            let mut ids = usage.ids.clone();
            if ids.is_empty() {
                // Without an id the counts are what both reports have in common.
                let t = &usage.tokens;
                let counts = format!(
                    "{} {} {} {}",
                    t.input, t.output, t.cache_read, t.cache_write_5m
                );
                let hash = stable_hash(&["antigravity counts", conversation, &counts]);
                ids.push((COUNTS_ONLY, hash));
            }
            let request = Request {
                ids: ids.clone(),
                key: 0,
                tokens: usage.tokens,
                reasoning: usage.reasoning,
                naming,
                model: name,
                t: entry.t,
                again: *row >= next.row,
            };
            // Every request known under one of the ids is this one. The first keeps its place.
            let mut known: Vec<usize> = ids
                .iter()
                .filter_map(|(_, id)| by_id.get(id).copied())
                .collect();
            known.sort_unstable();
            known.dedup();
            let at = known.first().copied().unwrap_or(requests.len());
            let mut earlier = None;
            for index in known {
                if let Some(other) = requests[index].take() {
                    match &mut earlier {
                        None => earlier = Some(other),
                        Some(first) => first.merge(other),
                    }
                }
            }
            let merged = match earlier {
                Some(mut first) => {
                    first.merge(request);
                    first
                }
                None => request,
            };
            for (_, id) in &merged.ids {
                by_id.insert(*id, at);
            }
            if at == requests.len() {
                requests.push(Some(merged));
            } else {
                requests[at] = Some(merged);
            }
        }
    }
    requests.into_iter().flatten().collect()
}

fn name_of(
    own: Option<&str>,
    model: u64,
    learned: &BTreeMap<u64, Option<String>>,
) -> (Naming, String) {
    if let Some(name) = own.filter(|n| is_a_model(n)) {
        return (Naming::Own, name.to_string());
    }
    if let Some(Some(name)) = learned.get(&model) {
        return (Naming::Learned, name.clone());
    }
    if let Some(name) = known_model(model) {
        return (Naming::Listed, name.to_string());
    }
    match own {
        Some(name) => (Naming::Vague, name.to_string()),
        None if model != 0 => (Naming::Vague, format!("antigravity-model-{model}")),
        None => (Naming::Unknown, "antigravity-unknown".to_string()),
    }
}

/// When the conversation started and its project, where it says so.
fn about(conn: &Connection, batch: &mut Batch) -> rusqlite::Result<(Option<i64>, Option<Project>)> {
    if !db::has_table(conn, "trajectory_metadata_blob")? {
        return Ok((None, None));
    }
    let mut stmt = conn.prepare("SELECT data FROM trajectory_metadata_blob LIMIT 8")?;
    let mut rows = stmt.query([])?;
    let (mut started, mut folder) = (None, None);
    while let Some(row) = rows.next()? {
        let ValueRef::Blob(b) = row.get_ref(0)? else {
            continue;
        };
        batch.bytes += b.len() as u64;
        match trajectory(b) {
            Ok((t, f)) => {
                started = started.or(t);
                folder = folder.or(f);
            }
            Err(Malformed) => batch.malformed += 1,
        }
    }
    Ok((started, folder.and_then(|f| db::project_of(&f))))
}

#[cfg(test)]
mod tests {
    use super::db::testing::{scan, tool, Folder};
    use super::*;
    use crate::usage::sources::MemorySink;

    const T0: i64 = 1_790_000_000;

    // ---- a small encoder ----

    fn put_varint(out: &mut Vec<u8>, mut v: u64) {
        while v > 0x7f {
            out.push(v as u8 | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    fn num(field: u64, v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        put_varint(&mut out, field << 3);
        put_varint(&mut out, v);
        out
    }

    fn bytes(field: u64, v: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_varint(&mut out, field << 3 | 2);
        put_varint(&mut out, v.len() as u64);
        out.extend(v);
        out
    }

    fn text(field: u64, v: &str) -> Vec<u8> {
        bytes(field, v.as_bytes())
    }

    fn at(field: u64, seconds: i64) -> Vec<u8> {
        bytes(
            field,
            &[num(1, seconds as u64), num(2, 250_000_000)].concat(),
        )
    }

    /// The usage of a request to model 1026 with `input` tokens and these ids.
    fn used(input: u64, ids: &[(u64, &str)]) -> Vec<u8> {
        let mut out = [
            num(1, 1026),
            num(2, input),
            num(3, 60),
            num(4, 7),
            num(5, 900),
            num(9, 20),
            num(10, 40),
        ]
        .concat();
        for (field, id) in ids {
            out.extend(text(*field, id));
        }
        out
    }

    fn generation_row(usage: &[u8], extra: &[u8]) -> Vec<u8> {
        let inner = [
            text(1, "secret prompt"),
            num(3, 1026),
            bytes(4, usage),
            bytes(9, &at(4, T0)),
            text(19, "Claude Opus 4.6 (Thinking)"),
        ]
        .concat();
        [bytes(1, &[inner.as_slice(), extra].concat()), num(2, 1)].concat()
    }

    fn step_row(usage: &[u8], extra: &[u8]) -> Vec<u8> {
        [
            at(1, T0 + 1),
            at(8, T0 + 2),
            bytes(9, usage),
            bytes(24, &num(1, 1026)),
            extra.to_vec(),
        ]
        .concat()
    }

    fn source(folder: &Folder) -> Antigravity {
        Antigravity {
            folders: vec![folder.0.clone()],
        }
    }

    fn create(folder: &Folder, name: &str) -> Connection {
        let conn = tool(&folder.0.join(name), "wal");
        conn.execute_batch(
            "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB, step_payload BLOB);
             CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        conn
    }

    fn put_generation(conn: &Connection, idx: i64, data: &[u8]) {
        conn.execute(
            "INSERT OR REPLACE INTO gen_metadata VALUES (?1, ?2)",
            rusqlite::params![idx, data],
        )
        .unwrap();
    }

    fn put_step(conn: &Connection, idx: i64, metadata: &[u8]) {
        conn.execute(
            "INSERT OR REPLACE INTO steps VALUES (?1, ?2, x'00')",
            rusqlite::params![idx, metadata],
        )
        .unwrap();
    }

    fn keys(records: &[UsageRecord]) -> std::collections::BTreeSet<u64> {
        records.iter().map(|r| r.key.unwrap()).collect()
    }

    #[test]
    fn a_request_in_both_tables_is_one_record() {
        let folder = Folder::new();
        let conn = create(&folder, "c1.db");
        let usage = used(100, &[(11, "resp-1"), (7, "other-1")]);
        put_generation(&conn, 0, &generation_row(&usage, &[]));
        // the step comes later in the list and knows one of the ids only
        put_step(&conn, 4, &step_row(&used(100, &[(7, "other-1")]), &[]));
        conn.execute(
            "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
            [[
                bytes(1, &text(1, "file:///c%3A/Code/My%20Shop")),
                at(2, T0 - 100),
            ]
            .concat()],
        )
        .unwrap();
        let (outcome, records) = scan(&source(&folder), &mut MemorySink::default());
        assert_eq!((outcome.files_read, outcome.malformed), (1, 0));
        assert_eq!(
            records,
            [UsageRecord {
                t: T0 * 1000 + 250,
                provider: ProviderKind::Antigravity,
                model: "claude-opus-4-6-thinking".into(),
                price_model: Some("claude-opus-4-6".into()),
                project: db::project_of(r"C:\code\my shop").map(|p| Project {
                    name: "My Shop".into(),
                    ..p
                }),
                session: Some(stable_hash(&["antigravity", "c1"])),
                tokens: Tokens {
                    input: 100,
                    output: 60,
                    cache_read: 900,
                    cache_write_5m: 7,
                    cache_write_1h: 0,
                },
                reasoning: 20,
                speed: Speed::Standard,
                reported_usd: None,
                key: Some(stable_hash(&["antigravity", "resp-1"])),
            }]
        );
    }

    #[test]
    fn retries_count_once_each() {
        let folder = Folder::new();
        let conn = create(&folder, "c1.db");
        let retries = |field| {
            [
                bytes(field, &bytes(2, &used(50, &[(11, "try-1")]))),
                bytes(field, &bytes(2, &used(60, &[(11, "try-2")]))),
            ]
            .concat()
        };
        let last = used(70, &[(11, "try-3")]);
        put_generation(&conn, 0, &generation_row(&last, &retries(17)));
        put_step(&conn, 0, &step_row(&last, &retries(28)));
        // the same step shared by a copy of the conversation
        put_step(&create(&folder, "c2.db"), 0, &step_row(&last, &[]));
        let (_, records) = scan(&source(&folder), &mut MemorySink::default());
        assert_eq!(records.len(), 4);
        assert_eq!(keys(&records).len(), 3);
        let mut inputs: Vec<u64> = records[..3].iter().map(|r| r.tokens.input).collect();
        inputs.sort_unstable();
        assert_eq!(inputs, [50, 60, 70]);
    }

    #[test]
    fn a_request_without_an_id_is_known_by_its_counts() {
        let folder = Folder::new();
        let conn = create(&folder, "c1.db");
        put_generation(&conn, 0, &generation_row(&used(100, &[]), &[]));
        put_step(&conn, 3, &step_row(&used(100, &[]), &[]));
        put_step(&conn, 5, &step_row(&used(101, &[]), &[]));
        put_step(
            &create(&folder, "c2.db"),
            0,
            &step_row(&used(100, &[]), &[]),
        );
        let (_, records) = scan(&source(&folder), &mut MemorySink::default());
        assert_eq!(keys(&records).len(), 3);
    }

    #[test]
    fn a_request_keeps_its_key_from_scan_to_scan() {
        let folder = Folder::new();
        let conn = create(&folder, "c1.db");
        let source = source(&folder);
        let mut sink = MemorySink::default();
        put_step(&conn, 0, &step_row(&used(100, &[(12, "early")]), &[]));
        let (_, first) = scan(&source, &mut sink);
        assert_eq!(scan(&source, &mut sink).0.files_read, 0);
        // it ends: more tokens, and the response's own id
        let end = used(120, &[(11, "resp"), (12, "early")]);
        put_step(&conn, 0, &step_row(&end, &[]));
        put_generation(&conn, 0, &generation_row(&end, &[]));
        let (_, second) = scan(&source, &mut sink);
        assert_eq!((first.len(), second.len()), (1, 1));
        assert_eq!(first[0].key, second[0].key);
        assert_eq!(second[0].tokens.input, 120);
        assert_eq!(second[0].model, "claude-opus-4-6-thinking");
    }

    #[test]
    fn only_new_rows_and_some_before_them_are_read() {
        let folder = Folder::new();
        let conn = create(&folder, "c1.db");
        let row = |n: i64| step_row(&used(n as u64 + 1, &[(11, &format!("r{n}"))]), &[]);
        let fill = |from, to| {
            conn.execute_batch("BEGIN").unwrap();
            for n in from..to {
                put_step(&conn, n, &row(n));
            }
            conn.execute_batch("COMMIT").unwrap();
        };
        fill(0, 300);
        let source = source(&folder);
        let mut sink = MemorySink::default();
        assert_eq!(scan(&source, &mut sink).1.len(), 300);
        fill(300, 310);
        let (_, records) = scan(&source, &mut sink);
        assert_eq!(records.len(), 10 + STEP_OVERLAP);

        // the user goes back and takes another way: rows are gone and written anew
        conn.execute_batch("DELETE FROM steps WHERE idx >= 100")
            .unwrap();
        for n in 100..120 {
            let id = format!("other{n}");
            put_step(&conn, n, &step_row(&used(5, &[(11, &id)]), &[]));
        }
        assert_eq!(scan(&source, &mut sink).1.len(), 120);
    }

    #[test]
    fn strange_blobs_are_skipped_and_counted() {
        let folder = Folder::new();
        let conn = create(&folder, "c1.db");
        let good = step_row(&used(100, &[(11, "good")]), &[]);
        let bad: [&[u8]; 8] = [
            &[0xff],          // a number that does not end
            &[0xff; 11],      // and one that is too long
            &[0x4a, 0x7f, 1], // longer than the blob
            &[
                0x4a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01,
            ],
            &[0x03],                           // a kind of field that is long gone
            &[0x00, 0x01],                     // field number 0
            &good[..good.len() - 1],           // cut short
            &step_row(&num(2, u64::MAX), &[]), // more tokens than there are
        ];
        for (n, blob) in bad.iter().enumerate() {
            put_step(&conn, n as i64, blob);
        }
        put_step(&conn, 50, &good);
        conn.execute_batch(
            "INSERT INTO steps VALUES (60, 'text', NULL), (61, 12, NULL), (62, NULL, NULL);
             INSERT INTO gen_metadata VALUES (0, x''), (1, NULL);
             INSERT INTO trajectory_metadata_blob VALUES ('a', x'ff'), ('b', 'text'), ('c', NULL);",
        )
        .unwrap();
        let (outcome, records) = scan(&source(&folder), &mut MemorySink::default());
        assert_eq!(outcome.unreadable, 0);
        assert_eq!(outcome.malformed, bad.len() + 2 + 1 + 1);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].t, (T0 + 2) * 1000 + 250);
    }

    #[test]
    fn no_cut_or_flipped_byte_does_harm() {
        let usage = used(100, &[(11, "resp"), (7, "other")]);
        let generation_blob = generation_row(&usage, &bytes(17, &bytes(2, &usage)));
        let step_blob = step_row(&usage, &bytes(28, &bytes(2, &usage)));
        for blob in [&generation_blob, &step_blob] {
            for n in 0..blob.len() {
                let _ = generation(&blob[..n]);
                let _ = step(&blob[..n]);
                let _ = trajectory(&blob[..n]);
                for flip in [0x01, 0x04, 0x80, 0xff] {
                    let mut odd = blob.clone();
                    odd[n] ^= flip;
                    let _ = (generation(&odd), step(&odd), trajectory(&odd));
                }
            }
        }
    }

    #[test]
    fn a_step_without_a_name_gets_the_conversations() {
        let folder = Folder::new();
        let conn = create(&folder, "c1.db");
        let named = |id: u64, name: &str, response: &str| {
            let usage = [num(1, id), num(2, 5), text(11, response)].concat();
            let inner = [num(3, id), bytes(4, &usage), text(19, name)].concat();
            bytes(1, &inner)
        };
        put_generation(&conn, 0, &named(9001, "Gemini 9 Pro (High)", "a"));
        put_generation(&conn, 1, &named(9002, "MODEL_PLACEHOLDER_M2", "b"));
        let step_of = |id: u64, response: &str| {
            let usage = [num(1, id), num(2, 6), text(11, response)].concat();
            bytes(9, &usage)
        };
        put_step(&conn, 10, &step_of(9001, "c"));
        put_step(&conn, 11, &step_of(9003, "d"));
        put_step(&conn, 12, &step_of(1417, "e"));
        put_step(&conn, 13, &step_of(0, "f"));
        let (_, records) = scan(&source(&folder), &mut MemorySink::default());
        let mut models: Vec<&str> = records.iter().map(|r| r.model.as_str()).collect();
        models.sort_unstable();
        assert_eq!(
            models,
            [
                "antigravity-model-9002",
                "antigravity-model-9003",
                "antigravity-unknown",
                "gemini-4-argon",
                "gemini-9-pro-high",
                "gemini-9-pro-high",
            ]
        );
        // no time anywhere: the file's own
        assert!(records.iter().all(|r| db::plausible_time(r.t)));
    }

    #[test]
    fn names_are_spelled_like_the_price_list() {
        for (shown, name, price) in [
            (
                "Gemini 3.1 Pro (High)",
                "gemini-3.1-pro-high",
                Some("gemini-3.1-pro-preview"),
            ),
            (
                "Gemini 3 Flash",
                "gemini-3-flash",
                Some("gemini-3-flash-preview"),
            ),
            (
                "gemini-3.8-flash-tiered",
                "gemini-3.8-flash-tiered",
                Some("gemini-3.8-flash"),
            ),
            (
                "gemini-3.5-flash-extra-low",
                "gemini-3.5-flash-extra-low",
                Some("gemini-3.5-flash"),
            ),
            ("gemini-4-argon", "gemini-4-argon", None),
            (
                "gemini-pro-orchestrator",
                "gemini-pro-orchestrator",
                Some("gemini-4-carbon"),
            ),
            ("Claude Sonnet 4.6", "claude-sonnet-4-6", None),
            (
                "claude-4.6-opus-thinking",
                "claude-opus-4-6-thinking",
                Some("claude-opus-4-6"),
            ),
            ("claude-4-sonnet", "claude-sonnet-4", None),
            (
                "GPT-OSS 120B (Medium)",
                "gpt-oss-120b-medium",
                Some("gpt-oss-120b"),
            ),
        ] {
            assert_eq!(model_name(shown), name);
            assert_eq!(price_model(name).as_deref(), price, "{name}");
        }
    }

    #[test]
    fn a_folder_uri_becomes_a_path() {
        for (uri, path) in [
            ("file:///c%3A/code/a%20b", Some("c:/code/a b")),
            ("file:///home/x/app", Some("/home/x/app")),
            ("file://pc/share/app", Some("//pc/share/app")),
            ("file:///c:/100%/x%2", Some("c:/100%/x%2")),
            ("https://example.com/a", None),
        ] {
            assert_eq!(folder_of_uri(uri).as_deref(), path);
        }
        assert_eq!(folder_of_uri("file:///%ff"), None);
    }

    #[test]
    fn a_database_that_is_no_conversation_is_fine() {
        let folder = Folder::new();
        tool(&folder.0.join("conversation_summaries.db"), "wal")
            .execute_batch("CREATE TABLE conversation_summaries (id TEXT, title TEXT)")
            .unwrap();
        // without the column that is read
        tool(&folder.0.join("odd.db"), "wal")
            .execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY)")
            .unwrap();
        std::fs::write(folder.0.join("notes.pb"), b"x").unwrap();
        let (outcome, records) = scan(&source(&folder), &mut MemorySink::default());
        assert_eq!((outcome.files, outcome.unreadable), (2, 1));
        assert_eq!(records.len(), 0);
    }

    #[test]
    fn every_app_of_a_moved_home_is_looked_in() {
        let folders = Antigravity::under(&[PathBuf::from("a"), PathBuf::from("a")]).folders;
        assert_eq!(folders.len(), 2);
        assert!(folders.contains(&Path::new("a").join("antigravity").join("conversations")));
    }
}
