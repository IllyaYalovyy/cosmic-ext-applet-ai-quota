//! The Claude Code provider: the `cachedUsageUtilization`
//! object in `~/.claude.json` is the only parse surface; the proven
//! token-free `claude -p /usage --output-format json` spawn only refreshes
//! it, behind the G1 zero-cost tripwire.
//!
//! Fetches run on the applet's Tokio executor.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::io::AsyncReadExt;

use crate::source::MAX_PROVIDER_OUTPUT_BYTES;

/// Failure taxonomy shared by both providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderError {
    /// The client was never run here (cache absent) or is not on `PATH`.
    NotInstalled,
    /// The client exists but is signed out, API-key-only, or has no usable
    /// quota data.
    NotAuthenticated,
    /// Schema drift or an unreadable file: never coerced, never guessed.
    Unparseable,
    /// Codex process/protocol failure (transient; backoff handles it).
    ReadFailed,
}

/// One rate-limit window: percent used (clamped 0–100) and the epoch-ms
/// reset time when the source reported one.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageWindow {
    pub percent: f64,
    pub resets_at: Option<i64>,
}

/// A per-model weekly window (`weekly_scoped`), named by its display name.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelWindow {
    pub model: String,
    pub window: UsageWindow,
}

/// Share of account-wide weekly usage attributed to a product surface.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct WeeklyContribution {
    pub display_name: String,
    pub percent: f64,
}

/// Model consumption and allowance, both relative to the account weekly limit.
#[derive(Debug, Clone, PartialEq)]
pub struct WeeklyShare {
    pub model: String,
    pub used: f64,
    pub allowance: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClaudeDetails {
    pub extra_usage_enabled: Option<bool>,
    pub weekly_breakdown: Vec<WeeklyContribution>,
    pub weekly_shares: Vec<WeeklyShare>,
}

/// The Claude display contract. Error snapshots carry only
/// `fetched_at` (the attempt time) and `error`.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeSnapshot {
    pub fetched_at: i64,
    pub session: Option<UsageWindow>,
    pub week: Option<UsageWindow>,
    pub week_model: Vec<ModelWindow>,
    pub details: ClaudeDetails,
    pub error: Option<ProviderError>,
}

impl ClaudeSnapshot {
    pub fn failed(now: i64, error: ProviderError) -> Self {
        Self {
            fetched_at: now,
            session: None,
            week: None,
            week_model: Vec::new(),
            details: ClaudeDetails::default(),
            error: Some(error),
        }
    }

    pub fn is_error(&self) -> bool {
        self.error.is_some()
    }
}

#[derive(Deserialize)]
struct Root {
    #[serde(rename = "cachedUsageUtilization")]
    cached: Option<Value>,
}

fn parse_percent(value: Option<&Value>) -> Option<f64> {
    let number = value?.as_f64()?;
    number.is_finite().then(|| number.clamp(0.0, 100.0))
}

/// Strict ISO 8601 with an explicit offset — the only reset-time format the
/// cache has ever carried. Anything else is drift, not something to hand to
/// a lenient parser.
fn parse_resets_at(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|t| t.timestamp_millis())
}

