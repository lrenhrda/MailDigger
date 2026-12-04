use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use maildigger::index::{
    IndexProgress, build_index, default_index_path, is_index_valid, mbox_fingerprint,
};
use maildigger::tui::{format_bytes, format_count, run_tui};

#[derive(Parser, Debug)]
#[command(
    name = "maildigger",
    version,
    about = "Fast TUI browser, full-text searcher, and .eml exporter for large .mbox files"
)]
struct Cli {
    /// Path to the .mbox file to open
    mbox: PathBuf,

    /// Default destination directory for exported .eml files
    #[arg(short = 'o', long = "export-dir", default_value = "./exported_emails")]
    export_dir: PathBuf,

    /// Custom path for the SQLite index file (defaults to <mbox>.maildigger.db)
    #[arg(long = "index")]
    index_path: Option<PathBuf>,

    /// Force rebuilding the search index even if an up-to-date index already exists
    #[arg(long = "reindex")]
    reindex: bool,

    /// Build the index and exit without launching the interactive TUI
    #[arg(long = "index-only")]
    index_only: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if !cli.mbox.exists() {
        anyhow::bail!("mbox file not found: {}", cli.mbox.display());
    }

    let index_path = cli
        .index_path
        .unwrap_or_else(|| default_index_path(&cli.mbox));

    if cli.index_only {
        if !cli.reindex && is_index_valid(&cli.mbox, &index_path) {
            println!("Index is already up to date: {}", index_path.display());
            return Ok(());
        }
        let (total_bytes, _) = mbox_fingerprint(&cli.mbox)?;
        let progress = Arc::new(IndexProgress::new(total_bytes));
        let prog_bg = Arc::clone(&progress);
        let mbox_bg = cli.mbox.clone();
        let idx_bg = index_path.clone();

        let started = Instant::now();
        let handle = thread::spawn(move || build_index(&mbox_bg, &idx_bg, prog_bg));

        while !handle.is_finished() {
            let read = progress.bytes_read();
            let msgs = progress.messages_indexed();
            let pct = if total_bytes > 0 {
                (read as f64 / total_bytes as f64) * 100.0
            } else {
                100.0
            };
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let mb_s = (read as f64 / (1024.0 * 1024.0)) / elapsed;
            eprint!(
                "\r[{}] {:5.1}% ({} / {}) │ {} emails │ {:.1} MB/s   ",
                progress.phase().label(),
                pct,
                format_bytes(read),
                format_bytes(total_bytes),
                format_count(msgs),
                mb_s
            );
            thread::sleep(Duration::from_millis(150));
        }

        let stats = handle
            .join()
            .map_err(|_| anyhow::anyhow!("Indexing thread panicked"))?
            .context("Failed to build index")?;
        eprintln!(
            "\rDone in {:.1}s: indexed {} emails into {} threads -> {}                    ",
            started.elapsed().as_secs_f64(),
            format_count(stats.message_count),
            format_count(stats.thread_count),
            index_path.display()
        );
        return Ok(());
    }

    run_tui(cli.mbox, index_path, cli.export_dir, cli.reindex)
}
