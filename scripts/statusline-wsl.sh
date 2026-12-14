#!/bin/sh
# Claude Code statusLine helper for WSL.
#
# Claude Code pipes its statusLine JSON to this script. Only the quota
# figures (rate_limits.five_hour / seven_day) are kept and handed to the
# Windows monitor; session ids, paths and anything else are dropped. The
# status line runs locally and sends no request.
#
# Setup (values are printed by `codex-usage.exe --print-statusline-config`):
#   1. Copy this file to ~/.claude/statusline-wsl.sh inside the distro.
#   2. Set CODEX_USAGE_EXE and CODEX_USAGE_DIR below (or export them).
#   3. In ~/.claude/settings.json:
#        "statusLine": { "type": "command", "command": "sh ~/.claude/statusline-wsl.sh" }
#
# Preferred path: the Windows executable through WSL interop, which writes
# the sanitized snapshot itself. If interop is disabled, jq or python3
# extracts the same figures and the file is written via /mnt/c.

CODEX_USAGE_EXE="${CODEX_USAGE_EXE:-/mnt/c/Users/YOUR_NAME/AppData/Local/Programs/CodexUsage/codex-usage.exe}"
CODEX_USAGE_DIR="${CODEX_USAGE_DIR:-/mnt/c/Users/YOUR_NAME/AppData/Roaming/CodexUsage/statusline}"

payload=$(cat)

if [ -x "$CODEX_USAGE_EXE" ]; then
    out=$(printf '%s' "$payload" | "$CODEX_USAGE_EXE" --statusline claude 2>/dev/null) && {
        printf '%s\n' "$out"
        exit 0
    }
fi

[ -d "$CODEX_USAGE_DIR" ] || exit 0
now=$(date +%s)
tmp="$CODEX_USAGE_DIR/.claude.json.wsl.$$"

if command -v jq >/dev/null 2>&1; then
    printf '%s' "$payload" | jq -c --argjson now "$now" '
        def w($x): if ($x | type) == "object" and ($x.used_percentage | type) == "number"
            then {used_percentage: $x.used_percentage, resets_at: $x.resets_at} else null end;
        (.rate_limits // {}) as $r
        | {v: 1, provider: "claude", observed_at: $now,
           five_hour: w($r.five_hour), seven_day: w($r.seven_day)}
        | select(.five_hour != null or .seven_day != null)' > "$tmp" 2>/dev/null
elif command -v python3 >/dev/null 2>&1; then
    printf '%s' "$payload" | python3 -c '
import json, sys
now = int(sys.argv[1])
try:
    r = json.load(sys.stdin).get("rate_limits") or {}
except Exception:
    sys.exit(0)
def w(x):
    if isinstance(x, dict) and isinstance(x.get("used_percentage"), (int, float)):
        return {"used_percentage": x["used_percentage"], "resets_at": x.get("resets_at")}
    return None
snap = {"v": 1, "provider": "claude", "observed_at": now,
        "five_hour": w(r.get("five_hour")), "seven_day": w(r.get("seven_day"))}
if snap["five_hour"] or snap["seven_day"]:
    print(json.dumps(snap, separators=(",", ":")))
' "$now" > "$tmp" 2>/dev/null
fi

if [ -s "$tmp" ]; then
    mv -f "$tmp" "$CODEX_USAGE_DIR/claude.json"
else
    rm -f "$tmp"
fi
exit 0
