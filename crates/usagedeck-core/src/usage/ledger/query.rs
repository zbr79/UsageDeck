//! Working out a report: the buckets of the last two years at most, once through, oldest first.
//!
//! Days and weeks are those of the local calendar, so a day can have 23 or 25 hours.

use super::db::{self, Combo, ComboRow, Counts, DbError, SourceRow, SLOT_MS};
use super::{lock, Ledger, Live, ADDED};
use crate::history::{DAY_MS, HOUR_MS};
use crate::pricing::Price;
use crate::usage::report::{
    Activity, CostParts, DayCell, DayPart, ModelSums, ProjectSums, ProviderSums, Range,
    ReportQuery, Slot, SourceState, SourceStatus, Sums, UsageReport,
};
use crate::usage::{price_list, STACK_ORDER};
use crate::view::ProviderKind;
use chrono::{
    DateTime, Datelike, Days, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone,
    Timelike, Utc,
};
use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap};

/// Weeks in the activity calendar, this one included.
const CALENDAR_WEEKS: u64 = 53;
const YEAR_WEEKS: u64 = 52;
const NO_PROJECT: &str = "No folder";
const NO_MODEL: &str = "Unknown model";

/// The local time zone. Tests use one with known rules.
pub trait Zone {
    fn local(&self, ms: i64) -> NaiveDateTime;
    /// The first moment that reads `local` on the clock; None when the clock skips it.
    fn moment(&self, local: NaiveDateTime) -> Option<i64>;

    /// When `date` starts. Some zones change their clocks at midnight, so the first moment of a
    /// day can be 1:00.
    fn day_start(&self, date: NaiveDate) -> i64 {
        let midnight = date.and_time(NaiveTime::MIN);
        (0..=12)
            .find_map(|quarters| self.moment(midnight + TimeDelta::minutes(15 * quarters)))
            .unwrap_or_else(|| midnight.and_utc().timestamp_millis())
    }

    fn date(&self, ms: i64) -> NaiveDate {
        self.local(ms).date()
    }
}

pub struct LocalZone;

impl Zone for LocalZone {
    fn local(&self, ms: i64) -> NaiveDateTime {
        utc(ms).with_timezone(&Local).naive_local()
    }

    fn moment(&self, local: NaiveDateTime) -> Option<i64> {
        let found = Local.from_local_datetime(&local).earliest()?;
        Some(found.timestamp_millis())
    }
}

fn utc(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_default()
}

fn monday(date: NaiveDate) -> NaiveDate {
    back(date, u64::from(date.weekday().num_days_from_monday()))
}

fn back(date: NaiveDate, days: u64) -> NaiveDate {
    date.checked_sub_days(Days::new(days)).unwrap_or(date)
}

// ---- the time covered --------------------------------------------------------------------------

/// The columns of a range, and the same span before it.
struct Span {
    slots: Vec<Column>,
    /// Up to but without this moment.
    end: i64,
    /// The same span before: as many hours, days or weeks earlier, and up to the same time of day,
    /// so that half of today is not measured against a whole day.
    previous: (i64, i64),
}

struct Column {
    start: i64,
    label: String,
    long_label: String,
}

fn short_date(date: NaiveDate) -> String {
    date.format("%-d %b").to_string()
}

pub fn long_date(date: NaiveDate) -> String {
    date.format("%a %-d %b").to_string()
}

impl Span {
    fn of(zone: &impl Zone, range: Range, now: i64) -> Self {
        let today = zone.date(now);
        let days = match range {
            Range::Day => return Self::hours(zone, now),
            Range::Week => 7,
            Range::Month => 30,
            Range::Quarter => 90,
            Range::Year => {
                let this_week = monday(today);
                let weeks = (0..YEAR_WEEKS).rev().map(|w| back(this_week, 7 * w));
                let slots = weeks.map(|date| Column {
                    start: zone.day_start(date),
                    label: short_date(date),
                    long_label: format!("Week of {}", short_date(date)),
                });
                let first = back(this_week, 7 * (YEAR_WEEKS - 1));
                return Self::dates(zone, slots.collect(), first, 7 * YEAR_WEEKS, now);
            }
        };
        let slots = (0..days).rev().map(|d| back(today, d)).map(|date| Column {
            start: zone.day_start(date),
            label: short_date(date),
            long_label: long_date(date),
        });
        Self::dates(zone, slots.collect(), back(today, days - 1), days, now)
    }

