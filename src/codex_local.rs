//! Codex usage through the official Codex app-server and Codex's own logs.
//!
//! * `account/rateLimits/read` on `codex app-server` (stdio JSON-RPC) returns
//!   the five-hour and weekly windows and credits. No thread or turn is ever
//!   started, so no model use is consumed. The app-server uses and renews its
//!   own sign-in; this monitor never touches the token on this route.
//! * `account/read {refreshToken: true}` asks Codex's own auth manager to
//!   renew the sign-in, model-free.
//! * Codex writes every rate-limit snapshot it receives into its session
//!   logs (`$CODEX_HOME/sessions/YYYY/MM/DD/rollout-*.jsonl`, `token_count`
//!   events). Reading the newest one costs nothing at all.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::diagnose;
use crate::models::UsageData;
use crate::poller::PollError;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);
const LOG_TAIL_BYTES: u64 = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppServerError {
    NotInstalled,
    Poll(PollError),
    Unsupported,
    /// Turn activity appeared; the route must not run again.
    Unsafe,
}

/// The Codex executable, found without spawning anything.
pub fn codex_executable() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path).filter(|d| d.is_absolute()) {
            candidates.push(dir.join("codex.exe"));
        }
    }
    if let Some(local) = dirs::data_local_dir() {
        candidates.push(
            local
                .join("OpenAI")
                .join("Codex")
                .join("bin")
                .join("codex.exe"),
        );
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path).filter(|d| d.is_absolute()) {
            candidates.push(dir.join("codex.cmd"));
            candidates.push(dir.join("codex.ps1"));
        }
    }
    candidates.into_iter().find(|c| c.is_file())
}

fn command_for(path: &Path, args: &[&str]) -> Command {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    let mut command = if lower.ends_with(".cmd") {
        let mut c = Command::new("cmd.exe");
        c.arg("/d").arg("/c").arg(path);
        c
    } else if lower.ends_with(".ps1") {
        let mut c = Command::new("powershell.exe");
        c.args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(path);
        c
    } else {
        Command::new(path)
    };
    command.args(args);
    command
}

struct AppServer {
    child: Child,
    stdin: Option<ChildStdin>,
    receiver: mpsc::Receiver<String>,
    next_id: u64,
}

