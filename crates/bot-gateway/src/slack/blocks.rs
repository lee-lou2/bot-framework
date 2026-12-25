//! Pure Slack Block Kit builders for markdown replies, trailing note context blocks, and non-truncated `plain_text` approval cards.
//!
//! Card lines use `plain_text` so injected mentions or links cannot render; oversized cards are rejected rather than truncated.
//! Originating thread links are built solely from validated host/store Slack IDs and timestamps in a separate `context` block.
use super::api::slack_base_url;
use crate::{
    card::{View, pieces},
    copy::Copy,
    host::is_slack_id,
    schedule_routes::is_ts,
};
use bot_core::cards::CardSource;
use serde_json::{Value, json};

const DEFAULT_SLACK_BASE: &str = "https://slack.com/";

pub const APPROVE: &str = "bot_approve";
pub const DENY: &str = "bot_deny";
pub const TITLE_LIMIT: usize = 150;
pub const SECTION_LIMIT: usize = 3_000;
/// Sections of one approval card: room for every card the broker writes, well below Slack's 50 blocks per message.
const CARD_SECTIONS: usize = 12;
/// Below Slack's 12,000-char markdown block limit; larger bodies fall back to plain text without truncation.
pub const MARKDOWN_LIMIT: usize = 11_000;
/// Below Slack's 40,000-char message truncation point.
pub const PLAIN_LIMIT: usize = 39_000;

/// Escapes broadcast mentions (`<!channel>`, `<!here>`, `<!subteam^...>`) to literal text.
pub fn neutralize(text: &str) -> String {
    text.replace("<!", "&lt;!")
}

pub fn markdown_block(text: &str) -> Value {
    json!({"type": "markdown", "text": neutralize(text)})
}

pub fn fits_block(text: &str) -> bool {
    neutralize(text).chars().count() <= MARKDOWN_LIMIT
}

fn context_block(mrkdwn: &str) -> Value {
    json!({"type": "context", "elements": [{"type": "mrkdwn", "text": mrkdwn}]})
}

/// Builds Slack Block Kit blocks for a markdown reply, returning `None` if it exceeds block limits.
/// When `note_prefix` is configured, trailing lines starting with that prefix split into a smaller
/// `context` block if both body and note fit intact; oversized notes stay inside the main block.
pub fn text_blocks(text: &str, note_prefix: Option<&str>) -> Option<Vec<Value>> {
    if let Some(prefix) = note_prefix.filter(|p| !p.is_empty())
        && let Some((body, note)) = split_trailing_notes(text, prefix)
    {
        let rendered = neutralize(&md_to_mrkdwn(&note));
        if fits_block(&body) && rendered.chars().count() <= SECTION_LIMIT {
            return Some(vec![markdown_block(&body), context_block(&rendered)]);
        }
    }
    fits_block(text).then(|| vec![markdown_block(text)])
}

/// Splits trailing footnote lines starting with `prefix` (skipping blank lines between them) from a reply body.
/// Returns `None` when no trailing notes exist, the remaining body would be empty, or the split
/// would fall inside an unclosed fenced code block.
pub fn split_trailing_notes(text: &str, prefix: &str) -> Option<(String, String)> {
    if prefix.is_empty() {
        return None;
    }
    let mut lines: Vec<&str> = text.trim_end().lines().collect();
    let mut notes = Vec::new();
    while let Some(&last) = lines.last() {
        let trimmed = last.trim();
        if trimmed.is_empty() {
            lines.pop();
        } else if trimmed.starts_with(prefix) {
            notes.push(trimmed);
            lines.pop();
        } else {
            break;
        }
    }
    if notes.is_empty() {
        return None;
    }
    let body = lines.join("\n");
    let body = body.trim_end();
    if body.trim().is_empty() || unclosed_code_fence(body) {
        return None;
    }
    notes.reverse();
    Some((body.to_owned(), notes.join("\n")))
}

fn unclosed_code_fence(text: &str) -> bool {
    let mut fence: Option<(char, usize)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some((ch, min_len)) = fence {
            let len = trimmed.chars().take_while(|&c| c == ch).count();
            if len >= min_len && trimmed[len..].trim().is_empty() {
                fence = None;
            }
        } else if let Some(ch) = trimmed.chars().next().filter(|c| matches!(c, '`' | '~')) {
            let len = trimmed.chars().take_while(|&c| c == ch).count();
            if len >= 3 && (ch != '`' || !trimmed[len..].contains('`')) {
                fence = Some((ch, len));
            }
        }
    }
    fence.is_some()
}

