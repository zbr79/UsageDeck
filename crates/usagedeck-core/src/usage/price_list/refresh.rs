//! Keeps the price list fresh: one background thread that asks GitHub for a newer one about once a
//! day, and sooner when a model without a price is in use.

use super::public::{self, boil_down};
use super::{built_in, put_to_use, PriceFile};
use crate::store::write_file_atomic;
use flate2::read::GzDecoder;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, ETAG, IF_NONE_MATCH};
use reqwest::StatusCode;
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PRICES_FILE: &str = "model-prices.json";
/// A plain name: the request says nothing about this PC or its user.
const USER_AGENT: &str = "UsageDeck";

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
/// The app has better things to do while it starts.
const FIRST_CHECK: i64 = MINUTE;
const INTERVAL: i64 = 24 * HOUR;
/// Spread over this much, so that not every copy asks at the same minute.
const JITTER: i64 = 3 * HOUR;
/// The least time between two checks, for a new model and for a restart.
const SOONEST: i64 = 6 * HOUR;
/// After a failure, longer each time.
const PAUSES: [i64; 5] = [10 * MINUTE, 30 * MINUTE, 2 * HOUR, 6 * HOUR, 24 * HOUR];
/// The clock is looked at this often: a long wait does not count the time a laptop sleeps.
const NAP: Duration = Duration::from_secs(10 * 60);

/// The list is 7 MB of text, 0.4 MB on the way here. Far more is not our list.
const MAX_TEXT: usize = 48 * 1024 * 1024;
/// Our own file: well under 200 KB.
const MAX_FILE: u64 = 4 * 1024 * 1024;

// ---- models without a price --------------------------------------------------------------------

#[derive(Default)]
struct Missing {
    /// Seen since the last check: a reason to check again soon.
    new: HashSet<String>,
    /// The newest list does not have them either.
    known: HashSet<String>,
}

const MAX_MISSING: usize = 200;
static MISSING: LazyLock<Mutex<Missing>> = LazyLock::new(Mutex::default);
static WAKE: Condvar = Condvar::new();

fn lock_missing() -> MutexGuard<'static, Missing> {
    MISSING.lock().unwrap_or_else(|e| e.into_inner())
}

/// `model` is in use and has no price.
pub(super) fn missing(model: &str) {
    // "<synthetic>", "auto", "default": not models, no list will ever have them
    if model.len() > super::MAX_ID_LEN
        || model.starts_with('<')
        || !model.bytes().any(|b| b.is_ascii_digit())
    {
        return;
    }
    let mut m = lock_missing();
    if m.known.contains(model) || m.new.contains(model) || m.new.len() >= MAX_MISSING {
        return;
    }
    m.new.insert(model.to_string());
    WAKE.notify_all();
}

/// The list was just checked: what it does not have now is not asked for again and again.
fn missing_checked(asked_for: HashSet<String>) {
    let mut m = lock_missing();
    m.new.retain(|model| !asked_for.contains(model));
    if m.known.len() < MAX_MISSING {
        m.known.extend(asked_for);
    }
}

// ---- when to check -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Schedule {
    started: i64,
    /// The last successful check, 0 for never.
    checked: i64,
    /// The last failed attempt and how many failed in a row.
    failed: Option<(i64, usize)>,
    jitter: i64,
}

