//! Codex's session logs, `~/.codex/sessions/**/*.jsonl`, moved to `archived_sessions` when
//! archived and compressed to `.jsonl.zst` when old. A session found in two places has the same
//! keys in both, so the ledger counts it once.
//!
//! There are two kinds of usage lines. `token_usage_record` reports one request. `token_count`
//! repeats what the status line shows: the last request and the session's running totals, without
//! model or speed, sometimes several times, and with totals that start over when a session is
//! resumed. So the running totals decide whether a `token_count` is a new request.
//!
//! A line that adds up neither way is counted as malformed instead of guessed at: less is counted
//! then, never too much.

use super::log_files::{self, env_dir, time_ms, LineFormat, LogFile, Maybe, Out};
use super::project::Current;
use super::{LogSource, ScanOutcome, ScanSink};
use crate::pricing::Tokens;
use crate::usage::{stable_hash, Speed, UsageRecord};
use crate::view::ProviderKind;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A fork starts with a copy of its parent's log, written in one go: lines closer together than
/// this are still the copy. The first request of its own takes a model's time to answer.
const COPY_GAP_MS: i64 = 1000;
/// Requests kept while no running total has confirmed them.
const MAX_PENDING: usize = 1000;
/// More tokens than a session can have used: a damaged number.
const MAX_COUNT: u64 = 1 << 50;

pub struct Codex;

impl LogSource for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }
    fn label(&self) -> &'static str {
        "Codex"
    }
    fn provider(&self) -> ProviderKind {
        ProviderKind::Codex
    }
    fn version(&self) -> u32 {
        1
    }
    fn roots(&self) -> Vec<PathBuf> {
        let home = env_dir("CODEX_HOME").unwrap_or_else(|| log_files::home().join(".codex"));
        vec![home.join("sessions"), home.join("archived_sessions")]
    }
    fn scan(&self, sink: &mut dyn ScanSink) -> ScanOutcome {
        log_files::scan(&Rollout, &self.roots(), sink)
    }
}

// ---- line shapes (usage fields only) -----------------------------------------------------------

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    payload: Option<Payload>,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
    // session_meta
    id: Option<String>,
    session_id: Option<String>,
    forked_from_id: Option<String>,
    source: Option<Maybe<Source>>,
    // session_meta and turn_context
    cwd: Option<String>,
    // turn_context, and token_usage_record in new versions
    model: Option<String>,
    // token_usage_record
    thread_id: Option<String>,
    response_id: Option<String>,
    usage: Option<Maybe<RawCounts>>,
    // token_count
    info: Option<Maybe<Info>>,
    // thread_settings_applied
    thread_settings: Option<ThreadSettings>,
}

#[derive(Deserialize)]
struct Source {
    #[serde(rename = "subagent")]
    _subagent: Subagent,
}

#[derive(Deserialize)]
struct Subagent {
    #[serde(rename = "thread_spawn")]
    _spawn: ThreadSpawn,
}

#[derive(Deserialize)]
struct ThreadSpawn {
    #[serde(rename = "parent_thread_id")]
    _parent: String,
}

#[derive(Deserialize)]
struct ThreadSettings {
    service_tier: Option<String>,
}

#[derive(Deserialize)]
struct Info {
    last_token_usage: Option<Maybe<RawCounts>>,
    total_token_usage: Option<Maybe<RawCounts>>,
}

#[derive(Deserialize)]
struct RawCounts {
    input_tokens: u64,
    cached_input_tokens: Option<u64>,
    cache_write_input_tokens: Option<u64>,
    output_tokens: u64,
    reasoning_output_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

/// Token counts as Codex keeps them: `input` includes the two cache counts, `output` the
/// reasoning, and `total` can be more than input and output (it is then the context's size).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Counts {
    input: u64,
    cached: u64,
    written: u64,
    output: u64,
    reasoning: u64,
    total: u64,
}

