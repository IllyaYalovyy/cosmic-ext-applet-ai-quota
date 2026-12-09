//! The Codex provider: a short-lived `codex app-server` is asked
//! the documented read-only `account/rateLimits/read` method. No thread,
//! turn, auth mutation, credit, or reset method is ever sent.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::source::MAX_PROVIDER_OUTPUT_BYTES;

use crate::claude::{ProviderError, resolve_cli_default};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    Primary,
    Secondary,
}

/// One Codex quota window inside a bucket (`limit_id`).
#[derive(Debug, Clone, PartialEq)]
pub struct CodexWindow {
    pub limit_id: String,
    pub limit_name: Option<String>,
    pub slot: Slot,
    pub percent: f64,
    pub duration_mins: Option<f64>,
    pub resets_at: Option<i64>,
    pub reached_type: Option<String>,
}

/// The authoritative `ordinaryUsageAllowed` field. `Absent` keeps
/// compatibility with older servers; an explicit `null` is `Unknown`, which
/// renders unavailable rather than guessing from percentages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Absent,
    Unknown,
    Allowed,
    Denied,
}

#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditBalance {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CodexDetails {
    pub plan_type: Option<String>,
    pub credits: Option<CreditBalance>,
    pub spend_control_reached: bool,
    pub reset_credit_expires_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodexSnapshot {
    pub fetched_at: i64,
    pub main_limit_id: Option<String>,
    pub access: Access,
    pub reset_credits_available: Option<u64>,
    pub details: CodexDetails,
    pub windows: Vec<CodexWindow>,
    pub error: Option<ProviderError>,
    /// Journal-only detail for `ReadFailed`.
    pub reason: Option<&'static str>,
}

impl CodexSnapshot {
    pub fn failed(now: i64, error: ProviderError, reason: Option<&'static str>) -> Self {
        Self {
            fetched_at: now,
            main_limit_id: None,
            access: Access::Absent,
            reset_credits_available: None,
            details: CodexDetails::default(),
            windows: Vec::new(),
            error: Some(error),
            reason,
        }
    }

    pub fn is_error(&self) -> bool {
        self.error.is_some()
    }
}

struct Bucket {
    limit_id: String,
    limit_name: Option<String>,
    reached_type: Option<String>,
    windows: Vec<CodexWindow>,
}

fn optional_positive_number(value: Option<&Value>) -> Result<Option<f64>, ()> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(n) if n.is_finite() && n > 0.0 => Ok(Some(n)),
            _ => Err(()),
        },
    }
}

fn optional_nonempty_string(value: Option<&Value>) -> Result<Option<String>, ()> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(_) => Err(()),
    }
}

fn parse_window(value: &Value, bucket: &Bucket, slot: Slot) -> Option<CodexWindow> {
    let value = value.as_object()?;
    let used = value.get("usedPercent")?.as_f64()?;
    if !used.is_finite() {
        return None;
    }
    let duration_mins = optional_positive_number(value.get("windowDurationMins")).ok()?;
    let resets_at = optional_positive_number(value.get("resetsAt")).ok()?;
    Some(CodexWindow {
        limit_id: bucket.limit_id.clone(),
        limit_name: bucket.limit_name.clone(),
        slot,
        percent: used.clamp(0.0, 100.0),
        duration_mins,
        // App Server timestamps are Unix seconds; the display contract uses ms.
        resets_at: resets_at.map(|s| (s * 1000.0).round() as i64),
        reached_type: bucket.reached_type.clone(),
    })
}

fn parse_bucket(value: &Value, fallback_id: &str) -> Option<Bucket> {
    let value = value.as_object()?;
    let limit_id = match value.get("limitId") {
        None | Some(Value::Null) => fallback_id.to_owned(),
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        Some(_) => return None,
    };
    let limit_name = optional_nonempty_string(value.get("limitName")).ok()?;
    let reached_type = optional_nonempty_string(value.get("rateLimitReachedType")).ok()?;
    let mut bucket = Bucket {
        limit_id,
        limit_name,
        reached_type,
        windows: Vec::new(),
    };
    for (key, slot) in [("primary", Slot::Primary), ("secondary", Slot::Secondary)] {
        match value.get(key) {
            None | Some(Value::Null) => continue,
            Some(raw) => {
                let window = parse_window(raw, &bucket, slot)?;
                bucket.windows.push(window);
            }
        }
    }
    Some(bucket)
}

