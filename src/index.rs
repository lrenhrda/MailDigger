use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::thread;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use crossbeam_channel::bounded;
use rusqlite::{Connection, OptionalExtension, params};

use crate::mbox::{ParsedEmail, RawMboxMessage, parse_for_index, scan_mbox_streaming};

const SCHEMA_VERSION: &str = "1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IndexPhase {
    Scanning = 0,
    Threading = 1,
    Finalizing = 2,
    Done = 3,
}

impl IndexPhase {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Scanning,
            1 => Self::Threading,
            2 => Self::Finalizing,
            _ => Self::Done,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Scanning => "Scanning & indexing emails (headers + full-text body)",
            Self::Threading => "Reconstructing conversation threads",
            Self::Finalizing => "Building indexes & finalizing database",
            Self::Done => "Ready",
        }
    }
}

pub struct IndexProgress {
    pub total_bytes: u64,
    pub bytes_read: Arc<AtomicU64>,
    pub messages_indexed: Arc<AtomicU64>,
    pub phase: Arc<AtomicU8>,
}

impl IndexProgress {
    pub fn new(total_bytes: u64) -> Self {
        Self {
            total_bytes,
            bytes_read: Arc::new(AtomicU64::new(0)),
            messages_indexed: Arc::new(AtomicU64::new(0)),
            phase: Arc::new(AtomicU8::new(IndexPhase::Scanning as u8)),
        }
    }

    pub fn phase(&self) -> IndexPhase {
        IndexPhase::from_u8(self.phase.load(Ordering::Relaxed))
    }

    pub fn bytes_read(&self) -> u64 {
        self.bytes_read.load(Ordering::Relaxed)
    }

    pub fn messages_indexed(&self) -> u64 {
        self.messages_indexed.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Clone)]
pub struct IndexStats {
    pub message_count: u64,
    pub thread_count: u64,
    pub mbox_size: u64,
}

#[derive(Debug, Clone)]
pub struct ThreadSummary {
    pub thread_id: i64,
    pub subject: String,
    pub participants: String,
    pub labels: String,
    pub message_count: i64,
    pub matched_count: Option<i64>,
    pub attachment_count: i64,
    pub latest_date_ts: i64,
    pub latest_date_str: String,
    pub snippet: String,
}

#[derive(Debug, Clone)]
pub struct MessageSummary {
    pub id: i64,
    pub thread_id: i64,
    pub offset: u64,
    pub length: u64,
    pub from_display: String,
    pub from_addr: String,
    pub to_display: String,
    pub subject: String,
    pub labels: String,
    pub date_ts: i64,
    pub date_str: String,
    pub attachment_count: i64,
    pub attachment_names: String,
    pub snippet: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
    NewestFirst,
    OldestFirst,
}

impl SortOrder {
    pub fn toggle(self) -> Self {
        match self {
            Self::NewestFirst => Self::OldestFirst,
            Self::OldestFirst => Self::NewestFirst,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NewestFirst => "Newest",
            Self::OldestFirst => "Oldest",
        }
    }
}

/// Computes the default sidecar index path next to the `.mbox` file.
pub fn default_index_path(mbox_path: &Path) -> PathBuf {
    let mut os = mbox_path.as_os_str().to_os_string();
    os.push(".maildigger.db");
    PathBuf::from(os)
}

/// Returns `(file_size, mtime_secs)` for cache invalidation.
pub fn mbox_fingerprint(mbox_path: &Path) -> Result<(u64, i64)> {
    let meta = fs::metadata(mbox_path)
        .with_context(|| format!("Cannot stat mbox file {}", mbox_path.display()))?;
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Ok((size, mtime))
}

