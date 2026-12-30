//! Shared provider framework.
//!
//! Ports `lib/provider-cache.ts` (TTL, one fetch in flight per key, persisted last-good value),
//! `lib/usage-cache.ts` (`usage-cache.json`), `lib/tracked-accounts.ts`, `lib/seen-accounts.ts`
//! and `lib/account-key.ts`.
//!
//! The rule every provider inherits: only a reply that deserialised into its typed struct is
//! written to the cache. A failed or invalid reply never overwrites the last good value; the
//! caller gets that cached value back, marked `stale`.

pub mod antigravity;
pub mod claude;
pub mod claude_resets;
pub mod codex;
pub mod copilot;
pub mod cursor;
pub mod cursor_auth;
pub mod cursor_diag;
pub mod cursor_signin;
pub mod cursor_usage;
pub mod grok;
pub mod opencode;
pub mod util;

/// Invalidate all providers' in-memory TTL caches so an explicit "Refresh now" action fetches
/// live data immediately (429 rate-limit backoffs remain respected).
pub fn clear_all_caches() {
    claude::clear_cache();
    codex::clear_cache();
    cursor::clear_cache();
    grok::clear_cache();
    opencode::clear_cache();
    antigravity::clear_cache();
    copilot::clear_cache();
}

use crate::history;
use crate::store::{read_json, write_json_atomic};
use crate::usage::limits::{HasLimits, Windows};
use crate::usage::refresh_pace::{Pace, PACE};
use crate::view::ProviderKind;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

// ---- errors ---------------------------------------------------------------------------------

/// Why a provider fetch produced no fresh data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    #[error("missing-credentials")]
    MissingCredentials,
    #[error("auth-rejected")]
    AuthRejected,
    #[error("rate-limited")]
    RateLimited,
    #[error("network")]
    Network,
    #[error("http {0}")]
    Http(u16),
    #[error("schema-changed")]
    SchemaChanged,
    #[error("locked")]
    Locked,
    /// The app's sign-in is there but this build cannot read it (encrypted, or the file is damaged).
    #[error("sign-in-unreadable")]
    SignInUnreadable,
}

impl ProviderError {
    /// The provider rejected the sign-in or we found only an expired one.
    pub fn is_auth_expired(self) -> bool {
        matches!(self, ProviderError::AuthRejected)
    }

    /// The `error` string of the JSON contract (any HTTP status is just "http").
    pub fn kind(self) -> &'static str {
        match self {
            ProviderError::MissingCredentials => "missing-credentials",
            ProviderError::AuthRejected => "auth-rejected",
            ProviderError::RateLimited => "rate-limited",
            ProviderError::Network => "network",
            ProviderError::Http(_) => "http",
            ProviderError::SchemaChanged => "schema-changed",
            ProviderError::Locked => "locked",
            ProviderError::SignInUnreadable => "sign-in-unreadable",
        }
    }
}

/// Serialised as its `kind()` string.
impl Serialize for ProviderError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.kind())
    }
}

/// A short stable stand-in for an account key or email in log lines: the first 8 hex characters
/// of its SHA-256, so logs can tell accounts apart without naming them.
pub fn log_id(id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(id.trim().to_lowercase().as_bytes());
    digest[..4].iter().map(|b| format!("{b:02x}")).collect()
}

// ---- provider discovery & fetch diagnostics (secret-free) -----------------------------------

static PROVIDER_STATUS: std::sync::LazyLock<Mutex<HashMap<&'static str, (i64, String)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Record the latest secret-free discovery/fetch summary for a provider and log once per change.
pub fn record_provider_status(provider: &'static str, summary: impl Into<String>, ok: bool) {
    let summary = summary.into();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut map = PROVIDER_STATUS.lock().unwrap_or_else(|e| e.into_inner());
    let changed = map.get(provider).is_none_or(|(_, prev)| prev != &summary);
    map.insert(provider, (now_ms, summary.clone()));
    drop(map);
    if changed {
        if ok {
            log::info!("{provider}: {summary}");
        } else {
            log::warn!("{provider}: {summary}");
        }
    }
}

/// Last recorded `(timestamp_ms, summary)` for a provider since UsageDeck started.
pub fn provider_status(provider: &str) -> Option<(i64, String)> {
    PROVIDER_STATUS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(provider)
        .cloned()
}

/// Summarize active tracked account rows into `(ok, human_reason)` without leaking emails or tokens.
pub fn summarize_tracked_rows<T>(rows: &[TrackedAccount<T>]) -> (bool, String) {
    let active: Vec<&TrackedAccount<T>> = rows.iter().filter(|r| r.active).collect();
    if active.is_empty() {
        return (false, "no active sign-in discovered".to_string());
    }
    let fresh = active
        .iter()
        .filter(|r| r.usage.is_some() && r.error.is_none() && !r.stale)
        .count();
    if fresh == active.len() {
        return (true, format!("ok ({fresh} active)"));
    }
    let errs: Vec<String> = active
        .iter()
        .filter_map(|r| {
            r.error.map(|e| {
                if r.usage.is_some() {
                    format!("{e} (showing stale cache)")
                } else {
                    format!("{e} (no cached usage)")
                }
            })
        })
        .collect();
    if !errs.is_empty() {
        return (false, format!("fetch failed: {}", errs.join("; ")));
    }
    if active.iter().any(|r| r.usage.is_some()) {
        return (true, format!("ok ({} active, cached)", active.len()));
    }
    (
        false,
        format!(
            "{} active sign-in(s) but no usage data returned",
            active.len()
        ),
    )
}

// ---- 429 backoff ----------------------------------------------------------------------------

tokio::task_local! {
    /// The Retry-After of a 429 seen during the current `CachedProvider` fetch.
    static RETRY_HINT: std::cell::Cell<Option<Duration>>;
    /// Whether any reply of the current fetch asked for fewer requests, and for how long.
    static SLOW_DOWN: std::cell::Cell<Option<Option<Duration>>>;
    /// Set while only climbing providers are asked again, between two polls of all of them.
    static BETWEEN_POLLS: ();
}

/// Run a poll that only asks climbing providers again ([`crate::usage::refresh_pace`]): every
/// other account keeps its last result, and sign-ins that are expensive to read are used again.
pub(crate) async fn between_polls<F: Future>(poll: F) -> F::Output {
    BETWEEN_POLLS.scope((), poll).await
}

/// Whether this runs inside [`between_polls`].
pub(crate) fn is_between_polls() -> bool {
    BETWEEN_POLLS.try_with(|_| ()).is_ok()
}

