//! HTTP/HTTPS POST transport for observability exporters with localhost loopback pinning and fixed error codes.
//! Plain `http://` uses raw `TcpStream`; `https://` uses `reqwest` without redirects, retries, or connection pooling.

use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
    redirect::Policy,
};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scheme {
    Http,
    Https,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub scheme: Scheme,
    pub host: String,
    pub port: u16,
    pub path: String,
}

fn host_ok(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 253
        && h.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

fn is_localhost_host(host: &str) -> bool {
    let name = host.to_ascii_lowercase();
    name == "localhost" || name.ends_with(".localhost")
}

fn loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.is_loopback(),
            None => v6.is_loopback(),
        },
    }
}

fn local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => local_ip(IpAddr::V4(v4)),
            None => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
        },
    }
}

impl Target {
    pub(crate) fn parse_with_default(url: &str, default_path: &str) -> Result<Self, &'static str> {
        let (scheme, default_port, rest) = if let Some(rest) = url.strip_prefix("https://") {
            (Scheme::Https, 443, rest)
        } else if let Some(rest) = url.strip_prefix("http://") {
            (Scheme::Http, 80, rest)
        } else {
            return Err("only http:// and https:// URLs are supported");
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, default_path),
        };
        if path.contains(['?', '#', ' '])
            || path.bytes().any(|b| b < 0x20 || b == 0x7f)
            || authority.contains('@')
        {
            return Err("URL must not contain userinfo, query, fragment, or control characters");
        }
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, tail) = v6.split_once(']').ok_or("invalid IPv6 address")?;
            if h.parse::<Ipv6Addr>().is_err() {
                return Err("invalid IPv6 address");
            }
            let port = if tail.is_empty() {
                None
            } else if let Some(p) = tail.strip_prefix(':') {
                Some(p)
            } else {
                return Err("invalid IPv6 address");
            };
            (h, port)
        } else {
            let (h, port) = match authority.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            };
            if !host_ok(h) {
                return Err("invalid host");
            }
            (h, port)
        };
        let port = match port {
            Some(p) => p
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or("invalid port")?,
            None => default_port,
        };
        Ok(Self {
            scheme,
            host: host.to_owned(),
            port,
            path: path.to_owned(),
        })
    }

    pub(crate) fn stays_local(&self) -> bool {
        match self.host.parse::<IpAddr>() {
            Ok(ip) => local_ip(ip),
            Err(_) => is_localhost_host(&self.host),
        }
    }

    pub(crate) fn is_loopback(&self) -> bool {
        match self.host.parse::<IpAddr>() {
            Ok(ip) => loopback_ip(ip),
            Err(_) => is_localhost_host(&self.host),
        }
    }

    /// Pins `localhost` and `*.localhost` to loopback addresses without consulting the OS resolver.
    pub(crate) fn dial(&self) -> Option<Vec<SocketAddr>> {
        match self.host.parse::<IpAddr>() {
            Ok(ip) => Some(vec![SocketAddr::new(ip, self.port)]),
            Err(_) if is_localhost_host(&self.host) => Some(vec![
                SocketAddr::new(Ipv4Addr::LOCALHOST.into(), self.port),
                SocketAddr::new(Ipv6Addr::LOCALHOST.into(), self.port),
            ]),
            Err(_) => None,
        }
    }

    pub(crate) fn origin(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub(crate) fn url(&self) -> String {
        let prefix = match self.scheme {
            Scheme::Http => "http",
            Scheme::Https => "https",
        };
        format!("{prefix}://{}{}", self.origin(), self.path)
    }
}

/// Transport-owned headers rejected from user config to prevent duplication and request smuggling.
pub(crate) fn is_reserved_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host" | "content-length" | "content-type" | "transfer-encoding" | "connection"
    )
}

pub(crate) fn header_ok(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !is_reserved_header(name)
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        && value.len() <= 4096
        && value
            .bytes()
            .all(|c| c == b'\t' || (0x20..0x7f).contains(&c))
}

/// DNS resolver for `https://` that pins `localhost` and `*.localhost` to loopback without OS resolution.
struct LoopbackPinResolver;

impl Resolve for LoopbackPinResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            if is_localhost_host(&host) {
                let addrs = [
                    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0),
                    SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 0),
                ];
                return Ok(Box::new(addrs.into_iter()) as Addrs);
            }
            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            Ok(Box::new(resolved.into_iter()) as Addrs)
        })
    }
}

#[derive(Clone)]
struct HttpsPair {
    remote: reqwest::Client,
    local: reqwest::Client,
}

