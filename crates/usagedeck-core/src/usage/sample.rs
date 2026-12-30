//! Made-up usage for demo mode and for tests of the page. Never mixed with real numbers.
//!
//! Everything follows from one list of made-up replies, so every sum on the page adds up, and the
//! list depends on the calendar only: the same moment always gives the same numbers.

use super::limits::LimitHistory;
use super::report::{
    Activity, CostParts, DayCell, DayPart, ModelSums, ProjectSums, ProviderSums, Range,
    ReportQuery, Slot, SourceState, SourceStatus, Sums, UsageReport,
};
use super::STACK_ORDER;
use crate::pricing::Tokens;
use crate::view::ProviderKind;
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Timelike};
use std::collections::{BTreeMap, HashSet};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// How far the made-up record goes back: long enough to compare 90 days with the 90 before, too
/// short to compare a year.
const RECORD_DAYS: i64 = 300;
const CALENDAR_WEEKS: i64 = 53;

struct Model {
    provider: ProviderKind,
    id: &'static str,
    name: &'static str,
    /// Dollars on a full working day. For a model without a price: million tokens.
    per_day: f64,
    /// Dollars per million tokens: input, cache read, cache write, output. None: no known price.
    price: Option<[f64; 4]>,
}

const fn model(
    provider: ProviderKind,
    id: &'static str,
    name: &'static str,
    per_day: f64,
    price: Option<[f64; 4]>,
) -> Model {
    Model {
        provider,
        id,
        name,
        per_day,
        price,
    }
}

const MODELS: [Model; 12] = [
    model(
        ProviderKind::Claude,
        "claude-opus-5-6",
        "Opus 5.6",
        5.9,
        Some([4.0, 0.2, 5.0, 20.0]),
    ),
    model(
        ProviderKind::Claude,
        "claude-sonnet-5-6",
        "Sonnet 5.6",
        1.5,
        Some([2.0, 0.1, 2.5, 10.0]),
    ),
    model(
        ProviderKind::Claude,
        "claude-fable-5-2",
        "Fable 5.2",
        0.5,
        Some([8.0, 0.2, 10.0, 40.0]),
    ),
    model(
        ProviderKind::Claude,
        "claude-haiku-5-5",
        "Haiku 5.5",
        0.05,
        Some([0.1, 0.01, 0.125, 0.5]),
    ),
    model(
        ProviderKind::Codex,
        "gpt-5.6-sol",
        "GPT-5.6 Sol",
        2.6,
        Some([3.0, 0.3, 3.0, 15.0]),
    ),
    model(
        ProviderKind::Codex,
        "gpt-5.3-codex",
        "GPT-5.3 Codex",
        0.7,
        Some([1.5, 0.15, 1.5, 10.0]),
    ),
    model(
        ProviderKind::Cursor,
        "composer-3",
        "Composer 3",
        1.4,
        Some([2.0, 0.4, 2.0, 8.0]),
    ),
    model(
        ProviderKind::Cursor,
        "auto",
        "Auto",
        0.15,
        Some([1.25, 0.25, 1.25, 6.0]),
    ),
    model(
        ProviderKind::OpenCode,
        "kimi-k3",
        "Kimi K3",
        0.5,
        Some([0.6, 0.15, 0.6, 2.5]),
    ),
    model(
        ProviderKind::OpenCode,
        "glm-5",
        "GLM-5",
        0.12,
        Some([0.6, 0.11, 0.6, 2.2]),
    ),
    model(
        ProviderKind::OpenCode,
        "deepseek-v4",
        "DeepSeek V4",
        0.05,
        Some([0.28, 0.03, 0.28, 0.42]),
    ),
    model(
        ProviderKind::Copilot,
        "raptor-mini",
        "raptor-mini",
        0.04,
        None,
    ),
];

const PROJECTS: [&str; 7] = [
    "usage-api",
    "web-shop",
    "mobile-app",
    "docs-site",
    "infra",
    "price-import",
    "playground",
];

/// A number in 0..1 that depends on `seed` only.
fn roll(seed: &[i64]) -> f64 {
    let mut h: u64 = 0x9e37_79b9_7f4a_7c15;
    for s in seed {
        h ^= *s as u64;
        h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^= h >> 31;
    }
    (h >> 11) as f64 / (1u64 << 53) as f64
}