impl Counts {
    fn read(raw: Maybe<RawCounts>) -> Option<Self> {
        let Maybe::Known(raw) = raw else { return None };
        let sum = raw.input_tokens.checked_add(raw.output_tokens)?;
        Self {
            input: raw.input_tokens,
            cached: raw.cached_input_tokens.unwrap_or(0),
            written: raw.cache_write_input_tokens.unwrap_or(0),
            output: raw.output_tokens,
            reasoning: raw.reasoning_output_tokens.unwrap_or(0),
            total: raw.total_tokens.unwrap_or(sum),
        }
        .valid()
    }

    fn valid(self) -> Option<Self> {
        let fits = self.total <= MAX_COUNT
            && self.input.checked_add(self.output)? <= self.total
            && self.cached.checked_add(self.written)? <= self.input
            && self.reasoning <= self.output;
        fits.then_some(self)
    }

    fn each(self, other: Self, f: fn(u64, u64) -> Option<u64>) -> Option<Self> {
        Some(Self {
            input: f(self.input, other.input)?,
            cached: f(self.cached, other.cached)?,
            written: f(self.written, other.written)?,
            output: f(self.output, other.output)?,
            reasoning: f(self.reasoning, other.reasoning)?,
            total: f(self.total, other.total)?,
        })
    }

    fn plus(self, other: Self) -> Option<Self> {
        self.each(other, u64::checked_add)?.valid()
    }

    /// None when any count is lower than the other's.
    fn minus(self, other: Self) -> Option<Self> {
        self.each(other, u64::checked_sub)
    }

    fn is_zero(self) -> bool {
        self.input + self.output == 0
    }
}

// ---- state -------------------------------------------------------------------------------------

/// The running totals after the last line that had or moved them.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Totals {
    counts: Counts,
    at: i64,
}

/// One model request. What it is billed as is settled when it is read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Request {
    t: i64,
    model: String,
    fast: bool,
    counts: Counts,
}

/// What the lines so far said about the session.
#[derive(Default, Serialize, Deserialize)]
struct Session {
    /// Its first `session_meta` was read. Later ones are its parents', copied.
    met: bool,
    id: Option<u64>,
    folder: Current,
    model: String,
    fast: bool,
    totals: Option<Totals>,
    /// The last request counted from a `token_count`.
    last: Option<Counts>,
    /// The request that started the running totals over.
    restart: Option<(i64, Counts)>,
    /// Requests without an id, until the running totals confirm them.
    pending: Vec<Request>,
    /// The requests carry ids: they say everything, and `token_count` adds nothing.
    identified: bool,
    /// Still in the copy of the parent's log. When its last line was written.
    copying: Option<i64>,
}

impl Session {
    /// The next running totals are compared with these.
    fn rebase(&mut self, counts: Counts, t: i64) {
        let at = self.totals.map_or(t, |known| known.at.max(t));
        self.totals = Some(Totals { counts, at });
        if counts.is_zero() {
            self.restart = None;
        }
    }

    fn advance(&mut self, counts: Counts, t: i64) -> bool {
        let known = self.totals.map(|t| t.counts).unwrap_or_default();
        let Some(sum) = known.plus(counts) else {
            return false;
        };
        let at = self.totals.map_or(t, |known| known.at.max(t));
        self.totals = Some(Totals { counts: sum, at });
        true
    }

    /// Whether a usage line belongs to the copy of the parent's log, where it is counted already.
    fn is_copy(&mut self, t: i64) -> bool {
        let Some(before) = self.copying else {
            return false;
        };
        if t - before < COPY_GAP_MS {
            self.copying = Some(t);
            return true;
        }
        self.copying = None;
        self.last = None;
        false
    }

    fn request(&self, t: i64, counts: Counts) -> Request {
        Request {
            t,
            model: self.model.clone(),
            fast: self.fast,
            counts,
        }
    }

