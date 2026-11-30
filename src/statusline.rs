//! Official statusLine payloads as a zero-request usage source.
//!
//! Claude Code and the Antigravity CLI pipe a JSON payload to a configured
//! statusLine command whenever their status line refreshes. Claude Code
//! documents that the status line "runs locally and does not consume API
//! tokens"; its payload carries `rate_limits.five_hour` / `seven_day`.
//! Antigravity's payload carries `quota` buckets.
//!
//! `codex-usage.exe --statusline claude|antigravity` is that command. It
//! reads stdin, keeps only quota figures (no session ids, paths, emails or
//! anything credential-like), writes them atomically to
//! `%APPDATA%\CodexUsage\statusline\<provider>.json`, and prints a compact
//! status line. The monitor reads those files without any network request.
//!
//! WSL: Claude Code inside WSL can call the Windows executable through WSL
//! interop, or `scripts/statusline-wsl.sh`, which writes the same sanitized
//! file through `/mnt/c/...` when interop is off.

use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::models::{UsageData, UsageSection};

const MAX_STDIN_BYTES: u64 = 1 << 20;
const SNAPSHOT_VERSION: u64 = 1;
/// A snapshot from the future (clock skew, tampering) is ignored beyond this.
const MAX_FUTURE_SKEW: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Antigravity,
}

impl Provider {
    fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "antigravity" | "agy" => Some(Self::Antigravity),
            _ => None,
        }
    }

    fn file_name(self) -> &'static str {
        match self {
            Self::Claude => "claude.json",
            Self::Antigravity => "antigravity.json",
        }
    }
}

pub fn snapshot_dir() -> Option<PathBuf> {
    // Known-folder lookup works for a process started through WSL interop
    // even when APPDATA is not forwarded.
    dirs::config_dir().map(|dir| dir.join("CodexUsage").join("statusline"))
}

fn snapshot_path(provider: Provider) -> Option<PathBuf> {
    snapshot_dir().map(|dir| dir.join(provider.file_name()))
}

/// `--statusline <provider> [--quiet]` and `--print-statusline-config`.
/// Returns the process exit code when the arguments select a statusLine mode.
pub fn handle_cli(args: &[String]) -> Option<i32> {
    if args.iter().any(|a| a == "--print-statusline-config") {
        print_config();
        return Some(0);
    }
    let index = args.iter().position(|a| a == "--statusline")?;
    let Some(provider) = args.get(index + 1).and_then(|p| Provider::parse(p)) else {
        eprintln!("usage: codex-usage.exe --statusline claude|antigravity [--quiet]");
        return Some(2);
    };
    let quiet = args.iter().any(|a| a == "--quiet");
    let mut input = Vec::new();
    let _ = std::io::stdin()
        .take(MAX_STDIN_BYTES)
        .read_to_end(&mut input);
    // A status line must never break the host CLI: always exit 0 and print
    // something short, even for an unexpected payload.
    let line = ingest(provider, &input, SystemTime::now()).unwrap_or_default();
    if !quiet {
        print_line(&line);
    }
    Some(0)
}

