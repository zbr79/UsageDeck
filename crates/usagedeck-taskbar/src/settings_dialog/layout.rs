//! Pure-Rust layout & hit-testing model for the native Direct2D Settings window.
//!
//! Computes exact DIP geometry for the fixed 232 DIP left navigation sidebar,
//! the scrollable right-hand content pane across all 7 pages (General, Widget,
//! Claude, Codex, Cursor, Grok Bot, OpenCode), custom scrollbar, and inline toast.

use crate::settings_dialog::theme::{
    calibration_text, format_share_pct, format_snooze_duration, format_usd, format_usd_rate,
    plan_badge_tone, spend_series, BadgeTone, SpendRange,
};
use crate::settings_dialog::usage_page::{Hover, Room, UsageAction, UsagePage, UsageView};
use crate::updater::parse_current_version;
use chrono::{DateTime, Local};
use std::collections::HashSet;
use std::rc::Rc;
use usagedeck_core::backup::{Backup, Trigger};
use usagedeck_core::store::{
    AppSkin, PanelTheme, Settings, TaskbarExhaustedStyle, TaskbarMeterStyle, ThemeMode,
    WidgetProvider,
};
use usagedeck_core::updater::hold::UpdateHold;
use usagedeck_core::updater::release::Version;
use usagedeck_core::view::{
    BarSeverity, BarView, ProviderKind, SettingsAccountRow, SettingsSnapshot,
};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

pub const DEFAULT_WIN_W_DIP: f32 = 960.0;
pub const DEFAULT_WIN_H_DIP: f32 = 680.0;
pub const MIN_WIN_W_DIP: f32 = 640.0;
pub const MIN_WIN_H_DIP: f32 = 480.0;

pub const SIDEBAR_W_DIP: f32 = 232.0;
pub const MAX_CONTENT_W_DIP: f32 = 960.0;
pub const CONTENT_PAD_X_DIP: f32 = 32.0;
pub const CONTENT_PAD_TOP_DIP: f32 = 28.0;
pub const CONTENT_PAD_BOTTOM_DIP: f32 = 36.0;

