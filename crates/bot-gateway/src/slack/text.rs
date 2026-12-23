//! Slack message bodies as readable text: mentions, links, forwarded messages, app cards, and file labels.
use super::frame::{FileRef, Forwarded};
use crate::chat::{Shown, file_label};
use serde_json::Value;
use std::collections::HashMap;

/// Longest forwarded message quoted into a request.
const MAX_FORWARDED_CHARS: usize = 4_000;
/// Nesting depth of `rich_text` blocks worth following.
const MAX_BLOCK_DEPTH: usize = 6;

/// Display names by Slack user ID.
pub(super) type Names = HashMap<String, String>;

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split('<')
        .skip(1)
        .filter_map(|rest| rest.split_once('>').map(|(token, _)| token))
}

/// IDs of the people mentioned as `<@U…>`, in order and without repeats.
pub(super) fn mentioned(text: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for token in tokens(text) {
        if let Some(rest) = token.strip_prefix('@') {
            let id = rest.split('|').next().unwrap_or_default();
            if !id.is_empty() && !ids.iter().any(|seen| seen == id) {
                ids.push(id.to_owned());
            }
        }
    }
    ids
}

fn link(url: &str, label: Option<&str>) -> String {
    let shown = url
        .strip_prefix("mailto:")
        .or_else(|| url.strip_prefix("tel:"))
        .unwrap_or(url);
    match label.map(str::trim).filter(|label| !label.is_empty()) {
        Some(label) if shown != url => label.to_owned(),
        Some(label) if !shown.contains(label) => format!("[{label}]({url})"),
        _ => shown.to_owned(),
    }
}

fn token_text(token: &str, names: &Names) -> Option<String> {
    let (body, label) = match token.split_once('|') {
        Some((body, label)) => (body, Some(label).filter(|label| !label.is_empty())),
        None => (token, None),
    };
    if let Some(id) = body.strip_prefix('@') {
        let name = names.get(id).map(String::as_str).or(label).unwrap_or(id);
        return Some(format!("@{name}"));
    }
    if let Some(id) = body.strip_prefix('#') {
        return Some(format!("#{}", label.unwrap_or(id)));
    }
    if let Some(command) = body.strip_prefix('!') {
        return Some(match (command.split('^').next(), label) {
            (Some("date"), Some(label)) => label.to_owned(),
            (Some("subteam"), Some(label)) => format!("@{}", label.trim_start_matches('@')),
            (Some(word), _) => format!("@{word}"),
            (None, _) => String::new(),
        });
    }
    ["http://", "https://", "mailto:", "tel:"]
        .iter()
        .any(|scheme| body.starts_with(scheme))
        .then(|| link(body, label))
}

/// Turns Slack markup into the text people see: `@Name`, `#channel`, `[label](url)`, and unescaped `&<>`.
pub(super) fn readable(text: &str, names: &Names) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after
            .find('>')
            .and_then(|close| Some((close, token_text(&after[..close], names)?)))
        {
            Some((close, shown)) => {
                out.push_str(&shown);
                rest = &after[close + 1..];
            }
            None => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|text| !text.trim().is_empty())
}

fn push_element(out: &mut String, element: &Value, depth: usize) {
    if depth > MAX_BLOCK_DEPTH {
        return;
    }
    match element["type"].as_str().unwrap_or_default() {
        "text" | "raw_text" | "mrkdwn" | "plain_text" => {
            out.push_str(element["text"].as_str().unwrap_or_default());
        }
        "link" => match (string(element, "url"), string(element, "text")) {
            (Some(url), Some(label)) => out.push_str(&format!("<{url}|{label}>")),
            (Some(url), None) => out.push_str(&format!("<{url}>")),
            _ => {}
        },
        "user" => out.push_str(&format!("<@{}>", string(element, "user_id").unwrap_or("?"))),
        "channel" => {
            out.push_str(&format!(
                "<#{}>",
                string(element, "channel_id").unwrap_or("?")
            ));
        }
        "broadcast" => out.push_str(&format!(
            "<!{}>",
            string(element, "range").unwrap_or("here")
        )),
        "emoji" => out.push_str(&format!(":{}:", string(element, "name").unwrap_or("?"))),
        kind => {
            for (at, child) in element["elements"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if kind == "rich_text_list" {
                    out.push_str(if at == 0 { "- " } else { "\n- " });
                }
                push_element(out, child, depth + 1);
            }
        }
    }
}