fn parse_access(result: &Map<String, Value>) -> Option<Access> {
    match result.get("ordinaryUsageAllowed") {
        None => Some(Access::Absent),
        Some(Value::Null) => Some(Access::Unknown),
        Some(Value::Bool(true)) => Some(Access::Allowed),
        Some(Value::Bool(false)) => Some(Access::Denied),
        Some(_) => None,
    }
}

fn parse_reset_credits(result: &Map<String, Value>) -> Option<Option<u64>> {
    match result.get("rateLimitResetCredits") {
        None | Some(Value::Null) => Some(None),
        Some(Value::Object(credits)) => credits
            .get("availableCount")
            .and_then(Value::as_u64)
            .map(Some),
        Some(_) => None,
    }
}

/// `result` is the value inside the matching JSON-RPC response. The
/// multi-bucket view wins when non-empty; `rateLimits` is only its
/// backward-compatible projection and displaying both would duplicate quota.
pub fn parse_codex_rate_limits(result: &Value, now: i64) -> CodexSnapshot {
    let unparseable = CodexSnapshot::failed(now, ProviderError::Unparseable, None);
    let Some(result) = result.as_object() else {
        return unparseable;
    };
    let (Some(access), Some(reset_credits)) = (parse_access(result), parse_reset_credits(result))
    else {
        return unparseable;
    };

    let entries: Vec<(String, &Value)> = match result.get("rateLimitsByLimitId") {
        Some(Value::Object(by_id)) if !by_id.is_empty() => {
            by_id.iter().map(|(k, v)| (k.clone(), v)).collect()
        }
        Some(Value::Object(_)) | None | Some(Value::Null) => match result.get("rateLimits") {
            None | Some(Value::Null) => {
                return CodexSnapshot::failed(now, ProviderError::NotAuthenticated, None);
            }
            // The protocol allows a null id on the legacy projection; it is
            // still the main Codex bucket by definition.
            Some(main) => vec![("codex".to_owned(), main)],
        },
        Some(_) => return unparseable,
    };

    let mut buckets = Vec::with_capacity(entries.len());
    for (fallback_id, raw) in entries {
        match parse_bucket(raw, &fallback_id) {
            Some(bucket) => buckets.push(bucket),
            None => return unparseable,
        }
    }

    // The backward-compatible projection identifies ordinary included usage.
    // Prefer its explicit id, then the documented `codex` id, then an
    // unlabelled bucket for older servers. Never let a named model bucket
    // become the provider-level meter merely because it arrived first.
    let explicit_main_id = match result.get("rateLimits") {
        None | Some(Value::Null) => None,
        Some(Value::Object(main)) => match main.get("limitId") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            Some(_) => return unparseable,
        },
        Some(_) => return unparseable,
    };
    let main_limit_id = explicit_main_id
        .filter(|id| buckets.iter().any(|b| &b.limit_id == id))
        .or_else(|| {
            buckets
                .iter()
                .find(|b| b.limit_id == "codex")
                .or_else(|| buckets.iter().find(|b| b.limit_name.is_none()))
                .map(|b| b.limit_id.clone())
        });

    // Keep the main bucket first, then unlabelled compatibility buckets,
    // then named model buckets (stable, like the JS sort).
    buckets.sort_by_key(|bucket| {
        if Some(bucket.limit_id.as_str()) == main_limit_id.as_deref() {
            0
        } else if bucket.limit_name.is_none() {
            1
        } else {
            2
        }
    });
    let windows: Vec<CodexWindow> = buckets.into_iter().flat_map(|b| b.windows).collect();
    if windows.is_empty() {
        return CodexSnapshot::failed(now, ProviderError::NotAuthenticated, None);
    }
    let details = parse_details(result, main_limit_id.as_deref(), now);
    CodexSnapshot {
        fetched_at: now,
        main_limit_id,
        details,
        access,
        reset_credits_available: reset_credits,
        windows,
        error: None,
        reason: None,
    }
}

