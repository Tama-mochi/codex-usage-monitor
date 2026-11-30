//! Which acquisition routes may run, and how each one is doing.
//!
//! Every way of obtaining a provider's quota is a *route*. A route is enabled
//! by default only when all of these hold:
//! * it never starts a model turn, sends a prompt, or spends extra credits;
//! * it goes through the provider's own official tool or a local file that
//!   tool writes (statusLine payloads, caches, session logs);
//! * it never reads a credential to call a service directly.
//!
//! Routes that call an undocumented endpoint with a credential read by this
//! monitor, or reach a non-public local service, stay implemented but are off
//! until the owner enables them in `settings.json` (`route_policy`), i.e.
//! until their terms compliance is confirmed. Routes whose non-consumption
//! could not be verified are off for the same reason.
//!
//! Health is tracked per route: consecutive failures, an exponential backoff
//! deadline with jitter, the last error category and the last success. It is
//! memory only and never contains credentials.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::poller::PollError;

/// Owner-controlled route switches, persisted as `route_policy` in
/// `settings.json`. Defaults follow the module rules above.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutePolicy {
    // Official / local, non-consuming: on by default.
    pub claude_statusline: bool,
    pub claude_code_cache: bool,
    /// Official Claude Code CLI over its Agent SDK control protocol
    /// (`initialize` + `get_usage`, no user message, no turn).
    pub claude_cli_usage: bool,
    /// `claude auth status --json`: sign-in state for error classification.
    pub claude_cli_auth_status: bool,
    pub codex_app_server: bool,
    pub codex_session_log: bool,
    pub antigravity_statusline: bool,

    // Unverified or direct-credential routes: off until confirmed.
    /// `agy --print /usage`: headless use of `/usage` is not documented, so
    /// its non-consumption is unverified.
    pub antigravity_cli_usage: bool,
    /// `api.anthropic.com/api/oauth/usage` with the CLI's OAuth token.
    pub claude_oauth_usage_api: bool,
    /// Claude Desktop's stored sign-in (also needs the Settings menu toggle).
    pub claude_desktop_token: bool,
    /// `chatgpt.com/backend-api/wham/usage` with `auth.json`'s token.
    pub codex_backend_usage_api: bool,
    /// Antigravity's loopback language server (CSRF token from its command line).
    pub antigravity_language_server: bool,
    /// Google's Cloud Code quota service with the stored Antigravity credential.
    pub antigravity_cloudcode_api: bool,
}

impl Default for RoutePolicy {
    fn default() -> Self {
        Self {
            claude_statusline: true,
            claude_code_cache: true,
            claude_cli_usage: true,
            claude_cli_auth_status: true,
            codex_app_server: true,
            codex_session_log: true,
            antigravity_statusline: true,
            antigravity_cli_usage: false,
            claude_oauth_usage_api: false,
            claude_desktop_token: false,
            codex_backend_usage_api: false,
            antigravity_language_server: false,
            antigravity_cloudcode_api: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    ClaudeStatusLine,
    ClaudeCodeCache,
    ClaudeCliUsage,
    ClaudeCliAuthStatus,
    ClaudeOAuthApi,
    ClaudeDesktop,
    CodexAppServer,
    CodexSessionLog,
    CodexBackendApi,
    AntigravityStatusLine,
    AntigravityCli,
    AntigravityLanguageServer,
    AntigravityCloudCode,
}

pub const ROUTES: [Route; 13] = [
    Route::ClaudeStatusLine,
    Route::ClaudeCodeCache,
    Route::ClaudeCliUsage,
    Route::ClaudeCliAuthStatus,
    Route::ClaudeOAuthApi,
    Route::ClaudeDesktop,
    Route::CodexAppServer,
    Route::CodexSessionLog,
    Route::CodexBackendApi,
    Route::AntigravityStatusLine,
    Route::AntigravityCli,
    Route::AntigravityLanguageServer,
    Route::AntigravityCloudCode,
];

/// What kind of access a route performs, for diagnostics and the MCP view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    LocalFile,
    OfficialTool,
    DirectCredential,
    LoopbackService,
}

impl Access {
    pub fn name(self) -> &'static str {
        match self {
            Self::LocalFile => "local_file",
            Self::OfficialTool => "official_tool",
            Self::DirectCredential => "direct_credential",
            Self::LoopbackService => "loopback_service",
        }
    }
}