fn print_line(line: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(line.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

/// Sanitize and persist one payload; returns the status line to print.
fn ingest(provider: Provider, input: &[u8], now: SystemTime) -> Option<String> {
    let payload: Value = serde_json::from_slice(input).ok()?;
    let snapshot = sanitize(provider, &payload, now)?;
    if let Some(path) = snapshot_path(provider) {
        if let Err(error) = write_atomic(&path, &snapshot) {
            crate::diagnose::log_error("statusLine snapshot not written", error);
        }
    }
    Some(render_line(provider, &snapshot))
}

/// Keep only quota figures. Everything else in the payload (session ids,
/// transcript paths, working directory, email, cost) is dropped here.
pub fn sanitize(provider: Provider, payload: &Value, now: SystemTime) -> Option<Value> {
    let observed_at = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
    match provider {
        Provider::Claude => {
            let limits = payload.get("rate_limits")?;
            let window = |name: &str| -> Value {
                let Some(w) = limits.get(name) else {
                    return Value::Null;
                };
                let used = w.get("used_percentage").and_then(Value::as_f64);
                let reset = w.get("resets_at").and_then(Value::as_i64);
                match used.filter(|u| u.is_finite()) {
                    Some(used) => json!({
                        "used_percentage": used.clamp(0.0, 100.0),
                        "resets_at": reset,
                    }),
                    None => Value::Null,
                }
            };
            let five_hour = window("five_hour");
            let seven_day = window("seven_day");
            if five_hour.is_null() && seven_day.is_null() {
                return None;
            }
            Some(json!({
                "v": SNAPSHOT_VERSION,
                "provider": "claude",
                "observed_at": observed_at,
                "five_hour": five_hour,
                "seven_day": seven_day,
            }))
        }
        Provider::Antigravity => {
            let quota = payload.get("quota")?.as_object()?;
            let mut buckets: Vec<Value> = quota
                .iter()
                .filter(|(id, _)| is_safe_bucket_id(id))
                .filter_map(|(id, bucket)| {
                    if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
                        return None;
                    }
                    let fraction = bucket
                        .get("remaining_fraction")
                        .and_then(Value::as_f64)
                        .filter(|f| f.is_finite())?;
                    let reset = bucket
                        .get("reset_time")
                        .and_then(Value::as_str)
                        .filter(|r| r.len() <= 40)
                        .map(str::to_string);
                    Some(json!({
                        "id": id,
                        "remaining_fraction": fraction.clamp(0.0, 1.0),
                        "reset_time": reset,
                    }))
                })
                .collect();
            if buckets.is_empty() {
                return None;
            }
            buckets.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
            // An account fingerprint (never the address itself) lets the
            // monitor ignore a payload from a different signed-in account.
            let account = payload
                .get("email")
                .and_then(Value::as_str)
                .filter(|e| !e.is_empty())
                .map(account_fingerprint);
            Some(json!({
                "v": SNAPSHOT_VERSION,
                "provider": "antigravity",
                "observed_at": observed_at,
                "account": account,
                "buckets": buckets,
            }))
        }
    }
}

fn is_safe_bucket_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn account_fingerprint(account: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(b"codex-usage-monitor\0statusline-account-v1\0");
    digest.update(account.trim().to_ascii_lowercase().as_bytes());
    format!("{:x}", digest.finalize())
}

fn write_atomic(path: &std::path::Path, value: &Value) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no parent"))?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("snapshot"),
        std::process::id()
    ));
    std::fs::write(&tmp, serde_json::to_vec(value)?)?;
    // Replace in one step so the monitor never reads a half-written file.
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(error)
        }
    }
}

fn render_line(provider: Provider, snapshot: &Value) -> String {
    match provider {
        Provider::Claude => {
            let part = |label: &str, key: &str| {
                snapshot[key]["used_percentage"]
                    .as_f64()
                    .map(|u| format!("{label} {:.0}%", u))
            };
            [part("5h", "five_hour"), part("7d", "seven_day")]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ")
        }
        Provider::Antigravity => {
            let summary = antigravity_summary_from_snapshot(snapshot);
            let mut parts = Vec::new();
            if let Some(group) = summary["groups"].as_array().and_then(|groups| {
                groups
                    .iter()
                    .find(|g| g["displayName"] == "Gemini Models")
                    .or_else(|| groups.first())
            }) {
                for bucket in group["buckets"].as_array().into_iter().flatten() {
                    let id = bucket["bucketId"].as_str().unwrap_or("");
                    let label = if id.ends_with("5h") { "5h" } else { "7d" };
                    if let Some(fraction) = bucket["remainingFraction"].as_f64() {
                        parts.push(format!("{label} {:.0}% left", fraction * 100.0));
                    }
                }
            }
            parts.join(" · ")
        }
    }
}

