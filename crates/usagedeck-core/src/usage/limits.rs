//! The percentages each provider reported over time: one line per account and limit.
//!
//! [`HasLimits`] says which limits a provider's reply holds; `CachedProvider` records them in
//! `usage-history.jsonl` after every live reply. [`histories`] turns that record into the lines the
//! Usage page draws.

use crate::history::{
    projected_pct, started_over, Point, Reading, WindowReading, DAY_MS, FIVE_HOUR, WEEKLY,
};
use crate::providers::antigravity::{AntigravityQuotaGroup, AntigravityUsage};
use crate::providers::claude::ClaudeUsage;
use crate::providers::codex::CodexUsage;
use crate::providers::copilot::CopilotUsage;
use crate::providers::cursor_usage::CursorUsage;
use crate::providers::grok::GrokUsage;
use crate::providers::log_id;
use crate::providers::opencode::{OpenCodeUsage, UsageWindow};
use crate::view::{
    account_title, antigravity_primary_group, antigravity_primary_windows, bar_window_ms,
    codex_primary_is_weekly, is_provider_enabled, parse_iso_ms, BarView, ProviderKind,
    SettingsAccountRow, SettingsSnapshot,
};
use std::collections::{BTreeMap, HashMap};

/// One limit of one account, e.g. Claude's weekly limit.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitHistory {
    pub provider: ProviderKind,
    /// Hashed account id, as in the history file.
    pub account: String,
    /// Nickname or masked name, as the strip shows it. Empty when the provider has one account.
    pub account_label: String,
    /// "fiveHour", "weekly", ... A provider with several limits of one kind adds whose it is:
    /// "scoped:Fable", "weekly:Claude & GPT".
    pub window: String,
    /// "5-hour", "Weekly", ...
    pub window_label: String,
    /// `(ms epoch, percent used)`, oldest first.
    pub points: Vec<(i64, f64)>,
    /// When the limit started over (ms epoch).
    pub resets: Vec<i64>,
    pub now_pct: Option<f64>,
    pub resets_at_ms: Option<i64>,
    /// Percent used at the next reset if it goes on like in the last hours (a 5-hour limit), the
    /// last day (a weekly one) or the last week (a monthly one). Above 100: the limit is reached
    /// before that. None without a clear direction.
    pub projected_pct: Option<f64>,
    /// How often it reached 100 % in the span.
    pub times_full: u32,
}

/// The limits of one live reply: window name -> percentage and reset time. The names are the bar
/// keys of the strip.
pub type Windows = BTreeMap<String, WindowReading>;

/// A provider reply that says how much of each limit is used.
pub trait HasLimits {
    fn limits(&self, now_ms: i64) -> Windows;
}

fn add(out: &mut Windows, key: String, pct: Option<f64>, resets_at: Option<&str>) {
    let Some(pct) = pct.filter(|p| p.is_finite()) else {
        return;
    };
    out.insert(
        key,
        WindowReading {
            pct,
            resets_at: resets_at
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        },
    );
}

/// "scoped" + "Fable" -> "scoped:Fable".
fn key_of(kind: &str, whose: &str) -> String {
    let whose: String = whose.chars().filter(|c| !c.is_control()).take(40).collect();
    format!("{kind}:{}", whose.trim())
}

impl HasLimits for ClaudeUsage {
    fn limits(&self, _now_ms: i64) -> Windows {
        let mut out = Windows::new();
        for (key, w) in [(FIVE_HOUR, &self.five_hour), (WEEKLY, &self.weekly)] {
            add(&mut out, key.into(), w.percent, w.resets_at.as_deref());
        }
        for w in &self.weekly_scoped {
            let key = key_of("scoped", &w.label);
            add(&mut out, key, w.percent, w.resets_at.as_deref());
        }
        out
    }
}

impl HasLimits for CodexUsage {
    fn limits(&self, now_ms: i64) -> Windows {
        let mut out = Windows::new();
        let primary = if codex_primary_is_weekly(self, now_ms) {
            WEEKLY
        } else {
            FIVE_HOUR
        };
        let reset = self.reset_at.as_deref();
        add(&mut out, primary.into(), self.used_percent, reset);
        let reset = self.weekly_reset_at.as_deref();
        add(&mut out, WEEKLY.into(), self.weekly_used_percent, reset);
        out
    }
}

