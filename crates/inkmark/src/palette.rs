//! Unified command palette (`Ctrl+Shift+P`, `>` prefix) and quick switcher
//! (`Ctrl+Shift+K`, plain query for files and open tabs, `#` prefix for
//! `#headings` in the active Markdown document).
//!
//! Walking the open folder runs on a background worker thread (the same model
//! as `folder_search.rs`), and the result list is virtualized with
//! `ScrollArea::show_rows` so large folders stay responsive.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui::{
    self, FontId, Key, Modifiers, RichText, ScrollArea, Sense, TextEdit, pos2, vec2,
};
use inkmark_files::{NoteFile, walk_openable_bounded};
use inkmark_view::keys::{Action, Group, KeyMap};
use inkmark_view::theme;

const FIELD_ID: &str = "palette_query";
const LIST_ID: &str = "palette_results";
const MODAL_ID: &str = "palette";
const ROW_H: f32 = 26.0;
const PAGE_STEP: usize = 8;
/// Cap on `query_chars * candidate_chars` for exact DP scoring; longer pairs
/// use the linear-time boundary-preferring fallback.
const DP_CELL_CAP: usize = 4096;

/// Which item set the palette is currently filtering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaletteMode {
    /// Open tabs and openable files in the open folder (plain query).
    Files,
    /// Headings in the active Markdown document (`#` prefix).
    Headings,
    /// Actions from `KeyMap` (`>` prefix).
    Commands,
}

/// Summary of an open tab supplied to the quick switcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenTabInfo {
    pub tab_id: u64,
    pub path: Option<PathBuf>,
    pub title: String,
    pub dirty: bool,
    pub active: bool,
}

/// One heading in the active document, ready for fuzzy matching and display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeadingItem {
    pub level: u8,
    pub text: String,
    pub offset: usize,
    /// 1-based line number for display.
    pub line: usize,
}

/// Live app state passed into [`Palette::show`] on each open frame.
pub(crate) struct PaletteContext<'a> {
    pub root: &'a Path,
    pub show_all: bool,
    pub keys: &'a KeyMap,
    pub available_actions: &'a [Action],
    pub open_tabs: &'a [OpenTabInfo],
    pub headings: &'a [HeadingItem],
    pub has_document: bool,
    pub is_markdown: bool,
    pub caret: usize,
}

/// What the user chose from the palette on this frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PaletteChoice {
    None,
    Closed,
    RunAction(Action),
    OpenFile { path: PathBuf, pin: bool },
    ActivateTab { tab_id: u64, pin: bool },
    JumpHeading(usize),
}

/// What the user chose from the palette on this frame, and whether the choice
/// came from a pointer click inside the modal (so the caller can restore focus
/// on the following frame after the modal layer clears).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaletteStep {
    pub choice: PaletteChoice,
    pub via_click: bool,
}

impl PaletteStep {
    fn none() -> Self {
        Self {
            choice: PaletteChoice::None,
            via_click: false,
        }
    }

    fn key(choice: PaletteChoice) -> Self {
        Self {
            choice,
            via_click: false,
        }
    }

    fn click(choice: PaletteChoice) -> Self {
        Self {
            choice,
            via_click: true,
        }
    }
}

struct ScanJob {
    generation: u64,
    root: PathBuf,
    show_all: bool,
}

enum ScanReport {
    Done {
        generation: u64,
        root: PathBuf,
        show_all: bool,
        files: Vec<NoteFile>,
        truncated: bool,
    },
    Failed {
        generation: u64,
        message: String,
    },
}

#[derive(Clone)]
enum FileTarget {
    Path(PathBuf),
    Tab(u64),
}

#[derive(Clone)]
struct FileRow {
    target: FileTarget,
    name: String,
    dir: String,
    open: bool,
    dirty: bool,
    active: bool,
    name_matches: Vec<usize>,
    dir_matches: Vec<usize>,
}

struct CommandRow {
    action: Action,
    group_tag: &'static str,
    description: &'static str,
    shortcut: String,
    desc_matches: Vec<usize>,
}

struct HeadingRow {
    level: u8,
    text: String,
    offset: usize,
    line: usize,
    matches: Vec<usize>,
}