/// Parse the raw `~/.claude.json` bytes. `now` is used as `fetched_at` only
/// for error snapshots, which have no honest source timestamp.
pub fn parse_snapshot(raw: &[u8], now: i64) -> ClaudeSnapshot {
    let unparseable = ClaudeSnapshot::failed(now, ProviderError::Unparseable);
    let Ok(root) = serde_json::from_slice::<Root>(raw) else {
        return unparseable;
    };
    // Absent/null cache in an otherwise well-formed file is the signed-out
    // or API-key-only state, not a parse failure.
    let cache = match root.cached {
        None | Some(Value::Null) => {
            return ClaudeSnapshot::failed(now, ProviderError::NotAuthenticated);
        }
        Some(Value::Object(cache)) => cache,
        Some(_) => return unparseable,
    };
    let fetched_at = match cache.get("fetchedAtMs").and_then(Value::as_i64) {
        Some(ms) if ms > 0 => ms,
        _ => return unparseable,
    };
    let Some(limits) = cache
        .get("utilization")
        .and_then(Value::as_object)
        .and_then(|u| u.get("limits"))
        .and_then(Value::as_array)
    else {
        return unparseable;
    };

    let mut snapshot = ClaudeSnapshot {
        fetched_at,
        session: None,
        week: None,
        week_model: Vec::new(),
        details: parse_details(&cache),
        error: None,
    };
    for limit in limits {
        let Some(limit) = limit.as_object() else {
            return unparseable;
        };
        let Some(kind) = limit.get("kind").and_then(Value::as_str) else {
            return unparseable;
        };
        // Unknown kinds are skipped without validation so future CLI window
        // types cannot break parsing.
        if !matches!(kind, "session" | "weekly_all" | "weekly_scoped") {
            continue;
        }
        let percent = limit
            .get("percent_precise")
            .and_then(metadata_percent)
            .or_else(|| parse_percent(limit.get("percent")));
        let Some(percent) = percent else {
            return unparseable;
        };
        let resets_at = match limit.get("resets_at") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => match parse_resets_at(text) {
                Some(ms) => Some(ms),
                None => return unparseable,
            },
            Some(_) => return unparseable,
        };
        let window = UsageWindow { percent, resets_at };
        match kind {
            "session" => {
                snapshot.session.get_or_insert(window);
            }
            "weekly_all" => {
                snapshot.week.get_or_insert(window);
            }
            _ => {
                let model = limit
                    .get("scope")
                    .and_then(Value::as_object)
                    .and_then(|s| s.get("model"))
                    .and_then(Value::as_object)
                    .and_then(|m| m.get("display_name"))
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty());
                let Some(model) = model else {
                    return unparseable;
                };
                snapshot.week_model.push(ModelWindow {
                    model: model.to_owned(),
                    window,
                });
            }
        }
    }
    snapshot
}

fn metadata_percent(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .filter(|n| n.is_finite() && (0.0..=100.0).contains(n))
}

fn parse_details(cache: &Map<String, Value>) -> ClaudeDetails {
    let usage = &cache["utilization"];
    let weekly_breakdown = usage["seven_day_breakdown"]["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let entry: WeeklyContribution = serde_json::from_value(row.clone()).ok()?;
            (!entry.display_name.trim().is_empty() && metadata_percent(&row["percent"]).is_some())
                .then_some(entry)
        })
        .collect();
    let weekly_shares = usage["weekly_scoped_shares"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|share| {
            let index = usize::try_from(share["limit_index"].as_u64()?).ok()?;
            let limit = usage["limits"].as_array()?.get(index)?;
            if limit["kind"] != "weekly_scoped" {
                return None;
            }
            let model = limit["scope"]["model"]["display_name"].as_str()?;
            if model.trim().is_empty() {
                return None;
            }
            Some(WeeklyShare {
                model: model.to_owned(),
                used: metadata_percent(&share["used_percent_of_weekly"])?,
                allowance: metadata_percent(&share["allowance_percent_of_weekly"])?,
            })
        })
        .collect();
    ClaudeDetails {
        extra_usage_enabled: usage["spend"]["enabled"]
            .as_bool()
            .or_else(|| usage["extra_usage"]["is_enabled"].as_bool()),
        weekly_breakdown,
        weekly_shares,
    }
}

// ---------------------------------------------------------------------------
// IO: file read and the injectable refresh spawn
// ---------------------------------------------------------------------------

/// Refresh outcomes beyond the parser's taxonomy: `RefreshFailed` covers the
/// transient spawn failures backoff handles; `ModelInvoked` is the
/// fail-closed G1 tripwire — a structurally valid CLI envelope on which the
/// zero-cost invariants cannot be asserted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshError {
    NotInstalled,
    RefreshFailed,
    ModelInvoked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshFailure {
    pub error: RefreshError,
    pub reason: Option<&'static str>,
    pub command: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    pub file_path: PathBuf,
    pub refresh_argv: Vec<String>,
    pub refresh_timeout: Duration,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            file_path: dirs::home_dir().unwrap_or_default().join(".claude.json"),
            refresh_argv: ["claude", "-p", "/usage", "--output-format", "json"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            // Far above the observed ~300 ms envelope runs, below the poll tick.
            refresh_timeout: Duration::from_secs(30),
        }
    }
}