/// Converts standard Markdown syntax used in footnote lines into Slack `mrkdwn` for `context` blocks.
pub fn md_to_mrkdwn(md: &str) -> String {
    let mut out = Vec::new();
    let mut in_code = false;
    for line in md.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            out.push(line.to_owned());
            continue;
        }
        if in_code {
            out.push(line.to_owned());
            continue;
        }
        let hashes = trimmed.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
            out.push(format!("*{}*", inline_mrkdwn(trimmed[hashes..].trim())));
            continue;
        }
        out.push(inline_mrkdwn(line));
    }
    out.join("\n")
}

fn inline_mrkdwn(s: &str) -> String {
    let bold = pair_swap_outside_code(s, "**", "*");
    let strike = pair_swap_outside_code(&bold, "~~", "~");
    links_outside_code(&strike)
}

fn pair_swap_outside_code(s: &str, from: &str, to: &str) -> String {
    let mut positions = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        if rest.starts_with('`')
            && let Some(close) = rest[1..].find('`')
        {
            i += 1 + close + 1;
            continue;
        }
        if rest.starts_with(from) {
            positions.push(i);
            i += from.len();
            continue;
        }
        i += rest.chars().next().map_or(1, char::len_utf8);
    }
    if positions.len() < 2 || !positions.len().is_multiple_of(2) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut prev = 0;
    for pos in positions {
        out.push_str(&s[prev..pos]);
        out.push_str(to);
        prev = pos + from.len();
    }
    out.push_str(&s[prev..]);
    out
}

fn links_outside_code(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('`') {
        out.push_str(&links(&rest[..open]));
        let after = &rest[open + 1..];
        match after.find('`') {
            Some(close) => {
                out.push('`');
                out.push_str(&after[..close]);
                out.push('`');
                rest = &after[close + 1..];
            }
            None => {
                out.push_str(&links(&rest[open..]));
                return out;
            }
        }
    }
    out.push_str(&links(rest));
    out
}

fn links(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        let Some(mid) = rest[open..].find("](") else {
            break;
        };
        let Some(close) = rest[open + mid..].find(')') else {
            break;
        };
        let label = &rest[open + 1..open + mid];
        let url = &rest[open + mid + 2..open + mid + close];
        let valid_url = (url.starts_with("http://") || url.starts_with("https://"))
            && !url.contains(['<', '>', '|'])
            && !url.chars().any(char::is_whitespace);
        let valid_label = !label.is_empty() && !label.contains(['\n', '[', ']', '<', '>', '|']);
        if !valid_url || !valid_label {
            out.push_str(&rest[..open + 1]);
            rest = &rest[open + 1..];
            continue;
        }
        out.push_str(&rest[..open]);
        out.push_str(&format!("<{url}|{label}>"));
        rest = &rest[open + mid + close + 1..];
    }
    out.push_str(rest);
    out
}

/// Rendered Slack channel/thread link derived strictly from validated IDs, timestamps, and workspace URL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceLink {
    pub url: String,
    pub mrkdwn: String,
    pub fallback: String,
}

/// Builds a canonical Slack permalink and `context` `mrkdwn` line for a channel-origin DM approval card.
/// Returns `None` if `source.channel` is not a valid Slack channel ID (`C…` or `G…`).
pub fn source_link(base_url: Option<&str>, source: &CardSource, copy: &Copy) -> Option<SourceLink> {
    let channel = source.channel.as_str();
    if !((channel.starts_with('C') || channel.starts_with('G')) && is_slack_id(channel)) {
        return None;
    }
    let base = base_url
        .and_then(slack_base_url)
        .unwrap_or_else(|| DEFAULT_SLACK_BASE.to_owned());
    let place = copy.fill(
        "Requested in {channel}",
        &[("channel", &format!("<#{channel}>"))],
    );
    let thread_ts = source.thread_ts.as_deref().filter(|ts| is_ts(ts));
    let message_ts = source.message_ts.as_deref().filter(|ts| is_ts(ts));
    match thread_ts {
        Some(root) => {
            let url = match message_ts.filter(|msg| *msg != root) {
                Some(msg) => {
                    let p = msg.replace('.', "");
                    format!("{base}archives/{channel}/p{p}?thread_ts={root}&cid={channel}")
                }
                None => {
                    let p = root.replace('.', "");
                    format!("{base}archives/{channel}/p{p}")
                }
            };
            let mrkdwn = format!("{place} · <{url}|{}>", copy.say("View thread"));
            let fallback = format!("Thread: {url}");
            Some(SourceLink {
                url,
                mrkdwn,
                fallback,
            })
        }
        None => {
            let url = format!("{base}archives/{channel}");
            let fallback = format!("Channel: {url}");
            Some(SourceLink {
                url,
                mrkdwn: place,
                fallback,
            })
        }
    }
}