/// Something a provider reads beside its meter. A faster refresh uses it again, so that only the
/// meter is asked for more often.
pub(crate) struct Aside<T>(Mutex<Option<(String, Instant, T)>>);

/// Shorter than the time between two normal polls, so those always read it anew.
pub(crate) const ASIDE_TTL: Duration = Duration::from_secs(55);

impl<T: Clone> Aside<T> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// The value last kept for `who`, when it is younger than `ttl`.
    pub(crate) fn within(&self, who: &str, ttl: Duration) -> Option<T> {
        let last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        last.as_ref()
            .filter(|(of, at, _)| of == who && at.elapsed() < ttl)
            .map(|(_, _, value)| value.clone())
    }

    pub(crate) fn keep(&self, who: &str, value: T) -> T {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((who.to_string(), Instant::now(), value.clone()));
        value
    }

    pub(crate) fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// The longest Retry-After honoured. Provisional: no service documents a maximum, this only stops
/// a broken header from silencing an account until restart.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
const BACKOFF_STEP: Duration = Duration::from_secs(60);
const BACKOFF_CAP: Duration = Duration::from_secs(15 * 60);

/// `Retry-After` as delay-seconds or an HTTP date, relative to `now`; None when unparseable.
pub fn parse_retry_after(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let value = value.trim();
    let delay = match value.parse::<u64>() {
        Ok(secs) => Duration::from_secs(secs),
        Err(_) => {
            let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
            (at.with_timezone(&chrono::Utc) - now)
                .to_std()
                .unwrap_or(Duration::ZERO)
        }
    };
    Some(delay.min(MAX_RETRY_AFTER))
}

/// How long to stay off the network after the `failures`-th 429 in a row: the server's hint
/// when given, else 1, 2, 4, 8 minutes, capped at 15.
pub fn backoff_delay(retry_after: Option<Duration>, failures: u32) -> Duration {
    retry_after.unwrap_or_else(|| {
        let exp = failures.saturating_sub(1).min(8);
        (BACKOFF_STEP * 2u32.pow(exp)).min(BACKOFF_CAP)
    })
}

/// Record the Retry-After hint for the fetch in progress (no-op outside a `CachedProvider` fetch).
pub fn record_retry_hint(hint: Option<Duration>) {
    let _ = RETRY_HINT.try_with(|c| c.set(hint));
}

/// Call on every reply to a provider's main request: on a 429 it records the Retry-After header for
/// the backoff.
pub fn note_retry_after(resp: &reqwest::Response) {
    note_slow_down(resp);
    if resp.status().as_u16() == 429 {
        record_retry_hint(retry_after_of(resp));
    }
}

fn retry_after_of(resp: &reqwest::Response) -> Option<Duration> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_retry_after(v, chrono::Utc::now()))
}

/// Whether a reply asks for fewer requests: a 429, or a Retry-After with any status. The inner
/// value is for how long, when it says so.
pub(crate) fn slow_down_of(resp: &reqwest::Response) -> Option<Option<Duration>> {
    let asked =
        resp.status().as_u16() == 429 || resp.headers().contains_key(reqwest::header::RETRY_AFTER);
    asked.then(|| retry_after_of(resp))
}

/// Call on the reply to a request beside the main one: its 429 is no failure of the fetch, but it
/// ends a faster refresh all the same.
pub(crate) fn note_slow_down(resp: &reqwest::Response) {
    if let Some(asked) = slow_down_of(resp) {
        let _ = SLOW_DOWN.try_with(|c| c.set(Some(c.get().flatten().max(asked))));
    }
}

/// A failed fetch. `fallback` is shown only when there is no cached value either (never persisted).
/// Boxed so the `Err` side of a fetch stays small.
#[derive(Clone, Debug)]
pub struct FetchError<T> {
    pub error: ProviderError,
    pub fallback: Option<Box<T>>,
}

impl<T> From<ProviderError> for FetchError<T> {
    fn from(error: ProviderError) -> Self {
        Self {
            error,
            fallback: None,
        }
    }
}

/// Deserialise a provider reply into its typed struct; anything else is `SchemaChanged`.
pub fn parse_reply<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ProviderError> {
    serde_json::from_slice(bytes).map_err(|e| {
        log::warn!("provider reply did not match its type: {e}");
        ProviderError::SchemaChanged
    })
}

/// Send a request and deserialise a 2xx JSON reply. 401/403 -> AuthRejected, 429 -> RateLimited,
/// other non-2xx -> Http(code), transport errors -> Network, wrong shape -> SchemaChanged.
/// Providers whose service uses other codes can map the reply themselves.
pub async fn fetch_json<T: DeserializeOwned>(
    req: reqwest::RequestBuilder,
) -> Result<T, ProviderError> {
    let resp = req.send().await.map_err(|e| {
        log::warn!("provider request failed: {}", e.without_url());
        ProviderError::Network
    })?;
    note_retry_after(&resp);
    let status = resp.status().as_u16();
    match status {
        401 | 403 => return Err(ProviderError::AuthRejected),
        429 => return Err(ProviderError::RateLimited),
        s if !(200..300).contains(&s) => return Err(ProviderError::Http(s)),
        _ => {}
    }
    let bytes = resp.bytes().await.map_err(|_| ProviderError::Network)?;
    parse_reply(&bytes)
}

// ---- JSON shapes (lib/types.ts) -------------------------------------------------------------

/// Result of one cached provider lookup (`ProviderResult` in lib/provider-cache.ts).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderResult<T> {
    pub usage: Option<T>,
    /// true when `usage` is last-known data from disk, not a live fetch
    pub stale: bool,
    pub cached_at: Option<i64>,
    pub auth_expired: bool,
    /// why the live fetch failed, as its kind string ("rate-limited", ...), or null
    pub error: Option<ProviderError>,
}

/// One signed-in account of Cursor, Grok Bot, Codex or Claude (`TrackedAccount` in lib/types.ts).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackedAccount<T> {
    pub id: String,
    pub label: Option<String>,
    pub active: bool,
    pub usage: Option<T>,
    pub stale: bool,
    pub cached_at: Option<i64>,
    pub auth_expired: bool,
    /// why the live fetch failed, as its kind string, or null
    pub error: Option<ProviderError>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// ---- usage-cache.json (lib/usage-cache.ts) --------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Cached<T> {
    pub data: T,
    pub saved_at: i64,
}

