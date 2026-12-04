use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap,
};
use ratatui::{Frame, Terminal};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::browser::open_message_in_browser;
use crate::export::{export_single_message, export_thread};
use crate::index::{
    IndexPhase, IndexProgress, IndexStats, MailIndex, MessageSummary, SortOrder, ThreadSummary,
    build_index,
};
use crate::mbox::{RenderedEmail, parse_message_detail, read_message_raw};
use crate::search::{query_messages, query_threads};

const PAGE_SIZE: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Threads,
    Messages,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPane {
    List,
    ThreadMessages,
    Preview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportScope {
    SingleMessage,
    WholeThread,
}

#[derive(Debug, Clone)]
struct ExportModal {
    scope: ExportScope,
    dest_dir: String,
    create_subfolder: bool,
    focus_checkbox: bool,
    target_label: String,
    message_count: usize,
    approx_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Normal,
    Search,
    Export,
    Help,
}

struct StatusFlash {
    message: String,
    is_error: bool,
    expires_at: Instant,
}

#[derive(Debug, Default, Clone, Copy)]
struct PaneAreas {
    top_bar: Rect,
    list_pane: Rect,
    list_inner: Rect,
    thread_msgs_pane: Option<Rect>,
    thread_msgs_inner: Option<Rect>,
    preview_pane: Rect,
}

struct App {
    mbox_path: PathBuf,
    mbox_file: File,
    index: MailIndex,
    default_export_dir: String,

    view_mode: ViewMode,
    focus: FocusPane,
    input_mode: InputMode,
    sort: SortOrder,

    search_input: String,
    active_query: String,

    // Paginated list state
    page_offset: usize,
    total_matches: usize,
    threads: Vec<ThreadSummary>,
    flat_messages: Vec<MessageSummary>,
    list_index: usize, // index inside current page
    list_state: ListState,

    // Messages inside currently selected thread (Threads mode)
    thread_messages: Vec<MessageSummary>,
    thread_msg_index: usize,
    thread_msg_state: ListState,

    // Cached preview of the currently selected message
    loaded_msg_id: Option<i64>,
    loaded_email: Option<RenderedEmail>,
    preview_scroll: u16,
    show_raw: bool,

    pane_areas: PaneAreas,
    export_modal: Option<ExportModal>,
    status: Option<StatusFlash>,
    should_quit: bool,
}

impl App {
    fn new(mbox_path: PathBuf, index: MailIndex, default_export_dir: PathBuf) -> Result<Self> {
        let mbox_file = File::open(&mbox_path)?;
        let mut app = Self {
            mbox_path,
            mbox_file,
            index,
            default_export_dir: default_export_dir.to_string_lossy().into_owned(),
            view_mode: ViewMode::Threads,
            focus: FocusPane::List,
            input_mode: InputMode::Normal,
            sort: SortOrder::NewestFirst,
            search_input: String::new(),
            active_query: String::new(),
            page_offset: 0,
            total_matches: 0,
            threads: Vec::new(),
            flat_messages: Vec::new(),
            list_index: 0,
            list_state: ListState::default(),
            thread_messages: Vec::new(),
            thread_msg_index: 0,
            thread_msg_state: ListState::default(),
            loaded_msg_id: None,
            loaded_email: None,
            preview_scroll: 0,
            show_raw: false,
            pane_areas: PaneAreas::default(),
            export_modal: None,
            status: None,
            should_quit: false,
        };
        app.reload_list(0, 0)?;
        Ok(app)
    }

    fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status = Some(StatusFlash {
            message: msg.into(),
            is_error,
            expires_at: Instant::now() + Duration::from_secs(6),
        });
    }

    fn page_len(&self) -> usize {
        match self.view_mode {
            ViewMode::Threads => self.threads.len(),
            ViewMode::Messages => self.flat_messages.len(),
        }
    }

    fn reload_list(&mut self, new_offset: usize, select_in_page: usize) -> Result<()> {
        self.page_offset = new_offset;
        match self.view_mode {
            ViewMode::Threads => {
                let (rows, total) = query_threads(
                    &self.index,
                    &self.active_query,
                    self.sort,
                    PAGE_SIZE,
                    self.page_offset,
                )?;
                self.threads = rows;
                self.flat_messages.clear();
                self.total_matches = total;
            }
            ViewMode::Messages => {
                let (rows, total) = query_messages(
                    &self.index,
                    &self.active_query,
                    self.sort,
                    PAGE_SIZE,
                    self.page_offset,
                )?;
                self.flat_messages = rows;
                self.threads.clear();
                self.total_matches = total;
            }
        }
        let len = self.page_len();
        self.list_index = if len == 0 {
            0
        } else {
            select_in_page.min(len - 1)
        };
        self.list_state = ListState::default();
        self.refresh_selection()
    }

    fn refresh_selection(&mut self) -> Result<()> {
        self.preview_scroll = 0;
        self.thread_msg_state = ListState::default();
        match self.view_mode {
            ViewMode::Threads => {
                if let Some(t) = self.threads.get(self.list_index) {
                    let tid = t.thread_id;
                    self.thread_messages = self.index.get_thread_messages(tid)?;
                    // Default to latest message in the thread when viewing
                    self.thread_msg_index = self.thread_messages.len().saturating_sub(1);
                } else {
                    self.thread_messages.clear();
                    self.thread_msg_index = 0;
                }
            }
            ViewMode::Messages => {
                self.thread_messages.clear();
                self.thread_msg_index = 0;
            }
        }
        self.ensure_preview_loaded()
    }

    fn selected_message(&self) -> Option<&MessageSummary> {
        match self.view_mode {
            ViewMode::Threads => self.thread_messages.get(self.thread_msg_index),
            ViewMode::Messages => self.flat_messages.get(self.list_index),
        }
    }

    fn selected_thread_id(&self) -> Option<i64> {
        match self.view_mode {
            ViewMode::Threads => self.threads.get(self.list_index).map(|t| t.thread_id),
            ViewMode::Messages => self.flat_messages.get(self.list_index).map(|m| m.thread_id),
        }
    }

    fn ensure_preview_loaded(&mut self) -> Result<()> {
        let target = self
            .selected_message()
            .map(|m| (m.id, m.offset, m.length));
        match target {
            Some((id, offset, length)) => {
                if self.loaded_msg_id == Some(id) {
                    return Ok(());
                }
                match read_message_raw(&mut self.mbox_file, offset, length) {
                    Ok(raw) => {
                        self.loaded_email = Some(parse_message_detail(&raw));
                        self.loaded_msg_id = Some(id);
                    }
                    Err(e) => {
                        self.loaded_email = None;
                        self.loaded_msg_id = None;
                        self.set_status(format!("Failed reading message: {e}"), true);
                    }
                }
            }
            None => {
                self.loaded_msg_id = None;
                self.loaded_email = None;
            }
        }
        Ok(())
    }

    fn move_list_by(&mut self, delta: isize) -> Result<()> {
        if self.total_matches == 0 {
            return Ok(());
        }
        let abs_current = (self.page_offset + self.list_index) as isize;
        let abs_next = (abs_current + delta).clamp(0, (self.total_matches - 1) as isize) as usize;
        self.select_abs_index(abs_next)
    }

    fn select_abs_index(&mut self, abs_idx: usize) -> Result<()> {
        if self.total_matches == 0 {
            return Ok(());
        }
        let target = abs_idx.min(self.total_matches - 1);
        let page_end = self.page_offset + self.page_len();
        if target >= self.page_offset && target < page_end {
            self.list_index = target - self.page_offset;
            self.refresh_selection()
        } else {
            let new_page_offset = (target / PAGE_SIZE) * PAGE_SIZE;
            let in_page = target - new_page_offset;
            self.reload_list(new_page_offset, in_page)
        }
    }

    fn step_thread_message(&mut self, delta: isize) -> Result<()> {
        if self.view_mode != ViewMode::Threads || self.thread_messages.is_empty() {
            return Ok(());
        }
        let next = (self.thread_msg_index as isize + delta)
            .clamp(0, (self.thread_messages.len() - 1) as isize) as usize;
        if next != self.thread_msg_index {
            self.thread_msg_index = next;
            self.preview_scroll = 0;
            self.ensure_preview_loaded()?;
        }
        Ok(())
    }

    fn open_export_modal(&mut self, scope: ExportScope) -> Result<()> {
        match scope {
            ExportScope::SingleMessage => {
                let Some(msg) = self.selected_message() else {
                    self.set_status("No email selected to export", true);
                    return Ok(());
                };
                self.export_modal = Some(ExportModal {
                    scope,
                    dest_dir: self.default_export_dir.clone(),
                    create_subfolder: false,
                    focus_checkbox: false,
                    target_label: format!("{} ({})", msg.subject, msg.date_str),
                    message_count: 1,
                    approx_bytes: msg.length,
                });
                self.input_mode = InputMode::Export;
            }
            ExportScope::WholeThread => {
                let Some(tid) = self.selected_thread_id() else {
                    self.set_status("No thread selected to export", true);
                    return Ok(());
                };
                let msgs = self.index.get_thread_messages(tid)?;
                if msgs.is_empty() {
                    self.set_status("Selected thread has no messages", true);
                    return Ok(());
                }
                let total_bytes: u64 = msgs.iter().map(|m| m.length).sum();
                let subject = msgs[0].subject.clone();
                self.export_modal = Some(ExportModal {
                    scope,
                    dest_dir: self.default_export_dir.clone(),
                    create_subfolder: true,
                    focus_checkbox: false,
                    target_label: subject,
                    message_count: msgs.len(),
                    approx_bytes: total_bytes,
                });
                self.input_mode = InputMode::Export;
            }
        }
        Ok(())
    }

    fn execute_export(&mut self) -> Result<()> {
        let Some(modal) = self.export_modal.take() else {
            self.input_mode = InputMode::Normal;
            return Ok(());
        };
        self.input_mode = InputMode::Normal;

        let dest_str = modal.dest_dir.trim();
        if dest_str.is_empty() {
            self.set_status("Export cancelled: destination directory is empty", true);
            return Ok(());
        }
        self.default_export_dir = dest_str.to_string();
        let dest_path = expand_tilde(dest_str);

        let res = match modal.scope {
            ExportScope::SingleMessage => {
                if let Some(msg) = self.selected_message().cloned() {
                    export_single_message(&self.mbox_path, &msg, &dest_path)
                } else {
                    anyhow::bail!("No message selected");
                }
            }
            ExportScope::WholeThread => {
                if let Some(tid) = self.selected_thread_id() {
                    export_thread(
                        &self.mbox_path,
                        &self.index,
                        tid,
                        &dest_path,
                        modal.create_subfolder,
                    )
                } else {
                    anyhow::bail!("No thread selected");
                }
            }
        };

        match res {
            Ok(info) => {
                let count = info.files_written.len();
                let size_str = format_bytes(info.total_bytes);
                if count == 1 {
                    self.set_status(
                        format!(
                            "Exported 1 .eml ({size_str}) -> {}",
                            info.files_written[0].display()
                        ),
                        false,
                    );
                } else {
                    self.set_status(
                        format!(
                            "Exported {count} .eml files ({size_str}) -> {}",
                            info.output_dir.display()
                        ),
                        false,
                    );
                }
            }
            Err(e) => {
                self.set_status(format!("Export failed: {e}"), true);
            }
        }
        Ok(())
    }

    fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.kind != KeyEventKind::Press {
            return Ok(());
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return Ok(());
        }

        match self.input_mode {
            InputMode::Help => match key.code {
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter => {
                    self.input_mode = InputMode::Normal;
                }
                _ => {}
            },
            InputMode::Search => match key.code {
                KeyCode::Esc => {
                    self.search_input = self.active_query.clone();
                    self.input_mode = InputMode::Normal;
                }
                KeyCode::Enter => {
                    self.active_query = self.search_input.trim().to_string();
                    self.input_mode = InputMode::Normal;
                    if let Err(e) = self.reload_list(0, 0) {
                        self.set_status(format!("Search error: {e}"), true);
                    }
                }
                KeyCode::Backspace => {
                    self.search_input.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.search_input.clear();
                }
                KeyCode::Char(c) => {
                    self.search_input.push(c);
                }
                _ => {}
            },
            InputMode::Export => {
                if let Some(ref mut modal) = self.export_modal {
                    match key.code {
                        KeyCode::Esc => {
                            self.export_modal = None;
                            self.input_mode = InputMode::Normal;
                        }
                        KeyCode::Enter => {
                            self.execute_export()?;
                        }
                        KeyCode::Tab | KeyCode::BackTab => {
                            if modal.scope == ExportScope::WholeThread {
                                modal.focus_checkbox = !modal.focus_checkbox;
                            }
                        }
                        KeyCode::Char(' ') if modal.focus_checkbox => {
                            modal.create_subfolder = !modal.create_subfolder;
                        }
                        KeyCode::Backspace if !modal.focus_checkbox => {
                            modal.dest_dir.pop();
                        }
                        KeyCode::Char('u')
                            if !modal.focus_checkbox
                                && key.modifiers.contains(KeyModifiers::CONTROL) =>
                        {
                            modal.dest_dir.clear();
                        }
                        KeyCode::Char(c) if !modal.focus_checkbox => {
                            modal.dest_dir.push(c);
                        }
                        _ => {}
                    }
                }
            }
            InputMode::Normal => self.handle_normal_key(key)?,
        }
        Ok(())
    }

    fn handle_normal_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('?') => self.input_mode = InputMode::Help,
            KeyCode::Char('/') => {
                self.search_input = self.active_query.clone();
                self.input_mode = InputMode::Search;
            }
            KeyCode::Esc => {
                if !self.active_query.is_empty() {
                    self.active_query.clear();
                    self.search_input.clear();
                    self.reload_list(0, 0)?;
                    self.set_status("Search filter cleared", false);
                }
            }
            KeyCode::Char('m') => {
                self.view_mode = match self.view_mode {
                    ViewMode::Threads => ViewMode::Messages,
                    ViewMode::Messages => ViewMode::Threads,
                };
                if self.view_mode == ViewMode::Messages && self.focus == FocusPane::ThreadMessages {
                    self.focus = FocusPane::List;
                }
                self.reload_list(0, 0)?;
            }
            KeyCode::Char('s') => {
                self.sort = self.sort.toggle();
                self.reload_list(0, 0)?;
                self.set_status(format!("Sort order: {}", self.sort.label()), false);
            }
            KeyCode::Char('r') => {
                self.show_raw = !self.show_raw;
                self.preview_scroll = 0;
            }
            KeyCode::Char('o') => {
                if let Some((id, offset, length)) =
                    self.selected_message().map(|m| (m.id, m.offset, m.length))
                {
                    match open_message_in_browser(&mut self.mbox_file, id, offset, length) {
                        Ok(res) => {
                            let kind = if res.used_html { "HTML" } else { "Plain Text" };
                            self.set_status(format!("Opened in browser ({kind})"), false);
                        }
                        Err(e) => {
                            self.set_status(format!("Browser launch failed: {e}"), true);
                        }
                    }
                } else {
                    self.set_status("No email selected to open", true);
                }
            }
            KeyCode::Char('e') => self.open_export_modal(ExportScope::SingleMessage)?,
            KeyCode::Char('E') => self.open_export_modal(ExportScope::WholeThread)?,
            KeyCode::Char(']') | KeyCode::Char('n') => self.step_thread_message(1)?,
            KeyCode::Char('[') | KeyCode::Char('p') => self.step_thread_message(-1)?,
            KeyCode::Tab => {
                self.focus = match (self.view_mode, self.focus) {
                    (ViewMode::Threads, FocusPane::List) => FocusPane::ThreadMessages,
                    (ViewMode::Threads, FocusPane::ThreadMessages) => FocusPane::Preview,
                    (ViewMode::Threads, FocusPane::Preview) => FocusPane::List,
                    (ViewMode::Messages, FocusPane::List) => FocusPane::Preview,
                    (ViewMode::Messages, _) => FocusPane::List,
                };
            }
            KeyCode::BackTab => {
                self.focus = match (self.view_mode, self.focus) {
                    (ViewMode::Threads, FocusPane::List) => FocusPane::Preview,
                    (ViewMode::Threads, FocusPane::ThreadMessages) => FocusPane::List,
                    (ViewMode::Threads, FocusPane::Preview) => FocusPane::ThreadMessages,
                    (ViewMode::Messages, FocusPane::List) => FocusPane::Preview,
                    (ViewMode::Messages, _) => FocusPane::List,
                };
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.focus = FocusPane::List;
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Enter => {
                if self.focus == FocusPane::List {
                    self.focus = if self.view_mode == ViewMode::Threads
                        && self.thread_messages.len() > 1
                    {
                        FocusPane::ThreadMessages
                    } else {
                        FocusPane::Preview
                    };
                } else if self.focus == FocusPane::ThreadMessages {
                    self.focus = FocusPane::Preview;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => match self.focus {
                FocusPane::List => self.move_list_by(1)?,
                FocusPane::ThreadMessages => self.step_thread_message(1)?,
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_add(2),
            },
            KeyCode::Up | KeyCode::Char('k') => match self.focus {
                FocusPane::List => self.move_list_by(-1)?,
                FocusPane::ThreadMessages => self.step_thread_message(-1)?,
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_sub(2),
            },
            KeyCode::PageDown | KeyCode::Char('d') => match self.focus {
                FocusPane::List => self.move_list_by(15)?,
                FocusPane::ThreadMessages => self.step_thread_message(5)?,
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_add(15),
            },
            KeyCode::PageUp | KeyCode::Char('u') => match self.focus {
                FocusPane::List => self.move_list_by(-15)?,
                FocusPane::ThreadMessages => self.step_thread_message(-5)?,
                FocusPane::Preview => self.preview_scroll = self.preview_scroll.saturating_sub(15),
            },
            KeyCode::Home | KeyCode::Char('g') => match self.focus {
                FocusPane::List => self.select_abs_index(0)?,
                FocusPane::ThreadMessages => {
                    self.thread_msg_index = 0;
                    self.preview_scroll = 0;
                    self.ensure_preview_loaded()?;
                }
                FocusPane::Preview => self.preview_scroll = 0,
            },
            KeyCode::End | KeyCode::Char('G') => match self.focus {
                FocusPane::List => {
                    if self.total_matches > 0 {
                        self.select_abs_index(self.total_matches - 1)?;
                    }
                }
                FocusPane::ThreadMessages => {
                    if !self.thread_messages.is_empty() {
                        self.thread_msg_index = self.thread_messages.len() - 1;
                        self.preview_scroll = 0;
                        self.ensure_preview_loaded()?;
                    }
                }
                FocusPane::Preview => {
                    self.preview_scroll = self.preview_scroll.saturating_add(200);
                }
            },
            _ => {}
        }
        Ok(())
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) -> Result<()> {
        let col = mouse.column;
        let row = mouse.row;

        match self.input_mode {
            InputMode::Help => {
                if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
                    self.input_mode = InputMode::Normal;
                }
                return Ok(());
            }
            InputMode::Export => return Ok(()),
            InputMode::Search => {
                if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                    && !rect_contains(self.pane_areas.top_bar, col, row)
                {
                    self.search_input = self.active_query.clone();
                    self.input_mode = InputMode::Normal;
                } else {
                    return Ok(());
                }
            }
            InputMode::Normal => {}
        }

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if rect_contains(self.pane_areas.top_bar, col, row) {
                    self.search_input = self.active_query.clone();
                    self.input_mode = InputMode::Search;
                } else if rect_contains(self.pane_areas.list_pane, col, row) {
                    self.focus = FocusPane::List;
                    let inner = self.pane_areas.list_inner;
                    if rect_contains(inner, col, row) {
                        let clicked =
                            self.list_state.offset() + ((row - inner.y) / 2) as usize;
                        if clicked < self.page_len() && clicked != self.list_index {
                            self.list_index = clicked;
                            self.refresh_selection()?;
                        }
                    }
                } else if self
                    .pane_areas
                    .thread_msgs_pane
                    .is_some_and(|r| rect_contains(r, col, row))
                {
                    self.focus = FocusPane::ThreadMessages;
                    if let Some(inner) = self.pane_areas.thread_msgs_inner {
                        if rect_contains(inner, col, row) {
                            let clicked =
                                self.thread_msg_state.offset() + (row - inner.y) as usize;
                            if clicked < self.thread_messages.len()
                                && clicked != self.thread_msg_index
                            {
                                self.thread_msg_index = clicked;
                                self.preview_scroll = 0;
                                self.ensure_preview_loaded()?;
                            }
                        }
                    }
                } else if rect_contains(self.pane_areas.preview_pane, col, row) {
                    self.focus = FocusPane::Preview;
                }
            }
            MouseEventKind::ScrollUp => {
                if rect_contains(self.pane_areas.list_pane, col, row) {
                    self.move_list_by(-2)?;
                } else if self
                    .pane_areas
                    .thread_msgs_pane
                    .is_some_and(|r| rect_contains(r, col, row))
                {
                    self.step_thread_message(-1)?;
                } else if rect_contains(self.pane_areas.preview_pane, col, row) {
                    self.preview_scroll = self.preview_scroll.saturating_sub(3);
                }
            }
            MouseEventKind::ScrollDown => {
                if rect_contains(self.pane_areas.list_pane, col, row) {
                    self.move_list_by(2)?;
                } else if self
                    .pane_areas
                    .thread_msgs_pane
                    .is_some_and(|r| rect_contains(r, col, row))
                {
                    self.step_thread_message(1)?;
                } else if rect_contains(self.pane_areas.preview_pane, col, row) {
                    self.preview_scroll = self.preview_scroll.saturating_add(3);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn rect_contains(r: Rect, col: u16, row: u16) -> bool {
    col >= r.x
        && col < r.x.saturating_add(r.width)
        && row >= r.y
        && row < r.y.saturating_add(r.height)
}

/// Runs the indexing pipeline with a live `ratatui` progress screen, then launches the interactive browser.
pub fn run_tui(
    mbox_path: PathBuf,
    index_path: PathBuf,
    default_export_dir: PathBuf,
    force_reindex: bool,
) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let result = (|| -> Result<()> {
        if force_reindex || !crate::index::is_index_valid(&mbox_path, &index_path) {
            run_indexing_ui(&mut terminal, &mbox_path, &index_path)?;
        }

        let index = MailIndex::open(&index_path)?;
        let mut app = App::new(mbox_path, index, default_export_dir)?;

        loop {
            terminal.draw(|f| draw_app(f, &mut app))?;

            if event::poll(Duration::from_millis(120))? {
                match event::read()? {
                    Event::Key(key) => app.handle_key(key)?,
                    Event::Mouse(mouse) => app.handle_mouse(mouse)?,
                    _ => {}
                }
            }
            if app.should_quit {
                break;
            }
        }
        Ok(())
    })();

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    result
}

fn run_indexing_ui(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    mbox_path: &Path,
    index_path: &Path,
) -> Result<IndexStats> {
    let (total_bytes, _) = crate::index::mbox_fingerprint(mbox_path)?;
    let progress = Arc::new(IndexProgress::new(total_bytes));
    let progress_bg = Arc::clone(&progress);
    let mbox_owned = mbox_path.to_path_buf();
    let idx_owned = index_path.to_path_buf();

    let started = Instant::now();
    let handle = thread::spawn(move || build_index(&mbox_owned, &idx_owned, progress_bg));

    while !handle.is_finished() {
        terminal.draw(|f| draw_indexing_screen(f, mbox_path, &progress, started))?;
        if event::poll(Duration::from_millis(80))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                    && key.code == KeyCode::Char('c')
                {
                    anyhow::bail!("Indexing cancelled by user");
                }
            }
        }
    }

    handle
        .join()
        .map_err(|_| anyhow::anyhow!("Indexing thread panicked"))?
}