    /// `last` and `total` of a `token_count`: absent, unreadable (None inside) or counts.
    /// Returns the requests that are new, or None for counts that make no sense.
    fn token_count(
        &mut self,
        t: i64,
        last: Option<Option<Counts>>,
        total: Option<Option<Counts>>,
        lost: &mut usize,
    ) -> Option<Vec<Request>> {
        let none = Some(Vec::new());
        if last.is_none() && total.is_none() {
            return none;
        }
        let (has_total, last, total) = (total.is_some(), last.flatten(), total.flatten());

        if self.is_copy(t) {
            // Counted in the parent, but the totals go on from here.
            match (total, last) {
                (Some(total), _) => self.rebase(total, t),
                (None, Some(last)) if !has_total && self.last != Some(last) => {
                    self.advance(last, t);
                }
                _ => {}
            }
            self.last = last;
            return none;
        }
        if self.identified {
            if let Some(total) = total {
                self.rebase(total, t);
            }
            return none;
        }

        let before = self.totals;
        // The same totals again, e.g. when only the rate limits changed: no new request.
        let repeated = total.is_some() && total == before.map(|b| b.counts);
        let mut pending = Vec::new();
        if let Some(total) = total {
            // They are what the next ones are compared with even when `last` makes no sense.
            self.rebase(total, t);
            if !repeated {
                pending = std::mem::take(&mut self.pending);
            }
        }
        if has_total && total.is_none() {
            return None;
        }
        let last = last?;
        if last.is_zero() {
            // The size of the context, e.g. after a compaction: not a request.
            self.last = None;
            return none;
        }
        if repeated {
            return none;
        }
        if last.total != last.input + last.output {
            return None;
        }

        let mut new = Vec::new();
        match total {
            None if self.last == Some(last) => return none,
            None if !self.advance(last, t) => return None,
            None => {}
            // A session resumed in a new process starts its totals over with this request.
            Some(total) if total == last => {
                if self.restart == Some((t, last)) {
                    // The very same line again.
                    self.totals = before;
                    self.pending = pending;
                    return none;
                }
                self.restart = Some((t, last));
            }
            Some(total) => {
                let added = before.map(|b| total.minus(b.counts));
                let lowered = added == Some(None);
                let rewound = lowered && before.is_some_and(|b| t > b.at);
                // A fork or a resumed session can take over totals this file never showed, or go
                // on from earlier ones: only the last request is counted then, and what came
                // before it has to make sense too.
                let fits = match added {
                    Some(added) if !rewound => added == Some(last),
                    _ => total.minus(last).and_then(Counts::valid).is_some(),
                };
                if fits && rewound {
                    // The unconfirmed requests can be neither counted nor ruled out.
                    let same = pending.last().is_some_and(|p| p.counts == last);
                    *lost += pending.len() - usize::from(same);
                } else if !fits {
                    let Some(requests) = explained(added.flatten(), last, &pending) else {
                        // An old line written again is not what the next totals follow.
                        let old = before.is_some_and(|b| {
                            t < b.at || (t == b.at && lowered && !total.is_zero())
                        });
                        if old {
                            self.totals = before;
                            self.pending = pending;
                        }
                        return None;
                    };
                    new = requests;
                }
            }
        }
        self.last = Some(last);
        new.push(self.request(t, last));
        Some(new)
    }
}

/// A turn that was stopped can end before a `token_count` reports its last request. The requests
/// since the totals before count only when together they are exactly what was added; the last of
/// them is less `last`, which is counted on its own.
fn explained(added: Option<Counts>, last: Counts, pending: &[Request]) -> Option<Vec<Request>> {
    let (end, start) = pending.split_last()?;
    let sum = pending
        .iter()
        .try_fold(Counts::default(), |sum, p| sum.plus(p.counts))?;
    if added? != sum {
        return None;
    }
    let rest = Request {
        counts: end.counts.minus(last)?.valid()?,
        ..end.clone()
    };
    Some(start.iter().cloned().chain([rest]).collect())
}

// ---- reading -----------------------------------------------------------------------------------

struct Rollout;

