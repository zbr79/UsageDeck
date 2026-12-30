//! Usage readings over time (`usage-history.jsonl` in the app data folder) and the pace maths on
//! top of them: speed in %/h, even pace, and the projected time of hitting the limit.
//!
//! Every provider's live readings are recorded, from one place (`providers::CachedProvider`). A
//! reading holds the time, the provider, the hashed account id (`providers::log_id`, never an
//! email) and each window's percentage and reset time.
//!
//! Kept 90 days: every reading for 24 h, one per 5 min up to 14 days, one per hour after that. The
//! readings around a reset and the highest one before it always stay. A reading that repeats the
//! one before is not written each time (see [`append`]), so an idle account costs next to nothing.

use crate::store::write_file_atomic;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const HISTORY_FILE: &str = "usage-history.jsonl";

pub const MINUTE_MS: i64 = 60_000;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;
const KEEP_MS: i64 = 90 * DAY_MS;
const FULL_DETAIL_MS: i64 = DAY_MS;
const FINE_DETAIL_MS: i64 = 14 * DAY_MS;
const FINE_SLOT_MS: i64 = 5 * MINUTE_MS;
const COARSE_SLOT_MS: i64 = HOUR_MS;
/// How often an append also thins the file.
const COMPACT_EVERY_MS: i64 = HOUR_MS;
/// An unchanged reading is written again only after this long.
const REPEAT_MS: i64 = 15 * MINUTE_MS;
/// Claude's pace is measured over an even row of readings, so its normal one a minute all stay.
/// Only the extra readings of a faster refresh are held back.
const CLAUDE_REPEAT_MS: i64 = 55_000;
const CLAUDE: &str = "claude";
/// How far back the Claude pace and calibration look: this week, with room for the one before.
pub const PACE_SPAN_MS: i64 = 14 * DAY_MS;

pub const FIVE_HOUR: &str = "fiveHour";
pub const WEEKLY: &str = "weekly";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowReading {
    pub pct: f64,
    pub resets_at: Option<String>,
}

/// One line of `usage-history.jsonl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    /// ms epoch
    pub t: i64,
    /// provider id, e.g. "claude"
    pub p: String,
    /// hashed account id (`providers::log_id`)
    pub a: String,
    /// window name ("fiveHour", "weekly") -> reading
    pub w: BTreeMap<String, WindowReading>,
}

/// What this process last wrote to one file. The lock around it also serialises writers.
#[derive(Default)]
struct Writer {
    last_compact: Option<i64>,
    /// The newest line per provider and account.
    last: HashMap<(String, String), LastLine>,
}

struct LastLine {
    written: Reading,
    /// The newest reading that only repeated `written`, not in the file yet.
    held: Option<Reading>,
}

static WRITERS: Mutex<Option<HashMap<PathBuf, Writer>>> = Mutex::new(None);

/// Two readings that show the same: equal percentages and the same reset times. The reset time of
/// an unused window moves on with the clock, so it does not count at 0 %.
fn repeats(a: &Reading, b: &Reading) -> bool {
    a.w.len() == b.w.len()
        && a.w.iter().zip(&b.w).all(|((ka, wa), (kb, wb))| {
            ka == kb
                && wa.pct == wb.pct
                && (wa.pct == 0.0
                    || wa.resets_at == wb.resets_at
                    || same_reset(parse_ms(&wa.resets_at), parse_ms(&wb.resets_at)))
        })
}

/// Record one reading; once an hour also thin and prune the file.
///
/// A reading that repeats the last line is held back instead of written. It goes in just before the
/// next change, so the file shows how long the old value stood; while nothing changes, one line per
/// 15 minutes is written so a crash loses little.
pub fn append(file: &Path, reading: &Reading, now: i64) {
    let mut writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
    let writer = writers
        .get_or_insert_default()
        .entry(file.to_path_buf())
        .or_default();
    let key = (reading.p.clone(), reading.a.clone());
    let mut lines = String::new();
    if let Some(last) = writer.last.get_mut(&key) {
        if repeats(&last.written, reading) {
            let every = if reading.p == CLAUDE {
                CLAUDE_REPEAT_MS
            } else {
                REPEAT_MS
            };
            if (0..every).contains(&(reading.t - last.written.t)) {
                last.held = Some(reading.clone());
                return;
            }
        } else if let Some(held) = &last.held {
            push_line(&mut lines, held);
        }
    }
    push_line(&mut lines, reading);
    if let Err(e) = append_text(file, &lines) {
        log::warn!("usage history: append failed: {e}");
        return;
    }
    writer.last.insert(
        key,
        LastLine {
            written: reading.clone(),
            held: None,
        },
    );
    if writer
        .last_compact
        .is_none_or(|t| now - t >= COMPACT_EVERY_MS)
    {
        writer.last_compact = Some(now);
        compact(file, now);
    }
}