fn draw_indexing_screen(
    f: &mut Frame<'_>,
    mbox_path: &Path,
    progress: &IndexProgress,
    started: Instant,
) {
    let area = f.area();
    let box_area = centered_rect(76, 12, area);

    let block = Block::default()
        .title(" MailDigger — Building Full-Text Search Index (First Run Only) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(box_area);
    f.render_widget(block, box_area);

    let phase = progress.phase();
    let read = progress.bytes_read();
    let total = progress.total_bytes.max(1);
    let ratio = if phase == IndexPhase::Scanning {
        (read as f64 / total as f64).clamp(0.0, 1.0)
    } else {
        1.0
    };
    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    let mb_per_sec = (read as f64 / (1024.0 * 1024.0)) / elapsed;
    let msgs = progress.messages_indexed();
    let eta_str = if phase == IndexPhase::Scanning && read > 0 && read < total {
        let remaining_secs = ((total - read) as f64 / (read as f64 / elapsed)).round() as u64;
        format!("ETA ~{}s", remaining_secs)
    } else if phase != IndexPhase::Scanning {
        "Finishing...".to_string()
    } else {
        "Calculating...".to_string()
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let file_name = mbox_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mbox");

    f.render_widget(
        Paragraph::new(format!(
            "Archive: {file_name} ({})",
            format_bytes(progress.total_bytes)
        ))
        .style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
        chunks[0],
    );
    f.render_widget(
        Paragraph::new(format!("Stage:   {}", phase.label())).style(Style::default().fg(Color::Yellow)),
        chunks[1],
    );

    let gauge = Gauge::default()
        .gauge_style(Style::default().fg(Color::Cyan).bg(Color::DarkGray))
        .ratio(ratio)
        .label(format!(
            "{:.1}%  ({} / {})",
            ratio * 100.0,
            format_bytes(read),
            format_bytes(progress.total_bytes)
        ));
    f.render_widget(gauge, chunks[3]);

    f.render_widget(
        Paragraph::new(format!(
            "Emails indexed: {}   │   Speed: {:.1} MB/s   │   Elapsed: {:.0}s   │   {}",
            format_count(msgs),
            mb_per_sec,
            elapsed,
            eta_str
        ))
        .style(Style::default().fg(Color::Gray)),
        chunks[4],
    );
    f.render_widget(
        Paragraph::new("Index is saved next to the .mbox file so future opens are instant. Ctrl+C to cancel.")
            .style(Style::default().fg(Color::DarkGray)),
        chunks[5],
    );
}

fn draw_app(f: &mut Frame<'_>, app: &mut App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Top header & search bar
            Constraint::Min(8),    // Main panes
            Constraint::Length(1), // Status / keybinds bar
        ])
        .split(f.area());

    app.pane_areas.top_bar = root[0];
    draw_top_bar(f, app, root[0]);

    let main_panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
        .split(root[1]);

    draw_list_pane(f, app, main_panes[0]);
    draw_right_pane(f, app, main_panes[1]);
    draw_status_bar(f, app, root[2]);

    match app.input_mode {
        InputMode::Export => {
            if let Some(ref modal) = app.export_modal {
                draw_export_modal(f, modal);
            }
        }
        InputMode::Help => draw_help_modal(f),
        _ => {}
    }
}