/// Checks whether an existing SQLite index is complete and matches the `.mbox` file's size and mtime.
pub fn is_index_valid(mbox_path: &Path, index_path: &Path) -> bool {
    if !index_path.exists() {
        return false;
    }
    let Ok((size, mtime)) = mbox_fingerprint(mbox_path) else {
        return false;
    };
    let Ok(conn) = Connection::open(index_path) else {
        return false;
    };
    let get_meta = |key: &str| -> Option<String> {
        conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    };

    get_meta("schema_version").as_deref() == Some(SCHEMA_VERSION)
        && get_meta("build_complete").as_deref() == Some("1")
        && get_meta("mbox_size").as_deref() == Some(&size.to_string())
        && get_meta("mbox_mtime").as_deref() == Some(&mtime.to_string())
}

/// Builds (or rebuilds) the SQLite + FTS5 index from the `.mbox` file using a multi-threaded
/// scanning/parsing pipeline and atomic rename on completion.
pub fn build_index(
    mbox_path: &Path,
    index_path: &Path,
    progress: Arc<IndexProgress>,
) -> Result<IndexStats> {
    let (mbox_size, mbox_mtime) = mbox_fingerprint(mbox_path)?;

    if let Some(parent) = index_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let tmp_path = {
        let mut os = index_path.as_os_str().to_os_string();
        os.push(".tmp");
        PathBuf::from(os)
    };
    let _ = fs::remove_file(&tmp_path);

    let mut conn = Connection::open(&tmp_path)
        .with_context(|| format!("Failed to create index DB at {}", tmp_path.display()))?;

    // Fast bulk-load pragmas for temporary DB (safe because we rename atomically at the end)
    conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -65536;
         PRAGMA locking_mode = EXCLUSIVE;",
    )?;

    create_schema(&conn)?;

    // Multi-threaded pipeline:
    //   Scanner thread -> bounded raw_ch -> N worker threads -> bounded parsed_ch -> SQLite writer
    let num_workers = thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4);

    let (raw_tx, raw_rx) = bounded::<RawMboxMessage>(32);
    let (parsed_tx, parsed_rx) = bounded::<ParsedEmail>(128);

    let mbox_path_owned = mbox_path.to_path_buf();
    let bytes_read_clone = Arc::clone(&progress.bytes_read);
    let scanner_handle = thread::spawn(move || -> Result<u64> {
        let count = scan_mbox_streaming(&mbox_path_owned, bytes_read_clone, |raw_msg| {
            raw_tx
                .send(raw_msg)
                .map_err(|_| anyhow::anyhow!("Worker channel closed prematurely"))
        })?;
        drop(raw_tx);
        Ok(count)
    });

    let mut worker_handles = Vec::with_capacity(num_workers);
    for _ in 0..num_workers {
        let rx = raw_rx.clone();
        let tx = parsed_tx.clone();
        worker_handles.push(thread::spawn(move || {
            for raw_msg in rx {
                let parsed = parse_for_index(raw_msg);
                if tx.send(parsed).is_err() {
                    break;
                }
            }
        }));
    }
    drop(raw_rx);
    drop(parsed_tx);

    // Writer loop in batches of 500
    let mut total_inserted: u64 = 0;
    {
        let mut batch: Vec<ParsedEmail> = Vec::with_capacity(500);
        for email in parsed_rx {
            batch.push(email);
            if batch.len() >= 500 {
                insert_batch(&mut conn, &batch)?;
                total_inserted += batch.len() as u64;
                progress
                    .messages_indexed
                    .store(total_inserted, Ordering::Relaxed);
                batch.clear();
            }
        }
        if !batch.is_empty() {
            insert_batch(&mut conn, &batch)?;
            total_inserted += batch.len() as u64;
            progress
                .messages_indexed
                .store(total_inserted, Ordering::Relaxed);
        }
    }

    let scanner_res = scanner_handle
        .join()
        .map_err(|_| anyhow::anyhow!("Scanner thread panicked"))?;
    scanner_res?;
    for h in worker_handles {
        let _ = h.join();
    }

    // Phase 2: Thread reconstruction
    progress
        .phase
        .store(IndexPhase::Threading as u8, Ordering::Relaxed);
    let thread_count = build_threads(&mut conn)?;

    // Phase 3: Create secondary indexes & metadata
    progress
        .phase
        .store(IndexPhase::Finalizing as u8, Ordering::Relaxed);
    conn.execute_batch(
        "CREATE INDEX idx_messages_thread_date ON messages(thread_id, date_ts);
         CREATE INDEX idx_messages_date ON messages(date_ts);
         CREATE INDEX idx_threads_latest_date ON threads(latest_date_ts);",
    )?;

    {
        let tx = conn.transaction()?;
        let mut stmt = tx.prepare("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)")?;
        stmt.execute(params!["schema_version", SCHEMA_VERSION])?;
        stmt.execute(params!["mbox_size", mbox_size.to_string()])?;
        stmt.execute(params!["mbox_mtime", mbox_mtime.to_string()])?;
        stmt.execute(params!["message_count", total_inserted.to_string()])?;
        stmt.execute(params!["thread_count", thread_count.to_string()])?;
        stmt.execute(params!["build_complete", "1"])?;
        drop(stmt);
        tx.commit()?;
    }

    // Restore safe journal mode and close before atomic rename
    conn.execute_batch(
        "PRAGMA locking_mode = NORMAL;
         PRAGMA journal_mode = DELETE;
         PRAGMA synchronous = NORMAL;",
    )?;
    drop(conn);

    fs::rename(&tmp_path, index_path).with_context(|| {
        format!(
            "Failed to move finished index from {} to {}",
            tmp_path.display(),
            index_path.display()
        )
    })?;

    progress
        .phase
        .store(IndexPhase::Done as u8, Ordering::Relaxed);

    Ok(IndexStats {
        message_count: total_inserted,
        thread_count,
        mbox_size,
    })
}

fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE meta (
             key   TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );

         CREATE TABLE messages (
             id               INTEGER PRIMARY KEY AUTOINCREMENT,
             offset           INTEGER NOT NULL,
             length           INTEGER NOT NULL,
             thread_id        INTEGER NOT NULL DEFAULT 0,
             message_id       TEXT,
             in_reply_to      TEXT,
             references_raw   TEXT,
             gm_thread_id     TEXT,
             labels           TEXT NOT NULL DEFAULT '',
             from_display     TEXT NOT NULL,
             from_addr        TEXT NOT NULL,
             to_display       TEXT NOT NULL,
             cc_display       TEXT NOT NULL,
             subject          TEXT NOT NULL,
             norm_subject     TEXT NOT NULL,
             date_ts          INTEGER NOT NULL,
             date_str         TEXT NOT NULL,
             attachment_count INTEGER NOT NULL DEFAULT 0,
             attachment_names TEXT NOT NULL DEFAULT '',
             snippet          TEXT NOT NULL DEFAULT ''
         );

         CREATE VIRTUAL TABLE messages_fts USING fts5(
             subject,
             from_display,
             to_display,
             cc_display,
             labels,
             attachment_names,
             body_text,
             tokenize = 'unicode61 remove_diacritics 2'
         );

         CREATE TABLE threads (
             thread_id        INTEGER PRIMARY KEY,
             subject          TEXT NOT NULL,
             participants     TEXT NOT NULL,
             labels           TEXT NOT NULL,
             message_count    INTEGER NOT NULL,
             attachment_count INTEGER NOT NULL,
             latest_date_ts   INTEGER NOT NULL,
             latest_date_str  TEXT NOT NULL,
             first_date_ts    INTEGER NOT NULL,
             snippet          TEXT NOT NULL
         );",
    )?;
    Ok(())
}