fn read_snapshot(provider: Provider) -> Option<(Value, SystemTime)> {
    let path = snapshot_path(provider)?;
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() > 256 * 1024 {
        return None;
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    if value["v"].as_u64() != Some(SNAPSHOT_VERSION) {
        return None;
    }
    let observed = UNIX_EPOCH + Duration::from_secs(value["observed_at"].as_u64()?);
    if observed > SystemTime::now() + MAX_FUTURE_SKEW {
        return None;
    }
    Some((value, observed))
}

/// The latest Claude Code statusLine reading and when it was observed.
pub fn read_claude() -> Option<(UsageData, SystemTime)> {
    let (value, observed) = read_snapshot(Provider::Claude)?;
    claude_usage_from_snapshot(&value).map(|data| (data, observed))
}

fn claude_usage_from_snapshot(value: &Value) -> Option<UsageData> {
    let section = |key: &str| -> UsageSection {
        let w = &value[key];
        match w["used_percentage"].as_f64() {
            Some(used) => UsageSection {
                percentage: used,
                resets_at: w["resets_at"]
                    .as_i64()
                    .and_then(|s| u64::try_from(s).ok())
                    .map(|s| UNIX_EPOCH + Duration::from_secs(s)),
                available: true,
            },
            None => UsageSection::default(),
        }
    };
    let data = UsageData {
        session: section("five_hour"),
        weekly: section("seven_day"),
        ..Default::default()
    };
    (data.session.available || data.weekly.available).then_some(data)
}

/// The latest Antigravity statusLine reading, converted to the quota summary
/// shape Antigravity's own services use (`groups[].buckets[]`), plus the
/// account fingerprint when the payload had one.
pub fn read_antigravity_summary() -> Option<(Value, SystemTime, Option<String>)> {
    let (value, observed) = read_snapshot(Provider::Antigravity)?;
    let account = value["account"].as_str().map(str::to_string);
    Some((antigravity_summary_from_snapshot(&value), observed, account))
}

/// Group `gemini-5h` / `gemini-weekly` style bucket ids by their prefix.
fn antigravity_summary_from_snapshot(value: &Value) -> Value {
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for bucket in value["buckets"].as_array().into_iter().flatten() {
        let Some(id) = bucket["id"].as_str() else {
            continue;
        };
        let key = group_key(id);
        let entry = json!({
            "bucketId": id,
            "remainingFraction": bucket["remaining_fraction"],
            "resetTime": bucket["reset_time"],
        });
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, buckets)) => buckets.push(entry),
            None => groups.push((key, vec![entry])),
        }
    }
    json!({
        "groups": groups
            .into_iter()
            .map(|(key, buckets)| json!({
                "displayName": group_display_name(&key),
                "buckets": buckets,
            }))
            .collect::<Vec<_>>()
    })
}

fn group_key(id: &str) -> String {
    let lower = id.to_ascii_lowercase();
    for suffix in [
        "-5h",
        "_5h",
        "-weekly",
        "_weekly",
        "-7d",
        "_7d",
        "-five-hour",
        "-week",
    ] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    lower
}

fn group_display_name(key: &str) -> String {
    match key {
        "gemini" => "Gemini Models".to_string(),
        "3p" => "Claude and GPT models".to_string(),
        k if k.starts_with("gemini-argon") => "Gemini 4 Argon".to_string(),
        k => k.to_string(),
    }
}

fn print_config() {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "codex-usage.exe".to_string());
    let exe_json =
        serde_json::to_string(&format!("\"{exe}\" --statusline claude")).unwrap_or_default();
    let agy_json =
        serde_json::to_string(&format!("\"{exe}\" --statusline antigravity")).unwrap_or_default();
    let wsl_exe = windows_to_wsl_path(&exe);
    let wsl_dir = snapshot_dir()
        .map(|d| windows_to_wsl_path(&d.display().to_string()))
        .unwrap_or_default();
    println!(
        r#"Claude Code (Windows) - add to %USERPROFILE%\.claude\settings.json:
  "statusLine": {{ "type": "command", "command": {exe_json} }}

Claude Code (WSL) - add to ~/.claude/settings.json inside the distro:
  "statusLine": {{ "type": "command", "command": "sh ~/.claude/statusline-wsl.sh" }}
  and copy scripts/statusline-wsl.sh there with:
    CODEX_USAGE_EXE="{wsl_exe}"
    CODEX_USAGE_DIR="{wsl_dir}"

Antigravity CLI - add to ~/.gemini/antigravity-cli/settings.json:
  "statusLine": {{ "type": "command", "command": {agy_json} }}

The status line runs locally and sends no request; only quota figures are kept."#
    );
}