impl Route {
    fn index(self) -> usize {
        ROUTES.iter().position(|r| *r == self).unwrap_or(0)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeStatusLine => "claude_statusline",
            Self::ClaudeCodeCache => "claude_code_cache",
            Self::ClaudeCliUsage => "claude_cli_usage",
            Self::ClaudeCliAuthStatus => "claude_cli_auth_status",
            Self::ClaudeOAuthApi => "claude_oauth_usage_api",
            Self::ClaudeDesktop => "claude_desktop_token",
            Self::CodexAppServer => "codex_app_server",
            Self::CodexSessionLog => "codex_session_log",
            Self::CodexBackendApi => "codex_backend_usage_api",
            Self::AntigravityStatusLine => "antigravity_statusline",
            Self::AntigravityCli => "antigravity_cli_usage",
            Self::AntigravityLanguageServer => "antigravity_language_server",
            Self::AntigravityCloudCode => "antigravity_cloudcode_api",
        }
    }

    pub fn provider(self) -> usize {
        match self {
            Self::ClaudeStatusLine
            | Self::ClaudeCodeCache
            | Self::ClaudeCliUsage
            | Self::ClaudeCliAuthStatus
            | Self::ClaudeOAuthApi
            | Self::ClaudeDesktop => 0,
            Self::CodexAppServer | Self::CodexSessionLog | Self::CodexBackendApi => 1,
            _ => 2,
        }
    }

    pub fn access(self) -> Access {
        match self {
            Self::ClaudeStatusLine
            | Self::ClaudeCodeCache
            | Self::CodexSessionLog
            | Self::AntigravityStatusLine => Access::LocalFile,
            Self::ClaudeCliUsage
            | Self::ClaudeCliAuthStatus
            | Self::CodexAppServer
            | Self::AntigravityCli => Access::OfficialTool,
            Self::ClaudeOAuthApi
            | Self::ClaudeDesktop
            | Self::CodexBackendApi
            | Self::AntigravityCloudCode => Access::DirectCredential,
            Self::AntigravityLanguageServer => Access::LoopbackService,
        }
    }

    /// Whether the policy lets this route run.
    pub fn allowed_by(self, policy: &RoutePolicy) -> bool {
        match self {
            Self::ClaudeStatusLine => policy.claude_statusline,
            Self::ClaudeCodeCache => policy.claude_code_cache,
            Self::ClaudeCliUsage => policy.claude_cli_usage,
            Self::ClaudeCliAuthStatus => policy.claude_cli_auth_status,
            Self::ClaudeOAuthApi => policy.claude_oauth_usage_api,
            Self::ClaudeDesktop => policy.claude_desktop_token,
            Self::CodexAppServer => policy.codex_app_server,
            Self::CodexSessionLog => policy.codex_session_log,
            Self::CodexBackendApi => policy.codex_backend_usage_api,
            Self::AntigravityStatusLine => policy.antigravity_statusline,
            Self::AntigravityCli => policy.antigravity_cli_usage,
            Self::AntigravityLanguageServer => policy.antigravity_language_server,
            Self::AntigravityCloudCode => policy.antigravity_cloudcode_api,
        }
    }
}

static POLICY: Mutex<Option<RoutePolicy>> = Mutex::new(None);

pub fn set_policy(policy: RoutePolicy) {
    let previous = POLICY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace(policy);
    if previous != Some(policy) {
        crate::diagnose::log(format!("route policy {}", describe_policy(&policy)));
    }
}