/// The replies of one hour with one model.
struct Entry {
    t: i64,
    date: NaiveDate,
    hour: usize,
    model: usize,
    /// Index into [`PROJECTS`]; None where the tool does not say.
    project: Option<usize>,
    session: i64,
    sums: Sums,
}

fn local(ms: i64) -> DateTime<Local> {
    Local
        .timestamp_millis_opt(ms)
        .earliest()
        .unwrap_or_else(Local::now)
}

/// Local midnight plus `hour`, an hour later where the clock skips it.
fn local_ms(date: NaiveDate, hour: u32) -> i64 {
    let at = |h: u32| {
        date.and_hms_opt(h.min(23), 0, 0)
            .and_then(|t| Local.from_local_datetime(&t).earliest())
    };
    at(hour)
        .or_else(|| at(hour + 1))
        .map_or(0, |d| d.timestamp_millis())
}

/// An hour of the day, mostly in the afternoon and sometimes late in the evening.
fn work_hour(at: f64) -> u32 {
    let weight = |h: u32| {
        let h = f64::from(h);
        (-(h - 15.0).powi(2) / 28.0).exp() + 0.4 * (-(h - 22.0).powi(2) / 5.0).exp()
    };
    let all: f64 = (8..24).map(weight).sum();
    let mut left = at * all;
    for h in 8..24 {
        left -= weight(h);
        if left <= 0.0 {
            return h;
        }
    }
    23
}

fn add(into: &mut Sums, s: &Sums) {
    into.usd += s.usd;
    into.parts.input += s.parts.input;
    into.parts.cache_read += s.parts.cache_read;
    into.parts.cache_write += s.parts.cache_write;
    into.parts.output += s.parts.output;
    into.parts.unsplit += s.parts.unsplit;
    into.cache_saved_usd += s.cache_saved_usd;
    into.tokens.add(&s.tokens);
    into.reasoning += s.reasoning;
    into.replies += s.replies;
    into.unpriced_tokens += s.unpriced_tokens;
}

fn sums_for(m: &Model, amount: f64, seed: &[i64]) -> Sums {
    let mix = roll(seed);
    let share = [
        0.08 + 0.06 * mix,
        0.38 - 0.08 * mix,
        0.18 + 0.06 * mix,
        0.36 - 0.04 * mix,
    ];
    // Without a price the amount is in million tokens, nearly all of it read from the cache.
    let price = m.price.unwrap_or([2.0, 0.42, 4.0, 40.0]);
    let count = |i: usize| (amount * share[i] / price[i] * 1e6).round() as u64;
    let write = count(2);
    let tokens = Tokens {
        input: count(0),
        cache_read: count(1),
        cache_write_5m: write - write / 4,
        cache_write_1h: write / 4,
        output: count(3),
    };
    let mut out = Sums {
        tokens,
        reasoning: tokens.output * 2 / 5,
        replies: 1 + (amount * 7.0) as u64,
        ..Sums::default()
    };
    if m.price.is_some() {
        let usd = |n: u64, i: usize| n as f64 * price[i] / 1e6;
        out.parts = CostParts {
            input: usd(tokens.input, 0),
            cache_read: usd(tokens.cache_read, 1),
            cache_write: usd(write, 2),
            output: usd(tokens.output, 3),
            unsplit: 0.0,
        };
        let p = out.parts;
        out.usd = p.input + p.cache_read + p.cache_write + p.output;
        out.cache_saved_usd = usd(tokens.cache_read, 0) - p.cache_read;
    } else {
        out.unpriced_tokens = out.total_tokens();
    }
    out
}

