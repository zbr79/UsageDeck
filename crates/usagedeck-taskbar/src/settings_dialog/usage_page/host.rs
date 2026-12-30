//! Connects the Usage page to the Settings window: its clock, its worker, the pointer, the
//! keyboard and the save dialog. Everything the big window file does not have to know.

use super::{export, load, paint, Then, UsageAction};
use crate::settings_dialog::layout::{Action, DipRect, PageId, SIDEBAR_W_DIP};
use crate::settings_dialog::{SettingsState, SETTINGS_HWND};
use std::sync::atomic::Ordering;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, KillTimer, PostMessageW, SetTimer, WM_APP,
};

pub const WM_APP_USAGE: u32 = WM_APP + 24;
pub const WM_APP_USAGE_EXPORTED: u32 = WM_APP + 25;
pub const TIMER_USAGE_ID: usize = 303;

fn post(message: u32) {
    let raw = SETTINGS_HWND.load(Ordering::Acquire);
    if raw != 0 {
        let hwnd = HWND(raw as *mut std::ffi::c_void);
        // SAFETY: `PostMessageW` is thread-safe for custom `WM_APP` notifications.
        unsafe {
            let _ = PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0));
        }
    }
}

fn answered() {
    post(WM_APP_USAGE);
}

fn exported() {
    post(WM_APP_USAGE_EXPORTED);
}

/// Ask for the file name and write the CSV. Runs a message loop, so never call it inside a borrow
/// of the window's state.
pub fn run_export(hwnd: HWND, request: load::Request) {
    let path = export::pick_file(hwnd, &request);
    crate::settings_dialog::try_with_state(|state| {
        state.usage.set_exporting(path.is_some());
        state.rebuild_layout();
        state.invalidate();
    });
    if let Some(path) = path {
        export::start(request, path, exported);
    }
}

impl SettingsState {
    pub fn scale(&self) -> f32 {
        (self.dpi as f32 / 96.0).max(0.5)
    }

    /// Runs after every layout: the clock of the page, what the pointer is on now, and the ring
    /// around the control the keyboard is on.
    pub fn after_layout(&mut self) {
        // SAFETY: asks for the state of our own window.
        let minimised = unsafe { IsIconic(self.hwnd) }.as_bool();
        self.watch_usage(self.page == PageId::Usage && !minimised);
        self.find_usage_hover();
        self.layout.focus_ring = self.focused_stop().map(|i| {
            let r = self.layout.tab_stops[i].rect;
            DipRect::new(r.x - 2.0, r.y - 2.0, r.w + 4.0, r.h + 4.0)
        });
    }

    /// The page works only while it is in sight.
    pub fn watch_usage(&mut self, shown: bool) {
        let every = shown.then(|| self.usage.refresh_after_ms());
        let before = std::mem::replace(&mut self.usage_every_ms, every);
        if before == every {
            return;
        }
        // SAFETY: sets or stops a timer of our own window.
        unsafe {
            match every {
                Some(ms) => {
                    let _ = SetTimer(Some(self.hwnd), TIMER_USAGE_ID, ms, None);
                }
                None => {
                    let _ = KillTimer(Some(self.hwnd), TIMER_USAGE_ID);
                }
            }
        }
        if before.is_some() != shown {
            load::set_watched(shown);
            if shown {
                self.load_usage();
            }
        }
    }

    pub fn load_usage(&mut self) {
        load::ask(self.usage.request(), answered);
    }

    /// The worker has answers.
    pub fn take_usage(&mut self) {
        let mut new = false;
        for answer in load::take() {
            new |= self.usage.receive(answer);
        }
        if new && self.page == PageId::Usage {
            self.rebuild_layout();
            self.invalidate();
        }
    }

    /// The export is written, or not.
    pub fn take_usage_export(&mut self) {
        let Some(result) = export::take() else { return };
        self.usage.set_exporting(false);
        self.show_toast(match result {
            Ok(()) => "Usage exported as CSV".to_string(),
            Err(e) => format!("Couldn't export: {e}"),
        });
    }

    /// A click on the page. Returns what to export, if that is what was asked for.
    pub fn act_on_usage(&mut self, action: &UsageAction) -> Option<load::Request> {
        let then = self.usage.act(action);
        if then == Then::Load {
            self.load_usage();
        }
        self.rebuild_layout();
        self.invalidate();
        (then == Then::Export).then(|| self.usage.request())
    }