/// Splits the raw input into its active [`PaletteMode`] and the trimmed filter
/// query after any `>` or `#` prefix.
pub(crate) fn parse_query(raw: &str) -> (PaletteMode, &str) {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix('>') {
        (PaletteMode::Commands, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix('#') {
        (PaletteMode::Headings, rest.trim())
    } else {
        (PaletteMode::Files, trimmed.trim_end())
    }
}

pub(crate) struct Palette {
    open: bool,
    query: String,
    selected: usize,
    scroll_to: Option<usize>,
    pending_focus: bool,
    pending_cursor_end: bool,
    needs_heading_preselect: bool,
    /// Folder files from the last completed scan.
    scan_root: PathBuf,
    scan_show_all: bool,
    folder_files: Vec<NoteFile>,
    truncated: bool,
    scan_error: Option<String>,
    scanning: bool,
    generation: u64,
    completed_gen: u64,
    cancel: Arc<AtomicU64>,
    jobs: Sender<ScanJob>,
    reports: Receiver<ScanReport>,
    /// Cached filtered file rows so large folders don't re-score every frame.
    cached_files: Vec<FileRow>,
    cached_files_key: Option<(String, u64, u64)>,
}

impl Palette {
    pub(crate) fn new(on_result: impl Fn() + Send + 'static) -> Self {
        let (jobs_tx, jobs_rx) = mpsc::channel::<ScanJob>();
        let (reports_tx, reports) = mpsc::channel();
        let cancel = Arc::new(AtomicU64::new(0));
        let worker_cancel = Arc::clone(&cancel);
        std::thread::Builder::new()
            .name("inkmark-palette".into())
            .spawn(move || scan_worker(jobs_rx, reports_tx, worker_cancel, on_result))
            .expect("spawn palette scan thread");
        Self {
            open: false,
            query: String::new(),
            selected: 0,
            scroll_to: None,
            pending_focus: false,
            pending_cursor_end: false,
            needs_heading_preselect: false,
            scan_root: PathBuf::new(),
            scan_show_all: false,
            folder_files: Vec::new(),
            truncated: false,
            scan_error: None,
            scanning: false,
            generation: 0,
            completed_gen: 0,
            cancel,
            jobs: jobs_tx,
            reports,
            cached_files: Vec::new(),
            cached_files_key: None,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn mode(&self) -> PaletteMode {
        parse_query(&self.query).0
    }

    pub(crate) fn open(&mut self, mode: PaletteMode, root: &Path, show_all: bool) {
        self.open = true;
        self.set_mode_prefix(mode);
        self.start_scan(root, show_all);
    }

    pub(crate) fn switch_mode(&mut self, mode: PaletteMode) {
        self.set_mode_prefix(mode);
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
        self.pending_focus = false;
        self.pending_cursor_end = false;
        self.stop_scan();
    }

    fn set_mode_prefix(&mut self, mode: PaletteMode) {
        self.query = match mode {
            PaletteMode::Files => String::new(),
            PaletteMode::Headings => "#".to_owned(),
            PaletteMode::Commands => ">".to_owned(),
        };
        self.selected = 0;
        self.scroll_to = Some(0);
        self.pending_focus = true;
        self.pending_cursor_end = true;
        self.needs_heading_preselect = mode == PaletteMode::Headings;
    }

    fn start_scan(&mut self, root: &Path, show_all: bool) {
        if self.scan_root != root || self.scan_show_all != show_all {
            self.scan_root = root.to_path_buf();
            self.scan_show_all = show_all;
            self.folder_files.clear();
            self.truncated = false;
            self.cached_files_key = None;
        }
        self.scan_error = None;
        self.generation = self.generation.wrapping_add(1);
        self.cancel.store(self.generation, Ordering::Release);
        self.scanning = true;
        let _ = self.jobs.send(ScanJob {
            generation: self.generation,
            root: root.to_path_buf(),
            show_all,
        });
    }

    fn stop_scan(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cancel.store(self.generation, Ordering::Release);
        self.scanning = false;
    }

    fn recv_scan(&mut self) {
        while let Ok(report) = self.reports.try_recv() {
            match report {
                ScanReport::Done {
                    generation,
                    root,
                    show_all,
                    files,
                    truncated,
                } if generation == self.generation => {
                    self.scan_root = root;
                    self.scan_show_all = show_all;
                    self.folder_files = files;
                    self.truncated = truncated;
                    self.scan_error = None;
                    self.scanning = false;
                    self.completed_gen = generation;
                    self.cached_files_key = None;
                }
                ScanReport::Failed {
                    generation,
                    message,
                } if generation == self.generation => {
                    self.folder_files.clear();
                    self.truncated = false;
                    self.scan_error = Some(message);
                    self.scanning = false;
                    self.completed_gen = generation;
                    self.cached_files_key = None;
                }
                _ => {}
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn files_settled(&self) -> bool {
        !self.scanning && self.completed_gen == self.generation
    }

    #[cfg(test)]
    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    #[cfg(test)]
    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    /// Draws the modal palette and returns any selection made on this frame.
    pub(crate) fn show(&mut self, ctx: &egui::Context, pctx: &PaletteContext<'_>) -> PaletteStep {
        if !self.open {
            return PaletteStep::none();
        }
        if self.scan_root != pctx.root || self.scan_show_all != pctx.show_all {
            self.start_scan(pctx.root, pctx.show_all);
        }
        self.recv_scan();

        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.close();
            return PaletteStep::key(PaletteChoice::Closed);
        }

        let (up, down, page_up, page_down, ctrl_enter, enter) = ctx.input_mut(|i| {
            let up = i.consume_key(Modifiers::NONE, Key::ArrowUp);
            let down = i.consume_key(Modifiers::NONE, Key::ArrowDown);
            let page_up = i.consume_key(Modifiers::NONE, Key::PageUp);
            let page_down = i.consume_key(Modifiers::NONE, Key::PageDown);
            let ctrl_enter = consume_exact_key(i, Key::Enter, Modifiers::COMMAND);
            let enter = !ctrl_enter && i.consume_key(Modifiers::NONE, Key::Enter);
            (up, down, page_up, page_down, ctrl_enter, enter)
        });

        let os = ctx.os();
        let colors = theme::current(ctx);
        let (initial_mode, initial_filter_str) = parse_query(&self.query);
        let initial_filter = initial_filter_str.to_owned();

        let mut commands: Vec<CommandRow> = if initial_mode == PaletteMode::Commands {
            build_command_rows(&initial_filter, pctx.keys, pctx.available_actions, os)
        } else {
            Vec::new()
        };
        let mut headings: Vec<HeadingRow> = if initial_mode == PaletteMode::Headings {
            build_heading_rows(&initial_filter, pctx.headings)
        } else {
            Vec::new()
        };
        if initial_mode == PaletteMode::Files {
            self.ensure_file_rows(&initial_filter, pctx.root, pctx.open_tabs);
        }
        if initial_mode == PaletteMode::Headings && self.needs_heading_preselect {
            self.needs_heading_preselect = false;
            if initial_filter.is_empty() && !headings.is_empty() {
                let current = headings
                    .partition_point(|h| h.offset <= pctx.caret)
                    .saturating_sub(1);
                self.selected = current;
                self.scroll_to = Some(current);
            }
        }

        let initial_count = match initial_mode {
            PaletteMode::Files => self.cached_files.len(),
            PaletteMode::Headings => headings.len(),
            PaletteMode::Commands => commands.len(),
        };
        if initial_count == 0 {
            self.selected = 0;
        } else {
            if self.selected >= initial_count {
                self.selected = initial_count - 1;
            }
            let before = self.selected;
            if up {
                self.selected = self.selected.saturating_sub(1);
            }
            if down {
                self.selected = (self.selected + 1).min(initial_count - 1);
            }
            if page_up {
                self.selected = self.selected.saturating_sub(PAGE_STEP);
            }
            if page_down {
                self.selected = (self.selected + PAGE_STEP).min(initial_count - 1);
            }
            if self.selected != before {
                self.scroll_to = Some(self.selected);
            }
        }

        // Handle keyboard submit BEFORE drawing `egui::Modal` so closing on
        // Enter never leaves a modal layer on this frame that would block
        // focus restoration or a newly opened panel (Find, GoToLine, etc.).
        if (enter || ctrl_enter) && initial_count > 0 {
            let idx = self.selected;
            let choice = match initial_mode {
                PaletteMode::Files => match &self.cached_files[idx].target {
                    FileTarget::Path(path) => PaletteChoice::OpenFile {
                        path: path.clone(),
                        pin: true,
                    },
                    FileTarget::Tab(tab_id) => PaletteChoice::ActivateTab {
                        tab_id: *tab_id,
                        pin: ctrl_enter,
                    },
                },
                PaletteMode::Headings => PaletteChoice::JumpHeading(headings[idx].offset),
                PaletteMode::Commands => PaletteChoice::RunAction(commands[idx].action),
            };
            if matches!(choice, PaletteChoice::RunAction(Action::QuickSwitcher)) {
                self.switch_mode(PaletteMode::Files);
                self.ensure_file_rows("", pctx.root, pctx.open_tabs);
            } else {
                self.close();
                return PaletteStep::key(choice);
            }
        }

        let prev_query = self.query.clone();
        let prev_mode = parse_query(&prev_query).0;

        let screen = ctx.content_rect();
        let pad = 32.0;
        let max_w = (screen.width() - pad * 2.0).max(200.0);
        let max_h = (screen.height() - pad * 2.0).max(160.0);
        let width = max_w.min(620.0);
        let list_h = (max_h - 148.0).clamp(80.0, 380.0);

        let field_id = egui::Id::unique(FIELD_ID);
        let mut switched_mode: Option<PaletteMode> = None;
        let mut clicked_row: Option<(usize, bool)> = None;

        let mut mode = prev_mode;
        let mut filter = parse_query(&self.query).1.to_owned();

        let modal_resp = egui::Modal::new(egui::Id::unique(MODAL_ID)).show(ctx, |ui| {
            ui.set_width(width);

            // Header with subtle mode pills.
            ui.horizontal(|ui| {
                for (pill_mode, label) in [
                    (PaletteMode::Files, "Files"),
                    (PaletteMode::Headings, "# Headings"),
                    (PaletteMode::Commands, "> Commands"),
                ] {
                    let active = mode == pill_mode;
                    let text = if active {
                        RichText::new(label).strong().color(colors.heading)
                    } else {
                        RichText::new(label).color(colors.markup)
                    };
                    if ui.selectable_label(active, text).clicked() && !active {
                        switched_mode = Some(pill_mode);
                    }
                }
                if mode == PaletteMode::Files && self.scanning {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("Scanning…").small().color(colors.markup));
                    });
                } else if mode == PaletteMode::Files && self.truncated {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("Partial list").small().color(colors.markup));
                    });
                }
            });
            ui.add_space(4.0);

            if self.pending_focus && !ui.is_sizing_pass() {
                self.pending_focus = false;
                ui.memory_mut(|m| m.request_focus(field_id));
            }
            let hint = match mode {
                PaletteMode::Files => "Switch to file… (type # for headings, > for commands)",
                PaletteMode::Headings => "Jump to heading in this document…",
                PaletteMode::Commands => "Run a command…",
            };
            let edit = TextEdit::singleline(&mut self.query)
                .id(field_id)
                .hint_text(hint)
                .desired_width(f32::INFINITY)
                .event_filter(egui::EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                    ..Default::default()
                })
                .show(ui);
            if self.pending_cursor_end && !ui.is_sizing_pass() {
                self.pending_cursor_end = false;
                place_cursor_end(&edit, ui.ctx(), field_id, self.query.chars().count());
            }

            if let Some(target_mode) = switched_mode {
                self.set_mode_prefix(target_mode);
            }

            // Recompute immediately when typing or clicking a mode pill changed
            // the query, so results update on this same frame with no lag.
            if self.query != prev_query {
                let (new_mode, new_filter) = parse_query(&self.query);
                mode = new_mode;
                filter = new_filter.to_owned();
                self.selected = 0;
                self.scroll_to = Some(0);
                if mode == PaletteMode::Headings
                    && prev_mode != PaletteMode::Headings
                    && filter.is_empty()
                {
                    self.needs_heading_preselect = true;
                }
                match mode {
                    PaletteMode::Commands => {
                        commands =
                            build_command_rows(&filter, pctx.keys, pctx.available_actions, os);
                    }
                    PaletteMode::Headings => {
                        headings = build_heading_rows(&filter, pctx.headings);
                        if self.needs_heading_preselect {
                            self.needs_heading_preselect = false;
                            if filter.is_empty() && !headings.is_empty() {
                                let current = headings
                                    .partition_point(|h| h.offset <= pctx.caret)
                                    .saturating_sub(1);
                                self.selected = current;
                                self.scroll_to = Some(current);
                            }
                        }
                    }
                    PaletteMode::Files => {
                        self.ensure_file_rows(&filter, pctx.root, pctx.open_tabs);
                    }
                }
            }

            ui.add_space(6.0);

            let count = match mode {
                PaletteMode::Files => self.cached_files.len(),
                PaletteMode::Headings => headings.len(),
                PaletteMode::Commands => commands.len(),
            };
            if count == 0 {
                self.selected = 0;
            } else if self.selected >= count {
                self.selected = count - 1;
            }

            let scroll_width = ui.available_width();
            ui.allocate_ui(vec2(scroll_width, list_h), |ui| {
                if count == 0 {
                    let msg = match mode {
                        PaletteMode::Files => {
                            if let Some(err) = &self.scan_error {
                                err.as_str()
                            } else if self.scanning {
                                "Scanning folder…"
                            } else if filter.is_empty() {
                                "No files in this folder"
                            } else {
                                "No matching files"
                            }
                        }
                        PaletteMode::Headings => {
                            if !pctx.has_document {
                                "No document open"
                            } else if !pctx.is_markdown {
                                "No headings in plain-text files"
                            } else if pctx.headings.is_empty() {
                                "No headings in this document"
                            } else {
                                "No matching headings"
                            }
                        }
                        PaletteMode::Commands => "No matching commands",
                    };
                    ui.add_space(6.0);
                    ui.label(RichText::new(msg).color(colors.markup));
                    return;
                }

                let selected = self.selected;
                let scroll_to = self.scroll_to.take();
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let mut area = ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .id_salt(LIST_ID);
                    if let Some(index) = scroll_to {
                        let viewport = ui.available_height();
                        if viewport <= ROW_H {
                            self.scroll_to = Some(index);
                        } else {
                            let scroll_id = ui.make_persistent_id(egui::IdSalt::new(LIST_ID));
                            let current =
                                egui::containers::scroll_area::State::load(ui.ctx(), scroll_id)
                                    .map(|state| state.unclamped_offset().y)
                                    .unwrap_or(0.0);
                            if let Some(offset) =
                                offset_to_reveal(index as f32 * ROW_H, current, viewport)
                            {
                                area = area.vertical_scroll_offset(offset);
                            }
                        }
                    }
                    area.show_rows(ui, ROW_H, count, |ui, range| {
                        for idx in range {
                            let is_selected = idx == selected;
                            let resp = match mode {
                                PaletteMode::Files => paint_file_row(
                                    ui,
                                    &self.cached_files[idx],
                                    is_selected,
                                    &colors,
                                ),
                                PaletteMode::Headings => paint_heading_row(
                                    ui,
                                    &headings[idx],
                                    filter.is_empty(),
                                    is_selected,
                                    &colors,
                                ),
                                PaletteMode::Commands => {
                                    paint_command_row(ui, &commands[idx], is_selected, &colors)
                                }
                            };
                            if let Some(resp) = resp {
                                if resp.middle_clicked() {
                                    clicked_row = Some((idx, true));
                                } else if resp.clicked() {
                                    clicked_row = Some((idx, false));
                                }
                            }
                        }
                    });
                });
            });

            ui.add_space(6.0);
            let footer = match mode {
                PaletteMode::Files => {
                    "# headings · > commands · Up/Down select · Enter open · Esc close"
                }
                PaletteMode::Headings => {
                    "Backspace files · > commands · Up/Down select · Enter jump · Esc close"
                }
                PaletteMode::Commands => {
                    "Backspace files · # headings · Up/Down select · Enter run · Esc close"
                }
            };
            ui.label(RichText::new(footer).small().weak());

            clicked_row.map(|(idx, pin_key)| match mode {
                PaletteMode::Files => {
                    let row = &self.cached_files[idx];
                    match &row.target {
                        FileTarget::Path(path) => PaletteChoice::OpenFile {
                            path: path.clone(),
                            pin: true,
                        },
                        FileTarget::Tab(tab_id) => PaletteChoice::ActivateTab {
                            tab_id: *tab_id,
                            pin: pin_key,
                        },
                    }
                }
                PaletteMode::Headings => PaletteChoice::JumpHeading(headings[idx].offset),
                PaletteMode::Commands => PaletteChoice::RunAction(commands[idx].action),
            })
        });

        if let Some(choice) = modal_resp.inner {
            if matches!(choice, PaletteChoice::RunAction(Action::QuickSwitcher)) {
                self.switch_mode(PaletteMode::Files);
                return PaletteStep::none();
            }
            self.close();
            return PaletteStep::click(choice);
        }

        if modal_resp.should_close() {
            self.close();
            return PaletteStep::click(PaletteChoice::Closed);
        }

        PaletteStep::none()
    }

    fn ensure_file_rows(&mut self, filter: &str, root: &Path, open_tabs: &[OpenTabInfo]) {
        let tabs_hash = hash_open_tabs(open_tabs);
        let key = (filter.to_owned(), self.completed_gen, tabs_hash);
        if self.cached_files_key.as_ref() == Some(&key) {
            return;
        }
        self.cached_files = build_file_rows(filter, root, open_tabs, &self.folder_files);
        self.cached_files_key = Some(key);
    }
}