impl HasLimits for CursorUsage {
    fn limits(&self, _now_ms: i64) -> Windows {
        let mut out = Windows::new();
        for (key, pct) in [
            ("firstParty", self.cursor_models_percent_used),
            ("api", self.other_models_percent_used),
        ] {
            add(&mut out, key.into(), pct, self.resets_at.as_deref());
        }
        out
    }
}

impl HasLimits for GrokUsage {
    fn limits(&self, _now_ms: i64) -> Windows {
        let mut out = Windows::new();
        let reset = self.reset_at.as_deref();
        add(&mut out, WEEKLY.into(), self.percent_used, reset);
        out
    }
}

impl HasLimits for OpenCodeUsage {
    fn limits(&self, _now_ms: i64) -> Windows {
        let mut out = Windows::new();
        let mut one = |key: &str, w: &UsageWindow| {
            add(&mut out, key.into(), Some(w.percent), Some(&w.resets_at));
        };
        one("rolling", &self.rolling);
        one("weekly", &self.weekly);
        one("monthly", &self.monthly);
        out
    }
}

impl HasLimits for CopilotUsage {
    fn limits(&self, _now_ms: i64) -> Windows {
        let mut out = Windows::new();
        for (key, quota) in [("monthly", &self.premium), ("chat", &self.chat)] {
            let pct = quota.as_ref().map(|q| q.used_percent);
            add(&mut out, key.into(), pct, self.reset_at.as_deref());
        }
        out
    }
}

impl HasLimits for AntigravityUsage {
    fn limits(&self, _now_ms: i64) -> Windows {
        let mut out = Windows::new();
        let (five, five_reset, week, week_reset) = antigravity_primary_windows(self);
        add(&mut out, FIVE_HOUR.into(), five, five_reset.as_deref());
        add(&mut out, WEEKLY.into(), week, week_reset.as_deref());
        let on_strip = antigravity_primary_group(self);
        let others = |g: &&AntigravityQuotaGroup| on_strip.is_none_or(|p| !std::ptr::eq(p, *g));
        for g in self.groups.iter().filter(others) {
            let (key, reset) = (key_of(FIVE_HOUR, &g.name), g.five_hour_resets_at.as_deref());
            add(&mut out, key, g.five_hour_percent, reset);
            let (key, reset) = (key_of(WEEKLY, &g.name), g.weekly_resets_at.as_deref());
            add(&mut out, key, g.weekly_percent, reset);
        }
        out
    }
}

/// The bar key a window name belongs to ("scoped:Fable" -> "scoped").
fn bar_key(window: &str) -> &str {
    window.split(':').next().unwrap_or(window)
}

/// How long a window lasts (ms).
pub fn window_ms(window: &str) -> i64 {
    bar_window_ms(bar_key(window)).unwrap_or(7 * DAY_MS)
}

/// The window's name as the hover card says it.
fn window_label(window: &str) -> String {
    let kind = match bar_key(window) {
        "fiveHour" | "rolling" => "5-hour",
        "weekly" => "Weekly",
        "monthly" => "Monthly",
        "chat" => "Monthly chat",
        "firstParty" => "Cursor models",
        "api" => "API models",
        other => other,
    };
    match window.split_once(':') {
        Some(("scoped", model)) => model.to_string(),
        Some((_, pool)) => format!("{pool} · {kind}"),
        None => kind.to_string(),
    }
}

/// Where a window stands on its card: shorter ones first, then those of single models.
fn window_rank(window: &str) -> (bool, usize, &str) {
    const ORDER: [&str; 8] = [
        "fiveHour",
        "rolling",
        "firstParty",
        "api",
        "weekly",
        "scoped",
        "monthly",
        "chat",
    ];
    let key = bar_key(window);
    let place = ORDER.iter().position(|k| *k == key).unwrap_or(ORDER.len());
    let of_pool = key != "scoped" && window.len() > key.len();
    (of_pool, place, window)
}

fn rows_of(snapshot: &SettingsSnapshot, kind: ProviderKind) -> &[SettingsAccountRow] {
    match kind {
        ProviderKind::Claude => &snapshot.claude,
        ProviderKind::Codex => &snapshot.codex,
        ProviderKind::Cursor => &snapshot.cursor,
        ProviderKind::Grok => &snapshot.grok,
        ProviderKind::OpenCode => &snapshot.opencode,
        ProviderKind::Antigravity => &snapshot.antigravity,
        ProviderKind::Copilot => &snapshot.copilot,
    }
}