fn push_line(out: &mut String, reading: &Reading) {
    if let Ok(line) = serde_json::to_string(reading) {
        out.push_str(&line);
        out.push('\n');
    }
}

fn append_text(file: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?;
    f.write_all(text.as_bytes())
}

/// Rewrite the file thinned, when that drops enough lines to be worth a write. A file that cannot
/// be read now is left alone.
fn compact(file: &Path, now: i64) {
    let all = match read_file(file, |_| true) {
        Ok(all) => all,
        Err(e) => {
            log::warn!("usage history: not thinned, it cannot be read: {e}");
            return;
        }
    };
    let before = all.len();
    let kept = thin(all, now);
    if before - kept.len() < (before / 50).max(20) {
        return;
    }
    let mut out = String::new();
    for r in &kept {
        push_line(&mut out, r);
    }
    if let Err(e) = write_file_atomic(file, out.as_bytes()) {
        log::warn!("usage history: compaction failed: {e}");
    }
}

/// The readings of the lines `wanted` says yes to, oldest first. A damaged line is skipped.
fn read_file(file: &Path, wanted: impl Fn(&str) -> bool) -> std::io::Result<Vec<Reading>> {
    let bytes = std::fs::read(file)?;
    let mut out: Vec<Reading> = String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|l| wanted(l))
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    out.sort_by_key(|r| r.t);
    Ok(out)
}

/// Every parseable reading in the file, oldest first.
pub fn load_all(file: &Path) -> Vec<Reading> {
    read_file(file, |_| true).unwrap_or_default()
}

/// One provider's readings since `since` (ms epoch), oldest first. Lines of other providers are
/// skipped before they are parsed.
pub fn load_provider(file: &Path, provider: &str, since: i64) -> Vec<Reading> {
    let quoted = format!("\"{provider}\"");
    let mut out = read_file(file, |l| l.contains(&quoted)).unwrap_or_default();
    out.retain(|r| r.p == provider && r.t >= since);
    out
}

/// Whether two reset times (ms epoch) name the same window.
fn same_reset(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() <= SAME_RESET_MS,
        (None, None) => true,
        _ => false,
    }
}

/// Whether the limit started over between two readings of one window: its reset time passed and
/// another one took its place, or the percentage fell to half or less.
///
/// Stricter than [`current_segment`], which only has to be careful: a whole percentage that flickers
/// by one, a rolling window that lets old use go, and the moving reset time of an unused window are
/// no resets.
pub fn started_over(prev: &Point, next: &Point) -> bool {
    let ended = parse_ms(&prev.resets_at).is_some_and(|r| {
        r <= next.t + MINUTE_MS && !same_reset(Some(r), parse_ms(&next.resets_at))
    });
    (ended && prev.pct > 0.0) || (prev.pct - next.pct > 1.0 && next.pct <= prev.pct / 2.0)
}

/// Drop readings older than 90 days; older than 24 h keep the first reading per 5 minutes, older
/// than 14 days the first per hour, each per provider and account. The last reading before a reset,
/// the first after it and the highest before it are kept too. Older than 24 h, readings in the
/// middle of a stretch where nothing changed go: its two ends say the same.
pub fn thin(mut readings: Vec<Reading>, now: i64) -> Vec<Reading> {
    readings.retain(|r| r.t >= now - KEEP_MS);
    readings.sort_by_key(|r| r.t);
    let mut rows: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
    for (i, r) in readings.iter().enumerate() {
        rows.entry((&r.p, &r.a)).or_default().push(i);
    }
    let mut keep = vec![false; readings.len()];
    for ((provider, _), row) in &rows {
        for &i in &around_resets(&readings, row) {
            keep[i] = true;
        }
        let mut slots: HashSet<i64> = HashSet::new();
        for (n, &i) in row.iter().enumerate() {
            let r = &readings[i];
            let age = now - r.t;
            if age <= FULL_DETAIL_MS {
                keep[i] = true;
                continue;
            }
            // `other_account_spans` reads whose turn it was from Claude's repeats
            let flat = (*provider != CLAUDE || age > FINE_DETAIL_MS)
                && n > 0
                && row.get(n + 1).is_some_and(|&next| {
                    repeats(&readings[row[n - 1]], r) && repeats(r, &readings[next])
                });
            if flat {
                continue;
            }
            let (slot, width) = if age <= FINE_DETAIL_MS {
                (r.t.div_euclid(FINE_SLOT_MS), FINE_SLOT_MS)
            } else {
                (r.t.div_euclid(COARSE_SLOT_MS), COARSE_SLOT_MS)
            };
            keep[i] |= slots.insert(slot * width + i64::from(width == COARSE_SLOT_MS));
        }
    }
    let mut keep = keep.into_iter();
    readings.retain(|_| keep.next().unwrap_or(true));
    readings
}