impl Drop for Palette {
    fn drop(&mut self) {
        self.cancel.fetch_add(1, Ordering::Release);
    }
}

fn scan_worker(
    jobs: Receiver<ScanJob>,
    reports: Sender<ScanReport>,
    cancel: Arc<AtomicU64>,
    on_result: impl Fn() + Send + 'static,
) {
    while let Ok(mut job) = jobs.recv() {
        while let Ok(newer) = jobs.try_recv() {
            job = newer;
        }
        if cancel.load(Ordering::Acquire) != job.generation {
            continue;
        }
        match walk_openable_bounded(&job.root, job.show_all, Some((&cancel, job.generation))) {
            Ok(walk) => {
                if cancel.load(Ordering::Acquire) == job.generation {
                    let _ = reports.send(ScanReport::Done {
                        generation: job.generation,
                        root: job.root,
                        show_all: job.show_all,
                        files: walk.notes,
                        truncated: walk.truncated,
                    });
                    on_result();
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => {
                if cancel.load(Ordering::Acquire) == job.generation {
                    let _ = reports.send(ScanReport::Failed {
                        generation: job.generation,
                        message: err.to_string(),
                    });
                    on_result();
                }
            }
        }
    }
}

fn consume_exact_key(input: &mut egui::InputState, target: Key, modifiers: Modifiers) -> bool {
    let mut hit = false;
    input.events.retain(|event| {
        if let egui::Event::Key {
            key,
            pressed: true,
            modifiers: mods,
            ..
        } = event
            && *key == target
            && mods.matches_exact(modifiers)
        {
            hit = true;
            false
        } else {
            true
        }
    });
    hit
}

fn place_cursor_end(
    edit: &egui::text_edit::TextEditOutput,
    ctx: &egui::Context,
    id: egui::Id,
    chars: usize,
) {
    use egui::text::{CCursor, CCursorRange};
    let mut state = edit.state.clone();
    state
        .cursor
        .set_char_range(Some(CCursorRange::one(CCursor::new(chars))));
    state.store(ctx, id);
}

fn offset_to_reveal(row_y: f32, current: f32, viewport: f32) -> Option<f32> {
    let row_bottom = row_y + ROW_H;
    let view_bottom = current + viewport;
    if row_y + 0.5 < current {
        Some(row_y.max(0.0))
    } else if row_bottom > view_bottom + 0.5 {
        Some((row_bottom - viewport).max(0.0))
    } else {
        None
    }
}

fn hash_open_tabs(tabs: &[OpenTabInfo]) -> u64 {
    let mut h = DefaultHasher::new();
    tabs.len().hash(&mut h);
    for tab in tabs {
        tab.tab_id.hash(&mut h);
        tab.path.hash(&mut h);
        tab.title.hash(&mut h);
        tab.dirty.hash(&mut h);
        tab.active.hash(&mut h);
    }
    h.finish()
}

fn short_group(group: Group) -> &'static str {
    match group {
        Group::File => "File",
        Group::Tabs => "Tabs",
        Group::Edit => "Edit",
        Group::Find => "Find",
        Group::View => "View",
        Group::Navigation => "Nav",
        Group::Minimap => "Minimap",
    }
}

fn build_command_rows(
    filter: &str,
    keys: &KeyMap,
    available: &[Action],
    os: egui::os::OperatingSystem,
) -> Vec<CommandRow> {
    let tokens: Vec<String> = split_tokens(filter);
    let mut scored: Vec<(i32, usize, CommandRow)> = Vec::with_capacity(available.len());
    for (order, &action) in available.iter().enumerate() {
        let binding = &keys.bindings()[action.index()];
        let group_tag = short_group(binding.group);
        let group_label = binding.group.label();
        let description = binding.description;
        let id = action.id();
        let platform_shortcut = keys.platform_text(os, action);
        let ctrl_shortcut = keys.shortcut_text(action);

        if tokens.is_empty() {
            scored.push((
                0,
                order,
                CommandRow {
                    action,
                    group_tag,
                    description,
                    shortcut: platform_shortcut,
                    desc_matches: Vec::new(),
                },
            ));
            continue;
        }

        let mut total_score = 0i32;
        let mut desc_matches = Vec::new();
        let mut all_matched = true;
        for token in &tokens {
            let mut best: Option<(i32, Option<Vec<usize>>)> = None;
            if let Some((s, pos)) = fuzzy_match_token(token, description) {
                // Prefer description matches over metadata-only matches.
                let weighted = s + 24;
                best = Some((weighted, Some(pos)));
            }
            if let Some((s, _)) = fuzzy_match_token(token, id) {
                let weighted = s + 10;
                if best.as_ref().is_none_or(|(prev, _)| weighted > *prev) {
                    best = Some((weighted, None));
                }
            }
            if let Some((s, _)) = fuzzy_match_token(token, group_label)
                && best.as_ref().is_none_or(|(prev, _)| s > *prev)
            {
                best = Some((s, None));
            }
            if !platform_shortcut.is_empty()
                && let Some((s, _)) = fuzzy_match_token(token, &platform_shortcut)
                && best.as_ref().is_none_or(|(prev, _)| s > *prev)
            {
                best = Some((s, None));
            }
            if !ctrl_shortcut.is_empty()
                && ctrl_shortcut != platform_shortcut
                && let Some((s, _)) = fuzzy_match_token(token, &ctrl_shortcut)
                && best.as_ref().is_none_or(|(prev, _)| s > *prev)
            {
                best = Some((s, None));
            }
            match best {
                Some((s, pos)) => {
                    total_score += s;
                    if let Some(pos) = pos {
                        desc_matches.extend(pos);
                    }
                }
                None => {
                    all_matched = false;
                    break;
                }
            }
        }
        if all_matched {
            desc_matches.sort_unstable();
            desc_matches.dedup();
            scored.push((
                total_score,
                order,
                CommandRow {
                    action,
                    group_tag,
                    description,
                    shortcut: platform_shortcut,
                    desc_matches,
                },
            ));
        }
    }
    if !tokens.is_empty() {
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    scored.into_iter().map(|(_, _, row)| row).collect()
}

fn build_heading_rows(filter: &str, headings: &[HeadingItem]) -> Vec<HeadingRow> {
    let tokens = split_tokens(filter);
    let mut scored: Vec<(i32, usize, HeadingRow)> = Vec::with_capacity(headings.len());
    for (order, heading) in headings.iter().enumerate() {
        let label = if heading.text.is_empty() {
            "Empty heading"
        } else {
            heading.text.as_str()
        };
        if tokens.is_empty() {
            scored.push((
                0,
                order,
                HeadingRow {
                    level: heading.level,
                    text: label.to_owned(),
                    offset: heading.offset,
                    line: heading.line,
                    matches: Vec::new(),
                },
            ));
            continue;
        }
        let level_tag = format!("h{}", heading.level);
        let mut total_score = 0i32;
        let mut matches = Vec::new();
        let mut all_matched = true;
        for token in &tokens {
            if let Some((s, pos)) = fuzzy_match_token(token, label) {
                total_score += s + 16;
                matches.extend(pos);
            } else if let Some((s, _)) = fuzzy_match_token(token, &level_tag) {
                total_score += s;
            } else {
                all_matched = false;
                break;
            }
        }
        if all_matched {
            matches.sort_unstable();
            matches.dedup();
            scored.push((
                total_score,
                order,
                HeadingRow {
                    level: heading.level,
                    text: label.to_owned(),
                    offset: heading.offset,
                    line: heading.line,
                    matches,
                },
            ));
        }
    }
    if !tokens.is_empty() {
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }
    scored.into_iter().map(|(_, _, row)| row).collect()
}

fn split_relative(relative: &str) -> (String, String) {
    match relative.rsplit_once('/') {
        Some((dir, name)) => (name.to_owned(), dir.to_owned()),
        None => (relative.to_owned(), String::new()),
    }
}

fn relative_to_root(path: &Path, root: &Path, root_canon: Option<&Path>) -> (String, String) {
    if let Ok(rel) = path.strip_prefix(root) {
        let s = rel.to_string_lossy().replace('\\', "/");
        return split_relative(&s);
    }
    if let Some(rc) = root_canon
        && let Ok(canon) = std::fs::canonicalize(path)
        && let Ok(rel) = canon.strip_prefix(rc)
    {
        let s = rel.to_string_lossy().replace('\\', "/");
        return split_relative(&s);
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    (name, dir)
}

fn build_file_rows(
    filter: &str,
    root: &Path,
    open_tabs: &[OpenTabInfo],
    folder_files: &[NoteFile],
) -> Vec<FileRow> {
    let root_canon = std::fs::canonicalize(root).ok();
    let mut open_paths: HashSet<PathBuf> = HashSet::new();
    let mut candidates: Vec<(FileTarget, String, String, bool, bool, bool)> =
        Vec::with_capacity(open_tabs.len() + folder_files.len());

    // Open tabs first: non-active MRU tabs before the active tab so opening
    // the quick switcher and pressing Enter jumps straight to the last tab.
    let mut ordered_tabs: Vec<&OpenTabInfo> = open_tabs.iter().filter(|t| !t.active).collect();
    ordered_tabs.extend(open_tabs.iter().filter(|t| t.active));

    for tab in ordered_tabs {
        if let Some(path) = &tab.path {
            open_paths.insert(path.clone());
            if let Ok(canon) = std::fs::canonicalize(path) {
                open_paths.insert(canon);
            }
            if let Ok(rel) = path.strip_prefix(root) {
                open_paths.insert(root.join(rel));
            }
            let (name, dir) = relative_to_root(path, root, root_canon.as_deref());
            candidates.push((
                FileTarget::Tab(tab.tab_id),
                name,
                dir,
                true,
                tab.dirty,
                tab.active,
            ));
        } else {
            candidates.push((
                FileTarget::Tab(tab.tab_id),
                tab.title.clone(),
                String::new(),
                true,
                tab.dirty,
                tab.active,
            ));
        }
    }

    for note in folder_files {
        if open_paths.contains(&note.path) {
            continue;
        }
        let (name, dir) = split_relative(&note.relative);
        candidates.push((
            FileTarget::Path(note.path.clone()),
            name,
            dir,
            false,
            false,
            false,
        ));
    }

    let tokens = split_tokens(filter);
    if tokens.is_empty() {
        return candidates
            .into_iter()
            .map(|(target, name, dir, open, dirty, active)| FileRow {
                target,
                name,
                dir,
                open,
                dirty,
                active,
                name_matches: Vec::new(),
                dir_matches: Vec::new(),
            })
            .collect();
    }

    let mut scored: Vec<(i32, usize, FileRow)> = Vec::new();
    for (order, (target, name, dir, open, dirty, active)) in candidates.into_iter().enumerate() {
        let full = if dir.is_empty() {
            name.clone()
        } else {
            format!("{dir}/{name}")
        };
        let dir_char_len = dir.chars().count();
        let name_start_char = if dir.is_empty() { 0 } else { dir_char_len + 1 };

        let mut total_score = 0i32;
        let mut name_matches = Vec::new();
        let mut dir_matches = Vec::new();
        let mut all_matched = true;

        for token in &tokens {
            let name_hit = fuzzy_match_token(token, &name);
            let full_hit = if dir.is_empty() {
                None
            } else {
                fuzzy_match_token(token, &full)
            };
            match (name_hit, full_hit) {
                (Some((ns, npos)), Some((fs, fpos))) => {
                    // Strongly prefer matches contained in the filename itself.
                    if ns + 30 >= fs {
                        total_score += ns + 30;
                        name_matches.extend(npos);
                    } else {
                        total_score += fs;
                        split_full_positions(
                            &fpos,
                            dir_char_len,
                            name_start_char,
                            &mut dir_matches,
                            &mut name_matches,
                        );
                    }
                }
                (Some((ns, npos)), None) => {
                    total_score += ns + 30;
                    name_matches.extend(npos);
                }
                (None, Some((fs, fpos))) => {
                    total_score += fs;
                    split_full_positions(
                        &fpos,
                        dir_char_len,
                        name_start_char,
                        &mut dir_matches,
                        &mut name_matches,
                    );
                }
                (None, None) => {
                    all_matched = false;
                    break;
                }
            }
        }
        if all_matched {
            if open {
                total_score += 10;
            }
            name_matches.sort_unstable();
            name_matches.dedup();
            dir_matches.sort_unstable();
            dir_matches.dedup();
            scored.push((
                total_score,
                order,
                FileRow {
                    target,
                    name,
                    dir,
                    open,
                    dirty,
                    active,
                    name_matches,
                    dir_matches,
                },
            ));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, row)| row).collect()
}

fn split_full_positions(
    positions: &[usize],
    dir_char_len: usize,
    name_start_char: usize,
    dir_matches: &mut Vec<usize>,
    name_matches: &mut Vec<usize>,
) {
    for &idx in positions {
        if idx < dir_char_len {
            dir_matches.push(idx);
        } else if idx >= name_start_char {
            name_matches.push(idx - name_start_char);
        }
    }
}

fn split_tokens(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .filter(|tok| !tok.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Case-insensitive fuzzy subsequence match of a single non-empty token against
/// `candidate`. Returns `(score, matched_char_indices)` on match.
pub(crate) fn fuzzy_match_token(token: &str, candidate: &str) -> Option<(i32, Vec<usize>)> {
    let q_orig: Vec<char> = token.chars().collect();
    if q_orig.is_empty() {
        return Some((0, Vec::new()));
    }
    let q_low: Vec<char> = q_orig
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let c_orig: Vec<char> = candidate.chars().collect();
    if c_orig.len() < q_low.len() {
        return None;
    }
    let c_low: Vec<char> = c_orig
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();

    // Fast O(n) rejection before any scoring work.
    let mut qi = 0;
    for &ch in &c_low {
        if ch == q_low[qi] {
            qi += 1;
            if qi == q_low.len() {
                break;
            }
        }
    }
    if qi < q_low.len() {
        return None;
    }

    let boundaries: Vec<bool> = (0..c_orig.len()).map(|i| is_boundary(&c_orig, i)).collect();

    let (raw_score, positions) = if q_low.len() * c_low.len() <= DP_CELL_CAP {
        score_dp(&q_orig, &q_low, &c_orig, &c_low, &boundaries)
    } else {
        score_greedy(&q_orig, &q_low, &c_orig, &c_low, &boundaries)
    };
    let extra_chars = c_orig.len().saturating_sub(q_low.len()).min(64) as i32;
    Some((raw_score - extra_chars, positions))
}

fn is_boundary(chars: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = chars[idx - 1];
    let cur = chars[idx];
    matches!(
        prev,
        '/' | '\\' | '-' | '_' | '.' | ' ' | ':' | '(' | '[' | '+'
    ) || (prev.is_lowercase() && cur.is_uppercase())
}

fn char_bonus(q_ch: char, c_ch: char, idx: usize, boundary: bool) -> i32 {
    let mut bonus = 0;
    if idx == 0 {
        bonus += 15;
    }
    if boundary {
        bonus += 20;
    }
    if q_ch == c_ch {
        bonus += 2;
    }
    bonus
}

fn score_dp(
    q_orig: &[char],
    q_low: &[char],
    c_orig: &[char],
    c_low: &[char],
    boundaries: &[bool],
) -> (i32, Vec<usize>) {
    let m = q_low.len();
    let n = c_low.len();
    const NEG_INF: i32 = i32::MIN / 4;

    // `matched[i][j]` = best score matching `q[0..=i]` ending at `c[j]`.
    // `best_prev[i][j]` = max over `k <= j` of `matched[i][k] - gap(k, j)`.
    let mut matched = vec![vec![NEG_INF; n]; m];
    let mut parent = vec![vec![usize::MAX; n]; m];

    for j in 0..n {
        if c_low[j] == q_low[0] {
            let lead_penalty = (j as i32).min(15);
            matched[0][j] = char_bonus(q_orig[0], c_orig[j], j, boundaries[j]) - lead_penalty;
        }
    }

    for i in 1..m {
        // Track best non-consecutive predecessor `k < j - 1`:
        // `best_gap_val` stores `max_{k <= j - 2} (matched[i - 1][k] + k)` so
        // subtracting `(j - 1)` yields `matched[i - 1][k] - (j - k - 1)`.
        let mut best_gap_val = NEG_INF;
        let mut best_gap_k = usize::MAX;

        for j in i..n {
            if j >= 2 {
                let k = j - 2;
                if matched[i - 1][k] > NEG_INF / 2 {
                    let cand = matched[i - 1][k] + k as i32;
                    if cand > best_gap_val {
                        best_gap_val = cand;
                        best_gap_k = k;
                    }
                }
            }
            if c_low[j] != q_low[i] {
                continue;
            }
            let bonus = char_bonus(q_orig[i], c_orig[j], j, boundaries[j]);
            let mut best = NEG_INF;
            let mut best_k = usize::MAX;

            // Consecutive match from `j - 1`.
            if matched[i - 1][j - 1] > NEG_INF / 2 {
                let consec = matched[i - 1][j - 1] + 16 + bonus;
                best = consec;
                best_k = j - 1;
            }
            // Non-consecutive match from `k <= j - 2`.
            if best_gap_k != usize::MAX {
                let gap_score = best_gap_val - (j as i32 - 1) + bonus;
                if gap_score > best {
                    best = gap_score;
                    best_k = best_gap_k;
                }
            }
            matched[i][j] = best;
            parent[i][j] = best_k;
        }
    }

    let mut best_score = NEG_INF;
    let mut end_j = 0;
    for (j, &score) in matched[m - 1].iter().enumerate().take(n).skip(m - 1) {
        if score > best_score {
            best_score = score;
            end_j = j;
        }
    }

    let mut positions = vec![0usize; m];
    let mut cur_j = end_j;
    for i in (0..m).rev() {
        positions[i] = cur_j;
        cur_j = parent[i][cur_j];
    }
    (best_score, positions)
}

fn score_greedy(
    q_orig: &[char],
    q_low: &[char],
    c_orig: &[char],
    c_low: &[char],
    boundaries: &[bool],
) -> (i32, Vec<usize>) {
    let m = q_low.len();
    let n = c_low.len();
    let mut positions = Vec::with_capacity(m);
    let mut score = 0i32;
    let mut pos = 0usize;
    let mut prev: Option<usize> = None;

    for i in 0..m {
        let mut chosen = None;
        for j in pos..n {
            if c_low[j] == q_low[i] {
                if chosen.is_none() {
                    chosen = Some(j);
                }
                if boundaries[j] || prev.is_some_and(|p| p + 1 == j) {
                    // Check remaining chars still fit after `j`.
                    let mut rem = i + 1;
                    let mut scan = j + 1;
                    while rem < m && scan < n {
                        if c_low[scan] == q_low[rem] {
                            rem += 1;
                        }
                        scan += 1;
                    }
                    if rem == m {
                        chosen = Some(j);
                        break;
                    }
                }
            }
        }
        let j = chosen.expect("pre-checked subsequence exists");
        let bonus = char_bonus(q_orig[i], c_orig[j], j, boundaries[j]);
        if let Some(p) = prev {
            if p + 1 == j {
                score += 16 + bonus;
            } else {
                score += bonus - (j - p - 1) as i32;
            }
        } else {
            score += bonus - (j as i32).min(15);
        }
        positions.push(j);
        prev = Some(j);
        pos = j + 1;
    }
    (score, positions)
}

fn paint_row_bg(
    ui: &mut egui::Ui,
    selected: bool,
    colors: &theme::Theme,
) -> Option<(egui::Rect, egui::Response)> {
    let width = ui.available_width();
    if !width.is_finite() {
        return None;
    }
    let (rect, response) = ui.allocate_exact_size(vec2(width.max(0.0), ROW_H), Sense::click());
    if selected {
        ui.painter().rect_filled(rect, 3.0, colors.selection);
    } else if response.hovered() {
        ui.painter().rect_filled(rect, 3.0, colors.current_row);
    }
    Some((rect, response))
}

fn append_highlighted(
    job: &mut egui::text::LayoutJob,
    text: &str,
    matches: &[usize],
    font: &FontId,
    base: egui::Color32,
    highlight: egui::Color32,
) {
    if matches.is_empty() {
        job.append(
            text,
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: base,
                ..Default::default()
            },
        );
        return;
    }
    let mut match_pos = 0usize;
    let mut run_start = 0usize;
    let mut run_highlighted = false;
    let mut started = false;

    for (char_idx, (byte_idx, _)) in text.char_indices().enumerate() {
        while match_pos < matches.len() && matches[match_pos] < char_idx {
            match_pos += 1;
        }
        let is_hit = match_pos < matches.len() && matches[match_pos] == char_idx;
        if !started {
            run_start = byte_idx;
            run_highlighted = is_hit;
            started = true;
        } else if is_hit != run_highlighted {
            job.append(
                &text[run_start..byte_idx],
                0.0,
                egui::TextFormat {
                    font_id: font.clone(),
                    color: if run_highlighted { highlight } else { base },
                    ..Default::default()
                },
            );
            run_start = byte_idx;
            run_highlighted = is_hit;
        }
    }
    if started && run_start < text.len() {
        job.append(
            &text[run_start..],
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: if run_highlighted { highlight } else { base },
                ..Default::default()
            },
        );
    }
}

fn single_line_job(max_width: f32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = max_width.max(0.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    job
}

fn paint_command_row(
    ui: &mut egui::Ui,
    row: &CommandRow,
    selected: bool,
    colors: &theme::Theme,
) -> Option<egui::Response> {
    let (rect, response) = paint_row_bg(ui, selected, colors)?;
    let font = FontId::proportional(13.0);
    let small_font = FontId::proportional(12.0);
    let pad_x = 8.0;

    let mut right_edge = rect.right() - pad_x;
    if !row.shortcut.is_empty() {
        let shortcut_galley =
            ui.painter()
                .layout_no_wrap(row.shortcut.clone(), small_font.clone(), colors.markup);
        let sw = shortcut_galley.size().x;
        let sx = (right_edge - sw).max(rect.left() + pad_x);
        let sy = rect.center().y - shortcut_galley.size().y * 0.5;
        ui.painter()
            .galley(pos2(sx, sy), shortcut_galley, colors.markup);
        right_edge = (sx - 12.0).max(rect.left() + pad_x);
    }

    let left_x = rect.left() + pad_x;
    let avail = (right_edge - left_x).max(0.0);
    let mut job = single_line_job(avail);
    job.append(
        row.group_tag,
        0.0,
        egui::TextFormat {
            font_id: small_font,
            color: colors.markup,
            ..Default::default()
        },
    );
    job.append(
        "  ",
        0.0,
        egui::TextFormat {
            font_id: font.clone(),
            color: colors.markup,
            ..Default::default()
        },
    );
    append_highlighted(
        &mut job,
        row.description,
        &row.desc_matches,
        &font,
        colors.text,
        colors.heading,
    );
    let galley = ui.painter().layout_job(job);
    let pos = pos2(left_x, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(pos, galley, colors.text);
    Some(response)
}

fn paint_file_row(
    ui: &mut egui::Ui,
    row: &FileRow,
    selected: bool,
    colors: &theme::Theme,
) -> Option<egui::Response> {
    let (rect, response) = paint_row_bg(ui, selected, colors)?;
    let font = FontId::proportional(13.0);
    let small_font = FontId::proportional(12.0);
    let pad_x = 8.0;

    let mut right_edge = rect.right() - pad_x;
    if row.open {
        let badge = match (row.active, row.dirty) {
            (true, true) => "active ●",
            (true, false) => "active",
            (false, true) => "open ●",
            (false, false) => "open",
        };
        let badge_color = if row.active {
            colors.heading
        } else {
            colors.markup
        };
        let badge_galley =
            ui.painter()
                .layout_no_wrap(badge.to_owned(), small_font.clone(), badge_color);
        let bw = badge_galley.size().x;
        let bx = (right_edge - bw).max(rect.left() + pad_x);
        let by = rect.center().y - badge_galley.size().y * 0.5;
        ui.painter().galley(pos2(bx, by), badge_galley, badge_color);
        right_edge = (bx - 12.0).max(rect.left() + pad_x);
    }

    let left_x = rect.left() + pad_x;
    let avail = (right_edge - left_x).max(0.0);
    let mut job = single_line_job(avail);
    append_highlighted(
        &mut job,
        &row.name,
        &row.name_matches,
        &font,
        colors.text,
        colors.heading,
    );
    if !row.dir.is_empty() {
        job.append(
            "  ",
            0.0,
            egui::TextFormat {
                font_id: small_font.clone(),
                color: colors.markup,
                ..Default::default()
            },
        );
        append_highlighted(
            &mut job,
            &row.dir,
            &row.dir_matches,
            &small_font,
            colors.markup,
            colors.heading,
        );
    }
    let galley = ui.painter().layout_job(job);
    let pos = pos2(left_x, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(pos, galley, colors.text);
    Some(response)
}

fn paint_heading_row(
    ui: &mut egui::Ui,
    row: &HeadingRow,
    indent_by_level: bool,
    selected: bool,
    colors: &theme::Theme,
) -> Option<egui::Response> {
    let (rect, response) = paint_row_bg(ui, selected, colors)?;
    let font = FontId::proportional(13.0);
    let small_font = FontId::proportional(12.0);
    let pad_x = 8.0;

    let mut right_edge = rect.right() - pad_x;
    let line_label = format!("Ln {}", row.line);
    let line_galley = ui
        .painter()
        .layout_no_wrap(line_label, small_font.clone(), colors.markup);
    let lw = line_galley.size().x;
    let lx = (right_edge - lw).max(rect.left() + pad_x);
    let ly = rect.center().y - line_galley.size().y * 0.5;
    ui.painter()
        .galley(pos2(lx, ly), line_galley, colors.markup);
    right_edge = (lx - 12.0).max(rect.left() + pad_x);

    let indent = if indent_by_level {
        row.level.saturating_sub(1) as f32 * 10.0
    } else {
        0.0
    };
    let left_x = rect.left() + pad_x + indent;
    let avail = (right_edge - left_x).max(0.0);
    let mut job = single_line_job(avail);
    let tag = format!("H{}", row.level);
    job.append(
        &tag,
        0.0,
        egui::TextFormat {
            font_id: small_font,
            color: colors.heading,
            ..Default::default()
        },
    );
    job.append(
        "  ",
        0.0,
        egui::TextFormat {
            font_id: font.clone(),
            color: colors.markup,
            ..Default::default()
        },
    );
    append_highlighted(
        &mut job,
        &row.text,
        &row.matches,
        &font,
        colors.text,
        colors.heading,
    );
    let galley = ui.painter().layout_job(job);
    let pos = pos2(left_x, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(pos, galley, colors.text);
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_query_switches_modes_by_prefix() {
        assert_eq!(parse_query(""), (PaletteMode::Files, ""));
        assert_eq!(parse_query("notes"), (PaletteMode::Files, "notes"));
        assert_eq!(parse_query("  notes  "), (PaletteMode::Files, "notes"));
        assert_eq!(parse_query(">"), (PaletteMode::Commands, ""));
        assert_eq!(parse_query("> export"), (PaletteMode::Commands, "export"));
        assert_eq!(parse_query("  >bold "), (PaletteMode::Commands, "bold"));
        assert_eq!(parse_query("#"), (PaletteMode::Headings, ""));
        assert_eq!(parse_query("# install"), (PaletteMode::Headings, "install"));
        assert_eq!(parse_query(" #intro "), (PaletteMode::Headings, "intro"));
    }

    #[test]
    fn fuzzy_match_prefers_prefix_and_word_boundaries_and_handles_unicode() {
        let (exact, pos_exact) = fuzzy_match_token("save", "Save").unwrap();
        let (longer, _) = fuzzy_match_token("save", "Save as").unwrap();
        let (scattered, _) = fuzzy_match_token("save", "Show all visible entries").unwrap();
        assert_eq!(pos_exact, vec![0, 1, 2, 3]);
        assert!(exact > longer, "exact {exact} should beat longer {longer}");
        assert!(
            longer > scattered,
            "prefix {longer} should beat scattered {scattered}"
        );

        let (epdf, pos) = fuzzy_match_token("epdf", "Export as PDF").unwrap();
        assert_eq!(pos, vec![0, 10, 11, 12]);
        assert!(epdf > 0);
        assert!(fuzzy_match_token("epdf", "Export as standalone HTML").is_none());

        // Unicode / multi-byte characters never panic and match case-insensitively.
        let (_, upos) = fuzzy_match_token("über", "Überblick").unwrap();
        assert_eq!(upos, vec![0, 1, 2, 3]);
        let (_, cjk) = fuzzy_match_token("設計", "システム設計書.md").unwrap();
        assert_eq!(cjk, vec![4, 5]);
    }

    #[test]
    fn command_rows_use_live_keymap_and_include_unbound_actions() {
        let mut keys = KeyMap::builtin();
        keys.set(
            Action::ExportPdf,
            vec![inkmark_view::keys::Chord::parse("Ctrl+Alt+E").unwrap()],
        );
        let actions: Vec<Action> = Action::ALL.to_vec();
        let os = egui::os::OperatingSystem::Nix;

        // Unbound actions (ExportHtml, CopyHtml) and rebound actions (ExportPdf) appear.
        let rows = build_command_rows("export", &keys, &actions, os);
        let ids: Vec<&str> = rows.iter().map(|r| r.action.id()).collect();
        assert!(ids.contains(&"export_html"), "{ids:?}");
        assert!(ids.contains(&"export_pdf"), "{ids:?}");
        let pdf = rows.iter().find(|r| r.action == Action::ExportPdf).unwrap();
        assert_eq!(pdf.shortcut, "Ctrl+Alt+E");
        let html = rows
            .iter()
            .find(|r| r.action == Action::ExportHtml)
            .unwrap();
        assert_eq!(html.shortcut, "");

        // Searching by action id or configured chord works.
        let by_id = build_command_rows("open_config", &keys, &actions, os);
        assert_eq!(by_id[0].action, Action::OpenConfig);
        let by_chord = build_command_rows("ctrl+alt+e", &keys, &actions, os);
        assert_eq!(by_chord[0].action, Action::ExportPdf);
    }

    #[test]
    fn file_rows_prioritize_open_tabs_deduplicate_and_prefer_filename_matches() {
        let root = PathBuf::from("/workspace");
        let open_tabs = vec![
            OpenTabInfo {
                tab_id: 1,
                path: Some(root.join("notes.md")),
                title: "notes.md".into(),
                dirty: true,
                active: true,
            },
            OpenTabInfo {
                tab_id: 2,
                path: Some(root.join("docs/guide.md")),
                title: "guide.md".into(),
                dirty: false,
                active: false,
            },
        ];
        let folder_files = vec![
            NoteFile {
                name: "guide.md".into(),
                relative: "docs/guide.md".into(),
                path: root.join("docs/guide.md"),
            },
            NoteFile {
                name: "notes.md".into(),
                relative: "notes.md".into(),
                path: root.join("notes.md"),
            },
            NoteFile {
                name: "README.md".into(),
                relative: "README.md".into(),
                path: root.join("README.md"),
            },
            NoteFile {
                name: "other.md".into(),
                relative: "readme/other.md".into(),
                path: root.join("readme/other.md"),
            },
        ];

        // Empty query: non-active open tab first, then active tab, then folder files (deduplicated).
        let empty = build_file_rows("", &root, &open_tabs, &folder_files);
        let names: Vec<(&str, bool)> = empty.iter().map(|r| (r.name.as_str(), r.open)).collect();
        assert_eq!(
            names,
            vec![
                ("guide.md", true),
                ("notes.md", true),
                ("README.md", false),
                ("other.md", false),
            ]
        );

        // Filename match ("README.md") beats directory-only match ("readme/other.md").
        let filtered = build_file_rows("readme", &root, &open_tabs, &folder_files);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].name, "README.md");
        assert_eq!(filtered[1].name, "other.md");
    }

    #[test]
    fn heading_rows_fuzzy_match_and_preserve_offsets() {
        let headings = vec![
            HeadingItem {
                level: 1,
                text: "Overview".into(),
                offset: 0,
                line: 1,
            },
            HeadingItem {
                level: 2,
                text: "Installation".into(),
                offset: 40,
                line: 5,
            },
            HeadingItem {
                level: 3,
                text: "Install from Cargo".into(),
                offset: 90,
                line: 12,
            },
        ];

        let all = build_heading_rows("", &headings);
        assert_eq!(all.len(), 3);
        assert_eq!(all[1].offset, 40);

        let filtered = build_heading_rows("inst", &headings);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].text, "Installation");
        assert_eq!(filtered[1].text, "Install from Cargo");

        let by_multi = build_heading_rows("ins car", &headings);
        assert_eq!(by_multi.len(), 1);
        assert_eq!(by_multi[0].offset, 90);
    }

    #[test]
    fn greedy_fallback_matches_long_strings_without_dp_explosion() {
        let long = format!("{}target_word{}", "a".repeat(500), "b".repeat(500));
        let (score, pos) = fuzzy_match_token("targetword", &long).unwrap();
        assert_eq!(pos.len(), 10);
        assert_eq!(pos[0], 500);
        assert!(score > 0);
    }
}