/// The limits of every account on the strip over the last `span_ms`, from the recorded `readings`
/// (`history::load_all`) and what `snapshot` shows now. In the strip's order: providers, their
/// accounts, their bars.
///
/// Left out: providers that are off, accounts that are gone, hidden or unsubscribed, bars turned
/// off in Settings, and limits without a reading in the span.
pub fn histories(
    readings: &[Reading],
    snapshot: &SettingsSnapshot,
    span_ms: i64,
    now_ms: i64,
) -> Vec<LimitHistory> {
    let mut by_account: HashMap<(&str, &str), Vec<&Reading>> = HashMap::new();
    for r in readings.iter().filter(|r| r.t <= now_ms) {
        by_account.entry((&r.p, &r.a)).or_default().push(r);
    }
    for rows in by_account.values_mut() {
        rows.sort_by_key(|r| r.t);
    }

    let settings = &snapshot.settings;
    let mut out = Vec::new();
    for &wp in &settings.provider_order {
        if !is_provider_enabled(settings, wp) {
            continue;
        }
        let provider = ProviderKind::from_widget_provider(wp);
        let rows: Vec<&SettingsAccountRow> = rows_of(snapshot, provider)
            .iter()
            .filter(|r| !r.hidden && !r.unsubscribed && !r.lapsed)
            .collect();
        let start = out.len();
        let mut accounts = 0;
        for row in rows.iter() {
            let account = log_id(&row.id);
            let Some(mine) = by_account.get(&(provider.key_prefix(), account.as_str())) else {
                continue;
            };
            let mut names: Vec<&str> = Vec::new();
            for name in mine.iter().flat_map(|r| r.w.keys()) {
                if !names.contains(&name.as_str()) {
                    names.push(name);
                }
            }
            names.sort_by_key(|n| window_rank(n));
            let before = out.len();
            for name in names {
                let key = bar_key(name);
                let bar = bar_of(row, name);
                let turned_off = settings
                    .hidden_bars
                    .get(&wp)
                    .is_some_and(|hidden| hidden.iter().any(|h| h == key))
                    && !row.bars.iter().any(|b| b.key == key);
                if turned_off {
                    continue;
                }
                let Some(mut line) = line_of(mine, name, row, bar, span_ms, now_ms) else {
                    continue;
                };
                line.provider = provider;
                line.account.clone_from(&account);
                line.account_label = label_of(snapshot, provider, row);
                out.push(line);
            }
            accounts += usize::from(out.len() > before);
        }
        name_accounts(&mut out[start..], accounts);
    }
    out
}

/// One account needs no name. Several with the same one ("Show provider names" gives them all the
/// provider's) are numbered.
fn name_accounts(lines: &mut [LimitHistory], accounts: usize) {
    if accounts < 2 {
        lines.iter_mut().for_each(|l| l.account_label.clear());
        return;
    }
    let mut seen: Vec<(String, String)> = Vec::new();
    for line in lines.iter() {
        if !seen.iter().any(|(a, _)| *a == line.account) {
            seen.push((line.account.clone(), line.account_label.clone()));
        }
    }
    for line in lines {
        let same: Vec<&String> = seen
            .iter()
            .filter(|(_, label)| *label == line.account_label)
            .map(|(a, _)| a)
            .collect();
        if same.len() > 1 {
            let n = same.iter().position(|a| **a == line.account).unwrap_or(0);
            line.account_label = format!("{} {}", line.account_label, n + 1);
        }
    }
}

/// The strip's name for the account, with an email address cut to its first letters.
fn label_of(
    snapshot: &SettingsSnapshot,
    provider: ProviderKind,
    row: &SettingsAccountRow,
) -> String {
    let title = account_title(&snapshot.settings, provider, &row.id, Some(&row.label));
    match title.split_once('@') {
        Some((name, _)) => format!("{}…", name.chars().take(4).collect::<String>()),
        None => title,
    }
}

