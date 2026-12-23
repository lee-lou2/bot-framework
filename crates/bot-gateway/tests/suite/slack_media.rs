//! Integration tests for Slack inbound inline image fetching, thread lookback, thumbnail fallback, and safety bounds.
use crate::support::*;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bot_core::media::extract_webhook_images;
use bot_gateway::{
    host::HostConfig,
    testing::slack::{Scripted, mention_frame},
};
use serde_json::{Value, json};

const PNG_1X1_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

fn png_1x1() -> Vec<u8> {
    B64.decode(PNG_1X1_B64).unwrap()
}

fn png_with_dims(w: u32, h: u32) -> Vec<u8> {
    let mut bytes = png_1x1();
    bytes[16..20].copy_from_slice(&w.to_be_bytes());
    bytes[20..24].copy_from_slice(&h.to_be_bytes());
    bytes
}

fn host_with_body_bytes(bytes: usize) -> HostConfig {
    HostConfig::from_json(&format!(
        r#"{{"slack": {{"workspaces": {{"home": {{"team_id": "T1", "app_id": "A1", "dm": true,
            "bot_token": "bot-token", "app_token": "app-token",
            "channels": {{"planning": "C1"}}}}}}}}, "limits": {{"per_principal_per_min": 50, "body_bytes": {bytes}}}}}"#
    ))
    .unwrap()
}

#[tokio::test]
async fn direct_and_image_only_slack_messages_attach_validated_inline_images() {
    let rig = rig_with(
        vec![personal()],
        default_secrets(),
        host_with_body_bytes(1024 * 1024),
        |_| {},
    )
    .await;
    assert!(rig.slack.connected().await);
    let url = rig.slack.serve_file("chart.png", "image/png", png_1x1());

    // Channel mention with attached image and text.
    rig.slack
        .push(json!({
            "type": "events_api",
            "envelope_id": "E1",
            "payload": {
                "team_id": "T1",
                "event_id": "Ev-E1",
                "event": {
                    "type": "app_mention",
                    "user": "U1",
                    "channel": "C1",
                    "ts": "100.000001",
                    "text": "<@UBOT> what is this?",
                    "files": [{
                        "id": "F1",
                        "mimetype": "image/png",
                        "size": 68,
                        "original_w": 1,
                        "original_h": 1,
                        "url_private_download": url,
                    }]
                }
            }
        }))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 1).await);

    // Image-only DM (empty text after stripping mention, with attached image).
    rig.slack
        .push(json!({
            "type": "events_api",
            "envelope_id": "E2",
            "payload": {
                "team_id": "T1",
                "event_id": "Ev-E2",
                "event": {
                    "type": "message",
                    "subtype": "file_share",
                    "channel_type": "im",
                    "user": "U1",
                    "channel": "D1",
                    "ts": "100.000002",
                    "text": "",
                    "files": [{
                        "id": "F2",
                        "mimetype": "image/png",
                        "size": 68,
                        "url_private_download": url,
                    }]
                }
            }
        }))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 2).await);

    let accepted = rig.store.accepted();
    assert_eq!(accepted.len(), 2);
    for rec in &accepted {
        let body: Value = serde_json::from_str(&rec.body).unwrap();
        let (_, images) = extract_webhook_images(&body).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/png");
        assert_eq!(images[0].data, PNG_1X1_B64);
    }
}

#[tokio::test]
async fn a_request_in_a_thread_brings_the_images_posted_there_before_and_after_the_bots_reply() {
    let rig = rig_with(
        vec![personal()],
        default_secrets(),
        host_with_body_bytes(1024 * 1024),
        |_| {},
    )
    .await;
    assert!(rig.slack.connected().await);
    let old_url = rig.slack.serve_file("old.png", "image/png", png_1x1());
    let fresh_url = rig.slack.serve_file("fresh.png", "image/png", png_1x1());
    rig.slack.script(
        "conversations.replies",
        Scripted::Json(json!({
            "ok": true,
            "messages": [
                {
                    "ts": "200.000001",
                    "user": "U1",
                    "text": "old screenshot",
                    "files": [{"id": "FOLD", "mimetype": "image/png", "url_private": old_url}]
                },
                {
                    "ts": "200.000002",
                    "user": "UBOT",
                    "text": "previous reply"
                },
                {
                    "ts": "200.000003",
                    "user": "U1",
                    "text": "exclude these",
                    "files": [{"id": "FNEW", "mimetype": "image/png", "url_private": fresh_url}]
                },
                {
                    "ts": "200.000004",
                    "user": "U1",
                    "text": "<@UBOT> run it"
                }
            ]
        })),
    );
    rig.slack
        .push(json!({
            "type": "events_api",
            "envelope_id": "E-THREAD",
            "payload": {
                "team_id": "T1",
                "event_id": "Ev-THREAD",
                "event": {
                    "type": "app_mention",
                    "user": "U1",
                    "channel": "C1",
                    "ts": "200.000004",
                    "thread_ts": "200.000001",
                    "text": "<@UBOT> run it"
                }
            }
        }))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 1).await);
    let accepted = rig.store.accepted();
    assert_eq!(accepted.len(), 1);
    let body: Value = serde_json::from_str(&accepted[0].body).unwrap();
    let (_, images) = extract_webhook_images(&body).unwrap();
    assert_eq!(
        images.len(),
        2,
        "a follow-up may still be about the first one"
    );
    assert_eq!(images[0].data, PNG_1X1_B64);
}

