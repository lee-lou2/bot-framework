use super::*;

fn png(len: usize) -> Picture {
    let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
    data.resize(len, 1);
    Picture {
        kind: PictureKind::Png,
        data,
    }
}

fn text(body: &str) -> String {
    json!({ "text": body }).to_string()
}

fn parsed(body: &str) -> Value {
    serde_json::from_str(body).unwrap()
}

/// The names of the files each body carries.
fn files(bodies: &[String]) -> Vec<Vec<String>> {
    bodies
        .iter()
        .map(|body| {
            parsed(body)["attachments"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|file| file["name"].as_str().unwrap().to_owned())
                .collect()
        })
        .collect()
}

#[test]
fn a_lone_picture_shares_the_body_of_the_text() {
    let mut bodies = vec![text("here it is")];
    attach(&mut bodies, &[png(100)]).unwrap();
    assert_eq!(files(&bodies), [vec!["picture-1.png".to_owned()]]);
    assert_eq!(parsed(&bodies[0])["text"], "here it is");
    // The largest picture beside the longest caption still fits one document.
    let widest = "\u{1}".repeat(MAX_CAPTION_UTF16);
    let mut bodies = vec![text(&widest)];
    attach(&mut bodies, &[png(700 * 1024)]).unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].len() <= MAX_DOC_BYTES, "{}", bodies[0].len());
}

#[test]
fn a_text_too_long_for_a_caption_is_sent_apart_from_its_picture() {
    // Counted in UTF-16 units, as a chat counts them.
    for (long, apart) in [
        ("x".repeat(MAX_CAPTION_UTF16), false),
        ("x".repeat(MAX_CAPTION_UTF16 + 1), true),
        ("\u{1f600}".repeat(MAX_CAPTION_UTF16 / 2), false),
        ("\u{1f600}".repeat(MAX_CAPTION_UTF16 / 2 + 1), true),
    ] {
        let mut bodies = vec![text(&long)];
        attach(&mut bodies, &[png(100)]).unwrap();
        assert_eq!(
            bodies.len(),
            1 + usize::from(apart),
            "{}",
            long.chars().count()
        );
        assert_eq!(parsed(&bodies[0])["text"], long);
    }
}

#[test]
fn several_pictures_follow_the_text_one_to_a_body() {
    let mut bodies = vec![text("three")];
    attach(&mut bodies, &[png(100), png(100), png(700 * 1024)]).unwrap();
    assert_eq!(
        files(&bodies),
        [
            vec![],
            vec!["picture-1.png".to_owned()],
            vec!["picture-2.png".to_owned()],
            vec!["picture-3.png".to_owned()],
        ]
    );
    assert!(bodies.iter().all(|body| body.len() <= MAX_DOC_BYTES));
}

#[test]
fn pictures_follow_other_files_and_never_pass_the_reply_cap() {
    let other = json!({"attachments": [{"name": "a.md", "type": "text/plain", "data": "aGk="}]})
        .to_string();
    let mut bodies = vec![text("see"), other.clone()];
    attach(&mut bodies, &[png(10)]).unwrap();
    assert_eq!(
        files(&bodies),
        [
            vec![],
            vec!["a.md".to_owned()],
            vec!["picture-1.png".to_owned()]
        ]
    );
    let mut bodies = vec![text("full")];
    bodies.extend(std::iter::repeat_n(other.clone(), MAX_ANSWERS - 2));
    attach(&mut bodies, &vec![png(700 * 1024); 8]).unwrap();
    assert_eq!(bodies.len(), MAX_ANSWERS);
    assert_eq!(files(&bodies)[MAX_ANSWERS - 1], ["picture-1.png"]);
}

#[test]
fn only_a_blocked_answer_withholds_its_pictures() {
    let guarded = |outcome: &str| json!({"text": "x", "guard": {"outcome": outcome}}).to_string();
    assert!(withheld(&guarded("blocked")));
    for passed in ["ok", "rewritten_ok", "reviewer_revised_ok", "input_routed"] {
        assert!(!withheld(&guarded(passed)), "{passed}");
    }
    assert!(!withheld(&text("x")));
}

#[test]
fn a_reply_without_a_body_or_picture_is_left_alone() {
    let mut none: Vec<String> = Vec::new();
    attach(&mut none, &[png(10)]).unwrap();
    assert!(none.is_empty());
    let mut bodies = vec![text("x")];
    attach(&mut bodies, &[]).unwrap();
    assert_eq!(bodies, [text("x")]);
}

#[test]
fn the_note_joins_a_result_with_text_and_takes_its_own_reply_when_the_text_is_full() {
    let noted_text = noted(&text("done"), "[line]").unwrap();
    assert_eq!(parsed(&noted_text)["text"], "done\n\n[line]");
    assert_eq!(noted(r#"{"content":[]}"#, "[line]"), None);

    let fits = note_answers(&[JsonPayload(text("short"))], 1);
    assert_eq!(fits.len(), 1);
    let full = note_answers(&[JsonPayload(text(&"x".repeat(MAX_TEXT_CHARS)))], 1);
    assert_eq!(full.len(), 2);
    assert_eq!(parsed(&full[1].0)["text"], unsent_note(1));
    let many = vec![JsonPayload(text(&"x".repeat(MAX_TEXT_CHARS))); MAX_ANSWERS];
    assert_eq!(note_answers(&many, 1).len(), MAX_ANSWERS);
}
