//! Tests for pictures in local tool results: who they are for, limits, and what the model sees.

use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bot_core::pictures::{MAX_BYTES, PictureKind};

/// A picture of `len` bytes whose leading bytes name `kind`.
fn picture(kind: PictureKind, len: usize) -> Vec<u8> {
    let magic: &[u8] = match kind {
        PictureKind::Jpeg => b"\xff\xd8\xff\xe0",
        PictureKind::Png => b"\x89PNG\r\n\x1a\n",
        PictureKind::Webp => b"RIFF\0\0\0\0WEBP",
        PictureKind::Gif => b"GIF89a",
    };
    let mut bytes = magic.to_vec();
    bytes.resize(len.max(magic.len()), 7);
    bytes
}

fn image_item(mime: &str, bytes: &[u8]) -> Value {
    json!({"type": "image", "mimeType": mime, "data": STANDARD.encode(bytes),
           "annotations": {"audience": ["user"]}})
}

fn png(len: usize) -> Value {
    image_item("image/png", &picture(PictureKind::Png, len))
}

fn text_item(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

async fn answer_with(result: Value) -> Ran {
    let server =
        Server::new(&[("delete", schema())]).replying(move || Answer::Result(result.clone()));
    // Debug builds need longer than the default to decode several large pictures.
    let r = rig(server, |c| c.call_timeout = Duration::from_secs(30), |_| {});
    let secrets = decl(&[("TOKEN", "reader")], &[], false);
    run(&r, job(secrets, r#"{"event":"a"}"#)).await
}

fn parts(ran: &Ran) -> (Value, Vec<(PictureKind, usize)>) {
    let (payload, pictures) = match ran {
        Ran::Done(payload) => (payload, &[][..]),
        Ran::Pictured(payload, pictures) => (payload, pictures.as_slice()),
        other => panic!("{other:?}"),
    };
    (
        serde_json::from_str(&payload.0).unwrap(),
        pictures.iter().map(|p| (p.kind, p.data.len())).collect(),
    )
}

fn texts(payload: &Value) -> Vec<&str> {
    payload["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn pictures_for_the_person_leave_the_model_payload_and_keep_their_bytes() {
    let kinds = [
        (PictureKind::Jpeg, "image/jpeg"),
        (PictureKind::Png, "image/png"),
        (PictureKind::Webp, "image/webp"),
        (PictureKind::Gif, "image/gif"),
    ];
    let mut content = vec![text_item("captured")];
    content.extend(kinds.map(|(kind, mime)| image_item(mime, &picture(kind, 40))));
    let ran = answer_with(json!({ "content": content })).await;
    let Ran::Pictured(payload, pictures) = &ran else {
        panic!("{ran:?}")
    };
    assert_eq!(
        payload.0, r#"{"content":[{"text":"captured","type":"text"}],"isError":false}"#,
        "the model gets the text and nothing of the pictures"
    );
    for ((kind, _), held) in kinds.iter().zip(pictures) {
        assert_eq!((held.kind, &held.data), (*kind, &picture(*kind, 40)));
    }
    // MIME types compare without regard to case.
    let ran = answer_with(
        json!({ "content": [image_item("IMAGE/PNG", &picture(PictureKind::Png, 20))] }),
    )
    .await;
    assert_eq!(parts(&ran).1, [(PictureKind::Png, 20)]);
    // An audience that names the person among others counts too.
    let mut both = png(20);
    both["annotations"]["audience"] = json!(["assistant", "user"]);
    let ran = answer_with(json!({ "content": [both] })).await;
    let (payload, held) = parts(&ran);
    assert_eq!((held.len(), texts(&payload).len()), (1, 0));
}

#[tokio::test]
async fn an_image_not_addressed_to_the_person_is_still_refused_as_an_odd_shape() {
    for (name, annotations) in [
        ("none", Value::Null),
        ("model only", json!({"audience": ["assistant"]})),
        ("empty", json!({"audience": []})),
        ("audience not a list", json!({"audience": "user"})),
        ("annotations not an object", json!(["user"])),
    ] {
        let mut item = png(20);
        match annotations {
            Value::Null => {
                item.as_object_mut().unwrap().remove("annotations");
            }
            other => item["annotations"] = other,
        }
        let ran = answer_with(json!({ "content": [text_item("x"), item] })).await;
        assert_eq!(blocked(&ran), "result_shape", "{name}");
    }
    for broken in ["data", "mimeType"] {
        let mut item = png(20);
        item.as_object_mut().unwrap().remove(broken);
        let ran = answer_with(json!({ "content": [item] })).await;
        assert_eq!(blocked(&ran), "result_shape", "no {broken}");
    }
}

#[tokio::test]
async fn a_picture_over_the_size_or_not_what_it_claims_is_left_out_and_the_model_is_told() {
    let ran = answer_with(json!({ "content": [png(MAX_BYTES)] })).await;
    let (_, held) = parts(&ran);
    assert_eq!(
        held,
        [(PictureKind::Png, MAX_BYTES)],
        "the limit itself fits"
    );

    let ran = answer_with(json!({ "content": [text_item("t"), png(MAX_BYTES + 1)] })).await;
    let (payload, held) = parts(&ran);
    assert!(held.is_empty(), "{held:?}");
    assert_eq!(
        texts(&payload),
        ["t", "[a picture was left out: larger than 700 KiB]"]
    );

    let jpeg = picture(PictureKind::Jpeg, 40);
    for (name, item) in [
        ("claims png, is jpeg", image_item("image/png", &jpeg)),
        (
            "not a picture at all",
            image_item("image/png", b"%PDF-1.7 ......"),
        ),
        ("vector", image_item("image/svg+xml", b"<svg/>")),
        ("unknown type", image_item("image/bmp", &jpeg)),
        ("empty", image_item("image/png", b"")),
        (
            "not base64",
            json!({"type": "image", "mimeType": "image/png", "data": "!!!!",
                   "annotations": {"audience": ["user"]}}),
        ),
    ] {
        let ran = answer_with(json!({ "content": [text_item("t"), item] })).await;
        let (payload, held) = parts(&ran);
        assert!(held.is_empty(), "{name}");
        assert_eq!(
            texts(&payload),
            [
                "t",
                "[a picture was left out: not a JPEG, PNG, WebP or GIF image]"
            ],
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_call_keeps_at_most_four_pictures_and_broken_ones_take_no_place() {
    let mut content = vec![image_item("image/png", b"nope")];
    content.extend((0..5).map(|n| png(20 + n)));
    content.push(png(30));
    let ran = answer_with(json!({ "content": content })).await;
    let (payload, held) = parts(&ran);
    assert_eq!(
        held.iter().map(|(_, len)| *len).collect::<Vec<_>>(),
        [20, 21, 22, 23]
    );
    assert_eq!(
        texts(&payload),
        [
            "[a picture was left out: not a JPEG, PNG, WebP or GIF image]\n\
          [2 pictures were left out: a call can send at most 4]"
        ]
    );
}

#[tokio::test]
async fn a_failed_call_hands_nothing_over_and_text_results_are_untouched() {
    let ran =
        answer_with(json!({ "content": [text_item("boom"), png(20)], "isError": true })).await;
    let Ran::Done(payload) = &ran else {
        panic!("{ran:?}")
    };
    assert_eq!(
        payload.0,
        r#"{"content":[{"text":"boom","type":"text"}],"isError":true}"#
    );
    let ran = answer_with(json!({ "content": [text_item("plain")] })).await;
    assert_eq!(
        done_text(&ran),
        r#"{"content":[{"text":"plain","type":"text"}],"isError":false}"#
    );
}

#[tokio::test]
async fn a_picture_carrying_a_declared_credential_blocks_the_result() {
    let mut bytes = picture(PictureKind::Png, 40);
    bytes.extend_from_slice(b"tEXtsecret\0value-personal-1");
    let ran = answer_with(json!({ "content": [image_item("image/png", &bytes)] })).await;
    assert_eq!(blocked(&ran), "result_credential");
}

#[tokio::test]
async fn a_pass_with_a_picture_is_flagged_so_the_broker_refuses_the_pass() {
    let ran = answer_with(json!({ "content": [png(20)], "isError": false,
                                  "_meta": {"bot/pass": true} }))
    .await;
    let Ran::Pictured(payload, _) = &ran else {
        panic!("{ran:?}")
    };
    assert_eq!(
        payload.0,
        r#"{"_meta":{"bot/extra":true,"bot/pass":true},"content":[],"isError":false}"#
    );
}

#[tokio::test]
async fn four_full_pictures_fit_one_frame_and_a_frame_far_over_that_is_refused() {
    let full = |count: usize| {
        let content: Vec<Value> = (0..count).map(|_| png(MAX_BYTES)).collect();
        json!({ "content": content })
    };
    assert_eq!(parts(&answer_with(full(4)).await).1.len(), 4);
    let (payload, held) = parts(&answer_with(full(5)).await);
    assert_eq!(
        held.len(),
        4,
        "the text headroom lets the cap, not the frame, act"
    );
    assert_eq!(
        texts(&payload),
        ["[a picture was left out: a call can send at most 4]"]
    );
    let ran = answer_with(full(6)).await;
    assert!(matches!(ran, Ran::Unknown("protocol")), "{ran:?}");
}

#[tokio::test]
async fn a_remote_server_stays_text_only() {
    let r = plain();
    let result = json!({ "content": [png(20)] });
    assert!(matches!(
        r.runner.vet(&result, &[], false),
        Ran::Blocked("result_shape")
    ));
    assert!(matches!(
        r.runner.vet(&result, &[], true),
        Ran::Pictured(..)
    ));
}
