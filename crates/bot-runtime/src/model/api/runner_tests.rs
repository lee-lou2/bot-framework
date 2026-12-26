//! Unit tests for `ApiRunner` status classification, retry backoff, and transport fault boundaries.

use super::{
    ApiClient, ApiEndpoint, ApiKind, ApiRunner, ApiSettings, Fault, LimitField, ModelError,
    known_error_type, status_error,
};
use crate::model::{
    Limits, Message, ModelRequest, ModelRunner, ModelStep, Role, api::transport::ERROR_BODY_MAX,
};
use bot_core::id::{Attempt, ClaimEpoch, Generation, ProfileId, RunId};
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

#[test]
fn known_error_type_only_returns_allowlisted_classifications() {
    assert_eq!(
        known_error_type(
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"secret-body"}}"#
        ),
        "invalid_request_error"
    );
    assert_eq!(
        known_error_type(br#"{"error":{"code":"insufficient_quota"}}"#),
        "insufficient_quota"
    );
    assert_eq!(
        known_error_type(br#"{"error":{"type":"sk-leaked-secret","code":"arbitrary_text"}}"#),
        "unknown"
    );
    assert_eq!(known_error_type(b"not json"), "unknown");
}

async fn serve_once(status: &str, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req).await;
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
    });
    format!("http://{addr}/v1/messages")
}

