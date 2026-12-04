use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{TimeZone, Utc};

use crate::index::{MailIndex, MessageSummary};
use crate::mbox::read_message_raw;

#[derive(Debug, Clone)]
pub struct ExportResult {
    pub output_dir: PathBuf,
    pub files_written: Vec<PathBuf>,
    pub total_bytes: u64,
}

/// Exports a single email losslessly as an `.eml` file by seeking directly to its byte offset
/// in the `.mbox` file.
pub fn export_single_message(
    mbox_path: &Path,
    msg: &MessageSummary,
    dest_dir: &Path,
) -> Result<ExportResult> {
    fs::create_dir_all(dest_dir)
        .with_context(|| format!("Failed to create export directory {}", dest_dir.display()))?;

    let mut mbox_file = File::open(mbox_path)
        .with_context(|| format!("Failed to open mbox {}", mbox_path.display()))?;

    let (path, bytes) = write_message_eml(&mut mbox_file, msg, dest_dir, None)?;
    Ok(ExportResult {
        output_dir: dest_dir.to_path_buf(),
        files_written: vec![path],
        total_bytes: bytes,
    })
}

/// Exports every email in a thread as ordered `.eml` files (`001_...eml`, `002_...eml`, ...).
/// When `create_subfolder` is true, creates a clean thread subfolder inside `dest_dir`.
pub fn export_thread(
    mbox_path: &Path,
    index: &MailIndex,
    thread_id: i64,
    dest_dir: &Path,
    create_subfolder: bool,
) -> Result<ExportResult> {
    let messages = index.get_thread_messages(thread_id)?;
    if messages.is_empty() {
        anyhow::bail!("Thread #{thread_id} contains no messages");
    }

    let target_dir = if create_subfolder {
        let first = &messages[0];
        let date_prefix = format_filename_date(first.date_ts);
        let subj_slug = sanitize_filename_component(&first.subject, 50);
        let folder_base = format!("{date_prefix}_{subj_slug}");
        let unique_dir = unique_dir_path(dest_dir, &folder_base);
        fs::create_dir_all(&unique_dir).with_context(|| {
            format!(
                "Failed to create thread export folder {}",
                unique_dir.display()
            )
        })?;
        unique_dir
    } else {
        fs::create_dir_all(dest_dir)
            .with_context(|| format!("Failed to create export directory {}", dest_dir.display()))?;
        dest_dir.to_path_buf()
    };

    let mut mbox_file = File::open(mbox_path)
        .with_context(|| format!("Failed to open mbox {}", mbox_path.display()))?;

    let mut files_written = Vec::with_capacity(messages.len());
    let mut total_bytes: u64 = 0;

    for (i, msg) in messages.iter().enumerate() {
        let (path, bytes) = write_message_eml(&mut mbox_file, msg, &target_dir, Some(i + 1))?;
        files_written.push(path);
        total_bytes += bytes;
    }

    Ok(ExportResult {
        output_dir: target_dir,
        files_written,
        total_bytes,
    })
}

fn write_message_eml(
    mbox_file: &mut File,
    msg: &MessageSummary,
    dest_dir: &Path,
    seq: Option<usize>,
) -> Result<(PathBuf, u64)> {
    let raw = read_message_raw(mbox_file, msg.offset, msg.length)?;

    let date_part = format_filename_datetime(msg.date_ts);
    let sender_part = sanitize_filename_component(
        if !msg.from_addr.is_empty() {
            &msg.from_addr
        } else {
            &msg.from_display
        },
        32,
    );
    let subj_part = sanitize_filename_component(&msg.subject, 55);

    let stem = match seq {
        Some(n) => format!("{n:03}_{date_part}_{sender_part}_{subj_part}"),
        None => format!("{date_part}_{sender_part}_{subj_part}"),
    };

    let out_path = unique_file_path(dest_dir, &stem, "eml");
    let mut out = File::create(&out_path)
        .with_context(|| format!("Failed to create {}", out_path.display()))?;
    out.write_all(&raw)?;
    out.flush()?;

    Ok((out_path, raw.len() as u64))
}

fn format_filename_date(ts: i64) -> String {
    if ts == 0 {
        return "0000-00-00".to_string();
    }
    Utc.timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "0000-00-00".to_string())
}

fn format_filename_datetime(ts: i64) -> String {
    if ts == 0 {
        return "0000-00-00_0000".to_string();
    }
    Utc.timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d_%H%M").to_string())
        .unwrap_or_else(|| "0000-00-00_0000".to_string())
}

pub fn sanitize_filename_component(input: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_len));
    let mut last_dash = true;
    for ch in input.chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if ch == '_' || ch == '-' || ch == '.' {
            if !last_dash {
                out.push('-');
                last_dash = true;
            }
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "email".to_string()
    } else {
        trimmed.to_string()
    }
}

fn unique_file_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let candidate = dir.join(format!("{stem}.{ext}"));
    if !candidate.exists() {
        return candidate;
    }
    for n in 2..10_000 {
        let candidate = dir.join(format!("{stem}_{n}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem}_overflow.{ext}"))
}

fn unique_dir_path(parent: &Path, name: &str) -> PathBuf {
    let candidate = parent.join(name);
    if !candidate.exists() {
        return candidate;
    }
    for n in 2..10_000 {
        let candidate = parent.join(format!("{name}_{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{name}_overflow"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_filenames_cleanly() {
        assert_eq!(
            sanitize_filename_component("Re: Invoice #42 / Q1 (Final!)", 40),
            "Re-Invoice-42-Q1-Final"
        );
        assert_eq!(sanitize_filename_component("   ///   ", 20), "email");
    }
}
