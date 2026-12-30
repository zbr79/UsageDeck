//! The Usage page: what every AI tool on this PC used, over a day up to a year.
//!
//! [`UsagePage`] is what the page shows and what was chosen on it, [`view`] places it, [`paint`]
//! draws it and [`tips`] is the tooltip. Reports are worked out on a worker thread ([`load`]); the
//! numbers on screen stay until the new ones are there.

pub mod export;
mod format;
pub mod host;
pub mod load;
mod measure;
pub mod paint;
#[cfg(test)]
mod tests;
mod tips;
mod view;

use crate::settings_dialog::layout::DipRect;
use load::{Answer, Body, Request};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use usagedeck_core::usage::ledger;
use usagedeck_core::usage::limits::LimitHistory;
use usagedeck_core::usage::report::{Highlight, Metric, Range, UsageReport};
use usagedeck_core::view::ProviderKind;
pub use view::UsageView;

/// `--demo` shows made-up numbers. Set once at the start.
static DEMO: AtomicBool = AtomicBool::new(false);

pub fn set_demo(on: bool) {
    DEMO.store(on, Ordering::Release);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Tab {
    #[default]
    Cost,
    Tokens,
    Limits,
}

impl Tab {
    pub const ALL: [Tab; 3] = [Tab::Cost, Tab::Tokens, Tab::Limits];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cost => "Cost",
            Self::Tokens => "Tokens",
            Self::Limits => "Limits",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Table {
    #[default]
    Model,
    Project,
    Day,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsageAction {
    SetRange(Range),
    SetTab(Tab),
    SetTable(Table),
    ToggleTool(ProviderKind),
    ShowAllTools,
    ToggleRows,
    Export,
}

/// What a click needs from the window beside a repaint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    Nothing,
    Load,
    Export,
}

pub struct UsagePage {
    demo: bool,
    range: Range,
    tab: Tab,
    table: Table,
    all_rows: bool,
    hidden: Vec<ProviderKind>,
    report: Option<Rc<UsageReport>>,
    /// The last read of the ledger gave nothing.
    failed: bool,
    limits: Option<(Range, Rc<Vec<LimitHistory>>)>,
    limits_at: i64,
    limits_failed: bool,
    exporting: bool,
    /// Number of the newest request, and of the newest answers shown.
    asked: u64,
    shown_report: u64,
    shown_limits: u64,
    /// The view of the last layout, kept while nothing it shows changes: scrolling and moving the
    /// pointer must not place every cell again.
    view: RefCell<Option<(view::Room, Rc<UsageView>)>>,
    /// Pointer in window coordinates, while it is over the window.
    pointer: Option<(f32, f32)>,
}

impl UsagePage {
    pub fn new(demo: bool, range: Range, tab: Tab) -> Self {
        Self {
            demo,
            range,
            tab,
            table: Table::default(),
            all_rows: false,
            hidden: Vec::new(),
            report: None,
            failed: false,
            limits: None,
            limits_at: 0,
            limits_failed: false,
            exporting: false,
            asked: 0,
            shown_report: 0,
            shown_limits: 0,
            view: RefCell::new(None),
            pointer: None,
        }
    }

    /// With the range and metric of last time, from the file that keeps the window's place.
    pub fn restore(saved: Option<&serde_json::Value>) -> Self {
        let text = |key: &str| saved.and_then(|v| v.get(key)).and_then(|v| v.as_str());
        let range = text("usageRange")
            .and_then(|name| Range::ALL.into_iter().find(|r| r.label() == name))
            .unwrap_or_default();
        let tab = text("usageMetric")
            .and_then(|name| Tab::ALL.into_iter().find(|t| t.label() == name))
            .unwrap_or_default();
        Self::new(DEMO.load(Ordering::Acquire), range, tab)
    }

    /// What [`UsagePage::restore`] reads.
    pub fn remember(&self, into: &mut serde_json::Value) {
        into["usageRange"] = self.range.label().into();
        into["usageMetric"] = self.tab.label().into();
    }

    pub fn is_demo(&self) -> bool {
        self.demo
    }

    pub fn is_exporting(&self) -> bool {
        self.exporting
    }

    pub fn set_exporting(&mut self, on: bool) {
        self.exporting = on;
        self.changed();
    }

    pub fn range(&self) -> Range {
        self.range
    }

    pub fn hidden(&self) -> &[ProviderKind] {
        &self.hidden
    }

    fn is_hidden(&self, tool: ProviderKind) -> bool {
        self.hidden.contains(&tool)
    }

    /// Limits have no metric of their own; the CSV and the rest of the page then count dollars.
    fn metric(&self) -> Metric {
        match self.tab {
            Tab::Tokens => Metric::Tokens,
            Tab::Cost | Tab::Limits => Metric::Cost,
        }
    }

    fn tiles(&self, report: &UsageReport, metric: Metric) -> Vec<Highlight> {
        let tiles = ledger::highlights(report, metric);
        // CONNECT: until the ledger works out the tiles, the sample shows its own. This fallback
        // and `load::sample_tiles` can go once `ledger::highlights` is real.
        if tiles.is_empty() && self.demo {
            return load::sample_tiles(report, metric);
        }
        tiles
    }

    /// The age of the price list, as the last sentence of the footer.
    fn prices_from(&self) -> Option<String> {
        // CONNECT: the price list does not say yet when it was last updated.
        self.demo.then(|| "Prices updated today.".to_string())
    }

    fn changed(&mut self) {
        self.view.replace(None);
    }

    pub fn act(&mut self, action: &UsageAction) -> Then {
        self.changed();
        match action {
            UsageAction::SetRange(range) => {
                if self.range == *range {
                    return Then::Nothing;
                }
                self.range = *range;
                Then::Load
            }
            UsageAction::SetTab(tab) => {
                if self.tab == *tab {
                    return Then::Nothing;
                }
                self.tab = *tab;
                Then::Load
            }
            UsageAction::SetTable(table) => {
                if self.table != *table {
                    self.table = *table;
                    self.all_rows = false;
                }
                Then::Nothing
            }
            UsageAction::ToggleTool(tool) => {
                match self.hidden.iter().position(|t| t == tool) {
                    Some(i) => {
                        self.hidden.remove(i);
                    }
                    None => self.hidden.push(*tool),
                }
                Then::Load
            }
            UsageAction::ShowAllTools => {
                self.hidden.clear();
                Then::Load
            }
            UsageAction::ToggleRows => {
                self.all_rows = !self.all_rows;
                Then::Nothing
            }
            UsageAction::Export => Then::Export,
        }
    }

    /// The next thing to ask the worker for.
    pub fn request(&mut self) -> Request {
        self.asked += 1;
        Request {
            id: self.asked,
            demo: self.demo,
            range: self.range,
            hidden: self.hidden.clone(),
            limits: self.tab == Tab::Limits,
        }
    }

    /// Take over an answer. False when it is out of date: something else was chosen since it was
    /// asked for, or a newer one is shown already.
    pub fn receive(&mut self, answer: Answer) -> bool {
        let Answer { request, now_ms, body } = answer;
        let newest = match body {
            Body::Report(_) => &mut self.shown_report,
            Body::Limits(_) => &mut self.shown_limits,
        };
        if request.id <= *newest || request.range != self.range {
            return false;
        }
        match body {
            Body::Report(report) => {
                if request.hidden != self.hidden {
                    return false;
                }
                self.shown_report = request.id;
                self.failed = report.is_none();
                // A failed read leaves the last numbers in place, with a note.
                if let Some(report) = report {
                    self.report = Some(Rc::new(*report));
                }
            }
            Body::Limits(limits) => {
                self.shown_limits = request.id;
                self.limits_failed = limits.is_none();
                if let Some(limits) = limits {
                    self.limits = Some((request.range, Rc::new(limits)));
                    self.limits_at = now_ms;
                }
            }
        }
        self.changed();
        true
    }

    /// How soon the page looks again by itself.
    pub fn refresh_after_ms(&self) -> u32 {
        // While the first read runs, the numbers grow by the second.
        let growing = self.report.as_ref().is_some_and(|r| r.first_read);
        if growing && self.tab != Tab::Limits {
            3_000
        } else {
            60_000
        }
    }

    pub fn view(&self, room: view::Room) -> Rc<UsageView> {
        let mut kept = self.view.borrow_mut();
        if let Some((for_room, view)) = kept.as_ref() {
            if *for_room == room {
                return view.clone();
            }
        }
        let view = Rc::new(view::build(self, room));
        *kept = Some((room, view.clone()));
        view
    }

    pub fn set_pointer(&mut self, at: Option<(f32, f32)>) {
        self.pointer = at;
    }

    /// What the pointer is on, for a page scrolled by `scroll` in `pane` of a window of this size.
    pub fn hover(&self, view: &UsageView, scroll: f32, pane: DipRect, size: (f32, f32)) -> Option<Hover> {
        let window = DipRect::new(0.0, 0.0, size.0, size.1);
        tips::hover_at(self, view, self.pointer?, scroll, pane, window)
    }
}

pub use tips::Hover;
pub use view::Room;