    fn dates(zone: &impl Zone, slots: Vec<Column>, first: NaiveDate, days: u64, now: i64) -> Self {
        let local = zone.local(now);
        let tomorrow = local.date().succ_opt().unwrap_or(local.date());
        let same_time = back(local.date(), days).and_time(local.time());
        let previous = (
            zone.day_start(back(first, days)),
            zone.moment(same_time).unwrap_or(now - days as i64 * DAY_MS),
        );
        Self {
            slots,
            end: zone.day_start(tomorrow),
            previous,
        }
    }

    /// 24 hours by the clock, the current one included.
    fn hours(zone: &impl Zone, now: i64) -> Self {
        let local = zone.local(now);
        let into_hour = i64::from(local.minute()) * 60_000
            + i64::from(local.second()) * 1000
            + i64::from(local.nanosecond() / 1_000_000 % 1000);
        let this_hour = now - into_hour;
        let slots = (0..24).rev().map(|h| {
            let start = this_hour - h * HOUR_MS;
            let at = zone.local(start);
            let label = at.format("%H:%M").to_string();
            Column {
                start,
                long_label: format!("{}, {label}", long_date(at.date())),
                label,
            }
        });
        Self {
            slots: slots.collect(),
            end: this_hour + HOUR_MS,
            previous: (this_hour - 47 * HOUR_MS, now - DAY_MS),
        }
    }

    fn start(&self) -> i64 {
        self.slots.first().map_or(self.end, |s| s.start)
    }
}

/// Which of `starts` (rising) a rising series of times falls into, without searching each time.
struct Cursor<'a> {
    starts: &'a [i64],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(starts: &'a [i64]) -> Self {
        Self { starts, at: 0 }
    }

    /// `ms` must not be before the first start.
    fn find(&mut self, ms: i64) -> usize {
        while self.starts.get(self.at + 1).is_some_and(|next| *next <= ms) {
            self.at += 1;
        }
        self.at
    }
}

// ---- dollars -----------------------------------------------------------------------------------

/// A combo with everything the sums need to know about it.
struct Priced {
    row: ComboRow,
    price: Option<Price>,
    /// Row in [`STACK_ORDER`].
    provider: usize,
    visible: bool,
}

impl Priced {
    /// Only the dollars, for the calendar.
    fn usd(&self, counts: &Counts) -> f64 {
        if self.row.combo.reported {
            counts.reported_usd()
        } else {
            self.price
                .map_or(0.0, |p| crate::pricing::cost(&p, &counts.tokens()))
        }
    }

    fn sums(&self, counts: &Counts) -> Sums {
        let tokens = counts.tokens();
        let mut sums = Sums {
            tokens,
            reasoning: counts.reasoning(),
            replies: counts.replies(),
            ..Sums::default()
        };
        let dollars = |n: u64, price: f64| n as f64 * price / 1e6;
        if self.row.combo.reported {
            sums.parts.unsplit = counts.reported_usd();
        } else if let Some(p) = self.price {
            sums.parts = CostParts {
                input: dollars(tokens.input, p.input),
                cache_read: dollars(tokens.cache_read, p.cache_read),
                cache_write: dollars(tokens.cache_write_5m, p.cache_write_5m)
                    + dollars(tokens.cache_write_1h, p.cache_write_1h),
                output: dollars(tokens.output, p.output),
                unsplit: 0.0,
            };
        } else {
            sums.unpriced_tokens = sums.total_tokens();
        }
        if let Some(p) = self.price {
            sums.cache_saved_usd = dollars(tokens.cache_read, (p.input - p.cache_read).max(0.0));
        }
        let p = &sums.parts;
        sums.usd = p.input + p.cache_read + p.cache_write + p.output + p.unsplit;
        sums
    }
}

