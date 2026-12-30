//! Local storage under the Tauri `app_data_dir`.
//!
//! Ports `lib/fs-atomic.ts` (atomic writes, per-file locks), `lib/settings-schema.ts` +
//! `lib/settings.ts` (defaults and patch rules) and the account list of `lib/opencode.ts`.
//! OpenCode keys no longer live in `accounts.json`: that file holds emails only, and the keys sit
//! in Windows Credential Manager (service `UsageDeck`, user = lower-case email).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

pub const SETTINGS_FILE: &str = "settings.json";
pub const ACCOUNTS_FILE: &str = "accounts.json";
pub const USAGE_CACHE_FILE: &str = "usage-cache.json";
pub const SEEN_ACCOUNTS_FILE: &str = "seen-accounts.json";
pub const WINDOW_POS_FILE: &str = "window-pos.json";
pub const KEYRING_SERVICE: &str = "UsageDeck";
pub const CURSOR_API_KEY_USER: &str = "cursor:api-key";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("file error: {0}")]
    Io(#[from] io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("credential store error: {0}")]
    Vault(String),
}

// ---- atomic files (lib/fs-atomic.ts) -------------------------------------------------------

/// Write via temp file + rename so a crash mid-write never leaves a truncated file. The rename
/// is retried briefly because Windows can hold the target open (antivirus, indexer) for a moment.
pub fn write_file_atomic(file: &Path, data: &[u8]) -> io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = file.with_file_name(format!(
        "{name}.{}.{nanos:08x}{:x}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    {
        use std::io::Write;
        let mut out = std::fs::File::create(&tmp)?;
        let written = out.write_all(data).and_then(|()| out.sync_all());
        if let Err(err) = written {
            drop(out);
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    }
    let mut attempt: u64 = 0;
    loop {
        match std::fs::rename(&tmp, file) {
            Ok(()) => return Ok(()),
            Err(err) => {
                // EPERM / EBUSY / EACCES equivalents: access denied (5), sharing violation (32),
                // lock violation (33).
                let busy = err.kind() == io::ErrorKind::PermissionDenied
                    || matches!(err.raw_os_error(), Some(5) | Some(32) | Some(33));
                if attempt >= 5 || !busy {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
                std::thread::sleep(Duration::from_millis(25 * (attempt + 1)));
                attempt += 1;
            }
        }
    }
}

pub fn write_json_atomic<T: Serialize + ?Sized>(file: &Path, value: &T) -> Result<(), StoreError> {
    let text = serde_json::to_string_pretty(value)?;
    write_file_atomic(file, text.as_bytes())?;
    Ok(())
}

/// Parsed JSON of one of this app's own files, or None when it is missing or corrupt. A corrupt
/// file is first moved aside to `<name>.corrupt-<unix-seconds>`, so the defaults written next
/// never overwrite the damaged original.
pub fn read_json(file: &Path) -> Option<Value> {
    let bytes = std::fs::read(file).ok()?;
    match parse_json_bytes(&bytes) {
        Some(v) => Some(v),
        None => {
            set_aside_corrupt(file);
            None
        }
    }
}

/// Parsed JSON, or None when missing or corrupt; never touches the file (for other apps' files).
pub fn read_json_untouched(file: &Path) -> Option<Value> {
    parse_json_bytes(&std::fs::read(file).ok()?)
}

fn parse_json_bytes(bytes: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(bytes).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

fn set_aside_corrupt(file: &Path) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let aside = file.with_file_name(format!("{name}.corrupt-{secs}"));
    match std::fs::rename(file, &aside) {
        Ok(()) => log::warn!("{name} was not valid JSON; moved it to {name}.corrupt-{secs}"),
        Err(e) => log::warn!("{name} was not valid JSON and could not be moved aside: {e}"),
    }
}

// ---- key vault ------------------------------------------------------------------------------

/// Where OpenCode and Cursor API keys live. Production: Windows Credential Manager.
pub trait KeyVault: Send + Sync {
    fn get(&self, user: &str) -> Option<String>;
    fn get_checked(&self, user: &str) -> Result<Option<String>, StoreError> {
        Ok(self.get(user))
    }
    fn set(&self, user: &str, key: &str) -> Result<(), StoreError>;
    fn delete(&self, user: &str) -> Result<(), StoreError>;
}

/// Windows Credential Manager through the `keyring` crate.
pub struct CredentialVault;

impl KeyVault for CredentialVault {
    fn get(&self, user: &str) -> Option<String> {
        self.get_checked(user).ok().flatten()
    }
    fn get_checked(&self, user: &str) -> Result<Option<String>, StoreError> {
        let entry = keyring::Entry::new(KEYRING_SERVICE, user)
            .map_err(|e| StoreError::Vault(e.to_string()))?;
        match entry.get_password() {
            Ok(pw) => Ok(Some(pw)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(StoreError::Vault(e.to_string())),
        }
    }
    fn set(&self, user: &str, key: &str) -> Result<(), StoreError> {
        keyring::Entry::new(KEYRING_SERVICE, user)
            .and_then(|e| e.set_password(key))
            .map_err(|e| StoreError::Vault(e.to_string()))
    }
    fn delete(&self, user: &str) -> Result<(), StoreError> {
        match keyring::Entry::new(KEYRING_SERVICE, user).and_then(|e| e.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(StoreError::Vault(e.to_string())),
        }
    }
}

/// In-memory vault for tests.
#[derive(Default)]
pub struct MemoryVault(Mutex<HashMap<String, String>>);

impl KeyVault for MemoryVault {
    fn get(&self, user: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(user)
            .cloned()
    }
    fn get_checked(&self, user: &str) -> Result<Option<String>, StoreError> {
        Ok(self.get(user))
    }
    fn set(&self, user: &str, key: &str) -> Result<(), StoreError> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(user.to_string(), key.to_string());
        Ok(())
    }
    fn delete(&self, user: &str) -> Result<(), StoreError> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(user);
        Ok(())
    }
}

// ---- store ----------------------------------------------------------------------------------

/// The data folder plus one async lock per file, so read-modify-write cycles are serialised
/// (the `withLock` of `lib/fs-atomic.ts`).
pub struct Store {
    dir: PathBuf,
    locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    vault: Box<dyn KeyVault>,
}

impl Store {
    pub fn new(dir: PathBuf, vault: Box<dyn KeyVault>) -> Self {
        Self {
            dir,
            locks: Mutex::new(HashMap::new()),
            vault,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Hold the returned guard across a read-modify-write of `name`.
    pub async fn lock(&self, name: &str) -> OwnedMutexGuard<()> {
        let m = {
            let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            map.entry(name.to_string()).or_default().clone()
        };
        m.lock_owned().await
    }

    pub fn read_json(&self, name: &str) -> Option<Value> {
        read_json(&self.file(name))
    }

    pub fn write_json<T: Serialize + ?Sized>(
        &self,
        name: &str,
        value: &T,
    ) -> Result<(), StoreError> {
        write_json_atomic(&self.file(name), value)
    }

    // -- settings (lib/settings.ts) --

    pub fn get_settings(&self) -> Settings {
        normalize_settings(self.read_json(SETTINGS_FILE).as_ref())
    }

    /// Read-modify-write under the lock so concurrent saves cannot lose updates.
    pub async fn update_settings(
        &self,
        change: impl FnOnce(Settings) -> Settings,
    ) -> Result<Settings, StoreError> {
        let _guard = self.lock(SETTINGS_FILE).await;
        let next = change(self.get_settings());
        self.write_json(SETTINGS_FILE, &next)?;
        Ok(next)
    }

    /// Drop per-account settings when an OpenCode account is removed.
    pub async fn forget_account(&self, email: &str) -> Result<Settings, StoreError> {
        let lower = email.to_lowercase();
        let scoped = format!("opencode:{lower}");
        self.update_settings(|mut s| {
            s.display_names
                .retain(|k, _| !k.eq_ignore_ascii_case(&lower) && !k.eq_ignore_ascii_case(&scoped));
            s.disabled_accounts
                .retain(|e| !e.eq_ignore_ascii_case(&lower) && !e.eq_ignore_ascii_case(&scoped));
            s.unsubscribed_accounts
                .retain(|e| !e.eq_ignore_ascii_case(&lower) && !e.eq_ignore_ascii_case(&scoped));
            s.subscription_ends_at
                .retain(|k, _| !k.eq_ignore_ascii_case(&lower) && !k.eq_ignore_ascii_case(&scoped));
            s.snoozed_until.remove(&scoped);
            s
        })
        .await
    }

    /// Drop per-account settings when a tracked provider account (Claude, Codex, Cursor, Grok,
    /// Antigravity) is removed from the remembered list.
    pub async fn forget_tracked_account(
        &self,
        provider_prefix: &str,
        account_id: &str,
    ) -> Result<Settings, StoreError> {
        let scoped = format!(
            "{}:{}",
            provider_prefix.trim().to_lowercase(),
            account_id.trim().to_lowercase()
        );
        self.update_settings(|mut s| {
            s.display_names
                .retain(|k, _| !k.eq_ignore_ascii_case(&scoped));
            s.disabled_accounts
                .retain(|e| !e.eq_ignore_ascii_case(&scoped));
            s.unsubscribed_accounts
                .retain(|e| !e.eq_ignore_ascii_case(&scoped));
            s.subscription_ends_at
                .retain(|k, _| !k.eq_ignore_ascii_case(&scoped));
            s.snoozed_until.remove(&scoped);
            s
        })
        .await
    }

    // -- Cursor API key (Windows Credential Manager) --

    /// Optional Cursor API key stored in Windows Credential Manager (never in a file).
    pub fn get_cursor_api_key(&self) -> Option<String> {
        self.vault
            .get(CURSOR_API_KEY_USER)
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
    }

    /// Store or remove the Cursor API key in Windows Credential Manager.
    pub fn set_cursor_api_key(&self, key: Option<&str>) -> Result<(), StoreError> {
        match key.map(str::trim).filter(|k| !k.is_empty()) {
            Some(k) => self.vault.set(CURSOR_API_KEY_USER, k),
            None => self.vault.delete(CURSOR_API_KEY_USER),
        }
    }

    // -- OpenCode accounts (lib/opencode.ts getAccounts / updateAccounts) --

    fn stored_emails(&self) -> Vec<String> {
        match self.read_json(ACCOUNTS_FILE) {
            Some(Value::Array(rows)) => rows
                .iter()
                .filter_map(|r| r.get("email").and_then(Value::as_str).map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Every listed account. When its key cannot be read from the vault the account is still
    /// kept, with an empty `key` (its row then reports `missing-credentials`), so a passing
    /// Credential Manager failure never drops the email from `accounts.json`.
    fn load_accounts(&self) -> Vec<Account> {
        self.stored_emails()
            .into_iter()
            .map(|email| {
                let key = match self.vault.get_checked(&email.to_lowercase()) {
                    Ok(Some(k)) => k,
                    Ok(None) => {
                        log::info!(
                            "opencode [{}]: no key in Credential Manager",
                            crate::providers::log_id(&email)
                        );
                        String::new()
                    }
                    Err(e) => {
                        log::warn!(
                            "opencode [{}]: Credential Manager read failed: {e}",
                            crate::providers::log_id(&email)
                        );
                        String::new()
                    }
                };
                Account { email, key }
            })
            .collect()
    }

    pub async fn get_accounts(&self) -> Vec<Account> {
        let _guard = self.lock(ACCOUNTS_FILE).await;
        self.load_accounts()
    }

    pub async fn update_accounts(
        &self,
        change: impl FnOnce(Vec<Account>) -> Vec<Account>,
    ) -> Result<Vec<Account>, StoreError> {
        let _guard = self.lock(ACCOUNTS_FILE).await;
        let before = self.load_accounts();
        let next = change(before.clone());
        let before_keys: HashMap<String, &str> = before
            .iter()
            .map(|a| (a.email.to_lowercase(), a.key.as_str()))
            .collect();
        // an empty key is one that could not be read: leave the vault entry as it is;
        // only write keys that were added or actually changed.
        for account in next.iter().filter(|a| !a.key.is_empty()) {
            let lower = account.email.to_lowercase();
            if before_keys.get(&lower).copied() != Some(account.key.as_str()) {
                self.vault.set(&lower, &account.key)?;
            }
        }
        let kept: HashSet<String> = next.iter().map(|a| a.email.to_lowercase()).collect();
        for old in &before {
            let lower = old.email.to_lowercase();
            if !kept.contains(&lower) {
                self.vault.delete(&lower)?;
            }
        }
        let rows: Vec<Value> = next
            .iter()
            .map(|a| serde_json::json!({ "email": a.email }))
            .collect();
        self.write_json(ACCOUNTS_FILE, &rows)?;
        Ok(next)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Account {
    pub email: String,
    pub key: String,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("email", &self.email)
            .field("key", &"<redacted>")
            .finish()
    }
}

/// OpenCode API key prefixes: the current `oc_sk_` format and the older `sk-` one.
pub const OPENCODE_KEY_PREFIXES: [&str; 2] = ["oc_sk_", "sk-"];

/// "oc_sk_…a1b2" / "sk-…a1b2": the key's real prefix plus its last 4 characters, enough to
/// recognise a key, useless to anyone who sees it. A key too short to hide at least 2 characters
/// shows "•••"; a key of unknown shape shows no head ("…a1b2").
pub fn key_hint(key: &str) -> String {
    let head = OPENCODE_KEY_PREFIXES
        .iter()
        .find(|p| key.starts_with(*p))
        .copied()
        .unwrap_or("");
    let chars: Vec<char> = key.chars().collect();
    // at least 2 hidden characters; for "sk-" this is the old "more than 8" rule
    if chars.len() > head.chars().count().max(3) + 5 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}…{tail}")
    } else {
        "•••".to_string()
    }
}

// ---- settings (lib/settings-schema.ts) ------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    Auto,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelTheme {
    Light,
    Dark,
    /// Follow the Windows app light / dark mode ("Use system setting").
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WidgetProvider {
    Opencode,
    Cursor,
    Grok,
    Codex,
    Claude,
    Antigravity,
    Copilot,
}

impl WidgetProvider {
    fn parse(id: &str) -> Option<Self> {
        Some(match id {
            "opencode" => Self::Opencode,
            "cursor" => Self::Cursor,
            "grok" => Self::Grok,
            "codex" => Self::Codex,
            "claude" => Self::Claude,
            "antigravity" => Self::Antigravity,
            "copilot" => Self::Copilot,
            _ => return None,
        })
    }

    /// The usage bars its cards can show, in card order (`BARS` in lib/bars.ts).
    fn bars(self) -> &'static [&'static str] {
        match self {
            Self::Opencode => &["rolling", "weekly", "monthly"],
            Self::Cursor => &["firstParty", "api"],
            Self::Grok => &["weekly"],
            Self::Codex => &["fiveHour", "weekly"],
            Self::Claude => &["fiveHour", "weekly", "scoped"],
            Self::Antigravity => &["fiveHour", "weekly"],
            Self::Copilot => &["monthly", "chat"],
        }
    }
}

pub const DEFAULT_PROVIDER_ORDER: [WidgetProvider; 7] = [
    WidgetProvider::Opencode,
    WidgetProvider::Cursor,
    WidgetProvider::Grok,
    WidgetProvider::Codex,
    WidgetProvider::Claude,
    WidgetProvider::Antigravity,
    WidgetProvider::Copilot,
];

fn default_true() -> bool {
    true
}

pub const MAX_NICKNAME_LENGTH: usize = 64;
const MAX_KEY_LENGTH: usize = 320;
const MAX_ENTRIES: usize = 500;
const FORBIDDEN_KEYS: [&str; 3] = ["__proto__", "constructor", "prototype"];

/// Visual color & surface skin for UsageDeck (selectable in Settings → General & Style).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppSkin {
    /// Classic neutral slate/blue-accent skin (`v2.12`).
    Default,
    /// Obsidian & Emerald Glass skin crafted with Gemini (`"Gemini Gem"`).
    #[default]
    GeminiGem,
}

/// Visual style for taskbar usage meters (selectable in Settings → Style).
///
/// All four options share the clean Option 1 3-tier layout (`R`/`W`/`M` + `%` on top,
/// progress meter in the middle, `4h 33m` / `5d` countdown underneath).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskbarMeterStyle {
    /// Option 1 (Classic): `R`/`W`/`M` + `%` on top, 4px bar middle, `4h 33m` / `5d` below.
    #[default]
    ClockBelow,
    /// Option 2 (Bold meter): Option 1 with a thicker 5.5px bar and higher-contrast countdown.
    #[serde(alias = "minimalBelow")]
    BoldMeter,
    /// Option 3 (Segmented blocks): Option 1 with 5 crisp 20% segments for instant reading.
    #[serde(alias = "resetAtBelow")]
    SegmentedBar,
    /// Option 4 (Tinted tag): Option 1 with a subtle `[R]`/`[W]` tag badge and `↺` reset prefix.
    #[serde(alias = "pillChip")]
    TintedTag,
}

/// Visual treatment for an exhausted (100% / out of usage) provider card on the taskbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskbarExhaustedStyle {
    /// Subtle translucent red glass card + crisp thin red border framing the exhausted pill.
    #[default]
    SoftRedWash,
    /// Replaces maxed-out bars with a calm centered "Limit full / ↺ 2h 14m" countdown inside the pill.
    ResetCountdown,
    /// Softly dims the exhausted provider pill so active providers with quota stand out.
    MutedDim,
    /// Keeps meters visible and replaces `100%` with a crisp mini red `FULL` pill badge.
    FullBadge,
}

/// Same shape as `Settings` in `lib/types.ts`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub opencode_enabled: bool,
    pub cursor_enabled: bool,
    pub grok_enabled: bool,
    pub codex_enabled: bool,
    pub claude_enabled: bool,
    #[serde(default = "default_true")]
    pub antigravity_enabled: bool,
    /// Off until the user turns it on: it reads a GitHub sign-in, which can do more than show usage
    #[serde(default)]
    pub copilot_enabled: bool,
    pub deepseek_peak_hour_warning: bool,
    /// hide the widget while a full-screen app is in front on its monitor
    pub hide_in_fullscreen: bool,
    pub show_provider_names: bool,
    /// Claude bars draw Fable's part in a lighter shade of the fill
    pub fable_shade: bool,
    pub theme_mode: ThemeMode,
    pub panel_theme: PanelTheme,
    /// visual skin (Classic `Default` vs. `GeminiGem` Obsidian & Emerald Glass)
    #[serde(rename = "appSkin", default)]
    pub app_skin: AppSkin,
    /// nickname per OpenCode account email, or per provider id; values are always strings
    pub display_names: Map<String, Value>,
    /// lower-cased account keys hidden from the widget
    pub disabled_accounts: Vec<String>,
    pub provider_order: Vec<WidgetProvider>,
    /// register the app in the Windows Run key so it starts with Windows
    pub start_at_login: bool,
    /// Claude Code hourly spend target in whole USD per hour (1-10000); None = off
    pub claude_hourly_target: Option<u32>,
    /// used-up cards hidden from the widget until they reset: account key -> epoch ms
    pub snoozed_until: BTreeMap<String, u64>,
    /// usage bars turned off on each provider's cards; never every bar of a provider
    pub hidden_bars: BTreeMap<WidgetProvider, Vec<String>>,
    /// automatically hide exhausted cards from the taskbar until they reset
    #[serde(rename = "autoHideExhausted", default)]
    pub auto_hide_exhausted: bool,
    /// taskbar meter layout & visual variation (built on Option 1)
    #[serde(rename = "taskbarMeterStyle", default)]
    pub taskbar_meter_style: TaskbarMeterStyle,
    /// taskbar out-of-usage / exhausted provider card presentation
    #[serde(rename = "taskbarExhaustedStyle", default)]
    pub taskbar_exhausted_style: TaskbarExhaustedStyle,
    /// show live local CPU & Memory monitor pill on the taskbar
    #[serde(rename = "systemMonitorEnabled", default = "default_true")]
    pub system_monitor_enabled: bool,
    /// lower-cased account keys explicitly declared unsubscribed by the user
    #[serde(rename = "unsubscribedAccounts", default)]
    pub unsubscribed_accounts: Vec<String>,
    /// optional user-recorded subscription end date (`YYYY-MM-DD`) per lower-cased account key
    #[serde(rename = "subscriptionEndsAt", default)]
    pub subscription_ends_at: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            opencode_enabled: true,
            cursor_enabled: true,
            grok_enabled: true,
            codex_enabled: true,
            claude_enabled: true,
            antigravity_enabled: true,
            copilot_enabled: false,
            deepseek_peak_hour_warning: true,
            hide_in_fullscreen: true,
            show_provider_names: false,
            fable_shade: true,
            theme_mode: ThemeMode::Auto,
            panel_theme: PanelTheme::Dark,
            app_skin: AppSkin::default(),
            display_names: Map::new(),
            disabled_accounts: Vec::new(),
            provider_order: DEFAULT_PROVIDER_ORDER.to_vec(),
            start_at_login: true,
            claude_hourly_target: None,
            snoozed_until: BTreeMap::new(),
            hidden_bars: BTreeMap::new(),
            auto_hide_exhausted: false,
            taskbar_meter_style: TaskbarMeterStyle::default(),
            taskbar_exhausted_style: TaskbarExhaustedStyle::default(),
            system_monitor_enabled: true,
            unsubscribed_accounts: Vec::new(),
            subscription_ends_at: BTreeMap::new(),
        }
    }
}

