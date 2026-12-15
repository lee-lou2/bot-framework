//! Slack Web API HTTP client with single-attempt delivery classification and no hidden retries.
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

const DEFAULT_BASE: &str = "https://slack.com/api/";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_RESPONSE: usize = 1 << 20;
const DEFAULT_RETRY: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Raw {
    Ok(Value),
    /// Confirmed refusal (`ok: false`) with error code restricted to `[a-z0-9_]`.
    Error(String),
    /// Connect failure before any request bytes were written.
    BeforeWrite,
    RateLimited(Duration),
    /// Pre-execution auth rejection (`invalid_auth`, `token_revoked`, `token_expired`); transient during rotation.
    TokenRejected,
    /// Timeout, 5xx, or unreadable body — execution outcome is unknown.
    Unknown,
}

pub enum Body<'a> {
    Json(&'a Value),
    Form(Vec<(&'static str, String)>),
}

#[derive(Clone)]
pub struct SlackApi {
    http: Client,
    base: String,
}

fn sanitize(code: &str) -> String {
    let clean = !code.is_empty()
        && code.len() <= 40
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if clean {
        code.to_owned()
    } else {
        "unknown_error".into()
    }
}

/// Only 2xx JSON responses with a boolean `ok` count as Slack responses; 5xx proxy bodies stay `Unknown`.
pub fn classify(status: u16, retry_after: Option<&str>, body: &[u8]) -> Raw {
    let wait = || {
        retry_after
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(DEFAULT_RETRY, Duration::from_secs)
            .max(Duration::from_secs(1))
    };
    if status == 429 {
        return Raw::RateLimited(wait());
    }
    if !(200..300).contains(&status) || body.len() > MAX_RESPONSE {
        return Raw::Unknown;
    }
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return Raw::Unknown;
    };
    match value["ok"].as_bool() {
        Some(true) => Raw::Ok(value),
        Some(false) => match value["error"].as_str().filter(|code| !code.is_empty()) {
            Some("ratelimited") => Raw::RateLimited(wait()),
            Some("invalid_auth" | "token_revoked" | "token_expired") => Raw::TokenRejected,
            Some(code) => Raw::Error(sanitize(code)),
            None => Raw::Unknown,
        },
        None => Raw::Unknown,
    }
}

impl SlackApi {
    pub fn new(base: Option<&str>) -> Self {
        let http = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            // Disable connection pooling and transport-level retries so writes never silently retransmit.
            .pool_max_idle_per_host(0)
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to initialize HTTP client (check CA certificates)");
        let mut base = base.unwrap_or(DEFAULT_BASE).to_owned();
        if !base.ends_with('/') {
            base.push('/');
        }
        Self { http, base }
    }

    pub async fn call(&self, method: &str, token: &str, body: Body<'_>) -> Raw {
        let request = self
            .http
            .post(format!("{}{method}", self.base))
            .bearer_auth(token);
        let request = match body {
            Body::Json(value) => request.json(value),
            Body::Form(form) => request.form(&form),
        };
        self.finish(request.send().await).await
    }

    /// Uploads raw bytes to Slack's pre-signed URL without attaching a Bearer token or logging the URL.
    pub async fn put_bytes(&self, url: &str, bytes: Vec<u8>) -> Raw {
        let sent = self
            .http
            .post(url)
            .timeout(UPLOAD_TIMEOUT)
            .header("content-type", "application/octet-stream")
            .body(bytes)
            .send()
            .await;
        match sent {
            Ok(response) if response.status().is_success() => Raw::Ok(Value::Null),
            Ok(response) if response.status().as_u16() == 429 => Raw::RateLimited(DEFAULT_RETRY),
            Ok(_) => Raw::Unknown,
            Err(error) if error.is_connect() => Raw::BeforeWrite,
            Err(_) => Raw::Unknown,
        }
    }

    async fn finish(&self, sent: Result<reqwest::Response, reqwest::Error>) -> Raw {
        let response = match sent {
            Ok(response) => response,
            Err(error) if error.is_connect() => return Raw::BeforeWrite,
            Err(_) => return Raw::Unknown,
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        match response.bytes().await {
            Ok(body) => classify(status, retry_after.as_deref(), &body),
            Err(_) if status == 429 => classify(status, retry_after.as_deref(), b""),
            Err(_) => Raw::Unknown,
        }
    }

    /// Returns whether `url` may receive the Slack bot Bearer token (production pins `https://files.slack.com`).
    pub fn file_url_allowed(&self, url: &str) -> bool {
        let Ok(parsed) = reqwest::Url::parse(url) else {
            return false;
        };
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return false;
        }
        if self.base == DEFAULT_BASE {
            return parsed.scheme() == "https"
                && parsed
                    .host_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case("files.slack.com"))
                && parsed.port().is_none();
        }
        let Ok(base) = reqwest::Url::parse(&self.base) else {
            return false;
        };
        parsed.scheme() == base.scheme()
            && parsed.host_str() == base.host_str()
            && parsed.port_or_known_default() == base.port_or_known_default()
    }

    /// Streams a Slack-hosted file up to `max_bytes` with redirects disabled and host pinning enforced.
    pub async fn get_file_bytes(
        &self,
        url: &str,
        token: &str,
        max_bytes: usize,
        timeout: Duration,
    ) -> Option<Vec<u8>> {
        if max_bytes == 0 || !self.file_url_allowed(url) {
            return None;
        }
        let mut response = self
            .http
            .get(url)
            .bearer_auth(token)
            .timeout(timeout)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        if response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| {
                ct.trim_start()
                    .to_ascii_lowercase()
                    .starts_with("text/html")
            })
        {
            return None;
        }
        if response
            .content_length()
            .is_some_and(|len| len > max_bytes as u64)
        {
            return None;
        }
        let mut out = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if out.len().saturating_add(chunk.len()) > max_bytes {
                return None;
            }
            out.extend_from_slice(&chunk);
        }
        (!out.is_empty()).then_some(out)
    }

    pub async fn open_socket(&self, app_token: &str) -> Option<String> {
        match self
            .call("apps.connections.open", app_token, Body::Form(vec![]))
            .await
        {
            Raw::Ok(value) => value["url"].as_str().map(str::to_owned),
            _ => None,
        }
    }

    pub async fn auth_test(&self, bot_token: &str) -> Option<AuthInfo> {
        match self.call("auth.test", bot_token, Body::Form(vec![])).await {
            Raw::Ok(value) => Some(AuthInfo {
                user_id: value["user_id"].as_str()?.to_owned(),
                team_id: value["team_id"].as_str()?.to_owned(),
                url: value["url"].as_str().and_then(slack_base_url),
            }),
            _ => None,
        }
    }
}

