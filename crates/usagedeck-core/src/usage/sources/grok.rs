//! Grok's session logs, `~/.grok/sessions/<folder>/<session>/updates.jsonl`.
//!
//! One line per finished turn, with the counts of each model it used and what Grok says it cost.

use super::log_files::{self, env_dir, LineFormat, LogFile, Out};
use super::project::Current;
use super::{LogSource, ScanOutcome, ScanSink};
use crate::pricing::Tokens;
use crate::usage::{stable_hash, Speed, UsageRecord};
use crate::view::ProviderKind;
use percent_encoding::percent_decode;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Grok's unit of money.
const TICKS_PER_USD: f64 = 10_000_000_000.0;

pub struct Grok;

impl LogSource for Grok {
    fn id(&self) -> &'static str {
        "grok"
    }
    fn label(&self) -> &'static str {
        "Grok"
    }
    fn provider(&self) -> ProviderKind {
        ProviderKind::Grok
    }
    fn version(&self) -> u32 {
        1
    }
    fn roots(&self) -> Vec<PathBuf> {
        let home = env_dir("GROK_HOME").unwrap_or_else(|| log_files::home().join(".grok"));
        vec![home.join("sessions")]
    }
    fn scan(&self, sink: &mut dyn ScanSink) -> ScanOutcome {
        log_files::scan(&Updates, &self.roots(), sink)
    }
}

#[derive(Deserialize)]
struct Line {
    /// Seconds, or ms.
    timestamp: Option<f64>,
    params: Option<Params>,
}

#[derive(Deserialize)]
struct Params {
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "_meta")]
    meta: Option<Meta>,
    update: Option<Update>,
}

#[derive(Deserialize)]
struct Meta {
    #[serde(rename = "agentTimestampMs")]
    agent_timestamp_ms: Option<f64>,
}

#[derive(Deserialize)]
struct Update {
    #[serde(rename = "sessionUpdate")]
    kind: Option<String>,
    prompt_id: Option<String>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(flatten)]
    total: Counts,
    #[serde(rename = "modelUsage")]
    models: Option<BTreeMap<String, Counts>>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Counts {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_read_tokens: Option<u64>,
    cache_creation_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    cost_usd_ticks: Option<f64>,
}

impl Counts {
    fn tokens(&self) -> Tokens {
        let cached = self.cached_read_tokens.unwrap_or(0);
        let written = self.cache_creation_tokens.unwrap_or(0);
        let input = self.input_tokens.unwrap_or(0);
        Tokens {
            // Grok counts the cached part as input too.
            input: input.saturating_sub(cached).saturating_sub(written),
            output: self.output_tokens.unwrap_or(0),
            cache_read: cached,
            cache_write_5m: written,
            cache_write_1h: 0,
        }
    }

    fn usd(&self) -> Option<f64> {
        let ticks = self.cost_usd_ticks.filter(|t| t.is_finite() && *t >= 0.0)?;
        Some(ticks / TICKS_PER_USD)
    }
}

fn size(t: &Tokens) -> f64 {
    [t.input, t.output, t.cache_read, t.cache_write_5m]
        .iter()
        .map(|n| *n as f64)
        .sum()
}

struct Updates;