#[tokio::test]
async fn tall_image_falls_back_to_thumbnail_and_bad_or_oversized_body_degrades_gracefully() {
    let rig = rig_with(
        vec![personal()],
        default_secrets(),
        host_with_body_bytes(1024 * 1024),
        |_| {},
    )
    .await;
    assert!(rig.slack.connected().await);
    let tall_url = rig
        .slack
        .serve_file("tall.png", "image/png", png_with_dims(800, 9000));
    let thumb_url = rig.slack.serve_file("thumb.png", "image/png", png_1x1());
    let html_url = rig
        .slack
        .serve_file("login.png", "text/html", b"<html>login</html>".to_vec());

    // Original exceeds MAX_IMAGE_PX (without Slack metadata), so decoded-dimension check falls back to thumb_1024.
    rig.slack
        .push(json!({
            "type": "events_api",
            "envelope_id": "E-FALLBACK",
            "payload": {
                "team_id": "T1",
                "event_id": "Ev-FALLBACK",
                "event": {
                    "type": "app_mention",
                    "user": "U1",
                    "channel": "C1",
                    "ts": "300.000001",
                    "text": "<@UBOT> check tall",
                    "files": [{
                        "id": "FTALL",
                        "mimetype": "image/png",
                        "url_private_download": tall_url,
                        "thumb_1024": thumb_url,
                    }]
                }
            }
        }))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 1).await);

    // Untrusted external host + HTML login response must be ignored while still admitting message text.
    rig.slack
        .push(json!({
            "type": "events_api",
            "envelope_id": "E-DEGRADE",
            "payload": {
                "team_id": "T1",
                "event_id": "Ev-DEGRADE",
                "event": {
                    "type": "app_mention",
                    "user": "U1",
                    "channel": "C1",
                    "ts": "300.000002",
                    "text": "<@UBOT> still admit text",
                    "files": [
                        {
                            "id": "FEVIL",
                            "mimetype": "image/png",
                            "url_private_download": "https://evil.example/steal.png"
                        },
                        {
                            "id": "FHTML",
                            "mimetype": "image/png",
                            "url_private_download": html_url
                        }
                    ]
                }
            }
        }))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 2).await);

    let accepted = rig.store.accepted();
    assert_eq!(accepted.len(), 2);
    let body0: Value = serde_json::from_str(&accepted[0].body).unwrap();
    let (_, imgs0) = extract_webhook_images(&body0).unwrap();
    assert_eq!(imgs0.len(), 1);
    assert_eq!(imgs0[0].data, PNG_1X1_B64);

    let body1: Value = serde_json::from_str(&accepted[1].body).unwrap();
    let (_, imgs1) = extract_webhook_images(&body1).unwrap();
    assert!(imgs1.is_empty());
    let text = body1["text"].as_str().unwrap();
    assert!(text.starts_with("still admit text\n[Attachment: image/png · ref slack:home/FEVIL]"));
    assert!(
        text.contains("[2 of these images could not be shown to you;"),
        "{text}"
    );
    let first = body0["text"].as_str().unwrap();
    assert!(
        first.contains("ref slack:home/FTALL · shown as image 1 (reduced; small print"),
        "{first}"
    );
}

#[tokio::test]
async fn tight_body_limit_omits_image_instead_of_rejecting_and_non_members_make_zero_lookups() {
    let rig = rig_with(
        vec![personal()],
        default_secrets(),
        host_with_body_bytes(2_048),
        |_| {},
    )
    .await;
    assert!(rig.slack.connected().await);
    let large = [png_1x1(), vec![0; 3_000]].concat();
    let url = rig.slack.serve_file("large.png", "image/png", large);

    // An image that does not fit the request body is left out, and the text says so.
    rig.slack
        .push(json!({
            "type": "events_api",
            "envelope_id": "E-TIGHT",
            "payload": {
                "team_id": "T1",
                "event_id": "Ev-TIGHT",
                "event": {
                    "type": "app_mention",
                    "user": "U1",
                    "channel": "C1",
                    "ts": "400.000001",
                    "text": "<@UBOT> hello",
                    "files": [{"id": "F1", "mimetype": "image/png", "url_private": url}]
                }
            }
        }))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 1).await);

    // Unregistered non-member thread mention triggers zero `conversations.replies` calls.
    rig.slack
        .push(json!({
            "type": "events_api",
            "envelope_id": "E-STRANGER",
            "payload": {
                "team_id": "T1",
                "event_id": "Ev-STRANGER",
                "event": {
                    "type": "app_mention",
                    "user": "U999",
                    "channel": "C1",
                    "ts": "400.000002",
                    "thread_ts": "400.000001",
                    "text": "<@UBOT> hello"
                }
            }
        }))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 2).await);

    assert_eq!(rig.store.accepted().len(), 1);
    let body: Value = serde_json::from_str(&rig.store.accepted()[0].body).unwrap();
    let text = body["text"].as_str().unwrap();
    assert!(text.starts_with("hello\n[Attachment: "), "{text}");
    assert!(
        text.contains("[1 of these images could not be shown"),
        "{text}"
    );
    assert!(body.get("images").is_none());
    assert!(
        rig.slack.calls("conversations.replies").is_empty(),
        "unregistered non-member must never trigger conversations.replies"
    );
}

