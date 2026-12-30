//! Claude Code's transcripts, `~/.claude/projects/<folder>/**/*.jsonl`.
//!
//! One line per content block, each with the whole reply's usage so far: every version is sent
//! with the reply's key, and the ledger keeps the largest counts. A sub-agent has a file of its own
//! below the session's folder and carries the session's id.
//!
//! `usage.iterations` lists the model calls behind a reply. The reply's own counts cover the calls
//! that wrote it. An advisor's, a compaction's and a declined attempt's are billed on top of them,
//! so they become records of their own.

use super::log_files::{self, folder_named, time_ms, LineFormat, LogFile, Maybe, Out};
use super::project::{started_in, Current};
use super::{LogSource, ScanOutcome, ScanSink};
use crate::pricing::Tokens;
use crate::usage::{stable_hash, Speed, UsageRecord};
use crate::view::ProviderKind;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub struct ClaudeCode;

impl LogSource for ClaudeCode {
    fn id(&self) -> &'static str {
        "claude-code"
    }
    fn label(&self) -> &'static str {
        "Claude Code"
    }
    fn provider(&self) -> ProviderKind {
        ProviderKind::Claude
    }
    fn version(&self) -> u32 {
        1
    }
    fn roots(&self) -> Vec<PathBuf> {
        let dirs = std::env::var("CLAUDE_CONFIG_DIR").unwrap_or_default();
        roots_in(&log_files::home(), &dirs)
    }
    fn scan(&self, sink: &mut dyn ScanSink) -> ScanOutcome {
        log_files::scan(&Transcript, &self.roots(), sink)
    }
}

/// The default places count even when `CLAUDE_CONFIG_DIR` (several folders, separated by commas)
/// names others: what was used before it was set is there.
fn roots_in(home: &Path, config_dirs: &str) -> Vec<PathBuf> {
    let mut homes = vec![home.join(".claude"), home.join(".config").join("claude")];
    for dir in config_dirs.split(',') {
        homes.extend(folder_named(dir.trim(), home).filter(|dir| !homes.contains(dir)));
    }
    homes
        .iter()
        .flat_map(|home| [home.join("projects"), home.join("transcripts")])
        .collect()
}

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    cwd: Option<String>,
    /// Written by old versions.
    #[serde(rename = "costUSD")]
    cost_usd: Option<f64>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
}

/// The counts of a reply, or of one of its `iterations`.
#[derive(Deserialize)]
struct Usage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<CacheCreation>,
    output_tokens_details: Option<OutputDetails>,
    speed: Option<String>,
    iterations: Option<Maybe<Vec<Maybe<Iteration>>>>,
}

#[derive(Deserialize)]
struct CacheCreation {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct OutputDetails {
    thinking_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct Iteration {
    #[serde(rename = "type")]
    kind: String,
    model: Option<String>,
    #[serde(flatten)]
    usage: Usage,
}

impl Usage {
    fn tokens(&self) -> Tokens {
        let split = self.cache_creation.as_ref();
        let short = split.and_then(|s| s.ephemeral_5m_input_tokens).unwrap_or(0);
        let long = split.and_then(|s| s.ephemeral_1h_input_tokens).unwrap_or(0);
        // What the split leaves out counts as 5-minute writes, the cheaper kind.
        let written = self.cache_creation_input_tokens.unwrap_or(0);
        Tokens {
            input: self.input_tokens.unwrap_or(0),
            output: self.output_tokens.unwrap_or(0),
            cache_read: self.cache_read_input_tokens.unwrap_or(0),
            cache_write_5m: short.max(written.saturating_sub(long)),
            cache_write_1h: long,
        }
    }

    fn thinking(&self) -> u64 {
        let details = self.output_tokens_details.as_ref();
        let thinking = details.and_then(|d| d.thinking_tokens).unwrap_or(0);
        thinking.min(self.output_tokens.unwrap_or(0))
    }
}

struct Transcript;

impl LineFormat for Transcript {
    type State = Current;
    const MARKERS: &'static [&'static str] = &["\"usage\""];

    fn is_log(name: &str) -> bool {
        // A workflow's journal only repeats what its agents' own files say.
        name.ends_with(".jsonl") && name != "journal.jsonl"
    }

