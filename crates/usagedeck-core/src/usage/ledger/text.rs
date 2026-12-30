//! The parts of a report that are words: the tiles above the details, and the CSV export.

use super::query::{self, long_date, ExportKey, LocalZone, Zone};
use super::Ledger;
use crate::usage::report::{
    DayCell, Highlight, Metric, ProjectSums, Range, ReportQuery, Sums, UsageReport,
};
use crate::usage::STACK_ORDER;

const MAX_HIGHLIGHTS: usize = 4;

// ---- numbers -----------------------------------------------------------------------------------

/// "$38.10", "$1,204", "<$0.01".
pub fn usd_text(usd: f64) -> String {
    if usd > 0.0 && usd < 0.005 {
        "<$0.01".into()
    } else if usd < 999.995 {
        format!("${usd:.2}")
    } else {
        format!("${}", with_commas(usd.round() as u64))
    }
}

/// "950", "12.3K", "4.5M", "1.2B".
pub fn tokens_text(tokens: u64) -> String {
    let n = tokens as f64;
    let in_units = |size: f64| (n / size * 10.0).round() / 10.0;
    if tokens < 1_000 {
        tokens.to_string()
    } else if in_units(1e3) < 1_000.0 {
        format!("{:.1}K", in_units(1e3))
    } else if in_units(1e6) < 1_000.0 {
        format!("{:.1}M", in_units(1e6))
    } else {
        format!("{:.1}B", in_units(1e9))
    }
}