/// Every made-up reply up to `now`, oldest first by day.
fn entries(now_ms: i64) -> Vec<Entry> {
    let today = local(now_ms).date_naive();
    let mut out = Vec::new();
    let mut midnight = local_ms(today - Duration::days(RECORD_DAYS - 1), 0);
    for back in (0..RECORD_DAYS).rev() {
        let date = today - Duration::days(back);
        // Windows is slow to convert times, so only ask about the hours of days that are not 24
        // hours long.
        let start = midnight;
        midnight = local_ms(date + Duration::days(1), 0);
        let usual_day = midnight - start == DAY_MS;
        let day = i64::from(date.num_days_from_ce());
        let weekend = date.weekday().num_days_from_monday() > 4;
        if roll(&[day, 1]) < if weekend { 0.5 } else { 0.06 } {
            continue;
        }
        let since_start = (RECORD_DAYS - back) as f64 / RECORD_DAYS as f64;
        let grown = 0.3 + 0.7 * (since_start * 1.4).min(1.0);
        let mut size = grown * if weekend { 0.3 } else { 1.0 };
        // Now and then a day with much more to do.
        if roll(&[day, 2]) > 0.94 {
            size *= 2.1;
        }
        for (i, m) in MODELS.iter().enumerate() {
            let id = i as i64;
            let tool = m.provider as i64;
            if roll(&[day, tool, 3]) < 0.07 || roll(&[day, id, 4]) < 0.12 {
                continue;
            }
            let amount = m.per_day * size * (0.45 + 1.25 * roll(&[day, id, 5]));
            let parts = 1 + (roll(&[day, id, 6]) * 5.0) as i64;
            for part in 0..parts {
                let hour = work_hour(roll(&[day, id, part, 7]));
                let t = if usual_day {
                    start + i64::from(hour) * HOUR_MS
                } else {
                    local_ms(date, hour)
                };
                if t > now_ms {
                    continue;
                }
                let project = (m.provider != ProviderKind::Cursor).then(|| {
                    // Squared, so the first projects get most of the work.
                    let at = roll(&[day / 3, id, part, 8]).powi(2);
                    (at * PROJECTS.len() as f64) as usize
                });
                out.push(Entry {
                    t,
                    date,
                    hour: hour as usize,
                    model: i,
                    project,
                    session: day * 1000 + tool * 10 + i64::from(hour) / 8,
                    sums: sums_for(m, amount / parts as f64, &[day, id, part, 9]),
                });
            }
        }
    }
    out
}

/// Sums with the distinct sessions counted.
fn total<'a>(entries: impl Iterator<Item = &'a Entry>) -> Sums {
    let mut sums = Sums::default();
    let mut sessions = HashSet::new();
    for e in entries {
        add(&mut sums, &e.sums);
        sessions.insert(e.session);
    }
    sums.sessions = sessions.len() as u64;
    sums
}

/// The columns of a range: start, end, short and long label.
fn columns(range: Range, now_ms: i64) -> Vec<(i64, i64, String, String)> {
    let now = local(now_ms);
    let today = now.date_naive();
    if range == Range::Day {
        let last = now_ms - i64::from(now.minute()) * MINUTE_MS;
        let last = last - last.rem_euclid(MINUTE_MS);
        return (0..24)
            .map(|i| {
                let start = last - (23 - i) * HOUR_MS;
                let at = local(start);
                (
                    start,
                    start + HOUR_MS,
                    at.format("%H:%M").to_string(),
                    at.format("%a %-d %b, %H:%M").to_string(),
                )
            })
            .collect();
    }
    let (first, step, count) = match range {
        Range::Year => {
            let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
            (monday - Duration::weeks(51), 7, 52)
        }
        _ => {
            let days = match range {
                Range::Week => 7,
                Range::Month => 30,
                _ => 90,
            };
            (today - Duration::days(days - 1), 1, days)
        }
    };
    (0..count)
        .map(|i| {
            let day = first + Duration::days(i * step);
            let long = if step == 7 {
                "Week of %-d %b"
            } else {
                "%a %-d %b"
            };
            (
                local_ms(day, 0),
                local_ms(day + Duration::days(step), 0),
                day.format("%-d %b").to_string(),
                day.format(long).to_string(),
            )
        })
        .collect()
}