fn draw_top_bar(f: &mut Frame<'_>, app: &App, area: Rect) {
    let file_name = app
        .mbox_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mbox");

    let mode_label = match app.view_mode {
        ViewMode::Threads => "Threads",
        ViewMode::Messages => "Messages",
    };

    let title = format!(
        " MailDigger │ {} ({}) │ {} emails · {} threads │ View: {} · Sort: {} ",
        file_name,
        format_bytes(app.index.stats.mbox_size),
        format_count(app.index.stats.message_count),
        format_count(app.index.stats.thread_count),
        mode_label,
        app.sort.label(),
    );

    let border_color = if app.input_mode == InputMode::Search {
        Color::Yellow
    } else {
        Color::Cyan
    };

    let search_line = if app.input_mode == InputMode::Search {
        Line::from(vec![
            Span::styled(
                " Search: ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(&app.search_input),
            Span::styled("█", Style::default().fg(Color::Yellow)),
            Span::styled(
                "   (Enter to search · Esc to cancel · e.g. from:alice has:attachment \"invoice\")",
                Style::default().fg(Color::DarkGray),
            ),
        ])
    } else if !app.active_query.is_empty() {
        Line::from(vec![
            Span::styled(
                " Filter: ",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(&app.active_query, Style::default().fg(Color::White)),
            Span::styled(
                format!(
                    "   ({} {} matched — press / to edit, Esc to clear)",
                    format_count(app.total_matches as u64),
                    if app.view_mode == ViewMode::Threads {
                        "threads"
                    } else {
                        "emails"
                    }
                ),
                Style::default().fg(Color::DarkGray),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(" Search [/]: ", Style::default().fg(Color::Cyan)),
            Span::styled(
                "full-text body & headers — try from:alice, to:bob, subject:tax, label:sent, has:attachment, after:2024-01-01",
                Style::default().fg(Color::DarkGray),
            ),
        ])
    };

    let widget = Paragraph::new(search_line).block(
        Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color)),
    );
    f.render_widget(widget, area);
}

fn draw_list_pane(f: &mut Frame<'_>, app: &mut App, area: Rect) {
    let is_focused = app.focus == FocusPane::List && app.input_mode == InputMode::Normal;
    let border_style = if is_focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let current_abs = if app.total_matches == 0 {
        0
    } else {
        app.page_offset + app.list_index + 1
    };

    let title = match app.view_mode {
        ViewMode::Threads => format!(
            " Threads [{}/{}] ",
            format_count(current_abs as u64),
            format_count(app.total_matches as u64)
        ),
        ViewMode::Messages => format!(
            " Messages [{}/{}] ",
            format_count(current_abs as u64),
            format_count(app.total_matches as u64)
        ),
    };

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(border_style);
    app.pane_areas.list_pane = area;
    app.pane_areas.list_inner = block.inner(area);

    let inner_width = area.width.saturating_sub(4) as usize;

    let items: Vec<ListItem<'_>> = match app.view_mode {
        ViewMode::Threads => app
            .threads
            .iter()
            .map(|t| {
                let badge = match t.matched_count {
                    Some(mc) if t.message_count > 1 => format!(" [{mc}/{}]", t.message_count),
                    _ if t.message_count > 1 => format!(" [{}]", t.message_count),
                    _ => String::new(),
                };
                let att = if t.attachment_count > 0 {
                    format!(" [A:{}]", t.attachment_count)
                } else {
                    String::new()
                };
                let meta_prefix = format!("{} ", t.latest_date_str);
                let fixed_w = meta_prefix.width() + badge.width() + att.width();
                let max_part = inner_width.saturating_sub(fixed_w);
                let participants = truncate_to_width(&t.participants, max_part);

                let line1 = fit_spans_to_width(
                    vec![
                        (meta_prefix, Style::default().fg(Color::DarkGray)),
                        (participants, Style::default().fg(Color::Yellow)),
                        (
                            badge,
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        (att, Style::default().fg(Color::Magenta)),
                    ],
                    inner_width,
                );
                let line2 = Line::from(vec![Span::styled(
                    truncate_to_width(&t.subject, inner_width),
                    Style::default().fg(Color::White),
                )]);
                ListItem::new(vec![line1, line2])
            })
            .collect(),
        ViewMode::Messages => app
            .flat_messages
            .iter()
            .map(|m| {
                let att = if m.attachment_count > 0 {
                    format!(" [A:{}]", m.attachment_count)
                } else {
                    String::new()
                };
                let meta_prefix = format!("{} ", m.date_str);
                let fixed_w = meta_prefix.width() + att.width();
                let max_from = inner_width.saturating_sub(fixed_w);
                let from = truncate_to_width(&m.from_display, max_from);

                let line1 = fit_spans_to_width(
                    vec![
                        (meta_prefix, Style::default().fg(Color::DarkGray)),
                        (from, Style::default().fg(Color::Yellow)),
                        (att, Style::default().fg(Color::Magenta)),
                    ],
                    inner_width,
                );
                let line2 = Line::from(vec![Span::styled(
                    truncate_to_width(&m.subject, inner_width),
                    Style::default().fg(Color::White),
                )]);
                ListItem::new(vec![line1, line2])
            })
            .collect(),
    };

    if items.is_empty() {
        let empty = Paragraph::new("\n  No matching emails found.\n  Press / to search or Esc to clear filter.")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        f.render_widget(empty, area);
        return;
    }

    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::Rgb(35, 55, 85))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");

    app.list_state.select(Some(app.list_index));
    f.render_stateful_widget(list, area, &mut app.list_state);
}

