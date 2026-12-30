//! Background Tokio polling engine that refreshes all enabled providers and
//! Claude Code spend without blocking the Win32 UI thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use usagedeck_core::claude_logs;
use usagedeck_core::store::{CredentialVault, Store, ThemeMode};
use usagedeck_core::sysmon::{SystemMonitor, SystemSnapshot};
use usagedeck_core::view::{demo_snapshot, poll_snapshot, ProviderKind, TaskbarSnapshot};
use usagedeck_core::{default_data_dir, Core};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

/// Posted to the taskbar strip HWND whenever a fresh `TaskbarSnapshot` is ready.
pub const WM_APP_SNAPSHOT: u32 = WM_APP + 1;

const POLL_INTERVAL: Duration = Duration::from_secs(60);
const CURSOR_BURST_INTERVAL: Duration = Duration::from_secs(10);
const CURSOR_BURST_WINDOW: Duration = Duration::from_secs(120);
const ANTIGRAVITY_BURST_INTERVAL: Duration = Duration::from_secs(6);
const ANTIGRAVITY_BURST_WINDOW: Duration = Duration::from_secs(180);
const SYSTEM_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

pub enum PollerCmd {
    RefreshNow,
    /// Poll every 10s for up to 2 minutes after opening Cursor to pick up renewed sign-in.
    WatchCursorSignIn,
    /// Poll every 6s for up to 3 minutes after launching the guided Antigravity CLI installer/sign-in.
    WatchAntigravitySetup,
    Stop,
}

pub struct SharedSnapshot {
    inner: Mutex<TaskbarSnapshot>,
    loading: Mutex<bool>,
}

impl SharedSnapshot {
    pub fn new(demo: bool) -> Arc<Self> {
        let initial = if demo {
            demo_snapshot(claude_logs::now_ms())
        } else {
            TaskbarSnapshot {
                items: Vec::new(),
                updated_at_ms: 0,
                hide_in_fullscreen: true,
                is_demo: false,
                theme_mode: ThemeMode::Auto,
                app_skin: usagedeck_core::store::AppSkin::default(),
                snoozed_count: 0,
                taskbar_meter_style: usagedeck_core::store::TaskbarMeterStyle::default(),
                taskbar_exhausted_style: usagedeck_core::store::TaskbarExhaustedStyle::default(),
                system_monitor_enabled: true,
                system: None,
                early_resets: Vec::new(),
            }
        };
        Arc::new(Self {
            inner: Mutex::new(initial),
            loading: Mutex::new(!demo),
        })
    }

    pub fn get(&self) -> (TaskbarSnapshot, bool) {
        let snap = self.inner.lock().unwrap().clone();
        let loading = *self.loading.lock().unwrap();
        (snap, loading)
    }

    pub fn set(&self, mut snap: TaskbarSnapshot) {
        let mut guard = self.inner.lock().unwrap();
        if snap.system_monitor_enabled && snap.system.is_none() {
            snap.system = guard.system.clone();
        } else if !snap.system_monitor_enabled {
            snap.system = None;
        }
        // Keep any unseen early-reset notices queued until the UI thread consumes them.
        let mut merged_resets = std::mem::take(&mut guard.early_resets);
        for title in snap.early_resets.drain(..) {
            if !merged_resets.contains(&title) {
                merged_resets.push(title);
            }
        }
        snap.early_resets = merged_resets;
        *guard = snap;
        drop(guard);
        *self.loading.lock().unwrap() = false;
    }