impl LineFormat for Updates {
    type State = Current;
    const MARKERS: &'static [&'static str] = &["\"turn_completed\""];

    fn is_log(name: &str) -> bool {
        name == "updates.jsonl"
    }

    fn line(&self, line: &[u8], file: &LogFile, current: &mut Current, out: &mut Out) {
        let Some(line) = out.parse::<Line>(line, &[]) else {
            return;
        };
        let Some(params) = line.params else { return };
        let Some(update) = params.update else { return };
        if update.kind.as_deref() != Some("turn_completed") {
            return;
        }
        // A turn that was stopped before it began has no usage.
        let Some(usage) = update.usage else { return };
        let time = params
            .meta
            .and_then(|m| m.agent_timestamp_ms)
            .or(line
                .timestamp
                .map(|t| if t > 1e12 { t } else { t * 1000.0 }));
        let Some(t) = time else {
            return out.malformed(1);
        };
        let t = t as i64;

        let folder = |n: usize| file.folders.get(n).map(|f| f.to_string_lossy());
        if let Some(cwd) = folder(0) {
            current.enter(&percent_decode(cwd.as_bytes()).decode_utf8_lossy());
        }
        let session = params.session_id.or(folder(1).map(Into::into));
        let session = session.unwrap_or_default();

        let mut models: Vec<(String, Counts)> = usage
            .models
            .unwrap_or_default()
            .into_iter()
            .filter(|(model, counts)| !model.is_empty() && !counts.tokens().is_empty())
            .collect();
        if models.is_empty() {
            models.push(("grok".to_string(), usage.total.clone()));
        }
        // Models without a cost of their own share what is left of the turn's, by their tokens.
        let known: f64 = models.iter().filter_map(|(_, c)| c.usd()).sum();
        let left = usage.total.usd().map(|usd| (usd - known).max(0.0));
        let sharing: f64 = models
            .iter()
            .filter(|(_, c)| c.usd().is_none())
            .map(|(_, c)| size(&c.tokens()))
            .sum();

        // Prompt ids start again with every Grok process: the time tells such turns apart.
        let turn = format!("{} {t}", update.prompt_id.unwrap_or_default());
        for (model, counts) in models {
            let tokens = counts.tokens();
            let share = || left.map(|usd| usd * size(&tokens) / sharing);
            out.push(UsageRecord {
                t,
                provider: ProviderKind::Grok,
                key: Some(stable_hash(&[
                    "grok",
                    &session,
                    &turn,
                    &model,
                    &format!("{} {}", tokens.prompt(), tokens.output),
                ])),
                model,
                price_model: None,
                project: current.project(),
                session: Some(stable_hash(&["grok", &session])),
                tokens,
                reasoning: counts.reasoning_tokens.unwrap_or(0).min(tokens.output),
                speed: Speed::Standard,
                reported_usd: counts.usd().or_else(share),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::log_files::testing::*;
    use super::super::MemorySink;
    use super::*;
    use serde_json::{json, Value};

    const FILE: &str = "%2Fsrv%2Fshop/s1/updates.jsonl";

    fn turn(usage: Value) -> Value {
        json!({
            "timestamp": 1_772_445_600,
            "params": {
                "sessionId": "s1",
                "_meta": { "agentTimestampMs": 1_772_445_600_123_u64 },
                "update": { "sessionUpdate": "turn_completed", "prompt_id": "p1", "usage": usage },
            },
        })
    }

    fn read_lines(lines: &[Value]) -> (Vec<UsageRecord>, usize) {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        read(&Updates, FILE, &text)
    }

    #[test]
    fn a_users_folder() {
        let mut sink = MemorySink::default();
        let (outcome, records) = scan_on(&Updates, &fixture("grok/sessions"), &mut sink);
        assert_eq!((outcome.files, outcome.malformed), (1, 0));
        assert_eq!(
            brief(&records),
            [
                ("grok-example-4", [300, 200, 600, 100, 0, 50]),
                ("grok-example-4", [1000, 200, 0, 0, 0, 0]),
                ("grok-example-mini", [500, 100, 0, 0, 0, 0]),
            ]
        );
        let mut usd: Vec<_> = records.iter().filter_map(|r| r.reported_usd).collect();
        usd.sort_by(f64::total_cmp);
        assert_eq!(
            usd,
            [0.001, 0.003, 0.003],
            "the last is what the turn has left"
        );
        for r in &records {
            assert_eq!(r.project.as_ref().unwrap().name, "shop");
            assert_eq!(r.session, records[0].session);
        }
    }

    #[test]
    fn cut_anywhere() {
        let dir = fixture("grok/sessions/%2Fsrv%2Fshop/22222222-0000-4000-8000-000000000001");
        let text = std::fs::read_to_string(dir.join("updates.jsonl")).unwrap();
        check_every_cut(&Updates, FILE, &text);
    }

    #[test]
    fn a_turns_cost_is_shared_out_once() {
        let ticks = |usd: f64| usd * TICKS_PER_USD;
        let counts = |input: u64| json!({ "inputTokens": input });
        let priced =
            |input: u64, usd: f64| json!({ "inputTokens": input, "costUsdTicks": ticks(usd) });
        let (mut records, _) = read_lines(&[turn(json!({
            "costUsdTicks": ticks(1.0),
            "modelUsage": {
                "free": priced(50, 0.0), "negative": priced(100, -1.0), "none": counts(300),
                "priced": priced(10, 0.2), "unused": priced(0, 0.5),
            },
        }))]);
        records.sort_by(|a, b| a.model.cmp(&b.model));
        let usd: Vec<_> = records
            .iter()
            .map(|r| (r.model.as_str(), (r.reported_usd.unwrap() * 1000.0).round()))
            .collect();
        assert_eq!(
            usd,
            [
                ("free", 0.0),
                ("negative", 200.0),
                ("none", 600.0),
                ("priced", 200.0)
            ]
        );
        // nothing reported
        let (records, _) = read_lines(&[turn(json!({ "modelUsage": { "a": counts(5) } }))]);
        assert_eq!(records[0].reported_usd, None);
    }

    #[test]
    fn a_turn_without_models_is_groks() {
        let usage = json!({
            "inputTokens": 100, "cachedReadTokens": 150, "outputTokens": 5, "reasoningTokens": 9,
            "modelUsage": { "grok-example-4": { "inputTokens": 0 } },
        });
        let (records, _) = read_lines(&[turn(usage)]);
        assert_eq!(brief(&records), [("grok", [0, 5, 150, 0, 0, 5])]);
    }

    #[test]
    fn a_prompt_id_can_come_again() {
        let first = turn(json!({ "inputTokens": 5 }));
        let mut later = first.clone();
        later["params"]["_meta"] = Value::Null;
        later["timestamp"] = json!(1_772_449_200);
        let mut in_ms = later.clone();
        in_ms["timestamp"] = json!(1_772_449_200_000_u64);
        let (records, malformed) = read_lines(&[first.clone(), first, later, in_ms]);
        assert_eq!((records.len(), malformed), (4, 0));
        assert_eq!(records[2].t, 1_772_449_200_000);
        assert_eq!(merged(&records).len(), 2);
    }

    #[test]
    fn what_is_no_turn_or_makes_no_sense() {
        let mut timeless = turn(json!({ "inputTokens": 5 }));
        timeless["params"]["_meta"] = Value::Null;
        timeless["timestamp"] = Value::Null;
        let mut other = turn(json!({ "inputTokens": 5 }));
        other["params"]["update"]["sessionUpdate"] = json!("plan");
        other["params"]["update"]["title"] = json!("turn_completed");
        let (records, malformed) = read_lines(&[
            other,
            json!({ "note": "turn_completed" }),
            turn(Value::Null),
            turn(json!({ "inputTokens": 0 })),
        ]);
        assert_eq!((records.len(), malformed), (0, 0));
        let (records, malformed) = read_lines(&[
            timeless,
            turn(json!({ "inputTokens": "many" })),
            turn(json!({ "inputTokens": -4 })),
            turn(json!({ "inputTokens": u64::MAX })),
            turn(json!({ "modelUsage": [1] })),
        ]);
        assert_eq!((records.len(), malformed), (0, 5));
    }
}