    fn find_usage_hover(&mut self) {
        let size = (self.client_w_dip, self.client_h_dip);
        let (scroll, pane) = (self.layout.scroll_y, self.layout.content_viewport);
        if let Some(layer) = &mut self.layout.usage {
            layer.hover = self.usage.hover(&layer.view, scroll, pane, size);
        }
    }

    /// The pointer moved to `at`, or away. Repaints the marks and tooltips that changed only.
    pub fn point_at(&mut self, at: Option<(f32, f32)>) {
        self.usage.set_pointer(at);
        let hover = |s: &Self| s.layout.usage.as_ref().and_then(|u| u.hover.clone());
        let before = hover(self);
        self.find_usage_hover();
        let now = hover(self);
        if before != now {
            for h in [before, now].into_iter().flatten() {
                for part in paint::hover_parts(&h, self.layout.scroll_y) {
                    self.invalidate_part(part);
                }
            }
        }
    }

    /// The control under the pointer changed from `before` to what it is now.
    pub fn invalidate_hovered(&self, before: Option<&Action>) {
        if self.page != PageId::Usage {
            self.invalidate();
            return;
        }
        let now = self.hovered_action.as_ref();
        for hit in &self.layout.hits {
            if Some(&hit.action) == before || Some(&hit.action) == now {
                self.invalidate_part(hit.rect);
            }
        }
        if let Some(bar) = &self.layout.scrollbar {
            self.invalidate_part(bar.track);
        }
    }

    fn invalidate_part(&self, part: DipRect) {
        let scale = self.scale();
        let px = RECT {
            left: (part.x * scale).floor() as i32 - 2,
            top: (part.y * scale).floor() as i32 - 2,
            right: ((part.x + part.w) * scale).ceil() as i32 + 2,
            bottom: ((part.y + part.h) * scale).ceil() as i32 + 2,
        };
        // SAFETY: invalidates part of our own window.
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), Some(&px), false);
        }
    }

    // ---- Keyboard ----

    /// Which of `layout.tab_stops` the keyboard is on.
    fn focused_stop(&self) -> Option<usize> {
        let focus = self.focus.as_ref()?;
        self.layout.tab_stops.iter().position(|s| s.action == *focus)
    }

    /// Tab: on to the next control, or back, and bring it into sight.
    pub fn move_focus(&mut self, back: bool) {
        let Some(next) = next_stop(&self.layout.tab_stops, self.focused_stop(), back) else {
            return;
        };
        let stop = self.layout.tab_stops[next].clone();
        self.focus = Some(stop.action);
        let pane = self.layout.content_viewport;
        if stop.rect.x >= SIDEBAR_W_DIP {
            let (top, bottom) = (pane.y + 24.0, pane.y + pane.h - 24.0);
            if stop.rect.y < top {
                self.scroll_y -= top - stop.rect.y;
            } else if stop.rect.y + stop.rect.h > bottom {
                self.scroll_y += stop.rect.y + stop.rect.h - bottom;
            }
        }
        self.rebuild_layout();
        self.invalidate();
    }

    /// Enter or Space: what the focused control does.
    pub fn focused_action(&self) -> Option<Action> {
        let stop = &self.layout.tab_stops[self.focused_stop()?];
        stop.enabled.then(|| stop.action.clone())
    }

    /// A click takes the ring away.
    pub fn drop_focus(&mut self) {
        if self.focus.take().is_some() {
            self.layout.focus_ring = None;
            self.invalidate();
        }
    }
}

/// The next control that can be used and does something else than the present one, round and round.
pub fn next_stop(
    stops: &[crate::settings_dialog::layout::HitRegion],
    now: Option<usize>,
    back: bool,
) -> Option<usize> {
    let n = stops.len();
    let first = match (now, back) {
        (Some(i), false) => i + 1,
        (Some(i), true) => i + n - 1,
        (None, false) => 0,
        (None, true) => n.checked_sub(1)?,
    };
    (0..n)
        .map(|step| (if back { first + n - step } else { first + step }) % n)
        .find(|i| stops[*i].enabled && now.is_none_or(|now| stops[*i].action != stops[now].action))
}
