//! The official Claude Code CLI as a model-free usage and sign-in source.
//!
//! Usage comes from the CLI's Agent SDK control protocol: the CLI is started
//! in stream-json mode, receives `initialize` and `get_usage` control
//! requests, and stdin is closed. No user message is ever written, so no
//! turn can start (verified: `total_cost_usd` 0, empty `model_usage`, no
//! `result` message). The CLI uses and, when needed, renews its own sign-in;
//! this monitor never reads, sends or stores the token for this route.
//!
//! Hardening: MCP servers, settings-defined hooks, tools, Chrome and session
//! persistence are disabled for the child, and the auto-updater is off. If
//! the child ever emits anything that belongs to a turn (assistant, user,
//! result or stream events), it is killed and the route is disabled for the
//! session.
//!
//! Sign-in state comes from `claude auth status --json`; only `loggedIn` is
//! read, so emails and organisation names never leave the child's output.
//!
//! Windows installs are preferred; otherwise a WSL distro with `claude` on
//! its login PATH is used through `wsl.exe`.

use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::diagnose;
use crate::models::{UsageData, UsageSection};
use crate::poller::PollError;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(25);
const AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(20);
const TARGET_CACHE: Duration = Duration::from_secs(10 * 60);
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Flags that keep the child inert apart from answering control requests.
const SAFE_ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--strict-mcp-config",
    "--setting-sources=",
    "--tools=",
    "--no-session-persistence",
    "--no-chrome",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Windows(PathBuf),
    Wsl(String),
}

impl Target {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Windows(_) => "windows",
            Self::Wsl(_) => "wsl",
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        match self {
            Self::Windows(path) => {
                let mut command = Command::new(path);
                command.args(args);
                if let Some(dir) = path.parent() {
                    command.current_dir(dir);
                }
                command
            }
            Self::Wsl(distro) => {
                let mut command = Command::new("wsl.exe");
                // `-e` runs sh directly; `--` would re-parse the joined
                // command line in the default shell and drop "$@".
                command
                    .arg("-d")
                    .arg(distro)
                    .arg("-e")
                    .arg("sh")
                    .arg("-lc")
                    .arg(format!(
                        "{WSL_RESOLVE} || exit 127; cd \"$HOME\" && DISABLE_AUTOUPDATER=1 exec \"$c\" \"$@\""
                    ))
                    .arg("sh")
                    .args(args);
                command
            }
        }
    }
}

/// Sets `$c` to a native Linux `claude` (status 0), else fails. A Windows
/// shim reached through interop (`/mnt/...`) is ignored: the Windows install
/// is used directly instead.
const WSL_RESOLVE: &str =
    "if [ -x \"$HOME/.local/bin/claude\" ]; then c=\"$HOME/.local/bin/claude\"; \
     else c=$(command -v claude) && case \"$c\" in /mnt/*) false ;; *) true ;; esac; fi";

static TARGET: Mutex<Option<(Option<Target>, Instant)>> = Mutex::new(None);

/// Where the official CLI runs, cached for a few minutes so a poll does not
/// enumerate WSL every time.
pub fn target() -> Option<Target> {
    {
        let cached = TARGET.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((target, at)) = cached.as_ref() {
            if at.elapsed() < TARGET_CACHE {
                return target.clone();
            }
        }
    }
    let found = find_windows_cli()
        .map(Target::Windows)
        .or_else(|| find_wsl_cli().map(Target::Wsl));
    diagnose::log(format!(
        "Claude CLI target resolved kind={}",
        found.as_ref().map(Target::label).unwrap_or("none")
    ));
    *TARGET.lock().unwrap_or_else(|e| e.into_inner()) = Some((found.clone(), Instant::now()));
    found
}

fn forget_target() {
    *TARGET.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// A native `claude.exe`, found without spawning anything. An npm `.cmd`
/// shim is followed to the package's bundled executable so no `cmd.exe`
/// quoting is involved.
fn find_windows_cli() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path).filter(|d| d.is_absolute()) {
            candidates.push(dir.join("claude.exe"));
            if dir.join("claude.cmd").is_file() || dir.join("claude").is_file() {
                candidates.push(npm_bundled_exe(&dir));
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local").join("bin").join("claude.exe"));
        candidates.push(home.join(".claude").join("local").join("claude.exe"));
    }
    if let Some(appdata) = dirs::config_dir() {
        candidates.push(npm_bundled_exe(&appdata.join("npm")));
    }
    candidates.into_iter().find(|c| c.is_file())
}