/// Last-known usage per provider section and account key: `{ section: { key: { savedAt, data } } }`.
pub struct UsageCache {
    file: PathBuf,
    state: AsyncMutex<Option<Map<String, Value>>>,
}

impl UsageCache {
    pub fn new(file: PathBuf) -> Self {
        Self {
            file,
            state: AsyncMutex::new(None),
        }
    }

    fn read_disk(&self) -> Map<String, Value> {
        match read_json(&self.file) {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        }
    }

    /// The cached value, or None when absent, null, or no longer of type `T`.
    pub async fn read<T: DeserializeOwned>(&self, section: &str, key: &str) -> Option<Cached<T>> {
        let mut state = self.state.lock().await;
        if state.is_none() {
            *state = Some(self.read_disk());
        }
        let entry = state.as_ref()?.get(section)?.get(key)?;
        let data = entry.get("data")?;
        if data.is_null() {
            return None;
        }
        let data = serde_json::from_value(data.clone()).ok()?;
        let saved_at = entry.get("savedAt").and_then(Value::as_i64).unwrap_or(0);
        Some(Cached { data, saved_at })
    }

    /// Store a good value and write the file at once, merged with what is on disk (newest entry
    /// wins) so other sections are never clobbered. Best-effort: a write error is only logged.
    /// When the data equals what is stored, only the in-memory `savedAt` moves on and the file is
    /// not rewritten. Returns whether the file was written.
    pub async fn write<T: Serialize>(&self, section: &str, key: &str, data: &T) -> bool {
        let Ok(data) = serde_json::to_value(data) else {
            return false;
        };
        let mut state = self.state.lock().await;
        if state.is_none() {
            *state = Some(self.read_disk());
        }
        let mine = state.as_mut().expect("loaded above");
        if !mine.get(section).is_some_and(Value::is_object) {
            mine.insert(section.to_string(), Value::Object(Map::new()));
        }
        let Some(Value::Object(s)) = mine.get_mut(section) else {
            return false;
        };
        if let Some(Value::Object(stored)) = s.get_mut(key) {
            if stored.get("data") == Some(&data) {
                stored.insert("savedAt".into(), Value::from(now_ms()));
                return false;
            }
        }
        s.insert(
            key.to_string(),
            serde_json::json!({ "savedAt": now_ms(), "data": data }),
        );
        let mut merged = self.read_disk();
        for (section, entries) in mine.iter() {
            let Some(entries) = entries.as_object() else {
                continue;
            };
            if !merged.get(section).is_some_and(Value::is_object) {
                merged.insert(section.clone(), Value::Object(Map::new()));
            }
            let Some(Value::Object(target)) = merged.get_mut(section) else {
                continue;
            };
            for (k, entry) in entries {
                let ours = entry.get("savedAt").and_then(Value::as_i64).unwrap_or(0);
                let theirs = target
                    .get(k)
                    .and_then(|t| t.get("savedAt"))
                    .and_then(Value::as_i64);
                if theirs.is_none_or(|t| t <= ours) {
                    target.insert(k.clone(), entry.clone());
                }
            }
        }
        if let Err(e) = write_json_atomic(&self.file, &merged) {
            log::warn!("usage cache write failed: {e}");
            return false;
        }
        true
    }

    /// Delete one cached entry from memory and disk (used when forgetting/removing an account).
    pub async fn remove(&self, section: &str, key: &str) {
        let mut state = self.state.lock().await;
        if let Some(mine) = state.as_mut() {
            if let Some(Value::Object(entries)) = mine.get_mut(section) {
                entries.remove(key);
            }
        }
        let mut disk = self.read_disk();
        let removed = disk
            .get_mut(section)
            .and_then(Value::as_object_mut)
            .is_some_and(|entries| entries.remove(key).is_some());
        if removed {
            if let Err(e) = write_json_atomic(&self.file, &disk) {
                log::warn!("usage cache remove write failed: {e}");
            }
        }
    }
}

// ---- cached provider (lib/provider-cache.ts) ------------------------------------------------

struct Memo<T> {
    at: Instant,
    ok: bool,
    result: ProviderResult<T>,
}

/// Whose limits a cache holds, and where they stand in a reply.
struct Meter<T> {
    provider: ProviderKind,
    limits: fn(&T, i64) -> Windows,
    pace: &'static Pace,
}

/// The caching policy every provider shares:
///  - successful results are reused for `ttl`, failures for `failure_ttl`;
///  - concurrent callers for one key share a single fetch (the second waits, then reuses it);
///  - on failure, the last good value from disk comes back marked stale.
///
/// Hold one per provider, e.g. `static CACHE: LazyLock<CachedProvider<CursorUsage>>`.
pub struct CachedProvider<T> {
    section: &'static str,
    ttl: Duration,
    failure_ttl: Duration,
    memo: Mutex<HashMap<String, Memo<T>>>,
    gates: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    backoff: Mutex<HashMap<String, Backoff>>,
    activity: fn() -> Activity,
    /// None: nothing is recorded (tests).
    meter: Option<Meter<T>>,
}

/// An account that got a 429: no network call before `until`.
#[derive(Clone, Copy, Debug)]
struct Backoff {
    until: Instant,
    failures: u32,
}

/// What the polling gate needs to know about the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Activity {
    /// time since the last keyboard or mouse input
    pub idle: Duration,
    /// the workstation is locked (lock screen or no input desktop)
    pub locked: bool,
}

/// The live user activity. Tests never read the real desktop, so they always see an active user.
fn current_activity() -> Activity {
    #[cfg(not(test))]
    {
        Activity {
            idle: crate::win::idle::idle_time(),
            locked: crate::win::idle::workstation_locked(),
        }
    }
    #[cfg(test)]
    {
        Activity::default()
    }
}

/// Nobody looks at the strip: no faster refresh.
fn is_away(activity: Activity) -> bool {
    activity.locked || activity.idle > IDLE_AFTER
}

/// Whether the user is away now, or the PC locked.
pub(crate) fn user_is_away() -> bool {
    is_away(current_activity())
}

/// After this long without input the user is away and polling slows down to this interval.
pub const IDLE_AFTER: Duration = Duration::from_secs(10 * 60);

/// How long a memoised result stays good: `base`, at least `IDLE_AFTER` while the user is idle
/// for longer than that, and forever while the workstation is locked (no fetch at all).
pub fn effective_ttl(base: Duration, idle: Duration, locked: bool) -> Duration {
    if locked {
        Duration::MAX
    } else if idle > IDLE_AFTER {
        base.max(IDLE_AFTER)
    } else {
        base
    }
}