/// Validates and normalizes a Slack workspace base URL from `auth.test` (e.g. `https://team.slack.com/`).
pub(crate) fn slack_base_url(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("https://")?;
    let host = rest.strip_suffix('/').unwrap_or(rest);
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    let lower = host.to_ascii_lowercase();
    let valid_labels = lower.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    let slack_domain =
        lower == "slack.com" || lower.ends_with(".slack.com") || lower.ends_with(".slack-gov.com");
    (valid_labels && slack_domain).then(|| format!("https://{lower}/"))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthInfo {
    pub user_id: String,
    pub team_id: String,
    pub url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(status: u16, retry: Option<&str>, body: &str) -> Raw {
        classify(status, retry, body.as_bytes())
    }

    #[test]
    fn only_a_2xx_ok_json_is_confirmed() {
        assert!(matches!(
            raw(200, None, r#"{"ok":true,"ts":"1.1"}"#),
            Raw::Ok(_)
        ));
        assert_eq!(
            raw(200, None, r#"{"ok":false,"error":"channel_not_found"}"#),
            Raw::Error("channel_not_found".into())
        );
        assert_eq!(raw(502, None, r#"{"ok":true}"#), Raw::Unknown);
        assert_eq!(raw(500, None, ""), Raw::Unknown);
        assert_eq!(raw(302, None, ""), Raw::Unknown);
        for body in [
            "",
            "not json",
            r#"{"ts":"1.1"}"#,
            r#"{"ok":false}"#,
            r#"{"ok":"yes"}"#,
        ] {
            assert_eq!(raw(200, None, body), Raw::Unknown, "{body}");
        }
        assert_eq!(
            classify(200, None, &vec![b' '; MAX_RESPONSE + 1]),
            Raw::Unknown
        );
    }

    #[test]
    fn rate_limits_carry_the_wait_and_never_less_than_a_second() {
        assert_eq!(
            raw(429, Some("7"), ""),
            Raw::RateLimited(Duration::from_secs(7))
        );
        assert_eq!(
            raw(429, Some("0"), ""),
            Raw::RateLimited(Duration::from_secs(1))
        );
        assert_eq!(raw(429, None, ""), Raw::RateLimited(DEFAULT_RETRY));
        assert_eq!(raw(429, Some("soon"), ""), Raw::RateLimited(DEFAULT_RETRY));
        assert_eq!(
            raw(200, Some("3"), r#"{"ok":false,"error":"ratelimited"}"#),
            Raw::RateLimited(Duration::from_secs(3))
        );
    }

    #[test]
    fn a_rejected_bot_token_is_not_an_ordinary_refusal() {
        for code in ["invalid_auth", "token_revoked", "token_expired"] {
            let body = format!(r#"{{"ok":false,"error":"{code}"}}"#);
            assert_eq!(raw(200, None, &body), Raw::TokenRejected, "{code}");
        }
        for code in [
            "not_authed",
            "account_inactive",
            "missing_scope",
            "channel_not_found",
            "invalid_blocks",
        ] {
            let body = format!(r#"{{"ok":false,"error":"{code}"}}"#);
            assert_eq!(raw(200, None, &body), Raw::Error(code.into()), "{code}");
        }
        for status in [401, 403, 500, 502] {
            assert_eq!(
                raw(status, None, r#"{"ok":false,"error":"invalid_auth"}"#),
                Raw::Unknown,
                "{status}"
            );
        }
    }

    #[test]
    fn error_codes_are_reduced_to_a_safe_vocabulary() {
        for odd in ["Has Space", "UPPER", &"x".repeat(41), "a-b"] {
            let body = format!(r#"{{"ok":false,"error":"{odd}"}}"#);
            assert_eq!(
                raw(200, None, &body),
                Raw::Error("unknown_error".into()),
                "{odd}"
            );
        }
    }

    #[test]
    fn slack_base_url_accepts_only_clean_https_slack_hosts() {
        assert_eq!(
            slack_base_url("https://acme.slack.com/").as_deref(),
            Some("https://acme.slack.com/")
        );
        assert_eq!(
            slack_base_url("https://Acme-Org.Enterprise.Slack.COM").as_deref(),
            Some("https://acme-org.enterprise.slack.com/")
        );
        assert_eq!(
            slack_base_url("https://slack.com/").as_deref(),
            Some("https://slack.com/")
        );
        assert_eq!(
            slack_base_url("https://agency.slack-gov.com/").as_deref(),
            Some("https://agency.slack-gov.com/")
        );
        for bad in [
            "",
            "http://acme.slack.com/",
            "https://evil.example/",
            "https://slack.com.evil.example/",
            "https://acme.slack.com/extra",
            "https://acme.slack.com/?q=1",
            "https://acme.slack.com:443/",
            "https://user@acme.slack.com/",
            "https://-bad.slack.com/",
            "https://acme..slack.com/",
            "https://acme.slack.com|<script>",
        ] {
            assert_eq!(slack_base_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn file_url_allowed_pins_files_slack_com_in_production_and_same_origin_in_tests() {
        let prod = SlackApi::new(None);
        assert!(prod.file_url_allowed("https://files.slack.com/files-pri/T1-F1/a.png"));
        assert!(prod.file_url_allowed("https://FILES.SLACK.COM/files-tmb/T1-F1/a_1024.png"));
        for bad in [
            "http://files.slack.com/files-pri/T1-F1/a.png",
            "https://files.slack.com:8443/files-pri/T1-F1/a.png",
            "https://user@files.slack.com/files-pri/T1-F1/a.png",
            "https://slack.com/files-pri/T1-F1/a.png",
            "https://files.slack.com.evil.example/a.png",
            "https://evil.example/a.png",
            "not-a-url",
        ] {
            assert!(!prod.file_url_allowed(bad), "{bad}");
        }
        let local = SlackApi::new(Some("http://127.0.0.1:41234/api/"));
        assert!(local.file_url_allowed("http://127.0.0.1:41234/files/a.png"));
        assert!(!local.file_url_allowed("http://127.0.0.1:41235/files/a.png"));
        assert!(!local.file_url_allowed("https://files.slack.com/files-pri/T1-F1/a.png"));
    }
}