impl AppServer {
    fn start() -> Result<Self, AppServerError> {
        let path = codex_executable().ok_or(AppServerError::NotInstalled)?;
        let mut command = command_for(&path, &["app-server"]);
        command
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().map_err(|error| {
            diagnose::log_error("unable to start Codex app-server", error);
            AppServerError::NotInstalled
        })?;
        let stdin = child.stdin.take();
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return Err(AppServerError::Poll(PollError::RequestFailed));
        };
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            stdin,
            receiver,
            next_id: 1,
        };
        let init = server.request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "codex_usage_monitor",
                    "title": "Codex Usage Monitor",
                    "version": crate::build_info::VERSION
                }
            }),
        )?;
        if init.get("error").is_some() {
            return Err(classify_rpc_error(&init["error"]));
        }
        server.notify("initialized", json!({}))?;
        Ok(server)
    }

    fn write(&mut self, value: &Value) -> Result<(), AppServerError> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or(AppServerError::Poll(PollError::RequestFailed))?;
        serde_json::to_writer(&mut *stdin, value)
            .ok()
            .and_then(|_| stdin.write_all(b"\n").ok())
            .and_then(|_| stdin.flush().ok())
            .ok_or(AppServerError::Poll(PollError::RequestFailed))
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), AppServerError> {
        self.write(&json!({"method": method, "params": params}))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, AppServerError> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(&json!({"id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let line = self
                .receiver
                .recv_timeout(remaining)
                .map_err(|error| match error {
                    mpsc::RecvTimeoutError::Timeout => AppServerError::Poll(PollError::ServerError),
                    mpsc::RecvTimeoutError::Disconnected => {
                        AppServerError::Poll(PollError::RequestFailed)
                    }
                })?;
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(method) = message["method"].as_str() {
                if is_turn_activity(method) {
                    diagnose::log(format!(
                        "Codex app-server reported turn activity method={method}; aborting"
                    ));
                    return Err(AppServerError::Unsafe);
                }
            }
            if message["id"].as_u64() == Some(id) {
                return Ok(message);
            }
        }
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        self.stdin.take();
        let started = Instant::now();
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if started.elapsed() < Duration::from_secs(2) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

/// Notifications that exist only while a thread runs a turn.
fn is_turn_activity(method: &str) -> bool {
    method.starts_with("turn/") || method.starts_with("item/") || method == "thread/started"
}

fn classify_rpc_error(error: &Value) -> AppServerError {
    if error["code"].as_i64() == Some(-32601) {
        return AppServerError::Unsupported;
    }
    let text = error["message"].as_str().unwrap_or("").to_ascii_lowercase();
    if text.contains("method not found") || text.contains("unknown variant") {
        AppServerError::Unsupported
    } else if [
        "auth",
        "login",
        "log in",
        "logged",
        "sign in",
        "signed",
        "401",
        "403",
        "token",
        "unauthorized",
    ]
    .iter()
    .any(|n| text.contains(n))
    {
        AppServerError::Poll(PollError::AuthRequired)
    } else if text.contains("429") || text.contains("rate limit") || text.contains("too many") {
        AppServerError::Poll(PollError::RateLimited)
    } else if ["network", "connect", "dns", "timed out", "timeout"]
        .iter()
        .any(|n| text.contains(n))
    {
        AppServerError::Poll(PollError::NetworkUnavailable)
    } else {
        AppServerError::Poll(PollError::ServerError)
    }
}

/// One `account/rateLimits/read`.
pub fn read_rate_limits() -> Result<UsageData, AppServerError> {
    let mut server = AppServer::start()?;
    let response = server.request("account/rateLimits/read", json!({}))?;
    if response.get("error").is_some() {
        return Err(classify_rpc_error(&response["error"]));
    }
    let limits = &response["result"]["rateLimits"];
    usage_from_app_server(limits).ok_or(AppServerError::Poll(PollError::RequestFailed))
}

/// Ask Codex's own auth manager to renew its sign-in (model-free).
pub fn refresh_auth() -> bool {
    let result = AppServer::start()
        .and_then(|mut server| server.request("account/read", json!({"refreshToken": true})));
    let ok = matches!(&result, Ok(r) if r.get("error").is_none() && r.get("result").is_some());
    diagnose::log(format!(
        "model-free Codex app-server auth refresh {}",
        if ok { "completed" } else { "failed" }
    ));
    ok
}

/// App-server camelCase windows → the usage endpoint's shape, so the same
/// window classification is used for every Codex source.
fn usage_from_app_server(limits: &Value) -> Option<UsageData> {
    let window = |w: &Value| -> Value {
        let Some(used) = w["usedPercent"].as_f64() else {
            return Value::Null;
        };
        json!({
            "used_percent": used,
            "reset_at": w["resetsAt"].as_i64(),
            "limit_window_seconds": w["windowDurationMins"].as_u64().map(|m| m * 60),
        })
    };
    let credits = &limits["credits"];
    crate::poller::codex_usage_from_value(json!({
        "rate_limit": {
            "primary_window": window(&limits["primary"]),
            "secondary_window": window(&limits["secondary"]),
        },
        "credits": if credits.is_object() {
            json!({"unlimited": credits["unlimited"], "balance": credits["balance"]})
        } else { Value::Null },
    }))
}

// ---------------------------------------------------------------------------
// Session logs

fn codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".codex")))
}

/// The newest rate-limit snapshot Codex logged, and when it was logged.
pub fn read_session_log() -> Option<(UsageData, SystemTime)> {
    let sessions = codex_home()?.join("sessions");
    let file = newest_rollout(&sessions)?;
    let modified = std::fs::metadata(&file).and_then(|m| m.modified()).ok()?;
    let text = read_tail(&file, LOG_TAIL_BYTES)?;
    let (data, at) = latest_rate_limits(&text)?;
    Some((data, at.unwrap_or(modified).min(SystemTime::now())))
}

fn sorted_child_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.reverse();
    dirs
}

/// Look only at the newest few day directories (YYYY/MM/DD), newest first.
fn newest_rollout(sessions: &Path) -> Option<PathBuf> {
    let mut days = Vec::new();
    'outer: for year in sorted_child_dirs(sessions) {
        for month in sorted_child_dirs(&year) {
            for day in sorted_child_dirs(&month) {
                days.push(day);
                if days.len() >= 3 {
                    break 'outer;
                }
            }
        }
    }
    days.iter()
        .flat_map(|day| std::fs::read_dir(day).into_iter().flatten().flatten())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        })
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .max_by_key(|(modified, _)| *modified)
        .map(|(_, p)| p)
}