    /// Drain provider titles that returned early from a manual snooze (e.g. surprise reset).
    pub fn take_early_resets(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().unwrap().early_resets)
    }

    pub fn set_system(&self, system: Option<SystemSnapshot>) -> bool {
        let mut guard = self.inner.lock().unwrap();
        let next = if guard.system_monitor_enabled {
            system
        } else {
            None
        };
        if guard.system != next {
            guard.system = next;
            true
        } else {
            false
        }
    }

    /// Optimistically reorder all items belonging to `src` before/after `dst`'s group in the live
    /// taskbar snapshot so drag-to-reorder snaps immediately without waiting for a network poll.
    pub fn reorder_provider(
        &self,
        src: ProviderKind,
        dst: ProviderKind,
        insert_after: bool,
    ) -> bool {
        if src == dst {
            return false;
        }
        let mut guard = self.inner.lock().unwrap();
        let mut moved = Vec::new();
        let mut remaining = Vec::with_capacity(guard.items.len());
        for item in guard.items.drain(..) {
            if item.provider == src {
                moved.push(item);
            } else {
                remaining.push(item);
            }
        }
        if moved.is_empty() {
            guard.items = remaining;
            return false;
        }
        let insert_idx = if insert_after {
            remaining
                .iter()
                .rposition(|it| it.provider == dst)
                .map(|i| i + 1)
        } else {
            remaining.iter().position(|it| it.provider == dst)
        };
        let Some(idx) = insert_idx else {
            remaining.extend(moved);
            guard.items = remaining;
            return false;
        };
        remaining.splice(idx..idx, moved);
        guard.items = remaining;
        true
    }

    /// Optimistically remove an item from the live taskbar snapshot once its hide-collapse
    /// animation completes so it doesn't flash back while the background settings write finishes.
    pub fn remove_item(&self, provider: ProviderKind, account_id: &str) -> bool {
        let mut guard = self.inner.lock().unwrap();
        let before = guard.items.len();
        guard.items.retain(|it| {
            !(it.provider == provider && it.account_id.eq_ignore_ascii_case(account_id))
        });
        let removed = guard.items.len() != before;
        if removed {
            guard.snoozed_count = guard.snoozed_count.saturating_add(1);
        }
        removed
    }

    pub fn system_monitor_enabled(&self) -> bool {
        self.inner.lock().unwrap().system_monitor_enabled
    }
}