impl<T> CachedProvider<T>
where
    T: Clone + Serialize + DeserializeOwned + Send,
{
    pub fn new(section: &'static str, ttl: Duration, failure_ttl: Option<Duration>) -> Self {
        Self {
            section,
            ttl,
            failure_ttl: failure_ttl.unwrap_or(ttl),
            memo: Mutex::new(HashMap::new()),
            gates: Mutex::new(HashMap::new()),
            backoff: Mutex::new(HashMap::new()),
            activity: current_activity,
            meter: None,
        }
    }

    /// Record the limits of every live reply in the usage history, and ask more often while they
    /// climb.
    pub fn metered(mut self, provider: ProviderKind) -> Self
    where
        T: HasLimits,
    {
        self.meter = Some(Meter {
            provider,
            limits: T::limits,
            pace: &PACE,
        });
        self
    }

    /// Replace the refresh pace, and with it its clock (tests).
    #[cfg(test)]
    fn with_pace(mut self, pace: &'static Pace) -> Self {
        if let Some(meter) = &mut self.meter {
            meter.pace = pace;
        }
        self
    }

    /// Replace the activity source (tests).
    #[cfg(test)]
    fn with_activity(mut self, activity: fn() -> Activity) -> Self {
        self.activity = activity;
        self
    }

    pub fn section(&self) -> &'static str {
        self.section
    }

    fn fresh(&self, key: &str, activity: Activity) -> Option<ProviderResult<T>> {
        let memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        let hit = memo.get(key)?;
        let climbs = self.meter.as_ref().and_then(|m| {
            m.pace
                .stands_for(m.provider, &log_id(key), is_away(activity))
        });
        let fresh = match climbs {
            Some(left) => !left.is_zero(),
            None if is_between_polls() => true,
            None => {
                let base = if hit.ok { self.ttl } else { self.failure_ttl };
                hit.at.elapsed() < effective_ttl(base, activity.idle, activity.locked)
            }
        };
        fresh.then(|| hit.result.clone())
    }

    /// The last good value from disk, marked stale, with `error` as the reason (or `fallback`
    /// when nothing is cached).
    async fn stale_from_cache(
        &self,
        cache: &UsageCache,
        key: &str,
        error: Option<ProviderError>,
        fallback: Option<Box<T>>,
    ) -> ProviderResult<T> {
        let auth_expired = error.is_some_and(ProviderError::is_auth_expired);
        match cache.read::<T>(self.section, key).await {
            Some(cached) => ProviderResult {
                usage: Some(cached.data),
                stale: true,
                cached_at: Some(cached.saved_at),
                auth_expired,
                error,
            },
            None => ProviderResult {
                usage: fallback.map(|b| *b),
                stale: false,
                cached_at: None,
                auth_expired,
                error,
            },
        }
    }

    /// Cached result for `key` (use "default" for one-account providers), fetching when expired.
    /// No network call while the workstation is locked or while the key is backing off a 429.
    pub async fn get<F, Fut>(&self, cache: &UsageCache, key: &str, fetch: F) -> ProviderResult<T>
    where
        F: FnOnce(String) -> Fut,
        Fut: Future<Output = Result<T, FetchError<T>>>,
    {
        let activity = (self.activity)();
        if let Some(hit) = self.fresh(key, activity) {
            return hit;
        }
        let gate = {
            let mut gates = self.gates.lock().unwrap_or_else(|e| e.into_inner());
            gates.entry(key.to_string()).or_default().clone()
        };
        let _in_flight = gate.lock().await;
        if let Some(hit) = self.fresh(key, activity) {
            return hit;
        }
        if activity.locked {
            // nothing memoised yet: show the disk cache, fetch once the user is back
            return self.stale_from_cache(cache, key, None, None).await;
        }
        let backing_off = self
            .backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .is_some_and(|b| Instant::now() < b.until);
        let (ok, result) = if backing_off {
            let result = self
                .stale_from_cache(cache, key, Some(ProviderError::RateLimited), None)
                .await;
            (false, result)
        } else {
            if let Some(m) = &self.meter {
                m.pace.asked(m.provider, &log_id(key));
            }
            let watched = RETRY_HINT.scope(std::cell::Cell::new(None), async {
                let outcome = fetch(key.to_string()).await;
                (
                    outcome,
                    RETRY_HINT.with(|c| c.get()),
                    SLOW_DOWN.with(|c| c.get()),
                )
            });
            let (outcome, hint, mut slow_down) =
                SLOW_DOWN.scope(std::cell::Cell::new(None), watched).await;
            if matches!(&outcome, Err(e) if e.error == ProviderError::RateLimited) {
                slow_down = slow_down.or(Some(hint));
            }
            let result = match outcome {
                Ok(data) => {
                    self.backoff
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(key);
                    cache.write(self.section, key, &data).await;
                    self.note_limits(cache, key, &data).await;
                    let result = ProviderResult {
                        usage: Some(data),
                        stale: false,
                        cached_at: None,
                        auth_expired: false,
                        error: None,
                    };
                    (true, result)
                }
                Err(FetchError { error, fallback }) => {
                    if let Some(m) = &self.meter {
                        m.pace.failed(m.provider, &log_id(key));
                    }
                    if error == ProviderError::RateLimited {
                        let mut backoff = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
                        let failures = backoff.get(key).map_or(0, |b| b.failures) + 1;
                        let delay = backoff_delay(hint, failures);
                        backoff.insert(
                            key.to_string(),
                            Backoff {
                                until: Instant::now() + delay,
                                failures,
                            },
                        );
                        log::info!(
                            "{} [{}]: rate-limited, no fetch for {}s",
                            self.section,
                            log_id(key),
                            delay.as_secs()
                        );
                    } else {
                        log::info!("{} [{}]: {error}", self.section, log_id(key));
                    }
                    let result = self
                        .stale_from_cache(cache, key, Some(error), fallback)
                        .await;
                    (false, result)
                }
            };
            if let (Some(m), Some(retry_after)) = (&self.meter, slow_down) {
                m.pace.slow_down(m.provider, retry_after);
            }
            result
        };
        self.memo.lock().unwrap_or_else(|e| e.into_inner()).insert(
            key.to_string(),
            Memo {
                at: Instant::now(),
                ok,
                result: result.clone(),
            },
        );
        result
    }

    /// The one place every provider's percentages are recorded and watched: called for a live reply
    /// only, once per reply, never for a cached or stale value.
    async fn note_limits(&self, cache: &UsageCache, key: &str, data: &T) {
        let Some(meter) = &self.meter else {
            return;
        };
        let now = now_ms();
        let windows = (meter.limits)(data, now);
        if windows.is_empty() {
            return;
        }
        meter.pace.read(meter.provider, &log_id(key), &windows);
        let reading = history::Reading {
            t: now,
            p: meter.provider.key_prefix().to_string(),
            a: log_id(key),
            w: windows,
        };
        let file = cache.file.with_file_name(history::HISTORY_FILE);
        // once an hour this also rewrites the file
        let _ = tokio::task::spawn_blocking(move || history::append(&file, &reading, now)).await;
    }

    /// End a key's 429 backoff early (tests).
    #[cfg(test)]
    fn expire_backoff(&self, key: &str) {
        if let Some(b) = self
            .backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(key)
        {
            b.until = Instant::now();
        }
    }

    /// Forget the memo for one key, or all keys, so the next `get` fetches again.
    pub fn invalidate(&self, key: Option<&str>) {
        let mut memo = self.memo.lock().unwrap_or_else(|e| e.into_inner());
        match key {
            Some(k) => {
                memo.remove(k);
            }
            None => memo.clear(),
        }
    }
}