fn insert_batch(conn: &mut Connection, batch: &[ParsedEmail]) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut msg_stmt = tx.prepare_cached(
            "INSERT INTO messages (
                 offset, length, message_id, in_reply_to, references_raw, gm_thread_id,
                 labels, from_display, from_addr, to_display, cc_display,
                 subject, norm_subject, date_ts, date_str,
                 attachment_count, attachment_names, snippet
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6,
                 ?7, ?8, ?9, ?10, ?11,
                 ?12, ?13, ?14, ?15,
                 ?16, ?17, ?18
             )",
        )?;
        let mut fts_stmt = tx.prepare_cached(
            "INSERT INTO messages_fts (
                 rowid, subject, from_display, to_display, cc_display,
                 labels, attachment_names, body_text
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;

        for email in batch {
            let refs_joined = if email.references.is_empty() {
                None
            } else {
                Some(email.references.join(" "))
            };
            let norm_subj = normalize_subject(&email.subject);

            msg_stmt.execute(params![
                email.offset as i64,
                email.length as i64,
                email.message_id,
                email.in_reply_to,
                refs_joined,
                email.gm_thread_id,
                email.labels,
                email.from_display,
                email.from_addr,
                email.to_display,
                email.cc_display,
                email.subject,
                norm_subj,
                email.date_ts,
                email.date_str,
                email.attachment_count as i64,
                email.attachment_names,
                email.snippet,
            ])?;
            let rowid = tx.last_insert_rowid();
            fts_stmt.execute(params![
                rowid,
                email.subject,
                email.from_display,
                email.to_display,
                email.cc_display,
                email.labels,
                email.attachment_names,
                email.body_text,
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Union-Find / Disjoint-Set Union for O(α(N)) thread grouping.
struct Dsu {
    parent: Vec<usize>,
}

impl Dsu {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
}

struct ThreadRow {
    id: i64,
    message_id: Option<String>,
    in_reply_to: Option<String>,
    references_raw: Option<String>,
    gm_thread_id: Option<String>,
    subject: String,
    norm_subject: String,
    from_display: String,
    labels: String,
    date_ts: i64,
    date_str: String,
    attachment_count: i64,
    snippet: String,
}

fn build_threads(conn: &mut Connection) -> Result<u64> {
    let rows: Vec<ThreadRow> = {
        let mut stmt = conn.prepare(
            "SELECT id, message_id, in_reply_to, references_raw, gm_thread_id,
                    subject, norm_subject, from_display, labels,
                    date_ts, date_str, attachment_count, snippet
             FROM messages
             ORDER BY date_ts ASC, id ASC",
        )?;
        let iter = stmt.query_map([], |r| {
            Ok(ThreadRow {
                id: r.get(0)?,
                message_id: r.get(1)?,
                in_reply_to: r.get(2)?,
                references_raw: r.get(3)?,
                gm_thread_id: r.get(4)?,
                subject: r.get(5)?,
                norm_subject: r.get(6)?,
                from_display: r.get(7)?,
                labels: r.get(8)?,
                date_ts: r.get(9)?,
                date_str: r.get(10)?,
                attachment_count: r.get(11)?,
                snippet: r.get(12)?,
            })
        })?;
        iter.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let n = rows.len();
    if n == 0 {
        return Ok(0);
    }

    let mut dsu = Dsu::new(n);

    // 1. Group by Gmail X-GM-THRID (authoritative when present)
    let mut gm_map: HashMap<&str, usize> = HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        if let Some(ref gmid) = row.gm_thread_id {
            if let Some(&first_idx) = gm_map.get(gmid.as_str()) {
                dsu.union(first_idx, idx);
            } else {
                gm_map.insert(gmid.as_str(), idx);
            }
        }
    }

    // 2. Group by RFC 5322 Message-ID / In-Reply-To / References
    let mut msg_id_map: HashMap<&str, usize> = HashMap::with_capacity(n);
    for (idx, row) in rows.iter().enumerate() {
        if let Some(ref mid) = row.message_id {
            if let Some(&existing) = msg_id_map.get(mid.as_str()) {
                dsu.union(existing, idx);
            } else {
                msg_id_map.insert(mid.as_str(), idx);
            }
        }
    }

    // Also track external/missing parent Message-IDs so sibling replies still link together
    let mut external_ref_map: HashMap<&str, usize> = HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        if let Some(ref irt) = row.in_reply_to {
            if let Some(&target) = msg_id_map.get(irt.as_str()) {
                dsu.union(target, idx);
            } else if let Some(&target) = external_ref_map.get(irt.as_str()) {
                dsu.union(target, idx);
            } else {
                external_ref_map.insert(irt.as_str(), idx);
            }
        }
        if let Some(ref refs) = row.references_raw {
            for r_id in refs.split_whitespace() {
                if let Some(&target) = msg_id_map.get(r_id) {
                    dsu.union(target, idx);
                } else if let Some(&target) = external_ref_map.get(r_id) {
                    dsu.union(target, idx);
                } else {
                    external_ref_map.insert(r_id, idx);
                }
            }
        }
    }

    // 3. Conservative subject fallback: for replies (Re:/Fwd:) lacking header links,
    //    link to the most recent message with the same non-empty normalized subject
    //    within a 90-day window.
    const NINETY_DAYS_SECS: i64 = 90 * 24 * 3600;
    let mut subject_last: HashMap<&str, (usize, i64)> = HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        if row.norm_subject.is_empty() || row.norm_subject == "(no subject)" {
            continue;
        }
        let has_header_link = row.gm_thread_id.is_some()
            || row.in_reply_to.is_some()
            || row.references_raw.is_some();
        if !has_header_link && has_reply_prefix(&row.subject) {
            if let Some(&(prev_idx, prev_ts)) = subject_last.get(row.norm_subject.as_str()) {
                if row.date_ts == 0
                    || prev_ts == 0
                    || (row.date_ts - prev_ts).abs() <= NINETY_DAYS_SECS
                {
                    dsu.union(prev_idx, idx);
                }
            }
        }
        subject_last.insert(row.norm_subject.as_str(), (idx, row.date_ts));
    }

    // Collect groups by root
    let mut root_to_members: HashMap<usize, Vec<usize>> = HashMap::new();
    for idx in 0..n {
        let root = dsu.find(idx);
        root_to_members.entry(root).or_default().push(idx);
    }

    // Assign clean sequential thread_ids and persist threads + message updates
    let tx = conn.transaction()?;
    let mut thread_count: u64 = 0;
    {
        let mut update_msg =
            tx.prepare_cached("UPDATE messages SET thread_id = ?1 WHERE id = ?2")?;
        let mut insert_thread = tx.prepare_cached(
            "INSERT INTO threads (
                 thread_id, subject, participants, labels, message_count,
                 attachment_count, latest_date_ts, latest_date_str, first_date_ts, snippet
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;

        for members in root_to_members.values() {
            thread_count += 1;
            let tid = thread_count as i64;

            // Rows are already sorted by date_ts ASC
            let first = &rows[members[0]];
            let latest = &rows[*members.last().unwrap()];

            let subject = if !first.subject.is_empty() && first.subject != "(no subject)" {
                first.subject.clone()
            } else {
                latest.subject.clone()
            };

            let mut seen_participants: HashSet<String> = HashSet::new();
            let mut participant_list: Vec<String> = Vec::new();
            let mut seen_labels: HashSet<String> = HashSet::new();
            let mut label_list: Vec<String> = Vec::new();
            let mut total_attachments: i64 = 0;

            for &m_idx in members {
                let m = &rows[m_idx];
                update_msg.execute(params![tid, m.id])?;
                total_attachments += m.attachment_count;

                let short_sender = short_sender_name(&m.from_display);
                let key = short_sender.to_lowercase();
                if !key.is_empty() && seen_participants.insert(key) && participant_list.len() < 4 {
                    participant_list.push(short_sender);
                }

                if !m.labels.is_empty() {
                    for lbl in m.labels.split(',') {
                        let lbl = lbl.trim();
                        if !lbl.is_empty() && seen_labels.insert(lbl.to_lowercase()) {
                            label_list.push(lbl.to_string());
                        }
                    }
                }
            }

            let participants = participant_list.join(", ");
            let labels = label_list.join(", ");

            insert_thread.execute(params![
                tid,
                subject,
                participants,
                labels,
                members.len() as i64,
                total_attachments,
                latest.date_ts,
                latest.date_str,
                first.date_ts,
                latest.snippet,
            ])?;
        }
    }
    tx.commit()?;
    Ok(thread_count)
}

fn short_sender_name(from_display: &str) -> String {
    if let Some(lt) = from_display.find('<') {
        let name = from_display[..lt].trim().trim_matches('"').trim();
        if !name.is_empty() {
            return name.to_string();
        }
        return from_display[lt + 1..]
            .trim_end_matches('>')
            .trim()
            .to_string();
    }
    from_display.trim().to_string()
}

pub fn normalize_subject(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = strip_reply_prefix_once(s, &lower) {
            s = rest.trim_start();
        } else {
            break;
        }
    }
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn has_reply_prefix(subject: &str) -> bool {
    let s = subject.trim();
    let lower = s.to_ascii_lowercase();
    strip_reply_prefix_once(s, &lower).is_some()
}

fn strip_reply_prefix_once<'a>(orig: &'a str, lower: &str) -> Option<&'a str> {
    for prefix in ["re:", "fwd:", "fw:", "aw:", "sv:"] {
        if lower.starts_with(prefix) {
            return Some(&orig[prefix.len()..]);
        }
    }
    // Match `re[2]:` / `re(2):`
    if lower.starts_with("re[") || lower.starts_with("re(") {
        if let Some(colon) = lower.find(':') {
            if colon <= 8 {
                return Some(&orig[colon + 1..]);
            }
        }
    }
    None
}

/// Read-only query handle onto a built MailDigger SQLite index.
pub struct MailIndex {
    conn: Connection,
    pub stats: IndexStats,
}

impl MailIndex {
    pub fn open(index_path: &Path) -> Result<Self> {
        let conn = Connection::open(index_path)
            .with_context(|| format!("Failed to open index {}", index_path.display()))?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA cache_size = -32768;")?;

        let get_u64 = |key: &str| -> u64 {
            conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| {
                r.get::<_, String>(0)
            })
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
        };

        let stats = IndexStats {
            message_count: get_u64("message_count"),
            thread_count: get_u64("thread_count"),
            mbox_size: get_u64("mbox_size"),
        };

        Ok(Self { conn, stats })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Returns all messages belonging to a thread in chronological order.
    pub fn get_thread_messages(&self, thread_id: i64) -> Result<Vec<MessageSummary>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, thread_id, offset, length, from_display, from_addr, to_display,
                    subject, labels, date_ts, date_str, attachment_count, attachment_names, snippet
             FROM messages
             WHERE thread_id = ?1
             ORDER BY date_ts ASC, id ASC",
        )?;
        let rows = stmt
            .query_map([thread_id], row_to_message_summary)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Returns a single message by ID.
    pub fn get_message(&self, id: i64) -> Result<Option<MessageSummary>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, thread_id, offset, length, from_display, from_addr, to_display,
                    subject, labels, date_ts, date_str, attachment_count, attachment_names, snippet
             FROM messages
             WHERE id = ?1",
        )?;
        Ok(stmt.query_row([id], row_to_message_summary).optional()?)
    }
}

pub fn row_to_message_summary(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageSummary> {
    Ok(MessageSummary {
        id: r.get(0)?,
        thread_id: r.get(1)?,
        offset: r.get::<_, i64>(2)? as u64,
        length: r.get::<_, i64>(3)? as u64,
        from_display: r.get(4)?,
        from_addr: r.get(5)?,
        to_display: r.get(6)?,
        subject: r.get(7)?,
        labels: r.get(8)?,
        date_ts: r.get(9)?,
        date_str: r.get(10)?,
        attachment_count: r.get(11)?,
        attachment_names: r.get(12)?,
        snippet: r.get(13)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_reply_subjects() {
        assert_eq!(normalize_subject("Re: Fwd: Project Update"), "project update");
        assert_eq!(normalize_subject("RE[2]:   Hello   World "), "hello world");
        assert!(has_reply_prefix("Re: Hello"));
        assert!(!has_reply_prefix("Hello"));
    }
}