#[derive(Clone)]
pub(crate) struct Client {
    https: Option<HttpsPair>,
}

impl Client {
    pub(crate) fn for_targets<'a>(
        targets: impl IntoIterator<Item = &'a Target>,
    ) -> Result<Self, String> {
        if targets.into_iter().any(|t| t.scheme == Scheme::Https) {
            Self::build(None)
        } else {
            Ok(Self { https: None })
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn with_root_pem(pem: &[u8]) -> Result<Self, String> {
        let cert = reqwest::Certificate::from_pem(pem)
            .map_err(|_| "failed to parse test TLS certificate".to_owned())?;
        Self::build(Some(cert))
    }

    fn build(extra_root: Option<reqwest::Certificate>) -> Result<Self, String> {
        let make = |no_proxy: bool| {
            let mut builder = reqwest::Client::builder()
                .redirect(Policy::none())
                .retry(reqwest::retry::never())
                .pool_max_idle_per_host(0)
                .user_agent(concat!("bot/", env!("CARGO_PKG_VERSION")))
                .dns_resolver(Arc::new(LoopbackPinResolver));
            if no_proxy {
                builder = builder.no_proxy();
            }
            if let Some(cert) = extra_root.clone() {
                builder = builder.add_root_certificate(cert);
            }
            builder.build().map_err(|_| {
                "failed to initialize observability HTTPS client (check CA certificates)".to_owned()
            })
        };
        Ok(Self {
            https: Some(HttpsPair {
                remote: make(false)?,
                local: make(true)?,
            }),
        })
    }
}

const MAX_RESP_BYTES: usize = 64 * 1024;
const MAX_HEAD_BYTES: usize = 8 * 1024;

pub(crate) struct HttpAnswer {
    pub(crate) content_type: Option<String>,
    pub(crate) body: Vec<u8>,
}

impl Client {
    pub(crate) async fn post(
        &self,
        t: &Target,
        content_type: &str,
        headers: &[(String, String)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<(), &'static str> {
        self.post_raw(t, content_type, headers, body, timeout)
            .await
            .map(|_| ())
    }

    pub(crate) async fn post_otlp(
        &self,
        t: &Target,
        content_type: &str,
        headers: &[(String, String)],
        body: &[u8],
        timeout: Duration,
        rejected_keys: (&str, &str),
    ) -> Result<u64, &'static str> {
        let answer = self
            .post_raw(t, content_type, headers, body, timeout)
            .await?;
        super::proto::rejected_count(
            &answer.body,
            answer.content_type.as_deref(),
            rejected_keys.0,
            rejected_keys.1,
        )
    }

    async fn post_raw(
        &self,
        t: &Target,
        content_type: &str,
        headers: &[(String, String)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpAnswer, &'static str> {
        match t.scheme {
            Scheme::Http => post_plain_http(t, content_type, headers, body, timeout).await,
            Scheme::Https => {
                self.post_https(t, content_type, headers, body, timeout)
                    .await
            }
        }
    }

    async fn post_https(
        &self,
        t: &Target,
        content_type: &str,
        headers: &[(String, String)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpAnswer, &'static str> {
        let Some(pair) = &self.https else {
            return Err("config");
        };
        let mut map = HeaderMap::new();
        let ct = HeaderValue::from_str(content_type).map_err(|_| "config")?;
        map.insert(CONTENT_TYPE, ct);
        for (k, v) in headers {
            if !header_ok(k, v) {
                return Err("config");
            }
            let name = HeaderName::from_bytes(k.as_bytes()).map_err(|_| "config")?;
            let mut val = HeaderValue::from_str(v).map_err(|_| "config")?;
            val.set_sensitive(true);
            map.append(name, val);
        }
        let client = if t.stays_local() {
            &pair.local
        } else {
            &pair.remote
        };
        let req = client
            .post(t.url())
            .headers(map)
            .timeout(timeout)
            .body(body.to_vec());
        tokio::time::timeout(timeout, async {
            let mut resp = match req.send().await {
                Ok(resp) if resp.status().is_success() => resp,
                Ok(_) => return Err("status"),
                Err(err) if err.is_timeout() => return Err("timeout"),
                Err(err) if err.is_connect() => return Err("connect"),
                Err(_) => return Err("io"),
            };
            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let mut out = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(|_| "io")? {
                if out.len() + chunk.len() > MAX_RESP_BYTES {
                    return Err("invalid_response");
                }
                out.extend_from_slice(&chunk);
            }
            Ok(HttpAnswer {
                content_type,
                body: out,
            })
        })
        .await
        .unwrap_or(Err("timeout"))
    }
}

async fn post_plain_http(
    t: &Target,
    content_type: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout: Duration,
) -> Result<HttpAnswer, &'static str> {
    for (k, v) in headers {
        if !header_ok(k, v) {
            return Err("config");
        }
    }
    tokio::time::timeout(timeout, async {
        let mut s = match t.dial() {
            Some(addrs) => TcpStream::connect(&addrs[..]).await,
            None => TcpStream::connect((t.host.as_str(), t.port)).await,
        }
        .map_err(|_| "connect")?;
        let mut head = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            t.path,
            t.origin(),
            content_type,
            body.len()
        );
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        s.write_all(head.as_bytes()).await.map_err(|_| "io")?;
        s.write_all(body).await.map_err(|_| "io")?;
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 1024]);
        let head_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if buf.len() >= MAX_HEAD_BYTES {
                return Err("io");
            }
            match s.read(&mut chunk).await {
                Ok(0) | Err(_) => return Err("io"),
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let code = match parse_status_line(&buf[..head_end + 2]) {
            Some(c @ 200..=299) => c,
            Some(_) => return Err("status"),
            None => return Err("io"),
        };
        let (resp_ct, content_len, chunked) = parse_resp_headers(&buf[..head_end]);
        let mut body_buf = buf[head_end + 4..].to_vec();
        if code == 204 || content_len == Some(0) {
            return Ok(HttpAnswer {
                content_type: resp_ct,
                body: Vec::new(),
            });
        }
        if body_buf.len() > MAX_RESP_BYTES {
            return Err("invalid_response");
        }
        if let Some(expected) = content_len {
            if expected > MAX_RESP_BYTES {
                return Err("invalid_response");
            }
            while body_buf.len() < expected {
                match s.read(&mut chunk).await {
                    Ok(0) | Err(_) => return Err("io"),
                    Ok(n) => {
                        let take = n.min(expected - body_buf.len());
                        body_buf.extend_from_slice(&chunk[..take]);
                    }
                }
            }
            body_buf.truncate(expected);
        } else {
            loop {
                match s.read(&mut chunk).await {
                    Ok(0) => break,
                    Err(_) => return Err("io"),
                    Ok(n) => {
                        if body_buf.len() + n > MAX_RESP_BYTES {
                            return Err("invalid_response");
                        }
                        body_buf.extend_from_slice(&chunk[..n]);
                    }
                }
            }
            if chunked {
                body_buf = decode_chunked(&body_buf).ok_or("invalid_response")?;
            }
        }
        Ok(HttpAnswer {
            content_type: resp_ct,
            body: body_buf,
        })
    })
    .await
    .unwrap_or(Err("timeout"))
}

