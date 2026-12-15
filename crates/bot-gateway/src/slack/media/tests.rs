use super::*;
use serde_json::json;

#[test]
fn candidate_urls_falls_back_to_thumbs_for_oversized_tall_or_heic_images() {
    let normal = FileRef {
        id: "F1".into(),
        mimetype: Some("image/png".into()),
        size: Some(50_000),
        original_w: Some(800),
        original_h: Some(600),
        url_private_download: Some("https://files.slack.com/orig.png".into()),
        thumbs: vec!["https://files.slack.com/t1024.png".into()],
        ..FileRef::default()
    };
    assert_eq!(
        candidate_urls(&normal),
        vec![
            "https://files.slack.com/orig.png",
            "https://files.slack.com/t1024.png"
        ]
    );

    for skip_orig in [
        FileRef {
            size: Some((MAX_IMAGE_BYTES + 1) as u64),
            ..normal.clone()
        },
        FileRef {
            original_h: Some(MAX_IMAGE_PX + 1),
            ..normal.clone()
        },
        FileRef {
            mimetype: Some("image/heic".into()),
            ..normal.clone()
        },
    ] {
        assert_eq!(
            candidate_urls(&skip_orig),
            vec!["https://files.slack.com/t1024.png"]
        );
    }
}

#[test]
fn external_and_non_image_files_are_not_candidates() {
    assert!(!is_image_candidate(&FileRef {
        id: "F1".into(),
        mimetype: Some("application/pdf".into()),
        ..FileRef::default()
    }));
    assert!(!is_image_candidate(&FileRef {
        id: "F2".into(),
        mimetype: Some("image/png".into()),
        is_external: true,
        ..FileRef::default()
    }));
    assert!(!is_image_candidate(&FileRef {
        id: "F3".into(),
        mimetype: Some("image/png".into()),
        mode: Some("external".into()),
        ..FileRef::default()
    }));
    assert!(is_image_candidate(&FileRef {
        id: "F4".into(),
        mimetype: Some("image/heic".into()),
        ..FileRef::default()
    }));
    assert!(is_image_candidate(&FileRef {
        id: "F5".into(),
        filetype: Some("png".into()),
        ..FileRef::default()
    }));
}

#[test]
fn image_dimensions_parses_png_gif_jpeg_and_webp() {
    let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&320u32.to_be_bytes());
    png.extend_from_slice(&240u32.to_be_bytes());
    assert_eq!(sniff_mime(&png), Some("image/png"));
    assert_eq!(image_dimensions("image/png", &png), Some((320, 240)));

    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&640u16.to_le_bytes());
    gif.extend_from_slice(&480u16.to_le_bytes());
    assert_eq!(sniff_mime(&gif), Some("image/gif"));
    assert_eq!(image_dimensions("image/gif", &gif), Some((640, 480)));

    // Minimal JPEG with APP0 + SOF0 (width=1024, height=768).
    let jpeg = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x03, 0x00,
        0x04, 0x00, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9,
    ];
    assert_eq!(sniff_mime(&jpeg), Some("image/jpeg"));
    assert_eq!(image_dimensions("image/jpeg", &jpeg), Some((1024, 768)));

    // Minimal VP8X WebP (width=1200, height=900).
    let mut webp = vec![0u8; 30];
    webp[0..4].copy_from_slice(b"RIFF");
    webp[8..12].copy_from_slice(b"WEBP");
    webp[12..16].copy_from_slice(b"VP8X");
    let (w, h) = (1200u32 - 1, 900u32 - 1);
    webp[24] = (w & 0xFF) as u8;
    webp[25] = ((w >> 8) & 0xFF) as u8;
    webp[26] = ((w >> 16) & 0xFF) as u8;
    webp[27] = (h & 0xFF) as u8;
    webp[28] = ((h >> 8) & 0xFF) as u8;
    webp[29] = ((h >> 16) & 0xFF) as u8;
    assert_eq!(sniff_mime(&webp), Some("image/webp"));
    assert_eq!(image_dimensions("image/webp", &webp), Some((1200, 900)));

    // Magic-only truncated PNG must return None so caller fails closed.
    assert_eq!(
        image_dimensions(
            "image/png",
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        ),
        None
    );
}

#[test]
fn select_thread_images_stops_at_previous_bot_reply_and_keeps_chronological_order() {
    let messages = vec![
        json!({"ts": "100.000001", "user": "U1", "files": [{"id": "FOLD", "mimetype": "image/png"}]}),
        json!({"ts": "100.000002", "user": "UBOT", "text": "done"}),
        json!({"ts": "100.000003", "user": "U1", "files": [{"id": "F1", "mimetype": "image/png"}]}),
        json!({"ts": "100.000004", "user": "UOTHERBOT", "text": "other bot reply"}),
        json!({"ts": "100.000005", "user": "U2", "files": [{"id": "F2", "mimetype": "image/jpeg"}]}),
        json!({"ts": "100.000006", "user": "U1", "text": "<@UBOT> check"}),
        json!({"ts": "100.000007", "user": "U1", "files": [{"id": "FFUTURE", "mimetype": "image/png"}]}),
    ];
    let picked = select_thread_images(&messages, "100.000006", "UBOT");
    let ids: Vec<&str> = picked.iter().map(|f| f.id.as_str()).collect();
    assert_eq!(ids, vec!["F1", "F2"]);
}
