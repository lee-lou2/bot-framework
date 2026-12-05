use super::telegram_intake_ids;

#[test]
fn telegram_intake_ids_extracts_verified_telegram_message_metadata_only() {
    assert_eq!(
        telegram_intake_ids(
            Some("telegram"),
            "message",
            Some("tg.-100999.203"),
            r#"{"message_id":"203","reply_to_message_id":"199","text":"send"}"#,
        ),
        (Some("203".into()), Some("199".into()))
    );
    assert_eq!(
        telegram_intake_ids(
            Some("telegram"),
            "message",
            Some("tg.42.101"),
            r#"{"message_id":"101","text":"plain dm"}"#,
        ),
        (Some("101".into()), None)
    );
    // Pre-upgrade rows without `message_id` in `input` still recover `message_id` from `tg.<chat_id>.<msg_id>`.
    assert_eq!(
        telegram_intake_ids(
            Some("telegram"),
            "message",
            Some("tg.-100999.88"),
            r#"{"text":"legacy row"}"#,
        ),
        (Some("88".into()), None)
    );
    // Non-Telegram transports, scheduled/wake runs, and malformed IDs never populate Telegram fields.
    for (transport, origin, req, body) in [
        (
            None,
            "http",
            Some("hook-1"),
            r#"{"message_id":"1","reply_to_message_id":"2","text":"spoof"}"#,
        ),
        (
            Some("slack"),
            "message",
            Some("C1.100.1"),
            r#"{"message_id":"1","reply_to_message_id":"2","text":"spoof"}"#,
        ),
        (
            Some("telegram"),
            "schedule",
            None,
            r#"{"message_id":"1","reply_to_message_id":"2","text":"scheduled"}"#,
        ),
        (
            Some("telegram"),
            "wake",
            None,
            r#"{"message_id":"1","reply_to_message_id":"2","text":"wake"}"#,
        ),
        (
            Some("telegram"),
            "message",
            Some("invalid"),
            r#"{"message_id":"0","reply_to_message_id":"-3","text":"bad"}"#,
        ),
    ] {
        assert_eq!(
            telegram_intake_ids(transport, origin, req, body),
            (None, None),
            "({transport:?}, {origin}, {req:?})"
        );
    }
}
