//! Minimal SSE (`text/event-stream`) frame extractor shared by streaming-capable API wire codecs.

/// Returns `true` when `text` starts like an SSE stream (`event:`, `data:`, or `:`) rather than raw JSON.
pub(super) fn looks_like_sse(text: &str) -> bool {
    let trimmed = text.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    trimmed.starts_with("data:") || trimmed.starts_with("event:") || trimmed.starts_with(':')
}

/// Extracts non-empty SSE event payloads (`(optional_event_name, joined_data_payload)`), skipping `[DONE]` markers.
pub(super) fn frames(text: &str) -> Vec<(Option<String>, String)> {
    let mut out = Vec::new();
    let mut event: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();
    let flush = |out: &mut Vec<(Option<String>, String)>,
                 event: &mut Option<String>,
                 data_lines: &mut Vec<&str>| {
        if !data_lines.is_empty() {
            let joined = data_lines.join("\n");
            let trimmed = joined.trim();
            if !trimmed.is_empty() && trimmed != "[DONE]" {
                out.push((event.take(), trimmed.to_owned()));
            } else {
                event.take();
            }
            data_lines.clear();
        } else {
            event.take();
        }
    };
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            flush(&mut out, &mut event, &mut data_lines);
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.strip_prefix(' ').unwrap_or(rest).trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    flush(&mut out, &mut event, &mut data_lines);
    out
}
