use anyhow::Result;
use chrono::{NaiveDate, TimeZone, Utc};
use rusqlite::types::Value;

use crate::index::{MailIndex, MessageSummary, SortOrder, ThreadSummary, row_to_message_summary};

#[derive(Debug, Default)]
pub struct ParsedQuery {
    pub fts_positive: Vec<String>,
    pub fts_negative: Vec<String>,
    pub from_inc: Vec<String>,
    pub from_exc: Vec<String>,
    pub to_inc: Vec<String>,
    pub to_exc: Vec<String>,
    pub subject_inc: Vec<String>,
    pub subject_exc: Vec<String>,
    pub label_inc: Vec<String>,
    pub label_exc: Vec<String>,
    pub filename_inc: Vec<String>,
    pub has_attachment: Option<bool>,
    pub after_ts: Option<i64>,
    pub before_ts: Option<i64>,
}

impl ParsedQuery {
    pub fn is_empty(&self) -> bool {
        self.fts_positive.is_empty()
            && self.fts_negative.is_empty()
            && self.from_inc.is_empty()
            && self.from_exc.is_empty()
            && self.to_inc.is_empty()
            && self.to_exc.is_empty()
            && self.subject_inc.is_empty()
            && self.subject_exc.is_empty()
            && self.label_inc.is_empty()
            && self.label_exc.is_empty()
            && self.filename_inc.is_empty()
            && self.has_attachment.is_none()
            && self.after_ts.is_none()
            && self.before_ts.is_none()
    }
}

/// Parses a Gmail-style search query into structured filters and FTS5 full-text terms.
///
/// Supported filters:
/// - `from:alice`, `-from:noreply`
/// - `to:bob`, `-to:list`
/// - `subject:invoice` / `subj:"quarterly report"`
/// - `label:sent`, `-label:trash`
/// - `has:attachment`, `-has:attachment`
/// - `file:pdf` / `filename:report`
/// - `after:2023-01-01`, `before:2024-12-31` (also `YYYY` or `YYYY-MM`)
/// - Free words, `"exact phrases"`, prefix `word*`, and `-excluded`
pub fn parse_query(input: &str) -> ParsedQuery {
    let mut pq = ParsedQuery::default();
    let tokens = tokenize_query(input);

    for raw_tok in tokens {
        if raw_tok.is_empty() {
            continue;
        }
        let (negated, tok) = if let Some(rest) = raw_tok.strip_prefix('-') {
            if rest.is_empty() {
                continue;
            }
            (true, rest)
        } else {
            (false, raw_tok.as_str())
        };

        // Check for key:value filter (only if key is alphabetic before ':')
        if let Some(colon) = tok.find(':') {
            let key = &tok[..colon];
            let val = strip_wrapping_quotes(&tok[colon + 1..]).trim();
            if !val.is_empty() && key.chars().all(|c| c.is_ascii_alphabetic()) {
                match key.to_ascii_lowercase().as_str() {
                    "from" => {
                        if negated {
                            pq.from_exc.push(val.to_lowercase());
                        } else {
                            pq.from_inc.push(val.to_lowercase());
                        }
                        continue;
                    }
                    "to" | "cc" => {
                        if negated {
                            pq.to_exc.push(val.to_lowercase());
                        } else {
                            pq.to_inc.push(val.to_lowercase());
                        }
                        continue;
                    }
                    "subject" | "subj" => {
                        if negated {
                            pq.subject_exc.push(val.to_lowercase());
                        } else {
                            pq.subject_inc.push(val.to_lowercase());
                        }
                        continue;
                    }
                    "label" | "in" => {
                        if negated {
                            pq.label_exc.push(val.to_lowercase());
                        } else {
                            pq.label_inc.push(val.to_lowercase());
                        }
                        continue;
                    }
                    "file" | "filename" | "attachment" => {
                        pq.filename_inc.push(val.to_lowercase());
                        continue;
                    }
                    "has" => {
                        if val.eq_ignore_ascii_case("attachment")
                            || val.eq_ignore_ascii_case("attachments")
                        {
                            pq.has_attachment = Some(!negated);
                            continue;
                        }
                    }
                    "after" | "since" => {
                        if let Some(ts) = parse_date_bound(val, false) {
                            pq.after_ts = Some(ts);
                            continue;
                        }
                    }
                    "before" | "until" => {
                        if let Some(ts) = parse_date_bound(val, true) {
                            pq.before_ts = Some(ts);
                            continue;
                        }
                    }
                    _ => {}
                }
            }
        }

        let cleaned = strip_wrapping_quotes(tok).trim();
        if cleaned.is_empty() {
            continue;
        }
        if negated {
            pq.fts_negative.push(cleaned.to_string());
        } else {
            pq.fts_positive.push(cleaned.to_string());
        }
    }

    pq
}