    fn line(&self, line: &[u8], file: &LogFile, current: &mut Current, out: &mut Out) {
        let Some(line) = out.parse::<Line>(line, &["assistant"]) else {
            return;
        };
        if line.kind.as_deref() != Some("assistant") {
            return;
        }
        let Some(message) = line.message else {
            return out.malformed(1);
        };
        let Some(usage) = message.usage else {
            return;
        };
        let model = message.model.unwrap_or_default();
        // Claude Code's own notices, e.g. about an API error.
        if model == "<synthetic>" {
            return;
        }
        let t = time_ms(line.timestamp.as_deref());
        let (Some(t), true) = (t, usage.input_tokens.or(usage.output_tokens).is_some()) else {
            return out.malformed(1);
        };

        if let Some(cwd) = &line.cwd {
            let folder = file.folders.first().map(|f| f.to_string_lossy());
            current.enter(started_in(cwd, &folder.unwrap_or_default()));
        }
        let tokens = usage.tokens();
        let session = line.session_id.unwrap_or_else(|| file.stem());
        let reply = match &message.id {
            Some(id) => stable_hash(&["claude", id, line.request_id.as_deref().unwrap_or("")]),
            None => stable_hash(&["claude", &session, &format!("{t} {model} {tokens:?}")]),
        };
        let record = UsageRecord {
            t,
            provider: ProviderKind::Claude,
            model,
            price_model: None,
            project: current.project(),
            session: Some(stable_hash(&["claude", &session])),
            tokens,
            reasoning: usage.thinking(),
            speed: match usage.speed.as_deref() {
                Some("fast") => Speed::Fast,
                _ => Speed::Standard,
            },
            reported_usd: line.cost_usd.filter(|usd| usd.is_finite() && *usd > 0.0),
            key: Some(reply),
        };

        let iterations = match usage.iterations {
            None => Vec::new(),
            Some(Maybe::Known(iterations)) => iterations,
            Some(Maybe::Unknown(_)) => return out.push(record),
        };
        // With a fallback, the attempts before it were declined and are not in the reply's counts.
        let fallback = iterations
            .iter()
            .any(|i| matches!(i, Maybe::Known(i) if i.kind == "fallback_message"));
        for (n, iteration) in iterations.into_iter().enumerate() {
            let Maybe::Known(call) = iteration else {
                out.malformed(1);
                continue;
            };
            let extra = match call.kind.as_str() {
                "advisor_message" | "compaction" => true,
                // Declined before it wrote anything: the log does not say whether that was billed.
                "message" => fallback && call.usage.output_tokens.unwrap_or(0) > 0,
                _ => false,
            };
            if extra {
                out.push(UsageRecord {
                    model: call.model.unwrap_or_else(|| record.model.clone()),
                    tokens: call.usage.tokens(),
                    reasoning: call.usage.thinking(),
                    reported_usd: None,
                    key: Some(stable_hash(&[
                        "claude",
                        &format!("{reply} {} {n}", call.kind),
                    ])),
                    ..record.clone()
                });
            }
        }
        out.push(record);
    }
}

#[cfg(test)]
mod tests {
    use super::super::log_files::testing::*;
    use super::super::MemorySink;
    use super::*;
    use serde_json::{json, Value};

    const T: &str = "2026-03-02T10:00:00.000Z";

    fn usage(input: u64, output: u64) -> Value {
        json!({ "input_tokens": input, "output_tokens": output })
    }

    /// An assistant line with this `usage`.
    fn reply(usage: Value) -> Value {
        json!({
            "type": "assistant", "timestamp": T, "requestId": "req_1", "sessionId": "s1",
            "cwd": "/srv/shop",
            "message": { "id": "msg_1", "model": "claude-example-7-3", "usage": usage },
        })
    }

    fn read_lines(lines: &[Value]) -> (Vec<UsageRecord>, usize) {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        read(&Transcript, "-srv-shop/s1.jsonl", &text)
    }

    fn read_one(line: Value) -> UsageRecord {
        let (mut records, malformed) = read_lines(&[line]);
        assert_eq!((records.len(), malformed), (1, 0));
        records.remove(0)
    }

