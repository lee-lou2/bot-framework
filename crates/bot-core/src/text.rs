//! Cutting host-shown text to a length.

/// The first `chars` characters of `text`, marked with `…` when more follow.
pub fn preview(text: &str, chars: usize) -> String {
    match text.char_indices().nth(chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}