/// Add everything but `sessions`, which cannot be added up.
fn add_sums(to: &mut Sums, from: &Sums) {
    to.usd += from.usd;
    to.parts.input += from.parts.input;
    to.parts.cache_read += from.parts.cache_read;
    to.parts.cache_write += from.parts.cache_write;
    to.parts.output += from.parts.output;
    to.parts.unsplit += from.parts.unsplit;
    to.cache_saved_usd += from.cache_saved_usd;
    to.tokens.add(&from.tokens);
    to.reasoning += from.reasoning;
    to.replies += from.replies;
    to.unpriced_tokens += from.unpriced_tokens;
}

/// Counts distinct sessions by their row number in `session`.
#[derive(Default)]
struct Distinct {
    bits: Vec<u64>,
    count: u64,
}

impl Distinct {
    fn insert(&mut self, session: usize) {
        let (word, bit) = (session / 64, 1u64 << (session % 64));
        if self.bits.len() <= word {
            self.bits.resize(word + 1, 0);
        }
        if self.bits[word] & bit == 0 {
            self.bits[word] |= bit;
            self.count += 1;
        }
    }
}

/// "gpt-5.6-2026-11-01" -> "gpt-5.6", "claude-opus-5-6-20261101" -> "claude-opus-5-6".
fn without_date(model: &str) -> &str {
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if let Some((head, day)) = model.rsplit_once(['-', '@']) {
        if !head.is_empty() && digits(day, 8) {
            return head;
        }
        let year_month = head
            .rsplit_once('-')
            .filter(|(_, month)| digits(day, 2) && digits(month, 2))
            .and_then(|(rest, _)| rest.rsplit_once('-'));
        if let Some((name, year)) = year_month {
            if !name.is_empty() && digits(year, 4) {
                return name;
            }
        }
    }
    model
}

// ---- the report --------------------------------------------------------------------------------

/// The combos of the ledger, and where in them a bucket's combo number is.
struct Combos {
    list: Vec<Priced>,
    by_id: HashMap<i64, usize>,
}

impl Combos {
    fn load(ledger: &Ledger, conn: &Connection, hidden: &[ProviderKind]) -> Result<Self, DbError> {
        let list: Vec<Priced> = db::combos(conn)?
            .into_iter()
            .map(|row| {
                let Combo {
                    provider,
                    speed,
                    tier,
                    ..
                } = row.combo;
                Priced {
                    price: (ledger.prices.price)(provider, row.combo.priced_as(), speed, tier),
                    provider: stack_place(provider),
                    visible: !hidden.contains(&provider),
                    row,
                }
            })
            .collect();
        let by_id = list.iter().enumerate().map(|(i, c)| (c.row.id, i));
        Ok(Self {
            by_id: by_id.collect(),
            list,
        })
    }
}

fn stack_place(provider: ProviderKind) -> usize {
    STACK_ORDER
        .iter()
        .position(|p| *p == provider)
        .unwrap_or_default()
}

/// Counts of the current chart column by combo; only the ones in `used` are not zero.
struct ColumnCounts {
    counts: Vec<Counts>,
    used: Vec<usize>,
}

