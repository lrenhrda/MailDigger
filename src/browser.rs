use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use mail_parser::{Address, HeaderValue, MessageParser, MimeHeaders};

use crate::mbox::{format_timestamp_full, read_message_raw};

#[derive(Debug, Clone)]
pub struct BrowserPreviewResult {
    pub path: PathBuf,
    pub used_html: bool,
}

/// Renders an RFC 5322 email (at `offset`, `length` in `mbox_file`) into a self-contained,
/// script-sandboxed HTML file with inline `cid:` images resolved as `data:` URIs, then opens it
/// in the system default web browser.
pub fn open_message_in_browser(
    mbox_file: &mut File,
    msg_id: i64,
    offset: u64,
    length: u64,
) -> Result<BrowserPreviewResult> {
    let raw = read_message_raw(mbox_file, offset, length)?;
    let (html_doc, used_html) = build_browser_html(&raw);

    let dir = preview_temp_dir()?;
    let out_path = dir.join(format!("maildigger_msg_{msg_id}.html"));
    write_private_file(&out_path, html_doc.as_bytes())?;

    launch_browser(&out_path)?;

    Ok(BrowserPreviewResult {
        path: out_path,
        used_html,
    })
}

/// Builds a self-contained HTML document for viewing an email safely in a browser.
/// - Preserves original HTML emails inside a script-disabled `<iframe>` (`sandbox` without `allow-scripts`).
/// - Resolves inline `cid:` images to embedded `data:` URIs.
/// - Falls back to cleanly formatted plain text when no HTML part exists.
pub fn build_browser_html(raw: &[u8]) -> (String, bool) {
    let parser = MessageParser::default();
    let Some(parsed) = parser.parse(raw) else {
        let fallback = String::from_utf8_lossy(raw);
        let doc = render_wrapper(
            "(unparseable message)",
            "(unknown)",
            "",
            "",
            "",
            "",
            &[],
            false,
            &format!("<pre class=\"plain\">{}</pre>", escape_html(&fallback)),
        );
        return (doc, false);
    };

    let subject = parsed
        .subject()
        .map(clean_single_line)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(no subject)".to_string());
    let from = format_address_list(parsed.from());
    let to = format_address_list(parsed.to());
    let cc = format_address_list(parsed.cc());
    let date = parsed
        .date()
        .map(|d| format_timestamp_full(d.to_timestamp()))
        .unwrap_or_default();
    let labels = parsed
        .header("X-Gmail-Labels")
        .and_then(header_to_string)
        .unwrap_or_default();

    let mut attachments: Vec<String> = Vec::new();
    for part in parsed.attachments() {
        let name = part
            .attachment_name()
            .map(clean_single_line)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(unnamed attachment)".to_string());
        let size = format_size(part.contents().len());
        attachments.push(format!("{name} ({size})"));
    }

    // Collect Content-ID parts for inline `cid:` image substitution
    let mut cid_map: HashMap<String, String> = HashMap::new();
    for part in &parsed.parts {
        if let Some(cid) = part.content_id() {
            let key = cid
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .trim()
                .to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            let mime = part
                .content_type()
                .map(|ct| match ct.subtype() {
                    Some(sub) => format!("{}/{}", ct.ctype(), sub),
                    None => ct.ctype().to_string(),
                })
                .unwrap_or_else(|| "application/octet-stream".to_string());
            let encoded = base64_encode(part.contents());
            cid_map.insert(key, format!("data:{mime};base64,{encoded}"));
        }
    }

    // Prefer genuine `text/html` body parts if present
    // (`mail_parser::Message::html_bodies()` may also yield plain-text fallbacks, so check MIME type explicitly)
    let mut html_parts = String::new();
    for part in parsed.html_bodies() {
        let is_html = part.content_type().is_some_and(|ct| {
            ct.ctype().eq_ignore_ascii_case("text")
                && ct
                    .subtype()
                    .is_some_and(|sub| sub.eq_ignore_ascii_case("html"))
        });
        if !is_html {
            continue;
        }
        if let Some(s) = part.text_contents() {
            if !html_parts.is_empty() {
                html_parts.push_str("\n<hr/>\n");
            }
            html_parts.push_str(s);
        }
    }

    if !html_parts.trim().is_empty() {
        let resolved = replace_cid_references(&html_parts, &cid_map);
        let iframe_doc = inject_base_target_blank(&resolved);
        let doc = render_wrapper(
            &subject,
            &from,
            &to,
            &cc,
            &date,
            &labels,
            &attachments,
            true,
            &iframe_doc,
        );
        return (doc, true);
    }

    // Fallback to plain text body
    let mut text_parts = String::new();
    for part in parsed.text_bodies() {
        if let Some(s) = part.text_contents() {
            if !text_parts.is_empty() {
                text_parts.push_str("\n\n");
            }
            text_parts.push_str(s);
        }
    }
    let inner_plain = if text_parts.trim().is_empty() {
        "<p style=\"color:#6b7280;font-style:italic;\">(empty message body)</p>".to_string()
    } else {
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><style>\
             body{{margin:20px;font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;\
             font-size:14px;line-height:1.55;color:#111827;white-space:pre-wrap;word-wrap:break-word;}}\
             </style></head><body>{}</body></html>",
            escape_html(&text_parts)
        )
    };

    let doc = render_wrapper(
        &subject,
        &from,
        &to,
        &cc,
        &date,
        &labels,
        &attachments,
        false,
        &inner_plain,
    );
    (doc, false)
}

#[allow(clippy::too_many_arguments)]
fn render_wrapper(
    subject: &str,
    from: &str,
    to: &str,
    cc: &str,
    date: &str,
    labels: &str,
    attachments: &[String],
    is_html: bool,
    inner_doc: &str,
) -> String {
    let mut meta_rows = String::new();
    push_meta_row(&mut meta_rows, "From", from);
    if !to.is_empty() {
        push_meta_row(&mut meta_rows, "To", to);
    }
    if !cc.is_empty() {
        push_meta_row(&mut meta_rows, "Cc", cc);
    }
    if !date.is_empty() {
        push_meta_row(&mut meta_rows, "Date", date);
    }
    if !labels.is_empty() {
        push_meta_row(&mut meta_rows, "Labels", labels);
    }
    if !attachments.is_empty() {
        push_meta_row(&mut meta_rows, "Attachments", &attachments.join(", "));
    }

    let badge = if is_html { "HTML" } else { "Plain Text" };
    let escaped_srcdoc = escape_html_attr(inner_doc);

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} — MailDigger</title>
<style>
  * {{ box-sizing: border-box; }}
  html, body {{
    margin: 0;
    padding: 0;
    height: 100%;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
    background: #f3f4f6;
    color: #111827;
  }}
  .page {{
    display: flex;
    flex-direction: column;
    height: 100vh;
  }}
  .header {{
    background: #ffffff;
    border-bottom: 1px solid #d1d5db;
    padding: 14px 20px;
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.04);
  }}
  .title-row {{
    display: flex;
    align-items: center;
    gap: 10px;
    margin-bottom: 8px;
  }}
  .subject {{
    margin: 0;
    font-size: 18px;
    font-weight: 600;
    color: #111827;
    word-break: break-word;
  }}
  .badge {{
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    padding: 2px 7px;
    border-radius: 999px;
    background: #e0f2fe;
    color: #0369a1;
    white-space: nowrap;
  }}
  .meta {{
    display: grid;
    grid-template-columns: auto 1fr;
    gap: 3px 12px;
    font-size: 13px;
    line-height: 1.4;
  }}
  .meta-key {{
    color: #6b7280;
    font-weight: 600;
  }}
  .meta-val {{
    color: #1f2937;
    word-break: break-word;
  }}
  .frame-wrap {{
    flex: 1 1 auto;
    min-height: 0;
    padding: 14px;
    display: flex;
  }}
  iframe {{
    width: 100%;
    height: 100%;
    border: 1px solid #d1d5db;
    border-radius: 6px;
    background: #ffffff;
  }}