impl LineFormat for Rollout {
    type State = Session;
    const MARKERS: &'static [&'static str] = &[
        "\"token_count\"",
        "\"token_usage_record\"",
        "\"turn_context\"",
        "\"thread_settings_applied\"",
        "\"session_meta\"",
    ];

    fn is_log(name: &str) -> bool {
        name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")
    }

    fn line(&self, line: &[u8], file: &LogFile, session: &mut Session, out: &mut Out) {
        let Some(line) = out.parse::<Line>(line, &["event_msg", "token_usage_record"]) else {
            return;
        };
        let t = time_ms(line.timestamp.as_deref());
        let (Some(kind), Some(payload)) = (line.kind, line.payload) else {
            return;
        };
        let id = session
            .id
            .unwrap_or_else(|| stable_hash(&["codex", &file.stem()]));
        match (kind.as_str(), payload.kind.as_deref()) {
            ("session_meta", _) if !session.met => {
                session.met = true;
                session.id = payload
                    .id
                    .or(payload.session_id)
                    .map(|id| stable_hash(&["codex", &id]));
                session.folder.enter(&payload.cwd.unwrap_or_default());
                let spawned = matches!(payload.source, Some(Maybe::Known(_)));
                if spawned || payload.forked_from_id.is_some() {
                    session.copying = t;
                }
            }
            ("turn_context", _) => {
                session.identified = false;
                if let Some(model) = payload.model {
                    session.model = model;
                }
                if let Some(cwd) = payload.cwd {
                    session.folder.enter(&cwd);
                }
            }
            ("event_msg", Some("thread_settings_applied")) => {
                if let Some(settings) = payload.thread_settings {
                    let tier = settings.service_tier;
                    session.fast =
                        matches!(tier.as_deref(), Some("priority" | "fast" | "ultrafast"));
                }
            }
            ("token_usage_record", _) => {
                let (Some(t), Some(counts)) = (t, payload.usage.and_then(Counts::read)) else {
                    return out.malformed(1);
                };
                let mut request = session.request(t, counts);
                if let Some(model) = payload.model.filter(|m| !m.is_empty()) {
                    request.model = model;
                }
                if request.model.is_empty() || session.is_copy(t) {
                    return;
                }
                let Some(response) = payload.response_id.filter(|r| !r.is_empty()) else {
                    session.identified = false;
                    if session.pending.len() == MAX_PENDING {
                        out.malformed(MAX_PENDING);
                        session.pending.clear();
                    }
                    session.pending.push(request);
                    return;
                };
                session.identified = true;
                for (n, earlier) in std::mem::take(&mut session.pending).iter().enumerate() {
                    session.advance(earlier.counts, earlier.t);
                    push(earlier, None, n, id, session, out);
                }
                session.advance(counts, t);
                // A copied line keeps the thread it was written for.
                let thread = payload.thread_id.unwrap_or_else(|| format!("{id:x}"));
                let key = stable_hash(&["codex", &thread, &response]);
                push(&request, Some(key), 0, id, session, out);
            }
            ("event_msg", Some("token_count")) => {
                let Some(info) = payload.info else { return };
                let Maybe::Known(info) = info else {
                    return out.malformed(1);
                };
                // Codex writes the counts again once it knows the model.
                let (Some(t), false) = (t, session.model.is_empty()) else {
                    return;
                };
                let last = info.last_token_usage.map(Counts::read);
                let total = info.total_token_usage.map(Counts::read);
                let mut lost = 0;
                let new = session.token_count(t, last, total, &mut lost);
                out.malformed(lost + usize::from(new.is_none()));
                for (n, request) in new.iter().flatten().enumerate() {
                    push(request, None, n, id, session, out);
                }
            }
            _ => {}
        }
    }
}

/// Without a key of its own, a request is known by its session, time and counts, and the running
/// totals when there are any.
fn push(request: &Request, key: Option<u64>, n: usize, id: u64, session: &Session, out: &mut Out) {
    let c = request.counts;
    if c.is_zero() {
        return;
    }
    let key = key.unwrap_or_else(|| {
        let totals = session.totals.map(|t| t.counts);
        let what = format!("{id:x} {} {n} {c:?} {totals:?}", request.t);
        stable_hash(&["codex", &what])
    });
    out.push(UsageRecord {
        t: request.t,
        provider: ProviderKind::Codex,
        model: request.model.clone(),
        price_model: None,
        project: session.folder.project(),
        session: Some(id),
        tokens: Tokens {
            input: c.input - c.cached - c.written,
            output: c.output,
            cache_read: c.cached,
            cache_write_5m: c.written,
            cache_write_1h: 0,
        },
        reasoning: c.reasoning,
        speed: if request.fast {
            Speed::Fast
        } else {
            Speed::Standard
        },
        reported_usd: None,
        key: Some(key),
    });
}