pub fn report(
    ledger: &Ledger,
    zone: &impl Zone,
    query: &ReportQuery,
    now: i64,
) -> Result<UsageReport, DbError> {
    let span = Span::of(zone, query.range, now);
    let today = zone.date(now);
    let mut report = UsageReport {
        range: query.range,
        now_ms: now,
        total: Sums::default(),
        previous: None,
        slots: span
            .slots
            .iter()
            .map(|c| Slot {
                start: c.start,
                label: c.label.clone(),
                long_label: c.long_label.clone(),
                total: Sums::default(),
                providers: Vec::new(),
            })
            .collect(),
        providers: Vec::new(),
        models: Vec::new(),
        projects: Vec::new(),
        activity: Activity::default(),
        sources: Vec::new(),
        first_read: false,
    };
    let first_day = back(monday(today), 7 * (CALENDAR_WEEKS - 1));
    let mut days: Vec<DayCell> = first_day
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

    let conn = db::open_to_read(&ledger.file)?;
    let Some(conn) = conn else {
        fill_sources(ledger, &mut report, &[], None, &[]);
        fill_activity(&mut report.activity, days, hours, None);
        return Ok(report);
    };
    // One moment for everything below, whatever a scan saves in the meantime.
    conn.execute_batch("BEGIN")?;
    let rows: Vec<Option<SourceRow>> = ledger
        .sources
        .iter()
        .map(|s| db::source(&conn, s.id()))
        .collect::<Result<_, _>>()?;
    let combos = Combos::load(ledger, &conn, &query.hidden)?;
    let Combos { list, by_id } = &combos;

    let slot_starts: Vec<i64> = span.slots.iter().map(|c| c.start).collect();
    // One more than there are days: the end of today.
    let day_starts: Vec<i64> = days
        .iter()
        .map(|d| d.date)
        .chain(today.succ_opt())
        .map(|d| zone.day_start(d))
        .collect();
    let (start, end) = (span.start(), span.end);
    let calendar_start = day_starts.first().copied().unwrap_or(start);
    let (previous_start, previous_end) = span.previous;

    let mut in_range = vec![Counts::default(); list.len()];
    let mut before = vec![Counts::default(); list.len()];
    let mut column = ColumnCounts {
        counts: vec![Counts::default(); list.len()],
        used: Vec::new(),
    };
    let mut column_no = 0;
    let mut slot_cursor = Cursor::new(&slot_starts);
    let mut day_cursor = Cursor::new(&day_starts);
    let from = previous_start.min(calendar_start).min(start);
    db::buckets(
        &conn,
        db::slot_of(from),
        db::slot_of(end),
        |slot, id, counts| {
            let Some(&i) = by_id.get(&id) else { return };
            let combo = &list[i];
            let ms = slot * SLOT_MS;
            if ms >= previous_start && ms < previous_end {
                before[i].add(counts);
            }
            let mut worth = None;
            if combo.visible && ms >= calendar_start {
                let day = day_cursor.find(ms);
                let (usd, tokens) = (combo.usd(counts), total(counts));
                worth = Some((day, usd, tokens));
                if let Some(cell) = days.get_mut(day) {
                    cell.usd += usd;
                    cell.tokens += tokens;
                    cell.replies += counts.replies();
                }
            }
            if ms < start {
                return;
            }
            if let Some((day, usd, tokens)) = worth {
                let part = &mut hours[day % 7][hour_of(zone, &day_starts, day, ms)];
                part.usd += usd;
                part.tokens += tokens;
            }
            let place = slot_cursor.find(ms);
            if place != column_no {
                close_column(&mut report.slots[column_no], &mut column, list);
                column_no = place;
            }
            if column.counts[i] == Counts::default() {
                column.used.push(i);
            }
            column.counts[i].add(counts);
            in_range[i].add(counts);
        },
    )?;
    if let Some(slot) = report.slots.get_mut(column_no) {
        close_column(slot, &mut column, list);
    }

    let covered = span_is_covered(ledger, &rows, list, [&in_range, &before], previous_start);
    let mut previous = covered.then(|| {
        let mut sums = Sums::default();
        for (combo, counts) in list.iter().zip(&before) {
            if combo.visible {
                add_sums(&mut sums, &combo.sums(counts));
            }
        }
        sums
    });

    // What each row is about, worked out once per combo.
    let names = db::projects(&conn)?;
    let mut groups = Groups::default();
    for (combo, counts) in list.iter().zip(&in_range) {
        groups.add(combo, counts, &names);
    }
    count_sessions(
        &conn,
        &combos,
        &slot_starts,
        end,
        &mut groups,
        &mut report.slots,
    )?;
    if let Some(previous) = &mut previous {
        let mut distinct = Distinct::default();
        let (from, to) = (db::slot_of(previous_start), slot_after(previous_end));
        db::bucket_sessions(&conn, from, to, |_, id, session| {
            if by_id.get(&id).is_some_and(|i| list[*i].visible) {
                distinct.insert(session);
            }
        })?;
        previous.sessions = distinct.count;
    }
    report.previous = previous;
    let since = list
        .iter()
        .filter(|c| c.visible)
        .map(|c| c.row.first_slot)
        .min()
        .map(|slot| zone.date(slot * SLOT_MS));
    groups.finish(&mut report, &query.hidden);
    let added = db::source(&conn, ADDED)?;
    fill_sources(ledger, &mut report, &rows, added, list);
    fill_activity(&mut report.activity, days, hours, since);
    Ok(report)
}

