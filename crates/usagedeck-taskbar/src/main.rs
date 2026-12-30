//! UsageDeck v2.0.0 — 100% pure-Rust Windows taskbar strip, anchored flyout,
//! native Settings dialog, background auto-updater, and headless CLI.
//!
//! Zero WebView2, zero Node/React, single-process native Win32 + Direct2D/DirectWrite.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod cli;
mod clipboard;
mod context_menu;
mod icons;
mod layout;
mod logging;
mod poller;
mod render;
mod safety;
mod settings_dialog;
mod taskbar;
mod tooltip;
mod updater;
mod window;

use poller::SharedSnapshot;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use usagedeck_core::store::{CredentialVault, Store};
use usagedeck_core::{crash, default_data_dir, default_log_dir};
use windows::core::{w, PCWSTR};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

/// How long a restarted UsageDeck waits for the one that started it.
const AFTER_EXIT_WAIT: Duration = Duration::from_secs(15);

fn show_fatal_dialog(msg: &str) {
    let text: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated UTF-16 message box shown only when GUI startup fails fatally.
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            w!("UsageDeck"),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn main() {
    crash::install(default_log_dir());
    let _ = logging::init();

    // Headless CLI modes, listed in `cli.rs`.
    if let Some(code) = cli::try_run() {
        std::process::exit(code);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let demo = cli::wants_demo(&args);
    let open_settings_on_start = cli::settings_page(&args);
    settings_dialog::usage_page::set_demo(demo);
    let explicit_updated = cli::wants_updated(&args);
    log::info!(
        "UsageDeck v{} starting (demo={demo}, settings={open_settings_on_start:?})",
        env!("CARGO_PKG_VERSION")
    );
    if let Some(pid) = cli::after_exit_pid(&args) {
        if !safety::wait_for_exit(pid, AFTER_EXIT_WAIT) {
            log::warn!("the UsageDeck that restarted itself is still running");
        }
    }

    // Single-instance guard so launching twice doesn't stack two strips on the taskbar. Also what
    // allows the safety step to touch the data folder: until here, nothing has.
    let Some(instance) = safety::InstanceLock::acquire() else {
        log::info!("another UsageDeck instance is already running; exiting");
        return;
    };

    // SAFETY: enable PerMonitorV2 DPI awareness and STA COM before creating any HWND, including
    // the message boxes of the safety step.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    // Back up, restore, or pause updates before anything else opens the data folder.
    let startup = safety::run_startup(demo);
    let version_changed = detect_just_updated(
        default_data_dir().as_deref(),
        env!("CARGO_PKG_VERSION"),
        explicit_updated,
        startup.record_version,
    );
    let just_updated = version_changed && !startup.went_back;
    log::info!(
        "startup check done (updated={just_updated}, went back={}, updates paused={})",
        startup.went_back,
        safety::update_hold().is_some()
    );

    // Sync Windows autostart registry entry with saved setting (skipped in dev/cargo builds).
    if let Some(dir) = default_data_dir() {
        let store = Store::new(dir, Box::new(CredentialVault));
        autostart::set_start_at_login(store.get_settings().start_at_login);
    }

    // Start the pure-Rust background auto-updater; downloads silently in the background and pauses
    // silent restart while Settings is open.
    let pause_flag = Arc::new(AtomicBool::new(false));
    let last_phase = std::sync::Mutex::new(updater::Phase::Idle);
    let updater_handle = updater::start_updater_with_options(updater::UpdaterOptions {
        pause_auto_install: pause_flag,
        on_update_starting: None,
        before_install: Some(Arc::new(safety::back_up_before_update)),
        on_status_change: Some(Arc::new(move |status| {
            let paused = safety::update_hold().is_some();
            let text = format_update_status(status, paused);
            let checking = matches!(
                status.phase,
                updater::Phase::Checking | updater::Phase::Downloading { .. }
            );
            settings_dialog::set_update_status_text(&text, checking);
            let ready_ver = match &status.phase {
                updater::Phase::Ready { version, .. } => Some(version.as_str()),
                _ => None,
            };
            settings_dialog::set_update_ready(ready_ver);

            let phase_changed = {
                let mut prev = last_phase
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if *prev != status.phase {
                    *prev = status.phase.clone();
                    true
                } else {
                    false
                }
            };
            if phase_changed && !settings_dialog::is_settings_open() {
                if let Some(toast) = toast_for_update_phase(status, paused) {
                    window::post_toast_from_any_thread(toast);
                }
            }
        })),
        ..Default::default()
    });
    safety::attach_updater(updater_handle.clone());

    let shared = SharedSnapshot::new(demo);
    if let Err(e) = window::run_ui(
        shared,
        updater_handle.clone(),
        demo,
        open_settings_on_start,
        just_updated,
        startup.notice,
    ) {
        log::error!("UsageDeck taskbar UI exited with error: {e}");
        show_fatal_dialog(&format!(
            "UsageDeck could not start its taskbar UI:\n\n{e}\n\nCheck %LOCALAPPDATA%\\com.usagedeck.app\\logs\\usagedeck.log for details."
        ));
    }

    updater_handle.stop();

    // SAFETY: balances CoInitializeEx.
    unsafe {
        CoUninitialize();
    }
    drop(instance);
}

/// Return `true` when UsageDeck just launched after an update (explicit `--updated` flag,
/// version change compared to `last-version.txt`, or upgrading from an older release that already
/// wrote `settings.json` before `last-version.txt` existed), and persist `current_version`.
///
/// Without `record` nothing is read or written and only the flag counts: a demo, or a pause that
/// could not be saved, must leave the version change for the next start to find.
fn detect_just_updated(
    data_dir: Option<&std::path::Path>,
    current_version: &str,
    explicit_flag: bool,
    record: bool,
) -> bool {
    let Some(dir) = data_dir.filter(|_| record) else {
        return explicit_flag;
    };
    let prev = safety::read_last_version(dir);

    let updated = if explicit_flag {
        true
    } else if let Some(ref prev_ver) = prev {
        prev_ver != current_version
    } else {
        dir.join("settings.json").exists()
    };

    if prev.as_deref() != Some(current_version) {
        if let Err(e) = safety::write_last_version(dir, current_version) {
            log::warn!("could not record the version that ran: {e}");
        }
    }
    updated
}

/// `paused`: automatic updates are on hold, so only a click installs.
fn format_update_status(status: &updater::UpdateStatus, paused: bool) -> String {
    match &status.phase {
        updater::Phase::Idle => format!("Version {}", status.current_version),
        updater::Phase::Checking => "Checking for updates…".to_string(),
        updater::Phase::Downloading { version } => format!("Downloading v{version}…"),
        updater::Phase::Ready { version, .. } if paused => {
            format!("Update v{version} ready — click Install to update")
        }
        updater::Phase::Ready { version, .. } => {
            format!("Update v{version} ready — click Install or close Settings")
        }
        updater::Phase::UpToDate => format!("Up to date (v{})", status.current_version),
        updater::Phase::Failed { message } => format!("Update check failed: {message}"),
    }
}

/// Format a brief taskbar toast for manual update-check phase transitions (when Settings is closed).
fn toast_for_update_phase(status: &updater::UpdateStatus, paused: bool) -> Option<String> {
    match &status.phase {
        updater::Phase::Idle | updater::Phase::Checking => None,
        updater::Phase::Downloading { version } => Some(format!("Downloading update v{version}…")),
        updater::Phase::UpToDate => Some(format!("Up to date (v{})", status.current_version)),
        updater::Phase::Failed { message } => Some(format!("Update check failed: {message}")),
        updater::Phase::Ready { version, .. } => status
            .last_check
            .as_ref()
            .is_some_and(|c| c.trigger == updater::Trigger::Manual)
            .then(|| {
                if paused {
                    format!("Update v{version} ready — install it from Settings")
                } else {
                    format!("Update v{version} ready — installing…")
                }
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use usagedeck_core::backup;
    use usagedeck_core::updater::status::LastCheck;

    #[test]
    fn detects_update_from_flag_version_change_or_legacy_settings() {
        let tmp = std::env::temp_dir().join(format!("usagedeck-ver-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Fresh install: no settings.json, no last-version.txt -> false, records version.
        assert!(!detect_just_updated(Some(&tmp), "2.5.0", false, true));
        assert_eq!(
            std::fs::read_to_string(tmp.join(backup::LAST_VERSION_FILE)).unwrap(),
            "2.5.0"
        );
        // Normal restart on same version -> false.
        assert!(!detect_just_updated(Some(&tmp), "2.5.0", false, true));
        // Explicit --updated flag -> true.
        assert!(detect_just_updated(Some(&tmp), "2.5.0", true, true));
        // Version bump -> true, then false on next restart.
        assert!(detect_just_updated(Some(&tmp), "2.6.0", false, true));
        assert!(!detect_just_updated(Some(&tmp), "2.6.0", false, true));

        // Legacy upgrade (settings.json exists, last-version.txt missing) -> true.
        let _ = std::fs::remove_file(tmp.join(backup::LAST_VERSION_FILE));
        std::fs::write(tmp.join("settings.json"), "{}").unwrap();
        assert!(detect_just_updated(Some(&tmp), "2.5.0", false, true));
        assert!(!detect_just_updated(Some(&tmp), "2.5.0", false, true));

        // A demo (or a pause that could not be saved) leaves the old version in the file, so the
        // next normal start still sees the change.
        assert!(!detect_just_updated(Some(&tmp), "2.6.0", false, false));
        assert!(detect_just_updated(Some(&tmp), "2.6.0", true, false));
        assert_eq!(safety::read_last_version(&tmp).as_deref(), Some("2.5.0"));
        assert!(detect_just_updated(Some(&tmp), "2.6.0", false, true));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn update_phase_toasts_cover_manual_results_and_stay_quiet_for_idle_and_background() {
        let make =
            |phase: updater::Phase, trigger: Option<updater::Trigger>| updater::UpdateStatus {
                phase,
                last_checked: Some(1_000),
                current_version: "2.16.12".into(),
                last_check: trigger.map(|t| LastCheck {
                    trigger: t,
                    result: "ok".into(),
                    latest_version: Some("2.16.12".into()),
                }),
            };
        let toast = |phase, trigger| toast_for_update_phase(&make(phase, trigger), false);

        assert_eq!(
            toast(updater::Phase::Idle, Some(updater::Trigger::Background)),
            None
        );
        assert_eq!(
            toast(updater::Phase::Checking, Some(updater::Trigger::Manual)),
            None
        );
        assert_eq!(
            toast(
                updater::Phase::Downloading {
                    version: "2.16.13".into(),
                },
                None,
            ),
            Some("Downloading update v2.16.13…".into())
        );
        assert_eq!(
            toast(updater::Phase::UpToDate, Some(updater::Trigger::Manual)),
            Some("Up to date (v2.16.12)".into())
        );
        assert_eq!(
            toast(
                updater::Phase::Failed {
                    message: "offline".into(),
                },
                Some(updater::Trigger::Manual),
            ),
            Some("Update check failed: offline".into())
        );
        assert_eq!(
            toast(
                updater::Phase::Ready {
                    version: "2.16.13".into(),
                    installer: PathBuf::from("setup.exe"),
                },
                Some(updater::Trigger::Background),
            ),
            None
        );
        assert_eq!(
            toast(
                updater::Phase::Ready {
                    version: "2.16.13".into(),
                    installer: PathBuf::from("setup.exe"),
                },
                Some(updater::Trigger::Manual),
            ),
            Some("Update v2.16.13 ready — installing…".into())
        );

        // While updates are paused, nothing may claim or suggest that it installs by itself.
        let ready = make(
            updater::Phase::Ready {
                version: "2.16.13".into(),
                installer: PathBuf::from("setup.exe"),
            },
            Some(updater::Trigger::Manual),
        );
        assert_eq!(
            toast_for_update_phase(&ready, true),
            Some("Update v2.16.13 ready — install it from Settings".into())
        );
        assert_eq!(
            format_update_status(&ready, true),
            "Update v2.16.13 ready — click Install to update"
        );
        assert_eq!(
            format_update_status(&ready, false),
            "Update v2.16.13 ready — click Install or close Settings"
        );
    }
}