/// The readings of one account (`row`: indexes, oldest first) that tell a reset: for every window
/// the last one before it, the first one after it, and the highest one before it.
fn around_resets(readings: &[Reading], row: &[usize]) -> Vec<usize> {
    struct Seen {
        last: (usize, Point),
        highest: (usize, f64),
    }
    let mut windows: HashMap<&str, Seen> = HashMap::new();
    let mut out = Vec::new();
    for &i in row {
        let r = &readings[i];
        for (name, w) in &r.w {
            let point = Point {
                t: r.t,
                pct: w.pct,
                resets_at: w.resets_at.clone(),
            };
            let Some(seen) = windows.get_mut(name.as_str()) else {
                windows.insert(
                    name,
                    Seen {
                        highest: (i, point.pct),
                        last: (i, point),
                    },
                );
                continue;
            };
            if started_over(&seen.last.1, &point) {
                out.extend([seen.last.0, seen.highest.0, i]);
                seen.highest = (i, point.pct);
            } else if point.pct > seen.highest.1 {
                seen.highest = (i, point.pct);
            }
            seen.last = (i, point);
        }
    }
    out
}

// ---- pace maths -------------------------------------------------------------------------------

/// One window's reading at one time.
#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub t: i64,
    pub pct: f64,
    pub resets_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPace {
    pub pct: f64,
    pub pct_per_hour: Option<f64>,
    pub even_pace_pct: Option<f64>,
    /// ms epoch
    pub eta_to_limit: Option<i64>,
    pub resets_at: Option<String>,
    /// "measuring" | "lasts" | "limit"
    pub state: &'static str,
}

fn parse_ms(iso: &Option<String>) -> Option<i64> {
    iso.as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp_millis())
}

/// Two reset times name the same window when within this of each other (the endpoint's reset
/// time can move by a few seconds between replies).
const SAME_RESET_MS: i64 = 5 * MINUTE_MS;
/// A drop of more than this between readings is a reset.
const DROP_PCT: f64 = 0.5;
const SLOPE_SPAN_MS: i64 = HOUR_MS;
const MIN_POINTS: usize = 3;
const MIN_SPAN_MS: i64 = 15 * MINUTE_MS;

/// The readings of the current window: the newest run of points with the same reset time and no
/// drop in percentage. `points` must be oldest first.
pub fn current_segment(points: &[Point]) -> &[Point] {
    let Some(last) = points.last() else {
        return points;
    };
    let reset = parse_ms(&last.resets_at);
    let mut start = points.len() - 1;
    while start > 0 {
        let prev = &points[start - 1];
        let next = &points[start];
        if !same_reset(parse_ms(&prev.resets_at), reset) || prev.pct > next.pct + DROP_PCT {
            break;
        }
        start -= 1;
    }
    &points[start..]
}

/// Least-squares slope of pct over time, in %/h.
fn slope_per_hour(points: &[Point]) -> f64 {
    let n = points.len() as f64;
    let t0 = points[0].t;
    let xs: Vec<f64> = points
        .iter()
        .map(|p| (p.t - t0) as f64 / HOUR_MS as f64)
        .collect();
    let mx = xs.iter().sum::<f64>() / n;
    let my = points.iter().map(|p| p.pct).sum::<f64>() / n;
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for (x, p) in xs.iter().zip(points) {
        sxy += (x - mx) * (p.pct - my);
        sxx += (x - mx) * (x - mx);
    }
    if sxx == 0.0 {
        0.0
    } else {
        sxy / sxx
    }
}

