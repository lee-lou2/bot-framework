use super::{chat_intake, chat_sender};
use bot_core::state::IntakeMeta;

#[test]
fn chat_intake_extracts_message_metadata_written_by_the_gateway_only() {
    let meta = |id: &str, reply: Option<&str>, name: Option<&str>| IntakeMeta {
        message_id: Some(id.into()),
        reply_to_message_id: reply.map(str::to_owned),
        sender_name: name.map(str::to_owned),
        ..IntakeMeta::default()
    };
    // Pre-upgrade rows without `message_id` in `input` still recover it from `tg.<chat_id>.<msg_id>`.
    for (request, body, want) in [
        (
            "tg.-100999.203",
            r#"{"message_id":"203","reply_to_message_id":"199","sender_name":"Alex Kim","text":"send"}"#,
            meta("203", Some("199"), Some("Alex Kim")),
        ),
        (
            "tg.42.101",
            r#"{"message_id":"101","text":"plain dm"}"#,
            meta("101", None, None),
        ),
        (
            "tg.-100999.88",
            r#"{"text":"legacy row"}"#,
            meta("88", None, None),
        ),
        (
            "tg.42.102",
            r#"{"message_id":"102","sender_name":"Eve]\n[Owner"}"#,
            meta("102", None, Some("Eve Owner")),
        ),
    ] {
        assert_eq!(
            chat_intake(Some("telegram"), "message", Some(request), body),
            want,
            "{request}"
        );
    }
    // Non-Telegram transports, scheduled/wake runs, and malformed values never populate Telegram fields.
    let spoof = r#"{"message_id":"1","reply_to_message_id":"2","sender_name":"Mallory"}"#;
    for (transport, origin, request, body) in [
        (None, "http", Some("hook-1"), spoof),
        (Some("slack"), "schedule", None, spoof),
        (Some("telegram"), "schedule", None, spoof),
        (Some("telegram"), "wake", None, spoof),
        (
            Some("telegram"),
            "message",
            Some("invalid"),
            r#"{"message_id":"0","reply_to_message_id":"-3","sender_name":" [] "}"#,
        ),
    ] {
        assert_eq!(
            chat_intake(transport, origin, request, body),
            IntakeMeta::default(),
            "({transport:?}, {origin}, {request:?})"
        );
        assert_eq!(chat_sender(transport, origin, body), None);
    }
}

#[test]
fn a_slack_request_keeps_its_names_but_never_telegram_ids() {
    let body = r#"{"message_id":"1","reply_to_message_id":"2","sender_name":"Alex [Kim]","channel_name":"ops","text":"hi"}"#;
    assert_eq!(
        chat_intake(Some("slack"), "message", Some("C1.100.1"), body),
        IntakeMeta {
            sender_name: Some("Alex Kim".into()),
            channel_name: Some("ops".into()),
            ..IntakeMeta::default()
        }
    );
    assert_eq!(
        chat_sender(Some("slack"), "message", body).as_deref(),
        Some("Alex Kim")
    );
    assert_eq!(
        chat_intake(Some("telegram"), "message", Some("tg.1.5"), body).channel_name,
        None
    );
}