/// The panel's `PATH` is a session manager's, not a login shell's, so a
/// user-level `claude`/`codex` install may be invisible to a bare lookup.
/// Resolve each `PATH` dir first, then `~/.local/bin` and `~/bin`. A hit is
/// an executable regular file.
pub fn resolve_cli(name: &str, path_env: Option<&str>, home: Option<&Path>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let mut dirs: Vec<PathBuf> = path_env
        .unwrap_or("")
        .split(':')
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Some(home) = home {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join("bin"));
    }
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

pub fn resolve_cli_default(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").ok();
    resolve_cli(name, path.as_deref(), dirs::home_dir().as_deref())
}

/// Read + parse in one step: always resolves to a snapshot (error snapshots
/// included), so a fetch can never panic or throw into the caller.
pub async fn fetch_snapshot(path: &Path, now: i64) -> ClaudeSnapshot {
    match tokio::fs::read(path).await {
        Ok(bytes) => parse_snapshot(&bytes, now),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ClaudeSnapshot::failed(now, ProviderError::NotInstalled)
        }
        Err(_) => ClaudeSnapshot::failed(now, ProviderError::Unparseable),
    }
}

fn is_zero(value: Option<&Value>) -> bool {
    value.and_then(Value::as_f64) == Some(0.0)
}

/// Zero-cost tripwire: the envelope must positively
/// assert zero model involvement; wrong-typed or missing counters fail too.
fn asserts_zero_cost(envelope: &Map<String, Value>) -> bool {
    if !is_zero(envelope.get("num_turns"))
        || !is_zero(envelope.get("duration_api_ms"))
        || !is_zero(envelope.get("total_cost_usd"))
    {
        return false;
    }
    match envelope.get("modelUsage").and_then(Value::as_object) {
        Some(usage) if usage.is_empty() => {}
        _ => return false,
    }
    let Some(usage) = envelope.get("usage").and_then(Value::as_object) else {
        return false;
    };
    [
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .all(|key| is_zero(usage.get(*key)))
}

/// The CLI's stdout is a health signal only — never a data source. Non-JSON
/// output is transient breakage for backoff; a real envelope failing the
/// zero-cost assertion is the tripwire.
pub fn classify_envelope(stdout: &[u8]) -> Result<(), (RefreshError, Option<&'static str>)> {
    let Ok(Value::Object(envelope)) = serde_json::from_slice::<Value>(stdout) else {
        return Err((RefreshError::RefreshFailed, Some("bad-envelope")));
    };
    if !asserts_zero_cost(&envelope) {
        return Err((RefreshError::ModelInvoked, None));
    }
    if envelope.get("is_error") != Some(&Value::Bool(false)) {
        return Err((RefreshError::RefreshFailed, Some("cli-error")));
    }
    Ok(())
}

/// Spawn the refresh command and report its health; nothing from the spawn
/// is parsed into usage data. A hang is killed at the timeout and reaped.
pub async fn refresh_cache(config: &ClaudeConfig) -> Result<(), RefreshFailure> {
    let mut argv = config.refresh_argv.clone();
    let Some(program) = argv.first().cloned() else {
        return Err(RefreshFailure {
            error: RefreshError::RefreshFailed,
            reason: Some("empty-argv"),
            command: None,
        });
    };
    let command = if program.contains('/') {
        PathBuf::from(&program)
    } else {
        match resolve_cli_default(&program) {
            Some(resolved) => resolved,
            None => {
                return Err(RefreshFailure {
                    error: RefreshError::NotInstalled,
                    reason: None,
                    command: Some(PathBuf::from(program)),
                });
            }
        }
    };
    argv.remove(0);
    let failure = |error, reason| RefreshFailure {
        error,
        reason,
        command: Some(command.clone()),
    };

    let mut process = tokio::process::Command::new(&command);
    process
        .args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(failure(RefreshError::NotInstalled, None));
        }
        Err(_) => return Err(failure(RefreshError::RefreshFailed, Some("spawn-failed"))),
    };
    let exchange = async {
        let Some(stdout) = child.stdout.take() else {
            return Err(failure(RefreshError::RefreshFailed, Some("no-pipes")));
        };
        let mut bytes = Vec::new();
        stdout
            .take(MAX_PROVIDER_OUTPUT_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| failure(RefreshError::RefreshFailed, Some("read-failed")))?;
        if bytes.len() as u64 > MAX_PROVIDER_OUTPUT_BYTES {
            return Err(failure(
                RefreshError::RefreshFailed,
                Some("output-too-large"),
            ));
        }
        let status = child
            .wait()
            .await
            .map_err(|_| failure(RefreshError::RefreshFailed, Some("wait-failed")))?;
        let verdict = classify_envelope(&bytes);
        // A failed CLI can still report model use: never hide that behind its exit status.
        if let Err((RefreshError::ModelInvoked, reason)) = verdict {
            return Err(failure(RefreshError::ModelInvoked, reason));
        }
        if !status.success() {
            return Err(failure(RefreshError::RefreshFailed, Some("nonzero-exit")));
        }
        verdict.map_err(|(error, reason)| failure(error, reason))
    };
    let result = match tokio::time::timeout(config.refresh_timeout, exchange).await {
        Ok(result) => result,
        Err(_) => Err(failure(RefreshError::RefreshFailed, Some("timeout"))),
    };
    // Explicitly reap on every exit path, including timeout and output overflow.
    let _ = child.kill().await;
    result
}