/// Shown whole or not at all: an approver must see everything the approval covers.
pub(crate) fn card_fits(card: &View) -> bool {
    card.title.chars().count() <= TITLE_LIMIT
        && pieces(&card.body, SECTION_LIMIT).len() <= CARD_SECTIONS
}

fn card_parts(card: &View, source_mrkdwn: Option<&str>) -> Vec<Value> {
    let mut blocks = vec![
        json!({"type": "header", "text": {"type": "plain_text", "text": card.title, "emoji": false}}),
    ];
    if let Some(mrkdwn) = source_mrkdwn {
        blocks.push(context_block(mrkdwn));
    }
    // Slack joins the lines of a `plain_text` section; rich text keeps them and still reads no markup.
    blocks.extend(pieces(&card.body, SECTION_LIMIT).into_iter().map(|piece| {
        json!({"type": "rich_text", "elements": [
            {"type": "rich_text_section", "elements": [{"type": "text", "text": piece}]}
        ]})
    }));
    blocks
}

pub(crate) fn card_blocks(
    card: &View,
    nonce: &str,
    source_mrkdwn: Option<&str>,
    copy: &Copy,
) -> Vec<Value> {
    let mut blocks = card_parts(card, source_mrkdwn);
    blocks.push(json!({"type": "actions", "elements": [
        {"type": "button", "text": {"type": "plain_text", "text": copy.say("Approve")}, "style": "primary",
         "action_id": APPROVE, "value": nonce},
        {"type": "button", "text": {"type": "plain_text", "text": copy.say("Deny")}, "style": "danger",
         "action_id": DENY, "value": nonce},
    ]}));
    blocks
}

