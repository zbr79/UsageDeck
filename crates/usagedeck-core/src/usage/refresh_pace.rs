//! How often a provider is asked for its usage: more often while it climbs, never often enough to
//! get the user blocked.
//!
//! Normally every provider is asked once a minute. A limit that climbs moves its provider one or
//! two steps up ([`Step`]); a few minutes without a rise move it back. The rules:
//!
//! - Points count by window: 3 points of a 5-hour limit within 6 minutes are fast, and so are 2 of
//!   a weekly one within 20 minutes, because each of those is worth far more.
//! - Only the provider that climbs is asked more often, and of several accounts only the one that
//!   climbs most.
//! - Each provider has its own shortest wait and an hourly cap ([`rates_of`]).
//! - After a 429 or any Retry-After the provider is back to normal for at least an hour.
//! - Nothing is sped up while the user is away, the PC is locked, the provider fails or the setting
//!   is off.

use super::limits::{window_ms, Windows};
use crate::history::DAY_MS;
use crate::view::ProviderKind;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const SECOND: i64 = 1000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;

/// How long a step lasts after the last reading that called for it.
const HOLD: i64 = 3 * MINUTE;
/// A limit that has not risen for this long is quiet. One in whole percents gets the time a point
/// takes at the slowest fast climb, when that is longer.
const QUIET: i64 = 3 * MINUTE;
/// Back to normal for at least this long after a 429.
const BLOCKED: i64 = HOUR;
/// A fall of more than this is no flicker: the climb is measured from there on.
const FLICKER_PCT: f64 = 1.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    #[default]
    Normal,
    /// The limit climbs fast.
    Fast,
    /// It climbs so fast that it may be reached within the hour or two.
    Steep,
}

/// How often one provider may be asked.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rates {
    fast: i64,
    steep: i64,
    /// The most times one account is asked in any hour, however long it climbs.
    per_hour: u32,
}

impl Rates {
    fn wait(&self, step: Step) -> i64 {
        if step == Step::Steep {
            self.steep
        } else {
            self.fast
        }
    }

    /// `fast` can go on for ever. What `steep` asks on top of it comes out of this hourly budget:
    /// a request after half of `fast` costs a half.
    fn budget(&self) -> f64 {
        f64::from(self.per_hour) - HOUR as f64 / self.fast as f64 - 1.0
    }

    fn cost(&self, wait: i64) -> f64 {
        (1.0 - wait as f64 / self.fast as f64).clamp(0.0, 1.0)
    }
}

/// None: this provider is never asked more often than normal.
fn rates_of(provider: ProviderKind) -> Option<Rates> {
    let rates = |fast: i64, steep: i64, per_hour: u32| {
        Some(Rates {
            fast: fast * SECOND,
            steep: steep * SECOND,
            per_hour,
        })
    };
    match provider {
        // Claude's usage endpoint answers 429 quickly, and GitHub counts every request of the
        // account against one allowance.
        ProviderKind::Claude | ProviderKind::Copilot => rates(45, 30, 90),
        ProviderKind::Codex
        | ProviderKind::Cursor
        | ProviderKind::Grok
        | ProviderKind::OpenCode => rates(30, 20, 150),
        // One reading looks through the running processes and reads databases, and may start
        // Antigravity's own command-line tool.
        ProviderKind::Antigravity => None,
    }
}

/// What counts as climbing, by how long the window lasts.
struct Climb {
    look_back: i64,
    fast: f64,
    steep: f64,
}

fn climb_of(window: &str) -> Climb {
    let (minutes, fast, steep) = match window_ms(window) {
        // 30 % an hour: a full 5-hour limit in a bit over 3 hours
        w if w <= DAY_MS => (6, 3.0, 6.0),
        // 6 % an hour: a full week in 17 hours
        w if w <= 7 * DAY_MS => (20, 2.0, 4.0),
        _ => (30, 2.0, 4.0),
    };
    Climb {
        look_back: minutes * MINUTE,
        fast,
        steep,
    }
}

/// One limit's readings within its look-back.
#[derive(Default)]
struct Window {
    points: VecDeque<(i64, f64)>,
    /// When it last went above everything in the look-back.
    rose_at: Option<i64>,
}