// ---------------------------------------------------------------------------
// Policy: when to spawn
// ---------------------------------------------------------------------------

/// #19 polite give-up: consecutive refresh spawns that still leave the file
/// read in error before auto-spawning suspends (manual re-arms).
pub const MAX_INEFFECTIVE_REFRESHES: u32 = 3;

pub struct ClaudeSource {
    config: ClaudeConfig,
    last_attempt_at: Option<i64>,
    /// The G1 tripwire latch, shared with the applet so a settings change
    /// re-arms (or disables) the path without locking the source.
    refresh_disabled: Arc<AtomicBool>,
    ineffective_refreshes: u32,
    last_refresh_failed: bool,
    last_warned: Option<String>,
}

impl ClaudeSource {
    pub fn new(config: ClaudeConfig, refresh_disabled: Arc<AtomicBool>) -> Self {
        Self {
            config,
            last_attempt_at: None,
            refresh_disabled,
            ineffective_refreshes: 0,
            last_refresh_failed: false,
            last_warned: None,
        }
    }

    /// Whether the most recent refresh spawn failed (#16). Old data alone is
    /// not evidence: the CLI throttles rewrites of its cache.
    pub fn last_refresh_failed(&self) -> bool {
        self.last_refresh_failed
    }

    /// Whether the G1 tripwire has fired and the CLI refresh path is off.
    /// `false` only ever arrives from the applet mirroring an explicit user
    /// action; nothing in this module clears the latch.
    pub fn refresh_disabled(&self) -> bool {
        self.refresh_disabled.load(Ordering::Relaxed)
    }

    pub async fn fetch(&mut self, now: i64, manual: bool, refresh_after_ms: i64) -> ClaudeSnapshot {
        if manual {
            self.ineffective_refreshes = 0;
        }
        let snapshot = fetch_snapshot(&self.config.file_path, now).await;
        if !self.wants_refresh(&snapshot, now, manual, refresh_after_ms) {
            return snapshot;
        }
        self.last_attempt_at = Some(now);
        match refresh_cache(&self.config).await {
            Ok(()) => {
                self.last_refresh_failed = false;
                self.last_warned = None;
            }
            Err(failure) => {
                self.last_refresh_failed = true;
                self.report_failure(&failure);
            }
        }
        // Re-read regardless of the verdict: only the file says what the
        // data now is.
        let refreshed = fetch_snapshot(&self.config.file_path, now).await;
        self.count_refresh_effect(&refreshed);
        refreshed
    }

