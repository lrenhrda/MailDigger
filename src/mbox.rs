use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use mail_parser::{Address, HeaderValue, MessageParser, MimeHeaders};

use crate::html::html_to_text;

/// Maximum UTF-8 bytes of body text indexed per email for FTS5.
/// Keeps the full-text index compact even if an email contains huge logs.
pub const MAX_INDEXED_BODY_BYTES: usize = 256 * 1024;

/// Maximum UTF-8 bytes rendered in the TUI preview pane for a single email.
pub const MAX_PREVIEW_BODY_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone)]
pub struct RawMboxMessage {
    pub offset: u64,
    pub length: u64,
    pub fallback_ts: i64,
    pub raw: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ParsedEmail {
    pub offset: u64,
    pub length: u64,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub gm_thread_id: Option<String>,
    pub labels: String,
    pub from_display: String,
    pub from_addr: String,
    pub to_display: String,
    pub cc_display: String,
    pub subject: String,
    pub date_ts: i64,
    pub date_str: String,
    pub attachment_count: u32,
    pub attachment_names: String,
    pub snippet: String,
    pub body_text: String,
}

#[derive(Debug, Clone)]
pub struct AttachmentInfo {
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct RenderedEmail {
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date: String,
    pub subject: String,
    pub message_id: String,
    pub labels: String,
    pub attachments: Vec<AttachmentInfo>,
    pub body_text: String,
    pub rendered_from_html: bool,
    pub raw_text: String,
}

/// Checks whether a line is an mbox `From ` message separator line.
/// Matches standard mbox, Gmail Takeout (`From 1234@xxx Mon Jan 01 00:00:00 +0000 2022`),
/// Thunderbird (`From - Mon Jan 1 00:00:00 2020`), Apple Mail, etc.,
/// while avoiding false splits on unescaped prose lines like `"From time to time..."`.
pub fn is_mbox_from_line(line: &[u8]) -> bool {
    if !line.starts_with(b"From ") {
        return false;
    }
    let trimmed = trim_line_end(line);
    if trimmed.len() < 16 {
        return false;
    }
    // Skip "From " and the envelope sender token
    let rest = &trimmed[5..];
    let Some(space_pos) = rest.iter().position(|&b| b == b' ' || b == b'\t') else {
        return false;
    };
    let date_part = rest[space_pos..].trim_ascii_start();
    if date_part.len() < 10 {
        return false;
    }

    // Look for a time token `HH:MM:SS` or `HH:MM` and a 4-digit year (19xx or 20xx)
    // or a 3-letter weekday at the start of the date part.
    let has_weekday = starts_with_weekday(date_part);
    let has_time = contains_time_pattern(date_part);
    let has_year = contains_year_pattern(date_part);

    (has_weekday && has_time) || (has_time && has_year)
}

fn trim_line_end(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && (line[end - 1] == b'\n' || line[end - 1] == b'\r') {
        end -= 1;
    }
    &line[..end]
}

fn starts_with_weekday(s: &[u8]) -> bool {
    if s.len() < 4 || s[3] != b' ' {
        return false;
    }
    matches!(
        &s[..3],
        b"Mon" | b"Tue" | b"Wed" | b"Thu" | b"Fri" | b"Sat" | b"Sun"
    )
}

fn contains_time_pattern(s: &[u8]) -> bool {
    // Match DD:DD:DD or D:DD:DD or DD:DD
    if s.len() < 5 {
        return false;
    }
    for i in 0..s.len().saturating_sub(4) {
        if s[i].is_ascii_digit()
            && s[i + 1] == b':'
            && s[i + 2].is_ascii_digit()
            && s[i + 3].is_ascii_digit()
        {
            return true;
        }
    }
    false
}

fn contains_year_pattern(s: &[u8]) -> bool {
    if s.len() < 4 {
        return false;
    }
    for i in 0..=s.len() - 4 {
        let w = &s[i..i + 4];
        if (w[0] == b'1' && w[1] == b'9' || w[0] == b'2' && w[1] == b'0')
            && w[2].is_ascii_digit()
            && w[3].is_ascii_digit()
        {
            let before_ok = i == 0 || !s[i - 1].is_ascii_digit();
            let after_ok = i + 4 == s.len() || !s[i + 4].is_ascii_digit();
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// Best-effort parsing of the timestamp in an mbox `From ` separator line.
pub fn parse_from_line_timestamp(line: &[u8]) -> i64 {
    let trimmed = trim_line_end(line);
    if !trimmed.starts_with(b"From ") {
        return 0;
    }
    let rest = &trimmed[5..];
    let Some(space_pos) = rest.iter().position(|&b| b == b' ' || b == b'\t') else {
        return 0;
    };
    let Ok(date_str) = std::str::from_utf8(rest[space_pos..].trim_ascii()) else {
        return 0;
    };

    // Normalize multiple spaces (e.g., "Jan  1" -> "Jan 1")
    let normalized: String = date_str.split_whitespace().collect::<Vec<_>>().join(" ");

    // Common formats:
    // "Mon Jan 1 00:00:00 +0000 2022" (Gmail Takeout)
    // "Mon Jan 1 00:00:00 2022"       (standard ctime / Thunderbird)
    // "Mon Jan 1 00:00:00 UTC 2022"
    if let Ok(dt) = DateTime::parse_from_str(&normalized, "%a %b %e %H:%M:%S %z %Y") {
        return dt.timestamp();
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(&normalized, "%a %b %e %H:%M:%S %Y") {
        return Utc.from_utc_datetime(&ndt).timestamp();
    }
    // Strip timezone abbreviation like UTC/GMT/EST if 6 tokens
    let parts: Vec<&str> = normalized.split(' ').collect();
    if parts.len() == 6 {
        let without_tz = format!(
            "{} {} {} {} {}",
            parts[0], parts[1], parts[2], parts[3], parts[5]
        );
        if let Ok(ndt) = NaiveDateTime::parse_from_str(&without_tz, "%a %b %e %H:%M:%S %Y") {
            return Utc.from_utc_datetime(&ndt).timestamp();
        }
    }
    0
}

/// Streams an `.mbox` file and invokes `on_message` for every message found.
/// Updates `bytes_read` incrementally for progress reporting.
pub fn scan_mbox_streaming<F>(
    path: &Path,
    bytes_read: Arc<AtomicU64>,
    mut on_message: F,
) -> Result<u64>
where
    F: FnMut(RawMboxMessage) -> Result<()>,
{
    let file = File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let mut reader = BufReader::with_capacity(2 * 1024 * 1024, file);

    let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut current_raw: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut current_offset: u64 = 0;
    let mut current_fallback_ts: i64 = 0;
    let mut in_message = false;
    let mut pos: u64 = 0;
    let mut count: u64 = 0;
    let mut prev_line_blank = true;

    loop {
        line_buf.clear();
        let n = reader.read_until(b'\n', &mut line_buf)?;
        if n == 0 {
            break;
        }
        let line_start = pos;
        pos += n as u64;
        bytes_read.store(pos, Ordering::Relaxed);

        let is_start = if !in_message && line_start == 0 {
            line_buf.starts_with(b"From ")
        } else {
            // Standard mbox separates messages with a blank line + From line,
            // though some exporters omit the blank line. Allowing strict From-line
            // match even without blank line catches both while avoiding false positives.
            is_mbox_from_line(&line_buf) && (prev_line_blank || strictly_mbox_from_line(&line_buf))
        };

        if is_start {
            if in_message {
                emit_message(
                    &mut current_raw,
                    current_offset,
                    current_fallback_ts,
                    &mut on_message,
                )?;
                count += 1;
            }
            in_message = true;
            current_offset = pos; // Message RFC 5322 bytes start right after the `From ` line
            current_fallback_ts = parse_from_line_timestamp(&line_buf);
            current_raw.clear();
            prev_line_blank = false;
            continue;
        }

        // If the file doesn't start with a `From ` line (e.g. raw single .eml fed in),
        // treat offset 0 as start of a message.
        if !in_message {
            in_message = true;
            current_offset = line_start;
            current_fallback_ts = 0;
        }

        prev_line_blank = line_buf == b"\n" || line_buf == b"\r\n";
        current_raw.extend_from_slice(&line_buf);
    }

    if in_message && !current_raw.is_empty() {
        emit_message(
            &mut current_raw,
            current_offset,
            current_fallback_ts,
            &mut on_message,
        )?;
        count += 1;
    }

    Ok(count)
}

fn strictly_mbox_from_line(line: &[u8]) -> bool {
    let trimmed = trim_line_end(line);
    if !trimmed.starts_with(b"From ") {
        return false;
    }
    let rest = &trimmed[5..];
    let Some(space_pos) = rest.iter().position(|&b| b == b' ' || b == b'\t') else {
        return false;
    };
    let date_part = rest[space_pos..].trim_ascii_start();
    starts_with_weekday(date_part)
        && contains_time_pattern(date_part)
        && contains_year_pattern(date_part)
}

fn emit_message<F>(
    raw_buf: &mut Vec<u8>,
    offset: u64,
    fallback_ts: i64,
    on_message: &mut F,
) -> Result<()>
where
    F: FnMut(RawMboxMessage) -> Result<()>,
{
    // Strip a single trailing blank separator line (mbox delimiter before next `From `)
    let mut trimmed_len = raw_buf.len();
    if trimmed_len >= 4 && &raw_buf[trimmed_len - 4..] == b"\r\n\r\n" {
        trimmed_len -= 2;
    } else if trimmed_len >= 2 && &raw_buf[trimmed_len - 2..] == b"\n\n" {
        trimmed_len -= 1;
    }
    raw_buf.truncate(trimmed_len);

    let raw = std::mem::take(raw_buf);
    let length = raw.len() as u64;
    on_message(RawMboxMessage {
        offset,
        length,
        fallback_ts,
        raw,
    })
}

/// Unescapes mboxrd / mboxo `>From ` lines: strips one leading `>` from any line
/// matching `^>+From `.
pub fn unescape_mbox_from(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut start = 0;
    while start < raw.len() {
        let end = match raw[start..].iter().position(|&b| b == b'\n') {
            Some(rel) => start + rel + 1,
            None => raw.len(),
        };
        let line = &raw[start..end];
        if is_escaped_from_line(line) {
            out.extend_from_slice(&line[1..]);
        } else {
            out.extend_from_slice(line);
        }
        start = end;
    }
    out
}

fn is_escaped_from_line(line: &[u8]) -> bool {
    if !line.starts_with(b">") {
        return false;
    }
    let mut i = 0;
    while i < line.len() && line[i] == b'>' {
        i += 1;
    }
    line[i..].starts_with(b"From ")
}

/// Reads a single message directly from the `.mbox` file by byte offset and length,
/// applying mboxrd `>From ` unescaping.
pub fn read_message_raw(file: &mut File, offset: u64, length: u64) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; length as usize];
    file.read_exact(&mut buf)?;
    Ok(unescape_mbox_from(&buf))
}

/// Parses a raw message for indexing into SQLite + FTS5.
pub fn parse_for_index(msg: RawMboxMessage) -> ParsedEmail {
    let unescaped = unescape_mbox_from(&msg.raw);
    let parser = MessageParser::default();

    let Some(parsed) = parser.parse(&unescaped) else {
        return ParsedEmail {
            offset: msg.offset,
            length: msg.length,
            message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            gm_thread_id: None,
            labels: String::new(),
            from_display: "(unparseable)".to_string(),
            from_addr: String::new(),
            to_display: String::new(),
            cc_display: String::new(),
            subject: "(unparseable message)".to_string(),
            date_ts: msg.fallback_ts,
            date_str: format_timestamp(msg.fallback_ts),
            attachment_count: 0,
            attachment_names: String::new(),
            snippet: String::new(),
            body_text: String::new(),
        };
    };

    let message_id = parsed.message_id().map(normalize_msg_id).filter(|s| !s.is_empty());
    let in_reply_to = extract_first_id(parsed.in_reply_to());
    let references = extract_id_list(parsed.references());

    let gm_thread_id = parsed
        .header("X-GM-THRID")
        .and_then(header_to_string)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let labels = parsed
        .header("X-Gmail-Labels")
        .and_then(header_to_string)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let (from_display, from_addr) = format_from(parsed.from());
    let to_display = format_address_list(parsed.to());
    let cc_display = format_address_list(parsed.cc());
    let subject = parsed
        .subject()
        .map(|s| clean_single_line(s))
        .unwrap_or_else(|| "(no subject)".to_string());

    let date_ts = parsed
        .date()
        .map(|d| d.to_timestamp())
        .unwrap_or(msg.fallback_ts);
    let date_str = format_timestamp(date_ts);

    let mut att_names = Vec::new();
    let mut attachment_count: u32 = 0;
    for part in parsed.attachments() {
        attachment_count += 1;
        if let Some(name) = part.attachment_name() {
            let cleaned = clean_single_line(name);
            if !cleaned.is_empty() {
                att_names.push(cleaned);
            }
        }
    }
    let attachment_names = att_names.join(", ");

    let (body_text, _) = extract_readable_body(&parsed, MAX_INDEXED_BODY_BYTES);
    let snippet = make_snippet(&body_text, 160);

    ParsedEmail {
        offset: msg.offset,
        length: msg.length,
        message_id,
        in_reply_to,
        references,
        gm_thread_id,
        labels,
        from_display,
        from_addr,
        to_display,
        cc_display,
        subject,
        date_ts,
        date_str,
        attachment_count,
        attachment_names,
        snippet,
        body_text,
    }
}

/// Parses a raw RFC 5322 message on demand for rich TUI viewing.
pub fn parse_message_detail(raw: &[u8]) -> RenderedEmail {
    let raw_text = String::from_utf8_lossy(raw).into_owned();
    let parser = MessageParser::default();
    let Some(parsed) = parser.parse(raw) else {
        return RenderedEmail {
            from: "(unparseable)".into(),
            to: String::new(),
            cc: String::new(),
            date: String::new(),
            subject: "(unparseable message)".into(),
            message_id: String::new(),
            labels: String::new(),
            attachments: Vec::new(),
            body_text: raw_text.chars().take(16_384).collect(),
            rendered_from_html: false,
            raw_text,
        };
    };

    let (from, _) = format_from(parsed.from());
    let to = format_address_list(parsed.to());
    let cc = format_address_list(parsed.cc());
    let date = parsed
        .date()
        .map(|d| format_timestamp_full(d.to_timestamp()))
        .unwrap_or_default();
    let subject = parsed
        .subject()
        .map(clean_single_line)
        .unwrap_or_else(|| "(no subject)".to_string());
    let message_id = parsed.message_id().unwrap_or_default().to_string();
    let labels = parsed
        .header("X-Gmail-Labels")
        .and_then(header_to_string)
        .unwrap_or_default();

    let mut attachments = Vec::new();
    for part in parsed.attachments() {
        let filename = part
            .attachment_name()
            .map(clean_single_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(unnamed attachment)".to_string());
        let mime_type = part
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let size_bytes = part.contents().len();
        attachments.push(AttachmentInfo {
            filename,
            mime_type,
            size_bytes,
        });
    }

    let (body_text, rendered_from_html) = extract_readable_body(&parsed, MAX_PREVIEW_BODY_BYTES);

    RenderedEmail {
        from,
        to,
        cc,
        date,
        subject,
        message_id,
        labels,
        attachments,
        body_text,
        rendered_from_html,
        raw_text,
    }
}

fn extract_readable_body(parsed: &mail_parser::Message<'_>, max_bytes: usize) -> (String, bool) {
    let mut text = String::new();
    for part in parsed.text_bodies() {
        if let Some(s) = part.text_contents() {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            let remaining = max_bytes.saturating_sub(text.len());
            if remaining == 0 {
                break;
            }
            push_truncated_str(&mut text, s, remaining);
        }
    }

    if !text.trim().is_empty() {
        return (normalize_plain_text(&text), false);
    }

    // Fallback to HTML body parts
    let mut html_text = String::new();
    for part in parsed.html_bodies() {
        if let Some(s) = part.text_contents() {
            if !html_text.is_empty() {
                html_text.push_str("\n\n");
            }
            let remaining = max_bytes.saturating_sub(html_text.len());
            if remaining == 0 {
                break;
            }
            let converted = html_to_text(s, remaining);
            push_truncated_str(&mut html_text, &converted, remaining);
        }
    }

    if !html_text.trim().is_empty() {
        return (html_text, true);
    }

    (String::new(), false)
}

fn push_truncated_str(dst: &mut String, src: &str, max_bytes: usize) {
    if src.len() <= max_bytes {
        dst.push_str(src);
        return;
    }
    let mut cut = max_bytes;
    while cut > 0 && !src.is_char_boundary(cut) {
        cut -= 1;
    }
    dst.push_str(&src[..cut]);
}

fn normalize_plain_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank_run = 0u8;
    for line in s.lines() {
        let trimmed_end = line.trim_end_matches('\r');
        if trimmed_end.trim().is_empty() {
            blank_run = blank_run.saturating_add(1);
            if blank_run <= 2 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(trimmed_end);
            out.push('\n');
        }
    }
    out.trim_end().to_string()
}

fn make_snippet(body: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars);
    let mut last_space = true;
    for ch in body.chars() {
        if out.chars().count() >= max_chars {
            out.push('…');
            break;
        }
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            last_space = false;
        }
    }
    out.trim().to_string()
}

fn format_from(addr: Option<&Address<'_>>) -> (String, String) {
    let Some(addr) = addr else {
        return ("(unknown)".to_string(), String::new());
    };
    let Some(first) = addr.first() else {
        return ("(unknown)".to_string(), String::new());
    };
    let email = first
        .address()
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    let display = match (first.name(), first.address()) {
        (Some(name), Some(mail)) if !name.trim().is_empty() => {
            format!("{} <{}>", clean_single_line(name), mail.trim())
        }
        (_, Some(mail)) => mail.trim().to_string(),
        (Some(name), None) => clean_single_line(name),
        (None, None) => "(unknown)".to_string(),
    };
    (display, email)
}

fn format_address_list(addr: Option<&Address<'_>>) -> String {
    let Some(addr) = addr else {
        return String::new();
    };
    let mut items = Vec::new();
    for a in addr.iter() {
        match (a.name(), a.address()) {
            (Some(name), Some(mail)) if !name.trim().is_empty() => {
                items.push(format!("{} <{}>", clean_single_line(name), mail.trim()));
            }
            (_, Some(mail)) => items.push(mail.trim().to_string()),
            (Some(name), None) => items.push(clean_single_line(name)),
            (None, None) => {}
        }
    }
    items.join(", ")
}

fn header_to_string(hv: &HeaderValue<'_>) -> Option<String> {
    if let Some(t) = hv.as_text() {
        return Some(t.to_string());
    }
    if let Some(list) = hv.as_text_list() {
        return Some(list.join(", "));
    }
    None
}

fn normalize_msg_id(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_lowercase()
}

fn extract_first_id(hv: &HeaderValue<'_>) -> Option<String> {
    if let Some(t) = hv.as_text() {
        let id = normalize_msg_id(t);
        if !id.is_empty() {
            return Some(id);
        }
    }
    if let Some(list) = hv.as_text_list() {
        for item in list {
            let id = normalize_msg_id(item);
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

fn extract_id_list(hv: &HeaderValue<'_>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(list) = hv.as_text_list() {
        for item in list {
            for part in item.split_whitespace() {
                let id = normalize_msg_id(part);
                if !id.is_empty() {
                    out.push(id);
                }
            }
        }
    } else if let Some(t) = hv.as_text() {
        for part in t.split_whitespace() {
            let id = normalize_msg_id(part);
            if !id.is_empty() {
                out.push(id);
            }
        }
    }
    out
}

fn clean_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn format_timestamp(ts: i64) -> String {
    if ts == 0 {
        return "----/--/-- --:--".to_string();
    }
    match Utc.timestamp_opt(ts, 0).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M").to_string(),
        None => "----/--/-- --:--".to_string(),
    }
}

pub fn format_timestamp_full(ts: i64) -> String {
    if ts == 0 {
        return "(unknown date)".to_string();
    }
    match Utc.timestamp_opt(ts, 0).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        None => "(unknown date)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_valid_mbox_from_lines() {
        assert!(is_mbox_from_line(
            b"From 1739283749283@xxx Mon Jan 01 00:00:00 +0000 2022\n"
        ));
        assert!(is_mbox_from_line(b"From - Mon Jan  1 12:34:56 2020\r\n"));
        assert!(is_mbox_from_line(
            b"From alice@example.com Sat Dec 04 05:36:01 2026\n"
        ));
        assert!(!is_mbox_from_line(
            b"From time to time we see 2020 mentioned.\n"
        ));
        assert!(!is_mbox_from_line(b"From: alice@example.com\n"));
    }

    #[test]
    fn unescapes_mboxrd_from_lines() {
        let input = b"Hello\n>From someone\n>>From nested\n>Not from\n";
        let expected = b"Hello\nFrom someone\n>From nested\n>Not from\n";
        assert_eq!(unescape_mbox_from(input), expected);
    }

    #[test]
    fn parses_from_line_timestamps() {
        let ts1 = parse_from_line_timestamp(
            b"From 123@xxx Mon Jan 01 00:00:00 +0000 2024\n",
        );
        assert_eq!(ts1, 1704067200);
        let ts2 = parse_from_line_timestamp(b"From - Mon Jan  1 00:00:00 2024\n");
        assert_eq!(ts2, 1704067200);
    }
}