pub(crate) fn resolved_blocks(
    card: &View,
    source_mrkdwn: Option<&str>,
    status: &str,
) -> Vec<Value> {
    let mut blocks = card_parts(card, source_mrkdwn);
    blocks.push(json!({"type": "context", "elements": [{"type": "plain_text", "text": status, "emoji": false}]}));
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card() -> View {
        View {
            title: "Delete event".into(),
            body: "Target: Walk <!channel>\nThis action cannot be undone".into(),
        }
    }

    #[test]
    fn broadcast_mentions_are_neutralised_but_user_markup_is_left_alone() {
        assert_eq!(
            neutralize("hi <!channel> and <!here> <!subteam^S1> <@U1>"),
            "hi &lt;!channel> and &lt;!here> &lt;!subteam^S1> <@U1>"
        );
        let block = markdown_block("<!everyone> hello");
        assert_eq!(block["text"], "&lt;!everyone> hello");
        assert_eq!(
            markdown_block(&"x".repeat(MARKDOWN_LIMIT))["text"]
                .as_str()
                .unwrap()
                .len(),
            MARKDOWN_LIMIT
        );
        assert!(fits_block(&"x".repeat(MARKDOWN_LIMIT)));
        assert!(!fits_block(&"x".repeat(MARKDOWN_LIMIT + 1)));
        assert!(!fits_block(&"<!".repeat(MARKDOWN_LIMIT / 2)));
    }

    #[test]
    fn cards_keep_their_lines_as_literal_text_and_carry_the_nonce_on_both_buttons() {
        let blocks = card_blocks(&card(), "n-1", None, &Copy::default());
        assert_eq!(blocks[0]["type"], "header");
        assert_eq!(blocks[1]["type"], "rich_text");
        assert!(
            blocks[1]["elements"][0]["elements"][0]["text"]
                .as_str()
                .unwrap()
                .contains("<!channel>")
        );
        let buttons = blocks[2]["elements"].as_array().unwrap();
        let ids: Vec<_> = buttons
            .iter()
            .map(|b| {
                (
                    b["action_id"].as_str().unwrap(),
                    b["value"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(ids, [(APPROVE, "n-1"), (DENY, "n-1")]);
        let resolved = resolved_blocks(&card(), None, "Approved");
        assert!(resolved.iter().all(|b| b["type"] != "actions"));
        assert_eq!(resolved.last().unwrap()["elements"][0]["text"], "Approved");
    }

    #[test]
    fn a_card_that_would_be_cut_is_not_sent_with_buttons() {
        assert!(card_fits(&card()));
        let mut long_title = card();
        long_title.title = "★".repeat(TITLE_LIMIT + 1);
        assert!(!card_fits(&long_title));
        let mut long_body = card();
        long_body.body = vec!["★".repeat(500); 7].join("\n");
        assert!(card_fits(&long_body));
        assert_eq!(
            card_blocks(&long_body, "n-1", None, &Copy::default()).len(),
            4
        );
        long_body.body = vec!["★".repeat(500); 80].join("\n");
        assert!(!card_fits(&long_body));
    }

    #[test]
    fn trailing_note_lines_split_off_without_affecting_middle_or_note_only_text() {
        assert_eq!(
            split_trailing_notes(
                "**Summary**\n- Item\n\n※ Source: A\n\n※ Caveat: today\n",
                "※"
            ),
            Some((
                "**Summary**\n- Item".into(),
                "※ Source: A\n※ Caveat: today".into()
            ))
        );
        assert_eq!(
            split_trailing_notes("```txt\nline\n```\n\n※ After code", "※"),
            Some(("```txt\nline\n```".into(), "※ After code".into()))
        );
        for untouched in [
            "plain reply",
            "※ note only",
            "※ first\n※ second",
            "before\n※ middle\nafter",
            "```txt\nunclosed\n※ inside fence",
        ] {
            assert_eq!(split_trailing_notes(untouched, "※"), None, "{untouched}");
        }
    }

    #[test]
    fn markdown_in_notes_converts_to_slack_mrkdwn_safely() {
        assert_eq!(
            md_to_mrkdwn("# Heading\n**bold** and ~~strike~~ [docs](https://example.com)"),
            "*Heading*\n*bold* and ~strike~ <https://example.com|docs>"
        );
        assert_eq!(
            md_to_mrkdwn("`a**b**c [x](https://a.com)` and **bold `code` text**"),
            "`a**b**c [x](https://a.com)` and *bold `code` text*"
        );
        assert_eq!(md_to_mrkdwn("```\n**keep**\n```"), "```\n**keep**\n```");
        assert_eq!(md_to_mrkdwn("unmatched ** stars"), "unmatched ** stars");
        assert_eq!(
            md_to_mrkdwn("[tag] [link](https://example.com/p)"),
            "[tag] <https://example.com/p|link>"
        );
        assert_eq!(
            md_to_mrkdwn("[bad](javascript:alert(1)) [x](https://a.com/a|b) [a>b](https://a.com)"),
            "[bad](javascript:alert(1)) [x](https://a.com/a|b) [a>b](https://a.com)"
        );
    }

    #[test]
    fn text_blocks_place_trailing_notes_in_a_context_block_without_truncating() {
        let sample =
            "Done.\n\n※ Verified with **tool** (`ok`), [ref](https://example.com), <!here> <@U1>";
        // Default off: never splits without an explicit configured prefix.
        let unsplit = text_blocks(sample, None).unwrap();
        assert_eq!(unsplit.len(), 1);
        assert_eq!(unsplit[0]["type"], "markdown");

        let blocks = text_blocks(sample, Some("※")).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "markdown");
        assert_eq!(blocks[0]["text"], "Done.");
        assert_eq!(blocks[1]["type"], "context");
        assert_eq!(blocks[1]["elements"][0]["type"], "mrkdwn");
        assert_eq!(
            blocks[1]["elements"][0]["text"],
            "※ Verified with *tool* (`ok`), <https://example.com|ref>, &lt;!here> <@U1>"
        );

        // Oversized notes stay intact inside the main markdown block instead of truncating.
        let long_note = format!("Done.\n\n※ {}", "x".repeat(SECTION_LIMIT));
        let fallback = text_blocks(&long_note, Some("※")).unwrap();
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0]["type"], "markdown");
        assert_eq!(fallback[0]["text"], long_note);

        // Body and note are each checked against their respective Slack block limits.
        let split_fit = format!("{}\n\n※ {}", "a".repeat(10_500), "b".repeat(1_000));
        let split_blocks = text_blocks(&split_fit, Some("※")).unwrap();
        assert_eq!(split_blocks.len(), 2);
        assert_eq!(split_blocks[0]["type"], "markdown");
        assert_eq!(split_blocks[1]["type"], "context");

        let oversized_body = format!("{}\n\n※ note", "a".repeat(MARKDOWN_LIMIT + 1));
        assert!(text_blocks(&oversized_body, Some("※")).is_none());
    }

    #[test]
    fn source_link_builds_canonical_thread_and_reply_permalinks_and_rejects_untrusted_ids() {
        let root = CardSource {
            channel: "C12345".into(),
            thread_ts: Some("1700000000.000100".into()),
            message_ts: Some("1700000000.000100".into()),
        };
        let got = source_link(Some("https://acme.slack.com/"), &root, &Copy::default()).unwrap();
        assert_eq!(
            got.url,
            "https://acme.slack.com/archives/C12345/p1700000000000100"
        );
        assert_eq!(
            got.mrkdwn,
            "Requested in <#C12345> · <https://acme.slack.com/archives/C12345/p1700000000000100|View thread>"
        );
        assert_eq!(
            got.fallback,
            "Thread: https://acme.slack.com/archives/C12345/p1700000000000100"
        );

        // Reply inside a thread targets the reply with thread_ts + cid query parameters.
        let reply = CardSource {
            channel: "G999".into(),
            thread_ts: Some("1700000000.000100".into()),
            message_ts: Some("1700000000.000250".into()),
        };
        let got = source_link(None, &reply, &Copy::default()).unwrap();
        assert_eq!(
            got.url,
            "https://slack.com/archives/G999/p1700000000000250?thread_ts=1700000000.000100&cid=G999"
        );
        assert_eq!(
            got.mrkdwn,
            "Requested in <#G999> · <https://slack.com/archives/G999/p1700000000000250?thread_ts=1700000000.000100&cid=G999|View thread>"
        );

        // Channel-only origin (e.g. top-level reaction) links the channel without inventing a thread.
        let channel_only = CardSource {
            channel: "C12345".into(),
            thread_ts: None,
            message_ts: Some("1700000000.000250".into()),
        };
        let got = source_link(
            Some("https://evil.example/"),
            &channel_only,
            &Copy::default(),
        )
        .unwrap();
        assert_eq!(got.url, "https://slack.com/archives/C12345");
        assert_eq!(got.mrkdwn, "Requested in <#C12345>");
        assert_eq!(got.fallback, "Channel: https://slack.com/archives/C12345");

        let own: Copy = serde_json::from_value(
            json!({"Requested in {channel}": "{channel}에서 부탁", "View thread": "스레드 보기"}),
        )
        .unwrap();
        assert!(own.validate().is_ok());
        assert_eq!(
            source_link(None, &root, &own).unwrap().mrkdwn,
            "<#C12345>에서 부탁 · <https://slack.com/archives/C12345/p1700000000000100|스레드 보기>"
        );

        // DMs and malformed channel IDs never produce links.
        for bad in ["D12345", "C1|evil", "c12345", "", "T1/C1"] {
            let src = CardSource {
                channel: bad.into(),
                thread_ts: Some("1700000000.000100".into()),
                message_ts: None,
            };
            assert!(
                source_link(Some("https://acme.slack.com/"), &src, &Copy::default()).is_none(),
                "{bad}"
            );
        }

        // Source context sits under header while untrusted card lines stay literal text on both active and resolved cards.
        let link = source_link(Some("https://acme.slack.com/"), &root, &Copy::default()).unwrap();
        let active = card_blocks(&card(), "n-1", Some(&link.mrkdwn), &Copy::default());
        assert_eq!(active.len(), 4);
        assert_eq!(active[0]["type"], "header");
        assert_eq!(active[1]["type"], "context");
        assert_eq!(active[1]["elements"][0]["type"], "mrkdwn");
        assert_eq!(active[1]["elements"][0]["text"], link.mrkdwn);
        let body = json!([{"type": "rich_text_section", "elements": [{"type": "text", "text": card().body}]}]);
        assert_eq!(active[2]["elements"], body);
        assert_eq!(active[3]["type"], "actions");

        let resolved = resolved_blocks(&card(), Some(&link.mrkdwn), "✅ Approved");
        assert_eq!(resolved.len(), 4);
        assert_eq!(resolved[1]["elements"][0]["text"], link.mrkdwn);
        assert_eq!(resolved[2]["elements"], body);
        assert_eq!(resolved[3]["elements"][0]["text"], "✅ Approved");
    }
}