// ---- seen-accounts.json (lib/seen-accounts.ts) ----------------------------------------------

/// An account identity this monitor has seen. Tokens are never stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenAccount {
    pub id: String,
    pub label: Option<String>,
}

const MAX_SEEN: usize = 50;
const MAX_ID: usize = 320;

fn normalize_id(id: &str) -> String {
    id.trim().to_lowercase()
}

fn clean_label(label: Option<&str>) -> Option<String> {
    let t = label?.trim();
    (!t.is_empty()).then(|| t.chars().take(MAX_ID).collect())
}

/// Keep the newest `MAX_SEEN` entries (the end of the list).
fn keep_newest(mut list: Vec<SeenAccount>) -> Vec<SeenAccount> {
    if list.len() > MAX_SEEN {
        list.drain(..list.len() - MAX_SEEN);
    }
    list
}

pub struct SeenAccounts {
    file: PathBuf,
    lock: AsyncMutex<()>,
}

impl SeenAccounts {
    pub fn new(file: PathBuf) -> Self {
        Self {
            file,
            lock: AsyncMutex::new(()),
        }
    }

    fn roster(&self) -> Vec<(String, Vec<SeenAccount>)> {
        let Some(Value::Object(map)) = read_json(&self.file) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (provider, rows) in map {
            let Value::Array(rows) = rows else { continue };
            if provider.is_empty() || provider.chars().count() > 32 {
                continue;
            }
            let mut seen = HashSet::new();
            let mut list = Vec::new();
            for row in rows {
                let id = row
                    .get("id")
                    .and_then(Value::as_str)
                    .map(normalize_id)
                    .unwrap_or_default();
                if id.is_empty() || id.chars().count() > MAX_ID || !seen.insert(id.clone()) {
                    continue;
                }
                let label = clean_label(row.get("label").and_then(Value::as_str));
                list.push(SeenAccount { id, label });
            }
            out.push((provider, keep_newest(list)));
        }
        out
    }

    pub fn remembered(&self, provider: &str) -> Vec<SeenAccount> {
        self.roster()
            .into_iter()
            .find(|(p, _)| p == provider)
            .map(|(_, list)| list)
            .unwrap_or_default()
    }

    /// Drop identities that turned out to be another one (a "Claude desktop" row whose email is
    /// now known).
    pub async fn forget(&self, provider: &str, ids: &[String]) {
        let ids: HashSet<String> = ids.iter().map(|id| normalize_id(id)).collect();
        if ids.is_empty() {
            return;
        }
        let _guard = self.lock.lock().await;
        let mut roster = self.roster();
        let Some((_, list)) = roster.iter_mut().find(|(p, _)| p == provider) else {
            return;
        };
        let before = list.len();
        list.retain(|a| !ids.contains(&a.id));
        if list.len() == before {
            return;
        }
        self.write(roster);
    }

    fn write(&self, roster: Vec<(String, Vec<SeenAccount>)>) {
        let out: Map<String, Value> = roster
            .into_iter()
            .map(|(p, list)| {
                (
                    p,
                    serde_json::to_value(list).unwrap_or(Value::Array(Vec::new())),
                )
            })
            .collect();
        if let Err(e) = write_json_atomic(&self.file, &out) {
            log::warn!("seen-accounts write failed: {e}");
        }
    }

    /// Add identities. Labels fill in when learned; an existing label is kept if the new one is empty.
    pub async fn remember(&self, provider: &str, accounts: &[SeenAccount]) {
        let incoming: Vec<SeenAccount> = accounts
            .iter()
            .map(|a| SeenAccount {
                id: normalize_id(&a.id),
                label: clean_label(a.label.as_deref()),
            })
            .filter(|a| !a.id.is_empty() && a.id.chars().count() <= MAX_ID)
            .collect();
        if incoming.is_empty() {
            return;
        }
        let _guard = self.lock.lock().await;
        let mut roster = self.roster();
        let idx = match roster.iter().position(|(p, _)| p == provider) {
            Some(i) => i,
            None => {
                roster.push((provider.to_string(), Vec::new()));
                roster.len() - 1
            }
        };
        let list = &mut roster[idx].1;
        let mut changed = false;
        for account in incoming {
            match list.iter_mut().find(|a| a.id == account.id) {
                Some(prev) => {
                    let label = account.label.or_else(|| prev.label.clone());
                    if prev.label != label {
                        prev.label = label;
                        changed = true;
                    }
                }
                None => {
                    list.push(account);
                    changed = true;
                }
            }
        }
        if !changed {
            return;
        }
        // The old code kept the oldest 50 (`slice(0, 50)`); keep the newest instead.
        *list = keep_newest(std::mem::take(list));
        self.write(roster);
    }
}

// ---- account keys (lib/account-key.ts) ------------------------------------------------------

/// Settings key for one account, prefixed so it cannot collide with an OpenCode email.
pub fn account_key(provider: &str, id: &str) -> String {
    format!("{provider}:{}", id.trim().to_lowercase())
}

pub fn is_account_hidden(disabled: &[String], provider: &str, id: &str) -> bool {
    let key = account_key(provider, id);
    disabled.contains(&key)
}