/// The first slot that starts at or after `ms`.
fn slot_after(ms: i64) -> i64 {
    db::slot_of(ms + SLOT_MS - 1)
}

fn total(counts: &Counts) -> u64 {
    let tokens = counts.tokens();
    tokens.prompt() + tokens.output
}

/// The hour on the clock at `ms`, which is in day number `day`. Only asks the time zone on the two
/// days a year whose clock jumps.
fn hour_of(zone: &impl Zone, day_starts: &[i64], day: usize, ms: i64) -> usize {
    let start = day_starts[day];
    let normal = day_starts
        .get(day + 1)
        .is_some_and(|next| next - start == DAY_MS);
    if normal {
        (((ms - start) / HOUR_MS) as usize).min(23)
    } else {
        zone.local(ms).hour() as usize
    }
}

/// Whether the record goes back to `start` for every tool that has usage in either span.
///
/// A tool's own logs may have been deleted before the ledger first read them, so the ledger's
/// oldest entry of another tool says nothing about this one. It is covered when it has usage from
/// before `start`, or when the ledger was already reading its logs by then.
fn span_is_covered(
    ledger: &Ledger,
    rows: &[Option<SourceRow>],
    list: &[Priced],
    used: [&[Counts]; 2],
    start: i64,
) -> bool {
    let start = db::slot_of(start);
    // The oldest slot anything is known about, per tool.
    let mut known: [Option<i64>; STACK_ORDER.len()] = Default::default();
    let mut needed = [false; STACK_ORDER.len()];
    for (i, combo) in list.iter().enumerate().filter(|(_, c)| c.visible) {
        let known = &mut known[combo.provider];
        *known = Some(known.map_or(combo.row.first_slot, |k| k.min(combo.row.first_slot)));
        needed[combo.provider] |= used.iter().any(|u| u[i].replies() > 0);
    }
    let reading_since = |place: usize| {
        let mut latest = None;
        for (source, row) in ledger.sources.iter().zip(rows) {
            // Without a row the tool was never on this PC.
            if let Some(row) = row
                .as_ref()
                .filter(|_| stack_place(source.provider()) == place)
            {
                latest = latest.max(Some(row.first_read_at?));
            }
        }
        latest.map(db::slot_of)
    };
    let oldest = |place: usize| match (known[place], reading_since(place)) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let any_reaches_back = (0..STACK_ORDER.len())
        .filter_map(oldest)
        .any(|slot| slot <= start);
    any_reaches_back
        && (0..STACK_ORDER.len())
            .filter(|place| needed[*place])
            .all(|place| oldest(place).is_some_and(|slot| slot <= start))
}

/// Turn the counts of a chart column into its sums, and start the next one from zero.
fn close_column(slot: &mut Slot, column: &mut ColumnCounts, list: &[Priced]) {
    let mut by_provider = [None::<Sums>; STACK_ORDER.len()];
    for i in column.used.drain(..) {
        let counts = std::mem::take(&mut column.counts[i]);
        let combo = &list[i];
        if combo.visible {
            let sums = combo.sums(&counts);
            add_sums(&mut slot.total, &sums);
            add_sums(by_provider[combo.provider].get_or_insert_default(), &sums);
        }
    }
    slot.providers = STACK_ORDER
        .into_iter()
        .zip(by_provider)
        .filter_map(|(provider, sums)| Some((provider, sums?)))
        .collect();
}

