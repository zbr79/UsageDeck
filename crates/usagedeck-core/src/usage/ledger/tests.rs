//! Tests of the ledger as a whole: made-up tools whose "files" are lists of records, fixed prices,
//! a fixed clock and time zones with known rules.

use super::query::{export, Zone};
use super::text::csv_in;
use super::*;
use crate::history::{DAY_MS, HOUR_MS, MINUTE_MS};
use crate::usage::report::{Highlight, Metric, Range, SourceState, Sums};
use crate::usage::sources::{FileMark, ScanOutcome, ScanSink};
use crate::usage::Project;
use chrono::{Datelike, NaiveDate, NaiveDateTime, Weekday};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;

const CLAUDE: ProviderKind = ProviderKind::Claude;
const CODEX: ProviderKind = ProviderKind::Codex;
const CURSOR: ProviderKind = ProviderKind::Cursor;

// ---- the made-up world -------------------------------------------------------------------------

/// "2026-12-16 15:20" in UTC -> ms epoch.
fn at(time: &str) -> i64 {
    NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M")
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

/// A Wednesday.
fn now() -> i64 {
    at("2026-12-16 15:20")
}

/// Dollars per million: "big" 10 in, 50 out, 1 cached; long prompts and the fast speed cost
/// double. "free" costs nothing. Everything else has no price.
const PRICES: Prices = Prices {
    tier: |_, model, tokens| u8::from(model == "big" && tokens.prompt() > 100_000),
    price: |_, model, speed, tier| {
        let times = match model {
            "big" => 1.0,
            "free" => 0.0,
            _ => return None,
        };
        let times = times * f64::from(1 + tier) * if speed == Speed::Fast { 2.0 } else { 1.0 };
        Some(Price {
            input: 10.0 * times,
            output: 50.0 * times,
            cache_write_5m: 12.5 * times,
            cache_write_1h: 20.0 * times,
            cache_read: times,
        })
    },
};

struct Utc0;

impl Zone for Utc0 {
    fn local(&self, ms: i64) -> NaiveDateTime {
        chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .naive_utc()
    }
    fn moment(&self, local: NaiveDateTime) -> Option<i64> {
        Some(local.and_utc().timestamp_millis())
    }
}

/// One hour ahead of UTC in winter and two in summer. The clock changes on the last Sundays of
/// March and October: at 1:00 UTC like in Berlin, or at midnight like in Beirut.
struct Summer {
    at_midnight: bool,
}

const BERLIN: Summer = Summer { at_midnight: false };
const MIDNIGHT: Summer = Summer { at_midnight: true };

impl Summer {
    fn offset(&self, ms: i64) -> i64 {
        let year = Utc0.local(ms).year();
        let change = |month: u32| {
            let sunday = (25..=31)
                .filter_map(|d| NaiveDate::from_ymd_opt(year, month, d))
                .find(|d| d.weekday() == Weekday::Sun)
                .unwrap();
            // 1:00 UTC, or local midnight: 23:00 UTC in winter time, 21:00 UTC (-1 h) back.
            let hours = match (self.at_midnight, month) {
                (false, _) => 1,
                (true, 3) => -1,
                (true, _) => -2,
            };
            sunday
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_millis()
                + hours * HOUR_MS
        };
        if (change(3)..change(10)).contains(&ms) {
            2 * HOUR_MS
        } else {
            HOUR_MS
        }
    }
}

impl Zone for Summer {
    fn local(&self, ms: i64) -> NaiveDateTime {
        Utc0.local(ms + self.offset(ms))
    }
    fn moment(&self, local: NaiveDateTime) -> Option<i64> {
        let ms = local.and_utc().timestamp_millis();
        [2 * HOUR_MS, HOUR_MS]
            .into_iter()
            .map(|offset| ms - offset)
            .find(|t| self.local(*t) == local)
    }
}

fn tokens(input: u64, output: u64, cache_read: u64) -> Tokens {
    Tokens {
        input,
        output,
        cache_read,
        ..Tokens::default()
    }
}

/// A Claude reply of 1,000 tokens in and 100 out: $0.015 with model "big".
fn reply(key: u64, t: i64) -> UsageRecord {
    UsageRecord {
        t,
        provider: CLAUDE,
        model: "big".into(),
        price_model: None,
        project: Some(project("web-shop")),
        session: Some(1),
        tokens: tokens(1_000, 100, 0),
        reasoning: 40,
        speed: Speed::Standard,
        reported_usd: None,
        key: Some(key),
    }
}

const REPLY_USD: f64 = 0.015;

fn project(name: &str) -> Project {
    Project {
        key: crate::usage::stable_hash(&[name]),
        name: name.into(),
    }
}

/// What a made-up tool has on the disk, and what goes wrong while it is read.
#[derive(Default)]
struct Files {
    files: BTreeMap<String, Vec<UsageRecord>>,
    version: u32,
    /// Stop in the middle of this file (counted from 0).
    trouble: Option<(usize, Trouble)>,
    /// Called after each file.
    after_file: Option<Box<dyn FnMut() + Send>>,
    /// Number of files that cannot be opened.
    unreadable: usize,
    scans: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum Trouble {
    Crash,
    Stop,
}

#[derive(Clone)]
struct Tool {
    provider: ProviderKind,
    root: PathBuf,
    disk: Arc<Mutex<Files>>,
}

impl Tool {
    fn put(&self, file: &str, records: Vec<UsageRecord>) {
        lock(&self.disk).files.insert(file.into(), records);
    }
    fn append(&self, file: &str, record: UsageRecord) {
        let mut disk = lock(&self.disk);
        disk.files.entry(file.into()).or_default().push(record);
    }
    fn delete(&self, file: &str) {
        lock(&self.disk).files.remove(file);
    }
}

impl LogSource for Tool {
    fn id(&self) -> &'static str {
        self.provider.key_prefix()
    }
    fn label(&self) -> &'static str {
        self.provider.display_name()
    }
    fn provider(&self) -> ProviderKind {
        self.provider
    }
    fn version(&self) -> u32 {
        lock(&self.disk).version
    }
    fn roots(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }
    /// A mark's offset is the number of records read.
    fn scan(&self, sink: &mut dyn ScanSink) -> ScanOutcome {
        let mut disk = lock(&self.disk);
        disk.scans += 1;
        let mut out = ScanOutcome {
            files: disk.files.len(),
            unreadable: disk.unreadable,
            ..ScanOutcome::default()
        };
        sink.found(out.files);
        let files: Vec<_> = disk.files.clone().into_iter().collect();
        for (i, (file, records)) in files.into_iter().enumerate() {
            let read = sink.mark(&file).map_or(0, |m| m.offset as usize);
            if read > records.len() {
                // Shorter than before: from the start.
                records.iter().for_each(|r| sink.push(r.clone()));
            } else if read == records.len() {
                continue;
            } else {
                records[read..].iter().for_each(|r| sink.push(r.clone()));
            }
            match disk.trouble.filter(|(at, _)| *at == i) {
                Some((_, Trouble::Crash)) => {
                    disk.trouble = None;
                    // Unlocked first, or the lock would be poisoned for the test.
                    drop(disk);
                    panic!("made-up crash of a reader");
                }
                Some((_, Trouble::Stop)) => return out,
                None => {}
            }
            sink.done(
                &file,
                FileMark {
                    offset: records.len() as u64,
                    ..FileMark::default()
                },
            );
            out.files_read += 1;
            if let Some(after) = &mut disk.after_file {
                after();
            }
            if sink.cancelled() {
                return out;
            }
        }
        out
    }
}

