use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::llm_sources::{self, LlmSourcesState};
use crate::model::Provider;
use crate::provider_usage::{ProviderUsageStatus, SourceQuotaDecision};

const STATE_FILE: &str = "provider-failover.json";

const UNKNOWN_RESET_RETRY_MS: u128 = 5 * 60 * 60 * 1000;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderFailoverState {
    #[serde(default)]
    pub sources: BTreeMap<String, SourceFailoverState>,
    #[serde(skip)]
    pub load_error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceFailoverState {
    pub provider: Provider,
    pub blocked: bool,
    pub blocked_at_ms: Option<u128>,
    pub blocked_until_ms: Option<u128>,
    pub reason: String,
    pub failure_kind: FailureKind,
    pub failure_count: u64,
    pub last_usage_fetched_at: Option<u128>,
    #[serde(default)]
    pub last_usage_probe_at: Option<u128>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    QuotaExhausted,
    TransientRateLimit,
    NonQuota,
    #[default]
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureClass {
    QuotaExhausted,
    TransientRateLimit,
    NonQuota,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RouteDecision {
    Use {
        provider: Provider,
        source_id: String,
    },
    SwitchRequired {
        provider: Provider,
        source_id: String,
    },
    AllSourcesExhausted,
    NoAvailableSource,
}

#[derive(Clone, Debug)]
pub struct RouteCandidate {
    pub provider: Provider,
    pub source_id: String,
    pub is_default: bool,
    pub available: bool,
}

#[derive(Clone, Debug)]
pub struct RouteInput {
    pub preferred_provider: Provider,
    pub current_source_id: Option<String>,
    pub candidates: Vec<RouteCandidate>,
    pub normalized_order: Vec<String>,
    pub failover: ProviderFailoverState,
}

pub struct ProviderFailoverStore {
    inner: Mutex<ProviderFailoverState>,
    path: Option<PathBuf>,
}

impl ProviderFailoverStore {
    pub fn with_data_dir(data_dir: Option<PathBuf>) -> Self {
        let path = data_dir.map(|dir| dir.join(STATE_FILE));
        let inner = path
            .as_ref()
            .filter(|path| path.exists())
            .map(|path| match fs::read_to_string(path) {
                Ok(raw) => {
                    serde_json::from_str::<ProviderFailoverState>(&raw).unwrap_or_else(|err| {
                        ProviderFailoverState {
                            load_error: Some(format!("failed to parse {}: {err}", path.display())),
                            ..ProviderFailoverState::default()
                        }
                    })
                }
                Err(err) => ProviderFailoverState {
                    load_error: Some(format!("failed to read {}: {err}", path.display())),
                    ..ProviderFailoverState::default()
                },
            })
            .unwrap_or_default();
        Self {
            inner: Mutex::new(inner),
            path,
        }
    }

    fn lock(&self) -> MutexGuard<'_, ProviderFailoverState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn snapshot(&self) -> ProviderFailoverState {
        self.lock().clone()
    }

    pub fn load_error(&self) -> Option<String> {
        self.lock().load_error.clone()
    }

    pub fn block_source(
        &self,
        source_id: &str,
        provider: Provider,
        now_ms: u128,
        blocked_until_ms: Option<u128>,
        reason: &str,
        last_usage_fetched_at: Option<u128>,
    ) -> Result<(), String> {
        let mut state = self.lock();
        if let Some(error) = &state.load_error {
            return Err(format!(
                "refusing to overwrite unreadable failover state: {error}"
            ));
        }
        let failure_count = state
            .sources
            .get(source_id)
            .map(|entry| entry.failure_count.saturating_add(1))
            .unwrap_or(1);
        state.sources.insert(
            source_id.to_string(),
            SourceFailoverState {
                provider,
                blocked: true,
                blocked_at_ms: Some(now_ms),
                blocked_until_ms,
                reason: redact_sensitive_detail(reason),
                failure_kind: FailureKind::QuotaExhausted,
                failure_count,
                last_usage_fetched_at,
                last_usage_probe_at: None,
            },
        );
        self.persist(&state)
    }

    #[cfg(test)]
    pub fn unblock_source(
        &self,
        source_id: &str,
        last_usage_fetched_at: Option<u128>,
    ) -> Result<bool, String> {
        let mut state = self.lock();
        let Some(entry) = state.sources.get_mut(source_id) else {
            return Ok(false);
        };
        if !entry.blocked {
            return Ok(false);
        }
        entry.blocked = false;
        entry.blocked_until_ms = None;
        entry.reason.clear();
        entry.last_usage_fetched_at = last_usage_fetched_at;
        self.persist(&state)?;
        Ok(true)
    }

    pub fn mark_usage_probe(&self, source_id: &str, probed_at: u128) -> Result<bool, String> {
        let mut state = self.lock();
        let Some(entry) = state.sources.get_mut(source_id) else {
            return Ok(false);
        };
        if !entry.blocked
            || entry
                .last_usage_probe_at
                .is_some_and(|last| last >= probed_at)
        {
            return Ok(false);
        }
        entry.last_usage_probe_at = Some(probed_at);
        self.persist(&state)?;
        Ok(true)
    }

    /// 依 usage 判定是否解封；沒有新鮮 usage 時改用「重置時間已過」解封。
    pub fn apply_usage_observation_at(
        &self,
        source_id: &str,
        status: &ProviderUsageStatus,
        now_ms: u128,
    ) -> Result<bool, String> {
        let mut state = self.lock();
        let recovered = apply_usage_observation(&mut state, source_id, status)
            || apply_reset_time_recovery(&mut state, source_id, status, now_ms);
        self.persist(&state)?;
        Ok(recovered)
    }

    pub fn remove_source(&self, source_id: &str) -> Result<bool, String> {
        let mut state = self.lock();
        if state.load_error.is_some() {
            return Err(String::from(
                "refusing to overwrite unreadable failover state",
            ));
        }
        let removed = state.sources.remove(source_id).is_some();
        if removed {
            self.persist(&state)?;
        }
        Ok(removed)
    }

    fn persist(&self, state: &ProviderFailoverState) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut bytes = serde_json::to_vec_pretty(state)
            .map_err(|err| format!("failed to encode failover state: {err}"))?;
        bytes.push(b'\n');
        crate::atomic_write::write_atomic(path, &bytes)
            .map_err(|err| format!("failed to persist {}: {err}", path.display()))
    }
}

pub fn sources_due_for_usage_refresh(
    state: &ProviderFailoverState,
    now_ms: u128,
    normal_refresh_ms: u128,
) -> Vec<String> {
    let normal_refresh_ms = normal_refresh_ms.max(1);
    state
        .sources
        .iter()
        .filter(|(_, source)| source.blocked)
        .filter(|(_, source)| {
            if let Some(last_probe) = source.last_usage_probe_at {
                return now_ms.saturating_sub(last_probe) >= normal_refresh_ms;
            }
            if let Some(reset) = source.blocked_until_ms {
                return now_ms >= reset;
            }
            source
                .blocked_at_ms
                .is_some_and(|blocked_at| now_ms.saturating_sub(blocked_at) >= normal_refresh_ms)
        })
        .map(|(source_id, _)| source_id.clone())
        .collect()
}

pub fn apply_usage_observation(
    state: &mut ProviderFailoverState,
    source_id: &str,
    status: &ProviderUsageStatus,
) -> bool {
    if status.source_id != source_id || status.stale || status.fetched_at == 0 {
        return false;
    }
    if !state.sources.contains_key(source_id) {
        if let SourceQuotaDecision::Exhausted { resets_at_ms } =
            crate::provider_usage::quota_decision(status)
        {
            let provider = match status.provider.as_str() {
                llm_sources::SYSTEM_CLAUDE_ID => Provider::Claude,
                llm_sources::SYSTEM_CODEX_ID => Provider::Codex,
                _ => return false,
            };
            state.sources.insert(
                source_id.to_string(),
                SourceFailoverState {
                    provider,
                    blocked: true,
                    blocked_at_ms: Some(status.fetched_at),
                    blocked_until_ms: resets_at_ms,
                    reason: String::from("structured usage reached quota threshold"),
                    failure_kind: FailureKind::QuotaExhausted,
                    failure_count: 1,
                    last_usage_fetched_at: Some(status.fetched_at),
                    last_usage_probe_at: Some(status.fetched_at),
                },
            );
        }
        return false;
    }
    let Some(source) = state.sources.get_mut(source_id) else {
        return false;
    };
    if !source.blocked
        || source
            .last_usage_fetched_at
            .is_some_and(|last| status.fetched_at <= last)
    {
        return false;
    }
    match crate::provider_usage::quota_decision(status) {
        SourceQuotaDecision::Available => {
            source.blocked = false;
            source.blocked_until_ms = None;
            source.reason.clear();
            source.last_usage_fetched_at = Some(status.fetched_at);
            true
        }
        SourceQuotaDecision::Limited => {
            source.last_usage_fetched_at = Some(status.fetched_at);
            false
        }
        SourceQuotaDecision::Exhausted { resets_at_ms } => {
            source.last_usage_fetched_at = Some(status.fetched_at);
            if resets_at_ms.is_some() {
                source.blocked_until_ms = resets_at_ms;
            }
            false
        }
        SourceQuotaDecision::Unknown => false,
    }
}

/// 拿不到新鮮 usage 時的解封依據：額度重置時間已過。
///
/// 重置時間一過就放行。重置時間來源依序為：`blocked_until_ms`、usage（含過期快取）中用滿窗口的
/// `resets_at`、封鎖滿 [`UNKNOWN_RESET_RETRY_MS`]。有新鮮且可判定的 usage 時不處理。
pub fn apply_reset_time_recovery(
    state: &mut ProviderFailoverState,
    source_id: &str,
    status: &ProviderUsageStatus,
    now_ms: u128,
) -> bool {
    let matches_source = status.source_id == source_id;
    let fresh_evidence = matches_source
        && !status.stale
        && status.fetched_at != 0
        && !matches!(
            crate::provider_usage::quota_decision(status),
            SourceQuotaDecision::Unknown
        );
    if fresh_evidence {
        return false;
    }
    let Some(source) = state.sources.get_mut(source_id) else {
        return false;
    };
    if !source.blocked || source.failure_kind != FailureKind::QuotaExhausted {
        return false;
    }
    if source.blocked_until_ms.is_none() && matches_source {
        source.blocked_until_ms = exhausted_window_reset_ms(status);
    }
    let retry_at = source.blocked_until_ms.or_else(|| {
        source
            .blocked_at_ms
            .map(|blocked_at| blocked_at.saturating_add(UNKNOWN_RESET_RETRY_MS))
    });
    if !retry_at.is_some_and(|retry_at| now_ms >= retry_at) {
        return false;
    }
    source.blocked = false;
    source.blocked_until_ms = None;
    source.reason.clear();
    true
}

/// usage 裡已用滿（≥98%）的窗口中，最早的重置時間；過期快取也照讀。
fn exhausted_window_reset_ms(status: &ProviderUsageStatus) -> Option<u128> {
    status
        .windows
        .iter()
        .filter(|window| window.utilization >= 98.0)
        .filter_map(|window| window.resets_at.as_deref())
        .filter_map(crate::provider_usage::parse_utc_iso_ms)
        .min()
}

pub fn classify_failure(stderr: &str, structured: Option<&Value>) -> FailureClass {
    if structured.is_some_and(structured_quota_exhausted) {
        return FailureClass::QuotaExhausted;
    }
    let lower = stderr.to_ascii_lowercase();
    if [
        "http 429",
        "status 429",
        "error 429",
        "http 529",
        "status 529",
        "error 529",
        "too many requests",
        "rate limited",
        "rate_limit_error",
        "rate limit exceeded",
        "overloaded",
        "temporarily limiting",
        "temporarily unavailable",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return FailureClass::TransientRateLimit;
    }
    if [
        "session limit",
        "subscription limit",
        "weekly limit",
        "monthly limit",
        "usage limit",
        "quota exhausted",
        "quota exceeded",
        "insufficient_quota",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return FailureClass::QuotaExhausted;
    }
    FailureClass::NonQuota
}

/// 失敗訊息是否為 claude CLI 明確回報的「帳號已登出」；籠統的驗證失敗不算。
pub fn is_logged_out_failure(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    [
        "oauth session expired",
        "could not be refreshed",
        "not logged in",
        "please run /login",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// 這次失敗要不要換下一個來源、並把訊息接續過去：額度用完，或帳號已登出。
pub fn fails_over_to_next_source(detail: &str, structured: Option<&Value>) -> bool {
    classify_failure(detail, structured) == FailureClass::QuotaExhausted
        || is_logged_out_failure(detail)
}

fn structured_quota_exhausted(value: &Value) -> bool {
    if value.get("stale").and_then(Value::as_bool) != Some(false) {
        return false;
    }
    if value.get("status").and_then(Value::as_str) == Some("exhausted")
        || value.get("exhausted").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    value
        .get("windows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|window| window.get("utilization").and_then(Value::as_f64))
        .any(|used| used >= 98.0)
}

pub fn source_candidates(state: &LlmSourcesState) -> Vec<RouteCandidate> {
    llm_sources::all_sources(state)
        .into_iter()
        .filter(|source| {
            matches!(
                source.kind.as_str(),
                llm_sources::KIND_SYSTEM | llm_sources::KIND_ACCOUNT
            ) && llm_sources::fallback_enabled(state, source)
        })
        .filter_map(|source| {
            let provider = match source.provider.as_str() {
                llm_sources::SYSTEM_CLAUDE_ID => Provider::Claude,
                llm_sources::SYSTEM_CODEX_ID => Provider::Codex,
                _ => return None,
            };
            let status = state.status.get(&source.id);
            let available = status.is_none_or(|status| {
                status.installed != Some(false)
                    && status.logged_in != Some(false)
                    && status.duplicate_of.is_none()
                    && status.error.as_deref().is_none_or(str::is_empty)
            });
            let is_default = llm_sources::effective_default(state, &source.provider) == source.id;
            Some(RouteCandidate {
                provider,
                source_id: source.id,
                is_default,
                available,
            })
        })
        .collect()
}

pub fn route_next(input: &RouteInput) -> RouteDecision {
    if input.failover.load_error.is_some() {
        return RouteDecision::NoAvailableSource;
    }
    let mut ordered = Vec::<&RouteCandidate>::new();
    let mut seen = BTreeSet::<&str>::new();
    for provider in [
        input.preferred_provider.clone(),
        other_provider(&input.preferred_provider),
    ] {
        if let Some(default) = input
            .candidates
            .iter()
            .find(|candidate| candidate.provider == provider && candidate.is_default)
        {
            seen.insert(default.source_id.as_str());
            ordered.push(default);
        }
        for id in &input.normalized_order {
            if seen.contains(id.as_str()) {
                continue;
            }
            if let Some(candidate) = input
                .candidates
                .iter()
                .find(|candidate| candidate.provider == provider && candidate.source_id == *id)
            {
                seen.insert(candidate.source_id.as_str());
                ordered.push(candidate);
            }
        }
        for candidate in input
            .candidates
            .iter()
            .filter(|candidate| candidate.provider == provider)
        {
            if seen.insert(candidate.source_id.as_str()) {
                ordered.push(candidate);
            }
        }
    }
    let available = ordered
        .iter()
        .copied()
        .filter(|candidate| candidate.available)
        .collect::<Vec<_>>();
    let selected = available.iter().copied().find(|candidate| {
        !input
            .failover
            .sources
            .get(&candidate.source_id)
            .is_some_and(|state| state.blocked)
    });
    if let Some(selected) = selected {
        return if input.current_source_id.as_deref() == Some(selected.source_id.as_str()) {
            RouteDecision::Use {
                provider: selected.provider.clone(),
                source_id: selected.source_id.clone(),
            }
        } else {
            RouteDecision::SwitchRequired {
                provider: selected.provider.clone(),
                source_id: selected.source_id.clone(),
            }
        };
    }
    if !ordered.is_empty()
        && ordered.iter().all(|candidate| {
            input
                .failover
                .sources
                .get(&candidate.source_id)
                .is_some_and(|state| state.blocked)
        })
    {
        RouteDecision::AllSourcesExhausted
    } else {
        RouteDecision::NoAvailableSource
    }
}

fn other_provider(provider: &Provider) -> Provider {
    match provider {
        Provider::Claude => Provider::Codex,
        Provider::Codex => Provider::Claude,
    }
}

fn compact(value: &str, max_chars: usize) -> String {
    value.trim().chars().take(max_chars).collect()
}

pub fn redact_sensitive_detail(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    if [
        "authorization",
        "bearer ",
        "api_key",
        "api key",
        "x-api-key",
        "auth_token",
        "anthropic_auth_token",
        "access_token",
        "refresh_token",
        "oauth_token",
        "client_secret",
        "sk-",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        String::from("provider failure (sensitive details redacted)")
    } else {
        compact(value, 500)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;
    use crate::llm_sources::{KIND_ACCOUNT, LlmSource, LlmSourceStatus};
    use crate::provider_usage::{ProviderUsageStatus, UsageWindowView};

    fn candidate(provider: Provider, id: &str, is_default: bool) -> RouteCandidate {
        RouteCandidate {
            provider,
            source_id: id.to_string(),
            is_default,
            available: true,
        }
    }

    fn blocked(provider: Provider) -> SourceFailoverState {
        SourceFailoverState {
            provider,
            blocked: true,
            blocked_at_ms: Some(10),
            blocked_until_ms: None,
            reason: String::from("quota"),
            failure_kind: FailureKind::QuotaExhausted,
            failure_count: 1,
            last_usage_fetched_at: None,
            last_usage_probe_at: None,
        }
    }

    #[test]
    fn mixed_quota_and_unavailable_sources_are_not_reported_as_all_exhausted() {
        let mut unavailable = candidate(Provider::Claude, "claude-b", false);
        unavailable.available = false;
        let mut missing_cli = candidate(Provider::Codex, "codex", true);
        missing_cli.available = false;
        let decision = route_next(&RouteInput {
            preferred_provider: Provider::Claude,
            current_source_id: Some(String::from("claude")),
            candidates: vec![
                candidate(Provider::Claude, "claude", true),
                unavailable,
                missing_cli,
            ],
            normalized_order: vec![
                String::from("claude"),
                String::from("claude-b"),
                String::from("codex"),
            ],
            failover: ProviderFailoverState {
                sources: BTreeMap::from([(String::from("claude"), blocked(Provider::Claude))]),
                load_error: None,
            },
        });
        assert_eq!(decision, RouteDecision::NoAvailableSource);
    }

    #[test]
    fn fresh_structured_exhaustion_creates_a_block_but_stale_usage_does_not() {
        let mut state = ProviderFailoverState::default();
        assert!(!apply_usage_observation(
            &mut state,
            "claude-a",
            &usage("claude-a", 100, 98.0)
        ));
        assert!(state.sources["claude-a"].blocked);

        let mut stale = usage("claude-b", 101, 100.0);
        stale.stale = true;
        assert!(!apply_usage_observation(&mut state, "claude-b", &stale));
        assert!(!state.sources.contains_key("claude-b"));
    }

    #[test]
    fn persisted_failure_reason_redacts_credentials() {
        let redacted = redact_sensitive_detail("Authorization: Bearer secret-token-value");
        assert!(!redacted.contains("secret-token-value"));
        assert!(redacted.contains("redacted"));
        for detail in [
            "x-api-key: secret-one",
            "auth_token=secret-two",
            "ANTHROPIC_AUTH_TOKEN=secret-three",
            "client_secret=secret-four",
        ] {
            let redacted = redact_sensitive_detail(detail);
            assert!(!redacted.contains("secret-"), "{redacted}");
            assert!(redacted.contains("redacted"), "{redacted}");
        }
    }

    fn usage(source_id: &str, fetched_at: u128, utilization: f64) -> ProviderUsageStatus {
        ProviderUsageStatus {
            source_id: source_id.to_string(),
            provider: String::from("claude"),
            label: source_id.to_string(),
            available: true,
            version: None,
            error: None,
            source: String::from("test"),
            status: String::from("available"),
            note: None,
            usage_url: None,
            fetched_at,
            stale: false,
            last_error: None,
            five_hour: None,
            seven_day: None,
            windows: vec![UsageWindowView {
                key: String::from("5h"),
                label: String::from("5 hours"),
                duration_mins: Some(300),
                utilization,
                remaining_percent: (100.0 - utilization).max(0.0),
                resets_at: None,
            }],
            last_failure: None,
        }
    }

    #[test]
    fn classifier_matrix_is_fail_closed_for_ambiguous_text() {
        for quota in [
            "You've hit your session limit · resets 9am",
            "subscription limit reached",
            "insufficient_quota",
        ] {
            assert_eq!(classify_failure(quota, None), FailureClass::QuotaExhausted);
        }
        for transient in ["HTTP 429", "status 529 overloaded", "too many requests"] {
            assert_eq!(
                classify_failure(transient, None),
                FailureClass::TransientRateLimit
            );
        }
        for nonquota in [
            "authentication failed",
            "command timed out",
            "CLI executable not found",
            "sandbox denied",
            "thread missing",
            "MCP disconnected",
            "capacity unknown",
        ] {
            assert_eq!(classify_failure(nonquota, None), FailureClass::NonQuota);
        }
        assert_eq!(
            classify_failure(
                "",
                Some(&serde_json::json!({"stale": false, "status": "exhausted"}))
            ),
            FailureClass::QuotaExhausted
        );
        assert_eq!(
            classify_failure(
                "",
                Some(&serde_json::json!({"stale": true, "status": "exhausted"}))
            ),
            FailureClass::NonQuota
        );
    }

    #[test]
    fn router_walks_a_b_then_other_provider_without_cycling() {
        let candidates = vec![
            candidate(Provider::Claude, "claude-a", true),
            candidate(Provider::Claude, "claude-b", false),
            candidate(Provider::Codex, "codex-a", true),
            candidate(Provider::Codex, "codex-b", false),
        ];
        let mut failover = ProviderFailoverState::default();
        let route = |state: &ProviderFailoverState| {
            route_next(&RouteInput {
                preferred_provider: Provider::Claude,
                current_source_id: Some(String::from("claude-a")),
                candidates: candidates.clone(),
                normalized_order: vec!["claude-a", "claude-b", "codex-a", "codex-b"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                failover: state.clone(),
            })
        };
        assert!(
            matches!(route(&failover), RouteDecision::Use { source_id, .. } if source_id == "claude-a")
        );
        failover
            .sources
            .insert(String::from("claude-a"), blocked(Provider::Claude));
        assert!(
            matches!(route(&failover), RouteDecision::SwitchRequired { source_id, .. } if source_id == "claude-b")
        );
        failover
            .sources
            .insert(String::from("claude-b"), blocked(Provider::Claude));
        assert!(
            matches!(route(&failover), RouteDecision::SwitchRequired { source_id, .. } if source_id == "codex-a")
        );
        failover
            .sources
            .insert(String::from("codex-a"), blocked(Provider::Codex));
        assert!(
            matches!(route(&failover), RouteDecision::SwitchRequired { source_id, .. } if source_id == "codex-b")
        );
        failover
            .sources
            .insert(String::from("codex-b"), blocked(Provider::Codex));
        assert_eq!(route(&failover), RouteDecision::AllSourcesExhausted);
        assert_eq!(route(&failover), RouteDecision::AllSourcesExhausted);
    }

    #[test]
    fn source_eligibility_excludes_disabled_logged_out_duplicate_and_api_key() {
        let make = |id: &str, kind: &str, enabled: bool| LlmSource {
            id: id.to_string(),
            provider: String::from("claude"),
            kind: kind.to_string(),
            label: id.to_string(),
            fallback_enabled: enabled,
            base_url: String::new(),
            auth_style: String::new(),
            model_map: BTreeMap::new(),
            created_at: 1,
            updated_at: 1,
        };
        let mut state = LlmSourcesState::default();
        state.sources = vec![
            make("good", KIND_ACCOUNT, true),
            make("disabled", KIND_ACCOUNT, false),
            make("api", llm_sources::KIND_API_KEY, true),
            make("logged-out", KIND_ACCOUNT, true),
            make("duplicate", KIND_ACCOUNT, true),
            make("broken", KIND_ACCOUNT, true),
        ];
        state.status.insert(
            String::from("logged-out"),
            LlmSourceStatus {
                logged_in: Some(false),
                ..LlmSourceStatus::default()
            },
        );
        state.status.insert(
            String::from("duplicate"),
            LlmSourceStatus {
                duplicate_of: Some(String::from("good")),
                ..LlmSourceStatus::default()
            },
        );
        state.status.insert(
            String::from("broken"),
            LlmSourceStatus {
                installed: Some(false),
                error: Some(String::from("CLI unavailable")),
                ..LlmSourceStatus::default()
            },
        );
        let candidates = source_candidates(&state);
        assert!(
            candidates
                .iter()
                .any(|item| item.source_id == "good" && item.available)
        );
        assert!(!candidates.iter().any(|item| item.source_id == "disabled"));
        assert!(!candidates.iter().any(|item| item.source_id == "api"));
        for id in ["logged-out", "duplicate", "broken"] {
            assert!(
                candidates
                    .iter()
                    .any(|item| item.source_id == id && !item.available)
            );
        }
    }

    #[test]
    fn store_persists_blocks_and_corruption_fails_closed() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-provider-failover-{}-{}",
            std::process::id(),
            crate::llm_sources::now_ms()
        ));
        let store = ProviderFailoverStore::with_data_dir(Some(dir.clone()));
        store
            .block_source("claude-a", Provider::Claude, 10, Some(20), "quota", Some(9))
            .unwrap();
        let reloaded = ProviderFailoverStore::with_data_dir(Some(dir.clone()));
        let snapshot = reloaded.snapshot();
        assert!(snapshot.sources["claude-a"].blocked);
        assert_eq!(snapshot.sources["claude-a"].blocked_until_ms, Some(20));
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .all(|entry| !entry.file_name().to_string_lossy().ends_with(".tmp"))
        );
        fs::write(dir.join(STATE_FILE), "{broken").unwrap();
        let corrupt = ProviderFailoverStore::with_data_dir(Some(dir.clone()));
        assert!(corrupt.load_error().is_some());
        assert!(
            corrupt
                .block_source("codex-a", Provider::Codex, 30, None, "quota", None)
                .is_err()
        );
        let mut config = crate::config::RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let app_state = crate::state::AppState::new(config);
        assert!(
            app_state
                .events_json()
                .contains("Provider failover state is damaged")
        );
        assert_eq!(
            route_next(&RouteInput {
                preferred_provider: Provider::Claude,
                current_source_id: None,
                candidates: vec![candidate(Provider::Claude, "claude-a", true)],
                normalized_order: vec![String::from("claude-a")],
                failover: corrupt.snapshot()
            }),
            RouteDecision::NoAvailableSource
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn recovery_refresh_schedule_respects_reset_and_normal_interval() {
        let mut state = ProviderFailoverState::default();
        let mut known = blocked(Provider::Claude);
        known.blocked_at_ms = Some(100);
        known.blocked_until_ms = Some(1_000);
        let mut unknown = blocked(Provider::Claude);
        unknown.blocked_at_ms = Some(700);
        state.sources.insert(String::from("known"), known);
        state.sources.insert(String::from("unknown"), unknown);

        assert!(sources_due_for_usage_refresh(&state, 999, 300).is_empty());
        assert_eq!(
            sources_due_for_usage_refresh(&state, 1_000, 300),
            vec![String::from("known"), String::from("unknown")]
        );

        state.sources.get_mut("known").unwrap().last_usage_probe_at = Some(1_000);
        state
            .sources
            .get_mut("unknown")
            .unwrap()
            .last_usage_probe_at = Some(1_000);
        assert!(sources_due_for_usage_refresh(&state, 1_299, 300).is_empty());
        assert_eq!(
            sources_due_for_usage_refresh(&state, 1_300, 300),
            vec![String::from("known"), String::from("unknown")]
        );
    }

    #[test]
    fn recovery_only_unblocks_from_newer_fresh_usage_below_ninety() {
        for utilization in [90.0, 97.0, 98.0, 100.0] {
            let mut state = ProviderFailoverState::default();
            state
                .sources
                .insert(String::from("claude-a"), blocked(Provider::Claude));
            assert!(!apply_usage_observation(
                &mut state,
                "claude-a",
                &usage("claude-a", 200, utilization)
            ));
            assert!(state.sources["claude-a"].blocked);
        }

        let mut state = ProviderFailoverState::default();
        let mut source = blocked(Provider::Claude);
        source.last_usage_fetched_at = Some(200);
        state.sources.insert(String::from("claude-a"), source);
        assert!(!apply_usage_observation(
            &mut state,
            "claude-a",
            &usage("claude-a", 199, 10.0)
        ));
        let mut stale = usage("claude-a", 201, 10.0);
        stale.stale = true;
        assert!(!apply_usage_observation(&mut state, "claude-a", &stale));
        assert!(state.sources["claude-a"].blocked);
        assert!(apply_usage_observation(
            &mut state,
            "claude-a",
            &usage("claude-a", 201, 89.9)
        ));
        assert!(!state.sources["claude-a"].blocked);
    }

    #[test]
    fn recovery_router_switches_back_to_preferred_then_default_source() {
        let candidates = vec![
            candidate(Provider::Claude, "claude-a", true),
            candidate(Provider::Claude, "claude-b", false),
            candidate(Provider::Codex, "codex-a", true),
        ];
        let route = |failover: &ProviderFailoverState| {
            route_next(&RouteInput {
                preferred_provider: Provider::Claude,
                current_source_id: Some(String::from("codex-a")),
                candidates: candidates.clone(),
                normalized_order: ["claude-a", "claude-b", "codex-a"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                failover: failover.clone(),
            })
        };
        let mut state = ProviderFailoverState::default();
        state
            .sources
            .insert(String::from("claude-a"), blocked(Provider::Claude));
        state
            .sources
            .insert(String::from("claude-b"), blocked(Provider::Claude));
        assert!(
            matches!(route(&state), RouteDecision::Use { source_id, .. } if source_id == "codex-a")
        );

        assert!(apply_usage_observation(
            &mut state,
            "claude-b",
            &usage("claude-b", 200, 20.0)
        ));
        assert!(
            matches!(route(&state), RouteDecision::SwitchRequired { source_id, .. } if source_id == "claude-b")
        );

        assert!(apply_usage_observation(
            &mut state,
            "claude-a",
            &usage("claude-a", 300, 20.0)
        ));
        assert!(
            matches!(route(&state), RouteDecision::SwitchRequired { source_id, .. } if source_id == "claude-a")
        );
    }

    #[test]
    fn reset_time_recovery_unblocks_when_only_stale_usage_is_available() {
        let reset = crate::provider_usage::parse_utc_iso_ms("2026-11-02T16:00:00.462757+00:00")
            .expect("reset");
        let mut state = ProviderFailoverState::default();
        state
            .sources
            .insert(String::from("claude"), blocked(Provider::Claude));
        let mut stale = usage("claude", 100, 100.0);
        stale.stale = true;
        stale.windows[0].resets_at = Some(String::from("2026-11-02T16:00:00.462757+00:00"));

        assert!(!apply_reset_time_recovery(
            &mut state,
            "claude",
            &stale,
            reset - 1
        ));
        assert!(state.sources["claude"].blocked);
        assert_eq!(state.sources["claude"].blocked_until_ms, Some(reset));

        assert!(apply_reset_time_recovery(
            &mut state, "claude", &stale, reset
        ));
        assert!(!state.sources["claude"].blocked);
    }

    #[test]
    fn reset_time_recovery_defers_to_fresh_usage_and_has_a_fallback() {
        let mut state = ProviderFailoverState::default();
        let mut source = blocked(Provider::Claude);
        source.blocked_at_ms = Some(1_000);
        source.blocked_until_ms = Some(2_000);
        state.sources.insert(String::from("claude"), source);
        assert!(!apply_reset_time_recovery(
            &mut state,
            "claude",
            &usage("claude", 3_000, 100.0),
            5_000
        ));
        assert!(state.sources["claude"].blocked);

        let source = state.sources.get_mut("claude").unwrap();
        source.blocked_until_ms = None;
        let mut nothing = usage("claude", 0, 0.0);
        nothing.windows.clear();
        assert!(!apply_reset_time_recovery(
            &mut state,
            "claude",
            &nothing,
            1_000 + UNKNOWN_RESET_RETRY_MS - 1
        ));
        assert!(apply_reset_time_recovery(
            &mut state,
            "claude",
            &nothing,
            1_000 + UNKNOWN_RESET_RETRY_MS
        ));
    }

    #[test]
    fn only_definite_logout_text_counts_as_logged_out() {
        assert!(is_logged_out_failure(
            "Failed to authenticate: OAuth session expired and could not be refreshed"
        ));
        assert!(is_logged_out_failure("Invalid API key · Please run /login"));
        assert!(!is_logged_out_failure(
            "authentication failed: please login again"
        ));
        assert!(!is_logged_out_failure("HTTP 429 too many requests"));
        assert!(fails_over_to_next_source("weekly limit reached", None));
        assert!(!fails_over_to_next_source(
            "provider command timed out",
            None
        ));
    }
}
