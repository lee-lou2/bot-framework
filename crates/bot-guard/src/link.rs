//! URL / link allowlist and normalization guard rejecting unauthorized hosts and malformed links.

use crate::{Severity, Violation, fact::TrustedCorpus, normalize::NormalizedText};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

fn url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)(?:https?://|\bwww\.)[^\s<>'"]+"#).expect("url regex"))
}

/// One spelling per address: lowercase scheme and host, and `https://` in front of a bare `www.`.
pub(crate) fn canonical(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("https".to_owned(), url),
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, path) = rest.split_at(end);
    format!("{scheme}://{}{path}", host.to_ascii_lowercase())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LinkConfig {
    /// Exact hosts or domain suffixes permitted (e.g. `"example.com"` permits `example.com` and `*.example.com`).
    #[serde(default)]
    pub allowed_host_suffixes: Vec<String>,
    /// When true, URLs appearing verbatim in `TrustedCorpus` are permitted even outside static suffixes.
    #[serde(default = "default_true")]
    pub allow_grounded_urls: bool,
    /// When true, ALL inline URLs are blocked regardless of allowlist (e.g. channels that forbid links).
    #[serde(default)]
    pub forbid_all_links: bool,
}

fn default_true() -> bool {
    true
}

/// Scans outbound text for forbidden, ungrounded, or malformed URLs.
pub fn scan_links(
    norm: &NormalizedText,
    corpus: &TrustedCorpus,
    cfg: &LinkConfig,
) -> Vec<Violation> {
    if !cfg.forbid_all_links && cfg.allowed_host_suffixes.is_empty() && !cfg.allow_grounded_urls {
        return Vec::new();
    }
    let mut out = Vec::new();
    for m in url_re().find_iter(&norm.clean) {
        let trimmed = m
            .as_str()
            .trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']']);
        let cleaned = canonical(trimmed);
        let cleaned = cleaned.as_str();
        if cfg.forbid_all_links {
            out.push(Violation {
                code: "forbidden_link".to_owned(),
                severity: Severity::Hard,
                detail: host_preview(cleaned),
                rewrite_hint: "Do not include raw URLs or links in the reply.".to_owned(),
            });
            break;
        }
        if cleaned.contains('\\') || cleaned.chars().any(char::is_control) {
            out.push(Violation {
                code: "malformed_link".to_owned(),
                severity: Severity::Hard,
                detail: "malformed_url".to_owned(),
                rewrite_hint: "Remove malformed URLs.".to_owned(),
            });
            continue;
        }
        if cfg.allow_grounded_urls && corpus.has_url(cleaned) {
            continue;
        }
        let Some(host) = extract_host(cleaned) else {
            out.push(Violation {
                code: "malformed_link".to_owned(),
                severity: Severity::Hard,
                detail: "unparseable_host".to_owned(),
                rewrite_hint: "Remove invalid URLs.".to_owned(),
            });
            continue;
        };
        let allowed = cfg.allowed_host_suffixes.iter().any(|suffix| {
            let s = suffix.trim().trim_start_matches('.').to_ascii_lowercase();
            !s.is_empty() && (host == s || host.ends_with(&format!(".{s}")))
        });
        if !allowed {
            out.push(Violation {
                code: "unapproved_link".to_owned(),
                severity: Severity::Hard,
                detail: format!("host:{host}"),
                rewrite_hint: "Use only verified or allowlisted links.".to_owned(),
            });
        }
    }
    out
}

fn extract_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.contains('@') || authority.is_empty() {
        return None;
    }
    let host = authority.split(':').next()?.to_ascii_lowercase();
    (!host.is_empty() && host.contains('.')).then_some(host)
}

fn host_preview(url: &str) -> String {
    extract_host(url).unwrap_or_else(|| "url".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letter_case_and_a_missing_scheme_do_not_get_a_link_past_the_guard() {
        let mut corpus = TrustedCorpus::default();
        corpus.add_trusted_tool_result(
            "See https://Shop.example.net/Item?id=1 and www.docs.example/a",
        );
        let cfg = LinkConfig {
            allowed_host_suffixes: vec!["example.com".into()],
            allow_grounded_urls: true,
            forbid_all_links: false,
        };
        let codes = |text: &str| -> Vec<String> {
            let found = scan_links(&NormalizedText::from_raw(text), &corpus, &cfg);
            found.into_iter().map(|v| v.code).collect()
        };
        for text in [
            "HTTPS://evil.example.org/collect?d=1",
            "Http://evil.example.org",
            "www.evil.example.org/x",
            "WWW.evil.example.org",
        ] {
            assert_eq!(codes(text), ["unapproved_link"], "{text}");
        }
        for text in [
            "HTTPS://Help.Example.com/faq",
            "www.example.com",
            "HTTPS://shop.example.net/Item?id=1",
            "https://www.docs.example/a",
            "awww.that is fine",
        ] {
            assert!(codes(text).is_empty(), "{text}");
        }
    }
}
