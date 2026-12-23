use super::*;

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
