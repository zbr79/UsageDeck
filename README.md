# UsageDeck

A **100% pure-Rust** Windows 11/10 taskbar monitor that tracks AI subscription usage across **seven
providers**. It renders a compact right-side taskbar strip, an anchored hover/click flyout, and a
native Windows Settings dialog directly with Win32 + Direct2D/DirectWrite — **zero WebView2, zero
Node.js, zero Tauri, zero Electron**.

| Provider        | What's shown                                                                                                  | Data source                                                                                                                                    |
| --------------- | ------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| **OpenCode Go** | Rolling / Weekly / Monthly usage per account, reset countdowns, DeepSeek peak-hour timer                      | `opencode.ai/zen/go/v1/usage` (API key added in Settings)                                                                                      |
| **Cursor**      | First Party & API usage, plan badge, billing-cycle reset, API dollars and top models                          | Cursor local sign-in → `api2.cursor.sh` (fallback `cursor.com/api/usage-summary`); spend from `cursor.com/api/dashboard/get-filtered-usage-events` |
| **Grok Bot**    | Weekly usage %, plan badge, reset countdown                                                                   | Grok Bot local sign-in (falls back to Cursor's) → `api2.cursor.sh`                                                                             |
| **Codex**       | 5-hour & weekly usage %, plan badge (Free/Plus/Pro), reset credits, reset countdown                           | Codex CLI sign-in → ChatGPT `wham/usage`                                                                                                       |
| **Claude**      | 5-hour, weekly, and model-specific weekly (Fable) limits, banked resets (`↺ N`), spend rate ($/h) and pace    | Claude desktop / Claude Code sign-in → Anthropic OAuth usage; dollars from local Claude Code logs (usage fields only)                          |
| **Antigravity** | 5-hour & weekly usage % per model group, plan, reset countdown                                                | Antigravity / `agy` CLI sign-in → Google `cloudcode-pa.googleapis.com`, or the `agy` CLI itself                                                |
| **Copilot**     | Monthly premium requests (chat requests on the Free plan), plan badge, reset countdown. **Off until turned on** | Copilot CLI sign-in (else GitHub CLI) → `api.github.com/copilot_internal/user`                                                                 |

Other apps' sign-ins are **read, never written**: UsageDeck never refreshes or rotates another
app's tokens. When a sign-in expires, the provider shows its last known numbers with a `re-auth`
hint (or an **Open Cursor** action for Cursor). See [SECURITY.md](SECURITY.md) for everything
UsageDeck reads, stores, and sends.

---

## Install

Download and run the per-user installer:
**<https://github.com/zbr79/UsageDeck/releases/latest/download/UsageDeck-Setup.exe>**

- One small native Windows window: click **Install** (or **Update** / **Reinstall** on an existing
  install — your settings, accounts, and keys are preserved).
- Installs per-user under `%LOCALAPPDATA%\UsageDeck\usagedeck.exe` with no admin rights required.
- Not code-signed, so Windows SmartScreen may show "Windows protected your PC" — choose
  **More info → Run anyway**.
- Each release also attaches the standalone portable executable (`usagedeck-v<version>-x64.exe`).

### Scripted & silent installer flags

| Flags                  | Behaviour                                                                 |
| ---------------------- | ------------------------------------------------------------------------- |
| `/S`                   | Silent install to `%LOCALAPPDATA%\UsageDeck` (no window)                  |
| `/P /UPDATE`, `/S /UPDATE` | Silent in-place upgrade (also compatible with UsageDeck v1.x updaters) |
| `/UNINSTALL`, `/UNINSTALL /S` | Silent uninstall (removes `usagedeck.exe`, shortcuts, and registry entry; your data stays) |
| `/UNINSTALL /S /DELETE-DATA` | Also deletes settings, logs, and saved API keys. Backups stay       |

Uninstalling from Windows **Settings → Apps → Installed apps** does the same as `/UNINSTALL`. To
choose what is deleted, run `UsageDeck-Setup.exe` and click **Uninstall** there.

### Automatic updates

UsageDeck checks GitHub Releases shortly after startup and periodically in the background. When a
newer version is published, it downloads `UsageDeck-Setup.exe`, verifies its SHA-256 digest against
the release metadata, backs up your data, and runs a silent in-place update automatically. Existing
UsageDeck v1.x installations also upgrade seamlessly through the same `UsageDeck-Setup.exe` release
URL.

To decide yourself when to update, turn off **Settings → General → Update automatically**. UsageDeck
turns it off for you when you go back to an older version (see below).

---

## Backups and going back

Since 2.17.0, UsageDeck keeps backups of its data on your PC, so an update that goes wrong cannot
cost you your setup.

**What is in a backup:** everything UsageDeck stores: settings, nicknames, accounts, usage history,
and your saved API keys. The keys are encrypted by Windows and can only be opened by your Windows
user on this PC.

**When one is made:** before UsageDeck installs an update, when a different version starts for the
first time (before it touches anything), before a restore, and whenever you click **Back up now**.

**Where:** `%LOCALAPPDATA%\UsageDeck Backups`, one folder per backup. Nothing is uploaded.
Uninstalling UsageDeck leaves this folder alone; delete it yourself if you no longer want it.

**How many are kept:** the 10 newest automatic ones, plus the newest one of each major version (2.x,
3.x, …), plus every backup you made yourself.

### Restore a backup

Open **Settings → General → Backups**, click **Restore…**, and pick one. UsageDeck restarts and your
data is back to how it was then. What you had until that moment is backed up first, so you can undo
it the same way.

### Go back to 2.17.0 from a newer version

1. Download `UsageDeck-Setup.exe` from the
   [v2.17.0 release page](https://github.com/zbr79/UsageDeck/releases/tag/v2.17.0) and run it. It
   installs over the newer version.
2. Start UsageDeck. It asks whether to put your data back to how it was before the newer version
   ran. **Yes** restores that backup, **No** keeps the data as it is now.

UsageDeck then stays on 2.17.0: automatic updates are paused until you turn **Update automatically**
back on in **Settings → General**, or install the version you left (or a newer one) yourself.

Going back to any other version works the same way, as long as it is 2.17.0 or newer.

Going back to **2.16.13 or older does not last**: those versions always update themselves, so they
are back on the newest version within minutes. They also make no backups and cannot restore any.

---

## UI & Features

- **Right-side taskbar strip** — sits cleanly beside the Windows 11/10 system tray, adapts to the
  Windows taskbar light/dark theme, supports per-monitor DPI scaling, and hides automatically during
  full-screen apps.
- **Anchored flyout** — hover or click the strip to inspect per-provider bars, reset countdowns,
  Claude Code spend/pace metrics, Cursor API dollar breakdowns, and quick actions (Refresh, Open
  Cursor, Copy OpenCode key, Hide until reset).
- **Native Settings dialog** — right-click the strip or tray icon → **Settings** to configure
  Start with Windows, provider visibility & order, per-bar toggles, OpenCode API keys, nicknames,
  hidden cards, theme mode, and diagnostics.
- **Change detection & ranking** — active accounts float to the top when usage rises, while
  exhausted accounts (100% weekly/monthly) sink to the bottom sorted by soonest reset.

---

## Data & Security

UsageDeck v2.0.0 keeps full compatibility with v1.x data directories:

- **Settings & caches**: `%APPDATA%\com.usagedeck.app` (`settings.json`, `accounts.json`,
  `seen-accounts.json`, `usage-cache.json`) — all writes are atomic (temp file + rename).
- **API keys you add** (OpenCode, Cursor): stored in **Windows Credential Manager** (service
  `UsageDeck`), never in a readable file. Backups hold a copy that Windows encrypted for your user.
- **Backups**: `%LOCALAPPDATA%\UsageDeck Backups` (see
  [Backups and going back](#backups-and-going-back)).
- **Logs & crash reports**: `%LOCALAPPDATA%\com.usagedeck.app\logs\`.
- **Model prices**: about once a day UsageDeck fetches [LiteLLM's public price
  list](https://github.com/BerriAI/litellm) (MIT) from GitHub, so new models have a price without an
  update. The request carries nothing about you or your usage.

---

## Command-line modes

```bat
usagedeck.exe --demo
usagedeck.exe --dump
usagedeck.exe --import-old-data "%APPDATA%\UsageDeck\data"
usagedeck.exe --backup-now
usagedeck.exe --list-backups
usagedeck.exe --restore-backup <id>
```

- `--demo` — launches the taskbar strip and flyout with realistic sample data across providers.
- `--dump` — polls all enabled providers once and prints a redacted JSON snapshot to stdout, then
  exits.
- `--import-old-data <dir>` — one-time migration from UsageDeck 1.0.x (`%APPDATA%\UsageDeck\data`),
  moving OpenCode keys into Windows Credential Manager without printing secrets.
- `--backup-now` — makes a backup and prints its id.
- `--list-backups` — prints one line per backup, newest first: id, date, reason, version of the
  data, number of files and of API keys.
- `--restore-backup <id>` — puts a backup back and prints the id of the backup that undoes it. Quit
  UsageDeck first; it refuses while the app is running (exit code 3).

---

## Architecture

```
crates/
├── usagedeck-core/       # Providers, store, pricing, Claude Code logs, history, diagnostics, updater
├── usagedeck-taskbar/    # usagedeck.exe: Win32 + Direct2D/DirectWrite taskbar strip, flyout, Settings, tray, CLI
└── usagedeck-installer/  # UsageDeck-Setup.exe: pure-Rust Win32 installer & uninstaller (embeds usagedeck.exe)
```

---

## Development

### Requirements

- **Windows 10/11** (x64)
- **Rust stable toolchain** (`rustup`) with the MSVC build tools — no Node.js, npm, or WebView2 SDK
  required.

### Commands

| Command                                                     | Description                                              |
| ----------------------------------------------------------- | -------------------------------------------------------- |
| `cargo run --bin usagedeck -- --demo`                       | Run the taskbar strip & flyout with demo data            |
| `cargo run --bin usagedeck -- --dump`                       | Poll providers once and print redacted JSON              |
| `cargo fmt --all -- --check`                                | Check Rust formatting across the workspace               |
| `cargo clippy --workspace --all-targets -- -D warnings`     | Lint all crates with warnings as errors                  |
| `cargo test --workspace`                                    | Run workspace unit and integration tests                 |
| `cargo build --release --bin usagedeck`                     | Build release `target/release/usagedeck.exe`             |

To build `UsageDeck-Setup.exe` with the release `usagedeck.exe` embedded (PowerShell):

```powershell
cargo build --release --bin usagedeck
$env:USAGEDECK_EXE_PATH = (Resolve-Path 'target\release\usagedeck.exe').Path
cargo build --release --bin UsageDeck-Setup
```

---

## Releasing

Nothing is ever published by a push or a merge. A release reaches every installed copy within
minutes, because the app updates itself, so it takes a person who starts it on purpose:

1. Run `scripts/update-model-prices.ps1` to refresh the built-in model prices, and look at the diff.
2. Bump `version` under `[workspace.package]` in root `Cargo.toml` and merge to `main`.
3. On GitHub, open **Actions → Release → Run workflow**, keep the branch on `main`, type the exact
   version (e.g. `2.17.0`), and run it.

The **Release** workflow (`.github/workflows/release.yml`) stops without publishing anything unless
it runs on `main` and the typed version equals the one in `Cargo.toml`. Its publishing job runs in
the GitHub environment `release`: add yourself there as a required reviewer (**Settings →
Environments → release**) to also be asked for an approval click before it builds anything.

If tag `v<version>` does not yet have `UsageDeck-Setup.exe`, the workflow builds release
`usagedeck.exe`, embeds it into `UsageDeck-Setup.exe`, and publishes GitHub release `v<version>`
with both `UsageDeck-Setup.exe` and `usagedeck-v<version>-x64.exe`.
