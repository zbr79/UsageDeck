//! What the tooltip of the Usage page says and where it goes. It is drawn in the window itself.

use super::format::{count, percent, tokens};
use super::measure::text_width;
use super::view::{local, tool_value, weekday_name, Plot, Target, UsageView};
use super::UsagePage;
use crate::settings_dialog::layout::DipRect;
use usagedeck_core::usage::report::Metric;
use usagedeck_core::view::ProviderKind;

pub const PAD_X: f32 = 12.0;
pub const PAD_Y: f32 = 10.0;
pub const LINE_H: f32 = 18.0;
/// Space above and below the line over the total.
pub const TOTAL_GAP: f32 = 6.0;
pub const SIZE: f32 = 12.0;
const MIN_W: f32 = 196.0;
/// From the edge of the window, and from what it describes.
const MARGIN: f32 = 8.0;
const GAP: f32 = 10.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub tool: Option<ProviderKind>,
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tip {
    pub title: String,
    pub rows: Vec<Row>,
    pub total: Option<String>,
}

impl Tip {
    pub fn size(&self) -> (f32, f32) {
        let row_w = |r: &Row| {
            let square = if r.tool.is_some() { 18.0 } else { 0.0 };
            square + text_width(&r.label, SIZE, false) + 20.0 + text_width(&r.value, SIZE, false)
        };
        let widest = self
            .rows
            .iter()
            .map(row_w)
            .chain([text_width(&self.title, SIZE, true)])
            .fold(MIN_W - 2.0 * PAD_X, f32::max);
        let mut h = 2.0 * PAD_Y + LINE_H * (1 + self.rows.len()) as f32;
        if self.total.is_some() {
            h += 2.0 * TOTAL_GAP + LINE_H;
        }
        (widest.ceil() + 2.0 * PAD_X, h)
    }
}

/// What the pointer is on and what is said about it.
#[derive(Clone, Debug, PartialEq)]
pub struct Hover {
    pub target: Target,
    /// The lit column, cell or line, in page coordinates.
    pub mark: DipRect,
    /// The reading picked on a limit line, in page coordinates.
    pub dot: Option<(f32, f32)>,
    pub tip: Tip,
    /// Where the tooltip is, in window coordinates.
    pub tip_rect: DipRect,
}

fn row(label: &str, value: String) -> Row {
    Row {
        tool: None,
        label: label.to_string(),
        value,
    }
}

fn slot_tip(page: &UsagePage, index: usize) -> Option<Tip> {
    let metric = page.metric();
    let slot = page.report.as_deref()?.slots.get(index)?;
    // From the top of the column down, like the colours.
    let mut rows: Vec<Row> = slot
        .providers
        .iter()
        .rev()
        .map(|(p, sums)| Row {
            tool: Some(*p),
            label: p.display_name().to_string(),
            value: tool_value(sums, metric),
        })
        .collect();
    let total = (!rows.is_empty()).then(|| tool_value(&slot.total, metric));
    if rows.is_empty() {
        rows.push(row("Nothing used", String::new()));
    }
    Some(Tip {
        title: slot.long_label.clone(),
        rows,
        total,
    })
}

fn day_tip(page: &UsagePage, index: usize) -> Option<Tip> {
    let activity = &page.report.as_deref()?.activity;
    let day = activity.days.get(index)?;
    let known = activity.since.is_some_and(|since| day.date >= since);
    let mut rows = Vec::new();
    if !known {
        rows.push(row("Before the record starts", String::new()));
    } else if day.replies == 0 {
        rows.push(row("Nothing used", String::new()));
    } else {
        if page.metric() == Metric::Cost {
            let cost = if day.usd <= 0.0 && day.tokens > 0 {
                "No price yet".to_string()
            } else {
                super::format::money(day.usd)
            };
            rows.push(row("Cost", cost));
        }
        rows.push(row("Tokens", tokens(day.tokens)));
        rows.push(row("Replies", count(day.replies)));
    }
    Some(Tip {
        title: day.date.format("%a %-d %b %Y").to_string(),
        rows,
        total: None,
    })
}

fn hour_tip(page: &UsagePage, day: usize, hour: usize) -> Option<Tip> {
    let part = page.report.as_deref()?.activity.hours.get(day)?.get(hour)?;
    let mut rows = Vec::new();
    if part.tokens == 0 && part.usd <= 0.0 {
        rows.push(row("Nothing used", String::new()));
    } else {
        if page.metric() == Metric::Cost {
            rows.push(row("Cost", super::format::money(part.usd)));
        }
        rows.push(row("Tokens", tokens(part.tokens)));
    }
    Some(Tip {
        title: format!(
            "{}s, {hour:02}:00 to {:02}:00",
            weekday_name(day),
            (hour + 1) % 24
        ),
        rows,
        total: None,
    })
}