fn tokenize_query(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let chars = input.chars();

    for ch in chars {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn strip_wrapping_quotes(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(s)
}

fn parse_date_bound(s: &str, end_of_period: bool) -> Option<i64> {
    let normalized = s.replace('/', "-");
    // YYYY-MM-DD
    if let Ok(d) = NaiveDate::parse_from_str(&normalized, "%Y-%m-%d") {
        let dt = if end_of_period {
            d.and_hms_opt(23, 59, 59)?
        } else {
            d.and_hms_opt(0, 0, 0)?
        };
        return Some(Utc.from_utc_datetime(&dt).timestamp());
    }
    // YYYY-MM
    let parts: Vec<&str> = normalized.split('-').collect();
    if parts.len() == 2 {
        let y: i32 = parts[0].parse().ok()?;
        let m: u32 = parts[1].parse().ok()?;
        let d = if end_of_period {
            last_day_of_month(y, m)?
        } else {
            NaiveDate::from_ymd_opt(y, m, 1)?
        };
        let dt = if end_of_period {
            d.and_hms_opt(23, 59, 59)?
        } else {
            d.and_hms_opt(0, 0, 0)?
        };
        return Some(Utc.from_utc_datetime(&dt).timestamp());
    }
    // YYYY
    if parts.len() == 1 && parts[0].len() == 4 {
        let y: i32 = parts[0].parse().ok()?;
        let d = if end_of_period {
            NaiveDate::from_ymd_opt(y, 12, 31)?
        } else {
            NaiveDate::from_ymd_opt(y, 1, 1)?
        };
        let dt = if end_of_period {
            d.and_hms_opt(23, 59, 59)?
        } else {
            d.and_hms_opt(0, 0, 0)?
        };
        return Some(Utc.from_utc_datetime(&dt).timestamp());
    }
    None
}

fn last_day_of_month(year: i32, month: u32) -> Option<NaiveDate> {
    let (next_y, next_m) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_y, next_m, 1)?.pred_opt()
}

/// Safely quotes a term for SQLite FTS5, preserving trailing `*` prefix wildcard.
fn format_fts5_term(term: &str) -> Option<String> {
    let trimmed = term.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (core, wildcard) = match trimmed.strip_suffix('*') {
        Some(c) if !c.is_empty() => (c, true),
        _ => (trimmed, false),
    };
    let escaped = core.replace('"', "\"\"");
    if wildcard {
        Some(format!("\"{}\"*", escaped))
    } else {
        Some(format!("\"{}\"", escaped))
    }
}

struct SqlFilter {
    use_fts: bool,
    where_clause: String,
    params: Vec<Value>,
}

fn build_sql_filter(pq: &ParsedQuery) -> SqlFilter {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();
    let mut use_fts = false;

    // FTS5 positive terms (and optional FTS5 NOT when positive terms exist)
    let pos_terms: Vec<String> = pq
        .fts_positive
        .iter()
        .filter_map(|t| format_fts5_term(t))
        .collect();
    let neg_terms: Vec<String> = pq
        .fts_negative
        .iter()
        .filter_map(|t| format_fts5_term(t))
        .collect();

    if !pos_terms.is_empty() {
        use_fts = true;
        let mut expr = pos_terms.join(" AND ");
        for neg in &neg_terms {
            expr.push_str(" NOT ");
            expr.push_str(neg);
        }
        clauses.push("messages_fts MATCH ?".to_string());
        params.push(Value::Text(expr));
    } else if !neg_terms.is_empty() {
        // Standalone negated terms without positive terms: exclude matching rowids
        for neg in &neg_terms {
            clauses.push(
                "m.id NOT IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?)"
                    .to_string(),
            );
            params.push(Value::Text(neg.clone()));
        }
    }

    for v in &pq.from_inc {
        clauses.push("(INSTR(LOWER(m.from_display), ?) > 0 OR INSTR(m.from_addr, ?) > 0)".into());
        params.push(Value::Text(v.clone()));
        params.push(Value::Text(v.clone()));
    }
    for v in &pq.from_exc {
        clauses.push("(INSTR(LOWER(m.from_display), ?) = 0 AND INSTR(m.from_addr, ?) = 0)".into());
        params.push(Value::Text(v.clone()));
        params.push(Value::Text(v.clone()));
    }
    for v in &pq.to_inc {
        clauses.push(
            "(INSTR(LOWER(m.to_display), ?) > 0 OR INSTR(LOWER(m.cc_display), ?) > 0)".into(),
        );
        params.push(Value::Text(v.clone()));
        params.push(Value::Text(v.clone()));
    }
    for v in &pq.to_exc {
        clauses.push(
            "(INSTR(LOWER(m.to_display), ?) = 0 AND INSTR(LOWER(m.cc_display), ?) = 0)".into(),
        );
        params.push(Value::Text(v.clone()));
        params.push(Value::Text(v.clone()));
    }
    for v in &pq.subject_inc {
        clauses.push("INSTR(LOWER(m.subject), ?) > 0".into());
        params.push(Value::Text(v.clone()));
    }
    for v in &pq.subject_exc {
        clauses.push("INSTR(LOWER(m.subject), ?) = 0".into());
        params.push(Value::Text(v.clone()));
    }
    for v in &pq.label_inc {
        clauses.push("INSTR(LOWER(m.labels), ?) > 0".into());
        params.push(Value::Text(v.clone()));
    }
    for v in &pq.label_exc {
        clauses.push("INSTR(LOWER(m.labels), ?) = 0".into());
        params.push(Value::Text(v.clone()));
    }
    for v in &pq.filename_inc {
        clauses.push("INSTR(LOWER(m.attachment_names), ?) > 0".into());
        params.push(Value::Text(v.clone()));
    }
    if let Some(has_att) = pq.has_attachment {
        if has_att {
            clauses.push("m.attachment_count > 0".into());
        } else {
            clauses.push("m.attachment_count = 0".into());
        }
    }
    if let Some(after) = pq.after_ts {
        clauses.push("m.date_ts >= ?".into());
        params.push(Value::Integer(after));
    }
    if let Some(before) = pq.before_ts {
        clauses.push("m.date_ts <= ?".into());
        params.push(Value::Integer(before));
    }

    let where_clause = if clauses.is_empty() {
        "1=1".to_string()
    } else {
        clauses.join(" AND ")
    };

    SqlFilter {
        use_fts,
        where_clause,
        params,
    }
}

/// Queries threads matching `query`, returning `(page_of_threads, total_matching_threads)`.
pub fn query_threads(
    index: &MailIndex,
    query: &str,
    sort: SortOrder,
    limit: usize,
    offset: usize,
) -> Result<(Vec<ThreadSummary>, usize)> {
    let conn = index.connection();
    let dir = match sort {
        SortOrder::NewestFirst => "DESC",
        SortOrder::OldestFirst => "ASC",
    };

    let pq = parse_query(query);
    if pq.is_empty() {
        // Fast path: directly read materialized `threads` table
        let total = index.stats.thread_count as usize;
        let sql = format!(
            "SELECT thread_id, subject, participants, labels, message_count,
                    attachment_count, latest_date_ts, latest_date_str, snippet
             FROM threads
             ORDER BY latest_date_ts {dir}, thread_id {dir}
             LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([limit as i64, offset as i64], |r| {
                Ok(ThreadSummary {
                    thread_id: r.get(0)?,
                    subject: r.get(1)?,
                    participants: r.get(2)?,
                    labels: r.get(3)?,
                    message_count: r.get(4)?,
                    matched_count: None,
                    attachment_count: r.get(5)?,
                    latest_date_ts: r.get(6)?,
                    latest_date_str: r.get(7)?,
                    snippet: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        return Ok((rows, total));
    }

    let filter = build_sql_filter(&pq);
    let from_clause = if filter.use_fts {
        "FROM messages_fts JOIN messages m ON m.id = messages_fts.rowid"
    } else {
        "FROM messages m"
    };

    // Total distinct matching threads
    let count_sql = format!(
        "SELECT COUNT(DISTINCT m.thread_id) {from_clause} WHERE {}",
        filter.where_clause
    );
    let total: usize = conn.query_row(
        &count_sql,
        rusqlite::params_from_iter(filter.params.iter()),
        |r| r.get::<_, i64>(0),
    )? as usize;

    if total == 0 {
        return Ok((Vec::new(), 0));
    }

    let data_sql = format!(
        "SELECT t.thread_id, t.subject, t.participants, t.labels, t.message_count,
                COUNT(m.id) AS matched_count, t.attachment_count,
                t.latest_date_ts, t.latest_date_str, t.snippet
         {from_clause}
         JOIN threads t ON t.thread_id = m.thread_id
         WHERE {}
         GROUP BY t.thread_id
         ORDER BY t.latest_date_ts {dir}, t.thread_id {dir}
         LIMIT ? OFFSET ?",
        filter.where_clause
    );

    let mut page_params = filter.params;
    page_params.push(Value::Integer(limit as i64));
    page_params.push(Value::Integer(offset as i64));

    let mut stmt = conn.prepare(&data_sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(page_params.iter()), |r| {
            Ok(ThreadSummary {
                thread_id: r.get(0)?,
                subject: r.get(1)?,
                participants: r.get(2)?,
                labels: r.get(3)?,
                message_count: r.get(4)?,
                matched_count: Some(r.get(5)?),
                attachment_count: r.get(6)?,
                latest_date_ts: r.get(7)?,
                latest_date_str: r.get(8)?,
                snippet: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok((rows, total))
}

/// Queries flat individual messages matching `query`, returning `(page_of_messages, total_matching)`.
pub fn query_messages(
    index: &MailIndex,
    query: &str,
    sort: SortOrder,
    limit: usize,
    offset: usize,
) -> Result<(Vec<MessageSummary>, usize)> {
    let conn = index.connection();
    let dir = match sort {
        SortOrder::NewestFirst => "DESC",
        SortOrder::OldestFirst => "ASC",
    };

    let pq = parse_query(query);
    if pq.is_empty() {
        let total = index.stats.message_count as usize;
        let sql = format!(
            "SELECT id, thread_id, offset, length, from_display, from_addr, to_display,
                    subject, labels, date_ts, date_str, attachment_count, attachment_names, snippet
             FROM messages
             ORDER BY date_ts {dir}, id {dir}
             LIMIT ?1 OFFSET ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([limit as i64, offset as i64], row_to_message_summary)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        return Ok((rows, total));
    }

    let filter = build_sql_filter(&pq);
    let from_clause = if filter.use_fts {
        "FROM messages_fts JOIN messages m ON m.id = messages_fts.rowid"
    } else {
        "FROM messages m"
    };

    let count_sql = format!(
        "SELECT COUNT(*) {from_clause} WHERE {}",
        filter.where_clause
    );
    let total: usize = conn.query_row(
        &count_sql,
        rusqlite::params_from_iter(filter.params.iter()),
        |r| r.get::<_, i64>(0),
    )? as usize;

    if total == 0 {
        return Ok((Vec::new(), 0));
    }

    let data_sql = format!(
        "SELECT m.id, m.thread_id, m.offset, m.length, m.from_display, m.from_addr, m.to_display,
                m.subject, m.labels, m.date_ts, m.date_str, m.attachment_count,
                m.attachment_names, m.snippet
         {from_clause}
         WHERE {}
         ORDER BY m.date_ts {dir}, m.id {dir}
         LIMIT ? OFFSET ?",
        filter.where_clause
    );

    let mut page_params = filter.params;
    page_params.push(Value::Integer(limit as i64));
    page_params.push(Value::Integer(offset as i64));

    let mut stmt = conn.prepare(&data_sql)?;
    let rows = stmt
        .query_map(
            rusqlite::params_from_iter(page_params.iter()),
            row_to_message_summary,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    Ok((rows, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_complex_gmail_query() {
        let pq = parse_query(
            r#"from:alice@example.com -label:trash has:attachment after:2024-01-01 "quarterly report" invoice*"#,
        );
        assert_eq!(pq.from_inc, vec!["alice@example.com"]);
        assert_eq!(pq.label_exc, vec!["trash"]);
        assert_eq!(pq.has_attachment, Some(true));
        assert!(pq.after_ts.is_some());
        assert_eq!(pq.fts_positive, vec!["quarterly report", "invoice*"]);
    }

    #[test]
    fn formats_fts5_terms_safely() {
        assert_eq!(
            format_fts5_term("alice@example.com").as_deref(),
            Some("\"alice@example.com\"")
        );
        assert_eq!(format_fts5_term("invoic*").as_deref(), Some("\"invoic\"*"));
    }
}