fn npm_bundled_exe(shim_dir: &Path) -> PathBuf {
    shim_dir
        .join("node_modules")
        .join("@anthropic-ai")
        .join("claude-code")
        .join("bin")
        .join("claude.exe")
}

fn find_wsl_cli() -> Option<String> {
    crate::poller::wsl_distros().into_iter().find(|distro| {
        let mut command = Command::new("wsl.exe");
        command
            .arg("-d")
            .arg(distro)
            .arg("-e")
            .arg("sh")
            .arg("-lc")
            .arg(WSL_RESOLVE)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::poller::run_command_with_timeout(&mut command, Duration::from_secs(8))
            .is_some_and(|output| output.status.success())
    })
}

/// Why the CLI route did not produce usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliError {
    NotInstalled,
    Poll(PollError),
    /// The installed CLI does not support the control request.
    Unsupported,
    /// The child produced turn output; the route must not run again.
    Unsafe,
}

/// One usage reading through the control protocol.
pub fn get_usage(target: &Target) -> Result<UsageData, CliError> {
    let mut command = target.command(SAFE_ARGS);
    command
        .env("DISABLE_AUTOUPDATER", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            diagnose::log_error("unable to start the Claude CLI for usage", error);
            forget_target();
            return Err(CliError::NotInstalled);
        }
    };
    let result = run_control_session(&mut child);
    finish_child(child);
    result
}

fn run_control_session(child: &mut Child) -> Result<UsageData, CliError> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or(CliError::Poll(PollError::RequestFailed))?;
    let stdout = child
        .stdout
        .take()
        .ok_or(CliError::Poll(PollError::RequestFailed))?;
    let receiver = spawn_line_reader(stdout);

    send(
        &mut stdin,
        &json!({
            "type": "control_request",
            "request_id": "cum_init",
            "request": {"subtype": "initialize"}
        }),
    )?;
    let init = await_response(&receiver, "cum_init")?;
    if init["subtype"] != "success" {
        return Err(classify_control_error(&init));
    }
    send(
        &mut stdin,
        &json!({
            "type": "control_request",
            "request_id": "cum_usage",
            "request": {"subtype": "get_usage"}
        }),
    )?;
    let usage = await_response(&receiver, "cum_usage")?;
    drop(stdin);
    if usage["subtype"] != "success" {
        return Err(classify_control_error(&usage));
    }
    usage_from_get_usage(&usage["response"]).ok_or(CliError::Poll(PollError::Unavailable))
}

fn send(stdin: &mut std::process::ChildStdin, value: &Value) -> Result<(), CliError> {
    serde_json::to_writer(&mut *stdin, value)
        .ok()
        .and_then(|_| stdin.write_all(b"\n").ok())
        .and_then(|_| stdin.flush().ok())
        .ok_or(CliError::Poll(PollError::RequestFailed))
}

fn spawn_line_reader(stdout: std::process::ChildStdout) -> mpsc::Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if line.len() > MAX_LINE_BYTES => continue,
                Ok(_) => {
                    if sender.send(std::mem::take(&mut line)).is_err() {
                        break;
                    }
                }
            }
        }
    });
    receiver
}

/// Wait for the control response with `request_id`, watching every other
/// message for signs of a turn.
fn await_response(receiver: &mpsc::Receiver<String>, request_id: &str) -> Result<Value, CliError> {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CliError::Poll(PollError::ServerError));
        }
        let line = match receiver.recv_timeout(remaining) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(CliError::Poll(PollError::ServerError))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(CliError::Poll(PollError::RequestFailed))
            }
        };
        let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if is_turn_message(&message) {
            diagnose::log(format!(
                "Claude CLI emitted turn output type={}; aborting usage route",
                message["type"].as_str().unwrap_or("?")
            ));
            return Err(CliError::Unsafe);
        }
        if message["type"] == "control_response" && message["response"]["request_id"] == request_id
        {
            return Ok(message["response"].clone());
        }
    }
}

/// Anything that can only exist while a model turn runs.
fn is_turn_message(message: &Value) -> bool {
    matches!(
        message["type"].as_str(),
        Some("assistant" | "user" | "result" | "stream_event")
    )
}