#[cfg(test)]
mod tests {
    use super::super::log_files::testing::*;
    use super::super::MemorySink;
    use super::*;
    use serde_json::{json, Value};

    const FILE: &str = "2026/03/02/rollout-2026-03-02T10-00-00-s1.jsonl";
    /// 2026-03-02T10:00:00Z
    const START: i64 = 1_772_445_600_000;

    fn line(ms: i64, kind: &str, payload: Value) -> String {
        let t = chrono::DateTime::from_timestamp_millis(START + ms).unwrap();
        let line = json!({ "timestamp": t.to_rfc3339(), "type": kind, "payload": payload });
        format!("{line}\n")
    }
    fn meta(ms: i64, payload: Value) -> String {
        line(ms, "session_meta", payload)
    }
    fn turn(ms: i64, model: &str) -> String {
        line(ms, "turn_context", json!({ "model": model }))
    }
    fn tier(ms: i64, tier: Value) -> String {
        let settings = json!({ "service_tier": tier });
        let payload = json!({ "type": "thread_settings_applied", "thread_settings": settings });
        line(ms, "event_msg", payload)
    }
    fn n(input: u64, output: u64) -> Value {
        json!({
            "input_tokens": input, "cached_input_tokens": 0, "output_tokens": output,
            "reasoning_output_tokens": 0, "total_tokens": input + output,
        })
    }
    fn count(ms: i64, last: Value, total: Value) -> String {
        let info = json!({ "last_token_usage": last, "total_token_usage": total });
        let payload = json!({ "type": "token_count", "info": info });
        line(ms, "event_msg", payload)
    }
    /// A `token_usage_record`, without an id when `id` is empty.
    fn request(ms: i64, id: &str, usage: Value) -> String {
        let payload = json!({ "response_id": id, "usage": usage });
        line(ms, "token_usage_record", payload)
    }

    /// The output tokens of what is counted, and the malformed lines.
    fn outputs(lines: &[String]) -> (Vec<u64>, usize) {
        let (records, malformed) = read(&Rollout, FILE, &lines.concat());
        (
            merged(&records).iter().map(|r| r.tokens.output).collect(),
            malformed,
        )
    }

    #[test]
    fn a_users_folder() {
        let roots = [
            fixture("codex/sessions"),
            fixture("codex/archived_sessions"),
        ];
        let mut sink = MemorySink::default();
        let outcome = log_files::scan(&Rollout, &roots, &mut sink);
        assert_eq!((outcome.files, outcome.malformed), (2, 0));
        assert_eq!(sink.records.len(), 6);
        let records = merged(&sink.records);
        assert_eq!(
            brief(&records),
            [
                ("gpt-example-5", [400, 200, 600, 0, 0, 50]),
                ("other-example-2", [100, 300, 1500, 100, 0, 20]),
                ("other-example-2", [400, 100, 1100, 0, 0, 0]),
            ],
            "the archived copy counts once"
        );
        for r in &records {
            assert_eq!(r.project.as_ref().unwrap().name, "shop");
            assert_eq!(r.session, records[0].session);
            let fast = r.model == "gpt-example-5";
            assert_eq!(r.speed == Speed::Fast, fast);
        }
    }

    /// Resuming in the middle needs the model, the speed, the totals and the waiting requests.
    #[test]
    fn cut_anywhere() {
        let text = [
            meta(0, json!({ "id": "s1", "cwd": "/srv/shop" })),
            tier(1, json!("priority")),
            turn(2, "gpt-example-5"),
            count(5000, n(10, 1), n(10, 1)),
            count(5001, n(10, 1), n(10, 1)),
            request(6000, "", n(20, 2)),
            request(7000, "", n(30, 3)),
            count(7001, n(30, 3), n(60, 6)),
        ]
        .concat();
        let (records, malformed) = read(&Rollout, FILE, &text);
        let counted: Vec<_> = records.iter().map(|r| r.tokens.output).collect();
        assert_eq!((counted, malformed), (vec![1, 2, 3], 0));
        assert!(records.iter().all(|r| r.speed == Speed::Fast));
        check_every_cut(&Rollout, FILE, &text);
    }

