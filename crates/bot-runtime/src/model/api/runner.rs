//! Direct HTTP API model runner (`RunnerKind::Step`) with double activation fencing and secret response scanning.

use super::{
    endpoint::ApiEndpoint,
    scan::Needles,
    transport::{ApiClient, Fault, PreparedPost},
    wire::{self, ApiKind, Built, fail},
};
use crate::model::{
    ModelError, ModelMeta, ModelRequest, ModelRunner, ModelStep, RunnerKind, StepFuture,
    driver::cancelled,
};
use bot_core::{
    active::ActiveCheck,
    auth::{AuthError, AuthResolver, AuthSource, CallerSurface, HeaderMode, ResolvedAuth},
    id::{ProfileId, SecretName},
};
#[cfg(any(test, feature = "testing"))]
use bot_core::{auth::StaticAuthResolver, port::SecretStore};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, timeout_at};

/// Minimum length for a provider key so response leak scanning avoids false positives.
const MIN_KEY_BYTES: usize = 8;
const GATE_WAIT: Duration = Duration::from_secs(10);
/// Maximum retries on transient non-timeout HTTP/connect failures before falling back.
const MAX_TRANSIENT_RETRIES: usize = 2;
const RETRY_BASE_DELAYS_MS: [u64; MAX_TRANSIENT_RETRIES] = [400, 1_200];
const MIN_RETRY_HEADROOM: Duration = Duration::from_secs(2);

/// Token limit field name for OpenAI-compatible requests (Anthropic always uses `max_tokens`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LimitField {
    #[default]
    MaxTokens,
    MaxCompletionTokens,
}

impl LimitField {
    pub fn name(self) -> &'static str {
        match self {
            LimitField::MaxTokens => "max_tokens",
            LimitField::MaxCompletionTokens => "max_completion_tokens",
        }
    }
}

/// Reasoning effort level mapped per protocol (`--effort`, `output_config.effort`, `reasoning_effort`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl std::fmt::Display for Effort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug)]
pub struct ApiSettings {
    pub kind: ApiKind,
    pub endpoint: ApiEndpoint,
    pub model: String,
    /// Profile secret name; `None` is allowed only for loopback endpoints or when `auth` is set.
    pub secret: Option<SecretName>,
    /// Managed host credential source (mutually exclusive with `secret`; takes precedence if set).
    pub auth: Option<AuthSource>,
    pub max_tokens: Option<u32>,
    pub limit_field: LimitField,
    pub effort: Option<Effort>,
    /// Sends a deterministic, zero-PII hashed `metadata.user_id` on Anthropic API calls for upstream prompt-cache affinity.
    pub cache_session: bool,
}

impl ApiSettings {
    pub(crate) fn auth_source(&self) -> Option<AuthSource> {
        self.auth
            .clone()
            .or_else(|| self.secret.clone().map(AuthSource::Secret))
    }

    /// Provider fingerprint bound to opaque turn state so provider-specific IDs/signatures replay only to the same target.
    pub(crate) fn fingerprint(&self) -> String {
        let cred = match self.auth_source() {
            Some(AuthSource::Secret(name)) => name.as_str().to_owned(),
            Some(AuthSource::Credential {
                name,
                expected_kind,
            }) => format!("{}:{}", expected_kind.as_str(), name.as_str()),
            None => String::new(),
        };
        format!(
            "{:?}|{}|{}|{cred}",
            self.kind,
            self.endpoint.url(""),
            self.model,
        )
    }
}

pub struct ApiRunner {
    settings: ApiSettings,
    auth: Arc<dyn AuthResolver>,
    gate: Arc<dyn ActiveCheck>,
    client: ApiClient,
}