pub fn policy() -> RoutePolicy {
    POLICY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .unwrap_or_default()
}

fn describe_policy(policy: &RoutePolicy) -> String {
    ROUTES
        .iter()
        .map(|route| {
            format!(
                "{}={}",
                route.name(),
                if route.allowed_by(policy) {
                    "on"
                } else {
                    "off"
                }
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Debug, Default)]
struct Health {
    failures: u32,
    next_attempt: Option<Instant>,
    last_attempt: Option<SystemTime>,
    last_success: Option<SystemTime>,
    last_error: Option<&'static str>,
    /// Set for the rest of the session when a route proved unusable or
    /// unsafe (unsupported command, or any sign of a model turn).
    disabled: Option<&'static str>,
}

static HEALTH: Mutex<Vec<Health>> = Mutex::new(Vec::new());

fn with_health<T>(route: Route, f: impl FnOnce(&mut Health) -> T) -> T {
    let mut all = HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    if all.len() < ROUTES.len() {
        all.resize(ROUTES.len(), Health::default());
    }
    f(&mut all[route.index()])
}

/// Whether the route may run now: allowed by policy, not disabled for the
/// session, and past its backoff deadline.
pub fn ready(route: Route) -> bool {
    ready_at(route, &policy(), Instant::now())
}

fn ready_at(route: Route, policy: &RoutePolicy, now: Instant) -> bool {
    route.allowed_by(policy)
        && with_health(route, |h| {
            h.disabled.is_none() && h.next_attempt.is_none_or(|at| now >= at)
        })
}

pub fn allowed(route: Route) -> bool {
    route.allowed_by(&policy()) && with_health(route, |h| h.disabled.is_none())
}

pub fn record_success(route: Route) {
    let now = SystemTime::now();
    let recovered = with_health(route, |h| {
        let recovered = h.failures > 0;
        h.failures = 0;
        h.next_attempt = None;
        h.last_attempt = Some(now);
        h.last_success = Some(now);
        h.last_error = None;
        recovered
    });
    if recovered {
        crate::diagnose::log(format!("route {} recovered", route.name()));
    }
}

/// Record a failure and schedule the next attempt with exponential backoff.
/// `server_delay_ms` (Retry-After) is honoured when longer.
pub fn record_failure(route: Route, error: PollError, server_delay_ms: Option<u32>) {
    let now = Instant::now();
    let (failures, delay) = with_health(route, |h| {
        h.failures = h.failures.saturating_add(1);
        h.last_attempt = Some(SystemTime::now());
        h.last_error = Some(error.category());
        let mut delay = backoff_delay(error, h.failures, jitter_seed(route, h.failures));
        if let Some(server) = server_delay_ms {
            delay = delay.max(Duration::from_millis(u64::from(server)));
        }
        h.next_attempt = Some(now + delay);
        (h.failures, delay)
    });
    crate::diagnose::log(format!(
        "route {} failed category={} consecutive={} next_attempt_in_s={}",
        route.name(),
        error.category(),
        failures,
        delay.as_secs()
    ));
}

/// Take a route out of service for the rest of this session.
pub fn disable(route: Route, reason: &'static str) {
    with_health(route, |h| {
        h.disabled = Some(reason);
        h.last_error = Some(reason);
    });
    crate::diagnose::log(format!(
        "route {} disabled for this session reason={reason}",
        route.name()
    ));
}

/// Credentials changed (a new sign-in): forget auth backoff so the next
/// tick tries again immediately instead of waiting out the old episode.
pub fn credentials_changed(provider: usize) {
    let mut all = HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    for (index, route) in ROUTES.iter().enumerate() {
        if route.provider() != provider {
            continue;
        }
        if let Some(h) = all.get_mut(index) {
            if matches!(h.last_error, Some("auth_required" | "token_expired")) {
                h.next_attempt = None;
                h.failures = 0;
            }
        }
    }
}

fn base_delay(error: PollError) -> Duration {
    match error {
        PollError::NetworkUnavailable => Duration::from_secs(15),
        PollError::ServerError => Duration::from_secs(30),
        PollError::RateLimited => Duration::from_secs(120),
        PollError::AuthRequired | PollError::TokenExpired => Duration::from_secs(60),
        PollError::NoCredentials => Duration::from_secs(300),
        PollError::RequestFailed | PollError::Unavailable => Duration::from_secs(120),
    }
}

fn max_delay(error: PollError) -> Duration {
    match error {
        PollError::AuthRequired | PollError::TokenExpired | PollError::NoCredentials => {
            Duration::from_secs(60 * 60)
        }
        PollError::RequestFailed | PollError::Unavailable => Duration::from_secs(6 * 60 * 60),
        _ => Duration::from_secs(30 * 60),
    }
}

/// `base * 2^(failures-1)`, capped, then spread by up to ±20 % so several
/// monitors (or providers) never retry in lockstep.
fn backoff_delay(error: PollError, failures: u32, seed: u64) -> Duration {
    let base = base_delay(error).as_millis() as u64;
    let exponent = failures.saturating_sub(1).min(16);
    let raw = base.saturating_mul(1u64 << exponent);
    let capped = raw.min(max_delay(error).as_millis() as u64);
    // seed % 401 in [0, 400] -> factor in [0.8, 1.2]
    let factor_permille = 800 + (seed % 401);
    Duration::from_millis(capped.saturating_mul(factor_permille) / 1000)
}

fn jitter_seed(route: Route, failures: u32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    route.index().hash(&mut hasher);
    failures.hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos()
        .hash(&mut hasher);
    hasher.finish()
}

/// What the widget currently shows for one provider.
#[derive(Clone, Debug)]
struct ProviderView {
    source: &'static str,
    observed_at: Option<SystemTime>,
    error: Option<&'static str>,
}

static PROVIDER_VIEWS: Mutex<[Option<ProviderView>; 3]> = Mutex::new([None, None, None]);

/// Record what is displayed for `provider` after each poll or restore.
pub fn record_provider_view(
    provider: usize,
    source: &'static str,
    observed_at: Option<SystemTime>,
    error: Option<PollError>,
) {
    if let Some(slot) = PROVIDER_VIEWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(provider)
    {
        *slot = Some(ProviderView {
            source,
            observed_at,
            error: error.map(PollError::category),
        });
    }
}

fn provider_views() -> [Option<ProviderView>; 3] {
    PROVIDER_VIEWS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Human-readable status for the "Data source status" dialog.
pub fn status_text(enabled: [bool; 3]) -> String {
    let now = SystemTime::now();
    let instant = Instant::now();
    let policy = policy();
    let mut lines = Vec::new();
    for (id, view) in provider_views().iter().enumerate() {
        if !enabled[id] {
            continue;
        }
        let name = crate::poller::provider_name(id);
        match view {
            None => lines.push(format!("{name}: no reading yet")),
            Some(view) => {
                let age = view
                    .observed_at
                    .and_then(|at| now.duration_since(at).ok())
                    .map(format_age)
                    .unwrap_or_else(|| "unknown".to_string());
                let updated = view
                    .observed_at
                    .and_then(crate::native_interop::system_time_to_local)
                    .map(|t| {
                        format!(
                            "{:04}-{:02}-{:02} {:02}:{:02}",
                            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute
                        )
                    })
                    .unwrap_or_else(|| "-".to_string());
                lines.push(format!(
                    "{name}: source={} updated={updated} ({age} ago){}{}",
                    view.source,
                    if view.observed_at.is_some()
                        && (view.error.is_some() || view.source == "restored_snapshot")
                    {
                        " [stale]"
                    } else {
                        ""
                    },
                    view.error
                        .map(|e| format!(" last_error={e}"))
                        .unwrap_or_default()
                ));
            }
        }
        for route in ROUTES.iter().filter(|r| r.provider() == id) {
            let on = route.allowed_by(&policy);
            let detail = with_health(*route, |h| {
                if let Some(reason) = h.disabled {
                    format!("disabled ({reason})")
                } else if !on {
                    "off by policy".to_string()
                } else if let Some(error) = h.last_error {
                    let retry = h
                        .next_attempt
                        .map(|at| at.saturating_duration_since(instant))
                        .filter(|d| !d.is_zero())
                        .map(|d| format!(", retry in {}", format_age(d)))
                        .unwrap_or_default();
                    format!("failing: {error} x{}{retry}", h.failures)
                } else if h.last_success.is_some() {
                    "ok".to_string()
                } else {
                    "idle".to_string()
                }
            });
            lines.push(format!(
                "    {} [{}]: {detail}",
                route.name(),
                route.access().name()
            ));
        }
    }
    if lines.is_empty() {
        lines.push("No service is enabled.".to_string());
    }
    lines.join("\n")
}

fn format_age(d: Duration) -> String {
    let s = d.as_secs();
    if s < 120 {
        format!("{s}s")
    } else if s < 2 * 3600 {
        format!("{}m", s / 60)
    } else if s < 2 * 86400 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86400)
    }
}

/// Status of every route, for diagnostics and the read-only MCP view.
/// Contains no credentials, account identifiers or paths.
pub fn status_json() -> serde_json::Value {
    let policy = policy();
    let now = Instant::now();
    let unix = |t: Option<SystemTime>| {
        t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
    };
    let routes: Vec<_> = ROUTES
        .iter()
        .map(|route| {
            with_health(*route, |h| {
                serde_json::json!({
                    "route": route.name(),
                    "provider": crate::poller::provider_name(route.provider()),
                    "access": route.access().name(),
                    "enabled": route.allowed_by(&policy),
                    "disabled_reason": h.disabled,
                    "consecutive_failures": h.failures,
                    "last_error": h.last_error,
                    "last_attempt": unix(h.last_attempt),
                    "last_success": unix(h.last_success),
                    "next_attempt_in_seconds": h.next_attempt
                        .map(|at| at.saturating_duration_since(now).as_secs()),
                })
            })
        })
        .collect();
    let providers: Vec<_> = provider_views()
        .iter()
        .enumerate()
        .map(|(id, view)| {
            let view = view.as_ref();
            serde_json::json!({
                "provider": crate::poller::provider_name(id),
                "data_source": view.map(|v| v.source),
                "updated_at": unix(view.and_then(|v| v.observed_at)),
                "last_error": view.and_then(|v| v.error),
                "stale": view.is_some_and(|v| v.error.is_some() || v.source == "restored_snapshot"),
            })
        })
        .collect();
    serde_json::json!({ "providers": providers, "routes": routes })
}

// ---------------------------------------------------------------------------
// Single-flight for anything that may make an official tool renew a sign-in.

static IN_FLIGHT: [AtomicBool; 3] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];
static LAST_RUN: Mutex<[Option<Instant>; 3]> = Mutex::new([None, None, None]);