    #[test]
    fn a_repeated_count_is_no_request() {
        let lines = [
            turn(0, "m"),
            // without running totals, as old versions write it
            count(1000, n(100, 10), Value::Null),
            count(1100, n(100, 10), Value::Null),
            count(2000, n(100, 11), Value::Null),
            // with them: they go on from what was counted
            count(3000, n(5, 4), n(205, 25)),
            count(3100, n(5, 4), n(205, 25)),
            count(3200, n(7, 7), n(205, 25)),
        ];
        assert_eq!(outputs(&lines), (vec![10, 11, 4], 0));
    }

    #[test]
    fn totals_from_elsewhere_count_only_the_last_request() {
        let lines = [
            turn(0, "m"),
            count(1000, n(100, 20), n(500, 60)),
            count(2000, n(10, 2), n(510, 62)),
        ];
        assert_eq!(outputs(&lines), (vec![20, 2], 0));
        // less in total than in one request
        let lines = [turn(0, "m"), count(1000, n(100, 20), n(50, 60))];
        assert_eq!(outputs(&lines), (vec![], 1));
    }

    #[test]
    fn a_resumed_session_starts_its_totals_over() {
        let restart = count(9000, n(30, 5), n(30, 5));
        let lines = [
            turn(0, "m"),
            count(1000, n(100, 20), n(100, 20)),
            restart.clone(),
            count(10_000, n(10, 2), n(40, 7)),
            // the same line again, and another request that happens to be as large
            restart,
            count(11_000, n(20, 3), n(60, 10)),
            count(12_000, n(30, 5), n(30, 5)),
        ];
        assert_eq!(outputs(&lines), (vec![20, 5, 2, 3, 5], 0));
    }

    #[test]
    fn a_session_that_goes_on_from_earlier_totals() {
        let lines = [
            turn(0, "m"),
            count(1000, n(100, 20), n(100, 20)),
            count(2000, n(100, 20), n(200, 40)),
            // back to the first, then on
            count(3000, n(50, 5), n(150, 25)),
            count(4000, n(50, 6), n(200, 31)),
        ];
        assert_eq!(outputs(&lines), (vec![20, 20, 5, 6], 0));
        // an old line written again changes nothing
        let lines = [
            turn(0, "m"),
            count(1000, n(100, 20), n(300, 60)),
            count(2000, n(100, 21), n(400, 81)),
            count(1000, n(100, 20), n(300, 60)),
            count(3000, n(10, 1), n(410, 82)),
        ];
        assert_eq!(outputs(&lines), (vec![20, 21, 1], 1));
    }

    #[test]
    fn totals_that_do_not_add_up_are_not_guessed_at() {
        let lines = [
            turn(0, "m"),
            count(1000, n(100, 20), n(100, 20)),
            // 900 more than the request
            count(2000, n(10, 2), n(1010, 22)),
            count(3000, n(10, 3), n(1020, 25)),
        ];
        assert_eq!(outputs(&lines), (vec![20, 3], 1));
    }

    #[test]
    fn the_size_of_the_context_is_no_request() {
        let mut size = n(0, 0);
        size["total_tokens"] = json!(9000);
        let lines = [
            turn(0, "m"),
            count(1000, n(100, 20), n(100, 20)),
            count(2000, size.clone(), n(100, 20)),
            count(3000, size, n(0, 0)),
            count(4000, n(100, 20), n(100, 20)),
        ];
        assert_eq!(outputs(&lines), (vec![20, 20], 0));
    }

