use super::*;

fn target(url: &str) -> Target {
    Target::parse_with_default(url, "/v1/traces").expect("valid")
}

fn addrs(list: &[&str]) -> Option<Vec<SocketAddr>> {
    Some(list.iter().map(|a| a.parse().expect("addr")).collect())
}

#[test]
fn http_and_https_endpoints_are_accepted_and_bad_shapes_are_refused() {
    let t = target("http://127.0.0.1:4318/v1/traces");
    assert_eq!(
        (t.scheme, t.host.as_str(), t.port, t.path.as_str()),
        (Scheme::Http, "127.0.0.1", 4318, "/v1/traces")
    );
    let tls = target("https://cloud.langfuse.com/api/public/otel/v1/traces");
    assert_eq!(
        (tls.scheme, tls.host.as_str(), tls.port, tls.path.as_str()),
        (
            Scheme::Https,
            "cloud.langfuse.com",
            443,
            "/api/public/otel/v1/traces"
        )
    );
    assert_eq!(target("https://api.smith.langchain.com").path, "/v1/traces");
    assert_eq!(target("http://collector.internal").port, 80);
    let v6 = target("http://[::1]:4318/x");
    assert_eq!(
        (v6.host.as_str(), v6.origin().as_str()),
        ("::1", "[::1]:4318")
    );
    let v6_default = target("https://[::1]/v1/traces");
    assert_eq!((v6_default.host.as_str(), v6_default.port), ("::1", 443));
    for bad in [
        "ftp://x",
        "collector:4318",
        "http://",
        "https://",
        "http://user:pw@collector:4318",
        "https://key@o0.ingest.sentry.io/1",
        "http://collector:0",
        "http://collector:99999",
        "http://collector:4318/v1/traces?x=1",
        "https://collector:4318/v1/traces#frag",
        "http://col lector:4318",
        "http://[::1",
        "https://[::1]garbage/v1/traces",
        "http://a:b:4318/v1",
        "https://[not-ipv6]:443/v1",
        "http://[::1]:/v1",
    ] {
        assert!(
            Target::parse_with_default(bad, "/v1/traces").is_err(),
            "{bad}"
        );
    }
}

#[test]
fn localhost_names_are_dialed_at_loopback_without_asking_the_resolver() {
    for url in [
        "http://localhost:4318/v1/traces",
        "http://LOCALHOST:4318",
        "http://collector.localhost:4318",
        "https://a.b.c.LocalHost:4318",
    ] {
        let t = target(url);
        assert!(t.stays_local() && t.is_loopback(), "{url}");
        assert_eq!(
            t.dial(),
            addrs(&["127.0.0.1:4318", "[::1]:4318"]),
            "{url}: pinned to loopback (IPv4 first)"
        );
    }
    let t = target("http://Collector.localhost:4318/x");
    assert_eq!(t.origin(), "Collector.localhost:4318");
}

#[test]
fn ip_literals_are_dialed_exactly_as_written_and_other_names_are_left_to_the_resolver() {
    for (url, expected) in [
        ("http://127.0.0.1:4318", "127.0.0.1:4318"),
        ("http://10.1.2.3:80", "10.1.2.3:80"),
        ("http://203.0.113.7:9", "203.0.113.7:9"),
        ("http://[::1]:4318", "[::1]:4318"),
        ("http://[fd00::1]:4318", "[fd00::1]:4318"),
    ] {
        assert_eq!(target(url).dial(), addrs(&[expected]), "{url}");
    }
    for url in [
        "http://collector.example.com:4318",
        "http://otel-collector:4318",
        "http://127.0.0.1.example.com:4318",
        "http://notlocalhost:4318",
        "http://localhost.example.com:4318",
        "http://2130706433:4318",
    ] {
        let t = target(url);
        assert_eq!(t.dial(), None, "{url}");
        assert!(!t.stays_local(), "{url}");
    }
}

#[test]
fn header_names_and_values_cannot_smuggle_lines() {
    assert!(header_ok("Authorization", "Bearer abc"));
    assert!(header_ok("x-api-key", "k"));
    for (n, v) in [
        ("", "v"),
        ("a b", "v"),
        ("a:b", "v"),
        ("a", "v\r\nX: y"),
        ("a", "v\n"),
        ("a", "v\0"),
        ("a", "non-ASCII-€"),
        ("Host", "evil.example"),
        ("Content-Type", "text/plain"),
        ("Content-Length", "0"),
        ("Transfer-Encoding", "chunked"),
        ("Connection", "keep-alive"),
    ] {
        assert!(!header_ok(n, v), "{n:?}");
    }
}

#[tokio::test]
async fn plain_http_accepts_status_line_without_reason_phrase_and_rejects_non_http() {
    use tokio::net::TcpListener;

    async fn send(raw_reply: &'static [u8]) -> Result<(), &'static str> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req).await;
                let _ = s.write_all(raw_reply).await;
            }
        });
        let t =
            Target::parse_with_default(&format!("http://{addr}/v1/traces"), "/v1/traces").unwrap();
        post_plain_http(&t, "application/json", &[], b"{}", Duration::from_secs(5))
            .await
            .map(|_| ())
    }

    assert_eq!(
        send(b"HTTP/1.1 200\r\nContent-Length: 0\r\n\r\n").await,
        Ok(())
    );
    assert_eq!(
        send(b"HTTP/1.1 204 \r\nContent-Length: 0\r\n\r\n").await,
        Ok(())
    );
    assert_eq!(
        send(b"HTTP/1.1 503\r\nContent-Length: 0\r\n\r\n").await,
        Err("status")
    );
    assert_eq!(send(b"GARBAGE 200 OK\r\n\r\n").await, Err("io"));
    assert_eq!(send(b"HTTP/2 200\r\n\r\n").await, Err("io"));
}

#[tokio::test]
async fn post_otlp_reports_partial_success_and_rejects_oversized_response_body() {
    use tokio::net::TcpListener;

    async fn send_otlp(raw_reply: Vec<u8>) -> Result<u64, &'static str> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req).await;
                let _ = s.write_all(&raw_reply).await;
            }
        });
        let t =
            Target::parse_with_default(&format!("http://{addr}/v1/traces"), "/v1/traces").unwrap();
        Client::for_targets(std::iter::once(&t))
            .unwrap()
            .post_otlp(
                &t,
                "application/x-protobuf",
                &[],
                b"",
                Duration::from_secs(5),
                ("rejectedSpans", "rejected_spans"),
            )
            .await
    }

    let body = br#"{"partialSuccess":{"rejectedSpans":2,"errorMessage":"bad"}}"#;
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let mut full = reply.into_bytes();
    full.extend_from_slice(body);
    assert_eq!(send_otlp(full).await, Ok(2));

    // Chunked protobuf response with partial_success.rejected_spans = 4.
    let mut pb = Vec::new();
    super::super::proto::message(&mut pb, 1, |p| super::super::proto::number(p, 1, 4));
    let mut chunked = b"HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    chunked.extend_from_slice(format!("{:x}\r\n", pb.len()).as_bytes());
    chunked.extend_from_slice(&pb);
    chunked.extend_from_slice(b"\r\n0\r\n\r\n");
    assert_eq!(send_otlp(chunked).await, Ok(4));

    // Oversized body (>64 KiB) fails closed without unbounded allocation.
    let huge = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        MAX_RESP_BYTES + 10,
        " ".repeat(MAX_RESP_BYTES + 10)
    );
    assert_eq!(send_otlp(huge.into_bytes()).await, Err("invalid_response"));
}
