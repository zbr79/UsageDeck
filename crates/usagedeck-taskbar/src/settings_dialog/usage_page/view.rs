//! Where everything on the Usage page goes, in the page's own coordinates (DIP, not scrolled).
//!
//! No drawing and no system calls, so the tests can look at every size and every kind of data.
//! Edges of shapes are placed on whole device pixels here; the painter only has to keep them there.

use super::format::{
    axis, axis_label, count, counted, money, money_short, percent, share, tokens, value,
};
use super::measure::{line_count, text_width};
use super::{Tab, Table, UsageAction, UsagePage};
use crate::settings_dialog::layout::{
    Action, ButtonStyle, ContentItem, DipRect, HitRegion, SegOption, CONTENT_PAD_BOTTOM_DIP,
    CONTENT_PAD_TOP_DIP,
};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Timelike};
use usagedeck_core::usage::limits::LimitHistory;
use usagedeck_core::usage::report::{
    Activity, Highlight, Metric, Range, Slot, SourceState, SourceStatus, Sums, UsageReport,
};
use usagedeck_core::view::ProviderKind;

/// Space between the lines of a card and its edge.
const PAD: f32 = 16.0;
const CARD_GAP: f32 = 12.0;
const PLOT_H: f32 = 168.0;
const LIMIT_PLOT_H: f32 = 88.0;
const TOOL_ROW_H: f32 = 30.0;
const TABLE_ROW_H: f32 = 34.0;
/// Rows of the breakdown before "Show N more".
pub const FEW_ROWS: usize = 7;
const SOURCE_LINE_H: f32 = 18.0;

pub const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ink {
    Text,
    Secondary,
    Muted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub size: f32,
    pub bold: bool,
    pub ink: Ink,
    pub align: Align,
    /// Height of a line when the text wraps; one line with an ellipsis otherwise.
    pub wrap: Option<f32>,
}

const fn style(size: f32, bold: bool, ink: Ink) -> Style {
    Style {
        size,
        bold,
        ink,
        align: Align::Left,
        wrap: None,
    }
}

const BODY: Style = style(14.0, false, Ink::Text);
const HEADING: Style = style(14.0, true, Ink::Text);
const SMALL: Style = style(12.0, false, Ink::Muted);
const AXIS: Style = style(11.0, false, Ink::Muted);

impl Style {
    const fn right(mut self) -> Self {
        self.align = Align::Right;
        self
    }
    const fn center(mut self) -> Self {
        self.align = Align::Center;
        self
    }
    const fn ink(mut self, ink: Ink) -> Self {
        self.ink = ink;
        self
    }
    const fn wrapped(mut self, line_h: f32) -> Self {
        self.wrap = Some(line_h);
        self
    }
    fn width(&self, text: &str) -> f32 {
        // A little more than measured, so that rounding never costs the last letter.
        text_width(text, self.size, self.bold).ceil() + 1.0
    }
}