impl ApiRunner {
    #[cfg(any(test, feature = "testing"))]
    pub fn new<S: SecretStore + 'static>(
        settings: ApiSettings,
        secrets: Arc<S>,
        gate: Arc<dyn ActiveCheck>,
    ) -> Result<Self, String> {
        Self::with_resolver(settings, Arc::new(StaticAuthResolver::new(secrets)), gate)
    }

    pub fn with_resolver(
        settings: ApiSettings,
        auth: Arc<dyn AuthResolver>,
        gate: Arc<dyn ActiveCheck>,
    ) -> Result<Self, String> {
        if settings.auth_source().is_none() && !settings.endpoint.is_loopback() {
            return Err("only loopback endpoints may omit a provider secret".to_owned());
        }
        if settings.model.trim().is_empty() {
            return Err("model ID cannot be empty".to_owned());
        }
        if settings.kind == ApiKind::Gemini && !wire::valid_gemini_model(&settings.model) {
            return Err(
                "Gemini model ID must contain only ASCII letters, digits, hyphens, underscores, or single dots"
                    .to_owned(),
            );
        }
        let client = ApiClient::new(settings.endpoint.is_loopback())?;
        Ok(Self {
            settings,
            auth,
            gate,
            client,
        })
    }

    fn header_mode(&self, source: &AuthSource) -> HeaderMode {
        match (self.settings.kind, source) {
            (ApiKind::Anthropic, AuthSource::Secret(_)) => HeaderMode::ApiKey("x-api-key"),
            (ApiKind::Gemini, AuthSource::Secret(_)) => HeaderMode::ApiKey("x-goog-api-key"),
            (ApiKind::Anthropic | ApiKind::Gemini, AuthSource::Credential { .. })
            | (ApiKind::OpenAi | ApiKind::OpenAiResponses, _) => HeaderMode::Bearer,
        }
    }

    async fn resolve_auth(
        &self,
        profile: &ProfileId,
        source: AuthSource,
    ) -> Result<(String, Vec<(String, String)>, Vec<Vec<u8>>), ModelError> {
        let resolved: ResolvedAuth = self
            .auth
            .resolve(profile.clone(), source, CallerSurface::DirectApi, false)
            .await
            .map_err(|error| match error {
                AuthError::Unavailable => fail("secret_unavailable", true),
                AuthError::Stale => fail("stale_worker", true),
                AuthError::NeedsLogin => fail("credential_needs_login", false),
                AuthError::Denied => fail("credential_denied", false),
                AuthError::Conflict => fail("credential_conflict", true),
                AuthError::Invalid => fail("model_key_invalid", false),
                AuthError::Missing => fail("model_key_missing", false),
            })?;
        let scan = resolved.scan_values();
        let text = std::str::from_utf8(&resolved.secret.0)
            .map_err(|_| fail("model_key_invalid", false))?
            .trim()
            .to_owned();
        // Require visible ASCII only to prevent header splitting.
        if text.len() < MIN_KEY_BYTES || !text.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
            return Err(fail("model_key_invalid", false));
        }
        Ok((text, resolved.headers, scan))
    }

    /// Confirms this process still owns the active set within `GATE_WAIT` (same deadline rule as `GuardedUpstream::confirm`).
    async fn confirm(&self) -> Result<(), ModelError> {
        let limit = Instant::now() + GATE_WAIT;
        match timeout_at(limit, self.gate.verify()).await {
            Ok(Ok(())) if Instant::now() < limit => Ok(()),
            Ok(Err(bot_core::port::Error::Stale)) => Err(fail("stale_worker", true)),
            _ => Err(fail("activation_unverified", true)),
        }
    }

    /// Double-checks activation before reading auth and again right before POST so stale workers neither read nor transmit keys.
    async fn send(&self, request: &ModelRequest, prepared: &PreparedPost) -> Result<Sent, SendErr> {
        self.confirm().await.map_err(SendErr::Model)?;
        let (mode, key, extra, scan) = match self.settings.auth_source() {
            Some(source) => {
                let mode = self.header_mode(&source);
                let (key, extra, scan) = self
                    .resolve_auth(&request.attempt.profile, source)
                    .await
                    .map_err(SendErr::Model)?;
                self.confirm().await.map_err(SendErr::Model)?;
                (Some(mode), Some(key), extra, scan)
            }
            None => (None, None, Vec::new(), Vec::new()),
        };
        let headers = self.settings.kind.headers(mode, key.as_deref(), &extra);
        match self
            .client
            .post_prepared(prepared, headers, request.limits.idle)
            .await
        {
            Ok(answer) => Ok(Sent {
                key,
                scan,
                status: answer.status,
                body: answer.body,
                retry_after: answer.retry_after,
            }),
            Err(fault) => Err(SendErr::Transport(fault)),
        }
    }

    async fn run(&self, request: ModelRequest) -> Result<ModelStep, ModelError> {
        if *request.cancel.borrow() {
            return Err(ModelError::Cancelled);
        }
        // Direct API runners provide no host file built-ins; fail closed before contacting upstream.
        if !request.builtin.is_empty() {
            return Err(fail("unsupported_builtin", false));
        }
        let Built { body, names } = self.settings.kind.build(&self.settings, &request)?;
        let url = self
            .settings
            .endpoint
            .url(&self.settings.kind.path(&self.settings.model));
        let prepared = self
            .client
            .prepare_post(&url, body)
            .map_err(Fault::into_error)?;
        let mut cancel = request.cancel.clone();
        let deadline = Instant::now() + request.limits.total;
        let mut sent = None;
        for attempt in 0..=MAX_TRANSIENT_RETRIES {
            let outcome = tokio::select! {
                biased;
                () = cancelled(&mut cancel) => return Err(ModelError::Cancelled),
                res = timeout_at(deadline, self.send(&request, &prepared)) => match res {
                    Ok(res) => res,
                    Err(_) => return Err(ModelError::Timeout),
                },
            };
            match outcome {
                Ok(answer) => {
                    let Some(error) = status_error(answer.status, &answer.body) else {
                        sent = Some(answer);
                        break;
                    };
                    if let ModelError::Failed { code, transient } = &error {
                        tracing::warn!(
                            code,
                            transient,
                            attempt,
                            status = answer.status,
                            error_type = known_error_type(&answer.body),
                            "upstream model returned error status"
                        );
                    }
                    if attempt < MAX_TRANSIENT_RETRIES && is_retryable_status(&error) {
                        let wait = retry_delay(attempt, answer.retry_after);
                        if wait_for_retry(&mut cancel, deadline, wait).await? {
                            continue;
                        }
                    }
                    return Err(error);
                }
                Err(SendErr::Model(error)) => return Err(error),
                Err(SendErr::Transport(fault)) => {
                    // Only pre-send connection failures are retried; timeouts and post-send body/close
                    // faults fall through immediately so requests are never duplicated after transmission.
                    if attempt < MAX_TRANSIENT_RETRIES && matches!(fault, Fault::Connect) {
                        let wait = retry_delay(attempt, None);
                        if wait_for_retry(&mut cancel, deadline, wait).await? {
                            continue;
                        }
                    }
                    return Err(fault.into_error());
                }
            }
        }
        let sent = sent.ok_or_else(|| fail("overloaded", true))?;
        let text = std::str::from_utf8(&sent.body).map_err(|_| wire::invalid())?;
        // Reject the entire response if any resolved credential appears in raw or decoded output.
        let mut needles: Vec<Needles> = sent.key.as_deref().map(Needles::new).into_iter().collect();
        for bytes in &sent.scan {
            if let Ok(text) = std::str::from_utf8(bytes)
                && Some(text) != sent.key.as_deref()
            {
                needles.push(Needles::new(text));
            }
        }
        if needles.iter().any(|n| n.in_body(text)) {
            return Err(fail("secret_in_response", false));
        }
        let step = self
            .settings
            .kind
            .parse(&self.settings, &sent.body, &request, &names)?;
        if needles.iter().any(|n| n.in_step(&step)) {
            return Err(fail("secret_in_response", false));
        }
        Ok(step)
    }
}

