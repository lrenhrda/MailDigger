# MailDigger

A fast, lightweight Rust terminal UI (TUI) for browsing, full-text searching, and losslessly exporting `.eml` files (single emails or entire conversation threads) from large `.mbox` archives (multi-GB).

## How it stays fast on multi-GB `.mbox` files
- **Streaming scanner + multi-threaded MIME parser:** Streams the `.mbox` sequentially with bounded memory and parses headers, bodies, and attachments in parallel.
- **SQLite + FTS5 sidecar index:** Indexes headers, Gmail metadata (`X-GM-THRID`, `X-Gmail-Labels`), conversation thread links, attachment names, and full-text body content once into `<file>.mbox.maildigger.db`. Subsequent opens verify `(size, mtime)` and launch immediately.
- **Lossless direct-seek `.eml` export:** Exporting an email or thread seeks straight to the original byte offsets in the `.mbox`, strips the mbox `From ` envelope separator, applies `mboxrd` `>From ` unescaping, and writes original RFC 5322 `.eml` files with all headers and attachments intact.

## Build & Run

```bash
cargo build --release
./target/release/maildigger /path/to/archive.mbox
```

### CLI Options
```text
maildigger [OPTIONS] <MBOX>

Options:
  -o, --export-dir <EXPORT_DIR>  Default export destination [default: ./exported_emails]
      --index <INDEX_PATH>       Custom SQLite index path [default: <mbox>.maildigger.db]
      --reindex                  Force rebuilding the search index
      --index-only               Build the index and exit without opening the TUI
```

## Keybindings

| Key | Action |
|---|---|
| `j` / `k` or `↑` / `↓` | Move selection or scroll email preview |
| `d` / `u` or `PgDn` / `PgUp` | Jump 15 items / scroll preview page |
| `g` / `G` or `Home` / `End` | Jump to top / bottom |
| `Tab` / `Shift-Tab` | Cycle focus (List ↔ Thread Messages ↔ Preview) |
| `[` / `]` or `p` / `n` | Step to previous / next email inside current thread |
| `/` | Open search bar |
| `Esc` | Clear active search filter / close modal |
| `m` | Toggle **Threads** view vs **Flat Messages** view |
| `s` | Toggle sort order (Newest ↔ Oldest) |
| `r` | Toggle raw RFC 5322 source view in preview pane |
| `o` | Open selected email in your web browser (sandboxed HTML with inline `cid:` images, or clean plain text) |
| `e` | Export selected email as `.eml` |
| `E` (`Shift+e`) | Export entire selected thread as numbered `.eml` files |
| `?` | Show help overlay |
| `q` | Quit |

**Mouse support:** Click any pane, thread, thread message, or the search bar to focus/select it, and use the scroll wheel over any pane to scroll. Hold `Shift` (or `Option` on macOS) while dragging to select and copy text from the terminal.

## Search Filters

Combine free-text body/header search with Gmail-style filters:

- `invoice "quarterly report"` — full-text search across subject, headers, attachment names, and body
- `invoic*` — prefix search
- `-spam` — exclude matching terms
- `from:alice` / `-from:noreply` — sender filter
- `to:bob` — recipient (`To` / `Cc`) filter
- `subject:budget` — subject filter
- `label:sent` / `-label:trash` — Gmail `X-Gmail-Labels` filter
- `has:attachment` / `file:pdf` — attachment filters
- `after:2024-01-01` / `before:2024-12-31` — date filters (`YYYY`, `YYYY-MM`, or `YYYY-MM-DD`)