    /// Turns stopped before a `token_count` showed their last requests, over midnight.
    #[test]
    fn requests_of_interrupted_turns_keep_their_own_model_speed_and_time() {
        let day = 14 * 3_600_000;
        let lines = [
            meta(0, json!({ "id": "s1" })),
            turn(0, "a"),
            request(1000, "", n(100, 20)),
            count(1100, n(100, 20), n(100, 20)),
            request(day - 1, "", n(150, 10)),
            request(day + 1, "", n(50, 5)),
            // only the rate limits changed
            count(day + 2, n(100, 20), n(100, 20)),
            tier(day + 3, json!("fast")),
            turn(day + 3, "b"),
            request(day + 4, "", n(30, 4)),
            tier(day + 5, json!("default")),
            turn(day + 5, "a"),
            request(day + 6, "", n(200, 30)),
            count(day + 7, n(200, 30), n(530, 69)),
        ];
        let (records, malformed) = read(&Rollout, FILE, &lines.concat());
        assert_eq!(malformed, 0);
        let seen: Vec<_> = records
            .iter()
            .map(|r| (r.t - START, r.model.as_str(), r.speed, r.tokens.output))
            .collect();
        assert_eq!(
            seen,
            [
                (1100, "a", Speed::Standard, 20),
                (day - 1, "a", Speed::Standard, 10),
                (day + 1, "a", Speed::Standard, 5),
                (day + 4, "b", Speed::Fast, 4),
                (day + 7, "a", Speed::Standard, 30),
            ]
        );
        assert_eq!(merged(&records).len(), 5);
    }

    #[test]
    fn identified_requests_say_everything() {
        let lines = [
            turn(0, "m"),
            count(1000, n(100, 20), n(1000, 200)),
            // a resume shows older totals, a compaction none
            request(2000, "r1", n(80, 10)),
            count(2001, n(80, 10), n(580, 110)),
            request(3000, "r2", n(90, 15)),
            request(3000, "r2", n(90, 15)),
            turn(4000, "m"),
            request(4500, "r3", n(30, 5)),
            count(4501, n(30, 5), n(610, 115)),
            // an older version goes on: totals only
            turn(5000, "m"),
            count(6000, n(20, 2), n(630, 117)),
            // and requests without ids, until a newer one takes over
            request(7000, "", n(15, 3)),
            turn(8000, "m"),
            request(9000, "r4", n(25, 6)),
            count(9001, n(25, 6), n(670, 126)),
        ];
        assert_eq!(outputs(&lines), (vec![20, 10, 15, 5, 2, 3, 6], 0));
    }

    #[test]
    fn a_request_can_name_its_model() {
        let named = line(
            1000,
            "token_usage_record",
            json!({ "response_id": "r1", "model": "b", "usage": n(10, 1) }),
        );
        let (records, _) = read(&Rollout, FILE, &format!("{}{named}", turn(0, "a")));
        assert_eq!(records[0].model, "b");
    }

    #[test]
    fn a_fork_does_not_count_its_parents_requests() {
        for parent in [
            json!({ "id": "child", "forked_from_id": "s1", "cwd": "/srv/shop" }),
            json!({ "id": "child", "source": { "subagent": { "thread_spawn": { "parent_thread_id": "s1" } } } }),
        ] {
            let lines = [
                meta(0, parent),
                meta(0, json!({ "id": "s1", "cwd": "/srv/other" })),
                turn(1, "m"),
                count(2, n(100, 10), n(100, 10)),
                request(3, "r1", n(5, 5)),
                count(700, n(200, 20), n(300, 30)),
                // its own, a model's answer later
                count(7000, n(200, 20), n(500, 50)),
                count(7100, n(400, 40), n(900, 90)),
            ];
            let (records, malformed) = read(&Rollout, FILE, &lines.concat());
            let counted: Vec<_> = records.iter().map(|r| r.tokens.output).collect();
            assert_eq!((counted, malformed), (vec![20, 40], 0));
            assert_eq!(records[0].session, Some(stable_hash(&["codex", "child"])));
        }
        // a sub-agent of another kind starts empty
        let lines = [
            meta(
                0,
                json!({ "id": "child", "source": { "subagent": "review" } }),
            ),
            turn(1, "m"),
            count(2, n(100, 10), n(100, 10)),
        ];
        assert_eq!(outputs(&lines), (vec![10], 0));
        // without totals the copy still moves them on
        let lines = [
            meta(0, json!({ "id": "child", "forked_from_id": "s1" })),
            turn(1, "m"),
            count(2, n(100, 10), Value::Null),
            count(3, n(100, 11), Value::Null),
            count(9000, n(7, 7), n(207, 28)),
        ];
        assert_eq!(outputs(&lines), (vec![7], 0));
    }