/// Status text from the click on "Install v…" until the installer takes over.
pub const INSTALLING_TEXT: &str = "Installing update…";
/// How long the Backups card says "Backed up just now".
const BACKUP_DONE_SHOWN_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DipRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl DipRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    pub fn to_d2d(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        }
    }

    pub fn offset_y(self, dy: f32) -> Self {
        Self {
            y: self.y + dy,
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PageId {
    General,
    Usage,
    Widget,
    Style,
    Provider(ProviderKind),
}

impl PageId {
    pub fn title(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Usage => "Usage",
            Self::Widget => "Widget",
            Self::Style => "Style",
            Self::Provider(p) => p.display_name(),
        }
    }

    pub fn window_title(self) -> String {
        format!("{} - UsageDeck Settings", self.title())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    SelectPage(PageId),
    CheckUpdates,
    ToggleAutomaticUpdates,
    BackUpNow,
    RestoreBackup,
    OpenBackupFolder,
    OpenAccountFolder,
    OpenLogFolder,
    CopyDiagnostics,
    QuitApp,
    ToggleStartAtLogin,
    ToggleHideInFullscreen,
    ToggleAutoHideExhausted,
    SetPanelTheme(PanelTheme),
    SetAppSkin(AppSkin),
    SetWidgetTheme(ThemeMode),
    SetMeterStyle(TaskbarMeterStyle),
    SetExhaustedStyle(TaskbarExhaustedStyle),
    MoveProviderUp(WidgetProvider),
    MoveProviderDown(WidgetProvider),
    ToggleProviderEnabled(WidgetProvider),
    ToggleSnoozedExpand(WidgetProvider),
    ShowAccountOnWidget {
        provider: ProviderKind,
        account_id: String,
    },
    ToggleShowProviderNames,
    ToggleSystemMonitor,
    RefreshData,
    OpenAccountMenu {
        provider: ProviderKind,
        account_id: String,
        label: String,
        nickname: Option<String>,
        hidden: bool,
        unsubscribed: bool,
        subscription_ends_at: Option<String>,
    },
    ToggleBar {
        provider: WidgetProvider,
        bar_id: String,
    },
    ToggleFableShade,
    SetHourlyTarget,
    ClearHourlyTarget,
    SetSpendRange(SpendRange),
    AddOpenCodeAccount,
    ToggleDeepSeekPeakWarning,
    InstallAntigravityCli,
    SignInAntigravityCli,
    Usage(UsageAction),
}

#[derive(Clone, Debug)]
pub struct HitRegion {
    pub rect: DipRect,
    pub action: Action,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonStyle {
    Primary,
    Secondary,
    GhostIcon,
    Pill,
}

#[derive(Clone, Debug)]
pub struct NavRow {
    pub rect: DipRect,
    pub label: &'static str,
    pub provider_icon: Option<ProviderKind>,
    pub selected: bool,
    pub show_dot: bool,
    pub action: Action,
}

#[derive(Clone, Debug)]
pub struct SegOption {
    pub rect: DipRect,
    pub label: &'static str,
    pub selected: bool,
    pub action: Action,
}

#[derive(Clone, Debug)]
pub struct BarChip {
    pub rect: DipRect,
    pub label: String,
    pub checked: bool,
    pub disabled: bool,
    pub action: Action,
}

#[derive(Clone, Debug)]
pub struct TableColSpec {
    pub id: String,
    pub header: String,
    pub x: f32,
    pub w: f32,
}

#[derive(Clone, Debug)]
pub struct TableCellRender {
    pub x: f32,
    pub w: f32,
    pub percent_text: String,
    pub percent_val: Option<f64>,
    pub reset_text: Option<String>,
    pub severity: BarSeverity,
    pub dimmed: bool,
}

#[derive(Clone, Debug)]
pub struct AccountRowRender {
    pub rect: DipRect,
    pub active: bool,
    pub hidden: bool,
    pub unsubscribed: bool,
    pub name: String,
    pub sub_label: Option<(String, bool)>,
    pub warning: Option<String>,
    pub plan: Option<(String, BadgeTone)>,
    pub cells: Vec<TableCellRender>,
    pub note: Option<(f32, f32, String)>,
    pub extra: Option<(f32, f32, String, bool)>,
    pub show_btn: Option<(DipRect, Action)>,
    pub menu_btn: DipRect,
    pub menu_action: Action,
}

#[derive(Clone, Debug)]
pub struct SpendChartRender {
    pub card_rect: DipRect,
    pub header_title: String,
    pub plot_rect: DipRect,
    pub points: Vec<(f64, f64)>,
    pub peak_label: String,
    pub left_label: String,
    pub models: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub enum ContentItem {
    PageHeader {
        rect: DipRect,
        icon: Option<ProviderKind>,
        title: String,
        subtitle: Option<String>,
    },
    SectionHeading {
        rect: DipRect,
        text: String,
    },
    Card {
        rect: DipRect,
    },
    Divider {
        rect: DipRect,
    },
    AppIcon {
        rect: DipRect,
    },
    ProviderIcon {
        rect: DipRect,
        kind: ProviderKind,
    },
    Text {
        rect: DipRect,
        text: String,
        size: f32,
        semi_bold: bool,
        muted: bool,
        warn: bool,
        align_right: bool,
        align_center: bool,
        mono: bool,
        wrap: bool,
    },
    Button {
        rect: DipRect,
        label: String,
        style: ButtonStyle,
        disabled: bool,
        action: Action,
    },
    Toggle {
        rect: DipRect,
        checked: bool,
        action: Action,
    },
    SegmentedControl {
        track: DipRect,
        options: Vec<SegOption>,
    },
    BarChipRow {
        chips: Vec<BarChip>,
    },
    AccountTable {
        card_rect: DipRect,
        header_rect: DipRect,
        account_col_x: f32,
        account_col_w: f32,
        cols: Vec<TableColSpec>,
        extra_header: Option<(f32, f32, String)>,
        rows: Vec<AccountRowRender>,
    },
    SpendChart(SpendChartRender),
    MeterStyleCard {
        rect: DipRect,
        style: TaskbarMeterStyle,
        title: &'static str,
        subtitle: &'static str,
        selected: bool,
        action: Action,
    },
    ExhaustedStyleCard {
        rect: DipRect,
        style: TaskbarExhaustedStyle,
        title: &'static str,
        subtitle: &'static str,
        selected: bool,
        action: Action,
    },
}

#[derive(Clone, Debug)]
pub struct ScrollbarGeometry {
    pub track: DipRect,
    pub thumb: DipRect,
    pub max_scroll: f32,
}

/// The Usage page as it was laid out, and what the pointer is on.
#[derive(Clone, Debug)]
pub struct UsageLayer {
    pub view: Rc<UsageView>,
    pub hover: Option<Hover>,
}

#[derive(Clone, Debug)]
pub struct SettingsLayout {
    pub client_h: f32,
    pub nav_rows: Vec<NavRow>,
    pub nav_accounts_label: DipRect,
    pub nav_update_btn: Option<(DipRect, String)>,
    pub content_viewport: DipRect,
    pub scroll_y: f32,
    pub content_height: f32,
    pub content_items: Vec<ContentItem>,
    pub scrollbar: Option<ScrollbarGeometry>,
    pub hits: Vec<HitRegion>,
    pub row_context_hits: Vec<HitRegion>,
    /// Every control in the order Tab goes through them, scrolled but not cut off at the window.
    pub tab_stops: Vec<HitRegion>,
    /// Around the control the keyboard is on.
    pub focus_ring: Option<DipRect>,
    pub usage: Option<UsageLayer>,
    pub toast: Option<(DipRect, String)>,
}

/// Where "Back up now" is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackupRun {
    Idle,
    Running,
    Done { at_ms: u64 },
    Failed(String),
}

pub struct LayoutInput<'a> {
    pub client_w: f32,
    pub client_h: f32,
    pub page: PageId,
    pub settings: &'a Settings,
    pub snapshot: Option<&'a SettingsSnapshot>,
    pub loading: bool,
    pub app_version: &'a str,
    pub update_status_text: &'a str,
    pub update_checking: bool,
    pub update_ready_version: Option<&'a str>,
    /// `None` when updates install by themselves.
    pub update_hold: Option<&'a UpdateHold>,
    pub last_backup: Option<&'a Backup>,
    pub backup_run: &'a BackupRun,
    pub expanded_snoozed: Option<WidgetProvider>,
    pub spend_range: SpendRange,
    pub scroll_y: f32,
    pub now_ms: u64,
    pub toast: Option<&'a str>,
    /// What the Usage page shows, and the device pixels per DIP it is drawn at.
    pub usage: Option<(&'a UsagePage, f32)>,
}

pub fn provider_enabled(settings: &Settings, wp: WidgetProvider) -> bool {
    match wp {
        WidgetProvider::Claude => settings.claude_enabled,
        WidgetProvider::Cursor => settings.cursor_enabled,
        WidgetProvider::Codex => settings.codex_enabled,
        WidgetProvider::Grok => settings.grok_enabled,
        WidgetProvider::Opencode => settings.opencode_enabled,
        WidgetProvider::Antigravity => settings.antigravity_enabled,
        WidgetProvider::Copilot => settings.copilot_enabled,
    }
}

pub fn provider_bars(
    wp: WidgetProvider,
    scoped_label: Option<&str>,
) -> Vec<(&'static str, String)> {
    match wp {
        WidgetProvider::Opencode => vec![
            ("rolling", "Rolling (R)".to_string()),
            ("weekly", "Weekly (W)".to_string()),
            ("monthly", "Monthly (M)".to_string()),
        ],
        WidgetProvider::Cursor => vec![
            ("firstParty", "First Party".to_string()),
            ("api", "API".to_string()),
        ],
        WidgetProvider::Grok => vec![("weekly", "Weekly".to_string())],
        WidgetProvider::Codex | WidgetProvider::Antigravity => vec![
            ("fiveHour", "5-hour (5h)".to_string()),
            ("weekly", "Weekly".to_string()),
        ],
        WidgetProvider::Copilot => vec![
            ("monthly", "Monthly (M)".to_string()),
            ("chat", "Monthly chat (Free plan)".to_string()),
        ],
        WidgetProvider::Claude => vec![
            ("fiveHour", "5-hour (5h)".to_string()),
            ("weekly", "Weekly".to_string()),
            (
                "scoped",
                scoped_label
                    .map(|s| format!("{s} weekly"))
                    .unwrap_or_else(|| "Per-model weekly".to_string()),
            ),
        ],
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HiddenWidgetEntry {
    provider: WidgetProvider,
    account_id: String,
    name: String,
    detail: String,
    sort_key: u64,
}

fn parse_provider_prefix(prefix: &str) -> Option<WidgetProvider> {
    match prefix.to_ascii_lowercase().as_str() {
        "opencode" => Some(WidgetProvider::Opencode),
        "cursor" => Some(WidgetProvider::Cursor),
        "grok" => Some(WidgetProvider::Grok),
        "codex" => Some(WidgetProvider::Codex),
        "claude" => Some(WidgetProvider::Claude),
        "antigravity" => Some(WidgetProvider::Antigravity),
        "copilot" => Some(WidgetProvider::Copilot),
        _ => None,
    }
}

fn format_hidden_entry_name(
    settings: &Settings,
    provider: WidgetProvider,
    full_key: &str,
    id: &str,
) -> String {
    let kind = ProviderKind::from_widget_provider(provider);
    if let Some(nick) = settings
        .display_names
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(full_key) || k.eq_ignore_ascii_case(id))
        .and_then(|(_, v)| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return nick.to_string();
    }
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(kind.key_prefix()) {
        kind.display_name().to_string()
    } else {
        trimmed.to_string()
    }
}

fn active_snooze_until_for(
    settings: &Settings,
    kind: ProviderKind,
    account_id: &str,
    now_ms: u64,
) -> Option<u64> {
    let key = format!("{}:{}", kind.key_prefix(), account_id.trim());
    settings
        .snoozed_until
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&key))
        .and_then(|(_, &until)| (until > now_ms).then_some(until))
}

fn hidden_widget_entries(settings: &Settings, now_ms: u64) -> Vec<HiddenWidgetEntry> {
    let mut out = Vec::new();
    let mut seen: Vec<(WidgetProvider, String)> = Vec::new();

    // 1. Active snoozed-until-reset cards.
    for (key, &until) in &settings.snoozed_until {
        if until <= now_ms {
            continue;
        }
        let Some((prefix, id)) = key.split_once(':') else {
            continue;
        };
        let Some(provider) = parse_provider_prefix(prefix) else {
            continue;
        };
        let norm_id = id.trim().to_ascii_lowercase();
        if norm_id.is_empty() || seen.iter().any(|(p, s)| *p == provider && *s == norm_id) {
            continue;
        }
        seen.push((provider, norm_id));
        let name = format_hidden_entry_name(settings, provider, key, id);
        let detail = format!(
            "back in {}",
            format_snooze_duration(until.saturating_sub(now_ms))
        );
        out.push(HiddenWidgetEntry {
            provider,
            account_id: id.trim().to_string(),
            name,
            detail,
            sort_key: until,
        });
    }

    // 2. Accounts manually hidden from the widget (`disabled_accounts`).
    for raw in &settings.disabled_accounts {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (provider, id, full_key) = if let Some((prefix, id)) = trimmed.split_once(':') {
            let Some(p) = parse_provider_prefix(prefix) else {
                continue;
            };
            (p, id.trim(), trimmed.to_string())
        } else {
            // OpenCode stores bare lowercased emails in `disabled_accounts`.
            (
                WidgetProvider::Opencode,
                trimmed,
                format!("opencode:{trimmed}"),
            )
        };
        let norm_id = id.to_ascii_lowercase();
        if norm_id.is_empty() || seen.iter().any(|(p, s)| *p == provider && *s == norm_id) {
            continue;
        }
        seen.push((provider, norm_id));
        let name = format_hidden_entry_name(settings, provider, &full_key, id);
        out.push(HiddenWidgetEntry {
            provider,
            account_id: id.to_string(),
            name,
            detail: "hidden from widget".to_string(),
            sort_key: u64::MAX,
        });
    }

    out.sort_by_key(|e| e.sort_key);
    out
}

pub fn build_layout(input: &LayoutInput<'_>) -> SettingsLayout {
    let cw = input.client_w.max(320.0);
    let ch = input.client_h.max(240.0);
    let mut hits: Vec<HitRegion> = Vec::new();
    let mut row_context_hits: Vec<HitRegion> = Vec::new();

    // ---- 1. Left Sidebar (232 DIP fixed) ----
    let mut nav_rows = Vec::new();
    let nav_x = 10.0;
    let nav_w = SIDEBAR_W_DIP - 20.0;
    let mut ny = 14.0;
    let update_ready = input.update_ready_version.is_some();

    for (page_id, show_dot) in [
        (PageId::General, update_ready),
        (PageId::Usage, false),
        (PageId::Widget, false),
        (PageId::Style, false),
    ] {
        let rect = DipRect::new(nav_x, ny, nav_w, 36.0);
        let action = Action::SelectPage(page_id);
        nav_rows.push(NavRow {
            rect,
            label: page_id.title(),
            provider_icon: None,
            selected: input.page == page_id,
            show_dot,
            action: action.clone(),
        });
        hits.push(HitRegion {
            rect,
            action,
            enabled: true,
        });
        ny += 38.0;
    }

    ny += 14.0;
    let nav_accounts_label = DipRect::new(nav_x + 12.0, ny, nav_w - 16.0, 18.0);
    ny += 22.0;

    for &wp in &input.settings.provider_order {
        let kind = ProviderKind::from_widget_provider(wp);
        let page_id = PageId::Provider(kind);
        let rect = DipRect::new(nav_x, ny, nav_w, 36.0);
        let action = Action::SelectPage(page_id);
        nav_rows.push(NavRow {
            rect,
            label: kind.display_name(),
            provider_icon: Some(kind),
            selected: input.page == page_id,
            show_dot: false,
            action: action.clone(),
        });
        hits.push(HitRegion {
            rect,
            action,
            enabled: true,
        });
        ny += 38.0;
    }

    let nav_update_btn = input.update_ready_version.map(|ver| {
        let rect = DipRect::new(nav_x, (ch - 48.0).max(ny + 8.0), nav_w, 36.0);
        hits.push(HitRegion {
            rect,
            action: Action::CheckUpdates,
            enabled: true,
        });
        let label = if ver.is_empty() {
            "Install update".to_string()
        } else {
            format!("Install v{ver}")
        };
        (rect, label)
    });

    // ---- 2. Right Content Pane ----
    let content_viewport = DipRect::new(SIDEBAR_W_DIP, 0.0, (cw - SIDEBAR_W_DIP).max(120.0), ch);
    let inner_avail = (content_viewport.w - CONTENT_PAD_X_DIP * 2.0 - 10.0).max(260.0);
    let col_w = inner_avail.min(MAX_CONTENT_W_DIP);
    let col_x = content_viewport.x + CONTENT_PAD_X_DIP;

    let mut builder = ContentBuilder::new(col_x, col_w);
    let mut usage = None;
    match input.page {
        PageId::General => build_general_page(&mut builder, input),
        PageId::Usage => {
            if let Some((page, scale)) = input.usage {
                let room = Room {
                    x: col_x,
                    w: col_w,
                    scale,
                };
                let view = page.view(room);
                builder.y = view.height - CONTENT_PAD_BOTTOM_DIP;
                builder.items = view.controls.clone();
                builder.hits = view.hits.clone();
                usage = Some((UsageLayer { view, hover: None }, scale));
            }
        }
        PageId::Widget => build_widget_page(&mut builder, input),
        PageId::Style => build_style_page(&mut builder, input),
        PageId::Provider(ProviderKind::OpenCode) => build_opencode_page(&mut builder, input),
        PageId::Provider(kind) => build_provider_page(&mut builder, kind, input),
    }

    let content_height = builder.y + CONTENT_PAD_BOTTOM_DIP;
    let max_scroll = (content_height - ch).max(0.0);
    let mut scroll_y = input.scroll_y.clamp(0.0, max_scroll);
    let usage = usage.map(|(layer, scale)| {
        // Its edges are on whole pixels, and have to stay there.
        scroll_y = (scroll_y * scale).round() / scale;
        layer
    });

    let mut tab_stops = hits.clone();
    // Shift content-space hit regions into client-space and clip to content_viewport.
    for h in builder.hits {
        let shifted = h.rect.offset_y(-scroll_y);
        tab_stops.push(HitRegion {
            rect: shifted,
            ..h.clone()
        });
        if shifted.y + shifted.h > content_viewport.y
            && shifted.y < content_viewport.y + content_viewport.h
        {
            hits.push(HitRegion {
                rect: shifted,
                action: h.action,
                enabled: h.enabled,
            });
        }
    }
    for h in builder.row_context_hits {
        let shifted = h.rect.offset_y(-scroll_y);
        if shifted.y + shifted.h > content_viewport.y
            && shifted.y < content_viewport.y + content_viewport.h
        {
            row_context_hits.push(HitRegion {
                rect: shifted,
                action: h.action,
                enabled: h.enabled,
            });
        }
    }

    // Custom scrollbar geometry when overflowing.
    let scrollbar = if max_scroll > 0.5 {
        let track = DipRect::new(cw - 10.0, 8.0, 6.0, (ch - 16.0).max(32.0));
        let ratio = (ch / content_height).clamp(0.08, 1.0);
        let thumb_h = (track.h * ratio).max(28.0);
        let travel = (track.h - thumb_h).max(0.0);
        let thumb_y = track.y + (scroll_y / max_scroll) * travel;
        Some(ScrollbarGeometry {
            track,
            thumb: DipRect::new(track.x, thumb_y, track.w, thumb_h),
            max_scroll,
        })
    } else {
        None
    };

    // Inline bottom-right toast.
    let toast = input.toast.filter(|t| !t.is_empty()).map(|msg| {
        let est_w = (msg.chars().count() as f32 * 7.2 + 32.0).clamp(130.0, 360.0);
        let rect = DipRect::new(cw - est_w - 20.0, ch - 52.0, est_w, 34.0);
        (rect, msg.to_string())
    });

    SettingsLayout {
        client_h: ch,
        nav_rows,
        nav_accounts_label,
        nav_update_btn,
        content_viewport,
        scroll_y,
        content_height,
        content_items: builder.items,
        scrollbar,
        hits,
        row_context_hits,
        tab_stops,
        focus_ring: None,
        usage,
        toast,
    }
}

struct ContentBuilder {
    x: f32,
    w: f32,
    y: f32,
    items: Vec<ContentItem>,
    hits: Vec<HitRegion>,
    row_context_hits: Vec<HitRegion>,
}

impl ContentBuilder {
    fn new(x: f32, w: f32) -> Self {
        Self {
            x,
            w,
            y: CONTENT_PAD_TOP_DIP,
            items: Vec::new(),
            hits: Vec::new(),
            row_context_hits: Vec::new(),
        }
    }

    fn add_hit(&mut self, rect: DipRect, action: Action, enabled: bool) {
        self.hits.push(HitRegion {
            rect,
            action,
            enabled,
        });
    }

    fn add_page_header(
        &mut self,
        icon: Option<ProviderKind>,
        title: impl Into<String>,
        subtitle: Option<String>,
        right_buttons: &[(String, ButtonStyle, bool, Action)],
    ) {
        let h = if subtitle.is_some() { 48.0 } else { 40.0 };
        let rect = DipRect::new(self.x, self.y, self.w, h);
        self.items.push(ContentItem::PageHeader {
            rect,
            icon,
            title: title.into(),
            subtitle,
        });

        let mut rx = self.x + self.w;
        for (label, style, disabled, action) in right_buttons.iter().rev() {
            let bw = estimate_btn_width(label, *style);
            rx -= bw;
            let brect = DipRect::new(rx, self.y + (h - 32.0) * 0.5, bw, 32.0);
            self.items.push(ContentItem::Button {
                rect: brect,
                label: label.clone(),
                style: *style,
                disabled: *disabled,
                action: action.clone(),
            });
            self.add_hit(brect, action.clone(), !disabled);
            rx -= 8.0;
        }
        self.y += h + 20.0;
    }

    fn add_section_heading(&mut self, title: &str, top_gap: f32) {
        self.y += top_gap;
        self.items.push(ContentItem::SectionHeading {
            rect: DipRect::new(self.x, self.y, self.w, 20.0),
            text: title.to_string(),
        });
        self.y += 26.0;
    }

    fn add_toggle_row(
        &mut self,
        title: &str,
        subtitle: Option<&str>,
        checked: bool,
        action: Action,
    ) {
        let text_w = (self.w - 84.0).max(100.0);
        let subtitle = subtitle.map(|text| (text, false));
        let row_h = row_height(subtitle, text_w);
        let card = DipRect::new(self.x, self.y, self.w, row_h);
        self.items.push(ContentItem::Card { rect: card });
        self.add_row_text(self.x + 16.0, text_w, title, subtitle, false);

        let toggle = DipRect::new(
            self.x + self.w - 16.0 - 40.0,
            self.y + (row_h - 20.0) * 0.5,
            40.0,
            20.0,
        );
        self.items.push(ContentItem::Toggle {
            rect: toggle,
            checked,
            action: action.clone(),
        });
        // Generous 28px vertical hit box for WinUI toggle accessibility.
        self.add_hit(
            DipRect::new(
                toggle.x - 4.0,
                toggle.y - 6.0,
                toggle.w + 8.0,
                toggle.h + 12.0,
            ),
            action,
            true,
        );
        self.y += row_h + 4.0;
    }

    /// Title and subtitle of a card row starting at `self.y`. The subtitle is `(text, warn)` and
    /// wraps when it is wider than `w`; [`row_height`] makes the room for it.
    fn add_row_text(
        &mut self,
        x: f32,
        w: f32,
        title: &str,
        subtitle: Option<(&str, bool)>,
        at_top: bool,
    ) {
        let title_y = if subtitle.is_some() || at_top {
            14.0
        } else {
            (ROW_H - 20.0) * 0.5
        };
        self.items.push(ContentItem::Text {
            rect: DipRect::new(x, self.y + title_y, w, 20.0),
            text: title.to_string(),
            size: 14.0,
            semi_bold: false,
            muted: false,
            warn: false,
            align_right: false,
            align_center: false,
            mono: false,
            wrap: false,
        });
        let Some((text, warn)) = subtitle else {
            return;
        };
        let lines = text_lines(text, SUBTITLE_SIZE, w);
        let rect = if lines > 1 {
            // Wrapped text starts at the top of its box, a single line sits in the middle.
            DipRect::new(x, self.y + 37.0, w, lines as f32 * SUBTITLE_LINE_H)
        } else {
            DipRect::new(x, self.y + 36.0, w, 18.0)
        };
        self.items.push(ContentItem::Text {
            rect,
            text: text.to_string(),
            size: SUBTITLE_SIZE,
            semi_bold: false,
            muted: !warn,
            warn,
            align_right: false,
            align_center: false,
            mono: false,
            wrap: lines > 1,
        });
    }

    /// A card row with buttons (`label, enabled, action`) on the right. Where the window is too
    /// narrow for the title next to them, they go below the text, on as many lines as they need.
    fn add_button_row(
        &mut self,
        title: &str,
        subtitle: Option<(&str, bool)>,
        buttons: &[(&str, bool, Action)],
    ) {
        const GAP: f32 = 8.0;
        let left = self.x + 16.0;
        let inner_w = self.w - 32.0;
        let mut widths: Vec<f32> = buttons
            .iter()
            .map(|(label, _, _)| estimate_btn_width(label, ButtonStyle::Secondary))
            .collect();
        let total_w = widths.iter().sum::<f32>() + GAP * widths.len().saturating_sub(1) as f32;
        let beside_w = inner_w - total_w - 16.0;
        let below = beside_w < estimate_text_width(title, 14.0);

        let mut rects = Vec::with_capacity(buttons.len());
        let (text_w, row_h) = if below {
            let text_bottom = match subtitle {
                Some(_) => row_height(subtitle, inner_w) - 15.0,
                None => 34.0,
            };
            let mut bx = left;
            let mut by = self.y + text_bottom + 10.0;
            for w in &mut widths {
                // Slightly tighter than next to the text, so three short buttons share one line.
                *w -= 8.0;
                if bx > left && bx + *w > left + inner_w {
                    bx = left;
                    by += 32.0 + GAP;
                }
                rects.push(DipRect::new(bx, by, *w, 32.0));
                bx += *w + GAP;
            }
            (inner_w, by + 32.0 + 16.0 - self.y)
        } else {
            let row_h = row_height(subtitle, beside_w);
            let mut bx = left + inner_w - total_w;
            for w in &widths {
                rects.push(DipRect::new(bx, self.y + (row_h - 32.0) * 0.5, *w, 32.0));
                bx += *w + GAP;
            }
            (beside_w, row_h)
        };

        self.items.push(ContentItem::Card {
            rect: DipRect::new(self.x, self.y, self.w, row_h),
        });
        self.add_row_text(left, text_w, title, subtitle, below);
        for ((label, enabled, action), rect) in buttons.iter().zip(rects) {
            self.items.push(ContentItem::Button {
                rect,
                label: (*label).to_string(),
                style: ButtonStyle::Secondary,
                disabled: !enabled,
                action: action.clone(),
            });
            self.add_hit(rect, action.clone(), *enabled);
        }
        self.y += row_h + 4.0;
    }

    fn add_segmented_row(&mut self, title: &str, options: &[(&'static str, bool, Action)]) {
        let row_h = 68.0;
        let card = DipRect::new(self.x, self.y, self.w, row_h);
        self.items.push(ContentItem::Card { rect: card });

        let seg_h = 34.0;
        let mut opt_widths = Vec::with_capacity(options.len());
        let mut total_w = 6.0;
        for (idx, (lbl, _, _)) in options.iter().enumerate() {
            let ow = (lbl.len() as f32 * 7.6 + 24.0).max(58.0);
            opt_widths.push(ow);
            total_w += ow;
            if idx + 1 < options.len() {
                total_w += 2.0;
            }
        }

        let track = DipRect::new(
            self.x + self.w - 16.0 - total_w,
            self.y + (row_h - seg_h) * 0.5,
            total_w,
            seg_h,
        );
        let text_w = (track.x - self.x - 24.0).max(80.0);
        self.items.push(ContentItem::Text {
            rect: DipRect::new(self.x + 16.0, self.y + (row_h - 20.0) * 0.5, text_w, 20.0),
            text: title.to_string(),
            size: 14.0,
            semi_bold: false,
            muted: false,
            warn: false,
            align_right: false,
            align_center: false,
            mono: false,
            wrap: false,
        });

        let mut ox = track.x + 3.0;
        let mut built_opts = Vec::with_capacity(options.len());
        for ((lbl, selected, action), ow) in options.iter().zip(opt_widths) {
            let orect = DipRect::new(ox, track.y + 3.0, ow, seg_h - 6.0);
            built_opts.push(SegOption {
                rect: orect,
                label: lbl,
                selected: *selected,
                action: action.clone(),
            });
            self.add_hit(orect, action.clone(), true);
            ox += ow + 2.0;
        }
        self.items.push(ContentItem::SegmentedControl {
            track,
            options: built_opts,
        });
        self.y += row_h + 4.0;
    }

    fn add_bars_section(
        &mut self,
        wp: WidgetProvider,
        settings: &Settings,
        scoped_label: Option<&str>,
    ) {
        self.add_section_heading("Bars", 24.0);
        let bars = provider_bars(wp, scoped_label);
        let hidden = settings
            .hidden_bars
            .get(&wp)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let on_count = bars
            .iter()
            .filter(|(id, _)| !hidden.iter().any(|h| h == id))
            .count();

        let row_h = 68.0;
        let card = DipRect::new(self.x, self.y, self.w, row_h);
        self.items.push(ContentItem::Card { rect: card });

        let mut chip_widths = Vec::with_capacity(bars.len());
        let mut total_chips_w = 0.0;
        for (idx, (_, label)) in bars.iter().enumerate() {
            let cw = (label.chars().count() as f32 * 6.8 + 34.0).max(74.0);
            chip_widths.push(cw);
            total_chips_w += cw;
            if idx + 1 < bars.len() {
                total_chips_w += 6.0;
            }
        }

        let start_x = (self.x + self.w - 16.0 - total_chips_w).max(self.x + 130.0);
        let title_w = (start_x - self.x - 24.0).max(80.0);
        self.items.push(ContentItem::Text {
            rect: DipRect::new(self.x + 16.0, self.y + (row_h - 20.0) * 0.5, title_w, 20.0),
            text: "Widget bars".to_string(),
            size: 14.0,
            semi_bold: false,
            muted: false,
            warn: false,
            align_right: false,
            align_center: false,
            mono: false,
            wrap: false,
        });

        let mut cx = start_x;
        let chip_y = self.y + (row_h - 28.0) * 0.5;
        let mut chips = Vec::with_capacity(bars.len());
        for ((id, label), cw) in bars.into_iter().zip(chip_widths) {
            let checked = !hidden.iter().any(|h| h == id);
            let disabled = checked && on_count <= 1;
            let crect = DipRect::new(cx, chip_y, cw, 28.0);
            let action = Action::ToggleBar {
                provider: wp,
                bar_id: id.to_string(),
            };
            chips.push(BarChip {
                rect: crect,
                label,
                checked,
                disabled,
                action: action.clone(),
            });
            self.add_hit(crect, action, !disabled);
            cx += cw + 6.0;
        }
        self.items.push(ContentItem::BarChipRow { chips });
        self.y += row_h + 4.0;

        if wp == WidgetProvider::Claude {
            self.add_toggle_row(
                "Fable color on bars",
                None,
                settings.fable_shade,
                Action::ToggleFableShade,
            );
        }
    }
}

const ROW_H: f32 = 68.0;
const SUBTITLE_SIZE: f32 = 12.0;
const SUBTITLE_LINE_H: f32 = 16.0;
/// Average character width of Segoe UI, in ems, rounded up.
const AVG_CHAR_EM: f32 = 0.47;

fn estimate_text_width(text: &str, size: f32) -> f32 {
    text.chars().count() as f32 * size * AVG_CHAR_EM
}

/// Lines `text` needs at this width when it wraps between words.
fn text_lines(text: &str, size: f32, width: f32) -> usize {
    let max = ((width / (size * AVG_CHAR_EM)) as usize).max(1);
    let mut lines = 1;
    let mut used = 0;
    for word in text.split_whitespace() {
        let len = word.chars().count();
        if used > 0 && used + 1 + len > max {
            lines += 1;
            used = len;
        } else {
            used += len + usize::from(used > 0);
        }
        while used > max {
            lines += 1;
            used -= max;
        }
    }
    lines
}

/// Height of a card row whose subtitle has `text_w` to wrap in.
fn row_height(subtitle: Option<(&str, bool)>, text_w: f32) -> f32 {
    let lines = subtitle.map_or(1, |(text, _)| text_lines(text, SUBTITLE_SIZE, text_w));
    ROW_H + (lines - 1) as f32 * SUBTITLE_LINE_H
}

fn estimate_btn_width(label: &str, style: ButtonStyle) -> f32 {
    match style {
        ButtonStyle::GhostIcon => 28.0,
        ButtonStyle::Pill => (label.chars().count() as f32 * 6.8 + 20.0).max(64.0),
        ButtonStyle::Primary | ButtonStyle::Secondary => {
            (label.chars().count() as f32 * 7.2 + 28.0).max(76.0)
        }
    }
}

// ---- Page 1: General ------------------------------------------------------------------------

fn build_general_page(b: &mut ContentBuilder, input: &LayoutInput<'_>) {
    b.add_page_header(None, "General", None, &[]);

    b.add_section_heading("UsageDeck", 0.0);

    // Row 1: Version + update status + Check for updates / Install button.
    let (btn_label, btn_style, btn_disabled) = if let Some(ver) = input.update_ready_version {
        let label = if ver.is_empty() {
            "Install update".to_string()
        } else {
            format!("Install v{ver}")
        };
        (label, ButtonStyle::Primary, false)
    } else if input.update_checking {
        ("Checking…".to_string(), ButtonStyle::Secondary, true)
    } else {
        (
            "Check for updates".to_string(),
            ButtonStyle::Secondary,
            false,
        )
    };
    let bw = estimate_btn_width(&btn_label, btn_style);
    let title_x = b.x + 48.0;
    let title_w = (b.x + b.w - 16.0 - bw - title_x - 16.0).max(100.0);
    let version_title = format!("Version {}", input.app_version);
    let status_text = update_status_line(input);
    let status = (!status_text.is_empty()
        && status_text != version_title
        && status_text != format!("UsageDeck v{}", input.app_version))
    .then_some((status_text.as_str(), false));
    let row_h = row_height(status, title_w);

    b.items.push(ContentItem::Card {
        rect: DipRect::new(b.x, b.y, b.w, row_h),
    });
    b.items.push(ContentItem::AppIcon {
        rect: DipRect::new(b.x + 16.0, b.y + (row_h - 20.0) * 0.5, 20.0, 20.0),
    });
    let brect = DipRect::new(b.x + b.w - 16.0 - bw, b.y + (row_h - 32.0) * 0.5, bw, 32.0);
    b.items.push(ContentItem::Button {
        rect: brect,
        label: btn_label,
        style: btn_style,
        disabled: btn_disabled,
        action: Action::CheckUpdates,
    });
    b.add_hit(brect, Action::CheckUpdates, !btn_disabled);
    b.add_row_text(title_x, title_w, &version_title, status, false);
    b.y += row_h + 4.0;

    let hold_text = input.update_hold.map(|hold| match &hold.went_back_from {
        Some(version) => format!("Paused because you went back from version {version}"),
        None => "Off. You can still check for updates yourself".to_string(),
    });
    b.add_toggle_row(
        "Update automatically",
        hold_text.as_deref(),
        input.update_hold.is_none(),
        Action::ToggleAutomaticUpdates,
    );

    b.add_button_row(
        "Support",
        None,
        &[
            ("Account folder", true, Action::OpenAccountFolder),
            ("Log folder", true, Action::OpenLogFolder),
            ("Copy diagnostics", true, Action::CopyDiagnostics),
        ],
    );
    b.y += 22.0;

    // Behavior rows
    b.add_toggle_row(
        "Start with Windows",
        None,
        input.settings.start_at_login,
        Action::ToggleStartAtLogin,
    );
    b.add_toggle_row(
        "Hide during full-screen",
        None,
        input.settings.hide_in_fullscreen,
        Action::ToggleHideInFullscreen,
    );
    b.add_toggle_row(
        "Auto-hide full cards until reset",
        Some("Temporarily hide exhausted accounts from the taskbar until usage comes back"),
        input.settings.auto_hide_exhausted,
        Action::ToggleAutoHideExhausted,
    );

    build_backups_section(b, input);

    // Theme section
    b.add_section_heading("Theme", 26.0);
    b.add_segmented_row(
        "App skin",
        &[
            (
                "Default",
                input.settings.app_skin == AppSkin::Default,
                Action::SetAppSkin(AppSkin::Default),
            ),
            (
                "Gemini Gem",
                input.settings.app_skin == AppSkin::GeminiGem,
                Action::SetAppSkin(AppSkin::GeminiGem),
            ),
        ],
    );
    b.add_segmented_row(
        "Settings theme",
        &[
            (
                "Light",
                input.settings.panel_theme == PanelTheme::Light,
                Action::SetPanelTheme(PanelTheme::Light),
            ),
            (
                "Dark",
                input.settings.panel_theme == PanelTheme::Dark,
                Action::SetPanelTheme(PanelTheme::Dark),
            ),
            (
                "System",
                input.settings.panel_theme == PanelTheme::System,
                Action::SetPanelTheme(PanelTheme::System),
            ),
        ],
    );
    b.add_segmented_row(
        "Widget theme",
        &[
            (
                "Auto",
                input.settings.theme_mode == ThemeMode::Auto,
                Action::SetWidgetTheme(ThemeMode::Auto),
            ),
            (
                "Light",
                input.settings.theme_mode == ThemeMode::Light,
                Action::SetWidgetTheme(ThemeMode::Light),
            ),
            (
                "Dark",
                input.settings.theme_mode == ThemeMode::Dark,
                Action::SetWidgetTheme(ThemeMode::Dark),
            ),
        ],
    );

    // App control row (replaces taskbar right-click Quit).
    b.y += 18.0;
    let quit_label = "Quit UsageDeck";
    let quit_bw = estimate_btn_width(quit_label, ButtonStyle::Secondary);
    let quit_text = "Exit UsageDeck and close the taskbar widget";
    let quit_text_w = (b.w - 16.0 - quit_bw - 28.0).max(80.0);
    let quit_lines = text_lines(quit_text, 13.5, quit_text_w);
    let quit_text_h = 2.0 + quit_lines as f32 * 18.0;
    let quit_h = 34.0 + quit_text_h;
    let quit_card = DipRect::new(b.x, b.y, b.w, quit_h);
    b.items.push(ContentItem::Card { rect: quit_card });
    let quit_rect = DipRect::new(
        b.x + b.w - 16.0 - quit_bw,
        b.y + (quit_h - 32.0) * 0.5,
        quit_bw,
        32.0,
    );
    b.items.push(ContentItem::Button {
        rect: quit_rect,
        label: quit_label.to_string(),
        style: ButtonStyle::Secondary,
        disabled: false,
        action: Action::QuitApp,
    });
    b.add_hit(quit_rect, Action::QuitApp, true);
    b.items.push(ContentItem::Text {
        rect: DipRect::new(
            b.x + 16.0,
            b.y + (quit_h - quit_text_h) * 0.5,
            quit_text_w,
            quit_text_h,
        ),
        text: quit_text.to_string(),
        size: 13.5,
        semi_bold: false,
        muted: true,
        warn: false,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: quit_lines > 1,
    });
    b.y += quit_h;
}

/// The updater's status under the version. The updater words "ready" for an app that installs on
/// its own once Settings closes, which is not what happens while updates are held.
fn update_status_line(input: &LayoutInput<'_>) -> String {
    match input.update_ready_version {
        Some(ver) if input.update_hold.is_some() && input.update_status_text != INSTALLING_TEXT => {
            if ver.is_empty() {
                "An update is ready to install".to_string()
            } else {
                format!("Version {ver} is ready to install")
            }
        }
        _ => input.update_status_text.to_string(),
    }
}

fn build_backups_section(b: &mut ContentBuilder, input: &LayoutInput<'_>) {
    b.add_section_heading("Backups", 26.0);
    let running = *input.backup_run == BackupRun::Running;
    let title = match input.last_backup {
        Some(last) => format!("Last backup: {}", backup_time(last.created)),
        None => "No backup yet".to_string(),
    };
    let (subtitle, warn) = backup_status(input);
    b.add_button_row(
        &title,
        Some((&subtitle, warn)),
        &[
            (
                if running {
                    "Backing up…"
                } else {
                    "Back up now"
                },
                !running,
                Action::BackUpNow,
            ),
            // Not while a backup is being written: restoring quits the app.
            (
                "Restore…",
                !running && input.last_backup.is_some(),
                Action::RestoreBackup,
            ),
            ("Open folder", true, Action::OpenBackupFolder),
        ],
    );
}

/// Subtitle of the Backups card, and whether it is a warning.
fn backup_status(input: &LayoutInput<'_>) -> (String, bool) {
    if let BackupRun::Failed(reason) = input.backup_run {
        return (format!("Backup failed: {reason}"), true);
    }
    let just_done = matches!(input.backup_run, BackupRun::Done { at_ms }
        if input.now_ms.saturating_sub(*at_ms) < BACKUP_DONE_SHOWN_MS);
    match input.last_backup.map_or(0, |last| last.keys_unreadable) {
        0 if just_done => ("Backed up just now".to_string(), false),
        0 => (
            "Settings, accounts, history and keys, on this PC".to_string(),
            false,
        ),
        n => (missing_keys_text(n), true),
    }
}

pub fn missing_keys_text(n: usize) -> String {
    if n == 1 {
        "1 saved key could not be read and is not in it".to_string()
    } else {
        format!("{n} saved keys could not be read and are not in it")
    }
}

/// Backups the Restore menu always lists.
const RESTORE_MENU_RECENT: usize = 12;

/// "30 Dec 2026, 14:05"
pub fn backup_time(at: DateTime<Local>) -> String {
    at.format("%-d %b %Y, %H:%M").to_string()
}

/// What the Restore menu lists, newest first: the newest [`RESTORE_MENU_RECENT`] backups, plus the
/// newest older one of each major version, so the way back from a big release stays in reach
/// however many backups came after it.
pub fn restore_choices(newest_first: &[Backup]) -> Vec<Backup> {
    let mut majors = HashSet::new();
    newest_first
        .iter()
        .enumerate()
        .filter(|(i, b)| {
            let version = b.data_version.as_deref().and_then(parse_current_version);
            let newest_of_major =
                b.trigger != Trigger::BeforeRestore && majors.insert(version.map(|v| v.major));
            *i < RESTORE_MENU_RECENT || newest_of_major
        })
        .map(|(_, b)| b.clone())
        .collect()
}

/// One line of the Restore menu: when the backup was made and what for.
pub fn backup_menu_line(backup: &Backup) -> String {
    let why = match backup.trigger {
        Trigger::Manual => "made by you".to_string(),
        Trigger::BeforeRestore => "before a restore".to_string(),
        Trigger::VersionChange | Trigger::BeforeUpdate => {
            let version = |v: &Option<String>| v.as_deref()?.parse::<Version>().ok();
            // Going back makes a backup too. "Before" the older version would say nothing about
            // whose data is in it.
            let went_back = matches!(
                (version(&backup.data_version), version(&backup.to_version)),
                (Some(from), Some(to)) if to < from
            );
            match (&backup.to_version, &backup.data_version) {
                (Some(to), _) if !went_back => format!("before {to}"),
                (_, Some(from)) => format!("version {from}"),
                (_, None) => format!("before {}", backup.app_version),
            }
        }
    };
    format!("{} · {why}", backup_time(backup.created))
}

// ---- Page 2b: Style -------------------------------------------------------------------------

fn build_style_page(b: &mut ContentBuilder, input: &LayoutInput<'_>) {
    b.add_page_header(
        None,
        "Style",
        Some(
            "Choose your app skin and how rolling (R), weekly (W), and monthly (M) meters look on your taskbar."
                .to_string(),
        ),
        &[],
    );
    b.add_section_heading("Skin", 0.0);
    b.add_segmented_row(
        "App skin",
        &[
            (
                "Default",
                input.settings.app_skin == AppSkin::Default,
                Action::SetAppSkin(AppSkin::Default),
            ),
            (
                "Gemini Gem",
                input.settings.app_skin == AppSkin::GeminiGem,
                Action::SetAppSkin(AppSkin::GeminiGem),
            ),
        ],
    );
    b.add_section_heading("Taskbar meter design", 26.0);

    let styles: [(TaskbarMeterStyle, &'static str, &'static str); 4] = [
        (
            TaskbarMeterStyle::ClockBelow,
            "Classic (Option 1)",
            "R / W / M + % on top, crisp 4px bar in the middle, 4h 33m · 5d countdown underneath.",
        ),
        (
            TaskbarMeterStyle::BoldMeter,
            "Bold meter",
            "Option 1 with a thicker, higher-contrast bar and brighter countdown for instant scanning.",
        ),
        (
            TaskbarMeterStyle::SegmentedBar,
            "Segmented blocks",
            "Option 1 with 5 crisp 20% bar segments so fill level reads immediately without numbers.",
        ),
        (
            TaskbarMeterStyle::TintedTag,
            "Tinted tag",
            "Option 1 with a subtle [R] / [W] micro-badge on top and ↺ reset countdown underneath.",
        ),
    ];

    let card_h = 84.0;
    for (style, title, subtitle) in styles {
        let rect = DipRect::new(b.x, b.y, b.w, card_h);
        let action = Action::SetMeterStyle(style);
        let selected = input.settings.taskbar_meter_style == style;
        b.items.push(ContentItem::MeterStyleCard {
            rect,
            style,
            title,
            subtitle,
            selected,
            action: action.clone(),
        });
        b.add_hit(rect, action, true);
        b.y += card_h + 10.0;
    }

    b.add_section_heading("Out of usage design", 18.0);

    let exhausted_styles: [(TaskbarExhaustedStyle, &'static str, &'static str); 4] = [
        (
            TaskbarExhaustedStyle::SoftRedWash,
            "Soft red glass",
            "Translucent crimson plate and thin soft-red border framing the maxed-out card.",
        ),
        (
            TaskbarExhaustedStyle::ResetCountdown,
            "Reset countdown",
            "Replaces maxed-out bars with a calm centered \"Limit full · ↺ 2h 14m\" countdown.",
        ),
        (
            TaskbarExhaustedStyle::MutedDim,
            "Dimmed & calm",
            "Softly fades out-of-usage cards so active providers with remaining quota stand out.",
        ),
        (
            TaskbarExhaustedStyle::FullBadge,
            "Compact FULL badge",
            "Keeps both meters visible and swaps 100% for a crisp mini red FULL pill badge.",
        ),
    ];

    for (style, title, subtitle) in exhausted_styles {
        let rect = DipRect::new(b.x, b.y, b.w, card_h);
        let action = Action::SetExhaustedStyle(style);
        let selected = input.settings.taskbar_exhausted_style == style;
        b.items.push(ContentItem::ExhaustedStyleCard {
            rect,
            style,
            title,
            subtitle,
            selected,
            action: action.clone(),
        });
        b.add_hit(rect, action, true);
        b.y += card_h + 10.0;
    }
}

// ---- Page 2: Widget -------------------------------------------------------------------------

fn build_widget_page(b: &mut ContentBuilder, input: &LayoutInput<'_>) {
    b.add_page_header(
        None,
        "Widget",
        Some(
            "Tip: You can also drag provider cards directly on the taskbar to reorder them."
                .to_string(),
        ),
        &[],
    );
    b.add_section_heading("Providers", 0.0);

    let hidden_entries = hidden_widget_entries(input.settings, input.now_ms);
    let order = &input.settings.provider_order;

    for (idx, &wp) in order.iter().enumerate() {
        let kind = ProviderKind::from_widget_provider(wp);
        let prov_hidden: Vec<&HiddenWidgetEntry> =
            hidden_entries.iter().filter(|e| e.provider == wp).collect();
        let expanded = input.expanded_snoozed == Some(wp) && !prov_hidden.is_empty();

        let base_h = 54.0;
        let sub_h = if expanded {
            10.0 + prov_hidden.len() as f32 * 36.0 + 4.0
        } else {
            0.0
        };
        let card_h = base_h + sub_h;
        let card = DipRect::new(b.x, b.y, b.w, card_h);
        b.items.push(ContentItem::Card { rect: card });

        // Compact Up / Down reorder buttons on left.
        let up_rect = DipRect::new(b.x + 12.0, b.y + (base_h - 24.0) * 0.5, 24.0, 24.0);
        let up_disabled = idx == 0;
        b.items.push(ContentItem::Button {
            rect: up_rect,
            label: "↑".to_string(),
            style: ButtonStyle::GhostIcon,
            disabled: up_disabled,
            action: Action::MoveProviderUp(wp),
        });
        b.add_hit(up_rect, Action::MoveProviderUp(wp), !up_disabled);

        let dn_rect = DipRect::new(b.x + 38.0, b.y + (base_h - 24.0) * 0.5, 24.0, 24.0);
        let dn_disabled = idx + 1 == order.len();
        b.items.push(ContentItem::Button {
            rect: dn_rect,
            label: "↓".to_string(),
            style: ButtonStyle::GhostIcon,
            disabled: dn_disabled,
            action: Action::MoveProviderDown(wp),
        });
        b.add_hit(dn_rect, Action::MoveProviderDown(wp), !dn_disabled);

        // 20x20 provider icon + name.
        b.items.push(ContentItem::ProviderIcon {
            rect: DipRect::new(b.x + 72.0, b.y + (base_h - 20.0) * 0.5, 20.0, 20.0),
            kind,
        });

        // Right-side toggle.
        let toggle = DipRect::new(
            b.x + b.w - 16.0 - 40.0,
            b.y + (base_h - 20.0) * 0.5,
            40.0,
            20.0,
        );
        b.items.push(ContentItem::Toggle {
            rect: toggle,
            checked: provider_enabled(input.settings, wp),
            action: Action::ToggleProviderEnabled(wp),
        });
        b.add_hit(
            DipRect::new(
                toggle.x - 4.0,
                toggle.y - 6.0,
                toggle.w + 8.0,
                toggle.h + 12.0,
            ),
            Action::ToggleProviderEnabled(wp),
            true,
        );

        let mut right_edge = toggle.x - 12.0;

        // Optional "{N} hidden" pill button (covers both snoozed and manually hidden accounts).
        if !prov_hidden.is_empty() {
            let pill_label = format!("{} hidden", prov_hidden.len());
            let pw = estimate_btn_width(&pill_label, ButtonStyle::Pill);
            let prect = DipRect::new(right_edge - pw, b.y + (base_h - 24.0) * 0.5, pw, 24.0);
            b.items.push(ContentItem::Button {
                rect: prect,
                label: pill_label,
                style: ButtonStyle::Pill,
                disabled: false,
                action: Action::ToggleSnoozedExpand(wp),
            });
            b.add_hit(prect, Action::ToggleSnoozedExpand(wp), true);
            right_edge = prect.x - 10.0;
        }

        b.items.push(ContentItem::Text {
            rect: DipRect::new(
                b.x + 104.0,
                b.y + (base_h - 20.0) * 0.5,
                (right_edge - (b.x + 104.0)).max(60.0),
                20.0,
            ),
            text: kind.display_name().to_string(),
            size: 14.0,
            semi_bold: false,
            muted: false,
            warn: false,
            align_right: false,
            align_center: false,
            mono: false,
            wrap: false,
        });

        // Inline expanded hidden-account rows.
        if expanded {
            b.items.push(ContentItem::Divider {
                rect: DipRect::new(b.x + 12.0, b.y + base_h, b.w - 24.0, 1.0),
            });
            let mut sy = b.y + base_h + 8.0;
            for entry in prov_hidden {
                let unhide_w = estimate_btn_width("Show", ButtonStyle::Primary);
                let unhide_rect =
                    DipRect::new(b.x + b.w - 16.0 - unhide_w, sy + 2.0, unhide_w, 28.0);
                let act = Action::ShowAccountOnWidget {
                    provider: kind,
                    account_id: entry.account_id.clone(),
                };
                b.items.push(ContentItem::Button {
                    rect: unhide_rect,
                    label: "Show".to_string(),
                    style: ButtonStyle::Primary,
                    disabled: false,
                    action: act.clone(),
                });
                b.add_hit(unhide_rect, act, true);

                let rem_x = unhide_rect.x - 150.0;
                b.items.push(ContentItem::Text {
                    rect: DipRect::new(
                        b.x + 72.0,
                        sy + 6.0,
                        (rem_x - (b.x + 80.0)).max(60.0),
                        20.0,
                    ),
                    text: entry.name.clone(),
                    size: 13.0,
                    semi_bold: false,
                    muted: false,
                    warn: false,
                    align_right: false,
                    align_center: false,
                    mono: false,
                    wrap: false,
                });
                b.items.push(ContentItem::Text {
                    rect: DipRect::new(rem_x, sy + 6.0, 140.0, 20.0),
                    text: entry.detail.clone(),
                    size: 12.0,
                    semi_bold: false,
                    muted: true,
                    warn: false,
                    align_right: true,
                    align_center: false,
                    mono: false,
                    wrap: false,
                });
                sy += 36.0;
            }
        }

        b.y += card_h + 4.0;
    }

    b.add_section_heading("Cards", 26.0);
    b.add_toggle_row(
        "Show provider names",
        None,
        input.settings.show_provider_names,
        Action::ToggleShowProviderNames,
    );

    b.add_section_heading("System", 26.0);
    b.add_toggle_row(
        "CPU & Memory monitor",
        Some("Show live CPU and memory usage on the taskbar with parent-app breakdown on hover"),
        input.settings.system_monitor_enabled,
        Action::ToggleSystemMonitor,
    );
}

// ---- Pages 3-6: Tracked Providers (Claude, Codex, Cursor, Grok Bot) -------------------------

fn rows_for_provider(snapshot: &SettingsSnapshot, kind: ProviderKind) -> &[SettingsAccountRow] {
    match kind {
        ProviderKind::Claude => &snapshot.claude,
        ProviderKind::Codex => &snapshot.codex,
        ProviderKind::Cursor => &snapshot.cursor,
        ProviderKind::Grok => &snapshot.grok,
        ProviderKind::OpenCode => &snapshot.opencode,
        ProviderKind::Antigravity => &snapshot.antigravity,
        ProviderKind::Copilot => &snapshot.copilot,
    }
}

fn build_provider_page(b: &mut ContentBuilder, kind: ProviderKind, input: &LayoutInput<'_>) {
    let rows = input.snapshot.map(|s| rows_for_provider(s, kind));
    let subtitle = match rows {
        Some(list) => Some(format!(
            "{} {}",
            list.len(),
            if list.len() == 1 {
                "account"
            } else {
                "accounts"
            }
        )),
        None => Some("Loading…".to_string()),
    };

    b.add_page_header(
        Some(kind),
        kind.display_name(),
        subtitle,
        &[(
            if input.loading {
                "Refreshing…".to_string()
            } else {
                "Refresh".to_string()
            },
            ButtonStyle::Secondary,
            input.loading,
            Action::RefreshData,
        )],
    );

    match rows {
        None => build_loading_card(b),
        Some([]) => {
            if kind == ProviderKind::Antigravity {
                build_empty_state_card(
                    b,
                    "UsageDeck reads Antigravity limits via Google's official Antigravity CLI (agy) or desktop sign-in.",
                    Some((
                        "Install Antigravity CLI",
                        Action::InstallAntigravityCli,
                    )),
                );
            } else if kind == ProviderKind::Copilot && !input.settings.copilot_enabled {
                build_empty_state_card(
                    b,
                    "Copilot is off. When on, UsageDeck reads your Copilot CLI or GitHub CLI sign-in and sends it only to GitHub to check usage.",
                    Some((
                        "Turn on Copilot",
                        Action::ToggleProviderEnabled(WidgetProvider::Copilot),
                    )),
                );
            } else if kind == ProviderKind::Copilot {
                build_empty_state_card(
                    b,
                    if input.loading {
                        "Looking for your Copilot CLI or GitHub CLI sign-in…"
                    } else {
                        "Sign in with the Copilot CLI (type /login in it) or the GitHub CLI (gh auth login), then click Refresh."
                    },
                    None,
                );
            } else {
                build_empty_state_card(
                    b,
                    &format!(
                        "UsageDeck reads {}'s own sign-in. Sign in with {} and the account shows up here.",
                        kind.display_name(),
                        kind.display_name()
                    ),
                    None,
                );
            }
        }
        Some(list) => build_account_table(b, kind, list, input.settings, input.now_ms),
    }

    if kind == ProviderKind::Antigravity {
        if let Some(issue) = input.snapshot.and_then(|s| s.antigravity_setup_issue) {
            build_antigravity_setup_card(b, issue, input);
        }
    }

    let scoped_label = if kind == ProviderKind::Claude {
        rows.and_then(|list| {
            list.iter()
                .flat_map(|r| r.bars.iter())
                .find(|bar| bar.key == "scoped")
                .map(|bar| bar.label.as_str())
        })
    } else {
        None
    };

    b.add_bars_section(kind.to_widget_provider(), input.settings, scoped_label);

    if kind == ProviderKind::Cursor {
        build_cursor_diagnostics(b, input);
    }

    if kind == ProviderKind::Claude {
        build_claude_pace_section(b, input);
    }
}

fn build_antigravity_setup_card(
    b: &mut ContentBuilder,
    issue: usagedeck_core::providers::antigravity::AntigravitySetupIssue,
    input: &LayoutInput<'_>,
) {
    use usagedeck_core::providers::antigravity::AntigravitySetupIssue;

    let (title, body, primary_label, primary_action) = match issue {
        AntigravitySetupIssue::NeedsAgyCli => (
            "Finish Antigravity setup",
            "Antigravity Desktop 2.34+ blocks direct local quota reads and expires cached desktop tokens after an hour. Install Google's official Antigravity CLI (agy) once so UsageDeck can read your 5-hour and weekly limits automatically.",
            "Install Antigravity CLI",
            Action::InstallAntigravityCli,
        ),
        AntigravitySetupIssue::NeedsAgySignIn => (
            "Sign in to Antigravity CLI",
            "Google's Antigravity CLI (agy) is installed, but needs a one-time Google sign-in before UsageDeck can read your limits.",
            "Sign in with agy",
            Action::SignInAntigravityCli,
        ),
    };

    b.y += 12.0;
    let card_h = 128.0;
    let card = DipRect::new(b.x, b.y, b.w, card_h);
    b.items.push(ContentItem::Card { rect: card });

    b.items.push(ContentItem::Text {
        rect: DipRect::new(b.x + 16.0, b.y + 14.0, b.w - 32.0, 20.0),
        text: title.to_string(),
        size: 13.5,
        semi_bold: true,
        muted: false,
        warn: true,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: false,
    });
    b.items.push(ContentItem::Text {
        rect: DipRect::new(b.x + 16.0, b.y + 38.0, b.w - 32.0, 42.0),
        text: body.to_string(),
        size: 12.0,
        semi_bold: false,
        muted: true,
        warn: false,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: true,
    });

    let btn_y = b.y + card_h - 44.0;
    let primary_w = estimate_btn_width(primary_label, ButtonStyle::Primary);
    let primary_rect = DipRect::new(b.x + 16.0, btn_y, primary_w, 30.0);
    b.items.push(ContentItem::Button {
        rect: primary_rect,
        label: primary_label.to_string(),
        style: ButtonStyle::Primary,
        disabled: false,
        action: primary_action.clone(),
    });
    b.add_hit(primary_rect, primary_action, true);

    let ref_label = if input.loading {
        "Refreshing…"
    } else {
        "Check again"
    };
    let ref_w = estimate_btn_width(ref_label, ButtonStyle::Secondary);
    let ref_rect = DipRect::new(primary_rect.x + primary_rect.w + 8.0, btn_y, ref_w, 30.0);
    b.items.push(ContentItem::Button {
        rect: ref_rect,
        label: ref_label.to_string(),
        style: ButtonStyle::Secondary,
        disabled: input.loading,
        action: Action::RefreshData,
    });
    b.add_hit(ref_rect, Action::RefreshData, !input.loading);

    b.y += card_h + 4.0;
}

// ---- Page 7: OpenCode -----------------------------------------------------------------------

fn build_opencode_page(b: &mut ContentBuilder, input: &LayoutInput<'_>) {
    let rows = input.snapshot.map(|s| s.opencode.as_slice());
    let subtitle = match rows {
        Some(list) => Some(format!(
            "{} {}",
            list.len(),
            if list.len() == 1 {
                "account"
            } else {
                "accounts"
            }
        )),
        None => Some("Loading…".to_string()),
    };

    let header_btns = vec![
        (
            if input.loading {
                "Refreshing…".to_string()
            } else {
                "Refresh".to_string()
            },
            ButtonStyle::Secondary,
            input.loading,
            Action::RefreshData,
        ),
        (
            "Add account".to_string(),
            ButtonStyle::Primary,
            false,
            Action::AddOpenCodeAccount,
        ),
    ];

    b.add_page_header(
        Some(ProviderKind::OpenCode),
        "OpenCode",
        subtitle,
        &header_btns,
    );

    match rows {
        None => build_loading_card(b),
        Some([]) => build_empty_state_card(
            b,
            "Add an OpenCode Go API key to track its usage.",
            Some(("Add account", Action::AddOpenCodeAccount)),
        ),
        Some(list) => build_account_table(
            b,
            ProviderKind::OpenCode,
            list,
            input.settings,
            input.now_ms,
        ),
    }

    b.add_bars_section(WidgetProvider::Opencode, input.settings, None);

    b.y += 22.0;
    b.add_toggle_row(
        "DeepSeek peak-hour warning",
        None,
        input.settings.deepseek_peak_hour_warning,
        Action::ToggleDeepSeekPeakWarning,
    );
}

// ---- Shared Table, Empty State, Diagnostics, Spend & Pace -----------------------------------

fn build_loading_card(b: &mut ContentBuilder) {
    let h = 64.0;
    let card = DipRect::new(b.x, b.y, b.w, h);
    b.items.push(ContentItem::Card { rect: card });
    b.items.push(ContentItem::Text {
        rect: DipRect::new(b.x + 16.0, b.y + 22.0, b.w - 32.0, 20.0),
        text: "Loading…".to_string(),
        size: 13.5,
        semi_bold: false,
        muted: true,
        warn: false,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: false,
    });
    b.y += h + 4.0;
}

fn build_empty_state_card(b: &mut ContentBuilder, message: &str, cta: Option<(&str, Action)>) {
    let h = if cta.is_some() { 140.0 } else { 98.0 };
    let card = DipRect::new(b.x, b.y, b.w, h);
    b.items.push(ContentItem::Card { rect: card });
    b.items.push(ContentItem::Text {
        rect: DipRect::new(b.x + 24.0, b.y + 22.0, b.w - 48.0, 22.0),
        text: "No accounts yet".to_string(),
        size: 14.5,
        semi_bold: true,
        muted: false,
        warn: false,
        align_right: false,
        align_center: true,
        mono: false,
        wrap: false,
    });
    b.items.push(ContentItem::Text {
        rect: DipRect::new(b.x + 32.0, b.y + 48.0, b.w - 64.0, 34.0),
        text: message.to_string(),
        size: 12.5,
        semi_bold: false,
        muted: true,
        warn: false,
        align_right: false,
        align_center: true,
        mono: false,
        wrap: true,
    });
    if let Some((lbl, action)) = cta {
        let bw = estimate_btn_width(lbl, ButtonStyle::Primary);
        let brect = DipRect::new(b.x + (b.w - bw) * 0.5, b.y + 92.0, bw, 32.0);
        b.items.push(ContentItem::Button {
            rect: brect,
            label: lbl.to_string(),
            style: ButtonStyle::Primary,
            disabled: false,
            action: action.clone(),
        });
        b.add_hit(brect, action, true);
    }
    b.y += h + 4.0;
}

fn table_bar_columns(
    kind: ProviderKind,
    rows: &[SettingsAccountRow],
    settings: &Settings,
) -> Vec<(String, String)> {
    let wp = kind.to_widget_provider();
    let hidden = settings
        .hidden_bars
        .get(&wp)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let available: Vec<(String, String)> = match kind {
        ProviderKind::OpenCode => vec![
            ("rolling".into(), "Rolling".into()),
            ("weekly".into(), "Weekly".into()),
            ("monthly".into(), "Monthly".into()),
        ],
        ProviderKind::Cursor => vec![
            ("firstParty".into(), "First Party".into()),
            ("api".into(), "API".into()),
        ],
        ProviderKind::Grok => vec![("weekly".into(), "Weekly".into())],
        ProviderKind::Antigravity => vec![
            ("fiveHour".into(), "5-hour".into()),
            ("weekly".into(), "Weekly".into()),
        ],
        // Free plans have a chat allowance, paid plans a premium one: list what the accounts have.
        ProviderKind::Copilot => {
            let has_chat = rows
                .iter()
                .any(|r| r.bars.iter().any(|bar| bar.key == "chat"));
            let has_monthly = rows
                .iter()
                .any(|r| r.bars.iter().any(|bar| bar.key == "monthly"));
            let mut cols = Vec::new();
            if has_monthly || !has_chat {
                cols.push(("monthly".into(), "Monthly".into()));
            }
            if has_chat {
                cols.push(("chat".into(), "Monthly chat".into()));
            }
            cols
        }
        ProviderKind::Codex => {
            let has_weekly = rows
                .iter()
                .any(|r| r.bars.iter().any(|bar| bar.key == "weekly"));
            if has_weekly {
                vec![
                    ("fiveHour".into(), "5-hour".into()),
                    ("weekly".into(), "Weekly".into()),
                ]
            } else {
                vec![("fiveHour".into(), "5-hour".into())]
            }
        }
        ProviderKind::Claude => {
            let scoped = rows
                .iter()
                .flat_map(|r| r.bars.iter())
                .find(|bar| bar.key == "scoped")
                .map(|bar| format!("{} weekly", bar.label));
            let mut cols = vec![
                ("fiveHour".into(), "5-hour".into()),
                ("weekly".into(), "Weekly".into()),
            ];
            if let Some(lbl) = scoped {
                cols.push(("scoped".into(), lbl));
            }
            cols
        }
    };

    let shown: Vec<(String, String)> = available
        .iter()
        .filter(|(id, _)| !hidden.iter().any(|h| h == id))
        .cloned()
        .collect();
    if shown.is_empty() {
        available
    } else {
        shown
    }
}

fn extra_column_header(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::Claude | ProviderKind::Codex => Some("Resets"),
        ProviderKind::Cursor => Some("API spend"),
        ProviderKind::Grok
        | ProviderKind::OpenCode
        | ProviderKind::Antigravity
        | ProviderKind::Copilot => None,
    }
}

fn build_account_table(
    b: &mut ContentBuilder,
    kind: ProviderKind,
    rows: &[SettingsAccountRow],
    settings: &Settings,
    now_ms: u64,
) {
    let col_defs = table_bar_columns(kind, rows, settings);
    let extra_hdr = extra_column_header(kind);

    let header_h = 34.0;
    let row_h = 52.0;
    let total_h = header_h + rows.len() as f32 * row_h;
    let card_rect = DipRect::new(b.x, b.y, b.w, total_h);
    let header_rect = DipRect::new(b.x, b.y, b.w, header_h);

    // Reserve inline "Show" button space when any row is hidden or snoozed so unhiding is 1-click.
    let row_snoozes: Vec<Option<u64>> = rows
        .iter()
        .map(|row| active_snooze_until_for(settings, kind, &row.id, now_ms))
        .collect();
    let any_hidden = rows
        .iter()
        .zip(row_snoozes.iter())
        .any(|(row, snooze)| row.hidden || snooze.is_some());

    // Proportional column widths matching `minmax(0,1.6fr) repeat(N, minmax(0,1fr)) [minmax(0,1.4fr)] [Show] 28px`.
    let pad_l = 16.0;
    let pad_r = 12.0;
    let gap = 14.0;
    let menu_w = 28.0;
    let show_btn_w = if any_hidden { 56.0 } else { 0.0 };
    let show_btn_gap = if any_hidden { 8.0 } else { 0.0 };
    let right_controls_w = menu_w + show_btn_w + show_btn_gap;
    let num_cols = col_defs.len();
    let has_extra = extra_hdr.is_some();
    let total_gaps = gap * (num_cols + usize::from(has_extra) + 1) as f32;
    let flex_w = (b.w - pad_l - pad_r - right_controls_w - total_gaps).max(160.0);
    let total_units = 1.6 + num_cols as f32 + if has_extra { 1.35 } else { 0.0 };

    let account_col_x = b.x + pad_l;
    let account_col_w = flex_w * (1.6 / total_units);
    let bar_col_w = flex_w * (1.0 / total_units);
    let extra_col_w = if has_extra {
        flex_w * (1.35 / total_units)
    } else {
        0.0
    };

    let mut cx = account_col_x + account_col_w + gap;
    let bars_start_x = cx;
    let mut cols = Vec::with_capacity(num_cols);
    for (id, header) in &col_defs {
        cols.push(TableColSpec {
            id: id.clone(),
            header: header.clone(),
            x: cx,
            w: bar_col_w,
        });
        cx += bar_col_w + gap;
    }
    let bars_span_w = (cx - gap - bars_start_x).max(60.0);

    let extra_header = extra_hdr.map(|h| {
        let ex = cx;
        cx += extra_col_w + gap;
        (ex, extra_col_w, h.to_string())
    });

    let menu_x = b.x + b.w - pad_r - menu_w;
    let show_x = menu_x - show_btn_gap - show_btn_w;
    let mut built_rows = Vec::with_capacity(rows.len());

    for (idx, (row, snooze_until)) in rows.iter().zip(row_snoozes.iter()).enumerate() {
        let ry = b.y + header_h + idx as f32 * row_h;
        let rrect = DipRect::new(b.x, ry, b.w, row_h);
        let shown_name = row
            .nickname
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&row.label)
            .to_string();

        let is_hidden_or_snoozed = row.hidden || snooze_until.is_some();
        let dimmed_row = is_hidden_or_snoozed || row.lapsed || row.stale || row.unsubscribed;
        let menu_action = Action::OpenAccountMenu {
            provider: kind,
            account_id: row.id.clone(),
            label: row.label.clone(),
            nickname: row.nickname.clone(),
            hidden: is_hidden_or_snoozed,
            unsubscribed: row.unsubscribed,
            subscription_ends_at: row.subscription_ends_at.clone(),
        };
        let show_btn = is_hidden_or_snoozed.then(|| {
            let srect = DipRect::new(show_x, ry + (row_h - 26.0) * 0.5, show_btn_w, 26.0);
            let sact = Action::ShowAccountOnWidget {
                provider: kind,
                account_id: row.id.clone(),
            };
            b.add_hit(srect, sact.clone(), true);
            (srect, sact)
        });
        let menu_btn = DipRect::new(menu_x, ry + (row_h - 28.0) * 0.5, menu_w, 28.0);
        b.add_hit(menu_btn, menu_action.clone(), true);
        b.row_context_hits.push(HitRegion {
            rect: rrect,
            action: menu_action.clone(),
            enabled: true,
        });

        let (cells, note) = if let Some(ref note_text) = row.note {
            (
                Vec::new(),
                Some((bars_start_x, bars_span_w, note_text.clone())),
            )
        } else {
            let cells = cols
                .iter()
                .map(|c| {
                    let bar: Option<&BarView> = row.bars.iter().find(|b| b.key == c.id);
                    match bar {
                        Some(bv) => {
                            let pct_text = match bv.percent {
                                Some(p) => format!("{}%", p.round().clamp(0.0, 100.0) as i32),
                                None => "--".to_string(),
                            };
                            TableCellRender {
                                x: c.x,
                                w: c.w,
                                percent_text: pct_text,
                                percent_val: bv.percent,
                                reset_text: bv.reset_short.clone(),
                                severity: bv.severity,
                                dimmed: dimmed_row || bv.percent.is_none(),
                            }
                        }
                        None => TableCellRender {
                            x: c.x,
                            w: c.w,
                            percent_text: "--".to_string(),
                            percent_val: None,
                            reset_text: None,
                            severity: BarSeverity::Muted,
                            dimmed: true,
                        },
                    }
                })
                .collect();
            (cells, None)
        };

        let extra = extra_header
            .as_ref()
            .map(|(ex, ew, _)| match &row.extra_text {
                Some(txt) if !txt.is_empty() => (*ex, *ew, txt.clone(), false),
                _ => {
                    let fallback = if matches!(kind, ProviderKind::Claude | ProviderKind::Codex) {
                        "No resets"
                    } else {
                        "—"
                    };
                    (*ex, *ew, fallback.to_string(), true)
                }
            });

        let plan = row
            .plan
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|p| (p.to_string(), plan_badge_tone(p)));
        let sub_label = row
            .subscription_ends_label
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(|txt| (txt.clone(), row.subscription_ends_soon))
            .or_else(|| {
                if !row.hidden {
                    snooze_until.map(|until| {
                        (
                            format!(
                                "Hidden until reset ({})",
                                format_snooze_duration(until.saturating_sub(now_ms))
                            ),
                            false,
                        )
                    })
                } else {
                    None
                }
            });

        built_rows.push(AccountRowRender {
            rect: rrect,
            active: row.active,
            hidden: is_hidden_or_snoozed,
            unsubscribed: row.unsubscribed,
            name: shown_name,
            sub_label,
            warning: row.warning.clone(),
            plan,
            cells,
            note,
            extra,
            show_btn,
            menu_btn,
            menu_action,
        });
    }

    b.items.push(ContentItem::AccountTable {
        card_rect,
        header_rect,
        account_col_x,
        account_col_w,
        cols,
        extra_header,
        rows: built_rows,
    });
    b.y += total_h + 4.0;
}

fn build_cursor_diagnostics(b: &mut ContentBuilder, input: &LayoutInput<'_>) {
    b.add_section_heading("Diagnostics", 26.0);

    let diag_rows: &[(String, String, bool)] = input
        .snapshot
        .map(|s| s.cursor_diag_rows.as_slice())
        .unwrap_or(&[]);

    let row_h = 22.0;
    let body_h = if diag_rows.is_empty() {
        26.0
    } else {
        diag_rows.len() as f32 * row_h + 4.0
    };
    let card_h = 16.0 + 36.0 + 12.0 + body_h + 12.0 + 18.0 + 16.0;
    let card = DipRect::new(b.x, b.y, b.w, card_h);
    b.items.push(ContentItem::Card { rect: card });

    let copy_w = estimate_btn_width("Copy diagnostics", ButtonStyle::Secondary);
    let ref_w = estimate_btn_width("Refresh", ButtonStyle::Secondary);
    let copy_rect = DipRect::new(b.x + b.w - 16.0 - copy_w, b.y + 16.0, copy_w, 30.0);
    let ref_rect = DipRect::new(copy_rect.x - 8.0 - ref_w, b.y + 16.0, ref_w, 30.0);

    b.items.push(ContentItem::Button {
        rect: ref_rect,
        label: "Refresh".to_string(),
        style: ButtonStyle::Secondary,
        disabled: input.loading,
        action: Action::RefreshData,
    });
    b.add_hit(ref_rect, Action::RefreshData, !input.loading);

    b.items.push(ContentItem::Button {
        rect: copy_rect,
        label: "Copy diagnostics".to_string(),
        style: ButtonStyle::Secondary,
        disabled: false,
        action: Action::CopyDiagnostics,
    });
    b.add_hit(copy_rect, Action::CopyDiagnostics, true);

    b.items.push(ContentItem::Text {
        rect: DipRect::new(
            b.x + 16.0,
            b.y + 14.0,
            (ref_rect.x - b.x - 28.0).max(100.0),
            36.0,
        ),
        text: "What UsageDeck did the last time it read Cursor's usage. Tokens are never shown: only the first characters of a hash.".to_string(),
        size: 12.0,
        semi_bold: false,
        muted: true,
        warn: false,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: true,
    });

    let mut dy = b.y + 62.0;
    if diag_rows.is_empty() {
        b.items.push(ContentItem::Text {
            rect: DipRect::new(b.x + 16.0, dy, b.w - 32.0, 22.0),
            text: "Nothing tried yet since UsageDeck started.".to_string(),
            size: 13.0,
            semi_bold: false,
            muted: true,
            warn: false,
            align_right: false,
            align_center: false,
            mono: false,
            wrap: false,
        });
        dy += 26.0;
    } else {
        let label_w = ((b.w - 48.0) * 0.38).clamp(120.0, 280.0);
        let val_x = b.x + 16.0 + label_w + 16.0;
        let val_w = (b.x + b.w - 16.0 - val_x).max(100.0);
        for (label, value, is_bad) in diag_rows {
            b.items.push(ContentItem::Text {
                rect: DipRect::new(b.x + 16.0, dy, label_w, row_h),
                text: label.clone(),
                size: 12.0,
                semi_bold: false,
                muted: true,
                warn: false,
                align_right: false,
                align_center: false,
                mono: false,
                wrap: false,
            });
            b.items.push(ContentItem::Text {
                rect: DipRect::new(val_x, dy, val_w, row_h),
                text: value.clone(),
                size: 12.0,
                semi_bold: *is_bad,
                muted: false,
                warn: *is_bad,
                align_right: false,
                align_center: false,
                mono: false,
                wrap: false,
            });
            dy += row_h;
        }
    }

    b.items.push(ContentItem::Text {
        rect: DipRect::new(b.x + 16.0, dy + 10.0, b.w - 32.0, 18.0),
        text: format!("UsageDeck {} · Windows", input.app_version),
        size: 11.5,
        semi_bold: false,
        muted: true,
        warn: false,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: false,
    });

    b.y += card_h + 4.0;
}

fn build_claude_pace_section(b: &mut ContentBuilder, input: &LayoutInput<'_>) {
    b.add_section_heading("Spend & pace", 28.0);

    // Row 1: Hourly spend target.
    let row_h = 68.0;
    let card = DipRect::new(b.x, b.y, b.w, row_h);
    b.items.push(ContentItem::Card { rect: card });

    let clear_w = estimate_btn_width("Clear", ButtonStyle::Secondary);
    let set_w = estimate_btn_width("Set target…", ButtonStyle::Secondary);
    let clear_disabled = input.settings.claude_hourly_target.is_none();
    let clear_rect = DipRect::new(
        b.x + b.w - 16.0 - clear_w,
        b.y + (row_h - 32.0) * 0.5,
        clear_w,
        32.0,
    );
    let set_rect = DipRect::new(
        clear_rect.x - 8.0 - set_w,
        b.y + (row_h - 32.0) * 0.5,
        set_w,
        32.0,
    );
    b.items.push(ContentItem::Button {
        rect: set_rect,
        label: "Set target…".to_string(),
        style: ButtonStyle::Secondary,
        disabled: false,
        action: Action::SetHourlyTarget,
    });
    b.add_hit(set_rect, Action::SetHourlyTarget, true);

    b.items.push(ContentItem::Button {
        rect: clear_rect,
        label: "Clear".to_string(),
        style: ButtonStyle::Secondary,
        disabled: clear_disabled,
        action: Action::ClearHourlyTarget,
    });
    b.add_hit(clear_rect, Action::ClearHourlyTarget, !clear_disabled);

    let target_text = match input.settings.claude_hourly_target {
        Some(v) => format!("${v}/h"),
        None => "Off".to_string(),
    };
    let val_rect = DipRect::new(set_rect.x - 92.0, b.y + (row_h - 20.0) * 0.5, 80.0, 20.0);
    b.items.push(ContentItem::Text {
        rect: val_rect,
        text: target_text,
        size: 14.0,
        semi_bold: input.settings.claude_hourly_target.is_some(),
        muted: input.settings.claude_hourly_target.is_none(),
        warn: false,
        align_right: true,
        align_center: false,
        mono: true,
        wrap: false,
    });

    b.items.push(ContentItem::Text {
        rect: DipRect::new(
            b.x + 16.0,
            b.y + (row_h - 20.0) * 0.5,
            (val_rect.x - b.x - 24.0).max(80.0),
            20.0,
        ),
        text: "Hourly spend target".to_string(),
        size: 14.0,
        semi_bold: false,
        muted: false,
        warn: false,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: false,
    });
    b.y += row_h + 4.0;

    let Some(snap) = input.snapshot else {
        build_loading_card(b);
        return;
    };
    let pace = &snap.pace;

    // 4-stat summary card.
    let stat_h = if pace.backfilling { 104.0 } else { 82.0 };
    let stat_card = DipRect::new(b.x, b.y, b.w, stat_h);
    b.items.push(ContentItem::Card { rect: stat_card });
    let fmt_stat = |v: f64| {
        if pace.backfilling {
            "$—".to_string()
        } else {
            format_usd(v)
        }
    };
    let stats = [
        ("Last hour", fmt_stat(pace.last_hour)),
        ("Last 5 h", fmt_stat(pace.last_5h)),
        ("Today", fmt_stat(pace.today)),
        ("Last 7 days", fmt_stat(pace.last_7d)),
    ];
    let cell_w = (b.w - 32.0) / 4.0;
    for (i, (label, val)) in stats.iter().enumerate() {
        let sx = b.x + 16.0 + i as f32 * cell_w;
        b.items.push(ContentItem::Text {
            rect: DipRect::new(sx, b.y + 16.0, cell_w - 8.0, 16.0),
            text: (*label).to_string(),
            size: 12.0,
            semi_bold: false,
            muted: true,
            warn: false,
            align_right: false,
            align_center: false,
            mono: false,
            wrap: false,
        });
        b.items.push(ContentItem::Text {
            rect: DipRect::new(sx, b.y + 34.0, cell_w - 8.0, 28.0),
            text: val.clone(),
            size: 20.0,
            semi_bold: true,
            muted: false,
            warn: false,
            align_right: false,
            align_center: false,
            mono: true,
            wrap: false,
        });
    }
    if pace.backfilling {
        b.items.push(ContentItem::Text {
            rect: DipRect::new(b.x + 16.0, b.y + 72.0, b.w - 32.0, 18.0),
            text: "Reading Claude Code logs for the first time…".to_string(),
            size: 12.0,
            semi_bold: false,
            muted: true,
            warn: false,
            align_right: false,
            align_center: false,
            mono: false,
            wrap: false,
        });
    }
    b.y += stat_h + 4.0;

    // Spend Chart card.
    let points = spend_series(pace, input.spend_range);
    let peak = points.iter().map(|(t, _)| *t).fold(1.0_f64, f64::max);
    let models: Vec<(String, String)> = pace
        .by_model
        .iter()
        .filter(|(_, usd, _)| *usd > 0.0)
        .map(|(m, usd, share)| {
            (
                m.clone(),
                format!("{} · {}", format_usd(*usd), format_share_pct(*share)),
            )
        })
        .collect();

    let model_list_h = if models.is_empty() {
        0.0
    } else {
        12.0 + models.len() as f32 * 20.0
    };
    let chart_card_h = 16.0 + 34.0 + 10.0 + 112.0 + 22.0 + model_list_h + 16.0;
    let chart_card = DipRect::new(b.x, b.y, b.w, chart_card_h);

    // Range segmented control (15m | 1h | 24h) inside chart header.
    let seg_opts = [
        (
            "15m",
            input.spend_range == SpendRange::Min15,
            Action::SetSpendRange(SpendRange::Min15),
        ),
        (
            "1h",
            input.spend_range == SpendRange::Hour1,
            Action::SetSpendRange(SpendRange::Hour1),
        ),
        (
            "24h",
            input.spend_range == SpendRange::Hours24,
            Action::SetSpendRange(SpendRange::Hours24),
        ),
    ];
    let opt_w = 50.0;
    let seg_w = opt_w * 3.0 + 10.0;
    let seg_track = DipRect::new(b.x + b.w - 16.0 - seg_w, b.y + 14.0, seg_w, 30.0);
    let mut built_seg = Vec::with_capacity(3);
    for (i, (lbl, sel, act)) in seg_opts.into_iter().enumerate() {
        let r = DipRect::new(
            seg_track.x + 3.0 + i as f32 * (opt_w + 2.0),
            seg_track.y + 3.0,
            opt_w,
            24.0,
        );
        built_seg.push(SegOption {
            rect: r,
            label: lbl,
            selected: sel,
            action: act.clone(),
        });
        b.add_hit(r, act, true);
    }

    let plot_rect = DipRect::new(b.x + 16.0, b.y + 60.0, b.w - 32.0, 112.0);
    b.items.push(ContentItem::SpendChart(SpendChartRender {
        card_rect: chart_card,
        header_title: input.spend_range.title().to_string(),
        plot_rect,
        points,
        peak_label: format_usd_rate(peak),
        left_label: input.spend_range.left_axis_label().to_string(),
        models,
    }));
    b.items.push(ContentItem::SegmentedControl {
        track: seg_track,
        options: built_seg,
    });
    b.y += chart_card_h + 4.0;

    // Calibration row.
    let cal_h = 68.0;
    let cal_card = DipRect::new(b.x, b.y, b.w, cal_h);
    b.items.push(ContentItem::Card { rect: cal_card });
    let cal_value = calibration_text(pace.usd_per_weekly_pct);
    let cal_val_w = (cal_value.chars().count() as f32 * 7.2 + 12.0).clamp(130.0, 290.0);
    b.items.push(ContentItem::Text {
        rect: DipRect::new(
            b.x + 16.0,
            b.y + 14.0,
            (b.w - cal_val_w - 48.0).max(120.0),
            20.0,
        ),
        text: "Calibration".to_string(),
        size: 14.0,
        semi_bold: false,
        muted: false,
        warn: false,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: false,
    });
    b.items.push(ContentItem::Text {
        rect: DipRect::new(
            b.x + 16.0,
            b.y + 36.0,
            (b.w - cal_val_w - 48.0).max(120.0),
            18.0,
        ),
        text: "Dollars spent ÷ weekly % gained in this weekly window".to_string(),
        size: 12.0,
        semi_bold: false,
        muted: true,
        warn: false,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: false,
    });
    b.items.push(ContentItem::Text {
        rect: DipRect::new(
            b.x + b.w - 16.0 - cal_val_w,
            b.y + (cal_h - 20.0) * 0.5,
            cal_val_w,
            20.0,
        ),
        text: cal_value,
        size: 13.5,
        semi_bold: false,
        muted: pace.usd_per_weekly_pct.is_none(),
        warn: false,
        align_right: true,
        align_center: false,
        mono: false,
        wrap: false,
    });
    b.y += cal_h + 10.0;

    if !pace.unpriced_models.is_empty() {
        let reply_word = if pace.unpriced_replies == 1 {
            "reply"
        } else {
            "replies"
        };
        b.items.push(ContentItem::Text {
            rect: DipRect::new(b.x, b.y, b.w, 20.0),
            text: format!(
                "Not priced: {} ({} {reply_word}, not in the dollar figures)",
                pace.unpriced_models.join(", "),
                pace.unpriced_replies
            ),
            size: 12.0,
            semi_bold: false,
            muted: true,
            warn: false,
            align_right: false,
            align_center: false,
            mono: false,
            wrap: true,
        });
        b.y += 22.0;
    }

    b.items.push(ContentItem::Text {
        rect: DipRect::new(b.x, b.y, b.w, 32.0),
        text: "Dollars cover Claude Code on this PC (API-equivalent, not your bill). Percentages cover all your Claude use.".to_string(),
        size: 12.0,
        semi_bold: false,
        muted: true,
        warn: false,
        align_right: false,
        align_center: false,
        mono: false,
        wrap: true,
    });
    b.y += 32.0;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_row(id: &str, hidden: bool) -> SettingsAccountRow {
        SettingsAccountRow {
            provider: ProviderKind::Antigravity,
            id: id.to_string(),
            label: "Antigravity".to_string(),
            nickname: None,
            active: true,
            hidden,
            lapsed: false,
            auth_expired: false,
            stale: false,
            plan: None,
            warning: None,
            bars: Vec::new(),
            extra_text: None,
            note: None,
            cached_at: None,
            unsubscribed: false,
            subscription_ends_at: None,
            subscription_ends_label: None,
            subscription_ends_soon: false,
        }
    }

    #[test]
    fn copilot_page_offers_the_switch_only_while_copilot_is_off() {
        let page = |enabled: bool| {
            let settings = Settings {
                copilot_enabled: enabled,
                ..Settings::default()
            };
            let snapshot = usagedeck_core::view::cached_settings_snapshot(
                std::path::Path::new("no-such-folder"),
                settings.clone(),
            );
            let layout = build_layout(&LayoutInput {
                client_w: 1000.0,
                client_h: 700.0,
                page: PageId::Provider(ProviderKind::Copilot),
                settings: &settings,
                snapshot: Some(&snapshot),
                loading: false,
                app_version: "0.0.0",
                update_status_text: "",
                update_checking: false,
                update_ready_version: None,
                update_hold: None,
                last_backup: None,
                backup_run: &BackupRun::Idle,
                expanded_snoozed: None,
                spend_range: SpendRange::Min15,
                scroll_y: 0.0,
                now_ms: 1_700_000_000_000,
                toast: None,
            usage: None,
            });
            layout
                .hits
                .iter()
                .any(|h| h.action == Action::ToggleProviderEnabled(WidgetProvider::Copilot))
        };
        assert!(page(false));
        assert!(!page(true));
    }

    #[test]
    fn hidden_widget_entries_include_snoozed_and_disabled_accounts_without_duplicates() {
        let now = 1_700_000_000_000u64;
        let mut settings = Settings::default();
        settings
            .snoozed_until
            .insert("codex:work@example.com".into(), now + 90 * 60 * 1000);
        // Expired snooze must be ignored.
        settings
            .snoozed_until
            .insert("claude:expired@example.com".into(), now - 1000);
        // Permanently hidden Antigravity + OpenCode (bare email) + duplicate of snoozed Codex.
        settings.disabled_accounts = vec![
            "antigravity:antigravity".into(),
            "user@opencode.ai".into(),
            "codex:work@example.com".into(),
        ];

        let entries = hidden_widget_entries(&settings, now);
        assert_eq!(entries.len(), 3);

        assert_eq!(entries[0].provider, WidgetProvider::Codex);
        assert_eq!(entries[0].account_id, "work@example.com");
        assert!(entries[0].detail.starts_with("back in "));

        let agy = entries
            .iter()
            .find(|e| e.provider == WidgetProvider::Antigravity)
            .unwrap();
        assert_eq!(agy.name, "Antigravity");
        assert_eq!(agy.account_id, "antigravity");
        assert_eq!(agy.detail, "hidden from widget");

        let oc = entries
            .iter()
            .find(|e| e.provider == WidgetProvider::Opencode)
            .unwrap();
        assert_eq!(oc.account_id, "user@opencode.ai");
        assert_eq!(oc.detail, "hidden from widget");
    }

    #[test]
    fn account_table_emits_inline_show_button_for_hidden_or_snoozed_rows() {
        let now = 1_700_000_000_000u64;
        let mut settings = Settings::default();
        settings
            .snoozed_until
            .insert("antigravity:snoozed-id".into(), now + 2 * 60 * 60 * 1000);

        let rows = vec![
            sample_row("visible-id", false),
            sample_row("disabled-id", true),
            sample_row("snoozed-id", false),
        ];
        let mut b = ContentBuilder::new(260.0, 640.0);
        build_account_table(&mut b, ProviderKind::Antigravity, &rows, &settings, now);

        let table_rows = b
            .items
            .iter()
            .find_map(|item| match item {
                ContentItem::AccountTable { rows, .. } => Some(rows),
                _ => None,
            })
            .expect("account table emitted");

        assert!(table_rows[0].show_btn.is_none());
        assert!(!table_rows[0].hidden);

        assert_eq!(
            table_rows[1].show_btn.as_ref().map(|(_, a)| a),
            Some(&Action::ShowAccountOnWidget {
                provider: ProviderKind::Antigravity,
                account_id: "disabled-id".into(),
            })
        );
        assert!(table_rows[1].hidden);

        assert_eq!(
            table_rows[2].show_btn.as_ref().map(|(_, a)| a),
            Some(&Action::ShowAccountOnWidget {
                provider: ProviderKind::Antigravity,
                account_id: "snoozed-id".into(),
            })
        );
        assert!(table_rows[2].hidden);
        assert!(table_rows[2]
            .sub_label
            .as_ref()
            .is_some_and(|(txt, _)| txt.starts_with("Hidden until reset (")));
    }

    fn hold(went_back_from: Option<&str>) -> UpdateHold {
        UpdateHold {
            went_back_from: went_back_from.map(str::to_string),
        }
    }

    fn backup(trigger: Trigger, data: Option<&str>, to: Option<&str>) -> Backup {
        use chrono::TimeZone;
        Backup {
            id: "2026-12-30_14-05-12_v2.17.0".into(),
            path: std::path::PathBuf::new(),
            created: Local.with_ymd_and_hms(2026, 12, 30, 14, 5, 12).unwrap(),
            trigger,
            data_version: data.map(str::to_string),
            app_version: "2.17.0".into(),
            to_version: to.map(str::to_string),
            files: 4,
            bytes: 1000,
            keys: 1,
            keys_unreadable: 0,
        }
    }

    const NOW_MS: u64 = 1_700_000_000_000;

    /// General page of a 960 DIP wide window with nothing going on; tests change what they need.
    fn general_input(settings: &Settings) -> LayoutInput<'_> {
        LayoutInput {
            client_w: DEFAULT_WIN_W_DIP,
            client_h: DEFAULT_WIN_H_DIP,
            page: PageId::General,
            settings,
            snapshot: None,
            loading: false,
            app_version: "2.17.0",
            update_status_text: "",
            update_checking: false,
            update_ready_version: None,
            update_hold: None,
            last_backup: None,
            backup_run: &BackupRun::Idle,
            expanded_snoozed: None,
            spend_range: SpendRange::Hours24,
            scroll_y: 0.0,
            now_ms: NOW_MS,
            toast: None,
            usage: None,
        }
    }

    fn texts(layout: &SettingsLayout) -> Vec<&str> {
        layout
            .content_items
            .iter()
            .filter_map(|item| match item {
                ContentItem::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn is_warning(layout: &SettingsLayout, wanted: &str) -> bool {
        layout.content_items.iter().any(
            |item| matches!(item, ContentItem::Text { text, warn: true, .. } if text == wanted),
        )
    }

    /// Label and enabled state of the page's button for `wanted`.
    fn button<'a>(layout: &'a SettingsLayout, wanted: &Action) -> (&'a str, bool) {
        layout
            .content_items
            .iter()
            .find_map(|item| match item {
                ContentItem::Button {
                    label,
                    disabled,
                    action,
                    ..
                } if action == wanted => Some((label.as_str(), !disabled)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no button for {wanted:?}"))
    }

    fn toggle_on(layout: &SettingsLayout, wanted: &Action) -> bool {
        layout
            .content_items
            .iter()
            .find_map(|item| match item {
                ContentItem::Toggle {
                    checked, action, ..
                } if action == wanted => Some(*checked),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no toggle for {wanted:?}"))
    }

    #[test]
    fn backups_card_without_a_backup_offers_only_to_make_one() {
        let settings = Settings::default();
        let layout = build_layout(&general_input(&settings));
        let texts = texts(&layout);
        assert!(texts.contains(&"No backup yet"));
        assert!(texts.contains(&"Settings, accounts, history and keys, on this PC"));
        assert_eq!(button(&layout, &Action::BackUpNow), ("Back up now", true));
        assert_eq!(button(&layout, &Action::RestoreBackup), ("Restore…", false));
        assert_eq!(
            button(&layout, &Action::OpenBackupFolder),
            ("Open folder", true)
        );
    }

    #[test]
    fn backups_card_follows_a_backup_from_start_to_result() {
        let settings = Settings::default();
        let mut last = backup(Trigger::Manual, Some("2.17.0"), None);
        let show = |last: &Backup, run: &BackupRun, now_ms: u64| {
            build_layout(&LayoutInput {
                last_backup: Some(last),
                backup_run: run,
                now_ms,
                ..general_input(&settings)
            })
        };

        let idle = show(&last, &BackupRun::Idle, NOW_MS);
        assert!(texts(&idle).contains(&"Last backup: 30 Dec 2026, 14:05"));
        assert_eq!(button(&idle, &Action::RestoreBackup), ("Restore…", true));

        // Restoring quits the app, so it has to wait for the backup being written.
        let running = show(&last, &BackupRun::Running, NOW_MS);
        assert_eq!(button(&running, &Action::BackUpNow), ("Backing up…", false));
        assert_eq!(
            button(&running, &Action::RestoreBackup),
            ("Restore…", false)
        );

        let done = BackupRun::Done { at_ms: NOW_MS };
        assert!(texts(&show(&last, &done, NOW_MS + 1000)).contains(&"Backed up just now"));
        // "Just now" does not stay up for as long as the window does.
        assert!(!texts(&show(&last, &done, NOW_MS + 61_000)).contains(&"Backed up just now"));

        let failed = show(
            &last,
            &BackupRun::Failed("Access is denied.".into()),
            NOW_MS,
        );
        assert!(is_warning(&failed, "Backup failed: Access is denied."));
        assert_eq!(button(&failed, &Action::BackUpNow), ("Back up now", true));

        last.keys_unreadable = 1;
        assert!(is_warning(
            &show(&last, &done, NOW_MS),
            "1 saved key could not be read and is not in it"
        ));
        last.keys_unreadable = 2;
        assert!(is_warning(
            &show(&last, &BackupRun::Idle, NOW_MS),
            "2 saved keys could not be read and are not in it"
        ));
    }

    #[test]
    fn disabled_buttons_do_not_take_clicks() {
        let settings = Settings::default();
        let layout = build_layout(&LayoutInput {
            client_h: 2000.0,
            backup_run: &BackupRun::Running,
            ..general_input(&settings)
        });
        let enabled = |action: Action| {
            layout
                .hits
                .iter()
                .find(|h| h.action == action)
                .map(|h| h.enabled)
        };
        assert_eq!(enabled(Action::BackUpNow), Some(false));
        assert_eq!(enabled(Action::RestoreBackup), Some(false));
        assert_eq!(enabled(Action::OpenBackupFolder), Some(true));
        assert_eq!(enabled(Action::ToggleAutomaticUpdates), Some(true));
    }

    #[test]
    fn update_switch_says_why_updates_are_held() {
        let settings = Settings::default();
        let show = |hold: Option<&UpdateHold>| {
            build_layout(&LayoutInput {
                update_hold: hold,
                ..general_input(&settings)
            })
        };

        let on = show(None);
        assert!(toggle_on(&on, &Action::ToggleAutomaticUpdates));
        assert!(texts(&on).contains(&"Update automatically"));

        let went_back = show(Some(&hold(Some("3.0.0"))));
        assert!(!toggle_on(&went_back, &Action::ToggleAutomaticUpdates));
        assert!(texts(&went_back).contains(&"Paused because you went back from version 3.0.0"));

        let by_user = show(Some(&hold(None)));
        assert!(!toggle_on(&by_user, &Action::ToggleAutomaticUpdates));
        assert!(texts(&by_user).contains(&"Off. You can still check for updates yourself"));
    }

    #[test]
    fn a_held_update_waits_for_the_install_button() {
        let settings = Settings::default();
        let held = hold(None);
        let installs_itself = "Update v3.0.0 ready — click Install or close Settings";
        let show = |hold: Option<&UpdateHold>, status: &str| {
            build_layout(&LayoutInput {
                update_hold: hold,
                update_ready_version: Some("3.0.0"),
                update_status_text: status,
                ..general_input(&settings)
            })
        };

        let layout = show(Some(&held), installs_itself);
        assert_eq!(
            button(&layout, &Action::CheckUpdates),
            ("Install v3.0.0", true)
        );
        assert!(texts(&layout).contains(&"Version 3.0.0 is ready to install"));
        assert!(!texts(&layout).contains(&installs_itself));

        assert!(texts(&show(Some(&held), INSTALLING_TEXT)).contains(&INSTALLING_TEXT));
        assert!(texts(&show(None, installs_itself)).contains(&installs_itself));
    }

    /// Every button lies inside a card and touches neither text nor another button, and no text
    /// needs more lines than its box has.
    fn assert_general_page_fits(input: &LayoutInput<'_>) {
        let layout = build_layout(input);
        let overlaps = |a: DipRect, b: DipRect| {
            a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
        };
        let inside = |a: DipRect, b: DipRect| {
            a.x >= b.x && a.y >= b.y && a.x + a.w <= b.x + b.w && a.y + a.h <= b.y + b.h
        };
        let mut cards = Vec::new();
        let mut text = Vec::new();
        let mut controls = Vec::new();
        for item in &layout.content_items {
            match item {
                ContentItem::Card { rect } => cards.push(*rect),
                ContentItem::Text {
                    rect,
                    text: t,
                    size,
                    ..
                } => {
                    let lines = text_lines(t, *size, rect.w);
                    assert!(
                        lines as f32 * size * 1.33 <= rect.h + 0.5,
                        "{t:?} needs {lines} lines at {} DIP",
                        input.client_w
                    );
                    text.push((*rect, t.as_str()));
                }
                ContentItem::Button { rect, label, .. } => controls.push((*rect, label.as_str())),
                ContentItem::Toggle { rect, .. } => controls.push((*rect, "toggle")),
                _ => {}
            }
        }
        for (i, (rect, label)) in controls.iter().enumerate() {
            let at = input.client_w;
            assert!(
                cards.iter().any(|c| inside(*rect, *c)),
                "{label:?} leaves its card at {at} DIP"
            );
            for (t, words) in &text {
                assert!(!overlaps(*rect, *t), "{label:?} covers {words:?} at {at}");
            }
            for (other, other_label) in &controls[i + 1..] {
                assert!(!overlaps(*rect, *other), "{label:?} covers {other_label:?}");
            }
        }
        for pair in cards.windows(2) {
            assert!(!overlaps(pair[0], pair[1]), "cards overlap");
        }
        assert!(cards
            .iter()
            .all(|c| c.y + c.h + CONTENT_PAD_BOTTOM_DIP <= layout.content_height + 0.5));
    }

    #[test]
    fn general_page_fits_from_the_narrowest_window_up() {
        let settings = Settings::default();
        let went_back = hold(Some("3.0.0"));
        let mut last = backup(Trigger::BeforeUpdate, Some("2.17.0"), Some("3.0.0"));
        last.keys_unreadable = 12;
        let failed = BackupRun::Failed(
            "The process cannot access the file because it is being used by another process."
                .into(),
        );
        for width in [
            MIN_WIN_W_DIP,
            700.0,
            800.0,
            880.0,
            DEFAULT_WIN_W_DIP,
            1600.0,
        ] {
            for run in [&BackupRun::Idle, &BackupRun::Running, &failed] {
                for (last_backup, update_hold, ready) in [
                    (None, None, None),
                    (Some(&last), Some(&went_back), Some("3.0.0")),
                ] {
                    assert_general_page_fits(&LayoutInput {
                        client_w: width,
                        last_backup,
                        update_hold,
                        update_ready_version: ready,
                        backup_run: run,
                        ..general_input(&settings)
                    });
                }
            }
        }
    }

    #[test]
    fn restore_menu_keeps_the_way_back_from_a_big_release() {
        let made = |id: usize, trigger, data| Backup {
            id: id.to_string(),
            ..backup(trigger, data, None)
        };
        let mut all: Vec<Backup> = (0..20)
            .map(|i| made(i, Trigger::Manual, Some("3.0.1")))
            .collect();
        all.push(made(20, Trigger::BeforeRestore, Some("2.17.0")));
        all.push(made(21, Trigger::VersionChange, Some("2.17.0")));
        all.push(made(22, Trigger::VersionChange, Some("2.16.13")));
        let ids: Vec<String> = restore_choices(&all).into_iter().map(|b| b.id).collect();
        let mut expected: Vec<String> = (0..12).map(|i| i.to_string()).collect();
        expected.push("21".into());
        assert_eq!(ids, expected);
        assert_eq!(restore_choices(&all[..3]).len(), 3);
    }

    #[test]
    fn restore_menu_lines_say_when_and_why() {
        let line = |trigger, data, to| backup_menu_line(&backup(trigger, data, to));
        let v = Some("2.17.0");
        assert_eq!(
            line(Trigger::BeforeUpdate, v, Some("3.0.0")),
            "30 Dec 2026, 14:05 · before 3.0.0"
        );
        assert_eq!(
            line(Trigger::Manual, v, None),
            "30 Dec 2026, 14:05 · made by you"
        );
        assert_eq!(
            line(Trigger::BeforeRestore, v, None),
            "30 Dec 2026, 14:05 · before a restore"
        );
        assert_eq!(
            line(Trigger::VersionChange, Some("2.16.13"), None),
            "30 Dec 2026, 14:05 · version 2.16.13"
        );
        assert_eq!(
            line(Trigger::VersionChange, None, None),
            "30 Dec 2026, 14:05 · before 2.17.0"
        );
        // Went back from 3.0.0: the data in it is 3.0.0's.
        assert_eq!(
            line(Trigger::VersionChange, Some("3.0.0"), Some("2.17.0")),
            "30 Dec 2026, 14:05 · version 3.0.0"
        );
    }
}