impl Window {
    fn add(&mut self, now: i64, pct: f64, climb: &Climb) {
        // the limit started over, or the clock went back
        if self
            .points
            .back()
            .is_some_and(|&(t, last)| now < t || pct < last - FLICKER_PCT)
        {
            self.points.clear();
        }
        // After a long sleep nothing is left here, so the jump over it is no climb.
        while self
            .points
            .front()
            .is_some_and(|&(t, _)| t < now - climb.look_back)
        {
            self.points.pop_front();
        }
        if !self.points.is_empty() && self.points.iter().all(|&(_, p)| pct > p) {
            self.rose_at = Some(now);
        }
        self.points.push_back((now, pct));
    }

    fn last(&self) -> f64 {
        self.points.back().map_or(0.0, |&(_, pct)| pct)
    }

    fn rises(&self, now: i64, quiet: i64) -> bool {
        self.rose_at.is_some_and(|t| now - t < quiet)
    }

    fn step(&self, now: i64, climb: &Climb) -> Step {
        let last = self.last();
        if last >= 100.0 {
            return Step::Normal;
        }
        let whole = self.points.iter().all(|(_, p)| p.fract() == 0.0);
        let per_point = (climb.look_back as f64 / climb.fast * 1.2) as i64;
        if !self.rises(now, if whole { QUIET.max(per_point) } else { QUIET }) {
            return Step::Normal;
        }
        let lowest = self.points.iter().fold(last, |low, &(_, p)| low.min(p));
        match last - lowest {
            up if up >= climb.steep => Step::Steep,
            up if up >= climb.fast => Step::Fast,
            _ => Step::Normal,
        }
    }
}

#[derive(Default)]
struct Account {
    windows: BTreeMap<String, Window>,
    asked: Option<i64>,
    fast_until: i64,
    steep_until: i64,
}

impl Account {
    fn read(&mut self, now: i64, limits: &Windows) {
        self.windows.retain(|name, _| limits.contains_key(name));
        for (name, reading) in limits {
            let climb = climb_of(name);
            let window = self.windows.entry(name.clone()).or_default();
            window.add(now, reading.pct, &climb);
        }
        let short = |(name, w): (&String, &'_ Window)| {
            (window_ms(name) <= DAY_MS).then(|| (w.last(), w.rises(now, QUIET)))
        };
        let short: Vec<(f64, bool)> = self.windows.iter().filter_map(short).collect();
        // At a full 5-hour limit there is nothing left to watch (and Claude costs a second request).
        if short.iter().any(|&(pct, _)| pct >= 100.0) {
            self.calm();
            return;
        }
        // Use shows in a 5-hour limit first. While that stands still, a weekly one says only what
        // happened a while ago.
        if short.iter().any(|&(_, rises)| !rises) {
            return;
        }
        let step = self
            .windows
            .iter()
            .map(|(name, w)| w.step(now, &climb_of(name)))
            .max()
            .unwrap_or_default();
        if step >= Step::Fast {
            self.fast_until = now + HOLD;
        }
        if step == Step::Steep {
            self.steep_until = now + HOLD;
        }
    }

    fn step(&self, now: i64) -> Step {
        if now < self.steep_until {
            Step::Steep
        } else if now < self.fast_until {
            Step::Fast
        } else {
            Step::Normal
        }
    }

    fn calm(&mut self) {
        self.fast_until = 0;
        self.steep_until = 0;
    }
}

#[derive(Default)]
struct Meter {
    /// By `log_id`.
    accounts: BTreeMap<String, Account>,
    /// The accounts on the strip. Nobody watches the others.
    shown: HashSet<String>,
    blocked_until: i64,
    /// The account that is asked more often, and when it last was.
    climber: Option<(String, i64)>,
    /// What the requests of the last hour took from the budget of `Rates`.
    spent: VecDeque<(i64, f64)>,
    /// The budget is used up: no `Steep` until half of it is back.
    resting: bool,
    logged: Step,
}