/// Pace of one window from its readings (oldest first) at `now`. None without readings, or when
/// the newest reading's reset time has already passed (its percentage no longer applies).
pub fn window_pace(points: &[Point], now: i64, window_ms: i64) -> Option<WindowPace> {
    let last = points.last()?;
    let reset = parse_ms(&last.resets_at);
    if reset.is_some_and(|r| r <= now) {
        return None;
    }
    let segment = current_segment(points);
    let recent: Vec<Point> = segment
        .iter()
        .filter(|p| p.t > now - SLOPE_SPAN_MS && p.t <= now)
        .cloned()
        .collect();
    let enough = recent.len() >= MIN_POINTS
        && recent.last().map_or(0, |p| p.t) - recent.first().map_or(0, |p| p.t) >= MIN_SPAN_MS;
    let pct_per_hour = enough.then(|| slope_per_hour(&recent));
    let even_pace_pct = reset.map(|r| {
        let elapsed = (now - (r - window_ms)) as f64 / window_ms as f64;
        elapsed.clamp(0.0, 1.0) * 100.0
    });
    let (state, eta_to_limit) = match pct_per_hour {
        None => ("measuring", None),
        Some(s) if s <= 0.0 => ("lasts", None),
        Some(s) => {
            let eta = now + (((100.0 - last.pct).max(0.0) / s) * HOUR_MS as f64) as i64;
            match reset {
                Some(r) if eta < r => ("limit", Some(eta)),
                _ => ("lasts", None),
            }
        }
    };
    Some(WindowPace {
        pct: last.pct,
        pct_per_hour,
        even_pace_pct,
        eta_to_limit,
        resets_at: last.resets_at.clone(),
        state,
    })
}

/// Percent used at the next reset when it goes on as lately; more than 100 means the limit is
/// reached before that. A 5-hour window uses the speed of the last hour ([`window_pace`]), a weekly
/// one the average of the last day and a longer one of the last week: over those, an hour says
/// nothing, and nights and pauses belong to it. None without enough readings or a direction.
pub fn projected_pct(points: &[Point], now: i64, window_ms: i64) -> Option<f64> {
    let last = points.last()?;
    let left = parse_ms(&last.resets_at)? - now;
    if left <= 0 {
        return None;
    }
    if last.pct >= 100.0 {
        return Some(last.pct);
    }
    let per_hour = if window_ms <= DAY_MS {
        window_pace(points, now, window_ms)?.pct_per_hour?
    } else {
        let look_back = if window_ms <= 7 * DAY_MS {
            DAY_MS
        } else {
            7 * DAY_MS
        };
        let start = points
            .windows(2)
            .rposition(|w| started_over(&w[0], &w[1]))
            .map_or(0, |i| i + 1);
        let current = &points[start..];
        let from = current
            .iter()
            .rfind(|p| p.t <= now - look_back)
            .or(current.first())?;
        // a quarter of the time it is measured over, else one busy hour stands for a whole week
        if now - from.t < look_back / 4 {
            return None;
        }
        (last.pct - from.pct) / ((now - from.t) as f64 / HOUR_MS as f64)
    };
    (per_hour >= 0.0).then(|| last.pct + per_hour * left as f64 / HOUR_MS as f64)
}

/// The points of one window from readings (one provider and account, oldest first).
pub fn points_of(readings: &[Reading], window: &str) -> Vec<Point> {
    readings
        .iter()
        .filter_map(|r| {
            r.w.get(window).map(|w| Point {
                t: r.t,
                pct: w.pct,
                resets_at: w.resets_at.clone(),
            })
        })
        .collect()
}

/// The spans when an account other than `account` was the signed-in one: from each of its
/// readings to the next reading of any account. `readings` are one provider's, oldest first.
pub fn other_account_spans(readings: &[Reading], account: &str) -> Vec<(i64, i64)> {
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for pair in readings.windows(2) {
        let (r, next) = (&pair[0], &pair[1]);
        if r.a == account {
            continue;
        }
        match spans.last_mut() {
            Some(last) if last.1 == r.t => last.1 = next.t,
            _ => spans.push((r.t, next.t)),
        }
    }
    spans
}