/// JS `string.length` (UTF-16 code units).
fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `string.slice(0, n)` on UTF-16 units, never splitting a character.
fn js_slice(s: &str, n: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in s.chars() {
        used += c.len_utf16();
        if used > n {
            break;
        }
        out.push(c);
    }
    out
}

/// Keep a saved order, drop unknowns and duplicates, and append any provider that was missing.
pub fn normalize_provider_order(value: &Value) -> Vec<WidgetProvider> {
    let mut out: Vec<WidgetProvider> = Vec::new();
    if let Value::Array(items) = value {
        for item in items {
            if let Some(p) = item.as_str().and_then(WidgetProvider::parse) {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    for p in DEFAULT_PROVIDER_ORDER {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Merge nickname changes: a non-empty name sets it, an empty one removes it. Merging (rather
/// than replacing the map) means a client holding a stale copy cannot wipe out other nicknames.
pub fn merge_display_names(
    current: &Map<String, Value>,
    changes: &Value,
) -> Option<Map<String, Value>> {
    let changes = changes.as_object()?;
    let mut out = current.clone();
    for (key, name) in changes {
        let Some(name) = name.as_str() else { continue };
        if key.is_empty() || js_len(key) > MAX_KEY_LENGTH || FORBIDDEN_KEYS.contains(&key.as_str())
        {
            continue;
        }
        let trimmed = js_slice(name.trim(), MAX_NICKNAME_LENGTH);
        if trimmed.is_empty() {
            out.shift_remove(key);
        } else {
            out.insert(key.clone(), Value::String(trimmed));
        }
    }
    Some(out.into_iter().take(MAX_ENTRIES).collect())
}

pub fn sanitize_disabled_accounts(value: &Value) -> Option<Vec<String>> {
    let items = value.as_array()?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let Some(s) = item.as_str() else { continue };
        if s.is_empty() || js_len(s) > MAX_KEY_LENGTH {
            continue;
        }
        let lower = s.to_lowercase();
        if seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    out.truncate(MAX_ENTRIES);
    Some(out)
}

/// Largest integer a JS number holds exactly (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// Merge snooze changes: a time sets an account's entry, null removes it. Entries that have run
/// out are dropped, so the map only holds cards still hidden.
pub fn merge_snoozed_until(
    current: &BTreeMap<String, u64>,
    changes: Option<&Value>,
    now_ms: u64,
) -> BTreeMap<String, u64> {
    let mut out = current.clone();
    if let Some(changes) = changes.and_then(Value::as_object) {
        for (key, until) in changes {
            if key.is_empty()
                || js_len(key) > MAX_KEY_LENGTH
                || FORBIDDEN_KEYS.contains(&key.as_str())
            {
                continue;
            }
            match until {
                Value::Null => {
                    out.remove(key);
                }
                Value::Number(n) => {
                    if let Some(ms) = n
                        .as_f64()
                        .filter(|ms| (0.0..=MAX_SAFE_INTEGER).contains(ms))
                    {
                        // In range 0..=2^53, so the cast cannot truncate or wrap.
                        out.insert(key.clone(), ms.round() as u64);
                    }
                }
                _ => {}
            }
        }
    }
    out.into_iter()
        .filter(|(_, until)| *until > now_ms)
        .take(MAX_ENTRIES)
        .collect()
}

/// Merge bar changes: a provider's list replaces its own, an empty list turns its bars back on.
/// Unknown providers and bar ids are dropped, and a list that would hide every bar of a provider is
/// ignored: the provider's own switch hides the whole card.
pub fn merge_hidden_bars(
    current: &BTreeMap<WidgetProvider, Vec<String>>,
    changes: Option<&Value>,
) -> BTreeMap<WidgetProvider, Vec<String>> {
    let mut out = current.clone();
    let Some(changes) = changes.and_then(Value::as_object) else {
        return out;
    };
    for (key, list) in changes {
        let (Some(provider), Some(list)) = (WidgetProvider::parse(key), list.as_array()) else {
            continue;
        };
        let all = provider.bars();
        let ids: Vec<String> = all
            .iter()
            .filter(|id| list.iter().any(|v| v.as_str() == Some(**id)))
            .map(|id| (*id).to_string())
            .collect();
        if ids.len() == all.len() {
            continue;
        }
        if ids.is_empty() {
            out.remove(&provider);
        } else {
            out.insert(provider, ids);
        }
    }
    out
}

/// Parse and normalize a calendar date string (`YYYY-MM-DD`, `YYYY/MM/DD`, or ISO prefix) into
/// canonical `"YYYY-MM-DD"`. Returns `None` for invalid or out-of-range dates.
pub fn normalize_ymd_date(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let prefix = trimmed.split(['T', ' ']).next().unwrap_or(trimmed).trim();
    let normalized = prefix.replace('/', "-");
    let date = chrono::NaiveDate::parse_from_str(&normalized, "%Y-%m-%d").ok()?;
    let year = chrono::Datelike::year(&date);
    if !(2020..=2100).contains(&year) {
        return None;
    }
    Some(date.format("%Y-%m-%d").to_string())
}

/// Merge user-recorded subscription end dates (`"provider:id"` -> `"YYYY-MM-DD"`, `null`/empty clears).
pub fn merge_subscription_ends_at(
    current: &BTreeMap<String, String>,
    changes: Option<&Value>,
) -> BTreeMap<String, String> {
    let mut out = current.clone();
    if let Some(changes) = changes.and_then(Value::as_object) {
        for (key, value) in changes {
            let norm_key = key.trim().to_lowercase();
            if norm_key.is_empty()
                || js_len(&norm_key) > MAX_KEY_LENGTH
                || FORBIDDEN_KEYS.contains(&norm_key.as_str())
            {
                continue;
            }
            match value {
                Value::Null => {
                    out.remove(&norm_key);
                }
                Value::String(s) if s.trim().is_empty() => {
                    out.remove(&norm_key);
                }
                Value::String(s) => {
                    if let Some(ymd) = normalize_ymd_date(s) {
                        out.insert(norm_key, ymd);
                    }
                }
                _ => {}
            }
        }
    }
    out.into_iter().take(MAX_ENTRIES).collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Apply a partial update. Unknown keys and wrongly-typed values are ignored, so a client can
/// only ever change what it sent, and only to valid values.
pub fn apply_settings_patch(current: &Settings, patch: &Value) -> Settings {
    apply_settings_patch_at(current, patch, now_ms())
}

/// `apply_settings_patch` at a given time (epoch ms), which decides the snoozes that ran out.
pub fn apply_settings_patch_at(current: &Settings, patch: &Value, now_ms: u64) -> Settings {
    let Some(obj) = patch.as_object() else {
        return current.clone();
    };
    let mut next = current.clone();
    {
        let bools: [(&str, &mut bool); 14] = [
            ("opencodeEnabled", &mut next.opencode_enabled),
            ("cursorEnabled", &mut next.cursor_enabled),
            ("grokEnabled", &mut next.grok_enabled),
            ("codexEnabled", &mut next.codex_enabled),
            ("claudeEnabled", &mut next.claude_enabled),
            ("antigravityEnabled", &mut next.antigravity_enabled),
            ("copilotEnabled", &mut next.copilot_enabled),
            (
                "deepseekPeakHourWarning",
                &mut next.deepseek_peak_hour_warning,
            ),
            ("hideInFullscreen", &mut next.hide_in_fullscreen),
            ("showProviderNames", &mut next.show_provider_names),
            ("fableShade", &mut next.fable_shade),
            ("startAtLogin", &mut next.start_at_login),
            ("autoHideExhausted", &mut next.auto_hide_exhausted),
            ("systemMonitorEnabled", &mut next.system_monitor_enabled),
        ];
        for (key, slot) in bools {
            if let Some(Value::Bool(b)) = obj.get(key) {
                *slot = *b;
            }
        }
    }
    match obj.get("themeMode").and_then(Value::as_str) {
        // White was the old duplicate of Light: converge on the single light theme.
        Some("white") | Some("light") => next.theme_mode = ThemeMode::Light,
        Some("auto") => next.theme_mode = ThemeMode::Auto,
        Some("dark") => next.theme_mode = ThemeMode::Dark,
        _ => {}
    }
    match obj.get("panelTheme").and_then(Value::as_str) {
        Some("light") => next.panel_theme = PanelTheme::Light,
        Some("dark") => next.panel_theme = PanelTheme::Dark,
        Some("system") => next.panel_theme = PanelTheme::System,
        _ => {}
    }
    match obj.get("appSkin").and_then(Value::as_str) {
        Some("default") => next.app_skin = AppSkin::Default,
        Some("geminiGem") => next.app_skin = AppSkin::GeminiGem,
        _ => {}
    }
    match obj.get("taskbarMeterStyle").and_then(Value::as_str) {
        Some("clockBelow") => next.taskbar_meter_style = TaskbarMeterStyle::ClockBelow,
        Some("boldMeter" | "minimalBelow") => {
            next.taskbar_meter_style = TaskbarMeterStyle::BoldMeter
        }
        Some("segmentedBar" | "resetAtBelow") => {
            next.taskbar_meter_style = TaskbarMeterStyle::SegmentedBar
        }
        Some("tintedTag" | "pillChip") => next.taskbar_meter_style = TaskbarMeterStyle::TintedTag,
        _ => {}
    }
    match obj.get("taskbarExhaustedStyle").and_then(Value::as_str) {
        Some("softRedWash") => next.taskbar_exhausted_style = TaskbarExhaustedStyle::SoftRedWash,
        Some("resetCountdown") => {
            next.taskbar_exhausted_style = TaskbarExhaustedStyle::ResetCountdown
        }
        Some("mutedDim") => next.taskbar_exhausted_style = TaskbarExhaustedStyle::MutedDim,
        Some("fullBadge") => next.taskbar_exhausted_style = TaskbarExhaustedStyle::FullBadge,
        _ => {}
    }
    if let Some(names) = obj
        .get("displayNames")
        .and_then(|v| merge_display_names(&current.display_names, v))
    {
        next.display_names = names;
    }
    if let Some(disabled) = obj
        .get("disabledAccounts")
        .and_then(sanitize_disabled_accounts)
    {
        next.disabled_accounts = disabled;
    }
    if let Some(unsub) = obj
        .get("unsubscribedAccounts")
        .and_then(sanitize_disabled_accounts)
    {
        next.unsubscribed_accounts = unsub;
    }
    if let Some(order @ Value::Array(_)) = obj.get("providerOrder") {
        next.provider_order = normalize_provider_order(order);
    }
    match obj.get("claudeHourlyTarget") {
        Some(Value::Null) => next.claude_hourly_target = None,
        Some(v) => {
            if let Some(target) = sanitize_hourly_target(v) {
                next.claude_hourly_target = Some(target);
            }
        }
        None => {}
    }
    next.snoozed_until =
        merge_snoozed_until(&current.snoozed_until, obj.get("snoozedUntil"), now_ms);
    next.hidden_bars = merge_hidden_bars(&current.hidden_bars, obj.get("hiddenBars"));
    next.subscription_ends_at =
        merge_subscription_ends_at(&current.subscription_ends_at, obj.get("subscriptionEndsAt"));
    next
}

const MIN_HOURLY_TARGET: f64 = 1.0;
const MAX_HOURLY_TARGET: f64 = 10000.0;

/// A number from 1 to 10000, rounded to a whole dollar; None for anything else.
fn sanitize_hourly_target(value: &Value) -> Option<u32> {
    let n = value.as_f64()?;
    if !n.is_finite() || !(MIN_HOURLY_TARGET..=MAX_HOURLY_TARGET).contains(&n) {
        return None;
    }
    // In range 1..=10000, so the cast cannot truncate or wrap.
    Some(n.round() as u32)
}

/// Settings from whatever is on disk (missing or corrupt values become defaults).
pub fn normalize_settings(raw: Option<&Value>) -> Settings {
    match raw {
        Some(v) => apply_settings_patch(&Settings::default(), v),
        None => Settings::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub fn temp_dir(tag: &str) -> PathBuf {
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

    #[test]
    fn atomic_write_round_trip() {
        let dir = temp_dir("atomic");
        let file = dir.join("sub").join("x.json");
        let value = json!({ "a": 1, "b": ["x", "y"], "c": { "d": null } });
        write_json_atomic(&file, &value).unwrap();
        assert_eq!(read_json(&file), Some(value.clone()));
        // overwrite an existing file
        write_json_atomic(&file, &json!([1, 2])).unwrap();
        assert_eq!(read_json(&file), Some(json!([1, 2])));
        // no temp files left behind
        let leftovers: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        assert_eq!(read_json(&dir.join("missing.json")), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn claude_hourly_target_patch_rules() {
        let patch = |v: Value| {
            let current = Settings {
                claude_hourly_target: Some(50),
                ..Settings::default()
            };
            apply_settings_patch(&current, &json!({ "claudeHourlyTarget": v })).claude_hourly_target
        };
        assert_eq!(Settings::default().claude_hourly_target, None);
        assert_eq!(
            normalize_settings(Some(&json!({}))).claude_hourly_target,
            None
        );
        assert_eq!(patch(json!(100)), Some(100));
        assert_eq!(patch(json!(1)), Some(1));
        assert_eq!(patch(json!(10000)), Some(10000));
        assert_eq!(patch(json!(99.6)), Some(100));
        assert_eq!(patch(json!(12.4)), Some(12));
        assert_eq!(patch(Value::Null), None);
        for bad in [
            json!(0),
            json!(0.5),
            json!(-5),
            json!(10001),
            json!("100"),
            json!(true),
            json!({}),
            json!([]),
        ] {
            assert_eq!(patch(bad), Some(50));
        }
        // serialised as camelCase, null when off
        let v = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(v["claudeHourlyTarget"], Value::Null);
        let on = apply_settings_patch(&Settings::default(), &json!({ "claudeHourlyTarget": 80 }));
        assert_eq!(
            serde_json::to_value(on).unwrap()["claudeHourlyTarget"],
            json!(80)
        );
    }

    #[test]
    fn snoozed_until_patch_rules() {
        const NOW: u64 = 1_793_000_000_000;
        const H: u64 = 3_600_000;
        let with = |entries: &[(&str, u64)]| Settings {
            snoozed_until: entries.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            ..Settings::default()
        };
        let patch = |current: &Settings, change: Value| {
            apply_settings_patch_at(current, &json!({ "snoozedUntil": change }), NOW).snoozed_until
        };
        let map = |entries: &[(&str, u64)]| with(entries).snoozed_until;

        assert!(Settings::default().snoozed_until.is_empty());
        assert!(normalize_settings(Some(&json!({})))
            .snoozed_until
            .is_empty());

        // a time sets one account, null removes one, the rest are kept
        let current = with(&[("codex:a@x.com", NOW + H), ("claude:b@x.com", NOW + 2 * H)]);
        assert_eq!(
            patch(
                &current,
                json!({ "claude:b@x.com": null, "grok:c@x.com": (NOW + 3 * H) as f64 + 0.4 })
            ),
            map(&[("codex:a@x.com", NOW + H), ("grok:c@x.com", NOW + 3 * H)])
        );

        // garbage keys and values are dropped
        let long = "k".repeat(321);
        let change = json!({
            "": NOW + H,
            "__proto__": NOW + H,
            long: NOW + H,
            "codex:neg": -5,
            "codex:huge": 1e300,
            "codex:text": "tomorrow",
            "codex:obj": {},
            "codex:ok": NOW + H
        });
        assert_eq!(
            patch(&Settings::default(), change),
            map(&[("codex:ok", NOW + H)])
        );
        assert_eq!(
            patch(&with(&[("codex:a", NOW + H)]), json!("nope")),
            map(&[("codex:a", NOW + H)])
        );

        // entries that ran out are pruned on every write, whatever the patch changes
        let current = with(&[
            ("codex:old", NOW - 1),
            ("codex:now", NOW),
            ("codex:later", NOW + H),
        ]);
        let pruned = map(&[("codex:later", NOW + H)]);
        assert_eq!(
            apply_settings_patch_at(&current, &json!({ "cursorEnabled": false }), NOW)
                .snoozed_until,
            pruned
        );
        assert!(patch(&Settings::default(), json!({ "codex:past": NOW - H })).is_empty());
        // and on load, against the real clock
        assert!(
            normalize_settings(Some(&json!({ "snoozedUntil": { "codex:x": 1 } })))
                .snoozed_until
                .is_empty()
        );

        // serialised as camelCase, numbers in ms
        let out = serde_json::to_value(with(&[("codex:a", NOW + H)])).unwrap();
        assert_eq!(out["snoozedUntil"], json!({ "codex:a": NOW + H }));
    }

    #[test]
    fn hidden_bars_patch_rules() {
        let with = |entries: &[(WidgetProvider, &[&str])]| Settings {
            hidden_bars: entries
                .iter()
                .map(|(p, ids)| (*p, ids.iter().map(|id| id.to_string()).collect()))
                .collect(),
            ..Settings::default()
        };
        let patch = |current: &Settings, change: Value| {
            apply_settings_patch(current, &json!({ "hiddenBars": change })).hidden_bars
        };
        let map = |entries: &[(WidgetProvider, &[&str])]| with(entries).hidden_bars;
        use WidgetProvider::{Claude, Codex, Cursor, Opencode};

        // every bar shows by default
        assert!(Settings::default().hidden_bars.is_empty());
        assert!(normalize_settings(Some(&json!({}))).hidden_bars.is_empty());

        // a provider's list replaces its own, an empty one turns its bars back on
        let current = with(&[(Opencode, &["rolling"]), (Claude, &["scoped"])]);
        assert_eq!(
            patch(
                &current,
                json!({ "claude": ["weekly"], "codex": ["fiveHour"] })
            ),
            map(&[
                (Opencode, &["rolling"]),
                (Codex, &["fiveHour"]),
                (Claude, &["weekly"])
            ])
        );
        assert_eq!(
            patch(&current, json!({ "opencode": [] })),
            map(&[(Claude, &["scoped"])])
        );

        // unknown providers and ids are dropped, duplicates collapse, card order is kept
        let change = json!({
            "opencode": ["monthly", "rolling", "monthly", "hourly", 3],
            "gemini": ["weekly"],
            "__proto__": ["weekly"],
            "cursor": "api"
        });
        assert_eq!(
            patch(&Settings::default(), change),
            map(&[(Opencode, &["rolling", "monthly"])])
        );
        assert_eq!(
            patch(&with(&[(Claude, &["scoped"])]), json!("nope")),
            map(&[(Claude, &["scoped"])])
        );

        // a list that would hide every bar of a provider is ignored
        assert_eq!(
            patch(
                &with(&[(Claude, &["scoped"])]),
                json!({ "claude": ["fiveHour", "weekly", "scoped"] })
            ),
            map(&[(Claude, &["scoped"])])
        );
        assert!(patch(
            &Settings::default(),
            json!({ "grok": ["weekly"], "cursor": ["api", "firstParty"] })
        )
        .is_empty());
        assert_eq!(
            normalize_settings(Some(
                &json!({ "hiddenBars": { "codex": ["weekly", "fiveHour"], "cursor": ["api"] } })
            ))
            .hidden_bars,
            map(&[(Cursor, &["api"])])
        );

        // serialised as camelCase with lowercase provider keys, like lib/types.ts
        let out = serde_json::to_value(with(&[(Cursor, &["api"]), (Claude, &["scoped"])])).unwrap();
        assert_eq!(
            out["hiddenBars"],
            json!({ "cursor": ["api"], "claude": ["scoped"] })
        );
    }

    #[test]
    fn taskbar_meter_style_patch_and_serialization() {
        assert_eq!(
            Settings::default().taskbar_meter_style,
            TaskbarMeterStyle::ClockBelow
        );
        for (wire, expected) in [
            ("clockBelow", TaskbarMeterStyle::ClockBelow),
            ("boldMeter", TaskbarMeterStyle::BoldMeter),
            ("segmentedBar", TaskbarMeterStyle::SegmentedBar),
            ("tintedTag", TaskbarMeterStyle::TintedTag),
        ] {
            let patched =
                apply_settings_patch(&Settings::default(), &json!({ "taskbarMeterStyle": wire }));
            assert_eq!(patched.taskbar_meter_style, expected);
            let out = serde_json::to_value(&patched).unwrap();
            assert_eq!(out["taskbarMeterStyle"], json!(wire));
        }
        // Unknown values preserve the existing style.
        let kept = apply_settings_patch(
            &Settings {
                taskbar_meter_style: TaskbarMeterStyle::TintedTag,
                ..Settings::default()
            },
            &json!({ "taskbarMeterStyle": "invalid" }),
        );
        assert_eq!(kept.taskbar_meter_style, TaskbarMeterStyle::TintedTag);

        // Exhausted card style serialization.
        assert_eq!(
            Settings::default().taskbar_exhausted_style,
            TaskbarExhaustedStyle::SoftRedWash
        );
        for (wire, expected) in [
            ("softRedWash", TaskbarExhaustedStyle::SoftRedWash),
            ("resetCountdown", TaskbarExhaustedStyle::ResetCountdown),
            ("mutedDim", TaskbarExhaustedStyle::MutedDim),
            ("fullBadge", TaskbarExhaustedStyle::FullBadge),
        ] {
            let patched = apply_settings_patch(
                &Settings::default(),
                &json!({ "taskbarExhaustedStyle": wire }),
            );
            assert_eq!(patched.taskbar_exhausted_style, expected);
            let out = serde_json::to_value(&patched).unwrap();
            assert_eq!(out["taskbarExhaustedStyle"], json!(wire));
        }
    }

    #[test]
    fn app_skin_patch_and_serialization() {
        assert_eq!(Settings::default().app_skin, AppSkin::GeminiGem);
        for (wire, expected) in [
            ("default", AppSkin::Default),
            ("geminiGem", AppSkin::GeminiGem),
        ] {
            let patched = apply_settings_patch(&Settings::default(), &json!({ "appSkin": wire }));
            assert_eq!(patched.app_skin, expected);
            let out = serde_json::to_value(&patched).unwrap();
            assert_eq!(out["appSkin"], json!(wire));
        }
        let kept = apply_settings_patch(
            &Settings {
                app_skin: AppSkin::Default,
                ..Settings::default()
            },
            &json!({ "appSkin": "invalid" }),
        );
        assert_eq!(kept.app_skin, AppSkin::Default);
    }

    #[test]
    fn settings_patch_ignores_unknown_and_invalid_fields() {
        let current = Settings::default();
        let patch = json!({
            "bogus": true,
            "cursorEnabled": "no",
            "themeMode": "purple",
            "panelTheme": 3,
            "providerOrder": "claude",
            "displayNames": ["x"],
            "disabledAccounts": { "a": 1 },
            "__proto__": { "polluted": true }
        });
        let next = apply_settings_patch(&current, &patch);
        assert_eq!(next, current);
        let out = serde_json::to_value(&next).unwrap();
        assert!(out.get("bogus").is_none());
        // a non-object patch changes nothing
        assert_eq!(apply_settings_patch(&current, &json!([1])), current);
    }

    #[test]
    fn settings_patch_applies_valid_fields() {
        let mut current = Settings::default();
        current
            .display_names
            .insert("keep@x.com".into(), Value::String("Keep".into()));
        current
            .display_names
            .insert("drop@x.com".into(), Value::String("Drop".into()));
        let long = "n".repeat(80);
        let patch = json!({
            "cursorEnabled": false,
            "showProviderNames": true,
            "themeMode": "white",
            "panelTheme": "light",
            "displayNames": { "drop@x.com": "  ", "new@x.com": format!("  {long} "), "__proto__": "x", "": "y", "n": 5 },
            "disabledAccounts": ["A@X.com", "a@x.com", "", 7, "b@x.com"],
            "providerOrder": ["claude", "bogus", "claude", "grok"]
        });
        let next = apply_settings_patch(&current, &patch);
        assert!(!next.cursor_enabled);
        assert!(next.show_provider_names);
        assert_eq!(next.theme_mode, ThemeMode::Light);
        assert_eq!(next.panel_theme, PanelTheme::Light);
        assert_eq!(next.display_names.get("keep@x.com"), Some(&json!("Keep")));
        assert!(next.display_names.get("drop@x.com").is_none());
        assert_eq!(
            next.display_names.get("new@x.com"),
            Some(&json!("n".repeat(64)))
        );
        assert_eq!(next.display_names.len(), 2);
        assert_eq!(next.disabled_accounts, vec!["a@x.com", "b@x.com"]);
        use WidgetProvider::*;
        assert_eq!(
            next.provider_order,
            vec![Claude, Grok, Opencode, Cursor, Codex, Antigravity, Copilot]
        );
        let out = serde_json::to_value(&next).unwrap();
        assert_eq!(out["themeMode"], json!("light"));
        assert_eq!(out["providerOrder"][0], json!("claude"));
        assert_eq!(out["deepseekPeakHourWarning"], json!(true));
    }

    #[test]
    fn settings_patch_panel_theme_system() {
        let next = apply_settings_patch(&Settings::default(), &json!({ "panelTheme": "system" }));
        assert_eq!(next.panel_theme, PanelTheme::System);
        let out = serde_json::to_value(&next).unwrap();
        assert_eq!(out["panelTheme"], json!("system"));
        // Old values stay valid; an unknown one keeps the current theme.
        let light = apply_settings_patch(&next, &json!({ "panelTheme": "light" }));
        assert_eq!(light.panel_theme, PanelTheme::Light);
        let kept = apply_settings_patch(&next, &json!({ "panelTheme": "auto" }));
        assert_eq!(kept.panel_theme, PanelTheme::System);
        let loaded = normalize_settings(Some(&json!({ "panelTheme": "system" })));
        assert_eq!(loaded.panel_theme, PanelTheme::System);
    }

    #[test]
    fn settings_patch_start_at_login() {
        let current = Settings::default();
        assert!(current.start_at_login);
        assert_eq!(
            serde_json::to_value(&current).unwrap()["startAtLogin"],
            json!(true)
        );
        let off = apply_settings_patch(&current, &json!({ "startAtLogin": false }));
        assert!(!off.start_at_login);
        // wrong types are ignored
        let same = apply_settings_patch(&off, &json!({ "startAtLogin": "true" }));
        assert!(!same.start_at_login);
        let on = apply_settings_patch(&off, &json!({ "startAtLogin": true }));
        assert!(on.start_at_login);
        // an old settings file without the field starts at login
        assert!(normalize_settings(Some(&json!({ "grokEnabled": false }))).start_at_login);
    }

    #[test]
    fn settings_patch_hide_in_fullscreen() {
        let current = Settings::default();
        assert!(current.hide_in_fullscreen);
        assert_eq!(
            serde_json::to_value(&current).unwrap()["hideInFullscreen"],
            json!(true)
        );
        let off = apply_settings_patch(&current, &json!({ "hideInFullscreen": false }));
        assert!(!off.hide_in_fullscreen);
        // wrong types are ignored
        let same = apply_settings_patch(&off, &json!({ "hideInFullscreen": 1 }));
        assert!(!same.hide_in_fullscreen);
        let on = apply_settings_patch(&off, &json!({ "hideInFullscreen": true }));
        assert!(on.hide_in_fullscreen);
        // an old settings file without the field hides during full screen
        assert!(normalize_settings(Some(&json!({ "grokEnabled": false }))).hide_in_fullscreen);
        assert!(
            !normalize_settings(Some(&json!({ "hideInFullscreen": false }))).hide_in_fullscreen
        );
    }

    #[test]
    fn fable_shade_is_on_by_default_and_takes_a_boolean() {
        assert!(Settings::default().fable_shade);
        assert!(normalize_settings(Some(&json!({ "grokEnabled": false }))).fable_shade);
        let off = apply_settings_patch(&Settings::default(), &json!({ "fableShade": false }));
        assert!(!off.fable_shade);
        assert!(!apply_settings_patch(&off, &json!({ "fableShade": "yes" })).fable_shade);
    }

    #[test]
    fn settings_patch_auto_hide_exhausted() {
        let current = Settings::default();
        assert!(!current.auto_hide_exhausted);
        assert_eq!(
            serde_json::to_value(&current).unwrap()["autoHideExhausted"],
            json!(false)
        );
        let on = apply_settings_patch(&current, &json!({ "autoHideExhausted": true }));
        assert!(on.auto_hide_exhausted);
        // wrong types are ignored
        let same = apply_settings_patch(&on, &json!({ "autoHideExhausted": "false" }));
        assert!(same.auto_hide_exhausted);
        let same_num = apply_settings_patch(&on, &json!({ "autoHideExhausted": 0 }));
        assert!(same_num.auto_hide_exhausted);
        // JSON round-trip with camelCase key
        let serialized = serde_json::to_value(&on).unwrap();
        assert_eq!(serialized["autoHideExhausted"], json!(true));
        let round_tripped: Settings = serde_json::from_value(serialized).unwrap();
        assert!(round_tripped.auto_hide_exhausted);
        // toggling back off
        let off = apply_settings_patch(&on, &json!({ "autoHideExhausted": false }));
        assert!(!off.auto_hide_exhausted);
        // normalize_settings and legacy JSON without the field default to false
        assert!(!normalize_settings(Some(&json!({ "grokEnabled": false }))).auto_hide_exhausted);
        assert!(
            normalize_settings(Some(&json!({ "autoHideExhausted": true }))).auto_hide_exhausted
        );
        let mut legacy = serde_json::to_value(Settings::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("autoHideExhausted");
        let parsed: Settings = serde_json::from_value(legacy).unwrap();
        assert!(!parsed.auto_hide_exhausted);
    }

    #[test]
    fn corrupt_settings_file_gives_defaults() {
        assert_eq!(
            normalize_settings(Some(&json!("garbage"))),
            Settings::default()
        );
        assert_eq!(normalize_settings(None), Settings::default());
    }

    #[test]
    fn corrupt_json_file_is_set_aside_not_overwritten() {
        let dir = temp_dir("corrupt");
        let file = dir.join(SETTINGS_FILE);
        std::fs::write(&file, b"{\"theme\": \"dark\", trunc").unwrap();
        assert_eq!(read_json(&file), None);
        assert!(!file.exists());
        let aside: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("settings.json.corrupt-"))
            .collect();
        assert_eq!(aside.len(), 1);
        let secs = aside[0].trim_start_matches("settings.json.corrupt-");
        assert!(secs.parse::<u64>().unwrap() > 1_700_000_000);
        assert_eq!(
            std::fs::read(dir.join(&aside[0])).unwrap(),
            b"{\"theme\": \"dark\", trunc"
        );
        // defaults written afterwards do not touch the damaged copy
        let store = Store::new(dir.clone(), Box::new(MemoryVault::default()));
        assert_eq!(store.get_settings(), Settings::default());
        store.write_json(SETTINGS_FILE, &json!({})).unwrap();
        assert!(dir.join(&aside[0]).exists());
        // a valid file and someone else's file are never moved
        assert!(read_json(&file).is_some());
        let theirs = dir.join("theirs.json");
        std::fs::write(&theirs, b"not json").unwrap();
        assert_eq!(read_json_untouched(&theirs), None);
        assert!(theirs.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn unreadable_key_keeps_the_account() {
        let dir = temp_dir("vault");
        let vault = MemoryVault::default();
        vault.set("a@x.com", "sk-a").unwrap();
        // b@x.com is listed but its Credential Manager read fails (no entry)
        let store = Store::new(dir.clone(), Box::new(vault));
        store
            .write_json(
                ACCOUNTS_FILE,
                &json!([{ "email": "a@x.com" }, { "email": "B@x.com" }]),
            )
            .unwrap();
        let accounts = store.get_accounts().await;
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[1].email, "B@x.com");
        assert!(accounts[1].key.is_empty());

        // an unrelated update keeps the email on disk and writes no empty key
        store
            .update_accounts(|mut list| {
                list.push(Account {
                    email: "c@x.com".into(),
                    key: "sk-c".into(),
                });
                list
            })
            .await
            .unwrap();
        assert_eq!(
            store.read_json(ACCOUNTS_FILE).unwrap(),
            json!([{ "email": "a@x.com" }, { "email": "B@x.com" }, { "email": "c@x.com" }])
        );
        let after = store.get_accounts().await;
        assert!(after[1].key.is_empty());
        assert_eq!(after[2].key, "sk-c");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn key_hint_masks() {
        assert_eq!(key_hint("sk-abcdefghij1234"), "sk-…1234");
        assert_eq!(key_hint("sk-short"), "•••");
        // new OpenCode format (made-up key): the real prefix, never "oc_…"
        assert_eq!(
            key_hint("oc_sk_000000000000_AAAAAAAAAAAAAAAAAAAAAAAAAAAA9f3e"),
            "oc_sk_…9f3e"
        );
        assert_eq!(key_hint("oc_sk_ab1234"), "oc_sk_…1234");
        assert_eq!(key_hint("oc_sk_1234"), "•••");
        assert_eq!(key_hint("oc_sk_x1234"), "•••");
        assert_eq!(key_hint(""), "•••");
        // anything else (e.g. an imported key of unknown shape) shows no head at all
        assert_eq!(key_hint("zzzzzzzzzz5678"), "…5678");
    }

    #[test]
    fn account_debug_redacts_key() {
        let acc = Account {
            email: "u@example.com".into(),
            key: "oc_sk_very_secret_key_value".into(),
        };
        let dbg = format!("{acc:?}");
        assert!(!dbg.contains("oc_sk_very_secret_key_value"));
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("u@example.com"));
    }

    #[test]
    fn antigravity_settings_and_v2_migration() {
        assert!(Settings::default().antigravity_enabled);
        let off = apply_settings_patch(
            &Settings::default(),
            &json!({ "antigravityEnabled": false, "hiddenBars": { "antigravity": ["weekly"] } }),
        );
        assert!(!off.antigravity_enabled);
        assert_eq!(
            off.hidden_bars.get(&WidgetProvider::Antigravity),
            Some(&vec!["weekly".to_string()])
        );
        // Existing v1/v2 settings.json without antigravityEnabled loads cleanly as true.
        let mut legacy = serde_json::to_value(Settings::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("antigravityEnabled");
        let parsed: Settings = serde_json::from_value(legacy).unwrap();
        assert!(parsed.antigravity_enabled);
    }

    #[test]
    fn copilot_stays_off_until_the_user_turns_it_on() {
        assert!(!Settings::default().copilot_enabled);
        // settings.json from before Copilot: still off, and Copilot joins the end of the order
        let mut old = serde_json::to_value(Settings::default()).unwrap();
        old.as_object_mut().unwrap().remove("copilotEnabled");
        old["providerOrder"] = json!(["codex", "claude"]);
        let loaded = normalize_settings(Some(&old));
        assert!(!loaded.copilot_enabled);
        assert_eq!(loaded.provider_order.last(), Some(&WidgetProvider::Copilot));
        let on = apply_settings_patch(&loaded, &json!({ "copilotEnabled": true }));
        assert!(on.copilot_enabled);
    }

    #[test]
    fn cursor_api_key_round_trip() {
        let dir = temp_dir("cursor-key");
        let store = Store::new(dir.clone(), Box::new(MemoryVault::default()));
        assert_eq!(store.get_cursor_api_key(), None);
        store.set_cursor_api_key(Some("  key_abc123  ")).unwrap();
        assert_eq!(store.get_cursor_api_key().as_deref(), Some("key_abc123"));
        store.set_cursor_api_key(Some("   ")).unwrap();
        assert_eq!(store.get_cursor_api_key(), None);
        store.set_cursor_api_key(Some("key_xyz")).unwrap();
        store.set_cursor_api_key(None).unwrap();
        assert_eq!(store.get_cursor_api_key(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn update_accounts_only_writes_changed_or_added_keys() {
        struct CountingVault {
            inner: MemoryVault,
            writes: Arc<Mutex<Vec<String>>>,
        }
        impl KeyVault for CountingVault {
            fn get(&self, user: &str) -> Option<String> {
                self.inner.get(user)
            }
            fn get_checked(&self, user: &str) -> Result<Option<String>, StoreError> {
                self.inner.get_checked(user)
            }
            fn set(&self, user: &str, key: &str) -> Result<(), StoreError> {
                self.writes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(user.to_string());
                self.inner.set(user, key)
            }
            fn delete(&self, user: &str) -> Result<(), StoreError> {
                self.inner.delete(user)
            }
        }

        let dir = temp_dir("diff-vault");
        let writes = Arc::new(Mutex::new(Vec::new()));
        let vault = CountingVault {
            inner: MemoryVault::default(),
            writes: Arc::clone(&writes),
        };
        let store = Store::new(dir.clone(), Box::new(vault));
        store
            .update_accounts(|mut list| {
                list.push(Account {
                    email: "a@x.com".into(),
                    key: "oc_sk_one".into(),
                });
                list
            })
            .await
            .unwrap();
        assert_eq!(
            *writes.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["a@x.com"]
        );

        // Adding b@x.com without changing a@x.com must NOT rewrite a@x.com.
        writes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        store
            .update_accounts(|mut list| {
                list.push(Account {
                    email: "b@x.com".into(),
                    key: "oc_sk_two".into(),
                });
                list
            })
            .await
            .unwrap();
        assert_eq!(
            *writes.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["b@x.com"]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn subscription_end_and_unsubscribed_patch_and_forget_tracked_account() {
        assert_eq!(
            normalize_ymd_date("2026-12-31").as_deref(),
            Some("2026-12-31")
        );
        assert_eq!(
            normalize_ymd_date(" 2026/05/09 ").as_deref(),
            Some("2026-05-09")
        );
        assert_eq!(
            normalize_ymd_date("2026-11-29T00:00:00.000Z").as_deref(),
            Some("2026-11-29")
        );
        assert_eq!(normalize_ymd_date("2026-02-30"), None);
        assert_eq!(normalize_ymd_date("not-a-date"), None);

        let patched = apply_settings_patch(
            &Settings::default(),
            &json!({
                "unsubscribedAccounts": ["Claude:Old@Example.com", "claude:old@example.com", ""],
                "subscriptionEndsAt": {
                    "Claude:Old@Example.com": "2026-12-01",
                    "claude:bad": "2026-99-99",
                    "__proto__": "2026-12-01"
                }
            }),
        );
        assert_eq!(
            patched.unsubscribed_accounts,
            vec!["claude:old@example.com"]
        );
        assert_eq!(
            patched
                .subscription_ends_at
                .get("claude:old@example.com")
                .map(String::as_str),
            Some("2026-12-01")
        );
        assert!(!patched.subscription_ends_at.contains_key("claude:bad"));

        // Removing via null clears the date.
        let cleared = apply_settings_patch(
            &patched,
            &json!({ "subscriptionEndsAt": { "claude:old@example.com": null } }),
        );
        assert!(cleared.subscription_ends_at.is_empty());

        // forget_tracked_account cleans up all per-account keys for that provider:id.
        let dir = temp_dir("forget-tracked");
        let store = Store::new(dir.clone(), Box::new(MemoryVault::default()));
        store
            .update_settings(|mut s| {
                s.display_names
                    .insert("claude:old@example.com".into(), Value::String("Old".into()));
                s.disabled_accounts.push("claude:old@example.com".into());
                s.unsubscribed_accounts
                    .push("claude:old@example.com".into());
                s.subscription_ends_at
                    .insert("claude:old@example.com".into(), "2026-12-01".into());
                s.snoozed_until
                    .insert("claude:old@example.com".into(), 9_999_999_999_999);
                s
            })
            .await
            .unwrap();
        let after = store
            .forget_tracked_account("claude", "OLD@example.com")
            .await
            .unwrap();
        assert!(after.display_names.is_empty());
        assert!(after.disabled_accounts.is_empty());
        assert!(after.unsubscribed_accounts.is_empty());
        assert!(after.subscription_ends_at.is_empty());
        assert!(after.snoozed_until.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