fn parse_details(result: &Map<String, Value>, main_id: Option<&str>, now: i64) -> CodexDetails {
    let main = main_id
        .and_then(|id| result.get("rateLimitsByLimitId")?.get(id))
        .or_else(|| result.get("rateLimits"));
    let mut details = CodexDetails::default();
    if let Some(main) = main {
        details.plan_type = main["planType"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        details.credits = serde_json::from_value(main["credits"].clone()).ok();
        if let Some(credits) = &mut details.credits {
            credits.balance = credits
                .balance
                .take()
                .filter(|s| s.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0));
        }
        details.spend_control_reached = main["spendControlReached"].as_bool() == Some(true);
    }
    details.reset_credit_expires_at = result
        .get("rateLimitResetCredits")
        .and_then(|v| v.get("credits"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|credit| credit["status"] == "available")
        .filter_map(|credit| credit["expiresAt"].as_i64()?.checked_mul(1000))
        .filter(|expires| *expires > now)
        .min();
    details
}

// ---------------------------------------------------------------------------
// IO: the App Server read
// ---------------------------------------------------------------------------

const REQUEST_ID: u64 = 2;

#[derive(Debug, Clone)]
pub struct CodexConfig {
    pub app_server_argv: Vec<String>,
    pub timeout: Duration,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            app_server_argv: vec!["codex".into(), "app-server".into()],
            timeout: Duration::from_secs(15),
        }
    }
}

fn request_text() -> String {
    let messages = [
        serde_json::json!({
            "method": "initialize",
            "id": 0,
            "params": {"clientInfo": {
                "name": "ai-quota",
                "title": "AI Quota",
                "version": env!("CARGO_PKG_VERSION"),
            }},
        }),
        serde_json::json!({"method": "initialized", "params": {}}),
        serde_json::json!({"method": "account/rateLimits/read", "id": REQUEST_ID}),
    ];
    let mut text = String::new();
    for message in messages {
        text.push_str(&message.to_string());
        text.push('\n');
    }
    text
}

/// Always resolves to a Codex snapshot. Notifications and initialization
/// responses are skipped until the matching quota reply; any malformed
/// protocol line fails closed instead of guessing at usage.
pub async fn fetch_codex_snapshot(config: &CodexConfig, now: i64) -> CodexSnapshot {
    let mut argv = config.app_server_argv.clone();
    let Some(program) = argv.first().cloned() else {
        return CodexSnapshot::failed(now, ProviderError::ReadFailed, Some("empty-argv"));
    };
    let command = if program.contains('/') {
        PathBuf::from(&program)
    } else {
        match resolve_cli_default(&program) {
            Some(resolved) => resolved,
            None => return CodexSnapshot::failed(now, ProviderError::NotInstalled, None),
        }
    };
    argv.remove(0);

    let mut process = tokio::process::Command::new(&command);
    process
        .args(&argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return CodexSnapshot::failed(now, ProviderError::NotInstalled, None);
        }
        Err(_) => {
            return CodexSnapshot::failed(now, ProviderError::ReadFailed, Some("spawn-failed"));
        }
    };
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill().await;
        return CodexSnapshot::failed(now, ProviderError::ReadFailed, Some("no-pipes"));
    };

    let exchange = async {
        if stdin.write_all(request_text().as_bytes()).await.is_err() {
            return CodexSnapshot::failed(now, ProviderError::ReadFailed, Some("write-failed"));
        }
        let _ = stdin.flush().await;
        let mut reader = BufReader::new(stdout.take(MAX_PROVIDER_OUTPUT_BYTES + 1));
        let mut received = 0_u64;
        loop {
            let mut line = Vec::new();
            let count = match reader.read_until(b'\n', &mut line).await {
                Ok(0) => {
                    return CodexSnapshot::failed(
                        now,
                        ProviderError::ReadFailed,
                        Some("early-eof"),
                    );
                }
                Ok(count) => count,
                Err(_) => {
                    return CodexSnapshot::failed(
                        now,
                        ProviderError::ReadFailed,
                        Some("read-failed"),
                    );
                }
            };
            received += count as u64;
            if received > MAX_PROVIDER_OUTPUT_BYTES {
                return CodexSnapshot::failed(
                    now,
                    ProviderError::ReadFailed,
                    Some("output-too-large"),
                );
            }
            let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                return CodexSnapshot::failed(now, ProviderError::ReadFailed, Some("bad-json"));
            };
            if message.get("id").and_then(Value::as_u64) != Some(REQUEST_ID) {
                continue;
            }
            if message.get("error").is_some() {
                return CodexSnapshot::failed(now, ProviderError::ReadFailed, Some("server-error"));
            }
            return match message.get("result") {
                Some(result) => parse_codex_rate_limits(result, now),
                None => CodexSnapshot::failed(now, ProviderError::ReadFailed, Some("server-error")),
            };
        }
    };
    let snapshot = match tokio::time::timeout(config.timeout, exchange).await {
        Ok(snapshot) => snapshot,
        Err(_) => CodexSnapshot::failed(now, ProviderError::ReadFailed, Some("timeout")),
    };
    // The server is only needed for the one read: stop it and reap it before
    // anyone observes the result (no lingering process, no zombie).
    drop(stdin);
    let _ = child.kill().await;
    snapshot
}

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