    #[test]
    fn a_copied_request_is_known_by_its_thread() {
        let of = |thread: &str| {
            line(
                5000,
                "token_usage_record",
                json!({ "thread_id": thread, "response_id": "r1", "usage": n(10, 1) }),
            )
        };
        let session = |id: &str, thread: &str| {
            let text = [meta(0, json!({ "id": id })), turn(1, "m"), of(thread)].concat();
            read(&Rollout, FILE, &text).0.remove(0).key
        };
        assert_eq!(session("s1", "s1"), session("child", "s1"));
        assert_ne!(session("s1", "s1"), session("child", "child"));
    }

    #[test]
    fn what_makes_no_sense() {
        let mut cached = n(10, 1);
        cached["cached_input_tokens"] = json!(11);
        let mut thought = n(10, 1);
        thought["reasoning_output_tokens"] = json!(2);
        let mut short = n(10, 1);
        short["total_tokens"] = json!(10);
        let mut long = n(10, 1);
        long["total_tokens"] = json!(12);
        let mut huge = n(10, 1);
        huge["output_tokens"] = json!(u64::MAX);
        let bad = [
            cached,
            thought,
            short,
            long,
            huge,
            json!({ "output_tokens": 1 }),
            json!({ "input_tokens": -1, "output_tokens": 1 }),
            json!("many"),
            json!([1, 2, 3]),
        ];
        for last in bad {
            let lines = [
                turn(0, "m"),
                count(1000, last.clone(), Value::Null),
                count(2000, n(5, 2), Value::Null),
            ];
            assert_eq!(outputs(&lines), (vec![2], 1), "{last}");
        }
        let lines = [
            turn(0, "m"),
            count(1000, n(5, 2), json!("many")),
            line(
                2000,
                "event_msg",
                json!({ "type": "token_count", "info": 5 }),
            ),
            line(3000, "token_usage_record", json!({ "response_id": "r1" })),
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\"\n".to_string(),
            // nothing to count and nothing wrong
            line(
                4000,
                "event_msg",
                json!({ "type": "token_count", "info": null }),
            ),
            count(5000, Value::Null, Value::Null),
            line(
                6000,
                "event_msg",
                json!({ "type": "other", "text": "token_count" }),
            ),
            line(7000, "turn_context", json!({ "model": null })),
            line(8000, "session_meta", json!([])),
        ];
        assert_eq!(outputs(&lines), (vec![], 4));
        // no model yet: Codex writes the counts again later
        assert_eq!(outputs(&[count(1000, n(5, 2), n(5, 2))]), (vec![], 0));
    }

    #[test]
    fn waiting_requests_are_not_kept_without_end() {
        let mut text = turn(0, "m");
        for ms in 0..2500 {
            text += &request(ms, "", n(1, 1));
        }
        let dir = TempDir::new();
        dir.write(FILE, &text);
        let mut sink = MemorySink::default();
        let (outcome, records) = scan_on(&Rollout, dir.path(), &mut sink);
        assert!(records.is_empty());
        assert_eq!(outcome.malformed, 2 * MAX_PENDING);
        let state = sink.marks.values().next().unwrap().state.as_ref().unwrap();
        assert!(state.len() < 200 * MAX_PENDING, "{}", state.len());
    }

    #[test]
    fn the_saved_state_names_no_session_and_no_path() {
        let text = [
            meta(0, json!({ "id": "secret-id", "cwd": "/srv/secret/shop" })),
            line(
                1,
                "turn_context",
                json!({ "model": "m", "cwd": "/srv/secret/shop" }),
            ),
            count(5000, n(10, 1), n(10, 1)),
        ]
        .concat();
        let dir = TempDir::new();
        dir.write("secret-file.jsonl", &text);
        let mut sink = MemorySink::default();
        scan_on(&Rollout, dir.path(), &mut sink);
        let marks = format!("{:?}", sink.marks);
        assert!(
            marks.contains("shop") && !marks.contains("secret"),
            "{marks}"
        );
    }
}
