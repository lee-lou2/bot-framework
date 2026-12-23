use super::*;

fn message(ts: &str, user: &str, text: &str) -> Value {
    json!({"ts": ts, "user": user, "text": text})
}

fn picture(ts: &str, id: &str) -> Value {
    json!({"ts": ts, "user": "U1", "files": [
        {"id": id, "mimetype": "image/png", "url_private": "https://files.slack.com/x"},
        {"id": format!("{id}-doc"), "mimetype": "application/pdf"}
    ]})
}

fn ids(files: &[FileRef]) -> Vec<&str> {
    files.iter().map(|f| f.id.as_str()).collect()
}

fn said<'a>(ts: &'a str, thread: Option<&'a str>) -> Said<'a> {
    Said {
        channel: "C1",
        user: "U1",
        ts,
        thread,
        direct: false,
        text: "and this?",
        files: &[],
        forwarded: &[],
    }
}

#[test]
fn a_long_thread_shows_its_opening_and_its_end_without_notices() {
    let mut all: Vec<Value> = (1..=9)
        .map(|n| message(&format!("100.00000{n}"), "U1", &format!("m{n}")))
        .collect();
    all[7]["subtype"] = json!("channel_join");
    let texts = |thread: Option<&str>, limit: usize| -> Vec<String> {
        let context = Context::of(&all, &said("100.000009", thread), limit);
        assert_eq!(context.current.map(ts_of), Some("100.000009"));
        let shown = context.shown.iter();
        shown
            .map(|m| m["text"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(texts(Some("100.000001"), 3), ["m1", "m6", "m7"]);
    assert_eq!(texts(None, 3), ["m5", "m6", "m7"]);
    assert_eq!(texts(Some("100.000001"), 50).len(), 7);
    assert!(texts(Some("100.000001"), 0).is_empty());
}

#[test]
fn a_follow_up_brings_recent_pictures_newest_kept_and_in_order() {
    let all: Vec<Value> = (0..6)
        .map(|n| picture(&format!("{}.000100", 1_000 + n * 60), &format!("F{n}")))
        .collect();
    let before: Vec<&Value> = all.iter().collect();
    assert_eq!(
        ids(&recent_images(&before, "1400.000100", true)),
        ["F2", "F3", "F4", "F5"]
    );
    let later = format!("{}.000100", 1_000 + 3 * 60 + IMAGE_SECS);
    assert_eq!(
        ids(&recent_images(&before, &later, false)),
        ["F3", "F4", "F5"]
    );
    assert_eq!(
        recent_images(&before, &later, true).len(),
        4,
        "a thread stays on its subject"
    );
    let mut chatter = all[..1].to_vec();
    chatter.extend((0..IMAGE_LOOKBACK).map(|n| message(&format!("1001.0000{n:02}"), "U2", "hm")));
    let before: Vec<&Value> = chatter.iter().collect();
    assert!(recent_images(&before, "1002.000000", true).is_empty());
}

#[test]
fn an_oversized_message_is_shortened_instead_of_lost() {
    assert_eq!(fit("short".into(), 64 * 1024), "short");
    let long = fit("가\"".repeat(20_000), 64 * 1024);
    assert!(Value::from(long.as_str()).to_string().len() < 64 * 1024);
    assert!(long.chars().count() > 20_000, "keeps most of what fits");
    assert!(long.ends_with("\n[The rest of this message was too long to pass on.]"));
}