struct InFlight(usize);

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT[self.0].store(false, Ordering::Release);
    }
}

/// Run `f` only if no other refresh-capable call for `provider` is running in
/// this process *or* another monitor process, and the previous one finished
/// at least `min_spacing` ago. Returns `None` when skipped, so callers fall
/// back to the last known value instead of racing an official tool's own
/// token rotation.
pub fn single_flight<T>(
    provider: usize,
    min_spacing: Duration,
    f: impl FnOnce() -> T,
) -> Option<T> {
    let provider = provider.min(2);
    if IN_FLIGHT[provider]
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        crate::diagnose::log(format!(
            "{} refresh-capable call already running; skipped",
            crate::poller::provider_name(provider)
        ));
        return None;
    }
    let _guard = InFlight(provider);
    {
        let last = LAST_RUN.lock().unwrap_or_else(|e| e.into_inner());
        if last[provider].is_some_and(|at| at.elapsed() < min_spacing) {
            return None;
        }
    }
    let _process_lock = match NamedLock::try_acquire(provider) {
        Some(lock) => lock,
        None => {
            crate::diagnose::log(format!(
                "{} refresh-capable call held by another monitor process; skipped",
                crate::poller::provider_name(provider)
            ));
            return None;
        }
    };
    let result = f();
    LAST_RUN.lock().unwrap_or_else(|e| e.into_inner())[provider] = Some(Instant::now());
    Some(result)
}