    #[test]
    fn a_users_folder() {
        let roots = [fixture("claude/projects"), fixture("claude/transcripts")];
        let mut sink = MemorySink::default();
        let outcome = log_files::scan(&Transcript, &roots, &mut sink);
        assert_eq!((outcome.files, outcome.malformed), (3, 1));
        assert_eq!(sink.records.len(), 8, "every version of a growing reply");

        let records = merged(&sink.records);
        assert_eq!(
            brief(&records),
            [
                ("claude-example-7-3", [12, 400, 20_000, 1500, 500, 150]),
                ("claude-example-7-3", [20, 60, 22_000, 0, 0, 0]),
                ("claude-example-7-3", [30, 90, 22_000, 0, 0, 0]),
                ("claude-example-7-3", [100, 10, 0, 0, 0, 0]),
                ("claude-example-9", [5000, 700, 0, 0, 0, 0]),
                ("claude-example-small-2", [7, 80, 0, 900, 0, 0]),
            ]
        );
        let of = |output: u64| records.iter().find(|r| r.tokens.output == output).unwrap();
        assert_eq!(of(60).speed, Speed::Fast);
        assert_eq!(of(400).speed, Speed::Standard);
        assert_eq!(of(10).reported_usd, Some(0.25));
        assert_eq!(of(400).reported_usd, None);
        // a cd and a sub-agent change neither the project nor the session
        for output in [60, 80, 90, 700] {
            assert_eq!(of(output).project, of(400).project);
            assert_eq!(of(output).session, of(400).session);
        }
        assert_eq!(of(400).project.as_ref().unwrap().name, "shop");
        assert_eq!(of(10).project.as_ref().unwrap().name, "other");
        assert_ne!(of(10).session, of(400).session);
    }

    #[test]
    fn cut_anywhere() {
        let mut second = reply(usage(3, 4));
        second["cwd"] = json!("/srv/other");
        let text = format!("{}\r\n{{\"usage\"\n{second}\n", reply(usage(1, 2)));
        check_every_cut(&Transcript, "p/s1.jsonl", &text);
    }

    #[test]
    fn cache_writes_are_split_by_how_long_they_last() {
        let tokens = |creation: Value| {
            let mut u = usage(1, 1);
            for (key, value) in creation.as_object().unwrap() {
                u[key] = value.clone();
            }
            let t = read_one(reply(u)).tokens;
            (t.cache_write_5m, t.cache_write_1h)
        };
        let split = |short: u64, long: u64| json!({ "ephemeral_5m_input_tokens": short, "ephemeral_1h_input_tokens": long });
        assert_eq!(tokens(json!({ "cache_creation_input_tokens": 9 })), (9, 0));
        assert_eq!(
            tokens(json!({ "cache_creation_input_tokens": 9, "cache_creation": split(4, 5) })),
            (4, 5)
        );
        assert_eq!(
            tokens(json!({ "cache_creation_input_tokens": 9, "cache_creation": split(0, 5) })),
            (4, 5),
            "what the split leaves out"
        );
        assert_eq!(tokens(json!({ "cache_creation": split(4, 5) })), (4, 5));
        assert_eq!(tokens(json!({ "cache_creation": null })), (0, 0));
    }

    #[test]
    fn calls_that_are_billed_on_top_are_records_of_their_own() {
        let call = |kind: &str, model: Option<&str>, input: u64, output: u64| {
            let mut call = usage(input, output);
            call["type"] = json!(kind);
            if let Some(model) = model {
                call["model"] = json!(model);
            }
            call
        };
        let read = |iterations: Value| {
            let mut u = usage(10, 20);
            u["speed"] = json!("fast");
            u["iterations"] = iterations;
            let mut line = reply(u);
            line["costUSD"] = json!(0.5);
            read_lines(&[line])
        };
        let counts = |records: &[UsageRecord]| -> Vec<(String, u64, u64)> {
            records
                .iter()
                .map(|r| (r.model.clone(), r.tokens.input, r.tokens.output))
                .collect()
        };
        let own = ("claude-example-7-3".to_string(), 10, 20);

        let (records, malformed) = read(json!([
            call("message", None, 10, 20),
            call("compaction", None, 500, 60),
            call("advisor_message", Some("claude-example-9"), 700, 80),
            call("advisor_message", Some("claude-example-9"), 700, 80),
        ]));
        assert_eq!(malformed, 0);
        assert_eq!(
            counts(&records),
            [
                ("claude-example-7-3".to_string(), 500, 60),
                ("claude-example-9".to_string(), 700, 80),
                ("claude-example-9".to_string(), 700, 80),
                own.clone(),
            ]
        );
        let mut keys: Vec<_> = records.iter().map(|r| r.key.unwrap()).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), 4);
        assert!(records.iter().all(|r| r.speed == Speed::Fast));
        // the reported cost is the reply's
        assert_eq!(records[0].reported_usd, None);
        assert_eq!(records[3].reported_usd, Some(0.5));