impl ModelRunner for ApiRunner {
    fn kind(&self) -> RunnerKind {
        RunnerKind::Step
    }

    fn step(&self, request: ModelRequest) -> StepFuture<'_> {
        Box::pin(self.run(request))
    }

    fn meta(&self, _alias: &str) -> Option<ModelMeta> {
        let provider = match self.settings.kind {
            ApiKind::Anthropic => "anthropic",
            ApiKind::OpenAi | ApiKind::OpenAiResponses => "openai",
            ApiKind::Gemini => "google",
        };
        Some(ModelMeta {
            provider,
            model: self.settings.model.clone(),
        })
    }
}

enum SendErr {
    Model(ModelError),
    Transport(Fault),
}

struct Sent {
    key: Option<String>,
    scan: Vec<Vec<u8>>,
    status: u16,
    body: Vec<u8>,
    retry_after: Option<Duration>,
}

fn is_retryable_status(error: &ModelError) -> bool {
    matches!(
        error,
        ModelError::Failed {
            transient: true,
            ..
        }
    )
}

fn retry_delay(attempt: usize, retry_after: Option<Duration>) -> Duration {
    let base_ms = RETRY_BASE_DELAYS_MS[attempt.min(RETRY_BASE_DELAYS_MS.len() - 1)];
    let jitter_ms = u64::from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos()),
    ) % (base_ms / 4 + 1);
    let backoff = Duration::from_millis(base_ms + jitter_ms);
    retry_after.map_or(backoff, |ra| ra.max(backoff))
}

