# Acquisition routes and route policy

The monitor never spends model quota, API billing or extra credits. It never
sends a prompt, never starts a model turn and never refreshes an OAuth token
itself. Every way of reading a quota is a *route*; each provider tries its
routes in order and keeps the last value, marked stale, when all of them fail.

## Default routes (on)

| Provider | Order | Route | What it does |
| --- | --- | --- | --- |
| Claude Code | 1 | `claude_statusline` | Reads the snapshot written by the official statusLine command (see below). No request. |
| | 1 | `claude_code_cache` | Reads Claude Code's own cached usage in `~/.claude.json`. No request. |
| | 2 | `claude_cli_usage` | Starts the official `claude` CLI in Agent SDK stream-json mode and sends only the `initialize` and `get_usage` control requests. No user message is written, so no turn can start. The CLI uses and renews its own sign-in. Windows install first, then a native install inside WSL. |
| | – | `claude_cli_auth_status` | `claude auth status --json`, read only for `loggedIn`. Run only after an auth-looking failure, so a sign-in warning appears only when the CLI itself is signed out. |
| Codex | 1 | `codex_session_log` | Reads the newest rate-limit snapshot Codex logged in `$CODEX_HOME/sessions/**/rollout-*.jsonl`. No request. |
| | 2 | `codex_app_server` | `account/rateLimits/read` on the official `codex app-server`. No thread or turn is started. Codex uses and renews its own sign-in. |
| | – | (recovery) | `account/read {refreshToken:true}` on the app-server after repeated auth failures. |
| Antigravity | 1 | `antigravity_statusline` | Reads the snapshot written by the official Antigravity CLI statusLine command. No request. |

Local readings younger than 3 minutes answer without any request. During
scheduled monitoring, Codex session readings must also be younger than the
current polling interval so they stay fresh until the next poll. Older ones
are kept as the stale fallback while live routes are tried.

## Off by default (owner opt-in)

These routes stay implemented but do not run until enabled under
`route_policy` in `%APPDATA%\CodexUsage\settings.json`. They are off because
either their non-consumption is unverified or they read a credential or reach
a non-public service directly, and their terms compliance is not confirmed.

| Key | Why it is off |
| --- | --- |
| `antigravity_cli_usage` | `agy --print /usage`: headless use of `/usage` is not documented. If enabled, any answer that is not a local `usage` command result disables the route for the session. |
| `claude_oauth_usage_api` | Sends the CLI's OAuth token to `api.anthropic.com/api/oauth/usage` directly. |
| `claude_desktop_token` | Reads the Claude Desktop app's stored sign-in (also needs the menu toggle). |
| `codex_backend_usage_api` | Sends `auth.json`'s token to `chatgpt.com/backend-api/wham/usage` directly. |
| `antigravity_language_server` | Reads a CSRF token from Antigravity's process command line to reach its loopback server. |
| `antigravity_cloudcode_api` | Sends the stored Antigravity credential to Google's Cloud Code quota service. |

Edit the file while the monitor is closed (a running monitor rewrites it).
The active policy is logged at startup.

Example (enable one route; everything else keeps its default):

```json
"route_policy": { "codex_backend_usage_api": true }
```

## statusLine setup

Run `codex-usage.exe --print-statusline-config` to print ready-to-paste
snippets with this machine's paths.

- **Claude Code (Windows)**, `%USERPROFILE%\.claude\settings.json`:
  `"statusLine": {"type": "command", "command": "\"C:\\...\\codex-usage.exe\" --statusline claude"}`
- **Claude Code (WSL)**: copy `scripts/statusline-wsl.sh` to
  `~/.claude/statusline-wsl.sh`, set `CODEX_USAGE_EXE` / `CODEX_USAGE_DIR`, and
  use `"command": "sh ~/.claude/statusline-wsl.sh"`. It calls the Windows
  executable through WSL interop, or uses `jq`/`python3` and `/mnt/c` when
  interop is off.
- **Antigravity CLI**, `~/.gemini/antigravity-cli/settings.json`:
  `"statusLine": {"type": "command", "command": "\"C:\\...\\codex-usage.exe\" --statusline antigravity"}`

The command prints a short line such as `5h 24% · 7d 41%`, so it can be your
status line. Only quota figures are stored. Session ids, paths, cost and the
Antigravity e-mail address are dropped; the e-mail is kept only as a salted
SHA-256 fingerprint. Snapshots are written atomically to
`%APPDATA%\CodexUsage\statusline\`.

## Stability behaviour

- **Exponential backoff per route**: 15 s (network), 30 s (server), 60 s
  (auth), 120 s (429 / unsupported), doubling per consecutive failure, ±20 %
  jitter, capped at 30 min (1 h for auth, 6 h for unsupported). A server
  `Retry-After` is honoured when longer.
- **No refresh races**: anything that may make an official tool renew a
  sign-in runs single-flight per provider, across threads and across monitor
  processes (named mutex). A result is discarded only when the *account*
  changed during the request, not when the official tool rotated the token.
- **No needless re-login prompts**: auth errors from the Claude CLI are
  confirmed with `claude auth status`; a provider with only local routes and
  no reading yet shows `--`, not `!`.
- **Last value kept**: on failure the last value stays on the taskbar with the
  stale marker; a newer official local reading is adopted when available.
- **Unsafe output stops a route**: any sign of a model turn (Claude CLI
  `assistant`/`result` messages, Codex `turn/*` notifications) kills the child
  and disables that route for the session.

## Checking what is happening

- **Settings → Data source status…** shows, per enabled service, the current
  source, last update time and age, last error, and every route's state
  (ok / failing with retry time / off by policy / disabled).
- `codex-usage.exe --probe-routes <file>` polls each service once through the
  configured routes and writes the same report.
- The local MCP server (opt-in, loopback, read-only) adds a
  `get_monitor_status` tool with the same information as JSON.
- The operational log records route results and backoff, never tokens.