fn draw_right_pane(f: &mut Frame<'_>, app: &mut App, area: Rect) {
    if app.view_mode == ViewMode::Threads && app.thread_messages.len() > 1 {
        let desired_top = (app.thread_messages.len() as u16 + 2).clamp(5, 10);
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(desired_top), Constraint::Min(6)])
            .split(area);
        draw_thread_messages_pane(f, app, split[0]);
        app.pane_areas.preview_pane = split[1];
        draw_preview_pane(f, app, split[1]);
    } else {
        app.pane_areas.thread_msgs_pane = None;
        app.pane_areas.thread_msgs_inner = None;
        app.pane_areas.preview_pane = area;
        draw_preview_pane(f, app, area);
    }
}

fn draw_thread_messages_pane(f: &mut Frame<'_>, app: &mut App, area: Rect) {
    let is_focused = app.focus == FocusPane::ThreadMessages && app.input_mode == InputMode::Normal;
    let border_style = if is_focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let title = format!(
        " Thread Messages [{}/{}]  ([ / ] to step · E to export whole thread) ",
        app.thread_msg_index + 1,
        app.thread_messages.len()
    );
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(border_style);
    app.pane_areas.thread_msgs_pane = Some(area);
    app.pane_areas.thread_msgs_inner = Some(block.inner(area));
    let inner_w = area.width.saturating_sub(4) as usize;

    let items: Vec<ListItem<'_>> = app
        .thread_messages
        .iter()
        .enumerate()
        .map(|(idx, m)| {
            let att = if m.attachment_count > 0 {
                format!(" [A:{}]", m.attachment_count)
            } else {
                String::new()
            };
            let prefix = format!("{:>2}. {}  ", idx + 1, m.date_str);
            let avail = inner_w.saturating_sub(prefix.width() + att.width());
            let from = truncate_to_width(&m.from_display, avail);
            ListItem::new(fit_spans_to_width(
                vec![
                    (prefix, Style::default().fg(Color::DarkGray)),
                    (from, Style::default().fg(Color::White)),
                    (att, Style::default().fg(Color::Magenta)),
                ],
                inner_w,
            ))
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::Rgb(35, 55, 85))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");

    app.thread_msg_state.select(Some(app.thread_msg_index));
    f.render_stateful_widget(list, area, &mut app.thread_msg_state);
}

fn draw_preview_pane(f: &mut Frame<'_>, app: &App, area: Rect) {
    let is_focused = app.focus == FocusPane::Preview && app.input_mode == InputMode::Normal;
    let border_style = if is_focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };

    let mode_tag = if app.show_raw {
        "Raw RFC 5322"
    } else if app
        .loaded_email
        .as_ref()
        .map(|e| e.rendered_from_html)
        .unwrap_or(false)
    {
        "HTML → Text"
    } else {
        "Plain Text"
    };

    let size_tag = app
        .selected_message()
        .map(|m| format_bytes(m.length))
        .unwrap_or_default();

    let title = format!(" Preview [{mode_tag} · {size_tag}] ");

    let Some(ref email) = app.loaded_email else {
        let empty = Paragraph::new("\n  Select an email to preview.")
            .style(Style::default().fg(Color::DarkGray))
            .block(
                Block::default()
                    .title(title)
                    .borders(Borders::ALL)
                    .border_style(border_style),
            );
        f.render_widget(empty, area);
        return;
    };

    let mut lines: Vec<Line<'_>> = Vec::new();
    if app.show_raw {
        for raw_line in email.raw_text.lines().take(2000) {
            lines.push(Line::raw(sanitize_for_terminal(raw_line, false)));
        }
    } else {
        lines.push(header_line("Subject: ", &email.subject, Color::White, true));
        lines.push(header_line("From:    ", &email.from, Color::Yellow, false));
        if !email.to.is_empty() {
            lines.push(header_line("To:      ", &email.to, Color::Cyan, false));
        }
        if !email.cc.is_empty() {
            lines.push(header_line("Cc:      ", &email.cc, Color::Cyan, false));
        }
        lines.push(header_line("Date:    ", &email.date, Color::Gray, false));
        if !email.labels.is_empty() {
            lines.push(header_line("Labels:  ", &email.labels, Color::Green, false));
        }
        if !email.attachments.is_empty() {
            let att_list: Vec<String> = email
                .attachments
                .iter()
                .map(|a| format!("{} ({})", a.filename, format_bytes(a.size_bytes as u64)))
                .collect();
            lines.push(header_line(
                "Attach:  ",
                &att_list.join(", "),
                Color::Magenta,
                false,
            ));
        }

        let sep = "─".repeat(area.width.saturating_sub(2) as usize);
        lines.push(Line::styled(sep, Style::default().fg(Color::DarkGray)));

        if email.body_text.is_empty() {
            lines.push(Line::styled(
                "(empty body — press 'r' to inspect raw RFC 5322 source)",
                Style::default().fg(Color::DarkGray),
            ));
        } else {
            for body_line in email.body_text.lines() {
                let clean = sanitize_for_terminal(body_line, false);
                let style = if clean.trim_start().starts_with('>') {
                    Style::default().fg(Color::DarkGray)
                } else {
                    Style::default().fg(Color::White)
                };
                lines.push(Line::styled(clean, style));
            }
        }
    }

    let para = Paragraph::new(Text::from(lines))
        .wrap(Wrap { trim: false })
        .scroll((app.preview_scroll, 0))
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(border_style),
        );
    f.render_widget(para, area);
}