#[tokio::test]
async fn non_2xx_error_body_is_read_bounded_and_classified() {
    let client = ApiClient::new(true).unwrap();
    let url = serve_once(
        "400 Bad Request",
        br#"{"type":"error","error":{"type":"invalid_request_error","message":"sensitive-prompt"}}"#
            .to_vec(),
    )
    .await;
    let answer = client
        .post(&url, vec![], b"{}".to_vec(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(answer.status, 400);
    assert_eq!(
        status_error(answer.status, &answer.body),
        Some(ModelError::Failed {
            code: "upstream_rejected",
            transient: false,
        })
    );
    assert_eq!(known_error_type(&answer.body), "invalid_request_error");

    let mut big = vec![b' '; ERROR_BODY_MAX + 4096];
    big.extend_from_slice(br#"{"error":{"type":"invalid_request_error"}}"#);
    let url = serve_once("400 Bad Request", big).await;
    let answer = client
        .post(&url, vec![], b"{}".to_vec(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(answer.status, 400);
    assert_eq!(answer.body.len(), ERROR_BODY_MAX);
    assert_eq!(known_error_type(&answer.body), "unknown");
}

#[test]
fn credit_balance_400_maps_to_non_retryable_quota_exhausted() {
    assert_eq!(
        status_error(
            400,
            br#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#
        ),
        Some(ModelError::Failed {
            code: "quota_exhausted",
            transient: false,
        })
    );
}

async fn serve_sequence(
    responses: Vec<(&'static str, &'static str, &'static str)>,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    tokio::spawn(async move {
        for (status, extra_hdr, body) in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(body.as_bytes()).await;
        }
    });
    (format!("http://{addr}"), hits)
}

fn dummy_request(total: Duration) -> ModelRequest {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    ModelRequest {
        attempt: Attempt {
            profile: ProfileId("p1".into()),
            run: RunId("r1".into()),
            claim: Some(ClaimEpoch(1)),
            generation: Generation(1),
        },
        model: "sonnet".to_owned(),
        system: "sys".to_owned(),
        conversation: vec![Message {
            role: Role::User,
            speaker: None,
            text: "hi".to_owned(),
            images: Vec::new(),
        }],
        tools: Vec::new(),
        exchanges: Vec::new(),
        limits: Limits {
            total,
            idle: Duration::from_secs(5),
            ..Limits::default()
        },
        cancel: rx,
        builtin: BTreeSet::new(),
        relay: None,
        session: None,
    }
}

struct AlwaysActive;
impl bot_core::active::ActiveCheck for AlwaysActive {
    fn verify(&self) -> bot_core::port::Reply<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

struct EmptyProfileSecrets;
impl bot_core::port::ProfileSecrets for EmptyProfileSecrets {
    fn resolve(
        &self,
        _name: bot_core::id::SecretName,
    ) -> bot_core::port::Reply<'_, bot_core::port::SecretValue> {
        Box::pin(async { Err(bot_core::port::Error::Missing) })
    }
}

struct EmptySecrets;
impl bot_core::port::SecretStore for EmptySecrets {
    fn for_profile(
        &self,
        _profile: bot_core::id::ProfileId,
    ) -> bot_core::port::Reply<'_, Box<dyn bot_core::port::ProfileSecrets>> {
        Box::pin(async {
            Ok(Box::new(EmptyProfileSecrets) as Box<dyn bot_core::port::ProfileSecrets>)
        })
    }
}

fn test_runner(base: &str) -> ApiRunner {
    let settings = ApiSettings {
        kind: ApiKind::Anthropic,
        endpoint: ApiEndpoint::parse(base).unwrap(),
        model: "test-model".to_owned(),
        secret: None,
        auth: None,
        max_tokens: Some(128),
        limit_field: LimitField::MaxTokens,
        effort: None,
        cache_session: false,
    };
    ApiRunner::new(settings, Arc::new(EmptySecrets), Arc::new(AlwaysActive)).unwrap()
}

#[tokio::test]
async fn api_runner_retries_transient_502_503_504_and_429_then_succeeds() {
    let ok_body = r#"{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;
    let (base, hits) = serve_sequence(vec![
        (
            "503 Service Unavailable",
            "",
            r#"{"error":{"type":"overloaded_error"}}"#,
        ),
        (
            "429 Too Many Requests",
            "Retry-After: 1\r\n",
            r#"{"error":{"type":"rate_limit_error"}}"#,
        ),
        ("200 OK", "", ok_body),
    ])
    .await;
    let runner = test_runner(&base);
    let step = runner
        .step(dummy_request(Duration::from_secs(15)))
        .await
        .unwrap();
    assert!(matches!(step, ModelStep::Final { ref text, .. } if text == "ok"));
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    let (base2, hits2) = serve_sequence(vec![
        ("502 Bad Gateway", "", r#"{"error":{"type":"api_error"}}"#),
        (
            "504 Gateway Timeout",
            "",
            r#"{"error":{"type":"api_error"}}"#,
        ),
        ("200 OK", "", ok_body),
    ])
    .await;
    let runner2 = test_runner(&base2);
    let step2 = runner2
        .step(dummy_request(Duration::from_secs(15)))
        .await
        .unwrap();
    assert!(matches!(step2, ModelStep::Final { ref text, .. } if text == "ok"));
    assert_eq!(hits2.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn api_runner_does_not_retry_quota_exhausted_or_400() {
    let (base, hits) = serve_sequence(vec![
        (
            "429 Too Many Requests",
            "",
            r#"{"error":{"type":"insufficient_quota"}}"#,
        ),
        ("200 OK", "", "{}"),
    ])
    .await;
    let runner = test_runner(&base);
    let err = runner
        .step(dummy_request(Duration::from_secs(15)))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ModelError::Failed {
            code: "quota_exhausted",
            transient: false,
        }
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let (base2, hits2) = serve_sequence(vec![
        (
            "400 Bad Request",
            "",
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low"}}"#,
        ),
        ("200 OK", "", "{}"),
    ])
    .await;
    let runner2 = test_runner(&base2);
    let err2 = runner2
        .step(dummy_request(Duration::from_secs(15)))
        .await
        .unwrap_err();
    assert_eq!(
        err2,
        ModelError::Failed {
            code: "quota_exhausted",
            transient: false,
        }
    );
    assert_eq!(hits2.load(Ordering::SeqCst), 1);

    let (base3, hits3) = serve_sequence(vec![
        (
            "429 Too Many Requests",
            "",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"Your credit balance is too low to access the API."}}"#,
        ),
        ("200 OK", "", "{}"),
    ])
    .await;
    let runner3 = test_runner(&base3);
    let err3 = runner3
        .step(dummy_request(Duration::from_secs(15)))
        .await
        .unwrap_err();
    assert_eq!(
        err3,
        ModelError::Failed {
            code: "quota_exhausted",
            transient: false,
        }
    );
    assert_eq!(hits3.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transport_classifies_connect_vs_post_send_close_and_only_connect_retries() {
    // 1. Premature close after reading request classifies as Fault::Body and must NOT retry.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            drop(stream);
        }
    });
    let client = ApiClient::new(true).unwrap();
    let err = client
        .post(
            &format!("http://{addr}/v1/messages"),
            vec![],
            b"{}".to_vec(),
            Duration::from_secs(5),
        )
        .await
        .err()
        .expect("premature close must fail");
    assert_eq!(err, Fault::Body);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let runner = test_runner(&format!("http://{addr}"));
    let err = runner
        .step(dummy_request(Duration::from_secs(15)))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ModelError::Failed {
            code: "network",
            transient: true,
        }
    );
    // 1 hit from ApiClient::post above + exactly 1 hit from ApiRunner (no retry on Fault::Body).
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // 2. Refused TCP connect classifies as Fault::Connect and retries when headroom allows.
    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let connect_err = client
        .post(
            &format!("http://{closed_addr}/v1/messages"),
            vec![],
            b"{}".to_vec(),
            Duration::from_secs(5),
        )
        .await
        .err()
        .expect("closed port must fail");
    assert_eq!(connect_err, Fault::Connect);

    let runner_closed = test_runner(&format!("http://{closed_addr}"));
    let started = std::time::Instant::now();
    let err = runner_closed
        .step(dummy_request(Duration::from_secs(15)))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ModelError::Failed {
            code: "network",
            transient: true,
        }
    );
    // 2 retries with base delays 400ms + 1200ms => at least 1.5s elapsed.
    assert!(
        started.elapsed() >= Duration::from_millis(1_500),
        "Fault::Connect should retry with backoff; elapsed={:?}",
        started.elapsed()
    );
}