/// One row of a table on its way.
#[derive(Default)]
struct Group {
    sums: Sums,
    sessions: Distinct,
}

/// The tables below the chart.
#[derive(Default)]
struct Groups {
    total: Group,
    providers: [Group; STACK_ORDER.len()],
    models: Vec<Group>,
    /// (tool, model without a date) -> row in `models`
    model_rows: BTreeMap<(usize, String), usize>,
    projects: Vec<Group>,
    /// (key, name) of each row in `projects`
    project_names: Vec<(Option<u64>, String)>,
    project_rows: HashMap<i64, usize>,
    /// Sums by tool of each row in `projects`
    project_tools: Vec<BTreeMap<usize, Sums>>,
    /// Per combo: its rows in `models` and `projects`. None without usage in the range.
    of_combo: Vec<Option<(usize, usize)>>,
}

impl Groups {
    /// Called once for each combo, in their order.
    fn add(&mut self, combo: &Priced, counts: &Counts, names: &HashMap<i64, (u64, String)>) {
        if counts.replies() == 0 {
            self.of_combo.push(None);
            return;
        }
        let sums = combo.sums(counts);
        add_sums(&mut self.providers[combo.provider].sums, &sums);

        let model = without_date(&combo.row.combo.model).to_string();
        let models = &mut self.models;
        let model = *self
            .model_rows
            .entry((combo.provider, model))
            .or_insert_with(|| {
                models.push(Group::default());
                models.len() - 1
            });
        let project = combo.row.combo.project;
        let project = *self.project_rows.entry(project).or_insert_with(|| {
            self.projects.push(Group::default());
            self.project_tools.push(BTreeMap::new());
            self.project_names.push(match names.get(&project) {
                Some((key, name)) => (Some(*key), name.clone()),
                None => (None, NO_PROJECT.to_string()),
            });
            self.projects.len() - 1
        });
        self.of_combo.push(Some((model, project)));
        if combo.visible {
            add_sums(&mut self.total.sums, &sums);
            add_sums(&mut self.models[model].sums, &sums);
            add_sums(&mut self.projects[project].sums, &sums);
            let tools = &mut self.project_tools[project];
            add_sums(tools.entry(combo.provider).or_default(), &sums);
        }
    }

    fn finish(self, report: &mut UsageReport, hidden: &[ProviderKind]) {
        let close = |g: Group| Sums {
            sessions: g.sessions.count,
            ..g.sums
        };
        report.total = close(self.total);
        report.providers = STACK_ORDER
            .into_iter()
            .zip(self.providers)
            .filter(|(_, g)| g.sums.replies > 0)
            .map(|(provider, g)| ProviderSums {
                provider,
                sums: close(g),
                hidden: hidden.contains(&provider),
            })
            .collect();

        let mut models: Vec<Option<Group>> = self.models.into_iter().map(Some).collect();
        report.models = self
            .model_rows
            .into_iter()
            .filter_map(|((provider, model), row)| {
                let sums = close(models[row].take().filter(|g| g.sums.replies > 0)?);
                let name = if model.is_empty() {
                    NO_MODEL.to_string()
                } else {
                    price_list::display_name(&model)
                };
                Some(ModelSums {
                    provider: STACK_ORDER[provider],
                    model,
                    name,
                    sums,
                    unpriced: sums.unpriced_tokens > 0 && sums.usd == 0.0,
                })
            })
            .collect();
        report
            .models
            .sort_by(|a, b| largest_first(&a.sums, &b.sums).then_with(|| a.name.cmp(&b.name)));

        report.projects = self
            .projects
            .into_iter()
            .zip(self.project_names)
            .zip(self.project_tools)
            .filter(|((g, _), _)| g.sums.replies > 0)
            .map(|((g, (key, name)), tools)| {
                let mut tools: Vec<(usize, Sums)> = tools.into_iter().collect();
                tools.sort_by(|a, b| largest_first(&a.1, &b.1));
                ProjectSums {
                    key,
                    name,
                    sums: close(g),
                    providers: tools.into_iter().map(|(p, _)| STACK_ORDER[p]).collect(),
                }
            })
            .collect();
        report
            .projects
            .sort_by(|a, b| largest_first(&a.sums, &b.sums).then_with(|| a.name.cmp(&b.name)));
    }
}