fn parse_resp_headers(head: &[u8]) -> (Option<String>, Option<usize>, bool) {
    let text = String::from_utf8_lossy(head);
    let (mut ct, mut len, mut chunked) = (None, None, false);
    for line in text.split("\r\n").skip(1) {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let val = val.trim();
        if name.eq_ignore_ascii_case("content-type") {
            ct = Some(val.to_owned());
        } else if name.eq_ignore_ascii_case("content-length") {
            len = val.parse::<usize>().ok();
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    (ct, if chunked { None } else { len }, chunked)
}

fn decode_chunked(mut raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let end = raw.windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(&raw[..end]).ok()?;
        let size_hex = size_line.split(';').next()?.trim();
        let size = usize::from_str_radix(size_hex, 16).ok()?;
        raw = &raw[end + 2..];
        if size == 0 {
            return Some(out);
        }
        if raw.len() < size + 2 || out.len() + size > MAX_RESP_BYTES {
            return None;
        }
        out.extend_from_slice(&raw[..size]);
        if &raw[size..size + 2] != b"\r\n" {
            return None;
        }
        raw = &raw[size + 2..];
    }
}

/// Parses an RFC 9112 status line (`HTTP/1.x <code>[ reason]\r\n`), allowing an empty reason phrase.
fn parse_status_line(buf: &[u8]) -> Option<u16> {
    let end = buf.windows(2).position(|w| w == b"\r\n")?;
    let line = String::from_utf8_lossy(&buf[..end]);
    if !line.starts_with("HTTP/1.") {
        return None;
    }
    let code = line.split_ascii_whitespace().nth(1)?;
    (code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()))
        .then(|| code.parse::<u16>().ok())
        .flatten()
}

#[cfg(test)]
mod tests;