fn windows_to_wsl_path(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        format!("/mnt/{drive}{}", path[2..].replace('\\', "/"))
    } else {
        path.replace('\\', "/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_payload_keeps_only_quota_figures() {
        let payload = json!({
            "session_id": "abc", "transcript_path": "C:/x", "cwd": "C:/y",
            "cost": {"total_cost_usd": 1.0},
            "rate_limits": {
                "five_hour": {"used_percentage": 23.5, "resets_at": 1738425600},
                "seven_day": {"used_percentage": 41.2, "resets_at": 1738857600},
                "spend_limit": {"used_percentage": 62.8, "used_usd": 314.12}
            }
        });
        let now = UNIX_EPOCH + Duration::from_secs(1_738_420_000);
        let snapshot = sanitize(Provider::Claude, &payload, now).unwrap();
        let text = snapshot.to_string();
        for leaked in ["abc", "C:/x", "C:/y", "total_cost", "spend_limit", "314"] {
            assert!(!text.contains(leaked), "{leaked} leaked");
        }
        let data = claude_usage_from_snapshot(&snapshot).unwrap();
        assert_eq!(data.session.percentage, 23.5);
        assert_eq!(
            data.weekly.resets_at,
            Some(UNIX_EPOCH + Duration::from_secs(1738857600))
        );
        assert_eq!(render_line(Provider::Claude, &snapshot), "5h 24% · 7d 41%");
    }

    #[test]
    fn claude_payload_without_rate_limits_is_not_a_reading() {
        let now = SystemTime::now();
        assert!(sanitize(Provider::Claude, &json!({"model": {}}), now).is_none());
        let partial = sanitize(
            Provider::Claude,
            &json!({"rate_limits": {"seven_day": {"used_percentage": 5, "resets_at": 1}}}),
            now,
        )
        .unwrap();
        let data = claude_usage_from_snapshot(&partial).unwrap();
        assert!(!data.session.available);
        assert!(data.weekly.available);
    }

    #[test]
    fn antigravity_payload_drops_email_and_groups_buckets() {
        let payload = json!({
            "email": "someone@example.com",
            "transcript_path": "/home/x",
            "quota": {
                "gemini-weekly": {"remaining_fraction": 0.9378, "reset_time": "2026-07-06T07:50:32Z", "reset_in_seconds": 1},
                "gemini-5h": {"remaining_fraction": 0.5, "reset_time": "2026-07-01T07:50:32Z"},
                "3p-5h": {"remaining_fraction": 1.0},
                "bad id with spaces": {"remaining_fraction": 0.1},
                "off-weekly": {"remaining_fraction": 0.1, "disabled": true}
            }
        });
        let snapshot = sanitize(Provider::Antigravity, &payload, SystemTime::now()).unwrap();
        let text = snapshot.to_string();
        assert!(!text.contains("someone"));
        assert!(!text.contains("/home/x"));
        assert!(!text.contains("bad id"));
        assert!(!text.contains("off-weekly"));
        assert_eq!(snapshot["account"].as_str().unwrap().len(), 64);
        let summary = antigravity_summary_from_snapshot(&snapshot);
        let groups = summary["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert!(groups
            .iter()
            .any(|g| g["displayName"] == "Gemini Models"
                && g["buckets"].as_array().unwrap().len() == 2));
        assert!(groups
            .iter()
            .any(|g| g["displayName"] == "Claude and GPT models"));
    }

    #[test]
    fn wsl_paths_are_translated() {
        assert_eq!(
            windows_to_wsl_path(r"C:\Users\me\AppData\Roaming\CodexUsage\statusline"),
            "/mnt/c/Users/me/AppData/Roaming/CodexUsage/statusline"
        );
    }
}