fn classify_control_error(response: &Value) -> CliError {
    let text = response["error"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    if text.contains("unsupported control request") || text.contains("unknown") {
        CliError::Unsupported
    } else if [
        "auth", "login", "log in", "logged", "sign in", "signed", "401", "403", "oauth", "token",
    ]
    .iter()
    .any(|needle| text.contains(needle))
    {
        CliError::Poll(PollError::AuthRequired)
    } else if text.contains("429") || text.contains("rate limit") {
        CliError::Poll(PollError::RateLimited)
    } else if ["network", "econn", "enotfound", "timeout", "fetch failed"]
        .iter()
        .any(|needle| text.contains(needle))
    {
        CliError::Poll(PollError::NetworkUnavailable)
    } else {
        CliError::Poll(PollError::ServerError)
    }
}

/// `get_usage` → five-hour and weekly windows. `utilization` is 0–100 and
/// `resets_at` ISO 8601.
pub fn usage_from_get_usage(response: &Value) -> Option<UsageData> {
    let limits = response.get("rate_limits")?;
    let section = |name: &str| -> UsageSection {
        let window = &limits[name];
        match window["utilization"].as_f64().filter(|u| u.is_finite()) {
            Some(used) => UsageSection {
                percentage: used.clamp(0.0, 100.0),
                resets_at: crate::poller::parse_iso8601_public(window["resets_at"].as_str()),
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

fn finish_child(mut child: Child) {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if started.elapsed() < Duration::from_secs(4) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

/// `Some(true)` signed in, `Some(false)` signed out, `None` unknown.
pub fn signed_in(target: &Target) -> Option<bool> {
    let mut command = target.command(&["auth", "status", "--json"]);
    command
        .env("DISABLE_AUTOUPDATER", "1")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = crate::poller::run_command_with_timeout(&mut command, AUTH_STATUS_TIMEOUT)?;
    parse_auth_status(&output.stdout)
}

fn parse_auth_status(stdout: &[u8]) -> Option<bool> {
    let value: Value = serde_json::from_slice(stdout).ok()?;
    value.get("loggedIn")?.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_usage_response_maps_both_windows() {
        let response = json!({
            "session": {"total_cost_usd": 0, "model_usage": {}},
            "rate_limits_available": true,
            "rate_limits": {
                "five_hour": {"utilization": 14, "resets_at": "2026-11-30T18:20:01.006418+00:00"},
                "seven_day": {"utilization": 3, "resets_at": "2026-12-07T13:00:01.006446+00:00"},
                "seven_day_opus": null
            }
        });
        let data = usage_from_get_usage(&response).unwrap();
        assert_eq!(data.session.percentage, 14.0);
        assert_eq!(data.weekly.percentage, 3.0);
        assert!(data.session.resets_at.is_some());
    }

    #[test]
    fn api_key_accounts_without_rate_limits_are_not_a_reading() {
        assert!(usage_from_get_usage(&json!({"rate_limits_available": false})).is_none());
        assert!(usage_from_get_usage(&json!({"rate_limits": {"five_hour": null}})).is_none());
    }

    #[test]
    fn turn_messages_are_detected() {
        assert!(is_turn_message(&json!({"type":"assistant"})));
        assert!(is_turn_message(
            &json!({"type":"result","subtype":"success"})
        ));
        assert!(!is_turn_message(&json!({"type":"control_response"})));
        assert!(!is_turn_message(&json!({"type":"system","subtype":"init"})));
    }

    #[test]
    fn control_errors_are_classified() {
        let e = |text: &str| classify_control_error(&json!({"subtype":"error","error":text}));
        assert_eq!(
            e("Unsupported control request subtype: get_usage"),
            CliError::Unsupported
        );
        assert_eq!(
            e("OAuth token has expired, please run /login"),
            CliError::Poll(PollError::AuthRequired)
        );
        assert_eq!(
            e("fetch failed"),
            CliError::Poll(PollError::NetworkUnavailable)
        );
    }

    #[test]
    fn auth_status_reads_only_logged_in() {
        assert_eq!(
            parse_auth_status(br#"{"loggedIn":true,"email":"x@y"}"#),
            Some(true)
        );
        assert_eq!(parse_auth_status(br#"{"loggedIn":false}"#), Some(false));
        assert_eq!(parse_auth_status(b"not json"), None);
    }

    #[test]
    fn safe_args_never_carry_a_prompt() {
        assert!(SAFE_ARGS.contains(&"--input-format"));
        assert!(SAFE_ARGS.contains(&"--strict-mcp-config"));
        // `-p` only selects headless mode; with stream-json input no prompt
        // exists until a user message is written, and none ever is.
        assert!(!SAFE_ARGS.iter().any(|a| a.contains(' ')));
    }
}
