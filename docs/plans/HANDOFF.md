# Handoff, 30 December 2026

Work is **paused at the owner's request**. Nothing has been released, `main` is unchanged, and no
work is left running.

## In short

| | Safety version 2.17.0 | Big version 3.0.0 |
| --- | --- | --- |
| What | Backups, restore, "stay on this version", release lock | Usage page, automatic prices, faster refresh, Copilot |
| State | Works. Passed the full test on real Windows. Fixes from an independent review are written but not merged or tested on real Windows | About two thirds written, in six separate pieces. Not combined; two pieces do not build |
| Next | Merge the fixes, test on Windows, owner tries the installer | Finish each piece, combine, test, show the owner the real page |

## Rules from the owner

- **Release nothing until the owner says so.** That also means: no merge into `main`, no version
  change on `main`, no run of the Release workflow, no pull request.
  On `main` the *old* release workflow is still active: a push there that changes `Cargo.toml`
  publishes at once, and every installed copy updates itself within minutes.
- Do not change the access of the owner's existing GitHub account.
- 2.17.0 stays small: only safety. Everything new goes into 3.0.0.
- 3.0.0 comes after 2.17.0, because 2.17.0 is the version people can go back to.

## Branches

| Branch | Holds | Builds | Tests |
| --- | --- | --- | --- |
| `feat/safety-2.17.0` (`bc62ece`) | 2.17.0 | yes | All green on real Windows, trip test included (run 52677301046) |
| `wip/review-fixes` | Fixes from the review, on top of 2.17.0 | yes | Core 262, taskbar 114, clippy clean, under Wine only |
| `feat/usage-analytics-3.0.0` | 2.17.0 + repaint fix + Copilot + plan, shared types, design, this file | yes | Core 268, installer 22, taskbar 113 before the shared types were added; only clippy since |
| `wip/ledger` | Long-term record, reports, CSV | yes | 34 of 36, both failures edited since, not run again |
| `wip/logs` | Claude Code, Codex, Grok, Copilot logs | yes | 59 of its own; clippy and full core tests not run |
| `wip/stores` | OpenCode, Antigravity, Cursor | not checked since the last edit | 32 of its own; Cursor part has none |
| `wip/prices` | Daily price list | yes | Core 293 before a last small edit, clippy clean; taskbar not run |
| `wip/live` | Limit history (`3b0ec73`, done) and faster refresh (`eac7267`) | **no** at the tip, yes at `3b0ec73` | Core 280 at `3b0ec73`; faster refresh never run |
| `wip/page` | The Usage page | **no** | Sample data 6; page never compiled or seen |

The six 3.0.0 pieces start from `34cd493`. Their plan and shared rules are in
[usage-analytics.md](usage-analytics.md), the approved look in
[usage-page-design/](usage-page-design/) (made-up numbers).

Parked, not part of this: `fix/dependabot-rust-workspace` and the Dependabot pull requests.

---

## 2.17.0: what is left

**Proven on real Windows:** 2.16.13 → 2.17.0 → made-up 3.0.0 → back to 2.17.0 → restore. Files and
keys came back byte for byte, updates stayed paused, no readable key in any backup, uninstalling
keeps the backups. That run did **not** contain `wip/review-fixes`.

**Fixed in `wip/review-fixes`:** a backup that timed out could still be listed later with the wrong
label; a retried update could skip its new backup; a restore left newer API keys behind; lost Install
clicks; an unreadable or read-only `last-version.txt`; which backups are kept; a warning when keys
could not be looked up. A restore from Settings used to hang the old window for 15 s; the main fix
for that is already in 2.17.0.

**Next steps**

1. Find out why the old process still needs about 4 s to exit after a restore from Settings. Start at
   `quit_app_ui` in `window.rs` and `close_for_quit` in `settings_dialog.rs`. Also try Quit from the
   strip's menu while Settings is open.
2. Review and merge `wip/review-fixes` into `feat/safety-2.17.0`, push, wait for all four Windows
   jobs. Then merge 2.17.0 into `feat/usage-analytics-3.0.0`.
3. Give the owner `usagedeck-setup-win64` from that run to try. Never `TRIAL-not-a-release`: that is
   the made-up 3.0.0.
4. Ask the owner two separate questions: may the release lock go into `main` (this publishes
   nothing), and may 2.17.0 be released.

**The owner has to do by hand on GitHub:** Settings → Environments → new environment `release`, add
themself as required reviewer, limit it to `main`. Until the lock is on `main` it protects nothing,
and old branches still carry the old release workflow.

**Known and accepted for now**

- `--dump` and `--pace` can touch the data folder before the first backup of a new version. A fix was
  tried and taken out, because it needs more than a small change.
- If `last-version.txt` cannot be read at all during a start, updates are not paused in that run.
- With a wrong PC clock, the question after going back can offer an older backup; the right one is in
  the Restore menu.
- Power loss in the middle of a restore; a file that cannot be read makes a backup fail; keys can only
  be opened by the same Windows user on the same PC.
- The README links to the v2.17.0 release page, which does not exist until the release.

---