/// Dollars per weekly percentage point over the current weekly window: spend between the first
/// reading of this window and now, divided by the points gained since that reading. None below
/// 2 points gained. `spend_since(t)` gives the dollars spent from `t` to now.
pub fn usd_per_weekly_pct(
    weekly: &[Point],
    now: i64,
    spend_since: impl Fn(i64) -> f64,
) -> Option<f64> {
    let last = weekly.last()?;
    let reset = parse_ms(&last.resets_at)?;
    if reset <= now {
        return None;
    }
    let start = reset - 7 * DAY_MS;
    let segment = current_segment(weekly);
    let first = segment.iter().find(|p| p.t >= start)?;
    let gained = last.pct - first.pct;
    (gained >= 2.0).then(|| spend_since(first.t) / gained)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn iso(ms: i64) -> Option<String> {
        DateTime::from_timestamp_millis(ms).map(|d| d.to_rfc3339())
    }

    fn pt(mins_ago: i64, pct: f64, reset: i64) -> Point {
        Point {
            t: NOW - mins_ago * MINUTE_MS,
            pct,
            resets_at: iso(reset),
        }
    }

    fn reading(t: i64, a: &str) -> Reading {
        let mut w = BTreeMap::new();
        w.insert(
            FIVE_HOUR.to_string(),
            WindowReading {
                pct: 1.0,
                resets_at: None,
            },
        );
        Reading {
            t,
            p: "claude".into(),
            a: a.into(),
            w,
        }
    }

    /// A reading every 10 min over the last hour, climbing `per_hour` to `pct_now`.
    fn climb(pct_now: f64, per_hour: f64, reset: i64) -> Vec<Point> {
        (0..=6)
            .rev()
            .map(|i| pt(i * 10, pct_now - per_hour * i as f64 / 6.0, reset))
            .collect()
    }

    #[test]
    fn steady_climb_projects_the_limit_before_reset() {
        let reset = NOW + 4 * HOUR_MS;
        let w = window_pace(&climb(80.0, 10.0, reset), NOW, 5 * HOUR_MS).unwrap();
        assert!((w.pct_per_hour.unwrap() - 10.0).abs() < 1e-9);
        // 20 % left at 10 %/h = 2 h, before the reset in 4 h
        assert_eq!(
            (w.state, w.eta_to_limit),
            ("limit", Some(NOW + 2 * HOUR_MS))
        );
        // the 5 h window started 1 h ago: 20 % of it has passed
        assert!((w.even_pace_pct.unwrap() - 20.0).abs() < 1e-9);
        assert_eq!(w.pct, 80.0);
    }

    #[test]
    fn slow_climb_lasts_until_reset() {
        let reset = NOW + HOUR_MS;
        let w = window_pace(&climb(50.0, 10.0, reset), NOW, 5 * HOUR_MS).unwrap();
        assert_eq!((w.state, w.eta_to_limit), ("lasts", None));
    }

    #[test]
    fn flat_or_falling_speed_lasts() {
        let reset = NOW + 3 * HOUR_MS;
        let flat = window_pace(&climb(30.0, 0.0, reset), NOW, 5 * HOUR_MS).unwrap();
        assert_eq!(flat.pct_per_hour, Some(0.0));
        assert_eq!((flat.state, flat.eta_to_limit), ("lasts", None));
        // a small downward wobble (under the reset threshold) gives a negative slope
        let pts = vec![pt(40, 30.4, reset), pt(20, 30.2, reset), pt(0, 30.0, reset)];
        let falling = window_pace(&pts, NOW, 5 * HOUR_MS).unwrap();
        assert!(falling.pct_per_hour.unwrap() < 0.0);
        assert_eq!(falling.state, "lasts");
    }

    #[test]
    fn too_few_readings_or_too_short_is_measuring() {
        let reset = NOW + 3 * HOUR_MS;
        let two = vec![pt(30, 10.0, reset), pt(0, 20.0, reset)];
        let w = window_pace(&two, NOW, 5 * HOUR_MS).unwrap();
        assert_eq!(
            (w.state, w.pct_per_hour, w.eta_to_limit),
            ("measuring", None, None)
        );
        let short = vec![pt(10, 10.0, reset), pt(5, 15.0, reset), pt(0, 20.0, reset)];
        assert_eq!(
            window_pace(&short, NOW, 5 * HOUR_MS).unwrap().state,
            "measuring"
        );
        // readings older than 60 min do not count
        let old = vec![pt(90, 1.0, reset), pt(70, 2.0, reset), pt(0, 3.0, reset)];
        assert_eq!(
            window_pace(&old, NOW, 5 * HOUR_MS).unwrap().state,
            "measuring"
        );
        assert_eq!(window_pace(&[], NOW, 5 * HOUR_MS), None);
    }

    #[test]
    fn a_reset_inside_the_hour_starts_a_new_segment() {
        let old_reset = NOW - 25 * MINUTE_MS;
        let new_reset = NOW + 5 * HOUR_MS - 25 * MINUTE_MS;
        let pts = vec![
            pt(55, 90.0, old_reset),
            pt(45, 95.0, old_reset),
            pt(35, 99.0, old_reset),
            pt(20, 1.0, new_reset),
            pt(10, 2.0, new_reset),
            pt(0, 3.0, new_reset),
        ];
        assert_eq!(current_segment(&pts).len(), 3);
        let w = window_pace(&pts, NOW, 5 * HOUR_MS).unwrap();
        // only the 3 readings after the reset: 1 -> 3 over 20 min = 6 %/h, not the old climb
        assert!((w.pct_per_hour.unwrap() - 6.0).abs() < 1e-9);
        assert_eq!(w.state, "lasts");
        // a drop with an unchanged reset time also counts as a reset
        let same = vec![pt(30, 80.0, NOW + HOUR_MS), pt(20, 2.0, NOW + HOUR_MS)];
        assert_eq!(current_segment(&same).len(), 1);
    }

    #[test]
    fn a_passed_reset_means_no_window() {
        let pts = vec![pt(30, 10.0, NOW - MINUTE_MS)];
        assert_eq!(window_pace(&pts, NOW, 5 * HOUR_MS), None);
    }

    #[test]
    fn usd_per_weekly_pct_needs_two_points() {
        let reset = NOW + 3 * DAY_MS;
        let spend = |t: i64| (NOW - t) as f64 / HOUR_MS as f64 * 100.0; // $100/h
        let gained = vec![
            pt(600, 40.0, reset),
            pt(300, 41.0, reset),
            pt(0, 45.0, reset),
        ];
        // 10 h at $100/h over 5 points
        let usd = usd_per_weekly_pct(&gained, NOW, spend).unwrap();
        assert!((usd - 200.0).abs() < 1e-9);
        let little = vec![pt(600, 40.0, reset), pt(0, 41.5, reset)];
        assert_eq!(usd_per_weekly_pct(&little, NOW, spend), None);
        // the first reading of an earlier week is not used
        let mut across = vec![pt(900, 90.0, NOW - 4 * DAY_MS)];
        across.extend(gained);
        assert!((usd_per_weekly_pct(&across, NOW, spend).unwrap() - 200.0).abs() < 1e-9);
        assert_eq!(usd_per_weekly_pct(&[], NOW, spend), None);
    }

    #[test]
    fn thinning_keeps_recent_detail_and_one_per_five_minutes_after_a_day() {
        let mut rs = Vec::new();
        // every minute for the last 2 days, two accounts
        for m in 0..(2 * 24 * 60) {
            rs.push(reading(NOW - m * MINUTE_MS, "aaaa"));
            rs.push(reading(NOW - m * MINUTE_MS, "bbbb"));
        }
        rs.push(reading(NOW - 91 * DAY_MS, "aaaa"));
        let kept = thin(rs, NOW);
        assert!(kept.iter().all(|r| r.t >= NOW - 90 * DAY_MS));
        let recent = kept.iter().filter(|r| r.t >= NOW - DAY_MS).count();
        let older = kept.iter().filter(|r| r.t < NOW - DAY_MS).count();
        assert_eq!(recent, 2 * (24 * 60 + 1));
        // 24 h of one-per-minute readings -> about 288 five-minute slots per account
        assert!((2 * 287..=2 * 290).contains(&older), "{older}");
        assert!(kept.windows(2).all(|w| w[0].t <= w[1].t));
    }

    /// A reading of a weekly limit `mins` minutes before NOW.
    fn weekly(p: &str, mins: i64, pct: f64, reset: i64) -> Reading {
        let mut r = reading(NOW - mins * MINUTE_MS, "aaaa");
        r.p = p.into();
        r.w = BTreeMap::from([(
            WEEKLY.to_string(),
            WindowReading {
                pct,
                resets_at: iso(reset),
            },
        )]);
        r
    }

    const DAY: i64 = 24 * 60;

    #[test]
    fn after_two_weeks_one_reading_an_hour_stays_and_nothing_after_90_days() {
        // climbing all the time, every 5 minutes for 100 days, without a reset
        let rs: Vec<Reading> = (0..100 * DAY / 5)
            .map(|i| weekly("codex", i * 5, 90.0 - i as f64 / 1000.0, NOW + DAY_MS))
            .collect();
        let kept = thin(rs, NOW);
        let between = |from: i64, to: i64| {
            kept.iter()
                .filter(|r| r.t < NOW - from * DAY_MS && r.t >= NOW - to * DAY_MS)
                .count() as i64
        };
        assert_eq!(between(1, 14), 13 * 288);
        assert!((75 * 24..=77 * 24).contains(&between(14, 90)));
        assert_eq!(between(90, 101), 0);
        // thinning what is already thin changes nothing
        assert_eq!(thin(kept.clone(), NOW), kept);
    }

    #[test]
    fn a_reset_and_the_highest_value_before_it_are_never_thinned_away() {
        let old = 40 * DAY;
        let ends = NOW - (old - 30) * MINUTE_MS;
        let next = ends + 7 * DAY_MS;
        // one hour, a reading a minute: up to 97 %, back to 96, then the reset, all in one slot
        let mut rs: Vec<Reading> = (0..30)
            .map(|m| {
                let pct = if m == 20 { 97.0 } else { 90.0 + (m % 7) as f64 };
                weekly("codex", old - m, pct, ends)
            })
            .collect();
        rs.extend((30..60).map(|m| weekly("codex", old - m, (m - 30) as f64 / 10.0, next)));
        let kept = thin(rs.clone(), NOW);
        let has = |m: usize| kept.contains(&rs[m]);
        assert!(has(20), "the highest");
        assert!(has(29), "the last before the reset");
        assert!(has(30), "the first after it");
        assert!(kept.len() <= 6, "{}", kept.len());
    }

    #[test]
    fn a_stretch_without_a_change_shrinks_to_its_ends_but_not_for_claudes_pace() {
        let reset = NOW + DAY_MS;
        let flat = |p: &str, from: i64| -> Vec<Reading> {
            (0..100)
                .map(|i| weekly(p, from - i * 15, 40.0, reset))
                .collect()
        };
        let rs = flat("grok", 5 * DAY);
        let kept = thin(rs.clone(), NOW);
        assert_eq!(kept, [rs[0].clone(), rs[99].clone()]);
        assert_eq!(thin(flat("claude", 5 * DAY), NOW).len(), 100);
        assert_eq!(thin(flat("claude", 30 * DAY), NOW).len(), 2);
    }

    #[test]
    fn a_limit_started_over_only_when_it_really_did() {
        let p = |mins_ago: i64, pct: f64, reset: i64| pt(mins_ago, pct, reset);
        let soon = NOW + HOUR_MS;
        // the window ended between the readings, whatever the percentage does
        let ended = NOW - 5 * MINUTE_MS;
        assert!(started_over(
            &p(10, 3.0, ended),
            &p(0, 9.0, NOW + 5 * HOUR_MS)
        ));
        // a reset before its time
        assert!(started_over(&p(10, 60.0, soon), &p(0, 0.0, soon + DAY_MS)));
        assert!(started_over(&p(10, 60.0, soon), &p(0, 2.0, soon)));
        // whole percents that flicker, and old use leaving a rolling window
        assert!(!started_over(&p(10, 45.0, soon), &p(0, 44.0, soon)));
        assert!(!started_over(
            &p(10, 45.0, soon),
            &p(0, 40.0, soon + 10 * MINUTE_MS)
        ));
        // an unused window's reset time moves on with the clock
        let unused = |mins: i64| p(mins, 0.0, NOW - mins * MINUTE_MS + 5 * HOUR_MS);
        assert!(!started_over(&unused(600), &unused(0)));
    }

    #[test]
    fn unchanged_readings_are_held_back_until_the_next_change() {
        let dir = std::env::temp_dir().join(format!("usagedeck-test-held-{}", std::process::id()));
        let file = dir.join(HISTORY_FILE);
        let _ = std::fs::remove_file(&file);
        let reset = NOW + DAY_MS;
        let write = |r: Reading| append(&file, &r, r.t);
        // 41 minutes at 40 %, then 41 %
        for m in (20..=60).rev() {
            write(weekly("codex", m, 40.0, reset + m % 3));
        }
        write(weekly("codex", 19, 41.0, reset));
        let ago = |r: &Reading| (NOW - r.t) / MINUTE_MS;
        let lines: Vec<(i64, f64)> = load_all(&file)
            .iter()
            .map(|r| (ago(r), r.w[WEEKLY].pct))
            .collect();
        assert_eq!(
            lines,
            [(60, 40.0), (45, 40.0), (30, 40.0), (20, 40.0), (19, 41.0)]
        );
        // Claude's normal reading a minute is always written, the extra ones of a faster refresh
        // only when they show something new
        let claude = |secs: i64, pct: f64| {
            let mut r = weekly("claude", 0, pct, reset);
            r.t = NOW - secs * 1000;
            write(r);
        };
        for secs in [600, 540, 510, 480, 450, 420] {
            claude(secs, if secs == 420 { 8.0 } else { 7.0 });
        }
        let secs: Vec<i64> = load_provider(&file, "claude", 0)
            .iter()
            .map(|r| (NOW - r.t) / 1000)
            .collect();
        assert_eq!(secs, [600, 540, 480, 450, 420]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_line_costs_only_itself() {
        let dir = std::env::temp_dir().join(format!("usagedeck-test-torn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(HISTORY_FILE);
        let mut bytes = Vec::new();
        for m in [3, 2] {
            let line = serde_json::to_string(&weekly("grok", m, 1.0, NOW)).unwrap();
            bytes.extend_from_slice(line.as_bytes());
            bytes.extend_from_slice(b"\n\xff\xfe{\"t\":1,\n");
        }
        std::fs::write(&file, &bytes).unwrap();
        assert_eq!(load_all(&file).len(), 2);
        assert_eq!(load_provider(&file, "grok", NOW - 2 * MINUTE_MS).len(), 1);
        assert!(load_provider(&file, "claude", 0).is_empty());
        // a file that cannot be read is not replaced by an empty one
        compact(&dir, NOW);
        assert!(dir.is_dir() && file.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn projection_goes_on_as_lately() {
        let week = 7 * DAY_MS;
        let reset = NOW + 2 * DAY_MS;
        // 5-hour windows: the speed of the last hour, like the pace
        let five = climb(50.0, 10.0, NOW + 2 * HOUR_MS);
        assert!((projected_pct(&five, NOW, 5 * HOUR_MS).unwrap() - 70.0).abs() < 1e-9);
        // weekly: 12 points in the last day, whatever came before
        let weekly = vec![
            pt(3 * DAY, 10.0, reset),
            pt(DAY, 40.0, reset),
            pt(60, 52.0, reset),
            pt(0, 52.0, reset),
        ];
        assert!((projected_pct(&weekly, NOW, week).unwrap() - 76.0).abs() < 1e-9);
        // only since the reset
        let after = vec![
            pt(DAY + 60, 90.0, NOW - DAY_MS),
            pt(DAY / 2, 0.0, reset),
            pt(0, 6.0, reset),
        ];
        assert!((projected_pct(&after, NOW, week).unwrap() - 30.0).abs() < 1e-9);
        // two hours are no direction for a week; neither is a fall or a reset time that passed
        assert_eq!(
            projected_pct(&[pt(120, 1.0, reset), pt(0, 9.0, reset)], NOW, week),
            None
        );
        assert_eq!(
            projected_pct(&[pt(DAY, 9.0, reset), pt(0, 8.0, reset)], NOW, week),
            None
        );
        assert_eq!(projected_pct(&[pt(DAY, 9.0, NOW)], NOW, week), None);
        // full is full
        assert_eq!(
            projected_pct(&[pt(0, 100.0, reset)], NOW, week),
            Some(100.0)
        );
        assert_eq!(projected_pct(&[], NOW, week), None);
    }

    #[test]
    fn other_accounts_own_the_time_from_their_reading_to_the_next() {
        let all: Vec<Reading> = [
            (0, "me"),
            (10, "me"),
            (20, "b"),
            (30, "b"),
            (40, "me"),
            (50, "c"),
        ]
        .iter()
        .map(|&(m, a)| reading(NOW + m * MINUTE_MS, a))
        .collect();
        let at = |m: i64| NOW + m * MINUTE_MS;
        assert_eq!(other_account_spans(&all, "me"), [(at(20), at(40))]);
        assert_eq!(
            other_account_spans(&all, "b"),
            [(at(0), at(20)), (at(40), at(50))]
        );
    }

    #[test]
    fn append_and_load_round_trip() {
        let dir =
            std::env::temp_dir().join(format!("usagedeck-test-history-{}", std::process::id()));
        let file = dir.join(HISTORY_FILE);
        let _ = std::fs::remove_file(&file);
        append(&file, &reading(NOW - MINUTE_MS, "aaaa"), NOW);
        append(&file, &reading(NOW, "aaaa"), NOW);
        let all = load_all(&file);
        assert_eq!(all.len(), 2);
        assert_eq!(points_of(&all, FIVE_HOUR).len(), 2);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains('@'));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