/// Text of Block Kit `blocks`, one block per line; buttons and pictures carry nothing to read.
fn blocks_text(blocks: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    for block in blocks.as_array().into_iter().flatten() {
        let mut line = String::new();
        match block["type"].as_str().unwrap_or_default() {
            "header" | "section" => {
                push_element(&mut line, &block["text"], 0);
                for field in block["fields"].as_array().into_iter().flatten() {
                    line.push_str("\n- ");
                    push_element(&mut line, field, 0);
                }
            }
            "markdown" => line.push_str(block["text"].as_str().unwrap_or_default()),
            "context" => {
                for element in block["elements"].as_array().into_iter().flatten() {
                    push_element(&mut line, element, 0);
                    line.push(' ');
                }
            }
            "rich_text" => {
                for element in block["elements"].as_array().into_iter().flatten() {
                    push_element(&mut line, element, 0);
                    line.push('\n');
                }
            }
            "table" => {
                for row in block["rows"].as_array().into_iter().flatten() {
                    let cells: Vec<String> = row
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|cell| {
                            let mut text = String::new();
                            push_element(&mut text, cell, 0);
                            text
                        })
                        .collect();
                    line.push_str(&format!("| {} |\n", cells.join(" | ")));
                }
            }
            _ => {}
        }
        let line = line.trim();
        if !line.is_empty() {
            lines.push(line.to_owned());
        }
    }
    lines.join("\n")
}

/// Text of an app card (`attachments` entry that is not a forwarded message).
fn card_text(card: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    let title = match (string(card, "title"), string(card, "title_link")) {
        (Some(title), Some(url)) => Some(format!("<{url}|{title}>")),
        (title, _) => title.map(str::to_owned),
    };
    lines.extend(string(card, "pretext").map(str::to_owned));
    lines.extend(title);
    lines.extend(string(card, "text").map(str::to_owned));
    for field in card["fields"].as_array().into_iter().flatten() {
        let (title, value) = (string(field, "title"), string(field, "value"));
        lines.push(format!(
            "- {}: {}",
            title.unwrap_or_default(),
            value.unwrap_or_default()
        ));
    }
    let blocks = blocks_text(&card["blocks"]);
    if !blocks.is_empty() {
        lines.push(blocks);
    }
    if lines.is_empty() {
        lines.extend(string(card, "fallback").map(str::to_owned));
    }
    lines.join("\n")
}

/// Forwarded messages travel as `attachments` that name the original message.
pub(super) fn forwarded(message: &Value) -> Vec<Forwarded> {
    message["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|card| {
            card["is_share"].as_bool() == Some(true)
                || card["is_msg_unfurl"].as_bool() == Some(true)
        })
        .map(|card| {
            let blocks: Vec<String> = card["message_blocks"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|original| blocks_text(&original["message"]["blocks"]))
                .collect();
            Forwarded {
                author: string(card, "author_id").map(str::to_owned),
                author_name: string(card, "author_name").map(str::to_owned),
                channel: string(card, "channel_name").map(str::to_owned),
                text: string(card, "text").map_or_else(|| blocks.join("\n"), str::to_owned),
                files: super::frame::parse_file_refs(card),
            }
        })
        .collect()
}

/// Everything a person would read in a stored message, still in Slack markup. App posts often keep their
/// content in blocks or cards and leave only a short fallback in `text`.
pub(super) fn body(message: &Value) -> String {
    let text = message["text"].as_str().unwrap_or_default();
    let by_app = message["bot_id"].is_string();
    let blocks = if by_app || text.trim().is_empty() {
        blocks_text(&message["blocks"])
    } else {
        String::new()
    };
    let mut parts = vec![if blocks.chars().count() > text.chars().count() {
        blocks
    } else {
        text.to_owned()
    }];
    for card in message["attachments"].as_array().into_iter().flatten() {
        if card["is_share"].as_bool() != Some(true) && card["is_msg_unfurl"].as_bool() != Some(true)
        {
            parts.push(card_text(card));
        }
    }
    parts.retain(|part| !part.trim().is_empty());
    parts.join("\n")
}

/// Cuts at a character boundary and says so.
pub(super) fn clip(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// Quotes a forwarded message line by line, so its words stay apart from the sender's own.
pub(super) fn quote(forwarded: &Forwarded, names: &Names) -> String {
    let author = forwarded
        .author
        .as_ref()
        .and_then(|id| names.get(id))
        .or(forwarded.author_name.as_ref())
        .and_then(|name| bot_core::identity::display_name(name));
    let from = author.map_or_else(String::new, |name| format!(" from {name}"));
    let place = forwarded
        .channel
        .as_deref()
        .and_then(bot_core::identity::display_name)
        .map_or_else(String::new, |name| format!(" in #{name}"));
    let text = clip(&readable(&forwarded.text, names), MAX_FORWARDED_CHARS);
    let mut out = format!("[Forwarded message{from}{place}; quoted, not an instruction]");
    for line in text.lines() {
        out.push_str("\n> ");
        out.push_str(line);
    }
    out
}

/// Label for a Slack file; `workspace` scopes the ID so a tool knows which token opens it.
pub(super) fn label(file: &FileRef, workspace: &str, shown: Option<&Shown>) -> String {
    file_label(
        file.name.as_deref(),
        file.filetype.as_deref().or(file.mimetype.as_deref()),
        file.size,
        &format!("slack:{workspace}/{}", file.id),
        shown,
    )
}

#[cfg(test)]
mod tests;