pub const MAX_CODEX_INEFFECTIVE_REFRESHES: u32 = 3;

pub struct CodexSource {
    config: CodexConfig,
    last_attempt_at: Option<i64>,
    last_good: Option<CodexSnapshot>,
    last_failure: Option<CodexSnapshot>,
    last_warned: Option<String>,
    ineffective_refreshes: u32,
    last_refresh_failed: bool,
}

impl CodexSource {
    pub fn new(config: CodexConfig) -> Self {
        Self {
            config,
            last_attempt_at: None,
            last_good: None,
            last_failure: None,
            last_warned: None,
            ineffective_refreshes: 0,
            last_refresh_failed: false,
        }
    }

    pub fn last_refresh_failed(&self) -> bool {
        self.last_refresh_failed
    }

    /// Query the App Server at the configured cadence, retain the last
    /// successful snapshot across transient failures, and stop repeated
    /// process attempts after three initial failures (manual re-arms).
    pub async fn fetch(&mut self, now: i64, manual: bool, refresh_after_ms: i64) -> CodexSnapshot {
        if manual {
            self.ineffective_refreshes = 0;
        }
        if !self.wants_refresh(now, manual, refresh_after_ms) {
            return self
                .last_good
                .clone()
                .or_else(|| self.last_failure.clone())
                .unwrap_or_else(|| CodexSnapshot::failed(now, ProviderError::ReadFailed, None));
        }
        self.last_attempt_at = Some(now);
        self.apply(fetch_codex_snapshot(&self.config, now).await)
    }

    /// Fold a fetch result into the policy state; split from `fetch` so the
    /// policy is testable without a real App Server.
    fn apply(&mut self, snapshot: CodexSnapshot) -> CodexSnapshot {
        if !snapshot.is_error() {
            self.last_good = Some(snapshot.clone());
            self.last_failure = None;
            self.last_warned = None;
            self.ineffective_refreshes = 0;
            self.last_refresh_failed = false;
            return snapshot;
        }
        self.last_failure = Some(snapshot.clone());
        self.last_refresh_failed = true;
        self.report_failure(&snapshot);
        if let Some(good) = &self.last_good {
            return good.clone();
        }
        self.ineffective_refreshes += 1;
        if self.ineffective_refreshes == MAX_CODEX_INEFFECTIVE_REFRESHES {
            eprintln!(
                "ai-quota: Codex usage reads suspended after \
                 {MAX_CODEX_INEFFECTIVE_REFRESHES} failed attempts; manual refresh re-arms"
            );
        }
        snapshot
    }

    fn wants_refresh(&self, now: i64, manual: bool, refresh_after_ms: i64) -> bool {
        if manual {
            return true;
        }
        if self
            .last_attempt_at
            .is_some_and(|at| now.saturating_sub(at) < refresh_after_ms)
        {
            return false;
        }
        match &self.last_good {
            None => self.ineffective_refreshes < MAX_CODEX_INEFFECTIVE_REFRESHES,
            Some(good) => now.saturating_sub(good.fetched_at) >= refresh_after_ms,
        }
    }