fn read_tail(path: &Path, bytes: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(bytes))).ok()?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer).ok()?;
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

fn latest_rate_limits(text: &str) -> Option<(UsageData, Option<SystemTime>)> {
    text.lines().rev().find_map(|line| {
        if !line.contains("\"rate_limits\"") {
            return None;
        }
        let event: Value = serde_json::from_str(line).ok()?;
        let limits = event["payload"]
            .get("rate_limits")
            .filter(|l| l.is_object())?;
        let at = crate::poller::parse_iso8601_public(event["timestamp"].as_str());
        let data = usage_from_log(limits, at)?;
        Some((data, at))
    })
}

/// Log windows: `used_percent`, `window_minutes`, and `resets_at` (unix) or,
/// in older Codex builds, `resets_in_seconds` relative to the event.
fn usage_from_log(limits: &Value, at: Option<SystemTime>) -> Option<UsageData> {
    let base = at
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);
    let window = |w: &Value| -> Value {
        let Some(used) = w["used_percent"].as_f64() else {
            return Value::Null;
        };
        let reset = w["resets_at"]
            .as_i64()
            .or_else(|| Some(base? + w["resets_in_seconds"].as_i64()?));
        json!({
            "used_percent": used,
            "reset_at": reset,
            "limit_window_seconds": w["window_minutes"].as_u64().map(|m| m * 60),
        })
    };
    let credits = &limits["credits"];
    crate::poller::codex_usage_from_value(json!({
        "rate_limit": {
            "primary_window": window(&limits["primary"]),
            "secondary_window": window(&limits["secondary"]),
        },
        "credits": if credits.is_object() {
            json!({"unlimited": credits["unlimited"], "balance": credits["balance"]})
        } else { Value::Null },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_server_rate_limits_map_to_session_and_weekly() {
        let limits = json!({
            "limitId": "codex",
            "primary": {"usedPercent": 4, "windowDurationMins": 300, "resetsAt": 1796065918},
            "secondary": {"usedPercent": 7, "windowDurationMins": 10080, "resetsAt": 1796267209},
            "credits": {"hasCredits": false, "unlimited": false, "balance": "0"},
            "planType": "plus"
        });
        let data = usage_from_app_server(&limits).unwrap();
        assert_eq!(data.session.percentage, 4.0);
        assert_eq!(data.weekly.percentage, 7.0);
        assert_eq!(
            data.weekly.resets_at,
            Some(UNIX_EPOCH + Duration::from_secs(1796267209))
        );
        assert_eq!(
            data.credits,
            Some(crate::models::CreditBalance::Amount(0.0))
        );
    }

    #[test]
    fn session_log_uses_the_newest_snapshot_with_limits() {
        let log = concat!(
            r#"{"timestamp":"2026-11-27T10:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":1.0,"window_minutes":300,"resets_at":1795782664},"secondary":{"used_percent":2.0,"window_minutes":10080,"resets_at":1796267209}}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-27T11:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":5.0,"window_minutes":300,"resets_at":1795782664},"secondary":{"used_percent":7.0,"window_minutes":10080,"resets_at":1796267209},"credits":{"has_credits":false,"unlimited":false,"balance":"0"}}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-27T11:30:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":null}}"#,
            "\n"
        );
        let (data, at) = latest_rate_limits(log).unwrap();
        assert_eq!(data.session.percentage, 5.0);
        assert_eq!(data.weekly.percentage, 7.0);
        assert_eq!(
            at,
            crate::poller::parse_iso8601_public(Some("2026-11-27T11:00:00Z"))
        );
    }

    #[test]
    fn older_logs_with_relative_resets_are_understood() {
        let at = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let data = usage_from_log(
            &json!({"primary":{"used_percent":10.0,"window_minutes":300,"resets_in_seconds":60}}),
            Some(at),
        )
        .unwrap();
        assert_eq!(
            data.session.resets_at,
            Some(UNIX_EPOCH + Duration::from_secs(1_000_060))
        );
    }

    #[test]
    fn rpc_errors_are_classified() {
        assert_eq!(
            classify_rpc_error(&json!({"code": -32601, "message": "x"})),
            AppServerError::Unsupported
        );
        assert_eq!(
            classify_rpc_error(&json!({"code": -32000, "message": "not logged in"})),
            AppServerError::Poll(PollError::AuthRequired)
        );
        assert!(is_turn_activity("turn/started"));
        assert!(!is_turn_activity("account/rateLimits/updated"));
    }
}
