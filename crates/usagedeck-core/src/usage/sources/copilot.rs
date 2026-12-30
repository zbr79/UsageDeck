//! GitHub Copilot CLI's session logs, `~/.copilot/session-state/<session>/events.jsonl`.
//!
//! One `session.usage_record` per model call. Its cost is in premium requests, so it is left out.

use super::log_files::{self, env_dir, time_ms, LineFormat, LogFile, Out};
use super::project::Current;
use super::{LogSource, ScanOutcome, ScanSink};
use crate::pricing::Tokens;
use crate::usage::{stable_hash, Speed, UsageRecord};
use crate::view::ProviderKind;
use serde::Deserialize;
use std::path::PathBuf;

pub struct Copilot;

impl LogSource for Copilot {
    fn id(&self) -> &'static str {
        "copilot-cli"
    }
    fn label(&self) -> &'static str {
        "Copilot CLI"
    }
    fn provider(&self) -> ProviderKind {
        ProviderKind::Copilot
    }
    fn version(&self) -> u32 {
        1
    }
    fn roots(&self) -> Vec<PathBuf> {
        let home = env_dir("COPILOT_HOME").unwrap_or_else(|| log_files::home().join(".copilot"));
        vec![home.join("session-state")]
    }
    fn scan(&self, sink: &mut dyn ScanSink) -> ScanOutcome {
        log_files::scan(&Events, &self.roots(), sink)
    }
}

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    timestamp: Option<String>,
    data: Option<Data>,
}

#[derive(Deserialize)]
struct Data {
    usage: Option<Usage>,
    /// Where a session starts or goes on.
    context: Option<Folder>,
    /// Where it moved to.
    #[serde(flatten)]
    moved_to: Folder,
}

#[derive(Deserialize)]
struct Folder {
    cwd: Option<String>,
    #[serde(rename = "gitRoot")]
    git_root: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    accounting: Option<Accounting>,
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Accounting {
    source_session_id: Option<String>,
}

const USAGE: &str = "session.usage_record";
const FOLDER: [&str; 3] = ["session.start", "session.resume", "session.context_changed"];

struct Events;

impl LineFormat for Events {
    type State = Current;
    const MARKERS: &'static [&'static str] = &[
        "\"session.usage_record\"",
        "\"session.start\"",
        "\"session.resume\"",
        "\"session.context_changed\"",
    ];

    fn is_log(name: &str) -> bool {
        name == "events.jsonl"
    }

    fn line(&self, line: &[u8], file: &LogFile, current: &mut Current, out: &mut Out) {
        let Some(line) = out.parse::<Line>(line, &[USAGE]) else {
            return;
        };
        let (Some(kind), Some(data)) = (line.kind, line.data) else {
            return;
        };
        if FOLDER.contains(&kind.as_str()) {
            let folder = data.context.unwrap_or(data.moved_to);
            if let Some(path) = folder.git_root.or(folder.cwd) {
                current.enter(&path);
            }
        }
        if kind != USAGE {
            return;
        }
        let (Some(id), Some(t), Some(usage)) =
            (line.id, time_ms(line.timestamp.as_deref()), data.usage)
        else {
            return out.malformed(1);
        };
        let input = usage.input_tokens.unwrap_or(0);
        let output = usage.output_tokens.unwrap_or(0);
        // Both cache counts are part of the input.
        let cached = usage.cache_read_tokens.unwrap_or(0).min(input);
        let written = usage.cache_write_tokens.unwrap_or(0).min(input - cached);
        let session = usage.accounting.and_then(|a| a.source_session_id);
        let folder = file.folders.last().map(|f| f.to_string_lossy());
        let session = session.unwrap_or_else(|| folder.unwrap_or_default().into());
        let model = usage.model.unwrap_or_default();
        out.push(UsageRecord {
            t,
            provider: ProviderKind::Copilot,
            price_model: dashed(&model),
            model,
            project: current.project(),
            session: Some(stable_hash(&["copilot", &session])),
            tokens: Tokens {
                input: input - cached - written,
                output,
                cache_read: cached,
                cache_write_5m: written,
                cache_write_1h: 0,
            },
            reasoning: usage.reasoning_tokens.unwrap_or(0).min(output),
            speed: Speed::Standard,
            reported_usd: None,
            // A forked session copies its parent's events, ids included.
            key: Some(stable_hash(&["copilot", &id])),
        });
    }
}