## 3.0.0: what is left

### Each piece

**`wip/prices`** (nearly done)
1. Run core and taskbar tests. 2. See one failed fetch live (log line, 10-minute pause).
3. Run `scripts/update-model-prices.ps1` once on Windows.
- Fixes the two newest Claude models having no price, and Fable 5 cache reads (1.00, not 0.25 $/M):
  past Fable 5 spend will show higher. Cursor's Composer models are not in the public list and stay
  "No price yet". History is always priced with today's list.

**`wip/logs`**
1. Shorten the Grok and Copilot `cut_anywhere` tests. 2. Clippy, full core tests. 3. Measure MB/s on
generated data.
- Work trees outside their repository get a project of their own with the repository's name.

**`wip/ledger`**
1. Run its tests again, then once with `--release -- --nocapture two_years` for the report times.
2. Tests for the ledger inside backups (`backup.rs`): during a scan, damaged, locked, after a restore.
3. `ledger::start` in `poller.rs` and `shared_settings_core`. 4. `--usage-report` in `cli.rs`.
5. README and SECURITY.md.
- The price step for long prompts is fixed when a reply is stored. Backups now contain the ledger; its
  size was not measured.

**`wip/stores`**
1. Run its tests again. 2. Write the Cursor tests: the fixture gives 6 records, stable keys, two
accounts apart, no doubles over two pages, cents. 3. Clippy, full core tests.
- Cursor events are only downloaded when "Other Models" usage is above 0, so other Cursor use is
  missing.

**`wip/live`**
1. `ResetList` in `codex.rs` needs `Clone`. 2. Reuse side requests (Cursor plan, Claude profile, Grok
and OpenCode discovery). 3. `view.rs`: poll only the climbing providers. 4. `poller.rs`: wake when
something is due, redraw only on change. 5. The `fastRefresh` setting (default on) and its switch on
the Widget page. 6. "Climbing fast, refreshing every N s" in the hover card's footer. 7. All tests,
above all the hourly cap with a simulated clock.

| | Climbing | Steep | Most requests per hour |
| --- | --- | --- | --- |
| Claude, Copilot | 45 s | 30 s | 90 |
| Codex, Cursor, Grok, OpenCode | 30 s | 20 s | 150 |
| Antigravity | as today | as today | about 60 |

After a "too many requests" answer a provider goes back to normal for at least an hour. Flat or slow
use stays exactly as today.

**`wip/page`**
1. Drop `PartialEq` from `UsageView` in `usage_page/view.rs`, then check until it builds. 2. Fill
`usage_page/tests.rs`. 3. Run `--demo --settings=usage`, compare with the design, fix.
- Adds Tab-key support to all Settings pages.

### Combining

Suggested order: `prices`, `logs`, `stores`, `ledger`, `live`, `page`, with core tests after each.

- `sources::all()` and the `mod` lines conflict between `logs` and `stores`: keep both.
- Replace `db::project_of` (`stores`) with `project::project_of` (`logs`).
- `ledger` adds `ScanSink::found(files)`. Every reader should call it before its first `done`, must
  call `mark()` for unchanged files too, and must keep its keys when `version()` goes up. Check this.
- `poller.rs`: `prices` and `ledger` each add one line beside the scanner start, `live` changes the
  loop.
- `page`: places marked `CONNECT` in the code (limit history via
  `limits::histories(&history::load_all(file), &snapshot, span, now)`, `set_watched`, `highlights`,
  date of the prices). New `LayoutInput { .. }` values need `usage: None`.
- `csv()` already starts with a byte order mark; the page must not add one, the CLI should drop it.
- `previous` in the ledger ends at the same time of day as now; the sample data compares whole spans.
- `chrono`'s local time is slow under Wine; convert midnights only.
- Raise `TRIAL_VERSION` in `ci.yml` before the version becomes 3.0.0.

Then: look at the whole page in dark and light at several window sizes, test with real logs on a real
Windows PC (no reader has seen real data yet), have it reviewed, and show the owner.

---

## Building and testing without Windows

- Rust stable with target `x86_64-pc-windows-gnu`, `mingw-w64`, `wine64`, `xvfb`.
- `Cargo.lock` is not tracked. Copy it into a new work tree if you want the same versions.
- Tests need a clean environment, or Wine crashes. Save [tools/winerun.sh](tools/winerun.sh), then:

```bash
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER="$PWD/docs/plans/tools/winerun.sh"
```

```bash
cargo test --workspace --target x86_64-pc-windows-gnu
```

```bash
cargo clippy --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings
```

- Pushing a `feat/**` branch runs the Windows tests and publishes nothing. `wip/**` runs nothing.
- To redraw the design pictures: `node docs/plans/usage-page-design/shot.js` (needs Playwright). It writes them beside the page.
- Ideas and log formats came from [T3 Code](https://github.com/pingdotgg/t3code),
  [ccusage](https://github.com/ryoppippi/ccusage), [tokscale](https://github.com/junhoyeo/tokscale)
  and [CodexBar](https://github.com/steipete/CodexBar), all MIT; no code was copied.