</style>
</head>
<body>
  <div class="page">
    <div class="header">
      <div class="title-row">
        <h1 class="subject">{title}</h1>
        <span class="badge">{badge}</span>
      </div>
      <div class="meta">
        {meta_rows}
      </div>
    </div>
    <div class="frame-wrap">
      <iframe
        sandbox="allow-popups allow-popups-to-escape-sandbox"
        referrerpolicy="no-referrer"
        srcdoc="{escaped_srcdoc}">
      </iframe>
    </div>
  </div>
</body>
</html>
"#,
        title = escape_html(subject),
        badge = badge,
        meta_rows = meta_rows,
        escaped_srcdoc = escaped_srcdoc
    )
}

fn push_meta_row(out: &mut String, key: &str, val: &str) {
    out.push_str("<div class=\"meta-key\">");
    out.push_str(key);
    out.push_str(":</div><div class=\"meta-val\">");
    out.push_str(&escape_html(val));
    out.push_str("</div>\n");
}

/// Replaces `cid:<content-id>` references in HTML with inline `data:` URIs.
fn replace_cid_references(html: &str, cid_map: &HashMap<String, String>) -> String {
    if cid_map.is_empty() {
        return html.to_string();
    }
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        if i + 4 <= len && bytes[i..i + 4].eq_ignore_ascii_case(b"cid:") {
            let start = i + 4;
            let mut end = start;
            while end < len
                && !matches!(
                    bytes[end],
                    b'"' | b'\'' | b' ' | b'\t' | b'\r' | b'\n' | b'>' | b')'
                )
            {
                end += 1;
            }
            let raw_id = &html[start..end];
            let key = raw_id
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_ascii_lowercase();
            if let Some(data_uri) = cid_map.get(&key) {
                out.push_str(data_uri);
                i = end;
                continue;
            }
        }
        let ch = html[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Injects `<base target="_blank">` into an HTML email document so clicked links open in new tabs.
fn inject_base_target_blank(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(head_pos) = lower.find("<head") {
        if let Some(close_rel) = lower[head_pos..].find('>') {
            let insert_at = head_pos + close_rel + 1;
            let mut out = String::with_capacity(html.len() + 32);
            out.push_str(&html[..insert_at]);
            out.push_str("<base target=\"_blank\">");
            out.push_str(&html[insert_at..]);
            return out;
        }
    }
    format!("<base target=\"_blank\">{html}")
}

fn preview_temp_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join("maildigger-preview");
    fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create preview dir {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

fn write_private_file(path: &Path, data: &[u8]) -> Result<()> {
    let mut file = File::create(path)
        .with_context(|| format!("Failed to create preview file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    file.write_all(data)?;
    file.flush()?;
    Ok(())
}

fn launch_browser(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to launch browser via `open`")?;
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to launch browser via `cmd /C start`")?;
        return Ok(());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // Try `xdg-open` first, then `gio open` as a fallback.
        if Command::new("xdg-open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
        {
            return Ok(());
        }
        Command::new("gio")
            .arg("open")
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to launch browser (tried `xdg-open` and `gio open`)")?;
        Ok(())
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_html_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 32);
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut chunks = input.chunks_exact(3);
    for c in &mut chunks {
        let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | (c[2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
    }
    let rem = chunks.remainder();
    match rem.len() {
        1 => {
            let n = (rem[0] as u32) << 16;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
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

fn clean_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn format_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64_correctly() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"Hello!"), "SGVsbG8h");
    }

    #[test]
    fn resolves_cid_images_and_sandboxes_html() {
        let raw = concat!(
            "From: Sender <s@example.com>\n",
            "To: Receiver <r@example.com>\n",
            "Subject: Inline Image Test\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/related; boundary=\"REL\"\n",
            "\n",
            "--REL\n",
            "Content-Type: text/html; charset=utf-8\n",
            "\n",
            "<html><head></head><body><p>Hi</p><img src=\"cid:logo123@example.com\"></body></html>\n",
            "--REL\n",
            "Content-Type: image/png\n",
            "Content-ID: <logo123@example.com>\n",
            "Content-Transfer-Encoding: base64\n",
            "\n",
            "iVBORw0KGgo=\n",
            "--REL--\n"
        );
        let (doc, used_html) = build_browser_html(raw.as_bytes());
        assert!(used_html);
        assert!(doc.contains("sandbox=\"allow-popups allow-popups-to-escape-sandbox\""));
        assert!(doc.contains("data:image/png;base64,iVBORw0KGgo="));
        assert!(doc.contains("Inline Image Test"));
    }

    #[test]
    fn renders_plain_text_fallback_cleanly() {
        let raw = concat!(
            "From: Alice <a@example.com>\n",
            "Subject: Plain Only\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Hello <world> & friends!\n"
        );
        let (doc, used_html) = build_browser_html(raw.as_bytes());
        assert!(!used_html);
        assert!(doc.contains("Plain Text"));
        assert!(doc.contains("&amp;lt;world&amp;gt;"));
    }
}
