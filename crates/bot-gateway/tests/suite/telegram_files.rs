//! Telegram pictures, albums, and files: what the model sees, what it can open later, and what is said when something is missing.
use crate::support::telegram::{TelegramRig, USER_ID, dm_message, group_message};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bot_core::{media::extract_webhook_images, port::Error};
use serde_json::{Value, json};

const PNG_1X1: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

async fn rig(files: &[&str]) -> TelegramRig {
    let limits = json!({"body_bytes": 1_000_000});
    let rig = TelegramRig::start_with_limits(json!({"group_context": 5}), limits).await;
    for id in files {
        rig.tg.serve_file(id, B64.decode(PNG_1X1).unwrap());
    }
    rig
}

fn with_photo(mut message: Value, id: &str, caption: Option<&str>) -> Value {
    let fields = message.as_object_mut().unwrap();
    fields.remove("text");
    if let Some(caption) = caption {
        fields.insert("caption".into(), json!(caption));
    }
    fields.insert(
        "photo".into(),
        json!([{"file_id": format!("{id}s"), "width": 90, "height": 90}, {"file_id": id, "width": 1280, "height": 900}]),
    );
    message
}

/// Text and number of images of every accepted request.
fn requests(rig: &TelegramRig) -> Vec<(String, usize)> {
    let accepted = rig.store.inner.accepted();
    let seen = accepted.iter().map(|record| {
        let body: Value = serde_json::from_str(&record.body).unwrap();
        let (_, images) = extract_webhook_images(&body).unwrap();
        (body["text"].as_str().unwrap().to_owned(), images.len())
    });
    seen.collect()
}

#[tokio::test]
async fn a_photo_is_shown_and_a_follow_up_brings_it_again() {
    let mut rig = rig(&["P1"]).await;
    rig.receive(vec![
        with_photo(dm_message(1, ""), "P1", Some("what is the total?")),
        dm_message(2, "and the date?"),
    ])
    .await;
    assert_eq!(
        requests(&rig),
        [
            (
                "what is the total?\n[Attachment: photo · ref telegram:ops/P1 · shown as image 1]"
                    .to_owned(),
                1
            ),
            (
                "and the date?\nPosted earlier in this chat: [Attachment: photo · ref telegram:ops/P1 · shown as image 1]"
                    .to_owned(),
                1
            )
        ]
    );
    assert_eq!(
        rig.store.inner.accepted()[0].attachments,
        ["telegram:ops/P1"]
    );
}

#[tokio::test]
async fn an_album_is_one_request_even_when_its_parts_arrive_in_two_batches() {
    let rig = rig(&["P1", "P2", "P3"]).await;
    let part = |n: u64, caption| {
        let mut message = with_photo(dm_message(n, ""), &format!("P{n}"), caption);
        message["media_group_id"] = json!("g1");
        json!({"update_id": n, "message": message})
    };
    let batch = |parts: Vec<Value>| json!({"ok": true, "result": parts});
    rig.tg.push_updates(batch(vec![part(1, None)]));
    rig.tg.push_updates(batch(vec![
        part(1, None),
        part(2, Some("sum these")),
        part(3, None),
    ]));
    let mut offset = None;
    rig.gateway
        .poll_once(&rig.install, &mut offset, &rig.stop)
        .await
        .unwrap();
    assert_eq!(offset, Some(4));
    let seen = requests(&rig);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1, 3);
    assert!(
        seen[0]
            .0
            .starts_with("sum these\n[Attachment: photo · ref telegram:ops/P1 · shown as image 1]")
    );
}

#[tokio::test]
async fn a_reply_brings_the_picture_and_file_it_answers() {
    let mut rig = rig(&["P1"]).await;
    let mut asked = group_message(5, USER_ID, "@ops_bot is this right?");
    asked["reply_to_message"] = with_photo(group_message(4, 888, ""), "P1", Some("receipt"));
    let mut about_file = group_message(7, USER_ID, "@ops_bot");
    about_file["reply_to_message"] = json!({
        "message_id": 6, "from": {"id": 888, "first_name": "Sam"}, "caption": "January fees",
        "document": {"file_id": "D1", "file_name": "fees.xlsx", "file_size": 45_200}
    });
    rig.receive(vec![asked, about_file]).await;
    let seen = requests(&rig);
    assert_eq!(
        seen[0],
        (
            "[Replying to telegram:888: \"receipt\"]\n[Attachment: photo · ref telegram:ops/P1 · shown as image 1]\nis this right?"
                .to_owned(),
            1
        )
    );
    assert_eq!(
        seen[1].0,
        "[Replying to Sam (telegram:888): \"January fees\"]\n[Attachment: fees.xlsx · document · 45 KB · ref telegram:ops/D1]\n[Called you without writing anything]"
    );
}

#[tokio::test]
async fn a_picture_that_cannot_be_loaded_is_admitted_and_strangers_load_nothing() {
    let mut rig = rig(&[]).await;
    let mut stranger = with_photo(group_message(2, 999_999, ""), "P2", Some("@ops_bot look"));
    stranger["caption_entities"] = json!([{"type": "mention", "offset": 0, "length": 8}]);
    rig.receive(vec![with_photo(dm_message(1, ""), "P1", None), stranger])
        .await;
    assert_eq!(
        requests(&rig),
        [(
            "[Attachment: photo · ref telegram:ops/P1]\n[1 of these images could not be shown to you; do not answer as if you had seen them]"
                .to_owned(),
            0
        )]
    );
    assert_eq!(rig.tg.calls("getFile").len(), 1);
}

#[tokio::test]
async fn an_album_that_could_not_be_stored_comes_again_with_all_its_parts() {
    let rig = rig(&["P1", "P3"]).await;
    let part = |n: u64| {
        let mut message = with_photo(dm_message(n, ""), &format!("P{n}"), Some("sum these"));
        message["media_group_id"] = json!("g1");
        json!({"update_id": n, "message": message})
    };
    let batch = [
        part(1),
        json!({"update_id": 2}),
        part(3),
        json!({"update_id": 4}),
    ];
    let batch = json!({"ok": true, "result": batch});
    let mut offset = None;
    for (outage, expected) in [(true, 1), (false, 5)] {
        rig.tg.push_updates(batch.clone());
        if outage {
            rig.store.inner.fail_next(Error::Unavailable);
        }
        let poll = rig.gateway.poll_once(&rig.install, &mut offset, &rig.stop);
        poll.await.unwrap();
        assert_eq!(offset, Some(expected));
    }
    let seen = requests(&rig);
    assert_eq!(seen.last().unwrap().1, 2, "{seen:?}");
}