async fn wait_for_retry(
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    deadline: Instant,
    wait: Duration,
) -> Result<bool, ModelError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining <= wait + MIN_RETRY_HEADROOM {
        return Ok(false);
    }
    tokio::select! {
        biased;
        () = cancelled(cancel) => Err(ModelError::Cancelled),
        () = tokio::time::sleep(wait) => Ok(true),
    }
}

fn status_error(status: u16, body: &[u8]) -> Option<ModelError> {
    let (code, transient) = if (200..300).contains(&status) {
        return None;
    } else if (300..400).contains(&status) {
        ("upstream_redirect", false)
    } else if status == 401 || status == 403 {
        ("upstream_auth", false)
    } else if status == 402 {
        ("quota_exhausted", false)
    } else if status == 408 {
        ("network", true)
    } else if status == 413 {
        ("context_limit", false)
    } else if status == 429 {
        if quota_exhausted(body) || credit_balance_exhausted(body) {
            ("quota_exhausted", false)
        } else {
            ("rate_limited", true)
        }
    } else if (500..600).contains(&status) {
        ("overloaded", true)
    } else if (400..500).contains(&status) {
        if credit_balance_exhausted(body) {
            ("quota_exhausted", false)
        } else {
            match known_error_type(body) {
                "context_length_exceeded" | "request_too_large" => ("context_limit", false),
                "insufficient_quota" => ("quota_exhausted", false),
                _ => ("upstream_rejected", false),
            }
        }
    } else {
        ("invalid_response", false)
    };
    Some(fail(code, transient))
}

fn quota_exhausted(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    ["code", "type"].into_iter().any(|field| {
        value
            .pointer(&format!("/error/{field}"))
            .and_then(Value::as_str)
            == Some("insufficient_quota")
    })
}

fn credit_balance_exhausted(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    value
        .pointer("/error/message")
        .and_then(Value::as_str)
        .is_some_and(|msg| {
            msg.to_ascii_lowercase()
                .contains("credit balance is too low")
        })
}

/// Extracts only allowlisted error codes for logging so raw upstream error bodies are never emitted.
fn known_error_type(body: &[u8]) -> &'static str {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return "unknown";
    };
    for pointer in ["/error/type", "/error/code", "/error/status"] {
        if let Some(raw) = value.pointer(pointer).and_then(Value::as_str)
            && let Some(known) = classify_error_type(raw)
        {
            return known;
        }
    }
    "unknown"
}

fn classify_error_type(raw: &str) -> Option<&'static str> {
    match raw {
        "invalid_request_error" | "INVALID_ARGUMENT" => Some("invalid_request_error"),
        "authentication_error" | "UNAUTHENTICATED" => Some("authentication_error"),
        "permission_error" | "PERMISSION_DENIED" => Some("permission_error"),
        "not_found_error" | "NOT_FOUND" => Some("not_found_error"),
        "request_too_large" => Some("request_too_large"),
        "rate_limit_error" | "RESOURCE_EXHAUSTED" => Some("rate_limit_error"),
        "api_error" => Some("api_error"),
        "overloaded_error" | "UNAVAILABLE" => Some("overloaded_error"),
        "insufficient_quota" => Some("insufficient_quota"),
        "billing_error" => Some("billing_error"),
        "server_error" | "INTERNAL" => Some("server_error"),
        "model_not_found" => Some("model_not_found"),
        "context_length_exceeded" => Some("context_length_exceeded"),
        _ => None,
    }
}

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;