    fn wants_refresh(
        &self,
        snapshot: &ClaudeSnapshot,
        now: i64,
        manual: bool,
        refresh_after_ms: i64,
    ) -> bool {
        if self.refresh_disabled() {
            return false;
        }
        if manual {
            return true;
        }
        if self
            .last_attempt_at
            .is_some_and(|at| now.saturating_sub(at) < refresh_after_ms)
        {
            return false;
        }
        if snapshot.is_error() {
            return self.ineffective_refreshes < MAX_INEFFECTIVE_REFRESHES;
        }
        now.saturating_sub(snapshot.fetched_at) >= refresh_after_ms
    }

    fn count_refresh_effect(&mut self, snapshot: &ClaudeSnapshot) {
        if !snapshot.is_error() {
            self.ineffective_refreshes = 0;
            return;
        }
        self.ineffective_refreshes += 1;
        if self.ineffective_refreshes == MAX_INEFFECTIVE_REFRESHES {
            eprintln!(
                "ai-quota: refresh path suspended after {MAX_INEFFECTIVE_REFRESHES} \
                 ineffective attempts; manual refresh re-arms"
            );
        }
    }

    /// Raw causes go to the log, never to the UI. Repeats are logged once.
    fn report_failure(&mut self, failure: &RefreshFailure) {
        if failure.error == RefreshError::ModelInvoked {
            self.refresh_disabled.store(true, Ordering::Relaxed);
            eprintln!(
                "ai-quota: refresh envelope could not prove zero model cost; \
                 permanently disabling the CLI refresh path"
            );
            return;
        }
        let key = format!("{:?}:{}", failure.error, failure.reason.unwrap_or(""));
        if self.last_warned.as_deref() == Some(key.as_str()) {
            return;
        }
        self.last_warned = Some(key);
        eprintln!(
            "ai-quota: cache refresh failed: {:?}{}{}",
            failure.error,
            failure
                .reason
                .map(|r| format!(" ({r})"))
                .unwrap_or_default(),
            failure
                .command
                .as_ref()
                .map(|c| format!("; command: {}", c.display()))
                .unwrap_or_default(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATEST: &str = include_str!("../tests/fixtures/claude-2.1.340-usage.json");

    #[test]
    fn latest_precise_usage_overrides_rounded_percentages() {
        let snapshot = parse_snapshot(LATEST.as_bytes(), 0);
        assert!(!snapshot.is_error());
        assert_eq!(snapshot.session.unwrap().percent, 17.3);
        assert_eq!(snapshot.week.unwrap().percent, 58.2);
        assert_eq!(snapshot.week_model[0].window.percent, 99.96);
        assert_eq!(
            snapshot.week_model[0].window.resets_at,
            Some(
                chrono::DateTime::parse_from_rfc3339("2030-01-02T17:40:00+00:00")
                    .unwrap()
                    .timestamp_millis()
            )
        );
    }

    #[test]
    fn invalid_optional_precision_falls_back_to_legacy_percent() {
        let mut raw: Value = serde_json::from_str(LATEST).unwrap();
        for invalid in [
            Value::Null,
            serde_json::json!("17.3"),
            serde_json::json!(-0.1),
            serde_json::json!(100.1),
            serde_json::json!(true),
        ] {
            raw["cachedUsageUtilization"]["utilization"]["limits"][0]["percent_precise"] = invalid;
            let snapshot = parse_snapshot(&serde_json::to_vec(&raw).unwrap(), 0);
            assert_eq!(snapshot.session.unwrap().percent, 18.0);
        }
        raw["cachedUsageUtilization"]["utilization"]["limits"][0]
            .as_object_mut()
            .unwrap()
            .remove("percent_precise");
        assert_eq!(
            parse_snapshot(&serde_json::to_vec(&raw).unwrap(), 0)
                .session
                .unwrap()
                .percent,
            18.0
        );
    }

    #[test]
    fn latest_usage_envelope_still_proves_zero_model_involvement() {
        let envelope: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/claude-2.1.340-usage-envelope.json"
        ))
        .unwrap();
        assert!(asserts_zero_cost(envelope.as_object().unwrap()));
    }

    const CURRENT: &str = include_str!("../tests/fixtures/claude-2.1.330-usage.json");

    #[test]
    fn current_usage_details_keep_weekly_share_units_and_model_mapping() {
        let snapshot = parse_snapshot(CURRENT.as_bytes(), 0);
        assert!(!snapshot.is_error());
        assert_eq!(snapshot.details.extra_usage_enabled, Some(false));
        assert_eq!(
            snapshot.details.weekly_breakdown[0].display_name,
            "Claude Code"
        );
        assert_eq!(snapshot.details.weekly_breakdown[0].percent, 70.0);
        assert_eq!(
            snapshot.details.weekly_shares,
            vec![WeeklyShare {
                model: "Fable".into(),
                used: 12.0,
                allowance: 50.0,
            }]
        );
        assert_eq!(snapshot.week_model[0].window.percent, 24.0);
    }

    #[test]
    fn malformed_optional_details_do_not_discard_valid_quotas() {
        let mut raw: Value = serde_json::from_str(CURRENT).unwrap();
        let usage = &mut raw["cachedUsageUtilization"]["utilization"];
        usage["weekly_scoped_shares"] = serde_json::json!([
            {"limit_index": 0, "used_percent_of_weekly": 12, "allowance_percent_of_weekly": 50},
            {"limit_index": 999, "used_percent_of_weekly": 12, "allowance_percent_of_weekly": 50},
            {"limit_index": 2, "used_percent_of_weekly": -1, "allowance_percent_of_weekly": 50}
        ]);
        usage["seven_day_breakdown"]["rows"] = serde_json::json!([
            {"display_name": "Broken", "percent": "70"},
            {"display_name": "", "percent": 20},
            {"display_name": "Chats", "percent": 20}
        ]);
        let snapshot = parse_snapshot(&serde_json::to_vec(&raw).unwrap(), 0);
        assert!(!snapshot.is_error());
        assert_eq!(snapshot.session.unwrap().percent, 26.0);
        assert!(snapshot.details.weekly_shares.is_empty());
        assert_eq!(snapshot.details.weekly_breakdown.len(), 1);
        assert_eq!(snapshot.details.weekly_breakdown[0].display_name, "Chats");
    }

    const CACHE: &str = include_str!("../tests/fixtures/cached-usage-utilization.json");
    const ENVELOPE: &str = include_str!("../tests/fixtures/claude-p-usage-result.json");
    const SIGNED_OUT: &str = include_str!("../tests/fixtures/claude-p-usage-signed-out.json");

    fn wrapped(cache: &str) -> Vec<u8> {
        format!(r#"{{"numStartups": 3, "cachedUsageUtilization": {cache}}}"#).into_bytes()
    }

    #[test]
    fn parses_the_real_capture() {
        let snapshot = parse_snapshot(&wrapped(CACHE), 1);
        assert_eq!(snapshot.error, None);
        assert_eq!(snapshot.fetched_at, 1784959900803);
        let session = snapshot.session.as_ref().unwrap();
        assert_eq!(session.percent, 27.0);
        assert_eq!(session.resets_at, Some(1784975999696));
        let week = snapshot.week.as_ref().unwrap();
        assert_eq!(week.percent, 34.0);
        assert_eq!(snapshot.week_model.len(), 1);
        assert_eq!(snapshot.week_model[0].model, "Fable");
        assert_eq!(snapshot.week_model[0].window.percent, 17.0);
    }

    #[test]
    fn absent_or_null_cache_is_not_authenticated() {
        let snapshot = parse_snapshot(br#"{"numStartups": 1}"#, 5);
        assert_eq!(snapshot.error, Some(ProviderError::NotAuthenticated));
        assert_eq!(snapshot.fetched_at, 5);
        let snapshot = parse_snapshot(br#"{"cachedUsageUtilization": null}"#, 5);
        assert_eq!(snapshot.error, Some(ProviderError::NotAuthenticated));
    }

    #[test]
    fn drift_is_unparseable_never_coerced() {
        for raw in [
            &b"not json"[..],
            br#"[]"#,
            br#"{"cachedUsageUtilization": 3}"#,
            br#"{"cachedUsageUtilization": {"fetchedAtMs": "1", "utilization": {"limits": []}}}"#,
            br#"{"cachedUsageUtilization": {"fetchedAtMs": 1, "utilization": {}}}"#,
            br#"{"cachedUsageUtilization": {"fetchedAtMs": 1, "utilization": {"limits": [{"kind": "session", "percent": "27"}]}}}"#,
            br#"{"cachedUsageUtilization": {"fetchedAtMs": 1, "utilization": {"limits": [{"kind": "session", "percent": 1, "resets_at": "Jul 25, 3:39am"}]}}}"#,
            br#"{"cachedUsageUtilization": {"fetchedAtMs": 1, "utilization": {"limits": [{"kind": "weekly_scoped", "percent": 1, "scope": {"model": {}}}]}}}"#,
        ] {
            let snapshot = parse_snapshot(raw, 9);
            assert_eq!(
                snapshot.error,
                Some(ProviderError::Unparseable),
                "{}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[test]
    fn unknown_kinds_and_missing_resets_are_tolerated() {
        let snapshot = parse_snapshot(
            br#"{"cachedUsageUtilization": {"fetchedAtMs": 10, "utilization": {"limits": [
                {"kind": "future_window", "percent": "whatever"},
                {"kind": "session", "percent": 140, "resets_at": null},
                {"kind": "session", "percent": 5}
            ]}}}"#,
            1,
        );
        assert_eq!(snapshot.error, None);
        assert_eq!(
            snapshot.session,
            Some(UsageWindow {
                percent: 100.0,
                resets_at: None
            })
        );
        assert_eq!(snapshot.week, None);
    }

    #[test]
    fn real_envelope_passes_the_tripwire_and_mutations_trip_it() {
        assert_eq!(classify_envelope(ENVELOPE.as_bytes()), Ok(()));
        assert_eq!(classify_envelope(SIGNED_OUT.as_bytes()), Ok(()));
        let mut envelope: Value = serde_json::from_str(ENVELOPE).unwrap();
        envelope["total_cost_usd"] = Value::from(0.01);
        assert_eq!(
            classify_envelope(envelope.to_string().as_bytes()),
            Err((RefreshError::ModelInvoked, None))
        );
        let mut envelope: Value = serde_json::from_str(ENVELOPE).unwrap();
        envelope["modelUsage"] = serde_json::json!({"claude": {"inputTokens": 1}});
        assert_eq!(
            classify_envelope(envelope.to_string().as_bytes()),
            Err((RefreshError::ModelInvoked, None))
        );
        let mut envelope: Value = serde_json::from_str(ENVELOPE).unwrap();
        envelope["usage"]["output_tokens"] = Value::from("0");
        assert_eq!(
            classify_envelope(envelope.to_string().as_bytes()),
            Err((RefreshError::ModelInvoked, None))
        );
        let mut envelope: Value = serde_json::from_str(ENVELOPE).unwrap();
        envelope["is_error"] = Value::Bool(true);
        assert_eq!(
            classify_envelope(envelope.to_string().as_bytes()),
            Err((RefreshError::RefreshFailed, Some("cli-error")))
        );
        assert_eq!(
            classify_envelope(b"garbage"),
            Err((RefreshError::RefreshFailed, Some("bad-envelope")))
        );
    }

    #[test]
    fn resolves_executables_on_path_and_user_bins() {
        let dir = std::env::temp_dir().join(format!("ai-quota-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("home").join(".local").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("claude");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        assert_eq!(
            resolve_cli("claude", Some("/nonexistent"), Some(&dir.join("home"))),
            None
        );
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            resolve_cli("claude", Some("/nonexistent"), Some(&dir.join("home"))),
            Some(exe.clone())
        );
        assert_eq!(
            resolve_cli("claude", Some(&format!(":{}", bin.display())), None),
            Some(exe)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn source_serves_the_file_and_gates_spawns() {
        let dir = std::env::temp_dir().join(format!("ai-quota-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("claude.json");
        std::fs::write(&file, wrapped(CACHE)).unwrap();
        let config = ClaudeConfig {
            file_path: file.clone(),
            refresh_argv: vec!["/bin/false".into()],
            refresh_timeout: Duration::from_secs(2),
        };
        let mut source = ClaudeSource::new(config.clone(), Arc::new(AtomicBool::new(false)));
        // Fresh cache: no spawn, last_refresh_failed untouched.
        let snapshot = source.fetch(1784959900803 + 1_000, false, 60_000).await;
        assert_eq!(snapshot.error, None);
        assert!(!source.last_refresh_failed());
        // Stale cache: the spawn runs (and fails), the file is still served.
        let snapshot = source
            .fetch(1784959900803 + 10 * 60_000, false, 60_000)
            .await;
        assert_eq!(snapshot.error, None);
        assert!(source.last_refresh_failed());
        // Disabled path: never spawns even when manual.
        let mut disabled = ClaudeSource::new(config, Arc::new(AtomicBool::new(true)));
        let snapshot = disabled
            .fetch(1784959900803 + 10 * 60_000, true, 60_000)
            .await;
        assert_eq!(snapshot.error, None);
        assert!(!disabled.last_refresh_failed());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn nonzero_exit_does_not_hide_a_model_cost_envelope() {
        let mut payload: Value = serde_json::from_str(ENVELOPE).unwrap();
        payload["total_cost_usd"] = serde_json::json!(1);
        assert_eq!(
            classify_envelope(payload.to_string().as_bytes())
                .unwrap_err()
                .0,
            RefreshError::ModelInvoked
        );
        let config = ClaudeConfig {
            file_path: PathBuf::from("/nonexistent/unused-cache"),
            refresh_argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '%s' \"$1\"; exit 7".into(),
                "fake".into(),
                payload.to_string(),
            ],
            refresh_timeout: Duration::from_secs(5),
        };
        let failure = refresh_cache(&config).await.unwrap_err();
        assert_eq!(failure.error, RefreshError::ModelInvoked);
        let disabled = Arc::new(AtomicBool::new(false));
        let mut source = ClaudeSource::new(config, Arc::clone(&disabled));
        source.fetch(1, true, 60_000).await;
        assert!(disabled.load(Ordering::Relaxed));
    }
    #[tokio::test]
    async fn oversized_and_timed_out_refreshes_are_killed_and_reaped() {
        use crate::test_support::{TestDir, assert_reaped, fake_cli};
        let dir = TestDir::new();
        for (mode, reason) in [("oversized", "output-too-large"), ("hang", "timeout")] {
            let record = dir.join(mode);
            let config = ClaudeConfig {
                file_path: dir.join("unused"),
                refresh_argv: fake_cli(mode, &record),
                refresh_timeout: Duration::from_secs(2),
            };
            let failure = refresh_cache(&config).await.unwrap_err();
            assert_eq!(failure.reason, Some(reason));
            assert_reaped(&record);
        }
    }

    #[tokio::test]
    async fn failed_but_zero_cost_refresh_keeps_its_nonzero_exit_reason() {
        let mut payload: Value = serde_json::from_str(ENVELOPE).unwrap();
        payload["is_error"] = Value::Bool(true);
        let config = ClaudeConfig {
            file_path: PathBuf::from("/nonexistent/unused"),
            refresh_argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '%s' \"$1\"; exit 7".into(),
                "fake".into(),
                payload.to_string(),
            ],
            refresh_timeout: Duration::from_secs(5),
        };
        let failure = refresh_cache(&config).await.unwrap_err();
        assert_eq!(failure.error, RefreshError::RefreshFailed);
        assert_eq!(failure.reason, Some("nonzero-exit"));
    }

    #[tokio::test]
    async fn unavailable_source_stops_after_three_attempts_and_manual_rearms() {
        let mut source = ClaudeSource::new(
            ClaudeConfig {
                file_path: PathBuf::from("/nonexistent/unused-cache"),
                refresh_argv: vec!["/bin/false".into()],
                refresh_timeout: Duration::from_secs(5),
            },
            Arc::new(AtomicBool::new(false)),
        );
        for now in [0, 60_000, 120_000] {
            assert!(source.fetch(now, false, 60_000).await.is_error());
        }
        assert_eq!(source.ineffective_refreshes, 3);
        source.fetch(180_000, false, 60_000).await;
        assert_eq!(source.last_attempt_at, Some(120_000));
        source.fetch(180_001, true, 60_000).await;
        assert_eq!(source.last_attempt_at, Some(180_001));
        assert_eq!(source.ineffective_refreshes, 1);
    }
}