/// The row's bar for a recorded window. Only Claude has several bars with one key; Antigravity's
/// row shows its first pool alone.
fn bar_of<'a>(row: &'a SettingsAccountRow, window: &str) -> Option<&'a BarView> {
    row.bars.iter().find(|b| match window.split_once(':') {
        Some((kind, whose)) => kind == "scoped" && b.key == kind && b.label.trim() == whose,
        None => b.key == window,
    })
}

/// One window's line. None without a point in the span.
fn line_of(
    readings: &[&Reading],
    window: &str,
    row: &SettingsAccountRow,
    bar: Option<&BarView>,
    span_ms: i64,
    now_ms: i64,
) -> Option<LimitHistory> {
    let mut all: Vec<Point> = readings
        .iter()
        .filter_map(|r| {
            r.w.get(window).map(|w| Point {
                t: r.t,
                pct: w.pct.clamp(0.0, 100.0),
                resets_at: w.resets_at.clone(),
            })
        })
        .collect();
    // What the card shows now can be newer than the last line: repeats are held back.
    // A live row has no time of its own; a stale one without a time says nothing.
    let shown_at = row.cached_at.or((!row.stale).then_some(now_ms));
    if let (Some((bar, pct)), Some(at)) = (bar.and_then(|b| Some((b, b.percent?))), shown_at) {
        let at = at.min(now_ms);
        if all.last().is_none_or(|p| p.t < at) {
            all.push(Point {
                t: at,
                pct,
                resets_at: bar.resets_at.clone(),
            });
        }
    }

    let start = now_ms - span_ms;
    let first = all.partition_point(|p| p.t < start);
    if first == all.len() {
        return None;
    }
    let mut points: Vec<(i64, f64)> = Vec::with_capacity(all.len() - first + 1);
    // Unchanged from before the span into it: the value at the left edge is known, not guessed.
    if first > 0
        && all[first - 1].pct == all[first].pct
        && !started_over(&all[first - 1], &all[first])
    {
        points.push((start, all[first].pct));
    }
    points.extend(all[first..].iter().map(|p| (p.t, p.pct)));

    let mut resets = Vec::new();
    let mut times_full = 0;
    for i in first..all.len() {
        let next = &all[i];
        let prev = i.checked_sub(1).map(|p| &all[p]);
        let over = prev.is_some_and(|prev| started_over(prev, next));
        if let (true, Some(prev)) = (over, prev) {
            let at = prev
                .resets_at
                .as_deref()
                .and_then(parse_iso_ms)
                .filter(|r| (prev.t..=next.t).contains(r))
                .unwrap_or(next.t);
            if at >= start {
                resets.push(at);
            }
        }
        let was_full = !over && prev.is_some_and(|p| p.pct >= 100.0);
        times_full += u32::from(next.pct >= 100.0 && !was_full);
    }

    let last = all.last()?;
    let reset = last.resets_at.as_deref().and_then(parse_iso_ms);
    // Without a reset time, a reading of another day says nothing about now.
    let current = reset.map_or(now_ms - last.t < DAY_MS, |r| r > now_ms);
    Some(LimitHistory {
        provider: row.provider,
        account: String::new(),
        account_label: String::new(),
        window: window.to_string(),
        window_label: window_label(window),
        points,
        resets,
        now_pct: current.then_some(last.pct),
        resets_at_ms: reset.filter(|r| *r > now_ms),
        projected_pct: projected_pct(&all, now_ms, window_ms(window)),
        times_full,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{HOUR_MS, MINUTE_MS};
    use crate::providers::copilot::CopilotQuota;
    use crate::providers::{claude, codex, cursor_usage, opencode};
    use crate::store::{Settings, WidgetProvider};
    use crate::view::SettingsPaceData;
    use chrono::DateTime;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000_000;

    fn iso(ms: i64) -> String {
        DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339()
    }

    fn snapshot() -> SettingsSnapshot {
        SettingsSnapshot {
            settings: Settings::default(),
            claude: Vec::new(),
            codex: Vec::new(),
            cursor: Vec::new(),
            grok: Vec::new(),
            opencode: Vec::new(),
            antigravity: Vec::new(),
            copilot: Vec::new(),
            antigravity_setup_issue: None,
            pace: SettingsPaceData::default(),
            cursor_diag_rows: Vec::new(),
            diagnostics_text: String::new(),
            app_version: String::new(),
        }
    }

    fn row(provider: ProviderKind, id: &str, bars: Vec<BarView>) -> SettingsAccountRow {
        SettingsAccountRow {
            provider,
            id: id.into(),
            label: id.into(),
            nickname: None,
            active: true,
            hidden: false,
            lapsed: false,
            auth_expired: false,
            stale: false,
            plan: None,
            warning: None,
            bars,
            extra_text: None,
            note: None,
            cached_at: None,
            unsubscribed: false,
            subscription_ends_at: None,
            subscription_ends_label: None,
            subscription_ends_soon: false,
        }
    }

    fn bar(key: &str, label: &str, pct: f64, reset: i64) -> BarView {
        BarView::new(key, label, Some(pct), Some(iso(reset)), NOW, false)
    }

    /// One recorded window, `mins` minutes ago.
    fn reading(p: &str, id: &str, mins: i64, window: &str, pct: f64, reset: i64) -> Reading {
        let mut w = Windows::new();
        add(&mut w, window.into(), Some(pct), Some(&iso(reset)));
        Reading {
            t: NOW - mins * MINUTE_MS,
            p: p.into(),
            a: log_id(id),
            w,
        }
    }

    fn shown(w: &Windows) -> Vec<(&str, f64)> {
        w.iter().map(|(k, w)| (k.as_str(), w.pct)).collect()
    }

    const DAY: i64 = 24 * 60;

    #[test]
    fn every_provider_names_its_bars() {
        let fixture = |path: &str| {
            let root = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");
            std::fs::read(format!("{root}{path}")).unwrap()
        };
        let reply = claude::parse_usage_reply(&fixture("claude/ok-fable.json")).unwrap();
        let usage = claude::build_usage(&claude::ClaudeAccount::default(), None, Some(&reply));
        let w = usage.limits(NOW);
        let names: Vec<&str> = w.keys().map(String::as_str).collect();
        assert_eq!(names, ["fiveHour", "scoped:Fable", "weekly"]);
        assert!(w["weekly"].resets_at.is_some());

        let usage = codex::classify_reply(200, &fixture("codex/ok.json")).unwrap();
        assert_eq!(
            shown(&usage.limits(NOW)),
            [("fiveHour", 37.0), ("weekly", 81.0)]
        );
        // a plan without a 5-hour limit
        let weekly_only = CodexUsage {
            limit_window_seconds: Some(604_800.0),
            weekly_used_percent: None,
            weekly_reset_at: None,
            ..usage
        };
        assert_eq!(shown(&weekly_only.limits(NOW)), [("weekly", 37.0)]);

        let usage = opencode::parse_opencode_usage(&fixture("opencode/ok.json")).unwrap();
        assert_eq!(
            shown(&usage.limits(NOW)),
            [("monthly", 100.0), ("rolling", 12.5), ("weekly", 64.0)]
        );

        let reply: serde_json::Value = serde_json::from_slice(&fixture("cursor/ok.json")).unwrap();
        let reply = serde_json::to_vec(&reply["usage"]).unwrap();
        let usage = cursor_usage::usage_from_dashboard(&reply, None, None, None).unwrap();
        let w = usage.limits(NOW);
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w.contains_key("api") && w.contains_key("firstParty"));

        let copilot = CopilotUsage {
            premium: Some(CopilotQuota {
                used_percent: 27.5,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(shown(&copilot.limits(NOW)), [("monthly", 27.5)]);

        let pool = |name: &str, five: f64, week: f64| AntigravityQuotaGroup {
            name: name.into(),
            five_hour_percent: Some(five),
            weekly_percent: Some(week),
            ..Default::default()
        };
        let usage = AntigravityUsage {
            five_hour_percent: Some(90.0),
            weekly_percent: Some(90.0),
            groups: vec![pool("Claude & GPT", 90.0, 80.0), pool("Gemini", 5.0, 6.0)],
            ..Default::default()
        };
        assert_eq!(
            shown(&usage.limits(NOW)),
            [
                ("fiveHour", 5.0),
                ("fiveHour:Claude & GPT", 90.0),
                ("weekly", 6.0),
                ("weekly:Claude & GPT", 80.0)
            ]
        );
        // nothing known is no reading
        assert!(AntigravityUsage::default().limits(NOW).is_empty());
    }

    #[test]
    fn a_line_has_its_points_resets_and_projection() {
        let old_reset = NOW - 2 * HOUR_MS;
        let reset = NOW + 3 * HOUR_MS;
        let mut readings = vec![
            reading(
                "codex",
                "me@example.com",
                2 * DAY,
                "fiveHour",
                5.0,
                NOW - DAY_MS - HOUR_MS,
            ),
            reading("codex", "me@example.com", 180, "fiveHour", 100.0, old_reset),
            reading("codex", "me@example.com", 170, "fiveHour", 99.0, old_reset),
            reading("codex", "me@example.com", 160, "fiveHour", 100.0, old_reset),
        ];
        for (mins, pct) in [(100, 0.0), (60, 20.0), (40, 24.0), (20, 28.0)] {
            readings.push(reading(
                "codex",
                "me@example.com",
                mins,
                "fiveHour",
                pct,
                reset,
            ));
        }
        let mut snap = snapshot();
        snap.codex = vec![row(
            ProviderKind::Codex,
            "me@example.com",
            vec![bar("fiveHour", "5h", 32.0, reset)],
        )];
        let lines = histories(&readings, &snap, DAY_MS, NOW);
        assert_eq!(lines.len(), 1);
        let l = &lines[0];
        assert_eq!(
            (l.provider, l.account_label.as_str()),
            (ProviderKind::Codex, "")
        );
        assert_eq!(l.account, log_id("me@example.com"));
        assert_eq!(
            (l.window.as_str(), l.window_label.as_str()),
            ("fiveHour", "5-hour")
        );
        assert_eq!(l.points.len(), 8, "7 in the span and the one shown now");
        assert_eq!(l.points[0], (NOW - 180 * MINUTE_MS, 100.0));
        assert_eq!(l.points[7], (NOW, 32.0));
        // the window's own reset time, not the first reading after it
        assert_eq!(l.resets, [old_reset]);
        assert_eq!((l.now_pct, l.resets_at_ms), (Some(32.0), Some(reset)));
        // 12 %/h for three more hours
        assert!((l.projected_pct.unwrap() - 68.0).abs() < 1.0, "{l:?}");
        // full, a flicker to 99, full again: reached twice in the record
        assert_eq!(l.times_full, 2);
        // over two days and a bit the older window and its reset are in it
        let long = &histories(&readings, &snap, 7 * DAY_MS, NOW)[0];
        assert_eq!((long.points.len(), long.resets.len()), (9, 2));
    }

    #[test]
    fn a_value_from_before_the_span_reaches_its_left_edge_only_when_it_did_not_change() {
        let reset = NOW + 5 * DAY_MS;
        let mut snap = snapshot();
        snap.grok = vec![row(ProviderKind::Grok, "me", Vec::new())];
        let at = |mins: i64, pct: f64| reading("grok", "me", mins, "weekly", pct, reset);
        let same = histories(&[at(3 * DAY, 7.0), at(60, 7.0)], &snap, DAY_MS, NOW);
        assert_eq!(same[0].points, [(NOW - DAY_MS, 7.0), (NOW - HOUR_MS, 7.0)]);
        let changed = histories(&[at(3 * DAY, 7.0), at(60, 9.0)], &snap, DAY_MS, NOW);
        assert_eq!(changed[0].points, [(NOW - HOUR_MS, 9.0)]);
        // nothing in the span: no line
        assert!(histories(&[at(3 * DAY, 7.0)], &snap, DAY_MS, NOW).is_empty());
        // a window that ended since says nothing about now
        let ended = reading("grok", "me", 60, "weekly", 50.0, NOW - MINUTE_MS);
        let l = &histories(&[ended], &snap, DAY_MS, NOW)[0];
        assert_eq!(
            (l.now_pct, l.resets_at_ms, l.projected_pct),
            (None, None, None)
        );
    }

    #[test]
    fn accounts_are_named_like_the_strip_and_those_not_on_it_left_out() {
        let reset = NOW + DAY_MS;
        let ids = [
            "gone",
            "hidden",
            "ended",
            "ann@example.com",
            "robin@example.com",
        ];
        let readings: Vec<Reading> = ids
            .iter()
            .map(|id| reading("claude", id, 5, "weekly", 10.0, reset))
            .chain([reading("grok", "g", 5, "weekly", 1.0, reset)])
            .collect();
        let mut snap = snapshot();
        snap.settings
            .display_names
            .insert("claude:ann@example.com".into(), json!("Work"));
        snap.settings.grok_enabled = false;
        snap.grok = vec![row(ProviderKind::Grok, "g", Vec::new())];
        let account = |id: &str| row(ProviderKind::Claude, id, Vec::new());
        snap.claude = vec![
            account("ann@example.com"),
            account("robin@example.com"),
            SettingsAccountRow {
                hidden: true,
                ..account("hidden")
            },
            SettingsAccountRow {
                unsubscribed: true,
                ..account("ended")
            },
            account("without-readings"),
        ];
        let labels = |snap: &SettingsSnapshot| -> Vec<String> {
            histories(&readings, snap, DAY_MS, NOW)
                .into_iter()
                .map(|l| l.account_label)
                .collect()
        };
        assert_eq!(labels(&snap), ["Work", "robi…"]);
        snap.settings.show_provider_names = true;
        assert_eq!(labels(&snap), ["Claude 1", "Claude 2"]);
        // one account needs no name
        snap.claude.truncate(1);
        assert_eq!(labels(&snap), [""]);
    }

    #[test]
    fn bars_come_in_the_cards_order_without_those_turned_off() {
        let reset = NOW + DAY_MS;
        let mut one = reading("antigravity", "me", 5, "weekly:Claude & GPT", 1.0, reset);
        for key in ["weekly", "fiveHour:Claude & GPT", "fiveHour"] {
            add(&mut one.w, key.into(), Some(2.0), Some(&iso(reset)));
        }
        let mut snap = snapshot();
        snap.antigravity = vec![row(
            ProviderKind::Antigravity,
            "me",
            vec![bar("fiveHour", "5h", 3.0, reset)],
        )];
        let labels = |snap: &SettingsSnapshot| -> Vec<String> {
            histories(std::slice::from_ref(&one), snap, DAY_MS, NOW)
                .into_iter()
                .map(|l| l.window_label)
                .collect()
        };
        assert_eq!(
            labels(&snap),
            [
                "5-hour",
                "Weekly",
                "Claude & GPT · 5-hour",
                "Claude & GPT · Weekly"
            ]
        );
        // the pool of the other models keeps its own value, not the bar's
        let all = histories(std::slice::from_ref(&one), &snap, DAY_MS, NOW);
        assert_eq!((all[0].now_pct, all[2].now_pct), (Some(3.0), Some(2.0)));
        snap.settings
            .hidden_bars
            .insert(WidgetProvider::Antigravity, vec!["weekly".into()]);
        assert_eq!(labels(&snap), ["5-hour", "Claude & GPT · 5-hour"]);
    }

    /// `cargo test --release -- --ignored --nocapture history_cost`: what the record costs with
    /// seven providers and twelve accounts, all used eight hours a day for 90 days.
    #[test]
    #[ignore = "measures time and size"]
    fn history_cost() {
        let accounts = [
            ("claude", 2, vec!["fiveHour", "weekly", "scoped:Fable"]),
            ("codex", 2, vec!["fiveHour", "weekly"]),
            ("cursor", 1, vec!["firstParty", "api"]),
            ("grok", 2, vec!["weekly"]),
            ("opencode", 3, vec!["rolling", "weekly", "monthly"]),
            (
                "antigravity",
                1,
                vec!["fiveHour", "weekly", "fiveHour:B", "weekly:B"],
            ),
            ("copilot", 1, vec!["monthly", "chat"]),
        ];
        let dir = std::env::temp_dir().join(format!("usagedeck-test-cost-{}", std::process::id()));
        let file = dir.join(crate::history::HISTORY_FILE);
        let day_of = |t: i64| t.div_euclid(DAY_MS);
        let mut asked = 0u64;
        let mut lines: Vec<Reading> = Vec::new();
        // what 90 days of polling leave, thinned once a day as the app does hourly
        for day in (0..90).rev() {
            for (p, n, windows) in &accounts {
                for a in 0..*n {
                    let mut last: Option<Reading> = None;
                    let mut held: Option<Reading> = None;
                    for minute in 0..DAY {
                        let t = NOW - day * DAY_MS - (DAY - 1 - minute) * MINUTE_MS;
                        let used = |span: i64, speed: f64| {
                            let into = t.rem_euclid(span) as f64 / MINUTE_MS as f64;
                            (into / 3.0 * speed).min(100.0).floor()
                        };
                        let busy = minute.min(8 * 60) as f64 / (8.0 * 60.0);
                        let w: Windows = windows
                            .iter()
                            .map(|name| {
                                let span = window_ms(name);
                                let pct = match span {
                                    s if s <= DAY_MS && minute < 8 * 60 => used(s, 1.0),
                                    s if s <= DAY_MS => 0.0,
                                    s => {
                                        let days = day_of(t).rem_euclid(s / DAY_MS) as f64;
                                        ((days + busy) * 100.0 / (s / DAY_MS) as f64).floor()
                                    }
                                };
                                let resets_at = Some(iso((t.div_euclid(span) + 1) * span));
                                (name.to_string(), WindowReading { pct, resets_at })
                            })
                            .collect();
                        let r = Reading {
                            t,
                            p: p.to_string(),
                            a: log_id(&format!("{p}{a}")),
                            w,
                        };
                        asked += 1;
                        // as `append` does
                        let same = last.as_ref().is_some_and(|l| l.w == r.w);
                        let every = if *p == "claude" { 1 } else { 15 };
                        if same && t - last.as_ref().unwrap().t < every * MINUTE_MS {
                            held = Some(r);
                            continue;
                        }
                        if !same {
                            lines.extend(held.take());
                        }
                        held = None;
                        last = Some(r.clone());
                        lines.push(r);
                    }
                }
            }
            lines = crate::history::thin(lines, NOW - day * DAY_MS);
        }
        std::fs::create_dir_all(&dir).unwrap();
        let text: String = lines
            .iter()
            .map(|r| serde_json::to_string(r).unwrap() + "\n")
            .collect();
        std::fs::write(&file, &text).unwrap();
        println!(
            "{asked} readings -> {} lines, {} KB",
            lines.len(),
            text.len() / 1024
        );
        for (p, _, _) in &accounts {
            println!("  {p}: {}", lines.iter().filter(|r| r.p == *p).count());
        }
        let time = |what: &str, f: &mut dyn FnMut() -> usize| {
            let at = std::time::Instant::now();
            let n = f();
            println!("{what}: {} ms ({n})", at.elapsed().as_millis());
        };
        time("read all", &mut || crate::history::load_all(&file).len());
        time("read Claude's two weeks", &mut || {
            crate::history::load_provider(&file, "claude", NOW - 14 * DAY_MS).len()
        });
        let all = crate::history::load_all(&file);
        time("thin", &mut || {
            crate::history::thin(all.clone(), NOW + HOUR_MS).len()
        });
        let next = Reading {
            t: NOW + HOUR_MS,
            ..all[all.len() - 1].clone()
        };
        time("append with the hourly thinning", &mut || {
            crate::history::append(&file, &next, NOW + HOUR_MS);
            1
        });
        let after = Reading {
            t: NOW + 2 * HOUR_MS,
            p: "codex".into(),
            ..next
        };
        time("a normal append", &mut || {
            crate::history::append(&file, &after, NOW + HOUR_MS);
            1
        });
        let mut snap = snapshot();
        snap.settings.copilot_enabled = true;
        for (p, n, _) in &accounts {
            let wp: WidgetProvider = serde_json::from_value(json!(p)).unwrap();
            let kind = ProviderKind::from_widget_provider(wp);
            let rows: Vec<_> = (0..*n)
                .map(|a| row(kind, &format!("{p}{a}"), Vec::new()))
                .collect();
            match kind {
                ProviderKind::Claude => snap.claude = rows,
                ProviderKind::Codex => snap.codex = rows,
                ProviderKind::Cursor => snap.cursor = rows,
                ProviderKind::Grok => snap.grok = rows,
                ProviderKind::OpenCode => snap.opencode = rows,
                ProviderKind::Antigravity => snap.antigravity = rows,
                ProviderKind::Copilot => snap.copilot = rows,
            }
        }
        for days in [1, 7, 30, 90] {
            time(&format!("histories over {days} days"), &mut || {
                histories(&all, &snap, days * DAY_MS, NOW).len()
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