#[tokio::test]
async fn paginated_thread_id_only_stub_and_unreadable_dimensions_are_handled_safely() {
    let rig = rig_with(
        vec![personal()],
        default_secrets(),
        host_with_body_bytes(1024 * 1024),
        |_| {},
    )
    .await;
    assert!(rig.slack.connected().await);
    let page2_url = rig.slack.serve_file("p2.png", "image/png", png_1x1());
    let stub_url = rig.slack.serve_file("stub.png", "image/png", png_1x1());
    // Truncated PNG (magic bytes only, missing IHDR dimensions) must fail closed and fall back to thumb.
    let corrupt_url = rig.slack.serve_file(
        "corrupt.png",
        "image/png",
        vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A],
    );

    // 1. Paginated conversations.replies: page 1 has older messages + next_cursor, page 2 has the fresh image.
    rig.slack.script(
        "conversations.replies",
        Scripted::Json(json!({
            "ok": true,
            "messages": [
                {"ts": "500.000001", "user": "U1", "text": "root"},
                {"ts": "500.000002", "user": "UBOT", "text": "older reply"}
            ],
            "response_metadata": {"next_cursor": "cur-2"}
        })),
    );
    rig.slack.script(
        "conversations.replies",
        Scripted::Json(json!({
            "ok": true,
            "messages": [
                {"ts": "500.000099", "user": "U1", "files": [{"id": "FP2", "mimetype": "image/png", "url_private": page2_url}]},
                {"ts": "500.000100", "user": "U1", "text": "<@UBOT> check page 2"}
            ],
            "response_metadata": {"next_cursor": ""}
        })),
    );
    rig.slack
        .push(json!({
            "type": "events_api",
            "envelope_id": "E-PAGE2",
            "payload": {
                "team_id": "T1",
                "event_id": "Ev-PAGE2",
                "event": {
                    "type": "app_mention",
                    "user": "U1",
                    "channel": "C1",
                    "ts": "500.000100",
                    "thread_ts": "500.000001",
                    "text": "<@UBOT> check page 2"
                }
            }
        }))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 1).await);

    // 2. ID-only file stub in event triggers `files.info`, and unreadable-dimension original falls back to thumb.
    rig.slack.script(
        "files.info",
        Scripted::Json(json!({
            "ok": true,
            "file": {
                "id": "FSTUB",
                "mimetype": "image/png",
                "url_private_download": corrupt_url,
                "thumb_1024": stub_url
            }
        })),
    );
    rig.slack
        .push(json!({
            "type": "events_api",
            "envelope_id": "E-STUB",
            "payload": {
                "team_id": "T1",
                "event_id": "Ev-STUB",
                "event": {
                    "type": "app_mention",
                    "user": "U1",
                    "channel": "C1",
                    "ts": "500.000200",
                    "text": "<@UBOT> check stub",
                    "files": [{"id": "FSTUB"}]
                }
            }
        }))
        .await;
    assert!(rig.slack.until(|s| s.acks().len() == 2).await);

    let accepted = rig.store.accepted();
    assert_eq!(accepted.len(), 2);
    for rec in &accepted {
        let body: Value = serde_json::from_str(&rec.body).unwrap();
        let (_, images) = extract_webhook_images(&body).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, PNG_1X1_B64);
    }
    assert_eq!(rig.slack.calls("conversations.replies").len(), 2);
    assert_eq!(rig.slack.calls("files.info").len(), 1);
}

#[tokio::test]
async fn the_whole_body_limit_is_for_pictures_when_no_surroundings_are_asked_for() {
    let rig = rig_with(
        vec![personal()],
        default_secrets(),
        host_with_body_bytes(64 * 1024),
        |_| {},
    )
    .await;
    assert!(rig.slack.connected().await);
    let picture = [png_1x1(), vec![0; 34_000]].concat();
    let url = rig.slack.serve_file("a.png", "image/png", picture);
    let files = json!([{"id": "F1", "mimetype": "image/png", "url_private": url}]);
    let mut call = mention_frame("E1", "T1", "C1", "U1", "500.1", "<@UBOT> what is this?");
    call["payload"]["event"]["files"] = files;
    rig.slack.push(call).await;
    assert!(rig.slack.until(|s| s.acks().len() == 1).await);
    let body: Value = serde_json::from_str(&rig.store.accepted()[0].body).unwrap();
    assert_eq!(body["images"].as_array().unwrap().len(), 1);
}