/// A per-user named mutex shared by monitor instances and probe runs.
struct NamedLock(windows::Win32::Foundation::HANDLE);

impl NamedLock {
    fn try_acquire(provider: usize) -> Option<Self> {
        use windows::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let name = crate::native_interop::wide_str(&format!(
            "Local\\CodexUsage-RefreshLock-{}",
            crate::poller::provider_name(provider)
        ));
        unsafe {
            let handle =
                CreateMutexW(None, false, windows::core::PCWSTR::from_raw(name.as_ptr())).ok()?;
            let wait = WaitForSingleObject(handle, 0);
            if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                Some(Self(handle))
            } else {
                let _ = CloseHandle(handle);
                None
            }
        }
    }
}

impl Drop for NamedLock {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::ReleaseMutex;
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_enable_only_official_non_consuming_routes() {
        let policy = RoutePolicy::default();
        for route in ROUTES {
            let on = route.allowed_by(&policy);
            match route.access() {
                Access::DirectCredential | Access::LoopbackService => {
                    assert!(!on, "{} must be off by default", route.name())
                }
                _ => {}
            }
        }
        assert!(!Route::AntigravityCli.allowed_by(&policy));
        assert!(Route::ClaudeCliUsage.allowed_by(&policy));
        assert!(Route::CodexAppServer.allowed_by(&policy));
    }