/// Spawn the background Tokio runtime thread that polls providers and posts
/// `WM_APP_SNAPSHOT` to `target_hwnd` (passed as raw `isize` for `Send` safety).
pub fn start_poller(
    target_hwnd: isize,
    shared: Arc<SharedSnapshot>,
    demo: bool,
) -> Sender<PollerCmd> {
    let (tx, rx) = mpsc::channel::<PollerCmd>();
    let stop_flag = Arc::new(AtomicBool::new(false));

    if !demo {
        let sys_shared = shared.clone();
        let sys_stop = stop_flag.clone();
        let _ = std::thread::Builder::new()
            .name("usagedeck-sysmon".into())
            .spawn(move || {
                let mut monitor = SystemMonitor::new();
                while !sys_stop.load(Ordering::Acquire) {
                    if sys_shared.system_monitor_enabled() {
                        if let Some(sample) = monitor.sample() {
                            if sys_shared.set_system(Some(sample)) {
                                post_snapshot_ready(target_hwnd);
                            }
                        }
                    } else if sys_shared.set_system(None) {
                        post_snapshot_ready(target_hwnd);
                    }
                    // Sleep in short slices so shutdown exits promptly.
                    let deadline = Instant::now() + SYSTEM_SAMPLE_INTERVAL;
                    while Instant::now() < deadline && !sys_stop.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            });
    }

    let _ = std::thread::Builder::new()
        .name("usagedeck-poller".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("failed to build tokio runtime: {e}");
                    return;
                }
            };

            if demo {
                post_snapshot_ready(target_hwnd);
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        PollerCmd::RefreshNow
                        | PollerCmd::WatchCursorSignIn
                        | PollerCmd::WatchAntigravitySetup => {
                            shared.set(demo_snapshot(claude_logs::now_ms()));
                            post_snapshot_ready(target_hwnd);
                        }
                        PollerCmd::Stop => break,
                    }
                }
                stop_flag.store(true, Ordering::Release);
                return;
            }

            let Some(data_dir) = default_data_dir() else {
                log::error!("APPDATA is not set; cannot load UsageDeck store");
                stop_flag.store(true, Ordering::Release);
                return;
            };
            let core = Core::new(Store::new(data_dir, Box::new(CredentialVault)));
            claude_logs::start_scanner(core.spend.clone());
            usagedeck_core::usage::price_list::start(core.store.dir());

            // Initial fetch immediately on launch.
            let snap = rt.block_on(poll_snapshot(&core));
            shared.set(snap);
            post_snapshot_ready(target_hwnd);

            let mut cursor_burst_until: Option<Instant> = None;
            let mut antigravity_burst_until: Option<Instant> = None;

            loop {
                let now_inst = Instant::now();
                let mut wait = POLL_INTERVAL;
                if let Some(deadline) = cursor_burst_until {
                    if now_inst < deadline {
                        wait = wait.min(CURSOR_BURST_INTERVAL);
                    } else {
                        cursor_burst_until = None;
                    }
                }
                if let Some(deadline) = antigravity_burst_until {
                    if now_inst < deadline {
                        wait = wait.min(ANTIGRAVITY_BURST_INTERVAL);
                    } else {
                        antigravity_burst_until = None;
                    }
                }
                match rx.recv_timeout(wait) {
                    Ok(PollerCmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Ok(PollerCmd::WatchCursorSignIn) => {
                        cursor_burst_until = Some(Instant::now() + CURSOR_BURST_WINDOW);
                        let snap = rt.block_on(poll_snapshot(&core));
                        if cursor_signed_in(&snap) {
                            cursor_burst_until = None;
                        }
                        shared.set(snap);
                        post_snapshot_ready(target_hwnd);
                    }
                    Ok(PollerCmd::WatchAntigravitySetup) => {
                        antigravity_burst_until = Some(Instant::now() + ANTIGRAVITY_BURST_WINDOW);
                        usagedeck_core::providers::antigravity::clear_cache();
                        let snap = rt.block_on(poll_snapshot(&core));
                        if antigravity_ready(&snap) {
                            antigravity_burst_until = None;
                        }
                        shared.set(snap);
                        post_snapshot_ready(target_hwnd);
                    }
                    Ok(PollerCmd::RefreshNow) => {
                        usagedeck_core::providers::clear_all_caches();
                        let snap = rt.block_on(poll_snapshot(&core));
                        if cursor_burst_until.is_some() && cursor_signed_in(&snap) {
                            cursor_burst_until = None;
                        }
                        if antigravity_burst_until.is_some() && antigravity_ready(&snap) {
                            antigravity_burst_until = None;
                        }
                        shared.set(snap);
                        post_snapshot_ready(target_hwnd);
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if antigravity_burst_until.is_some() {
                            usagedeck_core::providers::antigravity::clear_cache();
                        }
                        let snap = rt.block_on(poll_snapshot(&core));
                        if cursor_burst_until.is_some() && cursor_signed_in(&snap) {
                            cursor_burst_until = None;
                        }
                        if antigravity_burst_until.is_some() && antigravity_ready(&snap) {
                            antigravity_burst_until = None;
                        }
                        shared.set(snap);
                        post_snapshot_ready(target_hwnd);
                    }
                }
            }
            stop_flag.store(true, Ordering::Release);
        });

    tx
}

fn cursor_signed_in(snap: &TaskbarSnapshot) -> bool {
    snap.items
        .iter()
        .any(|i| i.provider == ProviderKind::Cursor && !i.auth_expired)
}

fn antigravity_ready(snap: &TaskbarSnapshot) -> bool {
    snap.items.iter().any(|i| {
        i.provider == ProviderKind::Antigravity
            && !i.auth_expired
            && !i.taskbar_bars.is_empty()
            && i.antigravity_setup_issue.is_none()
    })
}

fn post_snapshot_ready(raw_hwnd: isize) {
    let hwnd = HWND(raw_hwnd as *mut std::ffi::c_void);
    // SAFETY: `PostMessageW` is thread-safe for posting custom `WM_APP` notifications.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_APP_SNAPSHOT, WPARAM(0), LPARAM(0));
    }
}