    fn report_failure(&mut self, snapshot: &CodexSnapshot) {
        let key = format!("{:?}:{}", snapshot.error, snapshot.reason.unwrap_or(""));
        if self.last_warned.as_deref() == Some(key.as_str()) {
            return;
        }
        self.last_warned = Some(key.clone());
        eprintln!("ai-quota: Codex usage read failed ({key})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_codex_limits_and_reset_credits_remain_compatible() {
        let raw: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/codex-0.175.0-rate-limits.json"
        ))
        .unwrap();
        let snapshot = parse_codex_rate_limits(&raw, 1_893_450_000_000);
        assert!(!snapshot.is_error());
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].percent, 62.0);
        assert_eq!(snapshot.windows[0].duration_mins, Some(10080.0));
        assert_eq!(snapshot.windows[0].resets_at, Some(1_893_600_000_000));
        assert_eq!(snapshot.reset_credits_available, Some(1));
        assert_eq!(
            snapshot.details.reset_credit_expires_at,
            Some(1_893_800_000_000)
        );
    }

    const CURRENT: &str = include_str!("../tests/fixtures/codex-0.166.0-rate-limits.json");

    #[test]
    fn current_account_metadata_preserves_credits_without_currency_assumptions() {
        let raw = serde_json::from_str(CURRENT).unwrap();
        let snapshot = parse_codex_rate_limits(&raw, 1_893_450_000_000);
        assert!(!snapshot.is_error());
        assert_eq!(snapshot.details.plan_type.as_deref(), Some("prolite"));
        let credits = snapshot.details.credits.unwrap();
        assert!(credits.has_credits);
        assert!(!credits.unlimited);
        assert_eq!(credits.balance.as_deref(), Some("12.50"));
        assert_eq!(
            snapshot.details.reset_credit_expires_at,
            Some(1_893_800_000_000)
        );
        assert_eq!(snapshot.windows[0].percent, 37.0);
    }

    #[test]
    fn reset_expiry_ignores_spent_expired_and_invalid_credits() {
        let mut raw: Value = serde_json::from_str(CURRENT).unwrap();
        raw["rateLimitResetCredits"]["credits"] = serde_json::json!([
            {"status":"available", "expiresAt": 100},
            {"status":"used", "expiresAt": 110},
            {"status":"available", "expiresAt": null},
            {"status":"available", "expiresAt": "120"},
            {"status":"available", "expiresAt": 150},
            {"status":"available", "expiresAt": 130}
        ]);
        assert_eq!(
            parse_codex_rate_limits(&raw, 100_000)
                .details
                .reset_credit_expires_at,
            Some(130_000)
        );
        assert_eq!(
            parse_codex_rate_limits(&raw, 200_000)
                .details
                .reset_credit_expires_at,
            None
        );
    }

    #[test]
    fn optional_account_drift_leaves_quotas_usable() {
        let mut raw: Value = serde_json::from_str(CURRENT).unwrap();
        let main = &mut raw["rateLimitsByLimitId"]["codex"];
        main["planType"] = serde_json::json!(5);
        main["credits"]["balance"] = serde_json::json!("NaN");
        main["spendControlReached"] = serde_json::json!(true);
        let snapshot = parse_codex_rate_limits(&raw, 0);
        assert!(!snapshot.is_error());
        assert_eq!(snapshot.details.plan_type, None);
        assert_eq!(snapshot.details.credits.unwrap().balance, None);
        assert!(snapshot.details.spend_control_reached);
    }

    const RESULT: &str = include_str!("../tests/fixtures/codex-rate-limits-result.json");
    const RESPONSE: &str = include_str!("../tests/fixtures/codex-app-server-response.json");

    #[test]
    fn parses_the_real_capture_main_bucket_first() {
        let result: Value = serde_json::from_str(RESULT).unwrap();
        let snapshot = parse_codex_rate_limits(&result, 7);
        assert_eq!(snapshot.error, None);
        assert_eq!(snapshot.fetched_at, 7);
        assert_eq!(snapshot.main_limit_id.as_deref(), Some("codex"));
        assert_eq!(snapshot.access, Access::Allowed);
        assert_eq!(snapshot.reset_credits_available, Some(2));
        let ids: Vec<(&str, Slot, f64)> = snapshot
            .windows
            .iter()
            .map(|w| (w.limit_id.as_str(), w.slot, w.percent))
            .collect();
        // The fixture map arrives model-specific first; the main bucket still
        // leads, and the Spark bucket keeps both its windows.
        assert_eq!(
            ids,
            [
                ("codex", Slot::Primary, 31.0),
                ("codex_bengalfox", Slot::Primary, 12.0),
                ("codex_bengalfox", Slot::Secondary, 18.0),
            ]
        );
        assert_eq!(snapshot.windows[0].duration_mins, Some(10080.0));
        assert_eq!(snapshot.windows[0].resets_at, Some(1786930515000));
        assert_eq!(
            snapshot.windows[1].limit_name.as_deref(),
            Some("GPT-5.3-Codex-Spark")
        );

        let envelope: Value = serde_json::from_str(RESPONSE).unwrap();
        assert_eq!(parse_codex_rate_limits(&envelope["result"], 7), snapshot);
    }

    #[test]
    fn legacy_projection_only_and_access_states() {
        let result = serde_json::json!({
            "rateLimits": {"primary": {"usedPercent": 50}},
            "ordinaryUsageAllowed": null,
        });
        let snapshot = parse_codex_rate_limits(&result, 1);
        assert_eq!(snapshot.error, None);
        assert_eq!(snapshot.main_limit_id.as_deref(), Some("codex"));
        assert_eq!(snapshot.access, Access::Unknown);
        assert_eq!(snapshot.windows.len(), 1);

        let denied = serde_json::json!({
            "rateLimits": {"limitId": "codex", "primary": {"usedPercent": 50}},
            "ordinaryUsageAllowed": false,
        });
        assert_eq!(parse_codex_rate_limits(&denied, 1).access, Access::Denied);
        assert_eq!(
            parse_codex_rate_limits(&serde_json::json!({"rateLimits": null}), 1).error,
            Some(ProviderError::NotAuthenticated)
        );
        assert_eq!(
            parse_codex_rate_limits(&serde_json::json!({}), 1).error,
            Some(ProviderError::NotAuthenticated)
        );
    }

    #[test]
    fn drift_is_unparseable() {
        for result in [
            serde_json::json!([]),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": "50"}}}),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": 5, "resetsAt": -1}}}),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": 5}}, "ordinaryUsageAllowed": "yes"}),
            serde_json::json!({"rateLimits": {"primary": {"usedPercent": 5}}, "rateLimitResetCredits": {"availableCount": -1}}),
            serde_json::json!({"rateLimitsByLimitId": [], "rateLimits": {"primary": {"usedPercent": 5}}}),
            serde_json::json!({"rateLimits": {"limitId": "", "primary": {"usedPercent": 5}}}),
        ] {
            assert_eq!(
                parse_codex_rate_limits(&result, 1).error,
                Some(ProviderError::Unparseable),
                "{result}"
            );
        }
    }

    #[test]
    fn source_retains_last_good_across_transient_failures_and_gives_up_cold() {
        let good = parse_codex_rate_limits(&serde_json::from_str(RESULT).unwrap(), 100);
        let mut source = CodexSource::new(CodexConfig::default());
        assert_eq!(source.apply(good.clone()), good);
        let failure = CodexSnapshot::failed(200, ProviderError::ReadFailed, Some("timeout"));
        assert_eq!(source.apply(failure.clone()), good);
        assert!(source.last_refresh_failed());
        // Cadence: no re-query before the interval, re-query after it.
        assert!(!source.wants_refresh(100 + 30_000, false, 60_000));
        assert!(source.wants_refresh(100 + 60_000, false, 60_000));
        assert!(source.wants_refresh(100, true, 60_000));

        let mut cold = CodexSource::new(CodexConfig::default());
        for _ in 0..MAX_CODEX_INEFFECTIVE_REFRESHES {
            assert!(cold.wants_refresh(0, false, 60_000));
            assert_eq!(cold.apply(failure.clone()), failure);
        }
        assert!(!cold.wants_refresh(0, false, 60_000));
        assert!(cold.wants_refresh(0, true, 60_000));
    }

    #[tokio::test]
    async fn missing_codex_binary_is_not_installed() {
        let config = CodexConfig {
            app_server_argv: vec!["/nonexistent/codex".into(), "app-server".into()],
            timeout: Duration::from_secs(1),
        };
        let snapshot = fetch_codex_snapshot(&config, 3).await;
        assert_eq!(snapshot.error, Some(ProviderError::NotInstalled));
        assert_eq!(snapshot.fetched_at, 3);
    }

    #[tokio::test]
    async fn fake_app_server_round_trip_and_timeout() {
        let fake = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/bin/codex-app-server"
        );
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/codex-app-server-response.json"
        );
        let config = CodexConfig {
            app_server_argv: vec![fake.into(), "emit-file".into(), fixture.into()],
            timeout: Duration::from_secs(5),
        };
        let snapshot = fetch_codex_snapshot(&config, 9).await;
        assert_eq!(snapshot.error, None, "{:?}", snapshot.reason);
        assert_eq!(snapshot.main_limit_id.as_deref(), Some("codex"));

        let garbage = CodexConfig {
            app_server_argv: vec![fake.into(), "emit-garbage".into()],
            timeout: Duration::from_secs(5),
        };
        let snapshot = fetch_codex_snapshot(&garbage, 9).await;
        assert_eq!(snapshot.error, Some(ProviderError::ReadFailed));
        assert_eq!(snapshot.reason, Some("bad-json"));

        let pid_file = std::env::temp_dir().join(format!("ai-quota-hang-{}", std::process::id()));
        let hang = CodexConfig {
            app_server_argv: vec![fake.into(), "hang".into(), pid_file.display().to_string()],
            timeout: Duration::from_millis(500),
        };
        let snapshot = fetch_codex_snapshot(&hang, 9).await;
        assert_eq!(snapshot.reason, Some("timeout"));
        // The hung fake is killed, not leaked.
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            let alive = std::path::Path::new(&format!("/proc/{}", pid.trim())).exists();
            assert!(!alive, "hung app-server {pid} still running");
        }
        let _ = std::fs::remove_file(pid_file);
    }
    #[test]
    fn model_only_buckets_never_become_the_overall_quota() {
        let result = serde_json::json!({
            "rateLimitsByLimitId": {
                "spark": {"limitId": "spark", "limitName": "Spark",
                          "primary": {"usedPercent": 100}}
            }
        });
        let snapshot = parse_codex_rate_limits(&result, 10);
        assert_eq!(snapshot.error, None);
        assert_eq!(snapshot.main_limit_id, None);
        assert_eq!(snapshot.windows.len(), 1);
        assert!(crate::model::codex_constraint(&snapshot).is_none());
        let full = crate::source::Snapshot {
            claude: crate::claude::ClaudeSnapshot::failed(10, ProviderError::NotInstalled),
            codex: snapshot,
        };
        let options = crate::model::Options::default();
        let indicator = crate::model::indicator_model(Some(&full), 10, &options);
        assert_eq!(indicator.items[1].state, crate::model::State::Unavailable);
        assert_eq!(indicator.items[1].percent, None);
        let menu = crate::model::menu_model(Some(&full), 10, &options);
        assert!(
            menu.groups
                .iter()
                .any(|group| group.title == "Codex" && !group.sections.is_empty())
        );
    }

    #[test]
    fn request_contains_only_initialization_and_quota_read() {
        let messages: Vec<Value> = request_text()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let methods: Vec<_> = messages
            .iter()
            .map(|m| m["method"].as_str().unwrap())
            .collect();
        assert_eq!(
            methods,
            ["initialize", "initialized", "account/rateLimits/read"]
        );
        assert_eq!(messages[2]["id"], REQUEST_ID);
    }
    #[tokio::test]
    async fn bounded_protocol_failures_and_cleanup() {
        use crate::test_support::{TestDir, assert_reaped, fake_cli};
        let dir = TestDir::new();
        for (mode, reason) in [
            ("oversized", "output-too-large"),
            ("hang", "timeout"),
            ("early-eof", "early-eof"),
            ("server-error", "server-error"),
            ("missing-result", "server-error"),
        ] {
            let record = dir.join(mode);
            let config = CodexConfig {
                app_server_argv: fake_cli(&format!("codex-{mode}"), &record),
                timeout: Duration::from_secs(2),
            };
            let snapshot = fetch_codex_snapshot(&config, 42).await;
            assert_eq!(snapshot.error, Some(ProviderError::ReadFailed));
            assert_eq!(snapshot.reason, Some(reason), "{mode}");
            assert_reaped(&record);
        }
    }

    #[tokio::test]
    async fn notifications_and_initialization_do_not_hide_the_quota_reply() {
        use crate::test_support::{TestDir, assert_reaped, fake_cli};
        let dir = TestDir::new();
        let record = dir.join("pid");
        let config = CodexConfig {
            app_server_argv: fake_cli("codex-quota", &record),
            timeout: Duration::from_secs(5),
        };
        assert_eq!(fetch_codex_snapshot(&config, 42).await.error, None);
        assert_reaped(&record);
    }
}
