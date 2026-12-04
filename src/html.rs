/// Fast, allocation-conscious HTML-to-plain-text converter for email indexing and TUI viewing.
/// Strips `<script>`, `<style>`, `<head>`, converts block elements and `<br>` to newlines,
/// decodes common HTML entities, and collapses excessive blank lines.
pub fn html_to_text(html: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(html.len().min(max_len).min(8192));
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    let mut skip_depth: usize = 0;
    let mut skip_tag: Option<&'static str> = None;
    let mut last_was_space = true;
    let mut consecutive_newlines: u8 = 2; // prevent leading newlines

    while i < len && out.len() < max_len {
        let b = bytes[i];

        if b == b'<' {
            // Check for HTML comment <!-- ... -->
            if i + 4 <= len && &bytes[i..i + 4] == b"<!--" {
                if let Some(end_rel) = find_subslice(&bytes[i + 4..], b"-->") {
                    i = i + 4 + end_rel + 3;
                    continue;
                } else {
                    break;
                }
            }

            // Find end of tag '>'
            let tag_start = i + 1;
            let mut j = tag_start;
            let mut in_quote: u8 = 0;
            while j < len {
                let c = bytes[j];
                if in_quote != 0 {
                    if c == in_quote {
                        in_quote = 0;
                    }
                } else if c == b'"' || c == b'\'' {
                    in_quote = c;
                } else if c == b'>' {
                    break;
                }
                j += 1;
            }

            let tag_content = &bytes[tag_start..j.min(len)];
            i = if j < len { j + 1 } else { len };

            // Parse tag name
            let mut t = 0;
            while t < tag_content.len() && tag_content[t].is_ascii_whitespace() {
                t += 1;
            }
            let is_closing = t < tag_content.len() && tag_content[t] == b'/';
            if is_closing {
                t += 1;
                while t < tag_content.len() && tag_content[t].is_ascii_whitespace() {
                    t += 1;
                }
            }
            let name_start = t;
            while t < tag_content.len()
                && !tag_content[t].is_ascii_whitespace()
                && tag_content[t] != b'/'
            {
                t += 1;
            }
            let tag_name = &tag_content[name_start..t];

            if let Some(sk) = skip_tag {
                if is_closing && tag_name.eq_ignore_ascii_case(sk.as_bytes()) {
                    skip_depth = skip_depth.saturating_sub(1);
                    if skip_depth == 0 {
                        skip_tag = None;
                    }
                } else if !is_closing && tag_name.eq_ignore_ascii_case(sk.as_bytes()) {
                    skip_depth += 1;
                }
                continue;
            }

            if !is_closing {
                if tag_name.eq_ignore_ascii_case(b"script") {
                    skip_tag = Some("script");
                    skip_depth = 1;
                    continue;
                } else if tag_name.eq_ignore_ascii_case(b"style") {
                    skip_tag = Some("style");
                    skip_depth = 1;
                    continue;
                } else if tag_name.eq_ignore_ascii_case(b"head") {
                    skip_tag = Some("head");
                    skip_depth = 1;
                    continue;
                }
            }

            if is_block_or_break_tag(tag_name) {
                if consecutive_newlines < 2 {
                    if out.ends_with(' ') {
                        out.pop();
                    }
                    out.push('\n');
                    consecutive_newlines += 1;
                    last_was_space = true;
                }
                if !is_closing && tag_name.eq_ignore_ascii_case(b"li") {
                    out.push_str("• ");
                    last_was_space = true;
                    consecutive_newlines = 0;
                }
            } else if tag_name.eq_ignore_ascii_case(b"td") || tag_name.eq_ignore_ascii_case(b"th")
            {
                if !last_was_space {
                    out.push(' ');
                    last_was_space = true;
                }
            }
            continue;
        }

        if skip_tag.is_some() {
            i += 1;
            continue;
        }

        if b == b'&' {
            if let Some((decoded, consumed)) = decode_entity(&bytes[i..]) {
                push_char(
                    &mut out,
                    decoded,
                    &mut last_was_space,
                    &mut consecutive_newlines,
                );
                i += consumed;
                continue;
            }
        }

        // Decode next UTF-8 char
        let ch = html[i..].chars().next().unwrap();
        i += ch.len_utf8();
        push_char(&mut out, ch, &mut last_was_space, &mut consecutive_newlines);
    }

    out.trim().to_string()
}

fn push_char(out: &mut String, ch: char, last_was_space: &mut bool, consecutive_newlines: &mut u8) {
    if ch == '\r' || ch == '\n' || ch == '\t' || ch == ' ' || ch == '\u{00A0}' {
        if !*last_was_space {
            out.push(' ');
            *last_was_space = true;
        }
    } else if !ch.is_control() {
        out.push(ch);
        *last_was_space = false;
        *consecutive_newlines = 0;
    }
}

fn is_block_or_break_tag(name: &[u8]) -> bool {
    const BLOCK_TAGS: &[&[u8]] = &[
        b"br",
        b"p",
        b"div",
        b"tr",
        b"li",
        b"h1",
        b"h2",
        b"h3",
        b"h4",
        b"h5",
        b"h6",
        b"blockquote",
        b"pre",
        b"hr",
        b"section",
        b"article",
        b"header",
        b"footer",
        b"table",
    ];
    BLOCK_TAGS.iter().any(|t| name.eq_ignore_ascii_case(t))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn decode_entity(slice: &[u8]) -> Option<(char, usize)> {
    // Look for ';' within next 12 bytes
    let max_scan = slice.len().min(12);
    let semi = slice[1..max_scan].iter().position(|&c| c == b';')? + 1;
    let entity = &slice[1..semi];
    let consumed = semi + 1;

    if entity.starts_with(b"#x") || entity.starts_with(b"#X") {
        let hex = std::str::from_utf8(&entity[2..]).ok()?;
        let code = u32::from_str_radix(hex, 16).ok()?;
        return char::from_u32(code).map(|c| (c, consumed));
    }
    if entity.starts_with(b"#") {
        let dec = std::str::from_utf8(&entity[1..]).ok()?;
        let code = dec.parse::<u32>().ok()?;
        return char::from_u32(code).map(|c| (c, consumed));
    }

    let ch = match entity {
        b"nbsp" => ' ',
        b"amp" => '&',
        b"lt" => '<',
        b"gt" => '>',
        b"quot" => '"',
        b"apos" => '\'',
        b"mdash" => '—',
        b"ndash" => '–',
        b"hellip" => '…',
        b"lsquo" | b"rsquo" => '\'',
        b"ldquo" | b"rdquo" => '"',
        b"copy" => '©',
        b"bull" => '•',
        _ => return None,
    };
    Some((ch, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_tags_scripts_and_decodes_entities() {
        let html = "<html><head><style>body{color:red}</style></head><body><p>Hello &amp; welcome!</p><script>alert(1)</script><div>Line&nbsp;2<br>Line &#65;</div></body></html>";
        let text = html_to_text(html, 4096);
        assert!(text.contains("Hello & welcome!"));
        assert!(text.contains("Line 2"));
        assert!(text.contains("Line A"));
        assert!(!text.contains("alert"));
        assert!(!text.contains("color:red"));
    }
}