// ---- tracked accounts (lib/tracked-accounts.ts) ---------------------------------------------

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A sign-in the provider's app holds right now.
pub struct LiveAccount<'a, T> {
    pub id: String,
    pub label: Option<String>,
    pub active: bool,
    /// usually `Box::pin(CACHE.get(&core.cache, &id, fetch))`
    pub load: BoxFuture<'a, ProviderResult<T>>,
    /// Email or name learned from the usage payload, once a fetch succeeds.
    pub label_from: Option<fn(&T) -> Option<String>>,
}

/// Live sign-ins plus every account seen before. Accounts the app is no longer signed into keep
/// their last cached reading and are not fetched again. Live loads run one after another.
pub async fn collect_accounts<'a, T>(
    seen: &SeenAccounts,
    cache: &UsageCache,
    provider: &str,
    section: &str,
    live: Vec<LiveAccount<'a, T>>,
) -> Vec<TrackedAccount<T>>
where
    T: Clone + DeserializeOwned,
{
    let mut usable: Vec<LiveAccount<'a, T>> = live
        .into_iter()
        .map(|mut a| {
            a.id = normalize_id(&a.id);
            a
        })
        .filter(|a| !a.id.is_empty())
        .collect();
    let remember: Vec<SeenAccount> = usable
        .iter()
        .map(|a| SeenAccount {
            id: a.id.clone(),
            label: a.label.clone(),
        })
        .collect();
    seen.remember(provider, &remember).await;
    let mut ids = seen.remembered(provider);
    for a in &usable {
        if !ids.iter().any(|s| s.id == a.id) {
            ids.push(SeenAccount {
                id: a.id.clone(),
                label: a.label.clone(),
            });
        }
    }
    let live_ids: HashSet<String> = usable.iter().map(|a| a.id.clone()).collect();
    let single = ids.len() == 1;

    let mut rows = Vec::with_capacity(ids.len());
    for entry in &ids {
        let Some(pos) = usable.iter().position(|a| a.id == entry.id) else {
            let cached = cache.read::<T>(section, &entry.id).await;
            rows.push(TrackedAccount {
                id: entry.id.clone(),
                label: entry.label.clone(),
                active: false,
                stale: cached.is_some(),
                cached_at: cached.as_ref().map(|c| c.saved_at),
                usage: cached.map(|c| c.data),
                auth_expired: false,
                error: None,
            });
            continue;
        };
        let current = usable.swap_remove(pos);
        let result = current.load.await;
        let mut usage = result.usage;
        let mut stale = result.stale;
        let mut cached_at = result.cached_at;
        // Older builds cached the single active account under "default".
        if usage.is_none() && single {
            if let Some(legacy) = cache.read::<T>(section, "default").await {
                usage = Some(legacy.data);
                stale = true;
                cached_at = Some(legacy.saved_at);
            }
        }
        let learned = current
            .label_from
            .and_then(|f| usage.as_ref().and_then(f))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let label = learned.or(current.label).or_else(|| entry.label.clone());
        rows.push(TrackedAccount {
            id: entry.id.clone(),
            label,
            active: current.active,
            usage,
            stale,
            cached_at,
            auth_expired: result.auth_expired,
            error: result.error,
        });
    }

    let learned: Vec<SeenAccount> = rows
        .iter()
        .filter(|r| r.label.is_some() && live_ids.contains(&r.id))
        .map(|r| SeenAccount {
            id: r.id.clone(),
            label: r.label.clone(),
        })
        .collect();
    if !learned.is_empty() {
        seen.remember(provider, &learned).await;
    }

    rows.sort_by(|a, b| {
        b.active.cmp(&a.active).then_with(|| {
            let la = a.label.as_deref().unwrap_or(&a.id).to_lowercase();
            let lb = b.label.as_deref().unwrap_or(&b.id).to_lowercase();
            la.cmp(&lb)
        })
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "usagedeck-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Usage {
        percent_used: f64,
    }

    impl HasLimits for Usage {
        fn limits(&self, _now_ms: i64) -> Windows {
            let reading = history::WindowReading {
                pct: self.percent_used,
                resets_at: None,
            };
            Windows::from([("weekly".to_string(), reading)])
        }
    }

    #[tokio::test]
    async fn only_live_replies_are_recorded_once_each_and_without_a_name() {
        let dir = temp_dir("metered");
        let cache = UsageCache::new(dir.join("usage-cache.json"));
        let file = dir.join(history::HISTORY_FILE);
        let provider: CachedProvider<Usage> =
            CachedProvider::new("grokbot", Duration::from_secs(60), None)
                .metered(ProviderKind::Grok);
        let live = |pct: f64| move |_| async move { Ok(Usage { percent_used: pct }) };

        provider.get(&cache, "a@x.com", live(10.0)).await;
        // from the memo
        provider.get(&cache, "a@x.com", live(11.0)).await;
        assert_eq!(history::load_all(&file).len(), 1);

        // a failure shows the last good value: not a reading
        provider.invalidate(None);
        let stale = provider
            .get(&cache, "a@x.com", |_| async {
                Err(ProviderError::Network.into())
            })
            .await;
        assert!(stale.stale && stale.usage.is_some());
        assert_eq!(history::load_all(&file).len(), 1);

        provider.invalidate(None);
        provider.get(&cache, "a@x.com", live(12.0)).await;
        provider.get(&cache, "b@x.com", live(5.0)).await;
        let all = history::load_all(&file);
        let got: Vec<_> = all
            .iter()
            .map(|r| (r.p.as_str(), r.a.clone(), r.w["weekly"].pct))
            .collect();
        assert_eq!(
            got,
            [
                ("grok", log_id("a@x.com"), 10.0),
                ("grok", log_id("a@x.com"), 12.0),
                ("grok", log_id("b@x.com"), 5.0),
            ]
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains('@') && !text.contains("x.com"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn cache_keeps_last_good_on_failure_and_invalid_reply() {
        let dir = temp_dir("cache");
        let cache = UsageCache::new(dir.join("usage-cache.json"));
        let provider: CachedProvider<Usage> =
            CachedProvider::new("test", Duration::from_secs(60), None);

        let good = provider
            .get(&cache, "a@x.com", |_| async {
                parse_reply::<Usage>(br#"{"percentUsed": 42.0}"#).map_err(FetchError::from)
            })
            .await;
        assert_eq!(good.usage, Some(Usage { percent_used: 42.0 }));
        assert!(!good.stale);

        // within the TTL the memo answers without fetching
        let memo = provider
            .get(&cache, "a@x.com", |_| async { panic!("must not fetch") })
            .await;
        assert_eq!(memo, good);

        // invalid reply: does not deserialise, so it is a failure and the cache keeps 42
        provider.invalidate(Some("a@x.com"));
        let invalid = provider
            .get(&cache, "a@x.com", |_| async {
                parse_reply::<Usage>(br#"{"percentUsed": null}"#).map_err(FetchError::from)
            })
            .await;
        assert_eq!(invalid.usage, Some(Usage { percent_used: 42.0 }));
        assert!(invalid.stale);
        assert!(invalid.cached_at.is_some());
        assert_eq!(invalid.error, Some(ProviderError::SchemaChanged));

        // failed fetch (auth rejected) after a restart: last good value comes from disk
        let cache2 = UsageCache::new(dir.join("usage-cache.json"));
        let provider2: CachedProvider<Usage> =
            CachedProvider::new("test", Duration::from_secs(60), None);
        let failed = provider2
            .get(&cache2, "a@x.com", |_| async {
                Err(ProviderError::AuthRejected.into())
            })
            .await;
        assert_eq!(failed.usage, Some(Usage { percent_used: 42.0 }));
        assert!(failed.stale && failed.auth_expired);

        // nothing cached: the fallback is shown, not persisted
        let fresh = provider2
            .get(&cache2, "b@x.com", |_| async {
                Err(FetchError {
                    error: ProviderError::Network,
                    fallback: Some(Box::new(Usage { percent_used: 0.0 })),
                })
            })
            .await;
        assert_eq!(fresh.usage, Some(Usage { percent_used: 0.0 }));
        assert!(!fresh.stale);
        assert!(cache2.read::<Usage>("test", "b@x.com").await.is_none());

        let disk = read_json(&dir.join("usage-cache.json")).unwrap();
        assert_eq!(
            disk["test"]["a@x.com"]["data"],
            json!({ "percentUsed": 42.0 })
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn seen_accounts_keep_newest_50() {
        let dir = temp_dir("seen");
        let seen = SeenAccounts::new(dir.join("seen-accounts.json"));
        for i in 0..60 {
            seen.remember(
                "cursor",
                &[SeenAccount {
                    id: format!("User{i}@X.com"),
                    label: None,
                }],
            )
            .await;
        }
        let list = seen.remembered("cursor");
        assert_eq!(list.len(), 50);
        assert_eq!(list.first().unwrap().id, "user10@x.com");
        assert_eq!(list.last().unwrap().id, "user59@x.com");

        // a label fills in; an empty label never erases it
        seen.remember(
            "cursor",
            &[SeenAccount {
                id: "user59@x.com".into(),
                label: Some(" Name ".into()),
            }],
        )
        .await;
        seen.remember(
            "cursor",
            &[SeenAccount {
                id: "user59@x.com".into(),
                label: Some("  ".into()),
            }],
        )
        .await;
        assert_eq!(
            seen.remembered("cursor").last().unwrap().label.as_deref(),
            Some("Name")
        );
        assert!(seen.remembered("grok").is_empty());

        // forget drops only the named ids, of that provider only
        seen.forget("cursor", &["USER59@x.com".into(), "nobody".into()])
            .await;
        let list = seen.remembered("cursor");
        assert_eq!(list.len(), 49);
        assert_eq!(list.last().unwrap().id, "user58@x.com");
        seen.forget("grok", &["user58@x.com".into()]).await;
        assert_eq!(seen.remembered("cursor").len(), 49);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn account_keys() {
        assert_eq!(account_key("codex", "  A@B.com "), "codex:a@b.com");
        assert!(is_account_hidden(&["claude:x".to_string()], "claude", "X"));
    }

    #[test]
    fn retry_after_parse_and_exponential_schedule() {
        let now = chrono::DateTime::parse_from_rfc3339("2015-10-21T07:28:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            parse_retry_after("120", now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(parse_retry_after(" 0 ", now), Some(Duration::from_secs(0)));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:30:30 GMT", now),
            Some(Duration::from_secs(150))
        );
        // a date in the past means "now"
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:00:00 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("-5", now), None);
        // absurd hints are capped
        assert_eq!(parse_retry_after("999999", now), Some(MAX_RETRY_AFTER));

        let min = |m: u64| Duration::from_secs(m * 60);
        let schedule: Vec<Duration> = (1..=7).map(|n| backoff_delay(None, n)).collect();
        assert_eq!(
            schedule,
            vec![min(1), min(2), min(4), min(8), min(15), min(15), min(15)]
        );
        assert_eq!(backoff_delay(None, 1000), min(15));
        // the server's hint wins over the schedule
        assert_eq!(
            backoff_delay(Some(Duration::from_secs(30)), 4),
            Duration::from_secs(30)
        );
    }

    #[tokio::test]
    async fn no_network_during_backoff_then_reset_on_success() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = temp_dir("backoff");
        let cache = UsageCache::new(dir.join("usage-cache.json"));
        // zero TTL: only the backoff can keep a call off the network
        let provider: CachedProvider<Usage> = CachedProvider::new("test", Duration::ZERO, None);
        let calls = AtomicUsize::new(0);
        let good = |calls: &AtomicUsize| -> Result<Usage, FetchError<Usage>> {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(Usage { percent_used: 7.0 })
        };
        let limited =
            |calls: &AtomicUsize, hint: Option<Duration>| -> Result<Usage, FetchError<Usage>> {
                calls.fetch_add(1, Ordering::SeqCst);
                record_retry_hint(hint);
                Err(ProviderError::RateLimited.into())
            };

        provider.get(&cache, "k", |_| async { good(&calls) }).await;
        let r = provider
            .get(&cache, "k", |_| async {
                limited(&calls, Some(Duration::from_secs(90)))
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(r.error, Some(ProviderError::RateLimited));
        {
            let b = provider.backoff.lock().unwrap()["k"];
            assert_eq!(b.failures, 1);
            let left = b.until - Instant::now();
            assert!(left > Duration::from_secs(85) && left <= Duration::from_secs(90));
        }

        // during the backoff: cached value, stale, rate-limited, and no call
        for _ in 0..3 {
            let r = provider.get(&cache, "k", |_| async { good(&calls) }).await;
            assert_eq!(r.usage, Some(Usage { percent_used: 7.0 }));
            assert!(r.stale);
            assert_eq!(r.error, Some(ProviderError::RateLimited));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // other keys are not held back
        provider
            .get(&cache, "other", |_| async { good(&calls) })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // a second 429 without a hint: the exponential schedule, step 2
        provider.expire_backoff("k");
        provider
            .get(&cache, "k", |_| async { limited(&calls, None) })
            .await;
        {
            let b = provider.backoff.lock().unwrap()["k"];
            assert_eq!(b.failures, 2);
            let left = b.until - Instant::now();
            assert!(left > Duration::from_secs(115) && left <= Duration::from_secs(120));
        }

        // success resets the schedule
        provider.expire_backoff("k");
        let ok = provider.get(&cache, "k", |_| async { good(&calls) }).await;
        assert!(!ok.stale && ok.error.is_none());
        assert!(!provider.backoff.lock().unwrap().contains_key("k"));
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn effective_ttl_gate() {
        let base = Duration::from_secs(30);
        let min = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(effective_ttl(base, Duration::ZERO, false), base);
        assert_eq!(effective_ttl(base, min(10), false), base);
        assert_eq!(effective_ttl(base, min(11), false), min(10));
        // a base longer than the idle floor is kept
        assert_eq!(effective_ttl(min(20), min(11), false), min(20));
        assert_eq!(effective_ttl(base, Duration::ZERO, true), Duration::MAX);
        assert_eq!(effective_ttl(base, min(60), true), Duration::MAX);
    }

    #[tokio::test]
    async fn locked_or_idle_user_is_served_from_memory() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = temp_dir("gate");
        let cache = UsageCache::new(dir.join("usage-cache.json"));
        let calls = AtomicUsize::new(0);
        let fetch = |calls: &AtomicUsize| -> Result<Usage, FetchError<Usage>> {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(Usage { percent_used: 1.0 })
        };

        // locked: never fetch, even with nothing memoised; the disk cache is shown
        cache.write("test", "k", &Usage { percent_used: 3.0 }).await;
        let locked: CachedProvider<Usage> = CachedProvider::new("test", Duration::ZERO, None)
            .with_activity(|| Activity {
                idle: Duration::ZERO,
                locked: true,
            });
        let r = locked.get(&cache, "k", |_| async { fetch(&calls) }).await;
        assert_eq!(r.usage, Some(Usage { percent_used: 3.0 }));
        assert!(r.stale);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // idle 11 minutes: a 0 s TTL becomes 10 minutes, so the second call is memoised
        let idle: CachedProvider<Usage> = CachedProvider::new("test", Duration::ZERO, None)
            .with_activity(|| Activity {
                idle: Duration::from_secs(11 * 60),
                locked: false,
            });
        idle.get(&cache, "k", |_| async { fetch(&calls) }).await;
        idle.get(&cache, "k", |_| async { fetch(&calls) }).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cache_file_is_rewritten_only_when_data_changes() {
        let dir = temp_dir("unchanged");
        let file = dir.join("usage-cache.json");
        let cache = UsageCache::new(file.clone());
        assert!(cache.write("test", "k", &Usage { percent_used: 5.0 }).await);
        let first = std::fs::read_to_string(&file).unwrap();
        // drop a marker: an unchanged write must leave the file alone
        std::fs::write(&file, first.replace("5.0", "5.0 ")).unwrap();
        let marked = std::fs::read_to_string(&file).unwrap();
        assert!(!cache.write("test", "k", &Usage { percent_used: 5.0 }).await);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), marked);
        // savedAt still moves on in memory
        assert!(cache.read::<Usage>("test", "k").await.is_some());
        // changed data is written
        assert!(cache.write("test", "k", &Usage { percent_used: 6.0 }).await);
        assert_eq!(
            read_json(&file).unwrap()["test"]["k"]["data"],
            json!({ "percentUsed": 6.0 })
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn errors_serialise_as_kinds_and_logs_hide_ids() {
        let row = TrackedAccount::<Usage> {
            id: "a@x.com".into(),
            label: None,
            active: true,
            usage: None,
            stale: false,
            cached_at: None,
            auth_expired: false,
            error: Some(ProviderError::Http(503)),
        };
        assert_eq!(serde_json::to_value(&row).unwrap()["error"], "http");
        let none = TrackedAccount { error: None, ..row };
        assert_eq!(serde_json::to_value(&none).unwrap()["error"], Value::Null);
        assert_eq!(
            serde_json::to_value(ProviderError::MissingCredentials).unwrap(),
            "missing-credentials"
        );
        assert_eq!(ProviderError::RateLimited.kind(), "rate-limited");
        assert_eq!(ProviderError::SignInUnreadable.kind(), "sign-in-unreadable");
        let id = log_id("Someone@Example.com");
        assert_eq!(id.len(), 8);
        assert_eq!(id, log_id(" someone@example.com"));
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(id, log_id("other@example.com"));
    }

    /// A rejected sign-in is neither remembered nor final: the next poll fetches again, and the
    /// card's `authExpired` always describes that latest attempt.
    #[tokio::test]
    async fn a_rejection_is_retried_and_only_the_latest_attempt_marks_auth_expired() {
        let dir = temp_dir("retry");
        let cache = UsageCache::new(dir.join("usage-cache.json"));
        let provider: CachedProvider<Usage> = CachedProvider::new("test", Duration::ZERO, None);
        let fetches = std::sync::atomic::AtomicU32::new(0);
        let attempt = |outcome: Result<Usage, ProviderError>| {
            let fetches = &fetches;
            let (provider, cache) = (&provider, &cache);
            async move {
                provider
                    .get(cache, "a@x.com", |_| async move {
                        fetches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        outcome.map_err(FetchError::from)
                    })
                    .await
            }
        };

        attempt(Ok(Usage { percent_used: 20.0 })).await;
        let rejected = attempt(Err(ProviderError::AuthRejected)).await;
        assert!(rejected.auth_expired && rejected.stale);

        for later in [
            ProviderError::Locked,
            ProviderError::Network,
            ProviderError::Http(503),
            ProviderError::SchemaChanged,
            ProviderError::SignInUnreadable,
        ] {
            let row = attempt(Err(later)).await;
            assert!(!row.auth_expired, "{later} is not a rejected sign-in");
            assert_eq!(row.error, Some(later));
            assert_eq!(row.usage, Some(Usage { percent_used: 20.0 }));
        }
        let again = attempt(Err(ProviderError::AuthRejected)).await;
        assert!(again.auth_expired);
        let fresh = attempt(Ok(Usage {
            percent_used: 100.0,
        }))
        .await;
        assert!(!fresh.auth_expired && !fresh.stale && fresh.error.is_none());
        assert_eq!(fetches.load(std::sync::atomic::Ordering::Relaxed), 9);
        let _ = std::fs::remove_dir_all(dir);
    }
}