/// Copilot writes `claude-name-1.2` where the price list has `claude-name-1-2`.
fn dashed(model: &str) -> Option<String> {
    let (before, after) = model.split_once('.')?;
    let (name, major) = before.strip_prefix("claude-")?.split_once('-')?;
    let minor = after.split('-').next()?;
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let word = !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase());
    (word && number(major) && number(minor)).then(|| format!("{before}-{after}"))
}

#[cfg(test)]
mod tests {
    use super::super::log_files::testing::*;
    use super::super::MemorySink;
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn a_users_folder() {
        let mut sink = MemorySink::default();
        let (outcome, records) = scan_on(&Events, &fixture("copilot/session-state"), &mut sink);
        assert_eq!((outcome.files, outcome.malformed), (2, 0));
        assert_eq!(records.len(), 4);
        let records = merged(&records);
        assert_eq!(
            brief(&records),
            [
                ("claude-example-7.3", [300, 200, 600, 100, 0, 50]),
                ("gpt-example-5.1", [300, 20, 0, 0, 0, 0]),
                ("gpt-example-5.1", [400, 30, 0, 0, 0, 0]),
            ],
            "the fork's copy counts once"
        );
        let of = |output: u64| records.iter().find(|r| r.tokens.output == output).unwrap();
        assert_eq!(of(200).price_model.as_deref(), Some("claude-example-7-3"));
        assert_eq!(of(20).price_model, None);
        // the repository, then the folder the session moved to
        assert_eq!(of(200).project.as_ref().unwrap().name, "shop");
        assert_eq!(of(20).project.as_ref().unwrap().name, "blog");
        assert_eq!(of(30).project, of(200).project);
        assert_eq!(of(200).session, of(20).session);
        assert_ne!(of(200).session, of(30).session);
    }

    #[test]
    fn cut_anywhere() {
        let dir = fixture("copilot/session-state/33333333-0000-4000-8000-000000000001");
        let text = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        check_every_cut(&Events, "s1/events.jsonl", &text);
    }

    #[test]
    fn the_price_lists_name_of_a_claude_model() {
        let dashed = |model: &str| dashed(model).unwrap_or_default();
        assert_eq!(dashed("claude-example-7.3"), "claude-example-7-3");
        assert_eq!(dashed("claude-example-7.3-fast"), "claude-example-7-3-fast");
        for other in [
            "claude-example-7-3",
            "claude-example-7",
            "claude-example-7.x",
            "claude-example-7.",
            "claude-7.3-example",
            "gpt-example-5.1",
            "claude-example-7.3.1",
        ] {
            assert_eq!(dashed(other), "", "{other}");
        }
    }

    #[test]
    fn what_makes_no_sense() {
        let entry = |key: &str, value: Value| {
            let mut entry = json!({
                "type": "session.usage_record", "id": "e1", "timestamp": "2026-03-02T10:00:00Z",
                "data": { "usage": { "model": "gpt-example-5.1", "inputTokens": 5 } },
            });
            entry[key] = value;
            format!("{entry}\n")
        };
        let good = entry("x", json!(1));
        let (records, malformed) = read(&Events, "s1/events.jsonl", &good);
        assert_eq!((records.len(), malformed), (1, 0));
        let bad = [
            entry("id", Value::Null),
            entry("timestamp", json!("yesterday")),
            entry("data", json!({})),
            entry("data", json!({ "usage": { "inputTokens": 5 } })),
            entry(
                "data",
                json!({ "usage": { "model": "m", "inputTokens": 1.5 } }),
            ),
            entry(
                "data",
                json!({ "usage": { "model": "m", "inputTokens": u64::MAX } }),
            ),
            "{\"type\":\"session.usage_record\"\n".to_string(),
        ];
        let text = format!("{}{good}", bad.concat());
        let (records, malformed) = read(&Events, "s1/events.jsonl", &text);
        assert_eq!((records.len(), malformed), (1, bad.len()));
        // a start of a new shape costs the project, not the count
        let text = format!("{{\"type\":\"session.start\",\"data\":7}}\n{good}");
        let (records, malformed) = read(&Events, "s1/events.jsonl", &text);
        assert_eq!((records[0].project.clone(), malformed), (None, 0));
    }
}
