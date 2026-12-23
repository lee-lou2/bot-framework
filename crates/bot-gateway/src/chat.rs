//! Pieces both chat gateways put into a request: one-line text, file labels, and the size budget of surrounding messages.
use serde_json::Value;

/// Longest surrounding message, in characters.
pub(crate) const MAX_MESSAGE_CHARS: usize = 1_000;
/// Total JSON size of the surroundings in one request; the newest messages win.
pub(crate) const MAX_SURROUNDINGS_BYTES: usize = 32 * 1024;
const MAX_FILE_NAME_CHARS: usize = 120;
/// Stands in for the text of a bare mention, which still asks the bot to react.
pub(crate) const NO_TEXT: &str = "[Called you without writing anything]";

/// Tells the model how many images of a request it does not get to see.
pub(crate) fn hidden_images(count: usize) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "[{count} of these images could not be shown to you; do not answer as if you had seen them]"
        )
    })
}

/// Flattens untrusted text to one control-free line of at most `max_chars` characters.
pub(crate) fn one_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    let mut count = 0usize;
    for ch in raw.trim().chars() {
        let mapped = if ch.is_control() || matches!(ch, '\u{85}' | '\u{2028}' | '\u{2029}') {
            ' '
        } else {
            ch
        };
        if mapped.is_whitespace() {
            if prev_ws {
                continue;
            }
            prev_ws = true;
        } else {
            prev_ws = false;
        }
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(mapped);
        count += 1;
    }
    out.trim().to_owned()
}

/// Drops the oldest messages until the rest fits `budget` bytes of JSON.
pub(crate) fn newest_within(mut messages: Vec<Value>, budget: usize) -> Vec<Value> {
    let budget = budget.min(MAX_SURROUNDINGS_BYTES);
    let mut used = 0usize;
    let fits = messages
        .iter()
        .rev()
        .take_while(|message| {
            used += message.to_string().len() + 1;
            used <= budget
        })
        .count();
    messages.split_off(messages.len() - fits)
}

fn human_size(bytes: u64) -> String {
    match bytes {
        0..1_024 => format!("{bytes} B"),
        1_024..1_048_576 => format!("{} KB", bytes.div_ceil(1_024)),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

/// How an image reached the model with this request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Shown {
    /// 1-based position among the request's images.
    pub number: usize,
    /// Only a smaller copy could be shown.
    pub reduced: bool,
    /// Width and height of the original, when known.
    pub original: Option<(u32, u32)>,
}

/// `[Attachment: report.xlsx · xlsx · 45 KB · ref slack:home/F1]`: enough to know what a file is and to open it with a tool.
pub(crate) fn file_label(
    name: Option<&str>,
    kind: Option<&str>,
    size: Option<u64>,
    reference: &str,
    shown: Option<&Shown>,
) -> String {
    let clean = |text: &str| {
        let text = one_line(&text.replace(['[', ']'], " "), MAX_FILE_NAME_CHARS);
        Some(text).filter(|text| !text.is_empty())
    };
    let mut parts: Vec<String> = [name.and_then(clean), kind.and_then(clean)]
        .into_iter()
        .flatten()
        .collect();
    parts.dedup();
    if parts.is_empty() {
        parts.push("file".to_owned());
    }
    parts.extend(size.map(human_size));
    parts.push(format!("ref {reference}"));
    if let Some(shown) = shown {
        let reduced = match (shown.reduced, shown.original) {
            (false, _) => String::new(),
            (true, None) => " (reduced; small print may be unreadable)".to_owned(),
            (true, Some((w, h))) => {
                format!(" (reduced from {w}×{h}; small print may be unreadable)")
            }
        };
        parts.push(format!("shown as image {}{reduced}", shown.number));
    }
    format!("[Attachment: {}]", parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_file_label_names_the_file_and_how_to_open_it() {
        assert_eq!(
            file_label(
                Some("Jan]\nfees.xlsx"),
                Some("xlsx"),
                Some(45_200),
                "slack:home/F1",
                None
            ),
            "[Attachment: Jan fees.xlsx · xlsx · 45 KB · ref slack:home/F1]"
        );
        let shown = |reduced, original| Shown {
            number: 2,
            reduced,
            original,
        };
        assert_eq!(
            file_label(
                None,
                Some("photo"),
                None,
                "telegram:ops/AgAC",
                Some(&shown(false, Some((800, 600))))
            ),
            "[Attachment: photo · ref telegram:ops/AgAC · shown as image 2]"
        );
        assert_eq!(
            file_label(
                None,
                None,
                Some(3_500_000),
                "slack:home/F2",
                Some(&shown(true, Some((1170, 9000))))
            ),
            "[Attachment: file · 3.3 MB · ref slack:home/F2 · shown as image 2 (reduced from 1170×9000; small print may be unreadable)]"
        );
    }

    #[test]
    fn the_newest_messages_win_the_budget() {
        let messages: Vec<Value> = (0..5).map(|n| json!({"text": format!("m{n}")})).collect();
        let size = messages[0].to_string().len() + 1;
        assert_eq!(newest_within(messages.clone(), size * 2), messages[3..]);
        assert_eq!(newest_within(messages.clone(), usize::MAX), messages);
        assert!(newest_within(messages, size - 1).is_empty());
        let huge = vec![
            json!({"text": "x".repeat(MAX_SURROUNDINGS_BYTES)}),
            json!({"text": "last"}),
        ];
        assert_eq!(newest_within(huge, usize::MAX).len(), 1);
    }
}