fn header_line<'a>(label: &'a str, val: &str, color: Color, bold: bool) -> Line<'a> {
    let mut style = Style::default().fg(color);
    if bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    Line::from(vec![
        Span::styled(label, Style::default().fg(Color::DarkGray)),
        Span::styled(sanitize_for_terminal(val, true), style),
    ])
}

fn draw_status_bar(f: &mut Frame<'_>, app: &App, area: Rect) {
    if let Some(ref st) = app.status {
        if Instant::now() < st.expires_at {
            let style = if st.is_error {
                Style::default()
                    .fg(Color::White)
                    .bg(Color::Red)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            };
            f.render_widget(Paragraph::new(format!(" {} ", st.message)).style(style), area);
            return;
        }
    }

    let hints = " [/] Search  [Tab] Pane  [m] Threads/Msgs  [o] Browser  [e] Export  [E] Thread  [r] Raw  [s] Sort  [?] Help  [q] Quit";
    f.render_widget(
        Paragraph::new(hints).style(Style::default().fg(Color::Black).bg(Color::Cyan)),
        area,
    );
}

fn draw_export_modal(f: &mut Frame<'_>, modal: &ExportModal) {
    let height = if modal.scope == ExportScope::WholeThread {
        13
    } else {
        11
    };
    let area = centered_rect(72, height, f.area());
    f.render_widget(Clear, area);

    let title = match modal.scope {
        ExportScope::SingleMessage => " Export Email as .eml ",
        ExportScope::WholeThread => " Export Entire Thread as .eml Files ",
    };

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Green));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut lines = vec![
        Line::from(vec![
            Span::styled("Target: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                truncate_to_width(&modal.target_label, inner.width.saturating_sub(10) as usize),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("Items:  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!(
                    "{} message{} (~{})",
                    modal.message_count,
                    if modal.message_count == 1 { "" } else { "s" },
                    format_bytes(modal.approx_bytes)
                ),
                Style::default().fg(Color::Cyan),
            ),
        ]),
        Line::raw(""),
        Line::styled(
            "Destination directory:",
            Style::default().fg(if modal.focus_checkbox {
                Color::Gray
            } else {
                Color::Yellow
            }),
        ),
        Line::from(vec![
            Span::styled(
                format!(" {} ", modal.dest_dir),
                Style::default()
                    .fg(Color::White)
                    .bg(if modal.focus_checkbox {
                        Color::DarkGray
                    } else {
                        Color::Rgb(35, 55, 85)
                    }),
            ),
            Span::styled(
                if modal.focus_checkbox { "" } else { "█" },
                Style::default().fg(Color::Yellow),
            ),
        ]),
    ];

    if modal.scope == ExportScope::WholeThread {
        lines.push(Line::raw(""));
        let checkbox = if modal.create_subfolder { "[x]" } else { "[ ]" };
        let style = if modal.focus_checkbox {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::styled(
            format!("{checkbox} Create thread subfolder inside destination directory  (Tab + Space)"),
            style,
        ));
    }

    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "Enter: Export   │   Esc: Cancel   │   Ctrl+U: Clear path",
        Style::default().fg(Color::DarkGray),
    ));

    let para = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    f.render_widget(para, inner);
}