impl Meter {
    /// The account to ask more often, and how much. The one that already is stays unless another
    /// climbs faster.
    fn climbing(&self, now: i64) -> Option<(&str, Step)> {
        if now < self.blocked_until {
            return None;
        }
        let current = self.climber.as_ref().map(|(id, _)| id.as_str());
        let (id, step) = self
            .accounts
            .iter()
            .filter(|(id, _)| self.shown.contains(*id))
            .map(|(id, a)| (id.as_str(), a.step(now)))
            .max_by_key(|(id, step)| (*step, Some(*id) == current))?;
        match step {
            Step::Normal => None,
            Step::Steep if self.resting => Some((id, Step::Fast)),
            _ => Some((id, step)),
        }
    }

    /// When the climbing account is to be asked again. Two climbing accounts that take turns wait
    /// for each other, so together they cost no more than one.
    fn next(&self, rates: &Rates, now: i64) -> Option<(&str, Step, i64)> {
        let (id, step) = self.climbing(now)?;
        let own = self.accounts.get(id).and_then(|a| a.asked);
        let last = own.max(self.climber.as_ref().map(|(_, at)| *at));
        Some((id, step, last.map_or(now, |at| at + rates.wait(step))))
    }

    fn asked(&mut self, rates: &Rates, id: &str, now: i64) {
        let climbs = self.climbing(now).is_some_and(|(who, _)| who == id);
        let turn = self.climber.as_ref().filter(|_| climbs).map(|(_, at)| *at);
        let account = self.accounts.entry(id.to_string()).or_default();
        let last = account.asked.replace(now).max(turn);
        if climbs {
            self.climber = Some((id.to_string(), now));
        }
        while self.spent.front().is_some_and(|&(t, _)| t <= now - HOUR) {
            self.spent.pop_front();
        }
        let cost = last.map_or(0.0, |at| rates.cost((now - at).max(0)));
        if cost > 0.0 {
            self.spent.push_back((now, cost));
        }
        let spent: f64 = self.spent.iter().map(|(_, cost)| cost).sum();
        let budget = rates.budget();
        self.resting = if self.resting {
            spent > budget / 2.0
        } else {
            spent + rates.cost(rates.steep) > budget
        };
    }
}

/// The pace of every provider. Accounts are named by `providers::log_id`.
pub struct Pace {
    on: Mutex<bool>,
    meters: Mutex<HashMap<ProviderKind, Meter>>,
    /// Milliseconds that never go back and run on while the PC sleeps.
    clock: fn() -> i64,
}

fn uptime_ms() -> i64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    // A day ahead, so that "an hour ago" is never before zero
    DAY_MS + START.elapsed().as_millis() as i64
}

/// The app's own.
pub static PACE: LazyLock<Pace> = LazyLock::new(|| Pace::new(uptime_ms));

impl Pace {
    pub fn new(clock: fn() -> i64) -> Self {
        Self {
            on: Mutex::new(true),
            meters: Mutex::default(),
            clock,
        }
    }