impl Schedule {
    /// The time of the next check. `missing`: a model without a price came into use.
    fn next(&self, now: i64, missing: bool) -> i64 {
        // a clock that was set back would otherwise put the next check off for that long
        let checked = if self.checked > now { 0 } else { self.checked };
        let due = match self.failed {
            Some((at, times)) if at <= now => {
                at + PAUSES[times.clamp(1, PAUSES.len()) - 1] + self.jitter / 20
            }
            _ if missing || checked < self.started => checked + SOONEST,
            _ => checked + INTERVAL + self.jitter,
        };
        due.max(self.started + FIRST_CHECK)
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

// ---- the request -------------------------------------------------------------------------------

enum Reply {
    Unchanged,
    New { text: Vec<u8>, etag: Option<String> },
}

async fn download(client: reqwest::ClientBuilder, etag: Option<&str>) -> Result<Reply, String> {
    let network = |e: reqwest::Error| format!("network: {}", e.without_url());
    let client = client
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(network)?;
    let mut request = client.get(public::URL).header(ACCEPT_ENCODING, "gzip");
    if let Some(etag) = etag {
        request = request.header(IF_NONE_MATCH, etag);
    }
    let mut reply = request.send().await.map_err(network)?;
    match reply.status() {
        StatusCode::OK => {}
        StatusCode::NOT_MODIFIED if etag.is_some() => return Ok(Reply::Unchanged),
        other => return Err(format!("HTTP {}", other.as_u16())),
    }
    let header = |name| {
        let value: &reqwest::header::HeaderValue = reply.headers().get(name)?;
        value.to_str().ok().map(str::to_string)
    };
    let etag = header(ETAG).filter(|t| t.len() <= 200);
    let zipped = header(CONTENT_ENCODING).is_some_and(|e| e.eq_ignore_ascii_case("gzip"));
    let mut body = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(network)? {
        if body.len() + chunk.len() > MAX_TEXT {
            return Err("too large".into());
        }
        body.extend_from_slice(&chunk);
    }
    let text = if zipped {
        unzip(&body, MAX_TEXT)?
    } else {
        body
    };
    Ok(Reply::New { text, etag })
}

fn unzip(body: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    let mut text = Vec::new();
    GzDecoder::new(body)
        .take(limit as u64 + 1)
        .read_to_end(&mut text)
        .map_err(|_| "damaged on the way".to_string())?;
    if text.len() > limit {
        return Err("too large".into());
    }
    Ok(text)
}

/// Ask for a newer list than `last` and check it. None: `last` is the newest.
async fn fetch(
    client: reqwest::ClientBuilder,
    last: &PriceFile,
) -> Result<Option<PriceFile>, String> {
    match download(client, last.etag.as_deref()).await? {
        Reply::Unchanged => Ok(None),
        Reply::New { text, etag } => boil_down(&text, last, etag, now_ms()).map(Some),
    }
}

// ---- the saved file ----------------------------------------------------------------------------

fn load(dir: &Path) -> Option<PriceFile> {
    let file = dir.join(PRICES_FILE);
    if std::fs::metadata(&file).ok()?.len() > MAX_FILE {
        return None;
    }
    PriceFile::parse(&std::fs::read(file).ok()?)
}

fn save(dir: &Path, file: &PriceFile) {
    let saved = file
        .to_text()
        .map_err(std::io::Error::from)
        .and_then(|text| write_file_atomic(&dir.join(PRICES_FILE), text.as_bytes()));
    if let Err(e) = saved {
        log::warn!("prices: list not saved: {e}");
    }
}

/// The saved list, or the built-in one where that is newer: right after an update of the app, or
/// when there is no saved one that can be used.
fn newest(dir: &Path) -> PriceFile {
    let built_in = built_in();
    match load(dir) {
        Some(saved) if saved.fetched >= built_in.fetched => saved,
        // nothing gets lost: the prices the old file has and the built-in one lacks stay
        Some(saved) => {
            let mut file = built_in.clone();
            for (key, row) in saved.models {
                file.models.entry(key).or_insert(row);
            }
            file
        }
        None => built_in.clone(),
    }
}

/// Use the list saved in `dir` (the app data folder), once per process. Does not touch the network.
pub fn use_saved(dir: &Path) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| put_to_use(&newest(dir)));
}

/// Keep the list in `dir` fresh, on one background thread for the life of the app. Calling it again
/// does nothing. Not for demo mode: this is what goes to the network.
pub fn start(dir: &Path) {
    static ONCE: Once = Once::new();
    use_saved(dir);
    let dir = dir.to_path_buf();
    ONCE.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("usagedeck-prices".into())
            .spawn(move || run(dir));
        if let Err(e) = spawned {
            log::warn!("prices: thread not started: {e}");
        }
    });
}

fn run(dir: PathBuf) {
    let mut last = newest(&dir);
    let started = now_ms();
    let mut plan = Schedule {
        started,
        checked: last.checked,
        failed: None,
        // the time of the start is as good as a random number here
        jitter: started % JITTER,
    };
    loop {
        let asked_for = wait_until_due(&plan);
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
            .and_then(|rt| rt.block_on(fetch(crate::hardened_http(), &last)));
        let now = now_ms();
        match result {
            Ok(newer) => {
                match newer {
                    Some(newer) => {
                        log::info!("prices: new list with {} models", newer.listed);
                        last = newer;
                    }
                    None => log::debug!("prices: list is the newest"),
                }
                last.checked = now;
                save(&dir, &last);
                put_to_use(&last);
                missing_checked(asked_for);
                plan.checked = now;
                plan.failed = None;
            }
            Err(e) => {
                let times = plan.failed.map_or(1, |(_, n)| n + 1);
                plan.failed = Some((now, times));
                let minutes = (plan.next(now, false) - now) / MINUTE;
                log::warn!("prices: list not updated: {e}; next try in {minutes} min");
            }
        }
    }
}

/// Sleep until the next check, and return the models it is to find a price for.
fn wait_until_due(plan: &Schedule) -> HashSet<String> {
    let mut m = lock_missing();
    loop {
        let now = now_ms();
        let left = plan.next(now, !m.new.is_empty()) - now;
        if left <= 0 {
            return m.new.clone();
        }
        let left = Duration::from_millis(left as u64).min(NAP);
        m = WAKE
            .wait_timeout(m, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

#[cfg(test)]
mod tests;