/// What a shape is filled with; the painter knows the colours of the theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill {
    /// The thin line between rows.
    Rule,
    Grid,
    Track,
    Skeleton,
    Accent,
    Tool(ProviderKind),
    /// Kind of token, in the order of the bar; past the ramp: what a tool reported as one sum.
    Part(usize),
    /// 0 is nothing, 4 is the most.
    Heat(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Card,
    /// A small label with a border, such as "Sample data".
    Badge,
    Rect(Fill, f32),
    /// Rounded at the top only: the end of a column.
    Top(Fill, f32),
    /// The square of a hidden tool: only its outline.
    Hollow(Fill, f32),
    Triangle {
        up: bool,
    },
    Text(String, Style),
    /// Lights up while the pointer is on this action.
    Hover(UsageAction),
    /// Where the column under the pointer is lit, below the columns themselves.
    ColumnLight,
    /// Index into [`UsageView::plots`].
    Plot(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub rect: DipRect,
    pub shape: Shape,
    pub alpha: f32,
}

/// What the pointer can be on to see more about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Column of the chart.
    Slot(usize),
    /// Day of the calendar.
    Day(usize),
    /// Weekday and hour.
    Hour(usize, usize),
    /// Card on the Limits tab.
    Limit(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Zone {
    pub rect: DipRect,
    pub target: Target,
}

/// One limit over time.
#[derive(Clone, Debug, PartialEq)]
pub struct Plot {
    pub rect: DipRect,
    pub tool: ProviderKind,
    /// One line per window of the limit, left to right.
    pub lines: Vec<Vec<(f32, f32)>>,
    /// Even pace from each reset to the next.
    pub pace: Vec<((f32, f32), (f32, f32))>,
    pub dot: Option<(f32, f32)>,
    /// What the pointer can pick: x, time and percent.
    pub points: Vec<(f32, i64, f64)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsageView {
    pub height: f32,
    pub items: Vec<Item>,
    /// Buttons and choices that look and work like everywhere else in the window.
    pub controls: Vec<ContentItem>,
    pub hits: Vec<HitRegion>,
    pub zones: Vec<Zone>,
    pub plots: Vec<Plot>,
}

impl UsageView {
    pub fn zone_at(&self, x: f32, y: f32) -> Option<Zone> {
        self.zones.iter().copied().find(|z| {
            x >= z.rect.x && x < z.rect.x + z.rect.w && y >= z.rect.y && y < z.rect.y + z.rect.h
        })
    }
}

/// The room of the page and the size of a device pixel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Room {
    pub x: f32,
    pub w: f32,
    /// Device pixels per DIP.
    pub scale: f32,
}

pub fn build(page: &UsagePage, room: Room) -> UsageView {
    let mut b = Builder {
        x: room.x,
        w: room.w,
        y: CONTENT_PAD_TOP_DIP,
        scale: room.scale.max(0.5),
        view: UsageView::default(),
    };
    b.header(page);
    if page.tab == Tab::Limits {
        b.limits_tab(page);
    } else {
        b.usage_tab(page);
    }
    b.view.height = b.y + CONTENT_PAD_BOTTOM_DIP - CARD_GAP;
    b.view
}

struct Builder {
    x: f32,
    w: f32,
    y: f32,
    scale: f32,
    view: UsageView,
}

impl Builder {
    fn px(&self, v: f32) -> f32 {
        (v * self.scale).round() / self.scale
    }

    fn snap(&self, r: DipRect) -> DipRect {
        let (x, y) = (self.px(r.x), self.px(r.y));
        DipRect::new(x, y, self.px(r.x + r.w) - x, self.px(r.y + r.h) - y)
    }

    fn put(&mut self, rect: DipRect, shape: Shape, alpha: f32) {
        self.view.items.push(Item { rect, shape, alpha });
    }

    fn fill(&mut self, rect: DipRect, fill: Fill, radius: f32) {
        let rect = self.snap(rect);
        self.put(rect, Shape::Rect(fill, radius), 1.0);
    }

    fn text(&mut self, rect: DipRect, text: impl Into<String>, style: Style) {
        self.put(rect, Shape::Text(text.into(), style), 1.0);
    }

    /// Wrapped text at `y`; returns its height.
    fn paragraph(&mut self, x: f32, y: f32, w: f32, text: &str, style: Style, line_h: f32) -> f32 {
        let lines = line_count(text, style.size, style.bold, w - 2.0);
        let h = lines as f32 * line_h;
        self.text(DipRect::new(x, y, w, h), text, style.wrapped(line_h));
        h
    }

    /// A thin line, one device pixel up to 175 %.
    fn rule(&mut self, x: f32, y: f32, w: f32, fill: Fill) {
        let h = self.scale.floor().max(1.0) / self.scale;
        let rect = self.snap(DipRect::new(x, y, w, 0.0));
        self.put(DipRect::new(rect.x, rect.y, rect.w, h), Shape::Rect(fill, 0.0), 1.0);
    }

    fn swatch(&mut self, x: f32, middle: f32, fill: Fill) {
        self.fill(DipRect::new(x, middle - 5.0, 10.0, 10.0), fill, 3.0);
    }

    fn hit(&mut self, rect: DipRect, action: UsageAction) {
        self.view.hits.push(HitRegion {
            rect,
            action: Action::Usage(action),
            enabled: true,
        });
    }

    /// Start a card at `self.y`. Its height is known at [`Builder::end_card`].
    fn start_card(&mut self) -> usize {
        self.y = self.px(self.y);
        let rect = self.snap(DipRect::new(self.x, self.y, self.w, 0.0));
        self.put(rect, Shape::Card, 1.0);
        self.y += PAD;
        self.view.items.len() - 1
    }

    fn end_card(&mut self, card: usize) {
        let bottom = self.px(self.y + PAD);
        let rect = &mut self.view.items[card].rect;
        rect.h = bottom - rect.y;
        self.y = bottom + CARD_GAP;
    }

    /// Left edge and width inside a card.
    fn inner(&self) -> (f32, f32) {
        (self.x + PAD, self.w - 2.0 * PAD)
    }

    // ---- top of the page ----------------------------------------------------------------------

    fn header(&mut self, page: &UsagePage) {
        const EXPORT: &str = "Export…";
        let button_w = text_width(EXPORT, 13.0, true).ceil() + 28.0;
        let title = style(26.0, true, Ink::Text);
        let title_w = title.width("Usage");
        self.text(
            DipRect::new(self.x, self.y - 2.0, title_w, 32.0),
            "Usage",
            title,
        );
        if page.is_demo() {
            let badge = style(11.0, true, Ink::Muted).center();
            let w = badge.width("Sample data") + 14.0;
            let rect = self.snap(DipRect::new(self.x + title_w + 10.0, self.y + 5.0, w, 20.0));
            self.put(rect, Shape::Badge, 1.0);
            self.text(rect, "Sample data", badge);
        }

        let about = match page.tab {
            Tab::Tokens => {
                "What your AI tools used on this PC. Tokens include what was read from a cache."
            }
            Tab::Cost | Tab::Limits => {
                "What your AI tools used on this PC. Dollars are an estimate at API prices, not \
                 your bill."
            }
        };
        let beside = self.w - button_w - 16.0;
        let fits = SMALL.width(about) <= beside;
        let about_h = if fits {
            self.text(
                DipRect::new(self.x, self.y + 30.0, beside, 18.0),
                about,
                SMALL,
            );
            18.0
        } else {
            self.paragraph(self.x, self.y + 32.0, self.w, about, SMALL, 16.0) + 2.0
        };
        let button_y = self.y + if fits { 8.0 } else { -2.0 };
        let button = DipRect::new(self.x + self.w - button_w, button_y, button_w, 32.0);
        self.view.controls.push(ContentItem::Button {
            rect: button,
            label: EXPORT.to_string(),
            style: ButtonStyle::Secondary,
            disabled: page.is_exporting(),
            action: Action::Usage(UsageAction::Export),
        });
        self.y += 30.0 + about_h + 16.0;

        let ranges: Vec<_> = Range::ALL
            .iter()
            .map(|r| (r.label(), page.range == *r, UsageAction::SetRange(*r)))
            .collect();
        let tabs: Vec<_> = Tab::ALL
            .iter()
            .map(|t| (t.label(), page.tab == *t, UsageAction::SetTab(*t)))
            .collect();
        let (ranges_w, tabs_w) = (choice_width(&ranges, 24.0), choice_width(&tabs, 24.0));
        if ranges_w + 16.0 + tabs_w <= self.w {
            self.choice(self.x, self.y, 24.0, &ranges);
            self.choice(self.x + self.w - tabs_w, self.y, 24.0, &tabs);
        } else {
            let room = (self.w - choice_width(&ranges, 0.0)) / ranges.len() as f32;
            self.choice(self.x, self.y, room.clamp(8.0, 24.0), &ranges);
            self.y += 34.0 + 8.0;
            self.choice(self.x, self.y, 24.0, &tabs);
        }
        self.y += 34.0 + CARD_GAP;
        // Added last, so Tab goes through the page's own choices first.
        self.view.hits.push(HitRegion {
            rect: button,
            action: Action::Usage(UsageAction::Export),
            enabled: !page.is_exporting(),
        });
    }

    /// A row of choices of which one is on, in the look of the window's other ones. `pad` is the
    /// space around each label.
    fn choice(&mut self, x: f32, y: f32, pad: f32, options: &[(&'static str, bool, UsageAction)]) {
        let w = choice_width(options, pad);
        let track = self.snap(DipRect::new(x, y, w, 34.0));
        let mut at = track.x + 3.0;
        let mut out = Vec::with_capacity(options.len());
        for (label, selected, action) in options {
            let w = option_width(label) + pad;
            let rect = DipRect::new(at, track.y + 3.0, w, 28.0);
            self.hit(rect, action.clone());
            out.push(SegOption {
                rect: self.snap(rect),
                label,
                selected: *selected,
                action: Action::Usage(action.clone()),
            });
            at += w;
        }
        self.view.controls.push(ContentItem::SegmentedControl {
            track,
            options: out,
        });
    }

    // ---- states without numbers ---------------------------------------------------------------

    fn notice(&mut self, text: &str, progress: Option<f32>) {
        let card = self.start_card();
        self.y -= 4.0;
        let (x, w) = self.inner();
        self.y += self.paragraph(x, self.y, w, text, SMALL.ink(Ink::Secondary), 16.0);
        if let Some(done) = progress {
            self.y += 8.0;
            self.fill(DipRect::new(x, self.y, w, 4.0), Fill::Track, 2.0);
            if done > 0.0 {
                let w = (w * done.min(1.0)).max(4.0);
                self.fill(DipRect::new(x, self.y, w, 4.0), Fill::Accent, 2.0);
            }
            self.y += 4.0;
        }
        self.y -= 4.0;
        self.end_card(card);
    }

    fn message(&mut self, title: &str, text: &str) {
        let card = self.start_card();
        let (x, w) = self.inner();
        self.text(DipRect::new(x, self.y, w, 20.0), title, HEADING);
        self.y += 26.0;
        self.y += self.paragraph(x, self.y, w, text, SMALL, SOURCE_LINE_H);
        self.end_card(card);
    }

    /// Grey blocks where the numbers will be, on the very first load.
    fn skeleton(&mut self) {
        let card = self.start_card();
        let (x, w) = self.inner();
        self.fill(DipRect::new(x, self.y + 2.0, 130.0, 12.0), Fill::Skeleton, 4.0);
        self.fill(DipRect::new(x, self.y + 24.0, 170.0, 28.0), Fill::Skeleton, 6.0);
        self.y += 72.0;
        let n = 12;
        let step = w / n as f32;
        for i in 0..n {
            let h = [60.0, 92.0, 74.0, 110.0, 40.0, 128.0][i % 6];
            let rect = DipRect::new(x + i as f32 * step, self.y + PLOT_H - h, step * 0.66, h);
            self.fill(rect, Fill::Skeleton, 4.0);
        }
        self.y += PLOT_H + 20.0;
        for i in 0..4 {
            let y = self.y + i as f32 * TOOL_ROW_H;
            self.fill(DipRect::new(x, y + 9.0, w, 12.0), Fill::Skeleton, 4.0);
        }
        self.y += 4.0 * TOOL_ROW_H;
        self.end_card(card);
    }

    // ---- Cost and Tokens ----------------------------------------------------------------------

    fn usage_tab(&mut self, page: &UsagePage) {
        let Some(report) = page.report.as_deref() else {
            if page.failed {
                self.message(
                    "The usage record could not be read",
                    "Nothing is lost: your tools' logs are still there. UsageDeck sets a damaged \
                     record aside and reads the logs again. This page looks again every minute.",
                );
            } else {
                self.skeleton();
            }
            return;
        };
        let metric = page.metric();
        if page.failed {
            let at = local(report.now_ms).format("%H:%M");
            self.notice(
                &format!("The usage record could not be read. These numbers are from {at}."),
                None,
            );
        }
        if report.first_read {
            let (text, done) = first_read_text(&report.sources);
            self.notice(&text, done);
        }
        if report.providers.is_empty() && report.activity.active_days == 0 {
            if !report.first_read {
                self.message("Nothing to show yet", &nothing_text(&report.sources));
            }
            self.sources(page, report);
            return;
        }

        self.hero(page, report, metric);
        if report.total.replies > 0 {
            self.tiles(&page.tiles(report, metric));
            self.parts(&report.total, metric);
            self.breakdown(page, report, metric);
        }
        self.calendar(&report.activity, metric);
        // One day says nothing about the days of a week.
        if report.range != Range::Day && report.total.replies > 0 {
            self.week(&report.activity, metric);
        }
        self.sources(page, report);
    }

    fn hero(&mut self, page: &UsagePage, report: &UsageReport, metric: Metric) {
        let card = self.start_card();
        let (x, w) = self.inner();
        let total = &report.total;
        let span = span_text(report.range);
        let caption = match metric {
            Metric::Cost => format!("Estimated cost, last {span}"),
            Metric::Tokens => format!("Tokens, last {span}"),
        };
        self.text(DipRect::new(x, self.y, w, 16.0), caption, SMALL);
        let unpriced = metric == Metric::Cost && total.usd <= 0.0 && total.unpriced_tokens > 0;
        let big = style(36.0, true, Ink::Text);
        let text = if unpriced {
            "No price yet".to_string()
        } else {
            value(metric, total.value(metric))
        };
        let big_w = big.width(&text);
        self.text(DipRect::new(x, self.y + 16.0, big_w, 42.0), text, big);

        // Change and counts sit at the right of the total, or below it where that is too narrow.
        let change = report
            .previous
            .as_ref()
            .and_then(|before| change(total.value(metric), before.value(metric)));
        let against = match change {
            Some(Change::Same) => format!("about the same as the {} before", before_text(report.range)),
            _ => format!("against the {} before", before_text(report.range)),
        };
        let counts = match total.sessions {
            0 => counted(total.replies, "reply", "replies"),
            n => format!(
                "{} in {}",
                counted(total.replies, "reply", "replies"),
                counted(n, "session", "sessions")
            ),
        };
        let pct = style(13.0, false, Ink::Text);
        let pct_text = match change {
            Some(Change::Moved(by)) => percent(by.abs()),
            _ => String::new(),
        };
        let against_w = SMALL.width(&against);
        let change_w = match change {
            Some(Change::Moved(_)) => 16.0 + pct.width(&pct_text) + 4.0 + against_w,
            Some(Change::Same) => against_w,
            None => 0.0,
        };
        let beside = big_w + 20.0 + change_w.max(SMALL.width(&counts)) <= w;
        let mut y = if beside {
            self.y + 58.0 - 38.0
        } else {
            self.y + 62.0
        };
        if let Some(moved) = change {
            let mut at = if beside { x + w - change_w } else { x };
            if let Change::Moved(by) = moved {
                self.put(
                    DipRect::new(at, y + 5.5, 11.0, 9.0),
                    Shape::Triangle { up: by > 0.0 },
                    1.0,
                );
                at += 16.0;
                let pct_w = pct.width(&pct_text);
                self.text(DipRect::new(at, y, pct_w, 20.0), pct_text, pct);
                at += pct_w + 4.0;
            }
            self.text(DipRect::new(at, y + 1.0, against_w, 20.0), against, SMALL);
        }
        if beside {
            self.text(DipRect::new(x, y + 22.0, w, 16.0), counts, SMALL.right());
            self.y += 58.0;
        } else {
            if change.is_some() {
                y += 22.0;
            }
            self.text(DipRect::new(x, y, w, 16.0), counts, SMALL);
            self.y = y + 16.0;
        }
        if metric == Metric::Cost && total.unpriced_tokens > 0 {
            let text = format!(
                "{} tokens have no price yet and are not in the total",
                tokens(total.unpriced_tokens)
            );
            self.y += 4.0;
            self.y += self.paragraph(x, self.y, w, &text, SMALL, 16.0);
        }

        self.y += 14.0;
        if total.replies > 0 {
            self.chart(&report.slots, metric, x, w);
        } else {
            let text = if report.providers.iter().any(|p| p.hidden) {
                "Every tool with usage in this time is hidden."
            } else {
                "No tool was used in this time."
            };
            self.text(DipRect::new(x, self.y + 20.0, w, 20.0), text, SMALL);
            self.y += 48.0;
        }
        if !report.providers.is_empty() {
            self.y += 10.0;
            self.rule(x, self.y, w, Fill::Rule);
            self.y += 7.0;
            self.tools(page, report, metric, x, w);
        }
        self.end_card(card);
    }

    fn chart(&mut self, slots: &[Slot], metric: Metric, x: f32, w: f32) {
        let s = self.scale;
        let max = slots
            .iter()
            .map(|s| s.total.value(metric))
            .fold(0.0, f64::max);
        let lines = axis(max, metric);
        let top = lines[lines.len() - 1].max(f64::MIN_POSITIVE);
        let labels: Vec<String> = lines.iter().map(|v| axis_label(*v, metric)).collect();
        let left = labels
            .iter()
            .map(|l| AXIS.width(l) + 7.0)
            .fold(30.0, f32::max);
        let plot = self.snap(DipRect::new(x + left, self.y + 8.0, w - left, PLOT_H));
        let base = plot.y + plot.h;
        let height_px = (plot.h * s).round();
        for (v, label) in lines.iter().zip(labels) {
            let y = base - ((v / top) as f32 * height_px).round() / s;
            self.rule(plot.x, y, plot.w, Fill::Grid);
            self.text(
                DipRect::new(x, y - 8.0, left - 7.0, 16.0),
                label,
                AXIS.right(),
            );
        }
        self.put(plot, Shape::ColumnLight, 1.0);

        let n = slots.len().max(1);
        let step = plot.w / n as f32;
        let bar_px = ((step * 0.66).min(40.0) * s).round().max(1.0);
        for (i, slot) in slots.iter().enumerate() {
            let from = self.px(plot.x + i as f32 * step);
            let to = self.px(plot.x + (i + 1) as f32 * step);
            self.view.zones.push(Zone {
                rect: DipRect::new(from, plot.y, to - from, plot.h),
                target: Target::Slot(i),
            });
            let total = slot.total.value(metric);
            if total <= 0.0 {
                continue;
            }
            let parts: Vec<(ProviderKind, f64)> = slot
                .providers
                .iter()
                .map(|(p, sums)| (*p, sums.value(metric)))
                .filter(|(_, v)| *v > 0.0)
                .collect();
            let total_px = ((total / top) as f32 * height_px).round().max(1.0) as u32;
            let gap_px = (2.0 * s).round() as u32;
            let values: Vec<f64> = parts.iter().map(|p| p.1).collect();
            let middle = plot.x + (i as f32 + 0.5) * step;
            let bar_x = ((middle * s) - bar_px / 2.0).round() / s;
            let stack = stack(&values, total_px, gap_px);
            let last = stack.iter().rposition(|part| part.1 > 0);
            for (j, ((tool, _), (from, h))) in parts.iter().zip(&stack).enumerate() {
                if *h == 0 {
                    continue;
                }
                let h = *h as f32 / s;
                let rect = DipRect::new(bar_x, base - *from as f32 / s - h, bar_px / s, h);
                let shape = if Some(j) == last {
                    Shape::Top(Fill::Tool(*tool), h.min(4.0).min(rect.w / 2.0))
                } else {
                    Shape::Rect(Fill::Tool(*tool), 0.0)
                };
                self.put(rect, shape, 1.0);
            }
        }

        // As many labels as fit well, spread evenly.
        let widest = slots
            .iter()
            .map(|s| AXIS.width(&s.label))
            .fold(1.0, f32::max);
        let fitting = ((plot.w / (widest + 22.0)) as usize).clamp(1, 7);
        let every = if n <= fitting {
            1
        } else {
            n.div_ceil(fitting.min(6))
        };
        for (i, slot) in slots.iter().enumerate().skip(every / 2).step_by(every) {
            let middle = plot.x + (i as f32 + 0.5) * step;
            let x = (middle - widest / 2.0).clamp(plot.x - left, plot.x + plot.w - widest);
            self.text(
                DipRect::new(x, base + 4.0, widest, 15.0),
                slot.label.as_str(),
                AXIS.center(),
            );
        }
        self.y = base + 20.0;
    }

    /// Legend and breakdown in one: a row per tool, and a click hides it.
    fn tools(&mut self, page: &UsagePage, report: &UsageReport, metric: Metric, x: f32, w: f32) {
        const NAME_W: f32 = 108.0;
        const SHARE_W: f32 = 50.0;
        const GAP: f32 = 10.0;
        let total = report.total.value(metric);
        let rows: Vec<_> = report
            .providers
            .iter()
            .map(|p| {
                let v = p.sums.value(metric);
                let unpriced = metric == Metric::Cost && v <= 0.0 && p.sums.unpriced_tokens > 0;
                let text = if unpriced {
                    "No price yet".to_string()
                } else {
                    value(metric, v)
                };
                let sessions = match p.sums.sessions {
                    0 => String::new(),
                    n => counted(n, "session", "sessions"),
                };
                (p, v, unpriced, text, sessions, page.is_hidden(p.provider))
            })
            .collect();
        let max = rows
            .iter()
            .filter(|r| !r.5)
            .map(|r| r.1)
            .fold(0.0, f64::max);
        let value_w = rows
            .iter()
            .map(|r| {
                if r.2 {
                    SMALL.width(&r.3)
                } else {
                    BODY.width(&r.3)
                }
            })
            .fold(74.0, f32::max);
        let sessions_w = rows
            .iter()
            .map(|r| SMALL.width(&r.4))
            .fold(82.0, f32::max);
        // The bar goes first when it gets too narrow to compare, then the sessions.
        let fixed = 12.0 + GAP + NAME_W + GAP + value_w + GAP + SHARE_W;
        let with_sessions = fixed + sessions_w + GAP <= w;
        let used = fixed + if with_sessions { sessions_w + GAP } else { 0.0 };
        let bar_w = w - used - GAP;
        let name_w = if bar_w >= 60.0 {
            NAME_W
        } else {
            NAME_W + (w - used)
        };

        for (p, v, unpriced, text, sessions, hidden) in rows {
            let row = DipRect::new(x, self.y, w, TOOL_ROW_H);
            let alpha = if hidden { 0.45 } else { 1.0 };
            let first = self.view.items.len();
            let middle = row.y + TOOL_ROW_H / 2.0;
            let light = self.snap(DipRect::new(x - 8.0, row.y, w + 16.0, TOOL_ROW_H));
            self.put(light, Shape::Hover(UsageAction::ToggleTool(p.provider)), 1.0);
            let square = self.snap(DipRect::new(x, middle - 5.0, 10.0, 10.0));
            let fill = Fill::Tool(p.provider);
            let shape = if hidden {
                Shape::Hollow(fill, 3.0)
            } else {
                Shape::Rect(fill, 3.0)
            };
            self.put(square, shape, 1.0);
            self.text(
                DipRect::new(x + 22.0, row.y, name_w, TOOL_ROW_H),
                p.provider.display_name(),
                BODY,
            );
            if bar_w >= 60.0 {
                let track = DipRect::new(x + 22.0 + NAME_W + GAP, middle - 3.0, bar_w, 6.0);
                self.fill(track, Fill::Track, 3.0);
                if v > 0.0 && max > 0.0 && !hidden {
                    let w = (bar_w * (v / max) as f32).clamp(6.0, bar_w);
                    self.fill(DipRect::new(track.x, track.y, w, 6.0), fill, 3.0);
                }
            }
            let right = x + w;
            let share_text = if hidden {
                "Hidden".to_string()
            } else {
                share(v, total)
            };
            self.text(
                DipRect::new(right - SHARE_W, row.y, SHARE_W, TOOL_ROW_H),
                share_text,
                SMALL.right(),
            );
            let value_x = right - SHARE_W - GAP - value_w;
            self.text(
                DipRect::new(value_x, row.y, value_w, TOOL_ROW_H),
                text,
                if unpriced { SMALL } else { BODY }.right(),
            );
            if with_sessions {
                self.text(
                    DipRect::new(value_x - GAP - sessions_w, row.y, sessions_w, TOOL_ROW_H),
                    sessions,
                    SMALL.right(),
                );
            }
            for item in &mut self.view.items[first + 1..] {
                item.alpha = alpha;
            }
            self.hit(light, UsageAction::ToggleTool(p.provider));
            self.y += TOOL_ROW_H;
        }
    }

    fn tiles(&mut self, tiles: &[Highlight]) {
        const PAD_X: f32 = 14.0;
        if tiles.is_empty() {
            return;
        }
        let number = style(20.0, true, Ink::Text);
        let widest = tiles
            .iter()
            .map(|t| {
                number
                    .width(&t.value)
                    .max(SMALL.width(&t.label))
                    .max(SMALL.width(&t.note))
            })
            .fold(0.0, f32::max);
        let width_of = |n: usize| (self.w - CARD_GAP * (n - 1) as f32) / n as f32;
        let per_row = [tiles.len(), 2]
            .into_iter()
            .find(|n| *n <= tiles.len() && width_of(*n) >= widest + 2.0 * PAD_X)
            .unwrap_or(1);
        let tile_w = width_of(per_row);
        for row in tiles.chunks(per_row) {
            self.y = self.px(self.y);
            for (i, tile) in row.iter().enumerate() {
                let x = self.x + i as f32 * (tile_w + CARD_GAP);
                let rect = self.snap(DipRect::new(x, self.y, tile_w, 92.0));
                self.put(rect, Shape::Card, 1.0);
                let (x, w) = (x + PAD_X, tile_w - 2.0 * PAD_X);
                self.text(DipRect::new(x, self.y + 12.0, w, 20.0), &*tile.label, SMALL);
                self.text(DipRect::new(x, self.y + 32.0, w, 28.0), &*tile.value, number);
                self.text(DipRect::new(x, self.y + 60.0, w, 20.0), &*tile.note, SMALL);
            }
            self.y += 92.0 + CARD_GAP;
        }
    }

    fn parts(&mut self, total: &Sums, metric: Metric) {
        let t = &total.tokens;
        let p = &total.parts;
        let mut parts = vec![
            ("Input", p.input, t.input),
            ("Cache read", p.cache_read, t.cache_read),
            ("Cache write", p.cache_write, t.cache_write_5m + t.cache_write_1h),
            ("Output", p.output, t.output),
        ];
        // Less than half a cent is a rounding leftover, not something a tool reported.
        if metric == Metric::Cost && p.unsplit >= 0.005 {
            parts.push(("Reported by the tool", p.unsplit, 0));
        }
        let amount = |part: &(&str, f64, u64)| match metric {
            Metric::Cost => part.1,
            Metric::Tokens => part.2 as f64,
        };
        let sum: f64 = parts.iter().map(amount).sum();
        if sum <= 0.0 {
            return;
        }
        let card = self.start_card();
        let (x, w) = self.inner();
        let title = match metric {
            Metric::Cost => "What it was spent on",
            Metric::Tokens => "What kind of tokens",
        };
        self.text(DipRect::new(x, self.y, w, 20.0), title, HEADING);
        self.y += 34.0;

        let shown: Vec<usize> = (0..parts.len()).filter(|i| amount(&parts[*i]) > 0.0).collect();
        let values: Vec<f64> = shown.iter().map(|i| amount(&parts[*i])).collect();
        let bar = self.snap(DipRect::new(x, self.y, w, 12.0));
        let gap = (2.0 * self.scale).round() as u32;
        let widths = spread(&values, (bar.w * self.scale).round() as u32, gap, 3);
        for (i, (from, part_w)) in shown.iter().zip(widths) {
            let rect = DipRect::new(
                bar.x + from as f32 / self.scale,
                bar.y,
                part_w as f32 / self.scale,
                bar.h,
            );
            let radius = (rect.w / 2.0).min(3.0);
            self.put(rect, Shape::Rect(Fill::Part(*i), radius), 1.0);
        }
        self.y += 22.0;

        let number = style(15.0, true, Ink::Text);
        let cells: Vec<(String, String)> = parts
            .iter()
            .map(|part| match metric {
                Metric::Cost if part.0 == "Reported by the tool" => {
                    (money(part.1), "not split up".to_string())
                }
                Metric::Cost => (money(part.1), format!("{} tokens", tokens(part.2))),
                Metric::Tokens => {
                    let of_all = share(part.2 as f64, sum);
                    let of_all = if of_all.is_empty() { "0%".into() } else { of_all };
                    (tokens(part.2), format!("{of_all} of all tokens"))
                }
            })
            .collect();
        let widest = parts
            .iter()
            .zip(&cells)
            .map(|(part, (big, small))| {
                (SMALL.width(part.0) + 17.0)
                    .max(number.width(big))
                    .max(SMALL.width(small))
            })
            .fold(0.0, f32::max);
        let per_row = [4, 2]
            .into_iter()
            .find(|n| (w + CARD_GAP) / *n as f32 - CARD_GAP >= widest)
            .unwrap_or(1);
        let step = (w + CARD_GAP) / per_row as f32;
        let row_h = 56.0;
        for (i, (part, (big, small))) in parts.iter().zip(cells).enumerate() {
            let cx = x + (i % per_row) as f32 * step;
            let cw = step - CARD_GAP;
            let y = self.y + (i / per_row) as f32 * (row_h + 10.0);
            self.swatch(cx, y + 8.0, Fill::Part(i));
            self.text(DipRect::new(cx + 17.0, y, cw - 17.0, 16.0), part.0, SMALL);
            self.text(DipRect::new(cx, y + 17.0, cw, 20.0), big, number);
            self.text(DipRect::new(cx, y + 38.0, cw, 18.0), small, SMALL);
        }
        let rows = parts.len().div_ceil(per_row);
        self.y += rows as f32 * (row_h + 10.0) - 10.0;
        self.end_card(card);
    }

    fn breakdown(&mut self, page: &UsagePage, report: &UsageReport, metric: Metric) {
        let rows = table_rows(page.table, report, metric);
        let card = self.start_card();
        let (x, w) = self.inner();
        let slot_name = match report.range {
            Range::Day => "Hour",
            Range::Year => "Week",
            _ => "Day",
        };
        let options: Vec<_> = [
            ("Model", Table::Model),
            ("Project", Table::Project),
            (slot_name, Table::Day),
        ]
        .into_iter()
        .map(|(label, t)| (label, page.table == t, UsageAction::SetTable(t)))
        .collect();
        let choice_w = choice_width(&options, 24.0);
        let title_w = HEADING.width("Breakdown");
        self.text(DipRect::new(x, self.y, title_w, 34.0), "Breakdown", HEADING);
        if title_w + 12.0 + choice_w <= w {
            self.choice(x + w - choice_w, self.y, 24.0, &options);
        } else {
            self.y += 34.0;
            self.choice(x, self.y, 24.0, &options);
        }
        self.y += 34.0 + 8.0;

        let first = match page.table {
            Table::Model => "Model",
            Table::Project => "Project",
            Table::Day => slot_name,
        };
        // From the right: the value, its share, and one more number, as far as the names have room.
        let (last_name, middle_name) = match metric {
            Metric::Cost => ("Cost", "Tokens"),
            Metric::Tokens => ("Tokens", "Output"),
        };
        const NAME_MIN: f32 = 128.0;
        let last_w = rows
            .iter()
            .map(|r| r.value_width())
            .fold(SMALL.width(last_name), f32::max)
            .max((w * 0.266).min(166.0).min(w - NAME_MIN));
        let middle_w = rows
            .iter()
            .map(|r| BODY.width(&r.middle))
            .fold(SMALL.width(middle_name), f32::max)
            + 14.0;
        let share_w = 76.0f32.min(w * 0.13).max(48.0);
        let show_middle = w - last_w - middle_w >= NAME_MIN;
        let show_share = show_middle && w - last_w - middle_w - share_w >= NAME_MIN;
        let share_right = x + w - last_w;
        let middle_right = share_right - if show_share { share_w } else { 0.0 };
        let names_right = middle_right - if show_middle { middle_w } else { 0.0 };
        let name_w = names_right - x - 8.0;

        let head = |b: &mut Self, right: f32, width: f32, text: &str| {
            b.text(
                DipRect::new(right - width, b.y, width, 26.0),
                text,
                SMALL.right(),
            );
        };
        self.text(DipRect::new(x, self.y, name_w, 26.0), first, SMALL);
        head(self, x + w, last_w, last_name);
        if show_share {
            head(self, share_right, share_w, "Share");
        }
        if show_middle {
            head(self, middle_right, middle_w, middle_name);
        }
        self.y += 26.0;

        let shown = if page.all_rows { rows.len() } else { FEW_ROWS };
        for row in rows.iter().take(shown) {
            self.rule(x, self.y, w, Fill::Rule);
            let y = self.y + 1.0;
            let h = TABLE_ROW_H - 1.0;
            let mut name_x = x;
            if let Some(tool) = row.tools.first().filter(|_| row.details.is_empty()) {
                self.swatch(x, y + h / 2.0, Fill::Tool(*tool));
                name_x += 19.0;
            }
            // More tools in the same project: their squares follow the name.
            let more = if row.details.is_empty() && !row.tools.is_empty() {
                &row.tools[1..]
            } else {
                &[]
            };
            let room = name_w - (name_x - x);
            let wanted = BODY.width(&row.name);
            let squares = more.len() as f32 * 13.0 + if more.is_empty() { 0.0 } else { 6.0 };
            let text_w = wanted.min(room - squares).max(20.0);
            self.text(DipRect::new(name_x, y, text_w, h), &*row.name, BODY);
            for (i, tool) in more.iter().enumerate() {
                let at = name_x + text_w + 8.0 + i as f32 * 13.0;
                self.swatch(at, y + h / 2.0, Fill::Tool(*tool));
            }
            self.text(
                DipRect::new(x + w - last_w, y, last_w, h),
                &*row.value,
                if row.unpriced { SMALL } else { BODY }.right(),
            );
            if show_share {
                self.text(
                    DipRect::new(share_right - share_w, y, share_w, h),
                    &*row.share,
                    SMALL.right(),
                );
            }
            if show_middle {
                self.text(
                    DipRect::new(middle_right - middle_w, y, middle_w, h),
                    &*row.middle,
                    BODY.ink(Ink::Secondary).right(),
                );
            }
            self.y += TABLE_ROW_H;
            if !row.details.is_empty() {
                self.y -= 6.0;
                self.y += self.details(&row.details, x, w) + 8.0;
            }
        }

        if rows.len() > FEW_ROWS {
            self.rule(x, self.y, w, Fill::Rule);
            let text = if page.all_rows {
                "Show fewer".to_string()
            } else {
                format!("Show {} more", count((rows.len() - FEW_ROWS) as u64))
            };
            let rect = DipRect::new(x, self.y + 1.0, w, TABLE_ROW_H - 1.0);
            let light = self.snap(DipRect::new(x - 8.0, rect.y, w + 16.0, rect.h));
            self.put(light, Shape::Hover(UsageAction::ToggleRows), 1.0);
            self.text(rect, text, SMALL);
            self.hit(light, UsageAction::ToggleRows);
            // The row has its own space around the text.
            self.y += TABLE_ROW_H - 8.0;
        }
        self.end_card(card);
    }

    /// What the tools used in one hour, day or week, as many to a line as fit.
    fn details(&mut self, details: &[(Option<ProviderKind>, String)], x: f32, w: f32) -> f32 {
        const LINE_H: f32 = 18.0;
        let (mut at, mut line) = (x, 0);
        for (tool, text) in details {
            let square = if tool.is_some() { 15.0 } else { 0.0 };
            let text_w = SMALL.width(text);
            if at > x && at + square + text_w > x + w {
                at = x;
                line += 1;
            }
            let y = self.y + line as f32 * LINE_H;
            if let Some(tool) = tool {
                self.swatch(at, y + LINE_H / 2.0, Fill::Tool(*tool));
            }
            let text_w = text_w.min(x + w - at - square);
            self.text(
                DipRect::new(at + square, y, text_w, LINE_H),
                &**text,
                SMALL,
            );
            at += square + text_w + 14.0;
        }
        (line + 1) as f32 * LINE_H
    }

    fn calendar(&mut self, activity: &Activity, metric: Metric) {
        const LEFT: f32 = 30.0;
        if activity.days.is_empty() {
            return;
        }
        let s = self.scale;
        let card = self.start_card();
        let (x, w) = self.inner();
        let all_weeks = activity.days.len().div_ceil(7);
        let gap_px = (2.0 * s).round();
        let room_px = (w - LEFT) * s;
        // Whole pixels, so every cell is the same size. Too narrow for a year: fewer weeks.
        let mut pitch_px = (room_px / all_weeks as f32).floor().min((16.0 * s).round());
        let mut weeks = all_weeks;
        if pitch_px < (9.0 * s).round() {
            pitch_px = (11.0 * s).round();
            weeks = ((room_px / pitch_px) as usize).clamp(1, all_weeks);
        }
        let skipped = (all_weeks - weeks) * 7;
        let days = &activity.days[skipped..];
        let (pitch, cell) = (pitch_px / s, (pitch_px - gap_px) / s);

        let title = if weeks == all_weeks {
            "Last 12 months".to_string()
        } else {
            format!("Last {weeks} weeks")
        };
        let title_w = HEADING.width(&title);
        self.text(DipRect::new(x, self.y, title_w, 20.0), title, HEADING);
        let active = days.iter().filter(|d| d.replies > 0).count() as u64;
        let active = counted(active, "active day", "active days");
        let active_w = SMALL.width(&active);
        self.text(
            DipRect::new(x + title_w + 8.0, self.y + 1.0, active_w, 20.0),
            active,
            SMALL,
        );
        let key_w = SMALL.width("Less") + 5.0 * 14.0 + 4.0 + SMALL.width("More");
        let key_beside = title_w + 8.0 + active_w + 16.0 + key_w <= w;
        if key_beside {
            self.heat_key(x + w - key_w, self.y + 1.0);
        }
        self.y += 32.0;

        let left = self.px(x + LEFT);
        let top = self.px(self.y + 18.0);
        let mut label_end = left - 30.0;
        for week in 0..weeks {
            let Some(day) = days.get(week * 7) else { break };
            let before = day.date - Duration::days(7);
            let new_month = before.month() != day.date.month();
            let at = left + week as f32 * pitch;
            if week > 0 && new_month && at >= label_end + 4.0 && at + 26.0 <= x + w {
                let name = day.date.format("%b").to_string();
                self.text(DipRect::new(at, self.y, 26.0, 14.0), name, AXIS);
                label_end = at + 26.0;
            }
        }
        for row in [0, 2, 4] {
            let y = top + row as f32 * pitch + cell / 2.0 - 7.0;
            self.text(DipRect::new(x, y, LEFT - 4.0, 14.0), WEEKDAYS[row], AXIS);
        }
        let amounts: Vec<f64> = days.iter().map(|d| day_value(d, metric)).collect();
        let steps = heat_steps(&amounts);
        for (i, day) in days.iter().enumerate() {
            let rect = DipRect::new(
                left + (i / 7) as f32 * pitch,
                top + (i % 7) as f32 * pitch,
                cell,
                cell,
            );
            // A reply without a price is still a reply: the lightest step instead of nothing.
            let heat = heat(amounts[i], &steps).max(usize::from(day.replies > 0));
            let known = activity.since.is_some_and(|since| day.date >= since);
            self.put(
                rect,
                Shape::Rect(Fill::Heat(heat), 2.0),
                if known { 1.0 } else { 0.5 },
            );
            self.view.zones.push(Zone {
                rect: DipRect::new(rect.x, rect.y, pitch, pitch),
                target: Target::Day(skipped + i),
            });
        }
        self.y = top + 7.0 * pitch;
        if !key_beside {
            self.y += 8.0;
            self.heat_key(x, self.y);
            self.y += 20.0;
        }
        self.end_card(card);
    }

    fn heat_key(&mut self, x: f32, y: f32) {
        let less = SMALL.width("Less");
        self.text(DipRect::new(x, y, less, 20.0), "Less", SMALL);
        for i in 0..5 {
            let at = x + less + 3.0 + i as f32 * 14.0;
            self.swatch(at, y + 10.0, Fill::Heat(i));
        }
        let more = x + less + 5.0 * 14.0 + 4.0;
        self.text(
            DipRect::new(more, y, SMALL.width("More"), 20.0),
            "More",
            SMALL,
        );
    }

    fn week(&mut self, activity: &Activity, metric: Metric) {
        const LEFT: f32 = 30.0;
        const ROW: f32 = 16.0;
        let s = self.scale;
        let amount = |day: usize, hour: usize| {
            activity
                .hours
                .get(day)
                .map_or(0.0, |hours| match metric {
                    Metric::Cost => hours[hour].usd,
                    Metric::Tokens => hours[hour].tokens as f64,
                })
        };
        let amounts: Vec<f64> = (0..7 * 24).map(|i| amount(i / 24, i % 24)).collect();
        let busiest = (0..amounts.len()).max_by(|a, b| amounts[*a].total_cmp(&amounts[*b]));
        let Some(busiest) = busiest.filter(|i| amounts[*i] > 0.0) else {
            return;
        };
        let card = self.start_card();
        let (x, w) = self.inner();
        let title_w = HEADING.width("When you work");
        self.text(
            DipRect::new(x, self.y, title_w, 20.0),
            "When you work",
            HEADING,
        );
        let day = weekday_name(busiest / 24);
        let note = format!("busiest on {day}s around {:02}:00", busiest % 24);
        let note_w = SMALL.width(&note);
        if title_w + 8.0 + note_w <= w {
            let rect = DipRect::new(x + title_w + 8.0, self.y + 1.0, note_w, 20.0);
            self.text(rect, note, SMALL);
        } else {
            self.y += 20.0;
            self.text(DipRect::new(x, self.y, w, 18.0), note, SMALL);
        }
        self.y += 33.0;

        let left = self.px(x + LEFT);
        let top = self.px(self.y);
        let gap = (2.0 * s).round() / s;
        let step = ((w - LEFT) * s / 24.0).floor() / s;
        let row = (ROW * s).round() / s;
        let steps = heat_steps(&amounts);
        for (d, name) in WEEKDAYS.iter().enumerate() {
            let y = top + d as f32 * row;
            self.text(DipRect::new(x, y, LEFT - 4.0, row - gap), *name, AXIS);
            for hour in 0..24 {
                let rect =
                    DipRect::new(left + hour as f32 * step, y, step - gap, row - gap);
                let fill = Fill::Heat(heat(amounts[d * 24 + hour], &steps));
                self.put(rect, Shape::Rect(fill, 2.0), 1.0);
                self.view.zones.push(Zone {
                    rect: DipRect::new(rect.x, rect.y, step, row),
                    target: Target::Hour(d, hour),
                });
            }
        }
        self.y = top + 7.0 * row + 3.0;
        for hour in [0, 6, 12, 18] {
            let at = left + hour as f32 * step;
            self.text(
                DipRect::new(at, self.y, 34.0, 14.0),
                format!("{hour:02}:00"),
                AXIS,
            );
        }
        self.y += 14.0;
        self.end_card(card);
    }

    fn sources(&mut self, page: &UsagePage, report: &UsageReport) {
        let card = self.start_card();
        let (x, w) = self.inner();
        self.text(
            DipRect::new(x, self.y, w, 20.0),
            "Where these numbers come from",
            HEADING,
        );
        self.y += 26.0;
        let text = sources_text(&report.sources, page.prices_from().as_deref());
        self.y += self.paragraph(x, self.y, w, &text, SMALL, SOURCE_LINE_H);
        self.end_card(card);
    }

    // ---- Limits -------------------------------------------------------------------------------

    fn limits_tab(&mut self, page: &UsagePage) {
        let Some((range, limits)) = page.limits.as_ref() else {
            if page.limits_failed {
                self.message(
                    "The limit history could not be read",
                    "This page looks again every minute.",
                );
            } else {
                self.skeleton();
            }
            return;
        };
        let intro = "How full each limit was, as the provider reported it. The dashed line is an \
                     even pace that lasts until the reset.";
        self.y += 2.0;
        self.y += self.paragraph(self.x, self.y, self.w, intro, SMALL, 16.0) + CARD_GAP;

        let shown = shown_limits(limits, *range, page.hidden());
        for i in &shown {
            self.limit(&limits[*i], *i, *range, page.limits_at);
        }
        let short = !limits_fit(*range) && limits.iter().any(is_short);
        if shown.is_empty() {
            let text = if limits.is_empty() {
                "A line per account and limit shows up here once a provider has reported how much \
                 of it is used."
            } else if short {
                "5-hour limits are shown for up to 7 days: over a longer time they are only noise."
            } else {
                "The tools with limits are hidden."
            };
            self.message("Nothing to show yet", text);
        } else if short {
            let text = "5-hour limits are shown for up to 7 days.";
            self.y += self.paragraph(self.x, self.y, self.w, text, SMALL, 16.0) + CARD_GAP;
        }
        let hidden: Vec<&str> = page
            .hidden()
            .iter()
            .filter(|p| limits.iter().any(|l| l.provider == **p))
            .map(|p| p.display_name())
            .collect();
        if !hidden.is_empty() {
            let text = format!("Hidden: {}. Show again", hidden.join(", "));
            let w = SMALL.width(&text).min(self.w - 16.0) + 16.0;
            let rect = self.snap(DipRect::new(self.x - 8.0, self.y - 4.0, w, 28.0));
            self.put(rect, Shape::Hover(UsageAction::ShowAllTools), 1.0);
            self.text(DipRect::new(self.x, rect.y, w - 16.0, rect.h), text, SMALL);
            self.hit(rect, UsageAction::ShowAllTools);
            self.y += 28.0 + CARD_GAP;
        }
    }

    fn limit(&mut self, limit: &LimitHistory, index: usize, range: Range, now_ms: i64) {
        const LEFT: f32 = 34.0;
        let card = self.start_card();
        let (x, w) = self.inner();
        let pct = limit.now_pct.map(percent).unwrap_or_default();
        let pct_w = HEADING.width(&pct);
        let name = if limit.account_label.is_empty() {
            limit.provider.display_name().to_string()
        } else {
            format!("{} · {}", limit.provider.display_name(), limit.account_label)
        };
        self.swatch(x, self.y + 10.0, Fill::Tool(limit.provider));
        let label_w = SMALL.width(&limit.window_label);
        let room = w - 18.0 - 8.0 - label_w - 12.0 - pct_w;
        let name_w = HEADING.width(&name).min(room.max(40.0));
        self.text(DipRect::new(x + 18.0, self.y, name_w, 20.0), name, HEADING);
        self.text(
            DipRect::new(x + 18.0 + name_w + 8.0, self.y + 1.0, label_w, 20.0),
            &*limit.window_label,
            SMALL,
        );
        self.text(
            DipRect::new(x + w - pct_w, self.y, pct_w, 20.0),
            pct,
            HEADING.right(),
        );
        self.y += 22.0;
        let text = limit_text(limit, range, now_ms);
        if !text.is_empty() {
            self.y += self.paragraph(x, self.y, w, &text, SMALL, 16.0);
        }

        self.y += 16.0;
        let rect = self.snap(DipRect::new(x + LEFT, self.y, w - LEFT, LIMIT_PLOT_H));
        for v in [0, 50, 100] {
            let y = rect.y + rect.h * (1.0 - v as f32 / 100.0);
            self.rule(rect.x, y, rect.w, Fill::Grid);
            self.text(
                DipRect::new(x, y - 8.0, LEFT - 7.0, 16.0),
                format!("{v}%"),
                AXIS.right(),
            );
        }
        let from = now_ms - range_ms(range);
        for (at, label) in time_ticks(range, from, now_ms, rect.w) {
            let w = AXIS.width(&label);
            let middle = rect.x + at * rect.w;
            let x = (middle - w / 2.0).clamp(rect.x - LEFT, rect.x + rect.w - w);
            self.text(
                DipRect::new(x, rect.y + rect.h + 4.0, w, 15.0),
                label,
                AXIS.center(),
            );
        }
        self.view.plots.push(plot(limit, rect, from, now_ms));
        let plot = self.view.plots.len() - 1;
        // Room for the line and the dot at the very edge.
        let drawn = DipRect::new(rect.x - 2.0, rect.y - 6.0, rect.w + 8.0, rect.h + 8.0);
        self.put(drawn, Shape::Plot(plot), 1.0);
        self.view.zones.push(Zone {
            rect,
            target: Target::Limit(index),
        });
        self.y = rect.y + rect.h + 18.0;
        self.end_card(card);
    }
}

// ---- helpers ----------------------------------------------------------------------------------

fn option_width(label: &str) -> f32 {
    text_width(label, 13.0, true).ceil()
}

fn choice_width(options: &[(&'static str, bool, UsageAction)], pad: f32) -> f32 {
    6.0 + options
        .iter()
        .map(|(label, _, _)| option_width(label) + pad)
        .sum::<f32>()
}

pub fn local(ms: i64) -> DateTime<Local> {
    Local
        .timestamp_millis_opt(ms)
        .earliest()
        .unwrap_or_default()
}

fn span_text(range: Range) -> &'static str {
    match range {
        Range::Year => "12 months",
        other => other.label(),
    }
}

fn before_text(range: Range) -> &'static str {
    match range {
        Range::Year => "year",
        other => other.label(),
    }
}

pub fn weekday_name(day: usize) -> &'static str {
    [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ][day % 7]
}

fn day_value(day: &usagedeck_core::usage::report::DayCell, metric: Metric) -> f64 {
    match metric {
        Metric::Cost => day.usd,
        Metric::Tokens => day.tokens as f64,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    /// Percent more or less than before.
    Moved(f64),
    Same,
}

/// None when there was nothing before to compare with.
pub fn change(now: f64, before: f64) -> Option<Change> {
    if before <= 0.0 || !now.is_finite() {
        return None;
    }
    let by = (now - before) / before * 100.0;
    Some(if by.abs() < 0.5 {
        Change::Same
    } else {
        Change::Moved(by)
    })
}

/// Pixels of each part of a column, bottom first, as `(start, height)`. The heights and the gaps
/// between them add up to `total` exactly, so the column is as high as its total says whatever the
/// parts are. Each part gets at least one pixel, for which the gaps shrink first. With fewer
/// pixels than parts the smallest parts get none.
pub fn stack(values: &[f64], total: u32, gap: u32) -> Vec<(u32, u32)> {
    spread(values, total, gap, 1)
}

/// [`stack`] with a least size of `min` pixels where there is room for it.
fn spread(values: &[f64], total: u32, gap: u32, min: u32) -> Vec<(u32, u32)> {
    let n = values.len() as u32;
    if n == 0 {
        return Vec::new();
    }
    if total < n {
        let mut by_size: Vec<usize> = (0..values.len()).collect();
        by_size.sort_by(|a, b| values[*b].total_cmp(&values[*a]));
        let kept = &by_size[..total as usize];
        let mut at = 0;
        return (0..values.len())
            .map(|i| {
                let h = u32::from(kept.contains(&i));
                at += h;
                (at - h, h)
            })
            .collect();
    }
    let gap = (0..=gap)
        .rev()
        .find(|g| n + g * (n - 1) <= total)
        .unwrap_or(0);
    let room = total - gap * (n - 1);
    let min = min.min(room / n).max(1);
    let sum: f64 = values.iter().sum();
    let mut sizes: Vec<u32> = values
        .iter()
        .map(|v| ((v / sum * f64::from(room)).round() as u32).max(min))
        .collect();
    // Rounding and the smallest size cost or leave a few pixels: the largest part evens it out,
    // where they are seen least.
    loop {
        let used: u32 = sizes.iter().sum();
        let Some(largest) = (0..sizes.len()).max_by_key(|i| sizes[*i]) else {
            break;
        };
        if used < room {
            sizes[largest] += room - used;
        } else if used > room {
            let take = (used - room).min(sizes[largest] - min).max(1);
            sizes[largest] -= take;
        } else {
            break;
        }
    }
    let mut at = 0;
    sizes
        .into_iter()
        .map(|h| {
            let from = at;
            at += h + gap;
            (from, h)
        })
        .collect()
}

/// The values from which a cell gets the second, third and fourth colour. By rank, so one huge day
/// does not make all others look empty.
fn heat_steps(amounts: &[f64]) -> [f64; 3] {
    let mut used: Vec<f64> = amounts.iter().copied().filter(|v| *v > 0.0).collect();
    used.sort_by(f64::total_cmp);
    let at = |part: f64| {
        used.get((used.len() as f64 * part) as usize)
            .copied()
            .unwrap_or(f64::MAX)
    };
    [at(0.35), at(0.65), at(0.88)]
}

fn heat(amount: f64, steps: &[f64; 3]) -> usize {
    if amount <= 0.0 {
        return 0;
    }
    1 + steps.iter().filter(|s| amount >= **s).count()
}

struct Row {
    tools: Vec<ProviderKind>,
    name: String,
    middle: String,
    share: String,
    value: String,
    unpriced: bool,
    /// Below the row: what each tool used, and the replies.
    details: Vec<(Option<ProviderKind>, String)>,
}

impl Row {
    fn value_width(&self) -> f32 {
        if self.unpriced {
            SMALL.width(&self.value)
        } else {
            BODY.width(&self.value)
        }
    }
}

fn table_rows(table: Table, report: &UsageReport, metric: Metric) -> Vec<Row> {
    let total = report.total.value(metric);
    let row = |name: &str, sums: &Sums, tools: Vec<ProviderKind>| {
        let v = sums.value(metric);
        let unpriced = metric == Metric::Cost && v <= 0.0 && sums.unpriced_tokens > 0;
        Row {
            tools,
            name: name.to_string(),
            middle: match metric {
                Metric::Cost => tokens(sums.total_tokens()),
                Metric::Tokens => tokens(sums.tokens.output),
            },
            share: share(v, total),
            value: if unpriced {
                "No price yet".to_string()
            } else {
                value(metric, v)
            },
            unpriced,
            details: Vec::new(),
        }
    };
    let by_tokens = |a: &Sums, b: &Sums| b.total_tokens().cmp(&a.total_tokens());
    match table {
        Table::Model => {
            let mut models: Vec<_> = report.models.iter().collect();
            if metric == Metric::Tokens {
                models.sort_by(|a, b| by_tokens(&a.sums, &b.sums));
            }
            models
                .into_iter()
                .map(|m| row(&m.name, &m.sums, vec![m.provider]))
                .collect()
        }
        Table::Project => {
            let mut projects: Vec<_> = report.projects.iter().collect();
            if metric == Metric::Tokens {
                projects.sort_by(|a, b| by_tokens(&a.sums, &b.sums));
            }
            projects
                .into_iter()
                .map(|p| row(&p.name, &p.sums, p.providers.clone()))
                .collect()
        }
        // Newest first, and only when something was used.
        Table::Day => report
            .slots
            .iter()
            .rev()
            .filter(|s| s.total.replies > 0)
            .map(|slot| {
                let mut out = row(&slot.long_label, &slot.total, Vec::new());
                out.details = slot
                    .providers
                    .iter()
                    .map(|(p, sums)| {
                        let name = p.display_name();
                        (Some(*p), format!("{name} {}", tool_value(sums, metric)))
                    })
                    .collect();
                let replies = counted(slot.total.replies, "reply", "replies");
                out.details.push((None, replies));
                out
            })
            .collect(),
    }
}

/// What one tool used, in dollars or tokens.
pub fn tool_value(sums: &Sums, metric: Metric) -> String {
    let v = sums.value(metric);
    if metric == Metric::Cost && v <= 0.0 && sums.unpriced_tokens > 0 {
        "No price yet".to_string()
    } else {
        value(metric, v)
    }
}

fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

fn sources_text(sources: &[SourceStatus], prices: Option<&str>) -> String {
    let mut read = Vec::new();
    let mut missing = Vec::new();
    for s in sources {
        let files = match s.files {
            0 | 1 => None,
            n => Some(counted(n as u64, "file", "files")),
        };
        // Its numbers come from the account, not from a log on this PC.
        let name = match s.provider {
            ProviderKind::Cursor => "Cursor's usage events",
            _ => s.label,
        };
        let notes: Vec<String> = match &s.state {
            SourceState::NotFound => {
                missing.push(s.label.to_string());
                continue;
            }
            SourceState::Partly { unreadable, .. } => files
                .into_iter()
                .chain([format!("{unreadable} could not be read")])
                .collect(),
            SourceState::FirstRead { done, of } => {
                vec![format!("{} of {} so far", count(*done as u64), count(*of as u64))]
            }
            SourceState::Read(_) => files.into_iter().collect(),
        };
        read.push(if notes.is_empty() {
            name.to_string()
        } else {
            format!("{name} ({})", notes.join(", "))
        });
    }
    let mut out = Vec::new();
    if !read.is_empty() {
        out.push(format!("Read on this PC from {}.", listed(&read)));
    }
    if !missing.is_empty() {
        let were = if missing.len() == 1 { "was" } else { "were" };
        out.push(format!("{} {were} not found here.", listed(&missing)));
    }
    out.push(
        "Only token counts, model and folder names are kept, never your prompts or replies."
            .to_string(),
    );
    out.extend(prices.map(str::to_string));
    out.join(" ")
}

fn nothing_text(sources: &[SourceStatus]) -> String {
    let names: Vec<String> = sources.iter().map(|s| s.label.to_string()).collect();
    let tools = if names.is_empty() {
        "Claude Code, Codex, Cursor, Copilot, OpenCode, Antigravity and Grok".to_string()
    } else {
        listed(&names)
    };
    format!(
        "Cost, tokens, models and projects show up here as soon as one of these tools is used on \
         this PC: {tools}. This page looks again every minute."
    )
}

fn first_read_text(sources: &[SourceStatus]) -> (String, Option<f32>) {
    let (done, of) = sources.iter().fold((0, 0), |(done, of), s| match s.state {
        SourceState::FirstRead { done: d, of: n } => (done + d, of + n),
        SourceState::Read(_) | SourceState::Partly { .. } => (done + s.files, of + s.files),
        SourceState::NotFound => (done, of),
    });
    if of == 0 {
        let text = "Reading your history for the first time. Numbers are still growing.";
        return (text.to_string(), None);
    }
    (
        format!(
            "Reading your history for the first time, {} of {}. Numbers are still growing.",
            count(done as u64),
            counted(of as u64, "file", "files")
        ),
        Some(done as f32 / of as f32),
    )
}

// ---- limits -----------------------------------------------------------------------------------

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

pub fn range_ms(range: Range) -> i64 {
    match range {
        Range::Day => DAY_MS,
        Range::Week => 7 * DAY_MS,
        Range::Month => 30 * DAY_MS,
        Range::Quarter => 90 * DAY_MS,
        Range::Year => 364 * DAY_MS,
    }
}

/// How long one window of a limit is, where the name says it.
fn period_ms(limit: &LimitHistory) -> Option<i64> {
    match limit.window.as_str() {
        "fiveHour" | "rolling" => Some(5 * HOUR_MS),
        "weekly" | "scoped" => Some(7 * DAY_MS),
        _ => None,
    }
}

fn is_short(limit: &LimitHistory) -> bool {
    period_ms(limit).is_some_and(|p| p < DAY_MS)
}

/// Whether five-hour limits can still be told apart over this range.
fn limits_fit(range: Range) -> bool {
    range_ms(range) <= 7 * DAY_MS
}

/// The limits to draw, most used first.
pub fn shown_limits(
    limits: &[LimitHistory],
    range: Range,
    hidden: &[ProviderKind],
) -> Vec<usize> {
    let mut out: Vec<usize> = (0..limits.len())
        .filter(|i| {
            let l = &limits[*i];
            !hidden.contains(&l.provider)
                && (limits_fit(range) || !is_short(l))
                && !(l.points.is_empty() && l.now_pct.is_none())
        })
        .collect();
    let used = |i: &usize| limits[*i].now_pct.unwrap_or(-1.0);
    out.sort_by(|a, b| used(b).total_cmp(&used(a)));
    out
}

fn limit_text(limit: &LimitHistory, range: Range, now_ms: i64) -> String {
    let mut out = Vec::new();
    if let Some(at) = limit.resets_at_ms.filter(|t| *t > now_ms) {
        let (at, now) = (local(at), local(now_ms));
        let when = if at.date_naive() == now.date_naive() {
            at.format("%H:%M").to_string()
        } else if (at.date_naive() - now.date_naive()).num_days() < 7 {
            at.format("%a %H:%M").to_string()
        } else {
            at.format("%-d %b, %H:%M").to_string()
        };
        out.push(format!("Resets {when}."));
    }
    match limit.projected_pct {
        Some(p) if p >= 100.0 && limit.now_pct.is_some_and(|now| now < 100.0) => {
            out.push("Full before the reset at this pace.".to_string());
        }
        Some(p) if p < 100.0 => out.push(format!("Heading for {} at this pace.", percent(p))),
        _ => {}
    }
    let span = span_text(range);
    match limit.times_full {
        0 => {}
        1 => out.push(format!("Full once in {span}.")),
        2 => out.push(format!("Full twice in {span}.")),
        n => out.push(format!("Full {n} times in {span}.")),
    }
    out.join(" ")
}

fn plot(limit: &LimitHistory, rect: DipRect, from: i64, now_ms: i64) -> Plot {
    let span = (now_ms - from).max(1) as f64;
    let x = |t: i64| rect.x + ((t - from) as f64 / span) as f32 * rect.w;
    let y = |pct: f64| rect.y + rect.h * (1.0 - (pct / 100.0).clamp(0.0, 1.0) as f32);
    let mut resets: Vec<i64> = limit.resets.iter().copied().filter(|r| *r <= now_ms).collect();
    resets.sort_unstable();
    let window_of = |t: i64| resets.partition_point(|r| *r <= t);

    let mut lines: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut points: Vec<(f32, i64, f64)> = Vec::new();
    let mut current = None;
    let mut readings: Vec<(i64, f64)> = limit
        .points
        .iter()
        .copied()
        .filter(|p| p.0 >= from && p.0 <= now_ms)
        .collect();
    if let Some(pct) = limit.now_pct {
        if readings.last().is_none_or(|p| p.0 < now_ms) {
            readings.push((now_ms, pct));
        }
    }
    for (t, pct) in readings {
        let window = window_of(t);
        if current != Some(window) {
            current = Some(window);
            let mut line = Vec::new();
            // Right after a reset nothing was used, whenever the first reading came.
            if let Some(reset) = window.checked_sub(1).map(|i| resets[i]) {
                if reset >= from {
                    line.push((x(reset), y(0.0)));
                }
            }
            lines.push(line);
        }
        let point = (x(t), y(pct));
        if let Some(line) = lines.last_mut() {
            // Several readings to a pixel: keep the last, a limit only climbs until its reset.
            match line.last_mut() {
                Some(last) if line_len_is_dense(last, point) => *last = point,
                _ => line.push(point),
            }
        }
        match points.last_mut() {
            Some(last) if point.0 - last.0 < 1.0 => *last = (point.0, t, pct),
            _ => points.push((point.0, t, pct)),
        }
    }

    // The even pace of a window starts at its reset; the first one started before the plot.
    let period = period_ms(limit);
    let mut starts: Vec<(i64, i64)> = Vec::new();
    for (i, reset) in resets.iter().enumerate() {
        let next = resets.get(i + 1).copied();
        let end = match (period, next) {
            (Some(p), _) => reset + p,
            (None, Some(next)) => next,
            (None, None) => limit.resets_at_ms.unwrap_or(0),
        };
        starts.push((*reset, end));
    }
    match (period, resets.first(), limit.resets_at_ms) {
        (Some(p), Some(first), _) => starts.push((first - p, *first)),
        (Some(p), None, Some(end)) => starts.push((end - p, end)),
        _ => {}
    }
    let pace = starts
        .into_iter()
        .filter(|(start, end)| end > start)
        .filter_map(|(start, end)| {
            let next = resets.iter().copied().find(|r| *r > start);
            let (a, b) = (start.max(from), end.min(now_ms).min(next.unwrap_or(i64::MAX)));
            let at = |t: i64| (t - start) as f64 / (end - start) as f64 * 100.0;
            (b > a).then(|| ((x(a), y(at(a))), (x(b), y(at(b)))))
        })
        .collect();

    Plot {
        rect,
        tool: limit.provider,
        dot: limit.now_pct.map(|pct| (x(now_ms), y(pct))),
        lines,
        pace,
        points,
    }
}

fn line_len_is_dense(last: &(f32, f32), next: (f32, f32)) -> bool {
    next.0 - last.0 < 0.5 && next.1 <= last.1
}

/// Labels of a time axis: `(0..1 from the left, text)`, on round dates and hours.
fn time_ticks(range: Range, from: i64, to: i64, w: f32) -> Vec<(f32, String)> {
    let first_day = local(from).date_naive() + Duration::days(1);
    let midnight = |date: NaiveDate| {
        date.and_hms_opt(0, 0, 0)
            .and_then(|t| Local.from_local_datetime(&t).earliest())
            .map(|t| t.timestamp_millis())
    };
    let day = |date: NaiveDate| Some((midnight(date)?, date.format("%-d %b").to_string()));
    let ticks: Vec<(i64, String)> = match range {
        Range::Day => {
            let start = local(from);
            let hours = 4 - i64::from(start.hour() % 4);
            let into = i64::from(start.minute()) * 60_000 + i64::from(start.second()) * 1_000;
            (0..6)
                .map(|i| from - into + (hours + i * 4) * HOUR_MS)
                .map(|t| (t, local(t).format("%H:00").to_string()))
                .collect()
        }
        Range::Week => (0..7)
            .filter_map(|i| {
                let date = first_day + Duration::days(i);
                Some((midnight(date)?, date.format("%a %-d").to_string()))
            })
            .collect(),
        Range::Month => (0..5)
            .filter_map(|i| day(first_day + Duration::days(1 + i * 7)))
            .collect(),
        Range::Quarter => (0..6)
            .filter_map(|i| day(first_day + Duration::days(6 + i * 15)))
            .collect(),
        Range::Year => (0..6)
            .filter_map(|i| {
                let date = first_day + Duration::days(15 + i * 61);
                Some((midnight(date)?, date.format("%b").to_string()))
            })
            .collect(),
    };
    let span = (to - from).max(1) as f32;
    let fitting = ((w / 58.0) as usize).max(1);
    let every = ticks.len().div_ceil(fitting).max(1);
    ticks
        .into_iter()
        .filter(|(t, _)| *t >= from && *t <= to)
        .step_by(every)
        .map(|(t, label)| ((t - from) as f32 / span, label))
        .collect()
}

/// "$26.85" with cents for a day, whole dollars once cents no longer matter.
pub fn short_value(metric: Metric, v: f64) -> String {
    match metric {
        Metric::Cost => money_short(v),
        Metric::Tokens => value(metric, v),
    }
}