/// By dollars, then by tokens: without a price that is all there is to go by.
fn largest_first(a: &Sums, b: &Sums) -> std::cmp::Ordering {
    b.usd
        .total_cmp(&a.usd)
        .then_with(|| b.total_tokens().cmp(&a.total_tokens()))
}

/// Distinct sessions of the chart columns and of every table.
fn count_sessions(
    conn: &Connection,
    combos: &Combos,
    slot_starts: &[i64],
    end: i64,
    groups: &mut Groups,
    slots: &mut [Slot],
) -> Result<(), DbError> {
    let Some(&start) = slot_starts.first() else {
        return Ok(());
    };
    // Which column a session was last counted in: for all tools (0) and for each one.
    let mut last_in = vec![[u32::MAX; STACK_ORDER.len() + 1]; db::last_session(conn)? + 1];
    let mut cursor = Cursor::new(slot_starts);
    db::bucket_sessions(
        conn,
        db::slot_of(start),
        db::slot_of(end),
        |slot, id, session| {
            let Some(&i) = combos.by_id.get(&id) else {
                return;
            };
            let Some((model, project)) = groups.of_combo[i] else {
                return;
            };
            let combo = &combos.list[i];
            groups.providers[combo.provider].sessions.insert(session);
            if !combo.visible {
                return;
            }
            groups.total.sessions.insert(session);
            groups.models[model].sessions.insert(session);
            groups.projects[project].sessions.insert(session);
            let place = cursor.find(slot * SLOT_MS);
            let Some(last_in) = last_in.get_mut(session) else {
                return;
            };
            let column = &mut slots[place];
            if last_in[0] != place as u32 {
                last_in[0] = place as u32;
                column.total.sessions += 1;
            }
            let mine = &mut last_in[1 + combo.provider];
            if *mine != place as u32 {
                *mine = place as u32;
                let tool = STACK_ORDER[combo.provider];
                if let Some((_, sums)) = column.providers.iter_mut().find(|(p, _)| *p == tool) {
                    sums.sessions += 1;
                }
            }
        },
    )
}