/// The reading nearest to the pointer, unless none is near it.
fn picked(plot: &Plot, x: f32) -> Option<(f32, i64, f64)> {
    let i = plot.points.partition_point(|p| p.0 < x);
    let near = [i.checked_sub(1), Some(i)]
        .into_iter()
        .flatten()
        .filter_map(|i| plot.points.get(i))
        .min_by(|a, b| (a.0 - x).abs().total_cmp(&(b.0 - x).abs()))?;
    ((near.0 - x).abs() <= 16.0).then_some(*near)
}

fn limit_hover(page: &UsagePage, view: &UsageView, index: usize, zone: DipRect, x: f32) -> Option<(Tip, DipRect, (f32, f32))> {
    let plot = view.plots.iter().find(|p| p.rect == zone)?;
    let (at, t, pct) = picked(plot, x)?;
    let limit = page.limits.as_ref()?.1.get(index)?;
    let y = plot.rect.y + plot.rect.h * (1.0 - (pct / 100.0).clamp(0.0, 1.0) as f32);
    let tip = Tip {
        title: local(t).format("%a %-d %b, %H:%M").to_string(),
        rows: vec![Row {
            tool: Some(limit.provider),
            label: format!("{} used", limit.window_label),
            value: percent(pct),
        }],
        total: None,
    };
    Some((
        tip,
        DipRect::new(at - 0.5, plot.rect.y, 1.0, plot.rect.h),
        (at, y),
    ))
}

/// What to show with the pointer at `(x, y)` of the window, scrolled by `scroll`.
pub fn hover_at(
    page: &UsagePage,
    view: &UsageView,
    (x, y): (f32, f32),
    scroll: f32,
    pane: DipRect,
    window: DipRect,
) -> Option<Hover> {
    if !pane.contains(x, y) {
        return None;
    }
    let zone = view.zone_at(x, y + scroll)?;
    let mut mark = zone.rect;
    let mut dot = None;
    let tip = match zone.target {
        Target::Slot(i) => slot_tip(page, i)?,
        Target::Day(i) => day_tip(page, i)?,
        Target::Hour(day, hour) => hour_tip(page, day, hour)?,
        Target::Limit(i) => {
            let (tip, line, at) = limit_hover(page, view, i, zone.rect, x)?;
            mark = line;
            dot = Some(at);
            tip
        }
    };
    let mut keep_free = mark.offset_y(-scroll);
    if dot.is_some() {
        // The pointer is somewhere near the reading, not on it.
        let (from, to) = (x.min(mark.x) - 6.0, x.max(mark.x) + 6.0);
        keep_free = DipRect::new(from, keep_free.y, to - from, keep_free.h);
    }
    let beside = matches!(zone.target, Target::Slot(_) | Target::Limit(_));
    Some(Hover {
        target: zone.target,
        mark,
        dot,
        tip_rect: place(keep_free, tip.size(), pane, window, beside),
        tip,
    })
}

/// Where a tooltip of `size` goes: next to `anchor` (`beside`) or above it, on the other side where
/// that has no room, inside `pane` if it fits there and always inside `window`. It never covers
/// the anchor, so it never lies under the pointer.
pub fn place(
    anchor: DipRect,
    (w, h): (f32, f32),
    pane: DipRect,
    window: DipRect,
    beside: bool,
) -> DipRect {
    let sides = |room: DipRect| {
        let (left, right) = (room.x + MARGIN, room.x + room.w - MARGIN);
        let (top, bottom) = (room.y + MARGIN, room.y + room.h - MARGIN);
        let x = (anchor.x + anchor.w / 2.0 - w / 2.0).min(right - w).max(left);
        let y = anchor.y.min(bottom - h).max(top);
        let next = [
            DipRect::new(anchor.x + anchor.w + GAP, y, w, h),
            DipRect::new(anchor.x - GAP - w, y, w, h),
        ];
        let over = [
            DipRect::new(x, anchor.y - GAP - h, w, h),
            DipRect::new(x, anchor.y + anchor.h + GAP, w, h),
        ];
        let order = if beside {
            [next[0], next[1], over[0], over[1]]
        } else {
            [over[0], over[1], next[0], next[1]]
        };
        order.into_iter().find(|r| {
            r.x >= left && r.x + w <= right && r.y >= top && r.y + h <= bottom
        })
    };
    sides(pane).or_else(|| sides(window)).unwrap_or_else(|| {
        // Less room than any window has: at least all of it stays in sight.
        DipRect::new(
            (anchor.x + anchor.w + GAP).min(window.x + window.w - w).max(window.x),
            anchor.y.min(window.y + window.h - h).max(window.y),
            w,
            h,
        )
    })
}