    fn meters(&self) -> MutexGuard<'_, HashMap<ProviderKind, Meter>> {
        self.meters.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_on(&self) -> bool {
        *self.on.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The setting "Refresh faster while usage climbs".
    pub fn turn(&self, on: bool) {
        *self.on.lock().unwrap_or_else(|e| e.into_inner()) = on;
    }

    /// The accounts on the strip now.
    pub fn show<'a>(&self, accounts: impl Iterator<Item = (ProviderKind, &'a str)>) {
        let mut meters = self.meters();
        meters.values_mut().for_each(|m| m.shown.clear());
        for (provider, id) in accounts {
            let id = crate::providers::log_id(id);
            meters.entry(provider).or_default().shown.insert(id);
        }
    }

    /// A request for this account's usage goes out now, for whatever reason.
    pub fn asked(&self, provider: ProviderKind, account: &str) {
        if let Some(rates) = rates_of(provider) {
            let now = (self.clock)();
            let mut meters = self.meters();
            meters
                .entry(provider)
                .or_default()
                .asked(&rates, account, now);
        }
    }

    /// A live reply said this.
    pub fn read(&self, provider: ProviderKind, account: &str, limits: &Windows) {
        if rates_of(provider).is_none() {
            return;
        }
        let now = (self.clock)();
        let mut meters = self.meters();
        let accounts = &mut meters.entry(provider).or_default().accounts;
        let account = accounts.entry(account.to_string()).or_default();
        account.read(now, limits);
    }

    /// The request failed: no hurry until the next good reply.
    pub fn failed(&self, provider: ProviderKind, account: &str) {
        let mut meters = self.meters();
        let accounts = &mut meters.entry(provider).or_default().accounts;
        accounts.entry(account.to_string()).or_default().calm();
    }

    /// The provider asked for fewer requests: a 429, or a Retry-After with any reply.
    pub fn slow_down(&self, provider: ProviderKind, retry_after: Option<Duration>) {
        let now = (self.clock)();
        let asked = retry_after.map_or(0, |d| d.as_millis().min(DAY_MS as u128) as i64);
        let mut meters = self.meters();
        let meter = meters.entry(provider).or_default();
        meter.blocked_until = meter.blocked_until.max(now + asked.max(BLOCKED));
        meter.accounts.values_mut().for_each(Account::calm);
    }

    /// How long this account's last reading still stands. None: it does not climb, so the
    /// provider's normal time holds.
    pub fn stands_for(
        &self,
        provider: ProviderKind,
        account: &str,
        away: bool,
    ) -> Option<Duration> {
        let rates = rates_of(provider).filter(|_| !away && self.is_on())?;
        let now = (self.clock)();
        let meters = self.meters();
        let (id, _, due) = meters.get(&provider)?.next(&rates, now)?;
        (id == account).then(|| Duration::from_millis((due - now).max(0) as u64))
    }

    /// The climbing providers and how long until each is to be asked again.
    pub fn due(&self, away: bool) -> Vec<(ProviderKind, Duration)> {
        if away || !self.is_on() {
            return Vec::new();
        }
        let now = (self.clock)();
        let meters = self.meters();
        meters
            .iter()
            .filter_map(|(&provider, meter)| {
                let (_, _, due) = meter.next(&rates_of(provider)?, now)?;
                Some((provider, Duration::from_millis((due - now).max(0) as u64)))
            })
            .collect()
    }

    /// These were asked again. One that is still due was not reached (its account is gone, or
    /// another read already failed): it goes back to normal instead of being tried without end.
    pub fn settle(&self, providers: &[ProviderKind]) {
        let now = (self.clock)();
        let mut meters = self.meters();
        for &provider in providers {
            let (Some(meter), Some(rates)) = (meters.get_mut(&provider), rates_of(provider)) else {
                continue;
            };
            let late = meter
                .next(&rates, now)
                .filter(|(_, _, due)| *due <= now)
                .map(|(id, _, _)| id.to_string());
            if let Some(account) = late.and_then(|id| meter.accounts.get_mut(&id)) {
                account.calm();
            }
        }
    }

    /// The step of one account on the strip and how often it is asked in it. None while normal.
    pub fn step_of(
        &self,
        provider: ProviderKind,
        account_id: &str,
        away: bool,
    ) -> Option<(Step, Duration)> {
        let rates = rates_of(provider).filter(|_| !away && self.is_on())?;
        let now = (self.clock)();
        let meters = self.meters();
        let (id, step) = meters.get(&provider)?.climbing(now)?;
        (id == crate::providers::log_id(account_id))
            .then(|| (step, Duration::from_millis(rates.wait(step) as u64)))
    }

    /// One log line for every provider whose step is not the one logged last.
    pub fn log_changes(&self, away: bool) {
        for line in self.changes(away) {
            log::info!("{line}");
        }
    }

    fn changes(&self, away: bool) -> Vec<String> {
        let quiet = away || !self.is_on();
        let now = (self.clock)();
        let mut lines = Vec::new();
        for (&provider, meter) in self.meters().iter_mut() {
            let Some(rates) = rates_of(provider) else {
                continue;
            };
            let step = meter
                .climbing(now)
                .filter(|_| !quiet)
                .map_or(Step::Normal, |(_, step)| step);
            if std::mem::replace(&mut meter.logged, step) == step {
                continue;
            }
            let name = provider.key_prefix();
            lines.push(match step {
                Step::Normal => format!("{name}: back to the normal refresh"),
                _ => format!(
                    "{name}: usage climbs, refreshing every {} s",
                    rates.wait(step) / SECOND
                ),
            });
        }
        lines
    }
}