/// A data folder and the tools on this made-up PC, deleted when dropped.
struct World {
    dir: PathBuf,
    claude: Tool,
    codex: Tool,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl World {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "usagedeck-ledger-{tag}-{}-{}-{}",
            std::process::id(),
            now_ms(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let tool = |provider: ProviderKind| {
            let root = dir.join(provider.key_prefix());
            std::fs::create_dir_all(&root).unwrap();
            Tool {
                provider,
                root,
                disk: Arc::default(),
            }
        };
        Self {
            claude: tool(CLAUDE),
            codex: tool(CODEX),
            dir,
        }
    }

    fn data(&self) -> PathBuf {
        self.dir.join("data")
    }

    fn file(&self) -> PathBuf {
        self.data().join(LEDGER_FILE)
    }

    /// The ledger as a fresh start of the app opens it.
    fn ledger(&self) -> Ledger {
        self.ledger_in(&self.data())
    }

    fn ledger_in(&self, dir: &Path) -> Ledger {
        let tools: Vec<Box<dyn LogSource>> =
            vec![Box::new(self.claude.clone()), Box::new(self.codex.clone())];
        let mut ledger = Ledger::new(dir, tools);
        ledger.prices = PRICES;
        ledger.locked = || false;
        ledger
    }

    fn sql(&self) -> Connection {
        Connection::open(self.file()).unwrap()
    }

    fn number(&self, sql: &str) -> i64 {
        self.sql().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn data_files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.data())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

fn scan(ledger: &Ledger, now: i64) -> bool {
    ledger.scan_at(now, || false)
}

fn report_of(ledger: &Ledger, range: Range, now: i64) -> UsageReport {
    report_in(ledger, &Utc0, range, &[], now)
}

fn report_in(
    ledger: &Ledger,
    zone: &impl Zone,
    range: Range,
    hidden: &[ProviderKind],
    now: i64,
) -> UsageReport {
    let query = ReportQuery {
        range,
        hidden: hidden.to_vec(),
    };
    ledger
        .read(|| query::report(ledger, zone, &query, now))
        .expect("the ledger can be read")
}

/// The last year in all.
fn total(ledger: &Ledger, now: i64) -> Sums {
    report_of(ledger, Range::Year, now).total
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9 * a.abs().max(1.0)
}

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

// ---- counting ----------------------------------------------------------------------------------

#[test]
fn every_kind_of_token_gets_its_price_and_the_parts_add_up() {
    let w = World::new("prices");
    let mut all_kinds = reply(1, now());
    all_kinds.tokens = Tokens {
        input: 1_000,
        output: 2_000,
        cache_read: 30_000,
        cache_write_5m: 4_000,
        cache_write_1h: 5_000,
    };
    all_kinds.reasoning = 1_500;
    // The tool's own dollars win, also over a known price.
    let mut reported = reply(2, now());
    reported.reported_usd = Some(0.25);
    reported.tokens = tokens(100, 10, 1_000_000);
    let mut fast = reply(3, now());
    fast.speed = Speed::Fast;
    let mut unknown = reply(4, now());
    unknown.model = "mystery-1".into();
    // Looked up under another id than the one shown.
    let mut alias = reply(5, now());
    (alias.model, alias.price_model) = ("shop-model".into(), Some("big".into()));
    let mut free = reply(6, now());
    free.model = "free".into();
    w.claude
        .put("a", vec![all_kinds, reported, fast, unknown, alias, free]);
    let l = w.ledger();
    assert!(scan(&l, now()));

    let r = report_of(&l, Range::Week, now());
    let t = r.total;
    // by hand: 1 000 x 10 + 2 000 x 50 + 30 000 x 1 + 4 000 x 12.5 + 5 000 x 20 per million = 0.29
    let kinds = 0.29;
    assert!(
        close(t.usd, kinds + 0.25 + 2.0 * REPLY_USD + REPLY_USD),
        "{t:?}"
    );
    let p = t.parts;
    assert!(close(
        p.input + p.cache_read + p.cache_write + p.output + p.unsplit,
        t.usd
    ));
    assert!(close(p.unsplit, 0.25) && close(p.cache_write, 0.15));
    // 30 000 x (10 - 1), and the million of the reported one at the price of a long prompt
    assert!(close(t.cache_saved_usd, 0.27 + 18.0));
    assert_eq!(t.replies, 6);
    assert_eq!(
        t.reasoning,
        1_500 + 10 + 4 * 40,
        "never more than the output"
    );
    assert_eq!(t.unpriced_tokens, 1_100);
    assert_eq!(t.tokens.input, 1_000 + 100 + 4 * 1_000);

    let models: Vec<(&str, bool)> = r
        .models
        .iter()
        .map(|m| (m.model.as_str(), m.unpriced))
        .collect();
    assert_eq!(
        models,
        [
            ("big", false),
            ("shop-model", false),
            ("free", false),
            ("mystery-1", true)
        ]
    );
    let slots: f64 = r.slots.iter().map(|s| s.total.usd).sum();
    assert!(close(slots, t.usd));
}

#[test]
fn a_reply_seen_again_only_adds_what_grew() {
    let w = World::new("grow");
    let mut first = reply(1, now());
    first.tokens = tokens(1_000, 10, 500);
    first.reasoning = 5;
    w.claude.put("a", vec![first.clone()]);
    let l = w.ledger();
    scan(&l, now());

    // Written again in the same file while it grows, and copied by a resumed session (another
    // session id, a smaller count of one kind) into another file after a restart.
    let mut grown = first.clone();
    grown.tokens = tokens(1_000, 80, 500);
    grown.reasoning = 60;
    w.claude.append("a", grown);
    scan(&l, now());
    let l = w.ledger();
    let mut copy = first.clone();
    copy.tokens = tokens(900, 100, 500);
    copy.t += 5 * MINUTE_MS;
    copy.session = Some(2);
    w.claude.put("b", vec![copy.clone(), copy]);
    scan(&l, now() + DAY_MS / 24);

    let t = total(&l, now());
    assert_eq!(t.tokens, tokens(1_000, 100, 500));
    assert_eq!((t.reasoning, t.replies, t.sessions), (60, 1, 1));
}

#[test]
fn a_reply_that_grows_past_a_price_step_moves_as_a_whole() {
    let w = World::new("tier");
    let mut r = reply(1, now());
    r.tokens = tokens(90_000, 100, 0);
    w.claude.put("a", vec![r.clone()]);
    let l = w.ledger();
    scan(&l, now());
    assert!(close(total(&l, now()).usd, 0.905));
    r.tokens = tokens(110_000, 100, 0);
    w.claude.append("a", r.clone());
    // And later the tool says what it cost.
    scan(&l, now());
    let t = total(&l, now());
    assert!(close(t.usd, 2.0 * 1.105), "{}", t.usd);
    assert_eq!((t.replies, t.sessions, t.tokens.input), (1, 1, 110_000));
    r.reported_usd = Some(0.5);
    w.claude.append("a", r);
    scan(&l, now());
    let t = total(&l, now());
    assert!(close(t.usd, 0.5) && t.replies == 1 && t.sessions == 1);
    assert_eq!(w.number("SELECT count(*) FROM bucket"), 1);
    assert_eq!(w.number("SELECT count(*) FROM bucket_session"), 1);
}

#[test]
fn records_without_a_key_count_once_per_line_read() {
    let w = World::new("keyless");
    let keyless = |t: i64| UsageRecord {
        key: None,
        ..reply(0, t)
    };
    w.claude.put("a", vec![keyless(now()), keyless(now() + 1)]);
    let l = w.ledger();
    scan(&l, now());
    // The file is replaced by a shorter one and read from the start.
    w.claude.put("a", vec![keyless(now())]);
    scan(&l, now());
    assert_eq!(total(&l, now()).replies, 2);
}

#[test]
fn nonsense_and_the_future_are_skipped() {
    let w = World::new("nonsense");
    let with = |key: u64, change: &dyn Fn(&mut UsageRecord)| {
        let mut r = reply(key, now());
        change(&mut r);
        r
    };
    w.claude.put(
        "a",
        vec![
            with(1, &|r| r.t += 59 * MINUTE_MS),
            with(2, &|r| r.t += 61 * MINUTE_MS),
            with(3, &|r| r.t = 0),
            with(4, &|r| r.t = i64::MAX),
            with(5, &|r| r.t = i64::MIN),
            with(6, &|r| r.tokens.input = u64::MAX),
            with(7, &|r| r.tokens.cache_write_1h = 2_000_000_000),
            with(8, &|r| r.reported_usd = Some(f64::NAN)),
            with(9, &|r| r.reported_usd = Some(-1.0)),
            with(10, &|r| r.reported_usd = Some(f64::INFINITY)),
            with(11, &|r| r.model = "x".repeat(101)),
            with(12, &|r| r.model = "two\nlines".into()),
            with(13, &|r| r.tokens = Tokens::default()),
            // Without a model name the tokens are still real.
            with(14, &|r| r.model = String::new()),
        ],
    );
    let l = w.ledger();
    assert!(scan(&l, now()));
    let r = report_of(&l, Range::Week, now() + HOUR_MS);
    assert_eq!(r.total.replies, 2);
    assert!(r.models.iter().any(|m| m.name == "Unknown model"));
}

#[test]
fn sums_of_the_largest_counts_do_not_overflow() {
    let w = World::new("large");
    let records = (0..2_000).map(|key| UsageRecord {
        tokens: Tokens {
            input: 1_000_000_000,
            output: 1_000_000_000,
            cache_read: 1_000_000_000,
            cache_write_5m: 1_000_000_000,
            cache_write_1h: 1_000_000_000,
        },
        reasoning: u64::MAX,
        reported_usd: Some(1_000_000.0),
        ..reply(key, now())
    });
    w.claude.put("a", records.collect());
    let l = w.ledger();
    assert!(scan(&l, now()));
    let t = total(&l, now());
    assert_eq!(t.total_tokens(), 2_000 * 5_000_000_000);
    assert_eq!(t.reasoning, t.tokens.output);
    assert!(close(t.usd, 2e9));
}

#[test]
fn added_records_count_once_and_wait_while_the_file_is_busy() {
    let w = World::new("added");
    let l = w.ledger();
    let event = |key: u64| UsageRecord {
        provider: CURSOR,
        project: None,
        session: None,
        ..reply(key, now())
    };
    l.add_at(vec![event(1), event(2)], now());
    l.add_at(vec![event(2), event(3)], now());
    l.add_at(Vec::new(), now() + MINUTE_MS);
    let r = report_of(&l, Range::Week, now());
    assert_eq!(r.total.replies, 3);
    assert_eq!(
        (
            r.projects.len(),
            r.projects[0].key,
            r.projects[0].name.as_str()
        ),
        (1, None, "No folder")
    );
    // It has no log to read, but the page still says how fresh its numbers are.
    let cursor = r.sources.iter().find(|s| s.provider == CURSOR).unwrap();
    assert_eq!(cursor.state, SourceState::Read(now() + MINUTE_MS));

    // The file cannot be written for a while: the record is kept and saved by the next scan.
    let other = w.sql();
    other.execute_batch("BEGIN EXCLUSIVE").unwrap();
    l.add_at(vec![event(4)], now());
    assert_eq!(lock(&l.waiting).len(), 1);
    drop(other);
    assert!(scan(&l, now()));
    assert_eq!((lock(&l.waiting).len(), total(&l, now()).replies), (0, 4));
}

// ---- crashes -----------------------------------------------------------------------------------

/// Ten files of three replies; every file also repeats one reply of the one before.
fn ten_files(w: &World) -> (u64, u64) {
    for file in 0..10u64 {
        let mut records: Vec<UsageRecord> = (0..3)
            .map(|i| UsageRecord {
                session: Some(file),
                tokens: tokens(1_000 + file, 100, i),
                ..reply(10 * file + i, now() - file as i64 * HOUR_MS)
            })
            .collect();
        if file > 0 {
            let again = 10 * (file - 1);
            records.push(UsageRecord {
                tokens: tokens(1_000 + file - 1, 100, 0),
                ..reply(again, now() - (file as i64 - 1) * HOUR_MS)
            });
        }
        w.claude.put(&format!("{file:02}"), records);
    }
    // replies, input tokens
    (30, 3 * (10 * 1_000 + 45))
}

fn small_batches(mut l: Ledger) -> Ledger {
    l.batch.files = 3;
    l
}

#[test]
fn a_scan_that_stops_or_crashes_anywhere_goes_on_without_loss_or_repeat() {
    for trouble in [Trouble::Stop, Trouble::Crash] {
        for file in 0..10 {
            let w = World::new("stop");
            let (replies, input) = ten_files(&w);
            let l = small_batches(w.ledger());
            lock(&w.claude.disk).trouble = Some((file, trouble));
            scan(&l, now());
            let r = report_of(&l, Range::Week, now());
            assert_eq!(r.total.replies, 3 * file as u64, "what was done is there");
            if trouble == Trouble::Crash {
                let state = &r.sources[0].state;
                assert!(
                    matches!(state, SourceState::Partly { unreadable: 1, .. }),
                    "{state:?}"
                );
            }
            // The app is gone; the next start goes on.
            drop(l);
            lock(&w.claude.disk).trouble = None;
            let l = small_batches(w.ledger());
            scan(&l, now());
            let t = total(&l, now());
            assert_eq!(
                (t.replies, t.tokens.input, t.sessions),
                (replies, input, 10)
            );
        }
    }
}

/// The app is killed: what is on the disk at that moment is all there is.
#[test]
fn killed_after_any_file_the_next_start_ends_up_with_the_same_numbers() {
    let w = World::new("kill");
    let (replies, input) = ten_files(&w);
    let copies = Arc::new(AtomicUsize::new(0));
    let (dir, data, n) = (w.dir.clone(), w.data(), copies.clone());
    lock(&w.claude.disk).after_file = Some(Box::new(move || {
        let to = dir.join(format!("killed-{}", n.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&to).unwrap();
        for e in std::fs::read_dir(&data).unwrap().flatten() {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }));
    scan(&small_batches(w.ledger()), now());
    lock(&w.claude.disk).after_file = None;
    assert_eq!(copies.load(Ordering::Relaxed), 10);
    let mut half_done = 0;
    for copy in 0..10 {
        let l = w.ledger_in(&w.dir.join(format!("killed-{copy}")));
        let before = total(&l, now()).replies;
        half_done += usize::from(before > 0 && before < replies);
        scan(&l, now());
        let t = total(&l, now());
        assert_eq!(
            (t.replies, t.tokens.input, t.sessions),
            (replies, input, 10)
        );
    }
    assert!(half_done >= 6, "{half_done}");
}

/// Killed in the middle of writing: the database is half changed and its undo log is there.
#[test]
fn a_write_cut_short_is_undone_by_the_next_one_to_open_it() {
    let w = World::new("cut");
    ten_files(&w);
    let l = w.ledger();
    scan(&l, now());
    let before = total(&l, now());
    let cut = w.dir.join("cut");
    cut_short(&w.file(), &cut);
    let l = w.ledger_in(&cut);
    assert_eq!(total(&l, now()), before);
    assert!(!cut.join(LEDGER_JOURNAL).exists());
    assert!(scan(&l, now()));
    assert_eq!(total(&l, now()), before);
}

/// Copy the ledger to `to` as a power cut in the middle of a write would leave it.
fn cut_short(file: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    let conn = Connection::open(file).unwrap();
    // A tiny cache, so that changed pages go to the file long before the commit.
    conn.execute_batch(
        "PRAGMA cache_size = 1; PRAGMA cache_spill = 1; BEGIN IMMEDIATE;
         UPDATE bucket SET input = input + 1000000;
         UPDATE seen SET input = 7;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
         INSERT INTO session (key) SELECT i * 1000003 FROM n;",
    )
    .unwrap();
    for name in [LEDGER_FILE, LEDGER_JOURNAL] {
        std::fs::copy(file.with_file_name(name), to.join(name)).unwrap();
    }
    conn.execute_batch("ROLLBACK").unwrap();
    let (old, new) = (std::fs::read(file), std::fs::read(to.join(LEDGER_FILE)));
    assert_ne!(old.unwrap(), new.unwrap(), "the copy is half written");
}

#[test]
fn two_processes_reading_the_same_logs_count_them_once() {
    let w = World::new("two");
    let (replies, input) = ten_files(&w);
    // Two ledgers for one folder, like the app and `--usage-report`. Each has its own readers.
    let twin = World {
        dir: w.dir.join("twin"),
        claude: w.claude.clone(),
        codex: w.codex.clone(),
    };
    let (a, b) = (
        small_batches(w.ledger()),
        small_batches(twin.ledger_in(&w.data())),
    );
    std::thread::scope(|s| {
        s.spawn(|| (0..5).for_each(|_| assert!(scan(&a, now()))));
        s.spawn(|| (0..5).for_each(|_| assert!(scan(&b, now()))));
    });
    let t = total(&a, now());
    assert_eq!((t.replies, t.tokens.input), (replies, input));
}

// ---- a new version of a reader, old keys, retention ----------------------------------------------

#[test]
fn a_new_reader_version_replaces_what_it_reads_again_and_keeps_the_rest() {
    let w = World::new("version");
    w.claude.put("gone", vec![reply(1, now() - 2 * DAY_MS)]);
    w.claude.put("a", vec![reply(2, now()), reply(3, now())]);
    w.codex.put("other", vec![reply(4, now())]);
    let l = w.ledger();
    scan(&l, now());
    w.claude.delete("gone");

    // The new version reads half of the input, another model and another project.
    let fixed = |key: u64| UsageRecord {
        model: "mystery-1".into(),
        project: Some(project("docs")),
        tokens: tokens(500, 100, 0),
        ..reply(key, now())
    };
    lock(&w.claude.disk).version = 1;
    // In the file twice, first while it was still growing; and one reply only this version finds.
    let mut growing = fixed(2);
    growing.tokens.output = 1;
    w.claude
        .put("a", vec![growing, fixed(2), fixed(3), fixed(5)]);
    // Stopped halfway once.
    lock(&w.claude.disk).trouble = Some((0, Trouble::Stop));
    let l = small_batches(l);
    scan(&l, now());
    assert_eq!(
        total(&l, now()).replies,
        4,
        "nothing is taken out before it is replaced"
    );
    lock(&w.claude.disk).trouble = None;
    scan(&l, now());

    let r = report_of(&l, Range::Week, now());
    // 1 and 4 as they were, 2, 3 and 5 as the new version reads them
    assert_eq!((r.total.replies, r.total.tokens.input), (5, 2_000 + 1_500));
    assert_eq!(r.total.tokens.output, 500);
    let named = |n: &str| r.projects.iter().find(|p| p.name == n).unwrap().sums;
    assert_eq!((named("docs").replies, named("web-shop").replies), (3, 2));
    assert!(!r.first_read, "the numbers were complete all along");
    // Once more changes nothing.
    scan(&l, now());
    assert_eq!(total(&l, now()).tokens.input, 3_500);
}

#[test]
fn an_older_reader_goes_on_and_the_newer_one_puts_its_part_right() {
    let w = World::new("downgrade");
    lock(&w.claude.disk).version = 2;
    w.claude.put("a", vec![reply(1, now())]);
    let l = w.ledger();
    scan(&l, now());
    // Back to an app whose reader is older, and finds ten times too much.
    lock(&w.claude.disk).version = 1;
    let mut wrong = reply(2, now());
    wrong.tokens.input = 10_000;
    w.claude.append("a", wrong);
    scan(&l, now());
    assert_eq!(total(&l, now()).tokens.input, 11_000);
    lock(&w.claude.disk).version = 2;
    w.claude.put("a", vec![reply(1, now()), reply(2, now())]);
    scan(&l, now());
    assert_eq!(total(&l, now()).tokens.input, 2_000);
}

#[test]
fn old_lines_copied_by_a_resumed_session_do_not_count_again() {
    let w = World::new("old-keys");
    let old = now() - 100 * DAY_MS;
    // A first read takes everything there is, however old, and repeats within it only once.
    w.claude.put("a", vec![reply(1, old), reply(2, now())]);
    w.claude.put("b", vec![reply(1, old)]);
    let l = w.ledger();
    scan(&l, now());
    assert_eq!(total(&l, now()).replies, 2);
    assert_eq!(
        w.number("SELECT count(*) FROM seen"),
        1,
        "old keys are gone"
    );

    // A resumed session copies the old line; a new version of the reader reads all files again.
    w.claude.put("c", vec![reply(1, old), reply(3, now())]);
    scan(&l, now());
    assert_eq!(total(&l, now()).replies, 3);
    lock(&w.claude.disk).version = 1;
    scan(&l, now());
    assert_eq!(total(&l, now()).replies, 3);

    // After three months without the app, what was written in between is new, not old.
    let later = now() + 90 * DAY_MS;
    w.claude
        .put("d", vec![reply(4, now() + 5 * DAY_MS), reply(5, later)]);
    scan(&w.ledger(), later);
    assert_eq!(total(&l, later).replies, 5);
}

#[test]
fn buckets_stay_for_25_months_and_then_go() {
    let w = World::new("retention");
    let month = 30 * DAY_MS;
    let mut first = reply(1, now() - 25 * month - 11 * DAY_MS);
    first.project = Some(project("old-one"));
    first.session = Some(77);
    w.claude.put("a", vec![first]);
    w.codex.put("a", vec![reply(2, now() - 20 * month)]);
    let l = w.ledger();
    scan(&l, now());
    assert_eq!(w.number("SELECT count(*) FROM bucket"), 2);
    // No usage for two months: nothing goes, the record just ends earlier.
    scan(&l, now() + 2 * month);
    assert_eq!(w.number("SELECT count(*) FROM bucket"), 2);
    w.codex.append("a", reply(3, now() + 2 * month));
    scan(&l, now() + 2 * month);
    assert_eq!(w.number("SELECT count(*) FROM bucket"), 2);
    let left = "SELECT count(*) FROM project WHERE name = 'old-one'";
    assert_eq!(w.number(left), 0, "its project name goes too");
    assert_eq!(w.number("SELECT count(*) FROM session"), 1);
    assert_eq!(w.number("SELECT count(*) FROM combo"), 1);
}

#[test]
fn marks_of_deleted_files_go_but_not_when_the_whole_folder_is_away() {
    let w = World::new("marks");
    w.claude.put("a", vec![reply(1, now())]);
    w.claude.put("b", vec![reply(2, now())]);
    let l = w.ledger();
    scan(&l, now());
    w.claude.delete("a");
    scan(&l, now());
    assert_eq!(w.number("SELECT count(*) FROM mark"), 1);
    w.claude.delete("b");
    scan(&l, now());
    assert_eq!(w.number("SELECT count(*) FROM mark"), 1);
    assert_eq!(total(&l, now()).replies, 2);
}

// ---- the file ----------------------------------------------------------------------------------

#[test]
fn an_idle_scan_writes_nothing_and_leaves_one_file() {
    let w = World::new("idle");
    ten_files(&w);
    let l = w.ledger();
    scan(&l, now());
    assert_eq!(
        w.data_files(),
        [LEDGER_FILE],
        "one file, no journal, no WAL"
    );
    let mode: String = w
        .sql()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    let state = || {
        let changed = std::fs::metadata(w.file()).unwrap().modified().unwrap();
        (changed, std::fs::read(w.file()).unwrap())
    };
    let before = state();
    scan(&l, now() + 5 * MINUTE_MS);
    scan(&w.ledger(), now() + 10 * MINUTE_MS);
    l.add_at(vec![], now());
    let _ = total(&l, now());
    assert!(state() == before);
    // The time of the last look is still right.
    let r = report_of(&l, Range::Week, now());
    assert_eq!(r.sources[0].state, SourceState::Read(now() + 5 * MINUTE_MS));
}

#[test]
fn a_damaged_ledger_is_moved_aside_and_rebuilt_from_the_logs() {
    let w = World::new("damaged");
    let (replies, _) = ten_files(&w);
    std::fs::create_dir_all(w.data()).unwrap();
    std::fs::write(w.file(), b"this is not a database, far from it".repeat(99)).unwrap();
    std::fs::write(w.data().join(LEDGER_JOURNAL), b"left over").unwrap();
    let older = w
        .data()
        .join(format!("{DAMAGED_PREFIX}2026-01-01_00-00-00"));
    std::fs::write(&older, b"x").unwrap();
    let l = w.ledger();
    let query = ReportQuery::default();
    assert!(l.report(&query, now()).is_none(), "no numbers, no panic");
    l.add_at(vec![reply(500, now())], now());
    assert!(scan(&l, now()));
    assert_eq!(total(&l, now()).replies, replies + 1);
    let files = w.data_files();
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files[1].starts_with(DAMAGED_PREFIX) && !older.exists());
}

#[test]
fn damage_that_only_a_report_runs_into_is_found_too() {
    let w = World::new("page");
    // Enough for an inner page, spread over a year.
    let records = (0..3_000).map(|i| reply(i, now() - i as i64 * 3 * HOUR_MS));
    w.claude.put("a", records.collect());
    let l = w.ledger();
    scan(&l, now());
    let before = total(&l, now()).replies;
    let root = w.number("SELECT rootpage FROM sqlite_schema WHERE name = 'bucket'") as usize;
    let mut bytes = std::fs::read(w.file()).unwrap();
    // The root page of the buckets, which a scan without news does not look at.
    bytes[(root - 1) * 4096..][..4096].fill(0xA5);
    std::fs::write(w.file(), bytes).unwrap();
    let l = w.ledger();
    let query = ReportQuery {
        range: Range::Year,
        hidden: Vec::new(),
    };
    assert!(l.report(&query, now()).is_none());
    assert!(l.suspect.load(Ordering::Acquire));
    assert!(scan(&l, now()));
    assert_eq!(total(&l, now()).replies, before);
    assert!(!l.suspect.load(Ordering::Acquire));
}

#[test]
fn a_file_that_stays_unreadable_is_moved_aside_after_a_while() {
    let w = World::new("unreadable");
    ten_files(&w);
    // SQLite cannot open a folder.
    std::fs::create_dir_all(w.file()).unwrap();
    let l = w.ledger();
    assert!(!scan(&l, now()) && !scan(&l, now()));
    assert!(w.file().is_dir(), "it may only be busy");
    assert!(scan(&l, now()));
    assert!(w.file().is_file());
}

#[test]
fn a_ledger_of_a_newer_app_is_left_alone() {
    let w = World::new("newer");
    ten_files(&w);
    let l = w.ledger();
    scan(&l, now());
    w.sql().pragma_update(None, "user_version", 2).unwrap();
    let before = std::fs::read(w.file()).unwrap();
    let l = w.ledger();
    for _ in 0..4 {
        assert!(!scan(&l, now()));
    }
    l.add_at(vec![reply(900, now())], now());
    assert!(lock(&l.waiting).is_empty());
    let query = ReportQuery::default();
    assert!(l.report(&query, now()).is_none());
    assert!(csv(&l, &query, now()).is_none());
    assert_eq!(std::fs::read(w.file()).unwrap(), before);
    assert_eq!(w.data_files(), [LEDGER_FILE]);
}

#[test]
fn before_anything_was_read_the_report_is_empty() {
    let w = World::new("empty");
    let l = w.ledger();
    let r = report_of(&l, Range::Month, now());
    assert!(r.first_read);
    assert_eq!((r.slots.len(), r.total), (30, Sums::default()));
    assert_eq!((r.previous, r.activity.since), (None, None));
    assert_eq!(r.activity.days.len(), 52 * 7 + 3);
    assert!(!w.file().exists(), "looking at it does not create it");
    assert_eq!(highlights(&r, Metric::Cost), []);

    std::fs::remove_dir_all(&w.codex.root).unwrap();
    scan(&l, now());
    let r = report_of(&l, Range::Month, now());
    assert!(!r.first_read);
    let states: Vec<&SourceState> = r.sources.iter().map(|s| &s.state).collect();
    assert_eq!(states, [&SourceState::Read(now()), &SourceState::NotFound]);
    lock(&w.claude.disk).unreadable = 2;
    scan(&l, now());
    let r = report_of(&w.ledger(), Range::Month, now());
    let partly = SourceState::Partly {
        at: now(),
        unreadable: 2,
    };
    assert_eq!(r.sources[0].state, partly, "also after a restart");
}

#[test]
fn a_first_read_shows_how_far_it_is() {
    let w = World::new("progress");
    ten_files(&w);
    let l = small_batches(w.ledger());
    lock(&w.claude.disk).trouble = Some((4, Trouble::Stop));
    scan(&l, now());
    // The reader stopped early without saying so, as when the app is closing.
    l.set_live("claude", Live::Reading { done: 4, of: 10 });
    let r = report_of(&l, Range::Week, now());
    assert!(r.first_read);
    let state = &r.sources[0].state;
    assert_eq!(*state, SourceState::FirstRead { done: 4, of: 10 });
}

#[test]
fn a_locked_workstation_stops_a_running_scan() {
    let w = World::new("locked");
    ten_files(&w);
    let l = w.ledger();
    lock(&w.claude.disk).after_file =
        Some(Box::new(|| std::thread::sleep(Duration::from_millis(500))));
    assert!(l.scan_at(now(), || true));
    let r = report_of(&l, Range::Week, now());
    assert!(r.total.replies >= 3 && r.total.replies < 30);
    assert!(r.first_read);
    lock(&w.claude.disk).after_file = None;
    scan(&l, now());
    assert_eq!(total(&l, now()).replies, 30);
}

#[test]
fn one_thread_scans_and_opening_the_page_scans_at_once() {
    let w = World::new("thread");
    let recent = now_ms() - HOUR_MS;
    w.claude.put("a", vec![reply(1, recent)]);
    let l = Arc::new(w.ledger());
    let scans = || lock(&w.claude.disk).scans;
    let wait_for = |n: usize| {
        let started = Instant::now();
        while scans() < n && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // A scan too many would show up now.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(scans(), n);
    };
    start(&l);
    start(&l);
    wait_for(1);
    l.set_watched(true);
    l.set_watched(true);
    wait_for(2);
    l.set_watched(false);
    l.set_watched(true);
    wait_for(3);
    // The thread ends with the ledger.
    let signal = Arc::downgrade(&l.signal);
    drop(l);
    let started = Instant::now();
    while signal.strong_count() > 0 && started.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(signal.strong_count(), 0);
}

#[test]
fn a_folder_has_one_ledger_per_process() {
    let w = World::new("shared");
    let (a, b) = (shared(&w.data()), shared(&w.data()));
    assert!(Arc::ptr_eq(&a, &b));
    assert!(!Arc::ptr_eq(&a, &shared(&w.dir)));
}

// ---- days, weeks and the span before -----------------------------------------------------------

#[test]
fn ranges_have_the_columns_they_promise() {
    let w = World::new("ranges");
    let l = w.ledger();
    let labels = |range: Range| {
        let r = report_of(&l, range, now());
        let (first, last) = (&r.slots[0], &r.slots[r.slots.len() - 1]);
        let of = |s: &crate::usage::report::Slot| (s.label.clone(), s.long_label.clone());
        (r.slots.len(), of(first), of(last))
    };
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
    assert_eq!(
        labels(Range::Day),
        (
            24,
            pair("16:00", "Tue 15 Dec, 16:00"),
            pair("15:00", "Wed 16 Dec, 15:00")
        )
    );
    assert_eq!(
        labels(Range::Week),
        (
            7,
            pair("10 Dec", "Thu 10 Dec"),
            pair("16 Dec", "Wed 16 Dec")
        )
    );
    assert_eq!(labels(Range::Month).0, 30);
    assert_eq!(labels(Range::Quarter).0, 90);
    assert_eq!(
        labels(Range::Year),
        (
            52,
            pair("22 Dec", "Week of 22 Dec"),
            pair("14 Dec", "Week of 14 Dec")
        )
    );
}

#[test]
fn days_follow_the_clock_changes() {
    let w = World::new("dst");
    // 29 March 2026 has 23 hours in Berlin, 25 October 25.
    for (key, t) in [
        "2026-03-28 22:45", // 23:45 on the 28th
        "2026-03-28 23:00", // 0:00 on the 29th
        "2026-03-29 01:00", // 3:00, right after the jump
        "2026-03-29 21:45", // 23:45
        "2026-03-29 22:00", // 0:00 on the 30th
        "2026-10-24 22:00", // 0:00 on the 25th
        "2026-10-25 00:15", // 2:15 the first time
        "2026-10-25 01:15", // 2:15 the second time
        "2026-10-25 22:45", // 23:45
        "2026-10-25 23:00", // 0:00 on the 26th
    ]
    .into_iter()
    .enumerate()
    {
        w.claude.append("a", reply(key as u64, at(t)));
    }
    let l = w.ledger();
    scan(&l, now());
    let replies = |r: &UsageReport, date: &str| {
        let cell = r.activity.days.iter().find(|d| d.date == day(date));
        let label = query::long_date(day(date));
        let slot = r.slots.iter().find(|s| s.long_label == label).unwrap();
        assert_eq!(cell.unwrap().replies, slot.total.replies);
        slot.total.replies
    };
    let r = report_in(&l, &BERLIN, Range::Week, &[], at("2026-03-31 10:00"));
    assert_eq!(
        ["2026-03-28", "2026-03-29", "2026-03-30"].map(|d| replies(&r, d)),
        [1, 3, 1]
    );
    let lengths: Vec<i64> = r
        .slots
        .windows(2)
        .map(|s| (s[1].start - s[0].start) / HOUR_MS)
        .collect();
    assert_eq!(lengths, [24, 24, 24, 24, 23, 24]);
    let sunday = &r.activity.hours[6];
    let used: Vec<usize> = (0..24).filter(|h| sunday[*h].tokens > 0).collect();
    assert_eq!(used, [0, 3, 23]);

    let r = report_in(&l, &BERLIN, Range::Week, &[], at("2026-10-28 10:00"));
    assert_eq!(
        ["2026-10-24", "2026-10-25", "2026-10-26"].map(|d| replies(&r, d)),
        [0, 4, 1]
    );
    assert_eq!(r.activity.hours[6][2].tokens, 2 * 1_100);
    // The week as a whole is one hour longer too.
    let r = report_in(&l, &BERLIN, Range::Year, &[], at("2026-10-28 10:00"));
    let week = r.slots.iter().find(|s| s.label == "19 Oct").unwrap();
    assert_eq!(week.total.replies, 4);
}

#[test]
fn a_day_without_a_midnight_starts_at_one() {
    // The clock jumps from 0:00 to 1:00 on 29 March.
    let start = MIDNIGHT.day_start(day("2026-03-29"));
    assert_eq!(MIDNIGHT.local(start).to_string(), "2026-03-29 01:00:00");
    // On 25 October it goes back from 0:00 to 23:00: the 24th has 25 hours.
    let length = MIDNIGHT.day_start(day("2026-10-25")) - MIDNIGHT.day_start(day("2026-10-24"));
    assert_eq!(length, 25 * HOUR_MS);
    let w = World::new("midnight");
    w.claude
        .put("a", vec![reply(1, start), reply(2, start - 15 * MINUTE_MS)]);
    let l = w.ledger();
    scan(&l, now());
    let r = report_in(&l, &MIDNIGHT, Range::Week, &[], at("2026-03-31 10:00"));
    let used: Vec<&str> = r
        .slots
        .iter()
        .filter(|s| s.total.replies > 0)
        .map(|s| s.label.as_str())
        .collect();
    assert_eq!(used, ["28 Mar", "29 Mar"]);
}

#[test]
fn the_span_before_is_as_long_and_only_there_when_the_record_covers_it() {
    let w = World::new("previous");
    let first = now() - 13 * DAY_MS;
    w.claude.put(
        "a",
        vec![
            // 3 Dec, 15:20: the previous week is 3 to 9 Dec, up to 15:20
            reply(1, first),
            reply(2, now() - 7 * DAY_MS - HOUR_MS),
            // later on 9 Dec than it is now: not compared
            reply(3, now() - 7 * DAY_MS + HOUR_MS),
            reply(4, now()),
        ],
    );
    let l = w.ledger();
    scan(&l, now());
    let previous = |l: &Ledger, range: Range| report_of(l, range, now()).previous;
    assert_eq!(
        previous(&l, Range::Week),
        None,
        "it starts on 3 Dec at 0:00"
    );
    w.claude.append("a", reply(5, at("2026-12-02 23:50")));
    scan(&l, now());
    let week = previous(&l, Range::Week).unwrap();
    assert_eq!((week.replies, week.sessions), (2, 1));
    assert_eq!(previous(&l, Range::Month), None);
    let day_before = previous(&l, Range::Day).unwrap();
    assert_eq!(day_before.replies, 0);

    // Codex has usage now, but its logs only go back five days: comparing would be a guess.
    w.codex.put(
        "a",
        vec![UsageRecord {
            provider: CODEX,
            ..reply(6, now() - 5 * DAY_MS)
        }],
    );
    scan(&l, now());
    assert_eq!(previous(&l, Range::Week), None);
    let query = |hidden: &[ProviderKind]| report_in(&l, &Utc0, Range::Week, hidden, now());
    assert_eq!(query(&[CODEX]).previous, Some(week));
    // Two weeks on, the ledger itself was there the whole time.
    let later = now() + 14 * DAY_MS;
    w.codex.append(
        "a",
        UsageRecord {
            provider: CODEX,
            ..reply(7, later)
        },
    );
    scan(&l, later);
    let r = report_of(&l, Range::Week, later);
    assert_eq!(r.previous.map(|p| p.replies), Some(0));
}

#[test]
fn sessions_are_distinct_over_each_span_and_hidden_tools_only_show_their_own_row() {
    let w = World::new("sessions");
    let one = |key: u64, days: i64, session: u64, provider: ProviderKind, name: &str| UsageRecord {
        provider,
        session: Some(session),
        project: Some(project(name)),
        ..reply(key, now() - days * DAY_MS)
    };
    w.claude.put(
        "a",
        vec![
            one(1, 0, 10, CLAUDE, "web-shop"),
            one(2, 1, 10, CLAUDE, "web-shop"),
            one(3, 1, 11, CLAUDE, "docs"),
            one(4, 1, 11, CLAUDE, "docs"),
        ],
    );
    let mut dated = one(5, 1, 20, CODEX, "web-shop");
    dated.model = "gpt-6-2026-11-01".into();
    let mut undated = one(6, 1, 20, CODEX, "web-shop");
    undated.model = "gpt-6".into();
    w.codex.put("a", vec![dated, undated]);
    let l = w.ledger();
    scan(&l, now());

    let r = report_of(&l, Range::Week, now());
    assert_eq!(r.total.sessions, 3);
    let slots: Vec<u64> = r.slots.iter().map(|s| s.total.sessions).collect();
    assert_eq!(slots, [0, 0, 0, 0, 0, 3, 1]);
    let yesterday = &r.slots[5].providers;
    assert_eq!(
        yesterday
            .iter()
            .map(|(p, s)| (*p, s.sessions, s.replies))
            .collect::<Vec<_>>(),
        [(CODEX, 1, 2), (CLAUDE, 2, 3)],
        "in stack order"
    );
    let gpt = r.models.iter().find(|m| m.provider == CODEX).unwrap();
    assert_eq!((gpt.model.as_str(), gpt.sums.replies), ("gpt-6", 2));
    let shop = r.projects.iter().find(|p| p.name == "web-shop").unwrap();
    assert_eq!((shop.sums.sessions, shop.sums.replies), (2, 4));
    assert_eq!(shop.providers, [CLAUDE, CODEX]);

    let r = report_in(&l, &Utc0, Range::Week, &[CODEX], now());
    assert_eq!((r.total.sessions, r.total.replies), (2, 4));
    assert!(r.models.iter().all(|m| m.provider == CLAUDE));
    assert_eq!(r.activity.days.iter().map(|d| d.replies).sum::<u64>(), 4);
    let rows: Vec<(ProviderKind, bool, u64, u64)> = r
        .providers
        .iter()
        .map(|p| (p.provider, p.hidden, p.sums.replies, p.sums.sessions))
        .collect();
    assert_eq!(rows, [(CODEX, true, 2, 1), (CLAUDE, false, 4, 2)]);
}

#[test]
fn a_streak_survives_a_today_that_is_still_empty() {
    let streaks = |days_ago: &[i64]| {
        let w = World::new("streak");
        for (key, d) in days_ago.iter().enumerate() {
            w.claude.append("a", reply(key as u64, now() - d * DAY_MS));
        }
        let l = w.ledger();
        scan(&l, now());
        let a = report_of(&l, Range::Week, now()).activity;
        assert_eq!(a.days.last().unwrap().date, day("2026-12-16"));
        assert_eq!(a.days[0].date, day("2025-12-15"), "a Monday");
        (a.streak, a.longest_streak, a.active_days)
    };
    assert_eq!(streaks(&[0, 1, 2]), (3, 3, 3));
    assert_eq!(streaks(&[1, 2]), (2, 2, 2));
    assert_eq!(streaks(&[2, 3]), (0, 2, 2));
    assert_eq!(streaks(&[0, 2, 3, 4, 4]), (1, 3, 4));
    assert_eq!(streaks(&[]), (0, 0, 0));
}

// ---- words -------------------------------------------------------------------------------------

#[test]
fn highlights_say_only_what_is_worth_saying() {
    let w = World::new("highlights");
    let one = |key: u64, days: i64, name: &str, output: u64| UsageRecord {
        project: Some(project(name)),
        tokens: tokens(0, output, 100_000),
        ..reply(key, now() - days * DAY_MS)
    };
    w.claude.put("a", vec![one(1, 0, "web-shop", 18_000)]);
    let l = w.ledger();
    scan(&l, now());
    let tiles = |range: Range, metric: Metric| -> Vec<(String, String, String)> {
        highlights(&report_of(&l, range, now()), metric)
            .into_iter()
            .map(|Highlight { label, value, note }| (label, value, note))
            .collect()
    };
    let tile = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
    let saved = tile(
        "Saved by the cache",
        "$0.90",
        "Against sending the same input again",
    );
    // One day: no average, no busiest day, no streak, no top one of a single project.
    assert_eq!(tiles(Range::Week, Metric::Cost), [saved.clone()]);
    assert_eq!(tiles(Range::Day, Metric::Cost), [saved]);

    w.claude.append("a", one(2, 1, "docs", 58_000));
    w.claude.append("a", one(3, 5, "docs", 18_000));
    scan(&l, now());
    assert_eq!(
        tiles(Range::Week, Metric::Cost),
        [
            tile("Daily average", "$1.67", "Over 3 active days"),
            tile("Busiest day", "$3.00", "Tue 15 Dec"),
            tile("Days in a row", "2 days", "Your longest so far"),
            tile(
                "Saved by the cache",
                "$2.70",
                "Against sending the same input again"
            ),
        ]
    );
    w.claude.append("a", one(4, 40, "docs", 18_000));
    w.claude.append("a", one(5, 41, "docs", 18_000));
    w.claude.append("a", one(6, 42, "docs", 18_000));
    scan(&l, now());
    let month = tiles(Range::Month, Metric::Tokens);
    assert_eq!(month[2], tile("Days in a row", "2 days", "Longest: 3 days"));
    assert_eq!(
        month[3],
        tile("Read from the cache", "100%", "Of all input tokens")
    );
    // A day without a streak or an average leaves room for the project.
    let r = report_of(&l, Range::Week, now());
    let quiet = UsageReport {
        activity: Default::default(),
        ..r
    };
    let last = highlights(&quiet, Metric::Cost).pop().unwrap();
    assert_eq!(
        (last.label.as_str(), last.value.as_str(), last.note.as_str()),
        ("Top project", "docs", "80% of the cost")
    );
}

#[test]
fn numbers_read_well() {
    assert_eq!(
        [0.0, 0.004, 0.006, 38.1, 999.994, 999.996, 1_204.4].map(usd_text),
        ["$0.00", "<$0.01", "$0.01", "$38.10", "$999.99", "$1,000", "$1,204"]
    );
    assert_eq!(
        [
            0,
            999,
            1_000,
            12_345,
            999_960,
            4_500_000,
            999_960_000,
            7_100_000_000
        ]
        .map(tokens_text),
        ["0", "999", "1.0K", "12.3K", "1.0M", "4.5M", "1.0B", "7.1B"]
    );
    assert_eq!(
        [7, 1_000, 1_234_567].map(with_commas),
        ["7", "1,000", "1,234,567"]
    );
}

#[test]
fn csv_has_a_row_per_day_tool_model_and_project_and_runs_no_formulas() {
    let w = World::new("csv");
    let named = |key: u64, t: i64, name: &str| UsageRecord {
        project: Some(project(name)),
        ..reply(key, t)
    };
    let mut no_price = named(5, now(), "=HYPERLINK(\"http://x\",\"y\")");
    no_price.model = "@mystery".into();
    let mut part = named(6, now(), "docs");
    part.model = "mystery-1".into();
    let mut part_reported = part.clone();
    (part_reported.key, part_reported.reported_usd) = (Some(7), Some(0.5));
    let mut nowhere = reply(8, now());
    nowhere.project = None;
    w.claude.put(
        "a",
        vec![
            // 23:30 and 0:30 in Berlin: two days
            named(1, at("2026-12-15 22:30"), "web, \"new\""),
            named(2, at("2026-12-15 23:30"), "web, \"new\""),
            named(3, at("2026-12-15 23:45"), "web, \"new\""),
            named(4, now(), "-2+3"),
            no_price,
            part,
            part_reported,
            nowhere,
        ],
    );
    let l = w.ledger();
    scan(&l, now());
    let query = ReportQuery {
        range: Range::Week,
        hidden: vec![],
    };
    let text = csv_in(&l, &BERLIN, &query, now()).unwrap();
    assert!(text.ends_with("\r\n"));
    let lines: Vec<&str> = text.trim_end().split("\r\n").collect();
    assert_eq!(
        lines,
        [
            "\u{feff}Date,Tool,Model,Project,Input tokens,Output tokens,Thinking tokens (part of output),Cache read tokens,Cache write tokens (5 min),Cache write tokens (1 hour),Replies,Estimated USD,Price known",
            "2026-12-15,Claude,big,\"web, \"\"new\"\"\",1000,100,40,0,0,0,1,0.015000,yes",
            "2026-12-16,Claude,'@mystery,\"'=HYPERLINK(\"\"http://x\"\",\"\"y\"\")\",1000,100,40,0,0,0,1,,no",
            "2026-12-16,Claude,big,,1000,100,40,0,0,0,1,0.015000,yes",
            "2026-12-16,Claude,big,'-2+3,1000,100,40,0,0,0,1,0.015000,yes",
            "2026-12-16,Claude,big,\"web, \"\"new\"\"\",2000,200,80,0,0,0,2,0.030000,yes",
            "2026-12-16,Claude,mystery-1,docs,2000,200,80,0,0,0,2,0.500000,partly",
        ]
    );
    // The rows add up to the report.
    let rows = l.read(|| export(&l, &BERLIN, &query, now())).unwrap();
    let r = report_in(&l, &BERLIN, Range::Week, &[], now());
    assert!(close(rows.values().map(|s| s.usd).sum(), r.total.usd));
    let hidden = ReportQuery {
        hidden: vec![CLAUDE],
        ..query
    };
    let text = csv_in(&l, &BERLIN, &hidden, now()).unwrap();
    assert_eq!(text.lines().count(), 1);
}

// ---- speed -------------------------------------------------------------------------------------

/// Two years of someone who works with four tools at once, 12 hours a day, every day.
#[test]
fn two_years_of_heavy_use_are_quick_to_read() {
    let w = World::new("speed");
    let start = now() - 735 * DAY_MS;
    let (mut key, mut records) = (0, Vec::new());
    for d in 0..736 {
        for quarter in 0..48 {
            let t = start + d * DAY_MS - 7 * HOUR_MS + quarter * 15 * MINUTE_MS;
            for tool in 0..4u64 {
                key += 1;
                records.push(UsageRecord {
                    provider: if tool == 0 { CODEX } else { CLAUDE },
                    model: ["gpt-6", "big", "free", "mystery-1"][tool as usize].into(),
                    session: Some(d as u64 * 100 + quarter as u64 / 8 * 10 + tool),
                    project: Some(project(&format!("project-{}", (d / 9 + tool as i64) % 60))),
                    tokens: tokens(1_000 + key % 7_000, key % 900, key % 150_000),
                    ..reply(key, t)
                });
            }
        }
    }
    let count = records.len();
    w.claude.put("a", records);
    let l = w.ledger();
    let started = Instant::now();
    assert!(scan(&l, now()));
    let read = started.elapsed();
    let size = std::fs::metadata(w.file()).unwrap().len();
    println!("{count} replies read in {read:?}, {} KB", size / 1024);
    for range in Range::ALL {
        let mut times: Vec<Duration> = (0..5)
            .map(|_| {
                let started = Instant::now();
                let query = ReportQuery {
                    range,
                    hidden: Vec::new(),
                };
                assert!(l.report(&query, now()).unwrap().total.replies > 0);
                started.elapsed()
            })
            .collect();
        times.sort();
        println!("{}: {:?}", range.label(), times[2]);
        // Generous: this is a debug build on a busy machine. See the printed times.
        assert!(times[2] < Duration::from_secs(3));
    }
    let started = Instant::now();
    let query = ReportQuery {
        range: Range::Year,
        hidden: Vec::new(),
    };
    let rows = csv(&l, &query, now()).unwrap().lines().count();
    println!("CSV of a year, {rows} lines: {:?}", started.elapsed());
}
