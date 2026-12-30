# Usage analytics (3.0.0)

A **Usage** page: what every AI tool on this PC used, over a day up to a year. It combines what T3
Code's usage page does (tools over time, cost by kind of token, models, limits) with what the other
local trackers do better (activity calendar, projects, a record that outlives the logs).

Not released until the owner says so. Nothing here goes into 2.17.0.

## Rules every part follows

- **Local.** Usage never leaves the PC. The only new network request is the public price list; it
  carries nothing about the user.
- **Usage fields only.** Logs hold prompts and replies. Readers parse into types that have no field
  for them. Nothing from a prompt, reply, file or command is stored or logged. Of a project only the
  folder's own name and a hash of its path are stored.
- **Read-only.** Other tools' files are never written, locked, moved or created. Databases are opened
  read-only and must work while the tool is running.
- **Honest numbers.** A model without a known price is "No price yet", never $0. Dollars are called
  an estimate at API prices, not a bill. A comparison with the span before appears only when the
  record covers that span. Nothing is guessed to fill a gap.
- **Light.** Scans are incremental, on one background thread at low priority, and write only when
  something changed. An idle PC does no work beyond looking at file dates.
- **Never in the way.** A damaged ledger, a missing folder or a strange log line never stops the app
  or the strip. A damaged ledger is moved aside and rebuilt from the logs.

## Parts

| Part | Files | What it does |
| --- | --- | --- |
| Ledger | `usage/ledger.rs`, `usage/report.rs` | SQLite record in 15-minute buckets, scanning, reports, CSV, `--usage-report` |
| Logs | `usage/sources/{claude_code,codex,grok,copilot}.rs` | JSON Lines logs |
| Stores | `usage/sources/{opencode,antigravity}.rs`, `usage/sources/cursor.rs` | Databases, and Cursor's usage events |
| Prices | `usage/price_list.rs` | Daily public price list, built-in copy, names of models |
| Live | `usage/limits.rs`, `usage/refresh_pace.rs`, `history.rs` | Limit history of every provider; faster refresh while a meter climbs |
| Page | `usagedeck-taskbar/src/settings_dialog/usage_page.rs` | The page itself |

The shared types are in `usage/mod.rs`, `usage/sources.rs`, `usage/report.rs` and `usage/limits.rs`.
Change them only when a part cannot be built otherwise, and say so in the commit message.

## Colours

Fixed per tool, checked for colour-blind safety as neighbours in `usage::STACK_ORDER`:

| Tool | Dark | Light |
| --- | --- | --- |
| Codex | `#338ced` | `#257de0` |
| Claude | `#e76624` | `#f47230` |
| Cursor | `#00a888` | `#00b894` |
| Copilot | `#d28e05` | `#f2a600` |
| OpenCode | `#e24d8b` | `#ee7fac` |
| Antigravity | `#0aac23` | `#008a17` |
| Grok | `#9887ef` | `#6a4ce2` |

A colour is never the only sign: the name, a gap and the tooltip always say which tool it is.

## Sources of ideas

T3 Code (MIT), ccusage (MIT), tokscale (MIT), CodexBar (MIT). Ideas and log formats only, no code
copied. Prices: LiteLLM's public list (MIT).