    #[test]
    fn older_settings_without_the_field_get_safe_defaults() {
        let policy: RoutePolicy = serde_json::from_str("{}").unwrap();
        assert_eq!(policy, RoutePolicy::default());
        let policy: RoutePolicy =
            serde_json::from_str(r#"{"codex_backend_usage_api":true}"#).unwrap();
        assert!(policy.codex_backend_usage_api);
        assert!(policy.codex_app_server);
    }

    #[test]
    fn backoff_grows_exponentially_with_bounded_jitter_and_cap() {
        let d1 = backoff_delay(PollError::ServerError, 1, 200);
        let d2 = backoff_delay(PollError::ServerError, 2, 200);
        let d3 = backoff_delay(PollError::ServerError, 3, 200);
        assert_eq!(d1, Duration::from_secs(30));
        assert_eq!(d2, Duration::from_secs(60));
        assert_eq!(d3, Duration::from_secs(120));
        let capped = backoff_delay(PollError::ServerError, 30, 400);
        assert_eq!(capped, Duration::from_secs(30 * 60 * 12 / 10));
        let low = backoff_delay(PollError::NetworkUnavailable, 1, 0);
        let high = backoff_delay(PollError::NetworkUnavailable, 1, 400);
        assert_eq!(low, Duration::from_secs(12));
        assert_eq!(high, Duration::from_secs(18));
    }

    #[test]
    fn readiness_respects_policy_and_backoff() {
        let policy = RoutePolicy::default();
        let now = Instant::now();
        assert!(!ready_at(Route::CodexBackendApi, &policy, now));
        with_health(Route::CodexSessionLog, |h| {
            h.next_attempt = Some(now + Duration::from_secs(60))
        });
        assert!(!ready_at(Route::CodexSessionLog, &policy, now));
        assert!(ready_at(
            Route::CodexSessionLog,
            &policy,
            now + Duration::from_secs(61)
        ));
        with_health(Route::CodexSessionLog, |h| h.next_attempt = None);
    }
}
