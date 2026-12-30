//! Works out reports away from the UI thread. One worker at a time; only the newest request
//! waits, so quick clicks never pile up.

use super::format::{count, counted, money_short, tokens};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Mutex;
use usagedeck_core::usage::ledger;
use usagedeck_core::usage::limits::LimitHistory;
use usagedeck_core::usage::report::{Highlight, Metric, Range, ReportQuery, UsageReport};
use usagedeck_core::usage::sample;
use usagedeck_core::view::ProviderKind;
use usagedeck_core::default_data_dir;

#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub id: u64,
    pub demo: bool,
    pub range: Range,
    pub hidden: Vec<ProviderKind>,
    /// The limit lines instead of the report.
    pub limits: bool,
}

impl Request {
    pub fn query(&self) -> ReportQuery {
        ReportQuery {
            range: self.range,
            hidden: self.hidden.clone(),
        }
    }
}

/// None: it could not be read.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Report(Option<Box<UsageReport>>),
    Limits(Option<Vec<LimitHistory>>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub request: Request,
    pub now_ms: i64,
    pub body: Body,
}

#[derive(Default)]
struct Queue {
    waiting: Option<Request>,
    running: bool,
    answers: Vec<Answer>,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    waiting: None,
    running: false,
    answers: Vec::new(),
});

fn queue() -> std::sync::MutexGuard<'static, Queue> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ask for `request`. `done` runs on the worker after every answer; pick them up with [`take`].
pub fn ask(request: Request, done: fn()) {
    {
        let mut q = queue();
        q.waiting = Some(request);
        if q.running {
            return;
        }
        q.running = true;
    }
    let spawned = std::thread::Builder::new()
        .name("usagedeck-usage-report".into())
        .spawn(move || work(done));
    if let Err(e) = spawned {
        log::warn!("usage page: could not start the worker: {e}");
        queue().running = false;
    }
}

fn work(done: fn()) {
    loop {
        let request = {
            let mut q = queue();
            match q.waiting.take() {
                Some(r) => r,
                None => {
                    q.running = false;
                    return;
                }
            }
        };
        // Caught, because a dead worker would leave the page on its last numbers for good.
        let answer = catch_unwind(AssertUnwindSafe(|| answer(&request, now_ms())))
            .unwrap_or_else(|_| {
                let body = if request.limits {
                    Body::Limits(None)
                } else {
                    Body::Report(None)
                };
                Answer {
                    request,
                    now_ms: now_ms(),
                    body,
                }
            });
        queue().answers.push(answer);
        done();
    }
}

/// The answers so far, oldest first.
pub fn take() -> Vec<Answer> {
    std::mem::take(&mut queue().answers)
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn answer(request: &Request, now_ms: i64) -> Answer {
    let body = match (request.limits, request.demo) {
        (true, true) => Body::Limits(Some(sample::limits(request.range, now_ms))),
        (true, false) => Body::Limits(read_limits(request.range, now_ms)),
        (false, true) => Body::Report(Some(Box::new(sample::report(&request.query(), now_ms)))),
        (false, false) => Body::Report(
            default_data_dir()
                .and_then(|dir| ledger::shared(&dir).report(&request.query(), now_ms))
                .map(Box::new),
        ),
    };
    Answer {
        request: request.clone(),
        now_ms,
        body,
    }
}

/// The recorded limits of every account over `range`, or None when they cannot be read.
fn read_limits(_range: Range, _now_ms: i64) -> Option<Vec<LimitHistory>> {
    // CONNECT: read the limit history here once `usage::limits` can load it.
    Some(Vec::new())
}

/// The page came into sight or went out of it.
pub fn set_watched(_on: bool) {
    // CONNECT: tell the ledger, so it reads the logs more often while someone looks:
    // `ledger::shared(&dir).set_watched(on)`.
}

/// The report as CSV; None when there is nothing to write.
pub fn csv(request: &Request, now_ms: i64) -> Option<String> {
    if request.demo {
        return Some(sample_csv(&sample::report(&request.query(), now_ms)));
    }
    ledger::csv(&ledger::shared(&default_data_dir()?), &request.query(), now_ms)
}

/// One row per column of the chart and tool, for demo mode.
fn sample_csv(report: &UsageReport) -> String {
    let mut out = String::from("sample data,tool,tokens,cost_usd\r\n");
    for slot in &report.slots {
        for (tool, sums) in &slot.providers {
            out.push_str(&format!(
                "{},{},{},{:.4}\r\n",
                slot.long_label.replace(',', ""),
                tool.display_name(),
                sums.total_tokens(),
                sums.usd
            ));
        }
    }
    out
}

/// Tiles for demo mode until `ledger::highlights` is there.
pub fn sample_tiles(report: &UsageReport, metric: Metric) -> Vec<Highlight> {
    let tile = |label: &str, value: String, note: String| Highlight {
        label: label.to_string(),
        value,
        note,
    };
    let write = |v: f64| match metric {
        Metric::Cost => money_short(v),
        Metric::Tokens => tokens(v as u64),
    };
    let used = report.slots.iter().filter(|s| s.total.replies > 0).count() as u64;
    let (one, slot, slots) = match report.range {
        Range::Day => ("Hourly", "hour", "hours"),
        Range::Year => ("Weekly", "week", "weeks"),
        _ => ("Daily", "day", "days"),
    };
    let mut out = vec![tile(
        &format!("{one} average"),
        write(report.total.value(metric) / report.slots.len().max(1) as f64),
        format!(
            "{} with usage",
            counted(used, slot, slots)
        ),
    )];
    let busiest = report
        .slots
        .iter()
        .max_by(|a, b| a.total.value(metric).total_cmp(&b.total.value(metric)));
    if let Some(top) = busiest {
        out.push(tile(
            &format!("Busiest {slot}"),
            write(top.total.value(metric)),
            top.long_label.clone(),
        ));
    }
    let activity = &report.activity;
    out.push(tile(
        "Streak",
        counted(u64::from(activity.streak), "day", "days"),
        format!("longest {}", counted(u64::from(activity.longest_streak), "day", "days")),
    ));
    out.push(match metric {
        Metric::Cost => tile(
            "Saved by cache",
            money_short(report.total.cache_saved_usd),
            "against full input price".to_string(),
        ),
        Metric::Tokens => tile(
            "Per reply",
            tokens(report.total.total_tokens() / report.total.replies.max(1)),
            format!("over {} replies", count(report.total.replies)),
        ),
    });
    out
}