        // the first model declined after it had begun, the second before
        let (records, _) = read(json!([
            call("message", Some("claude-example-8"), 11, 5),
            call("message", Some("claude-example-9"), 11, 0),
            call("fallback_message", Some("claude-example-7-3"), 10, 20),
        ]));
        let declined = ("claude-example-8".to_string(), 11, 5);
        assert_eq!(counts(&records), [declined, own.clone()]);

        // shapes nobody knows yet do not cost the reply
        let (records, malformed) = read(json!([{ "kind": "new" }, 7]));
        assert_eq!((counts(&records), malformed), (vec![own.clone()], 2));
        let (records, malformed) = read(json!({ "count": 1 }));
        assert_eq!((counts(&records), malformed), (vec![own], 0));
    }

    #[test]
    fn without_ids_a_reply_is_known_by_its_content() {
        let line = |output: u64| {
            let mut line = reply(usage(1, output));
            line["message"]["id"] = Value::Null;
            line.as_object_mut().unwrap().remove("requestId");
            line
        };
        let (records, _) = read_lines(&[line(5), line(5), line(6)]);
        assert_eq!(records[0].key, records[1].key);
        assert_ne!(records[0].key, records[2].key);
    }

    #[test]
    fn a_line_without_a_session_belongs_to_the_files() {
        let mut line = reply(usage(1, 2));
        let with = read_one(line.clone()).session;
        line.as_object_mut().unwrap().remove("sessionId");
        assert_eq!(read_one(line).session, with, "the file is called s1.jsonl");
    }

    #[test]
    fn what_is_no_reply_or_makes_no_sense() {
        let with = |key: &str, value: Value| {
            let mut line = reply(usage(1, 2));
            line[key] = value;
            line
        };
        // not replies: nothing to say about them
        let (records, malformed) = read_lines(&[
            with("type", json!("user")),
            with("type", json!("progress")),
            json!({ "type": "progress", "message": "text", "usage": {} }),
            with(
                "message",
                json!({ "id": "a", "content": [{ "input": { "usage": 1 } }] }),
            ),
            with(
                "message",
                json!({ "model": "<synthetic>", "usage": usage(0, 0) }),
            ),
            reply(usage(0, 0)),
        ]);
        assert_eq!((records.len(), malformed), (0, 0));
        // replies, but
        let (records, malformed) = read_lines(&[
            with("timestamp", json!("yesterday")),
            with("timestamp", Value::Null),
            with("message", json!({ "usage": usage(1, 2) })),
            with(
                "message",
                json!({ "model": "x".repeat(200), "usage": usage(1, 2) }),
            ),
            reply(json!({})),
            reply(json!({ "input_tokens": "many", "output_tokens": 2 })),
            reply(json!({ "input_tokens": -1, "output_tokens": 2 })),
            reply(json!({ "input_tokens": u64::MAX, "output_tokens": 2 })),
            reply(json!([1, 2])),
        ]);
        assert_eq!((records.len(), malformed), (0, 9));
    }

    #[test]
    fn where_transcripts_are() {
        let home = Path::new("home");
        let names = |dirs: &str| roots_in(home, dirs);
        let usual = names("");
        assert_eq!(usual.len(), 4);
        assert_eq!(usual[0], home.join(".claude").join("projects"));
        assert_eq!(
            usual[3],
            home.join(".config").join("claude").join("transcripts")
        );
        assert_eq!(names("~/.claude"), usual);
        let more = names(" /a , ~/b,,");
        assert_eq!(more.len(), 8);
        assert_eq!(more[4], Path::new("/a").join("projects"));
        assert_eq!(more[6], home.join("b").join("projects"));
    }
}