fn activity(shown: &[&Entry], span: (i64, i64), now_ms: i64) -> Activity {
    let today = local(now_ms).date_naive();
    let this_monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
    let first = this_monday - Duration::weeks(CALENDAR_WEEKS - 1);
    let mut days: Vec<DayCell> = first
        .iter_days()
        .take_while(|d| *d <= today)
        .map(|date| DayCell {
            date,
            usd: 0.0,
            tokens: 0,
            replies: 0,
        })
        .collect();
    let mut hours = vec![[DayPart::default(); 24]; 7];
    for e in shown {
        let at = (e.date - first).num_days();
        if let Some(cell) = usize::try_from(at).ok().and_then(|i| days.get_mut(i)) {
            cell.usd += e.sums.usd;
            cell.tokens += e.sums.total_tokens();
            cell.replies += e.sums.replies;
        }
        if e.t >= span.0 && e.t < span.1 {
            let weekday = e.date.weekday().num_days_from_monday() as usize;
            let part = &mut hours[weekday][e.hour];
            part.usd += e.sums.usd;
            part.tokens += e.sums.total_tokens();
        }
    }
    let (mut run, mut longest) = (0, 0);
    for d in &days {
        run = if d.replies > 0 { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let idle_today = usize::from(days.last().is_some_and(|d| d.replies == 0));
    let streak = days
        .iter()
        .rev()
        .skip(idle_today)
        .take_while(|d| d.replies > 0)
        .count();
    Activity {
        since: shown.first().map(|e| e.date),
        active_days: days.iter().filter(|d| d.replies > 0).count() as u32,
        streak: streak as u32,
        longest_streak: longest,
        days,
        hours,
    }
}

fn by_cost(a: &Sums, b: &Sums) -> std::cmp::Ordering {
    b.usd
        .total_cmp(&a.usd)
        .then(b.total_tokens().cmp(&a.total_tokens()))
}

/// The same span just before, or None when the record starts later than that.
fn previous(shown: &[&Entry], span: (i64, i64), now_ms: i64) -> Option<Sums> {
    let before = span.0 - (span.1 - span.0);
    let recorded_since = local(now_ms).date_naive() - Duration::days(RECORD_DAYS - 1);
    (before >= local_ms(recorded_since, 0)).then(|| {
        total(
            shown
                .iter()
                .copied()
                .filter(|e| e.t >= before && e.t < span.0),
        )
    })
}

/// A made-up report for any range, as the ledger would give it.
pub fn report(query: &ReportQuery, now_ms: i64) -> UsageReport {
    let all = entries(now_ms);
    let columns = columns(query.range, now_ms);
    let span = (columns[0].0, columns[columns.len() - 1].1);
    let in_span = |e: &&Entry| e.t >= span.0 && e.t < span.1;
    let tool = |e: &Entry| MODELS[e.model].provider;
    let shown: Vec<&Entry> = all
        .iter()
        .filter(|e| !query.hidden.contains(&tool(e)))
        .collect();
    let now: Vec<&Entry> = shown.iter().copied().filter(in_span).collect();

    let mut per_slot: Vec<Vec<&Entry>> = columns.iter().map(|_| Vec::new()).collect();
    for e in &now {
        let i = columns.partition_point(|c| c.0 <= e.t);
        per_slot[i.saturating_sub(1)].push(e);
    }
    let slots = columns
        .iter()
        .zip(&per_slot)
        .map(|(c, inside)| Slot {
            start: c.0,
            label: c.2.clone(),
            long_label: c.3.clone(),
            total: total(inside.iter().copied()),
            providers: STACK_ORDER
                .iter()
                .map(|p| (*p, total(inside.iter().copied().filter(|e| tool(e) == *p))))
                .filter(|(_, sums)| sums.replies > 0)
                .collect(),
        })
        .collect();

    let mut models: BTreeMap<usize, Vec<&Entry>> = BTreeMap::new();
    let mut projects: BTreeMap<Option<usize>, Vec<&Entry>> = BTreeMap::new();
    for e in &now {
        models.entry(e.model).or_default().push(e);
        projects.entry(e.project).or_default().push(e);
    }
    let mut models: Vec<ModelSums> = models
        .into_iter()
        .map(|(i, inside)| ModelSums {
            provider: MODELS[i].provider,
            model: MODELS[i].id.to_string(),
            name: MODELS[i].name.to_string(),
            sums: total(inside.into_iter()),
            unpriced: MODELS[i].price.is_none(),
        })
        .collect();
    models.sort_by(|a, b| by_cost(&a.sums, &b.sums));
    let mut projects: Vec<ProjectSums> = projects
        .into_iter()
        .map(|(i, inside)| {
            let mut providers: Vec<(ProviderKind, Sums)> = STACK_ORDER
                .iter()
                .map(|p| (*p, total(inside.iter().copied().filter(|e| tool(e) == *p))))
                .filter(|(_, sums)| sums.replies > 0)
                .collect();
            providers.sort_by(|a, b| by_cost(&a.1, &b.1));
            ProjectSums {
                key: i.map(|i| i as u64 + 1),
                name: i.map_or("No folder", |i| PROJECTS[i]).to_string(),
                sums: total(inside.into_iter()),
                providers: providers.into_iter().map(|(p, _)| p).collect(),
            }
        })
        .collect();
    projects.sort_by(|a, b| by_cost(&a.sums, &b.sums));

    UsageReport {
        range: query.range,
        now_ms,
        total: total(now.iter().copied()),
        previous: previous(&shown, span, now_ms),
        slots,
        providers: STACK_ORDER
            .iter()
            .map(|p| ProviderSums {
                provider: *p,
                sums: total(all.iter().filter(in_span).filter(|e| tool(e) == *p)),
                hidden: query.hidden.contains(p),
            })
            .filter(|p| p.sums.replies > 0)
            .collect(),
        models,
        projects,
        activity: activity(&shown, span, now_ms),
        sources: sources(now_ms),
        first_read: false,
    }
}

fn sources(now_ms: i64) -> Vec<SourceStatus> {
    let read = SourceState::Read(now_ms - 40_000);
    [
        (
            ProviderKind::Claude,
            "Claude Code",
            Some(read.clone()),
            1_204,
        ),
        (ProviderKind::Codex, "Codex", Some(read.clone()), 388),
        (ProviderKind::OpenCode, "OpenCode", Some(read.clone()), 1),
        (ProviderKind::Copilot, "Copilot", Some(read.clone()), 12),
        (ProviderKind::Cursor, "Cursor", Some(read), 0),
        (ProviderKind::Grok, "Grok", None, 0),
        (ProviderKind::Antigravity, "Antigravity", None, 0),
    ]
    .into_iter()
    .map(|(provider, label, state, files)| SourceStatus {
        provider,
        label,
        state: state.unwrap_or(SourceState::NotFound),
        files,
    })
    .collect()
}

// ---- limits -----------------------------------------------------------------------------------

struct Limit {
    provider: ProviderKind,
    account_label: &'static str,
    window: &'static str,
    window_label: &'static str,
    period_ms: i64,
    /// Any moment it started over.
    anchor_ms: i64,
    /// Percent used at the end of a usual and of a busy window.
    tops: (f64, f64),
}

const LIMITS: [Limit; 5] = [
    Limit {
        provider: ProviderKind::Claude,
        account_label: "Work",
        window: "weekly",
        window_label: "Weekly",
        period_ms: 7 * DAY_MS,
        // Saturdays, 08:00 UTC.
        anchor_ms: 2 * DAY_MS + 8 * HOUR_MS,
        tops: (38.0, 118.0),
    },
    Limit {
        provider: ProviderKind::Codex,
        account_label: "",
        window: "weekly",
        window_label: "Weekly",
        period_ms: 7 * DAY_MS,
        anchor_ms: 5 * DAY_MS + 13 * HOUR_MS + 20 * MINUTE_MS,
        tops: (18.0, 64.0),
    },
    Limit {
        provider: ProviderKind::Cursor,
        account_label: "",
        window: "monthly",
        window_label: "Monthly",
        period_ms: 30 * DAY_MS,
        anchor_ms: 11 * DAY_MS + 7 * HOUR_MS,
        tops: (40.0, 90.0),
    },
    Limit {
        provider: ProviderKind::Claude,
        account_label: "Work",
        window: "fiveHour",
        window_label: "5-hour",
        period_ms: 5 * HOUR_MS,
        anchor_ms: 0,
        tops: (5.0, 110.0),
    },
    Limit {
        provider: ProviderKind::Codex,
        account_label: "",
        window: "fiveHour",
        window_label: "5-hour",
        period_ms: 5 * HOUR_MS,
        anchor_ms: 2 * HOUR_MS,
        tops: (2.0, 70.0),
    },
];

impl Limit {
    fn window_at(&self, t: i64) -> i64 {
        (t - self.anchor_ms).div_euclid(self.period_ms)
    }

    fn start_of(&self, window: i64) -> i64 {
        self.anchor_ms + window * self.period_ms
    }

    /// Percent used at `t`: it climbs in uneven steps and never falls before the reset.
    fn percent(&self, id: i64, t: i64) -> f64 {
        const STEPS: i64 = 26;
        let window = self.window_at(t);
        let step = |i: i64| {
            let r = roll(&[id, window, i, 20]);
            if r < 0.3 {
                0.0
            } else {
                r
            }
        };
        let all: f64 = (0..STEPS).map(step).sum::<f64>().max(0.1);
        let at = (t - self.start_of(window)) as f64 / self.period_ms as f64 * STEPS as f64;
        let whole = at.floor() as i64;
        let done: f64 = (0..whole).map(step).sum::<f64>() + step(whole) * at.fract();
        let (usual, busy) = self.tops;
        let top = usual + (busy - usual) * roll(&[id, window, 21]);
        (done / all * top).clamp(0.0, 100.0)
    }
}

/// How long a range is, as the limit lines draw it.
fn span_ms(range: Range) -> i64 {
    match range {
        Range::Day => DAY_MS,
        Range::Week => 7 * DAY_MS,
        Range::Month => 30 * DAY_MS,
        Range::Quarter => 90 * DAY_MS,
        Range::Year => 364 * DAY_MS,
    }
}

/// Made-up limit histories over `range`, for the same tools as [`report`].
pub fn limits(range: Range, now_ms: i64) -> Vec<LimitHistory> {
    let from = (now_ms - span_ms(range)).max(now_ms - RECORD_DAYS * DAY_MS);
    let step = ((now_ms - from) / 500).max(10 * MINUTE_MS);
    LIMITS
        .iter()
        .enumerate()
        .map(|(id, limit)| {
            let id = id as i64;
            let mut points: Vec<(i64, f64)> = (0..)
                .map(|i| from + i * step)
                .take_while(|t| *t < now_ms)
                .map(|t| (t, limit.percent(id, t)))
                .collect();
            let now_pct = limit.percent(id, now_ms);
            points.push((now_ms, now_pct));
            let current = limit.window_at(now_ms);
            let windows = limit.window_at(from) + 1..=current;
            let passed = (now_ms - limit.start_of(current)) as f64 / limit.period_ms as f64;
            LimitHistory {
                provider: limit.provider,
                account: format!("sample-{}", limit.provider.key_prefix()),
                account_label: limit.account_label.to_string(),
                window: limit.window.to_string(),
                window_label: limit.window_label.to_string(),
                times_full: windows
                    .clone()
                    .map(|w| limit.start_of(w).min(now_ms + 1) - 1)
                    .chain([now_ms])
                    .filter(|t| limit.percent(id, *t) >= 100.0)
                    .count() as u32,
                resets: windows.map(|w| limit.start_of(w)).collect(),
                points,
                now_pct: Some(now_pct),
                resets_at_ms: Some(limit.start_of(current + 1)),
                projected_pct: (passed > 0.1 && now_pct > 0.0).then(|| now_pct / passed),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wed 16 Dec 2026, 17:40 local time.
    fn now() -> i64 {
        let day = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        local_ms(day, 17) + 40 * MINUTE_MS
    }

    fn query(range: Range, hidden: &[ProviderKind]) -> ReportQuery {
        ReportQuery {
            range,
            hidden: hidden.to_vec(),
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-6 * a.abs().max(1.0)
    }

    fn assert_same(what: &str, total: &Sums, parts: &[&Sums]) {
        let usd: f64 = parts.iter().map(|s| s.usd).sum();
        assert!(close(total.usd, usd), "{what}: {} and {usd}", total.usd);
        let tokens: u64 = parts.iter().map(|s| s.total_tokens()).sum();
        assert_eq!(total.total_tokens(), tokens, "{what}");
        let replies: u64 = parts.iter().map(|s| s.replies).sum();
        assert_eq!(total.replies, replies, "{what}");
        let unpriced: u64 = parts.iter().map(|s| s.unpriced_tokens).sum();
        assert_eq!(total.unpriced_tokens, unpriced, "{what}");
    }

    #[test]
    fn every_breakdown_adds_up_to_the_total() {
        for range in Range::ALL {
            for hidden in [&[][..], &[ProviderKind::Claude, ProviderKind::Copilot]] {
                let r = report(&query(range, hidden), now());
                let t = &r.total;
                assert!(t.usd > 0.0 && t.sessions > 0, "{range:?}");
                assert_same(
                    "slots",
                    t,
                    &r.slots.iter().map(|s| &s.total).collect::<Vec<_>>(),
                );
                for slot in &r.slots {
                    let parts: Vec<&Sums> = slot.providers.iter().map(|p| &p.1).collect();
                    assert_same(&slot.long_label, &slot.total, &parts);
                }
                let shown: Vec<&Sums> = r
                    .providers
                    .iter()
                    .filter(|p| !p.hidden)
                    .map(|p| &p.sums)
                    .collect();
                assert_same("tools", t, &shown);
                assert_same(
                    "models",
                    t,
                    &r.models.iter().map(|m| &m.sums).collect::<Vec<_>>(),
                );
                assert_same(
                    "projects",
                    t,
                    &r.projects.iter().map(|p| &p.sums).collect::<Vec<_>>(),
                );
                let p = t.parts;
                assert!(close(
                    t.usd,
                    p.input + p.cache_read + p.cache_write + p.output + p.unsplit
                ));
                let hours: f64 = r.activity.hours.iter().flatten().map(|h| h.usd).sum();
                assert!(close(t.usd, hours), "{range:?}: {} and {hours}", t.usd);
                for p in &r.providers {
                    assert_eq!(p.hidden, hidden.contains(&p.provider));
                }
                assert!(r.models.iter().all(|m| !hidden.contains(&m.provider)));
            }
        }
    }

    #[test]
    fn ranges_have_the_columns_they_promise() {
        for (range, n) in [
            (Range::Day, 24),
            (Range::Week, 7),
            (Range::Month, 30),
            (Range::Quarter, 90),
            (Range::Year, 52),
        ] {
            let r = report(&query(range, &[]), now());
            assert_eq!(r.slots.len(), n);
            assert!(r.slots.windows(2).all(|p| p[0].start < p[1].start));
            assert!(r.slots.iter().all(|s| s.start <= now()));
            // The record is younger than two years, so a year has nothing to compare with.
            assert_eq!(r.previous.is_some(), range != Range::Year, "{range:?}");
        }
        let month = report(&query(Range::Month, &[]), now());
        assert_eq!(month.slots[29].label, "16 Dec");
        assert_eq!(month.slots[29].long_label, "Wed 16 Dec");
        let day = report(&query(Range::Day, &[]), now());
        assert_eq!(day.slots[23].label, "17:00");
        let year = report(&query(Range::Year, &[]), now());
        assert_eq!(year.slots[51].long_label, "Week of 14 Dec");
    }

    #[test]
    fn the_same_moment_gives_the_same_numbers() {
        let q = query(Range::Month, &[]);
        assert_eq!(report(&q, now()), report(&q, now()));
        assert_eq!(limits(Range::Week, now()), limits(Range::Week, now()));
    }

    #[test]
    fn the_calendar_has_no_gaps_and_matches_the_month() {
        let r = report(&query(Range::Month, &[]), now());
        let days = &r.activity.days;
        assert_eq!(days[0].date.weekday(), chrono::Weekday::Mon);
        assert!(days
            .windows(2)
            .all(|p| p[1].date - p[0].date == Duration::days(1)));
        assert_eq!(days.len(), 52 * 7 + 3);
        for (cell, slot) in days[days.len() - 30..].iter().zip(&r.slots) {
            assert!(close(cell.usd, slot.total.usd), "{}", slot.long_label);
        }
        assert!(r.activity.streak <= r.activity.longest_streak);
        assert!(r.activity.active_days > 100);
    }

    #[test]
    fn a_model_without_a_price_never_costs_zero_dollars_silently() {
        let r = report(&query(Range::Month, &[]), now());
        let raptor = r.models.iter().find(|m| m.unpriced).unwrap();
        assert_eq!(raptor.sums.usd, 0.0);
        assert_eq!(raptor.sums.unpriced_tokens, raptor.sums.total_tokens());
        assert_eq!(r.total.unpriced_tokens, raptor.sums.unpriced_tokens);
    }

    #[test]
    fn limits_climb_and_start_over_only_at_a_reset() {
        for range in Range::ALL {
            let all = limits(range, now());
            assert_eq!(all.len(), LIMITS.len());
            for l in all {
                assert!(l.points.iter().all(|p| (0.0..=100.0).contains(&p.1)));
                for p in l.points.windows(2) {
                    let reset = l.resets.iter().any(|r| *r > p[0].0 && *r <= p[1].0);
                    assert!(reset || p[1].1 >= p[0].1, "{} {}", l.window, p[0].0);
                }
                assert!(l.resets.iter().all(|r| *r <= now()));
                assert!(l.resets_at_ms.is_some_and(|t| t > now()));
                assert_eq!(l.now_pct, l.points.last().map(|p| p.1));
            }
        }
    }
}