fn fill_activity(
    activity: &mut Activity,
    days: Vec<DayCell>,
    hours: Vec<[DayPart; 24]>,
    since: Option<NaiveDate>,
) {
    let (mut run, mut longest) = (0, 0);
    for day in &days {
        run = if day.replies > 0 { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    // Today is not over yet: without usage so far it does not end a streak.
    let up_to_today = days
        .iter()
        .rev()
        .skip_while(|d| d.replies == 0 && days.last().is_some_and(|today| today.date == d.date));
    activity.active_days = days.iter().filter(|d| d.replies > 0).count() as u32;
    activity.streak = up_to_today.take_while(|d| d.replies > 0).count() as u32;
    activity.longest_streak = longest;
    activity.days = days;
    activity.hours = hours;
    activity.since = since;
}

fn fill_sources(
    ledger: &Ledger,
    report: &mut UsageReport,
    rows: &[Option<SourceRow>],
    added: Option<SourceRow>,
    list: &[Priced],
) {
    let live = lock(&ledger.live).clone();
    for (i, source) in ledger.sources.iter().enumerate() {
        let row = rows.get(i).and_then(Option::as_ref);
        let read_at = row.and_then(|r| r.first_read_at.and(r.read_at));
        let unreadable = row.map_or(0, |r| r.unreadable);
        let at = |ms: i64, unreadable: usize| match unreadable {
            0 => SourceState::Read(ms),
            unreadable => SourceState::Partly { at: ms, unreadable },
        };
        let state = match live.get(source.id()) {
            Some(Live::NotFound) => SourceState::NotFound,
            Some(Live::Reading { done, of }) => SourceState::FirstRead {
                done: *done,
                of: *of,
            },
            Some(Live::Done(ms)) => at(*ms, unreadable),
            Some(Live::Crashed(ms)) => at(*ms, unreadable.max(1)),
            // Not scanned since the app started.
            None => match read_at {
                Some(ms) => at(ms, unreadable),
                None if source.roots().iter().any(|r| r.exists()) => {
                    SourceState::FirstRead { done: 0, of: 0 }
                }
                None => SourceState::NotFound,
            },
        };
        report.first_read |= matches!(state, SourceState::FirstRead { .. });
        report.sources.push(SourceStatus {
            provider: source.provider(),
            label: source.label(),
            files: match state {
                SourceState::NotFound => 0,
                _ => row.map_or(0, |r| r.files),
            },
            state,
        });
    }
    // Tools without a log on this PC, whose records come in through `Ledger::add`.
    let at = match live.get(ADDED) {
        Some(Live::Done(ms)) => Some(*ms),
        _ => added.and_then(|row| row.read_at),
    };
    let Some(at) = at else { return };
    for provider in STACK_ORDER {
        let has_reader = ledger.sources.iter().any(|s| s.provider() == provider);
        if !has_reader && list.iter().any(|c| c.row.combo.provider == provider) {
            report.sources.push(SourceStatus {
                provider,
                label: provider.display_name(),
                state: SourceState::Read(at),
                files: 0,
            });
        }
    }
}

// ---- the export --------------------------------------------------------------------------------

/// Everything one line of the export is about.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExportKey {
    pub date: NaiveDate,
    /// Place in [`STACK_ORDER`].
    pub provider: usize,
    pub model: String,
    pub project: String,
    /// Keeps two folders of the same name apart.
    pub project_key: Option<u64>,
}

/// The range by local day, tool, model and project, in that order.
pub fn export(
    ledger: &Ledger,
    zone: &impl Zone,
    query: &ReportQuery,
    now: i64,
) -> Result<BTreeMap<ExportKey, Sums>, DbError> {
    let mut out = BTreeMap::new();
    let Some(conn) = db::open_to_read(&ledger.file)? else {
        return Ok(out);
    };
    conn.execute_batch("BEGIN")?;
    let span = Span::of(zone, query.range, now);
    let Combos { list, by_id } = Combos::load(ledger, &conn, &query.hidden)?;
    let names = db::projects(&conn)?;
    let dates: Vec<NaiveDate> = zone
        .date(span.start())
        .iter_days()
        .take_while(|d| *d <= zone.date(now))
        .collect();
    let starts: Vec<i64> = dates.iter().map(|d| zone.day_start(*d)).collect();
    let mut cursor = Cursor::new(&starts);
    let mut by_day: BTreeMap<(usize, usize), Counts> = BTreeMap::new();
    let (from, to) = (db::slot_of(span.start()), db::slot_of(span.end));
    db::buckets(&conn, from, to, |slot, id, counts| {
        if let Some(i) = by_id.get(&id).filter(|i| list[**i].visible) {
            let day = cursor.find(slot * SLOT_MS);
            by_day.entry((day, *i)).or_default().add(counts);
        }
    })?;
    for ((day, i), counts) in by_day {
        let combo = &list[i];
        let project = names.get(&combo.row.combo.project);
        let key = ExportKey {
            date: dates[day],
            provider: combo.provider,
            model: without_date(&combo.row.combo.model).to_string(),
            project: project.map(|(_, name)| name.clone()).unwrap_or_default(),
            project_key: project.map(|(key, _)| *key),
        };
        add_sums(out.entry(key).or_default(), &combo.sums(&counts));
    }
    Ok(out)
}