fn draw_help_modal(f: &mut Frame<'_>) {
    let area = centered_rect(76, 25, f.area());
    f.render_widget(Clear, area);

    let lines = vec![
        Line::styled(
            "Navigation & Views",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Line::raw("  j/k or ↑/↓        Move selection or scroll preview"),
        Line::raw("  d/u or PgDn/PgUp  Jump 15 items / scroll page"),
        Line::raw("  g/G or Home/End   Jump to top / bottom"),
        Line::raw("  Tab / Shift-Tab   Cycle focus (List ↔ Thread Messages ↔ Preview)"),
        Line::raw("  h / l or ← / →    Move focus left / right"),
        Line::raw("  [ / ] or p / n    Previous / next email inside current thread"),
        Line::raw("  m                 Toggle Threads view vs Flat Messages view"),
        Line::raw("  s                 Toggle sort order (Newest ↔ Oldest)"),
        Line::raw("  r                 Toggle raw RFC 5322 source view"),
        Line::raw("  o                 Open selected email in web browser (HTML + inline images)"),
        Line::raw("  Mouse             Click pane/item/search bar · Scroll wheel · Shift+drag to copy"),
        Line::raw(""),
        Line::styled(
            "Exporting (.eml)",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Line::raw("  e                 Export selected email as a lossless .eml file"),
        Line::raw("  E (Shift+e)       Export entire selected thread as numbered .eml files"),
        Line::raw(""),
        Line::styled(
            "Search Syntax (press / to search, Esc to clear)",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Line::raw("  invoice \"q4 tax\"  Full-text search (subject, headers & body)"),
        Line::raw("  from:alice        Filter by sender (use -from:noreply to exclude)"),
        Line::raw("  to:bob            Filter by recipient (To or Cc)"),
        Line::raw("  subject:contract  Filter by subject"),
        Line::raw("  label:sent        Filter by Gmail label (X-Gmail-Labels)"),
        Line::raw("  has:attachment    Only emails with attachments (or file:pdf)"),
        Line::raw("  after:2024-01-01  Date bounds (YYYY, YYYY-MM, or YYYY-MM-DD; also before:)"),
        Line::raw(""),
        Line::styled(
            "Press Esc, Enter, or ? to close",
            Style::default().fg(Color::DarkGray),
        ),
    ];

    let widget = Paragraph::new(Text::from(lines))
        .block(
            Block::default()
                .title(" MailDigger Help ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(widget, area);
}

fn centered_rect(percent_x: u16, height: u16, r: Rect) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(r.height.saturating_sub(height) / 2),
            Constraint::Length(height.min(r.height)),
            Constraint::Min(0),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(v[1])[1]
}

/// Strips control characters, ANSI escape sequences, tabs, variation selectors, ZWJ,
/// and invisible preheader padding characters so rendered cell widths match terminal cursors.
fn sanitize_for_terminal(s: &str, single_line: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut last_was_space = false;

    while let Some(ch) = chars.next() {
        // Strip ANSI CSI/ESC sequences if present in raw email payloads
        if ch == '\x1b' {
            if let Some(&next) = chars.peek() {
                if next == '[' {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                    continue;
                }
            }
            continue;
        }

        if ch == '\t' {
            if single_line {
                if !last_was_space {
                    out.push(' ');
                    last_was_space = true;
                }
            } else {
                out.push_str("    ");
                last_was_space = false;
            }
            continue;
        }

        if single_line && (ch == '\r' || ch == '\n') {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
            continue;
        }

        if ch.is_control() || is_width_hazardous_invisible(ch) {
            continue;
        }

        if single_line && ch == ' ' {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
            continue;
        }

        out.push(ch);
        last_was_space = false;
    }

    if single_line {
        out.trim().to_string()
    } else {
        out
    }
}

fn is_width_hazardous_invisible(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'                  // Soft hyphen
        | '\u{034F}'                // Combining grapheme joiner (common email preheader padding)
        | '\u{061C}'                // Arabic letter mark
        | '\u{115F}'..='\u{1160}'   // Hangul fillers
        | '\u{17B4}'..='\u{17B5}'   // Khmer inherent vowels
        | '\u{180E}'                // Mongolian vowel separator
        | '\u{200B}'..='\u{200F}'   // Zero-width space, ZWNJ, ZWJ, LRM, RLM
        | '\u{202A}'..='\u{202E}'   // Bidi overrides
        | '\u{2060}'..='\u{206F}'   // Word joiner, invisible operators
        | '\u{20E3}'                // Combining enclosing keycap
        | '\u{FE00}'..='\u{FE0F}'   // Variation selectors (VS1..VS16, prevent 1->2 col emoji drift)
        | '\u{FEFF}'                // BOM / zero-width no-break space
        | '\u{1F3FB}'..='\u{1F3FF}' // Emoji skin-tone modifiers (prevent 4->2 col width drift)
        | '\u{E0100}'..='\u{E01EF}' // Variation selectors supplement
    )
}

/// Truncates `s` cleanly to at most `max_width` terminal display columns (accounting for
/// wide Unicode/CJK/emoji characters) after sanitizing hazardous terminal characters.
fn truncate_to_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let clean = sanitize_for_terminal(s, true);
    if clean.width() <= max_width {
        return clean;
    }
    if max_width == 1 {
        return "…".to_string();
    }

    let budget = max_width - 1; // Reserve 1 column for '…'
    let mut out = String::with_capacity(clean.len());
    let mut used = 0usize;
    for ch in clean.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Builds a `Line` from `(text, style)` segments guaranteed never to exceed `max_width` columns.
fn fit_spans_to_width(segments: Vec<(String, Style)>, max_width: usize) -> Line<'static> {
    let mut spans = Vec::with_capacity(segments.len());
    let mut remaining = max_width;
    for (text, style) in segments {
        if remaining == 0 || text.is_empty() {
            continue;
        }
        let clean = sanitize_for_terminal(&text, false);
        let w = clean.width();
        if w <= remaining {
            remaining -= w;
            spans.push(Span::styled(clean, style));
        } else {
            let truncated = truncate_to_width(&clean, remaining);
            remaining = remaining.saturating_sub(truncated.width());
            spans.push(Span::styled(truncated, style));
        }
    }
    Line::from(spans)
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if path == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(path)
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_by_display_width_for_wide_unicode() {
        // Each CJK char is 2 columns wide; max_width=7 should fit at most 3 chars (6 cols) + '…' (1 col) = 7
        let out = truncate_to_width("東京大阪京都", 7);
        assert!(out.width() <= 7);
        assert_eq!(out, "東京大…");

        // Emojis (width 2 each) should never exceed max_width
        let out2 = truncate_to_width("🎉🔥📧 Alert: Project Launch", 10);
        assert!(out2.width() <= 10);
    }

    #[test]
    fn sanitizes_hazardous_terminal_chars() {
        let dirty = "Hi\u{034F}\u{200B}\u{200C}\u{00AD}\t⚠️\u{FE0F}👍🏽\x1b[31mRed\x1b[0m\r\nNext";
        let clean = sanitize_for_terminal(dirty, true);
        assert!(!clean.contains('\t'));
        assert!(!clean.contains('\r'));
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\u{034F}'));
        assert!(!clean.contains('\u{200B}'));
        assert!(!clean.contains('\u{FE0F}'));
        assert!(!clean.contains('\u{1F3FD}'));
        assert!(clean.contains("Red"));
    }

    #[test]
    fn fit_spans_never_exceeds_narrow_pane_width() {
        let line = fit_spans_to_width(
            vec![
                ("2024-01-15 09:00 ".into(), Style::default()),
                ("Very Long Participant Name".into(), Style::default()),
                (" [12]".into(), Style::default()),
                (" [A:3]".into(), Style::default()),
            ],
            22,
        );
        let total_w: usize = line.spans.iter().map(|s| s.content.width()).sum();
        assert!(total_w <= 22);
    }
}