/// "1,234,567"
pub fn with_commas(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn value_text(value: f64, metric: Metric) -> String {
    match metric {
        Metric::Cost => usd_text(value),
        Metric::Tokens => tokens_text(value as u64),
    }
}

fn percent_text(part: f64) -> String {
    match part * 100.0 {
        p if p < 1.0 => "<1%".into(),
        p => format!("{p:.0}%"),
    }
}

fn days_text(days: u32) -> String {
    match days {
        1 => "1 day".into(),
        n => format!("{n} days"),
    }
}

// ---- highlights --------------------------------------------------------------------------------

/// Up to four figures worth a tile, most interesting first. Only ones that say something: a single
/// day has no busiest day, and one day in a row is no streak.
pub fn highlights(report: &UsageReport, metric: Metric) -> Vec<Highlight> {
    [
        daily_average(report, metric),
        busiest(report, metric),
        streak(report),
        cache(report, metric),
        top_project(report, metric),
    ]
    .into_iter()
    .flatten()
    .take(MAX_HIGHLIGHTS)
    .collect()
}

fn tile(label: &str, value: String, note: String) -> Option<Highlight> {
    Some(Highlight {
        label: label.to_string(),
        value,
        note,
    })
}

/// The days of the range with usage. Empty for the last 24 hours.
fn active_days(report: &UsageReport) -> Vec<&DayCell> {
    let days = &report.activity.days;
    let in_range = match report.range {
        Range::Day => 0,
        Range::Week => 7,
        Range::Month => 30,
        Range::Quarter => 90,
        // The calendar has one week more.
        Range::Year => days.len().saturating_sub(7),
    };
    let before = days.len().saturating_sub(in_range);
    days[before..].iter().filter(|d| d.replies > 0).collect()
}

fn day_value(day: &DayCell, metric: Metric) -> f64 {
    match metric {
        Metric::Cost => day.usd,
        Metric::Tokens => day.tokens as f64,
    }
}

fn daily_average(report: &UsageReport, metric: Metric) -> Option<Highlight> {
    let days = active_days(report);
    let total: f64 = days.iter().map(|d| day_value(d, metric)).sum();
    if days.len() < 2 || total <= 0.0 {
        return None;
    }
    tile(
        "Daily average",
        value_text(total / days.len() as f64, metric),
        format!("Over {} active days", days.len()),
    )
}

fn busiest(report: &UsageReport, metric: Metric) -> Option<Highlight> {
    let (label, all): (_, Vec<(f64, String)>) = if report.range == Range::Day {
        let used = report.slots.iter().filter(|s| s.total.replies > 0);
        (
            "Busiest hour",
            used.map(|s| (s.total.value(metric), s.long_label.clone()))
                .collect(),
        )
    } else {
        let days = active_days(report).into_iter();
        (
            "Busiest day",
            days.map(|d| (day_value(d, metric), long_date(d.date)))
                .collect(),
        )
    };
    if all.len() < 2 {
        return None;
    }
    let (value, when) = all.into_iter().max_by(|a, b| a.0.total_cmp(&b.0))?;
    if value <= 0.0 {
        return None;
    }
    tile(label, value_text(value, metric), when)
}

fn streak(report: &UsageReport) -> Option<Highlight> {
    let (streak, longest) = (report.activity.streak, report.activity.longest_streak);
    if streak < 2 {
        return None;
    }
    let note = if longest > streak {
        format!("Longest: {}", days_text(longest))
    } else {
        "Your longest so far".into()
    };
    tile("Days in a row", days_text(streak), note)
}

fn cache(report: &UsageReport, metric: Metric) -> Option<Highlight> {
    let total = &report.total;
    match metric {
        Metric::Cost if total.cache_saved_usd >= 0.01 => tile(
            "Saved by the cache",
            usd_text(total.cache_saved_usd),
            "Against sending the same input again".into(),
        ),
        Metric::Tokens if total.tokens.cache_read > 0 => tile(
            "Read from the cache",
            percent_text(total.tokens.cache_read as f64 / total.tokens.prompt() as f64),
            "Of all input tokens".into(),
        ),
        _ => None,
    }
}

fn top_project(report: &UsageReport, metric: Metric) -> Option<Highlight> {
    let named = |p: &&ProjectSums| p.key.is_some();
    let value = |p: &ProjectSums| p.sums.value(metric);
    if report.projects.iter().filter(named).count() < 2 {
        return None;
    }
    let top = report
        .projects
        .iter()
        .filter(named)
        .max_by(|a, b| value(a).total_cmp(&value(b)))?;
    let total = report.total.value(metric);
    if value(top) <= 0.0 || total <= 0.0 {
        return None;
    }
    let of = match metric {
        Metric::Cost => "of the cost",
        Metric::Tokens => "of the tokens",
    };
    tile(
        "Top project",
        top.name.clone(),
        format!("{} {of}", percent_text(value(top) / total)),
    )
}

// ---- CSV ---------------------------------------------------------------------------------------

const CSV_HEADER: &str = "Date,Tool,Model,Project,Input tokens,Output tokens,\
     Thinking tokens (part of output),Cache read tokens,Cache write tokens (5 min),\
     Cache write tokens (1 hour),Replies,Estimated USD,Price known";

/// The report as CSV: one row per local day, tool, model and project. Starts with a byte order
/// mark, without which Excel garbles names that are not plain English letters.
pub fn csv(ledger: &Ledger, query: &ReportQuery, now_ms: i64) -> Option<String> {
    csv_in(ledger, &LocalZone, query, now_ms)
}

pub(super) fn csv_in(
    ledger: &Ledger,
    zone: &impl Zone,
    query: &ReportQuery,
    now_ms: i64,
) -> Option<String> {
    let rows = ledger.read(|| query::export(ledger, zone, query, now_ms))?;
    let mut out = format!("\u{feff}{CSV_HEADER}\r\n");
    for (key, sums) in &rows {
        out.push_str(&csv_row(key, sums));
        out.push_str("\r\n");
    }
    Some(out)
}

fn csv_row(key: &ExportKey, sums: &Sums) -> String {
    let t = &sums.tokens;
    let (usd, priced) = match (sums.unpriced_tokens, sums.usd) {
        (0, usd) => (format!("{usd:.6}"), "yes"),
        // Never $0 for what has no price yet.
        (_, 0.0) => (String::new(), "no"),
        (_, usd) => (format!("{usd:.6}"), "partly"),
    };
    let numbers = [
        t.input,
        t.output,
        sums.reasoning,
        t.cache_read,
        t.cache_write_5m,
        t.cache_write_1h,
        sums.replies,
    ]
    .map(|n| n.to_string());
    let mut cells = vec![
        key.date.to_string(),
        text_cell(STACK_ORDER[key.provider].display_name()),
        text_cell(&key.model),
        text_cell(&key.project),
    ];
    cells.extend(numbers);
    cells.extend([usd, priced.to_string()]);
    cells.join(",")
}

/// A cell of free text. A spreadsheet runs one that starts like a formula, and these names come
/// from folders and logs: a leading apostrophe makes it plain text.
fn text_cell(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let formula = clean
        .trim_start()
        .starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠']);
    let safe = if formula { format!("'{clean}") } else { clean };
    if safe.contains([',', '"', ';']) || safe != safe.trim() {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}
